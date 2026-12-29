//! Connection profiles. They live in `connections.toml` in the platform config directory
//! (macOS: `~/Library/Application Support/baud/`, Linux: `~/.config/baud/`, Windows:
//! `%APPDATA%\baud\`), or wherever `BAUD_CONFIG_FILE` points. The file holds no secrets:
//! passwords come from a file the profile names or from the OS keychain.
//!
//! ```toml
//! [[connection]]
//! name = "Acme lab"
//! kind = "vcd"
//! endpoint = "https://vcloud.example.edu/"
//! org = "Acme"
//! user = "jdoe"
//! vdc = "aaaaaaaa-0000-4000-8000-000000000009"   # optional: list only this VDC
//! password_file = "~/.secrets/vcd-password"      # optional: else the OS keychain
//! # id = "…uuid…"                  # optional: else derived from kind, endpoint, org and user
//!
//! [[connection]]
//! name = "PVE lab"
//! kind = "proxmox"
//! endpoint = "https://192.0.2.50:8006/"
//! token_id = "baud@pve!desktop"   # an API token; or: user = "root@pam"
//! secret_file = "~/.secrets/pve"  # optional: else the OS keychain (password_file works too)
//! fingerprint = "01:23:45:…:EF"    # optional: the certificate's SHA-256 (`pvenode cert info`)
//!
//! [[connection]]
//! name = "Lab vCenter"
//! kind = "vsphere"                 # vCenter Server or a standalone ESXi host
//! endpoint = "https://vcenter.example.edu/"
//! user = "administrator@vsphere.local"   # on ESXi usually root
//! password_file = "~/.secrets/vc"  # optional: else the OS keychain
//! fingerprint = "7D:3E:…:A0:11"   # optional: the certificate's SHA-256 thumbprint
//! ```
//!
//! The file also keeps the screenshot and recording settings in `[capture]` ([`capture`]), the
//! agent server's settings and what agents may do in `[mcp]` ([`mcp`]), and the machines and
//! groups starred on this computer in `[favorites]` ([`favorites`]): under each connection's id,
//! `kind:id` with the platform's own id. The kinds are `vm`, `container` (Proxmox LXC) and
//! `group` (a Cloud Director or vSphere vApp, a Proxmox pool).
//!
//! ```toml
//! [favorites]
//! 0b6f4c3e-9d1a-4e57-8a7e-2f1c5b9d3a60 = ["vm:urn:vcloud:vm:5e1f…", "group:urn:vcloud:vapp:77a0…"]
//! ```
//!
//! Under `[console_typing."<connection id>"]`, set a machine's ID to `"fast"` (5 ms) or
//! `"turbo"` (0 ms). Other machines use the standard 15 ms delay between key events.
//!
//! Any kind of connection may have a `fingerprint`. Without one the server needs a certificate
//! the OS trusts. With it, exactly that certificate is accepted, and a different one (say,
//! after a renewal) stops the connection until the user has compared the new one and trusted
//! it ([`repin`]): baud never re-trusts silently. The Add connection dialog writes the
//! fingerprint after the user has compared it (`baud_net::check_certificate`).
//!
//! An entry baud can't use is reported at launch and skipped. Edits keep such entries, the
//! file's comments and its layout, and go through a symlink to the file it points to.
//!
//! Each profile keeps its keychain item under its own service (Rune keeps one item per
//! service): `baud/vcd:<user>@<org>@<host>:<port>` for Cloud Director,
//! `baud/proxmox:<user or token id>@<host[:port]>` for Proxmox and
//! `baud/vsphere:<user>@<host[:port]>` for vSphere ([`Profile::keychain_service`]).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use baud_core::{AuthError, ConnectionId, Error, PlatformKind, Provider, Result, Trust};
use rune::credentials::Credentials;
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use serde::de::IgnoredAny;
use toml_edit::{ArrayOfTables, DocumentMut, Table};
use url::Url;

pub mod arrange;
pub mod capture;
pub mod console_typing;
pub mod favorites;
pub mod links;
pub mod mcp;
mod write;
use write::{replace, stage};

pub const FILE_NAME: &str = "connections.toml";
static PROFILE_EDITS: Mutex<()> = Mutex::new(());

/// One saved connection. Holds where its secrets are, never the secrets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Profile {
    pub id: ConnectionId,
    pub name: String,
    pub kind: PlatformKind,
    pub endpoint: Url,
    /// Cloud Director's organization; empty for the other kinds.
    pub org: String,
    /// Who signs in: a user name or, with [`Login::ApiToken`], the token id.
    pub user: String,
    pub login: Login,
    /// VCD: restrict lists to this VDC (uuid, URN or href).
    pub vdc: Option<String>,
    /// The password, or the API token's secret.
    pub password: SecretSource,
    /// The server certificate's SHA-256 (64 lowercase hex digits) to accept instead of what
    /// the OS trusts.
    pub fingerprint: Option<String>,
}

/// How a profile signs in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Login {
    Password,
    /// Proxmox API token: the user is `user@realm!name`, the secret the token's.
    ApiToken,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SecretSource {
    File(PathBuf),
    /// The OS keychain, under [`Profile::keychain_service`].
    Keychain,
}

/// What [`load`] found.
#[derive(Debug, Default)]
pub struct Loaded {
    pub profiles: Vec<Profile>,
    /// Human-readable problems (a bad file or entry). Never contain secrets.
    pub problems: Vec<String>,
    /// The `[capture]` settings, their defaults where the file has none.
    pub capture: capture::Settings,
    pub console_typing: console_typing::Settings,
    pub favorites: favorites::Favorites,
    pub links: links::Settings,
    /// The agent server's settings.
    pub mcp: mcp::Settings,
}

pub(crate) fn config_dir() -> Option<PathBuf> {
    Some(rune::dirs::AppDirs::new("baud")?.config().to_owned())
}

/// The profiles file's location.
pub fn config_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("BAUD_CONFIG_FILE").filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(p));
    }
    config_dir().map(|d| d.join(FILE_NAME))
}

/// Reads the profiles file (a missing file is not a problem).
pub fn load() -> Loaded {
    config_path().map_or_else(Loaded::default, |path| load_from(&path))
}

/// Reads the profiles file at `path`.
pub fn load_from(path: &Path) -> Loaded {
    let file = open(path);
    let unread = file.as_ref().err().cloned();
    let nothing = |problem| (DocumentMut::new(), Vec::new(), vec![problem]);
    let (doc, profiles, mut problems) = file.unwrap_or_else(nothing);
    let agents = match unread {
        Some(why) => mcp::unread(why),
        None => mcp::read(&doc, path, &mut problems),
    };
    Loaded {
        capture: capture::read(&doc, path, &mut problems),
        console_typing: console_typing::read(&doc, path, &mut problems),
        favorites: favorites::read(&doc, path, &mut problems),
        links: links::read(&doc, path, &mut problems),
        mcp: agents,
        profiles,
        problems,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum RawKind {
    Vcd,
    Proxmox,
    Vsphere,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProfile {
    id: Option<ConnectionId>,
    name: Option<String>,
    kind: RawKind,
    endpoint: String,
    org: Option<String>,
    user: Option<String>,
    token_id: Option<String>,
    vdc: Option<String>,
    password_file: Option<PathBuf>,
    secret_file: Option<PathBuf>,
    fingerprint: Option<String>,
    /// Refuse plaintext secrets with a clear message rather than "unknown field".
    password: Option<IgnoredAny>,
    secret: Option<IgnoredAny>,
    token_secret: Option<IgnoredAny>,
    user_file: Option<IgnoredAny>,
}

/// A profiles file as read: the document, its profiles and its problems.
type File = (DocumentMut, Vec<Profile>, Vec<String>);

/// The profiles file at `path` (a missing one reads as empty). See [`read`].
fn open(path: &Path) -> Result<File, String> {
    let at = path.display(); // `BAUD_CONFIG_FILE` can put it anywhere
    match std::fs::read_to_string(path) {
        Ok(text) => read(&text, path.parent()).map_err(|e| format!("{e} ({at})")),
        // A link to a missing file isn't a new file: writing one would replace the link.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !path.is_symlink() => read("", None),
        Err(e) => Err(format!("Couldn't read {at} ({})", e.kind())),
    }
}

/// Reads a profiles file. A bad entry is a problem that doesn't block the others. Relative
/// paths resolve against `base` (the file's folder); `~/` against the home directory.
fn read(text: &str, base: Option<&Path>) -> Result<File, String> {
    let mut doc: DocumentMut = text.parse().map_err(|e: toml_edit::TomlError| {
        let at = e.span().map_or(0, |span| span.start);
        let line = 1 + text.bytes().take(at).filter(|&b| b == b'\n').count();
        format!("Invalid connections TOML at line {line}")
    })?;
    let known = [
        "connection",
        "capture",
        "console_typing",
        "favorites",
        "links",
        "mcp",
    ];
    let stray = doc.iter().any(|(k, _)| !known.contains(&k));
    let only =
        "Only [[connection]], [capture], [console_typing], [favorites], [links] and [mcp] are read";
    let stray = stray.then(|| only.into());
    let mut problems = Vec::from_iter(stray);
    let mut profiles: Vec<Profile> = Vec::new();
    for (i, table) in connections(&mut doc)?.iter().enumerate() {
        let why = match entry(table, base) {
            Ok(p) if !profiles.iter().any(|q| q.id == p.id) => {
                profiles.push(p);
                continue;
            }
            Ok(_) => "The same connection is listed twice".into(),
            Err(why) => why,
        };
        problems.push(format!("Skipped connection {}\n{why}", i + 1));
    }
    Ok((doc, profiles, problems))
}

/// The `[[connection]]` tables. An inline `connection = [{…}]` list reads as tables.
fn connections(doc: &mut DocumentMut) -> Result<&mut ArrayOfTables, String> {
    let item = doc
        .entry("connection")
        .or_insert(ArrayOfTables::new().into());
    if let Some(list) = item
        .as_array()
        .filter(|a| a.iter().all(|v| v.is_inline_table()))
    {
        let tables = list.iter().filter_map(|v| v.as_inline_table().cloned());
        *item = ArrayOfTables::from_iter(tables.map(toml_edit::InlineTable::into_table)).into();
    }
    item.as_array_of_tables_mut()
        .ok_or_else(|| "Write each connection as a [[connection]] table".to_owned())
}

/// One `[[connection]]` table, checked for its kind.
fn entry(table: &Table, base: Option<&Path>) -> Result<Profile, String> {
    let raw: RawProfile = toml_edit::de::from_document(DocumentMut::from(table.clone()))
        .map_err(|_| "Invalid or unsupported profile fields".to_owned())?;
    if raw.password.is_some() || raw.secret.is_some() || raw.token_secret.is_some() {
        return Err("Passwords and secrets don't go in this file; use password_file, secret_file or the keychain".into());
    }
    if raw.user_file.is_some() {
        return Err("user_file is no longer read; put the user name in user".into());
    }
    let endpoint = endpoint(&raw.endpoint)?;
    let host = endpoint.host_str().unwrap_or_default().to_owned();
    let nonempty = |v: Option<String>| v.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
    let (kind, kind_key) = match raw.kind {
        RawKind::Vcd => (PlatformKind::Vcd, "vcd"),
        RawKind::Proxmox => (PlatformKind::Proxmox, "proxmox"),
        RawKind::Vsphere => (PlatformKind::Vsphere, "vsphere"),
    };
    let label = kind.label();
    let only = |what: &str, given: bool, allowed: bool| match given && !allowed {
        true => Err(format!("{what} doesn't apply to {label} connections")),
        false => Ok(()),
    };
    let vcd = kind == PlatformKind::Vcd;
    let proxmox = kind == PlatformKind::Proxmox;
    only("org", raw.org.is_some(), vcd)?;
    only("vdc", raw.vdc.is_some(), vcd)?;
    only("token_id", raw.token_id.is_some(), proxmox)?;
    only("secret_file", raw.secret_file.is_some(), proxmox)?;
    let org = if vcd {
        nonempty(raw.org).ok_or("org is required")?
    } else {
        String::new()
    };

    let (user, login) = match (nonempty(raw.token_id), nonempty(raw.user)) {
        (Some(t), None) => (t, Login::ApiToken),
        (None, Some(u)) => (u, Login::Password),
        (None, None) if !proxmox => return Err("user is required".into()),
        (None, None) => return Err("token_id or user is required".into()),
        (Some(_), Some(_)) => return Err("Give token_id or user, not both".into()),
    };
    validate_user(kind, login, &user)?;
    let password = match (raw.password_file, raw.secret_file) {
        (Some(f), None) | (None, Some(f)) => SecretSource::File(resolve(&f, base)),
        (None, None) => SecretSource::Keychain,
        (Some(_), Some(_)) => return Err("Give password_file or secret_file, not both".into()),
    };
    let fingerprint = match raw.fingerprint {
        Some(f) => Some(
            baud_net::normalize_fingerprint(&f)
                .ok_or("fingerprint should be a SHA-256: 32 hex pairs, colons optional")?,
        ),
        None => None,
    };
    let id = raw
        .id
        .unwrap_or_else(|| stable_id(kind_key, &endpoint, &org, &user));
    let name = raw
        .name
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| match vcd {
            true => format!("{org} @ {host}"),
            false => host.clone(),
        });
    Ok(Profile {
        id,
        name,
        kind,
        endpoint,
        org,
        user,
        login,
        vdc: nonempty(raw.vdc),
        password,
        fingerprint,
    })
}

/// `user@realm!name`.
pub fn is_token_id(id: &str) -> bool {
    id.split_once('!')
        .is_some_and(|(user, name)| has_realm(user) && !name.is_empty() && !name.contains('!'))
}

fn has_realm(user: &str) -> bool {
    user.rsplit_once('@')
        .is_some_and(|(name, realm)| !name.is_empty() && !realm.is_empty())
}

fn validate_user(kind: PlatformKind, login: Login, user: &str) -> Result<(), String> {
    if user.trim().is_empty() {
        return Err("The user name is empty".into());
    }
    match (kind, login) {
        (PlatformKind::Proxmox, Login::ApiToken) if !is_token_id(user) => {
            Err("token_id should look like user@realm!name".into())
        }
        (PlatformKind::Proxmox, Login::Password) if !has_realm(user) => {
            Err("The Proxmox user needs a realm, like root@pam".into())
        }
        _ => Ok(()),
    }
}

fn stable_id(kind: &str, endpoint: &Url, org: &str, user: &str) -> ConnectionId {
    ConnectionId::stable(&format!("{kind}|{endpoint}|{}|{user}", org.to_lowercase()))
}

/// `https://host[/path]`, with a trailing slash so API paths join under it.
pub fn endpoint(s: &str) -> Result<Url, String> {
    let mut url = Url::parse(s.trim()).map_err(|_| "That doesn't look like a server address.")?;
    validate_endpoint(&url)?;
    // URL parsing can erase empty userinfo, so also inspect the original authority.
    let authority = s
        .split_once(':')
        .map(|(_, rest)| rest)
        .unwrap_or_default()
        .replace(['\t', '\n', '\r'], "");
    if authority
        .trim_start_matches(['/', '\\'])
        .split(['/', '\\', '?', '#'])
        .next()
        .is_some_and(|part| part.contains('@'))
    {
        return Err("Use a plain https://host/ URL without a user name or password.".into());
    }
    url.set_query(None);
    url.set_fragment(None);
    if !url.path().ends_with('/') {
        let path = format!("{}/", url.path());
        url.set_path(&path);
    }
    Ok(url)
}

fn validate_endpoint(url: &Url) -> Result<(), String> {
    if url.scheme() != "https" {
        return Err("Use an https:// address.".into());
    }
    if url.host_str().is_none_or(str::is_empty)
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("Use a plain https://host/ URL without a user name or password.".into());
    }
    Ok(())
}

fn resolve(p: &Path, base: Option<&Path>) -> PathBuf {
    if let Ok(rest) = p.strip_prefix("~")
        && let Some(home) = rune::dirs::home()
    {
        return home.join(rest);
    }
    match base {
        Some(b) if p.is_relative() => b.join(p),
        _ => p.to_path_buf(),
    }
}

fn auth(msg: String) -> Error {
    Error::Auth(AuthError::Other(msg))
}

impl Profile {
    /// How the sidebar shows this connection while it logs in.
    pub fn connecting(&self) -> baud_engine::ConnectionView {
        baud_engine::ConnectionView {
            id: self.id,
            name: self.name.clone(),
            kind: self.kind,
            user: String::new(),
            status: baud_engine::ConnStatus::Loading,
        }
    }

    /// The keychain service this profile's password or token secret is stored under.
    pub fn keychain_service(&self) -> String {
        let (user, host) = (&self.user, self.endpoint.host_str().unwrap_or_default());
        match self.kind {
            PlatformKind::Vcd => {
                let port = self.endpoint.port_or_known_default().unwrap_or(443);
                format!("baud/vcd:{user}@{}@{host}:{port}", self.org)
            }
            kind => {
                let port = self
                    .endpoint
                    .port()
                    .map_or(String::new(), |p| format!(":{p}"));
                format!("baud/{}:{user}@{host}{port}", kind_key(kind))
            }
        }
    }

    /// Whether a new connection should check the server's certificate first, offering to pin
    /// it if the OS doesn't trust it (`baud_net::check_certificate`).
    pub fn wants_trust_check(&self) -> bool {
        self.fingerprint.is_none()
    }

    /// Updates an existing saved profile's keychain secret after manual sign-in.
    pub fn save_password(&self, password: &SecretString) -> Result<()> {
        let path =
            config_path().ok_or_else(|| auth("No config directory on this system".into()))?;
        let _edit = PROFILE_EDITS.lock().unwrap_or_else(|e| e.into_inner());
        let (_, profiles, _) = open(&path).map_err(auth)?;
        if self.password != SecretSource::Keychain || !profiles.contains(self) {
            return Err(auth("This connection changed elsewhere".into()));
        }
        let secret = password.expose_secret().as_bytes();
        Credentials::system()
            .write(&self.keychain_service(), &self.user, secret)
            .map_err(|_| auth("Couldn't save the keychain entry".into()))
    }

    /// The stored password or token secret.
    fn secret(&self) -> Result<SecretString> {
        let missing = "No saved password";
        let unreadable = || auth("Can't read the saved password".into());
        match &self.password {
            SecretSource::File(f) => baud_core::read_secret_file(f)
                .map_err(|_| auth("Can't read the password file".into())),
            SecretSource::Keychain => match Credentials::system().read(&self.keychain_service()) {
                Ok(Some(saved)) => std::str::from_utf8(saved.secret())
                    .map(SecretString::from)
                    .map_err(|_| unreadable()),
                Ok(None) => Err(auth(missing.into())),
                Err(_) => Err(unreadable()),
            },
        }
    }
}

/// Logs in with `profile`'s stored credentials. Run it on the engine (`Engine::connect`); the
/// result's `info().conn` is `profile.id`.
pub async fn connect(profile: Profile) -> Result<Arc<dyn Provider>> {
    // The keychain may block on a prompt: keep it off the async workers.
    let p = profile.clone();
    let secret = tokio::task::spawn_blocking(move || p.secret())
        .await
        .map_err(|_| Error::Canceled)??;
    connect_with(profile, secret).await
}

/// Logs in with a password the user just typed (the sign-in form), not the stored one. For
/// [`Login::ApiToken`] profiles it is the token's secret.
pub async fn connect_with(profile: Profile, password: SecretString) -> Result<Arc<dyn Provider>> {
    validate_endpoint(&profile.endpoint).map_err(auth)?;
    validate_user(profile.kind, profile.login, &profile.user).map_err(auth)?;
    let user = profile.user;
    let tls = profile.fingerprint.map_or(Trust::WebPki, Trust::PinSha256);
    match profile.kind {
        PlatformKind::Proxmox => {
            let auth = match profile.login {
                Login::ApiToken => baud_proxmox::ProxmoxAuth::ApiToken {
                    id: user,
                    secret: password,
                },
                Login::Password => {
                    let (name, realm) = user.rsplit_once('@').ok_or_else(|| {
                        auth("The Proxmox user needs a realm, like root@pam".into())
                    })?;
                    baud_proxmox::ProxmoxAuth::Password {
                        user: name.to_owned(),
                        realm: realm.to_owned(),
                        password,
                    }
                }
            };
            let cfg = baud_proxmox::ProxmoxConfig {
                conn: profile.id,
                endpoint: profile.endpoint,
                auth,
                tls,
            };
            Ok(baud_proxmox::connect(cfg).await?)
        }
        PlatformKind::Vsphere => {
            let cfg = baud_vsphere::VsphereConfig {
                conn: profile.id,
                endpoint: profile.endpoint,
                user,
                password,
                tls,
            };
            Ok(baud_vsphere::connect(cfg).await?)
        }
        PlatformKind::Vcd => {
            let cfg = baud_vcd::VcdConfig {
                conn: profile.id,
                endpoint: profile.endpoint,
                org: profile.org,
                user,
                password,
                vdc: profile.vdc,
                tls,
            };
            Ok(baud_vcd::connect(cfg).await?)
        }
    }
}

/// On a standalone ESXi host that a vCenter manages: that vCenter's address. Adding the
/// vCenter instead is better; changes made on the host behind its back confuse it.
pub fn managing_vcenter(provider: &dyn Provider) -> Option<String> {
    let esx = provider
        .as_any()
        .downcast_ref::<baud_vsphere::VsphereProvider>()?;
    esx.managing_vcenter().map(str::to_owned)
}

/// A new VCD profile for what the sign-in form collected. Its password goes to the keychain
/// once a login with it has worked.
pub fn vcd_profile(name: String, endpoint: Url, org: String, user: String) -> Profile {
    Profile {
        id: stable_id("vcd", &endpoint, &org, &user),
        name,
        kind: PlatformKind::Vcd,
        endpoint,
        org,
        user,
        login: Login::Password,
        vdc: None,
        password: SecretSource::Keychain,
        fingerprint: None,
    }
}

/// A new Proxmox profile: `user` is `user@realm`, or the token id with [`Login::ApiToken`].
/// The secret goes to the keychain once a login has worked; `fingerprint` is set once the
/// user has trusted the certificate.
pub fn proxmox_profile(name: String, endpoint: Url, login: Login, user: String) -> Profile {
    Profile {
        id: stable_id("proxmox", &endpoint, "", &user),
        name,
        kind: PlatformKind::Proxmox,
        endpoint,
        org: String::new(),
        user,
        login,
        vdc: None,
        password: SecretSource::Keychain,
        fingerprint: None,
    }
}

/// A new vSphere profile (vCenter or standalone ESXi). The password goes to the keychain
/// once a login has worked; `fingerprint` is set once the user has trusted the certificate.
pub fn vsphere_profile(name: String, endpoint: Url, user: String) -> Profile {
    Profile {
        id: stable_id("vsphere", &endpoint, "", &user),
        name,
        kind: PlatformKind::Vsphere,
        endpoint,
        org: String::new(),
        user,
        login: Login::Password,
        vdc: None,
        password: SecretSource::Keychain,
        fingerprint: None,
    }
}

/// The `kind` the file uses for a platform, which is also part of stable ids.
fn kind_key(kind: PlatformKind) -> &'static str {
    match kind {
        PlatformKind::Vcd => "vcd",
        PlatformKind::Proxmox => "proxmox",
        PlatformKind::Vsphere => "vsphere",
    }
}

/// One `[[connection]]` table for `p`, with its id written out so it never changes. Refused
/// unless it reads back as `p`, so what's saved loads as the same connection.
fn to_table(p: &Profile, base: Option<&Path>) -> Result<Table, String> {
    let (user, secret) = match p.login {
        Login::Password => ("user", "password_file"),
        Login::ApiToken => ("token_id", "secret_file"),
    };
    let file = match &p.password {
        SecretSource::File(f) => f.to_str(),
        SecretSource::Keychain => None,
    };
    let org = (p.kind == PlatformKind::Vcd).then_some(p.org.as_str());
    let (id, fingerprint) = (p.id.0.to_string(), p.fingerprint.as_deref());
    let fingerprint = fingerprint.map(baud_net::display_fingerprint);
    let mut table = Table::new();
    for (key, value) in [
        ("id", Some(id.as_str())),
        ("name", Some(p.name.as_str())),
        ("kind", Some(kind_key(p.kind))),
        ("endpoint", Some(p.endpoint.as_str())),
        ("org", org),
        (user, Some(p.user.as_str())),
        ("vdc", p.vdc.as_deref()),
        (secret, file),
        ("fingerprint", fingerprint.as_deref()),
    ] {
        if let Some(value) = value {
            table.insert(key, toml_edit::value(value));
        }
    }
    match entry(&table, base)? {
        back if back == *p => Ok(table),
        _ => Err("This connection profile can't be saved as it is".into()),
    }
}

/// Save a profile and its keychain secret together, keeping existing comments.
pub fn save(p: &Profile, password: &SecretString) -> Result<(), String> {
    let path = config_path().ok_or("No config directory on this system")?;
    save_at(&path, p, password)
}

fn save_at(path: &Path, p: &Profile, password: &SecretString) -> Result<(), String> {
    append_at(path, p, |file| {
        if p.password != SecretSource::Keychain {
            return Err("The connection does not use the keychain".into());
        }
        let (store, service) = (Credentials::system(), p.keychain_service());
        let previous = store
            .read(&service)
            .map_err(|_| "Couldn't read the keychain entry")?;
        let secret = password.expose_secret().as_bytes();
        store
            .write(&service, &p.user, secret)
            .map_err(|_| "Couldn't save the keychain entry")?;
        if let Err(e) = replace(file, path) {
            let restored = match previous {
                Some(old) => store.write(&service, old.account(), old.secret()),
                None => store.delete(&service).map(|_| ()),
            };
            return match restored {
                Ok(()) => Err(e),
                Err(_) => Err(format!(
                    "{e}. Couldn't restore the previous keychain state."
                )),
            };
        }
        Ok(())
    })
}

fn append_at(
    path: &Path,
    p: &Profile,
    commit: impl FnOnce(tempfile::NamedTempFile) -> Result<(), String>,
) -> Result<(), String> {
    let mut table = to_table(p, path.parent())?;
    let _edit = PROFILE_EDITS.lock().unwrap_or_else(|e| e.into_inner());
    let (mut doc, profiles, _) = open(path)?;
    if profiles.iter().any(|q| q.id == p.id) {
        return Err("This connection is already saved".into());
    }
    // The new entry goes after everything else, the comments at the end of the file included.
    let end = doc.trailing().as_str().unwrap_or_default().trim_end();
    if !end.is_empty() {
        table.decor_mut().set_prefix(format!("{end}\n\n"));
        doc.set_trailing("");
    }
    connections(&mut doc)?.push(table);
    commit(stage(path, &doc.to_string())?)
}

/// Pins `fingerprint` in place of the one `saved`'s entry has: the user compared a renewed
/// certificate and trusted it. Refused if the entry changed on disk meanwhile.
pub fn repin(saved: &Profile, fingerprint: &str) -> Result<(), String> {
    let path = config_path().ok_or("No config directory on this system")?;
    repin_at(&path, saved, fingerprint)
}

fn repin_at(path: &Path, saved: &Profile, fingerprint: &str) -> Result<(), String> {
    let _edit = PROFILE_EDITS.lock().unwrap_or_else(|e| e.into_inner());
    let (mut doc, _, _) = open(path)?;
    // The entry that loads as this connection: the first with its id.
    let table = connections(&mut doc)?
        .iter_mut()
        .find(|t| entry(t, path.parent()).is_ok_and(|p| p.id == saved.id))
        .filter(|t| entry(t, path.parent()).is_ok_and(|p| p == *saved))
        .ok_or("This connection changed elsewhere. Try again.")?;
    let pin = baud_net::display_fingerprint(fingerprint);
    write::set(table, "fingerprint", pin);
    replace(stage(path, &doc.to_string())?, path)
}

/// Drops the stored profile and its current keychain entry when no other profile uses it.
pub fn remove(p: &Profile) -> Result<(), String> {
    let path = config_path().ok_or("No config directory on this system")?;
    remove_at(&path, p)
}

fn remove_at(path: &Path, profile: &Profile) -> Result<(), String> {
    let _edit = PROFILE_EDITS.lock().unwrap_or_else(|e| e.into_inner());
    let (mut doc, mut profiles, _) = open(path)?;
    let Some(i) = profiles.iter().position(|stored| stored.id == profile.id) else {
        return Ok(());
    };
    if &profiles[i] != profile {
        return Err("This connection changed elsewhere. Try again.".into());
    }
    let removed = profiles.remove(i);
    // The comment lines right above the entry go with it; those above a blank line stay.
    let (tables, mut kept, mut gone) = (connections(&mut doc)?, String::new(), false);
    let mut i = 0;
    while let Some(table) = tables.get_mut(i) {
        let own = table.decor().prefix().and_then(|p| p.as_str());
        let prefix = std::mem::take(&mut kept) + own.unwrap_or_default();
        // Only the first entry with this id loaded; a later one (listed twice) stays.
        if gone || !entry(table, path.parent()).is_ok_and(|p| p.id == removed.id) {
            table.decor_mut().set_prefix(prefix);
            i += 1;
            continue;
        }
        let mut at = 0;
        for line in prefix.split_inclusive('\n') {
            if line.ends_with('\n') && line.trim().is_empty() {
                kept = prefix[..at].to_owned();
            }
            at += line.len();
        }
        tables.remove(i);
        gone = true;
    }
    // An entry baud skipped may use the same keychain entry: then it stays.
    let skipped = tables.len() > profiles.len();
    let trailing = kept + doc.trailing().as_str().unwrap_or_default();
    doc.set_trailing(trailing);
    replace(stage(path, &doc.to_string())?, path)?;
    if removed.password == SecretSource::Keychain
        && !skipped
        && let Some(service) = unshared_service(&removed, &profiles)
    {
        Credentials::system()
            .delete(&service)
            .map_err(|_| "Couldn't delete the keychain entry")?;
    }
    Ok(())
}

/// The keychain service `profile` uses, unless one of the `remaining` profiles uses it too.
fn unshared_service(profile: &Profile, remaining: &[Profile]) -> Option<String> {
    let service = profile.keychain_service();
    let shared = remaining.iter().any(|other| {
        other.password == SecretSource::Keychain && other.keychain_service() == service
    });
    (!shared).then_some(service)
}

#[cfg(test)]
mod tests;
