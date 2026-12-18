//! The [`Target`] state machine — one reference host driven over a
//! [`Connection`].
//!
//! ## Scope
//!
//! This module owns only the **state machine over `Connection`**:
//!
//! * the per-host execution [`TargetState`] gate (enabled / disabled),
//! * command execution via `Target::run` with the `-1` exit-code
//!   sentinel and never-propagate error handling,
//! * the `last*` output accessors,
//! * state-gated SFTP delegation (`Target::sftp_put` / [`Target::sftp_get`]),
//! * and [`Target::connect`], which establishes the transport and then applies
//!   the post-connect ordering: system/product parse
//!   ([`parse_system`]) and package version query
//!   ([`Target::query_versions`]).
//!
//! The remaining responsibilities that this module does *not* own are
//! reached through object-safe seams, keeping `mtui-hosts` acyclic:
//!
//! * remote locks — the [`locks`] module provides the zypper op-lock
//!   ([`TargetLock`]) and the pool-claim lock ([`PoolLock`]);
//!   [`Target::connect`] builds both objects over the live connection and runs
//!   the connect-time op-lock check + stale-reap
//!   (`check_stale_lock`),
//! * reboot / reconnect lifecycle and the install/uninstall
//!   [`Operation`] template drive their group through the object-safe
//!   [`OperationGroup`] seam; the concrete `impl OperationGroup for HostsGroup`
//!   binding lives in [`hostgroup`] (resolving each target's doer/check via the
//!   injected [`PlanProvider`]),
//! * repo management — [`RepoManager`] forwards `set`/`unset` through the
//!   object-safe [`SetRepo`] seam, whose concrete report impls live in
//!   `mtui-testreport`.
//!
//! Routing this machinery through seams preserves the acyclic crate graph
//! (`mtui-hosts` must not depend on `mtui-testreport`) and lets the whole
//! state machine be unit-tested offline against a `MockConnection`.

pub mod actions;
pub mod arbiter;
pub mod hostgroup;
pub mod locks;
pub mod operation;
pub mod package_querier;
pub mod parsers;
pub mod repo_manager;
pub mod spinner;

pub use actions::Command;
pub use arbiter::{HostArbiter, Owner, get_arbiter};
pub use hostgroup::{HostsGroup, LockOutcome, LostHold, LostHoldKind, LostHoldProof, RebootReport};
pub use locks::{
    Clock, ContendedSurface, LockOwner, LockRow, OpLockHolders, POOL_LOCK_PATH, PoolLock,
    RemoteLock, SystemClock, TARGET_LOCK_PATH, TargetLock, contended_lock_reason,
    sibling_holder_name,
};
pub use operation::{
    Check, CheckArgs, CheckFailure, Doer, HostOutput, HostPlan, InstallOperation, Operation,
    OperationGroup, OperationReport, PlanProvider, RebootFailure, RebootFailureCause,
    UninstallOperation,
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
use mtui_types::hostlog::{CommandLog, HostLog};
use mtui_types::package::{Package, VersionCheck};
use mtui_types::system::{System, SystemProduct};
use mtui_types::url_redaction::sanitize_urls_in_text;

#[cfg(feature = "shell")]
use crate::connection::ShellChannel;
use crate::connection::{CommandTimeout, Connection, HostKeyPolicy, SftpRead, SshConnection};
use crate::error::{HostError, Result};

/// A single reference host and its execution state.
///
/// The `Target` owns at most one [`Connection`] (a `Box<dyn Connection>` so the
/// russh [`SshConnection`] and the test [`MockConnection`] are
/// interchangeable) plus an ordered [`HostLog`] of everything run against it.
/// Commands are gated by [`TargetState`]:
///
/// * [`Enabled`](TargetState::Enabled) — run for real and record the outcome.
/// * [`Disabled`](TargetState::Disabled) — record an empty entry, touch nothing.
///
/// [`MockConnection`]: crate::MockConnection
pub struct Target {
    /// The full `host[:port]` string as supplied by the caller.
    hostname: String,
    /// The host part (everything before the first `:`), from
    /// splitting on the first `:`.
    host: String,
    /// The port part (everything after the first `:`), or empty when none was
    /// given. Kept as a string with `""`-means-default semantics.
    port: String,
    /// Per-host execution state.
    state: TargetState,
    /// Per-command no-output timeout, defaulted from
    /// [`Config::connection_timeout`](mtui_config::Config).
    timeout: CommandTimeout,
    /// SSH connect handshake budget, defaulted from
    /// [`Config::connect_timeout`](mtui_config::Config).
    connect_timeout: CommandTimeout,
    /// The host-key policy resolved from config, used when [`connect`] builds
    /// the transport.
    ///
    /// [`connect`]: Target::connect
    policy: HostKeyPolicy,
    /// The ordered command log for this host.
    out: HostLog,
    /// The live connection, or `None` until [`connect`](Target::connect) (or a
    /// test injection) supplies one.
    connection: Option<Box<dyn Connection>>,
    /// The parsed host system (base product + addons). Defaults to an unknown
    /// system until [`parse_system`] populates it via
    /// [`set_system`](Target::set_system); [`PackageQuerier`] reads it to choose
    /// the rpm-vs-dpkg query path.
    system: System,
    /// Whether the host is a transactional (read-only-root) system, set
    /// alongside [`system`](Self::system).
    transactional: Transactional,
    /// The config this target was built from, retained so
    /// [`connect`](Target::connect) can build the operation [`TargetLock`] with
    /// the session identity / reap / wait settings.
    config: Config,
    /// The operation lock (`/var/lock/mtui.lock`), built in
    /// [`connect`](Target::connect) from a clone of this target's connection.
    /// `None` until connected. Drives [`unlock`](Target::unlock) and the
    /// [`RepoManager`] unknown-cmd force-unlock safeguard.
    lock: Option<TargetLock>,
    /// The registry [`connect`](Target::connect) hands the operation lock, so
    /// it can tell the process's other targets' holds from its own.
    op_lock_holders: OpLockHolders,
    /// The pool-claim lock (`/var/lock/mtui-pool.lock`), built in
    /// [`connect`](Target::connect) / [`with_connection`](Target::with_connection)
    /// from a clone of this target's connection and seeded with [`rrid`](Self::rrid).
    /// `None` until connected. Drives
    /// [`pool_unlock`](Target::pool_unlock).
    pool_lock: Option<PoolLock>,
    /// The owning template's RRID, used as the [`PoolLock`] ownership identity.
    /// Empty for directly-constructed reports that
    /// never use pool selection; the report layer pushes it down via
    /// [`set_rrid`](Self::set_rrid).
    rrid: String,
    /// The per-host packages tracked across an update. Each entry carries the
    /// metadata-`required` version and, once [`query_versions`](Target::query_versions)
    /// runs, the installed `current` version; `perform_update`'s package check
    /// records `before`/`after` here. Kept as an ordered `Vec` for deterministic
    /// iteration; seeded via [`set_packages`](Target::set_packages).
    packages: Vec<Package>,
    /// Optional interactive command-timeout prompt, applied to the transport in
    /// [`connect`](Target::connect) via
    /// [`SshConnection::with_timeout_prompt`](crate::connection::SshConnection::with_timeout_prompt).
    /// `None` (the default, and always headless / under `mtui-mcp`) keeps a
    /// no-output timeout an immediate abort; the composition root installs a
    /// [`Prompter`](crate::prompter::Prompter)-backed prompt via
    /// [`set_timeout_prompt`](Target::set_timeout_prompt) for the REPL.
    timeout_prompt: Option<crate::connection::TimeoutPrompt>,
    /// Outcome of the last SFTP upload attempted via
    /// [`sftp_put`](Target::sftp_put) / [`sftp_put_bytes`](Target::sftp_put_bytes),
    /// exposed through [`last_upload`](Target::last_upload) so the `put` command
    /// can aggregate per-host success/failure. The error is kept as a `String`
    /// (not [`HostError`]) so the field stays `Clone`/simple. `None` means "not
    /// attempted": a fresh target, or a [`Disabled`](TargetState::Disabled) host
    /// the fan-out treats as skipped.
    last_upload: Option<std::result::Result<(), String>>,
    /// Outcome of the last SFTP download attempted via
    /// [`sftp_get`](Target::sftp_get), exposed through
    /// [`last_download`](Target::last_download). Same encoding as
    /// [`last_upload`](Self::last_upload): `Some(Ok)` on success/dry-run,
    /// `Some(Err(reason))` on failure, `None` when skipped (disabled) or not yet
    /// attempted.
    last_download: Option<std::result::Result<(), String>>,
    /// Outcome of the last repo change fanned out via
    /// [`RepoManager::run_zypper`], exposed through
    /// [`last_repo`](Target::last_repo). `run_zypper` runs several `zypper`
    /// commands per host and only the *last* command's exit lands in the
    /// [`HostLog`], so `lasterr()`/`lastexit()` cannot report an earlier
    /// `ar`/`rr` failure that the trailing `ref` masks; this field aggregates the
    /// whole run's verdict. `None` means "not attempted for this report" — a
    /// report with no RRID yet, or one of the `SetRepo` stubs in the test tree
    /// that never drives `run_zypper` — and every consumer must treat it as
    /// benign, the same as [`last_upload`](Self::last_upload)'s `None`.
    last_repo: Option<std::result::Result<RepoOutcome, RepoFailure>>,
    /// Where the test update repositories this session added here stand.
    test_repos: TestRepos,
    /// Packages this session's `install` put here that no later `uninstall`
    /// removed.
    installed: std::collections::BTreeSet<String>,
    /// How far the last [`close`](Target::close) got with releasing the
    /// operation lock.
    lock_release: CloseRelease,
    /// How far the last [`close`](Target::close) got with releasing the pool
    /// claim.
    pool_release: CloseRelease,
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
    /// Packages the session's `install` put on the host and no later
    /// `uninstall` removed.
    pub installed: Vec<String>,
}

impl HostLeftovers {
    /// Whether nothing was left.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.operation_lock.is_none()
            && self.pool_claim.is_none()
            && !self.test_repos.is_left()
            && self.installed.is_empty()
    }
}

/// Builds the placeholder [`System`] a freshly-constructed [`Target`] carries
/// before it has been parsed — an `unknown` base with no addons, the sentinel
/// system value prior to a parse.
fn unknown_system() -> System {
    System::new(
        SystemProduct::new("unknown", "", ""),
        Default::default(),
        false,
    )
}

impl Target {
    /// Builds an **unconnected** target from config, with default state.
    ///
    /// The `hostname` is split on the first `:` into `host`/`port`:
    /// `"h.example:2222"` yields host `h.example`
    /// and port `2222`; a bare `"h.example"` yields an empty port. The timeout
    /// and host-key policy are taken from `config`. Call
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
            rrid: String::new(),
            packages: Vec::new(),
            timeout_prompt: None,
            last_upload: None,
            last_download: None,
            last_repo: None,
            test_repos: TestRepos::NotAdded,
            installed: std::collections::BTreeSet::new(),
            lock_release: CloseRelease::Unfinished,
            pool_release: CloseRelease::Unfinished,
        }
    }

    /// Builds a target around an already-established [`Connection`], with
    /// [`Config::default`].
    ///
    /// This is the offline test seam: inject a
    /// [`MockConnection`](crate::MockConnection) so the whole state machine can
    /// be exercised without a live host. The timeout and policy carry defaults;
    /// they are unused when a connection is pre-supplied. Use
    /// [`with_connection_and_config`](Self::with_connection_and_config) when the
    /// test needs a non-default config (e.g. `lock_reap_stale`).
    #[must_use]
    pub fn with_connection(
        hostname: impl Into<String>,
        state: TargetState,
        connection: Box<dyn Connection>,
    ) -> Self {
        Self::with_connection_and_config(&Config::default(), hostname, state, connection)
    }

    /// Builds a target around an already-established [`Connection`], from an
    /// explicit `config`.
    ///
    /// Same offline test seam as [`with_connection`](Self::with_connection), for
    /// tests that need to exercise a non-default config value (e.g.
    /// `lock_reap_stale`) without a live host.
    #[must_use]
    pub fn with_connection_and_config(
        config: &Config,
        hostname: impl Into<String>,
        state: TargetState,
        connection: Box<dyn Connection>,
    ) -> Self {
        let hostname = hostname.into();
        let (host, port) = split_host_port(&hostname);
        let config = config.clone();
        // Build the operation lock from a clone of the injected connection so
        // the test seam mirrors the connected state: `unlock` / the RepoManager
        // force-unlock safeguard have a live lock without a `connect()` call.
        // The clone shares the mock's scripted state (`Arc`), so a lock SFTP op
        // is observable through the original handle.
        let lock = Some(TargetLock::new(connection.clone_box(), &config));
        // Build the pool-claim lock from a clone of the injected connection too,
        // so the test seam mirrors the connected state (a fresh target has no
        // RRID yet — the report layer pushes it down via `set_rrid`).
        let pool_lock = Some(PoolLock::new(
            connection.clone_box(),
            &config,
            String::new(),
        ));
        Self {
            hostname,
            host,
            port,
            state,
            timeout: CommandTimeout::default(),
            connect_timeout: CommandTimeout::from_secs(60),
            policy: HostKeyPolicy::default(),
            out: HostLog::new(),
            connection: Some(connection),
            system: unknown_system(),
            transactional: Transactional::No,
            config,
            lock,
            op_lock_holders: OpLockHolders::default(),
            pool_lock,
            rrid: String::new(),
            packages: Vec::new(),
            timeout_prompt: None,
            last_upload: None,
            last_download: None,
            last_repo: None,
            test_repos: TestRepos::default(),
            installed: std::collections::BTreeSet::new(),
            lock_release: CloseRelease::Unfinished,
            pool_release: CloseRelease::Unfinished,
        }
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

    /// The parsed host system (base product + addons).
    ///
    /// Returns the `unknown` placeholder until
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
    ///
    /// The `Target` owns the timeout directly (defaulted from
    /// [`Config::connection_timeout`](mtui_config::Config)).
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

    /// Returns a [`RepoManager`] bound to this target for zypper-repo lifecycle.
    ///
    /// The repo manager borrows `self`
    /// *mutably* — it issues commands and, on the unknown-cmd safeguard, force-
    /// unlocks the target. It hands out a fresh binding over the live target
    /// each call.
    #[must_use]
    pub fn repo_manager(&mut self) -> RepoManager<'_> {
        RepoManager::new(self)
    }

    /// Releases this target's operation lock, best-effort.
    ///
    /// Delegates to the operation
    /// [`TargetLock::unlock`], swallowing a [`HostError::TargetLocked`] (the
    /// lock is held by another owner and `force` was not set) so a cleanup path
    /// never fails the caller. With `force = true` a foreign lock is
    /// removed anyway (the [`RepoManager`] unknown-cmd safeguard uses this).
    ///
    /// A no-op when the target is not connected (no lock built yet).
    pub async fn unlock(&mut self, force: bool) {
        let _ = self.unlock_reporting(force).await;
    }

    /// Releases this target's operation lock, returning the raw outcome so the
    /// group [`unlock`](HostsGroup::unlock) fan-out can distinguish a benign
    /// contended lock ([`HostError::TargetLocked`]) from a real transport
    /// failure. Unlike [`unlock`](Self::unlock) — which swallows both — this
    /// still logs each branch but hands the result back to the caller.
    ///
    /// `Ok(())` means released (or a no-op: not connected, or nothing to
    /// release). `Err(HostError::TargetLocked(_))` means the lock is held by
    /// another owner (benign contention). Any other `Err` is a real failure.
    ///
    /// # Errors
    ///
    /// Propagates [`HostError::TargetLocked`] for a foreign-owned lock and any
    /// transport error from the underlying [`TargetLock::unlock`].
    async fn unlock_reporting(&mut self, force: bool) -> Result<()> {
        let Some(lock) = self.lock.as_mut() else {
            tracing::debug!(host = %self.hostname, "unlock: no lock (not connected)");
            return Ok(());
        };
        match lock.unlock(force).await {
            Ok(()) => Ok(()),
            Err(HostError::TargetLocked(msg)) => {
                tracing::debug!(host = %self.hostname, %msg, "unlock: lock held by another owner, ignoring");
                Err(HostError::TargetLocked(msg))
            }
            Err(e) => {
                tracing::warn!(host = %self.hostname, error = %e, "unlock failed");
                Err(e)
            }
        }
    }

    /// Whether **this** target object took the operation lock and stamped it
    /// with no comment.
    ///
    /// A non-empty comment marks an *exclusive* hold (see
    /// [`RemoteLock::comment`]) — the PI assignment lock, an operator's
    /// `lock -c <text>` — which this deliberately excludes; the operation flows
    /// all stamp an empty comment.
    ///
    /// Purely in-memory (no remote I/O): it answers "did *this* host group
    /// acquire this lock", which the remote line cannot, because wire ownership
    /// is per-process. `false` for an unconnected target, one that never locked,
    /// one that already released, and one holding a comment-marked (exclusive)
    /// reservation.
    #[must_use]
    pub fn holds_unmarked_operation_lock(&self) -> bool {
        self.lock.as_ref().is_some_and(TargetLock::holds_unmarked)
    }

    /// Whether **this** target object took the operation lock, marked or not.
    ///
    /// Unlike
    /// [`holds_unmarked_operation_lock`](Self::holds_unmarked_operation_lock),
    /// a comment-marked hold counts too. Backs the `unlock` command's plain
    /// (no `--force`) path, so `lock -c "reservation"` stays releasable by a
    /// plain `unlock` in the same session.
    #[must_use]
    pub fn holds_operation_lock(&self) -> bool {
        self.lock.as_ref().is_some_and(TargetLock::holds)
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
    /// operation lock, if one does.
    ///
    /// Purely in-memory, so it can tell a hold that only another template or
    /// session of this process can release from a foreign one.
    #[must_use]
    pub(crate) fn sibling_operation_holder(&self) -> Option<String> {
        self.lock.as_ref().and_then(TargetLock::sibling_label)
    }

    /// Whether this target has a built operation lock, i.e. is connected.
    ///
    /// No remote I/O: an unconnected target ([`Target::new`], never
    /// [`connect`](Self::connect)ed) never built a [`TargetLock`], so a group
    /// fan-out can tell "nothing to attempt" apart from "attempted and found
    /// unlocked" before touching the wire.
    #[must_use]
    pub(crate) fn has_operation_lock(&self) -> bool {
        self.lock.is_some()
    }

    /// [`has_operation_lock`](Self::has_operation_lock) for the pool claim.
    #[must_use]
    pub(crate) fn has_pool_lock(&self) -> bool {
        self.pool_lock.is_some()
    }

    /// Sets the owning template's RRID, the [`PoolLock`] ownership identity.
    ///
    /// The report layer pushes the RRID down onto each target (see
    /// `HostsGroup::set_rrid`) so a pool claim already built for a connected
    /// target adopts the identity too. The RRID is pushed down after the fact
    /// because the target is
    /// built before the report that owns it is known.
    pub fn set_rrid(&mut self, rrid: impl Into<String>) {
        self.rrid = rrid.into();
        if let Some(pool) = self.pool_lock.as_mut() {
            pool.set_rrid(self.rrid.clone());
        }
        if let Some(lock) = self.lock.as_mut() {
            lock.set_label(self.rrid.clone());
        }
    }

    /// The operation-lock comment this session stamped, if it holds the lock.
    ///
    /// A reboot wipes `/var/lock` but not this record; the reboot lifecycle
    /// re-applies exactly this comment.
    #[must_use]
    pub(crate) fn held_lock_comment(&self) -> Option<String> {
        self.lock.as_ref()?.held_comment()
    }

    /// The pool-claim comment this session stamped, if it holds the claim.
    ///
    /// See [`held_lock_comment`](Self::held_lock_comment).
    #[must_use]
    pub(crate) fn held_pool_comment(&self) -> Option<String> {
        self.pool_lock.as_ref()?.held_comment()
    }

    /// Drops this session's in-memory operation-lock record after the remote
    /// lock proved to be another owner's — a hold lost across a reboot that a
    /// re-take refused to overwrite. The remote file is untouched; a later
    /// plain `unlock` then correctly reports the session holds nothing instead
    /// of trying to release someone else's lock.
    pub(crate) fn forget_operation_hold(&mut self) {
        if let Some(lock) = self.lock.as_mut() {
            lock.mark_released();
        }
    }

    /// [`forget_operation_hold`](Self::forget_operation_hold) for the pool claim.
    pub(crate) fn forget_pool_hold(&mut self) {
        if let Some(pool) = self.pool_lock.as_mut() {
            pool.mark_released();
        }
    }

    /// Releases this target's pool claim, best-effort.
    ///
    /// Delegates to `PoolLock::unlock`
    /// (RRID-based ownership), swallowing a [`HostError::TargetLocked`] (the
    /// claim is owned by another template and `force` was not set) so a cleanup
    /// path never fails. A no-op when the target is not connected (no pool lock
    /// built yet).
    pub async fn pool_unlock(&mut self, force: bool) {
        let _ = self.pool_unlock_reporting(force).await;
    }

    /// Releases this target's pool claim, returning the raw outcome for the
    /// group [`pool_unlock_collecting`](HostsGroup::pool_unlock_collecting)
    /// fan-out. Mirrors [`unlock_reporting`](Self::unlock_reporting), with
    /// RRID-based ownership in place of PID.
    ///
    /// # Errors
    ///
    /// Propagates [`HostError::TargetLocked`] for a foreign-owned claim and any
    /// transport error from the underlying `PoolLock::unlock`.
    async fn pool_unlock_reporting(&mut self, force: bool) -> Result<()> {
        let Some(pool) = self.pool_lock.as_mut() else {
            tracing::debug!(host = %self.hostname, "pool_unlock: no pool lock (not connected)");
            return Ok(());
        };
        match pool.unlock(force).await {
            Ok(()) => Ok(()),
            Err(HostError::TargetLocked(msg)) => {
                tracing::debug!(host = %self.hostname, %msg, "pool_unlock: claim held by another template, ignoring");
                Err(HostError::TargetLocked(msg))
            }
            Err(e) => {
                tracing::warn!(host = %self.hostname, error = %e, "pool_unlock failed");
                Err(e)
            }
        }
    }

    /// Claims this target's remote pool lock with `comment` (the
    /// `mtui pool <RRID> [<owner>]` stamp), returning whether the claim was won.
    ///
    /// Delegates to `PoolLock::try_claim`
    /// (RRID-based ownership). `true` when this session now holds the remote
    /// claim (freshly won or already ours); `false` when another process holds
    /// it — the caller then drops the host so a sibling can be tried. A
    /// not-connected target (no pool lock built) returns `false`.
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

    /// Acquires this target's operation lock with `comment`.
    ///
    /// Delegates to
    /// [`TargetLock::lock`]. A no-op when the target is not connected (no lock
    /// built yet), matching the group fan-out's tolerance of unconnected hosts.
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

    /// Reports whether this target's operation lock is currently held.
    ///
    /// Delegates to
    /// [`TargetLock::is_locked`]. Returns `false` when the target is not
    /// connected (no lock built yet).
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

    /// Reports the RRID claiming this target's pool lock, if any.
    ///
    /// `None` when the target is not connected (no pool lock built yet) or the
    /// pool claim is unset; `Some(rrid)` when claimed, parsed from the
    /// `mtui pool <RRID> [<owner>]` stamp — `Some(String::new())` when the
    /// claim exists but its comment is not that shape (still claimed, just
    /// unparseable).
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
        let snap = pool.snapshot().await?;
        if snap.invalid {
            return Ok(Some(String::new()));
        }
        if snap.lock.user.is_empty() {
            return Ok(None);
        }
        Ok(Some(snap.rrid))
    }

    /// Returns this target's operation lock, loaded, for inspecting ownership.
    ///
    /// The group [`update_lock`](HostsGroup::update_lock) fan-out needs to read
    /// [`is_mine`](TargetLock::is_mine) / [`time`](TargetLock::time) /
    /// [`locked_by`](TargetLock::locked_by) / [`comment`](TargetLock::comment)
    /// after establishing the host is locked. `None` when not connected.
    fn lock_mut(&mut self) -> Option<&mut TargetLock> {
        self.lock.as_mut()
    }

    /// The operation lock's owner as of its last load, with no remote read.
    ///
    /// Only meaningful right after a call that failed with
    /// [`HostError::TargetLocked`], which loads before it reports; see
    /// [`TargetLock::loaded_owner`]. Default (empty) when not connected.
    #[must_use]
    pub(crate) fn loaded_lock_owner(&self) -> LockOwner {
        self.lock
            .as_ref()
            .map(TargetLock::loaded_owner)
            .unwrap_or_default()
    }

    /// [`loaded_lock_owner`](Self::loaded_lock_owner) for the pool claim.
    #[must_use]
    pub(crate) fn loaded_pool_owner(&self) -> LockOwner {
        self.pool_lock
            .as_ref()
            .map(PoolLock::loaded_owner)
            .unwrap_or_default()
    }

    /// Resolves this target's current lock ownership into a [`LockRow`].
    ///
    /// Reads the current lock ownership:
    /// loads the operation lock (or the pool-claim lock when `pool` is `true`),
    /// then reads `is_mine` / `time` / `locked_by` / `comment` — the same
    /// resolution [`update_lock`](HostsGroup::update_lock) performs — and returns
    /// the already-resolved (sync) values so the display layer stays sync. An
    /// unconnected target (no built lock) resolves to the empty, unlocked row.
    ///
    /// Best-effort: a read error on an individual accessor
    /// degrades to its default rather than aborting the whole `list_locks`
    /// fan-out.
    pub async fn lock_status(&mut self, pool: bool) -> LockRow {
        self.try_lock_status(pool).await.unwrap_or_default()
    }

    /// [`lock_status`](Self::lock_status) that propagates the read error.
    ///
    /// # Errors
    ///
    /// Propagates any transport error raised while reading the remote lock file.
    pub async fn try_lock_status(&mut self, pool: bool) -> Result<LockRow> {
        if pool {
            let Some(lock) = self.pool_lock.as_mut() else {
                return Ok(LockRow::default());
            };
            // Single remote read; every field is derived from the snapshot.
            let snap = lock.snapshot().await?;
            if snap.invalid {
                return Ok(LockRow::invalid());
            }
            if snap.lock.user.is_empty() {
                return Ok(LockRow::default());
            }
            let time = snap.lock.display_time();
            Ok(LockRow {
                is_locked: true,
                is_mine: snap.is_mine,
                locked_by: snap.lock.user,
                time,
                // A pool claim's detail is the owning template's RRID (parsed
                // from the `mtui pool <RRID> [<owner>]` stamp), not the raw
                // comment the operation lock carries.
                comment: snap.rrid,
                sibling: None,
                invalid: false,
            })
        } else {
            let Some(lock) = self.lock.as_mut() else {
                return Ok(LockRow::default());
            };
            // Single remote read; every field is derived from the snapshot.
            let snap = lock.snapshot().await?;
            if snap.invalid {
                return Ok(LockRow::invalid());
            }
            if snap.lock.user.is_empty() {
                return Ok(LockRow::default());
            }
            let time = snap.lock.display_time();
            Ok(LockRow {
                is_locked: true,
                is_mine: snap.is_mine,
                locked_by: snap.lock.user,
                time,
                comment: snap.lock.comment,
                sibling: snap.sibling,
                invalid: false,
            })
        }
    }

    /// Reads the host's current boot id.
    ///
    /// Runs
    /// `cat /proc/sys/kernel/random/boot_id` (regenerated on every boot) and
    /// returns the trimmed stdout, or `""` if the value cannot be read (no
    /// connection, command failure, or empty output). Used by the group reboot
    /// lifecycle to confirm a host actually rebooted.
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

    /// Sends `command` without waiting for it to return.
    ///
    /// Dispatches via
    /// [`Connection::fire_and_forget`]. The command is expected to drop the SSH
    /// connection, so callers follow up with [`reconnect`](Self::reconnect).
    ///
    /// A dispatch failure is logged **and returned**: the link is torn down
    /// only after the dispatch succeeds, so a failure leaves the session live
    /// and the reconnect that follows returns immediately — which is precisely
    /// how a reboot that never happened used to read as one that did. An
    /// unconnected target reports [`ReconnectFailed`](HostError::ReconnectFailed),
    /// not [`RebootNotDispatched`](HostError::RebootNotDispatched), because the
    /// latter asserts the host is still reachable.
    async fn reboot(&mut self, command: &str) -> Result<()> {
        let Some(conn) = self.connection.as_mut() else {
            tracing::error!(host = %self.hostname, "reboot on unconnected target");
            // Deliberately *not* `RebootNotDispatched`: that variant asserts
            // the host is still reachable, and a target with no connection at
            // all is the least reachable state there is. Claiming otherwise
            // would route a rollback at a host nothing can talk to.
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

    /// The post-reboot reconnect attempt budget (`[connection]
    /// reboot_retries`) this target was built with, for callers driving the
    /// reboot lifecycle (`HostsGroup::reboot`/`reboot_transactional`).
    #[must_use]
    fn reboot_retries(&self) -> usize {
        self.config.reboot_retries as usize
    }

    /// Re-establishes the transport after a reboot dropped it.
    ///
    /// Delegates to
    /// [`Connection::reconnect`], which encapsulates the bounded retry +
    /// backoff loop. A no-op when the target is not
    /// connected.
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
            self.lock_release = CloseRelease::of(&self.unlock_reporting(false).await);
            // Only a claim this session took is its to release; a same-RRID claim
            // by another session of the same user is indistinguishable on the host.
            self.pool_release = if self.held_pool_comment().is_some() {
                CloseRelease::of(&self.pool_unlock_reporting(false).await)
            } else {
                CloseRelease::Attempted
            };
        } else {
            self.lock_release = CloseRelease::LinkDown;
            self.pool_release = CloseRelease::LinkDown;
            tracing::debug!(host = %self.hostname, "close: not connected");
        }

        // Session teardown: the dispatch result is deliberately discarded here.
        // `close` has already released the locks and there is no reconnect to
        // follow, so there is nothing left to verify or to repair — unlike the
        // operation paths, where a lost reboot silently invalidates the verdict.
        // `reboot` logs the failure at ERROR either way.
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

    /// Records the parsed host system and its transactional flag.
    ///
    /// Called with the pair returned by
    /// [`parse_system`] once a connection is live; the
    /// two values always move together (they are set in the same parse step).
    pub fn set_system(&mut self, system: System, transactional: impl Into<Transactional>) {
        self.system = system;
        self.transactional = transactional.into();
    }

    /// Re-parses the host's system/product over the live connection and records
    /// the result.
    ///
    /// Driven by the `reload_products`
    /// command: re-runs [`parse_system`] and stores the
    /// `(System, transactional)` pair via [`set_system`](Self::set_system). On
    /// failure the previously recorded system is left untouched.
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

    /// Seeds the tracked packages (each carrying its metadata-`required`
    /// version).
    ///
    /// The report builds the tracked package list
    /// from its metadata. Here the report supplies
    /// the already-resolved [`Package`] list (name + `required`) at the start of
    /// an update flow, keeping the metadata/product resolution in
    /// `mtui-testreport` and off this crate.
    pub fn set_packages(&mut self, packages: Vec<Package>) {
        self.packages = packages;
    }

    /// Records that this session's `install` put `packages` on the host.
    pub fn note_installed(&mut self, packages: &[String]) {
        self.installed.extend(packages.iter().cloned());
    }

    /// Records that this session's `uninstall` removed `packages` from the host.
    pub fn note_uninstalled(&mut self, packages: &[String]) {
        for p in packages {
            self.installed.remove(p);
        }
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
    /// one the close did not release.
    #[must_use]
    pub fn leftovers(&self) -> HostLeftovers {
        HostLeftovers {
            operation_lock: self.holds_operation_lock().then_some(self.lock_release),
            pool_claim: self
                .held_pool_comment()
                .is_some()
                .then_some(self.pool_release),
            test_repos: self.test_repos,
            installed: self.installed.iter().cloned().collect(),
        }
    }

    /// Installs the interactive command-timeout prompt applied by the next
    /// [`connect`](Target::connect).
    ///
    /// The composition root (`mtui-cli`) wires a
    /// [`Prompter`](crate::prompter::Prompter)-backed prompt here for the REPL so
    /// a stuck command asks the user whether to keep waiting; headless callers
    /// (`mtui-mcp`) leave it unset and a timeout aborts immediately.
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

    /// Queries the installed versions of the tracked packages and records them
    /// as each package's `current` check.
    ///
    /// Runs the
    /// [`PackageQuerier`] over `self.packages` and sets `current` from the
    /// result: [`VersionCheck::NotInstalled`] when the query ran and found the
    /// package not installed, [`VersionCheck::NotChecked`] when the query
    /// never answered for it at all (#437). A no-op when no
    /// packages are tracked. Only meaningful for an
    /// [`Enabled`](TargetState::Enabled) host; other states record nothing, as
    /// their `run` does not touch a live connection.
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

    /// Appends a history entry to the remote `/var/log/mtui.log`.
    ///
    /// On **enabled** hosts only, writes one
    /// `timestamp:user:field1:field2…\n` line (Unix-epoch-seconds timestamp,
    /// `config.session_user`, then the colon-joined `fields`). The wire format is
    /// shared with every other mtui on the fleet (including older releases) and
    /// read back by `list_history`, so it is preserved byte-for-byte.
    ///
    /// This sends only the
    /// new line via [`sftp_append`](Connection::sftp_append), which appends at
    /// end-of-file and creates the file if it is missing. Unlike the former
    /// read-concatenate-rewrite emulation, the cost per entry is now O(1) in the
    /// line size (not O(history)), and concurrent writers (several mtui
    /// processes, including older releases, sharing the host) no longer clobber
    /// one another's entries.
    ///
    /// Best-effort: a write failure (read-only or full remote
    /// fs, unconnected host) is logged and swallowed so a bookkeeping write never
    /// aborts the operation it records.
    pub async fn add_history(&mut self, fields: &[String]) {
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

    /// Runs the connect-time lock check + stale-reap on the operation
    /// lock.
    ///
    /// If the host is locked by a prior session, reap it
    /// when it is old enough ([`TargetLock::reap_if_stale`]), otherwise warn who
    /// holds it. Operates on the operation lock only, so it is independent of the
    /// session RRID (that is the pool lock's concern).
    ///
    /// Best-effort: a transport error
    /// while reading the remote lock is logged and swallowed rather than failing
    /// the connect — an unreadable lock must not block the host.
    async fn check_stale_lock(&mut self) {
        let Some(lock) = self.lock.as_mut() else {
            return;
        };
        match lock.is_locked().await {
            Ok(false) => {}
            Ok(true) => match lock.reap_if_stale().await {
                Ok(true) => {} // reaped; `reap_if_stale` already warned.
                Ok(false) => match lock.locked_by_msg().await {
                    Ok(msg) => tracing::warn!("{msg}"),
                    Err(e) => tracing::warn!(
                        host = %self.hostname, error = %e,
                        "connect: reading lock owner failed"
                    ),
                },
                Err(e) => tracing::warn!(
                    host = %self.hostname, error = %e,
                    "connect: stale-lock reap failed"
                ),
            },
            Err(e) => tracing::warn!(
                host = %self.hostname, error = %e,
                "connect: lock check failed"
            ),
        }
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
            // Wire the interactive command-timeout prompt when the composition
            // root supplied one (REPL); headless targets leave it unset
            // (immediate abort).
            let conn = match &self.timeout_prompt {
                Some(prompt) => conn.with_timeout_prompt(prompt.clone()),
                None => conn,
            };
            let conn =
                conn.with_reboot_budget(std::time::Duration::from_secs(self.config.reboot_timeout));
            let conn: Box<dyn Connection> = Box::new(conn);
            // Build the operation lock over a clone of the live connection.
            // The lock uses this handle for its SFTP-based lock
            // protocol and force-unlock.
            let mut lock = TargetLock::new(conn.clone_box(), &self.config);
            lock.set_holders(self.op_lock_holders.clone());
            lock.set_label(self.rrid.clone());
            self.lock = Some(lock);
            // Pool claims use a separate remote file + RRID-based ownership.
            self.pool_lock = Some(PoolLock::new(
                conn.clone_box(),
                &self.config,
                self.rrid.clone(),
            ));
            self.connection = Some(conn);
        } else {
            tracing::debug!(host = %self.hostname, "already connected; skipping re-dial");
        }
        Ok(())
    }

    /// Establishes the SSH transport for this target and parses its system.
    ///
    /// Builds an [`SshConnection`] from the
    /// host/port/timeout/policy resolved at construction, builds the two
    /// remote locks over it, runs the connect-time lock check + stale-reap
    /// (`check_stale_lock`), then — in
    /// post-dial ordering — parses the system/product
    /// ([`parse_system`]) and queries installed package
    /// versions ([`Target::query_versions`]). If a connection is already
    /// attached (e.g. a test-injected
    /// [`MockConnection`](crate::MockConnection)), the dial + lock-building
    /// step is skipped, but the check/parse/query steps still run — this is what
    /// lets the whole flow be unit-tested against a scripted `MockConnection`
    /// without a live socket.
    ///
    /// System parsing is retried a few times on a transient SFTP failure (a
    /// connect-time timeout that would otherwise strand the host at the
    /// `unknown` sentinel); if it still fails after the retry budget, `connect()`
    /// returns the error so the caller drops the host — a `parse_system` failure
    /// is not swallowed. (This differs from
    /// [`reload_system`](Target::reload_system), which degrades to the sentinel
    /// because the host is already a live group member there.) The
    /// reboot/reconnect/operation lifecycle is bound in
    /// `hostgroup` — see the module docs.
    ///
    /// # Errors
    ///
    /// Propagates [`HostError::Connect`] / [`HostError::Auth`] from
    /// [`SshConnection::connect`] when the host is unreachable or auth fails, and
    /// the last [`parse_system`] error when the system
    /// cannot be parsed after the retry budget is exhausted.
    pub async fn connect(&mut self) -> Result<()> {
        self.dial().await?;

        // Check the operation lock and
        // reap it if stale, otherwise warn who holds it. Runs whether the
        // connection was just dialed or already attached, matching the
        // parse/query steps below.
        self.check_stale_lock().await;

        // Post-dial ordering: parse the system/product then
        // query versions. Runs whether the connection was just dialed
        // or already attached, so a short-circuited re-`connect()` still picks
        // up the real system instead of leaving the `unknown` sentinel.
        //
        // `parse_system` already resolves the non-SUSE branch internally
        // (`SftpNotFound` on `/etc/products.d` → `/etc/os-release` fallback), so
        // a propagated `Err` here is an *unexpected* failure — in practice a
        // transient SFTP timeout on a freshly-dialed session. A single such
        // timeout used to leave the host permanently `unknown--` for the rest of
        // the session (never seeded, `list_packages` shows blanks, refhosts
        // drift spuriously warns), even though SSH itself is fine. Retry a few
        // times with a short backoff so a transient stall self-heals.
        //
        // A parse failure propagates out of `connect()` and the caller drops the
        // host: a host we cannot parse (after retries) is unusable
        // (no system ⇒ no seed, no doer/repo resolution), so surface the error
        // rather than keep an `unknown--` zombie in the group.
        if let Some(conn) = self.connection.as_mut() {
            const PARSE_RETRIES: u32 = 3;
            let mut attempt = 0;
            loop {
                match parsers::parse_system(conn.as_mut()).await {
                    Ok((system, transactional)) => {
                        self.set_system(system, transactional);
                        break;
                    }
                    Err(e) if attempt < PARSE_RETRIES => {
                        attempt += 1;
                        tracing::warn!(
                            host = %self.hostname, error = %e, attempt,
                            "connect: system parse failed; retrying"
                        );
                        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    }
                    Err(e) => {
                        tracing::error!(
                            host = %self.hostname, error = %e, attempts = attempt + 1,
                            "connect: system parse failed after retries; dropping host"
                        );
                        return Err(e);
                    }
                }
            }
        }
        self.query_versions().await;

        Ok(())
    }

    /// Runs `command` on the host, gated by [`TargetState`].
    ///
    /// * [`Enabled`](TargetState::Enabled): delegates to
    ///   [`Connection::run`] and records the resulting [`CommandLog`]. A
    ///   [`HostError::Timeout`] is caught and recorded with the `-1`
    ///   exit-code sentinel; **any** other connection error is logged and
    ///   likewise recorded as `-1` — never propagated, a
    ///   catch-all so one bad host never aborts a group fan-out.
    /// * [`Disabled`](TargetState::Disabled): records an empty entry and does
    ///   nothing else.
    async fn run(&mut self, command: &str) {
        match self.state {
            TargetState::Enabled => {
                // The command may embed repository credentials: it runs as
                // given, but only this masked copy is logged or stored.
                let shown = sanitize_urls_in_text(command);
                tracing::debug!(host = %self.hostname, command = %shown, "running");
                let log = match self.connection.as_mut() {
                    Some(conn) => match conn.run(command).await {
                        Ok(log) => log.with_urls_masked(),
                        Err(HostError::Timeout { .. }) => {
                            tracing::error!(
                                host = %self.hostname, command = %shown, "command timed out"
                            );
                            CommandLog::new(shown, "", "", -1, 0).with_flags(false, true)
                        }
                        Err(e) => {
                            tracing::error!(
                                host = %self.hostname, command = %shown,
                                error = %sanitize_urls_in_text(&e.to_string()),
                                "failed to run command"
                            );
                            CommandLog::new(shown, "", "", -1, 0)
                        }
                    },
                    None => {
                        tracing::error!(
                            host = %self.hostname, command = %shown,
                            "run on unconnected target"
                        );
                        CommandLog::new(shown, "", "", -1, 0)
                    }
                };
                self.out.push(log);
            }
            TargetState::Disabled => {
                self.out.push(CommandLog::new("", "", "", 0, 0));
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
    ///
    /// Modelling the empty case as `None` keeps the type honest — no serialized
    /// contract depends on the empty-string form.
    #[must_use]
    pub fn lastexit(&self) -> Option<i16> {
        self.out.last().map(|e| e.exitcode)
    }

    /// The outcome of the last SFTP upload, or `None` when none was attempted.
    ///
    /// `Some(Ok(()))` is a successful transfer; `Some(Err(reason))`
    /// carries the per-host failure message. `None` means the host was skipped
    /// ([`Disabled`](TargetState::Disabled)) or nothing has been uploaded yet.
    /// The `put` command aggregates these across the group.
    #[must_use]
    pub fn last_upload(&self) -> Option<&std::result::Result<(), String>> {
        self.last_upload.as_ref()
    }

    /// The outcome of the last SFTP download, or `None` when none was attempted.
    ///
    /// Same encoding as [`last_upload`](Self::last_upload): `Some(Ok(()))` is a
    /// successful transfer, `Some(Err(reason))` a per-host failure,
    /// `None` a skipped ([`Disabled`](TargetState::Disabled)) or not-yet-attempted
    /// host. The `get` command aggregates these across the group.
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

    /// Records the outcome of a repo change run for the `set_repo` aggregation.
    ///
    /// Called by [`RepoManager::run_zypper`] once per host after its multi-command
    /// zypper run, so [`last_repo`](Self::last_repo) reflects the whole run rather
    /// than only the trailing `ref`.
    fn set_last_repo(&mut self, outcome: std::result::Result<RepoOutcome, RepoFailure>) {
        self.last_repo = Some(outcome);
    }

    /// Uploads a local file to the host over SFTP, gated by [`TargetState`].
    ///
    /// [`Enabled`](TargetState::Enabled) delegates to
    /// [`Connection::sftp_put`]; a transfer error is logged, not propagated.
    /// [`Disabled`](TargetState::Disabled) does nothing.
    async fn sftp_put(&mut self, local: &Path, remote: &Path) {
        match self.state {
            TargetState::Enabled => {
                let Some(conn) = self.connection.as_mut() else {
                    tracing::error!(host = %self.hostname, "sftp_put on unconnected target");
                    self.last_upload = Some(Err("not connected".into()));
                    return;
                };
                self.last_upload = match conn.sftp_put(local, remote).await {
                    Ok(()) => Some(Ok(())),
                    Err(e) => {
                        tracing::error!(
                            host = %self.hostname, local = %local.display(), error = %e,
                            "failed to send"
                        );
                        Some(Err(e.to_string()))
                    }
                };
            }
            // `None` (not attempted) so the `put` aggregation treats a disabled
            // host as skipped rather than replaying an earlier outcome.
            TargetState::Disabled => self.last_upload = None,
        }
    }

    /// Uploads already-read bytes to `remote` over SFTP, gated by
    /// [`TargetState`].
    ///
    /// The read-once counterpart of [`sftp_put`](Self::sftp_put): a fan-out
    /// reads the local payload a single time and dispatches the shared bytes to
    /// every host. Same failure semantics (logged, not propagated), and the
    /// outcome is still recorded into [`last_upload`](Self::last_upload) for
    /// the REPL `put` aggregation. The outcome is *also* returned so
    /// map-returning fan-outs ([`HostsGroup::sftp_put_bytes`]) can attribute
    /// per host without reading the stale-prone `last_*` state: `None` means
    /// not attempted (disabled), `Some(Err)` unconnected or a transfer error.
    ///
    /// [`HostsGroup::sftp_put_bytes`]: super::HostsGroup::sftp_put_bytes
    pub(crate) async fn sftp_put_bytes(
        &mut self,
        data: &[u8],
        remote: &Path,
    ) -> Option<std::result::Result<(), String>> {
        match self.state {
            TargetState::Enabled => {
                let Some(conn) = self.connection.as_mut() else {
                    tracing::error!(host = %self.hostname, "sftp_put on unconnected target");
                    self.last_upload = Some(Err("not connected".into()));
                    return self.last_upload.clone();
                };
                self.last_upload = match conn.sftp_put_bytes(data, remote).await {
                    Ok(()) => Some(Ok(())),
                    Err(e) => {
                        tracing::error!(
                            host = %self.hostname, remote = %remote.display(), error = %e,
                            "failed to send"
                        );
                        Some(Err(e.to_string()))
                    }
                };
                self.last_upload.clone()
            }
            // `None` (not attempted) so the `put` aggregation treats a disabled
            // host as skipped rather than replaying an earlier outcome.
            TargetState::Disabled => {
                self.last_upload = None;
                None
            }
        }
    }

    /// Downloads a file (or folder) from the host over SFTP, gated by
    /// [`TargetState`].
    ///
    /// The file-vs-folder branch: a `remote` path with
    /// a trailing `/` fetches a folder via [`Connection::sftp_get_folder`] into
    /// `local/`; otherwise a single file is fetched via
    /// [`Connection::sftp_get`] into `local.{hostname}` — the per-host suffix is
    /// a workflow contract so a parallel fan-out never clobbers one local dir.
    /// A transfer error is logged, not propagated.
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

    /// Reads `remote` into memory over SFTP, gated by [`TargetState`].
    ///
    /// The in-band counterpart of [`sftp_get`](Self::sftp_get) (#434): the
    /// bytes are returned to the caller instead of landing in a local file, so
    /// an MCP client on another machine can receive the content directly.
    /// `None` means not attempted ([`Disabled`](TargetState::Disabled));
    /// `Some(Err)` an unconnected target or a transfer failure — the same
    /// encoding [`last_download`](Self::last_download) uses, but *returned*:
    /// this method deliberately does **not** record into `last_download`, whose
    /// never-cleared entries misattribute stale outcomes across commands.
    pub async fn sftp_read(
        &mut self,
        remote: &Path,
    ) -> Option<std::result::Result<Vec<u8>, String>> {
        match self.state {
            TargetState::Enabled => {
                let Some(conn) = self.connection.as_mut() else {
                    tracing::error!(host = %self.hostname, "sftp_read on unconnected target");
                    return Some(Err("not connected".into()));
                };
                match conn.sftp_open(remote).await {
                    Ok(bytes) => Some(Ok(bytes)),
                    Err(e) => {
                        tracing::error!(
                            host = %self.hostname, remote = %remote.display(), error = %e,
                            "failed to read"
                        );
                        Some(Err(e.to_string()))
                    }
                }
            }
            // Not attempted, so a map-returning fan-out simply omits the host.
            TargetState::Disabled => None,
        }
    }

    /// Like [`sftp_read`](Self::sftp_read), but retaining at most `max_bytes`
    /// (`0` = unlimited) and reporting the file size and whether it was cut.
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
    /// On an [`Enabled`](TargetState::Enabled)
    /// target it delegates to [`Connection::shell`] and returns the
    /// [`ShellChannel`]; a spawn failure is logged and swallowed as `None`,
    /// so one bad
    /// host never aborts a sequential fan-out. [`Disabled`](TargetState::Disabled)
    /// does nothing and returns `None`.
    ///
    /// The returned handle is a transport duplex only; the raw-`termios` local
    /// terminal bridge that consumes it is a CLI concern.
    ///
    /// Available only with the `shell` feature.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connection::MockConnection;
    use crate::connection::MockSftpOp;

    fn cfg() -> Config {
        Config::default()
    }

    fn enabled_with(conn: MockConnection) -> Target {
        Target::with_connection(
            "test-host.example.com",
            TargetState::Enabled,
            Box::new(conn),
        )
    }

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
    }

    pub(crate) mod credential_masking {
        use std::cell::RefCell;
        use std::fmt::Write as _;
        use std::sync::OnceLock;

        use tracing::field::{Field, Visit};
        use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
        use tracing_subscriber::registry::Registry;

        use super::*;

        const URL: &str = "https://audituser:MTUI_SECRET_CANARY@repo.example/r/";

        thread_local! {
            static SINK: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
        }

        struct CaptureLayer;

        struct FieldVisitor(String);

        impl Visit for FieldVisitor {
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                let _ = write!(self.0, " {}={value:?}", field.name());
            }
        }

        impl<S: tracing::Subscriber> Layer<S> for CaptureLayer {
            fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
                SINK.with(|s| {
                    if let Some(buf) = s.borrow_mut().as_mut() {
                        let mut v = FieldVisitor(String::new());
                        event.record(&mut v);
                        buf.push(v.0);
                    }
                });
            }
        }

        /// Every event emitted by `f` on this thread, all fields included. The
        /// subscriber is global and only the sink is thread-local, so a
        /// callsite first reached from another thread cannot be cached as
        /// disabled.
        pub(crate) async fn capture_events(f: impl std::future::Future<Output = ()>) -> String {
            static ONCE: OnceLock<()> = OnceLock::new();
            ONCE.get_or_init(|| {
                let _ =
                    tracing::subscriber::set_global_default(Registry::default().with(CaptureLayer));
            });
            SINK.with(|s| *s.borrow_mut() = Some(Vec::new()));
            f.await;
            SINK.with(|s| s.borrow_mut().take())
                .unwrap_or_default()
                .join("\n")
        }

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

            let events = capture_events(async { t.run(&cmd).await }).await;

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

            let events = capture_events(async { t.run(&format!("zypper rr {URL}")).await }).await;

            assert!(
                events.contains("run on unconnected target"),
                "the event was not captured; the secrecy assertions would be vacuous"
            );
            assert_masked("tracing events", &events);
            assert_masked("stored command", t.lastin());
            assert_eq!(t.lastexit(), Some(-1));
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
    async fn sftp_read_enabled_returns_bytes() {
        let conn = MockConnection::new("h1").with_file("/remote/f", b"h1-bytes".to_vec());
        let mut t = enabled_with(conn);

        let got = t.sftp_read(Path::new("/remote/f")).await;

        assert_eq!(got, Some(Ok(b"h1-bytes".to_vec())));
    }

    #[tokio::test]
    async fn sftp_read_disabled_is_none() {
        let conn = MockConnection::new("h1").with_file("/remote/f", b"h1-bytes".to_vec());
        let mut t = Target::with_connection("h1", TargetState::Disabled, Box::new(conn));

        assert_eq!(t.sftp_read(Path::new("/remote/f")).await, None);
    }

    #[tokio::test]
    async fn sftp_read_unconnected_is_some_err() {
        let mut t = Target::new(&cfg(), "h1", TargetState::Enabled);

        let got = t.sftp_read(Path::new("/remote/f")).await;

        let Some(Err(reason)) = got else {
            panic!("expected Some(Err), got {got:?}");
        };
        assert!(reason.contains("not connected"), "reason was {reason:?}");
    }

    #[tokio::test]
    async fn sftp_read_missing_file_is_some_err() {
        // No `with_file` seeding: the mock serves SftpNotFound.
        let conn = MockConnection::new("h1");
        let mut t = enabled_with(conn);

        let got = t.sftp_read(Path::new("/no/such/file")).await;

        assert!(
            matches!(got, Some(Err(_))),
            "expected Some(Err), got {got:?}"
        );
    }

    /// `sftp_read` must not regress into the `last_download` bookkeeping —
    /// those entries are never cleared and misattribute across commands.
    #[tokio::test]
    async fn sftp_read_does_not_touch_last_download() {
        let conn = MockConnection::new("h1").with_file("/remote/f", b"h1-bytes".to_vec());
        let mut t = enabled_with(conn);

        let _ = t.sftp_read(Path::new("/remote/f")).await;

        assert_eq!(t.last_download(), None);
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

    /// Like `sftp_read`, a capped read must not write `last_download`; a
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

        assert!(
            t.connect().await.is_err(),
            "an unparseable system must fail connect so the host is dropped"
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
            "stale lock should have been force-removed"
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
        t.check_stale_lock().await;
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
