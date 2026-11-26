//! [`HostsGroup`] — a composite over many [`Target`]s.
//!
//! ## Scope
//!
//! This module owns the **container + fan-out** surface and the
//! **operation-lock + reboot lifecycle**:
//!
//! * construction and [`select`](HostsGroup::select)ion of a host subset (plus
//!   the non-consuming [`select_split`](HostsGroup::select_split) +
//!   [`merge`](HostsGroup::merge) pair that lets a `-t` subset operation preserve
//!   the unselected hosts over a shared-reference set of hosts),
//! * [`names`](HostsGroup::names) / iteration,
//! * command fan-out via [`run`](HostsGroup::run) (delegating to
//!   `super::actions::RunCommand`),
//! * SFTP fan-out ([`sftp_put`](HostsGroup::sftp_put) /
//!   [`sftp_get`](HostsGroup::sftp_get) / `sftp_remove`),
//! * the operation-lock fan-out ([`lock`](HostsGroup::lock) /
//!   [`unlock`](HostsGroup::unlock) / [`update_lock`](HostsGroup::update_lock)),
//!   over the per-[`Target`] [`TargetLock`](super::TargetLock),
//! * the reboot/reconnect lifecycle ([`reboot`](HostsGroup::reboot) with boot-id
//!   verification and optional relock, plus the transactional-only `_reboot`
//!   path driven through the [`OperationGroup`] seam).
//!
//! The responsibilities that reach into higher crates are routed
//! through object-safe seams so `mtui-hosts` never depends on `mtui-testreport`:
//! the `perform_*` update workflow runs via the injected
//! [`PlanProvider`] behind [`HostsGroup`]'s `impl OperationGroup`, and the repo
//! change fan-out ([`fanout_set_repo`](HostsGroup::fanout_set_repo)) drives the
//! object-safe [`SetRepo`] hook whose report impls live in `mtui-testreport`.
//! The pool-claim lock
//! ([`pool_unlock_collecting`](HostsGroup::pool_unlock_collecting)),
//! `query_versions` / system-product parsing, and lock reporting
//! ([`report_locks`](HostsGroup::report_locks)) are all bound here.
//!
//! The internal map is a [`BTreeMap`] so `names()` / iteration are
//! deterministically ordered by hostname — order-sensitive operations always
//! iterate in sorted order, without an insertion-order dependency.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::connection::SftpRead;
use crate::error::{HostError, LockRefusal, Result};

use mtui_types::package::VersionCheck;
use mtui_types::system::System;

use super::actions::{self, Command, RunCommand};
use super::operation::{
    HostCommandMap, HostPlan, OperationGroup, PlanProvider, RebootFailure, RebootFailureCause,
};
use super::repo_manager::{RepoOp, SetRepo};
use super::{LockOwner, LockRow, OpLockHolders, Target};

/// The per-host result of a group [`lock`](HostsGroup::lock) /
/// [`unlock`](HostsGroup::unlock) fan-out.
///
/// The lock fan-out stays best-effort (one contended host never aborts the
/// batch), but a command now needs to tell a **benign** outcome apart from a
/// **real** failure so it does not report contention as an error. This mirrors
/// the map-returning style of [`close`](HostsGroup::close): each host's outcome
/// is collected keyed by hostname.
///
/// * [`Acquired`](LockOutcome::Acquired) / [`Released`](LockOutcome::Released) —
///   the operation succeeded (or was a no-op: an unconnected host has no lock to
///   act on, treated as success so it is never reported as a failure).
/// * [`Contended`](LockOutcome::Contended) — benign: the lock is held by another
///   owner ([`HostError::TargetLocked`]); the fan-out skipped it. A caller
///   should **not** count this as a
///   failure.
/// * [`Failed`](LockOutcome::Failed) — a real transport/SFTP error acquiring or
///   releasing the lock, or an invalid lock file
///   ([`HostError::InvalidLockFile`]); the caller may name the host.
/// * [`Skipped`](LockOutcome::Skipped) — nothing was attempted on the wire (an
///   unconnected host has no built lock to act on); the reason is
///   display-ready. Distinct from `Acquired`/`Released`'s own "nothing to do"
///   no-op: those mean the verb ran and found no work, this means the verb
///   never ran at all, so a caller must not report it as success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockOutcome {
    /// The operation lock was acquired (or was already ours / a no-op).
    Acquired,
    /// The operation lock was released (or there was nothing to release).
    Released,
    /// The lock is held by another owner — benign contention, not a failure.
    /// Carries the owner from the load the failure already did, so the report
    /// can name them without a further round-trip (#521).
    Contended(LockOwner),
    /// A real transport/SFTP error occurred; the string is the reason.
    Failed(String),
    /// Nothing was attempted on the wire — the string is a display-ready
    /// reason (e.g. `"not connected"`).
    Skipped(String),
}

/// Which `/var/lock` hold a reboot wiped and could not re-take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LostHoldKind {
    /// The operation/zypper lock (`/var/lock/mtui.lock`).
    OperationLock,
    /// The pool-claim lock (`/var/lock/mtui-pool.lock`).
    PoolClaim,
}

impl LostHoldKind {
    /// The operator-facing noun for [`LostHold::describe`].
    #[must_use]
    fn as_str(self) -> &'static str {
        match self {
            Self::OperationLock => "operation lock",
            Self::PoolClaim => "pool claim",
        }
    }
}

/// Whether the reboot proved the hold gone or only failed to re-take it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LostHoldProof {
    /// Another owner claimed the hold in the gap. The hold is gone.
    Proven,
    /// The re-take failed with a transport error — or found a corrupt line,
    /// which reads the same way: dropping the record would make a later
    /// plain `unlock` skip the host and strand the corrupt file, while the
    /// kept record surfaces it on the next release attempt. No wipe is
    /// proven, so no wipe is claimed and the record is kept.
    Unproven,
}

/// A hold this session recorded before a reboot that could not be re-taken
/// afterwards: another owner claimed the host in the gap, or the re-take
/// failed and the host may be unlocked.
///
/// The reboot outcome stays `Ok` — the host did reboot — but the hold is
/// reported through the display/diagnostics layer rather than failing the
/// run. A proven loss (a line another owner holds) drops its in-memory
/// record, so a later plain `unlock` stops claiming it; an unproven one (a
/// transport error, or a corrupt line that is not ours) keeps the record,
/// since the hold may still be ours — and a corrupt file must stay visible
/// to the next release attempt rather than skipped over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LostHold {
    /// The host the hold was lost on.
    pub host: String,
    /// Which hold was lost.
    pub kind: LostHoldKind,
    /// The comment the lost hold carried.
    pub comment: String,
    /// Why the hold is reported: the other owner's lock line for a proven
    /// loss; `{error}; the host may be unlocked` for an unproven one (a
    /// transport error, or the invalid-file message for a corrupt line).
    pub reason: String,
    /// Whether the loss is proven or not; a proven loss drops its record.
    pub proof: LostHoldProof,
}

impl LostHold {
    /// The operator-facing one-liner, naming the host, the hold and why the
    /// re-take did not restore it.
    ///
    /// A proven loss reads "reboot cleared …": the reboot wiped `/var/lock`
    /// and the hold is gone. An unproven one reads "re-take … failed": the
    /// host was reachable but its lock line could not be read, so no wipe
    /// is claimed.
    #[must_use]
    pub fn describe(&self) -> String {
        if self.proof == LostHoldProof::Unproven {
            if self.comment.is_empty() && self.kind == LostHoldKind::OperationLock {
                return format!(
                    "{}: re-take of the operation lock failed; {}",
                    self.host, self.reason
                );
            }
            return format!(
                "{}: re-take of the {} ({}) failed; {}",
                self.host,
                self.kind.as_str(),
                self.comment,
                self.reason
            );
        }
        if self.comment.is_empty() && self.kind == LostHoldKind::OperationLock {
            return format!(
                "{}: reboot cleared the operation lock; {}",
                self.host, self.reason
            );
        }
        format!(
            "{}: reboot cleared the {} ({}); {}",
            self.host,
            self.kind.as_str(),
            self.comment,
            self.reason
        )
    }
}

/// Records one hold the reboot wiped that could not be re-taken: builds the
/// [`LostHold`], warns once, and pushes onto `lost`. A proven loss also
/// drops the target's in-memory record, so a later plain `unlock` stops
/// claiming it.
fn record_hold_loss(
    target: &mut Target,
    lost: &std::sync::Mutex<Vec<LostHold>>,
    kind: LostHoldKind,
    comment: String,
    reason: String,
    proof: LostHoldProof,
) {
    let loss = LostHold {
        host: target.hostname().to_owned(),
        kind,
        comment,
        reason,
        proof,
    };
    if proof == LostHoldProof::Proven {
        tracing::warn!(loss = %loss.describe(), "hold lost across the reboot");
        match kind {
            LostHoldKind::OperationLock => target.forget_operation_hold(),
            LostHoldKind::PoolClaim => target.forget_pool_hold(),
        }
    } else {
        tracing::warn!(loss = %loss.describe(), "hold may be lost across the reboot");
    }
    lost.lock().unwrap().push(loss);
}

/// What a reboot fan-out took with it: the per-host outcomes plus the holds
/// the reboot wiped that could not be re-taken.
#[derive(Debug, Default)]
pub struct RebootReport {
    /// Each rebooted host's outcome, keyed by hostname.
    pub outcomes: BTreeMap<String, Result<()>>,
    /// One entry per hold the reboot wiped that could not be re-taken: a
    /// hold another owner claimed in the gap (its record dropped), or a
    /// re-take that failed with a transport error or found a corrupt line
    /// (its record kept).
    pub lost_holds: Vec<LostHold>,
}

impl RebootReport {
    /// The per-host failures, in [`RebootFailure`] form for the update
    /// workflow's rollback routing. A host whose outcome is `Ok` — including
    /// one that lost a hold — contributes nothing.
    #[must_use]
    pub fn failures(&self) -> Vec<RebootFailure> {
        self.outcomes
            .iter()
            .filter_map(|(host, outcome)| {
                let e = outcome.as_ref().err()?;
                Some(RebootFailure {
                    host: host.clone(),
                    cause: reboot_failure_cause(e),
                    reason: e.to_string(),
                })
            })
            .collect()
    }
}

/// The `/var/lock` holds one host recorded before a reboot, keyed by
/// hostname for the post-reboot re-apply.
#[derive(Debug, Default, Clone)]
struct HeldHolds {
    /// The operation-lock comment this session stamped, if it holds one.
    op: Option<String>,
    /// The pool-claim comment this session stamped, if it holds one.
    pool: Option<String>,
}

/// A composite over a group of [`Target`]s, keyed by hostname.
///
/// All hosts in a group are expected to be enabled; the lifetime of the object
/// should match the execution of a single user command. See the
/// module docs for the seam layout that keeps `mtui-hosts` acyclic.
pub struct HostsGroup {
    data: BTreeMap<String, Target>,
    /// Whether the surrounding session is interactive. Threaded through to the
    /// fan-out helpers as the spinner/prompt seam; see
    /// [`actions`].
    is_repl: bool,
    /// The injected update-workflow doer/check resolver, or `None` until the
    /// install/uninstall flow injects one.
    ///
    /// Held as `mtui-hosts`' own [`PlanProvider`] (not the `mtui-testreport`
    /// registry directly) so the crate graph stays acyclic; `mtui-testreport`'s
    /// `WorkflowRegistry` is the concrete adapter, injected via
    /// [`set_plan_provider`](Self::set_plan_provider). When absent,
    /// [`OperationGroup::plans`] returns [`HostError::NoPlanProvider`] — the
    /// update workflow is unwired.
    plan_provider: Option<Arc<dyn PlanProvider>>,
    /// The session-level serialised [`Prompter`](crate::Prompter), or `None`
    /// under headless callers (`mtui-mcp`).
    ///
    /// Pushed down from the composition root (`mtui-core::Session`) via
    /// [`set_prompter`](Self::set_prompter): it installs the derived
    /// command-timeout prompt on every member [`Target`] via
    /// [`Target::set_timeout_prompt`]. `None` keeps a command timeout an
    /// immediate abort (`prompter=None`).
    prompter: Option<crate::Prompter>,
    /// Maximum hosts to fan out to concurrently in the parallel batch. Pushed
    /// down from the composition root (`mtui-core::Session`) via
    /// [`set_max_parallel`](Self::set_max_parallel) from `[connection]
    /// max_parallel`. `0` (the default before wiring) means "unconfigured" and
    /// the fan-out primitive applies its own conservative default.
    max_parallel: usize,
    /// Cooperative cancellation seam for the host fan-out.
    ///
    /// Pushed down from the composition root (`mtui-core::Session`) via
    /// [`set_cancel_token`](Self::set_cancel_token), mirroring
    /// [`set_prompter`](Self::set_prompter) / [`set_max_parallel`](Self::set_max_parallel).
    /// Only the explicit call-site checkpoints consult it (the serial
    /// per-package flows and the `update` step gates); a parallel fan-out is
    /// never interrupted part-way. The default is a fresh, never-cancelled
    /// token, so an unwired group behaves exactly as before.
    cancel: CancellationToken,
    /// The registry that lets members tell a sibling group's operation lock
    /// from their own, pushed down via
    /// [`set_op_lock_holders`](Self::set_op_lock_holders). `None` leaves each
    /// member on its own registry.
    op_lock_holders: Option<OpLockHolders>,
}

impl HostsGroup {
    /// Builds a group from `hosts`, keyed by [`Target::hostname`].
    ///
    /// `interactive`: `true` for the REPL (spinner/prompt seam
    /// on), `false` for headless callers such as `mtui-mcp`.
    #[must_use]
    pub fn new(hosts: Vec<Target>, is_repl: bool) -> Self {
        let data = hosts
            .into_iter()
            .map(|h| (h.hostname().to_owned(), h))
            .collect();
        Self {
            data,
            is_repl,
            plan_provider: None,
            prompter: None,
            max_parallel: 0,
            cancel: CancellationToken::new(),
            op_lock_holders: None,
        }
    }

    /// Installs the registry shared with the process's other groups on every
    /// member, and on every target added later.
    pub fn set_op_lock_holders(&mut self, holders: OpLockHolders) {
        for t in self.data.values_mut() {
            t.set_op_lock_holders(holders.clone());
        }
        self.op_lock_holders = Some(holders);
    }

    /// Installs the cooperative cancellation token for this group.
    ///
    /// Pushed down from `mtui-core::Session` on every activation, mirroring
    /// [`set_prompter`](Self::set_prompter). Only the explicit call-site
    /// checkpoints consult it (see [`cancel_requested`](Self::cancel_requested));
    /// the parallel fan-out itself is never interrupted part-way.
    pub fn set_cancel_token(&mut self, cancel: CancellationToken) {
        self.cancel = cancel;
    }

    /// `true` once cooperative cancellation has been requested for this group.
    ///
    /// The long serial flows in `mtui-testreport` (`downgrade`'s per-package
    /// loop, `prepare --installed`'s pre- and post-probe checkpoints, and the
    /// `perform_update` step sequence) poll this at their own boundaries. The
    /// parallel fan-out deliberately does **not** consult it: a host dropped
    /// mid-batch would be indistinguishable from one that ran and succeeded.
    #[must_use]
    pub fn cancel_requested(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Swaps in a fresh (never-cancelled) token and returns the previous one.
    ///
    /// For recovery work that must run *because* the flow is stopping — the
    /// post-failure rollback downgrade being the case in point. Its own
    /// per-package checkpoint would otherwise abort the rollback at package 0
    /// and leave the half-applied update it exists to undo. Callers suspend
    /// cancellation around the recovery and restore the token afterwards.
    #[must_use = "restore the returned token once the recovery is done"]
    pub fn suspend_cancellation(&mut self) -> CancellationToken {
        std::mem::replace(&mut self.cancel, CancellationToken::new())
    }

    /// A clone of the group's cancellation token (clones share state).
    #[must_use]
    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// Sets the parallel-batch fan-out bound from the `[connection]`
    /// `max_parallel` config key.
    ///
    /// Pushed down by the report lifecycle, mirroring
    /// [`set_prompter`](Self::set_prompter). `0` leaves the fan-out primitive's
    /// own conservative default in effect.
    pub fn set_max_parallel(&mut self, max_parallel: usize) {
        self.max_parallel = max_parallel;
    }

    /// Injects the update-workflow [`PlanProvider`] (builder-style), enabling the
    /// [`OperationGroup`] surface (install / uninstall).
    ///
    /// The builder form is for tests that own the group by value. Production
    /// injects through [`set_plan_provider`](Self::set_plan_provider) at the
    /// point of use, because that is the only place that cannot forget.
    #[must_use]
    pub fn with_plan_provider(mut self, provider: Arc<dyn PlanProvider>) -> Self {
        self.plan_provider = Some(provider);
        self
    }

    /// Injects the update-workflow [`PlanProvider`] in place.
    ///
    /// Called by `mtui-testreport`'s `perform_install` / `perform_uninstall`
    /// immediately before driving the [`Operation`](super::operation::Operation)
    /// template, which is the sole consumer of
    /// [`OperationGroup::plans`]. Injecting there rather than at construction
    /// is deliberate: a `HostsGroup` is built in a dozen places (the session,
    /// each report, every test fixture), and wiring that any one of them can
    /// omit is wiring that silently disables `install`. Without a provider,
    /// [`OperationGroup::plans`] returns [`HostError::NoPlanProvider`].
    pub fn set_plan_provider(&mut self, provider: Arc<dyn PlanProvider>) {
        self.plan_provider = Some(provider);
    }

    /// Whether the surrounding session is the interactive REPL (spinner / prompt
    /// seam on), as opposed to a headless caller (`mtui-mcp`).
    #[must_use]
    pub const fn is_repl(&self) -> bool {
        self.is_repl
    }

    /// Reconciles the group's session mode to `is_repl` at **load time**.
    ///
    /// The report's targets group is default-built headless
    /// (`TestReportBase` in `mtui-testreport`'s docs); the load site applies the real
    /// session mode once, before any host is added or fan-out runs, so the
    /// spinner/prompt seam matches the session. The session is the single source
    /// of truth; this is not a runtime toggle.
    pub fn set_is_repl(&mut self, is_repl: bool) {
        self.is_repl = is_repl;
    }

    /// The number of hosts in the group.
    #[must_use]
    pub fn len(&self) -> usize {
        self.data.len()
    }

    /// Whether the group has no hosts.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// The hostnames in the group, sorted.
    #[must_use]
    pub fn names(&self) -> Vec<String> {
        self.data.keys().cloned().collect()
    }

    /// Whether `hostname` is a member of the group.
    #[must_use]
    pub fn contains(&self, hostname: &str) -> bool {
        self.data.contains_key(hostname)
    }

    /// A shared reference to a member target, if present.
    #[must_use]
    pub fn get(&self, hostname: &str) -> Option<&Target> {
        self.data.get(hostname)
    }

    /// A mutable reference to a member target, if present.
    pub fn get_mut(&mut self, hostname: &str) -> Option<&mut Target> {
        self.data.get_mut(hostname)
    }

    /// Iterates the member targets in sorted hostname order.
    pub fn targets(&self) -> impl Iterator<Item = &Target> {
        self.data.values()
    }

    /// Mutably iterates the member targets in sorted hostname order.
    pub fn targets_mut(&mut self) -> impl Iterator<Item = &mut Target> {
        self.data.values_mut()
    }

    /// Selects a subset of the group into a **new owned** group.
    ///
    /// * `hosts = None`, `enabled = false` → a clone of the whole group.
    /// * `hosts = None`, `enabled = true` → only non-disabled hosts.
    /// * `hosts = Some([..])` → exactly those hosts (and, when `enabled`, only
    ///   the non-disabled among them).
    ///
    /// An unknown hostname is a [`HostError::NotConnected`].
    ///
    /// Selection **moves** the chosen targets out of `self` (a `Target` owns a
    /// live `Box<dyn Connection>` and is not `Clone`); `self` is consumed.
    pub fn select(self, hosts: Option<&[String]>, enabled: bool) -> Result<HostsGroup> {
        let is_repl = self.is_repl;
        let provider = self.plan_provider.clone();
        // Carry the pushed-down session state across the split. Before this,
        // only `plan_provider` was copied, so a `-t` subset operation silently
        // reverted `max_parallel` to the fan-out default and would likewise
        // have dropped the cancellation token.
        let max_parallel = self.max_parallel;
        let cancel = self.cancel.clone();
        let prompter = self.prompter.clone();
        let holders = self.op_lock_holders.clone();
        let is_enabled = |t: &Target| t.state() != mtui_types::enums::TargetState::Disabled;

        let selected: Vec<Target> = match hosts {
            None => self
                .data
                .into_values()
                .filter(|t| !enabled || is_enabled(t))
                .collect(),
            Some(names) => {
                for name in names {
                    if !self.data.contains_key(name) {
                        return Err(HostError::NotConnected { host: name.clone() });
                    }
                }
                self.data
                    .into_iter()
                    .filter(|(hn, t)| names.contains(hn) && (!enabled || is_enabled(t)))
                    .map(|(_, t)| t)
                    .collect()
            }
        };

        let mut group = HostsGroup::new(selected, is_repl);
        group.plan_provider = provider;
        group.max_parallel = max_parallel;
        group.cancel = cancel;
        group.prompter = prompter;
        group.op_lock_holders = holders;
        Ok(group)
    }

    /// Splits the group into the `-t` selection and the unselected remainder,
    /// preserving both halves.
    ///
    /// This is the non-consuming counterpart to [`select`](Self::select) used by
    /// the `perform_*` / `set_repo` drivers: because a `Target` owns a live
    /// connection and cannot be shared, a plain `select` moves the subset out and
    /// **drops** the rest. `select_split` instead partitions the group in one pass
    /// so the caller can run the operation over the selected subset and then
    /// [`merge`](Self::merge) the remainder back, so the unselected hosts always
    /// survive the operation.
    ///
    /// Selection semantics match [`select`](Self::select):
    ///
    /// * `hosts = None` → every host (or, when `enabled`, only the non-disabled)
    ///   is *selected*; the remainder holds whatever the `enabled` filter drops.
    /// * `hosts = Some([..])` → exactly those hosts are selected (and, when
    ///   `enabled`, only the non-disabled among them); every other host — plus any
    ///   named-but-disabled host filtered out by `enabled` — lands in the
    ///   remainder.
    ///
    /// An unknown hostname is a [`HostError::NotConnected`], as in
    /// [`select`](Self::select). Both returned groups inherit `interactive`, the
    /// injected [`PlanProvider`], the `max_parallel` bound, the cancellation
    /// token, and the [`Prompter`](crate::Prompter).
    ///
    /// # Errors
    ///
    /// [`HostError::NotConnected`] when a named host is not a member of the group.
    pub fn select_split(
        self,
        hosts: Option<&[String]>,
        enabled: bool,
    ) -> Result<(HostsGroup, HostsGroup)> {
        let is_repl = self.is_repl;
        let provider = self.plan_provider.clone();
        // Carry the pushed-down session state across the split (see `select`).
        let max_parallel = self.max_parallel;
        let cancel = self.cancel.clone();
        let prompter = self.prompter.clone();
        let holders = self.op_lock_holders.clone();
        let is_enabled = |t: &Target| t.state() != mtui_types::enums::TargetState::Disabled;

        if let Some(names) = hosts {
            for name in names {
                if !self.data.contains_key(name) {
                    return Err(HostError::NotConnected { host: name.clone() });
                }
            }
        }

        let mut selected: Vec<Target> = Vec::new();
        let mut remainder: Vec<Target> = Vec::new();
        for (hn, t) in self.data {
            let named = hosts.is_none_or(|names| names.contains(&hn));
            if named && (!enabled || is_enabled(&t)) {
                selected.push(t);
            } else {
                remainder.push(t);
            }
        }

        let mut selected = HostsGroup::new(selected, is_repl);
        selected.plan_provider = provider.clone();
        selected.max_parallel = max_parallel;
        selected.cancel = cancel.clone();
        selected.prompter = prompter.clone();
        selected.op_lock_holders = holders.clone();
        let mut remainder = HostsGroup::new(remainder, is_repl);
        remainder.plan_provider = provider;
        remainder.max_parallel = max_parallel;
        remainder.cancel = cancel;
        remainder.prompter = prompter;
        remainder.op_lock_holders = holders;
        Ok((selected, remainder))
    }

    /// Folds every target of `other` into `self`, keyed by hostname.
    ///
    /// The group-extend counterpart to [`select_split`](Self::select_split): after
    /// a subset operation the driver merges the untouched remainder back so the
    /// live report regains its unselected hosts. Delegates to [`add`](Self::add),
    /// so a hostname present in both is last-writer-wins (the `other` target
    /// replaces `self`'s). Callers pass disjoint halves, so no collision occurs in
    /// practice.
    pub fn merge(&mut self, other: HostsGroup) {
        for t in other.data.into_values() {
            self.add(t);
        }
    }

    /// Adds (or replaces) a target in the group, keyed by its hostname.
    ///
    /// The container mutation for adding a host:
    /// a target with a hostname already present replaces the existing entry
    /// (last-writer-wins). The connection-building
    /// and refhosts-from-testplatform autoconnect stay in the `add_host` command
    /// / composition root; this is purely the container mutation.
    ///
    /// When the group already carries a [`Prompter`](crate::Prompter) (installed
    /// via [`set_prompter`](Self::set_prompter)), the incoming target inherits the
    /// derived command-timeout prompt, so a target moved in by
    /// [`merge`](Self::merge) (the split→run→restore round-trip) or added after
    /// the prompter was set still surfaces the interactive timeout prompt.
    pub fn add(&mut self, mut target: Target) {
        if let Some(prompter) = self.prompter.as_ref() {
            target.set_timeout_prompt(prompter.as_timeout_prompt());
        }
        if let Some(holders) = self.op_lock_holders.as_ref() {
            target.set_op_lock_holders(holders.clone());
        }
        self.data.insert(target.hostname().to_owned(), target);
    }

    /// Removes and returns the target named `hostname`, if present.
    ///
    /// The container mutation for removing a host.
    /// This only detaches the [`Target`] from the group; it does **not**
    /// disconnect it — dropping a `Target` closes its transport but never runs
    /// [`Target::close`], so it does not release the remote operation/pool
    /// locks. The caller (`remove_host`) is responsible for
    /// [`close`](Target::close)ing the returned target to drop those locks.
    /// `None` when no such host is in the group.
    pub fn remove(&mut self, hostname: &str) -> Option<Target> {
        self.data.remove(hostname)
    }

    /// Runs a command across the group in parallel.
    ///
    /// `cmd` accepts a single string (run on every host) or a per-host
    /// [`Command::PerHost`] map (hosts absent from the map are skipped). See
    /// `RunCommand`.
    pub async fn run(&mut self, cmd: impl Into<Command>) {
        let max_parallel = self.max_parallel;
        RunCommand::new(&mut self.data, cmd, self.is_repl)
            .with_max_parallel(max_parallel)
            .run()
            .await;
    }

    /// Uploads `local` to `remote` on every host in parallel.
    pub async fn sftp_put(&mut self, local: &Path, remote: &Path) {
        let max_parallel = self.max_parallel;
        actions::sftp_put_all(&mut self.data, local, remote, self.is_repl, max_parallel).await;
    }

    /// Downloads `remote` (per-host suffixed) into `local` from every host in
    /// parallel.
    pub async fn sftp_get(&mut self, remote: &str, local: &Path) {
        let max_parallel = self.max_parallel;
        actions::sftp_get_all(&mut self.data, remote, local, self.is_repl, max_parallel).await;
    }

    /// Reads `remote` into memory from every enabled host in parallel (#434).
    ///
    /// Returns one entry per *attempted* host — [`Disabled`] hosts are simply
    /// absent, mirroring the `None` encoding of [`Target::sftp_read`] — keyed
    /// by hostname, so callers attribute per host without touching the
    /// stale-prone `last_download` bookkeeping (the returned-map shape of
    /// [`lock`](Self::lock)).
    ///
    /// [`Disabled`]: super::TargetState::Disabled
    pub async fn sftp_read(
        &mut self,
        remote: &Path,
    ) -> BTreeMap<String, std::result::Result<Vec<u8>, String>> {
        bytes_only(self.sftp_read_capped(remote, 0).await)
    }

    /// Reads `remote` into memory from only the named hosts, otherwise
    /// identical to [`sftp_read`](Self::sftp_read).
    ///
    /// Unknown names are silently skipped like every selected fan-out here —
    /// a caller that must *refuse* unknown names checks them against
    /// [`names`](Self::names) first (the MCP `get` tool does).
    pub async fn sftp_read_selected(
        &mut self,
        remote: &Path,
        names: &std::collections::BTreeSet<String>,
    ) -> BTreeMap<String, std::result::Result<Vec<u8>, String>> {
        bytes_only(self.sftp_read_capped_selected(remote, names, 0).await)
    }

    /// Like [`sftp_read`](Self::sftp_read), but each host retains at most
    /// `max_bytes` (`0` = unlimited) and reports its file size and whether the
    /// content was cut.
    pub async fn sftp_read_capped(
        &mut self,
        remote: &Path,
        max_bytes: usize,
    ) -> BTreeMap<String, std::result::Result<SftpRead, String>> {
        self.sftp_read_capped_where(remote, max_bytes, |_t| true)
            .await
    }

    /// Like [`sftp_read_selected`](Self::sftp_read_selected), with the per-host
    /// budget of [`sftp_read_capped`](Self::sftp_read_capped).
    pub async fn sftp_read_capped_selected(
        &mut self,
        remote: &Path,
        names: &std::collections::BTreeSet<String>,
        max_bytes: usize,
    ) -> BTreeMap<String, std::result::Result<SftpRead, String>> {
        self.sftp_read_capped_where(remote, max_bytes, |t| names.contains(t.hostname()))
            .await
    }

    /// Shared implementation for the in-memory read fan-outs, the
    /// [`lock_where`](Self::lock_where) pattern over [`Target::sftp_read_capped`].
    async fn sftp_read_capped_where<S>(
        &mut self,
        remote: &Path,
        max_bytes: usize,
        select: S,
    ) -> BTreeMap<String, std::result::Result<SftpRead, String>>
    where
        S: Fn(&Target) -> bool + Send + Sync,
    {
        use std::sync::Mutex;

        let (is_repl, max_parallel) = (self.is_repl, self.max_parallel);
        let collected: Mutex<BTreeMap<String, std::result::Result<SftpRead, String>>> =
            Mutex::new(BTreeMap::new());
        actions::run_fanout(
            &mut self.data,
            is_repl,
            max_parallel,
            Some("FileDownload"),
            select,
            |t| {
                let remote = remote.to_path_buf();
                let collected = &collected;
                Box::pin(async move {
                    // `None` = not attempted (disabled): the host stays out of
                    // the map rather than masquerading as an outcome.
                    if let Some(outcome) = t.sftp_read_capped(&remote, max_bytes).await {
                        collected
                            .lock()
                            .unwrap()
                            .insert(t.hostname().to_owned(), outcome);
                    }
                }) as actions::BoxTargetFut<'_>
            },
        )
        .await;
        collected.into_inner().unwrap()
    }

    /// Uploads already-decoded bytes to `remote` on every enabled host in
    /// parallel (#434), sharing one allocation across the fan-out.
    ///
    /// The in-band counterpart of [`sftp_put`](Self::sftp_put): the payload
    /// arrives from the caller (the MCP `put` tool) rather than a local file.
    /// Returns one entry per attempted host like
    /// [`sftp_read`](Self::sftp_read); the per-target upload still records
    /// `last_upload`, so the REPL aggregation stays coherent if mixed.
    pub async fn sftp_put_bytes(
        &mut self,
        data: &[u8],
        remote: &Path,
    ) -> BTreeMap<String, std::result::Result<(), String>> {
        self.sftp_put_bytes_where(data, remote, |_t| true).await
    }

    /// Like [`sftp_put_bytes`](Self::sftp_put_bytes), to only the named hosts;
    /// unknown names are silently skipped, as in
    /// [`sftp_read_selected`](Self::sftp_read_selected).
    pub async fn sftp_put_bytes_selected(
        &mut self,
        data: &[u8],
        remote: &Path,
        names: &std::collections::BTreeSet<String>,
    ) -> BTreeMap<String, std::result::Result<(), String>> {
        self.sftp_put_bytes_where(data, remote, |t| names.contains(t.hostname()))
            .await
    }

    /// Shared implementation for the in-memory upload fan-outs.
    async fn sftp_put_bytes_where<S>(
        &mut self,
        data: &[u8],
        remote: &Path,
        select: S,
    ) -> BTreeMap<String, std::result::Result<(), String>>
    where
        S: Fn(&Target) -> bool + Send + Sync,
    {
        use std::sync::Mutex;

        // One allocation shared across hosts — the actions::sftp_put_all
        // shared-bytes pattern; the caller has already size-capped the payload.
        let shared: std::sync::Arc<[u8]> = std::sync::Arc::from(data);
        let (is_repl, max_parallel) = (self.is_repl, self.max_parallel);
        let collected: Mutex<BTreeMap<String, std::result::Result<(), String>>> =
            Mutex::new(BTreeMap::new());
        actions::run_fanout(
            &mut self.data,
            is_repl,
            max_parallel,
            Some("FileUpload"),
            select,
            |t| {
                let shared = std::sync::Arc::clone(&shared);
                let remote = remote.to_path_buf();
                let collected = &collected;
                Box::pin(async move {
                    if let Some(outcome) = t.sftp_put_bytes(&shared, &remote).await {
                        collected
                            .lock()
                            .unwrap()
                            .insert(t.hostname().to_owned(), outcome);
                    }
                }) as actions::BoxTargetFut<'_>
            },
        )
        .await;
        collected.into_inner().unwrap()
    }

    /// Locks every host in the group for `comment`, best-effort.
    ///
    /// Each per-target [`Target::lock`] is
    /// attempted, and a [`HostError::TargetLocked`] from a foreign-owned host is
    /// suppressed so
    /// one contended host never aborts the fan-out. Other transport errors are
    /// logged, not propagated.
    ///
    /// Returns each host's [`LockOutcome`] keyed by hostname (collected exactly
    /// like [`close`](Self::close), so the map is deterministic regardless of
    /// completion order) so a command can report which hosts a real failure hit
    /// while leaving benign [`Contended`](LockOutcome::Contended) hosts
    /// unreported. Existing callers that ignore the return value keep compiling.
    pub async fn lock(&mut self, comment: &str) -> BTreeMap<String, LockOutcome> {
        self.lock_where(comment, |_t| true).await
    }

    /// Locks only the named hosts for `comment`, best-effort, otherwise
    /// identical to [`lock`](Self::lock).
    ///
    /// The returned [`LockOutcome`] map contains an entry for every host in
    /// `names` that exists in the group (unknown names are silently skipped, like
    /// the whole-group fan-out). Callers that must serialize a remote transaction
    /// on a `-t` subset (e.g. `run`) lock exactly that subset instead of the
    /// whole fleet.
    pub async fn lock_selected(
        &mut self,
        comment: &str,
        names: &std::collections::BTreeSet<String>,
    ) -> BTreeMap<String, LockOutcome> {
        self.lock_where(comment, |t| names.contains(t.hostname()))
            .await
    }

    /// Shared implementation for [`lock`](Self::lock) /
    /// [`lock_selected`](Self::lock_selected): the only difference is the
    /// `select` predicate handed to [`run_fanout`](super::actions::run_fanout).
    async fn lock_where<S>(&mut self, comment: &str, select: S) -> BTreeMap<String, LockOutcome>
    where
        S: Fn(&Target) -> bool + Send + Sync,
    {
        use std::sync::Mutex;

        let (is_repl, max_parallel) = (self.is_repl, self.max_parallel);
        let collected: Mutex<BTreeMap<String, LockOutcome>> = Mutex::new(BTreeMap::new());
        actions::run_fanout(
            &mut self.data,
            is_repl,
            max_parallel,
            Some("lock"),
            select,
            |t| {
                let comment = comment.to_owned();
                let collected = &collected;
                Box::pin(async move {
                    let outcome = if !t.has_operation_lock() {
                        LockOutcome::Skipped("not connected".to_owned())
                    } else {
                        match t.lock(&comment).await {
                            Ok(()) => LockOutcome::Acquired,
                            Err(HostError::TargetLocked(msg)) => {
                                tracing::debug!(host = %t.hostname(), %msg, "lock: held by another owner, skipping");
                                LockOutcome::Contended(t.loaded_lock_owner())
                            }
                            Err(e) => {
                                tracing::warn!(host = %t.hostname(), error = %e, "lock failed");
                                LockOutcome::Failed(e.to_string())
                            }
                        }
                    };
                    collected.lock().unwrap().insert(t.hostname().to_owned(), outcome);
                }) as actions::BoxTargetFut<'_>
            },
        )
        .await;
        collected.into_inner().unwrap()
    }

    /// Releases every host's operation lock, best-effort.
    ///
    /// Delegates to the per-target
    /// [`Target::unlock`] (which already suppresses [`HostError::TargetLocked`]
    /// for a foreign lock), so a contended host never aborts the fan-out.
    ///
    /// Returns each host's [`LockOutcome`] keyed by hostname (like
    /// [`lock`](Self::lock)): [`Released`](LockOutcome::Released) on success,
    /// [`Contended`](LockOutcome::Contended) for a benign foreign-owned lock, and
    /// [`Failed`](LockOutcome::Failed) for a real transport error. Existing
    /// callers that ignore the return value keep compiling.
    pub async fn unlock(&mut self) -> BTreeMap<String, LockOutcome> {
        self.unlock_collecting(|_t| true).await
    }

    /// Releases the named hosts' operation lock **including one owned by
    /// another user or session**, best-effort, otherwise identical to
    /// [`unlock`](Self::unlock).
    ///
    /// The fan-out behind `unlock --force`: a foreign lock is removed rather than
    /// reported as [`Contended`](LockOutcome::Contended).
    ///
    /// Outcomes land in `collected` as each host finishes rather than in a return
    /// value, because the caller applies the wall-clock budget: a returned map
    /// would be dropped with the abandoned future, costing the attribution of
    /// every host that did complete.
    pub async fn unlock_force(
        &mut self,
        names: &BTreeSet<String>,
        collected: &std::sync::Mutex<BTreeMap<String, LockOutcome>>,
    ) {
        self.unlock_where(|t| names.contains(t.hostname()), true, collected)
            .await;
    }

    /// Releases only the operation locks **this group's own targets took**,
    /// best-effort, otherwise identical to [`unlock`](Self::unlock).
    ///
    /// For a caller cleaning up after an aborted operation of its own — the MCP
    /// `job_cancel` force-abort path — where releasing anything else would be an
    /// ownership overreach. [`unlock`](Self::unlock) removes every lock the
    /// *process* owns, and wire ownership is per-PID: on a refhost shared
    /// between two loaded templates, or between two MCP sessions in one server,
    /// that sweeps up a sibling's live hold. Scoping on
    /// [`Target::holds_unmarked_operation_lock`] separates those structurally
    /// (each group owns its own [`Target`] objects) and additionally skips
    /// comment-marked exclusive reservations (the PI assignment lock, an
    /// operator's `lock <text>`).
    ///
    /// A host this group never locked is not in the returned map at all, so
    /// `Released` here means a hold really was dropped — not "there was nothing
    /// to do".
    ///
    /// **Residual**: two groups in one process that *both* locked the same host
    /// (both succeed — the second re-stamps its own PID's line) are still
    /// indistinguishable, as is an operator's bare `lock` with no comment on a
    /// group that later ran an operation.
    pub async fn unlock_held(&mut self) -> BTreeMap<String, LockOutcome> {
        self.unlock_collecting(Target::holds_unmarked_operation_lock)
            .await
    }

    /// Releases the operation lock on only the named hosts, best-effort,
    /// otherwise identical to [`unlock`](Self::unlock).
    ///
    /// Used to roll back a partial [`lock_selected`](Self::lock_selected): a
    /// caller that aborts a subset operation unlocks exactly the hosts it
    /// acquired this call, leaving every other host untouched.
    pub async fn unlock_selected(
        &mut self,
        names: &std::collections::BTreeSet<String>,
    ) -> BTreeMap<String, LockOutcome> {
        self.unlock_collecting(|t| names.contains(t.hostname()))
            .await
    }

    /// Releases the named hosts' operation lock **only where this group's own
    /// [`Target`] object took it** ([`Target::holds_operation_lock`]),
    /// best-effort, otherwise identical to [`unlock`](Self::unlock).
    ///
    /// Backs the `unlock` command's plain (no `--force`) path: a sibling
    /// [`HostsGroup`] sharing this refhost (a second loaded template, a second
    /// MCP session) survives, unlike the wire's PID-based `is_mine` — which
    /// cannot separate two `TargetLock` objects inside one process — would let
    /// a bare `unlock` believe. A comment-marked hold counts too (unlike
    /// [`unlock_held`](Self::unlock_held)), so `lock -c "reservation"` stays
    /// releasable by a plain `unlock` in the same session.
    ///
    /// A host with no built lock at all reports
    /// [`Skipped`](LockOutcome::Skipped)`("not connected")`; one connected but
    /// not held by this instance reports `Skipped` with a `list_locks`/
    /// `--force` pointer, never attempting the release.
    ///
    /// The in-memory hold record survives a reboot (only `/var/lock` is
    /// wiped), and both reboot paths re-apply the recorded holds once the
    /// host reconnects — so a lock this session owns stays releasable by a
    /// plain `unlock`, and a hold that could not be re-taken is reported
    /// (a refused re-take drops its record; a re-take that failed with a
    /// transport error, or found a corrupt line, keeps it).
    pub async fn unlock_taken(
        &mut self,
        names: &std::collections::BTreeSet<String>,
    ) -> BTreeMap<String, LockOutcome> {
        let (is_repl, max_parallel) = (self.is_repl, self.max_parallel);
        let collected: std::sync::Mutex<BTreeMap<String, LockOutcome>> =
            std::sync::Mutex::new(BTreeMap::new());
        actions::run_fanout(
            &mut self.data,
            is_repl,
            max_parallel,
            Some("unlock"),
            |t| names.contains(t.hostname()),
            |t| {
                let collected = &collected;
                Box::pin(async move {
                    let outcome = if !t.has_operation_lock() {
                        LockOutcome::Skipped("not connected".to_owned())
                    } else if !t.holds_operation_lock() {
                        LockOutcome::Skipped(match t.sibling_operation_holder() {
                            Some(label) => format!(
                                "held by {}; release it there",
                                super::sibling_holder_name(&label)
                            ),
                            None => {
                                "not locked by this session; check list_locks, or unlock --force"
                                    .to_owned()
                            }
                        })
                    } else {
                        match t.unlock_reporting(false).await {
                            Ok(()) => LockOutcome::Released,
                            Err(HostError::TargetLocked(_)) => {
                                LockOutcome::Contended(t.loaded_lock_owner())
                            }
                            Err(e) => LockOutcome::Failed(e.to_string()),
                        }
                    };
                    collected
                        .lock()
                        .unwrap()
                        .insert(t.hostname().to_owned(), outcome);
                }) as actions::BoxTargetFut<'_>
            },
        )
        .await;
        collected.into_inner().unwrap()
    }

    /// [`unlock_where`](Self::unlock_where) with `force = false` and a local
    /// map, for the callers that just want the outcomes back.
    async fn unlock_collecting<S>(&mut self, select: S) -> BTreeMap<String, LockOutcome>
    where
        S: Fn(&Target) -> bool + Send + Sync,
    {
        let collected = std::sync::Mutex::new(BTreeMap::new());
        self.unlock_where(select, false, &collected).await;
        collected.into_inner().unwrap()
    }

    /// Shared implementation for [`unlock`](Self::unlock) /
    /// [`unlock_force`](Self::unlock_force) /
    /// [`unlock_selected`](Self::unlock_selected). `force` also removes a
    /// foreign-owned lock; every caller but `unlock_force` passes `false`.
    ///
    /// Without `force`, a comment-marked hold of this session's own (an
    /// operator's `lock -c` reservation) is [`Skipped`](LockOutcome::Skipped):
    /// these are the operation release paths, and only the explicit
    /// [`unlock_taken`](Self::unlock_taken) may drop a reservation.
    async fn unlock_where<S>(
        &mut self,
        select: S,
        force: bool,
        collected: &std::sync::Mutex<BTreeMap<String, LockOutcome>>,
    ) where
        S: Fn(&Target) -> bool + Send + Sync,
    {
        let (is_repl, max_parallel) = (self.is_repl, self.max_parallel);
        actions::run_fanout(
            &mut self.data,
            is_repl,
            max_parallel,
            Some("unlock"),
            select,
            |t| {
                let collected = &collected;
                Box::pin(async move {
                    let outcome = if !t.has_operation_lock() {
                        LockOutcome::Skipped("not connected".to_owned())
                    } else if !force
                        && t.holds_operation_lock()
                        && !t.holds_unmarked_operation_lock()
                    {
                        LockOutcome::Skipped("reservation kept".to_owned())
                    } else {
                        match t.unlock_reporting(force).await {
                            Ok(()) => LockOutcome::Released,
                            Err(HostError::TargetLocked(_)) => {
                                LockOutcome::Contended(t.loaded_lock_owner())
                            }
                            Err(e) => LockOutcome::Failed(e.to_string()),
                        }
                    };
                    collected
                        .lock()
                        .unwrap()
                        .insert(t.hostname().to_owned(), outcome);
                }) as actions::BoxTargetFut<'_>
            },
        )
        .await;
    }

    /// Releases the named hosts' pool claim into the caller-owned `collected`,
    /// best-effort.
    ///
    /// A claim owned by another template lands as
    /// [`Contended`](LockOutcome::Contended) instead of aborting the fan-out;
    /// `force` removes those too. Mirrors
    /// [`unlock_force`](Self::unlock_force), including why the map is
    /// caller-owned.
    pub async fn pool_unlock_collecting(
        &mut self,
        force: bool,
        names: &BTreeSet<String>,
        collected: &std::sync::Mutex<BTreeMap<String, LockOutcome>>,
    ) {
        let (is_repl, max_parallel) = (self.is_repl, self.max_parallel);
        actions::run_fanout(
            &mut self.data,
            is_repl,
            max_parallel,
            Some("pool_unlock"),
            |t| names.contains(t.hostname()),
            |t| {
                let collected = &collected;
                Box::pin(async move {
                    let outcome = if !t.has_pool_lock() {
                        LockOutcome::Skipped("not connected".to_owned())
                    } else {
                        match t.pool_unlock_reporting(force).await {
                            Ok(()) => LockOutcome::Released,
                            Err(HostError::TargetLocked(_)) => {
                                LockOutcome::Contended(t.loaded_pool_owner())
                            }
                            Err(e) => LockOutcome::Failed(e.to_string()),
                        }
                    };
                    collected
                        .lock()
                        .unwrap()
                        .insert(t.hostname().to_owned(), outcome);
                }) as actions::BoxTargetFut<'_>
            },
        )
        .await;
    }

    /// Disconnects every host, optionally rebooting or powering them off.
    ///
    /// The per-host `Target::close(action)` fan-out for `quit`:
    /// delegates to [`Target::close`], which best-effort unlocks the operation
    /// and pool locks, then reboots (`Some("reboot")`), powers off
    /// (`Some("poweroff")` → shell `halt`), or simply closes (`None`). Used on
    /// session exit; unlike [`reboot`](Self::reboot) it never reconnects.
    ///
    /// Fans out concurrently across the group via
    /// `run_fanout`. The overall wait budget is
    /// applied by the caller. A
    /// no-op when the group is empty.
    ///
    /// Returns each host's teardown outcome keyed by hostname so `quit` can name
    /// a host that failed to disconnect (`quit` logs
    /// `failed to disconnect from <host>: <err>` per future). Collected exactly
    /// like [`report_locks`](Self::report_locks): each host's
    /// [`Target::close`] result is inserted into a shared map inside the fan-out,
    /// so the map is deterministic regardless of completion order.
    pub async fn close(&mut self, action: Option<&str>) -> BTreeMap<String, Result<()>> {
        let collected = std::sync::Mutex::new(BTreeMap::new());
        self.close_collecting(action, &collected).await;
        collected.into_inner().unwrap()
    }

    /// As [`close`](Self::close), but outcomes land in `collected` as each host
    /// finishes rather than in a return value — for the caller that applies a
    /// wall-clock budget, where a returned map would be dropped with the
    /// abandoned future. Mirrors [`unlock_force`](Self::unlock_force).
    pub async fn close_collecting(
        &mut self,
        action: Option<&str>,
        collected: &std::sync::Mutex<BTreeMap<String, Result<()>>>,
    ) {
        let (is_repl, max_parallel) = (self.is_repl, self.max_parallel);
        let action = action.map(str::to_owned);
        actions::run_fanout(
            &mut self.data,
            is_repl,
            max_parallel,
            Some("close"),
            |_t| true,
            |t| {
                let action = action.clone();
                Box::pin(async move {
                    let hostname = t.hostname().to_owned();
                    let outcome = t.close(action.as_deref()).await;
                    collected.lock().unwrap().insert(hostname, outcome);
                }) as actions::BoxTargetFut<'_>
            },
        )
        .await;
    }

    /// Each host's [`Target::leftovers`], keyed by hostname, omitting hosts
    /// that left nothing.
    #[must_use]
    pub fn leftovers(&self) -> BTreeMap<String, crate::HostLeftovers> {
        self.targets()
            .map(|t| (t.hostname().to_owned(), t.leftovers()))
            .filter(|(_, l)| !l.is_empty())
            .collect()
    }

    /// Reports the lock state of every host in the group to `sink`.
    ///
    /// For each host in sorted name
    /// order (the [`BTreeMap`] iteration order), resolve the operation lock — or the
    /// pool-claim lock when `pool` is `true` — via
    /// [`Target::lock_status`](Target::lock_status), then forward
    /// `(hostname, system, &row)` through the per-target
    /// `Reporter::locks` sink. `sink` is `FnMut` so it
    /// is invoked once per host. Async because each host's lock is read over
    /// SFTP; best-effort per host (a read failure resolves to the unlocked row
    /// rather than aborting the fan-out).
    pub async fn report_locks<F>(&mut self, mut sink: F, pool: bool)
    where
        F: FnMut(&str, &System, &LockRow),
    {
        use std::sync::Mutex;

        // Phase 1 (I/O): resolve every host's lock row concurrently via the
        // shared fan-out. Each host's `(system, row)` is collected keyed by
        // hostname, so the drain below is deterministically sorted regardless
        // of completion order.
        let collected: Mutex<BTreeMap<String, (System, LockRow)>> = Mutex::new(BTreeMap::new());
        let (is_repl, max_parallel) = (self.is_repl, self.max_parallel);
        actions::run_fanout(
            &mut self.data,
            is_repl,
            max_parallel,
            Some("report_locks"),
            |_t| true,
            |t| {
                let collected = &collected;
                Box::pin(async move {
                    let row = t.lock_status(pool).await;
                    collected
                        .lock()
                        .unwrap()
                        .insert(t.hostname().to_owned(), (t.system().clone(), row));
                }) as actions::BoxTargetFut<'_>
            },
        )
        .await;

        // Phase 2 (pure): forward each host to the sink in sorted hostname order.
        for (hostname, (system, row)) in collected.into_inner().unwrap() {
            sink(&hostname, &system, &row);
        }
    }

    /// Installs the session-level serialised [`Prompter`](crate::Prompter) on the
    /// group and every member host.
    ///
    /// The single push-down point for interactive prompting: it stores the
    /// prompter on the group and installs the derived command-timeout prompt on
    /// each member [`Target`] via [`Target::set_timeout_prompt`], so a target
    /// connected *after* this call (and one already connected via the builder)
    /// both surface the timeout prompt. The composition root
    /// (`mtui-core::Session`) calls this when a prompter is present; headless
    /// callers (`mtui-mcp`) never do, leaving a command timeout an immediate
    /// abort.
    pub fn set_prompter(&mut self, prompter: crate::Prompter) {
        let timeout_prompt = prompter.as_timeout_prompt();
        for target in self.data.values_mut() {
            target.set_timeout_prompt(timeout_prompt.clone());
        }
        self.prompter = Some(prompter);
    }

    /// Fans a repository add/remove out across every host in the group.
    ///
    /// Runs the per-host set-repo hook
    /// (`repo_manager().set(operation, report)`) on every host. `report` is the
    /// object-safe [`SetRepo`] hook the caller passes in (the concrete
    /// `SlReport`/`ObsReport`/… `set_repo` impl in `mtui-testreport`, handed over
    /// by `update_flow::perform_prepare`), so the group never depends on the
    /// report crate.
    ///
    /// Fans out concurrently via `run_fanout`:
    /// every host runs its repo change in
    /// parallel. The per-host `last*` state is left in place so a caller can
    /// inspect `lasterr()` after the fan-out (prepare aborts on `lasterr`).
    pub async fn fanout_set_repo(&mut self, operation: RepoOp, report: &dyn SetRepo) {
        self.fanout_set_repo_where(operation, report, |_t| true)
            .await;
    }

    /// Fans a repository add/remove out across *only* the named hosts,
    /// otherwise identical to [`fanout_set_repo`](Self::fanout_set_repo).
    ///
    /// The host-scoped counterpart, following
    /// [`unlock_selected`](Self::unlock_selected)'s shape — a public entry
    /// point over a shared `_where` impl.
    /// ([`add_history_for`](Self::add_history_for) is host-scoped too, but
    /// duplicates `add_history`'s body rather than delegating.) For a flow that
    /// has already excluded a host from the work it is doing, since
    /// reconfiguring the repositories of a host it reported as excluded is a
    /// side effect that host's exclusion promised it would not have. A name not
    /// in the group is ignored.
    pub async fn fanout_set_repo_for(
        &mut self,
        hosts: &BTreeSet<String>,
        operation: RepoOp,
        report: &dyn SetRepo,
    ) {
        self.fanout_set_repo_where(operation, report, |t| hosts.contains(t.hostname()))
            .await;
    }

    /// Shared implementation for [`fanout_set_repo`](Self::fanout_set_repo) /
    /// [`fanout_set_repo_for`](Self::fanout_set_repo_for).
    async fn fanout_set_repo_where<S>(&mut self, operation: RepoOp, report: &dyn SetRepo, select: S)
    where
        S: FnMut(&Target) -> bool,
    {
        let (is_repl, max_parallel) = (self.is_repl, self.max_parallel);
        actions::run_fanout(
            &mut self.data,
            is_repl,
            max_parallel,
            Some("set_repo"),
            select,
            |t| {
                Box::pin(async move { t.repo_manager().set(operation, report).await })
                    as actions::BoxTargetFut<'_>
            },
        )
        .await;
    }

    /// Queries every host's tracked package versions and logs update-sanity
    /// warnings.
    ///
    /// The `package_check` step of the update workflow. Each host's
    /// [`Target::query_versions`] runs
    /// first, populating each package's `current` version; then, per package:
    ///
    /// * **pre** (`post == false`): record `current` as the package's `before`
    ///   version.
    /// * **post** (`post == true`): record `current` as the package's `after`
    ///   version (leaving `before` as captured on the pre-pass).
    ///
    /// and emit the warnings:
    ///
    /// * *too recent* — pre-update installed version is already `>=` the required
    ///   version,
    /// * *not updated* — `after == before` on the post-pass,
    /// * *below required* — post-update version is `<` the required version,
    /// * *missing* — the package's before check is
    ///   [`VersionCheck::NotInstalled`] (a query ran and found it not
    ///   installed), collected and logged once per host,
    /// * *unchecked* — the before check is [`VersionCheck::NotChecked`] (the
    ///   version query never answered for it), logged separately since it is a
    ///   different operator action than a confirmed-missing package.
    ///
    /// The packages must already be [`seeded`](Target::set_packages) with their
    /// `required` versions.
    /// Appends a history entry to every member target's remote history file.
    ///
    /// Fans [`Target::add_history`] out
    /// across the group (enabled hosts only, best-effort per host).
    pub async fn add_history(&mut self, fields: &[String]) {
        let (is_repl, max_parallel) = (self.is_repl, self.max_parallel);
        actions::run_fanout(
            &mut self.data,
            is_repl,
            max_parallel,
            Some("add_history"),
            |_t| true,
            |t| {
                let fields = fields.to_vec();
                Box::pin(async move { t.add_history(&fields).await }) as actions::BoxTargetFut<'_>
            },
        )
        .await;
    }

    /// Appends a history entry to *only* the named hosts' remote history files.
    ///
    /// The host-scoped counterpart to [`add_history`](Self::add_history), for a
    /// flow whose work reached some of the group but not all of it. The
    /// group-wide fan-out is the right default for an op whose command map
    /// covers every enabled host, but `prepare` builds a per-host map and
    /// deliberately drops a host whose release key does not resolve or whose
    /// template does not render — and that same host is then failed with
    /// "nothing was installed". Writing it a `:prepare:` row anyway would put a
    /// false entry in `/var/log/mtui.log`, which is an interop contract other
    /// tools read (#407).
    ///
    /// `hosts` is matched against [`Target::hostname`]; a name that is not in
    /// the group is ignored, and the per-target
    /// [`enabled`](mtui_types::enums::TargetState) check still applies on top.
    pub async fn add_history_for(&mut self, hosts: &BTreeSet<String>, fields: &[String]) {
        let (is_repl, max_parallel) = (self.is_repl, self.max_parallel);
        actions::run_fanout(
            &mut self.data,
            is_repl,
            max_parallel,
            Some("add_history"),
            |t| hosts.contains(t.hostname()),
            |t| {
                let fields = fields.to_vec();
                Box::pin(async move { t.add_history(&fields).await }) as actions::BoxTargetFut<'_>
            },
        )
        .await;
    }

    /// Queries every host's installed package versions concurrently.
    ///
    /// The I/O phase shared by [`package_check`](Self::package_check) and the
    /// downgrade verdict: fans [`Target::query_versions`] out through the shared
    /// `run_fanout` primitive in parallel, so the
    /// pure per-package bookkeeping that follows never blocks on I/O.
    pub async fn query_versions(&mut self) {
        self.query_versions_where(|_t| true).await;
    }

    /// [`query_versions`](Self::query_versions) restricted to `names`,
    /// otherwise identical. A name not in the group is ignored.
    pub async fn query_versions_selected(&mut self, names: &BTreeSet<String>) {
        self.query_versions_where(|t| names.contains(t.hostname()))
            .await;
    }

    /// Shared implementation for [`query_versions`](Self::query_versions),
    /// [`query_versions_selected`](Self::query_versions_selected) and
    /// [`package_check`](Self::package_check)'s I/O phase.
    async fn query_versions_where<S>(&mut self, select: S)
    where
        S: FnMut(&Target) -> bool,
    {
        let (is_repl, max_parallel) = (self.is_repl, self.max_parallel);
        actions::run_fanout(
            &mut self.data,
            is_repl,
            max_parallel,
            Some("query_versions"),
            select,
            |t| Box::pin(async move { t.query_versions().await }) as actions::BoxTargetFut<'_>,
        )
        .await;
    }

    pub async fn package_check(&mut self, post: bool) {
        self.package_check_where(post, |_t| true).await;
    }

    /// [`package_check`](Self::package_check) restricted to `names`, otherwise
    /// identical.
    ///
    /// For a flow that has already excluded a host from the work it is about
    /// to do: that host draws no `query_versions` command and its packages'
    /// `before`/`after` stay untouched, so it never earns an update-sanity
    /// warning for work it never received. A name not in the group is
    /// ignored.
    pub async fn package_check_selected(&mut self, post: bool, names: &BTreeSet<String>) {
        self.package_check_where(post, |t| names.contains(t.hostname()))
            .await;
    }

    /// Shared implementation for [`package_check`](Self::package_check) /
    /// [`package_check_selected`](Self::package_check_selected): `select`
    /// scopes both the I/O fan-out and the pure before/after fold below it.
    async fn package_check_where<S>(&mut self, post: bool, mut select: S)
    where
        S: FnMut(&Target) -> bool,
    {
        // Phase 1 (I/O): query the selected hosts' installed versions
        // concurrently, through the shared fan-out primitive.
        self.query_versions_where(&mut select).await;

        // Phase 2 (pure): fold each selected host's queried versions into its
        // packages' before/after fields and emit the update-sanity warnings.
        // No I/O, so this runs sequentially over the group (order-independent).
        for target in self.data.values_mut().filter(|t| select(t)) {
            let hostname = target.hostname().to_owned();

            let mut not_installed: Vec<String> = Vec::new();
            let mut unchecked: Vec<String> = Vec::new();
            for pkg in target.packages_mut() {
                let required = pkg.required().cloned();
                let current_check = pkg.current_check().clone();
                if post {
                    pkg.set_after_check(current_check);
                } else {
                    pkg.set_before_check(current_check);
                }
                let before = pkg.before().cloned();
                let after = if post { pkg.after().cloned() } else { None };

                match pkg.before_check() {
                    VersionCheck::NotInstalled => not_installed.push(pkg.name.clone()),
                    VersionCheck::NotChecked => unchecked.push(pkg.name.clone()),
                    VersionCheck::Installed(before_v) => {
                        if let Some(req) = &required
                            && before_v >= req
                        {
                            tracing::warn!(
                                host = %hostname, package = %pkg.name,
                                installed = %before_v, required = %req,
                                "package is too recent"
                            );
                        }
                    }
                }

                if let (Some(a), Some(b)) = (&after, &before)
                    && a == b
                {
                    tracing::warn!(
                        host = %hostname, package = %pkg.name, version = %a,
                        "package was not updated"
                    );
                }
                if let (Some(a), Some(req)) = (&after, &required)
                    && a < req
                {
                    tracing::warn!(
                        host = %hostname, package = %pkg.name,
                        installed = %a, required = %req,
                        "package does not match required version"
                    );
                }
            }

            if !not_installed.is_empty() {
                tracing::warn!(
                    host = %hostname, packages = %not_installed.join(", "),
                    "these packages are missing"
                );
            }
            if !unchecked.is_empty() {
                tracing::warn!(
                    host = %hostname, packages = %unchecked.join(", "),
                    "the version query never answered for these packages"
                );
            }
        }
    }

    /// Acquires the shared operation lock across every host in the group.
    ///
    /// For each host, if it is already
    /// locked by another owner, log a warning (with the lock's timestamp, owner
    /// and any comment) and mark the group as partially contended; otherwise
    /// take the lock. If any host was skipped, release the locks we did take
    /// (best-effort) and return [`HostError::HostsLocked`] so the caller aborts — the
    /// group is not fully owned by this process.
    ///
    /// **Fails closed**: success (`Ok`) means *every* host is verifiably locked
    /// by this process. Any per-host failure marks the group contended — a
    /// foreign lock, a `TargetLocked` contention on acquire, or an
    /// SFTP/transport error reading the lock state or writing the lockfile.
    /// A host whose state we cannot even read is treated as "not ours".
    ///
    /// # Errors
    ///
    /// Returns [`HostError::HostsLocked`] when one or more hosts were locked by
    /// another owner or could not be locked/read.
    pub async fn update_lock(&mut self) -> Result<()> {
        self.update_lock_where(None).await
    }

    /// Acquires the shared operation lock on only the named hosts, otherwise
    /// identical to [`update_lock`](Self::update_lock) — fail-closed included,
    /// and the best-effort release on abort covers exactly the same subset.
    ///
    /// For a flow that has already excluded a host from the work it is about to
    /// do. `update_lock` fails closed on *any* member, so one excluded host
    /// whose lock is contended or unreadable aborts the operation for every
    /// peer that is still eligible. A name not in the group is ignored.
    ///
    /// # Errors
    ///
    /// As [`update_lock`](Self::update_lock), restricted to `names`.
    pub async fn update_lock_selected(&mut self, names: &BTreeSet<String>) -> Result<()> {
        self.update_lock_where(Some(names)).await
    }

    /// Shared implementation for [`update_lock`](Self::update_lock) /
    /// [`update_lock_selected`](Self::update_lock_selected): `None` is the whole
    /// group.
    async fn update_lock_where(&mut self, names: Option<&BTreeSet<String>>) -> Result<()> {
        use std::sync::Mutex;

        let select = |t: &Target| names.is_none_or(|n| n.contains(t.hostname()));

        // Probe-and-acquire concurrently across the group via the shared
        // fan-out. Each host's probe+acquire is self-contained and
        // order-independent; a skipped host pushes its reason onto the shared
        // `reasons` list. The per-host lock wire semantics are unchanged —
        // only the fan-out is now concurrent (Contract preserved).
        let reasons: Mutex<Vec<LockRefusal>> = Mutex::new(Vec::new());
        let (is_repl, max_parallel) = (self.is_repl, self.max_parallel);
        actions::run_fanout(
            &mut self.data,
            is_repl,
            max_parallel,
            Some("update_lock"),
            select,
            |target| {
                let reasons = &reasons;
                Box::pin(async move {
                    // Load the lock (is_locked) before reading ownership;
                    // is_mine requires a prior load and is order-sensitive. A
                    // read failure (fail-closed load) means the host's state is
                    // unknown — treat it as a skip rather than assuming free.
                    let locked = match target.is_locked().await {
                        Ok(v) => v,
                        Err(e) => {
                            let host = target.hostname().to_owned();
                            tracing::warn!(host = %host, error = %e, "update_lock: lock state unreadable; skipping");
                            reasons.lock().expect("reasons mutex").push(LockRefusal { host, reason: format!("lock state unreadable: {e}") });
                            return;
                        }
                    };
                    let foreign = locked && target.lock_mut().is_some_and(|l| l.held_elsewhere());
                    if foreign {
                        let hostname = target.hostname().to_owned();
                        let lock = target.lock_mut().expect("foreign implies a built lock");
                        let time = lock.time().await.unwrap_or_default();
                        let by = lock.locked_by().await.unwrap_or_default();
                        let comment = lock.comment().await.unwrap_or_default();
                        tracing::warn!(
                            host = %hostname, since = %time, by = %by,
                            "host is locked; skipping"
                        );
                        if !comment.is_empty() {
                            tracing::info!(host = %hostname, %by, %comment, "lock comment");
                        }
                        reasons.lock().expect("reasons mutex").push(LockRefusal { host: hostname, reason: format!("held by {by} since {time}") });
                    } else {
                        // Any failure to acquire — contention or an SFTP/transport
                        // error — means we do NOT own this host, so the whole
                        // group must abort. Push a reason on every error, not
                        // just `TargetLocked`.
                        match target.lock("").await {
                            Ok(()) => {}
                            Err(HostError::TargetLocked(msg)) => {
                                let host = target.hostname().to_owned();
                                tracing::debug!(host = %host, %msg, "update_lock: held by another owner");
                                reasons.lock().expect("reasons mutex").push(LockRefusal { host, reason: msg });
                            }
                            Err(e) => {
                                let host = target.hostname().to_owned();
                                tracing::warn!(host = %host, error = %e, "update_lock: lock failed");
                                reasons.lock().expect("reasons mutex").push(LockRefusal { host, reason: e.to_string() });
                            }
                        }
                    }
                }) as actions::BoxTargetFut<'_>
            },
        )
        .await;

        let mut reasons = reasons.into_inner().expect("reasons mutex");
        if !reasons.is_empty() {
            // Release the locks we did take, best-effort (concurrently), then
            // signal the abort. Sort first: the fan-out is concurrent, so
            // collection order is nondeterministic; by the rendered line, the
            // order the message has always had.
            reasons.sort_by_cached_key(ToString::to_string);
            let _ = self.unlock_collecting(select).await;
            return Err(HostError::HostsLocked(reasons));
        }
        Ok(())
    }

    /// Reboots only the named hosts and reconnects each, verifying the reboot.
    ///
    /// * capture each host's `boot_id` *before* rebooting,
    /// * dispatch `command` fire-and-forget on every host (the reboot drops the
    ///   connection),
    /// * reconnect each host (sorted) with the connection's retry + backoff,
    /// * verify each host's boot id changed (see
    ///   `verify_reboot`),
    /// * if `relock_comment` is non-empty, re-apply the lock across the group —
    ///   a reboot clears `/var/lock` (tmpfs), so an active lock (e.g. a Product
    ///   Increment testing lock) must be re-asserted to survive.
    ///
    /// Works for both transactional and non-transactional hosts. A no-op when
    /// the group is empty.
    ///
    /// Returns each host's reboot outcome keyed by hostname, mirroring
    /// [`close`](Self::close): `Ok(())` when the host rebooted (boot id changed,
    /// or could not be confirmed) and reconnected; `Err(HostError)` when the
    /// reconnect failed or the boot id was **unchanged** (the host did not
    /// actually reboot). A reconnect failure takes precedence over a later
    /// boot-id verdict for the same host.
    ///
    /// The boot-id snapshot, reboot, reconnect, and verify phases all restrict to
    /// hosts in `names`; the post-reboot relock re-applies only to that subset.
    /// The returned [`RebootReport`] carries the outcome map — an entry for
    /// every named host that exists in the group (unknown names are silently
    /// skipped, like the whole-group fan-out) — plus the holds the reboot
    /// wiped that could not be re-taken. Honours the command's `-t/--target`
    /// selection so an operator never reboots hosts they did not ask for.
    pub async fn reboot_selected(
        &mut self,
        command: &str,
        relock_comment: &str,
        names: &std::collections::BTreeSet<String>,
    ) -> RebootReport {
        self.reboot_where(command, relock_comment, |t| names.contains(t.hostname()))
            .await
    }

    /// Snapshots this session's `/var/lock` holds for the selected hosts, so
    /// the reboot paths can re-apply exactly what the reboot wiped.
    /// `reboot_where` snapshots *before* its relock phase overwrites the
    /// in-memory record.
    fn snapshot_holds<S>(&self, select: &S) -> BTreeMap<String, HeldHolds>
    where
        S: Fn(&Target) -> bool,
    {
        self.data
            .values()
            .filter(|t| select(t))
            .map(|t| {
                (
                    t.hostname().to_owned(),
                    HeldHolds {
                        op: t.held_lock_comment(),
                        pool: t.held_pool_comment(),
                    },
                )
            })
            .collect()
    }

    /// Re-applies the holds a reboot wiped (`/var/lock` lives on tmpfs): for
    /// every selected host whose reconnect succeeded, re-take the operation
    /// lock and pool claim recorded in `held`.
    ///
    /// Re-taking is idempotent and never overwrites someone else's lock, so
    /// the gate is the reconnect — not the verified reboot. Hosts whose
    /// reconnect failed keep their outcome and their untouched holds. A hold
    /// the re-take proves gone — taken by someone else in the gap — is
    /// collected into `lost` (and its in-memory record dropped, so a later
    /// plain `unlock` stops claiming it); it never fails the run. A re-take
    /// that fails with a transport error, or finds a corrupt line, is
    /// collected into `lost` too — `/var/lock` may hold anything, so the
    /// host may be unlocked while the record says held — but its record is
    /// kept: the hold may still be ours, and dropping a corrupt line would
    /// strand it under a later plain `unlock`'s skip. A host that held
    /// nothing is untouched.
    async fn reapply_holds<S>(
        data: &mut BTreeMap<String, Target>,
        is_repl: bool,
        max_parallel: usize,
        select: &S,
        reconnected: &std::sync::Mutex<BTreeSet<String>>,
        held: &BTreeMap<String, HeldHolds>,
        lost: &std::sync::Mutex<Vec<LostHold>>,
    ) where
        S: Fn(&Target) -> bool + Send + Sync,
    {
        actions::run_fanout(data, is_repl, max_parallel, Some("relock"), select, |t| {
            let (held, lost, reconnected) = (held, lost, reconnected);
            Box::pin(async move {
                if !reconnected.lock().unwrap().contains(t.hostname()) {
                    return;
                }
                let Some(HeldHolds { op, pool }) = held.get(t.hostname()) else {
                    return;
                };
                if let Some(comment) = op {
                    match t.lock(comment).await {
                        Ok(()) => {}
                        Err(HostError::TargetLocked(reason)) => {
                            record_hold_loss(
                                t,
                                lost,
                                LostHoldKind::OperationLock,
                                comment.clone(),
                                reason,
                                LostHoldProof::Proven,
                            );
                        }
                        Err(e) => {
                            record_hold_loss(
                                t,
                                lost,
                                LostHoldKind::OperationLock,
                                comment.clone(),
                                format!("{e}; the host may be unlocked"),
                                LostHoldProof::Unproven,
                            );
                        }
                    }
                }
                if let Some(comment) = pool {
                    match t.pool_claim(comment).await {
                        Ok(true) => {}
                        Ok(false) => {
                            let owner = t.loaded_pool_owner();
                            record_hold_loss(
                                t,
                                lost,
                                LostHoldKind::PoolClaim,
                                comment.clone(),
                                if owner.by.is_empty() {
                                    "pool claim held by another template".to_owned()
                                } else {
                                    format!("pool claim held by {} since {}", owner.by, owner.since)
                                },
                                LostHoldProof::Proven,
                            );
                        }
                        Err(e) => {
                            record_hold_loss(
                                t,
                                lost,
                                LostHoldKind::PoolClaim,
                                comment.clone(),
                                format!("{e}; the host may be unlocked"),
                                LostHoldProof::Unproven,
                            );
                        }
                    }
                }
            }) as actions::BoxTargetFut<'_>
        })
        .await;
    }

    /// Shared implementation behind [`reboot_selected`](Self::reboot_selected):
    /// the `select` predicate is handed to each
    /// [`run_fanout`](super::actions::run_fanout)
    /// phase (and to the relock).
    async fn reboot_where<S>(
        &mut self,
        command: &str,
        relock_comment: &str,
        select: S,
    ) -> RebootReport
    where
        S: Fn(&Target) -> bool + Send + Sync,
    {
        use std::sync::Mutex;

        if self.data.is_empty() {
            tracing::info!("No hosts to reboot");
            return RebootReport::default();
        }
        let names: Vec<String> = self
            .data
            .values()
            .filter(|t| select(t))
            .map(|t| t.hostname().to_owned())
            .collect();
        if names.is_empty() {
            tracing::info!("No selected hosts to reboot");
            return RebootReport::default();
        }
        tracing::info!(hosts = %names.join(", "), "Rebooting");
        let (is_repl, max_parallel) = (self.is_repl, self.max_parallel);

        // Snapshot this session's holds before the reboot wipes `/var/lock`
        // — and before the relock below overwrites the in-memory record.
        // Only hosts whose reconnect succeeds get their holds re-applied
        // after.
        let held = self.snapshot_holds(&select);

        // Phase 1: record boot ids before rebooting (concurrently), so we can
        // confirm a fresh boot afterwards.
        let old_boot_ids: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());
        actions::run_fanout(
            &mut self.data,
            is_repl,
            max_parallel,
            Some("boot_id"),
            &select,
            |t| {
                let old_boot_ids = &old_boot_ids;
                Box::pin(async move {
                    let id = t.boot_id().await;
                    old_boot_ids
                        .lock()
                        .unwrap()
                        .insert(t.hostname().to_owned(), id);
                }) as actions::BoxTargetFut<'_>
            },
        )
        .await;
        let old_boot_ids = old_boot_ids.into_inner().unwrap();

        // Per-host outcome, collected across the dispatch + reconnect + verify
        // phases so the returned map is deterministic regardless of completion
        // order (as in `close`). Earliest phase wins: a reboot that could not be
        // dispatched takes precedence over a reconnect failure, which in turn
        // takes precedence over the verify phase — each later verdict is a
        // consequence of the earlier failure rather than an independent one.
        let outcomes: Mutex<BTreeMap<String, Result<()>>> = Mutex::new(BTreeMap::new());

        // Phase 2: fire the reboot on every host (it drops the connection). A
        // dispatch that fails leaves the session live, so phase 3's reconnect
        // would succeed trivially and the host would report a clean reboot it
        // never received.
        actions::run_fanout(
            &mut self.data,
            is_repl,
            max_parallel,
            Some("reboot"),
            &select,
            |t| {
                let command = command.to_owned();
                let outcomes = &outcomes;
                Box::pin(async move {
                    if let Err(e) = t.reboot(&command).await {
                        outcomes
                            .lock()
                            .unwrap()
                            .insert(t.hostname().to_owned(), Err(e));
                    }
                }) as actions::BoxTargetFut<'_>
            },
        )
        .await;

        // Phase 3: reconnect every host (concurrently) with retry + backoff.
        // The re-apply gate reads this set, not the verified outcomes: a
        // host that came back holds a wiped `/var/lock` whether or not its
        // boot id later verified, and re-taking is idempotent.
        let reconnected: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
        actions::run_fanout(
            &mut self.data,
            is_repl,
            max_parallel,
            Some("reconnect"),
            &select,
            |t| {
                let outcomes = &outcomes;
                let reconnected = &reconnected;
                Box::pin(async move {
                    let hostname = t.hostname().to_owned();
                    let retry = t.reboot_retries();
                    let outcome = match t.reconnect(retry, true).await {
                        Ok(()) => {
                            tracing::info!(host = %hostname, "is back up");
                            reconnected.lock().unwrap().insert(hostname.clone());
                            Ok(())
                        }
                        Err(e) => {
                            tracing::error!(host = %hostname, error = %e, "reconnect after reboot failed");
                            Err(e)
                        }
                    };
                    let mut map = outcomes.lock().unwrap();
                    // As in `reboot_transactional`: a failed reconnect is the
                    // only direct evidence about reachability and outranks
                    // phase 2's dispatch diagnosis, but a *successful* one must
                    // not erase a dispatch failure — that reconnect succeeded
                    // only because the session was never torn down.
                    match (&outcome, map.get(&hostname)) {
                        (Err(_), _) | (Ok(()), None) => {
                            map.insert(hostname, outcome);
                        }
                        (Ok(()), Some(_)) => {}
                    }
                }) as actions::BoxTargetFut<'_>
            },
        )
        .await;

        // Phase 4: verify each host's boot id changed (concurrently). Only a host
        // that reconnected cleanly can be downgraded here — a reconnect failure
        // already recorded above is the more fundamental error and is preserved.
        actions::run_fanout(
            &mut self.data,
            is_repl,
            max_parallel,
            Some("verify_reboot"),
            &select,
            |t| {
                let old = old_boot_ids.get(t.hostname()).cloned().unwrap_or_default();
                let outcomes = &outcomes;
                Box::pin(async move {
                    let hostname = t.hostname().to_owned();
                    let new_boot_id = t.boot_id().await;
                    if Self::verify_boot_id(&hostname, &old, &new_boot_id).is_err() {
                        let mut map = outcomes.lock().unwrap();
                        // Preserve an earlier failure; only mark a host that got
                        // this far cleanly as never having rebooted.
                        if !matches!(map.get(&hostname), Some(Err(_))) {
                            map.insert(
                                hostname.clone(),
                                Err(HostError::RebootDidNotHappen { host: hostname }),
                            );
                        }
                    }
                }) as actions::BoxTargetFut<'_>
            },
        )
        .await;

        if !relock_comment.is_empty() {
            tracing::info!("Re-applying lock after reboot");
            // Re-lock only the hosts that were rebooted (a reboot clears
            // `/var/lock`); a targeted reboot must not touch unselected hosts.
            // Hosts that already hold an operation lock are re-taken by phase
            // 5 with loss reporting, so stamping the relock here too would be
            // an extra SFTP write and a brief wrong stamp before the recorded
            // hold overwrites it. Skipping every held host keeps the outcome
            // the same — the reservation still wins — without the transient.
            let relock: std::collections::BTreeSet<String> = names
                .iter()
                .filter(|h| held.get(h.as_str()).is_none_or(|holds| holds.op.is_none()))
                .cloned()
                .collect();
            if !relock.is_empty() {
                let _ = self.lock_selected(relock_comment, &relock).await;
            }
        }

        // Phase 5: re-apply the holds the reboot wiped, exactly as recorded
        // above, for every host whose reconnect succeeded. A reservation or
        // pool claim held before the reboot is gone with `/var/lock`; a host
        // that failed to reconnect keeps its outcome and its untouched holds.
        // A hold that could not be re-taken lands in `lost_holds` for
        // the caller to report; it never fails the run.
        let lost: Mutex<Vec<LostHold>> = Mutex::new(Vec::new());
        Self::reapply_holds(
            &mut self.data,
            is_repl,
            max_parallel,
            &select,
            &reconnected,
            &held,
            &lost,
        )
        .await;

        RebootReport {
            outcomes: outcomes.into_inner().unwrap(),
            lost_holds: lost.into_inner().unwrap(),
        }
    }

    /// Reboots the *transactional* hosts named in `reboot` and reconnects each.
    ///
    /// Transactional hosts contribute a
    /// per-host reboot command from the operation's doer. Each is dispatched
    /// fire-and-forget, then reconnected (sorted) with the connection's retry +
    /// backoff, with the same boot-id snapshot and verification
    /// [`reboot`](Self::reboot) performs. A no-op when the map is empty.
    ///
    /// Returns each named host's outcome plus the holds the reboot wiped
    /// that could not be re-taken, with the same phase structure as the
    /// selected-host reboot: `Err(HostError)` when the reboot is
    /// known to have failed, `Ok(())` otherwise. Note `Ok(())` is "nothing
    /// contradicted it", not proof: an unreadable boot id (see the
    /// `verify_boot_id` step) leaves the host unverified and
    /// passing, logged at WARN — failing open here beats reverting a fleet on a
    /// probe that timed out. A caller that discards this map
    /// cannot tell a transactional host whose snapshot never activated from one
    /// that came back healthy.
    ///
    /// Three distinct failures are recorded, and the *cause* matters to the
    /// caller because only two of them leave a repairable host:
    ///
    /// * [`RebootNotDispatched`](HostError::RebootNotDispatched) — the command
    ///   never reached the host. It is still up, on the old snapshot.
    /// * [`RebootDidNotHappen`](HostError::RebootDidNotHappen) — it answered
    ///   with an unchanged boot id, so it never went down. Still up, new
    ///   snapshot inert.
    /// * [`ReconnectFailed`](HostError::ReconnectFailed) — it went away and did
    ///   not come back. Unreachable.
    ///
    /// Earliest phase wins: a host that could not be sent the reboot is
    /// reported as such rather than as whatever the later phases make of it,
    /// since those verdicts are consequences of the first failure.
    async fn reboot_transactional(&mut self, reboot: &BTreeMap<String, String>) -> RebootReport {
        use std::sync::Mutex;

        if reboot.is_empty() {
            return RebootReport::default();
        }
        // The single predicate every phase below shares. A **disabled** host is
        // skipped by all of them: `plans()` resolves a plan per target
        // regardless of state, so a disabled transactional host reaches this
        // map -- but it was excluded from the command fan-out, so it staged no
        // snapshot and there is nothing to activate. Rebooting it anyway
        // restarts a machine the operator deliberately took out of the run.
        //
        // Skipping it in only *some* phases would be worse than not skipping it
        // at all: the boot-id probes would then read the same id twice and
        // report a host that "never rebooted" -- which `update` reads as still
        // reachable, and routes a rollback on.
        let selected = |t: &Target| {
            reboot.contains_key(t.hostname())
                && t.state() != mtui_types::enums::TargetState::Disabled
        };
        let mut names: Vec<&String> = reboot.keys().collect();
        names.sort();
        tracing::info!(
            hosts = %names.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", "),
            "Rebooting transactional hosts"
        );
        let (is_repl, max_parallel) = (self.is_repl, self.max_parallel);

        // Snapshot this session's holds before the reboot wipes `/var/lock`.
        // Only hosts whose reconnect succeeds get their holds re-applied
        // after.
        let held = self.snapshot_holds(&selected);

        let outcomes: Mutex<BTreeMap<String, Result<()>>> = Mutex::new(BTreeMap::new());

        // Phase 1: record each host's boot id before rebooting, so phase 4 can
        // tell a real reboot from one that was accepted and silently did
        // nothing. Mirrors `reboot`, which has always done this.
        let old_boot_ids: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());
        actions::run_fanout(
            &mut self.data,
            is_repl,
            max_parallel,
            Some("boot_id"),
            &selected,
            |t| {
                let old_boot_ids = &old_boot_ids;
                Box::pin(async move {
                    let id = t.boot_id().await;
                    old_boot_ids
                        .lock()
                        .unwrap()
                        .insert(t.hostname().to_owned(), id);
                }) as actions::BoxTargetFut<'_>
            },
        )
        .await;
        let old_boot_ids = old_boot_ids.into_inner().unwrap();

        // Phase 2: fire the reboot on every named host (it drops the
        // connection). A dispatch that fails is recorded here: it leaves the
        // session live, so phase 3's reconnect would otherwise succeed
        // trivially and the host would report a clean reboot it never got.
        actions::run_fanout(
            &mut self.data,
            is_repl,
            max_parallel,
            Some("reboot"),
            &selected,
            |t| {
                let command = reboot.get(t.hostname()).cloned().unwrap_or_default();
                let outcomes = &outcomes;
                Box::pin(async move {
                    if let Err(e) = t.reboot(&command).await {
                        outcomes
                            .lock()
                            .unwrap()
                            .insert(t.hostname().to_owned(), Err(e));
                    }
                }) as actions::BoxTargetFut<'_>
            },
        )
        .await;

        // Phase 3: reconnect each host once it is back up. The re-apply gate
        // reads this set (a host that came back holds a wiped `/var/lock`).
        let reconnected: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
        actions::run_fanout(
            &mut self.data,
            is_repl,
            max_parallel,
            Some("reconnect"),
            &selected,
            |t| {
                let outcomes = &outcomes;
                let reconnected = &reconnected;
                Box::pin(async move {
                    let hostname = t.hostname().to_owned();
                    let retry = t.reboot_retries();
                    let outcome = match t.reconnect(retry, true).await {
                        Ok(()) => {
                            tracing::info!(host = %hostname, "is back up");
                            reconnected.lock().unwrap().insert(hostname.clone());
                            Ok(())
                        }
                        Err(e) => {
                            tracing::error!(host = %hostname, error = %e, "reconnect after reboot failed");
                            Err(e)
                        }
                    };
                    let mut map = outcomes.lock().unwrap();
                    // Precedence is deliberately *not* plain earliest-wins.
                    //
                    // A failed reconnect is the only direct evidence anyone
                    // gathers about reachability, and reachability is what
                    // decides whether the caller runs a destructive rollback.
                    // So it outranks phase 2's dispatch diagnosis: a
                    // link that died before the dispatch produces a `Transport`
                    // error there, which would otherwise claim the host is
                    // still up and send every patched host into a rollback on
                    // behalf of a machine nothing can reach.
                    //
                    // A *successful* reconnect must not overwrite a dispatch
                    // failure, though — that is the trivially-succeeding
                    // reconnect this whole change exists to catch.
                    match (&outcome, map.get(&hostname)) {
                        (Err(_), _) | (Ok(()), None) => {
                            map.insert(hostname, outcome);
                        }
                        (Ok(()), Some(_)) => {}
                    }
                }) as actions::BoxTargetFut<'_>
            },
        )
        .await;

        // Phase 4: confirm each host's boot id actually changed. Only a host
        // that got this far cleanly can be downgraded here — an earlier failure
        // is the more fundamental one and is preserved.
        actions::run_fanout(
            &mut self.data,
            is_repl,
            max_parallel,
            Some("verify_reboot"),
            &selected,
            |t| {
                let old = old_boot_ids.get(t.hostname()).cloned().unwrap_or_default();
                let outcomes = &outcomes;
                Box::pin(async move {
                    let hostname = t.hostname().to_owned();
                    let new_boot_id = t.boot_id().await;
                    if Self::verify_boot_id(&hostname, &old, &new_boot_id).is_err() {
                        let mut map = outcomes.lock().unwrap();
                        if !matches!(map.get(&hostname), Some(Err(_))) {
                            map.insert(
                                hostname.clone(),
                                Err(HostError::RebootDidNotHappen { host: hostname }),
                            );
                        }
                    }
                }) as actions::BoxTargetFut<'_>
            },
        )
        .await;

        // Phase 5: re-apply the holds the reboot wiped for reconnected hosts;
        // a hold that could not be re-taken lands in `lost_holds`.
        let lost: Mutex<Vec<LostHold>> = Mutex::new(Vec::new());
        Self::reapply_holds(
            &mut self.data,
            is_repl,
            max_parallel,
            &selected,
            &reconnected,
            &held,
            &lost,
        )
        .await;
        RebootReport {
            outcomes: outcomes.into_inner().unwrap(),
            lost_holds: lost.into_inner().unwrap(),
        }
    }

    /// Decides whether `hostname`'s boot id confirms a reboot, logging as before.
    ///
    /// A pure
    /// (I/O-free) comparison so the boot-id read can fan out concurrently in
    /// [`reboot`](Self::reboot) and this just decides on the two values.
    /// `/proc/sys/kernel/random/boot_id` is regenerated on every boot, so an
    /// unchanged value means the host did not actually reboot.
    ///
    /// Returns the per-host verdict for the [`reboot`](Self::reboot) outcome map:
    ///
    /// * an **unchanged** non-empty id is a definite failure (`Err`) — the host
    ///   did not reboot (still logged at ERROR);
    /// * a **missing** (empty) old or new id is *not* a failure (`Ok`) — the
    ///   read could not confirm the reboot either way (still logged at WARN),
    ///   so it does not mark the host failed;
    /// * a **changed** id is success (`Ok`).
    fn verify_boot_id(
        hostname: &str,
        old_boot_id: &str,
        new_boot_id: &str,
    ) -> std::result::Result<(), String> {
        if old_boot_id.is_empty() || new_boot_id.is_empty() {
            tracing::warn!(host = %hostname, "could not read boot id to confirm the reboot");
            Ok(())
        } else if old_boot_id == new_boot_id {
            tracing::error!(
                host = %hostname, boot_id = %new_boot_id,
                "boot id unchanged after reboot -- the host may not have rebooted"
            );
            Err("boot id unchanged after reboot -- the host may not have rebooted".to_owned())
        } else {
            Ok(())
        }
    }
}

/// Drops the size and truncation report from a per-host read outcome.
fn bytes_only(
    outcomes: BTreeMap<String, std::result::Result<SftpRead, String>>,
) -> BTreeMap<String, std::result::Result<Vec<u8>, String>> {
    outcomes
        .into_iter()
        .map(|(host, res)| (host, res.map(|read| read.bytes)))
        .collect()
}

/// Classifies a reboot failure for the [`OperationGroup`] seam.
///
/// An unrecognised error is reported as
/// [`Unreachable`](RebootFailureCause::Unreachable) deliberately: that is the
/// arm that *suppresses* the automatic rollback, and the rollback downgrade is
/// destructive enough that it should not be triggered by an error nobody has
/// classified. The host is still named in the failure either way.
fn reboot_failure_cause(err: &HostError) -> RebootFailureCause {
    match err {
        HostError::RebootNotDispatched { .. } => RebootFailureCause::NotDispatched,
        HostError::RebootDidNotHappen { .. } => RebootFailureCause::NotRebooted,
        _ => RebootFailureCause::Unreachable,
    }
}

/// Drives the install/uninstall [`Operation`](super::operation::Operation)
/// template against this group.
///
/// This is the concrete binding of the object-safe [`OperationGroup`] seam
/// declared in [`operation`](super::operation): it resolves each target's per-role
/// [`Doer`](super::operation::Doer) / [`Check`](super::operation::Check) through
/// the injected [`PlanProvider`], and delegates command/reboot fan-out to
/// [`HostsGroup::run`] via a [`Command::PerHost`] map.
///
/// ## Lock + reboot lifecycle
///
/// `update_lock` / `unlock` / `reboot` delegate to the inherent
/// [`HostsGroup`] methods, which fan the per-host operation lock
/// (`/var/lock/mtui.lock`) and the reboot/reconnect lifecycle out across the
/// group over each [`Target`]'s connect-time
/// [`TargetLock`](super::TargetLock). `update_lock` returns
/// [`HostError::HostsLocked`] if any host is locked by another owner (after
/// releasing the locks it took), which the template surfaces to abort the run.
#[async_trait::async_trait]
impl OperationGroup for HostsGroup {
    fn plans(&mut self, role: &str) -> std::result::Result<Vec<HostPlan>, HostError> {
        let provider = self
            .plan_provider
            .as_ref()
            .ok_or(HostError::NoPlanProvider)?
            .clone();

        let mut plans = Vec::with_capacity(self.data.len());
        for target in self.data.values() {
            // The registry lookup is keyed on `Target::workflow_key`. A host
            // without one (an unknown / unparsed system, or an undecided root
            // mode) surfaces as the role's Missing*Error.
            let (release, transactional) = target.workflow_key().ok_or_else(|| {
                let release = target.system().get_release().unwrap_or_default();
                match role {
                    "uninstaller" => HostError::MissingUninstaller { release },
                    "updater" => HostError::MissingUpdater { release },
                    "preparer" => HostError::MissingPreparer { release },
                    "downgrader" => HostError::MissingDowngrader { release },
                    _ => HostError::MissingInstaller { release },
                }
            })?;
            let doer = provider.doer(role, &release, transactional)?;
            let check = provider.check(role, &release, transactional);
            plans.push(HostPlan {
                hostname: target.hostname().to_owned(),
                transactional,
                doer,
                check,
            });
        }
        Ok(plans)
    }

    async fn update_lock(&mut self) -> Result<()> {
        HostsGroup::update_lock(self).await
    }

    async fn run(&mut self, commands: HostCommandMap) {
        let map: BTreeMap<String, String> = commands.into_iter().collect();
        HostsGroup::run(self, Command::PerHost(map)).await;
    }

    async fn add_history(&mut self, fields: &[String]) {
        HostsGroup::add_history(self, fields).await;
    }

    fn last_output(&self, hostname: &str) -> Option<super::operation::HostOutput> {
        let target = self.data.get(hostname)?;
        Some(super::operation::HostOutput {
            stdout: target.lastout().to_owned(),
            stdin: target.lastin().to_owned(),
            stderr: target.lasterr().to_owned(),
            exitcode: target.lastexit().map_or(0, i32::from),
        })
    }

    async fn reboot(&mut self, reboot: HostCommandMap) -> RebootReport {
        // Only transactional hosts contribute reboot entries; the reboot is
        // fired fire-and-forget on each, then each is reconnected
        // (sorted) with the connection's retry + backoff.
        let map: BTreeMap<String, String> = reboot.into_iter().collect();
        HostsGroup::reboot_transactional(self, &map).await
    }

    async fn unlock(&mut self) -> BTreeMap<String, LockOutcome> {
        HostsGroup::unlock(self).await
    }
}

#[cfg(test)]
mod tests {
    use mtui_types::enums::TargetState;
    use mtui_types::hostlog::CommandLog;

    use super::*;
    use crate::connection::Connection;
    use crate::connection::MockConnection;
    use crate::target::TARGET_LOCK_PATH;

    fn echo(hostname: &str) -> MockConnection {
        MockConnection::new(hostname).with_default(CommandLog::new("", "ok", "", 0, 0))
    }

    fn tgt(hostname: &str, state: TargetState) -> Target {
        Target::with_connection(hostname, state, Box::new(echo(hostname)))
    }

    fn enabled(hostname: &str) -> Target {
        tgt(hostname, TargetState::Enabled)
    }

    /// The outcome the `1700000000:alice:4242:busy` lock fixture must produce:
    /// contention carries the owner out of the load the failure already did
    /// (#521), so a caller can name them.
    fn contended_by_alice() -> LockOutcome {
        LockOutcome::Contended(LockOwner {
            by: "alice".to_owned(),
            since: "Tuesday, 14.11.2023 22:13 UTC".to_owned(),
            ..Default::default()
        })
    }

    // --- construction / accessors ------------------------------------------

    #[test]
    fn new_keys_by_hostname_and_reports_names_sorted() {
        let g = HostsGroup::new(vec![enabled("h2"), enabled("h1")], true);
        assert_eq!(g.len(), 2);
        assert!(!g.is_empty());
        assert!(g.is_repl());
        // BTreeMap orders names deterministically.
        assert_eq!(g.names(), vec!["h1".to_owned(), "h2".to_owned()]);
        assert!(g.contains("h1"));
        assert!(!g.contains("nope"));
        assert!(g.get("h1").is_some());
        assert!(g.get("nope").is_none());
    }

    #[test]
    fn empty_group() {
        let g = HostsGroup::new(vec![], false);
        assert!(g.is_empty());
        assert_eq!(g.len(), 0);
        assert!(!g.is_repl());
        assert!(g.names().is_empty());
    }

    #[test]
    fn get_mut_and_targets_iter() {
        let mut g = HostsGroup::new(vec![enabled("h1")], true);
        assert!(g.get_mut("h1").is_some());
        assert!(g.get_mut("nope").is_none());
        assert_eq!(g.targets().count(), 1);
    }

    #[tokio::test]
    async fn run_honors_max_parallel_and_still_runs_every_host() {
        // With a small configured bound, a many-host command must still reach
        // every host (correctness under the bound). The peak-concurrency cap
        // itself is asserted deterministically on the `run_parallel` primitive
        // in `actions::tests`; here we prove the group forwards the bound and
        // does not drop hosts.
        let mocks: Vec<MockConnection> = (0..12).map(|i| echo(&format!("h{i:02}"))).collect();
        let handles: Vec<MockConnection> = mocks.to_vec();
        let targets: Vec<Target> = mocks
            .into_iter()
            .enumerate()
            .map(|(i, m)| {
                Target::with_connection(format!("h{i:02}"), TargetState::Enabled, Box::new(m))
            })
            .collect();
        let mut g = HostsGroup::new(targets, false);
        g.set_max_parallel(3);
        g.run("uptime").await;
        for (i, h) in handles.iter().enumerate() {
            assert_eq!(
                h.commands(),
                vec!["uptime".to_owned()],
                "h{i:02} should have run once"
            );
        }
    }

    // --- add / remove ------------------------------------------------------

    #[test]
    fn add_inserts_keyed_by_hostname() {
        let mut g = HostsGroup::new(vec![enabled("h1")], true);
        g.add(enabled("h2"));
        assert_eq!(g.names(), vec!["h1".to_owned(), "h2".to_owned()]);
        assert!(g.contains("h2"));
    }

    /// A no-op [`Prompter`] whose reader returns Enter without touching stdin.
    fn noop_prompter() -> crate::Prompter {
        crate::Prompter::new(std::sync::Arc::new(|_t: String| {
            Box::pin(async move { Ok(String::new()) })
                as std::pin::Pin<
                    Box<dyn std::future::Future<Output = std::io::Result<String>> + Send>,
                >
        }))
    }

    #[test]
    fn set_prompter_installs_timeout_prompt_on_all_members() {
        let mut g = HostsGroup::new(vec![enabled("h1"), enabled("h2")], true);
        assert!(!g.get("h1").unwrap().has_timeout_prompt());

        g.set_prompter(noop_prompter());

        assert!(g.get("h1").unwrap().has_timeout_prompt());
        assert!(g.get("h2").unwrap().has_timeout_prompt());
    }

    #[test]
    fn add_after_set_prompter_inherits_timeout_prompt() {
        let mut g = HostsGroup::new(vec![enabled("h1")], true);
        g.set_prompter(noop_prompter());
        // A host added (or merged) after the prompter was set still gets it, so a
        // split→run→restore round-trip never loses the interactive timeout prompt.
        g.add(enabled("h2"));
        assert!(g.get("h2").unwrap().has_timeout_prompt());
    }

    #[test]
    fn merge_carries_prompter_to_incoming_hosts() {
        let mut g = HostsGroup::new(vec![enabled("h1")], true);
        g.set_prompter(noop_prompter());
        let other = HostsGroup::new(vec![enabled("h2")], true);
        g.merge(other);
        assert!(g.get("h2").unwrap().has_timeout_prompt());
    }

    #[test]
    fn add_same_hostname_replaces_last_writer_wins() {
        let mut g = HostsGroup::new(vec![enabled("h1")], true);
        // A second target with the same hostname but disabled replaces the first.
        g.add(tgt("h1", TargetState::Disabled));
        assert_eq!(g.len(), 1);
        assert_eq!(g.get("h1").unwrap().state(), TargetState::Disabled);
    }

    #[test]
    fn remove_returns_target_and_drops_entry() {
        let mut g = HostsGroup::new(vec![enabled("h1"), enabled("h2")], true);
        let removed = g.remove("h1");
        assert!(removed.is_some());
        assert_eq!(removed.unwrap().hostname(), "h1");
        assert!(!g.contains("h1"));
        assert_eq!(g.names(), vec!["h2".to_owned()]);
    }

    #[test]
    fn remove_missing_is_none() {
        let mut g = HostsGroup::new(vec![enabled("h1")], true);
        assert!(g.remove("nope").is_none());
        assert_eq!(g.len(), 1);
    }

    // --- select ------------------------------------------------------------

    #[test]
    fn select_none_not_enabled_returns_whole_group() {
        let g = HostsGroup::new(vec![enabled("h1"), enabled("h2")], true);
        let sel = g.select(None, false).unwrap();
        assert_eq!(sel.names(), vec!["h1".to_owned(), "h2".to_owned()]);
        assert!(sel.is_repl());
    }

    #[test]
    fn select_none_enabled_drops_disabled() {
        let g = HostsGroup::new(vec![enabled("h1"), tgt("h2", TargetState::Disabled)], true);
        let sel = g.select(None, true).unwrap();
        assert_eq!(sel.names(), vec!["h1".to_owned()]);
    }

    #[test]
    fn select_by_name_returns_subset() {
        let g = HostsGroup::new(vec![enabled("h1"), enabled("h2"), enabled("h3")], true);
        let sel = g
            .select(Some(&["h1".to_owned(), "h3".to_owned()]), false)
            .unwrap();
        assert_eq!(sel.names(), vec!["h1".to_owned(), "h3".to_owned()]);
    }

    #[test]
    fn select_by_name_with_enabled_filters_disabled() {
        let g = HostsGroup::new(vec![enabled("h1"), tgt("h2", TargetState::Disabled)], true);
        let sel = g
            .select(Some(&["h1".to_owned(), "h2".to_owned()]), true)
            .unwrap();
        assert_eq!(sel.names(), vec!["h1".to_owned()]);
    }

    #[test]
    fn select_unknown_host_is_not_connected_error() {
        let g = HostsGroup::new(vec![enabled("h1")], true);
        // `HostsGroup` is not `Debug` (it owns `Box<dyn Connection>`), so match
        // the result explicitly instead of `unwrap_err`.
        match g.select(Some(&["ghost".to_owned()]), false) {
            Err(HostError::NotConnected { host }) => assert_eq!(host, "ghost"),
            other => panic!(
                "expected NotConnected error, got a group: {}",
                other.is_ok()
            ),
        }
    }

    // --- select_split / merge ----------------------------------------------

    #[test]
    fn select_split_by_name_returns_subset_and_remainder() {
        let g = HostsGroup::new(vec![enabled("h1"), enabled("h2"), enabled("h3")], true);
        let (sel, rem) = g.select_split(Some(&["h1".to_owned()]), true).unwrap();
        assert_eq!(sel.names(), vec!["h1".to_owned()]);
        assert_eq!(rem.names(), vec!["h2".to_owned(), "h3".to_owned()]);
        // Both halves inherit `interactive`.
        assert!(sel.is_repl());
        assert!(rem.is_repl());
    }

    #[test]
    fn select_split_none_selects_all_empty_remainder() {
        let g = HostsGroup::new(vec![enabled("h1"), enabled("h2")], true);
        let (sel, rem) = g.select_split(None, true).unwrap();
        assert_eq!(sel.names(), vec!["h1".to_owned(), "h2".to_owned()]);
        assert!(rem.is_empty());
    }

    #[test]
    fn select_split_named_disabled_lands_in_remainder() {
        // A named host filtered out by `enabled` is preserved in the remainder,
        // not dropped — this is the whole point of the split.
        let g = HostsGroup::new(vec![enabled("h1"), tgt("h2", TargetState::Disabled)], true);
        let (sel, rem) = g
            .select_split(Some(&["h1".to_owned(), "h2".to_owned()]), true)
            .unwrap();
        assert_eq!(sel.names(), vec!["h1".to_owned()]);
        assert_eq!(rem.names(), vec!["h2".to_owned()]);
    }

    #[test]
    fn select_split_carries_max_parallel_and_cancel_and_prompter() {
        // Regression: `select_split` used to copy only `plan_provider`, so a
        // `-t` subset silently reverted `max_parallel` to the fan-out default
        // and would have dropped the cancellation token with it.
        let mut g = HostsGroup::new(vec![enabled("h1"), enabled("h2")], true);
        g.set_max_parallel(7);
        let token = g.cancel_token();
        g.set_prompter(noop_prompter());

        let (sel, rem) = g
            .select_split(Some(&["h1".to_owned()]), true)
            .expect("split succeeds");

        assert_eq!(sel.max_parallel, 7, "selected half keeps the bound");
        assert_eq!(rem.max_parallel, 7, "remainder keeps the bound");
        // Both halves share the ORIGINAL token, so a cancel reaches them.
        assert!(!sel.cancel_requested());
        token.cancel();
        assert!(sel.cancel_requested(), "selected half observes the cancel");
        assert!(rem.cancel_requested(), "remainder observes the cancel");
        // Both halves, not just one: asserting only `sel` would not catch a fix
        // that carried the prompter to `selected` but dropped it from `remainder`.
        assert!(sel.prompter.is_some(), "selected half keeps the prompter");
        assert!(rem.prompter.is_some(), "remainder keeps the prompter");
    }

    #[test]
    fn select_carries_max_parallel_and_cancel_and_prompter() {
        let mut g = HostsGroup::new(vec![enabled("h1"), enabled("h2")], true);
        g.set_max_parallel(3);
        let token = g.cancel_token();
        g.set_prompter(noop_prompter());

        let sel = g.select(Some(&["h1".to_owned()]), true).expect("select");

        assert_eq!(sel.max_parallel, 3);
        token.cancel();
        assert!(sel.cancel_requested());
        assert!(sel.prompter.is_some(), "selected group keeps the prompter");
    }

    #[test]
    fn select_split_unknown_host_is_not_connected_error() {
        let g = HostsGroup::new(vec![enabled("h1")], true);
        match g.select_split(Some(&["ghost".to_owned()]), false) {
            Err(HostError::NotConnected { host }) => assert_eq!(host, "ghost"),
            other => panic!("expected NotConnected error, got ok: {}", other.is_ok()),
        }
    }

    #[test]
    fn merge_folds_other_into_self() {
        let mut g = HostsGroup::new(vec![enabled("h1")], true);
        let other = HostsGroup::new(vec![enabled("h2"), enabled("h3")], true);
        g.merge(other);
        assert_eq!(
            g.names(),
            vec!["h1".to_owned(), "h2".to_owned(), "h3".to_owned()]
        );
    }

    #[test]
    fn merge_collision_is_last_writer_wins() {
        let mut g = HostsGroup::new(vec![enabled("h1")], true);
        // `other`'s h1 is disabled and must replace `self`'s enabled h1.
        let other = HostsGroup::new(vec![tgt("h1", TargetState::Disabled)], true);
        g.merge(other);
        assert_eq!(g.len(), 1);
        assert_eq!(g.get("h1").unwrap().state(), TargetState::Disabled);
    }

    // --- fan-out delegation ------------------------------------------------

    #[tokio::test]
    async fn run_dispatches_to_all_members() {
        let (m1, m2) = (echo("h1"), echo("h2"));
        let (h1, h2) = (m1.clone(), m2.clone());
        let mut g = HostsGroup::new(
            vec![
                Target::with_connection("h1", TargetState::Enabled, Box::new(m1)),
                Target::with_connection("h2", TargetState::Enabled, Box::new(m2)),
            ],
            false,
        );

        g.run("hostname").await;

        assert_eq!(h1.commands(), vec!["hostname".to_owned()]);
        assert_eq!(h2.commands(), vec!["hostname".to_owned()]);
    }

    #[tokio::test]
    async fn close_fans_out_action_to_all_members() {
        let (m1, m2) = (echo("h1"), echo("h2"));
        let (h1, h2) = (m1.clone(), m2.clone());
        let mut g = HostsGroup::new(
            vec![
                Target::with_connection("h1", TargetState::Enabled, Box::new(m1)),
                Target::with_connection("h2", TargetState::Enabled, Box::new(m2)),
            ],
            false,
        );

        let outcomes = g.close(Some("poweroff")).await;

        // Every member reports a successful teardown, keyed by hostname.
        assert_eq!(outcomes.len(), 2);
        assert!(outcomes["h1"].is_ok());
        assert!(outcomes["h2"].is_ok());
        // Both hosts received the mapped `halt` command and were closed.
        assert_eq!(h1.fired_commands(), vec!["halt".to_owned()]);
        assert_eq!(h2.fired_commands(), vec!["halt".to_owned()]);
        assert!(h1.is_closed());
        assert!(h2.is_closed());
    }

    #[tokio::test]
    async fn close_surfaces_per_host_failure() {
        // One member's connection fails to close; the other closes cleanly. The
        // returned map names the failing host with an `Err` and the healthy one
        // with `Ok`, so `quit` can name the failure.
        let ok = echo("h1");
        let bad = echo("h2").with_failing_close();
        let mut g = HostsGroup::new(
            vec![
                Target::with_connection("h1", TargetState::Enabled, Box::new(ok)),
                Target::with_connection("h2", TargetState::Enabled, Box::new(bad)),
            ],
            false,
        );

        let outcomes = g.close(None).await;

        assert!(outcomes["h1"].is_ok());
        assert!(
            matches!(&outcomes["h2"], Err(HostError::Connect { host, .. }) if host == "h2"),
            "failing host is named in the outcome map"
        );
    }

    /// The history fan-out is never gated on cancellation.
    ///
    /// The flows write their `/var/log/mtui.log` row *after* the work landed on
    /// the host, which for a cancelled operation means after the token was
    /// cancelled — an `update` stopped at its pre-dispatch gate still owes a row
    /// for the packages its prepare installed (#407). A cancel check here (or in
    /// `run_fanout`, whose own contract forbids one) would suppress the record
    /// exactly when an operator needs it: after a `job_cancel`.
    #[tokio::test]
    async fn add_history_still_writes_after_the_token_is_cancelled() {
        let conn = echo("h1");
        let handle = conn.clone();
        let mut g = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(conn),
            )],
            false,
        );
        g.cancel_token().cancel();
        assert!(g.cancel_requested(), "the group observes the cancel");

        g.add_history(&["prepare".to_owned(), "pkg-a".to_owned()])
            .await;

        let written = String::from_utf8(
            handle
                .file_contents("/var/log/mtui.log")
                .expect("a cancelled group still records its history row"),
        )
        .unwrap();
        assert!(
            written.ends_with(":prepare:pkg-a\n"),
            "history line: {written:?}"
        );
    }

    /// `add_history_for` writes to the named hosts and to no others.
    ///
    /// The distinction the group-wide [`HostsGroup::add_history`] cannot make:
    /// `prepare` builds a per-host command map, so a host it never dispatched
    /// to must not be handed a row claiming an install (#407). Both directions
    /// are asserted — a predicate stuck at `true` fails on h2, one stuck at
    /// `false` fails on h1.
    #[tokio::test]
    async fn add_history_for_writes_only_to_the_named_hosts() {
        let (c1, c2) = (echo("h1"), echo("h2"));
        let (h1, h2) = (c1.clone(), c2.clone());
        let mut g = HostsGroup::new(
            vec![
                Target::with_connection("h1", TargetState::Enabled, Box::new(c1)),
                Target::with_connection("h2", TargetState::Enabled, Box::new(c2)),
            ],
            false,
        );

        let only_h1: BTreeSet<String> = ["h1".to_owned()].into_iter().collect();
        g.add_history_for(&only_h1, &["prepare".to_owned(), "pkg-a".to_owned()])
            .await;

        let written = String::from_utf8(
            h1.file_contents("/var/log/mtui.log")
                .expect("the named host gets its row"),
        )
        .unwrap();
        assert!(
            written.ends_with(":prepare:pkg-a\n"),
            "history line: {written:?}"
        );
        assert!(
            h2.file_contents("/var/log/mtui.log").is_none(),
            "an unnamed host must not be written to: {:?}",
            h2.file_contents("/var/log/mtui.log")
                .map(|b| String::from_utf8_lossy(&b).into_owned())
        );
    }

    // --- sftp_read / sftp_put_bytes map fan-outs (#434) --------------------

    /// Per-host DISTINCT content: identical fixtures could pass with the
    /// fan-out returning one host's bytes for every key.
    #[tokio::test]
    async fn sftp_read_fans_out_with_distinct_content() {
        let m1 = MockConnection::new("h1").with_file("/remote/f", b"alpha".to_vec());
        let m2 = MockConnection::new("h2").with_file("/remote/f", b"beta".to_vec());
        let mut g = HostsGroup::new(
            vec![
                Target::with_connection("h1", TargetState::Enabled, Box::new(m1)),
                Target::with_connection("h2", TargetState::Enabled, Box::new(m2)),
            ],
            false,
        );

        let got = g.sftp_read(Path::new("/remote/f")).await;

        assert_eq!(got.len(), 2);
        assert_eq!(got["h1"], Ok(b"alpha".to_vec()));
        assert_eq!(got["h2"], Ok(b"beta".to_vec()));
    }

    #[tokio::test]
    async fn sftp_read_mixed_outcomes() {
        let ok = MockConnection::new("h1").with_file("/remote/f", b"alpha".to_vec());
        // h2: no seeded file -> the mock serves SftpNotFound.
        let bad = MockConnection::new("h2");
        let off = MockConnection::new("h3").with_file("/remote/f", b"gamma".to_vec());
        let mut g = HostsGroup::new(
            vec![
                Target::with_connection("h1", TargetState::Enabled, Box::new(ok)),
                Target::with_connection("h2", TargetState::Enabled, Box::new(bad)),
                Target::with_connection("h3", TargetState::Disabled, Box::new(off)),
            ],
            false,
        );

        let got = g.sftp_read(Path::new("/remote/f")).await;

        assert_eq!(got["h1"], Ok(b"alpha".to_vec()));
        assert!(got["h2"].is_err(), "h2 must carry its failure: {got:?}");
        assert!(
            !got.contains_key("h3"),
            "disabled host must be absent: {got:?}"
        );
    }

    #[tokio::test]
    async fn sftp_read_selected_only_touches_named() {
        let m1 = MockConnection::new("h1").with_file("/remote/f", b"alpha".to_vec());
        let m2 = MockConnection::new("h2").with_file("/remote/f", b"beta".to_vec());
        let h2 = m2.clone();
        let mut g = HostsGroup::new(
            vec![
                Target::with_connection("h1", TargetState::Enabled, Box::new(m1)),
                Target::with_connection("h2", TargetState::Enabled, Box::new(m2)),
            ],
            false,
        );

        let names: std::collections::BTreeSet<String> = ["h1".to_owned()].into();
        let got = g.sftp_read_selected(Path::new("/remote/f"), &names).await;

        assert_eq!(got.len(), 1);
        assert_eq!(got["h1"], Ok(b"alpha".to_vec()));
        assert!(
            h2.sftp_ops().is_empty(),
            "unselected host must not be touched"
        );
    }

    #[tokio::test]
    async fn sftp_read_capped_gives_each_attempted_host_its_own_budget() {
        let m1 = MockConnection::new("h1").with_file("/remote/f", b"aaaaaaaaaa".to_vec());
        let m2 = MockConnection::new("h2").with_file("/remote/f", b"bbbbbb".to_vec());
        let off = MockConnection::new("h3").with_file("/remote/f", b"cccccccc".to_vec());
        let h3 = off.clone();
        let mut g = HostsGroup::new(
            vec![
                Target::with_connection("h1", TargetState::Enabled, Box::new(m1)),
                Target::with_connection("h2", TargetState::Enabled, Box::new(m2)),
                Target::with_connection("h3", TargetState::Disabled, Box::new(off)),
            ],
            false,
        );

        let got = g.sftp_read_capped(Path::new("/remote/f"), 4).await;

        assert_eq!(got.len(), 2, "disabled host is absent: {got:?}");
        assert_eq!(
            got["h1"],
            Ok(SftpRead {
                bytes: b"aaaa".to_vec(),
                size: 10,
                truncated: true
            })
        );
        assert_eq!(
            got["h2"],
            Ok(SftpRead {
                bytes: b"bbbb".to_vec(),
                size: 6,
                truncated: true
            })
        );
        assert!(
            h3.sftp_ops().is_empty(),
            "disabled host must not be touched"
        );
    }

    #[tokio::test]
    async fn sftp_read_capped_selected_only_touches_named() {
        let m1 = MockConnection::new("h1").with_file("/remote/f", b"alpha".to_vec());
        let m2 = MockConnection::new("h2").with_file("/remote/f", b"beta".to_vec());
        let h2 = m2.clone();
        let mut g = HostsGroup::new(
            vec![
                Target::with_connection("h1", TargetState::Enabled, Box::new(m1)),
                Target::with_connection("h2", TargetState::Enabled, Box::new(m2)),
            ],
            false,
        );

        let names: std::collections::BTreeSet<String> = ["h1".to_owned()].into();
        let got = g
            .sftp_read_capped_selected(Path::new("/remote/f"), &names, 3)
            .await;

        assert_eq!(got.len(), 1);
        assert_eq!(
            got["h1"],
            Ok(SftpRead {
                bytes: b"alp".to_vec(),
                size: 5,
                truncated: true
            })
        );
        assert!(
            h2.sftp_ops().is_empty(),
            "unselected host must not be touched"
        );
    }

    #[tokio::test]
    async fn sftp_put_bytes_group_all_hosts_receive_bytes_once() {
        let (m1, m2) = (MockConnection::new("h1"), MockConnection::new("h2"));
        let (h1, h2) = (m1.clone(), m2.clone());
        let mut g = HostsGroup::new(
            vec![
                Target::with_connection("h1", TargetState::Enabled, Box::new(m1)),
                Target::with_connection("h2", TargetState::Enabled, Box::new(m2)),
            ],
            false,
        );

        let got = g
            .sftp_put_bytes(b"payload-434", Path::new("/tmp/wd/f"))
            .await;

        assert_eq!(got.len(), 2);
        assert_eq!(got["h1"], Ok(()));
        assert_eq!(got["h2"], Ok(()));
        for handle in [&h1, &h2] {
            let ops = handle.sftp_ops();
            assert_eq!(ops.len(), 1, "exactly one upload per host, got {ops:?}");
            assert!(
                matches!(
                    &ops[0],
                    crate::connection::MockSftpOp::PutBytes { len, data, remote }
                        if *remote == Path::new("/tmp/wd/f")
                            && *len == b"payload-434".len()
                            && data == b"payload-434"
                ),
                "payload/remote mismatch: {ops:?}"
            );
        }
    }

    #[tokio::test]
    async fn sftp_put_bytes_group_skips_disabled_host() {
        let m1 = MockConnection::new("h1");
        let m2 = MockConnection::new("h2");
        let h2 = m2.clone();
        let mut g = HostsGroup::new(
            vec![
                Target::with_connection("h1", TargetState::Enabled, Box::new(m1)),
                Target::with_connection("h2", TargetState::Disabled, Box::new(m2)),
            ],
            false,
        );

        let got = g.sftp_put_bytes(b"payload", Path::new("/tmp/wd/f")).await;

        assert_eq!(got.len(), 1, "disabled host absent from the map: {got:?}");
        assert_eq!(got["h1"], Ok(()));
        assert!(
            h2.sftp_ops().is_empty(),
            "disabled host must not be touched"
        );
    }

    #[tokio::test]
    async fn sftp_put_bytes_group_reports_failing_host() {
        let ok = MockConnection::new("h1");
        let bad = MockConnection::new("h2").with_sftp_put_failure("disk full");
        let h1 = ok.clone();
        let mut g = HostsGroup::new(
            vec![
                Target::with_connection("h1", TargetState::Enabled, Box::new(ok)),
                Target::with_connection("h2", TargetState::Enabled, Box::new(bad)),
            ],
            false,
        );

        let got = g.sftp_put_bytes(b"payload", Path::new("/tmp/wd/f")).await;

        assert_eq!(got["h1"], Ok(()));
        let Err(reason) = &got["h2"] else {
            panic!("h2 must carry its failure: {got:?}");
        };
        assert!(reason.contains("disk full"), "reason was {reason:?}");
        // The healthy host's upload still happened.
        assert_eq!(h1.sftp_ops().len(), 1);
    }

    #[tokio::test]
    async fn close_empty_group_is_noop() {
        let mut g = HostsGroup::new(vec![], false);
        // Must not panic on an empty group; no per-host outcomes.
        assert!(g.close(Some("reboot")).await.is_empty());
    }

    #[tokio::test]
    async fn sftp_helpers_fan_out() {
        use crate::connection::MockSftpOp;

        let m1 = echo("h1");
        let h1 = m1.clone();
        let mut g = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(m1),
            )],
            false,
        );

        g.sftp_put(Path::new("/l"), Path::new("/r")).await;
        g.sftp_get("/r", Path::new("/l")).await;

        let ops = h1.sftp_ops();
        assert!(matches!(ops[0], MockSftpOp::Put { .. }));
        assert!(matches!(ops[1], MockSftpOp::Get { .. }));
    }

    // --- reboot lifecycle ---------------------------------------------------

    /// A mock that answers the boot-id probe with a *fixed* `boot_id` (same value
    /// on every read) and everything else with "ok". Because the pre- and
    /// post-reboot reads are identical, this models a host that did **not**
    /// reboot — the verify path records a failure.
    fn reboot_mock(hostname: &str, boot_id: &str) -> MockConnection {
        MockConnection::new(hostname)
            .with_default(CommandLog::new("", "ok", "", 0, 0))
            .with_response(
                "cat /proc/sys/kernel/random/boot_id",
                CommandLog::new("cat /proc/sys/kernel/random/boot_id", boot_id, "", 0, 0),
            )
    }

    /// A mock whose boot-id probe returns a *fresh* value on every read, modelling
    /// a host that actually rebooted (pre- and post-reboot ids differ) so the
    /// verify path records success.
    fn rebooted_mock(hostname: &str) -> MockConnection {
        MockConnection::new(hostname)
            .with_default(CommandLog::new("", "ok", "", 0, 0))
            .with_changing_boot_id()
    }

    #[tokio::test]
    async fn reboot_fires_reconnects_and_verifies_all_hosts() {
        let (m1, m2) = (rebooted_mock("h1"), rebooted_mock("h2"));
        let (h1, h2) = (m1.clone(), m2.clone());
        let mut g = HostsGroup::new(
            vec![
                Target::with_connection("h1", TargetState::Enabled, Box::new(m1)),
                Target::with_connection("h2", TargetState::Enabled, Box::new(m2)),
            ],
            false,
        );

        let all: std::collections::BTreeSet<String> =
            ["h1".to_owned(), "h2".to_owned()].into_iter().collect();
        let outcomes = g
            .reboot_selected("systemctl reboot", "", &all)
            .await
            .outcomes;

        // Each host was sent the reboot fire-and-forget and reconnected once.
        assert_eq!(h1.fired_commands(), vec!["systemctl reboot".to_owned()]);
        assert_eq!(h2.fired_commands(), vec!["systemctl reboot".to_owned()]);
        assert_eq!(h1.reconnect_count(), 1);
        assert_eq!(h2.reconnect_count(), 1);
        // Distinct boot ids on both reads ⇒ both hosts rebooted successfully.
        assert_eq!(outcomes.len(), 2);
        assert!(outcomes["h1"].is_ok());
        assert!(outcomes["h2"].is_ok());
        // The reboot lifecycle grants the boot-aware backoff budget (the
        // target's config default is `reboot_retries = 10`), not the fast-path
        // `(0, false)` used by run/shell/sftp.
        assert_eq!(h1.last_reconnect_args(), Some((10, true)));
        assert_eq!(h2.last_reconnect_args(), Some((10, true)));
    }

    #[tokio::test]
    async fn reboot_selected_touches_only_named_hosts() {
        // Regression: a `-t`-scoped reboot must fire the reboot,
        // reconnect, and verify only on the named subset; unselected hosts see no
        // reboot command, no reconnect, and produce no outcome entry.
        let (m1, m2) = (rebooted_mock("h1"), rebooted_mock("h2"));
        let (h1, h2) = (m1.clone(), m2.clone());
        let mut g = HostsGroup::new(
            vec![
                Target::with_connection("h1", TargetState::Enabled, Box::new(m1)),
                Target::with_connection("h2", TargetState::Enabled, Box::new(m2)),
            ],
            false,
        );

        let only_h1: std::collections::BTreeSet<String> = ["h1".to_owned()].into_iter().collect();
        let outcomes = g
            .reboot_selected("systemctl reboot", "", &only_h1)
            .await
            .outcomes;

        // h1 was rebooted and reconnected; h2 was left entirely untouched.
        assert_eq!(h1.fired_commands(), vec!["systemctl reboot".to_owned()]);
        assert_eq!(h1.reconnect_count(), 1);
        assert!(h2.fired_commands().is_empty());
        assert_eq!(h2.reconnect_count(), 0);
        assert_eq!(outcomes.len(), 1);
        assert!(outcomes["h1"].is_ok());
        assert!(!outcomes.contains_key("h2"));
    }

    #[tokio::test]
    async fn reboot_relocks_when_comment_given() {
        let m1 = reboot_mock("h1", "id-1");
        let h1 = m1.clone();
        let mut g = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(m1),
            )],
            false,
        );

        let all: std::collections::BTreeSet<String> = ["h1".to_owned()].into_iter().collect();
        g.reboot_selected("systemctl reboot", "PI testing", &all)
            .await;

        // The relock wrote a lock file: the host now reports locked.
        assert!(g.get_mut("h1").unwrap().is_locked().await.unwrap());
        assert_eq!(h1.reconnect_count(), 1);
    }

    /// #677: a reservation held across a reboot must be re-applied: the
    /// reboot wipes `/var/lock` (emulated here by removing the file), so
    /// without a re-take the host would be left unlocked.
    #[tokio::test]
    async fn reboot_reapplies_a_reservation_it_found() {
        let m1 = rebooted_mock("h1");
        let mut h1 = m1.clone();
        let mut g = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(m1),
            )],
            false,
        );
        g.get_mut("h1")
            .unwrap()
            .lock("operator hold")
            .await
            .expect("lock");
        // The reboot wipes /var/lock (tmpfs); the mock filesystem does not.
        h1.sftp_remove(std::path::Path::new(crate::target::TARGET_LOCK_PATH))
            .await
            .expect("wipe");

        let all: std::collections::BTreeSet<String> = ["h1".to_owned()].into_iter().collect();
        let outcomes = g
            .reboot_selected("systemctl reboot", "", &all)
            .await
            .outcomes;
        assert!(outcomes["h1"].is_ok());

        let contents = h1
            .file_contents(crate::target::TARGET_LOCK_PATH)
            .expect("reservation re-applied");
        assert!(
            String::from_utf8_lossy(&contents).ends_with(":operator hold"),
            "reservation comment restored: {contents:?}"
        );
    }

    /// #677: a pool claim held across a reboot must be re-applied.
    #[tokio::test]
    async fn reboot_reapplies_the_pool_claim_it_held() {
        let m1 = rebooted_mock("h1");
        let mut h1 = m1.clone();
        let mut g = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(m1),
            )],
            false,
        );
        let rrid = "SUSE:Maintenance:1:2";
        let comment = format!("mtui pool {rrid} [bob]");
        g.get_mut("h1").unwrap().set_rrid(rrid);
        assert!(
            g.get_mut("h1")
                .unwrap()
                .pool_claim(&comment)
                .await
                .expect("pool_claim"),
            "claim won"
        );
        h1.sftp_remove(std::path::Path::new(crate::target::POOL_LOCK_PATH))
            .await
            .expect("wipe");

        let all: std::collections::BTreeSet<String> = ["h1".to_owned()].into_iter().collect();
        let outcomes = g
            .reboot_selected("systemctl reboot", "", &all)
            .await
            .outcomes;
        assert!(outcomes["h1"].is_ok());

        let contents = h1
            .file_contents(crate::target::POOL_LOCK_PATH)
            .expect("pool claim re-applied");
        assert!(
            String::from_utf8_lossy(&contents).ends_with(&comment),
            "pool claim comment restored: {contents:?}"
        );
    }

    /// #677: a hold taken by someone else in the reboot gap is reported, not
    /// overwritten — and never fails the reboot outcome. The loss surfaces in
    /// the returned report (not only in `tracing`), and the stale in-memory
    /// record is dropped, so a later plain `unlock` stops claiming the lock
    /// instead of trying to release someone else's.
    #[tokio::test]
    async fn reboot_reports_a_hold_lost_to_another_owner() {
        let m1 = rebooted_mock("h1");
        let mut h1 = m1.clone();
        let mut g = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(m1),
            )],
            false,
        );
        g.get_mut("h1")
            .unwrap()
            .lock("operator hold")
            .await
            .expect("lock");
        h1.sftp_remove(std::path::Path::new(crate::target::TARGET_LOCK_PATH))
            .await
            .expect("wipe");
        // Another tester claims the host while it is down.
        h1.sftp_write(
            std::path::Path::new(crate::target::TARGET_LOCK_PATH),
            b"1700000000:alice:4242:busy",
            false,
        )
        .await
        .expect("foreign claim");

        let all: std::collections::BTreeSet<String> = ["h1".to_owned()].into_iter().collect();
        let report = g.reboot_selected("systemctl reboot", "", &all).await;
        assert!(
            report.outcomes["h1"].is_ok(),
            "a lost hold warns, it does not fail the reboot"
        );
        assert_eq!(
            report.lost_holds.len(),
            1,
            "the lost hold must surface in the report: {:?}",
            report.lost_holds
        );
        let loss = &report.lost_holds[0];
        assert_eq!(loss.host, "h1");
        assert_eq!(loss.kind, LostHoldKind::OperationLock);
        assert_eq!(loss.comment, "operator hold");
        assert!(
            loss.reason.contains("alice"),
            "the loss names the other owner: {}",
            loss.reason
        );
        assert!(
            loss.describe().contains("h1") && loss.describe().contains("operator hold"),
            "the report line names the host and the hold: {}",
            loss.describe()
        );
        let contents = h1
            .file_contents(crate::target::TARGET_LOCK_PATH)
            .expect("foreign claim left in place");
        assert!(
            String::from_utf8_lossy(&contents).contains("alice"),
            "never overwrite another owner's hold: {contents:?}"
        );
        // The confirmed loss drops the in-memory record: a plain `unlock`
        // then skips instead of trying to release someone else's lock.
        assert_eq!(g.get("h1").unwrap().held_lock_comment(), None);
        let unlock = g.unlock_taken(&all).await;
        assert!(
            matches!(unlock["h1"], LockOutcome::Skipped(_)),
            "no record left to release: {:?}",
            unlock["h1"]
        );
    }

    /// `describe` on an unproven loss never claims the reboot cleared the
    /// hold: the re-take could not read the host, so no wipe is proven.
    #[test]
    fn lost_hold_describe_reports_retake_failed_for_an_unproven_loss() {
        let loss = LostHold {
            host: "h1".to_owned(),
            kind: LostHoldKind::OperationLock,
            comment: "operator hold".to_owned(),
            reason: "open failed: /var/lock/mtui.lock; the host may be unlocked".to_owned(),
            proof: LostHoldProof::Unproven,
        };
        assert_eq!(
            loss.describe(),
            "h1: re-take of the operation lock (operator hold) failed; \
             open failed: /var/lock/mtui.lock; the host may be unlocked"
        );
    }

    /// `describe` on a comment-less operation lock prints just "operation
    /// lock": the update's own `lock("")` carries no comment, and a bare
    /// noun with empty parens would misname it.
    #[test]
    fn lost_hold_describe_drops_the_noun_for_a_commentless_operation_lock() {
        let loss = LostHold {
            host: "h1".to_owned(),
            kind: LostHoldKind::OperationLock,
            comment: String::new(),
            reason: "held by alice since Tuesday".to_owned(),
            proof: LostHoldProof::Proven,
        };
        assert_eq!(
            loss.describe(),
            "h1: reboot cleared the operation lock; held by alice since Tuesday"
        );
    }

    /// `describe` keeps the operation-lock noun (and the comment) when the
    /// lost hold carries one — the same noun covers a reservation and a PI
    /// testing lock.
    #[test]
    fn lost_hold_describe_keeps_the_noun_for_a_commented_operation_lock() {
        let loss = LostHold {
            host: "h1".to_owned(),
            kind: LostHoldKind::OperationLock,
            comment: "operator hold".to_owned(),
            reason: "held by alice since Tuesday".to_owned(),
            proof: LostHoldProof::Proven,
        };
        assert_eq!(
            loss.describe(),
            "h1: reboot cleared the operation lock (operator hold); \
             held by alice since Tuesday"
        );
    }

    /// #677: a pool claim taken by another template in the reboot gap is
    /// reported, not overwritten — and never fails the reboot outcome.
    #[tokio::test]
    async fn reboot_reports_a_pool_claim_lost_to_another_owner() {
        let m1 = rebooted_mock("h1");
        let mut h1 = m1.clone();
        let mut g = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(m1),
            )],
            false,
        );
        let rrid = "SUSE:Maintenance:1:2";
        let comment = format!("mtui pool {rrid} [bob]");
        g.get_mut("h1").unwrap().set_rrid(rrid);
        assert!(
            g.get_mut("h1")
                .unwrap()
                .pool_claim(&comment)
                .await
                .expect("pool_claim"),
            "claim won"
        );
        h1.sftp_remove(std::path::Path::new(crate::target::POOL_LOCK_PATH))
            .await
            .expect("wipe");
        // Another template claims the host while it is down (fresh, so the
        // stale reap leaves it alone).
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs();
        let foreign = format!("{now}:carol:4242:mtui pool SUSE:Maintenance:9:9 [carol]");
        h1.sftp_write(
            std::path::Path::new(crate::target::POOL_LOCK_PATH),
            foreign.as_bytes(),
            false,
        )
        .await
        .expect("foreign claim");

        let all: std::collections::BTreeSet<String> = ["h1".to_owned()].into_iter().collect();
        let report = g.reboot_selected("systemctl reboot", "", &all).await;
        assert!(
            report.outcomes["h1"].is_ok(),
            "a lost pool claim warns, it does not fail the reboot"
        );
        assert_eq!(
            report.lost_holds.len(),
            1,
            "the lost claim must surface in the report: {:?}",
            report.lost_holds
        );
        let loss = &report.lost_holds[0];
        assert_eq!(loss.host, "h1");
        assert_eq!(loss.kind, LostHoldKind::PoolClaim);
        assert_eq!(loss.comment, comment);
        assert!(
            loss.reason.contains("carol"),
            "the loss names the other owner: {}",
            loss.reason
        );
        let contents = h1
            .file_contents(crate::target::POOL_LOCK_PATH)
            .expect("foreign claim left in place");
        assert!(
            String::from_utf8_lossy(&contents).contains("carol"),
            "never overwrite another owner's claim: {contents:?}"
        );
        // The confirmed loss drops the in-memory record.
        assert_eq!(g.get("h1").unwrap().held_pool_comment(), None);
    }

    /// A corrupt pool line is reported like a transport failure, keeping its
    /// record: dropping it would make a later plain `unlock` skip the host
    /// and strand the corrupt file, while the kept record surfaces the
    /// corruption on the next release attempt. No mtime is scripted on
    /// purpose — a stale invalid file would be reaped (and re-taken cleanly)
    /// instead of reported.
    #[tokio::test]
    async fn reboot_keeps_the_pool_claim_when_the_retake_finds_a_corrupt_line() {
        let m1 = rebooted_mock("h1");
        let mut h1 = m1.clone();
        let mut g = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(m1),
            )],
            false,
        );
        let rrid = "SUSE:Maintenance:1:2";
        let comment = format!("mtui pool {rrid} [bob]");
        g.get_mut("h1").unwrap().set_rrid(rrid);
        assert!(
            g.get_mut("h1")
                .unwrap()
                .pool_claim(&comment)
                .await
                .expect("pool_claim"),
            "claim won"
        );
        h1.sftp_remove(std::path::Path::new(crate::target::POOL_LOCK_PATH))
            .await
            .expect("wipe");
        h1.sftp_write(
            std::path::Path::new(crate::target::POOL_LOCK_PATH),
            b"not-a-lock-line",
            false,
        )
        .await
        .expect("corrupt line");

        let all: std::collections::BTreeSet<String> = ["h1".to_owned()].into_iter().collect();
        let report = g.reboot_selected("systemctl reboot", "", &all).await;
        assert!(
            report.outcomes["h1"].is_ok(),
            "a corrupt line never fails the reboot"
        );
        assert_eq!(
            report.lost_holds.len(),
            1,
            "a corrupt line must surface in the report: {:?}",
            report.lost_holds
        );
        let loss = &report.lost_holds[0];
        assert_eq!(loss.host, "h1");
        assert_eq!(loss.kind, LostHoldKind::PoolClaim);
        assert_eq!(loss.comment, comment);
        assert_eq!(
            loss.proof,
            LostHoldProof::Unproven,
            "a corrupt line keeps its record like a transport failure"
        );
        assert!(
            loss.reason.contains("invalid"),
            "the loss names the invalid file: {}",
            loss.reason
        );
        assert!(
            loss.reason.contains("may be unlocked"),
            "the loss names the unlocked risk: {}",
            loss.reason
        );
        assert!(
            loss.describe().contains("re-take")
                && loss.describe().contains("failed")
                && !loss.describe().contains("cleared"),
            "an unproven loss must not claim a wipe: {}",
            loss.describe()
        );
        assert_eq!(
            g.get("h1").unwrap().held_pool_comment().as_deref(),
            Some(comment.as_str()),
            "the unproven claim stays recorded"
        );
    }

    /// The pool twin of the unreadable-hold test: a pool re-take that fails
    /// with a transport error is reported without dropping its record. The
    /// stale foreign claim forces the re-take into the remove path, which
    /// fails; the claim is never proven gone, so the record stays.
    #[tokio::test]
    async fn reboot_keeps_the_pool_claim_when_the_retake_hits_a_transport_error() {
        let m1 = rebooted_mock("h1").failing_sftp_remove();
        let mut h1 = m1.clone();
        let mut g = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(m1),
            )],
            false,
        );
        let rrid = "SUSE:Maintenance:1:2";
        let comment = format!("mtui pool {rrid} [bob]");
        g.get_mut("h1").unwrap().set_rrid(rrid);
        assert!(
            g.get_mut("h1")
                .unwrap()
                .pool_claim(&comment)
                .await
                .expect("pool_claim"),
            "claim won"
        );
        // Another template claimed the host while it was down, long enough
        // ago that the re-take tries to reap it first. Overwriting (not
        // wiping-then-claiming) reaches the same on-disk state.
        h1.sftp_write(
            std::path::Path::new(crate::target::POOL_LOCK_PATH),
            b"0:carol:4242:mtui pool SUSE:Maintenance:9:9 [carol]",
            false,
        )
        .await
        .expect("stale foreign claim");

        let all: std::collections::BTreeSet<String> = ["h1".to_owned()].into_iter().collect();
        let report = g.reboot_selected("systemctl reboot", "", &all).await;
        assert!(
            report.outcomes["h1"].is_ok(),
            "an unreadable claim never fails the reboot"
        );
        assert_eq!(
            report.lost_holds.len(),
            1,
            "an unreadable pool re-take must surface in the report: {:?}",
            report.lost_holds
        );
        let loss = &report.lost_holds[0];
        assert_eq!(loss.host, "h1");
        assert_eq!(loss.kind, LostHoldKind::PoolClaim);
        assert_eq!(loss.comment, comment);
        assert_eq!(
            loss.proof,
            LostHoldProof::Unproven,
            "a transport failure proves no wipe"
        );
        assert!(
            loss.reason.contains("may be unlocked"),
            "the loss names the unlocked risk: {}",
            loss.reason
        );
        assert!(
            loss.describe().contains("h1")
                && loss.describe().contains(&comment)
                && loss.describe().contains("may be unlocked"),
            "the report line names the host, the hold and the risk: {}",
            loss.describe()
        );
        assert!(
            loss.describe().contains("re-take")
                && loss.describe().contains("failed")
                && !loss.describe().contains("cleared"),
            "an unproven loss must not claim a wipe: {}",
            loss.describe()
        );
        assert_eq!(
            g.get("h1").unwrap().held_pool_comment().as_deref(),
            Some(comment.as_str()),
            "the unproven claim stays recorded"
        );
    }

    /// #677: the transactional reboot inside `update` re-applies holds too.
    #[tokio::test]
    async fn reboot_transactional_reapplies_a_reservation_it_found() {
        use mtui_types::system::SystemProduct;

        let m1 = rebooted_mock("h1");
        let mut h1 = m1.clone();
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(m1));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15", "x86_64"),
                std::collections::BTreeSet::new(),
                false,
            ),
            true,
        );
        let mut g = HostsGroup::new(vec![t], false);
        g.get_mut("h1")
            .unwrap()
            .lock("operator hold")
            .await
            .expect("lock");
        h1.sftp_remove(std::path::Path::new(crate::target::TARGET_LOCK_PATH))
            .await
            .expect("wipe");

        let map: std::collections::BTreeMap<String, String> =
            [("h1".to_owned(), "transactional-update --reboot".to_owned())]
                .into_iter()
                .collect();
        let outcomes = g.reboot_transactional(&map).await.outcomes;
        assert!(outcomes["h1"].is_ok());

        let contents = h1
            .file_contents(crate::target::TARGET_LOCK_PATH)
            .expect("reservation re-applied");
        assert!(
            String::from_utf8_lossy(&contents).ends_with(":operator hold"),
            "reservation comment restored: {contents:?}"
        );
    }

    /// The re-apply gate is the reconnect, not the verified reboot: a host
    /// that came back but whose boot id did not verify still holds a wiped
    /// `/var/lock`, so its holds are re-taken even though the outcome stays
    /// an error.
    #[tokio::test]
    async fn reboot_reapplies_holds_when_reconnected_despite_failed_verify() {
        // Fixed boot id: pre- and post-reboot probes match, so the verify
        // phase records RebootDidNotHappen even though dispatch+reconnect ran.
        let m1 = reboot_mock("h1", "id-1");
        let mut h1 = m1.clone();
        let mut g = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(m1),
            )],
            false,
        );
        g.get_mut("h1")
            .unwrap()
            .lock("operator hold")
            .await
            .expect("lock");
        // The reboot wipes /var/lock (tmpfs); the mock filesystem does not.
        h1.sftp_remove(std::path::Path::new(crate::target::TARGET_LOCK_PATH))
            .await
            .expect("wipe");

        let all: std::collections::BTreeSet<String> = ["h1".to_owned()].into_iter().collect();
        let report = g.reboot_selected("systemctl reboot", "", &all).await;
        assert!(report.outcomes["h1"].is_err(), "failed verify must surface");
        assert!(
            report.lost_holds.is_empty(),
            "a clean re-take is not a loss: {:?}",
            report.lost_holds
        );

        let contents = h1
            .file_contents(crate::target::TARGET_LOCK_PATH)
            .expect("hold re-taken after reconnect despite failed verify");
        assert!(
            String::from_utf8_lossy(&contents).ends_with(":operator hold"),
            "reservation comment restored: {contents:?}"
        );
    }

    /// The re-apply gate: a host whose reconnect failed keeps its outcome and
    /// its untouched holds — no re-take is attempted on a host that never
    /// came back, and the in-memory record survives.
    #[tokio::test]
    async fn reboot_does_not_reapply_holds_when_reconnect_failed() {
        // `failing_reconnect` models a host that went down and never came
        // back; the reboot outcome records the reconnect failure.
        let m1 = rebooted_mock("h1").failing_reconnect();
        let mut h1 = m1.clone();
        let mut g = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(m1),
            )],
            false,
        );
        g.get_mut("h1")
            .unwrap()
            .lock("operator hold")
            .await
            .expect("lock");
        // The reboot wipes /var/lock (tmpfs); the mock filesystem does not.
        h1.sftp_remove(std::path::Path::new(crate::target::TARGET_LOCK_PATH))
            .await
            .expect("wipe");

        let all: std::collections::BTreeSet<String> = ["h1".to_owned()].into_iter().collect();
        let report = g.reboot_selected("systemctl reboot", "", &all).await;
        assert!(
            report.outcomes["h1"].is_err(),
            "a failed reconnect must surface"
        );
        assert!(
            report.lost_holds.is_empty(),
            "nothing was attempted, so nothing was lost: {:?}",
            report.lost_holds
        );
        assert!(
            h1.file_contents(crate::target::TARGET_LOCK_PATH).is_none(),
            "no re-take without a reconnect"
        );
        assert_eq!(
            g.get("h1").unwrap().held_lock_comment().as_deref(),
            Some("operator hold"),
            "the untouched hold stays recorded"
        );
    }

    /// When `relock_comment` matches the snapshot, the relock phase must not
    /// stamp the lock file: phase 5 re-takes exactly that comment, so the
    /// file sees a single write.
    #[tokio::test]
    async fn reboot_relock_matching_snapshot_writes_the_lockfile_once() {
        use crate::connection::MockSftpOp;

        let m1 = rebooted_mock("h1");
        let mut h1 = m1.clone();
        let mut g = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(m1),
            )],
            false,
        );
        g.get_mut("h1")
            .unwrap()
            .lock("PI testing")
            .await
            .expect("lock");
        h1.sftp_remove(std::path::Path::new(crate::target::TARGET_LOCK_PATH))
            .await
            .expect("wipe");

        let all: std::collections::BTreeSet<String> = ["h1".to_owned()].into_iter().collect();
        let report = g
            .reboot_selected("systemctl reboot", "PI testing", &all)
            .await;
        assert!(report.outcomes["h1"].is_ok());

        let writes = h1
            .sftp_ops()
            .iter()
            .filter(|op| {
                matches!(op, MockSftpOp::Write { path, .. } if path == std::path::Path::new(crate::target::TARGET_LOCK_PATH))
            })
            .count();
        // One for the initial `lock`, one for the phase-5 re-take; the
        // relock phase skipped its redundant stamp of the same comment.
        assert_eq!(writes, 2, "relock must not re-stamp the snapshot comment");
        let contents = h1
            .file_contents(crate::target::TARGET_LOCK_PATH)
            .expect("hold re-taken");
        assert!(
            String::from_utf8_lossy(&contents).ends_with(":PI testing"),
            "snapshot comment restored: {contents:?}"
        );
    }

    /// When the snapshot already holds an operation lock, the relock phase
    /// skips it: phase 5 re-takes exactly that comment, so the file sees a
    /// single post-reboot write and never a brief PI stamp. An explicit
    /// reservation survives a reboot that also carries a PI assignment lock.
    #[tokio::test]
    async fn reboot_reservation_survives_a_differing_pi_relock() {
        let m1 = rebooted_mock("h1");
        let mut h1 = m1.clone();
        let mut g = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(m1),
            )],
            false,
        );
        g.get_mut("h1")
            .unwrap()
            .lock("operator hold")
            .await
            .expect("lock");
        h1.sftp_remove(std::path::Path::new(crate::target::TARGET_LOCK_PATH))
            .await
            .expect("wipe");

        let all: std::collections::BTreeSet<String> = ["h1".to_owned()].into_iter().collect();
        let report = g
            .reboot_selected("systemctl reboot", "PI testing", &all)
            .await;
        assert!(report.outcomes["h1"].is_ok());

        let writes = h1
            .sftp_ops()
            .iter()
            .filter(|op| {
                matches!(op, crate::connection::MockSftpOp::Write { path, .. } if path == std::path::Path::new(crate::target::TARGET_LOCK_PATH))
            })
            .count();
        // One for the initial `lock`, one for the phase-5 re-take; the
        // relock phase skips any host that already holds an operation lock,
        // so no PI stamp lands before the reservation.
        assert_eq!(writes, 2, "relock must not stamp a held host");
        let contents = h1
            .file_contents(crate::target::TARGET_LOCK_PATH)
            .expect("hold re-taken");
        assert!(
            String::from_utf8_lossy(&contents).ends_with(":operator hold"),
            "the reservation wins over the PI relock: {contents:?}"
        );
        assert_eq!(
            g.get("h1").unwrap().held_lock_comment().as_deref(),
            Some("operator hold"),
            "the record still names the reservation"
        );
    }

    /// A re-take that fails with a transport error keeps the in-memory
    /// record — the hold may still be ours — but it is reported: `/var/lock`
    /// is already wiped, so the host may be unlocked while the record says
    /// held, and only a `warn!` would leave an MCP caller silent.
    #[tokio::test]
    async fn reboot_keeps_the_hold_when_the_retake_cannot_read_the_host() {
        let m1 = rebooted_mock("h1").with_open_error(crate::target::TARGET_LOCK_PATH);
        let mut h1 = m1.clone();
        let mut g = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(m1),
            )],
            false,
        );
        g.get_mut("h1")
            .unwrap()
            .lock("operator hold")
            .await
            .expect("lock");
        h1.sftp_remove(std::path::Path::new(crate::target::TARGET_LOCK_PATH))
            .await
            .expect("wipe");
        // Another tester claims the host while it is down; the re-take's
        // reconciling read then fails with a transport error instead of
        // proving the loss.
        h1.sftp_write(
            std::path::Path::new(crate::target::TARGET_LOCK_PATH),
            b"1700000000:alice:4242:busy",
            false,
        )
        .await
        .expect("foreign claim");

        let all: std::collections::BTreeSet<String> = ["h1".to_owned()].into_iter().collect();
        let report = g.reboot_selected("systemctl reboot", "", &all).await;
        assert!(
            report.outcomes["h1"].is_ok(),
            "an unreadable hold never fails the reboot"
        );
        assert_eq!(
            report.lost_holds.len(),
            1,
            "an unreadable re-take must surface in the report: {:?}",
            report.lost_holds
        );
        let loss = &report.lost_holds[0];
        assert_eq!(loss.host, "h1");
        assert_eq!(loss.kind, LostHoldKind::OperationLock);
        assert_eq!(loss.comment, "operator hold");
        assert_eq!(
            loss.proof,
            LostHoldProof::Unproven,
            "a transport failure proves no wipe"
        );
        assert!(
            loss.reason.contains("may be unlocked"),
            "the loss names the unlocked risk: {}",
            loss.reason
        );
        assert!(
            loss.describe().contains("h1")
                && loss.describe().contains("operator hold")
                && loss.describe().contains("may be unlocked"),
            "the report line names the host, the hold and the risk: {}",
            loss.describe()
        );
        assert!(
            loss.describe().contains("re-take")
                && loss.describe().contains("failed")
                && !loss.describe().contains("cleared"),
            "an unproven loss must not claim a wipe: {}",
            loss.describe()
        );
        assert_eq!(
            g.get("h1").unwrap().held_lock_comment().as_deref(),
            Some("operator hold"),
            "the unproven hold stays recorded"
        );
    }

    /// A corrupt lock line is reported like a transport failure, keeping its
    /// record: dropping it would make a later plain `unlock` skip the host
    /// and strand the corrupt file, while the kept record makes the next
    /// release attempt surface the corruption instead.
    #[tokio::test]
    async fn reboot_keeps_the_hold_when_the_retake_finds_a_corrupt_lock_line() {
        // An old mtime settles the invalid file at once instead of polling
        // the settle window; the op re-take never reaps, so it changes no
        // outcome here.
        let m1 = rebooted_mock("h1").with_mtime(crate::target::TARGET_LOCK_PATH, 0);
        let mut h1 = m1.clone();
        let mut g = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(m1),
            )],
            false,
        );
        g.get_mut("h1")
            .unwrap()
            .lock("operator hold")
            .await
            .expect("lock");
        h1.sftp_remove(std::path::Path::new(crate::target::TARGET_LOCK_PATH))
            .await
            .expect("wipe");
        h1.sftp_write(
            std::path::Path::new(crate::target::TARGET_LOCK_PATH),
            b"not-a-lock-line",
            false,
        )
        .await
        .expect("corrupt line");

        let all: std::collections::BTreeSet<String> = ["h1".to_owned()].into_iter().collect();
        let report = g.reboot_selected("systemctl reboot", "", &all).await;
        assert!(
            report.outcomes["h1"].is_ok(),
            "a corrupt line never fails the reboot"
        );
        assert_eq!(
            report.lost_holds.len(),
            1,
            "a corrupt line must surface in the report: {:?}",
            report.lost_holds
        );
        let loss = &report.lost_holds[0];
        assert_eq!(loss.host, "h1");
        assert_eq!(loss.kind, LostHoldKind::OperationLock);
        assert_eq!(loss.comment, "operator hold");
        assert_eq!(
            loss.proof,
            LostHoldProof::Unproven,
            "a corrupt line keeps its record like a transport failure"
        );
        assert!(
            loss.reason.contains("invalid"),
            "the loss names the invalid file: {}",
            loss.reason
        );
        assert!(
            loss.reason.contains("may be unlocked"),
            "the loss names the unlocked risk: {}",
            loss.reason
        );
        assert!(
            loss.describe().contains("re-take")
                && loss.describe().contains("failed")
                && !loss.describe().contains("cleared"),
            "an unproven loss must not claim a wipe: {}",
            loss.describe()
        );
        assert_eq!(
            g.get("h1").unwrap().held_lock_comment().as_deref(),
            Some("operator hold"),
            "the unproven hold stays recorded"
        );
        let unlock = g.unlock_taken(&all).await;
        assert!(
            matches!(unlock["h1"], LockOutcome::Failed(_)),
            "the kept record surfaces the corruption on release: {:?}",
            unlock["h1"]
        );
    }

    #[tokio::test]
    async fn reboot_empty_group_is_noop() {
        let mut g = HostsGroup::new(vec![], false);
        // Must not panic; nothing to reboot, no per-host outcomes.
        let none: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        assert!(
            g.reboot_selected("systemctl reboot", "relock", &none)
                .await
                .outcomes
                .is_empty()
        );
        assert!(g.is_empty());
    }

    #[tokio::test]
    async fn reboot_verify_unchanged_boot_id_records_failure() {
        // Same boot id on both reads models a host that did NOT reboot; the
        // verify path logs an error and records a per-host failure while the
        // group call still completes.
        let m1 = reboot_mock("h1", "same-id");
        let h1 = m1.clone();
        let mut g = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(m1),
            )],
            false,
        );
        let all: std::collections::BTreeSet<String> = ["h1".to_owned()].into_iter().collect();
        let outcomes = g
            .reboot_selected("systemctl reboot", "", &all)
            .await
            .outcomes;
        assert_eq!(h1.reconnect_count(), 1);
        // Reconnect succeeded but the boot id was unchanged -> recorded failure.
        assert!(
            matches!(&outcomes["h1"], Err(HostError::RebootDidNotHappen { host }) if host == "h1"),
            "unchanged boot id must be recorded as a failure, got {:?}",
            outcomes["h1"]
        );
    }

    #[tokio::test]
    async fn reboot_verify_missing_boot_id_does_not_panic() {
        // boot-id probe times out -> empty id -> "could not confirm" warning
        // branch; the reboot still fires and reconnects.
        let m1 = MockConnection::new("h1")
            .with_default(CommandLog::new("", "ok", "", 0, 0))
            .with_timeout("cat /proc/sys/kernel/random/boot_id");
        let h1 = m1.clone();
        let mut g = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(m1),
            )],
            false,
        );
        let all: std::collections::BTreeSet<String> = ["h1".to_owned()].into_iter().collect();
        let outcomes = g
            .reboot_selected("systemctl reboot", "", &all)
            .await
            .outcomes;
        assert_eq!(h1.reconnect_count(), 1);
        assert_eq!(h1.fired_commands(), vec!["systemctl reboot".to_owned()]);
        // An empty (unreadable) boot id could not confirm the reboot either way,
        // so it is NOT recorded as a failure (only warned).
        assert!(
            outcomes["h1"].is_ok(),
            "an unconfirmable boot id must not be a failure, got {:?}",
            outcomes["h1"]
        );
    }

    #[tokio::test]
    async fn reboot_records_reconnect_failure() {
        let m1 = reboot_mock("h1", "id-1");
        // Recreate with a failing reconnect.
        let m1 = m1.failing_reconnect();
        let h1 = m1.clone();
        let mut g = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(m1),
            )],
            false,
        );
        let all: std::collections::BTreeSet<String> = ["h1".to_owned()].into_iter().collect();
        let outcomes = g
            .reboot_selected("systemctl reboot", "", &all)
            .await
            .outcomes;
        assert_eq!(h1.reconnect_count(), 1);
        // A reconnect failure is recorded as the host's failure.
        assert!(
            matches!(&outcomes["h1"], Err(HostError::ReconnectFailed { host }) if host == "h1"),
            "reconnect failure must be recorded, got {:?}",
            outcomes["h1"]
        );
    }

    // --- _reboot (transactional subset, via OperationGroup) -----------------

    #[tokio::test]
    async fn operation_reboot_fires_and_reconnects_named_hosts() {
        let (m1, m2) = (rebooted_mock("h1"), rebooted_mock("h2"));
        let (h1, h2) = (m1.clone(), m2.clone());
        let mut g = HostsGroup::new(
            vec![
                Target::with_connection("h1", TargetState::Enabled, Box::new(m1)),
                Target::with_connection("h2", TargetState::Enabled, Box::new(m2)),
            ],
            false,
        );

        // Only h1 is transactional -> only it appears in the reboot map.
        let map: HostCommandMap = vec![("h1".to_owned(), "transactional-update reboot".to_owned())];
        let failures = OperationGroup::reboot(&mut g, map).await.failures();

        // The healthy path, which nothing else asserts: a transactional host
        // that really rebooted must produce **no** failure. Discarding this
        // `Vec` is what let the fixture drift to a fixed boot id — modelling a
        // host that never went down — without any test noticing.
        assert!(failures.is_empty(), "{failures:?}");
        assert_eq!(
            h1.fired_commands(),
            vec!["transactional-update reboot".to_owned()]
        );
        assert_eq!(h1.reconnect_count(), 1);
        // The transactional reboot path also grants the boot-aware budget.
        assert_eq!(h1.last_reconnect_args(), Some((10, true)));
        // h2 was not in the map: untouched.
        assert!(h2.fired_commands().is_empty());
        assert_eq!(h2.reconnect_count(), 0);
    }

    #[tokio::test]
    async fn operation_reboot_a_dead_link_is_unreachable_not_undispatched() {
        // The regression this guards: a link that dies *before* the dispatch
        // makes `fire_and_forget` fail, which phase 2 records as
        // `RebootNotDispatched` — a variant that asserts the host is still
        // reachable. If phase 2 simply won, that claim would stand unchallenged
        // and `update` would revert every patched host on behalf of a machine
        // nothing can talk to. Phase 3 actually probes reachability, so its
        // failure has to outrank the phase-2 diagnosis.
        let m1 = MockConnection::new("h1")
            .with_default(CommandLog::new("", "ok", "", 0, 0))
            .failing_fire_and_forget()
            .failing_reconnect();
        let h1 = m1.clone();
        let mut g = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(m1),
            )],
            false,
        );

        let map: HostCommandMap = vec![("h1".to_owned(), "systemctl reboot".to_owned())];
        let failures = OperationGroup::reboot(&mut g, map).await.failures();

        assert_eq!(h1.reconnect_count(), 1);
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert_eq!(
            failures[0].cause,
            RebootFailureCause::Unreachable,
            "a host that failed BOTH dispatch and reconnect is unreachable"
        );
        assert!(
            !failures[0].cause.host_still_reachable(),
            "must not claim reachability that would trigger a rollback"
        );
    }

    #[tokio::test]
    async fn operation_reboot_undispatched_but_alive_stays_repairable() {
        // The complement: dispatch fails and the reconnect *succeeds* (the
        // session was never torn down). Here the host really is up, so the
        // phase-2 verdict must survive rather than be erased by the Ok.
        let m1 = MockConnection::new("h1")
            .with_default(CommandLog::new("", "ok", "", 0, 0))
            .with_changing_boot_id()
            .failing_fire_and_forget();
        let h1 = m1.clone();
        let mut g = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(m1),
            )],
            false,
        );

        let map: HostCommandMap = vec![("h1".to_owned(), "systemctl reboot".to_owned())];
        let failures = OperationGroup::reboot(&mut g, map).await.failures();

        assert_eq!(h1.reconnect_count(), 1);
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert_eq!(failures[0].cause, RebootFailureCause::NotDispatched);
        assert!(failures[0].cause.host_still_reachable());
    }

    #[tokio::test]
    async fn reboot_selected_reports_a_reboot_it_could_not_dispatch() {
        // The explicit `reboot` command had the same hole as the operation
        // path: a failed dispatch left the session live, so the reconnect
        // succeeded and the host was reported as rebooted.
        let m1 = MockConnection::new("h1")
            .with_default(CommandLog::new("", "ok", "", 0, 0))
            .with_changing_boot_id()
            .failing_fire_and_forget();
        let mut g = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(m1),
            )],
            false,
        );

        let only_h1: std::collections::BTreeSet<String> = ["h1".to_owned()].into_iter().collect();
        let outcomes = g
            .reboot_selected("systemctl reboot", "", &only_h1)
            .await
            .outcomes;
        assert!(
            matches!(&outcomes["h1"], Err(HostError::RebootNotDispatched { .. })),
            "{:?}",
            outcomes["h1"]
        );
    }

    #[tokio::test]
    async fn operation_reboot_empty_map_is_noop() {
        let m1 = reboot_mock("h1", "id-1");
        let h1 = m1.clone();
        let mut g = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(m1),
            )],
            false,
        );
        let failures = OperationGroup::reboot(&mut g, Vec::new()).await.failures();
        assert!(h1.fired_commands().is_empty());
        assert_eq!(h1.reconnect_count(), 0);
        assert!(failures.is_empty());
    }

    #[tokio::test]
    async fn operation_reboot_skips_a_disabled_host_in_every_phase() {
        // A disabled host is excluded from the command fan-out, so it staged no
        // snapshot and has nothing to activate. `plans()` still resolves a plan
        // for it, so it reaches the reboot map and must be skipped here --
        // rebooting it restarts a machine the operator took out of the run.
        //
        // Deliberately a *fixed* boot id. With a changing one this test would
        // pass even if only the dispatch were skipped, because the probes would
        // report a restart that never happened. A fixed id is what a real
        // untouched host returns, and it is what catches a phase that forgot
        // the state check: phase 4 would then record `NotRebooted`, which
        // `update` reads as still-reachable and routes a rollback on --
        // reverting every patched host on behalf of a disabled one.
        let m1 = reboot_mock("h1", "id-1");
        let h1 = m1.clone();
        let mut g = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Disabled,
                Box::new(m1),
            )],
            false,
        );

        let map: HostCommandMap = vec![("h1".to_owned(), "transactional-update reboot".to_owned())];
        let failures = OperationGroup::reboot(&mut g, map).await.failures();

        assert!(
            h1.fired_commands().is_empty(),
            "a disabled host must not be rebooted: {:?}",
            h1.fired_commands()
        );
        assert!(failures.is_empty(), "skipped, not failed: {failures:?}");
        // Every phase, not just the dispatch: no boot-id probe, no reconnect.
        assert!(
            h1.commands().is_empty(),
            "a skipped host must cost no SSH reads either: {:?}",
            h1.commands()
        );
        assert_eq!(h1.reconnect_count(), 0);
    }

    #[tokio::test]
    async fn operation_reboot_still_reboots_an_enabled_host_alongside_a_disabled_one() {
        // The inertness control for the test above: the state check must skip
        // the disabled host only, not collapse the whole fan-out.
        let (m1, m2) = (rebooted_mock("h1"), reboot_mock("h2", "id-2"));
        let (h1, h2) = (m1.clone(), m2.clone());
        let mut g = HostsGroup::new(
            vec![
                Target::with_connection("h1", TargetState::Enabled, Box::new(m1)),
                Target::with_connection("h2", TargetState::Disabled, Box::new(m2)),
            ],
            false,
        );

        let map: HostCommandMap = vec![
            ("h1".to_owned(), "transactional-update reboot".to_owned()),
            ("h2".to_owned(), "transactional-update reboot".to_owned()),
        ];
        let failures = OperationGroup::reboot(&mut g, map).await.failures();

        assert_eq!(
            h1.fired_commands(),
            vec!["transactional-update reboot".to_owned()]
        );
        assert_eq!(h1.reconnect_count(), 1);
        assert!(h2.fired_commands().is_empty());
        assert!(failures.is_empty(), "{failures:?}");
    }

    #[tokio::test]
    async fn reboot_transactional_records_reconnect_failure() {
        // A transactional host that reboots and never reconnects must be named
        // in the outcome map, not silently dropped: `Operation::run` (and every
        // flow above it) relies on this to fail the operation instead of
        // reporting success on a host it lost.
        let m1 = reboot_mock("h1", "id-1").failing_reconnect();
        let h1 = m1.clone();
        let mut g = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(m1),
            )],
            false,
        );

        let map: HostCommandMap = vec![("h1".to_owned(), "systemctl reboot".to_owned())];
        let failures = OperationGroup::reboot(&mut g, map).await.failures();

        assert_eq!(h1.reconnect_count(), 1);
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].host, "h1");
        // The cause, not just the fact: a host that went away and never came
        // back is the one case the rollback must NOT be run for.
        assert_eq!(failures[0].cause, RebootFailureCause::Unreachable);
        assert!(!failures[0].cause.host_still_reachable());
    }

    // --- update_lock / lock / unlock fan-out --------------------------------

    #[tokio::test]
    async fn update_lock_locks_all_free_hosts() {
        let mut g = HostsGroup::new(vec![enabled("h1"), enabled("h2")], false);
        g.update_lock().await.expect("all free -> ok");
        // Both hosts now report locked.
        assert!(g.get_mut("h1").unwrap().is_locked().await.unwrap());
        assert!(g.get_mut("h2").unwrap().is_locked().await.unwrap());
    }

    #[tokio::test]
    async fn update_lock_errors_and_releases_when_a_host_is_foreign_locked() {
        // h2 carries a foreign lock (different user+pid) -> skipped; the whole
        // group aborts and the lock h1 took is released.
        let foreign = MockConnection::new("h2")
            .with_default(CommandLog::new("", "ok", "", 0, 0))
            .with_file(TARGET_LOCK_PATH, b"1700000000:alice:4242:busy".to_vec());
        let mut g = HostsGroup::new(
            vec![
                enabled("h1"),
                Target::with_connection("h2", TargetState::Enabled, Box::new(foreign)),
            ],
            false,
        );

        let err = g.update_lock().await.expect_err("foreign lock -> abort");
        assert!(matches!(err, HostError::HostsLocked(_)));
        // h1's lock was released during the abort.
        assert!(!g.get_mut("h1").unwrap().is_locked().await.unwrap());
    }

    fn invalid_lock_host(name: &str) -> (Target, MockConnection) {
        let conn = MockConnection::new(name)
            .with_default(CommandLog::new("", "ok", "", 0, 0))
            .with_file(TARGET_LOCK_PATH, Vec::new());
        let handle = conn.clone();
        (
            Target::with_connection(name, TargetState::Enabled, Box::new(conn)),
            handle,
        )
    }

    #[tokio::test]
    async fn update_lock_names_an_invalid_lock_file_instead_of_a_phantom_owner() {
        let (h2, h2_handle) = invalid_lock_host("h2");
        let mut g = HostsGroup::new(vec![enabled("h1"), h2], false);

        let err = g.update_lock().await.expect_err("invalid lock -> abort");

        assert!(matches!(err, HostError::HostsLocked(_)), "{err:?}");
        let msg = err.to_string();
        assert!(
            msg.contains("h2") && msg.contains("invalid (empty or unparseable)"),
            "{msg}"
        );
        assert!(!msg.contains("held by"), "{msg}");
        assert_eq!(h2_handle.file_contents(TARGET_LOCK_PATH).unwrap(), b"");
        assert!(!g.get_mut("h1").unwrap().is_locked().await.unwrap());
    }

    #[tokio::test]
    async fn lock_and_unlock_report_an_invalid_lock_file_as_failed_not_contended() {
        let (h1, handle) = invalid_lock_host("h1");
        let mut g = HostsGroup::new(vec![h1], false);

        let locked = g.lock("").await;
        let LockOutcome::Failed(reason) = &locked["h1"] else {
            panic!("expected Failed, got {:?}", locked["h1"]);
        };
        assert!(
            reason.contains("invalid (empty or unparseable)"),
            "{reason}"
        );
        let unlocked = g.unlock().await;
        assert!(
            matches!(&unlocked["h1"], LockOutcome::Failed(r) if r.contains("--force")),
            "{:?}",
            unlocked["h1"]
        );
        assert_eq!(handle.file_contents(TARGET_LOCK_PATH).unwrap(), b"");

        let names: BTreeSet<String> = ["h1".to_owned()].into();
        let collected = std::sync::Mutex::new(BTreeMap::new());
        g.unlock_force(&names, &collected).await;
        assert_eq!(collected.into_inner().unwrap()["h1"], LockOutcome::Released);
        assert!(handle.file_contents(TARGET_LOCK_PATH).is_none());
    }

    #[tokio::test]
    async fn update_lock_errors_and_releases_on_non_contention_lock_failure() {
        // h2 is free but its atomic lock create fails with a non-contention
        // SFTP error: update_lock must still abort the whole group (we do not
        // own h2) and release the lock h1 took. Fail-closed group ownership.
        let failing = MockConnection::new("h2")
            .with_default(CommandLog::new("", "ok", "", 0, 0))
            .with_exclusive_write_error(TARGET_LOCK_PATH);
        let mut g = HostsGroup::new(
            vec![
                enabled("h1"),
                Target::with_connection("h2", TargetState::Enabled, Box::new(failing)),
            ],
            false,
        );

        let err = g
            .update_lock()
            .await
            .expect_err("non-contention lock failure -> abort");
        assert!(matches!(err, HostError::HostsLocked(_)));
        // The message names the real per-host cause instead of the bare
        // "Hosts locked" literal.
        let msg = err.to_string();
        assert!(msg.starts_with("Hosts locked: "));
        assert!(msg.contains("h2:"));
        assert!(msg.contains("scripted exclusive-create failure"));
        assert!(!g.get_mut("h1").unwrap().is_locked().await.unwrap());
    }

    /// h1 held by another owner, h2 unwritable, h3 free.
    fn two_unlockable_hosts() -> HostsGroup {
        let foreign = MockConnection::new("h1")
            .with_default(CommandLog::new("", "ok", "", 0, 0))
            .with_file(TARGET_LOCK_PATH, b"1700000000:alice:4242:busy".to_vec());
        let failing = MockConnection::new("h2")
            .with_default(CommandLog::new("", "ok", "", 0, 0))
            .with_exclusive_write_error(TARGET_LOCK_PATH);
        HostsGroup::new(
            vec![
                Target::with_connection("h1", TargetState::Enabled, Box::new(foreign)),
                Target::with_connection("h2", TargetState::Enabled, Box::new(failing)),
                enabled("h3"),
            ],
            false,
        )
    }

    #[tokio::test]
    async fn update_lock_names_each_unlockable_host_in_host_order() {
        let mut g = two_unlockable_hosts();

        let err = g
            .update_lock()
            .await
            .expect_err("two hosts cannot be locked");

        let HostError::HostsLocked(refusals) = err else {
            panic!("expected one entry per host, got {err:?}");
        };
        assert_eq!(
            refusals,
            vec![
                LockRefusal {
                    host: "h1".to_owned(),
                    reason: "held by alice since Tuesday, 14.11.2023 22:13 UTC".to_owned(),
                },
                LockRefusal {
                    host: "h2".to_owned(),
                    reason: "sftp error on h2: scripted exclusive-create failure: \
                             /var/lock/mtui.lock"
                        .to_owned(),
                },
            ]
        );
        assert!(!g.get_mut("h3").unwrap().is_locked().await.unwrap());
    }

    #[tokio::test]
    async fn update_lock_failure_still_renders_as_one_hosts_locked_line() {
        let mut g = two_unlockable_hosts();

        let err = g
            .update_lock()
            .await
            .expect_err("two hosts cannot be locked");

        assert_eq!(
            err.to_string(),
            "Hosts locked: h1: held by alice since Tuesday, 14.11.2023 22:13 UTC; \
             h2: sftp error on h2: scripted exclusive-create failure: /var/lock/mtui.lock"
        );
    }

    #[tokio::test]
    async fn lock_and_unlock_fan_out_over_group() {
        let mut g = HostsGroup::new(vec![enabled("h1"), enabled("h2")], false);
        let locked = g.lock("").await;
        assert_eq!(locked["h1"], LockOutcome::Acquired);
        assert_eq!(locked["h2"], LockOutcome::Acquired);
        assert!(g.get_mut("h1").unwrap().is_locked().await.unwrap());
        assert!(g.get_mut("h2").unwrap().is_locked().await.unwrap());

        let unlocked = g.unlock().await;
        assert_eq!(unlocked["h1"], LockOutcome::Released);
        assert_eq!(unlocked["h2"], LockOutcome::Released);
        assert!(!g.get_mut("h1").unwrap().is_locked().await.unwrap());
        assert!(!g.get_mut("h2").unwrap().is_locked().await.unwrap());
    }

    /// `unlock_held` releases only what *this group* took: a same-process lock
    /// it never acquired is left alone and is absent from the outcome map.
    ///
    /// The case that matters is a refhost shared with another loaded template
    /// or another MCP session. Wire ownership is per user+PID, so the sibling's
    /// live hold reads back as "mine" and the whole-group [`unlock`] removes it
    /// mid-transaction — as the second half of this test shows.
    #[tokio::test]
    async fn unlock_held_releases_only_this_groups_own_holds() {
        // `Target::with_connection` builds its lock from `Config::default()`, so
        // that is the identity a same-process sibling's line carries.
        let mine = format!(
            "1700000000:{}:{}",
            mtui_config::Config::default().session_user,
            std::process::id()
        );
        let sibling = MockConnection::new("h2")
            .with_default(CommandLog::new("", "ok", "", 0, 0))
            .with_file(TARGET_LOCK_PATH, mine.clone().into_bytes());
        let sibling_handle = sibling.clone();
        let mut g = HostsGroup::new(
            vec![
                enabled("h1"),
                Target::with_connection("h2", TargetState::Enabled, Box::new(sibling)),
            ],
            false,
        );

        // Only h1 is locked *by this group*; h2 already carries a same-process
        // lock this group never took.
        let names: std::collections::BTreeSet<String> = ["h1".to_owned()].into_iter().collect();
        let locked = g.lock_selected("", &names).await;
        assert_eq!(locked["h1"], LockOutcome::Acquired);

        let released = g.unlock_held().await;
        assert_eq!(released["h1"], LockOutcome::Released);
        assert!(
            !released.contains_key("h2"),
            "a host this group never locked must not even appear: {released:?}"
        );
        assert!(!g.get_mut("h1").unwrap().is_locked().await.unwrap());
        assert!(
            sibling_handle.file_contents(TARGET_LOCK_PATH).is_some(),
            "the sibling's live lock was removed"
        );

        // The contrast: the unscoped fan-out does remove it, because on the
        // wire it is indistinguishable from ours.
        let swept = g.unlock().await;
        assert_eq!(swept["h2"], LockOutcome::Released);
        assert!(sibling_handle.file_contents(TARGET_LOCK_PATH).is_none());
    }

    /// `unlock_held` skips a comment-marked (exclusive) hold — the PI
    /// assignment lock, or an operator's `lock -c <text>` reservation — while
    /// still releasing an ordinary uncommented operation hold.
    #[tokio::test]
    async fn unlock_held_skips_comment_marked_reservations() {
        let reserved = MockConnection::new("h2").with_default(CommandLog::new("", "ok", "", 0, 0));
        let reserved_handle = reserved.clone();
        let mut g = HostsGroup::new(
            vec![
                enabled("h1"),
                Target::with_connection("h2", TargetState::Enabled, Box::new(reserved)),
            ],
            false,
        );

        let marked: std::collections::BTreeSet<String> = ["h2".to_owned()].into_iter().collect();
        g.lock_selected("PI assignment", &marked).await;
        let plain: std::collections::BTreeSet<String> = ["h1".to_owned()].into_iter().collect();
        g.lock_selected("", &plain).await;

        let released = g.unlock_held().await;
        assert_eq!(released["h1"], LockOutcome::Released);
        assert!(
            !released.contains_key("h2"),
            "a comment-marked reservation must not be swept: {released:?}"
        );
        assert!(
            reserved_handle.file_contents(TARGET_LOCK_PATH).is_some(),
            "the reservation was removed"
        );
    }

    #[tokio::test]
    async fn unlock_taken_leaves_a_sibling_groups_hold_untouched() {
        // Two `HostsGroup`s over the *same* wire connection — as if one
        // refhost were attached to two loaded templates sharing this
        // process, the shape defect C fixes: group A locks, group B's
        // `unlock_taken` must not release it even though the wire's
        // PID-based `is_mine` cannot tell the two `Target` objects apart.
        // Mutation to catch: swapping `unlock_taken` for `unlock_selected`
        // removes A's lock from group B.
        let conn = MockConnection::new("h1").with_default(CommandLog::new("", "ok", "", 0, 0));
        let mut group_a = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(conn.clone()),
            )],
            false,
        );
        let mut group_b = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(conn.clone()),
            )],
            false,
        );

        let names: BTreeSet<String> = ["h1".to_owned()].into();
        let locked = group_a.lock_selected("", &names).await;
        assert_eq!(locked["h1"], LockOutcome::Acquired);

        let outcome = group_b.unlock_taken(&names).await;
        assert!(
            matches!(&outcome["h1"], LockOutcome::Skipped(reason) if reason.contains("not locked by this session")),
            "{outcome:?}"
        );
        assert!(
            conn.file_contents(TARGET_LOCK_PATH).is_some(),
            "group B must not release group A's hold"
        );

        // Group A's own `unlock_taken` still releases what it took.
        let released = group_a.unlock_taken(&names).await;
        assert_eq!(released["h1"], LockOutcome::Released);
        assert!(conn.file_contents(TARGET_LOCK_PATH).is_none());
    }

    #[tokio::test]
    async fn update_lock_aborts_on_a_sibling_groups_hold_and_keeps_it() {
        let conn = MockConnection::new("h1").with_default(CommandLog::new("", "ok", "", 0, 0));
        let holders = OpLockHolders::default();
        let mut group_a = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(conn.clone()),
            )],
            false,
        );
        let mut group_b = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(conn.clone()),
            )],
            false,
        );
        group_a.set_op_lock_holders(holders.clone());
        group_b.set_op_lock_holders(holders);

        let names: BTreeSet<String> = ["h1".to_owned()].into();
        group_a.lock_selected("", &names).await;

        let err = group_b
            .update_lock()
            .await
            .expect_err("a sibling's hold must abort the update");
        assert!(matches!(err, HostError::HostsLocked(_)), "{err}");
        assert!(
            conn.file_contents(TARGET_LOCK_PATH).is_some(),
            "the abort rollback removed the sibling's lockfile"
        );
        assert!(group_a.get("h1").unwrap().holds_operation_lock());
    }

    #[tokio::test]
    async fn a_target_added_later_shares_the_groups_op_lock_holders() {
        let holders = OpLockHolders::default();
        let mut g = HostsGroup::new(vec![enabled("h1")], false);
        g.set_op_lock_holders(holders.clone());
        g.add(enabled("h2"));

        for host in ["h1", "h2"] {
            assert!(
                g.get(host).unwrap().op_lock_holders().ptr_eq(&holders),
                "{host} is on its own registry"
            );
        }
    }

    #[tokio::test]
    async fn select_split_carries_the_op_lock_holders_to_both_halves() {
        let holders = OpLockHolders::default();
        let mut g = HostsGroup::new(vec![enabled("h1"), enabled("h2")], false);
        g.set_op_lock_holders(holders.clone());

        let (mut selected, remainder) = g.select_split(Some(&["h1".to_owned()]), false).unwrap();
        // The halves are re-merged after an operation; a target moved between
        // them must not drop off the shared registry.
        selected.merge(remainder);
        selected.add(enabled("h3"));
        for host in ["h1", "h2", "h3"] {
            assert!(
                selected
                    .get(host)
                    .unwrap()
                    .op_lock_holders()
                    .ptr_eq(&holders),
                "{host} is on its own registry"
            );
        }
    }

    #[tokio::test]
    async fn unlock_taken_names_a_sibling_hold_and_does_not_offer_force() {
        let conn = MockConnection::new("h1").with_default(CommandLog::new("", "ok", "", 0, 0));
        let holders = OpLockHolders::default();
        let build = |rrid: &str| {
            let mut g = HostsGroup::new(
                vec![Target::with_connection(
                    "h1",
                    TargetState::Enabled,
                    Box::new(conn.clone()),
                )],
                false,
            );
            g.set_op_lock_holders(holders.clone());
            for t in g.targets_mut() {
                t.set_rrid(rrid);
            }
            g
        };
        let mut group_a = build("SUSE:Maintenance:1:1");
        let mut group_b = build("SUSE:Maintenance:2:2");
        let names: BTreeSet<String> = ["h1".to_owned()].into();
        group_a.lock_selected("", &names).await;

        let outcome = group_b.unlock_taken(&names).await;
        assert!(
            matches!(&outcome["h1"], LockOutcome::Skipped(reason)
                if reason.contains("this mtui process (SUSE:Maintenance:1:1)")
                    && !reason.contains("--force")),
            "{outcome:?}"
        );
        assert!(conn.file_contents(TARGET_LOCK_PATH).is_some());
    }

    #[tokio::test]
    async fn unlock_selected_keeps_this_sessions_reservation() {
        let conn = MockConnection::new("h1").with_default(CommandLog::new("", "ok", "", 0, 0));
        let mut g = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(conn.clone()),
            )],
            false,
        );
        let names: BTreeSet<String> = ["h1".to_owned()].into();
        g.lock_selected("X", &names).await;

        let outcome = g.unlock_selected(&names).await;
        assert!(
            matches!(&outcome["h1"], LockOutcome::Skipped(r) if r.contains("reservation kept")),
            "{outcome:?}"
        );
        assert!(
            conn.file_contents(TARGET_LOCK_PATH).is_some(),
            "an operation release removed the reservation"
        );
        let swept = g.unlock().await;
        assert!(matches!(&swept["h1"], LockOutcome::Skipped(_)), "{swept:?}");
        assert!(conn.file_contents(TARGET_LOCK_PATH).is_some());

        let released = g.unlock_taken(&names).await;
        assert_eq!(released["h1"], LockOutcome::Released);
        assert!(conn.file_contents(TARGET_LOCK_PATH).is_none());
    }

    #[tokio::test]
    async fn unlock_selected_still_releases_an_operation_hold_beside_a_reservation() {
        let mut g = HostsGroup::new(vec![enabled("h1"), enabled("h2")], false);
        let reserved: BTreeSet<String> = ["h1".to_owned()].into();
        let plain: BTreeSet<String> = ["h2".to_owned()].into();
        g.lock_selected("X", &reserved).await;
        g.lock_selected("", &plain).await;

        let both: BTreeSet<String> = ["h1".to_owned(), "h2".to_owned()].into();
        let outcome = g.unlock_selected(&both).await;
        assert_eq!(outcome["h2"], LockOutcome::Released);
        assert!(g.get_mut("h1").unwrap().is_locked().await.unwrap());
        assert!(!g.get_mut("h2").unwrap().is_locked().await.unwrap());
    }

    #[tokio::test]
    async fn unlock_taken_releases_a_comment_marked_hold_from_the_same_session() {
        // `lock -c "reservation"` then a plain `unlock` in the *same* group
        // must still release it: `unlock_taken` checks
        // `holds_operation_lock` (marked or not), not
        // `holds_unmarked_operation_lock` (`unlock_held`'s predicate, which
        // deliberately excludes a comment-marked reservation).
        // Mutation to catch: swapping `holds_operation_lock` for
        // `holds_unmarked_operation_lock` makes this skip instead of release.
        let mut g = HostsGroup::new(vec![enabled("h1")], false);
        let names: BTreeSet<String> = ["h1".to_owned()].into();
        let locked = g.lock_selected("reservation", &names).await;
        assert_eq!(locked["h1"], LockOutcome::Acquired);

        let released = g.unlock_taken(&names).await;
        assert_eq!(released["h1"], LockOutcome::Released);
        assert!(!g.get_mut("h1").unwrap().is_locked().await.unwrap());
    }

    /// The hold record survives a plain read and is cleared by a release, so
    /// `unlock_held` is idempotent rather than repeatedly re-releasing.
    #[tokio::test]
    async fn holds_unmarked_operation_lock_tracks_acquire_and_release() {
        // h2 carries a same-process lock that this group never took — the
        // shared-refhost shape.
        let foreign_pid = format!(
            "1700000000:{}:{}",
            mtui_config::Config::default().session_user,
            std::process::id()
        );
        let sibling = MockConnection::new("h2")
            .with_default(CommandLog::new("", "ok", "", 0, 0))
            .with_file(TARGET_LOCK_PATH, foreign_pid.into_bytes());
        let mut g = HostsGroup::new(
            vec![
                enabled("h1"),
                Target::with_connection("h2", TargetState::Enabled, Box::new(sibling)),
            ],
            false,
        );
        assert!(
            !g.get("h1").unwrap().holds_unmarked_operation_lock(),
            "a fresh target holds nothing"
        );

        let plain: std::collections::BTreeSet<String> = ["h1".to_owned()].into_iter().collect();
        g.lock_selected("", &plain).await;
        assert!(g.get("h1").unwrap().holds_unmarked_operation_lock());

        // Reading a *foreign* host's remote state is not taking it. This is the
        // whole reason the record cannot be derived from the remote line: the
        // line says "mine" (same user + PID) and is not.
        assert!(g.get_mut("h2").unwrap().is_locked().await.unwrap());
        assert!(
            !g.get("h2").unwrap().holds_unmarked_operation_lock(),
            "a read must never establish a hold"
        );

        let first = g.unlock_held().await;
        assert_eq!(first["h1"], LockOutcome::Released);
        assert!(
            !g.get("h1").unwrap().holds_unmarked_operation_lock(),
            "the record must clear on release"
        );
        let second = g.unlock_held().await;
        assert!(
            second.is_empty(),
            "a second pass has nothing left to do: {second:?}"
        );
    }

    #[tokio::test]
    async fn lock_reports_benign_contention_distinct_from_failure() {
        // h1 is free (Acquired); h2 carries a foreign lock (benign Contended);
        // h3's atomic lock create fails with a non-contention SFTP error (real
        // Failed). The command can tell contention apart from a true failure.
        let foreign = MockConnection::new("h2")
            .with_default(CommandLog::new("", "ok", "", 0, 0))
            .with_file(TARGET_LOCK_PATH, b"1700000000:alice:4242:busy".to_vec());
        let failing = MockConnection::new("h3")
            .with_default(CommandLog::new("", "ok", "", 0, 0))
            .with_exclusive_write_error(TARGET_LOCK_PATH);
        let mut g = HostsGroup::new(
            vec![
                enabled("h1"),
                Target::with_connection("h2", TargetState::Enabled, Box::new(foreign)),
                Target::with_connection("h3", TargetState::Enabled, Box::new(failing)),
            ],
            false,
        );

        let outcomes = g.lock("").await;
        assert_eq!(outcomes["h1"], LockOutcome::Acquired);
        assert_eq!(outcomes["h2"], contended_by_alice());
        assert!(
            matches!(&outcomes["h3"], LockOutcome::Failed(_)),
            "a non-contention lock error must be Failed, got {:?}",
            outcomes["h3"]
        );
    }

    #[tokio::test]
    async fn lock_selected_touches_only_named_hosts() {
        // h1 selected + free (Acquired); h2 selected + foreign-locked
        // (Contended); h3 NOT selected -> absent from the map and left unlocked.
        let foreign = MockConnection::new("h2")
            .with_default(CommandLog::new("", "ok", "", 0, 0))
            .with_file(TARGET_LOCK_PATH, b"1700000000:alice:4242:busy".to_vec());
        let mut g = HostsGroup::new(
            vec![
                enabled("h1"),
                Target::with_connection("h2", TargetState::Enabled, Box::new(foreign)),
                enabled("h3"),
            ],
            false,
        );

        let names: std::collections::BTreeSet<String> =
            ["h1".to_owned(), "h2".to_owned()].into_iter().collect();
        let outcomes = g.lock_selected("", &names).await;

        assert_eq!(outcomes["h1"], LockOutcome::Acquired);
        assert_eq!(outcomes["h2"], contended_by_alice());
        assert!(
            !outcomes.contains_key("h3"),
            "unselected host must be absent from the outcome map: {outcomes:?}"
        );
        // The unselected host was never locked.
        assert!(!g.get_mut("h3").unwrap().is_locked().await.unwrap());

        // Rolling back the acquired subset releases h1 without touching h3.
        let released = g.unlock_selected(&names).await;
        assert_eq!(released["h1"], LockOutcome::Released);
        assert!(!released.contains_key("h3"));
        assert!(!g.get_mut("h1").unwrap().is_locked().await.unwrap());
    }

    #[tokio::test]
    async fn lock_and_unlock_skip_an_unconnected_host_without_touching_the_wire() {
        // Mutation to catch: deleting `lock_where`'s/`unlock_where`'s
        // `has_operation_lock` guard reports `Acquired`/`Released` for a
        // target that built no `TargetLock` at all (`Target::lock`/
        // `unlock_reporting` are no-op `Ok(())` when `self.lock == None`).
        let unconnected = Target::new(
            &mtui_config::Config::default(),
            "unconnected",
            TargetState::Enabled,
        );
        let mut g = HostsGroup::new(vec![enabled("h1"), unconnected], false);

        let locked = g.lock("").await;
        assert_eq!(locked["h1"], LockOutcome::Acquired);
        assert_eq!(
            locked["unconnected"],
            LockOutcome::Skipped("not connected".to_owned())
        );

        let unlocked = g.unlock().await;
        assert_eq!(unlocked["h1"], LockOutcome::Released);
        assert_eq!(
            unlocked["unconnected"],
            LockOutcome::Skipped("not connected".to_owned())
        );
    }

    #[tokio::test]
    async fn unlock_reports_benign_contention_distinct_from_release() {
        // h1 is ours (locked below) -> Released; h2 is foreign -> benign
        // Contended (not a failure).
        let foreign = MockConnection::new("h2")
            .with_default(CommandLog::new("", "ok", "", 0, 0))
            .with_file(TARGET_LOCK_PATH, b"1700000000:alice:4242:busy".to_vec());
        let mut g = HostsGroup::new(
            vec![
                enabled("h1"),
                Target::with_connection("h2", TargetState::Enabled, Box::new(foreign)),
            ],
            false,
        );
        let _ = g.lock("").await; // locks h1; h2 stays foreign-locked

        let outcomes = g.unlock().await;
        assert_eq!(outcomes["h1"], LockOutcome::Released);
        assert_eq!(outcomes["h2"], contended_by_alice());
    }

    #[tokio::test]
    async fn unlock_force_removes_a_foreign_lock_unlock_leaves_it() {
        // The same fixture through both entry points: `force` is what turns a
        // foreign lock from Contended into a removed file.
        let foreign = || {
            MockConnection::new("h1")
                .with_default(CommandLog::new("", "ok", "", 0, 0))
                .with_file(TARGET_LOCK_PATH, b"1700000000:alice:4242:busy".to_vec())
        };
        let group = |c: MockConnection| {
            HostsGroup::new(
                vec![Target::with_connection(
                    "h1",
                    TargetState::Enabled,
                    Box::new(c),
                )],
                false,
            )
        };

        let plain = foreign();
        let mut g = group(plain.clone());
        assert_eq!(g.unlock().await["h1"], contended_by_alice());
        assert!(plain.file_contents(TARGET_LOCK_PATH).is_some());

        let forced = foreign();
        let mut g = group(forced.clone());
        let names: BTreeSet<String> = ["h1".to_owned()].into();
        let collected = std::sync::Mutex::new(BTreeMap::new());
        g.unlock_force(&names, &collected).await;
        assert_eq!(collected.into_inner().unwrap()["h1"], LockOutcome::Released);
        assert!(forced.file_contents(TARGET_LOCK_PATH).is_none());
    }

    #[tokio::test]
    async fn operation_group_unlock_forwards_a_failed_release() {
        // Pins that the `impl OperationGroup for HostsGroup` binding forwards
        // the inherent `unlock`'s outcome map rather than re-swallowing it
        // (as the pre-fix `let _ = HostsGroup::unlock(self).await;` did).
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "ok", "", 0, 0))
            .failing_sftp_remove();
        let mut g = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(conn),
            )],
            false,
        );
        let _ = g.lock("").await;

        let outcomes = OperationGroup::unlock(&mut g).await;
        assert!(
            matches!(&outcomes["h1"], LockOutcome::Failed(_)),
            "outcomes: {outcomes:?}"
        );
    }

    #[tokio::test]
    async fn pool_unlock_fans_out_over_group() {
        use crate::target::POOL_LOCK_PATH;
        // Two hosts each carry our pool claim; the fan-out removes both. The
        // claim's user must match the target's identity (config `session_user`,
        // which defaults to $USER), so stamp it dynamically.
        let me = mtui_config::Config::default().session_user;
        let mine = format!("1700000000:{me}:1:mtui pool SUSE:Maintenance:1:2 [me]").into_bytes();
        let c1 = echo("h1").with_file(POOL_LOCK_PATH, mine.clone());
        let c2 = echo("h2").with_file(POOL_LOCK_PATH, mine);
        let (h1, h2) = (c1.clone(), c2.clone());
        let mut g = HostsGroup::new(
            vec![
                Target::with_connection("h1", TargetState::Enabled, Box::new(c1)),
                Target::with_connection("h2", TargetState::Enabled, Box::new(c2)),
            ],
            false,
        );
        // Stamp the group's RRID so both claims are recognised as ours.
        for t in g.data.values_mut() {
            t.set_rrid("SUSE:Maintenance:1:2");
        }
        let names: BTreeSet<String> = ["h1".to_owned(), "h2".to_owned()].into();
        let collected = std::sync::Mutex::new(BTreeMap::new());
        g.pool_unlock_collecting(false, &names, &collected).await;
        assert!(h1.file_contents(POOL_LOCK_PATH).is_none());
        assert!(h2.file_contents(POOL_LOCK_PATH).is_none());
        let collected = collected.into_inner().unwrap();
        assert_eq!(collected["h1"], LockOutcome::Released);
        assert_eq!(collected["h2"], LockOutcome::Released);
    }

    #[tokio::test]
    async fn pool_unlock_skips_an_unconnected_host_without_touching_the_wire() {
        // Mutation to catch: deleting the `has_pool_lock` guard reports
        // `Released` for a target with no built `PoolLock` at all.
        let unconnected = Target::new(
            &mtui_config::Config::default(),
            "unconnected",
            TargetState::Enabled,
        );
        let mut g = HostsGroup::new(vec![unconnected], false);
        let names: BTreeSet<String> = ["unconnected".to_owned()].into();
        let collected = std::sync::Mutex::new(BTreeMap::new());
        g.pool_unlock_collecting(false, &names, &collected).await;
        assert_eq!(
            collected.into_inner().unwrap()["unconnected"],
            LockOutcome::Skipped("not connected".to_owned())
        );
    }

    #[tokio::test]
    async fn pool_unlock_reports_a_foreign_claim_as_contended_and_continues() {
        use crate::target::POOL_LOCK_PATH;
        // h1 is ours, h2 is a foreign template's claim: the fan-out reports h2
        // without aborting and still removes h1's.
        let me = mtui_config::Config::default().session_user;
        let mine = format!("1700000000:{me}:1:mtui pool SUSE:Maintenance:1:2 [me]").into_bytes();
        let foreign = b"1700000000:alice:4242:mtui pool SUSE:Maintenance:9:9 [alice]".to_vec();
        let c1 = echo("h1").with_file(POOL_LOCK_PATH, mine);
        let c2 = echo("h2").with_file(POOL_LOCK_PATH, foreign);
        let (h1, h2) = (c1.clone(), c2.clone());
        let mut g = HostsGroup::new(
            vec![
                Target::with_connection("h1", TargetState::Enabled, Box::new(c1)),
                Target::with_connection("h2", TargetState::Enabled, Box::new(c2)),
            ],
            false,
        );
        for t in g.data.values_mut() {
            t.set_rrid("SUSE:Maintenance:1:2");
        }
        let names: BTreeSet<String> = ["h1".to_owned(), "h2".to_owned()].into();
        let collected = std::sync::Mutex::new(BTreeMap::new());
        g.pool_unlock_collecting(false, &names, &collected).await;
        assert!(h1.file_contents(POOL_LOCK_PATH).is_none());
        // h2's foreign claim is left in place, and named — not swallowed, as
        // the deleted `pool_unlock` did.
        assert!(h2.file_contents(POOL_LOCK_PATH).is_some());
        let collected = collected.into_inner().unwrap();
        assert_eq!(collected["h1"], LockOutcome::Released);
        assert!(
            matches!(&collected["h2"], LockOutcome::Contended(o) if o.by == "alice"),
            "{:?}",
            collected["h2"]
        );
    }

    // --- report_locks (list_locks fan-out) ----------------------------------

    #[tokio::test]
    async fn report_locks_forwards_each_host_in_sorted_order() {
        // h2 is foreign-locked, h1 is free: the sink sees both, sorted by name.
        let c2 = echo("h2").with_file(TARGET_LOCK_PATH, b"1700000000:alice:4242:busy".to_vec());
        let mut g = HostsGroup::new(
            vec![
                Target::with_connection("h2", TargetState::Enabled, Box::new(c2)),
                enabled("h1"),
            ],
            false,
        );
        let mut rows: Vec<(String, LockRow)> = Vec::new();
        g.report_locks(
            |host, _system, row| rows.push((host.to_owned(), row.clone())),
            false,
        )
        .await;
        assert_eq!(rows.len(), 2);
        // BTreeMap → sorted: h1 first (free), then h2 (foreign-locked).
        assert_eq!(rows[0].0, "h1");
        assert!(!rows[0].1.is_locked);
        assert_eq!(rows[1].0, "h2");
        assert!(rows[1].1.is_locked);
        assert!(!rows[1].1.is_mine);
        assert_eq!(rows[1].1.locked_by, "alice");
        assert_eq!(rows[1].1.comment, "busy");
    }

    #[tokio::test]
    async fn report_locks_pool_variant_reads_pool_claims() {
        use crate::target::POOL_LOCK_PATH;
        let c1 = echo("h1").with_file(
            POOL_LOCK_PATH,
            b"1700000000:bob:99:mtui pool SUSE:Maintenance:9:9 [bob]".to_vec(),
        );
        let mut g = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(c1),
            )],
            false,
        );
        let mut rows: Vec<(String, LockRow)> = Vec::new();
        g.report_locks(
            |host, _system, row| rows.push((host.to_owned(), row.clone())),
            true,
        )
        .await;
        assert_eq!(rows.len(), 1);
        assert!(rows[0].1.is_locked);
        assert_eq!(rows[0].1.locked_by, "bob");
        // The pool path surfaces the parsed RRID in the detail slot.
        assert_eq!(rows[0].1.comment, "SUSE:Maintenance:9:9");
    }

    #[tokio::test]
    async fn report_locks_empty_group_calls_sink_zero_times() {
        let mut g = HostsGroup::new(vec![], false);
        let mut n = 0;
        g.report_locks(|_, _, _| n += 1, false).await;
        assert_eq!(n, 0);
    }

    #[tokio::test]
    async fn unlock_suppresses_foreign_lock_and_continues() {
        // h1 is ours (locked below), h2 is foreign: unlock must skip h2 without
        // aborting and still release h1.
        let foreign = MockConnection::new("h2")
            .with_default(CommandLog::new("", "ok", "", 0, 0))
            .with_file(TARGET_LOCK_PATH, b"1700000000:alice:4242:busy".to_vec());
        let mut g = HostsGroup::new(
            vec![
                enabled("h1"),
                Target::with_connection("h2", TargetState::Enabled, Box::new(foreign)),
            ],
            false,
        );
        g.lock("").await; // locks h1; h2 stays foreign-locked
        g.unlock().await;
        assert!(!g.get_mut("h1").unwrap().is_locked().await.unwrap());
        // h2's foreign lock is still present (unlock suppressed the failure).
        assert!(g.get_mut("h2").unwrap().is_locked().await.unwrap());
    }

    // --- fanout_set_repo ---------------------------------------------------

    /// A [`SetRepo`] test double recording `(hostname, op)` per invocation.
    #[derive(Clone, Default)]
    struct RecordingSetRepo {
        seen: Arc<std::sync::Mutex<Vec<(String, RepoOp)>>>,
    }

    #[async_trait::async_trait]
    impl SetRepo for RecordingSetRepo {
        async fn set_repo(&self, target: &mut Target, operation: RepoOp) {
            self.seen
                .lock()
                .unwrap()
                .push((target.hostname().to_owned(), operation));
        }
    }

    #[tokio::test]
    async fn fanout_set_repo_visits_every_host_with_the_operation() {
        let mut g = HostsGroup::new(vec![enabled("h1"), enabled("h2")], false);
        let report = RecordingSetRepo::default();
        g.fanout_set_repo(RepoOp::Add, &report).await;
        let seen = report.seen.lock().unwrap().clone();
        assert_eq!(
            seen,
            vec![
                ("h1".to_owned(), RepoOp::Add),
                ("h2".to_owned(), RepoOp::Add),
            ]
        );
    }

    // --- package_check -----------------------------------------------------

    fn host_with_rpm_output(hostname: &str, stdout: &str) -> Target {
        let conn =
            MockConnection::new(hostname).with_default(CommandLog::new("", stdout, "", 0, 0));
        Target::with_connection(hostname, TargetState::Enabled, Box::new(conn))
    }

    #[tokio::test]
    async fn package_check_records_before_on_pre_and_after_on_post() {
        use mtui_types::package::Package;
        use mtui_types::rpmver::RPMVersion;

        let mut pkg = Package::new("bash");
        pkg.set_required(Some("5.2-1")).unwrap();
        let mut t = host_with_rpm_output("h1", "bash 5.1-1\n");
        t.set_packages(vec![pkg]);
        let mut g = HostsGroup::new(vec![t], false);

        // Pre-pass records the installed version as `before`.
        g.package_check(false).await;
        let before = g.get("h1").unwrap().packages()[0].before().cloned();
        assert_eq!(before, Some(RPMVersion::parse("5.1-1").unwrap()));
        assert!(g.get("h1").unwrap().packages()[0].after().is_none());

        // Post-pass records `after` (same scripted output ⇒ equals `before`,
        // the "package was not updated" state), leaving `before` intact.
        g.package_check(true).await;
        let p = &g.get("h1").unwrap().packages()[0];
        assert_eq!(p.after(), Some(&RPMVersion::parse("5.1-1").unwrap()));
        assert_eq!(p.before(), p.after());
    }

    #[tokio::test]
    async fn package_check_marks_missing_package_before_as_none() {
        use mtui_types::package::Package;

        let mut pkg = Package::new("foo");
        pkg.set_required(Some("1.0-1")).unwrap();
        let mut t = host_with_rpm_output("h1", "package foo is not installed\n");
        t.set_packages(vec![pkg]);
        let mut g = HostsGroup::new(vec![t], false);

        g.package_check(false).await;
        let before_check = g.get("h1").unwrap().packages()[0].before_check().clone();
        assert!(g.get("h1").unwrap().packages()[0].before().is_none());
        // #437: an rpm "is not installed" line is a real observation of
        // absence, not the ambiguous "never checked" state.
        assert_eq!(before_check, VersionCheck::NotInstalled);
    }

    /// #437: a package the version query never mentions at all must be
    /// distinguished from one it reports absent.
    #[tokio::test]
    async fn package_check_marks_unqueried_package_as_unchecked() {
        use mtui_types::package::Package;

        let mut pkg = Package::new("baz");
        pkg.set_required(Some("1.0-1")).unwrap();
        let mut t = host_with_rpm_output("h1", "");
        t.set_packages(vec![pkg]);
        let mut g = HostsGroup::new(vec![t], false);

        g.package_check(false).await;
        let before_check = g.get("h1").unwrap().packages()[0].before_check().clone();
        assert_eq!(before_check, VersionCheck::NotChecked);
    }

    #[tokio::test]
    async fn package_check_selected_leaves_the_omitted_host_untouched() {
        use mtui_types::package::Package;

        let conn1 =
            MockConnection::new("h1").with_default(CommandLog::new("", "bash 5.1-1\n", "", 0, 0));
        let conn2 =
            MockConnection::new("h2").with_default(CommandLog::new("", "bash 5.1-1\n", "", 0, 0));
        let h2 = conn2.clone();
        let mut t1 = Target::with_connection("h1", TargetState::Enabled, Box::new(conn1));
        let mut t2 = Target::with_connection("h2", TargetState::Enabled, Box::new(conn2));
        let mut pkg1 = Package::new("bash");
        pkg1.set_required(Some("5.2-1")).unwrap();
        let mut pkg2 = Package::new("bash");
        pkg2.set_required(Some("5.2-1")).unwrap();
        t1.set_packages(vec![pkg1]);
        t2.set_packages(vec![pkg2]);
        let mut g = HostsGroup::new(vec![t1, t2], false);
        let names: BTreeSet<String> = ["h1".to_owned()].into_iter().collect();

        g.package_check_selected(false, &names).await;

        assert!(g.get("h1").unwrap().packages()[0].before().is_some());
        assert!(
            g.get("h2").unwrap().packages()[0].before().is_none(),
            "the omitted host's before/after must stay untouched"
        );
        assert!(
            h2.commands().is_empty(),
            "the omitted host must draw no query_versions command: {:?}",
            h2.commands()
        );
    }

    #[tokio::test]
    async fn query_versions_selected_leaves_the_omitted_host_untouched() {
        use mtui_types::package::Package;

        let conn1 =
            MockConnection::new("h1").with_default(CommandLog::new("", "bash 5.1-1\n", "", 0, 0));
        let conn2 =
            MockConnection::new("h2").with_default(CommandLog::new("", "bash 5.1-1\n", "", 0, 0));
        let h2 = conn2.clone();
        let mut t1 = Target::with_connection("h1", TargetState::Enabled, Box::new(conn1));
        let mut t2 = Target::with_connection("h2", TargetState::Enabled, Box::new(conn2));
        t1.set_packages(vec![Package::new("bash")]);
        t2.set_packages(vec![Package::new("bash")]);
        let mut g = HostsGroup::new(vec![t1, t2], false);
        let names: BTreeSet<String> = ["h1".to_owned()].into_iter().collect();

        g.query_versions_selected(&names).await;

        assert!(g.get("h1").unwrap().packages()[0].current().is_some());
        assert_eq!(
            g.get("h2").unwrap().packages()[0].current_check(),
            &VersionCheck::NotChecked,
            "the omitted host's current version must stay unchecked"
        );
        assert!(
            h2.commands().is_empty(),
            "the omitted host must draw no query_versions command: {:?}",
            h2.commands()
        );
    }
}
