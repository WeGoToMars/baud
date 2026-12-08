use secrecy::SecretString;

/// Everything needed to open one console session. URLs and tickets are the only
/// authentication, so they're held as secrets and never printed. Every variant says which
/// certificate the console's server may present ([`ConsoleEndpoint::tls`]).
#[derive(Debug)]
pub enum ConsoleEndpoint {
    /// `wss://…` with subprotocol `binary`; the ticket is embedded in the URL. Cloud Director's
    /// console proxy has a public certificate; an ESXi host's is pinned by the thumbprint
    /// vCenter handed out with the ticket.
    VmwareMks { url: SecretString, tls: Trust },
    /// `wss://…` VNC over WebSocket; `password` is the VNC password (Proxmox: the ticket).
    /// `tls` is how the API connection trusts the server, which serves the console too.
    Vnc {
        url: SecretString,
        password: Option<SecretString>,
        headers: Vec<(String, SecretString)>,
        tls: Trust,
    },
}

impl ConsoleEndpoint {
    /// Which certificate the console's server may present.
    pub fn tls(&self) -> &Trust {
        match self {
            ConsoleEndpoint::VmwareMks { tls, .. } | ConsoleEndpoint::Vnc { tls, .. } => tls,
        }
    }
}

/// Which server certificate a connection accepts, for its API and its consoles. Providers fill
/// a console's from their API connection's (or, for vSphere, from the thumbprint the
/// authenticated API returned with the ticket), so a console never trusts more than the
/// connection did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Trust {
    /// A certificate the OS trusts (its store, so an enterprise CA IT installed counts too)
    /// for the server's name.
    WebPki,
    /// Exactly the leaf certificate with this SHA-256 fingerprint (hex, colons optional).
    PinSha256(String),
    /// Exactly the leaf certificate with this SHA-1 thumbprint (hex, colons optional): what a
    /// `vmrc://` link names its server's certificate by.
    PinSha1(String),
}

impl Trust {
    /// The trust for `host` on a connection made to `server`: a pin names that server's
    /// certificate only.
    pub fn for_host(&self, host: &str, server: &str) -> Trust {
        let bare = |h: &str| h.trim_matches(['[', ']']).to_ascii_lowercase();
        match self {
            Trust::PinSha256(_) | Trust::PinSha1(_) if bare(host) == bare(server) => self.clone(),
            _ => Trust::WebPki,
        }
    }
}
