//! The "Add connection" dialog: one form for Cloud Director, vSphere (vCenter or ESXi) and
//! Proxmox VE. The form only edits text; [`ConnectForm::validate`] turns it into a [`Draft`]
//! (a normalized endpoint plus the secret) or per-field errors, and is pure so it's tested
//! without a window. Secrets live in the form's `TextEdit`s only until submit, which wipes them.

use std::sync::Arc;

use baud_core::PlatformKind;
use rune::{El, TextEdit, col, row, text};
use rune_kit::{Button, ButtonVariant, Callout, Dialog, Field, Kit, SegmentedControl, TextInput};
use secrecy::SecretString;
use url::Url;

use crate::connections::{PendingAdd, TrustPrompt};
use crate::dialog::{self, form};
use crate::{Modal, State};

pub const KINDS: [PlatformKind; 3] = [
    PlatformKind::Vcd,
    PlatformKind::Vsphere,
    PlatformKind::Proxmox,
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FieldId {
    Address,
    Org,
    User,
    Password,
    TokenId,
    TokenSecret,
}

pub struct ConnectForm {
    pub kind: PlatformKind,
    pub name: TextEdit,
    pub address: TextEdit,
    pub org: TextEdit,
    pub user: TextEdit,
    pub password: TextEdit,
    /// Proxmox: sign in with an API token rather than a password.
    pub use_token: bool,
    pub token_id: TextEdit,
    pub token_secret: TextEdit,
    pub errors: Vec<(FieldId, String)>,
    pub(crate) step: Step,
    /// The address and fingerprint the user last trusted, so retrying after a wrong secret
    /// doesn't ask again.
    pub trusted: Option<(Url, String)>,
}

/// Where the dialog is.
pub(crate) enum Step {
    /// Editing the form, saying why the last attempt failed (network, credentials,
    /// certificate), if it did.
    Editing(Option<String>),
    /// A connect attempt is running.
    Checking(Arc<PendingAdd>),
    /// The server's certificate isn't publicly trusted: the dialog shows its fingerprint
    /// instead of the form until the user trusts it or goes back.
    Trust(Box<TrustPrompt>),
}

/// What the form produces: enough to build a provider's config.
#[derive(Debug)]
pub struct Draft {
    pub kind: PlatformKind,
    pub name: String,
    pub endpoint: Url,
    pub auth: DraftAuth,
}

#[derive(Debug)]
pub enum DraftAuth {
    /// VCD logs in as `user@org`.
    Vcd {
        org: String,
        user: String,
        password: SecretString,
    },
    Password {
        user: String,
        password: SecretString,
    },
    /// Proxmox API token: `user@realm!tokenname` and its secret.
    Token { id: String, secret: SecretString },
}

impl ConnectForm {
    pub fn new(kind: PlatformKind) -> Self {
        let e = || TextEdit::new("");
        Self {
            kind,
            name: e(),
            address: e(),
            org: e(),
            user: e(),
            password: e(),
            use_token: true,
            token_id: e(),
            token_secret: e(),
            errors: Vec::new(),
            step: Step::Editing(None),
            trusted: None,
        }
    }

    pub fn error(&self, id: FieldId) -> Option<&str> {
        self.errors
            .iter()
            .find(|(f, _)| *f == id)
            .map(|(_, m)| m.as_str())
    }

    /// Checks the form and builds a draft, or lists what's missing or malformed.
    pub fn validate(&self) -> Result<Draft, Vec<(FieldId, String)>> {
        let mut errors = Vec::new();
        let required = |id: FieldId, edit: &TextEdit, what: &str, errors: &mut Vec<_>| {
            let v = edit.text.trim().to_owned();
            if v.is_empty() {
                errors.push((id, format!("Enter {what}.")));
            }
            v
        };
        let endpoint = match endpoint(&self.address.text, self.kind) {
            Ok(url) => Some(url),
            Err(why) => {
                errors.push((FieldId::Address, why));
                None
            }
        };
        let secret = |edit: &TextEdit| SecretString::from(edit.text.clone());
        let auth = match self.kind {
            PlatformKind::Vcd => {
                let org = required(FieldId::Org, &self.org, "the organization", &mut errors);
                let user = required(FieldId::User, &self.user, "your user name", &mut errors);
                if self.password.text.is_empty() {
                    errors.push((FieldId::Password, "Enter your password.".into()));
                }
                DraftAuth::Vcd {
                    org,
                    user,
                    password: secret(&self.password),
                }
            }
            PlatformKind::Proxmox if self.use_token => {
                let id = required(
                    FieldId::TokenId,
                    &self.token_id,
                    "the token ID",
                    &mut errors,
                );
                if !id.is_empty() && !crate::config::is_token_id(&id) {
                    errors.push((
                        FieldId::TokenId,
                        "Token IDs look like user@realm!name.".into(),
                    ));
                }
                if self.token_secret.text.trim().is_empty() {
                    errors.push((FieldId::TokenSecret, "Enter the token secret.".into()));
                }
                DraftAuth::Token {
                    id,
                    secret: SecretString::from(self.token_secret.text.trim().to_owned()),
                }
            }
            _ => {
                let mut user = required(FieldId::User, &self.user, "your user name", &mut errors);
                // Proxmox users always carry a realm; `root` alone means the Linux PAM user.
                if self.kind == PlatformKind::Proxmox && !user.is_empty() && !user.contains('@') {
                    user.push_str("@pam");
                }
                if self.password.text.is_empty() {
                    errors.push((FieldId::Password, "Enter your password.".into()));
                }
                DraftAuth::Password {
                    user,
                    password: secret(&self.password),
                }
            }
        };
        match endpoint {
            Some(endpoint) if errors.is_empty() => {
                let name = match self.name.text.trim() {
                    "" => endpoint.host_str().unwrap_or_default().to_owned(),
                    n => n.to_owned(),
                };
                Ok(Draft {
                    kind: self.kind,
                    name,
                    endpoint,
                    auth,
                })
            }
            _ => Err(errors),
        }
    }

    /// Cancels sign-in while it is still safe to discard the attempt.
    pub fn cancel(&self) -> bool {
        match &self.step {
            Step::Checking(request) => request.cancel(),
            _ => true,
        }
    }

    /// The user changed something, so a failure shown no longer applies.
    fn edited(&mut self) {
        if let Step::Editing(failure) = &mut self.step {
            *failure = None;
        }
    }

    pub(crate) fn is_committing(&self) -> bool {
        matches!(&self.step, Step::Checking(request) if request.is_committing())
    }

    /// Wipes every secret field (their old allocations too) and drops a pending trust prompt,
    /// which holds the secret typed for it.
    pub fn wipe_secrets(&mut self) {
        self.password.replace_text("");
        self.token_secret.replace_text("");
        if let Step::Trust(_) = self.step {
            self.step = Step::Editing(None);
        }
    }
}

impl Drop for ConnectForm {
    fn drop(&mut self) {
        self.cancel();
        self.wipe_secrets();
    }
}

/// `vcd.example.com`, `10.0.0.5:8006` or `https://host/` → `https://host[:port]/`. Plain
/// `http` is refused: these APIs carry credentials. Proxmox listens on 8006 unless told.
pub fn endpoint(input: &str, kind: PlatformKind) -> Result<Url, String> {
    let input = input.trim();
    if input.is_empty() {
        return Err("Enter the server's address.".into());
    }
    let with_scheme = if input.contains("://") {
        input.to_owned()
    } else {
        format!("https://{input}")
    };
    let mut url = crate::config::endpoint(&with_scheme)?;
    if kind == PlatformKind::Proxmox && !input.contains("://") && !has_port(input) {
        let _ = url.set_port(Some(8006));
    }
    // Keep only the site: providers add their own API paths.
    url.set_path("/");
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

/// Whether the typed address names a port (`url` forgets an explicit default `:443`).
fn has_port(input: &str) -> bool {
    let authority = input
        .split(['/', '\\', '?', '#'])
        .next()
        .unwrap_or_default();
    authority
        .rsplit_once(':')
        .is_some_and(|(_, port)| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
}

// ── View ────────────────────────────────────────────────────────────────────────────────

pub fn dialog(f: &ConnectForm, k: &Kit, layer: &mut Vec<El>) {
    if let Step::Trust(prompt) = &f.step {
        return trust_dialog(prompt, k, layer);
    }
    let input = |edit: &TextEdit, label: &str, placeholder: &str, id: Option<FieldId>| {
        TextInput::new(edit)
            .label(label)
            .placeholder(placeholder)
            .width(None)
            .invalid(id.is_some_and(|id| f.error(id).is_some()))
    };
    let field = |label: &str, help: Option<&str>, id: Option<FieldId>, control: El| {
        let mut fl = Field::new().label(label);
        if let Some(h) = help {
            fl = fl.prefix(h);
        }
        fl.control(control)
            .error_opt(id.and_then(|id| f.error(id)))
            .build(k)
    };

    let kind_i = KINDS.iter().position(|x| *x == f.kind).unwrap_or(0);
    let kinds = SegmentedControl::new(&["Cloud Director", "vSphere", "Proxmox VE"], Some(kind_i))
        .label("Platform")
        .width(None)
        .on_pick(|s: &mut State, i, _| {
            let form = form_mut(s);
            form.kind = KINDS[i];
            form.errors.clear();
            form.edited();
        })
        .build(k)
        .key("connect-kind");

    let (address_help, address_hint) = match f.kind {
        PlatformKind::Vcd => (
            "The Cloud Director site, without /tenant or /provider.",
            "vcd.example.com",
        ),
        PlatformKind::Vsphere => (
            "A vCenter Server or a standalone ESXi host.",
            "vcenter.example.com",
        ),
        PlatformKind::Proxmox => (
            "Any node of the cluster. Port 8006 unless you say otherwise.",
            "pve.example.com",
        ),
    };
    let mut form = col()
        .key("connect-form")
        .w_full()
        .gap(14.0)
        .child(kinds)
        .child(field(
            "Address",
            Some(address_help),
            Some(FieldId::Address),
            input(&f.address, "Address", address_hint, Some(FieldId::Address))
                .on_edit(|s: &mut State| &mut form_mut(s).address)
                .on_change(|s: &mut State, _| clear(s, FieldId::Address))
                .build(k)
                .key("connect-address"),
        ));

    if f.kind == PlatformKind::Vcd {
        form = form.child(field(
            "Organization",
            None,
            Some(FieldId::Org),
            input(&f.org, "Organization", "MyOrg", Some(FieldId::Org))
                .on_edit(|s: &mut State| &mut form_mut(s).org)
                .on_change(|s: &mut State, _| clear(s, FieldId::Org))
                .build(k),
        ));
    }
    if f.kind == PlatformKind::Proxmox {
        let auth = SegmentedControl::new(
            &["API token", "Password"],
            Some(if f.use_token { 0 } else { 1 }),
        )
        .label("Sign in with")
        .fit()
        .on_pick(|s: &mut State, i, _| {
            let form = form_mut(s);
            form.use_token = i == 0;
            form.errors.clear();
        })
        .build(k)
        .key("connect-auth");
        form = form.child(auth);
    }
    if f.kind == PlatformKind::Proxmox && f.use_token {
        form = form
            .child(field(
                "Token ID",
                Some("Give it only the privileges baud needs."),
                Some(FieldId::TokenId),
                input(
                    &f.token_id,
                    "Token ID",
                    "baud@pve!desktop",
                    Some(FieldId::TokenId),
                )
                .on_edit(|s: &mut State| &mut form_mut(s).token_id)
                .on_change(|s: &mut State, _| clear(s, FieldId::TokenId))
                .build(k)
                .key("connect-token-id"),
            ))
            .child(field(
                "Secret",
                None,
                Some(FieldId::TokenSecret),
                input(
                    &f.token_secret,
                    "Secret",
                    "xxxxxxxx-xxxx-…",
                    Some(FieldId::TokenSecret),
                )
                .secure()
                .on_edit(|s: &mut State| &mut form_mut(s).token_secret)
                .on_change(|s: &mut State, _| clear(s, FieldId::TokenSecret))
                .on_submit(|s: &mut State, _| s.submit_connection())
                .build(k)
                .key("connect-token-secret"),
            ));
    } else {
        let user_hint = match f.kind {
            PlatformKind::Vsphere => "administrator@vsphere.local",
            PlatformKind::Proxmox => "root@pam",
            PlatformKind::Vcd => "jdoe",
        };
        form = form
            .child(field(
                "User",
                None,
                Some(FieldId::User),
                input(&f.user, "User", user_hint, Some(FieldId::User))
                    .on_edit(|s: &mut State| &mut form_mut(s).user)
                    .on_change(|s: &mut State, _| clear(s, FieldId::User))
                    .build(k),
            ))
            .child(field(
                "Password",
                None,
                Some(FieldId::Password),
                input(&f.password, "Password", "Required", Some(FieldId::Password))
                    .secure()
                    .on_edit(|s: &mut State| &mut form_mut(s).password)
                    .on_change(|s: &mut State, _| clear(s, FieldId::Password))
                    .on_submit(|s: &mut State, _| s.submit_connection())
                    .build(k),
            ));
    }
    form = form.child(field(
        "Name",
        None,
        None,
        input(&f.name, "Name", "Optional", None)
            .on_edit(|s: &mut State| &mut form_mut(s).name)
            .build(k),
    ));
    if let Step::Editing(Some(why)) = &f.step {
        form = form.child(dialog::alert(why, k).key("connect-failure"));
    }

    let committing = f.is_committing();
    let busy = matches!(f.step, Step::Checking(_));
    let buttons = row()
        .key("connect-buttons")
        .gap(8.0)
        .child(
            Button::new("Cancel")
                .variant(ButtonVariant::Ghost)
                .disabled(committing)
                .on_press(close)
                .build(k)
                .key("connect-cancel"),
        )
        .child(
            Button::new(if committing {
                "Saving…"
            } else if busy {
                "Connecting…"
            } else {
                "Connect"
            })
            .variant(if busy {
                ButtonVariant::Loading
            } else {
                ButtonVariant::Submit
            })
            .disabled(busy)
            .on_press(|s: &mut State| s.submit_connection())
            .build(k)
            .key("connect-submit"),
        );

    Dialog::new("connect", "Add connection")
        .open(true)
        .fit()
        .width(460.0)
        .close_disabled(committing)
        .on_close(close)
        .body_padded(true)
        .body_scrollable(true)
        .child(form)
        .footer(buttons)
        .build(k, layer);
}

/// Where the user can read the certificate's fingerprint on the server's side, to compare.
pub fn where_to_compare(kind: PlatformKind) -> &'static str {
    match kind {
        PlatformKind::Vsphere => {
            "Compare it with the SHA-256 thumbprint in Certificate Management in the vSphere Client, or Certificates in the ESXi Host Client. Trust it only if they match."
        }
        PlatformKind::Vcd => {
            "Compare it with the SHA-256 fingerprint your Cloud Director administrator gives you, or with “openssl x509 -noout -fingerprint -sha256” of the site's certificate. Trust it only if they match."
        }
        PlatformKind::Proxmox => {
            "Compare it with “pvenode cert info”, or the node's Certificates page. Trust it only if they match."
        }
    }
}

/// "This server's certificate isn't from a trusted authority" (or "has changed"): the
/// fingerprint to compare with what the server's own tools show, and a button that pins it
/// and connects.
fn trust_dialog(prompt: &TrustPrompt, k: &Kit, layer: &mut Vec<El>) {
    let pad = crate::view::dialog_padding(k);
    let shown = baud_net::display_fingerprint(&prompt.fingerprint);
    // 32 pairs in two rows of 16, so it reads like `pvenode` or openssl output and never wraps
    // mid-pair.
    let pairs: Vec<&str> = shown.split(':').collect();
    let line = |pairs: &[&str]| {
        let line = text(pairs.join(":")).font(k.ty.mono).color(k.c.text_base);
        line.selectable(true)
    };
    let lines = Callout::neutral().children(pairs.chunks(16).map(line));
    let lines = lines.build(k).key("connect-fingerprint");
    let para = |s: String| text(s).font(k.ty.ui).color(k.c.text_base).wrap().w_full();
    let body = col()
        .key("connect-trust")
        .w_full()
        .gap(12.0)
        .px(pad)
        .pb(pad)
        .child(para(match prompt.renewing() {
            true => format!(
                "The certificate of {} has changed since you trusted it. The new one's SHA-256 fingerprint is:",
                prompt.host
            ),
            false => format!(
                "The certificate of {} isn't from a trusted authority. Its SHA-256 fingerprint is:",
                prompt.host
            ),
        }))
        .child(lines)
        .child(
            text(where_to_compare(prompt.kind()))
                .key("connect-trust-where")
                .font(k.ty.caption())
                .color(k.c.text_muted)
                .wrap()
                .w_full(),
        );
    let buttons = row()
        .key("connect-buttons")
        .gap(8.0)
        .child(
            Button::new("Back")
                .variant(ButtonVariant::Ghost)
                .on_press(crate::connections::back)
                .build(k)
                .key("connect-back"),
        )
        .child(
            Button::new(if prompt.renewing() {
                "Trust the new certificate"
            } else {
                "Trust and connect"
            })
            .variant(ButtonVariant::Submit)
            .on_press(crate::connections::trust)
            .build(k)
            .key("connect-trust-ok"),
        );
    Dialog::new("connect", "Check the server's certificate")
        .open(true)
        .fit()
        .width(460.0)
        .on_close(close)
        .child(body)
        .footer(buttons)
        .build(k, layer);
}

fn close(s: &mut State) {
    if matches!(&s.ui.modal, Modal::Connect(f) if f.cancel()) {
        s.ui.modal = Modal::None;
    }
}

fn form_mut(s: &mut State) -> &mut ConnectForm {
    form!(s, Connect)
}

fn clear(s: &mut State, id: FieldId) {
    let form = form_mut(s);
    form.errors.retain(|(f, _)| *f != id);
    form.edited();
}
