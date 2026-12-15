//! macOS: giving vmrc:// links back where Rune can't, through NSWorkspace. baud 0.2.0 saved the
//! app that had them by its bundle's path, and with nothing saved they go to another app that
//! says it opens them.

use std::sync::mpsc;

use block2::RcBlock;
use objc2_app_kit::NSWorkspace;
use objc2_foundation::{NSBundle, NSError, NSString, NSURL};

use super::{APP_ID, SCHEME};

/// Whether the app at `app` is baud, wherever that copy of it is.
fn is_baud(app: &NSURL) -> bool {
    let id = NSBundle::bundleWithURL(app).and_then(|b| b.bundleIdentifier());
    id.is_some_and(|id| id.to_string() == APP_ID)
}

/// Gives the links to the app bundle at `path`, or with `None` to the first other app that says
/// it opens them.
pub fn give_back(path: Option<&str>) -> Result<(), String> {
    if cfg!(test) || rune::is_headless() {
        return Err("This run doesn't change the system's apps.".into());
    }
    let workspace = NSWorkspace::sharedWorkspace();
    let app = match path {
        Some(path) => Some(NSURL::fileURLWithPath(&NSString::from_str(path))),
        None => NSURL::URLWithString(&NSString::from_str(&format!("{SCHEME}://"))).and_then(|l| {
            let apps = workspace.URLsForApplicationsToOpenURL(&l);
            apps.iter().find(|a| !is_baud(a))
        }),
    };
    let app = app.ok_or("No other app opens vmrc:// links.")?;
    let (tx, rx) = mpsc::channel();
    // macOS may ask the user first; the answer comes on a queue of its own.
    let done = RcBlock::new(move |error: *mut NSError| _ = tx.send(error.is_null()));
    let scheme = NSString::from_str(SCHEME);
    workspace.setDefaultApplicationAtURL_toOpenURLsWithScheme_completionHandler(
        &app,
        &scheme,
        Some(&done),
    );
    drop(done);
    match rx.recv() {
        Ok(true) => Ok(()),
        _ => Err("macOS didn't change the app for vmrc:// links.".into()),
    }
}
