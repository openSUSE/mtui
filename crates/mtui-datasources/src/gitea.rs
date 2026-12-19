//! A client for managing Gitea pull requests via a comment-based workflow.
//!
//! [`Gitea`] assigns, unassigns, approves and rejects a PR by posting specially
//! formatted comments; there is no dedicated state field, so it derives the
//! current state by replaying the PR's comment history:
//!
//! * **assignment** — magic marker comments
//!   (`<MTUI: PR - UV assigned to user: X - group: Y >` and its unassign twin)
//!   are replayed as a state machine scoped to the review group, "last marker
//!   wins" (see `Gitea::assignee_from_comments`);
//! * **decision** — a `@<group>-review: LGTM|approve|decline` comment records a
//!   decision, but a *re-requested* review (e.g. after a rebuild) supersedes a
//!   stale decision, so [`Gitea`] only treats the PR as decided when a decision
//!   comment exists **and** the group's reviews (the gate
//!   [`Gitea::pull_state`] reads) hold a fresh verdict, or no review while the
//!   group is not listed as a requested reviewer.
//!
//! [`Gitea::pull_state`] and the decision check read `/pulls/<n>/reviews`, a
//! shape not backed by a recorded response.
//!
//! Comments are ordered by their `updated_at` timestamp (RFC3339 with offset).
//! [`Gitea::new`] resolves the verify policy via [`HttpClient::from_config`]
//! before any request, as reqwest fixes TLS per client.

use std::cmp::Ordering;
use std::sync::LazyLock;

use chrono::{DateTime, FixedOffset};
use mtui_config::Config;
use mtui_types::Assignment;
use mtui_types::sanitize::sanitize_external;
use mtui_types::url_redaction::{host_of, is_loopback};
use regex::Regex;
use reqwest::Method;
use serde_json::json;
use tokio::sync::OnceCell;

use crate::error::{GiteaError, HttpError};
use crate::http::{HttpClient, MAX_API_BODY, log_send_error, read_body_capped, sanitize_url};

mod packages;
pub use packages::{
    Gitlink, MAX_CANDIDATES, MAX_UNTRIED, Named, PACKAGE_OWNER, PackagePr, SubmoduleBump, Unread,
    gitlinks, new_path as diff_new_path, package_prs, submodule_bumps,
};

/// The default review group a [`Gitea`] client operates on behalf of.
pub const DEFAULT_GROUP: &str = "qam-sle";

/// Template for an assignment marker comment (`user`, `group`).
const ASSIGN_TEMPLATE: &str = "<MTUI: PR - UV assigned to user: {user} - group: {group} >";
/// Template for an unassignment marker comment (`user`, `group`).
const UNASSIGN_TEMPLATE: &str = "<MTUI: PR - UV unassigned user: {user} - group: {group} >";

/// Matches an assignment marker comment, capturing `user` and `group`.
static ASSIGN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^<MTUI: PR - UV assigned to user: (?P<user>.*) - group: (?P<group>.*) >")
        .expect("static assign regex is valid")
});
/// Matches an unassignment marker comment, capturing `user` and `group`.
static UNASSIGN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^<MTUI: PR - UV unassigned user: (?P<user>.*) - group: (?P<group>.*) >")
        .expect("static unassign regex is valid")
});

/// A login an override may name: Gitea's username characters, which also keep
/// the marker on one line that [`ASSIGN_RE`] / [`UNASSIGN_RE`] read back.
static LOGIN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._-]*$").expect("static login regex is valid")
});

/// Refuse a user override that is not a login, before it reaches a marker.
fn check_login_override(other: Option<&str>) -> Result<(), GiteaError> {
    match other {
        Some(user) if !LOGIN_RE.is_match(user) => Err(GiteaError::InvalidLogin),
        _ => Ok(()),
    }
}

/// Format an assignment marker comment body for `user`/`group`.
#[must_use]
pub fn assign_marker(user: &str, group: &str) -> String {
    ASSIGN_TEMPLATE
        .replace("{user}", user)
        .replace("{group}", group)
}

/// Format an unassignment marker comment body for `user`/`group`.
#[must_use]
fn unassign_marker(user: &str, group: &str) -> String {
    UNASSIGN_TEMPLATE
        .replace("{user}", user)
        .replace("{group}", group)
}

/// A URL origin: scheme (lower-cased), host (lower-cased), and effective port.
///
/// The security anchor for [`Gitea`]: the token is attached only to a request
/// whose origin equals the configured trusted origin, compared exactly on all
/// three components with the scheme's default port filled in.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Origin {
    scheme: String,
    host: String,
    port: u16,
}

/// Parse an `scheme://[userinfo@]host[:port]` URL into an [`Origin`]. Returns
/// `None` for a non-URL, an empty host, a bad port, a scheme without a known
/// default port, or userinfo, which could smuggle a credential and is never
/// trusted.
fn parse_origin(url: &str) -> Option<Origin> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme.is_empty() {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() {
        return None;
    }
    // Reject any userinfo: an `@` in the authority means `user[:pass]@host`.
    if authority.contains('@') {
        return None;
    }
    let default_port = match scheme.as_str() {
        "https" => 443,
        "http" => 80,
        _ => return None,
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().ok()?),
        None => (authority, default_port),
    };
    if host.is_empty() {
        return None;
    }
    Some(Origin {
        scheme,
        host: host.to_ascii_lowercase(),
        port,
    })
}

/// Whether the origin `o` is allowed to carry the token: it must be `https`,
/// unless the host is loopback (a test/mock server).
fn scheme_ok(o: &Origin) -> bool {
    o.scheme == "https" || (o.scheme == "http" && is_loopback(&o.host))
}

/// Whether `url` has an acceptable scheme and shares the exact origin of
/// `trusted`. The single predicate guarding token attachment; an unparseable
/// origin is never trusted.
fn is_trusted(url: &str, trusted: &Origin) -> bool {
    parse_origin(url).is_some_and(|o| scheme_ok(&o) && &o == trusted)
}

/// Whether `url` is on the trusted Gitea origin `gitea_url`, by the rule that
/// guards the token. `false` when `gitea_url` gives no trusted origin.
#[must_use]
pub fn on_trusted_origin(url: &str, gitea_url: &str) -> bool {
    parse_trusted_origin(gitea_url).is_ok_and(|o| is_trusted(url, &o))
}

/// Parse the operator-configured trusted Gitea origin (`config.gitea_url`),
/// requiring a usable origin the token may be sent to (`https`, or plaintext
/// `http` only for a loopback test server).
///
/// # Errors
///
/// [`GiteaError::UntrustedOrigin`] (carrying the sanitised URL) for anything
/// else, so a trust anchor never accepts a plaintext or credential-bearing
/// endpoint.
fn parse_trusted_origin(gitea_url: &str) -> Result<Origin, GiteaError> {
    match parse_origin(gitea_url) {
        Some(o) if scheme_ok(&o) => Ok(o),
        _ => Err(GiteaError::UntrustedOrigin(sanitize_url(gitea_url))),
    }
}

/// The keyword [`Gitea::approve`] posts after [`decision_prefix`].
const APPROVE_KEYWORD: &str = "LGTM";
/// The keyword [`Gitea::reject`] posts after [`decision_prefix`].
const DECLINE_KEYWORD: &str = "decline";
/// Every keyword that, after [`decision_prefix`], mtui reads as a decision.
const DECISION_KEYWORDS: [&str; 3] = [APPROVE_KEYWORD, "approve", DECLINE_KEYWORD];

/// How a decision comment for `group` opens: `@<group>-review: `.
fn decision_prefix(group: &str) -> String {
    format!("@{group}-review: ")
}

/// Whether any comment records a decision for `group`
/// (`@<group>-review: LGTM|approve[d]|decline[d]`).
///
/// Pure over a fetched snapshot; whether it *still* stands is
/// `Gitea::is_done_from`'s question.
#[must_use]
fn decision_present(comments: &[Comment], group: &str) -> bool {
    let prefix = decision_prefix(group);
    comments.iter().any(|c| {
        c.body
            .strip_prefix(&prefix)
            .is_some_and(|rest| DECISION_KEYWORDS.iter().any(|k| rest.starts_with(k)))
    })
}

/// Whether free text could be read as a decision for `group`. The review bot
/// reads any `@<group>-review:` line that is not an approval as a decline
/// (autogits `group-review`), so the colon alone decides, anywhere, in any case.
#[must_use]
fn reads_as_decision(text: &str, group: &str) -> bool {
    let pattern = format!(r"(?i)@{}-review\s*:", regex::escape(group));
    Regex::new(&pattern)
        .expect("escaped decision pattern is valid")
        .is_match(text)
}

/// A Gitea comment, sortable by its `updated_at` timestamp.
///
/// Ordering and equality are **by date**, so [`sort`](slice::sort) reproduces
/// the chronological replay order the state machine depends on.
#[derive(Debug, Clone)]
pub struct Comment {
    /// The comment body.
    body: String,
    /// The comment's `updated_at` timestamp.
    date: DateTime<FixedOffset>,
}

impl Comment {
    /// Build a comment, parsing an RFC3339 `updated_at` timestamp.
    ///
    /// # Errors
    ///
    /// Returns [`GiteaError::FailedCall`] if `updated_at` is not a parseable
    /// RFC3339 timestamp: a malformed comment payload aborts the API call.
    fn parse(body: String, updated_at: &str) -> Result<Self, GiteaError> {
        let date = DateTime::parse_from_rfc3339(updated_at).map_err(|e| {
            GiteaError::FailedCall(format!("unparseable comment timestamp {updated_at:?}: {e}"))
        })?;
        Ok(Self { body, date })
    }
}

impl PartialEq for Comment {
    fn eq(&self, other: &Self) -> bool {
        self.date == other.date
    }
}
impl Eq for Comment {}
impl PartialOrd for Comment {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Comment {
    fn cmp(&self, other: &Self) -> Ordering {
        self.date.cmp(&other.date)
    }
}

/// The raw JSON shape of a Gitea issue comment (the fields we consume).
#[derive(serde::Deserialize)]
struct RawComment {
    body: String,
    updated_at: String,
}

/// A client for managing a Gitea Pull Request via a comment-based workflow.
///
/// Built once per PR and reused; see the module doc for the comment protocol.
#[derive(Debug, Clone)]
pub struct Gitea {
    http: HttpClient,
    token: String,
    /// The local session user, used as a *fallback* identity when the token
    /// owner's login cannot be resolved (see [`Gitea::acting_user`]).
    session_user: String,
    /// The Gitea API root (`.../api/v1`) for endpoints not tied to the PR,
    /// such as the authenticated-user lookup (`.../api/v1/user`).
    api_base: String,
    /// The login of the Gitea account that owns the [`token`](Self::token),
    /// resolved lazily once via `GET /api/v1/user` and cached. Comments are
    /// attributed by Gitea to this account, so assign/approve markers must
    /// record *its* login rather than the local session user.
    resolved_user: OnceCell<String>,
    /// The review group this client operates on behalf of.
    group: String,
    /// The PR API URL (`.../pulls/<n>`).
    pr: String,
    /// The PR issue-comments API URL (`.../issues/<n>/comments`).
    prissues: String,
    /// The only origin the [`token`](Self::token) may be sent to. Every request
    /// URL is checked against this before the `Authorization` header is
    /// attached; a mismatch is [`GiteaError::UntrustedOrigin`].
    trusted_origin: Origin,
}

impl Gitea {
    /// Build a Gitea client for the PR at `giteaprapi` (a REST API URL).
    ///
    /// Defaults the group to `DEFAULT_GROUP`.
    ///
    /// # Errors
    ///
    /// Returns [`GiteaError::MissingToken`] if `config.gitea_token` is empty,
    /// [`GiteaError::UntrustedOrigin`] if `config.gitea_url` is not a usable
    /// `https` origin, or [`GiteaError::Http`] if the shared HTTP client cannot
    /// be built (e.g. a configured CA bundle cannot be read).
    pub fn new(config: &Config, giteaprapi: &str, group: Option<&str>) -> Result<Self, GiteaError> {
        if config.gitea_token.is_empty() {
            return Err(GiteaError::MissingToken);
        }
        let http = HttpClient::from_config(config)?;
        Self::with_client(
            http,
            config.gitea_token.clone(),
            config.session_user.clone(),
            giteaprapi,
            &config.gitea_url,
            group,
        )
    }

    /// Build a client from an already-constructed [`HttpClient`] and explicit
    /// credentials, bypassing [`Config`].
    ///
    /// The composition-root / test seam. The token is trusted as non-empty here;
    /// [`new`](Self::new) is the guarded entry. `trusted_gitea_url` is the origin
    /// the token may be sent to; requests to any other are refused.
    ///
    /// # Errors
    ///
    /// Returns [`GiteaError::UntrustedOrigin`] if `trusted_gitea_url` is not a
    /// usable `https` origin.
    pub fn with_client(
        http: HttpClient,
        token: String,
        user: String,
        giteaprapi: &str,
        trusted_gitea_url: &str,
        group: Option<&str>,
    ) -> Result<Self, GiteaError> {
        let trusted_origin = parse_trusted_origin(trusted_gitea_url)?;
        // `.../pulls/<n>` -> `.../issues/<n>/comments`.
        let prissues = match giteaprapi.rsplit_once("/pulls/") {
            Some((repo, number)) => format!("{repo}/issues/{number}/comments"),
            None => format!("{giteaprapi}/comments"),
        };
        let api_root = giteaprapi
            .split_once("/api/v1/")
            .map_or(giteaprapi, |(root, _)| root);
        let api_base = format!("{api_root}/api/v1");
        Ok(Self {
            http,
            token,
            session_user: user,
            api_base,
            resolved_user: OnceCell::new(),
            group: group.unwrap_or(DEFAULT_GROUP).to_string(),
            pr: giteaprapi.to_string(),
            prissues,
            trusted_origin,
        })
    }

    /// A private wrapper for a request to the Gitea API, returning the decoded
    /// JSON body (or [`serde_json::Value::Null`] for `204 No Content`).
    async fn request(
        &self,
        method: Method,
        url: &str,
        body: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, GiteaError> {
        let (status, bytes) = self.send(&method, url, body, "application/json").await?;
        if status == 204 {
            return Ok(serde_json::Value::Null);
        }
        serde_json::from_slice::<serde_json::Value>(&bytes)
            .map_err(|e| GiteaError::FailedCall(format!("{method} - {}: {e}", sanitize_url(url))))
    }

    /// The one path every Gitea request takes: the trusted-origin check, the
    /// token header, error sanitizing and the body cap. Returns the status and
    /// the raw body (empty for `204`).
    ///
    /// Folds every failure onto [`GiteaError::FailedCall`], surfacing an
    /// actionable hint at ERROR for a TLS certificate failure (detail at DEBUG)
    /// rather than a raw transport error.
    async fn send(
        &self,
        method: &Method,
        url: &str,
        body: Option<serde_json::Value>,
        accept: &str,
    ) -> Result<(u16, Vec<u8>), GiteaError> {
        let (status, _, bytes) = self.send_full(method, url, body, accept).await?;
        Ok((status, bytes))
    }

    /// A GET of `url` through [`send`](Self::send) with its body capped at
    /// `max` bytes, `None` when Gitea answers 404.
    async fn get_found(
        &self,
        url: &str,
        accept: &str,
        max: usize,
    ) -> Result<Option<Vec<u8>>, GiteaError> {
        let (status, _, bytes) = self
            .send_checked(&Method::GET, url, None, accept, Some(max))
            .await?;
        Ok((status != 404).then_some(bytes))
    }

    /// [`send`](Self::send), keeping the response headers.
    async fn send_full(
        &self,
        method: &Method,
        url: &str,
        body: Option<serde_json::Value>,
        accept: &str,
    ) -> Result<(u16, reqwest::header::HeaderMap, Vec<u8>), GiteaError> {
        self.send_checked(method, url, body, accept, None).await
    }

    /// [`send_full`](Self::send_full); with `found_max`, a 404 is a response,
    /// not an error, and the body is capped at that many bytes.
    async fn send_checked(
        &self,
        method: &Method,
        url: &str,
        body: Option<serde_json::Value>,
        accept: &str,
        found_max: Option<usize>,
    ) -> Result<(u16, reqwest::header::HeaderMap, Vec<u8>), GiteaError> {
        // Metadata (`gitea_pr_api`) is attacker-influenceable, so the token goes
        // only to the configured trusted origin; reqwest also strips
        // Authorization on a cross-origin redirect.
        if !is_trusted(url, &self.trusted_origin) {
            tracing::warn!(
                "Refusing to send Gitea token to untrusted URL {}",
                sanitize_url(url)
            );
            return Err(GiteaError::UntrustedOrigin(sanitize_url(url)));
        }
        tracing::debug!("Requesting {method} on {}", sanitize_url(url));
        let mut builder = self
            .http
            .inner()
            .request(method.clone(), url)
            .header("Authorization", format!("token {}", self.token))
            .header("Accept", accept);
        if let Some(json) = &body {
            builder = builder.json(json);
        }

        let response = match builder.send().await {
            Ok(r) => r,
            Err(e) => {
                // The sanitized URL is the only host context in the plain
                // message, reqwest's having been dropped.
                log_send_error("Gitea", host_of(url).as_deref(), e, |e| {
                    tracing::warn!("API call to Gitea {} failed: {e}", sanitize_url(url));
                });
                return Err(GiteaError::FailedCall(format!(
                    "{method} - {}",
                    sanitize_url(url)
                )));
            }
        };

        let status = response.status();
        if found_max.is_some() && status.as_u16() == 404 {
            return Ok((404, response.headers().clone(), Vec::new()));
        }
        if !status.is_success() {
            tracing::warn!(
                "API call to {} failed with status code: {status}",
                sanitize_url(url)
            );
            // Best-effort: surface a more specific message from the body.
            if let Ok(bytes) = read_body_capped(response, MAX_API_BODY).await
                && let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes)
                && let Some(msg) = v.get("message").and_then(serde_json::Value::as_str)
            {
                tracing::debug!("Gitea error message: {msg}");
            }
            return Err(GiteaError::FailedCall(format!(
                "{method} - {} returned status {}",
                sanitize_url(url),
                status.as_u16()
            )));
        }

        let headers = response.headers().clone();
        if status.as_u16() == 204 {
            return Ok((204, headers, Vec::new()));
        }
        let bytes = read_body_capped(response, found_max.unwrap_or(MAX_API_BODY))
            .await
            .map_err(|e| {
                let why = format!("{method} - {}: {e}", sanitize_url(url));
                match e {
                    HttpError::BodyTooLarge { .. } => GiteaError::TooLarge(why),
                    _ => GiteaError::FailedCall(why),
                }
            })?;
        Ok((status.as_u16(), headers, bytes.to_vec()))
    }

    /// The API URL of pull request `number` of `owner/repo` on this Gitea.
    fn repo_pull_url(&self, owner: &str, repo: &str, number: u64) -> String {
        format!("{}/repos/{owner}/{repo}/pulls/{number}", self.api_base)
    }

    /// The login of the account that owns the token (`GET .../api/v1/user`).
    async fn fetch_token_login(&self) -> Result<String, GiteaError> {
        let url = format!("{}/user", self.api_base);
        let data = self.request(Method::GET, &url, None).await?;
        data.get("login")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .ok_or_else(|| {
                GiteaError::FailedCall(format!("GET - {} named no login", sanitize_url(&url)))
            })
    }

    /// Resolve the acting user for a write operation.
    ///
    /// Returns `other` verbatim when supplied, else the token owner's login
    /// ([`resolved_user`](Self::resolved_user)): Gitea attributes comments to
    /// that account, so a marker must record *its* login, not the local session
    /// user's. A failed lookup falls back to
    /// [`session_user`](Self::session_user) and caches that too.
    async fn acting_user(&self, other: Option<&str>) -> String {
        if let Some(user) = other {
            return user.to_string();
        }
        self.resolved_user
            .get_or_init(|| async {
                self.fetch_token_login().await.unwrap_or_else(|_| {
                    tracing::warn!(
                        "Could not resolve the Gitea user from the token; \
                         falling back to session user {:?}",
                        self.session_user
                    );
                    self.session_user.clone()
                })
            })
            .await
            .clone()
    }

    /// Fetch and deserialise all comments on the pull request.
    async fn get_all_comments(&self) -> Result<Vec<Comment>, GiteaError> {
        let value = self.request(Method::GET, &self.prissues, None).await?;
        let raw: Vec<RawComment> = serde_json::from_value(value)
            .map_err(|e| GiteaError::FailedCall(format!("decoding comments: {e}")))?;
        raw.into_iter()
            .map(|c| Comment::parse(c.body, &c.updated_at))
            .collect()
    }

    /// Replay assign/unassign markers over `comments` (assumed chronologically
    /// sorted) and return the current assignee for `group`, or `None`.
    ///
    /// The last valid assignment or unassignment marker for the group wins; a
    /// marker for another group is ignored. Touches no HTTP.
    #[must_use]
    fn assignee_from_comments(&self, comments: &[Comment], group: &str) -> Option<String> {
        let mut assignee: Option<String> = None;
        for c in comments {
            if let Some(m) = ASSIGN_RE.captures(&c.body) {
                if &m["group"] == group {
                    assignee = Some(m["user"].to_string());
                }
            } else if let Some(m) = UNASSIGN_RE.captures(&c.body)
                && &m["group"] == group
            {
                assignee = None;
            }
        }
        assignee
    }

    /// Fetch the PR comments once and return them chronologically sorted.
    ///
    /// The single snapshot a write operation derives *all* of its state from, so
    /// one op issues one comments GET.
    async fn load_sorted_comments(&self) -> Result<Vec<Comment>, GiteaError> {
        let mut comments = self.get_all_comments().await?;
        comments.sort();
        Ok(comments)
    }

    /// Return the current assignee for this PR's group, or `None`.
    ///
    /// Reloads the comments and replays the assign/unassign markers.
    ///
    /// # Errors
    ///
    /// Returns [`GiteaError::FailedCall`] if the comments cannot be fetched.
    pub async fn assignee(&self) -> Result<Option<String>, GiteaError> {
        let comments = self.load_sorted_comments().await?;
        Ok(self.assignee_from_comments(&comments, &self.group))
    }

    /// Who holds this PR's group review and who is acting: the token owner's
    /// login and the replay of the group's markers.
    ///
    /// # Errors
    ///
    /// [`GiteaError::FailedCall`] if the token owner or the comments cannot be
    /// read; unlike the writes, the session user never stands in.
    pub async fn hold(&self) -> Result<PullHold, GiteaError> {
        let user = self.fetch_token_login().await?;
        let comments = self.load_sorted_comments().await?;
        Ok(PullHold {
            group: self.group.clone(),
            holder: self.assignee_from_comments(&comments, &self.group),
            user,
        })
    }

    /// Derive the assignment state for `check_user` from an already-fetched
    /// comment snapshot (pure; no I/O).
    fn assign_state(&self, comments: &[Comment], check_user: &str) -> Assignment {
        match self.assignee_from_comments(comments, &self.group) {
            None => Assignment::Unassigned,
            Some(a) if a == check_user => Assignment::AssignedUser,
            Some(_) => Assignment::AssignedOther,
        }
    }

    /// Whether the group is listed in the PR's `requested_reviewers`. Gitea
    /// keeps it there after the group's verdict, so this cannot tell a
    /// decided review from an owed one.
    fn has_review(&self, pr: &serde_json::Value) -> bool {
        let wanted = format!("{}-review", self.group);
        pr.get("requested_reviewers")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|revs| {
                revs.iter().any(|d| {
                    d.get("login").and_then(serde_json::Value::as_str) == Some(wanted.as_str())
                })
            })
    }

    /// Whether the group's review is decided *and still stands*, derived from an
    /// already-fetched comment snapshot and, when given, the PR as read.
    ///
    /// The history is append-only, so a review re-requested after a rebuild
    /// supersedes a stale decision comment: "done" needs both a decision marker
    /// and the group's review gate not owed. A verdict a push made stale is
    /// owed again. The gate is read lazily, so no decision means no fetch.
    ///
    /// # Errors
    ///
    /// [`GiteaError::UnknownReview`] when the reviews cannot be read as a gate,
    /// or the group is listed as requested yet has no review.
    async fn is_done_from(
        &self,
        comments: &[Comment],
        pr: Option<serde_json::Value>,
    ) -> Result<bool, GiteaError> {
        if !decision_present(comments, &self.group) {
            return Ok(false);
        }
        let (pr, reviews) = match pr {
            Some(pr) => (pr, self.all_reviews().await?),
            None => tokio::try_join!(
                self.request(Method::GET, &self.pr, None),
                self.all_reviews()
            )?,
        };
        let head = head_sha(&pr, &self.pr)?;
        let login = format!("{}-review", self.group);
        match pull_gate(&reviews, &login, &head, pr_closed(&pr)) {
            PullReviewGate::Known(g) => Ok(g.verdict != PullVerdict::Owed && !g.stale),
            PullReviewGate::None if self.has_review(&pr) => Err(GiteaError::UnknownReview(
                "the group is listed as a requested reviewer but has no review".to_owned(),
            )),
            // No review of the group at all: nothing re-requested the decision.
            PullReviewGate::None => Ok(true),
            PullReviewGate::Unknown(why) => Err(GiteaError::UnknownReview(sanitize_external(
                &why,
                Some(MAX_REASON_LEN),
            ))),
        }
    }

    /// The checks a decision (approve or reject) needs, without posting
    /// anything: the PR is assigned to the acting user and not already decided.
    /// Returns the acting user.
    async fn require_open(&self, other: Option<&str>) -> Result<String, GiteaError> {
        let a_user = self.acting_user(other).await;
        let comments = self.load_sorted_comments().await?;
        let state = self.assign_state(&comments, &a_user);
        if state != Assignment::AssignedUser {
            return Err(GiteaError::AssignInvalid {
                state,
                user: a_user,
            });
        }
        if self.is_done_from(&comments, None).await? {
            return Err(GiteaError::NoReview(
                "PR was already approved/rejected".to_string(),
            ));
        }
        Ok(a_user)
    }

    /// Whether [`approve`](Self::approve) or [`reject`](Self::reject) would
    /// pass their own checks right now. Read-only, so a caller can refuse
    /// before it publishes anything on the strength of the decision.
    ///
    /// # Errors
    ///
    /// The same as [`approve`](Self::approve), minus the post.
    pub async fn check_decidable(&self, other: Option<&str>) -> Result<(), GiteaError> {
        self.require_open(other).await.map(|_| ())
    }

    /// Approve the PR by posting an LGTM comment.
    ///
    /// # Errors
    ///
    /// [`GiteaError::AssignInvalid`] if the PR is not assigned to the acting
    /// user; [`GiteaError::NoReview`] if it was already approved/rejected;
    /// [`GiteaError::UnknownReview`] if the group's reviews cannot tell.
    pub async fn approve(&self, other: Option<&str>) -> Result<(), GiteaError> {
        self.approve_checked(other, None).await
    }

    /// [`approve`](Self::approve), but only if the PR head is still `head`:
    /// it is fetched again right before the LGTM, so a push that landed after
    /// the caller looked is not approved unseen.
    ///
    /// # Errors
    ///
    /// Those of [`approve`](Self::approve), and [`GiteaError::HeadMoved`] if the
    /// head is not `head` any more.
    pub async fn approve_if_head(&self, other: Option<&str>, head: &str) -> Result<(), GiteaError> {
        self.approve_checked(other, Some(head)).await
    }

    async fn approve_checked(
        &self,
        other: Option<&str>,
        head: Option<&str>,
    ) -> Result<(), GiteaError> {
        let a_user = self.require_open(other).await?;
        if let Some(expected) = head {
            let actual = self.get_hash().await?;
            if actual != expected {
                return Err(GiteaError::HeadMoved {
                    expected: expected.to_owned(),
                    actual,
                });
            }
        }
        tracing::info!("Approving PR as {a_user} for group {}", self.group);
        let msg = format!("{}{APPROVE_KEYWORD}", decision_prefix(&self.group));
        self.request(Method::POST, &self.prissues, Some(json!({ "body": msg })))
            .await?;
        Ok(())
    }

    /// Reject the PR by posting a decline comment.
    ///
    /// `reason` and `message` are appended on their own lines when non-empty.
    ///
    /// # Errors
    ///
    /// [`GiteaError::AssignInvalid`] if the PR is not assigned to the acting
    /// user; [`GiteaError::NoReview`] if it was already approved/rejected;
    /// [`GiteaError::UnknownReview`] if the group's reviews cannot tell;
    /// [`GiteaError::DecisionText`] if `reason` or `message` reads as a decision
    /// (nothing is sent).
    pub async fn reject(
        &self,
        reason: &str,
        other: Option<&str>,
        message: &str,
    ) -> Result<(), GiteaError> {
        self.refuse_decision_text(reason)?;
        self.refuse_decision_text(message)?;
        let a_user = self.require_open(other).await?;
        tracing::info!("Rejecting PR as {a_user} for group {}", self.group);
        let mut msg = format!("{}{DECLINE_KEYWORD}", decision_prefix(&self.group));
        if !reason.is_empty() {
            msg.push_str(&format!("\nReason: {reason}"));
        }
        if !message.is_empty() {
            msg.push_str(&format!("\n{message}"));
        }
        self.request(Method::POST, &self.prissues, Some(json!({ "body": msg })))
            .await?;
        Ok(())
    }

    /// Assign the PR to a user by posting an assignment marker comment.
    ///
    /// `force` skips the "review requested" and "already assigned" guards (e.g.
    /// to re-assign a PR held by a different user); an approved/rejected PR is
    /// still refused.
    ///
    /// # Errors
    ///
    /// [`GiteaError::NoReview`] if no review is requested (and not `force`), or
    /// the PR was already decided; [`GiteaError::UnknownReview`] if the
    /// group's reviews cannot tell; [`GiteaError::AssignInvalid`] if the PR is
    /// not unassigned (and not `force`); [`GiteaError::InvalidLogin`] if `other`
    /// is not a login.
    pub async fn assign(&self, other: Option<&str>, force: bool) -> Result<(), GiteaError> {
        check_login_override(other)?;
        let a_user = self.acting_user(other).await;
        let pr = if force {
            None
        } else {
            let pr = self.request(Method::GET, &self.pr, None).await?;
            if !self.has_review(&pr) {
                return Err(GiteaError::NoReview(format!(
                    "There is no review for {}-review",
                    self.group
                )));
            }
            Some(pr)
        };
        let comments = self.load_sorted_comments().await?;
        if self.is_done_from(&comments, pr).await? {
            return Err(GiteaError::NoReview(
                "PR was already approved/rejected".to_string(),
            ));
        }
        if !force {
            let state = self.assign_state(&comments, &a_user);
            if state != Assignment::Unassigned {
                return Err(GiteaError::AssignInvalid {
                    state,
                    user: a_user.to_string(),
                });
            }
        }
        tracing::info!("Assigning PR to {a_user} for group {}", self.group);
        let msg = assign_marker(&a_user, &self.group);
        self.request(Method::POST, &self.prissues, Some(json!({ "body": msg })))
            .await?;
        Ok(())
    }

    /// Unassign a user from the PR by posting an unassignment marker comment.
    ///
    /// # Errors
    ///
    /// [`GiteaError::AssignInvalid`] if the PR is not assigned to the user;
    /// [`GiteaError::InvalidLogin`] if `other` is not a login.
    pub async fn unassign(&self, other: Option<&str>) -> Result<(), GiteaError> {
        check_login_override(other)?;
        let a_user = self.acting_user(other).await;
        let comments = self.load_sorted_comments().await?;
        let state = self.assign_state(&comments, &a_user);
        if state != Assignment::AssignedUser {
            return Err(GiteaError::AssignInvalid {
                state,
                user: a_user.to_string(),
            });
        }
        tracing::info!("Unassigning user {a_user} for group {}", self.group);
        let msg = unassign_marker(&a_user, &self.group);
        self.request(Method::POST, &self.prissues, Some(json!({ "body": msg })))
            .await?;
        Ok(())
    }

    /// Refuse `text` that could be read as a decision for the group, so free
    /// text cannot record one past the checks `approve` / `reject` make.
    ///
    /// # Errors
    ///
    /// [`GiteaError::DecisionText`] if it reads as a decision.
    pub fn refuse_decision_text(&self, text: &str) -> Result<(), GiteaError> {
        if reads_as_decision(text, &self.group) {
            return Err(GiteaError::DecisionText {
                group: self.group.clone(),
            });
        }
        Ok(())
    }

    /// Post a generic comment to the pull request.
    ///
    /// # Errors
    ///
    /// [`GiteaError::DecisionText`] if `body` reads as a decision for the group
    /// (nothing is sent); [`GiteaError::FailedCall`] if the API call fails.
    pub async fn comment(&self, body: &str) -> Result<(), GiteaError> {
        self.refuse_decision_text(body)?;
        tracing::info!("Posting a comment to Gitea PR");
        self.request(Method::POST, &self.prissues, Some(json!({ "body": body })))
            .await?;
        Ok(())
    }

    /// Fetch the PR's diff as text (`GET <pr>.diff`).
    ///
    /// # Errors
    ///
    /// [`GiteaError::FailedCall`] if the API call fails.
    pub async fn pr_diff(&self) -> Result<String, GiteaError> {
        let url = format!("{}.diff", self.pr);
        let (_, bytes) = self.send(&Method::GET, &url, None, "text/plain").await?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Return the PR's HEAD commit SHA: 40 (SHA-1) or 64 (SHA-256) lowercase
    /// hex characters, the one spelling git prints.
    ///
    /// # Errors
    ///
    /// [`GiteaError::FailedCall`] if the API call fails, and
    /// [`GiteaError::BadHead`] if the `head.sha` field is missing or not such
    /// a SHA; the error never quotes the field.
    pub async fn get_hash(&self) -> Result<String, GiteaError> {
        let data = self.request(Method::GET, &self.pr, None).await?;
        head_sha(&data, &self.pr)
    }

    /// The PR's description, empty when it has none.
    async fn pr_body(&self) -> Result<String, GiteaError> {
        let data = self.request(Method::GET, &self.pr, None).await?;
        Ok(data
            .get("body")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned())
    }
}

/// Who holds a PR's group review, beside the user acting on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullHold {
    /// The review group.
    pub group: String,
    /// The acting user: the token owner's login.
    pub user: String,
    /// The login the group's last assign marker names; `None` when unassigned.
    pub holder: Option<String>,
}

/// The group's verdict by Gitea's `ReviewStateType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullVerdict {
    /// `REQUEST_REVIEW`, or only a `COMMENT`: the group's verdict is owed.
    Owed,
    /// `APPROVED`.
    Approved,
    /// `REQUEST_CHANGES`.
    ChangesRequested,
}

/// The group's review gate on a pull request, when it could be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullGate {
    /// The verdict of the group's latest review that carries one.
    pub verdict: PullVerdict,
    /// A push followed a submitted verdict (never set on [`PullVerdict::Owed`]).
    pub stale: bool,
    /// The pull request was closed with the verdict still owed.
    pub closed: bool,
    /// When the review got that state, as Gitea wrote it.
    pub since: Option<String>,
}

/// The group's review gate, or why it is not known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PullReviewGate {
    /// The group has no review on the pull request.
    None,
    /// The gate, read.
    Known(PullGate),
    /// The reviews could be fetched but not read as a gate: the reason.
    Unknown(String),
}

/// A pull request's review state for the client's group, read without
/// changing anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullState {
    /// The review group read for (`qam-sle` unless the client names another).
    pub group: String,
    /// The holder by the assign markers, replayed as `assign` replays them.
    pub owner: Option<String>,
    /// The group's review gate.
    pub gate: PullReviewGate,
    /// When the pull request was created; `None` when Gitea sent no time.
    pub created: Option<String>,
    /// The pull request's base branch (`base.ref`); `None` when absent.
    pub base: Option<String>,
    /// The pull request head.
    pub head: String,
}

/// One entry of `GET .../pulls/<n>/reviews` (the fields read here). Every
/// field is optional so that one Gitea did not send reads as unknown.
#[derive(Debug, Clone, serde::Deserialize)]
pub(crate) struct RawReview {
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    dismissed: Option<bool>,
    #[serde(default)]
    stale: Option<bool>,
    #[serde(default)]
    commit_id: Option<String>,
    #[serde(default)]
    submitted_at: Option<String>,
    #[serde(default)]
    updated_at: Option<String>,
    #[serde(default)]
    user: Option<RawUser>,
    #[serde(default)]
    team: Option<serde::de::IgnoredAny>,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub(crate) struct RawUser {
    #[serde(default)]
    login: Option<String>,
}

impl RawReview {
    fn login(&self) -> Option<&str> {
        self.user
            .as_ref()
            .and_then(|u| u.login.as_deref())
            .filter(|l| !l.is_empty())
    }
}

/// Characters of a gate's reason kept in [`GiteaError::UnknownReview`]: it
/// can quote a review state Gitea sent.
const MAX_REASON_LEN: usize = 200;

/// Review pages read before giving up, so a runaway listing stays bounded.
const MAX_REVIEW_PAGES: u32 = 20;

/// The gate from the group's reviews, the pull request's head and whether it
/// is closed (`None`: Gitea sent no state, or one other than open/closed).
/// Pure.
///
/// The latest review that carries a verdict decides: a later `COMMENT` or a
/// `PENDING` draft does not. A `COMMENT` with no verdict anywhere leaves the
/// verdict owed, since Gitea clears the request when any review is
/// submitted. A review whose reviewer, state, `dismissed` or `stale` the
/// verdict depends on cannot be read makes the gate unknown rather than a
/// guess.
fn pull_gate(
    reviews: &[RawReview],
    login: &str,
    head: &str,
    closed: Option<bool>,
) -> PullReviewGate {
    let mut ordered: Vec<(i64, &RawReview)> = Vec::with_capacity(reviews.len());
    for r in reviews {
        let Some(id) = r.id else {
            return PullReviewGate::Unknown("a review has no id to order it by".to_owned());
        };
        ordered.push((id, r));
    }
    ordered.sort_by_key(|(id, _)| std::cmp::Reverse(*id));
    // A comment carries no verdict, yet submitting it cleared the request.
    let mut comment: Option<&RawReview> = None;
    for (id, review) in ordered {
        let Some(reviewer) = review.login() else {
            // A team request has no user and is never the group's (a user).
            if review.team.is_some() {
                continue;
            }
            return PullReviewGate::Unknown(format!("review {id} carries no readable reviewer"));
        };
        if reviewer != login {
            continue;
        }
        let verdict = match review.state.as_deref() {
            Some("PENDING") => continue,
            Some("COMMENT") => {
                comment = comment.or(Some(review));
                continue;
            }
            Some("REQUEST_REVIEW") => PullVerdict::Owed,
            Some("APPROVED") => PullVerdict::Approved,
            Some("REQUEST_CHANGES") => PullVerdict::ChangesRequested,
            Some(other) => {
                return PullReviewGate::Unknown(format!(
                    "review {id} has the unknown state {other:?}"
                ));
            }
            None => return PullReviewGate::Unknown(format!("review {id} has no state")),
        };
        match review.dismissed {
            Some(true) => continue,
            Some(false) => {}
            None => {
                return PullReviewGate::Unknown(format!("review {id} has no `dismissed` field"));
            }
        }
        let stale = if verdict == PullVerdict::Owed {
            false
        } else {
            let Some(flag) = review.stale else {
                return PullReviewGate::Unknown(format!("review {id} has no `stale` field"));
            };
            // `head` is validated, so a malformed `commit_id` reads as stale.
            flag || review
                .commit_id
                .as_deref()
                .is_some_and(|c| !c.is_empty() && c != head)
        };
        return gate_of(verdict, stale, closed, review);
    }
    match comment {
        Some(review) => gate_of(PullVerdict::Owed, false, closed, review),
        None => PullReviewGate::None,
    }
}

/// The gate for `verdict` read from `review`; closed applies to an owed one.
fn gate_of(
    verdict: PullVerdict,
    stale: bool,
    closed: Option<bool>,
    review: &RawReview,
) -> PullReviewGate {
    let closed = if verdict == PullVerdict::Owed {
        let Some(closed) = closed else {
            return PullReviewGate::Unknown(
                "the pull request has no open or closed state".to_owned(),
            );
        };
        closed
    } else {
        false
    };
    PullReviewGate::Known(PullGate {
        verdict,
        stale,
        closed,
        since: review
            .submitted_at
            .clone()
            .or_else(|| review.updated_at.clone())
            .filter(|s| !s.is_empty()),
    })
}

/// Whether `sha` is a commit id: 40 (SHA-1) or 64 (SHA-256) lowercase hex
/// characters, the one spelling git prints.
#[must_use]
pub fn is_commit_id(sha: &str) -> bool {
    // Uppercase is refused: the head is compared as a string, so a second
    // spelling of one commit would never match the first.
    matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The `head.sha` of the pull request `pr` read from `pr_url`, when it is a
/// commit id ([`is_commit_id`]).
///
/// # Errors
///
/// [`GiteaError::BadHead`] naming the sanitised `pr_url` when the field is
/// missing or not a commit id; the error never quotes the field.
fn head_sha(pr: &serde_json::Value, pr_url: &str) -> Result<String, GiteaError> {
    let sha = pr
        .get("head")
        .and_then(|h| h.get("sha"))
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            GiteaError::BadHead(format!("{} - missing head.sha", sanitize_url(pr_url)))
        })?;
    if is_commit_id(sha) {
        Ok(sha.to_owned())
    } else {
        Err(GiteaError::BadHead(format!(
            "{} - malformed head.sha",
            sanitize_url(pr_url)
        )))
    }
}

/// Whether the pull request is closed (`None`: Gitea sent no state, or one
/// other than open/closed).
fn pr_closed(pr: &serde_json::Value) -> Option<bool> {
    pr.get("state")
        .and_then(serde_json::Value::as_str)
        .and_then(|s| match s {
            "open" => Some(false),
            "closed" => Some(true),
            _ => None,
        })
}

fn json_str(value: &serde_json::Value, path: &[&str]) -> Option<String> {
    path.iter()
        .try_fold(value, |v, key| v.get(key))
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

impl Gitea {
    /// Every review on the pull request, page by page until an empty page.
    async fn all_reviews(&self) -> Result<Vec<RawReview>, GiteaError> {
        let mut out = Vec::new();
        for page in 1..=MAX_REVIEW_PAGES {
            let url = format!("{}/reviews?page={page}", self.pr);
            let value = self.request(Method::GET, &url, None).await?;
            let batch: Vec<RawReview> = serde_json::from_value(value)
                .map_err(|e| GiteaError::FailedCall(format!("decoding reviews: {e}")))?;
            if batch.is_empty() {
                return Ok(out);
            }
            out.extend(batch);
        }
        Err(GiteaError::FailedCall(format!(
            "more than {MAX_REVIEW_PAGES} pages of reviews on {}",
            sanitize_url(&self.pr)
        )))
    }

    /// Read the pull request, its reviews and its comments, and derive the
    /// group's holder and review gate. Only GETs; nothing is posted.
    ///
    /// # Errors
    ///
    /// [`GiteaError::FailedCall`] when a read fails, [`GiteaError::BadHead`]
    /// when the head is refused as [`get_hash`](Self::get_hash) refuses it,
    /// and [`GiteaError::UntrustedOrigin`] for a pull request off the trusted
    /// origin.
    pub async fn pull_state(&self) -> Result<PullState, GiteaError> {
        let (pr, reviews, comments) = tokio::try_join!(
            self.request(Method::GET, &self.pr, None),
            self.all_reviews(),
            self.load_sorted_comments(),
        )?;
        let head = head_sha(&pr, &self.pr)?;
        let login = format!("{}-review", self.group);
        Ok(PullState {
            group: self.group.clone(),
            owner: self.assignee_from_comments(&comments, &self.group),
            gate: pull_gate(&reviews, &login, &head, pr_closed(&pr)),
            created: json_str(&pr, &["created_at"]),
            base: json_str(&pr, &["base", "ref"]),
            head,
        })
    }
}

/// Open pull requests a listing page holds per request.
pub const PULLS_PER_PAGE: u32 = 50;

/// One open pull request as the repository listing names it (the fields read
/// here).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenPull {
    /// The pull request number.
    pub number: u64,
    /// Whether it is a draft; `None` when Gitea sent no `draft`.
    pub draft: Option<bool>,
    /// The users whose review it requests. Gitea keeps a reviewer here after
    /// the review, so this is not "review owed".
    pub requested: Vec<String>,
}

/// One page of `GET .../repos/<owner>/<repo>/pulls?state=open`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullPage {
    /// The page's pull requests.
    pub pulls: Vec<OpenPull>,
    /// Entries that could not be read as an open pull request: the reason.
    pub unreadable: Vec<String>,
    /// Whether the `Link` header names a next page; `None` without a `Link`
    /// header.
    pub next: Option<bool>,
    /// The `X-Total-Count` header, when sent.
    pub total: Option<u64>,
}

#[derive(serde::Deserialize)]
struct RawPull {
    #[serde(default)]
    number: Option<u64>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    draft: Option<bool>,
    #[serde(default)]
    requested_reviewers: Option<Vec<RawUser>>,
}

/// One listing page, from its headers and body. Pure.
fn pull_page(headers: &reqwest::header::HeaderMap, body: &[u8]) -> Result<PullPage, GiteaError> {
    let raw: Vec<serde_json::Value> = serde_json::from_slice(body)
        .map_err(|e| GiteaError::FailedCall(format!("decoding pull requests: {e}")))?;
    let mut pulls = Vec::new();
    let mut unreadable = Vec::new();
    for (i, value) in raw.into_iter().enumerate() {
        let entry: RawPull = match serde_json::from_value(value) {
            Ok(entry) => entry,
            Err(e) => {
                unreadable.push(format!("entry {i}: {e}"));
                continue;
            }
        };
        let Some(number) = entry.number else {
            unreadable.push(format!("entry {i} has no number"));
            continue;
        };
        match entry.state.as_deref() {
            Some("open") => {}
            Some(_) => continue,
            None => {
                unreadable.push(format!("pull request {number} has no state"));
                continue;
            }
        }
        let Some(reviewers) = entry.requested_reviewers else {
            unreadable.push(format!(
                "pull request {number} names no requested_reviewers"
            ));
            continue;
        };
        let Some(requested) = reviewers
            .into_iter()
            .map(|u| u.login.filter(|l| !l.is_empty()))
            .collect::<Option<Vec<String>>>()
        else {
            unreadable.push(format!(
                "pull request {number} requests a reviewer without a login"
            ));
            continue;
        };
        pulls.push(OpenPull {
            number,
            draft: entry.draft,
            requested,
        });
    }
    let link = headers
        .get(reqwest::header::LINK)
        .and_then(|v| v.to_str().ok());
    let total = headers
        .get("x-total-count")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse().ok());
    Ok(PullPage {
        pulls,
        unreadable,
        next: link.map(|l| l.split(',').any(|part| part.contains("rel=\"next\""))),
        total,
    })
}

/// Page `page` of the open pull requests of `repo` (`owner/name`), oldest
/// first, sent only to the trusted `gitea_url` origin. The next page is asked
/// for by number, never by the URL a `Link` header names. Oldest first, a pull
/// request opened while the pages are read is appended after them instead of
/// shifting every page by one.
///
/// # Errors
///
/// [`GiteaError::MissingToken`] for an empty token, [`GiteaError::UntrustedOrigin`]
/// for an unusable `gitea_url`, and [`GiteaError::FailedCall`] when the read
/// fails or the body is not a list.
pub async fn open_pulls_page(
    http: HttpClient,
    token: &str,
    gitea_url: &str,
    repo: &str,
    page: u32,
) -> Result<PullPage, GiteaError> {
    if token.is_empty() {
        return Err(GiteaError::MissingToken);
    }
    let pulls_api = format!(
        "{}/api/v1/repos/{repo}/pulls",
        gitea_url.trim_end_matches('/')
    );
    let client = Gitea::with_client(
        http,
        token.to_owned(),
        String::new(),
        &pulls_api,
        gitea_url,
        None,
    )?;
    let url = format!("{pulls_api}?state=open&sort=oldest&limit={PULLS_PER_PAGE}&page={page}");
    let (_, headers, body) = client
        .send_full(&Method::GET, &url, None, "application/json")
        .await?;
    pull_page(&headers, &body)
}

/// The login of the Gitea account that owns `token`, which is the name its
/// assignment markers record: one `GET <gitea_url>/api/v1/user`, sent only to
/// the trusted `gitea_url` origin.
///
/// # Errors
///
/// [`GiteaError::MissingToken`] for an empty token (nothing is sent),
/// [`GiteaError::UntrustedOrigin`] for an unusable `gitea_url`, and
/// [`GiteaError::FailedCall`] when the lookup fails or names no login.
pub async fn token_login(
    http: HttpClient,
    token: &str,
    gitea_url: &str,
) -> Result<String, GiteaError> {
    if token.is_empty() {
        return Err(GiteaError::MissingToken);
    }
    let user_api = format!("{}/api/v1/user", gitea_url.trim_end_matches('/'));
    // Names no PR, so it never leaves this function: only the lookup runs.
    let account = Gitea::with_client(
        http,
        token.to_owned(),
        String::new(),
        &user_api,
        gitea_url,
        None,
    )?;
    account.fetch_token_login().await
}

/// The bytes of `path` at `reference` in `repo` (`owner/repo`) on
/// `gitea_url`, `None` when Gitea answers 404: one raw-file `GET`, sent only
/// to the trusted `gitea_url` origin. `repo` and `path` go into the URL as
/// they come: pass a validated `owner/repo` and a constant path.
///
/// # Errors
///
/// [`GiteaError::MissingToken`] for an empty token (nothing is sent),
/// [`GiteaError::UntrustedOrigin`] for an unusable `gitea_url`, and
/// [`GiteaError::FailedCall`] or [`GiteaError::TooLarge`] when the read fails.
pub async fn repo_file(
    http: HttpClient,
    token: &str,
    gitea_url: &str,
    repo: &str,
    reference: &str,
    path: &str,
) -> Result<Option<Vec<u8>>, GiteaError> {
    if token.is_empty() {
        return Err(GiteaError::MissingToken);
    }
    let repo_api = format!("{}/api/v1/repos/{repo}", gitea_url.trim_end_matches('/'));
    let client = Gitea::with_client(
        http,
        token.to_owned(),
        String::new(),
        &repo_api,
        gitea_url,
        None,
    )?;
    let mut url = reqwest::Url::parse(&format!("{repo_api}/raw/{path}"))
        .map_err(|e| GiteaError::FailedCall(format!("{}: {e}", sanitize_url(&repo_api))))?;
    url.query_pairs_mut().append_pair("ref", reference);
    client.get_found(url.as_str(), "*/*", MAX_API_BODY).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::VerifyPolicy;

    /// A credential-bearing PR URL never reaches either refusal: the request
    /// path refuses it before any read, so this is the only place to pin it.
    /// Mutation caught: naming the raw `pr_url` in either error.
    #[test]
    fn head_sha_refusals_mask_userinfo_in_the_pr_url() {
        let url = "https://user:hunter2@gitea.example.com/api/v1/repos/o/r/pulls/1";
        for (pr, why) in [
            (serde_json::json!({"head": {}}), "missing"),
            (serde_json::json!({"head": {"sha": "abc"}}), "malformed"),
        ] {
            let err = head_sha(&pr, url).unwrap_err();
            let GiteaError::BadHead(m) = &err else {
                panic!("{err:?}");
            };
            assert!(!m.contains("hunter2"), "{m}");
            assert!(m.contains("gitea.example.com"), "{m}");
            assert!(m.ends_with(&format!("{why} head.sha")), "{m}");
        }
    }

    fn dummy() -> Gitea {
        let http = HttpClient::new(VerifyPolicy::Default(true)).unwrap();
        Gitea::with_client(
            http,
            "tok".to_string(),
            "testuser".to_string(),
            "https://gitea.example.com/api/v1/repos/owner/repo/pulls/1",
            "https://gitea.example.com",
            None,
        )
        .unwrap()
    }

    fn comment(body: &str, date: &str) -> Comment {
        Comment::parse(body.to_string(), date).unwrap()
    }

    // --- Comment ordering / equality ---

    #[test]
    fn comment_orders_and_equals_by_date() {
        let c1 = comment("first", "2024-01-01T00:00:00+00:00");
        let c2 = comment("second", "2024-01-02T00:00:00+00:00");
        assert!(c1 < c2);
        assert!(c2 > c1);
        let a = comment("a", "2024-01-01T00:00:00+00:00");
        let b = comment("b", "2024-01-01T00:00:00+00:00");
        assert_eq!(a, b);
    }

    #[test]
    fn comments_sort_chronologically() {
        let mut cs = [
            comment("first", "2024-01-03T00:00:00+00:00"),
            comment("second", "2024-01-01T00:00:00+00:00"),
            comment("third", "2024-01-02T00:00:00+00:00"),
        ];
        cs.sort();
        assert_eq!(cs[0].body, "second");
        assert_eq!(cs[1].body, "third");
        assert_eq!(cs[2].body, "first");
    }

    #[test]
    fn comment_parse_rejects_bad_timestamp() {
        let err = Comment::parse("b".to_string(), "not-a-date").unwrap_err();
        assert!(matches!(err, GiteaError::FailedCall(_)));
    }

    // --- assignee_from_comments state machine ---

    #[test]
    fn parser_last_marker_wins() {
        let g = dummy();
        let comments = [
            comment(
                &assign_marker("alice", "qam-sle"),
                "2024-01-01T00:00:00+00:00",
            ),
            comment(
                &assign_marker("bob", "qam-sle"),
                "2024-01-02T00:00:00+00:00",
            ),
        ];
        assert_eq!(
            g.assignee_from_comments(&comments, "qam-sle"),
            Some("bob".to_string())
        );
    }

    #[test]
    fn parser_unassign_clears() {
        let g = dummy();
        let comments = [
            comment(
                &assign_marker("alice", "qam-sle"),
                "2024-01-01T00:00:00+00:00",
            ),
            comment(
                &unassign_marker("alice", "qam-sle"),
                "2024-01-02T00:00:00+00:00",
            ),
        ];
        assert_eq!(g.assignee_from_comments(&comments, "qam-sle"), None);
    }

    #[test]
    fn parser_is_group_scoped() {
        let g = dummy();
        let comments = [comment(
            &assign_marker("bob", "qam-openqa"),
            "2024-01-01T00:00:00+00:00",
        )];
        assert_eq!(g.assignee_from_comments(&comments, "qam-sle"), None);
        assert_eq!(
            g.assignee_from_comments(&comments, "qam-openqa"),
            Some("bob".to_string())
        );
    }

    // --- decision_present golden decision vectors ---

    #[test]
    fn decision_present_matches_all_decision_forms() {
        for body in [
            "@qam-sle-review: LGTM",
            "@qam-sle-review: approve",
            "@qam-sle-review: approved",
            "@qam-sle-review: decline",
            "@qam-sle-review: declined",
        ] {
            let comments = [comment(body, "2024-01-01T00:00:00+00:00")];
            assert!(decision_present(&comments, "qam-sle"), "{body}");
        }
    }

    #[test]
    fn decision_present_false_without_decision() {
        // A mid-line mention is not a start-anchored decision.
        assert!(!decision_present(&[], "qam-sle"));
        let plain = [comment("just a comment", "2024-01-01T00:00:00+00:00")];
        assert!(!decision_present(&plain, "qam-sle"));
        let midline = [comment(
            "ping @qam-sle-review: LGTM",
            "2024-01-01T00:00:00+00:00",
        )];
        assert!(!decision_present(&midline, "qam-sle"));
    }

    #[test]
    fn decision_present_is_group_scoped() {
        let comments = [comment(
            "@qam-openqa-review: LGTM",
            "2024-01-01T00:00:00+00:00",
        )];
        assert!(!decision_present(&comments, "qam-sle"));
        assert!(decision_present(&comments, "qam-openqa"));
    }

    /// What `approve` / `reject` post is what `decision_present` reads and
    /// what the free-text refusal catches, so the three cannot drift apart.
    #[test]
    fn the_posted_decisions_are_read_and_refused() {
        for keyword in [APPROVE_KEYWORD, DECLINE_KEYWORD] {
            let body = format!("{}{keyword}", decision_prefix("qam-sle"));
            let comments = [comment(&body, "2024-01-01T00:00:00+00:00")];
            assert!(decision_present(&comments, "qam-sle"), "{body}");
            assert!(reads_as_decision(&body, "qam-sle"), "{body}");
            assert!(!reads_as_decision(&body, "qam-openqa"), "{body}");
        }
    }

    /// The group is matched literally, not as a pattern.
    #[test]
    fn a_group_with_a_regex_metacharacter_is_matched_literally() {
        assert!(reads_as_decision("@qam.sle-review: LGTM", "qam.sle"));
        assert!(!reads_as_decision("@qamxsle-review: LGTM", "qam.sle"));
    }

    #[test]
    fn assign_state_classifies_from_snapshot() {
        let g = dummy();
        let assigned = [comment(
            &assign_marker("testuser", "qam-sle"),
            "2024-01-01T00:00:00+00:00",
        )];
        assert_eq!(
            g.assign_state(&assigned, "testuser"),
            Assignment::AssignedUser
        );
        assert_eq!(
            g.assign_state(&assigned, "someoneelse"),
            Assignment::AssignedOther
        );
        assert_eq!(g.assign_state(&[], "testuser"), Assignment::Unassigned);
    }

    #[test]
    fn default_group_and_url_derivation() {
        let g = dummy();
        assert_eq!(g.group, DEFAULT_GROUP);
        assert_eq!(g.session_user, "testuser");
        assert_eq!(
            g.pr,
            "https://gitea.example.com/api/v1/repos/owner/repo/pulls/1"
        );
        assert_eq!(
            g.prissues,
            "https://gitea.example.com/api/v1/repos/owner/repo/issues/1/comments"
        );
        assert_eq!(g.api_base, "https://gitea.example.com/api/v1");
    }

    #[test]
    fn issues_url_rewrites_only_the_pulls_segment() {
        let http = HttpClient::new(VerifyPolicy::Default(true)).unwrap();
        let g = Gitea::with_client(
            http,
            "tok".to_string(),
            "testuser".to_string(),
            "https://gitea.example.com/api/v1/repos/pulls-org/pullsync/pulls/12",
            "https://gitea.example.com",
            None,
        )
        .unwrap();
        assert_eq!(
            g.prissues,
            "https://gitea.example.com/api/v1/repos/pulls-org/pullsync/issues/12/comments"
        );
    }

    #[test]
    fn new_refuses_empty_token() {
        let cfg = Config::default(); // gitea_token defaults empty
        let err = Gitea::new(
            &cfg,
            "https://gitea.example.com/api/v1/repos/owner/repo/pulls/1",
            None,
        )
        .unwrap_err();
        assert!(matches!(err, GiteaError::MissingToken));
    }

    #[test]
    fn new_refuses_untrusted_gitea_url() {
        let mut cfg = Config::default();
        cfg.gitea_token = "tok".to_string();
        cfg.gitea_url = "http://gitea.example.com".to_string();
        let err = Gitea::new(
            &cfg,
            "https://gitea.example.com/api/v1/repos/owner/repo/pulls/1",
            None,
        )
        .unwrap_err();
        assert!(matches!(err, GiteaError::UntrustedOrigin(_)));
    }

    #[test]
    fn default_config_trusts_src_suse_de() {
        let mut cfg = Config::default();
        cfg.gitea_token = "tok".to_string();
        assert_eq!(cfg.gitea_url, "https://src.suse.de");
        let g = Gitea::new(&cfg, "https://src.suse.de/api/v1/repos/o/r/pulls/1", None).unwrap();
        assert!(g.pr.starts_with("https://src.suse.de/"));
    }

    // --- origin parsing / trust predicate ---

    #[test]
    fn parse_origin_fills_default_port_and_lowercases() {
        let a = parse_origin("https://Gitea.Example.com/x").unwrap();
        assert_eq!(a.scheme, "https");
        assert_eq!(a.host, "gitea.example.com");
        assert_eq!(a.port, 443);
        let b = parse_origin("https://gitea.example.com:443/y").unwrap();
        assert_eq!(a, b, "explicit default port equals implicit");
    }

    #[test]
    fn parse_origin_rejects_userinfo_and_bad_shapes() {
        for bad in [
            "https://user:pass@gitea.example.com/x", // userinfo
            "https://user@gitea.example.com/x",      // userinfo (no pass)
            "ftp://gitea.example.com/x",             // unknown scheme
            "https://:443/x",                        // empty host
            "https://gitea.example.com:notaport/x",  // bad port
            "not a url",                             // no scheme sep
            "://gitea.example.com",                  // empty scheme
        ] {
            assert!(parse_origin(bad).is_none(), "should reject: {bad}");
        }
    }

    #[test]
    fn is_trusted_matches_only_exact_https_origin() {
        let trusted = parse_origin("https://src.suse.de").unwrap();
        assert!(is_trusted(
            "https://src.suse.de/api/v1/repos/o/r/pulls/1",
            &trusted
        ));
        assert!(is_trusted("https://SRC.SUSE.DE/x", &trusted));
        for bad in [
            "http://src.suse.de/x",            // plaintext, non-loopback
            "https://evil.example.com/x",      // foreign host
            "https://src.suse.de:8443/x",      // foreign port
            "https://user:pass@src.suse.de/x", // userinfo
            "https://src.suse.de.evil.com/x",  // suffix trick
        ] {
            assert!(!is_trusted(bad, &trusted), "should refuse: {bad}");
        }
    }

    #[test]
    fn loopback_http_is_trusted_for_mock_servers() {
        let trusted = parse_origin("http://127.0.0.1:8080").unwrap();
        assert!(is_trusted("http://127.0.0.1:8080/api/x", &trusted));
        // A non-loopback http trusted origin can't even be parsed as trusted.
        assert!(parse_trusted_origin("http://example.com").is_err());
        assert!(parse_trusted_origin("http://127.0.0.1:9000").is_ok());
    }
}
