//! The [`TestReport`] trait and its shared-state carrier [`TestReportBase`].
//!
//! The state every concrete report (SL/PI/OBS/Null) shares lives in a plain
//! [`TestReportBase`] they embed, reached through [`TestReport::base`] /
//! [`TestReport::base_mut`] so trait-default and caller code need no downcast.
//!
//! The concrete lifecycle (load/refresh/commit/export) is [`crate::lifecycle`],
//! document ingest [`crate::ingest`], per-report host-connect logic
//! [`crate::reports`].

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use mtui_config::options::Config;
use mtui_datasources::HttpClient;
use mtui_datasources::obs::gate::ReviewOverview;
use mtui_datasources::openqa::kernel::KernelOpenQA;
use mtui_datasources::oqa_search::results::OpenQAOverviewResult;
use mtui_datasources::qem_dashboard::dashboard_openqa::DashboardAutoOpenQA;
use mtui_hosts::{CloseRelease, HostArbiter, HostsGroup, Owner, SetRepo, Target};
use mtui_types::package::Package;
use mtui_types::report_document::statistics::{
    Dropped, DroppedKind, Name, Seconds, Statistics, Time,
};
use mtui_types::sanitize::{one_line, sanitize_log};
use mtui_types::{OpenQAResults, RequestReviewID, System, SystemProduct, UpdateSource, Workflow};

use crate::reports::update_flow;

/// The concrete openQA state holder carried on a report.
///
/// Monomorphizes [`OpenQAResults`] to the QEM-dashboard "auto" result, the
/// per-instance "kernel" results and the `openqa_overview` payload.
pub type ReportOpenQA = OpenQAResults<DashboardAutoOpenQA, KernelOpenQA, OpenQAOverviewResult>;

/// Shared state common to every [`TestReport`] implementation.
///
/// No `#[derive(Debug)]`: the embedded `mtui-hosts` collaborators
/// (`HostsGroup`, `HostArbiter`) do not implement it.
pub struct TestReportBase {
    /// The application configuration.
    pub(crate) config: Config,
    /// Per-report workflow mode. Defaults to [`Workflow::Manual`].
    pub workflow: Workflow,
    /// Path to the loaded testreport file, or `None` when nothing is loaded.
    pub path: Option<PathBuf>,
    /// Connected reference-host targets.
    pub targets: HostsGroup,
    /// `SystemProduct -> repository` map for the update repositories.
    ///
    /// Keyed on the flat [`SystemProduct`] `(name, version, arch)` tuple, as
    /// the `*repoparse` helpers build and
    /// [`RepoManager::run_zypper`](mtui_hosts) consumes.
    pub update_repos: HashMap<SystemProduct, String>,
    /// Hosts the installation checks named when the document was last applied.
    ///
    /// A record of past testing, never a request to connect or claim a host.
    pub hostnames: HashSet<String>,
    /// When non-empty, newly connected hosts are locked with this comment
    /// (set while a PI assignment is active).
    pub lock_comment: String,
    /// Process-global host arbiter: a borrow of the singleton
    /// ([`get_arbiter`](mtui_hosts::get_arbiter)); `None` for
    /// directly-constructed reports, which use the remote-lock-only connect path.
    pub arbiter: Option<&'static HostArbiter>,
    /// Composite `(registry_id, RRID)` ownership key. `None` until wired by the
    /// template registry.
    pub owner: Option<Owner>,
    /// Hosts this report has claimed through the arbiter (for release).
    pub pool_claims: HashSet<String>,
    /// Per-slot ordered candidate hostnames captured during pool selection, so
    /// connect can fall back to a sibling host when the primary claim fails.
    pub slot_candidates: HashMap<String, Vec<String>>,
    /// The [`slot_candidates`](Self::slot_candidates) key each pool host was
    /// drawn for, so a host that matches two slots stays with the one it serves.
    pub pool_slots: HashMap<String, String>,
    /// Hosts whose attach ended before they joined [`targets`](Self::targets)
    /// but after a remote lock may have been written.
    pub unattached: UnattachedHosts,
    /// Set when a load asked for autoconnect; the actual connect is deferred
    /// until after the host arbiter is wired.
    pub autoconnect_pending: bool,
    /// The reason a load failed, stashed on the [`NullReport`](crate::reports::NullReport)
    /// substituted by [`make_testreport`](crate::make_testreport) so the caller
    /// can surface *why* (teregen / gitea / hash failure). `None` on a
    /// successfully loaded report.
    pub load_error: Option<String>,
    /// Set when this report **loaded successfully but its checked-out hash
    /// still differs from the Gitea PR** and the operator or caller
    /// (`force_continue`) proceeded with stale content anyway. A non-interactive
    /// caller (`mtui-mcp`) never sees the `warn!` line, so it surfaces this from
    /// the tool result instead.
    pub stale_hash_warning: Option<String>,
    /// The request's QA reviews as last read from OBS this session; `None`
    /// until a read succeeds, and again after one fails.
    pub review_snapshot: Option<ReviewSnapshot>,
    /// Bugzilla `id -> title` map.
    pub bugs: HashMap<String, String>,
    /// Jira `id -> title` map.
    pub jira: HashMap<String, String>,
    /// Test platform strings.
    pub testplatforms: Vec<String>,
    /// Product name strings parsed from the template.
    pub products: Vec<String>,
    /// Update category.
    pub category: String,
    /// Packager.
    pub packager: String,
    /// Reviewer.
    pub reviewer: String,
    /// The Slack message this update's review was requested on, if any.
    ///
    /// Written by `request_review` and read back on load so a later `approve`
    /// verifies the ack against the exact message.
    pub slack_review: Option<SlackReviewMarker>,
    /// Update repository string.
    pub repository: String,
    /// Update repository URLs.
    pub repositories: HashSet<String>,
    /// `SystemProduct -> the package names this update composes for it`,
    /// indexed from the document's `install.targets[].binaries`.
    ///
    /// Empty when the document composes nothing (`ingest::should_compose`
    /// owns that rule).
    pub composed: HashMap<SystemProduct, BTreeSet<String>>,
    /// `target version -> { package name -> version }`, or `"standard"` for
    /// SLFO/PI. Products sharing a version share an entry, so hosts are seeded
    /// from [`host_packages`](Self::host_packages) instead.
    pub packages: HashMap<String, HashMap<String, String>>,
    /// What [`packages_for_host`] seeds each connected host with.
    pub host_packages: Arc<HostPackages>,
    /// Parsed Request Review ID, or `None` when unset/invalid.
    pub rrid: Option<RequestReviewID>,
    /// Update rating.
    pub rating: Option<String>,
    /// Raw request id from the report document (`id`).
    pub realid: Option<String>,
    /// Gitea pull-request reference (JSON key `gitea_pr`).
    pub giteapr: Option<String>,
    /// Gitea pull-request API URL (JSON key `gitea_pr_api`).
    pub giteaprapi: Option<String>,
    /// Gitea commit hash (JSON key `gitea_commit_hash`).
    pub giteacohash: Option<String>,
    /// Which update workflow mtui drives for this report, resolved once at
    /// load from the document's `workflow`. Defaults to
    /// [`UpdateSource::Obs`] until a report is loaded.
    pub update_source: UpdateSource,
    /// `hostname -> product-drift warning lines` from the last connect.
    pub product_warnings: HashMap<String, Vec<String>>,
    /// The report's openQA results.
    ///
    /// Empty until `reload_openqa` / `set_workflow` populate it; consumed by
    /// the exporters for openQA-enriched templates.
    pub openqa: ReportOpenQA,
    /// The v2 document this report was loaded from; `None` only on a
    /// `NullReport`/unloaded report.
    pub document: Option<mtui_types::report_document::ReportDocument>,
    /// The [`document`](Self::document)'s response `ETag`, when the server
    /// sent one. `None` alongside `document`.
    pub document_etag: Option<String>,
    /// What the server copy behind [`document`](Self::document) carries beyond
    /// the typed model, sent back unchanged on upload.
    pub document_unmodelled: mtui_types::report_document::Unmodelled,
    /// How teregen's live report schema differs from the one this build ships
    /// (the first differing pointer), or `None` when it matches or could not be
    /// checked. Only the first difference that is not an added optional
    /// property lands here. While set, every write to teregen is refused.
    pub schema_drift: Option<String>,
    /// Pointers of the optional properties teregen's live schema adds beyond
    /// this build's; writes are allowed while the document's unmodelled keys
    /// are kept.
    pub schema_additions: Vec<String>,
    /// The live report schema could not be fetched at load, so additive drift
    /// cannot be ruled out. While set with an unreadable document, every write
    /// to teregen is refused.
    pub schema_unchecked: bool,
    /// The live report schema serves `statistics`, so `commit` sends them.
    pub statistics_served: bool,
    /// The server copy's `statistics`, less every part mtui left out;
    /// `None` when it had none or none could be read.
    pub statistics: Option<mtui_types::report_document::statistics::Statistics>,
    /// Each part of the server copy's `statistics` left out of
    /// [`statistics`](Self::statistics), as of the copy last adopted.
    pub statistics_dropped: Vec<Dropped>,
    /// The server copy's `statistics` as it came, which an upload writes
    /// mtui's parts into; `None` when it had none.
    pub statistics_raw: Option<Box<serde_json::value::RawValue>>,
    /// The statistics written in this session, laid over
    /// [`statistics`](Self::statistics) on upload.
    pub statistics_local: Option<mtui_types::report_document::statistics::Statistics>,
    /// The waits mtui measured for this template, by wait name.
    pub statistics_waits: BTreeMap<Name, Seconds>,
    /// `true` while [`document`](Self::document) holds authored edits that no
    /// `commit` has uploaded yet.
    pub document_dirty: bool,
    /// A copy of uncommitted edits an earlier run saved, found at load and
    /// neither restored nor discarded yet; while set the report reads as dirty
    /// and `commit` refuses.
    pub pending_uncommitted: Option<crate::uncommitted::PendingEdits>,
    /// A saved copy found at load that another running mtui owns: not offered
    /// for restore, never overwritten or deleted from here.
    pub held_uncommitted: Option<crate::uncommitted::PendingEdits>,
    /// Why removing the saved copy after a commit or refresh failed, for the
    /// command to report.
    pub uncommitted_delete_failed: Option<crate::uncommitted::DiscardError>,
    /// The saved copy's sequence counter and lock.
    pub(crate) uncommitted_disk: Arc<crate::uncommitted::SaveSlot>,
}

impl TestReportBase {
    /// Builds the shared state with its default values.
    ///
    /// `targets` starts headless (`is_repl = false`);
    /// [`make_testreport`](crate::make_testreport) reconciles it to the session
    /// mode once via [`set_is_repl`](HostsGroup::set_is_repl); the flag is never
    /// mutated afterwards.
    #[must_use]
    pub fn new(config: Config) -> Self {
        Self {
            config,
            workflow: Workflow::Manual,
            path: None,
            targets: HostsGroup::new(Vec::new(), false),
            update_repos: HashMap::new(),
            hostnames: HashSet::new(),
            lock_comment: String::new(),
            arbiter: None,
            owner: None,
            pool_claims: HashSet::new(),
            slot_candidates: HashMap::new(),
            pool_slots: HashMap::new(),
            unattached: UnattachedHosts::default(),
            autoconnect_pending: false,
            load_error: None,
            stale_hash_warning: None,
            review_snapshot: None,
            bugs: HashMap::new(),
            jira: HashMap::new(),
            testplatforms: Vec::new(),
            products: Vec::new(),
            category: String::new(),
            packager: String::new(),
            reviewer: String::new(),
            slack_review: None,
            repository: String::new(),
            repositories: HashSet::new(),
            composed: HashMap::new(),
            packages: HashMap::new(),
            host_packages: Arc::default(),
            rrid: None,
            rating: None,
            realid: None,
            giteapr: None,
            giteaprapi: None,
            giteacohash: None,
            update_source: UpdateSource::default(),
            product_warnings: HashMap::new(),
            openqa: ReportOpenQA::new(),
            document: None,
            document_etag: None,
            document_unmodelled: mtui_types::report_document::Unmodelled::None,
            document_dirty: false,
            pending_uncommitted: None,
            held_uncommitted: None,
            uncommitted_delete_failed: None,
            uncommitted_disk: Arc::default(),
            schema_drift: None,
            schema_additions: Vec::new(),
            schema_unchecked: false,
            statistics_served: false,
            statistics: None,
            statistics_dropped: Vec::new(),
            statistics_raw: None,
            statistics_local: None,
            statistics_waits: BTreeMap::new(),
        }
    }

    /// Takes the hosts of [`unattached`](Self::unattached) this report may
    /// release now. One that is attached after all is dropped; one another
    /// session holds in-process for the same RRID stays listed, as the host's
    /// lockfile cannot tell the two apart and that session may yet let it go.
    ///
    /// Each is claimed in-process, so no such session can take it while it is
    /// being released; the caller frees the claims afterwards.
    #[must_use]
    pub fn take_unattached(&self) -> Vec<Unattached> {
        let mut hosts = self.unattached.take();
        hosts.retain(|u| !self.targets.contains(u.target.hostname()));
        let (ours, others) = hosts.into_iter().partition(|u| {
            let host = u.target.hostname();
            match (self.arbiter, self.owner.as_ref()) {
                (Some(arbiter), Some(owner)) => {
                    arbiter.try_acquire(host, owner) || !self.held_by_another_session(host)
                }
                _ => true,
            }
        });
        self.unattached.list().extend::<Vec<_>>(others);
        ours
    }

    /// Releases this report's operation lock, each within `budget`, on the
    /// unattached hosts [`take_unattached`](Self::take_unattached) leaves listed
    /// for another session: that session could not work under it. The pool claim
    /// stays, as it may be the other session's by now, and so does the entry.
    /// Returns the hosts that keep the operation lock, unless it is another
    /// owner's by now, and how far each release got.
    pub fn unlock_contested(
        &self,
        budget: std::time::Duration,
    ) -> impl Future<Output = Vec<(String, CloseRelease)>> + Send + use<> {
        let (contested, rest) = self
            .unattached
            .take()
            .into_iter()
            .partition::<Vec<_>, _>(|u| self.held_by_another_session(u.target.hostname()));
        self.unattached.list().extend(rest);
        let mut contested = Releasing {
            hosts: contested
                .into_iter()
                .map(|host| (host, Some(CloseRelease::Unfinished)))
                .collect(),
            kept: self.unattached.clone(),
            claims: None,
        };
        async move {
            let unlocks = contested
                .hosts
                .iter_mut()
                .map(|(host, _)| tokio::time::timeout(budget, host.target.unlock_recorded()));
            futures::future::join_all(unlocks).await;
            let kept = contested.hosts.iter().filter_map(|(host, _)| {
                let left = host.target.leftovers().operation_lock?;
                (left != CloseRelease::TakenOver).then(|| (host.target.hostname().to_owned(), left))
            });
            kept.collect()
        }
    }

    /// Whether another session of this process holds `host` for the same RRID.
    fn held_by_another_session(&self, host: &str) -> bool {
        match (self.arbiter, self.owner.as_ref()) {
            (Some(arbiter), Some(owner)) => arbiter
                .owner_of(host)
                .is_some_and(|now| now != *owner && now.1 == owner.1),
            _ => false,
        }
    }

    /// What this session left on the report's hosts, those of
    /// [`unattached`](Self::unattached) included.
    #[must_use]
    pub fn leftovers(&self) -> BTreeMap<String, mtui_hosts::HostLeftovers> {
        let mut left = self.unattached.leftovers();
        for (host, left) in &mut left {
            if left.pool_claim.is_some() && self.held_by_another_session(host) {
                left.pool_claim = Some(CloseRelease::TakenOver);
            }
        }
        left.extend(self.targets.leftovers());
        left
    }

    /// Keeps the server copy `document` was parsed from beside it, so its
    /// unmodelled keys are sent back unchanged on upload, and reads its
    /// [`statistics`](Self::statistics). A report without a document keeps
    /// nothing.
    pub fn adopt_unmodelled(&mut self, raw: &str) {
        self.document_unmodelled = self.document.as_ref().map_or_else(
            mtui_types::report_document::Unmodelled::default,
            |document| mtui_types::report_document::Unmodelled::of(raw, document),
        );
        let read = self.document.is_some();
        (self.statistics, self.statistics_dropped) = if read {
            document_statistics(raw)
        } else {
            (None, Vec::new())
        };
        self.statistics_raw = read.then(|| Statistics::raw_of_document(raw)).flatten();
    }

    /// [`statistics_local`](Self::statistics_local) laid over what mtui
    /// measured, laid over `server`, less what the schema or mtui's text
    /// rule refuses.
    #[must_use]
    pub fn statistics_over(&self, server: Option<Statistics>) -> Option<Statistics> {
        let local = self.statistics_local.clone().unwrap_or_default();
        let merged = local
            .over(self.measured_statistics())
            .over(server.unwrap_or_default());
        let (fit, dropped) = merged.fit();
        log_dropped("the merged section", &dropped);
        (fit != Statistics::default()).then_some(fit)
    }

    /// Adopts `synced` when it was written onto the copy this report holds,
    /// so the next `commit` writes against the stored one; `None` otherwise.
    /// The inner value is the save that keeps uncommitted edits restorable
    /// (`rebase_saved`), to run off the caller's locks.
    #[must_use = "run the returned save"]
    pub fn adopt_synced(
        &mut self,
        synced: &crate::commit_upload::Synced,
    ) -> Option<Option<crate::uncommitted::SaveJob>> {
        if self.document_etag.as_deref() != Some(synced.based_on.as_str()) {
            return None;
        }
        self.document_etag.clone_from(&synced.etag);
        (self.statistics, self.statistics_dropped) = document_statistics(&synced.raw);
        self.statistics_raw = Statistics::raw_of_document(&synced.raw);
        Some(self.rebase_saved(&synced.based_on))
    }

    /// [`statistics_over`](Self::statistics_over) the server copy.
    #[must_use]
    pub fn statistics_to_send(&self) -> Option<Statistics> {
        self.statistics_over(self.statistics.clone())
    }

    /// The waits mtui measured, and each host's logged seconds per validation
    /// step, prepare counted as install and downgrade as cleanup.
    fn measured_statistics(&self) -> Statistics {
        let host_time: BTreeMap<String, BTreeMap<Name, Seconds>> = self
            .targets
            .names()
            .into_iter()
            .filter_map(|host| {
                let spent = mtui_types::hostlog::host_time(self.targets.get(&host)?.out());
                let steps: BTreeMap<Name, Seconds> = [
                    ("install", spent.install),
                    ("update", spent.update),
                    ("test", spent.test),
                    ("cleanup", spent.cleanup),
                    ("reboot", spent.reboot),
                ]
                .into_iter()
                .filter(|(_, seconds)| *seconds > 0)
                .map(|(step, seconds)| (Name(step.to_owned()), Seconds(seconds as f64)))
                .collect();
                (!steps.is_empty()).then_some((host, steps))
            })
            .collect();
        let time = Time {
            waits: (!self.statistics_waits.is_empty()).then(|| self.statistics_waits.clone()),
            host_time: (!host_time.is_empty()).then_some(host_time),
            ..Time::default()
        };
        Statistics {
            time: (time != Time::default()).then_some(time),
            tokens: None,
        }
    }

    /// Records that the pointers in `touched` were authored onto the document
    /// and saves it inline ([`save_uncommitted`](Self::save_uncommitted)); an
    /// empty slice leaves the report as it was.
    ///
    /// Inline because its callers (the REPL `edit`, `export`,
    /// `openqa_overview`, a reviewer record) write once per command, where one
    /// fsync is noise; the MCP `report_*` tools write per call under the
    /// session lock, so they take [`mark_document_authored_deferred`](Self::mark_document_authored_deferred)
    /// and run the save after releasing it.
    ///
    /// # Errors
    ///
    /// Why the document was not saved; the edit stands in memory and is still
    /// marked, and the failure is logged here too.
    pub fn mark_document_authored(
        &mut self,
        touched: &[&str],
    ) -> Result<(), crate::uncommitted::SaveError> {
        self.mark_document_authored_deferred(touched)?
            .map_or(Ok(()), |job| job.run().map(drop))
            .inspect_err(|e| tracing::warn!(error = %e, "uncommitted document edits not saved"))
    }

    /// [`mark_document_authored`](Self::mark_document_authored) that hands back
    /// the save for the caller to [run](crate::uncommitted::SaveJob::run) off
    /// its locks.
    ///
    /// # Errors
    ///
    /// [`SaveError::Pending`](crate::uncommitted::SaveError::Pending) and
    /// [`SaveError::Serialize`](crate::uncommitted::SaveError::Serialize); the
    /// edit is still marked.
    pub fn mark_document_authored_deferred(
        &mut self,
        touched: &[&str],
    ) -> Result<Option<crate::uncommitted::SaveJob>, crate::uncommitted::SaveError> {
        if touched.is_empty() {
            return Ok(None);
        }
        self.document_dirty = true;
        self.prepare_save()
    }

    /// The working directory of the loaded report: the parent directory of
    /// [`path`](Self::path), created if absent, for install logs and other
    /// artifacts.
    ///
    /// Returns [`std::io::ErrorKind::NotFound`] when no report is loaded, and
    /// propagates any directory-creation error.
    pub fn report_wd(&self) -> std::io::Result<PathBuf> {
        let path = self
            .path
            .as_ref()
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "empty path"))?;
        let dir = path.parent().unwrap_or_else(|| std::path::Path::new(""));
        std::fs::create_dir_all(dir)?;
        Ok(dir.to_path_buf())
    }
}

/// An OBS review read and when it was taken.
#[derive(Debug, Clone)]
pub struct ReviewSnapshot {
    /// What the read found.
    pub overview: ReviewOverview,
    /// When it was read.
    pub at: Instant,
}

/// A connected host that never joined its report's group, with the remote
/// locks its attach may have written.
pub struct Unattached {
    /// The connected host.
    pub target: Target,
    /// Whether the attach was taking the remote pool claim.
    pub pool: bool,
}

impl Unattached {
    /// Releases the host's remote locks and disconnects it. Returns whether
    /// this session holds none of them any more.
    pub async fn release(&mut self) -> bool {
        self.target.abandon(self.pool).await
    }
}

/// A shared list of [`Unattached`] hosts: an attach dropped mid-await can only
/// reach the report through a handle of its own.
#[derive(Clone, Default)]
pub struct UnattachedHosts(Arc<std::sync::Mutex<Vec<Unattached>>>);

impl UnattachedHosts {
    fn list(&self) -> std::sync::MutexGuard<'_, Vec<Unattached>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Adds `host`.
    pub fn push(&self, host: Unattached) {
        self.list().push(host);
    }

    /// Whether the entry of `host` has the host's operation lock on record and
    /// no other target of this process took it since.
    #[must_use]
    pub fn holds_operation_lock(&self, host: &str) -> bool {
        self.list().iter().any(|u| {
            u.target.hostname() == host
                && u.target.holds_operation_lock()
                && u.target.sibling_operation_holder().is_none()
        })
    }

    /// Gives every host up, whatever it still holds.
    pub fn clear(&self) {
        self.list().clear();
    }

    /// Takes `host` out, for a new connection that answers for its locks.
    pub fn remove(&self, host: &str) -> Option<Unattached> {
        let mut list = self.list();
        let at = list.iter().position(|u| u.target.hostname() == host)?;
        Some(list.remove(at))
    }

    /// The hosts' names, sorted.
    #[must_use]
    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .list()
            .iter()
            .map(|u| u.target.hostname().to_owned())
            .collect();
        names.sort();
        names
    }

    fn leftovers(&self) -> BTreeMap<String, mtui_hosts::HostLeftovers> {
        self.list()
            .iter()
            .map(|u| (u.target.hostname().to_owned(), u.target.leftovers()))
            .filter(|(_, left)| !left.is_empty())
            .collect()
    }

    fn take(&self) -> Vec<Unattached> {
        std::mem::take(&mut *self.list())
    }
}

/// The unattached hosts a teardown is releasing. Dropped, finished or not, it
/// frees their in-process claims and lists the ones not released again.
struct Releasing {
    /// Each host and how far its release got, `None` once it is released.
    hosts: Vec<(Unattached, Option<CloseRelease>)>,
    kept: UnattachedHosts,
    claims: Option<(&'static HostArbiter, Owner)>,
}

impl Releasing {
    fn new(base: &TestReportBase) -> Self {
        Self {
            hosts: base
                .take_unattached()
                .into_iter()
                .map(|host| (host, Some(CloseRelease::Unfinished)))
                .collect(),
            kept: base.unattached.clone(),
            claims: base.arbiter.zip(base.owner.clone()),
        }
    }

    async fn release(&mut self, budget: std::time::Duration) {
        futures::future::join_all(self.hosts.iter_mut().map(|(host, left)| async move {
            if let Ok(released) = tokio::time::timeout(budget, host.release()).await {
                *left = (!released).then_some(CloseRelease::Attempted);
            }
        }))
        .await;
    }

    fn unreleased(&self) -> impl Iterator<Item = (String, CloseRelease)> + '_ {
        self.hosts
            .iter()
            .filter_map(|(host, left)| Some((host.target.hostname().to_owned(), (*left)?)))
    }
}

impl Drop for Releasing {
    fn drop(&mut self) {
        for (host, left) in self.hosts.drain(..) {
            if let Some((arbiter, owner)) = &self.claims {
                arbiter.release(host.target.hostname(), owner);
            }
            if left.is_some() {
                self.kept.push(host);
            }
        }
    }
}

/// The packages connected hosts are seeded with, chosen at ingest by
/// document kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostPackages {
    /// SLFO/PI: one product-agnostic set every host tracks.
    Shared(HashMap<String, String>),
    /// Per normalized product, keyed like [`TestReportBase::update_repos`].
    PerProduct(HashMap<SystemProduct, HashMap<String, String>>),
}

impl Default for HostPackages {
    /// Seeds nothing: a report not built from a document tracks nothing.
    fn default() -> Self {
        Self::PerProduct(HashMap::new())
    }
}

/// A host's seed packages. Where two of its products name one package, the
/// higher version wins: zypper installs the newest its repositories offer.
#[must_use]
pub fn packages_for_host(packages: &HostPackages, system: &System) -> Vec<Package> {
    let mut selected = std::collections::BTreeMap::<&str, &str>::new();
    match packages {
        HostPackages::Shared(shared) => {
            selected.extend(
                shared
                    .iter()
                    .map(|(name, ver)| (name.as_str(), ver.as_str())),
            );
        }
        HostPackages::PerProduct(by_product) => {
            for product in system.flatten() {
                for (name, ver) in by_product.get(&product).into_iter().flatten() {
                    if selected
                        .get(name.as_str())
                        .is_none_or(|kept| is_higher_version(ver, kept))
                    {
                        selected.insert(name, ver);
                    }
                }
            }
        }
    }
    selected
        .into_iter()
        .map(|(name, ver)| required_package(name, ver))
        .collect()
}

/// Whether `candidate` is a higher RPM version than `kept`; an unparseable
/// candidate never is.
pub(crate) fn is_higher_version(candidate: &str, kept: &str) -> bool {
    mtui_types::RPMVersion::parse(candidate).ok() > mtui_types::RPMVersion::parse(kept).ok()
}

/// A [`Package`] requiring `ver`; an unparseable version is logged and left
/// unset (best-effort) rather than aborting the whole host.
fn required_package(name: &str, ver: &str) -> Package {
    let mut pkg = Package::new(name);
    if pkg.set_required(Some(ver)).is_err() {
        tracing::warn!(
            package = %name, version = %ver,
            "unparseable required version in metadata; leaving package unseeded"
        );
    }
    pkg
}

/// The abstract test-report surface.
///
/// Concrete reports embed a [`TestReportBase`] and expose it through
/// [`base`](Self::base) / [`base_mut`](Self::base_mut); the other required
/// methods are the abstract surface, the rest trait defaults.
///
/// `#[async_trait]` because [`check_hash`](Self::check_hash) drives async I/O
/// for git-backed reports.
#[async_trait::async_trait]
pub trait TestReport {
    /// Borrows the shared state.
    fn base(&self) -> &TestReportBase;

    /// Mutably borrows the shared state.
    fn base_mut(&mut self) -> &mut TestReportBase;

    /// The report ID. Empty for an unloaded report.
    fn id(&self) -> String {
        self.rrid().map(ToString::to_string).unwrap_or_default()
    }

    /// The update-repository parser table, keyed like
    /// [`TestReportBase::update_repos`].
    fn update_repos_parser(&self) -> HashMap<SystemProduct, String>;

    /// Drops this report's arbiter ownership and removes its remote pool locks,
    /// and every lock on a host that never attached.
    ///
    /// Best-effort
    /// [`HostsGroup::pool_unlock_collecting`](mtui_hosts::HostsGroup::pool_unlock_collecting)
    /// with `force = false` (so a claim owned by another template is left alone) for
    /// every claimed host, then clears the in-process claim set and drops
    /// ownership via
    /// [`HostArbiter::release_owner`](mtui_hosts::HostArbiter::release_owner).
    ///
    /// The remote releases fan out concurrently under `budget`, so a host that
    /// stops answering costs at most `budget` and never holds up the others.
    /// The in-process state is cleared regardless. Returns the claimed hosts
    /// whose release had not finished when the budget ran out and the
    /// unattached ones that could not be released, failed or not finished, each
    /// with which it was, and logs a warning for each that says so.
    ///
    /// The hosts of [`TestReportBase::unattached`] are released and disconnected
    /// here, under the same budget, and never join the group: the caller may
    /// close that with a boot action. One not released stays listed, also when
    /// this call is dropped, and so does one another session of the same update
    /// holds, which loses this report's operation lock only.
    ///
    /// Idempotent, and a no-op with no pool claims and no unattached hosts.
    async fn release_pool_claims(
        &mut self,
        budget: std::time::Duration,
    ) -> BTreeMap<String, CloseRelease> {
        let base = self.base_mut();
        let mut waiting = Releasing::new(base);
        let contested = base.unlock_contested(budget);
        let claims: BTreeSet<String> = base
            .pool_claims
            .iter()
            .filter(|host| base.targets.contains(host))
            .cloned()
            .collect();
        let collected = std::sync::Mutex::new(std::collections::BTreeMap::new());
        let unlock = tokio::time::timeout(
            budget,
            base.targets
                .pool_unlock_collecting(false, &claims, &collected),
        );
        let (_, (), contested) = tokio::join!(unlock, waiting.release(budget), contested);
        let finished = collected.into_inner().unwrap_or_else(|e| e.into_inner());
        let mut unfinished: BTreeMap<String, CloseRelease> = claims
            .into_iter()
            .filter(|host| !finished.contains_key(host))
            .map(|host| (host, CloseRelease::Unfinished))
            .collect();
        for (host, why) in waiting.unreleased().chain(contested) {
            let named = unfinished.entry(host).or_insert(why);
            if why == CloseRelease::Unfinished {
                *named = why;
            }
        }
        for (host, why) in &unfinished {
            if *why == CloseRelease::Unfinished {
                let secs = budget.as_secs();
                tracing::warn!(
                    "remote lock release on {host} did not succeed within {secs} seconds"
                );
            } else {
                tracing::warn!("remote lock release on {host} failed");
            }
        }
        drop(waiting);
        base.pool_claims.clear();
        base.slot_candidates.clear();
        base.pool_slots.clear();
        if let (Some(arbiter), Some(owner)) = (base.arbiter.as_ref(), base.owner.as_ref()) {
            arbiter.release_owner(owner);
        }
        unfinished
    }

    /// Releases one host's in-process arbiter claim and prunes it from the
    /// slot-candidate map.
    ///
    /// The per-host analogue of
    /// [`release_pool_claims`](Self::release_pool_claims), called from
    /// `remove_host`: without it a disconnected refhost stays claimed in the
    /// process-global [`HostArbiter`] for the server's lifetime.
    /// [`Target::close`](mtui_hosts::Target::close) drops the remote lock files;
    /// this clears the in-process ownership.
    ///
    /// Only `host` leaves each slot's candidate list (siblings stay available as
    /// fallbacks) and a slot is pruned only once empty. Idempotent, and a no-op
    /// when pool selection was never used.
    fn release_pool_claim(&mut self, host: &str) {
        let base = self.base_mut();
        base.pool_claims.remove(host);
        base.pool_slots.remove(host);
        base.slot_candidates.retain(|_slot, candidates| {
            candidates.retain(|c| c != host);
            !candidates.is_empty()
        });
        if let (Some(arbiter), Some(owner)) = (base.arbiter.as_ref(), base.owner.as_ref()) {
            arbiter.release(host, owner);
        }
    }

    /// The deduplicated list of every package named in the report metadata.
    ///
    /// Flattens the package **names** across all products of the nested
    /// [`packages`](TestReportBase::packages) map, sorted for reproducible
    /// snapshots.
    fn get_package_list(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .base()
            .packages
            .values()
            .flat_map(|per_product| per_product.keys().cloned())
            .collect();
        names.sort_unstable();
        names.dedup();
        names
    }

    /// The plain-text test-report log URL: `{reports_url}/{id}/log`.
    fn testreport_url(&self) -> String {
        mtui_datasources::teregen::report_log_url(&self.base().config.reports_url, &self.id())
    }

    /// The "fancy" test-report log URL: `{fancy_reports_url}/{id}/log`.
    fn fancy_report_url(&self) -> String {
        format!("{}/{}/log", self.base().config.fancy_reports_url, self.id())
    }

    /// The document viewer URL: `{fancy_reports_url}/{id}/report`.
    fn document_viewer_url(&self) -> String {
        mtui_datasources::teregen::document_viewer_url(
            &self.base().config.fancy_reports_url,
            &self.id(),
        )
    }

    /// The Bugzilla `id -> title` and Jira `id -> title` maps.
    ///
    /// Sorted [`BTreeMap`]s so the display renders
    /// ids in a stable order.
    fn bug_maps(
        &self,
    ) -> (
        std::collections::BTreeMap<String, String>,
        std::collections::BTreeMap<String, String>,
    ) {
        let base = self.base();
        (
            base.bugs
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            base.jira
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        )
    }

    /// The aligned `(label, value)` metadata rows for `list_metadata`.
    ///
    /// Rows with an empty value are dropped, and the set is sorted by label.
    fn show_yourself_data(&self) -> Vec<(String, String)> {
        let base = self.base();
        let mut bug_ids: Vec<&String> = base.bugs.keys().collect();
        bug_ids.sort();
        let mut jira_ids: Vec<&String> = base.jira.keys().collect();
        jira_ids.sort();

        let build_checks = format!(
            "{}/{}/build_checks",
            self.base().config.reports_url.trim_end_matches('/'),
            self.id()
        );
        let testreport = if base.document.is_some() {
            self.document_viewer_url()
        } else {
            self.testreport_url()
        };

        let mut rows: Vec<(String, String)> = vec![
            ("Category".to_owned(), base.category.clone()),
            (
                "ReviewRequestID".to_owned(),
                base.rrid
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_default(),
            ),
            ("Rating".to_owned(), base.rating.clone().unwrap_or_default()),
            (
                "Gitea PR".to_owned(),
                base.giteapr.clone().unwrap_or_default(),
            ),
            ("Reviewer".to_owned(), base.reviewer.clone()),
            (
                "Slack Review".to_owned(),
                base.slack_review
                    .as_ref()
                    .map(|m| format!("{} {}", m.channel, m.ts))
                    .unwrap_or_default(),
            ),
            ("Packager".to_owned(), base.packager.clone()),
            (
                "Bugs".to_owned(),
                bug_ids
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
            (
                "Jira".to_owned(),
                jira_ids
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
            ("Packages".to_owned(), self.get_package_list().join(" ")),
            ("Build checks".to_owned(), build_checks),
            ("Testreport".to_owned(), testreport),
            ("Repository".to_owned(), base.repository.clone()),
        ];
        rows.extend(
            base.testplatforms
                .iter()
                .map(|x| ("Testplatform".to_owned(), x.clone())),
        );
        rows.extend(
            base.products
                .iter()
                .map(|x| ("Products".to_owned(), x.clone())),
        );

        rows.retain(|(_, value)| !value.is_empty());
        rows.sort();
        rows
    }

    /// Installs `packages` on every host in `targets`.
    ///
    /// Drives the install [`Operation`](mtui_hosts::Operation) template, which
    /// resolves each host's installer doer/check via the `PlanProvider` injected
    /// by `update_flow::perform_install`.
    ///
    /// Returns `Err` when the install command failed on one or more hosts
    /// (non-zero exit or non-empty stderr after the fan-out). Holds lost in
    /// the reboot gap are degradation, not failure: each is pushed onto
    /// `diagnostics`. A report with no [`as_set_repo`](Self::as_set_repo) (the
    /// null object) is a no-op `Ok(())`; so is every `perform_*` default below.
    ///
    /// Unless `allow_removal`, each host first resolves the transaction with a
    /// dry run and refuses it where a protected package would be removed: a
    /// built-in one, or one of this report's `[target] protected_packages`,
    /// which every guarded `perform_*` default pushes onto `targets`.
    async fn perform_install(
        &self,
        targets: &mut HostsGroup,
        packages: &[String],
        allow_removal: bool,
        diagnostics: &mut Vec<crate::update_workflow::Diagnostic>,
    ) -> Result<(), crate::update_workflow::UpdateError> {
        if self.as_set_repo().is_none() {
            return Ok(());
        }
        targets.set_extra_protected_packages(self.base().config.target_protected_packages.clone());
        update_flow::perform_install(targets, packages, allow_removal, diagnostics).await
    }

    /// Uninstalls `packages` from every host in `targets`.
    ///
    /// Drives the uninstall [`Operation`](mtui_hosts::Operation) template; see
    /// [`perform_install`](Self::perform_install).
    async fn perform_uninstall(
        &self,
        targets: &mut HostsGroup,
        packages: &[String],
        allow_removal: bool,
        diagnostics: &mut Vec<crate::update_workflow::Diagnostic>,
    ) -> Result<(), crate::update_workflow::UpdateError> {
        if self.as_set_repo().is_none() {
            return Ok(());
        }
        targets.set_extra_protected_packages(self.base().config.target_protected_packages.clone());
        update_flow::perform_uninstall(targets, packages, allow_removal, diagnostics).await
    }

    /// Prepares `packages` on every host.
    ///
    /// The bespoke (non-template) preparer flow, all under the operation lock:
    /// fan the issue repo add/remove out, install every package in a single
    /// transaction, run the preparer check, reboot transactional hosts.
    /// `testing` selects the repo-`add` vs repo-`remove` path and the testing
    /// preparer variant; `force` toggles `--force-resolution`; `installed_only`
    /// only touches already-installed packages; `allow_removal` skips the
    /// removal guard, as for [`perform_install`](Self::perform_install).
    ///
    /// Returns `Err` on a missing preparer, lock contention, a failed issue-repo
    /// fan-out, a per-host prepare-command failure, or a prepare check failure.
    #[allow(clippy::too_many_arguments)]
    async fn perform_prepare(
        &self,
        targets: &mut HostsGroup,
        packages: &[String],
        force: bool,
        testing: bool,
        installed_only: bool,
        allow_removal: bool,
        diagnostics: &mut Vec<crate::update_workflow::Diagnostic>,
    ) -> Result<(), crate::update_workflow::UpdateError> {
        let Some(report) = self.as_set_repo() else {
            return Ok(());
        };
        targets.set_extra_protected_packages(self.base().config.target_protected_packages.clone());
        let id = self.rrid().map(ToString::to_string);
        update_flow::perform_prepare(
            targets,
            report,
            id.as_deref(),
            packages,
            force,
            testing,
            installed_only,
            allow_removal,
            diagnostics,
        )
        .await
    }

    /// Downgrades `packages` on every host.
    ///
    /// Under the operation lock: remove the issue repos, resolve each package's
    /// available downgrade version, downgrade (one transaction per host), run
    /// the check, reboot transactional hosts. `allow_removal` skips the removal
    /// guard, as for [`perform_install`](Self::perform_install), and puts
    /// `--force-resolution` back on the transaction.
    ///
    /// Returns `Err` on a missing downgrader, lock contention, or a per-host
    /// downgrade check failure.
    async fn perform_downgrade(
        &self,
        targets: &mut HostsGroup,
        packages: &[String],
        allow_removal: bool,
        diagnostics: &mut Vec<crate::update_workflow::Diagnostic>,
    ) -> Result<(), crate::update_workflow::UpdateError> {
        let Some(report) = self.as_set_repo() else {
            return Ok(());
        };
        targets.set_extra_protected_packages(self.base().config.target_protected_packages.clone());
        let id = self.rrid().map(ToString::to_string);
        update_flow::perform_downgrade(
            targets,
            report,
            packages,
            id.as_deref(),
            allow_removal,
            diagnostics,
        )
        .await
    }

    /// Updates the hosts with this report's maintenance update.
    ///
    /// The full bespoke update flow: optional prepare, package checks, repo add,
    /// the per-host update check, transactional reboot, and the two-phase repo
    /// cleanup — remove on success, **keep** on failure for retry/diagnosis.
    /// `options` carries the command's `--noprepare`, `--newpackage` and
    /// `--allow-removal`.
    ///
    /// Returns `Err` on a per-host `updater` check failure (after a best-effort
    /// downgrade rollback) or a hard missing-updater failure; non-fatal
    /// diagnostics from the check are appended to `diagnostics`.
    async fn perform_update(
        &self,
        targets: &mut HostsGroup,
        options: crate::update_workflow::UpdateOptions,
        diagnostics: &mut Vec<crate::update_workflow::Diagnostic>,
    ) -> Result<(), crate::update_workflow::UpdateError> {
        let Some(report) = self.as_set_repo() else {
            return Ok(());
        };
        targets.set_extra_protected_packages(self.base().config.target_protected_packages.clone());
        let packages = self.get_package_list();
        update_flow::perform_update_with_rollback(
            report,
            self.rrid(),
            &packages,
            targets,
            options,
            diagnostics,
        )
        .await
    }

    /// Verifies the loaded template hash.
    ///
    /// Returns a [`HashCheck`] rather than raising, so
    /// [`make_testreport`](crate::make_testreport) can branch on it. The default,
    /// for the null object and the non-git reports (OBS/PI), is
    /// [`HashCheck::Ok`]; git-backed reports compare against a hash from Gitea.
    /// They reach Gitea over `http`, the caller's pooled client.
    async fn check_hash(&self, _http: &HttpClient) -> HashCheck {
        HashCheck::Ok
    }

    /// The working directory for target artifacts.
    ///
    /// Defaults to joining `config.target_tempdir` with `paths`; concrete
    /// reports override to root under the loaded report.
    fn target_wd(&self, paths: &[&str]) -> PathBuf {
        let mut p = self.base().config.target_tempdir.clone();
        for part in paths {
            p.push(part);
        }
        p
    }

    /// Whether a real report is loaded. Defaults to `true`; the null object
    /// overrides to `false`.
    fn is_loaded(&self) -> bool {
        true
    }

    /// Exposes this report as a [`SetRepo`] when it can add/remove issue repos.
    ///
    /// A `dyn TestReport` cannot be downcast to the object-safe `SetRepo`, but
    /// [`HostsGroup::fanout_set_repo`](mtui_hosts::HostsGroup) needs one.
    /// SL/PI/OBS return `Some(self)`; the null report keeps `None`, which makes
    /// every `perform_*` default a no-op.
    fn as_set_repo(&self) -> Option<&dyn SetRepo> {
        None
    }

    /// The report's parsed [`RequestReviewID`]; `None` for the null report.
    fn rrid(&self) -> Option<&RequestReviewID> {
        self.base().rrid.as_ref()
    }

    /// The report's workflow mode.
    fn workflow(&self) -> Workflow {
        self.base().workflow
    }

    /// The report's openQA state holder; empty for the null report.
    fn openqa(&self) -> &ReportOpenQA {
        &self.base().openqa
    }

    /// Mutably borrows the report's openQA state holder.
    ///
    /// The mutable counterpart of [`openqa`](Self::openqa).
    fn openqa_mut(&mut self) -> &mut ReportOpenQA {
        &mut self.base_mut().openqa
    }

    /// The Gitea pull-request API URL, if any.
    fn giteaprapi(&self) -> Option<&str> {
        self.base().giteaprapi.as_deref()
    }

    /// The Gitea checkout hash recorded in the template, if any.
    fn giteacohash(&self) -> Option<&str> {
        self.base().giteacohash.as_deref()
    }

    /// Which update workflow mtui drives for this report.
    ///
    /// See [`UpdateSource`].
    fn update_source(&self) -> UpdateSource {
        self.base().update_source
    }

    /// The openQA incident id used by the QEM Dashboard / oqa-search queries.
    ///
    /// Uses `rrid.maintenance_id`; `None` for the null report.
    fn incident_id(&self) -> Option<String> {
        self.base().rrid.as_ref().map(|r| r.maintenance_id.clone())
    }
}

/// The Slack message a review request was posted to.
///
/// Both halves are Slack's own canonical identifiers as returned by
/// `chat.postMessage` — never the configured channel *name*, which does not
/// work for the reaction and reply reads that verify the ack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlackReviewMarker {
    /// Canonical channel ID, e.g. `C0123456789`.
    pub channel: String,
    /// Message timestamp, which is also its ID within the channel.
    pub ts: String,
}

/// The outcome of [`TestReport::check_hash`], so the load path
/// ([`make_testreport`](crate::make_testreport)) can branch explicitly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HashCheck {
    /// The template hash matches the Gitea PR head, or there is nothing to
    /// verify (null / OBS / PI reports).
    Ok,
    /// The template hash differs from the Gitea PR head — the template is
    /// stale.
    Mismatch {
        /// The hash recorded in the checked-out template (`giteacohash`).
        expected: String,
        /// The hash currently at the PR head, fetched from Gitea.
        actual: String,
    },
    /// No Gitea API token is configured.
    MissingToken,
    /// The Gitea API call failed; carries the underlying error text for
    /// logging.
    Failed(String),
    /// The PR head Gitea sent is missing or not a commit id; carries the
    /// error text, which never quotes the head.
    BadHead(String),
}

/// Logs each part left out of `whose` statistics, and in one DEBUG line the
/// keys set aside because this mtui does not model them.
pub(crate) fn log_dropped(whose: &str, dropped: &[Dropped]) {
    let mut unmodelled = Vec::new();
    for part in dropped {
        match part.kind {
            DroppedKind::Refused => tracing::warn!(
                pointer = %one_line(&part.pointer, Some(200)),
                reason = %part.reason,
                "statistics: left out a part of {whose}"
            ),
            DroppedKind::Unmodelled => unmodelled.push(part.pointer.as_str()),
        }
    }
    if !unmodelled.is_empty() {
        tracing::debug!(
            count = unmodelled.len(),
            keys = %one_line(&unmodelled.join(", "), Some(200)),
            "statistics: set aside keys of {whose} this mtui does not model"
        );
    }
}

/// The `statistics` of the document body `raw`, `None` when it has none or
/// none could be read, and each part dropped from it; a section that is not
/// JSON is one refused part.
#[must_use]
pub fn read_document_statistics(raw: &str) -> (Option<Statistics>, Vec<Dropped>) {
    match Statistics::of_document(raw) {
        Ok(None) => (None, Vec::new()),
        Ok(Some((statistics, dropped))) => (
            (statistics != Statistics::default()).then_some(statistics),
            dropped,
        ),
        Err(e) => {
            tracing::debug!(cause = %sanitize_log(&e.to_string(), Some(200)), "statistics: the document body is not JSON mtui can read");
            let whole = Dropped {
                pointer: "/statistics".to_owned(),
                kind: DroppedKind::Refused,
                reason: "not JSON mtui can read".to_owned(),
            };
            (None, vec![whole])
        }
    }
}

/// [`read_document_statistics`], each dropped part logged.
pub(crate) fn document_statistics(raw: &str) -> (Option<Statistics>, Vec<Dropped>) {
    let read = read_document_statistics(raw);
    log_dropped("teregen's copy", &read.1);
    read
}

#[cfg(test)]
mod tests {
    use super::*;
    use mtui_config::options::Config;
    use std::time::Duration;

    fn config() -> Config {
        Config::default()
    }

    #[test]
    fn base_defaults_are_stable() {
        let cfg = config();
        let base = TestReportBase::new(cfg);

        assert_eq!(base.workflow, Workflow::Manual);
        assert!(base.path.is_none());
        assert!(base.update_repos.is_empty());
        assert!(base.hostnames.is_empty());
        assert_eq!(base.lock_comment, "");
        assert!(base.arbiter.is_none());
        assert!(base.owner.is_none());
        assert!(base.pool_claims.is_empty());
        assert!(base.slot_candidates.is_empty());
        assert!(!base.autoconnect_pending);
        assert!(base.bugs.is_empty());
        assert!(base.jira.is_empty());
        assert!(base.testplatforms.is_empty());
        assert!(base.products.is_empty());
        assert_eq!(base.category, "");
        assert_eq!(base.packager, "");
        assert_eq!(base.reviewer, "");
        assert_eq!(base.repository, "");
        assert!(base.repositories.is_empty());
        assert!(base.packages.is_empty());
        assert_eq!(
            *base.host_packages,
            HostPackages::PerProduct(HashMap::new())
        );
        assert!(base.rrid.is_none());
        assert!(base.rating.is_none());
        assert!(base.realid.is_none());
        assert!(base.giteapr.is_none());
        assert!(base.giteaprapi.is_none());
        assert!(base.giteacohash.is_none());
        assert_eq!(base.update_source, UpdateSource::Obs);
        assert!(base.product_warnings.is_empty());
        // Unset until a document is loaded.
        assert!(base.document.is_none());
        assert!(base.document_etag.is_none());
        assert!(!base.document_dirty);
    }

    #[test]
    fn mark_document_authored_ignores_an_empty_touch_list() {
        let mut base = TestReportBase::new(config());
        base.mark_document_authored(&[]).unwrap();
        assert!(!base.document_dirty);
    }

    #[test]
    fn mark_document_authored_sets_the_flag_when_something_was_touched() {
        let mut base = TestReportBase::new(config());
        base.mark_document_authored(&["/testing/openqa"]).unwrap();
        assert!(base.document_dirty);
    }

    #[test]
    fn report_wd_returns_report_parent_and_ensures_it_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let wd = tmp.path().join("checkout");
        let mut base = TestReportBase::new(config());
        base.path = Some(wd.join("log"));

        let got = base.report_wd().expect("report_wd");
        assert_eq!(got, wd);
        assert!(wd.is_dir(), "report_wd must create the directory");
    }

    #[test]
    fn report_wd_errors_when_no_report_loaded() {
        let base = TestReportBase::new(config());
        let err = base.report_wd().expect_err("no path -> error");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    // --- packages_for_host ---

    /// `RPMVersion::parse` rejects only an empty string, which never outranks a
    /// version and is always outranked by one.
    #[test]
    fn is_higher_version_ranks_any_version_above_an_unparseable_one() {
        assert!(is_higher_version("1.0-1", ""));
        assert!(!is_higher_version("", "1.0-1"));
    }

    type TargetSpec<'a> = (&'a str, &'a str, &'a str, &'a [(&'a str, &'a str)]);

    /// The package maps of a document ingested from `raw`.
    fn ingested(raw: &str) -> TestReportBase {
        let doc: mtui_types::report_document::ReportDocument = raw.parse().expect("fixture parses");
        let mut base = TestReportBase::new(config());
        crate::ingest::apply_document(&mut base, &doc);
        base
    }

    /// `MAINTENANCE_OBS` with its targets replaced by `(product, version, arch,
    /// [(name, version-release)])` rows, then ingested.
    fn ingested_with_targets(targets: &[TargetSpec<'_>]) -> TestReportBase {
        let mut doc: mtui_types::report_document::ReportDocument =
            mtui_types::fixtures::MAINTENANCE_OBS.parse().unwrap();
        let template = doc.install.targets[0].clone();
        doc.install.targets = targets
            .iter()
            .map(|(product, version, arch, binaries)| {
                let mut t = template.clone();
                t.product = (*product).to_owned();
                t.version = (*version).to_owned();
                t.arch = (*arch).to_owned();
                t.binaries = binaries
                    .iter()
                    .map(|(name, ver)| ((*name).to_owned(), format!("{ver}.{arch}")))
                    .collect();
                t
            })
            .collect();
        let mut base = TestReportBase::new(config());
        crate::ingest::apply_document(&mut base, &doc);
        base
    }

    fn host(base: (&str, &str, &str), addons: &[(&str, &str, &str)]) -> System {
        System::new(
            SystemProduct::new(base.0, base.1, base.2),
            addons
                .iter()
                .map(|(n, v, a)| SystemProduct::new(*n, *v, *a))
                .collect(),
            false,
        )
    }

    /// `(name, required)` of what `packages_for_host` seeds `system` with.
    fn seeded(base: &TestReportBase, system: &System) -> Vec<(String, Option<String>)> {
        packages_for_host(&base.host_packages, system)
            .iter()
            .map(|p| (p.name.clone(), p.required().map(ToString::to_string)))
            .collect()
    }

    fn want(rows: &[(&str, &str)]) -> Vec<(String, Option<String>)> {
        rows.iter()
            .map(|(n, v)| ((*n).to_owned(), Some((*v).to_owned())))
            .collect()
    }

    /// A report whose only target is an LTSS one still seeds the plain-SLES
    /// base host that carries the LTSS addon.
    #[test]
    fn packages_for_host_seeds_a_base_host_from_its_ltss_addon() {
        let base = ingested(mtui_types::fixtures::MAINTENANCE_OBS);
        let system = host(
            ("SLES", "15-SP6", "s390x"),
            &[("SLES-LTSS", "15-SP6", "s390x")],
        );
        assert_eq!(
            seeded(&base, &system),
            want(&[
                ("smc-tools", "1.8.8-150600.3.9.1"),
                ("smc-tools-completion", "1.8.8-150600.3.9.1"),
            ])
        );
    }

    /// A TERADATA host gets only the TERADATA target's packages, not those of
    /// another product that shares its base version.
    #[test]
    fn packages_for_host_seeds_only_the_matching_products_targets() {
        let base = ingested_with_targets(&[
            (
                "SLE-Product-SLES",
                "15-SP4-TERADATA",
                "x86_64",
                &[("stunnel", "5.62-150200.3.19.1")],
            ),
            (
                "SLE-Product-SLES_SAP",
                "15-SP4",
                "x86_64",
                &[("smc-tools", "1.8.8-150600.3.9.1")],
            ),
        ]);
        let system = host(("SLES_TERADATA", "15-SP4", "x86_64"), &[]);
        assert_eq!(
            seeded(&base, &system),
            want(&[("stunnel", "5.62-150200.3.19.1")])
        );
    }

    #[test]
    fn packages_for_host_skips_a_target_of_another_arch() {
        let base = ingested_with_targets(&[
            (
                "SLE-Product-SLES",
                "15-SP6-LTSS",
                "s390x",
                &[
                    ("smc-tools", "1.8.8-150600.3.9.1"),
                    ("smc-tools-completion", "1.8.8-150600.3.9.1"),
                ],
            ),
            (
                "SLE-Product-SLES",
                "15-SP6-LTSS",
                "x86_64",
                &[("smc-tools", "1.8.8-150600.3.9.1")],
            ),
        ]);
        let system = host(
            ("SLES", "15-SP6", "x86_64"),
            &[("SLES-LTSS", "15-SP6", "x86_64")],
        );
        assert_eq!(
            seeded(&base, &system),
            want(&[("smc-tools", "1.8.8-150600.3.9.1")])
        );
    }

    /// Each package keeps the higher required version of the two products
    /// naming it, whichever of them sorts first.
    #[test]
    fn packages_for_host_keeps_the_higher_version_two_products_name() {
        let base = ingested_with_targets(&[
            (
                "SLE-Product-SLES",
                "15-SP6",
                "s390x",
                &[
                    ("smc-tools", "1.8.8-150600.3.6.1"),
                    ("smc-tools-completion", "1.8.8-150600.3.9.1"),
                ],
            ),
            (
                "SLE-Product-SLES",
                "15-SP6-LTSS",
                "s390x",
                &[
                    ("smc-tools", "1.8.8-150600.3.9.1"),
                    ("smc-tools-completion", "1.8.8-150600.3.6.1"),
                ],
            ),
        ]);
        let system = host(
            ("SLES", "15-SP6", "s390x"),
            &[("SLES-LTSS", "15-SP6", "s390x")],
        );
        assert_eq!(
            seeded(&base, &system),
            want(&[
                ("smc-tools", "1.8.8-150600.3.9.1"),
                ("smc-tools-completion", "1.8.8-150600.3.9.1"),
            ])
        );
    }

    /// A host none of whose products a target names tracks nothing, even when
    /// its base version matches a target's: the update adds no repository there.
    #[test]
    fn packages_for_host_seeds_nothing_on_a_host_matching_no_product() {
        let base = ingested(mtui_types::fixtures::MAXIMAL);
        let system = host(("SLES_SAP", "15-SP6", "x86_64"), &[]);
        assert_eq!(seeded(&base, &system), want(&[]));
    }

    /// A SLE 12 module target (`SLE-Module-Public-Cloud 12`) seeds a 12-SP5 host
    /// through the module's own `.prod` version, `12`; a 12-SP5 host without the
    /// module tracks nothing.
    #[test]
    fn packages_for_host_seeds_a_sle12_host_only_through_its_module() {
        let base = ingested(mtui_types::fixtures::MAINTENANCE_OPENQA_L3);
        let with_module = host(
            ("SLES", "12-SP5", "x86_64"),
            &[("sle-module-public-cloud", "12", "x86_64")],
        );
        assert_eq!(
            seeded(&base, &with_module),
            want(&[("google-guest-agent", "20260903.01-1.73.1")])
        );
        let without = host(("SLES", "12-SP5", "x86_64"), &[]);
        assert_eq!(seeded(&base, &without), want(&[]));
    }

    #[test]
    fn packages_for_host_seeds_the_shared_set_for_a_product_increment() {
        let base = ingested(mtui_types::fixtures::PI);
        assert!(matches!(*base.host_packages, HostPackages::Shared(_)));
        let system = host(("SLES", "16.0", "x86_64"), &[]);
        assert_eq!(seeded(&base, &system), want(&[("examplepkg", "1.0-1.1")]));
    }

    /// A minimal report with a fixed id, so the trait-default metadata helpers
    /// can be exercised directly.
    struct MetaReport {
        base: TestReportBase,
    }

    #[async_trait::async_trait]
    impl TestReport for MetaReport {
        fn base(&self) -> &TestReportBase {
            &self.base
        }
        fn base_mut(&mut self) -> &mut TestReportBase {
            &mut self.base
        }
        fn id(&self) -> String {
            "SUSE:Maintenance:1:1".to_owned()
        }
        fn update_repos_parser(&self) -> HashMap<SystemProduct, String> {
            HashMap::new()
        }
        async fn check_hash(&self, _http: &mtui_datasources::HttpClient) -> HashCheck {
            HashCheck::Ok
        }
    }

    fn meta_report() -> MetaReport {
        let mut base = TestReportBase::new(config());
        base.category = "recommended".to_owned();
        base.reviewer = "alice".to_owned();
        base.bugs.insert("1200000".to_owned(), "boom".to_owned());
        base.jira.insert("PED-1".to_owned(), "epic".to_owned());
        base.testplatforms.push("base=sles".to_owned());
        base.rrid = Some("SUSE:Maintenance:1:1".parse().unwrap());
        base.rating = Some("moderate".to_owned());
        base.giteapr = Some("42".to_owned());
        MetaReport { base }
    }

    #[test]
    fn report_urls_are_derived_from_id_and_config() {
        let r = meta_report();
        assert_eq!(
            r.testreport_url(),
            "https://qam.suse.de/testreports/SUSE:Maintenance:1:1/log"
        );
        assert!(r.fancy_report_url().ends_with("/SUSE:Maintenance:1:1/log"));
        assert_eq!(
            r.document_viewer_url(),
            "https://qam.suse.de/reports/SUSE:Maintenance:1:1/report"
        );
    }

    #[test]
    fn bug_maps_returns_sorted_maps() {
        let r = meta_report();
        let (bugs, jira) = r.bug_maps();
        assert_eq!(bugs.get("1200000").map(String::as_str), Some("boom"));
        assert_eq!(jira.get("PED-1").map(String::as_str), Some("epic"));
    }

    #[test]
    fn show_yourself_data_drops_empty_and_sorts() {
        let mut r = meta_report();
        let rows = r.show_yourself_data();
        assert!(rows.iter().all(|(_, v)| !v.is_empty()));
        let labels: Vec<&str> = rows.iter().map(|(l, _)| l.as_str()).collect();
        let mut sorted = labels.clone();
        sorted.sort_unstable();
        assert_eq!(labels, sorted);
        // Populated fields surface; empty ones (Packager) do not.
        let has = |name: &str| rows.iter().any(|(l, _)| l == name);
        assert!(has("Category"));
        assert!(has("Reviewer"));
        assert!(has("Bugs"));
        assert!(has("Testplatform"));
        assert!(has("ReviewRequestID"));
        assert!(has("Rating"));
        assert!(has("Gitea PR"));
        assert!(!has("Packager"));
        let build = rows.iter().find(|(l, _)| l == "Build checks").unwrap();
        assert_eq!(
            build.1,
            "https://qam.suse.de/testreports/SUSE:Maintenance:1:1/build_checks"
        );
        assert_eq!(
            rows.iter().find(|(l, _)| l == "Testreport").unwrap().1,
            "https://qam.suse.de/testreports/SUSE:Maintenance:1:1/log"
        );
        r.base.document = Some(mtui_types::fixtures::MAINTENANCE_OPENQA_L3.parse().unwrap());
        let rows = r.show_yourself_data();
        assert_eq!(
            rows.iter().find(|(l, _)| l == "Testreport").unwrap().1,
            "https://qam.suse.de/reports/SUSE:Maintenance:1:1/report"
        );
        assert_eq!(
            rows.iter().find(|(l, _)| l == "Build checks").unwrap().1,
            "https://qam.suse.de/testreports/SUSE:Maintenance:1:1/build_checks"
        );
    }

    #[test]
    fn build_checks_url_trims_trailing_slash_from_reports_base() {
        let mut r = meta_report();
        r.base.config.reports_url.push('/');

        let rows = r.show_yourself_data();

        assert_eq!(
            rows.iter()
                .find(|(label, _)| label == "Build checks")
                .unwrap()
                .1,
            "https://qam.suse.de/testreports/SUSE:Maintenance:1:1/build_checks"
        );
        assert_eq!(
            rows.iter()
                .find(|(label, _)| label == "Testreport")
                .unwrap()
                .1,
            "https://qam.suse.de/testreports/SUSE:Maintenance:1:1/log"
        );
    }

    #[test]
    fn rrid_workflow_gitea_incident_accessors() {
        let empty = MetaReport {
            base: TestReportBase::new(config()),
        };
        assert!(empty.rrid().is_none());
        assert!(empty.incident_id().is_none());

        let mut base = TestReportBase::new(config());
        base.rrid = Some("SUSE:Maintenance:12345:67890".parse().unwrap());
        base.giteaprapi = Some("https://gitea/api/pr/1".to_owned());
        base.giteacohash = Some("deadbeef".to_owned());
        base.update_source = UpdateSource::Git;
        base.workflow = Workflow::Kernel;
        let r = MetaReport { base };
        assert_eq!(r.rrid().unwrap().maintenance_id, "12345");
        assert_eq!(r.incident_id().as_deref(), Some("12345"));
        assert_eq!(r.giteaprapi(), Some("https://gitea/api/pr/1"));
        assert_eq!(r.giteacohash(), Some("deadbeef"));
        assert_eq!(r.update_source(), UpdateSource::Git);
        assert_eq!(r.workflow(), Workflow::Kernel);
    }

    /// A claim whose write was cut before it was recorded is released as this
    /// report's, and only when the attach was taking one.
    #[tokio::test]
    async fn an_unattached_host_releases_a_claim_it_never_recorded() {
        for (pool, teardown) in [(true, false), (false, false), (true, true), (false, true)] {
            let rrid = "SUSE:Maintenance:1:1";
            let config = Config::default();
            let line = format!(
                "{}:{}:{}:mtui pool {rrid} [{rrid}]",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs(),
                config.session_user,
                std::process::id()
            );
            let conn = mtui_hosts::MockConnection::new("h1")
                .with_file(mtui_hosts::POOL_LOCK_PATH, line.into_bytes());
            let mut target = Target::with_connection_and_config(
                &config,
                "h1",
                mtui_types::enums::TargetState::Enabled,
                Box::new(conn.clone()),
            );
            target.set_rrid(rrid);

            let mut host = Unattached { target, pool };
            if teardown {
                let mut r = MetaReport {
                    base: TestReportBase::new(config),
                };
                r.base_mut().unattached.push(host);
                r.release_pool_claims(Duration::from_secs(5)).await;
                r.base_mut().targets.close(None).await;
            } else {
                assert!(host.release().await);
            }

            let left = conn.file_contents(mtui_hosts::POOL_LOCK_PATH).is_some();
            assert_eq!(left, !pool, "teardown: {teardown}");
            assert!(conn.is_closed());
        }
    }

    /// Another process of this user claimed the host for the same update: with
    /// no write of ours on record, only the pid or the lease tells its line
    /// from ours.
    #[tokio::test]
    async fn an_unattached_host_leaves_a_claim_another_process_wrote() {
        let rrid = "SUSE:Maintenance:1:1";
        let config = Config::default();
        let me = std::process::id();
        for (pid, lease) in [(me + 1, ""), (me, " lease=another1")] {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            let user = &config.session_user;
            let line = format!("{now}:{user}:{pid}:mtui pool {rrid} [{rrid}]{lease}");
            let conn = mtui_hosts::MockConnection::new("h1")
                .with_file(mtui_hosts::POOL_LOCK_PATH, line.into_bytes());
            let mut target = Target::with_connection_and_config(
                &config,
                "h1",
                mtui_types::enums::TargetState::Enabled,
                Box::new(conn.clone()),
            );
            target.set_rrid(rrid);

            assert!(Unattached { target, pool: true }.release().await);

            assert!(
                conn.file_contents(mtui_hosts::POOL_LOCK_PATH).is_some(),
                "deleted {pid}{lease}"
            );
        }
    }

    /// A claim taken over from an earlier process of this user is on record, so
    /// it is released although its line names that process.
    #[tokio::test]
    async fn an_unattached_host_releases_a_claim_it_adopted() {
        let rrid = "SUSE:Maintenance:1:1";
        let config = Config::default();
        let (user, pid) = (&config.session_user, std::process::id() + 1);
        let line = format!("9999999999:{user}:{pid}:mtui pool {rrid} [{rrid}]");
        // Inactive, so `close` alone would skip the claim.
        let conn = mtui_hosts::MockConnection::new("h1")
            .inactive()
            .with_file(mtui_hosts::POOL_LOCK_PATH, line.into_bytes());
        let mut target = Target::with_connection_and_config(
            &config,
            "h1",
            mtui_types::enums::TargetState::Enabled,
            Box::new(conn.clone()),
        );
        target.set_rrid(rrid);
        assert!(target.pool_claim("mtui pool x").await.unwrap(), "adopted");

        assert!(Unattached { target, pool: true }.release().await);

        assert_eq!(conn.file_contents(mtui_hosts::POOL_LOCK_PATH), None);
    }

    /// A lock that is not ours, or no lock line at all, leaves nothing to retry.
    #[tokio::test]
    async fn an_unattached_host_is_done_with_a_lock_that_is_not_its_own() {
        let foreign = "9999999999:otheruser:99";
        for (path, line) in [
            (mtui_hosts::TARGET_LOCK_PATH, foreign),
            (mtui_hosts::TARGET_LOCK_PATH, "garbage"),
            (mtui_hosts::TARGET_LOCK_PATH, ""),
            (mtui_hosts::POOL_LOCK_PATH, ""),
            (mtui_hosts::POOL_LOCK_PATH, foreign),
            (mtui_hosts::POOL_LOCK_PATH, "garbage"),
        ] {
            let conn = mtui_hosts::MockConnection::new("h1").with_file(path, line);
            let target = Target::with_connection(
                "h1",
                mtui_types::enums::TargetState::Enabled,
                Box::new(conn.clone()),
            );

            assert!(
                Unattached { target, pool: true }.release().await,
                "{path} {line}"
            );

            assert!(conn.file_contents(path).is_some(), "{path} {line}");
        }
    }

    /// A first failed release disconnected the host; the next one still has to
    /// reach its operation lock.
    #[tokio::test]
    async fn an_unattached_host_already_disconnected_still_gives_up_its_operation_lock() {
        for teardown in [false, true] {
            let conn = mtui_hosts::MockConnection::new("h1").inactive();
            let mut target = Target::with_connection(
                "h1",
                mtui_types::enums::TargetState::Enabled,
                Box::new(conn.clone()),
            );
            target.lock("testing of x").await.unwrap();
            assert!(conn.file_contents(mtui_hosts::TARGET_LOCK_PATH).is_some());
            let mut host = Unattached {
                target,
                pool: false,
            };

            if teardown {
                let mut r = MetaReport {
                    base: TestReportBase::new(config()),
                };
                r.base_mut().unattached.push(host);
                let left = r.release_pool_claims(Duration::from_secs(5)).await;
                assert_eq!(left, BTreeMap::new());
            } else {
                assert!(host.release().await);
            }

            assert_eq!(conn.file_contents(mtui_hosts::TARGET_LOCK_PATH), None);
        }
    }

    /// A host that hangs costs the teardown its budget once and is named.
    #[tokio::test(start_paused = true)]
    async fn a_teardown_names_an_unattached_host_that_does_not_answer() {
        let conn = mtui_hosts::MockConnection::new("h1").with_blocking_sftp_remove(Arc::default());
        let mut target = Target::with_connection(
            "h1",
            mtui_types::enums::TargetState::Enabled,
            Box::new(conn),
        );
        target.lock("").await.unwrap();
        let mut r = MetaReport {
            base: TestReportBase::new(config()),
        };
        r.base_mut().unattached.push(Unattached {
            target,
            pool: false,
        });
        let started = tokio::time::Instant::now();

        let left = r.release_pool_claims(Duration::from_secs(5)).await;

        assert_eq!(left, unfinished(&["h1"]));
        assert_eq!(started.elapsed(), Duration::from_secs(5));
    }

    /// Hosts of both kinds come back in one sorted list.
    #[tokio::test(start_paused = true)]
    async fn a_teardown_names_attached_and_unattached_hosts_in_order() {
        let hung = |name: &str| {
            let conn =
                mtui_hosts::MockConnection::new(name).with_blocking_sftp_remove(Arc::default());
            let state = mtui_types::enums::TargetState::Enabled;
            Target::with_connection(name, state, Box::new(conn))
        };
        let mut attached = hung("h2");
        assert!(attached.pool_claim("mtui pool r [r]").await.unwrap());
        let mut r = MetaReport {
            base: TestReportBase::new(config()),
        };
        r.base_mut().pool_claims.insert("h2".to_owned());
        r.base_mut().targets.add(attached);
        for name in ["h3", "h1"] {
            let mut target = hung(name);
            target.lock("").await.unwrap();
            let pool = false;
            r.base_mut().unattached.push(Unattached { target, pool });
        }

        let left = r.release_pool_claims(Duration::from_secs(5)).await;

        assert_eq!(left.into_keys().collect::<Vec<_>>(), ["h1", "h2", "h3"]);
        assert_eq!(r.base().unattached.names(), ["h1", "h3"]);
    }

    #[test]
    fn an_unattached_host_that_holds_nothing_left_nothing() {
        let base = TestReportBase::new(config());
        let conn = Box::new(mtui_hosts::MockConnection::new("h1"));
        let state = mtui_types::enums::TargetState::Enabled;
        let target = Target::with_connection("h1", state, conn);
        base.unattached.push(Unattached { target, pool: true });
        assert!(base.leftovers().is_empty());
    }

    /// A report that left `target` unattached while another session of the same
    /// update holds the host in-process.
    fn contested(target: Target) -> MetaReport {
        let rrid = "SUSE:Maintenance:1:1".to_owned();
        let arbiter: &'static HostArbiter = Box::leak(Box::new(HostArbiter::new()));
        assert!(arbiter.try_acquire("h1", &("reg-2".to_owned(), rrid.clone())));
        let mut base = TestReportBase::new(config());
        base.arbiter = Some(arbiter);
        base.owner = Some(("reg-1".to_owned(), rrid));
        base.unattached.push(Unattached { target, pool: true });
        MetaReport { base }
    }

    fn lock_target(conn: &mtui_hosts::MockConnection) -> Target {
        let state = mtui_types::enums::TargetState::Enabled;
        Target::with_connection("h1", state, Box::new(conn.clone()))
    }

    const OP: &str = mtui_hosts::TARGET_LOCK_PATH;

    /// Whoever wrote the operation lock now on the host, only the one this
    /// report has on record is its to remove.
    #[tokio::test]
    async fn a_contested_host_keeps_every_operation_lock_but_the_reports_own() {
        let me = Config::default().session_user;
        let pid = std::process::id();
        for (whose, line) in [
            ("another tester's", "1700000000:otheruser:99".to_owned()),
            ("another process's", format!("1700000000:{me}:{}", pid + 1)),
        ] {
            let conn = mtui_hosts::MockConnection::new("h1");
            let mut target = lock_target(&conn);
            target.lock("testing of x").await.unwrap();
            let conn = conn.with_file(OP, line.clone());

            let mut r = contested(target);
            let left = r.release_pool_claims(Duration::from_secs(5)).await;

            assert_eq!(conn.file_contents(OP), Some(line.into_bytes()), "{whose}");
            assert_eq!(left, BTreeMap::new(), "{whose} is not ours to finish");
            assert_eq!(op_left(&r), Some(CloseRelease::TakenOver), "{whose}");
        }

        // Another target of this process, on record in the shared registry.
        let conn = mtui_hosts::MockConnection::new("h1");
        let holders = mtui_hosts::OpLockHolders::default();
        let mut target = lock_target(&conn);
        target.set_op_lock_holders(holders.clone());
        target.lock("testing of x").await.unwrap();
        let fresh = mtui_hosts::MockConnection::new("h1");
        let mut sibling = lock_target(&fresh);
        sibling.set_op_lock_holders(holders);
        sibling.lock("").await.unwrap();
        let line = fresh.file_contents(OP).unwrap();
        let conn = conn.with_file(OP, line.clone());

        let mut r = contested(target);
        let left = r.release_pool_claims(Duration::from_secs(5)).await;

        assert_eq!(conn.file_contents(OP), Some(line), "a sibling's");
        assert_eq!(left, BTreeMap::new());
        assert_eq!(op_left(&r), Some(CloseRelease::TakenOver));
    }

    /// What a release returns for `hosts` still open when its budget ran out.
    fn unfinished(hosts: &[&str]) -> BTreeMap<String, CloseRelease> {
        hosts
            .iter()
            .map(|h| ((*h).to_owned(), CloseRelease::Unfinished))
            .collect()
    }

    /// Why the report's leftover lines call the operation lock on `h1` left.
    fn op_left(r: &MetaReport) -> Option<CloseRelease> {
        r.base()
            .leftovers()
            .get("h1")
            .and_then(|l| l.operation_lock)
    }

    /// A lock file `target` creates and is cut off from writing.
    async fn leave_empty_lock(conn: &mtui_hosts::MockConnection) -> Target {
        let mut target = lock_target(conn);
        // Cut off while the empty file is given its time to settle.
        tokio::time::timeout(Duration::from_millis(50), target.lock("testing of x"))
            .await
            .expect_err("fixture: still settling");
        assert_eq!(conn.file_contents(OP), Some(Vec::new()), "fixture");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        conn.set_mtime(OP, now - 10);
        target
    }

    #[tokio::test]
    async fn a_teardown_names_a_contested_host_that_keeps_the_reports_lock() {
        for failing in [false, true] {
            let mut conn = mtui_hosts::MockConnection::new("h1");
            if failing {
                conn = conn.failing_sftp_remove();
            }
            let mut held = lock_target(&conn);
            held.lock("testing of x").await.unwrap();
            let unwritten = leave_empty_lock(
                &mtui_hosts::MockConnection::new("h1")
                    .with_exclusive_write_left_empty(OP)
                    .failing_sftp_remove(),
            )
            .await;

            let mut r = contested(held);
            let left = r.release_pool_claims(Duration::from_secs(5)).await;
            if failing {
                assert_eq!(left.into_keys().collect::<Vec<_>>(), ["h1"]);
                assert_eq!(op_left(&r), Some(CloseRelease::Attempted));
                let mut r = contested(unwritten);
                let left = r.release_pool_claims(Duration::from_secs(5)).await;
                assert_eq!(
                    left.into_keys().collect::<Vec<_>>(),
                    ["h1"],
                    "the file it could not write"
                );
            } else {
                assert_eq!(left, BTreeMap::new());
                assert_eq!(op_left(&r), None);
            }
        }
    }

    /// `add_host -t X -t X` cut off leaves two entries of one host.
    #[tokio::test]
    async fn a_teardown_names_a_contested_host_once() {
        let conn = mtui_hosts::MockConnection::new("h1").failing_sftp_remove();
        let (mut one, mut two) = (lock_target(&conn), lock_target(&conn));
        one.lock("testing of x").await.unwrap();
        two.lock("testing of x").await.unwrap();
        let mut r = contested(one);
        let two = Unattached {
            target: two,
            pool: true,
        };
        r.base_mut().unattached.push(two);

        let left = r.release_pool_claims(Duration::from_secs(5)).await;

        assert_eq!(left.into_keys().collect::<Vec<_>>(), ["h1"]);
    }

    /// The reason of an earlier, failed release does not outlive a later one
    /// that hangs.
    #[tokio::test(start_paused = true)]
    async fn a_teardown_says_a_hung_release_was_abandoned() {
        let gate = Arc::new(tokio::sync::Notify::new());
        gate.notify_one();
        let conn = mtui_hosts::MockConnection::new("h1")
            .with_blocking_sftp_remove(Arc::clone(&gate))
            .failing_sftp_remove();
        let mut target = lock_target(&conn);
        target.lock("testing of x").await.unwrap();
        let mut r = contested(target);
        r.release_pool_claims(Duration::from_secs(5)).await;
        assert_eq!(op_left(&r), Some(CloseRelease::Attempted), "fixture");

        let left = r.release_pool_claims(Duration::from_secs(5)).await;

        assert_eq!(left, unfinished(&["h1"]));
        assert_eq!(op_left(&r), Some(CloseRelease::Unfinished));
    }

    /// The other session writes its lock file before it records it, so a line of
    /// this process proves nothing to a report with no lock on record.
    #[tokio::test]
    async fn a_contested_host_keeps_an_operation_lock_the_report_never_took() {
        let me = Config::default().session_user;
        let line = format!("1700000000:{me}:{}:testing of x", std::process::id());
        let conn = mtui_hosts::MockConnection::new("h1").with_file(OP, line);

        contested(lock_target(&conn))
            .release_pool_claims(Duration::from_secs(5))
            .await;

        assert!(conn.file_contents(OP).is_some());
    }

    /// A lock file the report created and could not write blocks the other
    /// session just the same.
    #[tokio::test]
    async fn a_contested_host_loses_a_lock_file_the_report_left_empty() {
        let conn = mtui_hosts::MockConnection::new("h1").with_exclusive_write_left_empty(OP);
        let target = leave_empty_lock(&conn).await;

        contested(target)
            .release_pool_claims(Duration::from_secs(5))
            .await;

        assert_eq!(conn.file_contents(OP), None);
    }

    /// A host no other session holds is released whole elsewhere.
    #[tokio::test]
    async fn an_uncontested_host_is_left_to_the_full_release() {
        let conn = mtui_hosts::MockConnection::new("h1");
        let mut target = lock_target(&conn);
        target.lock("testing of x").await.unwrap();
        let base = TestReportBase::new(config());
        base.unattached.push(Unattached { target, pool: true });

        base.unlock_contested(Duration::from_secs(5)).await;

        assert!(conn.file_contents(OP).is_some());
        assert_eq!(base.unattached.names(), ["h1"]);
    }

    /// Dropped or out of time, the host stays listed.
    #[tokio::test(start_paused = true)]
    async fn a_teardown_bounds_the_release_of_a_contested_host_and_keeps_it() {
        for cut in [Duration::from_secs(1), Duration::from_secs(60)] {
            let conn =
                mtui_hosts::MockConnection::new("h1").with_blocking_sftp_remove(Arc::default());
            let mut target = lock_target(&conn);
            target.lock("testing of x").await.unwrap();
            let mut r = contested(target);
            let started = tokio::time::Instant::now();

            let teardown = r.release_pool_claims(Duration::from_secs(5));
            let done = tokio::time::timeout(cut, teardown).await;

            assert_eq!(started.elapsed(), cut.min(Duration::from_secs(5)));
            let named = (cut > Duration::from_secs(5)).then(|| unfinished(&["h1"]));
            assert_eq!(done.ok(), named);
            assert_eq!(r.base().unattached.names(), ["h1"]);
        }
    }

    /// `unload` cancelled while a host hangs leaves the template loaded: the
    /// host is still its to release, and free for the next draw.
    #[tokio::test(start_paused = true)]
    async fn a_dropped_teardown_gives_back_the_hosts_it_did_not_release() {
        let arbiter: &'static HostArbiter = Box::leak(Box::new(HostArbiter::new()));
        let mut r = MetaReport {
            base: TestReportBase::new(config()),
        };
        r.base_mut().arbiter = Some(arbiter);
        r.base_mut().owner = Some(("reg-1".to_owned(), "SUSE:Maintenance:1:1".to_owned()));
        let hung = mtui_hosts::MockConnection::new("h1").with_blocking_sftp_remove(Arc::default());
        for conn in [hung, mtui_hosts::MockConnection::new("h2")] {
            let name = mtui_hosts::Connection::hostname(&conn).to_owned();
            let state = mtui_types::enums::TargetState::Enabled;
            let mut target = Target::with_connection(name, state, Box::new(conn));
            target.lock("").await.unwrap();
            let pool = false;
            r.base_mut().unattached.push(Unattached { target, pool });
        }

        let teardown = r.release_pool_claims(Duration::from_secs(45));
        tokio::time::timeout(Duration::from_secs(1), teardown)
            .await
            .expect_err("fixture: h1 hangs");

        assert_eq!(r.base().unattached.names(), ["h1"]);
        assert_eq!(arbiter.owner_of("h1"), None);
        assert_eq!(arbiter.owner_of("h2"), None);
    }

    #[tokio::test]
    async fn an_unattached_host_that_keeps_its_claim_says_so() {
        let conn = mtui_hosts::MockConnection::new("h1").failing_sftp_remove();
        let mut target = Target::with_connection(
            "h1",
            mtui_types::enums::TargetState::Enabled,
            Box::new(conn),
        );
        assert!(target.pool_claim("mtui pool r [r]").await.unwrap());

        assert!(!Unattached { target, pool: true }.release().await);
    }

    #[tokio::test]
    async fn release_pool_claims_drops_arbiter_ownership_and_clears_claims() {
        let owner: Owner = ("reg-1".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        // Leaked to get the `&'static` the field expects without touching the
        // shared process-global singleton.
        let arbiter: &'static HostArbiter = Box::leak(Box::new(HostArbiter::new()));
        assert!(arbiter.try_acquire("h1", &owner));
        assert!(arbiter.try_acquire("h2", &owner));

        let mut base = TestReportBase::new(config());
        base.arbiter = Some(arbiter);
        base.owner = Some(owner.clone());
        base.pool_claims.insert("h1".to_owned());
        base.pool_claims.insert("h2".to_owned());
        base.slot_candidates
            .insert("slot0".to_owned(), vec!["h1".to_owned(), "h2".to_owned()]);
        base.pool_slots.insert("h1".to_owned(), "slot0".to_owned());
        let mut r = MetaReport { base };

        r.release_pool_claims(Duration::from_secs(5)).await;

        assert!(r.base().pool_claims.is_empty());
        assert!(r.base().slot_candidates.is_empty());
        assert!(r.base().pool_slots.is_empty());
        let arbiter = r.base().arbiter.as_ref().unwrap();
        assert!(arbiter.owner_of("h1").is_none());
        assert!(arbiter.owner_of("h2").is_none());
    }

    #[tokio::test]
    async fn release_pool_claims_clears_state_and_names_only_the_hung_host_on_timeout() {
        use mtui_hosts::{MockConnection, POOL_LOCK_PATH, Target};
        use mtui_types::enums::TargetState;

        let rrid = "SUSE:Maintenance:1:1";
        let owner: Owner = ("reg-1".to_owned(), rrid.to_owned());
        let arbiter: &'static HostArbiter = Box::leak(Box::new(HostArbiter::new()));
        for host in ["hung", "healthy", "elsewhere"] {
            assert!(arbiter.try_acquire(host, &owner));
        }

        let me = config().session_user;
        let claim = format!("1700000000:{me}:1:mtui pool {rrid} [{rrid}]");
        let healthy = MockConnection::new("healthy").with_file(POOL_LOCK_PATH, claim);
        let hung = MockConnection::new("hung").with_sftp_session_delay(Duration::from_secs(3600));
        let mut healthy_target =
            Target::with_connection("healthy", TargetState::Enabled, Box::new(healthy.clone()));
        healthy_target.set_rrid(rrid);
        let hung_target = Target::with_connection("hung", TargetState::Enabled, Box::new(hung));

        let mut base = TestReportBase::new(config());
        base.arbiter = Some(arbiter);
        base.owner = Some(owner);
        base.targets = HostsGroup::new(vec![hung_target, healthy_target], false);
        for host in ["hung", "healthy", "elsewhere"] {
            base.pool_claims.insert(host.to_owned());
        }
        base.slot_candidates
            .insert("slot0".to_owned(), vec!["hung".to_owned()]);
        let mut r = MetaReport { base };

        let left = tokio::time::timeout(
            Duration::from_secs(5),
            r.release_pool_claims(Duration::from_millis(100)),
        )
        .await
        .expect("the release must end at its budget");

        // "elsewhere" is claimed but not in the group: never named.
        assert_eq!(left, unfinished(&["hung"]));
        assert!(
            healthy.file_contents(POOL_LOCK_PATH).is_none(),
            "healthy: the release itself removed the claim"
        );
        assert!(r.base().pool_claims.is_empty());
        assert!(r.base().slot_candidates.is_empty());
        for host in ["hung", "healthy", "elsewhere"] {
            assert!(arbiter.owner_of(host).is_none(), "{host}: owner released");
        }
    }

    #[tokio::test]
    async fn release_pool_claims_is_a_noop_when_pooling_never_used() {
        // No arbiter / owner / claims: must not panic and stays empty.
        let mut r = MetaReport {
            base: TestReportBase::new(config()),
        };
        r.release_pool_claims(Duration::from_secs(5)).await;
        r.release_pool_claims(Duration::from_secs(5)).await; // idempotent second call
        assert!(r.base().pool_claims.is_empty());
        assert!(r.base().arbiter.is_none());
    }

    #[tokio::test]
    async fn release_pool_claim_frees_host_and_keeps_siblings() {
        let owner: Owner = ("reg-1".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        let arbiter: &'static HostArbiter = Box::leak(Box::new(HostArbiter::new()));
        assert!(arbiter.try_acquire("h1", &owner));
        assert!(arbiter.try_acquire("h2", &owner));

        let mut base = TestReportBase::new(config());
        base.arbiter = Some(arbiter);
        base.owner = Some(owner.clone());
        base.pool_claims.insert("h1".to_owned());
        base.pool_claims.insert("h2".to_owned());
        // h1 primary, h2 backup sibling, in one slot.
        base.slot_candidates
            .insert("slot0".to_owned(), vec!["h1".to_owned(), "h2".to_owned()]);
        base.pool_slots.insert("h1".to_owned(), "slot0".to_owned());
        base.pool_slots.insert("h2".to_owned(), "slot1".to_owned());
        let mut r = MetaReport { base };

        r.release_pool_claim("h1");

        assert_eq!(
            r.base().pool_slots,
            HashMap::from([("h2".to_owned(), "slot1".to_owned())])
        );
        assert!(!r.base().pool_claims.contains("h1"));
        assert!(r.base().pool_claims.contains("h2"));
        // The freed host is re-acquirable by another owner; the sibling is not.
        let arbiter = r.base().arbiter.as_ref().unwrap();
        let other: Owner = ("reg-2".to_owned(), "SUSE:Maintenance:2:2".to_owned());
        assert!(arbiter.try_acquire("h1", &other));
        assert_eq!(arbiter.owner_of("h2"), Some(owner.clone()));
        assert_eq!(
            r.base().slot_candidates.get("slot0"),
            Some(&vec!["h2".to_owned()])
        );
    }

    #[tokio::test]
    async fn release_pool_claim_prunes_empty_slot() {
        let owner: Owner = ("reg-1".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        let arbiter: &'static HostArbiter = Box::leak(Box::new(HostArbiter::new()));
        assert!(arbiter.try_acquire("only", &owner));

        let mut base = TestReportBase::new(config());
        base.arbiter = Some(arbiter);
        base.owner = Some(owner.clone());
        base.pool_claims.insert("only".to_owned());
        base.slot_candidates
            .insert("slot0".to_owned(), vec!["only".to_owned()]);
        let mut r = MetaReport { base };

        r.release_pool_claim("only");

        assert!(r.base().slot_candidates.is_empty());
        assert!(r.base().pool_claims.is_empty());
        assert!(
            r.base()
                .arbiter
                .as_ref()
                .unwrap()
                .owner_of("only")
                .is_none()
        );
    }

    #[tokio::test]
    async fn release_pool_claim_is_a_noop_when_pooling_never_used() {
        let mut r = MetaReport {
            base: TestReportBase::new(config()),
        };
        // No arbiter/owner/claims: must not panic, idempotent.
        r.release_pool_claim("ghost");
        r.release_pool_claim("ghost");
        assert!(r.base().pool_claims.is_empty());
        assert!(r.base().arbiter.is_none());
    }

    fn part(pointer: &str, kind: DroppedKind) -> Dropped {
        Dropped {
            pointer: pointer.to_owned(),
            kind,
            reason: "why".to_owned(),
        }
    }

    /// Mutations caught: an unmodelled key logged at WARN, called dropped, or
    /// given a line of its own; a refused value logged below WARN.
    #[test]
    fn log_dropped_warns_of_refused_values_and_names_unmodelled_keys_in_one_debug_line() {
        use crate::reports::update_flow::tests::capture_events;
        use tracing::Level;

        let dropped = [
            part("/statistics/time/note", DroppedKind::Unmodelled),
            part("/statistics/time/wall/total", DroppedKind::Refused),
            part("/statistics/tokens/rounds/0/note", DroppedKind::Unmodelled),
        ];
        let ((), events) = capture_events(|| log_dropped("teregen's copy", &dropped));
        assert_eq!(
            events,
            [
                (
                    Level::WARN,
                    "statistics: left out a part of teregen's copy \
                     pointer=/statistics/time/wall/total reason=why"
                        .to_owned()
                ),
                (
                    Level::DEBUG,
                    "statistics: set aside keys of teregen's copy this mtui does not model \
                     count=2 keys=/statistics/time/note, /statistics/tokens/rounds/0/note"
                        .to_owned()
                ),
            ]
        );

        let many: Vec<Dropped> = (0..500)
            .map(|i| {
                part(
                    &format!("/statistics/time/rounds/{i}/note"),
                    DroppedKind::Unmodelled,
                )
            })
            .collect();
        let ((), events) = capture_events(|| log_dropped("teregen's copy", &many));
        let logged: usize = events.iter().map(|e| e.1.len()).sum();
        assert!(logged < 400, "{events:?}");
    }

    /// Mutations caught: the serde cause dropped from the log, or put in the
    /// finding.
    #[test]
    fn an_unreadable_body_logs_its_cause_and_keeps_it_out_of_the_finding() {
        use crate::reports::update_flow::tests::capture_events;

        let (read, events) = capture_events(|| read_document_statistics("not json"));
        assert_eq!(
            read,
            (
                None,
                vec![Dropped {
                    pointer: "/statistics".to_owned(),
                    kind: DroppedKind::Refused,
                    reason: "not JSON mtui can read".to_owned(),
                }]
            )
        );
        assert_eq!(
            events,
            [(
                tracing::Level::DEBUG,
                "statistics: the document body is not JSON mtui can read \
                 cause=expected ident at line 1 column 2"
                    .to_owned()
            )]
        );

        // A body that is one JSON string is quoted by serde, so the cause is capped.
        let body = format!("\"{}\"", "x".repeat(1000));
        let (_, events) = capture_events(|| read_document_statistics(&body));
        let line = &events[0].1;
        assert!(line.contains("string \"xxx") && line.len() < 400, "{line}");
    }

    /// The pointers hold map keys from TeReGen's copy. Mutations caught: the
    /// WARN line's pointer or the DEBUG line's keys logged as they came,
    /// uncleaned or uncapped, or with a U+2028 or U+2029 kept.
    #[test]
    fn log_dropped_cleans_and_caps_the_pointers_it_logs() {
        use crate::reports::update_flow::tests::capture_events;
        use tracing::Level;

        let hostile = format!(
            "/statistics/time/waits/\u{1b}[31mred\u{202e}\nline\u{2028}a\u{2029}b{}",
            "x".repeat(500)
        );
        let dropped = [
            part(&hostile, DroppedKind::Refused),
            part(&hostile, DroppedKind::Unmodelled),
        ];
        let ((), events) = capture_events(|| log_dropped("teregen's copy", &dropped));
        let cleaned = format!("/statistics/time/waits/red line a b{}", "x".repeat(165));
        assert_eq!(
            events,
            [
                (
                    Level::WARN,
                    format!(
                        "statistics: left out a part of teregen's copy \
                         pointer={cleaned}…[truncated] reason=why"
                    )
                ),
                (
                    Level::DEBUG,
                    format!(
                        "statistics: set aside keys of teregen's copy this mtui does not model \
                         count=1 keys={cleaned}…[truncated]"
                    )
                ),
            ]
        );
    }

    /// A section that is not JSON is one WARN line too, its parse error at
    /// DEBUG. Mutations caught: a load, a refresh, a commit or a sync adopting
    /// a copy without logging what it left out of it.
    #[test]
    fn adopting_a_copy_warns_of_each_part_left_out_of_its_statistics() {
        use crate::reports::update_flow::tests::capture_events;
        use tracing::Level;

        let mut body: serde_json::Value =
            serde_json::from_str(mtui_types::fixtures::MAINTENANCE_OPENQA_L3).unwrap();
        body["statistics"] = serde_json::json!({"time": {"wall": {"total": -1, "active": 3}}});
        let negative = body.to_string();
        let not_json = negative.replace(r#""total":-1"#, r#""total":1e400"#);
        let column = not_json.find("1e400").expect("the number in the body") + "1e400".len();
        let warned = |pointer: &str, reason: &str| {
            (
                Level::WARN,
                format!(
                    "statistics: left out a part of teregen's copy pointer={pointer} \
                     reason={reason}"
                ),
            )
        };
        let cases = [
            (
                negative,
                vec![warned(
                    "/statistics/time/wall/total",
                    "not a finite, non-negative number of seconds",
                )],
            ),
            (
                not_json,
                vec![
                    (
                        Level::DEBUG,
                        format!(
                            "statistics: the document body is not JSON mtui can read \
                             cause=number out of range at line 1 column {column}"
                        ),
                    ),
                    warned("/statistics", "not JSON mtui can read"),
                ],
            ),
        ];

        for (raw, logged) in cases {
            let mut base = TestReportBase::new(Config::default());
            base.document = Some(mtui_types::fixtures::MAINTENANCE_OPENQA_L3.parse().unwrap());
            let ((), events) = capture_events(|| base.adopt_unmodelled(&raw));
            assert_eq!(events, logged);

            base.document_etag = Some("\"a\"".to_owned());
            let synced = crate::commit_upload::Synced {
                based_on: "\"a\"".to_owned(),
                etag: Some("\"b\"".to_owned()),
                raw,
            };
            let (adopted, events) = capture_events(|| base.adopt_synced(&synced));
            assert!(adopted.is_some());
            assert_eq!(events, logged);
        }
    }

    /// The merged section holds what mtui measured and the client wrote, so
    /// the line must not call it TeReGen's or unreadable. Mutation caught:
    /// `statistics_over` not logging what `fit` removed.
    #[test]
    fn the_merged_section_warns_of_each_part_left_out_of_it() {
        use crate::reports::update_flow::tests::capture_events;

        let mut base = TestReportBase::new(Config::default());
        base.statistics_local = Some(
            serde_json::from_value(
                serde_json::json!({"time": {"wall": {"total": 5, "waiting": -1}}}),
            )
            .unwrap(),
        );
        let (sent, events) = capture_events(|| base.statistics_to_send());
        assert_eq!(
            serde_json::to_value(sent).unwrap(),
            serde_json::json!({"time": {"wall": {"total": 5.0}}})
        );
        assert_eq!(
            events,
            [(
                tracing::Level::WARN,
                "statistics: left out a part of the merged section \
                 pointer=/statistics/time/wall/waiting \
                 reason=not a finite, non-negative number of seconds"
                    .to_owned()
            )]
        );
    }
}
