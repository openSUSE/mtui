//! The [`Target`] state machine — one reference host driven over a
//! [`Connection`].
//!
//! Owns the per-host [`TargetState`] gate (enabled / disabled), command execution
//! via `Target::run` (`-1` exit-code sentinel; errors never propagate), the `last*`
//! output accessors, state-gated SFTP delegation, and [`Target::connect`] (transport,
//! then [`parse_system`] and [`Target::query_versions`]).
//!
//! Everything else is reached through object-safe seams, keeping `mtui-hosts`
//! acyclic and unit-testable offline against a `MockConnection`: remote locks
//! ([`locks`], including the pool-claim lock over [`POOL_LOCK_PATH`]), the
//! [`Operation`] template (driven over [`OperationGroup`], implemented for
//! `HostsGroup` in [`hostgroup`] and resolved via [`PlanProvider`]), and repo
//! management ([`RepoManager`] over the [`SetRepo`] seam, implemented in
//! `mtui-testreport`).

pub mod actions;
pub mod arbiter;
pub mod health;
pub mod history;
pub mod hostgroup;
pub mod lease;
pub mod locks;
pub mod operation;
pub mod package_querier;
pub mod package_set;
pub mod parsers;
pub mod removal;
pub mod repo_manager;
pub mod spinner;
#[cfg(test)]
pub(crate) mod test_support;

pub use actions::Command;
pub use arbiter::{HostArbiter, Owner, get_arbiter};
pub use history::{Attempt, EarlierKind, EarlierUpdate};
pub use hostgroup::{HostsGroup, LockOutcome, LostHold, LostHoldKind, LostHoldProof, RebootReport};
pub use locks::{
    Clock, ContendedSurface, LeaseState, LockKind, LockOwner, LockRow, OpLockHolders,
    POOL_LOCK_PATH, RemoteLock, SystemClock, TARGET_LOCK_PATH, TargetLock, contended_lock_reason,
    shown_lock_comment, shown_lock_user, sibling_holder_name,
};
pub use operation::{
    Check, CheckArgs, CheckFailure, Doer, HostOutput, HostPlan, Operation, OperationGroup,
    OperationKind, OperationReport, PlanProvider, RebootFailure, RebootFailureCause,
};
pub use package_querier::PackageQuerier;
pub use parsers::{Transactional, parse_system};
pub use repo_manager::{RepoFailure, RepoManager, RepoOp, RepoOutcome, SetRepo};
pub(crate) use spinner::suspend_async;
pub use spinner::{Sink, SpinnerGuard, Suspend, TtySpinner, set_test_sink, spinner, suspend};

use std::num::NonZeroU64;
use std::path::{Path, PathBuf};

use mtui_config::Config;
use mtui_types::enums::TargetState;
use mtui_types::hostlog::{CommandLog, HostLog, Upload};
use mtui_types::package::{Package, VersionCheck};
use mtui_types::sanitize::one_line;
use mtui_types::system::{System, SystemProduct};
use mtui_types::url_redaction::{sanitize_text, sanitize_urls_in_text};
use tokio_util::sync::CancellationToken;

#[cfg(feature = "shell")]
use crate::connection::ShellChannel;
use crate::connection::{CommandTimeout, Connection, HostKeyPolicy, SftpRead, SshConnection};
use crate::error::{HostError, Result};

/// A single reference host and its execution state.
///
/// Owns at most one [`Connection`] (boxed, so [`SshConnection`] and the test
/// [`MockConnection`] are interchangeable) plus an ordered [`HostLog`]. Commands are
/// gated by [`TargetState`]: [`Enabled`](TargetState::Enabled) runs for real and
/// records the outcome; [`Disabled`](TargetState::Disabled) records an empty entry and
/// touches nothing.
///
/// [`MockConnection`]: crate::MockConnection
pub struct Target {
    /// The full `host[:port]` string as supplied by the caller.
    hostname: String,
    /// The host part (everything before the first `:`).
    host: String,
    /// The port part (everything after the first `:`); empty means the default.
    port: String,
    /// Per-host execution state.
    state: TargetState,
    /// Per-command no-output timeout, defaulted from
    /// [`Config::connection_timeout`](mtui_config::Config).
    timeout: CommandTimeout,
    /// SSH connect handshake budget, defaulted from
    /// [`Config::connect_timeout`](mtui_config::Config).
    connect_timeout: CommandTimeout,
    /// The host-key policy resolved from config, used by [`connect`](Target::connect).
    policy: HostKeyPolicy,
    /// The ordered command log for this host.
    out: HostLog,
    /// The live connection, or `None` until [`connect`](Target::connect) (or a
    /// test injection) supplies one.
    connection: Option<Box<dyn Connection>>,
    /// The parsed host system; unknown until [`parse_system`] populates it via
    /// [`set_system`](Target::set_system). [`PackageQuerier`] reads it to choose the
    /// rpm-vs-dpkg query path.
    system: System,
    /// Whether the host is a transactional (read-only-root) system, set
    /// alongside [`system`](Self::system).
    transactional: Transactional,
    /// The config this target was built from, so [`connect`](Target::connect) can build
    /// the locks with the session identity / reap / wait settings.
    config: Config,
    /// The operation lock (`/var/lock/mtui.lock`), built in [`connect`](Target::connect)
    /// over a clone of this target's connection; `None` until connected. Drives
    /// [`unlock`](Target::unlock) and the [`RepoManager`] force-unlock safeguard.
    lock: Option<TargetLock>,
    /// The registry [`connect`](Target::connect) hands the operation lock, so
    /// it can tell the process's other targets' holds from its own.
    op_lock_holders: OpLockHolders,
    /// The pool-claim lock (`/var/lock/mtui-pool.lock`), built like the operation lock
    /// and seeded with [`rrid`](Self::rrid); `None` until connected. Drives
    /// [`pool_unlock`](Target::pool_unlock).
    pool_lock: Option<TargetLock>,
    /// The lease keeper both locks write leased lines through: the process's,
    /// unless [`set_lease`](Self::set_lease) replaced it.
    lease: Option<lease::LeaseKeeper>,
    /// The owning template's RRID, the pool claim's ownership identity; empty for
    /// reports that never use pool selection. Pushed down via
    /// [`set_rrid`](Self::set_rrid).
    rrid: String,
    /// The per-host packages tracked across an update (seeded via
    /// [`set_packages`](Target::set_packages)): each carries the `required` version and,
    /// after [`query_versions`](Target::query_versions), the installed `current` one;
    /// `perform_update`'s package check records `before`/`after` here. An ordered `Vec`
    /// for deterministic iteration.
    packages: Vec<Package>,
    /// Optional interactive command-timeout prompt applied in
    /// [`connect`](Target::connect). `None` (the default, and always under `mtui-mcp`)
    /// keeps a no-output timeout an immediate abort; the REPL installs a
    /// [`Prompter`](crate::prompter::Prompter)-backed one via
    /// [`set_timeout_prompt`](Target::set_timeout_prompt).
    timeout_prompt: Option<crate::connection::TimeoutPrompt>,
    /// Outcome of the last SFTP upload ([`sftp_put`](Target::sftp_put) /
    /// [`sftp_put_bytes`](Target::sftp_put_bytes)), exposed through
    /// [`last_upload`](Target::last_upload) for the `put` aggregation. The error is a
    /// `String` so the field stays simple and `Clone`. `None` means not attempted: a
    /// fresh target, or a [`Disabled`](TargetState::Disabled) host.
    last_upload: Option<std::result::Result<(), String>>,
    /// Outcome of the last SFTP download ([`sftp_get`](Target::sftp_get)), exposed through
    /// [`last_download`](Target::last_download); encoded like
    /// [`last_upload`](Self::last_upload).
    last_download: Option<std::result::Result<(), String>>,
    /// Outcome of the last repo change fanned out via [`RepoManager::run_zypper`],
    /// exposed through [`last_repo`](Target::last_repo). Only the *last* zypper command's
    /// exit lands in the [`HostLog`], so `lasterr()`/`lastexit()` cannot report an
    /// earlier `ar`/`rr` failure masked by the trailing `ref`; this aggregates the whole
    /// run's verdict. `None` means not attempted for this report, and every consumer
    /// must treat it as benign, like [`last_upload`](Self::last_upload)'s `None`.
    last_repo: Option<std::result::Result<RepoOutcome, RepoFailure>>,
    /// Where the test update repositories this session added here stand.
    test_repos: TestRepos,
    /// Packages this session's `install` put here that no later `uninstall`
    /// removed.
    installed: std::collections::BTreeSet<String>,
    /// The update this session's `update` patched onto the host that no
    /// completed downgrade has rolled back since.
    applied: Option<AppliedUpdate>,
    /// Packages this session's `prepare` installed here that no completed
    /// downgrade or `uninstall` has followed.
    prepared: std::collections::BTreeSet<String>,
    /// Whether an `update` or `downgrade` may have left a snapshot of another
    /// build that the next reboot boots into.
    build_staged: bool,
    /// Updates the host's history recorded as open at connect, newest first.
    earlier_updates: Vec<history::EarlierUpdate>,
    /// The pool claim read with a non-empty history, before this session's own.
    earlier_claim: Option<LockRow>,
    /// The package set read at connect.
    package_baseline: Option<package_set::PackageBaseline>,
    /// How far the last [`close`](Target::close) got with releasing the
    /// operation lock.
    lock_release: CloseRelease,
    /// How far the last [`close`](Target::close) got with releasing the pool
    /// claim.
    pool_release: CloseRelease,
    /// See [`missing_lock`](Self::missing_lock).
    missing_lock: Option<String>,
    /// See [`note_unwritten_row`](Self::note_unwritten_row).
    unwritten_row: Option<(CancellationToken, Vec<String>)>,
}

/// How far [`Target::close`] got with releasing one of this session's holds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CloseRelease {
    /// The close never reached the end of the release: it was abandoned, or
    /// never ran.
    #[default]
    Unfinished,
    /// The link was down, so the release was skipped.
    LinkDown,
    /// The release ran to the end; a hold it left behind means it failed.
    Attempted,
    /// The lock on the host now belongs to another owner, so the release left
    /// it alone.
    TakenOver,
}

impl CloseRelease {
    /// The outcome of a release that ran to the end.
    fn of(outcome: &Result<()>) -> Self {
        if matches!(outcome, Err(HostError::TargetLocked(_))) {
            Self::TakenOver
        } else {
            Self::Attempted
        }
    }
}

/// Where the test update repositories this session added to a host stand.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TestRepos {
    /// This session added none.
    #[default]
    NotAdded,
    /// Configured: added, or a removal failed.
    Configured,
    /// A removal succeeded.
    Removed,
    /// A removal was not confirmed.
    Unknown,
}

impl TestRepos {
    /// Why an [`Unknown`](Self::Unknown) record is not a claim either way.
    pub const UNREPORTED: &str = "their removal is not confirmed";

    /// Whether the repositories may still be on the host.
    #[must_use]
    pub fn is_left(self) -> bool {
        matches!(self, Self::Configured | Self::Unknown)
    }
}

/// What an update script reported about its own repository cleanup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanupReport {
    /// Every removal it ran succeeded.
    Removed,
    /// A listing or a removal failed.
    Failed,
    /// No report, or a listing that matched none of the repositories.
    Unknown,
}

/// How far an update this session patched onto a host is known to have landed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    /// The patch passed its check.
    Confirmed,
    /// The patch failed its check, or its result is unknown.
    Partly,
}

/// An update this session patched onto a host and no completed downgrade has
/// rolled back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedUpdate {
    /// The update's RRID, when the run carried one.
    pub rrid: Option<String>,
    /// The packages the patch ran for.
    pub packages: Vec<String>,
    /// Whether the patch passed its check.
    pub applied: Applied,
}

/// What this session left on a host, read from its in-memory records after a
/// [`close`](Target::close) — no remote I/O.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostLeftovers {
    /// Why this session still holds the host's operation lock, if it does.
    pub operation_lock: Option<CloseRelease>,
    /// Why this session still holds the host's pool claim, if it does.
    pub pool_claim: Option<CloseRelease>,
    /// Where the test update repositories the session added stand.
    pub test_repos: TestRepos,
    /// Packages the session's `install` put, or may have put, on the host and
    /// no later `uninstall` removed.
    pub installed: Vec<String>,
    /// The update the session patched onto the host and did not roll back.
    pub applied: Option<AppliedUpdate>,
    /// Packages the session's `prepare` installed on the host that neither a
    /// completed downgrade nor an `uninstall` has followed.
    pub prepared: Vec<String>,
}

impl HostLeftovers {
    /// Whether nothing was left.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.operation_lock.is_none()
            && self.pool_claim.is_none()
            && !self.test_repos.is_left()
            && self.installed.is_empty()
            && self.applied.is_none()
            && self.prepared.is_empty()
    }
}

/// The placeholder [`System`] a new [`Target`] carries before it is parsed: an
/// `unknown` base with no addons.
fn unknown_system() -> System {
    System::new(
        SystemProduct::new("unknown", "", ""),
        Default::default(),
        false,
    )
}

impl Target {
    /// Builds an **unconnected** target from config. `hostname` is split on the first
    /// `:` into host/port (`"h.example:2222"` → `h.example`, `2222`; a bare name has an
    /// empty port). Timeout and host-key policy come from `config`; call
    /// [`connect`](Target::connect) to establish the transport.
    #[must_use]
    pub fn new(config: &Config, hostname: impl Into<String>, state: TargetState) -> Self {
        let hostname = hostname.into();
        let (host, port) = split_host_port(&hostname);
        Self {
            hostname,
            host,
            port,
            state,
            timeout: CommandTimeout::from_secs(config.connection_timeout),
            connect_timeout: CommandTimeout::from_secs(config.connect_timeout),
            policy: HostKeyPolicy::from_config(&config.ssh_strict_host_key_checking),
            out: HostLog::new(),
            connection: None,
            system: unknown_system(),
            transactional: Transactional::No,
            config: config.clone(),
            lock: None,
            op_lock_holders: OpLockHolders::default(),
            pool_lock: None,
            lease: lease::current(),
            rrid: String::new(),
            packages: Vec::new(),
            timeout_prompt: None,
            last_upload: None,
            last_download: None,
            last_repo: None,
            test_repos: TestRepos::NotAdded,
            installed: std::collections::BTreeSet::new(),
            applied: None,
            prepared: std::collections::BTreeSet::new(),
            build_staged: false,
            earlier_updates: Vec::new(),
            earlier_claim: None,
            package_baseline: None,
            lock_release: CloseRelease::Unfinished,
            pool_release: CloseRelease::Unfinished,
            missing_lock: None,
            unwritten_row: None,
        }
    }

    /// Builds a target around an already-established [`Connection`] with
    /// [`Config::default`]: the offline test seam for injecting a
    /// [`MockConnection`](crate::MockConnection). Use
    /// [`with_connection_and_config`](Self::with_connection_and_config) for a non-default
    /// config.
    #[must_use]
    pub fn with_connection(
        hostname: impl Into<String>,
        state: TargetState,
        connection: Box<dyn Connection>,
    ) -> Self {
        Self::with_connection_and_config(&Config::default(), hostname, state, connection)
    }

    /// Builds a target around an already-established [`Connection`] from an explicit
    /// `config`; the same test seam as [`with_connection`](Self::with_connection), for
    /// non-default config values (e.g. `lock_reap_stale`).
    #[must_use]
    pub fn with_connection_and_config(
        config: &Config,
        hostname: impl Into<String>,
        state: TargetState,
        connection: Box<dyn Connection>,
    ) -> Self {
        let mut target = Self::new(config, hostname, state);
        target.attach(connection);
        target
    }

    /// Adopts `conn` as the live transport and builds both remote locks over
    /// clones of it, joined to this target's holder registry and labelled with
    /// its RRID.
    fn attach(&mut self, conn: Box<dyn Connection>) {
        let mut lock = TargetLock::new(conn.clone_box(), &self.config);
        lock.set_holders(self.op_lock_holders.clone());
        lock.set_label(self.rrid.clone());
        lock.set_name(self.hostname.clone());
        lock.set_lease(self.lease.clone());
        self.lock = Some(lock);
        let mut pool = TargetLock::pool(conn.clone_box(), &self.config, self.rrid.clone());
        pool.set_name(self.hostname.clone());
        pool.set_lease(self.lease.clone());
        self.pool_lock = Some(pool);
        self.connection = Some(conn);
    }

    /// The full `host[:port]` string this target was constructed with.
    #[must_use]
    pub fn hostname(&self) -> &str {
        &self.hostname
    }

    /// The current per-host execution state.
    #[must_use]
    pub const fn state(&self) -> TargetState {
        self.state
    }

    /// Sets the per-host execution state (the REPL `hoststate` command).
    pub fn set_state(&mut self, state: TargetState) {
        self.state = state;
    }

    /// Read-only access to the command log.
    #[must_use]
    pub fn out(&self) -> &HostLog {
        &self.out
    }

    /// The parsed host system (base product + addons); the `unknown` placeholder until
    /// [`set_system`](Self::set_system) records a parsed one.
    #[must_use]
    pub fn system(&self) -> &System {
        &self.system
    }

    /// Whether the host is, or is assumed to be, a transactional
    /// (read-only-root) system; [`transactional_state`](Self::transactional_state)
    /// tells the two apart.
    #[must_use]
    pub const fn transactional(&self) -> bool {
        self.transactional.is_transactional()
    }

    /// How [`parse_system`] established [`transactional`](Self::transactional).
    #[must_use]
    pub const fn transactional_state(&self) -> Transactional {
        self.transactional
    }

    /// Whether the host is [`Assumed`](Transactional::Assumed) transactional on
    /// a product where that cannot decide its commands (see
    /// [`workflow_key`](Self::workflow_key)).
    #[must_use]
    pub fn root_mode_undecided(&self) -> bool {
        self.transactional == Transactional::Assumed && self.workflow_key().is_none()
    }

    /// The `(release, transactional)` key the workflow command tables are
    /// looked up by, or `None` when the host has no release or its key is
    /// undecided.
    ///
    /// An [`Assumed`](Transactional::Assumed) host is undecided unless it is SL
    /// Micro: only SL Micro has no read-write variant, while a SLES 16 host
    /// with a read-write root also carries `transactional-update.conf`, and
    /// would be rebooted into a snapshot it never needed.
    #[must_use]
    pub fn workflow_key(&self) -> Option<(String, bool)> {
        let release = self.system.get_release().ok()?;
        match self.transactional {
            Transactional::No => Some((release, false)),
            Transactional::Yes => Some((release, true)),
            Transactional::Assumed => (release == "slmicro").then_some((release, true)),
        }
    }

    /// The connect/command timeout for this target, in whole seconds.
    #[must_use]
    pub const fn timeout_secs(&self) -> u64 {
        self.timeout.as_secs()
    }

    /// The SSH connect handshake budget for this target, in whole seconds.
    ///
    /// Defaulted from [`Config::connect_timeout`](mtui_config::Config); bounds
    /// only the TCP connect / banner / auth handshake, not the per-command
    /// no-output window (see [`timeout_secs`](Self::timeout_secs)).
    #[must_use]
    pub const fn connect_timeout_secs(&self) -> u64 {
        self.connect_timeout.as_secs()
    }

    /// Sets the connect/command timeout for this target, in whole seconds.
    ///
    /// Updates the field that later [`connect`](Self::connect) calls apply
    /// and that [`timeout_secs`](Self::timeout_secs) reports, and pushes the
    /// value to the live connection if there is one — otherwise a timeout
    /// set after dialling would only take effect at the next connect. Applies
    /// to subsequently started runs, not to one already in flight.
    pub fn set_timeout(&mut self, secs: NonZeroU64) {
        self.timeout = CommandTimeout::from_secs(secs.get());
        if let Some(conn) = self.connection.as_mut() {
            conn.set_command_timeout(self.timeout);
        }
    }

    /// Returns a [`RepoManager`] bound to this target for the zypper-repo lifecycle. It
    /// borrows `self` *mutably* (it issues commands and may force-unlock) and is a fresh
    /// binding on each call.
    #[must_use]
    pub fn repo_manager(&mut self) -> RepoManager<'_> {
        RepoManager::new(self)
    }

    /// Releases this target's operation lock, best-effort, via [`TargetLock::unlock`]: a
    /// [`HostError::TargetLocked`] (held by another owner, `force` unset) is swallowed
    /// so a cleanup path never fails the caller. With `force = true` a foreign lock is
    /// removed anyway (the [`RepoManager`] safeguard uses this). A no-op when not
    /// connected.
    pub async fn unlock(&mut self, force: bool) {
        let _ = self.unlock_reporting(LockKind::Op, force).await;
    }

    /// [`unlock`](Self::unlock) without force, only if this target has the lock, or a
    /// file it could not write, on record: another target of the process writes its
    /// line before it is on record, and that line would read as ours. One it creates
    /// or re-stamps while this runs can still be hit. The outcome is on record for
    /// [`leftovers`](Self::leftovers), as after a [`close`](Self::close).
    pub async fn unlock_recorded(&mut self) {
        if self.holds_operation_lock() || self.may_have_left_file(LockKind::Op) {
            self.lock_release = CloseRelease::Unfinished;
            self.lock_release = CloseRelease::of(&self.unlock_reporting(LockKind::Op, false).await);
        }
    }

    /// Releases this target's `kind` lock, returning the raw outcome so group fan-outs
    /// can tell a benign contended lock ([`HostError::TargetLocked`]) from a real
    /// transport failure; unlike [`unlock`](Self::unlock) it hands the result back (each
    /// branch is still logged). `Ok(())` means released or a no-op (not connected,
    /// nothing to release).
    ///
    /// # Errors
    ///
    /// Propagates [`HostError::TargetLocked`] for a foreign-owned lock and any
    /// transport error from the underlying [`TargetLock::unlock`].
    async fn unlock_reporting(&mut self, kind: LockKind, force: bool) -> Result<()> {
        let Some(lock) = self.slot_mut(kind) else {
            tracing::debug!(host = %self.hostname, "unlock: no {} (not connected)", kind.label());
            return Ok(());
        };
        match lock.unlock(force).await {
            Ok(()) => Ok(()),
            Err(HostError::TargetLocked(msg)) => {
                tracing::debug!(host = %self.hostname, %msg, "unlock: {} held by another owner, ignoring", kind.label());
                Err(HostError::TargetLocked(msg))
            }
            Err(e) => {
                tracing::warn!(host = %self.hostname, error = %e, "unlock of the {} failed", kind.label());
                Err(e)
            }
        }
    }

    /// This target's lock of `kind`, once connected.
    fn slot(&self, kind: LockKind) -> Option<&TargetLock> {
        match kind {
            LockKind::Op => self.lock.as_ref(),
            LockKind::Pool => self.pool_lock.as_ref(),
        }
    }

    fn slot_mut(&mut self, kind: LockKind) -> Option<&mut TargetLock> {
        match kind {
            LockKind::Op => self.lock.as_mut(),
            LockKind::Pool => self.pool_lock.as_mut(),
        }
    }

    /// Whether **this** target object took the operation lock and stamped it with no
    /// comment.
    ///
    /// A non-empty comment marks an *exclusive* hold (see [`RemoteLock::comment`]): the
    /// PI assignment lock, an operator's `lock -c <text>`; this excludes those. Purely
    /// in-memory: it answers "did *this* host group acquire this lock", which the
    /// remote line cannot, because wire ownership is per-process.
    #[must_use]
    pub fn holds_unmarked_operation_lock(&self) -> bool {
        self.lock.as_ref().is_some_and(TargetLock::holds_unmarked)
    }

    /// Whether the unmarked operation lock this target took is still on the host as
    /// far as it knows: not once it was released, or read as another owner's.
    #[must_use]
    pub fn left_operation_lock(&self) -> bool {
        self.lock.as_ref().is_some_and(TargetLock::left_behind)
    }

    /// Whether **this** target object took the operation lock, marked or not.
    ///
    /// Unlike [`holds_unmarked_operation_lock`](Self::holds_unmarked_operation_lock), a
    /// comment-marked hold counts; backs the plain `unlock` path so `lock -c
    /// "reservation"` stays releasable.
    #[must_use]
    pub fn holds_operation_lock(&self) -> bool {
        self.lock.as_ref().is_some_and(TargetLock::holds)
    }

    /// Why this target was attached without a confirmed testing lock, until a reply
    /// has said so; `None` while it holds an operation lock.
    #[must_use]
    pub fn missing_lock(&self) -> Option<&str> {
        self.missing_lock
            .as_deref()
            .filter(|_| !self.holds_operation_lock())
    }

    /// Records or clears [`missing_lock`](Self::missing_lock).
    pub fn set_missing_lock(&mut self, why: Option<String>) {
        self.missing_lock = why;
    }

    /// Keeps the history row of the command being sent until a row is written, for
    /// the clean-up after an abort that comes first. `dispatch` is the cancellation
    /// token of the dispatch that sends it, which no other dispatch shares.
    pub fn note_unwritten_row(&mut self, dispatch: CancellationToken, fields: Vec<String>) {
        self.unwritten_row = Some((dispatch, fields));
    }

    /// Takes the row that `dispatch` [noted](Self::note_unwritten_row); `None` while
    /// the link is down, as the command may still have been waiting for the reconnect.
    pub(crate) fn take_unwritten_row(
        &mut self,
        dispatch: &CancellationToken,
    ) -> Option<Vec<String>> {
        let (_, row) = self.unwritten_row.take_if(|(by, _)| by == dispatch)?;
        let up = self.connection.as_ref().is_some_and(|c| c.is_active());
        up.then_some(row)
    }

    /// Whether a `kind` lock file this target created but could not write may
    /// still be on the host.
    #[must_use]
    pub(crate) fn may_have_left_file(&self, kind: LockKind) -> bool {
        self.slot(kind).is_some_and(TargetLock::may_have_left_file)
    }

    /// [`TargetLock::left_comment`] of the `kind` lock.
    pub(crate) fn left_comment(&self, kind: LockKind) -> Option<String> {
        self.slot(kind)?.left_comment()
    }

    /// [`TargetLock::read_nothing`] of the `kind` lock.
    #[must_use]
    pub(crate) fn read_no_lock(&self, kind: LockKind) -> bool {
        self.slot(kind).is_some_and(TargetLock::read_nothing)
    }

    /// Settles what is on record of a `kind` lock file this target created
    /// but could not write: held when the line landed, removed when it did not.
    /// Returns whether it removed the file. Reads the host only with such a record.
    ///
    /// # Errors
    /// As [`TargetLock::settle_unwritten`]; the file stays on record.
    pub(crate) async fn settle_left_lock(&mut self, kind: LockKind) -> Result<bool> {
        match self.slot_mut(kind) {
            Some(lock) => lock.settle_unwritten().await,
            None => Ok(false),
        }
    }

    /// Takes over what `earlier`, a target for the same host, knows of lock
    /// files it created but could not write, so that this one can remove them.
    pub fn inherit_unwritten(&mut self, earlier: &mut Self) {
        for kind in [LockKind::Op, LockKind::Pool] {
            if let (Some(lock), Some(earlier)) = (self.slot_mut(kind), earlier.slot_mut(kind)) {
                lock.inherit_unwritten(earlier);
            }
        }
    }

    /// [`TargetLock::adopt_landed`] on the operation lock; `false` when not
    /// connected.
    ///
    /// # Errors
    /// As [`TargetLock::adopt_landed`].
    pub(crate) async fn adopt_landed_lock(&mut self, unmarked: bool) -> Result<bool> {
        match self.lock.as_mut() {
            Some(lock) => lock.adopt_landed(unmarked).await,
            None => Ok(false),
        }
    }

    /// Joins the registry through which the process's targets see each other's
    /// operation locks; the session pushes one down onto every target.
    pub fn set_op_lock_holders(&mut self, holders: OpLockHolders) {
        if let Some(lock) = self.lock.as_mut() {
            lock.set_holders(holders.clone());
        }
        self.op_lock_holders = holders;
    }

    /// The registry this target's operation lock shares with its siblings.
    #[must_use]
    pub fn op_lock_holders(&self) -> &OpLockHolders {
        &self.op_lock_holders
    }

    /// The label of the sibling target in this process that holds this host's
    /// operation lock, if any.
    ///
    /// In-memory, so it can tell a hold only another template or session of this
    /// process can release from a foreign one.
    #[must_use]
    pub fn sibling_operation_holder(&self) -> Option<String> {
        self.lock.as_ref().and_then(TargetLock::sibling_label)
    }

    /// Whether this target has built its `kind` lock, i.e. is connected.
    ///
    /// No remote I/O: lets a group fan-out tell "nothing to attempt" from "attempted and
    /// found unlocked".
    #[must_use]
    pub(crate) fn has_lock(&self, kind: LockKind) -> bool {
        self.slot(kind).is_some()
    }

    /// Sets the owning template's RRID, the pool claim's ownership identity.
    ///
    /// The report layer pushes it down after the fact (see `HostsGroup::set_rrid`),
    /// since the target is built before its report is known, so an already-built pool
    /// claim adopts it too.
    pub fn set_rrid(&mut self, rrid: impl Into<String>) {
        self.rrid = rrid.into();
        if let Some(pool) = self.pool_lock.as_mut() {
            pool.set_rrid(self.rrid.clone());
        }
        if let Some(lock) = self.lock.as_mut() {
            lock.set_label(self.rrid.clone());
        }
    }

    /// The `kind` lock comment this session stamped, if it holds that lock.
    ///
    /// A reboot wipes `/var/lock` but not this record; the reboot lifecycle
    /// re-applies exactly this comment.
    #[must_use]
    pub(crate) fn held_comment(&self, kind: LockKind) -> Option<String> {
        self.slot(kind)?.held_comment()
    }

    /// [`TargetLock::reservation`] of the operation lock.
    #[must_use]
    pub(crate) fn reservation(&self) -> Option<String> {
        self.lock.as_ref()?.reservation()
    }

    /// [`TargetLock::unlock_own`]; `true` when not connected.
    ///
    /// # Errors
    /// As [`TargetLock::unlock_own`].
    pub(crate) async fn unlock_own(&mut self) -> Result<bool> {
        match self.lock.as_mut() {
            Some(lock) => lock.unlock_own().await,
            None => Ok(true),
        }
    }

    /// Drops this session's in-memory record of its `kind` lock after the remote lock
    /// proved to be another owner's (a hold lost across a reboot that a re-take refused
    /// to overwrite). The remote file is untouched; a later plain `unlock` then reports
    /// the session holds nothing instead of releasing someone else's lock.
    pub(crate) fn forget_hold(&mut self, kind: LockKind) {
        if let Some(lock) = self.slot_mut(kind) {
            lock.forget();
        }
    }

    /// Releases this target's pool claim, best-effort, like [`unlock`](Self::unlock) with
    /// RRID-based ownership: a [`HostError::TargetLocked`] (owned by another template,
    /// `force` unset) is swallowed. A no-op when not connected.
    pub async fn pool_unlock(&mut self, force: bool) {
        let _ = self.unlock_reporting(LockKind::Pool, force).await;
    }

    /// Claims this target's remote pool lock with `comment` (the `mtui pool <RRID>
    /// [<owner>]` stamp) via [`TargetLock::try_claim`], returning whether the claim was
    /// won: `true` when this session now holds it (freshly won or already ours),
    /// `false` when another process does (the caller drops the host so a sibling can be
    /// tried) or the target is not connected.
    ///
    /// # Errors
    ///
    /// Propagates any I/O error from writing/reading the remote lock file.
    pub async fn pool_claim(&mut self, comment: &str) -> Result<bool> {
        let Some(pool) = self.pool_lock.as_mut() else {
            tracing::debug!(host = %self.hostname, "pool_claim: no pool lock (not connected)");
            return Ok(false);
        };
        pool.try_claim(comment).await
    }

    /// Acquires this target's operation lock with `comment` via [`TargetLock::lock`]. A
    /// no-op when not connected, matching the group fan-out's tolerance of unconnected
    /// hosts.
    ///
    /// # Errors
    ///
    /// Propagates [`HostError::TargetLocked`] when the lock is held by another
    /// owner (callers that want best-effort behaviour suppress it, as the group
    /// [`lock`](HostsGroup::lock) fan-out does).
    pub async fn lock(&mut self, comment: &str) -> Result<()> {
        let Some(lock) = self.lock.as_mut() else {
            tracing::debug!(host = %self.hostname, "lock: no lock (not connected)");
            return Ok(());
        };
        lock.lock(comment).await
    }

    /// Reports whether this target's operation lock is currently held (`false` when not
    /// connected).
    ///
    /// # Errors
    ///
    /// Propagates any transport error raised while reading the remote lock file.
    pub async fn is_locked(&mut self) -> Result<bool> {
        match self.lock.as_mut() {
            Some(lock) => lock.is_locked().await,
            None => Ok(false),
        }
    }

    /// The owner of this target's operation lock when another owner holds it,
    /// by the same test [`update_lock`](HostsGroup::update_lock) refuses a
    /// host on; `None` when it is free, ours, invalid, or the target is not
    /// connected.
    ///
    /// # Errors
    ///
    /// Propagates any transport error raised while reading the remote lock file.
    pub async fn foreign_operation_lock(&mut self) -> Result<Option<LockOwner>> {
        let Some(lock) = self.lock.as_mut() else {
            return Ok(None);
        };
        if lock.is_locked().await? && lock.held_elsewhere() {
            Ok(Some(lock.loaded_owner()))
        } else {
            Ok(None)
        }
    }

    /// Reports the RRID claiming this target's pool lock, parsed from the `mtui pool
    /// <RRID> [<owner>]` stamp. `None` when not connected or unclaimed;
    /// `Some(String::new())` when claimed but the comment is not that shape.
    ///
    /// # Errors
    ///
    /// Propagates any transport error raised while reading the remote lock
    /// file (unlike [`lock_status`](Self::lock_status), which degrades a read
    /// error to "unlocked" for display purposes).
    pub async fn pool_claim_rrid(&mut self) -> Result<Option<String>> {
        let Some(pool) = self.pool_lock.as_mut() else {
            return Ok(None);
        };
        let row = pool.snapshot().await?;
        if row.invalid {
            return Ok(Some(String::new()));
        }
        Ok(row.is_locked.then_some(row.comment))
    }

    /// The `kind` lock's owner as of its last load, with no remote read.
    ///
    /// Only meaningful right after a call that failed with
    /// [`HostError::TargetLocked`], which loads before it reports; see
    /// [`TargetLock::loaded_owner`]. Default (empty) when not connected.
    #[must_use]
    pub(crate) fn loaded_owner(&self, kind: LockKind) -> LockOwner {
        self.slot(kind)
            .map(TargetLock::loaded_owner)
            .unwrap_or_default()
    }

    /// `held by …` for the operation lock a [`lock`](Self::lock) was just refused
    /// for with [`HostError::TargetLocked`], with no next step.
    #[must_use]
    pub fn refused_lock_holder(&self) -> String {
        locks::lock_holder_phrase(&self.loaded_owner(LockKind::Op), &self.lock_user())
    }

    /// Resolves this target's current lock ownership into a [`LockRow`], loading the
    /// operation lock (or the pool claim when `pool` is `true`) so the display stays
    /// sync. An unconnected target resolves to the unlocked row, and a read error
    /// degrades to it too rather than aborting the `list_locks` fan-out.
    pub async fn lock_status(&mut self, pool: bool) -> LockRow {
        self.try_lock_status(pool).await.unwrap_or_default()
    }

    /// The user this target's operation lock claims as; empty when not connected.
    pub(crate) fn lock_user(&self) -> String {
        self.lock
            .as_ref()
            .map(|l| l.user().to_owned())
            .unwrap_or_default()
    }

    /// Replaces the lease keeper both locks lease through; `None` writes
    /// unleased lines and judges every line by its timestamp.
    pub fn set_lease(&mut self, keeper: Option<lease::LeaseKeeper>) {
        for lock in [self.lock.as_mut(), self.pool_lock.as_mut()]
            .into_iter()
            .flatten()
        {
            lock.set_lease(keeper.clone());
        }
        self.lease = keeper;
    }

    /// Whether this target leases its locks (and so can judge a lease).
    #[must_use]
    pub fn leases(&self) -> bool {
        self.lease.is_some()
    }

    /// Removes this host's `kind` lockfile when it is a lease of this user's
    /// that expired, and nothing else, returning the line removed. A no-op
    /// when not connected or leasing is off.
    ///
    /// # Errors
    ///
    /// Propagates a transport error from the read or the removal.
    pub async fn reap_expired_mine(&mut self, kind: LockKind) -> Result<Option<RemoteLock>> {
        match self.slot_mut(kind) {
            Some(lock) => lock.reap_expired_mine().await,
            None => Ok(None),
        }
    }

    /// [`lock_status`](Self::lock_status) that propagates the read error.
    ///
    /// # Errors
    ///
    /// Propagates any transport error raised while reading the remote lock file.
    pub async fn try_lock_status(&mut self, pool: bool) -> Result<LockRow> {
        match self.slot_mut(LockKind::from_pool(pool)) {
            Some(lock) => lock.snapshot().await,
            None => Ok(LockRow::default()),
        }
    }

    /// Reads the host's current boot id (`cat /proc/sys/kernel/random/boot_id`,
    /// regenerated on every boot), trimmed, or `""` if it cannot be read. Used by the
    /// reboot lifecycle to confirm a host actually rebooted.
    async fn boot_id(&mut self) -> String {
        let Some(conn) = self.connection.as_mut() else {
            tracing::debug!(host = %self.hostname, "boot_id: not connected");
            return String::new();
        };
        match conn.run("cat /proc/sys/kernel/random/boot_id").await {
            Ok(log) => log.stdout.trim().to_owned(),
            Err(e) => {
                tracing::debug!(host = %self.hostname, error = %e, "boot_id: read failed");
                String::new()
            }
        }
    }

    /// Sends `command` without waiting for it to return, via
    /// [`Connection::fire_and_forget`]; the command is expected to drop the connection,
    /// so callers follow up with [`reconnect`](Self::reconnect).
    ///
    /// A dispatch failure is logged **and returned**: the link is torn down only after a
    /// successful dispatch, so a failure leaves the session live and the reconnect would
    /// return immediately, reading a reboot that never happened as one that did. An
    /// unconnected target reports [`ReconnectFailed`](HostError::ReconnectFailed), not
    /// [`RebootNotDispatched`](HostError::RebootNotDispatched), because the latter
    /// asserts the host is still reachable.
    async fn reboot(&mut self, command: &str) -> Result<()> {
        let Some(conn) = self.connection.as_mut() else {
            tracing::error!(host = %self.hostname, "reboot on unconnected target");
            // Deliberately not `RebootNotDispatched`, which asserts the host is still
            // reachable: claiming that for an unconnected target would route a rollback at a
            // host nothing can talk to.
            return Err(HostError::ReconnectFailed {
                host: self.hostname.clone(),
            });
        };
        conn.fire_and_forget(command).await.map_err(|e| {
            tracing::error!(host = %self.hostname, error = %e, "failed to dispatch reboot");
            HostError::RebootNotDispatched {
                host: self.hostname.clone(),
                reason: e.to_string(),
            }
        })
    }

    /// The post-reboot reconnect attempt budget (`[connection] reboot_retries`).
    #[must_use]
    fn reboot_retries(&self) -> usize {
        self.config.reboot_retries as usize
    }

    /// The post-reboot reconnect pacing as `(backoff base, poll interval)`
    /// (`[connection] reboot_timeout` / `reboot_poll_interval`); a `0` poll
    /// interval keeps the growing backoff.
    #[must_use]
    fn reboot_budget(&self) -> (std::time::Duration, Option<std::time::Duration>) {
        let poll = match self.config.reboot_poll_interval {
            0 => None,
            secs => Some(std::time::Duration::from_secs(secs)),
        };
        (
            std::time::Duration::from_secs(self.config.reboot_timeout),
            poll,
        )
    }

    /// Re-establishes the transport after a reboot dropped it via
    /// [`Connection::reconnect`] (bounded retry + backoff). A no-op when not connected.
    ///
    /// # Errors
    ///
    /// Propagates [`HostError::ReconnectFailed`] when the retry budget is
    /// exhausted while the host is still down.
    async fn reconnect(&mut self, retry: usize, backoff: bool) -> Result<()> {
        match self.connection.as_mut() {
            Some(conn) => conn.reconnect(retry, backoff).await,
            None => {
                tracing::debug!(host = %self.hostname, "reconnect: not connected");
                Ok(())
            }
        }
    }

    /// Cleanly disconnects the target, optionally rebooting or powering it off.
    ///
    /// When a live connection exists it
    /// is first quiesced — best-effort [`unlock`](Self::unlock) of the operation
    /// lock and [`pool_unlock`](Self::pool_unlock) of the pool claim (both
    /// `force = false`, so locks/claims owned by another owner are left intact) —
    /// then `action` selects the disconnect behaviour:
    ///
    /// * `Some("reboot")` → dispatch `reboot` (fire-and-forget; the link drops),
    /// * `Some("poweroff")` → dispatch `halt` (`poweroff` maps to the
    ///   shell `halt`; fire-and-forget),
    /// * `None` (or any other value) → just close the connection.
    ///
    /// The local connection is closed last regardless. A no-op when the target
    /// is not connected. Unlike [`HostsGroup::reboot`](crate::HostsGroup::reboot)
    /// this never reconnects — it is the teardown used on session exit.
    ///
    /// Returns the final connection-shutdown outcome so callers (`quit` via
    /// [`HostsGroup::close`](crate::HostsGroup::close)) can name a host that
    /// failed to disconnect. The lock/claim release above stays best-effort and
    /// is *not* folded into the result: a lock held by another owner (or a lost
    /// link during unlock) must not mask the shutdown outcome.
    pub async fn close(&mut self, action: Option<&str>) -> Result<()> {
        let active = self.connection.as_ref().is_some_and(|c| c.is_active());
        if active {
            self.lock_release = CloseRelease::Unfinished;
            self.pool_release = CloseRelease::Unfinished;
            // Best-effort release of our own locks before disconnecting; a lock
            // held by another owner is left untouched (force = false).
            self.lock_release = CloseRelease::of(&self.unlock_reporting(LockKind::Op, false).await);
            // Only a claim this session took is its to release; a same-RRID claim
            // by another session of the same user is indistinguishable on the host.
            self.pool_release = if self.held_comment(LockKind::Pool).is_some() {
                CloseRelease::of(&self.unlock_reporting(LockKind::Pool, false).await)
            } else if let Some(lock) = self.pool_lock.as_mut().filter(|l| l.may_have_left_file()) {
                CloseRelease::of(&lock.unlock_written().await)
            } else {
                CloseRelease::Attempted
            };
        } else {
            self.lock_release = CloseRelease::LinkDown;
            self.pool_release = CloseRelease::LinkDown;
            tracing::debug!(host = %self.hostname, "close: not connected");
        }

        // Teardown: the dispatch result is deliberately discarded. `close` has already
        // released the locks and no reconnect follows, so there is nothing to verify or
        // repair (unlike the operation paths); `reboot` logs the failure at ERROR either
        // way.
        match action {
            Some("reboot") => {
                tracing::info!(host = %self.hostname, "rebooting");
                let _ = self.reboot("reboot").await;
            }
            Some("poweroff") => {
                tracing::info!(host = %self.hostname, "powering off");
                let _ = self.reboot("halt").await;
            }
            _ => {
                tracing::info!(host = %self.hostname, "closing connection");
            }
        }

        if let Some(conn) = self.connection.as_mut() {
            conn.close().await?;
        }
        Ok(())
    }

    /// Gives up a host whose attach never finished: releases the operation lock
    /// and, with `pool`, the pool claim it may have written, then disconnects.
    /// Returns whether nothing is left to retry: a lock of another owner stays,
    /// and so does an unreadable lockfile this target did not create, which may be
    /// another mtui's write in progress.
    ///
    /// Unlike [`close`](Self::close) it redials a link that is down, so it can be
    /// repeated after a failure.
    pub async fn abandon(&mut self, pool: bool) -> bool {
        let op = self.unlock_reporting(LockKind::Op, false).await;
        let claim = match self.pool_lock.as_mut() {
            Some(lock) if pool => lock.unlock_written().await,
            _ => Ok(()),
        };
        if let Err(e) = &claim
            && !matches!(e, HostError::TargetLocked(_))
        {
            tracing::warn!(host = %self.hostname, error = %e, "unlock of the pool claim failed");
        }
        if let Err(e) = self.close(None).await {
            tracing::debug!(host = %self.hostname, error = %e, "disconnect failed");
        }
        [op, claim].iter().all(|released| {
            matches!(
                released,
                Ok(()) | Err(HostError::TargetLocked(_) | HostError::InvalidLockFile { .. })
            )
        })
    }

    /// Records the parsed host system and its transactional flag; the two always move
    /// together (set in the same parse step).
    pub fn set_system(&mut self, system: System, transactional: impl Into<Transactional>) {
        self.system = system;
        self.transactional = transactional.into();
    }

    /// Re-parses the host's system/product over the live connection (driven by
    /// `reload_products`) and records it via [`set_system`](Self::set_system); on
    /// failure the previous system is left untouched.
    ///
    /// # Errors
    ///
    /// [`HostError::Connect`] when the target is not connected, or the
    /// [`parse_system`] error.
    pub async fn reload_system(&mut self) -> Result<()> {
        let Some(conn) = self.connection.as_mut() else {
            return Err(HostError::Connect {
                host: self.hostname.clone(),
                reason: "not connected".to_owned(),
            });
        };
        let (system, transactional) = parsers::parse_system(conn.as_mut()).await?;
        self.set_system(system, transactional);
        Ok(())
    }

    /// The per-host tracked packages.
    #[must_use]
    pub fn packages(&self) -> &[Package] {
        &self.packages
    }

    /// Mutable access to the tracked packages, so an update flow can record
    /// `before`/`after` versions across its two [`query_versions`](Target::query_versions)
    /// passes (the package check mutates the tracked packages).
    pub fn packages_mut(&mut self) -> &mut [Package] {
        &mut self.packages
    }

    /// Seeds the tracked packages (name + `required`) at the start of an update flow.
    /// The report supplies the already-resolved list, keeping metadata/product
    /// resolution in `mtui-testreport`.
    pub fn set_packages(&mut self, packages: Vec<Package>) {
        self.packages = packages;
    }

    /// Records `packages` as left on the host by this session's `install`.
    pub fn note_installed(&mut self, packages: &[String]) {
        self.installed.extend(packages.iter().cloned());
    }

    /// Puts back the installed packages recorded before an install that turned
    /// out to have installed nothing.
    pub fn restore_installed(&mut self, earlier: Vec<String>) {
        self.installed = earlier.into_iter().collect();
    }

    /// Records that `packages` are not on the host: this session's `uninstall`
    /// removed them, or a version query found them absent.
    pub fn note_uninstalled(&mut self, packages: &[String]) {
        for p in packages {
            self.installed.remove(p);
            self.prepared.remove(p);
        }
    }

    /// Records that this session's `prepare` installed `packages` on the host.
    pub fn note_prepared(&mut self, packages: &[String]) {
        self.prepared.extend(packages.iter().cloned());
    }

    /// Puts back the prepared packages the host held before a prepare that
    /// turned out to have installed nothing.
    pub fn restore_prepared(&mut self, earlier: Vec<String>) {
        self.prepared = earlier.into_iter().collect();
    }

    /// Records that this session's `update` patched `rrid` onto the host for
    /// `packages`. A later run of the same update (an equal RRID, or either one
    /// unknown) merges into the record, keeping a confirmed patch confirmed; a
    /// different update replaces it.
    pub fn note_update_applied(
        &mut self,
        rrid: Option<&str>,
        packages: &[String],
        applied: Applied,
    ) {
        let mut names: std::collections::BTreeSet<String> = packages.iter().cloned().collect();
        let mut applied = applied;
        let mut rrid = rrid.map(str::to_owned);
        if let Some(prior) = self.applied.take()
            && (rrid.is_none() || prior.rrid.is_none() || rrid == prior.rrid)
        {
            names.extend(prior.packages);
            if prior.applied == Applied::Confirmed {
                applied = Applied::Confirmed;
            }
            rrid = rrid.or(prior.rrid);
        }
        self.applied = Some(AppliedUpdate {
            rrid,
            packages: names.into_iter().collect(),
            applied,
        });
    }

    /// Puts back the update record the host held before a patch that turned out
    /// not to have run.
    pub fn restore_update_applied(&mut self, earlier: Option<AppliedUpdate>) {
        self.applied = earlier;
    }

    /// Records that a downgrade completed on the host, rolling back the update
    /// and settling what its `prepare` installed.
    pub fn note_downgraded(&mut self) {
        self.applied = None;
        self.prepared.clear();
    }

    /// Records that a patch or downgrade was sent, which a transactional host
    /// runs into a snapshot its next reboot activates: that reboot leaves the
    /// host's build unknown, unless the caller then marks it.
    pub fn note_build_staged(&mut self) {
        self.build_staged |= self.transactional();
    }

    /// Whether a sent patch or downgrade may still be staged (see
    /// [`note_build_staged`](Self::note_build_staged)).
    #[must_use]
    pub const fn build_staged(&self) -> bool {
        self.build_staged
    }

    /// Puts back the [`build_staged`](Self::build_staged) the host held before
    /// a patch that turned out not to have run.
    pub fn restore_build_staged(&mut self, earlier: bool) {
        self.build_staged = earlier;
    }

    /// Records that the next reboot boots the build the host runs now: the
    /// booted snapshot, or one made off it, is the default again.
    pub fn note_staged_dropped(&mut self) {
        self.build_staged = false;
    }

    /// Records what an update script's own repository cleanup did, unless
    /// this session added no repositories here.
    pub fn note_inline_repo_cleanup(&mut self, report: CleanupReport) {
        if self.test_repos != TestRepos::NotAdded {
            self.test_repos = match report {
                CleanupReport::Removed => TestRepos::Removed,
                CleanupReport::Failed => TestRepos::Configured,
                CleanupReport::Unknown => TestRepos::Unknown,
            };
        }
    }

    /// What this session left on the host, from its in-memory records only.
    ///
    /// Meant for after [`close`](Self::close): a hold still recorded then is
    /// one the close did not release. A lock file this session created but could
    /// not write counts as one.
    #[must_use]
    pub fn leftovers(&self) -> HostLeftovers {
        HostLeftovers {
            operation_lock: (self.holds_operation_lock() || self.may_have_left_file(LockKind::Op))
                .then_some(self.lock_release),
            pool_claim: (self.held_comment(LockKind::Pool).is_some()
                || self.may_have_left_file(LockKind::Pool))
            .then_some(self.pool_release),
            test_repos: self.test_repos,
            installed: self.installed.iter().cloned().collect(),
            applied: self.applied.clone(),
            prepared: self.prepared.iter().cloned().collect(),
        }
    }

    /// Installs the interactive command-timeout prompt applied by the next
    /// [`connect`](Target::connect): the REPL wires a
    /// [`Prompter`](crate::prompter::Prompter)-backed one so a stuck command asks whether
    /// to keep waiting; headless callers (`mtui-mcp`) leave it unset and a timeout aborts
    /// immediately.
    pub fn set_timeout_prompt(&mut self, prompt: crate::connection::TimeoutPrompt) {
        self.timeout_prompt = Some(prompt);
    }

    /// Whether an interactive command-timeout prompt is installed (test seam for
    /// the [`HostsGroup::set_prompter`](crate::HostsGroup::set_prompter) /
    /// [`Session`] push-down).
    #[cfg(test)]
    #[must_use]
    fn has_timeout_prompt(&self) -> bool {
        self.timeout_prompt.is_some()
    }

    /// Queries the installed versions of the tracked packages and records them as each
    /// package's `current` check: [`VersionCheck::NotInstalled`] when the query ran and
    /// found it missing, [`VersionCheck::NotChecked`] when it never answered for it. A
    /// no-op when no packages are tracked; only meaningful for an
    /// [`Enabled`](TargetState::Enabled) host, as other states never touch a live
    /// connection.
    pub async fn query_versions(&mut self) {
        let names: Vec<String> = self.packages.iter().map(|p| p.name.clone()).collect();
        if names.is_empty() {
            return;
        }
        let versions = PackageQuerier::new(self).versions(&names).await;
        for pkg in &mut self.packages {
            let check = match versions.get(&pkg.name) {
                Some(v) => VersionCheck::from(v.clone()),
                None => VersionCheck::NotChecked,
            };
            pkg.set_current_check(check);
        }
    }

    /// Appends a history entry to the remote `/var/log/mtui.log`, on **enabled** hosts
    /// only: one `timestamp:user:field1:field2…\n` line (Unix-epoch seconds,
    /// `config.session_user`, then the colon-joined `fields`). The wire format is shared
    /// with every other mtui on the fleet, including older releases, and read back by
    /// `list_history`, so it is preserved byte-for-byte.
    ///
    /// Only the new line is sent, via [`sftp_append`](Connection::sftp_append) (append at
    /// end-of-file, create if missing): O(1) per entry, and concurrent writers do not
    /// clobber one another's entries.
    ///
    /// Best-effort: a write failure (read-only or full remote fs, unconnected host) is
    /// logged and swallowed so a bookkeeping write never aborts the operation it records.
    pub async fn add_history(&mut self, fields: &[String]) {
        // Before the write: an abort during it must not add the row again.
        self.unwritten_row = None;
        if self.state != TargetState::Enabled {
            return;
        }
        let hostname = self.hostname.clone();
        let user = self.config.session_user.clone();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let line = format!("{now}:{user}:{}\n", fields.join(":"));

        let Some(conn) = self.connection.as_mut() else {
            tracing::error!(host = %hostname, "add_history on unconnected target");
            return;
        };
        let path = std::path::Path::new("/var/log/mtui.log");
        if let Err(e) = conn.sftp_append(path, line.as_bytes()).await {
            tracing::warn!(host = %hostname, error = %e, "failed to write history entry");
        }
    }

    /// Establishes the SSH transport for this target and parses its system.
    ///
    /// Builds an [`SshConnection`] from the host/port/timeout/policy resolved at
    /// construction, builds the two remote locks over it, runs the connect-time lock check
    /// (`check_stale_lock`) concurrently with parsing the system/product
    /// ([`parse_system`]), then queries installed package versions
    /// ([`Target::query_versions`]). If a connection
    /// is already attached (e.g. a test-injected
    /// [`MockConnection`](crate::MockConnection)), only the dial and lock building are
    /// skipped, so the whole flow is testable offline.
    ///
    /// A transient SFTP failure in `parse_system` is retried a few times; if it still
    /// fails, `connect()` returns the error so the caller drops the host (unlike
    /// [`reload_system`](Target::reload_system), which degrades to the sentinel because
    /// the host is already a live group member).
    ///
    /// # Errors
    ///
    /// Propagates [`HostError::Connect`] / [`HostError::Auth`] from
    /// [`SshConnection::connect`] when the host is unreachable or auth fails.
    /// When the system cannot be parsed after the retry budget is exhausted,
    /// the last [`parse_system`] error comes back as
    /// [`HostError::ProductsUnreadable`], or as it is when the SSH link is down
    /// by then: that host is gone, whatever its products.
    pub async fn connect(&mut self) -> Result<()> {
        self.dial().await?;

        // The lock check and the system parse touch independent state over separate
        // connections, so their round trips overlap. Both run whether the connection
        // was just dialed or already attached (a re-`connect()` still picks up the real
        // system rather than the `unknown` sentinel).
        let lock_check = check_stale_lock(self.lock.as_mut(), &self.hostname);
        let parse = async {
            match self.connection.as_deref_mut() {
                Some(conn) => match parse_with_retries(conn, &self.hostname).await {
                    Err(e) if conn.is_active() => Err(HostError::ProductsUnreadable(Box::new(e))),
                    parsed => parsed.map(Some),
                },
                None => Ok(None),
            }
        };
        let ((), parsed) = tokio::join!(lock_check, parse);
        if let Some((system, transactional)) = parsed? {
            self.set_system(system, transactional);
        }
        self.query_versions().await;

        Ok(())
    }

    /// Establishes the SSH transport and builds the two remote locks over it,
    /// with one connect attempt and nothing else: no lock check, no system
    /// parse, no version query. A no-op when a connection is already attached.
    ///
    /// For callers that only read the locks (the `list_refhosts --free`
    /// survey); a session member needs [`connect`](Self::connect).
    ///
    /// # Errors
    ///
    /// [`HostError::Connect`] / [`HostError::Auth`] from
    /// [`SshConnection::connect`] when the host is unreachable or auth fails.
    pub async fn dial(&mut self) -> Result<()> {
        if self.connection.is_none() {
            tracing::info!(host = %self.hostname, "connecting");
            let port = self.port.parse::<u16>().unwrap_or(0);
            let conn = SshConnection::connect(
                self.host.clone(),
                port,
                self.policy,
                self.connect_timeout,
                self.timeout,
                None,
            )
            .await
            .inspect_err(|e| {
                tracing::error!(host = %self.hostname, error = %e, "connecting to target failed");
            })?;
            // Wire the interactive command-timeout prompt when supplied (REPL); headless
            // targets leave it unset.
            let conn = match &self.timeout_prompt {
                Some(prompt) => conn.with_timeout_prompt(prompt.clone()),
                None => conn,
            };
            let (base, poll) = self.reboot_budget();
            let conn = conn.with_reboot_budget(base, poll);
            self.attach(Box::new(conn));
        } else {
            tracing::debug!(host = %self.hostname, "already connected; skipping re-dial");
        }
        Ok(())
    }

    /// Runs `command` on the host, gated by [`TargetState`].
    ///
    /// [`Enabled`](TargetState::Enabled) delegates to [`Connection::run`] and records the
    /// [`CommandLog`]; a [`HostError::Timeout`] and **any** other connection error is
    /// logged and recorded with the `-1` exit-code sentinel, never propagated, so one bad
    /// host never aborts a group fan-out. [`Disabled`](TargetState::Disabled) records an
    /// empty entry and does nothing else.
    ///
    /// Returns whether the command may have reached the host.
    async fn run(&mut self, command: &str) -> bool {
        let (log, sent) = match self.state {
            TargetState::Enabled => self.execute(command).await,
            TargetState::Disabled => (CommandLog::new("", "", "", 0, 0), false),
        };
        self.out.push(log);
        sent
    }

    /// [`run`](Self::run) that lets `note` record what the command may leave on the
    /// host before it is sent, for an abort that drops the run. The records are put
    /// back when the command was never sent. Returns what `run` does.
    async fn run_recorded(&mut self, command: &str, note: impl FnOnce(&mut Self)) -> bool {
        let earlier = (
            self.installed.clone(),
            self.prepared.clone(),
            self.applied.clone(),
            self.build_staged,
            self.unwritten_row.clone(),
        );
        note(self);
        let sent = self.run(command).await;
        if !sent {
            (
                self.installed,
                self.prepared,
                self.applied,
                self.build_staged,
                self.unwritten_row,
            ) = earlier;
        }
        sent
    }

    /// Runs `command` like [`run`](Self::run) on an enabled host but records
    /// nothing in the host log, so neither `show_log` nor `export` sees it.
    ///
    /// Bounded by `limit` of wall-clock time; `None` when no answer came in
    /// time, and the remote command may then still be running. The no-output
    /// timeout is raised above `limit` for the run, so the interactive
    /// timeout prompt never interrupts it.
    pub(crate) async fn run_unlogged(
        &mut self,
        command: &str,
        limit: std::time::Duration,
    ) -> Option<CommandLog> {
        let configured = self.timeout;
        let raised = configured.max(CommandTimeout::new(
            limit + std::time::Duration::from_secs(5),
        ));
        if let Some(conn) = self.connection.as_mut() {
            conn.set_command_timeout(raised);
        }
        let log = tokio::time::timeout(limit, self.execute(command))
            .await
            .ok()
            .map(|(log, _)| log);
        if let Some(conn) = self.connection.as_mut() {
            conn.set_command_timeout(configured);
        }
        log
    }

    /// Runs `command` over the connection; a [`HostError::Timeout`] and
    /// **any** other connection error is logged and returned with the `-1`
    /// exit-code sentinel, never propagated. The flag is `false` when the
    /// command certainly never reached the host.
    async fn execute(&mut self, command: &str) -> (CommandLog, bool) {
        // The command may embed repository credentials: it runs as
        // given, but only masked copies are stored and logged.
        let stored = sanitize_urls_in_text(command);
        let shown = one_line(&sanitize_text(command), None);
        let dispatched = tokio::time::Instant::now();
        // Whole seconds since dispatch, like the SSH path's runtime.
        let waited = || i64::try_from(dispatched.elapsed().as_secs()).unwrap_or(i64::MAX);
        let stamped = std::time::SystemTime::now();
        tracing::debug!(host = %self.hostname, command = %shown, "running");
        match self.connection.as_mut() {
            Some(conn) => match conn.run(command).await {
                Ok(log) => (log.with_urls_masked(), true),
                Err(HostError::Timeout { .. }) => {
                    tracing::error!(
                        host = %self.hostname, command = %shown, "command timed out"
                    );
                    let log = CommandLog::new(stored, "", "", -1, waited())
                        .with_flags(false, true)
                        .with_started(stamped);
                    (log, true)
                }
                Err(e) => {
                    tracing::error!(
                        host = %self.hostname, command = %shown,
                        error = %one_line(&sanitize_text(&e.to_string()), None),
                        "failed to run command"
                    );
                    let log = CommandLog::new(stored, "", "", -1, waited()).with_started(stamped);
                    (log, !matches!(e, HostError::ReconnectFailed { .. }))
                }
            },
            None => {
                tracing::error!(
                    host = %self.hostname, command = %shown,
                    "run on unconnected target"
                );
                let log = CommandLog::new(stored, "", "", -1, 0).with_started(stamped);
                (log, false)
            }
        }
    }

    /// The last command that was run, or `""` when the log is empty.
    #[must_use]
    pub fn lastin(&self) -> &str {
        self.out.last().map_or("", |e| e.command.as_str())
    }

    /// The last command's stdout, or `""` when the log is empty.
    #[must_use]
    pub fn lastout(&self) -> &str {
        self.out.last().map_or("", |e| e.stdout.as_str())
    }

    /// The last command's stderr, or `""` when the log is empty.
    #[must_use]
    pub fn lasterr(&self) -> &str {
        self.out.last().map_or("", |e| e.stderr.as_str())
    }

    /// The last command's exit code, or `None` when the log is empty.
    #[must_use]
    pub fn lastexit(&self) -> Option<i16> {
        self.out.last().map(|e| e.exitcode)
    }

    /// The outcome of the last SFTP upload: `Some(Ok(()))` on success,
    /// `Some(Err(reason))` for a per-host failure, `None` when skipped
    /// ([`Disabled`](TargetState::Disabled)) or not yet attempted. The `put` command
    /// aggregates these across the group.
    #[must_use]
    pub fn last_upload(&self) -> Option<&std::result::Result<(), String>> {
        self.last_upload.as_ref()
    }

    /// The outcome of the last SFTP download, encoded like
    /// [`last_upload`](Self::last_upload); the `get` command aggregates these across the
    /// group.
    #[must_use]
    pub fn last_download(&self) -> Option<&std::result::Result<(), String>> {
        self.last_download.as_ref()
    }

    /// The outcome of the last repo change fanned out via
    /// [`RepoManager::run_zypper`], or `None` when none was attempted.
    ///
    /// Same `Some`/`None` encoding as [`last_upload`](Self::last_upload), with
    /// the `Ok` carrying a [`RepoOutcome`]. Unlike
    /// [`lasterr`](Self::lasterr) / [`lastexit`](Self::lastexit) — which report
    /// only the *last* command of the multi-command zypper run and so mask an
    /// earlier `ar`/`rr` failure behind the trailing `ref` — this aggregates the
    /// whole run into a single verdict. The `set_repo` command aggregates these
    /// across the group.
    #[must_use]
    pub fn last_repo(&self) -> Option<&std::result::Result<RepoOutcome, RepoFailure>> {
        self.last_repo.as_ref()
    }

    /// Records the outcome of a repo change run, called by [`RepoManager::run_zypper`]
    /// once per host so [`last_repo`](Self::last_repo) reflects the whole run rather than
    /// the trailing `ref`.
    fn set_last_repo(&mut self, outcome: std::result::Result<RepoOutcome, RepoFailure>) {
        self.last_repo = Some(outcome);
    }

    /// Uploads a local file over SFTP, gated by [`TargetState`]; a transfer error is
    /// logged, not propagated, and [`Disabled`](TargetState::Disabled) does nothing.
    async fn sftp_put(&mut self, local: &Path, remote: &Path) {
        let outcome = match self.upload_target() {
            Ok(conn) => conn.sftp_put(local, remote).await,
            Err(_) => return,
        };
        self.record_upload(local, outcome);
    }

    /// Uploads already-read bytes to `remote` over SFTP, gated by [`TargetState`].
    ///
    /// The read-once counterpart of [`sftp_put`](Self::sftp_put) with the same failure
    /// semantics. The outcome is recorded into [`last_upload`](Self::last_upload) and also
    /// *returned*, so map-returning fan-outs ([`HostsGroup::sftp_put_bytes`]) can
    /// attribute per host without the stale-prone `last_*` state: `None` means not
    /// attempted (disabled), `Some(Err)` unconnected or a transfer error.
    ///
    /// [`HostsGroup::sftp_put_bytes`]: super::HostsGroup::sftp_put_bytes
    pub(crate) async fn sftp_put_bytes(
        &mut self,
        data: &[u8],
        remote: &Path,
    ) -> Option<std::result::Result<(), String>> {
        let sent = std::time::SystemTime::now();
        let outcome = match self.upload_target() {
            Ok(conn) => conn.sftp_put_bytes(data, remote).await,
            Err(skipped) => return skipped,
        };
        if outcome.is_ok()
            && let Some(upload) = Upload::of(&remote.to_string_lossy(), data)
        {
            self.out
                .push(CommandLog::uploaded(upload).with_started(sent));
        }
        self.record_upload(remote, outcome)
    }

    /// The live connection an upload may use, or the outcome to report when none may:
    /// `None` for a [`Disabled`](TargetState::Disabled) host (so `put` treats it as
    /// skipped rather than replaying an earlier outcome), `Some(Err)` for an unconnected
    /// one.
    fn upload_target(
        &mut self,
    ) -> std::result::Result<&mut Box<dyn Connection>, Option<std::result::Result<(), String>>>
    {
        if self.state == TargetState::Disabled {
            self.last_upload = None;
            return Err(None);
        }
        match self.connection.as_mut() {
            Some(conn) => Ok(conn),
            None => {
                tracing::error!(host = %self.hostname, "sftp_put on unconnected target");
                self.last_upload = Some(Err("not connected".into()));
                Err(self.last_upload.clone())
            }
        }
    }

    /// Records an upload's outcome in [`last_upload`](Self::last_upload) and
    /// returns it; `at` names the path in the failure log.
    fn record_upload(
        &mut self,
        at: &Path,
        outcome: Result<()>,
    ) -> Option<std::result::Result<(), String>> {
        self.last_upload = match outcome {
            Ok(()) => Some(Ok(())),
            Err(e) => {
                tracing::error!(
                    host = %self.hostname, path = %at.display(), error = %e,
                    "failed to send"
                );
                Some(Err(e.to_string()))
            }
        };
        self.last_upload.clone()
    }

    /// Downloads a file (or folder) from the host over SFTP, gated by [`TargetState`].
    ///
    /// A `remote` with a trailing `/` fetches a folder via
    /// [`Connection::sftp_get_folder`] into `local/`; otherwise a single file via
    /// [`Connection::sftp_get`] into `local.{hostname}` (the per-host suffix is a
    /// workflow contract so a parallel fan-out never clobbers one local dir). A transfer
    /// error is logged, not propagated.
    pub async fn sftp_get(&mut self, remote: &str, local: &Path) {
        let is_folder = remote.ends_with('/');
        let remote_path = PathBuf::from(remote);
        let local_target = if is_folder {
            PathBuf::from(format!("{}/", local.display()))
        } else {
            PathBuf::from(format!("{}.{}", local.display(), self.hostname))
        };

        match self.state {
            TargetState::Enabled => {
                let Some(conn) = self.connection.as_mut() else {
                    tracing::error!(host = %self.hostname, "sftp_get on unconnected target");
                    self.last_download = Some(Err("not connected".into()));
                    return;
                };
                let res = if is_folder {
                    conn.sftp_get_folder(&remote_path, &local_target).await
                } else {
                    conn.sftp_get(&remote_path, &local_target).await
                };
                self.last_download = match res {
                    Ok(()) => Some(Ok(())),
                    Err(e) => {
                        tracing::error!(
                            host = %self.hostname, remote = %remote, error = %e,
                            "failed to get"
                        );
                        Some(Err(e.to_string()))
                    }
                };
            }
            // `None` (not attempted) so the `get` aggregation treats a disabled
            // host as skipped rather than replaying an earlier outcome.
            TargetState::Disabled => self.last_download = None,
        }
    }

    /// Reads `remote` into memory over SFTP, gated by [`TargetState`], retaining at most
    /// `max_bytes` (`0` = unlimited) and reporting the file size and whether it was cut.
    ///
    /// The in-band counterpart of [`sftp_get`](Self::sftp_get): bytes are returned
    /// instead of landing in a local file. `None` means not attempted
    /// ([`Disabled`](TargetState::Disabled)); `Some(Err)` an unconnected target or a
    /// transfer failure. Deliberately does **not** record into `last_download`, whose
    /// never-cleared entries misattribute stale outcomes across commands.
    pub async fn sftp_read_capped(
        &mut self,
        remote: &Path,
        max_bytes: usize,
    ) -> Option<std::result::Result<SftpRead, String>> {
        match self.state {
            TargetState::Enabled => {
                let Some(conn) = self.connection.as_mut() else {
                    tracing::error!(host = %self.hostname, "sftp_read on unconnected target");
                    return Some(Err("not connected".into()));
                };
                match conn.sftp_read_capped(remote, max_bytes).await {
                    Ok(read) => Some(Ok(read)),
                    Err(e) => {
                        tracing::error!(
                            host = %self.hostname, remote = %remote.display(), error = %e,
                            "failed to read"
                        );
                        Some(Err(e.to_string()))
                    }
                }
            }
            TargetState::Disabled => None,
        }
    }

    /// Opens an interactive PTY shell on the host, gated by [`TargetState`].
    ///
    /// An [`Enabled`](TargetState::Enabled) target delegates to [`Connection::shell`] and
    /// returns the [`ShellChannel`] (a transport duplex; the local terminal bridge is a
    /// CLI concern); a spawn failure is logged and swallowed as `None`, so one bad host
    /// never aborts a sequential fan-out. [`Disabled`](TargetState::Disabled) returns
    /// `None`. Available only with the `shell` feature.
    #[cfg(feature = "shell")]
    pub async fn shell(&mut self, cols: u32, rows: u32) -> Option<Box<dyn ShellChannel>> {
        match self.state {
            TargetState::Enabled => {
                tracing::debug!(host = %self.hostname, "spawning shell");
                let Some(conn) = self.connection.as_mut() else {
                    tracing::error!(host = %self.hostname, "shell on unconnected target");
                    return None;
                };
                match conn.shell(cols, rows).await {
                    Ok(channel) => Some(channel),
                    Err(e) => {
                        tracing::error!(
                            host = %self.hostname, error = %e,
                            "failed to spawn shell"
                        );
                        None
                    }
                }
            }
            TargetState::Disabled => None,
        }
    }
}

/// Splits `host[:port]` into `(host, port)` on the first `:`.
/// A missing port yields an empty string.
fn split_host_port(hostname: &str) -> (String, String) {
    match hostname.split_once(':') {
        Some((h, p)) => (h.to_owned(), p.to_owned()),
        None => (hostname.to_owned(), String::new()),
    }
}

/// Runs the connect-time check on the operation lock: if a prior session holds it,
/// reap it when old enough ([`TargetLock::reap_if_stale`]), otherwise warn who holds
/// it. Independent of the session RRID (the pool lock's concern).
///
/// Best-effort: a transport error is logged and swallowed, since an unreadable lock
/// must not block the host. A no-op without a lock (not connected).
async fn check_stale_lock(lock: Option<&mut TargetLock>, hostname: &str) {
    let Some(lock) = lock else {
        return;
    };
    match lock.is_locked().await {
        Ok(false) => {}
        Ok(true) => match lock.reap_if_stale().await {
            Ok(true) => {} // reaped; `reap_if_stale` already warned.
            Ok(false) => match lock.locked_by_msg().await {
                Ok(msg) => tracing::warn!("{msg}"),
                Err(e) => tracing::warn!(
                    host = %hostname, error = %e,
                    "connect: reading lock owner failed"
                ),
            },
            Err(e) => tracing::warn!(
                host = %hostname, error = %e,
                "connect: stale-lock reap failed"
            ),
        },
        Err(e) => tracing::warn!(
            host = %hostname, error = %e,
            "connect: lock check failed"
        ),
    }
}

/// Parses the host's system/product over `conn`, retrying a transient failure.
///
/// `parse_system` already resolves the non-SUSE branch internally, so an `Err` is
/// unexpected: in practice a transient SFTP timeout on a fresh session, which would
/// otherwise leave the host `unknown--` for the whole session. A persistent failure
/// propagates and the caller drops the host: with no system there is no seed and no
/// doer/repo resolution.
async fn parse_with_retries(
    conn: &mut dyn Connection,
    hostname: &str,
) -> Result<(System, Transactional)> {
    const PARSE_RETRIES: u32 = 3;
    let mut attempt = 0;
    loop {
        match parsers::parse_system(conn).await {
            Ok(parsed) => return Ok(parsed),
            Err(e) if attempt < PARSE_RETRIES => {
                attempt += 1;
                tracing::warn!(
                    host = %hostname, error = %e, attempt,
                    "connect: system parse failed; retrying"
                );
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            Err(e) => {
                tracing::error!(
                    host = %hostname, error = %e, attempts = attempt + 1,
                    "connect: system parse failed after retries; dropping host"
                );
                return Err(e);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connection::MockConnection;
    use crate::connection::MockSftpOp;
    use crate::target::test_support::{cfg, enabled_with};

    // --- construction / defaults -------------------------------------------

    #[test]
    fn new_uses_expected_defaults() {
        let t = Target::new(&cfg(), "test-host.example.com", TargetState::Enabled);
        assert_eq!(t.hostname(), "test-host.example.com");
        assert_eq!(t.host, "test-host.example.com");
        assert_eq!(t.port, "");
        assert_eq!(t.state(), TargetState::Enabled);
        assert!(t.connection.is_none());
        assert!(t.out().is_empty());
    }

    #[test]
    fn new_splits_host_and_port() {
        let t = Target::new(&cfg(), "test-host.example.com:2222", TargetState::Enabled);
        assert_eq!(t.host, "test-host.example.com");
        assert_eq!(t.port, "2222");
        assert_eq!(t.hostname(), "test-host.example.com:2222");
    }

    #[test]
    fn timeout_defaults_from_config() {
        let mut c = cfg();
        c.connection_timeout = 600;
        let t = Target::new(&c, "h.example.com", TargetState::Enabled);
        assert_eq!(t.timeout, CommandTimeout::from_secs(600));
    }

    #[test]
    fn set_timeout_updates_reported_seconds() {
        let mut t = Target::new(&cfg(), "h.example.com", TargetState::Enabled);
        t.set_timeout(NonZeroU64::new(120).unwrap());
        assert_eq!(t.timeout_secs(), 120);
    }

    #[tokio::test]
    async fn set_timeout_reaches_the_live_connection() {
        // A timeout set after dialling must move the live connection's
        // window, not just the stored value the next connect would use.
        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        t.set_timeout(NonZeroU64::new(42).unwrap());
        assert_eq!(t.timeout_secs(), 42);
        assert_eq!(handle.command_timeout(), std::time::Duration::from_secs(42));
    }

    #[test]
    fn set_state_switches_gate() {
        let mut t = Target::new(&cfg(), "h.example.com", TargetState::Enabled);
        t.set_state(TargetState::Disabled);
        assert_eq!(t.state(), TargetState::Disabled);
    }

    #[tokio::test]
    async fn reload_system_reparses_over_live_connection() {
        // A SUSE host whose product XML parses to SLES 15-SP5.
        let prod = br#"<product><name>SLES</name><baseversion>15</baseversion><patchlevel>5</patchlevel><arch>x86_64</arch></product>"#;
        let conn = MockConnection::new("h1")
            .with_listing("/etc/products.d", ["SLES.prod"])
            .with_link("/etc/products.d/baseproduct", "SLES.prod")
            .with_file("/etc/products.d/SLES.prod", prod.to_vec());
        let mut t = enabled_with(conn);
        // Starts with the `unknown` placeholder before any parse.
        assert_eq!(t.system().get_base().name, "unknown");

        t.reload_system().await.unwrap();

        assert_eq!(t.system().get_base().name, "SLES");
        assert_eq!(t.system().get_base().version, "15-SP5");
    }

    #[tokio::test]
    async fn reload_system_on_unconnected_errors_and_keeps_the_system() {
        let mut t = Target::new(&cfg(), "h.example.com", TargetState::Enabled);
        let err = t.reload_system().await.unwrap_err();
        assert!(matches!(err, HostError::Connect { .. }), "{err:?}");
        assert_eq!(t.system().get_base().name, "unknown");
    }

    // --- run() state machine ------------------------------------------------

    #[tokio::test]
    async fn run_enabled_executes_and_records() {
        let conn = MockConnection::new("test-host.example.com").with_response(
            "echo hello",
            CommandLog::new("echo hello", "output", "", 0, 3),
        );
        let mut t = enabled_with(conn);

        t.run("echo hello").await;

        assert_eq!(t.lastin(), "echo hello");
        assert_eq!(t.lastout(), "output");
        assert_eq!(t.lastexit(), Some(0));
    }

    #[tokio::test]
    async fn run_disabled_does_not_execute() {
        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let mut t = Target::with_connection("h1", TargetState::Disabled, Box::new(conn));

        t.run("some command").await;

        assert!(
            handle.commands().is_empty(),
            "disabled must not issue commands"
        );
        assert_eq!(t.lastin(), "");
        assert_eq!(t.lastout(), "");
        assert_eq!(t.lastexit(), Some(0));
    }

    #[tokio::test]
    async fn run_timeout_yields_exit_minus_one() {
        let conn = MockConnection::new("h1").with_timeout("sleep 999");
        let mut t = enabled_with(conn);

        t.run("sleep 999").await;

        assert_eq!(t.lastexit(), Some(-1));
        assert_eq!(t.lastin(), "sleep 999");
    }

    #[tokio::test]
    async fn run_on_unconnected_target_records_minus_one() {
        let mut t = Target::new(&cfg(), "h1", TargetState::Enabled);

        t.run("echo hi").await;

        assert_eq!(t.lastexit(), Some(-1));
        assert_eq!(t.out()[0].runtime, 0, "nothing was dispatched to wait on");
    }

    /// A command that times out or fails records the wait as its runtime.
    /// Mutation caught: either arm's `waited()` put back to `0`.
    #[tokio::test(start_paused = true)]
    async fn a_failed_run_records_the_wait_as_runtime() {
        let delayed =
            || MockConnection::new("h1").with_run_delay(std::time::Duration::from_secs(7));
        for (conn, timed_out) in [
            (delayed().with_timeout("c"), true),
            (delayed().with_run_error("c"), false),
        ] {
            let mut t = enabled_with(conn);
            t.run("c").await;
            let entry = &t.out()[0];
            assert_eq!(entry.runtime, 7, "timed out: {timed_out}");
            assert_eq!(entry.timed_out, timed_out);
            assert_eq!(t.lastexit(), Some(-1));
        }
    }

    #[tokio::test]
    async fn a_synthesised_entry_is_stamped_at_dispatch() {
        for mut t in [
            enabled_with(MockConnection::new("h1").with_timeout("sleep 999")),
            Target::new(&cfg(), "h1", TargetState::Enabled),
        ] {
            let before = std::time::SystemTime::now();
            t.run("sleep 999").await;
            let after = std::time::SystemTime::now();
            let stamped = t.out()[0].started.expect("a synthesised log is stamped");
            assert!(before <= stamped && stamped <= after);
            assert_eq!(t.lastexit(), Some(-1));
        }
    }

    #[tokio::test]
    async fn run_keeps_the_connections_stamp() {
        use std::time::{Duration, UNIX_EPOCH};
        let at = UNIX_EPOCH + Duration::from_millis(1_797_071_467_412);
        let scripted = CommandLog::new("a", "out\n", "", 0, 4).with_started(at);
        let mut t = enabled_with(MockConnection::new("h1").with_response("a", scripted));
        t.run("a").await;
        assert_eq!(t.out()[0].started, Some(at));

        let mut t = enabled_with(MockConnection::new("h1"));
        t.run("missing").await;
        assert_eq!(t.out()[0].started, None);
    }

    #[tokio::test]
    async fn a_failed_run_is_stamped_at_dispatch() {
        let mut t = enabled_with(MockConnection::new("h1").with_run_error("boom"));
        let before = std::time::SystemTime::now();
        t.run("boom").await;
        let after = std::time::SystemTime::now();
        let stamped = t.out()[0].started.expect("a failed run is stamped");
        assert!(before <= stamped && stamped <= after);
        assert_eq!(t.lastexit(), Some(-1));
    }

    mod credential_masking {
        use super::*;
        use crate::target::test_support::capture_events;

        const URL: &str = "https://audituser:MTUI_SECRET_CANARY@repo.example/r/";

        fn assert_masked(what: &str, text: &str) {
            assert!(
                !text.contains("MTUI_SECRET_CANARY") && !text.contains("audituser"),
                "{what} leaked repository credentials"
            );
        }

        #[tokio::test]
        async fn timed_out_command_is_logged_and_stored_masked() {
            let cmd = format!("zypper rr {URL}");
            let conn = MockConnection::new("h1").with_timeout(cmd.clone());
            let handle = conn.clone();
            let mut t = enabled_with(conn);

            let events = capture_events(async {
                t.run(&cmd).await;
            })
            .await;

            assert!(
                events.contains("command timed out"),
                "the timeout event was not captured; the secrecy assertions would be vacuous"
            );
            assert_masked("tracing events", &events);
            assert_masked("stored command", t.lastin());
            assert!(t.lastin().starts_with("zypper rr https://***@repo.example"));
            assert_eq!(t.lastexit(), Some(-1));
            assert!(
                t.out().last().expect("logged").timed_out,
                "timeout must set the flag"
            );
            assert_eq!(handle.commands(), [cmd], "the host still got the real URL");
        }

        #[tokio::test]
        async fn unconnected_run_is_logged_and_stored_masked() {
            let mut t = Target::new(&cfg(), "h1", TargetState::Enabled);

            let events = capture_events(async {
                t.run(&format!("zypper rr {URL}")).await;
            })
            .await;

            assert!(
                events.contains("run on unconnected target"),
                "the event was not captured; the secrecy assertions would be vacuous"
            );
            assert_masked("tracing events", &events);
            assert_masked("stored command", t.lastin());
            assert_eq!(t.lastexit(), Some(-1));
        }

        #[tokio::test]
        async fn failed_command_is_logged_and_stored_masked() {
            let cmd = format!("zypper rr {URL}");
            let mut t = enabled_with(MockConnection::new("h1").with_run_error(cmd.clone()));

            let events = capture_events(async {
                t.run(&cmd).await;
            })
            .await;

            assert!(
                events.contains("failed to run command"),
                "the event was not captured; the secrecy assertions would be vacuous"
            );
            assert_masked("tracing events", &events);
            assert_masked("stored command", t.lastin());
            assert!(t.lastin().starts_with("zypper rr https://***@repo.example"));
            assert_eq!(t.lastexit(), Some(-1));
        }

        /// The stored text feeds quotes and exports, so only the log lines are
        /// cleaned; it still masks the userinfo a terminal shows.
        #[tokio::test]
        async fn a_hostile_command_is_logged_as_one_clean_line_and_stored_masked() {
            const HOSTILE: &str =
                "a\nb\u{1b}[2Jc\u{202e}d\te https://alice:s3cret\u{1b}[m@h.example/r";
            const SHOWN: &str = "a bcd e https://***@h.example/r";
            // Longer than any limit: package lists are long, and the log line is not cut.
            let tail = " pkg".repeat(mtui_types::sanitize::MESSAGE_LIMIT);
            let (command, shown) = (format!("{HOSTILE}{tail}"), format!("{SHOWN}{tail}"));
            let host = "host=test-host.example.com";
            // The error names the mock's host, so a hostile one makes the error hostile.
            let mock = || MockConnection::new(HOSTILE);
            let reason = HostError::Transport {
                host: SHOWN.to_owned(),
                reason: "mock transport error".to_owned(),
            };
            for (mut t, last) in [
                (
                    enabled_with(mock().with_timeout(command.clone())),
                    format!(" message=command timed out {host} command={shown}"),
                ),
                (
                    enabled_with(mock().with_run_error(command.clone())),
                    format!(" message=failed to run command {host} command={shown} error={reason}"),
                ),
                (
                    Target::new(&cfg(), "test-host.example.com", TargetState::Enabled),
                    format!(" message=run on unconnected target {host} command={shown}"),
                ),
            ] {
                let events = capture_events(async {
                    t.run(&command).await;
                })
                .await;
                assert_eq!(
                    events,
                    format!(" message=running {host} command={shown}\n{last}")
                );
                assert_eq!(t.lastin(), command.replace("alice:s3cret\u{1b}[m", "***"));
            }
        }

        #[tokio::test]
        async fn output_without_urls_is_stored_untouched() {
            let conn = MockConnection::new("h1").with_response(
                "ls",
                CommandLog::new("ls", "user@host: ok\n", "warn: a@b\n", 2, 1),
            );
            let mut t = enabled_with(conn);

            t.run("ls").await;

            assert_eq!(
                (t.lastin(), t.lastout(), t.lasterr(), t.lastexit()),
                ("ls", "user@host: ok\n", "warn: a@b\n", Some(2))
            );
        }
    }

    // --- last* accessors ----------------------------------------------------

    #[test]
    fn last_methods_empty_log() {
        let t = Target::new(&cfg(), "h1", TargetState::Enabled);
        assert_eq!(t.lastin(), "");
        assert_eq!(t.lastout(), "");
        assert_eq!(t.lasterr(), "");
        assert_eq!(t.lastexit(), None);
    }

    #[tokio::test]
    async fn last_methods_with_output() {
        let conn = MockConnection::new("h1").with_response(
            "ls -la",
            CommandLog::new("ls -la", "file1\nfile2\n", "warning\n", 0, 5),
        );
        let mut t = enabled_with(conn);

        t.run("ls -la").await;

        assert_eq!(t.lastin(), "ls -la");
        assert!(t.lastout().contains("file1"));
        assert!(t.lasterr().contains("warning"));
        assert_eq!(t.lastexit(), Some(0));
    }

    // --- sftp delegation ----------------------------------------------------

    #[tokio::test]
    async fn sftp_put_enabled_delegates() {
        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let mut t = enabled_with(conn);

        t.sftp_put(Path::new("/local"), Path::new("/remote")).await;

        assert_eq!(
            handle.sftp_ops(),
            vec![MockSftpOp::Put {
                local: PathBuf::from("/local"),
                remote: PathBuf::from("/remote"),
            }]
        );
        assert_eq!(t.last_upload(), Some(&Ok(())));
    }

    #[tokio::test]
    async fn sftp_put_records_failure() {
        let conn = MockConnection::new("h1").with_sftp_put_failure("disk full");
        let mut t = enabled_with(conn);

        t.sftp_put(Path::new("/local"), Path::new("/remote")).await;

        let Some(Err(reason)) = t.last_upload() else {
            panic!("expected recorded failure, got {:?}", t.last_upload());
        };
        assert!(reason.contains("disk full"), "reason was {reason:?}");
    }

    #[tokio::test]
    async fn sftp_put_bytes_records_failure() {
        let conn = MockConnection::new("h1").with_sftp_put_failure("disk full");
        let mut t = enabled_with(conn);

        t.sftp_put_bytes(b"payload", Path::new("/remote")).await;

        let Some(Err(reason)) = t.last_upload() else {
            panic!("expected recorded failure, got {:?}", t.last_upload());
        };
        assert!(reason.contains("disk full"), "reason was {reason:?}");
    }

    #[tokio::test]
    async fn sftp_put_bytes_records_success() {
        let conn = MockConnection::new("h1");
        let mut t = enabled_with(conn);

        t.sftp_put_bytes(b"payload", Path::new("/remote")).await;

        assert_eq!(t.last_upload(), Some(&Ok(())));
    }

    /// Mutations caught: recording an upload that failed, recording past
    /// the record limit, or hashing other bytes than the ones sent.
    #[tokio::test]
    async fn a_sent_upload_is_recorded_in_the_host_log() {
        let mut t = enabled_with(MockConnection::new("h1"));
        t.sftp_put_bytes(b"echo ok\n", Path::new("/tmp/wd/t.sh"))
            .await;
        let entry = t.out().last().expect("an entry");
        assert_eq!(
            entry.upload,
            mtui_types::hostlog::Upload::of("/tmp/wd/t.sh", b"echo ok\n")
        );
        assert!(entry.started.is_some());

        let big = vec![b'x'; mtui_types::hostlog::UPLOAD_RECORD_LIMIT + 1];
        t.sftp_put_bytes(&big, Path::new("/tmp/wd/big")).await;
        let mut bad = enabled_with(MockConnection::new("h2").with_sftp_put_failure("disk full"));
        bad.sftp_put_bytes(b"echo ok\n", Path::new("/tmp/wd/t.sh"))
            .await;
        assert_eq!((t.out().len(), bad.out().len()), (1, 0));
    }

    /// The returned outcome must mirror what is recorded — dropping either
    /// half breaks the REPL aggregation or the MCP map fan-out respectively.
    #[tokio::test]
    async fn sftp_put_bytes_returns_outcome_and_still_records_last_upload() {
        let ok = MockConnection::new("h1");
        let mut t = enabled_with(ok);
        let returned = t.sftp_put_bytes(b"payload", Path::new("/remote")).await;
        assert_eq!(returned, Some(Ok(())));
        assert_eq!(t.last_upload(), Some(&Ok(())));

        let bad = MockConnection::new("h2").with_sftp_put_failure("disk full");
        let mut t2 = enabled_with(bad);
        let returned = t2.sftp_put_bytes(b"payload", Path::new("/remote")).await;
        let Some(Err(reason)) = returned else {
            panic!("expected returned failure, got {returned:?}");
        };
        assert!(reason.contains("disk full"), "reason was {reason:?}");
        assert_eq!(t2.last_upload(), Some(&Err(reason)));
    }

    /// The Disabled arm must return `None` AND issue no transfer — a mutation
    /// to `Some(Ok(()))` would let a map fan-out report "ok" for a host that
    /// received nothing.
    #[tokio::test]
    async fn sftp_put_bytes_disabled_is_none_and_no_op() {
        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let mut t = Target::with_connection("h1", TargetState::Disabled, Box::new(conn));

        let got = t.sftp_put_bytes(b"payload", Path::new("/remote")).await;

        assert_eq!(got, None);
        assert_eq!(t.last_upload(), None);
        assert!(
            handle.sftp_ops().is_empty(),
            "disabled host must not be touched"
        );
    }

    #[tokio::test]
    async fn sftp_read_capped_unlimited_returns_bytes() {
        let conn = MockConnection::new("h1").with_file("/remote/f", b"h1-bytes".to_vec());
        let mut t = enabled_with(conn);

        let got = t.sftp_read_capped(Path::new("/remote/f"), 0).await;

        assert_eq!(got.unwrap().unwrap().bytes, b"h1-bytes");
    }

    #[tokio::test]
    async fn sftp_read_capped_disabled_is_none() {
        let conn = MockConnection::new("h1").with_file("/remote/f", b"h1-bytes".to_vec());
        let mut t = Target::with_connection("h1", TargetState::Disabled, Box::new(conn));

        assert!(
            t.sftp_read_capped(Path::new("/remote/f"), 0)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn sftp_read_capped_missing_file_is_some_err() {
        // No `with_file` seeding: the mock serves SftpNotFound.
        let conn = MockConnection::new("h1");
        let mut t = enabled_with(conn);

        let got = t.sftp_read_capped(Path::new("/no/such/file"), 0).await;

        assert!(
            matches!(got, Some(Err(_))),
            "expected Some(Err), got {got:?}"
        );
    }

    #[tokio::test]
    async fn sftp_read_capped_enabled_returns_outcome() {
        let conn = MockConnection::new("h1").with_file("/remote/f", b"abcdefgh".to_vec());
        let handle = conn.clone();
        let mut t = enabled_with(conn);

        let got = t.sftp_read_capped(Path::new("/remote/f"), 3).await;

        assert_eq!(
            got,
            Some(Ok(SftpRead {
                bytes: b"abc".to_vec(),
                size: 8,
                truncated: true
            }))
        );
        assert_eq!(
            handle.sftp_ops(),
            [MockSftpOp::ReadCapped {
                path: PathBuf::from("/remote/f"),
                max_bytes: 3
            }]
        );
    }

    #[tokio::test]
    async fn sftp_read_capped_disabled_is_none_and_untouched() {
        let conn = MockConnection::new("h1").with_file("/remote/f", b"abc".to_vec());
        let handle = conn.clone();
        let mut t = Target::with_connection("h1", TargetState::Disabled, Box::new(conn));

        assert_eq!(t.sftp_read_capped(Path::new("/remote/f"), 3).await, None);
        assert!(
            handle.sftp_ops().is_empty(),
            "disabled host must not be touched"
        );
    }

    #[tokio::test]
    async fn sftp_read_capped_unconnected_is_some_err() {
        let mut t = Target::new(&cfg(), "h1", TargetState::Enabled);

        let got = t.sftp_read_capped(Path::new("/remote/f"), 3).await;

        let Some(Err(reason)) = got else {
            panic!("expected Some(Err), got {got:?}");
        };
        assert!(reason.contains("not connected"), "reason was {reason:?}");
    }

    #[tokio::test]
    async fn sftp_read_capped_failure_is_attributed_error() {
        let conn = MockConnection::new("h1")
            .with_file("/remote/f", b"abcdef".to_vec())
            .with_size_attr("/remote/f", None);
        let mut t = enabled_with(conn);

        let got = t.sftp_read_capped(Path::new("/remote/f"), 3).await;

        let Some(Err(reason)) = got else {
            panic!("expected Some(Err), got {got:?}");
        };
        assert!(reason.contains("no size"), "reason was {reason:?}");
    }

    /// A capped read must not write `last_download`; a
    /// preseeded outcome from an earlier command has to survive it.
    #[tokio::test]
    async fn sftp_read_capped_does_not_touch_last_download() {
        let conn = MockConnection::new("h1").with_file("/remote/f", b"h1-bytes".to_vec());
        let mut t = enabled_with(conn);
        t.last_download = Some(Err("earlier failure".into()));

        let _ = t.sftp_read_capped(Path::new("/remote/f"), 3).await;

        assert_eq!(t.last_download(), Some(&Err("earlier failure".to_owned())));
    }

    #[tokio::test]
    async fn sftp_put_unconnected_records_failure() {
        let mut t = Target::new(&cfg(), "h1", TargetState::Enabled);

        t.sftp_put(Path::new("/local"), Path::new("/remote")).await;

        let Some(Err(reason)) = t.last_upload() else {
            panic!("expected recorded failure, got {:?}", t.last_upload());
        };
        assert!(reason.contains("not connected"), "reason was {reason:?}");
    }

    #[tokio::test]
    async fn sftp_put_disabled_leaves_upload_unattempted() {
        let conn = MockConnection::new("h1");
        let mut t = Target::with_connection("h1", TargetState::Disabled, Box::new(conn));

        t.sftp_put(Path::new("/local"), Path::new("/remote")).await;

        assert_eq!(t.last_upload(), None);
    }

    #[tokio::test]
    async fn sftp_get_file_uses_hostname_suffix() {
        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let mut t = enabled_with(conn);

        t.sftp_get("/remote/file", Path::new("/local/file")).await;

        assert_eq!(
            handle.sftp_ops(),
            vec![MockSftpOp::Get {
                remote: PathBuf::from("/remote/file"),
                // local suffixed with the full host[:port] hostname.
                local: PathBuf::from("/local/file.test-host.example.com"),
            }]
        );
    }

    #[tokio::test]
    async fn sftp_get_trailing_slash_uses_folder() {
        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let mut t = enabled_with(conn);

        t.sftp_get("/remote/dir/", Path::new("/local")).await;

        assert_eq!(
            handle.sftp_ops(),
            vec![MockSftpOp::GetFolder {
                remote: PathBuf::from("/remote/dir/"),
                local: PathBuf::from("/local/"),
            }]
        );
    }

    #[tokio::test]
    async fn sftp_get_records_success() {
        let conn = MockConnection::new("h1");
        let mut t = enabled_with(conn);

        t.sftp_get("/remote/file", Path::new("/local/file")).await;

        assert_eq!(t.last_download(), Some(&Ok(())));
    }

    #[tokio::test]
    async fn sftp_get_records_failure() {
        let conn = MockConnection::new("h1").failing_sftp_get();
        let mut t = enabled_with(conn);

        t.sftp_get("/remote/file", Path::new("/local/file")).await;

        let Some(Err(reason)) = t.last_download() else {
            panic!("expected recorded failure, got {:?}", t.last_download());
        };
        assert!(reason.contains("sftp_get"), "reason was {reason:?}");
    }

    #[tokio::test]
    async fn sftp_get_folder_records_failure() {
        let conn = MockConnection::new("h1").failing_sftp_get();
        let mut t = enabled_with(conn);

        t.sftp_get("/remote/dir/", Path::new("/local")).await;

        let Some(Err(reason)) = t.last_download() else {
            panic!("expected recorded failure, got {:?}", t.last_download());
        };
        assert!(reason.contains("sftp_get_folder"), "reason was {reason:?}");
    }

    #[tokio::test]
    async fn sftp_get_unconnected_records_failure() {
        let mut t = Target::new(&cfg(), "h1", TargetState::Enabled);

        t.sftp_get("/remote/file", Path::new("/local/file")).await;

        let Some(Err(reason)) = t.last_download() else {
            panic!("expected recorded failure, got {:?}", t.last_download());
        };
        assert!(reason.contains("not connected"), "reason was {reason:?}");
    }

    #[tokio::test]
    async fn sftp_get_disabled_leaves_download_unattempted() {
        let conn = MockConnection::new("h1");
        let mut t = Target::with_connection("h1", TargetState::Disabled, Box::new(conn));

        t.sftp_get("/remote/file", Path::new("/local")).await;

        assert_eq!(t.last_download(), None);
    }

    /// A host disabled since its last transfer must read as skipped, not
    /// replay that transfer's outcome into the next `put`/`get` aggregation.
    #[tokio::test]
    async fn disabling_a_host_clears_its_earlier_transfer_outcomes() {
        let mut t = enabled_with(MockConnection::new("h1"));
        t.sftp_put_bytes(b"payload", Path::new("/remote")).await;
        t.sftp_get("/remote/file", Path::new("/local/file")).await;
        assert_eq!(t.last_upload(), Some(&Ok(())));
        assert_eq!(t.last_download(), Some(&Ok(())));

        t.set_state(TargetState::Disabled);
        t.sftp_put(Path::new("/local"), Path::new("/remote")).await;
        assert_eq!(t.last_upload(), None);
        t.sftp_get("/remote/file", Path::new("/local")).await;
        assert_eq!(t.last_download(), None);

        t.set_state(TargetState::Enabled);
        t.sftp_put_bytes(b"payload", Path::new("/remote")).await;
        t.set_state(TargetState::Disabled);
        assert_eq!(t.sftp_put_bytes(b"x", Path::new("/remote")).await, None);
        assert_eq!(t.last_upload(), None);
    }

    // --- connect() ----------------------------------------------------------

    #[tokio::test]
    async fn connect_is_noop_when_already_connected() {
        // A pre-injected (mock) connection means connect() skips the SSH
        // re-dial, but still attempts the post-connect system parse: a bare
        // mock has no `/etc/products.d` listing or `baseproduct` symlink
        // scripted, so `sftp_listdir` succeeds with an empty listing (SUSE
        // branch) but `resolve_basefile`'s `sftp_readlink` errors (not
        // `SftpNotFound`) and `parse_system` surfaces that — best-effort
        // degrade, `connect()` still returns `Ok` and leaves the `unknown`
        // sentinel (see `connect_parse_failure_leaves_sentinel` for the
        // matching malformed-XML case).
        let mut t = enabled_with(MockConnection::new("test-host.example.com"));
        assert!(t.connection.is_some());
        t.connect().await.expect("noop re-dial");
        assert!(t.connection.is_some());
        assert_eq!(t.system().get_base().name, "unknown");
    }

    #[tokio::test]
    async fn connect_parses_system_over_live_connection() {
        // Same SLES fixture as `reload_system_reparses_over_live_connection`,
        // but scripted through a short-circuited `connect()` (the only way to
        // reach the post-dial parse step without a live socket).
        let prod = br#"<product><name>SLES</name><baseversion>15</baseversion><patchlevel>5</patchlevel><arch>x86_64</arch></product>"#;
        let conn = MockConnection::new("h1")
            .with_listing("/etc/products.d", ["SLES.prod"])
            .with_link("/etc/products.d/baseproduct", "SLES.prod")
            .with_file("/etc/products.d/SLES.prod", prod.to_vec());
        let mut t = enabled_with(conn);
        assert_eq!(t.system().get_base().name, "unknown");

        t.connect().await.expect("connect");

        assert_eq!(t.system().get_base().name, "SLES");
        assert_eq!(t.system().get_base().version, "15-SP5");
    }

    #[tokio::test(start_paused = true)]
    async fn connect_overlaps_the_lock_check_with_the_system_parse() {
        let prod = br#"<product><name>SLES</name><baseversion>15</baseversion><patchlevel>5</patchlevel><arch>x86_64</arch></product>"#;
        let conn = MockConnection::new("h1")
            .with_listing("/etc/products.d", ["SLES.prod"])
            .with_link("/etc/products.d/baseproduct", "SLES.prod")
            .with_file("/etc/products.d/SLES.prod", prod.to_vec())
            .with_sftp_session_delay(std::time::Duration::from_secs(10));
        let mut t = enabled_with(conn);

        let start = tokio::time::Instant::now();
        t.connect().await.expect("connect");
        let elapsed = start.elapsed();

        assert_eq!(t.system().get_base().name, "SLES");
        assert!(
            elapsed >= std::time::Duration::from_secs(10)
                && elapsed < std::time::Duration::from_secs(15),
            "lock check and system parse must overlap, took {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn connect_errors_on_unrecoverable_parse_failure() {
        // A SUSE host whose base product file is present but has malformed XML:
        // `parse_system` surfaces the XML error on every attempt, so `connect()`
        // exhausts its retry budget and propagates the error — the caller drops
        // the host rather than keep an unusable `unknown--` zombie (a
        // parse_system failure is never swallowed).
        let conn = MockConnection::new("h1")
            .with_listing("/etc/products.d", ["SLES.prod"])
            .with_link("/etc/products.d/baseproduct", "SLES.prod")
            .with_file(
                "/etc/products.d/SLES.prod",
                b"<product><name>x</wrong></product>".to_vec(),
            );
        let mut t = enabled_with(conn);

        let err = t.connect().await.expect_err("the base file is malformed");
        assert!(
            matches!(&err, HostError::ProductsUnreadable(e)
                if matches!(&**e, HostError::Sftp { reason, .. }
                    if reason.starts_with("/etc/products.d/SLES.prod: product XML parse error: "))),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn connect_retries_transient_system_parse_failure() {
        // A flaky SFTP session: the first two `/etc/products.d` listdirs time
        // out, the third succeeds. `connect()`'s bounded retry must recover the
        // real system instead of leaving the host permanently `unknown--` (the
        // whale-31 field bug — a single connect-time SFTP timeout stranded the
        // host with no system, so it was never seeded and list_packages showed
        // blanks / spurious refhosts drift).
        let prod = br#"<product><name>SLES</name><baseversion>15</baseversion><patchlevel>6</patchlevel><arch>x86_64</arch></product>"#;
        let conn = MockConnection::new("h1")
            .with_listing("/etc/products.d", ["SLES.prod"])
            .with_link("/etc/products.d/baseproduct", "SLES.prod")
            .with_file("/etc/products.d/SLES.prod", prod.to_vec())
            .with_transient_listdir_failures("/etc/products.d", 2);
        let mut t = enabled_with(conn);
        assert_eq!(t.system().get_base().name, "unknown");

        t.connect().await.expect("connect");

        assert_eq!(t.system().get_base().name, "SLES");
        assert_eq!(t.system().get_base().version, "15-SP6");
    }

    #[tokio::test(start_paused = true)]
    async fn connect_retries_then_reports_an_unreadable_base_product_file() {
        let conn = MockConnection::new("test-host.example.com")
            .with_listing("/etc/products.d", ["SLES.prod"])
            .with_link("/etc/products.d/baseproduct", "SLES.prod")
            .with_open_error("/etc/products.d/SLES.prod");
        let mut t = enabled_with(conn);

        let shown = "sftp error on test-host.example.com: /etc/products.d/SLES.prod: \
                     Permission denied: Permission denied";
        let started = tokio::time::Instant::now();
        let mut events = crate::target::test_support::capture_leveled_events(async {
            let err = t.connect().await.expect_err("the base file is unreadable");
            assert_eq!(err.to_string(), shown);
            assert!(
                matches!(&err, HostError::ProductsUnreadable(e)
                    if matches!(**e, HostError::Sftp { .. })),
                "{err:?}"
            );
        })
        .await;

        assert_eq!(started.elapsed(), std::time::Duration::from_millis(1500));
        events.retain(|(_, l)| l.contains("system parse failed") || l.contains("dangling"));
        let retry = |attempt: u32| {
            (
                tracing::Level::WARN,
                format!(
                    " message=connect: system parse failed; retrying \
                     host=test-host.example.com error={shown} attempt={attempt}"
                ),
            )
        };
        assert_eq!(
            events,
            [
                retry(1),
                retry(2),
                retry(3),
                (
                    tracing::Level::ERROR,
                    format!(
                        " message=connect: system parse failed after retries; dropping host \
                         host=test-host.example.com error={shown} attempts=4"
                    ),
                ),
            ]
        );
    }

    #[tokio::test]
    async fn connect_errors_when_transient_failure_exceeds_budget() {
        // If the SFTP session keeps timing out past the retry budget (3),
        // `connect()` gives up and propagates the error so the caller drops the
        // host — it never returns a half-connected `unknown--` member.
        let prod = br#"<product><name>SLES</name><baseversion>15</baseversion><patchlevel>6</patchlevel><arch>x86_64</arch></product>"#;
        let conn = MockConnection::new("h1")
            .with_listing("/etc/products.d", ["SLES.prod"])
            .with_link("/etc/products.d/baseproduct", "SLES.prod")
            .with_file("/etc/products.d/SLES.prod", prod.to_vec())
            .with_transient_listdir_failures("/etc/products.d", 99);
        let mut t = enabled_with(conn);

        assert!(
            t.connect().await.is_err(),
            "exhausting the parse retry budget must fail connect"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn connect_tells_unreadable_products_from_a_host_that_stopped_answering() {
        let mut t = enabled_with(MockConnection::new("h1").with_sftp_session_error("no subsystem"));
        let err = t.connect().await.expect_err("no SFTP session opens");
        assert!(
            matches!(&err, HostError::ProductsUnreadable(e)
                if matches!(&**e, HostError::Transport { reason, .. } if reason == "no subsystem")),
            "{err:?}"
        );

        let mut t = enabled_with(MockConnection::new("h1").inactive().failing_reconnect());
        let err = t.connect().await.expect_err("the link is gone");
        assert!(matches!(err, HostError::ReconnectFailed { .. }), "{err:?}");
    }

    /// A timed-out read on an open link does not prove the host gone.
    #[tokio::test(start_paused = true)]
    async fn connect_takes_a_timed_out_read_on_an_open_link_for_unreadable_products() {
        let path = "/etc/products.d/SLES.prod";
        let mut t = enabled_with(sles("h1").with_open_timeout(path));
        let err = t.connect().await.expect_err("the read times out");
        assert!(
            matches!(&err, HostError::ProductsUnreadable(e)
                if matches!(&**e, HostError::SftpTimeout { path: p, .. } if p == path)),
            "{err:?}"
        );
    }

    /// A link lost on the last try, where no redial follows, leaves the host
    /// unreachable; one lost earlier leaves it to the redial.
    #[tokio::test(start_paused = true)]
    async fn connect_tells_a_link_lost_during_the_read_from_unreadable_products() {
        let path = "/etc/products.d/SLES.prod";
        let conn = sles("h1")
            .with_open_error(path)
            .with_link_lost_on_open(path, 4);
        let handle = conn.clone();
        let started = tokio::time::Instant::now();
        let err = enabled_with(conn).connect().await.expect_err("link lost");
        assert!(
            matches!(&err, HostError::Sftp { reason, .. }
                if *reason == format!("{path}: session closed")),
            "{err:?}"
        );
        assert_eq!(started.elapsed(), std::time::Duration::from_millis(1500));
        assert_eq!(handle.reconnect_count(), 0);

        let conn = sles("h1")
            .with_open_timeout(path)
            .with_link_lost_on_open(path, 4);
        let err = enabled_with(conn).connect().await.expect_err("link lost");
        assert!(matches!(err, HostError::SftpTimeout { .. }), "{err:?}");

        let lost_once = || sles("h1").with_link_lost_on_open(path, 1);
        let mut t = enabled_with(lost_once().failing_reconnect());
        let err = t.connect().await.expect_err("no redial succeeds");
        assert!(matches!(err, HostError::ReconnectFailed { .. }), "{err:?}");

        let mut t = enabled_with(lost_once());
        t.connect().await.expect("the redial succeeds");
        assert_eq!(t.system().get_base().name, "SLES");
    }

    /// A SLES host whose products parse.
    fn sles(host: &str) -> MockConnection {
        MockConnection::new(host)
            .with_listing("/etc/products.d", ["SLES.prod"])
            .with_link("/etc/products.d/baseproduct", "SLES.prod")
            .with_file(
                "/etc/products.d/SLES.prod",
                b"<product><name>SLES</name></product>",
            )
    }

    #[tokio::test]
    async fn connect_queries_package_versions() {
        // Seed a tracked package before `connect()`, script its installed
        // version, and confirm `connect()` runs `query_versions()` (not just
        // `parse_system`) — mirrors
        // `query_versions_records_current_and_none_for_missing`.
        let conn =
            MockConnection::new("h1").with_default(CommandLog::new("", "bash 5.1-1\n", "", 0, 0));
        let mut t = enabled_with(conn);
        t.set_packages(vec![Package::new("bash")]);
        assert!(t.packages()[0].current().is_none());

        t.connect().await.expect("connect");

        assert!(t.packages()[0].current().is_some());
    }

    // --- connect-time lock check + stale-reap -----------

    #[tokio::test]
    async fn connect_reaps_stale_foreign_lock() {
        // A foreign lock with a years-old timestamp is well past the default
        // 86400s stale age, so `connect()` force-removes it
        // ([`reap_if_stale`]), and the host reads unlocked afterwards.
        let conn = MockConnection::new("h1")
            .with_file(TARGET_LOCK_PATH, b"1700000000:alice:4242:busy".to_vec());
        let handle = conn.clone();
        let mut t = enabled_with(conn);

        t.connect().await.expect("connect");

        assert!(
            handle
                .sftp_ops()
                .contains(&MockSftpOp::Remove(PathBuf::from(TARGET_LOCK_PATH))),
            "stale lock should have been reaped"
        );
        assert!(
            handle.file_paths().is_empty(),
            "nothing left behind: {:?}",
            handle.file_paths()
        );
        assert!(
            !t.is_locked().await.expect("is_locked ok"),
            "host should read unlocked after reap"
        );
    }

    #[tokio::test]
    async fn connect_reaps_an_old_invalid_lockfile_and_keeps_a_young_one() {
        let now = SystemClock.now_unix();
        for (age, reaped) in [(200_000, true), (100, false)] {
            let conn = MockConnection::new("h1")
                .with_file(TARGET_LOCK_PATH, Vec::new())
                .with_mtime(TARGET_LOCK_PATH, now - age);
            let handle = conn.clone();
            let mut t = enabled_with(conn);

            t.connect().await.expect("connect");

            assert_eq!(
                handle.file_contents(TARGET_LOCK_PATH).is_none(),
                reaped,
                "age {age}"
            );
        }
    }

    #[tokio::test]
    async fn connect_keeps_fresh_foreign_lock() {
        // A foreign lock younger than the stale age is *not* reaped — connect
        // only warns. Timestamp is computed from the same clock the lock uses so
        // the "fresh" property holds regardless of wall-clock at test time.
        let recent = SystemClock.now_unix().saturating_sub(100);
        let line = format!("{recent}:alice:4242:busy");
        let conn = MockConnection::new("h1").with_file(TARGET_LOCK_PATH, line.into_bytes());
        let handle = conn.clone();
        let mut t = enabled_with(conn);

        t.connect().await.expect("connect");

        assert!(
            !handle
                .sftp_ops()
                .contains(&MockSftpOp::Remove(PathBuf::from(TARGET_LOCK_PATH))),
            "a fresh lock must not be removed"
        );
        assert!(
            t.is_locked().await.expect("is_locked ok"),
            "fresh foreign lock should still be held"
        );
    }

    #[tokio::test]
    async fn connect_on_free_host_touches_no_lock() {
        // No lock file present: the check is a no-op (no reap), connect succeeds.
        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let mut t = enabled_with(conn);

        t.connect().await.expect("connect");

        assert!(
            !handle
                .sftp_ops()
                .iter()
                .any(|op| matches!(op, MockSftpOp::Remove(p) if p == Path::new(TARGET_LOCK_PATH))),
            "free host must not trigger a lock removal"
        );
    }

    #[tokio::test]
    async fn check_stale_lock_is_noop_when_unconnected() {
        // No connection ⇒ no lock object built ⇒ the check returns early.
        let mut t = Target::new(&cfg(), "h1", TargetState::Enabled);
        check_stale_lock(t.lock.as_mut(), "h1").await;
    }

    // --- reboot / reconnect / boot_id lifecycle -----------------------------

    #[tokio::test]
    async fn boot_id_reads_proc_and_strips() {
        let conn = MockConnection::new("h1").with_response(
            "cat /proc/sys/kernel/random/boot_id",
            CommandLog::new(
                "cat /proc/sys/kernel/random/boot_id",
                "cab001af-4985-41d3-ac1b-e889523076ef\n",
                "",
                0,
                0,
            ),
        );
        let mut t = enabled_with(conn);
        assert_eq!(t.boot_id().await, "cab001af-4985-41d3-ac1b-e889523076ef");
    }

    #[tokio::test]
    async fn boot_id_returns_empty_on_failure() {
        // No scripted response + a timeout for the boot-id command -> read fails.
        let conn = MockConnection::new("h1").with_timeout("cat /proc/sys/kernel/random/boot_id");
        let mut t = enabled_with(conn);
        assert_eq!(t.boot_id().await, "");
    }

    #[tokio::test]
    async fn boot_id_empty_when_unconnected() {
        let mut t = Target::new(&cfg(), "h1", TargetState::Enabled);
        assert_eq!(t.boot_id().await, "");
    }

    #[tokio::test]
    async fn reboot_fires_command_without_waiting() {
        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let mut t = enabled_with(conn);
        t.reboot("systemctl reboot").await.expect("dispatch ok");
        assert_eq!(handle.fired_commands(), vec!["systemctl reboot".to_owned()]);
    }

    #[tokio::test]
    async fn reboot_on_unconnected_target_is_reported() {
        let mut t = Target::new(&cfg(), "h1", TargetState::Enabled);
        // A silent no-op here is what let an undispatched reboot read as a
        // successful one: the following reconnect short-circuits on the still
        // "active" session and returns Ok.
        let err = t
            .reboot("systemctl reboot")
            .await
            .expect_err("an unconnected target cannot be rebooted");
        // `ReconnectFailed`, deliberately, and NOT `RebootNotDispatched`: the
        // latter asserts the host is still reachable, which routes a
        // destructive rollback at it. A target with no connection
        // is the least reachable state there is.
        assert!(
            matches!(&err, HostError::ReconnectFailed { host } if host == "h1"),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn reboot_reports_a_dispatch_failure() {
        let conn = MockConnection::new("h1").failing_fire_and_forget();
        let handle = conn.clone();
        let mut t = enabled_with(conn);
        let err = t
            .reboot("systemctl reboot")
            .await
            .expect_err("a failed dispatch must be reported");
        // Not `ReconnectFailed`: the two are routed differently downstream,
        // because this host is still up and therefore still repairable.
        assert!(
            matches!(&err, HostError::RebootNotDispatched { .. }),
            "{err:?}"
        );
        // The link must survive the failed dispatch, exactly as the real
        // connection's does — that is what makes the following reconnect
        // succeed trivially and hides the lost reboot.
        //
        // Asserted through `is_closed()`, which reads the `Arc`-shared flag.
        // `is_active()` would be vacuous here: `active` is a plain `bool` and
        // `handle` is a clone, so it reports the value it was cloned with no
        // matter what the connection does.
        assert!(
            !handle.is_closed(),
            "a failed dispatch must not tear the link down"
        );
        // And the behavioural consequence, which is the actual trap: the
        // reconnect that follows a lost dispatch still succeeds, so it can
        // never be the signal — the dispatch result is the only evidence.
        // (The real connection short-circuits on `is_active()`; this double
        // simply succeeds. Different mechanism, same observable outcome, which
        // is the part the caller depends on.)
        t.reconnect(1, false)
            .await
            .expect("a reconnect after a lost dispatch still reports success");
    }

    #[tokio::test]
    async fn close_without_action_just_closes() {
        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let mut t = enabled_with(conn);
        t.close(None).await.expect("close ok");
        assert!(
            handle.fired_commands().is_empty(),
            "no reboot/halt dispatched"
        );
        assert!(handle.is_closed(), "connection is closed");
    }

    #[tokio::test]
    async fn close_reboot_dispatches_reboot() {
        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let mut t = enabled_with(conn);
        t.close(Some("reboot")).await.expect("close ok");
        assert_eq!(handle.fired_commands(), vec!["reboot".to_owned()]);
    }

    #[tokio::test]
    async fn close_poweroff_dispatches_halt() {
        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let mut t = enabled_with(conn);
        t.close(Some("poweroff")).await.expect("close ok");
        assert_eq!(handle.fired_commands(), vec!["halt".to_owned()]);
    }

    #[tokio::test]
    async fn close_on_unconnected_is_noop() {
        let mut t = Target::new(&cfg(), "h1", TargetState::Enabled);
        // Must not panic; no live connection to close, no action dispatched.
        t.close(Some("reboot")).await.expect("close ok");
    }

    /// `close` releases an operation lock the target itself holds — the
    /// generic teardown a Product Increment's session-long lock (mtui-core's
    /// `load_update_reported`/`connect_one`) relies on for release at
    /// unload/quit, with no PI-specific code of its own.
    #[tokio::test]
    async fn close_releases_a_previously_held_operation_lock() {
        let conn = MockConnection::new("h1");
        let mut t = enabled_with(conn);
        t.lock("testing of SUSE:PI:1.2:5")
            .await
            .expect("lock succeeds");
        assert!(t.is_locked().await.expect("is_locked before"));

        t.close(None).await.expect("close ok");

        assert!(
            !t.is_locked().await.expect("is_locked after"),
            "close() must release the operation lock it held"
        );
    }

    /// A pool claim in the lock wire format, stamped by the session user.
    fn own_pool_claim(rrid: &str) -> Vec<u8> {
        let me = Config::default().session_user;
        format!("1700000000:{me}:1:mtui pool {rrid} [{rrid}]").into_bytes()
    }

    fn pool_lock_opens(handle: &MockConnection) -> usize {
        handle
            .sftp_ops()
            .iter()
            .filter(|op| matches!(op, MockSftpOp::Open(p) if p == Path::new(POOL_LOCK_PATH)))
            .count()
    }

    #[tokio::test]
    async fn close_leaves_a_pool_claim_this_session_never_took() {
        let rrid = "SUSE:Maintenance:1:2";
        let conn = MockConnection::new("h1").with_file(POOL_LOCK_PATH, own_pool_claim(rrid));
        let handle = conn.clone();
        let mut t = enabled_with(conn);
        t.set_rrid(rrid);

        t.close(None).await.expect("close ok");

        assert!(
            handle.file_contents(POOL_LOCK_PATH).is_some(),
            "another session's claim for the same RRID must survive this close"
        );
        assert_eq!(pool_lock_opens(&handle), 0, "close must not even read it");
    }

    #[tokio::test]
    async fn close_releases_a_pool_claim_it_took() {
        let rrid = "SUSE:Maintenance:1:2";
        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let mut t = enabled_with(conn);
        t.set_rrid(rrid);
        assert!(
            t.pool_claim(&format!("mtui pool {rrid} [{rrid}]"))
                .await
                .expect("claim")
        );
        assert!(handle.file_contents(POOL_LOCK_PATH).is_some());

        t.close(None).await.expect("close ok");

        assert!(
            handle.file_contents(POOL_LOCK_PATH).is_none(),
            "close must release the claim this session took"
        );
    }

    #[tokio::test]
    async fn close_without_an_rrid_leaves_another_sessions_claim() {
        let conn = MockConnection::new("h1")
            .with_file(POOL_LOCK_PATH, own_pool_claim("SUSE:Maintenance:9:9"));
        let handle = conn.clone();
        let mut t = enabled_with(conn);

        t.close(None).await.expect("close ok");

        assert!(
            handle.file_contents(POOL_LOCK_PATH).is_some(),
            "a target with no RRID must not treat any same-user claim as its own"
        );
    }

    #[tokio::test]
    async fn reconnect_delegates_to_connection() {
        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let mut t = enabled_with(conn);
        t.reconnect(10, true).await.expect("reconnect ok");
        assert_eq!(handle.reconnect_count(), 1);
        assert_eq!(handle.last_reconnect_args(), Some((10, true)));
    }

    #[tokio::test]
    async fn reboot_retries_reads_from_config() {
        let mut cfg = Config::default();
        cfg.reboot_retries = 3;
        let t = Target::new(&cfg, "h1", TargetState::Enabled);
        assert_eq!(t.reboot_retries(), 3);
    }

    #[tokio::test]
    async fn reboot_budget_pairs_the_backoff_base_with_the_poll_interval() {
        use std::time::Duration;
        let mut cfg = Config::default();
        cfg.reboot_timeout = 7;
        assert_eq!(
            Target::new(&cfg, "h1", TargetState::Enabled).reboot_budget(),
            (Duration::from_secs(7), None)
        );
        cfg.reboot_poll_interval = 3;
        assert_eq!(
            Target::new(&cfg, "h1", TargetState::Enabled).reboot_budget(),
            (Duration::from_secs(7), Some(Duration::from_secs(3)))
        );
    }

    #[tokio::test]
    async fn reconnect_surfaces_failure() {
        let conn = MockConnection::new("h1").failing_reconnect();
        let mut t = enabled_with(conn);
        assert!(t.reconnect(0, false).await.is_err());
    }

    #[tokio::test]
    async fn reconnect_unconnected_is_ok_noop() {
        let mut t = Target::new(&cfg(), "h1", TargetState::Enabled);
        t.reconnect(0, false).await.expect("noop reconnect ok");
    }

    // --- lock / is_locked delegators ----------------------------------------

    #[tokio::test]
    async fn is_locked_false_when_no_lock_file() {
        let conn = MockConnection::new("h1");
        let mut t = enabled_with(conn);
        assert!(!t.is_locked().await.expect("is_locked ok"));
    }

    #[tokio::test]
    async fn is_locked_true_when_foreign_lock_present() {
        let conn = MockConnection::new("h1")
            .with_file(TARGET_LOCK_PATH, b"1700000000:alice:4242:busy".to_vec());
        let mut t = enabled_with(conn);
        assert!(t.is_locked().await.expect("is_locked ok"));
    }

    #[tokio::test]
    async fn is_locked_false_when_unconnected() {
        let mut t = Target::new(&cfg(), "h1", TargetState::Enabled);
        assert!(!t.is_locked().await.expect("is_locked ok"));
    }

    #[tokio::test]
    async fn lock_writes_lockfile_on_free_host() {
        let conn = MockConnection::new("h1");
        let mut t = enabled_with(conn);
        t.lock("test comment").await.expect("lock ok");
        // Re-reading now reports locked (the lock file was created).
        assert!(t.is_locked().await.expect("is_locked ok"));
    }

    #[tokio::test]
    async fn lock_unconnected_is_ok_noop() {
        let mut t = Target::new(&cfg(), "h1", TargetState::Enabled);
        t.lock("comment").await.expect("noop lock ok");
    }

    // --- lock_status (list_locks read side) ---------------------------------

    #[tokio::test]
    async fn lock_status_unlocked_on_free_host() {
        let mut t = enabled_with(MockConnection::new("h1"));
        let row = t.lock_status(false).await;
        assert!(!row.is_locked);
        assert_eq!(row, LockRow::default());
    }

    #[tokio::test]
    async fn lock_status_reports_foreign_operation_lock() {
        let conn = MockConnection::new("h1").with_file(
            TARGET_LOCK_PATH,
            b"1700000000:alice:4242:busy testing".to_vec(),
        );
        let mut t = enabled_with(conn);
        let row = t.lock_status(false).await;
        assert!(row.is_locked);
        assert!(!row.is_mine);
        assert_eq!(row.locked_by, "alice");
        assert_eq!(row.comment, "busy testing");
        assert!(row.time.ends_with("UTC"));
    }

    #[tokio::test]
    async fn lock_status_reports_an_invalid_lock_file_as_locked_and_invalid() {
        for pool in [false, true] {
            let path = if pool {
                POOL_LOCK_PATH
            } else {
                TARGET_LOCK_PATH
            };
            let mut t = enabled_with(MockConnection::new("h1").with_file(path, Vec::new()));
            let row = t.lock_status(pool).await;
            assert_eq!(row, LockRow::invalid(), "pool {pool}");
        }
    }

    #[tokio::test]
    async fn an_invalid_pool_claim_is_a_claim_that_names_no_rrid_and_cannot_be_won() {
        let conn = MockConnection::new("h1").with_file(POOL_LOCK_PATH, b"junk".to_vec());
        let handle = conn.clone();
        let mut t = enabled_with(conn);

        assert_eq!(t.pool_claim_rrid().await.unwrap(), Some(String::new()));
        let err = t.pool_claim("mtui pool X [X]").await.unwrap_err();

        assert!(matches!(err, HostError::InvalidLockFile { .. }), "{err:?}");
        assert_eq!(handle.file_contents(POOL_LOCK_PATH).unwrap(), b"junk");
    }

    #[tokio::test]
    async fn lock_status_pool_reports_foreign_claim() {
        let conn = MockConnection::new("h1").with_file(
            POOL_LOCK_PATH,
            b"1700000000:bob:99:mtui pool SUSE:Maintenance:9:9 [bob]".to_vec(),
        );
        let mut t = enabled_with(conn);
        let row = t.lock_status(true).await;
        assert!(row.is_locked);
        assert!(!row.is_mine);
        assert_eq!(row.locked_by, "bob");
        // The pool path fills the detail slot with the parsed RRID.
        assert_eq!(row.comment, "SUSE:Maintenance:9:9");
    }

    // --- pool_claim_rrid -----------------------------------------------------

    #[tokio::test]
    async fn a_missing_lock_counts_only_while_no_operation_lock_is_held() {
        let mut t = enabled_with(MockConnection::new("h1"));
        assert_eq!(t.missing_lock(), None);
        t.set_missing_lock(Some("why".to_owned()));
        assert_eq!(t.missing_lock(), Some("why"));

        t.lock("").await.expect("locked");

        assert_eq!(t.missing_lock(), None);
    }

    #[tokio::test]
    async fn pool_claim_rrid_none_when_unclaimed() {
        let mut t = enabled_with(MockConnection::new("h1"));
        assert_eq!(t.pool_claim_rrid().await.expect("read ok"), None);
    }

    #[tokio::test]
    async fn pool_claim_rrid_some_when_claimed() {
        let conn = MockConnection::new("h1").with_file(
            POOL_LOCK_PATH,
            b"1700000000:bob:99:mtui pool SUSE:Maintenance:9:9 [bob]".to_vec(),
        );
        let mut t = enabled_with(conn);
        assert_eq!(
            t.pool_claim_rrid().await.expect("read ok"),
            Some("SUSE:Maintenance:9:9".to_owned())
        );
    }

    #[tokio::test]
    async fn pool_claim_rrid_none_when_unconnected() {
        let mut t = Target::new(&cfg(), "h1", TargetState::Enabled);
        assert_eq!(t.pool_claim_rrid().await.expect("read ok"), None);
    }

    #[tokio::test]
    async fn pool_claim_rrid_empty_when_comment_is_not_a_pool_stamp() {
        let conn = MockConnection::new("h1").with_file(
            POOL_LOCK_PATH,
            b"1700000000:bob:99:some other comment".to_vec(),
        );
        let mut t = enabled_with(conn);
        assert_eq!(
            t.pool_claim_rrid().await.expect("read ok"),
            Some(String::new())
        );
    }

    #[tokio::test]
    async fn a_hostile_lock_found_at_connect_is_logged_as_one_clean_line() {
        use crate::target::test_support::capture_events;
        use mtui_types::fixtures::{hostile_inline, hostile_inline_shown};
        let now = SystemClock.now_unix();
        let line = format!("{now}:{}:4242:{}", hostile_inline(80), hostile_inline(300));
        let conn = MockConnection::new("h1").with_file(TARGET_LOCK_PATH, line.into_bytes());
        let mut t = enabled_with(conn);
        let events = capture_events(check_stale_lock(t.lock.as_mut(), "h1")).await;
        assert_eq!(
            events,
            format!(
                " message=h1 is locked by {} ({}).",
                hostile_inline_shown(80),
                hostile_inline_shown(300)
            )
        );
    }

    #[tokio::test]
    async fn lock_status_unconnected_is_unlocked() {
        let mut t = Target::new(&cfg(), "h1", TargetState::Enabled);
        assert!(!t.lock_status(false).await.is_locked);
        assert!(!t.lock_status(true).await.is_locked);
    }

    /// Oracle: resolving a full `LockRow` must read the
    /// lockfile exactly once, not once per derived field.
    #[tokio::test]
    async fn lock_status_reads_lockfile_once() {
        // Operation lock.
        let conn = MockConnection::new("h1").with_file(
            TARGET_LOCK_PATH,
            b"1700000000:alice:4242:busy testing".to_vec(),
        );
        let handle = conn.clone();
        let mut t = enabled_with(conn);
        let _ = t.lock_status(false).await;
        let op_reads = handle
            .sftp_ops()
            .into_iter()
            .filter(|op| matches!(op, MockSftpOp::Open(p) if p == Path::new(TARGET_LOCK_PATH)))
            .count();
        assert_eq!(op_reads, 1, "operation lock should be read exactly once");

        // Pool claim.
        let conn = MockConnection::new("h1").with_file(
            POOL_LOCK_PATH,
            b"1700000000:bob:99:mtui pool SUSE:Maintenance:9:9 [bob]".to_vec(),
        );
        let handle = conn.clone();
        let mut t = enabled_with(conn);
        let _ = t.lock_status(true).await;
        let pool_reads = handle
            .sftp_ops()
            .into_iter()
            .filter(|op| matches!(op, MockSftpOp::Open(p) if p == Path::new(POOL_LOCK_PATH)))
            .count();
        assert_eq!(pool_reads, 1, "pool claim should be read exactly once");
    }

    /// A self-owned operation lock resolves `is_mine = true` off the single read.
    #[tokio::test]
    async fn lock_status_reports_self_owned_lock() {
        let me = mtui_config::Config::default().session_user;
        let pid = std::process::id();
        let line = format!("1700000000:{me}:{pid}:mine");
        let conn = MockConnection::new("h1").with_file(TARGET_LOCK_PATH, line.into_bytes());
        let mut t = enabled_with(conn);
        let row = t.lock_status(false).await;
        assert!(row.is_locked);
        assert!(row.is_mine);
        assert_eq!(row.locked_by, me);
        assert_eq!(row.comment, "mine");
    }

    // --- shell() (feature `shell`) ------------------------------------------

    #[cfg(feature = "shell")]
    #[tokio::test]
    async fn shell_enabled_spawns_and_bridges() {
        let conn = MockConnection::new("h1")
            .with_shell_output(b"welcome\n".to_vec())
            .with_shell_output(b"$ ".to_vec());
        let handle = conn.clone();
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));

        let mut ch = t.shell(120, 40).await.expect("enabled spawns a shell");

        // Spawn recorded the requested PTY size.
        assert_eq!(handle.shell_spawns(), vec![(120, 40)]);

        // Output chunks drain in order, then EOF (0) — the bridge stop signal.
        let mut buf = [0u8; 64];
        let n = ch.read(&mut buf).await.expect("read 1");
        assert_eq!(&buf[..n], b"welcome\n");
        let n = ch.read(&mut buf).await.expect("read 2");
        assert_eq!(&buf[..n], b"$ ");
        let n = ch.read(&mut buf).await.expect("read eof");
        assert_eq!(n, 0, "channel EOF terminates the bridge loop");

        // Keystrokes and resizes are recorded through the shared mock.
        ch.write(b"ls\n").await.expect("write");
        ch.resize(80, 24).await.expect("resize");
        ch.close().await.expect("close");
        assert_eq!(handle.shell_input(), b"ls\n");
        assert_eq!(handle.shell_resizes(), vec![(80, 24)]);
    }

    #[cfg(feature = "shell")]
    #[tokio::test]
    async fn shell_disabled_does_not_spawn() {
        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let mut t = Target::with_connection("h1", TargetState::Disabled, Box::new(conn));

        assert!(t.shell(80, 24).await.is_none(), "disabled must not spawn");
        assert!(handle.shell_spawns().is_empty());
    }

    #[cfg(feature = "shell")]
    #[tokio::test]
    async fn shell_on_unconnected_target_returns_none() {
        let mut t = Target::new(&cfg(), "h1", TargetState::Enabled);
        assert!(
            t.shell(80, 24).await.is_none(),
            "no connection -> no shell, logged not panicked"
        );
    }

    // --- packages / query_versions ----------------------------------------

    #[tokio::test]
    async fn query_versions_records_current_and_none_for_missing() {
        use mtui_types::package::Package;
        use mtui_types::rpmver::RPMVersion;

        let conn = MockConnection::new("h1").with_default(CommandLog::new(
            "",
            "bash 5.1-1\npackage foo is not installed\n",
            "",
            0,
            0,
        ));
        let mut t = enabled_with(conn);
        t.set_packages(vec![
            Package::new("bash"),
            Package::new("foo"),
            Package::new("baz"),
        ]);
        t.query_versions().await;

        let by_name: std::collections::HashMap<_, _> =
            t.packages().iter().map(|p| (p.name.as_str(), p)).collect();
        assert_eq!(
            by_name["bash"].current(),
            Some(&RPMVersion::parse("5.1-1").unwrap())
        );
        // #437: the query answered "not installed" for foo (NotInstalled) but
        // never mentioned baz at all (NotChecked) — the two must stay distinct.
        assert_eq!(by_name["foo"].current_check(), &VersionCheck::NotInstalled);
        assert_eq!(by_name["baz"].current_check(), &VersionCheck::NotChecked);
    }

    /// #526: connecting and seeding is not a substitute for `update`. `add_host`
    /// fills `current` only, so `before`/`after` stay `NotChecked` and an export
    /// from such a session has no verdict to render — the premise of `export`'s
    /// refusal.
    #[tokio::test]
    async fn connect_and_seed_leave_before_and_after_unchecked() {
        use mtui_types::package::Package;

        let prod = br#"<product><name>SLES</name><baseversion>15</baseversion><patchlevel>5</patchlevel><arch>x86_64</arch></product>"#;
        let conn = MockConnection::new("h1")
            .with_listing("/etc/products.d", ["SLES.prod"])
            .with_link("/etc/products.d/baseproduct", "SLES.prod")
            .with_file("/etc/products.d/SLES.prod", prod.to_vec())
            .with_default(CommandLog::new("", "bash 5.1-1\n", "", 0, 0));
        let mut t = enabled_with(conn);
        t.connect().await.expect("connect");
        t.set_packages(vec![Package::new("bash")]);
        t.query_versions().await;

        let pkg = &t.packages()[0];
        assert!(
            matches!(pkg.current_check(), VersionCheck::Installed(_)),
            "connect+seed must populate current: {:?}",
            pkg.current_check()
        );
        assert_eq!(pkg.before_check(), &VersionCheck::NotChecked);
        assert_eq!(pkg.after_check(), &VersionCheck::NotChecked);
    }

    #[tokio::test]
    async fn query_versions_is_noop_without_tracked_packages() {
        let conn = MockConnection::new("h1").with_default(CommandLog::new("", "x", "", 0, 0));
        let mut t = enabled_with(conn);
        t.query_versions().await;
        // Nothing was queried, so the host log stays empty.
        assert!(t.out().is_empty());
    }

    // --- pool claim ---------------------------------------------------------

    #[tokio::test]
    async fn pool_unlock_noop_when_not_connected() {
        let mut t = Target::new(&cfg(), "h1", TargetState::Enabled);
        // No pool lock built yet (unconnected): must not panic or fail.
        t.pool_unlock(false).await;
    }

    #[tokio::test]
    async fn with_connection_builds_a_live_pool_lock() {
        let conn = MockConnection::new("h1")
            .with_file(crate::POOL_LOCK_PATH, b"1700000000:testuser:99".to_vec());
        let handle = conn.clone();
        let mut t = enabled_with(conn);
        // A `with_connection` target has a live pool lock; force-unlock removes
        // the pool file (proving the pool lock drives SFTP over the pool path).
        t.pool_unlock(true).await;
        assert!(handle.file_contents(crate::POOL_LOCK_PATH).is_none());
    }

    #[tokio::test]
    async fn pool_unlock_swallows_foreign_claim() {
        let foreign = b"1700000000:otheruser:99:mtui pool SUSE:Maintenance:9:9 [bob]".to_vec();
        let conn = MockConnection::new("h1").with_file(crate::POOL_LOCK_PATH, foreign);
        let handle = conn.clone();
        let mut t = enabled_with(conn);
        t.set_rrid("SUSE:Maintenance:1:2");
        // Best-effort: a foreign claim without force is swallowed (no panic), and
        // left in place.
        t.pool_unlock(false).await;
        assert!(handle.file_contents(crate::POOL_LOCK_PATH).is_some());
    }

    #[test]
    fn an_applied_update_stays_confirmed_until_a_downgrade_clears_it() {
        let mut t = Target::new(&cfg(), "h1", TargetState::Enabled);
        let a = ["pkg-a".to_owned()];
        let b = ["pkg-b".to_owned()];
        t.note_update_applied(Some("S:M:1:2"), &a, Applied::Confirmed);
        t.note_update_applied(Some("S:M:1:2"), &b, Applied::Partly);
        t.note_update_applied(None, &b, Applied::Partly);
        assert_eq!(
            t.leftovers().applied,
            Some(AppliedUpdate {
                rrid: Some("S:M:1:2".to_owned()),
                packages: vec!["pkg-a".to_owned(), "pkg-b".to_owned()],
                applied: Applied::Confirmed,
            })
        );
        t.note_prepared(&[a[0].clone(), b[0].clone()]);
        t.note_uninstalled(&a);
        assert_eq!(t.leftovers().prepared, b);
        t.note_downgraded();
        assert!(t.leftovers().is_empty(), "{:?}", t.leftovers());
    }

    #[test]
    fn a_different_update_replaces_the_record() {
        let mut t = Target::new(&cfg(), "h1", TargetState::Enabled);
        t.note_update_applied(Some("S:M:1:2"), &["pkg-a".to_owned()], Applied::Confirmed);
        t.note_update_applied(Some("S:M:3:4"), &["pkg-b".to_owned()], Applied::Partly);
        assert_eq!(
            t.leftovers().applied,
            Some(AppliedUpdate {
                rrid: Some("S:M:3:4".to_owned()),
                packages: vec!["pkg-b".to_owned()],
                applied: Applied::Partly,
            })
        );
    }

    #[test]
    fn an_update_of_unknown_rrid_merges_with_a_later_named_one() {
        let mut t = Target::new(&cfg(), "h1", TargetState::Enabled);
        t.note_update_applied(None, &["pkg-a".to_owned()], Applied::Confirmed);
        t.note_update_applied(Some("S:M:3:4"), &["pkg-b".to_owned()], Applied::Partly);
        assert_eq!(
            t.leftovers().applied,
            Some(AppliedUpdate {
                rrid: Some("S:M:3:4".to_owned()),
                packages: vec!["pkg-a".to_owned(), "pkg-b".to_owned()],
                applied: Applied::Confirmed,
            })
        );
    }

    /// Only a command that certainly never reached the host takes its record back.
    #[tokio::test]
    async fn a_recorded_run_keeps_its_record_unless_the_command_was_never_sent() {
        let mock = || MockConnection::new("h1");
        let mut off = enabled_with(mock());
        off.set_state(TargetState::Disabled);
        for (what, mut t, kept) in [
            ("ran", enabled_with(mock()), true),
            ("timed out", enabled_with(mock().with_timeout("c")), true),
            (
                "failed in transport",
                enabled_with(mock().with_run_error("c")),
                true,
            ),
            ("never sent", enabled_with(mock().with_unsent("c")), false),
            (
                "not connected",
                Target::new(&cfg(), "h1", TargetState::Enabled),
                false,
            ),
            ("disabled", off, false),
        ] {
            let (old, new) = (["pkg-z".to_owned()], ["pkg-a".to_owned()]);
            t.note_installed(&old);
            t.note_prepared(&old);
            t.note_update_applied(Some("S:M:1:2"), &old, Applied::Confirmed);
            t.transactional = Transactional::Yes;
            let before = t.leftovers();
            t.run_recorded("c", |t| {
                t.note_installed(&new);
                t.note_prepared(&new);
                t.note_update_applied(Some("S:M:3:4"), &new, Applied::Partly);
                t.note_build_staged();
            })
            .await;
            assert_eq!(t.build_staged, kept, "{what}");
            let after = t.leftovers();
            if kept {
                assert_eq!(after.installed, ["pkg-a", "pkg-z"], "{what}");
                assert_eq!(after.prepared, ["pkg-a", "pkg-z"], "{what}");
                assert_eq!(
                    after.applied.and_then(|a| a.rrid).as_deref(),
                    Some("S:M:3:4"),
                    "{what}"
                );
            } else {
                assert_eq!(after, before, "{what}");
            }
        }
    }

    #[test]
    fn set_rrid_records_ownership_identity() {
        let mut t = Target::new(&cfg(), "h1", TargetState::Enabled);
        t.set_rrid("SUSE:Maintenance:1:2");
        assert_eq!(t.rrid, "SUSE:Maintenance:1:2");
    }

    #[tokio::test]
    async fn pool_claim_noop_false_when_not_connected() {
        let mut t = Target::new(&cfg(), "h1", TargetState::Enabled);
        // No pool lock built yet (unconnected): claim returns false, no panic.
        assert!(!t.pool_claim("mtui pool RRID [RRID]").await.unwrap());
    }

    #[tokio::test]
    async fn pool_claim_succeeds_on_free_host() {
        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let mut t = enabled_with(conn);
        t.set_rrid("SUSE:Maintenance:1:2");
        assert!(
            t.pool_claim("mtui pool SUSE:Maintenance:1:2 [SUSE:Maintenance:1:2]")
                .await
                .unwrap(),
            "a free host must be claimable"
        );
        // The remote pool lock file was written.
        assert!(handle.file_contents(crate::POOL_LOCK_PATH).is_some());
    }

    #[tokio::test]
    async fn pool_claim_false_on_foreign_claim() {
        // A *fresh* foreign claim (not stale) must be refused. Timestamped ~now
        // so the default pool-claim reaping does not treat it as abandoned (the
        // stale-reap path is covered by `pool_claim_reaps_stale_foreign_claim`).
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let foreign =
            format!("{now}:otheruser:99:mtui pool SUSE:Maintenance:9:9 [bob]").into_bytes();
        let conn = MockConnection::new("h1").with_file(crate::POOL_LOCK_PATH, foreign);
        let mut t = enabled_with(conn);
        t.set_rrid("SUSE:Maintenance:1:2");
        // Another process holds the remote claim → we lose the race.
        assert!(
            !t.pool_claim("mtui pool SUSE:Maintenance:1:2 [SUSE:Maintenance:1:2]")
                .await
                .unwrap(),
            "a fresh foreign claim must not be claimable"
        );
    }

    #[tokio::test]
    async fn pool_claim_reattaches_to_own_claim_from_another_process() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let me = Config::default().session_user;
        let other_pid = std::process::id() + 1;
        let own = format!("{now}:{me}:{other_pid}:mtui pool SUSE:Maintenance:1:2 [previous]")
            .into_bytes();
        let conn = MockConnection::new("h1").with_file(crate::POOL_LOCK_PATH, own.clone());
        let handle = conn.clone();
        let mut t = enabled_with(conn);
        t.set_rrid("SUSE:Maintenance:1:2");
        assert!(
            t.pool_claim("mtui pool SUSE:Maintenance:1:2 [SUSE:Maintenance:1:2]")
                .await
                .unwrap(),
            "a claim recording our user and RRID is ours whatever its PID"
        );
        assert_eq!(handle.file_contents(crate::POOL_LOCK_PATH).unwrap(), own);
    }

    #[tokio::test]
    async fn pool_claim_reaps_stale_foreign_claim() {
        // A stale foreign pool claim (orphaned by an uncatchable exit) is reaped
        // on the next claim attempt and the host becomes claimable — the recovery
        // path arbitration relies on, reached transparently via `pool_claim`.
        let stale = 1_700_000_000u64.saturating_sub(200_000); // >> pool_stale_age
        let foreign =
            format!("{stale}:otheruser:99:mtui pool SUSE:Maintenance:9:9 [bob]").into_bytes();
        let conn = MockConnection::new("h1").with_file(crate::POOL_LOCK_PATH, foreign);
        let handle = conn.clone();
        let mut t = enabled_with(conn);
        t.set_rrid("SUSE:Maintenance:1:2");
        assert!(
            t.pool_claim("mtui pool SUSE:Maintenance:1:2 [SUSE:Maintenance:1:2]")
                .await
                .unwrap(),
            "a host holding a stale foreign claim must become claimable"
        );
        let contents =
            String::from_utf8(handle.file_contents(crate::POOL_LOCK_PATH).unwrap()).unwrap();
        assert!(contents.contains("SUSE:Maintenance:1:2"));
    }

    // --- add_history -------------------------------------------------------

    #[tokio::test]
    async fn add_history_writes_timestamp_user_and_colon_joined_fields() {
        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let mut t = enabled_with(conn);

        t.add_history(&[
            "downgrade".to_owned(),
            "SUSE:Maintenance:1:2".to_owned(),
            "pkg-a pkg-b".to_owned(),
        ])
        .await;

        let written = String::from_utf8(
            handle
                .file_contents("/var/log/mtui.log")
                .expect("history file written"),
        )
        .unwrap();
        // Exactly one trailing-newline line.
        assert!(written.ends_with('\n'));
        let line = written.trim_end_matches('\n');
        // `timestamp:user:downgrade:SUSE:Maintenance:1:2:pkg-a pkg-b`.
        let mut it = line.splitn(3, ':');
        let ts = it.next().unwrap();
        assert!(
            ts.parse::<u64>().is_ok(),
            "leading field is a unix ts: {ts}"
        );
        let _user = it.next().unwrap();
        let rest = it.next().unwrap();
        assert_eq!(rest, "downgrade:SUSE:Maintenance:1:2:pkg-a pkg-b");
        // One append, no read-modify-write: the entry is sent via a single
        // `sftp_append`, never a read (`sftp_open`) + rewrite (`sftp_write`).
        assert_eq!(
            handle.sftp_ops(),
            vec![MockSftpOp::Append(PathBuf::from("/var/log/mtui.log"))]
        );
    }

    fn update_row() -> Vec<String> {
        history::op_fields(history::UPDATE, Some("S:M:1:2"), &["pkg-a".to_owned()])
    }

    #[tokio::test]
    async fn a_row_is_owed_until_one_is_written_or_the_command_was_never_sent() {
        for (conn, owed) in [
            (MockConnection::new("h1"), Some(update_row())),
            (MockConnection::new("h1").with_unsent("c"), None),
        ] {
            let mut t = enabled_with(conn);
            let by = CancellationToken::new();
            t.run_recorded("c", |t| t.note_unwritten_row(by.clone(), update_row()))
                .await;
            let other = CancellationToken::new();
            assert_eq!(t.take_unwritten_row(&other), None, "another dispatch's");
            assert_eq!(t.take_unwritten_row(&by), owed);
            assert_eq!(t.take_unwritten_row(&by), None, "taken twice");
        }

        // The write is cut off, and may have landed.
        let hung = MockConnection::new("h1").with_blocking_sftp_append(std::sync::Arc::default());
        let mut t = enabled_with(hung);
        let by = CancellationToken::new();
        t.note_unwritten_row(by.clone(), update_row());
        let row = update_row();
        let write = t.add_history(&row);
        tokio::time::timeout(std::time::Duration::from_millis(20), write)
            .await
            .expect_err("the write hangs");
        assert_eq!(t.take_unwritten_row(&by), None);
    }

    /// Its command may still have been waiting for the reconnect.
    #[tokio::test]
    async fn a_host_whose_link_is_down_owes_no_row() {
        let mut conn = MockConnection::new("h1");
        conn.fire_and_forget("reboot").await.expect("link dropped");
        let mut t = enabled_with(conn);
        let by = CancellationToken::new();
        t.note_unwritten_row(by.clone(), update_row());

        assert_eq!(t.take_unwritten_row(&by), None);

        t.reconnect(0, false).await.expect("back");
        assert_eq!(t.take_unwritten_row(&by), None, "kept for a later abort");
    }

    #[tokio::test]
    async fn add_history_appends_to_existing_contents() {
        let conn =
            MockConnection::new("h1").with_file("/var/log/mtui.log", b"prior:line\n".to_vec());
        let handle = conn.clone();
        let mut t = enabled_with(conn);

        t.add_history(&["install".to_owned(), "pkg".to_owned()])
            .await;

        let written =
            String::from_utf8(handle.file_contents("/var/log/mtui.log").unwrap()).unwrap();
        assert!(
            written.starts_with("prior:line\n"),
            "append preserves existing content: {written:?}"
        );
        assert_eq!(written.lines().count(), 2, "one line appended: {written:?}");
    }

    #[tokio::test]
    async fn add_history_skips_disabled_hosts() {
        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let mut t = Target::with_connection("h1", TargetState::Disabled, Box::new(conn));

        t.add_history(&["downgrade".to_owned(), "x".to_owned()])
            .await;

        assert!(
            handle.file_contents("/var/log/mtui.log").is_none(),
            "disabled hosts write no history"
        );
    }
}
