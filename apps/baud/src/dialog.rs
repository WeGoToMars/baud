//! What the dialogs share: the read that fills one once it's open ([`Load`], [`ask`]), sending
//! its change and hearing how it went ([`Apply`], [`submit`]), and the buttons in its footer.
//! Each read and change takes its own [`Attempt`] from [`crate::Ui::seq`]: an answer whose
//! attempt the dialog no longer holds (it closed, was opened again or read again) changes
//! nothing.

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use baud_core::{ConnectionId, LocalImage, ObjectRef, PowerState, Provider};
use baud_engine::{Command, Engine, NoticeKind};
use rune::machine::Attempt;
use rune::{El, ScrollSpec, col, el, row, text};
use rune_kit::{Button, ButtonVariant, Callout, Field, Kit};

use crate::{Modal, State};

/// The open dialog of kind `$kind`, for its handlers: Rune runs them only while it's up.
macro_rules! form {
    ($s:expr, $kind:ident) => {
        match &mut $s.ui.modal {
            crate::Modal::$kind(f) => f,
            _ => unreachable!("handlers of a closed dialog don't run"),
        }
    };
}
pub(crate) use form;

/// What a dialog reads once it's open.
pub enum Load<T> {
    Loading(Attempt),
    Ready(T),
    Failed(String),
}

impl<T> Load<T> {
    pub fn ready(&self) -> Option<&T> {
        match self {
            Load::Ready(v) => Some(v),
            _ => None,
        }
    }

    /// Keeps `result` if it answers the read this waits for, and says whether it did.
    pub fn take(&mut self, attempt: Attempt, result: Result<T, String>) -> bool {
        if !matches!(self, Load::Loading(a) if *a == attempt) {
            return false;
        }
        *self = match result {
            Ok(v) => Load::Ready(v),
            Err(why) => Load::Failed(why),
        };
        true
    }
}

/// A dialog's change: not sent, on its way, or refused, and why.
#[derive(Default)]
pub enum Apply {
    #[default]
    Idle,
    Running(Attempt),
    Failed(String),
}

impl Apply {
    pub fn running(&self) -> bool {
        matches!(self, Apply::Running(_))
    }

    /// The user changed something, so a refusal shown no longer applies.
    pub fn edited(&mut self) {
        if let Apply::Failed(_) = self {
            *self = Apply::Idle;
        }
    }
}

impl Modal {
    /// The open dialog's change, where it sends one through [`submit`].
    fn apply_mut(&mut self) -> Option<&mut Apply> {
        match self {
            Modal::Hardware(f) => Some(&mut f.apply),
            Modal::Media(p) => Some(&mut p.apply),
            Modal::Boot(f) => Some(&mut f.apply),
            Modal::Nic(f) => Some(&mut f.apply),
            Modal::Vapp(f) => Some(&mut f.apply),
            _ => None,
        }
    }
}

pub fn close(s: &mut State) {
    s.ui.modal = Modal::None;
}

/// Whether `vm` is on, for what its dialogs check against.
pub fn powered_on(s: &State, vm: &ObjectRef) -> bool {
    s.app.row(vm).is_some_and(|r| r.vm.power == PowerState::On)
}

/// Reads for the open dialog: `call` on `conn`'s provider (`Engine::ask`), whose answer `land`
/// gets on the UI thread with `attempt`.
pub fn ask<T, F>(
    s: &State,
    conn: ConnectionId,
    attempt: Attempt,
    call: impl FnOnce(Arc<dyn Provider>) -> F,
    land: fn(&mut State, Attempt, Result<T, String>),
) where
    T: Send + 'static,
    F: Future<Output = baud_core::Result<T>> + Send + 'static,
{
    let (Some(engine), Some(post)) = (&s.engine, s.post.clone()) else {
        return;
    };
    engine.ask(conn, call, move |result| {
        post(Box::new(move |s: &mut State| land(s, attempt, result)));
    });
}

/// Reads what the local file at `path` is (`Engine::probe_image`) for the open dialog, whose
/// `land` gets the answer on the UI thread with `attempt`.
pub fn probe(
    s: &State,
    path: PathBuf,
    attempt: Attempt,
    land: fn(&mut State, Attempt, Result<LocalImage, String>),
) {
    let (Some(engine), Some(post)) = (&s.engine, s.post.clone()) else {
        return;
    };
    engine.probe_image(path, move |result| {
        post(Box::new(move |s: &mut State| land(s, attempt, result)));
    });
}

/// How a change tells its dialog how it went.
pub type Done = Box<dyn FnOnce(Result<(), String>) + Send>;

/// Sends the open dialog's change, which `send` hands to the engine, unless one is on its
/// way. The dialog shows it running and closes once it's done; a refusal shows in it, or,
/// once the dialog is gone, as the notice "{what} failed" with the reason under it.
pub fn submit(s: &mut State, what: String, send: impl FnOnce(&Engine, Done)) {
    let Some(apply) = s.ui.modal.apply_mut().filter(|a| !a.running()) else {
        return;
    };
    let attempt = s.ui.seq.next();
    *apply = Apply::Running(attempt);
    let (Some(engine), Some(post)) = (&s.engine, s.post.clone()) else {
        return;
    };
    let done = move |result| {
        post(Box::new(move |s: &mut State| {
            let ours = s.ui.modal.apply_mut();
            match (
                ours.filter(|a| matches!(a, Apply::Running(x) if *x == attempt)),
                result,
            ) {
                (Some(_), Ok(())) => close(s),
                (Some(a), Err(why)) => *a = Apply::Failed(why),
                (None, Ok(())) => {}
                (None, Err(why)) => s.dispatch(Command::Notify(
                    NoticeKind::Error,
                    format!("{what} failed\n{why}"),
                )),
            }
        }));
    };
    send(engine, Box::new(done));
}

/// A labelled control with what's wrong with it under it, if anything.
pub fn field(label: &str, problem: Option<String>, control: El, k: &Kit) -> El {
    let fl = Field::new().label(label).control(control);
    fl.error_opt(problem).build(k)
}

/// A form's body, padded to the dialog's header: a window too short for it scrolls it, so the
/// footer's buttons stay in reach and nothing is drawn under them.
pub fn body(form: El, k: &Kit) -> El {
    let pad = crate::view::dialog_padding(k);
    col()
        .w_full()
        .shrink()
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .child(form.px(pad).pb(pad))
}

/// Why something failed, in a dialog's red small type: in its footer, or inline.
pub fn failure(why: &str, k: &Kit) -> El {
    text(why.to_owned())
        .font(k.ty.small)
        .color(k.c.danger.fg)
        .wrap()
}

/// Why something failed, in a red callout across a dialog's form, read out as it shows.
pub fn alert(why: &str, k: &Kit) -> El {
    Callout::danger().role("alert").description(why).build(k)
}

/// What Apply will do, a line each, in a box under the form; none while there's nothing.
pub fn summary(key: &str, lines: Vec<String>, k: &Kit) -> Option<El> {
    let line = |l: String| {
        text(l)
            .font(k.ty.small)
            .color(k.c.text_muted)
            .wrap()
            .w_full()
    };
    let lines = lines.into_iter().map(line).collect::<Vec<_>>();
    (!lines.is_empty()).then(|| Callout::neutral().children(lines).build(k).key(key))
}

/// A dialog's body while what it edits is read (`{key}-loading`: `shape`, the form's outline,
/// named `reading`), or once that failed (`{key}-load-failed`, under the line `unread`). The
/// outline keeps the dialog the size the form will make it.
pub fn unready<T>(
    load: &Load<T>,
    key: &str,
    (reading, unread): (&str, &str),
    shape: El,
    k: &Kit,
) -> El {
    match load {
        // In a column, as `body` pads what it's given, which would replace the callout's own.
        Load::Failed(why) => col().w_full().child(
            Callout::danger()
                .role("alert")
                .title(unread)
                .description(why.clone())
                .build(k)
                .key(format!("{key}-load-failed")),
        ),
        _ => crate::view::skeleton::loading(format!("{key}-loading"), shape).label(reading),
    }
}

/// A dialog's footer (`Dialog::footer`): `lead` (else the change's refusal) on the left, then
/// Cancel — Close once the change is on its way, as it can't be called back — and the submit
/// button `label`, reading `working` while the change runs. `ready` keeps it off, saying why
/// when it says something. The keys are `{key}-buttons`, `-cancel` and `-submit`.
pub fn buttons(
    key: &str,
    (label, working): (&str, &str),
    apply: &Apply,
    ready: Result<(), &str>,
    lead: Option<El>,
    submit: fn(&mut State),
    k: &Kit,
) -> El {
    let running = apply.running();
    let mut go = Button::new(if running { working } else { label })
        .variant(if running {
            ButtonVariant::Loading
        } else {
            ButtonVariant::Submit
        })
        .disabled(running || ready.is_err());
    if let (false, Err(why)) = (running, ready)
        && !why.is_empty()
    {
        go = go.help(why);
    }
    let lead = match (lead, apply) {
        (Some(lead), _) => lead,
        (None, Apply::Failed(why)) => failure(why, k)
            .key(format!("{key}-failure"))
            .grow(1.0)
            .shrink()
            .min_w(0.0),
        (None, _) => el().grow(1.0),
    };
    row()
        .key(format!("{key}-buttons"))
        .w_full()
        .gap(8.0)
        .center_y()
        .child(lead)
        .child(
            Button::new(if running { "Close" } else { "Cancel" })
                .variant(ButtonVariant::Ghost)
                .on_press(close)
                .build(k)
                .key(format!("{key}-cancel")),
        )
        .child(go.on_press(submit).build(k).key(format!("{key}-submit")))
}
