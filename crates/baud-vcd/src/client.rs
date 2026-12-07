//! Authenticated HTTP to one VCD site: login, bearer token, automatic re-login on 401, and
//! mapping VCD error bodies to `baud_core::Error`. Tokens and passwords never reach logs or
//! error messages.

use base64::Engine as _;
use baud_core::{AuthError, Error, ErrorCtx, PlatformKind, Result, Trust};
use baud_net::{SessionCell, VCLOUD_REQUEST_ID, json, send};
use reqwest::{Method, StatusCode, header, redirect};
use secrecy::{ExposeSecret, SecretString};
use serde::de::DeserializeOwned;
use url::{Origin, Url};

use crate::model::{SessionJson, VcdError};

pub const API_VERSION: &str = "39.1";
const ACCESS_TOKEN: &str = "x-vmware-vcloud-access-token";
const SESSION: &str = "cloudapi/1.0.0/sessions/current";
/// How long one upload PUT may take.
pub const TRANSFER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15 * 60);

pub struct Login {
    pub user: String,
    pub org: String,
    pub password: SecretString,
}

pub struct Client {
    http: reqwest::Client,
    pub base: Url,
    login: Login,
    /// The bearer token.
    session: SessionCell<SecretString>,
}

fn ctx(operation: &'static str, request_id: Option<String>) -> ErrorCtx {
    ErrorCtx {
        operation,
        request_id,
    }
}

fn same_https_origin(url: &Url, origin: &Origin) -> bool {
    url.scheme() == "https" && &url.origin() == origin
}

impl Client {
    pub fn new(base: Url, trust: &Trust, login: Login) -> Result<Self> {
        if base.scheme() != "https" || !base.has_host() {
            return Err(Error::Invalid {
                message: "The address must start with https://".into(),
                ctx: ctx("connect", None),
            });
        }
        let origin = base.origin();
        let redirect_limit = redirect::Policy::default();
        let http = baud_net::http_client(trust)?
            .redirect(redirect::Policy::custom(move |attempt| {
                if same_https_origin(attempt.url(), &origin) {
                    redirect_limit.redirect(attempt)
                } else {
                    attempt.stop()
                }
            }))
            .build()
            .map_err(baud_net::error)?;
        Ok(Self {
            http,
            base,
            login,
            session: SessionCell::default(),
        })
    }

    pub fn is_closed(&self) -> bool {
        self.session.is_closed()
    }

    /// The first login, at connect, before the client is shared.
    pub async fn login(&self) -> Result<SessionJson> {
        let (token, json) = self.authenticate().await?;
        self.session.relogin(0, || async { Ok(token) }).await?;
        Ok(json)
    }

    /// `POST /cloudapi/1.0.0/sessions` with Basic auth: the bearer token and the session.
    async fn authenticate(&self) -> Result<(SecretString, SessionJson)> {
        let basic = base64::engine::general_purpose::STANDARD.encode(format!(
            "{}@{}:{}",
            self.login.user,
            self.login.org,
            self.login.password.expose_secret()
        ));
        let req = self
            .http
            .post(self.url("cloudapi/1.0.0/sessions")?)
            .header(header::AUTHORIZATION, format!("Basic {basic}"))
            .header(
                header::ACCEPT,
                format!("application/json;version={API_VERSION}"),
            );
        let resp = send(req, "login", PlatformKind::Vcd).await?;
        match resp.status() {
            StatusCode::OK => {}
            StatusCode::UNAUTHORIZED => return Err(AuthError::InvalidCredentials.into()),
            // A site before 10.6 doesn't speak 39.1.
            StatusCode::NOT_ACCEPTABLE => {
                return Err(Error::Invalid {
                    message: "baud needs Cloud Director 10.6 or later".into(),
                    ctx: ctx("login", None),
                });
            }
            _ => return Err(error_from(resp, &Method::POST, "login").await),
        }
        let token = resp
            .headers()
            .get(ACCESS_TOKEN)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| Error::Protocol("login reply had no access token".into()))?
            .to_owned();
        Ok((SecretString::from(token), json(resp, "session").await?))
    }

    async fn token(&self) -> Result<SecretString> {
        Ok(self.authenticate().await?.0)
    }

    /// `DELETE /cloudapi/1.0.0/sessions/current`. Never logs in just to log out: with no
    /// token, or an already expired one, there is nothing to end.
    pub async fn logout(&self) -> Result<()> {
        let Some(token) = self.session.close().await else {
            return Ok(());
        };
        let req = self
            .http
            .delete(self.url(SESSION)?)
            .bearer_auth(token.expose_secret())
            .header(
                header::ACCEPT,
                format!("application/json;version={API_VERSION}"),
            );
        let resp = send(req, "logout", PlatformKind::Vcd).await?;
        match resp.status() {
            s if s.is_success() || s == StatusCode::UNAUTHORIZED => Ok(()),
            _ => Err(error_from(resp, &Method::DELETE, "logout").await),
        }
    }

    /// Ends the server session but keeps the stale token, so the next request takes the
    /// 401 → re-login path. Answers the server's status: a 401 means the token was dead already.
    #[cfg(all(test, feature = "lab"))]
    pub async fn end_server_session(&self) -> Result<StatusCode> {
        let (token, _) = self.session.get(|| self.token()).await?;
        let req = self
            .http
            .delete(self.url(SESSION)?)
            .bearer_auth(token.expose_secret())
            .header(
                header::ACCEPT,
                format!("application/json;version={API_VERSION}"),
            );
        Ok(send(req, "logout", PlatformKind::Vcd).await?.status())
    }

    fn url(&self, path_or_href: &str) -> Result<Url> {
        let url = self
            .base
            .join(path_or_href)
            .map_err(|e| Error::Protocol(format!("bad href: {e}")))?;
        // Only ever send the token to our own site.
        if !same_https_origin(&url, &self.base.origin()) {
            return Err(Error::Protocol("href points at another origin".into()));
        }
        Ok(url)
    }

    /// One request with the bearer token; on 401 logs in again once and retries.
    async fn request(
        &self,
        method: Method,
        path_or_href: &str,
        body: Option<(&str, String)>,
        op: &'static str,
    ) -> Result<reqwest::Response> {
        self.request_accept(method, path_or_href, body, None, op)
            .await
    }

    /// [`Self::request`] with another `Accept` than JSON (`None` keeps JSON).
    async fn request_accept(
        &self,
        method: Method,
        path_or_href: &str,
        body: Option<(&str, String)>,
        accept: Option<&str>,
        op: &'static str,
    ) -> Result<reqwest::Response> {
        let url = self.url(path_or_href)?;
        let accept = match accept {
            Some(a) => a.to_owned(),
            None if url.path().starts_with("/cloudapi/") => {
                format!("application/json;version={API_VERSION}")
            }
            None => format!("application/*+json;version={API_VERSION}"),
        };
        for attempt in 0..2 {
            let (token, generation) = self.session.get(|| self.token()).await?;
            let mut req = self
                .http
                .request(method.clone(), url.clone())
                .bearer_auth(token.expose_secret())
                .header(header::ACCEPT, &accept);
            if let Some((content_type, text)) = &body {
                req = req
                    .header(header::CONTENT_TYPE, *content_type)
                    .body(text.clone());
            }
            let resp = send(req, op, PlatformKind::Vcd).await?;
            if resp.status() == StatusCode::UNAUTHORIZED {
                if attempt == 0 {
                    self.session.relogin(generation, || self.token()).await?;
                    continue;
                }
                return Err(self.session.refuse(AuthError::SessionExpired));
            }
            if resp.status().is_success() {
                return Ok(resp);
            }
            return Err(error_from(resp, &method, op).await);
        }
        Err(AuthError::SessionExpired.into())
    }

    /// A GET whose reply isn't JSON (a screen thumbnail): its `Content-Type` and body.
    /// `accept` needs VCD's `;version=` suffix.
    pub async fn get_bytes(
        &self,
        path_or_href: &str,
        accept: &str,
        op: &'static str,
    ) -> Result<(Option<String>, Vec<u8>)> {
        let resp = self
            .request_accept(Method::GET, path_or_href, None, Some(accept), op)
            .await?;
        let kind = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let body = resp.bytes().await.map_err(baud_net::error)?;
        Ok((kind, body.to_vec()))
    }

    pub async fn get<T: DeserializeOwned>(
        &self,
        path_or_href: &str,
        op: &'static str,
    ) -> Result<T> {
        json(self.request(Method::GET, path_or_href, None, op).await?, op).await
    }

    /// POST to an action link. Most VCD actions answer 202 with a Task.
    pub async fn post<T: DeserializeOwned>(
        &self,
        href: &str,
        body: Option<(&str, String)>,
        op: &'static str,
    ) -> Result<T> {
        json(self.request(Method::POST, href, body, op).await?, op).await
    }

    /// POST that may answer 204 with no body.
    pub async fn post_empty(&self, href: &str, op: &'static str) -> Result<()> {
        self.request(Method::POST, href, None, op).await.map(drop)
    }

    /// A request with a body whose reply (often 204) isn't read.
    pub async fn send_ignoring_reply(
        &self,
        method: Method,
        href: &str,
        body: (&str, String),
        op: &'static str,
    ) -> Result<()> {
        self.request(method, href, Some(body), op).await.map(drop)
    }

    pub async fn put<T: DeserializeOwned>(
        &self,
        href: &str,
        body: (&str, String),
        op: &'static str,
    ) -> Result<T> {
        json(self.request(Method::PUT, href, Some(body), op).await?, op).await
    }

    /// DELETE an entity. VCD answers 202 with a Task.
    pub async fn delete<T: DeserializeOwned>(&self, href: &str, op: &'static str) -> Result<T> {
        json(self.request(Method::DELETE, href, None, op).await?, op).await
    }

    /// One PUT of `len` bytes to a transfer-service upload link, with `Content-Range` when
    /// `range` (first byte, file size) is set. A single attempt: the caller re-sends the chunk.
    /// On 401 it logs in again and fails with `SessionExpired`, so the re-send has a fresh token.
    /// Upload links are capabilities too: they never reach logs or errors (the URL is dropped).
    /// One PUT may take [`TRANSFER_TIMEOUT`]; the usual 60 s is for API calls.
    pub async fn put_transfer(
        &self,
        href: &str,
        body: reqwest::Body,
        len: u64,
        content_type: &str,
        range: Option<(u64, u64)>,
    ) -> Result<()> {
        let url = self.url(href)?;
        let (token, generation) = self.session.get(|| self.token()).await?;
        let mut req = self
            .http
            .put(url)
            .bearer_auth(token.expose_secret())
            .header(header::CONTENT_TYPE, content_type)
            .header(header::CONTENT_LENGTH, len)
            .timeout(TRANSFER_TIMEOUT)
            .body(body);
        if let Some((start, total)) = range {
            // An empty range can't be written as `bytes a-b/n`; callers never send one.
            let end = start + len.max(1) - 1;
            req = req.header(
                header::CONTENT_RANGE,
                format!("bytes {start}-{end}/{total}"),
            );
        }
        let resp = send(req, "upload", PlatformKind::Vcd).await?;
        if resp.status() == StatusCode::UNAUTHORIZED {
            self.session.relogin(generation, || self.token()).await?;
            return Err(AuthError::SessionExpired.into());
        }
        if resp.status().is_success() {
            return Ok(());
        }
        Err(error_from(resp, &Method::PUT, "upload").await)
    }

    /// A CloudAPI call answered with 202, an empty body and the task's href in `Location`;
    /// returns that href.
    pub async fn send_for_task(
        &self,
        method: Method,
        path: &str,
        body: Option<(&str, String)>,
        op: &'static str,
    ) -> Result<String> {
        let resp = self.request(method, path, body, op).await?;
        resp.headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
            .ok_or_else(|| Error::Protocol("Cloud Director's reply names no task".into()))
    }
}

async fn error_from(resp: reqwest::Response, method: &Method, op: &'static str) -> Error {
    let status = resp.status();
    let request_id = resp
        .headers()
        .get(VCLOUD_REQUEST_ID)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let body: Option<VcdError> = resp.json().await.ok();
    map_error(status, method, body, ctx(op, request_id))
}

/// VCD status + error body → `Error`. Pure, so it is unit-tested against recorded bodies.
pub(crate) fn map_error(
    status: StatusCode,
    method: &Method,
    body: Option<VcdError>,
    ctx: ErrorCtx,
) -> Error {
    // Without the "[ <request id> ] " VCD starts it with: `user_message` adds the id once.
    let message = body
        .as_ref()
        .and_then(|b| b.message.as_deref())
        .map(crate::convert::clean_message)
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| Error::status_reason(status.as_u16()).into());
    let code = body.and_then(|b| b.minor_error_code);
    match status {
        StatusCode::UNAUTHORIZED => AuthError::SessionExpired.into(),
        // VCD answers 403 both for "not yours" and "doesn't exist" on reads.
        StatusCode::FORBIDDEN if *method == Method::GET => Error::NotFoundOrForbidden { ctx },
        StatusCode::FORBIDDEN => Error::Forbidden {
            detail: Some(message),
            ctx,
        },
        StatusCode::NOT_FOUND => Error::NotFound { ctx },
        StatusCode::METHOD_NOT_ALLOWED => Error::Unsupported {
            what: ctx.operation,
        },
        // A malformed filter, a value the site refuses ("…a multiple of 4 MB"), a limit reached
        // or a state it can't act in: retrying won't help, and the server says why.
        StatusCode::BAD_REQUEST => Error::Invalid { message, ctx },
        StatusCode::TOO_MANY_REQUESTS => Error::RateLimited { retry_after: None },
        s => Error::Server {
            status: s.as_u16(),
            code,
            message,
            ctx,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(json: &str) -> Option<VcdError> {
        serde_json::from_str(json).ok()
    }

    /// The method says whether a 403 may mean "missing", not the operation's spelling.
    #[test]
    fn forbidden_reads_may_mean_missing() {
        // Recorded: GET of a VM uuid that doesn't exist.
        let b = body(
            r#"{"message":"[ x ] The VMware Cloud Director entity … does not exist.","minorErrorCode":"ACCESS_TO_RESOURCE_IS_FORBIDDEN"}"#,
        );
        let forbidden = |method| {
            map_error(
                StatusCode::FORBIDDEN,
                &method,
                b.clone(),
                ctx("get usage history", None),
            )
        };
        assert!(matches!(
            forbidden(Method::GET),
            Error::NotFoundOrForbidden { .. }
        ));
        assert!(matches!(forbidden(Method::POST), Error::Forbidden { .. }));
    }

    /// A failure status with no words of its own says what it means to the user, and keeps
    /// the status for the log; when the server does say why, that shows.
    #[test]
    fn a_bare_status_says_what_it_means() {
        let fail = |status, body| map_error(status, &Method::GET, body, ctx("get vm", None));
        let busy = fail(StatusCode::SERVICE_UNAVAILABLE, None);
        assert_eq!(
            busy.user_message(),
            "The server isn't answering right now. Try again in a moment."
        );
        assert!(matches!(busy, Error::Server { status: 503, .. }) && busy.is_retryable());
        let broken = fail(StatusCode::INTERNAL_SERVER_ERROR, None);
        assert_eq!(broken.user_message(), "The server ran into a problem.");
        let said = body(r#"{"message":"The disk is full"}"#);
        let said = fail(StatusCode::INTERNAL_SERVER_ERROR, said);
        assert_eq!(said.user_message(), "The disk is full");
    }

    fn test_client(endpoint: &str, trust: &Trust) -> Client {
        Client::new(
            Url::parse(endpoint).unwrap(),
            trust,
            Login {
                user: "u".into(),
                org: "o".into(),
                password: SecretString::from("p"),
            },
        )
        .unwrap()
    }

    #[test]
    fn authenticated_hrefs_require_the_configured_https_origin() {
        let c = test_client("https://vcd.example/", &Trust::WebPki);
        for href in [
            "api/query?type=vm",
            "https://vcd.example/api/task/1",
            "https://VCD.EXAMPLE:443/api/task/1",
            "//vcd.example:443/api/task/1",
        ] {
            assert!(c.url(href).is_ok(), "{href}");
        }
        for href in [
            "https://other.example/api/task/1",
            "http://vcd.example:443/api/task/1",
            "https://vcd.example:8443/api/task/1",
            "//vcd.example:8443/api/task/1",
            "blob:https://vcd.example/api/task/1",
        ] {
            assert!(c.url(href).is_err(), "{href}");
        }

        let c = test_client("https://vcd.example:8443/", &Trust::WebPki);
        assert!(c.url("https://vcd.example:8443/api/task/1").is_ok());
        assert!(c.url("https://vcd.example/api/task/1").is_err());
    }
}
