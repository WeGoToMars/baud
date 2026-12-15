//! `vmrc://` links, opened the way VMware Remote Console opens them: Cloud Director's "Launch VM
//! Remote Console" and the ESXi Host Client's "Launch remote console" hand baud a link through
//! the system, at launch or while it runs ([`on_open_url`]). A link carries a single-use console
//! ticket, which is a credential: nothing here logs, shows or keeps one.
//!
//! A Cloud Director link opens its console straight from the URL. An ESXi clone ticket opens the
//! VM through a signed-in vSphere connection that lists it and whose server has the certificate
//! the ticket names. It waits a little for connections still signing in. If no connection
//! matches, the ticket signs in for that console alone. Such a console has no VM row, so it opens
//! in its own window (`console_window`), without the parts that need a machine.

use std::time::{Duration, Instant};

use baud_console::{ConsoleSession, ConsoleStatus, InputPolicy};
use baud_core::vmrc::{self, Link};
use baud_core::{ConnectionId, ConsoleEndpoint, ObjectKind, ObjectRef, PlatformKind, Trust};
use baud_engine::{Command, ConnStatus, NoticeKind};
use rune::{TextEdit, Tx};
use secrecy::{ExposeSecret, SecretString};
use url::Url;

use crate::console::{self, Console};
use crate::{Modal, State, connect_form, console_window};

/// A `vmrc://` link the system handed baud. The main window comes forward; what the link opens
/// follows, or a notice says why it can't.
pub fn on_open_url(s: &mut State, link: &str, tx: &mut Tx) {
    let link = vmrc::parse(link);
    // The link baud launched with comes before `on_ready`: before a handle for the answers to
    // come back through, and before sign-in starts, when a notice's snapshot would drop the
    // saved connections the first frame shows.
    let Some(app) = &s.ui.console_windows.app else {
        return s.ui.launch_links.push(link);
    };
    app.open();
    open(s, tx, link);
}

/// Opens the links that came before the app was ready: the one it was launched with.
pub fn on_ready(s: &mut State, tx: &mut Tx) {
    for link in std::mem::take(&mut s.ui.launch_links) {
        open(s, tx, link);
    }
}

fn open(s: &mut State, tx: &mut Tx, link: Result<Link, vmrc::LinkError>) {
    match link {
        Err(e) => notify(s, e.to_string()),
        Ok(Link::Websocket {
            url, host, sha1, ..
        }) => websocket(s, tx, url, &host, sha1),
        Ok(link @ Link::Clone { .. }) => clone(s, tx, link, Instant::now() + SIGN_IN_WAIT),
        Ok(Link::User { user, host, port }) => add_connection(s, user, host, port),
    }
}

/// `vmrc://user@host`: Add connection, for a vSphere server at the link's host.
fn add_connection(s: &mut State, user: String, host: String, port: Option<u16>) {
    let mut form = connect_form::ConnectForm::new(PlatformKind::Vsphere);
    form.address = TextEdit::new(port.map_or_else(|| host.clone(), |p| format!("{host}:{p}")));
    form.user = TextEdit::new(user);
    s.ui.open(Modal::Connect(form));
}

/// A console straight from the link's URL. The link's thumbprint pins the certificate of the
/// link's own host only; a console elsewhere needs one the OS trusts.
fn websocket(s: &mut State, tx: &mut Tx, url: SecretString, host: &str, sha1: Option<String>) {
    let parsed = Url::parse(url.expose_secret()).ok();
    let console_host = parsed.as_ref().and_then(Url::host_str).unwrap_or_default();
    let tls = sha1.map_or(Trust::WebPki, Trust::PinSha1);
    let tls = tls.for_host(console_host, host);
    let endpoint = ConsoleEndpoint::VmwareMks { url, tls };
    // Named for its host until the server names the VM, which the link doesn't.
    if let Some(id) = place(s, tx, host) {
        connect(s, &id, endpoint, true);
    }
}

/// How long a clone link waits for saved vSphere connections still signing in: the one it's
/// for opens the VM from its row once listed. The ticket expires in minutes.
const SIGN_IN_WAIT: Duration = Duration::from_secs(15);

/// Opens a clone ticket's VM. If a saved vSphere connection lists the VM and its server presents
/// the certificate the ticket names, the VM opens from that connection's row. Otherwise the
/// ticket signs in by itself ([`ticket`]). While no connection lists the VM and one is still
/// signing in, this tries again until `until`. Only the servers of connections that list the VM
/// are asked for their certificate, so a server that is out of reach doesn't hold up the link.
fn clone(s: &mut State, tx: &mut Tx, link: Link, until: Instant) {
    let Link::Clone {
        host, sha1, moid, ..
    } = &link
    else {
        return;
    };
    let vm = |conn| ObjectRef::new(conn, ObjectKind::Vm, moid.as_str());
    let saved: Vec<(ConnectionId, Url)> = (s.profiles.iter())
        .filter(|p| p.kind == PlatformKind::Vsphere && s.app.row(&vm(p.id)).is_some())
        .map(|p| (p.id, p.endpoint.clone()))
        .collect();
    let app = s.ui.console_windows.app.clone();
    let (Some(engine), Some(app), Some(sha1)) = (&s.engine, app, sha1.clone()) else {
        return ticket(s, tx, link);
    };
    let signing_in = (s.app.connections.iter())
        .any(|c| c.kind == PlatformKind::Vsphere && c.status == ConnStatus::Loading);
    if saved.is_empty() && signing_in && Instant::now() < until {
        engine.runtime_handle().spawn(async move {
            tokio::time::sleep(Duration::from_millis(250)).await;
            app.update(move |s, tx| clone(s, tx, link, until));
        });
        return;
    }
    if saved.is_empty() {
        return ticket(s, tx, link);
    }
    let host = host.clone();
    engine.runtime_handle().spawn(async move {
        let probes = saved.iter().map(|(_, url)| baud_net::probe_sha1(url));
        let seen = futures::future::join_all(probes).await;
        let same: Vec<_> = (saved.into_iter().zip(seen))
            .filter(|(_, got)| got.as_ref().is_ok_and(|got| *got == sha1))
            .map(|(saved, _)| saved)
            .collect();
        let conn = saved_for(&same, &host);
        app.update(move |s, tx| probed(s, tx, conn, link));
    });
}

/// Of the saved connections whose server has the link's certificate, the one the link is for:
/// the only one, or of several (a shared wildcard certificate) the only one at the link's host.
fn saved_for(same: &[(ConnectionId, Url)], host: &str) -> Option<ConnectionId> {
    let mut at_host = (same.iter())
        .filter(|(_, url)| url.host_str().is_some_and(|h| h.eq_ignore_ascii_case(host)));
    match (same, at_host.next(), at_host.next()) {
        ([(id, _)], ..) | (_, Some((id, _)), None) => Some(*id),
        _ => None,
    }
}

/// Opens VM `moid` through `conn`, the saved connection the link matched, if it's signed in and
/// lists the VM: its row is selected and its console opens in the main window, as from the
/// list. Otherwise (no match, or the connection signed out meanwhile) the ticket opens it.
fn probed(s: &mut State, tx: &mut Tx, conn: Option<ConnectionId>, link: Link) {
    let Link::Clone { moid, .. } = &link else {
        return;
    };
    let vm = conn.map(|conn| ObjectRef::new(conn, ObjectKind::Vm, moid.as_str()));
    let row = vm.and_then(|vm| Some((s.app.row(&vm)?.vm.name.clone(), vm)));
    let Some((name, vm)) = row else {
        return ticket(s, tx, link);
    };
    s.select_vm(&vm);
    console::open(s, vm, name);
}

/// Signs in with the clone ticket for this one console, in its own window, named as the API
/// names the VM. The ticket's thumbprint is the certificate of the host the link names.
fn ticket(s: &mut State, tx: &mut Tx, link: Link) {
    let Link::Clone {
        host,
        port,
        ticket,
        sha1,
        moid,
    } = link
    else {
        return;
    };
    let Some(id) = place(s, tx, &host) else {
        return;
    };
    let app = s.ui.console_windows.app.clone();
    let (Some(engine), Some(app)) = (&s.engine, app) else {
        return;
    };
    let tls = sha1.map_or(Trust::WebPki, Trust::PinSha1);
    // Quitting meanwhile waits for it as for a sign-in, so its session is logged out.
    engine.spawn_sign_in(async move {
        let opened = baud_vsphere::console_from_clone_ticket(&host, port, &ticket, tls, &moid);
        let opened = opened.await;
        app.update(move |s, _| match opened {
            Ok((endpoint, name)) => {
                if let Some(c) = find(s, &id) {
                    c.name = name;
                }
                connect(s, &id, endpoint, false);
            }
            Err(e) => {
                if let Some(c) = find(s, &id) {
                    c.link = console::Link::Failed(e.user_message());
                }
            }
        });
    });
}

/// A console with no VM row, named `name` for now, waiting for its connection in a new pop-out
/// window. `None` when no more consoles can open outside the main window, which a notice says:
/// the link's ticket is left unused.
fn place(s: &mut State, tx: &mut Tx, name: &str) -> Option<ObjectRef> {
    // An identity of its own, which no connection's machine has.
    let id = ObjectRef::new(ConnectionId::new(), ObjectKind::Vm, "link");
    let mut c = Console::new(id.clone(), name.to_owned());
    c.rowless = true;
    match console_window::place(s, tx, c) {
        Ok(_) => {
            console::look_for_ffmpeg_once(s);
            Some(id)
        }
        Err(names) => {
            notify(
                s,
                format!(
                    "No more consoles can open outside the main window. Close one of these \
                     first: {names}."
                ),
            );
            None
        }
    }
}

/// Connects the link console `id` to `endpoint`, if it's still open. With `named_by_server` it
/// takes the name the server gives its screen once connected: Cloud Director's console names
/// the VM there, and the link doesn't.
fn connect(s: &mut State, id: &ObjectRef, endpoint: ConsoleEndpoint, named_by_server: bool) {
    let app = s.ui.console_windows.app.clone();
    let (Some(engine), Some(app)) = (&s.engine, app) else {
        return;
    };
    if console::find(s, id).is_none() {
        return;
    }
    let rt = engine.runtime_handle();
    let session = ConsoleSession::connect_on(&rt, endpoint, InputPolicy::Full);
    // Status, size and LED changes rebuild the view, as a VM's console does.
    let watched = id.clone();
    session.on_change(move || {
        let id = watched.clone();
        app.update(move |s, _| {
            if named_by_server {
                take_server_name(s, &id);
            }
        });
    });
    if let Some(c) = find(s, id) {
        c.link = console::Link::Open(session);
    }
}

fn take_server_name(s: &mut State, id: &ObjectRef) {
    let Some(c) = find(s, id) else { return };
    if let Some(ConsoleStatus::Connected { name, .. }) = c.session().map(ConsoleSession::status)
        && !name.is_empty()
    {
        c.name = name;
    }
}

fn find<'s>(s: &'s mut State, id: &ObjectRef) -> Option<&'s mut Console> {
    let place = console::find(s, id)?;
    console::at_mut(s, place)
}

fn notify(s: &State, why: String) {
    let text = format!("Couldn't open the link\n{why}");
    s.dispatch(Command::Notify(NoticeKind::Error, text));
}

#[cfg(test)]
mod tests {
    use baud_core::ConnectionId;
    use url::Url;

    use super::saved_for;

    /// Matching is by certificate, which a wildcard certificate shares between servers: the link's
    /// host breaks a tie, and a tie it can't break leaves the link to its ticket.
    #[test]
    fn a_link_opens_through_the_one_saved_connection_with_its_certificate() {
        let saved = |host: &str| (ConnectionId::new(), Url::parse(host).unwrap());
        let (esxi, other, again) = (
            saved("https://esxi.example/"),
            saved("https://other.example:8443/"),
            saved("https://ESXI.example:9443/"),
        );
        let id = |s: &(ConnectionId, Url)| Some(s.0);
        assert_eq!(
            saved_for(std::slice::from_ref(&other), "esxi.example"),
            id(&other)
        );
        let two = [other.clone(), esxi.clone()];
        assert_eq!(saved_for(&two, "esxi.example"), id(&esxi));
        assert_eq!(saved_for(&[esxi, again, other], "esxi.example"), None);
        assert_eq!(saved_for(&[], "esxi.example"), None);
    }
}
