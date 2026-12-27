//! Per-client MCP session.
//!
//! [`McpSession`] backs one `mtui-mcp` client: the mutable [`Session`] state a
//! command dispatches against, the [`SharedBuf`] sink capturing its display
//! output, and [`run_command`](McpSession::run_command) — the central dispatch
//! primitive, supplying the [`McpCommandError`] envelope and the
//! `[mcp] max_output_bytes` cap. The non-interactive contract
//! (`interactive = false`, unset prompter) comes from `capture::session` passing
//! `is_repl = false`. stdio has one instance, http one per legacy connection and
//! one per `session_open` handle, all reached through the same tool layer, which
//! stays transport-agnostic.
//!
//! **Per-template lock discipline.** A shared/exclusive registry gate
//! (a `tokio::sync::RwLock`) plus a lazily-created per-RRID lock map:
//! `command_lock` takes the gate *shared* + one per-RRID lock for a
//! single-template call, each template's per-RRID lock then the gate *shared*
//! for a read-only fan-out, the gate *shared* with no per-RRID lock for a
//! command addressing no template ([`mtui_core::addresses_template`]), no lock
//! at all for a call whose template does not resolve, and the gate *exclusive*
//! for a write fan-out and for commands that must land on the canonical
//! session ([`Command::requires_canonical_session`]). A read-only fan-out
//! waits for one template lock holding none, unless a round of try-locks
//! fails after `GATE_EXCLUSIVE_WAIT`; then it takes them all in sorted order,
//! holding those it has, which cannot deadlock since every multi-lock holder
//! uses that order.
//! The exception is a load of a template not loaded yet
//! ([`Command::loaded_target`]): it takes
//! that RRID's lock and the gate shared, runs on a fork, and publishes the new
//! entry into the canonical session ([`mtui_core::LoadPublisher`]) before any
//! host connects, so other templates' background jobs cannot starve it. Once
//! a close has begun the publish is refused and the load fails unconnected; a
//! load that published first sees the close after connecting and releases its
//! own hosts, since the close may have swept the entry before they joined. A
//! scoped call's fork is built under the session-mutex hold that confirms its
//! plan, so such a load landing meanwhile cannot widen it.
//! The shared-gated paths (scoped and session-level alike) dispatch a *spawned*
//! [`dispatch_command`] on a [`Session::fork_for_call`] — sharing the reports'
//! per-entry locks, carrying its own display, holding no session-wide mutex — so
//! different-RRID calls get real concurrency, slow session-level I/O (e.g.
//! `updates`) never head-of-line-blocks a scoped resolve behind the session
//! mutex, and per-call output isolation.
//!
//! **Lock order: the per-RRID lock, then the gate.** A call waiting on a busy
//! template therefore holds no gate. The one inversion is a teardown under an
//! exclusive hold (`unload`, a reload) waiting on a held template's lock; it is
//! bounded by the host-close budget (45 s), which is what breaks the cycle.
//! The pool-claim release and the host close that follow get that budget each,
//! so such a hold lasts up to three budgets, and every other call on the
//! session waits that long with it. An exclusive request never queues on the
//! gate, where it would stall every later call: it polls `try_write` for at
//! most `GATE_EXCLUSIVE_WAIT` (60 s), refusing at once when a background job
//! holds the gate. While it waits, a shared request filed after it holds back
//! before taking the gate, so the running holders drain and the exclusive
//! request gets its turn. That wait ends once every exclusive request filed
//! earlier has held and released the gate, is refused or is dropped, and
//! after `GATE_EXCLUSIVE_WAIT` at most; the post-abort release never holds
//! back. Each request is filed on the session's lock board before it takes the
//! session mutex to resolve its locks, so `session_info`, which reads the
//! board without waiting for any lock, lists that wait too.
//!
//! **Background jobs.** [`start_jobs`](McpSession::start_jobs) backgrounds a slow
//! `run`/`update`/`downgrade` as one `-T`-scoped job per resolved template,
//! polled and controlled through the `job_*` methods. Each worker goes through
//! [`run_command`](McpSession::run_command), so it takes the same gates and cap
//! as a foreground call. Bounded both ways: a spawn is rejected before allocating
//! a worker once `[mcp] max_active_jobs` are running (a fan-out whole), and
//! terminal records FIFO-evict to `[mcp] max_completed_jobs` (`0` disables
//! either). The capture sink is bounded at *write time* ([`crate::capture`]).
//!
//! **Progress heartbeats.** `run_command_with_progress` races the dispatch
//! against a ticker emitting `notifications/progress` every
//! `DEFAULT_PROGRESS_INTERVAL` to a transport-free [`ProgressSink`], so a client
//! honouring the protocol does not time out. The rmcp-backed sink is built in
//! [`crate::server`], keeping this layer rmcp-free; `None` is zero-overhead.
//!
//! **[`close`](McpSession::close).** Eviction teardown: for **every** loaded
//! template, release pool claims then disconnect the host group — best-effort,
//! idempotent, bounded by [`HOST_CLOSE_TIMEOUT`] so a wedged close cannot block
//! the idle-sweep. Groups keep their now-dead targets, dropped with the report.
//! A server shutdown (`McpSession::shutdown`) first refuses new work and stops
//! every running job, then runs the same teardown on its own shorter budget.
//!
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};

use crate::lock_board::{
    Caller, EXCLUSIVE_POLL_MAX, EXCLUSIVE_POLL_MIN, GATE_EXCLUSIVE_WAIT, GateMode, LockBoard,
    Phase, Ticket,
};
use base64ct::{Base64UrlUnpadded, Encoding as _};
use mtui_config::Config;
use mtui_core::commands::support::{leftover_notices, one_line};
use mtui_core::{
    ColorMode, Command, CommandError, CommandPromptDisplay, EngineError, HOST_CLOSE_TIMEOUT,
    Instance, LoadPublisher, Registry, ReportEntry, ResolvedTemplates, Session,
    accepts_all_templates, addresses_template, canonical_template_name, command_parser,
    dispatch_argv, dispatch_command, resolve_command_templates, resolved_scope,
};
use mtui_hosts::{ContendedSurface, LockOutcome, LockOwner, contended_lock_reason};
use tokio::sync::Mutex;
use tokio::sync::{OwnedMutexGuard, OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::audit::AuditLog;
use crate::call_log::{CallEntry, CallLog};
use crate::capture::{self, SharedBuf};
use crate::otel::OtelExporter;
use crate::panic_guard::{self, Panicked, panicked_text};
use crate::slim::{cap_output, truncation_notice};
use crate::util::lock_unpoisoned;

/// Default interval between `notifications/progress` heartbeat frames.
///
/// Not a config key: the tool layer passes it to
/// [`McpSession::run_command_with_progress`], overridable per call so tests can
/// drive a sub-second interval.
pub(crate) const DEFAULT_PROGRESS_INTERVAL: Duration = Duration::from_secs(10);

/// Cooperative grace [`job_cancel`](McpSession::job_cancel) gives a worker
/// between cancelling its token and force-aborting its task.
///
/// A dispatch parked at a seam checkpoint settles well inside this; a body
/// blocked mid host-op never observes the token and burns the full grace before
/// the hard abort. Kept short so `job_cancel` stays responsive; not a config key.
pub(crate) const CANCEL_GRACE: Duration = Duration::from_secs(1);

/// Wall-clock budget for the whole post-abort operation-lock release
/// ([`McpSession::unlock_after_abort`]), across every template the cancelled
/// job was scoped to.
///
/// A force-aborted dispatch never reached its own `unlock()`, so the cancel
/// releases the lock for it, bounded to keep `job_cancel` responsive. On expiry
/// the remaining locks stay held and the reply says so; the `unlock` command
/// and the stale-lock reap are the backstop. Not a config key.
pub(crate) const ABORT_UNLOCK_BUDGET: Duration = Duration::from_secs(5);

/// How long the release after an abort waits for one host's history row, so a
/// hung write leaves the next template's release most of [`ABORT_UNLOCK_BUDGET`].
const ABORT_HISTORY_LIMIT: Duration = Duration::from_secs(1);

/// Upper bound on the `wait_seconds` budget `job_status`/`job_result` will park
/// on.
///
/// Keeps a parked call inside what clients and proxies tolerate (rmcp keeps the
/// SSE stream alive every 15s; a `progressToken` adds a
/// [`DEFAULT_PROGRESS_INTERVAL`] heartbeat). A larger value is refused rather
/// than clamped, so a client is never told it waited longer than it did. Not a
/// config key.
pub(crate) const JOB_WAIT_CAP_SECS: u64 = 120;

/// A [`JoinHandle`] wrapper that aborts its task when dropped.
///
/// If the future awaiting a spawned dispatch is cancelled, the dispatch is
/// aborted too, as on the inline path, instead of running on detached.
struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A transport-free sink for heartbeat progress frames.
///
/// A trait rather than the rmcp `Peer`, so this layer stays transport-free;
/// `crate::server::PeerProgressSink` is the rmcp-backed implementation.
/// Implementors **must not** propagate transport failures (log at DEBUG and
/// swallow), so a flaky client can never mask the command's outcome.
///
/// [`report`](ProgressSink::report) returns a boxed future to stay
/// `dyn`-compatible without `async-trait`.
pub trait ProgressSink: Send + Sync {
    /// Emit one progress frame: `progress` elapsed seconds so far, `message` the
    /// human-readable heartbeat line. `total` is always unknown for a heartbeat.
    fn report<'a>(
        &'a self,
        progress: f64,
        message: &'a str,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>>;
}

/// Drive `fut` to completion while emitting a heartbeat every `interval`.
///
/// Each tick reports monotonic elapsed seconds and a `"<command> running
/// (<n>s)…"` message; `fut`'s output is returned unchanged and no heartbeat is
/// emitted after completion. The sink swallows its own transport errors (see
/// [`ProgressSink`]), so this loop cannot mask `fut`'s result.
pub(crate) async fn run_with_heartbeat<F>(
    fut: F,
    sink: Option<&dyn ProgressSink>,
    command: &str,
    interval: Duration,
) -> F::Output
where
    F: Future,
{
    let Some(sink) = sink else {
        return fut.await;
    };
    // `progress` is on the std clock, which tokio's `start_paused` does not
    // advance: a virtual-time test sees 0.0 on every frame, so assertions about
    // *values* must run on the wall clock. Tick *counts* stay exact either way.
    let started = Instant::now();
    tokio::pin!(fut);
    loop {
        tokio::select! {
            // Biased so a body finishing exactly on a tick boundary returns
            // instead of emitting a spurious final frame.
            biased;
            output = &mut fut => return output,
            () = tokio::time::sleep(interval) => {
                let elapsed = started.elapsed().as_secs_f64();
                sink.report(elapsed, &format!("{command} running ({elapsed:.0}s)…"))
                    .await;
            }
        }
    }
}

/// A command dispatch that failed under the MCP transport.
///
/// Carries the streams captured during the failed run, with an argparse-style
/// `exit_code`. [`Display`](std::fmt::Display) renders a one-line summary plus
/// the captured stderr, so the default MCP error envelope is human-readable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpCommandError {
    /// Captured stdout up to the point of failure (already output-capped).
    pub(crate) stdout: String,
    /// Captured stderr (parse/usage text, command-error message).
    pub stderr: String,
    /// Non-zero exit code: `2` for parse/usage errors, `1` otherwise.
    pub exit_code: i32,
    /// The command stopped on a cancel, or the shutdown kept it from starting;
    /// a real failure outranks both.
    pub(crate) cancelled: bool,
}

impl std::fmt::Display for McpCommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "command failed (exit_code={})", self.exit_code)?;
        let tail = self.stderr.trim();
        if !tail.is_empty() {
            write!(f, ": {tail}")?;
        }
        Ok(())
    }
}

impl std::error::Error for McpCommandError {}

impl McpCommandError {
    /// Whether the call never ran because the session or template was held:
    /// the `session busy`/`template busy` refusals clients retry on.
    pub(crate) fn is_busy_refusal(&self) -> bool {
        self.stderr.starts_with("session busy") || self.stderr.starts_with("template busy")
    }
}

/// The outcome of [`McpSession::run_command_client_cancellable`].
///
/// Separates a dispatch that ran to completion from one the client's cancel
/// forced an abort on, so the server layer can render the forced case's
/// `McpError` with the unlock verdict [`Completed`](Self::Completed) never has.
pub(crate) enum ToolOutcome {
    /// The dispatch returned its own verdict: it finished before the cancel, or
    /// observed it cooperatively and unwound (running its own `unlock()`) inside
    /// the grace period.
    Completed(Result<String, McpCommandError>),
    /// The grace elapsed and the dispatch was force-aborted; carries the
    /// post-abort operation-lock release's outcome.
    Aborted(AbortUnlock),
    /// The dispatch panicked; carries the reply, which already names the
    /// post-panic release's outcome.
    Panicked(McpCommandError),
}

impl From<Result<String, McpCommandError>> for ToolOutcome {
    fn from(result: Result<String, McpCommandError>) -> Self {
        ToolOutcome::Completed(result)
    }
}

/// The lifecycle state of a background job.
///
/// One of `running`/`done`/`failed`/`cancelled`; [`Display`](std::fmt::Display)
/// renders the lowercase token the job tools print.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    /// The worker task is still executing (or queued behind its lock).
    Running,
    /// The command finished successfully; its stdout is in `Job::result`.
    Done,
    /// The command failed; `Job::error`/`Job::exit_code` carry the envelope.
    Failed,
    /// The job stopped on a cancel or was aborted, by
    /// [`McpSession::job_cancel`] or the server's shutdown.
    Cancelled,
}

impl std::fmt::Display for JobState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            JobState::Running => "running",
            JobState::Done => "done",
            JobState::Failed => "failed",
            JobState::Cancelled => "cancelled",
        };
        f.write_str(s)
    }
}

/// A job [`McpSession::stop_job`] stopped.
struct Stopped {
    /// [`JobState::Done`] when the command finished within the grace,
    /// [`JobState::Failed`] when it failed in it, else [`JobState::Cancelled`].
    state: JobState,
    panicked: bool,
    refused: bool,
    command: String,
    /// The scope its terminal record names.
    ran: CallScope,
    /// The scope a release after its abort covers.
    unlock: CallScope,
    /// The token its dispatch ran under.
    cancel: CancellationToken,
    started: Instant,
    finished: Instant,
    queued_ms: u64,
    /// The grace elapsed and the worker was aborted.
    forced: bool,
}

impl Stopped {
    /// The outcome its terminal record carries, `cancelled` for a job that was.
    fn outcome(&self, cancelled: crate::audit::AuditOutcome) -> crate::audit::AuditOutcome {
        match self.state {
            JobState::Done => crate::audit::AuditOutcome::Ok,
            JobState::Failed if self.panicked => crate::audit::AuditOutcome::Panic,
            JobState::Failed => crate::audit::AuditOutcome::Error,
            JobState::Running | JobState::Cancelled => cancelled,
        }
    }
}

/// The template scope a call resolved to: what its audit record names and what
/// a job records for the post-abort unlock.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum CallScope {
    /// No template: the call addresses none, its scope did not resolve, or the
    /// session was busy.
    #[default]
    None,
    /// These loaded templates, never empty.
    Templates(Vec<String>),
    /// Nothing loaded and no template named: the call acts on the null report,
    /// whose hosts are the ones attached while nothing is loaded.
    NothingLoaded,
    /// An update the call reads without loading it (`checkers --rrid`): it
    /// is recorded, but no template, lock or host belongs to the call.
    Unloaded(String),
}

impl CallScope {
    /// The RRIDs to record; none unless [`Templates`](Self::Templates).
    pub(crate) fn rrids(&self) -> &[String] {
        match self {
            Self::Templates(rrids) => rrids,
            Self::Unloaded(rrid) => std::slice::from_ref(rrid),
            Self::None | Self::NothingLoaded => &[],
        }
    }
}

/// Where a dispatch records the scope it resolved once it held its lock; left
/// empty by one that never got that far.
pub(crate) type ScopeSlot = OnceLock<CallScope>;

/// Fills `ran_under`, when given, with `scope`; a filled slot keeps its first
/// value.
pub(crate) fn record_scope(ran_under: Option<&ScopeSlot>, scope: impl FnOnce() -> CallScope) {
    if let Some(slot) = ran_under {
        let _ = slot.set(scope());
    }
}

/// One background-job record.
///
/// Shared between the spawned worker (which writes the terminal state/result)
/// and the poll methods, so it lives behind an `Arc<StdMutex<Job>>` in
/// [`McpSession::jobs`]. The `StdMutex` is only ever held for a field
/// read/write, never across an `.await`.
#[derive(Debug)]
struct Job {
    /// Session-unique: `"<command>-<n>.<instance>"` or
    /// `"<command>-<rrid>-<n>.<instance>"`.
    id: String,
    command: String,
    /// The templates this job's dispatch resolves to, recorded at mint time.
    ///
    /// Until the dispatch holds its lock, scopes the post-abort operation-lock
    /// release ([`McpSession::unlock_after_abort`]) to the templates this job
    /// could have locked hosts on, so cancelling one job never disturbs a
    /// concurrent job's locks on another template. Recorded at mint rather than
    /// re-derived at cancel time: the loaded set may have changed since, and
    /// the job id carries the RRID only as a `:`-mangled string.
    scope: CallScope,
    /// The scope the dispatch resolved once it held its lock, which the
    /// terminal record names and a forced cancel releases; empty until then.
    dispatched: Arc<ScopeSlot>,
    state: JobState,
    started: Instant,
    /// The worker's [`Caller::queued`], read for its terminal entry.
    queued: Arc<AtomicU64>,
    /// Freezes `elapsed_s` once terminal.
    finished: Option<Instant>,
    /// Captured stdout, on success or up to the failure.
    result: Option<String>,
    /// The `McpCommandError` stderr when `state == Failed`.
    error: Option<String>,
    exit_code: Option<i32>,
    /// The failure was a panic.
    panicked: bool,
    /// The failure was a busy refusal: the command never ran.
    refused: bool,
    /// Aborted by [`McpSession::job_cancel`] when the cooperative grace elapses.
    handle: Option<JoinHandle<()>>,
    /// Installed on the session this job's dispatch runs on;
    /// [`McpSession::job_cancel`] fires it *first* so a body observing the seam
    /// can stop cooperatively before the hard abort. Fired under the record
    /// mutex, so on a `Running` job it also marks the cancel as claimed.
    cancel: CancellationToken,
    /// Completion latch, fired by [`settle`](Self::settle); never reset.
    ///
    /// A token because the signal is level-triggered and multi-waiter: a waiter
    /// arriving after the terminal write never sleeps. A `watch` channel would
    /// add a Sender-dropped arm and `wait_for` ceremony for the same thing, and
    /// `Notify` is edge-triggered — it would need `mtui-hosts`' arbiter
    /// register-before-check loop re-derived here.
    done: CancellationToken,
}

impl Job {
    /// Moves a running job to its terminal `state`, for good, and wakes its
    /// waiters. Whatever they read must be set before.
    fn settle(&mut self, state: JobState) {
        self.state = state;
        self.finished = Some(Instant::now());
        self.done.cancel();
    }

    /// Claims a running job for a stop by firing its token.
    ///
    /// # Errors
    ///
    /// The job's state when there was nothing to claim: terminal, or
    /// [`JobState::Running`] when another call is already stopping it.
    fn claim(&self) -> Result<(), JobState> {
        if self.state != JobState::Running || self.cancel.is_cancelled() {
            return Err(self.state);
        }
        self.cancel.cancel();
        Ok(())
    }
}

/// A job a `job_cancel` claimed, in [`McpSession::cancelling`] until dropped.
struct Cancelling<'a> {
    list: &'a StdMutex<Vec<Arc<StdMutex<Job>>>>,
    job: &'a Arc<StdMutex<Job>>,
}

impl<'a> Cancelling<'a> {
    /// Claims `job` and lists it under one lock, so a shutdown that finds it
    /// claimed finds it listed.
    ///
    /// # Errors
    ///
    /// As [`Job::claim`].
    fn claim(
        list: &'a StdMutex<Vec<Arc<StdMutex<Job>>>>,
        job: &'a Arc<StdMutex<Job>>,
    ) -> Result<Self, JobState> {
        let mut listed = lock_unpoisoned(list);
        lock_unpoisoned(job).claim()?;
        listed.push(Arc::clone(job));
        Ok(Self { list, job })
    }
}

impl Drop for Cancelling<'_> {
    fn drop(&mut self) {
        lock_unpoisoned(self.list).retain(|j| !Arc::ptr_eq(j, self.job));
    }
}

/// Park until `job` is terminal or `budget` lapses, holding no lock.
///
/// The terminal write and the latch fire are one critical section, so no wakeup
/// can be lost: a write landing before the read here is seen as terminal and
/// returns at once, and a write landing after fires a token this waiter already
/// holds. On return the caller re-locks and re-reads — `state` never leaves a
/// terminal value — and holding the record's `Arc` makes eviction irrelevant.
async fn wait_terminal(job: &StdMutex<Job>, budget: Duration) {
    if budget.is_zero() {
        return;
    }
    let done = {
        let j = lock_unpoisoned(job);
        if j.state != JobState::Running {
            return;
        }
        j.done.clone()
    };
    let _ = tokio::time::timeout(budget, done.cancelled()).await;
}

/// Seconds from `from` to `to`, rounded to 0.1s.
fn elapsed_tenths(from: Instant, to: Instant) -> f64 {
    (to.duration_since(from).as_secs_f64() * 10.0).round() / 10.0
}

/// `job`'s terminal verdict: its stdout, or the matching failure envelope.
///
/// Split out of [`McpSession::job_result_wait`] so it renders the four arms from
/// the record it already holds locked.
fn result_of(job_id: &str, job: &Job) -> Result<String, McpCommandError> {
    match job.state {
        JobState::Running => {
            let elapsed = elapsed_tenths(job.started, Instant::now());
            Err(McpCommandError {
                stdout: String::new(),
                stderr: format!(
                    "job {job_id} still running ({elapsed}s); \
                     job_result(wait_seconds=N) waits for it"
                ),
                exit_code: 1,
                cancelled: false,
            })
        }
        JobState::Failed => Err(McpCommandError {
            stdout: job.result.clone().unwrap_or_default(),
            stderr: job.error.clone().unwrap_or_else(|| "job failed".to_owned()),
            exit_code: job.exit_code.unwrap_or(1),
            cancelled: false,
        }),
        // Surface the cooperative stop's own verdict where the flow produced one;
        // a forced abort has none and keeps the bare form.
        JobState::Cancelled => Err(McpCommandError {
            stdout: job.result.clone().unwrap_or_default(),
            stderr: job.error.as_ref().map_or_else(
                || format!("job {job_id} was cancelled"),
                |detail| format!("job {job_id} was cancelled: {detail}"),
            ),
            exit_code: 1,
            cancelled: false,
        }),
        JobState::Done => Ok(job.result.clone().unwrap_or_default()),
    }
}

/// A public, poll-facing snapshot of a `Job` (no task handle), which the job
/// tools render into the one-line status text.
#[derive(Debug, Clone, PartialEq)]
pub struct JobView {
    /// The job id.
    pub id: String,
    /// The command name.
    pub command: String,
    /// The lifecycle state.
    pub state: JobState,
    /// Elapsed wall-clock seconds, rounded to 0.1s (frozen once terminal).
    pub(crate) elapsed_s: f64,
}

/// What [`HostsGroup::unlock_held`](mtui_hosts::HostsGroup::unlock_held)
/// reports: `None` for a host whose release has not ended.
type HeldOutcomes = BTreeMap<String, Option<LockOutcome>>;

/// Ends a clause whose remedy is a plain `unlock`.
const RESERVATION_CAVEAT: &str = "; `unlock` also removes a reservation or testing lock, without \
                                  `-t` on every enabled host";

/// What the post-abort operation-lock release
/// ([`McpSession::unlock_after_abort`]) actually achieved: disjoint buckets
/// rather than a formatted string, so the reply can tell "released" from "left
/// alone" from "failed" from "never got there". A forced cancel must never claim
/// a release it did not perform.
#[derive(Debug, Default)]
pub(crate) struct AbortUnlock {
    /// Hosts whose hold this pass dropped. The fan-out is scoped to locks the
    /// job's own group actually held
    /// ([`HostsGroup::unlock_held`](mtui_hosts::HostsGroup::unlock_held)), so a
    /// never-locked host is not in the map at all.
    unlocked: Vec<String>,
    /// Hosts whose release found a foreign-owned lock — left untouched (benign),
    /// with the owner the refused release already read off the wire so the
    /// reply can name them without a further round-trip.
    contended: Vec<(String, LockOwner)>,
    /// The caller at cancel time, for the contended arm's own-vs-other branch:
    /// wire ownership matches the client PID too, so the caller's own name is
    /// most likely a second live mtui of theirs, not a strand.
    session_user: String,
    /// Hosts whose release hit a real transport error (with the reason); the
    /// lock is still held there.
    failed: Vec<(String, String)>,
    /// The templates the budget expired on, each with its hosts whose release
    /// was still open; without any for one the release had not reached.
    unknown: Vec<(String, Vec<String>)>,
    /// The budget expired in the preamble, before the scope was even resolved:
    /// the pass never ran and no template can be named.
    stalled: bool,
    /// The budget expired on the **null sentinel's** unlock (hosts attached with
    /// no report loaded). Tracked separately from `unknown` because that bucket
    /// names registry RRIDs and its remedy points at `list_locks -T <rrid>` —
    /// the sentinel has no RRID, so its remedy names none.
    null_group_unknown: bool,
    /// The sentinel's hosts that were still open then; empty when its release
    /// had not begun.
    null_hosts_unknown: Vec<String>,
    /// Hosts an attach left out of their group with a lock possibly written.
    unattached: Vec<String>,
    /// Hosts the call attached without a confirmed testing lock, with why
    /// ([`Target::missing_lock`](mtui_hosts::Target::missing_lock)).
    unconfirmed: Vec<(String, String)>,
}

impl AbortUnlock {
    /// Folds one template's
    /// [`HostsGroup::unlock_held`](mtui_hosts::HostsGroup::unlock_held) outcome
    /// map into the buckets, and returns the hosts whose release is still open.
    fn absorb(&mut self, outcomes: HeldOutcomes) -> Vec<String> {
        let mut open = Vec::new();
        for (host, outcome) in outcomes {
            let Some(outcome) = outcome else {
                open.push(host);
                continue;
            };
            match outcome {
                LockOutcome::Released => self.unlocked.push(host),
                LockOutcome::Contended(owner) => self.contended.push((host, owner)),
                LockOutcome::Failed(reason) => self.failed.push((host, reason)),
                // A reservation found in a file left is kept, and no more
                // news than any other; a release acquires nothing.
                LockOutcome::Acquired | LockOutcome::Skipped(_) => {}
            }
        }
        open
    }

    /// Whether a clause on a lock that may still be there names `host`.
    fn names(&self, host: &str) -> bool {
        self.contended.iter().any(|(h, _)| h == host)
            || self.failed.iter().any(|(h, _)| h == host)
            || self.unattached.iter().any(|h| h == host)
            || self
                .unknown
                .iter()
                .any(|(_, hosts)| hosts.iter().any(|h| h == host))
    }

    /// The clause appended to the forced-cancel reply, or `None` when there was
    /// nothing to say — silence is deliberate, so a cancel with no host lock to
    /// act on leaves the reply byte-identical. The remedies are *scoped* for a
    /// related reason: an expired release usually means a **successor** dispatch
    /// already holds the template, and a bare `unlock` there would strip a live
    /// operation's lock.
    pub(crate) fn clause(&self) -> Option<String> {
        let mut parts: Vec<String> = Vec::new();
        if !self.unlocked.is_empty() {
            parts.push(format!("unlocked: {}", self.unlocked.join(", ")));
        }
        for (host, owner) in &self.contended {
            parts.push(format!(
                "still locked: {host} ({})",
                contended_lock_reason(owner, &self.session_user, ContendedSurface::Mcp)
            ));
        }
        for (host, reason) in &self.failed {
            parts.push(format!(
                "unlock FAILED on {host} ({reason}); check with `list_locks` and retry \
                 `unlock -t <host>` once the host is reachable"
            ));
        }
        if !self.unattached.is_empty() {
            parts.push(format!(
                "may still be locked: {}, left by an unfinished `add_host` or load; the \
                 next `add_host`, or `unload`, tries to release it",
                self.unattached.join(", ")
            ));
        }
        for (host, why) in self.unconfirmed.iter().filter(|(h, _)| !self.names(h)) {
            parts.push(format!(
                "{host}: attached without a confirmed testing lock ({why})"
            ));
        }
        if !self.unknown.is_empty() {
            let templates = self.unknown.iter().map(|(rrid, hosts)| {
                if hosts.is_empty() {
                    rrid.clone()
                } else {
                    format!("{} of {rrid}", hosts.join(", "))
                }
            });
            parts.push(format!(
                "lock state unknown on {} (release timed out); check with \
                 `list_locks -T <rrid>` and release with `unlock -T <rrid> -t <host>` \
                 once no operation is running on that template",
                templates.collect::<Vec<_>>().join("; ")
            ));
        }
        if self.null_group_unknown {
            let hosts = if self.null_hosts_unknown.is_empty() {
                "hosts".to_owned()
            } else {
                format!("{},", self.null_hosts_unknown.join(", "))
            };
            parts.push(format!(
                "lock state unknown on {hosts} attached with no report loaded (release \
                 timed out); check with `list_locks` and release with `unlock -t <host>` \
                 while no template is loaded and no operation is running"
            ));
        }
        if self.stalled {
            parts.push(
                "lock state unknown (the session was busy, so the release never ran); \
                 check with `list_locks` and release with `unlock -t <host>` once no \
                 operation is running"
                    .to_owned(),
            );
        }
        if parts.is_empty() {
            return None;
        }
        let mut clause = parts.join("; ");
        if !self.failed.is_empty()
            || !self.unknown.is_empty()
            || self.null_group_unknown
            || self.stalled
        {
            clause.push_str(RESERVATION_CAVEAT);
        }
        Some(clause)
    }
}

// The abort-path steer/scope pair lives with the shared renderer
// (`mtui_hosts::ContendedSurface::Mcp`): markdown `list_locks`, and `--force`'s
// scope, the enabled hosts of one template.

/// The shared parenthetical for a forced abort: the in-flight-host-operation
/// caveat and (if any) the unlock verdict. It gives no length for the grace,
/// which a shutdown cuts short.
///
/// Shared between [`McpSession::job_cancel_with_budget`]'s reply and
/// [`crate::server`]'s `cancelled_error`, so both forced-abort surfaces read
/// identically.
pub(crate) fn forced_abort_note(unlocked: &AbortUnlock) -> String {
    let mut note = "forced abort after its grace; a host operation already in flight may still \
                    finish on the host"
        .to_owned();
    if let Some(clause) = unlocked.clause() {
        note.push_str("; ");
        note.push_str(&clause);
    }
    note
}

/// What the release of one template got done, readable after it was cut off.
#[derive(Default)]
struct TemplateRelease {
    outcomes: StdMutex<HeldOutcomes>,
    /// The release began, so `outcomes` has every host with a lock to release.
    began: AtomicBool,
    /// The hosts an attach left out of the group with a lock possibly written.
    unattached: StdMutex<Vec<String>>,
    /// See [`AbortUnlock::unconfirmed`].
    unconfirmed: StdMutex<Vec<(String, String)>>,
}

/// Whether a post-abort release takes each template's holds itself, or runs
/// under holds its caller already took.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Holds {
    Retake,
    Held,
}

/// A dispatch that panicked: where, what the post-panic release did, and the
/// output captured before the panic.
pub(crate) struct PanickedCall {
    panicked: Panicked,
    unlock: Box<AbortUnlock>,
    stdout: String,
}

impl PanickedCall {
    /// The failure envelope `tool`'s client gets; never the panic payload.
    fn into_error(self, tool: &str) -> McpCommandError {
        McpCommandError {
            stdout: self.stdout,
            stderr: panicked_text(tool, &self.panicked, self.unlock.clause().as_deref()),
            exit_code: 1,
            cancelled: false,
        }
    }
}

/// What a [`ReportEntry`] shares; a [`Fault`] holds it weakly.
pub(crate) type EntryCell = Mutex<Box<dyn mtui_testreport::TestReport + Send + Sync>>;

/// A loaded template's entry, as a call that may panic on it found it.
pub(crate) type Suspect = (String, std::sync::Weak<EntryCell>);

/// The tools a quarantined template still runs besides the read-only ones.
/// `unload` and `load_template`, the ways out, address no template and are
/// never checked.
const QUARANTINE_EXEMPT: &[&str] = &["unlock"];

/// A template a non-read-only call panicked on, which may be half-changed.
struct Fault {
    rrid: String,
    tool: String,
    location: Option<String>,
    /// The entry the call ran on. Unloading or reloading the template drops
    /// it, which lifts the fault.
    entry: std::sync::Weak<EntryCell>,
}

impl Fault {
    /// Whether the entry it names is still loaded.
    fn live(&self) -> bool {
        self.entry.strong_count() > 0
    }

    /// Whether it quarantines `entry`; a spent fault quarantines nothing.
    fn matches(&self, entry: *const EntryCell) -> bool {
        self.live() && std::ptr::eq(self.entry.as_ptr(), entry)
    }

    fn refusal(&self) -> McpCommandError {
        let at = self
            .location
            .as_deref()
            .map(|location| format!(" at {location}"))
            .unwrap_or_default();
        McpCommandError {
            stdout: String::new(),
            stderr: format!(
                "template {} is quarantined: `{}` panicked on it{at}, so it may be \
                 half-changed. Read-only tools, `unlock` and `unload` still run; `unload` it \
                 or `load_template` it again to lift the quarantine",
                self.rrid, self.tool
            ),
            exit_code: 1,
            cancelled: false,
        }
    }
}

/// The loaded entries of `scope`'s templates in `session`.
pub(crate) fn suspects(session: &Session, scope: &CallScope) -> Vec<Suspect> {
    let CallScope::Templates(rrids) = scope else {
        return Vec::new();
    };
    rrids
        .iter()
        .filter_map(|rrid| {
            let entry = session.templates.handle(rrid)?;
            Some((rrid.clone(), Arc::downgrade(&entry)))
        })
        .collect()
}

/// Pins `argv` to `rrid` by **prepending** `-T <rrid>`.
///
/// Prepended, not appended: a positional `REMAINDER` command like `run` would
/// swallow a trailing `-T <rrid>` into its own value.
///
/// Left untouched when `argv` already carries an explicit scope flag: a second
/// `-T`/`--template` is redundant, and `--all-templates` is declared
/// `conflicts_with("template")`, so adding `-T` would turn the dispatch into a
/// *parse error* instead of scoping it. That job therefore stays unpinned, and
/// its recorded scope can drift if the loaded set changes mid-flight.
fn scope_argv(rrid: &str, argv: &[String]) -> Vec<String> {
    let already_scoped = argv.iter().any(|a| {
        a == "-T"
            || a == "--template"
            || a == "--all-templates"
            || a.starts_with("--all-templates=")
    });
    if already_scoped {
        return argv.to_vec();
    }
    let mut scoped = vec!["-T".to_owned(), rrid.to_owned()];
    scoped.extend(argv.iter().cloned());
    scoped
}

/// The scope `name`/`argv` resolves to against `session`, applying the
/// command's own [`Scope`](mtui_core::Scope) exactly as its dispatch does.
fn call_scope(registry: &Registry, session: &Session, name: &str, argv: &[String]) -> CallScope {
    match registry.get(name) {
        Some(command) if addresses_template(command.as_ref()) => {
            match resolve_command_templates(command.as_ref(), session, argv) {
                ResolvedTemplates::Loaded(rrids) => CallScope::Templates(rrids),
                ResolvedTemplates::NullReport => CallScope::NothingLoaded,
                ResolvedTemplates::Unloaded(rrid) => CallScope::Unloaded(rrid),
                ResolvedTemplates::Unresolved => CallScope::None,
            }
        }
        _ => CallScope::None,
    }
}

/// Why `argv`, which parses, is refused before a template resolves, or resolves none.
fn unresolved_scope(command: &dyn Command, session: &Session, argv: &[String]) -> Option<String> {
    let matches = command_parser(command).try_get_matches_from(argv).ok()?;
    if let Err(refused) = resolved_scope(command, &matches, false) {
        return Some(refused.to_string());
    }
    if resolve_command_templates(command, session, argv) != ResolvedTemplates::Unresolved {
        return None;
    }
    Some(
        match matches.try_get_one::<String>("template").ok().flatten() {
            Some(raw) => format!(
                "template {} is not loaded; load it, or pass template=<a loaded RRID>",
                canonical_template_name(raw)
            ),
            None => format!(
                "several templates are loaded and `{}` acts on one template; pass template=<RRID>{}",
                command.name(),
                if accepts_all_templates(command, &matches) {
                    ", or all_templates=true for every one"
                } else {
                    ""
                }
            ),
        },
    )
}

/// The scope a job ran under, for its terminal record: the one its dispatch
/// resolved under its lock, or none if it never got that far.
fn ran_scope(dispatched: &ScopeSlot) -> CallScope {
    dispatched.get().cloned().unwrap_or_default()
}

/// The scope a cancelled job's unlock covers: the one its dispatch resolved
/// under its lock, else — it never got that far — the one it was minted with.
fn unlock_scope(dispatched: &ScopeSlot, minted: &CallScope) -> CallScope {
    dispatched.get().unwrap_or(minted).clone()
}

/// Process-global monotonic source of [`McpSession::id`] values, so two distinct
/// sessions never share one (freshness independent of heap-address reuse).
static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(0);

/// How a client's calls reach this session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionKind {
    /// The one session of a stdio process.
    Process,
    /// The implicit session of one legacy HTTP connection (`Mcp-Session-Id`).
    Connection,
    /// A session a stateless HTTP client opened with `session_open`.
    Handle,
}

impl SessionKind {
    /// The `kind` string `session_info` reports.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            SessionKind::Process => "process",
            SessionKind::Connection => "connection",
            SessionKind::Handle => "handle",
        }
    }
}

/// The SHA-256 of a handle: the key every lookup goes through.
pub(crate) type HandleDigest = [u8; 32];

/// The bearer capability that addresses one [`McpSession`].
///
/// Server-minted from the OS-seeded CSPRNG, 256 bits. It reaches an LLM
/// transcript by design, so it is never rendered by `Debug`/`Display`, never
/// audited, and the session table keys on its digest rather than the value.
pub(crate) struct SessionHandle {
    raw: String,
    digest: HandleDigest,
}

impl SessionHandle {
    pub(crate) fn mint(instance: &Instance) -> Self {
        let bytes: [u8; 32] = rand::random();
        let raw = crate::instance_ids::handle(instance, &Base64UrlUnpadded::encode_string(&bytes));
        let digest = Self::digest_of(&raw);
        Self { raw, digest }
    }

    pub(crate) fn digest_of(value: &str) -> HandleDigest {
        use sha2::{Digest as _, Sha256};
        Sha256::digest(value.as_bytes()).into()
    }

    /// The value a client presents. The only place it leaves this type.
    pub(crate) fn expose(&self) -> &str {
        &self.raw
    }

    pub(crate) fn digest(&self) -> HandleDigest {
        self.digest
    }
}

impl std::fmt::Debug for SessionHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SessionHandle(<masked>)")
    }
}

impl std::fmt::Display for SessionHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<session handle>")
    }
}

/// A headless mtui session backing one MCP client.
///
/// The [`Session`] sits behind a [`Mutex`] because dispatch
/// ([`mtui_core::dispatch_argv`]) needs `&mut Session` while the rmcp
/// `ServerHandler` methods take `&self`. Each call captures its output on its
/// own per-call display; the canonical session's display discards.
pub struct McpSession {
    /// Asserts session freshness without relying on `Arc` address identity.
    id: u64,
    session: Arc<Mutex<Session>>,
    /// `config.mcp_max_output_bytes`; `0` disables the cap. Copied out of the
    /// config, with the four fields below, because the server holds the session
    /// rather than the [`Config`].
    max_output_bytes: usize,
    /// `config.mcp_max_input_bytes`; `0` disables the cap.
    max_input_bytes: usize,
    /// `config.mcp_put_dirs`: where the `put` tool's `source` may read from.
    put_dirs: Vec<PathBuf>,
    /// `config.mcp_profile`, consumed by
    /// [`McpServer::new`](crate::server::McpServer::new) to narrow the tools.
    profile: String,
    /// `config.mcp_tools_allow`: extra tools kept on top of the profile.
    tools_allow: Vec<String>,
    /// `config.mcp_tools_deny`: tools removed regardless of profile/allow.
    tools_deny: Vec<String>,
    /// The registry shared/exclusive gate: *shared* for a single-template
    /// command (so it cannot overlap a registry mutation) and for a command
    /// addressing no template, *exclusive* for canonical-session commands and
    /// unscoped fan-out, draining in-flight per-RRID work.
    /// See [`command_lock_forking`](Self::command_lock_forking).
    gate: Arc<RwLock<()>>,
    /// Lazily-created per-RRID locks: same-RRID calls share one and serialise,
    /// different-RRID calls take different ones. A key stays only while it
    /// names a loaded template or a load of it runs. The outer [`StdMutex`]
    /// guards the lazy get-or-insert only, never held across an await.
    rrid_locks: StdMutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Who holds and who waits on the gate and the per-RRID locks.
    locks: LockBoard,
    /// The background-job table, keyed by job id.
    ///
    /// Each worker records its outcome on its own `Arc<StdMutex<Job>>`, so the
    /// poll methods read it without locking the session. The outer [`StdMutex`]
    /// guards insert/lookup/eviction only, never held across an await.
    jobs: StdMutex<HashMap<String, Arc<StdMutex<Job>>>>,
    /// This session's tool calls by template, read through `call_log`.
    /// Guarded like [`McpSession::jobs`]: locked only for a field read/write.
    call_log: StdMutex<CallLog>,
    /// Pre-incremented per minted job, so ids are session-unique.
    job_counter: AtomicU64,
    /// Marks every job id and the handle, so neither outlives its process
    /// unrecognised.
    instance: Instance,
    /// The newest `max_completed_jobs` ids
    /// [`evict_completed`](Self::evict_completed) dropped, oldest first, so a
    /// poll of one says so. Only ever locked under `jobs`.
    evicted: StdMutex<VecDeque<String>>,
    /// `config.mcp_max_active_jobs`: a spawn exceeding it is rejected before the
    /// worker is allocated. `0` disables the cap.
    max_active_jobs: usize,
    /// `config.mcp_max_completed_jobs`: terminal records beyond it are evicted
    /// oldest-finished-first. `0` disables the cap.
    max_completed_jobs: usize,
    /// The durable audit sink (`config.mcp_audit_log`); `None` disables
    /// auditing and leaves dispatch behaviour byte-identical.
    audit: Option<AuditLog>,
    /// Transport this session serves (`stdio`/`http`): the `mtui.transport`
    /// OTLP attribute and the JSONL `transport` field. Set at mint time so a
    /// terminal record agrees with its dispatch.
    transport: &'static str,
    /// OTLP exporter handle, if the process enabled one via the `OTEL_*`
    /// environment. Cloned from the global at mint; tests inject a mock.
    otel: Option<Arc<OtelExporter>>,
    /// Monotonic millis of the last call that resolved to this session, read
    /// by the http registry's idle sweeper.
    last_touch: AtomicU64,
    /// What a client presents to address this session.
    handle: SessionHandle,
    kind: SessionKind,
    /// `config.mcp_session_idle_timeout`, for `session_info`.
    idle_timeout_s: u64,
    /// Set once a handle session's close began. The session is no longer
    /// addressable by then, so only a call already running can still reach it,
    /// and it closes the session again when it ends.
    closed: AtomicBool,
    /// Set once any close began, before it takes the session mutex: a load
    /// publishing after that would add a template no teardown reaches.
    retired: Arc<AtomicBool>,
    /// Teardown units a close gave up on, with their RRIDs. The registry
    /// cannot return the null report's hosts, which the close takes out of the
    /// session, so the next close retries them from here.
    stranded: StdMutex<Vec<(String, ReportEntry)>>,
    /// Templates a non-read-only call panicked on; see [`Fault`].
    faults: StdMutex<Vec<Fault>>,
    /// Which client's tag holds each loaded template for the report writes.
    writers: crate::writers::WriterBoard,
    /// Cancelled once the server's shutdown reached this session: every new
    /// call, job and dispatch is refused from then on.
    shutdown: CancellationToken,
    /// The grace a call or job cancelled by the shutdown gets before its abort.
    shutdown_grace: std::sync::OnceLock<Duration>,
    /// Read-held by every job's worker and every `job_cancel` until its audit
    /// record is written, so the shutdown can wait for them all.
    records: Arc<RwLock<()>>,
    /// The jobs a `job_cancel` is stopping or releasing the locks of.
    cancelling: StdMutex<Vec<Arc<StdMutex<Job>>>>,
    /// Builds the TeReGen write client in place of the session's credentials;
    /// see [`set_teregen_writer`](Self::set_teregen_writer).
    teregen_writer: StdMutex<Option<TeregenWriter>>,
    /// Test hook run as soon as a call takes the hold its fork is built in.
    #[cfg(test)]
    fork_hook: StdMutex<Option<ForkHook>>,
    /// Test hook run as soon as a call has planned its locks.
    #[cfg(test)]
    plan_hook: StdMutex<Option<ForkHook>>,
}

/// Builds an authenticated TeReGen client for a session.
pub type TeregenWriter =
    Arc<dyn Fn(&Session) -> Result<mtui_datasources::teregen::TeregenV2, String> + Send + Sync>;

/// An acquired hold on the concurrency gate for one command/tool invocation.
///
/// Returned by `McpSession::command_lock` / [`McpSession::scoped_lock`] and kept
/// alive for the critical section; dropping it releases the gate (and any
/// per-RRID lock) in the right order. The fields exist only to own the guards,
/// hence the leading underscores.
#[must_use = "dropping the CommandLock immediately releases the gate"]
pub enum CommandLock {
    /// A template-scoped hold: the registry gate shared **plus** the per-RRID
    /// lock of each template the call acts on. Declaration order drops
    /// `_shared` first, then `_rrids`, the reverse of the acquire order.
    Scoped {
        /// The registry gate held in shared mode (dropped first).
        _shared: OwnedRwLockReadGuard<()>,
        /// The per-RRID locks (dropped second).
        _rrids: Vec<OwnedMutexGuard<()>>,
        /// This hold's entry in the lock view.
        _claim: Ticket,
        /// The template the call loads, when it loads one the session did
        /// not hold.
        loads: Option<String>,
        /// The call reloads a loaded template that may only need making
        /// active again ([`Command::reactivates_loaded`]).
        reactivates: bool,
    },
    /// A session-level hold: the registry gate shared, no per-RRID lock, for
    /// a command addressing no template
    /// ([`mtui_core::addresses_template`]). Dispatches on a
    /// [`Session::fork_for_call`](mtui_core::Session::fork_for_call) like
    /// [`CommandLock::Scoped`], never holding the canonical session mutex
    /// across slow network I/O.
    Shared(
        #[allow(dead_code)] OwnedRwLockReadGuard<()>,
        #[allow(dead_code)] Ticket,
    ),
    /// A registry-wide exclusive hold (canonical-session commands / unscoped
    /// fan-out).
    Exclusive(
        #[allow(dead_code)] OwnedRwLockWriteGuard<()>,
        #[allow(dead_code)] Ticket,
    ),
    /// No template lock and no gate, for a call whose template does not
    /// resolve: its dispatch on a fork fails before it claims any template.
    Ungated(#[allow(dead_code)] Ticket),
}

/// The holds a command invocation needs, as `command_lock` plans them.
#[derive(Debug, PartialEq, Eq)]
enum LockPlan {
    /// The gate shared, no per-RRID lock.
    Shared,
    /// One template's per-RRID lock, then the gate shared.
    Scoped(TemplateKey),
    /// Several templates' per-RRID locks, sorted by key, then the gate
    /// shared, for a read-only fan-out.
    Templates(Vec<TemplateKey>),
    /// As [`Scoped`](Self::Scoped), for a load of a template not loaded yet.
    Load(TemplateKey),
    /// As [`Scoped`](Self::Scoped), for a reload of a loaded template that
    /// may only make it active again.
    Reactivate(TemplateKey),
    /// The gate exclusive.
    Exclusive,
    /// No template lock and no gate: the call's template does not resolve,
    /// so its dispatch fails.
    Unresolved,
}

/// Which scoped [`LockPlan`] a hold was taken for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScopedKind {
    Call,
    Load,
    Reactivate,
}

/// A per-RRID lock key and its lock, resolved under the session mutex so a
/// key is interned only while it names a loaded template or a load of it runs.
#[derive(Debug)]
struct TemplateKey {
    key: String,
    /// The key names a loaded template (or is the empty nothing-loaded key).
    known: bool,
    lock: Arc<Mutex<()>>,
}

impl PartialEq for TemplateKey {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.known == other.known
    }
}

impl Eq for TemplateKey {}

/// Publishes a forked load's template into the canonical session.
struct CanonicalPublisher {
    canonical: Arc<Mutex<Session>>,
    retired: Arc<AtomicBool>,
}

impl LoadPublisher for CanonicalPublisher {
    fn publish(
        &self,
        rrid: String,
        entry: ReportEntry,
    ) -> Pin<Box<dyn Future<Output = bool> + Send>> {
        let canonical = Arc::clone(&self.canonical);
        let retired = Arc::clone(&self.retired);
        Box::pin(async move {
            let mut session = canonical.lock().await;
            // Read under the mutex the close takes after setting it: an adopt
            // it misses lands before the close's teardown sweep.
            if retired.load(Ordering::SeqCst) {
                return false;
            }
            let adopted = session.adopt_template(&rrid, entry);
            // The load holds the RRID's lock and the gate, so none got there first.
            debug_assert!(adopted, "{rrid} was registered under its load's lock");
            adopted
        })
    }

    fn activate(&self, rrid: String) -> Pin<Box<dyn Future<Output = bool> + Send>> {
        let canonical = Arc::clone(&self.canonical);
        let retired = Arc::clone(&self.retired);
        Box::pin(async move {
            let mut session = canonical.lock().await;
            !retired.load(Ordering::SeqCst) && session.templates.set_active(&rrid)
        })
    }

    fn closed(&self) -> bool {
        self.retired.load(Ordering::SeqCst)
    }
}

/// A call's [`CommandLock`], once it holds one; dropping it, also when the
/// call is dropped mid-flight, releases the lock and then forgets the per-RRID
/// lock a load interned if nothing else holds it.
struct CallHold<'a> {
    session: &'a McpSession,
    lock: Option<CommandLock>,
    loads: Option<String>,
}

impl Drop for CallHold<'_> {
    fn drop(&mut self) {
        drop(self.lock.take());
        if let Some(rrid) = &self.loads {
            self.session.forget_idle_lock(rrid);
        }
    }
}

/// A test hook awaited as soon as a call takes the hold its fork is built in.
#[cfg(test)]
type ForkHook = Arc<dyn Fn() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

impl CommandLock {
    /// This hold's id on the session's lock board.
    fn claim_id(&self) -> u64 {
        match self {
            Self::Scoped { _claim, .. } => _claim.id(),
            Self::Shared(_, claim) | Self::Exclusive(_, claim) | Self::Ungated(claim) => claim.id(),
        }
    }
}

impl McpSession {
    /// Builds a headless session from `config`, with a display that discards. Non-interactive with color disabled — see
    /// `capture::session`.
    #[must_use]
    pub fn new(config: Config) -> Arc<Self> {
        Self::new_with_transport(config, "stdio")
    }

    /// [`new`](Self::new) with an explicit transport label.
    #[must_use]
    pub fn new_with_transport(config: Config, transport: &'static str) -> Arc<Self> {
        let otel = OtelExporter::global();
        Self::new_with_otel(config, transport, otel)
    }

    /// Test seam: explicit OTLP handle (mock endpoint) instead of the global.
    #[must_use]
    pub(crate) fn new_with_otel(
        config: Config,
        transport: &'static str,
        otel: Option<Arc<OtelExporter>>,
    ) -> Arc<Self> {
        let kind = if transport == "http" {
            SessionKind::Connection
        } else {
            SessionKind::Process
        };
        Self::new_of_kind(config, transport, otel, kind)
    }

    /// [`new_with_otel`](Self::new_with_otel) with an explicit [`SessionKind`].
    #[must_use]
    pub(crate) fn new_of_kind(
        config: Config,
        transport: &'static str,
        otel: Option<Arc<OtelExporter>>,
        kind: SessionKind,
    ) -> Arc<Self> {
        let idle_timeout_s = config.mcp_session_idle_timeout;
        let max_output_bytes = config.mcp_max_output_bytes;
        let max_input_bytes = config.mcp_max_input_bytes;
        let put_dirs = config.mcp_put_dirs.clone();
        let profile = config.mcp_profile.clone();
        let tools_allow = config.mcp_tools_allow.clone();
        let tools_deny = config.mcp_tools_deny.clone();
        let max_active_jobs = config.mcp_max_active_jobs;
        let max_completed_jobs = config.mcp_max_completed_jobs;
        let audit_max_bytes = config.mcp_audit_log_max_bytes;
        let audit = config
            .mcp_audit_log
            .clone()
            .map(|path| AuditLog::new(path, audit_max_bytes));
        let session = capture::session(config);
        Arc::new(Self {
            id: NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed),
            session: Arc::new(Mutex::new(session)),
            max_output_bytes,
            max_input_bytes,
            put_dirs,
            profile,
            tools_allow,
            tools_deny,
            gate: Arc::new(RwLock::new(())),
            rrid_locks: StdMutex::new(HashMap::new()),
            locks: LockBoard::default(),
            jobs: StdMutex::new(HashMap::new()),
            call_log: StdMutex::new(CallLog::default()),
            job_counter: AtomicU64::new(0),
            instance: Instance::current().clone(),
            evicted: StdMutex::new(VecDeque::new()),
            max_active_jobs,
            max_completed_jobs,
            audit,
            transport,
            otel,
            last_touch: AtomicU64::new(crate::provider::mono_millis()),
            handle: SessionHandle::mint(Instance::current()),
            kind,
            idle_timeout_s,
            closed: AtomicBool::new(false),
            retired: Arc::new(AtomicBool::new(false)),
            stranded: StdMutex::new(Vec::new()),
            faults: StdMutex::new(Vec::new()),
            writers: crate::writers::WriterBoard::default(),
            shutdown: CancellationToken::new(),
            shutdown_grace: std::sync::OnceLock::new(),
            records: Arc::default(),
            cancelling: StdMutex::default(),
            teregen_writer: StdMutex::new(None),
            #[cfg(test)]
            fork_hook: StdMutex::new(None),
            #[cfg(test)]
            plan_hook: StdMutex::new(None),
        })
    }

    /// Builds TeReGen write clients with `writer` instead of from the user's
    /// credentials, so a test never reads them.
    #[doc(hidden)]
    pub fn set_teregen_writer(&self, writer: TeregenWriter) {
        *lock_unpoisoned(&self.teregen_writer) = Some(writer);
    }

    /// The TeReGen write client for `session`.
    pub(crate) fn teregen_writer(
        &self,
        session: &Session,
    ) -> Result<mtui_datasources::teregen::TeregenV2, String> {
        let writer = lock_unpoisoned(&self.teregen_writer).clone();
        match writer {
            Some(writer) => writer(session),
            None => mtui_core::commands::teregen_v2_writer(session).map_err(|e| e.to_string()),
        }
    }

    /// Whether this handle session's close has begun.
    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Whether the server's shutdown has reached this session.
    pub(crate) fn is_shutting_down(&self) -> bool {
        self.shutdown.is_cancelled()
    }

    /// How long a cancelled call gets to stop before it is aborted.
    fn cancel_grace(&self) -> Duration {
        self.shutdown_grace.get().copied().unwrap_or(CANCEL_GRACE)
    }

    /// Cancelled when the server's shutdown reaches this session.
    pub(crate) fn shutdown_token(&self) -> &CancellationToken {
        &self.shutdown
    }

    /// Stops admitting work and retires the session, so a load publishing
    /// from here on is refused as it is after a close. A call the shutdown
    /// cancels gets `grace` to stop before it is aborted.
    fn begin_shutdown(&self, grace: Duration) {
        let _ = self.shutdown_grace.set(grace);
        self.shutdown.cancel();
        if self.kind == SessionKind::Handle {
            self.closed.store(true, Ordering::Release);
        }
        self.retired.store(true, Ordering::SeqCst);
    }

    pub(crate) fn kind(&self) -> SessionKind {
        self.kind
    }

    /// The handle a client passes as `session` to address this session.
    pub(crate) fn handle(&self) -> &SessionHandle {
        &self.handle
    }

    pub(crate) fn handle_matches(&self, presented: &str) -> bool {
        SessionHandle::digest_of(presented) == self.handle.digest()
    }

    /// Record activity (monotonic millis), for the idle sweeper.
    pub(crate) fn touch(&self) {
        self.last_touch
            .store(crate::provider::mono_millis(), Ordering::Relaxed);
    }

    pub(crate) fn last_touch_millis(&self) -> u64 {
        self.last_touch.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn set_last_touch_millis(&self, millis: u64) {
        self.last_touch.store(millis, Ordering::Relaxed);
    }

    /// Seconds of inactivity before the idle sweep closes this session; `0`
    /// means nothing does (always, for the stdio process session).
    pub(crate) fn idle_timeout_s(&self) -> u64 {
        match self.kind {
            SessionKind::Process => 0,
            SessionKind::Connection | SessionKind::Handle => self.idle_timeout_s,
        }
    }

    /// The process-unique, monotonic id assigned at construction — a valid
    /// freshness signal where `Arc` address identity is not, since a freed
    /// address can be reused by the allocator.
    #[must_use]
    pub fn id(&self) -> u64 {
        self.id
    }

    /// The guarded session, for dispatch under the session lock.
    #[must_use]
    pub fn session(&self) -> &Arc<Mutex<Session>> {
        &self.session
    }

    /// The per-result output-size budget in bytes (`0` disables the cap).
    ///
    /// Exposed for the report-document tools, which cap their payloads with the
    /// same [`cap_output`] budget.
    #[must_use]
    pub(crate) fn max_output_bytes(&self) -> usize {
        self.max_output_bytes
    }

    /// The configured source read-size budget (bytes); `0` disables it.
    ///
    /// Exposed for the `report_files` and transfer tools, which stop at this many
    /// bytes so a huge or slow file cannot exhaust memory.
    #[must_use]
    pub(crate) fn max_input_bytes(&self) -> usize {
        self.max_input_bytes
    }

    /// The directories `put`'s `source` may read from (`[mcp] put_dirs`); empty
    /// disables it.
    #[must_use]
    pub(crate) fn put_dirs(&self) -> &[PathBuf] {
        &self.put_dirs
    }

    /// The configured tool-surface profile (`full` / `core`), consumed by
    /// [`McpServer::new`](crate::server::McpServer::new).
    #[must_use]
    pub(crate) fn profile(&self) -> &str {
        &self.profile
    }

    /// Extra tool names to keep on top of the profile.
    #[must_use]
    pub(crate) fn tools_allow(&self) -> &[String] {
        &self.tools_allow
    }

    /// Tool names to remove regardless of profile/allow.
    #[must_use]
    pub(crate) fn tools_deny(&self) -> &[String] {
        &self.tools_deny
    }

    /// The durable audit sink, if `[mcp] audit_log` set one.
    pub(crate) fn audit_log(&self) -> Option<&AuditLog> {
        self.audit.as_ref()
    }

    /// Transport label for the `mtui.transport` attribute (`stdio`/`http`).
    pub(crate) fn transport(&self) -> &'static str {
        self.transport
    }

    /// OTLP exporter handle, if the process enabled one via `OTEL_*`.
    pub(crate) fn otel(&self) -> Option<&Arc<OtelExporter>> {
        self.otel.as_ref()
    }

    /// Whether any audit sink is on (file or OTLP).
    pub(crate) fn auditing(&self) -> bool {
        self.audit.is_some() || self.otel.is_some()
    }

    /// File a background job's terminal entry under the rings its scope selects.
    pub(crate) fn record_call(&self, scope: &CallScope, refused: bool, entry: CallEntry) {
        let mut log = lock_unpoisoned(&self.call_log);
        let loaded = self.loaded_now();
        let keys = log.keys_for(scope, &serde_json::Map::new(), refused, loaded.as_deref());
        let fanout = keys.len() > 1;
        log.record(&keys, entry, fanout);
    }

    /// The waits this session measured for `rrid`, as the report's
    /// `statistics.time.waits`: `session_busy`, the seconds its calls queued
    /// for their locks.
    pub(crate) fn measured_waits(
        &self,
        rrid: &str,
    ) -> std::collections::BTreeMap<
        mtui_types::report_document::statistics::Name,
        mtui_types::report_document::statistics::Seconds,
    > {
        use mtui_types::report_document::statistics::{Name, Seconds};
        let queued = lock_unpoisoned(&self.call_log).queued_ms(rrid);
        (queued > 0)
            .then(|| {
                (
                    Name("session_busy".to_owned()),
                    Seconds(queued as f64 / 1000.0),
                )
            })
            .into_iter()
            .collect()
    }

    /// Before a `commit`, the waits its upload sends: those logged so far.
    fn refresh_commit_waits(&self, session: &mut Session, name: &str, scope: &CallScope) {
        let (CallScope::Templates(rrids), "commit") = (scope, name) else {
            return;
        };
        for rrid in rrids {
            let waits = self.measured_waits(rrid);
            // A busy template refuses the commit itself.
            let _ = session.with_report_mut(rrid, |r| r.base_mut().statistics_waits = waits);
        }
    }

    /// The loaded templates, or `None` when the session mutex is held.
    fn loaded_now(&self) -> Option<Vec<String>> {
        self.session
            .try_lock()
            .map(|guard| guard.templates.rrids())
            .ok()
    }

    /// File one call under the rings its scope (or, for a refusal only, its
    /// `template` kwarg) selects. A background fan-out stamps each ring with
    /// its own job id when the counts line up, else the first id.
    /// The loaded set is read without waiting: on contention the scope keys
    /// are kept rather than dropped.
    pub(crate) fn record_call_for(
        &self,
        scope: &CallScope,
        kwargs: &serde_json::Map<String, serde_json::Value>,
        refused: bool,
        entry: CallEntry,
        job_ids: &[String],
    ) {
        let mut log = lock_unpoisoned(&self.call_log);
        let loaded = self.loaded_now();
        let keys = log.keys_for(scope, kwargs, refused, loaded.as_deref());
        if !job_ids.is_empty() && job_ids.len() == keys.len() {
            // One entry per job; only a dispatch over several templates is a fan-out.
            log.record_stamped(&keys, entry, keys.len() > 1, job_ids);
        } else {
            let mut entry = entry;
            entry.job_id = job_ids.first().map(|id| crate::audit::cap_str(id));
            let fanout = keys.len() > 1;
            log.record(&keys, entry, fanout);
        }
    }

    /// Render the session's in-memory log the way `call_log` answers it. Like
    /// `session_info`, it waits on nothing, so it answers while the session
    /// is held. The rings are copied under the mutex and rendered after it is
    /// released.
    pub(crate) fn call_log_view(
        &self,
        template: Option<&str>,
        summary: bool,
        offset: u64,
        limit: usize,
    ) -> serde_json::Value {
        let extracted = lock_unpoisoned(&self.call_log).extract(template, summary, offset, limit);
        crate::call_log::render_log(&extracted)
    }

    /// Best-effort host-name snapshot for `scope`, sorted: the union of each
    /// loaded template's target names, or for
    /// [`NothingLoaded`](CallScope::NothingLoaded) the null sentinel's, the
    /// hosts attached while nothing is loaded. An entry busy with a concurrent
    /// dispatch is skipped rather than awaited, so auditing never blocks on
    /// the work it records; an unloaded template contributes nothing.
    ///
    /// Best-effort down to the session itself: empty while an exclusive
    /// dispatch holds the session, so a record write never waits on a running
    /// job. The record always carries `rrids`, which need no lock.
    pub(crate) async fn audit_hosts(&self, scope: &CallScope) -> Vec<String> {
        self.audit_hosts_within(scope, Duration::ZERO).await
    }

    /// [`audit_hosts`](Self::audit_hosts), waiting up to `wait` in all for
    /// the session and each entry instead of skipping a busy one.
    pub(crate) async fn audit_hosts_within(
        &self,
        scope: &CallScope,
        wait: Duration,
    ) -> Vec<String> {
        if matches!(scope, CallScope::None | CallScope::Unloaded(_)) {
            return Vec::new();
        }
        let deadline = tokio::time::Instant::now() + wait;
        let Some(session) = lock_within(&self.session, wait.is_zero(), deadline).await else {
            return Vec::new();
        };
        match scope {
            CallScope::None | CallScope::Unloaded(_) => Vec::new(),
            CallScope::NothingLoaded => {
                let mut hosts = session.null_targets().names();
                hosts.sort();
                hosts
            }
            CallScope::Templates(rrids) => {
                let mut hosts = std::collections::BTreeSet::new();
                for rrid in rrids {
                    let Some(entry) = session.templates.handle(rrid) else {
                        continue;
                    };
                    let Some(report) = lock_within(&entry, wait.is_zero(), deadline).await else {
                        continue;
                    };
                    hosts.extend(report.base().targets.names());
                }
                hosts.into_iter().collect()
            }
        }
    }

    /// Best-effort terminal-state audit record for a background job. No-op
    /// without a sink; a failed write only warns — the dispatch already
    /// answered, so there is nothing left to refuse. OTLP enqueue is equally
    /// best-effort, as it is everywhere: export never refuses a call.
    ///
    /// Trace-free by design: the job outlives the call context that carried
    /// `traceparent`/`tracestate`, so a terminal record carries neither — it
    /// joins its dispatch by `job_id`.
    /// `hosts` is the snapshot to record, or `None` to take it here.
    /// `refused` is whether the worker itself never ran (a busy refusal, not
    /// a failure).
    #[allow(clippy::too_many_arguments)]
    async fn audit_terminal(
        &self,
        tool: &str,
        job_id: &str,
        state: JobState,
        outcome: crate::audit::AuditOutcome,
        scope: &CallScope,
        hosts: Option<Vec<String>>,
        started: Instant,
        finished: Instant,
        queued_ms: u64,
        refused: bool,
    ) {
        let duration_ms = finished.saturating_duration_since(started).as_millis() as u64;
        // `now − elapsed`, not `finished`: a cancel's release can run long after the job finished.
        let started_ms = crate::audit::now_millis()
            .saturating_sub(started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64);
        self.record_call(
            scope,
            refused,
            CallEntry {
                tool: crate::audit::cap_len(tool, crate::call_log::MAX_TOOL_NAME_LEN),
                started_ms,
                duration_ms,
                queued_ms,
                result_bytes: None,
                refused,
                outcome: outcome.as_str(),
                job_id: Some(crate::audit::cap_str(job_id)),
                terminal: true,
            },
        );
        if !self.auditing() {
            return;
        }
        let hosts = match hosts {
            Some(hosts) => hosts,
            None => self.audit_hosts(scope).await,
        };
        let seq = crate::audit::next_seq();
        let mut record = crate::audit::record_header(
            self,
            crate::audit::now_millis(),
            seq,
            crate::audit::AuditEvent::Terminal,
            tool,
        );
        record["job_id"] = serde_json::json!(crate::audit::cap_str(job_id));
        record["job_state"] = serde_json::json!(state.to_string());
        record["outcome"] = serde_json::json!(outcome.as_str());
        record["duration_ms"] =
            serde_json::json!(finished.saturating_duration_since(started).as_millis() as u64);
        record["rrids"] = crate::audit::recorded_rrids(scope.rrids());
        record["hosts"] = serde_json::json!(hosts);
        // File first, seq order; warn-only on failure (already answered).
        // Off the worker via `spawn_blocking`: a wedged disk must not stall
        // the job table.
        if let Some(audit) = self.audit_log()
            && let Err(err) = audit.append_async(record.clone()).await
        {
            tracing::warn!(job_id, error = %err, "audit log: terminal record lost");
        }
        self.export_best_effort(&record, tool, &serde_json::Map::new(), None);
    }

    /// Hand one already-built record to the OTLP exporter, best-effort.
    ///
    /// Never refuses and never reports back: the `mtui.*` attributes are read
    /// back out of `record`, so they cannot disagree with the JSONL body they
    /// accompany. A rejected enqueue warns with a closed-vocabulary reason and
    /// nothing more — `enqueue_audit` has already merged the seq into the gap
    /// it reports on recovery, so accounting it again here would double-count.
    /// The inert encode failure is the one arm that must account for itself.
    ///
    /// `tracestate` deliberately stays out of the indexed attributes: it
    /// rides the verbatim JSONL body (which the `tracestate` record field is
    /// part of) and is never a queryable `mtui.*` key.
    pub(crate) fn export_best_effort(
        &self,
        record: &serde_json::Value,
        name: &str,
        kwargs: &serde_json::Map<String, serde_json::Value>,
        trace: Option<([u8; 16], [u8; 8], u8)>,
    ) {
        let Some(otel) = self.otel() else {
            return;
        };
        let seq = record["seq"].as_u64().unwrap_or_default();
        let line = serde_json::to_string(record).unwrap_or_default();
        if line.is_empty() {
            otel.note_rejected(seq);
            warn_export_lost(seq, crate::otel::ExportReason::Encode.as_str());
            return;
        }
        let queued = crate::otel::QueuedAudit {
            seq,
            jsonl: line,
            tool: record["tool"].as_str().unwrap_or_default().to_owned(),
            // Absent on an intent record: nothing has happened yet to judge.
            outcome: record["outcome"].as_str().unwrap_or_default().to_owned(),
            event: record["event"].as_str().unwrap_or_default().to_owned(),
            transport: self.transport().to_owned(),
            session_id: self.id,
            response_bytes: record["response_bytes"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok()),
            trace,
            time_nanos: crate::util::epoch_nanos(),
            extra_attrs: crate::otel::kwarg_otlp_attrs(name, kwargs),
        };
        if let Err(reason) = otel.enqueue_audit(queued) {
            warn_export_lost(seq, enqueue_reason(reason));
        }
    }

    /// Returns (creating on first use) the per-template lock for `rrid`,
    /// populated under the map's guard so two tasks racing to lock the same fresh
    /// RRID share one lock object.
    fn lock_for(&self, rrid: &str) -> Arc<Mutex<()>> {
        let mut map = lock_unpoisoned(&self.rrid_locks);
        Arc::clone(
            map.entry(rrid.to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    /// Drops `rrid`'s per-RRID lock when no call holds or waits on it, so a
    /// load that failed or was dropped leaves no entry behind; a later call
    /// interns a fresh one.
    fn forget_idle_lock(&self, rrid: &str) {
        // Runs from `Drop`, where a panic would abort during unwinding.
        let mut map = self
            .rrid_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Clones are taken under this guard, so a count of one means no holder.
        if map
            .get(rrid)
            .is_some_and(|lock| Arc::strong_count(lock) == 1)
        {
            map.remove(rrid);
        }
    }

    /// The session-mutex hold a call's fork is built in; a scoped call also
    /// confirms its plan in it.
    async fn fork_hold(&self) -> tokio::sync::MutexGuard<'_, Session> {
        let session = self.session.lock().await;
        #[cfg(test)]
        self.run_fork_hook().await;
        session
    }

    /// Adopts a forked load's new template into the canonical session, unless
    /// a close has begun.
    fn load_publisher(&self) -> Arc<dyn LoadPublisher> {
        Arc::new(CanonicalPublisher {
            canonical: Arc::clone(&self.session),
            retired: Arc::clone(&self.retired),
        })
    }

    /// Acquires the right lock(s) for a `name`/`argv` invocation, resolving
    /// exactly as [`resolve_call_scope`](Self::resolve_call_scope) does (via
    /// [`resolve_command_templates`] gated on [`addresses_template`]):
    ///
    /// * a command addressing no template, or an invocation reading an update
    ///   it does not load (`checkers --rrid`) → the gate *shared* with **no**
    ///   per-RRID lock, so session-level calls never serialise against the
    ///   commands that actually act on the active template;
    /// * **exactly one** loaded template → that template's per-RRID lock, then
    ///   the gate *shared*, so different-RRID commands run concurrently while
    ///   same-RRID ones serialise and none overlaps a registry mutation;
    /// * a read-only fan-out over several loaded templates → each of their
    ///   per-RRID locks, then the gate *shared*, waiting for a busy one while
    ///   holding none until a bound; see
    ///   [`take_template_locks`](Self::take_template_locks);
    /// * a template that does not resolve (not loaded, ambiguous, or an argv
    ///   that does not parse) → no template lock and no gate: the dispatch
    ///   fails with its own error before it claims anything (a `regenerate`
    ///   naming no template while the session is in use: the gate
    ///   *exclusive*, then the same error);
    /// * a write over several templates, other canonical-session commands, or
    ///   nothing loaded → the gate *exclusive*, once in-flight calls drain;
    ///   see [`gate_exclusive`](Self::gate_exclusive);
    /// * a load of a template not loaded yet → that template's per-RRID lock,
    ///   then the gate *shared*: no running call can touch it, and the load
    ///   publishes it into the canonical session itself.
    ///
    /// A scoped plan is resolved again once both locks are held, and retried
    /// if a registry mutation changed it meanwhile. Given `fork`'s sink and
    /// token, a shared hold also comes with the call's fork — for a scoped one
    /// built under the session-mutex hold that confirms its plan, so a template
    /// loaded after that check cannot widen the fork beyond the locks held.
    /// The request is on the lock board from the start, so a wait on the
    /// session mutex to plan is listed.
    ///
    /// # Errors
    ///
    /// The `session busy` refusal of [`gate_exclusive`](Self::gate_exclusive)
    /// or [`lock_plan`](Self::lock_plan).
    async fn command_lock_forking(
        &self,
        registry: &Registry,
        name: &str,
        argv: &[String],
        fork: Option<(&SharedBuf, &CancellationToken)>,
        exclusive_reload: bool,
    ) -> Result<(CommandLock, Option<Session>), McpCommandError> {
        let mut ticket = self.locks.open_resolving(Caller::current_or(name));
        // Forgets a load's lock if the call is dropped while it waits; declared
        // first, so it drops after every clone of that lock taken here.
        let mut interned = CallHold {
            session: self,
            lock: None,
            loads: None,
        };
        loop {
            let plan = if exclusive_reload {
                LockPlan::Exclusive
            } else {
                ticket
                    .wait(
                        Phase::WaitingResolve,
                        self.lock_plan(&ticket, registry, name, argv),
                    )
                    .await?
            };
            #[cfg(test)]
            self.run_plan_hook().await;
            let (targets, kind) = match plan {
                LockPlan::Shared => {
                    ticket.retarget(None, GateMode::Shared);
                    let shared = self.gate_shared(&ticket).await;
                    ticket.advance(Phase::Holding);
                    let forked = match fork {
                        Some((buf, cancel)) => {
                            let session = self.fork_hold().await;
                            Some(self.call_fork(&session, display_into(buf), cancel.clone()))
                        }
                        None => None,
                    };
                    return Ok((CommandLock::Shared(shared, ticket), forked));
                }
                LockPlan::Exclusive => {
                    let target = exclusive_target(registry, name, argv);
                    ticket.retarget(target.as_deref(), GateMode::Exclusive);
                    return Ok((self.exclusive_with(ticket).await?, None));
                }
                LockPlan::Unresolved => {
                    let command = registry
                        .get(name)
                        .expect("an unresolved plan implies a resolvable command");
                    let session = ticket.wait(Phase::WaitingResolve, self.fork_hold()).await;
                    // A load or unload since the plan may have made it resolve.
                    if self.plan_in(&session, command.as_ref(), argv) != LockPlan::Unresolved {
                        continue;
                    }
                    let forked = fork.map(|(buf, cancel)| {
                        self.call_fork(&session, display_into(buf), cancel.clone())
                    });
                    drop(session);
                    ticket.advance(Phase::Holding);
                    return Ok((CommandLock::Ungated(ticket), forked));
                }
                LockPlan::Scoped(target) => (vec![target], ScopedKind::Call),
                LockPlan::Templates(targets) => (targets, ScopedKind::Call),
                LockPlan::Load(target) => (vec![target], ScopedKind::Load),
                LockPlan::Reactivate(target) => (vec![target], ScopedKind::Reactivate),
            };
            let command = registry
                .get(name)
                .expect("a scoped plan implies a resolvable command");
            let still = async || {
                let session = self.fork_hold().await;
                let stands = match self.plan_in(&session, command.as_ref(), argv) {
                    LockPlan::Scoped(now) => {
                        kind == ScopedKind::Call && std::slice::from_ref(&now) == targets
                    }
                    LockPlan::Templates(now) => kind == ScopedKind::Call && now == targets,
                    LockPlan::Load(now) => {
                        kind == ScopedKind::Load && std::slice::from_ref(&now) == targets
                    }
                    LockPlan::Reactivate(now) => {
                        kind == ScopedKind::Reactivate && std::slice::from_ref(&now) == targets
                    }
                    LockPlan::Shared | LockPlan::Exclusive | LockPlan::Unresolved => false,
                };
                stands.then(|| {
                    fork.map(|(buf, cancel)| {
                        self.call_fork(&session, display_into(buf), cancel.clone())
                    })
                })
            };
            let key = (kind == ScopedKind::Load).then(|| targets[0].key.clone());
            interned.loads.clone_from(&key);
            let reactivates = kind == ScopedKind::Reactivate;
            match self
                .scoped_attempt(ticket, &targets, key, reactivates, still)
                .await
            {
                Ok(held) => return Ok(held),
                Err(back) => ticket = back,
            }
        }
    }

    /// Which holds `name`/`argv` needs against the loaded set as it is now.
    ///
    /// # Errors
    ///
    /// `session busy` when a load waits [`GATE_EXCLUSIVE_WAIT`] for the
    /// session mutex, which an exclusive dispatch holds for its whole run.
    async fn lock_plan(
        &self,
        ticket: &Ticket,
        registry: &Registry,
        name: &str,
        argv: &[String],
    ) -> Result<LockPlan, McpCommandError> {
        // Unknown command: no meaningful scope, so serialise conservatively.
        let Some(command) = registry.get(name) else {
            return Ok(LockPlan::Exclusive);
        };
        let session = if command.requires_canonical_session(argv) {
            if loaded_target(command.as_ref(), argv).is_none() {
                // Held: files exclusive; several loaded are refused at dispatch.
                if picks_its_template(command.as_ref(), argv)
                    && let Ok(session) = self.session.try_lock()
                {
                    return Ok(self.plan_in(&session, command.as_ref(), argv));
                }
                return Ok(LockPlan::Exclusive);
            }
            tokio::time::timeout(GATE_EXCLUSIVE_WAIT, self.session.lock())
                .await
                .map_err(|_| {
                    session_busy(format!(
                        "session busy: the session stayed held for {}s; held by: {}. Retry \
                         once they finish",
                        GATE_EXCLUSIVE_WAIT.as_secs(),
                        ticket.holders(Phase::WaitingResolve),
                    ))
                })?
        } else if !addresses_template(command.as_ref()) {
            return Ok(LockPlan::Shared);
        } else {
            self.session.lock().await
        };
        Ok(self.plan_in(&session, command.as_ref(), argv))
    }

    /// [`lock_plan`](Self::lock_plan) against `session`, held by the caller.
    fn plan_in(&self, session: &Session, command: &dyn Command, argv: &[String]) -> LockPlan {
        if command.requires_canonical_session(argv) {
            // A template nothing holds yet: no running call can touch it, so
            // the load needs only its lock, and publishes into the canonical
            // session itself. Otherwise exclusive even at a single template:
            // a fork's config and registry snapshot are discarded, so the
            // mutation would be lost unless it runs against the canonical
            // session.
            return match loaded_target(command, argv) {
                Some(key) if !session.templates.contains(&key) => LockPlan::Load(TemplateKey {
                    lock: self.lock_for(&key),
                    key,
                    known: false,
                }),
                // An unchanged copy is only made active again, which touches
                // no other template; a changed one is retried exclusively.
                Some(key) if reactivates_loaded(command, argv) => {
                    LockPlan::Reactivate(TemplateKey {
                        lock: self.lock_for(&key),
                        key,
                        known: true,
                    })
                }
                // Fails at dispatch with its own error, as below.
                None if addresses_template(command)
                    && resolve_command_templates(command, session, argv)
                        == ResolvedTemplates::Unresolved =>
                {
                    LockPlan::Unresolved
                }
                _ => LockPlan::Exclusive,
            };
        }
        // Session-level: no template to serialise on. Gated on the same
        // predicate as `resolve_call_scope`, before resolving — `Scope::Single`
        // alone would map to the active template's per-RRID lock here while
        // the job path records no scope.
        if !addresses_template(command) {
            return LockPlan::Shared;
        }
        match resolve_command_templates(command, session, argv) {
            // Reads an update it does not load: no template to serialise on.
            ResolvedTemplates::Unloaded(_) => LockPlan::Shared,
            ResolvedTemplates::Loaded(mut rrids) if rrids.len() == 1 => {
                let key = rrids.remove(0);
                LockPlan::Scoped(TemplateKey {
                    lock: self.lock_for(&key),
                    key,
                    known: true,
                })
            }
            // Sorted, so two fan-outs agree on the order they try the locks in.
            ResolvedTemplates::Loaded(mut rrids) if crate::tools::is_read_only(command.name()) => {
                rrids.sort();
                rrids.dedup();
                LockPlan::Templates(
                    rrids
                        .into_iter()
                        .map(|key| TemplateKey {
                            lock: self.lock_for(&key),
                            key,
                            known: true,
                        })
                        .collect(),
                )
            }
            // Fails at dispatch with its own error: no template lock, no gate.
            ResolvedTemplates::Unresolved => LockPlan::Unresolved,
            // A write over several templates, or over the empty null report.
            ResolvedTemplates::Loaded(_) | ResolvedTemplates::NullReport => LockPlan::Exclusive,
        }
    }

    /// Takes `targets`' per-RRID locks, then the gate shared — the order every
    /// caller holding both follows — and keeps them with what `still` returns
    /// if it confirms the targets, else releases them all and hands `ticket`
    /// back for the caller to retry with. `loads` names the template a load of
    /// one not yet loaded is for; `reactivates` marks a reload that may only
    /// make its loaded template active again.
    async fn scoped_attempt<T>(
        &self,
        ticket: Ticket,
        targets: &[TemplateKey],
        loads: Option<String>,
        reactivates: bool,
        still: impl AsyncFnOnce() -> Option<T>,
    ) -> Result<(CommandLock, T), Ticket> {
        let rrids = Self::take_template_locks(&ticket, targets).await;
        let shared = self.gate_shared(&ticket).await;
        // Unbounded but filed: the session mutex is held across a shared gate
        // hold only by brief resolves and forks and by a close bounded by
        // HOST_CLOSE_TIMEOUT, since exclusive dispatch excludes this hold.
        let Some(kept) = ticket.wait(Phase::WaitingSession, still()).await else {
            return Err(ticket);
        };
        ticket.advance(Phase::Holding);
        Ok((
            CommandLock::Scoped {
                _shared: shared,
                _rrids: rrids,
                _claim: ticket,
                loads,
                reactivates,
            },
            kept,
        ))
    }

    /// Every one of `targets`' per-RRID locks. Each round waits for a
    /// contended lock holding nothing, then tries the others, and on a busy
    /// one releases them all and waits for that one instead: waiting on each
    /// in turn would hold the first for as long as a job runs on a later one.
    /// Once a round fails after [`GATE_EXCLUSIVE_WAIT`] it takes them all in
    /// sorted order instead, holding those it has, so templates busy in turn
    /// cannot starve it.
    async fn take_template_locks(
        ticket: &Ticket,
        targets: &[TemplateKey],
    ) -> Vec<OwnedMutexGuard<()>> {
        if let [target] = targets {
            let named = (!target.key.is_empty()).then_some(target.key.as_str());
            ticket.retarget(named, GateMode::Shared);
            let rrid = ticket
                .wait(
                    Phase::WaitingTemplate,
                    Arc::clone(&target.lock).lock_owned(),
                )
                .await;
            return vec![rrid];
        }
        let keys: Vec<String> = targets.iter().map(|t| t.key.clone()).collect();
        let deadline = tokio::time::Instant::now() + GATE_EXCLUSIVE_WAIT;
        let mut next = 0;
        let rounds = 'retry: loop {
            ticket.retarget(Some(keys[next].as_str()), GateMode::Shared);
            let waited = ticket
                .wait(
                    Phase::WaitingTemplate,
                    Arc::clone(&targets[next].lock).lock_owned(),
                )
                .await;
            let mut waited = Some(waited);
            let mut held = Vec::with_capacity(targets.len());
            for (i, target) in targets.iter().enumerate() {
                let guard = if i == next {
                    waited.take()
                } else {
                    Arc::clone(&target.lock).try_lock_owned().ok()
                };
                let Some(guard) = guard else {
                    if tokio::time::Instant::now() >= deadline {
                        break 'retry None;
                    }
                    next = i;
                    continue 'retry;
                };
                held.push(guard);
            }
            break Some(held);
        };
        // No deadlock: a round waits holding nothing; this holds only keys sorted before its wait.
        let held = match rounds {
            Some(held) => held,
            None => {
                let mut held = Vec::with_capacity(targets.len());
                for (i, target) in targets.iter().enumerate() {
                    ticket.wait_holding(&keys[..i], &keys[i]);
                    let guard = ticket
                        .wait(
                            Phase::WaitingTemplate,
                            Arc::clone(&target.lock).lock_owned(),
                        )
                        .await;
                    held.push(guard);
                }
                held
            }
        };
        ticket.hold_templates(&keys);
        held
    }

    /// The registry gate in shared mode, once no exclusive request filed
    /// before `ticket` still waits for it (at once for a release, see
    /// [`release_lock`](Self::release_lock)). Exclusive requests never queue
    /// on the gate itself (see [`gate_exclusive`](Self::gate_exclusive)).
    async fn gate_shared(&self, ticket: &Ticket) -> OwnedRwLockReadGuard<()> {
        let shared = async {
            self.locks.yield_to_exclusive(ticket.id()).await;
            Arc::clone(&self.gate).read_owned().await
        };
        ticket.wait(Phase::WaitingGate, shared).await
    }

    /// The registry gate in exclusive mode, polled rather than queued for.
    ///
    /// `tokio`'s `RwLock` is fair, so a queued writer would block every later
    /// shared caller for as long as the holders before it run, unbounded.
    /// Polling `try_write` with a backoff keeps the wait to the
    /// [`GATE_EXCLUSIVE_WAIT`] budget; shared calls filed after this one hold
    /// back meanwhile ([`gate_shared`](Self::gate_shared)), so the running
    /// holders can drain.
    ///
    /// # Errors
    ///
    /// `session busy` at once when a background job holds the gate (it holds it
    /// for its whole run), or naming the holders once the budget runs out.
    async fn gate_exclusive(
        &self,
        ticket: &Ticket,
    ) -> Result<OwnedRwLockWriteGuard<()>, McpCommandError> {
        let poll = async {
            let deadline = tokio::time::Instant::now() + GATE_EXCLUSIVE_WAIT;
            let mut backoff = EXCLUSIVE_POLL_MIN;
            loop {
                if let Ok(write) = Arc::clone(&self.gate).try_write_owned() {
                    return Ok(write);
                }
                if let Some(jobs) = self.locks.job_holders(ticket.id()) {
                    return Err(session_busy(format!(
                        "session busy: background jobs hold the session: {jobs}. Wait for them \
                         (job_status) or stop one with job_cancel, then retry"
                    )));
                }
                let now = tokio::time::Instant::now();
                if now >= deadline {
                    return Err(session_busy(format!(
                        "session busy: no exclusive hold on the session within {}s; held by: \
                         {}. Retry once they finish",
                        GATE_EXCLUSIVE_WAIT.as_secs(),
                        ticket.holders(Phase::WaitingGate),
                    )));
                }
                tokio::time::sleep(backoff.min(deadline - now)).await;
                backoff = (backoff * 2).min(EXCLUSIVE_POLL_MAX);
            }
        };
        ticket.wait(Phase::WaitingGate, poll).await
    }

    /// Holds one template's per-RRID lock plus the registry-shared gate.
    ///
    /// For the hand-written document/transfer tools: the shared gate keeps the
    /// loaded set stable while tools on *other* templates run in parallel, and
    /// the per-RRID lock serialises against dispatch on the *same* template.
    ///
    /// `rrid` is the target template id, or `None` for the active one; the key
    /// is canonicalized, so short spellings take the same lock as the full RRID.
    /// Resolve and validate the target report *inside* the body.
    pub async fn scoped_lock(&self, rrid: Option<&str>) -> CommandLock {
        self.scoped_lock_filed(rrid, self.locks.open_resolving(Caller::current()), false)
            .await
            .expect("only a target_lock is refused")
    }

    /// [`scoped_lock`](Self::scoped_lock) for a tool's `template` argument:
    /// with none given and several templates loaded it is refused, naming
    /// them, before any template lock, never taken on whichever one is active.
    ///
    /// # Errors
    ///
    /// The ambiguous-template refusal of
    /// [`resolve_rrid`](crate::transfer_tools::resolve_rrid).
    pub(crate) async fn target_lock(
        &self,
        template: Option<&str>,
    ) -> Result<CommandLock, McpCommandError> {
        self.scoped_lock_filed(template, self.locks.open_resolving(Caller::current()), true)
            .await
    }

    /// [`scoped_lock`](Self::scoped_lock) for a release, which never yields to
    /// a waiting exclusive request: its budget is shorter than that wait, so
    /// yielding would leave the host lock it exists to release held.
    async fn release_lock(&self, rrid: &str) -> CommandLock {
        let ticket = self.locks.open_resolving(Caller::current());
        ticket.never_yield();
        self.scoped_lock_filed(Some(rrid), ticket, false)
            .await
            .expect("a named template is never refused")
    }

    /// [`scoped_lock`](Self::scoped_lock) for the request `ticket` files;
    /// with `refuse`, [`target_lock`](Self::target_lock)'s refusal.
    async fn scoped_lock_filed(
        &self,
        rrid: Option<&str>,
        mut ticket: Ticket,
        refuse: bool,
    ) -> Result<CommandLock, McpCommandError> {
        loop {
            let target = ticket
                .wait(Phase::WaitingResolve, self.scope_key(rrid, refuse))
                .await?;
            let still = async || {
                matches!(self.scope_key(rrid, refuse).await, Ok(now) if now == target).then_some(())
            };
            match self
                .scoped_attempt(ticket, std::slice::from_ref(&target), None, false, still)
                .await
            {
                Ok((held, ())) => return Ok(held),
                Err(back) => ticket = back,
            }
        }
    }

    /// The per-RRID lock `scoped_lock(rrid)` takes, or with `refuse` and no
    /// `rrid`, the refusal of several loaded templates.
    ///
    /// Interned under the session mutex, which every load and unload holds, so
    /// a key is in `rrid_locks` only while it names a loaded template or a
    /// load of it runs. An unloaded name gets an ephemeral lock instead — the
    /// body resolves next and refuses — so distinct bogus strings cannot grow
    /// the map; the empty fallback stays a single fixed entry.
    async fn scope_key(
        &self,
        rrid: Option<&str>,
        refuse: bool,
    ) -> Result<TemplateKey, McpCommandError> {
        let session = self.session.lock().await;
        if refuse
            && rrid.is_none()
            && let mtui_core::SingleTemplate::Ambiguous(loaded) =
                session.resolve_single_template(None, false)
        {
            return Err(crate::transfer_tools::ambiguous(&loaded));
        }
        let (key, known) = match rrid {
            Some(r) => {
                let key = canonical_template_name(r);
                let known = key.is_empty() || session.templates.contains(&key);
                (key, known)
            }
            // By construction empty or a loaded key (`add` sets it, `remove`
            // repoints it), so no validation needed.
            None => (
                session.templates.active_rrid().unwrap_or("").to_owned(),
                true,
            ),
        };
        let lock = if known {
            self.lock_for(&key)
        } else {
            Arc::new(Mutex::new(()))
        };
        Ok(TemplateKey { key, known, lock })
    }

    /// The registry-wide exclusive hold a nothing-loaded dispatch takes, for a
    /// hand-written tool that must act on the canonical session itself.
    ///
    /// # Errors
    ///
    /// The `session busy` refusal of [`gate_exclusive`](Self::gate_exclusive).
    pub(crate) async fn exclusive_lock(&self) -> Result<CommandLock, McpCommandError> {
        self.exclusive_with(
            self.locks
                .open(Caller::current(), None, GateMode::Exclusive),
        )
        .await
    }

    /// The gate exclusive for the request `ticket` files, naming the RRID it
    /// acts on when the ticket does.
    async fn exclusive_with(&self, ticket: Ticket) -> Result<CommandLock, McpCommandError> {
        let exclusive = self.gate_exclusive(&ticket).await?;
        ticket.advance(Phase::Holding);
        Ok(CommandLock::Exclusive(exclusive, ticket))
    }

    /// `err`'s text, naming the calls the lock board knows hold `rrid`.
    fn busy_text(&self, err: &EngineError, rrid: &str, own: Option<u64>) -> String {
        match self.locks.template_holders(rrid, own) {
            Some(holders) => format!("{err} (held by: {holders})"),
            None => err.to_string(),
        }
    }

    /// The live lock requests, holders and waiters, for `session_info`.
    pub(crate) fn lock_view(&self) -> serde_json::Value {
        self.locks.view()
    }

    /// The exclusive requests waiting for the gate, for `session_info`.
    pub(crate) fn waiting_exclusive_view(&self) -> serde_json::Value {
        self.locks.waiting_exclusive()
    }

    /// Quarantines `suspects` after `tool` panicked on them.
    pub(crate) fn quarantine(&self, tool: &str, location: Option<&str>, suspects: Vec<Suspect>) {
        let mut faults = lock_unpoisoned(&self.faults);
        faults.retain(Fault::live);
        for (rrid, entry) in suspects {
            if faults.iter().any(|fault| fault.entry.ptr_eq(&entry)) {
                continue;
            }
            faults.push(Fault {
                rrid,
                tool: tool.to_owned(),
                location: location.map(str::to_owned),
                entry,
            });
        }
    }

    /// The refusal of a write to one of `rrids` that is quarantined in
    /// `session`.
    pub(crate) fn quarantined(
        &self,
        session: &Session,
        rrids: &[String],
    ) -> Option<McpCommandError> {
        let faults = lock_unpoisoned(&self.faults);
        rrids.iter().find_map(|rrid| {
            let entry = session.templates.handle(rrid)?;
            faults
                .iter()
                .find(|fault| fault.matches(Arc::as_ptr(&entry)))
                .map(Fault::refusal)
        })
    }

    /// [`quarantined`](Self::quarantined) for command `name` on `scope`,
    /// which a read-only or [exempt](QUARANTINE_EXEMPT) command never is.
    fn quarantined_call(
        &self,
        session: &Session,
        name: &str,
        scope: &CallScope,
    ) -> Option<McpCommandError> {
        if crate::tools::is_read_only(name) || QUARANTINE_EXEMPT.contains(&name) {
            return None;
        }
        self.quarantined(session, scope.rrids())
    }

    /// Runs `fut`, a write under its template's holds, quarantining
    /// `suspects` if it panics before the holds drop, then unwinding on.
    pub(crate) async fn quarantining<F: Future>(
        &self,
        suspects: Vec<Suspect>,
        fut: F,
    ) -> F::Output {
        match panic_guard::contain(fut).await {
            Ok(out) => out,
            Err(panicked) => {
                self.quarantine(
                    &Caller::current().tool,
                    panicked.location.as_deref(),
                    suspects,
                );
                panic_guard::resume(panicked)
            }
        }
    }

    /// The writer tags of this session's loaded templates.
    pub(crate) fn writers(&self) -> &crate::writers::WriterBoard {
        &self.writers
    }

    /// The live faults, for `session_info`.
    pub(crate) fn fault_view(&self) -> serde_json::Value {
        let faults = lock_unpoisoned(&self.faults);
        faults
            .iter()
            .filter(|fault| fault.live())
            .map(|fault| {
                serde_json::json!({
                    "rrid": fault.rrid,
                    "tool": fault.tool,
                    "location": fault.location,
                })
            })
            .collect()
    }

    /// Releases pool claims and disconnects every loaded template's hosts.
    ///
    /// Mirrors the REPL `quit` disconnect path without its exit-flag /
    /// history-flush tail. **Every** connected host goes, including hosts
    /// attached while nothing was loaded (the null-report group); see
    /// [`Session::take_teardown_units`](mtui_core::Session::take_teardown_units).
    /// The timeout covers the mutex-taking preamble too, so a busy session is
    /// abandoned rather than hanging the idle-sweep.
    ///
    /// Returns `true` when every host was released, `false` when a busy session
    /// or a stuck host made it give up, so the caller can try again later.
    pub async fn close(&self) -> bool {
        self.close_with_timeout(HOST_CLOSE_TIMEOUT).await
    }

    /// [`close`](Self::close) with an explicit fan-out budget.
    ///
    /// The timeout seam exists so the colocated wedged-close unit test can bound
    /// the wait to a fraction of a second instead of [`HOST_CLOSE_TIMEOUT`].
    async fn close_with_timeout(&self, timeout: Duration) -> bool {
        let teardown = self.teardown(timeout, timeout, "close", None).await;
        if teardown.busy {
            // Unlike `unlock_after_abort`'s give-up, this one strands real work:
            // every host stays connected with its remote `/var/lock/mtui.lock`
            // held until some later call reaches the same session and retries.
            tracing::warn!(
                ?timeout,
                "close: session busy past the budget; host teardown abandoned entirely"
            );
        }
        for line in &teardown.lines {
            tracing::warn!("{line}");
        }
        teardown.complete
    }

    /// Releases pool claims and disconnects every teardown unit, all of them
    /// concurrently against one deadline `timeout` away, which covers the
    /// mutex-taking preamble too. Units it gives up on are kept for the next
    /// pass. `prefix` starts each line of the result, and `budget` is the
    /// budget those lines name. `lease_age` is the lease a hold left behind
    /// expires after, once nothing renews it.
    async fn teardown(
        &self,
        timeout: Duration,
        budget: Duration,
        prefix: &str,
        lease_age: Option<u64>,
    ) -> Teardown {
        // A handle session has no connection whose end closes it again, so a
        // call that outlives this close must be able to see it and close again.
        if self.kind == SessionKind::Handle {
            self.closed.store(true, Ordering::Release);
        }
        self.retired.store(true, Ordering::SeqCst);
        // Armed before the preamble, as in `unlock_after_abort`: the
        // mutex-taking preamble must be inside the budget too.
        let deadline = tokio::time::Instant::now() + timeout;

        // The session guard is dropped *before* the teardown awaits: holding a
        // `MutexGuard<Session>` across the per-entry `.await` would force the
        // close future to require `Session: Sync`, which it is not (the display
        // sink is `Send`-only). The handles keep each report alive on their own.
        let preamble = async { self.session.lock().await.take_named_teardown_units() };
        let Ok(handles) = tokio::time::timeout(timeout, preamble).await else {
            return Teardown {
                complete: false,
                busy: true,
                lines: Vec::new(),
            };
        };

        // A carried unit the take no longer yields (a moved-out null group) is
        // the one that cannot be recovered later.
        let carried = std::mem::take(&mut *lock_unpoisoned(&self.stranded));
        let mut units: Vec<(String, ReportEntry)> = carried
            .into_iter()
            .filter(|(_, entry)| !handles.iter().any(|(_, h)| Arc::ptr_eq(h, entry)))
            .collect();
        units.extend(handles);

        let secs = budget.as_secs();
        let outcomes =
            futures::future::join_all(units.into_iter().map(|(rrid, entry)| async move {
                let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                let (done, lines) =
                    teardown_unit(&rrid, &entry, left, secs, prefix, lease_age).await;
                (rrid, entry, done, lines)
            }))
            .await;

        let mut teardown = Teardown {
            complete: true,
            busy: false,
            lines: Vec::new(),
        };
        for (rrid, entry, done, lines) in outcomes {
            if !done {
                lock_unpoisoned(&self.stranded).push((rrid, entry));
            }
            teardown.complete &= done;
            teardown.lines.extend(lines);
        }
        teardown
    }

    /// Stops this session for the server's shutdown, within `budget`.
    ///
    /// Refuses new work, gives every running job and call `min(CANCEL_GRACE,
    /// budget / 4)` to stop at a checkpoint and aborts the rest, then tears
    /// down every unit on what is left while the interrupted jobs' audit
    /// records are written and every `job_cancel` under way ends. Skips `unlock_after_abort`: the teardown releases
    /// the same locks and the pool claims too. Each line of the report is
    /// logged at WARN as it is produced.
    pub(crate) async fn shutdown(self: &Arc<Self>, budget: Duration) -> ShutdownReport {
        let deadline = tokio::time::Instant::now() + budget;
        let calls = self.locks.foreground_holders();
        let grace = CANCEL_GRACE.min(budget / 4);
        self.begin_shutdown(grace);
        // After the cancel and under the jobs lock, where `admit` checks it: no
        // job can be minted that this snapshot misses. Claimed here, before an
        // await lets a worker end its job by itself.
        let mut claimed = Vec::new();
        let mut unstarted = Vec::new();
        for job in lock_unpoisoned(&self.jobs).values() {
            let j = lock_unpoisoned(job);
            if j.claim().is_ok() {
                claimed.push(Arc::clone(job));
            } else if j.state == JobState::Cancelled && !j.cancel.is_cancelled() {
                // Cancelled by no claim: its worker met the shutdown first.
                unstarted.push(format!(
                    "shutdown: job {} ({}) was kept from starting",
                    j.id, j.command
                ));
            }
        }
        let cancelling = lock_unpoisoned(&self.cancelling).clone();

        let mut report = ShutdownReport::default();
        if let Some(calls) = calls {
            report.push(format!(
                "shutdown: session {}: interrupting calls: {calls}",
                self.id
            ));
        }
        for line in unstarted {
            report.push(line);
        }
        // On tasks of their own, so a dropped shutdown leaves no claimed job running.
        let stops = futures::future::join_all(claimed.into_iter().map(|job| {
            let session = Arc::clone(self);
            let id = lock_unpoisoned(&job).id.clone();
            let stop =
                tokio::spawn(
                    async move { panic_guard::contain(session.interrupt_job(&job)).await },
                );
            async move { (id, stop.await) }
        }));
        let cancelled =
            futures::future::join_all(cancelling.iter().map(|job| self.await_cancelled(job)));
        let (stops, cancelled) = tokio::join!(stops, cancelled);
        report.lines.extend(cancelled);
        let mut stopped = Vec::new();
        for (id, joined) in stops {
            match joined {
                Ok(Ok((line, job, hosts))) => {
                    report.lines.push(line);
                    stopped.push((id, job, hosts));
                }
                Ok(Err(Panicked { location })) => report.push(format!(
                    "shutdown: stopping job {id} panicked at {}; its audit record is not written",
                    location.as_deref().unwrap_or("an unknown place")
                )),
                Err(_) => report.push(format!("shutdown: stopping job {id} did not finish")),
            }
        }

        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        // Released first: a wedged audit disk must not hold the hosts.
        let audits = futures::future::join_all(
            stopped
                .into_iter()
                .map(|(id, job, hosts)| self.audit_interrupted(id, job, hosts)),
        );
        let audits = async { tokio::join!(audits, self.records.write()) };
        let (teardown, audited) = tokio::join!(
            self.teardown(
                left,
                budget,
                "shutdown",
                mtui_hosts::lease::current().map(|k| k.lease_age())
            ),
            tokio::time::timeout_at(deadline, audits)
        );
        if audited.is_err() {
            report.push(format!(
                "shutdown: session {}: audit records of interrupted jobs unwritten after {}s",
                self.id,
                budget.as_secs()
            ));
        }
        if teardown.busy {
            let holders = self
                .locks
                .gate_holders()
                .unwrap_or_else(|| "no tracked call".to_owned());
            report.push(format!(
                "shutdown: session {} busy after {}s (held by: {holders}); nothing released \
                 for: {} (list may be incomplete)",
                self.id,
                budget.as_secs(),
                self.known_templates()
            ));
        }
        for line in teardown.lines {
            report.push(line);
        }
        report.complete = teardown.complete;
        report
    }

    /// Waits for a job a `job_cancel` is already stopping and logs it at WARN.
    /// Returns the line.
    async fn await_cancelled(&self, job: &StdMutex<Job>) -> String {
        // Twice its grace: the two are timed from the same moment.
        wait_terminal(job, self.cancel_grace() * 2).await;
        let line = {
            let j = lock_unpoisoned(job);
            format!(
                "shutdown: job {} ({}) was already being cancelled; ended {}",
                j.id, j.command, j.state
            )
        };
        tracing::warn!("{line}");
        line
    }

    /// Stops one job the shutdown claimed and logs it at WARN. Returns the
    /// line, the job and the hosts its audit record names.
    async fn interrupt_job(&self, job: &StdMutex<Job>) -> (String, Stopped, Option<Vec<String>>) {
        let id = lock_unpoisoned(job).id.clone();
        let stopped = self.stop_job(job).await;
        panic_guard::trip_task(STOP_TASK);
        let hosts = self
            .audit_hosts_within(&stopped.unlock, SHUTDOWN_HOSTS_WAIT)
            .await;
        let rrids = stopped.unlock.rrids();
        let line = format!(
            "shutdown: interrupted job {id} ({}) on {}; hosts: {}; {}",
            stopped.command,
            if rrids.is_empty() {
                "no template".to_owned()
            } else {
                rrids.join(", ")
            },
            if hosts.is_empty() {
                "unknown".to_owned()
            } else {
                hosts.join(", ")
            },
            if stopped.forced {
                "aborted mid-operation, its command may still be running on the hosts"
            } else {
                match stopped.state {
                    JobState::Done => "finished before it was stopped",
                    JobState::Failed if stopped.panicked => "panicked before it was stopped",
                    JobState::Failed => "failed before it was stopped",
                    JobState::Running | JobState::Cancelled => "stopped at a checkpoint",
                }
            }
        );
        tracing::warn!("{line}");
        let recorded = (stopped.ran == stopped.unlock).then_some(hosts);
        (line, stopped, recorded)
    }

    /// The terminal audit record of a job the shutdown stopped: `interrupted`,
    /// or `ok`, `error` or `panic` when it finished, failed or panicked within
    /// the grace.
    async fn audit_interrupted(&self, id: String, job: Stopped, hosts: Option<Vec<String>>) {
        self.audit_terminal(
            &job.command,
            &id,
            job.state,
            job.outcome(crate::audit::AuditOutcome::Interrupted),
            &job.ran,
            hosts,
            job.started,
            job.finished,
            job.queued_ms,
            job.refused,
        )
        .await;
    }

    /// The templates this session has locked for, sorted: read off the lock
    /// map, since the session itself is busy when this is asked.
    fn known_templates(&self) -> String {
        let mut rrids: Vec<String> = lock_unpoisoned(&self.rrid_locks)
            .keys()
            .filter(|rrid| !rrid.is_empty())
            .map(|rrid| one_line(rrid, None))
            .collect();
        if rrids.is_empty() {
            return "no known template".to_owned();
        }
        rrids.sort();
        rrids.join(", ")
    }

    /// A fresh capture buffer, bounded to the session's output budget, and the
    /// display writing into it.
    pub(crate) fn call_display(&self) -> (CommandPromptDisplay, SharedBuf) {
        let buf = SharedBuf::with_limit(self.max_output_bytes);
        (display_into(&buf), buf)
    }

    /// A per-call fork of `canonical` writing to `display`, with `cancel`
    /// installed as its token.
    ///
    /// Installed **unconditionally**, never inherited: a hard-aborted exclusive
    /// dispatch can leave a cancelled token on the canonical session (its
    /// restore is skipped when the worker future is dropped), and a fork
    /// inheriting that would die at its own pre-flight check.
    pub(crate) fn call_fork(
        &self,
        canonical: &Session,
        display: CommandPromptDisplay,
        cancel: CancellationToken,
    ) -> Session {
        let mut fork = canonical.fork_for_call(display);
        fork.set_cancel_token(cancel);
        fork
    }

    /// Runs a registered command and returns its captured, output-capped stdout.
    ///
    /// The central MCP dispatch primitive: `name`/`argv` go through the **same**
    /// engine the REPL uses, under this call's `command_lock`. A
    /// `--help`/`--version` request is a *success*.
    ///
    /// # Errors
    ///
    /// [`McpCommandError`] on a parse failure (`exit_code == 2`), an unknown
    /// command or a failing body (`1`), carrying the capped stdout produced
    /// before the failure plus the failure text as stderr.
    pub async fn run_command(
        &self,
        registry: &Registry,
        name: &str,
        argv: &[String],
    ) -> Result<String, McpCommandError> {
        self.run_command_cancellable(registry, name, argv, None, None)
            .await
    }

    /// [`run_command`](Self::run_command) with an optional per-job cancellation
    /// token installed on the session the dispatch runs on.
    ///
    /// The background-job worker passes its job's token so
    /// [`job_cancel`](Self::job_cancel) can cancel exactly that dispatch;
    /// foreground calls pass `None`. `ran_under`, when given, is filled with the
    /// scope the dispatch resolves once it holds its lock. A panic in the
    /// dispatch is folded into the failure envelope.
    async fn run_command_cancellable(
        &self,
        registry: &Registry,
        name: &str,
        argv: &[String],
        cancel: Option<CancellationToken>,
        ran_under: Option<&ScopeSlot>,
    ) -> Result<String, McpCommandError> {
        self.run_command_contained(registry, name, argv, cancel, ran_under)
            .await
            .unwrap_or_else(|panicked| Err(panicked.into_error(name)))
    }

    /// [`run_command_cancellable`](Self::run_command_cancellable), keeping a
    /// panic in the dispatch apart from an ordinary failure.
    ///
    /// The panicked call's own operation locks are released before its holds
    /// drop, so a queued successor never finds them taken. A reload that
    /// found its loaded template changed under that template's own lock runs
    /// again under the exclusive gate, with `--reload` so that it does not ask
    /// TeReGen about the change again.
    async fn run_command_contained(
        &self,
        registry: &Registry,
        name: &str,
        argv: &[String],
        cancel: Option<CancellationToken>,
        ran_under: Option<&ScopeSlot>,
    ) -> Result<Result<String, McpCommandError>, PanickedCall> {
        let mut reload = false;
        let first = self
            .run_command_attempt(registry, name, argv, cancel.clone(), ran_under, &mut reload)
            .await;
        if !reload {
            return first;
        }
        let mut full = argv.to_vec();
        full.push("--reload".to_owned());
        self.run_command_attempt(registry, name, &full, cancel, ran_under, &mut reload)
            .await
    }

    /// One dispatch of [`run_command_contained`](Self::run_command_contained),
    /// under the exclusive gate when `reload` is set. Sets `reload` when the
    /// body asks for that.
    async fn run_command_attempt(
        &self,
        registry: &Registry,
        name: &str,
        argv: &[String],
        cancel: Option<CancellationToken>,
        ran_under: Option<&ScopeSlot>,
        reload: &mut bool,
    ) -> Result<Result<String, McpCommandError>, PanickedCall> {
        if self.is_shutting_down() {
            return Ok(Err(shutting_down()));
        }
        // Per-call output isolation: overlapping calls never share stdout.
        let call_buf = SharedBuf::with_limit(self.max_output_bytes);
        let call_cancel = cancel.unwrap_or_default();
        // Taken *before* touching the session, so same-RRID and unscoped calls
        // serialise and canonical-session commands drain in-flight per-RRID work.
        let (lock, fork) = match self
            .command_lock_forking(
                registry,
                name,
                argv,
                Some((&call_buf, &call_cancel)),
                *reload,
            )
            .await
        {
            Ok(held) => held,
            Err(err) => return Ok(Err(err)),
        };
        let claim_id = lock.claim_id();
        let (loading, reactivating) = match &lock {
            CommandLock::Scoped {
                loads, reactivates, ..
            } => (loads.clone(), *reactivates),
            _ => (None, false),
        };
        // Held to the end of the call, or until a cancelled call is dropped.
        let hold = CallHold {
            session: self,
            lock: Some(lock),
            loads: loading.clone(),
        };
        let lock = hold.lock.as_ref().expect("held until the hold drops");
        let exclusive = matches!(lock, CommandLock::Exclusive(..));
        let mut scope = CallScope::None;
        // A read-only call changes nothing, so its panic quarantines nothing.
        let mut suspected: Vec<Suspect> = Vec::new();
        let mut refused: Option<McpCommandError> = None;

        let result = match lock {
            // Concurrent path. The fork *shares* the reports' per-entry locks and
            // the canonical mutex is not held across the dispatch, so
            // different-RRID calls run in parallel and a slow session-level call
            // never blocks a scoped resolve. Content mutations stay visible to
            // the canonical session; the fork's config/registry structure is
            // discarded, which is sound because anything mutating those declares
            // `requires_canonical_session` and takes the exclusive path.
            CommandLock::Scoped { .. } | CommandLock::Shared(..) | CommandLock::Ungated(..) => {
                // *Spawned*: the caller drives us via `join!` on one task, and
                // only a separate task yields real parallelism (hence the owned
                // `Arc<dyn Command>` and cloned argv). The lock already proved
                // the command resolves.
                let command = registry
                    .get(name)
                    .expect("shared/scoped/ungated lock implies a resolvable command")
                    .clone();
                let mut call_session = fork.expect("a shared hold comes with its fork");
                if loading.is_some() || reactivating {
                    // On no template, so the load claims no sibling's entry
                    // while it waits for TeReGen.
                    let _ = call_session.activate("");
                    call_session.set_load_publisher(self.load_publisher());
                }
                scope = call_scope(registry, &call_session, name, argv);
                record_scope(ran_under, || scope.clone());
                if let Some(refusal) = self.quarantined_call(&call_session, name, &scope) {
                    return Ok(Err(refusal));
                }
                if !crate::tools::is_read_only(name) {
                    suspected = suspects(&call_session, &scope);
                }
                self.refresh_commit_waits(&mut call_session, name, &scope);
                let argv_owned = argv.to_vec();
                let mut handle = AbortOnDrop(tokio::spawn(async move {
                    panic_guard::contain(dispatch_command(
                        command.as_ref(),
                        &mut call_session,
                        &argv_owned,
                    ))
                    .await
                }));
                match (&mut handle.0).await {
                    Ok(contained) => contained,
                    Err(_join_err) => Err(Panicked::default()),
                }
            }
            // Exclusive path: no concurrent readers, so dispatch against the
            // canonical session, whose config/registry-structure mutations must
            // persist. The active guard is released afterwards because
            // `Command::run` re-installs one on the active entry as it returns,
            // and a lingering guard would fail a later concurrent forked call's
            // `try_lock_owned` in `activate`. Each call re-establishes its own.
            CommandLock::Exclusive(..) => {
                panic_guard::contain(async {
                    let mut session = self.session.lock().await;
                    scope = call_scope(registry, &session, name, argv);
                    record_scope(ran_under, || scope.clone());
                    refused = self.quarantined_call(&session, name, &scope);
                    if refused.is_some() {
                        return Ok(());
                    }
                    if !crate::tools::is_read_only(name) {
                        suspected = suspects(&session, &scope);
                    }
                    self.refresh_commit_waits(&mut session, name, &scope);
                    let prev_display =
                        std::mem::replace(&mut session.display, display_into(&call_buf));
                    // Installed unconditionally rather than swapped-and-restored, for
                    // the same self-healing reason as the scoped path above.
                    session.set_cancel_token(call_cancel.clone());
                    let result = dispatch_argv(registry, &mut session, name, argv).await;
                    // Best-effort; skipped when the worker future is dropped
                    // mid-dispatch, which is what the install above heals.
                    session.set_cancel_token(CancellationToken::new());
                    session.display = prev_display;
                    session.release_active_guard();
                    result
                })
                .await
            }
        };
        if let Some(refusal) = refused {
            return Ok(Err(refusal));
        }
        let unlock = match &result {
            Err(panicked) => {
                tracing::error!(
                    tool = name,
                    location = panicked.location.as_deref().unwrap_or("unknown"),
                    "tool call panicked; releasing its operation locks"
                );
                // Before the release's await, which a cancel can drop the call at,
                // and before the holds drop, so no queued write runs on what it left.
                self.quarantine(name, panicked.location.as_deref(), suspected);
                // The shutdown's teardown releases every lock and claim right after.
                if self.is_shutting_down() {
                    AbortUnlock::default()
                } else {
                    // A load addresses no template, but holds the lock of the one
                    // it published, which was not loaded before.
                    let released = match loading {
                        Some(rrid) => CallScope::Templates(vec![rrid]),
                        None => scope,
                    };
                    self.release_after_panic(&released, &call_cancel, exclusive)
                        .await
                }
            }
            Ok(_) => AbortUnlock::default(),
        };
        drop(hold);

        // The sink already bounded the output at write time, discarding overflow
        // before it was ever buffered; if it dropped anything, append the notice
        // `cap_output` would have, once, with the write-time overrun count.
        // Otherwise the text is within budget and `cap_output` is a no-op.
        let (captured, dropped) = call_buf.take_with_dropped();
        let text = if dropped > 0 {
            let mut t = captured;
            t.push_str(&truncation_notice(dropped, self.max_output_bytes));
            t
        } else {
            cap_output(captured, self.max_output_bytes)
        };

        let result = match result {
            Ok(result) => result,
            Err(panicked) => {
                return Err(PanickedCall {
                    panicked,
                    unlock: Box::new(unlock),
                    stdout: text,
                });
            }
        };
        if reactivating
            && matches!(
                result,
                Err(EngineError::Command(CommandError::ReloadNeedsSession(_)))
            )
        {
            *reload = true;
        }
        Ok(match result {
            Ok(()) => Ok(text),
            // argparse-exit-0. clap renders help into the `Parse` message rather
            // than the display sink, so surface that; a genuine usage error is
            // exit 2 below.
            Err(EngineError::Parse {
                help_or_version: true,
                message,
            }) => Ok(cap_output(message, self.max_output_bytes)),
            Err(err) => {
                let (stderr, exit_code) = match &err {
                    EngineError::Parse { message, .. } => (message.clone(), 2),
                    EngineError::Command(CommandError::TemplateBusy(rrid)) => {
                        (self.busy_text(&err, rrid, Some(claim_id)), 1)
                    }
                    other => (other.to_string(), 1),
                };
                // Parse and command errors can quote the caller's argv verbatim.
                // Cleaned before the cut too: an escape string opened before it would eat the notice.
                let stderr = one_line(
                    &cap_output(one_line(&stderr, None), self.max_output_bytes),
                    None,
                );
                Err(McpCommandError {
                    stdout: text,
                    stderr,
                    exit_code,
                    cancelled: matches!(err, EngineError::Command(CommandError::Cancelled(_))),
                })
            }
        })
    }

    /// [`run_command`](Self::run_command) with optional progress heartbeats.
    ///
    /// With `Some` sink the whole dispatch, lock wait included, is raced against
    /// a heartbeat firing every `interval` so a slow call does not time the
    /// client out; `None` is [`run_command`](Self::run_command) verbatim.
    ///
    /// # Errors
    ///
    /// Propagates [`McpCommandError`] unchanged; the heartbeat path never alters
    /// the command's result.
    pub(crate) async fn run_command_with_progress(
        &self,
        registry: &Registry,
        name: &str,
        argv: &[String],
        sink: Option<&dyn ProgressSink>,
        interval: Duration,
        ran_under: Option<&ScopeSlot>,
    ) -> Result<String, McpCommandError> {
        run_with_heartbeat(
            self.run_command_cancellable(registry, name, argv, None, ran_under),
            sink,
            name,
            interval,
        )
        .await
    }

    /// [`run_command_with_progress`](Self::run_command_with_progress) driven
    /// against the MCP client's own `notifications/cancelled`, with the same
    /// two-stage contract as [`job_cancel`](Self::job_cancel): cooperative signal
    /// → [`CANCEL_GRACE`] (the shutdown's own grace once it began) → forced
    /// abort → best-effort operation-lock release.
    ///
    /// Only a synthesised **command** tool can hold `/var/lock/mtui.lock`, so
    /// only the server's command-tool path routes here.
    ///
    /// A cooperative stop inside the grace unwinds the dispatch's own flow,
    /// which runs its own `unlock()`, so [`ToolOutcome::Completed`] carries that
    /// flow's verdict; only a forced abort yields [`ToolOutcome::Aborted`].
    ///
    /// The post-abort unlock releases the scope recorded in `ran_under` (empty
    /// if the abort preceded the lock). In that case the scope is resolved
    /// afresh with a quarter of [`ABORT_UNLOCK_BUDGET`]: a concurrent
    /// *exclusive* dispatch can hold the session for minutes, so a slow resolve
    /// falls back to every loaded template rather than eat the budget.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run_command_client_cancellable(
        &self,
        registry: &Registry,
        name: &str,
        argv: &[String],
        sink: Option<&dyn ProgressSink>,
        interval: Duration,
        client_ct: &CancellationToken,
        ran_under: Option<&ScopeSlot>,
    ) -> ToolOutcome {
        // The unlock needs the dispatch's scope whether or not the caller asks.
        let own = ScopeSlot::new();
        let ran_under = ran_under.unwrap_or(&own);
        let token = CancellationToken::new();
        let mut fut = Box::pin(run_with_heartbeat(
            self.run_command_contained(registry, name, argv, Some(token.clone()), Some(ran_under)),
            sink,
            name,
            interval,
        ));
        let settled = |r: Result<Result<String, McpCommandError>, PanickedCall>| match r {
            Ok(r) => ToolOutcome::Completed(r),
            Err(panicked) => ToolOutcome::Panicked(panicked.into_error(name)),
        };
        tokio::select! {
            biased;
            r = &mut fut => return settled(r),
            () = client_ct.cancelled() => {}
        }
        // Cooperative stage: signal the seam before touching the future.
        token.cancel();
        if let Ok(r) = tokio::time::timeout(self.cancel_grace(), &mut fut).await {
            return settled(r);
        }
        // Forced stage. The future is dropped *before* the unlock pass because on
        // the exclusive path it holds the canonical session mutex for its whole
        // life, so the pass's preamble would otherwise time out as `stalled`.
        drop(fut);
        // The shutdown's teardown releases every lock and claim right after.
        if self.is_shutting_down() {
            return ToolOutcome::Aborted(AbortUnlock::default());
        }
        let scope = match ran_under.get() {
            Some(dispatched) => dispatched.clone(),
            // For the unlock only: the call ran under no scope, and records none.
            None => tokio::time::timeout(
                ABORT_UNLOCK_BUDGET / 4,
                self.resolve_call_scope(registry, name, argv),
            )
            .await
            .unwrap_or_default(),
        };
        ToolOutcome::Aborted(
            self.unlock_unless_shut_down(&scope, &token, ABORT_UNLOCK_BUDGET)
                .await,
        )
    }

    /// Resolve the template scope of a call — for a backgrounded fan-out and
    /// the post-abort unlock — exactly as the foreground dispatch does (via
    /// [`resolve_command_templates`], applying the command's own
    /// [`Scope`](mtui_core::Scope) against the loaded set), so the two match.
    /// Only [`CallScope::Templates`] pins a job; the caller keeps the
    /// single-job path otherwise. [`command_lock_forking`](Self::command_lock_forking) gates
    /// on the same [`addresses_template`] predicate, so the two resolvers
    /// cannot disagree.
    pub(crate) async fn resolve_call_scope(
        &self,
        registry: &Registry,
        name: &str,
        argv: &[String],
    ) -> CallScope {
        // Nothing to pin: the parser has no `-T`, and an unscoped job makes the
        // cancel path fall back to every loaded template — where a
        // `load_template` job's hosts are. Checked before the session is locked.
        if !registry
            .get(name)
            .is_some_and(|command| addresses_template(command.as_ref()))
        {
            return CallScope::None;
        }
        let session = self.session.lock().await;
        call_scope(registry, &session, name, argv)
    }

    /// [`resolve_call_scope`](Self::resolve_call_scope) for a background job.
    ///
    /// # Errors
    ///
    /// Refuses, minting no job, a job whose template scope does not resolve:
    /// its dispatch would fail at once, or behind another job's `session busy`.
    pub(crate) async fn background_scope(
        &self,
        registry: &Registry,
        name: &str,
        argv: &[String],
    ) -> Result<CallScope, McpCommandError> {
        let Some(command) = registry
            .get(name)
            .filter(|command| addresses_template(command.as_ref()))
        else {
            return Ok(CallScope::None);
        };
        let session = self.session.lock().await;
        if let Some(why) = unresolved_scope(command.as_ref(), &session, argv) {
            return Err(McpCommandError {
                stdout: String::new(),
                stderr: format!("not started: {why}"),
                exit_code: 1,
                cancelled: false,
            });
        }
        Ok(call_scope(registry, &session, name, argv))
    }

    /// Reject a spawn of `n` new jobs when it would breach the active cap.
    ///
    /// Enforced against the *projected* running count so a fan-out is admitted or
    /// rejected whole. Must be called holding `jobs_guard`, so the count and the
    /// subsequent inserts are atomic against a concurrent (http) spawn.
    ///
    /// # Errors
    ///
    /// [`McpCommandError`] (exit 1) naming the active/max counts.
    fn admit(
        &self,
        jobs_guard: &HashMap<String, Arc<StdMutex<Job>>>,
        n: usize,
    ) -> Result<(), McpCommandError> {
        if self.is_shutting_down() {
            return Err(shutting_down());
        }
        if self.max_active_jobs == 0 {
            return Ok(());
        }
        let active = jobs_guard
            .values()
            .filter(|j| lock_unpoisoned(j).state == JobState::Running)
            .count();
        if active + n > self.max_active_jobs {
            return Err(McpCommandError {
                stdout: String::new(),
                stderr: format!(
                    "too many active jobs ({active}/{max}); wait for one to finish \
                     or cancel one before starting {n} more",
                    max = self.max_active_jobs,
                ),
                exit_code: 1,
                cancelled: false,
            });
        }
        Ok(())
    }

    /// Create, register and start one worker for `argv`, inserting it into the
    /// already-locked `jobs_guard` and returning its id.
    ///
    /// The worker runs through [`run_command`](Self::run_command), records the
    /// terminal state/result on the job's `Arc<StdMutex<Job>>`, and FIFO-evicts
    /// terminal records past the completed cap on settling. `self` is an `Arc`
    /// because the spawned task must own the session for its `'static` lifetime.
    ///
    /// `scope` is the caller's already-computed template scope for `argv` (see
    /// [`Job::scope`]), [`CallScope::None`] when it could not resolve one.
    fn mint_job(
        self: &Arc<Self>,
        jobs_guard: &mut HashMap<String, Arc<StdMutex<Job>>>,
        registry: Arc<Registry>,
        name: &str,
        argv: Vec<String>,
        job_id: String,
        scope: CallScope,
    ) -> String {
        let cancel = CancellationToken::new();
        let dispatched = Arc::new(ScopeSlot::new());
        let queued = Arc::new(AtomicU64::new(0));
        let job = Arc::new(StdMutex::new(Job {
            id: job_id.clone(),
            command: name.to_owned(),
            scope,
            dispatched: Arc::clone(&dispatched),
            state: JobState::Running,
            started: Instant::now(),
            queued: Arc::clone(&queued),
            finished: None,
            result: None,
            error: None,
            exit_code: None,
            panicked: false,
            refused: false,
            handle: None,
            cancel: cancel.clone(),
            done: CancellationToken::new(),
        }));
        jobs_guard.insert(job_id.clone(), Arc::clone(&job));

        let session = Arc::clone(self);
        let name = name.to_owned();
        let worker_job = Arc::clone(&job);
        let terminal_job_id = job_id.clone();
        // Fails only once the shutdown waits, which mints no job.
        let unrecorded = Arc::clone(&self.records).try_read_owned();
        let handle = tokio::spawn(async move {
            let _unrecorded = unrecorded;
            let caller = Caller {
                tool: name.clone(),
                job: Some(terminal_job_id.clone()),
                queued,
            };
            // The worker is contained too: a panic outside the dispatch must
            // still settle the record, wake its waiters and free its slot.
            let outcome = caller
                .scope(panic_guard::contain(session.run_command_contained(
                    &registry,
                    &name,
                    &argv,
                    Some(cancel),
                    Some(&dispatched),
                )))
                .await;
            let (outcome, panicked) = match outcome {
                Ok(Ok(outcome)) => (outcome, false),
                Ok(Err(call)) => (Err(call.into_error(&name)), true),
                Err(panicked) => (
                    Err(PanickedCall {
                        panicked,
                        unlock: Box::default(),
                        stdout: String::new(),
                    }
                    .into_error(&name)),
                    true,
                ),
            };
            let settled = {
                let mut j = lock_unpoisoned(&worker_job);
                // The cancel path owns a claimed job's terminal audit record.
                let claimed = j.cancel.is_cancelled();
                // No longer running once a forced abort has settled it.
                if j.state == JobState::Running {
                    match outcome {
                        Ok(out) => {
                            j.result = Some(out);
                            j.settle(JobState::Done);
                        }
                        Err(err) => {
                            j.refused = err.is_busy_refusal();
                            j.result = Some(err.stdout);
                            j.error = Some(err.stderr);
                            j.exit_code = Some(err.exit_code);
                            j.panicked = panicked;
                            j.settle(if err.cancelled {
                                JobState::Cancelled
                            } else {
                                JobState::Failed
                            });
                        }
                    }
                }
                if claimed {
                    None
                } else {
                    Some((
                        j.state,
                        j.command.clone(),
                        ran_scope(&j.dispatched),
                        j.started,
                        j.finished.expect("just set"),
                        j.queued.load(Ordering::Relaxed),
                        j.refused,
                    ))
                }
            };
            if let Some((state, command, scope, started, finished, queued_ms, refused)) = settled {
                let outcome = if state == JobState::Done {
                    crate::audit::AuditOutcome::Ok
                } else if panicked {
                    crate::audit::AuditOutcome::Panic
                } else if state == JobState::Cancelled {
                    // Unclaimed, so only the shutdown's refusal can have ended it.
                    crate::audit::AuditOutcome::Interrupted
                } else {
                    crate::audit::AuditOutcome::Error
                };
                session
                    .audit_terminal(
                        &command,
                        &terminal_job_id,
                        state,
                        outcome,
                        &scope,
                        None,
                        started,
                        finished,
                        queued_ms,
                        refused,
                    )
                    .await;
            }
            session.evict_completed();
        });
        lock_unpoisoned(&job).handle = Some(handle);
        job_id
    }

    /// FIFO-evict terminal job records beyond
    /// [`max_completed_jobs`](Self::max_completed_jobs), keeping the
    /// newest-`finished` ones. Running jobs are never evicted. Runs under the
    /// jobs lock, never across an await.
    fn evict_completed(&self) {
        if self.max_completed_jobs == 0 {
            return;
        }
        let mut jobs = lock_unpoisoned(&self.jobs);
        let mut terminal: Vec<(Instant, String)> = jobs
            .values()
            .filter_map(|j| {
                let j = lock_unpoisoned(j);
                j.finished
                    .filter(|_| j.state != JobState::Running)
                    .map(|f| (f, j.id.clone()))
            })
            .collect();
        if terminal.len() <= self.max_completed_jobs {
            return;
        }
        terminal.sort_by_key(|(finished, _)| *finished);
        let evict = terminal.len() - self.max_completed_jobs;
        let mut evicted = lock_unpoisoned(&self.evicted);
        for (_, id) in terminal.into_iter().take(evict) {
            jobs.remove(&id);
            evicted.push_back(id);
        }
        while evicted.len() > self.max_completed_jobs {
            evicted.pop_front();
        }
    }

    /// Start `name`/`argv` in the background and return its job id.
    ///
    /// Mints exactly **one** job (id `"<command>-<n>.<instance>"`) and returns
    /// immediately.
    /// The tool layer calls [`start_jobs`](Self::start_jobs) instead, for one job
    /// per template; this is the primitive for tests and non-fan-out callers.
    ///
    /// # Errors
    ///
    /// [`McpCommandError`] (exit 1), spawning no worker, when the session is
    /// already at `max_active_jobs` running jobs.
    pub fn start_job(
        self: &Arc<Self>,
        registry: Arc<Registry>,
        name: &str,
        argv: Vec<String>,
    ) -> Result<String, McpCommandError> {
        // Synchronous, so it cannot resolve the template scope (that needs the
        // session lock): the job records no scope and a forced cancel falls
        // back to every loaded template. See `Job::scope`.
        self.start_job_scoped(registry, name, argv, CallScope::None)
    }

    /// [`start_job`](Self::start_job) with the caller's already-resolved
    /// template scope recorded on the job (see [`Job::scope`]).
    ///
    /// # Errors
    ///
    /// As [`start_job`](Self::start_job).
    fn start_job_scoped(
        self: &Arc<Self>,
        registry: Arc<Registry>,
        name: &str,
        argv: Vec<String>,
        scope: CallScope,
    ) -> Result<String, McpCommandError> {
        let mut jobs = lock_unpoisoned(&self.jobs);
        self.admit(&jobs, 1)?;
        let n = self.job_counter.fetch_add(1, Ordering::SeqCst) + 1;
        let job_id = crate::instance_ids::job_id(name, n, &self.instance);
        Ok(self.mint_job(&mut jobs, registry, name, argv, job_id, scope))
    }

    /// Start `name`/`argv` in the background, fanning out one job per template.
    ///
    /// Resolves the target templates as the foreground path does and mints one
    /// `-T`-scoped job each, so a fan-out is observable and cancellable per
    /// template. A single template (or none) yields one job with the plain
    /// `<command>-<n>.<instance>` id.
    ///
    /// The single-template job is `-T`-scoped too: a `load_template` between
    /// mint and dispatch would otherwise widen the dispatch beyond what the job
    /// record names, and a cancel would strand the unrecorded template's locks.
    /// A command addressing no template ([`mtui_core::addresses_template`]) gets
    /// neither the `-T` nor a scope.
    ///
    /// # Errors
    ///
    /// [`McpCommandError`] (exit 1) when spawning the resolved jobs would breach
    /// `max_active_jobs`; the whole fan-out is rejected atomically.
    pub async fn start_jobs(
        self: &Arc<Self>,
        registry: Arc<Registry>,
        name: &str,
        argv: Vec<String>,
    ) -> Result<Vec<String>, McpCommandError> {
        let scope = self.resolve_call_scope(&registry, name, &argv).await;
        self.mint_jobs(registry, name, argv, scope)
    }

    /// [`start_jobs`](Self::start_jobs) for an already-resolved `scope`, so a
    /// caller can record the scope the jobs were minted with.
    ///
    /// # Errors
    ///
    /// As [`start_jobs`](Self::start_jobs).
    pub(crate) fn mint_jobs(
        self: &Arc<Self>,
        registry: Arc<Registry>,
        name: &str,
        argv: Vec<String>,
        scope: CallScope,
    ) -> Result<Vec<String>, McpCommandError> {
        match scope {
            CallScope::Templates(rrids) if rrids.len() > 1 => {
                let mut jobs = lock_unpoisoned(&self.jobs);
                self.admit(&jobs, rrids.len())?;
                Ok(rrids
                    .into_iter()
                    .map(|rrid| {
                        let n = self.job_counter.fetch_add(1, Ordering::SeqCst) + 1;
                        let token = rrid.replace(':', "_");
                        let job_id = crate::instance_ids::job_id(
                            &format!("{name}-{token}"),
                            n,
                            &self.instance,
                        );
                        let scoped_argv = scope_argv(&rrid, &argv);
                        self.mint_job(
                            &mut jobs,
                            Arc::clone(&registry),
                            name,
                            scoped_argv,
                            job_id,
                            CallScope::Templates(vec![rrid]),
                        )
                    })
                    .collect())
            }
            // One real template: keep the single-job path and its stable id
            // shape, but scope argv and record the RRID so the dispatch cannot
            // drift from what the job says it targets.
            CallScope::Templates(mut rrids) if rrids.len() == 1 => {
                let rrid = rrids.pop().expect("len == 1");
                let scoped_argv = scope_argv(&rrid, &argv);
                Ok(vec![self.start_job_scoped(
                    registry,
                    name,
                    scoped_argv,
                    CallScope::Templates(vec![rrid]),
                )?])
            }
            // Nothing real resolves: no template to pin to, but the scope (the
            // null report, or none) is recorded on the job.
            scope => Ok(vec![self.start_job_scoped(registry, name, argv, scope)?]),
        }
    }

    /// A poll-facing snapshot: `elapsed_s` frozen at `finished` once terminal,
    /// else measured to now, rounded to 0.1s.
    fn view(job: &Job) -> JobView {
        let end = job.finished.unwrap_or_else(Instant::now);
        JobView {
            id: job.id.clone(),
            command: job.command.clone(),
            state: job.state,
            elapsed_s: elapsed_tenths(job.started, end),
        }
    }

    /// Return a view of every job started in this session.
    #[must_use]
    pub fn job_list(&self) -> Vec<JobView> {
        lock_unpoisoned(&self.jobs)
            .values()
            .map(|j| Self::view(&lock_unpoisoned(j)))
            .collect()
    }

    /// Return `job_id`'s state view, first parking up to `budget` for the job to
    /// become terminal.
    ///
    /// A zero `budget` is the plain poll. The record is looked up **once** and
    /// its `Arc` held across the wait, so a concurrent eviction cannot turn a
    /// job that settled meanwhile into `"no such job"`.
    ///
    /// # Errors
    ///
    /// [`McpCommandError`] (exit 1) with `"no such job: <id>"` when `job_id` is
    /// not in the table.
    pub async fn job_status_wait(
        &self,
        job_id: &str,
        budget: Duration,
    ) -> Result<JobView, McpCommandError> {
        let job = self.job(job_id)?;
        wait_terminal(&job, budget).await;
        Ok(Self::view(&lock_unpoisoned(&job)))
    }

    /// Return a finished job's stdout, first parking up to `budget` for the job
    /// to become terminal.
    ///
    /// A zero `budget` is the plain fetch. The wait is not a guarantee: a job
    /// still running when the budget lapses gets the "still running" error. A
    /// job being cancelled is still running until it stops or is aborted, so
    /// the wait returns the verdict it keeps.
    ///
    /// # Errors
    ///
    /// [`McpCommandError`] when the id is unknown, the job is still running
    /// (pointing the caller at `wait_seconds`), it failed (carrying its captured
    /// stdout / error / exit code), or it was cancelled.
    pub async fn job_result_wait(
        &self,
        job_id: &str,
        budget: Duration,
    ) -> Result<String, McpCommandError> {
        let job = self.job(job_id)?;
        wait_terminal(&job, budget).await;
        result_of(job_id, &lock_unpoisoned(&job))
    }

    /// Cancel a running job; error if the id is unknown.
    ///
    /// Truthful and two-stage: the job's [`CancellationToken`] is cancelled
    /// first, then the worker task is aborted if the cooperative grace elapses.
    /// The remote SSH/subprocess operation may still run to completion, so the
    /// reply says the abort was forced.
    ///
    /// A forced abort drops the dispatch mid-`await`, so its own `unlock()` never
    /// runs and `/var/lock/mtui.lock` would be stranded on every host of every
    /// template the job was scoped to. The forced arm therefore releases it and
    /// reports the per-host outcome; the cooperative arm does **not**, since the
    /// unwound flow ran its own unlock. Only locks the job's **own** host group
    /// took are released, never a comment-marked exclusive reservation — see
    /// [`HostsGroup::unlock_held`](mtui_hosts::HostsGroup::unlock_held).
    ///
    /// Unlocking unconditionally matches the command-timeout path. For a package
    /// transaction the package manager's own lock still serialises, so leaving
    /// mtui's lock behind would only block other testers; for a `run` or `reboot`
    /// the release is mtui-side bookkeeping and the remote command may still be
    /// executing. Nothing else is done at the hosts.
    ///
    /// A job already terminal is **not** re-cancelled: the reply names its actual
    /// state instead of claiming a cancellation that never happened. So does the
    /// reply for a job whose command returns success within the grace, which ends
    /// `done` with its output, or panics in it, which ends `failed`. A second
    /// cancel during the grace claims nothing.
    ///
    /// The cancel runs on a task of its own: a caller dropped while it waits
    /// still gets the job ended, its locks released and its record written. The
    /// shutdown cuts its grace short and waits for it until its own deadline.
    ///
    /// # Errors
    ///
    /// [`McpCommandError`] (exit 1) with `"no such job: <id>"` when unknown.
    pub async fn job_cancel(self: &Arc<Self>, job_id: &str) -> Result<String, McpCommandError> {
        self.job_cancel_with_budget(job_id, ABORT_UNLOCK_BUDGET)
            .await
    }

    /// [`job_cancel`](Self::job_cancel) with an explicit post-abort unlock
    /// budget.
    ///
    /// The seam lets the budget-expiry test bound the wait, and the
    /// `call_log` terminal-anchor test burn a preamble timeout on purpose.
    ///
    /// # Errors
    ///
    /// As [`job_cancel`](Self::job_cancel).
    pub(crate) async fn job_cancel_with_budget(
        self: &Arc<Self>,
        job_id: &str,
        unlock_budget: Duration,
    ) -> Result<String, McpCommandError> {
        let job = self.job(job_id)?;
        let session = Arc::clone(self);
        let id = job_id.to_owned();
        let under_way = Arc::clone(&self.records).read_owned().await;
        // A spawned task does not inherit the task-local caller its waits count on.
        let task = Caller::current_or("job_cancel").scope(async move {
            let _under_way = under_way;
            panic_guard::contain(session.cancel_job(&job, &id, unlock_budget)).await
        });
        match tokio::spawn(task).await {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(panicked)) => panic_guard::resume(panicked),
            Err(_) => Err(McpCommandError {
                stdout: String::new(),
                stderr: format!("cancelling job {job_id} failed; check it with job_status"),
                exit_code: 1,
                cancelled: false,
            }),
        }
    }

    /// [`job_cancel_with_budget`](Self::job_cancel_with_budget)'s body, which
    /// must run to its end once it has claimed `job`. Returns the reply.
    async fn cancel_job(
        &self,
        job: &Arc<StdMutex<Job>>,
        job_id: &str,
        unlock_budget: Duration,
    ) -> String {
        let _cancelling = match Cancelling::claim(&self.cancelling, job) {
            Ok(cancelling) => cancelling,
            Err(JobState::Running) => {
                return format!("job {job_id} is already being cancelled");
            }
            // Truthful no-op: nothing was cancelled.
            Err(state) => return format!("job {job_id} already {state}; nothing to cancel"),
        };
        let stopped = self.stop_job(job).await;
        panic_guard::trip_task(STOP_TASK);
        let mut unlocked = AbortUnlock::default();
        if stopped.forced {
            unlocked = self
                .unlock_unless_shut_down(&stopped.unlock, &stopped.cancel, unlock_budget)
                .await;
        }
        // The worker writes no record for a claimed job, so this is the job's
        // one terminal record.
        self.audit_terminal(
            &stopped.command,
            job_id,
            stopped.state,
            stopped.outcome(crate::audit::AuditOutcome::Error),
            &stopped.ran,
            None,
            stopped.started,
            stopped.finished,
            stopped.queued_ms,
            stopped.refused,
        )
        .await;
        if stopped.forced {
            return format!("cancelled job {job_id} ({})", forced_abort_note(&unlocked));
        }
        match stopped.state {
            JobState::Done => {
                format!("job {job_id} ended done, not cancelled; job_result has its output")
            }
            JobState::Failed => {
                format!("job {job_id} ended failed, not cancelled; job_result has its error")
            }
            JobState::Running | JobState::Cancelled => format!("cancelled job {job_id}"),
        }
    }

    /// Stops a job the caller [claimed](Job::claim): gives it
    /// [`CANCEL_GRACE`] (the shutdown's own grace once that began) to stop at a
    /// checkpoint or finish, then settles it as [`JobState::Cancelled`], aborts
    /// and awaits its worker. Releases nothing on the hosts. Must not be
    /// dropped: only the claimer can abort the job.
    async fn stop_job(&self, job: &StdMutex<Job>) -> Stopped {
        // Settles a job its worker did not; whether it had to.
        let settle_cancelled = || {
            let mut j = lock_unpoisoned(job);
            let unsettled = j.state == JobState::Running;
            if unsettled {
                j.settle(JobState::Cancelled);
            }
            unsettled
        };
        let handle = lock_unpoisoned(job).handle.take();
        let shutdown_grace = async {
            self.shutdown.cancelled().await;
            tokio::time::sleep(self.cancel_grace()).await;
        };
        let mut forced = false;
        if let Some(mut handle) = handle
            && tokio::select! {
                biased;
                _ = &mut handle => false,
                () = tokio::time::sleep(CANCEL_GRACE) => true,
                () = shutdown_grace => true,
            }
        {
            // Settled first: a call dropped at the await leaves no aborted job `running`.
            forced = settle_cancelled();
            handle.abort();
            // Awaited so cancellation has fully unwound before returning (a
            // `JoinError::Cancelled` is expected) — and so the worker's
            // `CommandLock` is released before a release takes those holds.
            let _ = handle.await;
        }
        settle_cancelled();
        // An aborted worker never reaches its own eviction.
        self.evict_completed();
        let j = lock_unpoisoned(job);
        Stopped {
            state: j.state,
            panicked: j.panicked,
            refused: j.refused,
            command: j.command.clone(),
            ran: ran_scope(&j.dispatched),
            unlock: unlock_scope(&j.dispatched, &j.scope),
            cancel: j.cancel.clone(),
            started: j.started,
            finished: j.finished.expect("settled above"),
            // Read once the worker is gone, so a wait it was still in counts.
            queued_ms: j.queued.load(Ordering::Relaxed),
            forced,
        }
    }

    /// [`unlock_after_abort`](Self::unlock_after_abort), given up the moment a
    /// shutdown begins: its teardown needs the holds this pass has, and
    /// releases every lock and claim itself.
    async fn unlock_unless_shut_down(
        &self,
        scope: &CallScope,
        dispatch: &CancellationToken,
        budget: Duration,
    ) -> AbortUnlock {
        tokio::select! {
            biased;
            () = self.shutdown.cancelled() => AbortUnlock::default(),
            unlocked = self.unlock_after_abort(scope, dispatch, budget) => unlocked,
        }
    }

    /// Releases the operation lock a force-aborted dispatch left behind, on
    /// the groups its `scope` could have locked: each of its
    /// [`Templates`](CallScope::Templates); for
    /// [`NothingLoaded`](CallScope::NothingLoaded) the null sentinel alone (the
    /// dispatch held the exclusive gate over an empty registry, so a template
    /// loaded since is another dispatch's); for [`None`](CallScope::None) every
    /// loaded template plus the sentinel, the conservative answer. The sentinel
    /// joins only when it holds hosts. The whole pass is bounded by `budget`,
    /// **including the preamble**: a template not reached in time is reported
    /// unknown rather than waited out. The sentinel is capped at one group's
    /// equal share of what the preamble left, so neither side starves the other.
    /// Per template it only releases the group's own held locks — no
    /// disconnect, no pool release — and then writes, best-effort, the history
    /// row the aborted `update` still owes. `dispatch` is the token the aborted
    /// dispatch ran under: a row that another one owes is not written, as it would
    /// be dated later than its patch.
    async fn unlock_after_abort(
        &self,
        scope: &CallScope,
        dispatch: &CancellationToken,
        budget: Duration,
    ) -> AbortUnlock {
        self.release_own_locks(scope, dispatch, budget, Holds::Retake)
            .await
    }

    /// The forced-abort release for a dispatch that panicked, run under the
    /// panicked call's own holds so a queued successor cannot lock first.
    ///
    /// Only an exclusive hold covers the unscoped fallback; a scoped one covers
    /// its own template, and a session-level one no template at all.
    async fn release_after_panic(
        &self,
        scope: &CallScope,
        dispatch: &CancellationToken,
        exclusive: bool,
    ) -> AbortUnlock {
        if !exclusive && !matches!(scope, CallScope::Templates(_)) {
            return AbortUnlock::default();
        }
        self.release_own_locks(scope, dispatch, ABORT_UNLOCK_BUDGET, Holds::Held)
            .await
    }

    /// [`unlock_after_abort`](Self::unlock_after_abort)'s pass, taking each
    /// template's holds itself or running under the caller's.
    async fn release_own_locks(
        &self,
        scope: &CallScope,
        dispatch: &CancellationToken,
        budget: Duration,
        holds: Holds,
    ) -> AbortUnlock {
        let mut summary = AbortUnlock::default();
        // Armed before the first await: the preamble takes the session mutex,
        // which an exclusive dispatch holds for minutes, so it must be inside
        // the budget.
        let deadline = Instant::now() + budget;

        // Preamble, deliberately **gate-free and unconditional**: drop the active
        // guard an aborted *exclusive* dispatch left on the canonical session,
        // then resolve the fallback scope. Load-bearing: that guard blocks
        // `Session::activate`'s `try_lock_owned`, so every later scoped dispatch
        // on the template would be refused as `template busy`, and a busy gate
        // (one pending `load_template` blocks shared acquisition) could burn the
        // budget before a per-template drop ran.
        //
        // Gate-free is safe, as `close_with_timeout` also relies: every writer of
        // the canonical active guard runs under the exclusive gate or holds the
        // session mutex for the whole write, so taking the mutex makes the drop
        // atomic against them.
        let preamble = async {
            let mut session = self.session.lock().await;
            session.release_active_guard();
            if holds == Holds::Held {
                // A panicked exclusive dispatch never restored what it installed.
                session.set_cancel_token(CancellationToken::new());
                session.display = capture::discard_display();
            }
            let session_user = session.config.session_user.clone();
            match scope {
                // An explicit RRID scope names templates in the registry; the
                // null sentinel is not one of them, so it stays out (a scoped
                // dispatch could not have locked a sentinel host).
                CallScope::Templates(rrids) => (rrids.clone(), false, session_user),
                CallScope::NothingLoaded => {
                    (Vec::new(), session.null_group_has_hosts(), session_user)
                }
                // The call claimed no template and touched no host.
                CallScope::Unloaded(_) => (Vec::new(), false, session_user),
                // The registry alone is not the set of connected hosts: a host
                // attached with nothing loaded lives on the null sentinel, whose
                // RRID is empty and so is never returned by `rrids()`.
                // Include it when it actually holds hosts, alongside the
                // registry's RRIDs.
                CallScope::None => (
                    session.templates.rrids(),
                    session.null_group_has_hosts(),
                    session_user,
                ),
            }
        };
        let Ok((targets, with_null, session_user)) = tokio::time::timeout(budget, preamble).await
        else {
            // Nothing is stranded by giving up here: the mutex being held that
            // long means a *live* dispatch owns it, and a live dispatch releases
            // its own active guard on the way out. The lingering-guard case (an
            // aborted exclusive job) leaves the mutex free, so this branch
            // cannot be that case.
            tracing::warn!(?budget, "post-abort unlock: session busy, release skipped");
            summary.stalled = true;
            return summary;
        };
        summary.session_user = session_user;

        // The sentinel goes first, *capped* at one group's equal share of what
        // the preamble left; the templates then get everything unspent, the
        // cap's remainder included. Deducting the share from the templates
        // instead charges it even when the sentinel has no lock to release —
        // `with_null` counts hosts attached with nothing loaded, not locks held.
        // Unlocks its own held locks only (`unlock_held`); a dispatch that
        // reached it was force-aborted, so leaving its `/var/lock/mtui.lock`
        // held would otherwise survive until the session ends (teardown) —
        // which under a long-lived MCP server may be never.
        // Owned here, so a release that is cut off leaves what it got done.
        let null_outcomes = StdMutex::new(HeldOutcomes::new());
        if with_null {
            let groups = u32::try_from(targets.len().saturating_add(1)).unwrap_or(u32::MAX);
            let share = deadline.saturating_duration_since(Instant::now()) / groups;
            let null_unlock = async {
                let mut session = self.session.lock().await;
                session.unlock_null_group_held(&null_outcomes).await;
            };
            if tokio::time::timeout(share, null_unlock).await.is_err() {
                tracing::warn!(?budget, "post-abort unlock of the null group timed out");
                // The sentinel has no RRID, so it does not belong in
                // `unknown` (whose remedy points at `list_locks -T <rrid>`);
                // it gets its own clause with the bare-tool remedy.
                summary.null_group_unknown = true;
            }
        }

        for rrid in targets {
            let left = deadline.saturating_duration_since(Instant::now());
            let release = TemplateRelease::default();
            let unlock = async {
                match holds {
                    Holds::Retake => self.unlock_template(&rrid, dispatch, &release).await,
                    Holds::Held => self.unlock_template_held(&rrid, dispatch, &release).await,
                }
            };
            let timed_out = tokio::time::timeout(left, unlock).await.is_err();
            let outcomes = std::mem::take(&mut *lock_unpoisoned(&release.outcomes));
            // A kept reservation is the testing lock, on the host after all.
            lock_unpoisoned(&release.unconfirmed).retain(|(host, _)| {
                !matches!(outcomes.get(host), Some(Some(LockOutcome::Skipped(_))))
            });
            let open = summary.absorb(outcomes);
            summary
                .unattached
                .append(&mut lock_unpoisoned(&release.unattached));
            summary
                .unconfirmed
                .append(&mut lock_unpoisoned(&release.unconfirmed));
            // Otherwise only history rows were cut off.
            let in_doubt = !open.is_empty() || !release.began.load(Ordering::Relaxed);
            if timed_out && in_doubt {
                tracing::warn!(rrid = %rrid, ?open, ?budget, "post-abort unlock timed out");
                summary.unknown.push((rrid, open));
            }
        }

        // After the loop: `unlocked` is insertion-ordered, templates first.
        let null_outcomes = std::mem::take(&mut *lock_unpoisoned(&null_outcomes));
        summary.null_hosts_unknown = summary.absorb(null_outcomes);
        // Two templates can have left the same host.
        summary.unattached.sort();
        summary.unattached.dedup();
        summary
    }

    /// Releases one template's own held operation locks and writes the history
    /// rows `dispatch` still owes there, taking the same holds a dispatch on it
    /// would.
    ///
    /// The gate-shared + per-RRID hold is what makes locking the report entry
    /// safe: [`Session::activate`] claims an entry with a *non-blocking*
    /// `try_lock_owned`, so a dispatch racing an entry lock this pass holds is
    /// refused outright (`template busy`). Taking the same holds is what keeps
    /// that from reaching an operator who did nothing wrong — it is no longer a
    /// silent wrong answer, but it is still a failed command.
    ///
    /// They shut out a same-RRID dispatch and any exclusive one, which is all
    /// this pass needs, but they are not a crate-wide guarantee:
    /// `close_with_timeout` locks entries gate-free.
    async fn unlock_template(
        &self,
        rrid: &str,
        dispatch: &CancellationToken,
        release: &TemplateRelease,
    ) {
        // The holds `command_lock` takes, in its order, and only one rrid lock
        // at a time, so this cannot deadlock against a concurrent dispatch.
        let _holds = Caller::current_or("job_cancel")
            .scope(self.release_lock(rrid))
            .await;
        self.unlock_template_held(rrid, dispatch, release).await;
    }

    /// [`unlock_template`](Self::unlock_template) under holds the caller
    /// already took.
    async fn unlock_template_held(
        &self,
        rrid: &str,
        dispatch: &CancellationToken,
        release: &TemplateRelease,
    ) {
        // The preamble already dropped any guard the aborted dispatch left.
        let entry = self.session.lock().await.templates.handle(rrid);
        // Unloaded since the job was minted: nothing of ours to release.
        let Some(entry) = entry else {
            return;
        };
        // The scoped path's inner dispatch task is aborted asynchronously, so it
        // may still hold this entry briefly; the caller's budget bounds the wait.
        let mut report = entry.lock().await;
        *lock_unpoisoned(&release.unattached) = report.base().unattached.names();
        let targets = &mut report.base_mut().targets;
        for target in targets.targets_mut() {
            if let Some(why) = target.missing_lock() {
                let entry = (target.hostname().to_owned(), why.to_owned());
                lock_unpoisoned(&release.unconfirmed).push(entry);
            }
            // Before the await, which a timeout can end; and told once, as a
            // later aborted call did not attach it.
            target.set_missing_lock(None);
        }
        // Before the release, which redials a link that is down.
        let rows = targets.take_unwritten_rows(dispatch);
        release.began.store(true, Ordering::Relaxed);
        targets
            .unlock_held_with_rows(&release.outcomes, &rows, ABORT_HISTORY_LIMIT)
            .await;
    }

    /// Look up a job record by id, or the refusal naming why it is not here:
    /// another instance's, evicted, or `"no such job"`.
    fn job(&self, job_id: &str) -> Result<Arc<StdMutex<Job>>, McpCommandError> {
        let jobs = lock_unpoisoned(&self.jobs);
        jobs.get(job_id).cloned().ok_or_else(|| McpCommandError {
            stdout: String::new(),
            stderr: crate::instance_ids::unknown_job(
                job_id,
                &self.instance,
                lock_unpoisoned(&self.evicted).iter().any(|id| id == job_id),
                self.max_completed_jobs,
            ),
            exit_code: 1,
            cancelled: false,
        })
    }

    /// The process instance this session's job ids and handle carry.
    pub(crate) fn instance(&self) -> &Instance {
        &self.instance
    }
}

/// What the panic tests call the stop of a job, once its worker is gone.
pub(crate) const STOP_TASK: &str = "job stop";

/// How long a shutdown waits to read an interrupted job's hosts.
const SHUTDOWN_HOSTS_WAIT: Duration = Duration::from_millis(250);

/// What one [`McpSession::teardown`] pass did.
struct Teardown {
    /// Every unit was released and disconnected inside the budget.
    complete: bool,
    /// The session stayed busy past the budget, so nothing was torn down.
    busy: bool,
    /// One line per leftover, discarded edit, unit never locked and host
    /// still disconnecting.
    lines: Vec<String>,
}

/// What [`McpSession::shutdown`] did to one session.
#[derive(Debug, Default)]
pub(crate) struct ShutdownReport {
    lines: Vec<String>,
    complete: bool,
}

impl ShutdownReport {
    /// Logs `line` at WARN and keeps it.
    fn push(&mut self, line: String) {
        tracing::warn!("{line}");
        self.lines.push(line);
    }

    /// Every line the shutdown logged, in order.
    #[cfg(test)]
    pub(crate) fn lines(&self) -> &[String] {
        &self.lines
    }

    /// Every unit was released and disconnected inside the budget.
    pub(crate) fn complete(&self) -> bool {
        self.complete
    }
}

/// How a teardown line names a unit.
fn unit_name(rrid: &str) -> String {
    if rrid.is_empty() {
        "hosts attached with no template".to_owned()
    } else {
        one_line(rrid, None)
    }
}

/// The line for a template whose uncommitted document edits a teardown
/// leaves: where the saved copy is, or that they are lost.
fn dirty_document_line(prefix: &str, rrid: &str, saved: Option<&std::path::Path>) -> String {
    match saved {
        Some(path) => format!(
            "{prefix}: uncommitted document edits for {} left in {} (load_template \
             --restore-uncommitted restores them)",
            unit_name(rrid),
            path.display()
        ),
        None => format!(
            "{prefix}: uncommitted document edits for {} were never saved to disk and are lost",
            unit_name(rrid)
        ),
    }
}

/// Tears down one unit within `left`: its pool claims on half of what is left
/// once it holds the unit, then a plain disconnect on the rest. Returns
/// whether it finished, and its lines.
async fn teardown_unit(
    rrid: &str,
    entry: &ReportEntry,
    left: Duration,
    secs: u64,
    prefix: &str,
    lease_age: Option<u64>,
) -> (bool, Vec<String>) {
    let deadline = tokio::time::Instant::now() + left;
    let Ok(mut report) = tokio::time::timeout(left, entry.lock()).await else {
        let reaped = match lease_age {
            Some(age) => format!(
                "a later session of this user reaps them once their lease expires \
                 ([lock] lease_age, {age}s), unleased ones after [lock] pool_stale_age / \
                 stale_age"
            ),
            None => "reaped after [lock] pool_stale_age / stale_age".to_owned(),
        };
        return (
            false,
            vec![format!(
                "{prefix}: {}: still held by a running call after {secs}s; pool claims and \
                 operation locks not released ({reaped}, or run `unlock -t <host> -p -f` and \
                 `unlock -t <host> -f` for each of its hosts once it is attached with no update \
                 loaded)",
                unit_name(rrid)
            )],
        );
    };
    let mut lines = Vec::new();
    if report.base().document_dirty {
        let saved = report.base().saved_uncommitted().await;
        lines.push(dirty_document_line(prefix, rrid, saved.as_deref()));
    }
    // Half of what the lock wait left, so a hung release still leaves the
    // close a share.
    let budget = deadline.saturating_duration_since(tokio::time::Instant::now()) / 2;
    let mut done = report.release_pool_claims(budget).await.is_empty();
    // Snapshotted before the close so a straggling group can still be named.
    let hosts = report.base().targets.names();
    // Plain disconnect: no reboot/poweroff on an eviction, unlike the REPL
    // `quit` bootarg, and per-host outcomes are irrelevant.
    let close = report.base_mut().targets.close(None);
    if tokio::time::timeout_at(deadline, close).await.is_err() {
        for host in &hosts {
            lines.push(format!(
                "{prefix}: still disconnecting from {} after {secs} seconds",
                one_line(host, None)
            ));
        }
        done = false;
    }
    for line in leftover_notices(&report.base().leftovers()) {
        let line = line.strip_prefix("warning: ").unwrap_or(&line);
        lines.push(format!("{prefix}: {line}"));
    }
    // Named above; kept, a host that never lets go would hold the session's slot.
    report.base().unattached.clear();
    (done, lines)
}

/// `mutex`'s guard: taken at once when `now`, else waited for until
/// `deadline`; `None` when it stayed busy.
async fn lock_within<T>(
    mutex: &Mutex<T>,
    now: bool,
    deadline: tokio::time::Instant,
) -> Option<tokio::sync::MutexGuard<'_, T>> {
    if now {
        mutex.try_lock().ok()
    } else {
        tokio::time::timeout_at(deadline, mutex.lock()).await.ok()
    }
}

/// The refusal of a call, job or dispatch once the server's shutdown began.
fn shutting_down() -> McpCommandError {
    McpCommandError {
        stdout: String::new(),
        stderr: "server shutting down".to_owned(),
        exit_code: 1,
        cancelled: true,
    }
}

/// A `session busy` refusal with `text`.
fn session_busy(text: String) -> McpCommandError {
    McpCommandError {
        stdout: String::new(),
        stderr: text,
        exit_code: 1,
        cancelled: false,
    }
}

/// Whether `argv` may only make its loaded target active again
/// ([`Command::reactivates_loaded`]).
fn reactivates_loaded(command: &dyn Command, argv: &[String]) -> bool {
    command_parser(command)
        .try_get_matches_from(argv)
        .is_ok_and(|matches| command.reactivates_loaded(&matches))
}

/// Whether `argv` leaves `command` to pick one of the loaded templates itself.
fn picks_its_template(command: &dyn Command, argv: &[String]) -> bool {
    let Ok(matches) = command_parser(command).try_get_matches_from(argv) else {
        return false;
    };
    addresses_template(command)
        && matches
            .try_get_one::<String>("template")
            .ok()
            .flatten()
            .is_none()
        && resolved_scope(command, &matches, false).ok() == Some(mtui_core::Scope::Explicit)
}

/// The template `argv` loads ([`Command::loaded_target`]), if it parses.
fn loaded_target(command: &dyn Command, argv: &[String]) -> Option<String> {
    let matches = command_parser(command).try_get_matches_from(argv).ok()?;
    command.loaded_target(&matches)
}

/// A display writing into `buf`.
fn display_into(buf: &SharedBuf) -> CommandPromptDisplay {
    CommandPromptDisplay::with_sink(Box::new(buf.clone()), ColorMode::Never)
}

/// The RRID an exclusive `name`/`argv` call names, for the lock view: its
/// `rrid`/`template` argument, or `load_template`'s `-a`/`-k`.
fn exclusive_target(registry: &Registry, name: &str, argv: &[String]) -> Option<String> {
    let command = registry.get(name)?;
    let matches = command_parser(command.as_ref())
        .try_get_matches_from(argv)
        .ok()?;
    ["rrid", "template", "auto", "kernel"]
        .iter()
        .find_map(|id| matches.try_get_one::<String>(id).ok().flatten())
        .map(|raw| canonical_template_name(raw))
}

/// The closed-vocabulary reason for a refused OTLP enqueue: never the
/// endpoint, headers, or URL.
fn enqueue_reason(reason: crate::otel::EnqueueError) -> &'static str {
    match reason {
        crate::otel::EnqueueError::Full => "otlp queue full",
        crate::otel::EnqueueError::Unhealthy => "otlp unhealthy",
        crate::otel::EnqueueError::Closed => "otlp closed",
    }
}

/// Warn that one record did not reach the exporter.
///
/// The only report an unexported record gets: the call itself still answers.
/// Recovery from a probe-latched exporter does not hang on this line — the
/// refused enqueue already merged its `seq` into the rejected gap, which the
/// flush absorbs and re-POSTs as a gap-only batch every tick. `mtui_mcp::session`
/// is outside `DIAG_EXCLUDED_PREFIXES`, so the line rides the diagnostics queue
/// as a second driver.
fn warn_export_lost(seq: u64, reason: &'static str) {
    tracing::warn!(seq, reason, "audit otlp: record not exported");
}

#[cfg(test)]
impl McpSession {
    /// A session whose job ids carry `instance`: a stand-in for another process.
    pub(crate) fn with_instance(config: Config, instance: Instance) -> Arc<Self> {
        let mut session = Self::new(config);
        Arc::get_mut(&mut session)
            .expect("a fresh session")
            .instance = instance;
        session
    }

    /// Awaits the installed fork hook, if any.
    async fn run_fork_hook(&self) {
        let hook = self.fork_hook.lock().expect("fork hook poisoned").clone();
        if let Some(hook) = hook {
            hook().await;
        }
    }

    /// Awaits the installed plan hook, if any.
    async fn run_plan_hook(&self) {
        let hook = self.plan_hook.lock().expect("plan hook poisoned").clone();
        if let Some(hook) = hook {
            hook().await;
        }
    }

    /// The holds `name`/`argv` takes, without a fork.
    async fn command_lock(
        &self,
        registry: &Registry,
        name: &str,
        argv: &[String],
    ) -> Result<CommandLock, McpCommandError> {
        Ok(self
            .command_lock_forking(registry, name, argv, None, false)
            .await?
            .0)
    }

    /// The gate in shared mode with no lock-view entry, for probes.
    pub(crate) async fn raw_gate_shared(&self) -> OwnedRwLockReadGuard<()> {
        Arc::clone(&self.gate).read_owned().await
    }

    /// The gate in exclusive mode with no bound and no lock-view entry.
    pub(crate) async fn raw_gate_exclusive(&self) -> OwnedRwLockWriteGuard<()> {
        Arc::clone(&self.gate).write_owned().await
    }

    /// Waits until an exclusive request is filed on the lock board, still
    /// waiting for the gate.
    pub(crate) async fn await_exclusive_waiter(&self) {
        for _ in 0..400 {
            let waiting = self.lock_view().as_array().is_some_and(|rows| {
                rows.iter()
                    .any(|r| r["gate"] == "exclusive" && r["state"] == "waiting_gate")
            });
            if waiting {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("no exclusive request ever waited on the registry gate");
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use mtui_core::register_all;
    use mtui_hosts::{MockConnection, MockSftpOp, TARGET_LOCK_PATH};

    use super::*;
    use crate::testkit::{PANIC_MARKER, Probe, registry_with, test_config};

    fn session(config: Config) -> Arc<McpSession> {
        McpSession::new(config)
    }

    /// A template's queue time becomes its `session_busy` wait in seconds,
    /// and an unqueued one names no wait. Kills: the milliseconds not divided,
    /// and a zero wait reported.
    #[test]
    fn measured_waits_are_the_queue_time_in_seconds() {
        use crate::call_log::CallEntry;
        use mtui_types::report_document::statistics::{Name, Seconds};
        let session = McpSession::new(Config::default());
        let entry = CallEntry {
            tool: "run".to_owned(),
            started_ms: 0,
            duration_ms: 10,
            queued_ms: 2500,
            result_bytes: Some(1),
            refused: false,
            outcome: "ok",
            job_id: None,
            terminal: false,
        };
        lock_unpoisoned(&session.call_log).record(
            &["SUSE:Maintenance:1:1".to_owned()],
            entry,
            false,
        );

        assert_eq!(
            session.measured_waits("SUSE:Maintenance:1:1"),
            [(Name("session_busy".to_owned()), Seconds(2.5))].into()
        );
        assert!(session.measured_waits("SUSE:Maintenance:2:2").is_empty());
    }

    /// A `commit` sends the waits logged up to its dispatch, not those of the
    /// last statistics call, on one template (scoped) and on several
    /// (exclusive). Kills: either refresh before `commit` dropped.
    #[tokio::test]
    async fn commit_sends_the_waits_logged_before_it() {
        use crate::call_log::CallEntry;
        use mtui_testreport::{ObsReport, TestReport};
        use mtui_types::RequestReviewID;
        use mtui_types::report_document::statistics::{Name, Seconds};
        let (a, b) = ("SUSE:Maintenance:1:1", "SUSE:Maintenance:2:2");
        let sess = McpSession::new(Config::default());
        {
            let mut guard = sess.session().lock().await;
            for rrid in [a, b] {
                let mut report = ObsReport::new(guard.config.clone());
                let base = report.base_mut();
                base.rrid = Some(RequestReviewID::parse(rrid).unwrap());
                base.statistics_waits = [(Name("stale".to_owned()), Seconds(9.0))].into();
                guard.templates.add(Box::new(report));
            }
            guard.templates.set_active(a);
        }
        for (rrid, queued_ms) in [(a, 2500), (b, 1000)] {
            let entry = CallEntry {
                tool: "run".to_owned(),
                started_ms: 0,
                duration_ms: 10,
                queued_ms,
                result_bytes: Some(1),
                refused: false,
                outcome: "ok",
                job_id: None,
                terminal: false,
            };
            lock_unpoisoned(&sess.call_log).record(&[rrid.to_owned()], entry, false);
        }
        let waits = async |rrid: &str| {
            let guard = sess.session().lock().await;
            guard
                .with_report(rrid, |r| r.base().statistics_waits.clone())
                .unwrap()
        };
        let busy = |s: f64| [(Name("session_busy".to_owned()), Seconds(s))].into();
        let registry = register_all();

        // No document, so each commit refuses after its dispatch began.
        let one = ["-T".to_owned(), a.to_owned()];
        assert!(sess.run_command(&registry, "commit", &one).await.is_err());
        assert_eq!(waits(a).await, busy(2.5));
        assert_eq!(
            waits(b).await,
            [(Name("stale".to_owned()), Seconds(9.0))].into()
        );

        let all = ["--all-templates".to_owned()];
        assert!(sess.run_command(&registry, "commit", &all).await.is_err());
        assert_eq!(waits(b).await, busy(1.0));
    }

    const RRID_A: &str = "SUSE:Maintenance:1:1";
    const RRID_B: &str = "SUSE:Maintenance:2:2";

    /// `true` when `fut` completes within a short window.
    async fn completes<T>(fut: impl Future<Output = T>) -> bool {
        tokio::time::timeout(Duration::from_millis(50), fut)
            .await
            .is_ok()
    }

    /// Shared holds on different templates coexist.
    #[tokio::test]
    async fn gate_shared_holders_coexist() {
        let sess = session(Config::default());
        let _a = sess.scoped_lock(Some(RRID_A)).await;
        assert!(completes(sess.scoped_lock(Some(RRID_B))).await);
    }

    /// An exclusive hold keeps a shared one out until it is released.
    #[tokio::test]
    async fn gate_exclusive_excludes_shared() {
        let sess = session(Config::default());
        let excl = sess.exclusive_lock().await.expect("exclusive hold");
        assert!(!completes(sess.scoped_lock(Some(RRID_A))).await);
        drop(excl);
        assert!(completes(sess.scoped_lock(Some(RRID_A))).await);
    }

    /// A shared call arriving after a waiting exclusive one queues behind it:
    /// the exclusive call takes the gate once the running holder drains, and
    /// the later call only after it. Kills: no yield before the shared gate.
    #[tokio::test(start_paused = true)]
    async fn a_shared_call_after_a_waiting_exclusive_one_does_not_overtake_it() {
        let sess = session(Config::default());
        let held = sess.scoped_lock(Some(RRID_A)).await;
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let writer = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move {
                let _excl = sess.exclusive_lock().await.expect("exclusive hold");
                let _ = released.await;
                tokio::time::Instant::now()
            }
        });
        sess.await_exclusive_waiter().await;
        let later = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move {
                let _b = sess.scoped_lock(Some(RRID_B)).await;
                tokio::time::Instant::now()
            }
        });
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(!later.is_finished(), "the later call overtook the writer");

        drop(held);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!later.is_finished(), "the later call ran beside the writer");
        let freed = tokio::time::Instant::now();
        release.send(()).expect("the writer holds the gate");
        let writer_done = writer.await.expect("writer ran");
        assert_eq!(writer_done, freed);
        assert_eq!(later.await.expect("later ran"), freed);
    }

    /// A shared call filed before the exclusive one started waiting is not
    /// held back by it. Kills: yielding to every waiting exclusive request,
    /// not only those filed first.
    #[tokio::test(start_paused = true)]
    async fn a_call_filed_before_a_waiting_exclusive_one_is_not_held_back() {
        let sess = session(test_config());
        seed_one_template(&sess, RRID_B).await;
        let held = sess.scoped_lock(Some(RRID_A)).await;
        let b_lock = sess.lock_for(RRID_B).lock_owned().await;
        let earlier = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move {
                let _b = sess.scoped_lock(Some(RRID_B)).await;
            }
        });
        tokio::task::yield_now().await;
        let writer = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move { sess.exclusive_lock().await.map(drop) }
        });
        sess.await_exclusive_waiter().await;
        drop(b_lock);
        tokio::time::timeout(Duration::from_secs(1), earlier)
            .await
            .expect("the earlier call waited for the exclusive one")
            .expect("earlier ran");
        drop(held);
        writer.await.expect("writer ran").expect("exclusive hold");
    }

    /// The bound: a shared call queued behind an exclusive one that is refused
    /// runs the moment the refusal lands, not when its own wait runs out.
    /// Kills: a refusal (ticket drop) that wakes no queued call.
    #[tokio::test(start_paused = true)]
    async fn a_shared_call_behind_a_refused_exclusive_one_runs_at_the_refusal() {
        let sess = session(Config::default());
        let _held = sess.scoped_lock(Some(RRID_A)).await;
        let start = tokio::time::Instant::now();
        let writer = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move { sess.exclusive_lock().await.map(drop) }
        });
        sess.await_exclusive_waiter().await;
        tokio::time::sleep(Duration::from_secs(10)).await;
        let later = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move {
                let _b = sess.scoped_lock(Some(RRID_B)).await;
                tokio::time::Instant::now()
            }
        });
        let refused = writer.await.expect("writer ran").expect_err("refused");
        assert!(
            refused.stderr.starts_with("session busy"),
            "{}",
            refused.stderr
        );
        assert_eq!(later.await.expect("later ran") - start, GATE_EXCLUSIVE_WAIT);
    }

    /// A request filed as a waiting exclusive one that never takes the gate
    /// nor leaves holds a later shared call back for at most
    /// `GATE_EXCLUSIVE_WAIT`. Kills: an unbounded yield.
    #[tokio::test(start_paused = true)]
    async fn a_stale_exclusive_waiter_holds_a_shared_call_back_at_most_the_budget() {
        let sess = session(Config::default());
        let _stale = sess
            .locks
            .open(Caller::tool("unload"), None, GateMode::Exclusive);
        let start = tokio::time::Instant::now();
        let got =
            tokio::time::timeout(GATE_EXCLUSIVE_WAIT * 2, sess.scoped_lock(Some(RRID_B))).await;
        assert!(got.is_ok(), "the shared call never ran");
        assert_eq!(start.elapsed(), GATE_EXCLUSIVE_WAIT);
    }

    /// The exclusive poll backs off from 50 ms to 500 ms: polls fall at
    /// 0, 0.05, 0.15, 0.35, 0.75, 1.25 s and every 0.5 s after, so a gate
    /// freed at 10.12 s is taken at the 10.25 s poll.
    #[tokio::test(start_paused = true)]
    async fn an_exclusive_call_takes_a_freed_gate_at_its_next_backed_off_poll() {
        let sess = session(Config::default());
        let held = sess.scoped_lock(Some(RRID_A)).await;
        let start = tokio::time::Instant::now();
        let writer = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move {
                let _excl = sess.exclusive_lock().await.expect("exclusive hold");
                tokio::time::Instant::now()
            }
        });
        tokio::time::sleep_until(start + Duration::from_millis(10_120)).await;
        drop(held);
        let got = writer.await.expect("writer ran");
        assert_eq!(got - start, Duration::from_millis(10_250));
    }

    /// With the gate never freed, the refusal comes at the budget exactly:
    /// the last pause is cut to the deadline, not slept in full.
    #[tokio::test(start_paused = true)]
    async fn an_exclusive_call_is_refused_at_its_budget_exactly() {
        let sess = session(Config::default());
        let _held = sess.scoped_lock(Some(RRID_A)).await;
        let start = tokio::time::Instant::now();
        let Err(refused) = sess.exclusive_lock().await else {
            panic!("the gate was never freed");
        };
        assert_eq!(start.elapsed(), Duration::from_secs(60));
        assert!(
            refused
                .stderr
                .starts_with("session busy: no exclusive hold on the session within 60s"),
            "{}",
            refused.stderr
        );
    }

    /// A cancelled waiting writer releases the calls queued behind it at once.
    /// Kills: a dropped ticket that wakes no queued call.
    #[tokio::test(start_paused = true)]
    async fn gate_cancelled_writer_does_not_block_readers() {
        let sess = session(Config::default());
        let held = sess.scoped_lock(Some(RRID_A)).await;

        let writer = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move {
                let _excl = sess.exclusive_lock().await.expect("exclusive hold");
            }
        });
        sess.await_exclusive_waiter().await;
        let later = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move {
                let _b = sess.scoped_lock(Some(RRID_B)).await;
                tokio::time::Instant::now()
            }
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!later.is_finished(), "the later call overtook the writer");
        let cancelled = tokio::time::Instant::now();
        writer.abort();
        let _ = writer.await;

        assert_eq!(later.await.expect("later ran"), cancelled);
        drop(held);
        assert!(completes(sess.exclusive_lock()).await);
    }

    /// The convoy: a long holder of A, a second call queued on A and a waiting
    /// exclusive call delay calls on other templates and session-level reads
    /// only until the exclusive call is refused once its budget runs out.
    #[tokio::test(start_paused = true)]
    async fn a_waiting_exclusive_behind_a_busy_template_stalls_unrelated_calls_only_until_refused()
    {
        const RRID_C: &str = "SUSE:Maintenance:3:3";
        let sess = session(test_config());
        for rrid in [RRID_A, RRID_B, RRID_C] {
            seed_one_template(&sess, rrid).await;
        }
        let registry = Arc::new(register_all());
        let holder = sess.scoped_lock(Some(RRID_A)).await;
        let same_template = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move {
                let _a = sess.scoped_lock(Some(RRID_A)).await;
            }
        });
        tokio::task::yield_now().await;
        let start = tokio::time::Instant::now();
        let unload = tokio::spawn({
            let sess = Arc::clone(&sess);
            let registry = Arc::clone(&registry);
            async move {
                sess.run_command(&registry, "unload", &[RRID_B.to_owned()])
                    .await
            }
        });
        sess.await_exclusive_waiter().await;

        let unrelated = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move {
                let _c = sess.scoped_lock(Some(RRID_C)).await;
                tokio::time::Instant::now()
            }
        });
        let session_level = tokio::spawn({
            let sess = Arc::clone(&sess);
            let registry = Arc::clone(&registry);
            async move {
                sess.run_command(&registry, "list_templates", &[])
                    .await
                    .expect("list_templates");
                tokio::time::Instant::now()
            }
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!unrelated.is_finished() && !session_level.is_finished());
        let refused = unload.await.expect("unload task").expect_err("refused");
        for queued in [unrelated, session_level] {
            assert_eq!(queued.await.expect("ran") - start, GATE_EXCLUSIVE_WAIT);
        }
        assert!(
            refused
                .stderr
                .starts_with("session busy: no exclusive hold on the session within 60s"),
            "{}",
            refused.stderr
        );
        assert!(!same_template.is_finished(), "A is still held");
        drop(holder);
        same_template
            .await
            .expect("the call on A ran once A was free");
    }

    /// `waiting_exclusive` lists an exclusive request while it waits for the
    /// gate and drops it once it is refused, admitted or cancelled. Kills: the
    /// RRID or wait left out or mis-timed, and a holder still listed.
    #[tokio::test(start_paused = true)]
    async fn waiting_exclusive_lists_a_waiter_until_refused_admitted_or_cancelled() {
        let sess = session(test_config());
        seed_one_template(&sess, RRID_B).await;
        let registry = Arc::new(register_all());
        let held = sess.scoped_lock(Some(RRID_A)).await;
        assert_eq!(sess.waiting_exclusive_view(), serde_json::json!([]));

        let unload = tokio::spawn({
            let sess = Arc::clone(&sess);
            let registry = Arc::clone(&registry);
            async move {
                sess.run_command(&registry, "unload", &[RRID_B.to_owned()])
                    .await
            }
        });
        sess.await_exclusive_waiter().await;
        tokio::time::sleep(Duration::from_secs(7)).await;
        assert_eq!(
            sess.waiting_exclusive_view(),
            serde_json::json!([{ "tool": "unload", "rrid": RRID_B, "job": null, "waited_s": 7 }])
        );
        unload.await.expect("unload task").expect_err("refused");
        assert_eq!(sess.waiting_exclusive_view(), serde_json::json!([]));

        let writer = |release: tokio::sync::oneshot::Receiver<()>| {
            let sess = Arc::clone(&sess);
            tokio::spawn(Caller::tool("set_timeout").scope(async move {
                let _excl = sess.exclusive_lock().await.expect("exclusive hold");
                let _ = release.await;
            }))
        };
        let (release, released) = tokio::sync::oneshot::channel();
        let admitted = writer(released);
        sess.await_exclusive_waiter().await;
        assert_eq!(sess.waiting_exclusive_view()[0]["tool"], "set_timeout");
        assert_eq!(
            sess.waiting_exclusive_view()[0]["rrid"],
            serde_json::Value::Null
        );
        drop(held);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(
            !admitted.is_finished(),
            "fixture: the writer holds the gate"
        );
        assert_eq!(sess.waiting_exclusive_view(), serde_json::json!([]));
        release.send(()).expect("the writer holds the gate");
        admitted.await.expect("writer ran");

        let _held = sess.scoped_lock(Some(RRID_A)).await;
        let (_release, released) = tokio::sync::oneshot::channel();
        let cancelled = writer(released);
        sess.await_exclusive_waiter().await;
        cancelled.abort();
        let _ = cancelled.await;
        assert_eq!(sess.waiting_exclusive_view(), serde_json::json!([]));
    }

    /// A `regenerate` task naming no template.
    fn unnamed_regenerate(
        sess: &Arc<McpSession>,
    ) -> tokio::task::JoinHandle<Result<String, McpCommandError>> {
        let sess = Arc::clone(sess);
        tokio::spawn(async move { sess.run_command(&register_all(), "regenerate", &[]).await })
    }

    /// With one template loaded, a `regenerate` naming none files as an
    /// exclusive waiter while an exclusive call holds the session, and the
    /// gate's budget refuses it. Kills: planning it on the session mutex.
    #[tokio::test(start_paused = true)]
    async fn an_unnamed_regenerate_on_one_template_waits_as_an_exclusive_call() {
        let sess = session(test_config());
        seed_one_template(&sess, RRID_A).await;
        let _excl = sess.exclusive_lock().await.expect("exclusive hold");
        let _guard = sess.session().lock().await;

        let regenerate = unnamed_regenerate(&sess);
        tokio::time::sleep(Duration::from_secs(7)).await;
        assert_eq!(
            sess.waiting_exclusive_view(),
            serde_json::json!([{ "tool": "regenerate", "rrid": null, "job": null, "waited_s": 7 }])
        );
        let err = regenerate.await.expect("joins").expect_err("refused");
        assert!(
            err.stderr
                .contains("no exclusive hold on the session within 60s"),
            "{}",
            err.stderr
        );
        assert_eq!(sess.waiting_exclusive_view(), serde_json::json!([]));
    }

    /// Its whole wait stays within the gate's budget when the session frees
    /// late and the gate does not. Kills: a wait for the session mutex ahead
    /// of the gate's.
    #[tokio::test(start_paused = true)]
    async fn an_unnamed_regenerate_waits_no_longer_than_the_gate_budget() {
        let sess = session(test_config());
        seed_one_template(&sess, RRID_A).await;
        let _excl = sess.exclusive_lock().await.expect("exclusive hold");
        let guard = sess.session().lock().await;

        let started = tokio::time::Instant::now();
        let regenerate = unnamed_regenerate(&sess);
        tokio::time::sleep(Duration::from_secs(59)).await;
        drop(guard);
        regenerate.await.expect("joins").expect_err("refused");
        assert_eq!(started.elapsed().as_secs(), GATE_EXCLUSIVE_WAIT.as_secs());
    }

    /// With several templates loaded, a `regenerate` naming none that planned
    /// exclusive under a held session is refused at dispatch, naming them,
    /// and leaves no hold. Kills: such a dispatch resolving to the active one.
    #[tokio::test]
    async fn an_unnamed_regenerate_planned_exclusive_is_refused_at_dispatch() {
        let sess = session(test_config());
        seed_one_template(&sess, RRID_B).await;
        seed_one_template(&sess, RRID_A).await;
        let guard = sess.session().lock().await;

        let regenerate = unnamed_regenerate(&sess);
        await_lock_row(&sess, |r| {
            r["tool"] == "regenerate" && r["gate"] == "exclusive" && r["state"] == "holding"
        })
        .await;
        drop(guard);
        let err = regenerate.await.expect("joins").expect_err("refused");
        assert!(
            err.stderr.contains("more than one template is loaded"),
            "{}",
            err.stderr
        );
        assert_eq!(sess.lock_view(), serde_json::json!([]));
        assert!(completes(sess.exclusive_lock()).await);
    }

    /// An unscoped tool call is on the lock board while it waits for the
    /// session to resolve its target, and off it once refused. Kills: the
    /// target resolved before the request is filed.
    #[tokio::test]
    async fn an_unscoped_tool_call_is_listed_while_it_resolves() {
        let sess = session(test_config());
        seed_one_template(&sess, RRID_B).await;
        seed_one_template(&sess, RRID_A).await;
        let guard = sess.session().lock().await;

        let call = tokio::spawn({
            let sess = Arc::clone(&sess);
            Caller::tool("report_files").scope(async move { sess.target_lock(None).await })
        });
        await_lock_row(&sess, |r| {
            r["tool"] == "report_files" && r["state"] == "waiting_resolve"
        })
        .await;
        drop(guard);
        let err = call.await.expect("joins").err().expect("refused");
        assert!(
            err.stderr.contains("more than one template is loaded"),
            "{}",
            err.stderr
        );
        assert_eq!(sess.lock_view(), serde_json::json!([]));
    }

    /// An unscoped tool call that waited on the one loaded template's lock is
    /// refused, holding nothing, when a second template was loaded meanwhile.
    /// Kills: the held target confirmed without the refusal.
    #[tokio::test]
    async fn an_unscoped_tool_call_is_refused_when_a_template_loads_while_it_waits() {
        use mtui_testreport::{ObsReport, TestReport};
        use mtui_types::RequestReviewID;
        let sess = session(test_config());
        seed_one_template(&sess, RRID_A).await;
        let held = sess.scoped_lock(Some(RRID_A)).await;

        let call = tokio::spawn({
            let sess = Arc::clone(&sess);
            Caller::tool("report_files").scope(async move { sess.target_lock(None).await })
        });
        await_lock_row(&sess, |r| {
            r["tool"] == "report_files" && r["state"] == "waiting_template"
        })
        .await;
        {
            let mut guard = sess.session().lock().await;
            let mut report = ObsReport::new(guard.config.clone());
            report.base_mut().rrid = Some(RequestReviewID::parse(RRID_B).unwrap());
            guard.templates.add(Box::new(report));
            assert_eq!(guard.templates.active_rrid(), Some(RRID_A));
        }
        drop(held);
        let err = call.await.expect("joins").err().expect("refused");
        assert!(
            err.stderr.contains("more than one template is loaded"),
            "{}",
            err.stderr
        );
        assert_eq!(sess.lock_view(), serde_json::json!([]));
        assert!(completes(sess.exclusive_lock()).await);
    }

    /// A shared call behind two waiting exclusive calls waits for both, not
    /// only the first to be admitted. Kills: going on after the first wake-up
    /// instead of checking again for an exclusive call still ahead.
    #[tokio::test(start_paused = true)]
    async fn a_shared_call_waits_for_every_exclusive_call_ahead_of_it() {
        let sess = session(Config::default());
        let held = sess.scoped_lock(Some(RRID_A)).await;
        let writer = || {
            let sess = Arc::clone(&sess);
            tokio::spawn(async move {
                let _excl = sess.exclusive_lock().await.expect("exclusive hold");
                tokio::time::sleep(Duration::from_secs(10)).await;
                tokio::time::Instant::now()
            })
        };
        let writers = [writer(), writer()];
        while sess.waiting_exclusive_view().as_array().map(Vec::len) != Some(2) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let later = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move {
                let _b = sess.scoped_lock(Some(RRID_B)).await;
                tokio::time::Instant::now()
            }
        });
        drop(held);
        let mut released = Vec::new();
        for w in writers {
            released.push(w.await.expect("writer ran"));
        }
        released.sort();
        assert!(
            released[0] < released[1],
            "fixture: the writers ran in turn"
        );
        assert_eq!(later.await.expect("later ran"), released[1]);
    }

    /// A shared call whose template changed while it yielded retries with its
    /// own ticket, so it keeps its place ahead of an exclusive call filed
    /// after it, and lands on the new template. Kills: the retry filing a new
    /// ticket, and the scope recheck skipped after the wait.
    #[tokio::test(start_paused = true)]
    async fn a_yielding_call_whose_template_changed_retries_in_its_place() {
        let sess = session(test_config());
        seed_one_template(&sess, RRID_B).await;
        seed_one_template(&sess, RRID_A).await;
        let held = sess.scoped_lock(Some("SUSE:Maintenance:3:3")).await;
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let switcher = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move {
                let _excl = sess.exclusive_lock().await.expect("exclusive hold");
                sess.session().lock().await.templates.set_active(RRID_B);
                let _ = released.await;
            }
        });
        sess.await_exclusive_waiter().await;
        let active = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move { sess.scoped_lock(None).await }
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!active.is_finished(), "fixture: the call yields");
        drop(held);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(sess.waiting_exclusive_view(), serde_json::json!([]));
        let (release_later, later_released) = tokio::sync::oneshot::channel::<()>();
        let later = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move {
                let _excl = sess.exclusive_lock().await.expect("exclusive hold");
                let _ = later_released.await;
            }
        });
        sess.await_exclusive_waiter().await;
        release.send(()).expect("the switcher holds the gate");
        switcher.await.expect("switcher ran");

        let hold = tokio::time::timeout(Duration::from_secs(1), active)
            .await
            .expect("the retry queued behind the later exclusive call")
            .expect("call ran");
        let rows = sess.lock_view();
        assert!(
            rows.as_array().expect("rows").iter().any(|r| {
                r["rrid"] == RRID_B && r["gate"] == "shared" && r["state"] == "holding"
            }),
            "{rows}"
        );
        drop(hold);
        release_later
            .send(())
            .expect("the later call holds the gate");
        later.await.expect("later ran");
    }

    /// The dispatch path of the retry above: a command whose resolved template
    /// changed while it yielded keeps its ticket, so it stays ahead of an
    /// exclusive call filed after it. Kills: the retry filing a new ticket.
    #[tokio::test(start_paused = true)]
    async fn a_yielding_dispatch_whose_template_changed_retries_in_its_place() {
        let sess = session(test_config());
        seed_one_template(&sess, RRID_A).await;
        let registry = Arc::new(register_all());
        let held = sess.scoped_lock(Some("SUSE:Maintenance:3:3")).await;
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let switcher = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move {
                let _excl = sess.exclusive_lock().await.expect("exclusive hold");
                seed_one_template(&sess, RRID_B).await;
                let removed = sess.session().lock().await.templates.remove(RRID_A).await;
                removed.expect("A unloaded");
                let _ = released.await;
            }
        });
        sess.await_exclusive_waiter().await;
        let active = tokio::spawn({
            let sess = Arc::clone(&sess);
            let registry = Arc::clone(&registry);
            async move { sess.command_lock(&registry, "list_hosts", &[]).await }
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!active.is_finished(), "fixture: the dispatch yields");
        drop(held);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(sess.waiting_exclusive_view(), serde_json::json!([]));
        let (release_later, later_released) = tokio::sync::oneshot::channel::<()>();
        let later = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move {
                let _excl = sess.exclusive_lock().await.expect("exclusive hold");
                let _ = later_released.await;
            }
        });
        sess.await_exclusive_waiter().await;
        release.send(()).expect("the switcher holds the gate");
        switcher.await.expect("switcher ran");

        let hold = tokio::time::timeout(Duration::from_secs(1), active)
            .await
            .expect("the retry queued behind the later exclusive call")
            .expect("dispatch ran")
            .expect("its locks were taken");
        let rows = sess.lock_view();
        assert!(
            rows.as_array().expect("rows").iter().any(|r| {
                r["rrid"] == RRID_B && r["gate"] == "shared" && r["state"] == "holding"
            }),
            "{rows}"
        );
        drop(hold);
        release_later
            .send(())
            .expect("the later call holds the gate");
        later.await.expect("later ran");
    }

    /// While a shared call yields, the slow-wait warning names the exclusive
    /// call it lets go first. Kills: the warning reading the gate holders.
    #[tokio::test(start_paused = true)]
    async fn a_yielding_wait_past_the_threshold_warns_naming_the_exclusive_call() {
        let sess = session(test_config());
        let held = Caller::tool("run")
            .scope(sess.scoped_lock(Some(RRID_A)))
            .await;
        let writer = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move { Caller::tool("unload").scope(sess.exclusive_lock()).await }
        });
        sess.await_exclusive_waiter().await;
        let ((), logs) = crate::test_log::capture_logs_at(tracing::Level::WARN, async {
            let waited = tokio::time::timeout(
                crate::lock_board::LOCK_WAIT_WARN + Duration::from_secs(1),
                Caller::tool("list_hosts").scope(sess.scoped_lock(Some(RRID_B))),
            )
            .await;
            assert!(waited.is_err(), "the call yields for the whole window");
        })
        .await;
        assert!(
            logs.contains(
                "waits for the session's registry gate, held by: the exclusive calls it \
                 lets go first: unload ("
            ),
            "{logs}"
        );
        drop(held);
        drop(writer.await.expect("writer ran").expect("exclusive hold"));
    }

    /// A background job holding the gate refuses an exclusive call at once,
    /// naming the job and `job_cancel`, instead of waiting out the budget.
    #[tokio::test(start_paused = true)]
    async fn a_background_job_holding_the_gate_refuses_an_exclusive_call_at_once() {
        let sess = session(test_config());
        seed_one_template(&sess, RRID_A).await;
        let registry = registry_with(Probe::forever("park_probe").session_level());
        let ids = sess
            .start_jobs(Arc::clone(&registry), "park_probe", Vec::new())
            .await
            .expect("start_jobs succeeds");
        for _ in 0..400 {
            let holding = sess.lock_view().as_array().is_some_and(|rows| {
                rows.iter()
                    .any(|r| r["job"] == ids[0].as_str() && r["state"] == "holding")
            });
            if holding {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let before = tokio::time::Instant::now();
        let refused = sess
            .run_command(&registry, "unload", &[RRID_A.to_owned()])
            .await
            .expect_err("refused");
        assert_eq!(before.elapsed(), Duration::ZERO, "it waited for the job");
        assert!(
            refused.stderr.starts_with(&format!(
                "session busy: background jobs hold the session: park_probe (job {}, holding",
                ids[0]
            )) && refused.stderr.contains("job_cancel"),
            "{}",
            refused.stderr
        );
        sess.job_cancel(&ids[0]).await.expect("cancel answers");
    }

    /// A call queued on a busy template holds no gate while it waits: with
    /// the template lock held and the gate free, an exclusive call gets the
    /// gate at once.
    #[tokio::test(start_paused = true)]
    async fn a_call_waiting_on_a_busy_template_does_not_pin_the_gate() {
        let sess = session(test_config());
        seed_one_template(&sess, RRID_A).await;
        let held = sess.lock_for(RRID_A).lock_owned().await;
        let same_template = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move {
                let _a = sess.scoped_lock(Some(RRID_A)).await;
            }
        });
        tokio::task::yield_now().await;
        assert!(!same_template.is_finished(), "the call waits on A");

        let before = tokio::time::Instant::now();
        let got = sess.exclusive_lock().await;
        assert!(got.is_ok(), "{:?}", got.err().map(|e| e.stderr));
        assert_eq!(
            before.elapsed(),
            Duration::ZERO,
            "the waiter pinned the gate"
        );
        drop(got);
        drop(held);
        same_template
            .await
            .expect("the call on A ran once A was free");
    }

    /// `unload` of a template whose entry another holder keeps past the close
    /// budget is refused as `template busy`, and the template stays loaded.
    #[tokio::test(start_paused = true)]
    async fn unload_of_a_held_template_is_refused_as_busy() {
        let sess = session(test_config());
        seed_one_template(&sess, RRID_A).await;
        let registry = Arc::new(register_all());
        let entry = sess
            .session()
            .lock()
            .await
            .templates
            .handle(RRID_A)
            .expect("loaded");
        let held = entry.lock_owned().await;

        // Past the edit guard, which refuses a held entry before the teardown.
        let argv = [RRID_A.to_owned(), "--discard-authored".to_owned()];
        let refused = tokio::time::timeout(
            Duration::from_secs(120),
            sess.run_command(&registry, "unload", &argv),
        )
        .await
        .expect("the teardown's wait is bounded")
        .expect_err("refused");
        assert_eq!(refused.stderr, format!("template busy: {RRID_A}"));
        assert!(sess.session().lock().await.templates.contains(RRID_A));
        drop(held);
    }

    /// The common path: `unload` of a held template is refused by its edit
    /// guard, before any teardown, as `template busy`, naming the holder the
    /// lock board knows.
    #[tokio::test]
    async fn unload_of_a_held_template_is_refused_busy_by_the_edit_guard() {
        let sess = session(test_config());
        seed_one_template(&sess, RRID_A).await;
        let registry = Arc::new(register_all());
        let entry = sess
            .session()
            .lock()
            .await
            .templates
            .handle(RRID_A)
            .expect("loaded");
        let held = entry.lock_owned().await;

        let refused = sess
            .run_command(&registry, "unload", &[RRID_A.to_owned()])
            .await
            .expect_err("refused");
        assert_eq!(refused.stderr, format!("template busy: {RRID_A}"));

        let holder = sess
            .locks
            .open(Caller::tool("export"), Some(RRID_A), GateMode::Shared);
        holder.advance(Phase::Holding);
        let refused = sess
            .run_command(&registry, "unload", &[RRID_A.to_owned()])
            .await
            .expect_err("refused");
        assert!(
            refused.stderr.starts_with(&format!(
                "template busy: {RRID_A} (held by: export ({RRID_A}, holding"
            )),
            "{}",
            refused.stderr
        );
        assert!(sess.session().lock().await.templates.contains(RRID_A));
        drop(holder);
        drop(held);
    }

    /// A `template busy` refusal names the calls the lock board knows hold
    /// that template, leaving out the refused call itself.
    #[test]
    fn a_busy_refusal_names_the_known_template_holders() {
        let sess = session(test_config());
        let err = EngineError::Command(CommandError::TemplateBusy(RRID_A.to_owned()));
        assert_eq!(
            sess.busy_text(&err, RRID_A, None),
            format!("template busy: {RRID_A}")
        );
        let holder = sess
            .locks
            .open(Caller::tool("export"), Some(RRID_A), GateMode::Shared);
        holder.advance(Phase::Holding);
        assert!(
            sess.busy_text(&err, RRID_A, None).starts_with(&format!(
                "template busy: {RRID_A} (held by: export ({RRID_A}, holding"
            )),
            "{}",
            sess.busy_text(&err, RRID_A, None)
        );
        assert_eq!(
            sess.busy_text(&err, RRID_A, Some(holder.id())),
            format!("template busy: {RRID_A}")
        );
    }

    /// Pins every `session busy`/`template busy` producer the call log's
    /// `refused` flag keys on, and the lookalike it must not catch.
    #[test]
    fn busy_refusals_are_recognised() {
        for text in [
            "session busy: the session stayed held for 60s; held by: run",
            "session busy: background jobs hold the session: run (job run-1.x)",
            "session busy: no exclusive hold on the session within 60s; held by: run",
        ] {
            assert!(session_busy(text.to_owned()).is_busy_refusal(), "{text}");
        }
        // The template-busy constructor both producers below render through.
        assert!(
            CommandError::TemplateBusy(RRID_A.to_owned())
                .to_string()
                .starts_with("template busy: ")
        );
        let sess = session(test_config());
        let err = EngineError::Command(CommandError::TemplateBusy(RRID_A.to_owned()));
        let plain = McpCommandError {
            stdout: String::new(),
            stderr: sess.busy_text(&err, RRID_A, None),
            exit_code: 1,
            cancelled: false,
        };
        assert!(plain.is_busy_refusal(), "{}", plain.stderr);
        let holder = sess
            .locks
            .open(Caller::tool("export"), Some(RRID_A), GateMode::Shared);
        holder.advance(Phase::Holding);
        let held = McpCommandError {
            stdout: String::new(),
            stderr: sess.busy_text(&err, RRID_A, None),
            exit_code: 1,
            cancelled: false,
        };
        assert!(held.is_busy_refusal(), "{}", held.stderr);
        assert!(
            !crate::tool_args::refuse(format!("template not loaded: {RRID_A}")).is_busy_refusal()
        );
    }

    /// With the session mutex held, the call log cannot read the loaded set —
    /// and keeps the resolved scope keys instead of dropping the call.
    #[test]
    fn contended_session_keeps_scope_keys() {
        let sess = session(test_config());
        let _held = sess.session().blocking_lock();
        sess.record_call_for(
            &CallScope::Templates(vec![RRID_A.to_owned()]),
            &serde_json::Map::new(),
            false,
            CallEntry {
                tool: "run".to_owned(),
                started_ms: 0,
                duration_ms: 1,
                queued_ms: 0,
                result_bytes: None,
                refused: false,
                outcome: "ok",
                job_id: None,
                terminal: false,
            },
            &[],
        );
        drop(_held);
        let out = sess.call_log_view(Some(RRID_A), false, 0, 10);
        assert_eq!(
            out["templates"][0]["calls"]
                .as_array()
                .expect("calls")
                .len(),
            1
        );
    }

    /// Mutation caught: a background fan-out filed one key at a time, so at
    /// the cap its new key evicts a sibling ring the same dispatch writes.
    #[test]
    fn background_fanout_at_the_cap_evicts_no_sibling() {
        let sess = session(test_config());
        let entry = || CallEntry {
            tool: "run".to_owned(),
            started_ms: 0,
            duration_ms: 1,
            queued_ms: 0,
            result_bytes: None,
            refused: false,
            outcome: "ok",
            job_id: None,
            terminal: false,
        };
        {
            let mut log = sess.call_log.lock().unwrap();
            for n in 0..crate::call_log::MAX_TEMPLATES {
                log.record(&[format!("t{n:02}")], entry(), false);
            }
        }
        // Held, so the new key is kept without being loaded.
        let held = sess.session().blocking_lock();
        sess.record_call_for(
            &CallScope::Templates(vec!["new".to_owned(), "t00".to_owned()]),
            &serde_json::Map::new(),
            false,
            entry(),
            &["run-1.a".to_owned(), "run-1.b".to_owned()],
        );
        drop(held);
        let sibling = sess.call_log_view(Some("t00"), false, 0, 10);
        let calls = sibling["templates"][0]["calls"].as_array().expect("calls");
        assert_eq!(calls.len(), 2, "{sibling}");
        assert_eq!(calls[1]["job_id"], "run-1.b", "{sibling}");
        assert_eq!(sibling["evicted_templates"], 1, "{sibling}");
        let new = sess.call_log_view(Some("new"), false, 0, 10);
        assert_eq!(
            new["templates"][0]["calls"][0]["job_id"], "run-1.a",
            "{new}"
        );
    }

    /// Mutation caught: a terminal entry filed under its raw scope names
    /// opens a ring for a name never loaded.
    #[tokio::test]
    async fn terminal_entry_opens_no_ring_for_an_unloaded_name() {
        let sess = session(test_config());
        for scope in [
            CallScope::Unloaded("junk".to_owned()),
            CallScope::Templates(vec![RRID_A.to_owned()]),
        ] {
            let now = Instant::now();
            sess.audit_terminal(
                "run",
                "run-1.x",
                JobState::Done,
                crate::audit::AuditOutcome::Ok,
                &scope,
                Some(Vec::new()),
                now,
                now,
                0,
                false,
            )
            .await;
        }
        let out = sess.call_log_view(None, true, 0, 10);
        let rings = out["templates"].as_array().expect("templates");
        assert_eq!(rings.len(), 1, "{out}");
        assert_eq!(rings[0]["template"], serde_json::Value::Null, "{out}");
    }

    /// A panic while the call-log mutex is held does not turn every later
    /// record or read into a second panic. Kills `.expect` on any of the
    /// three lock sites.
    #[test]
    fn a_poisoned_call_log_still_records_and_renders() {
        let sess = session(test_config());
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _held = sess.call_log.lock().unwrap();
            panic!("poison the call log");
        }));
        assert!(poisoned.is_err() && sess.call_log.is_poisoned());
        let entry = |tool: &str| CallEntry {
            tool: tool.to_owned(),
            started_ms: 0,
            duration_ms: 1,
            queued_ms: 0,
            result_bytes: None,
            refused: false,
            outcome: "ok",
            job_id: None,
            terminal: false,
        };
        let scope = CallScope::Templates(vec![RRID_A.to_owned()]);
        // Held, so the unloaded key is kept.
        let held = sess.session().blocking_lock();
        sess.record_call_for(&scope, &serde_json::Map::new(), false, entry("whoami"), &[]);
        sess.record_call(&scope, false, entry("run"));
        drop(held);
        let out = sess.call_log_view(Some(RRID_A), false, 0, 10);
        let calls = out["templates"][0]["calls"].as_array().expect("calls");
        let tools: Vec<_> = calls.iter().map(|c| c["tool"].clone()).collect();
        assert_eq!(tools, ["whoami", "run"], "{out}");
    }

    /// An unaudited call completes while another holder takes the session
    /// mutex right after its fork is built. Mutation caught: any second
    /// session-mutex wait to record the call.
    #[tokio::test(start_paused = true)]
    async fn unaudited_call_records_without_a_second_session_wait() {
        let sess = session(test_config());
        assert!(!sess.auditing());
        seed_one_template(&sess, RRID_A).await;
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let released = Arc::new(StdMutex::new(Some(released)));
        let holder: Arc<StdMutex<Option<JoinHandle<()>>>> = Arc::new(StdMutex::new(None));
        let canonical = Arc::clone(sess.session());
        *sess.fork_hook.lock().unwrap() = Some(Arc::new({
            let (holder, released) = (Arc::clone(&holder), Arc::clone(&released));
            move || {
                let (holder, released, canonical) = (
                    Arc::clone(&holder),
                    Arc::clone(&released),
                    Arc::clone(&canonical),
                );
                Box::pin(async move {
                    let Some(released) = released.lock().unwrap().take() else {
                        return;
                    };
                    let mut take = Box::pin(canonical.lock_owned());
                    // One poll queues it behind the fork's hold, ahead of any later one.
                    assert!(
                        tokio::time::timeout(Duration::ZERO, &mut take)
                            .await
                            .is_err()
                    );
                    *holder.lock().unwrap() = Some(tokio::spawn(async move {
                        let _held = take.await;
                        let _ = released.await;
                    }));
                })
            }
        }));
        let server = crate::server::McpServer::new(Arc::new(register_all()), Arc::clone(&sess));

        let reply = tokio::time::timeout(
            Duration::from_secs(30),
            server.dispatch_audited(
                &sess,
                "list_hosts",
                &serde_json::Map::new(),
                None,
                &CancellationToken::new(),
                None,
                None,
            ),
        )
        .await
        .expect("the call waited on the held session mutex")
        .expect("list_hosts answers");
        assert!(
            matches!(&reply, rmcp::model::CallToolResponse::Complete(r) if r.is_error != Some(true)),
            "{reply:?}"
        );
        let holding = holder.lock().unwrap().take().expect("the hook fired");
        let _ = release.send(());
        holding.await.expect("holder joins");
        let ring = sess.call_log_view(Some(RRID_A), false, 0, 10);
        assert_eq!(
            ring["templates"][0]["calls"][0]["tool"], "list_hosts",
            "{ring}"
        );
    }

    /// A call holding its template lock and the gate while it waits for the
    /// canonical session to confirm its scope shows as `waiting_session`.
    #[tokio::test]
    async fn a_scope_check_waiting_on_the_session_is_on_the_board() {
        let sess = session(test_config());
        seed_one_template(&sess, RRID_A).await;
        let held = sess.lock_for(RRID_A).lock_owned().await;
        let call = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move {
                let _a = Caller::tool("export")
                    .scope(sess.scoped_lock(Some(RRID_A)))
                    .await;
            }
        });
        let state = || sess.lock_view()[0]["state"].as_str().map(str::to_owned);
        for _ in 0..400 {
            if state().as_deref() == Some("waiting_template") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let busy = sess.session().lock().await;
        drop(held);
        for _ in 0..400 {
            if state().as_deref() == Some("waiting_session") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(state().as_deref(), Some("waiting_session"));
        drop(busy);
        call.await.expect("the call ran once the session was free");
    }

    /// A call still resolving its locks under a busy session mutex is on the
    /// board as `waiting_resolve`, with no gate or RRID yet, and is logged at
    /// WARN past the threshold.
    #[tokio::test(start_paused = true)]
    async fn a_call_waiting_on_the_session_to_plan_its_locks_is_on_the_board() {
        let sess = session(test_config());
        seed_one_template(&sess, RRID_A).await;
        let registry = Arc::new(register_all());
        let busy = sess.session().lock().await;
        let planned = tokio::spawn({
            let sess = Arc::clone(&sess);
            let registry = Arc::clone(&registry);
            async move {
                let argv = ["-T".to_owned(), RRID_A.to_owned()];
                Caller::tool("list_hosts")
                    .scope(sess.command_lock(&registry, "list_hosts", &argv))
                    .await
                    .map(drop)
            }
        });
        let ((), logs) = crate::test_log::capture_logs_at(tracing::Level::WARN, async {
            let waited = tokio::time::timeout(
                crate::lock_board::LOCK_WAIT_WARN + Duration::from_secs(1),
                Caller::tool("report_field_write").scope(sess.scoped_lock(Some(RRID_A))),
            )
            .await;
            assert!(waited.is_err(), "the session is held for the whole window");
        })
        .await;
        let view = sess.lock_view();
        assert_eq!(
            (
                view[0]["tool"].as_str(),
                view[0]["state"].as_str(),
                &view[0]["gate"],
                &view[0]["rrid"]
            ),
            (
                Some("list_hosts"),
                Some("waiting_resolve"),
                &serde_json::Value::Null,
                &serde_json::Value::Null
            ),
            "{view}"
        );
        assert!(
            logs.contains(
                "report_field_write (waiting_resolve 30s) waits for the canonical session"
            ),
            "{logs}"
        );
        drop(busy);
        planned
            .await
            .expect("the call ran once the session was free")
            .expect("its locks were taken");
        assert_eq!(sess.lock_view(), serde_json::json!([]));
    }

    /// An exclusive call's claim names the RRID it acts on.
    #[tokio::test]
    async fn an_exclusive_claim_names_its_target() {
        let sess = session(test_config());
        seed_one_template(&sess, RRID_A).await;
        let registry = register_all();
        let lock = sess
            .command_lock(&registry, "unload", &[RRID_A.to_owned()])
            .await
            .expect("exclusive hold");
        let view = sess.lock_view();
        assert_eq!(view[0]["gate"], "exclusive", "{view}");
        assert_eq!(view[0]["rrid"], RRID_A, "{view}");
        assert_eq!(view[0]["tool"], "unload", "{view}");
        drop(lock);
    }

    /// A wait past the threshold is logged at WARN, naming the waiter, what
    /// it waits for and the holder.
    #[tokio::test(start_paused = true)]
    async fn a_lock_wait_past_the_threshold_warns_naming_the_holder() {
        let sess = session(test_config());
        seed_one_template(&sess, RRID_A).await;
        let holder = Caller {
            tool: "run".to_owned(),
            job: Some("7".to_owned()),
            ..Default::default()
        }
        .scope(sess.scoped_lock(Some(RRID_A)))
        .await;
        let ((), logs) = crate::test_log::capture_logs_at(tracing::Level::WARN, async {
            let waited = tokio::time::timeout(
                crate::lock_board::LOCK_WAIT_WARN + Duration::from_secs(1),
                Caller::tool("report_field_write").scope(sess.scoped_lock(Some(RRID_A))),
            )
            .await;
            assert!(waited.is_err(), "A is held for the whole window");
        })
        .await;
        assert!(
            logs.contains(&format!(
                "report_field_write ({RRID_A}, waiting_template 30s) waits for its \
                 template's lock, held by: run ({RRID_A}, job 7, holding 30s)"
            )),
            "{logs}"
        );
        drop(holder);
    }

    /// `session_info`'s lock view reads the holders and waiters without the
    /// gate, so it answers while an exclusive call is queued.
    #[tokio::test(start_paused = true)]
    async fn the_lock_view_names_holders_and_waiters_without_taking_the_gate() {
        let sess = session(test_config());
        let holder = Caller::tool("run")
            .scope(sess.scoped_lock(Some(RRID_A)))
            .await;
        let _writer = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move {
                Caller::tool("unload")
                    .scope(sess.exclusive_lock())
                    .await
                    .map(drop)
            }
        });
        sess.await_exclusive_waiter().await;

        let view = sess.lock_view();
        let rows = view.as_array().expect("an array");
        assert_eq!(rows.len(), 2, "{view}");
        assert_eq!(
            (
                rows[0]["tool"].as_str(),
                rows[0]["rrid"].as_str(),
                rows[0]["state"].as_str()
            ),
            (Some("run"), Some(RRID_A), Some("holding"))
        );
        assert_eq!(
            (
                rows[1]["tool"].as_str(),
                rows[1]["gate"].as_str(),
                rows[1]["state"].as_str()
            ),
            (Some("unload"), Some("exclusive"), Some("waiting_gate"))
        );
        drop(holder);
    }

    #[test]
    fn elapsed_is_rounded_to_tenths_of_a_second() {
        let from = Instant::now();
        assert_eq!(
            elapsed_tenths(from, from + Duration::from_millis(1240)),
            1.2
        );
        assert_eq!(
            elapsed_tenths(from, from + Duration::from_millis(1260)),
            1.3
        );
        assert_eq!(elapsed_tenths(from, from), 0.0);
    }

    /// The freshness invariant `remint_after_drop_is_a_new_session` relies on
    /// instead of `Arc` address identity.
    #[test]
    fn session_id_is_unique_and_stable() {
        let a = McpSession::new(Config::default());
        let b = McpSession::new(Config::default());
        assert_ne!(a.id(), b.id(), "distinct sessions must have distinct ids");
        assert_eq!(a.id(), a.id(), "a session's id is stable across calls");
    }

    /// A host attached with **no template loaded** lives in the null-report
    /// group, which no registry walk sees; eviction must still reap it.
    #[tokio::test]
    async fn close_reaps_hosts_attached_with_no_template() {
        use mtui_hosts::Target;
        use mtui_types::enums::TargetState;

        let probe = MockConnection::new("n1");
        let mut target =
            Target::with_connection("n1", TargetState::Enabled, Box::new(probe.clone()));
        target.lock("").await.expect("operation lock taken");
        assert!(
            probe.file_contents(TARGET_LOCK_PATH).is_some(),
            "fixture must arm the assertion — the remote lock exists before close"
        );

        let sess = McpSession::new(Config::default());
        {
            let mut guard = sess.session().lock().await;
            assert!(
                !guard.metadata().is_loaded(),
                "fixture must reach the no-template state"
            );
            guard.targets_mut().add(target);
        }

        sess.close().await;
        assert!(probe.is_closed(), "n1: disconnected on eviction");
        assert!(
            probe.file_contents(TARGET_LOCK_PATH).is_none(),
            "n1: remote operation lock released on eviction"
        );

        let removes = || {
            probe
                .sftp_ops()
                .iter()
                .filter(|op| {
                    matches!(op, MockSftpOp::Remove(p) if p == &PathBuf::from(TARGET_LOCK_PATH))
                })
                .count()
        };
        assert_eq!(removes(), 1);
        sess.close().await;
        // Freshness is not observable here (a repeated `Target::close` skips
        // unlock either way); the seam test
        // `take_teardown_units_cover_registry_and_null_group_once` pins it.
        assert_eq!(removes(), 1, "no second lock-file removal");
    }

    /// A host whose `close()` never returns must not block `close_with_timeout`;
    /// the healthy sibling must still be closed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn close_with_timeout_survives_a_wedged_close() {
        use mtui_hosts::{HostsGroup, MockConnection, Target};
        use mtui_testreport::{ObsReport, TestReport};
        use mtui_types::RequestReviewID;
        use mtui_types::enums::TargetState;

        let gate = Arc::new(tokio::sync::Notify::new());
        let wedged = MockConnection::new("wedged-host").with_blocking_close(Arc::clone(&gate));
        let good = MockConnection::new("good-host");
        let wedged_target =
            Target::with_connection("wedged-host", TargetState::Enabled, Box::new(wedged));
        let good_target =
            Target::with_connection("good-host", TargetState::Enabled, Box::new(good.clone()));

        let sess = McpSession::new(Config::default());
        {
            let mut guard = sess.session().lock().await;
            let mut report = ObsReport::new(guard.config.clone());
            report.base_mut().rrid = Some(RequestReviewID::parse("SUSE:Maintenance:1:1").unwrap());
            report.base_mut().targets = HostsGroup::new(vec![wedged_target, good_target], false);
            guard.templates.add(Box::new(report));
            guard.templates.set_active("SUSE:Maintenance:1:1");
        }

        // Generous outer guard: a regression that waited on the wedged close
        // fails loudly here instead of hanging the suite.
        let bounded = tokio::time::timeout(
            Duration::from_secs(15),
            sess.close_with_timeout(Duration::from_millis(200)),
        )
        .await;
        assert_eq!(
            bounded.ok(),
            Some(false),
            "a close that hit the deadline is incomplete"
        );

        assert!(
            good.is_closed(),
            "healthy host closed despite wedged sibling"
        );

        // Release the abandoned close so its task unwinds.
        gate.notify_waiters();
    }

    /// A pool-claim release that never returns must leave the close its share
    /// of the budget: the healthy sibling is still closed. Both of the healthy
    /// host's steps take real time, so a split that starves either goes red.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn close_with_timeout_closes_hosts_after_a_hung_pool_release() {
        use mtui_hosts::{HostsGroup, MockConnection, Target};
        use mtui_testreport::{ObsReport, TestReport};
        use mtui_types::RequestReviewID;
        use mtui_types::enums::TargetState;

        let hung =
            MockConnection::new("hung-host").with_sftp_session_delay(Duration::from_secs(3600));
        let good =
            MockConnection::new("good-host").with_sftp_session_delay(Duration::from_millis(100));
        let hung_target =
            Target::with_connection("hung-host", TargetState::Enabled, Box::new(hung));
        let good_target =
            Target::with_connection("good-host", TargetState::Enabled, Box::new(good.clone()));

        let sess = McpSession::new(Config::default());
        {
            let mut guard = sess.session().lock().await;
            let mut report = ObsReport::new(guard.config.clone());
            report.base_mut().rrid = Some(RequestReviewID::parse("SUSE:Maintenance:1:1").unwrap());
            report.base_mut().targets = HostsGroup::new(vec![hung_target, good_target], false);
            report.base_mut().pool_claims.insert("hung-host".to_owned());
            report.base_mut().pool_claims.insert("good-host".to_owned());
            guard.templates.add(Box::new(report));
            guard.templates.set_active("SUSE:Maintenance:1:1");
        }

        let (closed, logs) = crate::test_log::capture_logs(tokio::time::timeout(
            Duration::from_secs(15),
            sess.close_with_timeout(Duration::from_secs(2)),
        ))
        .await;
        assert_eq!(
            closed.ok(),
            Some(false),
            "an unfinished pool-claim release is incomplete"
        );

        // Catches a release given the whole remainder: the close never runs.
        assert!(
            good.is_closed(),
            "healthy host closed despite the hung release"
        );
        // Catches a release given no budget (the healthy host is named too) and
        // a figure other than the release's own half of the just-under-2 s remainder.
        let unfinished: Vec<&str> = logs
            .lines()
            .filter(|l| l.starts_with("remote lock release"))
            .collect();
        assert_eq!(
            unfinished,
            vec!["remote lock release on hung-host did not succeed within 0 seconds"],
            "only the hung host is named"
        );
    }

    /// A claim release that ran out of its budget leaves the close incomplete
    /// even when the host's disconnect then finishes inside the deadline.
    #[tokio::test(start_paused = true)]
    async fn close_with_timeout_reports_an_unfinished_claim_release() {
        use mtui_hosts::{HostsGroup, MockConnection, POOL_LOCK_PATH, Target};
        use mtui_testreport::{ObsReport, TestReport};
        use mtui_types::RequestReviewID;
        use mtui_types::enums::TargetState;

        let rrid = "SUSE:Maintenance:1:1";
        let gate = Arc::new(tokio::sync::Notify::new());
        let claim = format!(
            "1700000000:{}:1:mtui pool {rrid} [{rrid}]",
            Config::default().session_user
        );
        let host = MockConnection::new("slow-host")
            .with_file(POOL_LOCK_PATH, claim)
            .with_blocking_sftp_remove(Arc::clone(&gate));
        let mut target =
            Target::with_connection("slow-host", TargetState::Enabled, Box::new(host.clone()));
        target.set_rrid(rrid);

        let sess = McpSession::new(Config::default());
        {
            let mut guard = sess.session().lock().await;
            let mut report = ObsReport::new(guard.config.clone());
            report.base_mut().rrid = Some(RequestReviewID::parse(rrid).unwrap());
            report.base_mut().targets = HostsGroup::new(vec![target], false);
            report.base_mut().pool_claims.insert("slow-host".to_owned());
            guard.templates.add(Box::new(report));
            guard.templates.set_active(rrid);
        }

        // The release gets 1 s of the 2 s; the gate opens at 1.2 s, in time for
        // the disconnect that follows.
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1200)).await;
            loop {
                gate.notify_waiters();
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        let complete = sess.close_with_timeout(Duration::from_secs(2)).await;

        assert!(host.is_closed(), "the disconnect still ran");
        assert!(!complete, "the unfinished release is reported");
    }

    /// The null report's hosts leave the session when a close takes them, so a
    /// unit that timed out must be retried from the session's own list.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn close_retries_a_null_group_unit_that_timed_out() {
        use mtui_hosts::{MockConnection, Target};
        use mtui_types::enums::TargetState;

        let gate = Arc::new(tokio::sync::Notify::new());
        let wedged = MockConnection::new("null-host").with_blocking_close(Arc::clone(&gate));
        let sess = McpSession::new(Config::default());
        sess.session()
            .lock()
            .await
            .targets_mut()
            .add(Target::with_connection(
                "null-host",
                TargetState::Enabled,
                Box::new(wedged.clone()),
            ));

        assert!(!sess.close_with_timeout(Duration::from_millis(200)).await);
        assert!(!wedged.is_closed());

        // A permit, since the abandoned close no longer waits on the gate.
        gate.notify_one();
        assert!(sess.close_with_timeout(Duration::from_secs(5)).await);
        assert!(wedged.is_closed(), "the second close reached the host");
    }

    /// A carried null-group unit is closed alongside the registry's units, so a
    /// wedged template cannot spend the budget the carried unit needs.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn close_runs_a_carried_unit_before_the_registry_units() {
        use mtui_hosts::{HostsGroup, MockConnection, Target};
        use mtui_testreport::{ObsReport, TestReport};
        use mtui_types::RequestReviewID;
        use mtui_types::enums::TargetState;

        let gate = Arc::new(tokio::sync::Notify::new());
        let carried = MockConnection::new("null-host")
            .with_close_delay(Duration::from_millis(100))
            .with_blocking_close(Arc::clone(&gate));
        let sess = McpSession::new(Config::default());
        sess.session()
            .lock()
            .await
            .targets_mut()
            .add(Target::with_connection(
                "null-host",
                TargetState::Enabled,
                Box::new(carried.clone()),
            ));
        assert!(!sess.close_with_timeout(Duration::from_millis(200)).await);

        let wedged = MockConnection::new("wedged-host")
            .with_blocking_close(Arc::new(tokio::sync::Notify::new()));
        {
            let mut guard = sess.session().lock().await;
            let mut report = ObsReport::new(guard.config.clone());
            report.base_mut().rrid = Some(RequestReviewID::parse("SUSE:Maintenance:1:1").unwrap());
            report.base_mut().targets = HostsGroup::new(
                vec![Target::with_connection(
                    "wedged-host",
                    TargetState::Enabled,
                    Box::new(wedged),
                )],
                false,
            );
            guard.templates.add(Box::new(report));
            guard.templates.set_active("SUSE:Maintenance:1:1");
        }

        gate.notify_one();
        assert!(!sess.close_with_timeout(Duration::from_secs(1)).await);
        assert!(carried.is_closed(), "the carried unit got its budget");
    }

    /// Nor must a session mutex held for the whole duration, as an exclusive
    /// command holds it. The mutation this catches: without a timeout around the
    /// mutex-taking preamble, the close blocks as long as the holder does.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn close_with_timeout_returns_when_session_mutex_is_busy() {
        let sess = McpSession::new(Config::default());

        let lock_acquired = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let holder = tokio::spawn({
            let session = Arc::clone(sess.session());
            let lock_acquired = Arc::clone(&lock_acquired);
            let release = Arc::clone(&release);
            async move {
                let _guard = session.lock().await;
                lock_acquired.notify_one();
                release.notified().await;
            }
        });
        lock_acquired.notified().await;

        // Generous outer guard, as above.
        let bounded = tokio::time::timeout(
            Duration::from_secs(15),
            sess.close_with_timeout(Duration::from_millis(200)),
        )
        .await;
        assert!(
            bounded.is_ok(),
            "close_with_timeout did not return while the session mutex was busy"
        );

        release.notify_one();
        holder.await.expect("holder task panicked");
    }

    /// The non-interactive contract: no prompter wired, and
    /// `interactive = false` from `capture::session`'s `is_repl = false`.
    #[tokio::test]
    async fn new_session_is_non_interactive() {
        let sess = session(Config::default());
        let guard = sess.session().lock().await;
        assert!(
            guard.prompter().is_none(),
            "MCP session must have no prompter"
        );
        assert!(!guard.is_repl, "approve --override's MCP opt-in keys on it");
    }

    /// `whoami` returns the same banner the REPL prints, via the shared engine.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn run_command_whoami_returns_stdout() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let config = test_config();
        let sess = session(config);
        let registry = register_all();

        let out = sess
            .run_command(&registry, "whoami", &[])
            .await
            .expect("whoami succeeds");
        assert!(out.starts_with("User: testuser, app pid: "), "got: {out:?}");
        assert!(out.ends_with('\n'), "trailing newline preserved: {out:?}");
    }

    /// An unknown flag is exit 2, with the offending token in stderr.
    #[tokio::test]
    async fn run_command_argparse_failure_raises() {
        let sess = session(Config::default());
        let registry = register_all();

        let err = sess
            .run_command(&registry, "whoami", &["--bogus".to_owned()])
            .await
            .expect_err("unknown flag must fail");
        assert_eq!(err.exit_code, 2, "parse errors are argparse-exit-2");
        assert!(
            err.stderr.contains("bogus") || err.to_string().contains("bogus"),
            "stderr should name the bad flag: {err:?}"
        );
    }

    /// Fails with the argument it was given, as a refusal quoting it does.
    struct EchoingRefusal;

    #[async_trait::async_trait]
    impl Command for EchoingRefusal {
        fn name(&self) -> &'static str {
            "echoing_refusal_probe"
        }
        fn scope(&self) -> mtui_core::Scope {
            mtui_core::Scope::Single
        }
        fn reads_resolved_report(&self) -> bool {
            false
        }
        fn configure(&self, cmd: clap::Command) -> clap::Command {
            cmd.arg(clap::Arg::new("value").required(true))
        }
        async fn call(
            &self,
            _session: &mut Session,
            args: &clap::ArgMatches,
        ) -> mtui_core::CommandResult {
            let value = args.get_one::<String>("value").expect("required");
            Err(CommandError::Other(format!("refused {value}")))
        }
    }

    /// Parse and command errors quote the caller's argv: one line, no escape,
    /// within the output budget.
    #[tokio::test]
    async fn run_command_errors_clean_and_bound_the_echoed_argv() {
        let mut config = Config::default();
        config.mcp_max_output_bytes = 400;
        let sess = session(config);
        let registry = registry_with(EchoingRefusal);
        let argv = [crate::testkit::hostile_text()];

        for (name, code, head) in [
            ("whoami", 2, "error: unexpected argument 'ab FORGED y"),
            ("echoing_refusal_probe", 1, "refused ab FORGED y"),
        ] {
            let err = sess
                .run_command(&registry, name, &argv)
                .await
                .expect_err("refused");
            assert_eq!(err.exit_code, code, "{err:?}");
            assert!(err.stderr.starts_with(head), "{:?}", err.stderr);
            assert!(
                !err.stderr.contains('\u{1b}'),
                "escape kept: {:?}",
                err.stderr
            );
            assert!(!err.stderr.contains('\n'), "newline kept: {:?}", err.stderr);
            assert!(
                err.stderr.contains("max_output_bytes=400"),
                "not cut: {} bytes",
                err.stderr.len()
            );
        }

        // An OSC opened before the cut and closed after it must not eat the
        // truncation notice.
        let argv = [format!(
            "{}\u{1b}]52;c;{}\u{7}{}",
            "x".repeat(300),
            "A".repeat(500),
            "z".repeat(600)
        )];
        let err = sess
            .run_command(&registry, "echoing_refusal_probe", &argv)
            .await
            .expect_err("refused");
        assert!(
            err.stderr.contains("max_output_bytes=400"),
            "notice lost: {:?}",
            err.stderr
        );
        assert!(!err.stderr.contains("52;c;"), "{:?}", err.stderr);
    }

    /// An unknown command is exit 1, not a parse error.
    #[tokio::test]
    async fn run_command_unknown_command_raises_exit_1() {
        let sess = session(Config::default());
        let registry = register_all();

        let err = sess
            .run_command(&registry, "no_such_command", &[])
            .await
            .expect_err("unknown command must fail");
        assert_eq!(err.exit_code, 1);
    }

    /// `--help` is argparse-exit-0: help text as a success, not an envelope.
    #[tokio::test]
    async fn run_command_help_flag_is_success() {
        let sess = session(Config::default());
        let registry = register_all();

        let out = sess
            .run_command(&registry, "whoami", &["--help".to_owned()])
            .await
            .expect("--help is a success");
        assert!(!out.is_empty(), "help text returned: {out:?}");
    }

    /// A tiny cap truncates the result and appends the notice.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn run_command_output_is_capped() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let mut config = test_config();
        config.mcp_max_output_bytes = 8; // far below the `whoami` banner length
        let sess = session(config);
        let registry = register_all();

        let out = sess
            .run_command(&registry, "whoami", &[])
            .await
            .expect("whoami succeeds");
        assert!(out.contains("truncated"), "cap notice present: {out:?}");
        assert!(
            out.contains("max_output_bytes=8"),
            "cap limit in notice: {out:?}"
        );
    }

    /// Bounding happens at *write time*: one notice with the correct overrun
    /// count proves the payload was discarded as written, not buffered and
    /// trimmed.
    #[tokio::test]
    async fn run_command_bounds_giant_output_at_write_time() {
        use clap::ArgMatches;
        use mtui_core::{Command, CommandResult, Scope};

        /// Emits `n` 'x' bytes to the display in one write.
        struct Flood(usize);
        #[async_trait::async_trait]
        impl Command for Flood {
            fn name(&self) -> &'static str {
                "flood_probe"
            }
            fn scope(&self) -> Scope {
                Scope::Fanout
            }
            async fn call(&self, session: &mut Session, _args: &ArgMatches) -> CommandResult {
                session.display.println(&"x".repeat(self.0));
                Ok(())
            }
        }

        let cap = 16;
        let flood = 10_000;
        // `println` appends a trailing newline, so the display emits flood + 1 bytes.
        let total = flood + 1;
        let mut config = Config::default();
        config.mcp_max_output_bytes = cap;
        let sess = session(config);
        let mut registry = register_all();
        registry.register(Arc::new(Flood(flood)));

        let out = sess
            .run_command(&registry, "flood_probe", &[])
            .await
            .expect("flood succeeds");
        assert!(
            out.starts_with(&"x".repeat(cap)),
            "head kept: {}",
            &out[..40]
        );
        assert_eq!(out.matches("truncated").count(), 1, "exactly one notice");
        assert!(
            out.contains(&format!("truncated {} bytes", total - cap)),
            "correct dropped count: {out}"
        );
        assert!(out.contains(&format!("max_output_bytes={cap}")));
    }

    /// A second call must not see the first call's captured text.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn run_command_isolates_output_per_call() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let mut config = Config::default();
        config.session_user = "alice".to_owned();
        let sess = session(config);
        let registry = register_all();

        let first = sess.run_command(&registry, "whoami", &[]).await.unwrap();
        let second = sess.run_command(&registry, "whoami", &[]).await.unwrap();
        // Identical single-banner output, not the first call's text doubled.
        assert_eq!(first, second);
        assert_eq!(
            second.matches("User: alice").count(),
            1,
            "no bleed: {second:?}"
        );
    }

    #[test]
    fn command_error_display() {
        let with_stderr = McpCommandError {
            stdout: String::new(),
            stderr: "unrecognized argument: --bogus".to_owned(),
            exit_code: 2,
            cancelled: false,
        };
        assert_eq!(
            with_stderr.to_string(),
            "command failed (exit_code=2): unrecognized argument: --bogus"
        );

        let no_stderr = McpCommandError {
            stdout: String::new(),
            stderr: "   ".to_owned(),
            exit_code: 1,
            cancelled: false,
        };
        assert_eq!(no_stderr.to_string(), "command failed (exit_code=1)");
    }

    /// Eviction FIFO-drops the oldest terminal records and never a running one.
    /// Driven against the private jobs table with fabricated records: an
    /// integration test cannot force a concurrent completion while another job
    /// holds the single session mutex.
    #[tokio::test]
    async fn evict_completed_fifo_and_spares_running() {
        let mut config = Config::default();
        config.mcp_max_completed_jobs = 2;
        let sess = session(config);

        let base = Instant::now();
        let mk = |id: &str, state: JobState, finished: Option<Instant>| {
            Arc::new(StdMutex::new(Job {
                id: id.to_owned(),
                command: "probe".to_owned(),
                scope: CallScope::None,
                dispatched: Arc::default(),
                state,
                started: base,
                queued: Arc::default(),
                finished,
                result: None,
                error: None,
                exit_code: None,
                panicked: false,
                refused: false,
                handle: None,
                cancel: CancellationToken::new(),
                done: CancellationToken::new(),
            }))
        };
        {
            let mut jobs = sess.jobs.lock().unwrap();
            jobs.insert("t-1".to_owned(), mk("t-1", JobState::Done, Some(base)));
            jobs.insert(
                "t-2".to_owned(),
                mk("t-2", JobState::Failed, Some(base + Duration::from_secs(1))),
            );
            jobs.insert(
                "t-3".to_owned(),
                mk(
                    "t-3",
                    JobState::Cancelled,
                    Some(base + Duration::from_secs(2)),
                ),
            );
            jobs.insert("run".to_owned(), mk("run", JobState::Running, None));
        }

        sess.evict_completed();

        let ids: std::collections::HashSet<String> =
            sess.job_list().into_iter().map(|j| j.id).collect();
        assert!(!ids.contains("t-1"), "oldest terminal evicted: {ids:?}");
        assert!(ids.contains("t-2"), "kept: {ids:?}");
        assert!(ids.contains("t-3"), "kept: {ids:?}");
        assert!(ids.contains("run"), "running never evicted: {ids:?}");
        assert_eq!(ids.len(), 3);
    }

    /// A zero completed cap disables eviction.
    #[tokio::test]
    async fn evict_completed_zero_cap_is_disabled() {
        let mut config = Config::default();
        config.mcp_max_completed_jobs = 0;
        let sess = session(config);
        {
            let mut jobs = sess.jobs.lock().unwrap();
            for i in 0..5 {
                jobs.insert(
                    format!("t-{i}"),
                    Arc::new(StdMutex::new(Job {
                        id: format!("t-{i}"),
                        command: "probe".to_owned(),
                        scope: CallScope::None,
                        dispatched: Arc::default(),
                        state: JobState::Done,
                        started: Instant::now(),
                        queued: Arc::default(),
                        finished: Some(Instant::now()),
                        result: None,
                        error: None,
                        exit_code: None,
                        panicked: false,
                        refused: false,
                        handle: None,
                        cancel: CancellationToken::new(),
                        done: CancellationToken::new(),
                    })),
                );
            }
        }
        sess.evict_completed();
        assert_eq!(sess.job_list().len(), 5, "zero cap keeps everything");
    }

    /// A waiter holds the record's `Arc`, so eviction during the wait cannot turn
    /// a job that settled underneath it into `"no such job"`: the wait still
    /// returns and the held record still reads `done`, while the table has
    /// dropped the id.
    #[tokio::test]
    async fn wait_terminal_reads_a_record_evicted_meanwhile() {
        let mut config = Config::default();
        config.mcp_max_completed_jobs = 1;
        let sess = session(config);

        let base = Instant::now();
        let mk = |id: &str, finished: Instant| {
            Arc::new(StdMutex::new(Job {
                id: id.to_owned(),
                command: "probe".to_owned(),
                scope: CallScope::None,
                dispatched: Arc::default(),
                state: JobState::Done,
                started: base,
                queued: Arc::default(),
                finished: Some(finished),
                result: None,
                error: None,
                exit_code: None,
                panicked: false,
                refused: false,
                handle: None,
                cancel: CancellationToken::new(),
                done: CancellationToken::new(),
            }))
        };
        {
            let mut jobs = sess.jobs.lock().unwrap();
            jobs.insert("t-1".to_owned(), mk("t-1", base));
            jobs.insert("t-2".to_owned(), mk("t-2", base + Duration::from_secs(1)));
        }

        let held = sess.job("t-1").expect("record is still in the table");
        sess.evict_completed();

        tokio::time::timeout(
            Duration::from_secs(1),
            wait_terminal(&held, Duration::from_secs(60)),
        )
        .await
        .expect("a terminal record never parks");
        assert_eq!(
            McpSession::view(&held.lock().unwrap()).state,
            JobState::Done
        );

        let err = sess
            .job_status_wait("t-1", Duration::ZERO)
            .await
            .expect_err("the id was evicted");
        assert!(err.stderr.contains("no such job"), "got: {err:?}");
    }

    /// The API-level half of the held-`Arc` promise: `job_status_wait` looks the
    /// id up **once**, so a job that settles and is evicted while the waiter is
    /// parked still answers from the record the waiter holds. Re-resolving the id
    /// after the wait turns that into `"no such job"`.
    #[tokio::test]
    async fn job_status_wait_answers_from_the_record_it_holds() {
        let sess = session(Config::default());
        {
            let mut jobs = sess.jobs.lock().unwrap();
            jobs.insert(
                "held-1".to_owned(),
                Arc::new(StdMutex::new(Job {
                    id: "held-1".to_owned(),
                    command: "probe".to_owned(),
                    scope: CallScope::None,
                    dispatched: Arc::default(),
                    state: JobState::Running,
                    started: Instant::now(),
                    queued: Arc::default(),
                    finished: None,
                    result: None,
                    error: None,
                    exit_code: None,
                    panicked: false,
                    refused: false,
                    handle: None,
                    cancel: CancellationToken::new(),
                    done: CancellationToken::new(),
                })),
            );
        }

        let waiter = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move {
                sess.job_status_wait("held-1", Duration::from_secs(60))
                    .await
            }
        });
        // Single-threaded runtime: the spawned wait is the only other runnable
        // task, so handing it the executor parks it on the latch.
        tokio::task::yield_now().await;

        // Terminal write, latch fire and eviction, all before the waiter runs
        // again — the worst ordering for a waiter that re-resolves the id.
        {
            let mut jobs = sess.jobs.lock().unwrap();
            let record = jobs.remove("held-1").expect("still in the table");
            let mut j = record.lock().unwrap();
            j.state = JobState::Done;
            j.finished = Some(Instant::now());
            j.done.cancel();
        }

        let view = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("the latch wakes the waiter")
            .expect("waiter task did not panic")
            .expect("the held record answers even though the id is gone");
        assert_eq!(view.state, JobState::Done);
        let err = sess
            .job_status_wait("held-1", Duration::ZERO)
            .await
            .expect_err("the id really is gone");
        assert!(err.stderr.contains("no such job"), "got: {err:?}");
    }

    /// The same promise for `job_result_wait`, which renders `result_of` from the
    /// record it holds: an eviction landing with the terminal write still yields
    /// the job's output, not `"no such job"`.
    #[tokio::test]
    async fn job_result_wait_answers_from_the_record_it_holds() {
        let sess = session(Config::default());
        {
            let mut jobs = sess.jobs.lock().unwrap();
            jobs.insert(
                "held-2".to_owned(),
                Arc::new(StdMutex::new(Job {
                    id: "held-2".to_owned(),
                    command: "probe".to_owned(),
                    scope: CallScope::None,
                    dispatched: Arc::default(),
                    state: JobState::Running,
                    started: Instant::now(),
                    queued: Arc::default(),
                    finished: None,
                    result: None,
                    error: None,
                    exit_code: None,
                    panicked: false,
                    refused: false,
                    handle: None,
                    cancel: CancellationToken::new(),
                    done: CancellationToken::new(),
                })),
            );
        }

        let waiter = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move {
                sess.job_result_wait("held-2", Duration::from_secs(60))
                    .await
            }
        });
        tokio::task::yield_now().await;

        {
            let mut jobs = sess.jobs.lock().unwrap();
            let record = jobs.remove("held-2").expect("still in the table");
            let mut j = record.lock().unwrap();
            j.state = JobState::Done;
            j.finished = Some(Instant::now());
            j.result = Some("held output".to_owned());
            j.done.cancel();
        }

        let out = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("the latch wakes the waiter")
            .expect("waiter task did not panic")
            .expect("the held record answers even though the id is gone");
        assert_eq!(out, "held output");
    }

    /// A job that never settles parks for exactly the budget — no longer, and not
    /// (as a lost wakeup would look) forever. The outer timeout makes a lost
    /// wakeup (a `wait_terminal` that awaits the latch unbounded) fail the test
    /// instead of hanging it.
    #[tokio::test(start_paused = true)]
    async fn wait_terminal_budget_is_exact() {
        // Fabricated, with no worker: `start_paused` is safe only because nothing
        // on the dispatch path (which has its own timers) runs here.
        let job = Arc::new(StdMutex::new(Job {
            id: "probe-1".to_owned(),
            command: "probe".to_owned(),
            scope: CallScope::None,
            dispatched: Arc::default(),
            state: JobState::Running,
            started: Instant::now(),
            queued: Arc::default(),
            finished: None,
            result: None,
            error: None,
            exit_code: None,
            panicked: false,
            refused: false,
            handle: None,
            cancel: CancellationToken::new(),
            done: CancellationToken::new(),
        }));

        let budget = Duration::from_secs(30);
        let start = tokio::time::Instant::now();
        tokio::time::timeout(budget * 2, wait_terminal(&job, budget))
            .await
            .expect("an unbounded wait must fail here, not hang the suite");
        assert_eq!(tokio::time::Instant::now() - start, budget);
    }

    /// One lock object per RRID, so same-RRID calls contend and others do not.
    #[test]
    fn lock_for_shares_per_rrid() {
        let sess = session(Config::default());
        let a1 = sess.lock_for("SUSE:Maintenance:1:1");
        let a2 = sess.lock_for("SUSE:Maintenance:1:1");
        let b = sess.lock_for("SUSE:Maintenance:2:1");
        assert!(Arc::ptr_eq(&a1, &a2), "same RRID shares one lock");
        assert!(!Arc::ptr_eq(&a1, &b), "distinct RRIDs get distinct locks");
    }

    /// No resolvable RRID → the gate is taken exclusively.
    #[tokio::test]
    async fn command_lock_unknown_is_exclusive() {
        let sess = session(Config::default());
        let registry = register_all();
        let lock = sess.command_lock(&registry, "no_such_command", &[]).await;
        assert!(
            matches!(lock, Ok(CommandLock::Exclusive(..))),
            "unknown command serialises exclusively"
        );
    }

    #[tokio::test]
    async fn command_lock_unscoped_is_exclusive() {
        let sess = session(Config::default());
        let registry = register_all();
        // A template-addressing command with nothing loaded resolves to the
        // null report, which `command_lock` maps to exclusive.
        // (Session-level commands like `whoami` take the shared hold instead;
        // see below.)
        let lock = sess.command_lock(&registry, "list_hosts", &[]).await;
        assert!(matches!(lock, Ok(CommandLock::Exclusive(..))));
    }

    /// With nothing loaded, `scoped_lock(None)` falls back to the empty active
    /// RRID and still yields a scoped hold rather than deadlocking.
    #[tokio::test]
    async fn scoped_lock_falls_back_to_active() {
        let sess = session(Config::default());
        let lock = sess.scoped_lock(None).await;
        assert!(matches!(lock, CommandLock::Scoped { .. }));
    }

    /// Unloaded template names get an ephemeral lock, not a map entry, so
    /// distinct bogus strings cannot grow `rrid_locks` without bound.
    #[tokio::test]
    async fn scoped_lock_unloaded_template_leaves_rrid_locks_unchanged() {
        let sess = session(Config::default());
        seed_one_template(&sess, "SUSE:Maintenance:1:1").await;
        let loaded = sess.scoped_lock(Some("SUSE:Maintenance:1:1")).await;
        let baseline = sess.rrid_locks.lock().unwrap().len();
        assert_eq!(baseline, 1, "loaded template interns one lock");
        drop(loaded);

        let bogus = sess.scoped_lock(Some("SUSE:Maintenance:9:9")).await;
        assert!(matches!(bogus, CommandLock::Scoped { .. }));
        drop(bogus);
        assert_eq!(
            sess.rrid_locks.lock().unwrap().len(),
            baseline,
            "unloaded template must not intern a lock"
        );

        let other = sess.scoped_lock(Some("SUSE:Maintenance:8:8")).await;
        drop(other);
        assert_eq!(
            sess.rrid_locks.lock().unwrap().len(),
            baseline,
            "distinct bogus strings must not grow the map"
        );

        assert!(
            Arc::ptr_eq(
                &sess.lock_for("SUSE:Maintenance:1:1"),
                &sess.lock_for("SUSE:Maintenance:1:1")
            ),
            "loaded key still interns"
        );
    }

    /// Session-level argv for every tool-reachable command addressing no
    /// template: `config` via its read-only `show` subcommand (a bare `set`
    /// needs the canonical session and stays exclusive, as does `set_log_level`
    /// — its sink write dies on a fork, #613).
    fn session_level_cases() -> Vec<(&'static str, Vec<String>)> {
        vec![
            ("whoami", vec![]),
            ("list_templates", vec![]),
            ("list_refhosts", vec![]),
            ("updates", vec![]),
            ("config", vec!["show".to_owned()]),
        ]
    }

    /// A command addressing no template takes the gate shared with no
    /// per-RRID lock (#603): with a template loaded it must not serialise
    /// against the commands that actually act on that template.
    #[tokio::test]
    async fn command_lock_session_level_commands_take_no_per_rrid_lock() {
        let sess = session(Config::default());
        seed_one_template(&sess, "SUSE:Maintenance:1:1").await;
        let registry = register_all();
        for (name, argv) in session_level_cases() {
            let command = registry.get(name).expect("case names a registered command");
            assert!(
                !mtui_core::addresses_template(command.as_ref()),
                "{name}: anti-vacuity — the case only means anything for a command \
                 addressing no template"
            );
            let lock = sess.command_lock(&registry, name, &argv).await;
            assert!(
                matches!(lock, Ok(CommandLock::Shared(..))),
                "{name}: must take the gate shared with no per-RRID lock"
            );
        }
    }

    /// The shape assertion above could pass vacuously if the per-RRID lock
    /// were simply never contended here: hold the active template's lock and
    /// require `whoami` to acquire promptly anyway.
    #[tokio::test]
    async fn command_lock_session_level_command_ignores_a_held_per_rrid_lock() {
        let sess = session(Config::default());
        let rrid = "SUSE:Maintenance:1:1";
        seed_one_template(&sess, rrid).await;
        let registry = register_all();

        let _held = sess.lock_for(rrid).lock_owned().await;
        let lock = tokio::time::timeout(
            Duration::from_secs(2),
            sess.command_lock(&registry, "whoami", &[]),
        )
        .await
        .expect("whoami must not wait on the active template's per-RRID lock");
        assert!(
            matches!(lock, Ok(CommandLock::Shared(..))),
            "whoami takes no per-RRID lock"
        );
    }

    /// Both resolvers consult [`mtui_core::addresses_template`], so they
    /// cannot disagree: a session-level command records no job scope and
    /// takes no per-RRID lock.
    #[tokio::test]
    async fn job_and_command_resolvers_agree_for_session_level_commands() {
        let sess = session(Config::default());
        seed_one_template(&sess, "SUSE:Maintenance:1:1").await;
        let registry = register_all();
        for (name, argv) in session_level_cases() {
            assert_eq!(
                sess.resolve_call_scope(&registry, name, &argv).await,
                CallScope::None,
                "{name}: background scope must stay empty"
            );
            let lock = sess.command_lock(&registry, name, &argv).await;
            assert!(
                matches!(lock, Ok(CommandLock::Shared(..))),
                "{name}: foreground lock must take no per-RRID hold"
            );
        }
    }

    /// Loads one template and points the active pointer at it, so a
    /// `Scope::Single` command resolves to exactly one real RRID — the state in
    /// which the scoped arm would fork.
    async fn seed_one_template(sess: &McpSession, rrid: &str) {
        use mtui_testreport::{ObsReport, TestReport};
        use mtui_types::RequestReviewID;

        let mut guard = sess.session().lock().await;
        let mut report = ObsReport::new(guard.config.clone());
        report.base_mut().rrid = Some(RequestReviewID::parse(rrid).unwrap());
        guard.templates.add(Box::new(report));
        guard.templates.set_active(rrid);
    }

    /// With two templates loaded no read-only tool plans the gate exclusive,
    /// and a read fanning out over both plans both templates' locks, sorted.
    /// Kills: the read-only arm removed, and its keys left in load order.
    #[tokio::test]
    async fn no_read_only_command_plans_exclusive_with_two_templates_loaded() {
        let sess = session(test_config());
        // Loaded out of order, so only a sort yields [A, B].
        seed_one_template(&sess, RRID_B).await;
        seed_one_template(&sess, RRID_A).await;
        let registry = register_all();
        let mut checked = Vec::new();
        for name in registry.names() {
            let command = registry.get(name).expect("listed");
            if crate::deny::is_denied(name)
                || !crate::tools::is_read_only(name)
                || !addresses_template(command.as_ref())
            {
                continue;
            }
            let ticket = sess.locks.open_resolving(Caller::tool(name));
            let plan = sess
                .lock_plan(&ticket, &registry, name, &[])
                .await
                .expect(name);
            assert_ne!(plan, LockPlan::Exclusive, "{name}");
            if command.scope() == mtui_core::Scope::Fanout {
                let LockPlan::Templates(keys) = &plan else {
                    panic!("{name}: {plan:?}");
                };
                let keys: Vec<&str> = keys.iter().map(|k| k.key.as_str()).collect();
                assert_eq!(keys, [RRID_A, RRID_B], "{name}");
            }
            checked.push(name);
        }
        for name in [
            "list_locks",
            "report_check",
            "show_log",
            "list_hosts",
            "openqa_jobs",
            "list_metadata",
            "show_diff",
            "show_update_repos",
            "coverage",
        ] {
            assert!(checked.contains(&name), "{name} not checked: {checked:?}");
        }
    }

    /// Kills: the read-only condition dropped from the several-templates arm.
    #[tokio::test]
    async fn a_write_fanning_out_over_two_templates_still_plans_exclusive() {
        let sess = session(test_config());
        seed_one_template(&sess, RRID_A).await;
        seed_one_template(&sess, RRID_B).await;
        let registry = register_all();
        for name in ["check_hosts", "reload_openqa"] {
            let ticket = sess.locks.open_resolving(Caller::tool(name));
            let plan = sess.lock_plan(&ticket, &registry, name, &[]).await;
            assert_eq!(plan.expect(name), LockPlan::Exclusive, "{name}");
        }
    }

    /// A read-only fan-out that records the template each pass ran on.
    struct RecordingRead(Arc<StdMutex<Vec<String>>>);

    #[async_trait::async_trait]
    impl Command for RecordingRead {
        // The `list_` prefix makes it read-only.
        fn name(&self) -> &'static str {
            "list_record_probe"
        }

        fn scope(&self) -> mtui_core::Scope {
            mtui_core::Scope::Fanout
        }

        fn skip_hostless_templates(&self) -> bool {
            false
        }

        async fn call(
            &self,
            session: &mut Session,
            _args: &clap::ArgMatches,
        ) -> mtui_core::CommandResult {
            let rrid = session.templates.active_rrid().unwrap_or("").to_owned();
            self.0.lock().unwrap().push(rrid);
            Ok(())
        }
    }

    /// Waits until the lock view has a row that `row` selects.
    async fn await_row(sess: &McpSession, row: impl Fn(&serde_json::Value) -> bool) {
        for _ in 0..400 {
            if sess
                .lock_view()
                .as_array()
                .is_some_and(|rows| rows.iter().any(&row))
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("no such row: {}", sess.lock_view());
    }

    /// A read over two templates while a job runs on one waits for the job,
    /// holding the other template's lock meanwhile neither. Kills: the read
    /// planned exclusive (refused busy), the locks waited for in turn (A held
    /// all along), and the busy template skipped or claimed without its lock.
    #[tokio::test(start_paused = true)]
    async fn a_fan_out_read_waits_for_a_job_on_one_template_without_holding_the_other() {
        let sess = session(test_config());
        seed_one_template(&sess, RRID_A).await;
        seed_one_template(&sess, RRID_B).await;
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let mut registry = register_all();
        registry.register(Arc::new(Probe::timed(
            "park_probe",
            Duration::from_secs(600),
        )));
        registry.register(Arc::new(RecordingRead(Arc::clone(&seen))));
        let registry = Arc::new(registry);
        // B sorts after A, so a read waiting in turn would hold A meanwhile.
        let ids = sess
            .start_jobs(
                Arc::clone(&registry),
                "park_probe",
                vec!["-T".to_owned(), RRID_B.to_owned()],
            )
            .await
            .expect("start_jobs succeeds");
        await_row(&sess, |r| {
            r["job"] == ids[0].as_str() && r["state"] == "holding"
        })
        .await;
        let started = tokio::time::Instant::now();

        let read = tokio::spawn({
            let (sess, registry) = (Arc::clone(&sess), Arc::clone(&registry));
            async move { sess.run_command(&registry, "list_record_probe", &[]).await }
        });
        await_row(&sess, |r| {
            r["tool"] == "list_record_probe"
                && r["state"] == "waiting_template"
                && r["rrid"] == RRID_B
        })
        .await;
        assert!(!read.is_finished(), "the read did not wait for the job");
        let before = tokio::time::Instant::now();
        assert!(completes(sess.scoped_lock(Some(RRID_A))).await, "A is held");
        assert_eq!(before.elapsed(), Duration::ZERO);

        read.await.expect("read ran").expect("the read succeeds");
        assert_eq!(*seen.lock().unwrap(), [RRID_A, RRID_B]);
        assert!(
            started.elapsed() >= Duration::from_secs(590),
            "{:?}",
            started.elapsed()
        );
    }

    /// Kills: an unresolved call planned exclusive, which a running job refuses.
    #[tokio::test(start_paused = true)]
    async fn a_read_naming_an_unloaded_template_fails_at_once_while_a_background_job_runs() {
        let sess = session(test_config());
        seed_one_template(&sess, RRID_A).await;
        let registry = registry_with(Probe::forever("park_probe"));
        let ids = sess
            .start_jobs(Arc::clone(&registry), "park_probe", Vec::new())
            .await
            .expect("start_jobs succeeds");
        await_row(&sess, |r| {
            r["job"] == ids[0].as_str() && r["state"] == "holding"
        })
        .await;

        let before = tokio::time::Instant::now();
        let refused = sess
            .run_command(
                &registry,
                "openqa_jobs",
                &["-T".to_owned(), "SUSE:Maintenance:9:9".to_owned()],
            )
            .await
            .expect_err("not loaded");
        assert_eq!(before.elapsed(), Duration::ZERO);
        assert_eq!(refused.exit_code, 1);
        assert!(
            refused
                .stderr
                .contains("Template not loaded: SUSE:Maintenance:9:9")
                && !refused.stderr.contains("session busy"),
            "{}",
            refused.stderr
        );
        sess.job_cancel(&ids[0]).await.expect("cancel answers");
    }

    /// A call whose template does not resolve fails at once rather than
    /// yielding to a waiting exclusive call. Kills: such a call taking the
    /// gate shared (it would wait the whole yield budget) or exclusive.
    #[tokio::test(start_paused = true)]
    async fn an_unresolved_call_does_not_yield_to_a_waiting_exclusive_call() {
        let sess = session(test_config());
        seed_one_template(&sess, RRID_A).await;
        seed_one_template(&sess, RRID_B).await;
        let registry = Arc::new(register_all());
        let held = sess.scoped_lock(Some(RRID_A)).await;
        let unload = tokio::spawn({
            let (sess, registry) = (Arc::clone(&sess), Arc::clone(&registry));
            async move {
                sess.run_command(&registry, "unload", &[RRID_B.to_owned()])
                    .await
            }
        });
        sess.await_exclusive_waiter().await;

        let before = tokio::time::Instant::now();
        let refused = sess
            .run_command(&registry, "run", &["true".to_owned()])
            .await
            .expect_err("ambiguous");
        assert_eq!(before.elapsed(), Duration::ZERO);
        assert_eq!(refused.exit_code, 1);
        assert!(
            refused
                .stderr
                .starts_with("more than one template is loaded ("),
            "{}",
            refused.stderr
        );
        assert!(!unload.is_finished(), "the unload stopped waiting");
        drop(held);
        unload.await.expect("unload ran").expect("unload succeeds");
    }

    /// A read waiting on its templates' locks retries when the loaded set
    /// changes under it, and holds the new set's locks once it runs. Kills:
    /// the re-check under the session mutex removed, or comparing only the
    /// count or the first key of the templates.
    #[tokio::test(start_paused = true)]
    async fn a_read_over_several_templates_retries_when_a_template_loads_while_it_waits() {
        const RRID_C: &str = "SUSE:Maintenance:3:3";
        let sess = session(test_config());
        seed_one_template(&sess, RRID_A).await;
        seed_one_template(&sess, RRID_B).await;
        let registry = Arc::new(register_all());
        let b = sess.lock_for(RRID_B).lock_owned().await;
        let read = tokio::spawn({
            let (sess, registry) = (Arc::clone(&sess), Arc::clone(&registry));
            async move { sess.command_lock(&registry, "list_hosts", &[]).await }
        });
        await_row(&sess, |r| {
            r["state"] == "waiting_template" && r["rrid"] == RRID_B
        })
        .await;
        // Same count and first key as the planned [A, B].
        {
            let mut guard = sess.session().lock().await;
            guard.templates.remove(RRID_B).await.expect("B unloads");
        }
        seed_one_template(&sess, RRID_C).await;
        let c = sess.lock_for(RRID_C).lock_owned().await;
        drop(b);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!read.is_finished(), "it ran without C's lock");

        drop(c);
        let lock = read.await.expect("read ran").expect("a hold");
        assert!(matches!(lock, CommandLock::Scoped { .. }));
        let view = sess.lock_view();
        let rows: Vec<_> = view
            .as_array()
            .expect("rows")
            .iter()
            .map(|r| (r["rrid"].clone(), r["state"].clone()))
            .collect();
        assert_eq!(
            rows,
            [
                (serde_json::json!(RRID_A), serde_json::json!("holding")),
                (serde_json::json!(RRID_C), serde_json::json!("holding"))
            ],
            "{view}"
        );
    }

    /// An unresolved plan is checked again under the session mutex before
    /// the call forks with no lock. Kills: the ungated arm forking without
    /// re-planning, so a template loaded meanwhile runs without its lock.
    #[tokio::test(start_paused = true)]
    async fn the_unresolved_plan_is_rechecked_before_its_ungated_fork() {
        const RRID_C: &str = "SUSE:Maintenance:3:3";
        let sess = session(test_config());
        seed_one_template(&sess, RRID_A).await;
        let registry = Arc::new(register_all());
        let held: Arc<StdMutex<Option<OwnedMutexGuard<()>>>> = Arc::new(StdMutex::new(None));
        let fired = Arc::new(AtomicBool::new(false));
        *sess.plan_hook.lock().unwrap() = Some(Arc::new({
            let (weak, held, fired) =
                (Arc::downgrade(&sess), Arc::clone(&held), Arc::clone(&fired));
            move || {
                let (weak, held, fired) = (weak.clone(), Arc::clone(&held), Arc::clone(&fired));
                Box::pin(async move {
                    if fired.swap(true, Ordering::SeqCst) {
                        return;
                    }
                    let sess = weak.upgrade().expect("the session outlives its call");
                    seed_one_template(&sess, RRID_C).await;
                    let c = sess.lock_for(RRID_C).lock_owned().await;
                    *held.lock().unwrap() = Some(c);
                })
            }
        }));
        let argv = vec!["-T".to_owned(), RRID_C.to_owned()];
        let call = tokio::spawn({
            let (sess, registry) = (Arc::clone(&sess), Arc::clone(&registry));
            async move { sess.command_lock(&registry, "list_hosts", &argv).await }
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(fired.load(Ordering::SeqCst), "fixture: the hook ran");
        assert!(!call.is_finished(), "it ran without C's lock");

        drop(held.lock().unwrap().take());
        let lock = call.await.expect("call ran").expect("a hold");
        assert!(matches!(lock, CommandLock::Scoped { .. }));
    }

    /// An unresolved call is listed holding, with no gate. Kills: the
    /// ungated arm not advancing its ticket to holding.
    #[tokio::test(start_paused = true)]
    async fn an_unresolved_call_is_listed_holding_no_gate() {
        let sess = session(test_config());
        seed_one_template(&sess, RRID_A).await;
        let registry = register_all();
        let argv = ["-T".to_owned(), "SUSE:Maintenance:9:9".to_owned()];
        let lock = sess
            .command_lock(&registry, "openqa_jobs", &argv)
            .await
            .expect("a hold");
        assert!(matches!(lock, CommandLock::Ungated(..)));
        let view = sess.lock_view();
        let row = &view.as_array().expect("rows")[0];
        assert_eq!(
            (&row["tool"], &row["state"], &row["gate"]),
            (
                &serde_json::json!("openqa_jobs"),
                &serde_json::json!("holding"),
                &serde_json::Value::Null
            ),
            "{view}"
        );
    }

    /// Holds `rrid`'s lock for 10 s at a time, `gap` apart, from `offset` on.
    fn churn(
        sess: &Arc<McpSession>,
        rrid: &'static str,
        offset: Duration,
        gap: Duration,
    ) -> JoinHandle<()> {
        let sess = Arc::clone(sess);
        tokio::spawn(async move {
            tokio::time::sleep(offset).await;
            loop {
                let held = sess.lock_for(rrid).lock_owned().await;
                tokio::time::sleep(Duration::from_secs(10)).await;
                drop(held);
                tokio::time::sleep(gap).await;
            }
        })
    }

    /// How long a read over [A, B] takes while each is held in turn, `gap`
    /// apart and offset by 5 s, or `None` past `bound`.
    async fn read_over_churned_templates(gap: Duration, bound: Duration) -> Option<Duration> {
        let sess = session(test_config());
        seed_one_template(&sess, RRID_A).await;
        seed_one_template(&sess, RRID_B).await;
        let registry = register_all();
        let a = churn(&sess, RRID_A, Duration::ZERO, gap);
        let b = churn(&sess, RRID_B, Duration::from_secs(5), gap);
        tokio::time::sleep(Duration::from_millis(1)).await;
        let started = tokio::time::Instant::now();
        let took = tokio::time::timeout(bound, sess.command_lock(&registry, "list_hosts", &[]))
            .await
            .ok()
            .map(|lock| {
                assert!(matches!(lock, Ok(CommandLock::Scoped { .. })));
                started.elapsed()
            });
        a.abort();
        b.abort();
        took
    }

    /// A read over two templates never both free at once still runs, within
    /// its window and one hold. Kills: the rounds retried with no bound.
    #[tokio::test(start_paused = true)]
    async fn a_read_over_templates_busy_in_turn_runs_once_its_window_is_spent() {
        let bound = GATE_EXCLUSIVE_WAIT + Duration::from_secs(10);
        let took = read_over_churned_templates(Duration::from_millis(1), bound).await;
        assert!(took.is_some(), "still waiting after {bound:?}");
    }

    /// Control: with a gap in which both are free the read runs inside its
    /// window, so the probe above can complete only through the fallback.
    #[tokio::test(start_paused = true)]
    async fn a_read_over_templates_free_together_runs_within_its_window() {
        let took = read_over_churned_templates(Duration::from_secs(20), GATE_EXCLUSIVE_WAIT)
            .await
            .expect("it runs");
        assert!(took < GATE_EXCLUSIVE_WAIT, "{took:?}");
    }

    /// A read over two templates waiting for a long job on one leaves the
    /// other free past its window too. Kills: the lone wait bounded by the
    /// window, and the fallback taken without a failed round.
    #[tokio::test(start_paused = true)]
    async fn a_read_waiting_for_a_long_job_holds_no_template_past_its_window() {
        let sess = session(test_config());
        seed_one_template(&sess, RRID_A).await;
        seed_one_template(&sess, RRID_B).await;
        let registry = registry_with(Probe::timed("park_probe", Duration::from_secs(600)));
        let ids = sess
            .start_jobs(
                Arc::clone(&registry),
                "park_probe",
                vec!["-T".to_owned(), RRID_B.to_owned()],
            )
            .await
            .expect("start_jobs succeeds");
        await_row(&sess, |r| {
            r["job"] == ids[0].as_str() && r["state"] == "holding"
        })
        .await;
        let started = tokio::time::Instant::now();
        let read = tokio::spawn({
            let (sess, registry) = (Arc::clone(&sess), Arc::clone(&registry));
            async move { sess.command_lock(&registry, "list_hosts", &[]).await }
        });
        for at in [70, 370] {
            tokio::time::sleep_until(started + Duration::from_secs(at)).await;
            assert!(!read.is_finished(), "it ran during the job");
            let before = tokio::time::Instant::now();
            assert!(
                completes(sess.scoped_lock(Some(RRID_A))).await,
                "A held at {at}s"
            );
            assert_eq!(before.elapsed(), Duration::ZERO);
        }
        let lock = read.await.expect("read ran").expect("a hold");
        assert!(matches!(lock, CommandLock::Scoped { .. }));
        assert!(started.elapsed() >= Duration::from_secs(590));
    }

    /// A read whose round fails past its window waits in sorted order and
    /// is listed holding what it took. Kills: no fallback, and the held
    /// template left off the view and `template_holders`.
    #[tokio::test(start_paused = true)]
    async fn a_read_in_its_fallback_is_listed_holding_the_templates_it_took() {
        let sess = session(test_config());
        seed_one_template(&sess, RRID_A).await;
        seed_one_template(&sess, RRID_B).await;
        let registry = Arc::new(register_all());
        let a = sess.lock_for(RRID_A).lock_owned().await;
        let read = tokio::spawn({
            let (sess, registry) = (Arc::clone(&sess), Arc::clone(&registry));
            async move { sess.command_lock(&registry, "list_hosts", &[]).await }
        });
        tokio::time::sleep(GATE_EXCLUSIVE_WAIT + Duration::from_secs(5)).await;
        let b = sess.lock_for(RRID_B).lock_owned().await;
        drop(a);
        await_row(&sess, |r| {
            r["tool"] == "list_hosts" && r["rrid"] == RRID_A && r["state"] == "holding"
        })
        .await;
        let view = sess.lock_view();
        assert!(
            view.as_array()
                .expect("rows")
                .iter()
                .any(|r| r["tool"] == "list_hosts"
                    && r["rrid"] == RRID_B
                    && r["state"] == "waiting_template"),
            "{view}"
        );
        let holders = sess
            .locks
            .template_holders(RRID_A, None)
            .expect("A's holder is named");
        assert!(holders.starts_with("list_hosts ("), "{holders}");
        assert!(!completes(sess.scoped_lock(Some(RRID_A))).await, "A free");

        drop(b);
        let lock = read.await.expect("read ran").expect("a hold");
        assert!(matches!(lock, CommandLock::Scoped { .. }));
    }

    /// A read over two templates takes the gate shared: it waits out an
    /// exclusive hold. Kills: the gate skipped for several templates.
    #[tokio::test(start_paused = true)]
    async fn a_read_over_several_templates_waits_out_an_exclusive_hold() {
        let sess = session(test_config());
        seed_one_template(&sess, RRID_A).await;
        seed_one_template(&sess, RRID_B).await;
        let registry = Arc::new(register_all());
        let exclusive = sess.raw_gate_exclusive().await;
        let read = tokio::spawn({
            let (sess, registry) = (Arc::clone(&sess), Arc::clone(&registry));
            async move { sess.command_lock(&registry, "list_hosts", &[]).await }
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!read.is_finished(), "it ran beside an exclusive hold");
        drop(exclusive);
        let lock = read.await.expect("read ran").expect("a hold");
        assert!(matches!(lock, CommandLock::Scoped { .. }));
    }

    /// A read over two templates yields to an exclusive call filed before
    /// it. Kills: the gate taken without the yield, or skipped.
    #[tokio::test(start_paused = true)]
    async fn a_read_over_several_templates_yields_to_an_earlier_exclusive_call() {
        let sess = session(test_config());
        seed_one_template(&sess, RRID_A).await;
        seed_one_template(&sess, RRID_B).await;
        let registry = Arc::new(register_all());
        let shared = sess.raw_gate_shared().await;
        let exclusive = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move { sess.exclusive_lock().await }
        });
        sess.await_exclusive_waiter().await;
        let read = tokio::spawn({
            let (sess, registry) = (Arc::clone(&sess), Arc::clone(&registry));
            async move { sess.command_lock(&registry, "list_hosts", &[]).await }
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!read.is_finished(), "it overtook the exclusive call");

        drop(shared);
        let exclusive = exclusive.await.expect("exclusive ran").expect("a hold");
        assert!(!read.is_finished(), "it ran beside the exclusive hold");
        drop(exclusive);
        let lock = read.await.expect("read ran").expect("a hold");
        assert!(matches!(lock, CommandLock::Scoped { .. }));
    }

    const UNLOADED: &str = "SUSE:SLFO:1.2:5";

    /// A wiremock TeReGen answering `UNLOADED`'s checker lookup with no runs.
    async fn checkers_server() -> wiremock::MockServer {
        use wiremock::matchers::{method, path};
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(method("GET"))
            .and(path(format!("/reports/{UNLOADED}/checkers")))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"checkers": []})),
            )
            .mount(&server)
            .await;
        server
    }

    fn rrid_argv(rrid: &str) -> Vec<String> {
        vec!["--rrid".to_owned(), rrid.to_owned()]
    }

    /// `checkers --rrid` reads an update it does not load: with one or two
    /// templates loaded it takes no template lock (a fan-out resolution would
    /// take the per-RRID lock, or the gate exclusive), and its scope is the
    /// canonical RRID it reads.
    #[tokio::test]
    async fn checkers_rrid_takes_no_template_lock_and_is_scoped_to_its_rrid() {
        let sess = session(Config::default());
        seed_one_template(&sess, RRID_A).await;
        let registry = register_all();
        let _held = sess.lock_for(RRID_A).lock_owned().await;

        let lock = tokio::time::timeout(
            Duration::from_secs(2),
            sess.command_lock(&registry, "checkers", &rrid_argv("S:S:1.2:5")),
        )
        .await
        .expect("must not wait on the loaded template's lock");
        assert!(matches!(lock, Ok(CommandLock::Shared(..))));
        drop(lock);
        assert_eq!(
            sess.resolve_call_scope(&registry, "checkers", &rrid_argv("S:S:1.2:5"))
                .await,
            CallScope::Unloaded(UNLOADED.to_owned())
        );

        seed_one_template(&sess, RRID_B).await;
        let lock = sess
            .command_lock(&registry, "checkers", &rrid_argv(UNLOADED))
            .await;
        assert!(
            matches!(lock, Ok(CommandLock::Shared(..))),
            "not exclusive with two loaded"
        );
    }

    /// End to end over the MCP dispatch: nothing loaded, and a loaded template
    /// whose lock another call holds — the read neither loads nor waits.
    #[tokio::test]
    async fn checkers_rrid_runs_over_mcp_with_nothing_or_a_busy_template_loaded() {
        let server = checkers_server().await;
        let mut config = Config::default();
        config.teregen_api = server.uri();
        let registry = register_all();

        let sess = session(config.clone());
        let out = sess
            .run_command(&registry, "checkers", &rrid_argv(UNLOADED))
            .await
            .expect("nothing loaded");
        assert!(
            out.contains(&format!("No checker results for {UNLOADED}")),
            "{out}"
        );
        assert!(sess.session().lock().await.templates.rrids().is_empty());

        let sess = session(config);
        seed_one_template(&sess, RRID_A).await;
        let _held = sess.lock_for(RRID_A).lock_owned().await;
        let out = tokio::time::timeout(
            Duration::from_secs(10),
            sess.run_command(&registry, "checkers", &rrid_argv(UNLOADED)),
        )
        .await
        .expect("must not wait on the busy template")
        .expect("busy template loaded");
        assert!(
            out.contains(&format!("No checker results for {UNLOADED}")),
            "{out}"
        );
        assert!(!out.contains("==="), "no fan-out banner: {out}");
        assert_eq!(sess.session().lock().await.templates.rrids(), [RRID_A]);
    }

    /// The audit record names the RRID read.
    #[test]
    fn an_unloaded_scope_records_its_rrid() {
        assert_eq!(CallScope::Unloaded(UNLOADED.to_owned()).rrids(), [UNLOADED]);
    }

    /// A canonical-session command takes the gate *exclusive* even when one
    /// template is loaded and `resolve_command_templates` would give one RRID,
    /// because its mutation must not land on a discarded fork. A content command
    /// on that template still takes the scoped path.
    #[tokio::test]
    async fn command_lock_canonical_session_command_is_exclusive_even_when_scoped() {
        let sess = session(Config::default());
        let rrid = "SUSE:Maintenance:1:1";
        seed_one_template(&sess, rrid).await;
        let registry = register_all();

        let canonical = sess
            .command_lock(&registry, "load_template", &[rrid.to_owned()])
            .await;
        assert!(
            matches!(canonical, Ok(CommandLock::Exclusive(..))),
            "a canonical-session command must take the exclusive gate"
        );
        drop(canonical);

        let scoped = sess
            .command_lock(&registry, "list_hosts", &["-T".to_owned(), rrid.to_owned()])
            .await;
        assert!(
            matches!(scoped, Ok(CommandLock::Scoped { .. })),
            "content command on one template stays on the scoped path"
        );
    }

    /// `config` resolves to one real RRID once a template is loaded, but must
    /// still take the exclusive gate: its write lands on `Session::config`, which
    /// a fork clones by value (#523).
    #[tokio::test]
    async fn command_lock_config_set_is_exclusive_with_a_template_loaded() {
        let sess = session(Config::default());
        seed_one_template(&sess, "SUSE:Maintenance:1:1").await;
        let registry = register_all();

        let lock = sess
            .command_lock(
                &registry,
                "config",
                &["set".to_owned(), "session_user".to_owned(), "x".to_owned()],
            )
            .await;
        assert!(
            matches!(lock, Ok(CommandLock::Exclusive(..))),
            "config set must not be dispatched on a per-call fork"
        );
    }

    /// The other half of the argv-aware predicate: `config_show` and `config_set`
    /// are one registry command, and the read-only one must stay off the
    /// exclusive gate — it is writer-preference, so serialising a diagnostic
    /// there would park it behind every background job (#523). It takes the
    /// session-level shared hold instead of a per-RRID one (#603).
    #[tokio::test]
    async fn command_lock_config_show_takes_no_per_rrid_lock() {
        let sess = session(Config::default());
        seed_one_template(&sess, "SUSE:Maintenance:1:1").await;
        let registry = register_all();

        let lock = sess
            .command_lock(&registry, "config", &["show".to_owned()])
            .await;
        assert!(
            matches!(lock, Ok(CommandLock::Shared(..))),
            "a read-only config call must take neither the exclusive gate nor a per-RRID lock"
        );
    }

    /// `set_log_level` addresses no template but mutates the session's log
    /// sink, which a fork drops: it must take the exclusive gate so the write
    /// lands on the canonical session (#613).
    #[tokio::test]
    async fn command_lock_set_log_level_is_exclusive() {
        let sess = session(Config::default());
        seed_one_template(&sess, "SUSE:Maintenance:1:1").await;
        let registry = register_all();

        let lock = sess
            .command_lock(&registry, "set_log_level", &["debug".to_owned()])
            .await;
        assert!(
            matches!(lock, Ok(CommandLock::Exclusive(..))),
            "set_log_level must not be dispatched on a per-call fork"
        );
    }

    /// The effect, asserted on the **canonical** session rather than the reply:
    /// a forked dispatch would print the same success line while dropping the
    /// sink write, so only the sink firing pins the exclusive path (#613).
    #[tokio::test]
    async fn set_log_level_mutates_the_canonical_session() {
        use mtui_core::LogLevel;

        let sess = session(Config::default());
        seed_one_template(&sess, "SUSE:Maintenance:1:1").await;
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let sink_seen = Arc::clone(&seen);
        sess.session()
            .lock()
            .await
            .set_log_level_sink(Box::new(move |lvl| {
                sink_seen.lock().unwrap().push(lvl);
            }));
        let registry = register_all();

        sess.run_command(&registry, "set_log_level", &["warning".to_owned()])
            .await
            .expect("set_log_level succeeds");

        assert_eq!(
            *seen.lock().unwrap(),
            vec![LogLevel::Warning],
            "the sink write must survive the call"
        );
    }

    /// A slow session-level dispatch must not hold the canonical session mutex:
    /// while the probe is parked mid-dispatch, a scoped resolve (which locks
    /// the session to read argv scope) still acquires promptly instead of
    /// serialising behind e.g. `updates` network I/O (#613).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shared_dispatch_releases_the_session_mutex() {
        use mtui_core::{Command, CommandResult, Scope};

        /// A session-level command that parks mid-dispatch until released.
        struct SharedPark {
            entered: StdMutex<Option<tokio::sync::oneshot::Sender<()>>>,
            release: StdMutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        }
        #[async_trait::async_trait]
        impl Command for SharedPark {
            fn name(&self) -> &'static str {
                "shared_park_probe"
            }
            fn scope(&self) -> Scope {
                Scope::Single
            }
            fn reads_resolved_report(&self) -> bool {
                false
            }
            async fn call(&self, session: &mut Session, _args: &clap::ArgMatches) -> CommandResult {
                if let Some(tx) = self.entered.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let release = self
                    .release
                    .lock()
                    .unwrap()
                    .take()
                    .expect("single dispatch");
                release
                    .await
                    .map_err(|_| CommandError::Other("release channel dropped".to_owned()))?;
                session.display.println("parked");
                Ok(())
            }
        }

        let sess = session(Config::default());
        seed_one_template(&sess, "SUSE:Maintenance:1:1").await;
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let mut registry = register_all();
        registry.register(Arc::new(SharedPark {
            entered: StdMutex::new(Some(entered_tx)),
            release: StdMutex::new(Some(release_rx)),
        }));
        let registry = Arc::new(registry);

        let call = tokio::spawn({
            let sess = Arc::clone(&sess);
            let registry = Arc::clone(&registry);
            async move { sess.run_command(&registry, "shared_park_probe", &[]).await }
        });
        tokio::time::timeout(Duration::from_secs(5), entered_rx)
            .await
            .expect("probe must reach its body")
            .expect("probe must signal entry");

        // The mutex the old canonical dispatch held across the whole body.
        assert!(
            sess.session().try_lock().is_ok(),
            "a parked session-level dispatch must not hold the session mutex"
        );
        // The resolve a concurrent template-addressing command blocks on.
        let _resolve = tokio::time::timeout(
            Duration::from_secs(5),
            sess.command_lock(&registry, "list_hosts", &[]),
        )
        .await
        .expect("a scoped resolve must not wait on a parked session-level call");

        let _ = release_tx.send(());
        call.await
            .expect("spawned task did not panic")
            .expect("probe succeeds after release");
    }

    /// The effect, asserted on the **canonical** session rather than the reply:
    /// the tool answered `option: session_user set to value : forked` while
    /// changing nothing, so a reply assertion passes vacuously and a lock-shape
    /// one would go green again if the arms were merely restructured (#523).
    #[tokio::test]
    async fn config_set_with_a_template_loaded_mutates_the_canonical_session() {
        let mut config = Config::default();
        config.session_user = "before".to_owned();
        let sess = session(config);
        seed_one_template(&sess, "SUSE:Maintenance:1:1").await;
        let registry = register_all();

        sess.run_command(
            &registry,
            "config",
            &[
                "set".to_owned(),
                "session_user".to_owned(),
                "forked".to_owned(),
            ],
        )
        .await
        .expect("config set succeeds");

        assert_eq!(
            sess.session().lock().await.config.session_user,
            "forked",
            "the write must survive the call"
        );
    }

    /// The half that already worked at this layer: with nothing loaded the call
    /// resolves to no real RRID and takes the exclusive arm anyway. Guards
    /// against a fix that only moves the state-dependence around.
    #[tokio::test]
    async fn config_set_with_nothing_loaded_mutates_the_canonical_session() {
        let mut config = Config::default();
        config.session_user = "before".to_owned();
        let sess = session(config);
        let registry = register_all();

        sess.run_command(
            &registry,
            "config",
            &[
                "set".to_owned(),
                "session_user".to_owned(),
                "unforked".to_owned(),
            ],
        )
        .await
        .expect("config set succeeds");

        assert_eq!(sess.session().lock().await.config.session_user, "unforked");
    }

    /// Cancelling a *finished* job succeeds as a no-op and does not rewrite it.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn job_cancel_finished_job_is_noop() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let config = test_config();
        let sess = session(config);
        let registry = Arc::new(register_all());

        let job_id = sess
            .start_job(Arc::clone(&registry), "whoami", Vec::new())
            .expect("start_job succeeds");
        for _ in 0..500 {
            if sess
                .job_status_wait(&job_id, Duration::ZERO)
                .await
                .unwrap()
                .state
                != JobState::Running
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(
            sess.job_status_wait(&job_id, Duration::ZERO)
                .await
                .unwrap()
                .state,
            JobState::Done
        );

        let msg = sess.job_cancel(&job_id).await.expect("cancel is a no-op");
        assert_eq!(msg, format!("job {job_id} already done; nothing to cancel"));
        // Not rewritten to Cancelled, and the result survives.
        assert_eq!(
            sess.job_status_wait(&job_id, Duration::ZERO)
                .await
                .unwrap()
                .state,
            JobState::Done
        );
        assert!(
            sess.job_result_wait(&job_id, Duration::ZERO).await.is_ok(),
            "result survives the no-op"
        );
    }

    /// A body watching the cancellation seam settles inside the grace window:
    /// `job_cancel` reports a plain (cooperative) cancel, not a forced abort.
    #[tokio::test]
    async fn job_cancel_cooperative_body_settles_within_grace() {
        use clap::ArgMatches;
        use mtui_core::{Command, CommandResult, Scope};

        // Signals once the body is parked on the seam, so the cancel is issued
        // only after the dispatch is genuinely mid-flight.
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();

        struct Cooperative(StdMutex<Option<tokio::sync::oneshot::Sender<()>>>);
        #[async_trait::async_trait]
        impl Command for Cooperative {
            fn name(&self) -> &'static str {
                "cooperative_probe"
            }
            fn scope(&self) -> Scope {
                Scope::Fanout
            }
            async fn call(&self, session: &mut Session, _args: &ArgMatches) -> CommandResult {
                if let Some(tx) = self.0.lock().expect("probe channel poisoned").take() {
                    let _ = tx.send(());
                }
                // Unwinds the moment job_cancel fires, inside CANCEL_GRACE.
                session.cancel_token().cancelled().await;
                Err(CommandError::Cancelled(String::new()))
            }
        }

        let sess = session(Config::default());
        let mut registry = register_all();
        registry.register(Arc::new(Cooperative(StdMutex::new(Some(started_tx)))));

        let job_id = sess
            .start_job(Arc::new(registry), "cooperative_probe", Vec::new())
            .expect("start_job succeeds");
        started_rx.await.expect("probe body started");

        let before = Instant::now();
        let msg = sess.job_cancel(&job_id).await.expect("cancel succeeds");
        // The body observed the token, so no forced abort, and the whole cancel
        // settles well inside the grace window.
        assert_eq!(msg, format!("cancelled job {job_id}"));
        assert!(
            before.elapsed() < CANCEL_GRACE,
            "cooperative cancel must not burn the grace: {:?}",
            before.elapsed()
        );
        assert_eq!(
            sess.job_status_wait(&job_id, Duration::ZERO)
                .await
                .unwrap()
                .state,
            JobState::Cancelled
        );
    }

    /// Prints, signals its start, waits for the cancel and one `gate` permit,
    /// then returns `Ok`, or a cancelled error when `fails`.
    struct SettlesOnCancel {
        started: StdMutex<Option<tokio::sync::oneshot::Sender<()>>>,
        gate: Arc<tokio::sync::Semaphore>,
        fails: bool,
    }

    #[async_trait::async_trait]
    impl mtui_core::Command for SettlesOnCancel {
        fn name(&self) -> &'static str {
            "settles_on_cancel_probe"
        }
        fn scope(&self) -> mtui_core::Scope {
            mtui_core::Scope::Fanout
        }
        async fn call(
            &self,
            session: &mut Session,
            _args: &clap::ArgMatches,
        ) -> mtui_core::CommandResult {
            session.display.println("update completed on host-alpha");
            if let Some(tx) = self.started.lock().expect("probe poisoned").take() {
                let _ = tx.send(());
            }
            session.cancel_token().cancelled().await;
            let _permit = self.gate.acquire().await.expect("gate not closed");
            if self.fails {
                return Err(CommandError::Cancelled("stopped after step 1".to_owned()));
            }
            Ok(())
        }
    }

    /// An audited session with one running [`SettlesOnCancel`] job.
    async fn settling_job(
        permits: usize,
        fails: bool,
    ) -> (
        Arc<McpSession>,
        String,
        Arc<tokio::sync::Semaphore>,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = Config::default();
        config.mcp_audit_log = Some(dir.path().join("audit.jsonl"));
        let sess = session(config);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let gate = Arc::new(tokio::sync::Semaphore::new(permits));
        let mut registry = register_all();
        registry.register(Arc::new(SettlesOnCancel {
            started: StdMutex::new(Some(started_tx)),
            gate: Arc::clone(&gate),
            fails,
        }));
        let job_id = sess
            .start_job(Arc::new(registry), "settles_on_cancel_probe", Vec::new())
            .expect("start_job succeeds");
        started_rx.await.expect("probe body started");
        (sess, job_id, gate, dir)
    }

    /// `job_state` and `outcome` of the one terminal audit record in `dir`.
    fn terminal_verdict(dir: &tempfile::TempDir) -> (String, String) {
        let text = std::fs::read_to_string(dir.path().join("audit.jsonl")).expect("sink readable");
        let terminal: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("one object per line"))
            .filter(|record: &serde_json::Value| record["event"] == "terminal")
            .collect();
        assert_eq!(terminal.len(), 1, "one terminal record: {text}");
        let field = |key: &str| terminal[0][key].as_str().expect("a string").to_owned();
        (field("job_state"), field("outcome"))
    }

    /// A body that returns `Ok` within the grace ends its job `done` with its
    /// output, and the reply, the parked waiter and the audit record agree.
    #[tokio::test]
    async fn job_cancel_keeps_the_verdict_of_a_job_that_finishes_within_grace() {
        let (sess, job_id, _gate, dir) = settling_job(1, false).await;
        let waiter = tokio::spawn({
            let (sess, job_id) = (Arc::clone(&sess), job_id.clone());
            async move { sess.job_result_wait(&job_id, Duration::from_secs(60)).await }
        });
        tokio::task::yield_now().await;

        let msg = sess.job_cancel(&job_id).await.expect("cancel answers");

        let out = sess
            .job_result_wait(&job_id, Duration::ZERO)
            .await
            .expect("the command's own success is the job's verdict");
        assert_eq!(out.trim_end(), "update completed on host-alpha");
        assert_eq!(
            waiter.await.expect("waiter joins").expect("same verdict"),
            out
        );
        assert_eq!(
            msg,
            format!("job {job_id} ended done, not cancelled; job_result has its output")
        );
        assert_eq!(
            sess.job_cancel(&job_id).await.expect("a no-op"),
            format!("job {job_id} already done; nothing to cancel")
        );
        assert_eq!(terminal_verdict(&dir), ("done".to_owned(), "ok".to_owned()));
    }

    /// Until its job settles, a cancel leaves it `running`: no client sees a
    /// terminal state that changes later, and a second cancel claims nothing.
    #[tokio::test(start_paused = true)]
    async fn a_job_being_cancelled_stays_running_until_it_settles() {
        let (sess, job_id, gate, dir) = settling_job(0, false).await;
        let cancel = tokio::spawn({
            let (sess, job_id) = (Arc::clone(&sess), job_id.clone());
            async move { sess.job_cancel(&job_id).await }
        });
        tokio::task::yield_now().await;

        let state = |sess: Arc<McpSession>, id: String| async move {
            let view = sess.job_status_wait(&id, Duration::ZERO).await;
            view.expect("job exists").state
        };
        assert_eq!(
            state(Arc::clone(&sess), job_id.clone()).await,
            JobState::Running
        );
        assert_eq!(
            sess.job_cancel(&job_id).await.expect("cancel answers"),
            format!("job {job_id} is already being cancelled")
        );

        gate.add_permits(1);
        let msg = cancel.await.expect("joins").expect("cancel answers");
        assert!(msg.contains("ended done"), "{msg}");
        assert_eq!(
            state(Arc::clone(&sess), job_id.clone()).await,
            JobState::Done
        );
        assert_eq!(terminal_verdict(&dir), ("done".to_owned(), "ok".to_owned()));
    }

    /// A cooperative stop stays `cancelled`, and a parked waiter gets the
    /// detail and the partial output with the wake-up.
    #[tokio::test]
    async fn job_cancel_wakes_a_result_waiter_with_the_stop_detail() {
        let (sess, job_id, _gate, dir) = settling_job(1, true).await;
        let waiter = tokio::spawn({
            let (sess, job_id) = (Arc::clone(&sess), job_id.clone());
            async move { sess.job_result_wait(&job_id, Duration::from_secs(60)).await }
        });
        tokio::task::yield_now().await;

        let msg = sess.job_cancel(&job_id).await.expect("cancel answers");

        assert_eq!(msg, format!("cancelled job {job_id}"));
        let err = waiter
            .await
            .expect("waiter joins")
            .expect_err("a cancelled job raises");
        assert!(
            err.stderr
                .starts_with(&format!("job {job_id} was cancelled: "))
                && err.stderr.contains("stopped after step 1"),
            "{err:?}"
        );
        assert_eq!(err.stdout.trim_end(), "update completed on host-alpha");
        assert_eq!(
            terminal_verdict(&dir),
            ("cancelled".to_owned(), "error".to_owned())
        );
    }

    /// A job that outlasts the grace is `cancelled` for good, also for a waiter
    /// parked since before the cancel.
    #[tokio::test(start_paused = true)]
    async fn a_forced_abort_wakes_a_waiter_as_cancelled() {
        let (sess, job_id, gate, dir) = settling_job(0, false).await;
        let waiter = tokio::spawn({
            let (sess, job_id) = (Arc::clone(&sess), job_id.clone());
            async move { sess.job_status_wait(&job_id, Duration::from_secs(60)).await }
        });
        tokio::task::yield_now().await;

        let msg = sess.job_cancel(&job_id).await.expect("cancel answers");
        gate.add_permits(1);

        assert!(msg.contains("forced abort"), "{msg}");
        let view = waiter.await.expect("waiter joins").expect("job exists");
        assert_eq!(view.state, JobState::Cancelled);
        let err = sess
            .job_result_wait(&job_id, Duration::ZERO)
            .await
            .expect_err("a cancelled job raises");
        assert_eq!(err.stderr, format!("job {job_id} was cancelled"));
        assert_eq!(
            terminal_verdict(&dir),
            ("cancelled".to_owned(), "error".to_owned())
        );
    }

    /// A forced abort settles the job before the worker is gone, and a success
    /// that worker still produces does not change what a client has seen.
    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn a_success_after_the_grace_does_not_change_a_cancelled_job() {
        /// Blocks its thread past the cancel, so the abort cannot land first.
        struct Blocks(
            StdMutex<Option<tokio::sync::oneshot::Sender<()>>>,
            StdMutex<std::sync::mpsc::Receiver<()>>,
        );
        #[async_trait::async_trait]
        impl mtui_core::Command for Blocks {
            fn name(&self) -> &'static str {
                "blocks_probe"
            }
            async fn call(
                &self,
                _session: &mut Session,
                _args: &clap::ArgMatches,
            ) -> mtui_core::CommandResult {
                if let Some(tx) = self.0.lock().expect("probe poisoned").take() {
                    let _ = tx.send(());
                }
                let _ = self.1.lock().expect("probe poisoned").recv();
                Ok(())
            }
        }

        let sess = session(Config::default());
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let mut registry = register_all();
        registry.register(Arc::new(Blocks(
            StdMutex::new(Some(started_tx)),
            StdMutex::new(blocked),
        )));
        let job_id = sess
            .start_job(Arc::new(registry), "blocks_probe", Vec::new())
            .expect("start_job succeeds");
        started_rx.await.expect("probe body started");
        let cancel = tokio::spawn({
            let (sess, job_id) = (Arc::clone(&sess), job_id.clone());
            async move { sess.job_cancel(&job_id).await }
        });

        let seen = sess.job_status_wait(&job_id, Duration::from_secs(20)).await;
        release.send(()).expect("the body is still blocked");
        assert_eq!(seen.expect("job exists").state, JobState::Cancelled);

        let msg = cancel.await.expect("joins").expect("cancel answers");
        assert!(msg.contains("forced abort"), "{msg}");
        let view = sess.job_status_wait(&job_id, Duration::ZERO).await;
        assert_eq!(view.expect("job exists").state, JobState::Cancelled);
    }

    /// A running job record with `handle` as its worker.
    fn running_job(id: &str, handle: JoinHandle<()>) -> Arc<StdMutex<Job>> {
        Arc::new(StdMutex::new(Job {
            id: id.to_owned(),
            command: "probe".to_owned(),
            scope: CallScope::None,
            dispatched: Arc::default(),
            state: JobState::Running,
            started: Instant::now(),
            queued: Arc::default(),
            finished: None,
            result: None,
            error: None,
            exit_code: None,
            panicked: false,
            refused: false,
            handle: Some(handle),
            cancel: CancellationToken::new(),
            done: CancellationToken::new(),
        }))
    }

    /// A worker that settled its job but outlives the grace was not aborted
    /// mid-operation, and one that died without settling leaves no job running.
    #[tokio::test(start_paused = true)]
    async fn job_cancel_follows_the_record_not_the_worker_task() {
        let sess = session(Config::default());
        let settled = running_job("slow-1", tokio::spawn(std::future::pending()));
        let died = running_job("died-1", tokio::spawn(async {}));
        for (id, job) in [("slow-1", &settled), ("died-1", &died)] {
            let mut jobs = sess.jobs.lock().unwrap();
            jobs.insert(id.to_owned(), Arc::clone(job));
        }
        let cancelled = settled.lock().unwrap().cancel.clone();
        tokio::spawn(async move {
            cancelled.cancelled().await;
            settled.lock().unwrap().settle(JobState::Done);
        });

        assert_eq!(
            sess.job_cancel("slow-1").await.expect("cancel answers"),
            "job slow-1 ended done, not cancelled; job_result has its output"
        );
        assert_eq!(
            sess.job_cancel("died-1").await.expect("cancel answers"),
            "cancelled job died-1"
        );
        let view = sess.job_status_wait("died-1", Duration::ZERO).await;
        assert_eq!(view.expect("job exists").state, JobState::Cancelled);
    }

    /// Force-aborted jobs count against the completed cap like any other.
    #[tokio::test(start_paused = true)]
    async fn a_forced_abort_evicts_past_the_completed_cap() {
        let mut config = Config::default();
        config.mcp_max_completed_jobs = 1;
        let sess = session(config);
        for id in ["stuck-1", "stuck-2"] {
            let job = running_job(id, tokio::spawn(std::future::pending()));
            sess.jobs.lock().unwrap().insert(id.to_owned(), job);
            let msg = sess.job_cancel(id).await.expect("cancel answers");
            assert!(msg.contains("forced abort"), "{msg}");
        }
        let left: Vec<String> = sess.job_list().into_iter().map(|j| j.id).collect();
        assert_eq!(left, ["stuck-2"]);
    }

    /// Waits for the one terminal audit record in `dir`, then returns its verdict.
    async fn await_terminal_verdict(dir: &tempfile::TempDir) -> (String, String) {
        for _ in 0..2000 {
            let text = std::fs::read_to_string(dir.path().join("audit.jsonl")).unwrap_or_default();
            if text.contains("\"terminal\"") && text.ends_with('\n') {
                return terminal_verdict(dir);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("no terminal audit record");
    }

    /// An audited session with a job that holds `host-alpha`'s operation lock
    /// and never sees its cancel.
    async fn stuck_locked_job() -> (Arc<McpSession>, String, MockConnection, tempfile::TempDir) {
        stuck_locked_job_on(MockConnection::new("host-alpha")).await
    }

    /// [`stuck_locked_job`] on a host of the caller's making.
    async fn stuck_locked_job_on(
        alpha: MockConnection,
    ) -> (Arc<McpSession>, String, MockConnection, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = Config::default();
        config.mcp_audit_log = Some(dir.path().join("audit.jsonl"));
        let sess = session(config);
        load_with_hosts(&sess, LOCK_RRID_A, &[("host-alpha", alpha.clone())]).await;
        let registry = registry_with_probe(LockAndPark::new(Park::Forever));
        let job_id = sess
            .start_jobs(registry, "lock_and_park_probe", Vec::new())
            .await
            .expect("start_jobs succeeds")
            .remove(0);
        await_locked(&alpha, "host-alpha").await;
        (sess, job_id, alpha, dir)
    }

    /// A `job_cancel` call dropped within the grace still ends its job, frees
    /// the job's lock and writes its one record.
    #[tokio::test(start_paused = true)]
    async fn a_dropped_job_cancel_still_aborts_releases_and_records() {
        let (sess, job_id, alpha, dir) = stuck_locked_job().await;

        tokio::time::timeout(CANCEL_GRACE / 10, sess.job_cancel(&job_id))
            .await
            .expect_err("dropped within the grace");
        assert_eq!(
            sess.job_cancel(&job_id).await.expect("cancel answers"),
            format!("job {job_id} is already being cancelled")
        );

        let view = sess.job_status_wait(&job_id, 2 * CANCEL_GRACE).await;
        assert_eq!(view.expect("job exists").state, JobState::Cancelled);
        assert_eq!(
            await_terminal_verdict(&dir).await,
            ("cancelled".to_owned(), "error".to_owned())
        );
        assert!(!still_locked(&alpha), "the aborted job's lock is released");
        assert_eq!(
            sess.job_cancel(&job_id).await.expect("a no-op"),
            format!("job {job_id} already cancelled; nothing to cancel")
        );
        assert_eq!(terminal_verdict(&dir).0, "cancelled");
    }

    /// The same drop with a command that finishes by itself keeps its verdict
    /// and its record.
    #[tokio::test(start_paused = true)]
    async fn a_dropped_job_cancel_still_records_a_job_that_finishes() {
        let (sess, job_id, gate, dir) = settling_job(0, false).await;

        tokio::time::timeout(CANCEL_GRACE / 10, sess.job_cancel(&job_id))
            .await
            .expect_err("dropped within the grace");
        gate.add_permits(1);

        let out = sess.job_result_wait(&job_id, 2 * CANCEL_GRACE).await;
        assert_eq!(
            out.expect("the job ends done").trim_end(),
            "update completed on host-alpha"
        );
        assert_eq!(
            await_terminal_verdict(&dir).await,
            ("done".to_owned(), "ok".to_owned())
        );
    }

    /// A shutdown dropped within the grace leaves no job that nothing can end.
    #[tokio::test(start_paused = true)]
    async fn a_dropped_shutdown_still_ends_the_job_it_was_stopping() {
        let (sess, job_id, _alpha, _dir) = stuck_locked_job().await;

        tokio::time::timeout(CANCEL_GRACE / 10, sess.shutdown(SHUTDOWN_BUDGET))
            .await
            .expect_err("dropped within the grace");

        let view = sess.job_status_wait(&job_id, 2 * CANCEL_GRACE).await;
        assert_eq!(view.expect("job exists").state, JobState::Cancelled);
    }

    /// A command that returns `.1`'s error once its job is cancelled.
    struct FailsOnCancel(
        StdMutex<Option<tokio::sync::oneshot::Sender<()>>>,
        fn() -> CommandError,
    );

    #[async_trait::async_trait]
    impl mtui_core::Command for FailsOnCancel {
        fn name(&self) -> &'static str {
            "fails_on_cancel_probe"
        }
        async fn call(
            &self,
            session: &mut Session,
            _args: &clap::ArgMatches,
        ) -> mtui_core::CommandResult {
            if let Some(tx) = self.0.lock().expect("probe poisoned").take() {
                let _ = tx.send(());
            }
            session.cancel_token().cancelled().await;
            Err((self.1)())
        }
    }

    /// An audited session with one running [`FailsOnCancel`] job.
    async fn failing_job(
        error: fn() -> CommandError,
    ) -> (Arc<McpSession>, String, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = Config::default();
        config.mcp_audit_log = Some(dir.path().join("audit.jsonl"));
        let sess = session(config);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let mut registry = register_all();
        registry.register(Arc::new(FailsOnCancel(
            StdMutex::new(Some(started_tx)),
            error,
        )));
        let job_id = sess
            .start_job(Arc::new(registry), "fails_on_cancel_probe", Vec::new())
            .expect("start_job succeeds");
        started_rx.await.expect("probe body started");
        (sess, job_id, dir)
    }

    fn update_failed() -> CommandError {
        CommandError::Other("update failed on host-alpha".to_owned())
    }

    /// A fan-out that a cancel stopped after a real failure.
    fn fan_out_failed_and_stopped() -> CommandError {
        CommandError::FanOut {
            failures: vec![(LOCK_RRID_A.to_owned(), update_failed())],
            stop: Some("stopped after 0 of 2 templates".to_owned()),
        }
    }

    /// A real failure within the grace is the job's verdict, not the cancel.
    #[tokio::test]
    async fn a_job_that_fails_while_being_cancelled_ends_failed() {
        for error in [update_failed as fn() -> _, fan_out_failed_and_stopped] {
            let (sess, job_id, dir) = failing_job(error).await;

            let msg = sess.job_cancel(&job_id).await.expect("cancel answers");

            assert_eq!(
                msg,
                format!("job {job_id} ended failed, not cancelled; job_result has its error")
            );
            let view = sess.job_status_wait(&job_id, Duration::ZERO).await;
            assert_eq!(view.expect("job exists").state, JobState::Failed);
            let err = sess
                .job_result_wait(&job_id, Duration::ZERO)
                .await
                .expect_err("a failed job raises");
            assert_eq!(err.stderr, error().to_string());
            assert_eq!(
                terminal_verdict(&dir),
                ("failed".to_owned(), "error".to_owned())
            );
        }
    }

    fn template_busy() -> CommandError {
        CommandError::TemplateBusy(LOCK_RRID_A.to_owned())
    }

    /// A job refused as busy within the grace never ran, and its record says so,
    /// whoever stopped it; one that failed did.
    #[tokio::test]
    async fn a_job_refused_as_busy_while_being_stopped_is_recorded_as_refused() {
        for (error, refused) in [
            (template_busy as fn() -> _, true),
            (update_failed as fn() -> _, false),
        ] {
            for shutdown in [false, true] {
                let (sess, job_id, _dir) = failing_job(error).await;

                if shutdown {
                    sess.shutdown(SHUTDOWN_BUDGET).await;
                } else {
                    sess.job_cancel(&job_id).await.expect("cancel answers");
                }

                let view = sess.call_log_view(Some(""), false, 0, 100);
                let terminal = &view["templates"][0]["calls"][0];
                assert_eq!(terminal["terminal"], true, "{view}");
                assert_eq!(terminal["refused"], refused, "{shutdown}: {terminal}");
            }
        }
    }

    #[tokio::test]
    async fn shutdown_reports_a_job_that_fails_within_grace() {
        let (sess, job_id, dir) = failing_job(update_failed).await;

        let report = sess.shutdown(SHUTDOWN_BUDGET).await;

        assert!(
            report_line(&report, "shutdown: interrupted job")
                .ends_with("; failed before it was stopped"),
            "{:?}",
            report.lines()
        );
        let view = sess.job_status_wait(&job_id, Duration::ZERO).await;
        assert_eq!(view.expect("job exists").state, JobState::Failed);
        assert_eq!(
            terminal_verdict(&dir),
            ("failed".to_owned(), "error".to_owned())
        );
    }

    /// A job the shutdown refuses before its command ran did not fail.
    #[tokio::test]
    async fn a_job_the_shutdown_kept_from_starting_ends_cancelled() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = Config::default();
        config.mcp_audit_log = Some(dir.path().join("audit.jsonl"));
        let sess = session(config);
        let job_id = sess
            .start_job(Arc::new(register_all()), "whoami", Vec::new())
            .expect("start_job succeeds");

        // Its worker is not polled before the shutdown began: one thread, no await.
        let report = sess.shutdown(SHUTDOWN_BUDGET).await;

        assert_eq!(
            report.lines(),
            [format!(
                "shutdown: interrupted job {job_id} (whoami) on no template; hosts: unknown; \
                 stopped at a checkpoint"
            )]
        );
        assert_eq!(
            terminal_verdict(&dir),
            ("cancelled".to_owned(), "interrupted".to_owned()),
            "written before the shutdown returns"
        );

        let view = sess.job_status_wait(&job_id, Duration::ZERO).await;
        assert_eq!(view.expect("job exists").state, JobState::Cancelled);
        let err = sess
            .job_result_wait(&job_id, Duration::ZERO)
            .await
            .expect_err("a cancelled job raises");
        assert_eq!(
            err.stderr,
            format!("job {job_id} was cancelled: server shutting down")
        );
    }

    /// A job whose worker met the shutdown before the shutdown claimed it has
    /// the same verdict and is named too.
    #[tokio::test]
    async fn a_job_refused_before_the_shutdown_claims_it_is_recorded_and_named() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = Config::default();
        config.mcp_audit_log = Some(dir.path().join("audit.jsonl"));
        let sess = session(config);
        let job_id = sess
            .start_job(Arc::new(register_all()), "whoami", Vec::new())
            .expect("start_job succeeds");

        sess.begin_shutdown(CANCEL_GRACE);
        let view = sess.job_status_wait(&job_id, Duration::from_secs(20)).await;
        assert_eq!(view.expect("job exists").state, JobState::Cancelled);
        let report = sess.shutdown(SHUTDOWN_BUDGET).await;

        assert_eq!(
            report.lines(),
            [format!(
                "shutdown: job {job_id} (whoami) was kept from starting"
            )]
        );
        assert_eq!(
            terminal_verdict(&dir),
            ("cancelled".to_owned(), "interrupted".to_owned())
        );
    }

    /// A stop dropped while its aborted worker unwinds leaves the job settled:
    /// it is claimed, so nothing else could end it.
    #[tokio::test(start_paused = true)]
    async fn a_stop_dropped_after_its_abort_leaves_the_job_cancelled() {
        let sess = session(Config::default());
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let job_id = sess
            .start_job(
                registry_with(Probe::stubborn("stubborn_probe", started_tx)),
                "stubborn_probe",
                Vec::new(),
            )
            .expect("start_job succeeds");
        started_rx.await.expect("probe body started");
        let job = sess.job(&job_id).expect("job exists");
        lock_unpoisoned(&job).claim().expect("still running");

        {
            let mut stop = Box::pin(sess.stop_job(&job));
            assert!(futures::poll!(&mut stop).is_pending(), "in its grace");
            tokio::time::advance(CANCEL_GRACE + Duration::from_millis(1)).await;
            assert!(
                futures::poll!(&mut stop).is_pending(),
                "fixture: the abort has not unwound"
            );
        }

        assert_eq!(lock_unpoisoned(&job).state, JobState::Cancelled);
    }

    /// A command that panics once its job is cancelled.
    struct PanicsOnCancel(StdMutex<Option<tokio::sync::oneshot::Sender<()>>>);

    #[async_trait::async_trait]
    impl mtui_core::Command for PanicsOnCancel {
        fn name(&self) -> &'static str {
            "panics_on_cancel_probe"
        }
        async fn call(
            &self,
            session: &mut Session,
            _args: &clap::ArgMatches,
        ) -> mtui_core::CommandResult {
            if let Some(tx) = self.0.lock().expect("probe poisoned").take() {
                let _ = tx.send(());
            }
            session.cancel_token().cancelled().await;
            panic!("{} in the body", crate::testkit::PANIC_MARKER);
        }
    }

    /// An audited session with one running [`PanicsOnCancel`] job.
    async fn panicking_job() -> (Arc<McpSession>, String, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = Config::default();
        config.mcp_audit_log = Some(dir.path().join("audit.jsonl"));
        let sess = session(config);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let mut registry = register_all();
        registry.register(Arc::new(PanicsOnCancel(StdMutex::new(Some(started_tx)))));
        let job_id = sess
            .start_job(Arc::new(registry), "panics_on_cancel_probe", Vec::new())
            .expect("start_job succeeds");
        started_rx.await.expect("probe body started");
        (sess, job_id, dir)
    }

    /// A job that panics within the grace ends `failed` like any other that
    /// panics, not `cancelled`.
    #[tokio::test]
    async fn a_job_that_panics_while_being_cancelled_ends_failed() {
        let (sess, job_id, dir) = panicking_job().await;

        let msg = sess.job_cancel(&job_id).await.expect("cancel answers");

        assert_eq!(
            msg,
            format!("job {job_id} ended failed, not cancelled; job_result has its error")
        );
        let view = sess.job_status_wait(&job_id, Duration::ZERO).await;
        assert_eq!(view.expect("job exists").state, JobState::Failed);
        let err = sess
            .job_result_wait(&job_id, Duration::ZERO)
            .await
            .expect_err("a failed job raises");
        assert!(
            err.stderr
                .starts_with("internal error: `panics_on_cancel_probe` panicked at "),
            "{err:?}"
        );
        assert_eq!(
            terminal_verdict(&dir),
            ("failed".to_owned(), "panic".to_owned())
        );
    }

    #[tokio::test]
    async fn shutdown_reports_a_job_that_panics_within_grace() {
        let (sess, job_id, dir) = panicking_job().await;

        let report = sess.shutdown(SHUTDOWN_BUDGET).await;

        assert!(
            report_line(&report, "shutdown: interrupted job")
                .ends_with("; panicked before it was stopped"),
            "{:?}",
            report.lines()
        );
        assert_eq!(
            sess.job_status_wait(&job_id, Duration::ZERO)
                .await
                .expect("job exists")
                .state,
            JobState::Failed
        );
        assert_eq!(
            terminal_verdict(&dir),
            ("failed".to_owned(), "panic".to_owned())
        );
    }

    /// A shutdown during a `job_cancel` shortens its grace, waits for it, names
    /// its job and leaves the one record written and the lock released.
    #[tokio::test(start_paused = true)]
    async fn a_shutdown_waits_for_a_job_cancel_already_under_way() {
        let (sess, job_id, alpha, dir) = stuck_locked_job().await;
        let cancel = tokio::spawn({
            let (sess, job_id) = (Arc::clone(&sess), job_id.clone());
            async move { sess.job_cancel(&job_id).await }
        });
        tokio::time::sleep(CANCEL_GRACE / 10).await;

        let budget = Duration::from_secs(2);
        let began = tokio::time::Instant::now();
        let report = sess.shutdown(budget).await;

        assert!(
            began.elapsed() < CANCEL_GRACE * 3 / 4,
            "the cancel's grace is cut to a quarter of the budget: {:?}",
            began.elapsed()
        );
        assert!(!still_locked(&alpha) && alpha.is_closed());
        assert_eq!(
            terminal_verdict(&dir),
            ("cancelled".to_owned(), "error".to_owned()),
            "written before the shutdown returns"
        );
        assert_eq!(
            report.lines(),
            [format!(
                "shutdown: job {job_id} (lock_and_park_probe) was already being cancelled; \
                 ended cancelled"
            )]
        );
        let msg = cancel.await.expect("joins").expect("cancel answers");
        assert!(msg.contains("forced abort"), "{msg}");
    }

    /// A host that hangs in the shutdown's release does not hold back the record
    /// of a cancel under way: the cancel leaves the release to the shutdown.
    #[tokio::test(start_paused = true)]
    async fn a_hung_host_does_not_cost_a_cancel_under_way_its_record() {
        let hung = MockConnection::new("host-alpha")
            .with_blocking_sftp_remove(Arc::new(tokio::sync::Notify::new()));
        let (sess, job_id, _alpha, dir) = stuck_locked_job_on(hung).await;
        let cancel = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move { sess.job_cancel(&job_id).await }
        });
        tokio::time::sleep(CANCEL_GRACE / 10).await;

        let report = sess.shutdown(Duration::from_secs(2)).await;

        assert!(!report.complete(), "fixture: the release hangs");
        assert_eq!(
            terminal_verdict(&dir),
            ("cancelled".to_owned(), "error".to_owned())
        );
        cancel.await.expect("joins").expect("cancel answers");
    }

    /// A shutdown that finds a cancel already releasing locks takes the release
    /// over: the cancel's record is written, its job named and the template
    /// free for the teardown, also on a host that hangs.
    #[tokio::test(start_paused = true)]
    async fn a_shutdown_takes_over_a_release_a_job_cancel_began() {
        for budget in [1, 2, 8].map(Duration::from_secs) {
            let hung = MockConnection::new("host-alpha")
                .with_blocking_sftp_remove(Arc::new(tokio::sync::Notify::new()));
            let (sess, job_id, _alpha, dir) = stuck_locked_job_on(hung).await;
            let cancel = tokio::spawn({
                let (sess, job_id) = (Arc::clone(&sess), job_id.clone());
                async move { sess.job_cancel(&job_id).await }
            });
            tokio::time::sleep(CANCEL_GRACE * 11 / 10).await;
            let view = sess.job_status_wait(&job_id, Duration::ZERO).await;
            assert_eq!(view.expect("job exists").state, JobState::Cancelled);
            assert!(!cancel.is_finished(), "fixture: the release hangs");
            // The aborted worker is gone, so this is the cancel's own hold.
            assert!(sess.records.try_write().is_err(), "the cancel is held");

            let began = tokio::time::Instant::now();
            let report = sess.shutdown(budget).await;

            assert!(began.elapsed() <= budget, "{:?}", began.elapsed());
            assert_eq!(
                terminal_verdict(&dir),
                ("cancelled".to_owned(), "error".to_owned()),
                "{budget:?}"
            );
            assert_eq!(
                report_line(&report, "shutdown: job "),
                format!(
                    "shutdown: job {job_id} (lock_and_park_probe) was already being cancelled; \
                     ended cancelled"
                ),
            );
            assert!(
                !report
                    .lines()
                    .iter()
                    .any(|l| l.contains("unwritten") || l.contains("still held")),
                "{budget:?}: {:?}",
                report.lines()
            );
            let msg = cancel.await.expect("joins").expect("cancel answers");
            assert!(msg.contains("forced abort"), "{msg}");
        }
    }

    /// A cancel that had ended before the shutdown is none of its business.
    #[tokio::test(start_paused = true)]
    async fn a_shutdown_does_not_name_a_job_cancelled_before_it() {
        let (sess, job_id, _alpha, _dir) = stuck_locked_job().await;
        sess.job_cancel(&job_id).await.expect("cancel answers");

        let report = sess.shutdown(SHUTDOWN_BUDGET).await;

        assert!(report.lines().is_empty(), "{:?}", report.lines());
    }

    /// A shutdown takes over the release of a cancelled foreground call too.
    #[tokio::test(start_paused = true)]
    async fn a_shutdown_takes_over_a_release_a_client_cancel_began() {
        let hung = MockConnection::new("host-alpha")
            .with_run_delay(Duration::from_secs(600))
            .with_blocking_sftp_remove(Arc::new(tokio::sync::Notify::new()));
        let sess = session(Config::default());
        load_with_hosts(&sess, LOCK_RRID_A, &[("host-alpha", hung.clone())]).await;
        let client_ct = CancellationToken::new();
        let call = tokio::spawn({
            let (sess, client_ct) = (Arc::clone(&sess), client_ct.clone());
            async move {
                sess.run_command_client_cancellable(
                    &register_all(),
                    "run",
                    &["true".to_owned()],
                    None,
                    DEFAULT_PROGRESS_INTERVAL,
                    &client_ct,
                    None,
                )
                .await
            }
        });
        await_locked(&hung, "host-alpha").await;
        client_ct.cancel();
        tokio::time::sleep(CANCEL_GRACE * 11 / 10).await;
        assert!(!call.is_finished(), "fixture: the release hangs");

        let report = sess.shutdown(Duration::from_secs(2)).await;

        assert!(call.is_finished(), "the call answered before the deadline");
        assert!(
            !report.lines().iter().any(|l| l.contains("still held")),
            "{:?}",
            report.lines()
        );
    }

    /// A job that ends by itself just before the shutdown writes its own record;
    /// the shutdown waits for that too.
    #[tokio::test]
    #[serial_test::serial(audit_delay)]
    async fn a_shutdown_waits_for_the_record_of_a_job_that_just_ended() {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                crate::audit::AUDIT_TEST_DELAY_MS.store(0, Ordering::Relaxed);
            }
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("slow-sink-audit.jsonl");
        let mut config = Config::default();
        config.mcp_audit_log = Some(path.clone());
        let sess = session(config);
        let _reset = Reset;
        crate::audit::AUDIT_TEST_DELAY_MS.store(300, Ordering::Relaxed);
        let job_id = sess
            .start_job(Arc::new(register_all()), "list_templates", Vec::new())
            .expect("start_job succeeds");
        let view = sess.job_status_wait(&job_id, Duration::from_secs(20)).await;
        assert_ne!(view.expect("job exists").state, JobState::Running);

        let report = sess.shutdown(SHUTDOWN_BUDGET).await;

        assert!(report.lines().is_empty(), "{:?}", report.lines());
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(text.contains("\"terminal\""), "unwritten: {text:?}");
    }

    /// A cancel's audit write that hangs costs the shutdown its deadline and a
    /// line, not the hosts.
    #[tokio::test(start_paused = true)]
    async fn a_shutdown_gives_up_on_a_job_cancel_at_its_deadline() {
        let sess = session(Config::default());
        let _under_way = Arc::clone(&sess.records).read_owned().await;

        let began = tokio::time::Instant::now();
        let report = sess.shutdown(SHUTDOWN_BUDGET).await;

        assert_eq!(began.elapsed(), SHUTDOWN_BUDGET);
        assert!(
            report.lines()[0].contains("audit records of interrupted jobs unwritten"),
            "{:?}",
            report.lines()
        );
    }

    /// A panic while the shutdown stops a job is named, by place only.
    #[tokio::test(start_paused = true)]
    async fn a_shutdown_names_a_job_whose_stop_panicked() {
        let (sess, job_id, _alpha, _dir) = stuck_locked_job().await;
        panic_guard::arm_task_trip(STOP_TASK);

        let report = sess.shutdown(SHUTDOWN_BUDGET).await;

        let line = report_line(&report, "shutdown: stopping job");
        assert!(
            line.starts_with(&format!("shutdown: stopping job {job_id} panicked at "))
                && !line.contains(crate::testkit::PANIC_MARKER),
            "{line}"
        );
    }

    /// The shutdown keeps the verdict too, in its line and its audit record.
    #[tokio::test]
    async fn shutdown_reports_a_job_that_finishes_within_grace_as_done() {
        let (sess, job_id, _gate, dir) = settling_job(1, false).await;

        let report = sess.shutdown(Duration::from_secs(8)).await;

        assert_eq!(
            report.lines(),
            [format!(
                "shutdown: interrupted job {job_id} (settles_on_cancel_probe) on no template; \
                 hosts: unknown; finished before it was stopped"
            )]
        );
        let view = sess.job_status_wait(&job_id, Duration::ZERO).await;
        assert_eq!(view.expect("job exists").state, JobState::Done);
        assert_eq!(terminal_verdict(&dir), ("done".to_owned(), "ok".to_owned()));
    }

    /// A body that never checks the seam burns the full grace and is then
    /// force-aborted; the reply says so instead of claiming a clean cancel.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn job_cancel_unobservant_body_is_force_aborted_after_grace() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();

        let sess = session(test_config());
        let registry = registry_with(Probe::stubborn("stubborn_probe", started_tx));

        let job_id = sess
            .start_job(Arc::clone(&registry), "stubborn_probe", Vec::new())
            .expect("start_job succeeds");
        started_rx.await.expect("probe body started");

        let msg = sess.job_cancel(&job_id).await.expect("cancel succeeds");
        assert!(
            msg.contains("forced abort"),
            "unobservant body must report the forced abort: {msg}"
        );
        assert_eq!(
            sess.job_status_wait(&job_id, Duration::ZERO)
                .await
                .unwrap()
                .state,
            JobState::Cancelled
        );
        let err = sess
            .job_result_wait(&job_id, Duration::ZERO)
            .await
            .expect_err("cancelled job raises");
        assert!(err.stderr.contains("was cancelled"), "got: {err:?}");

        // Self-healing end-to-end: the hard abort skipped the exclusive path's
        // token restore, so the next dispatch must install a fresh token before
        // its pre-flight check rather than inherit the cancelled one.
        let out = sess
            .run_command(&registry, "whoami", &[])
            .await
            .expect("dispatch after a forced abort must not see a stale cancelled token");
        assert!(out.contains("testuser"), "got: {out}");
    }

    /// The no-op reply for the two other terminal states names each actual state.
    #[tokio::test]
    async fn job_cancel_failed_and_cancelled_jobs_reply_truthfully() {
        let sess = session(Config::default());
        for (id, state) in [
            ("probe-failed-1", JobState::Failed),
            ("probe-cancelled-1", JobState::Cancelled),
        ] {
            let job = Arc::new(StdMutex::new(Job {
                id: id.to_owned(),
                command: "probe".to_owned(),
                scope: CallScope::None,
                dispatched: Arc::default(),
                state,
                started: Instant::now(),
                queued: Arc::default(),
                finished: Some(Instant::now()),
                result: None,
                error: None,
                exit_code: None,
                panicked: false,
                refused: false,
                handle: None,
                cancel: CancellationToken::new(),
                done: CancellationToken::new(),
            }));
            sess.jobs.lock().unwrap().insert(id.to_owned(), job);

            let msg = sess.job_cancel(id).await.expect("terminal cancel is Ok");
            assert_eq!(msg, format!("job {id} already {state}; nothing to cancel"));
            assert_eq!(
                sess.job_status_wait(id, Duration::ZERO)
                    .await
                    .unwrap()
                    .state,
                state
            );
        }
    }

    #[tokio::test]
    async fn job_result_cancelled_job_raises() {
        let sess = session(Config::default());
        let job = Arc::new(StdMutex::new(Job {
            id: "whoami-1".to_owned(),
            command: "whoami".to_owned(),
            scope: CallScope::None,
            dispatched: Arc::default(),
            state: JobState::Cancelled,
            started: Instant::now(),
            queued: Arc::default(),
            finished: Some(Instant::now()),
            result: None,
            error: None,
            exit_code: None,
            panicked: false,
            refused: false,
            handle: None,
            cancel: CancellationToken::new(),
            done: CancellationToken::new(),
        }));
        sess.jobs.lock().unwrap().insert("whoami-1".to_owned(), job);

        let err = sess
            .job_result_wait("whoami-1", Duration::ZERO)
            .await
            .expect_err("cancelled job raises on job_result");
        assert!(err.stderr.contains("was cancelled"), "got: {err:?}");
        assert_eq!(err.exit_code, 1);
    }

    // ---- forced cancel: the stranded operation lock (#405) ------------------ //

    const LOCK_RRID_A: &str = "SUSE:Maintenance:1:1";
    const LOCK_RRID_B: &str = "SUSE:Maintenance:2:1";

    /// Loads `rrid` with a host group over `mocks` into `sess` and makes it
    /// active. The mock handles stay `Arc`-shared with the caller's, so
    /// lock/unlock SFTP ops remain observable after the targets move into the
    /// group.
    async fn load_with_hosts(sess: &McpSession, rrid: &str, mocks: &[(&str, MockConnection)]) {
        use mtui_hosts::{HostsGroup, Target};
        use mtui_testreport::{ObsReport, TestReport};
        use mtui_types::RequestReviewID;
        use mtui_types::enums::TargetState;

        let targets: Vec<Target> = mocks
            .iter()
            .map(|(name, mock)| {
                Target::with_connection(*name, TargetState::Enabled, Box::new(mock.clone()))
            })
            .collect();
        let mut guard = sess.session().lock().await;
        let mut report = ObsReport::new(guard.config.clone());
        report.base_mut().rrid = Some(RequestReviewID::parse(rrid).unwrap());
        report.base_mut().targets = HostsGroup::new(targets, false);
        guard.templates.add(Box::new(report));
        guard.templates.set_active(rrid);
    }

    /// The post-abort release for a `checkers --rrid` call, which claimed no
    /// template and touched no host, leaves a loaded template's held lock alone;
    /// the unscoped fallback would release it, which arms the assertion.
    #[tokio::test]
    async fn an_unloaded_scope_releases_nothing_after_an_abort() {
        use mtui_hosts::{HostsGroup, Target};
        use mtui_testreport::{ObsReport, TestReport};
        use mtui_types::RequestReviewID;
        use mtui_types::enums::TargetState;

        let mock = MockConnection::new("h1");
        let mut target =
            Target::with_connection("h1", TargetState::Enabled, Box::new(mock.clone()));
        target.lock("").await.expect("operation lock taken");
        let sess = McpSession::new(Config::default());
        {
            let mut guard = sess.session().lock().await;
            let mut report = ObsReport::new(guard.config.clone());
            report.base_mut().rrid = Some(RequestReviewID::parse(LOCK_RRID_A).unwrap());
            report.base_mut().targets = HostsGroup::new(vec![target], false);
            guard.templates.add(Box::new(report));
            guard.templates.set_active(LOCK_RRID_A);
        }
        assert!(still_locked(&mock), "fixture: the lock is held");

        let summary = sess
            .unlock_after_abort(
                &CallScope::Unloaded("SUSE:SLFO:1.2:5".to_owned()),
                &CancellationToken::new(),
                Duration::from_secs(5),
            )
            .await;
        assert!(summary.unlocked.is_empty(), "{:?}", summary.unlocked);
        assert!(still_locked(&mock) && !saw_unlock(&mock));

        let summary = sess
            .unlock_after_abort(
                &CallScope::None,
                &CancellationToken::new(),
                Duration::from_secs(5),
            )
            .await;
        assert_eq!(
            summary.unlocked,
            ["h1"],
            "anti-vacuity: the fallback releases it"
        );
        assert!(!still_locked(&mock));
    }

    /// A terminal record masks an id that does not parse, and keeps one that
    /// does.
    #[tokio::test]
    async fn a_terminal_record_masks_an_id_that_does_not_parse() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("audit.jsonl");
        let mut config = Config::default();
        config.mcp_audit_log = Some(path.clone());
        let sess = McpSession::new(config);
        for id in [
            "https://alice:s3cret\u{1b}]x/\u{7}@host.example/p",
            "SUSE:SLFO:1.2:5",
        ] {
            sess.audit_terminal(
                "checkers",
                "job-1",
                JobState::Done,
                crate::audit::AuditOutcome::Ok,
                &CallScope::Unloaded(id.to_owned()),
                None,
                Instant::now(),
                Instant::now(),
                0,
                false,
            )
            .await;
        }
        let rrids: Vec<serde_json::Value> = std::fs::read_to_string(&path)
            .expect("records")
            .lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).expect("json")["rrids"].clone())
            .collect();
        assert_eq!(
            rrids,
            [
                serde_json::json!(["https://<words redacted: 1>@host.example/p"]),
                serde_json::json!(["SUSE:SLFO:1.2:5"]),
            ]
        );
    }

    /// The post-abort release does not yield to an exclusive call waiting for
    /// the gate: that wait outlasts its budget, so the host lock would stay
    /// held. Kills: the release yielding like an ordinary shared call.
    #[tokio::test(start_paused = true)]
    async fn the_post_abort_release_does_not_wait_behind_a_waiting_exclusive_call() {
        use mtui_hosts::{HostsGroup, Target};
        use mtui_testreport::{ObsReport, TestReport};
        use mtui_types::RequestReviewID;
        use mtui_types::enums::TargetState;

        let mock = MockConnection::new("h1");
        let mut target =
            Target::with_connection("h1", TargetState::Enabled, Box::new(mock.clone()));
        target.lock("").await.expect("operation lock taken");
        let sess = McpSession::new(Config::default());
        {
            let mut guard = sess.session().lock().await;
            let mut report = ObsReport::new(guard.config.clone());
            report.base_mut().rrid = Some(RequestReviewID::parse(LOCK_RRID_A).unwrap());
            report.base_mut().targets = HostsGroup::new(vec![target], false);
            guard.templates.add(Box::new(report));
            guard.templates.set_active(LOCK_RRID_A);
        }
        let busy = sess.scoped_lock(Some(LOCK_RRID_B)).await;
        let writer = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move { sess.exclusive_lock().await.map(drop) }
        });
        sess.await_exclusive_waiter().await;

        let summary = sess
            .unlock_after_abort(
                &CallScope::Templates(vec![LOCK_RRID_A.to_owned()]),
                &CancellationToken::new(),
                ABORT_UNLOCK_BUDGET,
            )
            .await;
        assert_eq!(summary.unlocked, ["h1"], "{summary:?}");
        assert!(summary.unknown.is_empty(), "{summary:?}");
        assert!(!still_locked(&mock));
        assert!(
            !writer.is_finished(),
            "fixture: the exclusive call still waits"
        );
        drop(busy);
        writer.await.expect("writer ran").expect("exclusive hold");
    }

    /// A host `name` over `conn` that this session holds the operation lock of.
    async fn locked_host(name: &str, conn: MockConnection) -> mtui_hosts::Target {
        let state = mtui_types::enums::TargetState::Enabled;
        let mut target = mtui_hosts::Target::with_connection(name, state, Box::new(conn));
        target.lock("").await.expect("operation lock taken");
        target
    }

    /// Every way the release of a host can end, beside one that never does.
    async fn hosts_beside_a_hanging_one() -> (Vec<mtui_hosts::Target>, MockConnection) {
        use mtui_hosts::Connection;

        let hanging = MockConnection::new("hanging")
            .with_blocking_sftp_remove(Arc::new(tokio::sync::Notify::new()));
        let stolen = MockConnection::new("stolen");
        let mut targets = vec![
            locked_host("released", MockConnection::new("released")).await,
            locked_host("hanging", hanging.clone()).await,
            locked_host(
                "failing",
                MockConnection::new("failing").failing_sftp_remove(),
            )
            .await,
            locked_host("stolen", stolen.clone()).await,
        ];
        stolen
            .clone()
            .sftp_write(
                std::path::Path::new(TARGET_LOCK_PATH),
                b"1700000000:alice:4242:busy",
                false,
            )
            .await
            .expect("taken over");
        // A reservation the release finds in a file left, a plain one, and a
        // host this session never locked.
        let unread = MockConnection::new("unread")
            .with_exclusive_write_unanswered(TARGET_LOCK_PATH)
            .with_open_error_after_create(TARGET_LOCK_PATH);
        for (name, conn, comment) in [
            ("unread", unread, Some("reserved")),
            (
                "reserved",
                MockConnection::new("reserved"),
                Some("reserved"),
            ),
            ("untouched", MockConnection::new("untouched"), None),
        ] {
            let state = mtui_types::enums::TargetState::Enabled;
            let mut target = mtui_hosts::Target::with_connection(name, state, Box::new(conn));
            if let Some(comment) = comment {
                assert_eq!(target.lock(comment).await.is_err(), name == "unread");
            }
            targets.push(target);
        }
        (targets, hanging)
    }

    fn report_on(
        config: Config,
        rrid: &str,
        targets: Vec<mtui_hosts::Target>,
    ) -> mtui_testreport::ObsReport {
        use mtui_testreport::{ObsReport, TestReport};

        let mut report = ObsReport::new(config);
        report.base_mut().rrid = Some(mtui_types::RequestReviewID::parse(rrid).unwrap());
        report.base_mut().targets = mtui_hosts::HostsGroup::new(targets, false);
        report
    }

    /// What `note` says of each host, whatever the remedies around it.
    fn assert_only_the_hanging_host_is_unknown(note: &str, unknown: &str) {
        for part in [
            "unlocked: released; ",
            "unlock FAILED on failing (",
            unknown,
        ] {
            assert_eq!(note.matches(part).count(), 1, "{part}: {note}");
        }
        assert!(
            note.contains("still locked: stolen (held by alice"),
            "{note}"
        );
        assert_eq!(note.matches("lock state unknown").count(), 1, "{note}");
        for silent in ["unread", "reserved", "untouched"] {
            assert!(!note.contains(silent), "{silent}: {note}");
        }
    }

    /// One host outlasts the budget; the others' outcomes are reported, by a
    /// cancel and by a panic alike.
    #[tokio::test(start_paused = true)]
    async fn a_hanging_host_hides_no_other_host_after_an_abort() {
        for panicked in [false, true] {
            use mtui_testreport::TestReport;

            let (targets, hanging) = hosts_beside_a_hanging_one().await;
            let sess = McpSession::new(Config::default());
            {
                let mut guard = sess.session().lock().await;
                let mut report = report_on(guard.config.clone(), LOCK_RRID_A, targets);
                let left = mtui_testreport::Unattached {
                    target: locked_host("left", MockConnection::new("left")).await,
                    pool: false,
                };
                report.base_mut().unattached.push(left);
                guard.templates.add(Box::new(report));
            }
            let scope = CallScope::Templates(vec![LOCK_RRID_A.to_owned()]);
            let started = tokio::time::Instant::now();

            let summary = if panicked {
                sess.release_after_panic(&scope, &CancellationToken::new(), false)
                    .await
            } else {
                sess.unlock_after_abort(&scope, &CancellationToken::new(), ABORT_UNLOCK_BUDGET)
                    .await
            };

            assert_eq!(started.elapsed(), ABORT_UNLOCK_BUDGET, "{panicked}");
            let note = forced_abort_note(&summary);
            assert_only_the_hanging_host_is_unknown(
                &note,
                &format!(
                    "lock state unknown on hanging of {LOCK_RRID_A} (release timed out); check \
                     with `list_locks -T <rrid>` and release with `unlock -T <rrid> -t <host>` \
                     once no operation is running on that template{RESERVATION_CAVEAT}"
                ),
            );
            assert!(note.contains("may still be locked: left, "), "{note}");
            assert!(still_locked(&hanging));
        }
    }

    /// `conn` as an attach whose testing lock failed leaves it.
    async fn unconfirmed_host(name: &str, conn: MockConnection) -> mtui_hosts::Target {
        let state = mtui_types::enums::TargetState::Enabled;
        let mut target = mtui_hosts::Target::with_connection(name, state, Box::new(conn));
        target.lock("testing of x").await.expect_err("no lock");
        target.set_missing_lock(Some("why".to_owned()));
        target
    }

    /// What a release tells of `target` beside a host that outlasts its budget.
    async fn cut_off_note(target: mtui_hosts::Target) -> String {
        let gate = Arc::new(tokio::sync::Notify::new());
        let hanging = MockConnection::new("hanging").with_blocking_sftp_remove(gate);
        let targets = vec![target, locked_host("hanging", hanging).await];
        let sess = McpSession::new(Config::default());
        {
            let mut guard = sess.session().lock().await;
            let report = report_on(guard.config.clone(), LOCK_RRID_A, targets);
            guard.templates.add(Box::new(report));
        }
        let scope = CallScope::Templates(vec![LOCK_RRID_A.to_owned()]);
        let note = forced_abort_note(
            &sess
                .unlock_after_abort(&scope, &CancellationToken::new(), ABORT_UNLOCK_BUDGET)
                .await,
        );
        assert!(
            note.contains("lock state unknown on hanging of "),
            "fixture: {note}"
        );
        let later = forced_abort_note(
            &sess
                .unlock_after_abort(&scope, &CancellationToken::new(), ABORT_UNLOCK_BUDGET)
                .await,
        );
        assert!(!later.contains("attached without"), "{later}");
        note
    }

    #[tokio::test(start_paused = true)]
    async fn a_release_cut_off_still_names_a_host_without_a_testing_lock() {
        let refused = MockConnection::new("refused").with_exclusive_write_error(TARGET_LOCK_PATH);

        let note = cut_off_note(unconfirmed_host("refused", refused).await).await;

        assert!(
            note.contains("; refused: attached without a confirmed testing lock (why); "),
            "{note}"
        );
    }

    /// The file it left is gone, which leaves it without any lock.
    #[tokio::test(start_paused = true)]
    async fn a_release_that_removes_a_leftover_file_still_names_the_host() {
        let left = MockConnection::new("left")
            .with_exclusive_write_left_empty(TARGET_LOCK_PATH)
            .with_mtime(TARGET_LOCK_PATH, 1)
            .failing_first_sftp_removes(1);

        let note = cut_off_note(unconfirmed_host("left", left.clone()).await).await;

        assert!(!still_locked(&left), "fixture: the file stayed");
        assert!(note.contains("unlocked: left; "), "{note}");
        assert!(
            note.contains("; left: attached without a confirmed testing lock (why); "),
            "{note}"
        );
    }

    /// The release found its line on the host before it was cut off.
    #[tokio::test(start_paused = true)]
    async fn a_release_cut_off_does_not_call_a_lock_that_turned_up_missing() {
        let landed = MockConnection::new("landed")
            .with_exclusive_write_unanswered(TARGET_LOCK_PATH)
            .with_open_error_after_create(TARGET_LOCK_PATH);

        let note = cut_off_note(unconfirmed_host("landed", landed.clone()).await).await;

        assert!(still_locked(&landed), "fixture: no lock on the host");
        assert!(!note.contains("landed"), "{note}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_hanging_host_hides_no_other_host_attached_without_a_report() {
        let (targets, hanging) = hosts_beside_a_hanging_one().await;
        let sess = McpSession::new(Config::default());
        for target in targets {
            sess.session().lock().await.targets_mut().add(target);
        }

        let summary = sess
            .unlock_after_abort(
                &CallScope::NothingLoaded,
                &CancellationToken::new(),
                ABORT_UNLOCK_BUDGET,
            )
            .await;

        assert_only_the_hanging_host_is_unknown(
            &forced_abort_note(&summary),
            &format!(
                "lock state unknown on hanging, attached with no report loaded (release timed \
                 out); check with `list_locks` and release with `unlock -t <host>` while no \
                 template is loaded and no operation is running{RESERVATION_CAVEAT}"
            ),
        );
        assert!(still_locked(&hanging));
    }

    /// Two templates, one cut off before its turn: that one is named as a whole.
    #[tokio::test(start_paused = true)]
    async fn a_template_the_release_never_reached_is_named_as_a_whole() {
        let sess = McpSession::new(Config::default());
        let (targets, _hanging) = hosts_beside_a_hanging_one().await;
        {
            let mut guard = sess.session().lock().await;
            let report = report_on(guard.config.clone(), LOCK_RRID_A, targets);
            guard.templates.add(Box::new(report));
            let beta = locked_host("beta", MockConnection::new("beta")).await;
            let report = report_on(guard.config.clone(), LOCK_RRID_B, vec![beta]);
            guard.templates.add(Box::new(report));
        }
        let entry = sess.session().lock().await.templates.handle(LOCK_RRID_B);
        let _busy = entry.expect("loaded").lock_owned().await;

        let scope = CallScope::Templates(vec![LOCK_RRID_A.to_owned(), LOCK_RRID_B.to_owned()]);
        let note = forced_abort_note(
            &sess
                .unlock_after_abort(&scope, &CancellationToken::new(), ABORT_UNLOCK_BUDGET)
                .await,
        );

        assert_only_the_hanging_host_is_unknown(
            &note,
            &format!(
                "lock state unknown on hanging of {LOCK_RRID_A}; {LOCK_RRID_B} (release timed out)"
            ),
        );
        assert!(!note.contains("beta"), "{note}");
    }

    /// A host an attach left with a lock written is in no group, so
    /// only the note can tell the client about it, once however many templates
    /// left it.
    #[tokio::test]
    async fn a_forced_abort_names_a_host_an_attach_left() {
        use mtui_hosts::Target;
        use mtui_testreport::{ObsReport, TestReport, Unattached};
        use mtui_types::RequestReviewID;
        use mtui_types::enums::TargetState;

        let sess = McpSession::new(Config::default());
        for (rrid, hosts) in [(LOCK_RRID_A, &["h1", "h2"][..]), (LOCK_RRID_B, &["h1"])] {
            let mut guard = sess.session().lock().await;
            let mut report = ObsReport::new(guard.config.clone());
            report.base_mut().rrid = Some(RequestReviewID::parse(rrid).unwrap());
            for host in hosts {
                let conn = Box::new(MockConnection::new(*host));
                let mut target = Target::with_connection(*host, TargetState::Enabled, conn);
                target.lock("testing of x").await.expect("locked");
                let pool = false;
                report
                    .base_mut()
                    .unattached
                    .push(Unattached { target, pool });
            }
            guard.templates.add(Box::new(report));
        }

        let scope = CallScope::Templates(vec![LOCK_RRID_A.to_owned(), LOCK_RRID_B.to_owned()]);
        let summary = sess
            .unlock_after_abort(&scope, &CancellationToken::new(), ABORT_UNLOCK_BUDGET)
            .await;

        let note = forced_abort_note(&summary);
        assert!(
            note.ends_with(
                "; may still be locked: h1, h2, left by an unfinished `add_host` or load; the \
                 next `add_host`, or `unload`, tries to release it"
            ),
            "{note}"
        );
    }

    /// Blocks until `mock` records the exclusive lockfile create. Anti-vacuity
    /// guard: without it a cancel could land before the dispatch ever locked, and
    /// "the lock was released" would pass against a never-locked host.
    async fn await_locked(mock: &MockConnection, who: &str) {
        for _ in 0..2000 {
            if mock.sftp_ops().iter().any(|op| {
                matches!(op, MockSftpOp::Write { path, exclusive: true }
                    if path == &PathBuf::from(TARGET_LOCK_PATH))
            }) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("{who} never took the operation lock");
    }

    /// Whether `mock` recorded a lockfile removal.
    fn saw_unlock(mock: &MockConnection) -> bool {
        mock.sftp_ops()
            .iter()
            .any(|op| matches!(op, MockSftpOp::Remove(p) if p == &PathBuf::from(TARGET_LOCK_PATH)))
    }

    /// Whether the lockfile is still on `mock`'s (simulated) filesystem.
    fn still_locked(mock: &MockConnection) -> bool {
        mock.file_contents(TARGET_LOCK_PATH).is_some()
    }

    /// A lockfile line stamped with **this process's** identity: what a sibling
    /// template's (or another MCP session's) live hold looks like on a shared
    /// refhost, since wire ownership is per user + PID and so reads back as
    /// "mine" to every host group in this process. `Target::with_connection`
    /// builds its lock from `Config::default()`, so that is the identity to match.
    fn ours_lockfile() -> Vec<u8> {
        format!(
            "1700000000:{}:{}",
            Config::default().session_user,
            std::process::id()
        )
        .into_bytes()
    }

    /// A fan-out probe that takes the group's operation lock and then parks:
    /// [`Park::Forever`] never observes the cancellation seam (so the cancel must
    /// force-abort it, stranding the lock — the #405 shape), [`Park::Seam`]
    /// unwinds cooperatively, and [`Park::Gate`] waits for a test-issued permit
    /// then runs its own `unlock()` (a well-behaved concurrent job).
    ///
    /// The gate is a [`Semaphore`](tokio::sync::Semaphore), not a `Notify`,
    /// because a permit is *stored*: a release issued before the body reaches the
    /// await is still observed, where `notify_waiters` would be lost and hang.
    enum Park {
        Forever,
        Seam,
        Gate(Arc<tokio::sync::Semaphore>),
    }

    struct LockAndPark {
        park: Park,
        /// Park only while acting for this template; every other template locks
        /// and returns at once. `None` parks on the first template it reaches —
        /// which, on a fan-out, means later templates never run at all.
        park_rrid: Option<String>,
    }

    impl LockAndPark {
        /// Locks the whole group with no comment (an ordinary operation hold).
        fn new(park: Park) -> Self {
            Self {
                park,
                park_rrid: None,
            }
        }

        /// As [`new`](Self::new) but parks only for `rrid`, so a fan-out gets
        /// through every template and each ends up holding its own lock.
        fn parking_on(park: Park, rrid: &str) -> Self {
            Self {
                park,
                park_rrid: Some(rrid.to_owned()),
            }
        }
    }

    #[async_trait::async_trait]
    impl mtui_core::Command for LockAndPark {
        fn name(&self) -> &'static str {
            "lock_and_park_probe"
        }
        fn scope(&self) -> mtui_core::Scope {
            mtui_core::Scope::Fanout
        }
        async fn call(
            &self,
            session: &mut Session,
            _args: &clap::ArgMatches,
        ) -> mtui_core::CommandResult {
            let rrid = session.metadata().id();
            session.targets_mut().lock("", None).await;
            if self.park_rrid.as_ref().is_some_and(|r| *r != rrid) {
                return Ok(());
            }
            match &self.park {
                Park::Forever => {
                    // Blocked mid host-op: never reaches the seam, so only the
                    // hard abort stops it and its `unlock()` never runs.
                    tokio::time::sleep(Duration::from_secs(600)).await;
                }
                Park::Seam => {
                    session.cancel_token().cancelled().await;
                    return Err(CommandError::Cancelled(String::new()));
                }
                Park::Gate(gate) => {
                    let _permit = gate.acquire().await.expect("gate not closed");
                    session.targets_mut().unlock(None).await;
                }
            }
            Ok(())
        }
    }

    fn registry_with_probe(probe: LockAndPark) -> Arc<Registry> {
        let mut registry = register_all();
        registry.register(Arc::new(probe));
        Arc::new(registry)
    }

    /// A session-level probe that locks every loaded template's group and
    /// then parks for good. It addresses no template, so its dispatch records
    /// no scope and a forced cancel falls back to every loaded template and
    /// the sentinel.
    struct UnscopedLockAndPark;

    #[async_trait::async_trait]
    impl mtui_core::Command for UnscopedLockAndPark {
        fn name(&self) -> &'static str {
            "unscoped_lock_and_park_probe"
        }
        fn scope(&self) -> mtui_core::Scope {
            mtui_core::Scope::Single
        }
        fn reads_resolved_report(&self) -> bool {
            false
        }
        async fn call(
            &self,
            session: &mut Session,
            _args: &clap::ArgMatches,
        ) -> mtui_core::CommandResult {
            for rrid in session.templates.rrids() {
                if let Some(entry) = session.templates.handle(&rrid) {
                    entry.lock().await.base_mut().targets.lock("", None).await;
                }
            }
            tokio::time::sleep(Duration::from_secs(600)).await;
            Ok(())
        }
    }

    fn registry_with_unscoped_probe() -> Arc<Registry> {
        let mut registry = register_all();
        registry.register(Arc::new(UnscopedLockAndPark));
        Arc::new(registry)
    }

    const HISTORY_LOG: &str = "/var/log/mtui.log";

    /// The rows of `mock`'s history file, without their timestamps and user.
    fn history_rows(mock: &MockConnection) -> Vec<String> {
        String::from_utf8(mock.file_contents(HISTORY_LOG).unwrap_or_default())
            .expect("utf-8")
            .lines()
            .map(|l| l.splitn(3, ':').nth(2).expect("a row").to_owned())
            .collect()
    }

    /// A session with [`LOCK_RRID_A`] loaded on SLES 15 hosts over `mocks`, and
    /// the id of an `update` job started on them.
    async fn started_update(
        registry: &Arc<Registry>,
        mocks: &[(&str, MockConnection)],
    ) -> (Arc<McpSession>, String) {
        let sess = McpSession::new(test_config());
        let job = started_update_on(&sess, registry, mocks).await;
        (sess, job)
    }

    /// [`started_update`] on a session of the caller's.
    async fn started_update_on(
        sess: &Arc<McpSession>,
        registry: &Arc<Registry>,
        mocks: &[(&str, MockConnection)],
    ) -> String {
        use mtui_testreport::TestReport;
        use mtui_types::system::{System, SystemProduct};

        let product = || SystemProduct::new("SLES", "15.5", "x86_64");
        let targets = mocks
            .iter()
            .map(|(name, mock)| {
                let state = mtui_types::enums::TargetState::Enabled;
                let mut t =
                    mtui_hosts::Target::with_connection(*name, state, Box::new(mock.clone()));
                t.set_system(System::new(product(), Default::default(), false), false);
                t
            })
            .collect();
        {
            let mut guard = sess.session().lock().await;
            let mut report = report_on(guard.config.clone(), LOCK_RRID_A, targets);
            let base = report.base_mut();
            let version = ("pkg-a".to_owned(), "2.0-1".to_owned());
            base.packages
                .insert("SLES:15".to_owned(), [version].into_iter().collect());
            base.update_repos
                .insert(product(), "https://example/repo".to_owned());
            guard.templates.add(Box::new(report));
        }
        let argv = [
            "-T",
            LOCK_RRID_A,
            "--noprepare",
            "--allow-removal",
            "--allow-unassigned",
        ];
        sess.start_job(
            Arc::clone(registry),
            "update",
            argv.map(str::to_owned).to_vec(),
        )
        .expect("update started")
    }

    async fn sent(host: &MockConnection, command: &str) {
        while !host.commands().iter().any(|c| c == command) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Cancels `job` while the session is busy, so that its release is skipped.
    async fn cancel_without_release(sess: &Arc<McpSession>, job: &str) {
        let _busy = sess.session().lock().await;
        let reply = sess
            .job_cancel_with_budget(job, Duration::from_millis(50))
            .await
            .expect("cancelled");
        assert!(reply.contains("the session was busy"), "fixture: {reply}");
    }

    fn plain_host(name: &str) -> MockConnection {
        MockConnection::new(name).with_default(mtui_types::hostlog::CommandLog::new(
            "",
            "pkg-a = 1.0-1\n",
            "",
            0,
            0,
        ))
    }

    /// The patch command an `update` sends, and its host after it completed.
    async fn completed_update(
        registry: &Arc<Registry>,
    ) -> (String, MockConnection, Arc<McpSession>) {
        let mock = plain_host("h1");
        let (sess, job) = started_update(registry, &[("h1", mock.clone())]).await;
        let done = sess.job_result_wait(&job, Duration::from_secs(60)).await;
        let patch = mock
            .commands()
            .into_iter()
            .find(|c| c.contains("zypper") && c.contains("patch"));
        (patch.unwrap_or_else(|| panic!("{done:?}")), mock, sess)
    }

    /// The patch still runs on h1 and is done on h2; h3 never got it.
    #[tokio::test(start_paused = true)]
    #[serial_test::serial(osc_config_env)]
    async fn an_update_aborted_during_its_patch_leaves_its_history_row() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let registry = Arc::new(register_all());
        let (patch, _, _) = completed_update(&registry).await;
        let running = plain_host("h1").with_blocking_command(patch.clone(), Arc::default());
        let done = plain_host("h2");
        let unsent = plain_host("h3").with_unsent(patch.clone());
        let mocks = [
            ("h1", running.clone()),
            ("h2", done.clone()),
            ("h3", unsent.clone()),
        ];
        let (sess, job) = started_update(&registry, &mocks).await;
        while !(running.commands().contains(&patch) && done.commands().contains(&patch)) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(history_rows(&done).is_empty(), "fixture: written early");

        let reply = sess.job_cancel(&job).await.expect("cancelled");

        assert!(reply.contains("forced abort"), "{reply}");
        assert!(reply.contains("unlocked: h1, h2, h3"), "{reply}");
        for host in [&running, &done] {
            assert!(!still_locked(host));
            assert_eq!(history_rows(host), [format!("update:{LOCK_RRID_A}:pkg-a")]);
        }
        assert_eq!(history_rows(&unsent), [""; 0]);
    }

    #[tokio::test(start_paused = true)]
    #[serial_test::serial(osc_config_env)]
    async fn an_abort_after_an_update_does_not_repeat_its_history_row() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let (_, host, sess) = completed_update(&Arc::new(register_all())).await;
        let row = [format!("update:{LOCK_RRID_A}:pkg-a")];
        assert_eq!(history_rows(&host), row);

        let scope = CallScope::Templates(vec![LOCK_RRID_A.to_owned()]);
        let job = lock_unpoisoned(&sess.jobs).values().next().cloned();
        let by = lock_unpoisoned(&job.expect("the update")).cancel.clone();
        sess.unlock_after_abort(&scope, &by, ABORT_UNLOCK_BUDGET)
            .await;

        assert_eq!(history_rows(&host), row);
    }

    fn owed_row() -> Vec<String> {
        vec!["update".to_owned(), "pkg-a".to_owned()]
    }

    /// A locked host the aborted `update` dispatch `by` left owing its history row.
    async fn owing_host(
        name: &str,
        conn: MockConnection,
        by: &CancellationToken,
    ) -> mtui_hosts::Target {
        let mut target = locked_host(name, conn).await;
        target.note_unwritten_row(by.clone(), owed_row());
        target
    }

    /// [`owing_host`] without a lock.
    fn owing_unlocked_host(
        name: &str,
        conn: MockConnection,
        by: &CancellationToken,
    ) -> mtui_hosts::Target {
        let state = mtui_types::enums::TargetState::Enabled;
        let mut target = mtui_hosts::Target::with_connection(name, state, Box::new(conn));
        target.note_unwritten_row(by.clone(), owed_row());
        target
    }

    /// The write hangs on one host: its lock and every other one are released,
    /// also when the budget ends during the write or `max_parallel` is 1.
    #[tokio::test(start_paused = true)]
    async fn a_hanging_history_write_holds_up_no_lock_release() {
        use mtui_testreport::TestReport;

        let by = CancellationToken::new();
        let cut = ABORT_HISTORY_LIMIT / 2;
        for (budget, took, two, max_parallel) in [
            (ABORT_UNLOCK_BUDGET, ABORT_HISTORY_LIMIT, true, 0),
            (cut, cut, false, 0),
            (cut, cut, false, 1),
        ] {
            let hung = MockConnection::new("hung").with_blocking_sftp_append(Arc::default());
            let (next, beta) = (MockConnection::new("next"), MockConnection::new("beta"));
            let sess = McpSession::new(Config::default());
            let mut scope = vec![LOCK_RRID_A.to_owned()];
            {
                let mut guard = sess.session().lock().await;
                let targets = vec![
                    owing_host("hung", hung.clone(), &by).await,
                    owing_host("next", next.clone(), &by).await,
                ];
                let mut report = report_on(guard.config.clone(), LOCK_RRID_A, targets);
                report.base_mut().targets.set_max_parallel(max_parallel);
                guard.templates.add(Box::new(report));
                if two {
                    let targets = vec![locked_host("beta", beta.clone()).await];
                    let report = report_on(guard.config.clone(), LOCK_RRID_B, targets);
                    guard.templates.add(Box::new(report));
                    scope.push(LOCK_RRID_B.to_owned());
                }
            }
            let started = tokio::time::Instant::now();

            let summary = sess
                .unlock_after_abort(&CallScope::Templates(scope), &by, budget)
                .await;

            assert_eq!(started.elapsed(), took);
            let unlocked = if two {
                "hung, next, beta"
            } else {
                "hung, next"
            };
            assert_eq!(
                summary.clause(),
                Some(format!("unlocked: {unlocked}")),
                "{summary:?}"
            );
            assert!(![&hung, &next, &beta].into_iter().any(still_locked));
            assert_eq!(history_rows(&next), ["update:pkg-a"]);
        }
    }

    /// A host whose release hangs costs no other host its row, held lock or not.
    #[tokio::test(start_paused = true)]
    async fn a_hanging_release_costs_no_other_host_its_history_row() {
        let by = CancellationToken::new();
        let hung = MockConnection::new("h1").with_blocking_sftp_remove(Arc::default());
        let (locked, bare) = (MockConnection::new("h2"), MockConnection::new("h3"));
        let sess = McpSession::new(Config::default());
        {
            let mut guard = sess.session().lock().await;
            let targets = vec![
                owing_host("h1", hung.clone(), &by).await,
                owing_host("h2", locked.clone(), &by).await,
                owing_unlocked_host("h3", bare.clone(), &by),
            ];
            let report = report_on(guard.config.clone(), LOCK_RRID_A, targets);
            guard.templates.add(Box::new(report));
        }

        let scope = CallScope::Templates(vec![LOCK_RRID_A.to_owned()]);
        let summary = sess
            .unlock_after_abort(&scope, &by, ABORT_UNLOCK_BUDGET)
            .await;

        assert_eq!(summary.unlocked, ["h2"], "{summary:?}");
        let unknown = [(LOCK_RRID_A.to_owned(), vec!["h1".to_owned()])];
        assert_eq!(summary.unknown, unknown, "{summary:?}");
        for host in [&locked, &bare] {
            assert_eq!(history_rows(host), ["update:pkg-a"]);
        }
        assert_eq!(history_rows(&hung), [""; 0]);
    }

    #[tokio::test]
    async fn a_release_after_a_panic_writes_the_owed_history_row() {
        let by = CancellationToken::new();
        let conn = MockConnection::new("h1");
        let sess = McpSession::new(Config::default());
        {
            let mut guard = sess.session().lock().await;
            let targets = vec![owing_host("h1", conn.clone(), &by).await];
            let report = report_on(guard.config.clone(), LOCK_RRID_A, targets);
            guard.templates.add(Box::new(report));
        }

        let scope = CallScope::Templates(vec![LOCK_RRID_A.to_owned()]);
        let summary = sess.release_after_panic(&scope, &by, false).await;

        assert_eq!(summary.unlocked, ["h1"], "{summary:?}");
        assert_eq!(history_rows(&conn), ["update:pkg-a"]);
    }

    /// Leaves its hosts owing a history row, then panics or parks for good.
    struct OweAndEnd {
        panics: bool,
    }

    #[async_trait::async_trait]
    impl mtui_core::Command for OweAndEnd {
        fn name(&self) -> &'static str {
            "owe_and_end_probe"
        }
        fn scope(&self) -> mtui_core::Scope {
            mtui_core::Scope::Fanout
        }
        async fn call(
            &self,
            session: &mut Session,
            _args: &clap::ArgMatches,
        ) -> mtui_core::CommandResult {
            let targets = session.targets_mut();
            let by = targets.cancel_token();
            for target in targets.targets_mut() {
                target.note_unwritten_row(by.clone(), owed_row());
            }
            targets.lock("", None).await;
            assert!(!self.panics, "{PANIC_MARKER} owing a row");
            tokio::time::sleep(Duration::from_secs(600)).await;
            Ok(())
        }
    }

    /// A panicked call and a client-cancelled one, on the scoped path and on the
    /// exclusive one, whose release also visits a template with an older row.
    #[tokio::test(start_paused = true)]
    async fn a_cut_off_call_writes_the_row_it_owes_and_no_older_one() {
        for (panics, scoped) in [(true, true), (true, false), (false, true), (false, false)] {
            let (own, older) = (MockConnection::new("h1"), MockConnection::new("h2"));
            let sess = session(test_config());
            load_with_hosts(&sess, LOCK_RRID_A, &[("h1", own.clone())]).await;
            {
                let mut guard = sess.session().lock().await;
                let targets =
                    vec![owing_host("h2", older.clone(), &CancellationToken::new()).await];
                let report = report_on(guard.config.clone(), LOCK_RRID_B, targets);
                guard.templates.add(Box::new(report));
            }
            let registry = registry_with(OweAndEnd { panics });
            let argv = if scoped {
                vec!["-T".to_owned(), LOCK_RRID_A.to_owned()]
            } else {
                Vec::new()
            };
            let client_ct = CancellationToken::new();

            if panics {
                sess.run_command(&registry, "owe_and_end_probe", &argv)
                    .await
                    .expect_err("a panicked call fails");
            } else {
                let call = sess.run_command_client_cancellable(
                    &registry,
                    "owe_and_end_probe",
                    &argv,
                    None,
                    DEFAULT_PROGRESS_INTERVAL,
                    &client_ct,
                    None,
                );
                let cancel = async {
                    await_locked(&own, "h1").await;
                    client_ct.cancel();
                };
                let (outcome, ()) = tokio::join!(call, cancel);
                assert!(matches!(outcome, ToolOutcome::Aborted(_)), "fixture");
            }

            let case = format!("panics: {panics}, scoped: {scoped}");
            assert_eq!(history_rows(&own), ["update:pkg-a"], "{case}");
            assert_eq!(still_locked(&older), scoped, "fixture: {case}");
            assert_eq!(history_rows(&older), [""; 0], "{case}");
        }
    }

    /// The release after the `update` never got to its row; an unrelated abort
    /// must not date it later than the patch.
    #[tokio::test(start_paused = true)]
    #[serial_test::serial(osc_config_env)]
    async fn a_later_abort_does_not_write_the_row_an_earlier_release_missed() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let registry = Arc::new(register_all());
        let (patch, _, _) = completed_update(&registry).await;
        let host = plain_host("h1").with_run_delay(Duration::from_secs(3));
        let (sess, job) = started_update(&registry, &[("h1", host.clone())]).await;
        sent(&host, &patch).await;
        cancel_without_release(&sess, &job).await;

        let argv = ["-T", LOCK_RRID_A, "uptime"].map(str::to_owned).to_vec();
        let job = sess
            .start_job(Arc::clone(&registry), "run", argv)
            .expect("run started");
        sent(&host, "uptime").await;
        let reply = sess.job_cancel(&job).await.expect("cancelled");

        assert!(reply.contains("forced abort"), "fixture: {reply}");
        assert_eq!(history_rows(&host), [""; 0]);
    }

    /// As above, but the later command never got to the template of the `update`.
    #[tokio::test(start_paused = true)]
    #[serial_test::serial(osc_config_env)]
    async fn an_abort_before_the_updated_template_does_not_write_its_missed_row() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let registry = Arc::new(register_all());
        let (patch, _, _) = completed_update(&registry).await;
        let alpha = plain_host("h1").with_run_delay(Duration::from_secs(3));
        let beta = plain_host("h2").with_run_delay(Duration::from_secs(3));
        let sess = McpSession::new(test_config());
        load_with_hosts(&sess, LOCK_RRID_B, &[("h2", beta.clone())]).await;
        let job = started_update_on(&sess, &registry, &[("h1", alpha.clone())]).await;
        sent(&alpha, &patch).await;
        cancel_without_release(&sess, &job).await;

        let argv = ["--all-templates", "uptime"].map(str::to_owned).to_vec();
        let job = sess
            .start_job(Arc::clone(&registry), "run", argv)
            .expect("run started");
        sent(&beta, "uptime").await;
        assert!(!alpha.commands().iter().any(|c| c == "uptime"), "fixture");
        let reply = sess.job_cancel(&job).await.expect("cancelled");

        assert!(reply.contains("forced abort"), "fixture: {reply}");
        assert_eq!(history_rows(&alpha), [""; 0]);
    }

    /// The queued command gets the template before the release does.
    #[tokio::test(start_paused = true)]
    #[serial_test::serial(osc_config_env)]
    async fn a_command_queued_behind_an_aborted_update_does_not_cost_its_history_row() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let registry = Arc::new(register_all());
        let (patch, _, _) = completed_update(&registry).await;
        let host = plain_host("h1").with_blocking_command(patch.clone(), Arc::default());
        let (sess, job) = started_update(&registry, &[("h1", host.clone())]).await;
        sent(&host, &patch).await;
        let argv = ["-T", LOCK_RRID_A, "uptime"].map(str::to_owned).to_vec();
        let queued = sess
            .start_job(Arc::clone(&registry), "run", argv)
            .expect("run started");
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert!(!host.commands().iter().any(|c| c == "uptime"), "fixture");

        let reply = sess.job_cancel(&job).await.expect("cancelled");

        assert!(reply.contains("forced abort"), "fixture: {reply}");
        let ran = sess.job_result_wait(&queued, Duration::from_secs(60)).await;
        assert!(ran.is_ok(), "fixture: {ran:?}");
        sent(&host, "uptime").await;
        assert_eq!(history_rows(&host), [format!("update:{LOCK_RRID_A}:pkg-a")]);
    }

    /// Two templates whose row write hangs leave the third its release. The budget
    /// runs on the real clock, which stands still here, so the time is compared.
    #[tokio::test(start_paused = true)]
    async fn hung_history_writes_leave_a_later_template_its_release() {
        let by = CancellationToken::new();
        let sess = McpSession::new(Config::default());
        let last = MockConnection::new("last");
        let mut scope = Vec::new();
        {
            let mut guard = sess.session().lock().await;
            for (rrid, name) in [(LOCK_RRID_A, "h1"), (LOCK_RRID_B, "h2")] {
                let hung = MockConnection::new(name).with_blocking_sftp_append(Arc::default());
                let targets = vec![owing_host(name, hung, &by).await];
                let report = report_on(guard.config.clone(), rrid, targets);
                guard.templates.add(Box::new(report));
                scope.push(rrid.to_owned());
            }
            let rrid = "SUSE:Maintenance:3:1";
            let targets = vec![locked_host("last", last.clone()).await];
            let report = report_on(guard.config.clone(), rrid, targets);
            guard.templates.add(Box::new(report));
            scope.push(rrid.to_owned());
        }

        let started = tokio::time::Instant::now();
        let summary = sess
            .unlock_after_abort(&CallScope::Templates(scope), &by, ABORT_UNLOCK_BUDGET)
            .await;

        let took = started.elapsed();
        assert!(took < ABORT_UNLOCK_BUDGET, "{took:?}");
        assert_eq!(summary.unlocked, ["h1", "h2", "last"], "{summary:?}");
        assert!(summary.unknown.is_empty(), "{summary:?}");
        assert!(!still_locked(&last));
    }

    /// No lock was left to release, so none is in doubt.
    #[tokio::test(start_paused = true)]
    async fn a_budget_that_ends_in_a_history_write_leaves_no_lock_in_doubt() {
        let by = CancellationToken::new();
        let hung = MockConnection::new("h1").with_blocking_sftp_append(Arc::default());
        let sess = McpSession::new(Config::default());
        {
            let mut guard = sess.session().lock().await;
            let targets = vec![owing_unlocked_host("h1", hung, &by)];
            let report = report_on(guard.config.clone(), LOCK_RRID_A, targets);
            guard.templates.add(Box::new(report));
        }

        let scope = CallScope::Templates(vec![LOCK_RRID_A.to_owned()]);
        let cut = ABORT_HISTORY_LIMIT / 2;
        let started = tokio::time::Instant::now();
        let summary = sess.unlock_after_abort(&scope, &by, cut).await;

        assert_eq!(started.elapsed(), cut, "fixture: the write did not hang");
        assert_eq!(summary.clause(), None, "{summary:?}");
    }

    /// The link was up at the abort, so the patch had been sent.
    #[tokio::test]
    async fn a_link_lost_during_the_release_does_not_cost_the_history_row() {
        let by = CancellationToken::new();
        let conn = MockConnection::new("h1").with_link_lost_on_open(TARGET_LOCK_PATH, 1);
        let sess = McpSession::new(Config::default());
        {
            let mut guard = sess.session().lock().await;
            let targets = vec![owing_host("h1", conn.clone(), &by).await];
            let report = report_on(guard.config.clone(), LOCK_RRID_A, targets);
            guard.templates.add(Box::new(report));
        }

        let scope = CallScope::Templates(vec![LOCK_RRID_A.to_owned()]);
        let summary = sess
            .unlock_after_abort(&scope, &by, ABORT_UNLOCK_BUDGET)
            .await;

        assert_eq!(summary.failed.len(), 1, "fixture: {summary:?}");
        assert_eq!(history_rows(&conn), ["update:pkg-a"]);
    }

    /// `scope_argv` pins an unscoped argv and leaves an already-scoped one
    /// alone — including `--all-templates`, which *conflicts with* `-T` and
    /// would turn the dispatch into a parse error rather than scoping it.
    #[test]
    fn scope_argv_pins_only_an_unscoped_argv() {
        assert_eq!(
            scope_argv("R:1", &["true".to_owned()]),
            vec!["-T".to_owned(), "R:1".to_owned(), "true".to_owned()],
            "prepended, so a REMAINDER positional cannot swallow it"
        );
        for already in [
            vec!["-T".to_owned(), "R:2".to_owned()],
            vec!["--template".to_owned(), "R:2".to_owned()],
            vec!["--all-templates".to_owned()],
            vec!["--all-templates=false".to_owned()],
        ] {
            assert_eq!(
                scope_argv("R:1", &already),
                already,
                "an explicit scope flag must be left alone"
            );
        }
    }

    /// A probe that records the `-T` value its dispatch was given.
    struct RecordTemplate(Arc<StdMutex<Vec<Option<String>>>>);

    #[async_trait::async_trait]
    impl mtui_core::Command for RecordTemplate {
        fn name(&self) -> &'static str {
            "record_template_probe"
        }
        fn scope(&self) -> mtui_core::Scope {
            mtui_core::Scope::Fanout
        }
        async fn call(
            &self,
            _session: &mut Session,
            args: &clap::ArgMatches,
        ) -> mtui_core::CommandResult {
            self.0
                .lock()
                .unwrap()
                .push(args.get_one::<String>("template").cloned());
            Ok(())
        }
    }

    /// A backgrounded single-template job dispatches **pinned** to the template
    /// its record names: resolution happens at mint and dispatch later, so an
    /// unpinned argv lets a `load_template` in between widen the dispatch beyond
    /// the record, and a cancel would then release only the recorded template's
    /// locks while reporting success.
    #[tokio::test]
    async fn start_jobs_pins_the_single_template_dispatch_to_its_record() {
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let sess = session(Config::default());
        load_with_hosts(&sess, LOCK_RRID_A, &[]).await;
        let mut registry = register_all();
        registry.register(Arc::new(RecordTemplate(Arc::clone(&seen))));

        let ids = sess
            .start_jobs(Arc::new(registry), "record_template_probe", Vec::new())
            .await
            .expect("start_jobs succeeds");
        assert_eq!(ids.len(), 1);
        for _ in 0..2000 {
            if sess
                .job_status_wait(&ids[0], Duration::ZERO)
                .await
                .expect("job exists")
                .state
                != JobState::Running
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            sess.job_status_wait(&ids[0], Duration::ZERO)
                .await
                .unwrap()
                .state,
            JobState::Done
        );
        assert_eq!(
            *seen.lock().unwrap(),
            vec![Some(LOCK_RRID_A.to_owned())],
            "the dispatch must carry the template the job recorded"
        );
    }

    /// A probe that addresses no template and records whether a `-T` reached it.
    struct RecordNoTemplate(Arc<StdMutex<Vec<Option<String>>>>);

    #[async_trait::async_trait]
    impl mtui_core::Command for RecordNoTemplate {
        fn name(&self) -> &'static str {
            "record_no_template_probe"
        }
        fn scope(&self) -> mtui_core::Scope {
            mtui_core::Scope::Single
        }
        fn reads_resolved_report(&self) -> bool {
            false
        }
        async fn call(
            &self,
            _session: &mut Session,
            args: &clap::ArgMatches,
        ) -> mtui_core::CommandResult {
            self.0.lock().unwrap().push(
                args.try_get_one::<String>("template")
                    .ok()
                    .flatten()
                    .cloned(),
            );
            Ok(())
        }
    }

    /// A backgrounded session-level command (`load_template` is one) is not
    /// pinned to whichever template was active at mint: its parser declares no
    /// `-T`, so the pin would be a parse error at dispatch, and it records no
    /// scope (#597).
    #[tokio::test]
    async fn start_jobs_does_not_pin_a_session_level_command() {
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let sess = session(Config::default());
        load_with_hosts(&sess, LOCK_RRID_A, &[]).await;
        let mut registry = register_all();
        registry.register(Arc::new(RecordNoTemplate(Arc::clone(&seen))));

        let ids = sess
            .start_jobs(Arc::new(registry), "record_no_template_probe", Vec::new())
            .await
            .expect("start_jobs succeeds");
        assert_eq!(ids.len(), 1);
        for _ in 0..2000 {
            if sess
                .job_status_wait(&ids[0], Duration::ZERO)
                .await
                .expect("job exists")
                .state
                != JobState::Running
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            sess.job_status_wait(&ids[0], Duration::ZERO)
                .await
                .unwrap()
                .state,
            JobState::Done
        );
        assert_eq!(*seen.lock().unwrap(), vec![None]);
        let jobs = sess.jobs.lock().unwrap();
        assert_eq!(jobs[&ids[0]].lock().unwrap().scope, CallScope::None);
    }

    /// A probe that leaves each host as an attach without a testing lock does,
    /// then parks for good.
    struct AttachAndPark;

    #[async_trait::async_trait]
    impl mtui_core::Command for AttachAndPark {
        fn name(&self) -> &'static str {
            "attach_and_park_probe"
        }
        fn scope(&self) -> mtui_core::Scope {
            mtui_core::Scope::Fanout
        }
        async fn call(
            &self,
            session: &mut Session,
            _args: &clap::ArgMatches,
        ) -> mtui_core::CommandResult {
            for target in session.targets_mut().targets_mut() {
                let _ = target.lock("testing of x").await;
                target.set_missing_lock(Some("why".to_owned()));
            }
            tokio::time::sleep(Duration::from_secs(600)).await;
            Ok(())
        }
    }

    /// Only the abort of the call that attached the host names it, and only
    /// where no lock came of the attach and no other clause names it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn forced_cancel_names_a_host_attached_without_a_testing_lock_once() {
        let path = TARGET_LOCK_PATH;
        let refused = MockConnection::new("refused").with_exclusive_write_error(path);
        let stuck = MockConnection::new("stuck")
            .with_exclusive_write_left_empty(path)
            .with_mtime(path, 1)
            .failing_sftp_remove();
        // Its line landed, which only the release gets to read.
        let landed = MockConnection::new("landed")
            .with_exclusive_write_unanswered(path)
            .with_open_error_after_create(path);
        let locked = MockConnection::new("z-locked");
        let sess = session(Config::default());
        load_with_hosts(
            &sess,
            LOCK_RRID_A,
            &[
                ("landed", landed),
                ("refused", refused.clone()),
                ("stuck", stuck),
                ("z-locked", locked.clone()),
            ],
        )
        .await;
        let mut registry = register_all();
        registry.register(Arc::new(AttachAndPark));
        registry.register(Arc::new(LockAndPark::new(Park::Forever)));
        let registry = Arc::new(registry);
        let abort = async |probe: &str, seen: &MockConnection| {
            let creates = |c: &MockConnection| {
                let create = |op: &MockSftpOp| {
                    matches!(
                        op,
                        MockSftpOp::Write {
                            exclusive: true,
                            ..
                        }
                    )
                };
                c.sftp_ops().iter().filter(|op| create(op)).count()
            };
            let before = creates(seen);
            let ids = sess
                .start_jobs(Arc::clone(&registry), probe, vec![])
                .await
                .expect("start_jobs succeeds");
            while creates(seen) == before {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            sess.job_cancel(&ids[0]).await.expect("cancel succeeds")
        };

        let msg = abort("attach_and_park_probe", &locked).await;

        assert!(
            msg.contains("; refused: attached without a confirmed testing lock (why)"),
            "{msg}"
        );
        assert_eq!(msg.matches("attached without").count(), 1, "{msg}");
        assert!(msg.contains("unlock FAILED on stuck ("), "{msg}");

        let msg = abort("lock_and_park_probe", &refused).await;

        assert!(msg.contains("forced abort"), "fixture: {msg}");
        assert!(!msg.contains("attached without"), "{msg}");
    }

    #[test]
    fn a_host_another_clause_names_is_not_named_as_attached_without_a_lock() {
        let why = || vec![("h1".to_owned(), "why".to_owned())];
        let named = |summary: AbortUnlock| {
            let summary = AbortUnlock {
                unconfirmed: why(),
                ..summary
            };
            summary
                .clause()
                .expect("a clause")
                .contains("attached without")
        };
        let hosts = || vec!["h1".to_owned()];
        for summary in [
            AbortUnlock {
                contended: vec![("h1".to_owned(), LockOwner::default())],
                ..Default::default()
            },
            AbortUnlock {
                failed: why(),
                ..Default::default()
            },
            AbortUnlock {
                unattached: hosts(),
                ..Default::default()
            },
            AbortUnlock {
                unknown: vec![(LOCK_RRID_A.to_owned(), hosts())],
                ..Default::default()
            },
        ] {
            assert!(!named(summary));
        }
        assert!(named(AbortUnlock::default()));
        // Its leftover file is gone, and so is the only lock it had.
        assert!(named(AbortUnlock {
            unlocked: hosts(),
            ..Default::default()
        }));
    }

    /// #405 headline: a job force-aborted mid host-operation has its lock
    /// released on every host of the template it was scoped to, and the reply
    /// names them. Driven through the real `run`, where the abort genuinely
    /// lands between `lock_selected` and `unlock_selected`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn forced_cancel_releases_the_stranded_operation_lock() {
        let alpha = MockConnection::new("host-alpha").with_run_delay(Duration::from_secs(600));
        let beta = MockConnection::new("host-beta").with_run_delay(Duration::from_secs(600));

        let sess = session(Config::default());
        load_with_hosts(
            &sess,
            LOCK_RRID_A,
            &[("host-alpha", alpha.clone()), ("host-beta", beta.clone())],
        )
        .await;
        let registry = Arc::new(register_all());

        let ids = sess
            .start_jobs(Arc::clone(&registry), "run", vec!["true".to_owned()])
            .await
            .expect("start_jobs succeeds");
        assert_eq!(ids.len(), 1, "one template -> one job: {ids:?}");
        await_locked(&alpha, "host-alpha").await;
        await_locked(&beta, "host-beta").await;

        let msg = sess.job_cancel(&ids[0]).await.expect("cancel succeeds");
        assert!(msg.contains("forced abort"), "got: {msg}");
        assert!(
            msg.contains("unlocked: host-alpha, host-beta"),
            "the reply must name the hosts it unlocked: {msg}"
        );
        assert!(saw_unlock(&alpha), "host-alpha's lock was never removed");
        assert!(saw_unlock(&beta), "host-beta's lock was never removed");
        assert!(!still_locked(&alpha), "host-alpha is still locked");
        assert!(!still_locked(&beta), "host-beta is still locked");
    }

    /// The hosts of `rrid`'s report.
    async fn hosts_of(sess: &McpSession, rrid: &str) -> Vec<String> {
        let entry = sess.session().lock().await.templates.handle(rrid);
        let report = entry.expect("loaded").lock_owned().await;
        report.base().targets.names()
    }

    /// Gives `rrid`'s hosts a product, without which no uninstall is planned.
    async fn set_products(sess: &McpSession, rrid: &str) {
        use mtui_types::{SystemProduct, system::System};
        let entry = sess.session().lock().await.templates.handle(rrid);
        let mut report = entry.expect("loaded").lock_owned().await;
        for target in report.base_mut().targets.targets_mut() {
            let product = SystemProduct::new("SLES", "15.5", "x86_64");
            target.set_system(System::new(product, Default::default(), false), false);
        }
    }

    /// As for `run`, for a command that moves its hosts out of the report while
    /// it runs, with every host selected and with only one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn forced_cancel_of_a_splitting_command_unlocks_and_keeps_the_hosts() {
        for (argv, unlocked) in [
            (vec!["pkg"], "unlocked: host-alpha, host-beta"),
            (vec!["-t", "host-alpha", "pkg"], "unlocked: host-alpha"),
        ] {
            let alpha = MockConnection::new("host-alpha").with_run_delay(Duration::from_secs(600));
            let beta = MockConnection::new("host-beta").with_run_delay(Duration::from_secs(600));
            let sess = session(Config::default());
            load_with_hosts(
                &sess,
                LOCK_RRID_A,
                &[("host-alpha", alpha.clone()), ("host-beta", beta.clone())],
            )
            .await;
            set_products(&sess, LOCK_RRID_A).await;
            let all = !argv.contains(&"-t");

            let ids = sess
                .start_jobs(
                    Arc::new(register_all()),
                    "uninstall",
                    argv.into_iter().map(str::to_owned).collect(),
                )
                .await
                .expect("start_jobs succeeds");
            await_locked(&alpha, "host-alpha").await;
            if all {
                await_locked(&beta, "host-beta").await;
            }

            let msg = sess.job_cancel(&ids[0]).await.expect("cancel succeeds");
            assert!(msg.contains("forced abort"), "got: {msg}");
            assert!(
                msg.trim_end_matches([')', '.']).ends_with(unlocked),
                "the reply must name the hosts it unlocked: {msg}"
            );
            assert!(!still_locked(&alpha), "host-alpha is still locked");
            assert!(!still_locked(&beta), "host-beta is still locked");
            assert_eq!(
                hosts_of(&sess, LOCK_RRID_A).await,
                ["host-alpha", "host-beta"]
            );
        }
    }

    /// The exclusive dispatch path: an aborted unscoped fan-out leaves the
    /// canonical session holding the active entry's guard, so the release must
    /// drop it first — otherwise `job_cancel` deadlocks on the entry, and every
    /// later scoped dispatch on the template is refused as `template busy`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn forced_cancel_on_the_exclusive_path_unlocks_and_clears_the_active_guard() {
        let alpha = MockConnection::new("host-alpha");
        let beta = MockConnection::new("host-beta");

        let sess = session(Config::default());
        load_with_hosts(&sess, LOCK_RRID_A, &[("host-alpha", alpha.clone())]).await;
        load_with_hosts(&sess, LOCK_RRID_B, &[("host-beta", beta.clone())]).await;

        let registry = registry_with_probe(LockAndPark::new(Park::Forever));

        // `start_job` records no scope, and an unscoped fan-out over two
        // templates takes the gate exclusively — the inline dispatch path.
        let job_id = sess
            .start_job(Arc::clone(&registry), "lock_and_park_probe", Vec::new())
            .expect("start_job succeeds");
        await_locked(&alpha, "host-alpha").await;

        // The unfixed deadlock would hang here forever, not merely fail.
        let msg = tokio::time::timeout(Duration::from_secs(20), sess.job_cancel(&job_id))
            .await
            .expect("job_cancel must not deadlock on the lingering active guard")
            .expect("cancel succeeds");
        assert!(msg.contains("forced abort"), "got: {msg}");
        assert!(saw_unlock(&alpha), "host-alpha's lock was never removed");
        assert!(!still_locked(&alpha), "host-alpha is still locked");

        // No active guard may remain: a scoped dispatch claims the entry with a
        // *non-blocking* `try_lock_owned`, so a lingering one now makes the
        // next `list_hosts` fail with `template busy` instead of answering.
        let out = sess
            .run_command(
                &registry,
                "list_hosts",
                &["-T".to_owned(), LOCK_RRID_A.to_owned()],
            )
            .await
            .expect("list_hosts after a forced abort succeeds");
        assert!(
            out.contains("host-alpha"),
            "a lingering active guard sent the dispatch to the null report: {out:?}"
        );
    }

    /// `whoami` reads no report, so #524's busy refusal leaves it alone: it
    /// still answers with the active template's entry held by another dispatch
    /// (#597). The hold is on the **entry** alone — the guard an aborted
    /// exclusive dispatch leaves behind — and the session-level shared hold
    /// takes no per-RRID lock (#603), so the dispatch exercises the exemption
    /// instead of serialising on it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(osc_config_env)]
    async fn whoami_answers_while_the_active_entry_is_held() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let sess = session(Config::default());
        load_with_hosts(&sess, LOCK_RRID_A, &[]).await;
        let registry = Arc::new(register_all());
        let entry = sess
            .session()
            .lock()
            .await
            .templates
            .handle(LOCK_RRID_A)
            .expect("A is loaded");

        let held = entry.lock_owned().await;
        let contended = sess
            .run_command(&registry, "whoami", &[])
            .await
            .expect("whoami answers with the active entry held");
        drop(held);
        assert!(contended.contains("User: "), "{contended}");

        // Anti-vacuity: uncontended must give the same answer, so the assert
        // above is about the hold and not about `whoami` at large.
        let free = sess
            .run_command(&registry, "whoami", &[])
            .await
            .expect("uncontended whoami answers");
        assert_eq!(contended, free);
    }

    /// What `show_diff` says of a product diff that bumps no package.
    const NO_PACKAGE: &str =
        "no package source was reviewed: the product pull request (unknown) bumps no package";

    /// A product diff that bumps no package on a Gitea-workflow report:
    /// `show_diff` fails, and its warning is the head of the capped output the
    /// error result carries, so a cap that drops the diff still delivers it.
    #[tokio::test]
    async fn show_diff_warning_survives_the_output_cap() {
        let mut config = Config::default();
        config.mcp_max_output_bytes = 400;
        let sess = session(config);
        load_with_hosts(
            &sess,
            LOCK_RRID_A,
            &[("host-alpha", MockConnection::new("host-alpha"))],
        )
        .await;
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("source.diff"),
            "+product line\n".repeat(500),
        )
        .expect("write source.diff");
        {
            let guard = sess.session().lock().await;
            let entry = guard.templates.handle(LOCK_RRID_A).expect("A is loaded");
            let mut report = entry.lock().await;
            let base = report.base_mut();
            base.path = Some(dir.path().join("log"));
            // No document: the checkout's product diff is read, not fetched.
            base.update_source = mtui_types::UpdateSource::Git;
        }

        let err = sess
            .run_command(&Arc::new(register_all()), "show_diff", &[])
            .await
            .expect_err("show_diff fails on a product-only diff");

        let out = &err.stdout;
        assert!(
            out.starts_with(&format!("warning: {NO_PACKAGE}\n")),
            "{out}"
        );
        assert_eq!(out.matches("truncated").count(), 1, "{out}");
        assert!(err.stderr.contains(NO_PACKAGE), "{err}");
    }

    /// On a Gitea-workflow report both warnings head the capped output: the
    /// not-reviewed one first, the invisible-character count next.
    #[tokio::test]
    async fn show_diff_keeps_both_warnings_in_a_capped_product_diff() {
        let mut config = Config::default();
        config.mcp_max_output_bytes = 600;
        let sess = session(config);
        load_with_hosts(
            &sess,
            LOCK_RRID_A,
            &[("host-alpha", MockConnection::new("host-alpha"))],
        )
        .await;
        let dir = tempfile::tempdir().expect("tempdir");
        let diff = format!("+a\u{202e}b\n{}", "+product line\n".repeat(500));
        std::fs::write(dir.path().join("source.diff"), diff).expect("write source.diff");
        {
            let guard = sess.session().lock().await;
            let entry = guard.templates.handle(LOCK_RRID_A).expect("A is loaded");
            let mut report = entry.lock().await;
            let base = report.base_mut();
            base.path = Some(dir.path().join("log"));
            // No document: the checkout's product diff is read, not fetched.
            base.update_source = mtui_types::UpdateSource::Git;
        }

        let err = sess
            .run_command(&Arc::new(register_all()), "show_diff", &[])
            .await
            .expect_err("show_diff fails on a product-only diff");

        let out: Vec<&str> = err.stdout.lines().collect();
        assert_eq!(out[0], format!("warning: {NO_PACKAGE}"), "{out:?}");
        assert_eq!(
            out[1..4],
            [
                "warning: 1 hidden character shown as <U+XXXX>; see the end for the lines",
                "==== product pull request (unknown) ====",
                "+a<U+202E>b",
            ],
            "{out:?}"
        );
        assert!(err.stdout.contains("max_output_bytes=600"), "{out:?}");
        assert!(!err.stdout.contains(" on diff line 1"), "{out:?}");
    }

    /// Over the output cap, `show_log --timing` still replies with one JSON
    /// document naming where the cut entries resume. Mutation caught: the
    /// command's budget ignored, so the capture cuts it mid-document.
    #[tokio::test]
    async fn show_log_timing_stays_json_under_the_output_cap() {
        let mut config = Config::default();
        config.mcp_max_output_bytes = 600;
        let sess = session(config);
        load_with_hosts(
            &sess,
            LOCK_RRID_A,
            &[
                ("host-alpha", MockConnection::new("host-alpha")),
                ("host-beta", MockConnection::new("host-beta")),
            ],
        )
        .await;
        let entry = sess
            .session()
            .lock()
            .await
            .templates
            .handle(LOCK_RRID_A)
            .expect("A is loaded");
        for n in 1..=10 {
            entry
                .lock()
                .await
                .base_mut()
                .targets
                .run(format!("zypper -n info package-{n}").as_str())
                .await;
        }

        let out = sess
            .run_command(
                &Arc::new(register_all()),
                "show_log",
                &["--timing".to_owned()],
            )
            .await
            .expect("show_log --timing");

        assert!(out.len() <= 600, "{out}");
        let doc: serde_json::Value = serde_json::from_str(out.trim()).expect("one JSON document");
        assert_eq!(doc["truncated"], true, "{doc}");
        assert!(!doc["entries"].as_array().unwrap().is_empty(), "{doc}");
        assert_eq!(doc["next"][0]["host"], "host-alpha", "{doc}");
    }

    /// Runs `show_diff` over MCP on `diff`, with output capped at `cap` bytes.
    async fn show_diff_over_mcp(diff: &str, cap: usize) -> String {
        let mut config = Config::default();
        config.mcp_max_output_bytes = cap;
        let sess = session(config);
        load_with_hosts(
            &sess,
            LOCK_RRID_A,
            &[("host-alpha", MockConnection::new("host-alpha"))],
        )
        .await;
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("source.diff"), diff).expect("write source.diff");
        let entry = sess
            .session()
            .lock()
            .await
            .templates
            .handle(LOCK_RRID_A)
            .expect("A is loaded");
        entry.lock().await.base_mut().path = Some(dir.path().join("log"));

        let registry = Arc::new(register_all());
        let argv = ["-T".to_owned(), LOCK_RRID_A.to_owned()];
        sess.run_command(&registry, "show_diff", &argv)
            .await
            .expect("show_diff reads the checkout's source.diff")
    }

    /// Over MCP the diff reaches a client that would read an invisible
    /// character as text, so `show_diff` writes it out and counts it there too.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(osc_config_env)]
    async fn show_diff_reveals_invisible_characters_over_mcp() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let out = show_diff_over_mcp("+a\u{202e}b\n", 100_000).await;
        assert!(out.contains("\n+a<U+202E>b\n"), "{out:?}");
        assert!(
            out.contains("warning: 1 hidden character shown as <U+XXXX>, on diff line 1\n"),
            "{out:?}"
        );
    }

    /// A reply cut at `max_output_bytes` loses the closing warning, so the
    /// count is also given before the diff.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(osc_config_env)]
    async fn show_diff_keeps_the_count_in_a_capped_reply() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let diff = format!("+a\u{202e}b\n{}", "+filler line\n".repeat(200));
        let out = show_diff_over_mcp(&diff, 400).await;
        assert!(
            out.contains("max_output_bytes=400"),
            "the reply was capped: {out:?}"
        );
        assert!(
            !out.contains(", on diff line 1"),
            "the closing warning was cut: {out:?}"
        );
        assert!(
            out.contains(
                "warning: 1 hidden character shown as <U+XXXX>; see the end for the lines\n"
            ),
            "{out:?}"
        );
    }

    /// #524, generalising the `list_hosts` symptom above to a *path*-taking
    /// command: a scoped dispatch that loses `Session::activate`'s
    /// `try_lock_owned` on the report entry must refuse, never act on the
    /// process cwd. The hold is on the **entry** — `lock_for(rrid)` would
    /// serialise the dispatch instead of diverting it, so it cannot reproduce
    /// this at all.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial(osc_config_env)]
    async fn scoped_dispatch_losing_the_entry_race_refuses_instead_of_reading_the_cwd() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let sess = session(Config::default());
        load_with_hosts(
            &sess,
            LOCK_RRID_A,
            &[("host-alpha", MockConnection::new("host-alpha"))],
        )
        .await;
        load_with_hosts(
            &sess,
            LOCK_RRID_B,
            &[("host-beta", MockConnection::new("host-beta"))],
        )
        .await;

        // A real checkout for A: without it the refusal below would pass
        // vacuously, since an unset path refuses on the loaded report too.
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("source.diff"),
            "spec files:\n-----\n+Patch1:  fix-cve.patch\n",
        )
        .expect("write source.diff");
        let entry = sess
            .session()
            .lock()
            .await
            .templates
            .handle(LOCK_RRID_A)
            .expect("A is loaded");
        entry.lock().await.base_mut().path = Some(dir.path().join("log"));

        let registry = Arc::new(register_all());
        let argv = ["-T".to_owned(), LOCK_RRID_A.to_owned()];

        let out = sess
            .run_command(&registry, "analyze_diff", &argv)
            .await
            .expect("uncontended analyze_diff reads the checkout's source.diff");
        assert!(out.contains("fix-cve.patch"), "anti-vacuity: {out}");

        // The race, made deterministic: A's entry stays locked for the whole
        // dispatch, so `activate` gives up and `metadata()` is the sentinel.
        let held = entry.lock_owned().await;
        let err = sess
            .run_command(&registry, "analyze_diff", &argv)
            .await
            .expect_err("a lost entry race must refuse");
        drop(held);

        let cwd = std::env::current_dir().expect("cwd");
        assert!(
            !err.stderr.contains(&cwd.display().to_string()),
            "the sentinel resolved to the process cwd: {err}"
        );
        // The dispatcher now refuses before the body runs, so the refusal names
        // the template rather than `read_source_diff`'s downstream
        // `no report working directory`.
        assert!(
            err.stderr
                .contains(&format!("template busy: {LOCK_RRID_A}")),
            "expected the dispatcher's refusal: {err}"
        );
    }

    /// The half of #524 the sentinel's unset path could not cover: a command
    /// that reads only hosts/metadata never touches `report_wd`, so losing the
    /// entry race used to answer *about nothing* with exit 0 — `list_hosts` on
    /// a template with a connected host reported none. The refusal has to come
    /// from the dispatcher, before the body.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scoped_dispatch_losing_the_entry_race_refuses_a_pathless_command_too() {
        let sess = session(Config::default());
        load_with_hosts(
            &sess,
            LOCK_RRID_A,
            &[("host-alpha", MockConnection::new("host-alpha"))],
        )
        .await;

        let entry = sess
            .session()
            .lock()
            .await
            .templates
            .handle(LOCK_RRID_A)
            .expect("A is loaded");

        let registry = Arc::new(register_all());
        let argv = ["-T".to_owned(), LOCK_RRID_A.to_owned()];

        let out = sess
            .run_command(&registry, "list_hosts", &argv)
            .await
            .expect("uncontended list_hosts succeeds");
        assert!(out.contains("host-alpha"), "anti-vacuity: {out}");

        let held = entry.lock_owned().await;
        let err = sess
            .run_command(&registry, "list_hosts", &argv)
            .await
            .expect_err("a lost entry race must refuse, not report zero hosts");
        drop(held);

        assert!(
            err.stderr
                .contains(&format!("template busy: {LOCK_RRID_A}")),
            "expected the dispatcher's refusal: {err}"
        );
        assert!(
            !err.stderr.contains("No hosts connected"),
            "the sentinel answered for the template: {err}"
        );
    }

    /// The release is scoped to the cancelled job's own templates: a sibling job
    /// mid-operation elsewhere keeps its locks, and the cancel does not queue
    /// behind it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn forced_cancel_leaves_a_concurrent_templates_locks_alone() {
        let alpha = MockConnection::new("host-alpha");
        let beta = MockConnection::new("host-beta");

        let sess = session(Config::default());
        load_with_hosts(&sess, LOCK_RRID_A, &[("host-alpha", alpha.clone())]).await;
        load_with_hosts(&sess, LOCK_RRID_B, &[("host-beta", beta.clone())]).await;

        // Both bodies lock and park; B is never released before the cancel.
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let registry = registry_with_probe(LockAndPark::new(Park::Gate(Arc::clone(&gate))));

        let ids = sess
            .start_jobs(Arc::clone(&registry), "lock_and_park_probe", Vec::new())
            .await
            .expect("start_jobs succeeds");
        assert_eq!(ids.len(), 2, "two templates -> two jobs: {ids:?}");
        let job_a = ids
            .iter()
            .find(|j| j.contains("SUSE_Maintenance_1_1"))
            .expect("job for A")
            .clone();
        let job_b = ids
            .iter()
            .find(|j| j.contains("SUSE_Maintenance_2_1"))
            .expect("job for B")
            .clone();
        await_locked(&alpha, "host-alpha").await;
        await_locked(&beta, "host-beta").await;

        let before = Instant::now();
        let msg = sess.job_cancel(&job_a).await.expect("cancel succeeds");
        let elapsed = before.elapsed();

        assert!(msg.contains("unlocked: host-alpha"), "got: {msg}");
        assert!(
            !msg.contains("host-beta"),
            "the reply must not mention another template's hosts: {msg}"
        );
        // The timing-independent pin: no bucket may name the other template.
        assert!(
            !msg.contains(LOCK_RRID_B),
            "the reply must not mention another template at all: {msg}"
        );
        assert!(
            !saw_unlock(&beta),
            "the cancel released a lock belonging to a live job on another template"
        );
        // Falling back to every loaded template would queue behind job B's
        // per-RRID lock and burn the whole budget.
        assert!(
            elapsed < CANCEL_GRACE + Duration::from_secs(3),
            "cancel waited on the other template's lock: {elapsed:?}"
        );

        // Job B held its lock the whole time; released, it finishes normally and
        // runs its own unlock.
        gate.add_permits(1);
        for _ in 0..2000 {
            if sess
                .job_status_wait(&job_b, Duration::ZERO)
                .await
                .expect("job B exists")
                .state
                != JobState::Running
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            sess.job_status_wait(&job_b, Duration::ZERO)
                .await
                .unwrap()
                .state,
            JobState::Done
        );
        assert!(saw_unlock(&beta), "job B never released its own lock");
    }

    /// All four host verdicts in one reply, each claiming only what happened.
    ///
    /// * `host-ok` — released.
    /// * `host-stolen` — this group *did* take the lock, but by release time the
    ///   remote line belongs to someone else (a reboot cleared `/var/lock`, a
    ///   stale reap fired): benign contention.
    /// * `host-broken1`/`2` — our lock, removal fails. Two of them, so a
    ///   "report only the first failure" bug cannot survive.
    /// * `host-foreign` — locked by someone else all along, so this group never
    ///   held it: absent from the verdict entirely, not reported as anything.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn forced_cancel_reply_distinguishes_every_host_verdict() {
        let ok = MockConnection::new("host-ok");
        let stolen = MockConnection::new("host-stolen");
        let foreign = MockConnection::new("host-foreign").with_file(
            TARGET_LOCK_PATH,
            b"1700000000:someone-else:2147483647".to_vec(),
        );
        let broken1 = MockConnection::new("host-broken1").failing_sftp_remove();
        let broken2 = MockConnection::new("host-broken2").failing_sftp_remove();

        let sess = session(Config::default());
        load_with_hosts(
            &sess,
            LOCK_RRID_A,
            &[
                ("host-ok", ok.clone()),
                ("host-stolen", stolen.clone()),
                ("host-foreign", foreign.clone()),
                ("host-broken1", broken1.clone()),
                ("host-broken2", broken2.clone()),
            ],
        )
        .await;

        let registry = registry_with_probe(LockAndPark::new(Park::Forever));
        let job_id = sess
            .start_job(Arc::clone(&registry), "lock_and_park_probe", Vec::new())
            .expect("start_job succeeds");
        await_locked(&ok, "host-ok").await;
        await_locked(&stolen, "host-stolen").await;
        await_locked(&broken1, "host-broken1").await;
        await_locked(&broken2, "host-broken2").await;

        // `with_file` writes through the mock's `Arc`-shared file table, so this
        // lands on the clone the host group owns.
        let _ = stolen
            .clone()
            .with_file(TARGET_LOCK_PATH, b"1700000000:someone-else:4242".to_vec());

        let msg = sess.job_cancel(&job_id).await.expect("cancel succeeds");
        assert!(
            msg.contains("unlocked: host-ok)") || msg.contains("unlocked: host-ok;"),
            "only the released host may be listed as unlocked: {msg}"
        );
        assert!(
            msg.contains("still locked: host-stolen (held by someone-else"),
            "the contended arm must name the owner: {msg}"
        );
        assert!(
            msg.contains("releases every enabled host of its template"),
            "any --force offer must state its whole-group scope: {msg}"
        );
        assert!(msg.contains("unlock FAILED on host-broken1"), "got: {msg}");
        assert!(
            msg.contains("unlock FAILED on host-broken2"),
            "every failed host must be named, not just the first: {msg}"
        );
        assert!(
            msg.contains("retry `unlock -t <host>` once the host is reachable"),
            "the failure arm must steer at list_locks + retry, not --force: {msg}"
        );
        assert!(
            !msg.contains("host-foreign"),
            "a lock this group never took must not be reported at all: {msg}"
        );
        // Truthful: every non-released host is in fact still locked.
        assert!(still_locked(&stolen), "the stolen lock was removed");
        assert!(still_locked(&foreign), "the foreign lock was removed");
        assert!(!saw_unlock(&foreign), "the foreign lock was acted on");
        assert!(still_locked(&broken1), "the failed removal claimed success");
        assert!(still_locked(&broken2), "the failed removal claimed success");
    }

    fn ended<const N: usize>(outcomes: [(String, LockOutcome); N]) -> HeldOutcomes {
        outcomes.map(|(host, outcome)| (host, Some(outcome))).into()
    }

    /// The sentinel's release was cut off before it began, so no host is known.
    #[test]
    fn abort_unlock_names_the_unreported_group_when_it_was_not_reached() {
        let summary = AbortUnlock {
            null_group_unknown: true,
            ..Default::default()
        };
        assert_eq!(
            summary.clause().as_deref(),
            Some(
                "lock state unknown on hosts attached with no report loaded (release timed out); \
                 check with `list_locks` and release with `unlock -t <host>` while no template \
                 is loaded and no operation is running; `unlock` also removes a reservation or \
                 testing lock, without `-t` on every enabled host"
            )
        );
    }

    /// The open hosts of one template share its RRID, and the caveat about
    /// `unlock` comes once however many remedies name it.
    #[test]
    fn abort_unlock_groups_the_open_hosts_of_a_template() {
        let hosts = |names: &[&str]| names.iter().map(|&n| n.to_owned()).collect::<Vec<_>>();
        let mut summary = AbortUnlock {
            unknown: vec![
                (LOCK_RRID_A.to_owned(), hosts(&["h1", "h2"])),
                (LOCK_RRID_B.to_owned(), hosts(&["h3"])),
            ],
            null_group_unknown: true,
            null_hosts_unknown: hosts(&["h4", "h5"]),
            ..Default::default()
        };
        summary.absorb(ended([(
            "h6".to_owned(),
            LockOutcome::Failed("boom".to_owned()),
        )]));
        let clause = summary.clause().expect("unknown hosts must render");
        for part in [
            &format!("unknown on h1, h2 of {LOCK_RRID_A}; h3 of {LOCK_RRID_B} (release"),
            "unknown on h4, h5, attached with no report loaded",
        ] {
            assert!(clause.contains(part), "{part}: {clause}");
        }
        assert_eq!(clause.matches(RESERVATION_CAVEAT).count(), 1, "{clause}");
        assert!(clause.ends_with(RESERVATION_CAVEAT), "{clause}");
    }

    /// The caveat belongs to a remedy that names a plain `unlock`.
    #[test]
    fn abort_unlock_without_an_unlock_remedy_has_no_caveat() {
        let mut summary = AbortUnlock {
            unattached: vec!["h2".to_owned()],
            ..Default::default()
        };
        summary.absorb(ended([("h1".to_owned(), LockOutcome::Released)]));
        let clause = summary.clause().expect("a released host must render");
        assert!(!clause.contains("reservation"), "{clause}");
    }

    /// What the caveat says of `unlock`: with `-t` it removes the reservation
    /// of that host alone, without it that of every host.
    #[tokio::test]
    async fn unlock_removes_the_reservations_of_the_hosts_it_acts_on() {
        let sess = McpSession::new(Config::default());
        let mocks = ["h1", "h2", "h3"].map(MockConnection::new);
        let hosts: Vec<_> = ["h1", "h2", "h3"].into_iter().zip(mocks.clone()).collect();
        load_with_hosts(&sess, LOCK_RRID_A, &hosts).await;
        let registry = Arc::new(register_all());
        let held = || mocks.each_ref().map(still_locked);
        let run = async |name: &str, args: &[&str]| {
            let mut argv = vec!["-T".to_owned(), LOCK_RRID_A.to_owned()];
            argv.extend(args.iter().map(|&a| a.to_owned()));
            sess.run_command(&registry, name, &argv)
                .await
                .expect("the command succeeds");
        };

        run("lock", &["-c", "reserved"]).await;
        assert_eq!(held(), [true; 3], "fixture: every host is reserved");
        run("unlock", &["-t", "h1"]).await;
        assert_eq!(held(), [false, true, true]);
        run("unlock", &[]).await;
        assert_eq!(held(), [false; 3]);
    }

    /// The `Failed` bucket is a transport error, not contention: `--force` only
    /// bypasses the ownership check, so the arm must steer at `list_locks` and
    /// a plain retry instead.
    #[test]
    fn abort_unlock_failed_arm_offers_no_force() {
        let mut summary = AbortUnlock::default();
        summary.absorb(ended([(
            "h1".to_owned(),
            LockOutcome::Failed("boom".to_owned()),
        )]));
        let clause = summary.clause().expect("a failed host must render");
        assert!(
            clause.contains("unlock FAILED on h1 (boom)"),
            "got: {clause}"
        );
        assert!(
            clause.contains("`list_locks`")
                && clause.contains("retry `unlock -t <host>` once the host is reachable")
                && clause.ends_with(RESERVATION_CAVEAT),
            "got: {clause}"
        );
        assert!(
            !clause.contains("unlock --force"),
            "a transport failure is not an ownership problem: {clause}"
        );
    }

    /// The contended arm names the foreign owner, hedges, and states `--force`'s
    /// whole-group scope instead of reading as "force this one host".
    #[test]
    fn abort_unlock_contended_names_foreign_owner_and_scopes_force() {
        let mut summary = AbortUnlock {
            session_user: "bob".to_owned(),
            ..Default::default()
        };
        summary.absorb(ended([(
            "h1".to_owned(),
            LockOutcome::Contended(LockOwner {
                by: "alice".to_owned(),
                since: "Tuesday, 14.11.2023 22:13 UTC".to_owned(),
                ..Default::default()
            }),
        )]));
        let clause = summary.clause().expect("a contended host must render");
        assert!(
            clause.contains("still locked: h1 (held by alice since Tuesday, 14.11.2023 22:13 UTC"),
            "got: {clause}"
        );
        assert!(
            clause.contains("possibly a live mtui") && !clause.contains("(you)"),
            "got: {clause}"
        );
        assert!(clause.contains("`list_locks`"), "got: {clause}");
        assert!(
            clause.contains(
                "`unlock --force` without `-t` releases every enabled host of its template"
            ),
            "got: {clause}"
        );
    }

    #[test]
    fn abort_unlock_contended_names_a_hostile_owner_as_one_clean_bounded_line() {
        use mtui_types::fixtures::{hostile_inline, hostile_inline_shown};
        let mut summary = AbortUnlock {
            session_user: "bob".to_owned(),
            ..Default::default()
        };
        summary.absorb(ended([(
            "h1".to_owned(),
            LockOutcome::Contended(LockOwner {
                by: hostile_inline(80),
                since: "then".to_owned(),
                ..Default::default()
            }),
        )]));
        assert_eq!(
            summary.clause(),
            Some(format!(
                "still locked: h1 (held by {} since then, possibly a live mtui; check with \
                 `list_locks`; `unlock --force` without `-t` releases every enabled host of \
                 its template)",
                hostile_inline_shown(80)
            ))
        );
    }

    /// Two contended hosts with distinct foreign owners render one `still
    /// locked` segment each, naming the right owner with the whole-group scope.
    #[test]
    fn abort_unlock_contended_names_two_distinct_foreign_owners() {
        let mut summary = AbortUnlock {
            session_user: "bob".to_owned(),
            ..Default::default()
        };
        summary.absorb(ended([
            (
                "h1".to_owned(),
                LockOutcome::Contended(LockOwner {
                    by: "alice".to_owned(),
                    since: "Tuesday, 14.11.2023 22:13 UTC".to_owned(),
                    ..Default::default()
                }),
            ),
            (
                "h2".to_owned(),
                LockOutcome::Contended(LockOwner {
                    by: "carol".to_owned(),
                    since: "Wednesday, 15.11.2023 22:13 UTC".to_owned(),
                    ..Default::default()
                }),
            ),
        ]));
        let clause = summary.clause().expect("contended hosts must render");
        assert!(
            clause.contains("still locked: h1 (held by alice since Tuesday, 14.11.2023 22:13 UTC"),
            "got: {clause}"
        );
        assert!(
            clause
                .contains("still locked: h2 (held by carol since Wednesday, 15.11.2023 22:13 UTC"),
            "got: {clause}"
        );
        assert!(
            clause
                .matches(
                    "`unlock --force` without `-t` releases every enabled host of its template"
                )
                .count()
                == 2,
            "each contended segment carries the whole-group scope: {clause}"
        );
        assert!(!clause.contains("(you)"), "got: {clause}");
    }

    /// The caller's own name as owner is most likely a second live mtui of
    /// theirs, not a strand: the arm must branch instead of presenting it as a
    /// stranger's.
    #[test]
    fn abort_unlock_contended_own_lock_branches_on_you() {
        let mut summary = AbortUnlock {
            session_user: "alice".to_owned(),
            ..Default::default()
        };
        summary.absorb(ended([(
            "h1".to_owned(),
            LockOutcome::Contended(LockOwner {
                by: "alice".to_owned(),
                since: "Tuesday, 14.11.2023 22:13 UTC".to_owned(),
                ..Default::default()
            }),
        )]));
        let clause = summary.clause().expect("a contended host must render");
        assert!(
            clause.contains("held by alice (you) since Tuesday, 14.11.2023 22:13 UTC")
                && clause.contains("possibly another mtui of yours")
                && clause.contains("your other sessions"),
            "got: {clause}"
        );
        assert!(!clause.contains("possibly a live mtui"), "got: {clause}");
        assert!(
            clause.contains(
                "`unlock --force` without `-t` releases every enabled host of its template"
            ),
            "got: {clause}"
        );
    }

    /// A host whose lock read outruns the budget is reported unknown, with the
    /// scoped remedy, rather than blocking the cancel or claiming the lock is
    /// gone. The budget sits **above** the preamble/gate/entry acquisition cost
    /// and **below** the mock's per-SFTP-read delay, so the expiry is
    /// attributable to the host fan-out and not to lock-acquisition noise.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn forced_cancel_unlock_is_bounded_and_says_so_on_expiry() {
        // Every SFTP read costs 400ms; the release below gets 200ms.
        let slow = MockConnection::new("host-slow")
            .with_sftp_session_delay(Duration::from_millis(400))
            .with_run_delay(Duration::from_secs(600));

        let sess = session(Config::default());
        load_with_hosts(&sess, LOCK_RRID_A, &[("host-slow", slow.clone())]).await;
        let registry = Arc::new(register_all());

        let ids = sess
            .start_jobs(Arc::clone(&registry), "run", vec!["true".to_owned()])
            .await
            .expect("start_jobs succeeds");
        await_locked(&slow, "host-slow").await;

        let budget = Duration::from_millis(200);
        let before = Instant::now();
        let msg = sess
            .job_cancel_with_budget(&ids[0], budget)
            .await
            .expect("cancel succeeds");
        let elapsed = before.elapsed();

        assert!(msg.contains("forced abort"), "got: {msg}");
        assert!(
            msg.contains(&format!(
                "lock state unknown on host-slow of {LOCK_RRID_A} ("
            )),
            "an expired release must not be reported as done: {msg}"
        );
        assert!(
            msg.contains("list_locks -T <rrid>") && msg.contains(RESERVATION_CAVEAT),
            "got: {msg}"
        );
        assert!(!msg.contains("unlocked:"), "nothing was unlocked: {msg}");
        // Grace + budget + slack: loose enough not to flake, tight enough that
        // waiting out even one 400ms host read would breach it.
        assert!(
            elapsed < CANCEL_GRACE + budget + Duration::from_millis(700),
            "the release was not bounded by the budget: {elapsed:?}"
        );
        // And the reply told the truth: the lock really is still there.
        assert!(!saw_unlock(&slow), "the lockfile removal was reached");
        assert!(still_locked(&slow), "host-slow's lock is gone after all");
    }

    /// The release belongs to the *forced* arm only. The probe deliberately
    /// unwinds through the seam **without** unlocking, so the surviving lock
    /// proves the abort-path release did not run — the pin is "forced-only", not
    /// "the cooperative body cleaned up" (a real cooperative flow owns its own
    /// unlock discipline). The reply must also stay byte-identical.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cooperative_cancel_reply_and_locks_are_untouched() {
        let alpha = MockConnection::new("host-alpha");

        let sess = session(Config::default());
        load_with_hosts(&sess, LOCK_RRID_A, &[("host-alpha", alpha.clone())]).await;

        let registry = registry_with_probe(LockAndPark::new(Park::Seam));
        let job_id = sess
            .start_job(Arc::clone(&registry), "lock_and_park_probe", Vec::new())
            .expect("start_job succeeds");
        await_locked(&alpha, "host-alpha").await;

        let msg = sess.job_cancel(&job_id).await.expect("cancel succeeds");
        assert_eq!(
            msg,
            format!("cancelled job {job_id}"),
            "the cooperative reply is a pinned contract"
        );
        assert!(
            !saw_unlock(&alpha),
            "the cooperative arm must not run the abort-path release"
        );
        assert!(still_locked(&alpha));
    }

    // ---- ownership scoping: only locks this job's own group took (#405) ----- //

    /// A same-process lock this group never took is left alone: on a refhost
    /// shared with another loaded template (or another MCP session), wire
    /// ownership is per-PID, so the sibling's live hold reads back as "mine" and
    /// a whole-group `unlock()` would strip it mid-transaction and report it
    /// released. Scoping on what this group's own `Target`s took separates them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn forced_cancel_leaves_a_same_process_lock_this_group_never_took() {
        let alpha = MockConnection::new("host-alpha").with_run_delay(Duration::from_secs(600));
        // Seeded with *our own* user+pid: what a sibling template's live job
        // leaves on a shared refhost.
        let shared = MockConnection::new("shared-host")
            .with_file(TARGET_LOCK_PATH, ours_lockfile())
            .with_run_delay(Duration::from_secs(600));

        let sess = session(Config::default());
        load_with_hosts(
            &sess,
            LOCK_RRID_A,
            &[
                ("host-alpha", alpha.clone()),
                ("shared-host", shared.clone()),
            ],
        )
        .await;
        let registry = Arc::new(register_all());

        // `run -t host-alpha`: this job locks only host-alpha.
        let ids = sess
            .start_jobs(
                Arc::clone(&registry),
                "run",
                vec!["-t".to_owned(), "host-alpha".to_owned(), "true".to_owned()],
            )
            .await
            .expect("start_jobs succeeds");
        await_locked(&alpha, "host-alpha").await;

        let msg = sess.job_cancel(&ids[0]).await.expect("cancel succeeds");
        assert!(msg.contains("unlocked: host-alpha"), "got: {msg}");
        assert!(
            !msg.contains("shared-host"),
            "the reply must not mention a host this job never locked: {msg}"
        );
        assert!(
            !saw_unlock(&shared),
            "the cancel removed a live lock this group never took"
        );
        assert!(still_locked(&shared), "the sibling's lock is gone");
    }

    /// A force-aborted job that locked a host attached with **no report loaded**
    /// (#485).
    ///
    /// The fallback scope (`Job::scope` without RRIDs) used to resolve to
    /// `templates.rrids()` — the registry only — so the null sentinel, whose
    /// RRID is empty, was never reached and the lock it stranded survived until
    /// the session ended. The fix makes the fallback include the sentinel when
    /// it holds hosts. The host is locked by the *job* (not pre-locked), so the
    /// sentinel's own `Target` records the hold and `unlock_held` can release it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn forced_cancel_releases_a_lock_on_a_host_with_no_report_loaded() {
        use mtui_hosts::Target;
        use mtui_types::enums::TargetState;

        let null_host = MockConnection::new("null-host");
        let target = Target::with_connection(
            "null-host",
            TargetState::Enabled,
            Box::new(null_host.clone()),
        );

        let sess = session(Config::default());
        {
            let mut guard = sess.session().lock().await;
            assert!(
                !guard.metadata().is_loaded(),
                "fixture must reach the no-template state"
            );
            guard.targets_mut().add(target);
        }

        let registry = registry_with_probe(LockAndPark::new(Park::Forever));
        // The dispatch resolves only the null report, which names no template,
        // so the cancel falls back to "every loaded template" — which must now
        // also mean the null sentinel.
        let job_id = sess
            .start_job(Arc::clone(&registry), "lock_and_park_probe", Vec::new())
            .expect("start_job succeeds");
        // The fan-out lands on the null group's targets and locks the host.
        await_locked(&null_host, "null-host").await;

        let msg = sess.job_cancel(&job_id).await.expect("cancel succeeds");
        assert!(msg.contains("forced abort"), "got: {msg}");
        assert!(
            saw_unlock(&null_host),
            "null-host's stranded lock was never removed: {msg}"
        );
        assert!(
            !still_locked(&null_host),
            "null-host is still locked after the force-abort release"
        );
    }

    /// The sentinel unlock is bounded by the same budget (#485): a null-group
    /// host whose lock read outruns it is reported with the *bare-tool* remedy
    /// (the sentinel has no RRID, so `-T <rrid>` does not apply), and the reply
    /// does not claim the lock is gone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn forced_cancel_unlock_of_null_group_is_bounded_and_says_so_on_expiry() {
        use mtui_hosts::Target;
        use mtui_types::enums::TargetState;

        // Every SFTP read costs 400ms; the release below gets 200ms.
        let null_host = MockConnection::new("null-host")
            .with_sftp_session_delay(Duration::from_millis(400))
            .with_run_delay(Duration::from_secs(600));
        let target = Target::with_connection(
            "null-host",
            TargetState::Enabled,
            Box::new(null_host.clone()),
        );

        let sess = session(Config::default());
        {
            let mut guard = sess.session().lock().await;
            guard.targets_mut().add(target);
        }

        let registry = registry_with_probe(LockAndPark::new(Park::Forever));
        let job_id = sess
            .start_job(Arc::clone(&registry), "lock_and_park_probe", Vec::new())
            .expect("start_job succeeds");
        await_locked(&null_host, "null-host").await;

        let budget = Duration::from_millis(200);
        let msg = sess
            .job_cancel_with_budget(&job_id, budget)
            .await
            .expect("cancel succeeds");

        assert!(msg.contains("forced abort"), "got: {msg}");
        assert!(
            msg.contains("lock state unknown on null-host, attached with no report loaded"),
            "an expired sentinel release must be reported, with the bare-tool remedy: {msg}"
        );
        // The RRID-scoped remedy must not be shown for the RRID-less sentinel.
        assert!(
            !msg.contains("list_locks -T <rrid>"),
            "the sentinel has no RRID: {msg}"
        );
        assert!(!msg.contains("unlocked:"), "nothing was unlocked: {msg}");
        assert!(
            still_locked(&null_host),
            "null-host's lock is gone after all"
        );
    }

    /// A template that consumes the whole budget must not stop the sentinel
    /// release from being *attempted*: the sentinel holds a reserved share, so
    /// the blocked template is reported unknown while the null-group lock is
    /// still released.
    ///
    /// The block is the writer-preferring gate, not a slow host: a queued
    /// `load_template`-grade writer bumps `writers_waiting` for its whole wait,
    /// so `unlock_template`'s shared acquisition cannot proceed at all and no
    /// budget can outwait it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_blocked_template_cannot_starve_the_null_group_unlock() {
        use mtui_hosts::Target;
        use mtui_types::enums::TargetState;

        let alpha = MockConnection::new("host-alpha").with_run_delay(Duration::from_secs(600));
        // One real timer await in the sentinel's release path, so the reserve
        // has to be a genuine slice of wall clock and not one lucky poll.
        let null_host =
            MockConnection::new("null-host").with_sftp_session_delay(Duration::from_millis(50));
        let mut null_target = Target::with_connection(
            "null-host",
            TargetState::Enabled,
            Box::new(null_host.clone()),
        );
        null_target.lock("").await.expect("null-host locked");

        let sess = session(Config::default());
        {
            let mut guard = sess.session().lock().await;
            guard.targets_mut().add(null_target);
        }
        load_with_hosts(&sess, LOCK_RRID_A, &[("host-alpha", alpha.clone())]).await;
        assert!(
            still_locked(&null_host),
            "fixture must arm the assertion — the sentinel holds a lock before the cancel"
        );

        // A session-level dispatch records no template scope, so the fallback
        // resolves the registry *and* the sentinel — the pass the budget has
        // to cover.
        let job_id = sess
            .start_job(
                registry_with_unscoped_probe(),
                "unscoped_lock_and_park_probe",
                Vec::new(),
            )
            .expect("start_job succeeds");
        await_locked(&alpha, "host-alpha").await;

        let release = Arc::new(tokio::sync::Notify::new());
        let writer = tokio::spawn({
            let sess = Arc::clone(&sess);
            let release = Arc::clone(&release);
            async move {
                let _exclusive = sess.raw_gate_exclusive().await;
                release.notified().await;
            }
        });
        // Barrier: the writer's bump is visible once a shared acquisition can no
        // longer be taken. Without it the cancel could run before the writer
        // queued and the template would not block at all.
        let mut queued = false;
        for _ in 0..400 {
            if tokio::time::timeout(Duration::from_millis(5), sess.raw_gate_shared())
                .await
                .is_err()
            {
                queued = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(queued, "the exclusive waiter never queued on the gate");

        let budget = Duration::from_millis(600);
        let before = Instant::now();
        let msg = sess
            .job_cancel_with_budget(&job_id, budget)
            .await
            .expect("cancel succeeds");
        let elapsed = before.elapsed();

        assert!(msg.contains("forced abort"), "got: {msg}");
        assert!(
            msg.contains(&format!("lock state unknown on {LOCK_RRID_A}")),
            "the blocked template must still be reported unknown: {msg}"
        );
        assert!(
            still_locked(&alpha) && !saw_unlock(&alpha),
            "the reply claimed a release the blocked template never performed: {msg}"
        );
        assert!(
            saw_unlock(&null_host),
            "the blocked template consumed the sentinel's share of the budget: {msg}"
        );
        assert!(
            !still_locked(&null_host),
            "the null group's lock survived the release: {msg}"
        );
        assert!(msg.contains("unlocked: null-host"), "got: {msg}");
        assert!(
            !msg.contains("attached with no report loaded"),
            "the sentinel release did not time out, so its remedy must not appear: {msg}"
        );
        assert!(
            elapsed < CANCEL_GRACE + budget + Duration::from_millis(700),
            "reserving a share must not extend the pass beyond the budget: {elapsed:?}"
        );

        release.notify_one();
        writer.await.expect("gate writer panicked");
    }

    /// The other half of the split: reserving the sentinel a share must not
    /// starve the templates. Both groups hold a releasable lock and both are
    /// released inside one budget, with nothing reported unknown.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn forced_cancel_releases_the_template_and_the_null_group_in_one_budget() {
        use mtui_hosts::Target;
        use mtui_types::enums::TargetState;

        // A real timer await in each release path, so neither side can be
        // released on a single opportunistic poll of a zero-length slice.
        let alpha = MockConnection::new("host-alpha")
            .with_sftp_session_delay(Duration::from_millis(50))
            .with_run_delay(Duration::from_secs(600));
        let null_host =
            MockConnection::new("null-host").with_sftp_session_delay(Duration::from_millis(50));
        let mut null_target = Target::with_connection(
            "null-host",
            TargetState::Enabled,
            Box::new(null_host.clone()),
        );
        null_target.lock("").await.expect("null-host locked");

        let sess = session(Config::default());
        {
            let mut guard = sess.session().lock().await;
            guard.targets_mut().add(null_target);
        }
        load_with_hosts(&sess, LOCK_RRID_A, &[("host-alpha", alpha.clone())]).await;

        let job_id = sess
            .start_job(
                registry_with_unscoped_probe(),
                "unscoped_lock_and_park_probe",
                Vec::new(),
            )
            .expect("start_job succeeds");
        await_locked(&alpha, "host-alpha").await;

        let msg = sess
            .job_cancel_with_budget(&job_id, Duration::from_millis(600))
            .await
            .expect("cancel succeeds");

        assert!(msg.contains("forced abort"), "got: {msg}");
        assert!(
            !still_locked(&alpha),
            "the sentinel's reserve starved the template's release: {msg}"
        );
        assert!(
            !still_locked(&null_host),
            "the null group's lock survived the release: {msg}"
        );
        assert!(
            msg.contains("unlocked: host-alpha, null-host"),
            "both groups must be reported released, templates first: {msg}"
        );
        assert!(!msg.contains("unknown"), "nothing timed out: {msg}");
    }

    /// The sentinel's slice is a **cap on the sentinel**, not a deduction from
    /// the templates. `with_null` counts hosts *attached* with nothing loaded,
    /// not locks *held* (`Session::null_group_has_hosts`), so a sentinel with
    /// nothing to release must hand its whole share back — charging it would
    /// cost a template a release it would otherwise have completed, on the very
    /// ordinary `add_host`-before-`load_template` session shape.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_idle_null_group_hands_its_share_back_to_the_templates() {
        use mtui_hosts::Target;
        use mtui_types::enums::TargetState;

        // 70% of the budget: inside the whole budget, outside the half an
        // up-front per-group deduction would leave.
        let budget = Duration::from_millis(1000);
        let alpha = MockConnection::new("host-alpha")
            .with_sftp_session_delay(Duration::from_millis(700))
            .with_run_delay(Duration::from_secs(600));
        let null_host = MockConnection::new("null-host");
        let null_target = Target::with_connection(
            "null-host",
            TargetState::Enabled,
            Box::new(null_host.clone()),
        );

        let sess = session(Config::default());
        {
            let mut guard = sess.session().lock().await;
            guard.targets_mut().add(null_target);
        }
        load_with_hosts(&sess, LOCK_RRID_A, &[("host-alpha", alpha.clone())]).await;
        {
            let guard = sess.session().lock().await;
            assert!(
                guard.null_group_has_hosts(),
                "fixture must arm the assertion — with no sentinel host there is no share to charge"
            );
        }
        assert!(
            !still_locked(&null_host),
            "fixture must arm the assertion — the sentinel holds nothing to release"
        );

        let job_id = sess
            .start_job(
                registry_with_unscoped_probe(),
                "unscoped_lock_and_park_probe",
                Vec::new(),
            )
            .expect("start_job succeeds");
        await_locked(&alpha, "host-alpha").await;

        let msg = sess
            .job_cancel_with_budget(&job_id, budget)
            .await
            .expect("cancel succeeds");

        assert!(msg.contains("forced abort"), "got: {msg}");
        assert!(
            !still_locked(&alpha),
            "the idle sentinel's share was charged to the template: {msg}"
        );
        assert!(msg.contains("unlocked: host-alpha"), "got: {msg}");
        assert!(
            !msg.contains("unknown"),
            "nothing timed out, so nothing may be reported unknown: {msg}"
        );
    }

    /// The cap read the other way: a sentinel whose own release outruns its
    /// share is cut off there and reported unknown, and the template still gets
    /// released inside the same budget. Un-capped, the sentinel running first
    /// would simply move mimi1vx's starvation onto the templates.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_blocked_null_group_unlock_cannot_starve_the_templates() {
        use mtui_hosts::Target;
        use mtui_types::enums::TargetState;

        let budget = Duration::from_millis(1000);
        let alpha = MockConnection::new("host-alpha")
            .with_sftp_session_delay(Duration::from_millis(350))
            .with_run_delay(Duration::from_secs(600));
        // Slower than the whole share, so the cap is what ends it.
        let null_host =
            MockConnection::new("null-host").with_sftp_session_delay(Duration::from_millis(800));
        let mut null_target = Target::with_connection(
            "null-host",
            TargetState::Enabled,
            Box::new(null_host.clone()),
        );
        null_target.lock("").await.expect("null-host locked");

        let sess = session(Config::default());
        {
            let mut guard = sess.session().lock().await;
            guard.targets_mut().add(null_target);
        }
        load_with_hosts(&sess, LOCK_RRID_A, &[("host-alpha", alpha.clone())]).await;
        assert!(
            still_locked(&null_host),
            "fixture must arm the assertion — the sentinel holds a lock before the cancel"
        );

        let job_id = sess
            .start_job(
                registry_with_unscoped_probe(),
                "unscoped_lock_and_park_probe",
                Vec::new(),
            )
            .expect("start_job succeeds");
        await_locked(&alpha, "host-alpha").await;

        let msg = sess
            .job_cancel_with_budget(&job_id, budget)
            .await
            .expect("cancel succeeds");

        assert!(msg.contains("forced abort"), "got: {msg}");
        assert!(
            !still_locked(&alpha) && msg.contains("unlocked: host-alpha"),
            "the blocked sentinel consumed the templates' budget: {msg}"
        );
        assert!(
            msg.contains("lock state unknown on null-host, attached with no report loaded"),
            "the sentinel was cut off at its share, so it must be reported unknown: {msg}"
        );
        assert!(
            still_locked(&null_host),
            "the reply claimed the sentinel unknown while its lock was in fact released: {msg}"
        );
    }

    /// A job minted with no scope whose dispatch ran on a template is released
    /// on that template alone: a sentinel lock it never took stays held.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn forced_job_cancel_leaves_a_sentinel_lock_its_dispatch_never_took() {
        use mtui_hosts::Target;
        use mtui_types::enums::TargetState;

        let alpha = MockConnection::new("host-alpha");
        let null_host = MockConnection::new("null-host");
        let mut null_target = Target::with_connection(
            "null-host",
            TargetState::Enabled,
            Box::new(null_host.clone()),
        );
        null_target.lock("").await.expect("null-host locked");
        let sess = session(Config::default());
        {
            let mut guard = sess.session().lock().await;
            guard.targets_mut().add(null_target);
        }
        load_with_hosts(&sess, LOCK_RRID_A, &[("host-alpha", alpha.clone())]).await;

        let job_id = sess
            .start_job(
                registry_with_probe(LockAndPark::new(Park::Forever)),
                "lock_and_park_probe",
                Vec::new(),
            )
            .expect("start_job succeeds");
        await_locked(&alpha, "host-alpha").await;

        let msg = sess.job_cancel(&job_id).await.expect("cancel succeeds");
        assert!(msg.contains("unlocked: host-alpha"), "got: {msg}");
        assert!(
            !saw_unlock(&null_host) && still_locked(&null_host),
            "the cancel released a sentinel lock the job never took: {msg}"
        );
    }

    /// A force-aborted nothing-loaded dispatch is released by the scope it ran
    /// under: a load landing before the unlock resolves must neither narrow the
    /// release to the loaded template, stranding the sentinel's lock, nor widen
    /// it onto that template, whose held lock is not the dispatch's.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn client_cancel_unlocks_the_scope_it_ran_under_after_a_load() {
        use mtui_hosts::{HostsGroup, Target};
        use mtui_testreport::{ObsReport, TestReport};
        use mtui_types::RequestReviewID;
        use mtui_types::enums::TargetState;

        let null_host = MockConnection::new("null-host");
        let sess = session(Config::default());
        {
            let mut guard = sess.session().lock().await;
            guard.targets_mut().add(Target::with_connection(
                "null-host",
                TargetState::Enabled,
                Box::new(null_host.clone()),
            ));
        }
        let registry = registry_with_probe(LockAndPark::new(Park::Forever));
        let client_ct = CancellationToken::new();
        let call = tokio::spawn({
            let sess = Arc::clone(&sess);
            let registry = Arc::clone(&registry);
            let client_ct = client_ct.clone();
            async move {
                sess.run_command_client_cancellable(
                    &registry,
                    "lock_and_park_probe",
                    &[],
                    None,
                    DEFAULT_PROGRESS_INTERVAL,
                    &client_ct,
                    None,
                )
                .await
            }
        });
        // Parked on the exclusive path, holding the session mutex.
        await_locked(&null_host, "null-host").await;

        let alpha = MockConnection::new("host-alpha");
        let mut alpha_target =
            Target::with_connection("host-alpha", TargetState::Enabled, Box::new(alpha.clone()));
        alpha_target.lock("").await.expect("host-alpha locked");
        // Queued on that mutex, which is fair: the load lands once the abort
        // drops the dispatch, before the unlock pass takes it.
        let (queued_tx, queued_rx) = tokio::sync::oneshot::channel();
        let loader = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move {
                let mut lock = std::pin::pin!(sess.session().lock());
                let first =
                    std::future::poll_fn(|cx| std::task::Poll::Ready(lock.as_mut().poll(cx))).await;
                assert!(first.is_pending(), "the parked dispatch holds the session");
                let _ = queued_tx.send(());
                let mut guard = lock.await;
                let mut report = ObsReport::new(guard.config.clone());
                report.base_mut().rrid = Some(RequestReviewID::parse(LOCK_RRID_A).unwrap());
                report.base_mut().targets = HostsGroup::new(vec![alpha_target], false);
                guard.templates.add(Box::new(report));
            }
        });
        queued_rx.await.expect("the loader queued");
        client_ct.cancel();

        let outcome = tokio::time::timeout(
            CANCEL_GRACE + ABORT_UNLOCK_BUDGET + Duration::from_secs(3),
            call,
        )
        .await
        .expect("client cancel must not hang")
        .expect("spawned task did not panic");
        loader.await.expect("the loader ran");
        let ToolOutcome::Aborted(unlock) = outcome else {
            panic!("a body parked forever must be force-aborted");
        };
        assert!(
            sess.session().lock().await.templates.contains(LOCK_RRID_A),
            "the load landed"
        );
        assert!(
            saw_unlock(&null_host) && !still_locked(&null_host),
            "the sentinel's lock was stranded: {:?}",
            unlock.clause()
        );
        assert!(
            !saw_unlock(&alpha) && still_locked(&alpha),
            "the template loaded after the abort was released: {:?}",
            unlock.clause()
        );
    }

    /// A scoped force-cancel must **not** touch the sentinel (#485): an
    /// explicitly-RRID-scoped job resolves to that template only and could never
    /// have locked a null-group host, so the sentinel stays out of scope even
    /// when it holds a (deliberate) lock.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scoped_force_cancel_leaves_the_null_group_lock_alone() {
        use mtui_hosts::Target;
        use mtui_types::enums::TargetState;

        let alpha = MockConnection::new("host-alpha");
        let null_host = MockConnection::new("null-host");
        // The sentinel host is locked *up front* (a deliberate hold) and must
        // survive the scoped job's cancel.
        let mut null_target = Target::with_connection(
            "null-host",
            TargetState::Enabled,
            Box::new(null_host.clone()),
        );
        null_target.lock("").await.expect("null-host locked");

        let sess = session(Config::default());
        {
            let mut guard = sess.session().lock().await;
            guard.targets_mut().add(null_target);
        }
        load_with_hosts(&sess, LOCK_RRID_A, &[("host-alpha", alpha.clone())]).await;

        // Scope to LOCK_RRID_A via start_jobs + `-T`-pinned argv: the recorded
        // scope is explicit, so `with_null` is false.
        let ids = sess
            .start_jobs(
                Arc::clone(&registry_with_probe(LockAndPark::new(Park::Forever))),
                "lock_and_park_probe",
                Vec::new(),
            )
            .await
            .expect("start_jobs succeeds");
        await_locked(&alpha, "host-alpha").await;

        let msg = sess.job_cancel(&ids[0]).await.expect("cancel succeeds");
        assert!(msg.contains("unlocked: host-alpha"), "got: {msg}");
        assert!(
            !saw_unlock(&null_host),
            "the scoped cancel touched the null group's lock: {msg}"
        );
        assert!(
            still_locked(&null_host),
            "the null group's lock must survive a scoped cancel"
        );
    }

    /// Hosts of the job's own group that it did not lock are untouched and
    /// unmentioned — the `run -t <subset>` case.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn forced_cancel_only_touches_the_hosts_the_job_locked() {
        let alpha = MockConnection::new("host-alpha").with_run_delay(Duration::from_secs(600));
        let beta = MockConnection::new("host-beta").with_run_delay(Duration::from_secs(600));

        let sess = session(Config::default());
        load_with_hosts(
            &sess,
            LOCK_RRID_A,
            &[("host-alpha", alpha.clone()), ("host-beta", beta.clone())],
        )
        .await;
        let registry = Arc::new(register_all());

        let ids = sess
            .start_jobs(
                Arc::clone(&registry),
                "run",
                vec!["-t".to_owned(), "host-alpha".to_owned(), "true".to_owned()],
            )
            .await
            .expect("start_jobs succeeds");
        await_locked(&alpha, "host-alpha").await;

        let msg = sess.job_cancel(&ids[0]).await.expect("cancel succeeds");
        assert!(msg.contains("unlocked: host-alpha"), "got: {msg}");
        // A whole-group release would report host-beta either way.
        assert!(
            !msg.contains("host-beta"),
            "a host the job never locked must not appear in the verdict: {msg}"
        );
        assert!(!saw_unlock(&beta), "host-beta was acted on");
    }

    /// An operator's `lock <comment>` reservation survives the cancel: a
    /// non-empty comment marks an **exclusive** hold (the PI assignment lock the
    /// session re-applies on every connect and reboot, or a manual reservation),
    /// while operation flows all stamp an empty comment.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn forced_cancel_leaves_a_comment_marked_reservation_alone() {
        let alpha = MockConnection::new("host-alpha").with_run_delay(Duration::from_secs(600));
        let reserved =
            MockConnection::new("host-reserved").with_run_delay(Duration::from_secs(600));

        let sess = session(Config::default());
        load_with_hosts(
            &sess,
            LOCK_RRID_A,
            &[
                ("host-alpha", alpha.clone()),
                ("host-reserved", reserved.clone()),
            ],
        )
        .await;
        let registry = Arc::new(register_all());

        // The real `lock` command, carrying a comment, on one host only: the
        // other takes the job's operation lock, which the cancel may release.
        sess.run_command(
            &registry,
            "lock",
            &[
                "-t".to_owned(),
                "host-reserved".to_owned(),
                "-c".to_owned(),
                "reserved-for-me".to_owned(),
            ],
        )
        .await
        .expect("lock succeeds");
        assert!(still_locked(&reserved), "the reservation was not taken");
        assert!(!still_locked(&alpha), "host-alpha must start unlocked");

        let ids = sess
            .start_jobs(
                Arc::clone(&registry),
                "run",
                vec!["-t".to_owned(), "host-alpha".to_owned(), "true".to_owned()],
            )
            .await
            .expect("start_jobs succeeds");
        await_locked(&alpha, "host-alpha").await;

        let msg = sess.job_cancel(&ids[0]).await.expect("cancel succeeds");
        assert!(msg.contains("unlocked: host-alpha"), "got: {msg}");
        assert!(
            !msg.contains("host-reserved"),
            "a comment-marked reservation must not appear in the verdict: {msg}"
        );
        assert!(
            still_locked(&reserved),
            "the cancel removed an operator's reservation"
        );
    }

    /// A client-supplied `-T` is recorded as the job's scope, so the cancel never
    /// reaches for the other loaded template.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn forced_cancel_honours_a_client_supplied_template_scope() {
        let alpha = MockConnection::new("host-alpha").with_run_delay(Duration::from_secs(600));
        let beta = MockConnection::new("host-beta");

        let sess = session(Config::default());
        load_with_hosts(&sess, LOCK_RRID_A, &[("host-alpha", alpha.clone())]).await;
        load_with_hosts(&sess, LOCK_RRID_B, &[("host-beta", beta.clone())]).await;
        let registry = Arc::new(register_all());

        let ids = sess
            .start_jobs(
                Arc::clone(&registry),
                "run",
                vec!["-T".to_owned(), LOCK_RRID_A.to_owned(), "true".to_owned()],
            )
            .await
            .expect("start_jobs succeeds");
        assert_eq!(ids.len(), 1, "-T narrows to one job: {ids:?}");
        await_locked(&alpha, "host-alpha").await;

        let msg = sess.job_cancel(&ids[0]).await.expect("cancel succeeds");
        assert!(msg.contains("unlocked: host-alpha"), "got: {msg}");
        assert!(
            !msg.contains(LOCK_RRID_B) && !msg.contains("host-beta"),
            "the unnamed template must not be in scope: {msg}"
        );
        assert!(!saw_unlock(&beta), "the other template was acted on");
    }

    /// The lingering active guard is dropped even when the release never reaches
    /// a single template — which is why it happens in a bounded preamble, before
    /// any gate or per-RRID wait. Here the per-template pass is blocked on the
    /// template's own dispatch lock for the whole budget, so a release that
    /// dropped the guard only *inside* that body would never drop it at all.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn forced_cancel_clears_the_active_guard_even_when_the_release_cannot_run() {
        let alpha = MockConnection::new("host-alpha");
        let beta = MockConnection::new("host-beta");

        let sess = session(Config::default());
        load_with_hosts(&sess, LOCK_RRID_A, &[("host-alpha", alpha.clone())]).await;
        load_with_hosts(&sess, LOCK_RRID_B, &[("host-beta", beta.clone())]).await;

        // Unscoped fan-out over two templates: the exclusive, inline dispatch
        // path, which when aborted leaves its active guard on the canonical
        // session. It parks on A, so the guard is A's.
        let registry = registry_with_probe(LockAndPark::parking_on(Park::Forever, LOCK_RRID_A));
        let job_id = sess
            .start_job(Arc::clone(&registry), "lock_and_park_probe", Vec::new())
            .expect("start_job succeeds");
        await_locked(&alpha, "host-alpha").await;

        // Block *both* templates' dispatch locks for the whole cancel. Taken
        // directly, not via `scoped_lock`, which would first queue on the gate
        // behind the job's exclusive hold and race the cancel.
        let blocker_a = sess.lock_for(LOCK_RRID_A).lock_owned().await;
        let blocker_b = sess.lock_for(LOCK_RRID_B).lock_owned().await;

        let budget = Duration::from_millis(200);
        let before = Instant::now();
        let msg = sess
            .job_cancel_with_budget(&job_id, budget)
            .await
            .expect("cancel succeeds");
        let elapsed = before.elapsed();

        assert!(
            msg.contains(&format!("lock state unknown on {LOCK_RRID_A}")),
            "the blocked template must be reported unknown: {msg}"
        );
        assert!(
            elapsed < CANCEL_GRACE + budget + Duration::from_millis(700),
            "the blocked release was not bounded: {elapsed:?}"
        );
        // Truthful: nothing was released.
        assert!(!saw_unlock(&alpha), "host-alpha was unlocked after all");

        drop(blocker_a);
        drop(blocker_b);
        let out = sess
            .run_command(
                &registry,
                "list_hosts",
                &["-T".to_owned(), LOCK_RRID_A.to_owned()],
            )
            .await
            .expect("list_hosts after a forced abort succeeds");
        assert!(
            out.contains("host-alpha"),
            "the active guard outlived the cancel, so the session reads the null \
             report: {out:?}"
        );
    }

    /// The budget covers the preamble too: a session mutex held by a live
    /// exclusive dispatch must not block `job_cancel`
    /// for that operation's whole duration.
    // Paused time: the grace and budget are tokio timers, so the bound below
    // is exact rather than a wall-clock margin.
    #[tokio::test(start_paused = true)]
    async fn forced_cancel_does_not_block_on_a_busy_session() {
        let alpha = MockConnection::new("host-alpha").with_run_delay(Duration::from_secs(600));

        let sess = session(Config::default());
        load_with_hosts(&sess, LOCK_RRID_A, &[("host-alpha", alpha.clone())]).await;
        let registry = Arc::new(register_all());

        // The scoped path touches the canonical session only briefly (to fork),
        // so the test can hold the mutex while the job is parked mid host-op.
        let ids = sess
            .start_jobs(Arc::clone(&registry), "run", vec!["true".to_owned()])
            .await
            .expect("start_jobs succeeds");
        await_locked(&alpha, "host-alpha").await;
        let busy = sess.session().lock().await;

        let budget = Duration::from_millis(200);
        let before = tokio::time::Instant::now();
        // Bounded so the failure reads as "job_cancel blocked" rather than as a
        // hung test.
        let msg = tokio::time::timeout(
            Duration::from_secs(20),
            sess.job_cancel_with_budget(&ids[0], budget),
        )
        .await
        .expect("job_cancel must not block on the session mutex")
        .expect("cancel succeeds");
        let elapsed = before.elapsed();

        assert!(msg.contains("forced abort"), "got: {msg}");
        assert!(
            msg.contains("the session was busy, so the release never ran"),
            "a skipped release must say so: {msg}"
        );
        assert!(
            msg.contains(&format!(
                "release with `unlock -t <host>` once no operation is running{RESERVATION_CAVEAT}"
            )),
            "got: {msg}"
        );
        assert!(!msg.contains("unlocked:"), "nothing was unlocked: {msg}");
        // Auto-advance fires the grace, then the budget: nothing else may wait.
        assert!(
            elapsed <= CANCEL_GRACE + budget + Duration::from_millis(5),
            "the preamble was outside the budget: {elapsed:?}"
        );
        assert!(still_locked(&alpha), "host-alpha's lock is gone after all");
        drop(busy);
    }

    /// A pass that releases one template and runs out of budget on the next
    /// reports both facts — the reply is not all-or-nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn forced_cancel_reports_released_and_expired_templates_together() {
        let quick = MockConnection::new("host-quick");
        let slow =
            MockConnection::new("host-slow").with_sftp_session_delay(Duration::from_millis(400));

        let sess = session(Config::default());
        load_with_hosts(&sess, LOCK_RRID_A, &[("host-quick", quick.clone())]).await;
        load_with_hosts(&sess, LOCK_RRID_B, &[("host-slow", slow.clone())]).await;

        // `start_job` records no scope, so the release falls back to both loaded
        // templates in registry order. The probe parks only on B, so A locks and
        // returns and *both* groups end up holding.
        let registry = registry_with_probe(LockAndPark::parking_on(Park::Forever, LOCK_RRID_B));
        let job_id = sess
            .start_job(Arc::clone(&registry), "lock_and_park_probe", Vec::new())
            .expect("start_job succeeds");
        await_locked(&quick, "host-quick").await;
        await_locked(&slow, "host-slow").await;

        let msg = sess
            .job_cancel_with_budget(&job_id, Duration::from_millis(200))
            .await
            .expect("cancel succeeds");
        assert!(
            msg.contains("unlocked: host-quick"),
            "the template that finished must be reported: {msg}"
        );
        assert!(
            msg.contains(&format!(
                "lock state unknown on host-slow of {LOCK_RRID_B} ("
            )),
            "the host that expired must be reported: {msg}"
        );
        assert!(still_locked(&slow), "host-slow's lock is gone after all");
    }

    /// A job scoped to an unloaded template has nothing of ours to release, and
    /// a release with nothing to report leaves the forced reply byte-identical.
    #[tokio::test]
    async fn forced_cancel_with_nothing_to_release_keeps_the_reply_unchanged() {
        let sess = session(Config::default());
        // A worker that never settles, recorded against an unloaded template.
        let job = Arc::new(StdMutex::new(Job {
            id: "probe-1".to_owned(),
            command: "probe".to_owned(),
            scope: CallScope::Templates(vec!["SUSE:Maintenance:9:9".to_owned()]),
            dispatched: Arc::default(),
            state: JobState::Running,
            started: Instant::now(),
            queued: Arc::default(),
            finished: None,
            result: None,
            error: None,
            exit_code: None,
            panicked: false,
            refused: false,
            handle: Some(tokio::spawn(async {
                tokio::time::sleep(Duration::from_secs(600)).await;
            })),
            cancel: CancellationToken::new(),
            done: CancellationToken::new(),
        }));
        sess.jobs.lock().unwrap().insert("probe-1".to_owned(), job);

        let msg = sess.job_cancel("probe-1").await.expect("cancel succeeds");
        assert_eq!(
            msg,
            "cancelled job probe-1 (forced abort after its grace; a host operation \
                 already in flight may still finish on the host)",
            "a silent release must not perturb the pinned forced reply"
        );
    }

    // ---- client cancel of a synthesised command tool (PR #476) ------------- //

    /// The client's own cancel must not strand the remote operation lock any more
    /// than `job_cancel` does: mint a token, give the dispatch [`CANCEL_GRACE`],
    /// then force-abort and release on its behalf. Driven through the real `run`
    /// on two hosts blocked mid-op, so the abort lands between lock and unlock.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn client_cancel_frees_the_stranded_operation_lock() {
        let alpha = MockConnection::new("host-alpha").with_run_delay(Duration::from_secs(600));
        let beta = MockConnection::new("host-beta").with_run_delay(Duration::from_secs(600));

        let sess = session(Config::default());
        load_with_hosts(
            &sess,
            LOCK_RRID_A,
            &[("host-alpha", alpha.clone()), ("host-beta", beta.clone())],
        )
        .await;
        let registry = Arc::new(register_all());

        let client_ct = CancellationToken::new();
        let call = tokio::spawn({
            let sess = Arc::clone(&sess);
            let registry = Arc::clone(&registry);
            let client_ct = client_ct.clone();
            async move {
                sess.run_command_client_cancellable(
                    &registry,
                    "run",
                    &["true".to_owned()],
                    None,
                    DEFAULT_PROGRESS_INTERVAL,
                    &client_ct,
                    None,
                )
                .await
            }
        });

        await_locked(&alpha, "host-alpha").await;
        await_locked(&beta, "host-beta").await;

        let before = Instant::now();
        client_ct.cancel();
        let outcome = tokio::time::timeout(
            CANCEL_GRACE + ABORT_UNLOCK_BUDGET + Duration::from_secs(3),
            call,
        )
        .await
        .expect("client cancel must not hang")
        .expect("spawned task did not panic");
        assert!(
            before.elapsed() < CANCEL_GRACE + ABORT_UNLOCK_BUDGET + Duration::from_secs(2),
            "client cancel took too long: {:?}",
            before.elapsed()
        );

        let ToolOutcome::Aborted(unlock) = outcome else {
            panic!("a run blocked mid host-op must be force-aborted");
        };
        assert!(
            unlock
                .clause()
                .is_some_and(|c| c.contains("host-alpha") && c.contains("host-beta")),
            "the unlock verdict must name the hosts it released"
        );
        assert!(saw_unlock(&alpha), "host-alpha's lock was never removed");
        assert!(saw_unlock(&beta), "host-beta's lock was never removed");
        assert!(!still_locked(&alpha), "host-alpha is still locked");
        assert!(!still_locked(&beta), "host-beta is still locked");
    }

    /// A dispatch force-aborted while still queued for its lock never ran, so
    /// the caller's slot stays empty and its record names no template; the
    /// unlock still releases the scope resolved afresh.
    #[tokio::test]
    async fn client_cancel_queued_for_the_lock_records_no_scope() {
        use mtui_hosts::Target;
        use mtui_types::enums::TargetState;

        let null_host = MockConnection::new("null-host");
        let mut null_target = Target::with_connection(
            "null-host",
            TargetState::Enabled,
            Box::new(null_host.clone()),
        );
        null_target.lock("").await.expect("null-host locked");
        let sess = session(Config::default());
        sess.session().lock().await.targets_mut().add(null_target);
        let registry = register_all();
        // Nothing loaded, so the dispatch wants the exclusive gate this blocks.
        let held = sess.raw_gate_shared().await;

        let client_ct = CancellationToken::new();
        client_ct.cancel();
        let ran_under = ScopeSlot::new();
        let outcome = sess
            .run_command_client_cancellable(
                &registry,
                "list_hosts",
                &[],
                None,
                DEFAULT_PROGRESS_INTERVAL,
                &client_ct,
                Some(&ran_under),
            )
            .await;
        drop(held);

        let ToolOutcome::Aborted(unlock) = outcome else {
            panic!("a dispatch that never got its lock must be force-aborted");
        };
        assert_eq!(ran_under.get(), None, "it never ran under a scope");
        assert!(
            saw_unlock(&null_host) && !still_locked(&null_host),
            "the fresh scope was not released: {:?}",
            unlock.clause()
        );
    }

    /// A body observing the seam unwinds inside [`CANCEL_GRACE`], and its **own**
    /// verdict comes back as `Completed`, not a synthetic forced-abort error.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn client_cancel_lets_a_cooperative_body_run_its_own_verdict() {
        let alpha = MockConnection::new("host-alpha");

        let sess = session(Config::default());
        load_with_hosts(&sess, LOCK_RRID_A, &[("host-alpha", alpha.clone())]).await;
        let registry = registry_with_probe(LockAndPark::new(Park::Seam));

        let client_ct = CancellationToken::new();
        let call = tokio::spawn({
            let sess = Arc::clone(&sess);
            let registry = Arc::clone(&registry);
            let client_ct = client_ct.clone();
            async move {
                sess.run_command_client_cancellable(
                    &registry,
                    "lock_and_park_probe",
                    &[],
                    None,
                    DEFAULT_PROGRESS_INTERVAL,
                    &client_ct,
                    None,
                )
                .await
            }
        });

        await_locked(&alpha, "host-alpha").await;
        client_ct.cancel();

        let outcome = tokio::time::timeout(CANCEL_GRACE + Duration::from_secs(3), call)
            .await
            .expect("a cooperative body must unwind well inside the grace")
            .expect("spawned task did not panic");

        let ToolOutcome::Completed(result) = outcome else {
            panic!("a body that observes the seam must not be force-aborted");
        };
        let err = result.expect_err("the probe reports its own cancellation");
        assert_eq!(
            err.stderr, "cancelled",
            "the flow's own verdict must survive unchanged: {err:?}"
        );
        assert!(
            !err.stderr.contains("forced abort"),
            "a cooperative stop must not read as a forced abort: {err:?}"
        );
        assert!(
            !saw_unlock(&alpha),
            "the cooperative arm must not run the abort-path release"
        );
    }

    /// The exclusive dispatch path: a force-aborted unscoped fan-out leaves the
    /// canonical session holding the active entry's guard, so the dispatch future
    /// must be dropped *before* the unlock pass — otherwise the pass deadlocks on
    /// the entry (or, bounded, reports `stalled`) and every later scoped dispatch
    /// on the template is refused as `template busy`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn client_cancel_on_the_exclusive_path_clears_the_active_guard() {
        let alpha = MockConnection::new("host-alpha");
        let beta = MockConnection::new("host-beta");

        let sess = session(Config::default());
        load_with_hosts(&sess, LOCK_RRID_A, &[("host-alpha", alpha.clone())]).await;
        load_with_hosts(&sess, LOCK_RRID_B, &[("host-beta", beta.clone())]).await;

        let registry = registry_with_probe(LockAndPark::new(Park::Forever));

        let client_ct = CancellationToken::new();
        let call = tokio::spawn({
            let sess = Arc::clone(&sess);
            let registry = Arc::clone(&registry);
            let client_ct = client_ct.clone();
            async move {
                sess.run_command_client_cancellable(
                    &registry,
                    "lock_and_park_probe",
                    &[],
                    None,
                    DEFAULT_PROGRESS_INTERVAL,
                    &client_ct,
                    None,
                )
                .await
            }
        });

        await_locked(&alpha, "host-alpha").await;
        client_ct.cancel();

        // The unfixed deadlock/stall would hang here forever, not merely fail.
        let outcome = tokio::time::timeout(Duration::from_secs(20), call)
            .await
            .expect("run_command_client_cancellable must not deadlock on the lingering guard")
            .expect("spawned task did not panic");
        let ToolOutcome::Aborted(_) = outcome else {
            panic!("a body parked forever must be force-aborted");
        };
        assert!(saw_unlock(&alpha), "host-alpha's lock was never removed");
        assert!(!still_locked(&alpha), "host-alpha is still locked");

        // No active guard may remain; see
        // `forced_cancel_on_the_exclusive_path_unlocks_and_clears_the_active_guard`.
        let out = sess
            .run_command(
                &registry,
                "list_hosts",
                &["-T".to_owned(), LOCK_RRID_A.to_owned()],
            )
            .await
            .expect("list_hosts after a client cancel succeeds");
        assert!(
            out.contains("host-alpha"),
            "a lingering active guard sent the dispatch to the null report: {out:?}"
        );
    }

    // ---- progress heartbeats ----------------------------------------------- //

    #[derive(Default)]
    struct RecordingSink {
        calls: StdMutex<Vec<(f64, String)>>,
    }

    impl RecordingSink {
        fn calls(&self) -> Vec<(f64, String)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl ProgressSink for RecordingSink {
        fn report<'a>(
            &'a self,
            progress: f64,
            message: &'a str,
        ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
            let message = message.to_owned();
            Box::pin(async move {
                self.calls.lock().unwrap().push((progress, message));
            })
        }
    }

    /// Records the attempt then "fails". A `ProgressSink` swallows its own
    /// transport errors, so from the loop's view this is indistinguishable from a
    /// working sink — which is how the command result can be asserted to survive
    /// a send that would have failed.
    #[derive(Default)]
    struct FailingSink {
        calls: StdMutex<usize>,
    }

    impl ProgressSink for FailingSink {
        fn report<'a>(
            &'a self,
            _progress: f64,
            _message: &'a str,
        ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
            Box::pin(async move {
                *self.calls.lock().unwrap() += 1;
                // Propagates nothing, mirroring the real rmcp sink, which logs a
                // send error at DEBUG and swallows it.
            })
        }
    }

    /// `sink = None` is zero-overhead: no frames, same stdout as `run_command`.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn run_command_with_progress_none_emits_no_frames() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let config = test_config();
        let sess = session(config);
        let registry = register_all();
        let sink = RecordingSink::default();

        let out = sess
            .run_command_with_progress(
                &registry,
                "whoami",
                &[],
                None,
                Duration::from_millis(1),
                None,
            )
            .await
            .expect("whoami succeeds");
        assert!(out.starts_with("User: testuser"), "got: {out:?}");
        // The sink was built but never passed, so it recorded nothing.
        assert!(sink.calls().is_empty(), "no frames on the None path");
    }

    /// A slow future with a small interval fires >= 1 monotonic frame, each
    /// carrying the command name, and its output is returned unchanged. Driven
    /// over a controlled sleep to keep the timing deterministic.
    #[tokio::test]
    async fn run_with_heartbeat_fires_for_slow_future() {
        let sink = RecordingSink::default();
        let body = async {
            tokio::time::sleep(Duration::from_millis(250)).await;
            "done"
        };

        let out = run_with_heartbeat(
            body,
            Some(&sink),
            "_sleepy_command",
            Duration::from_millis(50),
        )
        .await;
        assert_eq!(out, "done", "future output returned unchanged");

        let calls = sink.calls();
        assert!(!calls.is_empty(), "at least one heartbeat fired: {calls:?}");
        for (progress, message) in &calls {
            assert!(*progress >= 0.0, "progress non-negative");
            assert!(
                message.contains("_sleepy_command"),
                "frame names the command: {message:?}"
            );
        }
        let values: Vec<f64> = calls.iter().map(|(p, _)| *p).collect();
        let mut sorted = values.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert_eq!(values, sorted, "progress monotonic: {values:?}");
    }

    /// A slow dispatch heart-beats through both progress entrypoints.
    #[tokio::test]
    async fn slow_dispatches_heartbeat_through_both_progress_entrypoints() {
        use clap::ArgMatches;
        use mtui_core::{Command, CommandResult, Scope};

        struct Slow;
        #[async_trait::async_trait]
        impl Command for Slow {
            fn name(&self) -> &'static str {
                "slow_progress_probe"
            }
            fn scope(&self) -> Scope {
                Scope::Fanout
            }
            async fn call(&self, _session: &mut Session, _args: &ArgMatches) -> CommandResult {
                tokio::time::sleep(Duration::from_millis(150)).await;
                Ok(())
            }
        }
        let mut registry = Registry::new();
        registry.register(Arc::new(Slow));
        let sess = session(Config::default());
        let interval = Duration::from_millis(20);

        let sink = RecordingSink::default();
        sess.run_command_with_progress(
            &registry,
            "slow_progress_probe",
            &[],
            Some(&sink),
            interval,
            None,
        )
        .await
        .expect("slow probe succeeds");
        assert!(!sink.calls().is_empty(), "run_command_with_progress beats");

        let sink = RecordingSink::default();
        let outcome = sess
            .run_command_client_cancellable(
                &registry,
                "slow_progress_probe",
                &[],
                Some(&sink),
                interval,
                &CancellationToken::new(),
                None,
            )
            .await;
        assert!(matches!(outcome, ToolOutcome::Completed(Ok(_))));
        assert!(
            !sink.calls().is_empty(),
            "run_command_client_cancellable beats"
        );
    }

    /// A future finishing well inside the interval fires zero frames.
    #[tokio::test]
    async fn run_with_heartbeat_no_frames_for_fast_future() {
        let sink = RecordingSink::default();
        let out =
            run_with_heartbeat(async { 7 }, Some(&sink), "fast", Duration::from_secs(1)).await;
        assert_eq!(out, 7);
        assert!(sink.calls().is_empty(), "no frames: {:?}", sink.calls());
    }

    /// The heartbeat path passes `McpCommandError` through unchanged.
    #[tokio::test]
    async fn run_command_with_progress_propagates_command_error() {
        let sess = session(Config::default());
        let registry = register_all();
        let sink = RecordingSink::default();

        let err = sess
            .run_command_with_progress(
                &registry,
                "no_such_command",
                &[],
                Some(&sink),
                Duration::from_millis(50),
                None,
            )
            .await
            .expect_err("unknown command must fail");
        assert_eq!(err.exit_code, 1, "unknown command is exit 1");
    }

    /// A sink whose send would fail must not mask the command result. Driven on a
    /// paused clock so the schedule is exact rather than a race against wall
    /// time: tokio auto-advances to each next timer, so the ticks land at virtual
    /// 40/80/120ms and the body completes at 150ms — three attempted sends, every
    /// run, where the wall-clock version could see zero on a starved CPU.
    #[tokio::test(start_paused = true)]
    async fn run_with_heartbeat_send_failure_does_not_mask_result() {
        let sink = FailingSink::default();
        let body = async {
            tokio::time::sleep(Duration::from_millis(150)).await;
            "ok"
        };

        let out = run_with_heartbeat(
            body,
            Some(&sink),
            "_sleepy_command",
            Duration::from_millis(40),
        )
        .await;
        assert_eq!(out, "ok", "result survives a failing sink");
        assert_eq!(
            *sink.calls.lock().unwrap(),
            3,
            "every tick before completion attempted a send (40/80/120ms)"
        );
    }

    /// A maintenance document for `id`, as TeReGen serves it.
    fn served_document(id: &str) -> String {
        format!(
            r#"{{
                "schema_version": "1.0", "id": "{id}", "kind": "maintenance",
                "workflow": "obs", "generated_at": "2026-01-01T00:00:00Z",
                "verdict": null, "comment": null,
                "people": {{"testers": [], "reviewer": {{"name": null}}}},
                "update": {{"packager": "p", "source_packages": ["a"], "origin": {{}},
                           "products": [{{"name": "n", "version": "v", "archs": ["x86_64"]}}],
                           "patches": [{{"id": "1", "title": "t"}}]}},
                "install": {{"repository": "http://x/", "targets": [{{
                    "product": "n", "version": "v", "arch": "x86_64",
                    "repository": "http://x/r", "binaries": {{"a": "1-1.x86_64"}}
                }}], "test_platforms": []}},
                "issues": {{}}, "testing": {{}},
                "review": {{
                    "source": {{"new_version_or_package": false,
                               "all_tracked_issues_documented": true,
                               "untracked_changes": false, "comment": null}},
                    "build_log": {{"test_suite_present": false, "test_suite_sufficient": false,
                                  "test_suite_passed": null, "comment": null}}
                }}
            }}"#
        )
    }

    /// A TeReGen serving `rrid`'s document and the shipped schema, and a
    /// session config pointing at it with its own template dir.
    async fn teregen_serving(rrid: &str) -> (wiremock::MockServer, tempfile::TempDir, Config) {
        use wiremock::matchers::{method, path};
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(method("GET"))
            .and(path(format!("/reports/{rrid}")))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_string(served_document(rrid))
                    .insert_header("etag", "\"fixture\""),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(method("GET"))
            .and(path("/schema"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_string(mtui_types::report_document::SCHEMA_JSON),
            )
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().expect("template dir");
        let mut config = test_config();
        config.teregen_api_v2 = server.uri();
        config.template_dir = dir.path().to_path_buf();
        (server, dir, config)
    }

    /// Waits until job `id`'s request holds its locks.
    async fn await_job_holding(sess: &McpSession, id: &str) {
        for _ in 0..400 {
            let holding = sess.lock_view().as_array().is_some_and(|rows| {
                rows.iter()
                    .any(|r| r["job"] == id && r["state"] == "holding")
            });
            if holding {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("job {id} never held its locks");
    }

    /// Loading a template the session does not hold yet goes ahead while
    /// another template's background job keeps running.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_new_template_loads_while_a_background_job_runs() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let (_teregen, _dir, config) = teregen_serving(RRID_B).await;
        let sess = session(config);
        seed_one_template(&sess, RRID_A).await;
        let registry = registry_with(Probe::forever("park_probe"));
        let ids = sess
            .start_jobs(Arc::clone(&registry), "park_probe", Vec::new())
            .await
            .expect("start_jobs succeeds");
        await_job_holding(&sess, &ids[0]).await;

        let out = sess
            .run_command(
                &registry,
                "load_template",
                &["-k".to_owned(), RRID_B.to_owned()],
            )
            .await
            .expect("the load is not refused");

        assert!(out.contains(&format!("loaded {RRID_B} (")), "{out}");
        {
            let canonical = sess.session().lock().await;
            assert_eq!(canonical.templates.rrids(), [RRID_A, RRID_B]);
            assert_eq!(canonical.templates.active_rrid(), Some(RRID_B));
        }
        let job = sess
            .job_status_wait(&ids[0], Duration::ZERO)
            .await
            .expect("the job exists");
        assert_eq!(job.state, JobState::Running);
        sess.job_cancel(&ids[0]).await.expect("cancel answers");
    }

    /// `RRID_B` loaded through the tool on a TeReGen answering a request for
    /// that copy with `304` when `unchanged`, then `RRID_A` seeded active
    /// and held by a background job.
    async fn reload_behind_a_job(
        unchanged: bool,
    ) -> (
        Arc<McpSession>,
        Arc<Registry>,
        String,
        wiremock::MockServer,
        tempfile::TempDir,
    ) {
        use wiremock::matchers::{header, method, path};
        let (teregen, dir, config) = teregen_serving(RRID_B).await;
        if unchanged {
            wiremock::Mock::given(method("GET"))
                .and(path(format!("/reports/{RRID_B}")))
                .and(header("if-none-match", "\"fixture\""))
                .respond_with(wiremock::ResponseTemplate::new(304))
                .with_priority(1)
                .mount(&teregen)
                .await;
        }
        let sess = session(config);
        let registry = registry_with(Probe::forever("park_probe"));
        sess.run_command(&registry, "load_template", &load_argv(RRID_B))
            .await
            .expect("the first load");
        seed_one_template(&sess, RRID_A).await;
        let ids = sess
            .start_jobs(
                Arc::clone(&registry),
                "park_probe",
                vec!["-T".to_owned(), RRID_A.to_owned()],
            )
            .await
            .expect("start_jobs succeeds");
        assert_eq!(ids.len(), 1, "the job holds RRID_A alone");
        await_job_holding(&sess, &ids[0]).await;
        (sess, registry, ids[0].clone(), teregen, dir)
    }

    /// A reload of a loaded, unchanged template only makes it active again,
    /// under its own lock, while another template's background job runs.
    /// Mutation caught: the fast path disabled, which takes the exclusive
    /// gate and is refused behind the job.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn an_unchanged_reload_activates_while_a_background_job_runs() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let (sess, registry, job, _teregen, _dir) = reload_behind_a_job(true).await;

        let out = sess
            .run_command(&registry, "load_template", &load_argv(RRID_B))
            .await
            .expect("the reload is not refused");

        assert!(
            out.contains(&format!("activated {RRID_B}, already loaded and unchanged")),
            "{out}"
        );
        assert_eq!(
            sess.session().lock().await.templates.active_rrid(),
            Some(RRID_B)
        );
        let status = sess
            .job_status_wait(&job, Duration::ZERO)
            .await
            .expect("the job exists");
        assert_eq!(status.state, JobState::Running);
        sess.job_cancel(&job).await.expect("cancel answers");
    }

    /// A verdict write to `RRID_B` carrying `extra`.
    async fn write_verdict(
        sess: &McpSession,
        value: &str,
        extra: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let mut kwargs =
            serde_json::json!({"section": "verdict", "value": value, "template": RRID_B});
        for (key, arg) in extra.as_object().unwrap() {
            kwargs[key] = arg.clone();
        }
        let kwargs = kwargs.as_object().unwrap();
        crate::document_tools::dispatch_document_tool(sess, "report_section_write", kwargs, None)
            .await
            .map_err(|e| e.stderr)
    }

    /// Mutations caught: a writer's hold dropped by a `load_template` that
    /// only reactivates or that is refused for the uncommitted edits, or kept
    /// across one that replaces the loaded copy.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_writers_hold_lasts_until_load_template_replaces_the_copy() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let (sess, registry, job, _teregen, _dir) = reload_behind_a_job(true).await;
        sess.job_cancel(&job).await.expect("cancel answers");
        let tagged = serde_json::json!({"writer": "agent-a"});
        write_verdict(&sess, "PASSED", tagged).await.unwrap();

        let out = sess
            .run_command(&registry, "load_template", &load_argv(RRID_B))
            .await
            .expect("the reload is not refused");
        assert!(out.contains(&format!("activated {RRID_B}")), "{out}");
        let msg = write_verdict(&sess, "FAILED", serde_json::json!({})).await;
        assert!(
            msg.unwrap_err()
                .starts_with(&format!("template {RRID_B} is held by writer `agent-a`")),
        );

        let mut argv = load_argv(RRID_B);
        argv.push("--restore-uncommitted".to_owned());
        let refused = sess.run_command(&registry, "load_template", &argv).await;
        let why = refused.expect_err("the edits are not committed").stderr;
        assert!(why.contains("pass --discard-authored"), "{why}");
        let msg = write_verdict(&sess, "FAILED", serde_json::json!({})).await;
        assert!(
            msg.unwrap_err()
                .starts_with(&format!("template {RRID_B} is held by writer `agent-a`")),
        );

        let mut argv = load_argv(RRID_B);
        argv.push("--discard-authored".to_owned());
        sess.run_command(&registry, "load_template", &argv)
            .await
            .expect("the full reload");
        write_verdict(&sess, "FAILED", serde_json::json!({}))
            .await
            .unwrap();
    }

    /// A reload of a template whose server copy changed still needs the
    /// exclusive gate, and is refused behind the job as before. Mutation
    /// caught: the changed copy only re-activated.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_changed_reload_is_still_refused_behind_a_background_job() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let (sess, registry, job, _teregen, _dir) = reload_behind_a_job(false).await;

        let err = sess
            .run_command(&registry, "load_template", &load_argv(RRID_B))
            .await
            .expect_err("the reload needs the whole session");

        assert!(
            err.stderr
                .starts_with("session busy: background jobs hold the session"),
            "{}",
            err.stderr
        );
        assert_eq!(
            sess.session().lock().await.templates.active_rrid(),
            Some(RRID_A)
        );
        sess.job_cancel(&job).await.expect("cancel answers");
    }

    /// `force_continue` still reloads under the exclusive gate. Mutation
    /// caught: the flag ignored by the plan.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_forced_reload_is_still_refused_behind_a_background_job() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let (sess, registry, job, _teregen, _dir) = reload_behind_a_job(true).await;
        let mut argv = load_argv(RRID_B);
        argv.push("--force-continue".to_owned());

        let err = sess
            .run_command(&registry, "load_template", &argv)
            .await
            .expect_err("a forced reload needs the whole session");

        assert!(
            err.stderr
                .starts_with("session busy: background jobs hold the session"),
            "{}",
            err.stderr
        );
        sess.job_cancel(&job).await.expect("cancel answers");
    }

    /// An unchanged reload on a session that began to close is refused by the
    /// canonical session, and leaves the active template as it was. Mutation
    /// caught: the publisher's activation ignoring the retired flag.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn an_unchanged_reload_on_a_closing_session_is_refused() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let (sess, registry, job, _teregen, _dir) = reload_behind_a_job(true).await;
        sess.retired.store(true, Ordering::SeqCst);

        let err = sess
            .run_command(&registry, "load_template", &load_argv(RRID_B))
            .await
            .expect_err("a closing session refuses the activation");

        assert!(err.stderr.contains("session closed"), "{}", err.stderr);
        assert_eq!(
            sess.session().lock().await.templates.active_rrid(),
            Some(RRID_A)
        );
        sess.job_cancel(&job).await.expect("cancel answers");
    }

    /// With nothing else running, a changed reload found under its own lock
    /// runs again exclusively and replaces the loaded copy. Mutation caught:
    /// the retry dropped, which surfaces the fork's refusal.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_changed_reload_is_retried_on_the_whole_session() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let (_teregen, _dir, config) = teregen_serving(RRID_B).await;
        let sess = session(config);
        let registry = register_all();
        sess.run_command(&registry, "load_template", &load_argv(RRID_B))
            .await
            .expect("the first load");
        let before = sess.session().lock().await.templates.handle(RRID_B);

        let out = sess
            .run_command(&registry, "load_template", &load_argv(RRID_B))
            .await
            .expect("the reload");

        assert!(out.contains(&format!("loaded {RRID_B} (")), "{out}");
        let after = sess.session().lock().await.templates.handle(RRID_B);
        assert!(!Arc::ptr_eq(&before.unwrap(), &after.unwrap()));
    }

    /// The retry of a changed reload trusts the fork's check: the document is
    /// fetched once by that check and once by the full load. Mutation caught:
    /// the retry asking TeReGen again.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_changed_reload_fetches_the_document_twice() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let (teregen, _dir, config) = teregen_serving(RRID_B).await;
        let sess = session(config);
        let registry = register_all();
        sess.run_command(&registry, "load_template", &load_argv(RRID_B))
            .await
            .expect("the first load");
        let document = format!("/reports/{RRID_B}");
        let fetches = async || {
            teregen
                .received_requests()
                .await
                .expect("requests are recorded")
                .iter()
                .filter(|r| r.method == wiremock::http::Method::GET && r.url.path() == document)
                .count()
        };
        let before = fetches().await;

        sess.run_command(&registry, "load_template", &load_argv(RRID_B))
            .await
            .expect("the reload");

        assert_eq!(fetches().await - before, 2);
    }

    /// A slow foreground call holding the gate shared, not a job, does not
    /// keep a load of a template not loaded yet out either.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_new_template_loads_while_a_foreground_call_holds_the_gate() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let (_teregen, _dir, config) = teregen_serving(RRID_B).await;
        let sess = session(config);
        seed_one_template(&sess, RRID_A).await;
        let registry = registry_with(Probe::forever("park_probe").session_level());
        let parked = AbortOnDrop(tokio::spawn({
            let sess = Arc::clone(&sess);
            let registry = Arc::clone(&registry);
            async move {
                Caller::tool("park_probe")
                    .scope(sess.run_command(&registry, "park_probe", &[]))
                    .await
            }
        }));
        await_lock_row(&sess, |r| {
            r["tool"] == "park_probe" && r["gate"] == "shared" && r["state"] == "holding"
        })
        .await;

        sess.run_command(&registry, "load_template", &load_argv(RRID_B))
            .await
            .expect("the load is not refused");

        assert!(sess.session().lock().await.templates.contains(RRID_B));
        assert!(!parked.0.is_finished(), "the foreground call still runs");
    }

    /// A TeReGen answering `rrid`'s document only after `delay`.
    async fn slow_teregen(
        rrid: &str,
        delay: Duration,
    ) -> (wiremock::MockServer, tempfile::TempDir, Config) {
        use wiremock::matchers::{method, path};
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(method("GET"))
            .and(path(format!("/reports/{rrid}")))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_string(served_document(rrid))
                    .insert_header("etag", "\"fixture\"")
                    .set_delay(delay),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(method("GET"))
            .and(path("/schema"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_string(mtui_types::report_document::SCHEMA_JSON),
            )
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().expect("template dir");
        let mut config = test_config();
        config.teregen_api_v2 = server.uri();
        config.template_dir = dir.path().to_path_buf();
        (server, dir, config)
    }

    /// Waits until `server` has received a request.
    async fn await_request(server: &wiremock::MockServer) {
        for _ in 0..400 {
            if !server
                .received_requests()
                .await
                .unwrap_or_default()
                .is_empty()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the load never asked TeReGen");
    }

    /// A close while a load waits for TeReGen leaves nothing behind: the load
    /// fails instead of adding a template no teardown would reach.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_close_during_a_load_leaves_no_template_behind() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let (server, _dir, config) = slow_teregen(RRID_B, Duration::from_millis(500)).await;
        let sess = session(config);
        let load = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move {
                sess.run_command(&register_all(), "load_template", &load_argv(RRID_B))
                    .await
            }
        });
        await_request(&server).await;

        assert!(sess.close().await, "nothing to tear down yet");
        let err = load.await.expect("joins").expect_err("the load is refused");

        assert!(
            err.stderr.contains("closed") && err.stderr.contains(RRID_B),
            "{}",
            err.stderr
        );
        let mut canonical = sess.session().lock().await;
        assert!(
            canonical.templates.is_empty(),
            "{:?}",
            canonical.templates.rrids()
        );
        assert!(
            canonical.take_teardown_units().is_empty(),
            "no host attached"
        );
    }

    /// A load dropped while it waits for TeReGen, as a client disconnect
    /// drops its call, leaves no per-RRID lock behind.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_load_dropped_mid_fetch_leaves_no_template_lock_behind() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let (server, _dir, config) = slow_teregen(RRID_B, Duration::from_secs(30)).await;
        let sess = session(config);
        let load = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move {
                sess.run_command(&register_all(), "load_template", &load_argv(RRID_B))
                    .await
            }
        });
        await_request(&server).await;
        assert!(sess.rrid_locks.lock().unwrap().contains_key(RRID_B));

        load.abort();
        assert!(load.await.expect_err("aborted").is_cancelled());

        assert!(!sess.rrid_locks.lock().unwrap().contains_key(RRID_B));
    }

    /// Prints the templates the session it runs on holds; session-level when
    /// `shared`, so it takes the gate shared with no template lock.
    struct ForkTemplates {
        name: &'static str,
        shared: bool,
    }

    #[async_trait::async_trait]
    impl mtui_core::Command for ForkTemplates {
        fn name(&self) -> &'static str {
            self.name
        }

        fn scope(&self) -> mtui_core::Scope {
            if self.shared {
                mtui_core::Scope::Single
            } else {
                mtui_core::Scope::Active
            }
        }

        fn reads_resolved_report(&self) -> bool {
            !self.shared
        }

        async fn call(
            &self,
            session: &mut Session,
            _args: &clap::ArgMatches,
        ) -> mtui_core::CommandResult {
            let rrids = session.templates.rrids().join(",");
            session.display.println(&rrids);
            Ok(())
        }
    }

    /// Runs `probe` with `argv` while a load of `RRID_B` publishes the moment
    /// the call takes the hold its fork is built in: the publish queues on
    /// that hold and lands as soon as it is released. Returns the probe's
    /// output, after checking the publish did land.
    async fn run_with_a_publish_queued_on_the_fork_hold(
        probe: ForkTemplates,
        argv: &[String],
    ) -> String {
        use mtui_testreport::{ObsReport, TestReport};
        use mtui_types::RequestReviewID;

        let sess = session(test_config());
        seed_one_template(&sess, RRID_A).await;
        let mut report = ObsReport::new(test_config());
        report.base_mut().rrid = Some(RequestReviewID::parse(RRID_B).unwrap());
        let entry: ReportEntry = Arc::new(Mutex::new(Box::new(report)));
        let queued: Arc<StdMutex<Option<JoinHandle<bool>>>> = Arc::new(StdMutex::new(None));
        let publish = sess.load_publisher();
        *sess.fork_hook.lock().unwrap() = Some(Arc::new({
            let queued = Arc::clone(&queued);
            move || {
                let (publish, entry, queued) = (
                    Arc::clone(&publish),
                    Arc::clone(&entry),
                    Arc::clone(&queued),
                );
                Box::pin(async move {
                    if queued.lock().unwrap().is_some() {
                        return;
                    }
                    let mut publishing = publish.publish(RRID_B.to_owned(), entry);
                    // One poll queues it on the held session mutex, ahead of
                    // any later hold; the spawned task keeps its place.
                    let first = tokio::time::timeout(Duration::ZERO, &mut publishing).await;
                    assert!(first.is_err(), "the publish landed inside the hold");
                    *queued.lock().unwrap() = Some(tokio::spawn(publishing));
                })
            }
        }));
        let name = probe.name;
        let registry = registry_with(probe);

        let out = sess.run_command(&registry, name, argv).await.expect("runs");

        let publishing = queued.lock().unwrap().take().expect("the hook fired");
        assert!(publishing.await.expect("joins"), "the publish was refused");
        assert!(sess.session().lock().await.templates.contains(RRID_B));
        out
    }

    /// A template published while a scoped call confirms its plan does not
    /// reach that call's fork: the fork is built in the hold that confirms
    /// the plan, so it holds only templates the plan saw.
    #[tokio::test]
    async fn a_publish_racing_a_scoped_call_stays_out_of_its_fork() {
        let probe = ForkTemplates {
            name: "fork_templates_probe",
            shared: false,
        };
        let out = run_with_a_publish_queued_on_the_fork_hold(
            probe,
            &["-T".to_owned(), RRID_A.to_owned()],
        )
        .await;
        assert_eq!(out.trim(), RRID_A);
    }

    /// The same for a session-level call: its fork is built in the hold it
    /// takes for it, not in a later one a publish could precede.
    #[tokio::test]
    async fn a_publish_racing_a_shared_call_stays_out_of_its_fork() {
        let probe = ForkTemplates {
            name: "fork_templates_shared_probe",
            shared: true,
        };
        let out = run_with_a_publish_queued_on_the_fork_hold(probe, &[]).await;
        assert_eq!(out.trim(), RRID_A);
    }

    fn load_argv(rrid: &str) -> Vec<String> {
        vec!["-k".to_owned(), rrid.to_owned()]
    }

    /// Waits until the lock view has a row `matches` selects.
    async fn await_lock_row(sess: &McpSession, matches: impl Fn(&serde_json::Value) -> bool) {
        for _ in 0..400 {
            if sess
                .lock_view()
                .as_array()
                .is_some_and(|rows| rows.iter().any(&matches))
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("no such lock row: {}", sess.lock_view());
    }

    /// A load of a template not loaded yet takes that template's lock and the
    /// gate shared; so does a plain reload of a loaded one, which may only
    /// make it active again; a forced reload stays exclusive.
    #[tokio::test]
    async fn only_a_forced_reload_takes_the_exclusive_gate() {
        let sess = session(Config::default());
        seed_one_template(&sess, RRID_A).await;
        let registry = register_all();

        let mut forced = load_argv("S:M:1:1");
        forced.push("--discard-authored".to_owned());
        let reload = sess.command_lock(&registry, "load_template", &forced).await;
        assert!(matches!(reload, Ok(CommandLock::Exclusive(..))));
        drop(reload);

        let reload = sess
            .command_lock(&registry, "load_template", &load_argv("S:M:1:1"))
            .await;
        assert!(
            matches!(
                &reload,
                Ok(CommandLock::Scoped {
                    loads: None,
                    reactivates: true,
                    ..
                })
            ),
            "a plain reload takes the template's own lock"
        );
        drop(reload);

        let load = sess
            .command_lock(&registry, "load_template", &load_argv("S:M:2:2"))
            .await
            .expect("not refused");
        assert!(
            matches!(&load, CommandLock::Scoped { loads: Some(r), .. } if r == RRID_B),
            "the short spelling is canonical, so it keys the same lock"
        );
        let view = sess.lock_view();
        assert_eq!(
            (&view[0]["rrid"], &view[0]["gate"], &view[0]["state"]),
            (
                &serde_json::json!(RRID_B),
                &serde_json::json!("shared"),
                &serde_json::json!("holding")
            ),
            "{view}"
        );
    }

    /// Two loads of one new template run one after the other, and the second,
    /// finding it loaded, holds it as a reload that may only re-activate it.
    #[tokio::test]
    async fn a_second_load_of_a_template_waits_and_then_holds_it_as_a_reload() {
        let sess = session(Config::default());
        let registry = register_all();
        let first = sess
            .command_lock(&registry, "load_template", &load_argv(RRID_B))
            .await
            .expect("first load");

        let second = tokio::spawn({
            let sess = Arc::clone(&sess);
            let registry = register_all();
            async move {
                sess.command_lock(&registry, "load_template", &load_argv(RRID_B))
                    .await
                    .map(|lock| {
                        matches!(
                            lock,
                            CommandLock::Scoped {
                                loads: None,
                                reactivates: true,
                                ..
                            }
                        )
                    })
            }
        });
        await_lock_row(&sess, |r| {
            r["rrid"] == RRID_B && r["state"] == "waiting_template"
        })
        .await;
        seed_one_template(&sess, RRID_B).await;
        drop(first);

        assert!(
            second.await.expect("joins").expect("not refused"),
            "the second load must see the first's template and hold it as a reload"
        );
    }

    /// `unload` of a template mid-load waits for the load, which holds the
    /// gate shared, and `session_info`'s lock view shows it waiting.
    #[tokio::test]
    async fn an_unload_waits_for_a_load_of_the_same_template_in_flight() {
        let sess = session(Config::default());
        let registry = register_all();
        let load = sess
            .command_lock(&registry, "load_template", &load_argv(RRID_B))
            .await
            .expect("load");

        let unload = tokio::spawn({
            let sess = Arc::clone(&sess);
            let registry = register_all();
            async move {
                sess.command_lock(&registry, "unload", &[RRID_B.to_owned()])
                    .await
                    .map(|lock| matches!(lock, CommandLock::Exclusive(..)))
            }
        });
        sess.await_exclusive_waiter().await;
        assert!(!unload.is_finished(), "the unload ran under the load");
        let view = sess.lock_view();
        assert!(
            view.as_array()
                .is_some_and(|rows| rows.iter().any(|r| r["tool"] == "unload"
                    && r["gate"] == "exclusive"
                    && r["state"] == "waiting_gate"
                    && r["elapsed_s"].is_u64())),
            "{view}"
        );
        seed_one_template(&sess, RRID_B).await;
        drop(load);

        assert!(unload.await.expect("joins").expect("not refused"));
    }

    /// A call on a template that joined the session mid-load waits for the
    /// load to end.
    #[tokio::test]
    async fn a_call_on_a_template_mid_load_waits_for_the_load() {
        let sess = session(Config::default());
        let registry = register_all();
        let load = sess
            .command_lock(&registry, "load_template", &load_argv(RRID_B))
            .await
            .expect("load");
        seed_one_template(&sess, RRID_B).await;

        let call = tokio::spawn({
            let sess = Arc::clone(&sess);
            let registry = register_all();
            async move {
                let argv = ["-T".to_owned(), RRID_B.to_owned()];
                sess.command_lock(&registry, "list_hosts", &argv)
                    .await
                    .map(|lock| matches!(lock, CommandLock::Scoped { loads: None, .. }))
            }
        });
        await_lock_row(&sess, |r| {
            r["tool"] == "list_hosts" && r["state"] == "waiting_template"
        })
        .await;
        assert!(!call.is_finished());
        drop(load);

        assert!(call.await.expect("joins").expect("not refused"));
    }

    /// A load that fails leaves no per-RRID lock behind for the RRID.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_failed_load_leaves_no_template_lock_behind() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let server = wiremock::MockServer::start().await;
        let dir = tempfile::tempdir().expect("template dir");
        let mut config = test_config();
        config.teregen_api_v2 = server.uri();
        config.template_dir = dir.path().to_path_buf();
        let sess = session(config);
        let registry = register_all();

        let err = sess
            .run_command(&registry, "load_template", &load_argv(RRID_B))
            .await
            .expect_err("nothing to load");
        assert!(err.stderr.contains("could not load"), "{}", err.stderr);
        assert!(!sess.rrid_locks.lock().unwrap().contains_key(RRID_B));
        assert!(sess.session().lock().await.templates.is_empty());
    }

    /// A load waits for the session mutex an exclusive dispatch holds for its
    /// whole run no longer than an exclusive call waits for the gate.
    #[tokio::test(start_paused = true)]
    async fn a_load_behind_an_exclusive_dispatch_is_refused_as_busy() {
        let sess = session(Config::default());
        let registry = registry_with(Probe::forever("park_probe"));
        let _parked = AbortOnDrop(tokio::spawn({
            let sess = Arc::clone(&sess);
            let registry = Arc::clone(&registry);
            async move {
                Caller::tool("park_probe")
                    .scope(sess.run_command(&registry, "park_probe", &[]))
                    .await
            }
        }));
        await_lock_row(&sess, |r| {
            r["tool"] == "park_probe" && r["gate"] == "exclusive" && r["state"] == "holding"
        })
        .await;

        let err = tokio::time::timeout(
            GATE_EXCLUSIVE_WAIT * 2,
            sess.run_command(&registry, "load_template", &load_argv(RRID_B)),
        )
        .await
        .expect("the load is not left waiting")
        .expect_err("the load is refused");

        assert!(
            err.stderr
                .starts_with("session busy: the session stayed held for 60s; held by: park_probe"),
            "{}",
            err.stderr
        );
    }

    /// A load dropped while it waits for the gate, before it holds anything,
    /// leaves no per-RRID lock behind.
    #[tokio::test]
    async fn a_load_dropped_behind_an_exclusive_hold_leaves_no_template_lock_behind() {
        const RRID: &str = "SUSE:Maintenance:77:1";
        let sess = session(Config::default());
        let exclusive = sess.exclusive_lock().await.expect("exclusive");
        let load = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move {
                sess.run_command(&register_all(), "load_template", &load_argv(RRID))
                    .await
            }
        });
        await_lock_row(&sess, |r| r["rrid"] == RRID && r["state"] == "waiting_gate").await;
        assert!(sess.rrid_locks.lock().unwrap().contains_key(RRID));

        load.abort();
        assert!(load.await.expect_err("aborted").is_cancelled());
        drop(exclusive);

        assert!(sess.rrid_locks.lock().unwrap().is_empty());
    }

    /// The per-RRID lock is forgotten only when nothing else holds it.
    #[test]
    fn a_held_template_lock_is_not_forgotten() {
        let sess = session(Config::default());
        let held = sess.lock_for(RRID_B);

        sess.forget_idle_lock(RRID_B);
        let kept = sess.rrid_locks.lock().unwrap().get(RRID_B).map(Arc::clone);
        assert!(kept.is_some_and(|lock| Arc::ptr_eq(&lock, &held)));

        drop(held);
        sess.forget_idle_lock(RRID_B);
        assert!(!sess.rrid_locks.lock().unwrap().contains_key(RRID_B));
    }

    /// A load dropped while a second load waits on its template's lock leaves
    /// that lock in place, so a third load queues behind the second.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_load_dropped_with_a_second_waiting_keeps_the_third_behind_it() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let (server, _dir, config) = slow_teregen(RRID_B, Duration::from_secs(30)).await;
        let sess = session(config);
        let first = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move {
                sess.run_command(&register_all(), "load_template", &load_argv(RRID_B))
                    .await
            }
        });
        await_request(&server).await;
        let second = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move {
                sess.command_lock(&register_all(), "load_template", &load_argv(RRID_B))
                    .await
            }
        });
        let waiting =
            |r: &serde_json::Value| r["rrid"] == RRID_B && r["state"] == "waiting_template";
        await_lock_row(&sess, waiting).await;

        first.abort();
        assert!(first.await.expect_err("aborted").is_cancelled());
        let second = second.await.expect("joins").expect("not refused");
        let third = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move {
                sess.command_lock(&register_all(), "load_template", &load_argv(RRID_B))
                    .await
                    .map(|_| ())
            }
        });
        await_lock_row(&sess, waiting).await;
        assert!(!third.is_finished());
        drop(second);

        third.await.expect("joins").expect("not refused");
    }

    /// While a load waits for TeReGen it holds no other template's entry, so
    /// calls on the templates already loaded are not refused as busy.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_load_waiting_for_teregen_holds_no_sibling_entry() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        use wiremock::matchers::{method, path};
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(method("GET"))
            .and(path(format!("/reports/{RRID_B}")))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_string(served_document(RRID_B))
                    .insert_header("etag", "\"fixture\"")
                    .set_delay(Duration::from_millis(500)),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(method("GET"))
            .and(path("/schema"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_string(mtui_types::report_document::SCHEMA_JSON),
            )
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().expect("template dir");
        let mut config = test_config();
        config.teregen_api_v2 = server.uri();
        config.template_dir = dir.path().to_path_buf();
        let sess = session(config);
        seed_one_template(&sess, RRID_A).await;
        let a_entry = sess
            .session()
            .lock()
            .await
            .templates
            .handle(RRID_A)
            .expect("A");

        let load = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move {
                sess.run_command(&register_all(), "load_template", &load_argv(RRID_B))
                    .await
            }
        });
        for _ in 0..400 {
            if !server
                .received_requests()
                .await
                .unwrap_or_default()
                .is_empty()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(!load.is_finished(), "the load still waits for TeReGen");
        assert!(a_entry.try_lock().is_ok(), "the load holds A's entry");
        load.await.expect("joins").expect("loads");
    }
    // ---- server shutdown ---------------------------------------------------- //

    const SHUTDOWN_BUDGET: Duration = Duration::from_secs(8);

    /// A pool-claim line owned by `rrid`, as the claim fixtures above write it.
    fn claim_line(rrid: &str) -> String {
        format!(
            "1700000000:{}:1:mtui pool {rrid} [{rrid}]",
            Config::default().session_user
        )
    }

    /// As [`load_with_hosts`], with each host claimed from the pool for `rrid`.
    async fn load_claimed(sess: &McpSession, rrid: &str, mocks: &[(&str, MockConnection)]) {
        use mtui_hosts::{HostsGroup, Target};
        use mtui_testreport::{ObsReport, TestReport};
        use mtui_types::RequestReviewID;
        use mtui_types::enums::TargetState;

        let mut guard = sess.session().lock().await;
        let mut report = ObsReport::new(guard.config.clone());
        let targets = mocks
            .iter()
            .map(|(name, mock)| {
                let mut target =
                    Target::with_connection(*name, TargetState::Enabled, Box::new(mock.clone()));
                target.set_rrid(rrid);
                report.base_mut().pool_claims.insert((*name).to_owned());
                target
            })
            .collect();
        report.base_mut().rrid = Some(RequestReviewID::parse(rrid).unwrap());
        report.base_mut().targets = HostsGroup::new(targets, false);
        guard.templates.add(Box::new(report));
        guard.templates.set_active(rrid);
    }

    /// The report's one line starting with `prefix`.
    fn report_line<'a>(report: &'a ShutdownReport, prefix: &str) -> &'a str {
        let mut hits = report.lines().iter().filter(|l| l.starts_with(prefix));
        let line = hits
            .next()
            .unwrap_or_else(|| panic!("no {prefix:?} line in {:?}", report.lines()));
        assert!(
            hits.next().is_none(),
            "one {prefix:?} line: {:?}",
            report.lines()
        );
        line
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_stops_a_blocked_background_job_and_releases_its_lock_and_claims() {
        use mtui_hosts::POOL_LOCK_PATH;
        let mock = |name| {
            MockConnection::new(name)
                .with_run_delay(Duration::from_secs(600))
                .with_file(POOL_LOCK_PATH, claim_line(LOCK_RRID_A))
        };
        let (alpha, beta) = (mock("host-alpha"), mock("host-beta"));
        let sess = session(Config::default());
        load_claimed(
            &sess,
            LOCK_RRID_A,
            &[("host-alpha", alpha.clone()), ("host-beta", beta.clone())],
        )
        .await;
        let ids = sess
            .start_jobs(Arc::new(register_all()), "run", vec!["true".to_owned()])
            .await
            .expect("start_jobs succeeds");
        let run_1 = crate::instance_ids::job_id("run", 1, &sess.instance);
        assert_eq!(ids, [run_1.as_str()]);
        await_locked(&alpha, "host-alpha").await;
        await_locked(&beta, "host-beta").await;

        let began = tokio::time::Instant::now();
        let report = sess.shutdown(SHUTDOWN_BUDGET).await;

        assert!(began.elapsed() < SHUTDOWN_BUDGET, "{:?}", began.elapsed());
        assert!(report.complete(), "{:?}", report.lines());
        for mock in [&alpha, &beta] {
            assert!(!still_locked(mock), "the operation lock is released");
            assert!(
                mock.file_contents(POOL_LOCK_PATH).is_none(),
                "the pool claim is released"
            );
            assert!(mock.is_closed(), "the host is disconnected");
        }
        let job = sess.job_status_wait(&run_1, Duration::ZERO).await.unwrap();
        assert_eq!(job.state, JobState::Cancelled);
        assert_eq!(
            report_line(&report, "shutdown: interrupted job"),
            format!(
                "shutdown: interrupted job {run_1} (run) on SUSE:Maintenance:1:1; hosts: \
                 host-alpha, host-beta; aborted mid-operation, its command may still be running \
                 on the hosts"
            )
        );
    }

    /// As for `run`, for a command that moves its hosts out of the report.
    #[tokio::test(start_paused = true)]
    async fn shutdown_releases_the_locks_and_claims_of_a_splitting_command() {
        use mtui_hosts::POOL_LOCK_PATH;
        let mock = |name| {
            MockConnection::new(name)
                .with_run_delay(Duration::from_secs(600))
                .with_file(POOL_LOCK_PATH, claim_line(LOCK_RRID_A))
        };
        let (alpha, beta) = (mock("host-alpha"), mock("host-beta"));
        let sess = session(Config::default());
        load_claimed(
            &sess,
            LOCK_RRID_A,
            &[("host-alpha", alpha.clone()), ("host-beta", beta.clone())],
        )
        .await;
        set_products(&sess, LOCK_RRID_A).await;
        sess.start_jobs(
            Arc::new(register_all()),
            "uninstall",
            ["-t", "host-alpha", "pkg"].map(str::to_owned).to_vec(),
        )
        .await
        .expect("start_jobs succeeds");
        await_locked(&alpha, "host-alpha").await;

        let report = sess.shutdown(SHUTDOWN_BUDGET).await;

        assert!(report.complete(), "{:?}", report.lines());
        assert!(!still_locked(&alpha), "the operation lock is released");
        for mock in [&alpha, &beta] {
            assert!(
                mock.file_contents(POOL_LOCK_PATH).is_none(),
                "the pool claim is released"
            );
            assert!(mock.is_closed(), "the host is disconnected");
        }
        let hosts = report_line(&report, "shutdown: interrupted job");
        assert!(hosts.contains("hosts: host-alpha, host-beta;"), "{hosts}");
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_stops_jobs_concurrently() {
        let sess = session(Config::default());
        let rrids = [
            "SUSE:Maintenance:1:1",
            "SUSE:Maintenance:2:1",
            "SUSE:Maintenance:3:1",
        ];
        let mut mocks = Vec::new();
        for (n, rrid) in rrids.iter().enumerate() {
            let name = format!("host-{n}");
            let mock = MockConnection::new(&name).with_run_delay(Duration::from_secs(600));
            load_with_hosts(&sess, rrid, &[(&name, mock.clone())]).await;
            mocks.push(mock);
        }
        let registry = Arc::new(register_all());
        for rrid in rrids {
            sess.start_jobs(
                Arc::clone(&registry),
                "run",
                vec!["-T".to_owned(), rrid.to_owned(), "true".to_owned()],
            )
            .await
            .expect("start_jobs succeeds");
        }
        for mock in &mocks {
            await_locked(mock, "a host").await;
        }

        let began = tokio::time::Instant::now();
        let report = sess.shutdown(SHUTDOWN_BUDGET).await;

        assert!(
            began.elapsed() < 2 * CANCEL_GRACE,
            "three graces run at once, took {:?}",
            began.elapsed()
        );
        let interrupted = report
            .lines()
            .iter()
            .filter(|l| l.starts_with("shutdown: interrupted job"))
            .count();
        assert_eq!(interrupted, 3, "{:?}", report.lines());
        assert!(mocks.iter().all(|m| !still_locked(m) && m.is_closed()));
    }

    #[tokio::test(start_paused = true)]
    async fn a_small_budget_shortens_the_job_grace_to_a_quarter() {
        let alpha = MockConnection::new("host-alpha").with_run_delay(Duration::from_secs(600));
        let sess = session(Config::default());
        load_with_hosts(&sess, LOCK_RRID_A, &[("host-alpha", alpha.clone())]).await;
        sess.start_jobs(Arc::new(register_all()), "run", vec!["true".to_owned()])
            .await
            .expect("start_jobs succeeds");
        await_locked(&alpha, "host-alpha").await;

        let budget = Duration::from_secs(2);
        let began = tokio::time::Instant::now();
        let report = sess.shutdown(budget).await;

        let elapsed = began.elapsed();
        assert!(
            elapsed >= budget / 4 && elapsed < CANCEL_GRACE,
            "aborted after a quarter of the budget, not the full grace: {elapsed:?}"
        );
        assert!(report.complete(), "{:?}", report.lines());
        assert!(!still_locked(&alpha) && alpha.is_closed());
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_unit_lock_shrinks_the_pool_claim_release_to_fit_the_deadline() {
        use mtui_hosts::POOL_LOCK_PATH;
        let alpha = MockConnection::new("host-alpha")
            .with_file(POOL_LOCK_PATH, claim_line(LOCK_RRID_A))
            .with_blocking_sftp_remove(Arc::new(tokio::sync::Notify::new()));
        let sess = session(Config::default());
        load_claimed(&sess, LOCK_RRID_A, &[("host-alpha", alpha.clone())]).await;
        let entry = sess
            .session()
            .lock()
            .await
            .templates
            .handle(LOCK_RRID_A)
            .unwrap();
        let held = entry.lock_owned().await;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(6)).await;
            drop(held);
        });

        let began = tokio::time::Instant::now();
        let report = sess.shutdown(SHUTDOWN_BUDGET).await;

        assert!(
            began.elapsed() <= SHUTDOWN_BUDGET,
            "the release ran past the deadline: {:?}",
            began.elapsed()
        );
        assert!(!report.complete(), "fixture: the release hangs");
    }

    #[tokio::test(start_paused = true)]
    async fn a_cooperative_job_is_interrupted_without_an_abort() {
        let alpha = MockConnection::new("host-alpha");
        let sess = session(Config::default());
        load_with_hosts(&sess, LOCK_RRID_A, &[("host-alpha", alpha.clone())]).await;
        let registry = registry_with_probe(LockAndPark::new(Park::Seam));
        let ids = sess
            .start_jobs(registry, "lock_and_park_probe", Vec::new())
            .await
            .expect("start_jobs succeeds");
        await_locked(&alpha, "host-alpha").await;

        let report = sess.shutdown(SHUTDOWN_BUDGET).await;

        assert_eq!(
            report_line(&report, "shutdown: interrupted job"),
            format!(
                "shutdown: interrupted job {} (lock_and_park_probe) on {LOCK_RRID_A}; hosts: \
                 host-alpha; stopped at a checkpoint",
                ids[0]
            )
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_job_minted_after_shutdown_began_is_refused() {
        // Uncapped, so the refusal cannot come from the active-job cap.
        let mut config = Config::default();
        config.mcp_max_active_jobs = 0;
        let sess = session(config);
        sess.shutdown(SHUTDOWN_BUDGET).await;

        let err = sess
            .start_jobs(Arc::new(register_all()), "whoami", Vec::new())
            .await
            .expect_err("no job starts once the shutdown began");
        assert_eq!(err.stderr, "server shutting down");
        assert!(sess.job_list().is_empty(), "{:?}", sess.job_list());
    }

    #[tokio::test(start_paused = true)]
    async fn a_dispatch_after_shutdown_began_is_refused_and_takes_no_lock() {
        let sess = session(Config::default());
        sess.shutdown(SHUTDOWN_BUDGET).await;
        let alpha = MockConnection::new("host-alpha");
        load_with_hosts(&sess, LOCK_RRID_A, &[("host-alpha", alpha.clone())]).await;

        let err = sess
            .run_command(&register_all(), "run", &["true".to_owned()])
            .await
            .expect_err("no dispatch once the shutdown began");

        assert_eq!(err.stderr, "server shutting down");
        assert!(alpha.sftp_ops().is_empty(), "{:?}", alpha.sftp_ops());
        assert_eq!(sess.lock_view(), serde_json::json!([]));
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_names_leftovers_and_uncommitted_edits() {
        let seed = |sess: Arc<McpSession>| async move {
            load_with_hosts(&sess, LOCK_RRID_A, &[("h1", MockConnection::new("h1"))]).await;
            let guard = sess.session().lock().await;
            let entry = guard.templates.handle(LOCK_RRID_A).unwrap();
            let mut report = entry.lock().await;
            report.base_mut().document_dirty = true;
            report
                .base_mut()
                .targets
                .targets_mut()
                .for_each(|t| t.note_installed(&["pkg-a".to_owned()]));
        };
        let leftover = "h1: `install` ran for pkg-a and no later `uninstall` removed it (it may \
                        have been installed before)";

        let sess = session(Config::default());
        seed(Arc::clone(&sess)).await;
        let report = sess.shutdown(SHUTDOWN_BUDGET).await;
        assert_eq!(
            report.lines(),
            [
                format!(
                    "shutdown: uncommitted document edits for {LOCK_RRID_A} were never saved to disk and are lost"
                ),
                format!("shutdown: {leftover}"),
            ]
        );

        // Every other close names them too, under its own prefix.
        let sess = session(Config::default());
        seed(Arc::clone(&sess)).await;
        let (_, logs) = crate::test_log::capture_logs(sess.close()).await;
        let named: Vec<&str> = logs.lines().filter(|l| l.starts_with("close: ")).collect();
        assert_eq!(
            named,
            [
                format!(
                    "close: uncommitted document edits for {LOCK_RRID_A} were never saved to disk and are lost"
                ),
                format!("close: {leftover}"),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_and_close_complete_with_an_update_left_applied() {
        let seed = |sess: Arc<McpSession>, probe: MockConnection| async move {
            load_with_hosts(&sess, LOCK_RRID_A, &[("h1", probe)]).await;
            let guard = sess.session().lock().await;
            let entry = guard.templates.handle(LOCK_RRID_A).unwrap();
            let mut report = entry.lock().await;
            report.base_mut().targets.targets_mut().for_each(|t| {
                t.note_update_applied(
                    Some(LOCK_RRID_A),
                    &["pkg-a".to_owned()],
                    mtui_hosts::Applied::Confirmed,
                );
            });
        };
        let leftover = format!("{LOCK_RRID_A} applied (pkg-a) and not rolled back");

        let probe = MockConnection::new("h1");
        let sess = session(Config::default());
        seed(Arc::clone(&sess), probe.clone()).await;
        let report = sess.shutdown(SHUTDOWN_BUDGET).await;
        assert_eq!(report.lines(), [format!("shutdown: h1: {leftover}")]);
        assert!(probe.is_closed(), "shutdown closed the host");

        let probe = MockConnection::new("h1");
        let sess = session(Config::default());
        seed(Arc::clone(&sess), probe.clone()).await;
        let (_, logs) = crate::test_log::capture_logs(sess.close()).await;
        assert!(
            logs.lines().any(|l| l == format!("close: h1: {leftover}")),
            "{logs}"
        );
        assert!(probe.is_closed(), "close closed the host");
    }

    #[tokio::test]
    async fn unload_refuses_then_force_unloads() {
        let sess = session(Config::default());
        load_with_hosts(&sess, LOCK_RRID_A, &[("h1", MockConnection::new("h1"))]).await;
        {
            let guard = sess.session().lock().await;
            let entry = guard.templates.handle(LOCK_RRID_A).unwrap();
            let mut report = entry.lock().await;
            report
                .base_mut()
                .targets
                .targets_mut()
                .for_each(|t| t.note_prepared(&["pkg-a".to_owned()]));
        }

        let err = sess
            .run_command(&register_all(), "unload", &[LOCK_RRID_A.to_owned()])
            .await
            .expect_err("an unsettled prepare refuses the unload");
        assert!(err.stderr.contains("force=true over MCP"), "{}", err.stderr);
        assert!(
            err.stdout.contains("h1: `prepare` ran for pkg-a"),
            "{}",
            err.stdout
        );
        assert!(sess.session().lock().await.templates.contains(LOCK_RRID_A));

        let out = sess
            .run_command(
                &register_all(),
                "unload",
                &[LOCK_RRID_A.to_owned(), "--force".to_owned()],
            )
            .await
            .expect("--force unloads");
        assert!(out.contains(&format!("unloaded {LOCK_RRID_A}")), "{out}");
        assert!(!sess.session().lock().await.templates.contains(LOCK_RRID_A));
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_names_where_saved_uncommitted_edits_were_left() {
        let seed = |sess: Arc<McpSession>, dir: std::path::PathBuf| async move {
            load_with_hosts(&sess, LOCK_RRID_A, &[("h1", MockConnection::new("h1"))]).await;
            let guard = sess.session().lock().await;
            let entry = guard.templates.handle(LOCK_RRID_A).unwrap();
            let mut report = entry.lock().await;
            let base = report.base_mut();
            base.path = Some(dir.join("log"));
            base.document = Some(served_document(LOCK_RRID_A).parse().unwrap());
            base.mark_document_authored(&["verdict"])
                .expect("the edit is saved");
        };
        let line = |prefix: &str, saved: &std::path::Path| {
            format!(
                "{prefix}: uncommitted document edits for {LOCK_RRID_A} left in {} \
                 (load_template --restore-uncommitted restores them)",
                saved.display()
            )
        };

        let dir = tempfile::tempdir().expect("report dir");
        let saved = dir.path().join(mtui_testreport::uncommitted::FILE_NAME);
        let sess = session(Config::default());
        seed(Arc::clone(&sess), dir.path().to_path_buf()).await;
        let report = sess.shutdown(SHUTDOWN_BUDGET).await;
        assert_eq!(report.lines(), [line("shutdown", &saved)]);

        let dir = tempfile::tempdir().expect("report dir");
        let saved = dir.path().join(mtui_testreport::uncommitted::FILE_NAME);
        let sess = session(Config::default());
        seed(Arc::clone(&sess), dir.path().to_path_buf()).await;
        let (_, logs) = crate::test_log::capture_logs(sess.close()).await;
        let named: Vec<&str> = logs.lines().filter(|l| l.starts_with("close: ")).collect();
        assert_eq!(named, [line("close", &saved)]);
    }

    #[tokio::test(start_paused = true)]
    async fn one_hung_template_does_not_cost_another_its_release() {
        let hung = MockConnection::new("hung-host")
            .with_blocking_close(Arc::new(tokio::sync::Notify::new()));
        // Each fits the budget alone, but not after the other or the hung one.
        let slow_b = MockConnection::new("slow-b").with_close_delay(Duration::from_secs(5));
        let slow_c = MockConnection::new("slow-c").with_close_delay(Duration::from_secs(5));
        let sess = session(Config::default());
        load_with_hosts(&sess, LOCK_RRID_A, &[("hung-host", hung.clone())]).await;
        load_with_hosts(&sess, LOCK_RRID_B, &[("slow-b", slow_b.clone())]).await;
        load_with_hosts(&sess, "SUSE:Maintenance:3:1", &[("slow-c", slow_c.clone())]).await;

        let report = sess.shutdown(SHUTDOWN_BUDGET).await;

        assert!(
            slow_b.is_closed() && slow_c.is_closed(),
            "the healthy templates got their release: {:?}",
            report.lines()
        );
        assert!(!report.complete());
        assert_eq!(
            report_line(&report, "shutdown: still disconnecting"),
            "shutdown: still disconnecting from hung-host after 8 seconds"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_still_busy_at_the_deadline_names_its_templates() {
        let alpha = MockConnection::new("host-alpha");
        let sess = session(Config::default());
        load_with_hosts(&sess, LOCK_RRID_A, &[("host-alpha", alpha.clone())]).await;
        drop(sess.scoped_lock(Some(LOCK_RRID_A)).await);
        let busy = sess.session().lock().await;

        let report = sess.shutdown(SHUTDOWN_BUDGET).await;
        drop(busy);

        assert!(!alpha.is_closed(), "nothing was released");
        assert!(!report.complete());
        assert_eq!(
            report.lines(),
            [format!(
                "shutdown: session {} busy after 8s (held by: no tracked call); nothing released \
                 for: {LOCK_RRID_A} (list may be incomplete)",
                sess.id()
            )]
        );
    }

    /// A unit a running call still holds is named with how its locks are
    /// reaped: by lease expiry when this process leases, by stale age when not.
    #[tokio::test(start_paused = true)]
    async fn a_unit_held_past_the_deadline_names_how_its_locks_are_reaped() {
        for (lease_age, reaped) in [
            (
                Some(900),
                "a later session of this user reaps them once their lease expires \
                 ([lock] lease_age, 900s), unleased ones after [lock] pool_stale_age / stale_age",
            ),
            (None, "reaped after [lock] pool_stale_age / stale_age"),
        ] {
            let sess = session(Config::default());
            load_with_hosts(
                &sess,
                LOCK_RRID_A,
                &[("host-alpha", MockConnection::new("host-alpha"))],
            )
            .await;
            let entry = sess
                .session()
                .lock()
                .await
                .templates
                .handle(LOCK_RRID_A)
                .expect("loaded");
            let held = entry.lock().await;

            let teardown = sess
                .teardown(SHUTDOWN_BUDGET, SHUTDOWN_BUDGET, "shutdown", lease_age)
                .await;
            drop(held);

            assert!(!teardown.complete);
            assert_eq!(
                teardown.lines,
                [format!(
                    "shutdown: {LOCK_RRID_A}: still held by a running call after 8s; pool \
                     claims and operation locks not released ({reaped}, or run \
                     `unlock -t <host> -p -f` and `unlock -t <host> -f` for each of its hosts \
                     once it is attached with no update loaded)"
                )]
            );
        }
    }

    /// A load waiting for TeReGen when the shutdown begins is refused on
    /// publish, during the job grace and before the teardown retires the session.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_load_publishing_after_shutdown_began_is_refused() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let (server, _dir, config) = slow_teregen(RRID_B, Duration::from_millis(300)).await;
        let sess = session(config);
        let load = tokio::spawn({
            let sess = Arc::clone(&sess);
            async move {
                sess.run_command(&register_all(), "load_template", &load_argv(RRID_B))
                    .await
            }
        });
        await_request(&server).await;

        sess.begin_shutdown(CANCEL_GRACE);
        let err = load.await.expect("joins").expect_err("the load is refused");

        assert!(
            err.stderr.contains("closed") && err.stderr.contains(RRID_B),
            "{}",
            err.stderr
        );
        assert!(sess.session().lock().await.templates.is_empty());
    }

    /// A background load that gets its document during the shutdown's grace was
    /// stopped by the shutdown: it did not fail.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_background_load_the_shutdown_stopped_ends_interrupted() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let (server, dir, mut config) = slow_teregen(RRID_B, Duration::from_millis(300)).await;
        config.mcp_audit_log = Some(dir.path().join("audit.jsonl"));
        let sess = session(config);
        let job_id = sess
            .start_jobs(Arc::new(register_all()), "load_template", load_argv(RRID_B))
            .await
            .expect("start_jobs succeeds")
            .remove(0);
        await_request(&server).await;

        let report = sess.shutdown(SHUTDOWN_BUDGET).await;

        let err = sess
            .job_result_wait(&job_id, Duration::ZERO)
            .await
            .expect_err("nothing was loaded");
        assert!(
            err.stderr
                .starts_with(&format!("job {job_id} was cancelled: cancelled: ")),
            "{err:?}"
        );
        assert!(
            report_line(&report, "shutdown: interrupted job")
                .ends_with("; stopped at a checkpoint"),
            "{:?}",
            report.lines()
        );
        assert_eq!(
            terminal_verdict(&dir),
            ("cancelled".to_owned(), "interrupted".to_owned())
        );
    }

    /// The same with the template loaded and its reference host not answering:
    /// the close that follows the cancel is the verdict, and it is no failure.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_background_load_the_shutdown_stopped_while_connecting_ends_interrupted() {
        use wiremock::matchers::{method, path_regex};
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        // Accepts the dial and never sends an SSH banner.
        let host = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let mut doc: serde_json::Value =
            serde_json::from_str(&served_document(RRID_B)).expect("json");
        doc["install"]["test_platforms"] = serde_json::json!([{
            "base": {"class": "sles", "major": "15", "minor": "SP5"},
            "archs": ["x86_64"],
        }]);
        let server = wiremock::MockServer::start().await;
        let answers = [
            (format!("^/reports/{RRID_B}$"), doc.to_string()),
            (
                "^/schema$".to_owned(),
                mtui_types::report_document::SCHEMA_JSON.to_owned(),
            ),
            ("^/api/incidents/".to_owned(), "{}".to_owned()),
            (
                "^/api/(incident|update)_settings/".to_owned(),
                "[]".to_owned(),
            ),
        ];
        for (at, body) in answers {
            wiremock::Mock::given(method("GET"))
                .and(path_regex(at))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_string(body))
                .mount(&server)
                .await;
        }
        let dir = tempfile::tempdir().expect("template dir");
        // The platform's one slot, served only by the listener.
        let inventory = dir.path().join("refhosts.yml");
        std::fs::write(
            &inventory,
            format!(
                "default:\n  - name: \"{}\"\n    arch: x86_64\n    product:\n      name: sles\n      \
                 version:\n        major: 15\n        minor: SP5\n",
                host.local_addr().expect("listener address")
            ),
        )
        .expect("inventory written");
        let mut config = test_config();
        config.teregen_api_v2 = server.uri();
        config.qem_dashboard_api = format!("{}/api", server.uri());
        config.openqa_instance = server.uri();
        config.openqa_instance_baremetal = server.uri();
        config.refhosts_resolvers = "path".to_owned();
        config.refhosts_path = inventory;
        config.template_dir = dir.path().to_path_buf();
        config.mcp_audit_log = Some(dir.path().join("audit.jsonl"));
        let sess = session(config);
        let argv = vec!["-a".to_owned(), RRID_B.to_owned()];
        let job_id = sess
            .start_jobs(Arc::new(register_all()), "load_template", argv)
            .await
            .expect("start_jobs succeeds")
            .remove(0);
        let dialled = tokio::task::spawn_blocking(move || {
            host.set_nonblocking(true).expect("nonblocking");
            for _ in 0..2000 {
                if let Ok((conn, _)) = host.accept() {
                    return Some((host, conn));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            None
        })
        .await
        .expect("joins");
        assert!(dialled.is_some(), "the load never dialled its host");

        let report = sess.shutdown(SHUTDOWN_BUDGET).await;

        let err = sess
            .job_result_wait(&job_id, Duration::ZERO)
            .await
            .expect_err("the load was stopped");
        assert!(
            err.stderr.starts_with(&format!(
                "job {job_id} was cancelled: cancelled: the session closed while loading {RRID_B}"
            )),
            "{err:?}"
        );
        assert!(
            report_line(&report, "shutdown: interrupted job")
                .ends_with("; stopped at a checkpoint"),
            "{:?}",
            report.lines()
        );
        assert_eq!(
            terminal_verdict(&dir),
            ("cancelled".to_owned(), "interrupted".to_owned())
        );
    }

    // ---- a panicking dispatch (#998) ---------------------------------------- //

    /// Takes the group's operation lock, waits for a permit when given one,
    /// then panics with [`PANIC_MARKER`].
    struct LockAndPanic {
        name: &'static str,
        gate: Option<Arc<tokio::sync::Semaphore>>,
    }

    #[async_trait::async_trait]
    impl mtui_core::Command for LockAndPanic {
        fn name(&self) -> &'static str {
            self.name
        }
        fn scope(&self) -> mtui_core::Scope {
            mtui_core::Scope::Fanout
        }
        async fn call(
            &self,
            session: &mut Session,
            _args: &clap::ArgMatches,
        ) -> mtui_core::CommandResult {
            session.targets_mut().lock("", None).await;
            if let Some(gate) = &self.gate {
                let _permit = gate.acquire().await.expect("gate not closed");
            }
            panic!("{PANIC_MARKER} under the operation lock");
        }
    }

    /// Panics as a load of `rrid` that published `entry`, or as one that found
    /// the template loaded.
    struct LoadAndPanic {
        rrid: &'static str,
        published: Option<(Arc<dyn LoadPublisher>, ReportEntry)>,
    }

    #[async_trait::async_trait]
    impl mtui_core::Command for LoadAndPanic {
        fn name(&self) -> &'static str {
            "load_and_panic_probe"
        }
        fn scope(&self) -> mtui_core::Scope {
            mtui_core::Scope::Single
        }
        fn reads_resolved_report(&self) -> bool {
            false
        }
        fn requires_canonical_session(&self, _argv: &[String]) -> bool {
            true
        }
        fn repoints_active(&self) -> bool {
            true
        }
        fn loaded_target(&self, _args: &clap::ArgMatches) -> Option<String> {
            Some(self.rrid.to_owned())
        }
        fn reactivates_loaded(&self, _args: &clap::ArgMatches) -> bool {
            true
        }
        async fn call(
            &self,
            _session: &mut Session,
            _args: &clap::ArgMatches,
        ) -> mtui_core::CommandResult {
            if let Some((publisher, entry)) = &self.published {
                let _held = Arc::clone(entry).lock_owned().await;
                let published = publisher.publish(self.rrid.to_owned(), Arc::clone(entry));
                assert!(published.await, "fixture: not published");
                panic!("{PANIC_MARKER} while loading");
            }
            panic!("{PANIC_MARKER} while activating");
        }
    }

    /// The load of B panics while a host of A is locked, as by a running call:
    /// only B is released, and its host is told of once.
    #[tokio::test]
    async fn a_panicked_load_names_its_own_host_and_no_later_abort_does() {
        let alpha = MockConnection::new("alpha");
        let refused = MockConnection::new("refused").with_exclusive_write_error(TARGET_LOCK_PATH);
        let beta = MockConnection::new("beta");
        let sess = session(test_config());
        let targets = vec![locked_host("alpha", alpha.clone()).await];
        let report = report_on(test_config(), LOCK_RRID_A, targets);
        sess.session().lock().await.templates.add(Box::new(report));
        let targets = vec![
            unconfirmed_host("refused", refused).await,
            locked_host("beta", beta.clone()).await,
        ];
        let report = report_on(test_config(), LOCK_RRID_B, targets);
        let entry: ReportEntry = Arc::new(Mutex::new(Box::new(report)));
        let registry = registry_with(LoadAndPanic {
            rrid: LOCK_RRID_B,
            published: Some((sess.load_publisher(), entry)),
        });

        let err = sess
            .run_command(&registry, "load_and_panic_probe", &[])
            .await
            .expect_err("a panicked call fails");

        assert!(
            err.stderr.contains(
                "(unlocked: beta; refused: attached without a confirmed testing lock (why))"
            ),
            "{err:?}"
        );
        assert!(!still_locked(&beta));
        assert!(still_locked(&alpha), "released another call's template");
        let scope = CallScope::Templates(vec![LOCK_RRID_B.to_owned()]);
        let later = sess
            .unlock_after_abort(&scope, &CancellationToken::new(), ABORT_UNLOCK_BUDGET)
            .await;
        assert_eq!(later.clause(), None);
    }

    /// A template loaded before the call is not the call's to release.
    #[tokio::test]
    async fn a_panicked_reactivation_releases_nothing() {
        let alpha = MockConnection::new("alpha");
        let sess = session(test_config());
        let targets = vec![locked_host("alpha", alpha.clone()).await];
        let report = report_on(test_config(), LOCK_RRID_A, targets);
        sess.session().lock().await.templates.add(Box::new(report));
        let registry = registry_with(LoadAndPanic {
            rrid: LOCK_RRID_A,
            published: None,
        });

        let err = sess
            .run_command(&registry, "load_and_panic_probe", &[])
            .await
            .expect_err("a panicked call fails");

        assert!(err.stderr.contains("panicked at"), "{err:?}");
        assert!(!err.stderr.contains("alpha"), "{err:?}");
        assert!(still_locked(&alpha));
    }

    /// The exclusive lockfile creates and removals on `mock`, in order.
    fn lock_ops(mock: &MockConnection) -> Vec<&'static str> {
        mock.sftp_ops()
            .iter()
            .filter_map(|op| match op {
                MockSftpOp::Write {
                    path,
                    exclusive: true,
                } if path == &PathBuf::from(TARGET_LOCK_PATH) => Some("lock"),
                MockSftpOp::Remove(path) if path == &PathBuf::from(TARGET_LOCK_PATH) => {
                    Some("unlock")
                }
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_panicking_forked_dispatch_fails_the_call_without_echoing_the_payload() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let sess = session(test_config());
        let registry = registry_with(Probe::panicking("panic_probe").session_level());

        let err = sess
            .run_command(&registry, "panic_probe", &[])
            .await
            .expect_err("a panicked call fails");

        assert!(
            err.stderr.starts_with(&format!(
                "internal error: `panic_probe` panicked at {}:",
                file!().replace("session.rs", "testkit.rs")
            )),
            "{err:?}"
        );
        assert!(
            err.stderr
                .ends_with("Check the hosts with `list_locks` before retrying"),
            "{err:?}"
        );
        assert!(!err.to_string().contains(PANIC_MARKER), "{err:?}");
        assert_eq!(err.exit_code, 1);
        sess.run_command(&registry, "whoami", &[])
            .await
            .expect("the session still serves calls");
    }

    #[tokio::test]
    async fn a_panicking_exclusive_dispatch_frees_the_session_and_its_template() {
        let sess = session(test_config());
        load_with_hosts(
            &sess,
            LOCK_RRID_A,
            &[("host-alpha", MockConnection::new("host-alpha"))],
        )
        .await;
        load_with_hosts(
            &sess,
            LOCK_RRID_B,
            &[("host-beta", MockConnection::new("host-beta"))],
        )
        .await;
        let registry = registry_with(Probe::panicking("panic_probe"));

        // A fan-out over two templates takes the exclusive path.
        let err = sess
            .run_command(&registry, "panic_probe", &[])
            .await
            .expect_err("a panicked call fails");
        assert!(err.stderr.contains("`panic_probe` panicked"), "{err:?}");

        let argv = ["-T".to_owned(), LOCK_RRID_A.to_owned()];
        let out = sess
            .run_command(&registry, "list_hosts", &argv)
            .await
            .expect("the panicked call left no guard on the template");
        assert!(out.contains("host-alpha"), "{out}");
    }

    /// Installs a display the test can see dropped, then panics, as a dispatch
    /// that dies before restoring the canonical display would.
    struct SwapDisplayAndPanic {
        tracker: Arc<()>,
    }

    /// A sink that keeps its tracker alive for as long as a display holds it.
    struct Tracked(#[allow(dead_code)] Arc<()>);

    impl std::io::Write for Tracked {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl mtui_core::Command for SwapDisplayAndPanic {
        fn name(&self) -> &'static str {
            "swap_display_probe"
        }
        fn scope(&self) -> mtui_core::Scope {
            mtui_core::Scope::Fanout
        }
        async fn call(
            &self,
            session: &mut Session,
            _args: &clap::ArgMatches,
        ) -> mtui_core::CommandResult {
            session.display = CommandPromptDisplay::with_sink(
                Box::new(Tracked(Arc::clone(&self.tracker))),
                ColorMode::Never,
            );
            panic!("{PANIC_MARKER} with the display swapped");
        }
    }

    #[tokio::test]
    async fn a_panicking_exclusive_dispatch_leaves_the_canonical_display_on_the_discard_sink() {
        let sess = session(test_config());
        load_with_hosts(
            &sess,
            LOCK_RRID_A,
            &[("host-alpha", MockConnection::new("host-alpha"))],
        )
        .await;
        load_with_hosts(
            &sess,
            LOCK_RRID_B,
            &[("host-beta", MockConnection::new("host-beta"))],
        )
        .await;
        let tracker = Arc::new(());
        let registry = Arc::new({
            let mut registry = register_all();
            registry.register(Arc::new(SwapDisplayAndPanic {
                tracker: Arc::clone(&tracker),
            }));
            registry
        });

        // The test's and the probe's own handles.
        let held = Arc::strong_count(&tracker);

        // A fan-out over two templates takes the exclusive path.
        let err = sess
            .run_command(&registry, "swap_display_probe", &[])
            .await
            .expect_err("a panicked call fails");
        assert!(
            err.stderr.contains("`swap_display_probe` panicked"),
            "{err:?}"
        );
        // Exclusive too; its own verdict is beside the point.
        let _ = sess
            .run_command(&registry, "set_log_level", &["warning".to_owned()])
            .await;

        assert_eq!(
            Arc::strong_count(&tracker),
            held,
            "the canonical display still holds what the dead call installed"
        );
    }

    #[tokio::test]
    async fn a_panic_under_the_operation_lock_releases_it_and_names_the_host() {
        let alpha = MockConnection::new("host-alpha");
        let sess = session(Config::default());
        load_with_hosts(&sess, LOCK_RRID_A, &[("host-alpha", alpha.clone())]).await;
        let registry = Arc::new({
            let mut registry = register_all();
            registry.register(Arc::new(LockAndPanic {
                name: "lock_and_panic_probe",
                gate: None,
            }));
            registry
        });

        let err = sess
            .run_command(&registry, "lock_and_panic_probe", &[])
            .await
            .expect_err("a panicked call fails");

        assert_eq!(lock_ops(&alpha), ["lock", "unlock"], "{err:?}");
        assert!(!still_locked(&alpha));
        assert!(err.stderr.contains("(unlocked: host-alpha)"), "{err:?}");
        assert!(!err.to_string().contains(PANIC_MARKER), "{err:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_post_panic_release_runs_before_a_queued_successor_locks() {
        let alpha = MockConnection::new("host-alpha");
        let sess = session(Config::default());
        load_with_hosts(&sess, LOCK_RRID_A, &[("host-alpha", alpha.clone())]).await;
        let panic_gate = Arc::new(tokio::sync::Semaphore::new(0));
        let park_gate = Arc::new(tokio::sync::Semaphore::new(0));
        let registry = Arc::new({
            let mut registry = register_all();
            // Read-only by name, so its panic quarantines nothing and the
            // successor runs.
            registry.register(Arc::new(LockAndPanic {
                name: "list_lock_and_panic_probe",
                gate: Some(Arc::clone(&panic_gate)),
            }));
            registry.register(Arc::new(LockAndPark::new(Park::Gate(Arc::clone(
                &park_gate,
            )))));
            registry
        });

        let panicking = tokio::spawn({
            let (sess, registry) = (Arc::clone(&sess), Arc::clone(&registry));
            async move {
                sess.run_command(&registry, "list_lock_and_panic_probe", &[])
                    .await
            }
        });
        await_locked(&alpha, "the panicking call").await;
        let successor = tokio::spawn({
            let (sess, registry) = (Arc::clone(&sess), Arc::clone(&registry));
            async move {
                Caller::tool("lock_and_park_probe")
                    .scope(sess.run_command(&registry, "lock_and_park_probe", &[]))
                    .await
            }
        });
        let queued = |r: &serde_json::Value| {
            r["tool"] == "lock_and_park_probe" && r["state"] == "waiting_template"
        };
        await_lock_row(&sess, queued).await;
        // Holding the session parks the post-panic release in its preamble: the
        // successor must still be queued then, not running ahead of it.
        let parked = sess.session().lock().await;
        panic_gate.add_permits(1);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            sess.lock_view()
                .as_array()
                .is_some_and(|rows| rows.iter().any(queued)),
            "the successor ran before the release: {}",
            sess.lock_view()
        );
        drop(parked);

        let err = panicking
            .await
            .expect("contained")
            .expect_err("a panicked call fails");
        assert!(err.stderr.contains("(unlocked: host-alpha)"), "{err:?}");
        for _ in 0..400 {
            if lock_ops(&alpha).len() == 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(lock_ops(&alpha), ["lock", "unlock", "lock"]);
        assert!(still_locked(&alpha), "the successor's lock survives");

        park_gate.add_permits(1);
        successor
            .await
            .expect("no panic")
            .expect("the successor runs to completion");
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_panicking_job_ends_failed_wakes_waiters_and_frees_its_slot() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let dir = tempfile::tempdir().expect("tempdir");
        let audit = dir.path().join("audit.jsonl");
        let mut config = test_config();
        config.mcp_max_active_jobs = 1;
        config.mcp_audit_log = Some(audit.clone());
        let sess = session(config);
        // Panics before the dispatch, so only the worker's own containment sees it.
        let registry = registry_with(Probe::panicking_before_dispatch("panic_probe"));

        let id = sess
            .start_job(Arc::clone(&registry), "panic_probe", Vec::new())
            .expect("admitted");
        let err = tokio::time::timeout(
            Duration::from_secs(10),
            sess.job_result_wait(&id, Duration::from_secs(60)),
        )
        .await
        .expect("the waiter is woken")
        .expect_err("the job failed");

        assert!(
            err.stderr
                .starts_with("internal error: `panic_probe` panicked at"),
            "{err:?}"
        );
        assert!(!err.to_string().contains(PANIC_MARKER), "{err:?}");
        let view = sess
            .job_status_wait(&id, Duration::ZERO)
            .await
            .expect("known");
        assert_eq!(view.state, JobState::Failed);
        sess.start_job(registry, "whoami", Vec::new())
            .expect("the slot was freed");

        let mut terminal = None;
        for _ in 0..400 {
            terminal = std::fs::read_to_string(&audit)
                .unwrap_or_default()
                .lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("json"))
                .find(|r| r["event"] == "terminal" && r["job_id"] == id.as_str());
            if terminal.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let terminal = terminal.expect("the job's terminal record");
        assert_eq!(terminal["outcome"], "panic", "{terminal}");
        assert_eq!(terminal["job_state"], "failed", "{terminal}");
        assert!(!terminal.to_string().contains(PANIC_MARKER), "{terminal}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_shutdown_skips_the_post_panic_release() {
        let alpha = MockConnection::new("host-alpha");
        let sess = session(Config::default());
        load_with_hosts(&sess, LOCK_RRID_A, &[("host-alpha", alpha.clone())]).await;
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let registry = Arc::new({
            let mut registry = register_all();
            registry.register(Arc::new(LockAndPanic {
                name: "lock_and_panic_probe",
                gate: Some(Arc::clone(&gate)),
            }));
            registry
        });

        let call = tokio::spawn({
            let (sess, registry) = (Arc::clone(&sess), Arc::clone(&registry));
            async move {
                sess.run_command(&registry, "lock_and_panic_probe", &[])
                    .await
            }
        });
        await_locked(&alpha, "the panicking call").await;
        sess.begin_shutdown(Duration::from_secs(1));
        gate.add_permits(1);

        let err = call
            .await
            .expect("contained")
            .expect_err("a panicked call fails");
        assert!(
            err.stderr.contains("`lock_and_panic_probe` panicked"),
            "{err:?}"
        );
        assert!(!err.stderr.contains("unlocked:"), "{err:?}");
        assert_eq!(lock_ops(&alpha), ["lock"], "the teardown releases it");
    }

    /// A non-read-only command that does nothing.
    struct Noop;

    #[async_trait::async_trait]
    impl mtui_core::Command for Noop {
        fn name(&self) -> &'static str {
            "noop_probe"
        }
        fn scope(&self) -> mtui_core::Scope {
            mtui_core::Scope::Fanout
        }
        async fn call(
            &self,
            _session: &mut Session,
            _args: &clap::ArgMatches,
        ) -> mtui_core::CommandResult {
            Ok(())
        }
    }

    /// The real commands plus `probe` and [`Noop`].
    fn quarantine_registry(probe: Probe) -> Arc<Registry> {
        let mut registry = register_all();
        registry.register(Arc::new(probe));
        registry.register(Arc::new(Noop));
        Arc::new(registry)
    }

    /// Runs `panic_probe` with `argv`, which must panic.
    async fn panic_on(sess: &McpSession, registry: &Registry, argv: &[String]) {
        let err = sess
            .run_command(registry, "panic_probe", argv)
            .await
            .expect_err("a panicked call fails");
        assert!(err.stderr.contains("`panic_probe` panicked"), "{err:?}");
    }

    fn on(rrid: &str) -> Vec<String> {
        vec!["-T".to_owned(), rrid.to_owned()]
    }

    #[tokio::test]
    async fn a_panicked_write_quarantines_its_template_until_it_is_reloaded() {
        let sess = session(test_config());
        load_with_hosts(
            &sess,
            LOCK_RRID_A,
            &[("host-alpha", MockConnection::new("host-alpha"))],
        )
        .await;
        let registry = quarantine_registry(Probe::panicking("panic_probe"));
        panic_on(&sess, &registry, &on(LOCK_RRID_A)).await;

        let refused = sess
            .run_command(&registry, "noop_probe", &on(LOCK_RRID_A))
            .await
            .expect_err("a write to the quarantined template is refused");
        assert!(
            refused.stderr.starts_with(&format!(
                "template {LOCK_RRID_A} is quarantined: `panic_probe` panicked on it at {}:",
                file!().replace("session.rs", "testkit.rs")
            )),
            "{refused:?}"
        );
        assert!(!refused.to_string().contains(PANIC_MARKER), "{refused:?}");
        let faults = sess.fault_view();
        assert_eq!(faults[0]["rrid"], LOCK_RRID_A, "{faults}");
        assert_eq!(faults[0]["tool"], "panic_probe", "{faults}");
        assert!(
            faults[0]["location"]
                .as_str()
                .is_some_and(|at| at
                    .starts_with(&format!("{}:", file!().replace("session.rs", "testkit.rs")))),
            "{faults}"
        );
        assert_eq!(faults.as_array().map(Vec::len), Some(1), "{faults}");

        let hosts = sess
            .run_command(&registry, "list_hosts", &on(LOCK_RRID_A))
            .await
            .expect("a read-only tool still runs");
        assert!(hosts.contains("host-alpha"), "{hosts}");
        if let Err(err) = sess
            .run_command(&registry, "unlock", &on(LOCK_RRID_A))
            .await
        {
            assert!(!err.stderr.contains("quarantined"), "{err:?}");
        }

        // A reload registers a new entry, so the fault no longer matches.
        load_with_hosts(
            &sess,
            LOCK_RRID_A,
            &[("host-alpha", MockConnection::new("host-alpha"))],
        )
        .await;
        sess.run_command(&registry, "noop_probe", &on(LOCK_RRID_A))
            .await
            .expect("the reloaded template takes writes");
        assert_eq!(sess.fault_view(), serde_json::json!([]));
    }

    /// A write that counts its dispatches.
    struct CountWrites(Arc<std::sync::atomic::AtomicUsize>);

    #[async_trait::async_trait]
    impl mtui_core::Command for CountWrites {
        fn name(&self) -> &'static str {
            "count_probe"
        }
        fn scope(&self) -> mtui_core::Scope {
            mtui_core::Scope::Fanout
        }
        async fn call(
            &self,
            _session: &mut Session,
            _args: &clap::ArgMatches,
        ) -> mtui_core::CommandResult {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    /// The real commands plus a gated [`LockAndPanic`] write and [`CountWrites`].
    fn gated_panic_registry(
        gate: &Arc<tokio::sync::Semaphore>,
        dispatched: &Arc<std::sync::atomic::AtomicUsize>,
    ) -> Arc<Registry> {
        let mut registry = register_all();
        registry.register(Arc::new(LockAndPanic {
            name: "lock_and_panic_probe",
            gate: Some(Arc::clone(gate)),
        }));
        registry.register(Arc::new(CountWrites(Arc::clone(dispatched))));
        Arc::new(registry)
    }

    #[tokio::test]
    async fn a_write_queued_behind_a_panicking_write_is_refused_undispatched() {
        let alpha = MockConnection::new("host-alpha");
        let sess = session(Config::default());
        load_with_hosts(&sess, LOCK_RRID_A, &[("host-alpha", alpha.clone())]).await;
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let dispatched = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let registry = gated_panic_registry(&gate, &dispatched);

        let panicking = tokio::spawn({
            let (sess, registry) = (Arc::clone(&sess), Arc::clone(&registry));
            async move {
                sess.run_command(&registry, "lock_and_panic_probe", &[])
                    .await
            }
        });
        await_locked(&alpha, "the panicking call").await;
        let successor = tokio::spawn({
            let (sess, registry) = (Arc::clone(&sess), Arc::clone(&registry));
            async move {
                Caller::tool("count_probe")
                    .scope(sess.run_command(&registry, "count_probe", &[]))
                    .await
            }
        });
        await_lock_row(&sess, |r| {
            r["tool"] == "count_probe" && r["state"] == "waiting_template"
        })
        .await;
        gate.add_permits(1);

        panicking
            .await
            .expect("contained")
            .expect_err("a panicked call fails");
        let refused = successor
            .await
            .expect("no panic")
            .expect_err("the queued write is refused");
        assert!(
            refused.stderr.starts_with(&format!(
                "template {LOCK_RRID_A} is quarantined: `lock_and_panic_probe` panicked"
            )),
            "{refused:?}"
        );
        assert_eq!(dispatched.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(lock_ops(&alpha), ["lock", "unlock"]);
    }

    #[tokio::test]
    async fn a_panicked_write_dropped_during_its_release_is_still_quarantined() {
        let alpha = MockConnection::new("host-alpha");
        let sess = session(Config::default());
        load_with_hosts(&sess, LOCK_RRID_A, &[("host-alpha", alpha.clone())]).await;
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let dispatched = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let registry = gated_panic_registry(&gate, &dispatched);

        let panicking = tokio::spawn({
            let (sess, registry) = (Arc::clone(&sess), Arc::clone(&registry));
            async move {
                sess.run_command(&registry, "lock_and_panic_probe", &[])
                    .await
            }
        });
        await_locked(&alpha, "the panicking call").await;
        // Holding the session parks the post-panic release in its preamble.
        let parked = sess.session().lock().await;
        gate.add_permits(1);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(lock_ops(&alpha), ["lock"], "the release is parked");
        panicking.abort();
        assert!(panicking.await.expect_err("aborted").is_cancelled());
        drop(parked);

        let faults = sess.fault_view();
        assert_eq!(faults[0]["rrid"], LOCK_RRID_A, "{faults}");
        assert_eq!(faults[0]["tool"], "lock_and_panic_probe", "{faults}");
        let refused = sess
            .run_command(&registry, "count_probe", &on(LOCK_RRID_A))
            .await
            .expect_err("a write to the quarantined template is refused");
        assert!(refused.stderr.contains("is quarantined"), "{refused:?}");
        assert_eq!(dispatched.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_load_template_reload_lifts_the_quarantine() {
        let _oscrc = mtui_core::test_support::NoOscrc::set();
        let (_server, _dir, config) = slow_teregen(RRID_B, Duration::ZERO).await;
        let sess = session(config);
        let registry = quarantine_registry(Probe::panicking("panic_probe"));
        sess.run_command(&registry, "load_template", &load_argv(RRID_B))
            .await
            .expect("loads");
        panic_on(&sess, &registry, &on(RRID_B)).await;
        sess.run_command(&registry, "noop_probe", &on(RRID_B))
            .await
            .expect_err("quarantined");

        sess.run_command(&registry, "load_template", &load_argv(RRID_B))
            .await
            .expect("a reload still runs");

        sess.run_command(&registry, "noop_probe", &on(RRID_B))
            .await
            .expect("the reloaded template takes writes");
    }

    #[test]
    fn a_spent_fault_matches_no_entry_even_at_its_old_address() {
        let report: Box<dyn mtui_testreport::TestReport + Send + Sync> =
            Box::new(mtui_testreport::ObsReport::new(test_config()));
        let entry: ReportEntry = Arc::new(Mutex::new(report));
        let fault = Fault {
            rrid: LOCK_RRID_A.to_owned(),
            tool: "panic_probe".to_owned(),
            location: None,
            entry: Arc::downgrade(&entry),
        };
        let address = Arc::as_ptr(&entry);
        assert!(fault.matches(address), "fixture: a live fault matches");

        drop(entry);

        assert!(!fault.matches(address));
    }

    #[tokio::test]
    async fn unloading_a_quarantined_template_lifts_its_fault() {
        let sess = session(test_config());
        for rrid in [LOCK_RRID_A, LOCK_RRID_B] {
            load_with_hosts(&sess, rrid, &[]).await;
        }
        let registry = quarantine_registry(Probe::panicking("panic_probe"));
        panic_on(&sess, &registry, &on(LOCK_RRID_A)).await;

        sess.run_command(&registry, "noop_probe", &on(LOCK_RRID_B))
            .await
            .expect("another template is not quarantined");
        sess.run_command(&registry, "unload", &[LOCK_RRID_A.to_owned()])
            .await
            .expect("unload still runs");

        assert_eq!(sess.fault_view(), serde_json::json!([]));
        load_with_hosts(&sess, LOCK_RRID_A, &[]).await;
        sess.run_command(&registry, "noop_probe", &on(LOCK_RRID_A))
            .await
            .expect("a template loaded after the unload takes writes");
    }

    #[tokio::test]
    async fn an_exclusive_panic_quarantines_every_template_it_ran_on() {
        let sess = session(test_config());
        for rrid in [LOCK_RRID_A, LOCK_RRID_B] {
            load_with_hosts(&sess, rrid, &[]).await;
        }
        let registry = quarantine_registry(Probe::panicking("panic_probe"));
        // A fan-out over two templates takes the exclusive path.
        panic_on(&sess, &registry, &[]).await;

        for rrid in [LOCK_RRID_A, LOCK_RRID_B] {
            let refused = sess
                .run_command(&registry, "noop_probe", &on(rrid))
                .await
                .expect_err("quarantined");
            assert!(
                refused
                    .stderr
                    .starts_with(&format!("template {rrid} is quarantined")),
                "{refused:?}"
            );
        }
        let refused = sess
            .run_command(&registry, "noop_probe", &[])
            .await
            .expect_err("an exclusive write on a quarantined template is refused");
        assert!(refused.stderr.contains("is quarantined"), "{refused:?}");
    }

    #[tokio::test]
    async fn a_read_only_or_unscoped_panic_quarantines_nothing() {
        let sess = session(test_config());
        load_with_hosts(&sess, LOCK_RRID_A, &[]).await;
        let mut registry = register_all();
        registry.register(Arc::new(Probe::panicking("list_panic_probe")));
        registry.register(Arc::new(Probe::panicking("panic_probe").session_level()));
        registry.register(Arc::new(Noop));
        let registry = Arc::new(registry);

        for (name, argv) in [
            ("list_panic_probe", on(LOCK_RRID_A)),
            ("panic_probe", vec![]),
        ] {
            let err = sess
                .run_command(&registry, name, &argv)
                .await
                .expect_err("a panicked call fails");
            assert!(err.stderr.contains("panicked"), "{err:?}");
        }

        assert_eq!(sess.fault_view(), serde_json::json!([]));
        sess.run_command(&registry, "noop_probe", &on(LOCK_RRID_A))
            .await
            .expect("nothing was quarantined");
    }

    #[tokio::test]
    async fn a_job_on_a_quarantined_template_fails_with_the_refusal() {
        let sess = session(test_config());
        load_with_hosts(&sess, LOCK_RRID_A, &[]).await;
        let registry = quarantine_registry(Probe::panicking("panic_probe"));
        panic_on(&sess, &registry, &on(LOCK_RRID_A)).await;

        let id = sess
            .start_job(Arc::clone(&registry), "noop_probe", on(LOCK_RRID_A))
            .expect("admitted");
        let err = sess
            .job_result_wait(&id, Duration::from_secs(10))
            .await
            .expect_err("the job is refused");
        assert!(err.stderr.contains("is quarantined"), "{err:?}");
    }

    /// Poisons `mutex` the way a contained panic would: a thread panics
    /// while it holds the guard.
    fn poison<T: Send>(mutex: &StdMutex<T>) {
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let _held = mutex.lock().unwrap();
                    panic!("{PANIC_MARKER} holding the lock");
                })
                .join()
                .expect_err("the thread panicked");
        });
        assert!(mutex.is_poisoned(), "fixture: poisoned");
    }

    #[test]
    fn a_poisoned_template_lock_map_is_still_usable() {
        let sess = session(test_config());
        poison(&sess.rrid_locks);

        let first = sess.lock_for(RRID_A);
        assert!(Arc::ptr_eq(&first, &sess.lock_for(RRID_A)));
        assert!(sess.known_templates().contains(RRID_A));
    }

    #[tokio::test]
    async fn a_poisoned_stranded_list_does_not_fail_the_close() {
        let sess = session(test_config());
        poison(&sess.stranded);

        assert!(
            sess.close().await,
            "nothing to release, so the close completes"
        );
    }

    #[test]
    fn a_poisoned_jobs_table_is_still_usable() {
        let sess = session(test_config());
        let poisoner = Arc::clone(&sess);
        std::thread::spawn(move || {
            let _held = poisoner.jobs.lock().unwrap();
            panic!("{PANIC_MARKER} holding the jobs table");
        })
        .join()
        .expect_err("the thread panicked");
        assert!(sess.jobs.is_poisoned(), "fixture: poisoned");

        assert!(sess.job_list().is_empty());
    }
}

#[cfg(test)]
mod handle_tests {
    use super::*;

    /// The secret after this instance's `mtui_s_<instance>.` prefix.
    fn secret(raw: &str) -> Option<&str> {
        raw.strip_prefix(&format!("mtui_s_{}.", Instance::current().id()))
    }

    #[test]
    fn minted_handles_are_unique_long_and_url_safe() {
        let handles: std::collections::HashSet<String> = (0..1000)
            .map(|_| SessionHandle::mint(Instance::current()).expose().to_owned())
            .collect();
        assert_eq!(handles.len(), 1000, "no collision in 1000 mints");
        for handle in &handles {
            let body = secret(handle).expect("fixed prefix");
            assert_eq!(body.len(), 43, "256 bits as unpadded base64url: {handle}");
            assert!(
                body.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
                "URL-safe charset: {handle}"
            );
        }
    }

    #[test]
    fn debug_and_display_never_carry_the_value() {
        let handle = SessionHandle::mint(Instance::current());
        let raw = handle.expose().to_owned();
        let body = secret(&raw).expect("prefix");
        for rendered in [
            format!("{handle:?}"),
            format!("{handle}"),
            format!("{handle:#?}"),
        ] {
            assert!(!rendered.contains(body), "leaked: {rendered}");
        }
    }

    #[tokio::test]
    async fn a_session_matches_only_its_own_handle() {
        let a = McpSession::new(Config::default());
        let b = McpSession::new(Config::default());
        assert!(a.handle_matches(a.handle().expose()));
        assert!(!a.handle_matches(b.handle().expose()));
        assert!(!a.handle_matches(""));
        assert_eq!(
            a.handle().digest(),
            SessionHandle::digest_of(a.handle().expose())
        );
    }

    #[test]
    fn every_byte_of_the_handle_is_random() {
        let bodies: Vec<Vec<u8>> = (0..1000)
            .map(|_| {
                let handle = SessionHandle::mint(Instance::current());
                let body = secret(handle.expose()).unwrap();
                Base64UrlUnpadded::decode_vec(body).expect("base64url body")
            })
            .collect();
        for position in 0..32 {
            let distinct: std::collections::HashSet<u8> =
                bodies.iter().map(|b| b[position]).collect();
            assert!(
                distinct.len() > 100,
                "byte {position} took {} values across 1000 mints",
                distinct.len()
            );
        }
    }

    #[tokio::test]
    async fn a_handle_differing_in_its_last_character_matches_nothing() {
        let session = McpSession::new(Config::default());
        let mut tampered = session.handle().expose().to_owned();
        let last = tampered.pop().expect("non-empty");
        tampered.push(if last == 'A' { 'B' } else { 'A' });
        assert!(!session.handle_matches(&tampered));
        assert_ne!(
            SessionHandle::digest_of(&tampered),
            session.handle().digest(),
            "the whole value is hashed"
        );
        // And a truncated prefix of it.
        let prefix = &session.handle().expose()[..session.handle().expose().len() - 1];
        assert!(!session.handle_matches(prefix));
    }
}
