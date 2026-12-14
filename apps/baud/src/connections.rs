//! Turning a validated [`Draft`] into a live provider. The login runs on the engine; only
//! once it works is the profile written to the connections file and the password to the OS
//! keychain, so a typo never gets saved.
//!
//! Proxmox nodes usually serve a certificate from their own cluster CA, vCenter and ESXi a
//! self-signed one, and a Cloud Director lab may too. Before any credentials are sent, the
//! certificate is checked: one the OS trusts connects as is; otherwise the dialog shows its
//! SHA-256 fingerprint ([`TrustPrompt`]) and only "Trust and connect" logs in, pinned to exactly
//! that certificate. The pin is saved with the profile. When a pinned certificate changes, the
//! same prompt offers to trust the new one ([`retrust`]).
//!
//! A standalone ESXi host that a vCenter manages still connects, with a notice suggesting to
//! add the vCenter instead.
//!
//! A saved connection's sidebar row says how it is, and offers what may get it back: Sign in,
//! Trust… or Retry. Those prompts open only from there.

use std::sync::{Arc, Mutex};

use baud_core::{ConnectionId, Error, PlatformKind};
use baud_engine::{Command, ConnStatus, ConnectionView, NoticeKind};
use baud_net::CertCheck;
use rune::El;
use rune_kit::shell::{RowStatus, SidebarRow};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit};
use secrecy::SecretString;

use crate::config::{self, Login, Profile};
use crate::connect_form::{ConnectForm, Draft, DraftAuth, Step};
use crate::rows::Filter;
use crate::{Confirm, Modal, State};

pub mod edit;

/// A certificate waiting for the user to compare its fingerprint.
pub struct TrustPrompt {
    /// 64 lowercase hex digits.
    pub fingerprint: String,
    pub host: String,
    then: Then,
}

/// What trusting the certificate goes on to do.
enum Then {
    /// Log in to the connection being added. Holds the typed secret until the user decides
    /// (the form's fields were already wiped); dropping it drops the secret.
    Add(Attempt),
    /// Pin it for this saved connection, whose certificate changed, and connect again.
    Renew(Profile),
}

impl TrustPrompt {
    /// For tests: a prompt with nothing to log in with.
    #[cfg(test)]
    pub fn preview(fingerprint: String, profile: Profile) -> Self {
        let host = host_of(&profile);
        TrustPrompt {
            fingerprint,
            host,
            then: Then::Add(Attempt {
                profile,
                secret: SecretString::from(""),
            }),
        }
    }

    /// The platform, for where to tell the user to look up the fingerprint.
    pub fn kind(&self) -> PlatformKind {
        match &self.then {
            Then::Add(attempt) => attempt.profile.kind,
            Then::Renew(profile) => profile.kind,
        }
    }

    /// For a saved connection whose pinned certificate changed.
    pub fn renewing(&self) -> bool {
        matches!(self.then, Then::Renew(_))
    }
}

/// One login: the profile to save and the secret typed for it.
struct Attempt {
    profile: Profile,
    secret: SecretString,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    SigningIn,
    Cancelled,
    Committing,
}

/// An attempt's phase is shared with the worker. Its Arc also identifies the request.
pub(crate) struct PendingAdd {
    phase: Mutex<Phase>,
}

impl PendingAdd {
    fn new() -> Self {
        Self {
            phase: Mutex::new(Phase::SigningIn),
        }
    }

    pub(crate) fn cancel(&self) -> bool {
        let mut phase = self.phase.lock().unwrap_or_else(|e| e.into_inner());
        if *phase == Phase::Committing {
            return false;
        }
        *phase = Phase::Cancelled;
        true
    }

    pub(crate) fn is_committing(&self) -> bool {
        *self.phase.lock().unwrap_or_else(|e| e.into_inner()) == Phase::Committing
    }

    fn check_cancelled(&self) -> Result<(), AddError> {
        if *self.phase.lock().unwrap_or_else(|e| e.into_inner()) == Phase::Cancelled {
            return Err(AddError::Cancelled);
        }
        Ok(())
    }

    fn begin_commit(&self) -> bool {
        let mut phase = self.phase.lock().unwrap_or_else(|e| e.into_inner());
        if *phase != Phase::SigningIn {
            return false;
        }
        *phase = Phase::Committing;
        true
    }
}

enum AddError {
    Trust(Box<TrustPrompt>),
    Failed(String),
    Cancelled,
}

impl From<Error> for AddError {
    fn from(error: Error) -> Self {
        match error {
            // The attempt was refused or superseded: nothing to tell the user.
            Error::Cancelled => Self::Cancelled,
            error => Self::Failed(error.user_message()),
        }
    }
}

struct Connected {
    profile: Profile,
    save_problem: Option<String>,
    vcenter: Option<String>,
}

/// Starts connecting; the dialog shows progress and, on failure, the reason.
pub fn start(s: &mut State, draft: Draft) {
    let (mut profile, secret) = match profile_for(draft) {
        Ok(v) => v,
        Err(why) => return fail(s, why),
    };
    // Retrying (say, after a mistyped secret) the address whose certificate was just trusted.
    if let Modal::Connect(form) = &s.ui.modal
        && let Some((url, fp)) = &form.trusted
        && *url == profile.endpoint
    {
        profile.fingerprint = Some(fp.clone());
    }
    launch(s, Attempt { profile, secret });
}

/// Logs out of a connection and forgets it, with what was kept for it.
pub fn remove(s: &mut State, conn: ConnectionId) {
    crate::console::close_connection(s, conn);
    s.dispatch(Command::Disconnect(conn));
    crate::favorites::forget(s, conn);
    crate::console::forget_typing(s, |_, vm| vm.conn == conn);
    crate::agents::forget_connection(s, conn);
    if s.ui.filter == Filter::Connection(conn) {
        s.set_filter(Filter::All);
    }
    if let Some(i) = s.profiles.iter().position(|p| p.id == conn) {
        let p = s.profiles.remove(i);
        // File and keychain work.
        let why = "Couldn't update the connections file";
        s.off_thread(why, move || config::remove(&p));
    }
}

/// Offers to trust the new certificate of saved connection `conn`, whose pinned one changed.
pub fn retrust(s: &mut State, conn: ConnectionId) {
    let status = s.app.connection(conn).map(|c| &c.status);
    let Some(ConnStatus::CertificateChanged { fingerprint, .. }) = status else {
        return;
    };
    let Some(profile) = s.profiles.iter().find(|p| p.id == conn) else {
        return;
    };
    let mut form = ConnectForm::new(profile.kind);
    form.step = Step::Trust(Box::new(TrustPrompt {
        fingerprint: fingerprint.clone(),
        host: host_of(profile),
        then: Then::Renew(profile.clone()),
    }));
    s.ui.open(Modal::Connect(form));
}

/// "Trust and connect" or "Trust the new certificate": pins the shown certificate and logs in.
pub fn trust(s: &mut State) {
    let Modal::Connect(form) = &mut s.ui.modal else {
        return;
    };
    // A second press before the next frame finds the attempt the first one started.
    if !matches!(form.step, Step::Trust(_)) {
        return;
    }
    let Step::Trust(prompt) = std::mem::replace(&mut form.step, Step::Editing(None)) else {
        return;
    };
    match prompt.then {
        Then::Add(mut attempt) => {
            form.trusted = Some((attempt.profile.endpoint.clone(), prompt.fingerprint.clone()));
            attempt.profile.fingerprint = Some(prompt.fingerprint);
            launch(s, attempt);
        }
        Then::Renew(profile) => {
            s.ui.modal = Modal::None;
            // The connection may have recovered, or shown yet another certificate, meanwhile.
            let status = s.app.connection(profile.id).map(|c| &c.status);
            if let Some(ConnStatus::CertificateChanged { fingerprint, .. }) = status
                && *fingerprint == prompt.fingerprint
            {
                renew(s, profile, prompt.fingerprint);
            }
        }
    }
}

/// "Back": forgets the prompt (and the secret it held) and shows the form again, or closes the
/// dialog when it was only the prompt.
pub fn back(s: &mut State) {
    let Modal::Connect(form) = &mut s.ui.modal else {
        return;
    };
    match &form.step {
        Step::Trust(p) if p.renewing() => s.ui.modal = Modal::None,
        Step::Trust(_) => form.step = Step::Editing(None),
        // Pressed with "Trust and connect" before the next frame: the attempt runs on.
        _ => {}
    }
}

/// Connects saved connection `saved` again, pinned to `fingerprint`, and saves the pin (off the
/// UI thread). A failure to save doesn't stop the connection; the profile in memory changes
/// only once the file did, so it keeps matching what is on disk.
fn renew(s: &mut State, saved: Profile, fingerprint: String) {
    let (Some(engine), Some(post)) = (&s.engine, s.post.clone()) else {
        return;
    };
    let mut pinned = saved.clone();
    pinned.fingerprint = Some(fingerprint.clone());
    let view = pinned.connecting();
    engine.connect(view, async move {
        let name = saved.name.clone();
        let saving = tokio::task::spawn_blocking(move || config::repin(&saved, &fingerprint));
        let saved = saving
            .await
            .unwrap_or_else(|_| Err("saving was interrupted".into()));
        let profile = pinned.clone();
        post(Box::new(move |s| match saved {
            Ok(()) => {
                if let Some(p) = s.profiles.iter_mut().find(|p| p.id == profile.id) {
                    *p = profile;
                }
            }
            Err(why) => {
                let notice = format!("Couldn't save the new certificate of {name}\n{why}");
                s.dispatch(Command::Notify(NoticeKind::Error, notice));
            }
        }));
        config::connect(pinned).await
    });
}

fn launch(s: &mut State, attempt: Attempt) {
    let Modal::Connect(form) = &mut s.ui.modal else {
        return;
    };
    if let Step::Checking(_) = form.step {
        return;
    }
    let profile = &attempt.profile;
    if s.app.connection(profile.id).is_some() || s.profiles.iter().any(|p| p.id == profile.id) {
        return fail(s, format!("{} is already in the sidebar.", profile.name));
    }
    let (Some(engine), Some(post)) = (&s.engine, s.post.clone()) else {
        return fail(s, "baud is still starting; try again in a moment.".into());
    };
    // The secret goes with the attempt now: the form keeps none.
    form.wipe_secrets();
    let (conn, name) = (profile.id, profile.name.clone());
    let pending = Arc::new(PendingAdd::new());
    form.step = Step::Checking(pending.clone());

    let request = pending.clone();
    let repaint = post.clone();
    let login = async move {
        request.check_cancelled()?;
        if attempt.profile.wants_trust_check()
            && let CertCheck::Untrusted { fingerprint } =
                baud_net::check_certificate(&attempt.profile.endpoint).await?
        {
            return Err(AddError::Trust(Box::new(TrustPrompt {
                host: host_of(&attempt.profile),
                fingerprint,
                then: Then::Add(attempt),
            })));
        }
        request.check_cancelled()?;
        let Attempt { profile, secret } = attempt;
        let provider = config::connect_with(profile.clone(), secret.clone()).await?;
        let vcenter = config::managing_vcenter(provider.as_ref());
        // Saving runs once the engine owns the session, so quitting meanwhile (the keychain
        // may prompt) still logs it out.
        let then = async move {
            let saved = profile.clone();
            let save_problem = tokio::task::spawn_blocking(move || config::save(&saved, &secret))
                .await
                .unwrap_or_else(|_| Err("saving was interrupted".into()))
                .err();
            Connected {
                profile,
                save_problem,
                vcenter,
            }
        };
        Ok((provider, then))
    };
    // Asked once the login worked: a dialog cancelled by then refuses it, and the engine logs
    // the session out. From here on Cancel and every other way to dismiss the dialog are off
    // until it's registered and saved; repaint so the saving state shows at once.
    let request = pending.clone();
    let commit = move || {
        let committed = request.begin_commit();
        if committed {
            repaint(Box::new(|_| {}));
        }
        committed
    };
    engine.try_connect_with(conn, name, login, commit, move |result| {
        post(Box::new(move |s| finished(s, &pending, result)));
    });
}

fn host_of(p: &Profile) -> String {
    let host = p.endpoint.host_str().unwrap_or_default();
    match p.endpoint.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    }
}

fn finished(s: &mut State, pending: &Arc<PendingAdd>, result: Result<Connected, AddError>) {
    let Modal::Connect(form) = &mut s.ui.modal else {
        return;
    };
    if !matches!(&form.step, Step::Checking(active) if Arc::ptr_eq(active, pending)) {
        return;
    }
    form.step = Step::Editing(None);
    match result {
        Ok(Connected {
            profile,
            save_problem,
            vcenter,
        }) => {
            s.ui.modal = Modal::None;
            if let Some(why) = save_problem {
                s.dispatch(Command::Notify(
                    NoticeKind::Error,
                    format!(
                        "Connected to {}, but couldn't save it for next time\n{why}",
                        profile.name
                    ),
                ));
            }
            if let Some(vc) = vcenter {
                s.dispatch(Command::Notify(
                    NoticeKind::Info,
                    managed_notice(&profile.name, &vc),
                ));
            }
            let id = profile.id;
            s.profiles.retain(|p| p.id != id);
            s.profiles.push(profile);
            s.set_filter(Filter::Connection(id));
        }
        Err(AddError::Trust(prompt)) => form.step = Step::Trust(prompt),
        Err(AddError::Failed(why)) => form.step = Step::Editing(Some(why)),
        Err(AddError::Cancelled) => {}
    }
}

/// A connection's row in the sidebar: its platform and user, or why it isn't connected. Its
/// menu sets what agents may do there (`agents::connection_menu`).
pub fn sidebar_row(s: &State, c: &ConnectionView, k: &Kit, layer: &mut Vec<El>) -> El {
    let id = c.id;
    let count = s.ui.counts.get(&id).copied().unwrap_or(0);
    let name = c.name.clone();
    let mut r = SidebarRow::new(c.name.clone())
        .height(45.0)
        .selected(s.ui.filter == Filter::Connection(id))
        .on_select(move |s: &mut State, _| s.set_filter(Filter::Connection(id)))
        .on_close(move |s: &mut State, _| {
            let (conn, name) = (id, name.clone());
            s.ui.open(Modal::Confirm(Confirm::Remove { conn, name }));
        });
    // The user is known once signed in.
    let about = match c.user.as_str() {
        "" => c.kind.label().to_owned(),
        user => format!("{} · {user}", c.kind.label()),
    };
    // A fix the row offers: a small button keyed `conn/<id>/<what>`.
    let fix = |label: &str, what: &str, press: fn(&mut State, ConnectionId)| {
        Button::new(label)
            .variant(ButtonVariant::Neutral)
            .control_size(ControlSize::Small)
            .on_press(move |s: &mut State| press(s, id))
            .build(k)
            .key(format!("conn/{}/{what}", id.0))
    };
    r = match &c.status {
        ConnStatus::Loading => r.subtitle(about).status(RowStatus::Busy),
        ConnStatus::Ready => r.subtitle(about).detail(count.to_string()),
        // Credentials refused or unreadable, the pinned certificate changed, or the server
        // couldn't be reached: offer a fix. The reason is in the row's tooltip; the subtitle has
        // no room for it beside the button.
        ConnStatus::NeedsSignIn(_) if crate::sign_in::offered(s, id) => r
            .subtitle("Sign-in failed")
            .subtitle_color(k.c.danger.fg)
            .trailing(fix("Sign in", "sign-in", crate::sign_in::open)),
        ConnStatus::CertificateChanged { .. } => r
            .subtitle("Certificate changed")
            .subtitle_color(k.c.danger.fg)
            .trailing(fix("Trust…", "trust", retrust)),
        // Signed in, so only the list failed: the table says the same.
        ConnStatus::Failed(_) if retryable(&c.status) => r
            .subtitle(if s.app.platform(id).is_some() {
                "Couldn't load machines"
            } else {
                "Couldn't connect"
            })
            .subtitle_color(k.c.danger.fg)
            .trailing(fix("Retry", "retry", |s, id| refresh(s, Some(id)))),
        ConnStatus::NeedsSignIn(why) | ConnStatus::Failed(why) => r
            .subtitle(why.clone())
            .subtitle_color(k.c.danger.fg)
            .status(RowStatus::Attention),
    };
    let mut row = r.build(k).key(format!("conn/{}", id.0));
    // The subtitle is cut to one line; hovering the row shows the whole reason.
    if let Some(why) = c.status.failure() {
        row = row.help(why.to_owned());
    }
    crate::agents::connection_menu(s, id, row, k, layer)
}

/// Refresh and ⌘R (`only` `None`), or a row's Retry: lists the signed-in connections again,
/// and signs in again to the saved ones that couldn't (the network, the server). Not one whose
/// password was refused or whose certificate changed: those ask on their row. Never by itself:
/// signing in over and over can lock an account.
pub fn refresh(s: &mut State, only: Option<ConnectionId>) {
    s.dispatch(Command::RefreshAll);
    let Some(engine) = &s.engine else { return };
    let failed = |id| s.app.connection(id).is_some_and(|c| retryable(&c.status));
    let signed_out = s
        .profiles
        .iter()
        .filter(|p| !s.app.platforms.contains_key(&p.id));
    for p in signed_out.filter(|p| only.is_none_or(|id| id == p.id) && failed(p.id)) {
        engine.connect(p.connecting(), config::connect(p.clone()));
    }
}

/// Whether trying again could help: not after a second factor (Proxmox), which baud doesn't
/// ask for, so every sign-in is refused the same way.
fn retryable(status: &ConnStatus) -> bool {
    let factor = Error::from(baud_core::AuthError::SecondFactorRequired).user_message();
    matches!(status, ConnStatus::Failed(why) if *why != factor)
}

/// Suggests adding the vCenter that manages an ESXi host instead of the host itself.
fn managed_notice(name: &str, vcenter: &str) -> String {
    format!(
        "{name} is managed by vCenter {vcenter}. Add {vcenter} instead, as changes made \
         directly on the host can confuse vCenter."
    )
}

fn fail(s: &mut State, why: String) {
    if let Modal::Connect(form) = &mut s.ui.modal {
        form.step = Step::Editing(Some(why));
    }
}

/// The profile to save, and the secret to log in with now.
fn profile_for(draft: Draft) -> Result<(Profile, SecretString), String> {
    match (draft.kind, draft.auth) {
        (
            PlatformKind::Vcd,
            DraftAuth::Vcd {
                org,
                user,
                password,
            },
        ) => Ok((
            config::vcd_profile(draft.name, draft.endpoint, org, user),
            password,
        )),
        (PlatformKind::Proxmox, DraftAuth::Token { id, secret }) => Ok((
            config::proxmox_profile(draft.name, draft.endpoint, Login::ApiToken, id),
            secret,
        )),
        (PlatformKind::Proxmox, DraftAuth::Password { user, password }) => Ok((
            config::proxmox_profile(draft.name, draft.endpoint, Login::Password, user),
            password,
        )),
        (PlatformKind::Vsphere, DraftAuth::Password { user, password }) => Ok((
            config::vsphere_profile(draft.name, draft.endpoint, user),
            password,
        )),
        (kind, _) => Err(format!(
            "{} connections aren't supported in this build yet.",
            kind.label()
        )),
    }
}

#[cfg(test)]
mod tests {
    use baud_core::Provider;
    use baud_engine::AppState;

    use super::*;
    use crate::connect_form::ConnectForm;
    use crate::testing::modal;

    #[test]
    fn pre_commit_cancel_logs_out_the_late_provider() {
        let engine = baud_engine::Engine::new();
        let id = ConnectionId::new();
        let pending = Arc::new(PendingAdd::new());
        let provider = baud_core::mock::MockProvider::demo(id);
        assert!(pending.cancel());
        let request = pending.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let p: Arc<dyn Provider> = provider.clone();
        let login = async move { Ok::<_, AddError>((p, std::future::ready(()))) };
        engine.try_connect_with(
            id,
            "New".into(),
            login,
            move || request.begin_commit(),
            move |r: Result<(), AddError>| {
                let _ = tx.send(matches!(r, Err(AddError::Cancelled)));
            },
        );
        assert!(
            rx.recv_timeout(crate::testing::WAIT).unwrap(),
            "refused as cancelled"
        );
        engine.shutdown();
        assert!(provider.is_logged_out());
        assert!(!pending.is_committing());
    }

    #[test]
    fn stale_completion_cannot_close_or_mutate_the_current_dialog() {
        let mut state = State::new(Arc::default(), None);
        let previous = Arc::new(PendingAdd::new());
        let active = Arc::new(PendingAdd::new());
        let mut form = ConnectForm::new(PlatformKind::Vcd);
        form.step = Step::Checking(active.clone());
        state.ui.modal = crate::Modal::Connect(form);
        let profile = config::vcd_profile(
            "Earlier request".into(),
            config::endpoint("https://example.test").unwrap(),
            "example".into(),
            "user".into(),
        );
        finished(
            &mut state,
            &previous,
            Err(AddError::Failed("Earlier error".into())),
        );
        finished(
            &mut state,
            &previous,
            Err(AddError::Trust(Box::new(TrustPrompt::preview(
                "aa".repeat(32),
                profile.clone(),
            )))),
        );
        finished(
            &mut state,
            &previous,
            Ok(Connected {
                profile,
                save_problem: None,
                vcenter: None,
            }),
        );
        let form = modal!(state, Connect).unwrap();
        assert!(matches!(&form.step, Step::Checking(p) if Arc::ptr_eq(p, &active)));
        assert!(state.profiles.is_empty());
    }

    /// A saved connection whose pinned certificate changed offers to trust the new
    /// one, in the prompt the Add connection dialog shows, instead of removing the connection
    /// and adding it again. Back closes the prompt.
    #[test]
    fn a_changed_certificate_offers_to_trust_the_new_one() {
        use crate::testing::{SIZE, rt};

        let engine = baud_engine::Engine::new();
        let p = config::vcd_profile(
            "Lab".into(),
            config::endpoint("https://demo.invalid").unwrap(),
            "org".into(),
            "alice".into(),
        );
        let conn = p.id;
        let view = p.connecting();
        let changed: baud_core::Result<Arc<dyn Provider>> = Err(Error::CertificateChanged {
            fingerprint: "cd".repeat(32),
        });
        engine.connect(view, async { changed });
        let mut rt = rt(Some(engine), SIZE);
        rt.state.profiles.push(p);
        rt.pump_until("the changed certificate", |s| {
            s.app
                .connection(conn)
                .is_some_and(|c| matches!(c.status, ConnStatus::CertificateChanged { .. }))
        });

        rt.click(&format!("conn/{}/trust", conn.0));
        let form = modal!(rt.state, Connect);
        let Some(ConnectForm {
            step: Step::Trust(prompt),
            ..
        }) = form
        else {
            panic!("the prompt")
        };
        assert!(prompt.renewing() && prompt.fingerprint == "cd".repeat(32));
        assert_eq!(prompt.kind(), PlatformKind::Vcd);
        assert!(rt.find("connect-fingerprint").is_some());
        assert!(rt.find("connect-trust-ok").is_some());
        rt.click("connect-back");
        assert!(
            matches!(rt.state.ui.modal, Modal::None),
            "Back closes the prompt"
        );

        // A prompt the connection has moved past pins nothing: by the time "Trust the new
        // certificate" is clicked, the server shows yet another certificate.
        rt.click(&format!("conn/{}/trust", conn.0));
        let shows = |fp: String| {
            move |s: &AppState| {
                s.connection(conn).is_some_and(|c| {
                    matches!(&c.status, ConnStatus::CertificateChanged { fingerprint, .. }
                        if *fingerprint == fp)
                })
            }
        };
        let other: baud_core::Result<Arc<dyn Provider>> = Err(Error::CertificateChanged {
            fingerprint: "ef".repeat(32),
        });
        let view = rt.state.profiles[0].connecting();
        rt.state
            .engine
            .as_ref()
            .unwrap()
            .connect(view, async { other });
        let ef = shows("ef".repeat(32));
        rt.pump_until("the other certificate", |s| ef(&s.app));
        rt.click("connect-trust-ok");
        assert!(matches!(rt.state.ui.modal, Modal::None));
        let now = rt.state.engine.as_ref().unwrap().snapshot();
        assert!(ef(&now), "nothing reconnected");
        assert_eq!(rt.state.profiles[0].fingerprint, None, "nothing pinned");
    }
}
