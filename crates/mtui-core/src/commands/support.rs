//! Shared helpers for command bodies.
//!
//! The two cross-cutting helpers every host-phase command reuses: the
//! `-t/--target` argument and the host selection it drives.

use clap::{Arg, ArgAction, ArgMatches};
use mtui_datasources::openqa::base::OpenQABase;
use mtui_datasources::openqa::build_openqa_client_with_transport;
use mtui_datasources::openqa::kernel::KernelOpenQA;
use mtui_datasources::qem_dashboard::dashboard_openqa::DashboardAutoOpenQA;
use mtui_datasources::qem_dashboard::incident::QemIncident;
use mtui_datasources::{HttpClient, IncidentKey, OpenQAError, QemDashboardClient};
use mtui_hosts::HostsGroup;
use mtui_testreport::RevisionError;
use mtui_types::{RequestReviewID, UpdateSource};

use crate::command::{Command, OneTemplate};
use crate::error::CommandError;
use crate::session::Session;

/// Awaits `work` unless `cancel` fires first; `None` on a cancel. A reply that
/// is ready when the cancel lands wins: it was collected before the stop.
pub(crate) async fn unless_cancelled<F: std::future::Future>(
    cancel: &tokio_util::sync::CancellationToken,
    work: F,
) -> Option<F::Output> {
    tokio::select! {
        biased;
        out = work => Some(out),
        () = cancel.cancelled() => None,
    }
}

/// The wall-clock budget for remote work over an established link whose peer may
/// have vanished (`remove_host`'s close fan-out, `unlock --force`,
/// `reload_products`): [`HOST_CLOSE_TIMEOUT`](crate::session::HOST_CLOSE_TIMEOUT).
///
/// Concurrent fan-outs spend one budget for the whole call; serial work spends
/// one *per host*, or success would depend on fleet size.
#[cfg(not(test))]
pub(crate) fn host_op_budget() -> std::time::Duration {
    crate::session::HOST_CLOSE_TIMEOUT
}
#[cfg(test)]
pub(crate) fn host_op_budget() -> std::time::Duration {
    crate::commands::testkit::host_op_budget_override()
}

// The REPL steer/scope text for contended lines lives in `mtui_hosts::ContendedSurface::Repl`.

/// Resolves the dashboard identity of the loaded update for the commands that
/// query the dashboard directly.
///
/// `url_dashboard_qam` is the dashboard's base URL, without `/api`.
///
/// # Errors
///
/// [`CommandError::Other`] when the dashboard cannot say which incident this is.
pub(crate) async fn resolve_dashboard_key(
    http: &HttpClient,
    url_dashboard_qam: &str,
    number: &str,
    source: UpdateSource,
    pr_url: Option<&str>,
) -> Result<IncidentKey, CommandError> {
    let client = QemDashboardClient::with_client(
        http.clone(),
        format!("{}/api", url_dashboard_qam.trim_end_matches('/')),
    );
    client
        .resolve_key(number, source, pr_url)
        .await
        .ok_or_else(|| {
            CommandError::Other(format!(
                "QEM Dashboard query failed: could not identify incident {number} on the QEM Dashboard"
            ))
        })
}

/// A fresh, unpopulated [`KernelOpenQA`] connector for openQA instance `host`.
///
/// Resolves API credentials from the standard `client.conf`/`$OPENQA_CONFIG`
/// search path, keyed on the instance host; call [`KernelOpenQA::run`] to
/// populate it. Takes an already-built transport (from
/// [`Session::openqa_transport`](crate::session::Session::openqa_transport)) so
/// a per-host loop reuses one connection pool.
///
/// # Errors
///
/// Returns [`OpenQAError::ClientBuild`] if the underlying `ruoqa` client fails
/// to build (a malformed `client.conf`, or an invalid `User-Agent`/API key).
pub(crate) fn build_kernel_openqa(
    incident: &QemIncident,
    host: &str,
    transport: reqwest::Client,
) -> Result<KernelOpenQA, OpenQAError> {
    let client = build_openqa_client_with_transport(transport, host)?;
    let base = OpenQABase::new(client, incident);
    Ok(KernelOpenQA::new(base))
}

/// Builds the session-scoped HTTP client, so one pool serves every command.
///
/// # Errors
///
/// [`CommandError::Other`] when the client cannot be built.
pub(crate) fn session_http(session: &Session) -> Result<HttpClient, CommandError> {
    session
        .http_client()
        .map_err(|e| CommandError::Other(format!("could not build HTTP client: {e}")))
}

/// Builds the session-scoped openQA transport.
///
/// # Errors
///
/// [`CommandError::Other`] when the transport cannot be built.
pub(crate) fn session_openqa_transport(session: &Session) -> Result<reqwest::Client, CommandError> {
    session
        .openqa_transport()
        .map_err(|e| CommandError::Other(format!("could not build openQA transport: {e}")))
}

/// Maps an openQA client build failure to a user-facing command error.
pub(crate) fn openqa_client_err(e: OpenQAError) -> CommandError {
    CommandError::Other(format!("could not build openQA client: {e}"))
}

/// Maps a QEM Dashboard fetch failure to a user-facing command error.
pub(crate) fn dashboard_fetch_err(e: mtui_datasources::QemDashboardError) -> CommandError {
    CommandError::Other(format!(
        "could not fetch openQA data from QEM Dashboard: {e}"
    ))
}

/// Maps an openQA jobs fetch failure to a user-facing command error.
pub(crate) fn openqa_fetch_err(e: OpenQAError) -> CommandError {
    CommandError::Other(format!("could not fetch openQA data: {e}"))
}

/// The session values an openQA/dashboard refresh needs, snapshotted so no
/// `&Session` borrow (it is not `Sync`) crosses an `.await`.
pub(crate) struct OpenqaCtx {
    pub rrid: RequestReviewID,
    pub http: HttpClient,
    pub dashboard_api: String,
    pub openqa_instance: String,
    pub openqa_baremetal: String,
    pub source: UpdateSource,
    pub pr_url: Option<String>,
    pub max_parallel: usize,
}

impl OpenqaCtx {
    /// # Errors
    ///
    /// [`CommandError::Other`] when the HTTP client cannot be built.
    pub(crate) fn snapshot(session: &Session, rrid: RequestReviewID) -> Result<Self, CommandError> {
        Ok(Self {
            rrid,
            http: session_http(session)?,
            dashboard_api: session.config.qem_dashboard_api.clone(),
            openqa_instance: session.config.openqa_instance.clone(),
            openqa_baremetal: session.config.openqa_instance_baremetal.clone(),
            source: session.metadata().update_source(),
            pr_url: session.metadata().base().giteapr.clone(),
            max_parallel: session.config.max_parallel as usize,
        })
    }

    /// The report's [`QemIncident`], shared by `DashboardAutoOpenQA` and
    /// `KernelOpenQA`. `source` is the fallback when the dashboard has no record;
    /// `pr_url` names a git incident's project.
    pub(crate) async fn incident(&self) -> QemIncident {
        let client = QemDashboardClient::with_client(self.http.clone(), self.dashboard_api.clone());
        QemIncident::with_client(
            self.rrid.clone(),
            client,
            self.source,
            self.pr_url.as_deref(),
        )
        .await
    }

    /// A fresh, unpopulated [`DashboardAutoOpenQA`] for the auto workflow, its
    /// concurrent per-setting job fetches bounded by `max_parallel`. Call
    /// [`DashboardAutoOpenQA::run`] to populate it.
    pub(crate) fn auto(&self, incident: &QemIncident) -> DashboardAutoOpenQA {
        DashboardAutoOpenQA::new(
            self.openqa_instance.clone(),
            incident,
            self.rrid.clone(),
            self.max_parallel,
        )
    }
}

/// Fetches the kernel results of the primary and baremetal instances into
/// `out`, one instance at a time so a later failure leaves the earlier ones.
///
/// # Errors
///
/// [`CommandError::Other`] on the first build or fetch failure.
pub(crate) async fn fetch_kernel(
    ctx: &OpenqaCtx,
    incident: &QemIncident,
    transport: &reqwest::Client,
    out: &mut Vec<KernelOpenQA>,
) -> Result<(), CommandError> {
    for host in [&ctx.openqa_instance, &ctx.openqa_baremetal] {
        let oqa = build_kernel_openqa(incident, host, transport.clone())
            .map_err(openqa_fetch_err)?
            .run()
            .await
            .map_err(openqa_fetch_err)?;
        out.push(oqa);
    }
    Ok(())
}

/// Re-runs the kernel connectors in place. `KernelOpenQA::run` consumes `self`,
/// so this drains and rebuilds.
///
/// # Errors
///
/// [`CommandError::Other`] on the first failed fetch, leaving the holder empty.
pub(crate) async fn refresh_kernel(session: &mut Session) -> Result<(), CommandError> {
    let stale = std::mem::take(&mut session.metadata_mut().openqa_mut().kernel);
    let mut refreshed = Vec::with_capacity(stale.len());
    for oqa in stale {
        refreshed.push(oqa.run().await.map_err(openqa_fetch_err)?);
    }
    session.metadata_mut().openqa_mut().kernel = refreshed;
    Ok(())
}

/// Refreshes the report's "auto" openQA result in place. The holder starts
/// empty rather than being populated at load, so a `None` builds and runs a
/// fresh connector instead of panicking.
///
/// # Errors
///
/// [`CommandError::Other`] when the dashboard fetch fails.
pub(crate) async fn refresh_auto(
    session: &mut Session,
    ctx: &OpenqaCtx,
    incident: &QemIncident,
) -> Result<(), CommandError> {
    if let Some(auto) = session.metadata_mut().openqa_mut().auto.as_mut() {
        auto.run().await.map_err(dashboard_fetch_err)?;
    } else {
        let mut auto = ctx.auto(incident);
        auto.run().await.map_err(dashboard_fetch_err)?;
        session.metadata_mut().openqa_mut().auto = Some(auto);
    }
    Ok(())
}

/// Like [`require_update`], and also refuses a report naming no package
/// versions: `verb` would dispatch nothing and print a success an MCP client
/// cannot tell from a real one. Returns the package list.
///
/// # Errors
///
/// [`CommandError::Other`] when no report is loaded, or it names no packages.
pub(crate) fn require_packages(session: &Session, verb: &str) -> Result<Vec<String>, CommandError> {
    require_update(session)?;
    let packages = session.metadata().get_package_list();
    if packages.is_empty() {
        if let Some(minimal) = minimal_report(session) {
            return Err(CommandError::Other(format!(
                "{}; {verb} ran nothing on any host",
                minimal.why
            )));
        }
        let action = if verb == "downgrade" {
            "roll back"
        } else {
            "install"
        };
        return Err(CommandError::Other(format!(
            "the loaded report names no package versions, so {verb} has nothing to \
             {action}; refusing to report success — check `list_packages -w` and the \
             report metadata"
        )));
    }
    Ok(packages)
}

/// Why the loaded report has nothing to install, in text safe to print.
pub(crate) struct MinimalReport {
    /// One clause naming the report and the reason.
    pub(crate) why: String,
    /// The repositories TeReGen searched, when it named any.
    pub(crate) searched: Option<String>,
}

/// A report document's `install.no_targets`, in text safe to print.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct NothingToInstall {
    /// TeReGen's reason through `without_userinfo`, as one bounded line;
    /// `not_composed` only when that is what TeReGen sent.
    pub reason: String,
    /// The repositories TeReGen searched, each through `without_userinfo`:
    /// the first ten, one bounded line each.
    pub searched: Vec<String>,
    /// How many more there were.
    #[serde(skip_serializing_if = "crate::route::is_zero")]
    pub searched_omitted: usize,
    /// Whether the reason is [`NOT_COMPOSED`], decided on the text as sent.
    #[serde(skip)]
    not_composed: bool,
}

/// The one reason the report schema names.
const NOT_COMPOSED: &str = "not_composed";

/// `raw`, or when it holds an `@`, `***@` and what follows its last one: the
/// userinfo of a URL ends at an `@`, so none of it is left.
fn without_userinfo(raw: &str) -> String {
    match raw.rsplit_once('@') {
        Some((_, after)) => format!("***@{after}"),
        None => raw.to_owned(),
    }
}

impl NothingToInstall {
    pub(crate) fn of(doc: &mtui_types::report_document::ReportDocument) -> Option<Self> {
        use mtui_types::sanitize::{POINTER_LIMIT, QUOTE_LIMIT, one_line_items};
        let no_targets = doc.install.no_targets.as_ref()?;
        let urls: Vec<String> = no_targets
            .searched
            .iter()
            .map(|url| without_userinfo(url))
            .collect();
        // Masked before it is cleaned or cut, which can take the `@` away.
        let mut reason = one_line(&without_userinfo(&no_targets.reason), Some(QUOTE_LIMIT));
        if reason == NOT_COMPOSED {
            // Spell out what cleaning hid; the real value has nothing to escape.
            let spelled = no_targets.reason.escape_default().to_string();
            reason = one_line(&spelled, Some(QUOTE_LIMIT));
        }
        let (searched, searched_omitted) = one_line_items(&urls, POINTER_LIMIT);
        Some(Self {
            reason,
            searched,
            searched_omitted,
            not_composed: no_targets.reason == NOT_COMPOSED,
        })
    }

    /// [`Self::of`] `doc`, unless it has an install target.
    pub(crate) fn beside(doc: &mtui_types::report_document::ReportDocument) -> Option<Self> {
        doc.install
            .targets
            .is_empty()
            .then(|| Self::of(doc))
            .flatten()
    }

    /// The reason as a clause.
    fn why(&self) -> String {
        if self.not_composed {
            "no product composes this update".to_owned()
        } else {
            format!("TeReGen gave the reason \"{}\"", self.reason)
        }
    }

    /// The repositories searched as one line, when any is named.
    fn searched_line(&self) -> Option<String> {
        (!self.searched.is_empty())
            .then(|| mtui_types::sanitize::join_omitted(&self.searched, self.searched_omitted))
    }

    /// What stands for the composing products, `with_searched` repositories or not.
    pub(crate) fn composed(&self, with_searched: bool) -> String {
        let searched = self
            .searched_line()
            .filter(|_| with_searched)
            .map(|urls| format!("; TeReGen searched {urls}"))
            .unwrap_or_default();
        format!(
            "none (minimal report with nothing to install: {}{searched})",
            self.why()
        )
    }
}

/// The explanation of a loaded report that carries `install.no_targets`.
pub(crate) fn minimal_report(session: &Session) -> Option<MinimalReport> {
    let meta = session.metadata();
    let nothing = NothingToInstall::of(meta.base().document.as_ref()?)?;
    Some(MinimalReport {
        why: format!(
            "{} is a minimal report: {}, so there is nothing to install",
            meta.id(),
            nothing.why()
        ),
        searched: nothing.searched_line(),
    })
}

/// Prints the note a load gives on a minimal report.
pub fn note_minimal_report(session: &mut Session) {
    let Some(minimal) = minimal_report(session) else {
        return;
    };
    let searched = minimal
        .searched
        .map(|urls| format!(" searched {urls} and"))
        .unwrap_or_default();
    session.display.println(&format!(
        "note: {}; TeReGen{searched} replaces this report with the full one if a product \
         composes the update, unless an upload changed it",
        minimal.why
    ));
}

/// Refuses recording `what` onto a minimal report that holds no tester
/// content: the upload would stop TeReGen replacing it with the full report.
/// A pending saved copy is refused first, with the saved-copy text; a dirty
/// report gets its own text.
pub(crate) fn untouched_minimal_guard(
    session: &Session,
    verb: &str,
    what: &str,
) -> Result<(), CommandError> {
    let Some(minimal) = minimal_report(session) else {
        return Ok(());
    };
    let meta = session.metadata();
    let document = meta.base().document.as_ref();
    if document.is_none_or(|doc| doc.has_tester_content()) {
        return Ok(());
    }
    // First: the loaded copy is the server's while a saved copy is pending.
    pending_edits_guard(session, &meta.id())?;
    let (holds, way) = if untouched_minimal(session) {
        (
            "no tester content yet",
            ", or reload the template if it was committed elsewhere",
        )
    } else {
        ("uncommitted edits but no tester content", "")
    };
    Err(CommandError::Other(format!(
        "{verb} refused: {}, and the loaded copy holds {holds}; recording {what} would upload \
         it, and TeReGen replaces a minimal report with the full one only until an upload \
         changes it. Set the verdict and `commit` first{way}",
        minimal.why
    )))
}

/// Whether the loaded report is a minimal one with no tester content and no
/// uncommitted edit.
pub(crate) fn untouched_minimal(session: &Session) -> bool {
    let base = session.metadata().base();
    !base.document_dirty
        && base
            .document
            .as_ref()
            .is_some_and(|doc| doc.install.no_targets.is_some() && !doc.has_tester_content())
}

/// Prints, after an upload TeReGen stored, that a minimal report stays one.
pub(crate) fn note_minimal_upload(session: &mut Session) {
    let meta = session.metadata();
    let Some(doc) = meta.base().document.as_ref() else {
        return;
    };
    if doc.install.no_targets.is_none() {
        return;
    }
    // What TeReGen takes for an edited report, which it does not regenerate.
    let edited = doc.verdict.is_some()
        || !doc.people.testers.is_empty()
        || doc.issues.values().any(|issue| issue.new == Some(true));
    let base = meta.base();
    let pending = base.pending_uncommitted.is_some();
    // A pending copy is dirty but the server's; any other dirty one leaves TeReGen's unknown.
    let way = if base.document_dirty && !pending {
        "`regenerate --force --discard-authored` asks for the full report and discards what \
         this one holds, but TeReGen refuses it if its copy already holds a verdict, a tester \
         or a tester-filed issue"
    } else if edited {
        "TeReGen refuses `regenerate` once its copy holds a verdict, a tester or a \
         tester-filed issue"
    } else if pending || doc.has_tester_content() {
        "`regenerate --force --discard-authored` asks for the full report and discards what \
         this one holds"
    } else {
        "`regenerate --force` asks for the full report"
    };
    let line = format!(
        "note: {} is a minimal report that was written to, so TeReGen keeps it and will not \
         replace it with the full report when a product composes the update; {way}",
        meta.id()
    );
    session.display.println(&line);
}

/// `text`, followed in brackets by the explanation of a minimal report.
pub(crate) fn with_minimal_report(session: &Session, text: &str) -> String {
    match minimal_report(session) {
        Some(minimal) => format!("{text} ({})", minimal.why),
        None => text.to_owned(),
    }
}

/// Prints the OBS principal and signing-key lines `whoami` and `teregen_login`
/// open with.
pub(crate) fn print_identity(
    session: &mut Session,
    creds: &mtui_datasources::obs::oscrc::ObsCredentials,
) {
    let key = mtui_datasources::sshsig::key_display(
        creds.sshkey_path.as_deref(),
        creds.sshkey_fingerprint.as_deref(),
    );
    session
        .display
        .println(&format!("principal: {}", creds.user));
    session.display.println(&format!("signing key: {key}"));
}

/// Prints the key path and where the login was read from. REPL only: it names
/// local files.
pub(crate) fn print_login_source(
    session: &mut Session,
    creds: &mtui_datasources::obs::oscrc::ObsCredentials,
) {
    if let Some(path) = &creds.sshkey_path {
        session
            .display
            .println(&format!("key path: {}", path.display()));
    }
    let own: Vec<&str> = [
        ("[obs] user", &session.config.obs_user),
        ("[obs] sshkey", &session.config.obs_sshkey),
    ]
    .into_iter()
    .filter_map(|(key, value)| value.as_ref().map(|_| key))
    .collect();
    if !own.is_empty() {
        session
            .display
            .println(&format!("mtui config: {}", own.join(", ")));
    }
    if let Some(source) = &creds.source {
        session.display.println(&format!(
            "oscrc: [{}] in {source}",
            mtui_datasources::sanitize_url(&session.config.obs_api_url)
        ));
    }
}

/// Guards a command body that requires a loaded update, so a data-source
/// command fails cleanly instead of building a client for an empty RRID.
///
/// # Errors
///
/// [`CommandError::Other`] when the active report is the null object.
pub(crate) fn require_update(
    session: &Session,
) -> Result<mtui_types::RequestReviewID, CommandError> {
    let meta = session.metadata();
    meta.is_loaded()
        .then(|| meta.rrid().cloned())
        .flatten()
        .ok_or_else(|| {
            CommandError::Other("Metadata not loaded, please use load_template first".to_owned())
        })
}

/// The pin of a `--json` that prints one document.
pub(crate) const JSON_PIN: OneTemplate = OneTemplate::Arg("json", "reports one template");

/// [`JSON_PIN`] when `--json` is given, for [`Command::one_template`].
pub(crate) fn json_pin(args: &ArgMatches) -> Option<OneTemplate> {
    args.get_flag("json").then_some(JSON_PIN)
}

/// The pin of `--if-revision` when given, for [`Command::one_template`].
pub(crate) fn revision_pin(args: &ArgMatches) -> Option<OneTemplate> {
    args.get_one::<String>("if_revision")
        .map(|_| OneTemplate::Arg("if_revision", "names one template's document"))
}

/// Guards a command body that reads or writes the report document.
///
/// # Errors
///
/// [`CommandError::NoDocument`] when the active report has no document.
pub(crate) fn require_document(session: &Session) -> Result<(), CommandError> {
    match session.metadata().base().document {
        Some(_) => Ok(()),
        None => Err(CommandError::NoDocument),
    }
}

/// `--if-revision`, for a command that publishes or writes the report document.
pub(crate) fn if_revision_arg(help: &'static str) -> Arg {
    Arg::new("if_revision")
        .long("if-revision")
        .value_name("REVISION")
        .help(help)
}

/// Whether `--if-revision` was given, once the loaded document is the one it
/// names. `nothing` is the refusal's clause for what was left undone.
///
/// # Errors
///
/// [`CommandError::NoDocument`] with no document to compare, so a guard that
/// was asked for never passes unchecked; [`CommandError::Other`] on another
/// revision, or one that cannot be computed.
pub(crate) fn revision_gate(
    session: &Session,
    args: &ArgMatches,
    nothing: &str,
) -> Result<bool, CommandError> {
    let Some(given) = args.get_one::<String>("if_revision") else {
        return Ok(false);
    };
    require_document(session)?;
    session
        .metadata()
        .base()
        .check_revision(given)
        .map_err(|e| match e {
            RevisionError::Mismatch(m) => CommandError::Other(format!(
                "{m}; {nothing}. Read it again and retry with its revision"
            )),
            RevisionError::Unhashable(_) => CommandError::Other(format!("{e}; {nothing}")),
        })?;
    Ok(true)
}

/// Prints the loaded document's revision, for the client's next `--if-revision`.
pub(crate) fn print_revision(session: &mut Session) {
    if let Some(Ok(revision)) = session.metadata().base().document_revision() {
        session
            .display
            .println(&format!("document revision: {revision}"));
    }
}

/// Refuses a write (`commit`, `export`, `request_review`, and any recording of
/// a reviewer or marker onto the document) against a template that loaded with
/// a stale Gitea hash, unless `allow_stale` is set.
///
/// `load_template --force-continue` loads a stale template without repairing
/// the mismatch (`TestReportBase::stale_hash_warning` stays set), so without
/// this gate those writes could publish content known to disagree with the PR.
/// `approve` passes `allow_stale` once its own live `check_hash()` has passed.
///
/// **Gap, not a guarantee:** this reads a load-time snapshot; a report that
/// goes stale after loading passes silently.
pub(crate) fn stale_hash_gate(session: &Session, allow_stale: bool) -> Result<(), CommandError> {
    if allow_stale {
        return Ok(());
    }
    match &session.metadata().base().stale_hash_warning {
        Some(warning) => Err(CommandError::Other(format!(
            "{warning}; pass --allow-stale to proceed anyway"
        ))),
        None => Ok(()),
    }
}

/// Refuses, before any I/O, to drop `rrid`'s document edits that no `commit`
/// has uploaded, unless `discard_authored` is set.
///
/// A report that cannot be read (held by another dispatch) refuses as
/// [`CommandError::TemplateBusy`]: a contended read must never pass as clean.
pub(crate) fn document_edits_guard(
    session: &Session,
    rrid: &str,
    discard_authored: bool,
) -> Result<(), CommandError> {
    if discard_authored {
        return Ok(());
    }
    match session.document_dirty(rrid) {
        Some(false) => Ok(()),
        Some(true) => Err(CommandError::Other(
            saved_edits_pending(session, rrid).unwrap_or_else(|| {
                format!(
                    "{rrid} has document edits not yet committed; run `commit` first, \
                     or pass --discard-authored"
                )
            }),
        )),
        None => Err(CommandError::TemplateBusy(rrid.to_owned())),
    }
}

/// Refuses a document write to `rrid` while a copy an earlier run saved is
/// pending: the restore or discard that must come first would drop it.
pub(crate) fn pending_edits_guard(session: &Session, rrid: &str) -> Result<(), CommandError> {
    match saved_edits_pending(session, rrid) {
        Some(why) => Err(CommandError::Other(why)),
        None => Ok(()),
    }
}

/// Discards `rrid`'s saved uncommitted edits through its loaded report, which
/// may hold the copy's lock, on a blocking thread, and applies the outcome to
/// the report. `None` when the report is not loaded or is held elsewhere;
/// otherwise the copy's path and the outcome.
pub(crate) async fn discard_saved_copy(
    session: &mut Session,
    rrid: &str,
) -> Option<(
    Option<std::path::PathBuf>,
    Result<mtui_testreport::Discarded, mtui_testreport::DiscardError>,
)> {
    let (path, handle) = session
        .with_report(rrid, |r| {
            (r.base().uncommitted_path(), r.base().disk_handle())
        })
        .ok()?;
    let outcome = handle
        .off_thread(mtui_testreport::uncommitted::DiskHandle::discard)
        .await;
    if let Ok(done) = &outcome {
        let _ = session.with_report_mut(rrid, |r| r.base_mut().apply_discard(*done));
    }
    Some((path, outcome))
}

/// `warning: <prefix>could not delete …; load_template --discard-authored
/// removes them` when removing the saved copy after an upload or refresh
/// failed.
pub(crate) fn delete_failure_line(session: &mut Session, prefix: &str) -> Option<String> {
    let failed = session
        .metadata_mut()
        .base_mut()
        .uncommitted_delete_failed
        .take()?;
    Some(format!(
        "warning: {prefix}{failed}; load_template --discard-authored removes them"
    ))
}

/// The refusal for `rrid` while a copy an earlier run saved is pending, as
/// `commit` cannot upload it before a restore or a discard.
fn saved_edits_pending(session: &Session, rrid: &str) -> Option<String> {
    let path = session.pending_uncommitted(rrid).flatten()?;
    Some(format!(
        "{rrid} holds uncommitted edits an earlier run saved at {}; load_template \
         --restore-uncommitted restores them, --discard-authored deletes them",
        path.display()
    ))
}

/// Refuses `verb` (`approve`/`reject`), before any request, while `rrid`'s
/// document has edits no `commit` has uploaded: the verdict gate, on OBS and
/// Gitea alike, reads the server's copy, so it would act on a verdict nobody
/// else can see.
///
/// A report that cannot be read refuses as busy, as in [`document_edits_guard`].
pub(crate) fn uncommitted_report_guard(
    session: &Session,
    rrid: &str,
    verb: &str,
) -> Result<(), CommandError> {
    match session.document_dirty(rrid) {
        Some(false) => Ok(()),
        Some(true) => Err(CommandError::Other(
            saved_edits_pending(session, rrid)
                .map(|why| format!("{why}; {verb} reads the server's copy"))
                .unwrap_or_else(|| {
                    // Not where `--reviewer` would be refused in turn.
                    let way = if untouched_minimal_guard(session, verb, "the reviewer").is_ok() {
                        "run `commit` first, or pass --reviewer NAME (who reviewed this \
                         report) to record them and upload"
                    } else {
                        "set the verdict and `commit` first"
                    };
                    format!(
                        "{rrid} has document edits not yet committed, and {verb} reads the \
                         server's copy; {way}"
                    )
                }),
        )),
        None => Err(CommandError::TemplateBusy(rrid.to_owned())),
    }
}

/// Loaded template RRIDs starting with `text`, for the caller to merge with its
/// flag candidates so `-T/--template` completes.
#[must_use]
pub(crate) fn template_completion(session: &Session, text: &str) -> Vec<String> {
    session
        .templates
        .rrids()
        .into_iter()
        .filter(|rrid| rrid.starts_with(text))
        .collect()
}

/// Connected host names starting with `text`.
#[must_use]
pub(crate) fn host_completion(session: &Session, text: &str) -> Vec<String> {
    session
        .targets()
        .names()
        .into_iter()
        .filter(|n| n.starts_with(text))
        .collect()
}

/// Filters flag/value choices for tab completion.
///
/// `synonyms` groups interchangeable flags — e.g. `[["-t", "--target"]]`;
/// `extra` carries free-form candidates (hosts, packages, RRIDs); `line` is the
/// line typed so far and `text` the partial word under the cursor.
///
/// * A synonym group already on the line is dropped, bundled short flags
///   (`-abc` ⇒ `-a`, `-b`, `-c`) expanded first.
/// * `text` exactly equalling a candidate short-circuits to just that one;
///   otherwise every candidate starting with `text` is returned.
///
/// Input order is preserved (flags as given, then `extra`) rather than derived
/// from a set, so the menu is deterministic and testable.
#[must_use]
pub(crate) fn complete_choices(
    synonyms: &[&[&str]],
    extra: Vec<String>,
    line: &str,
    text: &str,
) -> Vec<String> {
    let mut choices: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let push =
        |c: String, choices: &mut Vec<String>, seen: &mut std::collections::HashSet<String>| {
            if seen.insert(c.clone()) {
                choices.push(c);
            }
        };
    for group in synonyms {
        for &flag in *group {
            push(flag.to_owned(), &mut choices, &mut seen);
        }
    }
    for e in extra {
        push(e, &mut choices, &mut seen);
    }

    // Drop any synonym group the already-typed tokens committed to.
    let mut tokens: Vec<String> = line.split(' ').map(str::to_owned).collect();
    if !tokens.is_empty() {
        tokens.remove(0);
    }
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i].clone();
        let bytes = tok.as_bytes();
        if bytes.len() > 2 && bytes[0] == b'-' && bytes[1] != b'-' {
            for ch in tok[1..].chars() {
                tokens.push(format!("-{ch}"));
            }
            i += 1;
            continue;
        }
        for group in synonyms {
            if group.contains(&tok.as_str()) {
                let drop: std::collections::HashSet<&str> = group.iter().copied().collect();
                choices.retain(|c| !drop.contains(c.as_str()));
            }
        }
        i += 1;
    }

    if let Some(exact) = choices.iter().find(|c| c.as_str() == text) {
        return vec![exact.clone()];
    }
    choices
        .into_iter()
        .filter(|c| c.starts_with(text))
        .collect()
}

/// Completion for a command offering its own flags plus the template synonym
/// groups (`-T/--template`, `--all-templates`) and the loaded RRIDs, but **no**
/// host names (`commit`, `checkout`, `show_diff`, `put`, …). `extra` carries
/// command-specific free-form candidates.
#[must_use]
pub(crate) fn complete_with_templates(
    session: &Session,
    own_flags: &[&[&str]],
    extra: Vec<String>,
    line: &str,
    text: &str,
) -> Vec<String> {
    let mut groups: Vec<&[&str]> = own_flags.to_vec();
    groups.push(&["-T", "--template"]);
    groups.push(&["--all-templates"]);
    let mut candidates = extra;
    candidates.extend(session.templates.rrids());
    complete_choices(&groups, candidates, line, text)
}

/// Completion for a host-phase (fan-out) command: `-t/--target`, the loaded
/// template RRIDs, and the connected host names, with `extra_flags` added as
/// synonym groups.
#[must_use]
pub(crate) fn complete_fanout(
    session: &Session,
    extra_flags: &[&[&str]],
    extra: Vec<String>,
    line: &str,
    text: &str,
) -> Vec<String> {
    let mut groups: Vec<&[&str]> = vec![&["-t", "--target"]];
    groups.extend_from_slice(extra_flags);
    groups.push(&["-T", "--template"]);
    groups.push(&["--all-templates"]);
    let mut candidates: Vec<String> = extra;
    candidates.extend(session.templates.rrids());
    candidates.extend(session.targets().names());
    complete_choices(&groups, candidates, line, text)
}

/// Flag spellings as synonym groups, one per Clap argument.
pub(crate) type CompletionFlags = Vec<Vec<String>>;

/// The spellings of the flags `ids` name in `command`'s parser, one synonym
/// group per ID in the order given (not Clap's declaration order): the short
/// spelling, the long one, then their visible aliases.
///
/// Built once per command (a `LazyLock` at the call site).
///
/// # Panics
///
/// When an ID is not an argument of the parser, or names one that has no
/// offered spelling (a positional, or a hidden flag).
#[must_use]
pub(crate) fn completion_flags(command: &dyn Command, ids: &[&str]) -> CompletionFlags {
    let parser = crate::engine::command_parser(command);
    ids.iter()
        .map(|id| {
            let arg = parser
                .get_arguments()
                .find(|a| a.get_id() == id)
                .unwrap_or_else(|| panic!("`{}` has no argument `{id}`", command.name()));
            let shorts = arg
                .get_short_and_visible_aliases()
                .unwrap_or_default()
                .into_iter()
                .map(|c| format!("-{c}"));
            let longs = arg
                .get_long_and_visible_aliases()
                .unwrap_or_default()
                .into_iter()
                .map(|l| format!("--{l}"));
            let group: Vec<String> = shorts.chain(longs).collect();
            assert!(
                !arg.is_hide_set() && !group.is_empty(),
                "`{}` argument `{id}` has no offered flag spelling",
                command.name()
            );
            group
        })
        .collect()
}

/// [`complete_choices`] over cached [`CompletionFlags`].
#[must_use]
pub(crate) fn complete_flag_groups(
    flags: &CompletionFlags,
    extra: Vec<String>,
    line: &str,
    text: &str,
) -> Vec<String> {
    let owned: Vec<Vec<&str>> = flags
        .iter()
        .map(|group| group.iter().map(String::as_str).collect())
        .collect();
    let groups: Vec<&[&str]> = owned.iter().map(Vec::as_slice).collect();
    complete_choices(&groups, extra, line, text)
}

/// [`complete_fanout`] over cached [`CompletionFlags`], which carry the
/// `-t/--target` and template groups themselves.
#[must_use]
pub(crate) fn complete_fanout_flags(
    session: &Session,
    flags: &CompletionFlags,
    line: &str,
    text: &str,
) -> Vec<String> {
    let mut extra = session.templates.rrids();
    extra.extend(session.targets().names());
    complete_flag_groups(flags, extra, line, text)
}

/// File-path variant of [`complete_choices`].
///
/// Directory entries under the directory part of `text` (basename-prefix
/// filtered, directories carrying a trailing `/`) merged with
/// [`complete_choices`]. An unreadable directory yields no candidates.
#[must_use]
pub(crate) fn complete_choices_filelist(
    synonyms: &[&[&str]],
    extra: Vec<String>,
    line: &str,
    text: &str,
) -> Vec<String> {
    let mut merged = extra;
    merged.extend(complete_path(text));
    complete_choices(synonyms, merged, line, text)
}

/// Expands a leading tilde in a completion path: `~`/`~/…` → `$HOME`,
/// `~user`/`~user/…` → that user's home (getpwnam). An unknown user, no `$HOME`,
/// or a non-Unix target leaves `text` unexpanded.
fn expand_tilde(text: &str) -> String {
    let Some(rest) = text.strip_prefix('~') else {
        return text.to_owned();
    };

    if rest.is_empty() || rest.starts_with('/') {
        return match std::env::var_os("HOME") {
            Some(home) => format!("{}{rest}", home.to_string_lossy()),
            None => text.to_owned(),
        };
    }

    let (user, tail) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    resolve_user_home(user).map_or_else(|| text.to_owned(), |home| format!("{home}{tail}"))
}

/// The home directory of a named user via getpwnam, or `None` (always on
/// non-Unix).
#[cfg(unix)]
fn resolve_user_home(user: &str) -> Option<String> {
    nix::unistd::User::from_name(user)
        .ok()
        .flatten()
        .map(|u| u.dir.to_string_lossy().into_owned())
}

#[cfg(not(unix))]
fn resolve_user_home(_user: &str) -> Option<String> {
    None
}

/// Directory entries matching the basename prefix in `text`. Directories carry a
/// trailing `/`; a `~`/`~user` prefix expands; a bare prefix completes against
/// the current directory. An unreadable directory yields no candidates.
#[must_use]
pub(crate) fn complete_path(text: &str) -> Vec<String> {
    use std::path::Path;

    let expanded = expand_tilde(text);

    let (dir, prefix) = match expanded.rfind('/') {
        Some(idx) => (expanded[..=idx].to_owned(), expanded[idx + 1..].to_owned()),
        None => (String::new(), expanded.clone()),
    };
    let read_dir = if dir.is_empty() {
        std::fs::read_dir(Path::new("."))
    } else {
        std::fs::read_dir(Path::new(&dir))
    };
    let Ok(entries) = read_dir else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with(&prefix) {
            continue;
        }
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        let mut candidate = format!("{dir}{name}");
        if is_dir {
            candidate.push('/');
        }
        out.push(candidate);
    }
    out.sort();
    out
}

/// Adds the repeatable `-t/--target` host argument: [`ArgAction::Append`], so
/// each occurrence names one host. Omitted, every enabled host is acted on.
pub fn add_hosts_arg(cmd: clap::Command) -> clap::Command {
    cmd.arg(
        Arg::new("hosts")
            .short('t')
            .long("target")
            .value_name("HOST")
            .action(ArgAction::Append)
            .help(
                "Host to act on. Can be used multiple times. \
                 If omitted all hosts are used",
            ),
    )
}

/// The parsed `-t/--target` hostnames, or `None` when the flag was omitted
/// (callers read it as "all enabled hosts").
#[must_use]
pub(crate) fn hosts_arg(args: &ArgMatches) -> Option<Vec<String>> {
    args.try_get_many::<String>("hosts")
        .ok()
        .flatten()
        .map(|it| it.cloned().collect())
}

/// Whether the invocation named explicit `-t` hosts: the fan-out skip rule keys
/// on this, so a typo'd `-t` fails loudly.
#[must_use]
pub(crate) fn named_hosts(args: &ArgMatches) -> bool {
    hosts_arg(args).is_some_and(|v| !v.is_empty())
}

/// Whether `-t` selects particular hosts: omitted, or the deprecated `all`,
/// it means every host.
#[must_use]
pub(crate) fn selects_hosts(args: &ArgMatches) -> bool {
    hosts_arg(args).is_some_and(|hosts| !hosts.is_empty() && !hosts.iter().any(|h| h == "all"))
}

/// Resolves the hostnames a host-phase command acts on, **without** consuming
/// the group.
///
/// * `-t host …` → exactly those hosts (membership-validated; only the enabled
///   among them when `enabled`).
/// * no `-t` → every enabled host.
/// * the deprecated `-t all` → every enabled host, with a warning.
///
/// Names rather than a new group, because `HostsGroup::select` consumes the
/// group and drops the unselected hosts. The caller drives the subset in place
/// via a [`Command::PerHost`](mtui_hosts::Command) map keyed on them.
///
/// # Errors
///
/// Returns [`HostError::NotConnected`](mtui_hosts::HostError) when a named
/// host is not in the group, except for the deprecated `all` sentinel which
/// degrades to every enabled host.
pub fn select_names(
    group: &HostsGroup,
    args: &ArgMatches,
    enabled: bool,
) -> Result<Vec<String>, mtui_hosts::HostError> {
    let is_enabled = |name: &str| {
        !enabled
            || group
                .get(name)
                .is_some_and(|t| t.state() != mtui_types::enums::TargetState::Disabled)
    };

    match hosts_arg(args) {
        Some(hosts) if selects_hosts(args) => {
            for name in &hosts {
                if !group.contains(name) {
                    return Err(mtui_hosts::HostError::NotConnected { host: name.clone() });
                }
            }
            Ok(hosts.into_iter().filter(|h| is_enabled(h)).collect())
        }
        Some(_) => {
            tracing::info!("Using all hosts. Warning: option 'all' is deprecated");
            Ok(group
                .names()
                .into_iter()
                .filter(|h| is_enabled(h))
                .collect())
        }
        None => Ok(group
            .names()
            .into_iter()
            .filter(|h| is_enabled(h))
            .collect()),
    }
}

/// [`select_names`] with its error surfaced as a [`CommandError`].
///
/// # Errors
///
/// [`CommandError::Other`] carrying the [`HostError`](mtui_hosts::HostError)
/// text when a named host is not connected.
pub(crate) fn select_hosts(
    group: &HostsGroup,
    args: &ArgMatches,
    enabled: bool,
) -> Result<Vec<String>, CommandError> {
    select_names(group, args, enabled).map_err(|e| CommandError::Other(e.to_string()))
}

/// The line for the disabled hosts named with `-t`, which [`select_hosts`] with
/// `enabled` drops; `None` when there is none.
pub(crate) fn named_disabled_line(group: &HostsGroup, args: &ArgMatches) -> Option<String> {
    let named = hosts_arg(args)?;
    let disabled: Vec<&str> = group
        .targets()
        .filter(|t| t.state() == mtui_types::enums::TargetState::Disabled)
        .map(mtui_hosts::Target::hostname)
        .filter(|h| named.iter().any(|n| n == h))
        .collect();
    (!disabled.is_empty()).then(|| format!("skipped disabled: {}", disabled.join(", ")))
}

/// Builds a [`Command::PerHost`](mtui_hosts::Command) map that runs `command` on
/// exactly `hosts`, leaving every other host in the group untouched.
#[must_use]
pub(crate) fn per_host(command: &str, hosts: &[String]) -> mtui_hosts::Command {
    mtui_hosts::Command::PerHost(
        hosts
            .iter()
            .map(|h| (h.clone(), command.to_owned()))
            .collect(),
    )
}

/// The `hosts` whose last command ended without an exit code (timeout, lost
/// link, killed), so whatever output it has may be cut short.
pub(crate) fn unanswered(group: &HostsGroup, hosts: &[String]) -> Vec<String> {
    hosts
        .iter()
        .filter(|h| group.get(h).is_some_and(|t| t.lastexit() == Some(-1)))
        .cloned()
        .collect()
}

/// Pages `output` through the session's display: the REPL drives
/// [`page_interactive`](crate::display::page_interactive) through the session's
/// [`Prompter`](mtui_hosts::Prompter); headless callers take
/// [`page`](crate::display::page), which forwards every line unpaged.
pub(crate) async fn page_output(session: &mut Session, output: &[String]) {
    if session.is_repl {
        let prompter = session.prompter().cloned();
        crate::display::page_interactive(output, &mut session.display, prompter.as_ref()).await;
    } else {
        let mut writer = |line: &str| session.display.println(line);
        crate::display::page(output, &mut writer);
    }
}

/// [`page_output`] for host output. The REPL's pager drops what a terminal
/// would act on, which can join a URL the record's mask saw in two parts, so
/// each line is masked and filtered on its own first; headless callers get the
/// record as it is.
pub(crate) async fn page_host_output(session: &mut Session, output: &[String]) {
    if session.is_repl {
        let shown: Vec<String> = output
            .iter()
            .map(|line| mtui_types::sanitize_text(line.trim_end_matches(['\r', '\n'])))
            .collect();
        page_output(session, &shown).await;
    } else {
        page_output(session, output).await;
    }
}

/// The arbiter that decides which template of this process holds a host. With
/// nothing loaded none is wired, but another session may hold hosts.
pub(super) fn arbiter_of(session: &Session) -> &'static mtui_hosts::HostArbiter {
    let wired = session.metadata().base().arbiter;
    wired.unwrap_or_else(mtui_hosts::get_arbiter)
}

/// The template that holds a host in this process, as `own` reads it: two
/// sessions can load the same update, so its RRID alone could name the caller.
pub(crate) fn holder_name(
    own: Option<&mtui_hosts::Owner>,
    (session, rrid): mtui_hosts::Owner,
) -> String {
    if own.is_some_and(|(own, _)| *own == session) {
        rrid
    } else {
        format!("another session's {rrid}")
    }
}

/// One line per host whose `op` operation lock did not release, also logged as a WARN.
pub(crate) fn stranded_locks(
    op: &str,
    outcomes: &std::collections::BTreeMap<String, mtui_hosts::LockOutcome>,
) -> Vec<String> {
    mtui_testreport::reports::warn_on_unlock_failures(op, outcomes)
        .iter()
        .map(|failure| {
            mtui_testreport::reports::unlock_failure_message(op, std::slice::from_ref(failure))
        })
        .collect()
}

/// An RRID naming an update that need not be loaded, refused unless it parses
/// and its canonical form stands in a URL path as one segment. The refusal is
/// the reason alone; the caller names the argument.
///
/// # Errors
///
/// The parse error, or why the id is not path-safe.
pub fn unloaded_rrid(raw: &str) -> Result<mtui_types::RequestReviewID, String> {
    let rrid = mtui_types::RequestReviewID::parse(raw).map_err(|e| e.to_string())?;
    if !rrid.is_path_safe() {
        return Err(
            "only letters, digits, `.`, `_` and `-` may stand between its colons".to_owned(),
        );
    }
    Ok(rrid)
}

pub use mtui_types::sanitize::one_line;

/// [`one_line`] at `limit` for a value shown on its own, or `?` when the value
/// is not empty but nothing printable is left of it, so it does not read as an
/// empty one. An empty value stays empty.
pub(crate) fn one_line_or_mark(text: &str, limit: usize) -> String {
    // Judged on the whole text: the truncation mark is not the value's own.
    if !text.is_empty() && one_line(text, None).trim().is_empty() {
        "?".to_owned()
    } else {
        one_line(text, Some(limit))
    }
}

/// The `arch-not-in-template` findings of `doc`, one bounded line each.
pub(crate) fn arch_notes(doc: &mtui_types::report_document::ReportDocument) -> Vec<String> {
    mtui_types::report_document::lint::uncovered_arches(doc)
        .iter()
        .map(|a| one_line(&a.message(), Some(crate::review::TEXT_LIMIT)))
        .collect()
}

/// What this session's `update` or `prepare` left on `host` and no completed
/// rollback settled, or `None`: the `warning:` line [`leftover_notices`] prints
/// without its prefix, and what [`update_left_guard`] refuses on.
fn update_left(host: &str, left: &mtui_hosts::HostLeftovers) -> Option<String> {
    let clean = |s: &str| one_line(s, None);
    let host = clean(host);
    if let Some(update) = &left.applied {
        let packages: std::collections::BTreeSet<String> = update
            .packages
            .iter()
            .chain(&left.prepared)
            .map(|p| clean(p))
            .collect();
        let rrid = update
            .rrid
            .as_deref()
            .map_or_else(|| "the update".to_owned(), clean);
        let how = match update.applied {
            mtui_hosts::Applied::Confirmed => "applied",
            mtui_hosts::Applied::Partly => "may be partly applied",
        };
        Some(format!(
            "{host}: {rrid} {how} ({}) and not rolled back",
            packages.into_iter().collect::<Vec<_>>().join(", ")
        ))
    } else if !left.prepared.is_empty() {
        let packages: std::collections::BTreeSet<String> =
            left.prepared.iter().map(|p| clean(p)).collect();
        let some = if packages.len() == 1 { "it" } else { "some" };
        Some(format!(
            "{host}: `prepare` ran for {} and neither a `downgrade` nor an `uninstall` \
             followed ({some} may have been installed before)",
            packages.into_iter().collect::<Vec<_>>().join(", ")
        ))
    } else {
        None
    }
}

/// What a refused removal would have dropped.
pub(crate) enum Removal<'a> {
    /// `remove_host`'s selected hosts.
    Hosts,
    /// `unload` of the template loaded under this RRID.
    Template(&'a str),
    /// `command`'s reload of the template loaded under `rrid`, overridden by
    /// the boolean argument `flag`.
    Reload {
        command: &'a str,
        rrid: &'a str,
        flag: &'a str,
    },
}

/// Refuses, before anything is torn down, a removal that would drop a host
/// still carrying this session's un-rolled-back update or `prepare`, unless
/// `force` is set. Each such host's line goes to the display first.
pub(crate) fn update_left_guard(
    session: &mut Session,
    leftovers: &std::collections::BTreeMap<String, mtui_hosts::HostLeftovers>,
    removal: Removal<'_>,
    force: bool,
) -> Result<(), CommandError> {
    if force {
        return Ok(());
    }
    let mut hosts = Vec::new();
    for (host, left) in leftovers {
        if let Some(line) = update_left(host, left) {
            session.display.println(&line);
            hosts.push(one_line(host, None));
        }
    }
    if hosts.is_empty() {
        return Ok(());
    }
    let (refused, anyway, flag) = match removal {
        Removal::Hosts => (
            "remove_host refused, nothing was removed".to_owned(),
            "remove",
            "force",
        ),
        Removal::Template(rrid) => (
            format!("unload refused, {rrid} stays loaded"),
            "unload",
            "force",
        ),
        Removal::Reload {
            command,
            rrid,
            flag,
        } => (
            format!("{command} refused, {rrid} was not reloaded"),
            "reload",
            flag,
        ),
    };
    Err(CommandError::Other(format!(
        "{refused}: this session's update or `prepare` is still on {}; run `downgrade` there \
         first (`uninstall` also settles packages only `prepare` ran for), or pass --{} \
         ({flag}=true over MCP) to {anyway} anyway",
        hosts.join(", "),
        flag.replace('_', "-")
    )))
}

/// [`update_left_guard`] for `command`'s reload of `rrid`, which tears down
/// the loaded report's hosts; nothing to refuse when `rrid` is not loaded.
pub(crate) fn reload_update_left_guard(
    session: &mut Session,
    command: &str,
    rrid: &str,
    flag: &str,
    force: bool,
) -> Result<(), CommandError> {
    if force {
        return Ok(());
    }
    match session.with_report(rrid, |r| r.base().targets.leftovers()) {
        Ok(leftovers) => update_left_guard(
            session,
            &leftovers,
            Removal::Reload {
                command,
                rrid,
                flag,
            },
            false,
        ),
        Err(crate::session::ReportAccess::Busy) => Err(CommandError::TemplateBusy(rrid.to_owned())),
        Err(crate::session::ReportAccess::NotLoaded) => Ok(()),
    }
}

/// One `warning:` line per host whose packages changed since connect, or
/// that could not be compared; an unchanged host gets none.
pub(crate) fn package_diff_notices(
    diffs: &std::collections::BTreeMap<
        String,
        Result<mtui_types::package_set::PackageDiff, String>,
    >,
) -> Vec<String> {
    diffs
        .iter()
        .filter_map(|(host, outcome)| {
            let host = one_line(host, None);
            match outcome {
                Ok(diff) if diff.is_empty() => None,
                Ok(diff) => Some(format!(
                    "warning: {host}: packages changed since mtui connected it: added {}, \
                     removed {}, changed {}",
                    diff.added.len(),
                    diff.removed.len(),
                    diff.changed.len()
                )),
                Err(why) => Some(format!(
                    "warning: {host}: packages not compared with those at connect: {}",
                    one_line(why, Some(crate::review::TEXT_LIMIT))
                )),
            }
        })
        .collect()
}

/// One `warning:` line per item this session left on a closed host, shared by
/// `remove_host`, `unload`, `quit` and a reload that replaces a template. The
/// update line is the one `remove_host` and `unload` refuse on unless
/// `--force` is passed.
pub fn leftover_notices(
    leftovers: &std::collections::BTreeMap<String, mtui_hosts::HostLeftovers>,
) -> Vec<String> {
    use mtui_hosts::{CloseRelease, TestRepos};

    let clean = |s: &str| one_line(s, None);
    let mut lines = Vec::new();
    for (host, left) in leftovers {
        if let Some(line) = update_left(host, left) {
            lines.push(format!("warning: {line}"));
        }
        let host = clean(host);
        let holds = [
            (left.operation_lock, "operation lock", "stale_age", "-f"),
            (left.pool_claim, "pool claim", "pool_stale_age", "-p -f"),
        ];
        for (why, what, age, flags) in holds {
            let why = match why {
                None => continue,
                Some(CloseRelease::TakenOver) => {
                    lines.push(format!(
                        "warning: {host}: {what} now belongs to another owner, so the close did \
                         not release it"
                    ));
                    continue;
                }
                Some(CloseRelease::LinkDown) => "link down",
                Some(CloseRelease::Attempted) => "release failed",
                Some(CloseRelease::Unfinished) => "teardown abandoned",
            };
            lines.push(format!(
                "warning: {host}: {what} not released ({why}); unless the host reboots, it \
                 stays until it is older than [lock] {age} or someone runs \
                 `unlock -t {host} {flags}` once the host is attached (`add_host -t \
                 {host}` with no update loaded)"
            ));
        }
        if left.test_repos.is_left() {
            let repos = if left.test_repos == TestRepos::Unknown {
                format!("may still be configured ({})", TestRepos::UNREPORTED)
            } else {
                "are still configured".to_owned()
            };
            lines.push(format!(
                "warning: {host}: the test update repositories {repos}; with the update \
                 loaded, reconnect the host and run `set_repo --remove`"
            ));
        }
        if !left.installed.is_empty() {
            let packages: std::collections::BTreeSet<String> =
                left.installed.iter().map(|p| clean(p)).collect();
            let packages: Vec<String> = packages.into_iter().collect();
            let (them, some) = if packages.len() == 1 {
                ("it", "it may have been installed before")
            } else {
                ("them", "some may have been installed before")
            };
            lines.push(format!(
                "warning: {host}: `install` ran for {} and no later `uninstall` removed {them} \
                 ({some})",
                packages.join(", ")
            ));
        }
    }
    lines
}

/// How many of a host's [`earlier_update_notices`] are named one by one.
const EARLIER_UPDATES_SHOWN: usize = 3;

/// What the host's pool `claim` says of `update`'s session, and whether it is
/// a live lease this process does not hold; `None` when it cannot tell.
fn claim_clause(
    update: &mtui_hosts::EarlierUpdate,
    claim: Option<&mtui_hosts::target::LockRow>,
) -> Option<(String, bool)> {
    let claim = claim.filter(|c| !c.invalid)?;
    if claim.locked_by != update.user || claim.comment != update.rrid {
        return Some((
            "the host carries no pool claim of that session (a host named by a template \
             never does), unless that session is still testing"
                .to_owned(),
            false,
        ));
    }
    let ago = super::report_check::ago(std::time::Duration::from_secs(claim.lease_age_secs?));
    match claim.lease? {
        mtui_hosts::LeaseState::Live => Some((
            format!("that session's pool claim was renewed {ago}, so it is likely still testing"),
            !claim.this_process,
        )),
        mtui_hosts::LeaseState::Expired => Some((
            format!("that session is gone (its pool claim's lease expired, last renewed {ago})"),
            false,
        )),
        mtui_hosts::LeaseState::Unknown => None,
    }
}

/// One `warning:` line per update or prepare `host`'s history records as
/// unsettled, newest first, then a count of those not named. `loaded` is the
/// session's RRID: that update's line points at `downgrade`, that prepare's at
/// `uninstall`. `claim`, the host's pool claim, says whether the entry's
/// session is still testing.
pub(crate) fn earlier_update_notices(
    host: &str,
    updates: &[mtui_hosts::EarlierUpdate],
    loaded: &str,
    claim: Option<&mtui_hosts::target::LockRow>,
) -> Vec<String> {
    let clean = |s: &str| one_line(s, None);
    let host = clean(host);
    let utc = |when: u64| {
        i64::try_from(when)
            .ok()
            .and_then(|secs| chrono::DateTime::from_timestamp(secs, 0))
            .map_or_else(
                || when.to_string(),
                |dt| dt.format("%Y-%m-%d %H:%M").to_string(),
            )
    };
    let mut lines: Vec<String> = updates
        .iter()
        .take(EARLIER_UPDATES_SHOWN)
        .map(|update| {
            let when = utc(update.when);
            let packages: Vec<String> = update.packages.iter().map(|p| clean(p)).collect();
            let (lead, own) = if update.kind == mtui_hosts::EarlierKind::Prepare {
                (
                    "its packages may still be installed",
                    "`uninstall` removes the ones only `prepare` added",
                )
            } else {
                ("it may still be applied", "`downgrade` rolls it back")
            };
            let then = match (update.rrid == loaded, claim_clause(update, claim)) {
                (true, Some((clause, true))) => format!("{lead}; {own}; {clause}"),
                (true, _) => format!("{lead}; {own}"),
                (false, Some((clause, _))) => format!("{lead}; {clause}"),
                (false, None) => format!("{lead}, unless that session is still testing"),
            };
            if update.kind == mtui_hosts::EarlierKind::Prepare {
                return format!(
                    "warning: {host}: history records a prepare for {} by {} on {when} UTC ({}) \
                     with no later update, downgrade or uninstall; {then}",
                    clean(&update.rrid),
                    clean(&update.user),
                    packages.join(", ")
                );
            }
            let after = update.rollback_sent.as_ref().map_or_else(
                || " with no later downgrade".to_owned(),
                |sent| {
                    format!(
                        "; a downgrade was sent by {} on {} UTC but none is recorded as completed",
                        clean(&sent.user),
                        utc(sent.when)
                    )
                },
            );
            format!(
                "warning: {host}: history records an update of {} by {} on {when} UTC ({}){after}; \
                 {then}",
                clean(&update.rrid),
                clean(&update.user),
                packages.join(", ")
            )
        })
        .collect();
    let more = updates.len().saturating_sub(EARLIER_UPDATES_SHOWN);
    if more > 0 {
        lines.push(format!("warning: {host}: (+{more} more)"));
    }
    lines
}

/// A `Config` that provably cannot reap: the only constructor clears both reap
/// flags, so connecting to survey a host cannot force-remove another tester's
/// operation lock or pool claim. It also caps the connect budget at
/// [`PROBE_CONNECT_SECS`].
mod probe_config {
    pub(crate) struct ProbeConfig(mtui_config::Config);

    impl ProbeConfig {
        pub(crate) fn new(config: &mtui_config::Config) -> Self {
            let mut config = config.clone();
            config.lock_reap_stale = false;
            config.pool_reap_stale = false;
            config.connect_timeout = config.connect_timeout.min(super::PROBE_CONNECT_SECS);
            Self(config)
        }

        pub(crate) fn get(&self) -> &mtui_config::Config {
            &self.0
        }

        /// The whole probe's budget, `[connection] probe_timeout`.
        pub(crate) fn deadline(&self) -> std::time::Duration {
            std::time::Duration::from_secs(self.0.probe_timeout)
        }
    }
}
pub(crate) use probe_config::ProbeConfig;

/// An ad-hoc probe's per-host connect budget, in seconds, when below
/// `[connection] connect_timeout`: a survey reports a slow host, it does not wait on it.
pub(crate) const PROBE_CONNECT_SECS: u64 = 10;

/// Builds the not-yet-connected [`Target`](mtui_hosts::Target) an ad-hoc probe
/// reads one host through; a seam so tests probe mock connections.
pub(crate) type Connector = fn(&mtui_config::Config, &str) -> mtui_hosts::Target;

/// The production [`Connector`]: a real SSH target.
pub(crate) fn ssh_target(config: &mtui_config::Config, name: &str) -> mtui_hosts::Target {
    #[cfg(test)]
    assert!(
        name.ends_with(".invalid") || name.starts_with("127.0.0.1:"),
        "test dialled real host {name}: inject a mock or use a .invalid name"
    );
    mtui_hosts::Target::new(
        config,
        name.to_owned(),
        mtui_types::enums::TargetState::Enabled,
    )
}

/// `tp`'s per-arch queries, one per distinct arch, or `None` when parsing its
/// query `line` does not give back the platform's own base, addon and archs:
/// a lost base or addon would match any host, an empty arch any arch.
pub(crate) fn read_platform(
    tp: &mtui_types::report_document::TestPlatform,
    line: &str,
) -> Option<Vec<mtui_datasources::refhost::Attributes>> {
    use mtui_datasources::refhost::Attributes;
    let mut attrs = Attributes::from_testplatform(line);
    let mut want: Vec<&str> = tp.archs.iter().map(String::as_str).collect();
    want.sort_unstable();
    want.dedup();
    let mut got: Vec<&str> = attrs.iter().map(Attributes::arch).collect();
    got.sort_unstable();
    got.dedup();
    let names_read = attrs.iter().all(|a| {
        a.product().is_some_and(|p| p.name == tp.base.class)
            && a.addons()
                .iter()
                .map(|x| x.name.as_str())
                .eq(tp.addon.iter().map(|x| x.class.as_str()))
    });
    if want.contains(&"") || want != got || !names_read {
        return None;
    }
    let mut seen = std::collections::HashSet::new();
    attrs.retain(|a| seen.insert(a.arch().to_owned()));
    Some(attrs)
}

/// The refhosts inventory factory, downloading over the session's pooled
/// `http` when there is one.
pub(crate) fn refhosts_factory(
    config: &mtui_config::Config,
    http: Option<mtui_datasources::HttpClient>,
) -> mtui_datasources::refhost::RefhostsFactory {
    use mtui_datasources::http::VerifyPolicy;
    use mtui_datasources::refhost::RefhostsFactory;
    let cache = config.refhosts_path.clone();
    match http {
        Some(http) => RefhostsFactory::production_with_client(cache, http),
        None => RefhostsFactory::production(cache, VerifyPolicy::from_config(&config.ssl_verify)),
    }
}

/// The refhost inventory, resolved through the configured resolvers.
///
/// # Errors
/// [`CommandError::Other`] when the resolvers all fail.
pub(crate) async fn resolve_inventory(
    config: &mtui_config::Config,
    http: Option<mtui_datasources::HttpClient>,
) -> Result<mtui_datasources::Refhosts, CommandError> {
    use mtui_datasources::refhost::ResolveConfig;
    refhosts_factory(config, http)
        .resolve(ResolveConfig {
            refhosts_resolvers: &config.refhosts_resolvers,
            refhosts_path: &config.refhosts_path,
            refhosts_https_uri: &config.refhosts_https_uri,
            refhosts_https_expiration: config.refhosts_https_expiration,
        })
        .await
        .map_err(|e| CommandError::Other(format!("refhosts resolve failed: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mtui_hosts::{HostsGroup, MockConnection, Target};
    use mtui_types::enums::TargetState;

    /// The truncation mark is not printable text of the value's own.
    #[test]
    fn blank_text_is_marked_whatever_its_length() {
        for blank in [" ".repeat(3), " ".repeat(4), "\n".repeat(4)] {
            assert_eq!(one_line_or_mark(&blank, 3), "?", "{blank:?}");
        }
        assert_eq!(one_line_or_mark("", 3), "");
        assert_eq!(one_line_or_mark("   x", 3), "   …[truncated]");
    }

    /// A revision names one template's document, so `--if-revision` never
    /// fans out in the five commands that take it. Mutation caught: a command's
    /// pin dropped.
    #[test]
    fn if_revision_acts_on_one_template() {
        use crate::command::{Scope, resolved_scope};
        use crate::commands::apicall::Reject;
        use crate::commands::approve::Approve;
        use crate::commands::commit::Commit;
        use crate::commands::export::Export;
        use crate::commands::request_review::RequestReview;

        let commands: [(&dyn Command, &[&str]); 5] = [
            (&Approve, &[]),
            (&Reject, &["-r", "regression"]),
            (&RequestReview, &[]),
            (&Export, &[]),
            (&Commit, &[]),
        ];
        for (command, base) in commands {
            let name = command.name();
            let scope_on = |extra: &[&str], repl: bool| {
                let args = crate::engine::command_parser(command)
                    .try_get_matches_from([base, extra].concat())
                    .expect(name);
                resolved_scope(command, &args, repl)
            };
            let scope = |extra: &[&str]| scope_on(extra, true);
            let refused = ["--if-revision", "r000000000000", "--all-templates"];
            assert_eq!(
                scope_on(&refused, true).expect_err(name).to_string(),
                "--if-revision names one template's document; drop --all-templates and pick \
                 one with -T",
                "{name}"
            );
            assert_eq!(
                scope_on(&refused, false).expect_err(name).to_string(),
                "if_revision names one template's document; drop all_templates and pick one \
                 with template=<RRID>",
                "{name}"
            );
            assert_eq!(
                scope(&["--if-revision", "r000000000000"]).expect(name),
                Scope::Explicit,
                "{name}"
            );
            assert_eq!(
                scope(&["--if-revision", "r000000000000", "--all-templates=false"]).expect(name),
                Scope::Explicit,
                "{name}"
            );
            assert_eq!(scope(&[]).expect(name), command.scope(), "{name}");
            assert_eq!(
                scope(&["--all-templates"]).expect(name),
                command.scope(),
                "{name}"
            );
        }
        assert_eq!(Export.scope(), Scope::Fanout);
    }

    fn cmd() -> clap::Command {
        add_hosts_arg(clap::Command::new("t").no_binary_name(true))
    }

    /// A reply already in hand outranks a cancel that lands with it; repeated
    /// because an unbiased `select!` picks either branch at random.
    #[tokio::test]
    async fn a_ready_reply_outranks_a_simultaneous_cancel() {
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        for _ in 0..64 {
            assert_eq!(unless_cancelled(&cancel, async { 7 }).await, Some(7));
        }
    }

    #[tokio::test]
    async fn a_cancel_abandons_a_pending_reply() {
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        assert_eq!(
            unless_cancelled(&cancel, std::future::pending::<()>()).await,
            None
        );
    }

    /// Catches a host's unreadable line quoted at whatever length it has.
    #[test]
    fn package_diff_notices_bound_a_quoted_host_line() {
        let why = format!(
            "the current package set was not read: the listing has an unreadable line \"{}\nx\"",
            "x".repeat(5000)
        );
        let lines = package_diff_notices(&std::collections::BTreeMap::from([(
            "h1".to_owned(),
            Err(why),
        )]));
        assert_eq!(lines.len(), 1);
        assert!(!lines[0].contains('\n'), "{:?}", lines[0]);
        assert!(lines[0].len() < 500, "{}", lines[0].len());
    }

    #[test]
    fn leftover_notices_names_an_abandoned_release_and_omits_clean_hosts() {
        use mtui_hosts::{CloseRelease, HostLeftovers};

        let leftovers = std::collections::BTreeMap::from([(
            "h1".to_owned(),
            HostLeftovers {
                operation_lock: Some(CloseRelease::Unfinished),
                ..Default::default()
            },
        )]);
        assert_eq!(
            leftover_notices(&leftovers),
            [
                "warning: h1: operation lock not released (teardown abandoned); unless the host \
              reboots, it stays until it is older than [lock] stale_age or someone runs \
              `unlock -t h1 -f` once the host is attached (`add_host -t h1` with \
              no update loaded)"
            ]
        );
        let one = std::collections::BTreeMap::from([(
            "h1".to_owned(),
            HostLeftovers {
                installed: vec!["pkg-a".to_owned()],
                ..Default::default()
            },
        )]);
        assert_eq!(
            leftover_notices(&one),
            [
                "warning: h1: `install` ran for pkg-a and no later `uninstall` removed it (it \
                 may have been installed before)"
            ]
        );
        let unknown = std::collections::BTreeMap::from([(
            "h1".to_owned(),
            HostLeftovers {
                test_repos: mtui_hosts::TestRepos::Unknown,
                ..Default::default()
            },
        )]);
        assert_eq!(
            leftover_notices(&unknown),
            [
                "warning: h1: the test update repositories may still be configured (their removal \
                 is not confirmed); with the update loaded, reconnect the host and run \
                 `set_repo --remove`"
            ]
        );
        let removed = std::collections::BTreeMap::from([(
            "h1".to_owned(),
            HostLeftovers {
                test_repos: mtui_hosts::TestRepos::Removed,
                ..Default::default()
            },
        )]);
        assert!(leftover_notices(&removed).is_empty());
        let clean = std::collections::BTreeMap::from([("h2".to_owned(), HostLeftovers::default())]);
        assert!(leftover_notices(&clean).is_empty());
    }

    #[test]
    fn leftover_notices_name_an_applied_update_first() {
        use mtui_hosts::{Applied, AppliedUpdate, CloseRelease, HostLeftovers};

        let update = |applied| AppliedUpdate {
            rrid: Some("SUSE:Maintenance:47454:435491".to_owned()),
            packages: vec!["libnfs8".to_owned(), "libnfs-devel".to_owned()],
            applied,
        };
        let leftovers = std::collections::BTreeMap::from([
            (
                "riguel".to_owned(),
                HostLeftovers {
                    operation_lock: Some(CloseRelease::LinkDown),
                    applied: Some(update(Applied::Confirmed)),
                    prepared: vec!["libnfs-devel".to_owned(), "libnfs-utils".to_owned()],
                    ..Default::default()
                },
            ),
            (
                "tyr".to_owned(),
                HostLeftovers {
                    applied: Some(update(Applied::Partly)),
                    ..Default::default()
                },
            ),
        ]);
        let notices = leftover_notices(&leftovers);
        assert_eq!(
            notices[0],
            "warning: riguel: SUSE:Maintenance:47454:435491 applied (libnfs-devel, \
             libnfs-utils, libnfs8) and not rolled back"
        );
        assert!(
            notices[1].starts_with("warning: riguel: operation lock not released"),
            "{notices:?}"
        );
        assert_eq!(
            notices[2..],
            [
                "warning: tyr: SUSE:Maintenance:47454:435491 may be partly applied (libnfs-devel, \
              libnfs8) and not rolled back"
            ]
        );

        let unnamed = std::collections::BTreeMap::from([(
            "h1".to_owned(),
            HostLeftovers {
                applied: Some(AppliedUpdate {
                    rrid: None,
                    ..update(Applied::Confirmed)
                }),
                ..Default::default()
            },
        )]);
        assert_eq!(
            leftover_notices(&unnamed),
            ["warning: h1: the update applied (libnfs-devel, libnfs8) and not rolled back"]
        );

        let prepared = |names: &[&str]| {
            std::collections::BTreeMap::from([(
                "h1".to_owned(),
                HostLeftovers {
                    prepared: names.iter().map(|&n| n.to_owned()).collect(),
                    ..Default::default()
                },
            )])
        };
        assert_eq!(
            leftover_notices(&prepared(&["pkg-a"])),
            [
                "warning: h1: `prepare` ran for pkg-a and neither a `downgrade` nor an \
              `uninstall` followed (it may have been installed before)"
            ]
        );
        assert_eq!(
            leftover_notices(&prepared(&["pkg-b", "pkg-a"])),
            [
                "warning: h1: `prepare` ran for pkg-a, pkg-b and neither a `downgrade` nor an \
              `uninstall` followed (some may have been installed before)"
            ]
        );
    }

    #[test]
    fn update_left_is_the_warning_without_its_prefix() {
        use mtui_hosts::{Applied, AppliedUpdate, CloseRelease, HostLeftovers};

        let cases = [
            HostLeftovers {
                applied: Some(AppliedUpdate {
                    rrid: Some("SUSE:Maintenance:1:1".to_owned()),
                    packages: vec!["pkg-a".to_owned()],
                    applied: Applied::Confirmed,
                }),
                prepared: vec!["pkg-b".to_owned()],
                ..Default::default()
            },
            HostLeftovers {
                prepared: vec!["pkg-b".to_owned()],
                ..Default::default()
            },
        ];
        for left in cases {
            let line = update_left("h\n1", &left).expect("an update is left");
            let map = std::collections::BTreeMap::from([("h\n1".to_owned(), left)]);
            assert_eq!(leftover_notices(&map)[0], format!("warning: {line}"));
            assert!(line.starts_with("h 1: "), "{line}");
        }
        let other = HostLeftovers {
            operation_lock: Some(CloseRelease::LinkDown),
            installed: vec!["pkg-a".to_owned()],
            test_repos: mtui_hosts::TestRepos::Configured,
            ..Default::default()
        };
        assert_eq!(update_left("h1", &other), None);
    }

    #[test]
    fn update_left_guard_text_is_pinned() {
        use mtui_hosts::HostLeftovers;

        let left = |prepared: &[&str]| HostLeftovers {
            prepared: prepared.iter().map(|&p| p.to_owned()).collect(),
            ..Default::default()
        };
        let leftovers = std::collections::BTreeMap::from([
            ("h1".to_owned(), left(&["pkg-a"])),
            ("h2".to_owned(), left(&[])),
            ("h\t3".to_owned(), left(&["pkg-b"])),
        ]);
        let (mut session, buf) = crate::commands::testkit::empty_session();
        let err = update_left_guard(&mut session, &leftovers, Removal::Hosts, false).unwrap_err();
        assert_eq!(
            err.to_string(),
            "remove_host refused, nothing was removed: this session's update or `prepare` is \
             still on h 3, h1; run `downgrade` there first (`uninstall` also settles packages \
             only `prepare` ran for), or pass --force (force=true over MCP) to remove anyway"
        );
        assert_eq!(
            buf.contents(),
            "h 3: `prepare` ran for pkg-b and neither a `downgrade` nor an `uninstall` followed \
             (it may have been installed before)\nh1: `prepare` ran for pkg-a and neither a \
             `downgrade` nor an `uninstall` followed (it may have been installed before)\n"
        );
        let err = update_left_guard(
            &mut session,
            &leftovers,
            Removal::Template("SUSE:Maintenance:1:1"),
            false,
        )
        .unwrap_err();
        assert!(
            err.to_string().starts_with(
                "unload refused, SUSE:Maintenance:1:1 stays loaded: this session's update"
            ) && err.to_string().ends_with("to unload anyway"),
            "{err}"
        );

        let (mut session, buf) = crate::commands::testkit::empty_session();
        update_left_guard(&mut session, &leftovers, Removal::Hosts, true).unwrap();
        let clean = std::collections::BTreeMap::from([("h2".to_owned(), left(&[]))]);
        update_left_guard(&mut session, &clean, Removal::Hosts, false).unwrap();
        assert_eq!(buf.contents(), "");
    }

    #[test]
    fn leftover_notices_keep_each_notice_on_one_line() {
        use mtui_hosts::HostLeftovers;

        let leftovers = std::collections::BTreeMap::from([(
            "h\u{1b}[31m1\nwarning: forged".to_owned(),
            HostLeftovers {
                installed: vec!["pkg-a\nwarning: h2: forged".to_owned(), "pkg\tb".to_owned()],
                ..Default::default()
            },
        )]);
        assert_eq!(
            leftover_notices(&leftovers),
            [
                "warning: h1 warning: forged: `install` ran for pkg b, pkg-a warning: h2: forged \
                 and no later `uninstall` removed them (some may have been installed before)"
            ]
        );
    }

    #[test]
    fn leftover_notices_leave_a_taken_over_claim_to_its_owner() {
        use mtui_hosts::{CloseRelease, HostLeftovers};

        let leftovers = std::collections::BTreeMap::from([(
            "h1".to_owned(),
            HostLeftovers {
                pool_claim: Some(CloseRelease::TakenOver),
                ..Default::default()
            },
        )]);
        assert_eq!(
            leftover_notices(&leftovers),
            [
                "warning: h1: pool claim now belongs to another owner, so the close did not \
                 release it"
            ]
        );
    }

    #[test]
    fn complete_choices_offers_flags_and_extras_by_prefix() {
        let out = complete_choices(
            &[&["-t", "--target"]],
            vec!["host1".to_owned(), "host2".to_owned()],
            "run ",
            "",
        );
        assert_eq!(out, vec!["-t", "--target", "host1", "host2"]);

        // Prefix filter on a flag.
        assert_eq!(
            complete_choices(&[&["-t", "--target"]], vec![], "run ", "--"),
            vec!["--target"]
        );
        // Prefix filter on an extra.
        assert_eq!(
            complete_choices(&[&["-t"]], vec!["host1".to_owned()], "run ", "ho"),
            vec!["host1"]
        );
    }

    #[test]
    fn complete_choices_drops_used_synonym_group() {
        // `-t` already typed → neither `-t` nor `--target` is offered again.
        let out = complete_choices(
            &[&["-t", "--target"]],
            vec!["host1".to_owned()],
            "run -t host1 ",
            "",
        );
        assert_eq!(out, vec!["host1"]);
        // The long form counts too.
        let out = complete_choices(&[&["-t", "--target"]], vec![], "run --target host1 ", "-");
        assert!(out.is_empty());
    }

    #[test]
    fn complete_choices_expands_bundled_short_flags() {
        // `-if` on the line consumes both the `-i/-f` groups.
        let out = complete_choices(
            &[
                &["-i", "--installed"],
                &["-f", "--force"],
                &["-t", "--target"],
            ],
            vec![],
            "prepare -if ",
            "-",
        );
        // Only the -t group survives.
        assert_eq!(out, vec!["-t", "--target"]);
    }

    #[test]
    fn complete_choices_exact_match_short_circuits() {
        let out = complete_choices(
            &[&["-t", "--target"]],
            vec!["host1".to_owned()],
            "run ",
            "host1",
        );
        assert_eq!(out, vec!["host1"]);
    }

    struct Synth(std::sync::Arc<std::sync::atomic::AtomicUsize>);

    #[async_trait::async_trait]
    impl Command for Synth {
        fn name(&self) -> &'static str {
            "synth"
        }
        fn scope(&self) -> crate::command::Scope {
            crate::command::Scope::Single
        }
        fn configure(&self, cmd: clap::Command) -> clap::Command {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            cmd.arg(
                Arg::new("alpha")
                    .short('a')
                    .long("alpha")
                    .visible_short_alias('A')
                    .visible_alias("first")
                    .alias("secret"),
            )
            .arg(Arg::new("beta").long("beta"))
            .arg(Arg::new("quiet").short('q').action(ArgAction::SetTrue))
            .arg(Arg::new("hidden").long("hidden").hide(true))
            .arg(Arg::new("pos"))
        }
        async fn call(&self, _: &mut Session, _: &ArgMatches) -> Result<(), CommandError> {
            Ok(())
        }
    }

    fn synth() -> Synth {
        Synth(std::sync::Arc::default())
    }

    #[test]
    fn completion_flags_group_visible_spellings_in_the_order_given() {
        assert_eq!(
            completion_flags(&synth(), &["beta", "alpha", "quiet"]),
            vec![
                vec!["--beta"],
                vec!["-a", "-A", "--alpha", "--first"],
                vec!["-q"],
            ]
        );
    }

    #[test]
    #[should_panic(expected = "has no argument `nope`")]
    fn completion_flags_rejects_an_unknown_id() {
        let _ = completion_flags(&synth(), &["nope"]);
    }

    #[test]
    #[should_panic(expected = "argument `hidden` has no offered flag spelling")]
    fn completion_flags_rejects_a_hidden_flag() {
        let _ = completion_flags(&synth(), &["hidden"]);
    }

    #[test]
    #[should_panic(expected = "argument `pos` has no offered flag spelling")]
    fn completion_flags_rejects_a_positional() {
        let _ = completion_flags(&synth(), &["pos"]);
    }

    #[test]
    fn complete_flag_groups_drops_a_whole_group_whichever_alias_was_typed() {
        let flags = completion_flags(&synth(), &["alpha", "beta"]);
        for line in ["synth --alpha ", "synth -A ", "synth --first "] {
            assert_eq!(complete_flag_groups(&flags, vec![], line, "-"), ["--beta"]);
        }
    }

    #[test]
    fn complete_flag_groups_expands_bundled_shorts_and_keeps_first_seen_order() {
        let flags = completion_flags(&synth(), &["alpha", "beta", "quiet"]);
        assert_eq!(
            complete_flag_groups(&flags, vec![], "synth -aq ", "-"),
            ["--beta"]
        );
        assert_eq!(
            complete_flag_groups(
                &flags,
                vec!["--beta".to_owned(), "h".to_owned()],
                "synth ",
                ""
            ),
            ["-a", "-A", "--alpha", "--first", "--beta", "-q", "h"]
        );
        assert_eq!(
            complete_flag_groups(&flags, vec!["-a".to_owned()], "synth ", "-a"),
            ["-a"]
        );
    }

    #[test]
    fn cached_flags_build_the_parser_once_however_often_completion_runs() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let flags = std::sync::LazyLock::new(|| {
            completion_flags(&Synth(calls.clone()), &["alpha", "beta", "quiet"])
        });
        for _ in 0..5 {
            let _ = complete_flag_groups(&flags, vec![], "synth ", "-");
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn complete_choices_dedupes_preserving_order() {
        let out = complete_choices(
            &[&["-t"]],
            vec!["-t".to_owned(), "host1".to_owned(), "host1".to_owned()],
            "run ",
            "",
        );
        assert_eq!(out, vec!["-t", "host1"]);
    }

    #[test]
    fn complete_path_lists_and_marks_dirs() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("alpha.txt"), "x").unwrap();
        std::fs::create_dir(dir.path().join("apex")).unwrap();
        let base = format!("{}/", dir.path().display());

        let a = complete_path(&format!("{base}a"));
        assert!(a.iter().any(|c| c.ends_with("alpha.txt")));
        assert!(a.iter().any(|c| c.ends_with("apex/")));
    }

    #[test]
    fn complete_path_unreadable_is_empty() {
        assert!(complete_path("/no/such/dir/x").is_empty());
    }

    #[test]
    fn expand_tilde_bare_and_slash_use_home() {
        let home = std::env::var_os("HOME").map(|h| h.to_string_lossy().into_owned());
        let Some(home) = home else {
            return; // no HOME in this environment; nothing to assert.
        };
        assert_eq!(expand_tilde("~"), home);
        assert_eq!(expand_tilde("~/a/b"), format!("{home}/a/b"));
    }

    #[test]
    fn expand_tilde_non_tilde_passthrough() {
        assert_eq!(expand_tilde("/abs/path"), "/abs/path");
        assert_eq!(expand_tilde("rel/path"), "rel/path");
    }

    #[cfg(unix)]
    #[test]
    fn expand_tilde_resolves_named_user_home() {
        // The *current* user is always in the password DB, so the test is
        // hermetic and assumes nothing about root/nobody.
        let Some(me) = nix::unistd::User::from_uid(nix::unistd::getuid())
            .ok()
            .flatten()
        else {
            return;
        };
        let home = me.dir.to_string_lossy().into_owned();
        let name = &me.name;
        assert_eq!(expand_tilde(&format!("~{name}")), home);
        assert_eq!(expand_tilde(&format!("~{name}/x")), format!("{home}/x"));
    }

    #[test]
    fn expand_tilde_unknown_user_is_unexpanded() {
        let text = "~nosuchuser123456/x";
        assert_eq!(expand_tilde(text), text);
    }

    #[test]
    fn complete_path_unknown_user_is_empty() {
        assert!(complete_path("~nosuchuser123456/x").is_empty());
    }

    #[test]
    fn complete_choices_filelist_merges_files_and_flags() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("payload.bin"), "x").unwrap();
        let path = format!("{}/pay", dir.path().display());

        let out = complete_choices_filelist(&[&["-t"]], vec![], "put ", &path);
        assert!(out.iter().any(|c| c.ends_with("payload.bin")));
    }

    fn parse(argv: &[&str]) -> ArgMatches {
        cmd().try_get_matches_from(argv).unwrap()
    }

    fn group(hosts: &[(&str, TargetState)]) -> HostsGroup {
        let targets = hosts
            .iter()
            .map(|(h, state)| {
                Target::with_connection(*h, *state, Box::new(MockConnection::new(*h)))
            })
            .collect();
        HostsGroup::new(targets, false)
    }

    #[test]
    fn hosts_arg_none_when_omitted_some_when_given() {
        assert!(hosts_arg(&parse(&[])).is_none());
        assert_eq!(
            hosts_arg(&parse(&["-t", "a", "-t", "b"])),
            Some(vec!["a".to_owned(), "b".to_owned()])
        );
    }

    #[test]
    fn named_hosts_reflects_flag() {
        assert!(!named_hosts(&parse(&[])));
        assert!(named_hosts(&parse(&["-t", "a"])));
    }

    #[test]
    fn selects_hosts_excludes_the_all_sentinel() {
        assert!(!selects_hosts(&parse(&[])));
        assert!(!selects_hosts(&parse(&["-t", "all"])));
        assert!(!selects_hosts(&parse(&["-t", "a", "-t", "all"])));
        assert!(selects_hosts(&parse(&["-t", "a"])));
    }

    #[test]
    fn select_names_all_enabled_when_omitted() {
        let g = group(&[("h1", TargetState::Enabled), ("h2", TargetState::Enabled)]);
        let mut names = select_names(&g, &parse(&[]), true).unwrap();
        names.sort();
        assert_eq!(names, vec!["h1", "h2"]);
    }

    #[test]
    fn select_names_drops_disabled_when_enabled() {
        let g = group(&[("h1", TargetState::Enabled), ("h2", TargetState::Disabled)]);
        assert_eq!(select_names(&g, &parse(&[]), true).unwrap(), vec!["h1"]);
        // enabled=false keeps disabled hosts.
        let mut all = select_names(&g, &parse(&[]), false).unwrap();
        all.sort();
        assert_eq!(all, vec!["h1", "h2"]);
    }

    #[test]
    fn select_names_named_subset() {
        let g = group(&[("h1", TargetState::Enabled), ("h2", TargetState::Enabled)]);
        assert_eq!(
            select_names(&g, &parse(&["-t", "h2"]), true).unwrap(),
            vec!["h2"]
        );
    }

    #[test]
    fn select_names_unknown_host_errors() {
        let g = group(&[("h1", TargetState::Enabled)]);
        let err = select_names(&g, &parse(&["-t", "ghost"]), true).unwrap_err();
        assert!(matches!(err, mtui_hosts::HostError::NotConnected { host } if host == "ghost"));
    }

    #[test]
    fn select_hosts_reports_an_unknown_host_as_other_with_the_host_error_text() {
        let g = group(&[("h1", TargetState::Enabled)]);
        let err = select_hosts(&g, &parse(&["-t", "ghost"]), true).unwrap_err();
        let expected = mtui_hosts::HostError::NotConnected {
            host: "ghost".to_owned(),
        }
        .to_string();
        assert!(
            matches!(&err, CommandError::Other(m) if *m == expected),
            "{err:?}"
        );
        assert_eq!(select_hosts(&g, &parse(&[]), true).unwrap(), vec!["h1"]);
    }

    #[test]
    fn select_names_all_sentinel_is_every_host() {
        let g = group(&[("h1", TargetState::Enabled), ("h2", TargetState::Enabled)]);
        let mut names = select_names(&g, &parse(&["-t", "all"]), true).unwrap();
        names.sort();
        assert_eq!(names, vec!["h1", "h2"]);
    }

    #[test]
    fn require_update_errors_when_unloaded() {
        use crate::commands::testkit::{empty_session, session_with_hosts};
        let (session, _buf) = empty_session();
        let err = require_update(&session).unwrap_err();
        assert!(matches!(err, CommandError::Other(_)));

        // A loaded report yields its RRID.
        let (session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let rrid = require_update(&session).unwrap();
        assert_eq!(rrid.to_string(), "SUSE:Maintenance:1:1");
    }

    #[test]
    fn document_edits_guard_refuses_a_dirty_active_report_unless_discarded() {
        use crate::commands::testkit::session_with_hosts;
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        assert!(document_edits_guard(&session, "SUSE:Maintenance:1:1", false).is_ok());

        session.metadata_mut().base_mut().document_dirty = true;
        let err = document_edits_guard(&session, "SUSE:Maintenance:1:1", false).unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("--discard-authored")),
            "{err:?}"
        );
        assert!(document_edits_guard(&session, "SUSE:Maintenance:1:1", true).is_ok());
    }

    #[tokio::test]
    async fn document_edits_guard_refuses_a_report_it_cannot_read() {
        use crate::commands::testkit::{fake_report, session_with_hosts};
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        session
            .templates
            .add(fake_report("SUSE:Maintenance:2:2", &["h2"], "ok"));
        let handle = session.templates.handle("SUSE:Maintenance:2:2").unwrap();
        let _held = handle.lock().await;

        let err = document_edits_guard(&session, "SUSE:Maintenance:2:2", false).unwrap_err();
        assert!(
            matches!(&err, CommandError::TemplateBusy(r) if r == "SUSE:Maintenance:2:2"),
            "{err:?}"
        );
    }

    #[test]
    fn uncommitted_report_guard_names_the_commit_and_the_reviewer_path() {
        use crate::commands::testkit::session_with_hosts;
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        assert!(uncommitted_report_guard(&session, "SUSE:Maintenance:1:1", "reject").is_ok());

        session.metadata_mut().base_mut().document_dirty = true;
        let err = uncommitted_report_guard(&session, "SUSE:Maintenance:1:1", "reject").unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m)
                if m.contains("reject reads the server's copy")
                    && m.contains("run `commit`")
                    && m.contains("--reviewer NAME")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn uncommitted_report_guard_refuses_a_report_it_cannot_read() {
        use crate::commands::testkit::{fake_report, session_with_hosts};
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        session
            .templates
            .add(fake_report("SUSE:Maintenance:2:2", &["h2"], "ok"));
        let handle = session.templates.handle("SUSE:Maintenance:2:2").unwrap();
        let _held = handle.lock().await;

        let err =
            uncommitted_report_guard(&session, "SUSE:Maintenance:2:2", "approve").unwrap_err();
        assert!(
            matches!(&err, CommandError::TemplateBusy(r) if r == "SUSE:Maintenance:2:2"),
            "{err:?}"
        );
    }

    #[test]
    fn template_completion_offers_loaded_rrids_by_prefix() {
        use crate::commands::testkit::{fake_report, session_with_hosts};
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        session
            .templates
            .add(fake_report("SUSE:Maintenance:2:2", &["h2"], "ok"));
        let mut all = template_completion(&session, "");
        all.sort();
        assert_eq!(all, vec!["SUSE:Maintenance:1:1", "SUSE:Maintenance:2:2"]);
        // Prefix filter.
        assert_eq!(
            template_completion(&session, "SUSE:Maintenance:2"),
            vec!["SUSE:Maintenance:2:2"]
        );
        assert!(template_completion(&session, "nope").is_empty());
    }

    #[test]
    fn host_completion_offers_connected_hosts_by_prefix() {
        use crate::commands::testkit::session_with_hosts;
        let (session, _buf) =
            session_with_hosts("SUSE:Maintenance:1:1", &["alpha", "alps", "beta"], "ok");
        let mut got = host_completion(&session, "al");
        got.sort();
        assert_eq!(got, vec!["alpha", "alps"]);
        assert_eq!(host_completion(&session, "beta"), vec!["beta"]);
        assert!(host_completion(&session, "nope").is_empty());
    }

    #[test]
    fn require_packages_refuses_an_unloaded_or_package_less_report_verbatim() {
        use crate::commands::testkit::{empty_session, session_with_hosts};
        let (session, _buf) = empty_session();
        assert!(matches!(
            require_packages(&session, "update"),
            Err(CommandError::Other(m)) if m == "Metadata not loaded, please use load_template first"
        ));

        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let err = require_packages(&session, "prepare").unwrap_err();
        assert_eq!(
            err.to_string(),
            "the loaded report names no package versions, so prepare has nothing to \
             install; refusing to report success — check `list_packages -w` and the \
             report metadata"
        );
        crate::commands::testkit::seed_package(&mut session);
        assert!(!require_packages(&session, "prepare").unwrap().is_empty());
    }

    const MINIMAL_WHY: &str = "SUSE:SLFO:1.2:7819 is a minimal report: no product composes this \
                               update, so there is nothing to install";

    #[test]
    fn minimal_report_explains_only_a_report_with_no_targets() {
        use crate::commands::testkit::{no_targets_session, session_with_hosts};
        let (mut session, _buf) = session_with_hosts("SUSE:SLFO:1.2:7819", &[], "ok");
        session.metadata_mut().base_mut().document =
            Some(mtui_types::fixtures::SLFO_GITEA.parse().unwrap());
        assert!(minimal_report(&session).is_none());
        assert_eq!(with_minimal_report(&session, "as before"), "as before");

        let (session, _buf, _conns) = no_targets_session(&[]);
        let minimal = minimal_report(&session).unwrap();
        assert_eq!(minimal.why, MINIMAL_WHY);
        assert_eq!(
            minimal.searched.as_deref(),
            Some(
                "https://download.suse.de/ibs/SUSE:/SLFO:/1.2:/PullRequest:/7819:/SLES/product/repo"
            )
        );
        assert_eq!(
            with_minimal_report(&session, "as before"),
            format!("as before ({MINIMAL_WHY})")
        );
    }

    #[test]
    fn require_packages_names_the_minimal_report_and_the_verb() {
        use crate::commands::testkit::no_targets_session;
        let (session, _buf, _conns) = no_targets_session(&["h1"]);
        assert_eq!(
            require_packages(&session, "prepare")
                .unwrap_err()
                .to_string(),
            format!("{MINIMAL_WHY}; prepare ran nothing on any host")
        );
    }

    #[test]
    fn a_hostile_minimal_report_stays_one_bounded_line() {
        use crate::commands::testkit::no_targets_session_with;
        let (session, _buf, _conns) = no_targets_session_with(&[], |no_targets| {
            no_targets.reason = format!("zz\n\u{1b}[2Jforged\r\u{9b}1m{}", "r".repeat(200));
            no_targets.searched = (0..12)
                .map(|i| format!("https://user:secret@host{i}.invalid/a\nb\u{1b}]52;c;x\u{7}"))
                .collect();
            no_targets.searched[1] = format!("https://long.invalid/{}", "p".repeat(500));
        });
        let minimal = minimal_report(&session).unwrap();
        let reason = format!("zz forged{}", "r".repeat(71));
        assert_eq!(
            minimal.why,
            format!(
                "SUSE:SLFO:1.2:7819 is a minimal report: TeReGen gave the reason \
                 \"{reason}…[truncated]\", so there is nothing to install"
            )
        );
        let host = |i: usize| format!("***@host{i}.invalid/a b");
        let long = format!("https://long.invalid/{}…[truncated]", "p".repeat(179));
        assert_eq!(
            minimal.searched.unwrap(),
            format!(
                "{}, {long}, {}, and 2 more",
                host(0),
                (2..10).map(host).collect::<Vec<_>>().join(", ")
            )
        );

        let (session, _buf, _conns) = no_targets_session_with(&[], |n| n.searched.clear());
        assert!(minimal_report(&session).unwrap().searched.is_none());
    }

    /// The length limit falls on the `@`, which is found before the cut.
    #[test]
    fn a_reason_cut_inside_userinfo_shows_none_of_it() {
        use crate::commands::testkit::no_targets_session_with;
        let (session, _buf, _conns) = no_targets_session_with(&[], |no_targets| {
            no_targets.reason = format!("{} https://user:secret@host.invalid/x", "r".repeat(60));
        });
        assert_eq!(
            minimal_report(&session).unwrap().why,
            "SUSE:SLFO:1.2:7819 is a minimal report: TeReGen gave the reason \
             \"***@host.invalid/x\", so there is nothing to install"
        );
    }

    /// What a minimal report with this reason and one searched entry shows.
    fn nothing_of(reason: &str, searched: &str) -> NothingToInstall {
        static DOC: std::sync::LazyLock<mtui_types::report_document::ReportDocument> =
            std::sync::LazyLock::new(|| mtui_types::fixtures::slfo_minimal().parse().unwrap());
        let mut doc = DOC.clone();
        let no_targets = doc.install.no_targets.as_mut().unwrap();
        no_targets.reason = reason.to_owned();
        no_targets.searched = vec![searched.to_owned()];
        NothingToInstall::of(&doc).unwrap()
    }

    /// A value holding an `@` shows what follows the last one, any other all of
    /// it, as reason and as searched entry, in the text and in the JSON.
    #[test]
    fn a_value_shows_nothing_before_its_last_at_sign() {
        let url = "***@host.invalid/x";
        let mut cases = vec![
            ("no\nsuch\tproduct".to_owned(), "no such product"),
            ("a\nb \u{1b}]0;x:y\u{7}c".to_owned(), "a b c"),
            (
                "https://a.invalid\u{2028}https://b.invalid/x".to_owned(),
                "https://a.invalid https://b.invalid/x",
            ),
            ("ask\nadmin@example.com".to_owned(), "***@example.com"),
            (
                "https://h.invalid\nask admin@example.com, then wait".to_owned(),
                "***@example.com, then wait",
            ),
            (
                "see https\u{9b}://user:secret@h.invalid/x\nno such product".to_owned(),
                "***@h.invalid/x no such product",
            ),
            ("https://user:secret@".to_owned(), "***@"),
        ];
        for x in ["\n", "\t", "\u{2028}", "\u{2029}", "\r", "\r\n", "\n  "] {
            for raw in [
                format!("see https://us{x}er:secret@host.invalid/x"),
                format!("see https://user:sec{x}ret@host.invalid/x"),
                format!("see https://{x}user:secret{x}@host.invalid/x"),
                format!("see https:{x}//user:secret@host.invalid/x"),
                format!("https://a.invalid/x https:{x}//user:secret@host.invalid/x"),
                format!("https://a.invalid https:/{x}/user:secret@host.invalid/x"),
                format!("https://x:y@a.invalid/ https:{x}//user:secret@host.invalid/x"),
            ] {
                cases.push((raw, url));
            }
        }
        for raw in [
            "https://user:secret@host.invalid/x",
            "see https://us\u{a0}er:secret@host.invalid/x",
            "see https://us\u{3000}er:secret@host.invalid/x",
            "see https://user:sec ret@host.invalid/x",
            "see https://user:se\"]cret@host.invalid/x",
            "see https://user:se/cr?e#t@host.invalid/x",
            "see https://user:sec@ret@host.invalid/x",
            "see https://user:secret\u{9b}@host.invalid/x",
            "see https\u{9b}://user:secret@host.invalid/x",
            "see https\u{1b}://user:secret@host.invalid/x",
            "see https:\u{1b}[//user:secret@host.invalid/x",
            "see https://user:secret\u{1b}]@\u{7}host.invalid/x",
            "see https://user:secret\u{1b}@host.invalid/x",
            "https://proxy.invalid/https://user:secret@host.invalid/x",
            "https://a.invalid/ https://user:secret@host.invalid/x",
            "https://a:b@a.invalid/ https://user:secret@host.invalid/x",
        ] {
            cases.push((raw.to_owned(), url));
        }
        let misses: Vec<_> = cases
            .iter()
            .filter_map(|(raw, want)| {
                let nothing = nothing_of(raw, raw);
                let text = nothing.composed(true);
                let json = serde_json::to_value(&nothing).unwrap();
                let right = json == serde_json::json!({"reason": want, "searched": [want]})
                    && text
                        == format!(
                            "none (minimal report with nothing to install: TeReGen gave the \
                             reason \"{want}\"; TeReGen searched {want})"
                        );
                (!right).then_some((raw, text))
            })
            .collect();
        assert!(misses.is_empty(), "{misses:#?}");
    }

    /// Every ASCII character, every control, white space or invisible one of the
    /// basic plane and some sequences, at every place of a later URL of a value:
    /// no four characters in a row of its user name or password are shown.
    #[test]
    fn no_inserted_character_shows_userinfo() {
        const USER: &str = "qwertyui";
        const PASSWORD: &str = "zxcvbnmk";
        let mut pieces: Vec<String> = ('\0'..='\u{ffff}')
            .filter(|&c| {
                c.is_ascii()
                    || c.is_control()
                    || c.is_whitespace()
                    || mtui_types::sanitize::is_invisible_format(c)
            })
            .map(String::from)
            .collect();
        pieces.extend(
            [
                "",
                "\r\n",
                "\n  ",
                "\u{2028}\u{2029}",
                "\"]",
                "://",
                "\u{1b}[",
                "\u{1b}]",
                "\u{1b}[31m",
                "\u{9d}/ ?\u{9c}",
                "\u{1b}]@\u{7}",
                "\u{1b}]@/\u{7}",
                "\u{e0041}",
            ]
            .map(str::to_owned),
        );
        let parts: Vec<&str> = [USER, PASSWORD]
            .iter()
            .flat_map(|word| (0..=word.len() - 4).map(move |at| &word[at..at + 4]))
            .collect();
        let url = format!("https://{USER}:{PASSWORD}@h.invalid/x");
        let mut misses = Vec::new();
        for before in ["https://a.invalid/x ", "https://a:b@a.invalid/x "] {
            for at in 0..=url.len() {
                for piece in &pieces {
                    let raw = format!("{before}{}{piece}{}", &url[..at], &url[at..]);
                    let nothing = nothing_of(&raw, &raw);
                    let shown = nothing.composed(true) + &serde_json::to_string(&nothing).unwrap();
                    if parts.iter().any(|part| shown.contains(part)) {
                        misses.push((raw, shown));
                    }
                }
            }
        }
        assert!(
            misses.is_empty(),
            "{}: {:#?}",
            misses.len(),
            &misses[..misses.len().min(5)]
        );
    }

    /// Only the value itself reads as `not_composed`, in the text and in the JSON.
    #[test]
    fn a_reason_that_only_looks_like_not_composed_is_told_apart() {
        let shown = |raw: &str| {
            let nothing = nothing_of(raw, "");
            let json = serde_json::to_value(&nothing).unwrap();
            (nothing.why(), json["reason"].as_str().unwrap().to_owned())
        };
        assert_eq!(
            shown("not_composed"),
            (
                "no product composes this update".to_owned(),
                "not_composed".to_owned()
            )
        );
        for (raw, want) in [
            ("not_composed\u{200b}", r"not_composed\u{200b}"),
            ("not_composed\u{1b}[0m", r"not_composed\u{1b}[0m"),
            ("\u{202e}not_composed", r"\u{202e}not_composed"),
            ("not_\rcomposed", r"not_\rcomposed"),
            ("not_composed\n", "not_composed "),
        ] {
            assert_eq!(
                shown(raw),
                (
                    format!("TeReGen gave the reason \"{want}\""),
                    want.to_owned()
                )
            );
        }
    }

    #[test]
    fn per_host_covers_only_named() {
        let c = per_host("echo hi", &["h1".to_owned()]);
        match c {
            mtui_hosts::Command::PerHost(m) => {
                assert_eq!(m.get("h1").map(String::as_str), Some("echo hi"));
                assert!(!m.contains_key("h2"));
            }
            mtui_hosts::Command::All(_) => panic!("expected PerHost"),
        }
    }

    fn earlier(rrid: &str, user: &str, when: u64) -> mtui_hosts::EarlierUpdate {
        mtui_hosts::EarlierUpdate {
            kind: mtui_hosts::EarlierKind::Update,
            rrid: rrid.to_owned(),
            user: user.to_owned(),
            when,
            packages: vec!["pkg-a".to_owned(), "pkg-b".to_owned()],
            rollback_sent: None,
        }
    }

    #[test]
    fn earlier_update_notices_name_a_downgrade_sent_but_not_completed() {
        let mut update = earlier("SUSE:Maintenance:1:1", "alice", 1_765_000_000);
        update.rollback_sent = Some(mtui_hosts::Attempt {
            user: "bob\tx".to_owned(),
            when: 1_765_000_060,
        });
        let updates = [update];

        assert_eq!(
            earlier_update_notices("h1", &updates, "SUSE:Maintenance:9:9", None),
            [
                "warning: h1: history records an update of SUSE:Maintenance:1:1 by alice on \
                 2025-12-06 05:46 UTC (pkg-a, pkg-b); a downgrade was sent by bob x on \
                 2025-12-06 05:47 UTC but none is recorded as completed; it may still be \
                 applied, unless that session is still testing"
            ]
        );
        assert_eq!(
            earlier_update_notices("h1", &updates, "SUSE:Maintenance:1:1", None),
            [
                "warning: h1: history records an update of SUSE:Maintenance:1:1 by alice on \
                 2025-12-06 05:46 UTC (pkg-a, pkg-b); a downgrade was sent by bob x on \
                 2025-12-06 05:47 UTC but none is recorded as completed; it may still be \
                 applied; `downgrade` rolls it back"
            ]
        );
    }

    #[test]
    fn earlier_update_notices_name_an_unsettled_prepare() {
        let mut prepare = earlier("SUSE:Maintenance:1:1", "alice", 1_765_000_000);
        prepare.kind = mtui_hosts::EarlierKind::Prepare;
        let updates = [prepare];

        assert_eq!(
            earlier_update_notices("h1", &updates, "SUSE:Maintenance:9:9", None),
            [
                "warning: h1: history records a prepare for SUSE:Maintenance:1:1 by alice on \
                 2025-12-06 05:46 UTC (pkg-a, pkg-b) with no later update, downgrade or \
                 uninstall; its packages may still be installed, unless that session is still \
                 testing"
            ]
        );
        assert_eq!(
            earlier_update_notices("h1", &updates, "SUSE:Maintenance:1:1", None),
            [
                "warning: h1: history records a prepare for SUSE:Maintenance:1:1 by alice on \
                 2025-12-06 05:46 UTC (pkg-a, pkg-b) with no later update, downgrade or \
                 uninstall; its packages may still be installed; `uninstall` removes the ones \
                 only `prepare` added"
            ]
        );
    }

    /// `user`'s pool claim of `rrid`, judged `lease` with `age` seconds unrenewed.
    fn claim(
        user: &str,
        rrid: &str,
        lease: Option<mtui_hosts::LeaseState>,
        age: Option<u64>,
    ) -> mtui_hosts::target::LockRow {
        mtui_hosts::target::LockRow {
            is_locked: true,
            locked_by: user.to_owned(),
            comment: rrid.to_owned(),
            lease,
            lease_age_secs: age,
            ..Default::default()
        }
    }

    const UPDATE_HEAD: &str = "warning: h1: history records an update of SUSE:Maintenance:1:1 by \
                               alice on 2025-12-06 05:46 UTC (pkg-a, pkg-b) with no later \
                               downgrade; it may still be applied";
    const LIVE: &str = "that session's pool claim was renewed 5 min ago, so it is likely still \
                        testing";
    const NO_CLAIM: &str = "the host carries no pool claim of that session (a host named by a \
                            template never does), unless that session is still testing";
    const TESTING: &str = ", unless that session is still testing";

    #[test]
    fn earlier_update_notices_judge_the_session_by_its_pool_claim() {
        use mtui_hosts::LeaseState::{Expired, Live, Unknown};
        let updates = [earlier("SUSE:Maintenance:1:1", "alice", 1_765_000_000)];
        let rrid = "SUSE:Maintenance:1:1";
        let invalid = mtui_hosts::target::LockRow {
            invalid: true,
            ..claim("alice", rrid, Some(Live), Some(300))
        };
        let cases: Vec<(&str, Option<mtui_hosts::target::LockRow>, String)> = vec![
            (
                "live",
                Some(claim("alice", rrid, Some(Live), Some(300))),
                format!("; {LIVE}"),
            ),
            (
                "expired",
                Some(claim("alice", rrid, Some(Expired), Some(10_000))),
                "; that session is gone (its pool claim's lease expired, last renewed 166 min \
                 ago)"
                    .to_owned(),
            ),
            (
                "no claim",
                Some(Default::default()),
                format!("; {NO_CLAIM}"),
            ),
            (
                "another user's claim",
                Some(claim("bob", rrid, Some(Live), Some(300))),
                format!("; {NO_CLAIM}"),
            ),
            (
                "a claim of another RRID",
                Some(claim(
                    "alice",
                    "SUSE:Maintenance:2:2",
                    Some(Live),
                    Some(300),
                )),
                format!("; {NO_CLAIM}"),
            ),
            (
                "unleased",
                Some(claim("alice", rrid, None, None)),
                TESTING.to_owned(),
            ),
            (
                "unknown",
                Some(claim("alice", rrid, Some(Unknown), Some(300))),
                TESTING.to_owned(),
            ),
            ("invalid", Some(invalid), TESTING.to_owned()),
            ("unread", None, TESTING.to_owned()),
        ];
        for (case, row, tail) in cases {
            assert_eq!(
                earlier_update_notices("h1", &updates, "SUSE:Maintenance:9:9", row.as_ref()),
                [format!("{UPDATE_HEAD}{tail}")],
                "{case}"
            );
        }
    }

    #[test]
    fn earlier_update_notices_judge_a_claim_by_its_user_and_rrid_as_read() {
        use mtui_hosts::LeaseState::Live;
        let rrid = "SUSE:Maintenance:1:1";
        let updates = [earlier(rrid, "alice", 1_765_000_000)];
        for (case, user, comment) in [
            ("user", "al\u{200b}ice", rrid.to_owned()),
            ("rrid", "alice", format!("{rrid}\u{200b}")),
        ] {
            let row = claim(user, &comment, Some(Live), Some(300));
            assert_eq!(
                earlier_update_notices("h1", &updates, "SUSE:Maintenance:9:9", Some(&row)),
                [format!("{UPDATE_HEAD}; {NO_CLAIM}")],
                "{case}"
            );
        }
    }

    #[test]
    fn earlier_update_notices_judge_a_prepare_by_its_pool_claim() {
        let mut prepare = earlier("SUSE:Maintenance:1:1", "alice", 1_765_000_000);
        prepare.kind = mtui_hosts::EarlierKind::Prepare;
        let row = claim(
            "alice",
            "SUSE:Maintenance:1:1",
            Some(mtui_hosts::LeaseState::Live),
            Some(300),
        );

        assert_eq!(
            earlier_update_notices("h1", &[prepare], "SUSE:Maintenance:9:9", Some(&row)),
            [format!(
                "warning: h1: history records a prepare for SUSE:Maintenance:1:1 by alice on \
                 2025-12-06 05:46 UTC (pkg-a, pkg-b) with no later update, downgrade or \
                 uninstall; its packages may still be installed; {LIVE}"
            )]
        );
    }

    #[test]
    fn earlier_update_notices_name_another_process_live_on_the_loaded_update() {
        let rrid = "SUSE:Maintenance:1:1";
        let updates = [earlier(rrid, "alice", 1_765_000_000)];
        let mut prepare = earlier(rrid, "alice", 1_765_000_000);
        prepare.kind = mtui_hosts::EarlierKind::Prepare;
        let prepares = [prepare];
        let live = claim("alice", rrid, Some(mtui_hosts::LeaseState::Live), Some(300));
        let mine = mtui_hosts::target::LockRow {
            this_process: true,
            ..live.clone()
        };
        let expired = claim(
            "alice",
            rrid,
            Some(mtui_hosts::LeaseState::Expired),
            Some(10_000),
        );
        let downgrade = format!("{UPDATE_HEAD}; `downgrade` rolls it back");
        let uninstall = "warning: h1: history records a prepare for SUSE:Maintenance:1:1 by alice \
                         on 2025-12-06 05:46 UTC (pkg-a, pkg-b) with no later update, downgrade \
                         or uninstall; its packages may still be installed; `uninstall` removes \
                         the ones only `prepare` added";

        assert_eq!(
            earlier_update_notices("h1", &updates, rrid, Some(&live)),
            [format!("{downgrade}; {LIVE}")]
        );
        assert_eq!(
            earlier_update_notices("h1", &prepares, rrid, Some(&live)),
            [format!("{uninstall}; {LIVE}")]
        );
        let no_claim = Default::default();
        for (case, row) in [
            ("own claim", &mine),
            ("expired", &expired),
            ("no claim", &no_claim),
        ] {
            assert_eq!(
                earlier_update_notices("h1", &updates, rrid, Some(row)),
                std::slice::from_ref(&downgrade),
                "{case}"
            );
        }
    }

    #[test]
    fn earlier_update_notices_cap_counts_prepares_and_updates_together() {
        let kinds = [
            mtui_hosts::EarlierKind::Prepare,
            mtui_hosts::EarlierKind::Update,
            mtui_hosts::EarlierKind::Prepare,
            mtui_hosts::EarlierKind::Update,
        ];
        let updates: Vec<_> = kinds
            .into_iter()
            .zip(0..)
            .map(|(kind, i)| {
                let mut e = earlier(
                    &format!("SUSE:Maintenance:{i}:1"),
                    "alice",
                    1_765_000_000 - 60 * i,
                );
                e.kind = kind;
                e
            })
            .collect();

        let lines = earlier_update_notices("h1", &updates, "SUSE:Maintenance:9:9", None);

        let heads: Vec<&str> = lines
            .iter()
            .map(|l| l.split(" by ").next().unwrap_or_default())
            .collect();
        assert_eq!(
            heads,
            [
                "warning: h1: history records a prepare for SUSE:Maintenance:0:1",
                "warning: h1: history records an update of SUSE:Maintenance:1:1",
                "warning: h1: history records a prepare for SUSE:Maintenance:2:1",
                "warning: h1: (+1 more)",
            ]
        );
    }

    #[test]
    fn earlier_update_notices_name_three_and_count_the_rest() {
        // 2025-12-06 05:46:40 UTC, one minute apart.
        let updates: Vec<_> = (0..4)
            .map(|i| {
                earlier(
                    &format!("SUSE:Maintenance:{i}:1"),
                    "alice",
                    1_765_000_000 - 60 * i,
                )
            })
            .collect();

        let lines = earlier_update_notices("h1", &updates, "SUSE:Maintenance:9:9", None);

        assert_eq!(
            lines,
            [
                "warning: h1: history records an update of SUSE:Maintenance:0:1 by alice on \
                 2025-12-06 05:46 UTC (pkg-a, pkg-b) with no later downgrade; it may still be \
                 applied, unless that session is still testing",
                "warning: h1: history records an update of SUSE:Maintenance:1:1 by alice on \
                 2025-12-06 05:45 UTC (pkg-a, pkg-b) with no later downgrade; it may still be \
                 applied, unless that session is still testing",
                "warning: h1: history records an update of SUSE:Maintenance:2:1 by alice on \
                 2025-12-06 05:44 UTC (pkg-a, pkg-b) with no later downgrade; it may still be \
                 applied, unless that session is still testing",
                "warning: h1: (+1 more)",
            ]
        );
        assert_eq!(
            earlier_update_notices("h1", &updates[..3], "SUSE:Maintenance:9:9", None).len(),
            3,
            "three entries need no count"
        );
    }

    mod arch_notes {
        use super::super::arch_notes;
        use crate::review::TEXT_LIMIT;
        use mtui_types::report_document::ReportDocument;
        use mtui_types::sanitize::TRUNCATION_MARK;
        use serde_json::{Value, json};

        /// The maximal fixture, its build log carrying a row on `arch`.
        fn built_on(package: &str, arch: &str) -> Value {
            let mut v: Value = serde_json::from_str(mtui_types::fixtures::MAXIMAL).unwrap();
            v["review"]["build_log"]["results"]
                .as_array_mut()
                .unwrap()
                .push(json!({"package": package, "arch": arch, "result": "passed"}));
            v
        }

        fn notes(v: &Value) -> Vec<String> {
            let doc: ReportDocument = v.to_string().parse().unwrap();
            arch_notes(&doc)
        }

        fn add_check_on(v: &mut Value, arch: &str) {
            let mut row = v["testing"]["install"]["checks"][0].clone();
            row["target"]["arch"] = json!(arch);
            v["testing"]["install"]["checks"]
                .as_array_mut()
                .unwrap()
                .push(row);
        }

        #[test]
        fn a_check_row_or_gap_line_clears_the_note_as_it_clears_the_finding() {
            let v = built_on("examplepkg", "s390x");
            assert_eq!(notes(&v).len(), 1, "{:?}", notes(&v));
            let mut ran = v.clone();
            add_check_on(&mut ran, "s390x");
            assert_eq!(notes(&ran), Vec::<String>::new());
            let mut stated = v;
            stated["testing"]["install"]["comment"] =
                json!("Not on host: SLES 15-SP7 s390x — no host; cover: none");
            assert_eq!(notes(&stated), Vec::<String>::new());
        }

        #[test]
        fn an_i686_check_row_clears_x86_64() {
            let mut v: Value = serde_json::from_str(mtui_types::fixtures::MAXIMAL).unwrap();
            v["install"]["test_platforms"][0]["archs"] = json!(["aarch64"]);
            v["install"]["targets"][0]["arch"] = json!("aarch64");
            let mut row = v["testing"]["install"]["checks"][0].clone();
            row["target"]["arch"] = json!("aarch64");
            v["testing"]["install"]["checks"] = json!([row.clone()]);
            assert_eq!(notes(&v).len(), 1, "the build log's x86_64 row");
            row["target"]["arch"] = json!("i686");
            v["testing"]["install"]["checks"] = json!([row]);
            assert_eq!(notes(&v), Vec::<String>::new());
        }

        #[test]
        fn a_note_is_one_bounded_line_without_escapes() {
            let package = format!("pkg\u{1b}]52;c;ZXZpbA==\u{7}\nnext{}", "x".repeat(5000));
            let v = built_on(&package, "s3\u{1b}]52;c;eA==\u{7}\n90x");
            let notes = notes(&v);
            assert_eq!(notes.len(), 1, "{notes:?}");
            let note = &notes[0];
            assert!(!note.contains(['\u{1b}', '\n', '\u{7}']), "{note:?}");
            assert!(
                note.starts_with("s3 90x: review.build_log has rows for pkg next"),
                "{note:?}"
            );
            assert!(
                note.chars().count() <= TEXT_LIMIT + TRUNCATION_MARK.chars().count(),
                "{}",
                note.chars().count()
            );
        }
    }
}
