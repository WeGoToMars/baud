//! "Sign in to …": credentials typed for a saved connection whose stored ones were refused or
//! couldn't be read (no keychain on this system, an unreadable password file), or whose session
//! ended. The sidebar row offers it then ([`ConnStatus::NeedsSignIn`]).
//!
//! The typed password lives in the dialog's `TextEdit` until the dialog closes: dropping a
//! `TextEdit` wipes it.
//! It's saved to the keychain only when the profile keeps its password there and the user
//! leaves "Save password" on; a failure to save doesn't undo the sign-in.

use baud_core::{ConnectionId, Error};
use baud_engine::{Command, ConnStatus, NoticeKind};
use rune::machine::Attempt;
use rune::{El, TextEdit, col, row, text};
use rune_kit::{Button, ButtonVariant, Dialog, Field, Kit, Switch, TextInput};
use secrecy::SecretString;

use crate::config::{Login, Profile, SecretSource};
use crate::dialog::{self, Apply, form};
use crate::{Modal, State};

pub struct SignIn {
    pub conn: ConnectionId,
    pub password: TextEdit,
    /// Keep the typed password in the keychain. Offered only where the profile reads it there.
    pub save: bool,
    pub apply: Apply,
    /// The engine's number for the sign-in while it runs, to give it up if the form closes.
    ticket: u64,
}

/// Whether `conn` can be signed in to by hand: a saved connection signed out in a way typing
/// could fix.
pub fn offered(s: &State, conn: ConnectionId) -> bool {
    s.profiles.iter().any(|p| p.id == conn)
        && s.app
            .connection(conn)
            .is_some_and(|c| matches!(c.status, ConnStatus::NeedsSignIn(_)))
}

pub fn open(s: &mut State, conn: ConnectionId) {
    let Some(p) = s.profiles.iter().find(|p| p.id == conn) else {
        return;
    };
    s.ui.open(Modal::SignIn(SignIn {
        conn,
        password: TextEdit::new(""),
        save: matches!(p.password, SecretSource::Keychain),
        apply: Apply::Idle,
        ticket: 0,
    }));
}

/// Closes the form. A sign-in still on its way is given up: if it succeeds after all, the
/// engine logs it out.
fn close(s: &mut State) {
    let Modal::SignIn(f) = &s.ui.modal else {
        return;
    };
    if let (true, Some(engine)) = (f.apply.running(), &s.engine) {
        engine.abandon_sign_in(f.conn, f.ticket);
    }
    dialog::close(s);
}

fn form_mut(s: &mut State) -> &mut SignIn {
    form!(s, SignIn)
}

/// What the password field is called for this profile.
fn secret_label(p: &Profile) -> &'static str {
    match p.login {
        Login::ApiToken => "Token secret",
        Login::Password => "Password",
    }
}

fn submit(s: &mut State) {
    let Modal::SignIn(f) = &s.ui.modal else {
        return;
    };
    if f.apply.running() {
        return;
    }
    let Some(profile) = s.profiles.iter().find(|p| p.id == f.conn).cloned() else {
        return close(s);
    };
    let problem = f.password.text.is_empty().then_some(match profile.login {
        Login::ApiToken => "Enter the token secret.",
        Login::Password => "Enter the password.",
    });
    let save = f.save && matches!(profile.password, SecretSource::Keychain);
    let secret = SecretString::from(f.password.text.clone());
    let (Some(engine), Some(post)) = (&s.engine, s.post.clone()) else {
        return;
    };
    let attempt = s.ui.seq.next();
    let Modal::SignIn(f) = &mut s.ui.modal else {
        return;
    };
    if let Some(why) = problem {
        f.apply = Apply::Failed(why.into());
        return;
    }
    f.apply = Apply::Running(attempt);

    let conn = profile.id;
    let name = profile.name.clone();
    let login = async move {
        let provider = crate::config::connect_with(profile.clone(), secret.clone()).await?;
        // Runs once the engine owns the session, so quitting meanwhile still logs it out.
        // Returns why the password couldn't be saved, if it couldn't.
        let then = async move {
            if !save {
                return None;
            }
            // The keychain may prompt: off the async workers.
            tokio::task::spawn_blocking(move || {
                profile.save_password(&secret).map_err(|e| e.user_message())
            })
            .await
            .unwrap_or_else(|_| Err("saving was interrupted".into()))
            .err()
        };
        Ok::<_, Error>((provider, then))
    };
    let ticket = engine.try_connect_with(
        conn,
        name.clone(),
        login,
        || true,
        move |result: Result<Option<String>, Error>| {
            post(Box::new(move |s: &mut State| {
                finished(s, attempt, &name, result)
            }));
        },
    );
    if let Modal::SignIn(f) = &mut s.ui.modal {
        f.ticket = ticket;
    }
}

fn finished(s: &mut State, attempt: Attempt, name: &str, result: Result<Option<String>, Error>) {
    let ours = matches!(&s.ui.modal, Modal::SignIn(f) if matches!(f.apply, Apply::Running(a) if a == attempt));
    match result {
        Ok(unsaved) => {
            if ours {
                // Done: nothing to give up.
                dialog::close(s);
            }
            if let Some(why) = unsaved {
                s.dispatch(Command::Notify(
                    NoticeKind::Error,
                    format!("Signed in to {name}, but couldn't save the password\n{why}"),
                ));
            }
        }
        // Cancelled: given up or superseded, so there's nothing to show.
        Err(Error::Cancelled) => {}
        Err(e) => {
            if let Modal::SignIn(f) = &mut s.ui.modal
                && ours
            {
                f.apply = Apply::Failed(e.user_message());
            }
        }
    }
}

pub fn dialog(s: &State, f: &SignIn, k: &Kit, layer: &mut Vec<El>) {
    let Some(p) = s.profiles.iter().find(|p| p.id == f.conn) else {
        return;
    };
    let pad = crate::view::dialog_padding(k);
    let mut form = col().key("sign-in-form").w_full().px(pad).pb(pad).gap(14.0);
    form = form.child(
        text(p.user.clone())
            .key("sign-in-user")
            .font(k.ty.small)
            .color(k.c.text_muted)
            .wrap()
            .w_full(),
    );
    let label = secret_label(p);
    form = form.child(
        Field::new()
            .label(label)
            .control(
                TextInput::new(&f.password)
                    .label(label)
                    .width(None)
                    .secure()
                    .on_edit(|s: &mut State| &mut form_mut(s).password)
                    .on_change(|s: &mut State, _| form_mut(s).apply.edited())
                    .on_submit(|s: &mut State, _| submit(s))
                    .build(k)
                    .key("sign-in-password"),
            )
            .build(k),
    );
    if matches!(p.password, SecretSource::Keychain) {
        form = form.child(
            Switch::new(f.save)
                .label(match p.login {
                    Login::ApiToken => "Save secret",
                    Login::Password => "Save password",
                })
                .on_toggle(|s: &mut State| {
                    let f = form_mut(s);
                    f.save = !f.save;
                })
                .build(k)
                .key("sign-in-save"),
        );
    }
    if let Apply::Failed(why) = &f.apply {
        form = form.child(dialog::alert(why, k).key("sign-in-failure"));
    }
    let busy = f.apply.running();
    let buttons = row()
        .key("sign-in-buttons")
        .gap(8.0)
        .child(
            Button::new("Cancel")
                .variant(ButtonVariant::Ghost)
                .on_press(close)
                .build(k)
                .key("sign-in-cancel"),
        )
        .child(
            Button::new(if busy { "Signing in…" } else { "Sign in" })
                .variant(if busy {
                    ButtonVariant::Loading
                } else {
                    ButtonVariant::Submit
                })
                .disabled(busy)
                .on_press(submit)
                .build(k)
                .key("sign-in-submit"),
        );
    Dialog::new("sign-in", format!("Sign in to {}", p.name))
        .open(true)
        .fit()
        .width(400.0)
        .on_close(close)
        .child(form)
        .footer(buttons)
        .build(k, layer);
}
