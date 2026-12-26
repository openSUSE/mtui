//! Command logs kept past their host: in memory per `(rrid, host)`, and on
//! disk as one append-only `<RRID>.jsonl` per update, so `show_log`,
//! `{{log:}}` and `report_check` still answer after `remove_host`, `unload`,
//! a reload or a restart.
//!
//! A *generation* is one live [`HostLog`] of one attached [`Target`]: a host
//! attached again starts a new one. A line on disk is one entry of one
//! generation, numbered `n` from 1 as `show_log` numbers it. Kept generations
//! are read-only; a live log is never seeded from them.
//!
//! [`Target`]: mtui_hosts::Target

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mtui_hosts::HostsGroup;
use mtui_types::hostlog::{Build, CommandLog, HostLog, Upload, UploadContent};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _, AsyncWriteExt as _};

use crate::session::Session;

/// The file format version every line carries.
const VERSION: u32 = 1;
/// How much of one update's file a load reads.
const READ_CAP: u64 = 64 * 1024 * 1024;
/// How often a long-lived process prunes again.
const PRUNE_EVERY: Duration = Duration::from_secs(24 * 3600);
/// A file untouched this long is deleted.
const PRUNE_AGE: Duration = Duration::from_secs(90 * 24 * 3600);

/// One kept entry, one JSON object per line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Line {
    v: u32,
    host: String,
    #[serde(rename = "gen")]
    generation: String,
    n: usize,
    build: StoredBuild,
    /// When the line was written, in seconds since the Unix epoch.
    at: u64,
    command: String,
    stdout: String,
    stderr: String,
    exitcode: i16,
    runtime: i64,
    #[serde(default)]
    truncated: bool,
    #[serde(default)]
    timed_out: bool,
    /// When the command was dispatched, in milliseconds since the Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    started: Option<u64>,
    /// The generation's first `prepare` or `update`, once dispatched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    first_install: Option<StoredInstall>,
    /// The file `put` sent, when the entry records an upload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    upload: Option<StoredUpload>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredUpload {
    path: String,
    size: u64,
    sha256: String,
    content: StoredContent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum StoredContent {
    Text(String),
    Binary,
    TooLarge,
    Credentials,
}

impl From<Upload> for StoredUpload {
    fn from(u: Upload) -> Self {
        Self {
            path: u.path,
            size: u.size,
            sha256: u.sha256,
            content: match u.content {
                UploadContent::Text(text) => StoredContent::Text(text),
                UploadContent::Binary => StoredContent::Binary,
                UploadContent::TooLarge => StoredContent::TooLarge,
                UploadContent::Credentials => StoredContent::Credentials,
            },
        }
    }
}

impl From<StoredUpload> for Upload {
    fn from(u: StoredUpload) -> Self {
        Self {
            path: u.path,
            size: u.size,
            sha256: u.sha256,
            content: match u.content {
                StoredContent::Text(text) => UploadContent::Text(text),
                StoredContent::Binary => UploadContent::Binary,
                StoredContent::TooLarge => UploadContent::TooLarge,
                StoredContent::Credentials => UploadContent::Credentials,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct StoredInstall {
    at: usize,
    when: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum StoredBuild {
    Released,
    Update,
    RolledBack,
    Unknown,
}

impl From<Build> for StoredBuild {
    fn from(build: Build) -> Self {
        match build {
            Build::Released => Self::Released,
            Build::Update => Self::Update,
            Build::RolledBack => Self::RolledBack,
            Build::Unknown => Self::Unknown,
        }
    }
}

impl From<StoredBuild> for Build {
    fn from(build: StoredBuild) -> Self {
        match build {
            StoredBuild::Released => Self::Released,
            StoredBuild::Update => Self::Update,
            StoredBuild::RolledBack => Self::RolledBack,
            StoredBuild::Unknown => Self::Unknown,
        }
    }
}

/// How far a live generation has been written.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Cursor {
    generation: String,
    saved: usize,
}

/// The kept logs and the save cursors of the live ones, keyed by
/// `(rrid, host)`. Shared by a session and its forks.
#[derive(Debug, Default)]
pub(crate) struct LogArchive {
    /// Closed generations, oldest first.
    kept: BTreeMap<(String, String), Vec<Kept>>,
    cursors: BTreeMap<(String, String), Cursor>,
}

/// A closed generation; `unsaved` when the file lacks some of it, so only
/// memory holds it whole.
#[derive(Debug, Clone)]
struct Kept {
    log: Arc<HostLog>,
    unsaved: bool,
}

/// Entries `start..end` of one host's live log, claimed for writing.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Claim {
    host: String,
    generation: String,
    start: usize,
    end: usize,
}

impl LogArchive {
    /// Claims the entries of `host`'s live log of `len` entries past its
    /// cursor, advancing it. A log shorter than the cursor is another
    /// target's: it starts a new generation.
    fn reserve(&mut self, rrid: &str, host: &str, len: usize) -> Option<Claim> {
        let key = (rrid.to_owned(), host.to_owned());
        let cursor = match self.cursors.get_mut(&key) {
            Some(c) if c.saved <= len => c,
            _ if len == 0 => return None,
            _ => self
                .cursors
                .entry(key)
                .insert_entry(Cursor {
                    generation: new_generation(),
                    saved: 0,
                })
                .into_mut(),
        };
        let start = std::mem::replace(&mut cursor.saved, len);
        (start < len).then(|| Claim {
            host: host.to_owned(),
            generation: cursor.generation.clone(),
            start,
            end: len,
        })
    }

    /// Hands back a claim whose write failed, so the next save retries it.
    /// Once a later claim has moved the cursor on, a read would stop at the
    /// hole, so the next save writes the whole log as a new generation.
    fn release(&mut self, rrid: &str, claim: &Claim) {
        let Some(c) = self.cursors.get_mut(&(rrid.to_owned(), claim.host.clone())) else {
            return;
        };
        if c.generation != claim.generation {
            return;
        }
        if c.saved == claim.end {
            c.saved = claim.start;
        } else {
            *c = Cursor {
                generation: new_generation(),
                saved: 0,
            };
        }
    }

    /// Ends `host`'s live generation and keeps `log` as its newest; an empty
    /// log keeps nothing. With a log directory (`store`), a log its cursor
    /// has not fully written is marked unsaved.
    fn close(&mut self, rrid: &str, host: &str, log: Arc<HostLog>, store: bool) {
        let key = (rrid.to_owned(), host.to_owned());
        let cursor = self.cursors.remove(&key);
        if !log.is_empty() {
            let unsaved = store && cursor.is_none_or(|c| c.saved < log.len());
            self.kept
                .entry(key)
                .or_default()
                .push(Kept { log, unsaved });
        }
    }

    /// Ends every live generation under `rrid`, keeping nothing.
    fn close_all(&mut self, rrid: &str) {
        self.cursors.retain(|(r, _), _| r != rrid);
    }

    /// Hosts with a kept generation under `rrid`, sorted.
    pub(crate) fn hosts(&self, rrid: &str) -> impl Iterator<Item = (&str, &str)> {
        self.kept
            .keys()
            .filter(move |(r, _)| r == rrid)
            .map(|(r, h)| (r.as_str(), h.as_str()))
    }

    /// Every kept host, under every update.
    pub(crate) fn all_hosts(&self) -> impl Iterator<Item = (&str, &str)> {
        self.kept.keys().map(|(r, h)| (r.as_str(), h.as_str()))
    }

    /// `host`'s kept generations under `rrid`, newest first.
    pub(crate) fn generations(&self, rrid: &str, host: &str) -> Vec<Arc<HostLog>> {
        self.kept
            .get(&(rrid.to_owned(), host.to_owned()))
            .map(|g| g.iter().rev().map(|k| Arc::clone(&k.log)).collect())
            .unwrap_or_default()
    }

    /// `host`'s newest kept generation under `rrid`.
    pub(crate) fn newest(&self, rrid: &str, host: &str) -> Option<Arc<HostLog>> {
        self.kept
            .get(&(rrid.to_owned(), host.to_owned()))?
            .last()
            .map(|k| Arc::clone(&k.log))
    }

    /// Drops every kept log under `rrid`; the files stay.
    pub(crate) fn forget(&mut self, rrid: &str) {
        self.kept.retain(|(r, _), _| r != rrid);
    }

    /// Replaces the kept logs under `rrid` with `read`, keeping the unsaved
    /// ones the file lacks after them.
    fn install(&mut self, rrid: &str, read: BTreeMap<String, Vec<HostLog>>) {
        let mut unsaved: BTreeMap<String, Vec<Kept>> = BTreeMap::new();
        self.kept.retain(|(r, h), gens| {
            if r == rrid {
                gens.retain(|k| k.unsaved);
                if !gens.is_empty() {
                    unsaved.insert(h.clone(), std::mem::take(gens));
                }
                return false;
            }
            true
        });
        for (host, logs) in read {
            let gens = logs
                .into_iter()
                .map(|log| Kept {
                    log: Arc::new(log),
                    unsaved: false,
                })
                .collect();
            self.kept.insert((rrid.to_owned(), host), gens);
        }
        for (host, gens) in unsaved {
            self.kept
                .entry((rrid.to_owned(), host))
                .or_default()
                .extend(gens);
        }
    }
}

/// A fresh generation id, unique across processes:
/// `<pid>-<start in ns>-<counter>`.
fn new_generation() -> String {
    static START: OnceLock<u128> = OnceLock::new();
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let start = *START.get_or_init(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    });
    format!(
        "{}-{start}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// The lines of `claim`'s entries of `log`, URLs masked again.
fn lines(claim: &Claim, log: &HostLog, at: u64) -> Vec<Line> {
    (claim.start..claim.end.min(log.len()))
        .map(|i| {
            let e = log[i].clone().with_urls_masked();
            Line {
                v: VERSION,
                host: claim.host.clone(),
                generation: claim.generation.clone(),
                n: i + 1,
                build: log.build_of(i).into(),
                at,
                command: e.command,
                stdout: e.stdout,
                stderr: e.stderr,
                exitcode: e.exitcode,
                runtime: e.runtime,
                truncated: e.truncated,
                timed_out: e.timed_out,
                started: e
                    .started
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .and_then(|d| u64::try_from(d.as_millis()).ok()),
                first_install: log.first_install().map(|f| StoredInstall {
                    at: f.at,
                    when: f.when,
                }),
                upload: e.upload.map(StoredUpload::from),
            }
        })
        .collect()
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The file `rrid`'s logs are kept in, or `None` for a name that is no file.
fn file_of(dir: &Path, rrid: &str) -> Option<PathBuf> {
    (!rrid.is_empty() && !rrid.contains('/') && !rrid.starts_with('.'))
        .then(|| dir.join(format!("{rrid}.jsonl")))
}

/// Logs a failure to keep logs once per process: the next one is the same.
fn warn_once(what: &str, err: &dyn std::fmt::Display) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !WARNED.swap(true, Ordering::Relaxed) {
        tracing::warn!(
            "cannot {what}: {err}; command logs are kept in memory only, until unload or exit"
        );
    }
}

async fn append(dir: &Path, rrid: &str, lines: &[Line]) -> std::io::Result<()> {
    let Some(path) = file_of(dir, rrid) else {
        return Ok(());
    };
    let mut builder = tokio::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(dir).await?;
    let mut buf = Vec::new();
    for line in lines {
        serde_json::to_writer(&mut buf, line).map_err(std::io::Error::other)?;
        buf.push(b'\n');
    }
    let mut options = tokio::fs::OpenOptions::new();
    options.append(true).create(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(&path).await?;
    // One buffer, so another process's batch lands between whole lines, short
    // of a partial write; a torn line ends its log on read.
    file.write_all(&buf).await?;
    file.flush().await?;
    // After the write, so a file taken up again is fresh by then.
    static LAST_PRUNE: Mutex<Option<SystemTime>> = Mutex::new(None);
    let now = SystemTime::now();
    let due = prune_due(
        &mut LAST_PRUNE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        now,
    );
    if due {
        prune(dir, now).await;
    }
    Ok(())
}

/// Whether a prune is due at `now`, the last one having run at `last`;
/// records `now` when it is.
fn prune_due(last: &mut Option<SystemTime>, now: SystemTime) -> bool {
    let due = last.is_none_or(|at| now.duration_since(at).is_ok_and(|d| d >= PRUNE_EVERY));
    if due {
        *last = Some(now);
    }
    due
}

/// Deletes every `*.jsonl` in `dir` last modified before `now - PRUNE_AGE`.
async fn prune(dir: &Path, now: SystemTime) {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return;
    };
    let Some(cutoff) = now.checked_sub(PRUNE_AGE) else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "jsonl") {
            continue;
        }
        let stale = entry
            .metadata()
            .await
            .and_then(|m| m.modified())
            .is_ok_and(|m| m < cutoff);
        if stale && let Err(e) = tokio::fs::remove_file(&path).await {
            tracing::debug!("cannot delete the old command log {}: {e}", path.display());
        }
    }
}

/// `rrid`'s kept generations per host, oldest first, or `None` when the
/// file is there but cannot be read. Past `cap` bytes only the file's end is
/// read. A line that does not parse, or an `n` that skips one, ends its
/// generation where it stands.
async fn read(dir: &Path, rrid: &str, cap: u64) -> Option<BTreeMap<String, Vec<HostLog>>> {
    let Some(path) = file_of(dir, rrid) else {
        return Some(BTreeMap::new());
    };
    match read_tail(&path, cap).await {
        Ok(text) => Some(parse(&text, &path)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(BTreeMap::new()),
        Err(e) => {
            tracing::warn!("cannot read the kept command logs {}: {e}", path.display());
            None
        }
    }
}

/// Whether the byte before `at` in `path` is a line end.
async fn ends_a_line(path: &Path, at: u64) -> std::io::Result<bool> {
    let mut file = tokio::fs::File::open(path).await?;
    file.seek(std::io::SeekFrom::Start(at - 1)).await?;
    let mut byte = [0u8; 1];
    file.read_exact(&mut byte).await?;
    Ok(byte[0] == b'\n')
}

async fn read_tail(path: &Path, cap: u64) -> std::io::Result<String> {
    let mut file = tokio::fs::File::open(path).await?;
    let len = file.metadata().await?.len();
    let cut = len > cap;
    if cut {
        tracing::warn!(
            "{} is over {} MiB; only its last {} MiB are read",
            path.display(),
            cap / 1024 / 1024,
            cap / 1024 / 1024
        );
        file.seek(std::io::SeekFrom::Start(len - cap)).await?;
    }
    let mut bytes = Vec::new();
    file.take(cap).read_to_end(&mut bytes).await?;
    // The first line is the tail of one before the cut, unless the cut
    // falls right after a line end.
    if cut && !ends_a_line(path, len - cap).await? {
        let start = bytes
            .iter()
            .position(|&b| b == b'\n')
            .map_or(bytes.len(), |i| i + 1);
        bytes.drain(..start);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn parse(text: &str, path: &Path) -> BTreeMap<String, Vec<HostLog>> {
    struct Generation {
        log: HostLog,
        build: Build,
        ended: bool,
    }
    let mut hosts: BTreeMap<String, Vec<Generation>> = BTreeMap::new();
    let mut index: HashMap<(String, String), usize> = HashMap::new();
    let mut torn = 0usize;
    let mut gaps = 0usize;
    for raw in text.lines() {
        let Ok(line) = serde_json::from_str::<Line>(raw) else {
            torn += 1;
            continue;
        };
        if line.v != VERSION {
            torn += 1;
            continue;
        }
        let generations = hosts.entry(line.host.clone()).or_default();
        let at = *index
            .entry((line.host.clone(), line.generation.clone()))
            .or_insert_with(|| {
                generations.push(Generation {
                    log: HostLog::new(),
                    build: Build::Released,
                    ended: false,
                });
                generations.len() - 1
            });
        let g = &mut generations[at];
        if g.ended || line.n <= g.log.len() {
            continue;
        }
        if line.n != g.log.len() + 1 {
            g.ended = true;
            gaps += 1;
            continue;
        }
        if let Some(f) = line.first_install {
            g.log.mark_install(f.at, f.when);
        }
        let build = Build::from(line.build);
        if build != g.build {
            g.log.mark(build);
            g.build = build;
        }
        let mut entry = CommandLog::new(
            line.command,
            line.stdout,
            line.stderr,
            line.exitcode,
            line.runtime,
        )
        .with_flags(line.truncated, line.timed_out);
        if let Some(at) = line
            .started
            .and_then(|ms| UNIX_EPOCH.checked_add(Duration::from_millis(ms)))
        {
            entry = entry.with_started(at);
        }
        entry.upload = line.upload.map(Upload::from);
        g.log.push(entry);
    }
    if torn > 0 || gaps > 0 {
        tracing::warn!(
            "{}: {torn} unreadable line(s), {gaps} log(s) cut short at a missing entry",
            path.display()
        );
    }
    hosts
        .into_iter()
        .map(|(host, generations)| {
            let logs: Vec<HostLog> = generations
                .into_iter()
                .map(|g| g.log)
                .filter(|log| !log.is_empty())
                .collect();
            (host, logs)
        })
        .filter(|(_, logs)| !logs.is_empty())
        .collect()
}

/// Claimed entries awaiting their write; built synchronously so no session
/// borrow is held across the write.
#[must_use = "the claimed entries are not written until `write` is awaited"]
pub(crate) struct Unsaved {
    dir: Option<PathBuf>,
    rrid: String,
    claims: Vec<Claim>,
    lines: Vec<Line>,
    archive: Arc<Mutex<LogArchive>>,
    written: bool,
}

impl Unsaved {
    /// Appends the entries to the update's file; `false` when that failed.
    /// A failure hands the claims back for the next save to retry, and is one
    /// warning per process.
    pub(crate) async fn write(mut self) -> bool {
        let Some(dir) = &self.dir else {
            return true;
        };
        if self.lines.is_empty() {
            return true;
        }
        if let Err(e) = append(dir, &self.rrid, &self.lines).await {
            warn_once(&format!("keep command logs in {}", dir.display()), &e);
            return false;
        }
        self.written = true;
        true
    }
}

/// Hands back claims never written, also when the write is dropped mid-way
/// (a hard-aborted call); a line written twice is skipped on read.
impl Drop for Unsaved {
    fn drop(&mut self) {
        if self.written || self.claims.is_empty() {
            return;
        }
        let mut archive = self
            .archive
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for claim in &self.claims {
            archive.release(&self.rrid, claim);
        }
    }
}

/// The live log of each of `group`'s hosts.
pub(crate) fn live_logs(group: &HostsGroup) -> Vec<(String, Arc<HostLog>)> {
    group
        .targets()
        .map(|t| (t.hostname().to_owned(), Arc::new(t.out().clone())))
        .collect()
}

/// `rrid`'s kept logs on disk under `dir`, per host oldest first, for
/// [`Session::install_kept_logs`]: empty without a directory, `None` when
/// the file cannot be read.
pub(crate) async fn read_kept(
    dir: Option<PathBuf>,
    rrid: &str,
) -> Option<BTreeMap<String, Vec<HostLog>>> {
    match dir {
        Some(dir) => read(&dir, rrid, READ_CAP).await,
        None => Some(BTreeMap::new()),
    }
}

impl Session {
    /// The kept-log map, recovering from a poisoned mutex.
    pub(crate) fn archive(&self) -> std::sync::MutexGuard<'_, LogArchive> {
        self.log_archive
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The entries of `rrid`'s attached hosts not yet kept on disk, claimed:
    /// write them with [`Unsaved::write`]. Nothing without a log directory,
    /// or for a template held elsewhere.
    pub(crate) fn unsaved_logs(&self, rrid: &str) -> Unsaved {
        let claimed = self
            .with_report(rrid, |report| self.claim(rrid, &report.base().targets))
            .unwrap_or_default();
        self.unsaved(rrid, claimed)
    }

    /// [`unsaved_logs`](Self::unsaved_logs) for a group already taken out of
    /// its report.
    pub(crate) fn unsaved_group_logs(&self, rrid: &str, group: &HostsGroup) -> Unsaved {
        let claimed = self.claim(rrid, group);
        self.unsaved(rrid, claimed)
    }

    /// Claims under the archive lock; copies the entries outside it.
    fn claim(&self, rrid: &str, group: &HostsGroup) -> (Vec<Claim>, Vec<Line>) {
        // A name no file can hold claims nothing, so its entries stay unsaved.
        let Some(dir) = &self.config.command_log_dir else {
            return Default::default();
        };
        if file_of(dir, rrid).is_none() {
            return Default::default();
        }
        let claims: Vec<Claim> = {
            let mut archive = self.archive();
            group
                .targets()
                .filter_map(|t| archive.reserve(rrid, t.hostname(), t.out().len()))
                .collect()
        };
        let at = now();
        let lines = claims
            .iter()
            .filter_map(|c| Some(lines(c, group.get(&c.host)?.out(), at)))
            .flatten()
            .collect();
        (claims, lines)
    }

    fn unsaved(&self, rrid: &str, (claims, lines): (Vec<Claim>, Vec<Line>)) -> Unsaved {
        Unsaved {
            dir: self.config.command_log_dir.clone(),
            rrid: rrid.to_owned(),
            claims,
            lines,
            archive: Arc::clone(&self.log_archive),
            written: false,
        }
    }

    /// Keeps the command logs of `group`'s hosts under `rrid` after the group
    /// is dropped, so `show_log` still answers for removed hosts. Each host's
    /// live generation ends; an empty log keeps nothing and drops nothing.
    pub(crate) fn retain_detached_logs(&self, rrid: &str, group: &HostsGroup) {
        self.keep_logs(rrid, live_logs(group));
    }

    /// Ends the live generations of `logs`' hosts under `rrid`, keeping each.
    pub(crate) fn keep_logs(&self, rrid: &str, logs: Vec<(String, Arc<HostLog>)>) {
        let store = self.config.command_log_dir.is_some();
        let mut archive = self.archive();
        for (host, log) in logs {
            archive.close(rrid, &host, log, store);
        }
    }

    /// Ends every live generation under `rrid`, as its hosts are dropped
    /// whole: written already, and read back from disk on the next load.
    pub(crate) fn close_command_logs(&self, rrid: &str) {
        self.archive().close_all(rrid);
    }

    /// Replaces the kept logs under `rrid` with `kept`, read by
    /// [`read_kept`], keeping the ones only memory holds.
    pub(crate) fn install_kept_logs(&self, rrid: &str, kept: BTreeMap<String, Vec<HostLog>>) {
        self.archive().install(rrid, kept);
    }

    /// Drops every kept log under `rrid` from memory (after `unload` or a
    /// reload); the files stay.
    pub(crate) fn forget_detached_logs(&self, rrid: &str) {
        self.archive().forget(rrid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl LogArchive {
        fn close_for_test(&mut self, rrid: &str, host: &str, log: Arc<HostLog>) {
            self.close(rrid, host, log, false);
        }

        fn claim(&mut self, rrid: &str, host: &str, log: &HostLog, at: u64) -> Vec<Line> {
            self.reserve(rrid, host, log.len())
                .map(|c| lines(&c, log, at))
                .unwrap_or_default()
        }
    }

    fn log(entries: &[(&str, &str)]) -> HostLog {
        entries
            .iter()
            .map(|(cmd, out)| CommandLog::new(*cmd, *out, "", 0, 1))
            .collect()
    }

    /// Mutations caught: a second claim re-sending saved entries, or `n`
    /// counted from the claim instead of the log.
    #[test]
    fn a_claim_sends_each_entry_once() {
        let mut archive = LogArchive::default();
        let mut live = log(&[("a", "1\n")]);
        let first = archive.claim("R", "h", &live, 7);
        live.push(CommandLog::new("b", "2\n", "", 0, 1));
        let second = archive.claim("R", "h", &live, 8);
        assert_eq!(
            (
                first.len(),
                second.len(),
                second[0].n,
                second[0].command.as_str()
            ),
            (1, 1, 2, "b")
        );
        assert_eq!(first[0].generation, second[0].generation);
        assert!(archive.claim("R", "h", &live, 9).is_empty());
    }

    /// Mutation caught: a shorter log appended to the old generation.
    #[test]
    fn a_shorter_log_starts_a_new_generation() {
        let mut archive = LogArchive::default();
        let old = archive.claim("R", "h", &log(&[("a", ""), ("b", "")]), 1);
        let new = archive.claim("R", "h", &log(&[("c", "")]), 2);
        assert_ne!(old[0].generation, new[0].generation);
        assert_eq!(new[0].n, 1);
    }

    #[test]
    fn closing_an_empty_log_keeps_nothing_and_drops_nothing() {
        let mut archive = LogArchive::default();
        archive.close_for_test("R", "h", Arc::new(log(&[("a", "")])));
        archive.close_for_test("R", "h", Arc::new(HostLog::new()));
        assert_eq!(archive.generations("R", "h").len(), 1);
        archive.close_for_test("R", "h", Arc::new(log(&[("b", "")])));
        let gens = archive.generations("R", "h");
        assert_eq!(
            gens.iter()
                .map(|g| g[0].command.as_str())
                .collect::<Vec<_>>(),
            ["b", "a"]
        );
    }

    /// Mutations caught: dropping the build, rebuilding a mark at the wrong
    /// entry, or a torn line or a gap not ending its generation.
    #[test]
    fn a_read_rebuilds_builds_and_stops_at_a_torn_line() {
        let mut archive = LogArchive::default();
        let mut live = log(&[("a", "")]);
        live.mark(Build::Update);
        live.push(CommandLog::new("b", "", "", 0, 1));
        live.push(CommandLog::new("c", "", "", 0, 1));
        let lines = archive.claim("R", "h", &live, 1);
        let mut text: Vec<String> = lines
            .iter()
            .map(|l| serde_json::to_string(l).unwrap())
            .collect();
        let whole = parse(&format!("{}\n", text.join("\n")), Path::new("f"));
        let read = &whole["h"][0];
        assert_eq!(read.len(), 3);
        assert_eq!(
            (read.build_of(0), read.build_of(1), read.build_of(2)),
            (Build::Released, Build::Update, Build::Update)
        );
        text[1].truncate(10);
        let torn = parse(&text.join("\n"), Path::new("f"));
        assert_eq!(torn["h"][0].len(), 1);
    }

    /// Mutation caught: an unknown build stored or read back as a known one.
    #[test]
    fn an_unknown_build_is_read_back_as_unknown() {
        let mut archive = LogArchive::default();
        let mut live = log(&[("a", "")]);
        live.mark(Build::Unknown);
        live.push(CommandLog::new("b", "", "", 0, 1));
        live.mark(Build::RolledBack);
        live.push(CommandLog::new("c", "", "", 0, 1));
        let text: Vec<String> = archive
            .claim("R", "h", &live, 1)
            .iter()
            .map(|l| serde_json::to_string(l).unwrap())
            .collect();
        assert!(text[1].contains(r#""build":"unknown""#), "{}", text[1]);
        let read = &parse(&text.join("\n"), Path::new("f"))["h"][0];
        assert_eq!(
            (read.build_of(0), read.build_of(1), read.build_of(2)),
            (Build::Released, Build::Unknown, Build::RolledBack)
        );
    }

    #[test]
    fn a_line_masks_urls_again() {
        let mut archive = LogArchive::default();
        let lines = archive.claim(
            "R",
            "h",
            &log(&[("zypper ar https://u:secret@h/r", "https://u:secret@h/r\n")]),
            1,
        );
        let text = serde_json::to_string(&lines[0]).unwrap();
        assert!(!text.contains("secret"), "{text}");
    }

    #[test]
    fn a_name_that_is_no_file_is_not_kept() {
        assert_eq!(file_of(Path::new("/d"), ""), None);
        assert_eq!(file_of(Path::new("/d"), "a/b"), None);
        assert_eq!(file_of(Path::new("/d"), ".."), None);
        assert_eq!(
            file_of(Path::new("/d"), "SUSE:Maintenance:1:2"),
            Some(PathBuf::from("/d/SUSE:Maintenance:1:2.jsonl"))
        );
    }

    #[tokio::test]
    async fn a_file_untouched_for_90_days_is_pruned() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.jsonl");
        let fresh = dir.path().join("fresh.jsonl");
        let other = dir.path().join("keep.txt");
        for p in [&old, &fresh, &other] {
            std::fs::write(p, "x").unwrap();
        }
        let now = SystemTime::now();
        let aged = now - PRUNE_AGE - Duration::from_secs(60);
        for p in [&old, &other] {
            std::fs::File::options()
                .write(true)
                .open(p)
                .unwrap()
                .set_modified(aged)
                .unwrap();
        }
        prune(dir.path(), now).await;
        assert!(!old.exists());
        assert!(fresh.exists());
        assert!(other.exists());
    }

    #[tokio::test]
    async fn a_file_is_private_and_appended() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("command_logs");
        let mut archive = LogArchive::default();
        let mut live = log(&[("a", "")]);
        append(&store, "R", &archive.claim("R", "h", &live, 1))
            .await
            .unwrap();
        live.push(CommandLog::new("b", "", "", 0, 1));
        append(&store, "R", &archive.claim("R", "h", &live, 2))
            .await
            .unwrap();
        let read = read(&store, "R", READ_CAP).await.unwrap();
        assert_eq!(read["h"].len(), 1);
        assert_eq!(read["h"][0].len(), 2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&store), 0o700);
            assert_eq!(mode(&store.join("R.jsonl")), 0o600);
        }
    }

    /// Mutations caught: the start stamp, `truncated` or `timed_out` not
    /// written, so a restored entry differs from the one that ran.
    #[tokio::test]
    async fn a_kept_entry_reads_back_as_it_ran() {
        let dir = tempfile::tempdir().unwrap();
        let ran = CommandLog::new("a", "out", "err", -1, 7)
            .with_flags(true, true)
            .with_started(UNIX_EPOCH + Duration::from_millis(1_765_000_000_123));
        let live: HostLog = std::iter::once(ran.clone()).collect();
        let mut archive = LogArchive::default();
        append(dir.path(), "R", &archive.claim("R", "h", &live, 1))
            .await
            .unwrap();
        let read = read(dir.path(), "R", READ_CAP).await.unwrap();
        assert_eq!(read["h"][0][0], ran);
    }

    /// Mutations caught: an upload's record or any kind of its content not
    /// written, so `{{file:}}` no longer resolves from a kept log.
    #[tokio::test]
    async fn a_kept_upload_reads_back_as_it_was_sent() {
        use mtui_types::hostlog::Upload;
        let dir = tempfile::tempdir().unwrap();
        let live: HostLog = [
            &b"echo ok\n"[..],
            b"\0bin",
            b"curl https://u:p@example.com/\n",
            "x".repeat(300 * 1024).as_bytes(),
        ]
        .iter()
        .map(|bytes| CommandLog::uploaded(Upload::of("/tmp/f", bytes).unwrap()))
        .collect();
        let mut archive = LogArchive::default();
        append(dir.path(), "R", &archive.claim("R", "h", &live, 1))
            .await
            .unwrap();
        let read = read(dir.path(), "R", READ_CAP).await.unwrap();
        assert_eq!(read["h"][0], live);
    }

    /// A line kept before entries carried their flags and start stamp reads
    /// with them cleared.
    #[test]
    fn a_line_without_flags_or_start_reads_unstamped() {
        let text = r#"{"v":1,"host":"h","gen":"g","n":1,"build":"released","at":1,"command":"a","stdout":"","stderr":"","exitcode":0,"runtime":1}"#;
        let read = parse(text, Path::new("f"));
        assert_eq!(read["h"][0][0], CommandLog::new("a", "", "", 0, 1));
    }

    /// Mutations caught: the dispatch driver not saving after a call, or a
    /// later save writing an entry again.
    #[tokio::test]
    async fn each_dispatched_call_appends_only_what_it_ran() {
        use crate::command::Command as _;
        use crate::commands::ShowLog;
        use crate::commands::testkit::{matches, session_scripting_multi};
        const RRID: &str = "SUSE:Maintenance:1:1";
        let store = tempfile::tempdir().unwrap();
        let file = store.path().join("logs").join(format!("{RRID}.jsonl"));
        let lines = || std::fs::read_to_string(&file).unwrap_or_default();
        let (mut s, _buf) = session_scripting_multi(RRID, "h1", &[("a", "1\n"), ("b", "2\n")]);
        s.targets_mut().run("a").await;

        ShowLog.run(&mut s, &matches(&ShowLog, &[])).await.unwrap();
        assert_eq!(lines(), "", "no directory, no file");

        s.config.command_log_dir = Some(store.path().join("logs"));
        ShowLog.run(&mut s, &matches(&ShowLog, &[])).await.unwrap();
        ShowLog.run(&mut s, &matches(&ShowLog, &[])).await.unwrap();
        s.targets_mut().run("b").await;
        ShowLog.run(&mut s, &matches(&ShowLog, &[])).await.unwrap();
        let written: Vec<Line> = lines()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(
            written
                .iter()
                .map(|l| (l.n, l.command.as_str()))
                .collect::<Vec<_>>(),
            [(1, "a"), (2, "b")]
        );
    }

    /// Mutation caught: a failed write losing its entries for good.
    #[test]
    fn a_failed_write_is_claimed_again() {
        let mut archive = LogArchive::default();
        let live = log(&[("a", ""), ("b", "")]);
        let claim = archive.reserve("R", "h", live.len()).unwrap();
        archive.release("R", &claim);
        let again = archive.claim("R", "h", &live, 1);
        assert_eq!(again.iter().map(|l| l.n).collect::<Vec<_>>(), [1, 2]);
    }

    /// Two overlapping saves: the later one is written, the earlier one fails.
    /// Mutations caught: the failed range never written again, and the
    /// generation closed as saved with that range missing from the file.
    #[test]
    fn a_failed_save_overtaken_by_a_later_one_is_written_again() {
        let full = log(&[("a", ""), ("b", ""), ("c", ""), ("d", "")]);
        let overtake = |archive: &mut LogArchive| {
            let first = archive.reserve("R", "h", 2).unwrap();
            let second = archive.reserve("R", "h", full.len()).unwrap();
            archive.release("R", &first);
            lines(&second, &full, 1)
        };

        let mut archive = LogArchive::default();
        let mut file = overtake(&mut archive);
        file.extend(archive.claim("R", "h", &full, 2));
        let text: String = file
            .iter()
            .map(|l| serde_json::to_string(l).unwrap() + "\n")
            .collect();
        let read = parse(&text, Path::new("R.jsonl"));
        assert_eq!(
            read.get("h").and_then(|g| g.last()).map(|l| l.len()),
            Some(4),
            "{text}"
        );

        let mut archive = LogArchive::default();
        let _ = overtake(&mut archive);
        archive.close("R", "h", Arc::new(full.clone()), true);
        assert!(archive.kept[&("R".into(), "h".into())][0].unsaved);
    }

    /// Mutation caught: a save dropped before its write (a hard-aborted
    /// call) keeping its claims, so the entries are never written.
    #[tokio::test]
    async fn a_save_dropped_unwritten_is_claimed_again() {
        use crate::commands::testkit::session_scripting_multi;
        const RRID: &str = "SUSE:Maintenance:1:1";
        let store = tempfile::tempdir().unwrap();
        let (mut s, _buf) = session_scripting_multi(RRID, "h1", &[("a", "1\n")]);
        s.targets_mut().run("a").await;
        s.config.command_log_dir = Some(store.path().to_path_buf());
        drop(s.unsaved_logs(RRID));
        let again = s.unsaved_logs(RRID);
        assert_eq!(again.lines.iter().map(|l| l.n).collect::<Vec<_>>(), [1]);
        drop(again);

        // Dropped mid-append, as `job_cancel`'s hard abort drops it.
        let mut write = Box::pin(s.unsaved_logs(RRID).write());
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(write.as_mut().poll(&mut cx).is_pending());
        drop(write);
        assert!(s.unsaved_logs(RRID).write().await);
        let text = std::fs::read_to_string(store.path().join(format!("{RRID}.jsonl"))).unwrap();
        assert!(s.unsaved_logs(RRID).lines.is_empty(), "written once");
        assert_eq!(text.lines().count(), 1, "{text}");
    }

    /// Past the cap the newest generation is read whole and the line cut
    /// in two is dropped. Mutation caught: reading the file's start.
    #[tokio::test]
    async fn over_the_cap_the_end_of_the_file_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let mut archive = LogArchive::default();
        let old = archive.claim("R", "h", &log(&[("old", &"x".repeat(500))]), 1);
        let new = LogArchive::default().claim("R", "h", &log(&[("new", "y\n")]), 2);
        append(dir.path(), "R", &old).await.unwrap();
        append(dir.path(), "R", &new).await.unwrap();
        let read = read(dir.path(), "R", 300).await.unwrap();
        assert_eq!(read["h"].len(), 1);
        assert_eq!(read["h"][0][0].command, "new");
    }

    #[tokio::test]
    async fn an_unreadable_file_reads_as_none_a_missing_one_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read(dir.path(), "R", READ_CAP).await, Some(BTreeMap::new()));
        std::fs::create_dir(dir.path().join("R.jsonl")).unwrap();
        assert_eq!(read(dir.path(), "R", READ_CAP).await, None);
    }

    /// Mutation caught: a cut on a line boundary dropping the whole line
    /// after it.
    #[tokio::test]
    async fn a_cut_on_a_line_boundary_keeps_the_next_line() {
        let dir = tempfile::tempdir().unwrap();
        let old = LogArchive::default().claim("R", "h", &log(&[("old", "x\n")]), 1);
        let new = LogArchive::default().claim("R", "h", &log(&[("new", "y\n")]), 2);
        append(dir.path(), "R", &old).await.unwrap();
        let head = std::fs::metadata(dir.path().join("R.jsonl")).unwrap().len();
        append(dir.path(), "R", &new).await.unwrap();
        let total = std::fs::metadata(dir.path().join("R.jsonl")).unwrap().len();
        let read = read(dir.path(), "R", total - head).await.unwrap();
        assert_eq!(read["h"].len(), 1, "{read:?}");
        assert_eq!(read["h"][0][0].command, "new");
    }

    /// Mutation caught: pruning once per process, so a long-lived server
    /// never deletes what goes stale after its first write.
    #[test]
    fn a_prune_is_due_again_a_day_later() {
        let t0 = SystemTime::now();
        let mut last = None;
        assert!(prune_due(&mut last, t0));
        assert!(!prune_due(&mut last, t0 + Duration::from_secs(3600)));
        assert!(prune_due(&mut last, t0 + Duration::from_secs(25 * 3600)));
        assert!(!prune_due(&mut last, t0 + Duration::from_secs(26 * 3600)));
    }

    /// A name no file can hold claims nothing, so its entries stay unsaved
    /// and a reload keeps them in memory. Mutation caught: the cursor
    /// advanced for entries that were never written.
    #[tokio::test]
    async fn an_unkeepable_name_claims_nothing_and_stays_in_memory() {
        use crate::commands::testkit::session_scripting_multi;
        const BAD: &str = "a/b";
        let store = tempfile::tempdir().unwrap();
        let (mut s, _buf) = session_scripting_multi("SUSE:Maintenance:1:1", "h1", &[("a", "1\n")]);
        s.targets_mut().run("a").await;
        s.config.command_log_dir = Some(store.path().to_path_buf());
        assert!(s.unsaved_group_logs(BAD, s.targets()).write().await);
        assert!(
            !s.archive()
                .cursors
                .contains_key(&(BAD.to_owned(), "h1".to_owned()))
        );
        s.retain_detached_logs(BAD, s.targets());
        s.install_kept_logs(BAD, BTreeMap::new());
        assert_eq!(s.kept_logs(BAD, "h1").len(), 1);
    }
}
