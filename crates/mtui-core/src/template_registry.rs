//! The collection of loaded templates plus an active pointer.
//!
//! [`TestReport`]s keyed by RRID (`report.id()`), each an individually lockable
//! [`ReportEntry`] a dispatch acquires via [`handle`](TemplateRegistry::handle).
//! The empty-session null-object fallback lives on [`Session`](crate::Session).
//! The stable per-instance [`id`](TemplateRegistry::id) is the owner-key seed
//! host arbitration keys on as `(registry.id, RRID)` (RFC §5.7); one registry
//! per REPL process, one per MCP session.
//!
//! ## Teardown
//!
//! Dropping a removed report closes every `Target`'s transport on `Drop`, but
//! cannot release its *async* ownership: the in-process arbiter claim, the
//! remote pool-claim lock (`/var/lock/mtui-pool.lock`) and the remote operation
//! lock (`/var/lock/mtui.lock`) all need an `await`, and a wedged host must not
//! hang removal. So [`remove`](TemplateRegistry::remove) and the same-RRID
//! replacement path in `add_or_replace` are **async** and run the same bounded
//! teardown as the REPL `quit` (release pool claims, then `targets.close(None)`
//! under a per-report budget) before the entry is dropped and active repointed.

use std::sync::Arc;
use std::time::Duration;

use indexmap::IndexMap;
use mtui_config::Config;
use mtui_hosts::get_arbiter;
use mtui_testreport::TestReport;
use tokio::sync::Mutex;

use crate::session::HOST_CLOSE_TIMEOUT;

/// A loaded report behind its own lock.
///
/// A dispatch takes the [`OwnedMutexGuard`](tokio::sync::OwnedMutexGuard) of
/// exactly the entry it acts on (via [`TemplateRegistry::handle`]), so per-call
/// active-report handling need not borrow the whole registry. While the MCP
/// monolithic session `Mutex` remains in place these entry locks are
/// uncontended.
pub type ReportEntry = Arc<Mutex<Box<dyn TestReport + Send + Sync>>>;

/// What a `list_templates` row could be read from a loaded entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TemplateRow {
    /// Connected-host count and workflow label.
    Read(usize, &'static str),
    /// Held by another dispatch, so neither could be read.
    Busy,
}

/// The per-report close budget: always [`HOST_CLOSE_TIMEOUT`] in production,
/// test-overridable so the wedged-host path need not wait the full budget.
#[cfg(not(test))]
fn remove_close_timeout() -> Duration {
    HOST_CLOSE_TIMEOUT
}
#[cfg(test)]
fn remove_close_timeout() -> Duration {
    tests::close_timeout_override()
}

/// Per-host teardown outcomes from removing (or replacing) a report.
///
/// Best-effort diagnostics to log; removal always completes regardless.
#[derive(Debug, Default)]
pub struct RemoveReport {
    /// Hosts whose pool-claim release had not finished when its budget expired.
    pub(crate) release_unfinished: Vec<String>,
    /// Hosts that failed to disconnect, as `(hostname, error)` pairs.
    pub(crate) failed: Vec<(String, String)>,
    /// Hosts still disconnecting when the close budget expired.
    pub(crate) stragglers: Vec<String>,
    /// What the session left on each closed host, read after the close.
    pub(crate) leftovers: std::collections::BTreeMap<String, mtui_hosts::HostLeftovers>,
}

/// Holds the loaded templates and tracks the active one.
pub struct TemplateRegistry {
    /// Loaded reports keyed by RRID, in insertion order (for fan-out order).
    /// Each entry is individually lockable — see [`ReportEntry`].
    entries: IndexMap<String, ReportEntry>,
    /// The active RRID, or `None` when nothing is loaded.
    active: Option<String>,
    /// Stable per-registry identity; the owner-key seed for host arbitration.
    id: String,
}

impl TemplateRegistry {
    /// Builds an empty registry.
    ///
    /// `config` is retained for future arbiter wiring; the null-object fallback
    /// lives on [`Session`](crate::Session), not here.
    #[must_use]
    pub fn new(_config: Config) -> Self {
        Self {
            entries: IndexMap::new(),
            active: None,
            id: uuid::Uuid::new_v4().simple().to_string(),
        }
    }

    /// Stable per-registry identity (the arbitration owner-key seed).
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Inserts (or replaces) `report` keyed by its RRID.
    ///
    /// The first template added becomes active; re-adding an existing RRID
    /// replaces the stored report but leaves the active pointer alone. An empty
    /// RRID is the failed-load sentinel
    /// ([`NullReport`](mtui_testreport::NullReport)), ignored so it never becomes
    /// a phantom entry that breaks fan-out.
    pub fn add(&mut self, mut report: Box<dyn TestReport + Send + Sync>) {
        let rrid = report.id();
        if rrid.is_empty() {
            return;
        }
        // With the arbiter and `(registry_id, RRID)` owner key both set,
        // autoconnect takes the pool-selection path (one host per slot) instead
        // of connecting every candidate.
        {
            let base = report.base_mut();
            base.arbiter = Some(get_arbiter());
            base.owner = Some((self.id.clone(), rrid.clone()));
        }
        let is_new = !self.entries.contains_key(&rrid);
        self.entries
            .insert(rrid.clone(), Arc::new(Mutex::new(report)));
        if is_new && self.active.is_none() {
            self.active = Some(rrid);
        }
    }

    /// Inserts `report`, first tearing down any report already loaded under the
    /// same RRID.
    ///
    /// Re-adding an existing RRID must release the *old* report's async
    /// ownership (arbiter claim + remote pool/operation locks) and close its
    /// hosts before the new report is stored, or the replaced report leaks both.
    /// A brand-new RRID is a plain [`add`](Self::add) with no teardown; the
    /// empty-RRID null sentinel is ignored the same way. Returns the old
    /// report's per-host teardown failures (empty for a new insert) to log
    /// best-effort.
    pub(crate) async fn add_or_replace(
        &mut self,
        report: Box<dyn TestReport + Send + Sync>,
    ) -> RemoveReport {
        let rrid = report.id();
        if rrid.is_empty() {
            return RemoveReport::default();
        }
        // Release the previous occupant's claims/locks/connections before the
        // insert below drops it.
        let removed = if self.entries.contains_key(&rrid) {
            self.teardown(&rrid).await
        } else {
            RemoveReport::default()
        };
        self.add(report);
        removed
    }

    /// Releases `rrid`'s async ownership, closes its hosts, then drops it.
    ///
    /// The bounded teardown the REPL `quit` runs, applied to one removed report:
    /// [`release_pool_claims`](mtui_testreport::TestReport::release_pool_claims)
    /// (arbiter ownership + remote pool-claim lock) then
    /// [`HostsGroup::close`](mtui_hosts::HostsGroup)`(None)` (per-host operation
    /// lock + graceful disconnect), each under `remove_close_timeout`; the close
    /// retries a hung release, so a removal can take twice the budget. Only once
    /// that returns is the entry dropped and, if active, the pointer repointed to
    /// the next remaining entry — so a reader never observes a half-torn-down
    /// active report. A no-op if `rrid` is absent. Returns the hosts whose
    /// release did not finish, per-host teardown failures and straggler names for
    /// best-effort logging.
    pub async fn remove(&mut self, rrid: &str) -> RemoveReport {
        if !self.entries.contains_key(rrid) {
            return RemoveReport::default();
        }
        self.teardown(rrid).await
    }

    /// Shared teardown body for [`remove`](Self::remove) and
    /// [`add_or_replace`](Self::add_or_replace). Assumes `rrid` is loaded.
    async fn teardown(&mut self, rrid: &str) -> RemoveReport {
        let mut result = RemoveReport::default();
        let timeout = remove_close_timeout();
        if let Some(entry) = self.entries.get(rrid).cloned() {
            let mut report = entry.lock().await;
            // Before disconnecting; a no-op without pooling.
            result.release_unfinished = report.release_pool_claims_within(timeout).await;
            let secs = timeout.as_secs();
            for host in &result.release_unfinished {
                tracing::warn!("pool-claim release on {host} unfinished after {secs} seconds");
            }
            // Snapshot hostnames so a straggler (the whole close exceeding the
            // budget) can still be named per host.
            let hosts = report.base_mut().targets.names();
            let close = report.base_mut().targets.close(None);
            match tokio::time::timeout(timeout, close).await {
                Ok(outcomes) => {
                    for (host, outcome) in outcomes {
                        if let Err(e) = outcome {
                            result.failed.push((host, e.to_string()));
                        }
                    }
                }
                Err(_) => result.stragglers = hosts,
            }
            result.leftovers = report.base().targets.leftovers();
        }
        // Ownership released: now drop the entry and repoint active.
        self.entries.shift_remove(rrid);
        if self.active.as_deref() == Some(rrid) {
            self.active = self.entries.keys().next().cloned();
        }
        result
    }

    /// Returns a cloned handle (lockable [`ReportEntry`]) for `rrid`, or `None`
    /// if absent.
    ///
    /// The caller `.lock()`s it to read/mutate the report: how a dispatch (via
    /// [`Session`](crate::Session)) acquires exactly the entry it acts on
    /// without borrowing the whole registry.
    #[must_use]
    pub fn handle(&self, rrid: &str) -> Option<ReportEntry> {
        self.entries.get(rrid).map(Arc::clone)
    }

    /// The cloned handle for the active report, or `None` when nothing is loaded.
    #[must_use]
    pub fn active_handle(&self) -> Option<ReportEntry> {
        self.active.as_deref().and_then(|rrid| self.handle(rrid))
    }

    /// Whether the report loaded under `rrid` has no connected hosts, or `None`
    /// when the entry is held elsewhere so its host set cannot be read.
    ///
    /// `Some(true)` when `rrid` is absent: nothing to act on, so the fan-out
    /// skips it. The contended case must NOT collapse into that — reading a
    /// merely-unlockable entry as hostless skipped the template with a "no
    /// connected hosts" warning and exit 0, which is #524's symptom reached
    /// before the dispatcher gets to refuse.
    #[must_use]
    pub(crate) fn is_hostless(&self, rrid: &str) -> Option<bool> {
        match self.entries.get(rrid) {
            Some(entry) => entry
                .try_lock()
                .ok()
                .map(|report| report.base().targets.is_empty()),
            None => Some(true),
        }
    }

    /// Whether the report loaded under `rrid` holds document edits no `commit`
    /// has uploaded, or `None` when the entry is held elsewhere so the flag
    /// cannot be read.
    ///
    /// `Some(false)` when `rrid` is absent: there is nothing to lose. A
    /// contended entry must not read as clean, or a guard built on this would
    /// let a reload race past unsaved work.
    #[must_use]
    pub(crate) fn document_dirty(&self, rrid: &str) -> Option<bool> {
        match self.entries.get(rrid) {
            Some(entry) => entry
                .try_lock()
                .ok()
                .map(|report| report.base().document_dirty),
            None => Some(false),
        }
    }

    /// Whether none of `named` belong to `rrid`'s host group, or `None` when
    /// the entry is held elsewhere so its host set cannot be read.
    ///
    /// Same contention contract as [`is_hostless`](Self::is_hostless): a
    /// contended entry must not read as "does not own the host" and be
    /// skipped, or a `-t`-scoped fan-out would silently skip a template racing
    /// a different dispatch instead of refusing it (#524's shape, applied to
    /// this second skip path).
    #[must_use]
    pub(crate) fn owns_none_of(&self, rrid: &str, named: &[String]) -> Option<bool> {
        match self.entries.get(rrid) {
            Some(entry) => entry
                .try_lock()
                .ok()
                .map(|report| !named.iter().any(|h| report.base().targets.contains(h))),
            None => Some(true),
        }
    }

    /// Reads the connected-host count and workflow label for `rrid`, or `None`
    /// if absent (for `list_templates`). Locks the entry.
    ///
    /// A held entry is [`TemplateRow::Busy`], never `None`: collapsing it into
    /// absent dropped the template from the listing altogether, telling the
    /// operator it is not loaded. Same shape as [`is_hostless`](Self::is_hostless)
    /// above, and reachable without a leak — `list_templates` runs concurrently
    /// with a different-RRID dispatch by design.
    #[must_use]
    pub(crate) fn template_row(&self, rrid: &str) -> Option<TemplateRow> {
        let entry = self.entries.get(rrid)?;
        Some(match entry.try_lock() {
            Ok(report) => {
                TemplateRow::Read(report.base().targets.len(), report.base().workflow.as_str())
            }
            Err(_) => TemplateRow::Busy,
        })
    }

    /// The active RRID, or `None` when nothing is loaded.
    #[must_use]
    pub fn active_rrid(&self) -> Option<&str> {
        self.active.as_deref()
    }

    /// Makes `rrid` the active template. Returns `false` if `rrid` is not
    /// loaded.
    pub fn set_active(&mut self, rrid: &str) -> bool {
        if self.entries.contains_key(rrid) {
            self.active = Some(rrid.to_owned());
            true
        } else {
            false
        }
    }

    /// Clears the active pointer (the empty-session state).
    pub(crate) fn set_active_none(&mut self) {
        self.active = None;
    }

    /// Every loaded RRID in insertion order (for completion).
    #[must_use]
    pub fn rrids(&self) -> Vec<String> {
        self.entries.keys().cloned().collect()
    }

    /// Whether at least one (non-null) template is loaded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Number of loaded templates.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Membership test by RRID.
    #[must_use]
    pub fn contains(&self, rrid: &str) -> bool {
        self.entries.contains_key(rrid)
    }

    /// Builds a cheap per-call view of this registry that **shares** the same
    /// per-entry report locks.
    ///
    /// The structure (entry map + active pointer) is cloned, but each entry is
    /// an `Arc<Mutex<..>>`, so both registries point at the *same* lockable
    /// report: a per-RRID command acting through a snapshot mutates content the
    /// canonical registry sees. Used by
    /// [`Session::fork_for_call`](crate::Session::fork_for_call) to let a
    /// headless MCP dispatch run without a session-wide lock, different-RRID
    /// calls taking distinct entry locks. The stable [`id`](Self::id) is
    /// preserved so a snapshot keeps the same arbitration owner-key seed.
    #[must_use]
    pub(crate) fn snapshot(&self) -> Self {
        Self {
            entries: self
                .entries
                .iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect(),
            active: self.active.clone(),
            id: self.id.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use mtui_hosts::{MockConnection, Owner, Target};
    use mtui_types::enums::TargetState;
    use mtui_types::hostlog::CommandLog;

    use super::*;
    use crate::commands::testkit::{fake_report, fake_report_from_base};

    /// Test-only override for [`remove_close_timeout`], in milliseconds;
    /// `u64::MAX` means the production [`HOST_CLOSE_TIMEOUT`]. Serialised by
    /// [`CLOSE_TIMEOUT_LOCK`] so a shrunk budget never leaks into a concurrent
    /// test (the whole suite shares one process).
    static CLOSE_TIMEOUT_MS: AtomicU64 = AtomicU64::new(u64::MAX);
    static CLOSE_TIMEOUT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    pub(super) fn close_timeout_override() -> Duration {
        match CLOSE_TIMEOUT_MS.load(Ordering::SeqCst) {
            u64::MAX => HOST_CLOSE_TIMEOUT,
            ms => Duration::from_millis(ms),
        }
    }

    fn registry() -> TemplateRegistry {
        TemplateRegistry::new(Config::default())
    }

    /// Builds a target whose mock connection is scripted with `build`.
    fn target_with(host: &str, build: impl FnOnce(MockConnection) -> MockConnection) -> Target {
        let conn = build(MockConnection::new(host));
        Target::with_connection(host, TargetState::Enabled, Box::new(conn))
    }

    fn healthy(host: &str) -> Target {
        target_with(host, |c| {
            c.with_default(CommandLog::new("", "ok", "", 0, 0))
        })
    }

    #[tokio::test]
    async fn remove_absent_is_a_noop() {
        let mut reg = registry();
        let removed = reg.remove("SUSE:Maintenance:9:9").await;
        assert!(removed.failed.is_empty());
        assert!(removed.stragglers.is_empty());
        assert!(reg.is_empty());
    }

    #[tokio::test]
    async fn remove_drops_entry_and_repoints_active() {
        let mut reg = registry();
        reg.add(fake_report("SUSE:Maintenance:1:1", &["h1"], "ok"));
        reg.add(fake_report("SUSE:Maintenance:2:2", &["h2"], "ok"));
        assert_eq!(reg.active_rrid(), Some("SUSE:Maintenance:1:1"));

        // Removing the active template promotes the survivor.
        let removed = reg.remove("SUSE:Maintenance:1:1").await;
        assert!(removed.failed.is_empty());
        assert!(!reg.contains("SUSE:Maintenance:1:1"));
        assert_eq!(reg.active_rrid(), Some("SUSE:Maintenance:2:2"));

        // Removing the last empties the registry and clears active.
        reg.remove("SUSE:Maintenance:2:2").await;
        assert!(reg.is_empty());
        assert_eq!(reg.active_rrid(), None);
    }

    /// Claims `hosts` through the process-global arbiter under the owner key
    /// `add` assigned (`(registry.id, rrid)`) and records them as the report's
    /// pool claims, returning the owner so callers can assert release. Callers
    /// must pass hostnames unique per test: the arbiter is shared across the
    /// consolidated test binary.
    fn claim_hosts(reg: &mut TemplateRegistry, rrid: &str, hosts: &[&str]) -> Owner {
        let owner: Owner = (reg.id().to_owned(), rrid.to_owned());
        let arbiter = mtui_hosts::get_arbiter();
        let entry = reg.handle(rrid).expect("report loaded");
        let mut report = entry.try_lock().expect("entry uncontended in test");
        for h in hosts {
            assert!(arbiter.try_acquire(h, &owner), "host {h} claimable");
            report.base_mut().pool_claims.insert((*h).to_owned());
        }
        owner
    }

    #[tokio::test]
    async fn remove_releases_arbiter_ownership_and_pool_claims() {
        let mut reg = registry();
        reg.add(fake_report("SUSE:Maintenance:1:1", &["h1", "h2"], "ok"));
        claim_hosts(
            &mut reg,
            "SUSE:Maintenance:1:1",
            &["arb-remove-h1", "arb-remove-h2"],
        );
        let arbiter = mtui_hosts::get_arbiter();

        reg.remove("SUSE:Maintenance:1:1").await;

        assert!(arbiter.owner_of("arb-remove-h1").is_none());
        assert!(arbiter.owner_of("arb-remove-h2").is_none());
        assert!(!reg.contains("SUSE:Maintenance:1:1"));
    }

    #[tokio::test]
    async fn remove_names_host_that_fails_to_disconnect_but_still_removes() {
        let mut reg = registry();
        let mut base = mtui_testreport::TestReportBase::new(Config::default());
        base.rrid = "SUSE:Maintenance:1:1".parse().ok();
        base.targets = mtui_hosts::HostsGroup::new(
            vec![
                healthy("good"),
                target_with("bad", MockConnection::with_failing_close),
            ],
            false,
        );
        reg.add(fake_report_from_base(base));

        let removed = reg.remove("SUSE:Maintenance:1:1").await;
        assert!(!reg.contains("SUSE:Maintenance:1:1"), "removal completes");
        assert_eq!(removed.failed.len(), 1, "the failing host is named");
        assert_eq!(removed.failed[0].0, "bad");
        assert!(removed.stragglers.is_empty());
    }

    #[tokio::test]
    async fn remove_returns_promptly_when_a_host_straggles() {
        let _guard = CLOSE_TIMEOUT_LOCK.lock().await;
        CLOSE_TIMEOUT_MS.store(50, Ordering::SeqCst);

        let gate = std::sync::Arc::new(tokio::sync::Notify::new());
        let mut base = mtui_testreport::TestReportBase::new(Config::default());
        base.rrid = "SUSE:Maintenance:1:1".parse().ok();
        base.targets = mtui_hosts::HostsGroup::new(
            vec![target_with("wedged", {
                let gate = std::sync::Arc::clone(&gate);
                move |c| c.with_blocking_close(gate)
            })],
            false,
        );
        let mut reg = registry();
        reg.add(fake_report_from_base(base));

        let start = std::time::Instant::now();
        let removed =
            tokio::time::timeout(Duration::from_secs(5), reg.remove("SUSE:Maintenance:1:1"))
                .await
                .expect("remove must return despite the wedged host");
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(!reg.contains("SUSE:Maintenance:1:1"), "removal completes");
        assert_eq!(removed.stragglers, vec!["wedged".to_owned()]);

        gate.notify_waiters();
        CLOSE_TIMEOUT_MS.store(u64::MAX, Ordering::SeqCst);
    }

    #[tokio::test]
    async fn remove_bounds_a_pool_claim_release_that_hangs() {
        let _guard = CLOSE_TIMEOUT_LOCK.lock().await;
        CLOSE_TIMEOUT_MS.store(500, Ordering::SeqCst);

        let rrid = "SUSE:Maintenance:1:1";
        let me = Config::default().session_user;
        let claim = format!("1700000000:{me}:1:mtui pool {rrid} [{rrid}]");
        // A delay under the budget, so a zero budget leaves this release unfinished.
        let good = MockConnection::new("good")
            .with_file(mtui_hosts::POOL_LOCK_PATH, claim)
            .with_sftp_session_delay(Duration::from_millis(50));
        let mut good_target =
            Target::with_connection("good", TargetState::Enabled, Box::new(good.clone()));
        good_target.set_rrid(rrid);
        let mut base = mtui_testreport::TestReportBase::new(Config::default());
        base.rrid = rrid.parse().ok();
        base.targets = mtui_hosts::HostsGroup::new(
            vec![
                target_with("hung", |c| {
                    c.with_sftp_session_delay(Duration::from_secs(3600))
                }),
                good_target,
            ],
            false,
        );
        base.pool_claims.insert("hung".to_owned());
        base.pool_claims.insert("good".to_owned());
        let mut reg = registry();
        reg.add(fake_report_from_base(base));

        // Catches a release with no budget of its own: remove then never returns.
        let removed =
            tokio::time::timeout(Duration::from_secs(5), reg.remove("SUSE:Maintenance:1:1"))
                .await
                .expect("remove must return despite the hung release");
        assert!(!reg.contains("SUSE:Maintenance:1:1"), "removal completes");
        // Catches a zero budget: the healthy release is then named unfinished too.
        assert_eq!(removed.release_unfinished, vec!["hung".to_owned()]);
        assert!(good.is_closed(), "good: still closed");
        CLOSE_TIMEOUT_MS.store(u64::MAX, Ordering::SeqCst);
    }

    #[tokio::test]
    async fn add_or_replace_tears_down_old_report_first() {
        let mut reg = registry();
        reg.add(fake_report("SUSE:Maintenance:1:1", &["h1", "h2"], "ok"));
        claim_hosts(
            &mut reg,
            "SUSE:Maintenance:1:1",
            &["arb-replace-h1", "arb-replace-h2"],
        );
        let arbiter = mtui_hosts::get_arbiter();

        // Re-loading the same RRID releases the old claims before storing.
        let removed = reg
            .add_or_replace(fake_report("SUSE:Maintenance:1:1", &["h3"], "ok"))
            .await;
        assert!(removed.failed.is_empty());
        assert!(
            arbiter.owner_of("arb-replace-h1").is_none(),
            "old claims released"
        );
        assert!(arbiter.owner_of("arb-replace-h2").is_none());
        assert_eq!(reg.len(), 1);
        assert_eq!(reg.active_rrid(), Some("SUSE:Maintenance:1:1"));
    }

    #[tokio::test]
    async fn add_or_replace_new_rrid_is_a_plain_insert() {
        let mut reg = registry();
        let removed = reg
            .add_or_replace(fake_report("SUSE:Maintenance:1:1", &["h1"], "ok"))
            .await;
        assert!(removed.failed.is_empty());
        assert!(removed.stragglers.is_empty());
        assert!(reg.contains("SUSE:Maintenance:1:1"));
    }

    fn dirty_report(rrid: &str) -> Box<dyn mtui_testreport::TestReport + Send + Sync> {
        let mut base = mtui_testreport::TestReportBase::new(Config::default());
        base.rrid = rrid.parse().ok();
        base.document_dirty = true;
        fake_report_from_base(base)
    }

    #[test]
    fn document_dirty_is_false_for_an_absent_entry() {
        assert_eq!(
            registry().document_dirty("SUSE:Maintenance:1:1"),
            Some(false)
        );
    }

    #[test]
    fn document_dirty_reads_the_flag() {
        let mut reg = registry();
        reg.add(fake_report("SUSE:Maintenance:1:1", &["h1"], "ok"));
        reg.add(dirty_report("SUSE:Maintenance:2:2"));

        assert_eq!(reg.document_dirty("SUSE:Maintenance:1:1"), Some(false));
        assert_eq!(reg.document_dirty("SUSE:Maintenance:2:2"), Some(true));
    }

    #[tokio::test]
    async fn document_dirty_is_none_while_the_entry_is_held() {
        let mut reg = registry();
        reg.add(dirty_report("SUSE:Maintenance:2:2"));
        let handle = reg.handle("SUSE:Maintenance:2:2").expect("entry");
        let _held = handle.lock().await;

        assert_eq!(reg.document_dirty("SUSE:Maintenance:2:2"), None);
    }

    #[tokio::test]
    async fn add_or_replace_ignores_null_sentinel() {
        let mut reg = registry();
        let removed = reg.add_or_replace(fake_report("", &["h1"], "ok")).await;
        assert!(removed.failed.is_empty());
        assert!(reg.is_empty());
    }

    /// `snapshot` clones the registry structure while *sharing* each entry's
    /// `Arc<Mutex<..>>` (same report lock) and preserving the stable id + active
    /// pointer — so a per-call fork acts on the same reports.
    #[test]
    fn snapshot_shares_entries_and_preserves_id_and_active() {
        let mut reg = registry();
        reg.add(fake_report("SUSE:Maintenance:1:1", &["h1"], "ok"));
        reg.add(fake_report("SUSE:Maintenance:2:2", &["h2"], "ok"));
        reg.set_active("SUSE:Maintenance:2:2");

        let snap = reg.snapshot();
        assert_eq!(snap.id(), reg.id(), "stable id preserved");
        assert_eq!(snap.active_rrid(), Some("SUSE:Maintenance:2:2"));
        assert_eq!(snap.rrids(), reg.rrids());
        // The entry handles are the *same* Arc (shared report lock).
        let a = reg.handle("SUSE:Maintenance:1:1").expect("orig entry");
        let b = snap.handle("SUSE:Maintenance:1:1").expect("snap entry");
        assert!(Arc::ptr_eq(&a, &b), "snapshot shares the entry Arc");
    }
}
