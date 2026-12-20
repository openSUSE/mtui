//! Staged, atomically published uploads over a dedicated raw SFTP session.
//!
//! Opening the destination for truncation follows a final symlink and writes
//! through a hardlink's shared inode, and exposes a half-written file to
//! readers. An upload therefore never touches the destination until its bytes
//! are complete:
//!
//! 1. the destination's ancestors are checked entry by entry (`lstat`, never
//!    following links) and must belong to root or the upload user and not be
//!    writable by anyone else unless sticky;
//! 2. a private `0700` `.mtui-upload-<uuid>` directory is created beside the
//!    destination, and the payload is created in it exclusively;
//! 3. the payload gets mode `0770` through its handle and is verified;
//! 4. `posix-rename@openssh.com` replaces the destination's directory entry.
//!
//! Anything that cannot be guaranteed fails closed: there is no truncating,
//! remove-then-rename or ordinary-rename fallback. SFTP v3 has no directory
//! handles, so the ancestor check is a policy over trusted parents rather than
//! a race-free proof; another user of the *same* account, or root, is out of
//! scope. Atomic publication is not durability: nothing is `fsync`ed.

use std::collections::HashMap;
use std::path::Path;

use futures::future;
use mtui_types::sanitize::{QUOTE_LIMIT, one_line, quoted};
use russh_sftp::client::RawSftpSession;
use russh_sftp::client::error::Error as SftpError;
use russh_sftp::client::rawsession::Limits;
use russh_sftp::protocol::{FileAttributes, OpenFlags, Packet, SftpHandle, StatusCode, Version};

use crate::error::{HostError, Result, UploadRefusal};

pub(super) const POSIX_RENAME: &str = "posix-rename@openssh.com";
const LIMITS: &str = "limits@openssh.com";
const STAGE_PREFIX: &str = ".mtui-upload-";
const PAYLOAD: &str = "payload";
/// Longest start directory accepted from the server: Linux's `PATH_MAX`.
const MAX_START_DIR: usize = 4096;
const STAGE_ATTEMPTS: usize = 3;
const DEFAULT_CHUNK: usize = 32 * 1024;
const WRITE_WINDOW: usize = 8;
/// What a write request adds to its payload: length, type, id, handle length,
/// offset and data length (25 bytes) plus the longest handle SFTP allows.
const WRITE_OVERHEAD: u64 = 25 + 256;
const LSTAT_WINDOW: usize = 16;
const PUBLISHED_MODE: u32 = 0o770;
const NEW_DIR_MODE: u32 = 0o755;
const S_IFMT: u32 = 0o170_000;
const S_IFDIR: u32 = 0o040_000;
const S_IFREG: u32 = 0o100_000;
const STICKY: u32 = 0o1000;
const OTHERS_WRITE: u32 = 0o022;

/// The raw SFTP verbs an upload needs. `RawSftpSession` is the one production
/// implementor; tests script another to observe the exact request order.
pub(super) trait SftpOps {
    async fn realpath(&self, path: &str) -> std::result::Result<String, SftpError>;
    async fn lstat(&self, path: &str) -> std::result::Result<FileAttributes, SftpError>;
    async fn mkdir(&self, path: &str, mode: u32) -> std::result::Result<(), SftpError>;
    async fn create_exclusive(
        &self,
        path: &str,
        mode: u32,
    ) -> std::result::Result<SftpHandle, SftpError>;
    async fn write(
        &self,
        handle: &SftpHandle,
        offset: u64,
        data: &[u8],
    ) -> std::result::Result<(), SftpError>;
    async fn fchmod(&self, handle: &SftpHandle, mode: u32) -> std::result::Result<(), SftpError>;
    async fn fstat(&self, handle: &SftpHandle) -> std::result::Result<FileAttributes, SftpError>;
    async fn close(&self, handle: &SftpHandle) -> std::result::Result<(), SftpError>;
    async fn remove(&self, path: &str) -> std::result::Result<(), SftpError>;
    async fn rmdir(&self, path: &str) -> std::result::Result<(), SftpError>;
    async fn posix_rename(&self, from: &str, to: &str) -> std::result::Result<(), SftpError>;

    /// A name for a staging directory, unique per call.
    fn stage_name(&self) -> String {
        format!("{STAGE_PREFIX}{}", uuid::Uuid::new_v4().simple())
    }

    /// Largest write that fits the server's advertised limits.
    fn write_chunk(&self) -> usize {
        DEFAULT_CHUNK
    }
}

fn mode_attrs(mode: u32) -> FileAttributes {
    FileAttributes {
        permissions: Some(mode),
        ..FileAttributes::empty()
    }
}

fn expect_ok(packet: Packet) -> std::result::Result<(), SftpError> {
    match packet {
        Packet::Status(s) if s.status_code == StatusCode::Ok => Ok(()),
        Packet::Status(s) => Err(SftpError::Status(s)),
        _ => Err(SftpError::UnexpectedPacket),
    }
}

impl SftpOps for RawSftpSession {
    async fn realpath(&self, path: &str) -> std::result::Result<String, SftpError> {
        let name = RawSftpSession::realpath(self, path).await?;
        name.files
            .into_iter()
            .next()
            .map(|f| f.filename)
            .ok_or(SftpError::UnexpectedPacket)
    }

    async fn lstat(&self, path: &str) -> std::result::Result<FileAttributes, SftpError> {
        Ok(RawSftpSession::lstat(self, path).await?.attrs)
    }

    async fn mkdir(&self, path: &str, mode: u32) -> std::result::Result<(), SftpError> {
        RawSftpSession::mkdir(self, path, mode_attrs(mode))
            .await
            .map(drop)
    }

    async fn create_exclusive(
        &self,
        path: &str,
        mode: u32,
    ) -> std::result::Result<SftpHandle, SftpError> {
        let flags = OpenFlags::CREATE | OpenFlags::WRITE | OpenFlags::EXCLUDE;
        Ok(RawSftpSession::open(self, path, flags, mode_attrs(mode))
            .await?
            .handle)
    }

    async fn write(
        &self,
        handle: &SftpHandle,
        offset: u64,
        data: &[u8],
    ) -> std::result::Result<(), SftpError> {
        RawSftpSession::write(self, handle, offset, data.to_vec())
            .await
            .map(drop)
    }

    async fn fchmod(&self, handle: &SftpHandle, mode: u32) -> std::result::Result<(), SftpError> {
        RawSftpSession::fsetstat(self, handle, mode_attrs(mode))
            .await
            .map(drop)
    }

    async fn fstat(&self, handle: &SftpHandle) -> std::result::Result<FileAttributes, SftpError> {
        Ok(RawSftpSession::fstat(self, handle).await?.attrs)
    }

    async fn close(&self, handle: &SftpHandle) -> std::result::Result<(), SftpError> {
        RawSftpSession::close(self, handle).await.map(drop)
    }

    async fn remove(&self, path: &str) -> std::result::Result<(), SftpError> {
        RawSftpSession::remove(self, path).await.map(drop)
    }

    async fn rmdir(&self, path: &str) -> std::result::Result<(), SftpError> {
        RawSftpSession::rmdir(self, path).await.map(drop)
    }

    async fn posix_rename(&self, from: &str, to: &str) -> std::result::Result<(), SftpError> {
        let payload =
            rename_payload(from, to).map_err(|e| SftpError::UnexpectedBehavior(e.to_owned()))?;
        expect_ok(self.extended(POSIX_RENAME, payload).await?)
    }
}

/// Wire form of `posix-rename@openssh.com`: two SSH strings, source then
/// destination.
fn rename_payload(from: &str, to: &str) -> std::result::Result<Vec<u8>, &'static str> {
    let mut out = Vec::with_capacity(8 + from.len() + to.len());
    for part in [from, to] {
        let len = u32::try_from(part.len()).map_err(|_| "path too long for SFTP")?;
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(part.as_bytes());
    }
    Ok(out)
}

/// Refuses a server that cannot publish atomically, before anything is opened.
pub(super) fn require_posix_rename(
    extensions: &HashMap<String, String>,
) -> std::result::Result<(), UploadRefusal> {
    match extensions.get(POSIX_RENAME).map(String::as_str) {
        Some("1") => Ok(()),
        _ => Err(UploadRefusal::PosixRenameUnavailable),
    }
}

/// A raw session paired with the largest write the server accepts.
pub(super) struct UploadSession<'a> {
    pub(super) raw: &'a RawSftpSession,
    pub(super) chunk: usize,
}

impl SftpOps for UploadSession<'_> {
    async fn realpath(&self, path: &str) -> std::result::Result<String, SftpError> {
        SftpOps::realpath(self.raw, path).await
    }

    async fn lstat(&self, path: &str) -> std::result::Result<FileAttributes, SftpError> {
        SftpOps::lstat(self.raw, path).await
    }

    async fn mkdir(&self, path: &str, mode: u32) -> std::result::Result<(), SftpError> {
        SftpOps::mkdir(self.raw, path, mode).await
    }

    async fn create_exclusive(
        &self,
        path: &str,
        mode: u32,
    ) -> std::result::Result<SftpHandle, SftpError> {
        SftpOps::create_exclusive(self.raw, path, mode).await
    }

    async fn write(
        &self,
        handle: &SftpHandle,
        offset: u64,
        data: &[u8],
    ) -> std::result::Result<(), SftpError> {
        SftpOps::write(self.raw, handle, offset, data).await
    }

    async fn fchmod(&self, handle: &SftpHandle, mode: u32) -> std::result::Result<(), SftpError> {
        SftpOps::fchmod(self.raw, handle, mode).await
    }

    async fn fstat(&self, handle: &SftpHandle) -> std::result::Result<FileAttributes, SftpError> {
        SftpOps::fstat(self.raw, handle).await
    }

    async fn close(&self, handle: &SftpHandle) -> std::result::Result<(), SftpError> {
        SftpOps::close(self.raw, handle).await
    }

    async fn remove(&self, path: &str) -> std::result::Result<(), SftpError> {
        SftpOps::remove(self.raw, path).await
    }

    async fn rmdir(&self, path: &str) -> std::result::Result<(), SftpError> {
        SftpOps::rmdir(self.raw, path).await
    }

    async fn posix_rename(&self, from: &str, to: &str) -> std::result::Result<(), SftpError> {
        SftpOps::posix_rename(self.raw, from, to).await
    }

    fn write_chunk(&self) -> usize {
        self.chunk
    }
}

/// The write size that fits the server's advertised limits: the client refuses
/// both a payload above `write_len` and a whole request above `packet_len`.
fn chunk_for(limits: &Limits) -> usize {
    let by_write = limits.write_len.unwrap_or(u64::MAX);
    let by_packet = limits
        .packet_len
        .map_or(u64::MAX, |max| max.saturating_sub(WRITE_OVERHEAD));
    let chunk = by_write.min(by_packet).min(DEFAULT_CHUNK as u64);
    usize::try_from(chunk).unwrap_or(DEFAULT_CHUNK)
}

/// Completes a freshly initialised raw session: requires atomic rename and
/// adopts the server's limits when it advertises them. Returns the write size
/// to use.
pub(super) async fn negotiate(
    raw: &mut RawSftpSession,
    host: &str,
    path: &Path,
    version: &Version,
) -> Result<usize> {
    require_posix_rename(&version.extensions).map_err(|reason| HostError::UploadRefused {
        host: host.to_owned(),
        path: path.display().to_string(),
        reason,
    })?;
    let mut chunk = DEFAULT_CHUNK;
    if version.extensions.get(LIMITS).map(String::as_str) == Some("1") {
        match raw.limits().await {
            Ok(limits) => {
                let limits = Limits::from(limits);
                chunk = chunk_for(&limits);
                raw.set_limits(limits);
            }
            Err(e) => tracing::warn!(
                host = %host,
                "could not read the advertised SFTP limits ({}); writing {DEFAULT_CHUNK}-byte chunks",
                cause(&e)
            ),
        }
    }
    Ok(chunk)
}

/// Parses `id -u` output: exit 0 and exactly one unsigned decimal.
pub(super) fn parse_uid(exitcode: i16, stdout: &str) -> std::result::Result<u32, UploadRefusal> {
    let unknown = |why: String| UploadRefusal::UnknownUser(why);
    if exitcode != 0 {
        return Err(unknown(format!("`id -u` exited with {exitcode}")));
    }
    let text = stdout.trim();
    let unexpected = || {
        unknown(format!(
            "unexpected `id -u` output {}",
            quoted(text, QUOTE_LIMIT)
        ))
    };
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(unexpected());
    }
    text.parse().map_err(|_| unexpected())
}

/// A destination split into plain directory components and a file name.
#[derive(Debug, PartialEq, Eq)]
struct Dest {
    absolute: bool,
    dirs: Vec<String>,
    name: String,
}

impl Dest {
    fn parse(remote: &Path) -> std::result::Result<Self, UploadRefusal> {
        let bad = |why: &str| UploadRefusal::BadPath(format!("{}: {why}", remote.display()));
        let text = remote.to_str().ok_or_else(|| bad("not valid UTF-8"))?;
        if text.ends_with('/') {
            return Err(bad("names a directory"));
        }
        let mut parts = Vec::new();
        for part in text.split('/') {
            match part {
                "" | "." => {}
                ".." => return Err(bad("contains `..`")),
                p if p.contains('\0') => return Err(bad("contains a NUL byte")),
                p => parts.push(p.to_owned()),
            }
        }
        let name = parts.pop().ok_or_else(|| bad("has no file name"))?;
        Ok(Self {
            absolute: text.starts_with('/'),
            dirs: parts,
            name,
        })
    }
}

fn join(dir: &str, name: &str) -> String {
    if dir == "/" {
        format!("/{name}")
    } else {
        format!("{dir}/{name}")
    }
}

fn permission_bits(attrs: &FileAttributes) -> Option<u32> {
    attrs.permissions
}

/// Judges one ancestor (or the staging directory's parent chain entry).
fn check_ancestor(
    dir: &str,
    attrs: &FileAttributes,
    uid: u32,
) -> std::result::Result<(), UploadRefusal> {
    let (Some(perm), Some(owner)) = (permission_bits(attrs), attrs.uid) else {
        return Err(UploadRefusal::MissingAttributes { dir: shown(dir) });
    };
    if perm & S_IFMT != S_IFDIR {
        return Err(UploadRefusal::NotDirectory { dir: shown(dir) });
    }
    if owner != 0 && owner != uid {
        return Err(UploadRefusal::ForeignOwner {
            dir: shown(dir),
            owner,
            uid,
        });
    }
    if perm & OTHERS_WRITE != 0 && perm & STICKY == 0 {
        return Err(UploadRefusal::WritableNotSticky {
            dir: shown(dir),
            mode: perm & 0o7777,
        });
    }
    Ok(())
}

/// How an upload ended badly, before it is attributed to a host and path.
#[derive(Debug)]
enum Fail {
    Refused(UploadRefusal),
    Failed(Stop),
    Indeterminate(String),
}

/// A definite failure before publication. `lost`: the session is gone, so it
/// cannot carry cleanup either.
#[derive(Debug)]
struct Stop {
    reason: String,
    lost: bool,
}

impl Stop {
    fn plain(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            lost: false,
        }
    }
}

impl From<Stop> for Fail {
    fn from(stop: Stop) -> Self {
        Self::Failed(stop)
    }
}

impl Fail {
    fn plain(reason: impl Into<String>) -> Self {
        Stop::plain(reason).into()
    }
}

impl From<UploadRefusal> for Fail {
    fn from(r: UploadRefusal) -> Self {
        Self::Refused(r)
    }
}

/// A reply was lost or never arrived, so the request's effect is unknown and
/// the session cannot be trusted to carry cleanup either.
fn transport_lost(e: &SftpError) -> bool {
    match e {
        SftpError::Status(s) => {
            matches!(
                s.status_code,
                StatusCode::NoConnection | StatusCode::ConnectionLost
            )
        }
        SftpError::Limited(_) => false,
        _ => true,
    }
}

/// `e` as one bounded line: a status carries the text the server sent.
fn cause(e: &SftpError) -> String {
    one_line(&e.to_string(), Some(QUOTE_LIMIT))
}

/// `path` as one line, cleaned by component: an unclosed escape ends with its own.
fn shown(path: &str) -> String {
    let parts: Vec<_> = path.split('/').map(|part| one_line(part, None)).collect();
    parts.join("/")
}

fn stopped(what: &str, e: &SftpError) -> Stop {
    Stop {
        reason: format!("{what}: {}", cause(e)),
        lost: transport_lost(e),
    }
}

fn failed(what: &str, e: &SftpError) -> Fail {
    stopped(what, e).into()
}

fn is_missing(e: &SftpError) -> bool {
    matches!(e, SftpError::Status(s) if s.status_code == StatusCode::NoSuchFile)
}

/// Walks the destination's directories top-down, creating absent ones under the
/// already-verified chain, and returns the verified parent's path.
async fn verified_parent<O: SftpOps>(
    ops: &O,
    dest: &Dest,
    uid: u32,
) -> std::result::Result<String, Fail> {
    let mut dir = if dest.absolute {
        "/".to_owned()
    } else {
        let start = ops
            .realpath(".")
            .await
            .map_err(|e| failed("resolve the SFTP start directory", &e))?;
        if start.len() > MAX_START_DIR {
            return Err(Fail::plain(format!(
                "the SFTP start directory is longer than {MAX_START_DIR} bytes"
            )));
        }
        start
    };
    let mut chain = vec![dir.clone()];
    for part in &dest.dirs {
        dir = join(&dir, part);
        chain.push(dir.clone());
    }
    // Inspecting is read-only, so every entry is requested at once; the
    // verdicts are still taken top-down. Below the first missing entry the
    // prefetched answers are stale and are replaced by live lstats after the
    // mkdir. A deeper lstat resolves through any link above it, so a link to a
    // hung mount can delay a refusal until the request times out.
    let mut answers = Vec::with_capacity(chain.len());
    for window in chain.chunks(LSTAT_WINDOW) {
        let inflight: Vec<_> = window.iter().map(|dir| ops.lstat(dir)).collect();
        answers.extend(future::join_all(inflight).await);
    }
    let mut prefetched = Some(answers.into_iter());
    for (i, current) in chain.iter().enumerate() {
        let first = match prefetched.as_mut().and_then(Iterator::next) {
            Some(answer) => answer,
            None => ops.lstat(current).await,
        };
        let attrs = match first {
            Ok(attrs) => attrs,
            Err(e) if is_missing(&e) && i > 0 => {
                prefetched = None;
                let made = ops.mkdir(current, NEW_DIR_MODE).await;
                // A racing creator is fine: whatever now exists must pass the check.
                match ops.lstat(current).await {
                    Ok(attrs) => attrs,
                    Err(e) => {
                        return Err(match made {
                            Err(mkdir_err) => {
                                failed(&format!("create {}", shown(current)), &mkdir_err)
                            }
                            Ok(()) => failed(&format!("inspect {}", shown(current)), &e),
                        });
                    }
                }
            }
            Err(e) => return Err(failed(&format!("inspect {}", shown(current)), &e)),
        };
        check_ancestor(current, &attrs, uid)?;
    }
    chain
        .pop()
        .ok_or_else(|| Fail::plain("empty destination chain".to_owned()))
}

struct Staged {
    dir: String,
    payload: String,
}

/// Creates a private staging directory that this call alone made.
async fn create_stage<O: SftpOps>(
    ops: &O,
    parent: &str,
    uid: u32,
) -> std::result::Result<Staged, Fail> {
    let mut last = None;
    for _ in 0..STAGE_ATTEMPTS {
        let dir = join(parent, &ops.stage_name());
        match ops.mkdir(&dir, 0o700).await {
            Ok(()) => {}
            Err(SftpError::Status(s)) if s.status_code == StatusCode::Failure => {
                last = Some(format!("{} already exists", shown(&dir)));
                continue;
            }
            Err(e) => {
                let what = format!("create staging directory {}", shown(&dir));
                return Err(failed(&what, &e));
            }
        }
        let staged = Staged {
            payload: join(&dir, PAYLOAD),
            dir,
        };
        return match verify_stage(ops, &staged.dir, uid).await {
            Ok(()) => Ok(staged),
            Err(fail) => {
                // Only a directory this call created is safe to remove.
                let _ = ops.rmdir(&staged.dir).await;
                Err(fail)
            }
        };
    }
    Err(Fail::plain(format!(
        "could not create a fresh staging directory: {}",
        last.unwrap_or_default()
    )))
}

async fn verify_stage<O: SftpOps>(ops: &O, dir: &str, uid: u32) -> std::result::Result<(), Fail> {
    let attrs = ops
        .lstat(dir)
        .await
        .map_err(|e| failed(&format!("inspect staging directory {}", shown(dir)), &e))?;
    let (Some(perm), Some(owner)) = (permission_bits(&attrs), attrs.uid) else {
        return Err(UploadRefusal::MissingAttributes { dir: shown(dir) }.into());
    };
    if perm & S_IFMT != S_IFDIR || owner != uid || perm & 0o777 != 0o700 {
        return Err(Fail::plain(format!(
            "staging directory {} is not private to the upload user",
            shown(dir)
        )));
    }
    Ok(())
}

/// Writes and seals the payload, returning on success with its handle closed.
async fn write_payload<O: SftpOps>(
    ops: &O,
    staged: &Staged,
    data: &[u8],
    uid: u32,
    open_handle: &mut Option<SftpHandle>,
) -> std::result::Result<(), Stop> {
    let handle = ops
        .create_exclusive(&staged.payload, 0o600)
        .await
        .map_err(|e| stopped("create the staged payload", &e))?;
    let handle = open_handle.insert(handle).clone();

    let chunk = ops.write_chunk().max(1);
    let mut writes = Vec::new();
    let mut offset: u64 = 0;
    for piece in data.chunks(chunk) {
        writes.push((offset, piece));
        offset = offset
            .checked_add(piece.len() as u64)
            .ok_or_else(|| Stop::plain("payload offset overflow".to_owned()))?;
    }
    for batch in writes.chunks(WRITE_WINDOW) {
        let mut inflight = Vec::with_capacity(batch.len());
        for &(at, piece) in batch {
            let handle = &handle;
            inflight.push(async move { ops.write(handle, at, piece).await.map_err(|e| (at, e)) });
        }
        future::try_join_all(inflight)
            .await
            .map_err(|(at, e)| stopped(&format!("write at offset {at}"), &e))?;
    }

    ops.fchmod(&handle, PUBLISHED_MODE)
        .await
        .map_err(|e| stopped("set mode 0770 on the staged payload", &e))?;
    let attrs = ops
        .fstat(&handle)
        .await
        .map_err(|e| stopped("inspect the staged payload", &e))?;
    let sealed = attrs
        .permissions
        .is_some_and(|p| p & S_IFMT == S_IFREG && p & 0o7777 == PUBLISHED_MODE)
        && attrs.uid == Some(uid)
        && attrs.size == Some(offset);
    if !sealed {
        return Err(Stop::plain(
            "the staged payload does not have the expected owner, mode and size".to_owned(),
        ));
    }
    ops.close(&handle)
        .await
        .map_err(|e| stopped("close the staged payload", &e))?;
    *open_handle = None;
    Ok(())
}

/// Best-effort removal of this call's own staging, naming what was left.
async fn clean_up<O: SftpOps>(
    ops: &O,
    staged: &Staged,
    handle: Option<&SftpHandle>,
) -> Option<String> {
    let mut left = Vec::new();
    if let Some(h) = handle
        && let Err(e) = ops.close(h).await
    {
        left.push(format!("close handle: {}", cause(&e)));
    }
    match ops.remove(&staged.payload).await {
        Ok(()) => {}
        Err(e) if is_missing(&e) => {}
        Err(e) => left.push(format!("remove {}: {}", shown(&staged.payload), cause(&e))),
    }
    if let Err(e) = ops.rmdir(&staged.dir).await {
        left.push(format!("remove {}: {}", shown(&staged.dir), cause(&e)));
    }
    (!left.is_empty()).then(|| format!("staging left behind ({})", left.join("; ")))
}

fn attribute(host: &str, path: &Path, fail: Fail) -> HostError {
    let (host, path) = (host.to_owned(), path.display().to_string());
    match fail {
        Fail::Refused(reason) => HostError::UploadRefused { host, path, reason },
        Fail::Failed(Stop { reason, .. }) => HostError::UploadFailed { host, path, reason },
        Fail::Indeterminate(reason) => HostError::UploadIndeterminate { host, path, reason },
    }
}

/// Uploads `data` so that `remote` is replaced atomically or left untouched.
///
/// `uid` is the upload login's numeric user id.
pub(super) async fn publish<O: SftpOps>(
    ops: &O,
    host: &str,
    uid: u32,
    data: &[u8],
    remote: &Path,
) -> Result<()> {
    run(ops, uid, data, remote)
        .await
        .map_err(|fail| attribute(host, remote, fail))
}

async fn run<O: SftpOps>(
    ops: &O,
    uid: u32,
    data: &[u8],
    remote: &Path,
) -> std::result::Result<(), Fail> {
    let dest = Dest::parse(remote)?;
    let parent = verified_parent(ops, &dest, uid).await?;
    let target = join(&parent, &dest.name);
    let staged = create_stage(ops, &parent, uid).await?;

    let mut open_handle = None;
    if let Err(stop) = write_payload(ops, &staged, data, uid, &mut open_handle).await {
        return Err(abandon(ops, &staged, open_handle.as_ref(), stop).await);
    }

    match ops.posix_rename(&staged.payload, &target).await {
        Ok(()) => {
            if let Err(e) = ops.rmdir(&staged.dir).await {
                tracing::warn!(
                    dir = %shown(&staged.dir),
                    "uploaded, but the empty staging directory remains: {}",
                    cause(&e)
                );
            }
            Ok(())
        }
        Err(e) if transport_lost(&e) => Err(Fail::Indeterminate(format!(
            "publishing rename got no verdict ({}); staging {} may remain",
            cause(&e),
            shown(&staged.dir)
        ))),
        Err(e) => Err(abandon(ops, &staged, None, stopped("publish the upload", &e)).await),
    }
}

/// Cleans up after a pre-publication failure, keeping the original cause.
async fn abandon<O: SftpOps>(
    ops: &O,
    staged: &Staged,
    handle: Option<&SftpHandle>,
    stop: Stop,
) -> Fail {
    let Stop { reason, lost } = stop;
    let note = if lost {
        Some(format!(
            "staging {} left behind (session lost)",
            shown(&staged.dir)
        ))
    } else {
        clean_up(ops, staged, handle).await
    };
    Fail::Failed(Stop {
        reason: match note {
            Some(note) => format!("{reason}; {note}"),
            None => reason,
        },
        lost,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, VecDeque};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use russh_sftp::protocol::Status;

    use super::*;

    const UID: u32 = 1000;
    const DIR: u32 = S_IFDIR;
    const REG: u32 = S_IFREG;
    const LNK: u32 = 0o120_000;

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum Node {
        Dir { mode: u32, uid: u32 },
        File { mode: u32, uid: u32, data: Vec<u8> },
        Link,
        NoAttrs,
    }

    fn status(code: StatusCode) -> SftpError {
        SftpError::Status(Status {
            id: 0,
            status_code: code,
            error_message: code.to_string(),
            language_tag: String::new(),
        })
    }

    struct Inject {
        op: &'static str,
        path_has: &'static str,
        err: SftpError,
    }

    /// An independent, scripted model of a server: it records every request and
    /// applies it to a small in-memory tree, without using the code under test.
    struct Fake {
        nodes: Mutex<BTreeMap<String, Node>>,
        handles: Mutex<BTreeMap<Vec<u8>, String>>,
        log: Mutex<Vec<String>>,
        inject: Mutex<Vec<Inject>>,
        names: Mutex<VecDeque<String>>,
        chunk: usize,
        reported_size_delta: u64,
        mkdir_ignores_mode: bool,
        bare_stage_attrs: bool,
        start: String,
        lstats_in_flight: AtomicUsize,
        peak_lstats_in_flight: AtomicUsize,
    }

    impl Fake {
        fn new() -> Self {
            let mut nodes = BTreeMap::new();
            for dir in ["/", "/srv", "/home", "/home/u"] {
                nodes.insert(
                    dir.to_owned(),
                    Node::Dir {
                        mode: 0o755,
                        uid: 0,
                    },
                );
            }
            nodes.insert(
                "/srv".to_owned(),
                Node::Dir {
                    mode: 0o755,
                    uid: UID,
                },
            );
            Self {
                nodes: Mutex::new(nodes),
                handles: Mutex::default(),
                log: Mutex::default(),
                inject: Mutex::default(),
                names: Mutex::new((1..=9).map(|i| format!("{STAGE_PREFIX}n{i}")).collect()),
                chunk: 4,
                reported_size_delta: 0,
                mkdir_ignores_mode: false,
                bare_stage_attrs: false,
                start: "/home/u".to_owned(),
                lstats_in_flight: AtomicUsize::new(0),
                peak_lstats_in_flight: AtomicUsize::new(0),
            }
        }

        fn put(&self, path: &str, node: Node) {
            self.nodes.lock().unwrap().insert(path.to_owned(), node);
        }

        fn fail(&self, op: &'static str, path_has: &'static str, err: SftpError) {
            self.inject
                .lock()
                .unwrap()
                .push(Inject { op, path_has, err });
        }

        fn node(&self, path: &str) -> Option<Node> {
            self.nodes.lock().unwrap().get(path).cloned()
        }

        fn ops(&self) -> Vec<String> {
            self.log.lock().unwrap().clone()
        }

        fn count(&self, op: &str) -> usize {
            self.ops()
                .iter()
                .filter(|l| l.starts_with(&format!("{op} ")))
                .count()
        }

        fn pos(&self, op: &str) -> usize {
            self.ops()
                .iter()
                .position(|l| l.starts_with(&format!("{op} ")))
                .unwrap_or_else(|| panic!("no {op} in {:?}", self.ops()))
        }

        fn record(&self, op: &str, path: &str) -> std::result::Result<(), SftpError> {
            self.log.lock().unwrap().push(format!("{op} {path}"));
            let mut inject = self.inject.lock().unwrap();
            match inject
                .iter()
                .position(|i| i.op == op && path.contains(i.path_has))
            {
                Some(i) => Err(inject.remove(i).err),
                None => Ok(()),
            }
        }

        fn children(&self, dir: &str) -> Vec<String> {
            let prefix = if dir == "/" {
                "/".to_owned()
            } else {
                format!("{dir}/")
            };
            self.nodes
                .lock()
                .unwrap()
                .keys()
                .filter(|k| k.starts_with(&prefix) && k.as_str() != dir)
                .cloned()
                .collect()
        }

        fn attrs(node: &Node) -> FileAttributes {
            let (type_bits, mode, uid, size) = match node {
                Node::Dir { mode, uid } => (DIR, *mode, *uid, 0),
                Node::File { mode, uid, data } => (REG, *mode, *uid, data.len() as u64),
                Node::Link => (LNK, 0o777, UID, 0),
                Node::NoAttrs => return FileAttributes::empty(),
            };
            FileAttributes {
                permissions: Some(type_bits | mode),
                uid: Some(uid),
                size: Some(size),
                ..FileAttributes::empty()
            }
        }

        fn path_of(&self, handle: &SftpHandle) -> String {
            self.handles
                .lock()
                .unwrap()
                .get(handle.as_bytes())
                .cloned()
                .expect("known handle")
        }
    }

    impl SftpOps for Fake {
        async fn realpath(&self, path: &str) -> std::result::Result<String, SftpError> {
            self.record("realpath", path)?;
            Ok(self.start.clone())
        }

        async fn lstat(&self, path: &str) -> std::result::Result<FileAttributes, SftpError> {
            let now = self.lstats_in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak_lstats_in_flight.fetch_max(now, Ordering::SeqCst);
            tokio::task::yield_now().await;
            self.lstats_in_flight.fetch_sub(1, Ordering::SeqCst);
            self.record("lstat", path)?;
            if self.bare_stage_attrs && path.contains(STAGE_PREFIX) {
                return Ok(FileAttributes::empty());
            }
            self.node(path)
                .map(|n| Self::attrs(&n))
                .ok_or_else(|| status(StatusCode::NoSuchFile))
        }

        async fn mkdir(&self, path: &str, mode: u32) -> std::result::Result<(), SftpError> {
            self.record("mkdir", path)?;
            let parent = path
                .rsplit_once('/')
                .map_or("/", |(p, _)| if p.is_empty() { "/" } else { p });
            if self.node(parent).is_none() {
                return Err(status(StatusCode::NoSuchFile));
            }
            if self.node(path).is_some() {
                return Err(status(StatusCode::Failure));
            }
            let mode = if self.mkdir_ignores_mode {
                0o777
            } else {
                mode & !0o022
            };
            self.put(path, Node::Dir { mode, uid: UID });
            Ok(())
        }

        async fn create_exclusive(
            &self,
            path: &str,
            mode: u32,
        ) -> std::result::Result<SftpHandle, SftpError> {
            self.record("open", path)?;
            if self.node(path).is_some() {
                return Err(status(StatusCode::Failure));
            }
            self.put(
                path,
                Node::File {
                    mode: mode & !0o022,
                    uid: UID,
                    data: Vec::new(),
                },
            );
            let handle = format!("h{}", self.handles.lock().unwrap().len() + 1);
            self.handles
                .lock()
                .unwrap()
                .insert(handle.clone().into_bytes(), path.to_owned());
            Ok(handle.into())
        }

        async fn write(
            &self,
            handle: &SftpHandle,
            offset: u64,
            data: &[u8],
        ) -> std::result::Result<(), SftpError> {
            let path = self.path_of(handle);
            self.record("write", &format!("{path}@{offset}+{}", data.len()))?;
            let mut nodes = self.nodes.lock().unwrap();
            let Some(Node::File { data: stored, .. }) = nodes.get_mut(&path) else {
                return Err(status(StatusCode::Failure));
            };
            let end = usize::try_from(offset).unwrap() + data.len();
            if stored.len() < end {
                stored.resize(end, 0);
            }
            stored[usize::try_from(offset).unwrap()..end].copy_from_slice(data);
            Ok(())
        }

        async fn fchmod(
            &self,
            handle: &SftpHandle,
            mode: u32,
        ) -> std::result::Result<(), SftpError> {
            let path = self.path_of(handle);
            self.record("fchmod", &path)?;
            if let Some(Node::File { mode: m, .. }) = self.nodes.lock().unwrap().get_mut(&path) {
                *m = mode;
            }
            Ok(())
        }

        async fn fstat(
            &self,
            handle: &SftpHandle,
        ) -> std::result::Result<FileAttributes, SftpError> {
            let path = self.path_of(handle);
            self.record("fstat", &path)?;
            let mut attrs = Self::attrs(&self.node(&path).expect("open file"));
            attrs.size = attrs.size.map(|s| s - self.reported_size_delta);
            Ok(attrs)
        }

        async fn close(&self, handle: &SftpHandle) -> std::result::Result<(), SftpError> {
            let path = self.path_of(handle);
            self.record("close", &path)
        }

        async fn remove(&self, path: &str) -> std::result::Result<(), SftpError> {
            self.record("remove", path)?;
            match self.nodes.lock().unwrap().remove(path) {
                Some(_) => Ok(()),
                None => Err(status(StatusCode::NoSuchFile)),
            }
        }

        async fn rmdir(&self, path: &str) -> std::result::Result<(), SftpError> {
            self.record("rmdir", path)?;
            if !self.children(path).is_empty() {
                return Err(status(StatusCode::Failure));
            }
            self.nodes.lock().unwrap().remove(path);
            Ok(())
        }

        async fn posix_rename(&self, from: &str, to: &str) -> std::result::Result<(), SftpError> {
            self.record("posix_rename", &format!("{from} -> {to}"))?;
            if matches!(self.node(to), Some(Node::Dir { .. })) {
                return Err(status(StatusCode::Failure));
            }
            let moved = self
                .nodes
                .lock()
                .unwrap()
                .remove(from)
                .ok_or_else(|| status(StatusCode::NoSuchFile))?;
            self.put(to, moved);
            Ok(())
        }

        fn stage_name(&self) -> String {
            self.names
                .lock()
                .unwrap()
                .pop_front()
                .expect("scripted stage names")
        }

        fn write_chunk(&self) -> usize {
            self.chunk
        }
    }

    fn old_file() -> Node {
        Node::File {
            mode: 0o644,
            uid: UID,
            data: b"OLD".to_vec(),
        }
    }

    async fn upload(fake: &Fake, data: &[u8], path: &str) -> Result<()> {
        publish(fake, "h1", UID, data, Path::new(path)).await
    }

    fn file_data(fake: &Fake, path: &str) -> Vec<u8> {
        match fake.node(path) {
            Some(Node::File { data, .. }) => data,
            other => panic!("{path} is {other:?}"),
        }
    }

    fn assert_no_stage_left(fake: &Fake, parent: &str) {
        let stray: Vec<_> = fake
            .children(parent)
            .into_iter()
            .filter(|c| c.contains(STAGE_PREFIX))
            .collect();
        assert!(stray.is_empty(), "staging left behind: {stray:?}");
    }

    #[tokio::test]
    async fn publishes_after_mode_and_close_and_leaves_no_stage() {
        let fake = Fake::new();
        fake.put("/srv/upload.bin", old_file());

        upload(&fake, b"0123456789", "/srv/upload.bin")
            .await
            .expect("upload");

        assert_eq!(file_data(&fake, "/srv/upload.bin"), b"0123456789");
        let Some(Node::File { mode, .. }) = fake.node("/srv/upload.bin") else {
            panic!("not a file");
        };
        assert_eq!(mode, 0o770);
        assert!(
            fake.pos("fchmod") < fake.pos("posix_rename"),
            "{:?}",
            fake.ops()
        );
        assert!(
            fake.pos("close") < fake.pos("posix_rename"),
            "{:?}",
            fake.ops()
        );
        assert!(fake.pos("write") < fake.pos("fchmod"));
        assert_eq!(fake.count("posix_rename"), 1);
        assert_no_stage_left(&fake, "/srv");
    }

    #[tokio::test]
    async fn never_opens_or_removes_the_final_path() {
        let fake = Fake::new();
        fake.put("/srv/upload.bin", old_file());

        upload(&fake, b"NEW", "/srv/upload.bin")
            .await
            .expect("upload");

        for line in fake.ops() {
            assert!(
                !(line.starts_with("open ") || line.starts_with("remove "))
                    || line.contains(STAGE_PREFIX),
                "touched the destination directly: {line}"
            );
        }
    }

    #[tokio::test]
    async fn chunks_cover_every_byte_and_empty_payload_writes_nothing() {
        let fake = Fake::new();
        upload(&fake, b"abcdefghij", "/srv/a")
            .await
            .expect("upload");
        let writes: Vec<_> = fake
            .ops()
            .into_iter()
            .filter(|l| l.starts_with("write "))
            .collect();
        assert_eq!(writes.len(), 3, "{writes:?}");
        assert!(
            writes[2].ends_with("@8+2"),
            "final partial chunk: {writes:?}"
        );
        assert_eq!(file_data(&fake, "/srv/a"), b"abcdefghij");

        let fake = Fake::new();
        upload(&fake, b"", "/srv/e").await.expect("upload");
        assert_eq!(fake.count("write"), 0);
        assert_eq!(file_data(&fake, "/srv/e"), b"");
    }

    #[tokio::test]
    async fn write_failure_keeps_old_destination_and_cleans_stage() {
        let fake = Fake::new();
        fake.put("/srv/upload.bin", old_file());
        fake.fail("write", "@4+", status(StatusCode::Failure));

        let err = upload(&fake, b"0123456789", "/srv/upload.bin")
            .await
            .unwrap_err();

        assert!(
            matches!(&err, HostError::UploadFailed { host, reason, .. }
            if host == "h1" && reason.contains("write at offset")),
            "{err:?}"
        );
        assert_eq!(fake.count("posix_rename"), 0);
        assert_eq!(file_data(&fake, "/srv/upload.bin"), b"OLD");
        assert_no_stage_left(&fake, "/srv");
    }

    #[tokio::test]
    async fn chmod_failure_is_fatal_and_precedes_any_publication() {
        let fake = Fake::new();
        fake.put("/srv/upload.bin", old_file());
        fake.fail("fchmod", "", status(StatusCode::PermissionDenied));

        let err = upload(&fake, b"NEW", "/srv/upload.bin").await.unwrap_err();

        assert!(matches!(err, HostError::UploadFailed { .. }), "{err:?}");
        assert_eq!(fake.count("posix_rename"), 0);
        assert_eq!(file_data(&fake, "/srv/upload.bin"), b"OLD");
        assert_no_stage_left(&fake, "/srv");
    }

    #[tokio::test]
    async fn close_failure_is_fatal_and_precedes_any_publication() {
        let fake = Fake::new();
        fake.put("/srv/upload.bin", old_file());
        fake.fail("close", "", status(StatusCode::Failure));

        let err = upload(&fake, b"NEW", "/srv/upload.bin").await.unwrap_err();

        assert!(matches!(err, HostError::UploadFailed { .. }), "{err:?}");
        assert_eq!(fake.count("posix_rename"), 0);
        assert_eq!(file_data(&fake, "/srv/upload.bin"), b"OLD");
    }

    #[tokio::test]
    async fn short_or_mismatched_payload_is_not_published() {
        let mut fake = Fake::new();
        fake.reported_size_delta = 1;
        fake.put("/srv/upload.bin", old_file());

        let err = upload(&fake, b"NEW", "/srv/upload.bin").await.unwrap_err();

        assert!(matches!(err, HostError::UploadFailed { .. }), "{err:?}");
        assert_eq!(fake.count("posix_rename"), 0);
        assert_eq!(file_data(&fake, "/srv/upload.bin"), b"OLD");
    }

    #[tokio::test]
    async fn unsupported_rename_fails_without_any_fallback() {
        let fake = Fake::new();
        fake.put("/srv/upload.bin", old_file());
        fake.fail("posix_rename", "", status(StatusCode::OpUnsupported));

        let err = upload(&fake, b"NEW", "/srv/upload.bin").await.unwrap_err();

        assert!(matches!(err, HostError::UploadFailed { .. }), "{err:?}");
        assert_eq!(fake.count("posix_rename"), 1);
        assert_eq!(file_data(&fake, "/srv/upload.bin"), b"OLD");
        assert!(
            fake.ops()
                .iter()
                .all(|l| !l.contains("/srv/upload.bin") || l.starts_with("posix_rename")),
            "fallback touched the destination: {:?}",
            fake.ops()
        );
        assert_no_stage_left(&fake, "/srv");
    }

    #[tokio::test]
    async fn rename_without_verdict_is_indeterminate_and_never_repeated() {
        let fake = Fake::new();
        fake.put("/srv/upload.bin", old_file());
        fake.fail("posix_rename", "", SftpError::Timeout);

        let err = upload(&fake, b"NEW", "/srv/upload.bin").await.unwrap_err();

        assert!(
            matches!(&err, HostError::UploadIndeterminate { path, .. }
            if path == "/srv/upload.bin"),
            "{err:?}"
        );
        assert_eq!(fake.count("posix_rename"), 1);
        let after = &fake.ops()[fake.pos("posix_rename") + 1..];
        assert!(
            after.is_empty(),
            "no cleanup guesses after an unknown outcome: {after:?}"
        );
    }

    #[tokio::test]
    async fn lost_session_before_publication_attempts_no_cleanup() {
        let fake = Fake::new();
        fake.fail("write", "", SftpError::Timeout);

        let err = upload(&fake, b"0123456789", "/srv/a").await.unwrap_err();

        assert!(
            matches!(&err, HostError::UploadFailed { reason, .. }
            if reason.contains("left behind")),
            "{err:?}"
        );
        assert_eq!(fake.count("remove"), 0);
        assert_eq!(fake.count("rmdir"), 0);
    }

    #[tokio::test]
    async fn failed_cleanup_is_named_next_to_the_original_cause() {
        let fake = Fake::new();
        fake.fail("write", "", status(StatusCode::Failure));
        fake.fail("remove", "", status(StatusCode::PermissionDenied));

        let err = upload(&fake, b"0123456789", "/srv/a").await.unwrap_err();

        let HostError::UploadFailed { reason, .. } = &err else {
            panic!("{err:?}");
        };
        assert!(reason.contains("write at offset"), "{reason}");
        assert!(reason.contains("staging left behind"), "{reason}");
    }

    /// A line break, CSI, OSC, C1 CSI and a bidi override: `a bcdef` when shown.
    const HOSTILE: &str = "a\nb\u{1b}[2Jc\u{1b}]52;c;AAAA\u{7}d\u{9b}31me\u{202e}f";

    /// Server texts sent with `code`, each with the cause a message shows.
    fn status_texts(code: StatusCode) -> Vec<(String, String)> {
        let room = 80 - format!("{code}: a bcdef").len();
        let shown = format!("{code}: a bcdef{}", "x".repeat(room));
        vec![
            (format!("{HOSTILE}{}", "x".repeat(room)), shown.clone()),
            (
                format!("{HOSTILE}{}", "x".repeat(room + 1)),
                format!("{shown}…[truncated]"),
            ),
            (
                "No space left on device".to_owned(),
                format!("{code}: No space left on device"),
            ),
        ]
    }

    fn status_with(code: StatusCode, text: &str) -> SftpError {
        SftpError::Status(Status {
            id: 0,
            status_code: code,
            error_message: text.to_owned(),
            language_tag: String::new(),
        })
    }

    #[tokio::test]
    async fn a_failed_upload_shows_a_status_text_as_one_bounded_line() {
        for (text, cause) in status_texts(StatusCode::Failure) {
            let fake = Fake::new();
            fake.fail("write", "", status_with(StatusCode::Failure, &text));

            let err = upload(&fake, b"NEW", "/srv/a").await.unwrap_err();

            assert_eq!(
                err.to_string(),
                format!("upload to /srv/a failed on h1: write at offset 0: {cause}")
            );
        }
    }

    #[tokio::test]
    async fn the_staging_note_is_whole_after_a_status_text() {
        for (text, cause) in status_texts(StatusCode::Failure) {
            let fake = Fake::new();
            for op in ["write", "close", "remove", "rmdir"] {
                fake.fail(op, "", status_with(StatusCode::Failure, &text));
            }

            let err = upload(&fake, b"NEW", "/srv/a").await.unwrap_err();

            assert_eq!(
                err.to_string(),
                format!(
                    "upload to /srv/a failed on h1: write at offset 0: {cause}; \
                     staging left behind (close handle: {cause}; \
                     remove /srv/.mtui-upload-n1/payload: {cause}; \
                     remove /srv/.mtui-upload-n1: {cause})"
                )
            );
        }
    }

    #[tokio::test]
    async fn a_lost_session_shows_its_status_text_bounded_and_the_stage_whole() {
        for (text, cause) in status_texts(StatusCode::ConnectionLost) {
            let lost = || status_with(StatusCode::ConnectionLost, &text);

            let fake = Fake::new();
            fake.fail("write", "", lost());
            let err = upload(&fake, b"NEW", "/srv/a").await.unwrap_err();
            assert_eq!(
                err.to_string(),
                format!(
                    "upload to /srv/a failed on h1: write at offset 0: {cause}; \
                     staging /srv/.mtui-upload-n1 left behind (session lost)"
                )
            );

            let fake = Fake::new();
            fake.fail("posix_rename", "", lost());
            let err = upload(&fake, b"NEW", "/srv/a").await.unwrap_err();
            assert_eq!(
                err.to_string(),
                format!(
                    "upload to /srv/a on h1 may or may not have been published: \
                     publishing rename got no verdict ({cause}); \
                     staging /srv/.mtui-upload-n1 may remain"
                )
            );
        }
    }

    /// The start directory the server names ends in an OSC it never closes.
    fn fake_with_hostile_start() -> Fake {
        let mut fake = Fake::new();
        fake.start = format!("/home/{HOSTILE}\u{1b}]0;");
        let dir = Node::Dir {
            mode: 0o755,
            uid: UID,
        };
        fake.put(&fake.start, dir);
        fake
    }

    #[tokio::test]
    async fn a_hostile_start_directory_never_hides_the_name_after_it() {
        let why = "Permission denied: Permission denied";
        let stage = "/home/a bcdef/.mtui-upload-n1";
        for (op, at, dest, reason) in [
            (
                "lstat",
                HOSTILE,
                "f",
                format!("inspect /home/a bcdef: {why}"),
            ),
            (
                "mkdir",
                "/d",
                "d/f",
                format!("create /home/a bcdef/d: {why}"),
            ),
            (
                "mkdir",
                STAGE_PREFIX,
                "f",
                format!("create staging directory {stage}: {why}"),
            ),
            (
                "lstat",
                STAGE_PREFIX,
                "f",
                format!("inspect staging directory {stage}: {why}"),
            ),
        ] {
            let fake = fake_with_hostile_start();
            fake.fail(op, at, status(StatusCode::PermissionDenied));
            let err = upload(&fake, b"NEW", dest).await.unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("upload to {dest} failed on h1: {reason}")
            );
        }

        // The directory was made, and then could not be inspected.
        let fake = fake_with_hostile_start();
        fake.fail("lstat", "/d", status(StatusCode::NoSuchFile));
        fake.fail("lstat", "/d", status(StatusCode::PermissionDenied));
        let err = upload(&fake, b"NEW", "d/f").await.unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("upload to d/f failed on h1: inspect /home/a bcdef/d: {why}")
        );

        let mut fake = fake_with_hostile_start();
        fake.mkdir_ignores_mode = true;
        let err = upload(&fake, b"NEW", "f").await.unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "upload to f failed on h1: \
                 staging directory {stage} is not private to the upload user"
            )
        );

        let fake = fake_with_hostile_start();
        for _ in 0..STAGE_ATTEMPTS {
            fake.fail("mkdir", STAGE_PREFIX, status(StatusCode::Failure));
        }
        let err = upload(&fake, b"NEW", "f").await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "upload to f failed on h1: could not create a fresh staging directory: \
             /home/a bcdef/.mtui-upload-n3 already exists"
        );

        let fake = fake_with_hostile_start();
        for op in ["write", "remove", "rmdir"] {
            fake.fail(op, "", status(StatusCode::PermissionDenied));
        }
        let err = upload(&fake, b"NEW", "f").await.unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "upload to f failed on h1: write at offset 0: {why}; \
                 staging left behind (remove {stage}/payload: {why}; remove {stage}: {why})"
            )
        );

        let fake = fake_with_hostile_start();
        fake.fail("write", "", SftpError::Timeout);
        let err = upload(&fake, b"NEW", "f").await.unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "upload to f failed on h1: write at offset 0: Timeout; \
                 staging {stage} left behind (session lost)"
            )
        );

        let fake = fake_with_hostile_start();
        fake.fail("posix_rename", "", SftpError::Timeout);
        let err = upload(&fake, b"NEW", "f").await.unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "upload to f on h1 may or may not have been published: \
                 publishing rename got no verdict (Timeout); staging {stage} may remain"
            )
        );
    }

    #[tokio::test]
    async fn the_leftover_stage_warning_bounds_the_error_and_shows_the_directory_whole() {
        // The longest start directory, ending in an OSC it never closes.
        let hostile = |fill: &str| format!("/home/{HOSTILE}\u{2028}{fill}\u{1b}]0;");
        let fill = "d".repeat(MAX_START_DIR - hostile("").len());
        let mut texts = status_texts(StatusCode::Failure);
        texts.push(("a\u{2028}b".to_owned(), "Failure: a b".to_owned()));
        for (start, shown) in [
            ("/home/u".to_owned(), "/home/u".to_owned()),
            (hostile(&fill), format!("/home/a bcdef {fill}")),
        ] {
            for (text, cause) in &texts {
                let mut fake = Fake::new();
                fake.start = start.clone();
                let dir = Node::Dir {
                    mode: 0o755,
                    uid: UID,
                };
                fake.put(&start, dir);
                fake.fail("rmdir", "", status_with(StatusCode::Failure, text));

                let events = crate::target::test_support::capture_events(async {
                    upload(&fake, b"NEW", "f").await.expect("upload");
                })
                .await;

                assert_eq!(
                    events,
                    format!(
                        " message=uploaded, but the empty staging directory remains: {cause} \
                         dir={shown}/.mtui-upload-n1"
                    )
                );
            }
        }
    }

    #[tokio::test]
    async fn a_refusal_shows_its_directory_cleaned_by_component_and_uncut() {
        let hostile = fake_with_hostile_start().start;
        let clean = "/home/a bcdef";
        let longest = format!("/{}", "x".repeat(MAX_START_DIR - 1));
        let dir = |mode, uid| Node::Dir { mode, uid };
        let bare = "has no ownership or mode attributes";
        for (start, dest, at, shown) in [
            (&*hostile, "f", &*hostile, clean),
            (
                &hostile,
                "d/f",
                &format!("{hostile}/d"),
                &format!("{clean}/d"),
            ),
            (&longest, "f", &longest, &longest),
            ("/home/u", "/srv/é b/f", "/srv/é b", "/srv/é b"),
        ] {
            for (node, why) in [
                (Node::NoAttrs, bare),
                (Node::Link, "is not a plain directory"),
                (
                    dir(0o755, 4242),
                    "is owned by uid 4242, not root or the upload user (uid 1000)",
                ),
                (
                    dir(0o777, UID),
                    "is group- or world-writable without the sticky bit (mode 0777)",
                ),
            ] {
                let mut fake = Fake::new();
                fake.start = start.to_owned();
                fake.put(start, dir(0o755, UID));
                fake.put(at, node);
                let err = upload(&fake, b"NEW", dest).await.unwrap_err();
                assert_eq!(
                    err.to_string(),
                    format!("upload to {dest} refused on h1: {shown} {why}")
                );
            }
        }

        for (start, shown) in [(&*hostile, clean), (&longest, &longest)] {
            let mut fake = Fake::new();
            fake.start = start.to_owned();
            fake.put(start, dir(0o755, UID));
            fake.bare_stage_attrs = true;
            let err = upload(&fake, b"NEW", "f").await.unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("upload to f refused on h1: {shown}/.mtui-upload-n1 {bare}")
            );
            assert_no_stage_left(&fake, start);
        }
    }

    #[tokio::test]
    async fn every_request_uses_a_hostile_start_directory_as_the_server_gave_it() {
        let fake = fake_with_hostile_start();
        let target = format!("{}/d/f", fake.start);
        upload(&fake, b"NEW", "d/f").await.expect("upload");
        assert_eq!(file_data(&fake, &target), b"NEW");
        assert_no_stage_left(&fake, "/");

        fake.fail("write", "", status(StatusCode::PermissionDenied));
        upload(&fake, b"TWO", "d/f").await.unwrap_err();
        assert_eq!(file_data(&fake, &target), b"NEW");
        assert_no_stage_left(&fake, "/");

        let ops = fake.ops();
        assert!(!ops.iter().any(|l| l.contains("/home/a bcdef")), "{ops:?}");
    }

    #[tokio::test]
    async fn a_start_directory_is_refused_over_4096_bytes_and_shown_uncut_up_to_there() {
        let mut fake = Fake::new();
        fake.start = format!("/{}", "é".repeat(2048));
        let err = upload(&fake, b"NEW", "f").await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "upload to f failed on h1: the SFTP start directory is longer than 4096 bytes"
        );
        assert_eq!(fake.ops(), ["realpath ."]);

        fake.start = format!("/x{}", "é".repeat(2047));
        let dir = Node::Dir {
            mode: 0o755,
            uid: UID,
        };
        fake.put(&fake.start, dir);
        upload(&fake, b"NEW", "f").await.expect("upload");

        for op in ["write", "remove", "rmdir"] {
            fake.fail(op, "", status(StatusCode::PermissionDenied));
        }
        let err = upload(&fake, b"NEW", "f").await.unwrap_err();
        let stage = format!("{}/.mtui-upload-n2", fake.start);
        let why = "Permission denied: Permission denied";
        assert_eq!(
            err.to_string(),
            format!(
                "upload to f failed on h1: write at offset 0: {why}; \
                 staging left behind (remove {stage}/payload: {why}; remove {stage}: {why})"
            )
        );
    }

    #[tokio::test]
    async fn a_planted_stage_is_never_adopted_and_a_fresh_name_is_used() {
        let fake = Fake::new();
        let planted = format!("/srv/{STAGE_PREFIX}n1");
        fake.put(
            &planted,
            Node::Dir {
                mode: 0o777,
                uid: 4242,
            },
        );
        let decoy = format!("{planted}/{PAYLOAD}");
        fake.put(
            &decoy,
            Node::File {
                mode: 0o666,
                uid: 4242,
                data: b"MINE".to_vec(),
            },
        );

        upload(&fake, b"NEW", "/srv/upload.bin")
            .await
            .expect("retries a fresh name");

        assert_eq!(file_data(&fake, &decoy), b"MINE");
        assert_eq!(file_data(&fake, "/srv/upload.bin"), b"NEW");
        assert!(
            fake.ops()
                .iter()
                .all(|l| !l.starts_with("open ") || !l.contains("n1/"))
        );
    }

    #[tokio::test]
    async fn persistent_stage_collisions_fail_without_touching_the_planted_one() {
        let fake = Fake::new();
        for i in 1..=3 {
            let dir = format!("/srv/{STAGE_PREFIX}n{i}");
            fake.put(
                &dir,
                Node::Dir {
                    mode: 0o777,
                    uid: 4242,
                },
            );
        }

        let err = upload(&fake, b"NEW", "/srv/upload.bin").await.unwrap_err();

        assert!(matches!(err, HostError::UploadFailed { .. }), "{err:?}");
        assert_eq!(fake.count("mkdir"), 3, "bounded retries");
        assert_eq!(fake.count("open"), 0);
        assert_eq!(
            fake.count("rmdir"),
            0,
            "planted directories are not ours to remove"
        );
        assert!(fake.node("/srv/upload.bin").is_none());
    }

    #[tokio::test]
    async fn a_stage_that_is_not_private_is_removed_and_the_upload_fails() {
        let mut fake = Fake::new();
        fake.mkdir_ignores_mode = true;

        let err = upload(&fake, b"NEW", "/srv/upload.bin").await.unwrap_err();

        assert!(
            matches!(&err, HostError::UploadFailed { reason, .. }
            if reason.contains("not private")),
            "{err:?}"
        );
        assert_eq!(
            fake.count("open"),
            0,
            "no payload in a stage others can enter"
        );
        assert_eq!(fake.count("rmdir"), 1, "own stage removed");
        assert_no_stage_left(&fake, "/srv");
    }

    #[tokio::test]
    async fn a_stage_without_attributes_cannot_be_judged_and_is_removed() {
        let mut fake = Fake::new();
        fake.bare_stage_attrs = true;

        let err = upload(&fake, b"NEW", "/srv/upload.bin").await.unwrap_err();

        assert!(
            matches!(
                err,
                HostError::UploadRefused {
                    reason: UploadRefusal::MissingAttributes { .. },
                    ..
                }
            ),
            "{err:?}"
        );
        assert_eq!(fake.count("open"), 0);
        assert_eq!(fake.count("rmdir"), 1);
    }

    #[tokio::test]
    async fn stage_creation_failure_is_reported_with_the_directory() {
        let fake = Fake::new();
        fake.fail("mkdir", STAGE_PREFIX, status(StatusCode::PermissionDenied));

        let err = upload(&fake, b"NEW", "/srv/upload.bin").await.unwrap_err();

        assert!(
            matches!(&err, HostError::UploadFailed { reason, .. }
            if reason.contains("create staging directory") && reason.contains("Permission denied")),
            "{err:?}"
        );
        assert_eq!(fake.count("open"), 0);
    }

    #[tokio::test]
    async fn an_unreadable_ancestor_fails_the_upload_with_its_name() {
        let fake = Fake::new();
        fake.fail("lstat", "/srv", status(StatusCode::PermissionDenied));

        let err = upload(&fake, b"NEW", "/srv/upload.bin").await.unwrap_err();

        assert!(
            matches!(&err, HostError::UploadFailed { reason, .. }
            if reason.contains("inspect /srv")),
            "{err:?}"
        );
        assert_eq!(fake.count("mkdir"), 0);
    }

    #[tokio::test]
    async fn ancestor_lstats_are_issued_together() {
        let fake = Fake::new();
        let dir = Node::Dir {
            mode: 0o755,
            uid: UID,
        };
        fake.put("/srv/d1", dir.clone());
        fake.put("/srv/d1/d2", dir);

        upload(&fake, b"NEW", "/srv/d1/d2/upload.bin")
            .await
            .expect("upload");

        assert!(
            fake.peak_lstats_in_flight.load(Ordering::SeqCst) > 1,
            "{:?}",
            fake.ops()
        );
    }

    #[tokio::test]
    async fn a_shallower_refusal_wins_over_a_deeper_lstat_error() {
        let fake = Fake::new();
        fake.put(
            "/srv/f",
            Node::Dir {
                mode: 0o755,
                uid: 4242,
            },
        );
        fake.put(
            "/srv/f/sub",
            Node::Dir {
                mode: 0o755,
                uid: UID,
            },
        );
        fake.fail("lstat", "/srv/f/sub", status(StatusCode::PermissionDenied));

        let err = upload(&fake, b"NEW", "/srv/f/sub/upload.bin")
            .await
            .unwrap_err();

        assert!(
            matches!(
                &err,
                HostError::UploadRefused {
                    reason: UploadRefusal::ForeignOwner { owner: 4242, .. },
                    ..
                }
            ),
            "{err:?}"
        );
        assert_eq!(fake.count("mkdir"), 0);
    }

    #[tokio::test]
    async fn below_a_created_directory_the_chain_is_inspected_live() {
        let fake = Fake::new();

        upload(&fake, b"NEW", "/srv/a/b/upload.bin")
            .await
            .expect("upload");

        let chain: Vec<_> = fake
            .ops()
            .into_iter()
            .filter(|l| l.contains("/srv/a") && !l.contains(STAGE_PREFIX))
            .filter(|l| l.starts_with("lstat ") || l.starts_with("mkdir "))
            .collect();
        assert_eq!(
            chain,
            [
                "lstat /srv/a",
                "lstat /srv/a/b",
                "mkdir /srv/a",
                "lstat /srv/a",
                "lstat /srv/a/b",
                "mkdir /srv/a/b",
                "lstat /srv/a/b",
            ]
        );
    }

    #[tokio::test]
    async fn a_created_ancestor_that_cannot_be_inspected_fails_the_upload() {
        let fake = Fake::new();
        fake.fail("lstat", "/srv/a", status(StatusCode::NoSuchFile));
        fake.fail("lstat", "/srv/a", status(StatusCode::Failure));

        let err = upload(&fake, b"NEW", "/srv/a/upload.bin")
            .await
            .unwrap_err();

        assert!(
            matches!(&err, HostError::UploadFailed { reason, .. }
            if reason.contains("inspect /srv/a")),
            "{err:?}"
        );
        assert_eq!(fake.count("open"), 0);
    }

    #[tokio::test]
    async fn cleanup_also_closes_a_payload_handle_the_failed_step_left_open() {
        let fake = Fake::new();
        fake.fail("write", "", status(StatusCode::Failure));
        fake.fail("close", "", status(StatusCode::Failure));

        let err = upload(&fake, b"0123456789", "/srv/a").await.unwrap_err();

        assert!(
            matches!(&err, HostError::UploadFailed { reason, .. }
            if reason.contains("close handle")),
            "{err:?}"
        );
        assert_eq!(fake.count("close"), 1);
    }

    #[tokio::test]
    async fn an_empty_stage_that_cannot_be_removed_after_publication_is_not_a_failure() {
        let fake = Fake::new();
        fake.fail("rmdir", STAGE_PREFIX, status(StatusCode::PermissionDenied));

        upload(&fake, b"NEW", "/srv/upload.bin")
            .await
            .expect("published");

        assert_eq!(file_data(&fake, "/srv/upload.bin"), b"NEW");
    }

    #[tokio::test]
    async fn unsafe_ancestors_are_refused_before_any_stage_exists() {
        type Expect = fn(&UploadRefusal) -> bool;
        let cases: [(&str, Node, Expect); 5] = [
            ("link", Node::Link, |r| {
                matches!(r, UploadRefusal::NotDirectory { .. })
            }),
            ("file", old_file(), |r| {
                matches!(r, UploadRefusal::NotDirectory { .. })
            }),
            (
                "foreign",
                Node::Dir {
                    mode: 0o755,
                    uid: 4242,
                },
                |r| matches!(r, UploadRefusal::ForeignOwner { owner: 4242, .. }),
            ),
            (
                "world",
                Node::Dir {
                    mode: 0o777,
                    uid: UID,
                },
                |r| matches!(r, UploadRefusal::WritableNotSticky { mode: 0o777, .. }),
            ),
            (
                "group",
                Node::Dir {
                    mode: 0o775,
                    uid: 0,
                },
                |r| matches!(r, UploadRefusal::WritableNotSticky { mode: 0o775, .. }),
            ),
        ];
        for (name, node, expected) in cases {
            let fake = Fake::new();
            fake.put(&format!("/srv/{name}"), node);

            let err = upload(&fake, b"NEW", &format!("/srv/{name}/upload.bin"))
                .await
                .unwrap_err();

            let HostError::UploadRefused { reason, host, .. } = &err else {
                panic!("{name}: {err:?}");
            };
            assert_eq!(host, "h1");
            assert!(expected(reason), "{name}: {reason:?}");
            assert_eq!(fake.count("mkdir"), 0, "{name}: refused before staging");
            assert_eq!(fake.count("open"), 0, "{name}");
        }
    }

    #[test]
    fn ancestor_policy_accepts_trusted_directories() {
        let attrs = |perm: u32, uid: u32| FileAttributes {
            permissions: Some(DIR | perm),
            uid: Some(uid),
            ..FileAttributes::empty()
        };
        for (perm, uid) in [
            (0o755, 0),
            (0o700, UID),
            (0o1777, 0),
            (0o1777, UID),
            (0o750, UID),
        ] {
            assert_eq!(
                check_ancestor("/d", &attrs(perm, uid), UID),
                Ok(()),
                "mode {perm:o}"
            );
        }
        assert!(matches!(
            check_ancestor("/d", &attrs(0o1777, 4242), UID),
            Err(UploadRefusal::ForeignOwner { .. })
        ));
        assert!(matches!(
            check_ancestor(
                "/d",
                &FileAttributes {
                    uid: Some(0),
                    ..FileAttributes::empty()
                },
                UID
            ),
            Err(UploadRefusal::MissingAttributes { .. })
        ));
        assert!(matches!(
            check_ancestor(
                "/d",
                &FileAttributes {
                    permissions: Some(DIR | 0o755),
                    ..FileAttributes::empty()
                },
                UID
            ),
            Err(UploadRefusal::MissingAttributes { .. })
        ));
    }

    #[tokio::test]
    async fn missing_ancestors_are_created_then_verified() {
        let fake = Fake::new();

        upload(&fake, b"NEW", "/srv/a/b/upload.bin")
            .await
            .expect("upload");

        assert_eq!(file_data(&fake, "/srv/a/b/upload.bin"), b"NEW");
        let Some(Node::Dir { mode, .. }) = fake.node("/srv/a") else {
            panic!("a is not a dir");
        };
        assert_eq!(mode & 0o022, 0);
    }

    #[tokio::test]
    async fn a_failed_parent_creation_reports_the_creation_error() {
        let fake = Fake::new();
        fake.fail("mkdir", "/srv/a", status(StatusCode::PermissionDenied));

        let err = upload(&fake, b"NEW", "/srv/a/upload.bin")
            .await
            .unwrap_err();

        assert!(
            matches!(&err, HostError::UploadFailed { reason, .. }
            if reason.contains("create /srv/a") && reason.contains("Permission denied")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn relative_destination_resolves_against_the_start_directory() {
        let fake = Fake::new();

        upload(&fake, b"NEW", "up.bin").await.expect("upload");

        assert_eq!(file_data(&fake, "/home/u/up.bin"), b"NEW");
        assert_eq!(fake.count("realpath"), 1);
    }

    #[tokio::test]
    async fn directory_destination_fails_and_is_left_intact() {
        let fake = Fake::new();
        fake.put(
            "/srv/upload.bin",
            Node::Dir {
                mode: 0o755,
                uid: UID,
            },
        );

        let err = upload(&fake, b"NEW", "/srv/upload.bin").await.unwrap_err();

        assert!(matches!(err, HostError::UploadFailed { .. }), "{err:?}");
        assert!(matches!(
            fake.node("/srv/upload.bin"),
            Some(Node::Dir { .. })
        ));
        assert_no_stage_left(&fake, "/srv");
    }

    #[test]
    fn destination_parsing_keeps_plain_components_and_rejects_the_rest() {
        let ok = Dest::parse(Path::new("/tmp//a/./b")).unwrap();
        assert_eq!(
            ok,
            Dest {
                absolute: true,
                dirs: vec!["tmp".into(), "a".into()],
                name: "b".into()
            }
        );
        let rel = Dest::parse(Path::new("x/y")).unwrap();
        assert!(!rel.absolute);
        for bad in ["/a/../b", "/a/", "/", "", ".", "/a/\0b"] {
            assert!(
                matches!(Dest::parse(Path::new(bad)), Err(UploadRefusal::BadPath(_))),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn rename_payload_is_two_length_prefixed_strings() {
        assert_eq!(
            rename_payload("/a/p", "/a/f").unwrap(),
            b"\x00\x00\x00\x04/a/p\x00\x00\x00\x04/a/f".to_vec()
        );
        assert_eq!(
            rename_payload("", "x").unwrap(),
            b"\x00\x00\x00\x00\x00\x00\x00\x01x".to_vec()
        );
    }

    #[test]
    fn only_posix_rename_version_one_is_accepted() {
        let ext = |v: Option<&str>| {
            v.map(|v| (POSIX_RENAME.to_owned(), v.to_owned()))
                .into_iter()
                .collect()
        };
        assert_eq!(require_posix_rename(&ext(Some("1"))), Ok(()));
        for other in [None, Some("2"), Some("")] {
            assert_eq!(
                require_posix_rename(&ext(other)),
                Err(UploadRefusal::PosixRenameUnavailable)
            );
        }
    }

    #[test]
    fn the_write_chunk_never_exceeds_the_advertised_limit() {
        let limited = |write_len| Limits {
            write_len,
            ..Limits::default()
        };
        assert_eq!(chunk_for(&limited(None)), DEFAULT_CHUNK);
        assert_eq!(chunk_for(&limited(Some(1024))), 1024);
        assert_eq!(chunk_for(&limited(Some(1 << 20))), DEFAULT_CHUNK);
        assert_eq!(chunk_for(&limited(Some(u64::MAX))), DEFAULT_CHUNK);
    }

    #[test]
    fn the_write_chunk_leaves_room_for_the_request_framing() {
        let packet = |packet_len| Limits {
            packet_len,
            ..Limits::default()
        };
        assert_eq!(chunk_for(&packet(Some(32_768))), 32_768 - 281);
        assert_eq!(chunk_for(&packet(Some(1 << 20))), DEFAULT_CHUNK);
        assert_eq!(chunk_for(&packet(Some(100))), 0);
        let both = Limits {
            packet_len: Some(32_768),
            write_len: Some(1024),
            ..Limits::default()
        };
        assert_eq!(chunk_for(&both), 1024);
    }

    #[test]
    fn uid_parsing_is_strict() {
        assert_eq!(parse_uid(0, "501\n"), Ok(501));
        assert_eq!(parse_uid(0, "0"), Ok(0));
        for (code, out) in [
            (1, "501"),
            (0, ""),
            (0, "root"),
            (0, "-1"),
            (0, "501 20"),
            (0, "4294967296"),
            (-1, "501"),
        ] {
            assert!(
                matches!(parse_uid(code, out), Err(UploadRefusal::UnknownUser(_))),
                "{code} {out:?}"
            );
        }
    }

    #[test]
    fn unexpected_uid_output_is_shown_escaped_and_bounded() {
        // A line break, CSI, OSC, C1 CSI and a bidi override: 28 characters.
        let hostile = "a\nb\u{1b}[2Jc\u{1b}]52;c;AAAA\u{7}d\u{9b}31me\u{202e}f";
        let escaped = r"a\nb\u{1b}[2Jc\u{1b}]52;c;AAAA\u{7}d\u{9b}31me\u{202e}f";
        for (out, shown) in [
            (
                format!("{hostile}{}", "x".repeat(52)),
                format!("\"{escaped}{}\"", "x".repeat(52)),
            ),
            (
                format!("{hostile}{}", "x".repeat(53)),
                format!("\"{escaped}{}\"…[truncated]", "x".repeat(52)),
            ),
            ("9".repeat(80), format!("\"{}\"", "9".repeat(80))),
            (
                "9".repeat(81),
                format!("\"{}\"…[truncated]", "9".repeat(80)),
            ),
            (" root\n".to_owned(), "\"root\"".to_owned()),
        ] {
            assert_eq!(
                parse_uid(0, &out),
                Err(UploadRefusal::UnknownUser(format!(
                    "unexpected `id -u` output {shown}"
                ))),
            );
        }
    }

    #[tokio::test]
    async fn non_utf8_style_and_missing_name_destinations_are_refused_without_requests() {
        let fake = Fake::new();
        let err = upload(&fake, b"x", "/srv/../etc/x").await.unwrap_err();
        assert!(matches!(
            err,
            HostError::UploadRefused {
                reason: UploadRefusal::BadPath(_),
                ..
            }
        ));
        assert!(fake.ops().is_empty());
    }
}
