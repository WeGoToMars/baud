//! The real app with no window, for tests: [`crate::app`] on Rune's headless runtime, so
//! `init`, `poll` and `on_key` run as in the window, and what other threads send through the
//! app's handle (engine snapshots, posted callbacks) arrives at the next frame, as it would.

use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use baud_core::ConnectionId;
use baud_core::mock::MockProvider;
use baud_engine::Engine;
use rune::{AppHandle, Env, Runtime};

use crate::State;

/// How long a test waits for what should happen. Waits end as soon as it does; this only
/// bounds a failing test, so a loaded machine never fails a passing one.
pub const WAIT: Duration = Duration::from_secs(30);

/// The window's size at launch.
pub const SIZE: (f32, f32) = (1240.0, 740.0);

/// Writes a minimal ISO 9660 image for the app's file picker and probe to open.
pub fn iso_file(dir: &Path, name: &str) -> PathBuf {
    let blocks = 40u32;
    let mut bytes = vec![0; blocks as usize * 2048];
    let descriptor = &mut bytes[0x8000..0x8800];
    descriptor[0] = 1;
    descriptor[1..6].copy_from_slice(b"CD001");
    descriptor[80..84].copy_from_slice(&blocks.to_le_bytes());
    descriptor[128..130].copy_from_slice(&2048u16.to_le_bytes());
    bytes[0x8800..0x8806].copy_from_slice(b"\xffCD001");
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    path
}

/// The app's runtime, with ways to wait for other threads, and the app's handle.
pub struct Rt(Runtime<State>, AppHandle<State>);

/// Starts the app with its desktop profile loader and first-frame startup hook.
pub fn launch(size: (f32, f32)) -> Rt {
    let app = crate::launch_app();
    let handle = app.handle();
    Rt(
        app.headless_runtime_with_on_ready(size, Env::default()),
        handle,
    )
}

/// The app at `size` points, dark, on `engine` if given. As in the window, the engine's
/// snapshots land at every frame, [`Runtime::click`]'s too: a test that sets `state.app` itself
/// while an engine runs gives it `revision = u64::MAX`, or the next snapshot replaces it. The
/// engine's later snapshots are then dropped.
pub fn rt(engine: Option<Engine>, size: (f32, f32)) -> Rt {
    rt_with(engine, size, Default::default)
}

/// [`rt`] with what `load` reads as the connections file.
pub fn rt_with(
    engine: Option<Engine>,
    size: (f32, f32),
    load: impl FnOnce() -> crate::config::Loaded + 'static,
) -> Rt {
    let app = crate::app(move || engine, load);
    let handle = app.handle();
    let post = crate::poster(handle.clone());
    let mut rt = app.headless_runtime(size, Env::default());
    rt.state.post = Some(post);
    Rt(rt, handle)
}

/// The open dialog if it's the one named: `modal!(rt.state, Hardware)` is an
/// `Option<&HardwareForm>`, `modal!(mut s, Hardware)` an `Option<&mut HardwareForm>`.
macro_rules! modal {
    (mut $s:expr, $kind:ident) => {
        match &mut $s.ui.modal {
            crate::Modal::$kind(f) => Some(f),
            _ => None,
        }
    };
    ($s:expr, $kind:ident) => {
        match &$s.ui.modal {
            crate::Modal::$kind(f) => Some(f),
            _ => None,
        }
    };
}
pub(crate) use modal;

/// Seconds from the window's clock to its next wake, if one is armed.
pub fn next_wake(rt: &mut Runtime<State>) -> Option<f64> {
    let mut now = 0.0;
    rt.update(|_, tx| now = tx.clock());
    Some(rt.wake_deadline()? - now)
}

/// Draws a frame every 50 ms for `secs` of real time, as a window does while something on it
/// moves (the pointer, the guest's screen), calling `each` after each frame.
pub fn busy(rt: &mut Runtime<State>, secs: f64, mut each: impl FnMut(&mut Runtime<State>)) {
    let start = Instant::now();
    while start.elapsed().as_secs_f64() < secs {
        std::thread::sleep(Duration::from_millis(50));
        rt.frame(0.05);
        each(rt);
    }
}

/// [`rt`] on an engine with the demo provider, and the provider.
pub fn demo(size: (f32, f32)) -> (Rt, Arc<MockProvider>) {
    let engine = Engine::new();
    let mock = MockProvider::demo(ConnectionId::new());
    engine.add_provider(mock.clone());
    (rt(Some(engine), size), mock)
}

/// The accessibility node keyed `key`: its name, description, states.
#[track_caller]
pub fn node(rt: &Runtime<State>, key: &str) -> serde_json::Value {
    fn find(v: &serde_json::Value, key: &str) -> Option<serde_json::Value> {
        if v["key"] == key {
            return Some(v.clone());
        }
        let children = v["children"].as_array()?;
        children.iter().find_map(|c| find(c, key))
    }
    let Some(node) = find(&rt.accessibility_json(), key) else {
        panic!("{key} in the tree")
    };
    node
}

/// The states of the node keyed `key`, such as "disabled" and "checked".
#[track_caller]
pub fn states(rt: &Runtime<State>, key: &str) -> Vec<String> {
    let states = node(rt, key)["states"].as_array().cloned();
    let states = states.unwrap_or_default().into_iter();
    states
        .filter_map(|s| s.as_str().map(str::to_owned))
        .collect()
}

/// The text of the element keyed `key`, if it's shown.
pub fn shown_text(rt: &Runtime<State>, key: &str) -> Option<String> {
    let e = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some(key) && !e.exiting);
    e?.text
}

impl Rt {
    /// Drives the app until a UI observation holds, including the frame that displays it.
    #[track_caller]
    pub fn wait_for(&mut self, what: &str, visible: impl Fn(&Runtime<State>) -> bool) {
        let deadline = Instant::now() + WAIT;
        self.frame(0.0);
        while !visible(self) {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(1));
            self.frame(1.0 / 60.0);
        }
    }

    /// The app's handle, as other threads update the app through it.
    pub fn handle(&self) -> AppHandle<State> {
        self.1.clone()
    }

    /// Draws frames, which take what other threads sent, until `done` holds, then draws one
    /// more. A timeout names `what`.
    #[track_caller]
    pub fn pump_until(&mut self, what: &str, done: impl Fn(&State) -> bool) {
        let deadline = Instant::now() + WAIT;
        while !done(&self.state) {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(1));
            self.frame(1.0 / 60.0);
        }
        self.frame(1.0 / 60.0);
    }
}

impl Deref for Rt {
    type Target = Runtime<State>;

    fn deref(&self) -> &Runtime<State> {
        &self.0
    }
}

impl DerefMut for Rt {
    fn deref_mut(&mut self) -> &mut Runtime<State> {
        &mut self.0
    }
}
