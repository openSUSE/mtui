//! The `OSC(config, rrid)` never-raise review seam (native OBS API, no `osc`).
//!
//! The [`Osc`] seam binds the resolved [`Config`] and target
//! [`RequestReviewID`] to the five QAM operations ([`crate::obs::qam`]), reading
//! credentials from the user's oscrc — located like `osc` (`$OSC_CONFIG` →
//! `$XDG_CONFIG_HOME/osc/oscrc` → `~/.oscrc`) ([`read_credentials`]) — and
//! authenticating with SSH signature auth ([`ObsSignatureAuth`]).
//!
//! ## Never-raise contract
//!
//! Callers (`apicall` / `approve`) invoke the seam bare with no guard of their
//! own, so it never `panic!`s / `unwrap`s / `expect`s: every failure — reading
//! oscrc, loading the key, building the session, the authenticated calls, XML
//! parsing — becomes an `Err(ObsError)` the caller logs. The escape hatches are
//! covered:
//!
//! * a non-PEM key file → [`ObsError::Config`] from the auth layer, surfaced
//!   when the first authenticated call is challenged;
//! * no home directory (a headless container) → the oscrc reader leaves `~` in
//!   place rather than panicking, and a resulting read failure is a typed
//!   [`ObsError::NoCredentials`];
//! * a lone surrogate in an MCP-supplied request body cannot reach this layer at
//!   all: `String`/`&str` cannot hold one and `serde_json` rejects it at the MCP
//!   boundary (see the boundary test), so encoding the body cannot panic.

use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use mtui_config::Config;
use mtui_types::{RequestReviewID, Workflow};

use crate::http::HttpClient;
use crate::obs::auth::ObsSignatureAuth;
use crate::obs::client::{ObsClient, ObsRealmCache};
use crate::obs::errors::ObsError;
use crate::obs::gate;
use crate::obs::oscrc::read_credentials;
use crate::obs::qam;
use crate::teregen::document::TeregenV2;
use crate::teregen::verdict::{ApprovalRead, StrongEtag};

/// A resolved, authenticated OBS client plus the acting user, produced by the
/// facade's credential/transport build step.
type Built = (ObsClient, String);

/// The credential-reading + client-building seam.
///
/// The production path ([`build_client`]) reads the osc-located oscrc and
/// attaches SSH signature auth; tests inject a closure returning a
/// wiremock-backed [`ObsClient`] or an [`Err`], touching neither the real oscrc
/// nor a real agent.
type ClientFactory = Arc<dyn Fn(&Config) -> Result<Built, ObsError> + Send + Sync>;

/// The native OBS review backend (approve / assign / unassign / comment /
/// reject).
///
/// Construction ([`Osc::new`]) cannot fail. Each operation reads credentials,
/// wraps the injected transport in an authenticated client and runs the
/// corresponding [`crate::obs::qam`] op, folding any failure into a logged
/// `Err(ObsError)`.
#[derive(Clone)]
pub struct Osc {
    config: Config,
    rrid: RequestReviewID,
    factory: ClientFactory,
    realm: Arc<ObsRealmCache>,
    cancel: Option<CancellationToken>,
}

impl Osc {
    /// Build an [`Osc`] seam for `config` and the target `rrid` over the
    /// caller's shared transport `http`.
    ///
    /// Construction cannot fail; the credential read is deferred to each
    /// operation (and folded into its never-raise result).
    #[must_use]
    pub fn new(config: Config, rrid: RequestReviewID, http: HttpClient) -> Self {
        Self {
            config,
            rrid,
            factory: Arc::new(move |cfg: &Config| build_client(cfg, &http)),
            realm: Arc::default(),
            cancel: None,
        }
    }

    /// Stop a review accept/decline retry on `cancel`; no write is sent after it.
    #[must_use]
    pub fn with_cancel(mut self, cancel: CancellationToken) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// Share `realm` with other seams, so one challenge answer signs the first
    /// request of every operation on them.
    #[must_use]
    pub fn with_realm_cache(mut self, realm: Arc<ObsRealmCache>) -> Self {
        self.realm = realm;
        self
    }

    /// Build an [`Osc`] seam with an explicit client factory (the test seam).
    ///
    /// Lets tests supply an already-built (wiremock-backed) client, or an error,
    /// without reading the real `~/.oscrc` or contacting a real ssh-agent.
    #[must_use]
    pub fn with_factory(config: Config, rrid: RequestReviewID, factory: ClientFactory) -> Self {
        Self {
            config,
            rrid,
            factory,
            realm: Arc::default(),
            cancel: None,
        }
    }

    /// Fetch [`qam::RequestExtras`] for many requests with bounded
    /// concurrency, in input order — the `updates -F` OBS fan-out, whose
    /// caller has many RRIDs and no single [`RequestReviewID`] for the seam.
    /// This is the production client-building path, so credential handling
    /// cannot drift from the per-request seam.
    ///
    /// A credential failure is the outer [`Err`] (nothing was read); one
    /// row's fetch failure is its own inner [`Err`], never a neighbour's.
    ///
    /// # Errors
    ///
    /// Returns [`ObsError::NoCredentials`] or [`ObsError::Config`] when the
    /// oscrc credentials cannot be read.
    pub async fn extras_for_many(
        config: &Config,
        http: HttpClient,
        rrids: &[RequestReviewID],
    ) -> Result<Vec<Result<qam::RequestExtras, ObsError>>, ObsError> {
        let (client, _) = build_client(config, &http)?;
        Ok(qam::requests_extras(&client, rrids).await)
    }

    /// Run a native OBS operation, folding any failure into a logged `Err`.
    ///
    /// Everything fallible — reading oscrc, building the client, the
    /// authenticated calls, XML parsing — happens in here, because callers
    /// invoke the seam methods bare. Nothing in this path panics.
    async fn run<T, F, Fut>(&self, op: F) -> Result<T, ObsError>
    where
        F: FnOnce(ObsClient, String) -> Fut,
        Fut: std::future::Future<Output = Result<T, ObsError>>,
    {
        let result = self.run_unlogged(op).await;
        if let Err(e) = &result {
            tracing::error!("OBS operation on {} failed: {e}", self.rrid);
        }
        result
    }

    /// [`run`](Self::run) without its error log, for a best-effort read
    /// whose caller reports the failure itself.
    async fn run_unlogged<T, F, Fut>(&self, op: F) -> Result<T, ObsError>
    where
        F: FnOnce(ObsClient, String) -> Fut,
        Fut: std::future::Future<Output = Result<T, ObsError>>,
    {
        let (client, user) = (self.factory)(&self.config)?;
        let mut client = client.with_realm_cache(self.realm.clone());
        if let Some(cancel) = &self.cancel {
            client = client.with_cancel(cancel.clone());
        }
        op(client, user).await
    }

    /// Read the request's QA review gate (one GET, nothing posted).
    ///
    /// # Errors
    ///
    /// Returns [`ObsError`] on any credential, transport or parse failure (the
    /// failure is also logged).
    pub async fn request_gate(&self) -> Result<gate::RequestGate, ObsError> {
        let rrid = self.rrid.clone();
        self.run(move |client, _user| async move { gate::read_request_gate(&client, &rrid).await })
            .await
    }

    /// Fetch the request's source diff (`POST /request/<id>?cmd=diff`).
    ///
    /// # Errors
    ///
    /// Returns [`ObsError`] on any credential or transport failure (the
    /// failure is also logged).
    pub async fn request_diff(&self) -> Result<String, ObsError> {
        let review_id = self.rrid.review_id;
        self.run(move |client, _user| async move {
            client
                .post(
                    &format!("request/{review_id}"),
                    &[("cmd", "diff".to_owned())],
                    "",
                )
                .await
        })
        .await
    }

    /// The checks [`approve`](Self::approve) makes before it reads the report
    /// document (no groups, the acting user is assigned), with nothing posted.
    ///
    /// # Errors
    ///
    /// The same [`ObsError`]s as [`approve`](Self::approve), minus the verdict.
    pub async fn approve_preflight(&self, groups: &[String]) -> Result<(), ObsError> {
        let rrid = self.rrid.clone();
        let groups = groups.to_vec();
        self.run(move |client, user| async move {
            qam::approve_preflight(&client, &rrid, &user, &groups).await
        })
        .await
    }

    /// Approve the review for the acting user (group-approve is refused).
    /// With `content_check`, the report document must also have no
    /// `report_check` error under that workflow.
    ///
    /// # Errors
    ///
    /// Returns [`ObsError`] on any credential, transport, parse, or
    /// workflow-precondition failure (the failure is also logged).
    pub async fn approve(
        &self,
        groups: &[String],
        content_check: Option<Workflow>,
    ) -> Result<qam::ReviewChange, ObsError> {
        self.approve_reading(groups, ApprovalRead::Content(content_check))
            .await
    }

    /// [`approve`](Self::approve) over a recorded override: the report
    /// document must be exactly the `recorded` revision and `PASSED`, with no
    /// content check. `None` is refused without reading the document.
    ///
    /// # Errors
    ///
    /// As [`approve`](Self::approve), with [`ObsError::Verdict`] also when the
    /// revision is another or cannot be verified.
    pub async fn approve_override(
        &self,
        groups: &[String],
        recorded: Option<&StrongEtag>,
    ) -> Result<qam::ReviewChange, ObsError> {
        self.approve_reading(groups, ApprovalRead::Revision(recorded))
            .await
    }

    async fn approve_reading(
        &self,
        groups: &[String],
        read: ApprovalRead<'_>,
    ) -> Result<qam::ReviewChange, ObsError> {
        let cfg = self.config.clone();
        let rrid = self.rrid.clone();
        let groups = groups.to_vec();
        self.run(move |client, user| async move {
            let v2 = TeregenV2::with_client(client.http().clone(), &cfg.teregen_api_v2);
            qam::approve_reading(
                &client,
                &v2,
                &cfg.fancy_reports_url,
                &rrid,
                &user,
                &groups,
                read,
            )
            .await
        })
        .await
    }

    /// Read the request's gate, its open reviews and the acting user's groups
    /// (nothing posted). A failure is returned, not logged: the callers report
    /// it themselves.
    ///
    /// # Errors
    ///
    /// Returns [`ObsError`] on any credential, transport or parse failure of
    /// the request read.
    pub async fn review_overview(&self) -> Result<gate::ReviewOverview, ObsError> {
        let rrid = self.rrid.clone();
        self.run_unlogged(move |client, user| async move {
            gate::read_review_overview(&client, &rrid, &user).await
        })
        .await
    }

    /// [`review_overview`](Self::review_overview) without the request's
    /// history: the open reviews and the acting user's groups.
    ///
    /// # Errors
    ///
    /// Returns [`ObsError`] on any credential, transport or parse failure of
    /// the request read.
    pub async fn open_overview(&self) -> Result<gate::OpenOverview, ObsError> {
        let rrid = self.rrid.clone();
        self.run_unlogged(move |client, user| async move {
            gate::read_open_overview(&client, &rrid, &user).await
        })
        .await
    }

    /// Assign the review to the acting user for the resolved group(s).
    ///
    /// `force` takes over a group another user holds. An approved group, and one
    /// the caller already holds, are refused regardless — Gitea's `force` re-posts
    /// the caller's own assignment, this one will not (see [`qam`]).
    ///
    /// `all_groups` takes every open qam group review of a group the user
    /// belongs to.
    ///
    /// # Errors
    ///
    /// Returns [`ObsError`] on any credential, transport, parse, or
    /// workflow-precondition failure (the failure is also logged).
    pub async fn assign(
        &self,
        groups: &[String],
        force: bool,
        all_groups: bool,
    ) -> Result<qam::AssignOutcome, ObsError> {
        let cfg = self.config.clone();
        let rrid = self.rrid.clone();
        let groups = groups.to_vec();
        self.run(move |client, user| async move {
            qam::assign(
                &client,
                &cfg.reports_url,
                &rrid,
                &user,
                &groups,
                force,
                all_groups,
            )
            .await
        })
        .await
    }

    /// Revert the acting user's assignment for the resolved (or explicit)
    /// group(s).
    ///
    /// # Errors
    ///
    /// Returns [`ObsError`] on any credential, transport, parse, or
    /// workflow-precondition failure (the failure is also logged).
    pub async fn unassign(&self, groups: &[String]) -> Result<(), ObsError> {
        let rrid = self.rrid.clone();
        let groups = groups.to_vec();
        self.run(
            move |client, user| async move { qam::unassign(&client, &rrid, &user, &groups).await },
        )
        .await
    }

    /// Add a (raw, unprefixed) comment to the review.
    ///
    /// # Errors
    ///
    /// Returns [`ObsError`] on an empty comment, or any credential/transport
    /// failure (the failure is also logged).
    pub async fn comment(&self, comment: &str) -> Result<(), ObsError> {
        let rrid = self.rrid.clone();
        let text = comment.to_owned();
        self.run(move |client, _user| async move { qam::comment(&client, &rrid, &text).await })
            .await
    }

    /// Decline the review for the acting user, recording the reject reason.
    ///
    /// # Errors
    ///
    /// Returns [`ObsError`] on any credential, transport, parse, or
    /// workflow-precondition failure (the failure is also logged).
    pub async fn reject(
        &self,
        groups: &[String],
        reason: &str,
        message: &str,
    ) -> Result<qam::ReviewChange, ObsError> {
        let cfg = self.config.clone();
        let rrid = self.rrid.clone();
        let groups = groups.to_vec();
        let reason = reason.to_owned();
        let message = message.to_owned();
        self.run(move |client, user| async move {
            let v2 = TeregenV2::with_client(client.http().clone(), &cfg.teregen_api_v2);
            qam::reject(
                &client,
                &v2,
                &cfg.fancy_reports_url,
                &rrid,
                &user,
                &groups,
                &reason,
                &message,
            )
            .await
        })
        .await
    }
}

/// The production client factory: read oscrc and attach SSH signature auth.
///
/// Reads the credentials for `obs_api_url` from the oscrc located like `osc`
/// (`$OSC_CONFIG` → `$XDG_CONFIG_HOME/osc/oscrc` → `~/.oscrc`), wraps `http`
/// in an [`ObsClient`] against `obs_api_url` with the coarse
/// `obs_request_timeout` budget and the `obs_write_timeout` write read
/// timeout, and injects an [`ObsSignatureAuth`] signer
/// for the acting user's key. The TLS posture is `http`'s, not re-derived
/// from `config.ssl_verify`.
fn build_client(config: &Config, http: &HttpClient) -> Result<Built, ObsError> {
    let credentials = read_credentials(&config.obs_api_url)?;
    let auth = ObsSignatureAuth::new(
        credentials.user.clone(),
        credentials.sshkey_path.clone(),
        credentials.sshkey_fingerprint.clone(),
    );
    let client = ObsClient::with_http(
        http.clone(),
        &config.obs_api_url,
        Duration::from_secs(config.obs_request_timeout),
        Arc::new(auth),
    )
    .with_write_timeout(Duration::from_secs(config.obs_write_timeout));
    Ok((client, credentials.user))
}
