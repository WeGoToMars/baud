use std::io;
use std::path::Path;
use std::time::Duration;

use crate::task::TaskRef;

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Where an error happened, for messages and bug reports. Never holds secrets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ErrorCtx {
    pub operation: &'static str,
    /// The server's request id when it sends one (`x-vmware-vcloud-request-id`).
    pub request_id: Option<String>,
}

impl ErrorCtx {
    pub fn new(operation: &'static str) -> Self {
        Self {
            operation,
            request_id: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AuthError {
    #[error("Invalid username or password")]
    InvalidCredentials,
    #[error("Session expired")]
    SessionExpired,
    #[error("A second factor is required")]
    SecondFactorRequired,
    /// We logged out: nothing is sent any more.
    #[error("Signed out")]
    SignedOut,
    #[error("{}", sentence(.0))]
    Other(String),
}

/// A failure. `Display` is the reason alone, in the user's words, as it goes on a line of its
/// own under what failed; which kind of failure it was is the variant, which `Debug` shows.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Auth(#[from] AuthError),
    #[error("{}", .detail.as_deref().map_or("Permission denied".into(), sentence))]
    Forbidden {
        detail: Option<String>,
        ctx: ErrorCtx,
    },
    #[error("Not found")]
    NotFound { ctx: ErrorCtx },
    /// VCD answers 403 both for "doesn't exist" and "not yours". Don't treat it as deleted.
    #[error("Not found or not permitted")]
    NotFoundOrForbidden { ctx: ErrorCtx },
    #[error("{}", sentence(.message))]
    InvalidState { message: String, ctx: ErrorCtx },
    /// `what` names it for logs and bug reports; the user knows what they asked for.
    #[error("Not supported here")]
    Unsupported { what: &'static str },
    /// Refused for good, in words that say why: the server's, or baud's own check.
    #[error("{}", sentence(.message))]
    Invalid { message: String, ctx: ErrorCtx },
    /// A local file could not be read, written or used.
    #[error("{}", sentence(.0))]
    Local(String),
    #[error("Rate limited")]
    RateLimited { retry_after: Option<Duration> },
    #[error("{}", sentence(.0))]
    Tls(String),
    /// The server shows another certificate than the one pinned for it: renewed, or someone
    /// is in between. `fingerprint` is the new one's SHA-256 (64 lowercase hex digits).
    #[error("The server's certificate has changed since you trusted it")]
    CertificateChanged { fingerprint: String },
    #[error("{}", sentence(.0))]
    Network(String),
    #[error("{}", sentence(.message))]
    Server {
        status: u16,
        code: Option<String>,
        message: String,
        ctx: ErrorCtx,
    },
    #[error("{}", sentence(.message))]
    TaskFailed { task: TaskRef, message: String },
    #[error("Cancelled")]
    Cancelled,
    /// A server's reply that can't be read: not what its API documents. `Display` and `Debug`
    /// keep the detail for the log; [`Error::user_message`] shows one fixed line instead.
    #[error("{}", sentence(.0))]
    Protocol(String),
}

/// `s` with its first letter in upper case: a server's or a library's words start a line. A
/// first word that is a name stays as it is: baud, or one with capitals, digits or dots of its
/// own ("vApp", "iSCSI", "qcow2", "disk.vmdk", a path).
fn sentence(s: &str) -> String {
    let first = s.split_whitespace().next().unwrap_or_default();
    let word = first.trim_end_matches(|c: char| c.is_ascii_punctuation());
    let plain = word != "baud" && word.chars().all(|c| c.is_lowercase() || "'’".contains(c));
    let mut c = s.chars();
    match c.next() {
        Some(f) if plain => f.to_uppercase().chain(c).collect(),
        _ => s.to_owned(),
    }
}

impl Error {
    pub fn local_file(path: &Path, error: io::Error) -> Self {
        Self::Local(format!("{error} ({})", path.display()))
    }

    /// Appends a note, including its leading punctuation, to the error's message, in place of
    /// the message's own closing full stop.
    pub fn with_note(mut self, note: &str) -> Self {
        let message = match &mut self {
            Self::TaskFailed { message, .. }
            | Self::Invalid { message, .. }
            | Self::InvalidState { message, .. }
            | Self::Server { message, .. }
            | Self::Local(message)
            | Self::Network(message) => message,
            _ => {
                let message = self.user_message();
                return Self::InvalidState {
                    message: format!("{}{note}", message.trim_end_matches('.')),
                    ctx: ErrorCtx::new("clean up"),
                };
            }
        };
        message.truncate(message.trim_end_matches('.').len());
        message.push_str(note);
        self
    }

    /// Worth retrying the same request later without user action.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Network(_) | Self::RateLimited { .. } => true,
            Self::Server { status, .. } => matches!(status, 502..=504),
            _ => false,
        }
    }

    fn ctx(&self) -> Option<&ErrorCtx> {
        match self {
            Self::Forbidden { ctx, .. }
            | Self::NotFound { ctx }
            | Self::NotFoundOrForbidden { ctx }
            | Self::InvalidState { ctx, .. }
            | Self::Invalid { ctx, .. }
            | Self::Server { ctx, .. } => Some(ctx),
            _ => None,
        }
    }

    /// Safe to show: no secrets, plus the request id when there is one. A reply that can't be
    /// read shows one fixed line, and its detail goes to the log.
    pub fn user_message(&self) -> String {
        if let Self::Protocol(detail) = self {
            tracing::warn!(detail, "unexpected server reply");
            return "The server sent an unexpected reply.".into();
        }
        match self.ctx().and_then(|c| c.request_id.as_deref()) {
            Some(id) => format!("{self} (request {id})"),
            None => self.to_string(),
        }
    }

    /// Work that panicked: a bug, whose details the log has.
    pub fn internal() -> Self {
        Self::InvalidState {
            message: "Something went wrong. The log has the details.".into(),
            ctx: ErrorCtx::new("internal"),
        }
    }

    /// What a server's failure status says when the server sends no words of its own.
    pub fn status_reason(status: u16) -> &'static str {
        match status {
            502..=504 => "The server isn't answering right now. Try again in a moment.",
            500..=599 => "The server ran into a problem.",
            _ => "The server refused the request.",
        }
    }

    /// A failure of the first request at sign-in. A reply baud can't read, or a 404, means the
    /// address points at something other than `platform`, such as a web page. `platform` is the
    /// name people know it by, such as "Proxmox VE".
    pub fn at_sign_in(self, platform: &str) -> Self {
        match self {
            Self::Protocol(_) | Self::NotFound { .. } => Self::Invalid {
                message: format!("This address doesn't answer as {platform}. Check the address."),
                ctx: ErrorCtx::new("connect"),
            },
            e => e,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Error;

    /// A reply that can't be read shows one line, whatever the API's words; `Display`, which
    /// the log gets, keeps them. A note on what was left behind still shows after it.
    #[test]
    fn an_unreadable_reply_shows_one_line() {
        let e = Error::Protocol("VmSpecSection has no numCpus".into());
        assert_eq!(e.to_string(), "VmSpecSection has no numCpus");
        assert_eq!(e.user_message(), "The server sent an unexpected reply.");
        let noted = e.with_note(". Couldn't clean up VM 104.");
        assert_eq!(
            noted.user_message(),
            "The server sent an unexpected reply. Couldn't clean up VM 104."
        );
    }

    /// A reason from a server or a library starts its line with a capital, but a name keeps
    /// its own spelling.
    #[test]
    fn a_reason_starts_with_a_capital_unless_it_starts_with_a_name() {
        let shown = |s: &str| Error::Local(s.into()).to_string();
        assert_eq!(shown("can't remove VM 100"), "Can't remove VM 100");
        assert_eq!(shown("failed: no space"), "Failed: no space");
        assert_eq!(shown("élan vital"), "Élan vital");
        for name in [
            "baud needs Cloud Director 10.6 or later",
            "vApp/VM reached its snapshot limit",
            "disk.qcow2 only holds changes",
            "qcow2 v1 isn't read",
            "/tmp/a.iso: denied",
            "500 from the proxy",
            "",
        ] {
            assert_eq!(shown(name), name);
        }
    }
}
