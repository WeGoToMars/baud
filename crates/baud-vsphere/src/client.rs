//! VIM over SOAP to one vCenter or ESXi host: the session cookie, logging in again when the
//! session expires, and turning SOAP faults into `baud_core::Error`. The password and the
//! session cookie never reach logs or error messages.

use std::sync::RwLock;
use std::time::Duration;

use baud_core::tuning::VSPHERE_REPLY_BYTES;
use baud_core::{AuthError, Error, PlatformKind, Result, Trust};
use baud_net::SessionCell;
use reqwest::{StatusCode, header};
use secrecy::{ExposeSecret, SecretString};
use url::Url;

use crate::convert::{self, ServiceContent, UserSession, ctx};
use crate::vim::{self, MoRef};
use crate::xml::{self, Node};

const COOKIE: &str = "vmware_soap_session";
/// What we send when the server's version is unknown (before `RetrieveServiceContent`).
const BASE_VERSION: &str = "6.5";

pub enum Login {
    Password {
        user: String,
        password: SecretString,
    },
    /// A one-time clone ticket (`SessionManager.CloneSession`), a `vmrc://` link's.
    CloneTicket(SecretString),
}

/// A login: its cookie, and the `UserSession.key` that names it in privilege checks.
#[derive(Clone)]
struct Session {
    cookie: SecretString,
    key: String,
}

pub struct Client {
    http: reqwest::Client,
    sdk: Url,
    login: Login,
    session_manager: RwLock<Option<MoRef>>,
    /// `urn:vim25/<apiVersion>` once known.
    soap_action: RwLock<String>,
    session: SessionCell<Session>,
}

/// `https://vc.example` (any path) → `https://vc.example/sdk`.
pub fn sdk_url(endpoint: &Url) -> Result<Url> {
    if endpoint.scheme() != "https" {
        return Err(Error::Invalid {
            message: "The address must start with https://".into(),
            ctx: ctx("connect"),
        });
    }
    let mut u = endpoint.clone();
    u.set_path("/sdk");
    u.set_query(None);
    u.set_fragment(None);
    Ok(u)
}

/// `vmware_soap_session="abc"; Path=/; HttpOnly` → `vmware_soap_session="abc"`.
fn session_cookie(headers: &header::HeaderMap) -> Option<String> {
    headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .map(|v| v.split(';').next().unwrap_or_default().trim())
        .find(|v| v.starts_with(COOKIE) && v.as_bytes().get(COOKIE.len()) == Some(&b'='))
        .map(str::to_owned)
}

/// The method response inside `<soapenv:Body>`, or the mapped fault.
pub(crate) fn unwrap_envelope(text: &str, status: StatusCode, op: &'static str) -> Result<Node> {
    let doc = xml::parse(text).map_err(|e| {
        if status.is_success() {
            Error::Protocol(format!("{op}: bad XML: {e}"))
        } else {
            Error::Server {
                status: status.as_u16(),
                code: None,
                message: Error::status_reason(status.as_u16()).into(),
                ctx: ctx(op),
            }
        }
    })?;
    let body = doc
        .path(&["Envelope", "Body"])
        .ok_or_else(|| Error::Protocol(format!("{op}: no SOAP body")))?;
    if let Some(f) = convert::fault(body) {
        return Err(convert::map_fault(&f, ctx(op)));
    }
    let resp = body
        .children
        .first()
        .ok_or_else(|| Error::Protocol(format!("{op}: empty SOAP body")))?;
    // The property collector reports a dead session per property, not as a SOAP fault.
    let dead = resp
        .children("returnval")
        .flat_map(|rv| rv.children("objects"))
        .flat_map(|o| o.children("missingSet"))
        .filter_map(|m| m.path(&["fault", "fault"]))
        .any(|f| f.xsi_type() == Some("NotAuthenticated"));
    if dead {
        return Err(AuthError::SessionExpired.into());
    }
    Ok(resp.clone())
}

/// SOAP bodies come from `vim::call`, which puts the method in the opening tag.
fn method(body: &str) -> &str {
    body.strip_prefix('<')
        .and_then(|tag| tag.split_once(" xmlns=\"urn:vim25\">"))
        .map(|(name, _)| name)
        .filter(|name| name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
        .unwrap_or("SOAP")
}

impl Client {
    pub fn new(endpoint: &Url, trust: &Trust, login: Login) -> Result<Self> {
        // A redirect would take a password or ticket in the body elsewhere, even to http://.
        let http = baud_net::http_client(trust)?.redirect(reqwest::redirect::Policy::none());
        Ok(Self {
            http: http.build().map_err(baud_net::error)?,
            sdk: sdk_url(endpoint)?,
            login,
            session_manager: RwLock::new(None),
            soap_action: RwLock::new(format!("urn:vim25/{BASE_VERSION}")),
            session: SessionCell::default(),
        })
    }

    fn current(&self) -> Option<(Session, u64)> {
        self.session.current().ok().flatten()
    }

    /// Whether [`Self::logout`] ran.
    pub fn is_closed(&self) -> bool {
        self.session.is_closed()
    }

    /// The HTTP client the SOAP calls use, for file transfers to the same host.
    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    /// The `Cookie` header value of the current session. Send it only to this host.
    pub fn cookie(&self) -> Option<SecretString> {
        self.current().map(|(s, _)| s.cookie)
    }

    /// One POST to `/sdk`; `cookie` is sent when given and a new session cookie is returned.
    async fn post(
        &self,
        body: &str,
        cookie: Option<&SecretString>,
        timeout: Option<Duration>,
        op: &'static str,
    ) -> Result<(Result<Node>, Option<String>)> {
        let action = self
            .soap_action
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut req = self
            .http
            .post(self.sdk.clone())
            .header(header::CONTENT_TYPE, "text/xml; charset=utf-8")
            .header("SOAPAction", format!("\"{action}\""))
            .body(vim::envelope(body));
        if let Some(c) = cookie {
            req = req.header(header::COOKIE, c.expose_secret());
        }
        if let Some(t) = timeout {
            req = req.timeout(t);
        }
        let mut resp = baud_net::send(req, method(body), PlatformKind::Vsphere).await?;
        let status = resp.status();
        let new_cookie = session_cookie(resp.headers());
        // Faults come back as 500 with a SOAP body; anything else non-XML is a server problem.
        if !(status.is_success() || status == StatusCode::INTERNAL_SERVER_ERROR) {
            // Nothing at /sdk: the address isn't a vCenter or ESXi host, as sign-in says.
            return Err(match status {
                StatusCode::NOT_FOUND => Error::Protocol("nothing answers at /sdk".into()),
                _ => Error::Server {
                    status: status.as_u16(),
                    code: None,
                    message: Error::status_reason(status.as_u16()).into(),
                    ctx: ctx(op),
                },
            });
        }
        let mut body = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(baud_net::error)? {
            if body.len() + chunk.len() > VSPHERE_REPLY_BYTES {
                return Err(Error::Protocol(format!("{op}: the reply is over 64 MiB")));
            }
            body.extend_from_slice(&chunk);
        }
        let text = String::from_utf8_lossy(&body);
        Ok((unwrap_envelope(&text, status, op), new_cookie))
    }

    /// Reads the service content (no login needed) and pins the SOAP version to the server's.
    pub async fn service_content(&self) -> Result<ServiceContent> {
        let (res, _) = self
            .post(&vim::retrieve_service_content(), None, None, "connect")
            .await?;
        let sc = convert::service_content(&res?)
            .ok_or_else(|| Error::Protocol("unreadable service content".into()))?;
        *self.soap_action.write().unwrap_or_else(|e| e.into_inner()) =
            format!("urn:vim25/{}", sc.about.api_version);
        *self
            .session_manager
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(sc.session_manager.clone());
        Ok(sc)
    }

    /// The first login, at connect, before the client is shared: who signed in.
    pub async fn login(&self) -> Result<UserSession> {
        let (session, user) = self.sign_in().await?;
        self.session.relogin(0, || async { Ok(session) }).await?;
        Ok(user)
    }

    /// `SessionManager.Login`, or `CloneSession` with a ticket.
    async fn sign_in(&self) -> Result<(Session, UserSession)> {
        let sm = self
            .session_manager
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let sm = sm.ok_or_else(|| Error::Protocol("login before service content".into()))?;
        let body = SecretString::from(match &self.login {
            Login::Password { user, password } => vim::login(&sm, user, password.expose_secret()),
            Login::CloneTicket(ticket) => vim::clone_session(&sm, ticket.expose_secret()),
        });
        let (res, cookie) = self.post(body.expose_secret(), None, None, "login").await?;
        let cookie = cookie.map(SecretString::from);
        let user = res.and_then(|r| {
            convert::user_session(&r)
                .ok_or_else(|| Error::Protocol("login reply had no session".into()))
        });
        // A session that came with a reply we can't use is ended, not left open.
        if let (Err(_), Some(cookie)) = (&user, &cookie) {
            baud_net::warn_cleanup(self.end(cookie).await, "logout");
        }
        let user = user?;
        let cookie =
            cookie.ok_or_else(|| Error::Protocol("login reply set no session cookie".into()))?;
        let session = Session {
            cookie,
            key: user.key.clone(),
        };
        Ok((session, user))
    }

    /// Signs in again after the session ended. A clone ticket works only once, so a client
    /// that signed in with one returns [`AuthError::SessionExpired`] instead.
    async fn relogin(&self) -> Result<Session> {
        if let Login::CloneTicket(_) = self.login {
            return Err(AuthError::SessionExpired.into());
        }
        Ok(self.sign_in().await?.0)
    }

    /// `Logout`. Never logs in just to log out.
    pub async fn logout(&self) -> Result<()> {
        match self.session.close().await {
            Some(session) => self.end(&session.cookie).await,
            None => Ok(()),
        }
    }

    /// `Logout` of the session `cookie` names; one already ended is fine.
    async fn end(&self, cookie: &SecretString) -> Result<()> {
        let sm = self
            .session_manager
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(sm) = sm else { return Ok(()) };
        let res = self
            .post(&vim::logout(&sm), Some(cookie), None, "logout")
            .await?;
        match res.0 {
            Ok(_) | Err(Error::Auth(AuthError::SessionExpired)) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// The current login generation; it changes whenever the session is replaced, which
    /// invalidates session-scoped objects (views, property collectors, paging tokens).
    pub fn generation(&self) -> u64 {
        self.current().map_or(0, |(_, g)| g)
    }

    /// Ends the server session but keeps the stale cookie, so the next call takes the
    /// `NotAuthenticated` → re-login path.
    #[cfg(all(test, feature = "lab"))]
    pub async fn end_server_session(&self) -> Result<()> {
        match self.current() {
            Some((session, _)) => self.end(&session.cookie).await,
            None => Ok(()),
        }
    }

    /// Best-effort teardown of a session object or lease.
    pub async fn cleanup(&self, body: &str) {
        baud_net::warn_cleanup(self.call(body, "cleanup").await, method(body));
    }

    /// One authenticated call; on `NotAuthenticated` logs in again once and retries.
    pub async fn call(&self, body: &str, op: &'static str) -> Result<Node> {
        self.send(&|_| body.to_owned(), None, op).await
    }

    pub async fn call_with_timeout(
        &self,
        body: &str,
        timeout: Option<Duration>,
        op: &'static str,
    ) -> Result<Node> {
        self.send(&|_| body.to_owned(), timeout, op).await
    }

    /// [`Self::call`] for a body that names the session (`HasPrivilegeOnEntities`), built
    /// from the session key for each attempt: a retry after a re-login asks about the new
    /// session, not the ended one.
    pub async fn call_as_session(
        &self,
        body: impl Fn(&str) -> String + Sync,
        op: &'static str,
    ) -> Result<Node> {
        self.send(&body, None, op).await
    }

    async fn send(
        &self,
        body: &(dyn Fn(&str) -> String + Sync),
        timeout: Option<Duration>,
        op: &'static str,
    ) -> Result<Node> {
        for attempt in 0..2 {
            let (session, generation) = self.session.get(|| self.relogin()).await?;
            let text = body(&session.key);
            match self
                .post(&text, Some(&session.cookie), timeout, op)
                .await?
                .0
            {
                Err(Error::Auth(AuthError::SessionExpired)) if attempt == 0 => {
                    self.session.relogin(generation, || self.relogin()).await?;
                }
                Err(Error::Auth(reason)) => return Err(self.session.refuse(reason)),
                other => return other,
            }
        }
        Err(AuthError::SessionExpired.into())
    }
}

#[cfg(test)]
mod tests {
    use baud_core::tuning::VSPHERE_REPLY_BYTES as MAX_REPLY;
    use baud_net::testing::{CERT_SHA256, Resp, tls_server};

    use super::*;

    /// A reply that never ends is refused at 64 MiB instead of filling memory.
    #[tokio::test]
    async fn an_oversized_reply_is_refused() {
        let url = tls_server(|_| Resp::new(200, " ".repeat(2 * MAX_REPLY)).without_length()).url;
        let login = Login::Password {
            user: "u".into(),
            password: SecretString::from("p"),
        };
        let client = Client::new(&url, &Trust::PinSha256(CERT_SHA256.into()), login).unwrap();
        match client.service_content().await {
            Err(Error::Protocol(m)) => assert!(m.contains("over 64 MiB"), "{m}"),
            other => panic!(
                "expected the reply to be refused, got {:?}",
                other.map(drop)
            ),
        }
    }

    /// A redirect isn't followed: it would take the ticket in the body to another server.
    #[tokio::test]
    async fn a_redirected_sign_in_stays_at_its_server() {
        let elsewhere = tls_server(|_| Resp::new(200, ""));
        let to = elsewhere.url.join("sdk").unwrap().to_string();
        let url = tls_server(move |req| match req.body.contains("<CloneSession ") {
            true => Resp::new(307, "").header("location", to.clone()),
            false => Resp::new(200, include_str!("../fixtures/esx_service_content.xml")),
        })
        .url;
        let login = Login::CloneTicket(SecretString::from("cst-1"));
        let client = Client::new(&url, &Trust::PinSha256(CERT_SHA256.into()), login).unwrap();
        client.service_content().await.unwrap();
        assert!(client.login().await.is_err());
        assert_eq!(elsewhere.requests(), 0, "the ticket went to another server");
    }

    /// vcsim (like vCenter's PropertyCollector) answers reads on a dead session with
    /// HTTP 200 and a `NotAuthenticated` fault per property in `missingSet`, not a SOAP fault.
    /// Captured from vcsim 0.56.2 after `SessionManager.Logout`. It must take the re-login path.
    #[test]
    fn not_authenticated_in_missing_set_is_an_expired_session() {
        let r = unwrap_envelope(
            include_str!("../fixtures/vc_missing_notauth.xml"),
            StatusCode::OK,
            "get vm",
        );
        assert!(
            matches!(r, Err(Error::Auth(AuthError::SessionExpired))),
            "expected SessionExpired (so `call` logs in again and retries), got {:?}",
            r.map(|n| n.name)
        );
    }
}
