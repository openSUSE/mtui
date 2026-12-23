//! Durable audit record of `mtui-mcp` tool calls.
//!
//! The file sink for the one or two records per call the server layer writes
//! around its `call_tool` dispatch — an `intent` before and an outcome after
//! for a tool without `readOnlyHint`, an outcome alone for a read-only one —
//! plus a terminal record per background job.
//!
//! Design notes:
//!
//! * The seam sits in `mtui-mcp`'s `call_tool` dispatch, not in `mtui-core`,
//!   which has no notion of a session key or transport. The REPL is therefore
//!   not covered by this record.
//! * Fail mode is **refuse before, report after**. A tool without
//!   `readOnlyHint` writes an `intent` record before it runs; if that write
//!   fails the call is refused, since nothing ran. A failed outcome (or
//!   terminal-job) write only warns, and the reply carries an in-band notice:
//!   the work is done and cannot be un-run. Export is best-effort throughout
//!   and never refuses anything.
//! * Durable and append-only, but **not tamper-evident**: there is no hash
//!   chain and no HMAC, so anyone writing as the sink's owner can rewrite
//!   history undetected. Tamper evidence means shipping each record off-host
//!   as it lands (OTLP). The sink is opened `O_NOFOLLOW`, which covers the
//!   path's final component only, so the sink's *directory* must be writable
//!   by the serving user alone.
//! * Free-text arguments are **masked**, not trusted: [`mask_secrets`] strips
//!   URL userinfo and replaces the value of a secret-named flag or key
//!   wherever it appears — `run`/`comment` argv included, at any nesting, and
//!   through the quoting a shell line or a JSON payload wraps it in. It keys
//!   on the name beside the value, so what it cannot catch is worth stating: a
//!   bare secret with no key next to it; a single-letter flag, whose meaning is
//!   per-program (`sshpass -p secret`, `curl -u user:pass`, `psql -U user`); a
//!   value attached to one (`-pSECRET`, `-U user%pass`); and anything passed by
//!   environment variable, stdin, or a file the tool reads.
//! * The mask for a URL that an escape sequence hides can take commands with it,
//!   so it writes how many words it removed, see [`mask_urls_in_record`].
//! * Secrets are **unrepresentable**, not filtered: [`sanitize_args`] never
//!   records a bare credential value at all — the `config_set` arm below drops
//!   `value` for every attribute — so a future secret attribute cannot
//!   leak by forgetting to extend the classifier. File-body payloads (`put`
//!   `content`/`content_b64`,
//!   `report_section_write`/`report_issue_write`/`report_field_write`
//!   `value`, `report_new_issue_write` `title`/`comment`, `report_field_patch`
//!   `old_text`/`new_text`) never land verbatim
//!   either: each records `{bytes, sha256}` over
//!   the original string, so a credentials file or SSH key uploaded via `put`
//!   is correlatable without being persisted.
//!
//! Record schema (versioned by [`AUDIT_SCHEMA_VERSION`], one object per line;
//! `ts` is epoch millis taken when the call arrives, so timestamps order
//! causally even when a terminal record is appended before its cancel call's
//! own record):
//!
//! * `intent`: a call about to run — `v`, `ts`, `seq`, `session`,
//!   `transport`, `principal`, `event`, `tool`, `args`, plus
//!   `trace`/`tracestate` when the client supplied valid ones. No outcome,
//!   duration, scope or size: none of it exists yet.
//!   An `intent` no later record points back at (via `intent`) reads as
//!   "started, outcome not recorded" — a crash or kill, or a lost outcome
//!   write the client was told about in band.
//! * `call`: a foreground call — `v`, `ts` (epoch millis), `session`,
//!   `principal`, `tool`, `args`, `outcome` (`ok`/`error`/`unknown-tool`/`panic`),
//!   `duration_ms`, `rrids`, `hosts`, plus `intent` (the seq of its intent
//!   record) when one was written, plus `trace`/`tracestate` when the client
//!   supplied valid ones. `duration_ms` is measured from arrival like `ts`,
//!   so for a mutating tool it includes the intent record's own open and
//!   fsync. A successful `put` that uploaded a `source` file also carries
//!   `upload`: `{path, bytes, sha256}` of the resolved file, never its body.
//! * `dispatch`: a backgrounded start — as `call`, plus the started `job_ids`.
//! * `terminal`: a background job reaching Done/Failed/Cancelled — `v`, `ts`,
//!   `session`, `principal`, `tool`, `job_id`, `job_state`, `outcome`,
//!   `duration_ms`, `rrids`, `hosts`. A job the server's shutdown stopped is
//!   `job_state: "cancelled"` with `outcome: "interrupted"`, an outcome only
//!   this record kind carries, or `done`/`ok` or `failed`/`error` when it
//!   finished or failed before it was stopped; one a `job_cancel` was already
//!   stopping keeps that cancel's
//!   record. A job that panicked is `failed` with `outcome: "panic"`, also
//!   while it was being cancelled. No `args`: the dispatch record already carries
//!   them, and omitting them keeps a secret out of reach by construction. No
//!   `intent` either: it joins its dispatch by `job_id`. No trace context
//!   either: the job outlives the call whose `_meta` supplied it. A terminal
//!   record's seq is not ordered against the calls around it in either
//!   direction — neither its own dispatch record, since a job that settles at
//!   once can be minted first, nor a parked `wait_seconds` reply — so `job_id`
//!   is the join, never `seq`.
//!
//! Every record carries `principal: null`, reserved for a future authenticated
//! caller identity — see the Audit log section of `docs/src/mcp.md`.

use std::borrow::Cow;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use mtui_types::mask_urls_in_record;
use rmcp::ErrorData as McpError;
use serde_json::{Map, Value};

use crate::session::McpSession;

/// Schema version stamped on every record as `v`.
pub(crate) const AUDIT_SCHEMA_VERSION: u32 = 1;

/// Marker serialised in place of a `config_set` value.
pub(crate) const REDACTED: &str = "<redacted>";

/// In-record-only string cap (chars): tool/id/arg strings longer than this
/// are truncated for the record; dispatch uses the original.
pub(crate) const MAX_AUDIT_STRING_LEN: usize = 1024;
/// Size-only reduction thresholds: longer arrays/objects become `{"_len": n}`.
pub(crate) const MAX_AUDIT_ARRAY_LEN: usize = 100;
pub(crate) const MAX_AUDIT_OBJECT_KEYS: usize = 100;

/// Rotated generations kept beside the live sink (`<path>.1` .. `<path>.5`).
/// The oldest is discarded on each rotation; archiving beyond it is the
/// operator's job.
pub(crate) const AUDIT_LOG_KEEP: u32 = 5;

/// Process-global audit sequence: file-first, OTLP second, same `seq` on
/// both so the two streams join. Only consumed when auditing is on.
static NEXT_AUDIT_SEQ: AtomicU64 = AtomicU64::new(1);

/// Test-only blocking delay (millis) at the top of [`AuditLog::open_sink`],
/// gated on a `slow-sink` path fragment so other tests never observe it.
#[cfg(test)]
pub(crate) static AUDIT_TEST_DELAY_MS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn next_seq() -> u64 {
    NEXT_AUDIT_SEQ.fetch_add(1, Ordering::Relaxed)
}

/// Truncate to `max` chars on a char boundary.
pub(crate) fn cap_len(raw: &str, max: usize) -> String {
    if raw.chars().count() <= max {
        return raw.to_owned();
    }
    raw.chars().take(max).collect()
}

/// Truncate to [`MAX_AUDIT_STRING_LEN`] chars on a char boundary.
pub(crate) fn cap_str(raw: &str) -> String {
    cap_len(raw, MAX_AUDIT_STRING_LEN)
}

/// The `outcome` token of a `call`/`dispatch`/`terminal` record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AuditOutcome {
    Ok,
    Error,
    UnknownTool,
    /// A job the server's shutdown stopped.
    Interrupted,
    /// A call or job that panicked.
    Panic,
}

impl AuditOutcome {
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            AuditOutcome::Ok => "ok",
            AuditOutcome::Error => "error",
            AuditOutcome::UnknownTool => "unknown-tool",
            AuditOutcome::Interrupted => "interrupted",
            AuditOutcome::Panic => "panic",
        }
    }
}

/// The `event` token distinguishing the pre-dispatch intent record from a
/// foreground call, a backgrounded job's dispatch record, and its
/// terminal-state record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AuditEvent {
    Intent,
    Call,
    Dispatch,
    Terminal,
}

impl AuditEvent {
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            AuditEvent::Intent => "intent",
            AuditEvent::Call => "call",
            AuditEvent::Dispatch => "dispatch",
            AuditEvent::Terminal => "terminal",
        }
    }
}

/// The fields every audit record opens with; the caller adds the rest.
pub(crate) fn record_header(
    session: &McpSession,
    ts: u64,
    seq: u64,
    event: AuditEvent,
    tool: &str,
) -> Value {
    serde_json::json!({
        "v": AUDIT_SCHEMA_VERSION,
        "ts": ts,
        "seq": seq,
        "session": session.id(),
        "transport": session.transport(),
        "principal": Value::Null,
        "event": event.as_str(),
        "tool": cap_str(&mask_secrets(tool)),
    })
}

/// The ids a call acted on, masked and cut as its arguments are: one that does
/// not parse is whatever the client sent.
pub(crate) fn recorded_rrids(rrids: &[String]) -> Value {
    rrids
        .iter()
        .map(|rrid| cap_str(&mask_secrets(rrid)))
        .collect()
}

/// Stamp the validated W3C correlation keys onto a record.
pub(crate) fn with_trace(record: &mut Value, traceparent: Option<&str>, tracestate: Option<&str>) {
    if let Some(traceparent) = traceparent {
        record["trace"] = serde_json::json!(traceparent);
    }
    if let Some(tracestate) = tracestate {
        record["tracestate"] = serde_json::json!(mask_secrets(tracestate));
    }
}

/// The versioned JSONL sink behind `[mcp] audit_log`.
///
/// Opened per record with `O_APPEND` (never truncated, so entries survive a
/// server restart) and `0600` (the file outlives the session and may name
/// consequential actions), and vetted on the resulting fd — see
/// [`open_vetted`](Self::open_vetted). Per-record open keeps concurrent
/// sessions and background workers from sharing a file offset. At
/// `max_bytes` the sink rotates through [`AUDIT_LOG_KEEP`] generations; see
/// [`rotate`](Self::rotate).
#[derive(Debug, Clone)]
pub(crate) struct AuditLog {
    path: PathBuf,
    /// `[mcp] audit_log_max_bytes`; `0` disables rotation.
    max_bytes: u64,
}

impl AuditLog {
    pub(crate) fn new(path: PathBuf, max_bytes: u64) -> Self {
        Self { path, max_bytes }
    }

    /// Open the sink for append, creating it with restrictive permissions.
    ///
    /// Blocking (open/stat/chmod): async callers must go through
    /// [`check_writable_async`](Self::check_writable_async) /
    /// [`append_async`](Self::append_async), never call this inline.
    fn open_sink(&self) -> io::Result<std::fs::File> {
        #[cfg(test)]
        {
            if AUDIT_TEST_DELAY_MS.load(Ordering::Relaxed) > 0
                && self.path.to_string_lossy().contains("slow-sink")
            {
                std::thread::sleep(std::time::Duration::from_millis(
                    AUDIT_TEST_DELAY_MS.load(Ordering::Relaxed),
                ));
            }
        }
        let file = self.open_vetted()?;
        if self.max_bytes == 0 || file.metadata()?.len() < self.max_bytes {
            return Ok(file);
        }
        Ok(self.rotate(file))
    }

    /// `<path>.<n>`, the nth rotated generation.
    fn generation(&self, n: u32) -> PathBuf {
        let mut name = self.path.clone().into_os_string();
        name.push(format!(".{n}"));
        PathBuf::from(name)
    }

    /// Shift the generations down and hand back a live sink.
    ///
    /// **Infallible by policy, and it never waits.** The cap is housekeeping;
    /// the record is the point. Every failure (a held lock, a mount without
    /// `flock`, an impossible rename) warns and hands back the oversize file,
    /// because an `Err` reaching [`refuse_error`] would refuse every mutating
    /// call past the cap — the outage the cap exists to prevent.
    ///
    /// The advisory `try_lock` is taken on the **oversize file itself**, since
    /// two servers on one path are two processes and only the inode orders
    /// them. Whoever holds it rotates; the rest append past the cap and rotate
    /// on a later call.
    fn rotate(&self, full: std::fs::File) -> std::fs::File {
        match full.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                warn_rotation_failed("another writer holds the sink lock");
                return full;
            }
            Err(std::fs::TryLockError::Error(err)) => {
                warn_rotation_failed(err);
                return full;
            }
        }
        // Re-open the path under the lock: a different inode means someone else
        // rotated first, so use theirs rather than rotate a second time.
        let current = match self.open_vetted() {
            Ok(current) => current,
            Err(err) => {
                warn_rotation_failed(err);
                return full;
            }
        };
        match same_file(&full, &current) {
            Ok(false) => return current,
            Ok(true) => drop(current),
            Err(err) => {
                warn_rotation_failed(err);
                return full;
            }
        }
        // Stop at the first failed shift rather than warn once per generation.
        for n in (1..AUDIT_LOG_KEEP).rev() {
            let from = self.generation(n);
            if from.exists() && !renamed(&from, &self.generation(n + 1)) {
                return full;
            }
        }
        if !renamed(&self.path, &self.generation(1)) {
            return full;
        }
        match self.open_vetted() {
            Ok(fresh) => {
                ROTATION_WARNED.store(false, Ordering::Relaxed);
                fresh
            }
            // The live sink is `<path>.1` now, so `full` is where this record
            // lands: the documented boundary line, one file early.
            Err(err) => {
                warn_rotation_failed(err);
                full
            }
        }
    }

    /// Open the sink and refuse anything that is not this user's own regular
    /// file, before a single byte or permission bit is written to it.
    ///
    /// `O_NOFOLLOW` makes a planted symlink fail rather than divert the append
    /// — and the `0600` tightening below — onto whatever it names.
    /// `O_NONBLOCK` makes a planted FIFO fail `ENXIO` instead of blocking
    /// `open(2)` forever on the blocking pool; a regular file ignores it.
    /// `O_CLOEXEC` keeps the fd out of every subprocess mtui spawns.
    ///
    /// Mode `0600` at creation is what makes the create atomically restrictive:
    /// a new sink is never visible with umask-derived group/other bits in the
    /// window before the tightening. The umask can only remove bits from
    /// `0600`, never add.
    #[cfg(unix)]
    fn open_vetted(&self) -> io::Result<std::fs::File> {
        use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&self.path)?;
        vet_sink(&file.metadata()?, nix::unistd::geteuid().as_raw())?;
        // Harden a pre-existing sink (created by an older release or by hand)
        // through the open fd, not the path — and only now that the fd is known
        // to be our own regular file, so we never chmod a file we did not make.
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        Ok(file)
    }

    /// Non-unix fallback: no `O_NOFOLLOW`/owner notion to vet against.
    #[cfg(not(unix))]
    fn open_vetted(&self) -> io::Result<std::fs::File> {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
    }

    /// Start-up probe: fail when the sink cannot be opened for append, so the
    /// server refuses to serve rather than meeting it on the first tool call.
    ///
    /// Opens the sink exactly as an append does, so a sink already at the cap
    /// rotates here too — [`rotate`](Self::rotate) cannot fail, so that adds
    /// nothing to the errors below. The open runs on the blocking pool, so a
    /// down/slow disk never stalls the start-up probe's runtime. The probe in
    /// `runner` is its only caller: dispatch proves the sink by writing an
    /// `intent` record, which leaves the evidence behind.
    ///
    /// # Errors
    ///
    /// The underlying I/O error (missing parent, a directory as path,
    /// permission denied).
    pub(crate) async fn check_writable_async(&self) -> io::Result<()> {
        let owned = self.clone();
        tokio::task::spawn_blocking(move || owned.open_sink().map(|_| ()))
            .await
            .map_err(io::Error::other)?
    }

    /// Append one record as a single JSON line, fsynced before returning so
    /// the response the caller sends next cannot race the record.
    ///
    /// Blocking; async dispatch uses [`append_async`](Self::append_async).
    ///
    /// # Errors
    ///
    /// The underlying I/O or serialisation error; nothing is retried.
    pub(crate) fn append(&self, record: &Value) -> io::Result<()> {
        use io::Write as _;
        let mut file = self.open_sink()?;
        let mut line = serde_json::to_vec(record).map_err(io::Error::other)?;
        line.push(b'\n');
        file.write_all(&line)?;
        file.sync_all()?;
        Ok(())
    }

    /// [`append`](Self::append) on the blocking pool: per-record
    /// open/chmod/write/fsync never runs inline in async dispatch.
    pub(crate) async fn append_async(&self, record: Value) -> io::Result<()> {
        let owned = self.clone();
        tokio::task::spawn_blocking(move || owned.append(&record))
            .await
            .map_err(io::Error::other)?
    }
}

/// Whether two `(dev, ino)` pairs name the same file.
///
/// An inode number is unique only within its device, so the device has to be
/// part of the identity or a bind mount can make two files look like one.
#[cfg(unix)]
fn same_identity((dev_a, ino_a): (u64, u64), (dev_b, ino_b): (u64, u64)) -> bool {
    dev_a == dev_b && ino_a == ino_b
}

/// Whether two open handles name the same file.
///
/// The rotation race check. Off unix there is no inode to compare, so it
/// degrades to "assume nobody rotated underneath us" — the same answer the
/// single-process case gives.
#[cfg(unix)]
fn same_file(a: &std::fs::File, b: &std::fs::File) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt as _;
    let (a, b) = (a.metadata()?, b.metadata()?);
    Ok(same_identity((a.dev(), a.ino()), (b.dev(), b.ino())))
}

#[cfg(not(unix))]
fn same_file(_a: &std::fs::File, _b: &std::fs::File) -> io::Result<bool> {
    Ok(true)
}

/// Set while a rotation outage is already reported.
///
/// A sink that cannot be rotated stays that way, and the cap is re-tested on
/// every append past it, so an unlatched warning would arrive once per mutating
/// call for the life of the server — burying the log it exists to protect.
/// Cleared by a rotation that completes, so the next outage is reported again.
static ROTATION_WARNED: AtomicBool = AtomicBool::new(false);

/// Report a rotation failure, at most once per outage.
///
/// Closed text: the reason, never the path — the line also rides the OTLP
/// diagnostics queue.
fn warn_rotation_failed(reason: impl std::fmt::Display) {
    if ROTATION_WARNED.swap(true, Ordering::Relaxed) {
        return;
    }
    tracing::warn!(
        reason = %reason,
        "audit log: rotation failed; appending past the cap"
    );
}

/// Rename one generation; `false` when it did not happen.
fn renamed(from: &std::path::Path, to: &std::path::Path) -> bool {
    match std::fs::rename(from, to) {
        Ok(()) => true,
        Err(err) => {
            warn_rotation_failed(err);
            false
        }
    }
}

/// Refuse an opened sink that is not a regular file owned by this process.
///
/// Pure, so the boundary is testable without planting a device or a foreign
/// file. `O_NOFOLLOW` covers only the path's final component, so these two
/// checks close what is left of it: a planted FIFO or device node, and a file
/// another user owns — which is also the reachable hardlink variant, since a
/// link to someone else's file keeps their uid.
///
/// A *same-uid* hardlink is deliberately allowed. It crosses no boundary, and
/// refusing it (an `nlink > 1` check) would turn an operator's
/// `ln audit.jsonl backup` into an outage.
#[cfg(unix)]
fn vet_sink(meta: &std::fs::Metadata, euid: u32) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt as _;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "audit sink is not a regular file",
        ));
    }
    if meta.uid() != euid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "audit sink is owned by another user",
        ));
    }
    Ok(())
}

/// Current time as whole milliseconds since the unix epoch, for `ts`.
pub(crate) fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

/// The refusal returned when the `intent` record cannot be written: the call
/// does not proceed unrecorded.
///
/// The only refusal the audit seam still issues, and the only one that can be
/// honest — nothing has run. Once a tool has run, a lost record is reported
/// alongside its result, never in place of it.
pub(crate) fn refuse_error(source: &io::Error) -> McpError {
    McpError::internal_error(
        format!("audit log unavailable ({source}): call refused"),
        None,
    )
}

/// Key names whose value is a credential, matched on the key's last
/// `_`/`-`/`.`/`[`/`(`/`{` segment (lowercased, leading dashes dropped).
///
/// Closed list rather than a regex: every entry is a word that *only* names a
/// credential, so `token_bucket`, `max_tokens` and `compass` stay legible.
/// `api` + `key` is handled separately, for `api_key` / `x-api-key`.
const SECRET_KEYS: &[&str] = &[
    "password",
    "passwd",
    "pass",
    "pwd",
    "token",
    "secret",
    "apikey",
    "authorization",
    "credential",
    "credentials",
    "bearer",
];

/// Quoting a shell line or a JSON payload wraps a key in, trimmed from both
/// ends before the key is looked up so `-H "Authorization: …"`,
/// `'{"password":"…"}'` and the structured `env[PASSWORD]=…` are still
/// recognised. A credential name never contains any of them.
const KEY_WRAPPERS: [char; 8] = ['\'', '"', '{', '}', '[', ']', '(', ')'];

/// Whether `key` names a credential.
///
/// `auth` is deliberately absent: it is an ordinary word in prose, and
/// `authorization`, `auth_token` and `x-auth-token` still match through the
/// last-segment rule.
fn is_secret_key(key: &str) -> bool {
    let key = key.trim_matches(KEY_WRAPPERS).trim_start_matches('-');
    if key.is_empty() {
        return false;
    }
    let lower = key.to_ascii_lowercase();
    let mut segments = lower.rsplit(['_', '-', '.', '[', '(', '{']);
    let Some(last) = segments.next() else {
        return false;
    };
    SECRET_KEYS.contains(&last) || (last == "key" && segments.next() == Some("api"))
}

/// HTTP authentication scheme words, kept verbatim in front of the credential
/// they introduce.
///
/// They never arm by themselves — only an already-armed scan carries past one.
/// `Basic`, `Bearer` and `token` are all ordinary English words, and
/// `["Basic", "functionality", "verified"]` is a sentence, not a header.
const ARMED_SCHEMES: &[&str] = &["bearer", "basic", "token"];

fn is_armed_scheme(token: &str) -> bool {
    ARMED_SCHEMES
        .iter()
        .any(|scheme| token.eq_ignore_ascii_case(scheme))
}

/// Whether `token` puts its credential in the *next* token.
///
/// A dashed flag (`--password`, `--auth-token`), a key with its separator but
/// no value (`password:`, `"Authorization:`), or a key whose value is the
/// scheme word naming what follows (`Authorization:Bearer`). A bare word never
/// arms: `grep token file` is a search, not a credential.
///
/// Single-letter flags are deliberately absent. Their meaning is per-program —
/// `-p` is a password to `mysql` only when attached (`-pSECRET`), a port to
/// `ssh` and `docker`, and `--parents` to `mkdir` — so arming on one redacts
/// far more ordinary argv than it protects.
fn arms_next(token: &str) -> bool {
    if let Some(dashed) = token.strip_prefix('-') {
        return is_secret_key(dashed);
    }
    let Some((key, value)) = token.split_once([':', '=']) else {
        return false;
    };
    is_secret_key(key) && (value.is_empty() || is_armed_scheme(value))
}

/// Mask one whitespace-delimited token in place, `next` being the text after it.
fn mask_token<'a>(token: &'a str, next: &str) -> Cow<'a, str> {
    if token.contains("://") {
        let stripped = mtui_types::url_redaction::mask_userinfo_as_given(token, next);
        return if stripped == token {
            Cow::Borrowed(token)
        } else {
            Cow::Owned(stripped)
        };
    }
    if let Some((key, value)) = token.split_once(['=', ':'])
        && !value.is_empty()
        // `Authorization:Bearer` names the credential in the *next* token; the
        // scheme word itself is not one.
        && !is_armed_scheme(value)
        && is_secret_key(key)
    {
        let separator = &token[key.len()..=key.len()];
        return Cow::Owned(format!("{key}{separator}{REDACTED}"));
    }
    Cow::Borrowed(token)
}

/// Replace credentials in a free-text string: those of its words as given, then
/// the userinfo of every URL left, one that an escape sequence hides included.
///
/// In this order, as the second mask can remove the flag, key or header that
/// names a secret. Runs **before** the [`cap_str`] truncation so a secret can
/// never be half recorded by falling across the cap. Returns the input untouched when
/// nothing matched, which is the common case.
pub(crate) fn mask_secrets(raw: &str) -> Cow<'_, str> {
    let words = redact_words(raw);
    let masked = mask_urls_in_record(&words);
    if masked == words {
        words
    } else {
        Cow::Owned(masked)
    }
}

/// Replace the credentials of each word, preserving the whitespace.
fn redact_words(raw: &str) -> Cow<'_, str> {
    let mut out = String::new();
    let mut changed = false;
    let mut armed = false;
    let mut rest = raw;
    for piece in raw.split_inclusive(char::is_whitespace) {
        let token = piece.trim_end();
        let next = &rest[token.len()..];
        rest = &rest[piece.len()..];
        let spacing = &piece[token.len()..];
        if token.is_empty() {
            out.push_str(piece);
            continue;
        }
        if armed && is_armed_scheme(token) {
            // The scheme word names the credential that follows, so it is kept
            // and the arming carries past it.
            out.push_str(token);
        } else if armed {
            armed = false;
            changed = true;
            out.push_str(REDACTED);
        } else {
            let masked = mask_token(token, next);
            changed |= masked != token;
            armed = arms_next(token);
            out.push_str(&masked);
        }
        out.push_str(spacing);
    }
    if changed {
        Cow::Owned(out)
    } else {
        Cow::Borrowed(raw)
    }
}

/// Recursively bound an argument value for the record: strings cap at
/// [`MAX_AUDIT_STRING_LEN`] chars, arrays/objects beyond their thresholds
/// reduce to `{"_len": n}`, and object keys longer than the string cap are
/// relocated to `_overlong_keys` (truncated names, values dropped to bound
/// size). Keys are masked as values are. Small values pass through unchanged.
pub(crate) fn sanitize_value(value: Value) -> Value {
    match value {
        Value::String(s) => Value::String(cap_str(&mask_secrets(&s))),
        Value::Array(items) => {
            if items.len() > MAX_AUDIT_ARRAY_LEN {
                return serde_json::json!({"_len": items.len()});
            }
            // argv splits a flag from its value across two elements, so the
            // arming carries between them. A non-string breaks the pairing and
            // disarms, or `["--token", 5, "path"]` would redact the path.
            let mut armed = false;
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::String(s) if armed && is_armed_scheme(&s) => {
                        out.push(Value::String(s));
                    }
                    Value::String(_) if armed => {
                        armed = false;
                        out.push(Value::String(REDACTED.to_owned()));
                    }
                    Value::String(s) => {
                        armed = arms_next(&s);
                        out.push(Value::String(cap_str(&mask_secrets(&s))));
                    }
                    other => {
                        armed = false;
                        out.push(sanitize_value(other));
                    }
                }
            }
            Value::Array(out)
        }
        Value::Object(map) => {
            let total = map.len();
            if total > MAX_AUDIT_OBJECT_KEYS {
                return serde_json::json!({"_len": total});
            }
            let mut out = Map::with_capacity(map.len() + 1);
            let mut overlong = Vec::new();
            for (key, val) in map {
                if key.chars().count() > MAX_AUDIT_STRING_LEN {
                    overlong.push(Value::String(cap_str(&mask_secrets(&key))));
                } else if is_secret_key(&key) {
                    // The key already says what the value is; no shape of it
                    // is worth recording.
                    insert_masked(&mut out, &key, Value::String(REDACTED.to_owned()));
                } else {
                    insert_masked(&mut out, &key, sanitize_value(val));
                }
            }
            if !overlong.is_empty() {
                out.insert("_overlong_keys".to_owned(), Value::Array(overlong));
            }
            Value::Object(out)
        }
        other => other,
    }
}

/// Insert `value` under the masked `key`, numbered where another argument has
/// that name already. Counts up from 2 each time, so only for a bounded `out`.
fn insert_masked(out: &mut Map<String, Value>, key: &str, value: Value) {
    let masked = mask_secrets(key);
    let mut name = masked.to_string();
    let mut n = 1;
    while out.contains_key(&name) {
        n += 1;
        name = format!("{masked} ({n})");
    }
    out.insert(name, value);
}

/// Redact `kwargs` for the audit record.
///
/// Every tool's arguments are recorded through [`sanitize_value`] (caps,
/// size-only reduction, overlong-key relocation), except the two shapes that
/// can carry secrets in bulk:
///
/// * `config_set` — the one tool shape that can carry a credential as a bare
///   value. Its `value` is never recorded, for any attribute: the record type
///   has no room for it, so a future secret attribute cannot leak by forgetting
///   to extend the classifier. [`is_secret_attr`](mtui_core::commands::is_secret_attr)
///   still marks whether the attribute *is* a secret, so a reader can tell a
///   token rotation from a display-name change. No current MCP tool routes
///   here (`config_set` is denied), but any future credential-carrying tool
///   must redact the same way.
/// * File-body payloads — `put` `content`/`content_b64`,
///   `report_section_write`/`report_issue_write`/`report_field_write` `value`,
///   `report_new_issue_write` `title`/`comment`, `report_field_patch`
///   `old_text`/`new_text`. Each records
///   `{bytes, sha256}` over the original string: correlatable across the file
///   and OTLP bodies without persisting a credentials file or SSH key.
///   Always fingerprinted, never verbatim regardless of size, so small secrets
///   cannot leak by staying under a threshold.
pub(crate) fn sanitize_args(tool: &str, kwargs: &Map<String, Value>) -> Value {
    if tool == "config_set" {
        let attribute = kwargs
            .get("attribute")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut redacted = Map::with_capacity(3);
        redacted.insert(
            "attribute".to_owned(),
            Value::String(mask_secrets(attribute).into_owned()),
        );
        redacted.insert("value".to_owned(), Value::String(REDACTED.to_owned()));
        redacted.insert(
            "secret".to_owned(),
            Value::Bool(mtui_core::commands::is_secret_attr(attribute)),
        );
        return Value::Object(redacted);
    }
    if let Some(payload_keys) = payload_keys_for(tool) {
        let is_payload = |key: &String| payload_keys.contains(&key.as_str());
        let rest = kwargs.iter().filter(|(key, _)| !is_payload(key));
        let mut out = sanitize_value(rest.map(|(k, v)| (k.clone(), v.clone())).collect());
        for (key, val) in kwargs.iter().filter(|(key, _)| is_payload(key)) {
            out[key] = fingerprint_value(val);
        }
        return out;
    }
    sanitize_value(Value::Object(kwargs.clone()))
}

/// File-body payload keys fingerprinted per tool, never recorded verbatim.
fn payload_keys_for(tool: &str) -> Option<&'static [&'static str]> {
    match tool {
        "put" => Some(&["content", "content_b64"]),
        "report_section_write" | "report_issue_write" | "report_field_write" => Some(&["value"]),
        "report_new_issue_write" => Some(&["title", "comment"]),
        "report_field_patch" => Some(&["old_text", "new_text"]),
        _ => None,
    }
}

/// Fingerprint one payload value as `{bytes, sha256}`.
///
/// Strings hash as their raw bytes (`bytes` is the byte length); any other
/// JSON shape hashes as its canonical encoding, so a mistyped payload still
/// cannot leak verbatim.
fn fingerprint_value(value: &Value) -> Value {
    let encoded;
    let raw: &[u8] = match value {
        Value::String(s) => s.as_bytes(),
        other => {
            encoded = serde_json::to_vec(other).unwrap_or_default();
            &encoded
        }
    };
    serde_json::json!({"bytes": raw.len(), "sha256": sha256_hex(raw)})
}

/// Lower-case hex SHA-256 of `bytes`.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    let digest = Sha256::digest(bytes);
    crate::util::hex_encode(&digest)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use serde_json::json;
    use serial_test::serial;

    use crate::test_log::capture_logs_blocking;

    /// The one captured warning starting with `prefix`, in full; required to be
    /// unique, so a warning emitted once per call cannot pass as one per
    /// outage.
    fn warn_line(logs: &str, prefix: &str) -> String {
        let mut hits = logs.lines().filter(|l| l.starts_with(prefix));
        let line = hits
            .next()
            .unwrap_or_else(|| panic!("no {prefix:?} warning was captured, got: {logs:?}"));
        assert!(
            hits.next().is_none(),
            "exactly one {prefix:?} warning: {logs:?}"
        );
        line.to_owned()
    }

    /// Re-arm the process-global one-warning-per-outage latch. Every test that
    /// reads or moves it runs `#[serial(audit_rotation)]`.
    fn rearm_rotation_warning() {
        ROTATION_WARNED.store(false, Ordering::Relaxed);
    }

    /// Append through a fresh handle and read the lines back.
    fn read_lines(path: &Path) -> Vec<Value> {
        let text = std::fs::read_to_string(path).expect("sink readable");
        text.lines()
            .map(|line| serde_json::from_str(line).expect("one object per line"))
            .collect()
    }

    #[test]
    fn sink_is_created_0600_and_appends_across_restarts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("audit.jsonl");

        // Two instances over the same path model a server restart: the sink
        // is opened per record, never truncated.
        AuditLog::new(path.clone(), 0)
            .append(&json!({"v": 1, "tool": "whoami"}))
            .expect("first append");
        AuditLog::new(path.clone(), 0)
            .append(&json!({"v": 1, "tool": "run"}))
            .expect("second append");

        let lines = read_lines(&path);
        assert_eq!(lines.len(), 2, "restart must append, never truncate");
        assert_eq!(lines[0]["tool"], json!("whoami"));
        assert_eq!(lines[1]["tool"], json!("run"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "sink holds consequential actions");
        }
    }

    #[test]
    fn sink_preserves_pre_existing_content() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("audit.jsonl");
        std::fs::write(&path, "{\"v\":1,\"tool\":\"old\"}\n").expect("seed");
        AuditLog::new(path.clone(), 0)
            .append(&json!({"v": 1, "tool": "new"}))
            .expect("append");
        let lines = read_lines(&path);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["tool"], json!("old"));
        assert_eq!(lines[1]["tool"], json!("new"));
    }

    #[test]
    fn sink_tightens_a_pre_existing_loose_sink_to_0600() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("audit.jsonl");
        std::fs::write(&path, "{\"v\":1}\n").expect("seed");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
                .expect("loosen seed");
        }
        AuditLog::new(path.clone(), 0)
            .append(&json!({"v": 1, "tool": "new"}))
            .expect("append");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "pre-existing sink hardened");
        }
    }

    #[cfg(unix)]
    #[test]
    fn sink_refuses_to_follow_a_symlink_and_leaves_its_target_alone() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("victim.txt");
        std::fs::write(&target, "VICTIM\n").expect("seed");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644))
            .expect("loosen target");
        let link = dir.path().join("audit.jsonl");
        std::os::unix::fs::symlink(&target, &link).expect("plant symlink");

        let err = AuditLog::new(link, 0)
            .append(&json!({"v": 1, "tool": "run"}))
            .expect_err("a planted symlink must not be followed");
        // `io::ErrorKind::FilesystemLoop` is still unstable, so pin the errno
        // `O_NOFOLLOW` raises on a symlink directly.
        assert_eq!(err.raw_os_error(), Some(libc::ELOOP));

        assert_eq!(
            std::fs::read_to_string(&target).expect("target readable"),
            "VICTIM\n",
            "the symlink's target must not be appended to"
        );
        let mode = std::fs::metadata(&target)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o644, "the target's mode must not be tightened");
    }

    #[cfg(unix)]
    #[test]
    fn sink_refuses_a_dangling_symlink_and_creates_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("nowhere.jsonl");
        let link = dir.path().join("audit.jsonl");
        std::os::unix::fs::symlink(&missing, &link).expect("plant symlink");

        let err = AuditLog::new(link, 0)
            .append(&json!({"v": 1}))
            .expect_err("a dangling symlink must not be created through");
        assert_eq!(err.raw_os_error(), Some(libc::ELOOP));
        assert!(
            !missing.exists(),
            "nothing was created at the link's target"
        );
    }

    #[cfg(unix)]
    #[test]
    fn sink_refuses_a_planted_fifo_without_blocking() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("audit.jsonl");
        nix::unistd::mkfifo(&path, nix::sys::stat::Mode::from_bits_truncate(0o600))
            .expect("plant fifo");

        // Without `O_NONBLOCK`, `open(2)` on a reader-less FIFO blocks forever,
        // and in production it runs on the blocking pool — so the failure mode
        // is a wedged worker, not an error. Probe it off-thread with a deadline;
        // a blocked probe thread simply never answers.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(AuditLog::new(path, 0).append(&json!({"v": 1})).is_err());
        });
        let refused = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("opening a planted FIFO must fail, not block");
        assert!(refused, "a FIFO is not a regular file");
    }

    #[cfg(unix)]
    #[test]
    fn sink_appends_through_a_same_user_hardlink() {
        // The boundary the owner check draws. A link the serving user made to
        // its own file crosses nothing, so refusing it (an `nlink > 1` check)
        // would turn an operator's `ln audit.jsonl backup` into an outage.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("audit.jsonl");
        std::fs::write(&path, "").expect("seed");
        let link = dir.path().join("backup.jsonl");
        std::fs::hard_link(&path, &link).expect("hardlink");

        AuditLog::new(link, 0)
            .append(&json!({"v": 1, "tool": "run"}))
            .expect("a same-user hardlink still appends");
        let lines = read_lines(&path);
        assert_eq!(lines.len(), 1, "the record landed on the shared inode");
        assert_eq!(lines[0]["tool"], json!("run"));
    }

    #[cfg(unix)]
    #[test]
    fn same_identity_needs_both_device_and_inode() {
        for (a, b, expected) in [
            ((1, 10), (1, 10), true),
            ((1, 10), (1, 11), false),
            // Inode numbers repeat across devices, so a bind mount can hand
            // the reopened sink the same one on a different filesystem.
            ((1, 10), (2, 10), false),
        ] {
            assert_eq!(same_identity(a, b), expected, "{a:?} vs {b:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn vet_sink_refuses_a_non_regular_file_and_a_foreign_owner() {
        use std::os::unix::fs::MetadataExt as _;

        let meta = std::fs::metadata("/dev/null").expect("/dev/null");
        let euid = nix::unistd::geteuid().as_raw();
        let err = vet_sink(&meta, euid).expect_err("a device is not a regular file");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(err.to_string(), "audit sink is not a regular file");

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("audit.jsonl");
        std::fs::write(&path, "").expect("seed");
        let meta = std::fs::metadata(&path).expect("metadata");
        // Creating a foreign-owned file needs `CAP_CHOWN`, so the honest way to
        // exercise the check is to move the expected uid instead.
        let err = vet_sink(&meta, meta.uid() + 1).expect_err("a foreign owner is refused");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(err.to_string(), "audit sink is owned by another user");
        vet_sink(&meta, meta.uid()).expect("our own regular file passes");
    }

    #[test]
    fn sink_on_a_directory_is_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sink = AuditLog::new(dir.path().to_path_buf(), 0);
        assert!(
            sink.open_sink().is_err(),
            "the probe must fail on a directory"
        );
        assert!(
            sink.append(&json!({"v": 1})).is_err(),
            "append must fail on a directory"
        );
    }

    /// `<path>.<n>`, the rotated generation the assertions read back.
    fn generation_path(path: &Path, n: u32) -> std::path::PathBuf {
        let mut name = path.to_path_buf().into_os_string();
        name.push(format!(".{n}"));
        std::path::PathBuf::from(name)
    }

    #[test]
    #[serial(audit_rotation)]
    fn sink_rotates_when_the_cap_is_reached() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("audit.jsonl");
        // Cap 1: the first append lands on an empty file, the second finds it
        // over the cap and rotates before writing.
        let sink = AuditLog::new(path.clone(), 1);
        sink.append(&json!({"v": 1, "tool": "first"}))
            .expect("first");
        sink.append(&json!({"v": 1, "tool": "second"}))
            .expect("second");

        let rotated = generation_path(&path, 1);
        assert_eq!(read_lines(&rotated).len(), 1, "generation .1 holds line 1");
        assert_eq!(read_lines(&rotated)[0]["tool"], json!("first"));
        let live = read_lines(&path);
        assert_eq!(live.len(), 1, "the live sink restarts after rotation");
        assert_eq!(live[0]["tool"], json!("second"));
    }

    #[cfg(unix)]
    #[test]
    #[serial(audit_rotation)]
    fn rotated_generations_keep_mode_0600() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("audit.jsonl");
        let sink = AuditLog::new(path.clone(), 1);
        sink.append(&json!({"v": 1})).expect("first");
        sink.append(&json!({"v": 1})).expect("second");

        let mode = std::fs::metadata(generation_path(&path, 1))
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "a rotated generation is no less restricted");
    }

    #[test]
    #[serial(audit_rotation)]
    fn rotation_keeps_five_generations_and_no_more() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("audit.jsonl");
        let sink = AuditLog::new(path.clone(), 1);
        for i in 0..7 {
            sink.append(&json!({"v": 1, "n": i})).expect("append");
        }

        for n in 1..=AUDIT_LOG_KEEP {
            assert!(
                generation_path(&path, n).exists(),
                "generation .{n} must exist"
            );
        }
        assert!(
            !generation_path(&path, AUDIT_LOG_KEEP + 1).exists(),
            "archival past .{AUDIT_LOG_KEEP} is the operator's job"
        );
        // Newest first: the live file holds the last append, .1 the one before.
        assert_eq!(read_lines(&path)[0]["n"], json!(6));
        assert_eq!(read_lines(&generation_path(&path, 1))[0]["n"], json!(5));
        assert_eq!(read_lines(&generation_path(&path, 5))[0]["n"], json!(1));
    }

    #[test]
    fn a_zero_cap_never_rotates() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("audit.jsonl");
        let sink = AuditLog::new(path.clone(), 0);
        for i in 0..4 {
            sink.append(&json!({"v": 1, "n": i})).expect("append");
        }
        assert_eq!(read_lines(&path).len(), 4, "everything stays in one file");
        assert!(
            !generation_path(&path, 1).exists(),
            "0 means unbounded, not 'rotate every time'"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial(audit_rotation)]
    async fn concurrent_appends_over_the_cap_rotate_exactly_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("audit.jsonl");
        let seed = json!({"v": 1, "tool": "seed"});
        std::fs::write(&path, format!("{seed}\n")).expect("seed over the cap");
        // The cap sits above one record and below the seed, so the rotated
        // sink is under the cap again: whichever writer opens the fresh file
        // must not find a second rotation waiting for it.
        let cap = std::fs::metadata(&path).expect("metadata").len();
        let sink = AuditLog::new(path.clone(), cap);

        rearm_rotation_warning();
        let (a, b) = tokio::join!(
            sink.append_async(json!({"v": 1, "tool": "a"})),
            sink.append_async(json!({"v": 1, "tool": "b"}))
        );
        a.expect("first append");
        b.expect("second append");

        let rotated = read_lines(generation_path(&path, 1).as_path());
        assert_eq!(rotated[0], seed, "the seeded file rotated: {rotated:?}");
        assert!(
            !generation_path(&path, 2).exists(),
            "the flock keeps the two rotations from becoming two shifts"
        );
        // The loser of the lock appends past the cap into the file the winner
        // then renames, so its line lands in `.1` — the documented boundary
        // case. Both records exist; which file holds which is not pinned.
        let live = read_lines(&path);
        let mut tools: Vec<&str> = rotated
            .iter()
            .chain(live.iter())
            .filter_map(|l| l["tool"].as_str())
            .filter(|t| *t != "seed")
            .collect();
        tools.sort_unstable();
        assert_eq!(tools, vec!["a", "b"], "neither record was lost");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial(audit_rotation)]
    async fn rotation_never_waits_for_a_lock_another_writer_holds() {
        // The advisory lock exists for two *processes* sharing one sink path,
        // which no same-process race can demonstrate: two threads reach the
        // rename microseconds apart and usually miss each other. So hold the
        // sink's lock from outside — the one state that is deterministic — and
        // pin what a contended sink costs the call, which is nothing: the
        // record still lands, past the cap, without a rotation and without a
        // wait. A blocking `lock` here parks the blocking pool until the holder
        // goes away, and dropping the lock altogether rotates under the holder.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("audit.jsonl");
        let seed = json!({"v": 1, "tool": "seed"});
        std::fs::write(&path, format!("{seed}\n")).expect("seed over the cap");
        let cap = std::fs::metadata(&path).expect("metadata").len();

        let holder = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("second writer opens the same inode");
        holder.lock().expect("hold the sink lock");

        let sink = AuditLog::new(path.clone(), cap);
        let append = tokio::spawn(async move { sink.append_async(json!({"v": 1})).await });
        tokio::time::timeout(std::time::Duration::from_secs(5), append)
            .await
            .expect("a contended sink must not park the append")
            .expect("the appending task did not panic")
            .expect("the append lands while the lock is held");

        assert!(
            !generation_path(&path, 1).exists(),
            "nothing was rotated while another writer held the lock"
        );
        assert_eq!(
            read_lines(&path),
            vec![seed, json!({"v": 1})],
            "the record landed past the cap instead of being refused"
        );
        holder.unlock().expect("release");
    }

    /// Put a directory where the shift must rename a generation *to*.
    ///
    /// `<path>.5` is the one generation nothing shifts out of the way, so a
    /// directory there makes the shift's first step (`.4` -> `.5`) fail
    /// `EISDIR` however often it is retried.
    fn block_the_shift(path: &Path) {
        std::fs::write(generation_path(path, 4), "{\"v\":1,\"tool\":\"old\"}\n")
            .expect("a previous generation to shift");
        std::fs::create_dir(generation_path(path, 5)).expect("a directory in its way");
    }

    /// An over-cap sink whose rotation cannot rename anything. Cap 1, so every
    /// append past the first re-tries the rotation — which is the point: the
    /// warning must not follow the calls.
    fn sink_with_a_blocked_shift(dir: &Path) -> (std::path::PathBuf, AuditLog, Value) {
        let path = dir.join("audit.jsonl");
        let seed = json!({"v": 1, "tool": "seed"});
        std::fs::write(&path, format!("{seed}\n")).expect("seed over the cap");
        block_the_shift(&path);
        (path.clone(), AuditLog::new(path, 1), seed)
    }

    #[test]
    #[serial(audit_rotation)]
    fn a_rotation_that_cannot_rename_still_appends_past_the_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (path, sink, seed) = sink_with_a_blocked_shift(dir.path());

        rearm_rotation_warning();
        let (landed, logs) =
            capture_logs_blocking(|| sink.append(&json!({"v": 1, "tool": "kept"})));
        landed.expect("a rotation it cannot perform is not a failed append");

        assert_eq!(
            read_lines(&path),
            vec![seed, json!({"v": 1, "tool": "kept"})],
            "the record is the point; the cap is housekeeping"
        );
        assert_eq!(
            read_lines(generation_path(&path, 4).as_path()),
            vec![json!({"v": 1, "tool": "old"})],
            "the generation that could not move is untouched"
        );
        assert!(
            generation_path(&path, 5).is_dir(),
            "and nothing was written over the directory in its way"
        );
        assert!(
            !generation_path(&path, 1).exists(),
            "the shift stopped at the first failure instead of half-rotating"
        );
        let line = warn_line(&logs, "audit log: rotation failed");
        let (message, reason) = line
            .rsplit_once(" reason=")
            .unwrap_or_else(|| panic!("warn line shape: {line:?}"));
        assert_eq!(
            message,
            "audit log: rotation failed; appending past the cap"
        );
        assert!(!reason.is_empty(), "the reason is reported: {line:?}");
        assert!(
            !line.contains(&*path.to_string_lossy()),
            "closed text: the reason, never the path — it also rides the OTLP \
             diagnostics queue: {line:?}"
        );
    }

    #[test]
    #[serial(audit_rotation)]
    fn a_rotation_outage_warns_once_and_re_arms_on_recovery() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (path, sink, _seed) = sink_with_a_blocked_shift(dir.path());

        rearm_rotation_warning();
        let (_, logs) = capture_logs_blocking(|| {
            sink.append(&json!({"v": 1, "tool": "a"})).expect("first");
            sink.append(&json!({"v": 1, "tool": "b"})).expect("second");
        });
        // Every append past the cap re-tries the rotation, so without the latch
        // this is one warning per mutating call for the life of the server.
        warn_line(&logs, "audit log: rotation failed");

        // Clear the obstruction: the next append rotates, and a rotation that
        // completes re-arms the report so a later outage is not swallowed.
        std::fs::remove_dir(generation_path(&path, 5)).expect("clear the way");
        sink.append(&json!({"v": 1, "tool": "c"}))
            .expect("rotation succeeds now");
        assert!(
            generation_path(&path, 1).exists(),
            "the rotation really happened"
        );

        std::fs::remove_file(generation_path(&path, 5)).expect("the shifted generation");
        block_the_shift(&path);
        let (_, again) =
            capture_logs_blocking(|| sink.append(&json!({"v": 1, "tool": "d"})).expect("fourth"));
        warn_line(&again, "audit log: rotation failed");
    }

    #[test]
    fn tokens_are_pinned() {
        assert_eq!(AUDIT_SCHEMA_VERSION, 1);
        assert_eq!(AuditOutcome::Ok.as_str(), "ok");
        assert_eq!(AuditOutcome::Error.as_str(), "error");
        assert_eq!(AuditOutcome::UnknownTool.as_str(), "unknown-tool");
        assert_eq!(AuditEvent::Intent.as_str(), "intent");
        assert_eq!(AuditEvent::Call.as_str(), "call");
        assert_eq!(AuditEvent::Dispatch.as_str(), "dispatch");
        assert_eq!(AuditEvent::Terminal.as_str(), "terminal");
    }

    #[test]
    fn sanitize_config_set_leaves_no_trace_of_a_secret_value() {
        let secret = "gitea-token-value-9f8e7d6c";
        let kwargs: Map<String, Value> =
            serde_json::from_value(json!({"attribute": "gitea_token", "value": secret}))
                .expect("object");
        let args = sanitize_args("config_set", &kwargs);
        let raw = serde_json::to_string(&args).expect("serialisable");
        assert!(
            !raw.contains(secret),
            "secret value must be unrepresentable: {raw}"
        );
        assert_eq!(args["attribute"], json!("gitea_token"));
        assert_eq!(args["value"], json!(REDACTED));
        assert_eq!(args["secret"], json!(true));
    }

    #[test]
    fn sanitize_config_set_redacts_non_secret_values_too() {
        // Future-proofing pin: a new secret attribute that misses the
        // classifier still cannot leak, because no `config_set` value is ever
        // recorded.
        let kwargs: Map<String, Value> =
            serde_json::from_value(json!({"attribute": "session_user", "value": "alice"}))
                .expect("object");
        let args = sanitize_args("config_set", &kwargs);
        let raw = serde_json::to_string(&args).expect("serialisable");
        assert!(!raw.contains("alice"), "no value is recorded: {raw}");
        assert_eq!(args["secret"], json!(false));
    }

    /// The record is of what ran, so a URL token keeps every byte the host got
    /// except its userinfo: control characters and bidi overrides stay.
    #[test]
    fn mask_secrets_keeps_a_url_tokens_other_bytes() {
        let raw = "zypper ar https://h.example/a\u{202e}b\u{1b}]8;;https://evil.example/\u{7}c x";
        assert_eq!(mask_secrets(raw), raw);
        assert_eq!(
            mask_secrets("zypper ar https://u:p@h.example/a\u{202e}b x"),
            "zypper ar https://***@h.example/a\u{202e}b x"
        );
        assert_eq!(
            mask_secrets("curl https://u:p\"@h.example/x"),
            "curl https://***@h.example/x"
        );
    }

    #[test]
    fn mask_secrets_table() {
        for (raw, expected) in [
            // Flagged values, in every shape a command line puts them in.
            ("--password secret", "--password <redacted>"),
            ("DB_PASSWORD=hunter2", "DB_PASSWORD=<redacted>"),
            ("--auth-token=abc", "--auth-token=<redacted>"),
            ("GITEA_TOKEN=ghp_example", "GITEA_TOKEN=<redacted>"),
            ("apiKey=abc", "apiKey=<redacted>"),
            ("x-api-key: abc123", "x-api-key: <redacted>"),
            // `auth` is not a key on its own, but every compound of it is.
            ("x-auth-token: abc", "x-auth-token: <redacted>"),
            ("auth_token=abc", "auth_token=<redacted>"),
            ("Authorization=abc", "Authorization=<redacted>"),
            // A scheme word after a credential key keeps its place; the
            // credential after *it* is what goes.
            (
                "Authorization: Bearer abc.def",
                "Authorization: Bearer <redacted>",
            ),
            (
                "Authorization: token ghp_example",
                "Authorization: token <redacted>",
            ),
            (
                "Authorization:Bearer abc",
                "Authorization:Bearer <redacted>",
            ),
            // Through the quoting a shell line or a JSON payload wraps it in.
            (
                "-H \"Authorization: token ghp_example\"",
                "-H \"Authorization: token <redacted>",
            ),
            ("'password=hunter2&user=bob'", "'password=<redacted>"),
            ("'{\"password\":\"hunter2\"}'", "'{\"password\":<redacted>"),
            // A structured key puts the credential name inside brackets.
            ("env[PASSWORD]=secret", "env[PASSWORD]=<redacted>"),
            ("params[token]=secret", "params[token]=<redacted>"),
            ("data[api_key]=x", "data[api_key]=<redacted>"),
            // Userinfo in a URL goes through the shared stripper.
            (
                "https://alice:pw@example.test/x",
                "https://***@example.test/x",
            ),
            // Negatives. A single-letter flag means something different in
            // every program, so none of them arms.
            ("ssh -p 22 host", "ssh -p 22 host"),
            ("mkdir -p /var/tmp/x", "mkdir -p /var/tmp/x"),
            ("docker run -p 8080:80", "docker run -p 8080:80"),
            // A bare scheme word is an ordinary English word.
            ("Basic dXNlcjpwdw==", "Basic dXNlcjpwdw=="),
            (
                "Basic functionality verified",
                "Basic functionality verified",
            ),
            ("auth: works after the fix", "auth: works after the fix"),
            // A key that merely contains a secret word, and a bare word that is
            // a search term rather than a credential.
            ("env[HOME]=/root", "env[HOME]=/root"),
            ("arr[0]=1", "arr[0]=1"),
            ("opts{verbose}=1", "opts{verbose}=1"),
            ("token_bucket=50", "token_bucket=50"),
            ("max_tokens=100", "max_tokens=100"),
            ("compass", "compass"),
            ("--verbose", "--verbose"),
            ("grep token file", "grep token file"),
            ("secret", "secret"),
            ("https://example.test/x", "https://example.test/x"),
        ] {
            assert_eq!(
                sanitize_value(json!(raw)),
                json!(expected),
                "masking {raw:?}"
            );
        }
    }

    #[test]
    fn sanitize_run_argv_masks_flagged_secrets() {
        // argv splits the flag from its value across two elements, so the
        // flag has to arm the element after it.
        let kwargs: Map<String, Value> = serde_json::from_value(
            json!({"command": ["mysql", "--password", "s3cret", "-e", "select 1"]}),
        )
        .expect("object");
        assert_eq!(
            sanitize_args("run", &kwargs),
            json!({"command": ["mysql", "--password", "<redacted>", "-e", "select 1"]})
        );
    }

    /// A sub-delimiter is legal in userinfo, so it must not end the masking
    /// and leave the password in the record.
    #[test]
    fn masking_a_url_covers_sub_delimiters_in_its_userinfo() {
        assert_eq!(
            mask_secrets("curl https://u:p$a(s;s@h.example/x"),
            "curl https://***@h.example/x"
        );
    }

    /// A URL parser skips the `/` and `\` after `https://` and reads the
    /// userinfo behind them.
    #[test]
    fn masking_a_url_covers_userinfo_past_leading_slashes() {
        for (raw, want) in [
            (
                "curl https:///user:password@host/p",
                "curl https://***@host/p",
            ),
            (
                "curl https://\\/user:password@host/p",
                "curl https://***@host/p",
            ),
            ("curl https\u{7}:///user:password@host/p", "curl ***@host/p"),
            (
                "curl ht\u{200B}tps:///user:password@host/p",
                "curl ***@host/p",
            ),
            (
                "curl https:\x1b[:m///user:password@host/p",
                "curl https:\x1b[:m//<words redacted: 1>@host/p",
            ),
        ] {
            assert_eq!(mask_secrets(raw), want, "{raw:?}");
        }
    }

    /// Commands with a credentialed URL that escape sequences, invisible
    /// characters or another URL obscure, each with the record of it.
    const OBSCURED: [(&str, &str); 13] = [
        (
            "curl https://alice:s3cret\u{1b}]x/\u{7}@host.example/p -o f",
            "curl https://<words redacted: 1>@host.example/p -o f",
        ),
        (
            "curl https://alice:s3cret\u{9d}x?\u{9c}@host.example/p -o f",
            "curl https://<words redacted: 1>@host.example/p -o f",
        ),
        // The sequence holds white space, so it spans two tokens.
        (
            "curl https://alice:s3cret\u{1b}]0; a title\u{7}@host.example/p -o f",
            "curl https://<words redacted: 3>@host.example/p -o f",
        ),
        (
            "curl https://alice\u{1b}[/m:s3cret@host.example/p -o f",
            "curl https://<words redacted: 1>@host.example/p -o f",
        ),
        // The sequence takes the `@`.
        (
            "curl https://alice:s3cret\u{1b}[/@host.example/p -o f",
            "curl https://<words redacted: 1>@host.example/p -o f",
        ),
        (
            "curl https://alice:s3cret\u{1b}]/@\u{7}host.example/p -o f",
            "curl https://<words redacted: 1>@\u{7}host.example/p -o f",
        ),
        (
            "curl https:\u{200b}//alice:s3cret@host.example/p -o f",
            "curl https:\u{200b}//<words redacted: 1>@host.example/p -o f",
        ),
        (
            "curl https:/\u{1b}[m/alice:s3cret@host.example/p -o f",
            "curl https:/\u{1b}[m/<words redacted: 1>@host.example/p -o f",
        ),
        (
            "curl https://alice:s3cret\u{200b}@host.example/p -o f",
            "curl https://***@host.example/p -o f",
        ),
        (
            "curl https://alice:s3cret\u{b}@host.example/p -o f",
            "curl https://<words redacted: 1>@host.example/p -o f",
        ),
        // A second URL in the token of a first.
        (
            "curl https://host.example/r?m=https://alice:s3cret@h2.example/q -o f",
            "curl https://host.example/r?m=https://<words redacted: 1>@h2.example/q -o f",
        ),
        // `",` would end the URL in a JSON text.
        (
            "curl https://alice:s3\",cret@host.example/p -o f",
            "curl https://***@host.example/p -o f",
        ),
        // An unterminated sequence after the URL does not cut the record.
        (
            "curl https://alice:s3cret\u{1b}]/\u{7}@host.example/p; printf \u{1b}]0;t; reboot",
            "curl https://<words redacted: 1>@host.example/p; printf \u{1b}]0;t; reboot",
        ),
    ];

    #[test]
    fn mask_secrets_masks_userinfo_an_escape_sequence_hides() {
        let misses: Vec<_> = OBSCURED
            .iter()
            .map(|&(raw, want)| (mask_secrets(raw), want))
            .filter(|(got, want)| got != want)
            .collect();
        assert!(misses.is_empty(), "{misses:#?}");
    }

    /// The first mask hides the host after a `\` too, and leaves what the
    /// second one needs to mask the password of the next URL.
    #[test]
    fn mask_secrets_masks_a_url_glued_to_a_hidden_host() {
        for (raw, want) in [
            (
                "curl https://a\\b@h://u:s3cret@x",
                "curl https://***://***@x",
            ),
            (
                "curl https://D\\u:pw@mirror:https://u:s3cret@x/p",
                "curl https://***https://***@x/p",
            ),
            (
                "curl https://a\\b@https:\u{200b}///u:s3cret@x/p",
                "curl https://***https:\u{200b}//<words redacted: 1>@x/p",
            ),
            (
                "curl https:https://\u{1b}]@@\\wsBADu:s3cret@https://u:s3cret@",
                "curl https:https://***https://<words redacted: 1>@",
            ),
            (
                "curl ssh://u:s3cret\u{1b}] https://a\\b@h",
                "curl ssh://<words redacted: 2>",
            ),
            // The `://` stands in the next word, and joins the `https` to it.
            (
                "curl https://a\\b@https\u{1b}] \u{7}:///u:s3cret@x",
                "curl https://***https\u{1b}] \u{7}://<words redacted: 1>@x",
            ),
            (
                "curl  https://a\\b@https\u{1b}] \u{7} ://u:s3cret@x",
                "curl  https://***\u{1b}] \u{7} ://***@x",
            ),
            ("curl https://a\\b@https ://y", "curl https://*** ://y"),
        ] {
            assert_eq!(mask_secrets(raw), want, "{raw:?}");
        }
    }

    /// The second mask shows no host past a `\` that the first one took, and
    /// takes no more than that host.
    #[test]
    fn mask_secrets_hides_a_host_past_a_backslash_the_first_mask_took() {
        for (raw, want) in [
            (
                "curl https://attacker.example\\x@\u{1b}]//u:s3cret@good.example\u{7}/p",
                "curl https://<words redacted: 1>\u{7}/p",
            ),
            (
                "curl https://attacker.example\\x@\u{1b}[?/u:s3cret@good.example/p",
                "curl https://<words redacted: 1>/p",
            ),
            (
                "curl https://a\\x@\u{1b}]0;t u:s3cret@good.example\u{7};reboot",
                "curl https://<words redacted: 2>\u{7};reboot",
            ),
            ("curl https://***@good/p", "curl https://***@good/p"),
            ("curl https://***:***@good/p", "curl https://***@good/p"),
            (
                "curl https://a,https://***:***@good/p;reboot",
                "curl https://a,https://<words redacted: 1>@good/p;reboot",
            ),
        ] {
            assert_eq!(mask_secrets(raw), want, "{raw:?}");
        }
    }

    /// Where a parser reads another authority, a dropped character before the
    /// `://`, or in it, makes the first mask take the `://` too. The second one
    /// still finds the userinfo a sequence hides.
    #[test]
    fn mask_secrets_masks_hidden_userinfo_past_a_url_that_lost_its_scheme() {
        for (raw, want) in [
            (
                "https://a\\x@\u{1b}]//u:s3cret@good\u{7}/p",
                "https://<words redacted: 1>\u{7}/p",
            ),
            (
                "\u{1b}[31mhttps://a\\x@\u{1b}]//u:s3cret@good\u{7}/p",
                "<words redacted: 1>\u{7}/p",
            ),
            (
                "\u{200b}https://a\\x@\u{1b}]//u:s3cret@good\u{7}/p",
                "<words redacted: 1>\u{7}/p",
            ),
            (
                "https\u{200b}://a\\x@\u{1b}]//u:s3cret@good\u{7}/p",
                "<words redacted: 1>\u{7}/p",
            ),
            (
                "\u{1b}[31mhttps://a\\x@\u{1b}[?/u:s3cret@good/p",
                "<words redacted: 1>/p",
            ),
            (
                "\u{1b}[31mhttps:///u:s3cret@\u{1b}]//u:s3cret@good\u{7}/p",
                "<words redacted: 1>@good\u{7}/p",
            ),
            // The first mask leaves the `https:` only.
            (
                "https:\u{200b}//a\\x@\u{1b}]//u:s3cret@good\u{7}/p?x://y",
                "https:<words redacted: 1>\u{7}/p?x://y",
            ),
            // The rest of the userinfo stands in the next word.
            (
                "curl \u{200b}https://a\\x@\u{1b}] u:s3cret@good\u{7}/p; reboot",
                "curl <words redacted: 2>\u{7}/p; reboot",
            ),
            (
                "curl \u{1b}[31mhttps://a\\x@good/p; ssh root@h",
                "curl ***/p; ssh root@h",
            ),
        ] {
            assert_eq!(mask_secrets(raw), want, "{raw:?}");
        }
    }

    /// What follows a hidden host stays, whatever an escape sequence before it
    /// would take, and a call that holds one is recorded at all.
    #[test]
    fn mask_secrets_keeps_what_follows_a_hidden_host() {
        for (raw, want) in [
            (
                "https:\u{200b}//a\\b\u{1b}]@\u{200b}\u{1b}?\u{e9}",
                "https:\u{200b}//<words redacted: 1>\u{200b}\u{1b}?\u{e9}",
            ),
            (
                "https:\u{200b}//a\\b\u{1b}]@\u{1b}?q",
                "https:\u{200b}//<words redacted: 1>\u{1b}?q",
            ),
            (
                "curl https://a\\b@h\u{1b};reboot",
                "curl https://***\u{1b};reboot",
            ),
        ] {
            assert_eq!(mask_secrets(raw), want, "{raw:?}");
        }
    }

    /// Where the mask for hidden URLs takes more than userinfo, commands
    /// included, the record says how many words it took.
    #[test]
    fn mask_secrets_marks_what_it_takes_with_a_hidden_url() {
        for (raw, want) in [
            (
                "curl https://h\u{1b}]; reboot; echo a@b",
                "curl https://<words redacted: 4>@b",
            ),
            (
                "curl https://h\u{1b}]; reboot; echo \u{7}@x",
                "curl https://<words redacted: 4>@x",
            ),
            (
                "curl https://h\u{1b}[ ; reboot;echo@x",
                "curl https://<words redacted: 3>@x",
            ),
            (
                "curl https://h\u{1b} ;reboot;echo@x",
                "curl https://<words redacted: 2>@x",
            ),
            (
                "curl https://h\r;reboot;echo@x",
                "curl https://<words redacted: 2>@x",
            ),
            (
                "curl https://h\u{1b}];\nreboot\necho a@b",
                "curl https://<words redacted: 4>@b",
            ),
            // No `://` as given.
            (
                "echo x:\u{1b}] ls /a/ ; reboot; echo a@b",
                "echo x:\u{1b}] ls /a/<words redacted: 4>@b",
            ),
            // Commands in one word.
            (
                "curl https://h\u{1b}]/;reboot;echo@x",
                "curl https://<words redacted: 1>@x",
            ),
            (
                "curl https://h/?m=https://i;reboot;echo@x",
                "curl https://h/?m=https://<words redacted: 1>@x",
            ),
            // The plain mask took the first part of the same span.
            (
                "curl https://alice:s3cret@h\u{1b}]; reboot; echo a@b",
                "curl https://<words redacted: 4>@b",
            ),
        ] {
            assert_eq!(mask_secrets(raw), want, "{raw:?}");
        }
    }

    /// A hidden URL in front of a flag, key or header does not take its name
    /// away before its value is redacted.
    #[test]
    fn mask_secrets_redacts_named_values_after_a_hidden_url() {
        for (raw, want) in [
            (
                "curl https://h\u{1b}]0;t --password p@ssw0rd",
                "curl https://h\u{1b}]0;t --password <redacted>",
            ),
            (
                "curl https://h\u{1b}]0;t ; DB_PASSWORD=p@ssw0rd ./x",
                "curl https://h\u{1b}]0;t ; DB_PASSWORD=<redacted> ./x",
            ),
            (
                "curl https://h\u{1b}]0;t -H 'Authorization: Bearer p@ssw0rd'",
                "curl https://h\u{1b}]0;t -H 'Authorization: Bearer <redacted>",
            ),
            (
                "curl https://h\u{1b}]0;t -d '{\"password\":\"p@ssw0rd\"}'",
                "curl https://h\u{1b}]0;t -d '{\"password\":<redacted>",
            ),
            (
                "curl https://h\u{1b}]x \u{7};DB_PASSWORD=p@ssw0rd ./x",
                "curl https://h\u{1b}]x \u{7};DB_PASSWORD=<redacted> ./x",
            ),
            (
                "curl https://h\u{1b}]x -H me@x-auth-token: hunter2",
                "curl https://<words redacted: 3>@x-auth-token: <redacted>",
            ),
        ] {
            assert_eq!(mask_secrets(raw), want, "{raw:?}");
        }
    }

    /// Any of these at any place, but not inside the `://`, the flag and its
    /// value or the command looked for: no secret is recorded, and the command
    /// after it is recorded or its loss is marked.
    #[test]
    fn mask_secrets_marks_every_loss_whatever_is_inserted() {
        const PIECES: [&str; 17] = [
            "\u{7}",
            "\u{9c}",
            "\r",
            "\u{200b}",
            "\u{1b}]",
            "\u{1b}] ",
            "\u{9d}",
            "\u{1b}[",
            "\u{1b}[ ",
            "\u{9b}",
            "\u{1b} ",
            "\u{1b}[31m",
            "\u{9d}/\u{9c}",
            "\u{9b}/m",
            "\u{1b}]0; a/b\u{7}",
            "\u{90}a\nb\u{1b}\\",
            "\u{1b}]@\u{7}",
        ];
        let full = "curl https://UUU:WWW@host.example/p --password VV@V; reboot; echo a@b";
        let at = |part: &str| full.find(part).expect("in the command line");
        let (sep, flag, flag_end) = (at("://"), at("--password"), at(" reboot"));
        let (cmd, cmd_end) = (at("reboot"), at(" echo"));
        let (mut kept, mut marked) = (0, 0);
        // The last `@` is one behind the command, or the one in the secret.
        for base in [full, &full[..cmd_end]] {
            let places = (0..=base.len()).filter(|p| {
                !(sep + 1..sep + 3).contains(p)
                    && !(flag..flag_end).contains(p)
                    && !(cmd + 1..cmd_end).contains(p)
            });
            for (i, piece) in places.flat_map(|i| PIECES.map(|piece| (i, piece))) {
                let raw = format!("{}{piece}{}", &base[..i], &base[i..]);
                let record = mask_secrets(&raw);
                assert!(!record.contains(['U', 'V', 'W']), "{raw:?}");
                let marks = record.contains("<words redacted: ");
                assert!(marks || record == redact_words(&raw), "{raw:?}");
                if record.contains("reboot") {
                    kept += 1;
                } else {
                    assert!(marks, "{raw:?}");
                    marked += 1;
                }
            }
        }
        assert!(kept > 0 && marked > 0, "{kept} {marked}");
    }

    /// What `docs/src/mcp.md` names as not covered.
    #[test]
    fn mask_secrets_known_limits() {
        for (raw, want) in [
            // Commands in the word of a plain URL, unmarked.
            ("curl https://h;reboot;echo@x", "curl https://***@x"),
            // The sequence ends early, so its `/` is shown.
            (
                "curl https://alice:s3cret\u{1b}]x\u{1b}/\u{7}@host.example/p",
                "curl https://alice:s3cret\u{1b}]x\u{1b}/\u{7}@host.example/p",
            ),
            // Not a character that is dropped for display.
            (
                "curl https:\u{fe0f}//alice:s3cret@host.example/p",
                "curl https:\u{fe0f}//alice:s3cret@host.example/p",
            ),
            // The `@` goes with the value of a key inside the sequence.
            (
                "curl https://alice:s3cret\u{1b}]0; token:x\u{7}@host.example/p",
                "curl https://alice:s3cret\u{1b}]0; token:<redacted>",
            ),
            (
                "curl https://alice:s3cret\u{1b}]0; --password x\u{7}@host.example/p",
                "curl https://alice:s3cret\u{1b}]0; --password <redacted>",
            ),
            // `",` ends a URL that is not the first of its word.
            (
                "curl https://h/r?m=https://alice:s3\",cret@h2/q",
                "curl https://h/r?m=https://alice:s3\",cret@h2/q",
            ),
            (
                "curl https://h/r?m=https://alice:s3\",cret@h2/q\r",
                "curl https://h/r?m=https://alice:s3\",cret@h2/q\r",
            ),
            (
                "curl https://h/r?m=https://alice:s3\",cret\u{1b}[31m@h2/q",
                "curl https://h/r?m=https://alice:s3\",cret\u{1b}[31m@h2/q",
            ),
            // A key the scanner does not see, and a value it sees in part.
            (
                "DB_PASSWORD=hunter2;u=https://h/p",
                "DB_PASSWORD=hunter2;u=https://h/p",
            ),
            (
                "docker run --env=DB_PASSWORD=hunter2",
                "docker run --env=DB_PASSWORD=hunter2",
            ),
            (
                r#"{"user":"bob","password":"hunter2"}"#,
                r#"{"user":"bob","password":"hunter2"}"#,
            ),
            (
                "\u{1b}[1mpassword:\u{1b}[0m hunter2",
                "\u{1b}[1mpassword:\u{1b}[0m hunter2",
            ),
            (
                "--password \"correct horse\"",
                "--password <redacted> horse\"",
            ),
            // Commands in the word of a redacted value.
            ("DB_PASSWORD=x;reboot;echo", "DB_PASSWORD=<redacted>"),
            // The redacted value held the start of the sequence, so `/` is shown.
            (
                "DB_TOKEN=a\u{1b}]0; curl https://alice:s3cret/\u{7}@host.example/p",
                "DB_TOKEN=<redacted> curl https://alice:s3cret/\u{7}@host.example/p",
            ),
            // Masked userinfo held it.
            (
                "curl https://a\u{1b}]0;b@h https://alice:s3cret/\u{7}@h2/p",
                "curl https://***@h https://alice:s3cret/\u{7}@h2/p",
            ),
            // The value held the end, so the `/` after `h` is not.
            (
                "printf \u{1b}]0; token=abc\u{7}; curl https://h/p; reboot; echo a@b",
                "printf \u{1b}]0; token=<redacted> curl https://<words redacted: 4>@b",
            ),
        ] {
            assert_eq!(mask_secrets(raw), want, "{raw:?}");
        }
    }

    /// A name is masked as a value is, and one that this makes equal to
    /// another is numbered.
    #[test]
    fn sanitize_masks_names_as_values_and_loses_none() {
        assert_eq!(
            sanitize_value(json!({
                "https://a:1@h/": 1,
                "https://b:2@h/": 2,
                "https://c:3@h/": 3,
                "https://alice:s3\",cret@h/p": 4,
                "--password hunter2": 5,
                "x https://a:1@h/_token": 6,
                "x https://b:2@h/_token": 7,
            })),
            json!({
                "https://***@h/": 1,
                "https://***@h/ (2)": 2,
                "https://***@h/ (3)": 3,
                "https://***@h/p": 4,
                "--password <redacted>": 5,
                "x https://***@h/_token": "<redacted>",
                "x https://***@h/_token (2)": "<redacted>",
            })
        );
        let put = json!({
            "https://a:1@h/": 1,
            "https://b:2@h/": 2,
            "--password hunter2": 3,
            "x_token": "hunter2",
        });
        assert_eq!(
            sanitize_args("put", put.as_object().expect("object")),
            json!({
                "https://***@h/": 1,
                "https://***@h/ (2)": 2,
                "--password <redacted>": 3,
                "x_token": "<redacted>",
            })
        );
        let config = json!({"attribute": "--password hunter2"});
        assert_eq!(
            sanitize_args("config_set", config.as_object().expect("object"))["attribute"],
            json!("--password <redacted>")
        );
        let rrids = vec!["SUSE:Maintenance:1:2".to_owned(); 2 * MAX_AUDIT_ARRAY_LEN];
        assert_eq!(recorded_rrids(&rrids), json!(rrids));
        let id = "i".repeat(2 * MAX_AUDIT_STRING_LEN);
        assert_eq!(
            recorded_rrids(std::slice::from_ref(&id)),
            json!([cap_str(&id)])
        );
        let long = "n".repeat(MAX_AUDIT_STRING_LEN);
        assert_eq!(
            sanitize_value(json!({format!("--password hunter2 {long}"): 1})),
            json!({"_overlong_keys": [cap_str(&format!("--password <redacted> {long}"))]})
        );
    }

    /// The other arguments of a payload tool are bounded as any tool's are.
    #[test]
    fn sanitize_args_bounds_the_names_beside_a_payload() {
        let mut put: Map<String, Value> = (0..=MAX_AUDIT_OBJECT_KEYS)
            .map(|i| (format!("https://a{i}:x@h/"), json!(i)))
            .collect();
        put.insert("content".to_owned(), json!("abc"));
        assert_eq!(
            sanitize_args("put", &put),
            json!({"_len": MAX_AUDIT_OBJECT_KEYS + 1, "content": fingerprint_value(&json!("abc"))})
        );
    }

    /// A line of compact JSON is recorded as sent whatever ends it.
    #[test]
    fn mask_secrets_records_compact_json_whatever_ends_the_line() {
        for end in ["\n", "\r\n", "\u{1b}[0m\n"] {
            let raw = format!(r#"{{"a":"https://h/x","b":"https://h2","c":"a@b"}}{end}"#);
            assert_eq!(mask_secrets(&raw), raw);
        }
        let array = r#"["https://h/x","https://h2"]@x"#;
        assert_eq!(mask_secrets(array), array);
    }

    /// Escape sequences around a URL are recorded, and a secret named after
    /// one is still redacted.
    #[test]
    fn mask_secrets_records_escape_sequences_outside_userinfo() {
        for raw in [
            "printf '\u{1b}[31mred\u{1b}[0m' admin@example.com",
            "\u{1b}]0;title\u{7}curl https://host.example/users/me@example.com\r",
            "curl https://host.example\u{1b}[0m admin@example.com",
        ] {
            assert_eq!(mask_secrets(raw), raw);
        }
        assert_eq!(
            mask_secrets("curl https://alice:s3cret\u{7}@host.example/p --password hunter2"),
            "curl https://***@host.example/p --password <redacted>"
        );
    }

    #[test]
    fn sanitize_value_masks_hidden_userinfo_at_any_nesting_and_in_keys() {
        let (raw, want) = OBSCURED[0];
        assert_eq!(
            sanitize_value(json!({
                "command": ["sh", raw],
                "nested": [{"deep": {raw: raw}}],
                format!("{raw}_token"): "hunter2",
            })),
            json!({
                "command": ["sh", want],
                "nested": [{"deep": {want: want}}],
                format!("{want}_token"): "<redacted>",
            })
        );
    }

    /// The mask comes before the cut, or the cut could take the `@`.
    #[test]
    fn sanitize_masks_userinfo_before_it_cuts() {
        let long = "p".repeat(2 * MAX_AUDIT_STRING_LEN);
        let raw = format!("https://alice:{long}\u{1b}]/\u{7}@host.example/p");
        let want = "https://<words redacted: 1>@host.example/p";
        assert_eq!(sanitize_value(json!(raw)), json!(want));
        assert_eq!(
            sanitize_value(json!({raw: 1})),
            json!({"_overlong_keys": [want]})
        );
    }

    #[test]
    fn sanitize_args_masks_userinfo_for_the_special_tools() {
        let (raw, want) = OBSCURED[0];
        let args =
            |tool: &str, kwargs: Value| sanitize_args(tool, kwargs.as_object().expect("object"));
        assert_eq!(
            args("config_set", json!({"attribute": raw, "value": "x"})),
            json!({"attribute": want, "value": "<redacted>", "secret": false})
        );
        assert_eq!(
            args("put", json!({"content": "abc", raw: raw})),
            json!({"content": fingerprint_value(&json!("abc")), want: want})
        );
    }

    #[test]
    fn sanitize_plain_argv_passes_through_unchanged() {
        let kwargs: Map<String, Value> =
            serde_json::from_value(json!({"command": ["ls", "-la", "/var/log"]})).expect("object");
        assert_eq!(sanitize_args("run", &kwargs), Value::Object(kwargs.clone()));
    }

    #[test]
    fn sanitize_redacts_values_under_secret_named_keys() {
        assert_eq!(
            sanitize_value(json!({"token": "abc", "note": "fine"})),
            json!({"token": "<redacted>", "note": "fine"})
        );
    }

    #[test]
    fn sanitize_argv_keeps_a_scheme_word_and_redacts_what_follows_it() {
        // argv splits the header across elements, so the scheme word has to
        // carry the arming across them exactly as it does inside one string.
        assert_eq!(
            sanitize_value(json!(["-H", "Authorization:", "token", "ghp_example"])),
            json!(["-H", "Authorization:", "token", "<redacted>"])
        );
        // And a scheme word that no credential key armed stays a word.
        assert_eq!(
            sanitize_value(json!(["comment", "Basic", "functionality", "verified"])),
            json!(["comment", "Basic", "functionality", "verified"])
        );
    }

    #[test]
    fn a_non_string_element_disarms_the_next_value() {
        // Otherwise `["--token", 5, "path"]` would redact the path: an armed
        // flag only ever covers the element immediately after it.
        assert_eq!(
            sanitize_value(json!(["--token", 5, "still-visible"])),
            json!(["--token", 5, "still-visible"])
        );
    }

    #[test]
    fn fingerprint_is_a_known_sha256_vector() {
        // Known-answer pin, not a rehash of the impl: sha256("abc").
        let out = fingerprint_value(&json!("abc"));
        assert_eq!(out["bytes"], json!(3));
        assert_eq!(
            out["sha256"],
            json!("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
    }

    #[test]
    fn fingerprint_of_non_string_hashes_compact_encoding() {
        use sha2::{Digest as _, Sha256};

        let out = fingerprint_value(&json!({"a": 1}));
        assert_eq!(out["bytes"], json!(7));
        let expected = crate::util::hex_encode(&Sha256::digest(b"{\"a\":1}"));
        assert_eq!(out["sha256"], json!(expected));
    }

    #[test]
    fn sanitize_put_never_records_payload_verbatim() {
        let secret = "-----BEGIN OPENSSH PRIVATE KEY----\nSECRET-KEY-MATERIAL\n-----END OPENSSH PRIVATE KEY-----";
        for kwargs in [
            json!({"filename": "id_rsa", "content": secret}),
            json!({"filename": "id_rsa", "content_b64": secret}),
        ] {
            let kwargs: Map<String, Value> = serde_json::from_value(kwargs).expect("object");
            let args = sanitize_args("put", &kwargs);
            let raw = serde_json::to_string(&args).expect("serialisable");
            assert!(
                !raw.contains("SECRET-KEY-MATERIAL"),
                "payload fingerprinted: {raw}"
            );
            let key = if kwargs.contains_key("content") {
                "content"
            } else {
                "content_b64"
            };
            assert_eq!(args[key]["bytes"], json!(secret.len()));
            assert_eq!(args[key]["sha256"].as_str().expect("hex").len(), 64);
            assert_eq!(args["filename"], json!("id_rsa"));
        }
    }

    #[test]
    fn sanitize_report_field_patch_texts_are_fingerprinted_not_stored() {
        let (old, new) = ("SECRET-OLD-SENTENCE", "SECRET-NEW-SENTENCE");
        let kwargs: Map<String, Value> = serde_json::from_value(json!({
            "pointer": "/testing/regression/comment",
            "old_text": old,
            "new_text": new,
        }))
        .expect("object");
        let args = sanitize_args("report_field_patch", &kwargs);
        let raw = serde_json::to_string(&args).expect("serialisable");
        assert!(!raw.contains(old) && !raw.contains(new), "{raw}");
        assert_eq!(args["old_text"]["bytes"], json!(old.len()));
        assert_eq!(args["new_text"]["sha256"].as_str().expect("hex").len(), 64);
        assert_eq!(args["pointer"], json!("/testing/regression/comment"));
    }

    #[test]
    fn sanitize_report_document_values_are_fingerprinted_not_stored() {
        let note = "SECRET-TESTER-FREE-TEXT";
        for (tool, value) in [
            ("report_section_write", json!({"comment": note})),
            ("report_issue_write", json!({"comment": note})),
            ("report_field_write", json!(note)),
        ] {
            let kwargs: Map<String, Value> =
                serde_json::from_value(json!({"value": value, "template": "SUSE:Maintenance:1:1"}))
                    .expect("object");
            let args = sanitize_args(tool, &kwargs);
            let raw = serde_json::to_string(&args).expect("serialisable");
            assert!(!raw.contains(note), "{tool}: value fingerprinted: {raw}");
            assert_eq!(
                args["value"]["sha256"].as_str().expect("hex").len(),
                64,
                "{tool}"
            );
            assert_eq!(args["template"], json!("SUSE:Maintenance:1:1"));
        }
    }

    #[test]
    fn sanitize_new_issue_title_and_comment_are_fingerprinted_not_stored() {
        let kwargs: Map<String, Value> = serde_json::from_value(json!({
            "issue_id": "bsc#1", "title": "SECRET-TITLE", "comment": "SECRET-NOTE",
            "template": "SUSE:Maintenance:1:1",
        }))
        .expect("object");
        let args = sanitize_args("report_new_issue_write", &kwargs);
        let raw = serde_json::to_string(&args).expect("serialisable");
        assert!(!raw.contains("SECRET"), "payload fingerprinted: {raw}");
        for key in ["title", "comment"] {
            assert_eq!(args[key]["sha256"].as_str().expect("hex").len(), 64);
        }
        assert_eq!(args["issue_id"], json!("bsc#1"));
    }

    #[test]
    fn sanitize_small_payloads_are_fingerprinted_too() {
        // No reconstructability threshold: even a two-byte payload that could
        // be inlined safely records only its fingerprint, so a small secret
        // cannot leak by staying under a cap.
        let kwargs: Map<String, Value> =
            serde_json::from_value(json!({"filename": "f", "content": "hi"})).expect("object");
        let args = sanitize_args("put", &kwargs);
        let raw = serde_json::to_string(&args).expect("serialisable");
        assert!(!raw.contains("\"hi\""), "no verbatim even when tiny: {raw}");
        assert_eq!(args["content"]["bytes"], json!(2));
    }

    #[test]
    fn cap_str_truncates_on_char_boundary() {
        assert_eq!(cap_str("abc"), "abc");
        let long = "é".repeat(MAX_AUDIT_STRING_LEN + 10);
        let capped = cap_str(&long);
        assert_eq!(capped.chars().count(), MAX_AUDIT_STRING_LEN);
        // Anti-vacuity: the fixture really exceeds the cap.
        assert!(long.chars().count() > MAX_AUDIT_STRING_LEN);
    }

    #[test]
    fn sanitize_long_strings_cap_in_record_only() {
        let long = "x".repeat(MAX_AUDIT_STRING_LEN + 5);
        let kwargs: Map<String, Value> =
            serde_json::from_value(json!({"note": long})).expect("object");
        let args = sanitize_args("run", &kwargs);
        assert_eq!(
            args["note"].as_str().expect("string").chars().count(),
            MAX_AUDIT_STRING_LEN
        );
    }

    #[test]
    fn sanitize_oversize_array_reduces_to_len() {
        let big: Vec<Value> = (0..MAX_AUDIT_ARRAY_LEN + 1).map(|i| json!(i)).collect();
        let reduced = sanitize_value(Value::Array(big));
        assert_eq!(reduced, json!({"_len": MAX_AUDIT_ARRAY_LEN + 1}));
    }

    #[test]
    fn sanitize_oversize_object_reduces_to_len() {
        let mut map = Map::new();
        for i in 0..MAX_AUDIT_OBJECT_KEYS + 1 {
            map.insert(format!("k{i}"), json!(i));
        }
        assert_eq!(
            sanitize_value(Value::Object(map)),
            json!({"_len": MAX_AUDIT_OBJECT_KEYS + 1})
        );
    }

    #[test]
    fn sanitize_overlong_keys_relocate() {
        let overlong = "k".repeat(MAX_AUDIT_STRING_LEN + 1);
        let mut map = Map::new();
        map.insert(overlong.clone(), json!("v"));
        map.insert("ok".to_owned(), json!(1));
        let out = sanitize_value(Value::Object(map));
        assert_eq!(out["ok"], json!(1));
        assert!(out.get(&overlong).is_none(), "overlong key removed");
        let relocated = out["_overlong_keys"].as_array().expect("relocated");
        assert_eq!(relocated.len(), 1);
        assert_eq!(
            relocated[0].as_str().expect("name").chars().count(),
            MAX_AUDIT_STRING_LEN
        );
    }

    #[test]
    fn next_seq_is_monotonic() {
        let a = next_seq();
        let b = next_seq();
        assert!(b > a, "seq must increase: {a} -> {b}");
    }

    #[tokio::test]
    async fn async_wrappers_write_and_read_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("audit.jsonl");
        let sink = AuditLog::new(path.clone(), 0);
        sink.check_writable_async().await.expect("writable");
        sink.append_async(json!({"v": 1, "tool": "whoami"}))
            .await
            .expect("append");
        let lines = read_lines(&path);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["tool"], json!("whoami"));
    }

    #[tokio::test]
    async fn async_wrappers_surface_sink_errors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sink = AuditLog::new(dir.path().to_path_buf(), 0);
        assert!(
            sink.check_writable_async().await.is_err(),
            "the probe must fail on a directory"
        );
        assert!(
            sink.append_async(json!({"v": 1})).await.is_err(),
            "append must fail on a directory"
        );
    }
}
