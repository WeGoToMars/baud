//! Live check against a Cloud Director lab, run by hand. A link shaped like the portal's opens
//! its console in the app, as "Launch VM Remote Console" opens VMware Remote Console.

use std::panic::{AssertUnwindSafe, catch_unwind};

use baud_console::ConsoleStatus::{self, Disconnected};
use baud_console::{ConsoleSession, DisconnectReason};
use baud_core::{ConsoleEndpoint, NewVm, ObjectRef, PowerOp, Provider, VmSource};
use baud_engine::Engine;
use secrecy::{ExposeSecret, SecretString};

use super::{open_link, wait_in_window};
use crate::mcp::tests::lab::{ended, fail, remove};
use crate::mcp::tests::lab_profile;
use crate::testing::{SIZE, rt_with, shown_text};

/// The scratch VM this run makes and deletes.
const NAME: &str = "baud-test-vmrc-c";

/// A blank scratch VM, powered on, gets a console ticket from the API, put in the link Cloud
/// Director's portal hands VMware Remote Console. Handed to the app, which holds no connection
/// and so reads no other machine, the link opens a console window that reaches the guest's
/// first frame. The same link again: the proxy refuses the used ticket, and the window says the
/// link works once. Nothing of the ticket, the link or the server's words is printed.
/// `BAUD_VCD_VMRC_APP=1` allows making and deleting the VM in the VDC `BAUD_VCD_VDC` names.
#[test]
#[ignore = "needs a Cloud Director lab; run by hand"]
fn a_portal_link_opens_its_console_window_on_the_lab() {
    let allowed = std::env::var("BAUD_VCD_VMRC_APP").is_ok_and(|v| v == "1");
    assert!(
        allowed,
        "set BAUD_VCD_VMRC_APP=1: this makes and deletes {NAME}"
    );
    let vdc = std::env::var("BAUD_VCD_VDC").unwrap_or_default();
    assert!(!vdc.is_empty(), "set BAUD_VCD_VDC to the VDC to make it in");
    let dir = tempfile::tempdir().unwrap();
    let tokio = tokio::runtime::Runtime::new().unwrap();
    let signed_in = tokio.block_on(crate::config::connect(lab_profile("vcd", dir.path())));
    let p = signed_in.unwrap_or_else(|e| panic!("sign-in: {}", e.user_message()));
    let made = tokio.block_on(make(&*p, &vdc));
    let vm = made.unwrap_or_else(|e| panic!("{NAME}: {}", e.user_message()));
    println!("made {NAME}");
    let run = catch_unwind(AssertUnwindSafe(|| open_in_app(&tokio, &*p, &vm)));
    let removed = tokio.block_on(remove(&*p, &vm, NAME));
    let removed = removed.map_err(|e| e.user_message());
    let listed = tokio
        .block_on(p.list_vms(true))
        .map_err(|e| e.user_message());
    let left = listed.map(|vms| vms.iter().filter(|v| v.name == NAME).count());
    println!("deleted {NAME}: {removed:?}; VMs named {NAME} listed after: {left:?}");
    let _ = tokio.block_on(p.logout());
    println!("signed out");
    assert!(run.is_ok(), "the app's part failed: see above");
    assert!(removed.is_ok() && left == Ok(0), "clean up");
}

/// Makes the scratch VM, off, in the VDC whose id ends with `vdc`. Stops if one exists already.
async fn make(p: &dyn Provider, vdc: &str) -> baud_core::Result<ObjectRef> {
    if p.list_vms(true).await?.iter().any(|v| v.name == NAME) {
        return Err(fail("one is there already; not touching it"));
    }
    let make = p.provisioning().ok_or_else(|| fail("no provisioning"))?;
    let places = make.options().await?.places;
    let place = places
        .into_iter()
        .find(|pl| pl.r#ref.id.as_str().ends_with(vdc));
    let place = place.ok_or_else(|| fail("nowhere to make it"))?;
    let spec = NewVm {
        name: NAME.into(),
        place: place.r#ref,
        storage: None,
        network: None,
        cpus: Some(1),
        memory_mib: Some(512),
        guest_os: Some("ubuntu64Guest".into()),
        firmware: None,
        nested_virtualization: false,
        source: VmSource::Blank {
            disk_gib: 1,
            iso: None,
        },
        power_on: false,
        group: None,
    };
    make.create_vm(spec, baud_core::Progress::ignore()).await
}

/// Powers `vm` on, hands its link to an app with no connection, and follows the console window.
fn open_in_app(tokio: &tokio::runtime::Runtime, p: &dyn Provider, vm: &ObjectRef) {
    let on = tokio.block_on(async { ended(p, p.power(vm, PowerOp::On).await?).await });
    on.unwrap_or_else(|e| panic!("power on: {}", e.user_message()));
    let link = tokio.block_on(portal_link(p, vm));
    let link = link.unwrap_or_else(|e| panic!("a console ticket: {}", e.user_message()));
    let mut rt = rt_with(Some(Engine::new()), SIZE, Default::default);
    rt.state.ui.console_windows.app = Some(rt.handle());
    // Window keys aren't used again: the second link's window is another.
    const KEY: &str = "console-popout-0";
    const AGAIN: &str = "console-popout-1";

    open_link(&mut rt, link.expose_secret().to_owned());
    // The size comes with the server's greeting; a frame is the guest's picture.
    wait_in_window(&mut rt, KEY, "the guest's first frame", |w| {
        let drawn = sessions(&w.state).any(|x| x.frames() > 0);
        drawn && shown_text(w, "stats/size").is_some()
    });
    println!("  the link's console window shows the guest");
    rt.with_window(KEY, |w| w.click("console-close"));
    rt.frame(1.0 / 60.0);

    open_link(&mut rt, link.expose_secret().to_owned());
    wait_in_window(&mut rt, AGAIN, "the used ticket's answer", |w| {
        w.find("console-problem").is_some()
    });
    // The proxy closes the connection on a used ticket, which a network failure doesn't.
    let closed = |s: ConsoleStatus| matches!(s, Disconnected(DisconnectReason::Server { .. }));
    let refused = sessions(&rt.state).any(|x| closed(x.status()));
    assert!(refused, "the proxy didn't refuse the used ticket");
    let said = rt.with_window(AGAIN, |w| shown_text(w, "console-problem-detail"));
    let once = said
        .flatten()
        .is_some_and(|s| s.ends_with(baud_core::vmrc::ONCE));
    assert!(once, "the window doesn't say the link works once");
    println!("  the same link again: refused, and the window says the link works once");
    crate::console::close_all(&mut rt.state);
    rt.state.engine.take().expect("an engine").shutdown();
}

/// The consoles' sessions, wherever they are.
fn sessions(s: &crate::State) -> impl Iterator<Item = &ConsoleSession> {
    crate::console::all(s).filter_map(|(_, c)| c.session())
}

/// A console ticket for `vm` in the link Cloud Director's portal makes of it: the host with its
/// port percent-encoded, `thumbprint=` the console proxy's SHA-1, `path=` empty, and the
/// console URL in `websocket=` encoded only in part.
async fn portal_link(p: &dyn Provider, vm: &ObjectRef) -> baud_core::Result<SecretString> {
    let consoles = p.consoles().ok_or_else(|| fail("no consoles"))?;
    let ConsoleEndpoint::VmwareMks { url, .. } = consoles.open(vm).await? else {
        return Err(fail("not an MKS console"));
    };
    let rest = url.expose_secret().strip_prefix("wss://");
    let parts = rest.and_then(|r| r.split_once('/'));
    let (authority, path) = parts.ok_or_else(|| fail("not a wss:// console URL"))?;
    let host = authority.split(':').next().unwrap_or(authority);
    let proxy = format!("https://{host}/")
        .parse()
        .map_err(|_| fail("bad host"))?;
    let sha1 = baud_net::probe_sha1(&proxy).await?;
    let enc = |s: &str| s.replace(':', "%3A");
    let path = enc(&path.replacen(";/", ";%2F", 1));
    Ok(SecretString::from(format!(
        "vmrc://{host}%3A443/?thumbprint={}&path=&websocket=wss://{}/{path}",
        enc(&sha1),
        enc(authority),
    )))
}
