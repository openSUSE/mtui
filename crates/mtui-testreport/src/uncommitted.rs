//! Report-document edits no `commit` has uploaded, kept on disk beside the
//! report so they outlive the process that made them.
//!
//! Every authored write saves the whole document, the `ETag` it was based on,
//! the time and the writing process to `<report_wd>/`[`FILE_NAME`]
//! (atomically, mode `0600`). A successful `commit`, or a refresh that replaces
//! the document, removes it; a write of the statistics alone moves its `ETag`
//! with the report's. A load that finds one leaves the report reading as
//! dirty, with the copy [pending](TestReportBase::pending_uncommitted) until it
//! is restored ([`restore_uncommitted`]) or discarded
//! ([`TestReportBase::discard_uncommitted`]).
//!
//! **Ownership.** The report that owns the copy holds an advisory lock on
//! `<report_wd>/`[`LOCK_NAME`] (`flock`, released by the kernel when the process
//! dies). Another report, in this process or another, never overwrites or
//! deletes a copy whose lock is held: its saves fail with
//! [`SaveError::HeldByOther`], and a load reports the copy as
//! [held](TestReportBase::held_uncommitted) instead of offering it. On a
//! filesystem without `flock` the lock is skipped, with one warning.
//!
//! **Crash consistency.** A save reports success only after a document holding
//! that edit has been fsynced and renamed into place, so after a panic or
//! `SIGKILL` the file is a complete document holding every acknowledged edit
//! (and possibly later ones whose acknowledgement was never sent); it is never
//! torn and never older than an acknowledged edit. The parent directory is not
//! fsynced, so a power loss can lose the last rename and leave the previous
//! complete version.
//!
//! **Ordering.** Every save and removal takes a sequence number from the
//! report's [`SaveSlot`]; a save that reaches the disk after a later save or
//! removal is dropped, so a late write (from a cancelled call) never lands
//! over newer state or brings back a deleted copy.

use std::fs::File;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use mtui_types::report_document::{ReportDocument, Section};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::ingest::{apply_document, check_document};
use crate::testreport::{TestReport, TestReportBase};

/// The saved copy's file name inside the report's working directory.
pub const FILE_NAME: &str = "document.uncommitted.json";

/// The lock file whose holder owns the saved copy.
pub const LOCK_NAME: &str = "document.uncommitted.lock";

/// The saved copy's format this mtui writes; it reads this one and older.
const FORMAT: u32 = 2;

/// The largest saved copy read back.
const MAX_BYTES: u64 = 8 * 1024 * 1024;

/// Where the saved copy of a report whose working directory is `report_dir`
/// lives.
#[must_use]
pub fn file_in(report_dir: &Path) -> PathBuf {
    report_dir.join(FILE_NAME)
}

/// The process that wrote a saved copy, for messages only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Writer {
    /// Its process id.
    pub pid: u32,
    /// Its host name.
    pub host: String,
    /// When it first saved, RFC 3339 UTC.
    pub started: String,
}

impl std::fmt::Display for Writer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "pid {} on {}, saving since {}",
            self.pid, self.host, self.started
        )
    }
}

/// This process as a [`Writer`].
#[must_use]
pub fn this_writer() -> &'static Writer {
    static WRITER: OnceLock<Writer> = OnceLock::new();
    WRITER.get_or_init(|| Writer {
        pid: std::process::id(),
        host: host_name(),
        started: now(),
    })
}

#[cfg(unix)]
fn host_name() -> String {
    nix::unistd::gethostname()
        .map(|h| h.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[cfg(not(unix))]
fn host_name() -> String {
    String::new()
}

/// The saved copy's contents.
#[derive(Debug, Clone, PartialEq)]
pub struct SavedEdits {
    /// When it was saved, RFC 3339 UTC.
    pub saved_at: String,
    /// The `ETag` of the server copy the edits were made on.
    pub etag: Option<String>,
    /// The process that saved it.
    pub writer: Writer,
    /// The whole edited document.
    pub document: ReportDocument,
}

/// The on-disk form, written from borrows so a save clones nothing.
#[derive(Serialize)]
struct SavedRef<'a> {
    format: u32,
    saved_at: &'a str,
    etag: Option<&'a str>,
    writer: &'a Writer,
    document: &'a ReportDocument,
}

/// The on-disk form as read: the document stays raw until
/// [`ReportDocument::from_str`](std::str::FromStr) parses it as it parses a
/// server copy.
#[derive(Deserialize)]
struct RawSaved {
    format: u32,
    saved_at: String,
    etag: Option<String>,
    writer: Writer,
    document: Box<serde_json::value::RawValue>,
}

/// A saved copy found when the report was loaded, awaiting a restore or a
/// discard.
#[derive(Debug, Clone)]
pub struct PendingEdits {
    /// The saved copy's path.
    pub path: PathBuf,
    /// Its contents, or why they could not be read.
    pub saved: Result<Box<SavedEdits>, String>,
}

impl PendingEdits {
    /// Whether the saved edits were made on the copy identified by `etag`.
    /// Without an `ETag` on either side there is no proof, so never.
    #[must_use]
    pub fn base_matches(&self, etag: Option<&str>) -> bool {
        match &self.saved {
            Ok(saved) => saved.etag.is_some() && saved.etag.as_deref() == etag,
            Err(_) => false,
        }
    }

    /// The sections whose saved content differs from `current`'s, in
    /// [`Section::ALL`] order; empty for an unreadable copy.
    #[must_use]
    pub fn sections_differing(&self, current: &ReportDocument) -> Vec<&'static str> {
        let Ok(saved) = &self.saved else {
            return Vec::new();
        };
        Section::ALL
            .into_iter()
            .filter(|s| saved.document.section(*s) != current.section(*s))
            .map(Section::as_str)
            .collect()
    }
}

/// Why an authored write was not saved to disk. The edit itself stands in
/// memory either way.
#[derive(Debug, Error)]
pub enum SaveError {
    /// A copy saved by an earlier run is pending; overwriting it would lose it.
    #[error(
        "uncommitted edits saved by an earlier run are waiting at {}; load_template with \
         --restore-uncommitted or --discard-authored first",
        .0.display()
    )]
    Pending(PathBuf),
    /// Another running mtui owns the saved copy.
    #[error(
        "the uncommitted edits saved in {} belong to another running mtui; nothing is saved \
         here until it commits or discards them",
        .0.display()
    )]
    HeldByOther(PathBuf),
    /// The directory could let another user replace the file.
    #[error("{} is not safe for the saved copy ({reason}); not saving there", dir.display())]
    UnsafeDir {
        /// The report's working directory.
        dir: PathBuf,
        /// What is wrong with it.
        reason: String,
    },
    /// The document could not be serialized.
    #[error("serializing the document: {0}")]
    Serialize(#[from] serde_json::Error),
    /// The file could not be written.
    #[error("writing {}: {source}", path.display())]
    Io {
        /// The file or directory that failed.
        path: PathBuf,
        /// The underlying error.
        source: io::Error,
    },
}

/// Why [`restore_uncommitted`] restored nothing. The report is unchanged.
#[derive(Debug, Error)]
pub enum RestoreError {
    /// No saved copy was found at load.
    #[error("no uncommitted edits were saved for it")]
    NothingSaved,
    /// The saved copy belongs to another running mtui.
    #[error("the uncommitted edits in {} belong to another running mtui", .0.display())]
    Held(PathBuf),
    /// The saved copy could not be read.
    #[error("the saved edits in {} cannot be read: {reason}", path.display())]
    Unreadable {
        /// The saved copy.
        path: PathBuf,
        /// Why.
        reason: String,
    },
    /// The server copy changed since the edits were saved.
    #[error("the server's copy changed since the edits were saved")]
    BaseChanged,
    /// The saved document is one no report can be driven from.
    #[error("{0}")]
    Refused(String),
}

/// What [`restore_uncommitted`] brought back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restored {
    /// When the restored edits were saved.
    pub saved_at: String,
    /// The sections that differ from the server's copy.
    pub sections: Vec<&'static str>,
}

/// Why a discard deleted nothing.
#[derive(Debug, Error)]
#[error("could not delete the saved edits in {}: {source}", path.display())]
pub struct DiscardError {
    /// The saved copy.
    pub path: PathBuf,
    /// The underlying error.
    pub source: io::Error,
}

/// What a discard did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Discarded {
    /// The saved copy was deleted.
    Deleted,
    /// There was none.
    Absent,
    /// Another running mtui owns it; it was left alone.
    Held,
}

/// Adopts `report`'s [pending](TestReportBase::pending_uncommitted) saved
/// copy as its document, which stays dirty and saved until `commit`.
///
/// # Errors
///
/// See [`RestoreError`]; a copy made on another server copy
/// ([`PendingEdits::base_matches`]) is never restored.
pub fn restore_uncommitted(
    report: &mut (dyn TestReport + Send + Sync),
) -> Result<Restored, RestoreError> {
    let base = report.base();
    let (pending, saved) = base.pending_saved()?;
    if !pending.base_matches(base.document_etag.as_deref()) {
        return Err(RestoreError::BaseChanged);
    }
    check_document(&saved.document).map_err(RestoreError::Refused)?;
    let sections = base
        .document
        .as_ref()
        .map(|current| pending.sections_differing(current))
        .unwrap_or_default();
    let saved = saved.clone();

    let base = report.base_mut();
    apply_document(base, &saved.document);
    base.document = Some(saved.document);
    base.document_dirty = true;
    base.pending_uncommitted = None;
    let repos = report.update_repos_parser();
    report.base_mut().update_repos = repos;
    Ok(Restored {
        saved_at: saved.saved_at,
        sections,
    })
}

/// Who holds the lock, as far as this report knows.
#[derive(Debug, Default)]
enum Hold {
    /// Not taken.
    #[default]
    None,
    /// Held by this report; dropping the file releases the lock.
    Owned(#[allow(dead_code)] File),
    /// The filesystem has no `flock`; proceed without one.
    Unsupported,
}

/// What [`acquire`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Acquired {
    /// This report already held it.
    Owned,
    /// Taken just now.
    Fresh,
    /// Another holder has it.
    Held,
    /// No `flock` here.
    Unsupported,
}

#[derive(Debug, Default)]
struct DiskState {
    applied: u64,
    lock: Hold,
}

/// A report's saved-copy bookkeeping: the sequence counter and, under one
/// mutex, the last applied sequence number and the lock it holds.
#[derive(Debug, Default)]
pub struct SaveSlot {
    next: AtomicU64,
    disk: Mutex<DiskState>,
}

impl SaveSlot {
    fn ticket(&self) -> u64 {
        self.next.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn disk(&self) -> std::sync::MutexGuard<'_, DiskState> {
        self.disk
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Opens the lock file in `dir` without following a symlink.
fn open_lock(dir: &Path) -> io::Result<File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600)
            .custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits());
    }
    opts.open(dir.join(LOCK_NAME))
}

/// Takes the lock in `dir` for `state` unless it already holds it.
///
/// # Errors
///
/// Opening the lock file failed, or locking it failed for a reason other
/// than a filesystem without `flock`.
fn acquire(state: &mut DiskState, dir: &Path) -> io::Result<Acquired> {
    acquire_with(state, dir, File::try_lock)
}

/// [`acquire`] with the lock call injected, so each of its outcomes can be
/// tested.
fn acquire_with(
    state: &mut DiskState,
    dir: &Path,
    try_lock: impl FnOnce(&File) -> Result<(), std::fs::TryLockError>,
) -> io::Result<Acquired> {
    match state.lock {
        Hold::Owned(_) => return Ok(Acquired::Owned),
        Hold::Unsupported => return Ok(Acquired::Unsupported),
        Hold::None => {}
    }
    let file = open_lock(dir)?;
    match try_lock(&file) {
        Ok(()) => {
            state.lock = Hold::Owned(file);
            Ok(Acquired::Fresh)
        }
        Err(std::fs::TryLockError::WouldBlock) => Ok(Acquired::Held),
        Err(std::fs::TryLockError::Error(e)) if no_flock(&e) => {
            static WARNED: AtomicBool = AtomicBool::new(false);
            if !WARNED.swap(true, Ordering::Relaxed) {
                tracing::warn!(error = %e, dir = %dir.display(), "no file locking here; saved uncommitted edits are not guarded against a second writer");
            }
            state.lock = Hold::Unsupported;
            Ok(Acquired::Unsupported)
        }
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

/// Whether `e` says the filesystem has no `flock` at all (`ENOSYS` and
/// `EOPNOTSUPP` map to [`io::ErrorKind::Unsupported`]), as opposed to a lock
/// that failed this time (`ENOLCK`, `EINTR`, `EACCES`).
fn no_flock(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::Unsupported
}

/// Removes the temp files a writer killed mid-save left beside the saved copy.
/// Called only under the lock, which shows no live writer owns them.
fn sweep_stale_temps(dir: &Path) {
    let prefix = format!(".{FILE_NAME}.");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with(&prefix)
            && name.ends_with(".tmp")
            && entry.file_type().is_ok_and(|t| t.is_file())
            && let Err(e) = std::fs::remove_file(entry.path())
        {
            tracing::warn!(path = %entry.path().display(), error = %e, "could not remove a stale temp file");
        }
    }
}

/// Deletes the saved copy in `dir` unless another holder owns it, under
/// `state`'s lock (taken if free, released after).
fn discard_locked(state: &mut DiskState, dir: &Path) -> Result<Discarded, DiscardError> {
    let path = file_in(dir);
    let err = |source| DiscardError {
        path: path.clone(),
        source,
    };
    match acquire(state, dir) {
        Ok(Acquired::Held) => return Ok(Discarded::Held),
        Ok(_) => sweep_stale_temps(dir),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Discarded::Absent),
        Err(e) => return Err(err(e)),
    }
    let outcome = match std::fs::remove_file(&path) {
        Ok(()) => Discarded::Deleted,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Discarded::Absent,
        Err(e) => return Err(err(e)),
    };
    if matches!(state.lock, Hold::Owned(_)) {
        state.lock = Hold::None;
    }
    Ok(outcome)
}

/// Deletes the saved copy in `report_dir`, for a report that is not loaded;
/// a copy another running mtui owns is left alone.
///
/// # Errors
///
/// The I/O error from the removal.
pub fn discard_at(report_dir: &Path) -> Result<Discarded, DiscardError> {
    discard_locked(&mut DiskState::default(), report_dir)
}

/// Whether another running mtui holds the lock on the saved copy in
/// `report_dir`. Taking the lock to find out releases it again at once.
#[must_use]
pub fn held_by_other(report_dir: &Path) -> bool {
    matches!(
        acquire(&mut DiskState::default(), report_dir),
        Ok(Acquired::Held)
    )
}

/// Runs `f` on a blocking thread and waits for it; a panic there resumes here.
async fn off_thread<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> R {
    match tokio::task::spawn_blocking(f).await {
        Ok(out) => out,
        Err(e) => std::panic::resume_unwind(e.into_panic()),
    }
}

/// What blocking work on a report's saved copy needs: its slot and working
/// directory, cloned out of the report.
///
/// Every method takes the slot's mutex, which a save holds across `open`,
/// `flock` and fsync: an async caller runs them through
/// [`off_thread`](Self::off_thread), so a stalled save (a hung mount) blocks
/// a blocking-pool thread, never a runtime worker. The inline save of the
/// REPL `edit`, `export` and `openqa_overview` runs on the command's own
/// thread, once per command.
#[derive(Debug, Clone)]
pub struct DiskHandle {
    slot: Arc<SaveSlot>,
    dir: Option<PathBuf>,
}

impl DiskHandle {
    /// Runs `f` on this handle on a blocking thread.
    pub async fn off_thread<R: Send + 'static>(self, f: fn(&Self) -> R) -> R {
        off_thread(move || f(&self)).await
    }

    /// Deletes the saved copy this report owns, taking a sequence number so
    /// no earlier save lands after it. A copy it does not own is left alone.
    ///
    /// # Errors
    ///
    /// The I/O error from the removal; the lock stays held then.
    pub fn remove_owned(&self) -> Result<(), DiscardError> {
        let Some(dir) = self.dir.as_deref() else {
            return Ok(());
        };
        let seq = self.slot.ticket();
        let mut disk = self.slot.disk();
        disk.applied = disk.applied.max(seq);
        if matches!(disk.lock, Hold::None) {
            return Ok(());
        }
        discard_locked(&mut disk, dir).map(drop)
    }

    /// Deletes the saved copy, taking its lock first; a copy another running
    /// mtui owns is left alone.
    ///
    /// # Errors
    ///
    /// The I/O error from the removal.
    pub fn discard(&self) -> Result<Discarded, DiscardError> {
        let Some(dir) = self.dir.as_deref() else {
            return Ok(Discarded::Absent);
        };
        let seq = self.slot.ticket();
        let mut disk = self.slot.disk();
        disk.applied = disk.applied.max(seq);
        discard_locked(&mut disk, dir)
    }

    /// Releases the lock on the saved copy, so a reload of this report can
    /// take it again; `true` when it was held.
    #[must_use]
    pub fn release(&self) -> bool {
        let mut disk = self.slot.disk();
        let held = matches!(disk.lock, Hold::Owned(_));
        if held {
            disk.lock = Hold::None;
        }
        held
    }

    /// Takes back the lock [`release`](Self::release) gave up, after a reload
    /// that did not replace this report.
    pub fn retake(&self) {
        let Some(dir) = self.dir.as_deref() else {
            return;
        };
        let mut disk = self.slot.disk();
        match acquire(&mut disk, dir) {
            Ok(Acquired::Fresh | Acquired::Owned | Acquired::Unsupported) => {}
            Ok(Acquired::Held) => {
                tracing::warn!(dir = %dir.display(), "another mtui took the saved copy's lock during a failed reload");
            }
            Err(e) => {
                tracing::warn!(dir = %dir.display(), error = %e, "could not take back the saved copy's lock");
            }
        }
    }

    /// The saved copy, when this report owns its lock, its last save reached
    /// the disk, and the file is there.
    #[must_use]
    pub fn saved_copy(&self) -> Option<PathBuf> {
        let path = file_in(self.dir.as_deref()?);
        let disk = self.slot.disk();
        let owned = !matches!(disk.lock, Hold::None);
        let current = disk.applied >= self.slot.next.load(Ordering::SeqCst);
        (owned && current && path.is_file()).then_some(path)
    }
}

/// A serialized save, run by [`run`](Self::run) off the caller's locks.
#[derive(Debug)]
pub struct SaveJob {
    slot: Arc<SaveSlot>,
    seq: u64,
    dir: PathBuf,
    bytes: Vec<u8>,
}

impl SaveJob {
    /// Writes the saved copy: dropped when a later save or removal already
    /// reached the disk, refused in an unsafe directory, over a copy another
    /// holder owns, or over one this report did not write.
    ///
    /// # Errors
    ///
    /// See [`SaveError`].
    pub fn run(self) -> Result<PathBuf, SaveError> {
        let path = file_in(&self.dir);
        let mut disk = self.slot.disk();
        if self.seq <= disk.applied {
            return Ok(path);
        }
        let io_err = |path: &Path| {
            let path = path.to_path_buf();
            move |source| SaveError::Io { path, source }
        };
        std::fs::create_dir_all(&self.dir).map_err(io_err(&self.dir))?;
        tighten_dir(&self.dir).map_err(io_err(&self.dir))?;
        let dir_meta = std::fs::metadata(&self.dir).map_err(io_err(&self.dir))?;
        vet(&dir_meta, None, euid()).map_err(|reason| SaveError::UnsafeDir {
            dir: self.dir.clone(),
            reason,
        })?;
        match acquire(&mut disk, &self.dir).map_err(io_err(&self.dir.join(LOCK_NAME)))? {
            Acquired::Held => return Err(SaveError::HeldByOther(path)),
            Acquired::Fresh if std::fs::symlink_metadata(&path).is_ok() => {
                disk.lock = Hold::None;
                return Err(SaveError::Pending(path));
            }
            Acquired::Fresh | Acquired::Owned | Acquired::Unsupported => {}
        }
        mtui_config::atomic::write(&self.bytes, &path).map_err(io_err(&path))?;
        disk.applied = self.seq;
        Ok(path)
    }
}

/// Clears the group and other write bits of `dir` when this user owns it: the
/// report directory is mtui's own, and a umask of 002 would otherwise make
/// every save refuse it.
#[cfg(unix)]
fn tighten_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    let meta = std::fs::metadata(dir)?;
    if meta.uid() == euid() && meta.mode() & 0o022 != 0 {
        std::fs::set_permissions(
            dir,
            std::fs::Permissions::from_mode(meta.mode() & 0o7777 & !0o022),
        )?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn tighten_dir(_dir: &Path) -> io::Result<()> {
    Ok(())
}

/// Refuses a directory or file another user could replace: owned by someone
/// else, or writable by group or others; a file must also be regular and at
/// most [`MAX_BYTES`].
fn vet(dir: &std::fs::Metadata, file: Option<&std::fs::Metadata>, euid: u32) -> Result<(), String> {
    vet_dir(dir, euid)?;
    file.map_or(Ok(()), |file| vet_file(file, euid))
}

#[cfg(unix)]
fn vet_dir(dir: &std::fs::Metadata, euid: u32) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt as _;
    if dir.uid() != euid {
        return Err("the directory is owned by another user".to_owned());
    }
    if dir.mode() & 0o022 != 0 {
        return Err("the directory is writable by other users".to_owned());
    }
    Ok(())
}

#[cfg(unix)]
fn vet_file(file: &std::fs::Metadata, euid: u32) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt as _;
    if !file.is_file() {
        return Err("not a regular file".to_owned());
    }
    if file.uid() != euid {
        return Err("the file is owned by another user".to_owned());
    }
    if file.mode() & 0o022 != 0 {
        return Err("the file is writable by other users".to_owned());
    }
    if file.len() > MAX_BYTES {
        return Err("larger than 8 MiB".to_owned());
    }
    Ok(())
}

#[cfg(not(unix))]
fn vet_dir(_dir: &std::fs::Metadata, _euid: u32) -> Result<(), String> {
    Ok(())
}

#[cfg(not(unix))]
fn vet_file(file: &std::fs::Metadata, _euid: u32) -> Result<(), String> {
    if !file.is_file() {
        return Err("not a regular file".to_owned());
    }
    if file.len() > MAX_BYTES {
        return Err("larger than 8 MiB".to_owned());
    }
    Ok(())
}

#[cfg(unix)]
fn euid() -> u32 {
    nix::unistd::geteuid().as_raw()
}

#[cfg(not(unix))]
fn euid() -> u32 {
    0
}

/// Reads the saved copy in `report_dir`, `Ok(None)` when there is none.
fn read(report_dir: &Path, id: &str) -> Result<Option<SavedEdits>, String> {
    let path = file_in(report_dir);
    let link = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    if !link.is_file() {
        return Err("not a regular file".to_owned());
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits());
    }
    let file = opts.open(&path).map_err(|e| e.to_string())?;
    let file_meta = file.metadata().map_err(|e| e.to_string())?;
    let dir_meta = std::fs::metadata(report_dir).map_err(|e| e.to_string())?;
    vet(&dir_meta, Some(&file_meta), euid())?;
    let mut raw = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(|e| e.to_string())?;
    if raw.len() as u64 > MAX_BYTES {
        return Err("larger than 8 MiB".to_owned());
    }
    let saved: RawSaved = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    if saved.format > FORMAT {
        return Err(format!("written by a newer mtui (format {})", saved.format));
    }
    if saved.format != FORMAT {
        return Err(format!("unknown format {}", saved.format));
    }
    let document: ReportDocument = saved.document.get().parse().map_err(|e| format!("{e}"))?;
    if document.id != id {
        return Err("it was saved for another report".to_owned());
    }
    Ok(Some(SavedEdits {
        saved_at: saved.saved_at,
        etag: saved.etag,
        writer: saved.writer,
        document,
    }))
}

/// The current time, RFC 3339 UTC to the second.
fn now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    chrono::DateTime::from_timestamp(i64::try_from(secs).unwrap_or(i64::MAX), 0)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

impl TestReportBase {
    /// Where this report's saved copy lives, or `None` without a working
    /// directory.
    #[must_use]
    pub fn uncommitted_path(&self) -> Option<PathBuf> {
        self.path.as_deref().and_then(Path::parent).map(file_in)
    }

    /// The saved copy of this report's uncommitted edits: only while it holds
    /// some, owns the copy's lock, and its last save reached the disk. A file
    /// another mtui owns, or one a failed save left behind, does not hold
    /// these edits. Checked on a blocking thread (see [`DiskHandle`]).
    pub async fn saved_uncommitted(&self) -> Option<PathBuf> {
        if !self.document_dirty {
            return None;
        }
        self.disk_handle().off_thread(DiskHandle::saved_copy).await
    }

    /// What blocking work on the saved copy needs, cloned out of this report.
    #[must_use]
    pub fn disk_handle(&self) -> DiskHandle {
        DiskHandle {
            slot: Arc::clone(&self.uncommitted_disk),
            dir: self
                .path
                .as_deref()
                .and_then(Path::parent)
                .map(Path::to_path_buf),
        }
    }

    /// The copy an earlier run saved, for reading; touches no file and no lock.
    ///
    /// # Errors
    ///
    /// [`RestoreError::Held`], [`RestoreError::NothingSaved`] or
    /// [`RestoreError::Unreadable`].
    pub fn pending_saved(&self) -> Result<(&PendingEdits, &SavedEdits), RestoreError> {
        let Some(pending) = self.pending_uncommitted.as_ref() else {
            return Err(match &self.held_uncommitted {
                Some(held) => RestoreError::Held(held.path.clone()),
                None => RestoreError::NothingSaved,
            });
        };
        match &pending.saved {
            Ok(saved) => Ok((pending, saved)),
            Err(reason) => Err(RestoreError::Unreadable {
                path: pending.path.clone(),
                reason: reason.clone(),
            }),
        }
    }

    /// The refusal for a write while a copy an earlier run saved is pending.
    #[must_use]
    pub fn pending_refusal(&self) -> Option<SaveError> {
        self.pending_uncommitted
            .as_ref()
            .map(|p| SaveError::Pending(p.path.clone()))
    }

    /// Serializes the document, its `ETag`, the time and this process for a
    /// save, touching no file: [`SaveJob::run`] writes it.
    ///
    /// Returns `Ok(None)` without a document or a working directory: nothing
    /// was loaded from a document, so there is nothing to keep.
    ///
    /// # Errors
    ///
    /// [`SaveError::Pending`] while an earlier run's copy is pending, and
    /// [`SaveError::Serialize`].
    pub fn prepare_save(&self) -> Result<Option<SaveJob>, SaveError> {
        if let Some(refusal) = self.pending_refusal() {
            return Err(refusal);
        }
        let (Some(document), Some(dir)) = (
            self.document.as_ref(),
            self.path.as_deref().and_then(Path::parent),
        ) else {
            return Ok(None);
        };
        let bytes = serde_json::to_vec(&SavedRef {
            format: FORMAT,
            saved_at: &now(),
            etag: self.document_etag.as_deref(),
            writer: this_writer(),
            document,
        })?;
        Ok(Some(SaveJob {
            slot: Arc::clone(&self.uncommitted_disk),
            seq: self.uncommitted_disk.ticket(),
            dir: dir.to_path_buf(),
            bytes,
        }))
    }

    /// [`prepare_save`](Self::prepare_save), then [`SaveJob::run`] inline.
    ///
    /// # Errors
    ///
    /// See [`SaveError`].
    pub fn save_uncommitted(&self) -> Result<Option<PathBuf>, SaveError> {
        self.prepare_save()?.map(SaveJob::run).transpose()
    }

    /// The save that moves the saved copy onto
    /// [`document_etag`](Self::document_etag) after a write that left the
    /// server's document as it was under `was` (only its statistics changed),
    /// so the edits stay restorable; `None` when there is nothing to move.
    ///
    /// A [pending](Self::pending_uncommitted) copy keeps its own document and
    /// moves only when it was made on `was`: one made on another copy still
    /// conflicts.
    #[must_use = "run the returned save"]
    pub(crate) fn rebase_saved(&mut self, was: &str) -> Option<SaveJob> {
        if !self.document_dirty {
            return None;
        }
        let unsaved = |e: &dyn std::fmt::Display| {
            tracing::warn!(error = %e, "uncommitted document edits not saved");
        };
        let Some(pending) = self.pending_uncommitted.as_mut() else {
            return self.prepare_save().inspect_err(|e| unsaved(e)).ok()?;
        };
        if !pending.base_matches(Some(was)) {
            return None;
        }
        let saved = pending.saved.as_mut().ok()?;
        let dir = pending.path.parent()?.to_path_buf();
        let bytes = serde_json::to_vec(&SavedRef {
            format: FORMAT,
            saved_at: &saved.saved_at,
            etag: self.document_etag.as_deref(),
            writer: &saved.writer,
            document: &saved.document,
        })
        .inspect_err(|e| unsaved(e))
        .ok()?;
        saved.etag.clone_from(&self.document_etag);
        Some(SaveJob {
            slot: Arc::clone(&self.uncommitted_disk),
            seq: self.uncommitted_disk.ticket(),
            dir,
            bytes,
        })
    }

    /// Clears the dirty state after the document was uploaded or replaced by
    /// the server's, removing the saved copy this report owns on a blocking
    /// thread. A failed removal is kept in
    /// [`uncommitted_delete_failed`](Self::uncommitted_delete_failed).
    pub(crate) async fn clear_uncommitted(&mut self) {
        self.document_dirty = false;
        self.pending_uncommitted = None;
        if let Err(e) = self
            .disk_handle()
            .off_thread(DiskHandle::remove_owned)
            .await
        {
            tracing::warn!(error = %e, "could not remove the saved uncommitted edits");
            self.uncommitted_delete_failed = Some(e);
        }
    }

    /// Deletes the saved copy ([`DiskHandle::discard`], on a blocking thread)
    /// and [applies](Self::apply_discard) the outcome.
    ///
    /// # Errors
    ///
    /// The I/O error from the removal; the state is then unchanged.
    pub async fn discard_uncommitted(&mut self) -> Result<Discarded, DiscardError> {
        let outcome = self.disk_handle().off_thread(DiskHandle::discard).await?;
        self.apply_discard(outcome);
        Ok(outcome)
    }

    /// Drops the state a discard's `outcome` ends: a pending copy and the
    /// dirtiness it implied (what is in memory is the server's copy again) and
    /// a held one, unless the copy is still held by another running mtui.
    pub fn apply_discard(&mut self, outcome: Discarded) {
        if outcome != Discarded::Held {
            self.held_uncommitted = None;
            if self.pending_uncommitted.take().is_some() {
                self.document_dirty = false;
            }
        }
    }

    /// Brings the saved copy in line with the in-memory state after a rollback,
    /// on a blocking thread: saved while dirty, removed when clean. A pending
    /// copy is left alone.
    pub async fn sync_uncommitted(&mut self) {
        if self.pending_uncommitted.is_some() {
            return;
        }
        if self.document_dirty {
            let saved = match self.prepare_save() {
                Ok(Some(job)) => off_thread(move || job.run().map(drop)).await,
                Ok(None) => Ok(()),
                Err(e) => Err(e),
            };
            if let Err(e) = saved {
                tracing::warn!(error = %e, "uncommitted document edits not saved");
            }
        } else if let Err(e) = self
            .disk_handle()
            .off_thread(DiskHandle::remove_owned)
            .await
        {
            tracing::warn!(error = %e, "could not remove the saved uncommitted edits");
        }
    }

    /// Sweeps stale temps in `dir` when no copy is there, taking the lock only
    /// for the sweep: holding it without a copy would refuse another
    /// report's saves.
    fn sweep_unowned_temps(&self, dir: &Path) {
        let prefix = format!(".{FILE_NAME}.");
        let stale = std::fs::read_dir(dir).is_ok_and(|mut entries| {
            entries.any(|e| e.is_ok_and(|e| e.file_name().to_string_lossy().starts_with(&prefix)))
        });
        if !stale {
            return;
        }
        let mut disk = self.uncommitted_disk.disk();
        if matches!(acquire(&mut disk, dir), Ok(Acquired::Fresh)) {
            sweep_stale_temps(dir);
            disk.lock = Hold::None;
        }
    }

    /// Looks for a copy saved by an earlier run. One whose lock is free leaves
    /// the report dirty with it [pending](Self::pending_uncommitted) and the
    /// lock held; one another running mtui holds is only
    /// [noted](Self::held_uncommitted).
    pub(crate) fn detect_uncommitted(&mut self) {
        let Some(id) = self.document.as_ref().map(|d| d.id.clone()) else {
            return;
        };
        let Some(dir) = self.path.as_deref().and_then(Path::parent) else {
            return;
        };
        let saved = match read(dir, &id) {
            Ok(None) => {
                self.sweep_unowned_temps(dir);
                return;
            }
            Ok(Some(saved)) => Ok(Box::new(saved)),
            Err(reason) => Err(reason),
        };
        let path = file_in(dir);
        let acquired = acquire(&mut self.uncommitted_disk.disk(), dir);
        if matches!(acquired, Ok(Acquired::Fresh | Acquired::Unsupported)) {
            sweep_stale_temps(dir);
        }
        if matches!(acquired, Ok(Acquired::Held)) {
            tracing::warn!(path = %path.display(), "found uncommitted document edits another running mtui owns");
            self.held_uncommitted = Some(PendingEdits { path, saved });
            return;
        }
        tracing::warn!(path = %path.display(), "found uncommitted document edits saved by an earlier run");
        self.pending_uncommitted = Some(PendingEdits { path, saved });
        self.document_dirty = true;
    }
}

#[cfg(test)]
mod tests {
    use mtui_config::options::Config;
    use mtui_types::fixtures::{MAINTENANCE_NEW_ISSUES, MAINTENANCE_OBS};
    use serde_json::{Value, json};

    use super::*;
    use crate::reports::ObsReport;

    /// A report loaded from `MAINTENANCE_OBS` under `dir`, at `etag`.
    fn loaded(dir: &Path, etag: Option<&str>) -> TestReportBase {
        let mut base = TestReportBase::new(Config::default());
        base.path = Some(dir.join("log"));
        base.document = Some(MAINTENANCE_OBS.parse().unwrap());
        base.document_etag = etag.map(str::to_owned);
        base
    }

    /// [`loaded`], then looking for a saved copy as a load does.
    fn found(dir: &Path, etag: Option<&str>) -> TestReportBase {
        let mut base = loaded(dir, etag);
        base.detect_uncommitted();
        base
    }

    fn set_verdict(base: &mut TestReportBase, verdict: &str) {
        let doc = base.document.as_ref().unwrap();
        base.document = Some(doc.with_section(Section::Verdict, json!(verdict)).unwrap());
    }

    fn saved_json(dir: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(file_in(dir)).expect("the saved copy")).unwrap()
    }

    /// Writes, without ever taking the lock, the copy `base` would save. A
    /// sibling test forking `/bin/sh` can keep a dropped report's lock alive
    /// until its child execs, so "the writer has gone" is planted, not dropped.
    fn plant_saved(base: &TestReportBase) -> Vec<u8> {
        let job = base.prepare_save().unwrap().expect("a save");
        std::fs::create_dir_all(&job.dir).unwrap();
        std::fs::write(file_in(&job.dir), &job.bytes).unwrap();
        job.bytes
    }

    /// Writes a copy a run that has since ended saved, and returns its bytes.
    fn orphan(dir: &Path, verdict: &str) -> Vec<u8> {
        let mut writer = loaded(dir, Some("\"e1\""));
        set_verdict(&mut writer, verdict);
        plant_saved(&writer)
    }

    fn plant(dir: &Path, raw: &[u8]) {
        std::fs::write(file_in(dir), raw).unwrap();
    }

    fn envelope(document: &Value) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "format": 2, "saved_at": "2026-12-09T10:00:00Z", "etag": "\"e1\"",
            "writer": this_writer(), "document": document,
        }))
        .unwrap()
    }

    /// A load over the planted copy finds it pending, unreadable for a
    /// reason containing `why`, dirty, and leaves the file as it was.
    fn assert_unreadable(dir: &Path, why: &str) {
        let before = std::fs::symlink_metadata(file_in(dir))
            .ok()
            .map(|m| m.len());
        let base = found(dir, Some("\"e1\""));
        let pending = base.pending_uncommitted.as_ref().expect("pending");
        let reason = pending.saved.as_ref().expect_err("unreadable");
        assert!(reason.contains(why), "{reason}");
        assert!(base.document_dirty);
        assert_eq!(
            std::fs::symlink_metadata(file_in(dir))
                .ok()
                .map(|m| m.len()),
            before
        );
    }

    #[test]
    fn an_authored_write_saves_the_document_its_etag_the_time_and_the_writer() {
        let tmp = tempfile::tempdir().unwrap();
        let mut base = loaded(tmp.path(), Some("\"e1\""));
        set_verdict(&mut base, "PASSED");

        base.mark_document_authored(&["/verdict"]).expect("saved");

        let saved = saved_json(tmp.path());
        assert_eq!(saved["format"], 2);
        assert_eq!(saved["etag"], "\"e1\"");
        assert_eq!(
            saved["document"],
            serde_json::to_value(base.document.as_ref().unwrap()).unwrap()
        );
        assert_eq!(saved["writer"]["pid"], std::process::id());
        assert!(
            chrono::DateTime::parse_from_rfc3339(saved["saved_at"].as_str().unwrap()).is_ok(),
            "{saved}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_saved_copy_is_mode_0600() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempfile::tempdir().unwrap();
        let mut base = loaded(tmp.path(), Some("\"e1\""));

        base.mark_document_authored(&["/verdict"]).expect("saved");

        let mode = std::fs::metadata(file_in(tmp.path()))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn a_group_or_world_writable_directory_of_ours_is_tightened_and_saves() {
        use std::os::unix::fs::PermissionsExt as _;
        for mode in [0o775, 0o777] {
            let tmp = tempfile::tempdir().unwrap();
            std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(mode)).unwrap();
            let mut base = loaded(tmp.path(), Some("\"e1\""));

            base.mark_document_authored(&["/verdict"]).expect("saved");

            let now = std::fs::metadata(tmp.path()).unwrap().permissions().mode();
            assert_eq!(now & 0o777, 0o755, "{mode:o}");
            assert!(file_in(tmp.path()).is_file());
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_group_or_world_writable_file_is_unreadable() {
        use std::os::unix::fs::PermissionsExt as _;
        for mode in [0o664, 0o666] {
            let tmp = tempfile::tempdir().unwrap();
            std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
            orphan(tmp.path(), "PASSED");
            std::fs::set_permissions(file_in(tmp.path()), std::fs::Permissions::from_mode(mode))
                .unwrap();
            assert_unreadable(tmp.path(), "the file is writable by other users");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_filesystem_without_flock_proceeds_unlocked() {
        let tmp = tempfile::tempdir().unwrap();
        for e in [
            io::Error::from(io::ErrorKind::Unsupported),
            io::Error::from_raw_os_error(nix::errno::Errno::EOPNOTSUPP as i32),
            io::Error::from_raw_os_error(nix::errno::Errno::ENOSYS as i32),
        ] {
            let mut state = DiskState::default();
            let got = acquire_with(&mut state, tmp.path(), |_| {
                Err(std::fs::TryLockError::Error(e))
            });
            assert_eq!(got.unwrap(), Acquired::Unsupported);
            assert!(matches!(state.lock, Hold::Unsupported));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_lock_that_fails_this_time_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        for errno in [
            nix::errno::Errno::ENOLCK,
            nix::errno::Errno::EINTR,
            nix::errno::Errno::EACCES,
        ] {
            let mut state = DiskState::default();
            let got = acquire_with(&mut state, tmp.path(), |_| {
                Err(std::fs::TryLockError::Error(io::Error::from_raw_os_error(
                    errno as i32,
                )))
            });
            assert!(got.is_err(), "{errno}");
            assert!(matches!(state.lock, Hold::None), "{errno}");
        }
    }

    /// A temp file as a writer killed mid-save leaves it.
    fn plant_temp(dir: &Path) -> PathBuf {
        let temp = dir.join(format!(".{FILE_NAME}.4242.17.0.tmp"));
        std::fs::write(&temp, b"{}").unwrap();
        temp
    }

    #[test]
    fn stale_temps_beside_a_found_copy_are_swept() {
        let tmp = tempfile::tempdir().unwrap();
        orphan(tmp.path(), "PASSED");
        let temp = plant_temp(tmp.path());
        let keep = tmp.path().join("checkers.log");
        std::fs::write(&keep, b"x").unwrap();

        let base = found(tmp.path(), Some("\"e1\""));

        assert!(base.pending_uncommitted.is_some());
        assert!(!temp.exists());
        assert!(keep.exists());
    }

    #[test]
    fn stale_temps_without_a_copy_are_swept_and_the_lock_left_free() {
        let tmp = tempfile::tempdir().unwrap();
        let temp = plant_temp(tmp.path());

        let base = found(tmp.path(), Some("\"e1\""));

        assert!(!temp.exists());
        assert!(base.pending_uncommitted.is_none());
        // The report's own hold, not the kernel's: a sibling test's forked
        // child can keep the released descriptor alive until it execs.
        assert!(matches!(base.uncommitted_disk.disk().lock, Hold::None));
    }

    #[test]
    fn a_live_writers_temps_are_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let mut owner = loaded(tmp.path(), Some("\"e1\""));
        owner.mark_document_authored(&["/verdict"]).expect("saved");
        let temp = plant_temp(tmp.path());

        let other = found(tmp.path(), Some("\"e1\""));

        assert!(other.held_uncommitted.is_some());
        assert!(temp.exists());
    }

    #[tokio::test]
    async fn a_discard_sweeps_stale_temps() {
        let tmp = tempfile::tempdir().unwrap();
        orphan(tmp.path(), "PASSED");
        let mut base = found(tmp.path(), Some("\"e1\""));
        let temp = plant_temp(tmp.path());

        base.discard_uncommitted().await.unwrap();

        assert!(!temp.exists());
    }

    #[cfg(unix)]
    #[test]
    fn vet_refuses_another_owner() {
        use std::os::unix::fs::MetadataExt as _;
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("f"), b"{}").unwrap();
        let dir = std::fs::metadata(tmp.path()).unwrap();
        let file = std::fs::metadata(tmp.path().join("f")).unwrap();

        assert!(vet(&dir, Some(&file), dir.uid()).is_ok());
        assert_eq!(
            vet_dir(&dir, dir.uid() + 1).unwrap_err(),
            "the directory is owned by another user"
        );
        assert_eq!(
            vet_file(&file, file.uid() + 1).unwrap_err(),
            "the file is owned by another user"
        );
    }

    #[test]
    fn a_found_copy_is_pending_dirty_and_never_overwritten() {
        let tmp = tempfile::tempdir().unwrap();
        let before = orphan(tmp.path(), "PASSED");

        let mut second = found(tmp.path(), Some("\"e1\""));

        assert!(second.document_dirty);
        let pending = second.pending_uncommitted.as_ref().expect("pending");
        assert!(pending.base_matches(Some("\"e1\"")));
        assert_eq!(
            pending.sections_differing(second.document.as_ref().unwrap()),
            ["verdict"]
        );
        assert!(matches!(
            second.mark_document_authored(&["/comment"]),
            Err(SaveError::Pending(_))
        ));
        assert_eq!(std::fs::read(file_in(tmp.path())).unwrap(), before);
    }

    /// A statistics write stored onto the copy at `from`, now at `to`.
    fn synced(from: &str, to: &str) -> crate::commit_upload::Synced {
        crate::commit_upload::Synced {
            based_on: from.to_owned(),
            etag: Some(to.to_owned()),
            raw: MAINTENANCE_OBS.to_owned(),
        }
    }

    /// What a later run restores from the saved copy in `dir`, loading the
    /// server's copy at `etag`: the verdict it brings back.
    fn restored_later(dir: &Path, etag: &str) -> Result<Value, RestoreError> {
        let later = tempfile::tempdir().unwrap();
        plant(later.path(), &std::fs::read(file_in(dir)).unwrap());
        let mut report = report_found(later.path(), Some(etag));
        restore_uncommitted(&mut report)?;
        Ok(report
            .base()
            .document
            .as_ref()
            .unwrap()
            .section(Section::Verdict)
            .unwrap())
    }

    /// A statistics write moves the `ETag` and leaves the document, so the
    /// saved edits follow it and a later run restores them; a write onto
    /// another copy moves nothing. Mutations caught: the saved copy left on
    /// the older `ETag`, the adoption not bound to the copy written onto.
    #[test]
    fn a_statistics_write_moves_the_saved_edits_onto_the_stored_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let mut base = loaded(tmp.path(), Some("\"e1\""));
        set_verdict(&mut base, "PASSED");
        base.mark_document_authored(&["/verdict"]).expect("saved");
        let before = std::fs::read(file_in(tmp.path())).unwrap();

        assert!(base.adopt_synced(&synced("\"other\"", "\"e2\"")).is_none());
        assert_eq!(std::fs::read(file_in(tmp.path())).unwrap(), before);
        assert!(matches!(
            restored_later(tmp.path(), "\"e2\""),
            Err(RestoreError::BaseChanged)
        ));

        let job = base
            .adopt_synced(&synced("\"e1\"", "\"e2\""))
            .expect("adopted");
        job.expect("a save").run().unwrap();

        assert_eq!(base.document_etag.as_deref(), Some("\"e2\""));
        assert_eq!(saved_json(tmp.path())["etag"], json!("\"e2\""));
        assert_eq!(
            restored_later(tmp.path(), "\"e2\"").unwrap(),
            json!("PASSED")
        );
    }

    /// Mutation caught: a clean report given a saved copy by the write.
    #[test]
    fn a_statistics_write_saves_nothing_for_a_clean_report() {
        let tmp = tempfile::tempdir().unwrap();
        let mut base = loaded(tmp.path(), Some("\"e1\""));

        let adopted = base.adopt_synced(&synced("\"e1\"", "\"e2\""));

        assert!(matches!(adopted, Some(None)));
        assert!(!file_in(tmp.path()).exists());
    }

    /// A copy an earlier run saved on the copy written onto moves its base
    /// only: its document, time and writer stay, and it restores in this run
    /// and in a later one. Mutations caught: the loaded document written over
    /// the saved edits, the base moved on disk only, this process or the
    /// current time written into it.
    #[test]
    fn a_statistics_write_moves_the_base_of_a_pending_copy_and_keeps_its_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let mut wanted: Value = serde_json::from_slice(&orphan(tmp.path(), "PASSED")).unwrap();
        wanted["saved_at"] = json!("2026-01-02T03:04:05Z");
        wanted["writer"] = json!({
            "pid": std::process::id() + 1, "host": "another-host",
            "started": "2026-01-02T03:04:05Z",
        });
        plant(tmp.path(), wanted.to_string().as_bytes());
        let mut report = report_found(tmp.path(), Some("\"e1\""));

        let job = report.base_mut().adopt_synced(&synced("\"e1\"", "\"e2\""));
        job.expect("adopted").expect("a save").run().unwrap();

        wanted["etag"] = json!("\"e2\"");
        assert_eq!(saved_json(tmp.path()), wanted);
        assert_eq!(
            restored_later(tmp.path(), "\"e2\"").unwrap(),
            json!("PASSED")
        );
        assert!(report.base().pending_uncommitted.is_some());
        restore_uncommitted(&mut report).expect("restored in this run");
        let document = report.base().document.as_ref().unwrap();
        assert_eq!(document.section(Section::Verdict).unwrap(), json!("PASSED"));
    }

    /// A copy an earlier run saved on another copy of the document is left as
    /// it is, so its restore still reports the conflict. Mutation caught: a
    /// pending copy's base moved whatever it was made on.
    #[test]
    fn a_statistics_write_leaves_a_pending_copy_made_on_another_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let before = orphan(tmp.path(), "PASSED");
        let mut report = report_found(tmp.path(), Some("\"e5\""));

        let adopted = report.base_mut().adopt_synced(&synced("\"e5\"", "\"e6\""));

        assert!(matches!(adopted, Some(None)));
        assert_eq!(std::fs::read(file_in(tmp.path())).unwrap(), before);
        assert!(matches!(
            restore_uncommitted(&mut report),
            Err(RestoreError::BaseChanged)
        ));
        assert!(matches!(
            restored_later(tmp.path(), "\"e6\""),
            Err(RestoreError::BaseChanged)
        ));
    }

    #[test]
    fn unmodelled_keys_survive_save_and_restore() {
        let tmp = tempfile::tempdir().unwrap();
        let mut raw_value: Value = serde_json::from_str(MAINTENANCE_OBS).unwrap();
        raw_value["zz_top"] = json!(1);
        let raw = raw_value.to_string();

        let mut first = loaded(tmp.path(), Some("\"e1\""));
        let doc: ReportDocument = raw.parse().unwrap();
        first.document = Some(doc);
        first.document_etag = Some("\"e1\"".to_owned());
        first.adopt_unmodelled(&raw);
        set_verdict(&mut first, "PASSED");
        plant_saved(&first);

        let mut second = report_found(tmp.path(), Some("\"e1\""));
        assert!(second.base().pending_uncommitted.is_some());
        let doc: ReportDocument = raw.parse().unwrap();
        second.base_mut().document = Some(doc);
        second.base_mut().adopt_unmodelled(&raw);

        restore_uncommitted(&mut second).unwrap();

        let base = second.base();
        let body: Value = serde_json::from_str(
            &base
                .document_unmodelled
                .body(base.document.as_ref().unwrap())
                .unwrap()
                .json,
        )
        .unwrap();
        assert_eq!(body["zz_top"], json!(1));
        assert_eq!(body["verdict"], json!("PASSED"));
    }

    /// Mutations caught: an empty map saved as an absent one, an absent one
    /// restored as empty.
    #[test]
    fn not_composed_survives_save_and_restore() {
        for served in [
            None,
            Some(json!({})),
            Some(json!({"b": ["1-1.aarch64", "1-1.x86_64"]})),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let mut raw: Value = serde_json::from_str(MAINTENANCE_OBS).unwrap();
            if let Some(served) = &served {
                raw["install"]["not_composed"] = served.clone();
            }
            let doc: ReportDocument = raw.to_string().parse().unwrap();
            let mut first = loaded(tmp.path(), Some("\"e1\""));
            first.document = Some(doc.clone());
            set_verdict(&mut first, "PASSED");
            plant_saved(&first);
            let mut second = report_found(tmp.path(), Some("\"e1\""));
            second.base_mut().document = Some(doc);

            restore_uncommitted(&mut second).unwrap();

            let document = second.base().document.as_ref().unwrap();
            assert_eq!(document.section(Section::Verdict), Some(json!("PASSED")));
            assert_eq!(
                document
                    .section(Section::Install)
                    .unwrap()
                    .get("not_composed"),
                served.as_ref()
            );
        }
    }

    #[test]
    fn no_copy_leaves_the_report_clean() {
        let tmp = tempfile::tempdir().unwrap();
        let base = found(tmp.path(), Some("\"e1\""));
        assert!(!base.document_dirty);
        assert!(base.pending_uncommitted.is_none());
        assert!(base.held_uncommitted.is_none());
    }

    #[test]
    fn a_copy_for_another_report_is_unreadable() {
        let tmp = tempfile::tempdir().unwrap();
        let mut other = loaded(tmp.path(), Some("\"e1\""));
        other.document.as_mut().unwrap().id = "SUSE:Maintenance:9:9".to_owned();
        plant_saved(&other);

        assert_unreadable(tmp.path(), "another report");
    }

    #[test]
    fn an_unparseable_copy_is_unreadable() {
        let tmp = tempfile::tempdir().unwrap();
        plant(tmp.path(), b"{not json");
        assert_unreadable(tmp.path(), "key must be a string");
    }

    #[test]
    fn a_copy_breaking_the_schema_names_the_pointer() {
        let tmp = tempfile::tempdir().unwrap();
        let mut doc: Value = serde_json::from_str(MAINTENANCE_OBS).unwrap();
        doc["verdict"] = json!("MAYBE");
        plant(tmp.path(), &envelope(&doc));
        assert_unreadable(tmp.path(), "verdict");
    }

    #[test]
    fn a_copy_from_a_newer_mtui_is_unreadable() {
        let tmp = tempfile::tempdir().unwrap();
        let doc: Value = serde_json::from_str(MAINTENANCE_OBS).unwrap();
        let mut raw: Value = serde_json::from_slice(&envelope(&doc)).unwrap();
        raw["format"] = json!(3);
        plant(tmp.path(), &serde_json::to_vec(&raw).unwrap());
        assert_unreadable(tmp.path(), "written by a newer mtui");
    }

    #[test]
    fn a_directory_at_the_path_is_unreadable() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(file_in(tmp.path())).unwrap();
        assert_unreadable(tmp.path(), "not a regular file");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_at_the_path_is_unreadable() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("elsewhere.json");
        orphan(tmp.path(), "PASSED");
        std::fs::rename(file_in(tmp.path()), &target).unwrap();
        std::os::unix::fs::symlink(&target, file_in(tmp.path())).unwrap();
        assert_unreadable(tmp.path(), "not a regular file");
    }

    #[cfg(unix)]
    #[test]
    fn a_copy_in_a_group_or_world_writable_directory_is_unreadable() {
        use std::os::unix::fs::PermissionsExt as _;
        for mode in [0o775, 0o777] {
            let tmp = tempfile::tempdir().unwrap();
            orphan(tmp.path(), "PASSED");
            std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(mode)).unwrap();
            assert_unreadable(tmp.path(), "writable by other users");
        }
    }

    #[test]
    fn an_oversize_copy_is_unreadable() {
        let tmp = tempfile::tempdir().unwrap();
        let mut raw = b"{\"pad\":\"".to_vec();
        raw.resize(usize::try_from(MAX_BYTES).unwrap() + 16, b'x');
        plant(tmp.path(), &raw);
        assert_unreadable(tmp.path(), "larger than 8 MiB");
    }

    #[test]
    fn new_issues_are_rederived_from_issues_on_read() {
        let tmp = tempfile::tempdir().unwrap();
        let fixture: ReportDocument = MAINTENANCE_NEW_ISSUES.parse().unwrap();
        assert!(fixture.new_issues.as_ref().is_some_and(|n| !n.is_empty()));
        let mut doc: Value = serde_json::from_str(MAINTENANCE_NEW_ISSUES).unwrap();
        doc["new_issues"] = json!([]);
        plant(tmp.path(), &envelope(&doc));

        let base = found(tmp.path(), Some("\"e1\""));

        let saved = base
            .pending_uncommitted
            .as_ref()
            .unwrap()
            .saved
            .as_ref()
            .unwrap();
        assert_eq!(saved.document.new_issues, fixture.new_issues);
    }

    /// An `ObsReport` loaded from `MAINTENANCE_OBS` under `dir` that found the
    /// saved copy there.
    fn report_found(dir: &Path, etag: Option<&str>) -> ObsReport {
        let mut report = ObsReport::new(Config::default());
        *report.base_mut() = found(dir, etag);
        report
    }

    #[cfg(unix)]
    #[test]
    fn pending_saved_names_why_nothing_can_be_read() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempfile::tempdir().unwrap();
        assert!(matches!(
            found(tmp.path(), Some("\"e1\"")).pending_saved(),
            Err(RestoreError::NothingSaved)
        ));

        let mut owner = loaded(tmp.path(), Some("\"e1\""));
        owner.mark_document_authored(&["/verdict"]).expect("saved");
        let held = found(tmp.path(), Some("\"e1\""));
        assert!(held.held_uncommitted.as_ref().unwrap().saved.is_ok());
        assert!(
            matches!(held.pending_saved(), Err(RestoreError::Held(p)) if p == file_in(tmp.path()))
        );
        drop(owner);

        let tmp = tempfile::tempdir().unwrap();
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        orphan(tmp.path(), "PASSED");
        std::fs::set_permissions(file_in(tmp.path()), std::fs::Permissions::from_mode(0o600))
            .unwrap();
        let base = found(tmp.path(), Some("\"e1\""));
        let (pending, saved) = base.pending_saved().expect("readable");
        assert_eq!(pending.path, file_in(tmp.path()));
        assert_eq!(
            saved.document.section(Section::Verdict),
            Some(json!("PASSED"))
        );

        let tmp = tempfile::tempdir().unwrap();
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        orphan(tmp.path(), "PASSED");
        std::fs::set_permissions(file_in(tmp.path()), std::fs::Permissions::from_mode(0o664))
            .unwrap();
        let base = found(tmp.path(), Some("\"e1\""));
        let err = base.pending_saved().expect_err("unreadable");
        assert!(
            matches!(&err, RestoreError::Unreadable { reason, .. } if reason.contains("writable by other users")),
            "{err}"
        );
    }

    #[test]
    fn edits_saved_without_an_etag_are_never_restored() {
        let tmp = tempfile::tempdir().unwrap();
        let mut writer = loaded(tmp.path(), None);
        set_verdict(&mut writer, "PASSED");
        plant_saved(&writer);
        let mut report = report_found(tmp.path(), None);
        let before = report.base().document.clone();

        assert!(
            !report
                .base()
                .pending_uncommitted
                .as_ref()
                .unwrap()
                .base_matches(None)
        );
        assert!(matches!(
            restore_uncommitted(&mut report),
            Err(RestoreError::BaseChanged)
        ));
        assert_eq!(report.base().document, before);
    }

    #[tokio::test]
    async fn discard_removes_the_copy_and_the_pending_dirt() {
        let tmp = tempfile::tempdir().unwrap();
        orphan(tmp.path(), "PASSED");
        let mut base = found(tmp.path(), Some("\"e1\""));

        assert_eq!(
            base.discard_uncommitted().await.unwrap(),
            Discarded::Deleted
        );

        assert!(!base.document_dirty);
        assert!(base.pending_uncommitted.is_none());
        assert!(!file_in(tmp.path()).exists());
    }

    #[tokio::test]
    async fn a_rollback_to_clean_removes_the_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let mut base = loaded(tmp.path(), Some("\"e1\""));
        base.mark_document_authored(&["/verdict"]).expect("saved");

        base.document_dirty = false;
        base.sync_uncommitted().await;

        assert!(!file_in(tmp.path()).exists());
    }

    #[tokio::test]
    async fn a_rollback_while_dirty_saves_the_rolled_back_document() {
        let tmp = tempfile::tempdir().unwrap();
        let mut base = loaded(tmp.path(), Some("\"e1\""));
        set_verdict(&mut base, "PASSED");
        base.mark_document_authored(&["/verdict"]).expect("saved");
        set_verdict(&mut base, "FAILED");

        base.sync_uncommitted().await;

        assert_eq!(saved_json(tmp.path())["document"]["verdict"], "FAILED");
    }

    #[test]
    fn a_later_snapshot_is_not_overwritten_by_an_earlier_one() {
        let tmp = tempfile::tempdir().unwrap();
        let mut base = loaded(tmp.path(), Some("\"e1\""));
        set_verdict(&mut base, "PASSED");
        let a = base.prepare_save().unwrap().unwrap();
        set_verdict(&mut base, "FAILED");
        let b = base.prepare_save().unwrap().unwrap();

        b.run().unwrap();
        a.run().unwrap();

        assert_eq!(saved_json(tmp.path())["document"]["verdict"], "FAILED");
    }

    #[tokio::test]
    async fn a_write_landing_after_the_commit_delete_does_not_bring_the_copy_back() {
        let tmp = tempfile::tempdir().unwrap();
        let mut base = loaded(tmp.path(), Some("\"e1\""));
        base.mark_document_authored(&["/verdict"]).expect("saved");
        let late = base.prepare_save().unwrap().unwrap();

        base.clear_uncommitted().await;
        late.run().unwrap();

        assert!(!file_in(tmp.path()).exists());
    }

    #[test]
    fn a_deferred_write_touches_no_file_until_its_save_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let mut base = loaded(tmp.path(), Some("\"e1\""));

        let job = base
            .mark_document_authored_deferred(&["/verdict"])
            .unwrap()
            .expect("a save");
        assert!(base.document_dirty);
        assert!(!file_in(tmp.path()).exists());

        job.run().unwrap();
        assert!(file_in(tmp.path()).is_file());
    }

    #[test]
    fn preparing_a_save_touches_no_file() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("not-yet");
        let base = loaded(&dir, Some("\"e1\""));

        let job = base.prepare_save().unwrap();

        assert!(job.is_some());
        assert!(!dir.exists());
    }

    #[tokio::test]
    async fn only_the_owner_names_the_copy_as_holding_its_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let mut owner = loaded(tmp.path(), Some("\"e1\""));
        owner.mark_document_authored(&["/verdict"]).expect("saved");
        let mut other = found(tmp.path(), Some("\"e1\""));
        other.document_dirty = true;

        assert_eq!(owner.saved_uncommitted().await, Some(file_in(tmp.path())));
        assert_eq!(other.saved_uncommitted().await, None);
    }

    #[tokio::test]
    async fn a_failed_save_leaves_no_copy_holding_the_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let mut base = loaded(tmp.path(), Some("\"e1\""));
        base.mark_document_authored(&["/verdict"]).expect("saved");
        assert!(base.saved_uncommitted().await.is_some());
        std::fs::remove_file(file_in(tmp.path())).unwrap();
        std::fs::create_dir_all(file_in(tmp.path()).join("in-the-way")).unwrap();

        assert!(base.mark_document_authored(&["/comment"]).is_err());

        std::fs::remove_dir_all(file_in(tmp.path())).unwrap();
        orphan(tmp.path(), "PASSED");
        assert_eq!(base.saved_uncommitted().await, None);
    }

    /// A save stuck on its lock file holds the slot's mutex; an async caller
    /// waiting on that mutex must not stop the runtime it runs on.
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_stalled_save_does_not_block_the_runtime() {
        use std::time::{Duration, Instant};
        let tmp = tempfile::tempdir().unwrap();
        let fifo = tmp.path().join(LOCK_NAME);
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
        let mut base = loaded(tmp.path(), Some("\"e1\""));
        base.document_dirty = true;
        let job = base.prepare_save().unwrap().expect("a save");
        let saver = std::thread::spawn(move || job.run());
        let deadline = Instant::now() + Duration::from_secs(10);
        while base.uncommitted_disk.disk.try_lock().is_ok() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(2));
            std::fs::File::open(&fifo)
        });

        let waited =
            tokio::time::timeout(Duration::from_millis(300), base.saved_uncommitted()).await;

        drop(releaser.join());
        drop(saver.join());
        assert!(
            waited.is_err(),
            "the runtime stopped while the save was stalled"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_at_the_lock_file_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("elsewhere");
        std::os::unix::fs::symlink(&target, tmp.path().join(LOCK_NAME)).unwrap();
        let mut base = loaded(tmp.path(), Some("\"e1\""));

        let err = base.mark_document_authored(&["/verdict"]).unwrap_err();

        assert!(matches!(err, SaveError::Io { .. }), "{err:?}");
        assert!(
            !target.exists(),
            "the lock was not created through the link"
        );
        assert!(!file_in(tmp.path()).exists());
    }

    #[test]
    fn a_live_writers_copy_is_held_not_pending_and_names_the_writer() {
        let tmp = tempfile::tempdir().unwrap();
        let mut owner = loaded(tmp.path(), Some("\"e1\""));
        owner.mark_document_authored(&["/verdict"]).expect("saved");

        let other = found(tmp.path(), Some("\"e1\""));

        assert!(other.pending_uncommitted.is_none());
        assert!(!other.document_dirty);
        let held = other.held_uncommitted.as_ref().expect("held");
        assert_eq!(&held.saved.as_ref().unwrap().writer, this_writer());
    }

    #[tokio::test]
    async fn a_second_writer_neither_overwrites_nor_deletes_a_held_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let mut owner = loaded(tmp.path(), Some("\"e1\""));
        owner.mark_document_authored(&["/verdict"]).expect("saved");
        let before = std::fs::read(file_in(tmp.path())).unwrap();
        let mut other = found(tmp.path(), Some("\"e1\""));
        set_verdict(&mut other, "FAILED");

        assert!(matches!(
            other.mark_document_authored(&["/verdict"]),
            Err(SaveError::HeldByOther(_))
        ));
        other.clear_uncommitted().await;
        assert_eq!(other.discard_uncommitted().await.unwrap(), Discarded::Held);
        assert!(other.held_uncommitted.is_some(), "a held copy stays noted");

        assert_eq!(std::fs::read(file_in(tmp.path())).unwrap(), before);
    }

    #[test]
    fn once_the_owner_is_gone_its_copy_is_pending() {
        let tmp = tempfile::tempdir().unwrap();
        let mut owner = loaded(tmp.path(), Some("\"e1\""));
        owner.mark_document_authored(&["/verdict"]).expect("saved");
        drop(owner);

        // A sibling test's forked child keeps a dup of the lock until it execs.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut next = found(tmp.path(), Some("\"e1\""));
        while next.pending_uncommitted.is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
            next = found(tmp.path(), Some("\"e1\""));
        }

        assert!(next.pending_uncommitted.is_some());
        assert!(next.held_uncommitted.is_none());
    }

    #[test]
    fn a_fresh_lock_over_an_existing_copy_refuses_to_overwrite_it() {
        let tmp = tempfile::tempdir().unwrap();
        let before = orphan(tmp.path(), "PASSED");
        let mut late = loaded(tmp.path(), Some("\"e1\""));
        set_verdict(&mut late, "FAILED");

        assert!(matches!(
            late.mark_document_authored(&["/verdict"]),
            Err(SaveError::Pending(_))
        ));
        assert_eq!(std::fs::read(file_in(tmp.path())).unwrap(), before);
    }

    /// Mutation caught: a revision over the base's state (the dirty flag, the
    /// etag) rather than the document alone.
    #[test]
    fn a_restored_copy_has_the_revision_its_writer_had() {
        let tmp = tempfile::tempdir().unwrap();
        let mut writer = loaded(tmp.path(), Some("\"e1\""));
        set_verdict(&mut writer, "PASSED");
        let revision = writer.document_revision().unwrap().unwrap();
        plant_saved(&writer);
        let mut report = report_found(tmp.path(), Some("\"e1\""));
        assert_ne!(
            report.base().document_revision().unwrap().unwrap(),
            revision
        );

        restore_uncommitted(&mut report).expect("restored");

        assert!(report.base().document_dirty);
        assert_eq!(
            report.base().document_revision().unwrap().unwrap(),
            revision
        );
    }
}
