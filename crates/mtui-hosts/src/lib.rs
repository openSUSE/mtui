//! `mtui-hosts` — SSH/SFTP host layer (russh), host groups, locks, targets.
//!
//! The crate provides the [`Connection`] abstraction, the russh-backed
//! [`SshConnection`] (connect / run-with-timeout / SFTP transfers), the
//! scriptable [`MockConnection`] test double, the [`HostError`] hierarchy, the
//! [`Target`] state machine (enabled/disabled command gating + connection-only
//! `connect`), and the [`HostsGroup`] composite with its parallel/serial
//! command + SFTP fan-out, the remote-lock protocol ([`TargetLock`] /
//! [`PoolLock`] / [`RemoteLock`]), the in-process [`HostArbiter`], and the
//! host-output parsers —
//! [`parse_system`] / [`parse_product`](target::parsers::product::parse_product) / [`parse_os_release`](target::parsers::product::parse_os_release) plus the
//! [`PackageQuerier`], and the install/uninstall [`Operation`] template
//! (skeleton + trait) — the `lock → run → check → reboot → unlock`
//! flow driven over the object-safe [`OperationGroup`] seam — and, behind the
//! `shell` feature, the interactive PTY shell: `Connection::shell` /
//! `Target::shell` returning an object-safe `ShellChannel` duplex over the
//! remote PTY. Only the transport primitive lives here; the raw-`termios` local
//! terminal bridge and the `shell` REPL command that consume it are a CLI
//! concern.

pub mod connection;
pub mod error;
pub mod prompter;
pub mod target;

#[cfg(feature = "shell")]
pub use connection::ShellChannel;
pub use connection::{
    CommandTimeout, Connection, HostKeyPolicy, MAX_STREAM_BYTES, MockConnection, MockEvent,
    MockSftpOp, SftpRead, SshConnection, TimeoutPrompt,
};
pub use error::{HostError, LockRefusal, Result, UploadRefusal};
pub use prompter::{Prompter, Reader};
pub use target::{
    Check, CheckArgs, CheckFailure, CleanupReport, Clock, CloseRelease, Command, ContendedSurface,
    Doer, HostArbiter, HostLeftovers, HostOutput, HostPlan, HostsGroup, InstallOperation,
    LockOutcome, LockOwner, LostHold, LostHoldKind, LostHoldProof, OpLockHolders, Operation,
    OperationGroup, OperationReport, Owner, POOL_LOCK_PATH, PackageQuerier, PlanProvider, PoolLock,
    RebootFailure, RebootFailureCause, RebootReport, RemoteLock, RepoFailure, RepoManager, RepoOp,
    RepoOutcome, SetRepo, Sink, SpinnerGuard, Suspend, SystemClock, TARGET_LOCK_PATH, Target,
    TargetLock, TestRepos, Transactional, TtySpinner, UninstallOperation, contended_lock_reason,
    get_arbiter, parse_system, set_test_sink, sibling_holder_name, spinner, suspend,
};
