//! The window model's transitions on consoles with no connection: which window shows which
//! console, and which windows are open.

use std::collections::HashSet;

use baud_core::{ConnectionId, ObjectKind, ObjectRef};
use rune::{SharedWindowSpec, el};

use super::hosts::{move_to_window, reorder, step};
use super::*;
use crate::testing::{Rt, SIZE, rt};

/// A console for a machine of its own, named `name`, with no connection.
pub fn console_for(name: &str) -> Console {
    let vm = ObjectRef::new(ConnectionId::new(), ObjectKind::Vm, name);
    Console::new(vm, name.to_owned())
}

/// Every console in a slot is in exactly one window, every window shows one of its tabs, a PiP
/// has one tab, window keys are unique, and the windows open are the model's.
#[track_caller]
pub fn check(rt: &mut Rt) {
    rt.frame(0.0);
    let s = &rt.state;
    let w = &s.ui.console_windows;
    let mut hosted = HashSet::new();
    for h in w.hosts() {
        assert!(
            h.tabs.contains(&h.active),
            "{} shows one of its tabs",
            h.key
        );
        assert!(
            h.mode == Mode::PopOut || h.tabs.len() == 1,
            "{} is a PiP",
            h.key
        );
        for &i in &h.tabs {
            assert!(
                w.slots[i].is_some(),
                "{} lists slot {i}, which is empty",
                h.key
            );
            assert!(hosted.insert(i), "slot {i} is in one window");
        }
    }
    for (i, c) in consoles(s) {
        assert!(hosted.contains(&i), "{} is in a window", c.name);
    }
    let mut keys: Vec<&str> = w.hosts().iter().map(|h| h.key.as_str()).collect();
    keys.sort_unstable();
    let mut open = rt.shared_window_keys();
    open.sort_unstable();
    assert_eq!(keys, open, "the windows open are the model's");
}

/// The names of window `key`'s consoles in tab order, and the one it shows.
pub fn tabs(rt: &Rt, key: &str) -> (Vec<String>, String) {
    let s = &rt.state;
    let h = s.ui.console_windows.host(key).expect("the window");
    let name = |i: usize| console(s, i).unwrap().name.clone();
    (h.tabs.iter().map(|&i| name(i)).collect(), name(h.active))
}

/// Places a console for `name` in a new pop-out.
pub fn place_new(rt: &mut Rt, name: &str) -> Result<usize, String> {
    let mut placed = None;
    rt.update(|s, tx| placed = Some(place(s, tx, console_for(name))));
    placed.unwrap()
}

fn slot(rt: &Rt, name: &str) -> usize {
    consoles(&rt.state).find(|(_, c)| c.name == name).unwrap().0
}

#[test]
fn moves_keep_every_console_in_one_window() {
    let mut rt = rt(None, SIZE);
    for name in ["a", "b", "c"] {
        place_new(&mut rt, name).unwrap();
    }
    check(&mut rt);
    let (a, b, c) = (slot(&rt, "a"), slot(&rt, "b"), slot(&rt, "c"));
    assert_eq!(
        rt.shared_window_keys(),
        ["console-popout-0", "console-popout-1", "console-popout-2"]
    );

    // Into a's window, beside it and shown: its own window closes.
    rt.update(move |s, _| move_to_window(s, b, "console-popout-0"));
    rt.update(move |s, _| move_to_window(s, c, "console-popout-0"));
    check(&mut rt);
    assert_eq!(rt.shared_window_keys(), ["console-popout-0"]);
    assert_eq!(
        tabs(&rt, "console-popout-0"),
        (svec(["a", "b", "c"]), "c".into())
    );

    let id = |rt: &Rt, i: usize| console(&rt.state, i).unwrap().id.to_string();
    let c_id = id(&rt, c);
    rt.update(move |s, _| reorder(s, "console-popout-0", &c_id, 2, 0));
    // A drop for a tab that isn't where it says changes nothing.
    let b_id = id(&rt, b);
    rt.update(move |s, _| reorder(s, "console-popout-0", &b_id, 0, 2));
    assert_eq!(
        tabs(&rt, "console-popout-0"),
        (svec(["c", "a", "b"]), "c".into())
    );
    rt.update(|s, _| step(s, "console-popout-0", -1));
    assert_eq!(tabs(&rt, "console-popout-0").1, "b");
    rt.update(|s, _| step(s, "console-popout-0", 1));
    assert_eq!(tabs(&rt, "console-popout-0").1, "c");

    // Out into windows of their own: a new key each time, never one used before.
    rt.update(move |s, tx| detach(s, tx, a));
    rt.update(move |s, tx| pip(s, tx, Place::Slot(b)));
    check(&mut rt);
    assert_eq!(
        rt.shared_window_keys(),
        ["console-popout-0", "console-popout-3", "console-pip-4"]
    );
    assert_eq!(tabs(&rt, "console-popout-0"), (svec(["c"]), "c".into()));
    // The last tab can't leave its window that way.
    rt.update(move |s, tx| detach(s, tx, c));
    assert_eq!(rt.shared_window_keys().len(), 3);

    // A PiP comes back as a pop-out of its own.
    rt.update(move |s, tx| pop_out(s, tx, Place::Slot(b)));
    rt.update(move |s, _| move_to_window(s, b, "console-popout-3"));
    check(&mut rt);
    assert_eq!(
        tabs(&rt, "console-popout-3"),
        (svec(["a", "b"]), "b".into())
    );

    // Closing the shown tab shows its neighbor; closing the last closes the window.
    rt.update(move |s, _| close(s, b));
    assert_eq!(tabs(&rt, "console-popout-3"), (svec(["a"]), "a".into()));
    rt.update(move |s, _| close(s, a));
    check(&mut rt);
    assert_eq!(rt.shared_window_keys(), ["console-popout-0"]);
    assert!(console(&rt.state, c).is_some());
}

/// Every slot can be in one window, leaving no slot for a fifth console; moving still works.
#[test]
fn the_slots_count_consoles_not_windows() {
    let mut rt = rt(None, SIZE);
    for name in ["a", "b", "c", "d"] {
        place_new(&mut rt, name).unwrap();
    }
    let [b, c, d] = ["b", "c", "d"].map(|n| slot(&rt, n));
    for i in [b, c, d] {
        rt.update(move |s, _| move_to_window(s, i, "console-popout-0"));
    }
    check(&mut rt);
    assert_eq!(rt.shared_window_keys(), ["console-popout-0"]);
    assert_eq!(place_new(&mut rt, "e"), Err("a, b, c, d".into()));
    rt.update(move |s, tx| detach(s, tx, c));
    rt.update(move |s, tx| pip(s, tx, Place::Slot(d)));
    check(&mut rt);
    assert_eq!(rt.shared_window_keys().len(), 3);
}

/// A window that can't open gives its console back: to its old tab, with that window's
/// selection as it was, or to a window of its own when its old one has gone. A console that had
/// nowhere else ends.
#[test]
fn a_window_that_fails_to_open_puts_its_console_back() {
    let mut rt = rt(None, SIZE);
    for name in ["a", "b"] {
        place_new(&mut rt, name).unwrap();
    }
    let (a, b) = (slot(&rt, "a"), slot(&rt, "b"));
    rt.update(move |s, _| move_to_window(s, b, "console-popout-0"));
    rt.update(move |s, _| select(s, a));
    check(&mut rt);

    // Another window holds the key the next one gets, so Rune refuses it.
    let squat = |rt: &mut Rt, mode: &str| {
        let key = format!("console-{mode}-{}", rt.state.ui.console_windows.opened());
        rt.update(move |_, tx| {
            let spec = SharedWindowSpec::<State>::new(key, "squat", (100.0, 100.0), |_, _| el());
            tx.open_shared_window(spec);
        });
        rt.frame(0.0);
    };
    squat(&mut rt, "pip");
    rt.update(move |s, tx| pip(s, tx, Place::Slot(a)));
    rt.frame(0.0);
    rt.frame(0.0);
    assert_eq!(
        tabs(&rt, "console-popout-0"),
        (svec(["a", "b"]), "a".into())
    );
    assert!(rt.state.ui.console_windows.hosts().len() == 1);

    // Its only tab leaving closes the window it was in: it gets a pop-out of its own.
    rt.update(move |s, _| close(s, b));
    squat(&mut rt, "pip");
    rt.update(move |s, tx| pip(s, tx, Place::Slot(a)));
    rt.frame(0.0);
    rt.frame(0.0);
    let w = &rt.state.ui.console_windows;
    assert_eq!(w.hosts().len(), 1);
    assert_eq!(w.hosts()[0].mode, Mode::PopOut);
    assert_eq!(w.hosts()[0].tabs, [a]);

    // A console with nowhere to go back to ends.
    squat(&mut rt, "popout");
    let c = place_new(&mut rt, "c").unwrap();
    rt.frame(0.0);
    rt.frame(0.0);
    assert!(console(&rt.state, c).is_none());
    assert!(console(&rt.state, a).is_some());
}

/// A recording moves out of the main pane for another console. When its window can't open, it
/// takes the main pane back, and the other console closes.
#[test]
fn a_recording_whose_window_fails_to_open_carries_on() {
    let mut rt = rt(None, SIZE);
    let dir = tempfile::tempdir().unwrap();
    let mut a = console_for("a");
    a.recording = Some(crate::ffmpeg::tests::idle(dir.path()));
    let b = console_for("b");
    let key = format!("console-popout-{}", rt.state.ui.console_windows.opened());
    rt.update(move |_, tx| {
        let spec = SharedWindowSpec::<State>::new(key, "squat", (100.0, 100.0), |_, _| el());
        tx.open_shared_window(spec);
    });
    rt.frame(0.0);
    rt.update(move |s, tx| {
        s.ui.console = Some(a);
        assert_eq!(keep_recording(s), None);
        s.ui.console = Some(b);
        reap(s, tx);
    });
    rt.frame(0.0);
    rt.frame(0.0);
    let main = rt.state.ui.console.as_ref().expect("a console");
    assert_eq!(main.name, "a");
    assert!(main.recording.is_some(), "it still records");
    assert_eq!(consoles(&rt.state).count(), 0);
    assert!(rt.state.ui.console_windows.hosts().is_empty());
}

fn svec<const N: usize>(names: [&str; N]) -> Vec<String> {
    names.map(str::to_owned).to_vec()
}

/// Open in a tab: with no window to go to, a new one; else a tab in the one asked for. A link's
/// console stays out of the main pane.
#[test]
fn the_main_console_moves_into_a_tab() {
    let mut rt = rt(None, SIZE);
    let to_main_pane = |rt: &mut Rt, name: &str| {
        let c = console_for(name);
        rt.update(move |s, _| s.ui.console = Some(c));
    };
    to_main_pane(&mut rt, "a");
    rt.update(|s, tx| to_tab(s, tx, None));
    to_main_pane(&mut rt, "b");
    rt.update(|s, tx| to_tab(s, tx, Some("console-popout-0")));
    check(&mut rt);
    assert!(rt.state.ui.console.is_none());
    assert_eq!(
        tabs(&rt, "console-popout-0"),
        (svec(["a", "b"]), "b".into())
    );

    place_new(&mut rt, "c").unwrap();
    to_main_pane(&mut rt, "d");
    rt.update(|s, tx| to_tab(s, tx, Some("console-popout-0")));
    // A window that has gone since the menu showed takes nothing.
    to_main_pane(&mut rt, "e");
    rt.update(|s, tx| to_tab(s, tx, Some("console-popout-9")));
    check(&mut rt);
    assert_eq!(tabs(&rt, "console-popout-0").0, svec(["a", "b", "d"]));
    assert_eq!(
        rt.state.ui.console.as_ref().map(|c| c.name.as_str()),
        Some("e")
    );

    let c = slot(&rt, "c");
    rt.update(move |s, _| console_mut(s, c).unwrap().rowless = true);
    rt.update(move |s, tx| to_main(s, tx, c));
    check(&mut rt);
    assert!(
        console(&rt.state, c).is_some(),
        "a link's console stays in its window"
    );
    let d = slot(&rt, "d");
    rt.update(move |s, tx| to_main(s, tx, d));
    check(&mut rt);
    assert_eq!(
        rt.state.ui.console.as_ref().map(|c| c.name.as_str()),
        Some("d")
    );
    assert_eq!(
        tabs(&rt, "console-popout-0"),
        (svec(["a", "b"]), "b".into())
    );
}
