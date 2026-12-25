//! A scriptable [`Connection`] test double.
//!
//! Host access is mocked rather than hitting real sshd, so unit tests run
//! entirely offline. [`MockConnection`] records every command issued (for
//! ordering / fan-out assertions), serves canned [`CommandLog`] responses keyed
//! by command, and can be scripted to fail one so the retry / timeout paths are
//! testable.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use mtui_types::hostlog::CommandLog;

#[cfg(feature = "shell")]
use super::ShellChannel;
use super::sftp_session::SftpSession;
use super::{CommandTimeout, Connection, SftpRead};
use crate::error::{HostError, Result};

/// The outcome scripted for a command run against a [`MockConnection`].
#[derive(Debug, Clone)]
enum Outcome {
    /// Return this command log.
    Ok(CommandLog),
    /// Fail the run with a timeout for the command.
    #[cfg(test)]
    Timeout,
    /// Fail the run with a non-timeout transport error for the command.
    #[cfg(test)]
    RunError,
}

/// An SFTP operation observed by a [`MockConnection`], recorded in order so
/// tests can assert exactly what a caller did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MockSftpOp {
    /// `sftp_put(local, remote)`.
    Put {
        /// The local source path.
        local: PathBuf,
        /// The remote destination path.
        remote: PathBuf,
    },
    /// `sftp_put_bytes(data, remote)`. Records the bytes as well as the length,
    /// so a fan-out read-once test can assert every host got the *identical*
    /// payload — length alone cannot catch a same-length corrupted buffer.
    PutBytes {
        /// The number of bytes dispatched.
        len: usize,
        /// The dispatched payload itself.
        data: Vec<u8>,
        /// The remote destination path.
        remote: PathBuf,
    },
    /// `sftp_get(remote, local)`.
    Get {
        /// The remote source path.
        remote: PathBuf,
        /// The local destination path.
        local: PathBuf,
    },
    /// `sftp_get_folder(remote, local)`.
    GetFolder {
        /// The remote source folder.
        remote: PathBuf,
        /// The local destination folder.
        local: PathBuf,
    },
    /// `listdir(path)` on a batched SFTP session.
    Listdir(PathBuf),
    /// `sftp_open(path)`.
    Open(PathBuf),
    /// `sftp_read_capped(path, max_bytes)`.
    ReadCapped {
        /// The remote path read.
        path: PathBuf,
        /// The requested budget (`0` = unlimited).
        max_bytes: usize,
    },
    /// `sftp_write(path, .., exclusive)`.
    Write {
        /// The remote path written.
        path: PathBuf,
        /// Whether the write was an exclusive (atomic-create) write.
        exclusive: bool,
    },
    /// `sftp_append(path, ..)`.
    Append(PathBuf),
    /// `sftp_remove(path)`.
    Remove(PathBuf),
    /// `readlink(path)` on a batched SFTP session.
    Readlink(PathBuf),
    /// `sftp_mtime(path)`.
    Mtime(PathBuf),
}

/// A command or SFTP operation, as [`MockConnection::events`] interleaves them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MockEvent {
    /// A command passed to `run`.
    Command(String),
    /// An SFTP operation.
    Sftp(MockSftpOp),
}

/// A change another actor makes to a file just before an SFTP op, see
/// [`MockConnection::with_plant_before`]: `None` contents deletes the file.
#[derive(Debug, Clone)]
struct Plant {
    trigger: MockSftpOp,
    /// Matching ops still to let through before this one fires.
    skip: usize,
    path: PathBuf,
    contents: Option<Vec<u8>>,
    mtime: Option<u64>,
}

/// Source of [`MockConnection::conn_id`]s.
static NEXT_CONN_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// A scriptable, in-memory [`Connection`] implementation for tests.
///
/// Construct with [`MockConnection::new`], script responses with the `with_*`
/// builders, then inspect issued commands via
/// [`commands`](MockConnection::commands).
#[derive(Debug, Clone)]
pub struct MockConnection {
    hostname: String,
    /// Per-command scripted outcomes.
    responses: HashMap<String, Outcome>,
    /// See [`with_response_from`](Self::with_response_from).
    responses_from: HashMap<String, (usize, Outcome)>,
    /// The command [`with_unsent`](Self::with_unsent) keeps from the host.
    unsent: Option<String>,
    /// See [`with_response_after_reboot`](Self::with_response_after_reboot).
    responses_after_reboot: HashMap<String, Outcome>,
    /// Fallback outcome when a command has no scripted response.
    default: Outcome,
    /// See [`with_run_delay`](Self::with_run_delay).
    run_delay: std::time::Duration,
    /// Whether the transport reports as active.
    active: bool,
    /// The per-command no-output window, as last set via
    /// [`set_command_timeout`](Connection::set_command_timeout). Shared so a
    /// test holding a clone observes what the target pushed to the live
    /// connection.
    command_timeout: Arc<Mutex<CommandTimeout>>,
    /// Commands issued, in order. Shared so `Clone`d handles observe the same
    /// log: a `Box<dyn Connection>` may be moved but tests keep a handle.
    issued: Arc<Mutex<Vec<String>>>,
    /// Set once [`close`](Connection::close) has been called.
    closed: Arc<Mutex<bool>>,
    /// See [`with_blocking_close`](Self::with_blocking_close).
    block_close: Option<Arc<tokio::sync::Notify>>,
    /// See [`with_close_delay`](Self::with_close_delay).
    close_delay: Option<std::time::Duration>,
    /// See [`with_blocking_sftp_remove`](Self::with_blocking_sftp_remove).
    block_sftp_remove: Option<Arc<tokio::sync::Notify>>,
    /// See [`with_blocking_sftp_append`](Self::with_blocking_sftp_append).
    block_sftp_append: Option<Arc<tokio::sync::Notify>>,
    /// See [`with_failing_close`](Self::with_failing_close).
    close_fails: bool,
    /// Number of times [`reconnect`](Connection::reconnect) has been called.
    reconnects: Arc<Mutex<usize>>,
    /// When `true`, [`reconnect`](Connection::reconnect) fails.
    reconnect_fails: bool,
    /// See [`with_reconnect_delay`](Self::with_reconnect_delay).
    reconnect_delay: std::time::Duration,
    fire_and_forget_fails: bool,
    /// File contents planted into the in-memory filesystem when
    /// [`fire_and_forget`](Connection::fire_and_forget) dispatches, modelling
    /// an external actor winning a race the reboot opens (e.g. another tester
    /// claiming `/var/lock` while the host is down). Applied synchronously
    /// inside the dispatch — after `update_lock`, before the post-reboot
    /// re-take — so the test is deterministic with no sleep or poll.
    fire_plants: HashMap<PathBuf, Option<Vec<u8>>>,
    /// The `(retry, backoff)` args of the most recent
    /// [`reconnect`](Connection::reconnect) call, so a test can assert the
    /// caller passed the expected budget (reboot's `(retries, true)` vs. a
    /// fast-path `(0, false)`).
    last_reconnect_args: Arc<Mutex<Option<(usize, bool)>>>,
    /// Commands dispatched via [`fire_and_forget`](Connection::fire_and_forget).
    fired: Arc<Mutex<Vec<String>>>,
    /// SFTP operations observed, in order.
    sftp_ops: Arc<Mutex<Vec<MockSftpOp>>>,
    /// Commands and SFTP operations in the one order they arrived.
    events: Arc<Mutex<Vec<MockEvent>>>,
    /// Batched SFTP session opens, shared across `Clone`s so a test observes
    /// every one regardless of which handle opened it.
    sftp_sessions: Arc<Mutex<usize>>,
    /// See [`with_sftp_session_delay`](Self::with_sftp_session_delay).
    sftp_session_delay: std::time::Duration,
    /// See [`with_sftp_session_error`](Self::with_sftp_session_error).
    sftp_session_error: Option<String>,
    /// See [`with_sftp_read_delay`](Self::with_sftp_read_delay).
    sftp_read_delay: std::time::Duration,
    /// See [`with_sftp_path_delay`](Self::with_sftp_path_delay).
    sftp_path_delays: HashMap<PathBuf, std::time::Duration>,
    /// See [`with_cancel_on_sftp_session`](Self::with_cancel_on_sftp_session).
    cancel_on_sftp_session: Option<tokio_util::sync::CancellationToken>,
    /// See [`with_cancel_on_command`](Self::with_cancel_on_command).
    cancel_on_command: Option<(String, tokio_util::sync::CancellationToken)>,
    /// Canned directory listings keyed by remote path (for `listdir` /
    /// `sftp_get_folder`).
    listings: HashMap<PathBuf, Vec<String>>,
    /// File contents keyed by remote path. Shared + mutable so `sftp_write`
    /// creates/overwrites entries a later `sftp_open` observes, which is what
    /// makes the lock protocol (exclusive create, reconcile, read-back)
    /// testable end-to-end.
    files: Arc<Mutex<HashMap<PathBuf, Vec<u8>>>>,
    /// Canned symlink targets keyed by remote path (for `readlink`).
    links: HashMap<PathBuf, String>,
    /// See [`with_non_link`](Self::with_non_link).
    non_links: HashSet<PathBuf>,
    /// See [`with_mtime`](Self::with_mtime). Shared, so a `touch` or a
    /// rename on one clone is seen by every other.
    mtimes: Arc<Mutex<HashMap<PathBuf, u64>>>,
    /// See [`with_host_time`](Self::with_host_time).
    host_time: Option<Arc<Mutex<u64>>>,
    /// See [`with_failing_touch`](Self::with_failing_touch).
    touch_fails: bool,
    /// See [`with_blocking_command`](Self::with_blocking_command).
    block_command: Option<(String, Arc<tokio::sync::Notify>)>,
    /// See [`with_plant_before`](Self::with_plant_before).
    plants: Arc<Mutex<Vec<Plant>>>,
    /// This handle's identity: plain `Clone` keeps it, `clone_box` mints a new
    /// one, so a command can be traced to the handle that ran it.
    conn_id: u64,
    /// Every command run, with the id of the handle that ran it.
    issued_on: Arc<Mutex<Vec<(u64, String)>>>,
    /// How many handles [`clone_detached`](Connection::clone_detached) minted.
    detached: Arc<std::sync::atomic::AtomicUsize>,
    /// See [`with_panic_on_run`](Self::with_panic_on_run).
    panic_on_run: Option<(String, usize)>,
    /// Size attribute the server reports for `sftp_read_capped`, overriding the
    /// stored length; `None` models a server that omits it.
    size_attrs: HashMap<PathBuf, Option<u64>>,
    /// See [`failing_sftp_remove`](Self::failing_sftp_remove).
    sftp_remove_fails: bool,
    /// See [`failing_first_sftp_removes`](Self::failing_first_sftp_removes).
    sftp_removes_to_fail: usize,
    /// See `not_found_sftp_remove`.
    sftp_remove_not_found: bool,
    /// See [`failing_sftp_get`](Self::failing_sftp_get).
    sftp_get_fails: bool,
    /// See [`with_changing_boot_id`](Self::with_changing_boot_id); `None`
    /// leaves the probe on the normal response map.
    boot_id_counter: Option<Arc<Mutex<u64>>>,
    /// See [`with_exclusive_write_error`](Self::with_exclusive_write_error).
    exclusive_write_errors: HashMap<PathBuf, String>,
    /// See [`with_exclusive_write_timeout`](Self::with_exclusive_write_timeout).
    exclusive_write_timeouts: HashSet<PathBuf>,
    /// See [`with_overwrite_error`](Self::with_overwrite_error).
    overwrite_errors: HashSet<PathBuf>,
    /// See [`with_exclusive_write_left_empty`](Self::with_exclusive_write_left_empty).
    exclusive_writes_left_empty: HashSet<PathBuf>,
    /// See [`with_exclusive_write_unanswered`](Self::with_exclusive_write_unanswered).
    exclusive_writes_unanswered: HashSet<PathBuf>,
    /// See [`with_open_error_after_create`](Self::with_open_error_after_create).
    open_errors_after_create: HashSet<PathBuf>,
    /// Whether the next open of such a path fails.
    open_error_armed: Arc<std::sync::atomic::AtomicBool>,
    /// See [`with_sftp_append_error`](Self::with_sftp_append_error).
    sftp_append_errors: HashSet<PathBuf>,
    /// See [`with_sftp_put_failure`](Self::with_sftp_put_failure).
    fail_sftp_put: Option<String>,
    /// See [`with_upload_failed`](Self::with_upload_failed).
    upload_failed: Option<String>,
    /// See [`with_missing_dir`](Self::with_missing_dir).
    missing_dirs: HashSet<PathBuf>,
    /// See [`with_open_error`](Self::with_open_error).
    sftp_open_errors: HashSet<PathBuf>,
    /// See `with_open_timeout`.
    sftp_open_timeouts: HashSet<PathBuf>,
    /// See [`with_nth_open_timeout`](Self::with_nth_open_timeout).
    nth_open_timeouts: HashSet<(PathBuf, usize)>,
    /// See [`with_link_lost_on_open`](Self::with_link_lost_on_open).
    link_lost_on_open: Option<(PathBuf, usize)>,
    /// Set once that loss happened, until a reconnect; shared, as the clones
    /// ride one link.
    link_lost: Arc<std::sync::atomic::AtomicBool>,
    /// See `with_transient_listdir_failures`. The count is shared, so it
    /// decrements across `Clone`d handles.
    listdir_transient_failures: Arc<Mutex<HashMap<PathBuf, u32>>>,
    /// See [`with_shell_output`](Self::with_shell_output).
    #[cfg(feature = "shell")]
    shell_output: Vec<Vec<u8>>,
    /// PTY sizes requested via [`shell`](Connection::shell), in order.
    #[cfg(feature = "shell")]
    shell_spawns: Arc<Mutex<Vec<(u32, u32)>>>,
    /// Bytes written to spawned shells, concatenated across all channels.
    #[cfg(feature = "shell")]
    shell_input: Arc<Mutex<Vec<u8>>>,
    /// Resize requests observed via [`ShellChannel::resize`], in order.
    #[cfg(feature = "shell")]
    shell_resizes: Arc<Mutex<Vec<(u32, u32)>>>,
}

impl MockConnection {
    /// Creates a mock for `hostname` whose default response is an empty,
    /// successful [`CommandLog`] (exit code 0).
    #[must_use]
    pub fn new(hostname: impl Into<String>) -> Self {
        Self {
            hostname: hostname.into(),
            responses: HashMap::new(),
            responses_from: HashMap::new(),
            unsent: None,
            responses_after_reboot: HashMap::new(),
            default: Outcome::Ok(CommandLog::new("", "", "", 0, 0)),
            run_delay: std::time::Duration::ZERO,
            active: true,
            command_timeout: Arc::new(Mutex::new(CommandTimeout::default())),
            issued: Arc::new(Mutex::new(Vec::new())),
            closed: Arc::new(Mutex::new(false)),
            block_close: None,
            close_delay: None,
            block_sftp_remove: None,
            block_sftp_append: None,
            close_fails: false,
            reconnects: Arc::new(Mutex::new(0)),
            reconnect_fails: false,
            reconnect_delay: std::time::Duration::ZERO,
            fire_and_forget_fails: false,
            fire_plants: HashMap::new(),
            last_reconnect_args: Arc::new(Mutex::new(None)),
            fired: Arc::new(Mutex::new(Vec::new())),
            sftp_ops: Arc::new(Mutex::new(Vec::new())),
            events: Arc::new(Mutex::new(Vec::new())),
            sftp_sessions: Arc::new(Mutex::new(0)),
            sftp_session_delay: std::time::Duration::ZERO,
            sftp_session_error: None,
            sftp_read_delay: std::time::Duration::ZERO,
            sftp_path_delays: HashMap::new(),
            cancel_on_sftp_session: None,
            cancel_on_command: None,
            listings: HashMap::new(),
            files: Arc::new(Mutex::new(HashMap::new())),
            links: HashMap::new(),
            non_links: HashSet::new(),
            mtimes: Arc::new(Mutex::new(HashMap::new())),
            host_time: None,
            touch_fails: false,
            block_command: None,
            plants: Arc::new(Mutex::new(Vec::new())),
            conn_id: NEXT_CONN_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            issued_on: Arc::new(Mutex::new(Vec::new())),
            detached: Arc::default(),
            panic_on_run: None,
            size_attrs: HashMap::new(),
            sftp_remove_fails: false,
            sftp_removes_to_fail: 0,
            sftp_remove_not_found: false,
            sftp_get_fails: false,
            boot_id_counter: None,
            exclusive_write_errors: HashMap::new(),
            exclusive_write_timeouts: HashSet::new(),
            overwrite_errors: HashSet::new(),
            exclusive_writes_left_empty: HashSet::new(),
            exclusive_writes_unanswered: HashSet::new(),
            open_errors_after_create: HashSet::new(),
            open_error_armed: Arc::default(),
            sftp_append_errors: HashSet::new(),
            fail_sftp_put: None,
            upload_failed: None,
            missing_dirs: HashSet::new(),
            sftp_open_errors: HashSet::new(),
            sftp_open_timeouts: HashSet::new(),
            nth_open_timeouts: HashSet::new(),
            link_lost_on_open: None,
            link_lost: Arc::default(),
            listdir_transient_failures: Arc::new(Mutex::new(HashMap::new())),
            #[cfg(feature = "shell")]
            shell_output: Vec::new(),
            #[cfg(feature = "shell")]
            shell_spawns: Arc::new(Mutex::new(Vec::new())),
            #[cfg(feature = "shell")]
            shell_input: Arc::new(Mutex::new(Vec::new())),
            #[cfg(feature = "shell")]
            shell_resizes: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Makes [`sftp_remove`](Connection::sftp_remove) fail with a generic
    /// [`HostError::Sftp`], exercising a caller's directory-removal fallback or
    /// the fail-closed unlock path (a non-gone removal error must propagate).
    #[must_use]
    pub fn failing_sftp_remove(mut self) -> Self {
        self.sftp_remove_fails = true;
        self
    }

    /// Makes the first `count` [`sftp_remove`](Connection::sftp_remove) calls
    /// fail: a lock left behind that a later release still gets off the host.
    #[must_use]
    pub fn failing_first_sftp_removes(mut self, count: usize) -> Self {
        self.sftp_removes_to_fail = count;
        self
    }

    /// Makes [`sftp_remove`](Connection::sftp_remove) fail with
    /// [`HostError::SftpNotFound`], exercising unlock's "ignore only
    /// already-missing" path.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn not_found_sftp_remove(mut self) -> Self {
        self.sftp_remove_not_found = true;
        self
    }

    /// Makes [`sftp_get`](Connection::sftp_get) /
    /// [`sftp_get_folder`](Connection::sftp_get_folder) fail with a generic
    /// [`HostError::Sftp`], exercising per-host download outcome tracking
    /// ([`Target::sftp_get`](crate::Target::sftp_get)). The op is still
    /// recorded before failing.
    #[must_use]
    pub fn failing_sftp_get(mut self) -> Self {
        self.sftp_get_fails = true;
        self
    }

    /// Makes the boot-id probe return a *fresh* value on every call, so the
    /// group reboot's boot-id verification records success. Without it, a fixed
    /// scripted id models a host that did *not* reboot.
    #[must_use]
    pub fn with_changing_boot_id(mut self) -> Self {
        self.boot_id_counter = Some(Arc::new(Mutex::new(0)));
        self
    }

    /// Scripts an *exclusive* [`sftp_write`](Connection::sftp_write) to `path`
    /// to fail with a generic [`HostError::Sftp`]: a non-collision create
    /// failure, which must propagate rather than reconcile the way a real
    /// [`HostError::AlreadyExists`] collision does.
    #[must_use]
    pub fn with_exclusive_write_error(self, path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let reason = format!("scripted exclusive-create failure: {}", path.display());
        self.with_exclusive_write_error_text(path, reason)
    }

    /// [`with_exclusive_write_error`](Self::with_exclusive_write_error) with the
    /// server's own `reason`.
    #[must_use]
    pub fn with_exclusive_write_error_text(
        mut self,
        path: impl Into<PathBuf>,
        reason: impl Into<String>,
    ) -> Self {
        self.exclusive_write_errors
            .insert(path.into(), reason.into());
        self
    }

    /// Scripts an *exclusive* [`sftp_write`](Connection::sftp_write) to `path`
    /// to raise [`HostError::SftpTimeout`] — but only after inserting the bytes
    /// into `files`. Without that insert the fixture cannot express a create
    /// that landed server-side while its reply timed out, and the lock's
    /// timeout-adoption path could not be exercised.
    #[must_use]
    pub fn with_exclusive_write_timeout(mut self, path: impl Into<PathBuf>) -> Self {
        self.exclusive_write_timeouts.insert(path.into());
        self
    }

    /// Scripts a non-exclusive [`sftp_write`](Connection::sftp_write) to `path`
    /// to fail with [`HostError::Sftp`], leaving the file as it was.
    #[must_use]
    pub fn with_overwrite_error(mut self, path: impl Into<PathBuf>) -> Self {
        self.overwrite_errors.insert(path.into());
        self
    }

    /// Scripts an *exclusive* [`sftp_write`](Connection::sftp_write) to a free
    /// `path` to create the file and then fail with
    /// [`HostError::CreatedNotWritten`] before any byte is written.
    #[must_use]
    pub fn with_exclusive_write_left_empty(mut self, path: impl Into<PathBuf>) -> Self {
        self.exclusive_writes_left_empty.insert(path.into());
        self
    }

    /// Scripts an *exclusive* [`sftp_write`](Connection::sftp_write) to a free
    /// `path` to store everything and then fail with
    /// [`HostError::CreatedNotWritten`].
    #[must_use]
    pub fn with_exclusive_write_unanswered(mut self, path: impl Into<PathBuf>) -> Self {
        self.exclusive_writes_unanswered.insert(path.into());
        self
    }

    /// Fails the first open of `path` after each exclusive create of it.
    #[must_use]
    pub fn with_open_error_after_create(mut self, path: impl Into<PathBuf>) -> Self {
        self.open_errors_after_create.insert(path.into());
        self
    }

    /// Scripts `path`'s [`sftp_append`](Connection::sftp_append) to raise
    /// [`HostError::Sftp`]: a best-effort append failure (read-only/full remote
    /// fs) that a caller such as `add_history` swallows.
    #[must_use]
    pub fn with_sftp_append_error(mut self, path: impl Into<PathBuf>) -> Self {
        self.sftp_append_errors.insert(path.into());
        self
    }

    /// Scripts [`sftp_put`](Connection::sftp_put) /
    /// [`sftp_put_bytes`](Connection::sftp_put_bytes) to fail with a
    /// [`HostError::Sftp`] carrying `msg`. The op is still recorded before
    /// failing.
    #[must_use]
    pub fn with_sftp_put_failure(mut self, msg: impl Into<String>) -> Self {
        self.fail_sftp_put = Some(msg.into());
        self
    }

    /// Scripts [`sftp_put_bytes`](Connection::sftp_put_bytes) to fail with a
    /// [`HostError::UploadFailed`] carrying `reason`, which it shows uncut. The
    /// op is still recorded before failing.
    #[must_use]
    pub fn with_upload_failed(mut self, reason: impl Into<String>) -> Self {
        self.upload_failed = Some(reason.into());
        self
    }

    /// Scripts `path`'s first `count` [`listdir`](SftpSession::listdir)
    /// calls to raise a transient [`HostError::Sftp`], exercising a bounded
    /// retry (e.g. `Target::connect`'s system-parse retry) against a flaky
    /// session.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_transient_listdir_failures(
        self,
        path: impl Into<PathBuf>,
        count: u32,
    ) -> Self {
        self.listdir_transient_failures
            .lock()
            .expect("mock transient-failures lock")
            .insert(path.into(), count);
        self
    }

    /// Scripts a full [`CommandLog`] response for an exact command string.
    #[must_use]
    pub fn with_response(mut self, command: impl Into<String>, log: CommandLog) -> Self {
        self.responses.insert(command.into(), Outcome::Ok(log));
        self
    }

    /// Scripts `log` for the `nth` (1-based) and every later run of `command`;
    /// earlier runs keep their other response.
    #[must_use]
    pub fn with_response_from(
        mut self,
        command: impl Into<String>,
        nth: usize,
        log: CommandLog,
    ) -> Self {
        self.responses_from
            .insert(command.into(), (nth, Outcome::Ok(log)));
        self
    }

    /// Scripts `log` for every run of `command` once a reboot was dispatched
    /// through [`fire_and_forget`](Connection::fire_and_forget); earlier runs
    /// keep their other response.
    #[must_use]
    pub fn with_response_after_reboot(
        mut self,
        command: impl Into<String>,
        log: CommandLog,
    ) -> Self {
        self.responses_after_reboot
            .insert(command.into(), Outcome::Ok(log));
        self
    }

    /// Scripts `command` to time out (surfaced as [`HostError::Timeout`]).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_timeout(mut self, command: impl Into<String>) -> Self {
        self.responses.insert(command.into(), Outcome::Timeout);
        self
    }

    /// Scripts `command` to fail with a non-timeout [`HostError::Transport`].
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_run_error(mut self, command: impl Into<String>) -> Self {
        self.responses.insert(command.into(), Outcome::RunError);
        self
    }

    /// Scripts `command` never to reach the host: its run fails with
    /// [`HostError::ReconnectFailed`], and [`commands`](Self::commands) does not
    /// list it.
    #[must_use]
    pub fn with_unsent(mut self, command: impl Into<String>) -> Self {
        self.unsent = Some(command.into());
        self
    }

    /// Overrides the fallback response used when a command is not explicitly
    /// scripted.
    #[must_use]
    pub fn with_default(mut self, log: CommandLog) -> Self {
        self.default = Outcome::Ok(log);
        self
    }

    /// Adds an artificial delay to every [`run`](Connection::run), modelling a
    /// long-running command so the fan-out TTY spinner can be observed painting
    /// across the await.
    #[must_use]
    pub fn with_run_delay(mut self, delay: std::time::Duration) -> Self {
        self.run_delay = delay;
        self
    }

    /// Adds an artificial delay charged **once per SFTP session open**,
    /// modelling a high-latency handshake so a bench can contrast batching
    /// (one handshake per probe) against per-op reads (one each).
    #[must_use]
    pub fn with_sftp_session_delay(mut self, delay: std::time::Duration) -> Self {
        self.sftp_session_delay = delay;
        self
    }

    /// Scripts every [`sftp_session`](Connection::sftp_session) to fail with a
    /// [`HostError::Transport`] carrying `reason`.
    #[must_use]
    pub fn with_sftp_session_error(mut self, reason: impl Into<String>) -> Self {
        self.sftp_session_error = Some(reason.into());
        self
    }

    /// Delays every read of a batched [`SftpSession`] by `delay`, charged
    /// before the op is recorded: the round-trip time of one request.
    #[must_use]
    pub fn with_sftp_read_delay(mut self, delay: std::time::Duration) -> Self {
        self.sftp_read_delay = delay;
        self
    }

    /// Delays reads of `path` through a batched [`SftpSession`] by `delay`
    /// instead of the [`with_sftp_read_delay`](Self::with_sftp_read_delay) one.
    #[must_use]
    pub fn with_sftp_path_delay(
        mut self,
        path: impl Into<PathBuf>,
        delay: std::time::Duration,
    ) -> Self {
        self.sftp_path_delays.insert(path.into(), delay);
        self
    }

    /// Cancels `token` whenever an SFTP session opens: a cancel that lands while
    /// this host's work is in flight, with no timing involved.
    #[must_use]
    pub fn with_cancel_on_sftp_session(
        mut self,
        token: tokio_util::sync::CancellationToken,
    ) -> Self {
        self.cancel_on_sftp_session = Some(token);
        self
    }

    /// Cancels `token` whenever `command` runs: a cancel that lands while that
    /// command is in flight, with no timing involved.
    #[must_use]
    pub fn with_cancel_on_command(
        mut self,
        command: impl Into<String>,
        token: tokio_util::sync::CancellationToken,
    ) -> Self {
        self.cancel_on_command = Some((command.into(), token));
        self
    }

    /// Marks the transport as inactive (e.g. to test `is_active` handling).
    #[must_use]
    pub fn inactive(mut self) -> Self {
        self.active = false;
        self
    }

    /// Makes [`close`](Connection::close) block until `gate` is notified: a
    /// wedged teardown against which a bounded close budget (e.g.
    /// `McpSession::close`) can be shown to still return. The test fires `gate`
    /// afterwards so the abandoned close unwinds.
    #[must_use]
    pub fn with_blocking_close(mut self, gate: Arc<tokio::sync::Notify>) -> Self {
        self.block_close = Some(gate);
        self
    }

    /// Makes [`sftp_remove`](Connection::sftp_remove) block until `gate` is
    /// notified: a lock release that wedges, so a teardown budget expires
    /// mid-release.
    #[must_use]
    pub fn with_blocking_sftp_remove(mut self, gate: Arc<tokio::sync::Notify>) -> Self {
        self.block_sftp_remove = Some(gate);
        self
    }

    /// Makes [`sftp_append`](Connection::sftp_append) block until `gate` is
    /// notified: a history write that a lost link holds up.
    #[must_use]
    pub fn with_blocking_sftp_append(mut self, gate: Arc<tokio::sync::Notify>) -> Self {
        self.block_sftp_append = Some(gate);
        self
    }

    /// Makes [`close`](Connection::close) sleep `delay`: a slow but
    /// eventually-returning teardown. Unlike
    /// [`with_blocking_close`](Self::with_blocking_close) it self-releases, so a
    /// fixed per-close cost can be timed (e.g. proving the idle sweeper tears
    /// stale sessions down concurrently, not serially).
    #[must_use]
    pub fn with_close_delay(mut self, delay: std::time::Duration) -> Self {
        self.close_delay = Some(delay);
        self
    }

    /// Delays [`reconnect`](Connection::reconnect) by `delay`, modelling a
    /// host that takes a while to come back so a test can observe a nonzero
    /// reboot entry runtime.
    #[must_use]
    pub fn with_reconnect_delay(mut self, delay: std::time::Duration) -> Self {
        self.reconnect_delay = delay;
        self
    }

    /// Scripts [`close`](Connection::close) to fail, exercising `quit`'s
    /// per-host failure naming (`failed to disconnect from <host>`).
    #[must_use]
    pub fn with_failing_close(mut self) -> Self {
        self.close_fails = true;
        self
    }

    /// Scripts [`reconnect`](Connection::reconnect) to fail with
    /// [`HostError::ReconnectFailed`].
    #[must_use]
    pub fn failing_reconnect(mut self) -> Self {
        self.reconnect_fails = true;
        self
    }

    /// Scripts [`fire_and_forget`](Connection::fire_and_forget) to fail,
    /// **without** tearing the link down.
    ///
    /// That combination is the point: the real `SshConnection::fire_and_forget`
    /// closes the local link only after channel open *and* `exec` succeed, so a
    /// failed dispatch leaves the session active and the follow-up reconnect
    /// returns `Ok(())` straight off `is_active()`. A double that closed the
    /// link here would hide the very bug this reproduces.
    #[must_use]
    pub fn failing_fire_and_forget(mut self) -> Self {
        self.fire_and_forget_fails = true;
        self
    }

    /// Scripts [`fire_and_forget`](Connection::fire_and_forget) to plant
    /// `contents` at remote `path` on dispatch, overwriting whatever is there.
    ///
    /// Models another tester claiming a lock while the host is down: the plant
    /// lands inside the reboot dispatch itself, so it is strictly after the
    /// pre-reboot lock and strictly before the post-reboot re-take, with no
    /// background task or timing involved. A failed dispatch plants nothing —
    /// the host never went down, so there is no gap. The plant bypasses the
    /// SFTP op log: it is someone else's write, not this session's.
    #[must_use]
    pub fn with_fire_and_forget_plant(
        mut self,
        path: impl Into<PathBuf>,
        contents: impl Into<Vec<u8>>,
    ) -> Self {
        self.fire_plants.insert(path.into(), Some(contents.into()));
        self
    }

    /// Removes `path` on every [`fire_and_forget`](Connection::fire_and_forget),
    /// as a reboot clears a tmpfs.
    #[must_use]
    pub fn with_fire_and_forget_wipe(mut self, path: impl Into<PathBuf>) -> Self {
        self.fire_plants.insert(path.into(), None);
        self
    }

    /// Scripts a canned directory listing for `listdir` /
    /// `sftp_get_folder` on `path`.
    #[must_use]
    pub fn with_listing(
        mut self,
        path: impl Into<PathBuf>,
        entries: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.listings
            .insert(path.into(), entries.into_iter().map(Into::into).collect());
        self
    }

    /// Scripts canned file contents for `sftp_open` on `path`.
    #[must_use]
    pub fn with_file(self, path: impl Into<PathBuf>, contents: impl Into<Vec<u8>>) -> Self {
        self.files
            .lock()
            .expect("mock files lock")
            .insert(path.into(), contents.into());
        self
    }

    /// Scripts the size attribute reported for `path` by `sftp_read_capped`,
    /// independent of the stored contents; `None` models a server that omits it.
    #[must_use]
    pub fn with_size_attr(mut self, path: impl Into<PathBuf>, size: Option<u64>) -> Self {
        self.size_attrs.insert(path.into(), size);
        self
    }

    /// Returns the current in-memory contents of a remote file written via
    /// [`sftp_write`](Connection::sftp_write) (or seeded with
    /// [`with_file`](Self::with_file)), or `None` when absent.
    #[must_use]
    pub fn file_contents(&self, path: impl AsRef<Path>) -> Option<Vec<u8>> {
        self.files
            .lock()
            .expect("mock files lock")
            .get(path.as_ref())
            .cloned()
    }

    /// Returns every path in the in-memory file table, so a test can assert on
    /// the *complete set* of writes — e.g. that a folder download produced no
    /// key outside its intended destination.
    #[must_use]
    pub fn file_paths(&self) -> Vec<PathBuf> {
        self.files
            .lock()
            .expect("mock files lock")
            .keys()
            .cloned()
            .collect()
    }

    /// Scripts a canned symlink target for `readlink` on `path`.
    #[must_use]
    pub fn with_link(mut self, path: impl Into<PathBuf>, target: impl Into<String>) -> Self {
        self.links.insert(path.into(), target.into());
        self
    }

    /// Scripts `path` to raise [`HostError::SftpNotALink`] from `readlink`, as
    /// a regular file does.
    #[must_use]
    pub fn with_non_link(mut self, path: impl Into<PathBuf>) -> Self {
        self.non_links.insert(path.into());
        self
    }

    /// Scripts the modification time (Unix seconds) `sftp_mtime` reports for
    /// `path`. An existing file without one reports no modification time.
    #[must_use]
    pub fn with_mtime(self, path: impl Into<PathBuf>, secs: u64) -> Self {
        self.set_mtime(path, secs);
        self
    }

    /// Sets `path`'s modification time on every clone of this mock.
    pub fn set_mtime(&self, path: impl Into<PathBuf>, secs: u64) {
        self.mtimes
            .lock()
            .expect("mock mtimes lock")
            .insert(path.into(), secs);
    }

    /// The modification time `path` currently reports, if any.
    #[must_use]
    pub fn mtime_of(&self, path: impl AsRef<Path>) -> Option<u64> {
        self.mtimes
            .lock()
            .expect("mock mtimes lock")
            .get(path.as_ref())
            .copied()
    }

    /// Gives the host a clock reading `secs`: `date +%s` answers it, and
    /// `touch -c -m -- <paths>` stamps it on each existing path.
    #[must_use]
    pub fn with_host_time(mut self, secs: u64) -> Self {
        self.host_time = Some(Arc::new(Mutex::new(secs)));
        self
    }

    /// Moves the host clock of [`with_host_time`](Self::with_host_time).
    ///
    /// # Panics
    /// When the mock has no host clock.
    pub fn set_host_time(&self, secs: u64) {
        *self
            .host_time
            .as_ref()
            .expect("mock has a host clock")
            .lock()
            .expect("mock host time lock") = secs;
    }

    /// Makes `touch` exit 1 without stamping anything: a host whose `touch`
    /// cannot set a modification time.
    #[must_use]
    pub fn with_failing_touch(mut self) -> Self {
        self.touch_fails = true;
        self
    }

    /// Makes `command` block until `gate` is notified: a long operation in
    /// flight on this connection.
    #[must_use]
    pub fn with_blocking_command(
        mut self,
        command: impl Into<String>,
        gate: Arc<tokio::sync::Notify>,
    ) -> Self {
        self.block_command = Some((command.into(), gate));
        self
    }

    /// Changes `path` once, just before the first SFTP op equal to `trigger`:
    /// another actor's write (`Some` contents, and `mtime` when given) or
    /// removal (`None`) landing between two of the caller's steps.
    #[must_use]
    pub fn with_plant_before(
        self,
        trigger: MockSftpOp,
        path: impl Into<PathBuf>,
        contents: Option<Vec<u8>>,
        mtime: Option<u64>,
    ) -> Self {
        self.with_plant_before_nth(trigger, 1, path, contents, mtime)
    }

    /// [`with_plant_before`](Self::with_plant_before), firing just before the
    /// `nth` (1-based) SFTP op equal to `trigger` instead of the first.
    #[must_use]
    pub fn with_plant_before_nth(
        self,
        trigger: MockSftpOp,
        nth: usize,
        path: impl Into<PathBuf>,
        contents: Option<Vec<u8>>,
        mtime: Option<u64>,
    ) -> Self {
        self.plants.lock().expect("mock plants lock").push(Plant {
            trigger,
            skip: nth.saturating_sub(1),
            path: path.into(),
            contents,
            mtime,
        });
        self
    }

    /// Panics on the `nth` (1-based) run of `command`, outside every mock
    /// lock: a renewal that blows up.
    #[must_use]
    pub fn with_panic_on_run(mut self, command: impl Into<String>, nth: usize) -> Self {
        self.panic_on_run = Some((command.into(), nth));
        self
    }

    /// How many handles were minted by [`clone_detached`](Connection::clone_detached).
    #[must_use]
    pub fn detached_clones(&self) -> usize {
        self.detached.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// This handle's identity; see [`commands_on`](Self::commands_on).
    #[must_use]
    pub fn conn_id(&self) -> u64 {
        self.conn_id
    }

    /// The commands run through the handle with id `id`, in order.
    #[must_use]
    pub fn commands_on(&self, id: u64) -> Vec<String> {
        self.issued_on
            .lock()
            .expect("mock issued_on lock")
            .iter()
            .filter(|(on, _)| *on == id)
            .map(|(_, c)| c.clone())
            .collect()
    }

    /// Answers the host-clock commands of [`with_host_time`](Self::with_host_time).
    fn host_clock_command(&self, command: &str) -> Option<CommandLog> {
        let now = *self
            .host_time
            .as_ref()?
            .lock()
            .expect("mock host time lock");
        if command == "date +%s" {
            return Some(CommandLog::new(command, format!("{now}\n"), "", 0, 0));
        }
        let paths = command.strip_prefix("touch -c -m -- ")?;
        if self.touch_fails {
            return Some(CommandLog::new(
                command,
                "",
                "touch: setting times: Operation not permitted\n",
                1,
                0,
            ));
        }
        let files = self.files.lock().expect("mock files lock");
        for path in paths.split(' ').map(PathBuf::from) {
            if files.contains_key(&path) {
                self.set_mtime(path, now);
            }
        }
        Some(CommandLog::new(command, "", "", 0, 0))
    }

    /// Scripts a directory `path` to raise [`HostError::SftpNotFound`] from
    /// [`listdir`](SftpSession::listdir). Without this, unscripted
    /// directories return an empty listing rather than erroring.
    #[must_use]
    pub fn with_missing_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.missing_dirs.insert(path.into());
        self
    }

    /// Scripts a file `path` to raise a generic (non not-found)
    /// [`HostError::Sftp`] from [`sftp_open`](Connection::sftp_open), or a link
    /// `path` to raise it from [`readlink`](SftpSession::readlink).
    #[must_use]
    pub fn with_open_error(mut self, path: impl Into<PathBuf>) -> Self {
        self.sftp_open_errors.insert(path.into());
        self
    }

    /// Scripts every open of `path` to raise [`HostError::SftpTimeout`] while
    /// the link stays active.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_open_timeout(mut self, path: impl Into<PathBuf>) -> Self {
        self.sftp_open_timeouts.insert(path.into());
        self
    }

    /// Scripts only the `nth` (1-based) open of `path` to raise
    /// [`HostError::SftpTimeout`]; repeat it for more of them.
    #[must_use]
    pub fn with_nth_open_timeout(mut self, path: impl Into<PathBuf>, nth: usize) -> Self {
        self.nth_open_timeouts.insert((path.into(), nth));
        self
    }

    /// Loses the link during the `nth` (1-based) open of `path`: that open and
    /// every later one fail, and [`is_active`](Connection::is_active) is false,
    /// until a [`reconnect`](Connection::reconnect) succeeds.
    #[must_use]
    pub fn with_link_lost_on_open(mut self, path: impl Into<PathBuf>, nth: usize) -> Self {
        self.link_lost_on_open = Some((path.into(), nth));
        self
    }

    /// Returns a snapshot of the commands issued so far, in order.
    #[must_use]
    pub fn commands(&self) -> Vec<String> {
        self.issued.lock().expect("mock issued lock").clone()
    }

    /// Returns whether [`close`](Connection::close) has been called.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        *self.closed.lock().expect("mock closed lock")
    }

    /// Returns how many times [`reconnect`](Connection::reconnect) was called.
    #[must_use]
    pub fn reconnect_count(&self) -> usize {
        *self.reconnects.lock().expect("mock reconnects lock")
    }

    /// The per-command no-output window currently armed on this mock, as last
    /// set via [`set_command_timeout`](Connection::set_command_timeout).
    /// Returned as a plain [`Duration`](std::time::Duration) so tests outside
    /// this crate can read it without reaching into [`CommandTimeout`].
    pub fn command_timeout(&self) -> std::time::Duration {
        self.command_timeout
            .lock()
            .expect("mock command_timeout lock")
            .as_duration()
    }

    /// The `(retry, backoff)` args of the most recent
    /// [`reconnect`](Connection::reconnect) call, or `None` if never called.
    #[cfg(test)]
    pub(crate) fn last_reconnect_args(&self) -> Option<(usize, bool)> {
        *self
            .last_reconnect_args
            .lock()
            .expect("mock last reconnect args lock")
    }

    /// Returns the commands dispatched via
    /// [`fire_and_forget`](Connection::fire_and_forget), in order.
    #[must_use]
    pub fn fired_commands(&self) -> Vec<String> {
        self.fired.lock().expect("mock fired lock").clone()
    }

    /// Returns the SFTP operations observed so far, in order.
    #[must_use]
    pub fn sftp_ops(&self) -> Vec<MockSftpOp> {
        self.sftp_ops.lock().expect("mock sftp lock").clone()
    }

    /// Returns the commands and SFTP operations so far, interleaved in order.
    #[must_use]
    pub fn events(&self) -> Vec<MockEvent> {
        self.events.lock().expect("mock events lock").clone()
    }

    /// Returns how many batched SFTP sessions were opened.
    ///
    /// The handshake-count oracle: a multi-read probe (`parse_system`) that
    /// batches correctly opens exactly **one**, however many files it reads.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn sftp_session_count(&self) -> usize {
        *self.sftp_sessions.lock().expect("mock sftp sessions lock")
    }

    async fn read_latency(&self, path: &Path) {
        let delay = self
            .sftp_path_delays
            .get(path)
            .copied()
            .unwrap_or(self.sftp_read_delay);
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
    }

    fn record_sftp(&self, op: MockSftpOp) {
        let fired: Vec<Plant> = {
            let mut plants = self.plants.lock().expect("mock plants lock");
            let (fired, kept) = plants
                .drain(..)
                .partition(|p| p.trigger == op && p.skip == 0);
            *plants = kept;
            for p in plants.iter_mut().filter(|p| p.trigger == op) {
                p.skip -= 1;
            }
            fired
        };
        for plant in fired {
            let mut files = self.files.lock().expect("mock files lock");
            match plant.contents {
                Some(contents) => {
                    files.insert(plant.path.clone(), contents);
                    if let Some(secs) = plant.mtime {
                        self.set_mtime(plant.path, secs);
                    }
                }
                None => {
                    files.remove(&plant.path);
                    self.mtimes
                        .lock()
                        .expect("mock mtimes lock")
                        .remove(&plant.path);
                }
            }
        }
        self.events
            .lock()
            .expect("mock events lock")
            .push(MockEvent::Sftp(op.clone()));
        self.sftp_ops.lock().expect("mock sftp lock").push(op);
    }

    fn listdir(&self, path: &Path) -> Result<Vec<String>> {
        self.record_sftp(MockSftpOp::Listdir(path.to_path_buf()));
        // Fail the first N calls, then fall through so a retry recovers.
        {
            let mut pending = self
                .listdir_transient_failures
                .lock()
                .expect("mock transient-failures lock");
            if let Some(remaining) = pending.get_mut(path)
                && *remaining > 0
            {
                *remaining -= 1;
                return Err(HostError::Sftp {
                    host: self.hostname.clone(),
                    reason: "Timeout".to_owned(),
                });
            }
        }
        if self.missing_dirs.contains(path) {
            return Err(HostError::SftpNotFound {
                host: self.hostname.clone(),
                path: path.display().to_string(),
            });
        }
        Ok(self.listings.get(path).cloned().unwrap_or_default())
    }

    /// The status a server refuses a file with; like a real one, it names no path.
    fn permission_denied(&self) -> HostError {
        HostError::Sftp {
            host: self.hostname.clone(),
            reason: "Permission denied: Permission denied".to_owned(),
        }
    }

    fn readlink(&self, path: &Path) -> Result<String> {
        self.record_sftp(MockSftpOp::Readlink(path.to_path_buf()));
        if self.sftp_open_errors.contains(path) {
            return Err(self.permission_denied());
        }
        if self.non_links.contains(path) {
            return Err(HostError::SftpNotALink {
                host: self.hostname.clone(),
                path: path.display().to_string(),
            });
        }
        // An unscripted path is a missing symlink, which the SFTP layer reports
        // as `SftpNotFound` rather than a generic error; `parse_system` relies
        // on that to degrade a missing `baseproduct` to a dangling base.
        self.links
            .get(path)
            .cloned()
            .ok_or_else(|| HostError::SftpNotFound {
                host: self.hostname.clone(),
                path: path.display().to_string(),
            })
    }

    /// The file-lookup body of `sftp_open` **without** the per-op handshake
    /// delay, for the batched [`SftpSession`] — which already paid it once at
    /// session open, so a batch of reads pays one handshake, not one per read.
    fn open_no_handshake(&self, path: &Path) -> Result<Vec<u8>> {
        let op = MockSftpOp::Open(path.to_path_buf());
        self.record_sftp(op.clone());
        if let Some((on, nth)) = &self.link_lost_on_open
            && on == path
            && self.sftp_ops().iter().filter(|o| **o == op).count() == *nth
        {
            self.link_lost
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let nth_times_out = !self.nth_open_timeouts.is_empty() && {
            let nth = self.sftp_ops().iter().filter(|o| **o == op).count();
            self.nth_open_timeouts.contains(&(path.to_path_buf(), nth))
        };
        if nth_times_out || self.sftp_open_timeouts.contains(path) {
            return Err(HostError::SftpTimeout {
                host: self.hostname.clone(),
                path: path.display().to_string(),
            });
        }
        if self.link_lost.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(HostError::Sftp {
                host: self.hostname.clone(),
                reason: "session closed".to_owned(),
            });
        }
        if self.sftp_open_errors.contains(path)
            || self.open_errors_after_create.contains(path)
                && self
                    .open_error_armed
                    .swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            return Err(self.permission_denied());
        }
        self.files
            .lock()
            .expect("mock files lock")
            .get(path)
            .cloned()
            .ok_or_else(|| HostError::SftpNotFound {
                host: self.hostname.clone(),
                path: path.display().to_string(),
            })
    }

    /// Scripts one chunk of shell output served by [`ShellChannel::read`].
    /// Chunks are drained one per `read`, then `read` returns `0` (EOF) — the
    /// bridge loop's stop condition.
    #[cfg(feature = "shell")]
    #[must_use]
    pub fn with_shell_output(mut self, chunk: impl Into<Vec<u8>>) -> Self {
        self.shell_output.push(chunk.into());
        self
    }

    /// Returns the PTY sizes requested via [`shell`](Connection::shell), in
    /// order (`(cols, rows)`).
    #[cfg(feature = "shell")]
    #[must_use]
    pub fn shell_spawns(&self) -> Vec<(u32, u32)> {
        self.shell_spawns
            .lock()
            .expect("mock shell spawns lock")
            .clone()
    }

    /// Returns the bytes written to spawned shells via
    /// [`ShellChannel::write`](crate::connection::ShellChannel::write),
    /// concatenated in order.
    #[cfg(all(feature = "shell", test))]
    #[must_use]
    pub(crate) fn shell_input(&self) -> Vec<u8> {
        self.shell_input
            .lock()
            .expect("mock shell input lock")
            .clone()
    }

    /// Returns the resize requests observed via
    /// [`ShellChannel::resize`](crate::connection::ShellChannel::resize), in
    /// order (`(cols, rows)`).
    #[cfg(all(feature = "shell", test))]
    #[must_use]
    pub(crate) fn shell_resizes(&self) -> Vec<(u32, u32)> {
        self.shell_resizes
            .lock()
            .expect("mock shell resizes lock")
            .clone()
    }
}

/// A scriptable in-memory [`ShellChannel`] returned by
/// [`MockConnection::shell`], so the TTY bridge is testable offline.
///
/// Mirrors the real channel's read semantics: a chunk larger than the caller's
/// buffer is served in pieces across successive `read`s rather than truncated.
#[cfg(feature = "shell")]
struct MockShellChannel {
    /// Canned output chunks, drained front-to-back.
    output: std::collections::VecDeque<Vec<u8>>,
    /// Bytes of the current chunk not yet returned to a caller.
    leftover: Vec<u8>,
    /// Shared keystroke sink (the parent mock's `shell_input`).
    input: Arc<Mutex<Vec<u8>>>,
    /// Shared resize log (the parent mock's `shell_resizes`).
    resizes: Arc<Mutex<Vec<(u32, u32)>>>,
}

#[cfg(feature = "shell")]
impl MockShellChannel {
    fn serve(&mut self, data: &[u8], buf: &mut [u8]) -> usize {
        let n = data.len().min(buf.len());
        buf[..n].copy_from_slice(&data[..n]);
        if n < data.len() {
            self.leftover = data[n..].to_vec();
        }
        n
    }
}

#[cfg(feature = "shell")]
#[async_trait]
impl ShellChannel for MockShellChannel {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        if !self.leftover.is_empty() {
            let carried = std::mem::take(&mut self.leftover);
            return Ok(self.serve(&carried, buf));
        }
        match self.output.pop_front() {
            Some(chunk) => Ok(self.serve(&chunk, buf)),
            None => Ok(0),
        }
    }

    async fn write(&mut self, data: &[u8]) -> Result<()> {
        self.input
            .lock()
            .expect("mock shell input lock")
            .extend_from_slice(data);
        Ok(())
    }

    async fn resize(&mut self, cols: u32, rows: u32) -> Result<()> {
        self.resizes
            .lock()
            .expect("mock shell resizes lock")
            .push((cols, rows));
        Ok(())
    }

    async fn close(&mut self) -> Result<()> {
        Ok(())
    }
}

/// A batched [`SftpSession`] over a [`MockConnection`], returned by
/// [`MockConnection::sftp_session`].
///
/// Delegates each read verb to the parent mock's per-op `sftp_*` method (state
/// is shared via `Arc`), so scripting, error injection and op-recording have
/// exactly one source of truth across the batched and per-op paths.
struct MockSftpSession {
    conn: MockConnection,
}

#[async_trait]
impl SftpSession for MockSftpSession {
    async fn open(&self, path: &Path) -> Result<Vec<u8>> {
        // No per-read handshake: the session already paid it once at open.
        self.conn.read_latency(path).await;
        self.conn.open_no_handshake(path)
    }

    async fn listdir(&self, path: &Path) -> Result<Vec<String>> {
        self.conn.read_latency(path).await;
        self.conn.listdir(path)
    }

    async fn readlink(&self, path: &Path) -> Result<String> {
        self.conn.read_latency(path).await;
        self.conn.readlink(path)
    }

    async fn close(&self) -> Result<()> {
        Ok(())
    }
}

#[async_trait]
impl Connection for MockConnection {
    fn hostname(&self) -> &str {
        &self.hostname
    }

    fn clone_box(&self) -> Box<dyn Connection> {
        // The clone shares scripted state via `Arc`, so a lock built from it
        // force-unlocks against the same mock; only its identity is new.
        let mut clone = self.clone();
        clone.conn_id = NEXT_CONN_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Box::new(clone)
    }

    fn clone_detached(&self) -> Box<dyn Connection> {
        self.detached
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.clone_box()
    }

    async fn run(&mut self, command: &str) -> Result<CommandLog> {
        if self.unsent.as_deref() == Some(command) {
            return Err(HostError::ReconnectFailed {
                host: self.hostname.clone(),
            });
        }

        // Counted under the push's lock, before any await, so concurrent runs
        // on clones each see their own index.
        let runs = {
            let mut issued = self.issued.lock().expect("mock issued lock");
            let runs = issued.iter().filter(|c| *c == command).count();
            issued.push(command.to_owned());
            self.issued_on
                .lock()
                .expect("mock issued_on lock")
                .push((self.conn_id, command.to_owned()));
            self.events
                .lock()
                .expect("mock events lock")
                .push(MockEvent::Command(command.to_owned()));
            runs + 1
        };

        if let Some((on, nth)) = &self.panic_on_run
            && on == command
            && runs == *nth
        {
            panic!("mock: scripted panic on run {runs} of {command}");
        }

        if !self.run_delay.is_zero() {
            tokio::time::sleep(self.run_delay).await;
        }

        if let Some((on, token)) = &self.cancel_on_command
            && on == command
        {
            token.cancel();
        }

        if let Some((on, gate)) = &self.block_command
            && on == command
        {
            gate.notified().await;
        }

        if let Some(log) = self.host_clock_command(command) {
            return Ok(log);
        }

        // A fresh value per probe models a host that actually rebooted.
        if command == "cat /proc/sys/kernel/random/boot_id"
            && let Some(counter) = &self.boot_id_counter
        {
            let mut n = counter.lock().expect("mock boot-id counter lock");
            *n += 1;
            return Ok(CommandLog::new(command, format!("boot-{n}\n"), "", 0, 0));
        }

        let rebooted = !self.fired.lock().expect("mock fired lock").is_empty();
        let outcome = match (
            self.responses_after_reboot.get(command),
            self.responses_from.get(command),
        ) {
            (Some(after), _) if rebooted => after,
            (_, Some((nth, later))) if runs >= *nth => later,
            _ => self.responses.get(command).unwrap_or(&self.default),
        };
        match outcome {
            Outcome::Ok(log) => Ok(log.clone()),
            #[cfg(test)]
            Outcome::Timeout => Err(HostError::Timeout {
                command: command.to_owned(),
            }),
            #[cfg(test)]
            Outcome::RunError => Err(HostError::Transport {
                host: self.hostname.clone(),
                reason: "mock transport error".to_owned(),
            }),
        }
    }

    fn is_active(&self) -> bool {
        self.active && !self.link_lost.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn set_command_timeout(&mut self, timeout: CommandTimeout) {
        *self
            .command_timeout
            .lock()
            .expect("mock command_timeout lock") = timeout;
    }

    async fn close(&mut self) -> Result<()> {
        // A wedged teardown: a caller with a bounded close budget abandons the
        // await, so `closed` is only set once (if) the gate fires.
        if let Some(gate) = self.block_close.clone() {
            gate.notified().await;
        }
        if let Some(delay) = self.close_delay {
            tokio::time::sleep(delay).await;
        }
        if self.close_fails {
            return Err(HostError::Connect {
                host: self.hostname.clone(),
                reason: "mock close failure".to_owned(),
            });
        }
        *self.closed.lock().expect("mock closed lock") = true;
        self.active = false;
        Ok(())
    }

    async fn reconnect(&mut self, retry: usize, backoff: bool) -> Result<()> {
        if !self.reconnect_delay.is_zero() {
            tokio::time::sleep(self.reconnect_delay).await;
        }
        *self.reconnects.lock().expect("mock reconnects lock") += 1;
        *self
            .last_reconnect_args
            .lock()
            .expect("mock last reconnect args lock") = Some((retry, backoff));
        if self.reconnect_fails {
            return Err(HostError::ReconnectFailed {
                host: self.hostname.clone(),
            });
        }
        self.active = true;
        self.link_lost
            .store(false, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    async fn fire_and_forget(&mut self, command: &str) -> Result<()> {
        if self.fire_and_forget_fails {
            // Deliberately leaves `active` set — see `failing_fire_and_forget`.
            return Err(HostError::Transport {
                host: self.hostname.clone(),
                reason: "channel open failed".to_owned(),
            });
        }
        self.fired
            .lock()
            .expect("mock fired lock")
            .push(command.to_owned());
        if !self.fire_plants.is_empty() {
            let mut files = self.files.lock().expect("mock files lock");
            for (path, contents) in &self.fire_plants {
                match contents {
                    Some(contents) => files.insert(path.clone(), contents.clone()),
                    None => files.remove(path),
                };
            }
        }
        self.active = false;
        *self.closed.lock().expect("mock closed lock") = true;
        Ok(())
    }

    async fn sftp_put(&mut self, local: &Path, remote: &Path) -> Result<()> {
        self.record_sftp(MockSftpOp::Put {
            local: local.to_path_buf(),
            remote: remote.to_path_buf(),
        });
        if let Some(reason) = &self.fail_sftp_put {
            return Err(HostError::Sftp {
                host: self.hostname.clone(),
                reason: reason.clone(),
            });
        }
        Ok(())
    }

    async fn sftp_put_bytes(&mut self, data: &[u8], remote: &Path) -> Result<()> {
        self.record_sftp(MockSftpOp::PutBytes {
            len: data.len(),
            data: data.to_vec(),
            remote: remote.to_path_buf(),
        });
        if let Some(reason) = &self.upload_failed {
            return Err(HostError::UploadFailed {
                host: self.hostname.clone(),
                path: remote.display().to_string(),
                reason: reason.clone(),
            });
        }
        if let Some(reason) = &self.fail_sftp_put {
            return Err(HostError::Sftp {
                host: self.hostname.clone(),
                reason: reason.clone(),
            });
        }
        Ok(())
    }

    async fn sftp_get(&mut self, remote: &Path, local: &Path) -> Result<()> {
        self.record_sftp(MockSftpOp::Get {
            remote: remote.to_path_buf(),
            local: local.to_path_buf(),
        });
        if self.sftp_get_fails {
            return Err(HostError::Sftp {
                host: self.hostname.clone(),
                reason: "scripted sftp_get failure".to_owned(),
            });
        }
        Ok(())
    }

    async fn sftp_get_folder(&mut self, remote: &Path, local: &Path) -> Result<()> {
        self.record_sftp(MockSftpOp::GetFolder {
            remote: remote.to_path_buf(),
            local: local.to_path_buf(),
        });
        if self.sftp_get_fails {
            return Err(HostError::Sftp {
                host: self.hostname.clone(),
                reason: "scripted sftp_get_folder failure".to_owned(),
            });
        }
        // Mirrors the real loop through the *same* validation helper, so the
        // path-traversal trust boundary is exercised end-to-end and accept vs
        // reject is observable in the `files` table.
        let remote_str = remote.to_string_lossy().to_string();
        let names = self.listings.get(remote).cloned().unwrap_or_default();
        for name in names {
            if super::ssh::validate_sftp_component(&name, &self.hostname).is_err() {
                continue;
            }
            let src = PathBuf::from(format!("{remote_str}/{name}"));
            let data = {
                let files = self.files.lock().expect("mock files lock");
                files.get(&src).cloned().unwrap_or_default()
            };
            let target = PathBuf::from(format!(
                "{}{}.{}",
                local.to_string_lossy(),
                name,
                self.hostname
            ));
            self.files
                .lock()
                .expect("mock files lock")
                .insert(target, data);
        }
        Ok(())
    }

    async fn sftp_open(&mut self, path: &Path) -> Result<Vec<u8>> {
        // The per-op path opens its own session per call, so it pays the
        // handshake here — the once-per-read cost the 0mop.3 batched path
        // amortizes to once-per-probe.
        if !self.sftp_session_delay.is_zero() {
            tokio::time::sleep(self.sftp_session_delay).await;
        }
        self.open_no_handshake(path)
    }

    async fn sftp_read_capped(&mut self, path: &Path, max_bytes: usize) -> Result<SftpRead> {
        if !self.sftp_session_delay.is_zero() {
            tokio::time::sleep(self.sftp_session_delay).await;
        }
        self.record_sftp(MockSftpOp::ReadCapped {
            path: path.to_path_buf(),
            max_bytes,
        });
        if self.sftp_open_errors.contains(path) {
            return Err(HostError::Sftp {
                host: self.hostname.clone(),
                reason: format!("open failed: {}", path.display()),
            });
        }
        let files = self.files.lock().expect("mock files lock");
        let contents = files.get(path).ok_or_else(|| HostError::SftpNotFound {
            host: self.hostname.clone(),
            path: path.display().to_string(),
        })?;
        if max_bytes == 0 {
            return Ok(SftpRead {
                bytes: contents.clone(),
                size: contents.len() as u64,
                truncated: false,
            });
        }
        let size = match self.size_attrs.get(path) {
            Some(Some(size)) => *size,
            Some(None) => {
                return Err(HostError::Sftp {
                    host: self.hostname.clone(),
                    reason: format!(
                        "refusing an unbounded read: server reported no size for {}",
                        path.display()
                    ),
                });
            }
            None => contents.len() as u64,
        };
        let kept = contents.len().min(max_bytes);
        Ok(SftpRead {
            bytes: contents[..kept].to_vec(),
            size,
            truncated: contents.len() > max_bytes,
        })
    }

    async fn sftp_write(&mut self, path: &Path, data: &[u8], exclusive: bool) -> Result<()> {
        self.record_sftp(MockSftpOp::Write {
            path: path.to_path_buf(),
            exclusive,
        });
        if exclusive && let Some(reason) = self.exclusive_write_errors.get(path) {
            // A non-collision create failure must propagate, not reconcile.
            return Err(HostError::Sftp {
                host: self.hostname.clone(),
                reason: reason.clone(),
            });
        }
        if !exclusive && self.overwrite_errors.contains(path) {
            return Err(HostError::Sftp {
                host: self.hostname.clone(),
                reason: format!("scripted overwrite failure: {}", path.display()),
            });
        }
        let mut files = self.files.lock().expect("mock files lock");
        if exclusive && self.exclusive_write_timeouts.contains(path) {
            // What an O_EXCL create does server-side when the client never sees
            // the reply: the bytes land only if the path was free, since a real
            // exclusive create would refuse to clobber a pre-existing file.
            if !files.contains_key(path) {
                files.insert(path.to_path_buf(), data.to_vec());
            }
            return Err(HostError::SftpTimeout {
                host: self.hostname.clone(),
                path: path.display().to_string(),
            });
        }
        if exclusive && files.contains_key(path) {
            return Err(HostError::AlreadyExists {
                host: self.hostname.clone(),
                path: path.display().to_string(),
            });
        }
        if exclusive && self.open_errors_after_create.contains(path) {
            self.open_error_armed
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let unanswered = self.exclusive_writes_unanswered.contains(path);
        if exclusive && (unanswered || self.exclusive_writes_left_empty.contains(path)) {
            let stored = if unanswered { data } else { &[] };
            files.insert(path.to_path_buf(), stored.to_vec());
            return Err(HostError::CreatedNotWritten {
                host: self.hostname.clone(),
                path: path.display().to_string(),
                reason: "scripted write failure".to_owned(),
                left: String::new(),
            });
        }
        files.insert(path.to_path_buf(), data.to_vec());
        Ok(())
    }

    async fn sftp_append(&mut self, path: &Path, data: &[u8]) -> Result<()> {
        // Recorded before anything can fail, so the op log still means "an
        // append was tried" when nothing is persisted — the oracle
        // `add_history_swallows_append_failure` relies on that.
        self.record_sftp(MockSftpOp::Append(path.to_path_buf()));
        if let Some(gate) = self.block_sftp_append.clone() {
            gate.notified().await;
        }
        // Reconnect at entry as the ssh impl's `sftp()` does. Without it the
        // mock accepts an append on a host that has gone away, and the "a host
        // lost to its reboot still wrote its history row" tests pass whichever
        // side of the reboot the write lands on.
        if !self.active {
            self.reconnect(0, false).await?;
        }
        if self.sftp_append_errors.contains(path) {
            return Err(HostError::Sftp {
                host: self.hostname.clone(),
                reason: format!("scripted append failure: {}", path.display()),
            });
        }
        // Create-if-missing then extend at EOF: no truncation, no
        // read-modify-write window, so concurrent appenders never lose entries.
        let mut files = self.files.lock().expect("mock files lock");
        files
            .entry(path.to_path_buf())
            .or_default()
            .extend_from_slice(data);
        Ok(())
    }

    async fn sftp_remove(&mut self, path: &Path) -> Result<()> {
        self.record_sftp(MockSftpOp::Remove(path.to_path_buf()));
        if let Some(gate) = self.block_sftp_remove.clone() {
            gate.notified().await;
        }
        if self.sftp_remove_not_found {
            return Err(HostError::SftpNotFound {
                host: self.hostname.clone(),
                path: path.display().to_string(),
            });
        }
        let fails_once = self.sftp_removes_to_fail > 0;
        self.sftp_removes_to_fail = self.sftp_removes_to_fail.saturating_sub(1);
        if self.sftp_remove_fails || fails_once {
            return Err(HostError::Sftp {
                host: self.hostname.clone(),
                reason: "scripted sftp_remove failure".to_owned(),
            });
        }
        // Really drop the file so a later `sftp_open` reflects the removal, and
        // the lock lifecycle (lock → unlock → is_locked) is observable
        // end-to-end rather than only through the op log.
        self.files.lock().expect("mock files lock").remove(path);
        Ok(())
    }

    async fn sftp_mtime(&mut self, path: &Path) -> Result<Option<u64>> {
        self.record_sftp(MockSftpOp::Mtime(path.to_path_buf()));
        if !self
            .files
            .lock()
            .expect("mock files lock")
            .contains_key(path)
        {
            return Err(HostError::SftpNotFound {
                host: self.hostname.clone(),
                path: path.display().to_string(),
            });
        }
        Ok(self.mtime_of(path))
    }

    async fn sftp_session(&mut self) -> Result<Box<dyn SftpSession + '_>> {
        // Reconnect at entry as the ssh impl does, which is what
        // `parse_system`'s reconnect-then-retry under `Target::connect` expects.
        if !self.is_active() {
            self.reconnect(0, false).await?;
        }
        if !self.sftp_session_delay.is_zero() {
            tokio::time::sleep(self.sftp_session_delay).await;
        }
        if let Some(reason) = &self.sftp_session_error {
            return Err(HostError::Transport {
                host: self.hostname.clone(),
                reason: reason.clone(),
            });
        }
        *self.sftp_sessions.lock().expect("mock sftp sessions lock") += 1;
        if let Some(token) = &self.cancel_on_sftp_session {
            token.cancel();
        }
        // The handle shares scripted state via `Arc`, so batched reads record
        // into the same op log under the same scripting as the per-op methods.
        Ok(Box::new(MockSftpSession { conn: self.clone() }))
    }

    #[cfg(feature = "shell")]
    async fn shell(&mut self, cols: u32, rows: u32) -> Result<Box<dyn ShellChannel>> {
        self.shell_spawns
            .lock()
            .expect("mock shell spawns lock")
            .push((cols, rows));
        Ok(Box::new(MockShellChannel {
            output: self.shell_output.iter().cloned().collect(),
            leftover: Vec::new(),
            input: Arc::clone(&self.shell_input),
            resizes: Arc::clone(&self.shell_resizes),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn default_response_is_success() {
        let mut conn = MockConnection::new("h1");
        let log = conn.run("uptime").await.expect("run ok");
        assert_eq!(log.exitcode, 0);
        assert_eq!(conn.hostname(), "h1");
    }

    #[tokio::test]
    async fn scripted_response_is_returned() {
        let mut conn = MockConnection::new("h1").with_response(
            "cat /etc/os-release",
            CommandLog::new("cat", "SLES", "", 0, 1),
        );
        let log = conn.run("cat /etc/os-release").await.expect("run ok");
        assert_eq!(log.stdout, "SLES");
        assert_eq!(log.runtime, 1);
    }

    #[tokio::test]
    async fn commands_are_recorded_in_order() {
        let mut conn = MockConnection::new("h1");
        conn.run("a").await.expect("a");
        conn.run("b").await.expect("b");
        conn.run("c").await.expect("c");
        assert_eq!(conn.commands(), ["a", "b", "c"]);
    }

    #[tokio::test]
    async fn scripted_timeout_surfaces_host_error() {
        let mut conn = MockConnection::new("h1").with_timeout("sleep 999");
        let err = conn.run("sleep 999").await.expect_err("should time out");
        assert!(matches!(err, HostError::Timeout { command } if command == "sleep 999"));
        // The command is still recorded even though it failed.
        assert_eq!(conn.commands(), ["sleep 999"]);
    }

    #[tokio::test]
    async fn close_marks_inactive_and_closed() {
        let mut conn = MockConnection::new("h1");
        assert!(conn.is_active());
        assert!(!conn.is_closed());
        conn.close().await.expect("close ok");
        assert!(!conn.is_active());
        assert!(conn.is_closed());
    }

    #[tokio::test]
    async fn inactive_builder_reports_not_active() {
        let conn = MockConnection::new("h1").inactive();
        assert!(!conn.is_active());
    }

    #[tokio::test]
    async fn with_failing_close_returns_err() {
        let mut conn = MockConnection::new("h1").with_failing_close();
        let err = conn.close().await.expect_err("close should fail");
        assert!(matches!(err, HostError::Connect { host, .. } if host == "h1"));
        // A failed close does not mark the transport closed.
        assert!(!conn.is_closed());
    }

    #[tokio::test]
    async fn with_default_overrides_fallback() {
        let mut conn =
            MockConnection::new("h1").with_default(CommandLog::new("", "", "boom", 7, 0));
        let log = conn.run("anything").await.expect("run ok");
        assert_eq!(log.exitcode, 7);
        assert_eq!(log.stderr, "boom");
    }

    #[tokio::test]
    async fn usable_behind_boxed_trait_object() {
        let mut conn: Box<dyn Connection> = Box::new(MockConnection::new("h1"));
        let log = conn.run("whoami").await.expect("run ok");
        assert_eq!(log.exitcode, 0);
        conn.close().await.expect("close ok");
    }

    #[tokio::test]
    async fn reconnect_counts_and_reactivates() {
        let mut conn = MockConnection::new("h1").inactive();
        assert!(!conn.is_active());
        conn.reconnect(0, false).await.expect("reconnect ok");
        assert!(conn.is_active());
        assert_eq!(conn.reconnect_count(), 1);
    }

    #[tokio::test]
    async fn failing_reconnect_surfaces_error() {
        let mut conn = MockConnection::new("h1").failing_reconnect();
        let err = conn.reconnect(0, false).await.expect_err("should fail");
        assert!(matches!(err, HostError::ReconnectFailed { host } if host == "h1"));
        assert_eq!(conn.reconnect_count(), 1);
    }

    #[tokio::test]
    async fn a_response_after_reboot_answers_only_once_a_reboot_was_fired() {
        let mut conn = MockConnection::new("h1")
            .with_response("q", CommandLog::new("q", "old", "", 0, 0))
            .with_response_after_reboot("q", CommandLog::new("q", "new", "", 0, 0));
        assert_eq!(conn.run("q").await.unwrap().stdout, "old");
        assert_eq!(conn.run("q").await.unwrap().stdout, "old");
        conn.fire_and_forget("reboot").await.unwrap();
        assert_eq!(conn.run("q").await.unwrap().stdout, "new");
    }

    #[tokio::test]
    async fn fire_and_forget_records_and_tears_down() {
        let mut conn = MockConnection::new("h1");
        conn.fire_and_forget("reboot").await.expect("dispatch ok");
        assert_eq!(conn.fired_commands(), ["reboot"]);
        assert!(!conn.is_active());
        assert!(conn.is_closed());
    }

    #[tokio::test]
    async fn sftp_put_get_are_recorded_in_order() {
        let mut conn = MockConnection::new("h1");
        conn.sftp_put(Path::new("/tmp/a"), Path::new("/remote/a"))
            .await
            .expect("put ok");
        conn.sftp_get(Path::new("/remote/b"), Path::new("/tmp/b"))
            .await
            .expect("get ok");
        assert_eq!(
            conn.sftp_ops(),
            [
                MockSftpOp::Put {
                    local: PathBuf::from("/tmp/a"),
                    remote: PathBuf::from("/remote/a"),
                },
                MockSftpOp::Get {
                    remote: PathBuf::from("/remote/b"),
                    local: PathBuf::from("/tmp/b"),
                },
            ]
        );
    }

    #[tokio::test]
    async fn sftp_put_bytes_records_len_and_remote() {
        let mut conn = MockConnection::new("h1");
        conn.sftp_put_bytes(b"payload", Path::new("/remote/a"))
            .await
            .expect("put bytes ok");
        assert_eq!(
            conn.sftp_ops(),
            [MockSftpOp::PutBytes {
                len: b"payload".len(),
                data: b"payload".to_vec(),
                remote: PathBuf::from("/remote/a"),
            }]
        );
    }

    #[tokio::test]
    async fn sftp_put_failure_knob_errors_but_still_records() {
        let mut conn = MockConnection::new("h1").with_sftp_put_failure("disk full");
        let err = conn
            .sftp_put(Path::new("/tmp/a"), Path::new("/remote/a"))
            .await
            .expect_err("should fail");
        assert!(matches!(err, HostError::Sftp { .. }));
        let err = conn
            .sftp_put_bytes(b"payload", Path::new("/remote/b"))
            .await
            .expect_err("should fail");
        assert!(matches!(err, HostError::Sftp { .. }));
        // The op is recorded before failing, so a caller can still inspect it.
        assert_eq!(
            conn.sftp_ops(),
            [
                MockSftpOp::Put {
                    local: PathBuf::from("/tmp/a"),
                    remote: PathBuf::from("/remote/a"),
                },
                MockSftpOp::PutBytes {
                    len: b"payload".len(),
                    data: b"payload".to_vec(),
                    remote: PathBuf::from("/remote/b"),
                },
            ]
        );
    }

    #[tokio::test]
    async fn sftp_listdir_returns_scripted_entries() {
        let conn = MockConnection::new("h1").with_listing("/var/log", ["a.log", "b.log"]);
        let entries = conn.listdir(Path::new("/var/log")).expect("ok");
        assert_eq!(entries, ["a.log", "b.log"]);
        // Unscripted paths list empty, not error.
        let empty = conn.listdir(Path::new("/nope")).expect("ok");
        assert!(empty.is_empty());
    }

    #[tokio::test]
    async fn sftp_open_returns_scripted_bytes_or_errors() {
        let mut conn = MockConnection::new("h1").with_file("/etc/os-release", b"SLES".to_vec());
        let bytes = conn
            .sftp_open(Path::new("/etc/os-release"))
            .await
            .expect("ok");
        assert_eq!(bytes, b"SLES");
        let err = conn
            .sftp_open(Path::new("/missing"))
            .await
            .expect_err("should error");
        assert!(matches!(err, HostError::SftpNotFound { .. }));
    }

    #[tokio::test]
    async fn sftp_read_capped_reports_truncation_at_every_boundary() {
        let mut conn = MockConnection::new("h1")
            .with_file("/empty", Vec::new())
            .with_file("/short", b"ab".to_vec())
            .with_file("/equal", b"abcd".to_vec())
            .with_file("/long", b"abcde".to_vec());
        for (path, bytes, size, truncated) in [
            ("/empty", &b""[..], 0, false),
            ("/short", b"ab", 2, false),
            ("/equal", b"abcd", 4, false),
            ("/long", b"abcd", 5, true),
        ] {
            let got = conn.sftp_read_capped(Path::new(path), 4).await.expect("ok");
            assert_eq!(
                got,
                SftpRead {
                    bytes: bytes.to_vec(),
                    size,
                    truncated
                },
                "{path}"
            );
        }
        assert_eq!(
            conn.sftp_ops().last(),
            Some(&MockSftpOp::ReadCapped {
                path: PathBuf::from("/long"),
                max_bytes: 4
            })
        );
    }

    #[tokio::test]
    async fn sftp_read_capped_zero_budget_reads_everything() {
        let mut conn = MockConnection::new("h1").with_file("/f", b"abcdefghij".to_vec());
        let got = conn.sftp_read_capped(Path::new("/f"), 0).await.expect("ok");
        assert_eq!(got.bytes, b"abcdefghij");
        assert_eq!(got.size, 10);
        assert!(!got.truncated);
    }

    #[tokio::test]
    async fn sftp_read_capped_size_attr_is_reported_not_derived() {
        let mut conn = MockConnection::new("h1")
            .with_file("/f", b"abcde".to_vec())
            .with_size_attr("/f", Some(100));
        let got = conn.sftp_read_capped(Path::new("/f"), 4).await.expect("ok");
        assert_eq!(
            (got.bytes.as_slice(), got.size, got.truncated),
            (&b"abcd"[..], 100, true)
        );
    }

    #[tokio::test]
    async fn sftp_read_capped_missing_size_attr_errors_without_reading() {
        let mut conn = MockConnection::new("h1")
            .with_file("/f", b"abcde".to_vec())
            .with_size_attr("/f", None);
        let err = conn
            .sftp_read_capped(Path::new("/f"), 4)
            .await
            .expect_err("a budgeted read needs a size");
        assert_eq!(
            err.to_string(),
            "sftp error on h1: refusing an unbounded read: server reported no size for /f"
        );
        // Unlimited reads never consult the attribute.
        let got = conn.sftp_read_capped(Path::new("/f"), 0).await.expect("ok");
        assert_eq!(got.bytes, b"abcde");
    }

    #[tokio::test]
    async fn sftp_read_capped_missing_file_is_not_found() {
        let mut conn = MockConnection::new("h1");
        let err = conn
            .sftp_read_capped(Path::new("/missing"), 4)
            .await
            .expect_err("missing");
        assert!(matches!(err, HostError::SftpNotFound { .. }), "{err:?}");
    }

    #[tokio::test]
    async fn sftp_mtime_reports_the_scripted_time_or_none_or_not_found() {
        let mut conn = MockConnection::new("h1")
            .with_file("/dated", b"x".to_vec())
            .with_file("/undated", b"x".to_vec())
            .with_mtime("/dated", 1_700_000_000);
        assert_eq!(
            conn.sftp_mtime(Path::new("/dated")).await.expect("ok"),
            Some(1_700_000_000)
        );
        assert_eq!(
            conn.sftp_mtime(Path::new("/undated")).await.expect("ok"),
            None
        );
        let err = conn
            .sftp_mtime(Path::new("/missing"))
            .await
            .expect_err("missing");
        assert!(matches!(err, HostError::SftpNotFound { .. }));
        assert!(
            conn.sftp_ops()
                .contains(&MockSftpOp::Mtime(PathBuf::from("/dated")))
        );
    }

    #[tokio::test]
    async fn sftp_readlink_returns_scripted_target() {
        let conn = MockConnection::new("h1").with_link("/link", "/target");
        let target = conn.readlink(Path::new("/link")).expect("ok");
        assert_eq!(target, "/target");
        assert!(conn.readlink(Path::new("/nope")).is_err());
    }

    #[tokio::test]
    async fn sftp_write_creates_and_is_readable() {
        let mut conn = MockConnection::new("h1");
        conn.sftp_write(Path::new("/var/lock/mtui.lock"), b"ts:user:1", false)
            .await
            .expect("write ok");
        let back = conn
            .sftp_open(Path::new("/var/lock/mtui.lock"))
            .await
            .expect("read ok");
        assert_eq!(back, b"ts:user:1");
    }

    #[tokio::test]
    async fn sftp_write_exclusive_collides_when_present() {
        let mut conn = MockConnection::new("h1");
        // First exclusive create wins.
        conn.sftp_write(Path::new("/f"), b"first", true)
            .await
            .expect("first exclusive create wins");
        // A second exclusive create loses the race.
        let err = conn
            .sftp_write(Path::new("/f"), b"second", true)
            .await
            .expect_err("second exclusive create must collide");
        assert!(matches!(err, HostError::AlreadyExists { .. }));
        // The winner's bytes are preserved (loser did not clobber).
        assert_eq!(conn.file_contents("/f").as_deref(), Some(&b"first"[..]));
    }

    #[tokio::test]
    async fn sftp_write_overwrite_replaces_and_records_order() {
        let mut conn = MockConnection::new("h1").with_file("/f", b"old".to_vec());
        // Non-exclusive overwrite replaces existing contents.
        conn.sftp_write(Path::new("/f"), b"new", false)
            .await
            .expect("overwrite ok");
        assert_eq!(conn.file_contents("/f").as_deref(), Some(&b"new"[..]));
        assert_eq!(
            conn.sftp_ops(),
            [MockSftpOp::Write {
                path: PathBuf::from("/f"),
                exclusive: false,
            }]
        );
    }

    #[tokio::test]
    async fn sftp_append_creates_missing_then_extends_and_records() {
        let mut conn = MockConnection::new("h1");
        // Missing file is created by the first append.
        conn.sftp_append(Path::new("/log"), b"a\n")
            .await
            .expect("first append creates");
        // A second append extends at EOF, preserving the first entry.
        conn.sftp_append(Path::new("/log"), b"b\n")
            .await
            .expect("second append extends");
        assert_eq!(conn.file_contents("/log").as_deref(), Some(&b"a\nb\n"[..]));
        assert_eq!(
            conn.sftp_ops(),
            [
                MockSftpOp::Append(PathBuf::from("/log")),
                MockSftpOp::Append(PathBuf::from("/log")),
            ]
        );
    }

    #[tokio::test]
    async fn sftp_append_on_a_dead_link_reconnects_first() {
        // Pins the mock's reconnect-at-entry guard. Without it the mock accepts
        // an append on a host that has gone away, which silently makes
        // `mtui-testreport`'s "a host lost to its reboot still gets its history
        // row" tests vacuous — they would pass with the write on either side of
        // the reboot. Removing the guard must fail *here*, visibly.
        let mut conn = MockConnection::new("h1").failing_reconnect();
        conn.fire_and_forget("systemctl reboot")
            .await
            .expect("dispatch succeeds and tears the link down");
        assert!(!conn.is_active(), "the reboot dispatch closes the link");

        let err = conn
            .sftp_append(Path::new("/log"), b"x\n")
            .await
            .expect_err("an append on a dead link must not silently succeed");
        assert!(matches!(err, HostError::ReconnectFailed { .. }), "{err:?}");
        assert_eq!(conn.reconnect_count(), 1, "it must have tried to reconnect");
        assert!(
            conn.file_contents("/log").is_none(),
            "nothing may be persisted through a dead link"
        );
        // The attempt is still recorded, so an "it tried" oracle stays honest.
        assert_eq!(conn.sftp_ops(), [MockSftpOp::Append(PathBuf::from("/log"))]);
    }

    #[tokio::test]
    async fn sftp_append_on_a_dead_link_succeeds_when_the_reconnect_does() {
        // The complement: a link that comes back must not lose the write.
        let mut conn = MockConnection::new("h1");
        conn.fire_and_forget("systemctl reboot")
            .await
            .expect("dispatch ok");
        conn.sftp_append(Path::new("/log"), b"x\n")
            .await
            .expect("a recoverable link still appends");
        assert_eq!(conn.file_contents("/log").as_deref(), Some(&b"x\n"[..]));
        assert!(conn.is_active(), "the reconnect reactivated the link");
    }

    #[tokio::test]
    async fn sftp_append_scripted_error_propagates() {
        let mut conn = MockConnection::new("h1").with_sftp_append_error("/log");
        let err = conn
            .sftp_append(Path::new("/log"), b"x")
            .await
            .expect_err("scripted append failure propagates");
        assert!(matches!(err, HostError::Sftp { .. }));
        // The op is still recorded even though it failed.
        assert_eq!(conn.sftp_ops(), [MockSftpOp::Append(PathBuf::from("/log"))]);
    }

    #[tokio::test]
    async fn sftp_remove_getfolder_recorded() {
        let mut conn = MockConnection::new("h1");
        conn.sftp_remove(Path::new("/f")).await.expect("ok");
        conn.sftp_get_folder(Path::new("/rd"), Path::new("/ld"))
            .await
            .expect("ok");
        assert_eq!(
            conn.sftp_ops(),
            [
                MockSftpOp::Remove(PathBuf::from("/f")),
                MockSftpOp::GetFolder {
                    remote: PathBuf::from("/rd"),
                    local: PathBuf::from("/ld"),
                },
            ]
        );
    }

    #[tokio::test]
    async fn sftp_session_batches_reads_and_counts_one_open() {
        // One open serves several reads, recorded through the shared log
        // exactly as the per-op methods would.
        let mut conn = MockConnection::new("h1")
            .with_listing("/d", ["a", "b"])
            .with_file("/d/a", b"A".to_vec());
        {
            let sess = conn.sftp_session().await.expect("session opens");
            assert_eq!(
                sess.listdir(Path::new("/d")).await.expect("listdir"),
                ["a", "b"]
            );
            assert_eq!(sess.open(Path::new("/d/a")).await.expect("open"), b"A");
            sess.close().await.expect("close");
        }
        assert_eq!(conn.sftp_session_count(), 1);
        assert_eq!(
            conn.sftp_ops(),
            [
                MockSftpOp::Listdir(PathBuf::from("/d")),
                MockSftpOp::Open(PathBuf::from("/d/a")),
            ]
        );
    }

    #[tokio::test]
    async fn cloned_handle_shares_transport_state() {
        // Sharing the session counter and op log via `Arc` is the mock proxy
        // for "reuses the same transport", and is what lets a
        // `TargetLock`/`PoolLock` built from a target's clone be observed
        // against the *same* connection state offline. Liveness stays per
        // clone here, unlike `SshConnection`, whose clones share one session.
        let mut conn = MockConnection::new("h1").with_file("/f", b"x".to_vec());
        let mut clone = conn.clone_box();

        {
            let s1 = conn.sftp_session().await.expect("open on original");
            let _ = s1.open(Path::new("/f")).await;
        }
        {
            let s2 = clone.sftp_session().await.expect("open on clone");
            let _ = s2.open(Path::new("/f")).await;
        }
        // Both opens counted against the one shared counter.
        assert_eq!(conn.sftp_session_count(), 2);
    }

    #[cfg(feature = "shell")]
    #[tokio::test]
    async fn shell_records_spawn_and_serves_canned_output_then_eof() {
        let conn = MockConnection::new("h1").with_shell_output(b"hi".to_vec());
        let handle = conn.clone();
        let mut conn = conn;

        let mut ch = conn.shell(100, 30).await.expect("shell spawns");
        assert_eq!(handle.shell_spawns(), vec![(100, 30)]);

        let mut buf = [0u8; 8];
        let n = ch.read(&mut buf).await.expect("read");
        assert_eq!(&buf[..n], b"hi");
        assert_eq!(ch.read(&mut buf).await.expect("eof"), 0);

        ch.write(b"q").await.expect("write");
        ch.resize(90, 20).await.expect("resize");
        ch.close().await.expect("close");
        assert_eq!(handle.shell_input(), b"q");
        assert_eq!(handle.shell_resizes(), vec![(90, 20)]);
    }

    #[cfg(feature = "shell")]
    #[tokio::test]
    async fn shell_read_carries_over_chunk_larger_than_buffer() {
        // A chunk larger than the read buffer is served in pieces, never
        // truncated, so no PTY bytes are lost on a short buffer.
        let mut conn = MockConnection::new("h1").with_shell_output(b"abcdef".to_vec());
        let mut ch = conn.shell(80, 24).await.expect("spawn");
        let mut buf = [0u8; 3];

        let n = ch.read(&mut buf).await.expect("read 1");
        assert_eq!(&buf[..n], b"abc");
        let n = ch.read(&mut buf).await.expect("read 2 drains leftover");
        assert_eq!(&buf[..n], b"def");
        assert_eq!(ch.read(&mut buf).await.expect("eof"), 0);
    }

    /// A parse handles both alike, so only this tells a scripted non-link from
    /// a missing one.
    #[test]
    fn a_scripted_non_link_is_not_a_missing_link() {
        let path = Path::new("/etc/products.d/baseproduct");
        let conn = MockConnection::new("h1");
        assert!(matches!(
            conn.readlink(path),
            Err(HostError::SftpNotFound { .. })
        ));
        assert!(matches!(
            conn.with_non_link(path).readlink(path),
            Err(HostError::SftpNotALink { .. })
        ));
    }
}
