use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use baud_core::{ObjectKind, ObjectRef};
use baud_engine::AppState;

use rune::ClockChangeKind;

use crate::poll_at;
use crate::testing::{Rt, next_wake, rt};

const DAY: Duration = Duration::from_secs(86_400);
const HOUR: Duration = Duration::from_secs(3600);
/// Tall enough that the inspector shows the lease rows without scrolling.
const TALL: (f32, f32) = (1240.0, 1000.0);

/// The demo with `name` selected, no engine, the clock at `wall`, after `edit` changed its
/// state: `app` and the selected machine.
fn shown(name: &str, wall: SystemTime, edit: impl FnOnce(&mut AppState, &ObjectRef)) -> Rt {
    let mut rt = rt(None, TALL);
    crate::scenes::fill(&mut rt.state);
    let vm = crate::scenes::select(&mut rt.state, name);
    let mut app = (*rt.state.app).clone();
    app.revision += 1;
    edit(&mut app, &vm);
    rt.state.set_app(Arc::new(app));
    rt.state.ui.now = wall;
    rt.invalidate();
    rt.settle_all();
    rt.frame(1.0 / 60.0);
    rt
}

fn says(rt: &Rt, words: &str) -> bool {
    rt.elements()
        .into_iter()
        .filter_map(|e| e.text)
        .any(|t| t == words)
}

/// The notices up, by machine.
fn notices(rt: &Rt) -> Vec<ObjectRef> {
    rt.state
        .ui
        .leases
        .shown
        .iter()
        .map(|n| n.vm.clone())
        .collect()
}

/// Runs the app's `poll` with the wall clock at `wall`.
fn poll(rt: &mut Rt, wall: SystemTime) {
    rt.update(|s, tx| {
        poll_at(s, Instant::now(), wall, tx);
    });
    rt.frame(1.0 / 60.0);
}

/// A lease that drops under a day while the app runs gets its notice then, and the app asks
/// to be woken for it, also while sooner wakes run the polls; someone else's machine gets
/// none.
#[test]
fn a_lease_dropping_under_a_day_gets_a_notice_then() {
    let wall = SystemTime::now();
    let mut rt = shown("ubuntu-26", wall, |app, vm| {
        lease_ends(app, vm, wall + DAY + Duration::from_secs(30));
    });
    let vm = rt.state.selected().unwrap().vm.r#ref.clone();
    poll(&mut rt, wall);
    assert!(notices(&rt).is_empty(), "a day and half a minute left");
    // Past what's still moving on screen: the next wake is when it drops under a day, before
    // the minute's tick.
    for _ in 0..5 {
        rt.frame(1.0);
    }
    let next = next_wake(&mut rt);
    assert!(next.is_some_and(|w| w < 45.0), "a wake for it: {next:?}");
    poll(&mut rt, wall + Duration::from_secs(31));
    assert_eq!(notices(&rt), std::slice::from_ref(&vm), "under a day now");

    // Polls that sooner wakes bring each check the leases.
    let mut rt = shown("ubuntu-26", wall, |app, vm| {
        lease_ends(app, vm, wall + DAY + Duration::from_secs(3600));
    });
    let vm = rt.state.selected().unwrap().vm.r#ref.clone();
    for secs in std::iter::once(0).chain((3500..3600).step_by(5)) {
        poll(&mut rt, wall + Duration::from_secs(secs));
        assert!(notices(&rt).is_empty(), "{secs} s on");
    }
    poll(&mut rt, wall + Duration::from_secs(3605));
    assert_eq!(notices(&rt), std::slice::from_ref(&vm), "under a day now");

    // Someone else's lease, under a day: no notice.
    let mut rt = shown("ubuntu-26", wall, |app, vm| {
        let vapp = app.row(vm).and_then(|r| r.vm.group.clone());
        let mut rows = app.vms().to_vec();
        for r in rows.iter_mut().filter(|r| r.vm.group == vapp) {
            r.vm.owned_by_me = Some(false);
        }
        app.set_vms(rows);
    });
    poll(&mut rt, wall);
    assert!(notices(&rt).is_empty(), "not the user's");
}

/// Gives `vm` alone a lease, ending `at`.
fn lease_ends(app: &mut AppState, vm: &ObjectRef, at: SystemTime) {
    let mut rows = app.vms().to_vec();
    for r in rows.iter_mut() {
        let kind = baud_core::ExpiryKind::StorageLease;
        r.vm.expiry = (&r.vm.r#ref == vm).then_some(baud_core::Expiry { at, kind });
    }
    app.set_vms(rows);
}

/// A vApp's lease end gets one notice, not one per VM in it; one already run out at start
/// gets its notice too, saying so.
#[test]
fn a_vapps_lease_gets_one_notice_and_a_run_out_one_says_so() {
    let wall = SystemTime::now();
    let ended = baud_core::Expiry {
        at: wall - Duration::from_secs(3600),
        kind: baud_core::ExpiryKind::StorageLease,
    };
    let mut rt = shown("ubuntu-26", wall, |app, vm| {
        let vapp = baud_core::VmGroup {
            r#ref: ObjectRef::new(vm.conn, ObjectKind::VmGroup, "urn:vcloud:vapp:lab"),
            name: "lab".into(),
        };
        let mut rows = app.vms().to_vec();
        for r in rows.iter_mut() {
            let in_it = ["ubuntu-26", "agentbox"].contains(&r.vm.name.as_str());
            r.vm.expiry = in_it.then(|| ended.clone());
            r.vm.group = in_it.then(|| vapp.clone());
            r.vm.owned_by_me = Some(true);
        }
        app.set_vms(rows);
    });
    poll(&mut rt, wall);
    assert_eq!(notices(&rt).len(), 1, "one per lease end");
    rt.settle_all();
    rt.frame(1.0 / 60.0);
    assert!(says(&rt, "Lease ran out"));
}

/// Moves `vm`'s lease end to `at`, as a renewal does.
fn renew(rt: &mut Rt, vm: &ObjectRef, at: SystemTime) {
    let mut app = (*rt.state.app).clone();
    app.revision += 1;
    lease_ends(&mut app, vm, at);
    rt.state.set_app(Arc::new(app));
    rt.frame(1.0 / 60.0);
}

/// The system set the clock to `at`, as NTP or the owner would, or the computer woke then.
fn clock_set(rt: &mut Rt, at: SystemTime) {
    rt.set_wall_time(at);
    rt.notify_clock_change(ClockChangeKind::SystemClockAdjusted);
    rt.frame(1.0 / 60.0);
}

/// Checks that the next wake is `secs` away, or up to 5 s less.
#[track_caller]
fn wakes_in(rt: &mut Rt, secs: f64) {
    let next = next_wake(rt);
    assert!(
        next.is_some_and(|w| (secs - 5.0..=secs).contains(&w)),
        "a wake in {secs} s: {next:?}"
    );
}

/// Lease notices on the wall clock, with the window hidden: one wake for the next notice,
/// moved later by a clock set back and brought on at once by one set forward or a wake from
/// sleep. A notice that comes during a dialog waits for the dialog to close and the window to
/// show. Each lease end gets one notice, however the clock moves, and once up it doesn't keep
/// waking the window. A renewal takes the notice down and moves the wake to the new end.
#[test]
fn lease_notices_follow_the_wall_clock() {
    let base = SystemTime::now();
    let end = base + DAY + HOUR;
    let mut rt = shown("ubuntu-26", base, |app, vm| lease_ends(app, vm, end));
    let vm = rt.state.selected().unwrap().vm.r#ref.clone();
    // Hidden: no minute tick either, so the only wake is the lease's.
    rt.set_live_visible(false);
    clock_set(&mut rt, base);
    assert!(notices(&rt).is_empty());
    wakes_in(&mut rt, HOUR.as_secs_f64());

    // Set back an hour: the wake moves an hour later, and the old time passes quietly.
    clock_set(&mut rt, base - HOUR);
    wakes_in(&mut rt, 2.0 * HOUR.as_secs_f64());
    rt.frame(HOUR.as_secs_f64());
    assert!(notices(&rt).is_empty(), "still over a day left");

    // A dialog is up when the clock jumps two hours on: the notice comes at once, held.
    rt.state.ui.modal = crate::Modal::LinkHandler("VMware Remote Console".into());
    clock_set(&mut rt, base + 2 * HOUR);
    assert_eq!(notices(&rt), std::slice::from_ref(&vm), "under a day now");
    let next = next_wake(&mut rt);
    assert!(next.is_none_or(|w| w >= 1.0), "no wake loop: {next:?}");
    rt.set_live_visible(true);
    rt.settle_all();
    rt.frame(1.0 / 60.0);
    assert!(!says(&rt, "Lease ends soon"), "it waits for the dialog");
    rt.state.ui.modal = crate::Modal::None;
    rt.settle_all();
    rt.frame(1.0 / 60.0);
    assert!(says(&rt, "Lease ends soon"));

    // Renewed for a week while its notice is up: the notice goes, and the wake waits for the
    // new end's last day, which gets a notice of its own.
    rt.set_live_visible(false);
    let renewed = base + 7 * DAY;
    renew(&mut rt, &vm, renewed);
    assert!(notices(&rt).is_empty(), "renewed");
    let left = (renewed - DAY).duration_since(base + 2 * HOUR).unwrap();
    wakes_in(&mut rt, left.as_secs_f64());
    let last_day = renewed - DAY + Duration::from_secs(1);
    clock_set(&mut rt, last_day);
    assert_eq!(
        notices(&rt),
        std::slice::from_ref(&vm),
        "the new end's notice"
    );

    // The clock set back a day and forward again: still one notice, and none once dismissed.
    clock_set(&mut rt, last_day - DAY);
    clock_set(&mut rt, last_day);
    assert_eq!(notices(&rt).len(), 1, "one notice per lease end");
    rt.state.ui.leases.shown.clear();
    clock_set(&mut rt, last_day - DAY);
    clock_set(&mut rt, last_day);
    assert!(notices(&rt).is_empty(), "dismissed stays dismissed");
}
