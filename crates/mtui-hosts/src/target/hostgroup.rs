//! [`HostsGroup`] — a composite over many [`Target`]s.
//!
//! Owns the container + fan-out surface (construction, [`select`](HostsGroup::select),
//! the non-consuming [`select_split`](HostsGroup::select_split) +
//! [`merge`](HostsGroup::merge) pair that keeps unselected hosts through a `-t` subset
//! operation, command and SFTP fan-out), the operation-lock fan-out
//! ([`lock`](HostsGroup::lock) / [`unlock`](HostsGroup::unlock) /
//! [`update_lock`](HostsGroup::update_lock)), and the reboot/reconnect lifecycle
//! ([`reboot`](HostsGroup::reboot) with boot-id verification and optional relock).
//!
//! Code that reaches into higher crates goes through object-safe seams so
//! `mtui-hosts` never depends on `mtui-testreport`: the injected [`PlanProvider`]
//! behind `impl OperationGroup`, and the [`SetRepo`] hook driven by
//! [`fanout_set_repo`](HostsGroup::fanout_set_repo).
//!
//! The internal map is a [`BTreeMap`], so `names()` and iteration are sorted by
//! hostname.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::connection::SftpRead;
use crate::error::{HostError, LockRefusal, Result, unreleased_clause};

use mtui_types::hostlog::{Build, CommandLog};
use mtui_types::package::VersionCheck;
use mtui_types::package_set::PackageDiff;
use mtui_types::system::System;
use mtui_types::url_redaction::sanitize_urls_in_text;

use super::actions::{self, BoxTargetFut, Command, boxed};
use super::locks::{lock_holder_phrase, shown_lock_comment, shown_lock_user};
use super::operation::{
    HostCommandMap, HostPlan, OperationGroup, PlanProvider, RebootFailure, RebootFailureCause,
};
use super::repo_manager::{RepoOp, SetRepo};
use super::{LockKind, LockOwner, LockRow, OpLockHolders, Target};

/// Which hosts a group fan-out covers: `None` is the whole group, `Some` only
/// the named ones. A name not in the group is silently skipped.
pub type Scope<'a> = Option<&'a BTreeSet<String>>;

fn in_scope(scope: Scope<'_>) -> impl Fn(&Target) -> bool + Copy + '_ {
    move |t| scope.is_none_or(|names| names.contains(t.hostname()))
}

/// The per-host result of a group [`lock`](HostsGroup::lock) /
/// [`unlock`](HostsGroup::unlock) fan-out, keyed by hostname.
///
/// The fan-out stays best-effort (one contended host never aborts the batch), but
/// callers must tell benign contention from a real failure.
///
/// * [`Acquired`](LockOutcome::Acquired) / [`Released`](LockOutcome::Released) —
///   succeeded, or a no-op.
/// * [`Contended`](LockOutcome::Contended) — benign: held by another owner
///   ([`HostError::TargetLocked`]); not a failure.
/// * [`Failed`](LockOutcome::Failed) — a real transport/SFTP error, or an invalid
///   lock file ([`HostError::InvalidLockFile`]).
/// * [`Skipped`](LockOutcome::Skipped) — nothing was attempted on the wire (e.g. an
///   unconnected host); the verb never ran, so a caller must not report success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockOutcome {
    /// The operation lock was acquired (or was already ours / a no-op).
    Acquired,
    /// The operation lock was released (or there was nothing to release).
    Released,
    /// The lock is held by another owner — benign contention, not a failure.
    /// Carries the owner already loaded, so the report can name them without another
    /// round-trip.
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

impl From<LostHoldKind> for LockKind {
    fn from(kind: LostHoldKind) -> Self {
        match kind {
            LostHoldKind::OperationLock => Self::Op,
            LostHoldKind::PoolClaim => Self::Pool,
        }
    }
}

/// Whether the reboot proved the hold gone or only failed to re-take it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LostHoldProof {
    /// Another owner claimed a hold this session had in the gap. The hold is gone.
    Proven,
    /// The re-take failed with a transport error or found a corrupt line. No wipe is
    /// proven, so the record is kept: dropping it would make a later plain `unlock`
    /// skip the host and strand the corrupt file. A re-take that created the file but
    /// could not write it leaves a record of that file instead, until it is gone. Also
    /// a relock refused where this session held no lock before the reboot.
    Unproven,
    /// The hold was on record only as a file left, which could not be read before the
    /// reboot. Either it is a reservation not found afterwards, which is not re-taken, as
    /// nothing says that the host was ever reserved, or the host did not reconnect.
    Unread,
}

/// A hold this session recorded before a reboot that could not be re-taken
/// afterwards, or a relock comment's lock that could not be taken: another owner
/// claimed the host in the gap, or the re-take failed and the host may be unlocked.
///
/// A lost hold does not change the reboot outcome; it is reported through the display layer
/// instead. A proven loss drops its in-memory record, so a later `unlock` stops
/// claiming it; an unproven one keeps it, or a record of the file the re-take
/// itself left, since the hold may still be ours and a corrupt file must stay
/// visible to the next release attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LostHold {
    /// The host the hold was lost on.
    pub host: String,
    /// Which hold was lost.
    pub kind: LostHoldKind,
    /// The comment the lost hold carried.
    pub comment: String,
    /// Why the hold is reported: the other owner's lock line for a refusal;
    /// `{error}; the host may be unlocked` for any other failure. For an
    /// [`Unread`](LostHoldProof::Unread) hold, the error of the read and what is known
    /// of the lock now.
    pub reason: String,
    /// Whether the loss is proven or not; a proven loss drops its record.
    pub proof: LostHoldProof,
}

impl LostHold {
    /// The operator-facing one-liner. A proven loss reads "reboot cleared …"; an
    /// unproven one reads "re-take … failed" (no wipe is
    /// claimed), an unread one "reboot may have cleared …".
    #[must_use]
    pub fn describe(&self) -> String {
        let comment = shown_lock_comment(&self.comment);
        if self.proof == LostHoldProof::Unread {
            return format!(
                "{}: reboot may have cleared the {} ({}); {}",
                self.host,
                self.kind.as_str(),
                comment,
                self.reason
            );
        }
        if self.proof == LostHoldProof::Unproven {
            if comment.is_empty() && self.kind == LostHoldKind::OperationLock {
                return format!(
                    "{}: re-take of the operation lock failed; {}",
                    self.host, self.reason
                );
            }
            return format!(
                "{}: re-take of the {} ({}) failed; {}",
                self.host,
                self.kind.as_str(),
                comment,
                self.reason
            );
        }
        if comment.is_empty() && self.kind == LostHoldKind::OperationLock {
            return format!(
                "{}: reboot cleared the operation lock; {}",
                self.host, self.reason
            );
        }
        format!(
            "{}: reboot cleared the {} ({}); {}",
            self.host,
            self.kind.as_str(),
            comment,
            self.reason
        )
    }
}

/// Records a hold the reboot wiped and could not be re-taken, warning once. A
/// proven loss also drops the target's in-memory record.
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
        target.forget_hold(kind.into());
    } else {
        tracing::warn!(loss = %loss.describe(), "hold may be lost across the reboot");
    }
    lost.lock().unwrap().push(loss);
}

/// Re-takes the operation lock a reboot may have wiped, or takes the relock
/// comment's where this target held none. A foreign owner is a proven loss only
/// of a lock that was held, any other failure an unproven one. A line that landed
/// although the call failed stays: it is the hold the user asked to keep.
async fn reapply_operation_hold(
    t: &mut Target,
    lost: &std::sync::Mutex<Vec<LostHold>>,
    comment: &str,
) {
    let held_before = t.holds_operation_lock();
    match t.lock(comment).await {
        Ok(()) => {}
        Err(HostError::TargetLocked(reason)) => {
            record_hold_loss(
                t,
                lost,
                LostHoldKind::OperationLock,
                comment.to_owned(),
                reason,
                if held_before {
                    LostHoldProof::Proven
                } else {
                    LostHoldProof::Unproven
                },
            );
        }
        Err(e) => {
            record_hold_loss(
                t,
                lost,
                LostHoldKind::OperationLock,
                comment.to_owned(),
                format!("{e}; the host may be unlocked"),
                LostHoldProof::Unproven,
            );
        }
    }
}

/// Re-takes the pool claim a reboot wiped. A refused claim is a proven loss, a
/// failed one an unproven one.
async fn reapply_pool_hold(t: &mut Target, lost: &std::sync::Mutex<Vec<LostHold>>, comment: &str) {
    match t.pool_claim(comment).await {
        Ok(true) => {}
        Ok(false) => {
            let owner = t.loaded_owner(LockKind::Pool);
            record_hold_loss(
                t,
                lost,
                LostHoldKind::PoolClaim,
                comment.to_owned(),
                if owner.by.is_empty() {
                    "pool claim held by another template".to_owned()
                } else {
                    format!(
                        "pool claim held by {} since {}",
                        shown_lock_user(&owner.by),
                        owner.since
                    )
                },
                LostHoldProof::Proven,
            );
        }
        Err(e) => {
            record_hold_loss(
                t,
                lost,
                LostHoldKind::PoolClaim,
                comment.to_owned(),
                format!("{e}; the host may be unlocked"),
                LostHoldProof::Unproven,
            );
        }
    }
}

/// What this session holds of `t`'s `kind` lock as a reboot is about to wipe it. A
/// reservation or claim on record only as a file left is read first: held when it
/// is there, `Err` with its comment and the reason when that cannot be told.
async fn hold_before_reboot(
    t: &mut Target,
    kind: LockKind,
) -> std::result::Result<Option<String>, UnreadHold> {
    if let Some(comment) = t.left_comment(kind)
        && let Err(e) = t.settle_left_lock(kind).await
        && t.read_no_lock(kind)
    {
        return Err(UnreadHold {
            comment,
            error: e.to_string(),
        });
    }
    Ok(t.held_comment(kind))
}

/// Reports a hold that could not be read before the reboot; `now` ends the line.
fn record_unread_hold(
    t: &mut Target,
    lost: &std::sync::Mutex<Vec<LostHold>>,
    kind: LostHoldKind,
    UnreadHold { comment, error }: &UnreadHold,
    now: &str,
) {
    record_hold_loss(
        t,
        lost,
        kind,
        comment.clone(),
        format!("its file could not be read before ({error}); {now}"),
        LostHoldProof::Unread,
    );
}

/// Who holds `t`'s operation lock as of its last load, for a line about a
/// reservation that is gone.
fn operation_lock_now(t: &Target) -> String {
    if let Some(comment) = t.held_comment(LockKind::Op) {
        return format!(
            "this session holds the lock now ({})",
            shown_lock_comment(&comment)
        );
    }
    let owner = t.loaded_owner(LockKind::Op);
    if owner.by.is_empty() {
        "the host may be unlocked".to_owned()
    } else {
        format!(
            "the lock is {} now",
            lock_holder_phrase(&owner, &t.lock_user())
        )
    }
}

/// What a reboot fan-out took with it: the per-host outcomes plus the holds
/// the reboot wiped that could not be re-taken.
#[derive(Debug, Default)]
pub struct RebootReport {
    /// Each rebooted host's outcome, keyed by hostname.
    pub outcomes: BTreeMap<String, Result<()>>,
    /// One entry per hold the reboot wiped that could not be re-taken (record dropped
    /// if another owner claimed it, kept if the re-take failed or hit a corrupt line),
    /// or relock comment's lock that could not be taken, or hold that could not be
    /// read before the reboot.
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
#[derive(Debug)]
struct HeldHolds {
    /// The operation-lock comment this session stamped, if it holds one.
    op: std::result::Result<Option<String>, UnreadHold>,
    /// The pool-claim comment this session stamped, if it holds one.
    pool: std::result::Result<Option<String>, UnreadHold>,
}

/// A hold on record only as a file left, which could not be read.
#[derive(Debug)]
struct UnreadHold {
    comment: String,
    error: String,
}

/// A composite over a group of [`Target`]s, keyed by hostname, scoped to a single
/// user command. See the module docs for the seam layout.
pub struct HostsGroup {
    data: BTreeMap<String, Target>,
    /// Whether the session is interactive: the spinner/prompt seam for the fan-out
    /// helpers.
    is_repl: bool,
    /// The injected update-workflow doer/check resolver. Held as `mtui-hosts`' own
    /// [`PlanProvider`] to keep the crate graph acyclic; injected via
    /// [`set_plan_provider`](Self::set_plan_provider). When absent,
    /// [`OperationGroup::plans`] returns [`HostError::NoPlanProvider`].
    plan_provider: Option<Arc<dyn PlanProvider>>,
    /// The session-level serialised [`Prompter`](crate::Prompter), or `None` under
    /// headless callers (`mtui-mcp`). Pushed down via
    /// [`set_prompter`](Self::set_prompter), which installs the derived command-timeout
    /// prompt on every member; `None` keeps a timeout an immediate abort.
    prompter: Option<crate::Prompter>,
    /// Maximum hosts fanned out concurrently, pushed down from `[connection]
    /// max_parallel`. `0` means unconfigured and the fan-out applies its own default.
    max_parallel: usize,
    /// Cooperative cancellation seam, pushed down via
    /// [`set_cancel_token`](Self::set_cancel_token). Only explicit call-site checkpoints
    /// consult it; a parallel fan-out is never interrupted part-way.
    cancel: CancellationToken,
    /// The registry that lets members tell a sibling group's operation lock from their
    /// own; `None` leaves each member on its own.
    op_lock_holders: Option<OpLockHolders>,
    /// Package names the removal guard protects on top of its built-in list,
    /// pushed down from `[target] protected_packages`.
    extra_protected_packages: Vec<String>,
}

impl HostsGroup {
    /// Builds a group from `hosts`, keyed by [`Target::hostname`].
    ///
    /// `is_repl`: `true` for the REPL (spinner/prompt seam on), `false` for headless
    /// callers such as `mtui-mcp`.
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
            extra_protected_packages: Vec::new(),
        }
    }

    /// Sets the package names the removal guard protects on top of its
    /// built-in list.
    pub fn set_extra_protected_packages(&mut self, names: Vec<String>) {
        self.extra_protected_packages = names;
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
    /// Pushed down from `mtui-core::Session` on every activation. Only explicit
    /// call-site checkpoints consult it (see [`cancel_requested`](Self::cancel_requested)).
    pub fn set_cancel_token(&mut self, cancel: CancellationToken) {
        self.cancel = cancel;
    }

    /// `true` once cooperative cancellation has been requested for this group.
    ///
    /// Polled by the long serial flows in `mtui-testreport` at their own boundaries.
    /// The parallel fan-out deliberately does **not** consult it: a host dropped
    /// mid-batch would be indistinguishable from one that ran and succeeded.
    #[must_use]
    pub fn cancel_requested(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Swaps in a fresh (never-cancelled) token and returns the previous one.
    ///
    /// For recovery work that must run *because* the flow is stopping (the rollback
    /// downgrade), whose checkpoint before the transaction would otherwise abort the
    /// recovery before anything is sent. Callers restore the token afterwards.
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
    /// Pushed down by the report lifecycle. `0` leaves the fan-out primitive's default
    /// in effect.
    pub fn set_max_parallel(&mut self, max_parallel: usize) {
        self.max_parallel = max_parallel;
    }

    /// Injects the update-workflow [`PlanProvider`] (builder-style), enabling the
    /// [`OperationGroup`] surface (install / uninstall).
    ///
    /// For tests that own the group by value; production injects through
    /// [`set_plan_provider`](Self::set_plan_provider).
    #[must_use]
    pub fn with_plan_provider(mut self, provider: Arc<dyn PlanProvider>) -> Self {
        self.plan_provider = Some(provider);
        self
    }

    /// Injects the update-workflow [`PlanProvider`] in place.
    ///
    /// Called by `mtui-testreport`'s `perform_install` / `perform_uninstall`
    /// immediately before driving the [`Operation`](super::operation::Operation)
    /// template. Injecting at the point of use rather than at construction is
    /// deliberate: a `HostsGroup` is built in many places, and wiring any one can omit
    /// would silently disable `install`. Without a provider,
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

    /// Reconciles the group's session mode to `is_repl` at **load time**, once, before
    /// any host is added or fan-out runs; the session is the single source of truth, not
    /// a runtime toggle.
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
        self.select_split(hosts, enabled)
            .map(|(selected, _)| selected)
    }

    /// A group over `targets` carrying this group's pushed-down session state:
    /// session mode, plan provider, `max_parallel`, cancellation token,
    /// prompter, operation-lock registry and extra protected packages.
    fn sibling_group(&self, targets: Vec<Target>) -> HostsGroup {
        let mut group = HostsGroup::new(targets, self.is_repl);
        group.plan_provider = self.plan_provider.clone();
        group.max_parallel = self.max_parallel;
        group.cancel = self.cancel.clone();
        group.prompter = self.prompter.clone();
        group.op_lock_holders = self.op_lock_holders.clone();
        group.extra_protected_packages = self.extra_protected_packages.clone();
        group
    }

    /// Splits the group into the `-t` selection and the unselected remainder,
    /// preserving both halves.
    ///
    /// The non-consuming counterpart to [`select`](Self::select), which **drops** the
    /// rest because a `Target` owns a live connection: the caller runs the operation
    /// over the selected subset, then [`merge`](Self::merge)s the remainder back.
    ///
    /// Selection semantics match `select`: `hosts = None` selects every host (or, when
    /// `enabled`, only non-disabled ones); `hosts = Some([..])` selects exactly those
    /// (again filtered by `enabled`). Everything else lands in the remainder. Both
    /// groups inherit `interactive`, the [`PlanProvider`], the `max_parallel` bound, the
    /// cancellation token, and the [`Prompter`](crate::Prompter).
    ///
    /// # Errors
    ///
    /// [`HostError::NotConnected`] when a named host is not a member of the group.
    pub fn select_split(
        mut self,
        hosts: Option<&[String]>,
        enabled: bool,
    ) -> Result<(HostsGroup, HostsGroup)> {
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
        for (hn, t) in std::mem::take(&mut self.data) {
            let named = hosts.is_none_or(|names| names.contains(&hn));
            if named && (!enabled || is_enabled(&t)) {
                selected.push(t);
            } else {
                remainder.push(t);
            }
        }

        Ok((self.sibling_group(selected), self.sibling_group(remainder)))
    }

    /// Folds every target of `other` into `self`, keyed by hostname, via
    /// [`add`](Self::add) (last-writer-wins on a collision; callers pass disjoint
    /// halves).
    pub fn merge(&mut self, other: HostsGroup) {
        for t in other.data.into_values() {
            self.add(t);
        }
    }

    /// Adds (or replaces) a target in the group, keyed by hostname (last-writer-wins).
    /// Connection building and autoconnect stay in the `add_host` command.
    ///
    /// When the group carries a [`Prompter`](crate::Prompter) (see
    /// [`set_prompter`](Self::set_prompter)), the incoming target inherits its
    /// command-timeout prompt, so targets moved in by [`merge`](Self::merge) or added
    /// later still surface it.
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
    /// Only detaches it: dropping a `Target` never runs [`Target::close`], so the caller
    /// (`remove_host`) must [`close`](Target::close) the returned target to release its
    /// remote locks.
    pub fn remove(&mut self, hostname: &str) -> Option<Target> {
        self.data.remove(hostname)
    }

    /// Runs a command across the group in parallel.
    ///
    /// `cmd` accepts a single string (run on every host) or a per-host
    /// [`Command::PerHost`] map (hosts absent from the map are skipped).
    ///
    /// Returns the covered hosts that the command was certainly never sent to,
    /// disabled ones included.
    pub async fn run(&mut self, cmd: impl Into<Command>) -> BTreeSet<String> {
        actions::run_command(&mut self.data, cmd, self.is_repl, self.max_parallel).await
    }

    /// Runs a per-host command map like [`run`](Self::run), with `note` recording on
    /// each enabled host what its command may leave there.
    ///
    /// The record is made as the host's turn comes, so an abort leaves none on a host
    /// still queued, and one on a host still being redialled. A host whose command was
    /// never sent keeps the records it had, and is returned as by [`run`](Self::run).
    pub async fn run_recorded(
        &mut self,
        commands: BTreeMap<String, String>,
        note: impl Fn(&mut Target) + Sync,
    ) -> BTreeSet<String> {
        let (commands, note) = (&commands, &note);
        self.collect_fanout(
            "run",
            |t| commands.contains_key(t.hostname()),
            |t| {
                let command = commands
                    .get(t.hostname())
                    .expect("host was filtered to be covered");
                boxed(async move { (!t.run_recorded(command, note).await).then_some(()) })
            },
        )
        .await
        .into_keys()
        .collect()
    }

    /// Drives `op` over every target `select` admits, in parallel, under a
    /// spinner labelled `desc`.
    async fn fanout<'t, S, F>(&'t mut self, desc: &str, select: S, op: F)
    where
        S: FnMut(&Target) -> bool,
        F: Fn(&'t mut Target) -> BoxTargetFut<'t>,
    {
        actions::run_fanout(
            &mut self.data,
            self.is_repl,
            self.max_parallel,
            Some(desc),
            select,
            op,
        )
        .await;
    }

    /// [`fanout`](Self::fanout) where `op` yields a per-host value, inserted
    /// into the caller-owned `sink` as each host finishes; `None` leaves the
    /// host out. The caller owns the map when it applies a wall-clock budget:
    /// a returned map would be dropped with the abandoned future.
    async fn collect_fanout_into<'t, T, H, S, F>(
        &'t mut self,
        desc: &str,
        select: S,
        sink: H,
        op: F,
    ) where
        T: Send + 't,
        H: std::ops::Deref<Target = std::sync::Mutex<BTreeMap<String, T>>> + Clone + Send + 't,
        S: FnMut(&Target) -> bool,
        F: Fn(&'t mut Target) -> BoxTargetFut<'t, Option<T>>,
    {
        self.fanout(desc, select, |t| {
            let sink = sink.clone();
            let host = t.hostname().to_owned();
            let outcome = op(t);
            boxed(async move {
                if let Some(value) = outcome.await {
                    sink.lock().unwrap().insert(host, value);
                }
            })
        })
        .await;
    }

    /// [`collect_fanout_into`](Self::collect_fanout_into) into a map owned by
    /// this call, keyed by hostname so the result is deterministic regardless
    /// of completion order.
    pub(super) async fn collect_fanout<'t, T, S, F>(
        &'t mut self,
        desc: &str,
        select: S,
        op: F,
    ) -> BTreeMap<String, T>
    where
        T: Send + 't,
        S: FnMut(&Target) -> bool,
        F: Fn(&'t mut Target) -> BoxTargetFut<'t, Option<T>>,
    {
        let sink = Arc::new(std::sync::Mutex::new(BTreeMap::new()));
        self.collect_fanout_into(desc, select, Arc::clone(&sink), op)
            .await;
        std::mem::take(&mut *sink.lock().unwrap())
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

    /// Reads `remote` into memory from every enabled host in parallel, each retaining
    /// at most `max_bytes` (`0` = unlimited) and reporting its file size and whether the
    /// content was cut. `scope` narrows the fan-out (see [`Scope`]).
    ///
    /// Returns one entry per *attempted* host keyed by hostname; [`Disabled`] hosts are
    /// absent. Unknown names are silently skipped; a caller that must refuse them checks
    /// [`names`](Self::names) first (the MCP `get` tool does).
    ///
    /// [`Disabled`]: super::TargetState::Disabled
    pub async fn sftp_read_capped(
        &mut self,
        remote: &Path,
        max_bytes: usize,
        scope: Scope<'_>,
    ) -> BTreeMap<String, std::result::Result<SftpRead, String>> {
        self.collect_fanout("FileDownload", in_scope(scope), |t| {
            let remote = remote.to_path_buf();
            // `None` = not attempted (disabled): the host stays out of the map.
            boxed(async move { t.sftp_read_capped(&remote, max_bytes).await })
        })
        .await
    }

    /// Uploads already-decoded bytes to `remote` on every enabled host in parallel,
    /// sharing one allocation across the fan-out.
    ///
    /// The in-band counterpart of [`sftp_put`](Self::sftp_put): the payload comes from
    /// the caller (the MCP `put` tool). Returns one entry per attempted host like
    /// [`sftp_read_capped`](Self::sftp_read_capped); `scope` narrows the fan-out (see
    /// [`Scope`]).
    pub async fn sftp_put_bytes(
        &mut self,
        data: &[u8],
        remote: &Path,
        scope: Scope<'_>,
    ) -> BTreeMap<String, std::result::Result<(), String>> {
        // One allocation shared across hosts; the caller has already size-capped the payload.
        let shared: Arc<[u8]> = Arc::from(data);
        self.collect_fanout("FileUpload", in_scope(scope), |t| {
            let shared = Arc::clone(&shared);
            let remote = remote.to_path_buf();
            boxed(async move { t.sftp_put_bytes(&shared, &remote).await })
        })
        .await
    }

    /// Locks every host in `scope` for `comment`, best-effort: a
    /// [`HostError::TargetLocked`] from a foreign-owned host is suppressed so one
    /// contended host never aborts the fan-out, and other transport errors are logged,
    /// not propagated.
    ///
    /// A lock that landed although taking it failed is released again; the
    /// [`Failed`](LockOutcome::Failed) reason says so when it stays. A hold from before the
    /// call is kept. The relock of [`reboot_selected`](Self::reboot_selected) does not come
    /// through here: it keeps what landed and reports the failure in
    /// [`RebootReport::lost_holds`].
    ///
    /// Returns each host's [`LockOutcome`] keyed by hostname, so a command can report real
    /// failures while leaving benign [`Contended`](LockOutcome::Contended) hosts
    /// unreported. Unknown names in `scope` are silently skipped; callers that serialize
    /// a remote transaction on a `-t` subset lock exactly that subset.
    pub async fn lock(&mut self, comment: &str, scope: Scope<'_>) -> BTreeMap<String, LockOutcome> {
        self.collect_fanout("lock", in_scope(scope), |t| {
            let comment = comment.to_owned();
            boxed(async move {
                // Unread, the file may hold a reservation, which a failure of this call
                // would undo as its own.
                if let Err(e) = t.settle_left_lock(LockKind::Op).await
                    && t.read_no_lock(LockKind::Op)
                {
                    tracing::warn!(host = %t.hostname(), error = %e, "lock failed");
                    return Some(LockOutcome::Failed(e.to_string()));
                }
                Some(if !t.has_lock(LockKind::Op) {
                    LockOutcome::Skipped("not connected".to_owned())
                } else {
                    let held_before = t.holds_operation_lock();
                    let reserved = t.reservation();
                    match t.lock(&comment).await {
                        Ok(()) => LockOutcome::Acquired,
                        Err(HostError::TargetLocked(msg)) => {
                            tracing::debug!(host = %t.hostname(), %msg, "lock: held by another owner, skipping");
                            LockOutcome::Contended(t.loaded_owner(LockKind::Op))
                        }
                        Err(e) => {
                            tracing::warn!(host = %t.hostname(), error = %e, "lock failed");
                            let Err(e) = settle_failed_lock(t, e, reserved).await else {
                                return Some(LockOutcome::Acquired);
                            };
                            let mut reason = e.to_string();
                            if !held_before
                                && !matches!(
                                    e,
                                    HostError::InvalidLockFile { .. }
                                        | HostError::CreatedNotWritten { .. }
                                )
                            {
                                reason.push_str(&undo_failed_lock(t, &comment).await);
                            }
                            LockOutcome::Failed(reason)
                        }
                    }
                })
            })
        })
        .await
    }

    /// Releases every host's operation lock in `scope`, best-effort, via the per-target
    /// [`Target::unlock`] (which suppresses [`HostError::TargetLocked`] for a foreign
    /// lock). Returns each host's [`LockOutcome`] keyed by hostname.
    ///
    /// A scoped unlock rolls back a partial scoped [`lock`](Self::lock): an aborted
    /// subset operation unlocks exactly the hosts it acquired.
    pub async fn unlock(&mut self, scope: Scope<'_>) -> BTreeMap<String, LockOutcome> {
        self.unlock_collecting(in_scope(scope)).await
    }

    /// Releases the named hosts' operation lock **including one owned by
    /// another user or session**, best-effort, otherwise identical to
    /// [`unlock`](Self::unlock).
    ///
    /// The fan-out behind `unlock --force`: a foreign lock is removed rather than
    /// reported as [`Contended`](LockOutcome::Contended).
    ///
    /// Outcomes land in `collected` as each host finishes, because the caller applies
    /// the wall-clock budget and a returned map would be dropped with the abandoned
    /// future.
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
    /// For a caller cleaning up after an aborted operation of its own (the MCP
    /// `job_cancel` force-abort path). [`unlock`](Self::unlock) removes every lock the
    /// *process* owns, and wire ownership is per-PID, so on a refhost shared between two
    /// loaded templates or MCP sessions it would sweep up a sibling's live hold. Scoping
    /// on [`Target::holds_unmarked_operation_lock`] separates those and skips
    /// comment-marked exclusive reservations (the PI assignment lock, an operator's
    /// `lock <text>`). A lock file this group created but could not write is released
    /// too, unless it turns out to hold such a reservation.
    ///
    /// The caller applies a wall-clock budget and owns `collected`, as for
    /// [`unlock_force`](Self::unlock_force). Every host to release is in it from the start,
    /// `None` until its release ends, so a cut-off call tells which are still open. A host
    /// this group never locked is absent, so `Released` means a hold really was dropped.
    /// A reservation found in a file left ends as [`Skipped`](LockOutcome::Skipped).
    ///
    /// **Residual**: two groups in one process that both locked the same host, or an
    /// operator's bare `lock` on a group that later ran an operation, are
    /// indistinguishable.
    pub async fn unlock_held(
        &mut self,
        collected: &std::sync::Mutex<BTreeMap<String, Option<LockOutcome>>>,
    ) {
        let held =
            |t: &Target| t.holds_unmarked_operation_lock() || t.may_have_left_file(LockKind::Op);
        collected.lock().unwrap().extend(
            self.targets()
                .filter(|t| held(t))
                .map(|t| (t.hostname().to_owned(), None)),
        );
        self.collect_fanout_into("unlock", held, collected, |t| {
            boxed(async move { Some(Some(release_operation_lock(t, false).await)) })
        })
        .await;
    }

    /// Releases the named hosts' operation lock **only where this group's own
    /// [`Target`] object took it** ([`Target::holds_operation_lock`]),
    /// best-effort, otherwise identical to [`unlock`](Self::unlock).
    ///
    /// Backs the `unlock` command's plain (no `--force`) path: a sibling [`HostsGroup`]
    /// sharing this refhost survives, which the wire's PID-based `is_mine` cannot
    /// guarantee inside one process. A comment-marked hold counts too (unlike
    /// [`unlock_held`](Self::unlock_held)), so `lock -c "reservation"` stays releasable
    /// by a plain `unlock`.
    ///
    /// A host with no built lock reports [`Skipped`](LockOutcome::Skipped)`("not
    /// connected")`; one connected but not held by this instance reports `Skipped` with a
    /// `list_locks`/`--force` pointer, never attempting the release.
    ///
    /// A lock file this instance created but could not write is released like a hold. A
    /// hold found replaced by another owner's lock is dropped from the record. Where
    /// this instance holds nothing, another lock of the process is left alone and reported
    /// as `Skipped`.
    ///
    /// The in-memory hold record survives a reboot (only `/var/lock` is wiped) and both
    /// reboot paths re-apply it on reconnect, so the lock stays releasable by a plain
    /// `unlock`; a hold that could not be re-taken is reported.
    pub async fn unlock_taken(
        &mut self,
        names: &std::collections::BTreeSet<String>,
    ) -> BTreeMap<String, LockOutcome> {
        self.collect_fanout(
            "unlock",
            |t| names.contains(t.hostname()),
            |t| {
                boxed(async move {
                    Some(if !t.has_lock(LockKind::Op) {
                        LockOutcome::Skipped("not connected".to_owned())
                    } else if !t.holds_operation_lock()
                        && !t.may_have_left_file(LockKind::Op)
                        && t.reservation().is_none()
                    {
                        LockOutcome::Skipped(match t.sibling_operation_holder() {
                            Some(label) => format!(
                                "held by {}; release it there",
                                super::sibling_holder_name(&label)
                            ),
                            None => format!(
                                "not locked by this session; check list_locks, or unlock -t {} \
                                 --force",
                                t.hostname()
                            ),
                        })
                    } else {
                        let outcome = match t.unlock_own().await {
                            Ok(false) => LockOutcome::Skipped(
                                "the lock this session had is gone, but another one of this \
                                 mtui process is on the host; check list_locks"
                                    .to_owned(),
                            ),
                            released => {
                                release_outcome(released.map(drop), || t.loaded_owner(LockKind::Op))
                            }
                        };
                        // Kept, a reservation given up here would come back with the next lock.
                        if !matches!(outcome, LockOutcome::Failed(_)) {
                            t.forget_hold(LockKind::Op);
                        }
                        outcome
                    })
                })
            },
        )
        .await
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
    /// [`unlock_force`](Self::unlock_force). `force` also removes a foreign-owned lock.
    ///
    /// Without `force`, a comment-marked hold of this session's own (an operator's
    /// `lock -c` reservation) is [`Skipped`](LockOutcome::Skipped): only the explicit
    /// [`unlock_taken`](Self::unlock_taken) may drop a reservation. A lock file left
    /// on record is read first, as it may hold one; unread, it stays.
    async fn unlock_where<S>(
        &mut self,
        select: S,
        force: bool,
        collected: &std::sync::Mutex<BTreeMap<String, LockOutcome>>,
    ) where
        S: Fn(&Target) -> bool + Send + Sync,
    {
        self.collect_fanout_into("unlock", select, collected, |t| {
            boxed(async move { Some(release_operation_lock(t, force).await) })
        })
        .await;
    }

    /// Releases the named hosts' pool claim into the caller-owned `collected`,
    /// best-effort. A claim owned by another template lands as
    /// [`Contended`](LockOutcome::Contended); `force` removes those too. The map is
    /// caller-owned for the same reason as [`unlock_force`](Self::unlock_force).
    pub async fn pool_unlock_collecting(
        &mut self,
        force: bool,
        names: &BTreeSet<String>,
        collected: &std::sync::Mutex<BTreeMap<String, LockOutcome>>,
    ) {
        self.collect_fanout_into(
            "pool_unlock",
            |t| names.contains(t.hostname()),
            collected,
            |t| {
                boxed(async move {
                    Some(if !t.has_lock(LockKind::Pool) {
                        LockOutcome::Skipped("not connected".to_owned())
                    } else {
                        release_outcome(t.unlock_reporting(LockKind::Pool, force).await, || {
                            t.loaded_owner(LockKind::Pool)
                        })
                    })
                })
            },
        )
        .await;
    }

    /// Disconnects every host, optionally rebooting or powering them off.
    ///
    /// Delegates to [`Target::close`], which best-effort unlocks the operation and pool
    /// locks, then reboots (`Some("reboot")`), powers off (`Some("poweroff")` → shell
    /// `halt`), or closes (`None`). Unlike [`reboot`](Self::reboot) it never
    /// reconnects; the caller applies the overall wait budget.
    ///
    /// Returns each host's teardown outcome keyed by hostname, so `quit` can name a host
    /// that failed to disconnect.
    pub async fn close(&mut self, action: Option<&str>) -> BTreeMap<String, Result<()>> {
        let collected = std::sync::Mutex::new(BTreeMap::new());
        self.close_collecting(action, &collected).await;
        collected.into_inner().unwrap()
    }

    /// As [`close`](Self::close), but outcomes land in `collected` as each host finishes,
    /// for a caller that applies a wall-clock budget (see
    /// [`unlock_force`](Self::unlock_force)).
    pub async fn close_collecting(
        &mut self,
        action: Option<&str>,
        collected: &std::sync::Mutex<BTreeMap<String, Result<()>>>,
    ) {
        self.collect_fanout_into(
            "close",
            |_t| true,
            collected,
            |t| boxed(async move { Some(t.close(action).await) }),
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

    /// Reads the lock state of the hosts in `scope` concurrently, keyed by hostname: the
    /// operation lock, or the pool-claim lock when `pool` is `true`, via
    /// [`Target::lock_status`](Target::lock_status). Best-effort per host: a read failure
    /// resolves to the unlocked row.
    pub async fn lock_rows(
        &mut self,
        pool: bool,
        scope: Scope<'_>,
    ) -> BTreeMap<String, (System, LockRow)> {
        self.collect_fanout("list_locks", in_scope(scope), |t| {
            boxed(async move {
                let row = t.lock_status(pool).await;
                Some((t.system().clone(), row))
            })
        })
        .await
    }

    /// Installs the session-level serialised [`Prompter`](crate::Prompter) on the group
    /// and every member host, so targets connected before or after this call surface the
    /// command-timeout prompt. Called by `mtui-core::Session` when a prompter is present;
    /// headless callers (`mtui-mcp`) never do, leaving a timeout an immediate abort.
    pub fn set_prompter(&mut self, prompter: crate::Prompter) {
        let timeout_prompt = prompter.as_timeout_prompt();
        for target in self.data.values_mut() {
            target.set_timeout_prompt(timeout_prompt.clone());
        }
        self.prompter = Some(prompter);
    }

    /// Fans a repository add/remove out across every host in `scope`, in parallel.
    ///
    /// `report` is the object-safe [`SetRepo`] hook the caller passes (the concrete
    /// `set_repo` impl in `mtui-testreport`), so the group never depends on the report
    /// crate. Per-host `last*` state is left in place so a caller can inspect `lasterr()`
    /// (prepare aborts on it). A scope serves a flow that has already excluded a host:
    /// reconfiguring its repositories would break that exclusion.
    pub async fn fanout_set_repo(
        &mut self,
        operation: RepoOp,
        report: &dyn SetRepo,
        scope: Scope<'_>,
    ) {
        self.fanout("set_repo", in_scope(scope), |t| {
            boxed(async move { t.repo_manager().set(operation, report).await })
        })
        .await;
    }

    /// Appends a history entry to the remote history file of every member target in
    /// `scope` (enabled hosts only, best-effort).
    ///
    /// A flow whose work reached only some hosts scopes the row: `prepare` drops hosts it
    /// did not process, and a `:prepare:` row for them would put a false entry in
    /// `/var/log/mtui.log`, an interop contract other tools read. Names not in the group
    /// are ignored.
    pub async fn add_history(&mut self, fields: &[String], scope: Scope<'_>) {
        self.fanout("add_history", in_scope(scope), |t| {
            let fields = fields.to_vec();
            boxed(async move { t.add_history(&fields).await })
        })
        .await;
    }

    /// Records in the log of each of `hosts` that its later entries run on
    /// `build`. Names not in the group are ignored.
    pub fn mark_build<'a>(&mut self, hosts: impl IntoIterator<Item = &'a String>, build: Build) {
        for host in hosts {
            if let Some(t) = self.data.get_mut(host) {
                t.out.mark(build);
            }
        }
    }

    /// Records that every host's later entries come from mtui command `command`.
    pub fn mark_origin_all(&mut self, command: &'static str) {
        for t in self.data.values_mut() {
            t.out.mark_origin(command);
        }
    }

    /// The index the next entry of each of `hosts` will take in its log.
    /// Names not in the group, and hosts not enabled, which run nothing, are
    /// left out.
    pub fn log_ends<'a>(
        &self,
        hosts: impl IntoIterator<Item = &'a String>,
    ) -> BTreeMap<String, usize> {
        hosts
            .into_iter()
            .filter_map(|h| self.data.get(h).map(|t| (h, t)))
            .filter(|(_, t)| t.state() == mtui_types::enums::TargetState::Enabled)
            .map(|(h, t)| (h.clone(), t.out.len()))
            .collect()
    }

    /// Records in each named host's log that its entry at the paired index is
    /// a `prepare` or `update` dispatched at `when`, epoch seconds. Names not
    /// in the group are ignored.
    pub fn mark_install<'a>(
        &mut self,
        stamps: impl IntoIterator<Item = (&'a String, &'a usize)>,
        when: u64,
    ) {
        for (host, at) in stamps {
            if let Some(t) = self.data.get_mut(host) {
                t.out.mark_install(*at, when);
            }
        }
    }

    /// Queries the installed package versions of every host in `scope` concurrently:
    /// the I/O phase shared by [`package_check`](Self::package_check) and the downgrade
    /// verdict. Names not in the group are ignored.
    pub async fn query_versions(&mut self, scope: Scope<'_>) {
        self.fanout("query_versions", in_scope(scope), |t| {
            boxed(async move { t.query_versions().await })
        })
        .await;
    }

    /// Runs [`Target::package_diff`] on every host in `scope` concurrently,
    /// returning each host's outcome.
    pub async fn package_diff(
        &mut self,
        scope: Scope<'_>,
    ) -> BTreeMap<String, std::result::Result<PackageDiff, String>> {
        self.collect_fanout("package_diff", in_scope(scope), |t| {
            boxed(async move { Some(t.package_diff().await) })
        })
        .await
    }

    /// [`package_diff`](Self::package_diff) over the enabled hosts that
    /// recorded a baseline at connect, bounded by `budget`: a host that has
    /// not finished by then is reported as having no answer, and its remote
    /// `rpm` may keep running after it is abandoned.
    pub async fn package_diff_since_connect(
        &mut self,
        budget: std::time::Duration,
    ) -> BTreeMap<String, std::result::Result<PackageDiff, String>> {
        let scope: BTreeSet<String> = self
            .data
            .values()
            .filter(|t| {
                t.state() == mtui_types::enums::TargetState::Enabled
                    && t.package_baseline().is_some()
            })
            .map(|t| t.hostname().to_owned())
            .collect();
        // Caller-owned, so the hosts that finished survive the abandoned fan-out.
        let sink = Arc::new(std::sync::Mutex::new(BTreeMap::new()));
        let fanout = self.collect_fanout_into(
            "package_diff",
            in_scope(Some(&scope)),
            Arc::clone(&sink),
            |t| boxed(async move { Some(t.package_diff().await) }),
        );
        let _ = tokio::time::timeout(budget, fanout).await;
        let mut outcomes = std::mem::take(&mut *sink.lock().unwrap());
        for host in scope {
            outcomes
                .entry(host)
                .or_insert_with(|| Err("no answer within the budget".to_owned()));
        }
        outcomes
    }

    /// Queries every host's tracked package versions and logs update-sanity warnings.
    ///
    /// The `package_check` step of the update workflow, over the hosts in `scope` (a
    /// host outside it never earns a warning for work it never received). After
    /// [`Target::query_versions`] populates each package's `current` version,
    /// `post == false` records it as `before` and `post == true` as `after`. Warnings:
    ///
    /// * *too recent* — pre-update installed version is already `>=` the required version,
    /// * *not updated* — `after == before` on the post-pass,
    /// * *below required* — post-update version is `<` the required version,
    /// * *missing* — before check is [`VersionCheck::NotInstalled`], logged once per host,
    /// * *unchecked* — before check is [`VersionCheck::NotChecked`] (the query never
    ///   answered), logged separately since it needs a different operator action.
    ///
    /// The packages must already be [`seeded`](Target::set_packages) with their
    /// `required` versions.
    pub async fn package_check(&mut self, post: bool, scope: Scope<'_>) {
        let select = in_scope(scope);
        // I/O: query the selected hosts' installed versions concurrently.
        self.query_versions(scope).await;

        // Pure: fold queried versions into before/after and emit the warnings.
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
                                installed = %before_v.shown(), required = %req.shown(),
                                "package is too recent"
                            );
                        }
                    }
                }

                if let (Some(a), Some(b)) = (&after, &before)
                    && a == b
                {
                    tracing::warn!(
                        host = %hostname, package = %pkg.name, version = %a.shown(),
                        "package was not updated"
                    );
                }
                if let (Some(a), Some(req)) = (&after, &required)
                    && a < req
                {
                    tracing::warn!(
                        host = %hostname, package = %pkg.name,
                        installed = %a.shown(), required = %req.shown(),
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

    /// Acquires the shared operation lock across every host in `scope`.
    ///
    /// **Fails closed**: `Ok` means *every* host is verifiably locked by this process.
    /// Any per-host failure (a foreign lock, `TargetLocked` contention on acquire, or an
    /// SFTP/transport error reading or writing the lock) marks the group contended; a
    /// host whose state cannot be read is treated as "not ours". On contention the locks
    /// we did take are released (best-effort) and [`HostError::HostsLocked`] is returned,
    /// naming each one that did not release. A host refused for its holder, an unreadable
    /// state or an invalid lock file is left untouched; one whose acquire failed on the
    /// wire is rolled back too when its line landed or an earlier plain lock is on record.
    /// A comment-marked reservation is kept.
    ///
    /// A scope serves a flow that has already excluded a host: the fail-closed rule
    /// would otherwise let one excluded host abort the operation for every eligible
    /// peer. Names not in the group are ignored.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::HostsLocked`] when one or more hosts were locked by
    /// another owner or could not be locked/read.
    pub async fn update_lock(&mut self, scope: Scope<'_>) -> Result<()> {
        use std::sync::Mutex;

        let select = in_scope(scope);

        // Probe-and-acquire concurrently; a skipped host pushes its reason onto the shared
        // `reasons` list.
        let reasons: Mutex<Vec<LockRefusal>> = Mutex::new(Vec::new());
        let taken: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
        self.fanout("update_lock", select, |target| {
            let (reasons, taken) = (&reasons, &taken);
            boxed(async move {
                let host = target.hostname().to_owned();
                let took = || {
                    taken.lock().expect("taken mutex").insert(host.clone());
                };
                let refusal = |reason: String| LockRefusal {
                    host: host.clone(),
                    reason,
                };
                let reserved = target.reservation();
                // A read failure means the host's state is unknown: a skip, never an assumption
                // that it is free.
                let refused = match target.foreign_operation_lock().await {
                    Err(e) => {
                        tracing::warn!(host = %host, error = %e, "update_lock: lock state unreadable; skipping");
                        Some(refusal(format!("lock state unreadable: {e}")))
                    }
                    Ok(Some(LockOwner { by, since, .. })) => {
                        let by = shown_lock_user(&by);
                        tracing::warn!(host = %host, since = %since, by = %by, "host is locked; skipping");
                        Some(refusal(format!("held by {by} since {since}")))
                    }
                    // Contention or an SFTP/transport error means we do NOT own this host, so the
                    // group must abort.
                    Ok(None) => match target.lock("").await {
                        Ok(()) => {
                            took();
                            None
                        }
                        Err(HostError::TargetLocked(msg)) => {
                            tracing::debug!(host = %host, %msg, "update_lock: held by another owner");
                            Some(refusal(msg))
                        }
                        Err(e) => {
                            tracing::warn!(host = %host, error = %e, "update_lock: lock failed");
                            let Err(e) = settle_failed_lock(target, e, reserved).await else {
                                took();
                                return;
                            };
                            let mut reason = e.to_string();
                            if !matches!(
                                e,
                                HostError::InvalidLockFile { .. }
                                    | HostError::CreatedNotWritten { .. }
                            ) {
                                match target.adopt_landed_lock(true).await {
                                    Ok(true) => took(),
                                    Err(left @ HostError::InvalidLockFile { .. }) => {
                                        reason = format!("{reason}; {left}");
                                    }
                                    Ok(false) | Err(_) => {}
                                }
                            }
                            Some(refusal(reason))
                        }
                    },
                };
                if let Some(refusal) = refused {
                    reasons.lock().expect("reasons mutex").push(refusal);
                }
            })
        })
        .await;

        let mut reasons = reasons.into_inner().expect("reasons mutex");
        if !reasons.is_empty() {
            // Release the locks we did take, then abort. Sort first: the concurrent fan-out
            // collects in nondeterministic order.
            reasons.sort_by_cached_key(ToString::to_string);
            let taken = taken.into_inner().expect("taken mutex");
            let unreleased = self
                .unlock(Some(&taken))
                .await
                .into_iter()
                .filter_map(|(host, outcome)| match outcome {
                    LockOutcome::Failed(reason) => Some((host, reason)),
                    _ => None,
                })
                .collect();
            return Err(HostError::HostsLocked {
                refused: reasons,
                unreleased,
            });
        }
        Ok(())
    }

    /// Reboots only the named hosts and reconnects each, verifying the reboot.
    ///
    /// Captures each host's `boot_id`, dispatches `command` fire-and-forget (the reboot
    /// drops the connection), reconnects each host (sorted) with retry + backoff, and
    /// verifies the boot id changed (`verify_reboot`). A non-empty `relock_comment`
    /// re-applies the lock afterwards, since a reboot clears `/var/lock` (tmpfs). Works
    /// for transactional and non-transactional hosts; a no-op for an empty group. All
    /// phases and the relock restrict to `names`, honouring `-t/--target`, so an
    /// operator never reboots hosts they did not ask for.
    ///
    /// Returns a [`RebootReport`] with an outcome per named host that exists in the group
    /// (unknown names are skipped), keyed by hostname: `Ok(())` when the host rebooted
    /// (boot id changed, or could not be confirmed) and reconnected; `Err(HostError)`
    /// when the reconnect failed or the boot id was **unchanged**. A reconnect failure
    /// takes precedence over a later boot-id verdict. The report also carries the holds
    /// the reboot wiped that could not be re-taken. Each host that reaches the
    /// reconnect phase gains one host-log entry for the reboot, like any
    /// command's entries.
    pub async fn reboot_selected(
        &mut self,
        command: &str,
        relock_comment: &str,
        names: &std::collections::BTreeSet<String>,
    ) -> RebootReport {
        self.reboot_selected_with_temporary_locks(command, relock_comment, names, &BTreeSet::new())
            .await
    }

    /// Reboots named hosts. `temporary_locks` are only held through reboot
    /// dispatch and are released after reconnect; `relock_comment` remains held.
    pub async fn reboot_selected_with_temporary_locks(
        &mut self,
        command: &str,
        relock_comment: &str,
        names: &std::collections::BTreeSet<String>,
        temporary_locks: &BTreeSet<String>,
    ) -> RebootReport {
        self.reboot_where(command, relock_comment, temporary_locks, |t| {
            names.contains(t.hostname())
        })
        .await
    }

    /// Snapshots this session's `/var/lock` holds for the selected hosts, so the reboot
    /// paths can re-apply what the reboot wiped. Temporary operation locks need no
    /// operation-lock snapshot; pool claims are still probed for every selected host.
    /// Reads only a host with a file left on record (see [`hold_before_reboot`]).
    async fn snapshot_holds<S>(
        &mut self,
        select: &S,
        temporary_locks: &BTreeSet<String>,
    ) -> BTreeMap<String, HeldHolds>
    where
        S: Fn(&Target) -> bool + Send + Sync,
    {
        self.collect_fanout("holds", select, |t| {
            boxed(async move {
                Some(HeldHolds {
                    op: if temporary_locks.contains(t.hostname()) {
                        Ok(None)
                    } else {
                        hold_before_reboot(t, LockKind::Op).await
                    },
                    pool: hold_before_reboot(t, LockKind::Pool).await,
                })
            })
        })
        .await
    }

    /// Re-applies the holds a reboot wiped (`/var/lock` is tmpfs): for every selected
    /// host whose reconnect succeeded, re-take the operation lock and pool claim
    /// recorded in `held`. A non-empty `relock_comment` locks a host that holds no
    /// operation lock. A reservation that was not read before is reported, not re-taken;
    /// such a claim is re-taken, as the host stays in use.
    ///
    /// Re-taking is idempotent and never overwrites someone else's lock, so the gate is
    /// the reconnect, not the verified reboot. A hold proven gone (taken by someone else
    /// in the gap) is collected into `lost` and its record dropped; it never fails the
    /// run. A re-take that fails with a transport error or finds a corrupt line is
    /// collected too, but its record is kept: the hold may still be ours, and dropping a
    /// corrupt line would strand it under a later plain `unlock`'s skip. (A file the
    /// re-take created but could not write is on record in place of the hold.) Hosts
    /// that failed to reconnect, or held nothing, are untouched; of the former, a hold
    /// that was not read before is reported, as the next reboot finds its file gone.
    async fn reapply_holds<S>(
        &mut self,
        select: &S,
        reconnected: &std::sync::Mutex<BTreeSet<String>>,
        held: &BTreeMap<String, HeldHolds>,
        relock_comment: &str,
        temporary_locks: &BTreeSet<String>,
        lost: &std::sync::Mutex<Vec<LostHold>>,
    ) where
        S: Fn(&Target) -> bool + Send + Sync,
    {
        self.fanout("relock", select, |t| {
            boxed(async move {
                let Some(holds) = held.get(t.hostname()) else {
                    return;
                };
                if !reconnected.lock().unwrap().contains(t.hostname()) {
                    for (kind, hold) in [
                        (LostHoldKind::OperationLock, &holds.op),
                        (LostHoldKind::PoolClaim, &holds.pool),
                    ] {
                        if let Err(unread) = hold {
                            record_unread_hold(t, lost, kind, unread, "the host did not reconnect");
                        }
                    }
                    return;
                }
                if temporary_locks.contains(t.hostname()) {
                    // Release only our temporary lock. A foreign lock is left
                    // untouched; transport failures keep the local record for
                    // cleanup retry.
                    match t.unlock_reporting(LockKind::Op, false).await {
                        Err(HostError::TargetLocked(_)) => t.forget_hold(LockKind::Op),
                        Ok(()) | Err(_) => {}
                    }
                    // A report reservation replaces the temporary lock.
                    if !relock_comment.is_empty() {
                        reapply_operation_hold(t, lost, relock_comment).await;
                    }
                } else {
                    let op = &holds.op;
                    let mut cleared = None;
                    // The relock takes the same reservation, or says why not.
                    if let Err(unread) = op
                        && unread.comment != relock_comment
                    {
                        // Still there when the host never went down.
                        let _ = t.settle_left_lock(LockKind::Op).await;
                        cleared = (!t.holds_operation_lock()).then_some(unread);
                    }
                    // A host's own hold wins over the relock comment.
                    if let Ok(Some(comment)) = op {
                        reapply_operation_hold(t, lost, comment).await;
                    } else if !relock_comment.is_empty() && !t.holds_operation_lock() {
                        reapply_operation_hold(t, lost, relock_comment).await;
                    }
                    // Only now is it known who holds the lock.
                    if let Some(unread) = cleared {
                        let now = operation_lock_now(t);
                        record_unread_hold(t, lost, LostHoldKind::OperationLock, unread, &now);
                    }
                }
                if let Ok(Some(comment)) | Err(UnreadHold { comment, .. }) = &holds.pool {
                    reapply_pool_hold(t, lost, comment).await;
                }
            })
        })
        .await;
    }

    /// Shared implementation behind [`reboot_selected`](Self::reboot_selected):
    /// the `select` predicate is handed to every phase (and to the relock).
    async fn reboot_where<S>(
        &mut self,
        command: &str,
        relock_comment: &str,
        temporary_locks: &BTreeSet<String>,
        select: S,
    ) -> RebootReport
    where
        S: Fn(&Target) -> bool + Send + Sync,
    {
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
        self.reboot_phases(
            select,
            |_host| command.to_owned(),
            relock_comment,
            temporary_locks,
        )
        .await
    }

    /// Reboots the *transactional* hosts named in `reboot` and reconnects each.
    ///
    /// Each host contributes a reboot command from the operation's doer, dispatched
    /// fire-and-forget, then reconnected (sorted) with retry + backoff and the same
    /// boot-id verification as [`reboot`](Self::reboot). A no-op when the map is empty.
    ///
    /// Returns each named host's outcome plus the holds the reboot wiped that could not
    /// be re-taken. `Ok(())` means "nothing contradicted it", not proof: an unreadable
    /// boot id (see `verify_boot_id`) leaves the host unverified and passing, logged at
    /// WARN, because failing open beats reverting a fleet on a probe that timed out.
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
    /// since those verdicts are consequences of the first failure. The one
    /// exception is a failed reconnect, which outranks a dispatch failure.
    async fn reboot_transactional(&mut self, reboot: &BTreeMap<String, String>) -> RebootReport {
        if reboot.is_empty() {
            return RebootReport::default();
        }
        // Every phase shares this predicate and skips a **disabled** host: it was
        // excluded from the command fan-out, so it staged no snapshot, and rebooting it
        // restarts a machine the operator took out of the run. Skipping it in only some
        // phases would make the boot-id probes read the same id twice and report a host
        // that "never rebooted", which `update` routes a rollback on.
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
        self.reboot_phases(
            selected,
            |host| reboot.get(host).cloned().unwrap_or_default(),
            "",
            &BTreeSet::new(),
        )
        .await
    }

    /// The reboot lifecycle both paths share: boot-id snapshot, dispatch, reconnect,
    /// boot-id verification, optional relock, hold re-apply.
    ///
    /// `command_for` yields each selected host's reboot command; a non-empty
    /// `relock_comment` locks the reconnected hosts that held no operation lock, with the
    /// same loss reporting as the holds. `temporary_locks` are cleared from the local
    /// hold record after a successful reconnect and are not re-taken; a `relock_comment`
    /// remains persistent. Hosts that do not reconnect keep their local record so a later
    /// unlock can still clean up if the old lock file survived. Outcomes
    /// are collected per phase so the map is deterministic. A host that could not be sent
    /// the reboot is reported as such unless its reconnect also failed, which outranks
    /// it; a verify verdict never replaces an earlier failure.
    ///
    /// Every host that reaches the reconnect phase gains one host-log entry for
    /// the reboot — the masked command, started at dispatch, running to the
    /// confirmed reconnect — pushed after verification with the exit from the
    /// final outcome (0 only if the reboot was confirmed), so `show_log` and
    /// host time attribute it like any command.
    ///
    /// A host with a staged build (see [`Target::note_build_staged`]) is on an
    /// unknown one from here on, unless it never rebooted.
    async fn reboot_phases<S, C>(
        &mut self,
        select: S,
        command_for: C,
        relock_comment: &str,
        temporary_locks: &BTreeSet<String>,
    ) -> RebootReport
    where
        S: Fn(&Target) -> bool + Send + Sync,
        C: Fn(&str) -> String + Send + Sync,
    {
        use std::sync::Mutex;

        // Snapshot this session's holds before the reboot wipes `/var/lock`.
        let held = self.snapshot_holds(&select, temporary_locks).await;

        // First, as a forced abort drops this future at any await below.
        let mut staged = Vec::new();
        for t in self.data.values_mut() {
            if t.build_staged && select(t) {
                t.out.mark(Build::Unknown);
                staged.push(t.hostname().to_owned());
            }
        }

        // Phase 1: record boot ids before rebooting (concurrently), so phase 4
        // can tell a real reboot from one that was accepted and did nothing.
        let old_boot_ids = self
            .collect_fanout("boot_id", &select, |t| {
                boxed(async move { Some(t.boot_id().await) })
            })
            .await;

        let outcomes: Mutex<BTreeMap<String, Result<()>>> = Mutex::new(BTreeMap::new());

        let dispatched: Mutex<BTreeMap<String, (SystemTime, Instant, String)>> =
            Mutex::new(BTreeMap::new());

        let logged: Mutex<BTreeMap<String, (SystemTime, String, i64)>> =
            Mutex::new(BTreeMap::new());

        // Fire the reboot on every host. A failed dispatch leaves the session live, so
        // the reconnect would succeed trivially and report a reboot never received.
        self.fanout("reboot", &select, |t| {
            let command = command_for(t.hostname());
            let outcomes = &outcomes;
            let dispatched = &dispatched;
            boxed(async move {
                let (at, since) = (SystemTime::now(), Instant::now());
                let outcome = t.reboot(&command).await;
                dispatched.lock().unwrap().insert(
                    t.hostname().to_owned(),
                    (at, since, sanitize_urls_in_text(&command)),
                );
                if let Err(e) = outcome {
                    outcomes
                        .lock()
                        .unwrap()
                        .insert(t.hostname().to_owned(), Err(e));
                }
            })
        })
        .await;

        // Reconnect every host concurrently with retry + backoff. The re-apply gate
        // reads this set, not the verified outcomes: a host that came back has a wiped
        // `/var/lock` regardless, and re-taking is idempotent.
        let reconnected: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
        self.fanout("reconnect", &select, |t| {
            let outcomes = &outcomes;
            let reconnected = &reconnected;
            let dispatched = &dispatched;
            let logged = &logged;
            let command_for = &command_for;
            boxed(async move {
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
                // Precedence is deliberately not plain earliest-wins: a failed reconnect is the
                // only direct evidence of reachability, which decides whether the caller runs a
                // destructive rollback, so it outranks the dispatch diagnosis (a link dead before
                // dispatch yields a `Transport` error there that would claim the host is still
                // up). A *successful* reconnect must not overwrite a dispatch failure: it
                // succeeded only because the session was never torn down.
                match (&outcome, map.get(&hostname)) {
                    (Err(_), _) | (Ok(()), None) => {
                        map.insert(hostname.clone(), outcome);
                    }
                    (Ok(()), Some(_)) => {}
                }
                drop(map);
                let (at, since, shown) =
                    dispatched.lock().unwrap().remove(&hostname).unwrap_or_else(|| {
                        (
                            SystemTime::now(),
                            Instant::now(),
                            sanitize_urls_in_text(&command_for(&hostname)),
                        )
                    });
                let runtime = i64::try_from(since.elapsed().as_secs()).unwrap_or(i64::MAX);
                logged
                    .lock()
                    .unwrap()
                    .insert(hostname, (at, shown, runtime));
            })
        })
        .await;

        // Verify each host's boot id changed. Only a host that got here cleanly is
        // downgraded; an earlier failure is more fundamental and is preserved.
        self.fanout("verify_reboot", &select, |t| {
            let old = old_boot_ids.get(t.hostname()).cloned().unwrap_or_default();
            let outcomes = &outcomes;
            boxed(async move {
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
            })
        })
        .await;

        // Exit from the final outcome, so a verify failure logs -1 too.
        let logged = std::mem::take(&mut *logged.lock().unwrap());
        let exits: Vec<(String, SystemTime, String, i64, i16)> = {
            let final_outcomes = outcomes.lock().unwrap();
            logged
                .into_iter()
                .map(|(hostname, (at, shown, runtime))| {
                    let exit = match final_outcomes.get(&hostname) {
                        Some(Ok(())) => 0,
                        _ => -1,
                    };
                    (hostname, at, shown, runtime, exit)
                })
                .collect()
        };
        for (hostname, at, shown, runtime, exit) in exits {
            if let Some(t) = self.data.get_mut(&hostname) {
                t.out
                    .push(CommandLog::new(shown, "", "", exit, runtime).with_started(at));
            }
        }

        for hostname in staged {
            let Some(t) = self.data.get_mut(&hostname) else {
                continue;
            };
            match outcomes.lock().unwrap().get(&hostname) {
                Some(Ok(())) => {
                    // Taken back and marked again, so the reboot's own entry
                    // counts for the build it started from.
                    t.out.unmark_unknown();
                    t.out.mark(Build::Unknown);
                    t.build_staged = false;
                }
                Some(Err(e)) if !reboot_failure_cause(e).host_still_reachable() => {}
                _ => t.out.unmark_unknown(),
            }
        }

        if !relock_comment.is_empty() {
            tracing::info!("Re-applying lock after reboot");
        }

        // Re-apply the holds the reboot wiped for every host whose reconnect succeeded;
        // a hold that could not be re-taken lands in `lost_holds` and never fails the
        // run.
        let lost: Mutex<Vec<LostHold>> = Mutex::new(Vec::new());
        self.reapply_holds(
            &select,
            &reconnected,
            &held,
            relock_comment,
            temporary_locks,
            &lost,
        )
        .await;

        RebootReport {
            outcomes: outcomes.into_inner().unwrap(),
            lost_holds: lost.into_inner().unwrap(),
        }
    }

    /// Decides whether `hostname`'s boot id confirms a reboot, from the two values
    /// (I/O-free, so the reads fan out concurrently). `/proc/sys/kernel/random/boot_id`
    /// is regenerated on every boot.
    ///
    /// An **unchanged** non-empty id is a definite failure (`Err`, logged at ERROR); a
    /// **missing** (empty) old or new id is not a failure (`Ok`, logged at WARN) since
    /// the reboot could not be confirmed either way; a **changed** id is success.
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

/// After a failed [`Target::lock`] that may have left its file: reads the file
/// once more and releases it when it holds the whole line. Anything else stays
/// as the error names it; a line released or replaced is no longer named.
///
/// `Ok` when the line is the reservation `reserved` before the call: it is kept.
async fn settle_failed_lock(
    t: &mut Target,
    mut e: HostError,
    reserved: Option<String>,
) -> Result<()> {
    let left = t.left_comment(LockKind::Op);
    if left.is_some() && left == reserved {
        let settled = t.settle_left_lock(LockKind::Op).await.is_ok();
        if t.holds_operation_lock() {
            tracing::warn!(host = %t.hostname(), "the reservation is put back after all");
            return Ok(());
        }
        if let (true, HostError::CreatedNotWritten { left, .. }) = (settled, &mut e) {
            left.clear();
        }
        return Err(e);
    }
    if let HostError::CreatedNotWritten { left, .. } = &mut e
        && !left.is_empty()
        && matches!(t.adopt_landed_lock(false).await, Ok(true))
    {
        match t.unlock_reporting(LockKind::Op, false).await {
            Ok(()) => left.clear(),
            Err(HostError::TargetLocked(_)) => {
                t.forget_hold(LockKind::Op);
                left.clear();
            }
            Err(_) => {}
        }
    }
    Err(e)
}

/// Releases what a failed [`Target::lock`] for `comment` landed on a host this
/// target held no lock on. Returns the clause naming what stays, empty for
/// nothing known.
async fn undo_failed_lock(t: &mut Target, comment: &str) -> String {
    // `lock` writes a blank comment as none.
    let left = match t.adopt_landed_lock(comment.trim().is_empty()).await {
        Ok(true) => t.unlock_reporting(LockKind::Op, false).await.err(),
        Err(e @ HostError::InvalidLockFile { .. }) => Some(e),
        Ok(false) | Err(_) => None,
    };
    match left {
        None => String::new(),
        Some(HostError::TargetLocked(_)) => {
            t.forget_hold(LockKind::Op);
            String::new()
        }
        Some(e @ HostError::InvalidLockFile { .. }) => format!("; {e}"),
        Some(e) => unreleased_clause(&[(t.hostname().to_owned(), e.to_string())]),
    }
}

/// Releases one host's operation lock, for [`HostsGroup::unlock_where`] and
/// [`HostsGroup::unlock_held`].
async fn release_operation_lock(t: &mut Target, force: bool) -> LockOutcome {
    if !force {
        match t.settle_left_lock(LockKind::Op).await {
            Ok(true) => return LockOutcome::Released,
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(host = %t.hostname(), error = %e, "unlock of the operation lock failed");
                return LockOutcome::Failed(e.to_string());
            }
        }
    }
    if !t.has_lock(LockKind::Op) {
        LockOutcome::Skipped("not connected".to_owned())
    } else if !force && t.holds_operation_lock() && !t.holds_unmarked_operation_lock() {
        LockOutcome::Skipped("reservation kept".to_owned())
    } else {
        let outcome = release_outcome(t.unlock_reporting(LockKind::Op, force).await, || {
            t.loaded_owner(LockKind::Op)
        });
        if force && outcome == LockOutcome::Released {
            t.forget_hold(LockKind::Op);
        }
        outcome
    }
}

/// Folds a release result into a [`LockOutcome`]; a foreign owner is benign
/// contention, named from the load the failed release already did.
fn release_outcome(result: Result<()>, owner: impl FnOnce() -> LockOwner) -> LockOutcome {
    match result {
        Ok(()) => LockOutcome::Released,
        Err(HostError::TargetLocked(_)) => LockOutcome::Contended(owner()),
        Err(e) => LockOutcome::Failed(e.to_string()),
    }
}

/// Classifies a reboot failure for the [`OperationGroup`] seam.
///
/// An unrecognised error is deliberately [`Unreachable`](RebootFailureCause::Unreachable),
/// the arm that *suppresses* the automatic rollback: that downgrade is too
/// destructive to trigger on an unclassified error.
fn reboot_failure_cause(err: &HostError) -> RebootFailureCause {
    match err {
        HostError::RebootNotDispatched { .. } => RebootFailureCause::NotDispatched,
        HostError::RebootDidNotHappen { .. } => RebootFailureCause::NotRebooted,
        _ => RebootFailureCause::Unreachable,
    }
}

/// Drives the install/uninstall [`Operation`](super::operation::Operation) template
/// against this group: the concrete binding of the [`OperationGroup`] seam.
///
/// It resolves each target's [`Doer`](super::operation::Doer) /
/// [`Check`](super::operation::Check) through the injected [`PlanProvider`] and
/// delegates command/reboot fan-out to [`HostsGroup::run`] via a
/// [`Command::PerHost`] map. `update_lock` / `unlock` / `reboot` delegate to the
/// inherent [`HostsGroup`] methods; `update_lock` returns
/// [`HostError::HostsLocked`] if any host is locked by another owner (after releasing
/// what it took), which aborts the run.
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
            // A host without a `Target::workflow_key` (unknown system or undecided root mode)
            // surfaces as the role's Missing*Error.
            let (release, transactional) = target.workflow_key().ok_or_else(|| {
                HostError::missing_for(role, target.system().get_release().unwrap_or_default())
            })?;
            let doer = provider.doer(role, &release, transactional)?;
            let check = provider.check(role, &release, transactional);
            plans.push(HostPlan {
                hostname: target.hostname().to_owned(),
                transactional,
                doer,
                enabled: target.state() == mtui_types::enums::TargetState::Enabled,
                check,
            });
        }
        Ok(plans)
    }

    async fn update_lock(&mut self) -> Result<()> {
        HostsGroup::update_lock(self, None).await
    }

    async fn run_install(
        &mut self,
        commands: HostCommandMap,
        packages: &[String],
    ) -> BTreeSet<String> {
        let map: BTreeMap<String, String> = commands.into_iter().collect();
        let earlier: Vec<(String, Vec<String>)> = map
            .keys()
            .filter_map(|h| Some((h.clone(), self.data.get(h)?.leftovers().installed)))
            .collect();
        let unsent = self.run_recorded(map, |t| t.note_installed(packages)).await;
        for (host, installed) in earlier {
            let Some(target) = self.data.get_mut(&host) else {
                continue;
            };
            let args = super::operation::CheckArgs {
                hostname: &host,
                stdout: target.lastout(),
                stdin: target.lastin(),
                stderr: target.lasterr(),
                exitcode: target.lastexit().map_or(0, i32::from),
            };
            let nothing = self
                .plan_provider
                .as_ref()
                .zip(target.workflow_key())
                .is_some_and(|(provider, (release, transactional))| {
                    !provider.may_have_installed(&release, transactional, args)
                });
            if nothing {
                target.restore_installed(installed);
            }
        }
        unsent
    }

    async fn run(&mut self, commands: HostCommandMap) -> BTreeSet<String> {
        let map: BTreeMap<String, String> = commands.into_iter().collect();
        HostsGroup::run(self, Command::PerHost(map)).await
    }

    async fn add_history(&mut self, hosts: &BTreeSet<String>, fields: &[String]) {
        HostsGroup::add_history(self, fields, Some(hosts)).await;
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
        // Only transactional hosts contribute reboot entries.
        let map: BTreeMap<String, String> = reboot.into_iter().collect();
        HostsGroup::reboot_transactional(self, &map).await
    }

    fn cancel_requested(&self) -> bool {
        HostsGroup::cancel_requested(self)
    }

    fn extra_protected_packages(&self) -> &[String] {
        &self.extra_protected_packages
    }

    async fn unlock(&mut self) -> BTreeMap<String, LockOutcome> {
        HostsGroup::unlock(self, None).await
    }
}

#[cfg(test)]
mod tests {
    use mtui_types::enums::TargetState;
    use mtui_types::hostlog::CommandLog;

    use super::*;
    use crate::connection::Connection;
    use crate::connection::MockConnection;
    use crate::target::{POOL_LOCK_PATH, TARGET_LOCK_PATH};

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

    /// Mutation caught: marking only the first host.
    #[test]
    fn mark_origin_all_marks_every_host() {
        let mut g = HostsGroup::new(vec![enabled("h1"), enabled("h2")], true);
        g.mark_origin_all("update");
        assert_eq!(g.get("h1").unwrap().out().origin_of(0), Some("update"));
        assert_eq!(g.get("h2").unwrap().out().origin_of(0), Some("update"));
    }

    /// Mutation caught: stamping the whole group.
    #[test]
    fn mark_install_stamps_only_the_named_hosts() {
        use mtui_types::hostlog::FirstInstall;
        let mut g = HostsGroup::new(vec![enabled("h1"), enabled("h2")], true);
        let stamps = BTreeMap::from([("h1".to_owned(), 3), ("nope".to_owned(), 0)]);
        g.mark_install(&stamps, 9);
        assert_eq!(
            g.get("h1").unwrap().out().first_install(),
            Some(FirstInstall { at: 3, when: 9 })
        );
        assert_eq!(g.get("h2").unwrap().out().first_install(), None);
    }

    /// A disabled host runs nothing, so nothing is installed on it.
    /// Mutations caught: the next index off by one or 0, the state check
    /// dropped, or an unknown name kept.
    #[tokio::test]
    async fn log_ends_names_the_next_index_of_each_enabled_host() {
        let mut g = HostsGroup::new(
            vec![
                enabled("h1"),
                enabled("h2"),
                tgt("h3", TargetState::Disabled),
            ],
            true,
        );
        g.run("uptime").await;
        g.run("uptime").await;
        let names = ["h1", "h3", "nope"].map(str::to_owned);
        assert_eq!(g.log_ends(&names), BTreeMap::from([("h1".to_owned(), 2)]));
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
    fn select_split_carries_the_extra_protected_names_to_both_halves() {
        let mut g = HostsGroup::new(vec![enabled("h1"), enabled("h2")], true);
        g.set_extra_protected_packages(vec!["netsvc".to_owned()]);

        let (sel, rem) = g
            .select_split(Some(&["h1".to_owned()]), true)
            .expect("split succeeds");

        let want = ["netsvc".to_owned()];
        assert_eq!(OperationGroup::extra_protected_packages(&sel), want);
        assert_eq!(OperationGroup::extra_protected_packages(&rem), want);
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

    /// Both runs return a host only when its command certainly never left mtui.
    #[tokio::test]
    async fn a_run_returns_only_the_hosts_the_command_was_never_sent_to() {
        let target = |name: &str, state, conn| Target::with_connection(name, state, Box::new(conn));
        let on = TargetState::Enabled;
        let mut g = HostsGroup::new(
            vec![
                target("ran", on, echo("ran")),
                target("timeout", on, echo("timeout").with_timeout("c")),
                target("transport", on, echo("transport").with_run_error("c")),
                target("unsent", on, echo("unsent").with_unsent("c")),
                target("disabled", TargetState::Disabled, echo("disabled")),
                target("uncovered", on, echo("uncovered").with_unsent("c")),
            ],
            false,
        );
        let covered: BTreeMap<String, String> = g
            .names()
            .into_iter()
            .filter(|h| h != "uncovered")
            .map(|h| (h, "c".to_owned()))
            .collect();
        let expected = BTreeSet::from(["disabled".to_owned(), "unsent".to_owned()]);
        assert_eq!(g.run(covered.clone()).await, expected);
        assert_eq!(g.run_recorded(covered, |_| {}).await, expected);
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

        g.add_history(&["prepare".to_owned(), "pkg-a".to_owned()], None)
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
        g.add_history(&["prepare".to_owned(), "pkg-a".to_owned()], Some(&only_h1))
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
    async fn sftp_read_capped_fans_out_with_distinct_content() {
        let m1 = MockConnection::new("h1").with_file("/remote/f", b"alpha".to_vec());
        let m2 = MockConnection::new("h2").with_file("/remote/f", b"beta".to_vec());
        let mut g = HostsGroup::new(
            vec![
                Target::with_connection("h1", TargetState::Enabled, Box::new(m1)),
                Target::with_connection("h2", TargetState::Enabled, Box::new(m2)),
            ],
            false,
        );

        let got = g.sftp_read_capped(Path::new("/remote/f"), 0, None).await;

        assert_eq!(got.len(), 2);
        assert_eq!(got["h1"].as_ref().unwrap().bytes, b"alpha");
        assert_eq!(got["h2"].as_ref().unwrap().bytes, b"beta");
    }

    #[tokio::test]
    async fn sftp_read_capped_mixed_outcomes() {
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

        let got = g.sftp_read_capped(Path::new("/remote/f"), 0, None).await;

        assert_eq!(got["h1"].as_ref().unwrap().bytes, b"alpha");
        assert!(got["h2"].is_err(), "h2 must carry its failure: {got:?}");
        assert!(
            !got.contains_key("h3"),
            "disabled host must be absent: {got:?}"
        );
    }

    #[tokio::test]
    async fn sftp_read_capped_scoped_only_touches_named() {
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
            .sftp_read_capped(Path::new("/remote/f"), 0, Some(&names))
            .await;

        assert_eq!(got.len(), 1);
        assert_eq!(got["h1"].as_ref().unwrap().bytes, b"alpha");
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

        let got = g.sftp_read_capped(Path::new("/remote/f"), 4, None).await;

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
            .sftp_read_capped(Path::new("/remote/f"), 3, Some(&names))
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
            .sftp_put_bytes(b"payload-434", Path::new("/tmp/wd/f"), None)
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

        let got = g
            .sftp_put_bytes(b"payload", Path::new("/tmp/wd/f"), None)
            .await;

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

        let got = g
            .sftp_put_bytes(b"payload", Path::new("/tmp/wd/f"), None)
            .await;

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
    async fn temporary_lock_is_cleared_after_successful_reconnect_without_foreign_lock() {
        let conn = rebooted_mock("h1").with_fire_and_forget_wipe(TARGET_LOCK_PATH);
        let mut target =
            Target::with_connection("h1", TargetState::Enabled, Box::new(conn.clone()));
        target.lock("").await.expect("temporary lock acquired");
        let mut g = HostsGroup::new(vec![target], false);
        let selected = hosts(&["h1"]);

        let report = g
            .reboot_selected_with_temporary_locks("systemctl reboot", "", &selected, &selected)
            .await;

        assert!(report.outcomes["h1"].is_ok());
        assert!(
            !g.get("h1").unwrap().holds_operation_lock(),
            "successful reconnect must clear the temporary local hold"
        );
        assert!(conn.file_contents(TARGET_LOCK_PATH).is_none());
    }

    #[tokio::test]
    async fn temporary_operation_lock_does_not_prevent_pool_claim_restoration() {
        let conn = rebooted_mock("h1")
            .with_fire_and_forget_wipe(TARGET_LOCK_PATH)
            .with_fire_and_forget_wipe(POOL_LOCK_PATH);
        let mut target =
            Target::with_connection("h1", TargetState::Enabled, Box::new(conn.clone()));
        target.lock("").await.expect("temporary operation lock");
        target.set_rrid(POOL_RRID);
        assert!(target.pool_claim(POOL_COMMENT).await.expect("pool claim"));

        let mut g = HostsGroup::new(vec![target], false);
        let selected = hosts(&["h1"]);
        let report = g
            .reboot_selected_with_temporary_locks("systemctl reboot", "", &selected, &selected)
            .await;

        assert!(report.outcomes["h1"].is_ok());
        assert!(!g.get("h1").unwrap().holds_operation_lock());
        assert_eq!(
            comment_at(&conn, POOL_LOCK_PATH).as_deref(),
            Some(POOL_COMMENT)
        );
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

    /// Every host that reaches the reconnect phase gains one host-log entry
    /// for the reboot — the masked dispatch, started at dispatch, exit 0
    /// only when the reboot was confirmed and `-1` on a dispatch, reconnect
    /// or verify failure.
    /// Mutation caught: no entry pushed for reboots; exit from the
    /// reconnect outcome instead of the final one.
    #[tokio::test]
    async fn reboot_selected_logs_one_entry_per_host() {
        let mut g = HostsGroup::new(
            vec![
                Target::with_connection("h1", TargetState::Enabled, Box::new(rebooted_mock("h1"))),
                Target::with_connection(
                    "h2",
                    TargetState::Enabled,
                    Box::new(
                        MockConnection::new("h2")
                            .with_default(CommandLog::new("", "ok", "", 0, 0))
                            .failing_reconnect(),
                    ),
                ),
                // A fixed boot id reads as never rebooted: the reconnect
                // succeeds but verification fails.
                Target::with_connection(
                    "h3",
                    TargetState::Enabled,
                    Box::new(
                        MockConnection::new("h3").with_default(CommandLog::new("", "ok", "", 0, 0)),
                    ),
                ),
            ],
            false,
        );
        g.mark_origin_all("reboot");
        let all: std::collections::BTreeSet<String> =
            ["h1".to_owned(), "h2".to_owned(), "h3".to_owned()]
                .into_iter()
                .collect();
        let report = g.reboot_selected("systemctl reboot", "", &all).await;
        assert!(report.outcomes["h1"].is_ok());
        assert!(report.outcomes["h2"].is_err());
        assert!(report.outcomes["h3"].is_err());
        for (host, exit) in [("h1", 0), ("h2", -1), ("h3", -1)] {
            let log = g.get(host).unwrap().out();
            assert_eq!(log.len(), 1, "{host} logs exactly the reboot");
            assert_eq!(log[0].command, "systemctl reboot");
            assert_eq!(log[0].exitcode, exit);
            assert_eq!((log[0].stdout.as_str(), log[0].stderr.as_str()), ("", ""));
            assert!(log[0].started.is_some(), "{host} entry is stamped");
            assert_eq!(log.origin_of(0), Some("reboot"));
        }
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
        assert_eq!(g.get("h1").unwrap().held_comment(LockKind::Op), None);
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

    #[test]
    fn a_lost_hold_shows_a_hostile_comment_as_one_clean_bounded_line() {
        use mtui_types::fixtures::{hostile_inline, hostile_inline_shown};
        let shown = |proof, comment: &str| {
            LostHold {
                host: "h1".to_owned(),
                kind: LostHoldKind::OperationLock,
                comment: comment.to_owned(),
                reason: "why".to_owned(),
                proof,
            }
            .describe()
        };
        let comment = hostile_inline_shown(300);
        assert_eq!(
            shown(LostHoldProof::Unproven, &hostile_inline(300)),
            format!("h1: re-take of the operation lock ({comment}) failed; why")
        );
        assert_eq!(
            shown(LostHoldProof::Unproven, "\u{202e}"),
            "h1: re-take of the operation lock failed; why"
        );
        assert_eq!(
            shown(LostHoldProof::Proven, &hostile_inline(300)),
            format!("h1: reboot cleared the operation lock ({comment}); why")
        );
        assert_eq!(
            shown(LostHoldProof::Proven, "\u{202e}"),
            "h1: reboot cleared the operation lock; why"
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
        assert_eq!(g.get("h1").unwrap().held_comment(LockKind::Pool), None);
    }

    #[tokio::test]
    async fn a_pool_claim_lost_to_a_hostile_owner_names_it_as_one_clean_bounded_line() {
        use mtui_types::fixtures::{hostile_inline, hostile_inline_shown};
        let path = std::path::Path::new(crate::target::POOL_LOCK_PATH);
        let m1 = rebooted_mock("h1");
        let mut h1 = m1.clone();
        let mut target = Target::with_connection("h1", TargetState::Enabled, Box::new(m1));
        target.set_rrid("SUSE:Maintenance:1:2");
        let mine = "mtui pool SUSE:Maintenance:1:2 [bob]";
        assert!(target.pool_claim(mine).await.expect("pool_claim"));
        let mut g = HostsGroup::new(vec![target], false);
        h1.sftp_remove(path).await.expect("wipe");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs();
        let foreign = format!(
            "{now}:{}:4242:mtui pool SUSE:Maintenance:9:9 [carol]",
            hostile_inline(80)
        );
        h1.sftp_write(path, foreign.as_bytes(), false)
            .await
            .expect("foreign claim");

        let all = BTreeSet::from(["h1".to_owned()]);
        let report = g.reboot_selected("systemctl reboot", "", &all).await;
        let since = crate::RemoteLock::from_lockfile(&foreign)
            .unwrap()
            .display_time();
        let lost: Vec<String> = report.lost_holds.iter().map(LostHold::describe).collect();
        assert_eq!(
            lost,
            [format!(
                "h1: reboot cleared the pool claim ({mine}); pool claim held by {} since {since}",
                hostile_inline_shown(80)
            )]
        );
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
            g.get("h1").unwrap().held_comment(LockKind::Pool).as_deref(),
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
            g.get("h1").unwrap().held_comment(LockKind::Pool).as_deref(),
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

    /// Mutations caught: the build marked unknown only once the reboot ended,
    /// a reboot that did not happen read as one, and a host left out of the
    /// reboot marked with the others.
    #[tokio::test(start_paused = true)]
    async fn a_reboot_of_a_host_with_a_staged_build_leaves_it_unknown_unless_it_did_not_happen() {
        let ok = || CommandLog::new("", "same", "", 0, 0);
        let hour = std::time::Duration::from_secs(3600);
        let mocks = [
            MockConnection::new("aborted")
                .with_changing_boot_id()
                .with_reconnect_delay(hour),
            MockConnection::new("left-out").with_changing_boot_id(),
            MockConnection::new("lost")
                .with_changing_boot_id()
                .failing_reconnect(),
            MockConnection::new("not-rebooted").with_default(ok()),
            MockConnection::new("not-sent")
                .with_changing_boot_id()
                .failing_fire_and_forget(),
        ];
        let targets = mocks
            .into_iter()
            .map(|conn| {
                let host = conn.hostname().to_owned();
                let mut t = Target::with_connection(host, TargetState::Enabled, Box::new(conn));
                t.set_system(t.system().clone(), true);
                t.note_build_staged();
                t
            })
            .collect();
        let mut g = HostsGroup::new(targets, false);
        let build = |g: &HostsGroup, host: &str| {
            let log = g.get(host).unwrap().out();
            log.build_of(log.len())
        };

        let rest = hosts(&["lost", "not-rebooted", "not-sent"]);
        g.reboot_selected("reboot", "", &rest).await;
        let aborted = hosts(&["aborted"]);
        let reboot = g.reboot_selected("reboot", "", &aborted);
        assert!(tokio::time::timeout(hour / 2, reboot).await.is_err());

        for (host, expected) in [
            ("aborted", Build::Unknown),
            ("left-out", Build::Released),
            ("lost", Build::Unknown),
            ("not-rebooted", Build::Released),
            ("not-sent", Build::Released),
        ] {
            assert_eq!(build(&g, host), expected, "{host}");
            assert!(g.get(host).unwrap().build_staged, "{host}");
        }
    }

    /// A transactional reboot counts with the command that drove it, never
    /// as `reboot`: on SLE Micro every reboot is one.
    /// Mutation caught: `reboot_phases` marking `"reboot"` before the push.
    #[tokio::test(start_paused = true)]
    async fn reboot_transactional_counts_with_the_driving_command() {
        use mtui_types::hostlog::{PhaseSeconds, host_time};

        let conn = rebooted_mock("h1").with_reconnect_delay(std::time::Duration::from_secs(90));
        let mut g = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(conn),
            )],
            false,
        );
        g.mark_origin_all("update");
        let map: std::collections::BTreeMap<String, String> =
            [("h1".to_owned(), "transactional-update --reboot".to_owned())]
                .into_iter()
                .collect();
        assert!(g.reboot_transactional(&map).await.outcomes["h1"].is_ok());

        let log = g.get("h1").unwrap().out();
        assert_eq!(log.len(), 1, "the reboot is logged");
        assert_eq!(log.origin_of(0), Some("update"));
        assert_eq!(
            host_time(log),
            PhaseSeconds {
                update: 90,
                ..PhaseSeconds::default()
            }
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
            g.get("h1").unwrap().held_comment(LockKind::Op).as_deref(),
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
            g.get("h1").unwrap().held_comment(LockKind::Op).as_deref(),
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
            g.get("h1").unwrap().held_comment(LockKind::Op).as_deref(),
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
            g.get("h1").unwrap().held_comment(LockKind::Op).as_deref(),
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
    async fn reboot_selected_a_dead_link_reports_the_reconnect_failure() {
        let m1 = MockConnection::new("h1")
            .with_default(CommandLog::new("", "ok", "", 0, 0))
            .failing_fire_and_forget()
            .failing_reconnect();
        let mut g = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(m1),
            )],
            false,
        );
        let all: BTreeSet<String> = ["h1".to_owned()].into();

        let report = g.reboot_selected("systemctl reboot", "", &all).await;

        assert!(
            matches!(
                report.outcomes["h1"],
                Err(HostError::ReconnectFailed { .. })
            ),
            "a failed reconnect outranks the dispatch failure: {:?}",
            report.outcomes["h1"]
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

    // --- reboot hold recovery: the operation lock and the pool claim ---------

    const OP_HOLD: &str = "operator hold";
    const POOL_RRID: &str = "SUSE:Maintenance:1:2";
    const POOL_COMMENT: &str = "mtui pool SUSE:Maintenance:1:2 [bob]";
    const ALICE_OP_LINE: &str = "1700000000:alice:4242:busy";
    const CORRUPT_LINE: &str = "not-a-lock-line";

    /// A target as it stands before a reboot: the operation lock taken with
    /// `op` and the pool claim with `pool`, where given.
    async fn holding(
        conn: &MockConnection,
        host: &str,
        op: Option<&str>,
        pool: Option<&str>,
    ) -> Target {
        let mut t = Target::with_connection(host, TargetState::Enabled, Box::new(conn.clone()));
        if let Some(comment) = op {
            t.lock(comment).await.expect("lock");
        }
        if let Some(comment) = pool {
            t.set_rrid(POOL_RRID);
            assert!(t.pool_claim(comment).await.expect("claim"), "claim won");
        }
        t
    }

    /// What the reboot does to `/var/lock` (tmpfs); the mock filesystem survives it.
    async fn wipe(conn: &MockConnection, path: &str) {
        conn.clone()
            .sftp_remove(Path::new(path))
            .await
            .expect("wipe");
    }

    /// Another owner's line, written over `path` while the host was down.
    async fn plant(conn: &MockConnection, path: &str, line: &str) {
        conn.clone()
            .sftp_write(Path::new(path), line.as_bytes(), false)
            .await
            .expect("plant");
    }

    /// Another template's pool claim, fresh so the stale reap leaves it alone.
    fn carol_pool_line() -> String {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs();
        format!("{now}:carol:4242:mtui pool SUSE:Maintenance:9:9 [carol]")
    }

    /// A modification time old enough for a corrupt lock line to count as
    /// settled at once, and far younger than the stale age that reaps it.
    fn a_minute_ago() -> u64 {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs();
        now - 60
    }

    fn line(text: &str) -> Option<Vec<u8>> {
        Some(text.as_bytes().to_vec())
    }

    /// The comment of the lock line at `path`; `None` without a file.
    fn comment_at(conn: &MockConnection, path: &str) -> Option<String> {
        let text = String::from_utf8(conn.file_contents(path)?).expect("utf-8 lock line");
        Some(text.splitn(4, ':').nth(3).unwrap_or_default().to_owned())
    }

    /// Both remote lock files by comment: operation lock, then pool claim.
    #[track_caller]
    fn assert_files(conn: &MockConnection, op: Option<&str>, pool: Option<&str>) {
        let host = conn.hostname();
        assert_eq!(
            comment_at(conn, TARGET_LOCK_PATH).as_deref(),
            op,
            "{host}: operation lock file"
        );
        assert_eq!(
            comment_at(conn, POOL_LOCK_PATH).as_deref(),
            pool,
            "{host}: pool claim file"
        );
    }

    /// The session's own records for `host`: operation lock, then pool claim.
    #[track_caller]
    fn assert_records(g: &HostsGroup, host: &str, op: Option<&str>, pool: Option<&str>) {
        let t = g.get(host).unwrap();
        assert_eq!(
            t.held_comment(LockKind::Op).as_deref(),
            op,
            "{host}: operation record"
        );
        assert_eq!(
            t.held_comment(LockKind::Pool).as_deref(),
            pool,
            "{host}: pool record"
        );
    }

    /// `(host, kind, proof)` per reported loss, grouped by host with each host's
    /// own order kept (the fan-out finishes hosts in any order).
    fn lost(report: &RebootReport) -> Vec<(&str, LostHoldKind, LostHoldProof)> {
        let mut losses: Vec<_> = report
            .lost_holds
            .iter()
            .map(|l| (l.host.as_str(), l.kind, l.proof))
            .collect();
        losses.sort_by_key(|(host, ..)| *host);
        losses
    }

    fn hosts(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|n| (*n).to_owned()).collect()
    }

    fn reboot_map(names: &[&str]) -> BTreeMap<String, String> {
        names
            .iter()
            .map(|n| ((*n).to_owned(), "transactional-update --reboot".to_owned()))
            .collect()
    }

    async fn reboot_named(g: &mut HostsGroup, names: &[&str]) -> RebootReport {
        g.reboot_selected("systemctl reboot", "", &hosts(names))
            .await
    }

    /// The lock file is created, but the write that settles its lease fails.
    #[tokio::test]
    async fn a_relock_that_fails_after_its_create_is_reported_and_its_lock_kept() {
        let m1 = rebooted_mock("h1")
            .with_host_time(1_700_000_000)
            .with_failing_touch()
            .with_overwrite_error(TARGET_LOCK_PATH);
        let mut target = over(&m1);
        target.set_lease(crate::lease::LeaseKeeper::new(
            "inst01",
            &mtui_config::Config::default(),
        ));
        let mut g = HostsGroup::new(vec![target], false);

        let report = g
            .reboot_selected("systemctl reboot", "PI testing", &hosts(&["h1"]))
            .await;

        assert!(report.outcomes["h1"].is_ok());
        let described: Vec<String> = report.lost_holds.iter().map(LostHold::describe).collect();
        assert_eq!(
            described,
            [
                "h1: re-take of the operation lock (PI testing) failed; sftp error on h1: scripted \
              overwrite failure: /var/lock/mtui.lock; the host may be unlocked"
            ]
        );
        assert_eq!(
            comment_at(&m1, TARGET_LOCK_PATH).as_deref(),
            Some("PI testing lease=inst01")
        );
        let unlocked = g.unlock_taken(&hosts(&["h1"])).await;
        assert_eq!(unlocked["h1"], LockOutcome::Released);
        assert_files(&m1, None, None);
    }

    #[tokio::test]
    async fn a_relock_whose_write_failed_leaves_no_file_or_names_it() {
        let left_empty = || {
            rebooted_mock("h1")
                .with_exclusive_write_left_empty(TARGET_LOCK_PATH)
                .with_mtime(TARGET_LOCK_PATH, a_minute_ago())
        };
        for (m1, removable) in [
            (left_empty(), true),
            (left_empty().failing_sftp_remove(), false),
        ] {
            let mut g = HostsGroup::new(vec![holding(&m1, "h1", None, None).await], false);

            let report = g
                .reboot_selected("systemctl reboot", "PI testing", &hosts(&["h1"]))
                .await;

            assert_eq!(report.lost_holds.len(), 1);
            let line = report.lost_holds[0].describe();
            assert!(
                line.starts_with(&format!(
                    "h1: re-take of the operation lock (PI testing) failed; {WRITE_FAILED}; "
                )),
                "{line}"
            );
            assert!(line.ends_with("; the host may be unlocked"), "{line}");
            assert_eq!(
                line.contains("`unlock -t h1 --force` removes it"),
                !removable,
                "{line}"
            );
            assert_eq!(m1.file_contents(TARGET_LOCK_PATH).is_none(), removable);
            // The file left there is still this session's to release.
            assert_eq!(g.leftovers().contains_key("h1"), !removable);
        }
    }

    /// A group on `host` whose lock of `path` is on record only as a file left:
    /// a call for `comment` that created it could neither confirm nor read it.
    async fn left_unread(host: &MockConnection, path: &str, comment: &str) -> HostsGroup {
        leaving(
            host,
            host.clone().with_exclusive_write_unanswered(path),
            path,
            comment,
        )
        .await
    }

    async fn leaving(
        host: &MockConnection,
        creating: MockConnection,
        path: &str,
        comment: &str,
    ) -> HostsGroup {
        let mut earlier = over(&creating.with_open_error_after_create(path));
        let mut target = over(host);
        let kind = if path == POOL_LOCK_PATH {
            for t in [&mut earlier, &mut target] {
                t.set_rrid(POOL_RRID);
            }
            earlier.pool_claim(comment).await.unwrap_err();
            LockKind::Pool
        } else {
            earlier.lock(comment).await.unwrap_err();
            LockKind::Op
        };
        target.inherit_unwritten(&mut earlier);
        assert!(target.may_have_left_file(kind));
        HostsGroup::new(vec![target], false)
    }

    fn wiped_by_reboot(path: &str) -> MockConnection {
        rebooted_mock("h1").with_fire_and_forget_wipe(path)
    }

    const BOTH_LOCKS: [(&str, &str); 2] =
        [(TARGET_LOCK_PATH, OP_HOLD), (POOL_LOCK_PATH, POOL_COMMENT)];

    fn described(report: &RebootReport) -> Vec<String> {
        report.lost_holds.iter().map(LostHold::describe).collect()
    }

    fn maybe_cleared() -> String {
        format!(
            "h1: reboot may have cleared the operation lock ({OP_HOLD}); its file could not be \
             read before ("
        )
    }

    #[tokio::test]
    async fn a_reboot_takes_a_reservation_known_only_as_a_file_left_again() {
        let mut dropped = Vec::new();
        for (path, comment) in BOTH_LOCKS {
            for transactional in [false, true] {
                let m1 = wiped_by_reboot(path);
                let mut g = left_unread(&m1, path, comment).await;

                let report = if transactional {
                    g.reboot_transactional(&reboot_map(&["h1"])).await
                } else {
                    reboot_named(&mut g, &["h1"]).await
                };

                let kind = match path {
                    POOL_LOCK_PATH => LockKind::Pool,
                    _ => LockKind::Op,
                };
                let said = described(&report);
                let held = g.get("h1").unwrap().held_comment(kind);
                if comment_at(&m1, path).as_deref() != Some(comment)
                    || held.as_deref() != Some(comment)
                    || !said.is_empty()
                {
                    dropped.push((path, transactional, m1.file_contents(path), held, said));
                }
            }
        }
        assert!(dropped.is_empty(), "{dropped:?}");
    }

    /// The file is read before the reboot or not at all: afterwards it is gone.
    #[tokio::test]
    async fn a_reboot_over_a_file_it_could_not_read_says_what_it_may_have_cleared() {
        for unread_after in [false, true] {
            // The first read is the one that failed in `left_unread`.
            let mut m1 =
                wiped_by_reboot(TARGET_LOCK_PATH).with_nth_open_timeout(TARGET_LOCK_PATH, 2);
            if unread_after {
                m1 = m1.with_nth_open_timeout(TARGET_LOCK_PATH, 3);
            }
            let mut g = left_unread(&m1, TARGET_LOCK_PATH, OP_HOLD).await;

            let report = reboot_named(&mut g, &["h1"]).await;

            let lines = described(&report);
            assert_eq!(lines.len(), 1, "{unread_after}: {lines:?}");
            assert!(lines[0].starts_with(&maybe_cleared()), "{lines:?}");
            assert!(
                lines[0].contains("timed out on h1")
                    && lines[0].ends_with("; the host may be unlocked"),
                "{lines:?}"
            );
            assert_files(&m1, None, None);
            assert_records(&g, "h1", None, None);
            // Still unread, the file may be there for all this session knows.
            assert_eq!(g.leftovers().contains_key("h1"), unread_after);
        }
    }

    /// The host stays in use, so its claim is wanted back in any case.
    #[tokio::test]
    async fn a_reboot_takes_a_pool_claim_it_could_not_read_again() {
        for wiped in [true, false] {
            let m1 = if wiped {
                wiped_by_reboot(POOL_LOCK_PATH)
            } else {
                rebooted_mock("h1").failing_fire_and_forget()
            };
            // A claim also looks before it creates.
            let m1 = m1.with_nth_open_timeout(POOL_LOCK_PATH, 3);
            let mut g = left_unread(&m1, POOL_LOCK_PATH, POOL_COMMENT).await;

            let report = reboot_named(&mut g, &["h1"]).await;

            assert_eq!(described(&report), Vec::<String>::new(), "{wiped}");
            assert_files(&m1, None, Some(POOL_COMMENT));
            assert_records(&g, "h1", None, Some(POOL_COMMENT));
        }

        let carol = carol_pool_line();
        let m1 = rebooted_mock("h1")
            .with_fire_and_forget_plant(POOL_LOCK_PATH, carol.clone())
            .with_nth_open_timeout(POOL_LOCK_PATH, 3);
        let mut g = left_unread(&m1, POOL_LOCK_PATH, POOL_COMMENT).await;

        let lines = described(&reboot_named(&mut g, &["h1"]).await);

        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("pool claim held by carol"), "{lines:?}");
        assert_eq!(m1.file_contents(POOL_LOCK_PATH), line(&carol));
        assert_records(&g, "h1", None, None);
    }

    const LEASE_NOW: u64 = 1_700_000_000;

    fn leasing(instance: &str) -> crate::lease::LeaseKeeper {
        crate::lease::LeaseKeeper::new(instance, &mtui_config::Config::default())
            .expect("leasing on")
    }

    /// [`left_unread`] for a leased reservation on `host`, which has a clock.
    async fn left_unread_leased(
        host: &MockConnection,
        comment: &str,
    ) -> (HostsGroup, crate::lease::LeaseKeeper) {
        let keeper = leasing("inst01");
        let mut earlier = over(
            &host
                .clone()
                .with_exclusive_write_unanswered(TARGET_LOCK_PATH)
                .with_open_error_after_create(TARGET_LOCK_PATH),
        );
        earlier.set_lease(Some(keeper.clone()));
        earlier.lock(comment).await.unwrap_err();
        // Without one, the age of a lease is unknown and nothing ever expires it.
        host.set_mtime(TARGET_LOCK_PATH, LEASE_NOW);
        let mut target = over(host);
        target.set_lease(Some(keeper.clone()));
        target.inherit_unwritten(&mut earlier);
        (HostsGroup::new(vec![target], false), keeper)
    }

    fn touches(conn: &MockConnection) -> usize {
        let commands = conn.commands();
        commands.iter().filter(|c| c.starts_with("touch ")).count()
    }

    /// Whether the reservation on `host` outlives its lease under `keeper`'s
    /// renewals: another mtui of this user may remove an expired one.
    async fn is_renewed(host: &MockConnection, keeper: &crate::lease::LeaseKeeper) -> bool {
        host.set_host_time(LEASE_NOW + keeper.lease_age() + 60);
        keeper.renew_all().await;
        let mut other = over(host);
        other.set_lease(Some(leasing("inst02")));
        other
            .reap_expired_mine(LockKind::Op)
            .await
            .unwrap()
            .is_none()
            && host.file_contents(TARGET_LOCK_PATH).is_some()
    }

    #[tokio::test]
    async fn a_reservation_found_in_a_file_left_keeps_its_lease() {
        let mut expired = Vec::new();
        // After a reboot that did not happen.
        let m1 = rebooted_mock("h1")
            .with_host_time(LEASE_NOW)
            .failing_fire_and_forget()
            .with_nth_open_timeout(TARGET_LOCK_PATH, 2);
        let (mut g, keeper) = left_unread_leased(&m1, OP_HOLD).await;
        reboot_named(&mut g, &["h1"]).await;
        assert_records(&g, "h1", Some(OP_HOLD), None);
        if !is_renewed(&m1, &keeper).await {
            expired.push("reboot");
        }

        // By the release after an operation, or after an aborted one.
        for held in [false, true] {
            let m1 = rebooted_mock("h1").with_host_time(LEASE_NOW);
            let (mut g, keeper) = left_unread_leased(&m1, OP_HOLD).await;
            release(&mut g, held).await;
            assert_records(&g, "h1", Some(OP_HOLD), None);
            let costs = touches(&m1);
            if !is_renewed(&m1, &keeper).await {
                expired.push(if held { "after an abort" } else { "at the end" });
            }
            assert_eq!(costs, 1);
        }
        assert!(expired.is_empty(), "{expired:?}");
    }

    /// An operation lock found that way is released at once.
    #[tokio::test]
    async fn an_operation_lock_found_in_a_file_left_is_released_without_a_lease() {
        let m1 = rebooted_mock("h1").with_host_time(LEASE_NOW);
        let (mut g, _keeper) = left_unread_leased(&m1, "").await;
        assert_eq!(release(&mut g, false).await, Some(LockOutcome::Released));
        assert_eq!(touches(&m1), 0);
        assert_files(&m1, None, None);
    }

    /// The host cannot renew: the line goes without a lease, or stays as it is.
    #[tokio::test]
    async fn a_reservation_found_in_a_file_left_is_kept_where_no_lease_can_be() {
        for rewritten in [true, false] {
            let mut m1 = rebooted_mock("h1")
                .with_host_time(LEASE_NOW)
                .with_failing_touch();
            if !rewritten {
                m1 = m1.with_overwrite_error(TARGET_LOCK_PATH);
            }
            let (mut g, _keeper) = left_unread_leased(&m1, OP_HOLD).await;

            let outcome = release(&mut g, false).await;

            let kept = LockOutcome::Skipped("reservation kept".to_owned());
            assert_eq!(outcome, Some(kept), "{rewritten}");
            let leased = format!("{OP_HOLD} lease=inst01");
            let want = if rewritten { OP_HOLD } else { &leased };
            assert_eq!(comment_at(&m1, TARGET_LOCK_PATH).as_deref(), Some(want));
            assert_records(&g, "h1", Some(OP_HOLD), None);
        }
    }

    /// Nothing is left to settle, and the last read of the host failed.
    #[tokio::test]
    async fn settling_nothing_leaves_the_lease_of_a_hold_alone() {
        let m1 = rebooted_mock("h1")
            .with_host_time(LEASE_NOW)
            .with_nth_open_timeout(TARGET_LOCK_PATH, 1);
        let keeper = leasing("inst01");
        let mut target = over(&m1);
        target.set_lease(Some(keeper.clone()));
        target.lock(OP_HOLD).await.unwrap();
        m1.set_mtime(TARGET_LOCK_PATH, LEASE_NOW);
        target.is_locked().await.unwrap_err();
        let mut g = HostsGroup::new(vec![target], false);

        release(&mut g, false).await;

        assert!(is_renewed(&m1, &keeper).await);
    }

    /// Unread before a reboot that never reached the host, the reservation is
    /// found after it, and no relock comment replaces it.
    #[tokio::test]
    async fn a_reservation_unread_before_a_reboot_that_did_not_happen_is_kept() {
        for relock in ["", "PI testing"] {
            let m1 = rebooted_mock("h1")
                .failing_fire_and_forget()
                .with_nth_open_timeout(TARGET_LOCK_PATH, 2);
            let mut g = left_unread(&m1, TARGET_LOCK_PATH, OP_HOLD).await;

            let report = g
                .reboot_selected("systemctl reboot", relock, &hosts(&["h1"]))
                .await;

            assert!(report.outcomes["h1"].is_err());
            assert_eq!(described(&report), Vec::<String>::new(), "{relock}");
            assert_eq!(comment_at(&m1, TARGET_LOCK_PATH).as_deref(), Some(OP_HOLD));
            assert_records(&g, "h1", Some(OP_HOLD), None);
        }
    }

    #[tokio::test]
    async fn a_relock_covers_a_reservation_unread_before_the_reboot_only_with_its_comment() {
        for relock in [OP_HOLD, "PI testing"] {
            let m1 = wiped_by_reboot(TARGET_LOCK_PATH).with_nth_open_timeout(TARGET_LOCK_PATH, 2);
            let mut g = left_unread(&m1, TARGET_LOCK_PATH, OP_HOLD).await;

            let report = g
                .reboot_selected("systemctl reboot", relock, &hosts(&["h1"]))
                .await;

            let lines = described(&report);
            assert_eq!(lines.len(), usize::from(relock != OP_HOLD), "{lines:?}");
            for line in &lines {
                assert!(line.starts_with(&maybe_cleared()), "{line}");
                assert!(
                    line.ends_with("); this session holds the lock now (PI testing)"),
                    "{line}"
                );
            }
            assert_eq!(comment_at(&m1, TARGET_LOCK_PATH).as_deref(), Some(relock));
            assert_records(&g, "h1", Some(relock), None);
        }
    }

    /// The relock comment's lock was not taken, so it is not claimed to be held.
    #[tokio::test]
    async fn a_reservation_unread_before_the_reboot_names_the_lock_as_the_relock_left_it() {
        let refused =
            rebooted_mock("h1").with_fire_and_forget_plant(TARGET_LOCK_PATH, ALICE_OP_LINE);
        let wiped = wiped_by_reboot(TARGET_LOCK_PATH);
        let failed = wiped
            .clone()
            .with_exclusive_write_left_empty(TARGET_LOCK_PATH)
            .with_mtime(TARGET_LOCK_PATH, a_minute_ago());
        for (creating, m1, holder) in [
            (refused.clone(), refused, "alice"),
            (wiped, failed, "the host may be unlocked"),
        ] {
            let m1 = m1.with_nth_open_timeout(TARGET_LOCK_PATH, 2);
            let creating = creating.with_exclusive_write_unanswered(TARGET_LOCK_PATH);
            let mut g = leaving(&m1, creating, TARGET_LOCK_PATH, OP_HOLD).await;

            let report = g
                .reboot_selected("systemctl reboot", "PI testing", &hosts(&["h1"]))
                .await;

            let lines = described(&report);
            assert_eq!(lines.len(), 2, "{lines:?}");
            let retake = "h1: re-take of the operation lock (PI testing) failed; ";
            assert!(lines[0].starts_with(retake), "{lines:?}");
            assert!(lines[1].starts_with(&maybe_cleared()), "{lines:?}");
            let (_, now) = lines[1].rsplit_once("; ").unwrap();
            assert!(now.contains(holder), "{lines:?}");
            assert_records(&g, "h1", None, None);
        }
    }

    /// The next reboot finds the wiped file gone and drops the record, so the
    /// first one is the last to know of the hold.
    #[tokio::test]
    async fn an_unread_hold_is_named_when_the_host_does_not_come_back() {
        for (path, comment) in BOTH_LOCKS {
            // A relock that never ran covers nothing.
            for relock in ["", comment] {
                // The read before the reboot; a claim also looks before it creates.
                let read = if path == POOL_LOCK_PATH { 3 } else { 2 };
                let m1 = wiped_by_reboot(path)
                    .failing_reconnect()
                    .with_nth_open_timeout(path, read);
                let mut g = left_unread(&m1, path, comment).await;

                let report = g
                    .reboot_selected("systemctl reboot", relock, &hosts(&["h1"]))
                    .await;

                assert!(report.outcomes["h1"].is_err());
                let (kind, noun) = match path {
                    POOL_LOCK_PATH => (LostHoldKind::PoolClaim, "pool claim"),
                    _ => (LostHoldKind::OperationLock, "operation lock"),
                };
                assert_eq!(lost(&report), [("h1", kind, LostHoldProof::Unread)]);
                let line = report.lost_holds[0].describe();
                assert!(
                    line.starts_with(&format!(
                        "h1: reboot may have cleared the {noun} ({comment}); its file could not \
                         be read before ("
                    )),
                    "{line}"
                );
                assert!(line.contains("timed out on h1"), "{line}");
                assert!(line.ends_with("); the host did not reconnect"), "{line}");
                assert_files(&m1, None, None);
                assert!(g.leftovers().contains_key("h1"), "the record is kept");

                let again = reboot_named(&mut g, &["h1"]).await;

                assert_eq!(described(&again), Vec::<String>::new(), "{path}");
                assert!(!g.leftovers().contains_key("h1"), "the file is gone");
            }
        }
    }

    /// Nothing was reserved, so nothing is restored, and nothing was lost.
    #[tokio::test]
    async fn a_reboot_restores_no_file_that_never_held_its_line() {
        for (path, comment) in BOTH_LOCKS {
            for removable in [true, false] {
                let mut m1 = wiped_by_reboot(path).with_mtime(path, a_minute_ago());
                if !removable {
                    m1 = m1.failing_sftp_remove();
                }
                let creating = m1.clone().with_exclusive_write_left_empty(path);
                let mut g = leaving(&m1, creating, path, comment).await;
                assert_eq!(m1.file_contents(path), Some(Vec::new()));

                let report = reboot_named(&mut g, &["h1"]).await;

                assert_eq!(described(&report), Vec::<String>::new(), "{path}");
                assert_eq!(m1.file_contents(path), None, "{path} {removable}");
                assert_records(&g, "h1", None, None);
            }
        }
    }

    /// The lock of an operation that is over is not wanted back, so the host is
    /// not read for it either.
    #[tokio::test]
    async fn a_reboot_does_not_restore_an_operation_lock_known_only_as_a_file_left() {
        let m1 = wiped_by_reboot(TARGET_LOCK_PATH);
        let mut g = left_unread(&m1, TARGET_LOCK_PATH, "").await;
        let before = reads(&m1);

        let report = reboot_named(&mut g, &["h1"]).await;

        assert_eq!(described(&report), Vec::<String>::new());
        assert_eq!(reads(&m1), before);
        assert_files(&m1, None, None);
        assert_records(&g, "h1", None, None);
    }

    #[tokio::test]
    async fn a_reboot_leaves_another_owners_lock_where_a_file_left_was() {
        // Taken before the reboot, which then does not happen: nothing of ours.
        let m1 = rebooted_mock("h1").failing_fire_and_forget();
        let mut g = left_unread(&m1, TARGET_LOCK_PATH, OP_HOLD).await;
        plant(&m1, TARGET_LOCK_PATH, ALICE_OP_LINE).await;
        let report = reboot_named(&mut g, &["h1"]).await;
        assert_eq!(described(&report), Vec::<String>::new());
        assert_eq!(m1.file_contents(TARGET_LOCK_PATH), line(ALICE_OP_LINE));

        // Taken in the reboot gap, with the reservation read before it or not.
        for unread in [false, true] {
            let mut m1 =
                rebooted_mock("h1").with_fire_and_forget_plant(TARGET_LOCK_PATH, ALICE_OP_LINE);
            if unread {
                m1 = m1.with_nth_open_timeout(TARGET_LOCK_PATH, 2);
            }
            let mut g = left_unread(&m1, TARGET_LOCK_PATH, OP_HOLD).await;

            let report = reboot_named(&mut g, &["h1"]).await;

            let lines = described(&report);
            let cleared = format!("h1: reboot cleared the operation lock ({OP_HOLD}); ");
            let want = if unread { maybe_cleared() } else { cleared };
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert!(lines[0].starts_with(&want), "{lines:?}");
            assert!(
                lines[0].contains("alice") && !lines[0].contains("may be unlocked"),
                "{lines:?}"
            );
            assert_eq!(m1.file_contents(TARGET_LOCK_PATH), line(ALICE_OP_LINE));
            assert_records(&g, "h1", None, None);
        }
    }

    /// This session held no lock there, so none was cleared.
    #[tokio::test]
    async fn a_relock_refused_by_another_owner_is_reported_as_not_taken() {
        let m1 =
            rebooted_mock("h1").with_file(TARGET_LOCK_PATH, b"1700000000:alice:4242:busy".to_vec());
        let mut g = HostsGroup::new(vec![holding(&m1, "h1", None, None).await], false);

        let report = g
            .reboot_selected("systemctl reboot", "PI testing", &hosts(&["h1"]))
            .await;

        assert!(report.outcomes["h1"].is_ok());
        assert_eq!(report.lost_holds.len(), 1);
        let description = report.lost_holds[0].describe();
        assert!(
            description.starts_with("h1: re-take of the operation lock (PI testing) failed; ")
                && description.contains("alice")
                && !description.contains("may be unlocked"),
            "{description}"
        );
        assert_files(&m1, Some("busy"), None);
        assert_records(&g, "h1", None, None);
    }

    #[tokio::test]
    async fn a_temporary_lock_taken_over_during_reboot_is_not_overwritten_by_pi_relock() {
        let m1 = rebooted_mock("h1")
            .with_fire_and_forget_plant(TARGET_LOCK_PATH, ALICE_OP_LINE.as_bytes().to_vec());
        let target = holding(&m1, "h1", Some(""), None).await;
        let mut g = HostsGroup::new(vec![target], false);
        let selected = hosts(&["h1"]);

        let report = g
            .reboot_selected_with_temporary_locks(
                "systemctl reboot",
                "PI testing",
                &selected,
                &selected,
            )
            .await;

        assert!(report.outcomes["h1"].is_ok());
        assert_eq!(report.lost_holds.len(), 1);
        let description = report.lost_holds[0].describe();
        assert!(
            description.starts_with("h1: re-take of the operation lock (PI testing) failed; ")
                && description.contains("alice")
                && !description.contains("may be unlocked"),
            "{description}"
        );
        assert_eq!(m1.file_contents(TARGET_LOCK_PATH), line(ALICE_OP_LINE));
        assert_records(&g, "h1", None, None);
    }

    #[tokio::test]
    async fn a_reboot_of_a_host_holding_nothing_creates_no_reservation() {
        let m1 = rebooted_mock("h1");
        let mut g = HostsGroup::new(vec![holding(&m1, "h1", None, None).await], false);

        let report = reboot_named(&mut g, &["h1"]).await;

        assert!(report.outcomes["h1"].is_ok());
        assert!(report.lost_holds.is_empty(), "{:?}", report.lost_holds);
        assert_files(&m1, None, None);
        assert_records(&g, "h1", None, None);
    }

    #[tokio::test]
    async fn a_transactional_reboot_of_a_host_holding_nothing_creates_no_reservation() {
        let m1 = rebooted_mock("h1");
        let mut g = HostsGroup::new(vec![holding(&m1, "h1", None, None).await], false);

        let report = g.reboot_transactional(&reboot_map(&["h1"])).await;

        assert!(report.outcomes["h1"].is_ok());
        assert!(report.lost_holds.is_empty(), "{:?}", report.lost_holds);
        assert_files(&m1, None, None);
        assert_records(&g, "h1", None, None);
    }

    #[tokio::test]
    async fn reboot_restores_only_the_operation_lock_it_held() {
        let m1 = rebooted_mock("h1");
        let mut g = HostsGroup::new(vec![holding(&m1, "h1", Some(OP_HOLD), None).await], false);
        wipe(&m1, TARGET_LOCK_PATH).await;

        let report = reboot_named(&mut g, &["h1"]).await;

        assert!(report.outcomes["h1"].is_ok());
        assert!(report.lost_holds.is_empty(), "{:?}", report.lost_holds);
        assert_files(&m1, Some(OP_HOLD), None);
        assert_records(&g, "h1", Some(OP_HOLD), None);
    }

    #[tokio::test]
    async fn reboot_restores_only_the_pool_claim_it_held() {
        let m1 = rebooted_mock("h1");
        let mut g = HostsGroup::new(
            vec![holding(&m1, "h1", None, Some(POOL_COMMENT)).await],
            false,
        );
        wipe(&m1, POOL_LOCK_PATH).await;

        let report = reboot_named(&mut g, &["h1"]).await;

        assert!(report.outcomes["h1"].is_ok());
        assert!(report.lost_holds.is_empty(), "{:?}", report.lost_holds);
        assert_files(&m1, None, Some(POOL_COMMENT));
        assert_records(&g, "h1", None, Some(POOL_COMMENT));
    }

    #[tokio::test]
    async fn reboot_restores_both_holds_it_held_each_under_its_own_comment() {
        let m1 = rebooted_mock("h1");
        let mut g = HostsGroup::new(
            vec![holding(&m1, "h1", Some(OP_HOLD), Some(POOL_COMMENT)).await],
            false,
        );
        wipe(&m1, TARGET_LOCK_PATH).await;
        wipe(&m1, POOL_LOCK_PATH).await;

        let report = reboot_named(&mut g, &["h1"]).await;

        assert!(report.outcomes["h1"].is_ok());
        assert!(report.lost_holds.is_empty(), "{:?}", report.lost_holds);
        assert_files(&m1, Some(OP_HOLD), Some(POOL_COMMENT));
        assert_records(&g, "h1", Some(OP_HOLD), Some(POOL_COMMENT));
    }

    #[tokio::test]
    async fn reboot_transactional_restores_both_holds_it_held() {
        let m1 = rebooted_mock("h1");
        let mut g = HostsGroup::new(
            vec![holding(&m1, "h1", Some(OP_HOLD), Some(POOL_COMMENT)).await],
            false,
        );
        wipe(&m1, TARGET_LOCK_PATH).await;
        wipe(&m1, POOL_LOCK_PATH).await;

        let report = g.reboot_transactional(&reboot_map(&["h1"])).await;

        assert!(report.outcomes["h1"].is_ok());
        assert!(report.lost_holds.is_empty(), "{:?}", report.lost_holds);
        assert_files(&m1, Some(OP_HOLD), Some(POOL_COMMENT));
        assert_records(&g, "h1", Some(OP_HOLD), Some(POOL_COMMENT));
    }

    #[tokio::test]
    async fn an_operation_lock_lost_to_a_foreign_owner_leaves_the_pool_claim_restored() {
        let m1 = rebooted_mock("h1");
        let mut g = HostsGroup::new(
            vec![holding(&m1, "h1", Some(OP_HOLD), Some(POOL_COMMENT)).await],
            false,
        );
        wipe(&m1, TARGET_LOCK_PATH).await;
        wipe(&m1, POOL_LOCK_PATH).await;
        plant(&m1, TARGET_LOCK_PATH, ALICE_OP_LINE).await;

        let report = reboot_named(&mut g, &["h1"]).await;

        assert!(
            report.outcomes["h1"].is_ok(),
            "a lost hold is not a failure"
        );
        assert_eq!(
            lost(&report),
            [("h1", LostHoldKind::OperationLock, LostHoldProof::Proven)]
        );
        assert_eq!(report.lost_holds[0].comment, OP_HOLD);
        assert!(report.lost_holds[0].reason.contains("alice"));
        assert_eq!(
            m1.file_contents(TARGET_LOCK_PATH),
            line(ALICE_OP_LINE),
            "the foreign line is untouched"
        );
        assert_eq!(
            comment_at(&m1, POOL_LOCK_PATH).as_deref(),
            Some(POOL_COMMENT)
        );
        assert_records(&g, "h1", None, Some(POOL_COMMENT));
    }

    #[tokio::test]
    async fn a_pool_claim_lost_to_a_foreign_owner_leaves_the_operation_lock_restored() {
        let m1 = rebooted_mock("h1");
        let mut g = HostsGroup::new(
            vec![holding(&m1, "h1", Some(OP_HOLD), Some(POOL_COMMENT)).await],
            false,
        );
        let carol = carol_pool_line();
        wipe(&m1, TARGET_LOCK_PATH).await;
        wipe(&m1, POOL_LOCK_PATH).await;
        plant(&m1, POOL_LOCK_PATH, &carol).await;

        let report = reboot_named(&mut g, &["h1"]).await;

        assert!(
            report.outcomes["h1"].is_ok(),
            "a lost hold is not a failure"
        );
        assert_eq!(
            lost(&report),
            [("h1", LostHoldKind::PoolClaim, LostHoldProof::Proven)]
        );
        assert_eq!(report.lost_holds[0].comment, POOL_COMMENT);
        assert!(report.lost_holds[0].reason.contains("carol"));
        assert_eq!(
            m1.file_contents(POOL_LOCK_PATH),
            line(&carol),
            "the foreign claim is untouched"
        );
        assert_eq!(comment_at(&m1, TARGET_LOCK_PATH).as_deref(), Some(OP_HOLD));
        assert_records(&g, "h1", Some(OP_HOLD), None);
    }

    /// Both holds go to other owners: the operation lock is reported first, each
    /// foreign line survives byte for byte, and neither record outlives its hold,
    /// so a later release never reaches for either line.
    #[tokio::test]
    async fn both_holds_lost_to_foreign_owners_are_reported_operation_first() {
        let m1 = rebooted_mock("h1");
        let mut g = HostsGroup::new(
            vec![holding(&m1, "h1", Some(OP_HOLD), Some(POOL_COMMENT)).await],
            false,
        );
        let carol = carol_pool_line();
        wipe(&m1, TARGET_LOCK_PATH).await;
        wipe(&m1, POOL_LOCK_PATH).await;
        plant(&m1, TARGET_LOCK_PATH, ALICE_OP_LINE).await;
        plant(&m1, POOL_LOCK_PATH, &carol).await;

        let report = reboot_named(&mut g, &["h1"]).await;

        assert!(
            report.outcomes["h1"].is_ok(),
            "a lost hold is not a failure"
        );
        assert_eq!(
            lost(&report),
            [
                ("h1", LostHoldKind::OperationLock, LostHoldProof::Proven),
                ("h1", LostHoldKind::PoolClaim, LostHoldProof::Proven),
            ]
        );
        assert_records(&g, "h1", None, None);

        let names = hosts(&["h1"]);
        let unlock = g.unlock_taken(&names).await;
        assert!(
            matches!(unlock["h1"], LockOutcome::Skipped(_)),
            "no operation record left to release: {:?}",
            unlock["h1"]
        );
        let collected = std::sync::Mutex::new(BTreeMap::new());
        g.pool_unlock_collecting(false, &names, &collected).await;
        let pool_unlock = collected.into_inner().unwrap();
        assert!(
            matches!(pool_unlock["h1"], LockOutcome::Contended(_)),
            "the foreign claim is contended, not released: {:?}",
            pool_unlock["h1"]
        );
        assert_eq!(m1.file_contents(TARGET_LOCK_PATH), line(ALICE_OP_LINE));
        assert_eq!(m1.file_contents(POOL_LOCK_PATH), line(&carol));
    }

    /// An operation re-take that cannot read the host proves nothing: the record
    /// stays and the unreadable line is not touched, while the pool claim, a
    /// separate file, is still restored.
    #[tokio::test]
    async fn an_unproven_operation_loss_leaves_its_line_and_still_restores_the_pool_claim() {
        let m1 = rebooted_mock("h1").with_open_error(TARGET_LOCK_PATH);
        let mut g = HostsGroup::new(
            vec![holding(&m1, "h1", Some(OP_HOLD), Some(POOL_COMMENT)).await],
            false,
        );
        wipe(&m1, TARGET_LOCK_PATH).await;
        wipe(&m1, POOL_LOCK_PATH).await;
        plant(&m1, TARGET_LOCK_PATH, ALICE_OP_LINE).await;

        let report = reboot_named(&mut g, &["h1"]).await;

        assert!(
            report.outcomes["h1"].is_ok(),
            "a lost hold is not a failure"
        );
        assert_eq!(
            lost(&report),
            [("h1", LostHoldKind::OperationLock, LostHoldProof::Unproven)]
        );
        assert!(
            report.lost_holds[0]
                .reason
                .ends_with("; the host may be unlocked"),
            "{}",
            report.lost_holds[0].reason
        );
        assert_eq!(
            m1.file_contents(TARGET_LOCK_PATH),
            line(ALICE_OP_LINE),
            "an unreadable line is never overwritten"
        );
        assert_eq!(
            comment_at(&m1, POOL_LOCK_PATH).as_deref(),
            Some(POOL_COMMENT)
        );
        assert_records(&g, "h1", Some(OP_HOLD), Some(POOL_COMMENT));
    }

    /// A host whose re-take after the reboot lands the line of `path`, with
    /// neither the reply nor the read that would settle it.
    async fn retaken_unread(path: &str, comment: &str) -> (HostsGroup, MockConnection) {
        let m1 = rebooted_mock("h1")
            .with_file(path, own_line(&format!(":{comment}")))
            .with_exclusive_write_unanswered(path)
            .with_open_error_after_create(path);
        let (op, pool) = if path == POOL_LOCK_PATH {
            (None, Some(comment))
        } else {
            (Some(comment), None)
        };
        let mut g = HostsGroup::new(vec![holding(&m1, "h1", op, pool).await], false);
        assert_records(&g, "h1", op, pool);
        wipe(&m1, path).await;

        let report = reboot_named(&mut g, &["h1"]).await;

        assert_eq!(lost(&report).len(), 1);
        assert_eq!(report.lost_holds[0].proof, LostHoldProof::Unproven);
        assert_eq!(comment_at(&m1, path).as_deref(), Some(comment));
        (g, m1)
    }

    #[tokio::test]
    async fn a_lock_a_failed_retake_landed_is_released_by_a_plain_unlock() {
        let (mut g, m1) = retaken_unread(TARGET_LOCK_PATH, OP_HOLD).await;
        assert!(g.leftovers()["h1"].operation_lock.is_some());

        let unlock = g.unlock_taken(&hosts(&["h1"])).await;

        assert_eq!(unlock["h1"], LockOutcome::Released);
        assert_eq!(m1.file_contents(TARGET_LOCK_PATH), None);
        assert!(g.leftovers().is_empty());
    }

    /// `run`'s and `update`'s own lock and release leave the reservation alone.
    async fn assert_reservation_survives(g: &mut HostsGroup, conn: &MockConnection, comment: &str) {
        g.update_lock(None).await.expect("our own reservation");
        g.unlock(None).await;
        assert_eq!(comment_at(conn, TARGET_LOCK_PATH).as_deref(), Some(comment));
        assert_eq!(g.lock("", None).await["h1"], LockOutcome::Acquired);
        g.unlock(None).await;
        assert_eq!(comment_at(conn, TARGET_LOCK_PATH).as_deref(), Some(comment));

        let unlock = g.unlock_taken(&hosts(&["h1"])).await;
        assert_eq!(unlock["h1"], LockOutcome::Released);
        assert_eq!(conn.file_contents(TARGET_LOCK_PATH), None);
    }

    #[tokio::test]
    async fn a_reservation_a_failed_retake_landed_is_still_the_sessions() {
        let (mut g, m1) = retaken_unread(TARGET_LOCK_PATH, OP_HOLD).await;
        assert_reservation_survives(&mut g, &m1, OP_HOLD).await;
    }

    #[tokio::test]
    async fn a_reservation_wiped_from_the_host_is_put_back_by_the_next_operation() {
        for comment in [OP_HOLD, "testing of SUSE:PI:1.2:5"] {
            let m1 = MockConnection::new("h1");
            let mut g = HostsGroup::new(vec![holding(&m1, "h1", Some(comment), None).await], false);
            wipe(&m1, TARGET_LOCK_PATH).await;
            assert_reservation_survives(&mut g, &m1, comment).await;

            let mut g = HostsGroup::new(vec![holding(&m1, "h1", Some(comment), None).await], false);
            wipe(&m1, TARGET_LOCK_PATH).await;
            assert_eq!(g.lock("", None).await["h1"], LockOutcome::Acquired);
            g.unlock(None).await;
            assert_eq!(comment_at(&m1, TARGET_LOCK_PATH).as_deref(), Some(comment));
            assert_records(&g, "h1", Some(comment), None);
        }
    }

    /// A host whose next lock puts the wiped reservation `OP_HOLD` back, with
    /// neither the reply nor the read that would settle it; `script` adds to that.
    async fn wiped_landing_unread(
        script: impl FnOnce(MockConnection) -> MockConnection,
    ) -> (HostsGroup, MockConnection) {
        let h1 =
            script(landed_unread()).with_file(TARGET_LOCK_PATH, own_line(&format!(":{OP_HOLD}")));
        let g = HostsGroup::new(vec![holding(&h1, "h1", Some(OP_HOLD), None).await], false);
        wipe(&h1, TARGET_LOCK_PATH).await;
        (g, h1)
    }

    #[tokio::test]
    async fn a_reservation_put_back_unread_is_kept_by_lock() {
        for comment in ["", OP_HOLD] {
            let (mut g, h1) = wiped_landing_unread(|h1| h1).await;

            assert_eq!(g.lock(comment, None).await["h1"], LockOutcome::Acquired);

            assert_files(&h1, Some(OP_HOLD), None);
            assert_records(&g, "h1", Some(OP_HOLD), None);
        }
    }

    #[tokio::test]
    async fn a_reservation_put_back_unread_is_kept_by_update_lock() {
        let (mut g, h1) = wiped_landing_unread(|h1| h1).await;

        g.update_lock(None).await.expect("the reservation is back");

        assert_files(&h1, Some(OP_HOLD), None);
        assert_records(&g, "h1", Some(OP_HOLD), None);
    }

    /// Only the line of the reservation is kept: a new comment's is the call's own.
    #[tokio::test]
    async fn a_new_comment_landed_unread_over_a_wiped_reservation_is_released() {
        let (mut g, h1) = wiped_landing_unread(|h1| h1).await;

        let outcome = g.lock("other", None).await;

        assert!(
            matches!(outcome["h1"], LockOutcome::Failed(_)),
            "{outcome:?}"
        );
        assert_files(&h1, None, None);
        assert_records(&g, "h1", None, None);
    }

    #[tokio::test]
    async fn a_reservation_put_back_that_stays_unread_is_a_file_left_for_the_next_lock() {
        // Opens: one in the first hold, one after the create, one in the release.
        let (mut g, h1) =
            wiped_landing_unread(|h1| h1.with_nth_open_timeout(TARGET_LOCK_PATH, 3)).await;

        let mut outcome = BTreeMap::new();
        let events = crate::target::test_support::capture_events(async {
            outcome = g.lock("", None).await;
        })
        .await;

        let LockOutcome::Failed(reason) = &outcome["h1"] else {
            panic!("{outcome:?}");
        };
        assert!(reason.contains("the file may still be there"), "{reason}");
        assert!(
            events.contains("whether it is put back could not be read"),
            "{events}"
        );
        assert_files(&h1, Some(OP_HOLD), None);
        assert!(g.get("h1").unwrap().may_have_left_file(LockKind::Op));

        assert_eq!(g.lock("", None).await["h1"], LockOutcome::Acquired);
        g.unlock(None).await;
        assert_files(&h1, Some(OP_HOLD), None);
    }

    /// Whether the next lock without a comment tries to put a reservation back on
    /// a host that never writes one, and what it reports.
    async fn tries_to_put_back(g: &mut HostsGroup) -> (bool, String) {
        let mut outcome = BTreeMap::new();
        let events = crate::target::test_support::capture_events(async {
            outcome = g.lock("", None).await;
        })
        .await;
        let LockOutcome::Failed(reason) = &outcome["h1"] else {
            panic!("{outcome:?}");
        };
        (
            events.contains("this session's reservation"),
            reason.clone(),
        )
    }

    /// A host whose wiped reservation `OP_HOLD` can never be written again.
    async fn never_put_back(
        script: impl FnOnce(MockConnection) -> MockConnection,
    ) -> (HostsGroup, MockConnection) {
        let h1 = script(echo("h1"))
            .with_exclusive_write_left_empty(TARGET_LOCK_PATH)
            .with_open_error_after_create(TARGET_LOCK_PATH)
            .with_mtime(TARGET_LOCK_PATH, a_minute_ago())
            .with_file(TARGET_LOCK_PATH, own_line(&format!(":{OP_HOLD}")));
        let mut g = HostsGroup::new(vec![holding(&h1, "h1", Some(OP_HOLD), None).await], false);
        wipe(&h1, TARGET_LOCK_PATH).await;

        let (tried, reason) = tries_to_put_back(&mut g).await;
        assert!(tried && !reason.contains("may still be there"), "{reason}");
        (g, h1)
    }

    #[tokio::test]
    async fn a_reservation_not_written_is_no_hold_but_stays_on_record() {
        let (mut g, h1) = never_put_back(|h1| h1).await;
        assert_files(&h1, None, None);
        assert_records(&g, "h1", None, None);
        assert!(g.leftovers().is_empty());

        g.unlock(None).await;
        assert!(unlock_held(&mut g).await.is_empty());
        assert!(tries_to_put_back(&mut g).await.0);

        plant(&h1, TARGET_LOCK_PATH, ALICE_OP_LINE).await;
        g.unlock(None).await;
        assert_eq!(h1.file_contents(TARGET_LOCK_PATH), line(ALICE_OP_LINE));
        wipe(&h1, TARGET_LOCK_PATH).await;
        assert!(tries_to_put_back(&mut g).await.0);
    }

    /// The reboot's own re-take reports the loss and gives the reservation up; one
    /// that was missing before is left to the next operation.
    #[tokio::test]
    async fn a_reboot_does_not_report_or_drop_a_reservation_still_to_be_put_back() {
        for owed in [false, true] {
            let h1 = rebooted_mock("h1")
                .with_exclusive_write_left_empty(TARGET_LOCK_PATH)
                .with_mtime(TARGET_LOCK_PATH, a_minute_ago())
                .with_file(TARGET_LOCK_PATH, own_line(&format!(":{OP_HOLD}")));
            let mut g = HostsGroup::new(vec![holding(&h1, "h1", Some(OP_HOLD), None).await], false);
            wipe(&h1, TARGET_LOCK_PATH).await;
            if owed {
                assert!(tries_to_put_back(&mut g).await.0);
            }

            let report = reboot_named(&mut g, &["h1"]).await;

            assert_eq!(lost(&report).is_empty(), owed, "{report:?}");
            assert_eq!(tries_to_put_back(&mut g).await.0, owed);
        }
    }

    #[tokio::test]
    async fn an_unlock_gives_up_a_reservation_that_was_not_put_back() {
        for theirs in [None, Some(ALICE_OP_LINE)] {
            let (mut g, h1) = never_put_back(|h1| h1).await;
            if let Some(theirs) = theirs {
                plant(&h1, TARGET_LOCK_PATH, theirs).await;
            }

            let unlock = g.unlock_taken(&hosts(&["h1"])).await;

            assert_eq!(h1.file_contents(TARGET_LOCK_PATH), theirs.and_then(line));
            match theirs {
                None => assert_eq!(unlock["h1"], LockOutcome::Released),
                Some(_) => {
                    assert!(
                        matches!(unlock["h1"], LockOutcome::Contended(_)),
                        "{unlock:?}"
                    );
                    wipe(&h1, TARGET_LOCK_PATH).await;
                }
            }
            let again = g.unlock_taken(&hosts(&["h1"])).await;
            assert!(matches!(again["h1"], LockOutcome::Skipped(_)), "{again:?}");
            assert!(!tries_to_put_back(&mut g).await.0, "{theirs:?}");
        }
    }

    /// `unlock` of a reservation given up while `theirs`, a line of this process that
    /// is on no record yet, is on the host.
    async fn assert_gives_up_beside(g: &mut HostsGroup, h1: &MockConnection, theirs: Vec<u8>) {
        plant(h1, TARGET_LOCK_PATH, std::str::from_utf8(&theirs).unwrap()).await;

        let unlock = g.unlock_taken(&hosts(&["h1"])).await;

        assert_eq!(h1.file_contents(TARGET_LOCK_PATH), Some(theirs));
        assert_eq!(
            unlock["h1"],
            LockOutcome::Skipped(
                "the lock this session had is gone, but another one of this mtui process is on \
                 the host; check list_locks"
                    .to_owned()
            )
        );
        wipe(h1, TARGET_LOCK_PATH).await;
        assert!(!tries_to_put_back(g).await.0);
    }

    #[tokio::test]
    async fn an_unlock_leaves_a_line_of_this_process_that_is_not_the_reservation() {
        for theirs in ["", ":theirs"] {
            let (mut g, h1) = never_put_back(|h1| h1).await;
            assert_gives_up_beside(&mut g, &h1, own_line(theirs)).await;
        }
    }

    #[tokio::test]
    async fn an_unlock_leaves_such_a_line_in_place_of_a_put_back_that_landed_unread() {
        let (mut g, h1) =
            wiped_landing_unread(|h1| h1.with_nth_open_timeout(TARGET_LOCK_PATH, 3)).await;
        assert!(matches!(
            g.lock("", None).await["h1"],
            LockOutcome::Failed(_)
        ));
        let theirs = own_line(":theirs");
        plant(&h1, TARGET_LOCK_PATH, std::str::from_utf8(&theirs).unwrap()).await;

        let unlock = g.unlock_taken(&hosts(&["h1"])).await;

        assert_eq!(h1.file_contents(TARGET_LOCK_PATH), Some(theirs));
        assert!(
            matches!(unlock["h1"], LockOutcome::Skipped(_)),
            "{unlock:?}"
        );
    }

    #[tokio::test]
    async fn an_unlock_leaves_such_a_line_in_place_of_a_plain_lock_that_landed_unread() {
        let h1 = landed_unread().with_nth_open_timeout(TARGET_LOCK_PATH, 2);
        let mut g = HostsGroup::new(vec![over(&h1)], false);
        failed_lock(&mut g, "").await;
        assert!(g.get("h1").unwrap().may_have_left_file(LockKind::Op));
        let theirs = own_line(":theirs");
        plant(&h1, TARGET_LOCK_PATH, std::str::from_utf8(&theirs).unwrap()).await;

        let unlock = g.unlock_taken(&hosts(&["h1"])).await;

        assert_eq!(h1.file_contents(TARGET_LOCK_PATH), Some(theirs));
        assert!(
            matches!(unlock["h1"], LockOutcome::Skipped(_)),
            "{unlock:?}"
        );
    }

    #[tokio::test]
    async fn an_unlock_that_cannot_read_a_file_left_keeps_it_on_record() {
        // Opens: after the create, the release, the first of the unlock.
        let h1 = landed_unread()
            .with_nth_open_timeout(TARGET_LOCK_PATH, 2)
            .with_nth_open_timeout(TARGET_LOCK_PATH, 3);
        let mut g = HostsGroup::new(vec![over(&h1)], false);
        failed_lock(&mut g, "").await;

        let unlock = g.unlock_taken(&hosts(&["h1"])).await;
        assert!(matches!(unlock["h1"], LockOutcome::Failed(_)), "{unlock:?}");
        assert_files(&h1, Some(""), None);

        let unlock = g.unlock_taken(&hosts(&["h1"])).await;
        assert_eq!(unlock["h1"], LockOutcome::Released);
        assert_files(&h1, None, None);
    }

    #[tokio::test]
    async fn an_unlock_removes_a_put_back_that_landed() {
        // Landed unnoticed, or on record as a file left.
        let (mut g, h1) = never_put_back(|h1| h1).await;
        let landed = own_line(&format!(":{OP_HOLD}"));
        plant(&h1, TARGET_LOCK_PATH, std::str::from_utf8(&landed).unwrap()).await;
        let (mut left, h2) =
            wiped_landing_unread(|h1| h1.with_nth_open_timeout(TARGET_LOCK_PATH, 3)).await;
        assert!(matches!(
            left.lock("", None).await["h1"],
            LockOutcome::Failed(_)
        ));

        for (g, host) in [(&mut g, h1), (&mut left, h2)] {
            assert_files(&host, Some(OP_HOLD), None);
            let unlock = g.unlock_taken(&hosts(&["h1"])).await;
            assert_eq!(unlock["h1"], LockOutcome::Released);
            assert_files(&host, None, None);
            let again = g.unlock_taken(&hosts(&["h1"])).await;
            assert!(matches!(again["h1"], LockOutcome::Skipped(_)), "{again:?}");
        }
    }

    #[tokio::test]
    async fn an_unlock_that_cannot_read_keeps_a_reservation_that_was_not_put_back() {
        // Opens: the first hold, two for the failed put-back, the unlock.
        let (mut g, _h1) = never_put_back(|h1| h1.with_nth_open_timeout(TARGET_LOCK_PATH, 4)).await;

        let unlock = g.unlock_taken(&hosts(&["h1"])).await;

        assert!(matches!(unlock["h1"], LockOutcome::Failed(_)), "{unlock:?}");
        assert!(tries_to_put_back(&mut g).await.0);
    }

    #[tokio::test]
    async fn an_unlock_that_fails_keeps_a_reservation_that_was_not_put_back() {
        let (mut g, h1) = never_put_back(|h1| h1).await;
        plant(&h1, TARGET_LOCK_PATH, CORRUPT_LINE).await;

        let unlock = g.unlock_taken(&hosts(&["h1"])).await;
        let LockOutcome::Failed(reason) = &unlock["h1"] else {
            panic!("{unlock:?}");
        };
        assert!(
            reason.contains("if no other mtui is claiming it, `unlock -t h1 --force` removes it"),
            "{reason}"
        );

        wipe(&h1, TARGET_LOCK_PATH).await;
        assert!(tries_to_put_back(&mut g).await.0);
    }

    #[tokio::test]
    async fn our_forced_unlock_gives_up_a_reservation_that_was_not_put_back() {
        let (mut g, h1) = never_put_back(|h1| h1).await;
        plant(&h1, TARGET_LOCK_PATH, ALICE_OP_LINE).await;

        let collected = std::sync::Mutex::new(BTreeMap::new());
        g.unlock_force(&hosts(&["h1"]), &collected).await;

        assert_eq!(collected.lock().unwrap()["h1"], LockOutcome::Released);
        assert_files(&h1, None, None);
        assert!(!tries_to_put_back(&mut g).await.0);
    }

    #[tokio::test]
    async fn our_forced_unlock_that_fails_keeps_a_reservation_that_was_not_put_back() {
        // Opens: the first hold, two for the failed put-back, the forced unlock.
        let (mut g, _h1) = never_put_back(|h1| h1.with_nth_open_timeout(TARGET_LOCK_PATH, 4)).await;

        let collected = std::sync::Mutex::new(BTreeMap::new());
        g.unlock_force(&hosts(&["h1"]), &collected).await;

        let outcome = collected.lock().unwrap()["h1"].clone();
        assert!(matches!(outcome, LockOutcome::Failed(_)), "{outcome:?}");
        assert!(tries_to_put_back(&mut g).await.0);
    }

    /// A put-back that landed unread is wiped again; the next one lands unread too.
    #[tokio::test]
    async fn a_reservation_put_back_at_the_second_try_is_kept_unread_or_not() {
        for update in [false, true] {
            // Opens: the first hold, `update_lock`'s look, after the create, the release.
            let release = 3 + usize::from(update);
            let (mut g, h1) =
                wiped_landing_unread(|h1| h1.with_nth_open_timeout(TARGET_LOCK_PATH, release))
                    .await;
            if update {
                g.update_lock(None).await.expect_err("unread");
            } else {
                let outcome = g.lock("", None).await;
                assert!(
                    matches!(outcome["h1"], LockOutcome::Failed(_)),
                    "{outcome:?}"
                );
            }
            assert_records(&g, "h1", None, None);
            assert_files(&h1, Some(OP_HOLD), None);
            wipe(&h1, TARGET_LOCK_PATH).await;

            if update {
                g.update_lock(None).await.expect("put back");
            } else {
                assert_eq!(g.lock("", None).await["h1"], LockOutcome::Acquired);
            }

            assert_files(&h1, Some(OP_HOLD), None);
            assert_records(&g, "h1", Some(OP_HOLD), None);
        }
    }

    #[tokio::test]
    async fn an_unlock_refused_by_a_siblings_hold_drops_only_our_record() {
        let conn = MockConnection::new("h1");
        let holders = OpLockHolders::default();
        let mut ours = HostsGroup::new(vec![over(&conn)], false);
        let mut sibling = HostsGroup::new(vec![over(&conn)], false);
        ours.set_op_lock_holders(holders.clone());
        sibling.set_op_lock_holders(holders);
        ours.lock(OP_HOLD, None).await;
        wipe(&conn, TARGET_LOCK_PATH).await;
        sibling.lock("theirs", None).await;

        let unlock = ours.unlock_taken(&hosts(&["h1"])).await;

        let LockOutcome::Contended(owner) = &unlock["h1"] else {
            panic!("{unlock:?}");
        };
        assert!(owner.sibling.is_some(), "{owner:?}");
        assert_files(&conn, Some("theirs"), None);
        assert_records(&ours, "h1", None, None);
        assert_records(&sibling, "h1", Some("theirs"), None);
        assert!(ours.get("h1").unwrap().sibling_operation_holder().is_some());
    }

    #[tokio::test]
    async fn a_reservation_given_up_while_another_owner_held_the_host_stays_gone() {
        let m1 = MockConnection::new("h1");
        let mut g = HostsGroup::new(vec![holding(&m1, "h1", Some(OP_HOLD), None).await], false);
        plant(&m1, TARGET_LOCK_PATH, ALICE_OP_LINE).await;

        let unlock = g.unlock_taken(&hosts(&["h1"])).await;

        let LockOutcome::Contended(owner) = &unlock["h1"] else {
            panic!("{unlock:?}");
        };
        assert_eq!(owner.by, "alice");
        assert_eq!(m1.file_contents(TARGET_LOCK_PATH), line(ALICE_OP_LINE));
        assert_records(&g, "h1", None, None);

        wipe(&m1, TARGET_LOCK_PATH).await;
        assert_eq!(g.lock("", None).await["h1"], LockOutcome::Acquired);
        g.unlock(None).await;
        assert_eq!(m1.file_contents(TARGET_LOCK_PATH), None);
    }

    #[tokio::test]
    async fn an_unlock_refused_over_an_invalid_file_keeps_the_reservation_on_record() {
        let m1 = MockConnection::new("h1").with_mtime(TARGET_LOCK_PATH, a_minute_ago());
        let mut g = HostsGroup::new(vec![holding(&m1, "h1", Some(OP_HOLD), None).await], false);
        plant(&m1, TARGET_LOCK_PATH, CORRUPT_LINE).await;

        let unlock = g.unlock_taken(&hosts(&["h1"])).await;

        assert!(matches!(unlock["h1"], LockOutcome::Failed(_)), "{unlock:?}");
        assert_records(&g, "h1", Some(OP_HOLD), None);
    }

    async fn reserved_unread(conn: &MockConnection) -> HostsGroup {
        let mut target = over(conn);
        target.lock("reserved").await.unwrap_err();
        assert!(!target.holds_operation_lock());
        HostsGroup::new(vec![target], false)
    }

    #[tokio::test]
    async fn a_new_reservation_that_landed_unread_is_the_sessions() {
        let h1 = landed_unread();
        let mut g = reserved_unread(&h1).await;
        assert_reservation_survives(&mut g, &h1, "reserved").await;
    }

    /// The failed call found the reservation, so it is not that call's to undo.
    #[tokio::test]
    async fn a_failed_lock_keeps_a_reservation_that_landed_unread() {
        let h1 = landed_unread().with_overwrite_error(TARGET_LOCK_PATH);
        let mut g = reserved_unread(&h1).await;

        assert_eq!(failed_lock(&mut g, "other").await, OVERWRITE_FAILED);

        assert_eq!(
            comment_at(&h1, TARGET_LOCK_PATH).as_deref(),
            Some("reserved")
        );
        assert!(g.get("h1").unwrap().holds_operation_lock());
    }

    /// The reservation is read after the call began, by the lock itself or by
    /// the undo of its failure, and is no more the call's to undo for that.
    #[tokio::test]
    async fn a_failed_lock_keeps_a_reservation_it_could_not_read_at_first() {
        let mut lost = Vec::new();
        for (unread, comment) in [(2..=2, "other"), (2..=4, "other"), (2..=4, "")] {
            let mut h1 = landed_unread().with_overwrite_error(TARGET_LOCK_PATH);
            for nth in unread.clone() {
                h1 = h1.with_nth_open_timeout(TARGET_LOCK_PATH, nth);
            }
            let mut g = reserved_unread(&h1).await;

            let reason = failed_lock(&mut g, comment).await;

            if comment_at(&h1, TARGET_LOCK_PATH).as_deref() != Some("reserved")
                || !g.leftovers().contains_key("h1")
                || reason != "sftp request timed out on h1: /var/lock/mtui.lock"
            {
                lost.push((unread, comment, h1.file_contents(TARGET_LOCK_PATH), reason));
            }
        }
        assert!(lost.is_empty(), "{lost:?}");
    }

    /// Read and found empty, so nothing but its removal is in the way.
    #[tokio::test]
    async fn lock_names_the_remedy_for_a_left_file_it_can_read_but_not_remove() {
        let h1 = left_empty_unread().failing_sftp_remove();
        let mut g = reserved_unread(&h1).await;

        let reason = failed_lock(&mut g, "").await;

        assert!(
            reason.contains("`unlock -t h1 --force` removes it"),
            "{reason}"
        );
        assert_eq!(h1.file_contents(TARGET_LOCK_PATH), Some(Vec::new()));

        // Cut off before its comment, it reads as this session's own plain lock.
        let h1 = landed_unread().failing_sftp_remove();
        let mut g = reserved_unread(&h1).await;
        let line = h1.file_contents(TARGET_LOCK_PATH).expect("landed");
        let line = String::from_utf8(line).unwrap();
        let cut = line.strip_suffix(":reserved").expect("the whole line");
        plant(&h1, TARGET_LOCK_PATH, cut).await;
        assert_eq!(g.lock("", None).await["h1"], LockOutcome::Acquired);
    }

    #[tokio::test]
    async fn a_claim_a_failed_retake_landed_is_released_by_the_close() {
        let (mut g, m1) = retaken_unread(POOL_LOCK_PATH, POOL_COMMENT).await;
        assert!(g.leftovers()["h1"].pool_claim.is_some());

        g.close(None).await;

        assert_eq!(m1.file_contents(POOL_LOCK_PATH), None);
        assert!(g.leftovers().is_empty());
    }

    /// Another session of this user has claimed the host for the same update.
    #[tokio::test]
    async fn the_close_after_a_failed_retake_keeps_the_claim_of_another_process() {
        let (mut g, m1) = retaken_unread(POOL_LOCK_PATH, POOL_COMMENT).await;
        let user = mtui_config::Config::default().session_user;
        let theirs = format!("1700000000:{user}:4000000000:{POOL_COMMENT}");
        plant(&m1, POOL_LOCK_PATH, &theirs).await;

        g.close(None).await;

        assert_eq!(m1.file_contents(POOL_LOCK_PATH), line(&theirs));
    }

    #[tokio::test]
    async fn a_target_inherits_what_another_left_of_either_lock() {
        for (path, kind) in [
            (TARGET_LOCK_PATH, LockKind::Op),
            (POOL_LOCK_PATH, LockKind::Pool),
        ] {
            let conn = echo("h1")
                .with_exclusive_write_unanswered(path)
                .with_open_error_after_create(path);
            let mut earlier = over(&conn);
            earlier.set_rrid(POOL_RRID);
            let _ = earlier.lock("").await;
            let _ = earlier.pool_claim(POOL_COMMENT).await;
            assert!(earlier.may_have_left_file(kind), "{kind:?}");
            let mut next = over(&conn);

            next.inherit_unwritten(&mut earlier);

            assert!(next.may_have_left_file(kind), "{kind:?}");
            assert!(!earlier.may_have_left_file(kind), "{kind:?}");
        }
    }

    /// [`HostsGroup::unlock_held`] to its end, without the reservations it kept.
    async fn unlock_held(g: &mut HostsGroup) -> BTreeMap<String, LockOutcome> {
        let collected = std::sync::Mutex::new(BTreeMap::new());
        g.unlock_held(&collected).await;
        collected
            .into_inner()
            .unwrap()
            .into_iter()
            .map(|(host, outcome)| (host, outcome.expect("the release ended")))
            .filter(|(_, outcome)| !matches!(outcome, LockOutcome::Skipped(_)))
            .collect()
    }

    fn reads(conn: &MockConnection) -> usize {
        let read = crate::connection::MockSftpOp::Open(TARGET_LOCK_PATH.into());
        conn.sftp_ops().iter().filter(|op| **op == read).count()
    }

    /// The release that ends an operation, or with `held` the one after an
    /// aborted one.
    async fn release(g: &mut HostsGroup, held: bool) -> Option<LockOutcome> {
        let mut outcomes = if held {
            unlock_held(g).await
        } else {
            g.unlock(None).await
        };
        outcomes.remove("h1")
    }

    #[tokio::test]
    async fn a_release_keeps_a_reservation_known_only_as_a_file_left() {
        for held in [false, true] {
            let (mut g, m1) = retaken_unread(TARGET_LOCK_PATH, OP_HOLD).await;
            let (read_before, removed_before) = (reads(&m1), removes(&m1));

            let outcome = release(&mut g, held).await;

            let kept = LockOutcome::Skipped("reservation kept".to_owned());
            assert_eq!(outcome, (!held).then_some(kept), "{held}");
            assert_eq!(comment_at(&m1, TARGET_LOCK_PATH).as_deref(), Some(OP_HOLD));
            assert_eq!(removes(&m1), removed_before, "{held}");
            assert_eq!(reads(&m1), read_before + 1, "{held}");
            assert_records(&g, "h1", Some(OP_HOLD), None);

            // Now a reservation like any other: not read again, and `unlock`'s.
            assert_eq!(release(&mut g, true).await, None);
            assert_eq!(reads(&m1), read_before + 1, "{held}");
            let unlock = g.unlock_taken(&hosts(&["h1"])).await;
            assert_eq!(unlock["h1"], LockOutcome::Released);
        }
    }

    /// The release's first read fails and a second one would work.
    #[tokio::test]
    async fn a_release_that_cannot_read_a_left_file_removes_nothing_and_names_the_host() {
        for held in [false, true] {
            let h1 = landed_unread().with_nth_open_timeout(TARGET_LOCK_PATH, 2);
            let mut g = reserved_unread(&h1).await;

            let outcome = release(&mut g, held).await;

            assert!(
                matches!(&outcome, Some(LockOutcome::Failed(r)) if r.contains("timed out on h1")),
                "{held}: {outcome:?}"
            );
            assert_eq!(
                comment_at(&h1, TARGET_LOCK_PATH).as_deref(),
                Some("reserved")
            );

            // Still on record, so the next release tells what it is.
            release(&mut g, held).await;
            assert_records(&g, "h1", Some("reserved"), None);
        }
    }

    /// Whatever comment the failed call had, there is no reservation to keep.
    #[tokio::test]
    async fn a_release_removes_a_left_file_that_is_no_reservation() {
        for held in [false, true] {
            for (h1, comment, costs) in [
                (landed_unread(), "", 2),
                (left_empty_unread(), "", 1),
                (left_empty_unread(), "reserved", 1),
            ] {
                let mut target = over(&h1);
                target.lock(comment).await.unwrap_err();
                let mut g = HostsGroup::new(vec![target], false);
                assert!(h1.file_contents(TARGET_LOCK_PATH).is_some());
                let before = reads(&h1);

                let outcome = release(&mut g, held).await;

                assert_eq!(outcome, Some(LockOutcome::Released), "{held} {comment:?}");
                assert_eq!(reads(&h1), before + costs, "{held} {comment:?}");
                assert_eq!(h1.file_contents(TARGET_LOCK_PATH), None);
                assert!(g.leftovers().is_empty());
            }
        }
    }

    fn left_empty_unread() -> MockConnection {
        echo("h1")
            .with_exclusive_write_left_empty(TARGET_LOCK_PATH)
            .with_open_error_after_create(TARGET_LOCK_PATH)
            .with_mtime(TARGET_LOCK_PATH, 1)
    }

    #[tokio::test]
    async fn a_release_names_the_owner_who_took_the_place_of_a_left_file() {
        const ALICE: &[u8] = b"1700000000:alice:4242:busy";
        for held in [false, true] {
            let h1 = landed_unread();
            let mut g = reserved_unread(&h1).await;
            plant(&h1, TARGET_LOCK_PATH, std::str::from_utf8(ALICE).unwrap()).await;

            let outcome = release(&mut g, held).await;

            assert!(
                matches!(&outcome, Some(LockOutcome::Contended(o)) if o.by == "alice"),
                "{held}: {outcome:?}"
            );
            assert_eq!(h1.file_contents(TARGET_LOCK_PATH).as_deref(), Some(ALICE));
        }
    }

    #[tokio::test]
    async fn a_forced_unlock_removes_a_reservation_known_only_as_a_file_left() {
        let (mut g, m1) = retaken_unread(TARGET_LOCK_PATH, OP_HOLD).await;
        let collected = std::sync::Mutex::new(BTreeMap::new());
        let before = reads(&m1);

        g.unlock_force(&hosts(&["h1"]), &collected).await;

        // Not settled first: a file still empty would hold the release up.
        assert_eq!(reads(&m1), before + 1);
        assert_eq!(collected.into_inner().unwrap()["h1"], LockOutcome::Released);
        assert_eq!(m1.file_contents(TARGET_LOCK_PATH), None);
    }

    /// What an aborted operation's own release does with its half-made lock.
    #[tokio::test]
    async fn the_release_of_held_locks_covers_a_file_that_was_not_written() {
        let h1 = landed_unread();
        let mut target = over(&h1);
        target.lock("").await.unwrap_err();
        let mut g = HostsGroup::new(vec![target, over(&echo("h2"))], false);

        let released = unlock_held(&mut g).await;

        assert_eq!(
            released,
            BTreeMap::from([("h1".to_owned(), LockOutcome::Released)])
        );
        assert_eq!(h1.file_contents(TARGET_LOCK_PATH), None);
    }

    /// A corrupt pool line is unproven too; the operation lock taken before it is
    /// already restored and stays so.
    #[tokio::test]
    async fn an_unproven_pool_loss_leaves_its_line_and_keeps_the_restored_operation_lock() {
        let m1 = rebooted_mock("h1").with_mtime(POOL_LOCK_PATH, a_minute_ago());
        let mut g = HostsGroup::new(
            vec![holding(&m1, "h1", Some(OP_HOLD), Some(POOL_COMMENT)).await],
            false,
        );
        wipe(&m1, TARGET_LOCK_PATH).await;
        wipe(&m1, POOL_LOCK_PATH).await;
        plant(&m1, POOL_LOCK_PATH, CORRUPT_LINE).await;

        let report = reboot_named(&mut g, &["h1"]).await;

        assert!(
            report.outcomes["h1"].is_ok(),
            "a lost hold is not a failure"
        );
        assert_eq!(
            lost(&report),
            [("h1", LostHoldKind::PoolClaim, LostHoldProof::Unproven)]
        );
        assert!(
            report.lost_holds[0].reason.contains("invalid"),
            "{}",
            report.lost_holds[0].reason
        );
        assert_eq!(
            m1.file_contents(POOL_LOCK_PATH),
            line(CORRUPT_LINE),
            "a corrupt line is never overwritten"
        );
        assert_eq!(comment_at(&m1, TARGET_LOCK_PATH).as_deref(), Some(OP_HOLD));
        assert_records(&g, "h1", Some(OP_HOLD), Some(POOL_COMMENT));
    }

    /// Both re-takes fail without proof, one on a corrupt operation line, too
    /// young to reap, and one on a stale foreign claim whose reap fails: both are
    /// reported in order, both records stay, and neither line is overwritten.
    #[tokio::test]
    async fn two_unproven_losses_keep_both_records_and_both_lines() {
        let m1 = rebooted_mock("h1")
            .with_mtime(TARGET_LOCK_PATH, a_minute_ago())
            .failing_sftp_remove();
        let mut g = HostsGroup::new(
            vec![holding(&m1, "h1", Some(OP_HOLD), Some(POOL_COMMENT)).await],
            false,
        );
        let stale = "0:carol:4242:mtui pool SUSE:Maintenance:9:9 [carol]";
        plant(&m1, TARGET_LOCK_PATH, CORRUPT_LINE).await;
        plant(&m1, POOL_LOCK_PATH, stale).await;

        let report = reboot_named(&mut g, &["h1"]).await;

        assert!(
            report.outcomes["h1"].is_ok(),
            "a lost hold is not a failure"
        );
        assert_eq!(
            lost(&report),
            [
                ("h1", LostHoldKind::OperationLock, LostHoldProof::Unproven),
                ("h1", LostHoldKind::PoolClaim, LostHoldProof::Unproven),
            ]
        );
        assert!(
            report.lost_holds[0].reason.contains("invalid"),
            "the operation side refuses the corrupt line: {}",
            report.lost_holds[0].reason
        );
        assert!(
            report.lost_holds[1].reason.contains("sftp error on h1"),
            "the pool side fails removing the stale claim: {}",
            report.lost_holds[1].reason
        );
        assert_eq!(m1.file_contents(TARGET_LOCK_PATH), line(CORRUPT_LINE));
        assert_eq!(m1.file_contents(POOL_LOCK_PATH), line(stale));
        assert_records(&g, "h1", Some(OP_HOLD), Some(POOL_COMMENT));
    }

    /// A host that never reconnects is not recovered, whatever it held, and its
    /// neighbour in the same fan-out still is.
    #[tokio::test]
    async fn a_host_that_never_reconnects_keeps_its_holds_untouched_beside_a_recovered_one() {
        let (m1, m2) = (rebooted_mock("h1").failing_reconnect(), rebooted_mock("h2"));
        let mut g = HostsGroup::new(
            vec![
                holding(&m1, "h1", Some(OP_HOLD), Some(POOL_COMMENT)).await,
                holding(&m2, "h2", Some(OP_HOLD), Some(POOL_COMMENT)).await,
            ],
            false,
        );
        for conn in [&m1, &m2] {
            wipe(conn, TARGET_LOCK_PATH).await;
            wipe(conn, POOL_LOCK_PATH).await;
        }
        let before = m1.sftp_ops();

        let report = reboot_named(&mut g, &["h1", "h2"]).await;

        assert!(matches!(
            report.outcomes["h1"],
            Err(HostError::ReconnectFailed { .. })
        ));
        assert!(report.outcomes["h2"].is_ok());
        assert!(
            report.lost_holds.is_empty(),
            "nothing was attempted on h1: {:?}",
            report.lost_holds
        );
        assert_files(&m1, None, None);
        assert_eq!(m1.sftp_ops(), before, "no SFTP operation on the lost host");
        assert_records(&g, "h1", Some(OP_HOLD), Some(POOL_COMMENT));
        assert_files(&m2, Some(OP_HOLD), Some(POOL_COMMENT));
        assert_records(&g, "h2", Some(OP_HOLD), Some(POOL_COMMENT));
    }

    #[tokio::test]
    async fn a_transactional_host_that_never_reconnects_keeps_its_holds_untouched() {
        let m1 = rebooted_mock("h1").failing_reconnect();
        let mut g = HostsGroup::new(
            vec![holding(&m1, "h1", Some(OP_HOLD), Some(POOL_COMMENT)).await],
            false,
        );
        wipe(&m1, TARGET_LOCK_PATH).await;
        wipe(&m1, POOL_LOCK_PATH).await;
        let before = m1.sftp_ops();

        let report = g.reboot_transactional(&reboot_map(&["h1"])).await;

        let failures = report.failures();
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert_eq!(failures[0].cause, RebootFailureCause::Unreachable);
        assert!(report.lost_holds.is_empty(), "{:?}", report.lost_holds);
        assert_files(&m1, None, None);
        assert_eq!(m1.sftp_ops(), before, "no SFTP operation on the lost host");
        assert_records(&g, "h1", Some(OP_HOLD), Some(POOL_COMMENT));
    }

    /// Losing a hold and failing the reboot are separate verdicts. Over four hosts:
    /// lost-and-rebooted (h1), unreachable (h2), reboot that never happened whose
    /// hold was also taken (h3), and clean (h4).
    #[tokio::test]
    async fn a_lost_hold_and_a_failed_reboot_are_reported_apart() {
        let m1 = rebooted_mock("h1");
        let m2 = rebooted_mock("h2").failing_reconnect();
        let m3 = reboot_mock("h3", "id-3");
        let m4 = rebooted_mock("h4");
        let mut g = HostsGroup::new(
            vec![
                holding(&m1, "h1", Some(OP_HOLD), None).await,
                holding(&m2, "h2", Some(OP_HOLD), None).await,
                holding(&m3, "h3", Some(OP_HOLD), None).await,
                holding(&m4, "h4", Some(OP_HOLD), None).await,
            ],
            false,
        );
        for conn in [&m1, &m2, &m3, &m4] {
            wipe(conn, TARGET_LOCK_PATH).await;
        }
        plant(&m1, TARGET_LOCK_PATH, ALICE_OP_LINE).await;
        plant(&m3, TARGET_LOCK_PATH, ALICE_OP_LINE).await;

        let report = reboot_named(&mut g, &["h1", "h2", "h3", "h4"]).await;

        let failed: Vec<_> = report
            .failures()
            .into_iter()
            .map(|f| (f.host, f.cause))
            .collect();
        assert_eq!(
            failed,
            [
                ("h2".to_owned(), RebootFailureCause::Unreachable),
                ("h3".to_owned(), RebootFailureCause::NotRebooted),
            ]
        );
        assert_eq!(
            lost(&report),
            [
                ("h1", LostHoldKind::OperationLock, LostHoldProof::Proven),
                ("h3", LostHoldKind::OperationLock, LostHoldProof::Proven),
            ]
        );
        for conn in [&m1, &m3] {
            assert_eq!(conn.file_contents(TARGET_LOCK_PATH), line(ALICE_OP_LINE));
        }
        assert_files(&m2, None, None);
        assert_files(&m4, Some(OP_HOLD), None);
        assert_records(&g, "h1", None, None);
        assert_records(&g, "h2", Some(OP_HOLD), None);
        assert_records(&g, "h3", None, None);
        assert_records(&g, "h4", Some(OP_HOLD), None);
    }

    /// Foreign claims taken while hosts were down, each host a different mix,
    /// recovered in one concurrent fan-out: every foreign line survives untouched
    /// and every other hold is restored.
    #[tokio::test]
    async fn one_fan_out_preserves_each_hosts_different_foreign_claims() {
        let carol = carol_pool_line();
        let mix = [
            ("h1", true, false),
            ("h2", false, true),
            ("h3", true, true),
            ("h4", false, false),
        ];
        let conns: Vec<MockConnection> = mix.iter().map(|(h, ..)| rebooted_mock(h)).collect();
        let mut targets = Vec::new();
        for (conn, (host, foreign_op, foreign_pool)) in conns.iter().zip(mix) {
            targets.push(holding(conn, host, Some(OP_HOLD), Some(POOL_COMMENT)).await);
            wipe(conn, TARGET_LOCK_PATH).await;
            wipe(conn, POOL_LOCK_PATH).await;
            if foreign_op {
                plant(conn, TARGET_LOCK_PATH, ALICE_OP_LINE).await;
            }
            if foreign_pool {
                plant(conn, POOL_LOCK_PATH, &carol).await;
            }
        }
        let mut g = HostsGroup::new(targets, false);

        let report = reboot_named(&mut g, &["h1", "h2", "h3", "h4"]).await;

        assert!(report.outcomes.values().all(Result::is_ok));
        assert_eq!(
            lost(&report),
            [
                ("h1", LostHoldKind::OperationLock, LostHoldProof::Proven),
                ("h2", LostHoldKind::PoolClaim, LostHoldProof::Proven),
                ("h3", LostHoldKind::OperationLock, LostHoldProof::Proven),
                ("h3", LostHoldKind::PoolClaim, LostHoldProof::Proven),
            ]
        );
        for (conn, (host, foreign_op, foreign_pool)) in conns.iter().zip(mix) {
            if foreign_op {
                assert_eq!(conn.file_contents(TARGET_LOCK_PATH), line(ALICE_OP_LINE));
            } else {
                assert_eq!(comment_at(conn, TARGET_LOCK_PATH).as_deref(), Some(OP_HOLD));
            }
            if foreign_pool {
                assert_eq!(conn.file_contents(POOL_LOCK_PATH), line(&carol));
            } else {
                assert_eq!(
                    comment_at(conn, POOL_LOCK_PATH).as_deref(),
                    Some(POOL_COMMENT)
                );
            }
            assert_records(
                &g,
                host,
                (!foreign_op).then_some(OP_HOLD),
                (!foreign_pool).then_some(POOL_COMMENT),
            );
        }
    }

    /// A host outside the selection is not rebooted, relocked or recovered, even
    /// though it holds both locks and a relock comment is given; the relock still
    /// reaches the selected host that held nothing.
    #[tokio::test]
    async fn reboot_selected_leaves_a_non_selected_host_and_its_holds_untouched() {
        let [m1, m2, m3, m4] = ["h1", "h2", "h3", "h4"].map(rebooted_mock);
        let mut g = HostsGroup::new(
            vec![
                holding(&m1, "h1", Some(OP_HOLD), Some(POOL_COMMENT)).await,
                holding(&m2, "h2", Some(OP_HOLD), Some(POOL_COMMENT)).await,
                holding(&m3, "h3", None, None).await,
                holding(&m4, "h4", None, None).await,
            ],
            false,
        );
        wipe(&m1, TARGET_LOCK_PATH).await;
        wipe(&m1, POOL_LOCK_PATH).await;
        let seen = |c: &MockConnection| {
            (
                c.sftp_ops(),
                c.commands(),
                c.file_contents(TARGET_LOCK_PATH),
                c.file_contents(POOL_LOCK_PATH),
            )
        };
        let (before2, before3) = (seen(&m2), seen(&m3));

        let report = g
            .reboot_selected("systemctl reboot", "PI testing", &hosts(&["h1", "h4"]))
            .await;

        assert_eq!(
            report
                .outcomes
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["h1", "h4"]
        );
        assert!(report.lost_holds.is_empty(), "{:?}", report.lost_holds);
        assert_files(&m1, Some(OP_HOLD), Some(POOL_COMMENT));
        assert_files(&m4, Some("PI testing"), None);
        assert_eq!(seen(&m2), before2, "h2 was not selected");
        assert_records(&g, "h2", Some(OP_HOLD), Some(POOL_COMMENT));
        assert_eq!(seen(&m3), before3, "h3 was not selected");
        assert_eq!(m2.reconnect_count() + m3.reconnect_count(), 0);
    }

    /// The transactional selection skips a disabled host in every phase, the hold
    /// recovery included, and a host outside the reboot map is left alone too.
    #[tokio::test]
    async fn a_transactional_reboot_leaves_a_disabled_and_an_unlisted_hosts_holds_untouched() {
        let [m1, m2, m3] = ["h1", "h2", "h3"].map(rebooted_mock);
        let mut disabled = holding(&m2, "h2", Some(OP_HOLD), Some(POOL_COMMENT)).await;
        disabled.set_state(TargetState::Disabled);
        let mut g = HostsGroup::new(
            vec![
                holding(&m1, "h1", Some(OP_HOLD), Some(POOL_COMMENT)).await,
                disabled,
                holding(&m3, "h3", Some(OP_HOLD), Some(POOL_COMMENT)).await,
            ],
            false,
        );
        wipe(&m1, TARGET_LOCK_PATH).await;
        wipe(&m1, POOL_LOCK_PATH).await;
        let seen = |c: &MockConnection| {
            (
                c.sftp_ops(),
                c.commands(),
                c.file_contents(TARGET_LOCK_PATH),
                c.file_contents(POOL_LOCK_PATH),
            )
        };
        let (before2, before3) = (seen(&m2), seen(&m3));

        let report = g.reboot_transactional(&reboot_map(&["h1", "h2"])).await;

        assert_eq!(
            report
                .outcomes
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["h1"]
        );
        assert!(report.failures().is_empty(), "{:?}", report.failures());
        assert!(report.lost_holds.is_empty(), "{:?}", report.lost_holds);
        assert_files(&m1, Some(OP_HOLD), Some(POOL_COMMENT));
        assert_eq!(seen(&m2), before2, "h2 is disabled");
        assert_eq!(seen(&m3), before3, "h3 is not in the reboot map");
        assert_records(&g, "h2", Some(OP_HOLD), Some(POOL_COMMENT));
        assert_records(&g, "h3", Some(OP_HOLD), Some(POOL_COMMENT));
        assert_eq!(m2.reconnect_count() + m3.reconnect_count(), 0);
    }

    // --- update_lock / lock / unlock fan-out --------------------------------

    #[tokio::test]
    async fn update_lock_locks_all_free_hosts() {
        let mut g = HostsGroup::new(vec![enabled("h1"), enabled("h2")], false);
        g.update_lock(None).await.expect("all free -> ok");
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

        let err = g
            .update_lock(None)
            .await
            .expect_err("foreign lock -> abort");
        assert!(matches!(err, HostError::HostsLocked { .. }));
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

        let err = g
            .update_lock(None)
            .await
            .expect_err("invalid lock -> abort");

        assert!(matches!(err, HostError::HostsLocked { .. }), "{err:?}");
        let msg = err.to_string();
        assert!(
            msg.contains("h2") && msg.contains("invalid (empty or unparseable)"),
            "{msg}"
        );
        assert!(!msg.contains("held by"), "{msg}");
        assert_eq!(h2_handle.file_contents(TARGET_LOCK_PATH).unwrap(), b"");
        assert!(!g.get_mut("h1").unwrap().is_locked().await.unwrap());
    }

    /// `unlock -t` takes the name a host was added by, port included.
    #[tokio::test]
    async fn the_forced_unlock_of_an_invalid_lock_file_names_the_host_as_t_takes_it() {
        let name = "h1:2222";
        for (path, flags) in [
            (TARGET_LOCK_PATH, "--force"),
            (POOL_LOCK_PATH, "--pool --force"),
        ] {
            let conn = MockConnection::new("h1").with_file(path, Vec::new());
            let h1 = Target::with_connection(name, TargetState::Enabled, Box::new(conn));
            let mut g = HostsGroup::new(vec![h1], false);

            let outcome = if path == POOL_LOCK_PATH {
                let collected = std::sync::Mutex::new(BTreeMap::new());
                g.pool_unlock_collecting(false, &hosts(&[name]), &collected)
                    .await;
                collected.into_inner().unwrap().remove(name)
            } else {
                g.unlock(None).await.remove(name)
            };

            let Some(LockOutcome::Failed(reason)) = outcome else {
                panic!("expected Failed, got {outcome:?}");
            };
            assert!(
                reason.contains(&format!("`unlock -t {name} {flags}` removes it")),
                "{reason}"
            );
        }
    }

    #[tokio::test]
    async fn the_retry_for_a_claim_file_of_our_own_names_the_host_as_t_takes_it() {
        let conn = MockConnection::new("h1")
            .with_exclusive_write_left_empty(POOL_LOCK_PATH)
            .failing_sftp_remove();
        let mut h1 = Target::with_connection("h1:2222", TargetState::Enabled, Box::new(conn));

        let err = h1.pool_claim("mtui pool").await.unwrap_err().to_string();

        assert!(
            err.contains("attached, `unlock -t h1:2222 --pool`; "),
            "{err}"
        );
    }

    #[tokio::test]
    async fn lock_and_unlock_report_an_invalid_lock_file_as_failed_not_contended() {
        let (h1, handle) = invalid_lock_host("h1");
        let mut g = HostsGroup::new(vec![h1], false);

        let locked = g.lock("", None).await;
        let LockOutcome::Failed(reason) = &locked["h1"] else {
            panic!("expected Failed, got {:?}", locked["h1"]);
        };
        assert!(
            reason.contains("invalid (empty or unparseable)"),
            "{reason}"
        );
        let unlocked = g.unlock(None).await;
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
            .update_lock(None)
            .await
            .expect_err("non-contention lock failure -> abort");
        assert!(matches!(err, HostError::HostsLocked { .. }));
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
            .update_lock(None)
            .await
            .expect_err("two hosts cannot be locked");

        let HostError::HostsLocked {
            refused: refusals, ..
        } = err
        else {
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
    async fn update_lock_names_a_hostile_owner_as_one_clean_bounded_line() {
        use crate::target::test_support::capture_events;
        use mtui_types::fixtures::{hostile_inline, hostile_inline_shown};
        let line = format!("1700000000:{}:4242", hostile_inline(80));
        let conn = MockConnection::new("h1").with_file(TARGET_LOCK_PATH, line.into_bytes());
        let mut g = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(conn),
            )],
            false,
        );
        let mut refused = String::new();
        let events = capture_events(async {
            refused = g.update_lock(None).await.unwrap_err().to_string();
        })
        .await;
        let user = hostile_inline_shown(80);
        assert_eq!(
            refused,
            format!("Hosts locked: h1: held by {user} since Tuesday, 14.11.2023 22:13 UTC")
        );
        let logged: Vec<&str> = events.lines().filter(|l| l.contains("host=h1")).collect();
        assert_eq!(
            logged,
            [format!(
                " message=host is locked; skipping host=h1 since=Tuesday, 14.11.2023 22:13 \
                 UTC by={user}"
            )]
        );
    }

    #[tokio::test]
    async fn update_lock_names_a_foreign_owner_from_a_single_lock_read() {
        let foreign = MockConnection::new("h1")
            .with_default(CommandLog::new("", "ok", "", 0, 0))
            .with_file(TARGET_LOCK_PATH, b"1700000000:alice:4242:busy".to_vec());
        let handle = foreign.clone();
        let mut g = HostsGroup::new(
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(foreign),
            )],
            false,
        );

        g.update_lock(None).await.expect_err("foreign lock aborts");

        let reads = handle
            .sftp_ops()
            .into_iter()
            .filter(|op| matches!(op, crate::connection::MockSftpOp::Open(p) if p == std::path::Path::new(TARGET_LOCK_PATH)))
            .count();
        assert_eq!(reads, 1);
    }

    #[tokio::test]
    async fn update_lock_failure_still_renders_as_one_hosts_locked_line() {
        let mut g = two_unlockable_hosts();

        let err = g
            .update_lock(None)
            .await
            .expect_err("two hosts cannot be locked");

        assert_eq!(
            err.to_string(),
            "Hosts locked: h1: held by alice since Tuesday, 14.11.2023 22:13 UTC; \
             h2: sftp error on h2: scripted exclusive-create failure: /var/lock/mtui.lock"
        );
    }

    const ALICE_ON_H2: &str = "Hosts locked: h2: held by alice since Tuesday, 14.11.2023 22:13 UTC";

    fn over(conn: &MockConnection) -> Target {
        let name = crate::Connection::hostname(conn).to_owned();
        Target::with_connection(name, TargetState::Enabled, Box::new(conn.clone()))
    }

    fn held_by_alice(name: &str) -> MockConnection {
        echo(name).with_file(TARGET_LOCK_PATH, b"1700000000:alice:4242:busy".to_vec())
    }

    /// A lock line this process wrote, as a target that never took it reads it.
    fn own_line(comment: &str) -> Vec<u8> {
        format!(
            "1700000000:{}:{}{comment}",
            mtui_config::Config::default().session_user,
            std::process::id()
        )
        .into_bytes()
    }

    async fn refused_update_lock(g: &mut HostsGroup) -> String {
        g.update_lock(None)
            .await
            .expect_err("a refused host aborts")
            .to_string()
    }

    #[tokio::test]
    async fn update_lock_names_each_host_its_rollback_did_not_release() {
        let mut g = HostsGroup::new(
            vec![
                over(&echo("h1").failing_sftp_remove()),
                over(&held_by_alice("h2")),
                over(&echo("h3").failing_sftp_remove()),
                enabled("h4"),
            ],
            false,
        );

        assert_eq!(
            refused_update_lock(&mut g).await,
            format!(
                "{ALICE_ON_H2}; the operation lock did not release on h1: sftp error on h1: \
                 scripted sftp_remove failure; h3: sftp error on h3: scripted sftp_remove failure (check \
                 with `list_locks` and retry `unlock -t <host>` once the host is reachable)"
            )
        );
    }

    /// The link drops after the lock was taken, so not even its state is read.
    #[tokio::test]
    async fn update_lock_names_a_taken_lock_its_rollback_could_not_read() {
        let h1 = echo("h1").with_link_lost_on_open(TARGET_LOCK_PATH, 2);
        let mut g = HostsGroup::new(vec![over(&h1), over(&held_by_alice("h2"))], false);

        let msg = refused_update_lock(&mut g).await;

        assert!(
            msg.starts_with(&format!(
                "{ALICE_ON_H2}; the operation lock did not release on h1: "
            )),
            "{msg}"
        );
        assert!(h1.file_contents(TARGET_LOCK_PATH).is_some());
    }

    /// An earlier plain `lock` is on record when the acquire fails mid-way.
    #[tokio::test]
    async fn update_lock_names_an_earlier_lock_when_its_acquire_lost_the_link() {
        let h1 = echo("h1").with_link_lost_on_open(TARGET_LOCK_PATH, 2);
        let mut g = HostsGroup::new(vec![over(&h1)], false);
        g.lock("", None).await;

        let msg = refused_update_lock(&mut g).await;

        assert!(
            msg.contains("; the operation lock did not release on h1: "),
            "{msg}"
        );
    }

    /// Wire ownership alone calls the line ours, so a release would remove it.
    #[tokio::test]
    async fn update_lock_keeps_a_refused_reservation_of_this_process() {
        let h1 = echo("h1").with_file(TARGET_LOCK_PATH, own_line(":reserved"));
        let mut g = HostsGroup::new(vec![over(&h1)], false);

        let msg = refused_update_lock(&mut g).await;

        assert!(msg.starts_with("Hosts locked: h1: "), "{msg}");
        assert!(!msg.contains("did not release"), "{msg}");
        assert_eq!(
            h1.file_contents(TARGET_LOCK_PATH),
            Some(own_line(":reserved"))
        );
    }

    #[tokio::test]
    async fn update_lock_rollback_keeps_and_does_not_name_an_own_reservation() {
        let h1 = echo("h1").failing_sftp_remove();
        let mut g = HostsGroup::new(vec![over(&h1), over(&held_by_alice("h2"))], false);
        let names: BTreeSet<String> = ["h1".to_owned()].into();
        g.lock("reserved", Some(&names)).await;
        let line = h1.file_contents(TARGET_LOCK_PATH);

        assert_eq!(refused_update_lock(&mut g).await, ALICE_ON_H2);

        assert!(line.is_some());
        assert_eq!(h1.file_contents(TARGET_LOCK_PATH), line);
        assert_eq!(
            g.get("h1").unwrap().held_comment(LockKind::Op).as_deref(),
            Some("reserved")
        );
    }

    /// Hosts the lock was refused on hold no line of this call, even where an
    /// earlier plain `lock` is on record and nothing can be read or removed.
    #[tokio::test]
    async fn update_lock_does_not_name_a_refused_host_as_unreleased() {
        let h1 = echo("h1").failing_sftp_remove();
        let h2 = held_by_alice("h2").failing_sftp_remove();
        let h3 = echo("h3")
            .with_link_lost_on_open(TARGET_LOCK_PATH, 1)
            .failing_sftp_remove();
        let mut g = HostsGroup::new(vec![over(&h1), over(&h2), over(&h3)], false);
        let names: BTreeSet<String> = ["h1".to_owned(), "h3".to_owned()].into();
        g.lock("", Some(&names)).await;
        assert!(g.get("h3").unwrap().holds_operation_lock());
        let _ = h1
            .clone()
            .with_file(TARGET_LOCK_PATH, Vec::new())
            .with_mtime(TARGET_LOCK_PATH, 1);

        let msg = refused_update_lock(&mut g).await;

        assert!(
            msg.contains("h1: h1: lock file")
                && msg.contains("h2: held by alice")
                && msg.contains("h3: lock state unreadable"),
            "{msg}"
        );
        assert!(!msg.contains("did not release"), "{msg}");
    }

    /// The create failed for the client but landed on the host.
    #[tokio::test]
    async fn update_lock_releases_a_line_left_by_a_create_that_failed() {
        let h1 = echo("h1")
            .with_file(TARGET_LOCK_PATH, own_line(""))
            .with_exclusive_write_error(TARGET_LOCK_PATH);
        let mut g = HostsGroup::new(vec![over(&h1)], false);

        let msg = refused_update_lock(&mut g).await;

        assert!(!msg.contains("did not release"), "{msg}");
        assert!(h1.file_contents(TARGET_LOCK_PATH).is_none());
    }

    #[tokio::test]
    async fn update_lock_names_a_line_left_by_a_failed_create_it_could_not_remove() {
        let h1 = echo("h1")
            .with_file(TARGET_LOCK_PATH, own_line(""))
            .with_exclusive_write_error(TARGET_LOCK_PATH)
            .failing_sftp_remove();
        let mut g = HostsGroup::new(vec![over(&h1)], false);

        let msg = refused_update_lock(&mut g).await;

        assert!(
            msg.contains("; the operation lock did not release on h1: "),
            "{msg}"
        );
        // The remedy it names, a plain `unlock`, must reach the line.
        let names: BTreeSet<String> = ["h1".to_owned()].into();
        let retried = g.unlock_taken(&names).await;
        assert!(
            matches!(&retried["h1"], LockOutcome::Failed(r) if r.contains("sftp_remove")),
            "{retried:?}"
        );
    }

    #[tokio::test]
    async fn update_lock_removes_an_empty_lock_file_left_by_its_own_create() {
        let h1 = echo("h1")
            .with_exclusive_write_left_empty(TARGET_LOCK_PATH)
            .with_mtime(TARGET_LOCK_PATH, 1);
        let mut g = HostsGroup::new(vec![over(&h1)], false);

        let msg = refused_update_lock(&mut g).await;

        assert_eq!(h1.file_contents(TARGET_LOCK_PATH), None);
        assert_eq!(
            msg,
            "Hosts locked: h1: sftp error on h1: writing /var/lock/mtui.lock failed: \
             scripted write failure"
        );
    }

    #[tokio::test]
    async fn update_lock_names_an_empty_lock_file_of_its_own_it_could_not_remove() {
        let h1 = echo("h1")
            .with_exclusive_write_left_empty(TARGET_LOCK_PATH)
            .with_mtime(TARGET_LOCK_PATH, 1)
            .failing_sftp_remove();
        let mut g = HostsGroup::new(vec![over(&h1)], false);

        let msg = refused_update_lock(&mut g).await;

        assert_eq!(h1.file_contents(TARGET_LOCK_PATH), Some(Vec::new()));
        assert!(
            msg.starts_with(
                "Hosts locked: h1: sftp error on h1: writing /var/lock/mtui.lock failed: \
                 scripted write failure; the file may still be there ("
            ),
            "{msg}"
        );
        assert_eq!(msg.matches("unlock").count(), 1, "one remedy: {msg}");
        assert!(msg.contains("`unlock -t h1 --force` removes it"), "{msg}");
    }

    /// This call only writes unmarked lines, so a marked one is a sibling's.
    #[tokio::test]
    async fn update_lock_keeps_a_reservation_found_after_a_failed_create() {
        let h1 = echo("h1")
            .with_file(TARGET_LOCK_PATH, own_line(":reserved"))
            .with_exclusive_write_error(TARGET_LOCK_PATH);
        let mut g = HostsGroup::new(vec![over(&h1)], false);

        let msg = refused_update_lock(&mut g).await;

        assert_eq!(
            h1.file_contents(TARGET_LOCK_PATH),
            Some(own_line(":reserved"))
        );
        assert!(!g.get("h1").unwrap().holds_operation_lock());
        assert!(!msg.contains("did not release"), "{msg}");
    }

    /// Whether the create landed is unknown, so only the refusal names the host.
    #[tokio::test]
    async fn update_lock_claims_no_lock_where_it_cannot_tell_if_the_create_landed() {
        let h1 = echo("h1")
            .with_exclusive_write_timeout(TARGET_LOCK_PATH)
            .with_link_lost_on_open(TARGET_LOCK_PATH, 2);
        let mut g = HostsGroup::new(vec![over(&h1)], false);

        let msg = refused_update_lock(&mut g).await;

        assert!(msg.starts_with("Hosts locked: h1: "), "{msg}");
        assert!(!msg.contains("did not release"), "{msg}");
    }

    async fn failed_lock(g: &mut HostsGroup, comment: &str) -> String {
        match g.lock(comment, None).await.remove("h1") {
            Some(LockOutcome::Failed(reason)) => reason,
            other => panic!("h1 must fail to lock: {other:?}"),
        }
    }

    const CREATE_FAILED: &str =
        "sftp error on h1: scripted exclusive-create failure: /var/lock/mtui.lock";
    const OVERWRITE_FAILED: &str =
        "sftp error on h1: scripted overwrite failure: /var/lock/mtui.lock";

    #[tokio::test]
    async fn lock_releases_a_line_left_by_a_create_that_failed() {
        for comment in ["", " "] {
            let h1 = echo("h1")
                .with_file(TARGET_LOCK_PATH, own_line(""))
                .with_exclusive_write_error(TARGET_LOCK_PATH);
            let mut g = HostsGroup::new(vec![over(&h1)], false);

            assert_eq!(failed_lock(&mut g, comment).await, CREATE_FAILED);
            assert!(h1.file_contents(TARGET_LOCK_PATH).is_none(), "{comment:?}");
        }
    }

    #[tokio::test]
    async fn lock_names_a_line_it_left_and_unlock_reaches_it() {
        let h1 = echo("h1")
            .with_file(TARGET_LOCK_PATH, own_line(""))
            .with_exclusive_write_error(TARGET_LOCK_PATH)
            .failing_sftp_remove();
        let mut g = HostsGroup::new(vec![over(&h1)], false);

        let reason = failed_lock(&mut g, "").await;

        assert!(
            reason.starts_with(&format!(
                "{CREATE_FAILED}; the operation lock did not release on h1: "
            )),
            "{reason}"
        );
        assert!(g.get("h1").unwrap().holds_operation_lock());
        let retried = g.unlock_taken(&["h1".to_owned()].into()).await;
        assert!(
            matches!(&retried["h1"], LockOutcome::Failed(r) if r.contains("sftp_remove")),
            "{retried:?}"
        );
    }

    const WRITE_FAILED: &str =
        "sftp error on h1: writing /var/lock/mtui.lock failed: scripted write failure";

    fn removes(conn: &MockConnection) -> usize {
        let remove = crate::connection::MockSftpOp::Remove(TARGET_LOCK_PATH.into());
        conn.sftp_ops().iter().filter(|op| **op == remove).count()
    }

    #[tokio::test]
    async fn lock_removes_an_empty_file_its_create_left_and_looks_no_further() {
        for comment in ["", "reserved"] {
            let h1 = echo("h1")
                .with_exclusive_write_left_empty(TARGET_LOCK_PATH)
                .with_mtime(TARGET_LOCK_PATH, 1);
            let mut g = HostsGroup::new(vec![over(&h1)], false);

            assert_eq!(failed_lock(&mut g, comment).await, WRITE_FAILED);

            assert_eq!(h1.file_contents(TARGET_LOCK_PATH), None);
            assert_eq!(
                h1.sftp_ops().last(),
                Some(&crate::connection::MockSftpOp::Remove(
                    TARGET_LOCK_PATH.into()
                ))
            );
        }
    }

    /// The remove fails, or the read before it, after which the file is read
    /// but no longer removed.
    #[tokio::test]
    async fn lock_names_an_empty_file_it_could_not_remove_with_one_remedy() {
        let left_empty = || {
            echo("h1")
                .with_exclusive_write_left_empty(TARGET_LOCK_PATH)
                .with_mtime(TARGET_LOCK_PATH, 1)
        };
        for comment in ["", "reserved"] {
            for (h1, tries) in [
                (left_empty().failing_sftp_remove(), 1),
                (
                    left_empty().with_open_error_after_create(TARGET_LOCK_PATH),
                    0,
                ),
            ] {
                let mut g = HostsGroup::new(vec![over(&h1)], false);

                let reason = failed_lock(&mut g, comment).await;

                assert_eq!(h1.file_contents(TARGET_LOCK_PATH), Some(Vec::new()));
                assert!(
                    reason.starts_with(&format!("{WRITE_FAILED}; the file may still be there (")),
                    "{reason}"
                );
                assert_eq!(reason.matches("unlock").count(), 1, "{reason}");
                assert_eq!(removes(&h1), tries, "{reason}");
                assert!(!g.get("h1").unwrap().holds_operation_lock());
            }
        }
    }

    fn landed_unread() -> MockConnection {
        echo("h1")
            .with_exclusive_write_unanswered(TARGET_LOCK_PATH)
            .with_open_error_after_create(TARGET_LOCK_PATH)
    }

    /// The line landed, but the read that would have told so failed.
    #[tokio::test]
    async fn a_failed_lock_releases_its_whole_line_once_it_can_be_read() {
        for comment in ["", "reserved"] {
            let h1 = landed_unread();
            let mut g = HostsGroup::new(vec![over(&h1)], false);

            assert_eq!(failed_lock(&mut g, comment).await, WRITE_FAILED);

            assert_eq!(h1.file_contents(TARGET_LOCK_PATH), None, "{comment}");
            assert!(!g.get("h1").unwrap().holds_operation_lock());
        }
        let h1 = landed_unread();
        let mut g = HostsGroup::new(vec![over(&h1)], false);
        assert_eq!(
            refused_update_lock(&mut g).await,
            format!("Hosts locked: h1: {WRITE_FAILED}")
        );
        assert_eq!(h1.file_contents(TARGET_LOCK_PATH), None);
    }

    #[tokio::test]
    async fn a_whole_line_that_does_not_release_is_named_once_and_stays_on_record() {
        let h1 = landed_unread().failing_sftp_remove();
        let mut g = HostsGroup::new(vec![over(&h1)], false);

        let reason = failed_lock(&mut g, "reserved").await;

        assert!(
            reason.starts_with(&format!("{WRITE_FAILED}; the file may still be there (")),
            "{reason}"
        );
        assert_eq!(reason.matches("unlock").count(), 1, "{reason}");
        let h1 = g.get("h1").unwrap();
        assert!(h1.holds_operation_lock() && !h1.holds_unmarked_operation_lock());
    }

    /// The create proves that the file of the earlier hold is gone.
    #[tokio::test]
    async fn a_whole_line_is_released_although_an_earlier_hold_was_on_record() {
        let h1 = landed_unread().with_file(TARGET_LOCK_PATH, own_line(""));
        let mut g = HostsGroup::new(vec![over(&h1)], false);
        assert_eq!(g.lock("", None).await["h1"], LockOutcome::Acquired);
        h1.clone()
            .sftp_remove(Path::new(TARGET_LOCK_PATH))
            .await
            .unwrap();

        assert_eq!(failed_lock(&mut g, "").await, WRITE_FAILED);

        assert_eq!(h1.file_contents(TARGET_LOCK_PATH), None);
        assert!(!g.get("h1").unwrap().holds_operation_lock());
    }

    /// Between the release's two reads the line becomes another tester's.
    #[tokio::test]
    async fn a_whole_line_replaced_before_its_release_is_kept_and_not_on_record() {
        const ALICE: &[u8] = b"1700000000:alice:4242:busy";
        let h1 = landed_unread().with_plant_before_nth(
            crate::connection::MockSftpOp::Open(TARGET_LOCK_PATH.into()),
            3,
            TARGET_LOCK_PATH,
            Some(ALICE.to_vec()),
            None,
        );
        let mut g = HostsGroup::new(vec![over(&h1)], false);

        assert_eq!(failed_lock(&mut g, "").await, WRITE_FAILED);

        assert_eq!(h1.file_contents(TARGET_LOCK_PATH).as_deref(), Some(ALICE));
        assert!(!g.get("h1").unwrap().holds_operation_lock());
    }

    /// By the second read the file holds another line of this user and PID, as
    /// a container with the same PID can write after a forced removal.
    #[tokio::test]
    async fn a_line_the_failed_lock_did_not_write_is_kept_and_named() {
        for found in ["", ":other"] {
            for comment in ["", "reserved"] {
                let h1 = landed_unread().with_plant_before_nth(
                    crate::connection::MockSftpOp::Open(TARGET_LOCK_PATH.into()),
                    2,
                    TARGET_LOCK_PATH,
                    Some(own_line(found)),
                    None,
                );
                let mut g = HostsGroup::new(vec![over(&h1)], false);

                let reason = failed_lock(&mut g, comment).await;

                assert_eq!(
                    h1.file_contents(TARGET_LOCK_PATH),
                    Some(own_line(found)),
                    "{found:?} {comment:?}"
                );
                assert!(
                    reason.starts_with(&format!("{WRITE_FAILED}; the file may still be there (")),
                    "{reason}"
                );
                assert!(!g.get("h1").unwrap().holds_operation_lock());
            }
        }
    }

    #[tokio::test]
    async fn a_recovered_lock_is_not_written_a_second_time() {
        let h1 = echo("h1")
            .with_exclusive_write_unanswered(TARGET_LOCK_PATH)
            .with_overwrite_error(TARGET_LOCK_PATH);
        let mut g = HostsGroup::new(vec![over(&h1)], false);

        assert_eq!(g.lock("", None).await["h1"], LockOutcome::Acquired);
    }

    /// The create is recovered, then the lease write fails.
    #[tokio::test]
    async fn a_recovered_lock_is_released_when_its_lease_write_failed() {
        for comment in ["", "reserved"] {
            let h1 = echo("h1")
                .with_exclusive_write_unanswered(TARGET_LOCK_PATH)
                .with_host_time(1_700_000_000)
                .with_failing_touch()
                .with_overwrite_error(TARGET_LOCK_PATH);
            let mut target = over(&h1);
            target.set_lease(crate::lease::LeaseKeeper::new(
                "inst01",
                &mtui_config::Config::default(),
            ));
            let mut g = HostsGroup::new(vec![target], false);

            assert_eq!(failed_lock(&mut g, comment).await, OVERWRITE_FAILED);

            assert_eq!(h1.file_contents(TARGET_LOCK_PATH), None, "{comment}");
            assert!(!g.get("h1").unwrap().holds_operation_lock());
        }
    }

    /// The create failed for the client, so the empty file is not known as ours.
    #[tokio::test]
    async fn lock_names_an_empty_file_found_after_a_create_that_failed() {
        for comment in ["", "reserved"] {
            let h1 = echo("h1")
                .with_file(TARGET_LOCK_PATH, Vec::new())
                .with_exclusive_write_error(TARGET_LOCK_PATH);
            let mut g = HostsGroup::new(vec![over(&h1)], false);

            let reason = failed_lock(&mut g, comment).await;

            assert!(
                reason.starts_with(&format!(
                    "{CREATE_FAILED}; h1: lock file /var/lock/mtui.lock is invalid"
                )),
                "{reason}"
            );
            assert_eq!(reason.matches("unlock").count(), 1, "{reason}");
            assert_eq!(h1.file_contents(TARGET_LOCK_PATH), Some(Vec::new()));
        }
    }

    #[tokio::test]
    async fn lock_says_once_that_a_lock_file_it_found_is_invalid() {
        let h1 = echo("h1")
            .with_file(TARGET_LOCK_PATH, Vec::new())
            .with_mtime(TARGET_LOCK_PATH, 1);
        let mut g = HostsGroup::new(vec![over(&h1)], false);

        let reason = failed_lock(&mut g, "").await;

        assert_eq!(reason.matches("is invalid").count(), 1, "{reason}");
    }

    /// A failed re-stamp leaves the line of an earlier `lock` as it was.
    #[tokio::test]
    async fn a_failed_lock_keeps_an_earlier_hold_of_its_own() {
        for (earlier, wanted) in [("", ""), ("reserved", "other")] {
            let h1 = echo("h1").with_overwrite_error(TARGET_LOCK_PATH);
            let mut g = HostsGroup::new(vec![over(&h1)], false);
            assert_eq!(g.lock(earlier, None).await["h1"], LockOutcome::Acquired);
            let line = h1.file_contents(TARGET_LOCK_PATH);

            assert_eq!(failed_lock(&mut g, wanted).await, OVERWRITE_FAILED);

            assert!(line.is_some());
            assert_eq!(h1.file_contents(TARGET_LOCK_PATH), line);
            assert!(g.get("h1").unwrap().holds_operation_lock());
        }
    }

    /// The line on the host differs from what the failed call would have written.
    #[tokio::test]
    async fn a_failed_lock_keeps_a_line_it_cannot_have_written() {
        for (found, wanted) in [(":reserved", ""), ("", "reserved")] {
            let h1 = echo("h1")
                .with_file(TARGET_LOCK_PATH, own_line(found))
                .with_exclusive_write_error(TARGET_LOCK_PATH);
            let mut g = HostsGroup::new(vec![over(&h1)], false);

            assert_eq!(failed_lock(&mut g, wanted).await, CREATE_FAILED);

            assert_eq!(h1.file_contents(TARGET_LOCK_PATH), Some(own_line(found)));
            assert!(!g.get("h1").unwrap().holds_operation_lock());
        }
    }

    #[tokio::test]
    async fn a_failed_lock_keeps_the_lock_of_a_sibling_template() {
        let conn = echo("h1");
        let holders = OpLockHolders::default();
        let mut a = over(&conn);
        a.set_op_lock_holders(holders.clone());
        a.lock("").await.unwrap();
        let line = conn.file_contents(TARGET_LOCK_PATH);
        let mut b = over(&conn.clone().with_exclusive_write_error(TARGET_LOCK_PATH));
        b.set_op_lock_holders(holders);
        let mut g = HostsGroup::new(vec![b], false);

        assert_eq!(failed_lock(&mut g, "").await, CREATE_FAILED);

        assert!(line.is_some());
        assert_eq!(conn.file_contents(TARGET_LOCK_PATH), line);
    }

    #[tokio::test]
    async fn a_failed_reservation_is_released_when_its_lease_write_failed() {
        let h1 = echo("h1")
            .with_host_time(1_700_000_000)
            .with_failing_touch()
            .with_overwrite_error(TARGET_LOCK_PATH);
        let mut target = over(&h1);
        target.set_lease(crate::lease::LeaseKeeper::new(
            "inst01",
            &mtui_config::Config::default(),
        ));
        let mut g = HostsGroup::new(vec![target], false);

        assert_eq!(failed_lock(&mut g, "reserved").await, OVERWRITE_FAILED);
        assert!(h1.file_contents(TARGET_LOCK_PATH).is_none());
    }

    /// The file changes between the failed lease write and the release.
    #[tokio::test]
    async fn a_failed_lock_whose_file_changed_keeps_a_foreign_line_and_names_an_empty_one() {
        const ALICE: &[u8] = b"1700000000:alice:4242:busy";
        for (planted, clause) in [(ALICE, None), (&b""[..], Some("is invalid"))] {
            let h1 = echo("h1")
                .with_host_time(1_700_000_000)
                .with_failing_touch()
                .with_overwrite_error(TARGET_LOCK_PATH)
                .with_plant_before(
                    crate::connection::MockSftpOp::Open(TARGET_LOCK_PATH.into()),
                    TARGET_LOCK_PATH,
                    Some(planted.to_vec()),
                    Some(1),
                );
            let mut target = over(&h1);
            target.set_lease(crate::lease::LeaseKeeper::new(
                "inst01",
                &mtui_config::Config::default(),
            ));
            let mut g = HostsGroup::new(vec![target], false);

            let reason = failed_lock(&mut g, "").await;

            assert_eq!(h1.file_contents(TARGET_LOCK_PATH).as_deref(), Some(planted));
            // Only a line proven foreign ends the hold on record.
            assert_eq!(
                g.get("h1").unwrap().holds_operation_lock(),
                clause.is_some()
            );
            match clause {
                None => assert_eq!(reason, OVERWRITE_FAILED),
                Some(clause) => {
                    assert!(reason.contains(clause), "{reason}");
                    assert_eq!(reason.matches("unlock").count(), 1, "{reason}");
                }
            }
        }
    }

    /// Whether the create landed is unknown, so nothing is claimed.
    #[tokio::test]
    async fn a_failed_lock_claims_nothing_where_the_link_is_gone() {
        let h1 = echo("h1")
            .with_exclusive_write_timeout(TARGET_LOCK_PATH)
            .with_link_lost_on_open(TARGET_LOCK_PATH, 1);
        let mut g = HostsGroup::new(vec![over(&h1)], false);

        let reason = failed_lock(&mut g, "").await;

        assert_eq!(reason, "sftp error on h1: session closed");
        assert!(!g.get("h1").unwrap().holds_operation_lock());
    }

    #[tokio::test]
    async fn lock_and_unlock_fan_out_over_group() {
        let mut g = HostsGroup::new(vec![enabled("h1"), enabled("h2")], false);
        let locked = g.lock("", None).await;
        assert_eq!(locked["h1"], LockOutcome::Acquired);
        assert_eq!(locked["h2"], LockOutcome::Acquired);
        assert!(g.get_mut("h1").unwrap().is_locked().await.unwrap());
        assert!(g.get_mut("h2").unwrap().is_locked().await.unwrap());

        let unlocked = g.unlock(None).await;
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
        let locked = g.lock("", Some(&names)).await;
        assert_eq!(locked["h1"], LockOutcome::Acquired);

        let released = unlock_held(&mut g).await;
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
        let swept = g.unlock(None).await;
        assert_eq!(swept["h2"], LockOutcome::Released);
        assert!(sibling_handle.file_contents(TARGET_LOCK_PATH).is_none());
    }

    /// Cut off, it tells the host in progress and the one still waiting for its
    /// turn from those that are done and the one it has no business with.
    #[tokio::test]
    async fn unlock_held_cut_off_lists_every_host_it_did_not_finish() {
        let mut targets = Vec::new();
        for (name, comment) in [
            ("h1", Some("")),
            ("h2", Some("")),
            ("h3", Some("")),
            ("h4", None),
        ] {
            let mut conn = MockConnection::new(name);
            if name == "h2" {
                conn = conn.with_blocking_sftp_remove(Arc::new(tokio::sync::Notify::new()));
            }
            let mut target = Target::with_connection(name, TargetState::Enabled, Box::new(conn));
            if let Some(comment) = comment {
                target.lock(comment).await.expect("locked");
            }
            targets.push(target);
        }
        let mut g = HostsGroup::new(targets, false);
        g.set_max_parallel(1);
        let collected = std::sync::Mutex::new(BTreeMap::new());

        let cut = std::time::Duration::from_millis(50);
        tokio::time::timeout(cut, g.unlock_held(&collected))
            .await
            .expect_err("h2 never ends");

        assert_eq!(
            collected.into_inner().unwrap(),
            BTreeMap::from([
                ("h1".to_owned(), Some(LockOutcome::Released)),
                ("h2".to_owned(), None),
                ("h3".to_owned(), None),
            ])
        );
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
        g.lock("PI assignment", Some(&marked)).await;
        let plain: std::collections::BTreeSet<String> = ["h1".to_owned()].into_iter().collect();
        g.lock("", Some(&plain)).await;

        let released = unlock_held(&mut g).await;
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
        let locked = group_a.lock("", Some(&names)).await;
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
        group_a.lock("", Some(&names)).await;

        let err = group_b
            .update_lock(None)
            .await
            .expect_err("a sibling's hold must abort the update");
        assert!(matches!(err, HostError::HostsLocked { .. }), "{err}");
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
        group_a.lock("", Some(&names)).await;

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
        g.lock("X", Some(&names)).await;

        let outcome = g.unlock(Some(&names)).await;
        assert!(
            matches!(&outcome["h1"], LockOutcome::Skipped(r) if r.contains("reservation kept")),
            "{outcome:?}"
        );
        assert!(
            conn.file_contents(TARGET_LOCK_PATH).is_some(),
            "an operation release removed the reservation"
        );
        let swept = g.unlock(None).await;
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
        g.lock("X", Some(&reserved)).await;
        g.lock("", Some(&plain)).await;

        let both: BTreeSet<String> = ["h1".to_owned(), "h2".to_owned()].into();
        let outcome = g.unlock(Some(&both)).await;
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
        let locked = g.lock("reservation", Some(&names)).await;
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
        g.lock("", Some(&plain)).await;
        assert!(g.get("h1").unwrap().holds_unmarked_operation_lock());

        // Reading a *foreign* host's remote state is not taking it. This is the
        // whole reason the record cannot be derived from the remote line: the
        // line says "mine" (same user + PID) and is not.
        assert!(g.get_mut("h2").unwrap().is_locked().await.unwrap());
        assert!(
            !g.get("h2").unwrap().holds_unmarked_operation_lock(),
            "a read must never establish a hold"
        );

        let first = unlock_held(&mut g).await;
        assert_eq!(first["h1"], LockOutcome::Released);
        assert!(
            !g.get("h1").unwrap().holds_unmarked_operation_lock(),
            "the record must clear on release"
        );
        let second = unlock_held(&mut g).await;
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

        let outcomes = g.lock("", None).await;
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
        let outcomes = g.lock("", Some(&names)).await;

        assert_eq!(outcomes["h1"], LockOutcome::Acquired);
        assert_eq!(outcomes["h2"], contended_by_alice());
        assert!(
            !outcomes.contains_key("h3"),
            "unselected host must be absent from the outcome map: {outcomes:?}"
        );
        // The unselected host was never locked.
        assert!(!g.get_mut("h3").unwrap().is_locked().await.unwrap());

        // Rolling back the acquired subset releases h1 without touching h3.
        let released = g.unlock(Some(&names)).await;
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

        let locked = g.lock("", None).await;
        assert_eq!(locked["h1"], LockOutcome::Acquired);
        assert_eq!(
            locked["unconnected"],
            LockOutcome::Skipped("not connected".to_owned())
        );

        let unlocked = g.unlock(None).await;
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
        let _ = g.lock("", None).await; // locks h1; h2 stays foreign-locked

        let outcomes = g.unlock(None).await;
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
        assert_eq!(g.unlock(None).await["h1"], contended_by_alice());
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
        let _ = g.lock("", None).await;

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

    // --- lock_rows (list_locks fan-out) -------------------------------------

    #[tokio::test]
    async fn lock_rows_reads_each_host_keyed_by_name() {
        // h2 is foreign-locked, h1 is free.
        let c2 = echo("h2").with_file(TARGET_LOCK_PATH, b"1700000000:alice:4242:busy".to_vec());
        let mut g = HostsGroup::new(
            vec![
                Target::with_connection("h2", TargetState::Enabled, Box::new(c2)),
                enabled("h1"),
            ],
            false,
        );
        let rows = g.lock_rows(false, None).await;
        assert_eq!(rows.keys().collect::<Vec<_>>(), ["h1", "h2"]);
        assert!(!rows["h1"].1.is_locked);
        let h2 = &rows["h2"].1;
        assert!(h2.is_locked);
        assert!(!h2.is_mine);
        assert_eq!(h2.locked_by, "alice");
        assert_eq!(h2.comment, "busy");
    }

    #[tokio::test]
    async fn lock_rows_pool_variant_reads_pool_claims() {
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
        let rows = g.lock_rows(true, None).await;
        assert_eq!(rows.len(), 1);
        let row = &rows["h1"].1;
        assert!(row.is_locked);
        assert_eq!(row.locked_by, "bob");
        // The pool path surfaces the parsed RRID in the detail slot.
        assert_eq!(row.comment, "SUSE:Maintenance:9:9");
    }

    #[tokio::test]
    async fn lock_rows_empty_group_is_empty() {
        let mut g = HostsGroup::new(vec![], false);
        assert!(g.lock_rows(false, None).await.is_empty());
    }

    #[tokio::test]
    async fn lock_rows_only_reads_the_scope() {
        let outside =
            echo("h2").with_file(TARGET_LOCK_PATH, b"1700000000:alice:4242:busy".to_vec());
        let mut g = HostsGroup::new(
            vec![
                enabled("h1"),
                Target::with_connection("h2", TargetState::Enabled, Box::new(outside.clone())),
            ],
            false,
        );
        let scope: BTreeSet<String> = ["h1".to_owned(), "ghost".to_owned()].into();
        let rows = g.lock_rows(false, Some(&scope)).await;
        assert_eq!(rows.keys().collect::<Vec<_>>(), ["h1"]);
        assert!(outside.sftp_ops().is_empty(), "{:?}", outside.sftp_ops());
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
        g.lock("", None).await; // locks h1; h2 stays foreign-locked
        g.unlock(None).await;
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
        g.fanout_set_repo(RepoOp::Add, &report, None).await;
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
        g.package_check(false, None).await;
        let before = g.get("h1").unwrap().packages()[0].before().cloned();
        assert_eq!(before, Some(RPMVersion::parse("5.1-1").unwrap()));
        assert!(g.get("h1").unwrap().packages()[0].after().is_none());

        // Post-pass records `after` (same scripted output ⇒ equals `before`,
        // the "package was not updated" state), leaving `before` intact.
        g.package_check(true, None).await;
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

        g.package_check(false, None).await;
        let before_check = g.get("h1").unwrap().packages()[0].before_check().clone();
        assert!(g.get("h1").unwrap().packages()[0].before().is_none());
        // #437: an rpm "is not installed" line is a real observation of
        // absence, not the ambiguous "never checked" state.
        assert_eq!(before_check, VersionCheck::NotInstalled);
    }

    #[tokio::test]
    async fn package_check_logs_a_hostile_version_clean_and_compares_it_as_read() {
        use crate::target::test_support::capture_events;
        use mtui_types::package::Package;

        let cases = [
            // As read, `5.1` `ESC [2J` is above `5.1.1`; as shown it is below.
            ("5.1.1-1", "5.1.1-1", "package is too recent"),
            ("6.0-1", "6.0-1", "package does not match required version"),
            (
                "5.1.1\u{1b}]52;c;AAAA\u{7}-1\u{202e}",
                "5.1.1-1",
                "package is too recent",
            ),
            (
                "6.0\u{9b}31m-1\u{1b}[2J",
                "6.0-1",
                "package does not match required version",
            ),
        ];
        for (read, required, message) in cases {
            let mut pkg = Package::new("bash");
            pkg.set_required(Some(read)).unwrap();
            let mut t = host_with_rpm_output("h1", "bash 5.1\u{1b}[2J-1\u{202e}\n");
            t.set_packages(vec![pkg]);
            let mut g = HostsGroup::new(vec![t], false);
            g.package_check(false, None).await;
            let events = capture_events(g.package_check(true, None)).await;
            let mut logged: Vec<&str> = events
                .lines()
                .filter(|l| l.contains(" package=bash"))
                .collect();
            logged.sort_unstable();
            let mut want = [
                format!(
                    " message={message} host=h1 package=bash installed=5.1-1 required={required}"
                ),
                " message=package was not updated host=h1 package=bash version=5.1-1".to_owned(),
            ];
            want.sort_unstable();
            assert_eq!(logged, want);
        }

        // It rose as read, though both versions print the same.
        let mut pkg = Package::new("bash");
        pkg.set_before(Some("2.0-1")).unwrap();
        let mut t = host_with_rpm_output("h1", "bash 2.0\u{1b}[2J-1\n");
        t.set_packages(vec![pkg]);
        let mut g = HostsGroup::new(vec![t], false);
        let events = capture_events(g.package_check(true, None)).await;
        let after = g.get("h1").unwrap().packages()[0].after().cloned();
        assert_eq!(after.map(|v| v.shown()).as_deref(), Some("2.0-1"));
        assert!(!events.contains("package was not updated"), "{events}");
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

        g.package_check(false, None).await;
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

        g.package_check(false, Some(&names)).await;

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

        g.query_versions(Some(&names)).await;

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
