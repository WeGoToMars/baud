use std::path::PathBuf;

use baud_core::PowerOp;
use toml_edit::DocumentMut;

use super::*;
use crate::config::load_from;

/// What baud writes: the mode, each connection's mode and the rules, among the owner's own
/// lines and comments, which stay. Read back, it's the same settings.
#[test]
fn settings_are_written_among_the_owners_lines() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("connections.toml");
    let before = r#"# my lab
[mcp]
enabled = true # the server
mode = "ask" # the first mode

# Written by baud.
[[mcp.rule]]
key = "delete"
value = "deny"
scope = "all"

[capture]
include_pointer = false # for demos
"#;
    std::fs::write(&file, before).unwrap();
    let mut p = load_from(&file).mcp.policy;
    let lab = ConnectionId::stable("lab");
    let vm = ObjectRef::new(lab, ObjectKind::Vm, "qemu/100");
    _ = p.set_connection_mode(lab, Some(Mode::Full));
    let name = "ubuntu-22".to_owned();
    let machine = Scope::Machine {
        vm,
        identity: Some(1_764_921_600),
        name,
    };
    _ = p.set_rule(Key::Power(PowerOp::Off), machine, Some(Value::Allow));
    p.set_mode(Mode::ApproveMost)().unwrap();
    let id = lab.0;
    let expected = format!(
        r#"# my lab
[mcp]
enabled = true # the server
mode = "approve-most" # the first mode

# Written by baud.
[[mcp.rule]]
key = "delete"
value = "deny"
scope = "all"

[[mcp.rule]]
key = "power_off"
value = "allow"
scope = "vm"
connection = "{id}"
vm = "qemu/100"
name = "ubuntu-22"
identity = 1764921600

[mcp.connection_modes]
{id} = "full"

[capture]
include_pointer = false # for demos
"#
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), expected);
    let back = load_from(&file);
    assert!(back.problems.is_empty(), "{:?}", back.problems);
    let mut back = back.mcp.policy;
    assert_eq!(
        (back.mode, &back.connection_modes),
        (p.mode, &p.connection_modes)
    );
    assert_eq!(back.rules, p.rules);
    for rule in p.rules {
        back.set_rule(rule.key, rule.scope, None)().unwrap();
    }
    let cleared = std::fs::read_to_string(&file).unwrap();
    assert!(!cleared.contains("[[mcp.rule]]"));
    assert!(cleared.contains("include_pointer = false # for demos"));
    assert!(load_from(&file).mcp.policy.rules.is_empty());
}

/// What baud can't read in `[mcp]` is reported and the rest still read, but agents start at
/// Read only everywhere with no connection's own mode and only the rules that block, and baud
/// writes nothing over the file.
/// Once it reads whole, an entry the owner adds by hand while baud runs stays when baud writes.
#[test]
fn what_cant_be_read_starts_agents_at_read_only() {
    let lab = ConnectionId::stable("lab").0;
    let good = format!(
        "[mcp]\nmode = \"full\"\n\n[mcp.connection_modes]\n{lab} = \"full\"\n\n[[mcp.rule]]\nkey = \"power_off\"\nvalue = \"allow\"\nscope = \"all\"\n"
    );
    let hibernate = "\n[[mcp.rule]]\nkey = \"hibernate\"\nvalue = \"allow\"\nscope = \"all\"\n";
    let shout = lab.to_string().to_uppercase();
    let text = format!(
        "[mcp]\nmode = \"yolo\"\n\n[mcp.connection_modes]\n{lab} = \"full\"\nnot-an-id = \"full\"\n{shout} = \"read-only\"\n\n[[mcp.rule]]\nkey = \"power_off\"\nvalue = \"deny\"\nscope = \"all\"\n{hibernate}\n[[mcp.rule]]\nkey = \"delete\"\nvalue = \"allow\"\nscope = \"vm\"\nconnection = \"{lab}\"\n\n[[mcp.rule]]\nkey = \"rename\"\nvalue = \"allow\"\nscope = \"all\"\n\n[[mcp.rule]]\nkey = \"power_off\"\nvalue = \"allow\"\nscope = \"all\"\n"
    );
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("connections.toml");
    std::fs::write(&file, &text).unwrap();
    let loaded = load_from(&file);
    let (mut p, problems) = (loaded.mcp.policy, loaded.problems);
    assert_eq!((p.mode, p.connection_modes.len()), (Mode::ReadOnly, 0));
    let keys: Vec<_> = p.rules.iter().map(|r| r.key).collect();
    assert_eq!(
        keys,
        [Key::Power(PowerOp::Off)],
        "only the rules that block"
    );
    assert_eq!(problems.len(), 6, "{problems:?}");
    assert!(
        problems[0].contains("mode") && problems[2].contains(&shout),
        "lab's twice"
    );
    assert!(problems[4].contains("mcp.rule 3"));
    assert!(
        problems[5].starts_with("mcp.rule 5: another rule"),
        "a second power_off"
    );
    assert_eq!(loaded.mcp.unreadable, problems);
    _ = p.set_rule(Key::Delete, Scope::All, Some(Value::Deny));
    p.save()().unwrap();
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        text,
        "written over"
    );

    std::fs::write(&file, &good).unwrap();
    let loaded = load_from(&file);
    assert_eq!(loaded.problems, Vec::<String>::new());
    let mut p = loaded.mcp.policy;
    assert_eq!((p.mode, p.connection_modes.len()), (Mode::Full, 1));
    std::fs::write(&file, good + hibernate).unwrap();
    _ = p.set_rule(Key::Delete, Scope::All, Some(Value::Deny));
    p.save()().unwrap();
    let again = load_from(&file);
    assert_eq!(
        again.problems.len(),
        1,
        "the rule added by hand: {:?}",
        again.problems
    );
    let denies = p.rules.iter().filter(|r| r.value == Value::Deny).cloned();
    assert_eq!(again.mcp.policy.rules, denies.collect::<Vec<_>>());
}

/// An inline `rule = [{…}]` list reads as `[[mcp.rule]]` tables, and baud writes it back as
/// them.
#[test]
fn inline_rules_read_as_tables() {
    let text = "[mcp]\nmode = \"full\"\nrule = [{ key = \"delete\", value = \"deny\", scope = \"all\" }, { key = \"power_off\", value = \"ask\", scope = \"all\" }]\n";
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("connections.toml");
    std::fs::write(&file, text).unwrap();
    let loaded = load_from(&file);
    assert_eq!(loaded.problems, Vec::<String>::new());
    let mut p = loaded.mcp.policy;
    let keys: Vec<_> = p.rules.iter().map(|r| r.key).collect();
    assert_eq!(
        (p.mode, keys),
        (Mode::Full, vec![Key::Delete, Key::Power(PowerOp::Off)])
    );
    _ = p.set_rule(Key::Rename, Scope::All, Some(Value::Allow));
    p.save()().unwrap();
    let again = load_from(&file);
    assert_eq!((again.problems.len(), again.mcp.policy.rules), (0, p.rules));
}

/// The server's settings as written by hand: each one, a relative token file, and the wrong
/// values and unknown keys, which are reported; a wrong value keeps its default.
#[test]
fn reads_each_setting_and_reports_wrong_values() {
    let read = |text: &str| {
        let doc: DocumentMut = text.parse().unwrap();
        let mut problems = Vec::new();
        let s = read(&doc, Path::new("/cfg/connections.toml"), &mut problems);
        (s, problems)
    };
    let mut defaults = Settings::default();
    defaults.policy.file = Some(PathBuf::from("/cfg/connections.toml"));
    defaults.saved = defaults.policy.clone();
    let text = "[mcp]\nenabled = true\nport = 22831\ntoken_file = \"secrets/mcp\"\n";
    let expected = Settings {
        enabled: true,
        port: 22831,
        token_file: Some(PathBuf::from("/cfg/secrets/mcp")),
        ..defaults.clone()
    };
    assert_eq!(read(text), (expected, vec![]));

    let (s, problems) = read("[mcp]\nenabled = \"yes\"\nport = 0\nhide = true\n");
    let policy = Policy {
        mode: Mode::ReadOnly,
        ..Policy::default()
    };
    let fallback = Settings {
        policy: policy.clone(),
        saved: policy,
        unreadable: problems.clone(),
        ..Settings::default()
    };
    assert_eq!(s, fallback, "Read only, and nothing written");
    assert_eq!(problems.len(), 3, "{problems:?}");
    assert_eq!(problems[2], "In [mcp], hide isn't an agent server setting");
}

/// The token is the file's text, trimmed; a file others can read is refused, so a token
/// another user could copy never opens the server.
#[test]
fn reads_the_token_and_refuses_a_file_others_can_read() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("token");
    std::fs::write(&file, "  s3cret-token\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let set = |mode| std::fs::set_permissions(&file, PermissionsExt::from_mode(mode));
        set(0o640).unwrap();
        let refused = read_token(&file).unwrap_err();
        assert!(refused.contains("chmod 600"), "{refused}");
        set(0o600).unwrap();
    }
    assert_eq!(read_token(&file).unwrap(), "s3cret-token");
    std::fs::write(&file, "\n").unwrap();
    assert!(read_token(&file).unwrap_err().contains("empty"));
}

/// A save writes only what baud changed: a rule, a mode and a connection's mode the owner wrote
/// by hand since launch stay, and so does the comment above a rule baud changes.
#[test]
fn a_save_keeps_what_the_owner_changed_by_hand() {
    let lab = ConnectionId::stable("lab").0;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("connections.toml");
    let rule = |note: &str, key: &str, value: &str| {
        format!("\n# {note}\n[[mcp.rule]]\nkey = \"{key}\"\nvalue = \"{value}\"\nscope = \"all\"\n")
    };
    let (rename, off) = (
        rule("names", "rename", "allow"),
        rule("power", "power_off", "ask"),
    );
    std::fs::write(&file, format!("[mcp]\nmode = \"full\"\n{rename}{off}")).unwrap();
    let mut p = load_from(&file).mcp.policy;
    let modes = format!("\n[mcp.connection_modes]\n{lab} = \"read-only\"\n");
    let delete = rule("mine", "delete", "deny");
    let head = "[mcp]\nmode = \"ask\"\n";
    // One of the rules baud read at launch, too.
    let off = rule("power", "power_off", "deny");
    std::fs::write(&file, format!("{head}{rename}{off}{delete}{modes}")).unwrap();
    p.set_rule(Key::Rename, Scope::All, Some(Value::Deny))().unwrap();
    let renamed = rule("names", "rename", "deny");
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        format!("{head}{renamed}{off}{delete}{modes}")
    );
}

/// Rules the owner wrote in a form baud can't read stop a save instead of going: one may block.
#[test]
fn a_save_never_drops_rules_it_cant_read() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("connections.toml");
    std::fs::write(&file, "[mcp]\nmode = \"full\"\n").unwrap();
    let mut p = load_from(&file).mcp.policy;
    let one = "[mcp]\nmode = \"full\"\n\n[mcp.rule]\nkey = \"delete\"\nvalue = \"deny\"\nscope = \"all\"\n";
    std::fs::write(&file, one).unwrap();
    let why = p.set_rule(Key::Rename, Scope::All, Some(Value::Deny))().unwrap_err();
    assert!(why.contains("[[mcp.rule]]"), "{why}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), one);
}

/// A file baud can't read at all starts agents at Read only too, and a change made then never
/// goes over what the owner wrote, even once they've fixed it.
#[test]
fn a_broken_file_isnt_written_over_once_its_fixed() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("connections.toml");
    let good = "[mcp]\nmode = \"ask\"\n\n[[mcp.rule]]\nkey = \"delete\"\nvalue = \"deny\"\nscope = \"all\"\n";
    std::fs::write(&file, format!("{good}[broken")).unwrap();
    let loaded = load_from(&file);
    assert_eq!(loaded.problems.len(), 1);
    assert_eq!(loaded.mcp.unreadable, loaded.problems);
    let mut p = loaded.mcp.policy;
    assert_eq!(p.mode, Mode::ReadOnly);
    std::fs::write(&file, good).unwrap();
    p.set_mode(Mode::Full)().unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), good);
}
