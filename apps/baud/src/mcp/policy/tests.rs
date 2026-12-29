use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use baud_core::mock::demo_vms;
use baud_core::tuning::CONSOLE_GRANT;
use baud_core::{ActionSet, GroupDetail, ObjectKind, PowerState, Principal, VmGroup, VmSummary};
use baud_engine::{ConnStatus, ConnectionView, GroupView, Inventory, Platform, VmRow};

use super::*;

const OFF: Key = Key::Power(PowerOp::Off);

fn conn(name: &str) -> ConnectionId {
    ConnectionId::stable(name)
}

/// A machine on `conn`; one with an identity is on a platform that reuses ids.
fn machine(conn: ConnectionId, id: &str, identity: Option<u64>) -> Machine {
    Machine {
        r#ref: ObjectRef::new(conn, ObjectKind::Vm, id),
        name: id.into(),
        identity,
        reuses_ids: identity.is_some(),
    }
}

fn call(key: Key, m: &Machine) -> Call {
    Call {
        key,
        conn: m.r#ref.conn,
        machine: Some(m.clone()),
        local: false,
        others_affected: false,
        members: Vec::new(),
        approved: Vec::new(),
    }
}

fn value(p: &mut Policy, call: &Call) -> Value {
    decide(call, p, Instant::now()).value()
}

/// A machine rule beats its connection's, which beats everywhere's, and any rule beats a
/// mode, even Full access.
#[test]
fn the_closest_rule_wins() {
    let (lab, prod) = (conn("lab"), conn("prod"));
    let (vm, sibling, there) = (
        machine(lab, "qemu/100", None),
        machine(lab, "qemu/101", None),
        machine(prod, "qemu/100", None),
    );
    let mut p = Policy {
        mode: Mode::Full,
        ..Policy::default()
    };
    _ = p.set_rule(OFF, Scope::All, Some(Value::Deny));
    assert_eq!(
        value(&mut p, &call(OFF, &vm)),
        Value::Deny,
        "over Full access"
    );
    _ = p.set_rule(OFF, Scope::Connection(lab), Some(Value::Ask));
    _ = p.set_rule(OFF, vm.scope().unwrap(), Some(Value::Allow));
    let d = decide(&call(OFF, &vm), &mut p, Instant::now());
    assert_eq!(d.checks[0].value, Value::Allow);
    assert!(matches!(
        &d.checks[0].source,
        Source::Rule(Scope::Machine { .. })
    ));
    assert_eq!(
        value(&mut p, &call(OFF, &sibling)),
        Value::Ask,
        "the connection's"
    );
    assert_eq!(
        value(&mut p, &call(OFF, &there)),
        Value::Deny,
        "same id, other connection"
    );

    // "Everywhere: delete Deny" holds on a Full access connection.
    _ = p.set_connection_mode(lab, Some(Mode::Full));
    _ = p.set_rule(Key::Delete, Scope::All, Some(Value::Deny));
    assert_eq!(value(&mut p, &call(Key::Delete, &sibling)), Value::Deny);
}

/// `others` and the call's key combine as Deny > Ask > Allow, and only when someone else's
/// machine is touched.
#[test]
fn others_combines_with_the_key_stricter_first() {
    let lab = conn("lab");
    let vm = machine(lab, "urn:vcloud:vm:1", None);
    let mut p = Policy::default();
    let mut both = |key_value, others_value, affected| {
        _ = p.set_rule(OFF, Scope::All, Some(key_value));
        _ = p.set_rule(Key::Others, Scope::All, Some(others_value));
        let c = Call {
            others_affected: affected,
            ..call(OFF, &vm)
        };
        let d = decide(&c, &mut p, Instant::now());
        (d.value(), d.asking())
    };
    use Value::{Allow, Ask, Deny};
    assert_eq!(both(Allow, Ask, true), (Ask, vec![Key::Others]));
    assert_eq!(both(Ask, Allow, true), (Ask, vec![OFF]));
    assert_eq!(both(Ask, Ask, true), (Ask, vec![OFF, Key::Others]));
    assert_eq!(both(Allow, Deny, true).0, Deny);
    assert_eq!(both(Deny, Allow, true).0, Deny);
    assert_eq!(
        both(Allow, Deny, false),
        (Allow, vec![]),
        "only for someone else's"
    );
}

/// Proxmox hands a deleted VMID to the next machine: a rule made for the old one doesn't hold
/// for the new one, and a call still on the old one leaves the new one's rules alone.
#[test]
fn a_rule_holds_only_for_the_machine_it_was_made_for() {
    let lab = conn("pve");
    let old = machine(lab, "qemu/100", Some(1_764_921_600));
    let mut p = Policy::default();
    _ = p.set_rule(OFF, old.scope().unwrap(), Some(Value::Allow));
    assert_eq!(value(&mut p, &call(OFF, &old)), Value::Allow);
    let new = machine(lab, "qemu/100", Some(1_764_999_999));
    assert_eq!(value(&mut p, &call(OFF, &new)), Value::Ask);
    p.mode = Mode::Full;
    _ = p.set_rule(OFF, new.scope().unwrap(), Some(Value::Deny));
    assert_eq!(value(&mut p, &call(OFF, &old)), Value::Allow);
    assert_eq!(value(&mut p, &call(OFF, &new)), Value::Deny);
}

/// A rule written by hand for a VMID, with no identity: its Allow would reach every later
/// machine under the id, so it never holds. Its Deny does, and so does an Allow where ids are
/// never given out again.
#[test]
fn an_allow_that_names_no_machine_never_holds_where_ids_come_back() {
    let vm = machine(conn("pve"), "qemu/100", Some(7));
    let unread = Machine {
        identity: None,
        ..vm.clone()
    };
    let scope = Scope::Machine {
        vm: vm.r#ref.clone(),
        identity: None,
        name: String::new(),
    };
    let mut p = Policy::default();
    _ = p.set_rule(OFF, scope.clone(), Some(Value::Allow));
    assert_eq!(value(&mut p, &call(OFF, &vm)), Value::Ask);
    assert_eq!(value(&mut p, &call(OFF, &unread)), Value::Ask);
    let lasting = Machine {
        reuses_ids: false,
        ..unread.clone()
    };
    assert_eq!(value(&mut p, &call(OFF, &lasting)), Value::Allow);
    _ = p.set_rule(OFF, scope, Some(Value::Deny));
    assert_eq!(value(&mut p, &call(OFF, &vm)), Value::Deny);
    assert_eq!(value(&mut p, &call(OFF, &unread)), Value::Deny);
}

/// Console access: an approval covers one call, 30 minutes runs out and is never saved,
/// and Always is a machine rule that lasts.
#[test]
fn console_access_once_for_30_minutes_or_always() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("connections.toml");
    let mut p = crate::config::load_from(&file).mcp.policy;
    let vm = machine(conn("pve"), "qemu/100", Some(7));
    let look = call(Key::Console, &vm);
    let start = Instant::now();
    assert_eq!(decide(&look, &mut p, start).value(), Value::Ask);

    let once = Call {
        approved: vec![Key::Console],
        ..look.clone()
    };
    let d = decide(&once, &mut p, start);
    assert_eq!(
        (d.value(), &d.checks[0].source),
        (Value::Allow, &Source::Answer)
    );
    _ = p.set_rule(Key::Console, Scope::All, Some(Value::Deny));
    assert_eq!(
        decide(&once, &mut p, start).value(),
        Value::Deny,
        "not over a refusal"
    );
    _ = p.set_rule(Key::Console, Scope::All, None);

    p.grant_console(&vm, start + CONSOLE_GRANT).unwrap()().unwrap();
    let minute = std::time::Duration::from_secs(60);
    assert_eq!(
        decide(&look, &mut p, start + 29 * minute).value(),
        Value::Allow
    );
    let reloaded = crate::config::load_from(&file).mcp.policy;
    assert!(
        reloaded.rules.is_empty(),
        "never saved: {:?}",
        reloaded.rules
    );
    assert_eq!(
        decide(&look, &mut p, start + 30 * minute).value(),
        Value::Ask
    );
    assert!(p.rules.is_empty(), "ran out: {:?}", p.rules);

    p.set_rule(Key::Console, vm.scope().unwrap(), Some(Value::Allow))().unwrap();
    let mut reloaded = crate::config::load_from(&file).mcp.policy;
    assert_eq!(decide(&look, &mut reloaded, start).value(), Value::Allow);
    // 30 minutes in its place drops the saved Always.
    p.grant_console(&vm, start + CONSOLE_GRANT).unwrap()().unwrap();
    assert!(crate::config::load_from(&file).mcp.policy.rules.is_empty());
}

/// Someone else's machine exists only where the platform records owners; there, an owner baud
/// doesn't know counts. A group counts its owner and every machine; a new machine's group, its
/// owner.
#[test]
fn others_affected_follows_recorded_owners() {
    let (vcd, pve) = (conn("vcd"), conn("pve"));
    let now = SystemTime::now();
    let group = |id: &str| ObjectRef::new(vcd, ObjectKind::VmGroup, id);
    let vm = |c, id: &str, mine, g: Option<&str>| VmRow {
        vm: VmSummary {
            r#ref: ObjectRef::new(c, ObjectKind::Vm, id),
            owned_by_me: mine,
            group: g.map(|g| VmGroup {
                r#ref: group(g),
                name: g.into(),
            }),
            ..demo_vms(c, now)[0].clone()
        },
    };
    let rows = vec![
        vm(vcd, "mine", Some(true), Some("shared")),
        vm(vcd, "theirs", Some(false), Some("shared")),
        vm(vcd, "unknown", None, None),
        vm(vcd, "own", Some(true), Some("own")),
        vm(vcd, "own2", Some(true), Some("team")),
        vm(pve, "qemu/100", None, None),
    ];
    let detail = |id: &str, owner: &str, machines: &[&str]| {
        let mut view = GroupView::default();
        view.detail = Some(baud_engine::Cached {
            result: Ok(GroupDetail {
                r#ref: group(id),
                name: id.into(),
                description: None,
                owner: Some(Principal {
                    name: owner.into(),
                    realm: None,
                }),
                snapshot: None,
                machines: machines
                    .iter()
                    .map(|m| ObjectRef::new(vcd, ObjectKind::Vm, *m))
                    .collect(),
                actions: ActionSet::default(),
            }),
            at: Instant::now(),
            power: PowerState::Unknown,
        });
        (group(id), Arc::new(view))
    };
    let view = |id, kind, owners| {
        let status = ConnStatus::Ready;
        let user = "alice".to_owned();
        let c = ConnectionView {
            id,
            name: String::new(),
            kind,
            user,
            status,
        };
        (
            c,
            (
                id,
                Platform {
                    owners,
                    ..Platform::default()
                },
            ),
        )
    };
    let (c1, p1) = view(vcd, PlatformKind::Vcd, true);
    let (c2, p2) = view(pve, PlatformKind::Proxmox, false);
    let mut app = AppState::default();
    app.connections = vec![c1, c2];
    app.platforms = HashMap::from([p1, p2]);
    app.inventory = Arc::new(Inventory::new(rows));
    app.groups = Arc::new(HashMap::from([
        detail("shared", "Alice", &["mine"]), // "theirs" is listed but unread here
        detail("own", "alice", &["own"]),
        detail("team", "alice", &["own2", "hidden"]), // "hidden" isn't listed
        detail("dana's", "dana", &[]),
    ]));
    let at = |id: &str| ObjectRef::new(vcd, ObjectKind::Vm, id);
    let pool = ObjectRef::new(pve, ObjectKind::VmGroup, "pool/lab");
    type To = for<'a> fn(&'a ObjectRef) -> Target<'a>;
    let (vm, members): (To, To) = (|r| Target::Vm(r), |r| Target::Group(r));
    let cases = [
        (vm, at("mine"), false, "the user's"),
        (vm, at("theirs"), true, "someone else's"),
        (
            vm,
            at("unknown"),
            true,
            "an unknown owner on Cloud Director",
        ),
        (
            vm,
            ObjectRef::new(pve, ObjectKind::Vm, "qemu/100"),
            false,
            "Proxmox has no owners",
        ),
        (
            members,
            group("shared"),
            true,
            "a listed member is someone else's",
        ),
        (members, group("team"), true, "a member baud doesn't list"),
        (
            members,
            group("own"),
            false,
            "the user's group and machines",
        ),
        (
            members,
            group("dana's"),
            true,
            "someone else's group, whatever its machines",
        ),
        (members, group("unread"), true, "an owner baud hasn't read"),
        (members, pool, false, "Proxmox records no owners"),
    ];
    for (target, obj, expected, why) in cases {
        assert_eq!(others_affected(&app, target(&obj)), expected, "{why}");
    }
}

/// A group's call holds to each of its machines' own rules for the key too, the strictest
/// winning: a machine's Deny stops it under Full access and the group's Allow, a machine's
/// Ask asks until the owner answers, and a machine's Allow doesn't loosen the group's Ask; its
/// `others` rule holds the same way.
#[test]
fn a_group_holds_to_its_machines_rules_the_strictest_winning() {
    let lab = conn("lab");
    let [a, b, c] = ["vm-a", "vm-b", "vm-c"].map(|id| machine(lab, id, None));
    let vapp = Machine {
        r#ref: ObjectRef::new(lab, ObjectKind::VmGroup, "vapp-x"),
        ..machine(lab, "vapp-x", None)
    };
    let group = Call {
        members: vec![a.clone(), b.clone(), c.clone()],
        ..call(OFF, &vapp)
    };
    let mut p = Policy {
        mode: Mode::Full,
        ..Policy::default()
    };
    let this = |m: &Machine| m.scope().unwrap();
    _ = p.set_rule(OFF, this(&vapp), Some(Value::Allow));
    _ = p.set_rule(OFF, this(&a), Some(Value::Ask));
    _ = p.set_rule(OFF, this(&b), Some(Value::Deny));
    _ = p.set_rule(OFF, this(&c), Some(Value::Allow));
    let d = decide(&group, &mut p, Instant::now());
    assert_eq!(d.value(), Value::Deny);
    assert_eq!(
        d.checks[0].source,
        Source::Rule(this(&b)),
        "named in the block"
    );

    _ = p.set_rule(OFF, this(&b), None);
    assert_eq!(decide(&group, &mut p, Instant::now()).asking(), [OFF]);
    let answered = Call {
        approved: vec![OFF],
        ..group.clone()
    };
    assert_eq!(value(&mut p, &answered), Value::Allow);

    _ = p.set_rule(OFF, this(&vapp), Some(Value::Ask));
    _ = p.set_rule(OFF, this(&a), None);
    _ = p.set_rule(Key::Delete, this(&b), Some(Value::Deny));
    assert_eq!(
        value(&mut p, &group),
        Value::Ask,
        "another key's rule doesn't count"
    );

    // Someone else's machine is in it: a machine's own `others` rule holds as its key's does.
    let theirs = Call {
        others_affected: true,
        ..group.clone()
    };
    _ = p.set_rule(Key::Others, Scope::Connection(lab), Some(Value::Allow));
    _ = p.set_rule(Key::Others, this(&c), Some(Value::Deny));
    let d = decide(&theirs, &mut p, Instant::now());
    assert_eq!(
        (d.value(), &d.checks[1].source),
        (Value::Deny, &Source::Rule(this(&c)))
    );
}

/// While a machine's identity can't be read, its Deny and Ask still hold, as it may be the same
/// machine; its Allow doesn't, as it may be another.
#[test]
fn a_machines_deny_holds_while_its_identity_cant_be_read() {
    let vm = machine(conn("pve"), "qemu/100", Some(1_764_921_600));
    let unread = Machine {
        identity: None,
        ..vm.clone()
    };
    for (rule, mode, expected) in [
        (Value::Deny, Mode::Full, Value::Deny),
        (Value::Ask, Mode::Full, Value::Ask),
        (Value::Allow, Mode::Ask, Value::Ask),
    ] {
        let mut p = Policy {
            mode,
            ..Policy::default()
        };
        _ = p.set_rule(OFF, vm.scope().unwrap(), Some(rule));
        assert_eq!(value(&mut p, &call(OFF, &unread)), expected, "{rule:?}");
        assert_eq!(value(&mut p, &call(OFF, &vm)), rule, "read again");
    }
}

/// 30 minutes of console access stands over the machine's own Ask or Deny, which stays in the
/// file and holds again once the time runs out or the owner ends it.
#[test]
fn a_console_grant_gives_way_to_the_saved_rule() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("connections.toml");
    let vm = machine(conn("lab"), "vm-1", None);
    let look = call(Key::Console, &vm);
    let start = Instant::now();
    for rule in [Value::Ask, Value::Deny] {
        let mut p = Policy {
            mode: Mode::Full,
            file: Some(file.clone()),
            ..Policy::default()
        };
        let own = vm.scope().unwrap();
        p.set_rule(Key::Console, own, Some(rule))().unwrap();
        let until = start + CONSOLE_GRANT;
        p.grant_console(&vm, until).unwrap()().unwrap();
        assert_eq!(decide(&look, &mut p, start).value(), Value::Allow);
        let saved = crate::config::load_from(&file).mcp.policy.rules;
        assert_eq!(saved.iter().map(|r| r.value).collect::<Vec<_>>(), [rule]);
        let mut ended = p.clone();
        ended.end_grant(&vm.r#ref);
        assert_eq!(decide(&look, &mut ended, start).value(), rule, "ended");
        assert_eq!(decide(&look, &mut p, until).value(), rule, "ran out");
    }
}
