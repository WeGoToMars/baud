//! macOS: Launch Services, through NSWorkspace. baud.app declares the scheme, so with no other
//! app for it macOS already picks baud. An app is named by its bundle's path.

use std::sync::mpsc;

use block2::RcBlock;
use objc2_app_kit::NSWorkspace;
use objc2_foundation::{NSBundle, NSError, NSString, NSURL};

use super::{Holder, SCHEME, System};

/// baud.app's bundle identifier (`tools/bundle-macos.sh`).
const BUNDLE_ID: &str = "io.github.wegotomars.baud";

pub struct Mac;

/// Whether the app at `app` is baud, wherever that copy of it is.
fn is_baud(app: &NSURL) -> bool {
    let id = NSBundle::bundleWithURL(app).and_then(|b| b.bundleIdentifier());
    id.is_some_and(|id| id.to_string() == BUNDLE_ID)
}

/// `f` on a vmrc:// link, for asking which apps open one.
fn on_link<T>(f: impl FnOnce(&NSURL) -> Option<T>) -> Option<T> {
    let link = NSURL::URLWithString(&NSString::from_str(&format!("{SCHEME}://")))?;
    f(&link)
}

impl System for Mac {
    fn available(&self) -> bool {
        // As Rune checks before it asks: only an .app bundle can be a default app.
        let bundle = NSBundle::mainBundle();
        let app = bundle.bundlePath().to_string().ends_with(".app");
        app && bundle.bundleIdentifier().is_some()
    }

    fn holder(&self) -> Holder {
        let workspace = NSWorkspace::sharedWorkspace();
        let Some(app) = on_link(|l| workspace.URLForApplicationToOpenURL(l)) else {
            return Holder::Nobody;
        };
        if is_baud(&app) {
            return Holder::Baud;
        }
        let id = app.path().map(|p| p.to_string()).unwrap_or_default();
        let name = std::path::Path::new(&id).file_stem();
        let name = name.map_or_else(|| id.clone(), |n| n.to_string_lossy().into_owned());
        Holder::Other { name, id }
    }

    fn give_back(&self, id: Option<&str>) -> Result<(), String> {
        let workspace = NSWorkspace::sharedWorkspace();
        let app = match id {
            Some(path) => Some(NSURL::fileURLWithPath(&NSString::from_str(path))),
            // Nothing remembered: the first other app that says it opens them.
            None => on_link(|l| {
                let apps = workspace.URLsForApplicationsToOpenURL(l);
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
}
