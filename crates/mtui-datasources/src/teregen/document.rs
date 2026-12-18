//! The v2 read/write client for TeReGen's JSON report document
//! (`qam.suse.de/api/v2`), the source of the typed `ReportDocument` model.
//!
//! Reads are anonymous: [`fetch_document`](TeregenV2::fetch_document) sends no
//! `Authorization` header — reads are anonymous on the live server, and
//! sending a possibly-stale bearer can only turn a working 200 into a 401.
//! `If-None-Match` is set whenever the caller has a previous ETag, so an
//! unchanged document costs a `304` instead of a re-parse.
//!
//! Writes require auth: [`upload_document`](TeregenV2::upload_document) is the
//! only call needing a [`TeregenAuth`] (via [`TeregenV2::with_auth`]), and it
//! never sends an unconditional update — [`Precondition::Match`] carries the
//! `If-Match` etag on every update, and [`Precondition::Create`] (no header)
//! is offered only to backfill a `log`-only id (P5-D2). mtui never sends
//! `If-Match: *`: it asserts existence, not identity, which would permit
//! exactly the lost update the precondition exists to prevent.

use mtui_config::Config;
use mtui_types::report_document::{
    DocumentError, ReportDocument, Unmodelled, UploadBody, parse_and_warn_on_dropped_keys,
};
use mtui_types::sanitize::{sanitize_external, sanitize_log};
use reqwest::StatusCode;
use reqwest::header::{CONTENT_TYPE, ETAG, IF_MATCH, IF_NONE_MATCH, RANGE};
use serde::Deserialize;
use thiserror::Error;

use crate::error::HttpError;
use crate::http::{
    HTTP_TIMEOUT, HttpClient, MAX_API_BODY, VerifyPolicy, read_body_capped, read_body_prefix,
    resolve_verify, sanitize_url,
};
use crate::teregen::auth::{TeregenAuth, TeregenAuthError};

/// The outcome of a successful [`TeregenV2::fetch_document`] call.
#[derive(Debug, Clone, PartialEq)]
pub enum DocumentFetch {
    /// A fresh (or first-seen) document. `raw` is the exact response body,
    /// kept alongside the parsed form for callers that want to hash it or
    /// commit it verbatim as a fixture.
    Fresh {
        /// The parsed document. Boxed: `ReportDocument` is large relative to
        /// the unit `NotModified` variant, and this call sits on a hot,
        /// per-load path.
        document: Box<ReportDocument>,
        /// The raw JSON body the document was parsed from.
        raw: String,
        /// The response's `ETag` header, when the server sent one.
        etag: Option<String>,
    },
    /// The caller's `etag` matched (`304 Not Modified`): the previously-seen
    /// document is still current.
    NotModified,
}

/// Errors from [`TeregenV2::fetch_document`] — one variant per distinct
/// refusal a caller should message differently. Never constructed with
/// a raw response body or URL: see the field docs.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum TeregenV2Error {
    /// `404`: no document has been generated for this id yet.
    #[error("no document yet — run `regenerate` first")]
    NotFound,
    /// `409`: the server holds a document but flags it stale (source moved on
    /// since it was generated).
    #[error("the server's document is stale — run `regenerate`")]
    Stale,
    /// `503`: the document is being generated right now. Also the fallback for
    /// a `503` whose body is not a recognised `busy`.
    #[error("the server is still generating this document")]
    Generating,
    /// `503`, body `{"error":"busy"}`: teregen is committing an earlier upload.
    /// Transient, and unlike [`Generating`](Self::Generating) not a generation
    /// in progress.
    #[error("teregen is committing an earlier upload; retry shortly")]
    Busy,
    /// `400`: the server rejects the id itself (`GET /updates` can
    /// advertise an id both APIs reject).
    #[error("the server rejects this id: {detail}")]
    RejectedId {
        /// The server's own error message, verbatim.
        detail: String,
    },
    /// The response was a `200`/`304` but the body did not parse as a
    /// [`ReportDocument`].
    #[error("the document failed to parse: {0}")]
    Invalid(#[source] DocumentError),
    /// A transport failure or an unmodelled non-2xx status. Never carries a
    /// URL: `e` is always converted through [`HttpError`] first (#431).
    #[error("teregen v2 request failed: {0}")]
    Transport(String),
    /// The response body exceeded [`MAX_API_BODY`].
    #[error("response body exceeds the {MAX_API_BODY}-byte limit")]
    BodyTooLarge,
}

/// Best-known-error-message length before it is truncated in
/// [`TeregenV2Error::RejectedId`] — the server's own text, never mtui's
/// hostile-input surface, but still capped so a misbehaving proxy cannot dump
/// an arbitrary amount of text into a `CommandError`.
pub(crate) const MAX_DETAIL_LEN: usize = 2048;

/// Pointers kept in [`TeregenV2WriteError::Invalid`]; the rest are counted.
pub(crate) const MAX_POINTERS: usize = 20;

/// Starts the last element of [`TeregenV2WriteError::Invalid`]'s `pointers`
/// when entries were left out; a control character, so no server text has it.
const OMITTED_MARK: char = '\0';

/// Characters kept of each pointer in [`TeregenV2WriteError::Invalid`].
pub(crate) const MAX_POINTER_LEN: usize = 200;

/// Bytes the quoted pointers of [`TeregenV2WriteError::Invalid`] may take,
/// leaving room for the `(+N more)` tail within [`MAX_DETAIL_LEN`].
const POINTER_LIST_BUDGET: usize = MAX_DETAIL_LEN - 32;

/// The precondition governing a [`TeregenV2::upload_document`] write (P5-D2).
///
/// Named, not an `Option`, so an update cannot accidentally go out
/// unconditional: every update to an existing document is
/// [`Match`](Self::Match); [`Create`](Self::Create) sends no `If-Match` and is
/// valid only to backfill a `log`-only id that has no `report.json` yet.
/// `If-Match: *` is deliberately not offered — it asserts existence, not
/// identity, so it would permit exactly the lost update this type exists to
/// prevent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Precondition {
    /// `If-Match: <etag>`, sent byte-for-byte as received from a prior read —
    /// no parsing, no reconstruction.
    Match(String),
    /// No `If-Match` header. Only correct against an id that has neither a
    /// `report.json` nor produced one yet.
    Create,
}

/// The outcome of a successful [`TeregenV2::upload_document`] call.
///
/// Both fields come from the server's own `202` response, never from the
/// request mtui sent (P5-D4): the `202` body is teregen's own re-read of what
/// it just stored, and the `ETag` is recomputed over that canonical decode —
/// keeping mtui's local bytes as the record would drift from the value the
/// next `If-Match` is compared against.
#[derive(Debug, Clone, PartialEq)]
pub struct UploadOutcome {
    /// The stored document, as re-read and returned by the server.
    pub document: Box<ReportDocument>,
    /// The fresh `ETag` the server minted for the just-stored document.
    pub etag: Option<String>,
}

/// Errors from [`TeregenV2::upload_document`] — one variant per distinct
/// refusal a caller should message differently (P5-D5). A separate enum from
/// [`TeregenV2Error`]: the read and write refusal sets overlap only partly.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum TeregenV2WriteError {
    /// [`TeregenV2::upload_document`] was called before
    /// [`TeregenV2::with_auth`] attached a [`TeregenAuth`]. No request is
    /// sent.
    #[error("upload_document requires an attached TeregenAuth (see TeregenV2::with_auth)")]
    NotConfigured,

    /// Any failure from the auth layer itself: a `401` from
    /// `/reports/{id}` after one re-mint attempt (the common case), or a
    /// failure minting the token in the first place (rate limit, signing, the
    /// on-disk store).
    #[error(transparent)]
    Auth(#[from] TeregenAuthError),

    /// `400 {"error":"invalid id"}` — the server rejects the id itself.
    #[error("the server rejects this id: {detail}")]
    RejectedId {
        /// The server's own error message, verbatim.
        detail: String,
    },

    /// `400 {"error":"id mismatch"}` — the document body's `id` disagreed
    /// with the path id. Pre-flight (P5-D3) checks this locally before any
    /// request is sent; reaching the server with a mismatch is an mtui bug.
    #[error(
        "the document's id does not match the target id — this is an mtui bug \
         (pre-flight should have caught it)"
    )]
    IdMismatch,

    /// `404 {"error":"not found"}` — this id has neither a `report.json` nor
    /// a `log`; `PUT` cannot create a report from nothing.
    #[error("this id has neither a document nor a log — run `regenerate` first")]
    NeverGenerated,

    /// `412 {"error":"precondition failed"}` — the report changed under you.
    /// **Never retried**: the caller must reload before writing again.
    #[error("the report changed under you; reload before writing again")]
    PreconditionFailed {
        /// The server's current `ETag`, when it sent one in the response.
        server_etag: Option<String>,
    },

    /// `413` — the serialized body exceeded [`MAX_API_BODY`]. Pre-flight
    /// (P5-D3) checks this locally; reaching the server is unexpected.
    #[error("the document exceeds the {MAX_API_BODY}-byte limit")]
    TooLarge,

    /// `422 {"error":"invalid document","pointers":[…]}` — schema validation
    /// failed. The server checks this *before* the precondition (server step
    /// 5 precedes step 7), so this can mask a genuine `412`: an mtui bug that
    /// emits an invalid document never learns whether someone else also
    /// edited the report.
    #[error("the document failed schema validation: {}", render_pointers(pointers))]
    Invalid {
        /// RFC 6901 pointers naming the offending locations, in server order,
        /// each sanitised to one line of at most 200 characters, then
        /// `TRUNCATION_MARK` where cut; at most 20 are kept, and only as many
        /// as fit 2048 bytes once quoted. When the server sent more entries
        /// (past the bounds, or not strings), the last element is
        /// `"\0(+N more)"`: the NUL it starts with is stripped from every
        /// server pointer, so one cannot forge it.
        pointers: Vec<String>,
    },

    /// `428 {"error":"precondition required"}` — an unconditional update
    /// against an existing document. mtui never sends one (P5-D2); reaching
    /// this is an mtui bug.
    #[error("the server required a precondition that mtui did not send — this is an mtui bug")]
    PreconditionRequired,

    /// `503`, body `{"error":"generating"}` — a client mistake: don't write
    /// to a report while it is being generated.
    #[error("the server is generating this document right now")]
    Generating,

    /// `503`, body `{"error":"busy"}` — an SVN commit for a previous upload
    /// holds the guard. Transient; a short backoff and retry is reasonable.
    #[error("the server is busy committing a previous upload")]
    Busy,

    /// The `202` response body did not parse as a [`ReportDocument`] —
    /// unexpected, since it is the server's own re-read of what it just
    /// validated and stored.
    #[error("the server's response failed to parse: {0}")]
    ResponseInvalid(#[source] DocumentError),

    /// The response body exceeded [`MAX_API_BODY`].
    #[error("response body exceeds the {MAX_API_BODY}-byte limit")]
    BodyTooLarge,

    /// A transport failure or an unmodelled non-2xx status — including an
    /// unrecognised `503` body, which falls back to the conservative,
    /// non-retrying [`Generating`](Self::Generating) reading instead of here.
    #[error("teregen v2 write failed: {0}")]
    Transport(String),
}

/// Read/write v2 client for TeReGen's JSON report document API.
pub struct TeregenV2 {
    base: String,
    http: HttpClient,
    auth: Option<TeregenAuth>,
}

impl std::fmt::Debug for TeregenV2 {
    /// Manual impl so `base` redacts embedded userinfo: the field holds the
    /// raw apiurl used for request construction, and a derive would echo
    /// `scheme://user:pass@host` into logs and MCP output. Field order
    /// matches declaration order, so output for a clean base is unchanged.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TeregenV2")
            .field("base", &sanitize_url(&self.base))
            .field("http", &self.http)
            .field("auth", &self.auth)
            .finish()
    }
}

impl TeregenV2 {
    /// Build a client targeting `apiurl`, deriving the TLS posture from
    /// `config.ssl_verify` — mirrors [`crate::teregen::TeReGen::new`].
    ///
    /// # Errors
    ///
    /// Returns [`HttpError`] if the shared HTTP client cannot be built (e.g. a
    /// configured CA bundle cannot be read).
    pub fn new(config: &Config, apiurl: &str) -> crate::Result<Self> {
        let verify: VerifyPolicy = resolve_verify(
            VerifyPolicy::Default(true),
            Some(VerifyPolicy::from_config(&config.ssl_verify)),
        );
        let http = HttpClient::new(verify)?;
        Ok(Self::with_client(http, apiurl))
    }

    /// Build a client from an already-constructed [`HttpClient`], bypassing
    /// [`Config`] — the composition-root / test seam.
    #[must_use]
    pub fn with_client(http: HttpClient, apiurl: &str) -> Self {
        Self {
            base: apiurl.trim_end_matches('/').to_string(),
            http,
            auth: None,
        }
    }

    /// Attach a [`TeregenAuth`], required by
    /// [`upload_document`](Self::upload_document). Reads stay anonymous
    /// regardless — [`fetch_document`](Self::fetch_document) never consults
    /// this field.
    #[must_use]
    pub fn with_auth(mut self, auth: TeregenAuth) -> Self {
        self.auth = Some(auth);
        self
    }

    /// `GET /reports/{rrid}`, with `If-None-Match: etag` when `etag` is
    /// `Some`. Sends no `Authorization` header (reads are anonymous).
    ///
    /// `rrid` is placed in the path verbatim (unencoded): a dotted SLFO id
    /// (`SUSE:SLFO:1.2:*`) must round-trip with its colons intact, matching
    /// how [`crate::teregen::TeReGen`] builds its own report paths.
    ///
    /// # Errors
    ///
    /// See [`TeregenV2Error`] for the distinct refusal each status maps to.
    pub async fn fetch_document(
        &self,
        rrid: &str,
        etag: Option<&str>,
    ) -> Result<DocumentFetch, TeregenV2Error> {
        let url = format!("{}/reports/{rrid}", self.base);
        let mut request = self.http.inner().get(&url).timeout(HTTP_TIMEOUT.1);
        if let Some(etag) = etag {
            request = request.header(IF_NONE_MATCH, etag);
        }

        let response = request.send().await.map_err(|e| {
            let e = HttpError::from(e);
            tracing::debug!("TeReGen v2 GET reports/{rrid} failed: {e}");
            TeregenV2Error::Transport(e.to_string())
        })?;

        match response.status() {
            StatusCode::NOT_MODIFIED => return Ok(DocumentFetch::NotModified),
            StatusCode::NOT_FOUND => return Err(TeregenV2Error::NotFound),
            StatusCode::CONFLICT => return Err(TeregenV2Error::Stale),
            StatusCode::SERVICE_UNAVAILABLE => return Err(unavailable_error(response).await),
            StatusCode::BAD_REQUEST => {
                let detail = read_body_capped(response, MAX_API_BODY)
                    .await
                    .ok()
                    .map(|bytes| error_detail(&bytes))
                    .unwrap_or_default();
                return Err(TeregenV2Error::RejectedId { detail });
            }
            _ => {}
        }

        let response = response.error_for_status().map_err(|e| {
            let e = HttpError::from(e);
            tracing::debug!("TeReGen v2 GET reports/{rrid} failed: {e}");
            TeregenV2Error::Transport(e.to_string())
        })?;
        let etag_header = response
            .headers()
            .get(ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let bytes = read_body_capped(response, MAX_API_BODY)
            .await
            .map_err(|e| match e {
                HttpError::BodyTooLarge { .. } => TeregenV2Error::BodyTooLarge,
                other => TeregenV2Error::Transport(other.to_string()),
            })?;
        let raw = String::from_utf8(bytes)
            .map_err(|e| TeregenV2Error::Transport(format!("response was not valid UTF-8: {e}")))?;
        let document = parse_and_warn_on_dropped_keys(&raw).map_err(TeregenV2Error::Invalid)?;

        Ok(DocumentFetch::Fresh {
            document: Box::new(document),
            raw,
            etag: etag_header,
        })
    }

    /// `GET /schema`: the report schema the server validates documents
    /// against. Anonymous, like the other reads.
    ///
    /// # Errors
    ///
    /// [`TeregenV2Error::Transport`] for a transport failure, a non-2xx status
    /// or a body that is not JSON; [`TeregenV2Error::BodyTooLarge`] past
    /// [`MAX_API_BODY`].
    pub async fn fetch_schema(&self) -> Result<serde_json::Value, TeregenV2Error> {
        let url = format!("{}/schema", self.base);
        let response = self
            .http
            .inner()
            .get(&url)
            .timeout(HTTP_TIMEOUT.1)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| {
                let e = HttpError::from(e);
                tracing::debug!("TeReGen v2 GET schema failed: {e}");
                TeregenV2Error::Transport(e.to_string())
            })?;
        let bytes = read_body_capped(response, MAX_API_BODY)
            .await
            .map_err(|e| match e {
                HttpError::BodyTooLarge { .. } => TeregenV2Error::BodyTooLarge,
                other => TeregenV2Error::Transport(other.to_string()),
            })?;
        serde_json::from_slice(&bytes)
            .map_err(|e| TeregenV2Error::Transport(format!("malformed schema: {e}")))
    }

    /// `GET /reports/{rrid}/artifacts`: the files the server holds for this
    /// report, pipeline-written and tester-uploaded alike. Anonymous, like
    /// [`fetch_document`](Self::fetch_document).
    ///
    /// # Errors
    ///
    /// [`TeregenV2Error::RejectedId`] (`400`), [`TeregenV2Error::NotFound`]
    /// (`404`), [`TeregenV2Error::Generating`] or [`TeregenV2Error::Busy`] (`503`); a transport failure,
    /// any other status or an unparseable body is [`TeregenV2Error::Transport`].
    pub async fn list_artifacts(&self, rrid: &str) -> Result<Vec<ArtifactEntry>, TeregenV2Error> {
        let url = format!("{}/reports/{rrid}/artifacts", self.base);
        let response = self
            .http
            .inner()
            .get(&url)
            .timeout(HTTP_TIMEOUT.1)
            .send()
            .await
            .map_err(|e| {
                let e = HttpError::from(e);
                tracing::debug!("TeReGen v2 GET reports/{rrid}/artifacts failed: {e}");
                TeregenV2Error::Transport(e.to_string())
            })?;

        match response.status() {
            StatusCode::NOT_FOUND => return Err(TeregenV2Error::NotFound),
            StatusCode::SERVICE_UNAVAILABLE => return Err(unavailable_error(response).await),
            StatusCode::BAD_REQUEST => {
                let detail = read_body_capped(response, MAX_API_BODY)
                    .await
                    .ok()
                    .map(|bytes| error_detail(&bytes))
                    .unwrap_or_default();
                return Err(TeregenV2Error::RejectedId { detail });
            }
            _ => {}
        }

        let response = response.error_for_status().map_err(|e| {
            let e = HttpError::from(e);
            tracing::debug!("TeReGen v2 GET reports/{rrid}/artifacts failed: {e}");
            TeregenV2Error::Transport(e.to_string())
        })?;
        let bytes = read_body_capped(response, MAX_API_BODY)
            .await
            .map_err(|e| match e {
                HttpError::BodyTooLarge { .. } => TeregenV2Error::BodyTooLarge,
                other => TeregenV2Error::Transport(other.to_string()),
            })?;
        serde_json::from_slice::<ArtifactList>(&bytes)
            .map(|list| list.artifacts)
            .map_err(|e| TeregenV2Error::Transport(format!("malformed artifact list: {e}")))
    }

    /// `GET /reports/{rrid}/artifacts/{dir}/{name}`: the bytes of one server
    /// file, at most `max_bytes + 1` of them (`0` means no limit). The extra
    /// byte lets the caller tell "longer than the cap" from "exactly the cap".
    /// Anonymous, like [`list_artifacts`](Self::list_artifacts).
    ///
    /// # Errors
    ///
    /// [`TeregenV2Error::RejectedId`] (`400`), [`TeregenV2Error::NotFound`]
    /// (`404`), [`TeregenV2Error::Generating`] or [`TeregenV2Error::Busy`] (`503`); an unsatisfiable range
    /// (`416`, an empty file) is an empty body. A transport failure or any
    /// other status is [`TeregenV2Error::Transport`].
    pub async fn read_artifact(
        &self,
        rrid: &str,
        dir: &str,
        name: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, TeregenV2Error> {
        let url = format!(
            "{}/reports/{rrid}/artifacts/{}/{}",
            self.base,
            urlencoding::encode(dir),
            urlencoding::encode(name)
        );
        let mut request = self.http.inner().get(&url).timeout(HTTP_TIMEOUT.1);
        if max_bytes > 0 {
            request = request.header(RANGE, format!("bytes=0-{max_bytes}"));
        }
        let response = request.send().await.map_err(|e| {
            let e = HttpError::from(e);
            tracing::debug!("TeReGen v2 GET reports/{rrid}/artifacts/{dir}/<name> failed: {e}");
            TeregenV2Error::Transport(e.to_string())
        })?;

        match response.status() {
            StatusCode::OK | StatusCode::PARTIAL_CONTENT => {
                let limit = if max_bytes > 0 {
                    max_bytes.saturating_add(1)
                } else {
                    usize::MAX
                };
                read_body_prefix(response, limit)
                    .await
                    .map_err(|e| TeregenV2Error::Transport(e.to_string()))
            }
            StatusCode::RANGE_NOT_SATISFIABLE => Ok(Vec::new()),
            StatusCode::NOT_FOUND => Err(TeregenV2Error::NotFound),
            StatusCode::SERVICE_UNAVAILABLE => Err(unavailable_error(response).await),
            StatusCode::BAD_REQUEST => {
                let detail = read_body_capped(response, MAX_API_BODY)
                    .await
                    .ok()
                    .map(|bytes| error_detail(&bytes))
                    .unwrap_or_default();
                Err(TeregenV2Error::RejectedId { detail })
            }
            other => Err(TeregenV2Error::Transport(format!(
                "unexpected status {other}"
            ))),
        }
    }

    /// `PUT /reports/{rrid}`: upload `document`, adopting the server's `202`
    /// response as the new authoritative document and `ETag` (P5-D4).
    ///
    /// Pre-flight (P5-D3), before any request is built: `document.id` must
    /// equal `rrid` (the server's own `400 id mismatch` check), and the
    /// serialized body must be at most [`MAX_API_BODY`] (the server's `413`) —
    /// both fail locally instead of costing a round trip.
    ///
    /// # Errors
    ///
    /// See [`TeregenV2WriteError`] for the distinct refusal each status maps
    /// to. Returns [`TeregenV2WriteError::NotConfigured`], with no request
    /// sent, if [`with_auth`](Self::with_auth) was never called.
    pub async fn upload_document(
        &self,
        rrid: &str,
        document: &ReportDocument,
        precondition: &Precondition,
    ) -> Result<UploadOutcome, TeregenV2WriteError> {
        self.upload_document_with(rrid, document, &Unmodelled::None, precondition)
            .await
            .map(|(outcome, _)| outcome)
    }

    /// [`upload_document`](Self::upload_document) with `unmodelled`'s keys
    /// sent back as the server last sent them. Returns the outcome with the
    /// `202` body its document was parsed from, for
    /// [`Unmodelled::of`] to keep the server's unmodelled keys.
    ///
    /// # Errors
    ///
    /// See [`upload_document`](Self::upload_document).
    pub async fn upload_document_with(
        &self,
        rrid: &str,
        document: &ReportDocument,
        unmodelled: &Unmodelled,
        precondition: &Precondition,
    ) -> Result<(UploadOutcome, String), TeregenV2WriteError> {
        let Some(auth) = &self.auth else {
            return Err(TeregenV2WriteError::NotConfigured);
        };
        if document.id != rrid {
            return Err(TeregenV2WriteError::IdMismatch);
        }
        let UploadBody { json: body, lost } = unmodelled.body(document).map_err(|e| {
            TeregenV2WriteError::Transport(format!("failed to serialize the document: {e}"))
        })?;
        if body.len() > MAX_API_BODY {
            return Err(TeregenV2WriteError::TooLarge);
        }

        let url = format!("{}/reports/{rrid}", self.base);
        let if_match = match precondition {
            Precondition::Match(etag) => Some(etag.clone()),
            Precondition::Create => None,
        };
        let response = auth
            .authenticated_request_with(reqwest::Method::PUT, &url, move |b| {
                let b = b
                    .header(CONTENT_TYPE, "application/json")
                    .body(body.clone());
                match &if_match {
                    Some(etag) => b.header(IF_MATCH, etag.clone()),
                    None => b,
                }
            })
            .await?;

        match response.status().as_u16() {
            202 => {
                for pointer in &lost {
                    tracing::warn!(
                        pointer = %sanitize_log(pointer, None),
                        "report document: key not modelled by this mtui was not sent back, \
                         its list entry was changed or removed"
                    );
                }
                let etag_header = response
                    .headers()
                    .get(ETAG)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                let bytes =
                    read_body_capped(response, MAX_API_BODY)
                        .await
                        .map_err(|e| match e {
                            HttpError::BodyTooLarge { .. } => TeregenV2WriteError::BodyTooLarge,
                            other => TeregenV2WriteError::Transport(other.to_string()),
                        })?;
                let raw = String::from_utf8(bytes).map_err(|e| {
                    TeregenV2WriteError::Transport(format!("response was not valid UTF-8: {e}"))
                })?;
                let document = parse_and_warn_on_dropped_keys(&raw)
                    .map_err(TeregenV2WriteError::ResponseInvalid)?;
                let outcome = UploadOutcome {
                    document: Box::new(document),
                    etag: etag_header,
                };
                Ok((outcome, raw))
            }
            400 => {
                let detail = read_body_capped(response, MAX_API_BODY)
                    .await
                    .ok()
                    .map(|bytes| error_detail(&bytes))
                    .unwrap_or_default();
                if detail == "id mismatch" {
                    Err(TeregenV2WriteError::IdMismatch)
                } else {
                    Err(TeregenV2WriteError::RejectedId { detail })
                }
            }
            404 => Err(TeregenV2WriteError::NeverGenerated),
            412 => {
                let server_etag = response
                    .headers()
                    .get(ETAG)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                Err(TeregenV2WriteError::PreconditionFailed { server_etag })
            }
            413 => Err(TeregenV2WriteError::TooLarge),
            422 => {
                let bytes = read_body_capped(response, MAX_API_BODY)
                    .await
                    .unwrap_or_default();
                Err(TeregenV2WriteError::Invalid {
                    pointers: invalid_pointers(&bytes),
                })
            }
            428 => Err(TeregenV2WriteError::PreconditionRequired),
            503 => {
                let bytes = read_body_capped(response, MAX_API_BODY)
                    .await
                    .unwrap_or_default();
                let error_field = serde_json::from_slice::<serde_json::Value>(&bytes)
                    .ok()
                    .and_then(|v| v.get("error").and_then(|e| e.as_str().map(str::to_owned)));
                match error_field.as_deref() {
                    Some("busy") => Err(TeregenV2WriteError::Busy),
                    // Conservative fallback (taxonomy): an unrecognised body
                    // reads as still-generating, never as safe-to-retry.
                    _ => Err(TeregenV2WriteError::Generating),
                }
            }
            other => Err(TeregenV2WriteError::Transport(format!(
                "unexpected status {other}"
            ))),
        }
    }

    /// `PUT /reports/{rrid}/artifacts/{name}`: upload one artifact file
    /// (`application/octet-stream`), replacing any existing artifact of the
    /// same name.
    ///
    /// Pre-flight, before any request: `name` must match the server's
    /// `^[A-Za-z0-9_.-]+$` pattern and must not start with `.`, and
    /// `bytes.len()` must be at most [`MAX_API_BODY`] — both fail locally
    /// instead of costing a round trip.
    ///
    /// # Errors
    ///
    /// See [`ArtifactUploadError`]. Returns
    /// [`ArtifactUploadError::NotConfigured`], with no request sent, if
    /// [`with_auth`](Self::with_auth) was never called.
    pub async fn upload_artifact(
        &self,
        rrid: &str,
        name: &str,
        bytes: Vec<u8>,
    ) -> Result<ArtifactStored, ArtifactUploadError> {
        let Some(auth) = &self.auth else {
            return Err(ArtifactUploadError::NotConfigured);
        };
        if !is_valid_artifact_name(name) {
            return Err(ArtifactUploadError::InvalidName {
                name: name.to_owned(),
            });
        }
        if bytes.len() > MAX_API_BODY {
            return Err(ArtifactUploadError::TooLarge {
                name: name.to_owned(),
            });
        }

        let url = format!(
            "{}/reports/{rrid}/artifacts/{}",
            self.base,
            urlencoding::encode(name)
        );
        let response = auth
            .authenticated_request_with(reqwest::Method::PUT, &url, move |b| {
                b.header(CONTENT_TYPE, "application/octet-stream")
                    .body(bytes.clone())
            })
            .await?;

        match response.status().as_u16() {
            201 => Ok(ArtifactStored::Created),
            200 => Ok(ArtifactStored::Replaced),
            400 => {
                let detail = read_body_capped(response, MAX_API_BODY)
                    .await
                    .ok()
                    .map(|bytes| error_detail(&bytes))
                    .unwrap_or_default();
                Err(ArtifactUploadError::RejectedId { detail })
            }
            413 => Err(ArtifactUploadError::TooLarge {
                name: name.to_owned(),
            }),
            422 => Err(ArtifactUploadError::InvalidName {
                name: name.to_owned(),
            }),
            503 => {
                let bytes = read_body_capped(response, MAX_API_BODY)
                    .await
                    .unwrap_or_default();
                let error_field = serde_json::from_slice::<serde_json::Value>(&bytes)
                    .ok()
                    .and_then(|v| v.get("error").and_then(|e| e.as_str().map(str::to_owned)));
                match error_field.as_deref() {
                    Some("busy") => Err(ArtifactUploadError::Busy),
                    // Conservative fallback, same taxonomy as
                    // `upload_document`: an unrecognised body reads as
                    // still-generating, never as safe-to-retry.
                    _ => Err(ArtifactUploadError::Generating),
                }
            }
            other => Err(ArtifactUploadError::Transport(format!(
                "unexpected status {other}"
            ))),
        }
    }
}

/// One file in a [`TeregenV2::list_artifacts`] listing.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ArtifactEntry {
    /// The file's basename; the server's key for it.
    pub name: String,
    /// Size in bytes.
    pub size: u64,
    /// Modification time, seconds since the Unix epoch.
    pub at: i64,
    /// Which server directory the file lives in.
    pub origin: ArtifactOrigin,
    /// The server directory's name (`install_logs`, `build_checks`, `uploads`),
    /// which addresses the file in [`TeregenV2::read_artifact`]. `None` from a
    /// server that predates artifact download.
    #[serde(default)]
    pub dir: Option<String>,
}

/// Where the server holds an [`ArtifactEntry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ArtifactOrigin {
    /// Written by the generation pipeline (`install_logs/`, `build_checks/`).
    Pipeline,
    /// Uploaded by a tester (`uploads/`).
    Uploaded,
    /// An origin this mtui does not know; kept lenient so a new server-side
    /// directory cannot break listing.
    #[serde(other)]
    Unknown,
}

impl ArtifactOrigin {
    /// The wire spelling, `unknown` for an unrecognised origin.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pipeline => "pipeline",
            Self::Uploaded => "uploaded",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Deserialize)]
struct ArtifactList {
    artifacts: Vec<ArtifactEntry>,
}

/// The outcome of a successful [`TeregenV2::upload_artifact`] call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactStored {
    /// `201`: no artifact existed under this name yet.
    Created,
    /// `200`: an existing artifact was replaced.
    Replaced,
}

/// Errors from [`TeregenV2::upload_artifact`] — a separate enum from
/// [`TeregenV2WriteError`], whose `413`/`422` wording is document-specific;
/// stretching it to cover a per-file artifact refusal would blur the two.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ArtifactUploadError {
    /// [`TeregenV2::upload_artifact`] was called before [`TeregenV2::with_auth`]
    /// attached a [`TeregenAuth`]. No request is sent.
    #[error("upload_artifact requires an attached TeregenAuth (see TeregenV2::with_auth)")]
    NotConfigured,

    /// Any failure from the auth layer itself (see
    /// [`TeregenV2WriteError::Auth`]).
    #[error(transparent)]
    Auth(#[from] TeregenAuthError),

    /// `400 {"error":"invalid id"}` — the server rejects the report id itself.
    #[error("the server rejects this id: {detail}")]
    RejectedId {
        /// The server's own error message, verbatim.
        detail: String,
    },

    /// The artifact name does not match the server's `^[A-Za-z0-9_.-]+$`
    /// pattern, or starts with `.` (`Api/V2/Report.pm`). Checked locally
    /// before any request when mtui names the artifact itself; also the
    /// server's own `422 invalid artifact name` refusal.
    #[error("invalid artifact name: {name}")]
    InvalidName {
        /// The offending name, verbatim.
        name: String,
    },

    /// The artifact body exceeds [`MAX_API_BODY`] (pre-flight, or the
    /// server's own `413`).
    #[error("artifact {name} exceeds the {MAX_API_BODY}-byte limit")]
    TooLarge {
        /// The artifact's name.
        name: String,
    },

    /// `503`, body `{"error":"generating"}` — the document is being generated
    /// right now.
    #[error("the server is generating this document right now")]
    Generating,

    /// `503`, body `{"error":"busy"}` — a previous upload's SVN commit holds
    /// the per-id guard (every write takes `minion->guard($id, 60)`).
    #[error("the server is busy committing a previous upload")]
    Busy,

    /// A transport failure or an unmodelled non-2xx status.
    #[error("teregen v2 artifact upload failed: {0}")]
    Transport(String),
}

/// `true` when `name` matches the server's `^[A-Za-z0-9_.-]+$` pattern and
/// does not start with `.` (`Api/V2/Report.pm`'s artifact-name rule). Public
/// so a caller assembling artifacts locally (`mtui-testreport`'s
/// `collect_artifacts`) can refuse a bad name before ever building a request,
/// using the exact same predicate [`TeregenV2::upload_artifact`] checks.
#[must_use]
pub fn is_valid_artifact_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// The error for a read's `503`: [`TeregenV2Error::Busy`] when the body says
/// `{"error":"busy"}`, else [`TeregenV2Error::Generating`] — the conservative
/// reading, as on writes: an unrecognised body is never taken as safe to retry.
async fn unavailable_error(response: reqwest::Response) -> TeregenV2Error {
    let busy = read_body_capped(response, MAX_API_BODY)
        .await
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .is_some_and(|v| v.get("error").and_then(|e| e.as_str()) == Some("busy"));
    if busy {
        TeregenV2Error::Busy
    } else {
        TeregenV2Error::Generating
    }
}

/// Extract a `{"error": "..."}` body's message, falling back to the raw body
/// (lossily decoded) when it is not that exact shape. Sanitised once here, so
/// every consumer can print it, and truncated to [`MAX_DETAIL_LEN`].
fn error_detail(bytes: &[u8]) -> String {
    let detail = serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()
        .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_owned))
        .unwrap_or_else(|| String::from_utf8_lossy(bytes).into_owned());
    cap_detail(&sanitize_external(&detail, None).replace(['\n', '\t'], " "))
}

/// The `pointers` of a 422 body, each cleaned to one line and the list
/// bounded, then [`OMITTED_MARK`] and the count of entries not kept
/// (non-strings included) when there are any.
fn invalid_pointers(bytes: &[u8]) -> Vec<String> {
    let entries = serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()
        .and_then(|v| v.get("pointers").and_then(|p| p.as_array().cloned()))
        .unwrap_or_default();
    let mut kept = Vec::new();
    let mut used = 0;
    for pointer in entries.iter().filter_map(serde_json::Value::as_str) {
        let pointer = clean_pointer(pointer);
        let cost = format!("{pointer:?}").len() + ", ".len();
        if kept.len() == MAX_POINTERS || used + cost > POINTER_LIST_BUDGET {
            break;
        }
        used += cost;
        kept.push(pointer);
    }
    let omitted = entries.len() - kept.len();
    if omitted > 0 {
        kept.push(format!("{OMITTED_MARK}(+{omitted} more)"));
    }
    kept
}

/// One 422 pointer as a single printable line of at most [`MAX_POINTER_LEN`]
/// kept characters, marked where cut.
fn clean_pointer(pointer: &str) -> String {
    sanitize_external(pointer, Some(MAX_POINTER_LEN)).replace(['\n', '\t'], " ")
}

/// The pointers of [`TeregenV2WriteError::Invalid`], each quoted so a comma or
/// an empty one cannot pass for a separator, then the count not shown.
fn render_pointers(pointers: &[String]) -> String {
    let (listed, tail) = match pointers.split_last() {
        Some((last, rest)) if last.starts_with(OMITTED_MARK) => {
            (rest, Some(&last[OMITTED_MARK.len_utf8()..]))
        }
        _ => (pointers, None),
    };
    if listed.is_empty() && tail.is_none() {
        return "(TeReGen named no location)".to_owned();
    }
    let mut out = listed
        .iter()
        .map(|p| format!("{p:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    if let Some(tail) = tail {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(tail);
    }
    out
}

/// `text` cut to [`MAX_DETAIL_LEN`] on a char boundary.
pub(crate) fn cap_detail(text: &str) -> String {
    text[..text.floor_char_boundary(MAX_DETAIL_LEN)].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `TeregenV2`'s `Debug` must mask userinfo in `base`: the field holds
    /// the raw apiurl used for request construction, so a derive would echo
    /// `scheme://user:pass@host` into logs and MCP output. Fails while the
    /// impl is derived.
    #[test]
    fn debug_redacts_userinfo_in_base() {
        let http = HttpClient::new(VerifyPolicy::Default(true)).unwrap();
        let client = TeregenV2::with_client(http, "https://user:pass@qam.example.invalid/api/v2");
        let rendered = format!("{client:?}");
        assert!(!rendered.contains("user:pass"), "debug: {rendered}");
        assert!(
            rendered.contains("qam.example.invalid"),
            "debug: {rendered}"
        );
    }

    #[test]
    fn error_detail_is_sanitized_in_both_shapes() {
        assert_eq!(
            error_detail(br#"{"error": "bad \u009b2J\u202e\nid"}"#),
            "bad  id"
        );
        assert_eq!(
            error_detail("plain \u{1b}[31mbo\tdy".as_bytes()),
            "plain bo dy"
        );
    }

    fn invalid(body: serde_json::Value) -> String {
        let pointers = invalid_pointers(body.to_string().as_bytes());
        TeregenV2WriteError::Invalid { pointers }.to_string()
    }

    /// Mutation caught: joining the pointers unquoted, which renders the empty
    /// one as `, ,` and lets the others forge a count and an entry.
    #[test]
    fn invalid_pointers_cannot_forge_entries() {
        assert_eq!(
            invalid(serde_json::json!({"pointers": [
                "\u{1b}[2J", "/a, +99 more", "/b\", \"/x", "/c"
            ]})),
            r#"the document failed schema validation: "", "/a, +99 more", "/b\", \"/x", "/c""#
        );
    }

    /// Mutation caught: dropping non-string entries without counting them.
    #[test]
    fn invalid_non_string_pointers_are_counted() {
        assert_eq!(
            invalid(serde_json::json!({"pointers": ["/a", 5, null]})),
            r#"the document failed schema validation: "/a" (+2 more)"#
        );
        assert_eq!(
            invalid(serde_json::json!({"pointers": [5]})),
            "the document failed schema validation: (+1 more)"
        );
    }

    /// Mutation caught: rendering a missing list as nothing after the colon.
    #[test]
    fn invalid_without_pointers_says_so() {
        for body in [
            serde_json::json!({"error": "invalid document"}),
            serde_json::json!({"pointers": "/a"}),
            serde_json::json!({"pointers": []}),
        ] {
            assert_eq!(
                invalid(body.clone()),
                "the document failed schema validation: (TeReGen named no location)",
                "{body}"
            );
        }
    }

    /// Mutation caught: dropping the count cap keeps all 25 pointers.
    #[test]
    fn invalid_pointers_are_capped_in_number() {
        let pointers: Vec<String> = (0..MAX_POINTERS + 5).map(|i| format!("/{i}")).collect();
        let kept = invalid_pointers(
            serde_json::json!({ "pointers": pointers })
                .to_string()
                .as_bytes(),
        );
        assert_eq!(kept[..MAX_POINTERS], pointers[..MAX_POINTERS]);
        assert_eq!(kept[MAX_POINTERS..], ["\0(+5 more)"]);
    }

    /// A server pointer shaped like the count cannot pass for it.
    #[test]
    fn a_pointer_that_looks_like_the_count_stays_a_quoted_pointer() {
        assert_eq!(
            invalid(serde_json::json!({"pointers": ["/a", "(+99 more)"]})),
            r#"the document failed schema validation: "/a", "(+99 more)""#
        );
        assert_eq!(
            invalid(serde_json::json!({"pointers": ["\u{0}(+99 more)"]})),
            r#"the document failed schema validation: "(+99 more)""#
        );
    }

    /// Mutations caught: dropping the per-pointer cap keeps a pointer whole;
    /// dropping the list budget renders past [`MAX_DETAIL_LEN`].
    #[test]
    fn invalid_pointers_are_capped_in_length_and_in_total() {
        let pointers: Vec<String> = (0..MAX_POINTERS)
            .map(|i| format!("/{i}/{}", "x".repeat(1000)))
            .collect();
        let mut kept = invalid_pointers(
            serde_json::json!({ "pointers": pointers })
                .to_string()
                .as_bytes(),
        );
        let tail = kept.pop().expect("a count of what was cut");
        let omitted: usize = tail
            .strip_prefix("\0(+")
            .and_then(|t| t.strip_suffix(" more)"))
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("{tail:?}"));
        assert!(!kept.is_empty() && omitted > 0, "{} {omitted}", kept.len());
        assert_eq!(kept.len() + omitted, MAX_POINTERS);
        for p in &kept {
            let cut = p
                .strip_suffix(mtui_types::sanitize::TRUNCATION_MARK)
                .unwrap_or_else(|| panic!("{p}"));
            assert_eq!(cut.chars().count(), MAX_POINTER_LEN, "{p}");
        }
        kept.push(tail);
        let rendered = render_pointers(&kept);
        assert!(rendered.len() <= MAX_DETAIL_LEN, "{}", rendered.len());
        assert!(
            rendered.ends_with(&format!(" (+{omitted} more)")),
            "{rendered}"
        );
    }

    /// Quoting doubles every `"`, so the budget must count the quoted length.
    /// Mutation caught: costing a pointer by its raw length plus the quotes.
    #[test]
    fn invalid_pointers_that_grow_when_quoted_stay_within_the_cap() {
        let pointers = vec!["\"".repeat(1000); 25];
        let kept = invalid_pointers(
            serde_json::json!({ "pointers": pointers })
                .to_string()
                .as_bytes(),
        );
        let rendered = render_pointers(&kept);
        assert!(rendered.len() <= MAX_DETAIL_LEN, "{}", rendered.len());
        assert!(rendered.contains(" more)"), "{rendered}");
    }

    #[test]
    fn error_detail_truncates_on_a_char_boundary() {
        // One ASCII byte shifts every 3-byte `€` so the cap lands mid-char.
        let body = format!("x{}", "€".repeat(MAX_DETAIL_LEN));
        let detail = error_detail(body.as_bytes());
        assert!(detail.len() <= MAX_DETAIL_LEN);
        assert!(body.starts_with(&detail));
        assert_eq!(detail.len(), MAX_DETAIL_LEN - 1);
    }
}
