//! Remote lock management for target hosts.
//!
//! Two remote locks share one wire format but differ in scope and ownership:
//!
//! * [`TargetLock`] — the *operation* lock at `/var/lock/mtui.lock`, guarding
//!   serialized `zypper` transactions (zypper holds a system-wide lock). Ownership is
//!   **process-based**: the lock is "mine" only when this exact process took it
//!   (by its lease instance, or its PID for an unleased line), so several `mtui`
//!   instances of one user do not collide with themselves.
//! * the *pool claim* — a [`TargetLock`] over [`POOL_LOCK_PATH`]
//!   (`/var/lock/mtui-pool.lock`), marking a reference host as claimed by a template
//!   (RRID) during host arbitration. Ownership is **RRID-based** and ignores the PID,
//!   because a claim outlives the process that took it.
//!
//! ## Wire format (contract)
//!
//! Both locks serialize one line, `timestamp:user:pid[:comment]` (see
//! [`RemoteLock::to_lockfile`]). This is a **cross-process contract**: other tools on
//! the fleet, including older `mtui` releases, parse the same layout, so the bytes
//! must not change. The `comment` keeps embedded colons (3-way split); a pool claim
//! stores `mtui pool <RRID> [<owner>]` there.
//!
//!
//! A lease is the comment's last word, `lease=<instance>` (see
//! [`leased_comment`] and [`super::lease`]): it stays inside the layout, so older
//! parsers read it as comment text. A leased operation lock belongs to its user
//! and instance rather than its PID. Every process judges a leased line by the
//! host's clock against the file's modification time, with or without leasing of
//! its own, and never reaps it while live.
//!
//! A missing file is a free host; a present file that is not such a line (empty,
//! malformed, not UTF-8) is **invalid**, never free: claims refuse it with
//! [`HostError::InvalidLockFile`], a forced unlock removes it, and the stale reap
//! ages it by the file's modification time. Every reap runs under the exclusive
//! mutex file `<lockfile>.reap` and removes the lock in place, only if its bytes
//! and modification time are still the ones it judged.
//!
//! ## Atomicity
//!
//! [`TargetLock::lock`] first attempts an **atomic exclusive create**
//! ([`Connection::sftp_write`] with `exclusive = true`, `O_CREAT | O_EXCL`), closing
//! the read-then-write TOCTOU window: exactly one of two racing processes wins, and
//! the loser reconciles (re-stamp if ours, reap if stale, wait if configured, else
//! refuse).
//!
//! ## Design choices
//!
//! * The wait queue takes an injected [`Clock`], so the polling loop is testable
//!   without real sleeps.
//! * A contended lock surfaces as [`HostError::TargetLocked`] rather than a distinct
//!   error type.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use mtui_config::Config;
use mtui_types::sanitize::{MESSAGE_LIMIT, QUOTE_LIMIT, one_line, quoted, sanitize_line};

use super::lease::{Leasable, LeaseKeeper, LeaseOwner, ReaderTiming, Registration, reader_timing};
use crate::connection::Connection;
use crate::error::{HostError, Result};

/// Characters of a bad pid shown: with each escaped ten wide (`\u{10ffff}`),
/// the reason still fits the cut [`HostError::Sftp`] makes when shown.
const BAD_PID_LIMIT: usize = 24;

/// A source of wall-clock time and async sleeping, injected so the lock wait-queue
/// is testable without real delays. [`SystemClock`] is the default; tests substitute
/// a fake that advances instantly.
#[async_trait::async_trait]
pub trait Clock: Send + Sync {
    /// Current Unix time in seconds.
    fn now_unix(&self) -> u64;
    /// A monotonic instant in seconds (for deadline math). Need not be tied to
    /// `now_unix`; only differences are used.
    fn monotonic(&self) -> f64;
    /// Sleep for `secs` seconds.
    async fn sleep(&self, secs: f64);
}

/// The production [`Clock`]: real system time + `tokio` sleep.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

#[async_trait::async_trait]
impl Clock for SystemClock {
    fn now_unix(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    fn monotonic(&self) -> f64 {
        // Instant has no absolute epoch; use a process-lifetime reference.
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        let start = START.get_or_init(std::time::Instant::now);
        start.elapsed().as_secs_f64()
    }

    async fn sleep(&self, secs: f64) {
        if secs > 0.0 {
            tokio::time::sleep(std::time::Duration::from_secs_f64(secs)).await;
        }
    }
}

/// The parsed state of a remote lock line.
///
/// An empty [`user`](Self::user) means "no lock". Serializes to
/// `timestamp:user:pid[:comment]` via [`to_lockfile`](Self::to_lockfile).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteLock {
    /// The user who took the lock.
    pub user: String,
    /// The Unix timestamp (seconds, as a string) when the lock was taken.
    pub timestamp: String,
    /// The PID of the process that took the lock.
    pub pid: u32,
    /// Optional comment. A non-empty comment marks an *exclusive* lock; a pool claim
    /// stores `mtui pool <RRID> [<owner>]` here.
    pub comment: String,
}

/// A resolved snapshot of a host's lock ownership, produced by
/// [`Target::lock_status`](crate::Target::lock_status) and forwarded by the
/// `Reporter`/[`HostsGroup`](crate::HostsGroup) lock sinks to the display layer. The
/// async lock accessors do their I/O once so the display stays sync and
/// snapshot-testable.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct LockRow {
    /// Whether the host is currently locked/claimed.
    pub is_locked: bool,
    /// Whether the lock belongs to the current owner (renders as "me").
    pub is_mine: bool,
    /// The lock owner (ignored by the display when `is_mine`).
    pub locked_by: String,
    /// Human-readable lock timestamp.
    pub time: String,
    /// The claim's trailing detail line: the free-form comment for an operation
    /// lock, or the owning template's RRID for a pool claim (see
    /// [`Target::lock_status`](crate::Target::lock_status)). Empty when there is
    /// none.
    pub comment: String,
    /// The label of the sibling [`TargetLock`] in this process that holds the
    /// lock, when it is one (see [`OpLockHolders`]). Always `None` for a pool
    /// claim read from the host.
    pub sibling: Option<String>,
    /// The lock file exists but is empty or unparseable. It is not free:
    /// `is_locked` is set too, and no owner fields are filled.
    pub invalid: bool,
    /// The line's lease state, or `None` for an unleased line.
    pub lease: Option<LeaseState>,
    /// Seconds since a leased line was last renewed, by the host's clock, when
    /// known.
    pub lease_age_secs: Option<u64>,
    /// The instance named by the line's lease token.
    pub instance: Option<String>,
    /// Whether this process holds the lease.
    pub this_process: bool,
}

/// Whether a leased line is still being renewed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LeaseState {
    /// Renewed within `[lock] lease_age`.
    Live,
    /// Not renewed for longer than `[lock] lease_age`: its holder is gone, or
    /// cut off from the host.
    Expired,
    /// The host's clock or the file's modification time could not be read;
    /// treated as live.
    Unknown,
}

impl LeaseState {
    /// The wire spelling, shared by the table and JSON.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Expired => "expired",
            Self::Unknown => "unknown",
        }
    }
}

impl std::fmt::Display for LeaseState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A leased line's state as judged, with what the judgement read.
#[derive(Debug, Clone, Copy)]
struct LeaseJudgement {
    state: LeaseState,
    age: Option<u64>,
    mtime: Option<u64>,
}

impl LeaseJudgement {
    const UNKNOWN: Self = Self {
        state: LeaseState::Unknown,
        age: None,
        mtime: None,
    };
}

impl LockRow {
    /// The row for a lock file that exists but is empty or unparseable.
    pub(crate) fn invalid() -> Self {
        Self {
            is_locked: true,
            invalid: true,
            ..Self::default()
        }
    }
}

/// Which of a host's two remote locks an operation addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockKind {
    /// The operation lock, `/var/lock/mtui.lock`.
    Op,
    /// The pool claim, `/var/lock/mtui-pool.lock`.
    Pool,
}

impl LockKind {
    pub(crate) fn from_pool(pool: bool) -> Self {
        if pool { Self::Pool } else { Self::Op }
    }

    /// How the lock is named to the operator.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Op => "operation lock",
            Self::Pool => "pool claim",
        }
    }
}

/// Who holds a contended lock, for reporting it.
///
/// Read off the load the failed acquisition/release already performed, so naming the
/// owner costs no extra round-trip; an empty [`by`](Self::by) means the lock state
/// was never read (unconnected host).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LockOwner {
    /// The user recorded in the lockfile.
    pub by: String,
    /// Human-readable lock timestamp, or `"unknown"`.
    pub since: String,
    /// The label of the sibling [`TargetLock`] in this process that holds the
    /// lock, when it is one: another template or MCP session, not another
    /// process (see [`OpLockHolders`]).
    pub sibling: Option<String>,
    /// Whether the holder's lease was judged expired.
    pub lease_expired: bool,
}

/// How a sibling holder is named to the operator: `label` is the template's
/// RRID, empty for one without a template.
#[must_use]
pub fn sibling_holder_name(label: &str) -> String {
    if label.is_empty() {
        "this mtui process".to_owned()
    } else {
        format!("this mtui process ({label})")
    }
}

/// Which [`TargetLock`] in this process holds each host's operation lock.
///
/// Wire ownership is user + PID, so every `TargetLock` in one process (a second
/// loaded template, a second MCP session) reads another's lock as its own; this
/// shared registry is the only way to tell them apart. Keyed by
/// [`Connection::hostname`], so two names for one host are not recognised as the
/// same. A claim goes away with its `TargetLock`, even when the lockfile stays.
#[derive(Clone, Default)]
pub struct OpLockHolders(Arc<Mutex<HashMap<String, Holder>>>);

struct Holder {
    id: u64,
    label: String,
}

impl OpLockHolders {
    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<String, Holder>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn claim(&self, host: &str, id: u64, label: &str) {
        self.map().insert(
            host.to_owned(),
            Holder {
                id,
                label: label.to_owned(),
            },
        );
    }

    fn release(&self, host: &str, id: u64) {
        let mut map = self.map();
        if map.get(host).is_some_and(|h| h.id == id) {
            map.remove(host);
        }
    }

    /// The label of the holder of `host` other than `id`, if there is one.
    fn sibling(&self, host: &str, id: u64) -> Option<String> {
        self.map()
            .get(host)
            .filter(|h| h.id != id)
            .map(|h| h.label.clone())
    }

    /// Whether both handles share one registry.
    #[must_use]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// Source of [`TargetLock`] identities; only ever compared for equality.
static NEXT_LOCK_ID: AtomicU64 = AtomicU64::new(1);

/// Which driving surface a contended line renders for.
///
/// Owns the paired `list_locks` steer and `--force` scope so a call site cannot
/// transpose them: the REPL's plain steer with its `-t`-scoped caveat, and the
/// MCP abort path's markdown steer with its one-template scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContendedSurface {
    /// REPL (`lock`/`run`/`unlock`): plain `list_locks`, `-t`-scoped caveat.
    Repl,
    /// MCP abort path: markdown `list_locks`, one-template scope.
    Mcp,
}

impl ContendedSurface {
    fn check(self) -> &'static str {
        match self {
            Self::Repl => "check list_locks",
            Self::Mcp => "check with `list_locks`",
        }
    }

    fn scope_note(self) -> &'static str {
        match self {
            Self::Repl => " (unlock --force clears every selected host)",
            Self::Mcp => {
                "; `unlock --force` without `-t` releases every enabled host of its template"
            }
        }
    }
}

/// The user of a lock for display: one clean line cut at [`QUOTE_LIMIT`]
/// characters, or `an unknown owner` when cleaning leaves nothing but white
/// space. Ownership compares the user as read.
#[must_use]
pub fn shown_lock_user(user: &str) -> String {
    match sanitize_line(user).trim() {
        "" => "an unknown owner".to_owned(),
        user => one_line(user, Some(QUOTE_LIMIT)),
    }
}

/// The comment of a lock, or the RRID in a pool claim's, for display: one clean
/// line cut at [`MESSAGE_LIMIT`] characters, empty when cleaning leaves nothing
/// but white space. Ownership compares it as read.
#[must_use]
pub fn shown_lock_comment(comment: &str) -> String {
    one_line(sanitize_line(comment).trim(), Some(MESSAGE_LIMIT))
}

/// Names the owner of a contended operation lock and the next safe step.
///
/// Own/foreign/unknown split and hedges shared by the REPL (`lock`/`run`/`unlock`)
/// and the MCP abort path; `surface` selects the paired steer/scope (see
/// [`ContendedSurface`]).
#[must_use]
pub fn contended_lock_reason(
    owner: &LockOwner,
    session_user: &str,
    surface: ContendedSurface,
) -> String {
    let check = surface.check();
    let scope_note = surface.scope_note();
    let held = lock_holder_phrase(owner, session_user);
    if owner.sibling.is_some() {
        format!("{held}; retry once its operation finishes")
    } else if owner.lease_expired {
        format!(
            "{held}, whose lease expired: its mtui is likely gone or cut off; {check}{scope_note}"
        )
    } else if owner.by.is_empty() {
        format!("{held}, possibly a live mtui; {check}{scope_note}")
    } else if owner.by == session_user {
        format!(
            "{held}, possibly another mtui of yours; {check} and your other sessions{scope_note}"
        )
    } else {
        format!("{held}, possibly a live mtui; {check}{scope_note}")
    }
}

/// `held by …`: who holds a contended operation lock, with no next step.
#[must_use]
pub(crate) fn lock_holder_phrase(owner: &LockOwner, session_user: &str) -> String {
    if let Some(label) = &owner.sibling {
        format!(
            "held by {}, another template or session",
            sibling_holder_name(label)
        )
    } else if owner.by.is_empty() {
        "held by an unknown owner".to_owned()
    } else if owner.by == session_user {
        format!(
            "held by {} (you) since {}",
            shown_lock_user(&owner.by),
            owner.since
        )
    } else {
        format!(
            "held by {} since {}",
            shown_lock_user(&owner.by),
            owner.since
        )
    }
}

impl RemoteLock {
    /// Serializes to a lockfile line: `timestamp:user:pid[:comment]`.
    ///
    /// The comment field is only appended when non-empty.
    #[must_use]
    pub fn to_lockfile(&self) -> String {
        let mut xs = vec![
            self.timestamp.clone(),
            self.user.clone(),
            self.pid.to_string(),
        ];
        if !self.comment.is_empty() {
            xs.push(self.comment.clone());
        }
        xs.join(":")
    }

    /// Parses a lockfile line into a [`RemoteLock`].
    ///
    /// The line is split at most 3 times so a comment keeps any embedded
    /// colons. An empty or whitespace-only line, fewer than three fields, a
    /// non-numeric pid or an empty user is not a lock line.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::Sftp`] with a "weird format" reason when the line
    /// is not a valid lock line.
    pub fn from_lockfile(line: &str) -> Result<Self> {
        let line = line.trim();
        // At most 4 parts, so the comment keeps embedded colons.
        let parts: Vec<&str> = line.splitn(4, ':').collect();
        if parts.len() < 3 {
            return Err(HostError::Sftp {
                host: String::new(),
                reason: "got weird format in lockfile".to_owned(),
            });
        }
        let pid = parts[2].parse::<u32>().map_err(|_| HostError::Sftp {
            host: String::new(),
            reason: format!(
                "got weird format in lockfile: bad pid {}",
                quoted(parts[2], BAD_PID_LIMIT)
            ),
        })?;
        if parts[1].is_empty() {
            return Err(HostError::Sftp {
                host: String::new(),
                reason: "got weird format in lockfile: empty user".to_owned(),
            });
        }
        Ok(Self {
            timestamp: parts[0].to_owned(),
            user: parts[1].to_owned(),
            pid,
            comment: parts.get(3).map_or(String::new(), |c| (*c).to_owned()),
        })
    }

    /// A formatted lock-creation time, or `"unknown"` when the stored timestamp is
    /// missing/malformed. Shared with [`TargetLock::loaded_owner`] so both render
    /// identically.
    #[must_use]
    pub(crate) fn display_time(&self) -> String {
        match self.timestamp.parse::<i64>() {
            Ok(ts) => format_utc(ts),
            Err(_) => "unknown".to_owned(),
        }
    }

    /// Human-readable "locked by `<user>` (`<comment>`)." string, through
    /// [`shown_lock_user`] and [`shown_lock_comment`].
    #[must_use]
    fn describe(&self) -> String {
        let user = shown_lock_user(&self.user);
        let comment = shown_lock_comment(self.comment_text());
        if comment.is_empty() {
            format!("locked by {user}.")
        } else {
            format!("locked by {user} ({comment}).")
        }
    }

    /// The lockfile line for display: the timestamp and user cut at
    /// [`QUOTE_LIMIT`] characters, the comment as [`shown_lock_comment`] with
    /// its lease token kept whole. Never written to a host.
    #[must_use]
    pub fn shown_line(&self) -> String {
        let comment = shown_lock_comment(self.comment_text());
        Self {
            user: shown_lock_user(&self.user),
            timestamp: one_line(&self.timestamp, Some(QUOTE_LIMIT)),
            pid: self.pid,
            comment: match self.lease_instance() {
                Some(instance) => leased_comment(&comment, instance),
                None => comment,
            },
        }
        .to_lockfile()
    }
}

impl std::fmt::Display for RemoteLock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.describe())
    }
}

/// The comment token that marks a leased line: `lease=<instance>`.
const LEASE_KEY: &str = "lease=";

/// The longest instance id a lease token may carry.
const LEASE_ID_MAX: usize = 32;

/// Whether `id` is a valid lease instance: 1–[`LEASE_ID_MAX`] of `[a-z0-9]`.
fn is_lease_id(id: &str) -> bool {
    (1..=LEASE_ID_MAX).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// `comment` as a reader of the lockfile gets it back: each `\n` or `\r\n` a
/// space, the end trimmed.
fn lockfile_comment(comment: &str) -> String {
    comment
        .replace("\r\n", " ")
        .replace('\n', " ")
        .trim_end()
        .to_owned()
}

/// `comment` with the lease token of `instance` appended as its last word.
#[must_use]
pub fn leased_comment(comment: &str, instance: &str) -> String {
    if comment.is_empty() {
        format!("{LEASE_KEY}{instance}")
    } else {
        format!("{comment} {LEASE_KEY}{instance}")
    }
}

impl RemoteLock {
    /// The instance named by the comment's trailing `lease=<instance>` token,
    /// or `None` for an unleased line.
    #[must_use]
    pub fn lease_instance(&self) -> Option<&str> {
        let token = self.comment.rsplit(' ').next()?;
        token.strip_prefix(LEASE_KEY).filter(|id| is_lease_id(id))
    }

    /// The comment without its lease token and the space before it.
    #[must_use]
    pub fn comment_text(&self) -> &str {
        if self.lease_instance().is_none() {
            return &self.comment;
        }
        self.comment.rsplit_once(' ').map_or("", |(text, _)| text)
    }
}

/// How a [`TargetLock`] decides a loaded lock is its own, and which reap
/// settings govern it.
#[derive(Debug, Clone)]
enum Ownership {
    /// The operation lock: PID-based, reaped by the `[lock]` stale settings.
    Pid,
    /// The pool claim: a lock is ours when its comment
    /// (`mtui pool <RRID> [<owner>]`) names this session's RRID, ignoring the
    /// PID so a tester reconnecting from a fresh process is still the owner.
    /// With no session RRID, ownership degrades to user-only. Reaped by the
    /// separate `pool_*` stale settings.
    Pool {
        rrid: String,
        reap_stale: bool,
        stale_age: u64,
    },
}

/// Manages one remote lock for a single target: the operation lock (PID-based
/// ownership) or the pool claim (RRID-based), per its ownership rule, over an
/// injected [`Connection`] and [`Clock`].
pub struct TargetLock<C: Clock = SystemClock> {
    connection: Box<dyn Connection>,
    /// The name `unlock -t` takes for this host: `host[:port]`, where the
    /// connection knows only the host.
    name: String,
    clock: C,
    i_am_user: String,
    i_am_pid: u32,
    lock_reap_stale: bool,
    lock_stale_age: u64,
    lock_wait: u64,
    lock_wait_poll: u64,
    lock: RemoteLock,
    /// Whether the last [`load`](Self::load) found the lockfile present but
    /// empty or unparseable. [`lock`](Self::lock) is then the default, yet the
    /// host is not free.
    invalid: bool,
    /// The comment **this instance** stamped when it took the lock, or `None` when it is
    /// not holding it.
    ///
    /// Deliberately not derived from the remote line: wire ownership is per-process
    /// (user + PID), so two loaded templates sharing a refhost, or two MCP sessions in
    /// one server, cannot tell their holds apart that way. Set by [`lock`](Self::lock),
    /// cleared by [`unlock`](Self::unlock) once the lockfile is provably gone;
    /// [`load`](Self::load) never touches it. Backs
    /// [`HostsGroup::unlock_held`](crate::HostsGroup::unlock_held).
    held: Option<String>,
    /// The comment of a reservation that is not on the host and not held, for the
    /// next [`lock`](Self::lock) without a comment to put back.
    owed: Option<String>,
    /// The line whose file this instance created but could not write, until
    /// what became of that file is known.
    unwritten: Option<String>,
    /// The remote lockfile this instance manages: [`TARGET_LOCK_PATH`] or
    /// [`POOL_LOCK_PATH`].
    path: PathBuf,
    ownership: Ownership,
    /// Where this instance records a hold so siblings in the process can see it.
    holders: OpLockHolders,
    /// This instance's identity in [`holders`](Self::holders).
    id: u64,
    /// How this instance names itself to a sibling that finds it holding the
    /// lock.
    label: String,
    /// The process's lease keeper; without one, lines are written unleased
    /// and every line is judged by its timestamp.
    lease: Option<LeaseKeeper>,
    /// The bytes the last [`load`](Self::load) read, for
    /// [`remove_judged`](Self::remove_judged).
    loaded: Vec<u8>,
    /// The lease state judged since the last [`load`](Self::load).
    judged: Option<LeaseState>,
    /// The lease length and host-clock budget this lock judges leased lines
    /// by: its keeper's, or the defaults with leasing off.
    reader: ReaderTiming,
    /// [`reader`](Self::reader) without a keeper.
    reader_default: ReaderTiming,
}

impl<C: Clock> Drop for TargetLock<C> {
    fn drop(&mut self) {
        self.release();
        self.release_lease();
    }
}

/// Source of the unique part of a reap mutex's token.
static NEXT_REAP: AtomicU64 = AtomicU64::new(1);

/// How long a reap mutex may stand, by the host's clock, before the next
/// reaper takes it for a dead one.
pub const REAP_MUTEX_TTL_SECS: u64 = 300;

/// The reap mutex of the lockfile at `path`: `<path>.reap`.
fn reap_mutex_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".reap");
    PathBuf::from(name)
}

/// How one exclusive-create attempt ended.
enum Create {
    /// The create landed: the lock is ours.
    Won,
    /// The file vanished between the create and the load; create again.
    Freed,
    /// The file exists and is loaded (and settled) for the caller to judge.
    Occupied,
}

/// The default operation-lock path, `/var/lock/mtui.lock` — a cross-process
/// contract (other tools on the fleet parse the same layout).
pub const TARGET_LOCK_PATH: &str = "/var/lock/mtui.lock";

/// The default pool-claim-lock path, `/var/lock/mtui-pool.lock` — a
/// cross-process contract, like [`TARGET_LOCK_PATH`].
pub const POOL_LOCK_PATH: &str = "/var/lock/mtui-pool.lock";

/// How long an invalid lockfile that cannot be proved older is treated as a
/// claimant mid-write (its create and its write are two SFTP operations)
/// before it is reported invalid.
const INVALID_SETTLE_SECS: u64 = 5;

/// Seconds between re-reads while an invalid lockfile settles.
const INVALID_SETTLE_POLL_SECS: f64 = 1.0;

impl TargetLock<SystemClock> {
    /// Builds an operation `TargetLock` over `connection` using config-derived
    /// identity and reap/wait behaviour, with the real [`SystemClock`].
    #[must_use]
    pub fn new(connection: Box<dyn Connection>, config: &Config) -> Self {
        Self::with_clock(connection, config, SystemClock)
    }

    /// Builds the pool-claim lock for a session on `rrid`, with the real
    /// [`SystemClock`].
    #[must_use]
    pub(crate) fn pool(
        connection: Box<dyn Connection>,
        config: &Config,
        rrid: impl Into<String>,
    ) -> Self {
        Self::pool_with_clock(connection, config, rrid, SystemClock)
    }
}

impl<C: Clock> TargetLock<C> {
    /// Builds an operation `TargetLock` with an explicit [`Clock`] (for tests).
    #[must_use]
    fn with_clock(connection: Box<dyn Connection>, config: &Config, clock: C) -> Self {
        Self::build(
            connection,
            config,
            clock,
            PathBuf::from(TARGET_LOCK_PATH),
            Ownership::Pid,
        )
    }

    /// Builds a pool-claim lock with an explicit [`Clock`] (for tests).
    #[must_use]
    fn pool_with_clock(
        connection: Box<dyn Connection>,
        config: &Config,
        rrid: impl Into<String>,
        clock: C,
    ) -> Self {
        Self::build(
            connection,
            config,
            clock,
            PathBuf::from(POOL_LOCK_PATH),
            Ownership::Pool {
                rrid: rrid.into(),
                reap_stale: config.pool_reap_stale,
                stale_age: config.pool_stale_age,
            },
        )
    }

    fn build(
        connection: Box<dyn Connection>,
        config: &Config,
        clock: C,
        path: PathBuf,
        ownership: Ownership,
    ) -> Self {
        let mut lock = Self {
            name: connection.hostname().to_owned(),
            connection,
            clock,
            i_am_user: config.session_user.clone(),
            i_am_pid: std::process::id(),
            lock_reap_stale: config.lock_reap_stale,
            lock_stale_age: config.lock_stale_age,
            lock_wait: config.lock_wait,
            lock_wait_poll: config.lock_wait_poll,
            lock: RemoteLock::default(),
            invalid: false,
            held: None,
            owed: None,
            unwritten: None,
            path,
            ownership,
            holders: OpLockHolders::default(),
            id: NEXT_LOCK_ID.fetch_add(1, Ordering::Relaxed),
            label: String::new(),
            lease: None,
            loaded: Vec::new(),
            judged: None,
            reader: reader_timing(config),
            reader_default: reader_timing(config),
        };
        lock.set_lease(super::lease::current());
        lock
    }

    /// Sets the name `unlock -t` takes for this host.
    pub(crate) fn set_name(&mut self, name: String) {
        self.name = name;
    }

    /// Leases this lock's lines through `keeper`, or writes them unleased
    /// with `None`.
    pub(crate) fn set_lease(&mut self, keeper: Option<LeaseKeeper>) {
        self.release_lease();
        self.reader = keeper
            .as_ref()
            .map_or(self.reader_default, LeaseKeeper::reader_timing);
        self.connection
            .set_command_timeout(self.reader.command_timeout());
        self.lease = keeper;
    }

    fn release_lease(&self) {
        if let Some(keeper) = &self.lease {
            keeper.deregister(self.connection.hostname(), self.id);
        }
    }

    fn kind(&self) -> LockKind {
        match self.ownership {
            Ownership::Pid => LockKind::Op,
            Ownership::Pool { .. } => LockKind::Pool,
        }
    }

    /// Joins the registry shared with this lock's siblings, carrying a live
    /// claim across.
    pub(crate) fn set_holders(&mut self, holders: OpLockHolders) {
        if self.holders.ptr_eq(&holders) {
            return;
        }
        let held = self.held.is_some();
        if held {
            self.release();
        }
        self.holders = holders;
        if held {
            self.claim();
        }
    }

    /// Names this instance to a sibling that finds it holding the lock.
    pub(crate) fn set_label(&mut self, label: impl Into<String>) {
        self.label = label.into();
        if self.held.is_some() {
            self.claim();
        }
    }

    fn claim(&self) {
        self.holders
            .claim(self.connection.hostname(), self.id, &self.label);
    }

    fn release(&self) {
        self.holders.release(self.connection.hostname(), self.id);
    }

    fn mark_held(&mut self, comment: String) {
        self.held = Some(comment);
        self.unwritten = None;
        self.claim();
    }

    /// Drops this instance's in-memory hold record (and registry entry), for a hold the
    /// remote side proved gone or another owner's, so a later `holds()` stops claiming
    /// it.
    pub(crate) fn mark_released(&mut self) {
        self.held = None;
        self.unwritten = None;
        self.release();
        self.release_lease();
    }

    /// [`mark_released`](Self::mark_released), giving up a reservation still to be
    /// put back too.
    pub(crate) fn forget(&mut self) {
        self.owed = None;
        self.mark_released();
    }

    /// The comment of this session's reservation, held or still to be put back.
    pub(crate) fn reservation(&self) -> Option<String> {
        self.held
            .clone()
            .filter(|held| !held.is_empty())
            .or_else(|| self.owed.clone())
    }

    /// The label of the other [`TargetLock`] sharing this registry that holds
    /// the host, if there is one.
    pub(crate) fn sibling_label(&self) -> Option<String> {
        self.holders.sibling(self.connection.hostname(), self.id)
    }

    /// [`sibling_label`](Self::sibling_label), only while the loaded lock is
    /// ours on the wire: a registry entry says nothing about a lock another
    /// user or process has since put there.
    fn loaded_sibling(&self) -> Option<String> {
        if self.is_mine().unwrap_or(false) {
            self.sibling_label()
        } else {
            None
        }
    }

    /// Whether another [`TargetLock`] sharing this registry holds the host.
    fn sibling_holds(&self) -> bool {
        self.sibling_label().is_some()
    }

    /// Whether the loaded lock is this instance's to re-stamp or release: ours
    /// on the wire ([`is_mine`](Self::is_mine)) and not a sibling's hold.
    ///
    /// # Errors
    /// As [`is_mine`](Self::is_mine).
    pub(crate) fn owned_here(&self) -> Result<bool> {
        Ok(self.is_mine()? && !self.sibling_holds())
    }

    /// Whether the loaded lock, once known to be held, is another owner's: a
    /// valid lockfile this instance does not own (see
    /// [`owned_here`](Self::owned_here)).
    pub(crate) fn held_elsewhere(&self) -> bool {
        !self.is_invalid() && !self.owned_here().unwrap_or(false)
    }

    /// The user this lock claims as.
    pub(crate) fn user(&self) -> &str {
        &self.i_am_user
    }

    /// Whether the last [`load`](Self::load) found an invalid lockfile.
    pub(crate) fn is_invalid(&self) -> bool {
        self.invalid
    }

    /// Whether **this** instance is holding the lock and stamped it with no comment.
    ///
    /// *This instance*: PID-based wire ownership cannot separate two host groups in one
    /// process (see [`held`](Self::held)). *No comment*: a non-empty comment marks an
    /// **exclusive** hold ([`RemoteLock::comment`]) — the PI assignment lock re-applied on
    /// every connect and reboot, or an operator's `lock <text>` reservation — whereas the
    /// operation flows stamp an empty one.
    #[must_use]
    pub(crate) fn holds_unmarked(&self) -> bool {
        self.held.as_ref().is_some_and(String::is_empty)
    }

    /// Whether the unmarked lock this instance took is still there as far as it
    /// knows: a last read that failed keeps it, one that found another owner's
    /// line does not.
    pub(crate) fn left_behind(&self) -> bool {
        self.holds_unmarked() && (self.lock.user.is_empty() || !self.held_elsewhere())
    }

    /// Whether **this** instance is holding the lock, marked or not.
    ///
    /// Unlike [`holds_unmarked`](Self::holds_unmarked), a comment-marked (exclusive) hold
    /// counts, so `lock -c "reservation"` stays releasable by a plain `unlock`, while a
    /// sibling `TargetLock` sharing this refhost does not.
    #[must_use]
    pub(crate) fn holds(&self) -> bool {
        self.held.is_some()
    }

    /// Whether a file this instance created but could not write may still be on
    /// the host. Not a hold, but this instance's to release.
    #[must_use]
    pub(crate) fn may_have_left_file(&self) -> bool {
        self.unwritten.is_some()
    }

    /// The comment of a line this instance may have left on the host without
    /// holding it, or `None` when there is none, or none with a comment.
    pub(crate) fn left_comment(&self) -> Option<String> {
        let line = RemoteLock::from_lockfile(self.unwritten.as_ref()?).ok()?;
        Some(line.comment_text().to_owned()).filter(|comment| !comment.is_empty())
    }

    /// Whether the last [`load`](Self::load) read no file: there was none, or the
    /// read failed.
    #[must_use]
    pub(crate) fn read_nothing(&self) -> bool {
        !self.invalid && self.loaded.is_empty()
    }

    /// Takes over the record of a file `earlier` created but could not write.
    pub(crate) fn inherit_unwritten(&mut self, earlier: &mut Self) {
        self.unwritten = earlier.unwritten.take();
    }

    /// The comment this instance stamped when it took the lock, if it holds
    /// one. A reboot wipes `/var/lock` but not this record, so the reboot
    /// lifecycle re-applies exactly this comment.
    #[must_use]
    pub(crate) fn held_comment(&self) -> Option<String> {
        self.held.clone()
    }

    /// The lockfile path this lock manages, set at construction.
    fn filename(&self) -> PathBuf {
        self.path.clone()
    }

    /// The remote hostname (for messages).
    fn hostname(&self) -> String {
        self.connection.hostname().to_owned()
    }

    /// The error for a lockfile that is present but empty or unparseable,
    /// stating how long ago it was last modified.
    ///
    /// # Errors
    /// Propagates an SFTP error from the modification-time read.
    async fn invalid_error(&mut self) -> Result<HostError> {
        let age = match self.invalid_age().await? {
            Some(secs) => format!("last modified {secs}s ago"),
            None => "last modification time unknown".to_owned(),
        };
        let stale_age = match self.kind() {
            LockKind::Op => "stale_age",
            LockKind::Pool => "pool_stale_age",
        };
        let remedy = format!(
            "{age}; if no other mtui is claiming it, {}, or it is reaped once older than \
             `[lock] {stale_age}`",
            self.forced_removal()
        );
        Ok(HostError::InvalidLockFile {
            host: self.hostname(),
            path: self.path.display().to_string(),
            remedy,
        })
    }

    /// How a user removes this lock's file whoever made it. A host refused over
    /// its pool claim is not attached, and `unlock` reaches attached hosts only.
    /// `-t` comes first, so that a cut reply never holds a bare forced command.
    fn forced_removal(&self) -> String {
        let name = &self.name;
        match self.kind() {
            LockKind::Op => format!("`unlock -t {name} --force` removes it"),
            LockKind::Pool => format!(
                "`unlock -t {name} --pool --force` removes it once the host is attached, which \
                 `add_host` does while no update is loaded"
            ),
        }
    }

    /// Loads the lock state from the remote host into [`Self::lock`].
    ///
    /// **Fails closed**: only a genuinely *missing* lockfile
    /// ([`HostError::SftpNotFound`]) resets to unlocked; every other error is
    /// propagated, since reporting "unlocked" for an *unknown* state could claim a host
    /// another owner holds. A present but invalid lockfile sets
    /// [`invalid`](Self::invalid) and leaves the lock default: neither free nor held by a
    /// known owner.
    async fn load(&mut self) -> Result<()> {
        self.lock = RemoteLock::default();
        self.invalid = false;
        self.loaded.clear();
        self.judged = None;
        let path = self.filename();
        match self.connection.sftp_open(&path).await {
            Ok(bytes) => {
                let parsed = std::str::from_utf8(&bytes).ok().and_then(|text| {
                    RemoteLock::from_lockfile(text.lines().next().unwrap_or("")).ok()
                });
                match parsed {
                    Some(lock) => self.lock = lock,
                    None => {
                        tracing::debug!(host = %self.hostname(), path = %path.display(), "invalid lockfile");
                        self.invalid = true;
                    }
                }
                self.loaded = bytes;
                Ok(())
            }
            Err(HostError::SftpNotFound { .. }) => {
                // A truly absent lockfile means "unlocked".
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// Whether the host is currently locked (by anyone).
    ///
    /// # Errors
    /// Propagates an SFTP error from `load`.
    pub async fn is_locked(&mut self) -> Result<bool> {
        self.load().await?;
        Ok(self.invalid || !self.lock.user.is_empty())
    }

    /// [`is_locked`](Self::is_locked) for a caller about to claim: an invalid
    /// lockfile is given the chance to settle first.
    async fn is_locked_settled(&mut self) -> Result<bool> {
        self.load().await?;
        self.settle().await?;
        Ok(self.invalid || !self.lock.user.is_empty())
    }

    /// The time since an invalid lockfile was last modified, or `None` when the
    /// server reports no modification time or one in the future.
    async fn invalid_age(&mut self) -> Result<Option<u64>> {
        match self.connection.sftp_mtime(&self.path).await {
            Ok(Some(mtime)) => Ok(self.clock.now_unix().checked_sub(mtime)),
            Ok(None) | Err(HostError::SftpNotFound { .. }) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Re-reads a just-loaded invalid lockfile that may still be being written (a
    /// claimant creates the file and writes its line in two steps).
    ///
    /// One provably older than [`INVALID_SETTLE_SECS`] is invalid at once; otherwise it
    /// is re-read every [`INVALID_SETTLE_POLL_SECS`] until it parses, vanishes, or the
    /// window is spent. On return [`invalid`](Self::invalid) is true only if still
    /// invalid.
    async fn settle(&mut self) -> Result<()> {
        if !self.invalid {
            return Ok(());
        }
        if self
            .invalid_age()
            .await?
            .is_some_and(|age| age >= INVALID_SETTLE_SECS)
        {
            return Ok(());
        }
        let deadline = self.clock.monotonic() + INVALID_SETTLE_SECS as f64;
        while self.invalid {
            let remaining = deadline - self.clock.monotonic();
            if remaining <= 0.0 {
                break;
            }
            self.clock
                .sleep(INVALID_SETTLE_POLL_SECS.min(remaining))
                .await;
            self.load().await?;
        }
        Ok(())
    }

    /// The age of the current lock in seconds, or `None` when unlocked or the stored
    /// timestamp is missing/malformed (callers leave such a lock alone).
    ///
    /// An invalid lockfile has no timestamp, so its age is the time since the remote
    /// file was last modified (`None` when the server reports none, or one in the
    /// future).
    ///
    /// # Errors
    /// Propagates an SFTP error from [`load`](Self::load) or the mtime read.
    async fn age_seconds(&mut self) -> Result<Option<u64>> {
        self.load().await?;
        if self.invalid {
            return self.invalid_age().await;
        }
        if self.lock.user.is_empty() || self.lock.timestamp.is_empty() {
            return Ok(None);
        }
        match self.lock.timestamp.parse::<u64>() {
            Ok(ts) => Ok(Some(self.clock.now_unix().saturating_sub(ts))),
            Err(_) => Ok(None),
        }
    }

    /// Force-removes the lock when it is abandoned, through
    /// [`remove_judged`](Self::remove_judged).
    ///
    /// A leased line (judged only with a lease keeper) is never reaped while
    /// live or unknown, whatever its timestamp; an expired lease of this user's
    /// is reaped when the kind's reap flag is on, while another user's falls to
    /// the timestamp rule, since a suspended laptop looks dead too. Every other
    /// line is reaped once older than the configured stale age:
    /// `lock_reap_stale` / `lock_stale_age` (default 86400s), or
    /// `pool_reap_stale` / `pool_stale_age` for a pool claim, which a foreign
    /// owner's vanished PID never frees (an orphan from an uncatchable exit would
    /// otherwise block arbitration until a manual `unlock -f -p`). A zero age
    /// disables that rule. It applies to any lock, including exclusive
    /// (commented) and foreign ones, since a sufficiently old lock is almost
    /// always abandoned.
    ///
    /// # Errors
    /// Propagates an SFTP error from the load/remove path.
    pub(crate) async fn reap_if_stale(&mut self) -> Result<bool> {
        let (enabled, stale_age, pool) = match self.ownership {
            Ownership::Pid => (self.lock_reap_stale, self.lock_stale_age, false),
            Ownership::Pool {
                reap_stale,
                stale_age,
                ..
            } => (reap_stale, stale_age, true),
        };
        if !enabled {
            return Ok(false);
        }
        self.load().await?;
        // Set when the host clock is unreadable: the file must also look old.
        let mut unrenewed_since = None;
        let mut judged_snapshot = None;
        if !self.invalid && self.lock.lease_instance().is_some() {
            let judged = self.judge_lease().await?;
            judged_snapshot = Some((self.loaded.clone(), judged.mtime));
            match judged.state {
                LeaseState::Live => return Ok(false),
                // Its keeper only lost the host for a while; the hold is still live here.
                LeaseState::Expired if self.kept_here() => return Ok(false),
                // A guessed lease length must never hasten a reap, so only a keeper's counts.
                LeaseState::Expired if self.lease.is_some() && self.lock.user == self.i_am_user => {
                    tracing::warn!(
                        host = %self.hostname(), line = %self.lock.shown_line(),
                        renewed_secs_ago = judged.age,
                        "removing an expired lease of yours ({})", self.kind().label()
                    );
                    let bytes = self.loaded.clone();
                    return self.remove_judged(&bytes, judged.mtime).await;
                }
                LeaseState::Expired => {}
                LeaseState::Unknown => unrenewed_since = judged.mtime,
            }
        }
        if stale_age == 0 {
            return Ok(false);
        }
        let Some(age) = self.age_seconds().await? else {
            return Ok(false);
        };
        if age <= stale_age {
            return Ok(false);
        }
        if let Some(mtime) = unrenewed_since
            && self.clock.now_unix().saturating_sub(mtime) <= stale_age
        {
            return Ok(false);
        }
        let (bytes, mtime) = match judged_snapshot {
            Some((bytes, _)) if bytes != self.loaded => return Ok(false),
            Some(snapshot) => snapshot,
            None => (self.loaded.clone(), self.file_mtime().await?),
        };
        if self.invalid {
            if pool {
                tracing::warn!(
                    host = %self.hostname(), hours = age / 3600,
                    "removing stale invalid pool lockfile"
                );
            } else {
                tracing::warn!(
                    host = %self.hostname(), hours = age / 3600,
                    "removing stale invalid lockfile"
                );
            }
        } else if pool {
            tracing::warn!(
                host = %self.hostname(), user = %shown_lock_user(&self.lock.user), hours = age / 3600,
                "removing stale pool claim"
            );
        } else {
            tracing::warn!(
                host = %self.hostname(), user = %shown_lock_user(&self.lock.user), hours = age / 3600,
                "removing stale lock"
            );
        }
        self.remove_judged(&bytes, mtime).await
    }

    /// Removes a leased line of this user's whose lease expired, and nothing
    /// else, returning the line removed.
    ///
    /// # Errors
    /// Propagates an SFTP error from the load/remove path.
    pub(crate) async fn reap_expired_mine(&mut self) -> Result<Option<RemoteLock>> {
        if self.lease.is_none() {
            return Ok(None);
        }
        self.load().await?;
        if self.invalid
            || self.lock.user != self.i_am_user
            || self.lock.lease_instance().is_none()
            || self.kept_here()
        {
            return Ok(None);
        }
        let judged = self.judge_lease().await?;
        if judged.state != LeaseState::Expired {
            return Ok(None);
        }
        let line = self.lock.clone();
        let bytes = self.loaded.clone();
        Ok(self
            .remove_judged(&bytes, judged.mtime)
            .await?
            .then_some(line))
    }

    /// Whether the loaded line is leased by this process.
    fn leased_here(&self) -> bool {
        self.lock
            .lease_instance()
            .is_some_and(|i| self.lease.as_ref().is_some_and(|k| k.instance() == i))
    }

    /// Whether the loaded line is leased or renewed by this process: an adopted
    /// pool claim still names the instance that wrote it.
    fn kept_here(&self) -> bool {
        self.leased_here()
            || self
                .lease
                .as_ref()
                .is_some_and(|k| k.renews(self.connection.hostname(), &self.path, &self.lock))
    }

    /// The lockfile's modification time, `None` when unreported or the file
    /// is gone.
    async fn file_mtime(&mut self) -> Result<Option<u64>> {
        match self.connection.sftp_mtime(&self.path).await {
            Ok(mtime) => Ok(mtime),
            Err(HostError::SftpNotFound { .. }) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The host's clock, read with a bounded `date +%s`, or `None` when it does
    /// not answer in time or with a number.
    async fn host_now(&mut self) -> Option<u64> {
        let budget = self.reader.budget;
        match tokio::time::timeout(budget, self.connection.run("date +%s")).await {
            Ok(Ok(log)) if log.exitcode == 0 => log.stdout.trim().parse().ok(),
            _ => None,
        }
    }

    /// Judges the loaded leased line: its age is the host's clock minus the
    /// file's modification time, never the local clock, so neither clock skew
    /// nor a slow link can expire it.
    ///
    /// # Errors
    /// Propagates an SFTP error from the modification-time read.
    async fn judge_lease(&mut self) -> Result<LeaseJudgement> {
        let lease_age = self.reader.lease_age;
        let Some(mtime) = self.file_mtime().await? else {
            return Ok(LeaseJudgement::UNKNOWN);
        };
        let Some(now) = self.host_now().await else {
            return Ok(LeaseJudgement {
                mtime: Some(mtime),
                ..LeaseJudgement::UNKNOWN
            });
        };
        let age = now.saturating_sub(mtime);
        let state = if age > lease_age {
            LeaseState::Expired
        } else {
            LeaseState::Live
        };
        self.judged = Some(state);
        Ok(LeaseJudgement {
            state,
            age: Some(age),
            mtime: Some(mtime),
        })
    }

    /// Removes the lockfile only if it still holds exactly the `bytes` and
    /// `mtime` that were judged.
    ///
    /// Reapers take turns under an exclusive mutex file, `<lockfile>.reap`, and
    /// remove the lock in place, so its path is never free while a reaper works
    /// on it. A mutex held elsewhere is contention, and one older than
    /// [`REAP_MUTEX_TTL_SECS`] by the host's clock is cleared for the next try.
    ///
    /// Returns whether the host is now free of the judged line (an
    /// already-missing file counts).
    ///
    /// # Errors
    /// Propagates an SFTP error from taking the mutex, the re-read or the remove.
    async fn remove_judged(&mut self, bytes: &[u8], mtime: Option<u64>) -> Result<bool> {
        let path = self.filename();
        let mutex = reap_mutex_path(&path);
        let tag = self.lease.as_ref().map_or_else(
            || format!("p{}", self.i_am_pid),
            |k| k.instance().to_owned(),
        );
        let token = format!(
            "reap {} {tag}-{}-{}\n",
            self.i_am_user,
            NEXT_REAP.fetch_add(1, Ordering::Relaxed),
            self.clock.now_unix()
        );
        match self
            .connection
            .sftp_write(&mutex, token.as_bytes(), true)
            .await
        {
            Ok(()) => {}
            Err(HostError::AlreadyExists { .. }) => {
                self.clear_stale_mutex(&mutex).await;
                return Ok(false);
            }
            Err(e) => {
                if matches!(e, HostError::CreatedNotWritten { .. }) {
                    self.release_mutex(&mutex).await;
                }
                return Err(e);
            }
        }
        let reread = async {
            let now_bytes = self.connection.sftp_open(&path).await?;
            let now_mtime = self.connection.sftp_mtime(&path).await?;
            Ok::<_, HostError>((now_bytes, now_mtime))
        }
        .await;
        let (now_bytes, now_mtime) = match reread {
            Ok(read) => read,
            Err(HostError::SftpNotFound { .. }) => {
                self.release_mutex(&mutex).await;
                self.forget_loaded();
                return Ok(true);
            }
            Err(e) => {
                self.release_mutex(&mutex).await;
                return Err(e);
            }
        };
        if now_bytes != bytes || now_mtime != mtime {
            tracing::warn!(
                host = %self.hostname(), path = %path.display(),
                "the lock changed after it was judged; leaving it"
            );
            self.release_mutex(&mutex).await;
            return Ok(false);
        }
        // A reaper stalled past the TTL may have lost the mutex to another.
        if !matches!(self.connection.sftp_open(&mutex).await, Ok(held) if held == token.as_bytes())
        {
            tracing::error!(
                host = %self.hostname(), path = %mutex.display(),
                "lost the reap mutex while judging; removing nothing"
            );
            return Ok(false);
        }
        match self.connection.sftp_remove(&path).await {
            Ok(()) | Err(HostError::SftpNotFound { .. }) => {}
            Err(e) => {
                self.release_mutex(&mutex).await;
                return Err(e);
            }
        }
        self.release_mutex(&mutex).await;
        self.forget_loaded();
        Ok(true)
    }

    /// Removes this reaper's mutex; a failure only warns, since the mutex
    /// clears itself after [`REAP_MUTEX_TTL_SECS`].
    async fn release_mutex(&mut self, mutex: &Path) {
        match self.connection.sftp_remove(mutex).await {
            Ok(()) | Err(HostError::SftpNotFound { .. }) => {}
            Err(e) => tracing::warn!(
                host = %self.hostname(), path = %mutex.display(), error = %e,
                "could not release the reap mutex; it clears after {REAP_MUTEX_TTL_SECS}s"
            ),
        }
    }

    /// Removes a reap mutex left by a reaper that died, once it is older than
    /// [`REAP_MUTEX_TTL_SECS`] by the host's clock; one of unknown age is busy.
    async fn clear_stale_mutex(&mut self, mutex: &Path) {
        let mtime = self.connection.sftp_mtime(mutex).await.ok().flatten();
        let Some(mtime) = mtime else {
            return;
        };
        let Some(now) = self.host_now().await else {
            return;
        };
        if now.saturating_sub(mtime) > REAP_MUTEX_TTL_SECS {
            tracing::warn!(
                host = %self.hostname(), path = %mutex.display(),
                "removing a reap mutex left over {REAP_MUTEX_TTL_SECS}s; the reap retries later"
            );
            let _ = self.connection.sftp_remove(mutex).await;
        }
    }

    /// Resets the loaded state after the judged line was removed.
    fn forget_loaded(&mut self) {
        self.lock = RemoteLock::default();
        self.invalid = false;
        self.mark_released();
    }

    /// Claim the lock without raising when it is busy.
    ///
    /// Returns `true` when the lock is now ours (host free, already ours, or a
    /// stale lock reaped); `false` when it is held by someone else.
    ///
    /// # Errors
    /// Propagates an SFTP error from the underlying calls.
    pub async fn try_claim(&mut self, comment: &str) -> Result<bool> {
        // A file that could not be cleared fails below, with its name and remedy.
        let _ = self.clear_unwritten().await;
        if self.is_locked_settled().await? && !self.owned_here()? && !self.reap_if_stale().await? {
            return if self.invalid {
                Err(self.invalid_error().await?)
            } else {
                Ok(false)
            };
        }
        match self.lock(comment).await {
            Ok(()) => Ok(true),
            Err(HostError::TargetLocked(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Queue for a busy lock up to `lock_wait` seconds, polling every
    /// `lock_wait_poll` seconds. Returns `true` when it became free/ours/reaped
    /// within the budget (the caller may claim it), `false` otherwise. With
    /// `lock_wait <= 0` this is a no-op returning `false` (fail-fast).
    async fn wait_for_lock(&mut self) -> Result<bool> {
        let wait = self.lock_wait;
        if wait == 0 {
            return Ok(false);
        }
        let poll = self.lock_wait_poll.max(1) as f64;
        let deadline = self.clock.monotonic() + wait as f64;
        tracing::warn!(
            host = %self.hostname(), user = %shown_lock_user(&self.lock.user), wait,
            "locked; waiting for it to free"
        );
        loop {
            if self.reap_if_stale().await? {
                return Ok(true);
            }
            let remaining = (deadline - self.clock.monotonic()).max(0.0);
            self.clock.sleep(poll.min(remaining)).await;
            if !self.is_locked().await? || self.owned_here()? {
                return Ok(true);
            }
            if self.clock.monotonic() >= deadline {
                tracing::warn!(
                    host = %self.hostname(), user = %shown_lock_user(&self.lock.user), wait,
                    "still locked after wait; giving up"
                );
                return Ok(false);
            }
        }
    }

    /// The maximum number of atomic-create retries during reconciliation, so a
    /// pathological create/reap/create ping-pong with a competing racer cannot
    /// spin forever. On exhaustion the caller reports the host as locked.
    const RECONCILE_RETRIES: u32 = 8;

    /// Locks the target.
    ///
    /// Attempts an atomic exclusive create first; on collision, reconciles
    /// (re-stamp if ours, reap if stale, wait if configured) or refuses. A pool
    /// claim reconciles by RRID instead: ours is adopted untouched, stale is
    /// reaped, and it never waits.
    ///
    /// **Race-safe**: a foreign lock is never blind-overwritten. The only non-exclusive
    /// (truncating) write is a re-stamp of a lock this process *already owns*. Wire
    /// ownership is PID-based and cannot separate this instance from a sibling
    /// `TargetLock` in the same process that took a comment-marked reservation under our
    /// identity, so the re-stamp also refuses when this instance never took *this* lock
    /// (`held.is_none()`) and the loaded comment is a reservation that differs from the
    /// one being written; a same-comment re-apply (the PI autolock after a reconnect)
    /// still succeeds. When wait/reap frees the host, acquisition is a **retried atomic
    /// exclusive create**, so a racer in the TOCTOU window wins and we reconcile again
    /// rather than stomping their line.
    ///
    /// Without a comment, a reservation on record is kept: left as it is on the
    /// host, or put back with a warning when its file is gone. When that fails, it
    /// is no hold any more, but the next lock without a comment tries again.
    ///
    /// # Errors
    /// Returns [`HostError::TargetLocked`] when the host is held by another
    /// owner and cannot be acquired, when a sibling `TargetLock`'s deliberate
    /// reservation would otherwise be overwritten, or an SFTP error from the
    /// read/write path.
    pub async fn lock(&mut self, comment: &str) -> Result<()> {
        // As in `try_claim`.
        let _ = self.clear_unwritten().await;
        let reserved = self
            .reservation()
            .filter(|_| lockfile_comment(comment).is_empty());
        if reserved.is_some() {
            // Before the I/O, which can be cut off once the hold is dropped.
            self.owed = reserved.clone();
        }
        let taken = self
            .acquire(reserved.as_deref().unwrap_or(comment), reserved.is_some())
            .await;
        if self.holds() {
            self.owed = None;
        }
        if let (Err(HostError::CreatedNotWritten { .. }), Some(comment)) = (&taken, &reserved) {
            let now = if self.may_have_left_file() {
                "whether it is put back could not be read"
            } else {
                "it could not be put back"
            };
            let now = format!("{now}; the next command that locks the host tries again");
            self.warn_reservation_wiped(comment, &now);
        }
        taken?;
        self.sync_lease().await
    }

    fn warn_reservation_wiped(&self, comment: &str, now: &str) {
        tracing::warn!(
            host = %self.hostname(), comment = %shown_lock_comment(comment),
            "the lock file of this session's reservation was gone, as after a reboot or a \
             forced unlock, and others could lock the host meanwhile; {now}"
        );
    }

    /// Registers the held line with the lease keeper when it is leased, and
    /// deregisters it otherwise. On a host whose `touch` cannot renew, a line
    /// this process leased is re-stamped without its token.
    ///
    /// # Errors
    /// Propagates an SFTP error from the unleased re-stamp.
    async fn sync_lease(&mut self) -> Result<()> {
        let Some(keeper) = self.lease.clone() else {
            return Ok(());
        };
        let Some(instance) = self.lock.lease_instance().map(str::to_owned) else {
            self.release_lease();
            return Ok(());
        };
        let owner = match &self.ownership {
            Ownership::Pid => LeaseOwner::Instance(instance.clone()),
            Ownership::Pool { rrid, .. } => LeaseOwner::Rrid(rrid.clone()),
        };
        let reg = Registration {
            path: self.filename(),
            kind: self.kind(),
            user: self.i_am_user.clone(),
            owner,
        };
        let leasable = keeper
            .register(self.connection.as_ref(), self.id, reg)
            .await;
        if leasable != Leasable::No || instance != keeper.instance() {
            return Ok(());
        }
        let unleased = RemoteLock {
            comment: self.lock.comment_text().to_owned(),
            ..self.lock.clone()
        };
        self.connection
            .sftp_write(&self.filename(), unleased.to_lockfile().as_bytes(), false)
            .await?;
        self.lock = unleased;
        Ok(())
    }

    /// [`lock`](Self::lock) short of the lease registration. With `keep`,
    /// `comment` is the reservation on record, to be left as it is on the host.
    async fn acquire(&mut self, comment: &str, keep: bool) -> Result<()> {
        let comment = lockfile_comment(comment);
        // An empty operation-lock request is a serialization lock, but a target
        // that already holds a comment-marked reservation must keep that marker
        // if the remote file disappeared. Recreate the reservation itself rather
        // than replacing it with an unmarked lock.
        let comment = if comment.is_empty() {
            self.held
                .as_ref()
                .filter(|held| !held.is_empty())
                .cloned()
                .unwrap_or(comment)
        } else {
            comment
        };
        let comment = match &self.lease {
            Some(keeper) if !keeper.unleasable(self.connection.hostname()) => {
                leased_comment(&comment, keeper.instance())
            }
            _ => comment,
        };
        let rl = RemoteLock {
            user: self.i_am_user.clone(),
            timestamp: self.clock.now_unix().to_string(),
            pid: self.i_am_pid,
            comment,
        };
        let path = self.filename();
        let line = rl.to_lockfile();
        let mut timeout_reconciled = false;

        for _ in 0..Self::RECONCILE_RETRIES {
            match self
                .create_or_reconcile(&rl, &mut timeout_reconciled)
                .await?
            {
                Create::Won => {
                    if keep {
                        self.warn_reservation_wiped(rl.comment_text(), "it is put back");
                    }
                    return Ok(());
                }
                Create::Freed => continue,
                Create::Occupied => {}
            }
            if matches!(self.ownership, Ownership::Pool { .. }) {
                // A claim already ours is adopted byte-for-byte (no re-stamp or refreshed
                // timestamp); a stale foreign one is reaped and the create retried; a fresh one is
                // refused untouched. Pool acquisition never waits.
                if self.is_mine()? {
                    self.mark_held(self.lock.comment_text().to_owned());
                    return Ok(());
                }
                if self.reap_if_stale().await? {
                    continue;
                }
                return Err(self.contention().await?);
            }
            if self.owned_here()? {
                // PID-based wire ownership cannot tell this instance from a sibling `TargetLock`
                // in the same process that stamped a deliberate reservation under our identity.
                // Refuse the re-stamp when this instance never took *this* lock
                // (`held.is_none()`), the loaded comment is non-empty (an operation lock stamps
                // `""`, so a plain re-lock is never blocked) and it differs from ours (a
                // same-comment re-apply is not a clobber).
                if self.held.is_none()
                    && !self.lock.comment_text().is_empty()
                    && self.lock.comment_text() != rl.comment_text()
                {
                    return Err(HostError::TargetLocked(self.locked_by_msg().await?));
                }
                // An operation re-lock over our own reservation changes nothing.
                if keep && self.lock.comment_text() == rl.comment_text() {
                    self.mark_held(rl.comment_text().to_owned());
                    // Our create landed although its reply timed out.
                    if timeout_reconciled && self.lock == rl {
                        self.warn_reservation_wiped(rl.comment_text(), "it is put back");
                    }
                    return Ok(());
                }
                if timeout_reconciled {
                    // Adopt the line our timed-out create just wrote rather than risking a second
                    // timeout on a redundant re-stamp; the loaded `self.lock` is authoritative.
                    self.mark_held(self.lock.comment_text().to_owned());
                    return Ok(());
                }
                // Legitimate re-stamp of our own lock (possibly a new comment).
                self.connection
                    .sftp_write(&path, line.as_bytes(), false)
                    .await?;
                self.mark_held(rl.comment_text().to_owned());
                self.lock = rl;
                return Ok(());
            }
            // Foreign lock: reap-if-stale / wait may free it, then we retry the
            // atomic create (never a blind overwrite of a foreign line).
            if self.wait_for_lock().await? {
                continue;
            }
            return Err(self.contention().await?);
        }

        // Exhausted retries: treat as contended and fail closed.
        Err(self.contention().await?)
    }

    /// One atomic exclusive create of `rl`, then, when the file already exists, a
    /// fail-closed load of it.
    ///
    /// A create whose reply timed out is reconciled at most once per `lock()` call
    /// (`timeout_reconciled`): it may have landed server-side, so the next load is
    /// trusted as authoritative. A *second* timeout is a real, propagating error.
    ///
    /// # Errors
    /// Propagates an SFTP error from the create or the load.
    async fn create_or_reconcile(
        &mut self,
        rl: &RemoteLock,
        timeout_reconciled: &mut bool,
    ) -> Result<Create> {
        let path = self.filename();
        match self
            .connection
            .sftp_write(&path, rl.to_lockfile().as_bytes(), true)
            .await
        {
            Ok(()) => {
                self.mark_held(rl.comment_text().to_owned());
                self.lock = rl.clone();
                return Ok(Create::Won);
            }
            Err(HostError::AlreadyExists { .. }) => {}
            Err(HostError::SftpTimeout { .. }) if !*timeout_reconciled => {
                *timeout_reconciled = true;
            }
            Err(HostError::CreatedNotWritten { reason, .. }) => {
                return self.recover_unwritten(rl, reason).await;
            }
            Err(e) => return Err(e),
        }
        self.load().await?;
        self.settle().await?;
        Ok(if self.lock.user.is_empty() && !self.invalid {
            Create::Freed
        } else {
            Create::Occupied
        })
    }

    /// After a create of `rl` that made the file but failed to write it for
    /// `reason`: takes the lock when the whole line landed after all, and
    /// removes what is left of it otherwise.
    ///
    /// # Errors
    /// [`HostError::CreatedNotWritten`], saying so when the file may still be
    /// there.
    async fn recover_unwritten(&mut self, rl: &RemoteLock, reason: String) -> Result<Create> {
        let line = rl.to_lockfile();
        // The create won, so the file of any hold on record is gone.
        self.mark_released();
        self.unwritten = Some(line);
        let left = match self.clear_unwritten().await {
            Ok(true) => String::new(),
            Ok(false) if self.holds() => return Ok(Create::Won),
            Ok(false) => return Ok(Create::Occupied),
            Err(e) => {
                let retry = match self.kind() {
                    LockKind::Op => String::new(),
                    LockKind::Pool => format!(
                        "this session's next `add_host` of the host tries again, or, where it is \
                         attached, `unlock -t {} --pool`; ",
                        self.name
                    ),
                };
                format!(
                    "; the file may still be there ({e}): {retry}if no other mtui is claiming \
                     it, {}",
                    self.forced_removal()
                )
            }
        };
        Err(HostError::CreatedNotWritten {
            host: self.hostname(),
            path: self.path.display().to_string(),
            reason,
            left,
        })
    }

    /// [`clear_unwritten`](Self::clear_unwritten) for a caller that keeps the
    /// reservation or claim it finds, which is then leased like one just taken. The
    /// hold stands when that fails.
    ///
    /// # Errors
    /// As [`clear_unwritten`](Self::clear_unwritten).
    pub(crate) async fn settle_unwritten(&mut self) -> Result<bool> {
        if self.unwritten.is_none() {
            return Ok(false);
        }
        let gone = self.clear_unwritten().await?;
        if self
            .held
            .as_ref()
            .is_some_and(|comment| !comment.is_empty())
            && let Err(e) = self.sync_lease().await
        {
            tracing::warn!(
                host = %self.hostname(), error = %e,
                "the {} found is kept, but its lease is not renewed", self.kind().label()
            );
        }
        Ok(gone)
    }

    /// Removes the file of [`unwritten`](Self::unwritten) and returns whether
    /// it is gone; `false` without one on record, or when the file holds
    /// anything that is not ours, or our whole line, which is then held.
    ///
    /// The file can only be another owner's by now when someone removed ours by
    /// force. An invalid one is therefore left the usual time to settle, and
    /// only one that holds nothing but the start of our line is removed. While
    /// the record stands, another owner's claim made after such a removal is hit
    /// too, if its file still reads empty after that time.
    ///
    /// # Errors
    /// Propagates an SFTP error from the load/remove path; the record stays, so
    /// that a later release tries again.
    pub(crate) async fn clear_unwritten(&mut self) -> Result<bool> {
        let Some(line) = self.unwritten.clone() else {
            return Ok(false);
        };
        if self.is_locked_settled().await? {
            let whole = self.loaded == line.as_bytes();
            // A sibling can have re-stamped the landed line with the same bytes.
            if whole && self.owned_here()? {
                self.mark_held(self.lock.comment_text().to_owned());
                return Ok(false);
            }
            if whole || !line.as_bytes().starts_with(&self.loaded) {
                self.unwritten = None;
                return Ok(false);
            }
            match self.connection.sftp_remove(&self.path).await {
                Ok(()) | Err(HostError::SftpNotFound { .. }) => {}
                Err(e) => return Err(e),
            }
        }
        self.forget_loaded();
        Ok(true)
    }

    /// The error for a lock that cannot be taken: [`HostError::InvalidLockFile`]
    /// when the lockfile is invalid, else [`HostError::TargetLocked`] naming the
    /// holder.
    ///
    /// # Errors
    /// Propagates an SFTP error from [`load`](Self::load).
    async fn contention(&mut self) -> Result<HostError> {
        let msg = self.locked_by_msg().await?;
        if self.invalid {
            return self.invalid_error().await;
        }
        if self.lock.lease_instance().is_some() {
            let _ = self.judge_lease().await;
        }
        Ok(HostError::TargetLocked(msg))
    }

    /// A "locked by" message suitable for display.
    ///
    /// # Errors
    /// Propagates an SFTP error from [`load`](Self::load).
    pub(crate) async fn locked_by_msg(&mut self) -> Result<String> {
        self.load().await?;
        if self.invalid {
            return Ok(self.invalid_error().await?.to_string());
        }
        Ok(format!("{} is {}", self.hostname(), self.lock))
    }

    /// Unlocks the target.
    ///
    /// With `force = false` a foreign lock is refused; with `force = true` any
    /// owner's lock is removed. A no-op on an unlocked host.
    ///
    /// **Fails closed on removal**: an already-missing lockfile
    /// ([`HostError::SftpNotFound`]) counts as released, but any other remove failure
    /// propagates and leaves the in-memory lock state intact, so the caller never
    /// believes it released a lock it did not.
    ///
    /// # Errors
    /// Returns [`HostError::TargetLocked`] when the lock is foreign and not
    /// forced, or an SFTP/transport error from the remove path (other than
    /// "already gone").
    pub async fn unlock(&mut self, force: bool) -> Result<()> {
        if !force && self.clear_unwritten().await? {
            return Ok(());
        }
        if !self.is_locked().await? {
            // The lockfile is gone (a reboot cleared `/var/lock`, another owner
            // removed it): whatever this instance took, it no longer holds.
            self.mark_released();
            return Ok(());
        }
        if !self.owned_here()? && !force {
            return Err(self.contention().await?);
        }
        let path = self.filename();
        match self.connection.sftp_remove(&path).await {
            Ok(()) => {}
            Err(HostError::SftpNotFound { .. }) => {
                tracing::debug!(host = %self.hostname(), "lockfile already gone");
            }
            Err(e) => {
                // A permission/transport failure did NOT remove the lock: fail closed, leaving
                // `self.lock` and `held` intact.
                return Err(e);
            }
        }
        self.lock = RemoteLock::default();
        self.invalid = false;
        self.mark_released();
        Ok(())
    }

    /// [`unlock`](Self::unlock) for what this instance has on record. When it holds
    /// nothing, only the line of a reservation still to be put back is removed: `false`
    /// is returned for any other that reads as ours, as another target of the process
    /// writes its line before it is on record.
    ///
    /// # Errors
    /// As [`unlock`](Self::unlock).
    pub(crate) async fn unlock_own(&mut self) -> Result<bool> {
        self.clear_unwritten().await?;
        // `unlock` reads again, and could find such a line only then.
        if !self.is_locked().await? {
            return Ok(true);
        }
        if !self.holds() {
            if self.is_invalid() {
                return Err(self.invalid_error().await?);
            }
            if !self.owned_here()? {
                return Err(self.contention().await?);
            }
            if self.owed.as_deref() != Some(self.lock.comment_text()) {
                return Ok(false);
            }
        }
        self.unlock(false).await?;
        Ok(true)
    }

    /// After a [`lock`](Self::lock) that failed on the wire: whether this
    /// instance holds the lock after all, recording a line it landed so that
    /// [`unlock`](Self::unlock) reaches it. An own line counts when it is the one
    /// on record as [`unwritten`](Self::unwritten) or, after an `unmarked` lock,
    /// when it carries no comment.
    ///
    /// # Errors
    /// [`HostError::InvalidLockFile`] when the file is there without a valid
    /// line, or an SFTP error from the read.
    pub(crate) async fn adopt_landed(&mut self, unmarked: bool) -> Result<bool> {
        if self.holds() {
            return Ok(true);
        }
        if !self.is_locked().await? {
            return Ok(false);
        }
        if self.invalid {
            return Err(self.invalid_error().await?);
        }
        // Any other line can be a sibling's.
        let written = self
            .unwritten
            .as_ref()
            .is_some_and(|line| line.as_bytes() == self.loaded);
        let landed =
            self.owned_here()? && (written || unmarked && self.lock.comment_text().is_empty());
        if landed {
            self.mark_held(self.lock.comment_text().to_owned());
        }
        Ok(landed)
    }

    /// Whether the currently-loaded lock is ours under this lock's
    /// [`Ownership`].
    ///
    /// Operation lock: PID-based — mine only when both the user and the PID
    /// match. Pool claim: RRID-based, ignoring the PID. Call after a method that
    /// loads the lock (e.g. [`is_locked`](Self::is_locked)).
    ///
    /// # Errors
    /// Returns [`HostError::TargetLocked`] with a "not locked" reason when no
    /// lock is loaded.
    pub(crate) fn is_mine(&self) -> Result<bool> {
        if self.invalid {
            return Ok(false);
        }
        if self.lock.user.is_empty() {
            return Err(HostError::TargetLocked("not locked".to_owned()));
        }
        if self.lock.user != self.i_am_user {
            return Ok(false);
        }
        Ok(match &self.ownership {
            Ownership::Pid => self.names_this_process(),
            Ownership::Pool { rrid, .. } => {
                rrid.is_empty() || pool_rrid_of(&self.lock.comment) == *rrid
            }
        })
    }

    /// Whether the loaded line names this process, whoever its user is. A lease
    /// names its process; a bare PID can repeat across containers.
    fn names_this_process(&self) -> bool {
        match self.lock.lease_instance() {
            Some(instance) => self
                .lease
                .as_ref()
                .is_some_and(|k| k.instance() == instance),
            None => self.lock.pid == self.i_am_pid,
        }
    }

    /// [`unlock`](Self::unlock) for a claim that may have been written without
    /// being recorded: with nothing on record, only a line of this process is
    /// removed, as another process claims for the same RRID under the same user.
    ///
    /// # Errors
    /// As [`unlock`](Self::unlock).
    pub(crate) async fn unlock_written(&mut self) -> Result<()> {
        if self.held.is_none() {
            if self.clear_unwritten().await? {
                return Ok(());
            }
            self.load().await?;
            if self.invalid {
                return Err(self.invalid_error().await?);
            }
            if !self.names_this_process() {
                return Ok(());
            }
        }
        self.unlock(false).await
    }

    /// Read-only view of the currently-loaded lock.
    #[cfg(test)]
    fn current(&self) -> &RemoteLock {
        &self.lock
    }

    /// The owner from the most recent [`load`](Self::load), with **no** remote read.
    ///
    /// Never stale, only ever empty: `load` resets the cache first, so an unread lock
    /// yields blank fields. Callers must report a [`HostError::TargetLocked`] only off a
    /// path that loaded (the acquire/release paths do, via
    /// [`locked_by_msg`](Self::locked_by_msg)); [`is_mine`](Self::is_mine)'s "not
    /// locked" error raises without a load, and stays out of these reports because every
    /// caller guards it with [`is_locked`](Self::is_locked). Re-reading per field would
    /// add two SFTP round-trips on the contended path.
    #[must_use]
    pub(crate) fn loaded_owner(&self) -> LockOwner {
        LockOwner {
            by: self.lock.user.clone(),
            since: self.lock.display_time(),
            sibling: self.loaded_sibling(),
            lease_expired: self.judged == Some(LeaseState::Expired),
        }
    }

    /// Resolves the lock's on-disk state and ownership into a [`LockRow`] with a
    /// **single** remote read, for
    /// [`Target::lock_status`](crate::Target::lock_status): `is_mine` is derived from the
    /// freshly-loaded cache, and a pool claim's detail comment is its owning RRID. The
    /// per-field async accessors stay for the wait/claim/unlock callers, which re-read
    /// between retries.
    ///
    /// # Errors
    /// Propagates an SFTP error from [`load`](Self::load).
    pub(crate) async fn snapshot(&mut self) -> Result<LockRow> {
        self.load().await?;
        if self.invalid {
            return Ok(LockRow::invalid());
        }
        if self.lock.user.is_empty() {
            return Ok(LockRow::default());
        }
        let (comment, sibling) = match self.ownership {
            Ownership::Pid => (self.lock.comment_text().to_owned(), self.loaded_sibling()),
            Ownership::Pool { .. } => (pool_rrid_of(&self.lock.comment), None),
        };
        let instance = self.lock.lease_instance().map(str::to_owned);
        let judged = match instance {
            None => None,
            Some(_) => Some(self.judge_lease().await.unwrap_or(LeaseJudgement::UNKNOWN)),
        };
        Ok(LockRow {
            is_locked: true,
            is_mine: self.is_mine().unwrap_or(false),
            locked_by: self.lock.user.clone(),
            time: self.lock.display_time(),
            comment,
            sibling,
            invalid: false,
            lease: judged.map(|j| j.state),
            lease_age_secs: judged.and_then(|j| j.age),
            this_process: self.leased_here(),
            instance,
        })
    }

    /// Sets the pool claim's ownership RRID (the report layer pushes this down
    /// after the claim is built; see [`Target::set_rrid`](crate::Target::set_rrid)).
    /// A no-op on an operation lock.
    pub(crate) fn set_rrid(&mut self, new: impl Into<String>) {
        if let Ownership::Pool { rrid, .. } = &mut self.ownership {
            *rrid = new.into();
        }
    }
}

/// Extracts the RRID from a `mtui pool <RRID> [<owner>]` comment, or `""` when
/// the comment is not a pool comment.
pub(crate) fn pool_rrid_of(comment: &str) -> String {
    let parts: Vec<&str> = comment.split_whitespace().collect();
    if parts.len() >= 3 && parts[0] == "mtui" && parts[1] == "pool" {
        parts[2].to_owned()
    } else {
        String::new()
    }
}

/// Converts a Unix timestamp to `%A, %d.%m.%Y %H:%M UTC`.
///
/// Self-contained civil-date arithmetic (no external date crate). Display-only;
/// the wire contract lives in [`RemoteLock::to_lockfile`], not here.
fn format_utc(ts: i64) -> String {
    const WEEKDAYS: [&str; 7] = [
        "Thursday", // 1970-01-01 was a Thursday (day 0)
        "Friday",
        "Saturday",
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
    ];
    let days = ts.div_euclid(86400);
    let secs_of_day = ts.rem_euclid(86400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let weekday = WEEKDAYS[days.rem_euclid(7) as usize];
    let (y, m, d) = civil_from_days(days);
    format!("{weekday}, {d:02}.{m:02}.{y:04} {hour:02}:{minute:02} UTC")
}

/// Howard Hinnant's `civil_from_days` algorithm: days-since-epoch → (y, m, d).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connection::MockConnection;
    use mtui_types::fixtures::{hostile_inline, hostile_inline_shown};
    use std::path::Path;
    use std::sync::Arc;

    /// Own/foreign/unknown arms stay distinguishable both ways, hedge, and keep
    /// `--force`'s whole-group scope visible instead of "force this one host".
    #[test]
    fn contended_lock_reason_hedges_and_scopes_the_force_remedy() {
        let alice = LockOwner {
            by: "alice".to_owned(),
            since: "Tuesday, 14.11.2023 22:13 UTC".to_owned(),
            ..Default::default()
        };
        let foreign = contended_lock_reason(&alice, "bob", ContendedSurface::Repl);
        let mine = contended_lock_reason(&alice, "alice", ContendedSurface::Repl);
        let unknown = contended_lock_reason(&LockOwner::default(), "bob", ContendedSurface::Repl);

        for line in [&foreign, &mine, &unknown] {
            assert!(line.contains("list_locks"), "{line}");
            assert!(
                line.contains("unlock --force clears every selected host"),
                "{line}"
            );
            assert!(line.contains("possibly"), "hedge missing: {line}");
            assert!(
                !line.contains('`') && !line.contains("every loaded template"),
                "REPL line carries the MCP steer/scope: {line}"
            );
        }
        assert!(
            foreign.contains("held by alice since Tuesday, 14.11.2023 22:13 UTC"),
            "{foreign}"
        );
        assert!(
            foreign.contains("possibly a live mtui")
                && !foreign.contains("(you)")
                && !foreign.contains("mtui of yours"),
            "{foreign}"
        );
        assert!(
            mine.contains("held by alice (you) since Tuesday, 14.11.2023 22:13 UTC")
                && mine.contains("possibly another mtui of yours")
                && mine.contains("check list_locks and your other sessions"),
            "{mine}"
        );
        assert!(!mine.contains("possibly a live mtui"), "{mine}");
        assert!(
            unknown.contains("held by an unknown owner") && !unknown.contains("override"),
            "{unknown}"
        );
    }

    /// The MCP markdown steer renders through the same split, keeping its
    /// one-template scope (#544).
    #[test]
    fn contended_lock_reason_renders_the_markdown_scope() {
        let alice = LockOwner {
            by: "alice".to_owned(),
            since: "Tuesday, 14.11.2023 22:13 UTC".to_owned(),
            ..Default::default()
        };
        let foreign = contended_lock_reason(&alice, "bob", ContendedSurface::Mcp);
        let mine = contended_lock_reason(&alice, "alice", ContendedSurface::Mcp);
        let unknown = contended_lock_reason(&LockOwner::default(), "bob", ContendedSurface::Mcp);

        for line in [&foreign, &mine, &unknown] {
            assert!(line.contains("`list_locks`"), "{line}");
            assert!(
                line.contains(
                    "`unlock --force` without `-t` releases every enabled host of its template"
                ),
                "{line}"
            );
            assert!(
                !line.contains("clears every selected host"),
                "MCP line carries the REPL scope: {line}"
            );
        }
        assert!(
            foreign.contains("held by alice since Tuesday, 14.11.2023 22:13 UTC")
                && !foreign.contains("(you)"),
            "{foreign}"
        );
        assert!(
            mine.contains("held by alice (you) since Tuesday, 14.11.2023 22:13 UTC")
                && mine.contains("possibly another mtui of yours"),
            "{mine}"
        );
        assert!(unknown.contains("held by an unknown owner"), "{unknown}");
    }

    /// The steer/scope pair travels with the surface variant, so REPL vs MCP
    /// cannot be transposed at a call site: the same owner renders each
    /// surface's own steer and scope, never the other's.
    #[test]
    fn contended_surfaces_keep_their_own_steer_and_scope() {
        let alice = LockOwner {
            by: "alice".to_owned(),
            since: "Tuesday, 14.11.2023 22:13 UTC".to_owned(),
            ..Default::default()
        };
        let repl = contended_lock_reason(&alice, "bob", ContendedSurface::Repl);
        let mcp = contended_lock_reason(&alice, "bob", ContendedSurface::Mcp);

        assert!(repl.contains("check list_locks"), "{repl}");
        assert!(
            repl.contains("(unlock --force clears every selected host)"),
            "{repl}"
        );
        assert!(
            !repl.contains('`') && !repl.contains("every loaded template"),
            "{repl}"
        );
        assert!(mcp.contains("check with `list_locks`"), "{mcp}");
        assert!(
            mcp.contains(
                "`unlock --force` without `-t` releases every enabled host of its template"
            ),
            "{mcp}"
        );
        assert!(!mcp.contains("clears every selected host"), "{mcp}");
    }

    #[test]
    fn contended_lock_reason_names_a_sibling_and_offers_no_force() {
        let sibling = LockOwner {
            by: "alice".to_owned(),
            since: "Tuesday, 14.11.2023 22:13 UTC".to_owned(),
            sibling: Some("SUSE:Maintenance:1:1".to_owned()),
            lease_expired: false,
        };
        let unlabelled = LockOwner {
            sibling: Some(String::new()),
            ..sibling.clone()
        };
        for surface in [ContendedSurface::Repl, ContendedSurface::Mcp] {
            let named = contended_lock_reason(&sibling, "alice", surface);
            assert!(
                named.contains("this mtui process (SUSE:Maintenance:1:1)"),
                "{named}"
            );
            let bare = contended_lock_reason(&unlabelled, "alice", surface);
            assert!(
                bare.contains("this mtui process,") && !bare.contains("()"),
                "{bare}"
            );
            for line in [&named, &bare] {
                assert!(
                    !line.contains("--force") && !line.contains("possibly another mtui"),
                    "{line}"
                );
            }
        }
    }

    // --- RemoteLock ---------------------------------------------------------

    #[test]
    fn default_is_empty() {
        let rl = RemoteLock::default();
        assert_eq!(rl.user, "");
        assert_eq!(rl.timestamp, "");
        assert_eq!(rl.pid, 0);
        assert_eq!(rl.comment, "");
    }

    #[test]
    fn to_lockfile_without_comment() {
        let rl = RemoteLock {
            timestamp: "1700000000".into(),
            user: "testuser".into(),
            pid: 12345,
            comment: String::new(),
        };
        assert_eq!(rl.to_lockfile(), "1700000000:testuser:12345");
    }

    #[test]
    fn to_lockfile_with_comment() {
        let rl = RemoteLock {
            timestamp: "1700000000".into(),
            user: "testuser".into(),
            pid: 12345,
            comment: "update in progress".into(),
        };
        assert_eq!(
            rl.to_lockfile(),
            "1700000000:testuser:12345:update in progress"
        );
    }

    #[test]
    fn from_lockfile_basic() {
        let rl = RemoteLock::from_lockfile("1700000000:testuser:12345").unwrap();
        assert_eq!(rl.timestamp, "1700000000");
        assert_eq!(rl.user, "testuser");
        assert_eq!(rl.pid, 12345);
        assert_eq!(rl.comment, "");
    }

    #[test]
    fn from_lockfile_with_comment() {
        let rl = RemoteLock::from_lockfile("1700000000:testuser:12345:my comment").unwrap();
        assert_eq!(rl.comment, "my comment");
    }

    #[test]
    fn from_lockfile_comment_keeps_colons() {
        let rl = RemoteLock::from_lockfile("1700000000:user:999:comment:with:colons").unwrap();
        assert_eq!(rl.user, "user");
        assert_eq!(rl.pid, 999);
        assert_eq!(rl.comment, "comment:with:colons");
    }

    #[test]
    fn from_lockfile_too_few_fields_errors() {
        let err = RemoteLock::from_lockfile("only:one").unwrap_err();
        assert!(matches!(err, HostError::Sftp { reason, .. } if reason.contains("weird format")));
    }

    #[test]
    fn display_with_and_without_comment() {
        let mut rl = RemoteLock {
            user: "testuser".into(),
            ..Default::default()
        };
        assert!(rl.to_string().contains("locked by testuser."));
        rl.comment = "testing".into();
        assert!(rl.to_string().contains("locked by testuser (testing)"));
    }

    /// A foreign lock line whose user and comment are hostile and one past their limits.
    fn hostile_line(timestamp: u64) -> String {
        format!(
            "{timestamp}:{}:4242:{}",
            hostile_inline(80),
            hostile_inline(300)
        )
    }

    #[test]
    fn a_hostile_lock_is_shown_as_one_clean_bounded_line() {
        let line = hostile_line(now());
        let lock = RemoteLock::from_lockfile(&line).unwrap();
        let (user, comment) = (hostile_inline_shown(80), hostile_inline_shown(300));
        assert_eq!(lock.to_string(), format!("locked by {user} ({comment})."));
        assert_eq!(
            lock.shown_line(),
            format!("1700000000:{user}:4242:{comment}")
        );
        assert_eq!(lock.to_lockfile(), line);
    }

    #[test]
    fn a_lock_whose_user_or_comment_cleans_to_nothing_says_so() {
        for blank in [
            "\u{202e}",
            "\u{1b}]52;c;AAAA",
            "\t\u{2028}",
            &" ".repeat(301),
        ] {
            let line = format!("1:{blank}:7:{blank} lease=dead01");
            let lock = RemoteLock::from_lockfile(&line).unwrap();
            assert_eq!(lock.to_string(), "locked by an unknown owner.", "{blank:?}");
        }
        let padded = "1:\tbob\u{2028}:7:\tbusy\u{2028} lease=dead01";
        let lock = RemoteLock::from_lockfile(padded).unwrap();
        assert_eq!(lock.to_string(), "locked by bob (busy).");
    }

    #[test]
    fn a_shown_line_keeps_its_lease_and_cleans_its_timestamp() {
        let line = format!(
            "{}:alice:7:{} lease=dead01",
            hostile_inline(80),
            hostile_inline(300)
        );
        assert_eq!(
            RemoteLock::from_lockfile(&line).unwrap().shown_line(),
            format!(
                "{}:alice:7:{} lease=dead01",
                hostile_inline_shown(80),
                hostile_inline_shown(300)
            )
        );
    }

    #[test]
    fn an_ordinary_lock_is_shown_whole() {
        let rrid = format!("SUSE:Maintenance:{0}:{0}", u64::MAX);
        let user = "u".repeat(80);
        for comment in [
            format!("mtui pool {rrid} [{rrid}]"),
            format!("testing of {rrid}"),
            "c".repeat(300),
        ] {
            let lock = RemoteLock {
                timestamp: u64::MAX.to_string(),
                user: user.clone(),
                pid: u32::MAX,
                comment: leased_comment(&comment, &"z".repeat(LEASE_ID_MAX)),
            };
            assert_eq!(lock.to_string(), format!("locked by {user} ({comment})."));
            assert_eq!(lock.shown_line(), lock.to_lockfile());
        }
    }

    #[test]
    fn a_hostile_owner_is_named_as_one_clean_bounded_line() {
        let owner = |by: &str| LockOwner {
            by: by.to_owned(),
            since: "then".to_owned(),
            ..Default::default()
        };
        let hostile = hostile_inline(80);
        let user = hostile_inline_shown(80);
        let repl =
            |by: &str, me: &str| contended_lock_reason(&owner(by), me, ContendedSurface::Repl);
        assert_eq!(
            repl(&hostile, "bob"),
            format!(
                "held by {user} since then, possibly a live mtui; check list_locks \
                 (unlock --force clears every selected host)"
            )
        );
        assert_eq!(
            repl(&hostile, &hostile),
            format!(
                "held by {user} (you) since then, possibly another mtui of yours; check \
                 list_locks and your other sessions (unlock --force clears every selected host)"
            )
        );
        assert_eq!(
            repl("al\u{200b}ice", "alice"),
            "held by alice since then, possibly a live mtui; check list_locks \
             (unlock --force clears every selected host)"
        );
    }

    #[tokio::test]
    async fn a_user_that_reads_as_ours_only_once_cleaned_does_not_own_the_lock() {
        let line = format!("{}:test\u{200b}user:{}", now(), std::process::id());
        let conn = MockConnection::new("h1").with_file(TARGET_LOCK_PATH, line.as_bytes());
        let handle = conn.clone();
        let err = tl(conn, FakeClock::new(now()))
            .unlock(false)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "h1 is locked by testuser.");
        assert_eq!(
            handle.file_contents(TARGET_LOCK_PATH).unwrap(),
            line.as_bytes()
        );
    }

    #[tokio::test]
    async fn an_rrid_that_reads_as_ours_only_once_cleaned_does_not_own_the_claim() {
        let line = format!(
            "{}:testuser:1:mtui pool SUSE:Maintenance:1:\u{200b}2 [x]",
            now()
        );
        let conn = MockConnection::new("h1").with_file(POOL_LOCK_PATH, line.as_bytes());
        let handle = conn.clone();
        let err = pool(conn, "SUSE:Maintenance:1:2")
            .unlock(false)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "h1 is locked by testuser (mtui pool SUSE:Maintenance:1:2 [x])."
        );
        assert_eq!(
            handle.file_contents(POOL_LOCK_PATH).unwrap(),
            line.as_bytes()
        );
    }

    #[tokio::test]
    async fn a_reaped_hostile_lock_is_logged_as_one_clean_line() {
        let line = hostile_line(now() - 200_000);
        let conn = |path: &str| MockConnection::new("h1").with_file(path, line.as_bytes());
        for (mut lock, what) in [
            (reaping_lock(conn(TARGET_LOCK_PATH)), "lock"),
            (
                pool(conn(POOL_LOCK_PATH), "SUSE:Maintenance:1:2"),
                "pool claim",
            ),
        ] {
            let events = capture_events(async {
                assert!(lock.reap_if_stale().await.unwrap());
            })
            .await;
            assert_eq!(
                events,
                format!(
                    " message=removing stale {what} host=h1 user={} hours=55",
                    hostile_inline_shown(80)
                )
            );
        }
    }

    #[tokio::test]
    async fn waiting_for_a_hostile_lock_is_logged_as_clean_lines() {
        let mut c = reaping_cfg();
        c.lock_wait = 1;
        c.lock_wait_poll = 1;
        let conn = MockConnection::new("h1")
            .with_file(TARGET_LOCK_PATH, hostile_line(now() - 60).into_bytes());
        let mut lock = TargetLock::with_clock(Box::new(conn), &c, FakeClock::new(now()));
        let events = capture_events(async {
            lock.lock("").await.unwrap_err();
        })
        .await;
        let user = hostile_inline_shown(80);
        assert_eq!(
            events,
            format!(
                " message=locked; waiting for it to free host=h1 user={user} wait=1\n \
                 message=still locked after wait; giving up host=h1 user={user} wait=1"
            )
        );
    }

    #[tokio::test]
    async fn a_hostile_long_comment_is_created_on_the_host_as_given() {
        use mtui_types::fixtures::hostile_inline;
        let comment = format!("{}{}", hostile_inline(300), "x".repeat(50));
        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let mut lock = tl(conn, FakeClock::new(now()));

        lock.lock(&comment).await.unwrap();

        assert_eq!(
            String::from_utf8(handle.file_contents(TARGET_LOCK_PATH).unwrap()).unwrap(),
            format!("{}:testuser:{}:{comment}", now(), std::process::id())
        );
    }

    #[tokio::test]
    async fn an_operation_relock_keeps_a_reservation_of_any_comment() {
        for (given, written) in [
            ("a\nb", "a b"),
            ("a\r\nb", "a b"),
            ("a\n\nb", "a  b"),
            ("a\n", "a"),
            ("a\r", "a"),
            ("a \t", "a"),
            ("a\u{85}", "a"),
            // None of these ends the line for a reader, so they stay as given.
            ("a\rb\u{85}c\u{2028}d", "a\rb\u{85}c\u{2028}d"),
            ("  a", "  a"),
        ] {
            let conn = MockConnection::new("h1");
            let handle = conn.clone();
            let mut lock = tl(conn, FakeClock::new(now()));

            lock.lock(given).await.unwrap();
            lock.lock("").await.unwrap();

            assert_eq!(
                String::from_utf8(handle.file_contents(TARGET_LOCK_PATH).unwrap()).unwrap(),
                format!("{}:testuser:{}:{written}", now(), std::process::id()),
                "{given:?}"
            );
            assert_eq!(lock.held_comment().as_deref(), Some(written), "{given:?}");
        }
    }

    #[tokio::test]
    async fn a_blank_comment_is_no_comment() {
        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let mut lock = tl(conn, FakeClock::new(now()));

        lock.lock(" \n").await.unwrap();

        assert!(lock.holds_unmarked());
        assert_eq!(
            String::from_utf8(handle.file_contents(TARGET_LOCK_PATH).unwrap()).unwrap(),
            format!("{}:testuser:{}", now(), std::process::id())
        );
    }

    #[tokio::test]
    async fn a_hostile_long_comment_is_restamped_on_the_host_as_given() {
        use mtui_types::fixtures::hostile_inline;
        let comment = format!("{}{}", hostile_inline(300), "x".repeat(50));
        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let mut lock = tl(conn, FakeClock::new(now()));
        lock.lock("first").await.unwrap();

        lock.lock(&comment).await.unwrap();

        assert_eq!(
            String::from_utf8(handle.file_contents(TARGET_LOCK_PATH).unwrap()).unwrap(),
            format!("{}:testuser:{}:{comment}", now(), std::process::id())
        );
    }

    #[test]
    fn roundtrip_preserves_fields() {
        let original = RemoteLock {
            timestamp: "1700000000".into(),
            user: "admin".into(),
            pid: 42,
            comment: "test comment".into(),
        };
        let parsed = RemoteLock::from_lockfile(&original.to_lockfile()).unwrap();
        assert_eq!(parsed, original);
    }

    // --- test scaffolding ---------------------------------------------------

    use crate::target::test_support::{FakeClock, capture_events, cfg};

    fn tl(conn: MockConnection, clock: FakeClock) -> TargetLock<FakeClock> {
        TargetLock::with_clock(Box::new(conn), &cfg(), clock)
    }

    fn now() -> u64 {
        1_700_000_000
    }

    // --- TargetLock ---------------------------------------------------------

    #[tokio::test]
    async fn init_uses_config_user_and_current_pid() {
        let lock = tl(MockConnection::new("h1"), FakeClock::new(now()));
        assert_eq!(lock.i_am_user, "testuser");
        assert_eq!(lock.i_am_pid, std::process::id());
    }

    #[tokio::test]
    async fn is_locked_false_when_no_file() {
        let mut lock = tl(MockConnection::new("h1"), FakeClock::new(now()));
        assert!(!lock.is_locked().await.unwrap());
    }

    #[tokio::test]
    async fn is_locked_true_when_foreign_file_present() {
        let conn = MockConnection::new("h1")
            .with_file(TARGET_LOCK_PATH, b"1700000000:otheruser:99999".to_vec());
        let mut lock = tl(conn, FakeClock::new(now()));
        assert!(lock.is_locked().await.unwrap());
    }

    #[tokio::test]
    async fn lock_creates_lockfile_via_exclusive_create() {
        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let mut lock = tl(conn, FakeClock::new(now()));
        lock.lock("test comment").await.unwrap();
        // Exactly one exclusive write happened, no overwrite needed.
        let ops = handle.sftp_ops();
        assert_eq!(
            ops,
            vec![crate::connection::MockSftpOp::Write {
                path: PathBuf::from(TARGET_LOCK_PATH),
                exclusive: true,
            }]
        );
        // Written contents are the stamped line.
        assert_eq!(
            handle.file_contents(TARGET_LOCK_PATH).unwrap(),
            format!("1700000000:testuser:{}:test comment", std::process::id()).into_bytes()
        );
    }

    #[tokio::test]
    async fn lock_raises_when_locked_by_other() {
        let conn = MockConnection::new("h1")
            .with_file(TARGET_LOCK_PATH, b"1700000000:otheruser:99999".to_vec());
        let mut lock = tl(conn, FakeClock::new(now()));
        let err = lock.lock("").await.unwrap_err();
        assert!(matches!(err, HostError::TargetLocked(_)));
    }

    #[tokio::test]
    async fn lock_allows_relock_by_same_process() {
        let mine = format!("1700000000:testuser:{}", std::process::id());
        let conn = MockConnection::new("h1").with_file(TARGET_LOCK_PATH, mine.into_bytes());
        let handle = conn.clone();
        let mut lock = tl(conn, FakeClock::new(now()));
        lock.lock("new comment").await.unwrap(); // must not raise
        // Reconciled with a non-exclusive overwrite carrying the new comment.
        assert_eq!(
            handle.file_contents(TARGET_LOCK_PATH).unwrap(),
            format!("1700000000:testuser:{}:new comment", std::process::id()).into_bytes()
        );
    }

    #[tokio::test]
    async fn lock_refuses_to_overwrite_a_sibling_reservation_with_a_different_comment() {
        // Two `TargetLock` instances share one connection and the same
        // process identity (`tl()`'s shared `cfg()` user, the real PID) — as
        // if two loaded templates attached the same refhost. `lock_a` takes a
        // deliberate reservation; `lock_b` — a fresh instance that never took
        // it (`held == None`) — must not clobber it with a different comment,
        // even though the wire's PID-based `is_mine` reads `lock_b` as the
        // owner too.
        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let mut lock_a = tl(conn.clone(), FakeClock::new(now()));
        lock_a.lock("reservation A").await.unwrap();

        let mut lock_b = tl(conn, FakeClock::new(now()));
        let err = lock_b.lock("reservation B").await.unwrap_err();
        assert!(matches!(err, HostError::TargetLocked(_)), "{err}");
        assert_eq!(
            handle.file_contents(TARGET_LOCK_PATH).unwrap(),
            format!("1700000000:testuser:{}:reservation A", std::process::id()).into_bytes(),
            "A's reservation must survive byte-identical"
        );
    }

    #[tokio::test]
    async fn lock_reapplies_the_same_comment_after_a_reconnect_without_refusing() {
        // A reconnect rebuilds `TargetLock` from scratch, clearing `held` —
        // but the PI autolock re-applies the *same* comment on every
        // connect/reboot, and that must still succeed: the loaded comment
        // matches what is about to be written, so this is not a clobber.
        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let mut first = tl(conn.clone(), FakeClock::new(now()));
        first.lock("PI assignment").await.unwrap();

        let mut reconnected = tl(conn, FakeClock::new(now()));
        reconnected.lock("PI assignment").await.unwrap();
        assert_eq!(
            handle.file_contents(TARGET_LOCK_PATH).unwrap(),
            format!("1700000000:testuser:{}:PI assignment", std::process::id()).into_bytes()
        );
    }

    fn tl_shared(
        conn: MockConnection,
        clock: FakeClock,
        holders: &OpLockHolders,
    ) -> TargetLock<FakeClock> {
        let mut lock = tl(conn, clock);
        lock.set_holders(holders.clone());
        lock
    }

    #[tokio::test]
    async fn lock_refuses_a_sibling_operation_lock() {
        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let holders = OpLockHolders::default();
        let mut a = tl_shared(conn.clone(), FakeClock::new(now()), &holders);
        let mut b = tl_shared(conn, FakeClock::new(now()), &holders);
        a.lock("").await.unwrap();

        let err = b.lock("").await.unwrap_err();
        assert!(matches!(err, HostError::TargetLocked(_)), "{err}");
        assert!(!b.holds(), "the refused sibling must not record a hold");
        assert!(a.holds());
        assert!(handle.file_contents(TARGET_LOCK_PATH).is_some());
    }

    #[tokio::test]
    async fn unlock_refuses_a_sibling_hold() {
        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let holders = OpLockHolders::default();
        let mut a = tl_shared(conn.clone(), FakeClock::new(now()), &holders);
        let mut b = tl_shared(conn, FakeClock::new(now()), &holders);
        a.lock("").await.unwrap();

        let err = b.unlock(false).await.unwrap_err();
        assert!(matches!(err, HostError::TargetLocked(_)), "{err}");
        assert!(
            handle.file_contents(TARGET_LOCK_PATH).is_some(),
            "a sibling's lockfile must survive"
        );
        assert!(a.holds());
    }

    #[tokio::test]
    async fn force_unlock_still_removes_a_sibling_hold() {
        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let holders = OpLockHolders::default();
        let mut a = tl_shared(conn.clone(), FakeClock::new(now()), &holders);
        let mut b = tl_shared(conn, FakeClock::new(now()), &holders);
        a.lock("").await.unwrap();

        b.unlock(true).await.unwrap();
        assert!(handle.file_contents(TARGET_LOCK_PATH).is_none());
    }

    #[tokio::test]
    async fn wait_treats_a_sibling_as_busy() {
        let mut c = cfg();
        c.lock_wait = 3;
        c.lock_wait_poll = 1;
        let conn = MockConnection::new("h1");
        let holders = OpLockHolders::default();
        let mut a = tl_shared(conn.clone(), FakeClock::new(now()), &holders);
        let clock = FakeClock::new(now());
        let mut b = TargetLock::with_clock(Box::new(conn), &c, clock.clone());
        b.set_holders(holders);
        a.lock("").await.unwrap();

        let err = b.lock("").await.unwrap_err();
        assert!(matches!(err, HostError::TargetLocked(_)), "{err}");
        assert_eq!(
            clock.monotonic(),
            3.0,
            "the queue must run out the whole budget once, not re-enter per retry"
        );
    }

    #[tokio::test]
    async fn dropping_the_holder_frees_the_host() {
        let conn = MockConnection::new("h1");
        let holders = OpLockHolders::default();
        let mut a = tl_shared(conn.clone(), FakeClock::new(now()), &holders);
        let mut b = tl_shared(conn, FakeClock::new(now()), &holders);
        a.lock("").await.unwrap();
        drop(a);

        b.lock("").await.unwrap();
        assert!(b.holds());
    }

    #[tokio::test]
    async fn a_refused_sibling_reports_who_holds_the_host() {
        let conn = MockConnection::new("h1");
        let holders = OpLockHolders::default();
        let mut a = tl_shared(conn.clone(), FakeClock::new(now()), &holders);
        let mut b = tl_shared(conn, FakeClock::new(now()), &holders);
        a.set_label("SUSE:Maintenance:1:1");
        a.lock("").await.unwrap();

        b.lock("").await.unwrap_err();
        assert_eq!(
            b.loaded_owner().sibling.as_deref(),
            Some("SUSE:Maintenance:1:1")
        );
        let snap = b.snapshot().await.unwrap();
        assert_eq!(snap.sibling.as_deref(), Some("SUSE:Maintenance:1:1"));
    }

    #[tokio::test]
    async fn a_label_set_after_locking_reaches_the_registry() {
        let conn = MockConnection::new("h1");
        let holders = OpLockHolders::default();
        let mut a = tl_shared(conn.clone(), FakeClock::new(now()), &holders);
        let mut b = tl_shared(conn, FakeClock::new(now()), &holders);
        a.lock("").await.unwrap();
        a.set_label("SUSE:Maintenance:1:1");

        b.lock("").await.unwrap_err();
        assert_eq!(
            b.loaded_owner().sibling.as_deref(),
            Some("SUSE:Maintenance:1:1")
        );
    }

    #[tokio::test]
    async fn the_holder_itself_and_a_foreign_lock_name_no_sibling() {
        let conn = MockConnection::new("h1");
        let holders = OpLockHolders::default();
        let mut a = tl_shared(conn, FakeClock::new(now()), &holders);
        a.lock("").await.unwrap();
        assert_eq!(a.snapshot().await.unwrap().sibling, None);
        assert_eq!(a.loaded_owner().sibling, None);

        let foreign = MockConnection::new("h1")
            .with_file(TARGET_LOCK_PATH, b"1700000000:otheruser:99999".to_vec());
        let mut b = tl_shared(foreign, FakeClock::new(now()), &holders);
        b.lock("").await.unwrap_err();
        assert_eq!(
            b.loaded_owner().sibling,
            None,
            "a lock of another user is not the sibling's, whatever the registry says"
        );
    }

    #[tokio::test]
    async fn lock_keeps_an_own_reservation_byte_for_byte() {
        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let mut lock = tl(conn, FakeClock::new(now()));
        lock.lock("X").await.unwrap();
        let reserved = handle.file_contents(TARGET_LOCK_PATH).unwrap();

        lock.lock("").await.unwrap();
        assert_eq!(handle.file_contents(TARGET_LOCK_PATH).unwrap(), reserved);
        assert!(!lock.holds_unmarked(), "it is still a reservation");
        assert!(lock.holds());
    }

    /// A lock with the reservation `my test` on record, taken on a host that is
    /// `conn` by now.
    async fn reserved_then(conn: &MockConnection) -> TargetLock<FakeClock> {
        let mut lock = tl(MockConnection::new("h1"), FakeClock::new(now()));
        lock.lock("my test").await.unwrap();
        lock.connection = Box::new(conn.clone());
        lock
    }

    fn own_op_line(timestamp: u64, comment: &str) -> Vec<u8> {
        format!("{timestamp}:testuser:{}:{comment}", std::process::id()).into_bytes()
    }

    async fn lock_and_warnings(
        lock: &mut TargetLock<FakeClock>,
        comment: &str,
    ) -> (Result<()>, String) {
        let mut taken = Ok(());
        let events = crate::target::test_support::capture_events(async {
            taken = lock.lock(comment).await;
        })
        .await;
        (taken, events)
    }

    const PUT_BACK: &str = " message=the lock file of this session's reservation was gone, as \
                            after a reboot or a forced unlock, and others could lock the host \
                            meanwhile; it is put back host=h1 comment=my test";

    /// A lock whose wiped reservation `my test` could not be put back.
    async fn owed_reservation() -> TargetLock<FakeClock> {
        let conn = MockConnection::new("h1").with_exclusive_write_left_empty(TARGET_LOCK_PATH);
        let mut lock = reserved_then(&conn).await;
        lock.lock("").await.unwrap_err();
        assert_eq!(conn.file_contents(TARGET_LOCK_PATH), None);
        lock
    }

    #[tokio::test]
    async fn a_lock_without_a_comment_puts_a_wiped_reservation_back_and_says_so() {
        let timed_out = || MockConnection::new("h1").with_exclusive_write_timeout(TARGET_LOCK_PATH);
        for conn in [MockConnection::new("h1"), timed_out()] {
            for blank in ["", " \n"] {
                let conn = conn.clone();
                let mut lock = reserved_then(&conn).await;
                let _ = conn.clone().sftp_remove(Path::new(TARGET_LOCK_PATH)).await;

                let (taken, events) = lock_and_warnings(&mut lock, blank).await;

                taken.unwrap();
                assert_eq!(events, PUT_BACK);
                assert_eq!(
                    conn.file_contents(TARGET_LOCK_PATH).unwrap(),
                    own_op_line(now(), "my test")
                );
                assert_eq!(lock.held_comment().as_deref(), Some("my test"));
            }
        }
    }

    #[tokio::test]
    async fn a_reservation_still_on_the_host_is_kept_without_a_word() {
        for (conn, taken_at) in [
            (MockConnection::new("h1"), now()),
            (MockConnection::new("h1"), now() - 60),
            (
                MockConnection::new("h1").with_exclusive_write_timeout(TARGET_LOCK_PATH),
                now() - 60,
            ),
        ] {
            let there = own_op_line(taken_at, "my test");
            let conn = conn.with_file(TARGET_LOCK_PATH, there.clone());
            let mut lock = reserved_then(&conn).await;

            let (taken, events) = lock_and_warnings(&mut lock, "").await;

            taken.unwrap();
            assert_eq!(events, "");
            assert_eq!(conn.file_contents(TARGET_LOCK_PATH).unwrap(), there);
        }
    }

    #[tokio::test]
    async fn a_wiped_lock_without_a_comment_is_retaken_without_a_word() {
        let mut lock = tl(MockConnection::new("h1"), FakeClock::new(now()));
        lock.lock("").await.unwrap();
        lock.connection = Box::new(MockConnection::new("h1"));

        let (taken, events) = lock_and_warnings(&mut lock, "").await;

        taken.unwrap();
        assert_eq!(events, "");
        assert!(lock.holds_unmarked());
    }

    #[tokio::test]
    async fn a_new_comment_over_a_wiped_reservation_replaces_it() {
        let conn = MockConnection::new("h1");
        let mut lock = reserved_then(&conn).await;

        let (taken, events) = lock_and_warnings(&mut lock, "other").await;

        taken.unwrap();
        assert_eq!(events, "");
        assert_eq!(lock.held_comment().as_deref(), Some("other"));
    }

    #[tokio::test]
    async fn a_lock_without_a_comment_restores_the_reservation_over_another_line_of_ours() {
        let conn = MockConnection::new("h1")
            .with_file(TARGET_LOCK_PATH, own_op_line(now(), "never confirmed"));
        let mut lock = reserved_then(&conn).await;

        lock.lock("").await.unwrap();

        assert_eq!(
            conn.file_contents(TARGET_LOCK_PATH).unwrap(),
            own_op_line(now(), "my test")
        );
        assert_eq!(lock.held_comment().as_deref(), Some("my test"));
    }

    #[tokio::test]
    async fn a_wiped_reservation_that_cannot_be_written_is_named() {
        let conn = MockConnection::new("h1").with_exclusive_write_left_empty(TARGET_LOCK_PATH);
        let mut lock = reserved_then(&conn).await;

        let (taken, events) = lock_and_warnings(&mut lock, "").await;

        assert!(
            matches!(taken, Err(HostError::CreatedNotWritten { .. })),
            "{taken:?}"
        );
        let said = PUT_BACK.replace(
            "it is put back",
            "it could not be put back; the next command that locks the host tries again",
        );
        assert!(events.ends_with(&said), "{events}");
        assert!(!lock.holds());
        assert!(lock.holders.map().is_empty(), "the host is not ours");
    }

    #[tokio::test]
    async fn a_reservation_that_was_not_put_back_is_tried_again() {
        for conn in [
            MockConnection::new("h1"),
            MockConnection::new("h1").with_exclusive_write_timeout(TARGET_LOCK_PATH),
        ] {
            let mut lock = owed_reservation().await;
            lock.connection = Box::new(conn.clone());

            let (taken, events) = lock_and_warnings(&mut lock, "").await;

            taken.unwrap();
            assert_eq!(events, PUT_BACK);
            assert_eq!(
                conn.file_contents(TARGET_LOCK_PATH).unwrap(),
                own_op_line(now(), "my test")
            );
            assert_eq!(lock.held_comment().as_deref(), Some("my test"));
        }
    }

    /// The file is created and not written, and the call is dropped as it reads it.
    #[tokio::test]
    async fn a_put_back_that_is_cut_off_is_tried_again() {
        let conn = MockConnection::new("h1")
            .with_exclusive_write_left_empty(TARGET_LOCK_PATH)
            .with_sftp_session_delay(std::time::Duration::from_secs(60));
        let mut lock = reserved_then(&conn).await;
        let cut = std::time::Duration::from_millis(20);
        tokio::time::timeout(cut, lock.lock("")).await.unwrap_err();
        assert!(!lock.holds());
        lock.connection = Box::new(MockConnection::new("h1"));

        let (taken, events) = lock_and_warnings(&mut lock, "").await;

        taken.unwrap();
        assert_eq!(events, PUT_BACK);
    }

    #[tokio::test]
    async fn a_new_comment_replaces_a_reservation_that_was_not_put_back() {
        let mut lock = owed_reservation().await;
        lock.connection = Box::new(MockConnection::new("h1"));

        let (taken, events) = lock_and_warnings(&mut lock, "other").await;
        taken.unwrap();
        assert_eq!(events, "");
        assert_eq!(lock.held_comment().as_deref(), Some("other"));
        lock.unlock(false).await.unwrap();

        let (taken, events) = lock_and_warnings(&mut lock, "").await;
        taken.unwrap();
        assert_eq!(events, "");
        assert!(lock.holds_unmarked());
    }

    #[tokio::test]
    async fn a_new_comment_that_fails_leaves_the_reservation_to_be_put_back() {
        let mut lock = owed_reservation().await;
        let (taken, events) = lock_and_warnings(&mut lock, "other").await;
        assert!(
            taken.is_err() && !events.contains("reservation"),
            "{events}"
        );
        lock.connection = Box::new(MockConnection::new("h1"));

        let (taken, events) = lock_and_warnings(&mut lock, "").await;

        taken.unwrap();
        assert_eq!(events, PUT_BACK);
    }

    #[tokio::test]
    async fn giving_up_a_reservation_removes_a_new_one_that_landed_unread() {
        let mut lock = owed_reservation().await;
        let conn = MockConnection::new("h1")
            .with_exclusive_write_unanswered(TARGET_LOCK_PATH)
            .with_open_error_after_create(TARGET_LOCK_PATH);
        lock.connection = Box::new(conn.clone());
        lock.lock("other").await.unwrap_err();
        assert!(conn.file_contents(TARGET_LOCK_PATH).is_some());

        assert!(lock.unlock_own().await.unwrap());

        assert_eq!(conn.file_contents(TARGET_LOCK_PATH), None);
    }

    /// Gives up a reservation while the file goes from `first` to the line of another
    /// target of the process, not on record yet, right after the first read.
    async fn give_up_as_a_line_lands(first: Option<&[u8]>) -> Result<bool> {
        let theirs = own_op_line(now(), "");
        let mut lock = owed_reservation().await;
        let mut inner = MockConnection::new("h1");
        if let Some(first) = first {
            inner = inner.with_file(TARGET_LOCK_PATH, first.to_vec());
        }
        lock.connection = Box::new(RacingConnection {
            inner: inner.clone(),
            foreign: Arc::default(),
            on_mtime: Arc::default(),
            land_on_open: Arc::new(Mutex::new(Some((1, Some(theirs.clone()))))),
            forwarded_writes: Arc::default(),
            forwarded_removes: Arc::default(),
        });

        let outcome = lock.unlock_own().await;

        lock.load().await.unwrap();
        assert_eq!(inner.file_contents(TARGET_LOCK_PATH), Some(theirs));
        assert_eq!(
            lock.owed.as_deref(),
            Some("my test"),
            "the caller's to drop"
        );
        outcome
    }

    #[tokio::test]
    async fn giving_up_a_reservation_spares_a_line_created_meanwhile() {
        assert!(give_up_as_a_line_lands(None).await.unwrap());
    }

    #[tokio::test]
    async fn giving_up_a_reservation_spares_a_line_not_yet_written_at_first() {
        let err = give_up_as_a_line_lands(Some(b"")).await.unwrap_err();
        assert!(matches!(err, HostError::InvalidLockFile { .. }), "{err}");
    }

    #[tokio::test]
    async fn giving_up_a_reservation_spares_a_line_that_replaced_another_owners() {
        let foreign = format!("{}:alice:4242:busy", now()).into_bytes();
        let err = give_up_as_a_line_lands(Some(&foreign)).await.unwrap_err();
        assert!(matches!(err, HostError::TargetLocked(_)), "{err}");
    }

    #[tokio::test]
    async fn a_reservation_that_was_not_put_back_leaves_the_host_to_a_sibling() {
        let mut lock = owed_reservation().await;
        let conn = MockConnection::new("h1");
        let mut sibling = tl_shared(conn.clone(), FakeClock::new(now()), &lock.holders);
        lock.connection = Box::new(conn.clone());

        sibling.lock("").await.unwrap();
        let theirs = conn.file_contents(TARGET_LOCK_PATH);
        for outcome in [lock.lock("").await, lock.unlock(false).await] {
            assert!(
                matches!(outcome, Err(HostError::TargetLocked(_))),
                "{outcome:?}"
            );
        }
        assert_eq!(conn.file_contents(TARGET_LOCK_PATH), theirs);
        assert!(sibling.holds() && sibling.sibling_label().is_none());
    }

    #[tokio::test]
    async fn a_reservation_is_tried_again_after_another_tester_won_the_host_from_a_reap() {
        let stale = format!("{}:alice:4242", now() - 200_000).into_bytes();
        let bob = format!("{}:bob:4242:busy", now()).into_bytes();
        let inner = MockConnection::new("h1").with_file(TARGET_LOCK_PATH, stale);
        let mut lock = reserved_then(&inner).await;
        lock.connection = Box::new(RacingConnection {
            inner: inner.clone(),
            foreign: Arc::new(Mutex::new(Some(bob.clone()))),
            on_mtime: Arc::default(),
            land_on_open: Arc::default(),
            forwarded_writes: Arc::default(),
            forwarded_removes: Arc::default(),
        });
        lock.lock_reap_stale = true;
        lock.lock_stale_age = 86_400;
        lock.lock_wait = 5;
        lock.lock_wait_poll = 1;

        let (taken, events) = lock_and_warnings(&mut lock, "").await;

        assert!(
            matches!(taken, Err(HostError::TargetLocked(_))),
            "{taken:?}"
        );
        assert!(events.contains("removing stale lock"), "{events}");
        assert_eq!(inner.file_contents(TARGET_LOCK_PATH).unwrap(), bob);
        assert!(!lock.holds() && lock.holders.map().is_empty());

        inner
            .clone()
            .sftp_remove(Path::new(TARGET_LOCK_PATH))
            .await
            .unwrap();
        let (taken, events) = lock_and_warnings(&mut lock, "").await;
        taken.unwrap();
        assert_eq!(events, PUT_BACK);
        assert_eq!(
            inner.file_contents(TARGET_LOCK_PATH).unwrap(),
            own_op_line(now(), "my test")
        );
    }

    #[tokio::test]
    async fn a_wiped_reservation_another_owner_took_is_refused_until_the_host_is_free() {
        let foreign = format!("{}:alice:4242:busy", now()).into_bytes();
        let conn = MockConnection::new("h1").with_file(TARGET_LOCK_PATH, foreign.clone());
        let mut lock = reserved_then(&conn).await;

        let (taken, events) = lock_and_warnings(&mut lock, "").await;

        assert!(
            matches!(taken, Err(HostError::TargetLocked(_))),
            "{taken:?}"
        );
        assert_eq!(events, "");
        assert_eq!(conn.file_contents(TARGET_LOCK_PATH).unwrap(), foreign);
        assert_eq!(lock.held_comment().as_deref(), Some("my test"));
        assert_eq!(lock.owed, None, "held is record enough");

        conn.clone()
            .sftp_remove(Path::new(TARGET_LOCK_PATH))
            .await
            .unwrap();
        let (taken, events) = lock_and_warnings(&mut lock, "").await;
        taken.unwrap();
        assert_eq!(events, PUT_BACK);
    }

    #[tokio::test]
    async fn a_wiped_reservation_is_put_back_once_a_wait_frees_the_host() {
        // Released during the wait, or stale and reaped by it.
        for (age, land_on_open) in [(60, Some((3, None))), (200_000, None)] {
            let line = format!("{}:alice:4242", now() - age).into_bytes();
            let inner = MockConnection::new("h1").with_file(TARGET_LOCK_PATH, line);
            let mut lock = reserved_then(&inner).await;
            lock.connection = Box::new(RacingConnection {
                inner: inner.clone(),
                foreign: Arc::default(),
                on_mtime: Arc::default(),
                land_on_open: Arc::new(Mutex::new(land_on_open)),
                forwarded_writes: Arc::default(),
                forwarded_removes: Arc::default(),
            });
            lock.lock_reap_stale = true;
            lock.lock_stale_age = 86_400;
            lock.lock_wait = 5;
            lock.lock_wait_poll = 1;

            let (taken, events) = lock_and_warnings(&mut lock, "").await;

            taken.unwrap();
            assert!(events.ends_with(PUT_BACK), "{age}: {events}");
            assert_eq!(
                events.contains("removing stale lock"),
                age > 86_400,
                "{events}"
            );
            assert_eq!(
                inner.file_contents(TARGET_LOCK_PATH).unwrap(),
                own_op_line(now(), "my test")
            );
            assert_eq!(lock.held_comment().as_deref(), Some("my test"));
        }
    }

    #[tokio::test]
    async fn lock_with_a_comment_still_restamps_an_own_reservation() {
        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let mut lock = tl(conn, FakeClock::new(now()));
        lock.lock("X").await.unwrap();

        lock.lock("Y").await.unwrap();
        assert_eq!(
            handle.file_contents(TARGET_LOCK_PATH).unwrap(),
            format!("1700000000:testuser:{}:Y", std::process::id()).into_bytes()
        );
    }

    #[tokio::test]
    async fn unlock_frees_the_host_for_a_sibling() {
        let conn = MockConnection::new("h1");
        let holders = OpLockHolders::default();
        let mut a = tl_shared(conn.clone(), FakeClock::new(now()), &holders);
        let mut b = tl_shared(conn, FakeClock::new(now()), &holders);
        a.lock("").await.unwrap();
        a.unlock(false).await.unwrap();
        assert!(
            holders.map().is_empty(),
            "a released hold must be deregistered"
        );

        b.lock("").await.unwrap();
        assert!(b.holds());
    }

    #[tokio::test]
    async fn set_holders_moves_a_live_claim_to_the_new_registry() {
        let conn = MockConnection::new("h1");
        let mut a = tl(conn.clone(), FakeClock::new(now()));
        a.lock("").await.unwrap();

        let shared = OpLockHolders::default();
        a.set_holders(shared.clone());
        let mut b = tl_shared(conn, FakeClock::new(now()), &shared);
        let err = b.lock("").await.unwrap_err();
        assert!(matches!(err, HostError::TargetLocked(_)), "{err}");
    }

    #[tokio::test]
    async fn try_claim_returns_false_on_fresh_foreign_lock() {
        let mut c = cfg();
        c.lock_wait = 0;
        c.lock_reap_stale = false;
        let fresh = now() - 60;
        let conn = MockConnection::new("h1").with_file(
            TARGET_LOCK_PATH,
            format!("{fresh}:otheruser:99999").into_bytes(),
        );
        let mut lock = TargetLock::with_clock(Box::new(conn), &c, FakeClock::new(now()));
        assert!(!lock.try_claim("mtui pool RRID [me]").await.unwrap());
    }

    #[tokio::test]
    async fn unlock_noop_when_unlocked() {
        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let mut lock = tl(conn, FakeClock::new(now()));
        lock.unlock(false).await.unwrap();
        assert!(
            handle
                .sftp_ops()
                .iter()
                .all(|op| !matches!(op, crate::connection::MockSftpOp::Remove(_)))
        );
    }

    #[tokio::test]
    async fn adopt_landed_takes_neither_a_free_host_nor_a_foreign_line() {
        let foreign = MockConnection::new("h1")
            .with_file(TARGET_LOCK_PATH, b"1700000000:otheruser:99999".to_vec());
        for conn in [MockConnection::new("h1"), foreign] {
            let mut lock = tl(conn, FakeClock::new(now()));
            assert!(!lock.adopt_landed(true).await.unwrap());
            assert!(!lock.holds());
        }
    }

    #[tokio::test]
    async fn a_lock_is_left_behind_until_it_is_gone_or_another_owners() {
        let mut lock = tl(
            MockConnection::new("h1").failing_sftp_remove(),
            FakeClock::new(now()),
        );
        assert!(!lock.left_behind(), "nothing taken");
        lock.lock("").await.unwrap();
        lock.unlock(false).await.unwrap_err();
        assert!(lock.left_behind(), "the removal failed");

        let mut lock = tl(MockConnection::new("h1"), FakeClock::new(now()));
        lock.lock("").await.unwrap();
        lock.unlock(false).await.unwrap();
        assert!(!lock.left_behind(), "released");
        lock.lock("reserved").await.unwrap();
        assert!(!lock.left_behind(), "a reservation is kept on purpose");

        let conn = MockConnection::new("h1");
        let mut lock = tl(conn.clone(), FakeClock::new(now()));
        lock.lock("").await.unwrap();
        let read = crate::MockSftpOp::Open(TARGET_LOCK_PATH.into());
        let reads = conn.sftp_ops().iter().filter(|op| **op == read).count();
        let _ = conn.with_file(TARGET_LOCK_PATH, b"1700000000:otheruser:99999".to_vec());
        lock.unlock(false).await.unwrap_err();
        assert!(!lock.left_behind(), "another owner's by now");

        // The link dies in the read of the release.
        let conn = MockConnection::new("h1").with_link_lost_on_open(TARGET_LOCK_PATH, reads + 1);
        let mut lock = tl(conn, FakeClock::new(now()));
        lock.lock("").await.unwrap();
        lock.unlock(false).await.unwrap_err();
        assert!(lock.left_behind(), "unread, so nothing says it is gone");
    }

    #[tokio::test]
    async fn adopt_landed_leaves_a_siblings_unmarked_lock() {
        let conn = MockConnection::new("h1");
        let holders = OpLockHolders::default();
        let mut a = tl_shared(conn.clone(), FakeClock::new(now()), &holders);
        let mut b = tl_shared(conn, FakeClock::new(now()), &holders);
        a.lock("").await.unwrap();

        assert!(!b.adopt_landed(true).await.unwrap());
        assert!(!b.holds());
        assert!(a.holds() && a.sibling_label().is_none());
    }

    #[tokio::test]
    async fn unlock_removes_own_lock() {
        let mine = format!("1700000000:testuser:{}", std::process::id());
        let conn = MockConnection::new("h1").with_file(TARGET_LOCK_PATH, mine.into_bytes());
        let handle = conn.clone();
        let mut lock = tl(conn, FakeClock::new(now()));
        lock.unlock(false).await.unwrap();
        assert!(handle.sftp_ops().iter().any(|op| matches!(
            op,
            crate::connection::MockSftpOp::Remove(p) if p == &PathBuf::from(TARGET_LOCK_PATH)
        )));
    }

    #[tokio::test]
    async fn unlock_raises_on_foreign_lock() {
        let conn = MockConnection::new("h1")
            .with_file(TARGET_LOCK_PATH, b"1700000000:otheruser:99999".to_vec());
        let mut lock = tl(conn, FakeClock::new(now()));
        let err = lock.unlock(false).await.unwrap_err();
        assert!(matches!(err, HostError::TargetLocked(_)));
    }

    #[tokio::test]
    async fn unlock_force_removes_foreign_lock() {
        let conn = MockConnection::new("h1")
            .with_file(TARGET_LOCK_PATH, b"1700000000:otheruser:99999".to_vec());
        let handle = conn.clone();
        let mut lock = tl(conn, FakeClock::new(now()));
        lock.unlock(true).await.unwrap();
        assert!(
            handle
                .sftp_ops()
                .iter()
                .any(|op| matches!(op, crate::connection::MockSftpOp::Remove(_)))
        );
    }

    #[tokio::test]
    async fn is_mine_variants() {
        let mut lock = tl(MockConnection::new("h1"), FakeClock::new(now()));
        // not locked -> error
        assert!(lock.is_mine().is_err());
        // mine
        lock.lock = RemoteLock {
            user: "testuser".into(),
            pid: std::process::id(),
            ..Default::default()
        };
        assert!(lock.is_mine().unwrap());
        // different user
        lock.lock.user = "otheruser".into();
        assert!(!lock.is_mine().unwrap());
        // same user, different pid
        lock.lock.user = "testuser".into();
        lock.lock.pid = std::process::id() + 1;
        assert!(!lock.is_mine().unwrap());
    }

    #[tokio::test]
    async fn locked_by_msg_contains_host_and_user() {
        let conn = MockConnection::new("host1.example.com").with_file(
            TARGET_LOCK_PATH,
            b"1700000000:testuser:12345:testing".to_vec(),
        );
        let mut lock = tl(conn, FakeClock::new(now()));
        let msg = lock.locked_by_msg().await.unwrap();
        assert!(msg.contains("host1.example.com"));
        assert!(msg.contains("testuser"));
    }

    #[tokio::test]
    async fn loaded_owner_formats_time_and_tolerates_bad_timestamp() {
        let conn = MockConnection::new("h1")
            .with_file(TARGET_LOCK_PATH, b"1700000000:testuser:12345".to_vec());
        let mut lock = tl(conn, FakeClock::new(now()));
        lock.load().await.unwrap();
        assert!(lock.loaded_owner().since.contains("UTC"));

        let conn = MockConnection::new("h1")
            .with_file(TARGET_LOCK_PATH, b"notanumber:otheruser:99999".to_vec());
        let mut lock = tl(conn, FakeClock::new(now()));
        lock.load().await.unwrap();
        assert_eq!(lock.loaded_owner().since, "unknown");

        let conn =
            MockConnection::new("h1").with_file(TARGET_LOCK_PATH, b":otheruser:99999".to_vec());
        let mut lock = tl(conn, FakeClock::new(now()));
        lock.load().await.unwrap();
        assert_eq!(lock.loaded_owner().since, "unknown");
    }

    // --- reaping ------------------------------------------------------------

    fn reaping_cfg() -> Config {
        let mut c = cfg();
        c.lock_reap_stale = true;
        c.lock_stale_age = 86400;
        c
    }

    fn reaping_lock(conn: MockConnection) -> TargetLock<FakeClock> {
        TargetLock::with_clock(Box::new(conn), &reaping_cfg(), FakeClock::new(now()))
    }

    #[tokio::test]
    async fn age_seconds_none_when_unlocked() {
        let mut lock = reaping_lock(MockConnection::new("h1"));
        assert_eq!(lock.age_seconds().await.unwrap(), None);
    }

    #[tokio::test]
    async fn age_seconds_none_on_bad_timestamp() {
        let conn = MockConnection::new("h1")
            .with_file(TARGET_LOCK_PATH, b"not-a-number:otheruser:99999".to_vec());
        let mut lock = reaping_lock(conn);
        assert_eq!(lock.age_seconds().await.unwrap(), None);
    }

    #[tokio::test]
    async fn age_seconds_computes_age() {
        let old = now() - 3600;
        let conn = MockConnection::new("h1").with_file(
            TARGET_LOCK_PATH,
            format!("{old}:otheruser:99999").into_bytes(),
        );
        let mut lock = reaping_lock(conn);
        assert_eq!(lock.age_seconds().await.unwrap(), Some(3600));
    }

    #[tokio::test]
    async fn reap_removes_stale_foreign_lock() {
        let stale = now() - 200_000;
        let conn = MockConnection::new("h1").with_file(
            TARGET_LOCK_PATH,
            format!("{stale}:otheruser:99999").into_bytes(),
        );
        let handle = conn.clone();
        let mut lock = reaping_lock(conn);
        assert!(lock.reap_if_stale().await.unwrap());
        assert!(
            handle
                .sftp_ops()
                .iter()
                .any(|op| matches!(op, crate::connection::MockSftpOp::Remove(_)))
        );
    }

    #[tokio::test]
    async fn reap_removes_stale_exclusive_lock() {
        let stale = now() - 200_000;
        let conn = MockConnection::new("h1").with_file(
            TARGET_LOCK_PATH,
            format!("{stale}:otheruser:99999:do not touch").into_bytes(),
        );
        let mut lock = reaping_lock(conn);
        assert!(lock.reap_if_stale().await.unwrap());
    }

    #[tokio::test]
    async fn reap_keeps_fresh_lock() {
        let fresh = now() - 60;
        let conn = MockConnection::new("h1").with_file(
            TARGET_LOCK_PATH,
            format!("{fresh}:otheruser:99999").into_bytes(),
        );
        let handle = conn.clone();
        let mut lock = reaping_lock(conn);
        assert!(!lock.reap_if_stale().await.unwrap());
        assert!(
            !handle
                .sftp_ops()
                .iter()
                .any(|op| matches!(op, crate::connection::MockSftpOp::Remove(_)))
        );
    }

    #[tokio::test]
    async fn reap_disabled_by_flag() {
        let mut c = reaping_cfg();
        c.lock_reap_stale = false;
        let stale = now() - 200_000;
        let conn = MockConnection::new("h1").with_file(
            TARGET_LOCK_PATH,
            format!("{stale}:otheruser:99999").into_bytes(),
        );
        let mut lock = TargetLock::with_clock(Box::new(conn), &c, FakeClock::new(now()));
        assert!(!lock.reap_if_stale().await.unwrap());
    }

    #[tokio::test]
    async fn reap_disabled_by_zero_age() {
        let mut c = reaping_cfg();
        c.lock_stale_age = 0;
        let stale = now() - 200_000;
        let conn = MockConnection::new("h1").with_file(
            TARGET_LOCK_PATH,
            format!("{stale}:otheruser:99999").into_bytes(),
        );
        let mut lock = TargetLock::with_clock(Box::new(conn), &c, FakeClock::new(now()));
        assert!(!lock.reap_if_stale().await.unwrap());
    }

    #[tokio::test]
    async fn reap_keeps_malformed_lock() {
        let conn = MockConnection::new("h1")
            .with_file(TARGET_LOCK_PATH, b"garbage:otheruser:99999".to_vec());
        let mut lock = reaping_lock(conn);
        assert!(!lock.reap_if_stale().await.unwrap());
    }

    // --- wait queue ---------------------------------------------------------

    #[tokio::test]
    async fn wait_disabled_fails_fast() {
        let mut c = reaping_cfg();
        c.lock_wait = 0;
        let fresh = now() - 60;
        let conn = MockConnection::new("h1").with_file(
            TARGET_LOCK_PATH,
            format!("{fresh}:otheruser:99999").into_bytes(),
        );
        let mut lock = TargetLock::with_clock(Box::new(conn), &c, FakeClock::new(now()));
        let err = lock.lock("").await.unwrap_err();
        assert!(matches!(err, HostError::TargetLocked(_)));
    }

    #[tokio::test]
    async fn wait_succeeds_when_lock_reaped_mid_wait() {
        // wait > 0 and the foreign lock is stale: the first wait_for_lock
        // iteration reaps it and the claim then succeeds.
        let mut c = reaping_cfg();
        c.lock_wait = 5;
        c.lock_wait_poll = 1;
        let stale = now() - 200_000;
        let conn = MockConnection::new("h1").with_file(
            TARGET_LOCK_PATH,
            format!("{stale}:otheruser:99999").into_bytes(),
        );
        let handle = conn.clone();
        let mut lock = TargetLock::with_clock(Box::new(conn), &c, FakeClock::new(now()));
        lock.lock("mtui pool RRID [owner]").await.unwrap(); // must not raise
        // Ends owned by us (a fresh exclusive/overwrite line was written).
        let contents = String::from_utf8(handle.file_contents(TARGET_LOCK_PATH).unwrap()).unwrap();
        assert!(contents.contains("testuser"));
    }

    #[tokio::test]
    async fn wait_times_out_then_raises() {
        let mut c = reaping_cfg();
        c.lock_wait = 1;
        c.lock_wait_poll = 1;
        let fresh = now() - 60;
        let conn = MockConnection::new("h1").with_file(
            TARGET_LOCK_PATH,
            format!("{fresh}:otheruser:99999").into_bytes(),
        );
        let mut lock = TargetLock::with_clock(Box::new(conn), &c, FakeClock::new(now()));
        let err = lock.lock("").await.unwrap_err();
        assert!(matches!(err, HostError::TargetLocked(_)));
    }

    // --- fail-closed reads & race safety ------------------------------------

    #[tokio::test]
    async fn load_fails_closed_on_generic_sftp_error() {
        // A present-but-unreadable lockfile (generic Sftp error, not NotFound)
        // must propagate, not report "unlocked" — otherwise we would claim a
        // host whose true state is unknown.
        let conn = MockConnection::new("h1")
            .with_file(TARGET_LOCK_PATH, b"1700000000:otheruser:99999".to_vec())
            .with_open_error(TARGET_LOCK_PATH);
        let mut lock = tl(conn, FakeClock::new(now()));
        assert!(matches!(
            lock.is_locked().await,
            Err(HostError::Sftp { .. })
        ));
    }

    #[tokio::test]
    async fn lock_fails_closed_on_generic_read_error_during_reconcile() {
        // Exclusive create loses (file exists) → reconcile loads the lock, which
        // now errors: the whole lock() must propagate, not overwrite blindly.
        let conn = MockConnection::new("h1")
            .with_file(TARGET_LOCK_PATH, b"1700000000:otheruser:99999".to_vec())
            .with_open_error(TARGET_LOCK_PATH);
        let mut lock = tl(conn, FakeClock::new(now()));
        assert!(matches!(lock.lock("").await, Err(HostError::Sftp { .. })));
    }

    #[tokio::test]
    async fn lock_propagates_non_contention_exclusive_create_error() {
        // A non-collision failure of the atomic create (e.g. permission denied)
        // fails closed: it is NOT reconciled as lost contention.
        let conn = MockConnection::new("h1").with_exclusive_write_error(TARGET_LOCK_PATH);
        let mut lock = tl(conn, FakeClock::new(now()));
        assert!(matches!(lock.lock("").await, Err(HostError::Sftp { .. })));
    }

    #[tokio::test]
    async fn lock_adopts_a_lock_whose_create_timed_out() {
        // The create's reply timed out, but the mock's fixture landed our own
        // stamped line server-side (the free path was inserted before the
        // timeout was raised). `lock()` must reconcile this as a success,
        // adopting the loaded (our own) line rather than treating the host as
        // unowned.
        let conn = MockConnection::new("h1").with_exclusive_write_timeout(TARGET_LOCK_PATH);
        let handle = conn.clone();
        let mut lock = tl(conn, FakeClock::new(now()));
        lock.lock("test comment")
            .await
            .expect("adopts the landed lock instead of erroring");
        assert!(lock.is_mine().unwrap());
        // Exactly one exclusive write (the timed-out create) and the read that
        // reconciled it — no redundant re-stamp that could time out again.
        let ops = handle.sftp_ops();
        assert_eq!(
            ops,
            vec![
                crate::connection::MockSftpOp::Write {
                    path: PathBuf::from(TARGET_LOCK_PATH),
                    exclusive: true,
                },
                crate::connection::MockSftpOp::Open(PathBuf::from(TARGET_LOCK_PATH)),
            ]
        );
        assert_eq!(
            handle.file_contents(TARGET_LOCK_PATH).unwrap(),
            format!("1700000000:testuser:{}:test comment", std::process::id()).into_bytes()
        );
    }

    #[tokio::test]
    async fn lock_does_not_adopt_a_foreign_lock_after_a_timeout() {
        // The path was already held by a foreign owner before our create's
        // reply timed out; the fixture's exclusive-create semantics leave that
        // foreign line untouched. Fail-closed: never adopted.
        let conn = MockConnection::new("h1")
            .with_file(TARGET_LOCK_PATH, b"1700000000:alice:4242".to_vec())
            .with_exclusive_write_timeout(TARGET_LOCK_PATH);
        let mut lock = tl(conn, FakeClock::new(now()));
        let err = lock
            .lock("")
            .await
            .expect_err("a foreign lock must never be adopted");
        assert!(matches!(err, HostError::TargetLocked(msg) if msg.contains("alice")));
    }

    #[tokio::test]
    async fn lock_propagates_a_second_timeout() {
        // The timeout-reconciliation pass is one-shot. A very stale foreign
        // lock is present, so the first timed-out create's reconciliation load
        // sees it, reaps it (freeing the retried create's path), and the
        // *retried* create also times out — this second timeout must
        // propagate rather than reconciling again.
        let mut c = reaping_cfg();
        c.lock_wait = 5;
        c.lock_wait_poll = 1;
        let stale = now() - 200_000; // >> reaping_cfg's lock_stale_age (86400)
        let conn = MockConnection::new("h1")
            .with_file(TARGET_LOCK_PATH, format!("{stale}:alice:4242").into_bytes())
            .with_exclusive_write_timeout(TARGET_LOCK_PATH);
        let mut lock = TargetLock::with_clock(Box::new(conn), &c, FakeClock::new(now()));
        let err = lock
            .lock("")
            .await
            .expect_err("a second timeout propagates");
        assert!(matches!(err, HostError::SftpTimeout { .. }));
    }

    #[tokio::test]
    async fn lock_reconcile_retries_atomic_create_never_overwrites_foreign() {
        // A foreign lock that is freed mid-wait must be re-acquired via the
        // atomic exclusive create, never via a blind non-exclusive overwrite.
        // Model "freed": a stale foreign lock is reaped, then the retried create
        // wins. Assert the only writes are exclusive creates + the final owning
        // line — no non-exclusive overwrite of a foreign line.
        let mut c = reaping_cfg();
        c.lock_wait = 5;
        c.lock_wait_poll = 1;
        let stale = now() - 200_000;
        let conn = MockConnection::new("h1").with_file(
            TARGET_LOCK_PATH,
            format!("{stale}:otheruser:99999").into_bytes(),
        );
        let handle = conn.clone();
        let mut lock = TargetLock::with_clock(Box::new(conn), &c, FakeClock::new(now()));
        lock.lock("").await.unwrap();
        // Every Write op for the lockfile was exclusive (atomic create); the
        // foreign line was reaped (Remove), never truncated over.
        let writes: Vec<bool> = handle
            .sftp_ops()
            .into_iter()
            .filter_map(|op| match op {
                crate::connection::MockSftpOp::Write { path, exclusive }
                    if path == std::path::Path::new(TARGET_LOCK_PATH) =>
                {
                    Some(exclusive)
                }
                _ => None,
            })
            .collect();
        assert!(
            writes.iter().all(|&excl| excl),
            "reconcile must retry exclusive create, not overwrite: {writes:?}"
        );
        let contents = String::from_utf8(handle.file_contents(TARGET_LOCK_PATH).unwrap()).unwrap();
        assert!(contents.contains("testuser"));
    }

    #[tokio::test]
    async fn unlock_propagates_non_missing_remove_error() {
        // A permission/transport failure on remove must propagate; we must not
        // pretend the lock was released.
        let mine = format!("1700000000:testuser:{}", std::process::id());
        let conn = MockConnection::new("h1")
            .with_file(TARGET_LOCK_PATH, mine.into_bytes())
            .failing_sftp_remove();
        let mut lock = tl(conn, FakeClock::new(now()));
        assert!(matches!(
            lock.unlock(false).await,
            Err(HostError::Sftp { .. })
        ));
        // In-memory state left intact (still ours) since we did not release it.
        assert!(!lock.current().user.is_empty());
    }

    #[tokio::test]
    async fn unlock_ignores_already_missing_lockfile() {
        // An already-gone lockfile (SftpNotFound) counts as released.
        let mine = format!("1700000000:testuser:{}", std::process::id());
        let conn = MockConnection::new("h1")
            .with_file(TARGET_LOCK_PATH, mine.into_bytes())
            .not_found_sftp_remove();
        let mut lock = tl(conn, FakeClock::new(now()));
        lock.unlock(false).await.unwrap();
        assert!(lock.current().user.is_empty());
    }

    // --- PoolLock -----------------------------------------------------------

    fn pool(conn: MockConnection, rrid: &str) -> TargetLock<FakeClock> {
        TargetLock::pool_with_clock(Box::new(conn), &cfg(), rrid, FakeClock::new(now()))
    }

    #[test]
    fn pool_uses_separate_lockfile() {
        assert_ne!(POOL_LOCK_PATH, TARGET_LOCK_PATH);
        assert_eq!(POOL_LOCK_PATH, "/var/lock/mtui-pool.lock");
    }

    #[test]
    fn rrid_of_parses_pool_comment() {
        assert_eq!(
            pool_rrid_of("mtui pool SUSE:Maintenance:1:2 [alice]"),
            "SUSE:Maintenance:1:2"
        );
    }

    #[test]
    fn rrid_of_non_pool_comment_empty() {
        assert_eq!(pool_rrid_of("testing of something"), "");
        assert_eq!(pool_rrid_of(""), "");
    }

    #[test]
    fn pool_is_mine_same_rrid_ignores_pid() {
        let mut p = pool(MockConnection::new("h1"), "SUSE:Maintenance:1:2");
        p.lock = RemoteLock {
            user: "testuser".into(),
            pid: std::process::id() + 1,
            comment: "mtui pool SUSE:Maintenance:1:2 [alice]".into(),
            ..Default::default()
        };
        assert!(p.is_mine().unwrap());
    }

    #[test]
    fn pool_is_mine_different_rrid_not_mine() {
        let mut p = pool(MockConnection::new("h1"), "SUSE:Maintenance:1:2");
        p.lock = RemoteLock {
            user: "testuser".into(),
            pid: std::process::id(),
            comment: "mtui pool SUSE:Maintenance:9:9 [bob]".into(),
            ..Default::default()
        };
        assert!(!p.is_mine().unwrap());
    }

    #[test]
    fn pool_is_mine_different_user_not_mine() {
        let mut p = pool(MockConnection::new("h1"), "SUSE:Maintenance:1:2");
        p.lock = RemoteLock {
            user: "otheruser".into(),
            comment: "mtui pool SUSE:Maintenance:1:2 [alice]".into(),
            ..Default::default()
        };
        assert!(!p.is_mine().unwrap());
    }

    #[test]
    fn pool_is_mine_no_rrid_falls_back_to_user() {
        let mut p = pool(MockConnection::new("h1"), "");
        p.lock = RemoteLock {
            user: "testuser".into(),
            comment: "mtui pool SUSE:Maintenance:9:9 [bob]".into(),
            ..Default::default()
        };
        assert!(p.is_mine().unwrap());
    }

    #[test]
    fn pool_is_mine_raises_when_not_locked() {
        let p = pool(MockConnection::new("h1"), "SUSE:Maintenance:1:2");
        assert!(p.is_mine().is_err());
    }

    #[tokio::test]
    async fn pool_lock_writes_to_pool_lockfile() {
        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let mut p = pool(conn, "SUSE:Maintenance:1:2");
        p.lock("mtui pool SUSE:Maintenance:1:2 [alice]")
            .await
            .unwrap();
        // The claim is written to the pool file, never the operation-lock file.
        assert!(handle.file_contents(POOL_LOCK_PATH).is_some());
        assert!(handle.file_contents(TARGET_LOCK_PATH).is_none());
        assert_eq!(
            handle.file_contents(POOL_LOCK_PATH).unwrap(),
            format!(
                "1700000000:testuser:{}:mtui pool SUSE:Maintenance:1:2 [alice]",
                std::process::id()
            )
            .into_bytes()
        );
    }

    #[tokio::test]
    async fn pool_unlock_removes_own_claim() {
        let mine = format!(
            "1700000000:testuser:{}:mtui pool SUSE:Maintenance:1:2 [alice]",
            std::process::id()
        );
        let conn = MockConnection::new("h1").with_file(POOL_LOCK_PATH, mine.into_bytes());
        let handle = conn.clone();
        let mut p = pool(conn, "SUSE:Maintenance:1:2");
        p.unlock(false).await.unwrap();
        assert!(handle.file_contents(POOL_LOCK_PATH).is_none());
    }

    /// A released claim must leave no hold behind, or a later reboot's
    /// re-apply writes the claim back.
    #[tokio::test]
    async fn pool_unlock_drops_the_in_memory_hold() {
        let comment = "mtui pool SUSE:Maintenance:1:2 [alice]";
        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let mut p = pool(conn, "SUSE:Maintenance:1:2");
        assert!(p.try_claim(comment).await.unwrap());
        assert_eq!(p.held_comment().as_deref(), Some(comment));
        p.unlock(false).await.unwrap();
        assert_eq!(p.held_comment(), None);

        assert!(p.try_claim(comment).await.unwrap());
        let mut other = handle.clone();
        Connection::sftp_remove(&mut other, Path::new(POOL_LOCK_PATH))
            .await
            .unwrap();
        p.unlock(false).await.unwrap();
        assert_eq!(p.held_comment(), None);
    }

    #[tokio::test]
    async fn pool_unlock_removes_own_claim_from_other_process() {
        // RRID-based ownership: a claim recording our RRID but a *different* PID
        // is still ours (a tester reconnecting from a fresh process).
        let mine = format!(
            "1700000000:testuser:{}:mtui pool SUSE:Maintenance:1:2 [alice]",
            std::process::id() + 1
        );
        let conn = MockConnection::new("h1").with_file(POOL_LOCK_PATH, mine.into_bytes());
        let handle = conn.clone();
        let mut p = pool(conn, "SUSE:Maintenance:1:2");
        p.unlock(false).await.unwrap();
        assert!(handle.file_contents(POOL_LOCK_PATH).is_none());
    }

    #[tokio::test]
    async fn pool_unlock_refuses_foreign_claim_without_force() {
        let foreign = b"1700000000:otheruser:99:mtui pool SUSE:Maintenance:9:9 [bob]".to_vec();
        let conn = MockConnection::new("h1").with_file(POOL_LOCK_PATH, foreign);
        let handle = conn.clone();
        let mut p = pool(conn, "SUSE:Maintenance:1:2");
        let err = p.unlock(false).await.unwrap_err();
        assert!(matches!(err, HostError::TargetLocked(_)));
        // The foreign claim is left in place.
        assert!(handle.file_contents(POOL_LOCK_PATH).is_some());
    }

    #[tokio::test]
    async fn pool_unlock_force_removes_foreign_claim() {
        let foreign = b"1700000000:otheruser:99:mtui pool SUSE:Maintenance:9:9 [bob]".to_vec();
        let conn = MockConnection::new("h1").with_file(POOL_LOCK_PATH, foreign);
        let handle = conn.clone();
        let mut p = pool(conn, "SUSE:Maintenance:1:2");
        p.unlock(true).await.unwrap();
        assert!(handle.file_contents(POOL_LOCK_PATH).is_none());
    }

    #[tokio::test]
    async fn pool_unlock_noop_when_unclaimed() {
        let mut p = pool(MockConnection::new("h1"), "SUSE:Maintenance:1:2");
        p.unlock(false).await.unwrap(); // must not raise
    }

    #[tokio::test]
    async fn pool_unlock_propagates_non_missing_remove_error() {
        // Fail-closed: a non-gone removal error must propagate and not mark the
        // claim released.
        let mine = format!(
            "1700000000:testuser:{}:mtui pool SUSE:Maintenance:1:2 [alice]",
            std::process::id()
        );
        let conn = MockConnection::new("h1")
            .with_file(POOL_LOCK_PATH, mine.into_bytes())
            .failing_sftp_remove();
        let mut p = pool(conn, "SUSE:Maintenance:1:2");
        assert!(matches!(p.unlock(false).await, Err(HostError::Sftp { .. })));
    }

    #[tokio::test]
    async fn pool_unlock_ignores_already_missing_lockfile() {
        let mine = format!(
            "1700000000:testuser:{}:mtui pool SUSE:Maintenance:1:2 [alice]",
            std::process::id()
        );
        let conn = MockConnection::new("h1")
            .with_file(POOL_LOCK_PATH, mine.into_bytes())
            .not_found_sftp_remove();
        let mut p = pool(conn, "SUSE:Maintenance:1:2");
        p.unlock(false).await.unwrap(); // already gone → released
    }

    #[tokio::test]
    async fn pool_try_claim_succeeds_on_free_host() {
        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let mut p = pool(conn, "SUSE:Maintenance:1:2");
        assert!(
            p.try_claim("mtui pool SUSE:Maintenance:1:2 [alice]")
                .await
                .unwrap()
        );
        assert!(handle.file_contents(POOL_LOCK_PATH).is_some());
    }

    #[tokio::test]
    async fn pool_try_claim_returns_false_on_foreign_claim() {
        let foreign = b"1700000000:otheruser:99:mtui pool SUSE:Maintenance:9:9 [bob]".to_vec();
        let conn = MockConnection::new("h1").with_file(POOL_LOCK_PATH, foreign);
        let mut p = pool(conn, "SUSE:Maintenance:1:2");
        assert!(
            !p.try_claim("mtui pool SUSE:Maintenance:1:2 [alice]")
                .await
                .unwrap()
        );
    }

    /// A pool claim built from `conn`+`rrid` with an explicit `[lock]` `config`
    /// (so reaping knobs can be toggled per test).
    fn pool_with_cfg(conn: MockConnection, rrid: &str, config: &Config) -> TargetLock<FakeClock> {
        TargetLock::pool_with_clock(Box::new(conn), config, rrid, FakeClock::new(now()))
    }

    #[tokio::test]
    async fn pool_try_claim_reaps_stale_foreign_claim() {
        // A foreign pool claim older than pool_stale_age is force-reaped, then
        // re-claimed for us — the only automatic recovery for a claim orphaned by
        // an uncatchable exit (RRID ownership means the dead PID never frees it).
        let stale = now() - 200_000; // >> default pool_stale_age (86400)
        let foreign =
            format!("{stale}:otheruser:99:mtui pool SUSE:Maintenance:9:9 [bob]").into_bytes();
        let conn = MockConnection::new("h1").with_file(POOL_LOCK_PATH, foreign);
        let handle = conn.clone();
        let mut p = pool(conn, "SUSE:Maintenance:1:2");
        assert!(
            p.try_claim("mtui pool SUSE:Maintenance:1:2 [alice]")
                .await
                .unwrap(),
            "a stale foreign claim must be reaped and re-claimed"
        );
        // The reap removed the pool lockfile, and we then wrote our own claim.
        let contents = String::from_utf8(handle.file_contents(POOL_LOCK_PATH).unwrap()).unwrap();
        assert!(contents.contains("SUSE:Maintenance:1:2"));
    }

    #[tokio::test]
    async fn pool_try_claim_does_not_reap_fresh_foreign_claim() {
        // A foreign claim younger than pool_stale_age is left alone and refused.
        let fresh = now() - 10; // well under the 86400 default
        let foreign =
            format!("{fresh}:otheruser:99:mtui pool SUSE:Maintenance:9:9 [bob]").into_bytes();
        let conn = MockConnection::new("h1").with_file(POOL_LOCK_PATH, foreign);
        let mut p = pool(conn, "SUSE:Maintenance:1:2");
        assert!(
            !p.try_claim("mtui pool SUSE:Maintenance:1:2 [alice]")
                .await
                .unwrap(),
            "a fresh foreign claim must not be reaped"
        );
    }

    #[tokio::test]
    async fn pool_try_claim_respects_reaping_disabled() {
        // With pool_reap_stale=false (or pool_stale_age=0) even an ancient foreign
        // claim is left in place and the claim is refused.
        let stale = now() - 200_000;
        let foreign =
            format!("{stale}:otheruser:99:mtui pool SUSE:Maintenance:9:9 [bob]").into_bytes();

        let mut disabled = cfg();
        disabled.pool_reap_stale = false;
        let conn = MockConnection::new("h1").with_file(POOL_LOCK_PATH, foreign.clone());
        let mut p = pool_with_cfg(conn, "SUSE:Maintenance:1:2", &disabled);
        assert!(
            !p.try_claim("mtui pool SUSE:Maintenance:1:2 [alice]")
                .await
                .unwrap(),
            "pool_reap_stale=false must not reap"
        );

        let mut zero_age = cfg();
        zero_age.pool_stale_age = 0;
        let conn = MockConnection::new("h1").with_file(POOL_LOCK_PATH, foreign);
        let mut p = pool_with_cfg(conn, "SUSE:Maintenance:1:2", &zero_age);
        assert!(
            !p.try_claim("mtui pool SUSE:Maintenance:1:2 [alice]")
                .await
                .unwrap(),
            "pool_stale_age=0 must disable reaping"
        );
    }

    #[tokio::test]
    async fn pool_reap_if_stale_returns_false_for_fresh_claim() {
        let fresh = now() - 10;
        let foreign =
            format!("{fresh}:otheruser:99:mtui pool SUSE:Maintenance:9:9 [bob]").into_bytes();
        let conn = MockConnection::new("h1").with_file(POOL_LOCK_PATH, foreign);
        let mut p = pool(conn, "SUSE:Maintenance:1:2");
        assert!(!p.reap_if_stale().await.unwrap());
    }

    #[tokio::test]
    async fn pool_set_rrid_updates_ownership_identity() {
        let mut p = pool(MockConnection::new("h1"), "");
        p.set_rrid("SUSE:Maintenance:1:2");
        p.lock = RemoteLock {
            user: "testuser".into(),
            comment: "mtui pool SUSE:Maintenance:1:2 [alice]".into(),
            ..Default::default()
        };
        assert!(p.is_mine().unwrap());
    }

    const POOL_COMMENT: &str = "mtui pool SUSE:Maintenance:1:2 [new owner]";

    fn pool_line(user: &str, pid: u32, rrid: &str) -> Vec<u8> {
        format!("{}:{user}:{pid}:mtui pool {rrid} [previous owner]", now()).into_bytes()
    }

    fn pool_writes(handle: &MockConnection) -> Vec<(PathBuf, bool)> {
        handle
            .sftp_ops()
            .into_iter()
            .filter_map(|op| match op {
                crate::connection::MockSftpOp::Write { path, exclusive } => Some((path, exclusive)),
                _ => None,
            })
            .collect()
    }

    fn pool_removes(handle: &MockConnection) -> usize {
        removes(handle, POOL_LOCK_PATH)
    }

    #[tokio::test]
    async fn pool_reacquire_same_rrid_other_pid() {
        let other_pid = std::process::id() + 1;
        assert_ne!(other_pid, std::process::id());
        let original = pool_line("testuser", other_pid, "SUSE:Maintenance:1:2");
        let conn = MockConnection::new("h1").with_file(POOL_LOCK_PATH, original.clone());
        let handle = conn.clone();
        let mut p = pool(conn, "SUSE:Maintenance:1:2");

        assert!(p.try_claim(POOL_COMMENT).await.unwrap());

        assert!(p.snapshot().await.unwrap().is_mine);
        assert_eq!(handle.file_contents(POOL_LOCK_PATH).unwrap(), original);
        assert_eq!(pool_removes(&handle), 0);
        assert!(
            pool_writes(&handle).iter().all(|(_, excl)| *excl),
            "adoption must not rewrite the claim"
        );
    }

    /// Asserts a refused/adopted claim left `original` untouched with no
    /// removal and no truncating write.
    fn assert_pool_line_untouched(handle: &MockConnection, original: &[u8]) {
        assert_eq!(handle.file_contents(POOL_LOCK_PATH).unwrap(), original);
        assert_eq!(pool_removes(handle), 0);
        assert!(pool_writes(handle).iter().all(|(_, excl)| *excl));
    }

    #[tokio::test]
    async fn pool_reacquire_same_pid_adopts_identical_bytes() {
        let original = pool_line("testuser", std::process::id(), "SUSE:Maintenance:1:2");
        let conn = MockConnection::new("h1").with_file(POOL_LOCK_PATH, original.clone());
        let handle = conn.clone();
        let mut p = pool(conn, "SUSE:Maintenance:1:2");

        assert!(p.try_claim(POOL_COMMENT).await.unwrap());

        assert_pool_line_untouched(&handle, &original);
    }

    #[tokio::test]
    async fn pool_reacquire_refuses_other_rrid_even_with_same_pid() {
        let original = pool_line("testuser", std::process::id(), "SUSE:Maintenance:9:9");
        let conn = MockConnection::new("h1").with_file(POOL_LOCK_PATH, original.clone());
        let handle = conn.clone();
        let mut p = pool(conn, "SUSE:Maintenance:1:2");

        assert!(!p.try_claim(POOL_COMMENT).await.unwrap());

        assert_pool_line_untouched(&handle, &original);
    }

    #[tokio::test]
    async fn pool_reacquire_refuses_other_user_with_same_rrid() {
        let original = pool_line("otheruser", std::process::id(), "SUSE:Maintenance:1:2");
        let conn = MockConnection::new("h1").with_file(POOL_LOCK_PATH, original.clone());
        let handle = conn.clone();
        let mut p = pool(conn, "SUSE:Maintenance:1:2");

        assert!(!p.try_claim(POOL_COMMENT).await.unwrap());

        assert_pool_line_untouched(&handle, &original);
    }

    #[tokio::test]
    async fn pool_reacquire_without_session_rrid_matches_on_user_alone() {
        let original = pool_line("testuser", std::process::id() + 1, "SUSE:Maintenance:9:9");
        let conn = MockConnection::new("h1").with_file(POOL_LOCK_PATH, original.clone());
        let handle = conn.clone();
        let mut p = pool(conn, "");

        assert!(p.try_claim(POOL_COMMENT).await.unwrap());

        assert_pool_line_untouched(&handle, &original);
    }

    #[tokio::test]
    async fn pool_reacquire_free_host_is_an_exclusive_create_with_the_stamp() {
        let conn = MockConnection::new("h1");
        let handle = conn.clone();
        let mut p = pool(conn, "SUSE:Maintenance:1:2");

        assert!(p.try_claim(POOL_COMMENT).await.unwrap());

        assert_eq!(
            handle.file_contents(POOL_LOCK_PATH).unwrap(),
            format!("{}:testuser:{}:{POOL_COMMENT}", now(), std::process::id()).into_bytes()
        );
        assert_eq!(
            pool_writes(&handle),
            vec![(PathBuf::from(POOL_LOCK_PATH), true)]
        );
    }

    #[tokio::test]
    async fn pool_reacquire_reaps_a_stale_foreign_claim_then_creates_exclusively() {
        let stale = now() - 200_000;
        let conn = MockConnection::new("h1").with_file(
            POOL_LOCK_PATH,
            format!("{stale}:otheruser:99:mtui pool SUSE:Maintenance:9:9 [bob]").into_bytes(),
        );
        let handle = conn.clone();
        let mut p = pool(conn, "SUSE:Maintenance:1:2");

        p.lock(POOL_COMMENT).await.unwrap();

        assert_eq!(pool_removes(&handle), 1);
        assert!(pool_writes(&handle).iter().all(|(_, excl)| *excl));
        assert_eq!(
            handle.file_contents(POOL_LOCK_PATH).unwrap(),
            format!("{}:testuser:{}:{POOL_COMMENT}", now(), std::process::id()).into_bytes()
        );
    }

    #[tokio::test]
    async fn pool_reacquire_does_not_reap_a_fresh_claim_for_having_a_dead_pid() {
        let original = pool_line("testuser", 4_000_000_000, "SUSE:Maintenance:9:9");
        let conn = MockConnection::new("h1").with_file(POOL_LOCK_PATH, original.clone());
        let handle = conn.clone();
        let mut p = pool(conn, "SUSE:Maintenance:1:2");

        assert!(matches!(
            p.lock(POOL_COMMENT).await,
            Err(HostError::TargetLocked(_))
        ));

        assert_pool_line_untouched(&handle, &original);
    }

    /// Forwards to a [`MockConnection`], planting `foreign` right before the
    /// first exclusive write and logging every write/remove it forwards.
    /// `on_mtime` is planted the same way, right before the first mtime read.
    type LandOnOpen = (u32, Option<Vec<u8>>);

    #[derive(Clone)]
    struct RacingConnection {
        inner: MockConnection,
        foreign: Arc<Mutex<Option<Vec<u8>>>>,
        on_mtime: Arc<Mutex<Option<Vec<u8>>>>,
        /// `(n, line)`: the first `n` opens see the file as it is, the next one
        /// finds `line` written (or, for `None`, the file removed), as a
        /// claimant's WRITE landing after its OPEN.
        land_on_open: Arc<Mutex<Option<LandOnOpen>>>,
        forwarded_writes: Arc<Mutex<Vec<bool>>>,
        forwarded_removes: Arc<Mutex<usize>>,
    }

    #[async_trait::async_trait]
    impl Connection for RacingConnection {
        fn hostname(&self) -> &str {
            self.inner.hostname()
        }
        fn clone_box(&self) -> Box<dyn Connection> {
            Box::new(self.clone())
        }
        async fn run(&mut self, command: &str) -> Result<mtui_types::hostlog::CommandLog> {
            self.inner.run(command).await
        }
        fn is_active(&self) -> bool {
            self.inner.is_active()
        }
        fn set_command_timeout(&mut self, timeout: crate::connection::CommandTimeout) {
            self.inner.set_command_timeout(timeout)
        }
        async fn close(&mut self) -> Result<()> {
            self.inner.close().await
        }
        async fn reconnect(&mut self, retry: usize, backoff: bool) -> Result<()> {
            self.inner.reconnect(retry, backoff).await
        }
        async fn fire_and_forget(&mut self, command: &str) -> Result<()> {
            self.inner.fire_and_forget(command).await
        }
        async fn sftp_put(
            &mut self,
            local: &std::path::Path,
            remote: &std::path::Path,
        ) -> Result<()> {
            self.inner.sftp_put(local, remote).await
        }
        async fn sftp_put_bytes(&mut self, data: &[u8], remote: &std::path::Path) -> Result<()> {
            self.inner.sftp_put_bytes(data, remote).await
        }
        async fn sftp_get(
            &mut self,
            remote: &std::path::Path,
            local: &std::path::Path,
        ) -> Result<()> {
            self.inner.sftp_get(remote, local).await
        }
        async fn sftp_get_folder(
            &mut self,
            remote: &std::path::Path,
            local: &std::path::Path,
        ) -> Result<()> {
            self.inner.sftp_get_folder(remote, local).await
        }
        async fn sftp_open(&mut self, path: &std::path::Path) -> Result<Vec<u8>> {
            let landed = {
                let mut pending = self.land_on_open.lock().unwrap();
                match pending.as_mut() {
                    Some((n, _)) if *n > 0 => {
                        *n -= 1;
                        None
                    }
                    Some(_) => pending.take().map(|(_, line)| line),
                    None => None,
                }
            };
            if let Some(line) = landed {
                match line {
                    Some(line) => self.inner.clone().sftp_write(path, &line, false).await?,
                    None => self.inner.clone().sftp_remove(path).await?,
                }
            }
            self.inner.sftp_open(path).await
        }
        async fn sftp_read_capped(
            &mut self,
            path: &std::path::Path,
            max_bytes: usize,
        ) -> Result<crate::connection::SftpRead> {
            self.inner.sftp_read_capped(path, max_bytes).await
        }
        async fn sftp_write(
            &mut self,
            path: &std::path::Path,
            data: &[u8],
            exclusive: bool,
        ) -> Result<()> {
            // A reap of the path comes first, under its mutex.
            let free = self.inner.file_contents(path).is_none();
            let planted = if exclusive && free && !path.ends_with("mtui.lock.reap") {
                self.foreign.lock().unwrap().take()
            } else {
                None
            };
            if let Some(foreign) = planted {
                self.inner.clone().sftp_write(path, &foreign, false).await?;
            }
            self.forwarded_writes.lock().unwrap().push(exclusive);
            self.inner.sftp_write(path, data, exclusive).await
        }
        async fn sftp_append(&mut self, path: &std::path::Path, data: &[u8]) -> Result<()> {
            self.inner.sftp_append(path, data).await
        }
        async fn sftp_remove(&mut self, path: &std::path::Path) -> Result<()> {
            // The reap mutex's release is not a lock removal.
            if path.extension().is_none_or(|ext| ext != "reap") {
                *self.forwarded_removes.lock().unwrap() += 1;
            }
            self.inner.sftp_remove(path).await
        }
        async fn sftp_mtime(&mut self, path: &std::path::Path) -> Result<Option<u64>> {
            let planted = self.on_mtime.lock().unwrap().take();
            if let Some(content) = planted {
                self.inner.clone().sftp_write(path, &content, false).await?;
            }
            self.inner.sftp_mtime(path).await
        }
        async fn sftp_session(&mut self) -> Result<Box<dyn crate::connection::SftpSession + '_>> {
            self.inner.sftp_session().await
        }
        #[cfg(feature = "shell")]
        async fn shell(
            &mut self,
            cols: u32,
            rows: u32,
        ) -> Result<Box<dyn crate::connection::ShellChannel>> {
            self.inner.shell(cols, rows).await
        }
    }

    #[tokio::test]
    async fn pool_reacquire_never_overwrites_a_claim_that_appears_after_the_precheck() {
        let foreign = pool_line("otheruser", 99, "SUSE:Maintenance:9:9");
        let inner = MockConnection::new("h1");
        let handle = inner.clone();
        let racing = RacingConnection {
            inner,
            foreign: Arc::new(Mutex::new(Some(foreign.clone()))),
            on_mtime: Arc::default(),
            land_on_open: Arc::default(),
            forwarded_writes: Arc::default(),
            forwarded_removes: Arc::default(),
        };
        let writes = racing.forwarded_writes.clone();
        let removes = racing.forwarded_removes.clone();
        let mut p = TargetLock::pool_with_clock(
            Box::new(racing),
            &cfg(),
            "SUSE:Maintenance:1:2",
            FakeClock::new(now()),
        );

        assert!(!p.try_claim(POOL_COMMENT).await.unwrap());

        assert_eq!(handle.file_contents(POOL_LOCK_PATH).unwrap(), foreign);
        assert_eq!(*writes.lock().unwrap(), vec![true]);
        assert_eq!(*removes.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn pool_reacquire_adopts_a_create_whose_reply_timed_out_exactly_once() {
        let conn = MockConnection::new("h1").with_exclusive_write_timeout(POOL_LOCK_PATH);
        let handle = conn.clone();
        let mut p = pool(conn, "SUSE:Maintenance:1:2");

        p.lock(POOL_COMMENT).await.unwrap();

        assert!(p.snapshot().await.unwrap().is_mine);
        assert_eq!(
            handle.sftp_ops()[..2],
            [
                crate::connection::MockSftpOp::Write {
                    path: PathBuf::from(POOL_LOCK_PATH),
                    exclusive: true,
                },
                crate::connection::MockSftpOp::Open(PathBuf::from(POOL_LOCK_PATH)),
            ]
        );
        assert_eq!(pool_writes(&handle).len(), 1);
        assert_eq!(
            handle.file_contents(POOL_LOCK_PATH).unwrap(),
            format!("{}:testuser:{}:{POOL_COMMENT}", now(), std::process::id()).into_bytes()
        );
    }

    #[tokio::test]
    async fn pool_reacquire_does_not_adopt_a_foreign_claim_after_a_timeout() {
        let original = pool_line("otheruser", 99, "SUSE:Maintenance:9:9");
        let conn = MockConnection::new("h1")
            .with_file(POOL_LOCK_PATH, original.clone())
            .with_exclusive_write_timeout(POOL_LOCK_PATH);
        let handle = conn.clone();
        let mut p = pool(conn, "SUSE:Maintenance:1:2");

        assert!(matches!(
            p.lock(POOL_COMMENT).await,
            Err(HostError::TargetLocked(msg)) if msg.contains("otheruser")
        ));

        assert_pool_line_untouched(&handle, &original);
    }

    #[tokio::test]
    async fn pool_reacquire_propagates_an_unreadable_claim() {
        let conn = MockConnection::new("h1")
            .with_file(
                POOL_LOCK_PATH,
                pool_line("testuser", 1, "SUSE:Maintenance:1:2"),
            )
            .with_open_error(POOL_LOCK_PATH);
        let mut p = pool(conn, "SUSE:Maintenance:1:2");

        assert!(matches!(
            p.lock(POOL_COMMENT).await,
            Err(HostError::Sftp { .. })
        ));
    }

    #[tokio::test]
    async fn pool_reacquire_propagates_a_second_create_timeout() {
        let stale = now() - 200_000;
        let conn = MockConnection::new("h1")
            .with_file(
                POOL_LOCK_PATH,
                format!("{stale}:otheruser:99:mtui pool SUSE:Maintenance:9:9 [bob]").into_bytes(),
            )
            .with_exclusive_write_timeout(POOL_LOCK_PATH);
        let mut p = pool(conn, "SUSE:Maintenance:1:2");

        assert!(matches!(
            p.lock(POOL_COMMENT).await,
            Err(HostError::SftpTimeout { .. })
        ));
    }
    // --- invalid lock files -------------------------------------------------

    /// Content that must never read as free: empty, whitespace-only, wrong
    /// field count, a non-numeric pid, no user, not UTF-8.
    const INVALID_CONTENTS: [&[u8]; 9] = [
        b"",
        b"  \n\t\n",
        b"\n",
        b"just some text",
        b"1700000000:alice",
        b"1700000000:alice:notapid",
        b"1700000000::4242",
        b"\xff\xfe\xfd",
        b"1700000000:alice:4242:note-\xe9",
    ];

    const VALID_FOREIGN: &[u8] = b"1700000000:otheruser:4242:busy";

    fn creates(handle: &MockConnection, path: &str) -> usize {
        handle
            .sftp_ops()
            .into_iter()
            .filter(|op| {
                matches!(op, crate::connection::MockSftpOp::Write { path: p, exclusive: true }
                    if p == std::path::Path::new(path))
            })
            .count()
    }

    /// How many times `path` was removed under its reap mutex: a reap through
    /// `remove_judged`.
    fn reaps(handle: &MockConnection, path: &str) -> usize {
        let mutex = PathBuf::from(format!("{path}.reap"));
        let ops = handle.sftp_ops();
        let mut held = false;
        let mut reaps = 0;
        for op in &ops {
            match op {
                crate::connection::MockSftpOp::Write {
                    path: p,
                    exclusive: true,
                } if *p == mutex => {
                    held = true;
                }
                crate::connection::MockSftpOp::Remove(p) if *p == mutex => held = false,
                crate::connection::MockSftpOp::Remove(p)
                    if held && p == std::path::Path::new(path) =>
                {
                    reaps += 1;
                }
                _ => {}
            }
        }
        reaps
    }

    fn removes(handle: &MockConnection, path: &str) -> usize {
        handle
            .sftp_ops()
            .into_iter()
            .filter(|op| {
                matches!(op, crate::connection::MockSftpOp::Remove(p)
                    if p == std::path::Path::new(path))
            })
            .count()
    }

    fn assert_invalid(err: HostError, path: &str) {
        match err {
            HostError::InvalidLockFile {
                host,
                path: p,
                remedy,
            } => {
                assert_eq!(host, "h1");
                assert_eq!(p, path);
                assert!(remedy.contains("--force"), "{remedy}");
            }
            other => panic!("expected InvalidLockFile, got {other:?}"),
        }
    }

    /// `(remote mtime, whether the stale policy reaps)` against the default
    /// 24 h stale age at [`now`].
    fn mtime_cases() -> [(Option<u64>, bool); 5] {
        [
            (Some(now() - 86_401), true),
            (Some(now() - 86_400), false),
            (Some(now() - 60), false),
            (Some(now() + 60), false),
            (None, false),
        ]
    }

    fn with_mtime(conn: MockConnection, path: &str, mtime: Option<u64>) -> MockConnection {
        match mtime {
            Some(m) => conn.with_mtime(path, m),
            None => conn,
        }
    }

    #[test]
    fn a_bad_pid_is_shown_escaped_and_bounded() {
        // A line break, CSI, OSC, C1 CSI and a bidi override: 19 characters.
        let hostile = "a\nb\u{1b}[2J\u{1b}]0;t\u{7}\u{9b}31m\u{202e}f";
        let escaped = r"a\nb\u{1b}[2J\u{1b}]0;t\u{7}\u{9b}31m\u{202e}f";
        for (pid, shown) in [
            // The widest escape there is, then a bidi control and an ESC.
            (
                "\u{10ffff}".repeat(100),
                format!("\"{}\"…[truncated]", r"\u{10ffff}".repeat(24)),
            ),
            (
                "\u{202e}".repeat(100),
                format!("\"{}\"…[truncated]", r"\u{202e}".repeat(24)),
            ),
            (
                "\u{1b}".repeat(100),
                format!("\"{}\"…[truncated]", r"\u{1b}".repeat(24)),
            ),
            (
                format!("{hostile}{}", "x".repeat(5)),
                format!("\"{escaped}{}\"", "x".repeat(5)),
            ),
            (
                format!("{hostile}{}", "x".repeat(6)),
                format!("\"{escaped}{}\"…[truncated]", "x".repeat(5)),
            ),
            ("12a".to_owned(), "\"12a\"".to_owned()),
        ] {
            let err = RemoteLock::from_lockfile(&format!("1700000000:alice:{pid}")).unwrap_err();
            let reason = format!("got weird format in lockfile: bad pid {shown}");
            let shown = err.to_string();
            let HostError::Sftp { reason: kept, .. } = err else {
                panic!("{err:?}");
            };
            assert_eq!((shown, kept), (format!("sftp error on : {reason}"), reason));
        }
    }

    #[test]
    fn from_lockfile_rejects_what_is_not_a_lock_line() {
        for bad in [
            "",
            "   ",
            "1700000000:alice",
            "1:alice:x",
            "1700000000::4242",
        ] {
            assert!(RemoteLock::from_lockfile(bad).is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn an_invalid_op_lock_is_locked_and_reported_invalid() {
        for content in INVALID_CONTENTS {
            let conn = MockConnection::new("h1").with_file(TARGET_LOCK_PATH, content.to_vec());
            let mut lock = tl(conn, FakeClock::new(now()));
            assert!(lock.is_locked().await.unwrap(), "{content:?}");
            let snap = lock.snapshot().await.unwrap();
            assert!(snap.invalid, "{content:?}");
            assert!(!snap.is_mine, "{content:?}");
            assert!(snap.locked_by.is_empty(), "{content:?}");
        }
    }

    #[tokio::test]
    async fn a_missing_or_valid_op_lock_is_not_invalid() {
        let mut lock = tl(MockConnection::new("h1"), FakeClock::new(now()));
        assert!(!lock.is_locked().await.unwrap());
        assert!(!lock.snapshot().await.unwrap().invalid);
        let conn = MockConnection::new("h1").with_file(TARGET_LOCK_PATH, VALID_FOREIGN.to_vec());
        let mut lock = tl(conn, FakeClock::new(now()));
        assert!(lock.is_locked().await.unwrap());
        assert!(!lock.snapshot().await.unwrap().invalid);
    }

    #[tokio::test]
    async fn an_invalid_op_lock_refuses_a_claim_after_one_create() {
        for content in INVALID_CONTENTS {
            let conn = MockConnection::new("h1").with_file(TARGET_LOCK_PATH, content.to_vec());
            let handle = conn.clone();
            let mut lock = tl(conn, FakeClock::new(now()));

            let err = lock.lock("").await.unwrap_err();

            assert_invalid(err, TARGET_LOCK_PATH);
            assert_eq!(creates(&handle, TARGET_LOCK_PATH), 1, "{content:?}");
            assert_eq!(handle.file_contents(TARGET_LOCK_PATH).unwrap(), content);
            assert_eq!(removes(&handle, TARGET_LOCK_PATH), 0);
            assert!(!lock.holds());
        }
    }

    #[tokio::test]
    async fn an_invalid_op_lock_fails_try_claim_without_writing() {
        for content in INVALID_CONTENTS {
            let conn = MockConnection::new("h1").with_file(TARGET_LOCK_PATH, content.to_vec());
            let handle = conn.clone();
            let mut lock = reaping_lock(conn);

            let err = lock.try_claim("").await.unwrap_err();

            assert_invalid(err, TARGET_LOCK_PATH);
            assert_eq!(creates(&handle, TARGET_LOCK_PATH), 0, "{content:?}");
            assert_eq!(handle.file_contents(TARGET_LOCK_PATH).unwrap(), content);
        }
    }

    #[tokio::test]
    async fn a_valid_foreign_op_lock_still_reads_as_contended_not_invalid() {
        let conn = MockConnection::new("h1").with_file(TARGET_LOCK_PATH, VALID_FOREIGN.to_vec());
        let handle = conn.clone();
        let mut lock = reaping_lock(conn);
        assert!(matches!(
            lock.lock("").await,
            Err(HostError::TargetLocked(_))
        ));
        assert!(!lock.try_claim("").await.unwrap());
        assert!(matches!(
            lock.unlock(false).await,
            Err(HostError::TargetLocked(_))
        ));
        assert_eq!(
            handle.file_contents(TARGET_LOCK_PATH).unwrap(),
            VALID_FOREIGN
        );
    }

    #[tokio::test]
    async fn a_plain_unlock_leaves_an_invalid_op_lock_alone() {
        for content in INVALID_CONTENTS {
            let conn = MockConnection::new("h1").with_file(TARGET_LOCK_PATH, content.to_vec());
            let handle = conn.clone();
            let mut lock = tl(conn, FakeClock::new(now()));

            let err = lock.unlock(false).await.unwrap_err();

            assert_invalid(err, TARGET_LOCK_PATH);
            assert_eq!(handle.file_contents(TARGET_LOCK_PATH).unwrap(), content);
            assert_eq!(removes(&handle, TARGET_LOCK_PATH), 0);
        }
    }

    #[tokio::test]
    async fn a_forced_unlock_removes_an_invalid_op_lock_and_the_host_can_then_be_claimed() {
        for content in INVALID_CONTENTS {
            let conn = MockConnection::new("h1").with_file(TARGET_LOCK_PATH, content.to_vec());
            let handle = conn.clone();
            let mut lock = tl(conn, FakeClock::new(now()));

            lock.unlock(true).await.unwrap();

            assert!(
                handle.file_contents(TARGET_LOCK_PATH).is_none(),
                "{content:?}"
            );
            assert!(!lock.is_invalid());
            assert!(!lock.is_locked().await.unwrap());
            lock.lock("").await.unwrap();
            assert!(lock.holds());
        }
    }

    #[tokio::test]
    async fn an_old_invalid_op_lock_is_reaped_by_its_modification_time() {
        for content in INVALID_CONTENTS {
            for (mtime, reaped) in mtime_cases() {
                let conn = with_mtime(
                    MockConnection::new("h1").with_file(TARGET_LOCK_PATH, content.to_vec()),
                    TARGET_LOCK_PATH,
                    mtime,
                );
                let handle = conn.clone();
                let mut lock = reaping_lock(conn);

                assert_eq!(
                    lock.reap_if_stale().await.unwrap(),
                    reaped,
                    "{content:?} mtime {mtime:?}"
                );

                assert_eq!(
                    handle.file_contents(TARGET_LOCK_PATH).is_none(),
                    reaped,
                    "{content:?} mtime {mtime:?}"
                );
                assert_eq!(lock.is_invalid(), !reaped, "{content:?} mtime {mtime:?}");
            }
        }
    }

    #[tokio::test]
    async fn the_age_of_an_invalid_lock_is_its_mtime_age_and_unknown_without_one() {
        for (mtime, age) in [
            (Some(now() - 3600), Some(3600)),
            (Some(now()), Some(0)),
            (Some(now() + 60), None),
            (None, None),
        ] {
            let conn = with_mtime(
                MockConnection::new("h1").with_file(TARGET_LOCK_PATH, Vec::new()),
                TARGET_LOCK_PATH,
                mtime,
            );
            let mut lock = reaping_lock(conn);
            assert_eq!(lock.age_seconds().await.unwrap(), age, "mtime {mtime:?}");
        }
    }

    #[tokio::test]
    async fn the_stale_policy_switches_still_gate_an_invalid_op_lock() {
        let old = Some(now() - 200_000);
        let mut off = reaping_cfg();
        off.lock_reap_stale = false;
        let mut zero = reaping_cfg();
        zero.lock_stale_age = 0;
        for c in [off, zero] {
            let conn = with_mtime(
                MockConnection::new("h1").with_file(TARGET_LOCK_PATH, Vec::new()),
                TARGET_LOCK_PATH,
                old,
            );
            let handle = conn.clone();
            let mut lock = TargetLock::with_clock(Box::new(conn), &c, FakeClock::new(now()));
            assert!(!lock.reap_if_stale().await.unwrap());
            assert!(handle.file_contents(TARGET_LOCK_PATH).is_some());
        }
    }

    #[tokio::test]
    async fn a_valid_op_lock_is_never_reaped_by_its_modification_time() {
        let fresh = now() - 60;
        let conn = MockConnection::new("h1")
            .with_file(
                TARGET_LOCK_PATH,
                format!("{fresh}:otheruser:99999").into_bytes(),
            )
            .with_mtime(TARGET_LOCK_PATH, now() - 200_000);
        let handle = conn.clone();
        let mut lock = reaping_lock(conn);
        assert!(!lock.reap_if_stale().await.unwrap());
        assert!(handle.file_contents(TARGET_LOCK_PATH).is_some());
    }

    #[tokio::test]
    async fn a_failed_remove_of_a_stale_invalid_lock_propagates_and_keeps_it_invalid() {
        let conn = MockConnection::new("h1")
            .with_file(TARGET_LOCK_PATH, Vec::new())
            .with_file(POOL_LOCK_PATH, Vec::new())
            .with_mtime(TARGET_LOCK_PATH, now() - 200_000)
            .with_mtime(POOL_LOCK_PATH, now() - 200_000)
            .failing_sftp_remove();
        let mut lock = reaping_lock(conn.clone());
        let mut p = pool(conn, "SUSE:Maintenance:1:2");

        assert!(matches!(
            lock.reap_if_stale().await,
            Err(HostError::Sftp { .. })
        ));
        assert!(matches!(
            p.reap_if_stale().await,
            Err(HostError::Sftp { .. })
        ));
        assert!(lock.is_invalid());
        assert!(p.invalid);
    }

    #[tokio::test]
    async fn the_op_reap_keeps_a_lock_that_became_valid_before_the_remove() {
        let racing = RacingConnection {
            inner: MockConnection::new("h1")
                .with_file(TARGET_LOCK_PATH, Vec::new())
                .with_mtime(TARGET_LOCK_PATH, now() - 200_000),
            foreign: Arc::default(),
            on_mtime: Arc::new(Mutex::new(Some(VALID_FOREIGN.to_vec()))),
            land_on_open: Arc::default(),
            forwarded_writes: Arc::default(),
            forwarded_removes: Arc::default(),
        };
        let handle = racing.inner.clone();
        let removes = racing.forwarded_removes.clone();
        let mut lock =
            TargetLock::with_clock(Box::new(racing), &reaping_cfg(), FakeClock::new(now()));

        assert!(!lock.reap_if_stale().await.unwrap());

        assert_eq!(
            handle.file_contents(TARGET_LOCK_PATH).unwrap(),
            VALID_FOREIGN
        );
        assert_eq!(*removes.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn a_waiting_claim_reaps_an_old_invalid_op_lock_and_takes_the_host() {
        let mut c = reaping_cfg();
        c.lock_wait = 5;
        c.lock_wait_poll = 1;
        let conn = MockConnection::new("h1")
            .with_file(TARGET_LOCK_PATH, Vec::new())
            .with_mtime(TARGET_LOCK_PATH, now() - 200_000);
        let handle = conn.clone();
        let mut lock = TargetLock::with_clock(Box::new(conn), &c, FakeClock::new(now()));

        lock.lock("").await.unwrap();

        assert!(lock.holds());
        assert!(
            String::from_utf8(handle.file_contents(TARGET_LOCK_PATH).unwrap())
                .unwrap()
                .contains("testuser")
        );
    }

    #[tokio::test]
    async fn a_waiting_claim_gives_up_on_a_young_invalid_op_lock_with_the_invalid_error() {
        let mut c = reaping_cfg();
        c.lock_wait = 2;
        c.lock_wait_poll = 1;
        let conn = MockConnection::new("h1")
            .with_file(TARGET_LOCK_PATH, Vec::new())
            .with_mtime(TARGET_LOCK_PATH, now() - 60);
        let handle = conn.clone();
        let mut lock = TargetLock::with_clock(Box::new(conn), &c, FakeClock::new(now()));

        let err = lock.lock("").await.unwrap_err();

        assert_invalid(err, TARGET_LOCK_PATH);
        assert_eq!(creates(&handle, TARGET_LOCK_PATH), 1);
        assert!(handle.file_contents(TARGET_LOCK_PATH).is_some());
    }

    #[tokio::test]
    async fn the_invalid_error_names_the_host_the_path_and_the_way_out() {
        for (path, flag, key) in [
            (
                TARGET_LOCK_PATH,
                "`unlock -t h1 --force`",
                "`[lock] stale_age`",
            ),
            (
                POOL_LOCK_PATH,
                "`unlock -t h1 --pool --force`",
                "`[lock] pool_stale_age`",
            ),
        ] {
            let conn = Box::new(
                MockConnection::new("h1")
                    .with_file(path, Vec::new())
                    .with_mtime(path, now() - 90),
            );
            let mut lock = if path == POOL_LOCK_PATH {
                TargetLock::pool_with_clock(conn, &cfg(), "", FakeClock::new(now()))
            } else {
                TargetLock::with_clock(conn, &cfg(), FakeClock::new(now()))
            };
            let msg = lock.invalid_error().await.unwrap().to_string();
            assert!(msg.contains("h1") && msg.contains(path), "{msg}");
            assert!(msg.contains("invalid (empty or unparseable)"), "{msg}");
            assert!(msg.contains(flag) && msg.contains(key), "{msg}");
            assert!(msg.contains("last modified 90s ago"), "{msg}");
            assert!(msg.contains("if no other mtui is claiming it"), "{msg}");
        }
    }

    // --- invalid pool claims ------------------------------------------------

    #[tokio::test]
    async fn an_invalid_pool_claim_is_locked_and_reported_invalid() {
        for content in INVALID_CONTENTS {
            let conn = MockConnection::new("h1").with_file(POOL_LOCK_PATH, content.to_vec());
            let mut p = pool(conn, "SUSE:Maintenance:1:2");
            assert!(p.is_locked().await.unwrap(), "{content:?}");
            let snap = p.snapshot().await.unwrap();
            assert!(snap.invalid, "{content:?}");
            assert!(!snap.is_mine, "{content:?}");
        }
    }

    #[tokio::test]
    async fn an_invalid_pool_claim_refuses_a_claim_after_one_create() {
        for content in INVALID_CONTENTS {
            let conn = MockConnection::new("h1").with_file(POOL_LOCK_PATH, content.to_vec());
            let handle = conn.clone();
            let mut p = pool(conn, "SUSE:Maintenance:1:2");

            let err = p.lock(POOL_COMMENT).await.unwrap_err();

            assert_invalid(err, POOL_LOCK_PATH);
            assert_eq!(creates(&handle, POOL_LOCK_PATH), 1, "{content:?}");
            assert_eq!(handle.file_contents(POOL_LOCK_PATH).unwrap(), content);
            assert_eq!(removes(&handle, POOL_LOCK_PATH), 0);
        }
    }

    #[tokio::test]
    async fn an_invalid_pool_claim_fails_try_claim_without_writing() {
        for content in INVALID_CONTENTS {
            let conn = MockConnection::new("h1").with_file(POOL_LOCK_PATH, content.to_vec());
            let handle = conn.clone();
            let mut p = pool(conn, "SUSE:Maintenance:1:2");

            let err = p.try_claim(POOL_COMMENT).await.unwrap_err();

            assert_invalid(err, POOL_LOCK_PATH);
            assert_eq!(creates(&handle, POOL_LOCK_PATH), 0, "{content:?}");
            assert_eq!(handle.file_contents(POOL_LOCK_PATH).unwrap(), content);
        }
    }

    #[tokio::test]
    async fn a_valid_foreign_pool_claim_is_still_just_busy() {
        let original = pool_line("otheruser", 99, "SUSE:Maintenance:9:9");
        let conn = MockConnection::new("h1").with_file(POOL_LOCK_PATH, original.clone());
        let handle = conn.clone();
        let mut p = pool(conn, "SUSE:Maintenance:1:2");
        assert!(!p.try_claim(POOL_COMMENT).await.unwrap());
        assert!(matches!(
            p.unlock(false).await,
            Err(HostError::TargetLocked(_))
        ));
        assert_pool_line_untouched(&handle, &original);
    }

    #[tokio::test]
    async fn a_plain_pool_unlock_leaves_an_invalid_claim_alone() {
        for content in INVALID_CONTENTS {
            let conn = MockConnection::new("h1").with_file(POOL_LOCK_PATH, content.to_vec());
            let handle = conn.clone();
            let mut p = pool(conn, "SUSE:Maintenance:1:2");

            let err = p.unlock(false).await.unwrap_err();

            assert_invalid(err, POOL_LOCK_PATH);
            assert_eq!(handle.file_contents(POOL_LOCK_PATH).unwrap(), content);
            assert_eq!(removes(&handle, POOL_LOCK_PATH), 0);
        }
    }

    #[tokio::test]
    async fn a_forced_pool_unlock_removes_an_invalid_claim_and_the_host_can_then_be_claimed() {
        for content in INVALID_CONTENTS {
            let conn = MockConnection::new("h1").with_file(POOL_LOCK_PATH, content.to_vec());
            let handle = conn.clone();
            let mut p = pool(conn, "SUSE:Maintenance:1:2");

            p.unlock(true).await.unwrap();

            assert!(
                handle.file_contents(POOL_LOCK_PATH).is_none(),
                "{content:?}"
            );
            assert!(!p.invalid);
            assert!(p.try_claim(POOL_COMMENT).await.unwrap());
        }
    }

    #[tokio::test]
    async fn an_old_invalid_pool_claim_is_reaped_by_its_modification_time() {
        for content in INVALID_CONTENTS {
            for (mtime, reaped) in mtime_cases() {
                let conn = with_mtime(
                    MockConnection::new("h1").with_file(POOL_LOCK_PATH, content.to_vec()),
                    POOL_LOCK_PATH,
                    mtime,
                );
                let handle = conn.clone();
                let mut p = pool(conn, "SUSE:Maintenance:1:2");

                assert_eq!(
                    p.reap_if_stale().await.unwrap(),
                    reaped,
                    "{content:?} mtime {mtime:?}"
                );

                assert_eq!(
                    handle.file_contents(POOL_LOCK_PATH).is_none(),
                    reaped,
                    "{content:?} mtime {mtime:?}"
                );
                assert_eq!(p.invalid, !reaped, "{content:?} mtime {mtime:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_pool_claim_attempt_reaps_an_old_invalid_claim_and_takes_the_host() {
        let conn = MockConnection::new("h1")
            .with_file(POOL_LOCK_PATH, Vec::new())
            .with_mtime(POOL_LOCK_PATH, now() - 200_000);
        let handle = conn.clone();
        let mut p = pool(conn, "SUSE:Maintenance:1:2");

        assert!(p.try_claim(POOL_COMMENT).await.unwrap());

        assert_eq!(
            handle.file_contents(POOL_LOCK_PATH).unwrap(),
            format!("{}:testuser:{}:{POOL_COMMENT}", now(), std::process::id()).into_bytes()
        );
        assert_eq!(reaps(&handle, POOL_LOCK_PATH), 1);
    }

    #[tokio::test]
    async fn the_pool_stale_switches_still_gate_an_invalid_claim() {
        let mut off = cfg();
        off.pool_reap_stale = false;
        let mut zero = cfg();
        zero.pool_stale_age = 0;
        for c in [off, zero] {
            let conn = MockConnection::new("h1")
                .with_file(POOL_LOCK_PATH, Vec::new())
                .with_mtime(POOL_LOCK_PATH, now() - 200_000);
            let handle = conn.clone();
            let mut p = TargetLock::pool_with_clock(
                Box::new(conn),
                &c,
                "SUSE:Maintenance:1:2",
                FakeClock::new(now()),
            );
            assert!(!p.reap_if_stale().await.unwrap());
            assert!(handle.file_contents(POOL_LOCK_PATH).is_some());
        }
    }

    #[tokio::test]
    async fn the_pool_reap_keeps_a_claim_that_became_valid_before_the_remove() {
        let racing = RacingConnection {
            inner: MockConnection::new("h1")
                .with_file(POOL_LOCK_PATH, Vec::new())
                .with_mtime(POOL_LOCK_PATH, now() - 200_000),
            foreign: Arc::default(),
            on_mtime: Arc::new(Mutex::new(Some(pool_line(
                "otheruser",
                99,
                "SUSE:Maintenance:9:9",
            )))),
            land_on_open: Arc::default(),
            forwarded_writes: Arc::default(),
            forwarded_removes: Arc::default(),
        };
        let handle = racing.inner.clone();
        let removes = racing.forwarded_removes.clone();
        let mut p = TargetLock::pool_with_clock(
            Box::new(racing),
            &cfg(),
            "SUSE:Maintenance:1:2",
            FakeClock::new(now()),
        );

        assert!(!p.reap_if_stale().await.unwrap());

        assert_eq!(
            handle.file_contents(POOL_LOCK_PATH).unwrap(),
            pool_line("otheruser", 99, "SUSE:Maintenance:9:9")
        );
        assert_eq!(*removes.lock().unwrap(), 0);
    }

    // --- a claimant between its create and its write --------------------------

    /// How the settle tests seed the file's modification time.
    #[derive(Clone, Copy, Debug)]
    enum Age {
        /// Seconds before [`now`].
        Ago(u64),
        Future,
        Unknown,
    }

    /// Op-lock or pool-claim side of a settle scenario.
    #[derive(Clone, Copy, Debug)]
    enum Side {
        OpLock,
        OpTryClaim,
        PoolLock,
        PoolTryClaim,
    }

    const SIDES: [Side; 4] = [
        Side::OpLock,
        Side::OpTryClaim,
        Side::PoolLock,
        Side::PoolTryClaim,
    ];

    impl Side {
        fn path(self) -> &'static str {
            match self {
                Self::OpLock | Self::OpTryClaim => TARGET_LOCK_PATH,
                Self::PoolLock | Self::PoolTryClaim => POOL_LOCK_PATH,
            }
        }

        fn valid_line(self) -> Vec<u8> {
            match self {
                Self::OpLock | Self::OpTryClaim => VALID_FOREIGN.to_vec(),
                Self::PoolLock | Self::PoolTryClaim => {
                    pool_line("otheruser", 99, "SUSE:Maintenance:9:9")
                }
            }
        }
    }

    /// Runs bob's claim on `side` against an empty file seeded with `age`, whose
    /// owner's line lands after `lands_after` reads (`None`: it never does).
    /// Returns bob's outcome (`Ok(claimed)`), the fake clock's elapsed seconds,
    /// and a handle on the remote file.
    async fn claim_against_empty_file(
        side: Side,
        age: Age,
        lands_after: Option<u32>,
    ) -> (Result<bool>, f64, MockConnection) {
        let path = side.path();
        let mut inner = MockConnection::new("h1").with_file(path, Vec::new());
        match age {
            Age::Ago(s) => inner = inner.with_mtime(path, now() - s),
            Age::Future => inner = inner.with_mtime(path, now() + 60),
            Age::Unknown => {}
        }
        let handle = inner.clone();
        let racing = RacingConnection {
            inner,
            foreign: Arc::default(),
            on_mtime: Arc::default(),
            land_on_open: Arc::new(Mutex::new(
                lands_after.map(|n| (n, Some(side.valid_line()))),
            )),
            forwarded_writes: Arc::default(),
            forwarded_removes: Arc::default(),
        };
        let clock = FakeClock::new(now());
        let outcome = match side {
            Side::OpLock | Side::OpTryClaim => {
                let mut lock =
                    TargetLock::with_clock(Box::new(racing), &reaping_cfg(), clock.clone());
                if matches!(side, Side::OpLock) {
                    lock.lock("").await.map(|()| true)
                } else {
                    lock.try_claim("").await
                }
            }
            Side::PoolLock | Side::PoolTryClaim => {
                let mut p = TargetLock::pool_with_clock(
                    Box::new(racing),
                    &cfg(),
                    "SUSE:Maintenance:1:2",
                    clock.clone(),
                );
                if matches!(side, Side::PoolLock) {
                    p.lock(POOL_COMMENT).await.map(|()| true)
                } else {
                    p.try_claim(POOL_COMMENT).await
                }
            }
        };
        (outcome, clock.monotonic(), handle)
    }

    #[tokio::test]
    async fn a_claimant_whose_line_lands_after_its_create_is_contended_never_invalid() {
        for side in SIDES {
            for age in [Age::Ago(1), Age::Unknown, Age::Future] {
                for reads in [1, 2, 3] {
                    let (outcome, _, handle) =
                        claim_against_empty_file(side, age, Some(reads)).await;
                    let ctx = format!("{side:?} {age:?} reads {reads}");
                    match (side, outcome) {
                        (Side::OpLock | Side::PoolLock, Err(HostError::TargetLocked(msg))) => {
                            assert!(!msg.contains("force"), "{ctx}: {msg}");
                        }
                        (Side::OpTryClaim | Side::PoolTryClaim, Ok(false)) => {}
                        (_, other) => panic!("{ctx}: {other:?}"),
                    }
                    assert_eq!(
                        handle.file_contents(side.path()).unwrap(),
                        side.valid_line()
                    );
                    assert_eq!(removes(&handle, side.path()), 0, "{ctx}");
                }
            }
        }
    }

    #[tokio::test]
    async fn an_old_empty_file_is_invalid_at_once_and_says_how_old_it_is() {
        for side in SIDES {
            let (outcome, elapsed, handle) =
                claim_against_empty_file(side, Age::Ago(600), None).await;
            let Err(err) = outcome else {
                panic!("{side:?}: {outcome:?}");
            };
            assert!(
                matches!(err, HostError::InvalidLockFile { .. }),
                "{side:?}: {err:?}"
            );
            let msg = err.to_string();
            assert!(msg.contains("last modified 600s ago"), "{side:?}: {msg}");
            assert!(
                msg.contains("if no other mtui is claiming it"),
                "{side:?}: {msg}"
            );
            assert_eq!(elapsed, 0.0, "{side:?} must not wait on an old file");
            assert_eq!(
                creates(&handle, side.path()),
                usize::from(matches!(side, Side::OpLock | Side::PoolLock))
            );
            assert_eq!(handle.file_contents(side.path()).unwrap(), b"");
        }
    }

    #[tokio::test]
    async fn a_file_that_cannot_be_proved_old_is_given_the_settle_window_then_reported_invalid() {
        for side in SIDES {
            for (age, window, said) in [
                (Age::Ago(2), 5.0, "last modified 2s ago"),
                (Age::Unknown, 5.0, "last modification time unknown"),
                (Age::Future, 5.0, "last modification time unknown"),
            ] {
                let (outcome, elapsed, handle) = claim_against_empty_file(side, age, None).await;
                let ctx = format!("{side:?} {age:?}");
                let Err(err) = outcome else {
                    panic!("{ctx}: {outcome:?}");
                };
                assert!(
                    matches!(err, HostError::InvalidLockFile { .. }),
                    "{ctx}: {err:?}"
                );
                assert!(err.to_string().contains(said), "{ctx}: {err}");
                assert_eq!(elapsed, window, "{ctx}");
                assert_eq!(
                    creates(&handle, side.path()),
                    usize::from(matches!(side, Side::OpLock | Side::PoolLock)),
                    "{ctx}"
                );
                assert_eq!(handle.file_contents(side.path()).unwrap(), b"", "{ctx}");
            }
        }
    }

    #[tokio::test]
    async fn a_file_that_vanishes_while_settling_is_claimed_as_free() {
        for side in [Side::OpLock, Side::PoolLock] {
            let path = side.path();
            let inner = MockConnection::new("h1").with_file(path, Vec::new());
            let handle = inner.clone();
            let racing = RacingConnection {
                inner,
                foreign: Arc::default(),
                on_mtime: Arc::default(),
                land_on_open: Arc::new(Mutex::new(Some((1, None)))),
                forwarded_writes: Arc::default(),
                forwarded_removes: Arc::default(),
            };
            let clock = FakeClock::new(now());
            match side {
                Side::PoolLock => {
                    let mut p = TargetLock::pool_with_clock(
                        Box::new(racing),
                        &cfg(),
                        "SUSE:Maintenance:1:2",
                        clock,
                    );
                    p.lock(POOL_COMMENT).await.unwrap();
                }
                _ => {
                    let mut lock = TargetLock::with_clock(Box::new(racing), &reaping_cfg(), clock);
                    lock.lock("").await.unwrap();
                    assert!(lock.holds());
                }
            }
            assert_ne!(handle.file_contents(path).unwrap(), b"", "{side:?}");
        }
    }

    // --- a create that landed without its write ------------------------------

    /// One `lock()` whose create leaves an empty file. `lands` is what the
    /// `n+1`th read finds in its place (`None`: no file).
    struct Unwritten {
        outcome: Result<()>,
        left: Option<Vec<u8>>,
        removes: usize,
        creates: usize,
        held: bool,
        thinks_locked: bool,
        on_record: bool,
    }

    async fn lock_left_empty(
        pool: bool,
        script: impl Fn(MockConnection) -> MockConnection,
        lands: Option<LandOnOpen>,
    ) -> Unwritten {
        let (path, comment) = if pool {
            (POOL_LOCK_PATH, POOL_COMMENT)
        } else {
            (TARGET_LOCK_PATH, "testing")
        };
        let inner = script(MockConnection::new("h1").with_exclusive_write_left_empty(path));
        let handle = inner.clone();
        let racing = RacingConnection {
            inner,
            foreign: Arc::default(),
            on_mtime: Arc::default(),
            land_on_open: Arc::new(Mutex::new(lands)),
            forwarded_writes: Arc::default(),
            forwarded_removes: Arc::default(),
        };
        let removes = racing.forwarded_removes.clone();
        let clock = FakeClock::new(now());
        let mut lock = if pool {
            TargetLock::pool_with_clock(Box::new(racing), &cfg(), "SUSE:Maintenance:1:2", clock)
        } else {
            TargetLock::with_clock(Box::new(racing), &cfg(), clock)
        };
        let outcome = lock.lock(comment).await;
        let removes = *removes.lock().unwrap();
        Unwritten {
            outcome,
            left: handle.file_contents(path),
            removes,
            creates: creates(&handle, path),
            held: lock.holds(),
            thinks_locked: lock.invalid || !lock.lock.user.is_empty(),
            on_record: lock.may_have_left_file(),
        }
    }

    fn own_line(pool: bool) -> String {
        let comment = if pool { POOL_COMMENT } else { "testing" };
        format!("{}:testuser:{}:{comment}", now(), std::process::id())
    }

    #[tokio::test]
    async fn what_a_failed_write_left_of_our_line_is_removed() {
        for pool in [false, true] {
            let line = own_line(pool);
            // Empty, cut in the time stamp, and cut in the comment, which parses.
            for written in [0, 4, line.len() - 1] {
                let part = line.as_bytes()[..written].to_vec();
                let got = lock_left_empty(pool, |c| c, Some((0, Some(part)))).await;
                let err = got.outcome.unwrap_err().to_string();

                assert_eq!(got.left, None, "{pool} {written}");
                assert!(!got.held && !got.thinks_locked, "{pool} {written}");
                assert_eq!(got.creates, 1, "{pool} {written}");
                assert!(err.ends_with(" failed: scripted write failure"), "{err}");
            }
        }
    }

    #[tokio::test]
    async fn a_line_that_landed_whole_is_held_despite_the_failed_write() {
        for pool in [false, true] {
            let line = own_line(pool).into_bytes();
            for reads in [0, 2] {
                let got = lock_left_empty(pool, |c| c, Some((reads, Some(line.clone())))).await;

                got.outcome.unwrap();
                assert!(got.held && !got.on_record, "{pool} {reads}");
                assert_eq!(got.left.as_ref(), Some(&line), "{pool} {reads}");
                assert_eq!((got.creates, got.removes), (1, 0), "{pool} {reads}");
            }
        }
    }

    /// Another tester removed our file by force and claimed the host: their
    /// file stays, whether its line is there at once or lands a read later.
    #[tokio::test]
    async fn a_file_of_another_owner_is_never_removed_after_a_failed_write() {
        for pool in [false, true] {
            for (reads, theirs) in [(0, VALID_FOREIGN), (1, VALID_FOREIGN), (0, &b"junk"[..])] {
                let got = lock_left_empty(pool, |c| c, Some((reads, Some(theirs.to_vec())))).await;
                let err = got.outcome.unwrap_err();

                assert_eq!(got.left.as_deref(), Some(theirs), "{pool} {reads}");
                assert_eq!((got.creates, got.removes), (1, 0), "{pool} {reads}");
                assert!(!got.held, "{pool} {reads}");
                assert_eq!(
                    matches!(err, HostError::TargetLocked(_)),
                    theirs == VALID_FOREIGN,
                    "{err}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_file_already_gone_after_a_failed_write_is_not_called_left() {
        for pool in [false, true] {
            let got = lock_left_empty(pool, |c| c, Some((0, None))).await;
            let err = got.outcome.unwrap_err().to_string();

            assert!(!err.contains("still be there"), "{err}");
            assert_eq!((got.creates, got.removes), (1, 0));

            let vanishing = |c: MockConnection| c.not_found_sftp_remove();
            let err = lock_left_empty(pool, vanishing, None).await.outcome;
            let err = err.unwrap_err().to_string();
            assert!(!err.contains("still be there"), "{err}");
        }
    }

    #[tokio::test]
    async fn a_file_that_cannot_be_cleaned_up_is_named_with_its_remedy() {
        for (pool, path, remedy) in [
            (
                false,
                TARGET_LOCK_PATH,
                "): if no other mtui is claiming it, `unlock -t h1 --force` removes it",
            ),
            (true, POOL_LOCK_PATH, "while no update is loaded"),
        ] {
            let stuck = lock_left_empty(pool, |c| c.failing_sftp_remove(), None).await;
            let unread = lock_left_empty(pool, |c| c.with_open_error(path), None).await;
            for (got, why) in [(stuck, "sftp_remove"), (unread, "Permission denied")] {
                let err = got.outcome.unwrap_err().to_string();

                assert_eq!(got.left, Some(Vec::new()));
                assert!(!got.held);
                assert!(
                    err.starts_with(&format!(
                        "sftp error on h1: writing {path} failed: scripted write failure; \
                         the file may still be there ("
                    )),
                    "{err}"
                );
                assert!(err.contains(why) && err.ends_with(remedy), "{err}");
            }
        }
    }

    /// The exclusive create proves that the file of an earlier hold is gone.
    #[tokio::test]
    async fn a_failed_retake_drops_the_hold_the_host_had_lost() {
        for (removable, theirs) in [(true, None), (false, None), (true, Some(VALID_FOREIGN))] {
            let conn = MockConnection::new("h1").with_mtime(TARGET_LOCK_PATH, 1);
            let holders = OpLockHolders::default();
            let mut a = tl_shared(conn.clone(), FakeClock::new(now()), &holders);
            let b = tl_shared(conn.clone(), FakeClock::new(now()), &holders);
            a.lock("testing").await.unwrap();
            conn.clone()
                .sftp_remove(Path::new(TARGET_LOCK_PATH))
                .await
                .unwrap();
            let mut inner = conn.with_exclusive_write_left_empty(TARGET_LOCK_PATH);
            if !removable {
                inner = inner.failing_sftp_remove();
            }
            a.connection = Box::new(RacingConnection {
                inner,
                foreign: Arc::default(),
                on_mtime: Arc::default(),
                land_on_open: Arc::new(Mutex::new(theirs.map(|line| (0, Some(line.to_vec()))))),
                forwarded_writes: Arc::default(),
                forwarded_removes: Arc::default(),
            });

            a.lock("testing").await.unwrap_err();

            assert!(!a.holds(), "{removable} {theirs:?}");
            assert_eq!(b.sibling_label(), None, "{removable} {theirs:?}");
        }
    }

    /// `a`'s create under a hold `b` has on record; `a`'s first read finds
    /// `landed`.
    async fn lock_beside_a_sibling(landed: &[u8]) -> (Result<()>, bool, Option<Vec<u8>>) {
        let inner = MockConnection::new("h1").with_exclusive_write_left_empty(TARGET_LOCK_PATH);
        let handle = inner.clone();
        let holders = OpLockHolders::default();
        let mut b = tl_shared(inner.clone(), FakeClock::new(now()), &holders);
        b.mark_held("testing".to_owned());
        let mut a = tl_shared(inner.clone(), FakeClock::new(now()), &holders);
        a.connection = Box::new(RacingConnection {
            inner,
            foreign: Arc::default(),
            on_mtime: Arc::default(),
            land_on_open: Arc::new(Mutex::new(Some((0, Some(landed.to_vec()))))),
            forwarded_writes: Arc::default(),
            forwarded_removes: Arc::default(),
        });
        let outcome = a.lock("testing").await;
        assert!(b.sibling_label().is_none(), "b stays the holder on record");
        (outcome, a.holds(), handle.file_contents(TARGET_LOCK_PATH))
    }

    #[tokio::test]
    async fn a_landed_line_a_sibling_has_restamped_is_the_siblings() {
        let line = own_line(false).into_bytes();
        let (outcome, held, left) = lock_beside_a_sibling(&line).await;

        assert!(matches!(outcome, Err(HostError::TargetLocked(_))));
        assert!(!held);
        assert_eq!(left, Some(line));
    }

    /// A sibling's lock is a whole line, so an empty file is not one, even
    /// under a record of a hold the host has lost.
    #[tokio::test]
    async fn an_empty_file_is_removed_beside_a_siblings_record() {
        let (outcome, held, left) = lock_beside_a_sibling(b"").await;

        assert!(matches!(outcome, Err(HostError::CreatedNotWritten { .. })));
        assert!(!held);
        assert_eq!(left, None);
    }

    /// Someone removed our lock by force, and another tester's file is still
    /// empty: the write that had failed under our own lock says nothing of it.
    #[tokio::test]
    async fn a_held_lock_ends_the_claim_to_an_empty_file() {
        for pool in [false, true] {
            let path = if pool {
                POOL_LOCK_PATH
            } else {
                TARGET_LOCK_PATH
            };
            let conn = MockConnection::new("h1").with_exclusive_write_unanswered(path);
            let mut handle = conn.clone();
            let mut lock = successor(pool, conn);
            lock.lock(if pool { POOL_COMMENT } else { "" })
                .await
                .unwrap();
            handle
                .sftp_write(Path::new(path), b"", false)
                .await
                .unwrap();
            handle.set_mtime(path, now() - 10);

            let err = lock.unlock(false).await.unwrap_err();

            assert!(matches!(err, HostError::InvalidLockFile { .. }), "{err}");
            assert_eq!(handle.file_contents(path), Some(Vec::new()));
        }
    }

    /// Never wakes up, so a claim stays in the settling until it is dropped.
    struct StuckClock;

    #[async_trait::async_trait]
    impl Clock for StuckClock {
        fn now_unix(&self) -> u64 {
            now()
        }
        fn monotonic(&self) -> f64 {
            0.0
        }
        async fn sleep(&self, _secs: f64) {
            std::future::pending::<()>().await;
        }
    }

    /// A lock whose call was dropped while the empty file it made settled.
    async fn aborted_while_settling(pool: bool) -> (TargetLock<StuckClock>, MockConnection) {
        use futures::FutureExt;

        let (path, comment) = if pool {
            (POOL_LOCK_PATH, POOL_COMMENT)
        } else {
            (TARGET_LOCK_PATH, "testing")
        };
        let handle = MockConnection::new("h1");
        let conn = handle.clone().with_exclusive_write_left_empty(path);
        let mut lock = if pool {
            TargetLock::pool_with_clock(Box::new(conn), &cfg(), "SUSE:Maintenance:1:2", StuckClock)
        } else {
            TargetLock::with_clock(Box::new(conn), &cfg(), StuckClock)
        };
        assert!(lock.lock(comment).now_or_never().is_none());
        assert_eq!(handle.file_contents(path), Some(Vec::new()));
        handle.set_mtime(path, 1);
        (lock, handle)
    }

    #[tokio::test]
    async fn a_file_whose_settling_was_aborted_is_removed_by_the_release() {
        let (mut lock, handle) = aborted_while_settling(false).await;
        lock.unlock(false).await.unwrap();
        assert_eq!(handle.file_contents(TARGET_LOCK_PATH), None);

        let (mut lock, handle) = aborted_while_settling(true).await;
        lock.unlock_written().await.unwrap();
        assert_eq!(handle.file_contents(POOL_LOCK_PATH), None);
    }

    /// A new lock for the host of an aborted one, over the same files.
    fn successor(pool: bool, conn: MockConnection) -> TargetLock<FakeClock> {
        let clock = FakeClock::new(now());
        if pool {
            TargetLock::pool_with_clock(Box::new(conn), &cfg(), "SUSE:Maintenance:1:2", clock)
        } else {
            TargetLock::with_clock(Box::new(conn), &cfg(), clock)
        }
    }

    #[tokio::test]
    async fn the_next_lock_clears_a_file_an_aborted_one_left() {
        for pool in [false, true] {
            let (mut earlier, handle) = aborted_while_settling(pool).await;
            // Old enough to be judged, too young to be reaped as stale.
            handle.set_mtime(earlier.path.clone(), now() - 10);
            let conn = handle.clone();
            let mut next = successor(pool, conn);
            next.unwritten = earlier.unwritten.take();

            if pool {
                assert!(next.try_claim("testing").await.unwrap());
            } else {
                next.lock("testing").await.unwrap();
            }

            assert!(next.holds() && !next.may_have_left_file(), "{pool}");
        }
    }

    #[tokio::test]
    async fn a_left_file_that_cannot_be_cleared_fails_the_next_lock_with_its_remedy() {
        for pool in [false, true] {
            let (mut earlier, handle) = aborted_while_settling(pool).await;
            handle.set_mtime(earlier.path.clone(), now() - 10);
            let mut next = successor(pool, handle.clone().failing_sftp_remove());
            next.unwritten = earlier.unwritten.take();

            let err = match pool {
                true => next.try_claim("testing").await.unwrap_err(),
                false => next.lock("testing").await.unwrap_err(),
            };

            assert!(matches!(err, HostError::InvalidLockFile { .. }), "{err}");
            assert!(next.may_have_left_file(), "{pool}");
        }
    }

    /// A forced release does not wait for the file to settle.
    #[tokio::test]
    async fn a_forced_release_after_an_aborted_settling_is_immediate() {
        use futures::FutureExt;

        let (mut lock, handle) = aborted_while_settling(false).await;
        handle.set_mtime(TARGET_LOCK_PATH, now());

        lock.unlock(true).now_or_never().expect("no wait").unwrap();

        assert_eq!(handle.file_contents(TARGET_LOCK_PATH), None);
        assert_eq!(lock.unwritten, None);
    }

    #[tokio::test]
    async fn a_file_that_could_not_be_removed_is_forgotten_once_the_lock_is_taken() {
        let conn = MockConnection::new("h1");
        let failing = conn
            .clone()
            .with_exclusive_write_left_empty(TARGET_LOCK_PATH);
        let mut lock = tl(failing.failing_sftp_remove(), FakeClock::new(now()));
        lock.lock("").await.unwrap_err();
        assert!(lock.unwritten.is_some());

        let mut handle = conn.clone();
        handle
            .sftp_remove(Path::new(TARGET_LOCK_PATH))
            .await
            .unwrap();
        lock.connection = Box::new(conn);
        lock.lock("").await.unwrap();

        assert_eq!(lock.unwritten, None);
    }

    /// Neither a file that took the place of ours nor a later empty one is ours.
    #[tokio::test]
    async fn the_release_after_an_aborted_settling_keeps_a_file_of_another_owner() {
        let path = Path::new(POOL_LOCK_PATH);
        for theirs in [
            &b"junk"[..],
            &pool_line("otheruser", 99, "SUSE:Maintenance:9:9"),
        ] {
            let (mut lock, mut handle) = aborted_while_settling(true).await;
            handle.sftp_write(path, theirs, false).await.unwrap();

            let _ = lock.unlock_written().await;
            assert_eq!(handle.file_contents(path).as_deref(), Some(theirs));

            handle.sftp_write(path, b"", false).await.unwrap();
            lock.unlock_written().await.unwrap_err();
            assert_eq!(handle.file_contents(path), Some(Vec::new()));
        }
    }

    #[tokio::test]
    async fn a_reap_mutex_whose_write_failed_is_removed() {
        let mutex = format!("{TARGET_LOCK_PATH}.reap");
        let conn = MockConnection::new("h1")
            .with_file(TARGET_LOCK_PATH, b"1:otheruser:4242".to_vec())
            .with_exclusive_write_left_empty(&mutex);
        let handle = conn.clone();

        let err = reaping_lock(conn).reap_if_stale().await.unwrap_err();

        assert!(matches!(err, HostError::CreatedNotWritten { .. }), "{err}");
        assert_eq!(handle.file_contents(&mutex), None);
        assert!(handle.file_contents(TARGET_LOCK_PATH).is_some());
    }

    #[tokio::test]
    async fn a_reap_mutex_this_reaper_did_not_create_is_kept() {
        let mutex = format!("{TARGET_LOCK_PATH}.reap");
        let conn = MockConnection::new("h1")
            .with_file(TARGET_LOCK_PATH, b"1:otheruser:4242".to_vec())
            .with_file(&mutex, b"reap carol x-1-1\n".to_vec())
            .with_exclusive_write_error(&mutex);
        let handle = conn.clone();

        reaping_lock(conn).reap_if_stale().await.unwrap_err();

        assert!(handle.file_contents(&mutex).is_some());
    }

    // --- civil date ---------------------------------------------------------

    #[test]
    fn format_utc_known_timestamp() {
        // 1700000000 = 2023-11-14 22:13:20 UTC, a Tuesday.
        assert_eq!(format_utc(1_700_000_000), "Tuesday, 14.11.2023 22:13 UTC");
    }

    #[test]
    fn format_utc_epoch() {
        assert_eq!(format_utc(0), "Thursday, 01.01.1970 00:00 UTC");
    }
}

#[cfg(test)]
mod lease_tests {
    use super::*;
    use crate::connection::{MockConnection, MockSftpOp};
    use crate::target::test_support::{FakeClock, capture_events, cfg};

    const NOW: u64 = 1_700_000_000;
    const ME: &str = "inst01";
    const RRID: &str = "SUSE:Maintenance:1:2";

    fn keeper(instance: &str) -> LeaseKeeper {
        LeaseKeeper::new(instance, &cfg()).expect("leasing on by default")
    }

    fn op_at(conn: MockConnection, config: &Config, local_now: u64) -> TargetLock<FakeClock> {
        let mut lock = TargetLock::with_clock(Box::new(conn), config, FakeClock::new(local_now));
        lock.set_lease(Some(keeper(ME)));
        lock
    }

    fn op(conn: MockConnection) -> TargetLock<FakeClock> {
        op_at(conn, &cfg(), NOW)
    }

    fn pool(conn: MockConnection, rrid: &str) -> TargetLock<FakeClock> {
        let mut lock =
            TargetLock::pool_with_clock(Box::new(conn), &cfg(), rrid, FakeClock::new(NOW));
        lock.set_lease(Some(keeper(ME)));
        lock
    }

    /// A host at `NOW` whose `path` holds `line`, last modified at `mtime`.
    fn host_with(path: &str, line: &str, mtime: u64) -> MockConnection {
        MockConnection::new("h1")
            .with_host_time(NOW)
            .with_file(path, line.as_bytes().to_vec())
            .with_mtime(path, mtime)
    }

    fn contents(handle: &MockConnection, path: &str) -> Option<String> {
        handle
            .file_contents(path)
            .map(|b| String::from_utf8(b).unwrap())
    }

    fn pid() -> u32 {
        std::process::id()
    }

    #[tokio::test]
    async fn a_leased_operation_lock_belongs_to_its_instance_not_its_pid() {
        let same_pid_other_instance = format!("{NOW}:testuser:{}:lease=other1", pid());
        let mut lock = op(host_with(TARGET_LOCK_PATH, &same_pid_other_instance, NOW));
        assert!(lock.is_locked().await.unwrap());
        assert!(!lock.is_mine().unwrap(), "equal PIDs must not match");

        let mut lock = op(host_with(
            TARGET_LOCK_PATH,
            &format!("{NOW}:testuser:99999:lease={ME}"),
            NOW,
        ));
        assert!(lock.is_locked().await.unwrap());
        assert!(lock.is_mine().unwrap(), "same instance, another PID");
    }

    #[tokio::test]
    async fn lock_reaps_an_expired_lease_of_mine_and_names_it() {
        let stale = format!("{}:testuser:4242:lease=dead01", NOW - 100);
        let conn = host_with(TARGET_LOCK_PATH, &stale, NOW - 901);
        let handle = conn.clone();
        let mut config = cfg();
        config.lock_wait = 1;
        let mut lock = op_at(conn, &config, NOW);

        let events = capture_events(async { lock.lock("").await.unwrap() }).await;

        assert_eq!(
            contents(&handle, TARGET_LOCK_PATH).unwrap(),
            format!("{NOW}:testuser:{}:lease={ME}", pid())
        );
        assert!(
            events.contains("removing an expired lease of yours") && events.contains(&stale),
            "{events}"
        );
    }

    #[tokio::test]
    async fn a_reaped_hostile_lease_of_mine_is_logged_as_one_clean_line() {
        use mtui_types::fixtures::{hostile_inline, hostile_inline_shown};
        let line = format!("1:testuser:4242:{} lease=dead01", hostile_inline(300));
        let mut lock = op(host_with(TARGET_LOCK_PATH, &line, NOW - 901));
        let events = capture_events(async {
            assert!(lock.reap_if_stale().await.unwrap());
        })
        .await;
        assert_eq!(
            events,
            format!(
                " message=removing an expired lease of yours (operation lock) host=h1 \
                 line=1:testuser:4242:{} lease=dead01 renewed_secs_ago=901",
                hostile_inline_shown(300)
            )
        );
    }

    #[tokio::test]
    async fn a_pool_claim_reaps_an_expired_lease_of_mine_on_another_rrid() {
        let stale = format!(
            "{}:testuser:4242:mtui pool SUSE:Maintenance:9:9 [x] lease=dead01",
            NOW - 100
        );
        let conn = host_with(POOL_LOCK_PATH, &stale, NOW - 1000);
        let handle = conn.clone();
        let mut lock = pool(conn, RRID);

        let comment = format!("mtui pool {RRID} [testuser]");
        assert!(lock.try_claim(&comment).await.unwrap());
        assert_eq!(
            contents(&handle, POOL_LOCK_PATH).unwrap(),
            format!("{NOW}:testuser:{}:{comment} lease={ME}", pid())
        );
    }

    #[tokio::test]
    async fn reap_if_stale_keeps_an_expired_lease_whose_user_reads_as_ours_only_once_cleaned() {
        let line = format!("{}:test\u{200b}user:4242:lease=dead01", NOW - 100);
        let conn = host_with(TARGET_LOCK_PATH, &line, NOW - 901);
        let handle = conn.clone();
        let mut lock = op(conn);

        assert!(!lock.reap_if_stale().await.unwrap());

        assert_eq!(contents(&handle, TARGET_LOCK_PATH).unwrap(), line);
    }

    #[tokio::test]
    async fn reap_expired_mine_keeps_an_expired_lease_whose_user_reads_as_ours_only_once_cleaned() {
        let line = format!("{}:test\u{200b}user:4242:lease=dead01", NOW - 100);
        let conn = host_with(TARGET_LOCK_PATH, &line, NOW - 901);
        let handle = conn.clone();
        let mut lock = op(conn);

        assert_eq!(lock.reap_expired_mine().await.unwrap(), None);

        assert_eq!(contents(&handle, TARGET_LOCK_PATH).unwrap(), line);
    }

    #[tokio::test]
    async fn this_process_never_reaps_its_own_lapsed_lease() {
        let line = format!("{}:testuser:4242:lease={ME}", NOW - 100);
        let conn = host_with(TARGET_LOCK_PATH, &line, NOW - 5000);
        let handle = conn.clone();
        let mut lock = op(conn);
        assert!(!lock.reap_if_stale().await.unwrap());
        assert_eq!(lock.reap_expired_mine().await.unwrap(), None);
        assert_eq!(contents(&handle, TARGET_LOCK_PATH).unwrap(), line);
    }

    /// A process holding the claim it adopted from `other1`, unrenewed past the
    /// lease, with a second lock of `rrid` in the same process.
    async fn lapsed_adopted_claim(
        rrid: &str,
    ) -> (
        MockConnection,
        String,
        TargetLock<FakeClock>,
        TargetLock<FakeClock>,
    ) {
        let line = format!("{NOW}:testuser:4242:mtui pool {RRID} [x] lease=other1");
        let conn = host_with(POOL_LOCK_PATH, &line, NOW);
        let mut adopter = pool(conn.clone(), RRID);
        adopter.lock("ignored").await.unwrap();
        let mut second = pool(conn.clone(), rrid);
        second.set_lease(adopter.lease.clone());
        conn.set_host_time(NOW + 901);
        (conn, line, adopter, second)
    }

    #[tokio::test]
    async fn an_expired_sweep_keeps_the_adopted_claim_this_process_renews() {
        let (conn, line, adopter, mut sweep) = lapsed_adopted_claim("").await;

        assert_eq!(sweep.reap_expired_mine().await.unwrap(), None);
        assert_eq!(contents(&conn, POOL_LOCK_PATH).as_ref(), Some(&line));

        drop(adopter);
        let removed = sweep.reap_expired_mine().await.unwrap().unwrap();
        assert_eq!(removed.to_lockfile(), line, "no longer held here");
        assert!(conn.file_paths().is_empty(), "{:?}", conn.file_paths());
    }

    #[tokio::test]
    async fn a_claim_on_another_rrid_keeps_the_adopted_claim_this_process_renews() {
        let (conn, line, adopter, mut other) = lapsed_adopted_claim("SUSE:Maintenance:9:9").await;

        assert!(!other.try_claim("mtui pool x").await.unwrap());
        assert_eq!(contents(&conn, POOL_LOCK_PATH).as_ref(), Some(&line));

        drop(adopter);
        assert!(other.try_claim("mtui pool x").await.unwrap());
    }

    #[tokio::test]
    async fn an_expired_claim_that_replaced_the_adopted_one_is_removed() {
        let (conn, _, _adopter, mut sweep) = lapsed_adopted_claim("").await;
        let theirs = "1:testuser:4242:mtui pool SUSE:Maintenance:9:9 [x] lease=dead01";
        let conn = conn
            .with_file(POOL_LOCK_PATH, theirs.as_bytes().to_vec())
            .with_mtime(POOL_LOCK_PATH, NOW);

        let removed = sweep.reap_expired_mine().await.unwrap().unwrap();
        assert_eq!(removed.to_lockfile(), theirs);
        assert!(conn.file_paths().is_empty(), "{:?}", conn.file_paths());
    }

    #[tokio::test]
    async fn an_adopted_claim_spares_no_expired_claim_on_another_host() {
        let (_, _, adopter, _) = lapsed_adopted_claim("").await;
        let theirs = format!("1:testuser:4242:mtui pool {RRID} [x] lease=dead01");
        let h2 = MockConnection::new("h2")
            .with_host_time(NOW + 901)
            .with_file(POOL_LOCK_PATH, theirs.into_bytes())
            .with_mtime(POOL_LOCK_PATH, NOW);
        let mut sweep = pool(h2.clone(), "");
        sweep.set_lease(adopter.lease.clone());

        assert!(sweep.reap_expired_mine().await.unwrap().is_some());
        assert!(h2.file_paths().is_empty(), "{:?}", h2.file_paths());
    }

    #[tokio::test]
    async fn an_adopted_claim_spares_no_expired_operation_lock_beside_it() {
        let claim = format!("{NOW}:testuser:4242:mtui pool {RRID} [x] lease=other1");
        let conn = host_with(POOL_LOCK_PATH, &claim, NOW)
            .with_file(TARGET_LOCK_PATH, b"1:testuser:4242:lease=dead01".to_vec())
            .with_mtime(TARGET_LOCK_PATH, NOW - 901);
        let mut adopter = pool(conn.clone(), "");
        adopter.lock("ignored").await.unwrap();
        let mut sweep = op(conn.clone());
        sweep.set_lease(adopter.lease.clone());

        assert!(sweep.reap_expired_mine().await.unwrap().is_some());
        assert_eq!(contents(&conn, TARGET_LOCK_PATH), None);
        assert_eq!(contents(&conn, POOL_LOCK_PATH), Some(claim));
    }

    #[tokio::test]
    async fn a_lease_exactly_lease_age_old_is_live() {
        let line = format!("{}:testuser:4242:lease=dead01", NOW - 100);
        let conn = host_with(TARGET_LOCK_PATH, &line, NOW - 900);
        let handle = conn.clone();
        let mut lock = op(conn);
        assert!(!lock.reap_if_stale().await.unwrap());
        assert_eq!(contents(&handle, TARGET_LOCK_PATH).unwrap(), line);
    }

    #[tokio::test]
    async fn a_live_lease_is_never_reaped_whatever_its_timestamp() {
        let ten_days_ago = NOW - 10 * 86_400;
        for user in ["testuser", "alice"] {
            let line = format!("{ten_days_ago}:{user}:4242:lease=dead01");
            let conn = host_with(TARGET_LOCK_PATH, &line, NOW - 10);
            let handle = conn.clone();
            let mut lock = op(conn);
            assert!(!lock.try_claim("").await.unwrap(), "{user}");
            assert_eq!(contents(&handle, TARGET_LOCK_PATH).unwrap(), line);
        }
    }

    #[tokio::test]
    async fn an_unleased_line_keeps_the_timestamp_rule() {
        let young = format!("{}:alice:4242", NOW - 3600);
        let conn = host_with(TARGET_LOCK_PATH, &young, NOW - 100_000);
        let handle = conn.clone();
        assert!(!op(conn).reap_if_stale().await.unwrap());
        assert_eq!(contents(&handle, TARGET_LOCK_PATH).unwrap(), young);

        let old = format!("{}:alice:4242", NOW - 90_000);
        let conn = host_with(TARGET_LOCK_PATH, &old, NOW);
        let handle = conn.clone();
        assert!(op(conn).reap_if_stale().await.unwrap());
        assert!(handle.file_paths().is_empty(), "{:?}", handle.file_paths());
    }

    #[tokio::test]
    async fn a_contended_expired_lease_points_at_unlock_force() {
        let line = format!("{}:alice:4242:lease=dead01", NOW - 3600);
        let mut lock = op(host_with(TARGET_LOCK_PATH, &line, NOW - 10_000));
        assert!(matches!(
            lock.lock("").await,
            Err(HostError::TargetLocked(_))
        ));
        let owner = lock.loaded_owner();
        assert!(owner.lease_expired);
        let reason = contended_lock_reason(&owner, "testuser", ContendedSurface::Repl);
        assert!(
            reason.contains("whose lease expired") && reason.contains("unlock --force"),
            "{reason}"
        );

        let live = format!("{}:alice:4242:lease=dead01", NOW - 3600);
        let mut lock = op(host_with(TARGET_LOCK_PATH, &live, NOW - 10));
        assert!(lock.lock("").await.is_err());
        assert!(!lock.loaded_owner().lease_expired);
    }

    #[tokio::test]
    async fn another_users_expired_lease_is_reported_and_left_under_the_stale_age() {
        let line = format!("{}:alice:4242:lease=dead01", NOW - 3600);
        let conn = host_with(TARGET_LOCK_PATH, &line, NOW - 10_000);
        let handle = conn.clone();
        let mut lock = op(conn);
        assert!(!lock.reap_if_stale().await.unwrap());
        assert_eq!(contents(&handle, TARGET_LOCK_PATH).unwrap(), line);
        let row = lock.snapshot().await.unwrap();
        assert_eq!(row.lease, Some(LeaseState::Expired));
        assert_eq!(row.lease_age_secs, Some(10_000));
        assert_eq!(row.instance.as_deref(), Some("dead01"));
        assert!(!row.this_process);
        assert_eq!(row.comment, "", "the token is not comment text");

        let old = format!("{}:alice:4242:lease=dead01", NOW - 90_000);
        let conn = host_with(TARGET_LOCK_PATH, &old, NOW - 10_000);
        let handle = conn.clone();
        assert!(op(conn).reap_if_stale().await.unwrap());
        assert!(handle.file_paths().is_empty());
    }

    #[tokio::test]
    async fn the_local_clock_never_judges_a_lease() {
        for skew in [NOW + 86_400, NOW - 86_400] {
            let line = format!("{NOW}:testuser:4242:lease=dead01");
            let conn = host_with(TARGET_LOCK_PATH, &line, NOW - 10);
            let handle = conn.clone();
            assert!(!op_at(conn, &cfg(), skew).reap_if_stale().await.unwrap());
            assert_eq!(contents(&handle, TARGET_LOCK_PATH).unwrap(), line, "{skew}");

            let conn = host_with(TARGET_LOCK_PATH, &line, NOW - 1000);
            let handle = conn.clone();
            assert!(op_at(conn, &cfg(), skew).reap_if_stale().await.unwrap());
            assert!(handle.file_paths().is_empty(), "{skew}");
        }
    }

    /// The reap mutex of the operation lock.
    fn mutex() -> PathBuf {
        PathBuf::from(format!("{TARGET_LOCK_PATH}.reap"))
    }

    /// The exclusive write that takes the reap mutex.
    fn take_mutex() -> MockSftpOp {
        MockSftpOp::Write {
            path: mutex(),
            exclusive: true,
        }
    }

    /// With no host clock, a line still renewed within a day is kept whatever
    /// its timestamp; past a day by both, or with no mtime at all, the
    /// timestamp rule decides.
    #[tokio::test]
    async fn an_unknown_host_clock_falls_back_to_the_timestamp_and_the_mtime() {
        let old = format!("{}:testuser:4242:lease=dead01", NOW - 2 * 86_400);
        let unclocked = |line: &str| {
            MockConnection::new("h1").with_file(TARGET_LOCK_PATH, line.as_bytes().to_vec())
        };

        let conn = unclocked(&old).with_mtime(TARGET_LOCK_PATH, NOW - 10);
        let handle = conn.clone();
        let mut lock = op(conn);
        assert!(!lock.reap_if_stale().await.unwrap(), "renewed 10s ago");
        assert_eq!(contents(&handle, TARGET_LOCK_PATH).unwrap(), old);
        assert_eq!(
            lock.snapshot().await.unwrap().lease,
            Some(LeaseState::Unknown)
        );

        let conn = unclocked(&old).with_mtime(TARGET_LOCK_PATH, NOW - 5000);
        let handle = conn.clone();
        assert!(
            !op(conn).reap_if_stale().await.unwrap(),
            "renewed past the lease but within a day"
        );
        assert_eq!(contents(&handle, TARGET_LOCK_PATH).unwrap(), old);

        let conn = unclocked(&old).with_mtime(TARGET_LOCK_PATH, NOW - 86_401);
        let handle = conn.clone();
        assert!(op(conn).reap_if_stale().await.unwrap(), "both over a day");
        assert!(handle.file_paths().is_empty());

        let young = format!("{}:testuser:4242:lease=dead01", NOW - 3600);
        let conn = unclocked(&young);
        let handle = conn.clone();
        assert!(
            !op(conn).reap_if_stale().await.unwrap(),
            "no mtime, timestamp young"
        );
        assert_eq!(contents(&handle, TARGET_LOCK_PATH).unwrap(), young);
        let conn = unclocked(&old);
        let handle = conn.clone();
        assert!(
            op(conn).reap_if_stale().await.unwrap(),
            "no mtime, timestamp old"
        );
        assert!(handle.file_paths().is_empty());
    }

    #[tokio::test]
    async fn a_line_swapped_after_the_judgement_survives_the_reap() {
        let stale = format!("{}:testuser:4242:lease=dead01", NOW - 100);
        let fresh = format!("{NOW}:alice:77:lease=new001");
        let conn = host_with(TARGET_LOCK_PATH, &stale, NOW - 1000).with_plant_before(
            take_mutex(),
            TARGET_LOCK_PATH,
            Some(fresh.as_bytes().to_vec()),
            None,
        );
        let handle = conn.clone();
        assert!(!op(conn).reap_if_stale().await.unwrap());
        assert_eq!(contents(&handle, TARGET_LOCK_PATH).unwrap(), fresh);
        assert_eq!(handle.file_paths(), vec![PathBuf::from(TARGET_LOCK_PATH)]);
    }

    #[tokio::test]
    async fn a_line_renewed_after_the_judgement_survives_the_reap() {
        let stale = format!("{}:testuser:4242:lease=dead01", NOW - 100);
        let conn = host_with(TARGET_LOCK_PATH, &stale, NOW - 1000).with_plant_before(
            take_mutex(),
            TARGET_LOCK_PATH,
            Some(stale.as_bytes().to_vec()),
            Some(NOW),
        );
        let handle = conn.clone();
        assert!(!op(conn).reap_if_stale().await.unwrap());
        assert_eq!(contents(&handle, TARGET_LOCK_PATH).unwrap(), stale);
        assert_eq!(handle.mtime_of(TARGET_LOCK_PATH), Some(NOW));
        assert_eq!(handle.file_paths(), vec![PathBuf::from(TARGET_LOCK_PATH)]);
    }

    /// A line falling to the timestamp rule is renewed after its lease was
    /// judged, before the reap re-reads it: the reap compares against the judged mtime.
    #[tokio::test]
    async fn a_line_renewed_before_the_timestamp_rule_survives_the_reap() {
        let theirs = format!("{}:alice:4242:lease=dead01", NOW - 2 * 86_400);
        let renewed_after_judging = |conn: MockConnection| {
            conn.with_plant_before_nth(
                MockSftpOp::Open(PathBuf::from(TARGET_LOCK_PATH)),
                2,
                TARGET_LOCK_PATH,
                Some(theirs.as_bytes().to_vec()),
                Some(NOW - 5),
            )
        };
        let expired = renewed_after_judging(host_with(TARGET_LOCK_PATH, &theirs, NOW - 1000));
        let unknown = renewed_after_judging(
            MockConnection::new("h1")
                .with_file(TARGET_LOCK_PATH, theirs.as_bytes().to_vec())
                .with_mtime(TARGET_LOCK_PATH, NOW - 2 * 86_400),
        );
        for (case, conn) in [("expired", expired), ("unknown", unknown)] {
            let handle = conn.clone();
            assert!(!op(conn).reap_if_stale().await.unwrap(), "{case}");
            assert_eq!(
                contents(&handle, TARGET_LOCK_PATH).unwrap(),
                theirs,
                "{case}"
            );
            assert_eq!(handle.mtime_of(TARGET_LOCK_PATH), Some(NOW - 5), "{case}");
        }

        let swapped = format!("{}:bob:77:lease=new001", NOW - 2 * 86_400);
        let conn = host_with(TARGET_LOCK_PATH, &theirs, NOW - 1000).with_plant_before_nth(
            MockSftpOp::Open(PathBuf::from(TARGET_LOCK_PATH)),
            2,
            TARGET_LOCK_PATH,
            Some(swapped.as_bytes().to_vec()),
            None,
        );
        let handle = conn.clone();
        assert!(!op(conn).reap_if_stale().await.unwrap());
        assert_eq!(contents(&handle, TARGET_LOCK_PATH).unwrap(), swapped);
        assert!(!handle.sftp_ops().contains(&take_mutex()), "not judged");
    }

    /// An expired lease of mine under a reap mutex aged `mutex_age`.
    fn with_mutex(mutex_age: Option<u64>) -> MockConnection {
        let stale = format!("{}:testuser:4242:lease=dead01", NOW - 100);
        let conn = host_with(TARGET_LOCK_PATH, &stale, NOW - 1000)
            .with_file(mutex(), b"reap alice x-1-1\n".to_vec());
        match mutex_age {
            Some(age) => conn.with_mtime(mutex(), NOW - age),
            None => conn,
        }
    }

    #[tokio::test]
    async fn a_reap_in_progress_elsewhere_leaves_the_lock_alone() {
        let conn = with_mutex(Some(10));
        let handle = conn.clone();
        assert!(!op(conn).reap_if_stale().await.unwrap());
        assert!(contents(&handle, TARGET_LOCK_PATH).is_some());
        assert!(handle.file_contents(mutex()).is_some(), "not ours to clear");
        assert!(
            !handle
                .sftp_ops()
                .contains(&MockSftpOp::Remove(PathBuf::from(TARGET_LOCK_PATH)))
        );
    }

    #[tokio::test]
    async fn a_reap_mutex_past_its_ttl_is_removed_and_the_reap_deferred() {
        let conn = with_mutex(Some(REAP_MUTEX_TTL_SECS));
        let handle = conn.clone();
        assert!(!op(conn).reap_if_stale().await.unwrap());
        assert!(
            handle.file_contents(mutex()).is_some(),
            "exactly the TTL: busy"
        );

        let conn = with_mutex(Some(REAP_MUTEX_TTL_SECS + 1));
        let handle = conn.clone();
        let mut lock = op(conn);
        assert!(!lock.reap_if_stale().await.unwrap(), "deferred");
        assert!(contents(&handle, TARGET_LOCK_PATH).is_some());
        assert!(
            handle.file_contents(mutex()).is_none(),
            "the dead mutex is gone"
        );
        assert!(lock.reap_if_stale().await.unwrap(), "the next try reaps");
        assert!(handle.file_paths().is_empty(), "{:?}", handle.file_paths());
    }

    #[tokio::test]
    async fn a_reap_mutex_of_unknown_age_is_busy() {
        let no_mtime = with_mutex(None);
        let no_clock = MockConnection::new("h1")
            .with_file(
                TARGET_LOCK_PATH,
                format!("{}:testuser:4242", NOW - 90_000).into_bytes(),
            )
            .with_file(mutex(), b"reap alice x-1-1\n".to_vec())
            .with_mtime(mutex(), 1);
        for conn in [no_mtime, no_clock] {
            let handle = conn.clone();
            assert!(!op(conn).reap_if_stale().await.unwrap());
            assert!(handle.file_contents(mutex()).is_some());
            assert!(contents(&handle, TARGET_LOCK_PATH).is_some());
        }
    }

    #[tokio::test]
    async fn a_reaper_that_lost_its_mutex_removes_nothing() {
        let stale = format!("{}:testuser:4242:lease=dead01", NOW - 100);
        let foreign = b"reap alice other-9-9\n".to_vec();
        let conn = host_with(TARGET_LOCK_PATH, &stale, NOW - 1000).with_plant_before(
            MockSftpOp::Open(mutex()),
            mutex(),
            Some(foreign.clone()),
            None,
        );
        let handle = conn.clone();
        assert!(!op(conn).reap_if_stale().await.unwrap());
        assert_eq!(contents(&handle, TARGET_LOCK_PATH).unwrap(), stale);
        assert_eq!(handle.file_contents(mutex()), Some(foreign));
    }

    #[tokio::test]
    async fn a_lock_gone_under_the_mutex_counts_as_reaped() {
        let stale = format!("{}:testuser:4242:lease=dead01", NOW - 100);
        let conn = host_with(TARGET_LOCK_PATH, &stale, NOW - 1000).with_plant_before(
            take_mutex(),
            TARGET_LOCK_PATH,
            None,
            None,
        );
        let handle = conn.clone();
        assert!(op(conn).reap_if_stale().await.unwrap());
        assert!(handle.file_paths().is_empty(), "{:?}", handle.file_paths());
    }

    #[tokio::test]
    async fn a_reread_error_under_the_mutex_releases_it_and_propagates() {
        let stale = format!("{}:testuser:4242:lease=dead01", NOW - 100);
        let conn = host_with(TARGET_LOCK_PATH, &stale, NOW - 1000);
        let handle = conn.clone();
        let mut lock = op(conn);
        lock.load().await.unwrap();
        let judged_mtime = Some(NOW - 1000);
        let bytes = lock.loaded.clone();
        lock.connection = Box::new(handle.clone().with_open_error(TARGET_LOCK_PATH));
        assert!(lock.remove_judged(&bytes, judged_mtime).await.is_err());
        assert!(handle.file_contents(mutex()).is_none(), "released");
        assert_eq!(contents(&handle, TARGET_LOCK_PATH).unwrap(), stale);
    }

    #[tokio::test]
    async fn the_keeper_renews_over_its_own_connection() {
        let conn = MockConnection::new("h1").with_host_time(NOW);
        let handle = conn.clone();
        let mut lock = op(conn);
        lock.lock("").await.unwrap();
        assert!(
            handle.commands().iter().any(|c| c.starts_with("touch ")),
            "{:?}",
            handle.commands()
        );
        assert!(
            !handle
                .commands_on(handle.conn_id())
                .iter()
                .any(|c| c.starts_with("touch ")),
            "touched over the lock's connection"
        );
    }

    #[tokio::test]
    async fn a_keeperless_peer_never_reaps_a_live_lease() {
        let line = format!("{}:alice:4242:lease=live01", NOW - 2 * 86_400);
        let conn = host_with(TARGET_LOCK_PATH, &line, NOW - 10);
        let handle = conn.clone();
        let mut lock = op(conn);
        lock.set_lease(None);
        assert!(!lock.reap_if_stale().await.unwrap());
        assert_eq!(contents(&handle, TARGET_LOCK_PATH).unwrap(), line);
        assert_eq!(lock.snapshot().await.unwrap().lease, Some(LeaseState::Live));
    }

    #[tokio::test]
    async fn a_keeperless_peer_leaves_its_own_users_expired_lease_to_the_timestamp_rule() {
        let young = format!("{}:testuser:4242:lease=dead01", NOW - 3600);
        let conn = host_with(TARGET_LOCK_PATH, &young, NOW - 5000);
        let handle = conn.clone();
        let mut lock = op(conn);
        lock.set_lease(None);
        assert!(!lock.reap_if_stale().await.unwrap());
        assert_eq!(contents(&handle, TARGET_LOCK_PATH).unwrap(), young);
        assert_eq!(lock.reap_expired_mine().await.unwrap(), None);

        let old = format!("{}:testuser:4242:lease=dead01", NOW - 90_000);
        let conn = host_with(TARGET_LOCK_PATH, &old, NOW - 5000);
        let handle = conn.clone();
        let mut lock = op(conn);
        lock.set_lease(None);
        assert!(lock.reap_if_stale().await.unwrap());
        assert!(handle.file_paths().is_empty());
    }

    #[tokio::test]
    async fn a_leased_operation_lock_holds_its_comment_text_only() {
        let conn = MockConnection::new("h1").with_host_time(NOW);
        let handle = conn.clone();
        let mut lock = op(conn);
        lock.lock("").await.unwrap();
        assert!(lock.holds_unmarked(), "the token is not a comment");
        assert_eq!(lock.held_comment().as_deref(), Some(""));

        // A reboot wipes /var/lock; the lifecycle re-applies the held comment.
        let reapplied = lock.held_comment().unwrap();
        handle
            .clone()
            .sftp_remove(Path::new(TARGET_LOCK_PATH))
            .await
            .unwrap();
        lock.lock(&reapplied).await.unwrap();
        let line = contents(&handle, TARGET_LOCK_PATH).unwrap();
        assert_eq!(line.matches("lease=").count(), 1, "{line}");

        lock.lock("reservation").await.unwrap();
        assert!(!lock.holds_unmarked());
        lock.lock("").await.unwrap();
        assert_eq!(
            contents(&handle, TARGET_LOCK_PATH).unwrap(),
            format!("{NOW}:testuser:{}:reservation lease={ME}", pid()),
            "an operation re-lock keeps the reservation"
        );
    }

    #[tokio::test]
    async fn a_wiped_reservation_is_put_back_with_its_lease() {
        let conn = MockConnection::new("h1").with_host_time(NOW);
        let handle = conn.clone();
        let mut lock = op(conn);
        lock.lock("my test").await.unwrap();
        handle
            .clone()
            .sftp_remove(Path::new(TARGET_LOCK_PATH))
            .await
            .unwrap();

        lock.lock("").await.unwrap();

        assert_eq!(
            contents(&handle, TARGET_LOCK_PATH).unwrap(),
            format!("{NOW}:testuser:{}:my test lease={ME}", pid())
        );
        assert_eq!(lock.held_comment().as_deref(), Some("my test"));
    }

    #[tokio::test]
    async fn a_lease_under_a_comment_with_a_line_break_is_renewed() {
        let conn = MockConnection::new("h1").with_host_time(NOW);
        let handle = conn.clone();
        let mut lock = op(conn);

        lock.lock("a\nb").await.unwrap();
        let keeper = lock.lease.clone().unwrap();
        keeper.renew_all().await;

        assert!(keeper.is_registered("h1", lock.id));
        assert_eq!(
            contents(&handle, TARGET_LOCK_PATH).unwrap(),
            format!("{NOW}:testuser:{}:a b lease={ME}", pid())
        );
    }

    #[tokio::test]
    async fn a_hostile_long_comment_is_written_unleased_as_given() {
        use mtui_types::fixtures::hostile_inline;
        let comment = format!("{}{}", hostile_inline(300), "x".repeat(50));
        let conn = MockConnection::new("h1")
            .with_host_time(NOW)
            .with_failing_touch();
        let handle = conn.clone();
        let mut lock = op(conn);

        lock.lock(&comment).await.unwrap();

        assert_eq!(
            contents(&handle, TARGET_LOCK_PATH).unwrap(),
            format!("{NOW}:testuser:{}:{comment}", pid())
        );
    }

    #[tokio::test]
    async fn a_host_whose_touch_fails_gets_unleased_lines() {
        let conn = MockConnection::new("h1")
            .with_host_time(NOW)
            .with_failing_touch();
        let handle = conn.clone();
        let mut lock = op(conn);
        lock.lock("").await.unwrap();
        let unleased = format!("{NOW}:testuser:{}", pid());
        assert_eq!(contents(&handle, TARGET_LOCK_PATH).unwrap(), unleased);
        assert!(lock.lease.as_ref().unwrap().unleasable("h1"));
        assert!(!lock.lease.as_ref().unwrap().is_registered("h1", lock.id));

        lock.unlock(false).await.unwrap();
        let writes_before = handle.sftp_ops().len();
        lock.lock("").await.unwrap();
        assert_eq!(contents(&handle, TARGET_LOCK_PATH).unwrap(), unleased);
        let writes = handle.sftp_ops()[writes_before..]
            .iter()
            .filter(|op| matches!(op, MockSftpOp::Write { .. }))
            .count();
        assert_eq!(writes, 1, "written unleased at once, not re-stamped");
    }

    #[tokio::test]
    async fn only_leased_holds_are_registered_and_release_deregisters() {
        let unleased = format!("{NOW}:testuser:4242:mtui pool {RRID} [x]");
        let mut adopted = pool(host_with(POOL_LOCK_PATH, &unleased, NOW), RRID);
        adopted.lock("ignored").await.unwrap();
        assert!(adopted.holds());
        assert!(
            !adopted
                .lease
                .as_ref()
                .unwrap()
                .is_registered("h1", adopted.id),
            "an adopted unleased claim is not renewed"
        );

        let leased = format!("{NOW}:testuser:4242:mtui pool {RRID} [x] lease=other1");
        let conn = host_with(POOL_LOCK_PATH, &leased, NOW);
        let handle = conn.clone();
        let mut adopted = pool(conn, RRID);
        adopted.lock("ignored").await.unwrap();
        assert_eq!(
            contents(&handle, POOL_LOCK_PATH).unwrap(),
            leased,
            "adopted as is"
        );
        let keeper = adopted.lease.clone().unwrap();
        assert!(keeper.is_registered("h1", adopted.id));
        adopted.unlock(false).await.unwrap();
        assert!(
            !keeper.is_registered("h1", adopted.id),
            "unlock deregisters"
        );

        let mut lock = op(MockConnection::new("h1").with_host_time(NOW));
        lock.lock("").await.unwrap();
        let (keeper, id) = (lock.lease.clone().unwrap(), lock.id);
        assert!(keeper.is_registered("h1", id));
        drop(lock);
        assert!(!keeper.is_registered("h1", id), "drop deregisters");
    }
}
