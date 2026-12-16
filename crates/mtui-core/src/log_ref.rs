//! Expanding `{{log:<host>:<n>[:<trim>]}}` references to the command protocol.
//!
//! A reference names one entry of a host's protocol by the 1-based number
//! `show_log` prints next to it (`log:<host>:<n>`, the same number its
//! `--offset` counts). [`Session::expand_log_refs`] replaces each reference in
//! the comment fields of a JSON value with a fenced block holding the entry as
//! recorded: the host, `$ <command>`, stdout, stderr, the exit code, the
//! runtime, the start time and a seal over the rest. Any reference that does
//! not resolve, or that stands anywhere but
//! in a comment field, fails the whole expansion, so a caller writes either
//! every block or nothing. A string equal to the one stored at its place
//! (array items carrying an `id` are paired by it) is not the writer's text:
//! it is kept as it is, neither judged nor expanded, unless the caller hands
//! in a whole written value ([`Session::expand_written_log_refs`]). A C0
//! control other than tab, newline and carriage return shows as `\xNN`.
//!
//! `{{file:<host>:<path>[:upload=<k>]}}` expands, the same way, to the
//! content `put` recorded for upload `k` of `path` to `host` (by default
//! its last), with the content's sha256 and a seal.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;

use mtui_types::enums::TargetState;
use mtui_types::hostlog::{CommandLog, HostLog, UploadContent};
use mtui_types::report_document::lint::{file_body, sealed, split_seal};
use mtui_types::report_document::{control, policy};
use serde_json::Value;

use crate::commands::support::one_line;
use crate::session::{ReportAccess, Session};

/// What opens a reference; text holding it is read as one.
const OPEN: &str = policy::LOG_REF_OPEN;
const FILE_OPEN: &str = policy::FILE_REF_OPEN;
const CLOSE: &str = "}}";
/// Per host, the logs a quoted block may come from; `true` marks a kept one.
pub(crate) type ProtocolLogs = BTreeMap<String, Vec<(Arc<HostLog>, bool)>>;

/// How much of a malformed reference an error quotes.
const QUOTE_LIMIT: usize = 80;

/// `text` from the writer, as an error quotes it.
fn quote(text: &str) -> String {
    one_line(text, Some(QUOTE_LIMIT))
}

/// Why a reference could not be expanded; every variant names the reference.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LogRefError {
    /// Text opens a reference but is not one.
    #[error(
        "malformed log reference {text}: expected {{{{log:<host>:<n>}}}}, optionally with \
         :lines=<a>-<b>, :head=<n> or :tail=<n>"
    )]
    Malformed {
        /// The offending text, one line and bounded.
        text: String,
    },
    /// Text opens a file reference but is not one.
    #[error(
        "malformed file reference {text}: expected {{{{file:<host>:<absolute path>}}}}, \
         optionally with :upload=<k>"
    )]
    MalformedFile {
        /// The offending text, one line and bounded.
        text: String,
    },
    /// The file reference holds whitespace or a brace, which no reference can.
    #[error("file reference {text}: a path holding whitespace or braces cannot be referenced")]
    UnreferenceablePath {
        /// The offending text, one line and bounded.
        text: String,
    },
    /// The host's log records no upload to the path.
    #[error(
        "file reference {reference}: nothing was uploaded to {path} on {host} in this session \
         (uploads over 8 MiB are not recorded)"
    )]
    NotUploaded {
        /// The reference as written, one line and bounded.
        reference: String,
        /// The path it names, one line and bounded.
        path: String,
        /// The host it names, one line and bounded.
        host: String,
    },
    /// `upload=` is past the path's last recorded upload.
    #[error("file reference {reference}: {path} was uploaded to {host} {total} time(s)")]
    UploadOutOfRange {
        /// The reference as written, one line and bounded.
        reference: String,
        /// The path it names, one line and bounded.
        path: String,
        /// The host it names, one line and bounded.
        host: String,
        /// How many uploads to the path the host's log records.
        total: usize,
    },
    /// The upload's content was not recorded.
    #[error(
        "file reference {reference}: upload {upload} of {path} to {host} recorded no content: {why}"
    )]
    NotRecorded {
        /// The reference as written, one line and bounded.
        reference: String,
        /// Which upload of the path.
        upload: usize,
        /// The path it names, one line and bounded.
        path: String,
        /// The host it names, one line and bounded.
        host: String,
        /// Why no content was kept.
        why: &'static str,
    },
    /// The host has no protocol in the template written to.
    #[error("log reference {reference}: host {host} has no command log in {rrid}")]
    UnknownHost {
        /// The reference as written, one line and bounded.
        reference: String,
        /// The host it names, one line and bounded.
        host: String,
        /// The template written to.
        rrid: String,
    },
    /// The host is attached but disabled, so `show_log` does not list it.
    #[error("log reference {reference}: host {host} is disabled")]
    Disabled {
        /// The reference as written, one line and bounded.
        reference: String,
        /// The host it names, one line and bounded.
        host: String,
    },
    /// The entry number is past the end of the host's protocol.
    #[error("log reference {reference}: {host} has {total} log entries")]
    OutOfRange {
        /// The reference as written, one line and bounded.
        reference: String,
        /// The host it names, one line and bounded.
        host: String,
        /// How many entries the host's log holds.
        total: usize,
    },
    /// `lines=` starts past the end of the entry's stdout.
    #[error("log reference {reference}: stdout has {total} lines")]
    LinesOutOfRange {
        /// The reference as written, one line and bounded.
        reference: String,
        /// How many stdout lines the entry holds.
        total: usize,
    },
    /// The kept stdout holds `{{log:` or `{{file:` itself, which a later
    /// write would read as a reference.
    #[error(
        "log reference {reference}: the entry's stdout contains `{{{{log:` or `{{{{file:`, \
         which a later write would read as a reference; cut it out with lines=, head= or tail="
    )]
    SelfReferencing {
        /// The reference as written, one line and bounded.
        reference: String,
    },
    /// The command, stderr or an upload's content holds `{{log:` or
    /// `{{file:`; a trim cuts stdout only.
    #[error(
        "log reference {reference}: the entry's {part} contains `{{{{log:` or `{{{{file:`, \
         which a later write would read as a reference, so the entry cannot be quoted"
    )]
    Unquotable {
        /// The reference as written, one line and bounded.
        reference: String,
        /// `command`, `stderr` or `content`.
        part: &'static str,
    },
    /// An object key holds `{{log:`; only comment fields are expanded.
    #[error("object key {key} contains `{{{{log:`; references are expanded in comment fields only")]
    KeyReference {
        /// The key, one line and bounded.
        key: String,
    },
    /// A reference stands in a field that is not free text.
    #[error(
        "{pointer} contains `{{{{log:`; references are expanded in comment fields only, \
         as a title, a name or a fixed word is one line"
    )]
    NotQuotable {
        /// Where the reference stands, one line and bounded.
        pointer: String,
    },
    /// The entry records no command: a disabled host's placeholder.
    #[error("log reference {reference}: the entry records no command, so nothing was run")]
    NothingRun {
        /// The reference as written, one line and bounded.
        reference: String,
    },
    /// The expanded blocks exceed the write's byte budget.
    #[error(
        "log reference {reference}: the expanded blocks reach {size} bytes, above the \
         {budget}-byte budget ([mcp] max_input_bytes); trim the entry with lines=, head= or tail="
    )]
    TooLarge {
        /// The reference that crossed the budget, one line and bounded.
        reference: String,
        /// The bytes the blocks add up to with it.
        size: usize,
        /// The budget.
        budget: usize,
    },
    /// The template written to could not be reached.
    #[error("log reference {reference}: template {rrid} is {access}{}", unresolved(*.access))]
    Access {
        /// The first reference written.
        reference: String,
        /// The template written to.
        rrid: String,
        /// Why it could not be reached.
        access: ReportAccess,
    },
}

fn unresolved(access: ReportAccess) -> &'static str {
    match access {
        ReportAccess::NotLoaded => ", so none of its logs resolve",
        ReportAccess::Busy => "",
    }
}

/// Which part of an entry's stdout a reference keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trim {
    /// Lines `a..=b`, 1-based.
    Lines(usize, usize),
    /// The first `n` lines.
    Head(usize),
    /// The last `n` lines.
    Tail(usize),
}

/// One parsed reference.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LogRef<'a> {
    /// The reference as written, braces included, for error messages.
    text: &'a str,
    host: &'a str,
    entry: usize,
    trim: Option<Trim>,
}

/// One parsed file reference.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileRef<'a> {
    /// The reference as written, braces included, for error messages.
    text: &'a str,
    host: &'a str,
    path: &'a str,
    upload: Option<usize>,
}

/// Parses the text between `{{file:` and `}}`; `text` is the whole
/// reference. The host is everything before the path's leading `:/`.
fn parse_file_ref<'a>(text: &'a str, inner: &'a str) -> Result<FileRef<'a>, LogRefError> {
    let malformed = || LogRefError::MalformedFile { text: quote(text) };
    let unnameable = |c: char| c.is_whitespace() || c == '{' || c == '}';
    let (rest, upload) = match inner.rsplit_once(":upload=") {
        Some((rest, k)) => (rest, Some(positive(k).ok_or_else(malformed)?)),
        None => (inner, None),
    };
    let (host, _) = rest.split_once(":/").ok_or_else(malformed)?;
    let path = &rest[host.len() + 1..];
    // Whitespace at the path's ends is a typo in the reference, not a name.
    if host.is_empty() || host.contains(unnameable) || path.trim() != path {
        return Err(malformed());
    }
    if path.contains(unnameable) {
        return Err(LogRefError::UnreferenceablePath { text: quote(text) });
    }
    Ok(FileRef {
        text,
        host,
        path,
        upload,
    })
}

/// Renders the upload `r` names in `log` as a fenced block.
fn render_file(r: &FileRef<'_>, log: &HostLog) -> Result<String, LogRefError> {
    let uploads: Vec<_> = log.uploads_of(r.path).collect();
    if uploads.is_empty() {
        return Err(LogRefError::NotUploaded {
            reference: quote(r.text),
            path: quote(r.path),
            host: quote(r.host),
        });
    }
    let k = r.upload.unwrap_or(uploads.len());
    let Some(upload) = uploads.get(k - 1) else {
        return Err(LogRefError::UploadOutOfRange {
            reference: quote(r.text),
            path: quote(r.path),
            host: quote(r.host),
            total: uploads.len(),
        });
    };
    let why = match &upload.content {
        UploadContent::Text(text) if policy::find_ref_open(text).is_some() => {
            return Err(LogRefError::Unquotable {
                reference: quote(r.text),
                part: "content",
            });
        }
        UploadContent::Text(text) => {
            let body = file_body(r.host, &control::render(r.path), k, text, &upload.sha256);
            let fence = "`".repeat(longest_backtick_run(&body).max(2) + 1);
            return Ok(format!("{fence}text\n{body}{fence}"));
        }
        UploadContent::Binary => {
            "it is not text (not UTF-8, or a control character other than tab and newline)"
        }
        UploadContent::TooLarge => "it is text over 256 KiB",
        UploadContent::Credentials => "it holds a URL with credentials, which no log keeps",
    };
    Err(LogRefError::NotRecorded {
        reference: quote(r.text),
        upload: k,
        path: quote(r.path),
        host: quote(r.host),
        why,
    })
}

/// A strictly positive decimal with no sign (`str::parse` would take `+1`).
fn positive(text: &str) -> Option<usize> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok().filter(|n| *n > 0)
}

fn parse_trim(text: &str) -> Option<Trim> {
    let (key, value) = text.split_once('=')?;
    match key {
        "lines" => {
            let (a, b) = value.split_once('-')?;
            let (a, b) = (positive(a)?, positive(b)?);
            (a <= b).then_some(Trim::Lines(a, b))
        }
        "head" => positive(value).map(Trim::Head),
        "tail" => positive(value).map(Trim::Tail),
        _ => None,
    }
}

/// Parses the text between `{{log:` and `}}`; `text` is the whole reference.
/// The host is everything before the entry number, so it may hold `:`.
fn parse_ref<'a>(text: &'a str, inner: &'a str) -> Result<LogRef<'a>, LogRefError> {
    let malformed = || LogRefError::Malformed {
        text: one_line(text, Some(QUOTE_LIMIT)),
    };
    if inner.contains(|c: char| c.is_whitespace() || c == '{' || c == '}') {
        return Err(malformed());
    }
    let (rest, trim) = match inner.rsplit_once(':') {
        Some((rest, trim)) if trim.contains('=') => {
            (rest, Some(parse_trim(trim).ok_or_else(malformed)?))
        }
        _ => (inner, None),
    };
    let (host, entry) = rest.rsplit_once(':').ok_or_else(malformed)?;
    let entry = positive(entry).ok_or_else(malformed)?;
    if host.is_empty() {
        return Err(malformed());
    }
    Ok(LogRef {
        text,
        host,
        entry,
        trim,
    })
}

/// The kept stdout plus a marker line wherever lines were cut.
fn trimmed(stdout: &str, trim: Option<Trim>, reference: &str) -> Result<String, LogRefError> {
    let Some(trim) = trim else {
        return Ok(stdout.to_owned());
    };
    let lines: Vec<&str> = stdout.split_inclusive('\n').collect();
    let total = lines.len();
    let (start, end) = match trim {
        Trim::Lines(a, _) if a > total => {
            return Err(LogRefError::LinesOutOfRange {
                reference: quote(reference),
                total,
            });
        }
        Trim::Lines(a, b) => (a - 1, b.min(total)),
        Trim::Head(n) => (0, n.min(total)),
        Trim::Tail(n) => (total.saturating_sub(n), total),
    };
    let mut out = String::new();
    let marker = |out: &mut String, cut: usize| {
        if cut > 0 {
            let noun = if cut == 1 { "line" } else { "lines" };
            let _ = writeln!(out, "[... {cut} {noun} cut by mtui ...]");
        }
    };
    marker(&mut out, start);
    for line in &lines[start..end] {
        out.push_str(line);
    }
    if end > start && !out.ends_with('\n') {
        out.push('\n');
    }
    marker(&mut out, total - end);
    Ok(out)
}

/// Appends `text` and a newline unless `text` is empty or already ends in one.
fn push_block_text(body: &mut String, text: &str) {
    body.push_str(text);
    if !text.is_empty() && !text.ends_with('\n') {
        body.push('\n');
    }
}

/// The longest run of backticks in `text`.
fn longest_backtick_run(text: &str) -> usize {
    text.split(|c| c != '`').map(str::len).max().unwrap_or(0)
}

/// Renders `entry` as a fenced block; the fence is longer than any backtick
/// run inside, so the content cannot close it.
fn render(r: &LogRef<'_>, entry: &CommandLog) -> Result<String, LogRefError> {
    let body = block_body(r, entry)?;
    let fence = "`".repeat(longest_backtick_run(&body).max(2) + 1);
    Ok(format!("{fence}text\n{body}{fence}"))
}

/// The text between the fences of `entry`'s block, sealed.
fn block_body(r: &LogRef<'_>, entry: &CommandLog) -> Result<String, LogRefError> {
    unsealed_body(r, entry).map(|b| sealed(&b))
}

/// [`block_body`] before its seal.
fn unsealed_body(r: &LogRef<'_>, entry: &CommandLog) -> Result<String, LogRefError> {
    if entry.command.is_empty() {
        return Err(LogRefError::NothingRun {
            reference: quote(r.text),
        });
    }
    for (part, text) in [("command", &entry.command), ("stderr", &entry.stderr)] {
        if policy::find_ref_open(text).is_some() {
            return Err(LogRefError::Unquotable {
                reference: quote(r.text),
                part,
            });
        }
    }
    let stdout = trimmed(&entry.stdout, r.trim, r.text)?;
    if policy::find_ref_open(&stdout).is_some() {
        return Err(LogRefError::SelfReferencing {
            reference: quote(r.text),
        });
    }
    let stdout = control::render(&stdout);
    let stderr = control::render(&entry.stderr);
    let mut body = format!(
        "{} (log:{}:{})\n$ {}\n",
        r.host,
        r.host,
        r.entry,
        control::render(&entry.command)
    );
    push_block_text(&mut body, &stdout);
    if !stderr.is_empty() {
        body.push_str("[stderr]\n");
        push_block_text(&mut body, &stderr);
    }
    let mut footer = if entry.exitcode < 0 {
        format!("[no exit code recorded, runtime {} s", entry.runtime)
    } else {
        format!("[exit code {}, runtime {} s", entry.exitcode, entry.runtime)
    };
    if let Some(at) = entry.started_utc() {
        let _ = write!(footer, ", started {at}");
    }
    if entry.timed_out {
        footer.push_str(", timed out");
    }
    if entry.truncated {
        footer.push_str(", output capped by mtui's capture limit");
    }
    footer.push_str("]\n");
    body.push_str(&footer);
    Ok(body)
}

/// How a quoted block stands against the protocol entry its header names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Quote {
    /// The block is the entry, whole or trimmed as a reference trims it.
    Matches,
    /// Same command, but the output, exit code, runtime or start time differ.
    Differs,
    /// The entry holds another command: written from another protocol.
    OtherCommand,
    /// The entry records no command, so no reference can have written it.
    NothingRun,
}

/// The cut count of a `[... <n> lines cut by mtui ...]` marker line.
fn cut_marker(line: &str) -> Option<usize> {
    let n = line
        .strip_prefix("[... ")?
        .strip_suffix(" cut by mtui ...]")?;
    let n = n
        .strip_suffix(" lines")
        .or_else(|| n.strip_suffix(" line"))?;
    positive(n)
}

/// Whether `body` is `entry`'s block as some trim renders it; the trims tried
/// are the ones the block's own cut markers describe.
pub(crate) fn compare_quote(host: &str, n: usize, body: &str, entry: &CommandLog) -> Quote {
    if entry.command.is_empty() {
        return Quote::NothingRun;
    }
    let head = format!(
        "{host} (log:{host}:{n})\n$ {}\n",
        control::render(&entry.command)
    );
    let (body, _) = split_seal(body);
    let Some(rest) = body.strip_prefix(&head) else {
        return Quote::OtherCommand;
    };
    let matches = quote_trims(rest, entry).into_iter().any(|trim| {
        let r = LogRef {
            text: "",
            host,
            entry: n,
            trim,
        };
        unsealed_body(&r, entry)
            .is_ok_and(|b| b == body || unstamped(&b, entry).is_some_and(|u| u == body))
    });
    if matches {
        Quote::Matches
    } else {
        Quote::Differs
    }
}

/// `block` as written before entries carried a start time, so such a block still matches.
fn unstamped(block: &str, entry: &CommandLog) -> Option<String> {
    let stamp = format!(", started {}", entry.started_utc()?);
    let at = block.rfind(&stamp)?;
    Some(format!("{}{}", &block[..at], &block[at + stamp.len()..]))
}

/// The trims `rest`, a block's text after its `$` line, can have been
/// rendered with: a cut marker can only open the stdout or close it, so at
/// most four.
fn quote_trims(rest: &str, entry: &CommandLog) -> Vec<Option<Trim>> {
    let total = entry.stdout.split_inclusive('\n').count();
    let lead = rest.lines().next().and_then(cut_marker).unwrap_or(0);
    let footer = rest.trim_end_matches('\n').rfind('\n').map_or(0, |i| i + 1);
    let mut stdout = &rest[..footer];
    if !entry.stderr.is_empty() {
        let mut stderr = String::from("[stderr]\n");
        push_block_text(&mut stderr, &control::render(&entry.stderr));
        stdout = stdout.strip_suffix(stderr.as_str()).unwrap_or(stdout);
    }
    let tail = stdout.lines().next_back().and_then(cut_marker).unwrap_or(0);
    let mut trims = vec![None];
    for (start, end) in [(lead, 0), (0, tail), (lead, tail)] {
        if (start, end) != (0, 0) && start + end < total {
            trims.push(Some(Trim::Lines(start + 1, total - end)));
        }
    }
    trims
}

/// Expands every reference in `text`, scanning the input only, so expanded
/// output is never read again. `None` when `text` holds no reference.
fn expand_text<'l>(
    text: &str,
    lookup: &dyn Fn(&str, &str) -> Result<&'l HostLog, LogRefError>,
    budget: &mut Budget,
) -> Result<Option<String>, LogRefError> {
    if policy::find_ref_open(text).is_none() {
        return Ok(None);
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = policy::find_ref_open(rest) {
        let (before, tail) = rest.split_at(at);
        out.push_str(before);
        let file = tail.starts_with(FILE_OPEN);
        let open = if file { FILE_OPEN } else { OPEN };
        let Some(close) = tail[open.len()..].find(CLOSE) else {
            let text = one_line(tail, Some(QUOTE_LIMIT));
            return Err(if file {
                LogRefError::MalformedFile { text }
            } else {
                LogRefError::Malformed { text }
            });
        };
        let end = open.len() + close + CLOSE.len();
        let (whole, inner) = (&tail[..end], &tail[open.len()..open.len() + close]);
        let block = if file {
            let r = parse_file_ref(whole, inner)?;
            render_file(&r, lookup(r.host, r.text)?)?
        } else {
            let r = parse_ref(whole, inner)?;
            let log = lookup(r.host, r.text)?;
            let entry = log
                .get(r.entry - 1)
                .ok_or_else(|| LogRefError::OutOfRange {
                    reference: quote(r.text),
                    host: quote(r.host),
                    total: log.len(),
                })?;
            render(&r, entry)?
        };
        budget.spend(block.len(), whole)?;
        // A fence only opens and closes at the start of a line.
        if !(out.is_empty() || out.ends_with('\n')) {
            out.push('\n');
        }
        out.push_str(&block);
        rest = &tail[end..];
        if !(rest.is_empty() || rest.starts_with('\n')) {
            out.push('\n');
        }
    }
    out.push_str(rest);
    Ok(Some(out))
}

/// The bytes the blocks of one write may add up to; `0` disables it.
struct Budget {
    limit: usize,
    spent: usize,
}

impl Budget {
    fn spend(&mut self, bytes: usize, reference: &str) -> Result<(), LogRefError> {
        self.spent = self.spent.saturating_add(bytes);
        if self.limit != 0 && self.spent > self.limit {
            return Err(LogRefError::TooLarge {
                reference: quote(reference),
                size: self.spent,
                budget: self.limit,
            });
        }
        Ok(())
    }
}

/// Whether `text` comes back as `stored` holds it.
fn unchanged(text: &str, stored: Option<&Value>) -> bool {
    stored.and_then(Value::as_str) == Some(text)
}

/// Expands the references in every changed string of `value`, in document
/// order; [`first_reference`] has already refused one outside a comment field.
fn expand_value<'l>(
    value: &mut Value,
    stored: Option<&Value>,
    lookup: &dyn Fn(&str, &str) -> Result<&'l HostLog, LogRefError>,
    budget: &mut Budget,
) -> Result<(), LogRefError> {
    match value {
        Value::String(text) => {
            if unchanged(text, stored) {
                return Ok(());
            }
            if let Some(expanded) = expand_text(text, lookup, budget)? {
                *text = expanded;
            }
        }
        Value::Array(items) => {
            for (i, item) in items.iter_mut().enumerate() {
                let stored = policy::stored_item(item, i, stored);
                expand_value(item, stored, lookup, budget)?;
            }
        }
        Value::Object(map) => {
            for (key, item) in map.iter_mut() {
                expand_value(item, stored.and_then(|s| s.get(key)), lookup, budget)?;
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
    Ok(())
}

/// The first reference in the changed strings of `value`, which sits at
/// `pointer` and was stored as `stored`, quoted for an error, after checking
/// that every such reference stands in a comment field and no object key
/// holds one.
fn first_reference(
    value: &Value,
    stored: Option<&Value>,
    pointer: &str,
) -> Result<Option<String>, LogRefError> {
    match value {
        Value::String(text) => {
            let Some(at) = policy::find_ref_open(text).filter(|_| !unchanged(text, stored)) else {
                return Ok(None);
            };
            if !policy::quotes_log(pointer) {
                return Err(LogRefError::NotQuotable {
                    pointer: one_line(pointer, Some(QUOTE_LIMIT)),
                });
            }
            let tail = &text[at..];
            let end = tail.find(CLOSE).map_or(tail.len(), |c| c + CLOSE.len());
            Ok(Some(one_line(&tail[..end], Some(QUOTE_LIMIT))))
        }
        Value::Array(items) => {
            let mut first = None;
            for (i, item) in items.iter().enumerate() {
                let found = first_reference(
                    item,
                    policy::stored_item(item, i, stored),
                    &format!("{pointer}/{i}"),
                )?;
                first = first.or(found);
            }
            Ok(first)
        }
        Value::Object(map) => {
            if let Some(key) = map.keys().find(|key| policy::find_ref_open(key).is_some()) {
                return Err(LogRefError::KeyReference {
                    key: one_line(key, Some(QUOTE_LIMIT)),
                });
            }
            let mut first = None;
            for (key, item) in map {
                let token = key.replace('~', "~0").replace('/', "~1");
                let found = first_reference(
                    item,
                    stored.and_then(|s| s.get(key)),
                    &format!("{pointer}/{token}"),
                )?;
                first = first.or(found);
            }
            Ok(first)
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => Ok(None),
    }
}

impl Session {
    /// Every log a quoted block of template `rrid` may come from, per host:
    /// an attached host's live log first (a disabled host's too), then the
    /// host's kept logs newest first, each flagged `true`.
    ///
    /// # Errors
    /// [`ReportAccess`] when the template cannot be reached.
    pub(crate) fn protocol_logs(&self, rrid: &str) -> Result<ProtocolLogs, ReportAccess> {
        self.with_report(rrid, |report| {
            let targets = &report.base().targets;
            let mut logs: ProtocolLogs = targets
                .names()
                .into_iter()
                .filter_map(|h| {
                    let live = Arc::new(targets.get(&h)?.out().clone());
                    Some((h, vec![(live, false)]))
                })
                .collect();
            for host in self.detached_hosts(rrid) {
                let kept = self.kept_logs(rrid, &host).into_iter().map(|l| (l, true));
                logs.entry(host).or_default().extend(kept);
            }
            logs
        })
    }

    /// Replaces every `{{log:<host>:<n>[:<trim>]}}` in the strings of `value`
    /// with the fenced protocol entry of `<host>` in template `rrid`. `value`
    /// is written at the document pointer `base`, and a reference may stand
    /// only in a comment field ([`policy::quotes_log`]). A string equal to
    /// the one the loaded document holds at its pointer is left untouched.
    ///
    /// Hosts resolve as `show_log` reads them: an attached host from its live
    /// log (a disabled one is refused), a removed one from its retained log.
    /// `max_bytes` bounds the bytes all blocks add up to (`0`: unbounded).
    ///
    /// # Errors
    /// [`LogRefError`] for the first reference that does not resolve, for
    /// one outside a comment field, or for an object key holding one; `value`
    /// is then dropped, so nothing half-expanded can be written.
    pub fn expand_log_refs(
        &self,
        rrid: &str,
        base: &str,
        value: Value,
        max_bytes: usize,
    ) -> Result<Value, LogRefError> {
        self.expand(rrid, base, value, max_bytes, true)
    }

    /// [`Session::expand_log_refs`] for a `value` that is the writer's text
    /// as a whole, such as the one field a field write names: every string
    /// is judged and expanded, even one equal to the stored text.
    ///
    /// # Errors
    /// As [`Session::expand_log_refs`].
    pub fn expand_written_log_refs(
        &self,
        rrid: &str,
        base: &str,
        value: Value,
        max_bytes: usize,
    ) -> Result<Value, LogRefError> {
        self.expand(rrid, base, value, max_bytes, false)
    }

    fn expand(
        &self,
        rrid: &str,
        base: &str,
        mut value: Value,
        max_bytes: usize,
        keep_stored: bool,
    ) -> Result<Value, LogRefError> {
        if policy::log_placeholder(&value, None, base).is_none() {
            return Ok(value);
        }
        // An unreachable report leaves `stored` empty; the access error follows.
        let stored = keep_stored
            .then(|| {
                self.with_report(rrid, |report| {
                    let document = serde_json::to_value(report.base().document.as_ref()?).ok()?;
                    document.pointer(base).cloned()
                })
                .ok()
                .flatten()
            })
            .flatten();
        let Some(first) = first_reference(&value, stored.as_ref(), base)? else {
            return Ok(value);
        };
        let mut budget = Budget {
            limit: max_bytes,
            spent: 0,
        };
        self.with_report(rrid, |report| {
            let targets = &report.base().targets;
            let retained: BTreeMap<String, Arc<HostLog>> = self
                .detached_hosts(rrid)
                .into_iter()
                .filter(|host| !targets.contains(host))
                .filter_map(|host| self.detached_log(rrid, &host).map(|log| (host, log)))
                .collect();
            let lookup = |host: &str, text: &str| -> Result<&HostLog, LogRefError> {
                if let Some(target) = targets.get(host) {
                    if target.state() == TargetState::Disabled {
                        return Err(LogRefError::Disabled {
                            reference: quote(text),
                            host: quote(host),
                        });
                    }
                    Ok(target.out())
                } else if let Some(log) = retained.get(host) {
                    Ok(log)
                } else {
                    Err(LogRefError::UnknownHost {
                        reference: quote(text),
                        host: quote(host),
                        rrid: rrid.to_owned(),
                    })
                }
            };
            expand_value(&mut value, stored.as_ref(), &lookup, &mut budget)
        })
        .map_err(|access| LogRefError::Access {
            reference: first,
            rrid: rrid.to_owned(),
            access,
        })??;
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::Command as _;
    use crate::commands::testkit::{fake_report, matches, session_with_targets};
    use crate::commands::{RemoveHost, Unload};
    use mtui_hosts::{MockConnection, Target};
    use serde_json::json;

    const RRID: &str = "SUSE:Maintenance:1:1";

    fn target(host: &str, entries: &[(&str, &str, &str, i16)]) -> Target {
        let conn = entries
            .iter()
            .fold(MockConnection::new(host), |c, (cmd, out, err, code)| {
                c.with_response(*cmd, CommandLog::new(*cmd, *out, *err, *code, 4))
            });
        Target::with_connection(host, TargetState::Enabled, Box::new(conn))
    }

    /// `h1` ran `a` then `b`; `h2` ran `b` with other output.
    async fn session() -> Session {
        let (mut session, _buf) = session_with_targets(
            RRID,
            vec![
                target(
                    "h1",
                    &[("a", "a-out\n", "", 0), ("b", "1\n2\n3\n4\n5", "oops\n", 7)],
                ),
                target("h2", &[("b", "other\n", "", 0)]),
            ],
        );
        session.targets_mut().run("a").await;
        session.targets_mut().run("b").await;
        session
    }

    fn expand(session: &Session, text: &str) -> Result<String, LogRefError> {
        session
            .expand_log_refs(RRID, "/comment", json!(text), 0)
            .map(|v| v.as_str().unwrap().to_owned())
    }

    #[test]
    fn parse_accepts_the_grammar_and_a_host_with_colons() {
        let r = parse_ref("x", "fe80::1:12:tail=3").unwrap();
        assert_eq!(
            (r.host, r.entry, r.trim),
            ("fe80::1", 12, Some(Trim::Tail(3)))
        );
        let r = parse_ref("x", "h1:2:lines=4-9").unwrap();
        assert_eq!(
            (r.host, r.entry, r.trim),
            ("h1", 2, Some(Trim::Lines(4, 9)))
        );
        let r = parse_ref("x", "h1:2:head=1").unwrap();
        assert_eq!(r.trim, Some(Trim::Head(1)));
        assert_eq!(parse_ref("x", "h1:2").unwrap().trim, None);
    }

    #[test]
    fn parse_refuses_every_malformed_reference() {
        for inner in [
            "h1",
            ":1",
            "h1:0",
            "h1:+1",
            "h1:x",
            "h 1:1",
            "h1:1:tail=0",
            "h1:1:tail=",
            "h1:1:lines=3-2",
            "h1:1:lines=0-2",
            "h1:1:lines=3",
            "h1:1:bogus=1",
        ] {
            assert!(
                matches!(parse_ref("x", inner), Err(LogRefError::Malformed { .. })),
                "{inner}"
            );
        }
    }

    #[tokio::test]
    async fn an_entry_expands_verbatim_with_its_exit_code() {
        let session = session().await;
        assert_eq!(
            expand(&session, "see {{log:h1:2}} and {{log:h2:2}}").unwrap(),
            "see \n```text\nh1 (log:h1:2)\n$ b\n1\n2\n3\n4\n5\n[stderr]\noops\n\
             [exit code 7, runtime 4 s, seal 6d91aa13397cf200]\n```\n and \n```text\n\
             h2 (log:h2:2)\n$ b\nother\n[exit code 0, runtime 4 s, seal d7b5c4909ef1216e]\n```"
        );
    }

    #[tokio::test]
    async fn trims_cut_stdout_and_say_how_much() {
        let session = session().await;
        let block = |kept: &str| {
            let body =
                format!("h1 (log:h1:2)\n$ b\n{kept}[stderr]\noops\n[exit code 7, runtime 4 s]\n");
            format!("```text\n{}```", sealed(&body))
        };
        assert_eq!(
            expand(&session, "{{log:h1:2:tail=2}}").unwrap(),
            block("[... 3 lines cut by mtui ...]\n4\n5\n")
        );
        assert_eq!(
            expand(&session, "{{log:h1:2:head=1}}").unwrap(),
            block("1\n[... 4 lines cut by mtui ...]\n")
        );
        assert_eq!(
            expand(&session, "{{log:h1:2:lines=2-2}}").unwrap(),
            block("[... 1 line cut by mtui ...]\n2\n[... 3 lines cut by mtui ...]\n")
        );
        assert_eq!(
            expand(&session, "{{log:h1:2:lines=4-99}}").unwrap(),
            block("[... 3 lines cut by mtui ...]\n4\n5\n")
        );
        assert_eq!(
            expand(&session, "{{log:h1:2:tail=99}}").unwrap(),
            block("1\n2\n3\n4\n5\n")
        );
        assert!(matches!(
            expand(&session, "{{log:h1:2:lines=6-7}}"),
            Err(LogRefError::LinesOutOfRange { total: 5, .. })
        ));
    }

    #[tokio::test]
    async fn unresolvable_references_name_themselves() {
        let mut session = session().await;
        session
            .templates
            .add(fake_report("SUSE:Maintenance:2:2", &["h9"], ""));
        let err = |text: &str| expand(&session, text).unwrap_err();
        assert!(
            matches!(err("{{log:h9:1}}"), LogRefError::UnknownHost { host, .. } if host == "h9")
        );
        assert!(matches!(
            err("{{log:h1:3}}"),
            LogRefError::OutOfRange { total: 2, .. }
        ));
        assert!(
            matches!(err("ok {{log:h1:1"), LogRefError::Malformed { text } if text == "{{log:h1:1")
        );
        assert!(matches!(
            err("{{log:h1:1}} {{log:h1:x}}"),
            LogRefError::Malformed { .. }
        ));
        assert!(err("{{log:h1:3}}").to_string().contains("{{log:h1:3}}"));

        session
            .targets_mut()
            .get_mut("h2")
            .unwrap()
            .set_state(TargetState::Disabled);
        assert!(matches!(
            expand(&session, "{{log:h2:1}}"),
            Err(LogRefError::Disabled { .. })
        ));
    }

    /// Every refusal that names an attached host quotes it, and the reference,
    /// as one bounded line.
    #[tokio::test]
    async fn refusals_quote_a_hostile_host_on_one_bounded_line() {
        let esc = "h\u{1b}[2J1";
        let long = "h".repeat(5000);
        let entries = [
            ("a", "1\n2\n", "", 0),
            ("x {{log:", "", "", 0),
            ("c", "{{log:\n", "", 0),
        ];
        let (mut session, _buf) =
            session_with_targets(RRID, vec![target(esc, &entries), target(&long, &entries)]);
        for (cmd, ..) in entries {
            session.targets_mut().run(cmd).await;
        }
        let mut leaked = Vec::new();
        for host in [esc, long.as_str()] {
            for (text, variant) in [
                (format!("{{{{log:{host}:9}}}}"), "OutOfRange"),
                (format!("{{{{log:{host}:1:lines=5-6}}}}"), "LinesOutOfRange"),
                (format!("{{{{log:{host}:2}}}}"), "Unquotable"),
                (format!("{{{{log:{host}:3}}}}"), "SelfReferencing"),
            ] {
                let msg = expand(&session, &text).unwrap_err().to_string();
                if msg.contains('\u{1b}') || msg.len() >= 400 {
                    leaked.push(variant);
                }
            }
        }
        let msg = expand(&session, &format!("{{{{log:{esc}:9}}}}"))
            .unwrap_err()
            .to_string();
        for host in [esc, long.as_str()] {
            session
                .targets_mut()
                .get_mut(host)
                .unwrap()
                .set_state(TargetState::Disabled);
            let msg = expand(&session, &format!("{{{{log:{host}:1}}}}"))
                .unwrap_err()
                .to_string();
            if msg.contains('\u{1b}') || msg.len() >= 400 {
                leaked.push("Disabled");
            }
        }
        assert!(leaked.is_empty(), "{leaked:?}");
        assert_eq!(msg, "log reference {{log:h1:9}}: h1 has 3 log entries");
        let msg = expand(&session, &format!("{{{{log:{esc}:1}}}}"))
            .unwrap_err()
            .to_string();
        assert_eq!(msg, "log reference {{log:h1:1}}: host h1 is disabled");
    }

    /// `put` of `content` as `name` to every host of `session`, through the
    /// `put` command; the remote path written.
    async fn put(session: &mut Session, name: &str, content: &[u8]) -> String {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(name);
        std::fs::write(&file, content).unwrap();
        let args = matches(&crate::commands::SftpPut, &[file.to_str().unwrap()]);
        crate::commands::SftpPut.call(session, &args).await.unwrap();
        session.metadata().target_wd(&[name]).display().to_string()
    }

    fn file_block(host: &str, path: &str, k: usize, content: &str) -> String {
        let sha = mtui_types::digest::sha256_hex(content.as_bytes());
        let body = mtui_types::report_document::lint::file_body(host, path, k, content, &sha);
        format!("```text\n{body}```")
    }

    /// Mutations caught: not recording `put`'s upload, defaulting to the
    /// first upload, numbering uploads of other paths, or expanding with a
    /// fence the content can close.
    #[tokio::test]
    async fn a_file_reference_quotes_an_upload_put_recorded() {
        let mut session = session().await;
        let path = put(&mut session, "t.sh", b"echo one\n").await;
        put(&mut session, "u.sh", b"other\n").await;
        put(&mut session, "t.sh", b"```\necho two").await;
        assert_eq!(
            expand(&session, &format!("{{{{file:h2:{path}:upload=1}}}}")).unwrap(),
            file_block("h2", &path, 1, "echo one\n")
        );
        let last = expand(
            &session,
            &format!("see {{{{file:h1:{path}}}}} and {{{{log:h1:1}}}}"),
        )
        .unwrap();
        let body = mtui_types::report_document::lint::file_body(
            "h1",
            &path,
            2,
            "```\necho two",
            &mtui_types::digest::sha256_hex(b"```\necho two"),
        );
        assert!(
            last.starts_with(&format!(
                "see \n````text\n{body}````\n and \n```text\nh1 (log:h1:1)"
            )),
            "{last}"
        );
    }

    /// Mutations caught: resolving a path never uploaded, an upload past
    /// the last, or one whose content was not recorded; and dropping the
    /// reason from the error.
    #[tokio::test]
    async fn a_file_reference_that_does_not_resolve_says_why() {
        let mut session = session().await;
        let path = put(&mut session, "t.sh", b"echo ok\n").await;
        let bin = put(&mut session, "b.bin", b"\x7fELF\0").await;
        let creds = put(&mut session, "c.sh", b"curl https://u:p@example.com/\n").await;
        let err = |text: String| expand(&session, &text).unwrap_err().to_string();
        assert_eq!(
            err(format!("{{{{file:h1:{path}x}}}}")),
            format!(
                "file reference {{{{file:h1:{path}x}}}}: nothing was uploaded to {path}x on h1 \
                 in this session (uploads over 8 MiB are not recorded)"
            )
        );
        assert_eq!(
            err(format!("{{{{file:h1:{path}:upload=2}}}}")),
            format!(
                "file reference {{{{file:h1:{path}:upload=2}}}}: {path} was uploaded to h1 1 time(s)"
            )
        );
        assert_eq!(
            err(format!("{{{{file:h1:{bin}}}}}")),
            format!(
                "file reference {{{{file:h1:{bin}}}}}: upload 1 of {bin} to h1 recorded no \
                 content: it is not text (not UTF-8, or a control character other than tab and \
                 newline)"
            )
        );
        assert!(
            err(format!("{{{{file:h1:{creds}}}}}")).ends_with(
                "recorded no content: it holds a URL with credentials, which no log keeps"
            ),
        );
        for bad in [
            "{{file:h1:tmp/t.sh}}",
            "{{file:h1:/t.sh:upload=0}}",
            "{{file::/t.sh}}",
        ] {
            assert_eq!(
                err(bad.to_owned()),
                format!(
                    "malformed file reference {bad}: expected {{{{file:<host>:<absolute path>}}}}, \
                     optionally with :upload=<k>"
                )
            );
        }
        assert!(err("{{file:h9:/t.sh}}".to_owned()).contains("host h9 has no command log"));
    }

    /// Mutations caught: refusing a path with whitespace or a brace as a
    /// malformed reference, which does not say why, or blaming the path for
    /// whitespace outside it.
    #[tokio::test]
    async fn a_file_reference_to_a_path_with_whitespace_or_braces_says_why() {
        let mut session = session().await;
        let path = put(&mut session, "ok.sh", b"echo ok\n").await;
        for bad in [
            format!("{{{{file:h1:{path} }}}}"),
            format!("{{{{file: h1:{path}}}}}"),
            format!("{{{{file:h1:{path}:upload=1 }}}}"),
            format!("{{{{file:h{{1:{path}}}}}"),
        ] {
            assert_eq!(
                expand(&session, &bad).unwrap_err().to_string(),
                format!(
                    "malformed file reference {bad}: expected {{{{file:<host>:<absolute path>}}}}, \
                     optionally with :upload=<k>"
                )
            );
        }
        for name in ["my script.sh", "x{y}.sh"] {
            let path = put(&mut session, name, b"echo ok\n").await;
            let text = format!("{{{{file:h1:{path}}}}}");
            assert_eq!(
                expand(&session, &text).unwrap_err().to_string(),
                format!(
                    "file reference {text}: a path holding whitespace or braces cannot be \
                     referenced"
                )
            );
        }
    }

    /// Mutation caught: writing the path into the header raw, control
    /// characters and all.
    #[tokio::test]
    async fn a_file_blocks_header_shows_controls_in_its_path_escaped() {
        let mut session = session().await;
        let path = put(&mut session, "a\x1b[31m.sh", b"echo ok\n").await;
        let block = expand(&session, &format!("{{{{file:h1:{path}}}}}")).unwrap();
        let shown = path.replace('\x1b', "\\x1b");
        assert_eq!(block, file_block("h1", &shown, 1, "echo ok\n"));
    }

    /// Mutations caught: letting a quoted entry carry a file reference a
    /// later write would expand.
    #[tokio::test]
    async fn an_entry_holding_a_file_reference_cannot_be_quoted_whole() {
        let (mut session, _buf) = session_with_targets(
            RRID,
            vec![target("h1", &[("c", "see {{file:h1:/x}}\n", "", 0)])],
        );
        session.targets_mut().run("c").await;
        assert!(matches!(
            expand(&session, "{{log:h1:1}}"),
            Err(LogRefError::SelfReferencing { .. })
        ));
    }

    #[tokio::test]
    async fn a_removed_hosts_upload_resolves_from_its_kept_log() {
        let mut session = session().await;
        assert_eq!(session.config.command_log_dir, None);
        let path = put(&mut session, "t.sh", b"echo ok\n").await;
        let args = matches(&RemoveHost, &["-t", "h2"]);
        RemoveHost.call(&mut session, &args).await.unwrap();
        assert_eq!(
            expand(&session, &format!("{{{{file:h2:{path}}}}}")).unwrap(),
            file_block("h2", &path, 1, "echo ok\n")
        );
    }

    #[tokio::test]
    async fn a_removed_host_resolves_until_unload() {
        let mut session = session().await;
        let args = matches(&RemoveHost, &["-t", "h2"]);
        RemoveHost.call(&mut session, &args).await.unwrap();
        assert!(!session.targets().contains("h2"));
        assert_eq!(
            expand(&session, "{{log:h2:2}}").unwrap(),
            "```text\nh2 (log:h2:2)\n$ b\nother\n[exit code 0, runtime 4 s, seal d7b5c4909ef1216e]\n```"
        );

        let args = matches(&Unload, &[RRID]);
        Unload.call(&mut session, &args).await.unwrap();
        let err = session
            .expand_log_refs(
                RRID,
                "/new_issues",
                json!([{"comment": "x"}, {"comment": "{{log:h2:1}} {{log:h1:1}}"}]),
                0,
            )
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "log reference {{log:h2:1}}: template SUSE:Maintenance:1:1 is not loaded, so none \
             of its logs resolve"
        );
    }

    #[tokio::test]
    async fn the_fence_outgrows_backticks_in_the_output() {
        let (mut session, _buf) =
            session_with_targets(RRID, vec![target("h1", &[("c", "```\n````x", "", 0)])]);
        session.targets_mut().run("c").await;
        assert_eq!(
            expand(&session, "{{log:h1:1}}").unwrap(),
            "`````text\nh1 (log:h1:1)\n$ c\n```\n````x\n\
             [exit code 0, runtime 4 s, seal 6f8b18a634ac7762]\n`````"
        );
    }

    #[tokio::test]
    async fn output_holding_a_reference_is_refused_not_reexpanded() {
        let (mut session, _buf) = session_with_targets(
            RRID,
            vec![target("h1", &[("c", "ok\n{{log:h1:1}}\n", "", 0)])],
        );
        session.targets_mut().run("c").await;
        assert!(matches!(
            expand(&session, "{{log:h1:1}}"),
            Err(LogRefError::SelfReferencing { .. })
        ));
        // Trimming the reference out makes the entry quotable.
        assert_eq!(
            expand(&session, "{{log:h1:1:head=1}}").unwrap(),
            "```text\nh1 (log:h1:1)\n$ c\nok\n[... 1 line cut by mtui ...]\n\
             [exit code 0, runtime 4 s, seal 8ff2038a6be79e64]\n```"
        );
    }

    #[tokio::test]
    async fn a_command_or_stderr_holding_a_reference_cannot_be_quoted() {
        let (mut session, _buf) = session_with_targets(
            RRID,
            vec![target(
                "h1",
                &[
                    ("echo {{log:h1:1}}", "ok\n", "", 0),
                    ("c", "ok\n", "bad {{log:x:1}}\n", 0),
                ],
            )],
        );
        session.targets_mut().run("echo {{log:h1:1}}").await;
        session.targets_mut().run("c").await;
        assert_eq!(
            expand(&session, "{{log:h1:1:head=1}}")
                .unwrap_err()
                .to_string(),
            "log reference {{log:h1:1:head=1}}: the entry's command contains `{{log:` or \
             `{{file:`, which a later write would read as a reference, so the entry cannot be \
             quoted"
        );
        assert_eq!(
            expand(&session, "{{log:h1:2}}").unwrap_err().to_string(),
            "log reference {{log:h1:2}}: the entry's stderr contains `{{log:` or `{{file:`, \
             which a later write would read as a reference, so the entry cannot be quoted"
        );
    }

    #[tokio::test]
    async fn the_footer_says_when_a_command_timed_out_or_was_capped() {
        let conn = MockConnection::new("h1")
            .with_response(
                "t",
                CommandLog::new("t", "", "", -1, 9).with_flags(false, true),
            )
            .with_response(
                "c",
                CommandLog::new("c", "x\n", "", 0, 1).with_flags(true, false),
            );
        let (mut session, _buf) = session_with_targets(
            RRID,
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(conn),
            )],
        );
        session.targets_mut().run("t").await;
        session.targets_mut().run("c").await;
        assert_eq!(
            expand(&session, "{{log:h1:1}}").unwrap(),
            "```text\nh1 (log:h1:1)\n$ t\n\
             [no exit code recorded, runtime 9 s, timed out, seal bcb5c78b5a92ba4d]\n```"
        );
        assert_eq!(
            expand(&session, "{{log:h1:2}}").unwrap(),
            "```text\nh1 (log:h1:2)\n$ c\nx\n\
             [exit code 0, runtime 1 s, output capped by mtui's capture limit, \
             seal 42dc17c2fe4ab6a3]\n```"
        );
    }

    /// The footer carries the start time after the runtime, before the flags.
    #[tokio::test]
    async fn the_footer_carries_the_start_time() {
        use std::time::{Duration, UNIX_EPOCH};
        let at = UNIX_EPOCH + Duration::from_millis(1_797_071_467_412);
        let conn = MockConnection::new("h1")
            .with_response(
                "t",
                CommandLog::new("t", "out\n", "", 0, 4).with_started(at),
            )
            .with_response(
                "u",
                CommandLog::new("u", "", "", -1, 9)
                    .with_flags(false, true)
                    .with_started(at),
            );
        let (mut session, _buf) = session_with_targets(
            RRID,
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(conn),
            )],
        );
        session.targets_mut().run("t").await;
        session.targets_mut().run("u").await;
        assert_eq!(
            expand(&session, "{{log:h1:1}}").unwrap(),
            format!(
                "```text\n{}```",
                sealed(
                    "h1 (log:h1:1)\n$ t\nout\n\
                     [exit code 0, runtime 4 s, started 2026-12-12T10:31:07.412Z]\n"
                )
            )
        );
        assert_eq!(
            expand(&session, "{{log:h1:2}}").unwrap(),
            format!(
                "```text\n{}```",
                sealed(
                    "h1 (log:h1:2)\n$ u\n\
                     [no exit code recorded, runtime 9 s, started 2026-12-12T10:31:07.412Z, \
                     timed out]\n"
                )
            )
        );
    }

    /// The seal covers the start time, and a block sealed before entries
    /// carried one still matches. Mutations caught: sealing the footer
    /// without its start time (an edited stamp keeps a valid seal), or
    /// dropping the unstamped fallback for sealed blocks.
    #[test]
    fn a_sealed_block_matches_with_or_without_its_start_time() {
        use mtui_types::report_document::lint::Seal;
        use std::time::{Duration, UNIX_EPOCH};
        let at = UNIX_EPOCH + Duration::from_millis(1_797_071_467_412);
        let entry = CommandLog::new("t", "1\n2\n", "", 0, 4).with_started(at);
        let stamped = sealed(
            "h1 (log:h1:1)\n$ t\n1\n2\n[exit code 0, runtime 4 s, started 2026-12-12T10:31:07.412Z]\n",
        );
        let legacy = sealed("h1 (log:h1:1)\n$ t\n1\n2\n[exit code 0, runtime 4 s]\n");
        assert_eq!(split_seal(&stamped).1, Seal::Valid);
        assert_eq!(split_seal(&legacy).1, Seal::Valid);
        assert_eq!(compare_quote("h1", 1, &stamped, &entry), Quote::Matches);
        assert_eq!(compare_quote("h1", 1, &legacy, &entry), Quote::Matches);
        let restamped = stamped.replace("07.412Z", "08.000Z");
        assert_eq!(split_seal(&restamped).1, Seal::Broken);
        assert_eq!(compare_quote("h1", 1, &restamped, &entry), Quote::Differs);
    }

    /// A block quoted before entries carried a start time still matches.
    #[test]
    fn a_block_quoted_without_the_start_time_still_matches() {
        use std::time::{Duration, UNIX_EPOCH};
        let at = UNIX_EPOCH + Duration::from_millis(1_797_071_467_412);
        let entry = CommandLog::new("t", "1\n2\n", "", 0, 4).with_started(at);
        let stamped = "h1 (log:h1:1)\n$ t\n1\n2\n[exit code 0, runtime 4 s, started 2026-12-12T10:31:07.412Z]\n";
        let legacy = "h1 (log:h1:1)\n$ t\n1\n2\n[exit code 0, runtime 4 s]\n";
        assert_eq!(compare_quote("h1", 1, stamped, &entry), Quote::Matches);
        assert_eq!(compare_quote("h1", 1, legacy, &entry), Quote::Matches);
        let trimmed =
            "h1 (log:h1:1)\n$ t\n[... 1 line cut by mtui ...]\n2\n[exit code 0, runtime 4 s]\n";
        assert_eq!(compare_quote("h1", 1, trimmed, &entry), Quote::Matches);
        let wrong_ts = stamped.replace("07.412Z", "08.000Z");
        assert_eq!(compare_quote("h1", 1, &wrong_ts, &entry), Quote::Differs);
        let changed = legacy.replace("2\n[exit", "9\n[exit");
        assert_eq!(compare_quote("h1", 1, &changed, &entry), Quote::Differs);
    }

    /// Every negative exit code is a sentinel, not only -1. Mutation caught:
    /// matching -1 alone prints `[exit code -2, ...]`.
    #[tokio::test]
    async fn any_negative_exit_code_reads_as_none_recorded() {
        let conn =
            MockConnection::new("h1").with_response("t", CommandLog::new("t", "", "", -2, 3));
        let (mut session, _buf) = session_with_targets(
            RRID,
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(conn),
            )],
        );
        session.targets_mut().run("t").await;
        assert_eq!(
            expand(&session, "{{log:h1:1}}").unwrap(),
            "```text\nh1 (log:h1:1)\n$ t\n[no exit code recorded, runtime 3 s, seal 36c80973e9c47fbe]\n```"
        );
    }

    /// The body between the fences of an expanded block.
    fn body_of(block: &str) -> String {
        let open = block.find('\n').unwrap() + 1;
        let close = block.rfind('\n').unwrap() + 1;
        block[open..close].to_owned()
    }

    /// Every trim a reference takes reads back as the entry it quotes.
    /// Mutations caught: trying no trim, or only the untrimmed body.
    #[tokio::test]
    async fn an_expanded_block_compares_as_its_entry_whatever_the_trim() {
        let session = session().await;
        let entry = session.targets().get("h1").unwrap().out()[1].clone();
        for trim in [
            "",
            ":tail=2",
            ":head=1",
            ":lines=2-3",
            ":lines=4-99",
            ":tail=99",
        ] {
            let block = expand(&session, &format!("{{{{log:h1:2{trim}}}}}")).unwrap();
            assert_eq!(
                compare_quote("h1", 2, &body_of(&block), &entry),
                Quote::Matches,
                "{trim}"
            );
        }
    }

    /// Mutation caught: rendering the compared body with another footer
    /// than the one a reference writes, for any negative exit code.
    #[test]
    fn a_block_of_an_entry_without_an_exit_code_matches() {
        for code in [-1, -2] {
            let entry = CommandLog::new("t", "out\n", "", code, 9);
            let body = "h1 (log:h1:1)\n$ t\nout\n[no exit code recorded, runtime 9 s]\n";
            assert_eq!(
                compare_quote("h1", 1, body, &entry),
                Quote::Matches,
                "{code}"
            );
        }
    }

    /// Mutations caught: comparing the sealed text with the entry, which no
    /// legacy block matches, or comparing it seal and all, which no sealed one
    /// does; and reading an edit under a now-wrong seal as a match.
    #[test]
    fn a_legacy_and_a_sealed_block_both_match_their_entry() {
        let entry = CommandLog::new("uname -r", "6.4.0\n", "", 0, 1);
        let legacy = "h1 (log:h1:1)\n$ uname -r\n6.4.0\n[exit code 0, runtime 1 s]\n";
        let sealed = sealed(legacy);
        assert_ne!(sealed, legacy);
        assert_eq!(compare_quote("h1", 1, legacy, &entry), Quote::Matches);
        assert_eq!(compare_quote("h1", 1, &sealed, &entry), Quote::Matches);
        let edited = sealed.replace("6.4.0", "6.4.1");
        assert_eq!(compare_quote("h1", 1, &edited, &entry), Quote::Differs);
    }

    /// Mutation caught: trying a trim for every cut marker in the block, which
    /// renders the entry once per marker.
    #[test]
    fn a_block_of_many_cut_markers_tries_at_most_four_trims() {
        let stdout: String = (1..=3000).map(|i| format!("{i}\n")).collect();
        let entry = CommandLog::new("c", &stdout, "", 0, 1);
        let rest: String = (1..=1000)
            .map(|i| format!("[... {i} lines cut by mtui ...]\n"))
            .chain(["[exit code 0, runtime 1 s]\n".to_owned()])
            .collect();
        assert!(quote_trims(&rest, &entry).len() <= 4);
        let body = format!("h1 (log:h1:1)\n$ c\n{rest}");
        assert_eq!(compare_quote("h1", 1, &body, &entry), Quote::Differs);
    }

    /// Mutation caught: judging a block of an entry that ran nothing.
    #[test]
    fn an_entry_that_ran_nothing_cannot_be_quoted() {
        let entry = CommandLog::new("", "", "", 0, 0);
        let body = "h1 (log:h1:1)\n$ \n[exit code 0, runtime 0 s]\n";
        assert_eq!(compare_quote("h1", 1, body, &entry), Quote::NothingRun);
    }

    #[tokio::test]
    async fn an_edited_block_differs_and_another_entry_is_another_command() {
        let session = session().await;
        let entries = session.targets().get("h1").unwrap().out().to_vec();
        let body = body_of(&expand(&session, "{{log:h1:2:tail=2}}").unwrap());
        for edited in [
            body.replace("cut by mtui ...]\n4", "cut by mtui ...]\n9"),
            body.replace("3 lines cut", "2 lines cut"),
            body.replace("exit code 7", "exit code 0"),
            body.replace("runtime 4 s", "runtime 1 s"),
            body.replace("oops", "fine"),
        ] {
            assert_ne!(edited, body);
            assert_eq!(
                compare_quote("h1", 2, &edited, &entries[1]),
                Quote::Differs,
                "{edited}"
            );
        }
        assert_eq!(
            compare_quote("h1", 2, &body, &entries[0]),
            Quote::OtherCommand
        );
    }

    #[tokio::test]
    async fn the_protocol_holds_every_host_a_disabled_and_a_removed_one_too() {
        let mut session = session().await;
        session
            .targets_mut()
            .get_mut("h1")
            .unwrap()
            .set_state(TargetState::Disabled);
        let args = matches(&RemoveHost, &["-t", "h2"]);
        RemoveHost.call(&mut session, &args).await.unwrap();
        let logs = session.protocol_logs(RRID).unwrap();
        assert_eq!(logs.keys().collect::<Vec<_>>(), ["h1", "h2"]);
        assert!(logs["h2"][0].1, "a removed host's log is a kept one");
        assert_eq!(logs["h2"][0].0[1].stdout, "other\n");
        assert_eq!(
            session.protocol_logs("SUSE:Maintenance:7:7"),
            Err(ReportAccess::NotLoaded)
        );
    }

    #[test]
    fn an_unreachable_template_says_why() {
        let err = |access| LogRefError::Access {
            reference: "{{log:h1:1}}".to_owned(),
            rrid: RRID.to_owned(),
            access,
        };
        assert_eq!(
            err(ReportAccess::NotLoaded).to_string(),
            format!(
                "log reference {{{{log:h1:1}}}}: template {RRID} is not loaded, so none of its logs resolve"
            )
        );
        assert_eq!(
            err(ReportAccess::Busy).to_string(),
            format!("log reference {{{{log:h1:1}}}}: template {RRID} is busy")
        );
        assert_eq!(
            crate::commands::ReportCheckError::Protocol(ReportAccess::Busy).to_string(),
            "cannot read the command protocol: the template is busy"
        );
    }

    #[tokio::test]
    async fn the_budget_counts_every_block_of_one_value() {
        let session = session().await;
        let one = expand(&session, "{{log:h2:2}}").unwrap().len();
        let value =
            json!({"bsc#1": {"comment": "{{log:h2:2}}"}, "bsc#2": {"comment": "{{log:h2:2}}"}});
        assert!(
            session
                .expand_log_refs(RRID, "/issues", value.clone(), 2 * one)
                .is_ok()
        );
        assert!(matches!(
            session.expand_log_refs(RRID, "/issues", value, 2 * one - 1),
            Err(LogRefError::TooLarge { size, .. }) if size == 2 * one
        ));
    }

    #[tokio::test]
    async fn non_strings_are_left_alone_and_a_key_reference_is_refused() {
        let session = session().await;
        let value = json!({"k": [true, 1, null], "comment": "{{log:h1:1}}"});
        let out = session
            .expand_log_refs(RRID, "/issues/bsc#1", value, 0)
            .unwrap();
        assert_eq!(out["k"], json!([true, 1, null]));
        assert!(
            out["comment"]
                .as_str()
                .unwrap()
                .starts_with("```text\nh1 (log:h1:1)\n$ a\n")
        );

        let value = json!({"x": "plain", "y": [{"a {{log:h1:1}}": "v"}]});
        assert_eq!(
            session
                .expand_log_refs(RRID, "/issues", value, 0)
                .unwrap_err()
                .to_string(),
            "object key a {{log:h1:1}} contains `{{log:`; references are expanded in comment \
             fields only"
        );
    }

    /// Mutation caught: dropping the pointer check expands into a title.
    #[tokio::test]
    async fn a_reference_outside_a_comment_field_is_refused_by_its_pointer() {
        let session = session().await;
        let value = json!({"bsc#1": {"comment": "{{log:h1:1}}", "title": "see {{log:h1:1}}"}});
        assert_eq!(
            session
                .expand_log_refs(RRID, "/issues", value, 0)
                .unwrap_err(),
            LogRefError::NotQuotable {
                pointer: "/issues/bsc#1/title".to_owned()
            }
        );
        // Refused by its place before it is resolved.
        assert_eq!(
            session
                .expand_log_refs(RRID, "/people/reviewer/name", json!("{{log:h9:1}}"), 0)
                .unwrap_err()
                .to_string(),
            "/people/reviewer/name contains `{{log:`; references are expanded in comment \
             fields only, as a title, a name or a fixed word is one line"
        );
        assert_eq!(
            session
                .expand_log_refs(RRID, "", json!({"a/b": {"comment": "{{log:h1:1}}"}}), 0)
                .unwrap_err(),
            LogRefError::NotQuotable {
                pointer: "/a~1b/comment".to_owned()
            }
        );
    }

    /// A disabled host's run records an empty entry; quoting it would state
    /// an exit that never happened. Mutation caught: dropping the check
    /// renders `$ ` and `[exit code 0, ...]`.
    #[tokio::test]
    async fn a_disabled_hosts_placeholder_entry_is_refused() {
        let (mut session, _buf) =
            session_with_targets(RRID, vec![target("h1", &[("a", "a-out\n", "", 0)])]);
        let set = |session: &mut Session, state| {
            session
                .targets_mut()
                .get_mut("h1")
                .unwrap()
                .set_state(state);
        };
        set(&mut session, TargetState::Disabled);
        session.targets_mut().run("a").await;
        set(&mut session, TargetState::Enabled);
        assert_eq!(
            expand(&session, "{{log:h1:1}}").unwrap_err().to_string(),
            "log reference {{log:h1:1}}: the entry records no command, so nothing was run"
        );
    }

    /// Mutations caught: no rendering in `block_body`, which leaves a raw NUL
    /// in the text; sealing the body before rendering it, which breaks the seal.
    #[tokio::test]
    async fn output_ending_in_nul_expands_as_hex_and_compares_as_its_entry() {
        let nul = char::from_u32(0).unwrap();
        let out = format!("unconfined{nul}");
        let (mut session, _buf) = session_with_targets(
            RRID,
            vec![target(
                "h1",
                &[("cat /proc/self/attr/current", out.as_str(), "", 0)],
            )],
        );
        session
            .targets_mut()
            .run("cat /proc/self/attr/current")
            .await;
        let block = expand(&session, "{{log:h1:1}}").unwrap();
        assert_eq!(
            block,
            format!(
                "```text\n{}```",
                sealed(
                    "h1 (log:h1:1)\n$ cat /proc/self/attr/current\nunconfined\\x00\n\
                     [exit code 0, runtime 4 s]\n"
                )
            )
        );
        assert!(control::all(&json!(block), "").is_empty());
        assert_eq!(
            split_seal(&body_of(&block)).1,
            mtui_types::report_document::lint::Seal::Valid
        );
        let entry = session.targets().get("h1").unwrap().out()[0].clone();
        assert_eq!(
            compare_quote("h1", 1, &body_of(&block), &entry),
            Quote::Matches
        );
    }

    /// Mutations caught: a raw command in `compare_quote`'s head, raw stderr
    /// in `quote_trims`, or no rendering of command or stderr in `block_body`.
    #[tokio::test]
    async fn controls_in_command_and_stderr_render_and_still_compare() {
        let esc = char::from_u32(0x1b).unwrap();
        let cmd = format!("printf 'a{esc}'");
        let stdout = "1\n2\n3\n".to_owned();
        let stderr = format!("warn{esc}[31m\n");
        let (mut session, _buf) = session_with_targets(
            RRID,
            vec![target(
                "h1",
                &[(cmd.as_str(), stdout.as_str(), stderr.as_str(), 0)],
            )],
        );
        session.targets_mut().run(cmd.as_str()).await;
        let entry = session.targets().get("h1").unwrap().out()[0].clone();
        for reference in ["{{log:h1:1}}", "{{log:h1:1:tail=1}}", "{{log:h1:1:head=1}}"] {
            let block = expand(&session, reference).unwrap();
            assert!(
                !block.chars().any(control::is_refused),
                "{reference}: {block}"
            );
            assert_eq!(
                compare_quote("h1", 1, &body_of(&block), &entry),
                Quote::Matches,
                "{reference}"
            );
        }
    }
}
