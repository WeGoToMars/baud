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
    /// Unparseable response or console decode error.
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

    /// Appends a note, including its leading punctuation, to the error's message.
    pub fn with_note(mut self, note: &str) -> Self {
        let message = match &mut self {
            Self::TaskFailed { message, .. }
            | Self::Invalid { message, .. }
            | Self::InvalidState { message, .. }
            | Self::Server { message, .. }
            | Self::Local(message)
            | Self::Network(message)
            | Self::Protocol(message) => message,
            _ => {
                return Self::InvalidState {
                    message: format!("{self}{note}"),
                    ctx: ErrorCtx::new("clean up"),
                };
            }
        };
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

    /// Safe to show: no secrets, plus the request id when there is one.
    pub fn user_message(&self) -> String {
        match self.ctx().and_then(|c| c.request_id.as_deref()) {
            Some(id) => format!("{self} (request {id})"),
            None => self.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Error;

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
