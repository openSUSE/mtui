//! HTTP transport for the native OBS/IBS API (native `reqwest`, no `osc`).
//!
//! Shaped like the crate's [`Gitea`](crate::gitea::Gitea) request wrapper: one
//! shared [`HttpClient`], with a fixed timeout + TLS posture, carries the
//! handful of calls one QAM operation makes. SSH-signature auth is injected
//! through the [`ObsAuth`] seam, so the transport is testable with [`NoAuth`].
//!
//! Two behaviours are load-bearing and preserved:
//!
//! * **Never log the Authorization header or the request body.** Only the
//!   method + URL are logged, at `debug`.
//! * **A coarse between-calls time budget.** A whole operation makes several
//!   calls; the `[obs] request_timeout` deadline is checked *before* each one.
//!   There is no safe in-process mid-call hard kill, so the budget bounds the
//!   operation between hops rather than aborting a call in flight.
//! * **State-changing calls read longer.** [`post_write`](ObsClient::post_write)
//!   rides its own client with the `[obs] write_timeout` read timeout, since a
//!   slow OBS may still apply a write the shared 30 s timeout gave up on.

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use quick_xml::events::Event;
use quick_xml::reader::Reader;
use reqwest::{Method, RequestBuilder};
use tokio_util::sync::CancellationToken;

use crate::error::HttpError;
use crate::http::{
    HttpClient, MAX_API_BODY, is_ssl_verification_error, read_body_capped, sanitize_url,
    ssl_error_detail, ssl_verification_hint,
};
use crate::obs::errors::ObsError;

/// The SSH-signature auth seam for the OBS transport.
///
/// The first request goes out unauthenticated and is only signed on a `401`
/// `WWW-Authenticate: Signature` challenge, then resent **exactly once** with
/// the `Authorization: Signature` header. reqwest has no response hook, so that
/// retry-once loop lives in `ObsClient::request` and drives this trait.
///
/// An implementation must **never** cause the auth material to be logged: it
/// only ever *returns* it to the transport, which logs method + URL alone.
#[async_trait::async_trait]
pub trait ObsAuth: Send + Sync {
    /// Build the `Authorization: Signature …` value for the challenge `realm`.
    ///
    /// Returns `Ok(None)` when no auth is configured (the [`NoAuth`] stub), in
    /// which case the transport does **not** retry the `401`. Returns
    /// `Err(..)` for a resolvable-but-failed signer (fail-closed).
    async fn authorization(&self, realm: &str) -> Result<Option<String>, ObsError>;
}

/// A no-op [`ObsAuth`] that never signs.
///
/// For callers holding a session cookie already, and for tests: a `401`
/// challenge is returned as-is, since there is nothing to sign.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoAuth;

#[async_trait::async_trait]
impl ObsAuth for NoAuth {
    async fn authorization(&self, _realm: &str) -> Result<Option<String>, ObsError> {
        Ok(None)
    }
}

/// Extract the top-level `<status><summary>` text from an OBS error body.
///
/// Best-effort: any parse failure or an absent summary yields an empty string.
///
/// **Security (DTD/XXE guard):** OBS never sends a DTD, so a body carrying
/// `<!DOCTYPE` or `<!ENTITY` is refused *before* parsing, neutralising an
/// entity-expansion DoS on a compromised/MITM'd error body. `quick-xml` does not
/// expand general entities anyway — it surfaces them as distinct events — so
/// even a DTD-free body with an entity reference never expands.
#[must_use]
fn error_summary(body: &str) -> String {
    if body.contains("<!DOCTYPE") || body.contains("<!ENTITY") {
        return String::new();
    }

    let mut reader = Reader::from_str(body);
    reader.config_mut().trim_text(true);

    let mut buf = Vec::new();
    let mut in_summary = false;
    let mut summary = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                if e.local_name().as_ref() == "summary" {
                    in_summary = true;
                }
            }
            Ok(Event::Text(e)) if in_summary => summary.push_str(&e),
            Ok(Event::End(e)) => {
                if e.local_name().as_ref() == "summary" {
                    break;
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => return String::new(),
            _ => {}
        }
        buf.clear();
    }

    summary.trim().to_owned()
}

/// The default read timeout of [`ObsClient::post_write`] (`[obs] write_timeout`).
pub const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(120);

/// Which client a hop rides.
#[derive(Clone, Copy)]
enum Hop {
    Read,
    Write,
    /// A read that learns whether a timed-out write landed: outside the
    /// budget, since without it a spent budget would leave the state unknown.
    ReadBack,
}

/// Waits out a retry backoff; tests inject one that returns at once.
pub type Wait = Arc<dyn Fn(Duration) -> BoxFuture<'static, ()> + Send + Sync>;

/// Reads the time the budget is measured against; tests inject a skewed one.
pub type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// A thin OBS API client over one shared, authenticated HTTP transport.
///
/// One thin wrapper per operation over a shared transport: the constructor
/// fixes the API base URL, the auth signer and the coarse time budget, and
/// each [`get`](ObsClient::get) / [`post`](ObsClient::post) is one bounded
/// hop.
#[derive(Clone)]
pub struct ObsClient {
    http: HttpClient,
    api_url: String,
    auth: Arc<dyn ObsAuth>,
    deadline: Instant,
    write_timeout: Duration,
    cancel: CancellationToken,
    wait: Wait,
    clock: Clock,
}

impl ObsClient {
    /// Build a client for `api_url` over `http`, with the given time budget and
    /// auth signer.
    ///
    /// `http` is the caller's shared client, so concurrent operations share one
    /// connection pool. A trailing `/` is stripped from `api_url` and the coarse
    /// deadline is `now + request_timeout`. Writes read with
    /// [`DEFAULT_WRITE_TIMEOUT`] until [`with_write_timeout`](Self::with_write_timeout).
    #[must_use]
    pub fn with_http(
        http: HttpClient,
        api_url: &str,
        request_timeout: Duration,
        auth: Arc<dyn ObsAuth>,
    ) -> Self {
        Self {
            http,
            api_url: api_url.trim_end_matches('/').to_owned(),
            auth,
            deadline: Instant::now() + request_timeout,
            write_timeout: DEFAULT_WRITE_TIMEOUT,
            cancel: CancellationToken::new(),
            wait: Arc::new(|d| Box::pin(tokio::time::sleep(d))),
            clock: Arc::new(Instant::now),
        }
    }

    /// The token whose cancel stops a write retry: no write is sent after it.
    #[must_use]
    pub fn with_cancel(mut self, cancel: CancellationToken) -> Self {
        self.cancel = cancel;
        self
    }

    /// How a retry backoff is waited out (default: `tokio::time::sleep`).
    #[must_use]
    pub fn with_wait(mut self, wait: Wait) -> Self {
        self.wait = wait;
        self
    }

    /// How the budget reads the time (default: [`Instant::now`]). The
    /// deadline was fixed at build time from the real clock.
    #[must_use]
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Whether a wait of `backoff` still ends inside the budget.
    pub(crate) fn fits(&self, backoff: Duration) -> bool {
        (self.clock)() + backoff <= self.deadline
    }

    /// Wait out `backoff`; `false` when cancelled first.
    pub(crate) async fn pause(&self, backoff: Duration) -> bool {
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => false,
            () = (self.wait)(backoff) => !self.cancel.is_cancelled(),
        }
    }

    /// The read timeout of every [`post_write`](Self::post_write).
    #[must_use]
    pub fn with_write_timeout(mut self, write_timeout: Duration) -> Self {
        self.write_timeout = write_timeout;
        self
    }

    /// The client a hop rides: the shared one for reads, the transport's
    /// write client for writes.
    fn client_for(&self, hop: Hop) -> Result<reqwest::Client, ObsError> {
        match hop {
            Hop::Read | Hop::ReadBack => Ok(self.http.inner().clone()),
            Hop::Write => Ok(self.http.writer(self.write_timeout)?),
        }
    }

    /// The transport this client rides, for the unauthenticated side calls
    /// an operation makes (the `qam.suse.de` testreport precondition).
    pub(crate) fn http(&self) -> &HttpClient {
        &self.http
    }

    /// Join `path` (with any query params) onto the API base.
    ///
    /// The query is encoded manually because this workspace's minimal `reqwest`
    /// build does not expose `.query()` (see [`crate::teregen`] /
    /// [`crate::openqa`]).
    fn url(&self, path: &str, params: &[(&str, String)]) -> String {
        let mut url = format!("{}/{}", self.api_url, path.trim_start_matches('/'));
        let qs = build_query_string(params);
        if !qs.is_empty() {
            url.push('?');
            url.push_str(&qs);
        }
        url
    }

    /// Abort with [`ObsError::Timeout`] if the between-calls budget is spent.
    fn check_budget(&self, url: &str) -> Result<(), ObsError> {
        if (self.clock)() > self.deadline {
            return Err(ObsError::Timeout(format!(
                "OBS operation exceeded its between-calls time budget before {}",
                sanitize_url(url)
            )));
        }
        Ok(())
    }

    /// Build a fresh request builder for `url` with the standard OBS headers and
    /// optional body. `auth` is deliberately *not* applied: the first request
    /// goes out unauthenticated and the retry attaches the signed header itself.
    fn builder(
        client: &reqwest::Client,
        method: &Method,
        url: &str,
        body: Option<&str>,
    ) -> RequestBuilder {
        let mut builder = client
            .request(method.clone(), url)
            .header("Accept", "application/xml");
        if let Some(body) = body {
            builder = builder
                .header("Content-Type", "application/xml; charset=utf-8")
                .body(body.as_bytes().to_vec());
        }
        builder
    }

    /// Send one prepared request, mapping transport failures to [`ObsError`].
    async fn send(
        &self,
        method: &Method,
        url: &str,
        builder: RequestBuilder,
    ) -> Result<reqwest::Response, ObsError> {
        builder.send().await.map_err(|e| {
            // Never render the raw `reqwest::Error`; convert first (#431).
            let ssl = is_ssl_verification_error(&e);
            let e = HttpError::from(e);
            if ssl {
                let host = host_of(url);
                tracing::error!("{}", ssl_verification_hint(host.as_deref()));
                tracing::debug!("OBS TLS error detail: {}", ssl_error_detail(&e));
            } else {
                tracing::error!("OBS {method} {} failed: {e}", sanitize_url(url));
            }
            ObsError::Http(e)
        })
    }

    /// The shared request path for GET/POST.
    ///
    /// Sends the first request unauthenticated; on a `401` offering a
    /// `Signature` challenge, signs `(created)` over the challenge realm and
    /// resends **exactly once**. The header is never logged — only method + URL,
    /// at `debug`.
    async fn request(
        &self,
        method: Method,
        path: &str,
        params: &[(&str, String)],
        body: Option<&str>,
        hop: Hop,
    ) -> Result<String, ObsError> {
        let url = self.url(path, params);
        if !matches!(hop, Hop::ReadBack) {
            self.check_budget(&url)?;
        }
        let client = self.client_for(hop)?;

        tracing::debug!("OBS {method} {}", sanitize_url(&url));
        let response = self
            .send(&method, &url, Self::builder(&client, &method, &url, body))
            .await?;

        let response = if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            self.retry_signed(&client, &method, &url, body, response)
                .await?
        } else {
            response
        };

        self.finish(&method, &url, response).await
    }

    /// On a `401`, build the signed retry and resend once.
    ///
    /// Returns the retried response when the challenge offers `Signature` and a
    /// signer is configured, else the original `401` unchanged for the caller to
    /// surface as an [`ObsError::Api`]. A signer error propagates (fail-closed).
    async fn retry_signed(
        &self,
        client: &reqwest::Client,
        method: &Method,
        url: &str,
        body: Option<&str>,
        response: reqwest::Response,
    ) -> Result<reqwest::Response, ObsError> {
        let schemes = crate::obs::auth::challenge_params(response.headers());
        let Some(params) = schemes.get("signature") else {
            tracing::error!(
                "OBS returned 401 but did not offer Signature auth (offered: {})",
                if schemes.is_empty() {
                    "nothing".to_owned()
                } else {
                    schemes.keys().cloned().collect::<Vec<_>>().join(", ")
                }
            );
            return Ok(response);
        };
        let realm = params.get("realm").map_or("", String::as_str).to_owned();

        let Some(header) = self.auth.authorization(&realm).await? else {
            // No signer configured (NoAuth): return the original 401 unchanged.
            return Ok(response);
        };

        // Release the challenge response before resending.
        drop(response);

        let builder = Self::builder(client, method, url, body).header("Authorization", header);
        self.send(method, url, builder).await
    }

    /// Turn a final (non-retryable) response into its body or an [`ObsError`].
    async fn finish(
        &self,
        method: &Method,
        url: &str,
        response: reqwest::Response,
    ) -> Result<String, ObsError> {
        if response.status().is_success() {
            let bytes = read_body_capped(response, MAX_API_BODY)
                .await
                .map_err(ObsError::Http)?;
            return Ok(String::from_utf8_lossy(&bytes).into_owned());
        }
        Err(self.api_error(method, url, response).await)
    }

    /// Build an [`ObsError::Api`] from a failing response (consumes its body).
    async fn api_error(&self, method: &Method, url: &str, response: reqwest::Response) -> ObsError {
        let status = response.status().as_u16();
        let text = read_body_capped(response, MAX_API_BODY)
            .await
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default();
        let summary = error_summary(&text);
        let suffix = if summary.is_empty() {
            String::new()
        } else {
            format!(": {summary}")
        };
        let safe_url = sanitize_url(url);
        tracing::warn!("OBS {method} {safe_url} -> {status}{suffix}");
        ObsError::Api {
            status,
            url: safe_url,
            summary,
        }
    }

    /// GET `path` (relative to the API base) and return the response body.
    ///
    /// # Errors
    ///
    /// Returns [`ObsError::Timeout`] if the between-calls budget is spent,
    /// [`ObsError::Http`] on transport failure, or [`ObsError::Api`] on a
    /// non-2xx status.
    pub async fn get(&self, path: &str, params: &[(&str, String)]) -> Result<String, ObsError> {
        self.request(Method::GET, path, params, None, Hop::Read)
            .await
    }

    /// POST `body` to `path` (relative to the API base) and return the response
    /// body.
    ///
    /// # Errors
    ///
    /// Returns [`ObsError::Timeout`] if the between-calls budget is spent,
    /// [`ObsError::Http`] on transport failure, or [`ObsError::Api`] on a
    /// non-2xx status.
    pub async fn post(
        &self,
        path: &str,
        params: &[(&str, String)],
        body: &str,
    ) -> Result<String, ObsError> {
        self.request(Method::POST, path, params, Some(body), Hop::Read)
            .await
    }

    /// [`get`](Self::get) without the budget check, to read back the result of
    /// a write that timed out.
    pub(crate) async fn read_back(
        &self,
        path: &str,
        params: &[(&str, String)],
    ) -> Result<String, ObsError> {
        self.request(Method::GET, path, params, None, Hop::ReadBack)
            .await
    }

    /// [`post`](Self::post) for a call that changes OBS state, read with the
    /// write timeout instead of the shared 30 s.
    ///
    /// # Errors
    ///
    /// As [`post`](Self::post), plus [`ObsError::Http`] when the write client
    /// cannot be built.
    pub async fn post_write(
        &self,
        path: &str,
        params: &[(&str, String)],
        body: &str,
    ) -> Result<String, ObsError> {
        self.request(Method::POST, path, params, Some(body), Hop::Write)
            .await
    }
}

/// Build the percent-encoded `key=value&...` query string.
///
/// `application/x-www-form-urlencoded` (space → `+`), matching reqwest's
/// `.query()` wire form, which this workspace's minimal reqwest build omits
/// (see [`crate::teregen`]).
fn build_query_string(params: &[(&str, String)]) -> String {
    params
        .iter()
        .map(|(k, v)| {
            format!(
                "{}={}",
                urlencoding::encode(k),
                urlencoding::encode(v).replace("%20", "+")
            )
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// Extract the host (authority without any port) from an
/// `scheme://[userinfo@]host[:port]/…` URL, for the TLS-failure hint. Returns
/// `None` if the shape is unexpected.
///
/// Any userinfo is dropped first: without that, a credentialed API base makes
/// the hint name the *username* as the host it failed to verify (#431). Same
/// helper as in [`crate::gitea`].
fn host_of(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let host = authority.split(':').next()?;
    (!host.is_empty()).then(|| host.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_summary_extracts_trimmed_summary() {
        assert_eq!(
            error_summary("<status><summary> boom </summary></status>"),
            "boom"
        );
    }

    #[test]
    fn error_summary_empty_when_no_summary_element() {
        assert_eq!(error_summary("<status/>"), "");
    }

    #[test]
    fn error_summary_empty_for_non_xml() {
        assert_eq!(error_summary("not xml"), "");
    }

    #[test]
    fn error_summary_skips_dtd_bearing_body_without_expanding_entities() {
        // Refused before parsing, so the entity is never expanded.
        let body = r#"<!DOCTYPE x [<!ENTITY e "boom">]><status><summary>&e;</summary></status>"#;
        assert_eq!(error_summary(body), "");
    }

    #[test]
    fn error_summary_does_not_expand_lone_entity_reference() {
        // Defence in depth: the reader does not inline entity references
        // either, so the summary stays empty rather than "boom".
        let body = "<status><summary>&e;</summary></status>";
        assert_eq!(error_summary(body), "");
    }

    #[test]
    fn host_of_extracts_authority_without_port() {
        assert_eq!(
            host_of("https://api.suse.de:443/request/1").as_deref(),
            Some("api.suse.de")
        );
        assert_eq!(host_of("not a url"), None);
    }

    /// Userinfo is not the host: without the strip, `host_of` returns the
    /// *username*, which `ssl_verification_hint` then names as the server the
    /// operator failed to verify (#431).
    #[test]
    fn host_of_ignores_userinfo() {
        assert_eq!(
            host_of("https://user:pass@h.example/x").as_deref(),
            Some("h.example")
        );
        assert_eq!(
            host_of("https://token@h.example:443/x").as_deref(),
            Some("h.example")
        );
    }

    #[tokio::test]
    async fn no_auth_never_signs() {
        // The seam: NoAuth returns no header, so a 401 challenge is not retried.
        assert!(
            NoAuth
                .authorization("Use your developer account")
                .await
                .expect("NoAuth never errors")
                .is_none()
        );
    }
}
