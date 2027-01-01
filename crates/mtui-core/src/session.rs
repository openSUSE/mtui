//! Shared, explicitly-passed command state (`Session`).
//!
//! Commands receive `&mut Session` and mutate it through methods — no hidden
//! globals. It owns the [`Config`], the [`TemplateRegistry`], the
//! [`CommandPromptDisplay`] sink, and the flag distinguishing the REPL from
//! headless callers such as `mtui-mcp`. [`metadata`](Session::metadata) /
//! [`targets`](Session::targets) delegate to the active report.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mtui_config::Config;
use mtui_datasources::HttpError;
use mtui_datasources::http::{HttpClient, VerifyPolicy};
use mtui_datasources::oqa_search::JobGroups;
use mtui_datasources::refhost::{Attributes, Refhosts, ResolveConfig, compare};
use mtui_datasources::teregen::TokenStore;
#[cfg(test)]
use mtui_hosts::MockConnection;
use mtui_hosts::{
    Connection, HostArbiter, HostError, HostsGroup, LockOutcome, OpLockHolders, Owner, Prompter,
    Target, shown_lock_comment, shown_lock_user,
};
use mtui_testreport::reports::CommandSetGap;
use mtui_testreport::{
    LoadCancelled, LoadContext, NullReport, TestReport, UnattachedHosts, UpdateKind,
    make_testreport,
};
use mtui_types::UpdateID;
use mtui_types::enums::{TargetState, Workflow};
use mtui_types::hostlog::HostLog;
use mtui_types::sanitize::{MESSAGE_LIMIT, one_line};
use tokio::sync::OwnedMutexGuard;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::attaching::{Attaching, ClaimScope};
use crate::commands::support::holder_name;
use crate::display::CommandPromptDisplay;
use crate::error::CommandError;
use crate::protocol_store::LogArchive;
use crate::template_registry::{ReportEntry, TemplateRegistry, TemplateRow};

/// Why [`Session::load_update`] stopped before it was done.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LoadStopped {
    /// The session's cancel token stopped the wait for TeReGen.
    #[error(transparent)]
    Cancelled(#[from] LoadCancelled),
    /// The loaded copy of this RRID stayed held by another call past the close
    /// budget, so it was kept and the new copy dropped.
    #[error("template busy: {0}")]
    Busy(String),
    /// The session the load would land on began to close while it ran; the
    /// load connected no host, or disconnected the ones it had attached.
    #[error("the session closed while loading {0}")]
    Closed(String),
    /// The session's cancel token stopped the autoconnect: this RRID is loaded
    /// and active, with the hosts that had connected by then.
    #[error("connecting the reference hosts of {0} was cancelled")]
    Connecting(String),
}

/// Where a forked load puts the template it adds, and how it learns that
/// session began to close; see [`Session::set_load_publisher`].
pub trait LoadPublisher: Send + Sync {
    /// Puts `entry`, registered under `rrid`, into the session the fork came
    /// from, sharing it, or answers `false` when that session refuses it.
    fn publish(
        &self,
        rrid: String,
        entry: ReportEntry,
    ) -> std::pin::Pin<Box<dyn Future<Output = bool> + Send>>;

    /// Makes `rrid`, already loaded there, the active template of the session
    /// the fork came from, or answers `false` when it is not loaded there or
    /// that session began to close.
    fn activate(&self, rrid: String) -> std::pin::Pin<Box<dyn Future<Output = bool> + Send>>;

    /// Whether that session has begun to close.
    fn closed(&self) -> bool;
}

/// Wall-clock budget for a host-close fan-out.
///
/// A wedged teardown (a dead peer whose close never returns) must not block the
/// REPL `quit`, template replacement/removal, or the MCP idle-sweep: each bounds
/// its fan-out with this budget and abandons the straggler.
pub const HOST_CLOSE_TIMEOUT: Duration = Duration::from_secs(45);

/// How long an `add_host` spends on releasing a host an earlier attach left, or
/// its own after a cancel or a failed claim; the next one, or the teardown, tries again.
const UNATTACHED_BUDGET: Duration = Duration::from_secs(5);

/// The `[lock]` wait and poll budgets as the signed seconds the arbiter takes.
fn lock_wait_secs(config: &Config) -> (i64, i64) {
    (
        i64::try_from(config.lock_wait).unwrap_or(i64::MAX),
        i64::try_from(config.lock_wait_poll).unwrap_or(i64::MAX),
    )
}

/// Cache slot for [`Session::http_client`], shared across [`fork_for_call`](Session::fork_for_call).
type HttpClientCache = Arc<Mutex<Option<(VerifyPolicy, HttpClient)>>>;

/// Cache slot for [`Session::openqa_transport`], shared across
/// [`fork_for_call`](Session::fork_for_call).
type OpenqaTransportCache = Arc<Mutex<Option<(VerifyPolicy, reqwest::Client)>>>;

/// How long a fetched openQA job-group list is reused. A group created on openQA
/// within this window is not seen until it expires.
const JOB_GROUPS_TTL: Duration = Duration::from_secs(600);

/// The last openQA job-group list, keyed by the base URL it came from.
///
/// One slot, shared across [`fork_for_call`](Session::fork_for_call): the list is
/// the overview's largest download, and one overview is usually followed by an
/// export that wants it again.
#[derive(Clone, Default)]
pub(crate) struct JobGroupsCache(Arc<Mutex<JobGroupsSlot>>);

/// `(base URL, fetched at, list)`.
type JobGroupsSlot = Option<(String, Instant, Arc<JobGroups>)>;

impl JobGroupsCache {
    pub(crate) fn get(&self, base_url: &str) -> Option<Arc<JobGroups>> {
        self.get_at(base_url, Instant::now())
    }

    pub(crate) fn put(&self, base_url: &str, groups: Arc<JobGroups>) {
        self.put_at(base_url, groups, Instant::now());
    }

    fn get_at(&self, base_url: &str, now: Instant) -> Option<Arc<JobGroups>> {
        let slot = self.slot();
        let (url, fetched, groups) = slot.as_ref()?;
        (url == base_url && now.saturating_duration_since(*fetched) < JOB_GROUPS_TTL)
            .then(|| Arc::clone(groups))
    }

    fn put_at(&self, base_url: &str, groups: Arc<JobGroups>, now: Instant) {
        *self.slot() = Some((base_url.to_owned(), now, groups));
    }

    fn slot(&self) -> std::sync::MutexGuard<'_, JobGroupsSlot> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// One command-log entry as show_log renders it.
pub(crate) type LogEntry = mtui_types::hostlog::CommandLog;

/// The explicitly-passed state every command operates on.
pub struct Session {
    /// The application configuration.
    pub config: Config,
    /// Loaded templates and the active pointer.
    pub templates: TemplateRegistry,
    /// The per-call active-report handle: the [`OwnedMutexGuard`] of the entry
    /// this dispatch is acting on.
    ///
    /// [`metadata`](Self::metadata) / [`targets`](Self::targets) read through it
    /// when present and through [`null`](Self::null) otherwise.
    /// [`Command::run`](crate::Command::run) installs it per resolved template,
    /// dropping any prior guard *first* so one [`Session`] never self-deadlocks.
    active_guard: Option<OwnedMutexGuard<Box<dyn TestReport + Send + Sync>>>,
    /// The null-object fallback [`metadata`](Self::metadata) hands out when
    /// nothing is loaded. Never registered, so hosts attached while nothing is
    /// loaded are reachable only via
    /// [`take_teardown_units`](Self::take_teardown_units).
    null: Box<dyn TestReport + Send + Sync>,
    /// Formatted-output sink.
    pub display: CommandPromptDisplay,
    /// `true` for the interactive REPL, `false` for headless callers (MCP),
    /// where there is no `switch` and an unscoped command fans out.
    pub is_repl: bool,
    /// Set by `quit` to ask the REPL loop to exit after the current dispatch;
    /// MCP ignores it. See [`should_exit`](Self::should_exit).
    should_exit: bool,
    /// Optional sink for runtime log-level changes (a `tracing_subscriber::reload`
    /// handle); `None` in tests, where `set_log_level` fails rather than claim a
    /// change.
    log_level_sink: Option<LogLevelSink>,
    /// Optional sink for best-effort desktop notifications, set by the REPL
    /// only, which keeps `mtui-core` free of the CLI notification backend.
    notify_sink: Option<NotifySink>,
    /// The session-level serialised interactive [`Prompter`], or `None`
    /// headlessly, where a command timeout aborts immediately.
    ///
    /// Installed via [`set_prompter`](Self::set_prompter); it reaches each
    /// freshly-built [`Target`] in
    /// [`connect_and_add_hosts`](Self::connect_and_add_hosts) and the active
    /// report's [`HostsGroup`].
    prompter: Option<Prompter>,
    /// Test-only count of [`http_client`](Self::http_client) *builds* (not cached
    /// clones), shared with every fork so per-fork caching shows up.
    #[cfg(test)]
    http_builds: Arc<std::sync::atomic::AtomicUsize>,
    /// Test-only build count for [`openqa_transport`](Self::openqa_transport).
    #[cfg(test)]
    openqa_builds: Arc<std::sync::atomic::AtomicUsize>,
    /// Test-only home of the teregen token cache. Shared with every fork.
    #[cfg(test)]
    teregen_token_dir: Arc<tempfile::TempDir>,
    /// Test-only dial replacement (see [`inject_mock_connection`](Self::inject_mock_connection)).
    #[cfg(test)]
    mock_conns: std::collections::HashMap<String, MockConnection>,
    /// Test-only: the review-hold check treats the review as held without a
    /// read. `false` (the live check) unless a testkit builder seeds it.
    #[cfg(test)]
    pub(crate) hold_assumed: bool,
    /// The `(rrid, host)` pairs this dispatch attached without a confirmed
    /// testing lock and printed so.
    pub(crate) missing_locks: Vec<(String, String)>,
    /// Per-slot candidate shuffle, so pool selection spreads load across
    /// interchangeable refhosts. Tests override it with the identity.
    shuffle: ShuffleFn,
    /// The cancellation seam: cooperative cancel signal for the dispatch this
    /// session is driving (MCP `job_cancel`).
    ///
    /// [`fork_for_call`](Self::fork_for_call) *clones* it, and `mtui-mcp`
    /// installs a per-job token via [`set_cancel_token`](Self::set_cancel_token).
    /// [`Command::run`](crate::Command::run) checks it before dispatch and
    /// between fan-out templates. Purely cooperative: a body that never checks is
    /// hard-aborted by the MCP job layer after its grace period.
    cancel: CancellationToken,
    /// Lazily-built, session-scoped outbound [`HttpClient`], cached with the
    /// [`VerifyPolicy`] it was built under.
    ///
    /// Built once and cloned (a per-command client means a cold pool per
    /// command), rebuilding only when the posture changes. Interior mutability
    /// lets `&Session` call sites populate it lazily. The `Arc` is **shared**
    /// with every [`fork_for_call`](Self::fork_for_call) descendant: the MCP
    /// canonical session never dispatches directly, so a per-fork slot would
    /// never warm. The guard is held across the build deliberately, so
    /// concurrent cold forks convoy on one build instead of doing N.
    http_client: HttpClientCache,
    /// Lazily-built, session-scoped openQA transport (a redirect-less,
    /// no-reqwest-retry `reqwest::Client`), cached and shared across forks like
    /// [`http_client`](Self::http_client) so back-to-back connectors share a pool.
    openqa_transport: OpenqaTransportCache,
    /// The last fetched openQA job-group list, shared across forks like
    /// [`http_client`](Self::http_client).
    job_groups: JobGroupsCache,
    /// Indexed product-composer files, shared across forks like
    /// [`http_client`](Self::http_client).
    composer: crate::route::ComposerCache,
    /// Command logs kept past their host, and how far the live ones are
    /// written to disk ([`crate::protocol_store`]).
    ///
    /// A `Target` owns the only verbatim record of what ran on it, so dropping it
    /// (via `remove_host`) must not destroy the session's copy. Shared with every
    /// [`fork_for_call`](Self::fork_for_call), and dropped from memory with its
    /// template by [`forget_detached_logs`](Self::forget_detached_logs).
    pub(crate) log_archive: Arc<Mutex<LogArchive>>,
    /// The registry through which every target in this process sees the
    /// operation locks its siblings hold.
    ///
    /// Wire ownership is per user + PID, so two templates (or MCP sessions)
    /// sharing a refhost would otherwise read each other's lock as their own.
    /// Shared with every [`fork_for_call`](Self::fork_for_call); the MCP registry
    /// hands one instance to all its sessions via
    /// [`set_op_lock_holders`](Self::set_op_lock_holders). Pushed onto the active
    /// group on every [`activate`](Self::activate) and onto each target before it
    /// connects.
    op_lock_holders: OpLockHolders,
    /// Where a load publishes the template it adds; never inherited by a fork.
    load_publisher: Option<Arc<dyn LoadPublisher>>,
}

/// Maximum matching of slots to the hosts in `free` by augmenting paths,
/// trying an unmatched host first so earlier slots and candidates win ties.
/// The hosts `first(slot, host)` accepts are matched before the rest and stay
/// matched, so as many of them serve as any maximum matching allows.
pub(crate) fn match_slots<'a>(
    free: &[Vec<&'a String>],
    first: impl Fn(usize, &String) -> bool,
) -> Vec<Option<&'a String>> {
    use std::collections::{HashMap, HashSet};
    fn augment<'a>(
        slot: usize,
        free: &[Vec<&'a String>],
        taken: &mut HashMap<&'a String, usize>,
        seen: &mut HashSet<&'a String>,
    ) -> bool {
        if let Some(&host) = free[slot].iter().find(|h| !taken.contains_key(*h)) {
            taken.insert(host, slot);
            return true;
        }
        for &host in &free[slot] {
            if seen.insert(host) && augment(taken[host], free, taken, seen) {
                taken.insert(host, slot);
                return true;
            }
        }
        false
    }
    let preferred: Vec<Vec<&'a String>> = free
        .iter()
        .enumerate()
        .map(|(slot, hosts)| hosts.iter().copied().filter(|h| first(slot, h)).collect())
        .collect();
    let mut taken = HashMap::new();
    let matched_first: Vec<bool> = (0..free.len())
        .map(|slot| augment(slot, &preferred, &mut taken, &mut HashSet::new()))
        .collect();
    for slot in (0..free.len()).filter(|s| !matched_first[*s]) {
        augment(slot, free, &mut taken, &mut HashSet::new());
    }
    let mut matched = vec![None; free.len()];
    for (host, slot) in taken {
        matched[slot] = Some(host);
    }
    matched
}

/// A candidate-order shuffle seam: mutates the slot's candidate list in place
/// before the arbiter picks one.
pub type ShuffleFn = fn(&mut [String]);

/// A claim seam over [`HostArbiter::try_acquire`], so a test can lose a
/// matched host to another claim.
type ClaimFn = fn(&HostArbiter, &str, &Owner) -> bool;

/// The default [`ShuffleFn`]: a real random shuffle.
fn random_shuffle(candidates: &mut [String]) {
    use rand::seq::SliceRandom;
    candidates.shuffle(&mut rand::rng());
}

/// Renders a refhosts [`Slot`](mtui_datasources::refhost::Slot) as the
/// `product|version|arch|addon,addon` key
/// [`TestReportBase::slot_candidates`](mtui_testreport::TestReportBase::slot_candidates)
/// groups backup candidates under.
fn slot_key(slot: &mtui_datasources::refhost::Slot) -> String {
    let (product, version, arch, addons) = slot;
    format!("{product}|{version}|{arch}|{}", addons.join(","))
}

/// The active report's seed packages, taken before a `targets_mut()` borrow so
/// the futures that seed hosts borrow plain data and stay `Send`.
pub(crate) struct PackageMeta(Arc<mtui_testreport::HostPackages>);

impl PackageMeta {
    pub(crate) fn of(base: &mtui_testreport::TestReportBase) -> Self {
        Self(Arc::clone(&base.host_packages))
    }

    /// Whether the report carries no package metadata at all.
    pub(crate) fn is_empty(&self) -> bool {
        match &*self.0 {
            mtui_testreport::HostPackages::Shared(set) => set.is_empty(),
            mtui_testreport::HostPackages::PerProduct(by_product) => by_product.is_empty(),
        }
    }

    /// Points `target`'s tracked packages at the report targets matching its
    /// current products and returns what changed. Their installed versions are
    /// left to [`Target::query_versions`].
    ///
    /// A package `target` already tracks keeps its recorded versions and takes
    /// the new required version when the seed carries one. A package no longer
    /// named is dropped unless it carries a recorded check: that one stays as it
    /// was, so a product change cannot erase the evidence `export` verifies.
    pub(crate) fn reseed(&self, target: &mut Target) -> Reseed {
        let seeded = mtui_testreport::testreport::packages_for_host(&self.0, target.system());
        let mut tracked: BTreeMap<String, mtui_types::package::Package> = target
            .packages()
            .iter()
            .map(|p| (p.name.clone(), p.clone()))
            .collect();
        let mut added = Vec::new();
        let mut updated = Vec::new();
        let mut packages: Vec<_> = seeded
            .into_iter()
            .map(|pkg| match tracked.remove(&pkg.name) {
                Some(mut kept) => {
                    if let Some(required) = pkg.required().cloned()
                        && kept.required() != Some(&required)
                    {
                        updated.push((
                            kept.name.clone(),
                            kept.required().cloned(),
                            required.clone(),
                        ));
                        kept.set_required_version(required);
                    }
                    kept
                }
                None => {
                    added.push(pkg.name.clone());
                    pkg
                }
            })
            .collect();
        let (checked, dropped): (Vec<_>, Vec<_>) = tracked
            .into_values()
            .partition(|p| p.before_check().is_checked() || p.after_check().is_checked());
        let names = |pkgs: &[mtui_types::package::Package]| -> Vec<String> {
            pkgs.iter().map(|p| p.name.clone()).collect()
        };
        let summary = Reseed {
            added,
            updated,
            dropped: names(&dropped),
            kept: names(&checked),
        };
        packages.extend(checked);
        packages.sort_by(|a, b| a.name.cmp(&b.name));
        if packages.is_empty() {
            // Tracking nothing means version checks cannot run: say so.
            warn!(
                host = %target.hostname(), system = %target.system(),
                "report metadata names no packages for this host's products; \
                 package list not seeded — version checks cannot run"
            );
        }
        target.set_packages(packages);
        summary
    }
}

/// What [`PackageMeta::reseed`] changed in a host's tracked packages, each
/// list sorted by name.
#[derive(Debug)]
pub(crate) struct Reseed {
    /// Newly tracked, so never checked.
    pub(crate) added: Vec<String>,
    /// Still tracked, with a new required version: `(name, old, new)`.
    pub(crate) updated: Vec<(
        String,
        Option<mtui_types::RPMVersion>,
        mtui_types::RPMVersion,
    )>,
    /// No longer tracked.
    pub(crate) dropped: Vec<String>,
    /// No longer named by the seed, but still tracked for their recorded checks.
    pub(crate) kept: Vec<String>,
}

/// An attached host: its target and its `(host, drift)` entry.
type Attached = (Target, (String, Option<Vec<String>>));

/// Records a host's product drift on the report, or clears a stale entry.
fn record_drift(
    base: &mut mtui_testreport::TestReportBase,
    (host, lines): &(String, Option<Vec<String>>),
) {
    match lines {
        Some(lines) => {
            base.product_warnings.insert(host.clone(), lines.clone());
        }
        None => {
            base.product_warnings.remove(host);
        }
    }
}

/// Why a single host could not be attached to its slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HostFailure {
    Unreachable,
    /// The host connected but its products or root mode could not be read; the
    /// error as one bounded line.
    ProductsUnreadable(String),
    /// Another process holds the remote pool claim; the claiming RRID when it
    /// could be read back.
    ClaimedBy(Option<String>),
    /// Another template of this process holds the host; its [`holder_name`]
    /// unless it let go meanwhile.
    HeldHere(Option<String>),
    /// The host connected but its remote pool claim could not be taken; the
    /// error as one line, and apart from it that its file may still be there.
    /// [`HostError`] limits the host's text in both; a cut here could drop the advice.
    ClaimFailed {
        error: String,
        left: String,
    },
    /// The host connected while an update was loaded, but has no
    /// update-workflow command set. `drift` is its refhosts.yml product drift,
    /// which would otherwise be lost with the host.
    Unusable {
        gap: CommandSetGap,
        drift: Option<Vec<String>>,
    },
    /// A pool-drawn host whose live operation lock another owner holds.
    OperationLocked {
        by: String,
        since: String,
    },
    /// The call was cancelled before the host was attached.
    Cancelled,
}

impl HostFailure {
    pub(crate) fn render(&self) -> String {
        match self {
            Self::Unreachable => "unreachable".to_owned(),
            Self::ProductsUnreadable(error) => format!("products unreadable: {error}"),
            Self::ClaimedBy(rrid) => match rrid.as_deref().map(shown_lock_comment) {
                Some(rrid) if !rrid.is_empty() => format!("claimed by {rrid}"),
                _ => "claimed remotely".to_owned(),
            },
            Self::HeldHere(Some(holder)) => format!(
                "claimed by {holder} in this mtui process, freed by remove_host or unload there"
            ),
            Self::HeldHere(None) => "claimed in this mtui process".to_owned(),
            Self::ClaimFailed { error, left } => format!("pool claim failed: {error}{left}"),
            Self::Unusable { gap, .. } => gap.to_string(),
            Self::OperationLocked { by, since } => {
                format!(
                    "operation lock held by {} since {since}",
                    shown_lock_user(by)
                )
            }
            Self::Cancelled => "cancelled".to_owned(),
        }
    }

    /// Whether attach refused the host rather than failing to take it, so
    /// the refusal is named even when a sibling served its slot.
    fn is_refusal(&self) -> bool {
        match self {
            Self::ProductsUnreadable(_) | Self::Unusable { .. } | Self::OperationLocked { .. } => {
                true
            }
            Self::Unreachable
            | Self::ClaimedBy(_)
            | Self::HeldHere(_)
            | Self::ClaimFailed { .. }
            | Self::Cancelled => false,
        }
    }
}

/// Each host attach refused ([`HostFailure::is_refusal`]), once and sorted by
/// host, whether as a primary (`failures`) or a backup sibling (`unserved`).
fn refused_hosts<'a>(
    failures: &'a [(String, HostFailure)],
    unserved: &'a [Unserved],
) -> Vec<(&'a str, &'a HostFailure)> {
    let backups = unserved.iter().flat_map(Unserved::host_failures);
    let refused: std::collections::BTreeMap<&str, &HostFailure> = failures
        .iter()
        .chain(backups)
        .filter(|(_, f)| f.is_refusal())
        .map(|(h, f)| (h.as_str(), f))
        .collect();
    refused.into_iter().collect()
}

/// A test-target slot, or a testplatform, that `add_host` left without a host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Unserved {
    NoRefhost {
        tp: String,
    },
    /// One requested arch of a testplatform whose other arches matched.
    NoArchRefhost {
        tp: String,
        arch: String,
    },
    InventoryUnavailable,
    /// Every candidate is claimed in-process by another owner, each host with
    /// its [`holder_name`], or already serves another slot (`shared`).
    Busy {
        slot: String,
        holders: Vec<(String, String)>,
        shared: Vec<String>,
    },
    /// Every candidate already serves another slot of this update.
    Shared {
        slot: String,
        hosts: Vec<String>,
    },
    Unconnectable {
        slot: String,
        failures: Vec<(String, HostFailure)>,
    },
    BudgetSpent {
        slot: String,
        tried: Vec<String>,
    },
    /// The call was cancelled before a host served this slot, or while the
    /// hosts were still being picked.
    Cancelled {
        slot: Option<String>,
    },
}

/// Whether the cancel token, and not a host, is why something is missing.
pub(crate) fn left_by_cancel<'a>(
    failures: &[(String, HostFailure)],
    unserved: impl IntoIterator<Item = &'a Unserved>,
) -> bool {
    failures.iter().any(|(_, f)| *f == HostFailure::Cancelled)
        || unserved
            .into_iter()
            .any(|u| matches!(u, Unserved::Cancelled { .. }))
}

impl Unserved {
    /// The hosts this line gives a reason for, with that reason.
    fn host_failures(&self) -> &[(String, HostFailure)] {
        match self {
            Self::Unconnectable { failures, .. } => failures,
            Self::NoRefhost { .. }
            | Self::NoArchRefhost { .. }
            | Self::InventoryUnavailable
            | Self::Busy { .. }
            | Self::Shared { .. }
            | Self::BudgetSpent { .. }
            | Self::Cancelled { .. } => &[],
        }
    }

    /// The one-line, human-facing reason.
    pub(crate) fn render(&self) -> String {
        match self {
            Self::NoRefhost { tp } => format!("testplatform \"{tp}\": no matching refhost"),
            Self::NoArchRefhost { tp, arch } => {
                format!("testplatform \"{tp}\": no refhost for arch {arch}")
            }
            Self::InventoryUnavailable => {
                "refhosts inventory unavailable; no testplatform host resolved".to_owned()
            }
            Self::Busy {
                slot,
                holders,
                shared,
            } => {
                let by = holders
                    .iter()
                    .map(|(h, r)| format!("{h} by {r}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let also = if shared.is_empty() {
                    String::new()
                } else {
                    format!(" or already serving another slot ({})", shared.join(", "))
                };
                format!(
                    "unserved slot {}: all {} candidates claimed in this mtui process ({by}){also}",
                    slot_label(slot),
                    holders.len() + shared.len()
                )
            }
            Self::Shared { slot, hosts } => format!(
                "unserved slot {}: every candidate already serves another slot ({})",
                slot_label(slot),
                hosts.join(", ")
            ),
            Self::Unconnectable { slot, failures } => {
                let why = failures
                    .iter()
                    .map(|(h, f)| format!("{h}: {}", f.render()))
                    .collect::<Vec<_>>()
                    .join("; ");
                format!(
                    "unserved slot {}: no candidate connected ({why})",
                    slot_label(slot)
                )
            }
            Self::BudgetSpent { slot, tried } => format!(
                "unserved slot {}: backup retry budget exhausted (tried {})",
                slot_label(slot),
                tried.join(", ")
            ),
            Self::Cancelled { slot: Some(slot) } => {
                format!("unserved slot {}: cancelled", slot_label(slot))
            }
            Self::Cancelled { slot: None } => "cancelled while picking hosts".to_owned(),
        }
    }
}

/// A [`slot_key`] for display: `product version arch[ +addon…]`.
fn slot_label(key: &str) -> String {
    let mut parts = key.splitn(4, '|');
    let (Some(product), Some(version), Some(arch), Some(addons)) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return key.to_owned();
    };
    let mut label = format!("{product} {version} {arch}");
    for addon in addons.split(',').filter(|a| !a.is_empty()) {
        label.push_str(" +");
        label.push_str(addon);
    }
    label
}

/// The outcome of [`Session::activate`].
///
/// Only [`Active`](Self::Active) installs the per-call guard; the other three
/// leave `metadata()` on the null sentinel and are *not* interchangeable:
/// [`Empty`](Self::Empty) is the legitimate nothing-loaded session, while the
/// other two are races a caller must refuse on rather than answer from the
/// sentinel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activation {
    /// The entry was claimed; `metadata()` is that template's report.
    Active,
    /// Empty rrid: pointer and guard cleared on purpose.
    Empty,
    /// No registry entry under that rrid — unloaded between resolve and claim.
    NotLoaded,
    /// The entry is locked elsewhere, so `try_lock_owned` gave up.
    Busy,
}

impl Activation {
    /// Whether the per-call guard was installed.
    #[must_use]
    pub fn is_active(self) -> bool {
        self == Self::Active
    }
}

/// Why [`Session::with_report`] could not reach a report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportAccess {
    /// No registry entry under that rrid.
    NotLoaded,
    /// The entry is locked by another holder.
    Busy,
}

/// `not loaded` or `busy`, as in "the template is …".
impl std::fmt::Display for ReportAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotLoaded => "not loaded",
            Self::Busy => "busy",
        })
    }
}

/// The log levels `set_log_level` accepts (`info`/`warning`/`error`/
/// `debug`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    /// Only errors.
    Error,
    /// Warnings and above.
    Warning,
    /// Informational and above (the default).
    Info,
    /// Everything, incl. debug tracing.
    Debug,
}

impl LogLevel {
    /// Parses the level name, or `None` if unrecognised.
    #[must_use]
    pub(crate) fn parse(name: &str) -> Option<Self> {
        match name {
            "error" => Some(Self::Error),
            "warning" => Some(Self::Warning),
            "info" => Some(Self::Info),
            "debug" => Some(Self::Debug),
            _ => None,
        }
    }

    /// The corresponding [`tracing::Level`].
    #[must_use]
    pub fn as_tracing(self) -> tracing::Level {
        match self {
            Self::Error => tracing::Level::ERROR,
            Self::Warning => tracing::Level::WARN,
            Self::Info => tracing::Level::INFO,
            Self::Debug => tracing::Level::DEBUG,
        }
    }
}

/// A callback the REPL installs to apply a runtime log-level change.
pub type LogLevelSink = Box<dyn FnMut(LogLevel) + Send>;

/// A callback the REPL installs to surface a desktop notification, called with
/// the message and `true` for error-class toasts (a `stock_dialog-error` icon).
pub type NotifySink = Box<dyn FnMut(&str, bool) + Send>;

/// The active report's hosts, split into the `-t` selection and the rest by
/// [`Session::split_targets`].
///
/// Dropping it merges both halves back into the report. That is the only way
/// back, because a forced abort or a panic can end a command before its last line.
pub(crate) struct SplitTargets<'s> {
    session: &'s mut Session,
    selected: HostsGroup,
    remainder: HostsGroup,
}

impl SplitTargets<'_> {
    /// The session, whose report holds no host meanwhile, and the selection.
    pub(crate) fn parts(&mut self) -> (&mut Session, &mut HostsGroup) {
        (self.session, &mut self.selected)
    }
}

impl Drop for SplitTargets<'_> {
    fn drop(&mut self) {
        let empty = || HostsGroup::new(Vec::new(), false);
        let mut targets = std::mem::replace(&mut self.selected, empty());
        targets.merge(std::mem::replace(&mut self.remainder, empty()));
        self.session.restore_targets(targets);
    }
}

impl Session {
    /// Builds a session for `config` on stdout; `is_repl` is `true` for the
    /// REPL, `false` for MCP.
    #[must_use]
    pub fn new(config: Config, is_repl: bool) -> Self {
        Self::with_display(config, is_repl, CommandPromptDisplay::stdout())
    }

    /// Builds a session with an explicit display sink (test/embedding seam).
    #[must_use]
    pub fn with_display(config: Config, is_repl: bool, display: CommandPromptDisplay) -> Self {
        let templates = TemplateRegistry::new(config.clone());
        let null: Box<dyn TestReport + Send + Sync> = Box::new(NullReport::new(config.clone()));
        Self {
            config,
            templates,
            active_guard: None,
            null,
            display,
            is_repl,
            should_exit: false,
            log_level_sink: None,
            notify_sink: None,
            prompter: None,
            missing_locks: Vec::new(),
            shuffle: random_shuffle,
            cancel: CancellationToken::new(),
            http_client: Arc::new(Mutex::new(None)),
            openqa_transport: Arc::new(Mutex::new(None)),
            job_groups: JobGroupsCache::default(),
            composer: crate::route::ComposerCache::default(),
            log_archive: Arc::new(Mutex::new(LogArchive::default())),
            op_lock_holders: OpLockHolders::default(),
            load_publisher: None,
            #[cfg(test)]
            http_builds: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            #[cfg(test)]
            openqa_builds: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            #[cfg(test)]
            teregen_token_dir: Arc::new(tempfile::tempdir().expect("temp token dir")),
            #[cfg(test)]
            mock_conns: std::collections::HashMap::new(),
            #[cfg(test)]
            hold_assumed: false,
        }
    }

    /// Builds a cheap per-call [`Session`] that **shares** this session's loaded
    /// reports and carries its own display sink.
    ///
    /// The headless MCP concurrency seam: holding the canonical session behind a
    /// mutex across dispatch would serialise *all* calls. A fork's
    /// `TemplateRegistry::snapshot` shares the per-entry report locks, so a
    /// command on RRID `X` locks only `X`'s entry and its mutations stay visible
    /// to the canonical session.
    ///
    /// `config`/`is_repl`/`shuffle` are copied **by value**, so a fork's writes to
    /// them die with it; a command that mutates any of them must declare
    /// [`Command::requires_canonical_session`](crate::Command::requires_canonical_session).
    /// The `http_client`/`openqa_transport` caches are **shared** with the
    /// parent, like the report entry locks and the cancel token, so every call
    /// need not pay a fresh TLS build. That is sound because a posture change
    /// lands only through the MCP exclusive arm, which drains every live fork
    /// first, and the `VerifyPolicy` cache key turns a residual mismatch into a
    /// rebuild. Only the prompter/sinks start empty. Only a
    /// **single-real-template** command that mutates nothing beyond shared report
    /// content is sound to dispatch through a fork.
    #[must_use]
    pub fn fork_for_call(&self, display: CommandPromptDisplay) -> Self {
        // A host added on a fork while nothing is loaded would land in this
        // private `null` and be lost with the fork. Two mechanisms keep that
        // unreachable: nothing loaded never forks (`resolve_command_templates`
        // returns `NullReport`, which `command_lock` maps to the exclusive arm), and
        // that exclusive path releases the canonical active guard on the way out
        // so a later fork's `activate` can re-lock the entry. The second half is
        // enforced in `mtui-mcp`.
        let null: Box<dyn TestReport + Send + Sync> =
            Box::new(NullReport::new(self.config.clone()));
        Self {
            config: self.config.clone(),
            templates: self.templates.snapshot(),
            active_guard: None,
            null,
            display,
            is_repl: self.is_repl,
            should_exit: false,
            log_level_sink: None,
            notify_sink: None,
            prompter: None,
            missing_locks: Vec::new(),
            shuffle: self.shuffle,
            // Cancelling either side must be observable on both.
            cancel: self.cancel.clone(),
            http_client: Arc::clone(&self.http_client),
            openqa_transport: Arc::clone(&self.openqa_transport),
            job_groups: self.job_groups.clone(),
            composer: self.composer.clone(),
            log_archive: Arc::clone(&self.log_archive),
            op_lock_holders: self.op_lock_holders.clone(),
            load_publisher: None,
            #[cfg(test)]
            http_builds: Arc::clone(&self.http_builds),
            #[cfg(test)]
            openqa_builds: Arc::clone(&self.openqa_builds),
            #[cfg(test)]
            teregen_token_dir: Arc::clone(&self.teregen_token_dir),
            #[cfg(test)]
            mock_conns: self.mock_conns.clone(),
            #[cfg(test)]
            hold_assumed: self.hold_assumed,
        }
    }

    /// Makes a [`load_update`](Self::load_update) on this session hand the
    /// template it adds to `publisher` once it holds the entry, before any host
    /// connects, so a load on a fork lands on the canonical session. A refusal
    /// stops the load with [`LoadStopped::Closed`] before any host connects; a
    /// close the publisher reports after that makes the load release the
    /// hosts it attached, pool claims first, and stop the same way.
    pub fn set_load_publisher(&mut self, publisher: Arc<dyn LoadPublisher>) {
        self.load_publisher = Some(publisher);
    }

    /// Whether a load here lands on another session through a
    /// [`LoadPublisher`], as on a fork.
    #[must_use]
    pub(crate) fn loads_through_publisher(&self) -> bool {
        self.load_publisher.is_some()
    }

    /// Makes the loaded `rrid` active where a load would land it: here, or
    /// through the [`LoadPublisher`]. `false` when it is not loaded there or
    /// that session began to close.
    pub(crate) async fn reactivate(&mut self, rrid: &str) -> bool {
        if let Some(publisher) = self.load_publisher.clone() {
            return publisher.activate(rrid.to_owned()).await;
        }
        let active = self.templates.set_active(rrid);
        self.refresh_active_guard();
        active
    }

    /// Registers `entry`, a template a fork loaded, under `rrid` and makes it
    /// active. Refuses (`false`) when `rrid` is already loaded.
    pub fn adopt_template(&mut self, rrid: &str, entry: ReportEntry) -> bool {
        self.templates.adopt(rrid, entry) && self.templates.set_active(rrid)
    }

    /// The registry through which this session's targets see their siblings'
    /// operation locks.
    #[must_use]
    pub fn op_lock_holders(&self) -> &OpLockHolders {
        &self.op_lock_holders
    }

    /// Joins this session to a registry shared with other sessions, and pushes
    /// it onto the groups it already owns.
    ///
    /// An entry locked elsewhere is skipped; the next [`activate`](Self::activate)
    /// of it installs the registry.
    pub fn set_op_lock_holders(&mut self, holders: OpLockHolders) {
        self.null
            .base_mut()
            .targets
            .set_op_lock_holders(holders.clone());
        for rrid in self.templates.rrids() {
            let Some(entry) = self.templates.handle(&rrid) else {
                continue;
            };
            if let Ok(mut report) = entry.try_lock() {
                report
                    .base_mut()
                    .targets
                    .set_op_lock_holders(holders.clone());
            }
        }
        self.op_lock_holders = holders;
    }

    /// `true` once cancellation has been requested for this dispatch.
    ///
    /// The poll form, for a body checking at its own boundaries;
    /// [`check_cancelled`](Self::check_cancelled) is the `?`-friendly form and
    /// [`cancel_token`](Self::cancel_token) the awaitable one.
    #[must_use]
    pub fn cancel_requested(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Bail with [`CommandError::Cancelled`] if cancellation has been requested.
    ///
    /// # Errors
    ///
    /// [`CommandError::Cancelled`] once the token has been cancelled.
    pub fn check_cancelled(&self) -> Result<(), CommandError> {
        if self.cancel.is_cancelled() {
            return Err(CommandError::Cancelled(String::new()));
        }
        Ok(())
    }

    /// A clone of the session's cancellation token (clones share state), for
    /// `select!`-style bodies wanting `token.cancelled().await` as a branch.
    #[must_use]
    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// Install `token` as this session's cancellation token.
    ///
    /// The MCP job layer installs one token per background job, so `job_cancel`
    /// cancels exactly that job. It *replaces* rather than chains, so a caller
    /// whose session outlives the call must restore the prior token.
    pub fn set_cancel_token(&mut self, token: CancellationToken) {
        self.cancel = token;
    }

    /// The session-scoped outbound [`HttpClient`], built lazily and reused.
    ///
    /// The [`VerifyPolicy`] comes from `config.ssl_verify` and keys the cache, so
    /// a mid-session `config set ssl_verify` rebuilds. Later calls return a cheap
    /// clone sharing one `reqwest` connection pool.
    ///
    /// # Errors
    ///
    /// Propagates [`HttpError`] when the client cannot be built (e.g. an
    /// unreadable CA bundle).
    pub fn http_client(&self) -> Result<HttpClient, HttpError> {
        self.cached(&self.http_client, |policy| {
            let client = HttpClient::new(policy.clone())?;
            #[cfg(test)]
            self.http_builds
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(client)
        })
    }

    /// The cached value in `slot` when it was built under the current
    /// [`VerifyPolicy`], otherwise a fresh `build`. Keying on the policy turns a
    /// mid-session `config set ssl_verify` into a rebuild, never a stale hand-out.
    fn cached<T: Clone>(
        &self,
        slot: &Mutex<Option<(VerifyPolicy, T)>>,
        build: impl FnOnce(&VerifyPolicy) -> Result<T, HttpError>,
    ) -> Result<T, HttpError> {
        let policy = VerifyPolicy::from_config(&self.config.ssl_verify);
        let mut cache = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((cached_policy, value)) = cache.as_ref()
            && *cached_policy == policy
        {
            return Ok(value.clone());
        }
        let value = build(&policy)?;
        *cache = Some((policy, value.clone()));
        Ok(value)
    }

    /// The teregen token cache: the operator's data dir in production, a
    /// per-session temp dir under test.
    #[cfg(not(test))]
    pub(crate) fn teregen_token_store(&self) -> Option<TokenStore> {
        TokenStore::new()
    }

    /// The teregen token cache: the operator's data dir in production, a
    /// per-session temp dir under test.
    #[cfg(test)]
    pub(crate) fn teregen_token_store(&self) -> Option<TokenStore> {
        Some(TokenStore::at(
            self.teregen_token_dir.path().join("teregen-token.json"),
        ))
    }

    /// Test-only count of clients built by [`http_client`](Self::http_client).
    #[cfg(test)]
    pub(crate) fn http_builds(&self) -> usize {
        self.http_builds.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Test-only count of transports built by
    /// [`openqa_transport`](Self::openqa_transport).
    #[cfg(test)]
    fn openqa_builds(&self) -> usize {
        self.openqa_builds.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Registers a mock connection `host` dials instead of SSH (test seam for
    /// [`connect_and_add_hosts`](Self::connect_and_add_hosts) and its backup
    /// siblings).
    #[cfg(test)]
    pub(crate) fn inject_mock_connection(&mut self, host: &str, conn: MockConnection) {
        self.mock_conns.insert(host.to_owned(), conn);
    }

    /// The registered dial replacements, by host; always empty in production.
    #[cfg(test)]
    fn injected_connections(&self) -> std::collections::HashMap<String, Box<dyn Connection>> {
        self.mock_conns
            .iter()
            .map(|(h, c)| (h.clone(), Box::new(c.clone()) as Box<dyn Connection>))
            .collect()
    }

    /// The registered dial replacements, by host; always empty in production.
    #[cfg(not(test))]
    #[allow(clippy::unused_self)]
    fn injected_connections(&self) -> std::collections::HashMap<String, Box<dyn Connection>> {
        std::collections::HashMap::new()
    }

    /// The session's openQA job-group cache handle (see [`JobGroupsCache`]).
    pub(crate) fn job_groups_cache(&self) -> JobGroupsCache {
        self.job_groups.clone()
    }

    /// The session's indexed product-composer files.
    pub(crate) fn composer_cache(&self) -> crate::route::ComposerCache {
        self.composer.clone()
    }

    /// The session-scoped openQA transport, built lazily and reused.
    ///
    /// Caches by [`VerifyPolicy`] like [`http_client`](Self::http_client), but
    /// hands out a bare `reqwest::Client`: `ruoqa` re-signs and redirects every
    /// request itself, so the transport must not follow redirects or retry (see
    /// [`HttpClient::openqa_transport`]).
    ///
    /// # Errors
    ///
    /// Propagates [`HttpError`] when the transport cannot be built (e.g. an
    /// unreadable CA bundle).
    pub(crate) fn openqa_transport(&self) -> Result<reqwest::Client, HttpError> {
        self.cached(&self.openqa_transport, |policy| {
            let transport = HttpClient::openqa_transport(policy.clone())?;
            #[cfg(test)]
            self.openqa_builds
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(transport)
        })
    }

    /// Makes `rrid` the active template *and* installs its per-call active
    /// handle (`active_guard`).
    ///
    /// Any prior guard is dropped first, so re-activating the same entry never
    /// self-deadlocks. An empty `rrid` clears pointer and guard so `metadata()`
    /// falls back to the null object.
    ///
    /// `#[must_use]`: ignoring a lost race silently redirects the dispatch onto
    /// the sentinel; only [`Empty`](Activation::Empty) is a legitimate
    /// non-[`Active`](Activation::Active) outcome.
    #[must_use = "a non-Active activation leaves the dispatch on the null report"]
    pub fn activate(&mut self, rrid: &str) -> Activation {
        self.active_guard = None;
        self.null
            .base_mut()
            .targets
            .set_op_lock_holders(self.op_lock_holders.clone());
        // Hosts added with no template loaded live here.
        self.null
            .base_mut()
            .targets
            .set_cancel_token(self.cancel.clone());
        if rrid.is_empty() {
            self.templates.set_active_none();
            return Activation::Empty;
        }
        if !self.templates.set_active(rrid) {
            return Activation::NotLoaded;
        }
        self.active_guard = self
            .templates
            .active_handle()
            .and_then(|h| h.try_lock_owned().ok());
        // Every dispatch passes through here, so every command gets the
        // host-boundary seam, refreshed so a group never keeps a stale token.
        let cancel = self.cancel.clone();
        let holders = self.op_lock_holders.clone();
        if let Some(guard) = self.active_guard.as_mut() {
            let targets = &mut guard.base_mut().targets;
            targets.set_cancel_token(cancel);
            targets.set_op_lock_holders(holders);
        }
        if self.active_guard.is_some() {
            Activation::Active
        } else {
            Activation::Busy
        }
    }

    /// Drops the per-call active handle *without* changing the active pointer.
    ///
    /// Teardown/probe paths that lock entries directly would self-deadlock on an
    /// entry this session's guard still holds. Unlike `activate("")` the
    /// registry's active RRID is left intact.
    pub fn release_active_guard(&mut self) {
        self.active_guard = None;
    }

    /// Every host group this session owns, as independently-lockable teardown
    /// units: one per registry entry, plus the sentinel's group when it holds
    /// hosts.
    ///
    /// The single enumeration teardown walks (`quit`, `McpSession::close`, the
    /// MCP idle sweep). The registry alone is *not* the set of connected hosts:
    /// `add_host` with nothing loaded writes into the private sentinel. A
    /// non-empty sentinel group is **moved out** (swapped for a fresh
    /// [`NullReport`]) so it can outlive the caller's borrow and cannot be handed
    /// out twice. The per-call active handle is released first, since teardown
    /// locks *every* entry.
    ///
    /// # Warning
    ///
    /// Dropping the returned `Vec` instead of tearing down every unit strands the
    /// sentinel's hosts with their remote `/var/lock/mtui.lock` held.
    #[must_use]
    pub fn take_teardown_units(&mut self) -> Vec<ReportEntry> {
        self.take_named_teardown_units()
            .into_iter()
            .map(|(_, entry)| entry)
            .collect()
    }

    /// [`take_teardown_units`](Self::take_teardown_units), each unit paired
    /// with its RRID (`""` for the sentinel's group), so a caller can name a
    /// unit it never managed to lock.
    ///
    /// # Warning
    ///
    /// As [`take_teardown_units`](Self::take_teardown_units).
    #[must_use]
    pub fn take_named_teardown_units(&mut self) -> Vec<(String, ReportEntry)> {
        self.release_active_guard();
        // The sentinel goes first: under a shared deadline it is the only
        // unrecoverable unit.
        let mut units: Vec<(String, ReportEntry)> = Vec::new();
        if !self.null.base().targets.is_empty() {
            let stranded = std::mem::replace(
                &mut self.null,
                Box::new(NullReport::new(self.config.clone())),
            );
            units.push((
                String::new(),
                std::sync::Arc::new(tokio::sync::Mutex::new(stranded)),
            ));
        }
        units.extend(
            self.templates
                .rrids()
                .into_iter()
                .filter_map(|rrid| self.templates.handle(&rrid).map(|entry| (rrid, entry))),
        );
        units
    }

    /// Whether the null sentinel's host group currently holds any hosts.
    ///
    /// The sentinel is the only host set the registry walk
    /// ([`TemplateRegistry::rrids`]) cannot see; callers enumerating every group
    /// that could hold a lock (see
    /// [`take_teardown_units`](Self::take_teardown_units),
    /// [`unlock_null_group_held`](Self::unlock_null_group_held)) must include it.
    #[must_use]
    pub fn null_group_has_hosts(&self) -> bool {
        !self.null.base().targets.is_empty()
    }

    /// The null sentinel's host group, whatever active guard is installed —
    /// unlike [`targets`](Self::targets), which follows the active report.
    #[must_use]
    pub fn null_targets(&self) -> &HostsGroup {
        &self.null.base().targets
    }

    /// Releases the operation locks the null sentinel's own targets took.
    ///
    /// The mid-session analogue of [`take_teardown_units`](Self::take_teardown_units):
    /// the session continues, so this drives the sentinel's
    /// [`HostsGroup::unlock_held`] in place. That scopes to locks this group's own
    /// targets took, leaving a foreign or comment-marked hold untouched, and
    /// reports into `collected` the same way.
    ///
    /// The caller holds the session mutex across this call; the fan-out's
    /// per-host timeouts bound it.
    pub async fn unlock_null_group_held(
        &mut self,
        collected: &std::sync::Mutex<BTreeMap<String, Option<LockOutcome>>>,
    ) {
        self.null.base_mut().targets.unlock_held(collected).await;
    }

    /// Re-installs the active handle for the registry's current active pointer.
    ///
    /// Used after a registry mutation repoints `active` without going through
    /// [`activate`](Self::activate): drops any stale guard and locks the
    /// (possibly new) active entry.
    pub(crate) fn refresh_active_guard(&mut self) {
        self.active_guard = None;
        self.active_guard = self
            .templates
            .active_handle()
            .and_then(|h| h.try_lock_owned().ok());
    }

    /// Whether `rrid` is the active template *and* this session currently holds
    /// its per-call handle.
    ///
    /// Lets guard-unaware callers (the MCP `report_*` tools) choose between
    /// [`metadata`](Self::metadata) and locking the entry handle.
    #[must_use]
    pub fn active_report_is_guarded(&self, rrid: &str) -> bool {
        self.active_guard.is_some() && self.templates.active_rrid() == Some(rrid)
    }

    /// Reads `f` off the report under `rrid` for the fan-out probes: `absent`
    /// when it is not loaded, `None` when another holder has it. A contended
    /// entry must never read as absent, or a fan-out would skip a template racing
    /// another dispatch instead of refusing it.
    fn probe_report<R>(
        &self,
        rrid: &str,
        absent: R,
        f: impl FnOnce(&(dyn TestReport + Send + Sync)) -> R,
    ) -> Option<R> {
        match self.with_report(rrid, f) {
            Ok(v) => Some(v),
            Err(ReportAccess::NotLoaded) => Some(absent),
            Err(ReportAccess::Busy) => None,
        }
    }

    /// Whether the report loaded under `rrid` has no connected hosts, or `None`
    /// when the entry is held elsewhere.
    ///
    /// The active entry is read through this session's
    /// [`active_guard`](Self::active_guard); a foreign holder still yields `None`.
    #[must_use]
    pub(crate) fn is_hostless(&self, rrid: &str) -> Option<bool> {
        self.probe_report(rrid, true, |r| r.base().targets.is_empty())
    }

    /// Whether the report loaded under `rrid` holds uncommitted document edits,
    /// or `None` when the entry is held elsewhere (guard-aware, like
    /// [`is_hostless`](Self::is_hostless)).
    #[must_use]
    pub(crate) fn document_dirty(&self, rrid: &str) -> Option<bool> {
        self.probe_report(rrid, false, |r| r.base().document_dirty)
    }

    /// The path of the saved copy an earlier run left for the report loaded
    /// under `rrid`, while it is neither restored nor discarded: `Some(None)`
    /// when there is none, `None` when the entry is held elsewhere.
    #[must_use]
    pub(crate) fn pending_uncommitted(&self, rrid: &str) -> Option<Option<std::path::PathBuf>> {
        self.probe_report(rrid, None, |r| {
            r.base()
                .pending_uncommitted
                .as_ref()
                .map(|p| p.path.clone())
        })
    }

    /// Runs `f` on the report loaded under `rrid`.
    ///
    /// Guard-aware: the active entry is read through its held guard, any other
    /// through a `try_lock`.
    ///
    /// # Errors
    ///
    /// [`ReportAccess::NotLoaded`] when `rrid` is not loaded,
    /// [`ReportAccess::Busy`] when another holder has the entry.
    pub fn with_report<R>(
        &self,
        rrid: &str,
        f: impl FnOnce(&(dyn TestReport + Send + Sync)) -> R,
    ) -> Result<R, ReportAccess> {
        if self.active_report_is_guarded(rrid) {
            return Ok(f(self.metadata()));
        }
        let handle = self.templates.handle(rrid).ok_or(ReportAccess::NotLoaded)?;
        let report = handle.try_lock().map_err(|_| ReportAccess::Busy)?;
        Ok(f(&**report))
    }

    /// The mutable counterpart of [`with_report`](Self::with_report). A contended
    /// entry is [`ReportAccess::Busy`], never the null sentinel.
    pub fn with_report_mut<R>(
        &mut self,
        rrid: &str,
        f: impl FnOnce(&mut (dyn TestReport + Send + Sync)) -> R,
    ) -> Result<R, ReportAccess> {
        if self.active_report_is_guarded(rrid) {
            return Ok(f(self.metadata_mut()));
        }
        let handle = self.templates.handle(rrid).ok_or(ReportAccess::NotLoaded)?;
        let mut report = handle.try_lock().map_err(|_| ReportAccess::Busy)?;
        Ok(f(&mut **report))
    }

    /// Whether none of `named` belong to `rrid`'s host group, or `None` when the
    /// entry is held elsewhere (guard-aware, like
    /// [`is_hostless`](Self::is_hostless)).
    ///
    /// Live hosts only: commands reading detached logs consult
    /// [`detached_snapshot`](Self::detached_snapshot) through
    /// [`Command::includes_detached_hosts`](crate::Command::includes_detached_hosts).
    #[must_use]
    pub(crate) fn owns_none_of(&self, rrid: &str, named: &[String]) -> Option<bool> {
        self.probe_report(rrid, true, |r| {
            !named.iter().any(|h| r.base().targets.contains(h))
        })
    }

    /// Retained-log hosts per RRID in `rrids`, under a single lock.
    ///
    /// The fan-out driver's one-shot snapshot, taken before the template loop so
    /// a `-t` fan-out pays one lock, not one per host.
    #[must_use]
    pub(crate) fn detached_snapshot(&self, rrids: &[String]) -> BTreeMap<String, BTreeSet<String>> {
        let archive = self.archive();
        let mut snapshot: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (rrid, host) in archive.all_hosts() {
            if rrids.iter().any(|r| r == rrid) {
                snapshot
                    .entry(rrid.to_owned())
                    .or_default()
                    .insert(host.to_owned());
            }
        }
        snapshot
    }

    /// A `list_templates` row for `rrid`, or `None` if it is not loaded.
    ///
    /// Guard-aware, but a foreign holder yields [`TemplateRow::Busy`], not
    /// `None`, which would drop the template from the listing.
    #[must_use]
    pub(crate) fn template_row(&self, rrid: &str) -> Option<TemplateRow> {
        match self.with_report(rrid, |r| {
            TemplateRow::Read(r.base().targets.len(), r.base().workflow.as_str())
        }) {
            Ok(row) => Some(row),
            Err(ReportAccess::NotLoaded) => None,
            Err(ReportAccess::Busy) => Some(TemplateRow::Busy),
        }
    }

    /// The active report. Never `None`: falls back to the null object when
    /// nothing is loaded.
    #[must_use]
    pub fn metadata(&self) -> &(dyn TestReport + Send + Sync) {
        match &self.active_guard {
            Some(g) => &***g,
            None => &*self.null,
        }
    }

    /// The mutable counterpart of [`metadata`](Self::metadata). Never `None`.
    pub(crate) fn metadata_mut(&mut self) -> &mut (dyn TestReport + Send + Sync) {
        match &mut self.active_guard {
            Some(g) => (**g).as_mut(),
            None => self.null.as_mut(),
        }
    }

    /// Sets the active report's [`Workflow`] mode.
    ///
    /// Applies only while this session holds the active guard; otherwise a no-op
    /// returning `false`. That is wider than "no report loaded":
    /// [`release_active_guard`](Self::release_active_guard),
    /// [`take_teardown_units`](Self::take_teardown_units) and
    /// [`fork_for_call`](Self::fork_for_call) drop the guard with reports still
    /// registered, so a caller not behind `require_update` must honour the
    /// return value. Guardless, the write would land on the long-lived
    /// [`NullReport`] sentinel and outlive the load.
    pub(crate) fn set_workflow(&mut self, workflow: Workflow) -> bool {
        if self.active_guard.is_none() {
            tracing::debug!(
                ?workflow,
                "set_workflow with no active guard: ignoring, not mutating NullReport sentinel"
            );
            return false;
        }
        self.metadata_mut().base_mut().workflow = workflow;
        true
    }

    /// The active report's connected targets.
    #[must_use]
    pub fn targets(&self) -> &HostsGroup {
        &self.metadata().base().targets
    }

    /// The mutable counterpart of [`targets`](Self::targets).
    pub fn targets_mut(&mut self) -> &mut HostsGroup {
        &mut self.metadata_mut().base_mut().targets
    }

    /// Moves the active report's targets out, leaving an empty group in place.
    ///
    /// The report's `perform_*` methods take `&self` **and** `&mut HostsGroup`,
    /// which one `&mut Box<dyn TestReport>` cannot hand out at once;
    /// [`restore_targets`](Self::restore_targets) puts the group back.
    #[must_use]
    fn take_targets(&mut self) -> HostsGroup {
        let is_repl = self.is_repl;
        std::mem::replace(
            &mut self.metadata_mut().base_mut().targets,
            HostsGroup::new(Vec::new(), is_repl),
        )
    }

    /// Restores the active report's targets, undoing [`take_targets`](Self::take_targets).
    fn restore_targets(&mut self, targets: HostsGroup) {
        self.metadata_mut().base_mut().targets = targets;
    }

    /// Takes the active report's targets and splits them into the `-t` selection
    /// and the unselected remainder.
    ///
    /// A `Target` owns its connection, so a child group cannot borrow into the
    /// parent's; the returned [`SplitTargets`] merges both halves back when it
    /// drops.
    ///
    /// `hosts` is the parsed `-t` value: `None` (also `-t all`) selects every
    /// enabled host; `Some` names exactly those. `enabled` gates selection as for
    /// [`HostsGroup::select_split`](mtui_hosts::HostsGroup::select_split): a
    /// named-but-disabled host lands in the remainder, never dropped.
    ///
    /// # Errors
    ///
    /// [`mtui_hosts::HostError::NotConnected`] when a named `-t` host is not a
    /// member of the active report's group, which then stays as it was.
    pub(crate) fn split_targets(
        &mut self,
        hosts: Option<&[String]>,
        enabled: bool,
    ) -> mtui_hosts::Result<SplitTargets<'_>> {
        // `select_split` consumes the group, so a refusal there would drop every host.
        if let Some(host) = hosts
            .into_iter()
            .flatten()
            .find(|host| !self.targets().contains(host))
        {
            return Err(mtui_hosts::HostError::NotConnected { host: host.clone() });
        }
        let (selected, remainder) = self.take_targets().select_split(hosts, enabled)?;
        Ok(SplitTargets {
            session: self,
            selected,
            remainder,
        })
    }

    /// Names of removed hosts with a retained log under `rrid`, sorted.
    #[must_use]
    pub(crate) fn detached_hosts(&self, rrid: &str) -> Vec<String> {
        self.archive()
            .hosts(rrid)
            .map(|(_, h)| h.to_owned())
            .collect()
    }

    /// The retained log of removed host `host` under `rrid`, windowed to
    /// `[start, end)` with the pre-window total, so `--limit 0` clones no
    /// entries. An inverted window reads as empty.
    #[must_use]
    pub(crate) fn detached_window(
        &self,
        rrid: &str,
        host: &str,
        start: usize,
        end: usize,
    ) -> Option<(usize, Vec<LogEntry>)> {
        let log = self.detached_log(rrid, host)?;
        let total = log.len();
        let end = end.min(total);
        let start = start.min(total).min(end);
        let entries = log[start..end].to_vec();
        Some((total, entries))
    }

    /// The newest kept log of `host` under `rrid`.
    #[must_use]
    pub(crate) fn detached_log(&self, rrid: &str, host: &str) -> Option<Arc<HostLog>> {
        self.archive().newest(rrid, host)
    }

    /// Every kept log of `host` under `rrid`, newest first.
    #[must_use]
    pub(crate) fn kept_logs(&self, rrid: &str, host: &str) -> Vec<Arc<HostLog>> {
        self.archive().generations(rrid, host)
    }

    /// Loads a template into the registry and, when requested, connects its
    /// reference hosts.
    ///
    /// 1. [`make_testreport`] loads the report from its teregen document (or
    ///    returns a null report on failure, which [`TemplateRegistry::add`]
    ///    ignores).
    /// 2. The report is registered and, with a real RRID, made active;
    ///    re-loading an RRID replaces its stored report, siblings untouched.
    /// 3. If it asked for autoconnect
    ///    ([`TestReportBase::autoconnect_pending`](mtui_testreport::TestReportBase::autoconnect_pending)),
    ///    its reference hosts are connected here, so `mtui-testreport` never
    ///    depends on `mtui-hosts`/`mtui-datasources`. An unreachable host is
    ///    logged and skipped, never aborting the load.
    ///
    /// Returns the loaded report's RRID, empty when the load failed and the null
    /// report was substituted.
    ///
    /// `force_continue` is forwarded as [`make_testreport`]'s
    /// [`LoadContext::force_continue`]: the non-interactive escape hatch for a
    /// stale template hash.
    ///
    /// # Errors
    ///
    /// [`LoadStopped`]: the session's cancel token stopped the load while it
    /// waited for TeReGen, or the loaded copy it would replace stayed held by
    /// another call; either way the registry is untouched. A cancel during the
    /// autoconnect is [`LoadStopped::Connecting`], with the report loaded.
    pub async fn load_update(
        &mut self,
        update: &UpdateID,
        autoconnect: bool,
        kind: UpdateKind,
        force_continue: bool,
    ) -> Result<String, LoadStopped> {
        Ok(self
            .load_update_reported(update, autoconnect, kind, force_continue)
            .await?
            .0)
    }

    /// [`load_update`](Self::load_update) that also returns *why* a load failed.
    ///
    /// Returns `(rrid, load_error)`: on failure an empty RRID plus the
    /// diagnostic [`make_testreport`] stashed on the substituted null report.
    /// A stopped load is the `Err`, as in [`load_update`](Self::load_update).
    pub(crate) async fn load_update_reported(
        &mut self,
        update: &UpdateID,
        autoconnect: bool,
        kind: UpdateKind,
        force_continue: bool,
    ) -> Result<(String, Option<String>), LoadStopped> {
        let report = make_testreport(
            update,
            self.config.clone(),
            kind,
            autoconnect,
            LoadContext {
                is_repl: self.is_repl,
                prompter: self.prompter.as_ref(),
                force_continue,
                cancel: self.cancel_token(),
                http: self.http_client().ok(),
            },
        )
        .await?;
        let rrid = report.id();
        let pending = report.base().autoconnect_pending;
        let load_error = if rrid.is_empty() {
            report.base().load_error.clone()
        } else {
            None
        };

        // The replaced report's hosts drop with it: write what they ran, and
        // hold on to it for memory to keep what the file may lack.
        let mut replaced = Vec::new();
        if !rrid.is_empty()
            && self.templates.contains(&rrid)
            && self.config.command_log_dir.is_some()
        {
            self.unsaved_logs(&rrid).write().await;
            replaced = self
                .with_report(&rrid, |old| {
                    crate::protocol_store::live_logs(&old.base().targets)
                })
                .unwrap_or_default();
        }
        // `add_or_replace` locks the old entry, which would self-deadlock against
        // a guard still held here (e.g. `regenerate`). Re-installed below, or on
        // a refusal by the dispatch driver once the command returns.
        self.active_guard = None;

        let Ok(removed) = self.templates.add_or_replace(report).await else {
            // The loaded copy is still held elsewhere: keep it, untouched.
            return Err(LoadStopped::Busy(rrid));
        };
        for (host, err) in &removed.failed {
            tracing::warn!("failed to disconnect from {host} while reloading: {err}");
        }
        for host in &removed.stragglers {
            tracing::warn!("still disconnecting from {host} while reloading");
        }
        for line in crate::commands::support::leftover_notices(&removed.leftovers) {
            self.display.println(&line);
        }
        if !rrid.is_empty() {
            // A reload starts a fresh generation; the earlier ones are read
            // back, and an unreadable file leaves memory as it is.
            self.keep_logs(&rrid, replaced);
            self.close_command_logs(&rrid);
            let dir = self.config.command_log_dir.clone();
            if let Some(kept) = crate::protocol_store::read_kept(dir, &rrid).await {
                self.install_kept_logs(&rrid, kept);
            }
            self.templates.set_active(&rrid);
        }
        // Restores the guard released above, onto the new template or (on a
        // failed load) the prior active.
        self.refresh_active_guard();
        if !rrid.is_empty()
            && let Some(publish) = self.load_publisher.clone()
            && let Some(entry) = self.templates.handle(&rrid)
            && !publish.publish(rrid.clone(), entry).await
        {
            return Err(LoadStopped::Closed(rrid));
        }

        // A PI under `[lock] pi_autolock` is locked for the life of the report;
        // `lock_connected_target` locks each host as it arrives, so seeding the
        // comment before any host connects is all that is needed.
        if self.config.lock_pi_autolock
            && let Some(loaded_rrid) = self.metadata().rrid()
            && loaded_rrid.kind == mtui_types::RequestKind::Pi
        {
            let comment = format!("testing of {loaded_rrid}");
            self.metadata_mut().base_mut().lock_comment = comment;
        }

        let mut stopped = false;
        if pending && !rrid.is_empty() {
            stopped = self.autoconnect_active(&rrid).await;
        }
        // A close that began after the publish may have swept this entry, or
        // given up on it, before these hosts connected: release them as it does.
        if !rrid.is_empty() && self.load_publisher.as_ref().is_some_and(|p| p.closed()) {
            let report = self.metadata_mut();
            report.release_pool_claims(HOST_CLOSE_TIMEOUT).await;
            let close = report.base_mut().targets.close(None);
            if tokio::time::timeout(HOST_CLOSE_TIMEOUT, close)
                .await
                .is_err()
            {
                warn!("still disconnecting the hosts of {rrid} while closing");
            }
            return Err(LoadStopped::Closed(rrid));
        }
        if stopped {
            return Err(LoadStopped::Connecting(rrid));
        }
        Ok((rrid, load_error))
    }

    /// Connects the active report's reference hosts (the deferred half of
    /// [`load_update`](Self::load_update)).
    ///
    /// Draws one host per matching testplatform slot, then connects a [`Target`]
    /// for each, stamping the report's RRID as the pool-claim owner. Previous
    /// installation checks select no host. Returns whether the cancel token left
    /// a host out.
    async fn autoconnect_active(&mut self, rrid: &str) -> bool {
        let scope = ClaimScope::new(self);
        scope.session.autoconnect_in_scope(rrid).await
    }

    /// [`autoconnect_active`](Self::autoconnect_active) inside its [`ClaimScope`].
    async fn autoconnect_in_scope(&mut self, rrid: &str) -> bool {
        // Snapshot synchronously: a `Session` borrow held across the await
        // would make this future non-`Send`.
        let config = self.config.clone();
        let shuffle = self.shuffle;
        let (already, testplatforms, arbiter, owner) = {
            let base = self.metadata().base();
            (
                base.targets.names(),
                base.testplatforms.clone(),
                base.arbiter,
                base.owner.clone(),
            )
        };

        // Testplatform hosts go through pool selection (one host per slot).
        let (wanted, undrawn) = self
            .resolve_and_record_pool(&config, testplatforms, arbiter, owner, shuffle)
            .await;
        let wanted: Vec<String> = wanted
            .into_iter()
            .filter(|h| !already.contains(h))
            .collect();
        let pool_primaries: std::collections::HashSet<String> = wanted.iter().cloned().collect();

        let (unserved, failures) = self
            .connect_and_add_hosts(wanted, rrid, &pool_primaries)
            .await;
        // `load_template` prints no unserved-slot lines; name a refusal here.
        self.show_refused(&failures, &unserved);
        left_by_cancel(&failures, undrawn.iter().chain(&unserved))
    }

    /// Prints `skipped <host>: <reason>` for each host attach refused.
    fn show_refused(&mut self, failures: &[(String, HostFailure)], unserved: &[Unserved]) {
        for (host, failure) in refused_hosts(failures, unserved) {
            self.display.println(
                &self
                    .display
                    .yellow(&format!("skipped {host}: {}", failure.render())),
            );
        }
    }

    /// Builds a live [`Target`] for each host in `hosts`, connects it, and adds
    /// the ones that connect to the active report's group; connect failures are
    /// logged and skipped so one bad host never aborts the batch.
    ///
    /// The shared connect loop behind
    /// [`autoconnect_active`](Self::autoconnect_active) and `add_host`. Each
    /// target is stamped with `rrid` as its pool-claim owner.
    ///
    /// A freshly connected host is autolocked with the active report's
    /// `lock_comment` when a PI assignment is in progress. A pool draw already
    /// locked by another owner was refused before that; any other host is attached
    /// under such a lock, or when the autolock failed, and either prints one line.
    /// It is also checked
    /// for product drift against its `refhosts.yml` row
    /// ([`verify_target_products`](Self::verify_target_products)); drift is
    /// recorded in `product_warnings` and never drops the host.
    ///
    /// Returns the slots the backup step tried and could not serve, plus one
    /// `(host, reason)` per attempted host that never attached.
    ///
    /// Each host joins the group as soon as it is done, so a dropped call
    /// leaves the ones that connected attached. Once the cancel token fires,
    /// every host still connecting ends as [`HostFailure::Cancelled`].
    async fn connect_and_add_hosts(
        &mut self,
        hosts: Vec<String>,
        rrid: &str,
        pool_primaries: &std::collections::HashSet<String>,
    ) -> (Vec<Unserved>, Vec<(String, HostFailure)>) {
        let config = self.config.clone();
        let attached_before: std::collections::HashSet<String> =
            self.targets().names().into_iter().collect();
        // Everything below is snapshotted before the connect loop so no borrow
        // is held across the `.await` (the future must stay `Send`).
        let lock_comment = self.metadata().base().lock_comment.clone();
        let package_meta = PackageMeta::of(self.metadata().base());
        // `None` (headless) leaves the timeout an immediate abort.
        let timeout_prompt = self.prompter.as_ref().map(Prompter::as_timeout_prompt);
        let prompter = self.prompter.clone();
        let holders = self.op_lock_holders.clone();
        let injected = self.injected_connections();
        // A host the update workflow cannot drive is refused only while an
        // update is loaded.
        let require_command_set = !self.metadata().id().is_empty();
        let cancel = self.cancel_token();
        let http = self.http_client().ok();
        // One inventory for the batch; `None` disables the drift check.
        let store = tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            store = Self::build_refhosts_store(&config, http) => store,
        };
        self.release_unattached().await;
        let kept = self.metadata().base().unattached.clone();
        // Whether a host takes the remote pool lock or the normal autolock.
        let pool_claims = self.metadata().base().pool_claims.clone();
        let store_ref = store.as_ref();
        let package_meta = &package_meta;
        let timeout_prompt = &timeout_prompt;
        let lock_comment = &lock_comment;
        let config_ref = &config;
        let pool_claims_ref = &pool_claims;
        let holders_ref = &holders;
        let injected_ref = &injected;
        let (cancel, kept) = (&cancel, &kept);
        let connect_futs = hosts.iter().map(|host| {
            Self::connect_one(
                config_ref,
                host.clone(),
                rrid,
                timeout_prompt,
                lock_comment,
                package_meta,
                store_ref,
                pool_claims_ref.contains(host),
                pool_claims_ref.contains(host) && pool_primaries.contains(host),
                require_command_set,
                holders_ref,
                cancel,
                kept,
                injected_ref.get(host).map(|c| c.clone_box()),
            )
        });
        let bound = (config.max_parallel as usize).max(1);
        let connect_futs: Vec<_> = connect_futs.collect();

        let targets = self.targets_mut();
        // A group built by a later `load_update` would start without a prompter.
        if let Some(prompter) = prompter {
            targets.set_prompter(prompter);
        }
        targets.set_op_lock_holders(holders.clone());
        let base = self.metadata_mut().base_mut();
        let connected = Self::connect_bounded(connect_futs, bound, |result| {
            result.map(|(target, drift_entry)| {
                base.targets.add(target);
                record_drift(base, &drift_entry);
                drift_entry
            })
        })
        .await;

        let mut drift: Vec<(String, Option<Vec<String>>)> = Vec::new();
        let mut failures: std::collections::HashMap<String, HostFailure> =
            std::collections::HashMap::new();
        for result in connected {
            match result {
                Ok(drift_entry) => {
                    self.show_missing_lock(&drift_entry.0);
                    drift.push(drift_entry);
                }
                Err((host, failure)) => {
                    failures.insert(host, failure);
                }
            }
        }

        let (backup_drift, unserved, refused_backups) = self
            .connect_pool_backups(
                &config,
                rrid,
                &hosts,
                failures.clone(),
                timeout_prompt.clone(),
                pool_primaries,
                &injected,
                require_command_set,
                HostArbiter::try_acquire,
            )
            .await;
        drift.extend(backup_drift);

        self.apply_product_warnings(drift);
        let notices: Vec<String> = self
            .targets()
            .names()
            .into_iter()
            .filter(|host| !attached_before.contains(host))
            .filter_map(|host| {
                let target = self.targets().get(&host)?;
                Some(crate::commands::support::earlier_update_notices(
                    &host,
                    target.earlier_updates(),
                    rrid,
                    target.earlier_claim(),
                ))
            })
            .flatten()
            .collect();
        for line in notices {
            self.display.println(&self.display.yellow(&line));
        }
        // Failures for hosts that never attached (a backup sibling may have
        // served the slot instead), plus refused backup siblings.
        let attached: std::collections::HashSet<String> =
            self.targets().names().into_iter().collect();
        let mut connect_failures: Vec<(String, HostFailure)> = failures
            .into_iter()
            .filter(|(host, _)| !attached.contains(host))
            .chain(refused_backups)
            .collect();
        connect_failures.sort_by(|a, b| a.0.cmp(&b.0));
        // A refused host's drift is shown, not recorded.
        for (host, failure) in refused_hosts(&connect_failures, &unserved) {
            if let HostFailure::Unusable {
                drift: Some(lines), ..
            } = failure
            {
                self.show_product_drift(host, lines);
            }
        }
        (unserved, connect_failures)
    }

    /// Releases what earlier attaches left on hosts that never joined the group,
    /// each within [`UNATTACHED_BUDGET`]; a host that does not answer stays listed,
    /// as does one another session holds, less the operation lock.
    async fn release_unattached(&mut self) {
        let base = self.metadata().base();
        let mut left: Vec<Attaching> = base
            .take_unattached()
            .into_iter()
            .map(|host| Attaching::resume(host, &base.unattached))
            .collect();
        let budget = UNATTACHED_BUDGET.min(Duration::from_secs(self.config.connect_timeout));
        let releases = left
            .iter_mut()
            .map(|host| tokio::time::timeout(budget, host.release()));
        let contested = base.unlock_contested(budget);
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => {}
            _ = futures::future::join(futures::future::join_all(releases), contested) => {}
        }
    }

    /// Drives `futs` with at most `bound` in flight (the `[connection]
    /// max_parallel` cap), refilling a slot as soon as any finishes. Each output
    /// goes through `landed` the moment it is there; the results come back in
    /// input order, since callers fold them order-sensitively.
    ///
    /// Takes a `Vec`: a lazy borrowing iterator in this future defeats the `Send`
    /// check of `Command::call`.
    async fn connect_bounded<F: Future, R>(
        futs: Vec<F>,
        bound: usize,
        mut landed: impl FnMut(F::Output) -> R,
    ) -> Vec<R> {
        use futures::StreamExt;

        let mut indexed: Vec<_> = futures::stream::iter(futs)
            .enumerate()
            .map(|(idx, fut)| async move { (idx, fut.await) })
            .buffer_unordered(bound.max(1))
            .map(|(idx, out)| (idx, landed(out)))
            .collect()
            .await;
        indexed.sort_unstable_by_key(|(idx, _)| *idx);
        indexed.into_iter().map(|(_, out)| out).collect()
    }

    /// Takes the pool claim and/or operation lock on an already-connected
    /// `target`. Fails when a pool claim was required but lost the remote race,
    /// meaning the caller should drop the host. Returns why the operation lock is
    /// missing, as [`autolock_target`](Self::autolock_target).
    ///
    /// The two branches are sequential, not exclusive: a non-empty `lock_comment`
    /// (a loaded Product Increment) takes the operation lock regardless of
    /// `is_pool_claim`, so a pool-selected host is PI-locked too.
    async fn lock_connected_target(
        target: &mut Target,
        host: &str,
        rrid: &str,
        lock_comment: &str,
        is_pool_claim: bool,
    ) -> Result<Option<String>, HostFailure> {
        if is_pool_claim {
            // Losing the remote race drops the host so a sibling can be tried
            // (`connect_pool_backups` releases the in-process claim).
            let comment = format!("mtui pool {rrid} [{rrid}]");
            match target.pool_claim(&comment).await {
                Ok(true) => {}
                Ok(false) => {
                    warn!(host = %host, "claimed in-process but busy remotely; skipping");
                    return Err(HostFailure::ClaimedBy(
                        target
                            .pool_claim_rrid()
                            .await
                            .ok()
                            .flatten()
                            .filter(|s| !s.is_empty()),
                    ));
                }
                Err(mut e) => {
                    warn!(host = %host, error = %e, "pool claim failed remotely; skipping");
                    let left = match &mut e {
                        HostError::CreatedNotWritten { left, .. } => std::mem::take(left),
                        _ => String::new(),
                    };
                    return Err(HostFailure::ClaimFailed {
                        error: one_line(&e.to_string(), None),
                        left: one_line(&left, None),
                    });
                }
            }
        }
        Ok(Self::autolock_target(target, lock_comment).await)
    }

    /// Connects a single host, autolocks + package-seeds + drift-verifies it,
    /// and returns the live [`Target`] plus its drift entry, or the host with
    /// the reason it was dropped.
    ///
    /// Shared by the concurrent initial batch and the sequential backup fallback
    /// ([`connect_pool_backups`](Self::connect_pool_backups)); all inputs are
    /// plain data so the future stays `Send`. A `from_pool` host is refused under
    /// another owner's live operation lock.
    ///
    /// `cancel` ends it as [`HostFailure::Cancelled`], except during the lock
    /// step, `[lock] wait` included: cutting a write could leave an unreadable
    /// lockfile. Locks already taken are released; a host that keeps one, or is
    /// dropped with one, goes to `kept`.
    #[allow(clippy::too_many_arguments)]
    async fn connect_one(
        config: &Config,
        host: String,
        rrid: &str,
        timeout_prompt: &Option<mtui_hosts::TimeoutPrompt>,
        lock_comment: &str,
        package_meta: &PackageMeta,
        store: Option<&Refhosts>,
        is_pool_claim: bool,
        from_pool: bool,
        require_command_set: bool,
        holders: &OpLockHolders,
        cancel: &CancellationToken,
        kept: &UnattachedHosts,
        injected: Option<Box<dyn Connection>>,
    ) -> Result<Attached, (String, HostFailure)> {
        // Test seam: a registered mock skips the SSH dial.
        let mut target = if let Some(conn) = injected {
            Target::with_connection_and_config(config, host.clone(), TargetState::Enabled, conn)
        } else {
            #[cfg(test)]
            assert!(
                host.ends_with(".invalid") || host.starts_with("127.0.0.1:"),
                "test dialled real host {host}: inject a mock or use a .invalid name"
            );
            Target::new(config, host.clone(), TargetState::Enabled)
        };
        target.set_rrid(rrid.to_owned());
        target.set_op_lock_holders(holders.clone());
        // Before connecting: `Target::connect` applies it to the transport.
        if let Some(tp) = timeout_prompt.as_ref() {
            target.set_timeout_prompt(tp.clone());
        }
        let mut attaching = Attaching::new(target, is_pool_claim, kept);
        let dial = Self::dial_one(
            attaching.target(),
            &host,
            store,
            from_pool,
            require_command_set,
            kept,
        );
        let dialled = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(HostFailure::Cancelled),
            dialled = dial => dialled,
        };
        if let Err(failure) = dialled {
            return Err((host, failure));
        }
        let took_over = attaching.take_over();
        if is_pool_claim || !lock_comment.is_empty() {
            attaching.arm();
        }
        let locked = Self::lock_connected_target(
            attaching.target(),
            &host,
            rrid,
            lock_comment,
            is_pool_claim,
        )
        .await;
        let unlocked = match locked {
            Ok(unlocked) => unlocked,
            Err(mut failure) => {
                if let HostFailure::ClaimFailed { left, .. } = &mut failure {
                    // It may have been written all the same.
                    let release = tokio::time::timeout(UNATTACHED_BUDGET, attaching.release());
                    if let Ok(true) = release.await {
                        left.clear();
                    }
                } else if !took_over {
                    attaching.disarm();
                }
                return Err((host, failure));
            }
        };
        let target = attaching.target();
        let read = async {
            target.record_package_baseline().await;
            package_meta.reseed(target);
            target.query_versions().await;
        };
        let done = tokio::select! {
            biased;
            () = cancel.cancelled() => false,
            () = read => true,
        };
        if !done {
            let _ = tokio::time::timeout(UNATTACHED_BUDGET, attaching.release()).await;
            return Err((host, HostFailure::Cancelled));
        }
        let mut target = attaching.attached();
        target.set_missing_lock(unlocked.map(|why| one_line(&why, Some(MESSAGE_LIMIT))));
        let drift = Self::verify_target_products(store, &target);
        Ok((target, (host, drift)))
    }

    /// The part of [`connect_one`](Self::connect_one) that writes nothing on the
    /// host: connects `target` and tells why it cannot be attached.
    async fn dial_one(
        target: &mut Target,
        host: &str,
        store: Option<&Refhosts>,
        from_pool: bool,
        require_command_set: bool,
        kept: &UnattachedHosts,
    ) -> Result<(), HostFailure> {
        match target.connect().await {
            Ok(()) => {}
            Err(HostError::ProductsUnreadable(e)) => {
                let error = one_line(&e.to_string(), Some(MESSAGE_LIMIT));
                warn!(host = %host, "products unreadable, skipping: {error}");
                return Err(HostFailure::ProductsUnreadable(error));
            }
            Err(e) => {
                warn!(host = %host, "connect failed, skipping: {e}");
                return Err(HostFailure::Unreachable);
            }
        }
        // Before any claim or lock is written, so a pool slot can still
        // reach a sibling.
        if require_command_set
            && let Some(gap) = mtui_testreport::reports::missing_command_set(target)
        {
            warn!(host = %host, %gap, "skipping host");
            let drift = Self::verify_target_products(store, target);
            return Err(HostFailure::Unusable { gap, drift });
        }
        // A pool draw has siblings; a named host is attached regardless.
        if from_pool {
            match target.foreign_operation_lock().await {
                Ok(None) => {}
                // This report's own, which the attach takes over.
                Ok(Some(owner)) if owner.sibling.is_some() && kept.holds_operation_lock(host) => {}
                Ok(Some(owner)) => {
                    warn!(host = %host, by = %shown_lock_user(&owner.by), since = %owner.since, "operation lock held elsewhere; skipping");
                    return Err(HostFailure::OperationLocked {
                        by: owner.by,
                        since: owner.since,
                    });
                }
                Err(e) => {
                    warn!(host = %host, error = %e, "operation lock unreadable; keeping host");
                }
            }
        }
        // Before this session's own claim can take or reap the one it reads.
        target.read_earlier_updates().await;
        Ok(())
    }

    /// Retries failed pool slots against their remaining free candidates.
    ///
    /// Only a slot whose pool-claimed primary failed to connect in *this* call
    /// (`attempted_initial` ∩ `pool_claims`) and that has no candidate attached
    /// is retried: drop the dead claim(s), then match the retried slots jointly
    /// to their free siblings ([`match_slots`]), connecting one matched sibling
    /// at a time and re-matching after each, until every slot is served or out
    /// of free siblings; a slot left without one waits (`acquire_any`) for a
    /// busy sibling. A slot with any attached host is served, and a slot nobody
    /// claimed in this call is left alone. A candidate
    /// [`pool_slots`](mtui_testreport::TestReportBase::pool_slots) records for
    /// another slot counts for that slot only. Any host that connects joins the
    /// active group and returns its drift entry. A no-op when pool selection is
    /// inactive or no slots are recorded; a connect failure releases the
    /// in-process claim and moves on.
    ///
    /// The whole phase shares one wall-clock budget (`4 * connect_timeout`), not
    /// a per-slot one, which would multiply by slot count and siblings. Once
    /// spent, remaining slots and siblings are abandoned with a `warn!`.
    ///
    /// `primary_failures` carries why each of `attempted_initial` was dropped.
    /// Every retried slot that ends without a host is returned as [`Unserved`],
    /// and every sibling attach refused ([`HostFailure::is_refusal`]) is returned
    /// with its reason. `injected` and `require_command_set` are as for
    /// [`connect_one`](Self::connect_one). Each matched free sibling is claimed
    /// through `claim`.
    #[allow(clippy::too_many_arguments)]
    async fn connect_pool_backups(
        &mut self,
        config: &Config,
        rrid: &str,
        attempted_initial: &[String],
        primary_failures: std::collections::HashMap<String, HostFailure>,
        timeout_prompt: Option<mtui_hosts::TimeoutPrompt>,
        pool_primaries: &std::collections::HashSet<String>,
        injected: &std::collections::HashMap<String, Box<dyn Connection>>,
        require_command_set: bool,
        claim: ClaimFn,
    ) -> (
        Vec<(String, Option<Vec<String>>)>,
        Vec<Unserved>,
        Vec<(String, HostFailure)>,
    ) {
        let (arbiter, owner, slot_candidates, slot_of, lock_comment, package_meta) = {
            let base = self.metadata().base();
            (
                base.arbiter,
                base.owner.clone(),
                base.slot_candidates.clone(),
                base.pool_slots.clone(),
                base.lock_comment.clone(),
                PackageMeta::of(base),
            )
        };
        let (Some(arbiter), Some(owner)) = (arbiter, owner) else {
            return (Vec::new(), Vec::new(), Vec::new());
        };
        if slot_candidates.is_empty() {
            return (Vec::new(), Vec::new(), Vec::new());
        }
        let cancel = self.cancel_token();
        let http = self.http_client().ok();
        let store = tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            store = Self::build_refhosts_store(config, http) => store,
        };
        let holders = self.op_lock_holders.clone();
        let kept = self.metadata().base().unattached.clone();

        let (wait, poll) = lock_wait_secs(config);

        let attached: std::collections::HashSet<String> =
            self.targets().names().into_iter().collect();
        // Pool-claimed primaries this call tried and lost: only the pool
        // selection's, never a claim taken outside it (a named host claims too).
        // `slot_candidates` is cumulative history, so the caller threads the set.
        let failed: std::collections::HashSet<String> = {
            let claims = &self.metadata().base().pool_claims;
            attempted_initial
                .iter()
                .filter(|h| {
                    claims.contains(*h) && !attached.contains(*h) && pool_primaries.contains(*h)
                })
                .cloned()
                .collect()
        };
        // A dead claim must not outlive this call: a held host is skipped by
        // every later pool selection.
        {
            let base = self.metadata_mut().base_mut();
            for h in &failed {
                base.pool_claims.remove(h);
                base.pool_slots.remove(h);
                arbiter.release(h, &owner);
            }
        }
        let mut attempted: std::collections::HashSet<String> =
            attempted_initial.iter().cloned().collect();
        let mut new_drift: Vec<(String, Option<Vec<String>>)> = Vec::new();
        let mut unserved: Vec<Unserved> = Vec::new();
        let mut refused: Vec<(String, HostFailure)> = Vec::new();

        // Bounds the phase regardless of report size; a late slot may starve.
        let started = Instant::now();
        let budget = Duration::from_secs(4 * config.connect_timeout);

        let mut slots: Vec<_> = slot_candidates.into_iter().collect();
        slots.sort();
        let mut retried = Vec::new();
        for (slot, candidates) in slots {
            // A candidate drawn for another slot neither serves nor fails this one.
            let own: Vec<&String> = candidates
                .iter()
                .filter(|c| slot_of.get(*c).is_none_or(|s| *s == slot))
                .collect();
            if own.iter().any(|c| attached.contains(*c)) || !own.iter().any(|c| failed.contains(*c))
            {
                continue;
            }
            let slot_failures: Vec<(String, HostFailure)> = candidates
                .iter()
                .filter_map(|c| primary_failures.get(c).map(|f| (c.clone(), f.clone())))
                .collect();
            retried.push((slot, candidates, slot_failures));
        }
        // `None` while a slot is still retried, then whether it was served.
        let mut outcome: Vec<Option<bool>> = vec![None; retried.len()];
        let mut lost: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut budget_spent = false;
        while outcome.contains(&None) {
            if cancel.is_cancelled() {
                break;
            }
            if started.elapsed() >= budget {
                budget_spent = true;
                break;
            }
            // Jointly, so no slot takes the only free sibling another slot has.
            let free: Vec<Vec<&String>> = retried
                .iter()
                .zip(&outcome)
                .map(|((slot, candidates, _), decided)| {
                    candidates
                        .iter()
                        .filter(|c| {
                            decided.is_none()
                                && slot_of.get(*c).is_none_or(|s| s == slot)
                                && !attempted.contains(*c)
                                && !lost.contains(*c)
                                && arbiter.owner_of(c).is_none_or(|o| o == owner)
                        })
                        .collect()
                })
                .collect();
            let matched = match_slots(&free, |_, _| false)
                .into_iter()
                .enumerate()
                .find_map(|(i, host)| host.map(|h| (i, h.clone())));
            let (i, chosen) = if let Some((i, host)) = matched {
                if !claim(arbiter, &host, &owner) {
                    lost.insert(host);
                    continue;
                }
                (i, host)
            } else {
                // No free sibling is left: wait for a busy one, a slot at a time.
                let Some(i) = outcome.iter().position(Option::is_none) else {
                    break;
                };
                let (slot, candidates, slot_failures) = &mut retried[i];
                let remaining: Vec<String> = candidates
                    .iter()
                    .filter(|c| {
                        slot_of.get(*c).is_none_or(|s| s == slot) && !attempted.contains(*c)
                    })
                    .cloned()
                    .collect();
                let drawn = tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    drawn = arbiter.acquire_any(&remaining, &owner, wait, poll) => drawn,
                };
                let Some(host) = drawn else {
                    for c in &remaining {
                        let by = arbiter.owner_of(c).map(|o| holder_name(Some(&owner), o));
                        slot_failures.push((c.clone(), HostFailure::HeldHere(by)));
                    }
                    outcome[i] = Some(false);
                    continue;
                };
                (i, host)
            };
            let slot = retried[i].0.clone();
            attempted.insert(chosen.clone());
            self.metadata_mut()
                .base_mut()
                .pool_claims
                .insert(chosen.clone());
            info!(host = %chosen, slot = %slot, "trying backup refhost for slot");
            match Self::connect_one(
                config,
                chosen.clone(),
                rrid,
                &timeout_prompt,
                &lock_comment,
                &package_meta,
                store.as_ref(),
                true, // backup hosts are always pool claims
                true, // and pool draws
                require_command_set,
                &holders,
                &cancel,
                &kept,
                injected.get(&chosen).map(|c| c.clone_box()),
            )
            .await
            {
                Ok((target, drift_entry)) => {
                    self.metadata_mut()
                        .base_mut()
                        .pool_slots
                        .insert(chosen.clone(), slot);
                    self.targets_mut().add(target);
                    self.show_missing_lock(&chosen);
                    record_drift(self.metadata_mut().base_mut(), &drift_entry);
                    new_drift.push(drift_entry);
                    outcome[i] = Some(true);
                }
                Err((host, failure)) => {
                    // A served or budget-cut slot drops its failures; keep
                    // a refusal apart so it is still named.
                    if failure.is_refusal() {
                        refused.push((host.clone(), failure.clone()));
                    }
                    retried[i].2.push((host, failure));
                    let base = self.metadata_mut().base_mut();
                    base.pool_claims.remove(&chosen);
                    arbiter.release(&chosen, &owner);
                }
            }
        }
        for ((slot, candidates, slot_failures), decided) in retried.into_iter().zip(outcome) {
            match decided {
                Some(true) => {}
                None if budget_spent => {
                    warn!(
                        slot = %slot,
                        "backup-refhost retry budget exhausted; giving up on this slot"
                    );
                    unserved.push(Unserved::BudgetSpent {
                        slot,
                        tried: slot_failures.into_iter().map(|(h, _)| h).collect(),
                    });
                }
                None => unserved.push(Unserved::Cancelled { slot: Some(slot) }),
                Some(false) => {
                    warn!(
                        slot = %slot,
                        candidates = candidates.len(),
                        "no connectable pool host for slot (all candidates tried)"
                    );
                    unserved.push(Unserved::Unconnectable {
                        slot,
                        failures: slot_failures,
                    });
                }
            }
        }
        (new_drift, unserved, refused)
    }

    /// Compares a freshly connected `target`'s detected products against its
    /// `refhosts.yml` row, returning the per-host warning lines to record.
    ///
    /// `Some(lines)` when [`compare`] reports drift. `None` means "no drift,
    /// clear any stale entry": the store is unavailable, the host is absent from
    /// `refhosts.yml`, or the products match. The host is kept regardless.
    fn verify_target_products(store: Option<&Refhosts>, target: &Target) -> Option<Vec<String>> {
        let store = store?;
        let Some(meta) = store.host_by_name(target.hostname()) else {
            tracing::debug!(
                host = %target.hostname(),
                "refhosts.yml has no entry; skipping product check"
            );
            return None;
        };
        let diff = compare(target.system(), meta);
        if diff.ok() {
            return None;
        }
        let lines = diff.warnings();
        for line in &lines {
            warn!(
                host = %target.hostname(),
                "products differ from refhosts.yml metadata: {line}"
            );
        }
        Some(lines)
    }

    /// Prints `host`'s product drift as a yellow warning block.
    fn show_product_drift(&mut self, host: &str, lines: &[String]) {
        self.display.println(&self.display.yellow(&format!(
            "{host}: products differ from refhosts.yml metadata:"
        )));
        for line in lines {
            self.display
                .println(&self.display.yellow(&format!("  - {line}")));
        }
    }

    /// Applies collected product-drift results to the active report and
    /// surfaces them: `Some(lines)` records drift under the hostname and prints
    /// a yellow warning block, `None` clears any stale entry.
    fn apply_product_warnings(&mut self, drift: Vec<(String, Option<Vec<String>>)>) {
        if drift.is_empty() {
            return;
        }
        for (host, lines) in &drift {
            if let Some(lines) = lines {
                self.show_product_drift(host, lines);
            }
        }
        let base = self.metadata_mut().base_mut();
        for entry in &drift {
            record_drift(base, entry);
        }
    }

    /// Autolocks a freshly connected `target` with the PI `lock_comment`.
    ///
    /// A no-op when `lock_comment` is empty. A failed autolock never drops an
    /// otherwise-good host, so it is no error: returns why the lock is not
    /// confirmed, the holder when another owner has it.
    async fn autolock_target(target: &mut Target, lock_comment: &str) -> Option<String> {
        if lock_comment.is_empty() {
            return None;
        }
        let e = target.lock(lock_comment).await.err()?;
        // The caller prints the reason once the batch is done.
        if let HostError::TargetLocked(msg) = &e {
            tracing::debug!(host = %target.hostname(), %msg, "autolock: host locked by another owner, leaving as-is");
        } else {
            warn!(host = %target.hostname(), error = %e, "autolock failed, host still added");
        }
        if target.holds_operation_lock() {
            return None;
        }
        // Their texts end in how to remove the file, which is not for this line.
        Some(match e {
            HostError::TargetLocked(_) => target.refused_lock_holder(),
            HostError::InvalidLockFile { path, .. } => {
                format!("lock file {path} is empty or unparseable")
            }
            HostError::CreatedNotWritten {
                host, path, reason, ..
            } => HostError::CreatedNotWritten {
                host,
                path,
                reason,
                left: String::new(),
            }
            .to_string(),
            e => e.to_string(),
        })
    }

    /// Prints that `host` was attached without a confirmed testing lock, when
    /// [`Target::missing_lock`] says so.
    fn show_missing_lock(&mut self, host: &str) {
        if let Some(why) = self.targets().get(host).and_then(Target::missing_lock) {
            let line =
                format!("warning: {host}: attached without a confirmed testing lock ({why})");
            self.display
                .println(&self.display.yellow(&one_line(&line, None)));
            let attached = (self.metadata().id(), host.to_owned());
            self.missing_locks.push(attached);
        }
    }

    /// Clears the [`Target::missing_lock`] of the hosts this dispatch attached and
    /// named in its output, once it ended by itself. Another call's stay.
    pub(crate) fn settle_missing_locks(&mut self) {
        for (rrid, host) in std::mem::take(&mut self.missing_locks) {
            let _ = self.with_report_mut(&rrid, |report| {
                if let Some(target) = report.base_mut().targets.get_mut(&host) {
                    target.set_missing_lock(None);
                }
            });
        }
    }

    /// Resolves the active report's testplatforms to candidate hosts (offline)
    /// and connects+adds them to the active group.
    ///
    /// The `add_host`-without-`-t` path: one candidate per matching slot per
    /// testplatform, deduplicated against the group. Returns every slot or
    /// testplatform that ended without a host.
    pub(crate) async fn add_testplatform_hosts(&mut self) -> Vec<Unserved> {
        let scope = ClaimScope::new(self);
        scope.session.add_testplatform_hosts_in_scope().await
    }

    /// [`add_testplatform_hosts`](Self::add_testplatform_hosts) inside its
    /// [`ClaimScope`].
    async fn add_testplatform_hosts_in_scope(&mut self) -> Vec<Unserved> {
        let config = self.config.clone();
        let shuffle = self.shuffle;
        let (already, testplatforms, arbiter, owner) = {
            let base = self.metadata().base();
            (
                base.targets.names(),
                base.testplatforms.clone(),
                base.arbiter,
                base.owner.clone(),
            )
        };
        let (mut wanted, mut unserved) = self
            .resolve_and_record_pool(&config, testplatforms, arbiter, owner, shuffle)
            .await;
        wanted.retain(|h| !already.contains(h));
        wanted.sort();
        wanted.dedup();

        let rrid = self.metadata().id();
        let pool_primaries: std::collections::HashSet<String> = wanted.iter().cloned().collect();
        let (more_unserved, failures) = self
            .connect_and_add_hosts(wanted, &rrid, &pool_primaries)
            .await;
        // Name each refused host whose reason no unserved line gives.
        let named: std::collections::HashSet<&str> = more_unserved
            .iter()
            .flat_map(Unserved::host_failures)
            .map(|(h, _)| h.as_str())
            .collect();
        let unnamed: Vec<_> = failures
            .iter()
            .filter(|(h, _)| !named.contains(h.as_str()))
            .cloned()
            .collect();
        self.show_refused(&unnamed, &[]);
        unserved.extend(more_unserved);
        unserved
    }

    /// Claims explicitly-named `hosts` in-process and records them as pool
    /// claims, refusing hosts another template holds with their holder named.
    /// Returns `(claiming, refused)`.
    ///
    /// A sync seam around [`HostArbiter::try_acquire`], testable without a connect.
    fn claim_named(
        arbiter: &HostArbiter,
        owner: &Owner,
        pool_claims: &mut std::collections::HashSet<String>,
        wanted: Vec<String>,
    ) -> (Vec<String>, Vec<(String, HostFailure)>) {
        let mut claiming = Vec::with_capacity(wanted.len());
        let mut refused = Vec::new();
        for host in wanted {
            if arbiter.try_acquire(&host, owner) {
                pool_claims.insert(host.clone());
                claiming.push(host);
            } else {
                // A separate lock: the holder may have changed, degrading to
                // `None` rather than a wrong RRID.
                let holder = arbiter.owner_of(&host).map(|o| holder_name(Some(owner), o));
                warn!(host = %host, "held by another template, skipping");
                refused.push((host, HostFailure::HeldHere(holder)));
            }
        }
        (claiming, refused)
    }

    /// Connects+adds the explicitly-named `hosts` to the active report's group.
    ///
    /// The `add_host`-with-`-t` path: each host is stamped with the active
    /// report's RRID and connected. One already in the group is warned about and
    /// skipped.
    ///
    /// Named hosts take the in-process pool claim like pool-selected ones, so a
    /// later pool selection cannot hand them out again, and a host claimed by
    /// another template is refused with its holder named. Returns one
    /// `(host, reason)` per named host that never attached.
    pub(crate) async fn add_named_hosts(
        &mut self,
        hosts: Vec<String>,
    ) -> Vec<(String, HostFailure)> {
        // Frees the claim of a host that never attaches, but not one an earlier
        // pool selection took.
        let scope = ClaimScope::new(self);
        scope.session.add_named_hosts_in_scope(hosts).await
    }

    /// [`add_named_hosts`](Self::add_named_hosts) inside its [`ClaimScope`].
    async fn add_named_hosts_in_scope(&mut self, hosts: Vec<String>) -> Vec<(String, HostFailure)> {
        let mut wanted = Vec::with_capacity(hosts.len());
        for host in hosts {
            if self.metadata().base().targets.contains(&host) {
                warn!(host = %host, "already connected to {host}, skipping");
            } else {
                wanted.push(host);
            }
        }
        // Snapshotted before any `.await`; without an arbiter/owner pair named
        // hosts attach unclaimed.
        let arbitration = self
            .metadata()
            .base()
            .arbiter
            .zip(self.metadata().base().owner.clone());
        let mut refused = Vec::new();
        if let Some((arbiter, owner)) = &arbitration {
            let base = self.metadata_mut().base_mut();
            (wanted, refused) = Self::claim_named(arbiter, owner, &mut base.pool_claims, wanted);
        }
        let rrid = self.metadata().id();
        // Named hosts are not pool primaries: their failures must not back up
        // slots nobody asked about.
        let no_primaries = std::collections::HashSet::new();
        let (_, connect_failures) = self
            .connect_and_add_hosts(wanted, &rrid, &no_primaries)
            .await;
        refused.extend(connect_failures);
        refused
    }

    /// Builds the refhosts inventory on demand from `config`, or `None` on any
    /// resolver failure, which degrades both callers (host selection and
    /// [`verify_target_products`](Self::verify_target_products)) to a no-op.
    /// Takes `&Config` so the caller's future stays `Send`; a download rides
    /// `http` when given.
    async fn build_refhosts_store(config: &Config, http: Option<HttpClient>) -> Option<Refhosts> {
        let factory = crate::commands::support::refhosts_factory(config, http);
        match factory
            .resolve(ResolveConfig {
                refhosts_resolvers: &config.refhosts_resolvers,
                refhosts_path: &config.refhosts_path,
                refhosts_https_uri: &config.refhosts_https_uri,
                refhosts_https_expiration: config.refhosts_https_expiration,
            })
            .await
        {
            Ok(s) => Some(s),
            Err(e) => {
                warn!("refhosts resolve failed: {e}");
                None
            }
        }
    }

    /// Picks one distinct free host per test-target slot via the arbiter, per
    /// testplatform.
    ///
    /// [`pool_slots_by_query`](Refhosts::pool_slots_by_query) groups candidates
    /// by their *requested* slot, so interchangeable hosts collapse to one slot.
    /// Each slot's candidates are shuffled (the [`ShuffleFn`] seam) and recorded
    /// for sibling fallback, a host fewer other slots match ahead of one they
    /// also need. Each host serves at most one slot per call, and each slot key
    /// is drawn once. Slots are matched to free hosts and to hosts this owner
    /// already holds, not serving another slot, so that as many as possible are
    /// served, earlier slots first and as many by held hosts as that allows, and each
    /// free match is claimed (a host claimed elsewhere meanwhile is matched
    /// around). A slot no such assignment serves waits up to `[lock] wait`
    /// seconds for a busy candidate, else is reported as [`Unserved::Busy`], or
    /// as [`Unserved::Shared`] when every candidate serves another slot.
    ///
    /// `served` maps each host to the slot key it was drawn for, as
    /// [`TestReportBase::pool_slots`](mtui_testreport::TestReportBase::pool_slots):
    /// a held host recorded for another slot serves that one, whatever order
    /// the slots come in, and each host this call draws or keeps is recorded.
    ///
    /// Returns `(chosen_hosts, slot_candidates, unserved)`, keyed as
    /// [`TestReportBase::slot_candidates`](mtui_testreport::TestReportBase::slot_candidates),
    /// for the caller to write onto the active report before connecting.
    ///
    /// Static, so the caller's future stays `Send`.
    #[allow(clippy::too_many_arguments)]
    async fn pool_select(
        store: &Refhosts,
        testplatforms: &[String],
        arbiter: &'static HostArbiter,
        owner: &Owner,
        served: &mut std::collections::HashMap<String, String>,
        wait: i64,
        poll: i64,
        shuffle: ShuffleFn,
    ) -> (
        Vec<String>,
        std::collections::HashMap<String, Vec<String>>,
        Vec<Unserved>,
    ) {
        Self::pool_select_claiming(
            store,
            testplatforms,
            arbiter,
            owner,
            served,
            wait,
            poll,
            shuffle,
            HostArbiter::try_acquire,
        )
        .await
    }

    /// [`pool_select`](Self::pool_select) with the claim of each matched free
    /// host made through `claim`, so a test can lose one to another owner.
    #[allow(clippy::too_many_arguments)]
    async fn pool_select_claiming(
        store: &Refhosts,
        testplatforms: &[String],
        arbiter: &'static HostArbiter,
        owner: &Owner,
        served: &mut std::collections::HashMap<String, String>,
        wait: i64,
        poll: i64,
        shuffle: ShuffleFn,
        claim: ClaimFn,
    ) -> (
        Vec<String>,
        std::collections::HashMap<String, Vec<String>>,
        Vec<Unserved>,
    ) {
        use std::collections::HashMap;
        let mut slot_candidates: HashMap<String, Vec<String>> = HashMap::new();
        let mut used: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut drawn: std::collections::HashSet<String> = std::collections::HashSet::new();

        let searched: Vec<_> = testplatforms
            .iter()
            .map(|tp| {
                let attrs = Attributes::from_testplatform(tp);
                (tp, store.pool_slots_by_query(&attrs))
            })
            .collect();
        let mut slots_of: HashMap<&str, std::collections::HashSet<String>> = HashMap::new();
        for (slot, hosts) in searched.iter().flat_map(|(_, slots)| slots) {
            for host in hosts {
                slots_of
                    .entry(host.name.as_str())
                    .or_default()
                    .insert(slot_key(slot));
            }
        }
        let demand: HashMap<String, usize> = slots_of
            .into_iter()
            .map(|(host, slots)| (host.to_owned(), slots.len()))
            .collect();

        // Per testplatform in order; `None` marks a slot's place until it is decided.
        let mut report: Vec<Option<Unserved>> = Vec::new();
        let mut slots: Vec<(String, Vec<String>, usize)> = Vec::new();
        for (tp, query_slots) in searched {
            if query_slots.iter().all(|(_, hosts)| hosts.is_empty()) {
                info!("autoconnect: nothing found for testplatform {tp:?}");
                report.push(Some(Unserved::NoRefhost { tp: tp.clone() }));
                continue;
            }
            for (slot, _) in query_slots.iter().filter(|(_, hosts)| hosts.is_empty()) {
                report.push(Some(Unserved::NoArchRefhost {
                    tp: tp.clone(),
                    arch: slot.2.clone(),
                }));
            }
            for (slot, hosts) in query_slots {
                let slot = slot_key(&slot);
                if hosts.is_empty() || !drawn.insert(slot.clone()) {
                    continue;
                }
                let mut candidates: Vec<String> = hosts.into_iter().map(|h| h.name).collect();
                // Spread load, then remember the order for backup fallback.
                shuffle(&mut candidates);
                // Stable, so the shuffle still decides among equally needed hosts.
                candidates.sort_by_key(|c| demand.get(c).copied().unwrap_or(0));
                slot_candidates.insert(slot.clone(), candidates.clone());
                report.push(None);
                slots.push((slot, candidates, report.len() - 1));
            }
        }

        let ours = |c: &String| arbiter.owner_of(c).as_ref() == Some(owner);
        let mut got: Vec<Option<String>> = vec![None; slots.len()];
        let mut done = vec![false; slots.len()];
        // A host claimed elsewhere between the match and its claim is matched around.
        let mut lost: std::collections::HashSet<String> = std::collections::HashSet::new();
        loop {
            let free: Vec<Vec<&String>> = slots
                .iter()
                .zip(&done)
                .map(|((slot, candidates, _), &done)| {
                    // A host held for another slot is offered only to that slot.
                    let held = |c: &String| ours(c) && served.get(c).is_none_or(|s| s == slot);
                    candidates
                        .iter()
                        .filter(|c| {
                            !done
                                && !used.contains(*c)
                                && !lost.contains(*c)
                                && (held(c) || arbiter.owner_of(c).is_none())
                        })
                        .collect()
                })
                .collect();
            let mut retry = false;
            // Held first, so no extra host is claimed where one we hold serves.
            for (i, host) in match_slots(&free, |_, c| ours(c)).into_iter().enumerate() {
                let Some(host) = host else { continue };
                let held = ours(host);
                if held || claim(arbiter, host, owner) {
                    used.insert(host.clone());
                    served.insert(host.clone(), slots[i].0.clone());
                    if !held {
                        got[i] = Some(host.clone());
                    }
                    done[i] = true;
                } else {
                    lost.insert(host.clone());
                    retry = true;
                }
            }
            if !retry {
                break;
            }
        }

        // No assignment serves these: wait for a busy candidate.
        for (i, (slot, candidates, pos)) in slots.iter().enumerate() {
            if done[i] {
                continue;
            }
            let (shared, others): (Vec<String>, Vec<String>) = candidates
                .iter()
                .cloned()
                .partition(|c| used.contains(c) || ours(c));
            if others.is_empty() {
                warn!(slot = %slot, "every pool candidate already serves another slot");
                report[*pos] = Some(Unserved::Shared {
                    slot: slot.clone(),
                    hosts: shared,
                });
                continue;
            }
            match arbiter.acquire_any(&others, owner, wait, poll).await {
                Some(host) => {
                    used.insert(host.clone());
                    served.insert(host.clone(), slot.clone());
                    got[i] = Some(host);
                }
                None => {
                    warn!(
                        slot = %slot,
                        candidates = candidates.len(),
                        "no free pool host for slot (all candidates busy)"
                    );
                    let holders = others
                        .iter()
                        .filter_map(|c| {
                            let holder = arbiter.owner_of(c)?;
                            Some((c.clone(), holder_name(Some(owner), holder)))
                        })
                        .collect();
                    report[*pos] = Some(Unserved::Busy {
                        slot: slot.clone(),
                        holders,
                        shared,
                    });
                }
            }
        }
        let chosen = got.into_iter().flatten().collect();
        let unserved = report.into_iter().flatten().collect();
        (chosen, slot_candidates, unserved)
    }

    /// Pool-selects the testplatform hosts, records the pool claims and slot
    /// candidates on the active report, and returns the hosts to connect plus
    /// what pool selection left unserved.
    ///
    /// Shared by [`autoconnect_active`](Self::autoconnect_active) and
    /// [`add_testplatform_hosts`](Self::add_testplatform_hosts); each testplatform
    /// contributes one host per slot (via [`pool_select`](Self::pool_select)),
    /// each host at most once.
    /// [`TemplateRegistry::add`](crate::template_registry::TemplateRegistry::add)
    /// always wires the arbiter/owner, so an unwired call resolves no testplatform
    /// hosts and warns rather than connecting every `search()` match.
    async fn resolve_and_record_pool(
        &mut self,
        config: &Config,
        testplatforms: Vec<String>,
        arbiter: Option<&'static HostArbiter>,
        owner: Option<Owner>,
        shuffle: ShuffleFn,
    ) -> (Vec<String>, Vec<Unserved>) {
        let mut unserved = Vec::new();

        let wanted = match (arbiter, owner) {
            (Some(arbiter), Some(owner)) if !testplatforms.is_empty() => {
                let (wait, poll) = lock_wait_secs(config);
                let mut served = self.metadata().base().pool_slots.clone();
                let http = self.http_client().ok();
                let draw = async {
                    let store = Self::build_refhosts_store(config, http).await?;
                    let drawn = Self::pool_select(
                        &store,
                        &testplatforms,
                        arbiter,
                        &owner,
                        &mut served,
                        wait,
                        poll,
                        shuffle,
                    )
                    .await;
                    Some(drawn)
                };
                let drawn = tokio::select! {
                    biased;
                    () = self.cancel.cancelled() => {
                        return (Vec::new(), vec![Unserved::Cancelled { slot: None }]);
                    }
                    drawn = draw => drawn,
                };
                if let Some((chosen, slot_candidates, not_served)) = drawn {
                    // On the report so `quit` can release them.
                    let base = self.metadata_mut().base_mut();
                    for host in &chosen {
                        base.pool_claims.insert(host.clone());
                    }
                    base.slot_candidates.extend(slot_candidates);
                    base.pool_slots = served;
                    unserved = not_served;
                    chosen
                } else {
                    unserved.push(Unserved::InventoryUnavailable);
                    Vec::new()
                }
            }
            (Some(_), Some(_)) => Vec::new(),
            _ => {
                warn!("host arbitration not wired; no testplatform hosts resolved");
                Vec::new()
            }
        };
        (wanted, unserved)
    }

    /// Requests that the REPL loop exit after the current dispatch; read via
    /// [`should_exit`](Self::should_exit).
    pub fn request_exit(&mut self) {
        self.should_exit = true;
    }

    /// Whether the `quit` command has asked the REPL loop to exit.
    #[must_use]
    pub fn should_exit(&self) -> bool {
        self.should_exit
    }

    /// Installs the callback `set_log_level` uses to apply a runtime level change.
    pub fn set_log_level_sink(&mut self, sink: LogLevelSink) {
        self.log_level_sink = Some(sink);
    }

    /// Applies `level` through the installed sink, if any.
    ///
    /// Returns `true` when a sink was invoked; `false` when none is installed.
    pub(crate) fn apply_log_level(&mut self, level: LogLevel) -> bool {
        if let Some(sink) = self.log_level_sink.as_mut() {
            sink(level);
            true
        } else {
            false
        }
    }

    /// Installs the callback `notify_user` uses to surface a desktop
    /// notification; unset, notifications are a silent no-op.
    pub fn set_notify_sink(&mut self, sink: NotifySink) {
        self.notify_sink = Some(sink);
    }

    /// Surfaces a best-effort desktop notification through the installed sink;
    /// `error` selects the error-class toast. Returns `true` when a sink was
    /// invoked.
    pub(crate) fn notify_user(&mut self, msg: &str, error: bool) -> bool {
        if let Some(sink) = self.notify_sink.as_mut() {
            sink(msg, error);
            true
        } else {
            false
        }
    }

    /// Installs the session-level serialised interactive [`Prompter`].
    ///
    /// The REPL wires a [`Prompter::stdin`](mtui_hosts::Prompter::stdin)-backed
    /// one here; `mtui-mcp` leaves it unset. It also reaches the active report's
    /// [`HostsGroup`], so connected hosts pick up the command-timeout prompt
    /// immediately; later connects inherit it via `connect_and_add_hosts`.
    pub fn set_prompter(&mut self, prompter: Prompter) {
        self.targets_mut().set_prompter(prompter.clone());
        self.prompter = Some(prompter);
    }

    /// The session-level serialised [`Prompter`], if installed.
    #[must_use]
    pub fn prompter(&self) -> Option<&Prompter> {
        self.prompter.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Config {
        Config::default()
    }

    /// Resolves the inventory on demand and searches it per testplatform; a
    /// resolver failure degrades to an empty result.
    ///
    /// Production dispatch always draws through the arbiter (see
    /// [`Session::resolve_and_record_pool`]); this only lists a testplatform's
    /// candidates for a test to set up.
    async fn resolve_testplatform_hosts(config: &Config, testplatforms: &[String]) -> Vec<String> {
        if testplatforms.is_empty() {
            return Vec::new();
        }

        let Some(store) = Session::build_refhosts_store(config, None).await else {
            return Vec::new();
        };

        let mut hosts: Vec<String> = Vec::new();
        for tp in testplatforms {
            let attrs = Attributes::from_testplatform(tp);
            let found = store.search(&attrs);
            if found.is_empty() {
                info!("autoconnect: nothing found for testplatform {tp:?}");
            }
            for host in found {
                if !hosts.contains(&host) {
                    hosts.push(host);
                }
            }
        }
        hosts
    }

    #[test]
    fn lock_wait_secs_orders_wait_before_poll_and_saturates() {
        let mut c = config();
        c.lock_wait = 7;
        c.lock_wait_poll = 3;
        assert_eq!(lock_wait_secs(&c), (7, 3));
        c.lock_wait = u64::MAX;
        assert_eq!(lock_wait_secs(&c), (i64::MAX, 3));
    }

    #[test]
    fn fresh_session_active_is_null_and_unloaded() {
        let s = Session::new(config(), true);
        assert!(!s.metadata().is_loaded());
        assert!(s.templates.is_empty());
        assert_eq!(s.metadata().id(), "");
    }

    #[test]
    fn teregen_token_store_stays_out_of_the_real_data_dir() {
        use crate::display::{ColorMode, CommandPromptDisplay};

        let s = Session::new(config(), false);
        let path = s
            .teregen_token_store()
            .expect("test store")
            .path()
            .to_owned();
        if let Some(data) = mtui_config::data_dir() {
            assert!(!path.starts_with(&data), "{path:?} is under {data:?}");
        }

        let fork = s.fork_for_call(CommandPromptDisplay::with_sink(
            Box::new(Vec::new()),
            ColorMode::Never,
        ));
        assert_eq!(fork.teregen_token_store().unwrap().path(), path);
        assert_ne!(
            Session::new(config(), false)
                .teregen_token_store()
                .unwrap()
                .path(),
            path,
            "each session gets its own store"
        );
    }

    #[test]
    fn job_groups_cache_serves_one_url_until_the_ttl() {
        let cache = JobGroupsCache::default();
        let groups = Arc::new(JobGroups::default());
        let t0 = Instant::now();
        assert!(cache.get_at("https://a", t0).is_none(), "empty");

        cache.put_at("https://a", Arc::clone(&groups), t0);
        let hit = cache.get_at("https://a", t0 + JOB_GROUPS_TTL - Duration::from_secs(1));
        assert!(hit.is_some_and(|g| Arc::ptr_eq(&g, &groups)), "within TTL");
        assert!(
            cache.get_at("https://a", t0 + JOB_GROUPS_TTL).is_none(),
            "expired"
        );
        assert!(cache.get_at("https://b", t0).is_none(), "other base URL");
    }

    #[test]
    fn fork_for_call_shares_the_job_groups_cache() {
        use crate::display::{ColorMode, CommandPromptDisplay};

        let s = Session::new(config(), false);
        let fork = s.fork_for_call(CommandPromptDisplay::with_sink(
            Box::new(Vec::new()),
            ColorMode::Never,
        ));
        fork.job_groups_cache()
            .put("https://a", Arc::new(JobGroups::default()));
        assert!(s.job_groups_cache().get("https://a").is_some());
    }

    /// Guards against a regression to per-command client construction: a stable
    /// `ssl_verify` reuses one built client, a posture change rebuilds once.
    #[test]
    fn http_client_is_reused_and_rebuilt_on_posture_change() {
        use mtui_config::SslVerify;

        let mut s = Session::new(config(), true);
        assert_eq!(s.http_builds(), 0, "no client until first use");

        let c0 = s.http_client().expect("client builds");
        for _ in 0..3 {
            let _ = s.http_client().expect("cached clone");
        }
        assert_eq!(s.http_builds(), 1, "one build shared across four calls");
        drop(c0);

        s.config.ssl_verify = SslVerify::Disabled;
        let _ = s.http_client().expect("rebuild under new posture");
        assert_eq!(s.http_builds(), 2, "posture change rebuilds once");
        let _ = s.http_client().expect("cached clone of new posture");
        assert_eq!(s.http_builds(), 2, "no rebuild while posture stable");
    }

    #[test]
    fn is_repl_flag_is_honored() {
        assert!(Session::new(config(), true).is_repl);
        assert!(!Session::new(config(), false).is_repl);
    }

    #[test]
    fn targets_of_unloaded_session_is_empty() {
        let s = Session::new(config(), true);
        assert!(s.targets().is_empty());
    }

    /// Seeds a registry entry under `rrid` owning one mock host, so a teardown
    /// enumeration can be attributed per unit by hostname.
    fn seed_report_with_host(session: &mut Session, rrid: &str, host: &str) {
        let mut report = ObsReport::new(session.config.clone());
        report.base_mut().rrid = Some(RequestReviewID::parse(rrid).unwrap());
        report.base_mut().targets = HostsGroup::new(vec![mock_target(host)], false);
        session.templates.add(Box::new(report));
    }

    #[tokio::test]
    async fn with_report_of_an_unloaded_rrid_is_not_loaded() {
        let mut s = Session::new(config(), false);
        assert_eq!(
            s.with_report("SUSE:Maintenance:9:9", |_| ()),
            Err(ReportAccess::NotLoaded)
        );
        assert_eq!(
            s.with_report_mut("SUSE:Maintenance:9:9", |_| ()),
            Err(ReportAccess::NotLoaded)
        );
    }

    #[tokio::test]
    async fn with_report_on_a_foreign_held_entry_is_busy_not_the_null_report() {
        let mut s = Session::new(config(), false);
        seed_report_with_host(&mut s, "SUSE:Maintenance:1:1", "t1");
        seed_report_with_host(&mut s, "SUSE:Maintenance:2:2", "t2");
        assert!(s.activate("SUSE:Maintenance:1:1").is_active());
        let _foreign = s
            .templates
            .handle("SUSE:Maintenance:2:2")
            .expect("seeded")
            .try_lock_owned()
            .expect("uncontended until now");

        assert_eq!(
            s.with_report("SUSE:Maintenance:2:2", |_| ()),
            Err(ReportAccess::Busy)
        );
        assert_eq!(
            s.with_report_mut("SUSE:Maintenance:2:2", |r| {
                r.base_mut().document_dirty = true;
            }),
            Err(ReportAccess::Busy)
        );
        assert!(
            !s.metadata().base().document_dirty,
            "a refused write must not land on the active report or the sentinel"
        );
    }

    #[tokio::test]
    async fn with_report_mut_reaches_the_guarded_active_report() {
        let mut s = Session::new(config(), false);
        seed_report_with_host(&mut s, "SUSE:Maintenance:1:1", "t1");
        assert!(s.activate("SUSE:Maintenance:1:1").is_active());

        s.with_report_mut("SUSE:Maintenance:1:1", |r| {
            r.base_mut().document_dirty = true;
        })
        .expect("the active entry is held by this session's own guard");
        assert_eq!(
            s.with_report("SUSE:Maintenance:1:1", |r| r.base().document_dirty),
            Ok(true)
        );

        s.release_active_guard();
        assert_eq!(
            s.with_report("SUSE:Maintenance:1:1", |r| r.base().document_dirty),
            Ok(true),
            "the write landed on the registry entry, not a copy"
        );
    }

    #[tokio::test]
    async fn with_report_reads_an_unheld_inactive_entry() {
        let mut s = Session::new(config(), false);
        seed_report_with_host(&mut s, "SUSE:Maintenance:1:1", "t1");
        seed_report_with_host(&mut s, "SUSE:Maintenance:2:2", "t2");
        assert!(s.activate("SUSE:Maintenance:1:1").is_active());

        assert_eq!(
            s.with_report("SUSE:Maintenance:2:2", |r| r.base().targets.names()),
            Ok(vec!["t2".to_owned()])
        );
    }

    /// The guard-aware probes the fan-out driver and `list_templates` read,
    /// across the four states an entry can be in. A contended entry must never
    /// read as absent (#524).
    #[tokio::test]
    async fn report_probes_distinguish_absent_active_unheld_and_foreign_held() {
        let mut s = Session::new(config(), false);
        seed_report_with_host(&mut s, "SUSE:Maintenance:1:1", "t1");
        seed_report_with_host(&mut s, "SUSE:Maintenance:2:2", "t2");
        seed_report_with_host(&mut s, "SUSE:Maintenance:3:3", "t3");
        assert!(s.activate("SUSE:Maintenance:1:1").is_active());
        s.with_report_mut("SUSE:Maintenance:2:2", |r| {
            r.base_mut().document_dirty = true
        })
        .expect("unheld");
        let foreign = "SUSE:Maintenance:3:3";
        let _held = s
            .templates
            .handle(foreign)
            .expect("seeded")
            .try_lock_owned()
            .expect("uncontended until now");
        let named = |h: &str| vec![h.to_owned()];

        // Absent: nothing to act on, nothing to lose.
        let absent = "SUSE:Maintenance:9:9";
        assert_eq!(s.is_hostless(absent), Some(true));
        assert_eq!(s.document_dirty(absent), Some(false));
        assert_eq!(s.owns_none_of(absent, &named("t1")), Some(true));
        assert_eq!(s.template_row(absent), None);

        // Active (read through this session's own guard) and unheld inactive.
        for (rrid, host, dirty) in [
            ("SUSE:Maintenance:1:1", "t1", false),
            ("SUSE:Maintenance:2:2", "t2", true),
        ] {
            assert_eq!(s.is_hostless(rrid), Some(false), "{rrid}");
            assert_eq!(s.document_dirty(rrid), Some(dirty), "{rrid}");
            assert_eq!(s.owns_none_of(rrid, &named(host)), Some(false), "{rrid}");
            assert_eq!(s.owns_none_of(rrid, &named("zz")), Some(true), "{rrid}");
            assert_eq!(
                s.template_row(rrid),
                Some(TemplateRow::Read(1, s.metadata().base().workflow.as_str())),
                "{rrid}"
            );
        }

        // Held by a foreign dispatch: unreadable, not absent.
        assert_eq!(s.is_hostless(foreign), None);
        assert_eq!(s.document_dirty(foreign), None);
        assert_eq!(s.owns_none_of(foreign, &named("t3")), None);
        assert_eq!(s.template_row(foreign), Some(TemplateRow::Busy));
    }

    /// Every registry entry **and** the sentinel's stranded group, each exactly
    /// once. Exactly-once cannot be read off the wire (a second `Target::close`
    /// is a designed no-op), so it is pinned here, where handing the sentinel
    /// out twice is observable.
    #[tokio::test]
    async fn take_teardown_units_cover_registry_and_null_group_once() {
        let mut s = Session::new(config(), false);
        seed_report_with_host(&mut s, "SUSE:Maintenance:1:1", "t1");
        seed_report_with_host(&mut s, "SUSE:Maintenance:2:2", "t2");
        assert!(
            s.activate("SUSE:Maintenance:1:1").is_active(),
            "seeded template must activate"
        );

        // Plant a host in the sentinel's group (what `add_host` writes into with
        // nothing loaded), then restore the guard teardown runs under.
        s.release_active_guard();
        s.targets_mut().add(mock_target("n1"));
        s.refresh_active_guard();
        assert!(
            s.active_report_is_guarded("SUSE:Maintenance:1:1"),
            "fixture must hold the active guard, or the release below proves nothing"
        );

        let handles = s.take_teardown_units();
        assert_eq!(handles.len(), 3, "two registry entries plus the null unit");
        for (i, a) in handles.iter().enumerate() {
            for b in &handles[i + 1..] {
                assert!(!std::sync::Arc::ptr_eq(a, b), "units must be distinct");
            }
        }
        let mut named = Vec::new();
        for h in &handles {
            let report = h
                .try_lock()
                .expect("the seam released the active guard: no self-deadlock");
            named.push(report.base().targets.names());
        }
        assert_eq!(
            named,
            vec![vec!["n1"], vec!["t1"], vec!["t2"]],
            "the null unit is stranded past a shared deadline, so it goes first"
        );

        assert_eq!(
            s.take_teardown_units().len(),
            2,
            "the sentinel is handed out once: a re-entrant teardown finds it fresh and empty"
        );
    }

    /// Nothing loaded, no hosts anywhere: hand out nothing (not an empty null
    /// unit) and leave the session usable.
    #[tokio::test]
    async fn take_teardown_units_empty_session_yields_nothing() {
        let mut s = Session::new(config(), false);
        assert!(s.take_teardown_units().is_empty());
        assert!(!s.metadata().is_loaded());
        assert!(s.targets().is_empty());
    }

    #[test]
    fn prompter_is_none_until_installed_then_some() {
        let mut s = Session::new(config(), true);
        assert!(s.prompter().is_none());
        let p = mtui_hosts::Prompter::new(std::sync::Arc::new(|_t: String| {
            Box::pin(async move { Ok(String::new()) })
                as std::pin::Pin<
                    Box<dyn std::future::Future<Output = std::io::Result<String>> + Send>,
                >
        }));
        s.set_prompter(p);
        assert!(s.prompter().is_some());
    }

    #[test]
    fn log_level_parse_and_tracing_mapping() {
        assert_eq!(LogLevel::parse("error"), Some(LogLevel::Error));
        assert_eq!(LogLevel::parse("warning"), Some(LogLevel::Warning));
        assert_eq!(LogLevel::parse("info"), Some(LogLevel::Info));
        assert_eq!(LogLevel::parse("debug"), Some(LogLevel::Debug));
        assert_eq!(LogLevel::parse("bogus"), None);
        assert_eq!(LogLevel::Debug.as_tracing(), tracing::Level::DEBUG);
        assert_eq!(LogLevel::Error.as_tracing(), tracing::Level::ERROR);
    }

    #[test]
    fn apply_log_level_invokes_sink_when_installed() {
        use std::sync::{Arc, Mutex};
        let mut s = Session::new(config(), true);
        assert!(!s.apply_log_level(LogLevel::Debug));

        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink_seen = Arc::clone(&seen);
        s.set_log_level_sink(Box::new(move |lvl| sink_seen.lock().unwrap().push(lvl)));
        assert!(s.apply_log_level(LogLevel::Warning));
        assert_eq!(*seen.lock().unwrap(), vec![LogLevel::Warning]);
    }

    #[test]
    fn with_display_uses_supplied_sink() {
        use crate::display::{ColorMode, CommandPromptDisplay};
        let display = CommandPromptDisplay::with_sink(Box::new(Vec::new()), ColorMode::Always);
        let s = Session::with_display(config(), false, display);
        assert_eq!(s.display.color(), ColorMode::Always);
        assert!(!s.is_repl);
    }

    #[test]
    fn new_display_defaults_never_but_set_color_applies() {
        // The production `mtui-cli::main` seam: a stdout display defaulting to
        // `Never`, then `--color` applied via `set_color`. Guards against the
        // resolved mode never reaching the display, so colors never appear.
        use crate::display::ColorMode;
        let mut s = Session::new(config(), true);
        assert_eq!(s.display.color(), ColorMode::Never);
        assert!(!s.display.color().resolve());

        s.display.set_color(ColorMode::Always);
        assert_eq!(s.display.color(), ColorMode::Always);
        assert!(s.display.color().resolve());

        s.display.set_color(ColorMode::Never);
        assert!(!s.display.color().resolve());
    }

    // --- load_update + autoconnect host resolution -------------------------

    use mtui_hosts::MockConnection;
    use mtui_testreport::{ObsReport, TestReport};
    use mtui_types::RequestReviewID;
    use mtui_types::hostlog::CommandLog;

    /// A config whose refhosts resolver is the offline file-backed `path`
    /// resolver pointed at a live copy of the `mtui_types::fixtures` inventory
    /// (no network). The compiled constant is not a file, so each call
    /// materializes it into a fresh temp dir; the returned dir must outlive
    /// the session under test.
    fn config_with_path_refhosts() -> (tempfile::TempDir, Config) {
        config_with_refhosts_yml(mtui_types::fixtures::REFHOSTS_YML)
    }

    /// [`config_with_path_refhosts`] over hosts that fail DNS immediately; `tag`
    /// must be unique per test.
    fn config_with_unreachable_refhosts(tag: &str) -> (tempfile::TempDir, Config) {
        config_with_refhosts_yml(&crate::commands::testkit::unreachable_refhosts(tag))
    }

    fn config_with_refhosts_yml(yml: &str) -> (tempfile::TempDir, Config) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("refhosts.yml"), yml).unwrap();
        let mut c = Config::default();
        c.refhosts_resolvers = "path".to_owned();
        c.refhosts_path = dir.path().join("refhosts.yml");
        (dir, c)
    }

    /// A teregen serving `rrid`'s document, and `config` pointed at it.
    async fn teregen_serving(config: &mut Config, rrid: &str, kind: &str) -> wiremock::MockServer {
        use crate::commands::testkit::teregen::{document_json, mount_document, mount_schema};
        let server = wiremock::MockServer::start().await;
        mount_document(&server, rrid, &document_json(rrid, kind)).await;
        mount_schema(&server).await;
        config.teregen_api_v2 = server.uri();
        server
    }

    /// The only host the `path` refhosts fixture offers for SLES 15 SP5 aarch64.
    const AARCH64_REFHOST: &str = "host-default-aarch64";

    /// A session set up to load `rrid` with autoconnect: TeReGen serves a
    /// document asking for the one testplatform slot [`AARCH64_REFHOST`]
    /// serves, the QEM dashboard reports no install jobs (so the auto load
    /// connects), and that host dials `conn`. A load draws it in the
    /// process-wide arbiter, so the caller runs under `serial(global_arbiter)`
    /// and leaves it released.
    async fn autoconnecting_load(
        rrid: &str,
        conn: MockConnection,
    ) -> (Session, Vec<tempfile::TempDir>, Vec<wiremock::MockServer>) {
        let edit = |doc: &mut serde_json::Value| {
            doc["install"]["test_platforms"] = serde_json::json!([{
                "base": {"class": "sles", "major": "15", "minor": "5"},
                "archs": ["aarch64"],
            }]);
        };
        autoconnecting_load_with(rrid, edit, &[(AARCH64_REFHOST.to_owned(), conn)]).await
    }

    /// [`autoconnecting_load`] over the document `edit` shapes, with each of
    /// `hosts` dialling its connection.
    async fn autoconnecting_load_with(
        rrid: &str,
        edit: impl FnOnce(&mut serde_json::Value),
        hosts: &[(String, MockConnection)],
    ) -> (Session, Vec<tempfile::TempDir>, Vec<wiremock::MockServer>) {
        use crate::commands::testkit::teregen::{document_json, mount_document, mount_schema};
        use wiremock::matchers::{method, path_regex};

        let (refhosts_dir, mut config) = config_with_path_refhosts();
        let template_dir = tempfile::tempdir().unwrap();
        config.template_dir = template_dir.path().to_path_buf();
        let teregen = wiremock::MockServer::start().await;
        let mut doc: serde_json::Value =
            serde_json::from_str(&document_json(rrid, "maintenance")).unwrap();
        edit(&mut doc);
        mount_document(&teregen, rrid, &doc.to_string()).await;
        mount_schema(&teregen).await;
        config.teregen_api_v2 = teregen.uri();
        let dashboard = wiremock::MockServer::start().await;
        wiremock::Mock::given(method("GET"))
            .and(path_regex(r"^/api/incidents/"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&dashboard)
            .await;
        wiremock::Mock::given(method("GET"))
            .and(path_regex(r"^/api/(incident|update)_settings/"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&dashboard)
            .await;
        config.qem_dashboard_api = format!("{}/api", dashboard.uri());
        config.openqa_instance = dashboard.uri();
        config.openqa_instance_baremetal = dashboard.uri();
        let mut session = Session::new(config, false);
        session.shuffle = no_shuffle;
        for (host, conn) in hosts {
            session.inject_mock_connection(host, conn.clone());
        }
        (
            session,
            vec![refhosts_dir, template_dir],
            vec![teregen, dashboard],
        )
    }

    use crate::commands::testkit::TestPublisher;

    /// A close that began after the publish may have swept the entry before
    /// its hosts connected, so the load disconnects what it attached itself.
    #[tokio::test]
    #[serial_test::serial(global_arbiter)]
    async fn a_close_after_the_publish_disconnects_the_hosts_the_load_attached() {
        let rrid = "SUSE:Maintenance:1:1";
        let conn = reference_host(AARCH64_REFHOST);
        let (mut s, _dirs, _servers) = autoconnecting_load(rrid, conn.clone()).await;
        s.set_load_publisher(Arc::new(TestPublisher {
            accept: true,
            closed: true,
            watch: Some(conn.clone()),
            ..Default::default()
        }));

        let got = s
            .load_update_reported(
                &UpdateID::parse(rrid).unwrap(),
                true,
                UpdateKind::Auto,
                false,
            )
            .await;

        assert_eq!(got, Err(LoadStopped::Closed(rrid.to_owned())));
        assert!(!conn.events().is_empty(), "the load never dialled its host");
        assert!(
            conn.is_closed(),
            "the host the load attached stays connected"
        );
        assert_eq!(mtui_hosts::get_arbiter().owner_of(AARCH64_REFHOST), None);
    }

    /// Loads `rrid` with autoconnect over a document asking for one SLES 15 SP5
    /// x86_64 testplatform slot, every candidate the refhosts fixture offers for
    /// it reachable, behind a publisher reporting `closed`. Returns the load's
    /// outcome and the slot's first candidate, the host the pool draws.
    async fn pool_load(
        rrid: &str,
        closed: bool,
    ) -> (
        Result<(String, Option<String>), LoadStopped>,
        (String, MockConnection),
        Session,
    ) {
        use crate::commands::testkit::product_host;

        let tp = "base=sles(major=15,minor=5);arch=[x86_64]";
        let (_refhosts_dir, config) = config_with_path_refhosts();
        let store = Session::build_refhosts_store(&config, None)
            .await
            .expect("fixture inventory");
        let (_, slots, _) = Session::pool_select(
            &store,
            &[tp.to_owned()],
            test_arbiter(),
            &("probe".to_owned(), rrid.to_owned()),
            &mut Default::default(),
            0,
            0,
            no_shuffle,
        )
        .await;
        let hosts: Vec<(String, MockConnection)> = slots
            .values()
            .next()
            .expect("a slot")
            .iter()
            .map(|h| (h.clone(), product_host(h, "SLES", "15", "5", false)))
            .collect();
        let primary = hosts[0].clone();
        let edit = |doc: &mut serde_json::Value| {
            doc["install"]["test_platforms"] = serde_json::json!([{
                "base": {"class": "sles", "major": "15", "minor": "5"},
                "archs": ["x86_64"],
            }]);
        };
        let (mut s, _dirs, _servers) = autoconnecting_load_with(rrid, edit, &hosts).await;
        s.set_load_publisher(Arc::new(TestPublisher {
            accept: true,
            closed,
            ..Default::default()
        }));
        let got = s
            .load_update_reported(
                &UpdateID::parse(rrid).unwrap(),
                true,
                UpdateKind::Auto,
                false,
            )
            .await;
        (got, primary, s)
    }

    /// A load that sees the close after connecting releases the pool claim it
    /// took, then disconnects, as a close does; open, it keeps both.
    #[tokio::test]
    #[serial_test::serial(global_arbiter)]
    async fn a_close_after_the_publish_releases_the_pool_claim_the_load_took() {
        let (open, (host, kept), mut s) = pool_load("SUSE:Maintenance:7:1", false).await;
        assert!(open.is_ok(), "{open:?}");
        assert!(
            kept.file_contents(mtui_hosts::POOL_LOCK_PATH).is_some()
                && !kept.is_closed()
                && mtui_hosts::get_arbiter().owner_of(&host).is_some(),
            "the pool draw must be observable, or the check below proves nothing"
        );
        // The claim lives in the process-wide arbiter; free it for the next load.
        s.metadata_mut()
            .release_pool_claims(Duration::from_secs(5))
            .await;

        let (closed, (host, released), _s) = pool_load("SUSE:Maintenance:7:2", true).await;

        assert_eq!(
            closed,
            Err(LoadStopped::Closed("SUSE:Maintenance:7:2".to_owned()))
        );
        let claimed = released.sftp_ops().iter().any(|op| {
            matches!(op, mtui_hosts::MockSftpOp::Write { path, .. }
                if path.as_path() == std::path::Path::new(mtui_hosts::POOL_LOCK_PATH))
        });
        assert!(claimed, "the load never drew the primary");
        assert_eq!(released.file_contents(mtui_hosts::POOL_LOCK_PATH), None);
        assert_eq!(
            mtui_hosts::get_arbiter().owner_of(&host),
            None,
            "still claimed"
        );
        assert!(released.is_closed());
    }

    /// A host the `path` refhosts fixture serves, as a reachable SLES 15 SP6.
    fn reference_host(host: &str) -> MockConnection {
        crate::commands::testkit::product_host(host, "SLES", "15", "6", false)
    }

    /// A refused publish stops the load before it dials any reference host,
    /// so no host reaches the entry. The same load draws and connects the host
    /// once accepted ([`an_accepted_publish_runs_before_any_host_connects`]).
    #[tokio::test]
    #[serial_test::serial(global_arbiter)]
    async fn a_refused_publish_stops_the_load_before_any_host_connects() {
        let rrid = "SUSE:Maintenance:1:1";
        let conn = reference_host(AARCH64_REFHOST);
        let (mut s, _dirs, _servers) = autoconnecting_load(rrid, conn.clone()).await;
        s.set_load_publisher(Arc::new(TestPublisher::default()));

        let got = s
            .load_update_reported(
                &UpdateID::parse(rrid).unwrap(),
                true,
                UpdateKind::Auto,
                false,
            )
            .await;

        assert_eq!(got, Err(LoadStopped::Closed(rrid.to_owned())));
        assert_eq!(conn.events(), [], "a host connector ran");
        assert_eq!(mtui_hosts::get_arbiter().owner_of(AARCH64_REFHOST), None);
        s.release_active_guard();
        let entry = s
            .templates
            .handle(rrid)
            .expect("registered on this session");
        let report = entry.try_lock().unwrap();
        assert!(
            !report.base().testplatforms.is_empty(),
            "nothing to draw, so the stop proves nothing"
        );
        assert!(report.base().targets.is_empty());
    }

    /// An accepted publish runs before any reference host is dialled, and the
    /// load then draws and connects it: the fixture can show a late publish.
    #[tokio::test]
    #[serial_test::serial(global_arbiter)]
    async fn an_accepted_publish_runs_before_any_host_connects() {
        let rrid = "SUSE:Maintenance:1:1";
        let conn = reference_host(AARCH64_REFHOST);
        let (mut s, _dirs, _servers) = autoconnecting_load(rrid, conn.clone()).await;
        let publisher = Arc::new(TestPublisher {
            accept: true,
            watch: Some(conn.clone()),
            ..Default::default()
        });
        s.set_load_publisher(publisher.clone());

        let got = s
            .load_update_reported(
                &UpdateID::parse(rrid).unwrap(),
                true,
                UpdateKind::Auto,
                false,
            )
            .await;

        assert_eq!(got.map(|(r, _)| r), Ok(rrid.to_owned()));
        let seen: Vec<usize> = publisher
            .published
            .lock()
            .unwrap()
            .iter()
            .map(|p| p.2)
            .collect();
        assert_eq!(seen, [0], "published after a host connected");
        assert!(!conn.events().is_empty(), "the load never dialled its host");
        assert_eq!(s.targets().names(), [AARCH64_REFHOST]);
        assert!(s.metadata().base().pool_claims.contains(AARCH64_REFHOST));
        s.metadata_mut()
            .release_pool_claims(Duration::from_secs(5))
            .await;
    }

    /// Adds an active `ObsReport` with previous installation checks on
    /// `history` and the given testplatforms to `session`.
    fn seed_active_report(
        session: &mut Session,
        rrid: &str,
        history: &[&str],
        testplatforms: &[&str],
    ) {
        let mut report = ObsReport::new(session.config.clone());
        report.base_mut().rrid = Some(RequestReviewID::parse(rrid).unwrap());
        for h in history {
            report.base_mut().hostnames.insert((*h).to_owned());
        }
        report.base_mut().testplatforms = testplatforms.iter().map(|s| (*s).to_owned()).collect();
        session.templates.add(Box::new(report));
        assert!(
            session.activate(rrid).is_active(),
            "seeded template must activate"
        );
    }

    /// A kernel update loads the report and activates it without
    /// autoconnecting, so a load never touches a live host.
    #[tokio::test]
    async fn load_update_kernel_loads_and_activates_without_connect() {
        let tmp = tempfile::tempdir().unwrap();
        let rrid = "SUSE:Maintenance:24993:275518";

        let (_refhosts_dir, mut config) = config_with_path_refhosts();
        config.template_dir = tmp.path().to_path_buf();
        let _teregen = teregen_serving(&mut config, rrid, "maintenance").await;
        let mut s = Session::new(config, false);

        let update = UpdateID::parse(rrid).unwrap();
        let loaded = s
            .load_update(&update, true, UpdateKind::Kernel, false)
            .await
            .unwrap();

        assert_eq!(loaded, rrid);
        assert!(s.templates.contains(rrid));
        assert_eq!(s.templates.active_rrid(), Some(rrid));
        assert!(s.targets().is_empty());
    }

    /// A Product Increment under the default `lock_pi_autolock` seeds
    /// `lock_comment` before any host connects: the PI is locked for the life of
    /// the loaded report, not bracketed around `assign`/`approve`.
    #[tokio::test]
    async fn load_update_reported_seeds_pi_lock_comment_when_enabled() {
        let tmp = tempfile::tempdir().unwrap();
        let rrid = "SUSE:PI:1.2:5";

        let (_refhosts_dir, mut config) = config_with_path_refhosts();
        config.template_dir = tmp.path().to_path_buf();
        let _teregen = teregen_serving(&mut config, rrid, "pi").await;
        assert!(config.lock_pi_autolock, "default must be enabled");
        let mut s = Session::new(config, false);

        let update = UpdateID::parse(rrid).unwrap();
        s.load_update(&update, true, UpdateKind::Kernel, false)
            .await
            .unwrap();

        assert_eq!(
            s.metadata().base().lock_comment,
            format!("testing of {rrid}")
        );
    }

    /// A Maintenance RRID never gets the PI lock comment, whatever
    /// `lock_pi_autolock` says.
    #[tokio::test]
    async fn load_update_reported_leaves_lock_comment_empty_for_maintenance_rrid() {
        let tmp = tempfile::tempdir().unwrap();
        let rrid = "SUSE:Maintenance:24993:275518";

        let (_refhosts_dir, mut config) = config_with_path_refhosts();
        config.template_dir = tmp.path().to_path_buf();
        let _teregen = teregen_serving(&mut config, rrid, "maintenance").await;
        assert!(config.lock_pi_autolock, "default must be enabled");
        let mut s = Session::new(config, false);

        let update = UpdateID::parse(rrid).unwrap();
        s.load_update(&update, true, UpdateKind::Kernel, false)
            .await
            .unwrap();

        assert_eq!(s.metadata().base().lock_comment, "");
    }

    /// `lock_pi_autolock = false` leaves the PI's `lock_comment` empty.
    #[tokio::test]
    async fn load_update_reported_leaves_lock_comment_empty_when_autolock_disabled() {
        let tmp = tempfile::tempdir().unwrap();
        let rrid = "SUSE:PI:1.2:5";

        let (_refhosts_dir, mut config) = config_with_path_refhosts();
        config.template_dir = tmp.path().to_path_buf();
        let _teregen = teregen_serving(&mut config, rrid, "pi").await;
        config.lock_pi_autolock = false;
        let mut s = Session::new(config, false);

        let update = UpdateID::parse(rrid).unwrap();
        s.load_update(&update, true, UpdateKind::Kernel, false)
            .await
            .unwrap();

        assert_eq!(s.metadata().base().lock_comment, "");
    }

    /// A reload replacing a loaded template closes its hosts, so it warns
    /// about what they were left with like `unload` does.
    #[tokio::test]
    async fn load_update_reload_names_a_lock_left_on_a_replaced_host() {
        use crate::display::{ColorMode, CommandPromptDisplay};
        use mtui_hosts::{MockConnection, Target};
        use mtui_types::enums::TargetState;

        let tmp = tempfile::tempdir().unwrap();
        let rrid = "SUSE:Maintenance:24993:275518";
        let (_refhosts_dir, mut config) = config_with_path_refhosts();
        config.template_dir = tmp.path().to_path_buf();
        let _teregen = teregen_serving(&mut config, rrid, "maintenance").await;
        let buf = crate::commands::testkit::Buffer::new();
        let display = CommandPromptDisplay::with_sink(Box::new(buf.clone()), ColorMode::Never);
        let mut s = Session::with_display(config, false, display);
        seed_active_report(&mut s, rrid, &[], &[]);
        let mut down = Target::with_connection(
            "h1",
            TargetState::Enabled,
            Box::new(MockConnection::new("h1").inactive()),
        );
        down.lock("").await.expect("operation lock taken");
        s.targets_mut().add(down);

        let update = UpdateID::parse(rrid).unwrap();
        let loaded = s
            .load_update(&update, true, UpdateKind::Kernel, false)
            .await
            .unwrap();

        assert_eq!(loaded, rrid);
        assert!(
            buf.contents().contains(
                "warning: h1: operation lock not released (link down); unless the host \
                 reboots, it stays until it is older than [lock] stale_age or someone runs \
                 `unlock -t h1 -f` once the host is attached (`add_host -t h1` with \
                 no update loaded)"
            ),
            "{}",
            buf.contents()
        );
    }

    /// A reload whose loaded copy another call holds past the close budget is
    /// refused as busy and keeps that copy, rather than dropping it with its
    /// hosts unreleased.
    #[tokio::test]
    async fn load_update_reload_of_a_held_template_is_busy_and_keeps_the_loaded_copy() {
        use crate::template_registry::tests::{CLOSE_TIMEOUT_LOCK, CLOSE_TIMEOUT_MS};
        use std::sync::atomic::Ordering;

        let _budget = CLOSE_TIMEOUT_LOCK.lock().await;
        let tmp = tempfile::tempdir().unwrap();
        let rrid = "SUSE:Maintenance:24993:275518";
        let (_refhosts_dir, mut config) = config_with_path_refhosts();
        config.template_dir = tmp.path().to_path_buf();
        let _teregen = teregen_serving(&mut config, rrid, "maintenance").await;
        let mut s = Session::new(config, false);
        seed_active_report(&mut s, rrid, &[], &[]);
        s.release_active_guard();
        let loaded = s.templates.handle(rrid).expect("loaded");
        let held = Arc::clone(&loaded).lock_owned().await;

        CLOSE_TIMEOUT_MS.store(50, Ordering::SeqCst);
        let update = UpdateID::parse(rrid).unwrap();
        let got = s
            .load_update_reported(&update, true, UpdateKind::Auto, false)
            .await;
        CLOSE_TIMEOUT_MS.store(u64::MAX, Ordering::SeqCst);

        assert_eq!(got, Err(LoadStopped::Busy(rrid.to_owned())));
        assert_eq!(s.templates.len(), 1);
        assert!(
            Arc::ptr_eq(&loaded, &s.templates.handle(rrid).expect("still loaded")),
            "the loaded copy was replaced"
        );
        drop(held);
    }

    /// An unloadable RRID falls back to the null report: nothing registered,
    /// empty RRID returned.
    #[tokio::test]
    async fn load_update_missing_report_returns_empty_and_registers_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let (_refhosts_dir, mut config) = config_with_path_refhosts();
        config.template_dir = tmp.path().to_path_buf();
        let teregen = wiremock::MockServer::start().await;
        config.teregen_api_v2 = teregen.uri();
        let mut s = Session::new(config, false);

        let update = UpdateID::parse("SUSE:Maintenance:1:1").unwrap();
        let (loaded, reason) = s
            .load_update_reported(&update, true, UpdateKind::Auto, false)
            .await
            .unwrap();

        assert_eq!(loaded, "");
        assert!(s.templates.is_empty());
        let reason = reason.expect("a failed load should report a reason");
        assert!(
            reason.contains("no document yet"),
            "reason should name the underlying cause: {reason}"
        );
    }

    /// `set_workflow` mutates the active report's workflow mode.
    #[test]
    fn set_workflow_mutates_active_report() {
        let (_refhosts_dir, refhosts_config) = config_with_path_refhosts();
        let mut s = Session::new(refhosts_config, false);
        seed_active_report(&mut s, "SUSE:Maintenance:1:1", &[], &[]);
        assert_eq!(s.metadata().workflow(), Workflow::Manual);
        s.set_workflow(Workflow::Auto);
        assert_eq!(s.metadata().workflow(), Workflow::Auto);
    }

    /// With no guard held `set_workflow` must leave the `NullReport` sentinel
    /// alone and report `false`; with one it writes through (#484).
    #[test]
    fn set_workflow_with_no_active_report_does_not_mutate_sentinel() {
        let (_refhosts_dir, refhosts_config) = config_with_path_refhosts();
        let mut s = Session::new(refhosts_config, false);
        // No active report => null sentinel, default Manual.
        assert_eq!(s.metadata().workflow(), Workflow::Manual);
        // Attempt to set Auto with no active report must be a no-op.
        assert!(!s.set_workflow(Workflow::Auto));
        assert_eq!(
            s.metadata().workflow(),
            Workflow::Manual,
            "sentinel must not be mutated"
        );
        // Seed the sentinel off its default first, so the next no-op is a value
        // the write would visibly overwrite rather than Manual-over-Manual.
        s.metadata_mut().base_mut().workflow = Workflow::Auto;
        assert!(!s.set_workflow(Workflow::Manual));
        assert_eq!(
            s.metadata().workflow(),
            Workflow::Auto,
            "sentinel must not be mutated"
        );
        // With an active report, the mutation does apply.
        seed_active_report(&mut s, "SUSE:Maintenance:1:1", &[], &[]);
        assert_eq!(s.metadata().workflow(), Workflow::Manual, "precondition");
        assert!(s.set_workflow(Workflow::Auto));
        assert_eq!(s.metadata().workflow(), Workflow::Auto);
    }

    /// Connect seeds a host from the report targets matching its products: a
    /// plain-SLES base carrying the LTSS addon tracks the packages of a report
    /// whose only target is the LTSS product.
    #[tokio::test]
    async fn add_named_hosts_seeds_packages_from_the_hosts_matching_products() {
        let (_refhosts_dir, refhosts_config) = config_with_path_refhosts();
        let mut s = Session::new(refhosts_config, false);
        seed_active_report(&mut s, "SUSE:Maintenance:1:1", &[], &[]);
        let doc: mtui_types::report_document::ReportDocument =
            mtui_types::fixtures::MAINTENANCE_OBS.parse().unwrap();
        let mut ingested = mtui_testreport::TestReportBase::new(s.config.clone());
        mtui_testreport::apply_document(&mut ingested, &doc);
        {
            let base = s.metadata_mut().base_mut();
            base.packages = ingested.packages;
            base.host_packages = ingested.host_packages;
        }
        let product = |name: &str| {
            format!(
                "<product><name>{name}</name><baseversion>15</baseversion>\
                 <patchlevel>6</patchlevel><arch>s390x</arch></product>"
            )
            .into_bytes()
        };
        s.inject_mock_connection(
            "ltss.invalid",
            MockConnection::new("ltss.invalid")
                .with_listing("/etc/products.d", ["SLES.prod", "SLES-LTSS.prod"])
                .with_link("/etc/products.d/baseproduct", "SLES.prod")
                .with_file("/etc/products.d/SLES.prod", product("SLES"))
                .with_file("/etc/products.d/SLES-LTSS.prod", product("SLES-LTSS")),
        );

        let refused = s.add_named_hosts(vec!["ltss.invalid".to_owned()]).await;

        assert!(refused.is_empty(), "{refused:?}");
        let target = s.targets().get("ltss.invalid").expect("attached");
        assert_eq!(target.system().get_base().version, "15-SP6");
        let names: Vec<&str> = target.packages().iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["smc-tools", "smc-tools-completion"]);
    }

    /// A report whose version-keyed map alone is filled, even under the
    /// product-agnostic `"standard"` key, seeds no host.
    #[tokio::test]
    async fn add_named_hosts_seeds_nothing_from_the_version_map_alone() {
        use std::collections::HashMap;

        let (_refhosts_dir, refhosts_config) = config_with_path_refhosts();
        let mut s = Session::new(refhosts_config, false);
        seed_active_report(&mut s, "SUSE:Maintenance:1:1", &[], &[]);
        s.metadata_mut().base_mut().packages = HashMap::from([(
            "standard".to_owned(),
            HashMap::from([("examplepkg".to_owned(), "1.0-1.1".to_owned())]),
        )]);
        s.inject_mock_connection(
            "versionmap.invalid",
            MockConnection::new("versionmap.invalid")
                .with_listing("/etc/products.d", ["SLES.prod"])
                .with_link("/etc/products.d/baseproduct", "SLES.prod")
                .with_file(
                    "/etc/products.d/SLES.prod",
                    b"<product><name>SLES</name><baseversion>15</baseversion>\
                      <patchlevel>6</patchlevel><arch>x86_64</arch></product>"
                        .to_vec(),
                ),
        );

        let refused = s
            .add_named_hosts(vec!["versionmap.invalid".to_owned()])
            .await;

        assert!(refused.is_empty(), "{refused:?}");
        let target = s.targets().get("versionmap.invalid").expect("attached");
        assert!(target.packages().is_empty(), "{:?}", target.packages());
    }

    /// An unreachable host fails its live connect and is skipped, not added.
    #[tokio::test]
    async fn add_named_hosts_skips_unconnectable() {
        let (_refhosts_dir, refhosts_config) = config_with_path_refhosts();
        let mut s = Session::new(refhosts_config, false);
        seed_active_report(&mut s, "SUSE:Maintenance:1:1", &[], &[]);
        let arbiter = test_arbiter();
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        {
            let base = s.metadata_mut().base_mut();
            base.arbiter = Some(arbiter);
            base.owner = Some(owner.clone());
        }
        s.add_named_hosts(vec!["unreachable.invalid".to_owned()])
            .await;
        assert!(s.targets().is_empty());
    }

    /// A host already in the active group is warned about and dropped before the
    /// connect loop, leaving the group size unchanged.
    #[tokio::test]
    async fn add_named_hosts_skips_already_connected() {
        let (_refhosts_dir, refhosts_config) = config_with_path_refhosts();
        let mut s = Session::new(refhosts_config, false);
        seed_active_report(&mut s, "SUSE:Maintenance:1:1", &[], &[]);
        s.targets_mut().add(mock_target("refhost.example"));
        assert_eq!(s.targets().len(), 1);
        assert!(s.targets().contains("refhost.example"));

        s.add_named_hosts(vec!["refhost.example".to_owned()]).await;

        assert_eq!(
            s.targets().len(),
            1,
            "already-connected host must not be re-added"
        );
    }

    /// `claim_named` records free hosts as pool claims and refuses foreign-held
    /// ones with their holder named.
    #[test]
    fn claim_named_claims_free_and_refuses_held() {
        use mtui_hosts::HostArbiter;

        let arbiter = HostArbiter::new();
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        let other: Owner = ("reg".to_owned(), "SUSE:Maintenance:2:2".to_owned());
        assert!(arbiter.try_acquire("held", &other));
        let mut claims = std::collections::HashSet::new();

        let (claiming, refused) = Session::claim_named(
            &arbiter,
            &owner,
            &mut claims,
            vec!["free".to_owned(), "held".to_owned()],
        );

        assert_eq!(claiming, ["free"]);
        assert!(claims.contains("free"));
        assert!(!claims.contains("held"));
        assert_eq!(arbiter.owner_of("free"), Some(owner));
        assert_eq!(refused.len(), 1);
        assert_eq!(refused[0].0, "held");
        assert!(
            matches!(&refused[0].1, HostFailure::HeldHere(Some(rrid)) if rrid == "SUSE:Maintenance:2:2"),
            "{:?}",
            refused[0].1
        );
    }

    /// Claiming is idempotent for hosts this owner already holds.
    #[test]
    fn claim_named_keeps_own_holds() {
        use mtui_hosts::HostArbiter;

        let arbiter = HostArbiter::new();
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        assert!(arbiter.try_acquire("mine", &owner));
        let mut claims = std::collections::HashSet::from(["mine".to_owned()]);

        let (claiming, refused) =
            Session::claim_named(&arbiter, &owner, &mut claims, vec!["mine".to_owned()]);

        assert_eq!(claiming, ["mine"]);
        assert!(refused.is_empty());
    }

    /// A named host held by another template is refused before any connect:
    /// nothing attaches, nothing is claimed, and the holder is named.
    #[tokio::test]
    async fn add_named_hosts_refuses_foreign_held_host() {
        let (_refhosts_dir, refhosts_config) = config_with_path_refhosts();
        let mut s = Session::new(refhosts_config, false);
        seed_active_report(&mut s, "SUSE:Maintenance:1:1", &[], &[]);
        let arbiter = test_arbiter();
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        let other: Owner = ("reg".to_owned(), "SUSE:Maintenance:2:2".to_owned());
        {
            let base = s.metadata_mut().base_mut();
            base.arbiter = Some(arbiter);
            base.owner = Some(owner);
        }
        assert!(arbiter.try_acquire("h1", &other));

        let refused = s.add_named_hosts(vec!["h1".to_owned()]).await;

        assert!(s.targets().is_empty());
        assert_eq!(refused.len(), 1);
        assert_eq!(refused[0].0, "h1");
        assert!(
            matches!(&refused[0].1, HostFailure::HeldHere(Some(rrid)) if rrid == "SUSE:Maintenance:2:2"),
            "{:?}",
            refused[0].1
        );
        assert!(!s.metadata().base().pool_claims.contains("h1"));
        assert_eq!(arbiter.owner_of("h1"), Some(other));
    }

    /// A named host that fails to connect keeps neither its pool claim nor
    /// its in-process claim, and its failure comes back with its reason.
    #[tokio::test]
    async fn add_named_hosts_releases_failed_claims() {
        let (_refhosts_dir, refhosts_config) = config_with_path_refhosts();
        let mut s = Session::new(refhosts_config, false);
        seed_active_report(&mut s, "SUSE:Maintenance:1:1", &[], &[]);
        let arbiter = test_arbiter();
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        {
            let base = s.metadata_mut().base_mut();
            base.arbiter = Some(arbiter);
            base.owner = Some(owner.clone());
        }

        let refused = s
            .add_named_hosts(vec!["unreachable.invalid".to_owned()])
            .await;

        assert_eq!(
            refused,
            vec![("unreachable.invalid".to_owned(), HostFailure::Unreachable)]
        );
        assert!(s.targets().is_empty());
        assert!(
            !s.metadata()
                .base()
                .pool_claims
                .contains("unreachable.invalid")
        );
        assert_eq!(arbiter.owner_of("unreachable.invalid"), None);
    }

    /// A named host whose remote pool claim another RRID holds is refused
    /// with its holder named instead of vanishing into a plain skip.
    #[tokio::test]
    async fn add_named_hosts_names_remote_holder() {
        let (_refhosts_dir, refhosts_config) = config_with_path_refhosts();
        let mut s = Session::new(refhosts_config, false);
        seed_active_report(&mut s, "SUSE:Maintenance:1:1", &[], &[]);
        let arbiter = test_arbiter();
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        {
            let base = s.metadata_mut().base_mut();
            base.arbiter = Some(arbiter);
            base.owner = Some(owner.clone());
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let foreign =
            format!("{now}:otheruser:99:mtui pool SUSE:Maintenance:2:2 [bob]").into_bytes();
        s.inject_mock_connection(
            "remote-held.invalid",
            crate::commands::testkit::product_host("remote-held.invalid", "SLES", "15", "6", false)
                .with_file(mtui_hosts::POOL_LOCK_PATH, foreign),
        );

        let refused = s
            .add_named_hosts(vec!["remote-held.invalid".to_owned()])
            .await;

        assert!(s.targets().is_empty());
        assert_eq!(
            refused,
            vec![(
                "remote-held.invalid".to_owned(),
                HostFailure::ClaimedBy(Some("SUSE:Maintenance:2:2".to_owned())),
            )]
        );
        assert!(
            !s.metadata()
                .base()
                .pool_claims
                .contains("remote-held.invalid")
        );
        assert_eq!(arbiter.owner_of("remote-held.invalid"), None);
        assert!(s.metadata().base().take_unattached().is_empty());
    }

    /// A failed connect drops only the claims this call took: a claim the
    /// owner held before the call (e.g. from an earlier pool selection) stays.
    #[tokio::test]
    async fn add_named_hosts_keeps_preexisting_claim_on_failure() {
        let (_refhosts_dir, refhosts_config) = config_with_path_refhosts();
        let mut s = Session::new(refhosts_config, false);
        seed_active_report(&mut s, "SUSE:Maintenance:1:1", &[], &[]);
        let arbiter = test_arbiter();
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        assert!(arbiter.try_acquire("preheld.invalid", &owner));
        {
            let base = s.metadata_mut().base_mut();
            base.arbiter = Some(arbiter);
            base.owner = Some(owner.clone());
            base.pool_claims.insert("preheld.invalid".to_owned());
        }

        let refused = s.add_named_hosts(vec!["preheld.invalid".to_owned()]).await;

        assert!(s.targets().is_empty());
        assert_eq!(
            refused,
            vec![("preheld.invalid".to_owned(), HostFailure::Unreachable)]
        );
        assert!(
            s.metadata().base().pool_claims.contains("preheld.invalid"),
            "a claim held before the call must survive its failed connect"
        );
        assert_eq!(arbiter.owner_of("preheld.invalid"), Some(owner));
    }

    /// Testplatforms resolve via the offline `path` resolver and are then
    /// connected; the unreachable fixture hosts are skipped, but the resolution
    /// path is exercised.
    #[tokio::test]
    async fn add_testplatform_hosts_resolves_and_connects() {
        let (_refhosts_dir, refhosts_config) = config_with_unreachable_refhosts("session-resolves");
        let mut s = Session::new(refhosts_config, false);
        seed_active_report(
            &mut s,
            "SUSE:Maintenance:1:1",
            &[],
            &["base=sles(major=15,minor=5);arch=[x86_64]"],
        );
        s.add_testplatform_hosts().await;
        assert!(s.targets().is_empty());
    }

    /// With no testplatforms, `add_testplatform_hosts` is a no-op.
    #[tokio::test]
    async fn add_testplatform_hosts_no_testplatforms_is_noop() {
        let (_refhosts_dir, refhosts_config) = config_with_path_refhosts();
        let mut s = Session::new(refhosts_config, false);
        seed_active_report(&mut s, "SUSE:Maintenance:1:1", &[], &[]);
        s.add_testplatform_hosts().await;
        assert!(s.targets().is_empty());
    }

    /// Regression (spinner invisible during `update`): `take_targets` /
    /// `split_targets` must propagate the session's `is_repl` to the taken group
    /// and both split halves, or the fan-out spinner/prompt seam is silently
    /// suppressed on the perform_* path.
    #[tokio::test]
    async fn take_and_split_targets_propagate_session_is_repl() {
        let (_refhosts_dir, refhosts_config) = config_with_path_refhosts();
        let mut s = Session::new(refhosts_config, true);
        seed_active_report(&mut s, "SUSE:Maintenance:1:1", &[], &[]);
        // The load-time reconcile `make_testreport` performs.
        s.targets_mut().set_is_repl(true);
        s.targets_mut().add(mock_target("refhost.example"));

        let taken = s.take_targets();
        assert!(
            taken.is_repl(),
            "take_targets must hand back an is_repl=true group"
        );
        s.restore_targets(taken);

        let split = s.split_targets(None, true).expect("split");
        assert!(
            split.selected.is_repl(),
            "split selected half must be is_repl"
        );
        assert!(
            split.remainder.is_repl(),
            "split remainder half must be is_repl"
        );
        drop(split);
        assert!(s.targets().is_repl(), "the restored group must be is_repl");
    }

    /// A mock-backed, already-connected [`Target`]: the seam the connect loop
    /// reaches once `Target::connect` short-circuits.
    fn mock_target(host: &str) -> Target {
        crate::commands::testkit::target_with(host, |c| c)
    }

    /// `autolock_target` locks a freshly connected host with the PI comment when
    /// a `lock_comment` is active.
    #[tokio::test]
    async fn autolock_target_locks_when_comment_set() {
        let mut t = mock_target("refhost.example");
        assert!(!t.is_locked().await.expect("is_locked before"));
        Session::autolock_target(&mut t, "mtui pool SUSE:Maintenance:1:1 alice").await;
        assert!(
            t.is_locked().await.expect("is_locked after"),
            "host should be locked after autolock with a non-empty comment"
        );
    }

    /// With an empty `lock_comment` (no PI assignment active), `autolock_target`
    /// is a no-op: the host is left unlocked.
    #[tokio::test]
    async fn autolock_target_noop_when_comment_empty() {
        let mut t = mock_target("refhost.example");
        Session::autolock_target(&mut t, "").await;
        assert!(
            !t.is_locked().await.expect("is_locked"),
            "host must not be locked when no PI assignment is active"
        );
    }

    /// A host locked by another owner is left as-is: the foreign
    /// [`HostError::TargetLocked`] is suppressed.
    #[tokio::test]
    async fn autolock_target_suppresses_foreign_lock() {
        // A fresh foreign lock file (huge future pid, distinct user) so the
        // mock's lock read sees another owner and refuses to relock.
        let conn = MockConnection::new("refhost.example").with_file(
            "/var/lock/mtui.lock",
            format!("{}:someone-else:2147483647", i64::MAX),
        );
        let mut t =
            Target::with_connection("refhost.example", TargetState::Enabled, Box::new(conn));
        Session::autolock_target(&mut t, "mtui pool SUSE:Maintenance:1:1 alice").await;
    }

    /// A pool-claimed host under a non-empty `lock_comment` holds **both** the
    /// pool claim and the operation lock, pinning that the two branches are
    /// sequential rather than the `if/else` that left a pool host never
    /// PI-locked.
    #[tokio::test]
    async fn lock_connected_target_pool_claim_and_pi_lock_are_not_exclusive() {
        let mut t = mock_target("refhost.example");
        let ok = Session::lock_connected_target(
            &mut t,
            "refhost.example",
            "SUSE:Maintenance:1:1",
            "testing of SUSE:Maintenance:1:1",
            true, // is_pool_claim
        )
        .await;
        assert_eq!(ok, Ok(None), "a free host must be claimable");
        assert!(
            t.is_locked().await.expect("is_locked"),
            "a pool-claimed host must also hold the PI operation lock"
        );
    }

    /// Losing the remote claim race names the RRID that holds it.
    #[tokio::test]
    async fn lock_connected_target_names_the_remote_claimant() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let foreign =
            format!("{now}:otheruser:99:mtui pool SUSE:Maintenance:9:9 [bob]").into_bytes();
        let conn = MockConnection::new("h1").with_file(mtui_hosts::POOL_LOCK_PATH, foreign);
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_rrid("SUSE:Maintenance:1:1");

        let res =
            Session::lock_connected_target(&mut t, "h1", "SUSE:Maintenance:1:1", "", true).await;

        assert_eq!(
            res,
            Err(HostFailure::ClaimedBy(Some(
                "SUSE:Maintenance:9:9".to_owned()
            )))
        );
    }

    #[tokio::test]
    async fn a_failed_claim_is_one_line_with_its_left_file_apart() {
        let path = mtui_hosts::POOL_LOCK_PATH;
        let conn = MockConnection::new("h1\nh9: ok")
            .with_exclusive_write_left_empty(path)
            .with_mtime(path, 1)
            .failing_sftp_remove();
        let mut target = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));

        let failure = Session::lock_connected_target(&mut target, "h1", "R", "", true)
            .await
            .unwrap_err();

        assert!(!failure.is_refusal());
        let HostFailure::ClaimFailed { error, left } = failure else {
            panic!("{failure:?}");
        };
        assert!(
            error.ends_with(" failed: scripted write failure"),
            "{error}"
        );
        assert!(
            left.starts_with("; the file may still be there ("),
            "{left}"
        );
        assert!(
            !error.contains('\n') && !left.contains('\n'),
            "{error}{left}"
        );
    }

    /// Longer than the limit on a host's text, and none of it is that: a cut
    /// would take the advice.
    #[tokio::test]
    async fn a_failed_claim_keeps_the_whole_advice_on_a_damaged_claim_file() {
        let path = mtui_hosts::POOL_LOCK_PATH;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let conn = MockConnection::new("h1")
            .with_file(path, b"garbage".to_vec())
            .with_host_time(now)
            .with_mtime(path, now - 60);
        let mut target = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));

        let failure = Session::lock_connected_target(&mut target, "h1", "R", "", true)
            .await
            .unwrap_err();

        let line = failure.render();
        assert!(line.chars().count() > MESSAGE_LIMIT, "{line}");
        assert!(
            line.contains("`unlock -t h1 --pool --force` removes it once the host is attached")
                && line.ends_with("older than `[lock] pool_stale_age`"),
            "{line}"
        );
    }

    /// A remote claim whose comment is not a pool stamp names no RRID, so the
    /// refusal degrades to "claimed remotely" rather than "claimed by ".
    #[tokio::test]
    async fn lock_connected_target_empty_holder_degrades_to_claimed_remotely() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let foreign = format!("{now}:otheruser:99:manual reservation").into_bytes();
        let conn = MockConnection::new("h1").with_file(mtui_hosts::POOL_LOCK_PATH, foreign);
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_rrid("SUSE:Maintenance:1:1");

        let res =
            Session::lock_connected_target(&mut t, "h1", "SUSE:Maintenance:1:1", "", true).await;

        assert_eq!(res, Err(HostFailure::ClaimedBy(None)));
    }

    // --- product-drift verification -----

    use mtui_types::system::{System, SystemProduct};
    use mtui_types::{Host, Product};
    use std::collections::BTreeSet;

    /// A [`Target`] carrying a detected [`System`] (base product + addons).
    fn mock_target_with_system(
        host: &str,
        base: SystemProduct,
        addons: &[SystemProduct],
    ) -> Target {
        let mut t = mock_target(host);
        let addons: BTreeSet<SystemProduct> = addons.iter().cloned().collect();
        t.set_system(System::new(base, addons, false), false);
        t
    }

    /// A single-row refhosts store: host `name`, sles `major.minor` on `arch`.
    fn store_with_sles(name: &str, major: u64, minor: u64, arch: &str) -> Refhosts {
        use mtui_types::version::{Version, VersionField};
        Refhosts::from_hosts(vec![Host {
            name: name.to_owned(),
            arch: arch.to_owned(),
            product: Product {
                name: "sles".to_owned(),
                version: Some(Version::new(major, Some(VersionField::Num(minor)))),
            },
            addons: Vec::new(),
        }])
    }

    /// Matching products yield no warnings (`None` clears any stale entry).
    #[test]
    fn verify_target_products_none_on_match() {
        let store = store_with_sles("host.example", 15, 5, "x86_64");
        let t = mock_target_with_system(
            "host.example",
            SystemProduct::new("sles", "15.5", "x86_64"),
            &[],
        );
        assert!(Session::verify_target_products(Some(&store), &t).is_none());
    }

    /// A host whose base product drifts from its row yields warning lines.
    #[test]
    fn verify_target_products_reports_base_drift() {
        let store = store_with_sles("host.example", 15, 5, "x86_64");
        let t = mock_target_with_system(
            "host.example",
            SystemProduct::new("sles", "15.4", "x86_64"),
            &[],
        );
        let lines =
            Session::verify_target_products(Some(&store), &t).expect("drift should be reported");
        assert!(!lines.is_empty());
        assert!(
            lines.iter().any(|l| l.contains("base product mismatch")),
            "expected a base-product mismatch line, got {lines:?}"
        );
    }

    /// A host absent from `refhosts.yml` is skipped silently (`None`).
    #[test]
    fn verify_target_products_none_when_host_absent() {
        let store = store_with_sles("other.example", 15, 5, "x86_64");
        let t = mock_target_with_system(
            "host.example",
            SystemProduct::new("sles", "15.5", "x86_64"),
            &[],
        );
        assert!(Session::verify_target_products(Some(&store), &t).is_none());
    }

    /// A `None` store (refhosts unavailable) disables the check entirely.
    #[test]
    fn verify_target_products_none_when_store_missing() {
        let t = mock_target_with_system(
            "host.example",
            SystemProduct::new("sles", "15.4", "x86_64"),
            &[],
        );
        assert!(Session::verify_target_products(None, &t).is_none());
    }

    /// The `qa` addon is always ignored (inside `compare`), so a host carrying
    /// only an extra `qa` over its row still matches.
    #[test]
    fn verify_target_products_ignores_qa_addon() {
        let store = store_with_sles("host.example", 15, 5, "x86_64");
        let t = mock_target_with_system(
            "host.example",
            SystemProduct::new("sles", "15.5", "x86_64"),
            &[SystemProduct::new("qa", "15.5", "x86_64")],
        );
        assert!(
            Session::verify_target_products(Some(&store), &t).is_none(),
            "qa addon must not be treated as drift"
        );
    }

    #[test]
    fn product_drift_shows_hostile_products_as_one_bounded_line() {
        use crate::commands::testkit::log_capture;
        use mtui_types::fixtures::{hostile_field, hostile_field_shown};
        let store = store_with_sles("host.example", 15, 5, "x86_64");
        let product =
            |arch: &str| SystemProduct::new(hostile_field("SLES"), hostile_field("SLES"), arch);
        let t = mock_target_with_system(
            "host.example",
            product(&hostile_field("SLES")),
            &[product("x86_64")],
        );
        let (mut s, buf) = history_session(Config::default());

        log_capture::start();
        let lines = Session::verify_target_products(Some(&store), &t).expect("drift");
        let logged: Vec<String> = log_capture::take()
            .into_iter()
            .filter_map(|e| e.message)
            .collect();
        s.apply_product_warnings(vec![("host.example".to_owned(), Some(lines))]);

        let shown = hostile_field_shown("SLES");
        let expected = [
            format!(
                "base product mismatch: name \"{shown}\" != \"sles\" (metadata); \
                 version \"{shown}\" != \"15.5\" (metadata); \
                 arch \"{shown}\" != \"x86_64\" (metadata)"
            ),
            format!("addons installed but not in metadata: {shown} {shown}"),
        ];
        assert_eq!(
            buf.contents(),
            format!(
                "host.example: products differ from refhosts.yml metadata:\n  - {}\n  - {}\n",
                expected[0], expected[1]
            )
        );
        assert_eq!(
            logged,
            expected.map(|line| format!("products differ from refhosts.yml metadata: {line}"))
        );
    }

    #[test]
    fn an_unseeded_hosts_system_is_logged_as_one_bounded_line() {
        use crate::commands::testkit::{hostile_host, hostile_system_shown, log_capture};
        let mut t = hostile_host("h1", "");
        let meta = PackageMeta::of(&mtui_testreport::TestReportBase::new(Config::default()));

        log_capture::start();
        meta.reseed(&mut t);
        let events: Vec<String> = log_capture::take().into_iter().map(|e| e.fields).collect();

        assert_eq!(
            events,
            [format!(
                " message=report metadata names no packages for this host's products; \
                 package list not seeded — version checks cannot run host=h1 system={}",
                hostile_system_shown()
            )]
        );
    }

    /// `apply_product_warnings` records drift under the hostname and clears a
    /// stale entry for a host that now matches.
    #[test]
    fn apply_product_warnings_records_and_clears() {
        let (_refhosts_dir, refhosts_config) = config_with_path_refhosts();
        let mut s = Session::new(refhosts_config, false);
        seed_active_report(&mut s, "SUSE:Maintenance:1:1", &[], &[]);
        // A stale entry the later match must clear.
        s.metadata_mut()
            .base_mut()
            .product_warnings
            .insert("stale.example".to_owned(), vec!["old".to_owned()]);

        s.apply_product_warnings(vec![
            (
                "drift.example".to_owned(),
                Some(vec!["base product mismatch: x".to_owned()]),
            ),
            ("stale.example".to_owned(), None),
        ]);

        let base = s.metadata().base();
        assert_eq!(
            base.product_warnings
                .get("drift.example")
                .map(Vec::as_slice),
            Some(["base product mismatch: x".to_owned()].as_slice())
        );
        assert!(
            !base.product_warnings.contains_key("stale.example"),
            "a matching host must clear its stale product_warnings entry"
        );
    }

    // --- pool selection ----------------------------------------------------

    use mtui_types::version::{Version, VersionField};

    /// A refhosts store with several `sles major.minor arch` hosts (no addons).
    fn multi_host_store(rows: &[(&str, u64, u64, &str)]) -> Refhosts {
        Refhosts::from_hosts(
            rows.iter()
                .map(|(name, major, minor, arch)| Host {
                    name: (*name).to_owned(),
                    arch: (*arch).to_owned(),
                    product: Product {
                        name: "sles".to_owned(),
                        version: Some(Version::new(*major, Some(VersionField::Num(*minor)))),
                    },
                    addons: Vec::new(),
                })
                .collect(),
        )
    }

    /// A leaked, empty process-local arbiter: the `&'static` the pool API
    /// expects, without touching the shared global singleton.
    fn test_arbiter() -> &'static HostArbiter {
        Box::leak(Box::new(HostArbiter::new()))
    }

    /// Identity shuffle so pool selection is deterministic in tests.
    fn no_shuffle(_c: &mut [String]) {}

    /// Interchangeable hosts (same requested slot) collapse to one arbiter-chosen
    /// host; distinct arches stay distinct slots.
    #[tokio::test]
    async fn pool_select_one_host_per_requested_slot() {
        let store = multi_host_store(&[
            ("x86-a", 15, 5, "x86_64"),
            ("x86-b", 15, 5, "x86_64"),
            ("ppc-a", 15, 5, "ppc64le"),
        ]);
        let arbiter = test_arbiter();
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        let tps = vec!["base=sles(major=15,minor=5);arch=[x86_64,ppc64le]".to_owned()];

        let (chosen, slot_candidates, unserved) = Session::pool_select(
            &store,
            &tps,
            arbiter,
            &owner,
            &mut Default::default(),
            0,
            0,
            no_shuffle,
        )
        .await;

        assert_eq!(
            chosen.len(),
            2,
            "expected one host per slot, got {chosen:?}"
        );
        assert_eq!(unserved, Vec::new(), "every requested arch is covered");
        assert_eq!(slot_candidates.len(), 2, "two distinct slots recorded");
        let x86_slot = slot_candidates
            .values()
            .find(|c| c.contains(&"x86-a".to_owned()) || c.contains(&"x86-b".to_owned()))
            .expect("x86 slot present");
        assert_eq!(
            x86_slot.len(),
            2,
            "both x86 hosts kept as backup candidates"
        );
        // Deterministic shuffle → first candidate per slot.
        assert!(chosen.contains(&"x86-a".to_owned()));
        assert!(chosen.contains(&"ppc-a".to_owned()));
    }

    /// A slot already held by this owner (across testplatforms) is not
    /// re-claimed — the arbiter hands out one host per owner per slot.
    #[tokio::test]
    async fn pool_select_skips_slot_owner_already_holds() {
        let store = multi_host_store(&[("x86-a", 15, 5, "x86_64"), ("x86-b", 15, 5, "x86_64")]);
        let arbiter = test_arbiter();
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        // Pre-claim one candidate of the (only) slot for this owner.
        assert!(arbiter.try_acquire("x86-a", &owner));
        let tps = vec!["base=sles(major=15,minor=5);arch=[x86_64]".to_owned()];

        let (chosen, _, _) = Session::pool_select(
            &store,
            &tps,
            arbiter,
            &owner,
            &mut Default::default(),
            0,
            0,
            no_shuffle,
        )
        .await;

        assert!(
            chosen.is_empty(),
            "owner already holds the slot; no new claim expected, got {chosen:?}"
        );
    }

    /// A slot whose every candidate is held by a *different* owner yields no
    /// host (fail-fast with wait=0), and is warned about — not connected.
    #[tokio::test]
    async fn pool_select_no_free_host_when_all_busy() {
        let store = multi_host_store(&[("x86-a", 15, 5, "x86_64"), ("x86-b", 15, 5, "x86_64")]);
        let arbiter = test_arbiter();
        let mine: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        let other: Owner = ("reg".to_owned(), "SUSE:Maintenance:2:2".to_owned());
        // Another owner holds both candidates.
        assert!(arbiter.try_acquire("x86-a", &other));
        // The same update in another session is not the caller's own.
        let elsewhere: Owner = ("theirs".to_owned(), mine.1.clone());
        assert!(arbiter.try_acquire("x86-b", &elsewhere));
        let tps = vec!["base=sles(major=15,minor=5);arch=[x86_64]".to_owned()];

        let (chosen, slot_candidates, unserved) = Session::pool_select(
            &store,
            &tps,
            arbiter,
            &mine,
            &mut Default::default(),
            0,
            0,
            no_shuffle,
        )
        .await;

        assert!(chosen.is_empty(), "all candidates busy → no claim");
        // Candidates are still recorded (for backup once one frees up).
        assert_eq!(slot_candidates.len(), 1);
        let slot = slot_candidates.keys().next().unwrap().clone();
        assert_eq!(
            unserved,
            vec![Unserved::Busy {
                slot,
                holders: vec![
                    ("x86-a".to_owned(), "SUSE:Maintenance:2:2".to_owned()),
                    (
                        "x86-b".to_owned(),
                        "another session's SUSE:Maintenance:1:1".to_owned()
                    ),
                ],
                shared: Vec::new(),
            }]
        );
    }

    /// A testplatform no refhost matches is named, not just logged.
    #[tokio::test]
    async fn pool_select_names_testplatform_without_refhost() {
        let store = multi_host_store(&[("x86-a", 15, 5, "x86_64")]);
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        let tps = vec!["base=sles(major=12,minor=5);arch=[x86_64]".to_owned()];

        let (chosen, slot_candidates, unserved) = Session::pool_select(
            &store,
            &tps,
            test_arbiter(),
            &owner,
            &mut Default::default(),
            0,
            0,
            no_shuffle,
        )
        .await;

        assert!(chosen.is_empty() && slot_candidates.is_empty());
        assert_eq!(unserved, vec![Unserved::NoRefhost { tp: tps[0].clone() }]);
    }

    /// An arch of a matched testplatform that no host covers is named too.
    #[tokio::test]
    async fn pool_select_names_arch_without_refhost() {
        let store = multi_host_store(&[("x86-a", 15, 5, "x86_64")]);
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        let tps = vec!["base=sles(major=15,minor=5);arch=[x86_64,s390x]".to_owned()];

        let (chosen, _, unserved) = Session::pool_select(
            &store,
            &tps,
            test_arbiter(),
            &owner,
            &mut Default::default(),
            0,
            0,
            no_shuffle,
        )
        .await;

        assert_eq!(chosen, vec!["x86-a".to_owned()]);
        assert_eq!(
            unserved,
            vec![Unserved::NoArchRefhost {
                tp: tps[0].clone(),
                arch: "s390x".to_owned(),
            }]
        );
    }

    /// A repeated arch is reported once.
    #[tokio::test]
    async fn pool_select_names_repeated_uncovered_arch_once() {
        let store = multi_host_store(&[("x86-a", 15, 5, "x86_64")]);
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        let tps = vec!["base=sles(major=15,minor=5);arch=[x86_64,s390x,s390x]".to_owned()];

        let (_, _, unserved) = Session::pool_select(
            &store,
            &tps,
            test_arbiter(),
            &owner,
            &mut Default::default(),
            0,
            0,
            no_shuffle,
        )
        .await;

        assert_eq!(
            unserved,
            vec![Unserved::NoArchRefhost {
                tp: tps[0].clone(),
                arch: "s390x".to_owned(),
            }]
        );
    }

    /// `arch=[]` requests any arch, so no arch can be left uncovered.
    #[tokio::test]
    async fn pool_select_any_arch_testplatform_names_no_arch() {
        let store = multi_host_store(&[("x86-a", 15, 5, "x86_64")]);
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        let tps = vec!["base=sles(major=15,minor=5);arch=[]".to_owned()];

        let (chosen, _, unserved) = Session::pool_select(
            &store,
            &tps,
            test_arbiter(),
            &owner,
            &mut Default::default(),
            0,
            0,
            no_shuffle,
        )
        .await;

        assert_eq!(chosen, vec!["x86-a".to_owned()]);
        assert_eq!(unserved, Vec::new());
    }

    /// Per testplatform, in testplatform order: its uncovered arches in
    /// requested order, then its busy slots.
    #[tokio::test]
    async fn pool_select_orders_uncovered_arches_per_testplatform() {
        let store = multi_host_store(&[("x86-a", 15, 5, "x86_64")]);
        let arbiter = test_arbiter();
        let mine: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        let other: Owner = ("reg".to_owned(), "SUSE:Maintenance:2:2".to_owned());
        assert!(arbiter.try_acquire("x86-a", &other));
        let tps = vec![
            "base=sles(major=15,minor=5);arch=[s390x,x86_64,aarch64]".to_owned(),
            "base=sles(major=12,minor=5);arch=[x86_64]".to_owned(),
        ];

        let (_, slot_candidates, unserved) = Session::pool_select(
            &store,
            &tps,
            arbiter,
            &mine,
            &mut Default::default(),
            0,
            0,
            no_shuffle,
        )
        .await;

        let slot = slot_candidates.keys().next().unwrap().clone();
        assert_eq!(
            unserved,
            vec![
                Unserved::NoArchRefhost {
                    tp: tps[0].clone(),
                    arch: "s390x".to_owned(),
                },
                Unserved::NoArchRefhost {
                    tp: tps[0].clone(),
                    arch: "aarch64".to_owned(),
                },
                Unserved::Busy {
                    slot,
                    holders: vec![("x86-a".to_owned(), "SUSE:Maintenance:2:2".to_owned())],
                    shared: Vec::new(),
                },
                Unserved::NoRefhost { tp: tps[1].clone() },
            ]
        );
    }

    /// Hosts are claimed in the order their slots first appear in the
    /// `search_pool_by_query` output (arch fan-out order). Guards against an
    /// accidental switch to an unordered map.
    #[tokio::test]
    async fn pool_select_preserves_first_seen_slot_order() {
        // Both the store rows and the arch list lead with ppc, so the first-seen
        // slot order is ppc → x86, not alphabetical.
        let store = multi_host_store(&[
            ("ppc-a", 15, 5, "ppc64le"),
            ("x86-a", 15, 5, "x86_64"),
            ("ppc-b", 15, 5, "ppc64le"),
            ("x86-b", 15, 5, "x86_64"),
        ]);
        let arbiter = test_arbiter();
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        let tps = vec!["base=sles(major=15,minor=5);arch=[ppc64le,x86_64]".to_owned()];

        let (chosen, slot_candidates, _) = Session::pool_select(
            &store,
            &tps,
            arbiter,
            &owner,
            &mut Default::default(),
            0,
            0,
            no_shuffle,
        )
        .await;

        assert_eq!(
            chosen,
            vec!["ppc-a".to_owned(), "x86-a".to_owned()],
            "chosen hosts must follow first-seen slot order"
        );
        assert_eq!(slot_candidates.len(), 2, "two distinct arch slots");
    }

    /// An x86_64 `SLE_HPC 15-SP5` host carrying the `SLES-LTSS 15-SP5` addon
    /// (`hpc`), and `SLES 15-SP5` hosts carrying the same addon (`ltss`).
    fn hpc_ltss_store(hpc: &[&str], ltss: &[&str]) -> Refhosts {
        let sp5 = || Some(Version::new(15, Some(VersionField::Text("SP5".to_owned()))));
        let row = |name: &str, base: &str| Host {
            name: name.to_owned(),
            arch: "x86_64".to_owned(),
            product: Product {
                name: base.to_owned(),
                version: sp5(),
            },
            addons: vec![mtui_types::Addon {
                name: "SLES-LTSS".to_owned(),
                version: sp5(),
            }],
        };
        Refhosts::from_hosts(
            hpc.iter()
                .map(|n| row(n, "SLE_HPC"))
                .chain(ltss.iter().map(|n| row(n, "SLES")))
                .collect(),
        )
    }

    const HPC_TP: &str = "base=SLE_HPC(major=15,minor=SP5);arch=[x86_64]";
    const LTSS_TP: &str = "base=SLES-LTSS(major=15,minor=SP5);arch=[x86_64]";
    const HPC_SLOT: &str = "SLE_HPC|15-SP5|x86_64|";
    const LTSS_SLOT: &str = "SLES-LTSS|15-SP5|x86_64|";
    const SLES_TP: &str = "base=SLES(major=15,minor=SP5);arch=[x86_64]";
    const SLES_SLOT: &str = "SLES|15-SP5|x86_64|";

    /// A host drawn for one slot does not also serve a later slot it matches:
    /// that slot draws its own free candidate.
    #[tokio::test]
    async fn pool_select_host_taken_by_earlier_slot_leaves_later_slot_its_own() {
        let store = hpc_ltss_store(&["h1.example.com"], &["h2.example.com"]);
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        let tps = vec![HPC_TP.to_owned(), LTSS_TP.to_owned()];

        let (chosen, _, unserved) = Session::pool_select(
            &store,
            &tps,
            test_arbiter(),
            &owner,
            &mut Default::default(),
            0,
            0,
            no_shuffle,
        )
        .await;

        assert_eq!(chosen, vec!["h1.example.com", "h2.example.com"]);
        assert_eq!(unserved, Vec::new());
    }

    /// Among equally needed candidates, the one an earlier slot took this call
    /// is not drawn again.
    #[tokio::test]
    async fn pool_select_does_not_redraw_host_taken_this_call() {
        let store = hpc_ltss_store(&["h1.example.com", "h2.example.com"], &[]);
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        let tps = vec![HPC_TP.to_owned(), LTSS_TP.to_owned()];

        let (chosen, _, unserved) = Session::pool_select(
            &store,
            &tps,
            test_arbiter(),
            &owner,
            &mut Default::default(),
            0,
            0,
            no_shuffle,
        )
        .await;

        assert_eq!(chosen, vec!["h1.example.com", "h2.example.com"]);
        assert_eq!(unserved, Vec::new());
    }

    /// The earlier slot leaves the host a later slot can only get there, even
    /// when that host comes first among its own candidates.
    #[tokio::test]
    async fn pool_select_earlier_slot_prefers_a_host_no_other_slot_needs() {
        let store = hpc_ltss_store(&["h1.example.com"], &["h2.example.com"]);
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        let tps = vec![LTSS_TP.to_owned(), HPC_TP.to_owned()];

        let (chosen, _, unserved) = Session::pool_select(
            &store,
            &tps,
            test_arbiter(),
            &owner,
            &mut Default::default(),
            0,
            0,
            no_shuffle,
        )
        .await;

        assert_eq!(chosen, vec!["h2.example.com", "h1.example.com"]);
        assert_eq!(unserved, Vec::new());
    }

    /// A candidate no other slot needs is drawn ahead of a shared one that
    /// comes first, so the shared host stays free when every slot has its own.
    #[tokio::test]
    async fn pool_select_draws_private_candidates_and_leaves_the_shared_one() {
        let sp5 = || Some(Version::new(15, Some(VersionField::Text("SP5".to_owned()))));
        let row = |name: &str, addons: &[&str]| Host {
            name: name.to_owned(),
            arch: "x86_64".to_owned(),
            product: Product {
                name: "SLES".to_owned(),
                version: sp5(),
            },
            addons: addons
                .iter()
                .map(|a| mtui_types::Addon {
                    name: (*a).to_owned(),
                    version: sp5(),
                })
                .collect(),
        };
        let store = Refhosts::from_hosts(vec![
            row("p", &["SLES-LTSS", "sle-ha"]),
            row("q", &["SLES-LTSS"]),
            row("r", &["sle-ha"]),
        ]);
        let arbiter = test_arbiter();
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        let tps = vec![
            LTSS_TP.to_owned(),
            "base=sle-ha(major=15,minor=SP5);arch=[x86_64]".to_owned(),
        ];

        let (chosen, slot_candidates, unserved) = Session::pool_select(
            &store,
            &tps,
            arbiter,
            &owner,
            &mut Default::default(),
            0,
            0,
            no_shuffle,
        )
        .await;

        assert_eq!(unserved, Vec::new());
        assert_eq!(slot_candidates.len(), 2);
        assert_eq!(chosen, vec!["q", "r"]);
        assert_eq!(arbiter.owner_of("p"), None);
    }

    /// Slots competing for the same hosts are matched, so each is served when
    /// some assignment serves them all, whatever order they come in.
    #[tokio::test]
    async fn pool_select_serves_every_slot_an_assignment_can_serve() {
        let store = hpc_ltss_store(&["tenar"], &["glinda", "tyr"]);
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        let tps = vec![LTSS_TP.to_owned(), HPC_TP.to_owned(), SLES_TP.to_owned()];
        let mut served = std::collections::HashMap::new();

        let (mut chosen, _, unserved) = Session::pool_select(
            &store,
            &tps,
            test_arbiter(),
            &owner,
            &mut served,
            0,
            0,
            no_shuffle,
        )
        .await;

        assert_eq!(unserved, Vec::new());
        chosen.sort();
        assert_eq!(chosen, vec!["glinda", "tenar", "tyr"]);
        assert_eq!(
            served,
            std::collections::HashMap::from([
                ("tenar".to_owned(), HPC_SLOT.to_owned()),
                ("glinda".to_owned(), LTSS_SLOT.to_owned()),
                ("tyr".to_owned(), SLES_SLOT.to_owned()),
            ])
        );
    }

    /// A host this update already holds without a slot record takes part in
    /// the matching: it serves the slot only it can serve, and the other slot
    /// draws a free host.
    #[tokio::test]
    async fn pool_select_held_unrecorded_host_is_matched_not_spent_first() {
        let store = hpc_ltss_store(&["h1.example.com"], &["h2.example.com"]);
        let arbiter = test_arbiter();
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        assert!(arbiter.try_acquire("h1.example.com", &owner));
        let tps = vec![LTSS_TP.to_owned(), HPC_TP.to_owned()];
        let mut served = std::collections::HashMap::new();

        let (chosen, _, unserved) =
            Session::pool_select(&store, &tps, arbiter, &owner, &mut served, 0, 0, no_shuffle)
                .await;

        assert_eq!(unserved, Vec::new());
        assert_eq!(chosen, vec!["h2.example.com"]);
        assert_eq!(
            served,
            std::collections::HashMap::from([
                ("h1.example.com".to_owned(), HPC_SLOT.to_owned()),
                ("h2.example.com".to_owned(), LTSS_SLOT.to_owned()),
            ])
        );
    }

    /// A held host serves its slot instead of an extra free host being claimed.
    #[tokio::test]
    async fn pool_select_prefers_a_held_host_over_a_free_one() {
        let store = multi_host_store(&[("x86-a", 15, 5, "x86_64"), ("x86-b", 15, 5, "x86_64")]);
        let arbiter = test_arbiter();
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        assert!(arbiter.try_acquire("x86-b", &owner));
        let tps = vec!["base=sles(major=15,minor=5);arch=[x86_64]".to_owned()];
        let mut served = std::collections::HashMap::new();

        let (chosen, _, unserved) =
            Session::pool_select(&store, &tps, arbiter, &owner, &mut served, 0, 0, no_shuffle)
                .await;

        assert_eq!(chosen, Vec::<String>::new());
        assert_eq!(unserved, Vec::new());
        assert_eq!(arbiter.owner_of("x86-a"), None);
        assert_eq!(served.keys().collect::<Vec<_>>(), vec!["x86-b"]);
    }

    /// Slots sharing held hosts are matched among those first: no free host is
    /// claimed when the held ones can serve every slot.
    #[tokio::test]
    async fn pool_select_held_hosts_serve_every_slot_they_can_before_a_free_one() {
        let store = hpc_ltss_store(&["p1", "p2"], &["s1", "s2"]);
        let arbiter = test_arbiter();
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        for held in ["p1", "s1", "s2"] {
            assert!(arbiter.try_acquire(held, &owner));
        }
        let tps = vec![LTSS_TP.to_owned(), HPC_TP.to_owned(), SLES_TP.to_owned()];
        let mut served = std::collections::HashMap::new();

        let (chosen, _, unserved) =
            Session::pool_select(&store, &tps, arbiter, &owner, &mut served, 0, 0, no_shuffle)
                .await;

        assert_eq!(chosen, Vec::<String>::new());
        assert_eq!(unserved, Vec::new());
        assert_eq!(arbiter.owner_of("p2"), None);
        assert_eq!(
            served,
            std::collections::HashMap::from([
                ("p1".to_owned(), HPC_SLOT.to_owned()),
                ("s1".to_owned(), LTSS_SLOT.to_owned()),
                ("s2".to_owned(), SLES_SLOT.to_owned()),
            ])
        );
    }

    /// A claim that another owner wins `p1` and `p2` just before ours.
    fn claim_after_rival_takes_p1_p2(arbiter: &HostArbiter, host: &str, owner: &Owner) -> bool {
        if matches!(host, "p1" | "p2") {
            let rival: Owner = ("rival".to_owned(), "SUSE:Maintenance:2:2".to_owned());
            assert!(arbiter.try_acquire(host, &rival));
        }
        arbiter.try_acquire(host, owner)
    }

    /// Slots whose matched hosts are claimed elsewhere before ours are matched
    /// again around those hosts, jointly, so every slot is still served.
    #[tokio::test]
    async fn pool_select_matches_around_a_host_lost_to_another_claim() {
        let store = hpc_ltss_store(&["p1", "p2", "p3"], &["s1", "s2"]);
        let arbiter = test_arbiter();
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        let tps = vec![LTSS_TP.to_owned(), HPC_TP.to_owned(), SLES_TP.to_owned()];
        let mut served = std::collections::HashMap::new();

        let (_, _, unserved) = Session::pool_select_claiming(
            &store,
            &tps,
            arbiter,
            &owner,
            &mut served,
            0,
            0,
            no_shuffle,
            claim_after_rival_takes_p1_p2,
        )
        .await;

        assert_eq!(unserved, Vec::new());
        assert_eq!(
            served,
            std::collections::HashMap::from([
                ("s2".to_owned(), LTSS_SLOT.to_owned()),
                ("p3".to_owned(), HPC_SLOT.to_owned()),
                ("s1".to_owned(), SLES_SLOT.to_owned()),
            ])
        );
        assert_ne!(arbiter.owner_of("p1"), Some(owner.clone()));
        assert_ne!(arbiter.owner_of("p2"), Some(owner));
    }

    /// A slot whose only candidates serve other slots is named, not dropped.
    #[tokio::test]
    async fn pool_select_names_slot_whose_candidates_serve_other_slots() {
        let store = hpc_ltss_store(&["h1.example.com"], &[]);
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        let tps = vec![HPC_TP.to_owned(), LTSS_TP.to_owned()];

        let (chosen, _, unserved) = Session::pool_select(
            &store,
            &tps,
            test_arbiter(),
            &owner,
            &mut Default::default(),
            0,
            0,
            no_shuffle,
        )
        .await;

        assert_eq!(chosen, vec!["h1.example.com"]);
        assert_eq!(
            unserved,
            vec![Unserved::Shared {
                slot: "SLES-LTSS|15-SP5|x86_64|".to_owned(),
                hosts: vec!["h1.example.com".to_owned()],
            }]
        );
        assert_eq!(
            unserved[0].render(),
            "unserved slot SLES-LTSS 15-SP5 x86_64: every candidate already serves \
             another slot (h1.example.com)"
        );
    }

    /// A rerun keeps each slot on the host it already holds: nothing new is
    /// claimed and no slot is reported.
    #[tokio::test]
    async fn pool_select_rerun_keeps_one_held_host_per_slot() {
        let store = hpc_ltss_store(&["h1.example.com"], &["h2.example.com"]);
        let arbiter = test_arbiter();
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        assert!(arbiter.try_acquire("h1.example.com", &owner));
        let tps = vec![HPC_TP.to_owned(), LTSS_TP.to_owned()];
        let mut served = std::collections::HashMap::new();

        let (chosen, _, unserved) =
            Session::pool_select(&store, &tps, arbiter, &owner, &mut served, 0, 0, no_shuffle)
                .await;
        assert_eq!(
            chosen,
            vec!["h2.example.com"],
            "h1 serves only the HPC slot"
        );
        assert_eq!(unserved, Vec::new());
        assert_eq!(
            served,
            std::collections::HashMap::from([
                ("h1.example.com".to_owned(), HPC_SLOT.to_owned()),
                ("h2.example.com".to_owned(), LTSS_SLOT.to_owned()),
            ])
        );

        let (chosen, _, unserved) =
            Session::pool_select(&store, &tps, arbiter, &owner, &mut served, 0, 0, no_shuffle)
                .await;
        assert_eq!(chosen, Vec::<String>::new());
        assert_eq!(unserved, Vec::new());
    }

    /// A held host stays with the slot it was drawn for when a rerun meets the
    /// slots in the other order.
    #[tokio::test]
    async fn pool_select_rerun_in_other_order_keeps_held_host_with_its_slot() {
        let store = hpc_ltss_store(&["h1.example.com"], &[]);
        let arbiter = test_arbiter();
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        let mut served = std::collections::HashMap::new();
        let shared = vec![Unserved::Shared {
            slot: LTSS_SLOT.to_owned(),
            hosts: vec!["h1.example.com".to_owned()],
        }];

        let tps = vec![HPC_TP.to_owned(), LTSS_TP.to_owned()];
        let (chosen, _, unserved) =
            Session::pool_select(&store, &tps, arbiter, &owner, &mut served, 0, 0, no_shuffle)
                .await;
        assert_eq!(chosen, vec!["h1.example.com"]);
        assert_eq!(unserved, shared);

        let tps = vec![LTSS_TP.to_owned(), HPC_TP.to_owned()];
        let (chosen, _, unserved) =
            Session::pool_select(&store, &tps, arbiter, &owner, &mut served, 0, 0, no_shuffle)
                .await;
        assert_eq!(chosen, Vec::<String>::new());
        assert_eq!(unserved, shared);
        assert_eq!(
            served,
            std::collections::HashMap::from([("h1.example.com".to_owned(), HPC_SLOT.to_owned())])
        );
    }

    /// A slot whose free candidates are all claimed elsewhere names only those
    /// holders, and the host it lost to an earlier slot as serving that slot.
    #[tokio::test]
    async fn pool_select_busy_slot_does_not_name_a_host_drawn_this_call() {
        let store = hpc_ltss_store(&["h1.example.com"], &["h2.example.com"]);
        let arbiter = test_arbiter();
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        let other: Owner = ("reg".to_owned(), "SUSE:Maintenance:2:2".to_owned());
        assert!(arbiter.try_acquire("h2.example.com", &other));
        let tps = vec![HPC_TP.to_owned(), LTSS_TP.to_owned()];

        let (chosen, _, unserved) = Session::pool_select(
            &store,
            &tps,
            arbiter,
            &owner,
            &mut Default::default(),
            0,
            0,
            no_shuffle,
        )
        .await;

        assert_eq!(chosen, vec!["h1.example.com"]);
        assert_eq!(
            unserved.iter().map(Unserved::render).collect::<Vec<_>>(),
            vec![
                "unserved slot SLES-LTSS 15-SP5 x86_64: all 2 candidates claimed in \
                 this mtui process (h2.example.com by SUSE:Maintenance:2:2) or already serving another \
                 slot (h1.example.com)"
            ]
        );
    }

    /// A host held for a slot this call does not ask for is not drawn again
    /// for another slot it matches, even when every free candidate is claimed
    /// elsewhere: that slot is reported busy and the host stays with its own.
    #[tokio::test]
    async fn pool_select_busy_slot_does_not_take_a_host_held_for_an_absent_slot() {
        let store = hpc_ltss_store(&["h1.example.com"], &["h2.example.com"]);
        let arbiter = test_arbiter();
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        let other: Owner = ("reg".to_owned(), "SUSE:Maintenance:2:2".to_owned());
        assert!(arbiter.try_acquire("h1.example.com", &owner));
        assert!(arbiter.try_acquire("h2.example.com", &other));
        let mut served =
            std::collections::HashMap::from([("h1.example.com".to_owned(), HPC_SLOT.to_owned())]);
        let tps = vec![LTSS_TP.to_owned()];

        let (chosen, _, unserved) =
            Session::pool_select(&store, &tps, arbiter, &owner, &mut served, 0, 0, no_shuffle)
                .await;

        assert_eq!(chosen, Vec::<String>::new());
        assert_eq!(
            unserved,
            vec![Unserved::Busy {
                slot: LTSS_SLOT.to_owned(),
                holders: vec![(
                    "h2.example.com".to_owned(),
                    "SUSE:Maintenance:2:2".to_owned()
                )],
                shared: vec!["h1.example.com".to_owned()],
            }]
        );
        assert_eq!(
            served,
            std::collections::HashMap::from([("h1.example.com".to_owned(), HPC_SLOT.to_owned())])
        );
    }

    /// Two testplatforms naming the same slot draw one host for it.
    #[tokio::test]
    async fn pool_select_repeated_slot_draws_one_host() {
        let store = multi_host_store(&[("x86-a", 15, 5, "x86_64"), ("x86-b", 15, 5, "x86_64")]);
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        let tp = "base=sles(major=15,minor=5);arch=[x86_64]".to_owned();
        let tps = vec![tp.clone(), tp];

        let (chosen, _, unserved) = Session::pool_select(
            &store,
            &tps,
            test_arbiter(),
            &owner,
            &mut Default::default(),
            0,
            0,
            no_shuffle,
        )
        .await;

        assert_eq!(chosen, vec!["x86-a"]);
        assert_eq!(unserved, Vec::new());
    }

    /// With the arbiter/owner unwired, no testplatform host is resolved at all —
    /// pinning that the connect-every-`search()`-match fallback is gone.
    /// Production always wires both, so this only exercises the fall-through.
    #[tokio::test]
    async fn resolve_and_record_pool_unwired_resolves_no_testplatform_hosts() {
        let (_refhosts_dir, config) = config_with_path_refhosts();
        let mut s = Session::new(config.clone(), false);
        // Matches fixture hosts a wired arbiter/owner would otherwise resolve.
        let testplatforms = vec!["base=sles(major=15,minor=5);arch=[x86_64]".to_owned()];

        let (wanted, _) = s
            .resolve_and_record_pool(&config, testplatforms, None, None, no_shuffle)
            .await;

        assert_eq!(
            wanted,
            Vec::<String>::new(),
            "unwired arbiter/owner must not resolve any testplatform host"
        );
    }

    /// A second testplatform add meeting the slots in the other order keeps the
    /// held host with the slot recorded on the report, so the same slot is named.
    #[tokio::test]
    async fn resolve_and_record_pool_rerun_in_other_order_keeps_the_recorded_slot() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("refhosts.yml"),
            "default:\n  - name: h1.example.com\n    arch: x86_64\n    product:\n      \
             name: SLE_HPC\n      version:\n        major: 15\n        minor: SP5\n    \
             addons:\n      - name: SLES-LTSS\n        version:\n          major: 15\n          \
             minor: SP5\n",
        )
        .unwrap();
        let mut config = Config::default();
        config.refhosts_resolvers = "path".to_owned();
        config.refhosts_path = dir.path().join("refhosts.yml");
        let rrid = "SUSE:Maintenance:1:1";
        let mut s = Session::new(config.clone(), false);
        seed_active_report(&mut s, rrid, &[], &[]);
        let arbiter = test_arbiter();
        let owner: Owner = ("reg".to_owned(), rrid.to_owned());
        let shared = vec![Unserved::Shared {
            slot: LTSS_SLOT.to_owned(),
            hosts: vec!["h1.example.com".to_owned()],
        }];
        let recorded =
            std::collections::HashMap::from([("h1.example.com".to_owned(), HPC_SLOT.to_owned())]);

        for tps in [[HPC_TP, LTSS_TP], [LTSS_TP, HPC_TP]] {
            let (_, unserved) = s
                .resolve_and_record_pool(
                    &config,
                    tps.map(str::to_owned).to_vec(),
                    Some(arbiter),
                    Some(owner.clone()),
                    no_shuffle,
                )
                .await;
            assert_eq!(unserved, shared, "{tps:?}");
            assert_eq!(s.metadata().base().pool_slots, recorded, "{tps:?}");
        }
    }

    /// An unavailable inventory is reported rather than looking like "nothing
    /// matched".
    #[tokio::test]
    async fn resolve_and_record_pool_reports_unavailable_inventory() {
        let mut config = Config::default();
        config.refhosts_resolvers = "path".to_owned();
        config.refhosts_path = "/nonexistent/refhosts.yml".into();
        let mut s = Session::new(config.clone(), false);
        seed_active_report(&mut s, "SUSE:Maintenance:1:1", &[], &[]);
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());

        let (wanted, unserved) = s
            .resolve_and_record_pool(
                &config,
                vec!["base=sles(major=15,minor=5);arch=[x86_64]".to_owned()],
                Some(test_arbiter()),
                Some(owner),
                no_shuffle,
            )
            .await;

        assert!(wanted.is_empty());
        assert_eq!(unserved, vec![Unserved::InventoryUnavailable]);
    }

    /// Every reason renders as one line, the slot key as `product version arch
    /// +addon`.
    #[test]
    fn unserved_reasons_render_one_line_each() {
        let slot = "sles|15.5|aarch64|ha,we".to_owned();
        let reasons = [
            Unserved::NoRefhost {
                tp: "base=sles(major=15,minor=5);arch=[s390x]".to_owned(),
            },
            Unserved::NoArchRefhost {
                tp: "base=sles(major=15,minor=5);arch=[x86_64,s390x]".to_owned(),
                arch: "s390x".to_owned(),
            },
            Unserved::InventoryUnavailable,
            Unserved::Busy {
                slot: slot.clone(),
                holders: vec![
                    ("h1".to_owned(), "SUSE:Maintenance:2:2".to_owned()),
                    ("h2".to_owned(), "SUSE:Maintenance:3:3".to_owned()),
                ],
                shared: Vec::new(),
            },
            Unserved::Busy {
                slot: slot.clone(),
                holders: vec![("h11".to_owned(), "SUSE:Maintenance:2:2".to_owned())],
                shared: vec!["h12".to_owned()],
            },
            Unserved::Unconnectable {
                slot: slot.clone(),
                failures: vec![
                    ("h3".to_owned(), HostFailure::Unreachable),
                    (
                        "h4".to_owned(),
                        HostFailure::ClaimedBy(Some("SUSE:Maintenance:9:9".to_owned())),
                    ),
                    ("h5".to_owned(), HostFailure::ClaimedBy(None)),
                    (
                        "h8".to_owned(),
                        HostFailure::ClaimFailed {
                            error: "sftp error on h8: denied".to_owned(),
                            left: String::new(),
                        },
                    ),
                    ("h9".to_owned(), sles15_ro_refusal()),
                    (
                        "h10".to_owned(),
                        HostFailure::Unusable {
                            gap: CommandSetGap::UnreadableBaseProduct,
                            drift: None,
                        },
                    ),
                ],
            },
            Unserved::BudgetSpent {
                slot: "sles|15.5|x86_64|".to_owned(),
                tried: vec!["h6".to_owned(), "h7".to_owned()],
            },
        ];
        let out: Vec<String> = reasons.iter().map(Unserved::render).collect();
        assert!(out.iter().all(|l| !l.contains('\n')));
        insta::assert_snapshot!(out.join("\n"));
    }

    /// Once the shared budget is spent, the remaining slots are abandoned rather
    /// than every sibling of every slot walked. Each candidate is a black-hole
    /// listener (bound, never `accept()`ed) costing a full `connect_timeout = 1s`
    /// to fail. The first of each of the 3 slots is the failed primary, so the 6
    /// siblings would take ~6s while the `4 * connect_timeout` budget must cut
    /// the walk off after about 4.
    #[tokio::test]
    async fn connect_pool_backups_stops_once_budget_is_spent() {
        let (_refhosts_dir, mut config) = config_with_path_refhosts();
        config.connect_timeout = 1;
        let mut s = Session::new(config.clone(), false);
        let rrid = "SUSE:Maintenance:1:1";
        seed_active_report(&mut s, rrid, &[], &[]);

        let listeners: Vec<std::net::TcpListener> = (0..9)
            .map(|_| std::net::TcpListener::bind("127.0.0.1:0").expect("bind"))
            .collect();
        let candidates: Vec<String> = listeners.iter().map(listener_addr).collect();
        let primaries: Vec<String> = candidates.chunks(3).map(|c| c[0].clone()).collect();

        let arbiter = test_arbiter();
        let owner: Owner = ("reg".to_owned(), rrid.to_owned());
        let names: Vec<String> = (0..3).map(|i| format!("slot-{i}")).collect();
        let slots: Vec<(&str, &[String])> = candidates
            .chunks(3)
            .zip(&names)
            .map(|(c, n)| (n.as_str(), c))
            .collect();
        let claims: Vec<&str> = primaries.iter().map(String::as_str).collect();
        wire_pool(&mut s, arbiter, &owner, &slots, &claims);

        let failures = primaries
            .iter()
            .map(|p| (p.clone(), HostFailure::Unreachable))
            .collect();
        let (drift, unserved, _) = tokio::time::timeout(
            Duration::from_secs(30),
            s.connect_pool_backups(
                &config,
                rrid,
                &primaries,
                failures,
                None,
                &primaries.iter().cloned().collect(),
                &std::collections::HashMap::new(),
                true,
                HostArbiter::try_acquire,
            ),
        )
        .await
        .expect("must not hang past the outer test wrapper");

        assert!(drift.is_empty(), "no black hole ever connects: {drift:?}");
        let mut named: Vec<&str> = unserved
            .iter()
            .map(|u| match u {
                Unserved::Unconnectable { slot, .. } | Unserved::BudgetSpent { slot, .. } => {
                    slot.as_str()
                }
                other => panic!("unexpected reason {other:?}"),
            })
            .collect();
        named.sort_unstable();
        assert_eq!(
            named,
            ["slot-0", "slot-1", "slot-2"],
            "every abandoned slot is named exactly once"
        );
        assert!(
            unserved
                .iter()
                .any(|u| matches!(u, Unserved::BudgetSpent { .. })),
            "the slots the budget cut off must say so: {unserved:?}"
        );
        let tried: usize = unserved
            .iter()
            .map(|u| match u {
                Unserved::Unconnectable { failures, .. } => failures.len(),
                Unserved::BudgetSpent { tried, .. } => tried.len(),
                _ => 0,
            })
            .sum();
        assert!(
            tried < 9,
            "shared budget must stop the walk short of all 6 siblings, tried {} of them",
            tried - 3
        );
        drop(listeners);
    }

    /// `n` distinct local addresses that refuse a connect at once. `bind(0)`
    /// never hands out a port this low, so no parallel test listens on one.
    fn closed_addrs(n: usize) -> Vec<String> {
        (1..=n).map(|port| format!("127.0.0.1:{port}")).collect()
    }

    fn closed_addr() -> String {
        closed_addrs(1).remove(0)
    }

    #[test]
    fn closed_addrs_refuse_and_are_never_handed_to_a_listener() {
        for addr in closed_addrs(16) {
            let dialled = std::net::TcpStream::connect(&addr).expect_err("nothing listens");
            assert_eq!(dialled.kind(), std::io::ErrorKind::ConnectionRefused);
            let addr: std::net::SocketAddr = addr.parse().expect("address");
            assert!(addr.port() < 1024, "bind(0) can hand out {addr}");
        }
    }

    /// A slot naming one address twice would let the backup walk skip a
    /// sibling as the primary it already tried.
    #[test]
    #[should_panic(expected = "repeated candidate")]
    fn wire_pool_refuses_a_repeated_candidate() {
        let (_refhosts_dir, mut s, arbiter, owner, _) = pool_session(1, 0);
        let addr = closed_addr();
        wire_pool(
            &mut s,
            arbiter,
            &owner,
            &[("slot", &[addr.clone(), addr])],
            &[],
        );
    }

    fn listener_addr(l: &std::net::TcpListener) -> String {
        format!("127.0.0.1:{}", l.local_addr().unwrap().port())
    }

    /// Whether anything dialled `l` since it was bound (a backlogged connection
    /// is still `accept`able after the client gave up).
    fn was_dialled(l: &std::net::TcpListener) -> bool {
        l.set_nonblocking(true).expect("nonblocking");
        l.accept().is_ok()
    }

    /// Wires the pool seam onto the active report: the arbiter and `owner`, the
    /// recorded `slots`, and `claims` as both pool claims and arbiter-held.
    fn wire_pool(
        s: &mut Session,
        arbiter: &'static HostArbiter,
        owner: &Owner,
        slots: &[(&str, &[String])],
        claims: &[&str],
    ) {
        for c in claims {
            assert!(arbiter.try_acquire(c, owner), "{c} must start free");
        }
        let base = s.metadata_mut().base_mut();
        base.arbiter = Some(arbiter);
        base.owner = Some(owner.clone());
        for (slot, cands) in slots {
            let distinct: std::collections::HashSet<&String> = cands.iter().collect();
            assert_eq!(
                distinct.len(),
                cands.len(),
                "slot {slot} has a repeated candidate: {cands:?}"
            );
            base.slot_candidates
                .insert((*slot).to_owned(), cands.to_vec());
        }
        for c in claims {
            base.pool_claims.insert((*c).to_owned());
        }
    }

    /// A slot that already has a host attached is served: re-running `add_host`
    /// must neither drop its pool claim nor dial a sibling, and the attached
    /// host keeps its command log.
    #[tokio::test]
    async fn backup_keeps_attached_slot_host() {
        let (_refhosts_dir, mut config) = config_with_path_refhosts();
        config.connect_timeout = 1;
        let mut s = Session::new(config, false);
        let rrid = "SUSE:Maintenance:1:1";
        seed_active_report(&mut s, rrid, &[], &[]);
        let sibling = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let arbiter = test_arbiter();
        let owner: Owner = ("reg".to_owned(), rrid.to_owned());
        wire_pool(
            &mut s,
            arbiter,
            &owner,
            &[("slot", &["mock-a".to_owned(), listener_addr(&sibling)])],
            &["mock-a"],
        );
        let conn = MockConnection::new("mock-a").with_default(CommandLog::new("", "ok", "", 0, 0));
        s.targets_mut().add(Target::with_connection(
            "mock-a",
            TargetState::Enabled,
            Box::new(conn),
        ));
        s.targets_mut().run("echo marker").await;
        assert_eq!(s.targets().get("mock-a").unwrap().out().len(), 1);

        s.connect_and_add_hosts(vec![], rrid, &std::collections::HashSet::new())
            .await;

        assert!(
            s.metadata().base().pool_claims.contains("mock-a"),
            "a served slot keeps its pool claim"
        );
        assert_eq!(arbiter.owner_of("mock-a"), Some(owner));
        assert_eq!(
            s.targets().get("mock-a").unwrap().out().len(),
            1,
            "the attached host was replaced or reset"
        );
        assert!(
            !was_dialled(&sibling),
            "a served slot must not be backed up"
        );
    }

    /// `add_host -t` names hosts that are not pool claims, so it must not back
    /// up slots nobody asked about.
    #[tokio::test]
    async fn named_add_does_not_back_up_unrelated_slots() {
        let (_refhosts_dir, mut config) = config_with_path_refhosts();
        config.connect_timeout = 1;
        let mut s = Session::new(config, false);
        let rrid = "SUSE:Maintenance:1:1";
        seed_active_report(&mut s, rrid, &[], &[]);
        let unrelated = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let arbiter = test_arbiter();
        let owner: Owner = ("reg".to_owned(), rrid.to_owned());
        wire_pool(
            &mut s,
            arbiter,
            &owner,
            &[("slot", &[listener_addr(&unrelated)])],
            &[],
        );

        s.add_named_hosts(vec![closed_addr()]).await;

        assert!(s.targets().is_empty());
        assert!(
            !was_dialled(&unrelated),
            "an unrelated slot was claimed and dialled"
        );
    }

    /// The case backup exists for: a pool-claimed primary that fails to connect
    /// is replaced by a sibling from its slot, and every claim is released once
    /// the sibling fails too.
    #[tokio::test]
    async fn backup_retries_failed_primary() {
        let (_refhosts_dir, mut config) = config_with_path_refhosts();
        config.connect_timeout = 1;
        let mut s = Session::new(config, false);
        let rrid = "SUSE:Maintenance:1:1";
        seed_active_report(&mut s, rrid, &[], &[]);
        let sibling = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let sibling_addr = listener_addr(&sibling);
        let primary = closed_addr();
        let arbiter = test_arbiter();
        let owner: Owner = ("reg".to_owned(), rrid.to_owned());
        wire_pool(
            &mut s,
            arbiter,
            &owner,
            &[("slot", &[primary.clone(), sibling_addr.clone()])],
            &[&primary],
        );

        let unserved = s
            .connect_and_add_hosts(
                vec![primary.clone()],
                rrid,
                &std::collections::HashSet::from([primary.clone()]),
            )
            .await
            .0;

        assert!(was_dialled(&sibling), "the sibling was never tried");
        assert_eq!(
            unserved,
            vec![Unserved::Unconnectable {
                slot: "slot".to_owned(),
                failures: vec![
                    (primary.clone(), HostFailure::Unreachable),
                    (sibling_addr.clone(), HostFailure::Unreachable),
                ],
            }]
        );
        assert!(s.targets().is_empty());
        assert_eq!(arbiter.owner_of(&primary), None);
        assert_eq!(arbiter.owner_of(&sibling_addr), None);
        assert!(s.metadata().base().pool_claims.is_empty());
    }

    /// The rendered refusal of a SLES 15 SP6 host with a read-only root,
    /// whose key no update-workflow table serves.
    const SLES15_RO_REFUSAL: &str = "no command set for SLES 15-SP6, transactional";

    /// The refusal of a SLES 15 SP6 host with a read-only root, outside
    /// refhosts.yml (so with no drift).
    fn sles15_ro_refusal() -> HostFailure {
        HostFailure::Unusable {
            gap: CommandSetGap::NoCommandSet(mtui_testreport::reports::HostProductKey::new(
                "SLES",
                "15-SP6",
                mtui_hosts::Transactional::Yes,
            )),
            drift: None,
        }
    }

    /// Whether `conn` carries either remote lock mtui writes on attach.
    fn holds_a_lock(conn: &MockConnection) -> bool {
        conn.file_contents(mtui_hosts::POOL_LOCK_PATH).is_some()
            || conn.file_contents(mtui_hosts::TARGET_LOCK_PATH).is_some()
    }

    /// A display-capturing session over an active report with previous
    /// installation checks on `history` and asking for `testplatforms`, with
    /// its own arbiter (the process-global one would arbitrate these hosts
    /// against other tests) and a PI `lock_comment`, so an attach writes the
    /// operation lock, and the pool claim for a pool draw.
    fn locking_session(
        config: Config,
        history: &[&str],
        testplatforms: &[&str],
    ) -> (Session, crate::commands::testkit::Buffer) {
        use crate::display::{ColorMode, CommandPromptDisplay};

        let buf = crate::commands::testkit::Buffer::new();
        let display = CommandPromptDisplay::with_sink(Box::new(buf.clone()), ColorMode::Never);
        let mut s = Session::with_display(config, false, display);
        let rrid = "SUSE:Maintenance:1:1";
        seed_active_report(&mut s, rrid, history, testplatforms);
        let base = s.metadata_mut().base_mut();
        base.arbiter = Some(test_arbiter());
        base.owner = Some(("reg".to_owned(), rrid.to_owned()));
        base.lock_comment = "mtui pi".to_owned();
        (s, buf)
    }

    /// A pool-drawn host with no command set is a failed draw: its slot goes
    /// to a sibling that has one, and the refused host is neither claimed nor
    /// locked.
    #[tokio::test]
    async fn pool_host_without_command_set_yields_its_slot_to_a_sibling() {
        use crate::commands::testkit::product_host;

        let (_refhosts_dir, mut s, arbiter, owner, rrid) = pool_session(1, 0);
        s.metadata_mut().base_mut().lock_comment = "mtui pi".to_owned();
        let (ro, rw) = ("ro-primary.invalid", "rw-sibling.invalid");
        let ro_conn = product_host(ro, "SLES", "15", "6", true);
        let rw_conn = product_host(rw, "SLES", "15", "6", false);
        s.inject_mock_connection(ro, ro_conn.clone());
        s.inject_mock_connection(rw, rw_conn.clone());
        wire_pool(
            &mut s,
            arbiter,
            &owner,
            &[("slot", &[ro.to_owned(), rw.to_owned()])],
            &[ro],
        );

        let (unserved, failures) = s
            .connect_and_add_hosts(
                vec![ro.to_owned()],
                rrid,
                &std::collections::HashSet::from([ro.to_owned()]),
            )
            .await;

        assert!(unserved.is_empty(), "{unserved:?}");
        assert_eq!(s.targets().names(), vec![rw.to_owned()]);
        assert_eq!(failures, vec![(ro.to_owned(), sles15_ro_refusal())]);
        assert_eq!(arbiter.owner_of(ro), None);
        assert!(!s.metadata().base().pool_claims.contains(ro));
        assert!(!holds_a_lock(&ro_conn), "the refused host was locked");
        assert!(
            rw_conn.file_contents(mtui_hosts::POOL_LOCK_PATH).is_some()
                && rw_conn
                    .file_contents(mtui_hosts::TARGET_LOCK_PATH)
                    .is_some(),
            "the sibling's locks must be observable, or the check above proves nothing"
        );
    }

    /// A backup sibling refused before a later sibling serves the slot is
    /// named like the refused primary, though the slot reports nothing.
    #[tokio::test]
    async fn refused_backup_on_a_served_slot_is_named() {
        use crate::commands::testkit::product_host;

        let (_refhosts_dir, mut s, arbiter, owner, rrid) = pool_session(1, 0);
        let (ro, ro_backup, rw) = (
            "ro-served-primary.invalid",
            "ro-served-backup.invalid",
            "rw-served-backup.invalid",
        );
        let ro_backup_conn = product_host(ro_backup, "SLES", "15", "6", true);
        s.inject_mock_connection(ro, product_host(ro, "SLES", "15", "6", true));
        s.inject_mock_connection(ro_backup, ro_backup_conn.clone());
        s.inject_mock_connection(rw, product_host(rw, "SLES", "15", "6", false));
        wire_pool(
            &mut s,
            arbiter,
            &owner,
            &[(
                "slot",
                &[ro.to_owned(), ro_backup.to_owned(), rw.to_owned()],
            )],
            &[ro],
        );

        let (unserved, failures) = s
            .connect_and_add_hosts(
                vec![ro.to_owned()],
                rrid,
                &std::collections::HashSet::from([ro.to_owned()]),
            )
            .await;

        assert!(unserved.is_empty(), "{unserved:?}");
        assert_eq!(s.targets().names(), vec![rw.to_owned()]);
        let named: Vec<&str> = refused_hosts(&failures, &unserved)
            .into_iter()
            .map(|(h, _)| h)
            .collect();
        assert_eq!(named, vec![ro_backup, ro]);
        assert!(!holds_a_lock(&ro_backup_conn));
    }

    /// A slot whose own draw failed is backed up even though another slot's
    /// attached host is one of its candidates.
    #[tokio::test]
    async fn backup_retries_slot_whose_candidate_serves_another_slot() {
        use crate::commands::testkit::product_host;

        let (_refhosts_dir, mut s, arbiter, owner, rrid) = pool_session(1, 0);
        let (shared, backup) = ("h1.example.com", "h3.example.com");
        let dead = closed_addr();
        s.inject_mock_connection(shared, product_host(shared, "SLES", "15", "6", false));
        s.inject_mock_connection(backup, product_host(backup, "SLES", "15", "6", false));
        wire_pool(
            &mut s,
            arbiter,
            &owner,
            &[
                ("hpc", &[shared.to_owned()]),
                (
                    "ltss",
                    &[shared.to_owned(), dead.clone(), backup.to_owned()],
                ),
            ],
            &[shared, &dead],
        );
        let base = s.metadata_mut().base_mut();
        base.pool_slots.insert(shared.to_owned(), "hpc".to_owned());
        base.pool_slots.insert(dead.clone(), "ltss".to_owned());

        let (unserved, _) = s
            .connect_and_add_hosts(
                vec![shared.to_owned(), dead.clone()],
                rrid,
                &std::collections::HashSet::from([shared.to_owned(), dead.clone()]),
            )
            .await;

        assert!(unserved.is_empty(), "{unserved:?}");
        let mut names = s.targets().names();
        names.sort();
        assert_eq!(names, vec![shared.to_owned(), backup.to_owned()]);
        assert_eq!(
            s.metadata().base().pool_slots,
            std::collections::HashMap::from([
                (shared.to_owned(), "hpc".to_owned()),
                (backup.to_owned(), "ltss".to_owned()),
            ])
        );
    }

    /// Two slots whose primaries failed share one backup: the slot that loses
    /// it is named, not dropped as if the other slot's host served it.
    #[tokio::test]
    async fn backup_taken_by_one_slot_leaves_the_other_unserved() {
        use crate::commands::testkit::product_host;

        let (_refhosts_dir, mut s, arbiter, owner, rrid) = pool_session(1, 0);
        let backup = "h3.example.com";
        let [dead_a, dead_b] = closed_addrs(2).try_into().expect("two");
        s.inject_mock_connection(backup, product_host(backup, "SLES", "15", "6", false));
        wire_pool(
            &mut s,
            arbiter,
            &owner,
            &[
                ("a", &[dead_a.clone(), backup.to_owned()]),
                ("b", &[dead_b.clone(), backup.to_owned()]),
            ],
            &[&dead_a, &dead_b],
        );
        let base = s.metadata_mut().base_mut();
        base.pool_slots.insert(dead_a.clone(), "a".to_owned());
        base.pool_slots.insert(dead_b.clone(), "b".to_owned());

        let (unserved, _) = s
            .connect_and_add_hosts(
                vec![dead_a.clone(), dead_b.clone()],
                rrid,
                &std::collections::HashSet::from([dead_a, dead_b]),
            )
            .await;

        assert_eq!(s.targets().names(), vec![backup.to_owned()]);
        assert!(
            matches!(&unserved[..], [Unserved::Unconnectable { slot, .. }] if slot == "b"),
            "{unserved:?}"
        );
    }

    /// Slots backed up together are matched to their siblings jointly: the
    /// earlier slot leaves the shared backup to the slot that has no other.
    #[tokio::test]
    async fn backup_slots_are_matched_to_siblings_jointly() {
        use crate::commands::testkit::product_host;

        let (_refhosts_dir, mut s, arbiter, owner, rrid) = pool_session(1, 0);
        let (shared, spare) = ("h3.example.com", "h4.example.com");
        let [dead_a, dead_b] = closed_addrs(2).try_into().expect("two");
        s.inject_mock_connection(shared, product_host(shared, "SLES", "15", "6", false));
        s.inject_mock_connection(spare, product_host(spare, "SLES", "15", "6", false));
        wire_pool(
            &mut s,
            arbiter,
            &owner,
            &[
                ("a", &[dead_a.clone(), shared.to_owned(), spare.to_owned()]),
                ("b", &[dead_b.clone(), shared.to_owned()]),
            ],
            &[&dead_a, &dead_b],
        );
        let base = s.metadata_mut().base_mut();
        base.pool_slots.insert(dead_a.clone(), "a".to_owned());
        base.pool_slots.insert(dead_b.clone(), "b".to_owned());

        let (unserved, _) = s
            .connect_and_add_hosts(
                vec![dead_a.clone(), dead_b.clone()],
                rrid,
                &std::collections::HashSet::from([dead_a, dead_b]),
            )
            .await;

        assert!(unserved.is_empty(), "{unserved:?}");
        assert_eq!(
            s.metadata().base().pool_slots,
            std::collections::HashMap::from([
                (spare.to_owned(), "a".to_owned()),
                (shared.to_owned(), "b".to_owned()),
            ])
        );
    }

    /// A claim that never wins `h3.example.com`, though nobody holds it.
    fn claim_refusing_h3(arbiter: &HostArbiter, host: &str, owner: &Owner) -> bool {
        host != "h3.example.com" && arbiter.try_acquire(host, owner)
    }

    /// A backup sibling whose claim is lost after the match is matched around:
    /// the slot is served by its next sibling within the budget.
    #[tokio::test]
    async fn backup_matches_around_a_sibling_lost_to_another_claim() {
        use crate::commands::testkit::product_host;

        let (_refhosts_dir, mut s, arbiter, owner, rrid) = pool_session(1, 0);
        let (lost, spare) = ("h3.example.com", "h4.example.com");
        let dead = closed_addr();
        s.inject_mock_connection(lost, product_host(lost, "SLES", "15", "6", false));
        s.inject_mock_connection(spare, product_host(spare, "SLES", "15", "6", false));
        wire_pool(
            &mut s,
            arbiter,
            &owner,
            &[("a", &[dead.clone(), lost.to_owned(), spare.to_owned()])],
            &[&dead],
        );
        s.metadata_mut()
            .base_mut()
            .pool_slots
            .insert(dead.clone(), "a".to_owned());
        let config = s.config.clone();
        let injected = s.injected_connections();

        let (_, unserved, _) = s
            .connect_pool_backups(
                &config,
                rrid,
                std::slice::from_ref(&dead),
                std::collections::HashMap::from([(dead.clone(), HostFailure::Unreachable)]),
                None,
                &std::collections::HashSet::from([dead.clone()]),
                &injected,
                true,
                claim_refusing_h3,
            )
            .await;

        assert!(unserved.is_empty(), "{unserved:?}");
        assert_eq!(s.targets().names(), vec![spare.to_owned()]);
        assert_eq!(
            s.metadata().base().pool_slots,
            std::collections::HashMap::from([(spare.to_owned(), "a".to_owned())])
        );
        assert_eq!(arbiter.owner_of(lost), None);
    }

    /// A backed-up slot tries its own sibling, not a host attached for another
    /// slot, and that host stays recorded for the slot it serves.
    #[tokio::test]
    async fn backup_does_not_draw_a_host_attached_for_another_slot() {
        use crate::commands::testkit::product_host;

        let (_refhosts_dir, mut s, arbiter, owner, rrid) = pool_session(1, 0);
        let (attached, backup) = ("h1.example.com", "h3.example.com");
        let dead = closed_addr();
        s.inject_mock_connection(attached, product_host(attached, "SLES", "15", "6", false));
        s.inject_mock_connection(backup, product_host(backup, "SLES", "15", "6", false));
        wire_pool(
            &mut s,
            arbiter,
            &owner,
            &[
                ("a", &[attached.to_owned()]),
                ("b", &[dead.clone(), attached.to_owned(), backup.to_owned()]),
            ],
            &[attached, &dead],
        );
        let base = s.metadata_mut().base_mut();
        base.pool_slots.insert(attached.to_owned(), "a".to_owned());
        base.pool_slots.insert(dead.clone(), "b".to_owned());
        let conn = MockConnection::new(attached).with_default(CommandLog::new("", "ok", "", 0, 0));
        s.targets_mut().add(Target::with_connection(
            attached,
            TargetState::Enabled,
            Box::new(conn),
        ));

        let (unserved, _) = s
            .connect_and_add_hosts(
                vec![dead.clone()],
                rrid,
                &std::collections::HashSet::from([dead]),
            )
            .await;

        assert!(unserved.is_empty(), "{unserved:?}");
        let mut names = s.targets().names();
        names.sort();
        assert_eq!(names, vec![attached.to_owned(), backup.to_owned()]);
        assert_eq!(
            s.metadata().base().pool_slots,
            std::collections::HashMap::from([
                (attached.to_owned(), "a".to_owned()),
                (backup.to_owned(), "b".to_owned()),
            ])
        );
        assert!(s.metadata().base().pool_claims.contains(attached));
        assert_eq!(arbiter.owner_of(attached), Some(owner));
    }

    /// A backed-up slot with no free sibling left does not wait for, and take,
    /// a host attached for another slot: it is named unserved.
    #[tokio::test]
    async fn backup_without_a_free_sibling_does_not_take_a_host_attached_for_another_slot() {
        use crate::commands::testkit::product_host;

        let (_refhosts_dir, mut s, arbiter, owner, rrid) = pool_session(1, 0);
        let attached = "h1.example.com";
        let dead = closed_addr();
        s.inject_mock_connection(attached, product_host(attached, "SLES", "15", "6", false));
        wire_pool(
            &mut s,
            arbiter,
            &owner,
            &[
                ("a", &[attached.to_owned()]),
                ("b", &[dead.clone(), attached.to_owned()]),
            ],
            &[attached, &dead],
        );
        let base = s.metadata_mut().base_mut();
        base.pool_slots.insert(attached.to_owned(), "a".to_owned());
        base.pool_slots.insert(dead.clone(), "b".to_owned());
        let conn = MockConnection::new(attached).with_default(CommandLog::new("", "ok", "", 0, 0));
        s.targets_mut().add(Target::with_connection(
            attached,
            TargetState::Enabled,
            Box::new(conn),
        ));

        let (unserved, _) = s
            .connect_and_add_hosts(
                vec![dead.clone()],
                rrid,
                &std::collections::HashSet::from([dead]),
            )
            .await;

        assert!(
            matches!(&unserved[..], [Unserved::Unconnectable { slot, .. }] if slot == "b"),
            "{unserved:?}"
        );
        assert_eq!(
            s.metadata().base().pool_slots,
            std::collections::HashMap::from([(attached.to_owned(), "a".to_owned())])
        );
    }

    /// With no sibling that has a command set, the slot is unserved and the
    /// reason names each host's key.
    #[tokio::test]
    async fn pool_slot_without_a_command_set_sibling_names_the_key() {
        use crate::commands::testkit::product_host;

        let (_refhosts_dir, mut s, arbiter, owner, rrid) = pool_session(1, 0);
        let (first, second) = ("ro-first.invalid", "ro-second.invalid");
        let second_conn = product_host(second, "SLES", "15", "6", true);
        s.inject_mock_connection(first, product_host(first, "SLES", "15", "6", true));
        s.inject_mock_connection(second, second_conn.clone());
        wire_pool(
            &mut s,
            arbiter,
            &owner,
            &[("slot", &[first.to_owned(), second.to_owned()])],
            &[first],
        );

        let unserved = s
            .connect_and_add_hosts(
                vec![first.to_owned()],
                rrid,
                &std::collections::HashSet::from([first.to_owned()]),
            )
            .await
            .0;

        assert_eq!(
            unserved,
            vec![Unserved::Unconnectable {
                slot: "slot".to_owned(),
                failures: vec![
                    (first.to_owned(), sles15_ro_refusal()),
                    (second.to_owned(), sles15_ro_refusal()),
                ],
            }]
        );
        assert!(
            unserved[0]
                .render()
                .contains(&format!("{second}: {SLES15_RO_REFUSAL}")),
            "{}",
            unserved[0].render()
        );
        assert!(s.targets().is_empty());
        assert!(s.metadata().base().pool_claims.is_empty());
        assert_eq!(arbiter.owner_of(second), None);
        assert!(!holds_a_lock(&second_conn));
    }

    /// A [`locking_session`] whose one testplatform slot has `host` alone as
    /// its candidate, dialling `conn`.
    fn one_host_slot_session(
        host: &str,
        conn: &MockConnection,
    ) -> (tempfile::TempDir, Session, crate::commands::testkit::Buffer) {
        let (dir, config) = config_with_refhosts_yml(&sles15_refhosts_yml(&[host], 6));
        let (mut s, buf) = locking_session(config, &[], &[&sles15_tp(6)]);
        s.inject_mock_connection(host, conn.clone());
        (dir, s, buf)
    }

    /// A drawn host with no command set is refused at load time, before any
    /// claim or lock, and the load's output says so: under `mtui-mcp` a log
    /// line is never seen.
    #[tokio::test]
    async fn load_template_refuses_a_drawn_host_without_command_set_on_the_display() {
        use crate::commands::testkit::product_host;

        let host = "ro-drawn.invalid";
        let conn = product_host(host, "SLES", "15", "6", true);
        let (_refhosts_dir, mut s, buf) = one_host_slot_session(host, &conn);

        s.autoconnect_active("SUSE:Maintenance:1:1").await;

        assert!(!conn.events().is_empty(), "the draw never reached the host");
        assert!(s.targets().is_empty());
        assert!(s.metadata().base().pool_claims.is_empty());
        assert!(!holds_a_lock(&conn), "the refused host was locked");
        assert_eq!(
            buf.contents(),
            format!("skipped {host}: {SLES15_RO_REFUSAL}\n")
        );
    }

    /// The same session attaches a drawn host with a command set and writes
    /// its pool claim and PI lock, so
    /// [`load_template_refuses_a_drawn_host_without_command_set_on_the_display`]'s
    /// lock check can fail.
    #[tokio::test]
    async fn load_template_locks_a_drawn_host_with_a_command_set() {
        use crate::commands::testkit::product_host;

        let host = "rw-drawn.invalid";
        let conn = product_host(host, "SLES", "15", "6", false);
        let (_refhosts_dir, mut s, buf) = one_host_slot_session(host, &conn);

        s.autoconnect_active("SUSE:Maintenance:1:1").await;

        assert_eq!(s.targets().names(), vec![host.to_owned()]);
        assert!(conn.file_contents(mtui_hosts::POOL_LOCK_PATH).is_some());
        assert!(conn.file_contents(mtui_hosts::TARGET_LOCK_PATH).is_some());
        assert_eq!(buf.contents(), "");
    }

    const HISTORY_READ: &str = "tail -c 65536 /var/log/mtui.log 2>/dev/null";

    /// A connectable host whose history read answers `rows`.
    fn history_host(host: &str, rows: &str) -> MockConnection {
        crate::commands::testkit::product_host(host, "SLES", "15", "6", false)
            .with_response(HISTORY_READ, CommandLog::new(HISTORY_READ, rows, "", 0, 0))
    }

    /// Now, and how a notice prints it.
    fn history_now() -> (u64, String) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let shown = chrono::DateTime::from_timestamp(i64::try_from(now).unwrap(), 0)
            .unwrap()
            .format("%Y-%m-%d %H:%M")
            .to_string();
        (now, shown)
    }

    /// A session with `SUSE:Maintenance:1:1` loaded and a captured display.
    fn history_session(config: Config) -> (Session, crate::commands::testkit::Buffer) {
        use crate::display::{ColorMode, CommandPromptDisplay};

        let buf = crate::commands::testkit::Buffer::new();
        let display = CommandPromptDisplay::with_sink(Box::new(buf.clone()), ColorMode::Never);
        let mut s = Session::with_display(config, false, display);
        seed_active_report(&mut s, "SUSE:Maintenance:1:1", &[], &[]);
        (s, buf)
    }

    /// An update another session left open is named when the host attaches.
    #[tokio::test]
    async fn add_named_hosts_names_an_update_the_history_left_open() {
        let (_refhosts_dir, config) = config_with_path_refhosts();
        let (mut s, buf) = history_session(config);
        let (now, shown) = history_now();
        let host = "hist.invalid";
        s.inject_mock_connection(
            host,
            history_host(
                host,
                &format!("{now}:bob:update:SUSE:Maintenance:2:2:pkg-a pkg-b\n"),
            ),
        );

        let refused = s.add_named_hosts(vec![host.to_owned()]).await;

        assert!(refused.is_empty(), "{refused:?}");
        assert_eq!(
            buf.contents(),
            format!(
                "warning: {host}: history records an update of SUSE:Maintenance:2:2 by bob on \
                 {shown} UTC (pkg-a, pkg-b) with no later downgrade; it may still be applied; \
                 the host carries no pool claim of that session (a host named by a template \
                 never does), unless that session is still testing\n"
            )
        );
    }

    /// The open update `bob` left on `host`: its history row, and how its
    /// notice starts.
    fn bobs_update(host: &str) -> (MockConnection, String) {
        let (now, shown) = history_now();
        let conn = history_host(
            host,
            &format!("{now}:bob:update:SUSE:Maintenance:2:2:pkg-a pkg-b\n"),
        );
        let head = format!(
            "warning: {host}: history records an update of SUSE:Maintenance:2:2 by bob on \
             {shown} UTC (pkg-a, pkg-b) with no later downgrade; it may still be applied"
        );
        (conn, head)
    }

    /// `conn` with `user`'s pool claim of `rrid` stamped `stamp`, leased when
    /// `leased`, and last renewed at `mtime`.
    fn with_claim(
        conn: MockConnection,
        user: &str,
        rrid: &str,
        stamp: u64,
        leased: bool,
        mtime: u64,
    ) -> MockConnection {
        let lease = if leased { " lease=abc" } else { "" };
        conn.with_file(
            mtui_hosts::POOL_LOCK_PATH,
            format!("{stamp}:{user}:1:mtui pool {rrid} [{rrid}]{lease}\n"),
        )
        .with_mtime(mtui_hosts::POOL_LOCK_PATH, mtime)
    }

    /// What the connect loop prints attaching `host` over `conn` when the
    /// session holds no claim on it, so it takes no pool claim and another
    /// session's claim does not refuse it.
    async fn unclaimed_attach_notice(host: &str, conn: MockConnection) -> String {
        let (_refhosts_dir, config) = config_with_path_refhosts();
        let (mut s, buf) = history_session(config);
        s.inject_mock_connection(host, conn);
        let rrid = s.metadata().id();
        s.connect_and_add_hosts(vec![host.to_owned()], &rrid, &Default::default())
            .await;
        assert_eq!(s.targets().names(), vec![host.to_owned()]);
        buf.contents()
    }

    const LIVE_CLAIM: &str =
        "that session's pool claim was renewed 5 min ago, so it is likely still testing";
    const NO_CLAIM: &str = "the host carries no pool claim of that session (a host named by a \
                            template never does), unless that session is still testing";

    /// A live lease on the update's pool claim says how long ago it was renewed.
    #[tokio::test]
    async fn unclaimed_attach_names_a_live_pool_claim_of_the_open_update() {
        let host = "hist-live.invalid";
        let (now, _) = history_now();
        let (conn, head) = bobs_update(host);
        let rrid = "SUSE:Maintenance:2:2";
        let conn = with_claim(conn, "bob", rrid, now - 7200, true, now - 300).with_host_time(now);

        let out = unclaimed_attach_notice(host, conn).await;

        assert_eq!(out, format!("{head}; {LIVE_CLAIM}\n"));
    }

    /// An expired lease says the session is gone.
    #[tokio::test]
    async fn unclaimed_attach_names_an_expired_pool_claim_of_the_open_update() {
        let host = "hist-expired.invalid";
        let (now, _) = history_now();
        let (conn, head) = bobs_update(host);
        let rrid = "SUSE:Maintenance:2:2";
        let conn = with_claim(conn, "bob", rrid, now, true, now - 10_000).with_host_time(now);

        let out = unclaimed_attach_notice(host, conn).await;

        assert_eq!(
            out,
            format!(
                "{head}; that session is gone (its pool claim's lease expired, last renewed \
                 166 min ago)\n"
            )
        );
    }

    /// The lease is aged by the host's clock: a day behind this machine's, a
    /// claim renewed five minutes ago by it is live.
    #[tokio::test]
    async fn unclaimed_attach_ages_a_pool_claim_by_the_host_clock() {
        let host = "hist-skew.invalid";
        let (now, _) = history_now();
        let host_now = now - 86_400;
        let (conn, head) = bobs_update(host);
        let rrid = "SUSE:Maintenance:2:2";
        let conn =
            with_claim(conn, "bob", rrid, now, true, host_now - 300).with_host_time(host_now);

        let out = unclaimed_attach_notice(host, conn).await;

        assert_eq!(out, format!("{head}; {LIVE_CLAIM}\n"));
    }

    /// A claim an older release wrote carries no lease, so nothing is judged.
    #[tokio::test]
    async fn unclaimed_attach_keeps_the_notice_for_an_unleased_pool_claim() {
        let host = "hist-unleased.invalid";
        let (now, _) = history_now();
        let (conn, head) = bobs_update(host);
        let rrid = "SUSE:Maintenance:2:2";
        let conn = with_claim(conn, "bob", rrid, now, false, now - 300).with_host_time(now);

        let out = unclaimed_attach_notice(host, conn).await;

        assert_eq!(
            out,
            format!("{head}, unless that session is still testing\n")
        );
    }

    /// A host clock that cannot be read leaves the lease unknown.
    #[tokio::test]
    async fn unclaimed_attach_keeps_the_notice_for_an_unknown_lease() {
        let host = "hist-unknown.invalid";
        let (now, _) = history_now();
        let (conn, head) = bobs_update(host);
        let rrid = "SUSE:Maintenance:2:2";
        let conn = with_claim(conn, "bob", rrid, now, true, now - 10_000);

        let out = unclaimed_attach_notice(host, conn).await;

        assert_eq!(
            out,
            format!("{head}, unless that session is still testing\n")
        );
    }

    /// A host with no pool claim is stated as such.
    #[tokio::test]
    async fn unclaimed_attach_names_a_host_without_a_pool_claim() {
        let host = "hist-free.invalid";
        let (conn, head) = bobs_update(host);

        let out = unclaimed_attach_notice(host, conn).await;

        assert_eq!(out, format!("{head}; {NO_CLAIM}\n"));
    }

    /// A live claim of another user or another RRID is not that session's.
    #[tokio::test]
    async fn unclaimed_attach_ignores_a_pool_claim_of_another_session() {
        let (now, _) = history_now();
        for (user, rrid) in [
            ("alice", "SUSE:Maintenance:2:2"),
            ("bob", "SUSE:Maintenance:3:3"),
        ] {
            let host = "hist-other.invalid";
            let (conn, head) = bobs_update(host);
            let conn = with_claim(conn, user, rrid, now, true, now - 300).with_host_time(now);

            let out = unclaimed_attach_notice(host, conn).await;

            assert_eq!(out, format!("{head}; {NO_CLAIM}\n"), "{user} {rrid}");
        }
    }

    /// The claim is read before this session takes the host: a pool connect
    /// that reaps the dead session's stale claim still names it gone.
    #[tokio::test]
    async fn pool_connect_reads_the_claim_before_taking_it() {
        let (_refhosts_dir, mut config) = config_with_path_refhosts();
        config.lock_wait = 0;
        let (mut s, buf) = history_session(config);
        let rrid = "SUSE:Maintenance:1:1";
        let arbiter = test_arbiter();
        let owner: Owner = ("reg".to_owned(), rrid.to_owned());
        let (now, _) = history_now();
        let host = "hist-reaped.invalid";
        let (conn, head) = bobs_update(host);
        let conn = with_claim(
            conn,
            "bob",
            "SUSE:Maintenance:2:2",
            now - 2 * 86_400,
            true,
            now - 10_000,
        )
        .with_host_time(now);
        let handle = conn.clone();
        s.inject_mock_connection(host, conn);
        wire_pool(
            &mut s,
            arbiter,
            &owner,
            &[("slot", &[host.to_owned()])],
            &[host],
        );

        s.connect_and_add_hosts(
            vec![host.to_owned()],
            rrid,
            &std::collections::HashSet::from([host.to_owned()]),
        )
        .await;

        assert_eq!(s.targets().names(), vec![host.to_owned()]);
        let claim = handle
            .file_contents(mtui_hosts::POOL_LOCK_PATH)
            .expect("the host is claimed");
        assert!(
            String::from_utf8_lossy(&claim).contains(&format!("mtui pool {rrid} ")),
            "the stale claim must have been replaced: {claim:?}"
        );
        let want = format!(
            "{head}; that session is gone (its pool claim's lease expired, last renewed 166 \
             min ago)"
        );
        let out = buf.contents();
        assert!(out.lines().any(|l| l == want), "{out:?}");
    }

    /// Nothing open, nothing more read: no pool claim, no host clock.
    #[tokio::test]
    async fn unclaimed_attach_reads_no_claim_without_an_open_entry() {
        let host = "hist-settled.invalid";
        let (now, _) = history_now();
        let conn = history_host(
            host,
            &format!(
                "{now}:bob:update:SUSE:Maintenance:2:2:pkg-a\n\
                 {now}:bob:downgrade:SUSE:Maintenance:2:2:pkg-a\n"
            ),
        );
        let conn = with_claim(conn, "bob", "SUSE:Maintenance:2:2", now, true, now - 300)
            .with_host_time(now);
        let handle = conn.clone();

        let out = unclaimed_attach_notice(host, conn).await;

        assert_eq!(out, "");
        assert!(
            !handle.commands().iter().any(|c| c == "date +%s"),
            "{:?}",
            handle.commands()
        );
        assert!(
            !handle
                .sftp_ops()
                .iter()
                .any(|op| format!("{op:?}").contains(mtui_hosts::POOL_LOCK_PATH)),
            "{:?}",
            handle.sftp_ops()
        );
    }

    /// A prepare a killed session left behind is named; a bare one is not.
    #[tokio::test]
    async fn add_named_hosts_names_a_prepare_the_history_left_open() {
        let (_refhosts_dir, config) = config_with_path_refhosts();
        let (mut s, buf) = history_session(config);
        let (now, shown) = history_now();
        let host = "hist-prep.invalid";
        s.inject_mock_connection(
            host,
            history_host(
                host,
                &format!(
                    "{now}:bob:prepare:SUSE:Maintenance:2:2:pkg-a pkg-b\n\
                     {now}:carol:prepare:pkg-z\n"
                ),
            ),
        );

        s.add_named_hosts(vec![host.to_owned()]).await;

        assert_eq!(
            buf.contents(),
            format!(
                "warning: {host}: history records a prepare for SUSE:Maintenance:2:2 by bob on \
                 {shown} UTC (pkg-a, pkg-b) with no later update, downgrade or uninstall; its \
                 packages may still be installed; the host carries no pool claim of that \
                 session (a host named by a template never does), unless that session is still \
                 testing\n"
            )
        );
    }

    /// A downgrade sent but never verified leaves the update open and says so.
    #[tokio::test]
    async fn add_named_hosts_names_a_downgrade_sent_but_not_completed() {
        let (_refhosts_dir, config) = config_with_path_refhosts();
        let (mut s, buf) = history_session(config);
        let (now, shown) = history_now();
        let host = "hist-sent.invalid";
        s.inject_mock_connection(
            host,
            history_host(
                host,
                &format!(
                    "{now}:bob:update:SUSE:Maintenance:2:2:pkg-a pkg-b\n\
                     {now}:carol:downgrade-sent:SUSE:Maintenance:2:2:pkg-a pkg-b\n"
                ),
            ),
        );

        s.add_named_hosts(vec![host.to_owned()]).await;

        assert_eq!(
            buf.contents(),
            format!(
                "warning: {host}: history records an update of SUSE:Maintenance:2:2 by bob on \
                 {shown} UTC (pkg-a, pkg-b); a downgrade was sent by carol on {shown} UTC but \
                 none is recorded as completed; it may still be applied; the host carries no \
                 pool claim of that session (a host named by a template never does), unless \
                 that session is still testing\n"
            )
        );
    }

    /// The session's own RRID, as a restarted process reloads it, points at
    /// `downgrade`.
    #[tokio::test]
    async fn add_named_hosts_points_the_loaded_update_at_downgrade() {
        let (_refhosts_dir, config) = config_with_path_refhosts();
        let (mut s, buf) = history_session(config);
        let (now, shown) = history_now();
        let host = "hist-own.invalid";
        s.inject_mock_connection(
            host,
            history_host(
                host,
                &format!("{now}:bob:update:SUSE:Maintenance:1:1:pkg-a\n"),
            ),
        );

        s.add_named_hosts(vec![host.to_owned()]).await;

        assert_eq!(
            buf.contents(),
            format!(
                "warning: {host}: history records an update of SUSE:Maintenance:1:1 by bob on \
                 {shown} UTC (pkg-a) with no later downgrade; it may still be applied; \
                 `downgrade` rolls it back\n"
            )
        );
    }

    /// A user field written to forge a line stays on the notice's one line.
    #[tokio::test]
    async fn add_named_hosts_keeps_a_hostile_history_user_on_one_line() {
        let (_refhosts_dir, config) = config_with_path_refhosts();
        let (mut s, buf) = history_session(config);
        let (now, shown) = history_now();
        let host = "hist-evil.invalid";
        // A raw newline would end the row, so the forgery uses what a row can hold.
        s.inject_mock_connection(
            host,
            history_host(
                host,
                &format!("{now}:bob\rforged\t\u{1b}[2K:update:SUSE:Maintenance:2:2:pkg-a\n"),
            ),
        );

        s.add_named_hosts(vec![host.to_owned()]).await;

        let out = buf.contents();
        assert_eq!(out.lines().count(), 1, "{out:?}");
        assert!(!out.contains(['\r', '\t', '\u{1b}']), "{out:?}");
        assert!(
            out.starts_with(&format!(
                "warning: {host}: history records an update of SUSE:Maintenance:2:2 by bob"
            )),
            "{out:?}"
        );
        assert!(out.contains(&format!("on {shown} UTC (pkg-a)")), "{out:?}");
    }

    /// A backup sibling that serves a failed primary's slot names its history
    /// too: the notices are gathered after the backups attach.
    #[tokio::test]
    async fn pool_backup_sibling_names_an_update_the_history_left_open() {
        use crate::commands::testkit::product_host;

        let (_refhosts_dir, mut config) = config_with_path_refhosts();
        config.connect_timeout = 1;
        config.lock_wait = 0;
        let (mut s, buf) = history_session(config);
        let rrid = "SUSE:Maintenance:1:1";
        let arbiter = test_arbiter();
        let owner: Owner = ("reg".to_owned(), rrid.to_owned());
        let (now, shown) = history_now();
        let (ro, rw) = ("hist-ro-primary.invalid", "hist-rw-sibling.invalid");
        s.inject_mock_connection(ro, product_host(ro, "SLES", "15", "6", true));
        s.inject_mock_connection(
            rw,
            history_host(
                rw,
                &format!("{now}:bob:update:SUSE:Maintenance:2:2:pkg-a\n"),
            ),
        );
        wire_pool(
            &mut s,
            arbiter,
            &owner,
            &[("slot", &[ro.to_owned(), rw.to_owned()])],
            &[ro],
        );

        s.connect_and_add_hosts(
            vec![ro.to_owned()],
            rrid,
            &std::collections::HashSet::from([ro.to_owned()]),
        )
        .await;

        assert_eq!(s.targets().names(), vec![rw.to_owned()]);
        let want = format!(
            "warning: {rw}: history records an update of SUSE:Maintenance:2:2 by bob on \
             {shown} UTC (pkg-a) with no later downgrade; it may still be applied; the host \
             carries no pool claim of that session (a host named by a template never does), \
             unless that session is still testing"
        );
        let out = buf.contents();
        assert!(out.lines().any(|l| l == want), "{out:?}");
    }

    /// A host refused at its claim names nothing, though its history was read
    /// before the claim.
    #[tokio::test]
    async fn add_named_hosts_names_nothing_on_a_refused_host() {
        let (_refhosts_dir, config) = config_with_path_refhosts();
        let (mut s, buf) = history_session(config);
        let arbiter = test_arbiter();
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        {
            let base = s.metadata_mut().base_mut();
            base.arbiter = Some(arbiter);
            base.owner = Some(owner);
        }
        let (now, _) = history_now();
        let host = "hist-held.invalid";
        let foreign =
            format!("{now}:otheruser:99:mtui pool SUSE:Maintenance:2:2 [bob]").into_bytes();
        let conn = history_host(
            host,
            &format!("{now}:bob:update:SUSE:Maintenance:2:2:pkg-a\n"),
        )
        .with_file(mtui_hosts::POOL_LOCK_PATH, foreign);
        s.inject_mock_connection(host, conn.clone());

        let refused = s.add_named_hosts(vec![host.to_owned()]).await;

        assert_eq!(refused.len(), 1, "{refused:?}");
        assert!(
            conn.commands().iter().any(|c| c == HISTORY_READ),
            "fixture must arm the notice: {:?}",
            conn.commands()
        );
        assert_eq!(buf.contents(), "");
    }

    /// Under `load_template`'s pool draw every refused host is named, the
    /// backup siblings tried after the primary included, and none is locked.
    #[tokio::test]
    async fn load_template_names_every_refused_pool_host() {
        use crate::commands::testkit::product_host;

        let (_refhosts_dir, mut config) = config_with_path_refhosts();
        config.connect_timeout = 1;
        let tp = "base=sles(major=15,minor=5);arch=[x86_64]";
        let candidates = resolve_testplatform_hosts(&config, &[tp.to_owned()]).await;
        assert!(
            candidates.len() >= 2,
            "a slot needs a sibling: {candidates:?}"
        );
        let (mut s, buf) = locking_session(config, &[], &[tp]);
        let conns: Vec<MockConnection> = candidates
            .iter()
            .map(|h| product_host(h, "SLES", "15", "5", true))
            .collect();
        for (h, c) in candidates.iter().zip(&conns) {
            s.inject_mock_connection(h, c.clone());
        }

        s.autoconnect_active("SUSE:Maintenance:1:1").await;

        assert!(s.targets().is_empty());
        let out = buf.contents();
        for (h, c) in candidates.iter().zip(&conns) {
            assert!(
                out.contains(&format!(
                    "skipped {h}: no command set for SLES 15-SP5, transactional"
                )),
                "{h} not named: {out:?}"
            );
            assert!(!holds_a_lock(c), "{h} was locked");
        }
    }

    /// An operation-lock line written by `user` as `pid`, `age` seconds ago.
    fn op_lock_line(user: &str, pid: u32, age: u64) -> Vec<u8> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        format!("{}:{user}:{pid}", now - age).into_bytes()
    }

    /// A host with a command set whose operation lock file holds `lock`.
    fn locked_host(host: &str, lock: Vec<u8>) -> MockConnection {
        crate::commands::testkit::product_host(host, "SLES", "15", "6", false)
            .with_file(mtui_hosts::TARGET_LOCK_PATH, lock)
    }

    /// A host with a command set and no lock.
    fn free_host(host: &str) -> MockConnection {
        crate::commands::testkit::product_host(host, "SLES", "15", "6", false)
    }

    /// Draws `primary` from a slot of `candidates` in a fresh pool session
    /// and returns the session, the arbiter and what the attach reported.
    async fn draw_pool_primary(
        conns: &[(&str, MockConnection)],
        primary: &str,
    ) -> (
        tempfile::TempDir,
        Session,
        &'static HostArbiter,
        Vec<Unserved>,
        Vec<(String, HostFailure)>,
    ) {
        let (refhosts_dir, mut s, arbiter, owner, rrid) = pool_session(1, 0);
        for (h, c) in conns {
            s.inject_mock_connection(h, c.clone());
        }
        let candidates: Vec<String> = conns.iter().map(|(h, _)| (*h).to_owned()).collect();
        wire_pool(
            &mut s,
            arbiter,
            &owner,
            &[("slot", &candidates)],
            &[primary],
        );
        let (unserved, failures) = s
            .connect_and_add_hosts(
                vec![primary.to_owned()],
                rrid,
                &std::collections::HashSet::from([primary.to_owned()]),
            )
            .await;
        (refhosts_dir, s, arbiter, unserved, failures)
    }

    /// A pool draw whose primary another owner's live operation lock holds
    /// goes to a sibling; the primary is neither claimed nor relocked.
    #[tokio::test]
    async fn pool_host_under_a_foreign_operation_lock_yields_its_slot_to_a_sibling() {
        let (held, free) = ("held-primary.invalid", "free-sibling.invalid");
        let lock = op_lock_line("otheruser", 99, 60);
        let held_conn = locked_host(held, lock.clone());
        let free_conn = free_host(free);

        let (_dir, s, arbiter, unserved, failures) = draw_pool_primary(
            &[(held, held_conn.clone()), (free, free_conn.clone())],
            held,
        )
        .await;

        assert!(unserved.is_empty(), "{unserved:?}");
        assert_eq!(s.targets().names(), vec![free.to_owned()]);
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert_eq!(failures[0].0, held);
        assert!(
            failures[0]
                .1
                .render()
                .starts_with("operation lock held by otheruser since "),
            "{failures:?}"
        );
        assert_eq!(arbiter.owner_of(held), None);
        assert!(!s.metadata().base().pool_claims.contains(held));
        assert!(
            held_conn
                .file_contents(mtui_hosts::POOL_LOCK_PATH)
                .is_none()
        );
        assert_eq!(
            held_conn.file_contents(mtui_hosts::TARGET_LOCK_PATH),
            Some(lock)
        );
        assert!(
            free_conn
                .file_contents(mtui_hosts::POOL_LOCK_PATH)
                .is_some(),
            "the sibling's claim must be observable, or the check above proves nothing"
        );
    }

    #[tokio::test]
    async fn a_pool_host_under_a_hostile_owners_lock_names_it_as_one_clean_line() {
        use crate::commands::testkit::log_capture;
        use mtui_types::fixtures::{hostile_inline, hostile_inline_shown};
        let held = "held-primary.invalid";
        let conn = locked_host(held, op_lock_line(&hostile_inline(80), 99, 60));

        log_capture::start();
        let (_dir, _s, _arbiter, _unserved, failures) =
            draw_pool_primary(&[(held, conn)], held).await;
        let events: Vec<String> = log_capture::take()
            .into_iter()
            .map(|e| e.fields)
            .filter(|f| f.contains("operation lock held elsewhere"))
            .collect();

        let [(_, failure @ HostFailure::OperationLocked { since, .. })] = &failures[..] else {
            panic!("{failures:?}");
        };
        let user = hostile_inline_shown(80);
        assert_eq!(
            failure.render(),
            format!("operation lock held by {user} since {since}")
        );
        assert_eq!(
            events,
            [format!(
                " message=operation lock held elsewhere; skipping host={held} by={user} \
                 since={since}"
            )]
        );
    }

    /// A busy sibling is no news once another host serves its slot.
    #[test]
    fn a_host_held_in_this_process_is_not_named_beside_a_served_slot() {
        let holder = Some("SUSE:Maintenance:2:2".to_owned());
        let failures = [("h1".to_owned(), HostFailure::HeldHere(holder))];
        assert!(refused_hosts(&failures, &[]).is_empty());
    }

    #[test]
    fn a_hostile_claim_is_named_as_one_clean_bounded_line() {
        use mtui_types::fixtures::{hostile_inline, hostile_inline_shown};
        assert_eq!(
            HostFailure::ClaimedBy(Some(hostile_inline(300))).render(),
            format!("claimed by {}", hostile_inline_shown(300))
        );
        assert_eq!(
            HostFailure::ClaimedBy(Some("\u{202e}".to_owned())).render(),
            "claimed remotely"
        );
        assert_eq!(
            HostFailure::HeldHere(None).render(),
            "claimed in this mtui process"
        );
    }

    /// The same user's lock from another mtui process is foreign: this
    /// session could not take that host's operation lock either.
    #[tokio::test]
    async fn pool_host_locked_by_another_process_of_ours_is_skipped() {
        let user = Config::default().session_user;
        let (held, free) = ("own-user-primary.invalid", "own-user-sibling.invalid");
        let held_conn = locked_host(held, op_lock_line(&user, std::process::id() + 1, 60));

        let (_dir, s, _arbiter, _unserved, failures) =
            draw_pool_primary(&[(held, held_conn.clone()), (free, free_host(free))], held).await;

        assert_eq!(s.targets().names(), vec![free.to_owned()]);
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert!(
            held_conn
                .file_contents(mtui_hosts::POOL_LOCK_PATH)
                .is_none()
        );
    }

    /// A lock this process holds is no reason to skip the host.
    #[tokio::test]
    async fn pool_host_under_our_own_operation_lock_attaches() {
        let user = Config::default().session_user;
        let (mine, other) = ("own-lock-primary.invalid", "own-lock-sibling.invalid");
        let conn = locked_host(mine, op_lock_line(&user, std::process::id(), 60));

        let (_dir, s, _arbiter, unserved, failures) =
            draw_pool_primary(&[(mine, conn.clone()), (other, free_host(other))], mine).await;

        assert!(unserved.is_empty() && failures.is_empty(), "{failures:?}");
        assert_eq!(s.targets().names(), vec![mine.to_owned()]);
        assert!(conn.file_contents(mtui_hosts::POOL_LOCK_PATH).is_some());
    }

    /// A stale foreign lock is reaped on connect, so its host is drawn.
    #[tokio::test]
    async fn pool_host_under_a_stale_foreign_lock_is_reaped_and_attached() {
        let (stale, other) = ("stale-primary.invalid", "stale-sibling.invalid");
        let conn = locked_host(stale, op_lock_line("otheruser", 99, 2 * 86_400));

        let (_dir, s, _arbiter, unserved, failures) =
            draw_pool_primary(&[(stale, conn.clone()), (other, free_host(other))], stale).await;

        assert!(unserved.is_empty() && failures.is_empty(), "{failures:?}");
        assert_eq!(s.targets().names(), vec![stale.to_owned()]);
        assert!(conn.file_contents(mtui_hosts::TARGET_LOCK_PATH).is_none());
        assert!(conn.file_contents(mtui_hosts::POOL_LOCK_PATH).is_some());
    }

    /// An operation lock that cannot be read does not skip a pool draw, as it
    /// does not fail the connect.
    #[tokio::test]
    async fn pool_host_with_an_unreadable_operation_lock_attaches() {
        let (host, other) = ("unreadable-primary.invalid", "unreadable-sibling.invalid");
        let conn = free_host(host).with_open_error(mtui_hosts::TARGET_LOCK_PATH);

        let (_dir, s, _arbiter, unserved, failures) =
            draw_pool_primary(&[(host, conn), (other, free_host(other))], host).await;

        assert!(unserved.is_empty() && failures.is_empty(), "{failures:?}");
        assert_eq!(s.targets().names(), vec![host.to_owned()]);
    }

    /// With every candidate under a foreign lock the slot is unserved, its
    /// line names the holder per host, and no claim is left anywhere.
    #[tokio::test]
    async fn pool_slot_with_every_candidate_locked_names_the_holder() {
        let (first, second) = ("locked-first.invalid", "locked-second.invalid");
        let first_conn = locked_host(first, op_lock_line("otheruser", 99, 60));
        let second_conn = locked_host(second, op_lock_line("thirduser", 98, 60));

        let (_dir, s, arbiter, unserved, _failures) = draw_pool_primary(
            &[(first, first_conn.clone()), (second, second_conn.clone())],
            first,
        )
        .await;

        assert_eq!(unserved.len(), 1, "{unserved:?}");
        let line = unserved[0].render();
        assert!(
            line.starts_with("unserved slot slot: no candidate connected (")
                && line.contains(&format!("{first}: operation lock held by otheruser since "))
                && line.contains(&format!(
                    "{second}: operation lock held by thirduser since "
                )),
            "{line}"
        );
        assert!(s.targets().is_empty());
        assert!(s.metadata().base().pool_claims.is_empty());
        assert_eq!(arbiter.owner_of(first), None);
        assert_eq!(arbiter.owner_of(second), None);
        assert!(
            first_conn
                .file_contents(mtui_hosts::POOL_LOCK_PATH)
                .is_none()
        );
        assert!(
            second_conn
                .file_contents(mtui_hosts::POOL_LOCK_PATH)
                .is_none()
        );
    }

    /// The backup step skips a sibling under a foreign lock for the next
    /// one, and names it though the slot is served.
    #[tokio::test]
    async fn backup_skips_a_locked_sibling() {
        use crate::commands::testkit::product_host;

        let (ro, held, free) = (
            "ro-backup-primary.invalid",
            "held-backup.invalid",
            "free-backup.invalid",
        );
        let held_conn = locked_host(held, op_lock_line("otheruser", 99, 60));

        let (_dir, s, arbiter, unserved, failures) = draw_pool_primary(
            &[
                (ro, product_host(ro, "SLES", "15", "6", true)),
                (held, held_conn.clone()),
                (free, free_host(free)),
            ],
            ro,
        )
        .await;

        assert!(unserved.is_empty(), "{unserved:?}");
        assert_eq!(s.targets().names(), vec![free.to_owned()]);
        assert_eq!(arbiter.owner_of(held), None);
        assert!(
            held_conn
                .file_contents(mtui_hosts::POOL_LOCK_PATH)
                .is_none()
        );
        let named: Vec<String> = refused_hosts(&failures, &unserved)
            .into_iter()
            .map(|(h, f)| format!("{h}: {}", f.render()))
            .collect();
        assert_eq!(named.len(), 2, "{named:?}");
        assert!(
            named[0].starts_with(&format!("{held}: operation lock held by otheruser since ")),
            "{named:?}"
        );
        assert_eq!(named[1], format!("{ro}: {SLES15_RO_REFUSAL}"));
    }

    /// A host named explicitly attaches under a foreign operation lock: only
    /// a pool draw is skipped for it.
    #[tokio::test]
    async fn named_host_under_a_foreign_operation_lock_still_attaches() {
        let (_refhosts_dir, mut s, arbiter, owner, _rrid) = pool_session(1, 0);
        wire_pool(&mut s, arbiter, &owner, &[], &[]);
        let host = "named-locked.invalid";
        let lock = op_lock_line("otheruser", 99, 60);
        let conn = locked_host(host, lock.clone());
        s.inject_mock_connection(host, conn.clone());

        let refused = s.add_named_hosts(vec![host.to_owned()]).await;

        assert!(refused.is_empty(), "{refused:?}");
        assert_eq!(s.targets().names(), vec![host.to_owned()]);
        assert_eq!(conn.file_contents(mtui_hosts::TARGET_LOCK_PATH), Some(lock));
        assert!(
            conn.file_contents(mtui_hosts::POOL_LOCK_PATH).is_some(),
            "a named host is claimed like a pool draw, so only the draw rule can tell them apart"
        );
    }

    /// A drawn host whose PI lock cannot be written still attaches, and the
    /// load names the missing lock on one line.
    #[tokio::test]
    async fn load_template_names_a_drawn_host_attached_without_its_testing_lock() {
        let host = "drawn-unwritable.invalid";
        let path = mtui_hosts::TARGET_LOCK_PATH;
        let conn = free_host(host).with_exclusive_write_error(path);
        let (_refhosts_dir, mut s, buf) = one_host_slot_session(host, &conn);

        s.autoconnect_active("SUSE:Maintenance:1:1").await;

        assert_eq!(s.targets().names(), vec![host.to_owned()]);
        assert!(s.metadata().base().pool_claims.contains(host));
        let out = buf.contents();
        assert!(!out.contains("skipped"), "{out:?}");
        let why = format!("sftp error on {host}: scripted exclusive-create failure: {path}");
        let (lead, rest) = no_testing_lock(host, &why);
        assert_eq!(out, format!("{lead}{rest}"));
    }

    /// The start and the end of the line for `host` attached without a confirmed
    /// testing lock because `why`.
    fn no_testing_lock(host: &str, why: &str) -> (String, String) {
        (
            format!("warning: {host}: attached without a confirmed testing lock ({why}"),
            ")\n".to_owned(),
        )
    }

    /// Attaches `conn` as a named host of a Product Increment and returns what
    /// `add_host -t` prints.
    async fn add_named_output(host: &str, conn: MockConnection, comment: &str) -> String {
        use crate::Command;
        use crate::commands::testkit::matches;

        let (_refhosts_dir, config) = config_with_path_refhosts();
        let (mut s, buf) = locking_session(config, &[], &[]);
        s.hold_assumed = true;
        s.metadata_mut().base_mut().lock_comment = comment.to_owned();
        s.inject_mock_connection(host, conn);
        let args = matches(&crate::commands::AddHost, &["-t", host]);
        crate::commands::AddHost
            .call(&mut s, &args)
            .await
            .expect("attached all the same");
        assert_eq!(s.targets().names(), [host]);
        buf.contents()
    }

    #[tokio::test]
    async fn add_host_names_who_holds_the_testing_lock_it_did_not_get() {
        let host = "named-held.invalid";
        let me = Config::default().session_user;
        for (user, held) in [
            ("otheruser", "held by otheruser since ".to_owned()),
            (me.as_str(), format!("held by {me} (you) since ")),
        ] {
            let conn = locked_host(host, op_lock_line(user, 99, 60));

            let out = add_named_output(host, conn, "mtui pi").await;

            let (lead, rest) = no_testing_lock(host, &held);
            let rest = format!("{rest}added {host}\n");
            assert!(out.starts_with(&lead) && out.ends_with(&rest), "{out:?}");
            assert_eq!(out.lines().count(), 2, "{out:?}");
        }
    }

    #[tokio::test]
    async fn add_host_says_why_the_testing_lock_could_not_be_written() {
        let host = "named-unwritable.invalid";
        let path = mtui_hosts::TARGET_LOCK_PATH;
        // Past the time an unreadable file is given to settle, and not stale yet.
        let minute_ago = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            - 60;
        let garbage = locked_host(host, b"garbage".to_vec()).with_mtime(path, minute_ago);
        for (conn, why) in [
            (
                free_host(host).with_exclusive_write_error(path),
                format!("sftp error on {host}: scripted exclusive-create failure: {path}"),
            ),
            (
                free_host(host)
                    .with_exclusive_write_left_empty(path)
                    .failing_sftp_remove()
                    .with_mtime(path, minute_ago),
                format!("sftp error on {host}: writing {path} failed: scripted write failure"),
            ),
            (garbage, format!("lock file {path} is empty or unparseable")),
        ] {
            let out = add_named_output(host, conn, "mtui pi").await;

            let (lead, rest) = no_testing_lock(host, &why);
            assert_eq!(out, format!("{lead}{rest}added {host}\n"));
        }
    }

    /// The reason is cut, not the line: its end is still there.
    #[tokio::test]
    async fn add_host_cuts_a_long_reason_for_a_missing_testing_lock() {
        let host = "named-wordy.invalid";
        let path = mtui_hosts::TARGET_LOCK_PATH;
        let conn = free_host(host).with_exclusive_write_error_text(path, "x".repeat(100_000));

        let out = add_named_output(host, conn, "mtui pi").await;

        let why = format!("sftp error on {host}: {}", "x".repeat(MESSAGE_LIMIT));
        let why = format!("{}…[truncated]", &why[..MESSAGE_LIMIT]);
        let (lead, rest) = no_testing_lock(host, &why);
        assert_eq!(out, format!("{lead}{rest}added {host}\n"));
    }

    /// Our line is on the host, but neither its write nor the read that would
    /// settle it was answered: the lock is not missing, only unconfirmed.
    #[tokio::test]
    async fn add_host_calls_a_testing_lock_it_could_not_read_back_unconfirmed() {
        let host = "named-landed.invalid";
        let path = mtui_hosts::TARGET_LOCK_PATH;
        let conn = free_host(host)
            .with_exclusive_write_timeout(path)
            // The connect-time check reads the file first.
            .with_nth_open_timeout(path, 2);

        let out = add_named_output(host, conn.clone(), "mtui pi").await;

        let line = conn.file_contents(path).expect("fixture: nothing landed");
        assert!(line.ends_with(b":mtui pi"), "fixture: not our line");
        let why = HostError::SftpTimeout {
            host: host.to_owned(),
            path: path.to_owned(),
        };
        let (lead, rest) = no_testing_lock(host, &why.to_string());
        assert_eq!(out, format!("{lead}{rest}added {host}\n"));
    }

    /// An aborted batch prints nothing, so a failed write must reach the log at
    /// its default level; someone else's lock is no failure.
    #[tokio::test]
    async fn a_testing_lock_that_failed_is_logged_as_a_warning() {
        use crate::commands::testkit::log_capture;
        use tracing::Level;

        let path = mtui_hosts::TARGET_LOCK_PATH;
        for (conn, level) in [
            (
                free_host("h1").with_exclusive_write_error(path),
                Level::WARN,
            ),
            (
                locked_host("h1", op_lock_line("otheruser", 99, 60)),
                Level::DEBUG,
            ),
        ] {
            let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
            log_capture::start();

            let missing = Session::autolock_target(&mut t, "mtui pi").await;

            assert!(missing.is_some(), "fixture: locked");
            let levels: Vec<Level> = log_capture::take()
                .into_iter()
                .filter(|e| e.message.as_deref().is_some_and(|m| m.contains("autolock")))
                .map(|e| e.level)
                .collect();
            assert_eq!(levels, [level]);
        }
    }

    /// Only a Product Increment takes a testing lock, and one that was taken
    /// needs no line.
    #[tokio::test]
    async fn add_host_is_silent_about_a_testing_lock_it_took_or_does_not_need() {
        let host = "named-quiet.invalid";
        let held = locked_host(host, op_lock_line("otheruser", 99, 60));
        for (conn, comment) in [(free_host(host), "mtui pi"), (held, "")] {
            let out = add_named_output(host, conn, comment).await;
            assert_eq!(out, format!("added {host}\n"), "{comment:?}");
        }
    }

    #[tokio::test]
    async fn a_testing_lock_another_session_holds_is_named_by_its_update() {
        let (_refhosts_dir, config) = config_with_path_refhosts();
        let host = "held-by-sibling.invalid";
        let conn = free_host(host);
        let (mut s, buf) = locking_session(config, &[], &[]);
        s.inject_mock_connection(host, conn.clone());
        let mut other = Target::with_connection(host, TargetState::Enabled, Box::new(conn));
        other.set_op_lock_holders(s.op_lock_holders.clone());
        other.set_rrid("SUSE:PI:1:1");
        other.lock("testing of SUSE:PI:1:1").await.expect("free");

        s.add_named_hosts(vec![host.to_owned()]).await;

        let held = "held by this mtui process (SUSE:PI:1:1), another template or session";
        let (lead, rest) = no_testing_lock(host, held);
        assert_eq!(buf.contents(), format!("{lead}{rest}"));
    }

    /// Both a drawn host and its backup sibling, whose slot the refused primary
    /// leaves.
    #[tokio::test]
    async fn a_pool_host_attached_without_its_testing_lock_is_named() {
        use crate::commands::testkit::product_host;

        let path = mtui_hosts::TARGET_LOCK_PATH;
        let (ro, host) = ("ro-primary-o9.invalid", "unwritable-o9.invalid");
        let unwritable = || free_host(host).with_exclusive_write_error(path);
        for primary in [host, ro] {
            let (_dir, mut s, arbiter, owner, rrid) = pool_session(1, 0);
            let buf = crate::commands::testkit::Buffer::new();
            s.display = crate::display::CommandPromptDisplay::with_sink(
                Box::new(buf.clone()),
                crate::display::ColorMode::Never,
            );
            s.metadata_mut().base_mut().lock_comment = "mtui pi".to_owned();
            s.inject_mock_connection(host, unwritable());
            s.inject_mock_connection(ro, product_host(ro, "SLES", "15", "6", true));
            let slot = [primary.to_owned(), host.to_owned()];
            let slot = if primary == host { &slot[..1] } else { &slot };
            wire_pool(&mut s, arbiter, &owner, &[("slot", slot)], &[primary]);
            let primaries = std::collections::HashSet::from([primary.to_owned()]);

            s.connect_and_add_hosts(vec![primary.to_owned()], rrid, &primaries)
                .await;

            assert_eq!(s.targets().names(), [host], "{primary}");
            let (lead, _) = no_testing_lock(host, "sftp error on ");
            let out = buf.contents();
            assert_eq!(out.matches(&lead).count(), 1, "{primary}: {out:?}");
        }
    }

    /// A reason read from a host cannot forge a second line.
    #[test]
    fn a_missing_testing_lock_is_named_on_one_line() {
        let (_refhosts_dir, config) = config_with_path_refhosts();
        let (mut s, buf) = locking_session(config, &[], &[]);

        let conn = Box::new(MockConnection::new("h1"));
        let mut target = Target::with_connection("h1\nh9", TargetState::Enabled, conn);
        target.set_missing_lock(Some("denied\nh2: ok\u{1b}[2J".to_owned()));
        s.targets_mut().add(target);
        s.show_missing_lock("h1\nh9");

        let (lead, rest) = no_testing_lock("h1 h9", "denied h2: ok");
        assert_eq!(buf.contents(), format!("{lead}{rest}"));
    }

    /// The lock is on the host and on record: only its lease could not be set up.
    #[tokio::test]
    async fn a_testing_lock_held_despite_an_error_is_not_called_missing() {
        let path = mtui_hosts::TARGET_LOCK_PATH;
        let conn = MockConnection::new("h1")
            .with_host_time(1_700_000_000)
            .with_failing_touch()
            .with_overwrite_error(path);
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn.clone()));
        t.set_lease(mtui_hosts::target::lease::LeaseKeeper::new(
            "inst1",
            &Config::default(),
        ));

        let missing = Session::autolock_target(&mut t, "mtui pi").await;

        assert!(t.holds_operation_lock(), "fixture: not held");
        assert_eq!(missing, None);
    }

    // --- previous installation checks select no host -----------------------

    /// A refhosts.yml of `hosts` as SLES 15 SP`sp` x86_64: the rows
    /// `product_host(host, "SLES", "15", sp, _)` matches, so an attach shows
    /// no drift.
    fn sles15_refhosts_yml(hosts: &[&str], sp: u8) -> String {
        let mut yml = "default:\n".to_owned();
        for host in hosts {
            yml.push_str(&format!(
                "  - name: {host}\n    arch: x86_64\n    product:\n      name: sles\n      \
                 version:\n        major: 15\n        minor: SP{sp}\n"
            ));
        }
        yml
    }

    /// The one testplatform slot [`sles15_refhosts_yml`] serves for `sp`.
    fn sles15_tp(sp: u8) -> String {
        format!("base=sles(major=15,minor=SP{sp});arch=[x86_64]")
    }

    /// Three interchangeable hosts of one slot, drawn in this order.
    const TRIO: [&str; 3] = ["h1.invalid", "h2.invalid", "h3.invalid"];

    /// How a [`Trio`] attaches its hosts.
    #[derive(Clone, Copy, Debug)]
    enum Via {
        /// `load_template`'s autoconnect.
        Load,
        /// `add_host` without `-t`.
        AddHost,
    }

    /// A session over [`TRIO`], every host reachable with a command set, whose
    /// report records previous installation checks on some of them and asks
    /// for some testplatforms; with its own arbiter, no PI lock, no lock wait,
    /// and `locked` under another owner's live operation lock.
    struct Trio {
        _refhosts_dir: tempfile::TempDir,
        s: Session,
        buf: crate::commands::testkit::Buffer,
        conns: [(&'static str, MockConnection); 3],
        locked: Vec<String>,
        lock: Vec<u8>,
    }

    /// What an attach did to each [`TRIO`] host, as sorted host lists.
    #[derive(Debug, PartialEq)]
    struct TrioEffects {
        attached: Vec<String>,
        /// Hosts whose connection saw a command, an SFTP operation or a dial.
        contacted: Vec<String>,
        /// The report's pool claims.
        claimed: Vec<String>,
        /// Hosts the report holds in its arbiter.
        held: Vec<String>,
        /// Hosts carrying a remote pool claim.
        pool_locked: Vec<String>,
        /// `host: reason` of each `skipped` line, cut before any `since`.
        skipped: Vec<String>,
    }

    impl TrioEffects {
        /// `attached` drawn, claimed and held, after contacting `contacted` and
        /// skipping `skipped`.
        fn drawn(attached: &[&str], contacted: &[&str], skipped: &[&str]) -> Self {
            let list = |hosts: &[&str]| hosts.iter().map(|h| (*h).to_owned()).collect::<Vec<_>>();
            Self {
                attached: list(attached),
                contacted: list(contacted),
                claimed: list(attached),
                held: list(attached),
                pool_locked: list(attached),
                skipped: list(skipped),
            }
        }
    }

    impl Trio {
        fn new(history: &[&str], platforms: &[&str], locked: &[&str]) -> Self {
            let (dir, mut config) = config_with_refhosts_yml(&sles15_refhosts_yml(&TRIO, 5));
            config.connect_timeout = 1;
            config.lock_wait = 0;
            config.lock_wait_poll = 0;
            let (mut s, buf) = locking_session(config, history, platforms);
            s.metadata_mut().base_mut().lock_comment.clear();
            s.shuffle = no_shuffle;
            s.hold_assumed = true;
            let lock = op_lock_line("otheruser", 99, 60);
            let conns = TRIO.map(|h| {
                let conn = crate::commands::testkit::product_host(h, "SLES", "15", "5", false);
                let conn = if locked.contains(&h) {
                    conn.with_file(mtui_hosts::TARGET_LOCK_PATH, lock.clone())
                } else {
                    conn
                };
                s.inject_mock_connection(h, conn.clone());
                (h, conn)
            });
            Self {
                _refhosts_dir: dir,
                s,
                buf,
                conns,
                locked: locked.iter().map(|h| (*h).to_owned()).collect(),
                lock,
            }
        }

        async fn attach(&mut self, via: Via) {
            match via {
                Via::Load => {
                    let cancelled = self.s.autoconnect_active("SUSE:Maintenance:1:1").await;
                    assert!(!cancelled, "nothing cancelled the load");
                }
                Via::AddHost => {
                    let add = crate::commands::AddHost;
                    let args = crate::commands::testkit::matches(&add, &[]);
                    crate::command::Command::call(&add, &mut self.s, &args)
                        .await
                        .expect("add_host");
                }
            }
        }

        fn effects(&self) -> TrioEffects {
            let base = self.s.metadata().base();
            let arbiter = base.arbiter.expect("arbiter wired");
            let owner = base.owner.clone().expect("owner wired");
            let hosts = |pick: &dyn Fn(&str, &MockConnection) -> bool| -> Vec<String> {
                self.conns
                    .iter()
                    .filter(|(h, c)| pick(h, c))
                    .map(|(h, _)| (*h).to_owned())
                    .collect()
            };
            let mut attached = self.s.targets().names();
            attached.sort();
            let mut claimed: Vec<String> = base.pool_claims.iter().cloned().collect();
            claimed.sort();
            TrioEffects {
                attached,
                contacted: hosts(&|_, c| !c.events().is_empty() || c.reconnect_count() > 0),
                claimed,
                held: hosts(&|h, _| arbiter.owner_of(h).as_ref() == Some(&owner)),
                pool_locked: hosts(&|_, c| c.file_contents(mtui_hosts::POOL_LOCK_PATH).is_some()),
                skipped: self
                    .buf
                    .contents()
                    .lines()
                    .filter_map(|l| l.strip_prefix("skipped "))
                    .map(|l| l.split(" since ").next().unwrap_or(l).to_owned())
                    .collect(),
            }
        }

        /// Every `locked` host still carries the other owner's lock, byte for byte.
        fn assert_foreign_locks_intact(&self) {
            for (h, c) in &self.conns {
                if self.locked.iter().any(|l| l == h) {
                    assert_eq!(
                        c.file_contents(mtui_hosts::TARGET_LOCK_PATH),
                        Some(self.lock.clone()),
                        "{h}"
                    );
                }
            }
        }

        /// Tears the report down as `unload` does: nothing of its own is left
        /// claimed, and every foreign lock stays as it was.
        async fn tear_down(mut self) {
            let report = self.s.metadata_mut();
            report.release_pool_claims(Duration::from_secs(5)).await;
            report.base_mut().targets.close(None).await;
            let left = self.effects();
            assert!(
                left.claimed.is_empty() && left.held.is_empty() && left.pool_locked.is_empty(),
                "{left:?}"
            );
            self.assert_foreign_locks_intact();
        }
    }

    /// Attaches a [`Trio`] via `via` with no previous installation check, then
    /// an otherwise identical one recording checks on `history`, and returns
    /// both effects. Each keeps its checks loaded and tears down clean.
    async fn trio_pair(
        history: &[&str],
        platforms: &[&str],
        locked: &[&str],
        via: Via,
        setup: fn(&mut Trio),
    ) -> (TrioEffects, TrioEffects) {
        let mut runs = Vec::new();
        for recorded in [&[][..], history] {
            let mut trio = Trio::new(recorded, platforms, locked);
            setup(&mut trio);
            trio.attach(via).await;
            let effects = trio.effects();
            let checks: std::collections::HashSet<String> =
                recorded.iter().map(|h| (*h).to_owned()).collect();
            assert_eq!(trio.s.metadata().base().hostnames, checks, "checks lost");
            trio.assert_foreign_locks_intact();
            trio.tear_down().await;
            runs.push(effects);
        }
        let checked = runs.pop().expect("checked run");
        (runs.pop().expect("control run"), checked)
    }

    /// A previous installation check on a host the draw did not pick adds no
    /// host: only the drawn primary is dialled, claimed and attached.
    #[tokio::test]
    async fn a_checked_host_beside_the_draw_is_not_attached() {
        let tp = sles15_tp(5);

        let (control, checked) = trio_pair(&[TRIO[1]], &[&tp], &[], Via::Load, |_| {}).await;

        assert_eq!(control, TrioEffects::drawn(&[TRIO[0]], &[TRIO[0]], &[]));
        assert_eq!(checked, control);
    }

    /// A drawn primary under another owner's operation lock yields its slot to
    /// a sibling though a previous installation check names it.
    #[tokio::test]
    async fn a_checked_primary_under_a_foreign_operation_lock_yields_its_slot() {
        let tp = sles15_tp(5);

        let (control, checked) = trio_pair(&[TRIO[0]], &[&tp], &[TRIO[0]], Via::Load, |_| {}).await;

        let skipped = format!("{}: operation lock held by otheruser", TRIO[0]);
        assert_eq!(
            control,
            TrioEffects::drawn(&[TRIO[1]], &TRIO[..2], &[&skipped])
        );
        assert_eq!(checked, control);
    }

    /// A backup sibling under another owner's operation lock is skipped for the
    /// next one though a previous installation check names it, by the load and
    /// by a bare `add_host` alike.
    #[tokio::test]
    async fn a_checked_backup_under_a_foreign_operation_lock_is_skipped() {
        let tp = sles15_tp(5);
        let skipped: Vec<String> = TRIO[..2]
            .iter()
            .map(|h| format!("{h}: operation lock held by otheruser"))
            .collect();
        let skipped: Vec<&str> = skipped.iter().map(String::as_str).collect();

        for via in [Via::Load, Via::AddHost] {
            let (control, checked) = trio_pair(&[TRIO[1]], &[&tp], &TRIO[..2], via, |_| {}).await;

            assert_eq!(
                control,
                TrioEffects::drawn(&[TRIO[2]], &TRIO, &skipped),
                "{via:?}"
            );
            assert_eq!(checked, control, "{via:?}");
        }
    }

    /// With no testplatform to draw from, none the inventory serves, or no
    /// inventory, previous installation checks dial no host.
    #[tokio::test]
    async fn checked_hosts_without_a_drawable_testplatform_are_not_dialled() {
        let tp = sles15_tp(5);
        let mut live = Trio::new(&[], &[&tp], &[]);
        live.attach(Via::Load).await;
        assert_eq!(
            live.effects(),
            TrioEffects::drawn(&[TRIO[0]], &[TRIO[0]], &[]),
            "the fixture draws, or the cases below prove nothing"
        );
        live.tear_down().await;

        let unmatched = "base=sles(major=99,minor=SP9);arch=[x86_64]";
        let keep: fn(&mut Trio) = |_| {};
        let no_inventory: fn(&mut Trio) =
            |t| t.s.config.refhosts_path = "/nonexistent/refhosts.yml".into();
        for (platforms, setup) in [
            (&[][..], keep),
            (&[unmatched][..], keep),
            (&[tp.as_str()][..], no_inventory),
        ] {
            let (control, checked) = trio_pair(&TRIO[..2], platforms, &[], Via::Load, setup).await;

            assert_eq!(control, TrioEffects::drawn(&[], &[], &[]), "{platforms:?}");
            assert_eq!(checked, control, "{platforms:?}");
        }
    }

    /// A bare `add_host` treats its drawn primary as a pool draw though a
    /// previous installation check names it: under another owner's operation
    /// lock it yields its slot to a sibling.
    #[tokio::test]
    async fn add_host_skips_a_checked_primary_under_a_foreign_operation_lock() {
        let tp = sles15_tp(5);

        let (control, checked) =
            trio_pair(&[TRIO[0]], &[&tp], &[TRIO[0]], Via::AddHost, |_| {}).await;

        let skipped = format!("{}: operation lock held by otheruser", TRIO[0]);
        assert_eq!(
            control,
            TrioEffects::drawn(&[TRIO[1]], &TRIO[..2], &[&skipped])
        );
        assert_eq!(checked, control);
    }

    /// Through a real load, the document's installation checks connect no host:
    /// its test platform draws the primary alone, with none nothing is dialled,
    /// and the checks stay loaded either way.
    #[tokio::test]
    #[serial_test::serial(global_arbiter)]
    async fn a_load_connects_no_host_its_installation_checks_name() {
        use crate::commands::testkit::product_host;

        let rrid = "SUSE:Maintenance:8:1";
        let (primary, sibling) = ("host-default-x86", "host-nbg-x86");
        for platform in [true, false] {
            for checked in [false, true] {
                let case = format!("platform {platform}, checked {checked}");
                let edit = |doc: &mut serde_json::Value| {
                    if platform {
                        doc["install"]["test_platforms"] = serde_json::json!([{
                            "base": {"class": "sles", "major": "15", "minor": "5"},
                            "archs": ["x86_64"],
                        }]);
                    }
                    if checked {
                        doc["testing"]["install"] = serde_json::json!({
                            "verdict": null, "comment": null,
                            "checks": [{
                                "target": {"product": "n", "version": "v", "arch": "x86_64"},
                                "refhost": sibling, "verdict": null,
                                "before": {"a": "1-1.x86_64"}, "after": {"a": "1-1.x86_64"},
                            }],
                        });
                    }
                };
                let conns = [primary, sibling]
                    .map(|h| (h.to_owned(), product_host(h, "SLES", "15", "5", false)));
                let (mut s, _dirs, _servers) = autoconnecting_load_with(rrid, edit, &conns).await;

                let got = s
                    .load_update_reported(
                        &UpdateID::parse(rrid).unwrap(),
                        true,
                        UpdateKind::Auto,
                        false,
                    )
                    .await;

                assert_eq!(got.map(|(r, _)| r), Ok(rrid.to_owned()), "{case}");
                let checks: std::collections::HashSet<String> = if checked {
                    [sibling.to_owned()].into()
                } else {
                    Default::default()
                };
                assert_eq!(s.metadata().base().hostnames, checks, "{case}");
                let drawn: Vec<String> = if platform {
                    vec![primary.to_owned()]
                } else {
                    Vec::new()
                };
                assert_eq!(s.targets().names(), drawn, "{case}");
                let claims: Vec<String> = s.metadata().base().pool_claims.iter().cloned().collect();
                assert_eq!(claims, drawn, "{case}");
                let contacted: Vec<String> = conns
                    .iter()
                    .filter(|(_, c)| !c.events().is_empty())
                    .map(|(h, _)| h.clone())
                    .collect();
                assert_eq!(contacted, drawn, "{case}");

                let report = s.metadata_mut();
                report.release_pool_claims(Duration::from_secs(5)).await;
                report.base_mut().targets.close(None).await;
                assert_eq!(mtui_hosts::get_arbiter().owner_of(primary), None, "{case}");
            }
        }
    }

    // --- installation checks persisted across loads ------------------------

    /// TeReGen's copy of one report and its version: each `GET` serves it, each
    /// `PUT` naming its etag replaces it.
    #[derive(Clone)]
    struct StoredReport(Arc<std::sync::Mutex<(Vec<u8>, u32)>>);

    impl wiremock::Respond for StoredReport {
        fn respond(&self, request: &wiremock::Request) -> wiremock::ResponseTemplate {
            let mut stored = self.0.lock().unwrap();
            let (body, version) = &mut *stored;
            let mut status = 200;
            if request.method == wiremock::http::Method::PUT {
                let if_match = request.headers.get("if-match");
                if if_match.and_then(|v| v.to_str().ok()) != Some(&format!("\"v{version}\"")) {
                    return wiremock::ResponseTemplate::new(412);
                }
                body.clone_from(&request.body);
                *version += 1;
                status = 202;
            }
            wiremock::ResponseTemplate::new(status)
                .set_body_bytes(body.clone())
                .insert_header("etag", format!("\"v{version}\"").as_str())
        }
    }

    impl StoredReport {
        fn json(&self) -> serde_json::Value {
            serde_json::from_slice(&self.0.lock().unwrap().0).unwrap()
        }

        fn version(&self) -> u32 {
            self.0.lock().unwrap().1
        }

        /// Replaces the copy as another tester's upload would.
        fn replace(&self, doc: &serde_json::Value) {
            let mut stored = self.0.lock().unwrap();
            stored.0 = serde_json::to_vec(doc).unwrap();
            stored.1 += 1;
        }

        /// `testing.install.checks`, each with its `refhost`, in stored order.
        fn checks(&self) -> Vec<(String, serde_json::Value)> {
            self.json()["testing"]["install"]["checks"]
                .as_array()
                .expect("checks")
                .iter()
                .map(|c| (c["refhost"].as_str().unwrap().to_owned(), c.clone()))
                .collect()
        }
    }

    fn installation_check(host: &str, verdict: Option<&str>) -> serde_json::Value {
        serde_json::json!({
            "target": {"product": "SLES", "version": "15.5", "arch": "x86_64"},
            "refhost": host, "verdict": verdict, "before": {}, "after": {},
        })
    }

    /// A TeReGen storing `rrid`'s report, asking for the one slot of
    /// [`sles15_tp`]`(5)`, with a tester's installation summary and `checks`.
    async fn storing_teregen(
        rrid: &str,
        checks: Vec<serde_json::Value>,
    ) -> (wiremock::MockServer, StoredReport) {
        use crate::commands::testkit::teregen::{document_json, mount_auth_success, mount_schema};
        use wiremock::matchers::path;

        let mut doc: serde_json::Value =
            serde_json::from_str(&document_json(rrid, "maintenance")).unwrap();
        doc["install"]["test_platforms"] = serde_json::json!([{
            "base": {"class": "sles", "major": "15", "minor": "SP5"},
            "archs": ["x86_64"],
        }]);
        doc["testing"]["install"] = serde_json::json!({
            "verdict": "PASSED", "comment": "the tester's summary", "checks": checks,
        });
        let stored = StoredReport(Arc::new(std::sync::Mutex::new((
            serde_json::to_vec(&doc).unwrap(),
            1,
        ))));

        let server = wiremock::MockServer::start().await;
        mount_schema(&server).await;
        mount_auth_success(&server).await;
        wiremock::Mock::given(path(format!("/reports/{rrid}")))
            .respond_with(stored.clone())
            .mount(&server)
            .await;
        (server, stored)
    }

    fn sorted(names: impl IntoIterator<Item = String>) -> Vec<String> {
        let mut names: Vec<String> = names.into_iter().collect();
        names.sort();
        names
    }

    /// A fresh session that loaded a [`storing_teregen`] report through
    /// `load_template -a`, over three hosts of its slot.
    struct Loaded {
        s: Session,
        buf: crate::commands::testkit::Buffer,
        conns: [(String, MockConnection); 3],
        _dirs: Vec<tempfile::TempDir>,
        _servers: Vec<wiremock::MockServer>,
    }

    /// What a [`Loaded`] session did to its hosts, as sorted host lists.
    #[derive(Debug, PartialEq)]
    struct HostUse {
        attached: Vec<String>,
        contacted: Vec<String>,
        claimed: Vec<String>,
        held: Vec<String>,
        pool_locked: Vec<String>,
    }

    impl HostUse {
        fn only(hosts: &[&str]) -> Self {
            let list = sorted(hosts.iter().map(|h| (*h).to_owned()));
            Self {
                attached: list.clone(),
                contacted: list.clone(),
                claimed: list.clone(),
                held: list.clone(),
                pool_locked: list,
            }
        }
    }

    impl Loaded {
        /// `hosts` are arbitrated process-wide, so each test names its own and
        /// runs under `serial(global_arbiter)`.
        async fn new(
            rrid: &str,
            teregen: &wiremock::MockServer,
            hosts: [&str; 3],
            draw: ShuffleFn,
        ) -> Self {
            use crate::commands::testkit::{Buffer, matches, product_host};
            use crate::display::{ColorMode, CommandPromptDisplay};

            let conns = hosts.map(|h| (h.to_owned(), product_host(h, "SLES", "15", "5", false)));
            let (mut s, dirs, servers) = autoconnecting_load_with(rrid, |_| {}, &conns).await;
            std::fs::write(&s.config.refhosts_path, sles15_refhosts_yml(&hosts, 5)).unwrap();
            s.config.teregen_api_v2 = teregen.uri();
            s.config.lock_wait = 0;
            s.config.lock_wait_poll = 0;
            s.shuffle = draw;
            let buf = Buffer::new();
            s.display = CommandPromptDisplay::with_sink(Box::new(buf.clone()), ColorMode::Never);

            let load = crate::commands::LoadTemplate;
            crate::command::Command::call(&load, &mut s, &matches(&load, &["-a", rrid]))
                .await
                .expect("load_template");

            Self {
                s,
                buf,
                conns,
                _dirs: dirs,
                _servers: servers,
            }
        }

        async fn run(&mut self, command: &dyn crate::command::Command, argv: &[&str]) {
            let args = crate::commands::testkit::matches(command, argv);
            let result = command.call(&mut self.s, &args).await;
            result.unwrap_or_else(|e| panic!("{}: {e:?}", command.name()));
        }

        /// The hosts of the installation checks the session ingested.
        fn recorded(&self) -> Vec<String> {
            sorted(self.s.metadata().base().hostnames.iter().cloned())
        }

        fn host_use(&self) -> HostUse {
            let base = self.s.metadata().base();
            let arbiter = base.arbiter.expect("arbiter wired");
            let hosts = |pick: &dyn Fn(&str, &MockConnection) -> bool| {
                sorted(
                    self.conns
                        .iter()
                        .filter(|(h, c)| pick(h, c))
                        .map(|(h, _)| h.clone()),
                )
            };
            HostUse {
                attached: sorted(self.s.targets().names()),
                contacted: hosts(&|_, c| !c.events().is_empty() || c.reconnect_count() > 0),
                claimed: sorted(base.pool_claims.iter().cloned()),
                held: hosts(&|h, _| arbiter.owner_of(h).is_some()),
                pool_locked: hosts(&|_, c| c.file_contents(mtui_hosts::POOL_LOCK_PATH).is_some()),
            }
        }

        async fn tear_down(mut self) {
            let report = self.s.metadata_mut();
            report.release_pool_claims(Duration::from_secs(5)).await;
            report.base_mut().targets.close(None).await;
            let left = self.host_use();
            assert!(
                left.claimed.is_empty() && left.held.is_empty() && left.pool_locked.is_empty(),
                "{left:?}"
            );
        }
    }

    /// Four rounds of load, export and upload over one stored report, drawing
    /// h1, h2, h3, h1, each exporting the whole group or `-t` the drawn host.
    /// Asserts that every round attaches, contacts and claims the drawn host
    /// alone, and returns the stored checks' hosts and the export's
    /// `testing.install.checks` lines after each.
    async fn export_rounds(
        rrid: &str,
        hosts: [&str; 3],
        select: bool,
    ) -> Vec<(Vec<String>, Vec<String>)> {
        use crate::commands::testkit::teregen::teregen_v2_client;

        let (teregen, stored) = storing_teregen(rrid, Vec::new()).await;
        let draws: [(ShuffleFn, &str); 4] = [
            (no_shuffle, hosts[0]),
            (|c| c.rotate_left(1), hosts[1]),
            (|c| c.rotate_left(2), hosts[2]),
            (no_shuffle, hosts[0]),
        ];
        let tokens = tempfile::tempdir().unwrap();
        let mut rounds = Vec::new();
        for (round, (draw, drawn)) in draws.into_iter().enumerate() {
            let before = if round == 0 {
                Vec::new()
            } else {
                stored.checks()
            };
            let mut loaded = Loaded::new(rrid, &teregen, hosts, draw).await;

            let previous = sorted(before.iter().map(|(h, _)| h.clone()));
            assert_eq!(loaded.recorded(), previous, "round {round}: ingested");
            assert_eq!(loaded.s.metadata().base().testplatforms.len(), 1);
            assert_eq!(
                loaded.host_use(),
                HostUse::only(&[drawn]),
                "round {round}: previous checks must select no host"
            );

            let mut package = mtui_types::package::Package::new("bash");
            package.set_before(Some(&format!("5.1-{round}"))).unwrap();
            package
                .set_after(Some(&format!("5.1-{}", round + 1)))
                .unwrap();
            loaded
                .s
                .targets_mut()
                .get_mut(drawn)
                .expect("drawn host")
                .set_packages(vec![package]);
            loaded.s.metadata_mut().openqa_mut().overview = Some(Default::default());
            let selection = ["-t", drawn];
            let argv: &[&str] = if select { &selection } else { &[] };
            loaded.run(&crate::commands::Export, argv).await;

            let client = teregen_v2_client(&teregen, tokens.path().join("token"));
            let base = loaded.s.metadata_mut().base_mut();
            mtui_testreport::upload_current(base, &client, Vec::new())
                .await
                .expect("upload");
            assert_eq!(stored.version(), round as u32 + 2, "round {round}: uploads");

            let notes = loaded
                .buf
                .contents()
                .lines()
                .filter_map(|l| l.strip_prefix("testing.install.checks: "))
                .map(str::to_owned)
                .collect();
            let after = stored.checks();
            // A selection leaves every other host's check as it was uploaded.
            if select {
                for (host, check) in before.iter().filter(|(h, _)| h != drawn) {
                    assert!(
                        after.iter().any(|(h, c)| h == host && c == check),
                        "round {round}: {host} changed: {after:?}"
                    );
                }
            }
            let observed = format!("5.1-{}", round + 1);
            assert!(
                after.iter().any(|(h, c)| h == drawn
                    && c["after"]["bash"]
                        .as_str()
                        .is_some_and(|v| v.starts_with(&observed))),
                "round {round}: {drawn} keeps an old observation: {after:?}"
            );
            let doc = stored.json();
            assert_eq!(doc["testing"]["install"]["verdict"], "PASSED");
            assert_eq!(doc["testing"]["install"]["comment"], "the tester's summary");
            assert_eq!(
                doc["install"]["test_platforms"].as_array().unwrap().len(),
                1
            );

            rounds.push((after.into_iter().map(|(h, _)| h).collect(), notes));
            loaded.tear_down().await;
        }
        rounds
    }

    fn round(rows: &[&str], note: Option<&str>) -> (Vec<String>, Vec<String>) {
        (
            rows.iter().map(|h| (*h).to_owned()).collect(),
            note.into_iter().map(str::to_owned).collect(),
        )
    }

    /// Whole-group export replaces the checks with the drawn host's, so each
    /// load attaches one host and stores one check.
    #[tokio::test]
    #[serial_test::serial(global_arbiter, osc_config_env)]
    async fn group_exports_across_loads_keep_one_host_and_one_check() {
        let _oscrc = crate::commands::testkit::NoOscrc::set();
        let [h1, h2, h3] = ["h1.group.invalid", "h2.group.invalid", "h3.group.invalid"];

        let rounds = export_rounds("SUSE:Maintenance:9:1", [h1, h2, h3], false).await;

        let dropped = |h: &str| format!("dropped the rows of the hosts not connected: {h}");
        assert_eq!(
            rounds,
            [
                round(&[h1], None),
                round(&[h2], Some(&dropped(h1))),
                round(&[h3], Some(&dropped(h2))),
                round(&[h1], Some(&dropped(h3))),
            ]
        );
    }

    /// `export -t` accumulates checks across loads as evidence only: the hosts
    /// they name are never attached, contacted or claimed on that account, and
    /// exporting h1 again keeps one check for it.
    #[tokio::test]
    #[serial_test::serial(global_arbiter, osc_config_env)]
    async fn selected_exports_across_loads_accumulate_checks_without_selecting_their_hosts() {
        let _oscrc = crate::commands::testkit::NoOscrc::set();
        let [h1, h2, h3] = [
            "h1.select.invalid",
            "h2.select.invalid",
            "h3.select.invalid",
        ];

        let rounds = export_rounds("SUSE:Maintenance:9:2", [h1, h2, h3], true).await;

        let kept = |h: &str| format!("kept the rows of the hosts not selected: {h}");
        assert_eq!(
            rounds,
            [
                round(&[h1], None),
                round(&[h1, h2], Some(&kept(h1))),
                round(&[h1, h2, h3], Some(&kept(&format!("{h1}, {h2}")))),
                round(&[h1, h2, h3], Some(&kept(&format!("{h2}, {h3}")))),
            ]
        );
    }

    /// Loading a report with unverdicted and FAILED checks selects neither
    /// host, and without an export nothing is changed or uploaded.
    #[tokio::test]
    #[serial_test::serial(global_arbiter, osc_config_env)]
    async fn loads_without_an_export_upload_nothing_and_select_no_checked_host() {
        let _oscrc = crate::commands::testkit::NoOscrc::set();
        let rrid = "SUSE:Maintenance:9:3";
        let hosts = ["h1.idle.invalid", "h2.idle.invalid", "h3.idle.invalid"];
        let checks = vec![
            installation_check(hosts[1], None),
            installation_check(hosts[2], Some("FAILED")),
        ];
        let (teregen, stored) = storing_teregen(rrid, checks).await;
        let served = stored.json();

        for load in 0..2 {
            let loaded = Loaded::new(rrid, &teregen, hosts, no_shuffle).await;

            assert_eq!(loaded.recorded(), hosts[1..], "load {load}");
            assert_eq!(loaded.host_use(), HostUse::only(&hosts[..1]), "load {load}");
            assert_eq!(loaded.s.document_dirty(rrid), Some(false), "load {load}");
            loaded.tear_down().await;
        }

        assert_eq!(stored.version(), 1);
        assert_eq!(stored.json(), served);
        let requests = teregen.received_requests().await.unwrap();
        assert_eq!(crate::commands::testkit::teregen::writes(&requests), 0);
    }

    /// A check a `checkout` brings in leaves its host an ordinary draw for a
    /// later bare `add_host`, which yields the slot under a foreign operation
    /// lock; `add_host -t` still attaches and claims it there.
    #[tokio::test]
    #[serial_test::serial(global_arbiter, osc_config_env)]
    async fn add_host_after_a_checkout_attaches_a_locked_checked_host_only_when_named() {
        let _oscrc = crate::commands::testkit::NoOscrc::set();
        let rrid = "SUSE:Maintenance:9:4";
        let hosts = ["h1.fresh.invalid", "h2.fresh.invalid", "h3.fresh.invalid"];
        let (teregen, stored) = storing_teregen(rrid, Vec::new()).await;
        let mut loaded = Loaded::new(rrid, &teregen, hosts, no_shuffle).await;
        let mut doc = stored.json();
        doc["testing"]["install"]["checks"] =
            serde_json::json!([installation_check(hosts[0], Some("PASSED"))]);
        stored.replace(&doc);

        loaded.run(&crate::commands::Checkout, &[]).await;
        assert_eq!(loaded.recorded(), hosts[..1]);
        loaded
            .run(&crate::commands::RemoveHost, &["-t", hosts[0]])
            .await;
        assert!(loaded.s.targets().is_empty(), "nothing left to draw over");
        let lock = op_lock_line("otheruser", 99, 60);
        let h1 = loaded.conns[0]
            .1
            .clone()
            .with_file(mtui_hosts::TARGET_LOCK_PATH, lock.clone());

        // The review gate asks OBS, which this test does not serve.
        let bare = ["--allow-unassigned"];
        loaded.run(&crate::commands::AddHost, &bare).await;

        assert_eq!(loaded.s.targets().names(), hosts[1..2]);
        assert_eq!(
            loaded.s.metadata().base().pool_claims,
            [hosts[1].to_owned()].into()
        );

        let named = ["--allow-unassigned", "-t", hosts[0]];
        loaded.run(&crate::commands::AddHost, &named).await;

        assert_eq!(loaded.host_use(), HostUse::only(&hosts[..2]));
        loaded.tear_down().await;
        assert_eq!(h1.file_contents(mtui_hosts::TARGET_LOCK_PATH), Some(lock));
    }

    /// `add_host` records the slot each host was drawn for on the report.
    #[tokio::test]
    async fn add_testplatform_hosts_records_the_slot_each_host_serves() {
        use crate::commands::testkit::product_host;

        let (_refhosts_dir, config) = config_with_path_refhosts();
        let tp = "base=sles(major=15,minor=5);arch=[x86_64]";
        let store = Session::build_refhosts_store(&config, None)
            .await
            .expect("fixture inventory");
        let (_, slots, _) = Session::pool_select(
            &store,
            &[tp.to_owned()],
            test_arbiter(),
            &("probe".to_owned(), "SUSE:Maintenance:9:9".to_owned()),
            &mut Default::default(),
            0,
            0,
            no_shuffle,
        )
        .await;
        let (slot, candidates) = slots.into_iter().next().expect("a slot");
        let (mut s, _buf) = locking_session(config, &[], &[tp]);
        s.shuffle = no_shuffle;
        for h in &candidates {
            s.inject_mock_connection(h, product_host(h, "SLES", "15", "5", false));
        }

        s.add_testplatform_hosts().await;

        assert_eq!(s.targets().names(), vec![candidates[0].clone()]);
        assert_eq!(
            s.metadata().base().pool_slots,
            std::collections::HashMap::from([(candidates[0].clone(), slot)])
        );
    }

    /// `load_template` names a pool host it skipped for a foreign lock, with
    /// the holder, when a sibling served its slot.
    #[tokio::test]
    async fn load_template_names_a_pool_host_skipped_for_a_foreign_lock() {
        use crate::commands::testkit::product_host;

        let (_refhosts_dir, config) = config_with_path_refhosts();
        let tp = "base=sles(major=15,minor=5);arch=[x86_64]";
        let store = Session::build_refhosts_store(&config, None)
            .await
            .expect("fixture inventory");
        let (_, slots, _) = Session::pool_select(
            &store,
            &[tp.to_owned()],
            test_arbiter(),
            &("probe".to_owned(), "SUSE:Maintenance:9:9".to_owned()),
            &mut Default::default(),
            0,
            0,
            no_shuffle,
        )
        .await;
        let candidates: Vec<String> = slots.values().next().expect("a slot").clone();
        assert!(
            candidates.len() >= 2,
            "a slot needs a sibling: {candidates:?}"
        );
        let primary = candidates[0].clone();
        let (mut s, buf) = locking_session(config, &[], &[tp]);
        s.shuffle = no_shuffle;
        for h in slots.values().flatten() {
            let conn = product_host(h, "SLES", "15", "5", false);
            let conn = if *h == primary {
                conn.with_file(
                    mtui_hosts::TARGET_LOCK_PATH,
                    op_lock_line("otheruser", 99, 60),
                )
            } else {
                conn
            };
            s.inject_mock_connection(h, conn);
        }

        s.autoconnect_active("SUSE:Maintenance:1:1").await;

        let names = s.targets().names();
        assert!(!names.contains(&primary), "{names:?}");
        assert!(names.contains(&candidates[1]), "{names:?}");
        let out = buf.contents();
        assert!(
            out.contains(&format!(
                "skipped {primary}: operation lock held by otheruser since "
            )),
            "{out:?}"
        );
    }

    /// `add_host`'s pool draw names a refused primary even when a sibling
    /// serves its slot, so no unserved-slot line carries it.
    #[tokio::test]
    async fn add_host_names_a_refused_primary_whose_slot_a_sibling_served() {
        use crate::commands::testkit::product_host;

        let (_refhosts_dir, mut config) = config_with_path_refhosts();
        config.connect_timeout = 1;
        let tp = "base=sles(major=15,minor=5);arch=[x86_64]";
        let candidates = resolve_testplatform_hosts(&config, &[tp.to_owned()]).await;
        assert!(
            candidates.len() >= 2,
            "a slot needs a sibling: {candidates:?}"
        );
        let (mut s, buf) = locking_session(config, &[], &[tp]);
        s.shuffle = no_shuffle;
        let (rw, ro) = candidates.split_last().unwrap();
        for h in ro {
            s.inject_mock_connection(h, product_host(h, "SLES", "15", "5", true));
        }
        s.inject_mock_connection(rw, product_host(rw, "SLES", "15", "5", false));

        let unserved = s.add_testplatform_hosts().await;

        assert!(unserved.is_empty(), "{unserved:?}");
        assert_eq!(s.targets().names(), vec![rw.clone()]);
        let out = buf.contents();
        assert!(
            out.contains(&format!(
                "skipped {}: no command set for SLES 15-SP5, transactional",
                ro[0]
            )),
            "{out:?}"
        );
    }

    /// A pool host whose products cannot be read yields its slot to a sibling,
    /// and both `load_template`'s autoconnect and `add_host` name it.
    #[tokio::test(start_paused = true)]
    async fn a_pool_host_with_unreadable_products_is_named_and_backed_up() {
        use crate::commands::testkit::{
            matches, product_host, unreadable_products_host, unreadable_products_reason,
        };

        let tp = "base=sles(major=15,minor=5);arch=[x86_64]";
        for load in [true, false] {
            let (_refhosts_dir, config) = config_with_path_refhosts();
            let mut candidates = resolve_testplatform_hosts(&config, &[tp.to_owned()]).await;
            let good = candidates.pop().expect("a candidate");
            assert!(!candidates.is_empty(), "a slot needs a sibling");
            let (mut s, buf) = locking_session(config, &[], &[tp]);
            s.shuffle = no_shuffle;
            for h in &candidates {
                s.inject_mock_connection(h, unreadable_products_host(h));
            }
            s.inject_mock_connection(&good, product_host(&good, "SLES", "15", "5", false));

            if load {
                s.autoconnect_active("SUSE:Maintenance:1:1").await;
            } else {
                s.hold_assumed = true;
                let add = crate::commands::AddHost;
                crate::command::Command::call(&add, &mut s, &matches(&add, &[]))
                    .await
                    .unwrap();
            }

            assert_eq!(s.targets().names(), vec![good]);
            candidates.sort();
            let want: Vec<String> = candidates
                .iter()
                .map(|h| format!("skipped {h}: {}", unreadable_products_reason(h)))
                .collect();
            let out = buf.contents();
            let skipped: Vec<&str> = out.lines().filter(|l| l.contains("skipped")).collect();
            assert_eq!(skipped, want, "load: {load}");
        }
    }

    /// An unserved slot tells a host that stopped answering from one whose
    /// products cannot be read.
    #[tokio::test(start_paused = true)]
    async fn an_unserved_slot_tells_unreadable_products_from_an_unreachable_host() {
        use crate::commands::testkit::{unreadable_products_host, unreadable_products_reason};

        let (odd, gone) = ("odd-slot.invalid", "gone-slot.invalid");
        let (_dir, _s, _arbiter, unserved, failures) = draw_pool_primary(
            &[
                (odd, unreadable_products_host(odd)),
                (
                    gone,
                    MockConnection::new(gone).inactive().failing_reconnect(),
                ),
            ],
            odd,
        )
        .await;

        let lines: Vec<String> = unserved.iter().map(Unserved::render).collect();
        assert_eq!(
            lines,
            [format!(
                "unserved slot slot: no candidate connected ({odd}: {}; {gone}: unreachable)",
                unreadable_products_reason(odd)
            )]
        );
        let refused: Vec<&str> = refused_hosts(&failures, &unserved)
            .into_iter()
            .map(|(h, _)| h)
            .collect();
        assert_eq!(refused, [odd]);
    }

    /// `load_template` names a drawn host whose products cannot be read,
    /// backup siblings included, and prints nothing for one that does not
    /// answer. The installation checks naming them change none of that.
    #[tokio::test]
    #[serial_test::serial(global_arbiter, osc_config_env)]
    async fn load_template_names_a_host_with_unreadable_products() {
        use crate::commands::testkit::{
            Buffer, NoOscrc, matches, product_host, unreadable_products_host,
            unreadable_products_reason,
        };
        use crate::display::ColorMode;

        let _oscrc = NoOscrc::set();
        let rrid = "SUSE:Maintenance:1:1";
        let (bad, down, odd) = ("bad-xml.invalid", "down.invalid", "odd-loaded.invalid");
        let check = |host: &str| {
            serde_json::json!({
                "target": {"product": "n", "version": "v", "arch": "x86_64"},
                "refhost": host, "verdict": null,
                "before": {"a": "1-1.x86_64"}, "after": {"a": "1-1.x86_64"},
            })
        };
        let edit = |doc: &mut serde_json::Value| {
            doc["install"]["test_platforms"] = serde_json::json!([{
                "base": {"class": "sles", "major": "15", "minor": "SP6"},
                "archs": ["x86_64"],
            }]);
            doc["testing"]["install"] = serde_json::json!({
                "verdict": null, "comment": null, "checks": [check(bad), check(down), check(odd)],
            });
        };
        let file = "/etc/products.d/SLES.prod";
        let malformed = product_host(bad, "SLES", "15", "6", false)
            .with_file(file, b"<product><name>x</wrong></product>");
        let hosts = [
            (bad.to_owned(), malformed),
            (
                down.to_owned(),
                MockConnection::new(down).inactive().failing_reconnect(),
            ),
            (odd.to_owned(), unreadable_products_host(odd)),
        ];
        let (mut s, _dirs, _servers) = autoconnecting_load_with(rrid, edit, &hosts).await;
        // The three hosts as the candidates of one slot, drawn in this order.
        std::fs::write(
            &s.config.refhosts_path,
            sles15_refhosts_yml(&[bad, down, odd], 6),
        )
        .unwrap();
        let buf = Buffer::new();
        s.display = CommandPromptDisplay::with_sink(Box::new(buf.clone()), ColorMode::Never);

        let load = crate::commands::LoadTemplate;
        crate::command::Command::call(&load, &mut s, &matches(&load, &["-a", rrid]))
            .await
            .unwrap();

        for (host, conn) in &hosts {
            assert!(
                !conn.events().is_empty() || conn.reconnect_count() > 0,
                "{host} was never tried"
            );
            assert_eq!(mtui_hosts::get_arbiter().owner_of(host), None, "{host}");
        }
        assert!(s.targets().is_empty());
        assert!(s.metadata().base().pool_claims.is_empty());
        assert_eq!(
            s.metadata().base().hostnames,
            [bad.to_owned(), down.to_owned(), odd.to_owned()].into(),
        );
        assert_eq!(
            buf.contents(),
            format!(
                "skipped {bad}: products unreadable: sftp error on {bad}: {file}: \
                 product XML parse error: ill-formed XML: expected `</name>`, \
                 but `</wrong>` was found\n\
                 skipped {odd}: {}\nloaded {rrid} (0 hosts connected)\n",
                unreadable_products_reason(odd)
            )
        );
    }

    /// A refused host already named by its unserved slot is not named again.
    #[tokio::test]
    async fn add_host_names_a_refused_host_of_an_unserved_slot_once() {
        use crate::commands::testkit::product_host;

        let (_refhosts_dir, mut config) = config_with_path_refhosts();
        config.connect_timeout = 1;
        let tp = "base=sles(major=15,minor=5);arch=[x86_64]";
        let candidates = resolve_testplatform_hosts(&config, &[tp.to_owned()]).await;
        let (mut s, buf) = locking_session(config, &[], &[tp]);
        for h in &candidates {
            s.inject_mock_connection(h, product_host(h, "SLES", "15", "5", true));
        }

        let unserved = s.add_testplatform_hosts().await;

        assert!(
            matches!(unserved.as_slice(), [Unserved::Unconnectable { .. }]),
            "{unserved:?}"
        );
        let out = buf.contents();
        assert!(!out.contains("skipped"), "{out:?}");
    }

    /// A refused host's product problem is named as such, and its
    /// refhosts.yml drift still reaches the display.
    #[tokio::test]
    async fn refused_host_names_its_product_problem_and_keeps_its_drift() {
        let (_refhosts_dir, config) = config_with_path_refhosts();
        let tp = "base=sles(major=15,minor=5);arch=[x86_64]";
        let inventoried = resolve_testplatform_hosts(&config, &[tp.to_owned()])
            .await
            .remove(0);
        let (mut s, buf) = locking_session(config, &[], &[]);
        // The link names a product file that is not there.
        let dangling = MockConnection::new(&inventoried)
            .with_listing("/etc/products.d", ["SLES.prod"])
            .with_link("/etc/products.d/baseproduct", "SLES.prod");
        let leap = "leap.invalid";
        s.inject_mock_connection(&inventoried, dangling.clone());
        s.inject_mock_connection(
            leap,
            MockConnection::new(leap)
                .with_missing_dir("/etc/products.d")
                .with_file(
                    "/etc/os-release",
                    b"ID=\"opensuse-leap\"\nVERSION_ID=\"15.6\"\n".to_vec(),
                ),
        );

        let mut refused = s
            .add_named_hosts(vec![inventoried.clone(), leap.to_owned()])
            .await;
        refused.sort_by(|a, b| a.0.cmp(&b.0));

        assert!(s.targets().is_empty());
        assert!(!holds_a_lock(&dangling));
        let rendered: Vec<(String, String)> = refused
            .iter()
            .map(|(h, f)| (h.clone(), f.render()))
            .collect();
        let mut expected = vec![
            (
                inventoried.clone(),
                "base product unreadable (/etc/products.d/baseproduct is missing, dangling or not a symlink)"
                    .to_owned(),
            ),
            (
                leap.to_owned(),
                "unrecognised product opensuse-leap 15.6".to_owned(),
            ),
        ];
        expected.sort();
        assert_eq!(rendered, expected);
        let out = buf.contents();
        assert!(
            out.contains(&format!(
                "{inventoried}: products differ from refhosts.yml metadata:\n  - /etc/products.d/baseproduct is missing, dangling or not a symlink"
            )),
            "{out:?}"
        );
        assert!(
            !s.metadata()
                .base()
                .product_warnings
                .contains_key(&inventoried),
            "a refused host's drift is shown, not recorded"
        );
    }

    /// With no update loaded a host without a command set still attaches:
    /// `run`, `get` and `put` serve it, and nothing will try to update it.
    #[tokio::test]
    async fn named_host_without_command_set_attaches_with_nothing_loaded() {
        use crate::commands::testkit::product_host;

        let (_refhosts_dir, config) = config_with_path_refhosts();
        let mut s = Session::new(config, false);
        assert!(s.metadata().id().is_empty(), "nothing must be loaded");
        let host = "ro-unloaded.invalid";
        s.inject_mock_connection(host, product_host(host, "SLES", "15", "6", true));

        let refused = s.add_named_hosts(vec![host.to_owned()]).await;

        assert!(refused.is_empty(), "{refused:?}");
        assert_eq!(s.targets().names(), vec![host.to_owned()]);
    }

    /// A host with `transactional-update.conf` whose mount table has no `/`
    /// entry, so its root mode is unknown.
    fn unknown_root_host(host: &str, name: &str, baseversion: &str) -> MockConnection {
        crate::commands::testkit::product_host(host, name, baseversion, "0", true)
            .with_file("/proc/self/mounts", "/dev/vda3 /home btrfs rw 0 0\n")
    }

    /// While an update is loaded, a SLES 16 host of unknown root mode is
    /// refused by that name, and an SL Micro one, which has no read-write
    /// variant, attaches.
    #[tokio::test]
    async fn unknown_root_sles16_is_refused_while_an_update_is_loaded() {
        let (_refhosts_dir, config) = config_with_path_refhosts();
        let mut s = Session::new(config, false);
        seed_active_report(&mut s, "SUSE:Maintenance:1:1", &[], &[]);
        let (sles, micro) = ("sles16-unknown.invalid", "slmicro-unknown.invalid");
        s.inject_mock_connection(sles, unknown_root_host(sles, "SLES", "16.1"));
        s.inject_mock_connection(micro, unknown_root_host(micro, "SL-Micro", "6.1"));

        let refused = s
            .add_named_hosts(vec![sles.to_owned(), micro.to_owned()])
            .await;

        let reasons: Vec<_> = refused
            .iter()
            .map(|(h, f)| (h.as_str(), f.render()))
            .collect();
        assert_eq!(
            reasons,
            vec![(
                sles,
                "no command set for SLES 16.1, transactional-update.conf but root mode unknown"
                    .to_owned()
            )]
        );
        assert_eq!(s.targets().names(), vec![micro.to_owned()]);
    }

    /// With nothing loaded a SLES 16 host of unknown root mode attaches.
    #[tokio::test]
    async fn unknown_root_sles16_attaches_with_nothing_loaded() {
        let (_refhosts_dir, config) = config_with_path_refhosts();
        let mut s = Session::new(config, false);
        assert!(s.metadata().id().is_empty(), "nothing must be loaded");
        let host = "sles16-unknown-unloaded.invalid";
        s.inject_mock_connection(host, unknown_root_host(host, "SLES", "16.1"));

        let refused = s.add_named_hosts(vec![host.to_owned()]).await;

        assert!(refused.is_empty(), "{refused:?}");
        assert!(
            s.targets()
                .get(host)
                .is_some_and(|t| t.transactional_state() == mtui_hosts::Transactional::Assumed)
        );
    }

    /// Hosts whose key has a command set attach as before, a transactional SL
    /// Micro one included.
    #[tokio::test]
    async fn hosts_with_a_command_set_still_attach() {
        use crate::commands::testkit::product_host;

        let (_refhosts_dir, config) = config_with_path_refhosts();
        let mut s = Session::new(config, false);
        seed_active_report(&mut s, "SUSE:Maintenance:1:1", &[], &[]);
        let (sles, micro) = ("sles-rw.invalid", "slmicro.invalid");
        s.inject_mock_connection(sles, product_host(sles, "SLES", "15", "6", false));
        s.inject_mock_connection(micro, product_host(micro, "SL-Micro", "6", "1", true));

        let refused = s
            .add_named_hosts(vec![sles.to_owned(), micro.to_owned()])
            .await;

        assert!(refused.is_empty(), "{refused:?}");
        assert!(s.targets().get(sles).is_some_and(|t| !t.transactional()));
        assert!(s.targets().get(micro).is_some_and(Target::transactional));
    }

    /// A session over the active report with the pool seam wired, for the
    /// failed-primary tests below. Returns the temp dir holding the
    /// materialized refhosts inventory first: it must outlive the session,
    /// or the resolver silently degrades to the inventory-unavailable path.
    fn pool_session(
        connect_timeout: u64,
        lock_wait: u64,
    ) -> (
        tempfile::TempDir,
        Session,
        &'static HostArbiter,
        Owner,
        &'static str,
    ) {
        let (refhosts_dir, mut config) = config_with_path_refhosts();
        config.connect_timeout = connect_timeout;
        config.lock_wait = lock_wait;
        let mut s = Session::new(config, false);
        let rrid = "SUSE:Maintenance:1:1";
        seed_active_report(&mut s, rrid, &[], &[]);
        (
            refhosts_dir,
            s,
            test_arbiter(),
            ("reg".to_owned(), rrid.to_owned()),
            rrid,
        )
    }

    /// A failed primary's claim is released even when the retry budget is
    /// already spent at its slot, or the slot would stay "held" and every later
    /// `add_host` would skip it silently.
    #[tokio::test]
    async fn failed_primary_claim_is_released_when_budget_is_spent_at_slot_start() {
        let (_refhosts_dir, mut s, arbiter, owner, rrid) = pool_session(0, 0);
        // The pool seam resolves testplatforms through the materialized
        // inventory: a dropped TempDir would silently degrade these tests to
        // the inventory-unavailable path.
        assert!(
            s.config.refhosts_path.is_file(),
            "pool_session must keep the refhosts fixture alive"
        );
        let sibling = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let primary = closed_addr();
        wire_pool(
            &mut s,
            arbiter,
            &owner,
            &[("slot", &[primary.clone(), listener_addr(&sibling)])],
            &[&primary],
        );

        let unserved = s
            .connect_and_add_hosts(
                vec![primary.clone()],
                rrid,
                &std::collections::HashSet::from([primary.clone()]),
            )
            .await
            .0;

        assert_eq!(
            unserved,
            vec![Unserved::BudgetSpent {
                slot: "slot".to_owned(),
                tried: vec![primary.clone()],
            }]
        );
        assert_eq!(arbiter.owner_of(&primary), None);
        assert!(s.metadata().base().pool_claims.is_empty());
        assert!(!was_dialled(&sibling));
    }

    /// A slot another candidate already serves is left alone, but its dead
    /// primary must not keep a pool host pinned.
    #[tokio::test]
    async fn failed_primary_claim_is_released_when_slot_is_already_served() {
        let (_refhosts_dir, mut s, arbiter, owner, rrid) = pool_session(1, 0);
        let spare = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let primary = closed_addr();
        wire_pool(
            &mut s,
            arbiter,
            &owner,
            &[(
                "slot",
                &[primary.clone(), "mock-b".to_owned(), listener_addr(&spare)],
            )],
            &[&primary],
        );
        s.targets_mut().add(mock_target("mock-b"));

        let unserved = s
            .connect_and_add_hosts(
                vec![primary.clone()],
                rrid,
                &std::collections::HashSet::from([primary.clone()]),
            )
            .await
            .0;

        assert!(unserved.is_empty(), "a served slot reports nothing");
        assert_eq!(arbiter.owner_of(&primary), None);
        assert!(!s.metadata().base().pool_claims.contains(&primary));
        assert!(!was_dialled(&spare), "a served slot must not be backed up");
    }

    /// A named host that happens to be a slot candidate is not a pool claim, so
    /// its failure does not back the slot up.
    #[tokio::test]
    async fn named_slot_candidate_failure_does_not_back_up() {
        let (_refhosts_dir, mut s, arbiter, owner, _) = pool_session(1, 0);
        let sibling = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let named = closed_addr();
        wire_pool(
            &mut s,
            arbiter,
            &owner,
            &[("slot", &[named.clone(), listener_addr(&sibling)])],
            &[],
        );

        s.add_named_hosts(vec![named]).await;

        assert!(!was_dialled(&sibling));
    }

    /// A budget that runs out between siblings is reported as such, not as
    /// every candidate being unconnectable.
    #[tokio::test]
    async fn budget_cut_inside_a_slots_sibling_walk_is_budget_spent() {
        let (_refhosts_dir, mut s, arbiter, owner, rrid) = pool_session(1, 0);
        // Black holes: each sibling costs a full `connect_timeout`, so the
        // fifth cannot start inside the 4s budget.
        let holes: Vec<std::net::TcpListener> = (0..5)
            .map(|_| std::net::TcpListener::bind("127.0.0.1:0").expect("bind"))
            .collect();
        let primary = closed_addr();
        let mut cands = vec![primary.clone()];
        cands.extend(holes.iter().map(listener_addr));
        wire_pool(&mut s, arbiter, &owner, &[("slot", &cands)], &[&primary]);

        let unserved = s
            .connect_and_add_hosts(
                vec![primary.clone()],
                rrid,
                &std::collections::HashSet::from([primary.clone()]),
            )
            .await
            .0;

        assert!(
            matches!(unserved.as_slice(), [Unserved::BudgetSpent { slot, .. }] if slot == "slot"),
            "{unserved:?}"
        );
        drop(holes);
    }

    /// Siblings the backup walk finds claimed by another RRID are named with it.
    #[tokio::test]
    async fn backup_names_the_claimant_of_a_busy_sibling() {
        let (_refhosts_dir, mut s, arbiter, owner, rrid) = pool_session(1, 0);
        let primary = closed_addr();
        let other: Owner = ("reg".to_owned(), "SUSE:Maintenance:2:2".to_owned());
        assert!(arbiter.try_acquire("busy-host", &other));
        let elsewhere: Owner = ("theirs".to_owned(), rrid.to_owned());
        assert!(arbiter.try_acquire("busy-too", &elsewhere));
        wire_pool(
            &mut s,
            arbiter,
            &owner,
            &[(
                "slot",
                &[
                    primary.clone(),
                    "busy-host".to_owned(),
                    "busy-too".to_owned(),
                ],
            )],
            &[&primary],
        );

        let unserved = s
            .connect_and_add_hosts(
                vec![primary.clone()],
                rrid,
                &std::collections::HashSet::from([primary.clone()]),
            )
            .await
            .0;

        assert_eq!(
            unserved,
            vec![Unserved::Unconnectable {
                slot: "slot".to_owned(),
                failures: vec![
                    (primary, HostFailure::Unreachable),
                    (
                        "busy-host".to_owned(),
                        HostFailure::HeldHere(Some("SUSE:Maintenance:2:2".to_owned()))
                    ),
                    (
                        "busy-too".to_owned(),
                        HostFailure::HeldHere(Some(format!("another session's {rrid}")))
                    ),
                ],
            }]
        );
    }

    /// Unserved slots come back in slot-key order, whatever order the map
    /// yields them in.
    #[tokio::test]
    async fn unserved_slots_are_reported_in_sorted_order() {
        let (_refhosts_dir, mut s, arbiter, owner, rrid) = pool_session(1, 0);
        let names: Vec<String> = (0..8).map(|i| format!("slot-{i}")).collect();
        let addrs = closed_addrs(16);
        let cands: Vec<[String; 2]> = addrs
            .chunks(2)
            .map(|pair| [pair[0].clone(), pair[1].clone()])
            .collect();
        let slots: Vec<(&str, &[String])> = names
            .iter()
            .zip(&cands)
            .map(|(n, c)| (n.as_str(), c.as_slice()))
            .collect();
        let primaries: Vec<String> = cands.iter().map(|c| c[0].clone()).collect();
        let claims: Vec<&str> = primaries.iter().map(String::as_str).collect();
        wire_pool(&mut s, arbiter, &owner, &slots, &claims);

        let unserved = s
            .connect_and_add_hosts(primaries.clone(), rrid, &primaries.into_iter().collect())
            .await
            .0;

        let got: Vec<&str> = unserved
            .iter()
            .map(|u| match u {
                Unserved::Unconnectable { slot, .. } => slot.as_str(),
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_eq!(got, names.iter().map(String::as_str).collect::<Vec<_>>());
    }

    /// `check_cancelled` is `Ok` until the token fires, then reports
    /// [`CommandError::Cancelled`]; [`Session::set_cancel_token`] *replaces*
    /// (never chains) the token.
    #[test]
    fn cancel_seam_check_and_replace() {
        let mut s = Session::new(Config::default(), false);
        assert!(!s.cancel_requested());
        assert!(s.check_cancelled().is_ok());

        s.cancel_token().cancel();
        assert!(s.cancel_requested());
        assert!(matches!(
            s.check_cancelled(),
            Err(CommandError::Cancelled(_))
        ));

        // The MCP self-healing install path relies on this replacement.
        s.set_cancel_token(tokio_util::sync::CancellationToken::new());
        assert!(!s.cancel_requested());
        assert!(s.check_cancelled().is_ok());
    }

    /// `fork_for_call` clones the token — cancellation state is shared across
    /// the fork in both directions (the MCP job layer installs the per-job
    /// token on the fork and cancels it from `job_cancel`).
    #[test]
    fn fork_for_call_shares_cancellation_state() {
        use crate::display::{ColorMode, CommandPromptDisplay};

        let s = Session::new(Config::default(), false);
        let display = CommandPromptDisplay::with_sink(Box::new(Vec::new()), ColorMode::Never);
        let fork = s.fork_for_call(display);

        assert!(!fork.cancel_requested());
        s.cancel_token().cancel();
        assert!(fork.cancel_requested(), "fork shares the parent's token");
        assert!(s.cancel_requested());
    }

    /// `fork_for_call` shares the canonical session's loaded reports (same entry
    /// locks) while carrying its own display, so a per-RRID command dispatched on
    /// a fork mutates the *shared* report content visible to the canonical
    /// session.
    #[test]
    fn fork_for_call_shares_reports_with_own_display() {
        use crate::display::{ColorMode, CommandPromptDisplay};

        let (_refhosts_dir, refhosts_config) = config_with_path_refhosts();
        let mut s = Session::new(refhosts_config, false);
        seed_active_report(&mut s, "SUSE:Maintenance:1:1", &[], &[]);

        // The canonical session must not hold a guard on the entry the fork will
        // lock — the MCP `run_command` exclusive path releases it after each
        // call for exactly this reason.
        s.release_active_guard();

        let display = CommandPromptDisplay::with_sink(Box::new(Vec::new()), ColorMode::Always);
        let mut fork = s.fork_for_call(display);
        assert_eq!(fork.display.color(), ColorMode::Always);
        assert!(fork.activate("SUSE:Maintenance:1:1").is_active());
        fork.set_workflow(Workflow::Auto);
        // So the canonical read below can lock the shared entry.
        fork.release_active_guard();
        drop(fork);

        let entry = s.templates.handle("SUSE:Maintenance:1:1").expect("entry");
        let report = entry.try_lock().expect("uncontended");
        assert_eq!(
            report.base().workflow,
            Workflow::Auto,
            "fork mutation is visible on the shared report"
        );
    }

    /// `fork_for_call` shares the `http_client` cache slot with the parent, so
    /// a stable posture builds exactly once no matter how many forks call it,
    /// and a posture change on the parent rebuilds exactly once more — the
    /// build count a per-fork cache could not produce (each fork would build
    /// its own).
    #[test]
    fn fork_for_call_shares_the_http_client_cache() {
        use crate::display::{ColorMode, CommandPromptDisplay};
        use mtui_config::SslVerify;

        let mut s = Session::new(config(), false);
        let display = || CommandPromptDisplay::with_sink(Box::new(Vec::new()), ColorMode::Never);

        let fork1 = s.fork_for_call(display());
        let fork2 = s.fork_for_call(display());
        let _ = fork1.http_client().expect("fork1 builds");
        let _ = fork2.http_client().expect("fork2 reuses fork1's build");
        let _ = s.http_client().expect("parent reuses the same build");
        assert_eq!(s.http_builds(), 1, "one build shared across parent + forks");

        s.config.ssl_verify = SslVerify::Disabled;
        let fork3 = s.fork_for_call(display());
        let _ = fork3
            .http_client()
            .expect("fork3 rebuilds under new posture");
        let _ = s.http_client().expect("parent sees the rebuilt client");
        assert_eq!(s.http_builds(), 2, "posture change rebuilds exactly once");
    }

    #[test]
    fn fork_for_call_shares_the_op_lock_holders() {
        use crate::display::{ColorMode, CommandPromptDisplay};

        let s = Session::new(config(), false);
        let fork = s.fork_for_call(CommandPromptDisplay::with_sink(
            Box::new(Vec::new()),
            ColorMode::Never,
        ));
        assert!(fork.op_lock_holders().ptr_eq(s.op_lock_holders()));
        assert!(
            !Session::new(config(), false)
                .op_lock_holders()
                .ptr_eq(s.op_lock_holders()),
            "unrelated sessions must not share a registry"
        );
    }

    #[tokio::test]
    async fn activate_installs_the_op_lock_holders_on_the_active_groups_targets() {
        let mut s = Session::new(config(), false);
        seed_report_with_host(&mut s, "SUSE:Maintenance:1:1", "t1");
        assert!(s.activate("SUSE:Maintenance:1:1").is_active());

        assert!(
            s.targets()
                .get("t1")
                .unwrap()
                .op_lock_holders()
                .ptr_eq(s.op_lock_holders())
        );
    }

    #[tokio::test]
    async fn activate_installs_the_op_lock_holders_on_the_null_groups_targets() {
        let mut s = Session::new(config(), false);
        s.targets_mut().add(mock_target("n1"));
        assert_eq!(s.activate(""), Activation::Empty);

        assert!(
            s.targets()
                .get("n1")
                .unwrap()
                .op_lock_holders()
                .ptr_eq(s.op_lock_holders())
        );
    }

    #[tokio::test]
    async fn set_op_lock_holders_reaches_every_group_it_can_lock() {
        let mut s = Session::new(config(), false);
        seed_report_with_host(&mut s, "SUSE:Maintenance:1:1", "t1");
        seed_report_with_host(&mut s, "SUSE:Maintenance:2:2", "t2");
        s.targets_mut().add(mock_target("n1"));
        s.release_active_guard();

        let shared = OpLockHolders::default();
        s.set_op_lock_holders(shared.clone());

        assert!(s.op_lock_holders().ptr_eq(&shared));
        assert!(
            s.targets()
                .get("n1")
                .unwrap()
                .op_lock_holders()
                .ptr_eq(&shared)
        );
        for (rrid, host) in [
            ("SUSE:Maintenance:1:1", "t1"),
            ("SUSE:Maintenance:2:2", "t2"),
        ] {
            let on_shared = s
                .with_report(rrid, |r| {
                    r.base()
                        .targets
                        .get(host)
                        .unwrap()
                        .op_lock_holders()
                        .ptr_eq(&shared)
                })
                .unwrap();
            assert!(on_shared, "{host} stayed on its own registry");
        }
    }

    /// `fork_for_call` shares the `openqa_transport` cache slot with the
    /// parent, mirroring [`fork_for_call_shares_the_http_client_cache`].
    #[test]
    fn fork_for_call_shares_the_openqa_transport_cache() {
        use crate::display::{ColorMode, CommandPromptDisplay};
        use mtui_config::SslVerify;

        let mut s = Session::new(config(), false);
        let display = || CommandPromptDisplay::with_sink(Box::new(Vec::new()), ColorMode::Never);

        let fork1 = s.fork_for_call(display());
        let fork2 = s.fork_for_call(display());
        let _ = fork1.openqa_transport().expect("fork1 builds");
        let _ = fork2
            .openqa_transport()
            .expect("fork2 reuses fork1's build");
        let _ = s.openqa_transport().expect("parent reuses the same build");
        assert_eq!(
            s.openqa_builds(),
            1,
            "one build shared across parent + forks"
        );

        s.config.ssl_verify = SslVerify::Disabled;
        let fork3 = s.fork_for_call(display());
        let _ = fork3
            .openqa_transport()
            .expect("fork3 rebuilds under new posture");
        let _ = s
            .openqa_transport()
            .expect("parent sees the rebuilt client");
        assert_eq!(s.openqa_builds(), 2, "posture change rebuilds exactly once");
    }

    /// The composition root wires the arbiter + owner onto every added report
    /// (`_pool_selection_active`), so autoconnect takes the pool path.
    #[test]
    fn added_report_has_arbiter_and_owner_wired() {
        let mut s = Session::new(config(), false);
        seed_active_report(&mut s, "SUSE:Maintenance:1:1", &[], &[]);
        let base = s.metadata().base();
        assert!(base.arbiter.is_some(), "arbiter must be wired on add()");
        let owner = base.owner.as_ref().expect("owner wired");
        assert_eq!(
            owner.1, "SUSE:Maintenance:1:1",
            "owner RRID is the report id"
        );
    }

    /// A stand-in for `connect_one`: records its start and in-flight count, then
    /// blocks on its gate until the controller releases it.
    struct WindowProbe {
        active: std::sync::atomic::AtomicUsize,
        peak: std::sync::atomic::AtomicUsize,
        starts: tokio::sync::mpsc::UnboundedSender<usize>,
    }

    async fn gated_host<T>(
        idx: usize,
        probe: Arc<WindowProbe>,
        gate: tokio::sync::oneshot::Receiver<()>,
        out: T,
    ) -> T {
        use std::sync::atomic::Ordering::SeqCst;
        let now = probe.active.fetch_add(1, SeqCst) + 1;
        probe.peak.fetch_max(now, SeqCst);
        let _ = probe.starts.send(idx);
        let _ = gate.await;
        probe.active.fetch_sub(1, SeqCst);
        out
    }

    type WindowGates = Vec<tokio::sync::oneshot::Sender<()>>;
    type WindowStarts = tokio::sync::mpsc::UnboundedReceiver<usize>;

    fn window_fixture<T>(
        outs: Vec<T>,
    ) -> (
        Arc<WindowProbe>,
        WindowStarts,
        WindowGates,
        Vec<impl Future<Output = T>>,
    ) {
        let (starts_tx, starts_rx) = tokio::sync::mpsc::unbounded_channel();
        let probe = Arc::new(WindowProbe {
            active: 0.into(),
            peak: 0.into(),
            starts: starts_tx,
        });
        let mut gates = Vec::new();
        let futs = outs
            .into_iter()
            .enumerate()
            .map(|(idx, out)| {
                let (tx, rx) = tokio::sync::oneshot::channel();
                gates.push(tx);
                gated_host(idx, probe.clone(), rx, out)
            })
            .collect();
        (probe, starts_rx, gates, futs)
    }

    /// Waits up to a virtual second for the next start event.
    async fn next_start(starts: &mut WindowStarts) -> Option<usize> {
        tokio::time::timeout(Duration::from_secs(1), starts.recv())
            .await
            .ok()
            .flatten()
    }

    /// With a slow head host blocked, a free slot is refilled the moment a
    /// sibling completes rather than waiting for the whole first batch.
    #[tokio::test(start_paused = true)]
    async fn connect_window_refills_while_first_host_is_blocked() {
        let (_probe, mut starts, mut gates, futs) = window_fixture(vec!["A", "B", "C"]);
        let (gate_c, gate_b, gate_a) = (
            gates.pop().expect("c"),
            gates.pop().expect("b"),
            gates.pop().expect("a"),
        );
        let controller = async {
            let first = (next_start(&mut starts).await, next_start(&mut starts).await);
            // B is released; A stays blocked while we look for C.
            let _ = gate_b.send(());
            let c_started = next_start(&mut starts).await;
            let _ = gate_a.send(());
            let _ = gate_c.send(());
            (first, c_started)
        };
        let (out, (first, c_started)) =
            tokio::join!(Session::connect_bounded(futs, 2, |out| out), controller);

        assert_eq!(first, (Some(0), Some(1)), "A and B start under bound 2");
        assert_eq!(
            c_started,
            Some(2),
            "C did not start within 1s of virtual time while A was still blocked"
        );
        assert_eq!(out, ["A", "B", "C"]);
    }

    /// In-flight work never exceeds the bound (0 behaves as 1), each future
    /// runs exactly once, and a freed slot is refilled at once.
    #[tokio::test(start_paused = true)]
    async fn connect_window_never_exceeds_bound() {
        for (bound, cap) in [(2usize, 2usize), (1, 1), (0, 1)] {
            let n = 5;
            let (probe, mut starts, gates, futs) = window_fixture((0..n).collect());
            let controller = async {
                let mut seen = Vec::new();
                let mut problems = Vec::new();
                for _ in 0..cap {
                    seen.extend(next_start(&mut starts).await);
                }
                if tokio::time::timeout(Duration::from_millis(10), starts.recv())
                    .await
                    .is_ok()
                {
                    problems.push("a start beyond the bound before any release".to_owned());
                }
                for (i, gate) in gates.into_iter().enumerate() {
                    let _ = gate.send(());
                    if seen.len() < n {
                        match next_start(&mut starts).await {
                            Some(idx) => seen.push(idx),
                            None => problems.push(format!("no refill after releasing host {i}")),
                        }
                    }
                }
                (seen, problems)
            };
            let (out, (seen, problems)) =
                tokio::join!(Session::connect_bounded(futs, bound, |out| out), controller);

            assert!(problems.is_empty(), "bound {bound}: {problems:?}");
            assert_eq!(
                seen,
                (0..n).collect::<Vec<_>>(),
                "bound {bound}: start order"
            );
            assert_eq!(
                probe.peak.load(std::sync::atomic::Ordering::SeqCst),
                cap,
                "bound {bound}: peak in-flight"
            );
            assert_eq!(out, (0..n).collect::<Vec<_>>(), "bound {bound}: results");
        }
    }

    /// Outputs come back in input order whatever the completion order, so a
    /// duplicate host key still resolves to the later input.
    #[tokio::test(start_paused = true)]
    async fn connect_window_returns_input_order() {
        let outs = vec![("h", Ok(1)), ("g", Err("down")), ("h", Ok(3))];
        let (_probe, mut starts, mut gates, futs) = window_fixture(outs.clone());
        let (gate_c, gate_b, gate_a) = (
            gates.pop().expect("c"),
            gates.pop().expect("b"),
            gates.pop().expect("a"),
        );
        let controller = async {
            for _ in 0..3 {
                next_start(&mut starts).await;
            }
            for gate in [gate_c, gate_b, gate_a] {
                let _ = gate.send(());
                tokio::task::yield_now().await;
            }
        };
        let (out, ()) = tokio::join!(Session::connect_bounded(futs, 3, |out| out), controller);

        assert_eq!(out, outs);
        let folded: std::collections::HashMap<_, _> = out.into_iter().collect();
        assert_eq!(folded["h"], Ok(3), "later input wins for a duplicate key");
    }

    /// The states a cancelled or dropped attach leaves behind.
    mod interrupted_attach {
        use super::*;
        use crate::Command;
        use crate::commands::testkit::{Buffer, matches, product_host};
        use crate::commands::{AddHost, LoadTemplate};
        use mtui_hosts::POOL_LOCK_PATH;
        use mtui_testreport::Unattached;
        use mtui_types::enums::TargetState;

        const FAST: &str = "fast.invalid";
        const SLOW: &str = "slow.invalid";
        /// The first command a host runs once its locks are written.
        const AFTER_CLAIM: &str = r"LC_ALL=C rpm -qa --qf '%{NAME} %{EPOCHNUM}:%{VERSION}-%{RELEASE} %{ARCH}\n' && echo mtui-package-set-end";

        fn healthy(host: &str) -> MockConnection {
            product_host(host, "SLES", "15", "5", false)
        }

        /// A host whose connect never ends.
        fn hanging(host: &str) -> MockConnection {
            healthy(host).with_sftp_session_delay(Duration::from_secs(86_400))
        }

        /// A host that hangs with its locks written, before it is attached.
        fn hanging_after_claim(host: &str) -> MockConnection {
            healthy(host).with_blocking_command(AFTER_CLAIM, Arc::default())
        }

        /// A PI-like session with one slot per host of `hosts`, each on its own arch.
        fn slots_session(
            hosts: &[(&str, &MockConnection)],
        ) -> (tempfile::TempDir, Session, Buffer) {
            let arches = ["x86_64", "aarch64"];
            let mut yml = "default:\n".to_owned();
            for ((host, _), arch) in hosts.iter().zip(arches) {
                yml.push_str(&format!(
                    "  - name: {host}\n    arch: {arch}\n    product:\n      name: sles\n      \
                     version:\n        major: 15\n        minor: 5\n"
                ));
            }
            let (dir, config) = config_with_refhosts_yml(&yml);
            let tp = format!(
                "base=sles(major=15,minor=5);arch=[{}]",
                arches[..hosts.len()].join(",")
            );
            let (mut s, buf) = locking_session(config, &[], &[&tp]);
            s.shuffle = no_shuffle;
            s.hold_assumed = true;
            for (host, conn) in hosts {
                s.inject_mock_connection(host, (*conn).clone());
            }
            (dir, s, buf)
        }

        /// Polls `fut` until `reached`, lets it settle, then drops it.
        async fn drop_once<F: Future>(fut: F, reached: impl Fn() -> bool) {
            let settled = async {
                while !reached() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                for _ in 0..200 {
                    tokio::task::yield_now().await;
                }
            };
            tokio::select! {
                biased;
                _ = fut => panic!("the call ended before it could be dropped"),
                () = settled => {}
            }
        }

        fn arbitration(s: &Session) -> (&'static HostArbiter, Owner) {
            let base = s.metadata().base();
            (base.arbiter.unwrap(), base.owner.clone().unwrap())
        }

        /// What `unload`, `session_close` and shutdown do to a report.
        async fn tear_down(s: &mut Session) {
            let report = s.metadata_mut();
            report.release_pool_claims(Duration::from_secs(5)).await;
            report.base_mut().targets.close(None).await;
        }

        async fn within<F: Future>(fut: F) -> F::Output {
            tokio::time::timeout(Duration::from_secs(20), fut)
                .await
                .expect("the cancel was never noticed")
        }

        #[tokio::test]
        async fn a_slot_of_a_dropped_add_host_is_drawn_again() {
            let slow = hanging(SLOW);
            let (_dir, mut s, _buf) = slots_session(&[(SLOW, &slow)]);
            let (arbiter, _) = arbitration(&s);
            drop_once(s.add_testplatform_hosts(), || {
                arbiter.owner_of(SLOW).is_some()
            })
            .await;
            s.inject_mock_connection(SLOW, healthy(SLOW));

            s.add_testplatform_hosts().await;

            assert_eq!(s.targets().names(), [SLOW]);
        }

        #[tokio::test]
        async fn a_dropped_add_host_frees_the_hosts_it_did_not_attach() {
            let (fast, slow) = (healthy(FAST), hanging(SLOW));
            let (_dir, mut s, _buf) = slots_session(&[(FAST, &fast), (SLOW, &slow)]);
            let (arbiter, owner) = arbitration(&s);

            drop_once(s.add_testplatform_hosts(), || holds_a_lock(&fast)).await;

            assert_eq!(s.targets().names(), [FAST]);
            assert_eq!(arbiter.owner_of(FAST), Some(owner));
            assert_eq!(arbiter.owner_of(SLOW), None);
            let base = s.metadata().base();
            assert!(base.pool_claims.contains(FAST) && !base.pool_claims.contains(SLOW));
            assert!(base.pool_slots.contains_key(FAST) && !base.pool_slots.contains_key(SLOW));
        }

        #[tokio::test]
        async fn a_host_attached_before_the_drop_keeps_its_product_drift() {
            let fast = product_host(FAST, "SLES", "15", "6", false);
            let slow = hanging(SLOW);
            let (_dir, mut s, _buf) = slots_session(&[(FAST, &fast), (SLOW, &slow)]);

            drop_once(s.add_testplatform_hosts(), || holds_a_lock(&fast)).await;

            assert_eq!(s.targets().names(), [FAST]);
            assert!(s.metadata().base().product_warnings.contains_key(FAST));
        }

        #[tokio::test]
        async fn a_dropped_named_add_host_frees_its_host() {
            let slow = hanging(SLOW);
            let (_dir, mut s, _buf) = slots_session(&[(SLOW, &slow)]);
            let (arbiter, _) = arbitration(&s);

            drop_once(s.add_named_hosts(vec![SLOW.to_owned()]), || {
                arbiter.owner_of(SLOW).is_some()
            })
            .await;

            assert_eq!(arbiter.owner_of(SLOW), None);
            assert!(s.metadata().base().pool_claims.is_empty());
        }

        #[tokio::test]
        async fn a_drop_while_waiting_for_a_busy_slot_frees_the_drawn_one() {
            let (fast, slow) = (healthy(FAST), healthy(SLOW));
            let (_dir, mut s, _buf) = slots_session(&[(FAST, &fast), (SLOW, &slow)]);
            s.config.lock_wait = 3600;
            let (arbiter, _) = arbitration(&s);
            let other: Owner = ("reg".to_owned(), "SUSE:Maintenance:2:2".to_owned());
            assert!(arbiter.try_acquire(SLOW, &other));

            drop_once(s.add_testplatform_hosts(), || {
                arbiter.owner_of(FAST).is_some()
            })
            .await;

            assert_eq!(arbiter.owner_of(FAST), None);
            assert_eq!(arbiter.owner_of(SLOW), Some(other));
        }

        /// `add_host` of FAST, whose testing lock fails with a long text, and of
        /// SLOW, whose lock someone else holds and `[lock] wait` waits for.
        fn adding_beside_a_wait() -> (tempfile::TempDir, Session, Buffer, MockConnection) {
            let path = mtui_hosts::TARGET_LOCK_PATH;
            let fast = healthy(FAST).with_exclusive_write_error_text(path, "x".repeat(100_000));
            let slow = locked_host(SLOW, op_lock_line("otheruser", 99, 60));
            let (dir, config) = config_with_path_refhosts();
            let (mut s, buf) = locking_session(config, &[], &[]);
            s.config.lock_wait = 600;
            s.hold_assumed = true;
            s.inject_mock_connection(FAST, fast.clone());
            s.inject_mock_connection(SLOW, slow);
            (dir, s, buf, fast)
        }

        #[tokio::test]
        async fn a_dropped_call_leaves_why_a_host_has_no_testing_lock_on_the_host() {
            use crate::Command;
            let (_dir, mut s, buf, fast) = adding_beside_a_wait();
            let args = crate::commands::testkit::matches(
                &crate::commands::AddHost,
                &["-t", FAST, "-t", SLOW],
            );

            drop_once(crate::commands::AddHost.run(&mut s, &args), || {
                fast.commands().iter().any(|c| c == AFTER_CLAIM)
            })
            .await;

            assert!(!buf.contents().contains("testing lock"), "fixture: printed");
            assert_eq!(s.targets().names(), [FAST]);
            let why = format!("sftp error on {FAST}: {}", "x".repeat(MESSAGE_LIMIT));
            let why = format!("{}…[truncated]", &why[..MESSAGE_LIMIT]);
            let fast = s.targets().get(FAST).expect("attached");
            assert_eq!(fast.missing_lock(), Some(why.as_str()));
        }

        /// Its output named the host, so a later aborted call has nothing to add.
        #[tokio::test]
        async fn a_finished_call_leaves_no_missing_lock_on_the_host() {
            use crate::Command;
            let (_dir, mut s, buf, _fast) = adding_beside_a_wait();
            let args = crate::commands::testkit::matches(&crate::commands::AddHost, &["-t", FAST]);

            crate::commands::AddHost
                .run(&mut s, &args)
                .await
                .expect("attached");

            assert!(buf.contents().contains("without a confirmed testing lock"));
            let fast = s.targets().get(FAST).expect("attached");
            assert_eq!(fast.missing_lock(), None);
        }

        const FIRST: &str = "SUSE:Maintenance:1:1";
        const SECOND: &str = "SUSE:Maintenance:2:2";

        /// Why `host` of `rrid` is recorded as attached without its testing lock.
        fn missing_lock_of(s: &Session, rrid: &str, host: &str) -> Option<String> {
            s.with_report(rrid, |r| {
                let target = r.base().targets.get(host).expect("attached");
                target.missing_lock().map(str::to_owned)
            })
            .expect("loaded")
        }

        /// [`adding_beside_a_wait`] with a second template, where only the first
        /// has SLOW already, so that a fan-out waits on the second.
        fn adding_to_two_templates() -> (tempfile::TempDir, Session, Buffer) {
            let (dir, mut s, buf, _fast) = adding_beside_a_wait();
            seed_active_report(&mut s, SECOND, &[], &[]);
            for (rrid, slow) in [(FIRST, true), (SECOND, false)] {
                s.with_report_mut(rrid, |r| {
                    let base = r.base_mut();
                    // One host for both, which the in-process claim refuses.
                    (base.arbiter, base.owner) = (None, None);
                    base.lock_comment = "mtui pi".to_owned();
                    if slow {
                        let conn = Box::new(healthy(SLOW));
                        base.targets
                            .add(Target::with_connection(SLOW, TargetState::Enabled, conn));
                    }
                })
                .expect("loaded");
            }
            (dir, s, buf)
        }

        /// `argv` parsed with the template flags, which `matches` lacks.
        fn parsed(command: &dyn crate::Command, argv: &[&str]) -> clap::ArgMatches {
            crate::engine::command_parser(command)
                .no_binary_name(true)
                .try_get_matches_from(argv)
                .expect("argv should parse")
        }

        async fn run_to_its_end(s: &mut Session, command: &dyn crate::Command, argv: &[&str]) {
            let args = parsed(command, argv);
            command.run(s, &args).await.expect("the command succeeds");
        }

        #[tokio::test]
        async fn a_finished_fan_out_leaves_no_missing_lock_on_any_template() {
            let (_dir, mut s, buf) = adding_to_two_templates();

            let argv = ["-t", FAST, "--all-templates"];
            run_to_its_end(&mut s, &crate::commands::AddHost, &argv).await;

            let printed = buf.contents();
            assert_eq!(printed.matches("confirmed testing lock").count(), 2);
            for rrid in [FIRST, SECOND] {
                assert_eq!(missing_lock_of(&s, rrid, FAST), None, "{rrid}");
            }
        }

        /// A client looking into a stuck `add_host` queues behind it, and runs
        /// before the abort's release reads the record.
        #[tokio::test]
        async fn another_call_leaves_the_missing_lock_of_a_dropped_one() {
            const OTHER: &str = "other.invalid";
            let (_dir, mut s, _buf, fast) = adding_beside_a_wait();
            let path = mtui_hosts::TARGET_LOCK_PATH;
            s.inject_mock_connection(OTHER, healthy(OTHER).with_exclusive_write_error(path));
            let args = parsed(&crate::commands::AddHost, &["-t", FAST, "-t", SLOW]);
            drop_once(
                crate::Command::run(&crate::commands::AddHost, &mut s, &args),
                || fast.commands().iter().any(|c| c == AFTER_CLAIM),
            )
            .await;
            assert!(missing_lock_of(&s, FIRST, FAST).is_some(), "fixture");

            run_to_its_end(&mut s, &crate::commands::ListHosts, &[]).await;
            assert!(missing_lock_of(&s, FIRST, FAST).is_some());

            run_to_its_end(&mut s, &crate::commands::AddHost, &["-t", OTHER]).await;
            assert!(missing_lock_of(&s, FIRST, FAST).is_some());
            assert_eq!(missing_lock_of(&s, FIRST, OTHER), None);
        }

        #[tokio::test]
        async fn a_fan_out_dropped_on_its_second_template_keeps_the_first_ones_record() {
            let (_dir, mut s, buf) = adding_to_two_templates();
            let args = parsed(
                &crate::commands::AddHost,
                &["-t", FAST, "-t", SLOW, "--all-templates"],
            );

            drop_once(
                crate::Command::run(&crate::commands::AddHost, &mut s, &args),
                || buf.contents().contains(SECOND),
            )
            .await;

            let printed = buf.contents();
            assert_eq!(
                printed.matches("confirmed testing lock").count(),
                1,
                "{printed}"
            );
            assert!(missing_lock_of(&s, FIRST, FAST).is_some());
            run_to_its_end(&mut s, &crate::commands::ListHosts, &["-T", FIRST]).await;
            assert!(missing_lock_of(&s, FIRST, FAST).is_some());
        }

        #[tokio::test]
        async fn a_teardown_releases_a_host_connected_before_the_drop() {
            let (fast, slow) = (healthy(FAST), hanging(SLOW));
            let (_dir, mut s, _buf) = slots_session(&[(FAST, &fast), (SLOW, &slow)]);
            drop_once(s.add_testplatform_hosts(), || holds_a_lock(&fast)).await;
            assert!(holds_a_lock(&fast), "fixture: nothing to release");

            tear_down(&mut s).await;

            assert!(!holds_a_lock(&fast));
        }

        #[tokio::test]
        async fn a_teardown_releases_a_host_dropped_between_its_claim_and_its_attach() {
            let fast = hanging_after_claim(FAST);
            let (_dir, mut s, _buf) = slots_session(&[(FAST, &fast)]);
            drop_once(s.add_testplatform_hosts(), || {
                fast.commands().iter().any(|c| c == AFTER_CLAIM)
            })
            .await;
            assert!(holds_a_lock(&fast), "fixture: nothing to release");
            assert!(s.targets().is_empty(), "a half-read host must not attach");

            tear_down(&mut s).await;

            assert!(!holds_a_lock(&fast));
        }

        /// A host whose attach was dropped with its claim written.
        async fn dropped_after_claim() -> (tempfile::TempDir, Session, MockConnection) {
            let fast = hanging_after_claim(FAST);
            let (dir, mut s, _buf) = slots_session(&[(FAST, &fast)]);
            drop_once(s.add_testplatform_hosts(), || {
                fast.commands().iter().any(|c| c == AFTER_CLAIM)
            })
            .await;
            assert!(holds_a_lock(&fast), "fixture: nothing to release");
            (dir, s, fast)
        }

        #[tokio::test]
        async fn the_next_add_host_releases_what_a_dropped_one_left() {
            let (_dir, mut s, fast) = dropped_after_claim().await;
            s.inject_mock_connection(FAST, hanging(FAST));
            s.metadata_mut().base_mut().testplatforms.clear();

            s.add_testplatform_hosts().await;

            assert!(!holds_a_lock(&fast));
            assert!(s.metadata().base().take_unattached().is_empty());
        }

        #[tokio::test]
        async fn a_host_that_does_not_answer_the_release_stays_for_the_teardown() {
            let (_dir, mut s, _fast) = dropped_after_claim().await;
            s.config.connect_timeout = 0;
            s.metadata_mut().base_mut().testplatforms.clear();
            for u in s.metadata().base().take_unattached() {
                let conn = healthy(FAST).with_blocking_close(Arc::default());
                let target = Target::with_connection(FAST, TargetState::Enabled, Box::new(conn));
                s.metadata()
                    .base()
                    .unattached
                    .push(Unattached { target, ..u });
            }

            s.add_testplatform_hosts().await;

            assert_eq!(s.metadata().base().take_unattached().len(), 1);
        }

        /// Drops the attach of a host that takes the pool claim only, or the
        /// operation lock only.
        async fn teardown_after_a_drop(pool: bool) {
            let fast = hanging_after_claim(FAST);
            let (_dir, mut s, _buf) = slots_session(&[(FAST, &fast)]);
            let base = s.metadata_mut().base_mut();
            if pool {
                base.lock_comment.clear();
                base.pool_claims.insert(FAST.to_owned());
            }
            let nobody = std::collections::HashSet::new();
            let attach = s.connect_and_add_hosts(vec![FAST.to_owned()], "", &nobody);
            drop_once(attach, || fast.commands().iter().any(|c| c == AFTER_CLAIM)).await;
            let locks = [POOL_LOCK_PATH, mtui_hosts::TARGET_LOCK_PATH];
            assert_eq!(
                locks.map(|l| fast.file_contents(l).is_some()),
                [pool, !pool],
                "fixture"
            );

            tear_down(&mut s).await;

            assert!(!holds_a_lock(&fast));
        }

        #[tokio::test]
        async fn a_teardown_releases_a_dropped_attach_with_either_lock_alone() {
            teardown_after_a_drop(true).await;
            teardown_after_a_drop(false).await;
        }

        #[tokio::test]
        async fn attaching_a_host_retires_the_connection_an_earlier_attach_left() {
            let fast = hanging_after_claim(FAST).with_blocking_sftp_remove(Arc::default());
            let (_dir, mut s, _buf) = slots_session(&[(FAST, &fast)]);
            s.config.connect_timeout = 0;
            drop_once(s.add_testplatform_hosts(), || {
                fast.commands().iter().any(|c| c == AFTER_CLAIM)
            })
            .await;
            let again = fast.clone().with_blocking_command("none", Arc::default());
            s.inject_mock_connection(FAST, again);

            s.add_named_hosts(vec![FAST.to_owned()]).await;

            let target = s.targets_mut().get_mut(FAST).expect("attached");
            let holder = target.foreign_operation_lock().await.expect("read");
            assert!(holder.is_none(), "{holder:?}");
            assert!(target.holds_operation_lock(), "attached without its lock");
        }

        /// The host an earlier attach left with its operation lock on record,
        /// and a connection to it that answers again.
        async fn left_with_its_lock() -> (tempfile::TempDir, Session, MockConnection) {
            let fast = hanging_after_claim(FAST).with_blocking_sftp_remove(Arc::default());
            let (dir, mut s, _buf) = slots_session(&[(FAST, &fast)]);
            s.config.connect_timeout = 0;
            drop_once(s.add_testplatform_hosts(), || {
                fast.commands().iter().any(|c| c == AFTER_CLAIM)
            })
            .await;
            // The backup step has no budget at 0 and would hide a refusal.
            s.config.connect_timeout = 1;
            let again = fast.with_blocking_command("none", Arc::default());
            s.inject_mock_connection(FAST, again.clone());
            (dir, s, again)
        }

        #[tokio::test]
        async fn a_pool_draw_takes_back_a_host_this_report_left_locked() {
            let (_dir, mut s, _again) = left_with_its_lock().await;

            let unserved = s.add_testplatform_hosts().await;

            assert_eq!(unserved, Vec::new());
            let target = s.targets().get(FAST).expect("attached");
            assert!(target.holds_operation_lock(), "attached without its lock");
        }

        /// The file this report left was removed by force and another template of
        /// this process locked the host; the entry still has the old one on record.
        #[tokio::test]
        async fn a_pool_draw_refuses_a_left_host_a_sibling_template_locked_since() {
            let (_dir, mut s, again) = left_with_its_lock().await;
            let unblocked = MockConnection::new(FAST);
            let mut sibling =
                Target::with_connection(FAST, TargetState::Enabled, Box::new(unblocked.clone()));
            sibling.set_op_lock_holders(s.op_lock_holders.clone());
            sibling.set_rrid("SUSE:Maintenance:2:2");
            sibling.lock("").await.expect("locked");
            let line = unblocked.file_contents(mtui_hosts::TARGET_LOCK_PATH);
            let _ = again.with_file(mtui_hosts::TARGET_LOCK_PATH, line.expect("a line"));

            let unserved = s.add_testplatform_hosts().await;

            assert!(s.targets().is_empty(), "attached under another template");
            let why = format!("{unserved:?}");
            assert!(why.contains("OperationLocked"), "{why}");
        }

        #[tokio::test]
        async fn a_pool_draw_refuses_a_left_host_another_owner_locked_since() {
            let (_dir, mut s, again) = left_with_its_lock().await;
            let line = op_lock_line("otheruser", 99, 60);
            let _ = again.with_file(mtui_hosts::TARGET_LOCK_PATH, line);

            let unserved = s.add_testplatform_hosts().await;

            assert!(s.targets().is_empty());
            let why = format!("{unserved:?}");
            assert!(why.contains("OperationLocked { by: \"otheruser\""), "{why}");
        }

        /// The lock on record is another template's of this process; what this
        /// report left is a pool claim only.
        #[tokio::test]
        async fn a_pool_draw_refuses_a_left_host_a_sibling_template_locked() {
            let fast = hanging_after_claim(FAST).with_blocking_sftp_remove(Arc::default());
            let (_dir, mut s, _buf) = slots_session(&[(FAST, &fast)]);
            s.config.connect_timeout = 0;
            s.metadata_mut().base_mut().lock_comment.clear();
            drop_once(s.add_testplatform_hosts(), || {
                fast.commands().iter().any(|c| c == AFTER_CLAIM)
            })
            .await;
            let mut sibling =
                Target::with_connection(FAST, TargetState::Enabled, Box::new(fast.clone()));
            sibling.set_op_lock_holders(s.op_lock_holders.clone());
            sibling.set_rrid("SUSE:Maintenance:2:2");
            sibling.lock("").await.expect("locked");
            // Another host this report left locked says nothing about FAST.
            let slow = MockConnection::new(SLOW).with_blocking_sftp_remove(Arc::default());
            let mut target = Target::with_connection(SLOW, TargetState::Enabled, Box::new(slow));
            target.lock("").await.expect("locked");
            let left = Unattached {
                target,
                pool: false,
            };
            s.metadata().base().unattached.push(left);
            s.config.connect_timeout = 1;
            let again = fast.with_blocking_command("none", Arc::default());
            s.inject_mock_connection(FAST, again);

            let unserved = s.add_testplatform_hosts().await;

            assert!(s.targets().is_empty());
            let why = format!("{unserved:?}");
            assert!(why.contains("OperationLocked"), "{why}");
        }

        #[tokio::test]
        async fn a_claim_that_failed_after_its_write_is_released_at_once() {
            let fast = healthy(FAST)
                .with_exclusive_write_timeout(POOL_LOCK_PATH)
                .with_nth_open_timeout(POOL_LOCK_PATH, 2);
            let (_dir, mut s, _buf) = slots_session(&[(FAST, &fast)]);

            let unserved = s.add_testplatform_hosts().await;

            let why = format!("{unserved:?}");
            assert!(why.contains("ClaimFailed"), "{why}");
            assert!(!holds_a_lock(&fast));
            assert!(fast.is_closed());
            assert!(s.metadata().base().unattached.names().is_empty());
        }

        /// The claim's own clean-up fails, the release right after it does not.
        #[tokio::test]
        async fn a_claim_file_the_release_removed_is_not_called_left() {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            let fast = healthy(FAST)
                .with_exclusive_write_left_empty(POOL_LOCK_PATH)
                .with_open_error_after_create(POOL_LOCK_PATH)
                .with_mtime(POOL_LOCK_PATH, now - 10);
            let (_dir, mut s, _buf) = slots_session(&[(FAST, &fast)]);

            let refused = s.add_named_hosts(vec![FAST.to_owned()]).await;

            assert!(!holds_a_lock(&fast));
            assert!(s.metadata().base().unattached.names().is_empty());
            assert_eq!(
                refused[0].1.render(),
                format!(
                    "pool claim failed: sftp error on {FAST}: writing {POOL_LOCK_PATH} failed: \
                     scripted write failure"
                )
            );
        }

        /// The operation lock landed unread. The release before the draw reads it
        /// and then hangs, or cannot read it and leaves it known as a file only.
        #[tokio::test]
        async fn a_pool_draw_takes_back_a_host_this_report_left_a_lock_file_on() {
            use mtui_hosts::TARGET_LOCK_PATH;

            for readable in [true, false] {
                let again = healthy(FAST);
                let (_dir, mut s, _buf) = slots_session(&[(FAST, &again)]);
                let fast = again
                    .clone()
                    .with_exclusive_write_unanswered(TARGET_LOCK_PATH)
                    .with_blocking_sftp_remove(Arc::default());
                let fast = if readable {
                    fast.with_open_error_after_create(TARGET_LOCK_PATH)
                } else {
                    fast.with_open_error(TARGET_LOCK_PATH)
                };
                let mut target =
                    Target::with_connection(FAST, TargetState::Enabled, Box::new(fast));
                target.set_op_lock_holders(s.op_lock_holders.clone());
                target.lock("mtui pi").await.unwrap_err();
                assert!(again.file_contents(TARGET_LOCK_PATH).is_some());
                let left = Unattached {
                    target,
                    pool: false,
                };
                s.metadata().base().unattached.push(left);
                s.config.connect_timeout = 1;

                let unserved = s.add_testplatform_hosts().await;

                assert_eq!(unserved, Vec::new(), "{readable}");
                let target = s.targets().get(FAST).expect("attached");
                assert!(target.holds_operation_lock(), "attached without its lock");
            }
        }

        #[tokio::test(start_paused = true)]
        async fn the_release_of_a_failed_claim_is_bounded() {
            let fast = healthy(FAST)
                .with_exclusive_write_timeout(POOL_LOCK_PATH)
                .with_nth_open_timeout(POOL_LOCK_PATH, 2)
                .with_blocking_sftp_remove(Arc::default());
            let (_dir, mut s, _buf) = slots_session(&[(FAST, &fast)]);
            let started = tokio::time::Instant::now();

            let refused = within(s.add_named_hosts(vec![FAST.to_owned()])).await;

            assert!(
                matches!(&refused[..], [(h, HostFailure::ClaimFailed { .. })] if h == FAST),
                "{refused:?}"
            );
            assert_eq!(started.elapsed(), Duration::from_secs(5));
            assert_eq!(s.metadata().base().unattached.names(), [FAST]);
        }

        /// The other session holds the host only while it connects, and fails.
        #[tokio::test]
        async fn a_host_another_session_was_trying_is_released_later() {
            let (_dir, mut s, fast) = dropped_after_claim().await;
            let (arbiter, (_, rrid)) = arbitration(&s);
            let other: Owner = ("other".to_owned(), rrid);
            assert!(arbiter.try_acquire(FAST, &other));
            s.add_named_hosts(Vec::new()).await;
            assert!(holds_a_lock(&fast), "released under another session");
            arbiter.release(FAST, &other);

            s.add_named_hosts(Vec::new()).await;

            assert!(!holds_a_lock(&fast));
        }

        /// [`dropped_after_claim`], with the host attached meanwhile by another
        /// session of the same update, whose testing lock was refused.
        async fn attached_by_another_session(
            fast: MockConnection,
        ) -> (tempfile::TempDir, Session, Target) {
            let (dir, mut s, _buf) = slots_session(&[(FAST, &fast)]);
            drop_once(s.add_testplatform_hosts(), || {
                fast.commands().iter().any(|c| c == AFTER_CLAIM)
            })
            .await;
            let (arbiter, (_, rrid)) = arbitration(&s);
            assert!(arbiter.try_acquire(FAST, &("other".to_owned(), rrid.clone())));
            let conn = Box::new(fast.clone());
            let mut other = Target::with_connection(FAST, TargetState::Enabled, conn);
            other.set_op_lock_holders(s.op_lock_holders.clone());
            other.set_rrid(rrid);
            assert!(other.pool_claim("mtui pool x").await.expect("adopted"));
            other.lock("mtui pi").await.expect_err("held by the first");
            (dir, s, other)
        }

        /// An `update` of the other session needs the operation lock; the pool
        /// claim is its own by now.
        #[tokio::test]
        async fn a_left_operation_lock_does_not_block_another_session() {
            for teardown in [false, true] {
                let fast = hanging_after_claim(FAST);
                let (_dir, mut s, mut other) = attached_by_another_session(fast.clone()).await;

                if teardown {
                    tear_down(&mut s).await;
                } else {
                    s.add_named_hosts(Vec::new()).await;
                }

                let holder = other.foreign_operation_lock().await.expect("read");
                assert!(holder.is_none(), "teardown {teardown}: {holder:?}");
                other.lock("").await.expect("free for the update");
                assert!(
                    fast.file_contents(POOL_LOCK_PATH).is_some(),
                    "teardown {teardown}: the other session's claim is gone"
                );
                assert_eq!(s.metadata().base().unattached.names(), [FAST]);
            }
        }

        #[tokio::test(start_paused = true)]
        async fn a_dead_host_of_another_session_delays_add_host_by_seconds_only() {
            let fast = hanging_after_claim(FAST).with_blocking_sftp_remove(Arc::default());
            let (_dir, mut s, _other) = attached_by_another_session(fast).await;
            s.config.connect_timeout = 60;
            let started = tokio::time::Instant::now();

            s.add_named_hosts(Vec::new()).await;

            assert_eq!(started.elapsed(), Duration::from_secs(5));
            assert_eq!(s.metadata().base().unattached.names(), [FAST]);
            s.cancel_token().cancel();
            let started = tokio::time::Instant::now();
            s.add_named_hosts(Vec::new()).await;
            assert_eq!(started.elapsed(), Duration::ZERO, "deaf to the cancel");
            assert_eq!(s.metadata().base().unattached.names(), [FAST]);
        }

        /// Naming the claim as ours to clear would cost the other session its host.
        #[tokio::test]
        async fn a_teardown_says_a_claim_another_session_took_is_not_ours() {
            let (_dir, mut s, _fast) = dropped_after_claim().await;
            let (arbiter, (_, rrid)) = arbitration(&s);
            assert!(arbiter.try_acquire(FAST, &("other".to_owned(), rrid)));

            tear_down(&mut s).await;

            let left = s.metadata().base().leftovers();
            assert_eq!(
                left.get(FAST).and_then(|l| l.pool_claim),
                Some(mtui_hosts::CloseRelease::TakenOver)
            );
        }

        /// What the report left, by the pool claim's side only.
        #[tokio::test]
        async fn a_teardown_names_a_claim_by_who_holds_it() {
            for (pool, other, want) in [
                (true, false, Some(mtui_hosts::CloseRelease::Attempted)),
                (false, true, None),
            ] {
                let conn = MockConnection::new(FAST).failing_sftp_remove();
                let mut target =
                    Target::with_connection(FAST, TargetState::Enabled, Box::new(conn));
                target.lock("").await.expect("locked");
                if pool {
                    assert!(target.pool_claim("mtui pool x").await.expect("claimed"));
                }
                let (_dir, mut s, _buf) = slots_session(&[(FAST, &healthy(FAST))]);
                let (arbiter, (_, rrid)) = arbitration(&s);
                if other {
                    assert!(arbiter.try_acquire(FAST, &("other".to_owned(), rrid)));
                }
                let base = s.metadata().base();
                base.unattached.push(Unattached { target, pool });

                tear_down(&mut s).await;

                let left = s.metadata().base().leftovers();
                assert_eq!(left.get(FAST).map(|l| l.pool_claim), Some(want));
            }
        }

        /// The new attach loses the pool claim, but the operation lock the
        /// earlier one wrote is still on the host.
        #[tokio::test]
        async fn a_refused_attach_keeps_what_an_earlier_one_left_on_the_host() {
            let fast = hanging_after_claim(FAST).with_blocking_sftp_remove(Arc::default());
            let (_dir, mut s, _buf) = slots_session(&[(FAST, &fast)]);
            s.config.connect_timeout = 0;
            drop_once(s.add_testplatform_hosts(), || {
                fast.commands().iter().any(|c| c == AFTER_CLAIM)
            })
            .await;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            let foreign = format!("{now}:otheruser:99:mtui pool SUSE:Maintenance:2:2 [bob]");
            let again = fast.clone().with_file(POOL_LOCK_PATH, foreign.into_bytes());
            s.inject_mock_connection(FAST, again);

            let refused = s.add_named_hosts(vec![FAST.to_owned()]).await;

            assert!(
                matches!(&refused[..], [(_, HostFailure::ClaimedBy(_))]),
                "{refused:?}"
            );
            assert_eq!(s.metadata().base().take_unattached().len(), 1);
        }

        /// The second attach takes neither lock itself, but answers for the
        /// first one's.
        #[tokio::test]
        async fn a_dropped_attach_keeps_answering_for_an_earlier_ones_claim() {
            let fast = hanging_after_claim(FAST).with_blocking_sftp_remove(Arc::default());
            let (_dir, mut s, _buf) = slots_session(&[(FAST, &fast)]);
            s.config.connect_timeout = 0;
            let seen = || fast.commands().iter().filter(|c| *c == AFTER_CLAIM).count();
            drop_once(s.add_testplatform_hosts(), || seen() == 1).await;
            s.metadata_mut().base_mut().lock_comment.clear();
            let nobody = std::collections::HashSet::new();

            let attach = s.connect_and_add_hosts(vec![FAST.to_owned()], "", &nobody);
            drop_once(attach, || seen() == 2).await;

            let left = s.metadata().base().take_unattached();
            assert_eq!(left.iter().map(|u| u.pool).collect::<Vec<_>>(), [true]);
        }

        /// The claim landed but its reply did not, and the read that would
        /// settle it failed too.
        #[tokio::test]
        async fn a_claim_that_failed_after_its_write_is_kept_for_release() {
            let fast = healthy(FAST)
                .with_exclusive_write_timeout(POOL_LOCK_PATH)
                .with_link_lost_on_open(POOL_LOCK_PATH, 2);
            let (_dir, mut s, _buf) = slots_session(&[(FAST, &fast)]);

            let refused = s.add_named_hosts(vec![FAST.to_owned()]).await;

            assert!(
                matches!(&refused[..], [(h, HostFailure::ClaimFailed { .. })] if h == FAST),
                "{refused:?}"
            );
            assert!(holds_a_lock(&fast), "fixture: nothing was written");
            assert_eq!(s.metadata().base().take_unattached().len(), 1);
        }

        /// The first attach is dropped while the empty claim file it made is
        /// given its time to settle, and the release before the second one runs
        /// out of time in the same place.
        #[tokio::test]
        async fn the_next_attach_removes_the_claim_file_a_dropped_one_could_not_write() {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            let mtime = mtui_hosts::MockSftpOp::Mtime(POOL_LOCK_PATH.into());
            let again = healthy(FAST).with_plant_before_nth(
                mtime.clone(),
                3,
                POOL_LOCK_PATH,
                Some(Vec::new()),
                Some(now - 10),
            );
            let fast = again
                .clone()
                .with_exclusive_write_left_empty(POOL_LOCK_PATH);
            let (_dir, mut s, _buf) = slots_session(&[(FAST, &fast)]);
            s.config.connect_timeout = 0;
            let settling = || fast.sftp_ops().iter().filter(|op| **op == mtime).count();
            drop_once(s.add_testplatform_hosts(), || settling() == 1).await;
            assert_eq!(fast.file_contents(POOL_LOCK_PATH), Some(Vec::new()));
            s.inject_mock_connection(FAST, again);

            let refused = s.add_named_hosts(vec![FAST.to_owned()]).await;

            assert_eq!(refused, Vec::new());
            assert_eq!(settling(), 3, "fixture: the release has to time out");
            let line = fast.file_contents(POOL_LOCK_PATH).expect("claimed");
            assert!(String::from_utf8_lossy(&line).contains("mtui pool SUSE:Maintenance:1:1"));
        }

        #[tokio::test]
        async fn a_host_being_released_cannot_be_claimed_by_another_session() {
            let (_dir, s, _fast) = dropped_after_claim().await;
            let (arbiter, (_, rrid)) = arbitration(&s);
            let _releasing = s.metadata().base().take_unattached();

            assert!(!arbiter.try_acquire(FAST, &("other".to_owned(), rrid)));
        }

        #[tokio::test(start_paused = true)]
        async fn a_dead_waiting_host_delays_the_next_add_host_by_seconds_only() {
            for (connect_timeout, bound) in [(60, 5), (2, 2)] {
                let fast = hanging_after_claim(FAST).with_blocking_sftp_remove(Arc::default());
                let (_dir, mut s, _buf) = slots_session(&[(FAST, &fast)]);
                s.config.connect_timeout = connect_timeout;
                drop_once(s.add_testplatform_hosts(), || {
                    fast.commands().iter().any(|c| c == AFTER_CLAIM)
                })
                .await;
                let started = tokio::time::Instant::now();

                s.add_named_hosts(Vec::new()).await;

                let took = started.elapsed();
                assert_eq!(took, Duration::from_secs(bound));
                assert_eq!(s.metadata().base().take_unattached().len(), 1);
            }
        }

        #[tokio::test(start_paused = true)]
        async fn a_cancel_after_the_claim_does_not_wait_out_a_dead_host() {
            let (_dir, mut s, _buf) = slots_session(&[(FAST, &healthy(FAST))]);
            let fast = hanging_after_claim(FAST)
                .with_blocking_sftp_remove(Arc::default())
                .with_cancel_on_command(AFTER_CLAIM, s.cancel_token());
            s.inject_mock_connection(FAST, fast);
            let started = tokio::time::Instant::now();

            let refused = within(s.add_named_hosts(vec![FAST.to_owned()])).await;

            assert_eq!(refused, vec![(FAST.to_owned(), HostFailure::Cancelled)]);
            assert_eq!(started.elapsed(), Duration::from_secs(5));
            assert_eq!(s.metadata().base().unattached.names(), [FAST]);
        }

        /// Our own write may have been cut into an empty file: it is given up,
        /// so the log is the only place that names the host.
        #[tokio::test]
        async fn an_empty_claim_file_is_given_up_with_a_warning() {
            use crate::commands::testkit::log_capture;
            let (_dir, mut s, _buf) = slots_session(&[(FAST, &healthy(FAST))]);
            let conn = MockConnection::new(FAST).with_file(POOL_LOCK_PATH, "");
            let target = Target::with_connection(FAST, TargetState::Enabled, Box::new(conn));
            let base = s.metadata().base();
            base.unattached.push(Unattached { target, pool: true });
            log_capture::start();

            s.add_named_hosts(Vec::new()).await;

            let logged = log_capture::take();
            assert!(
                logged.iter().any(|e| e.fields.contains(FAST)
                    && e.message
                        .as_deref()
                        .is_some_and(|m| m.contains("pool claim"))),
                "{:?}",
                logged.iter().map(|e| &e.fields).collect::<Vec<_>>()
            );
            assert!(s.metadata().base().unattached.names().is_empty());
        }

        #[tokio::test(start_paused = true)]
        async fn a_cancel_stops_the_release_of_what_an_earlier_attach_left() {
            let fast = hanging_after_claim(FAST).with_blocking_sftp_remove(Arc::default());
            let (_dir, mut s, _buf) = slots_session(&[(FAST, &fast)]);
            drop_once(s.add_testplatform_hosts(), || {
                fast.commands().iter().any(|c| c == AFTER_CLAIM)
            })
            .await;
            s.config.connect_timeout = 30;
            s.cancel_token().cancel();
            let started = tokio::time::Instant::now();

            within(s.add_named_hosts(Vec::new())).await;

            assert_eq!(started.elapsed(), Duration::ZERO, "waited for a dead host");
            assert_eq!(s.metadata().base().take_unattached().len(), 1);
        }

        /// The load waits for a slot whose only host is busy.
        #[tokio::test]
        async fn an_autoconnect_cancelled_while_picking_hosts_is_stopped() {
            let (fast, slow) = (healthy(FAST), healthy(SLOW));
            let (_dir, mut s, _buf) = slots_session(&[(FAST, &fast), (SLOW, &slow)]);
            s.config.lock_wait = 3600;
            let (arbiter, (_, rrid)) = arbitration(&s);
            let other: Owner = ("reg".to_owned(), "SUSE:Maintenance:2:2".to_owned());
            assert!(arbiter.try_acquire(SLOW, &other));
            let token = s.cancel_token();
            let cancel = async {
                while arbiter.owner_of(FAST).is_none() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                token.cancel();
            };

            let (stopped, ()) = tokio::join!(within(s.autoconnect_active(&rrid)), cancel);

            assert!(stopped, "the load would report success");
            assert!(s.targets().is_empty());
        }

        /// The drawn host has no command set, and the only other one is busy.
        #[tokio::test]
        async fn an_autoconnect_cancelled_in_its_backup_step_is_stopped() {
            let unusable = product_host(FAST, "SLES", "15", "5", true)
                .with_sftp_session_delay(Duration::from_millis(50));
            let (dir, mut s, _buf) = slots_session(&[(FAST, &unusable)]);
            let yml = dir.path().join("refhosts.yml");
            let row = std::fs::read_to_string(&yml).unwrap();
            let sibling = row.replace("default:\n", "").replace(FAST, SLOW);
            std::fs::write(&yml, row + &sibling).unwrap();
            s.config.lock_wait = 3600;
            s.config.connect_timeout = 60;
            let (arbiter, (_, rrid)) = arbitration(&s);
            let other: Owner = ("reg".to_owned(), "SUSE:Maintenance:2:2".to_owned());
            assert!(arbiter.try_acquire(SLOW, &other));
            let token = s.cancel_token();
            let cancel = async {
                for drawn in [true, false] {
                    while arbiter.owner_of(FAST).is_some() != drawn {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                }
                token.cancel();
            };

            let (stopped, ()) = tokio::join!(within(s.autoconnect_active(&rrid)), cancel);

            assert!(stopped, "the load would report success");
        }

        #[tokio::test]
        async fn an_attach_takes_over_its_own_hosts_entry_only() {
            let (_dir, mut s, _buf) = slots_session(&[(SLOW, &healthy(SLOW))]);
            s.config.connect_timeout = 0;
            for host in [FAST, SLOW] {
                let conn = MockConnection::new(host).with_blocking_sftp_remove(Arc::default());
                let mut target =
                    Target::with_connection(host, TargetState::Enabled, Box::new(conn));
                target.lock("").await.expect("locked");
                let pool = false;
                let base = s.metadata().base();
                base.unattached.push(Unattached { target, pool });
            }

            let refused = s.add_named_hosts(vec![SLOW.to_owned()]).await;

            assert_eq!(refused, Vec::new());
            assert_eq!(s.metadata().base().unattached.names(), [FAST]);
        }

        #[tokio::test]
        async fn a_cancel_stops_the_inventory_download_of_the_backup_step() {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::any())
                .respond_with(
                    wiremock::ResponseTemplate::new(200).set_delay(Duration::from_secs(3600)),
                )
                .mount(&server)
                .await;
            let (dir, mut s, arbiter, owner, rrid) = pool_session(60, 0);
            let mut config = s.config.clone();
            config.refhosts_resolvers = "https".to_owned();
            config.refhosts_https_uri = format!("{}/refhosts.yml", server.uri());
            config.refhosts_path = dir.path().join("cache.yml");
            let candidates = [FAST.to_owned(), SLOW.to_owned()];
            wire_pool(&mut s, arbiter, &owner, &[("slot", &candidates)], &[FAST]);
            let token = s.cancel_token();
            let cancel = async {
                while server.received_requests().await.unwrap().is_empty() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                token.cancel();
            };

            let failures =
                std::collections::HashMap::from([(FAST.to_owned(), HostFailure::Unreachable)]);
            let primaries = std::collections::HashSet::from([FAST.to_owned()]);
            let injected = std::collections::HashMap::new();
            let backups = s.connect_pool_backups(
                &config,
                rrid,
                &candidates[..1],
                failures,
                None,
                &primaries,
                &injected,
                true,
                HostArbiter::try_acquire,
            );
            let ((_, unserved, _), ()) = tokio::join!(within(backups), cancel);

            let slot = Some("slot".to_owned());
            assert_eq!(unserved, vec![Unserved::Cancelled { slot }]);
        }

        #[tokio::test]
        async fn a_backup_host_attached_before_the_drop_keeps_its_product_drift() {
            let fast = product_host(FAST, "SLES", "15", "6", false);
            let slow = hanging(SLOW);
            let (_dir, mut s, _buf) = slots_session(&[(FAST, &fast), (SLOW, &slow)]);
            s.config.connect_timeout = 60;
            let (arbiter, owner) = arbitration(&s);
            let dead = closed_addrs(2);
            wire_pool(
                &mut s,
                arbiter,
                &owner,
                &[
                    ("a", &[dead[0].clone(), FAST.to_owned()]),
                    ("b", &[dead[1].clone(), SLOW.to_owned()]),
                ],
                &[&dead[0], &dead[1]],
            );
            let primaries = dead.iter().cloned().collect();

            let attach = s.connect_and_add_hosts(dead.clone(), &owner.1, &primaries);
            drop_once(attach, || arbiter.owner_of(SLOW).is_some()).await;

            assert_eq!(s.targets().names(), [FAST]);
            assert!(s.metadata().base().product_warnings.contains_key(FAST));
        }

        /// Someone else's claim is not a failure to report.
        #[tokio::test]
        async fn a_claim_taken_over_since_is_given_up_without_a_warning() {
            use crate::commands::testkit::log_capture;
            let (_dir, mut s, _buf) = slots_session(&[(FAST, &healthy(FAST))]);
            let conn = MockConnection::new(FAST);
            let mut target =
                Target::with_connection(FAST, TargetState::Enabled, Box::new(conn.clone()));
            assert!(target.pool_claim("mtui pool x").await.expect("claimed"));
            let foreign = "9999999999:otheruser:99:mtui pool SUSE:Maintenance:2:2 [bob]";
            let _ = conn.with_file(POOL_LOCK_PATH, foreign);
            let base = s.metadata().base();
            base.unattached.push(Unattached { target, pool: true });
            log_capture::start();

            s.add_named_hosts(Vec::new()).await;

            let logged: Vec<String> = log_capture::take()
                .into_iter()
                .filter_map(|e| e.message)
                .collect();
            assert!(s.metadata().base().unattached.names().is_empty());
            assert!(!logged.is_empty(), "fixture: nothing was captured");
            assert!(
                !logged.iter().any(|m| m.contains("unlock of the pool")),
                "{logged:?}"
            );
        }

        #[tokio::test]
        async fn a_cancelled_named_add_host_sorts_every_reason_into_one_list() {
            let (_dir, mut s, _buf) =
                slots_session(&[(FAST, &healthy(FAST)), (SLOW, &healthy(SLOW))]);
            let (arbiter, _) = arbitration(&s);
            let other: Owner = ("reg".to_owned(), "SUSE:Maintenance:2:2".to_owned());
            assert!(arbiter.try_acquire(SLOW, &other));
            s.cancel_token().cancel();

            let args = matches(&AddHost, &["-t", SLOW, "-t", FAST]);
            let err = within(AddHost.call(&mut s, &args)).await.unwrap_err();

            assert_eq!(
                err.to_string(),
                format!(
                    "cancelled: not attached: {FAST} (cancelled), \
                     {SLOW} (claimed by SUSE:Maintenance:2:2 in this mtui process, freed by \
                     remove_host or unload there)"
                )
            );
        }

        /// The new report takes the saved copy's lock while it loads, so the one
        /// it replaced must not reach for it once the autoconnect is cancelled.
        /// One blocking thread, so that the attempt's warning can be captured.
        #[test]
        #[serial_test::serial(global_arbiter, osc_config_env)]
        fn a_reload_cancelled_while_connecting_leaves_the_saved_copy_to_the_new_report() {
            use crate::commands::testkit::log_capture;

            let _oscrc = crate::commands::testkit::NoOscrc::set();
            let rrid = "SUSE:Maintenance:7:4";
            let host = "host-default-aarch64";
            let edit = |doc: &mut serde_json::Value| {
                doc["install"]["test_platforms"] = serde_json::json!([{
                    "base": {"class": "sles", "major": "15", "minor": "5"},
                    "archs": ["aarch64"],
                }]);
            };
            let test = async {
                let hosts = [(host.to_owned(), healthy(host))];
                let (mut first, _dirs, _servers) =
                    autoconnecting_load_with(rrid, edit, &hosts).await;
                let args = matches(&LoadTemplate, &["-a", rrid]);
                LoadTemplate.call(&mut first, &args).await.expect("loaded");
                let config = first.config.clone();
                let dir = config.template_dir.join(rrid);
                tear_down(&mut first).await;
                let base = first.metadata_mut().base_mut();
                base.mark_document_authored(&["/comment"]).expect("saved");
                drop(first);

                let mut s = Session::new(config, false);
                s.shuffle = no_shuffle;
                s.inject_mock_connection(host, healthy(host));
                LoadTemplate.call(&mut s, &args).await.expect("loaded");
                tear_down(&mut s).await;
                s.inject_mock_connection(host, hanging(host));
                let token = s.cancel_token();
                let cancel = async {
                    while mtui_hosts::get_arbiter().owner_of(host).is_none() {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                    token.cancel();
                };
                tokio::task::spawn_blocking(log_capture::start)
                    .await
                    .unwrap();

                let args = matches(&LoadTemplate, &["-a", rrid, "--restore-uncommitted"]);
                let (got, ()) = tokio::join!(within(LoadTemplate.call(&mut s, &args)), cancel);

                assert!(
                    matches!(&got, Err(CommandError::Cancelled(m)) if m.starts_with("loaded ")),
                    "{got:?}"
                );
                assert!(s.metadata().base().document_dirty, "not restored");
                assert!(
                    mtui_testreport::uncommitted::held_by_other(&dir),
                    "the loaded report lost the lock"
                );
                let logged: Vec<String> = tokio::task::spawn_blocking(log_capture::take)
                    .await
                    .unwrap()
                    .into_iter()
                    .filter_map(|e| e.message)
                    .collect();
                assert!(
                    !logged.iter().any(|m| m.contains("saved copy's lock")),
                    "{logged:?}"
                );
            };
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .max_blocking_threads(1)
                .thread_keep_alive(Duration::from_secs(600))
                .build()
                .unwrap()
                .block_on(test);
        }

        #[tokio::test]
        async fn a_cancel_stops_the_inventory_download_of_a_named_attach() {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::any())
                .respond_with(
                    wiremock::ResponseTemplate::new(200).set_delay(Duration::from_secs(3600)),
                )
                .mount(&server)
                .await;
            let fast = healthy(FAST);
            let (dir, mut s, _buf) = slots_session(&[(FAST, &fast)]);
            s.config.refhosts_resolvers = "https".to_owned();
            s.config.refhosts_https_uri = format!("{}/refhosts.yml", server.uri());
            s.config.refhosts_path = dir.path().join("cache.yml");
            let token = s.cancel_token();
            let cancel = async {
                while server.received_requests().await.unwrap().is_empty() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                token.cancel();
            };

            let add = s.add_named_hosts(vec![FAST.to_owned()]);
            let (refused, ()) = tokio::join!(within(add), cancel);

            assert_eq!(refused, vec![(FAST.to_owned(), HostFailure::Cancelled)]);
            assert!(fast.events().is_empty(), "dialled after the cancel");
        }

        #[tokio::test]
        async fn a_host_this_update_draws_again_is_still_its_own_to_release() {
            let (_dir, s, _fast) = dropped_after_claim().await;
            let (arbiter, owner) = arbitration(&s);
            assert!(arbiter.try_acquire(FAST, &owner));

            assert_eq!(s.metadata().base().take_unattached().len(), 1);
        }

        /// A cancel outranks a spent budget: no backup was tried because of it.
        #[tokio::test]
        async fn a_slot_left_by_a_cancel_is_not_called_out_of_budget() {
            let (_dir, mut s, arbiter, owner, rrid) = pool_session(0, 0);
            wire_pool(
                &mut s,
                arbiter,
                &owner,
                &[("slot", &[FAST.to_owned(), SLOW.to_owned()])],
                &[FAST],
            );
            s.cancel_token().cancel();
            let primaries = std::collections::HashSet::from([FAST.to_owned()]);

            let (unserved, _) = s
                .connect_and_add_hosts(vec![FAST.to_owned()], rrid, &primaries)
                .await;

            let slot = Some("slot".to_owned());
            assert_eq!(unserved, vec![Unserved::Cancelled { slot }]);
        }

        #[tokio::test]
        async fn a_teardown_leaves_a_claim_another_session_took_for_the_same_update() {
            let (_dir, mut s, fast) = dropped_after_claim().await;
            let (arbiter, (_, rrid)) = arbitration(&s);
            assert!(arbiter.try_acquire(FAST, &("other".to_owned(), rrid)));

            tear_down(&mut s).await;

            assert!(fast.file_contents(POOL_LOCK_PATH).is_some());
        }

        #[tokio::test]
        async fn a_teardown_releases_a_host_another_update_is_only_trying() {
            let (_dir, mut s, fast) = dropped_after_claim().await;
            let (arbiter, _) = arbitration(&s);
            let other = ("reg".to_owned(), "SUSE:Maintenance:2:2".to_owned());
            assert!(arbiter.try_acquire(FAST, &other));

            tear_down(&mut s).await;

            assert!(!holds_a_lock(&fast));
        }

        #[tokio::test]
        async fn the_locks_of_a_host_attached_since_are_not_released() {
            let (_dir, mut s, fast) = dropped_after_claim().await;
            s.targets_mut().add(Target::with_connection(
                FAST,
                TargetState::Enabled,
                Box::new(fast.clone()),
            ));

            s.add_named_hosts(Vec::new()).await;

            assert!(fast.file_contents(POOL_LOCK_PATH).is_some());
        }

        #[tokio::test]
        async fn a_cancelled_named_add_host_names_every_host_it_did_not_attach() {
            let (fast, slow) = (healthy(FAST), hanging(SLOW));
            let (_dir, mut s, _buf) = slots_session(&[(FAST, &fast), (SLOW, &slow)]);
            let fast = fast.with_cancel_on_command(AFTER_CLAIM, s.cancel_token());
            s.inject_mock_connection(FAST, fast);
            s.config.max_parallel = 1;

            let args = matches(&AddHost, &["-t", FAST, "-t", SLOW]);
            let err = within(AddHost.call(&mut s, &args)).await.unwrap_err();

            assert_eq!(
                err.to_string(),
                format!("cancelled: added {FAST}; not attached: {SLOW} (cancelled)")
            );
        }

        #[tokio::test]
        async fn a_cancel_while_waiting_for_a_busy_slot_is_noticed() {
            let (fast, slow) = (healthy(FAST), healthy(SLOW));
            let (_dir, mut s, buf) = slots_session(&[(FAST, &fast), (SLOW, &slow)]);
            s.config.lock_wait = 3600;
            let (arbiter, _) = arbitration(&s);
            let other: Owner = ("reg".to_owned(), "SUSE:Maintenance:2:2".to_owned());
            assert!(arbiter.try_acquire(SLOW, &other));
            let token = s.cancel_token();
            let cancel = async {
                while arbiter.owner_of(FAST).is_none() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                token.cancel();
            };

            let args = matches(&AddHost, &[]);
            let (got, ()) = tokio::join!(within(AddHost.call(&mut s, &args)), cancel);

            assert!(matches!(got, Err(CommandError::Cancelled(_))), "{got:?}");
            assert_eq!(arbiter.owner_of(FAST), None);
            assert!(buf.contents().contains("cancelled while picking hosts"));
            assert!(!buf.contents().contains("no reference hosts"));
        }

        /// The primary fails and its only sibling is busy: the backup wait must
        /// see the cancel too.
        #[tokio::test]
        async fn a_cancel_while_waiting_for_a_busy_sibling_is_noticed() {
            let (_dir, mut s, arbiter, owner, rrid) = pool_session(60, 3600);
            let primary = closed_addr();
            wire_pool(
                &mut s,
                arbiter,
                &owner,
                &[("slot", &[primary.clone(), SLOW.to_owned()])],
                &[&primary],
            );
            let other: Owner = ("reg".to_owned(), "SUSE:Maintenance:2:2".to_owned());
            assert!(arbiter.try_acquire(SLOW, &other));
            let token = s.cancel_token();
            let cancel = async {
                while arbiter.owner_of(&primary).is_some() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                token.cancel();
            };

            let primaries = std::collections::HashSet::from([primary.clone()]);
            let attach = s.connect_and_add_hosts(vec![primary.clone()], rrid, &primaries);
            let ((unserved, _), ()) = tokio::join!(within(attach), cancel);

            let slot = Some("slot".to_owned());
            assert_eq!(unserved, vec![Unserved::Cancelled { slot }]);
        }

        #[tokio::test]
        async fn a_cancelled_add_host_says_what_it_attached_and_keeps_only_that() {
            let (fast, slow) = (healthy(FAST), hanging(SLOW));
            let (_dir, mut s, buf) = slots_session(&[(FAST, &fast), (SLOW, &slow)]);
            let (arbiter, _) = arbitration(&s);
            let token = s.cancel_token();
            let cancel = async {
                while !holds_a_lock(&fast) {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                for _ in 0..200 {
                    tokio::task::yield_now().await;
                }
                token.cancel();
            };

            let args = matches(&AddHost, &[]);
            let (got, ()) = tokio::join!(within(AddHost.call(&mut s, &args)), cancel);

            let err = got.unwrap_err();
            assert!(
                matches!(&err, CommandError::Cancelled(m) if m.contains(&format!("added {FAST}"))),
                "{err:?}"
            );
            assert_eq!(s.targets().names(), [FAST]);
            assert_eq!(arbiter.owner_of(SLOW), None);
            let out = buf.contents();
            assert!(
                out.ends_with("unserved slot sles 15-5 aarch64: cancelled\n"),
                "{out}"
            );
            assert!(!out.contains("skipped"), "{out}");
        }

        #[tokio::test]
        async fn a_cancel_after_the_claim_releases_the_host() {
            let fast = healthy(FAST);
            let (_dir, mut s, _buf) = slots_session(&[(FAST, &fast)]);
            let fast =
                hanging_after_claim(FAST).with_cancel_on_command(AFTER_CLAIM, s.cancel_token());
            s.inject_mock_connection(FAST, fast.clone());

            let args = matches(&AddHost, &[]);
            let err = within(AddHost.call(&mut s, &args)).await.unwrap_err();

            assert_eq!(
                err.to_string(),
                "cancelled: no reference hosts resolved/connected; add_host again draws the \
                 slots still without a host"
            );
            assert!(s.targets().is_empty());
            assert!(
                fast.sftp_ops().iter().any(|op| matches!(
                    op,
                    mtui_hosts::MockSftpOp::Write { path, .. }
                        if path.as_path() == std::path::Path::new(POOL_LOCK_PATH)
                )),
                "fixture: the host was never claimed"
            );
            assert!(!holds_a_lock(&fast));
        }

        #[tokio::test]
        #[serial_test::serial(global_arbiter, osc_config_env)]
        async fn a_cancelled_load_keeps_the_template_and_says_its_hosts_are_missing() {
            let _no_oscrc = crate::commands::testkit::NoOscrc::set();
            let rrid = "SUSE:Maintenance:7:3";
            let edit = |doc: &mut serde_json::Value| {
                doc["install"]["test_platforms"] = serde_json::json!([{
                    "base": {"class": "sles", "major": "15", "minor": "5"},
                    "archs": ["aarch64"],
                }]);
            };
            let host = "host-default-aarch64";
            let slow = hanging(host);
            let (mut s, _dirs, _servers) =
                autoconnecting_load_with(rrid, edit, &[(host.to_owned(), slow)]).await;
            let token = s.cancel_token();
            let cancel = async {
                while mtui_hosts::get_arbiter().owner_of(host).is_none() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                token.cancel();
            };

            let args = matches(&LoadTemplate, &["-a", rrid]);
            let (got, ()) = tokio::join!(within(LoadTemplate.call(&mut s, &args)), cancel);

            let err = got.unwrap_err();
            assert!(
                matches!(&err, CommandError::Cancelled(m)
                    if m.contains(&format!("loaded {rrid}")) && m.contains("0 hosts connected")),
                "{err:?}"
            );
            assert!(s.templates.contains(rrid));
            assert_eq!(mtui_hosts::get_arbiter().owner_of(host), None);
        }
    }
}
