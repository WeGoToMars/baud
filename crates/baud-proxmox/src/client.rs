//! Authenticated HTTP to one PVE node or cluster: API token or ticket auth, ticket renewal and
//! re-login on 401, and mapping PVE errors to `baud_core::Error`. Tokens, tickets and
//! passwords never reach logs or error messages.

use std::time::{Duration, Instant};

use baud_core::{AuthError, Error, PlatformKind, Result, Trust};
use baud_net::{SessionCell, send};
use reqwest::{Method, RequestBuilder, StatusCode, header};
use secrecy::{ExposeSecret, SecretString};
use serde::de::DeserializeOwned;
use url::Url;

use crate::convert;
use crate::model::TicketReply;

/// Tickets are valid for two hours; renew well before that.
const TICKET_RENEW_AFTER: Duration = Duration::from_secs(60 * 60);
/// Uploads replace the 60-second request timeout with this; stalls are caught by the caller.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

pub enum Credentials {
    /// `user@realm!tokenid` and the token's secret.
    Token { id: String, secret: SecretString },
    /// `user@realm` and the password.
    Password {
        userid: String,
        password: SecretString,
    },
}

#[derive(Clone)]
struct Ticket {
    ticket: SecretString,
    csrf: SecretString,
    issued: Instant,
}

pub struct Client {
    http: reqwest::Client,
    /// `https://host:8006/api2/json/`.
    api: Url,
    creds: Credentials,
    /// The ticket session. A token client never signs in, but is refused or closed the same.
    session: SessionCell<Ticket>,
}

/// `https://host:8006` (any path) → `https://host:8006/api2/json/`.
pub fn api_base(endpoint: &Url) -> Result<Url> {
    if endpoint.scheme() != "https" {
        return Err(Error::Invalid {
            message: "The address must start with https://".into(),
            ctx: convert::ctx("connect"),
        });
    }
    let mut u = endpoint.clone();
    u.set_path("/api2/json/");
    u.set_query(None);
    u.set_fragment(None);
    Ok(u)
}

impl Client {
    pub fn new(endpoint: &Url, trust: &Trust, creds: Credentials) -> Result<Self> {
        Ok(Self {
            http: baud_net::http_client(trust)?
                .build()
                .map_err(baud_net::error)?,
            api: api_base(endpoint)?,
            creds,
            session: SessionCell::default(),
        })
    }

    pub fn token_name(&self) -> Option<&str> {
        match &self.creds {
            Credentials::Token { id, .. } => id.split_once('!').map(|(_, t)| t),
            Credentials::Password { .. } => None,
        }
    }

    pub fn api_base(&self) -> &Url {
        &self.api
    }

    /// The server refused the token: never send it again.
    fn refused(&self) -> Error {
        self.session.refuse(AuthError::InvalidCredentials)
    }

    /// What a websocket to the same API needs to authenticate: the token header, or the
    /// ticket cookie.
    pub fn auth_header(&self) -> Option<(String, SecretString)> {
        let (name, value) = match &self.creds {
            Credentials::Token { id, secret } => (
                "Authorization",
                format!("PVEAPIToken={id}={}", secret.expose_secret()),
            ),
            Credentials::Password { .. } => {
                let (t, _) = self.session.current().ok()??;
                (
                    "Cookie",
                    format!("PVEAuthCookie={}", t.ticket.expose_secret()),
                )
            }
        };
        Some((name.into(), SecretString::from(value)))
    }

    /// `POST /access/ticket` with the password, or first with `renew`, the current ticket,
    /// which PVE accepts to extend a session without the real password. A refused renewal
    /// falls back to the password.
    async fn login(&self, renew: Option<SecretString>) -> Result<Ticket> {
        let Credentials::Password { userid, password } = &self.creds else {
            return Err(AuthError::InvalidCredentials.into());
        };
        if let Some(old) = renew
            && let Ok(t) = self.request_ticket(userid, &old).await
        {
            return Ok(t);
        }
        self.session.current()?;
        self.request_ticket(userid, password).await
    }

    async fn request_ticket(&self, userid: &str, secret: &SecretString) -> Result<Ticket> {
        let req = self
            .http
            .post(self.api.join("access/ticket").expect("static path"))
            .form(&[("username", userid), ("password", secret.expose_secret())]);
        let resp = send(req, "login", PlatformKind::Proxmox).await?;
        match resp.status() {
            StatusCode::OK => {}
            StatusCode::UNAUTHORIZED => return Err(AuthError::InvalidCredentials.into()),
            _ => return Err(error_from(resp, "login").await),
        }
        let body: serde_json::Value = baud_net::json(resp, "login").await?;
        let reply: TicketReply =
            serde_json::from_value(body.get("data").cloned().unwrap_or_default())
                .map_err(|e| Error::Protocol(format!("login: {e}")))?;
        if reply.need_tfa {
            return Err(AuthError::SecondFactorRequired.into());
        }
        let csrf = reply
            .csrf
            .ok_or_else(|| Error::Protocol("login reply had no CSRF token".into()))?;
        Ok(Ticket {
            ticket: reply.ticket,
            csrf,
            issued: Instant::now(),
        })
    }

    pub fn is_closed(&self) -> bool {
        self.session.is_closed()
    }

    /// Forgets the ticket and refuses every later call. PVE tickets are signed, not stored, so
    /// there's nothing to revoke.
    pub async fn close(&self) {
        self.session.close().await;
    }

    /// Signs `req` in: the token header, or the ticket cookie (and on writes the CSRF token,
    /// which ticket sessions need), logging in first or renewing an old ticket. Returns the
    /// session's generation, for a re-login.
    async fn authorize(&self, req: RequestBuilder, write: bool) -> Result<(RequestBuilder, u64)> {
        if let Credentials::Token { id, secret } = &self.creds {
            self.session.current()?;
            let token = format!("PVEAPIToken={id}={}", secret.expose_secret());
            return Ok((req.header(header::AUTHORIZATION, token), 0));
        }
        let (mut t, mut generation) = self.session.get(|| self.login(None)).await?;
        if t.issued.elapsed() > TICKET_RENEW_AFTER {
            let renew = || self.login(Some(t.ticket.clone()));
            (t, generation) = self.session.relogin(generation, renew).await?;
        }
        let cookie = format!("PVEAuthCookie={}", t.ticket.expose_secret());
        let mut req = req.header(header::COOKIE, cookie);
        if write {
            req = req.header("CSRFPreventionToken", t.csrf.expose_secret());
        }
        Ok((req, generation))
    }

    /// One call; `path` is relative to `/api2/json/` and already percent-encoded. Returns the
    /// reply's `data`.
    pub async fn call(
        &self,
        method: Method,
        path: &str,
        form: &[(&str, String)],
        op: &'static str,
    ) -> Result<serde_json::Value> {
        let url = self
            .api
            .join(path)
            .map_err(|e| Error::Protocol(format!("bad path: {e}")))?;
        let write = method != Method::GET;
        for attempt in 0..2 {
            let req = self.http.request(method.clone(), url.clone());
            let (mut req, generation) = self.authorize(req, write).await?;
            if !form.is_empty() {
                req = req.form(form);
            }
            let resp = send(req, op, PlatformKind::Proxmox).await?;
            if resp.status() == StatusCode::UNAUTHORIZED {
                if matches!(self.creds, Credentials::Token { .. }) {
                    return Err(self.refused());
                }
                if attempt == 0 {
                    self.session
                        .relogin(generation, || self.login(None))
                        .await?;
                    continue;
                }
                return Err(self.session.refuse(AuthError::SessionExpired));
            }
            return data(resp, op).await;
        }
        Err(AuthError::SessionExpired.into())
    }

    /// `POST` with a streamed body of `len` bytes (an upload). It isn't retried, since the body
    /// can't be replayed, and has no overall timeout: the caller watches for stalls and
    /// cancellation.
    pub async fn post_body(
        &self,
        path: &str,
        content_type: &str,
        len: u64,
        body: reqwest::Body,
        op: &'static str,
    ) -> Result<serde_json::Value> {
        let url = self
            .api
            .join(path)
            .map_err(|e| Error::Protocol(format!("bad path: {e}")))?;
        let (req, _) = self.authorize(self.http.post(url), true).await?;
        let req = req
            .header(header::CONTENT_TYPE, content_type)
            .header(header::CONTENT_LENGTH, len)
            .timeout(UPLOAD_TIMEOUT)
            .body(body);
        let resp = send(req, op, PlatformKind::Proxmox).await?;
        if resp.status() == StatusCode::UNAUTHORIZED {
            return Err(match self.creds {
                Credentials::Token { .. } => self.refused(),
                Credentials::Password { .. } => AuthError::SessionExpired.into(),
            });
        }
        data(resp, op).await
    }

    pub async fn get<T: DeserializeOwned>(&self, path: &str, op: &'static str) -> Result<T> {
        let data = self.call(Method::GET, path, &[], op).await?;
        serde_json::from_value(data).map_err(|e| Error::Protocol(format!("{op}: {e}")))
    }

    pub async fn post<T: DeserializeOwned>(
        &self,
        path: &str,
        form: &[(&str, String)],
        op: &'static str,
    ) -> Result<T> {
        let data = self.call(Method::POST, path, form, op).await?;
        serde_json::from_value(data).map_err(|e| Error::Protocol(format!("{op}: {e}")))
    }
}

/// A reply's `data`, or the error it carries.
async fn data(resp: reqwest::Response, op: &'static str) -> Result<serde_json::Value> {
    if !resp.status().is_success() {
        return Err(error_from(resp, op).await);
    }
    let mut body: serde_json::Value = baud_net::json(resp, op).await?;
    Ok(body
        .get_mut("data")
        .map(serde_json::Value::take)
        .unwrap_or_default())
}

/// PVE puts the error message in the HTTP reason phrase (`500 VM 101 not running`) and
/// parameter errors in the body's `errors` map.
async fn error_from(resp: reqwest::Response, op: &'static str) -> Error {
    let status = resp.status().as_u16();
    let reason = resp
        .extensions()
        .get::<hyper::ext::ReasonPhrase>()
        .and_then(|r| std::str::from_utf8(r.as_bytes()).ok())
        .map(str::to_owned);
    let body: Option<serde_json::Value> = resp.json().await.ok();
    let errors = body
        .as_ref()
        .and_then(|b| b.get("errors"))
        .and_then(|e| e.as_object());
    convert::error(status, reason.as_deref(), errors, op)
}
