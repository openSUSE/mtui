//! Formatted command output (`CommandPromptDisplay`) + color mode + pager.
//!
//! The `list_*` family (bugs, history, host status, locks, sessions, timeout,
//! versions, products, update repos) plus `show_log` is the command bodies'
//! output seam. Output goes through a boxed [`std::io::Write`] sink so tests can
//! snapshot it and the REPL/MCP can point it at stdout or a buffer.
//!
//! **Color** is a three-way [`ColorMode`] resolved at call time via
//! [`ColorMode::resolve`]: `Always` → `Never` → `NO_COLOR` →
//! `COLOR=never|always` → `stderr.is_terminal()`.
//!
//! **Timestamps** are **UTC**: local time would need chrono's `clock` feature
//! (pulling `iana-time-zone`, against the no-runtime-deps goal) and make
//! snapshot output timezone-dependent.

use std::io::{IsTerminal, Write};

use chrono::DateTime;
use mtui_types::sanitize::{MESSAGE_LIMIT, QUOTE_LIMIT, one_line};
use mtui_types::{RPMVersion, System, SystemProduct, TargetState};
use owo_colors::OwoColorize;

use crate::commands::support::one_line_or_mark;

/// The longest `show_update_repos --check` reason printed, in characters.
const REPO_REASON_LIMIT: usize = 2000;

/// The longest `list_history` event printed, in characters: above a row of 300 packages.
const HISTORY_EVENT_LIMIT: usize = 8192;

/// Lines of a host's session probe `list_sessions` shows.
const SESSION_LINES: usize = 100;

/// One host and its resolved [`System`], as passed to
/// [`list_versions`](CommandPromptDisplay::list_versions).
pub(crate) type HostSystem = (String, System);

/// A package name paired with its observed versions (newest-first is applied by
/// the display), as passed to [`list_versions`](CommandPromptDisplay::list_versions).
pub(crate) type PackageVersions = (String, Vec<RPMVersion>);

/// A version-history group: the hosts it covers and their package versions.
pub(crate) type VersionGroup = (Vec<HostSystem>, Vec<PackageVersions>);

/// Already-resolved lock state for a host, as displayed by `list_locks`.
///
/// The lock accessors are async `&mut self` in `mtui-hosts`; callers do that I/O
/// and hand the resolved values here so display stays sync and
/// snapshot-testable.
#[derive(Debug, Clone, Default)]
pub struct LockStatus {
    /// Whether the host is currently locked.
    pub(crate) is_locked: bool,
    /// Whether the lock belongs to the current user (renders as "me").
    pub(crate) is_mine: bool,
    /// The lock owner (ignored when `is_mine`).
    pub(crate) locked_by: String,
    /// Human-readable lock timestamp.
    pub(crate) time: String,
    /// Optional lock comment.
    pub(crate) comment: String,
    /// The label of the sibling template/session in this process holding the
    /// lock; takes the place of `me`/`locked_by`.
    pub(crate) sibling: Option<String>,
    /// The lock file exists but is empty or unparseable; renders instead of an
    /// owner.
    pub(crate) invalid: bool,
    /// The line's lease state; `None` for an unleased line.
    pub(crate) lease: Option<mtui_hosts::LeaseState>,
}

/// Whether ANSI color escapes are emitted (`auto`/`always`/`never`); the active
/// decision is made by [`resolve`](ColorMode::resolve).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorMode {
    /// Emit color iff `stderr` is a TTY, unless overridden by `NO_COLOR` /
    /// `COLOR`. The default.
    Auto,
    /// Always emit color escapes.
    Always,
    /// Never emit color escapes (plain text). The safe default for non-TTY
    /// sinks (buffers, MCP, redirected stdout); keeps snapshot tests stable.
    #[default]
    Never,
}

impl ColorMode {
    /// Resolves whether color escapes should be emitted right now.
    ///
    /// Precedence (highest first):
    /// 1. `Always` → `true`
    /// 2. `Never` → `false`
    /// 3. `NO_COLOR` set (any non-empty value) → `false` (per no-color.org)
    /// 4. `COLOR=never` → `false` (legacy mtui knob)
    /// 5. `COLOR=always` → `true` (legacy mtui knob)
    /// 6. `Auto` → `stderr.is_terminal()`
    #[must_use]
    pub fn resolve(self) -> bool {
        match self {
            Self::Always => true,
            Self::Never => false,
            Self::Auto => Self::resolve_auto(
                std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()),
                std::env::var("COLOR").ok().as_deref(),
                std::io::stderr().is_terminal(),
            ),
        }
    }

    /// Pure decision core for `Auto`, split out so the env/TTY precedence is
    /// unit-testable without process-global state.
    #[must_use]
    fn resolve_auto(no_color: bool, color: Option<&str>, is_tty: bool) -> bool {
        if no_color {
            return false;
        }
        match color {
            Some("never") => false,
            Some("always") => true,
            _ => is_tty,
        }
    }
}

/// Handles the display of formatted output in the command prompt.
///
/// Owns its output sink; construct with [`with_sink`](Self::with_sink) for tests
/// (a `Vec<u8>` buffer) or `stdout` for the interactive REPL.
pub struct CommandPromptDisplay {
    output: Box<dyn Write + Send>,
    color: ColorMode,
}

impl CommandPromptDisplay {
    /// Builds a display over an arbitrary sink with an explicit color mode.
    #[must_use]
    pub fn with_sink(output: Box<dyn Write + Send>, color: ColorMode) -> Self {
        Self { output, color }
    }

    /// Builds a display writing to stdout.
    ///
    /// Color defaults to [`ColorMode::Never`]; `mtui-cli::main` flips it to the
    /// `--color`-resolved mode via [`set_color`](Self::set_color) right after
    /// building the session.
    #[must_use]
    pub(crate) fn stdout() -> Self {
        Self {
            output: Box::new(std::io::stdout()),
            color: ColorMode::Never,
        }
    }

    /// The active color mode.
    #[must_use]
    pub const fn color(&self) -> ColorMode {
        self.color
    }

    /// Sets the color mode (e.g. the REPL enabling color per `--color`).
    pub fn set_color(&mut self, color: ColorMode) {
        self.color = color;
    }

    /// Writes `msg` followed by a newline to the output sink. Write errors are
    /// swallowed: display helpers never surface stdout write failures.
    ///
    /// The write holds a [`mtui_hosts::suspend`] guard so a live TTY spinner
    /// erases its frame first and the output lands on a clean line; with no
    /// spinner active it only takes the paint lock, leaving snapshot output
    /// unaffected.
    pub fn println(&mut self, msg: &str) {
        let _quiet = mtui_hosts::suspend();
        let _ = writeln!(self.output, "{msg}");
    }

    /// Prints the per-template banner labelling fan-out output.
    ///
    /// Exactly `=== {rrid} ===`, printed before each template's output block so
    /// the user can tell which template produced which result.
    pub(crate) fn template_banner(&mut self, rrid: &str) {
        self.println(&format!("=== {rrid} ==="));
    }

    fn paint(&self, text: &str, style: impl FnOnce(&&str) -> String) -> String {
        if self.color.resolve() {
            style(&text)
        } else {
            text.to_owned()
        }
    }

    /// Wraps `text` in green when color resolves on, else returns it unchanged.
    #[must_use]
    pub(crate) fn green(&self, text: &str) -> String {
        self.paint(text, |t| OwoColorize::green(t).to_string())
    }

    /// Wraps `text` in red when color resolves on, else returns it unchanged.
    #[must_use]
    pub fn red(&self, text: &str) -> String {
        self.paint(text, |t| OwoColorize::red(t).to_string())
    }

    /// Wraps `text` in yellow when color resolves on, else returns it unchanged.
    #[must_use]
    pub(crate) fn yellow(&self, text: &str) -> String {
        self.paint(text, |t| OwoColorize::yellow(t).to_string())
    }

    /// Wraps `text` dimmed when color resolves on, else returns it unchanged.
    #[must_use]
    pub(crate) fn dim(&self, text: &str) -> String {
        self.paint(text, |t| OwoColorize::dimmed(t).to_string())
    }

    /// Wraps `text` in blue when color resolves on, else returns it unchanged.
    #[must_use]
    pub(crate) fn blue(&self, text: &str) -> String {
        self.paint(text, |t| OwoColorize::blue(t).to_string())
    }

    /// Displays a list of bugs and Jira issues.
    ///
    /// Sorted ids, the `[""]` empty-sentinel ("No bugs…"/"No Jira issues…"), the
    /// `Buglist:` query URL, and per-item `Bug #{id}: {summary}` /
    /// `Jira #{id}: {summary}` blocks with tracker URLs, each summary one clean
    /// line cut at [`MESSAGE_LIMIT`] characters.
    pub(crate) fn list_bugs(
        &mut self,
        bugs: &std::collections::BTreeMap<String, String>,
        jira: &std::collections::BTreeMap<String, String>,
        url: &str,
    ) {
        let ids: Vec<&String> = bugs.keys().collect();
        if ids.len() == 1 && ids[0].is_empty() {
            self.println("No bugs associated with Release Request.");
        } else {
            let joined: Vec<&str> = ids.iter().map(|s| s.as_str()).collect();
            self.println(&format!(
                "Buglist: {url}/buglist.cgi?bug_id={}",
                joined.join(",")
            ));
            for bug in &ids {
                let summary = one_line_or_mark(&bugs[*bug], MESSAGE_LIMIT);
                self.println("");
                self.println(&format!("Bug #{bug:5}: {summary}"));
                self.println(&format!("{url}/show_bug.cgi?id={bug}"));
            }
        }

        let jids: Vec<&String> = jira.keys().collect();
        if jids.is_empty() || (jids.len() == 1 && jids[0].is_empty()) {
            self.println("");
            self.println("No Jira issues associated with Release Request.");
        } else {
            for issue in &jids {
                let summary = one_line_or_mark(&jira[*issue], MESSAGE_LIMIT);
                self.println("");
                self.println(&format!("Jira #{issue:5}: {summary}"));
                self.println(&format!("https://jira.suse.com/browse/{issue}"));
            }
        }
    }

    /// Displays the command history for a host.
    ///
    /// Reverses `lines`, splits each on the first two colons (`when:who:event`,
    /// colons preserved in `event`), skips malformed lines, and formats `when`
    /// (epoch seconds) as `%A, %d.%m.%Y %H:%M` in UTC (see the module doc).
    /// `who` and `event` are each shown as one clean line, cut at
    /// [`QUOTE_LIMIT`] and [`HISTORY_EVENT_LIMIT`] characters; the rows past the newest
    /// `limit` are counted, not shown.
    pub(crate) fn list_history(
        &mut self,
        hostname: &str,
        system: &System,
        lines: &[String],
        limit: usize,
    ) {
        self.println(&format!("history from {hostname} ({system}):"));
        let mut rows = lines.iter().rev().filter_map(|line| {
            let mut parts = line.splitn(3, ':');
            let (when, who, event) = (parts.next()?, parts.next()?, parts.next()?);
            let secs = when.parse::<f64>().ok()?;
            #[allow(clippy::cast_possible_truncation)]
            let dt = DateTime::from_timestamp(secs as i64, 0)?;
            Some((dt, who, event))
        });
        for (dt, who, event) in rows.by_ref().take(limit) {
            self.println(&format!(
                "{}, {}: {}",
                dt.format("%A, %d.%m.%Y %H:%M"),
                one_line(who, Some(QUOTE_LIMIT)),
                one_line(event, Some(HISTORY_EVENT_LIMIT))
            ));
        }
        let more = rows.count();
        if more > 0 {
            self.println(&format!("(rows not shown: {more})"));
        }
        self.println("");
    }

    /// Displays the status of a host: colored `state` label (green/red),
    /// `transactional`/`standard`/`root mode unknown` label, in a fixed-width
    /// layout line.
    pub(crate) fn list_host(
        &mut self,
        hostname: &str,
        system: &System,
        transactional: mtui_hosts::Transactional,
        state: TargetState,
    ) {
        let state_label = match state {
            TargetState::Enabled => Self::green(self, "Enabled"),
            TargetState::Disabled => Self::red(self, "Disabled"),
        };
        let trn = match transactional {
            mtui_hosts::Transactional::Yes => Self::red(self, "transactional"),
            mtui_hosts::Transactional::No => Self::green(self, "standard     "),
            mtui_hosts::Transactional::Assumed => Self::red(self, "root mode unknown"),
        };
        let sys = system.to_string();
        self.println(&format!(
            "{hostname:<20} ({sys:<28}): {state_label:<8} - {trn:<15}"
        ));
    }

    /// Displays the lock status of a host.
    ///
    /// Takes an already-resolved [`LockStatus`]; "me" replaces `locked_by` when
    /// [`LockStatus::is_mine`] is set. The user and the comment are each shown as
    /// one clean, bounded line.
    pub(crate) fn list_locks(&mut self, hostname: &str, system: &System, lock: &LockStatus) {
        let sys = system.to_string();
        if lock.invalid {
            let invalid = Self::yellow(self, "invalid lock file (empty or unparseable)");
            self.println(&format!("{hostname:20} {sys:20}: {invalid}"));
        } else if lock.is_locked {
            let by = match &lock.sibling {
                Some(label) => mtui_hosts::sibling_holder_name(label),
                None if lock.is_mine => "me".to_owned(),
                None => mtui_hosts::shown_lock_user(&lock.locked_by),
            };
            let since = Self::yellow(self, &format!("since {} by {by}", lock.time));
            let mut line = format!("{hostname:20} {sys:20}: {since}");
            let comment = mtui_hosts::shown_lock_comment(&lock.comment);
            if !comment.is_empty() {
                line.push_str(&format!(" : {comment}"));
            }
            if let Some(lease) = lock.lease {
                line.push_str(&format!(" (lease {lease})"));
            }
            self.println(&line);
        } else {
            let not_locked = Self::green(self, "not locked");
            self.println(&format!("{hostname:20} {sys:20}: {not_locked}"));
        }
    }

    /// Displays the active sessions on a host: the first [`SESSION_LINES`]
    /// lines of the probe's `stdout`, each as one clean line cut at
    /// [`MESSAGE_LIMIT`] characters, then how many lines were left out.
    pub(crate) fn list_sessions(&mut self, hostname: &str, system: &System, stdout: &str) {
        self.println(&format!("sessions on {hostname} ({system}):"));
        let mut lines = stdout.strip_suffix('\n').unwrap_or(stdout).split('\n');
        for line in lines.by_ref().take(SESSION_LINES) {
            self.println(&one_line(line, Some(MESSAGE_LIMIT)));
        }
        let more = lines.count();
        if more > 0 {
            self.println(&format!("(lines not shown: {more})"));
        }
        if stdout.ends_with('\n') {
            self.println("");
        }
    }

    /// Displays the command timeout for a host.
    pub(crate) fn list_timeout(&mut self, hostname: &str, system: &System, timeout: u64) {
        let sys = format!("({system})");
        self.println(&format!("{hostname:20} {sys:20}: {timeout}s"));
    }

    /// Displays the version history of packages.
    ///
    /// `hosts_pvs` maps a group of hostnames (with their systems) to
    /// `(package, versions)` pairs; with more than one group each is prefixed
    /// with a "version history from:" header. Versions form a newest-first
    /// indented ladder.
    pub(crate) fn list_versions(&mut self, hosts_pvs: &[VersionGroup]) {
        let multi = hosts_pvs.len() > 1;
        for (hosts, pvs) in hosts_pvs {
            if multi {
                self.println("version history from:");
                for (hn, sys) in hosts {
                    self.println(&format!("  {hn} ({sys})"));
                }
                self.println("");
            }
            for (pkg, vers) in pvs {
                self.println(&format!("{}:", one_line(pkg, Some(MESSAGE_LIMIT))));
                let mut sorted = vers.clone();
                sorted.sort_by(|a, b| b.cmp(a));
                for (indent, ver) in sorted.iter().enumerate() {
                    let ver = one_line(&ver.to_string(), Some(MESSAGE_LIMIT));
                    self.println(&format!("{}-> {ver}", "  ".repeat(indent)));
                }
                self.println("");
            }
        }
    }

    /// Displays the products of a reference host, labelled "Reference host".
    pub(crate) fn list_products(&mut self, hostname: &str, system: &System) {
        let label = Self::green(self, "Reference host");
        let host = Self::yellow(self, hostname);
        self.println(&format!("{label}: {host}"));
        for x in system.pretty() {
            self.println(&x);
        }
        self.println("");
    }

    /// Displays the update repositories; `repos` pairs a product with its repo
    /// URL/path string.
    pub(crate) fn list_update_repos(&mut self, repos: &[(SystemProduct, String)]) {
        for (p, r) in repos {
            let product = Self::green(self, "Product");
            let pname = Self::yellow(self, &p.name);
            let ver_l = Self::green(self, "version");
            let pver = Self::yellow(self, &p.version);
            let arch_l = Self::green(self, "arch");
            let parch = Self::yellow(self, &p.arch);
            self.println(&format!(
                "{product}: {pname} - {ver_l}: {pver} - {arch_l}: {parch}"
            ));
            self.println(&format!("    {r}"));
        }
    }

    /// Renders `show_update_repos --check` rows: the product line, the masked
    /// repository URL, then `status: reason` on one line.
    pub(crate) fn list_update_repo_checks(
        &mut self,
        rows: &[crate::commands::showrepos::CheckedRow],
    ) {
        for row in rows {
            self.list_update_repos(&[(row.product.clone(), row.repository.clone())]);
            let status = row.check.status();
            let word = if status == mtui_datasources::repo_check::RepoStatus::Ok {
                Self::green(self, status.as_str())
            } else {
                Self::red(self, status.as_str())
            };
            let reason =
                crate::commands::support::one_line(&row.check.to_string(), Some(REPO_REASON_LIMIT));
            self.println(&format!("    {word}: {reason}"));
        }
    }

    /// Displays the command log for a host through an arbitrary `sink`.
    ///
    /// Each entry is a [`CommandLog`](mtui_types::hostlog::CommandLog); the sink is called
    /// once per output line (appending its own newline). `window` is
    /// `Some((1-based first entry, total before windowing))` when paged. Each
    /// command line ends with its `log:<host>:<n>` reference, `n` counting the
    /// host's whole log as `--offset` does; `detached` marks a removed host.
    pub(crate) fn show_log(
        host: &str,
        detached: bool,
        hostlog: &[mtui_types::hostlog::CommandLog],
        window: Option<(usize, usize)>,
        sink: &mut dyn FnMut(&str),
    ) {
        let hostname = if detached {
            format!("{host} (detached)")
        } else {
            host.to_owned()
        };
        let first = window.map_or(1, |(offset, _)| offset);
        let header = match window {
            None => format!("log from {hostname}:"),
            Some((_, total)) if hostlog.is_empty() => {
                format!("log from {hostname}: (showing entries 0 of {total})")
            }
            Some((offset, total)) => format!(
                "log from {hostname}: (showing entries {offset}-{} of {total})",
                offset + hostlog.len() - 1
            ),
        };
        sink(&header);
        for (n, entry) in (first..).zip(hostlog) {
            sink(&format!(
                "{hostname}:~> {} [{}] (log:{host}:{n})",
                entry.command, entry.exitcode
            ));
            if let Some(at) = entry.started_utc() {
                sink(&format!("[runtime {} s, started {at}]", entry.runtime));
            }
            sink("stdout:");
            // A successful dry run's XML runs to hundreds of KB; a failed one
            // holds zypper's reason, so it is shown.
            if mtui_testreport::update_workflow::is_dry_run(&entry.command)
                && mtui_hosts::target::removal::dry_run_succeeded(
                    i32::from(entry.exitcode),
                    &entry.stdout,
                )
            {
                sink("(dry-run XML omitted)");
            } else {
                for line in entry.stdout.split('\n') {
                    sink(line);
                }
            }
            sink("stderr:");
            for line in entry.stderr.split('\n') {
                sink(line);
            }
        }
    }
}

impl Default for CommandPromptDisplay {
    fn default() -> Self {
        Self::stdout()
    }
}

/// Forwards every line to `writer` with trailing `\r`/`\n` stripped, unpaged
/// (the MCP / headless path).
///
/// The REPL uses the async [`page_interactive`] driver instead, which reads
/// Enter/`q` through the session's [`Prompter`](mtui_hosts::Prompter).
pub(crate) fn page(text: &[String], writer: &mut dyn FnMut(&str)) {
    for line in text {
        writer(line.trim_end_matches(['\r', '\n']));
    }
}

#[cfg(test)]
pub(crate) use mtui_types::sanitize::TRUNCATION_MARK;
pub(crate) use mtui_types::sanitize::{sanitize_external, sanitize_line};

/// The VT100 default geometry, used when the terminal size is unknowable.
pub const DEFAULT_TERM_COLS: u16 = 80;
/// The VT100 default geometry, used when the terminal size is unknowable.
pub const DEFAULT_TERM_ROWS: u16 = 24;

/// Returns the terminal size as `(cols, rows)`.
///
/// Reads `TIOCGWINSZ` via `ioctl`, falling back to the
/// `ACCTEST_COLS`/`ACCTEST_ROWS` pair used by the acceptance harness and by unit
/// tests, which have no controlling TTY. The tuple order is **`(cols, rows)`**
/// on every path, pinned by test.
// `ioctl(TIOCGWINSZ)` is the only portable way to read the tty geometry.
#[allow(unsafe_code)]
#[must_use]
fn termsize() -> (usize, usize) {
    #[cfg(unix)]
    {
        // SAFETY: `winsize` is POD; `ioctl(TIOCGWINSZ)` fills it or fails, in
        // which case we fall through to the env/default path without reading it.
        unsafe {
            let mut ws: libc::winsize = std::mem::zeroed();
            if libc::ioctl(libc::STDIN_FILENO, libc::TIOCGWINSZ, &raw mut ws) == 0
                && ws.ws_col > 0
                && ws.ws_row > 0
            {
                return (ws.ws_col as usize, ws.ws_row as usize);
            }
        }
    }
    termsize_from_env().unwrap_or((DEFAULT_TERM_COLS as usize, DEFAULT_TERM_ROWS as usize))
}

/// The `ACCTEST_COLS`/`ACCTEST_ROWS` fallback, split out so the `(cols, rows)`
/// ordering is unit-testable without a TTY. `None` unless both parse.
#[must_use]
fn termsize_from_env() -> Option<(usize, usize)> {
    let cols = std::env::var("ACCTEST_COLS").ok()?.parse().ok()?;
    let rows = std::env::var("ACCTEST_ROWS").ok()?.parse().ok()?;
    Some((cols, rows))
}

/// One screenful emitted by [`page_screen`], plus what remains.
#[derive(Debug, PartialEq, Eq)]
enum PageStep {
    /// A full screen was printed; these lines are still unshown.
    More(Vec<String>),
    /// All input was printed; nothing remains.
    Done,
}

/// Prints up to `height - 1` display rows (sanitized, wrapped to `width`
/// columns) from `text` via `emit`, and returns the unconsumed remainder.
///
/// Each logical line is [`sanitize_external`]'d then hard-wrapped into `width`-column
/// chunks; an empty line still occupies one row; one row is reserved for the
/// prompt.
fn page_screen(
    text: &[String],
    width: usize,
    height: usize,
    emit: &mut dyn FnMut(&str),
) -> PageStep {
    let width = width.max(1);
    let mut rows_left = height.saturating_sub(1).max(1);
    let mut idx = 0;

    while idx < text.len() {
        let line = sanitize_external(text[idx].trim_end_matches(['\r', '\n']), None);
        let mut chunks: Vec<String> = Vec::new();
        let chars: Vec<char> = line.chars().collect();
        let mut c = 0;
        while c < chars.len() {
            let end = (c + width).min(chars.len());
            chunks.push(chars[c..end].iter().collect());
            c = end;
        }
        if chunks.is_empty() {
            chunks.push(String::new());
        }

        if chunks.len() > rows_left {
            // Print what fits; carry this line's tail into the remainder.
            for chunk in chunks.iter().take(rows_left) {
                emit(chunk);
            }
            let carried: String = chunks[rows_left..].concat();
            let mut rest = Vec::with_capacity(text.len() - idx);
            rest.push(carried);
            rest.extend_from_slice(&text[idx + 1..]);
            return PageStep::More(rest);
        }

        for chunk in &chunks {
            emit(chunk);
        }
        rows_left -= chunks.len();
        idx += 1;
        if rows_left == 0 {
            let rest = text[idx..].to_vec();
            return if rest.is_empty() {
                PageStep::Done
            } else {
                PageStep::More(rest)
            };
        }
    }
    PageStep::Done
}

/// Interactive TTY pager: prints `text` a screen at a time, blocking on
/// `Press Enter to continue... (q to quit)` between screens.
///
/// Reads the answer through the session's serialised
/// [`Prompter`](mtui_hosts::Prompter), so a live spinner is suspended and
/// concurrent host prompts stay serialised; `q` stops early. With no prompter
/// (keeping the function total) it prints everything unprompted.
pub(crate) async fn page_interactive(
    text: &[String],
    display: &mut CommandPromptDisplay,
    prompter: Option<&mtui_hosts::Prompter>,
) {
    let (width, height) = termsize();
    let mut remaining: Vec<String> = text.to_vec();

    loop {
        let mut batch: Vec<String> = Vec::new();
        let step = page_screen(&remaining, width, height, &mut |line| {
            batch.push(line.to_owned())
        });
        for line in &batch {
            display.println(line);
        }
        match step {
            PageStep::Done => return,
            PageStep::More(rest) => {
                remaining = rest;
                let Some(p) = prompter else {
                    // No TTY read available: dump the rest unpaged.
                    for line in &remaining {
                        display.println(&sanitize_external(
                            line.trim_end_matches(['\r', '\n']),
                            None,
                        ));
                    }
                    return;
                };
                let answer = p
                    .ask("Press Enter to continue... (q to quit)")
                    .await
                    .unwrap_or_default();
                if answer.trim().eq_ignore_ascii_case("q") {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::{Arc, Mutex};

    use mtui_types::sanitize::TRUNCATION_MARK;
    use mtui_types::{RPMVersion, System, SystemProduct, TargetState};

    use super::*;

    /// A display over a shared buffer, returning the handle to inspect output.
    fn buffered(color: ColorMode) -> (CommandPromptDisplay, Arc<Mutex<Vec<u8>>>) {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let sink = SharedSink(buf.clone());
        (CommandPromptDisplay::with_sink(Box::new(sink), color), buf)
    }

    struct SharedSink(Arc<Mutex<Vec<u8>>>);
    impl Write for SharedSink {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn rendered(buf: &Arc<Mutex<Vec<u8>>>) -> String {
        String::from_utf8(buf.lock().unwrap().clone()).unwrap()
    }

    fn system(name: &str) -> System {
        System::new(
            SystemProduct::new(name, "15.5", "x86_64"),
            BTreeSet::new(),
            false,
        )
    }

    #[test]
    fn template_banner_has_stable_format() {
        let (mut d, buf) = buffered(ColorMode::Never);
        d.template_banner("SUSE:Maintenance:1:1");
        assert_eq!(rendered(&buf), "=== SUSE:Maintenance:1:1 ===\n");
    }

    #[test]
    fn println_appends_newline() {
        let (mut d, buf) = buffered(ColorMode::Never);
        d.println("hello");
        assert_eq!(rendered(&buf), "hello\n");
    }

    #[test]
    fn color_never_emits_no_escapes() {
        let d = CommandPromptDisplay::with_sink(Box::new(Vec::new()), ColorMode::Never);
        assert_eq!(d.green("ok"), "ok");
        assert!(!d.red("bad").contains('\u{1b}'));
        assert!(!d.dim("pending").contains('\u{1b}'));
    }

    #[test]
    fn color_always_emits_escapes() {
        let d = CommandPromptDisplay::with_sink(Box::new(Vec::new()), ColorMode::Always);
        assert_eq!(d.green("ok"), "ok".green().to_string());
        assert_eq!(d.red("bad"), "bad".red().to_string());
        assert_eq!(d.yellow("warn"), "warn".yellow().to_string());
        assert_eq!(d.blue("info"), "info".blue().to_string());
        assert_eq!(d.dim("pending"), "pending".dimmed().to_string());
    }

    #[test]
    fn color_accessor_and_setter_roundtrip() {
        let mut d = CommandPromptDisplay::with_sink(Box::new(Vec::new()), ColorMode::Never);
        assert_eq!(d.color(), ColorMode::Never);
        d.set_color(ColorMode::Always);
        assert_eq!(d.color(), ColorMode::Always);
    }

    #[test]
    fn default_and_stdout_construct_without_panic() {
        let _ = CommandPromptDisplay::default();
        let d = CommandPromptDisplay::stdout();
        assert_eq!(d.color(), ColorMode::Never);
    }

    #[test]
    fn color_mode_default_is_never() {
        assert_eq!(ColorMode::default(), ColorMode::Never);
    }

    #[test]
    fn resolve_always_and_never_are_absolute() {
        assert!(ColorMode::Always.resolve());
        assert!(!ColorMode::Never.resolve());
    }

    #[test]
    fn resolve_auto_precedence_matrix() {
        // NO_COLOR wins over everything, even COLOR=always and a TTY.
        assert!(!ColorMode::resolve_auto(true, Some("always"), true));
        assert!(!ColorMode::resolve_auto(true, None, true));
        // COLOR=never / always override the TTY check.
        assert!(!ColorMode::resolve_auto(false, Some("never"), true));
        assert!(ColorMode::resolve_auto(false, Some("always"), false));
        // Fall through to the TTY check.
        assert!(ColorMode::resolve_auto(false, None, true));
        assert!(!ColorMode::resolve_auto(false, None, false));
        assert!(!ColorMode::resolve_auto(false, Some("bogus"), false));
    }

    #[test]
    fn list_bugs_populated_renders_ids_and_urls() {
        let (mut d, buf) = buffered(ColorMode::Never);
        let mut bugs = BTreeMap::new();
        bugs.insert("123".to_owned(), "Test bug".to_owned());
        let mut jira = BTreeMap::new();
        jira.insert("ABC-123".to_owned(), "Test Jira issue".to_owned());
        d.list_bugs(&bugs, &jira, "https://bugzilla.suse.com");
        let out = rendered(&buf);
        assert!(out.contains("Bug #123"));
        assert!(out.contains("Jira #ABC-123"));
        assert!(out.contains("https://bugzilla.suse.com/show_bug.cgi?id=123"));
        assert!(out.contains("https://jira.suse.com/browse/ABC-123"));
    }

    #[test]
    fn list_bugs_shows_each_title_as_one_clean_line() {
        let (mut d, buf) = buffered(ColorMode::Never);
        let titles = |ids: [&str; 4]| -> BTreeMap<String, String> {
            let texts = [
                "boom\nBug #999  : forged\u{1b}[2J\u{2028}x".to_owned(),
                "x".repeat(301),
                "\u{1b}[2J\u{200b}".to_owned(),
                String::new(),
            ];
            ids.map(str::to_owned).into_iter().zip(texts).collect()
        };
        let bugs = titles(["1", "2", "3", "4"]);
        let jira = titles(["A-1", "A-2", "A-3", "A-4"]);
        d.list_bugs(&bugs, &jira, "https://bz");
        let cut = format!("{}{TRUNCATION_MARK}", "x".repeat(300));
        assert_eq!(
            rendered(&buf),
            format!(
                "Buglist: https://bz/buglist.cgi?bug_id=1,2,3,4\n\
                 \nBug #1    : boom Bug #999  : forged x\nhttps://bz/show_bug.cgi?id=1\n\
                 \nBug #2    : {cut}\nhttps://bz/show_bug.cgi?id=2\n\
                 \nBug #3    : ?\nhttps://bz/show_bug.cgi?id=3\n\
                 \nBug #4    : \nhttps://bz/show_bug.cgi?id=4\n\
                 \nJira #A-1  : boom Bug #999  : forged x\nhttps://jira.suse.com/browse/A-1\n\
                 \nJira #A-2  : {cut}\nhttps://jira.suse.com/browse/A-2\n\
                 \nJira #A-3  : ?\nhttps://jira.suse.com/browse/A-3\n\
                 \nJira #A-4  : \nhttps://jira.suse.com/browse/A-4\n"
            )
        );
    }

    #[test]
    fn list_bugs_empty_sentinels() {
        let (mut d, buf) = buffered(ColorMode::Never);
        let mut bugs = BTreeMap::new();
        bugs.insert(String::new(), String::new());
        let jira = BTreeMap::new();
        d.list_bugs(&bugs, &jira, "https://bugzilla.suse.com");
        let out = rendered(&buf);
        assert!(out.contains("No bugs associated with Release Request."));
        assert!(out.contains("No Jira issues associated with Release Request."));
    }

    #[test]
    fn list_history_formats_and_skips_malformed() {
        let (mut d, buf) = buffered(ColorMode::Never);
        let lines = vec![
            "1678886400:user:test command".to_owned(),
            "malformed-line".to_owned(),
        ];
        d.list_history("test_host", &system("SLES"), &lines, 50);
        let out = rendered(&buf);
        assert!(out.contains("history from test_host"));
        assert!(out.contains("test command"));
        assert!(out.contains("user"));
        // 1678886400 == 2023-03-15 13:20 UTC (Wednesday).
        assert!(out.contains("Wednesday, 15.03.2023 13:20"));
    }

    /// What `list_history` prints for `lines` with `limit`, below its header.
    fn history_shown(lines: &[String], limit: usize) -> String {
        let (mut d, buf) = buffered(ColorMode::Never);
        d.list_history("h", &system("SLES"), lines, limit);
        rendered(&buf)
            .strip_prefix(&format!("history from h ({}):\n", system("SLES")))
            .expect("the header")
            .to_owned()
    }

    const WHEN: &str = "Wednesday, 15.03.2023 13:20";

    #[test]
    fn list_history_shows_a_hostile_row_as_one_clean_line() {
        let row = format!(
            "1678886400:ro\rot\u{1b}[31m\u{202e}\u{2028}a\tb{}:update\u{1b}]52;c;QUJD\u{7}:R\u{9b}2J\u{2028}pkg-a\tpkg-b\u{9d}0;x\u{9c}\r end",
            "w".repeat(73)
        );
        assert_eq!(
            history_shown(&[row], 50),
            format!(
                "{WHEN}, root a b{}{TRUNCATION_MARK}: update:R pkg-a pkg-b end\n\n",
                "w".repeat(72)
            )
        );
    }

    #[test]
    fn list_history_prints_ordinary_rows_as_read() {
        let packages = (0..300)
            .map(|n| format!("libreoffice-l10n-{n}"))
            .collect::<Vec<_>>()
            .join(" ");
        let lines = [
            format!("1678886400:tester:update:SUSE:Maintenance:1:1:{packages}"),
            "1678886400:tester:connect".to_owned(),
        ];
        assert_eq!(
            history_shown(&lines, 50),
            format!(
                "{WHEN}, tester: connect\n{WHEN}, tester: update:SUSE:Maintenance:1:1:{packages}\n\n"
            )
        );
    }

    #[test]
    fn list_history_cuts_who_and_event_one_past_their_limits() {
        let row = |who: usize, event: usize| {
            format!("1678886400:{}:{}", "w".repeat(who), "e".repeat(event))
        };
        assert_eq!(
            history_shown(&[row(QUOTE_LIMIT, HISTORY_EVENT_LIMIT)], 50),
            format!(
                "{WHEN}, {}: {}\n\n",
                "w".repeat(QUOTE_LIMIT),
                "e".repeat(HISTORY_EVENT_LIMIT)
            )
        );
        assert_eq!(
            history_shown(&[row(QUOTE_LIMIT + 1, HISTORY_EVENT_LIMIT + 1)], 50),
            format!(
                "{WHEN}, {}{TRUNCATION_MARK}: {}{TRUNCATION_MARK}\n\n",
                "w".repeat(QUOTE_LIMIT),
                "e".repeat(HISTORY_EVENT_LIMIT)
            )
        );
    }

    #[test]
    fn the_limits_are_the_numbers_the_changelog_states() {
        assert_eq!(
            (
                QUOTE_LIMIT,
                HISTORY_EVENT_LIMIT,
                MESSAGE_LIMIT,
                SESSION_LINES
            ),
            (80, 8192, 300, 100)
        );
    }

    #[test]
    fn list_history_skips_a_timestamp_with_an_invisible_character() {
        let lines = [
            "1678886400\u{200b}:user:hidden".to_owned(),
            "1678886400:user:shown".to_owned(),
        ];
        assert_eq!(
            history_shown(&lines, 50),
            format!("{WHEN}, user: shown\n\n")
        );
    }

    #[test]
    fn list_history_counts_the_rows_past_its_limit() {
        let lines = [
            "1678886400:user:old",
            "malformed",
            "1678886400:user:mid",
            "1678886400:user:new",
        ]
        .map(str::to_owned);
        assert_eq!(
            history_shown(&lines, 3),
            format!("{WHEN}, user: new\n{WHEN}, user: mid\n{WHEN}, user: old\n\n")
        );
        assert_eq!(
            history_shown(&lines, 2),
            format!("{WHEN}, user: new\n{WHEN}, user: mid\n(rows not shown: 1)\n\n")
        );
    }

    #[test]
    fn list_host_shows_state_label() {
        let (mut d, buf) = buffered(ColorMode::Never);
        d.list_host(
            "test_host",
            &system("SLES"),
            mtui_hosts::Transactional::No,
            TargetState::Enabled,
        );
        let out = rendered(&buf);
        assert!(out.contains("test_host"));
        assert!(out.contains("Enabled"));
        assert!(out.contains("standard"));
    }

    #[test]
    fn list_host_transactional_and_disabled() {
        let (mut d, buf) = buffered(ColorMode::Never);
        d.list_host(
            "h",
            &system("SLES"),
            mtui_hosts::Transactional::Yes,
            TargetState::Disabled,
        );
        let out = rendered(&buf);
        assert!(out.contains("Disabled"));
        assert!(out.contains("transactional"));
    }

    #[test]
    fn list_host_does_not_call_an_assumed_root_transactional() {
        let (mut d, buf) = buffered(ColorMode::Never);
        d.list_host(
            "h",
            &system("SLES"),
            mtui_hosts::Transactional::Assumed,
            TargetState::Enabled,
        );
        let out = rendered(&buf);
        assert!(out.contains("root mode unknown"), "{out}");
        assert!(!out.contains("transactional"), "{out}");
    }

    #[test]
    fn list_locks_locked_by_me_with_comment() {
        let (mut d, buf) = buffered(ColorMode::Never);
        let lock = LockStatus {
            is_locked: true,
            is_mine: true,
            locked_by: "someone".to_owned(),
            time: "now".to_owned(),
            comment: "test comment".to_owned(),
            ..Default::default()
        };
        d.list_locks("test_host", &system("SLES"), &lock);
        let out = rendered(&buf);
        assert!(out.contains("since now by me"));
        assert!(out.contains(": test comment"));
    }

    #[test]
    fn list_locks_names_the_lease_state() {
        let (mut d, buf) = buffered(ColorMode::Never);
        let lock = LockStatus {
            is_locked: true,
            locked_by: "alice".to_owned(),
            time: "then".to_owned(),
            lease: Some(mtui_hosts::LeaseState::Expired),
            ..Default::default()
        };
        d.list_locks("h", &system("SLES"), &lock);
        assert!(
            rendered(&buf).contains("since then by alice (lease expired)"),
            "{}",
            rendered(&buf)
        );
    }

    #[test]
    fn list_locks_locked_by_other_no_comment() {
        let (mut d, buf) = buffered(ColorMode::Never);
        let lock = LockStatus {
            is_locked: true,
            is_mine: false,
            locked_by: "alice".to_owned(),
            time: "then".to_owned(),
            ..Default::default()
        };
        d.list_locks("h", &system("SLES"), &lock);
        assert!(rendered(&buf).contains("since then by alice"));
    }

    #[test]
    fn list_locks_shows_a_hostile_user_and_comment_as_one_clean_line() {
        use mtui_types::fixtures::{hostile_inline, hostile_inline_shown};
        let shown = |locked_by: &str, comment: &str| {
            let (mut d, buf) = buffered(ColorMode::Never);
            let lock = LockStatus {
                is_locked: true,
                locked_by: locked_by.to_owned(),
                time: "then".to_owned(),
                comment: comment.to_owned(),
                lease: Some(mtui_hosts::LeaseState::Live),
                ..Default::default()
            };
            d.list_locks("h", &system("SLES"), &lock);
            rendered(&buf)
        };
        let head = format!(
            "{:20} {:20}: since then by",
            "h",
            system("SLES").to_string()
        );
        assert_eq!(
            shown(&hostile_inline(80), &hostile_inline(300)),
            format!(
                "{head} {} : {} (lease live)\n",
                hostile_inline_shown(80),
                hostile_inline_shown(300)
            )
        );
        let (user, comment) = ("u".repeat(80), "c".repeat(300));
        assert_eq!(
            shown(&user, &comment),
            format!("{head} {user} : {comment} (lease live)\n")
        );
        assert_eq!(
            shown("alice", "\u{202e}"),
            format!("{head} alice (lease live)\n")
        );
    }

    #[test]
    fn list_locks_names_a_sibling_instead_of_me() {
        let (mut d, buf) = buffered(ColorMode::Never);
        let held = |sibling: &str| LockStatus {
            is_locked: true,
            is_mine: true,
            locked_by: "testuser".to_owned(),
            time: "now".to_owned(),
            sibling: Some(sibling.to_owned()),
            ..Default::default()
        };
        d.list_locks("h", &system("SLES"), &held("SUSE:Maintenance:1:1"));
        d.list_locks("h", &system("SLES"), &held(""));
        let out = rendered(&buf);
        assert!(
            out.contains("since now by this mtui process (SUSE:Maintenance:1:1)"),
            "{out}"
        );
        assert!(out.contains("since now by this mtui process\n"), "{out}");
        assert!(!out.contains("by me"), "{out}");
    }

    #[test]
    fn list_locks_reports_an_invalid_lock_file_instead_of_an_owner() {
        let (mut d, buf) = buffered(ColorMode::Never);
        let lock = LockStatus {
            is_locked: true,
            invalid: true,
            ..Default::default()
        };
        d.list_locks("h", &system("SLES"), &lock);
        let out = rendered(&buf);
        assert!(
            out.contains("invalid lock file (empty or unparseable)"),
            "{out}"
        );
        assert!(
            !out.contains("since") && !out.contains("not locked"),
            "{out}"
        );
    }

    #[test]
    fn list_locks_not_locked() {
        let (mut d, buf) = buffered(ColorMode::Never);
        d.list_locks("h", &system("SLES"), &LockStatus::default());
        assert!(rendered(&buf).contains("not locked"));
    }

    #[test]
    fn list_sessions_renders_header_and_body() {
        let (mut d, buf) = buffered(ColorMode::Never);
        d.list_sessions("test_host", &system("SLES"), "test session");
        let out = rendered(&buf);
        assert!(out.contains("sessions on test_host"));
        assert!(out.contains("test session"));
    }

    /// What `list_sessions` prints for `stdout`, below its header.
    fn sessions_shown(stdout: &str) -> String {
        let (mut d, buf) = buffered(ColorMode::Never);
        d.list_sessions("h", &system("SLES"), stdout);
        rendered(&buf)
            .strip_prefix(&format!("sessions on h ({}):\n", system("SLES")))
            .expect("the header")
            .to_owned()
    }

    #[test]
    fn list_sessions_shows_hostile_output_as_clean_lines() {
        let stdout = format!(
            "10.0.0.1\nev\ril\u{1b}[2J\u{1b}]52;c;QUJD\u{7}\u{9b}31m\u{202e}\u{2028}host\tb\n{}\n",
            "x".repeat(MESSAGE_LIMIT + 1)
        );
        assert_eq!(
            sessions_shown(&stdout),
            format!(
                "10.0.0.1\nevil host b\n{}{TRUNCATION_MARK}\n\n",
                "x".repeat(MESSAGE_LIMIT)
            )
        );
    }

    #[test]
    fn list_sessions_prints_ordinary_output_as_read() {
        let peers = "a.example.org\nb.example.org\n";
        assert_eq!(sessions_shown(peers), format!("{peers}\n"));
        assert_eq!(sessions_shown("a.example.org"), "a.example.org\n");
        assert_eq!(sessions_shown(""), "\n");
        let longest = format!("{}\n", "x".repeat(MESSAGE_LIMIT));
        assert_eq!(sessions_shown(&longest), format!("{longest}\n"));
    }

    #[test]
    fn list_sessions_counts_the_lines_past_its_limit() {
        let peers = |n: usize| (0..n).map(|i| format!("peer-{i}\n")).collect::<String>();
        let full = peers(SESSION_LINES);
        assert_eq!(sessions_shown(&full), format!("{full}\n"));
        assert_eq!(
            sessions_shown(&peers(SESSION_LINES + 2)),
            format!("{full}(lines not shown: 2)\n\n")
        );
        assert_eq!(
            sessions_shown(peers(SESSION_LINES + 1).trim_end()),
            format!("{full}(lines not shown: 1)\n")
        );
    }

    #[test]
    fn list_timeout_renders_seconds() {
        let (mut d, buf) = buffered(ColorMode::Never);
        d.list_timeout("test_host", &system("SLES"), 600);
        assert!(rendered(&buf).contains("600s"));
    }

    #[test]
    fn list_versions_single_host_ladder() {
        let (mut d, buf) = buffered(ColorMode::Never);
        let v1 = RPMVersion::parse("1.0-1").unwrap();
        let v2 = RPMVersion::parse("2.0-1").unwrap();
        let hosts_pvs = vec![(
            vec![("h1".to_owned(), system("SLES"))],
            vec![("pkg".to_owned(), vec![v1, v2])],
        )];
        d.list_versions(&hosts_pvs);
        let out = rendered(&buf);
        assert!(out.contains("pkg:"));
        // newest-first: 2.0 before 1.0, and 1.0 more indented.
        let idx2 = out.find("-> 2.0-1").unwrap();
        let idx1 = out.find("-> 1.0-1").unwrap();
        assert!(idx2 < idx1);
        assert!(out.contains("  -> 1.0-1"));
        assert!(!out.contains("version history from:"));
    }

    /// What `list_versions` prints for one host's `pkg` with `versions`.
    fn versions_shown(pkg: &str, versions: &[&str]) -> String {
        let (mut d, buf) = buffered(ColorMode::Never);
        let versions = versions
            .iter()
            .map(|v| RPMVersion::parse(v).unwrap())
            .collect();
        d.list_versions(&[(
            vec![("h1".to_owned(), system("SLES"))],
            vec![(pkg.to_owned(), versions)],
        )]);
        rendered(&buf)
    }

    #[test]
    fn list_versions_shows_a_hostile_name_and_version_as_one_clean_line_each() {
        use mtui_types::fixtures::{hostile_inline, hostile_inline_shown};
        let (hostile, shown) = (hostile_inline(300), hostile_inline_shown(300));
        assert_eq!(
            versions_shown(&hostile, &[&hostile]),
            format!("{shown}:\n-> {shown}\n\n")
        );
        let longest = "v".repeat(300);
        assert_eq!(
            versions_shown(&longest, &[&longest]),
            format!("{longest}:\n-> {longest}\n\n")
        );
    }

    #[test]
    fn list_versions_sorts_by_the_version_as_read() {
        assert_eq!(
            versions_shown("pkg", &["1.5-1", "1\u{1b}[9m.0-1"]),
            "pkg:\n-> 1.0-1\n  -> 1.5-1\n\n"
        );
    }

    #[test]
    fn list_versions_multi_host_header() {
        let (mut d, buf) = buffered(ColorMode::Never);
        let v1 = RPMVersion::parse("1.0-1").unwrap();
        let hosts_pvs = vec![
            (
                vec![("h1".to_owned(), system("SLES"))],
                vec![("pkg".to_owned(), vec![v1.clone()])],
            ),
            (
                vec![("h2".to_owned(), system("SLED"))],
                vec![("pkg".to_owned(), vec![v1])],
            ),
        ];
        d.list_versions(&hosts_pvs);
        assert!(rendered(&buf).contains("version history from:"));
    }

    #[test]
    fn list_products_labels_the_reference_host() {
        let (mut d, buf) = buffered(ColorMode::Never);
        d.list_products("refhost", &system("SLES"));
        let out = rendered(&buf);
        assert!(out.contains("Reference host: refhost"));
        assert!(out.contains("Base product: SLES-15.5-x86_64"));
    }

    #[test]
    fn list_update_repos_renders_product_line() {
        let (mut d, buf) = buffered(ColorMode::Never);
        let repos = vec![(
            SystemProduct::new("SLES", "15.5", "x86_64"),
            "https://repo.example/path".to_owned(),
        )];
        d.list_update_repos(&repos);
        let out = rendered(&buf);
        assert!(out.contains("Product: SLES - version: 15.5 - arch: x86_64"));
        assert!(out.contains("    https://repo.example/path"));
    }

    #[test]
    fn show_log_forwards_to_sink() {
        use mtui_types::hostlog::CommandLog;
        let mut captured: Vec<String> = Vec::new();
        {
            let mut sink = |m: &str| captured.push(m.to_owned());
            CommandPromptDisplay::show_log(
                "test_host",
                false,
                &[CommandLog::new("cmd", "out", "err", 0, 0)],
                None,
                &mut sink,
            );
        }
        let joined = captured.join("\n");
        assert!(joined.contains("log from test_host"));
        assert!(joined.contains("test_host:~> cmd [0]"));
        assert!(joined.contains("out"));
        assert!(joined.contains("err"));
    }

    /// The start line sits between the command line and `stdout:`, and only
    /// when the entry carries one. Mutation caught: no line, or a line
    /// printed for `None`.
    #[test]
    fn show_log_prints_runtime_and_start_when_recorded() {
        use mtui_types::hostlog::CommandLog;
        use std::time::{Duration, UNIX_EPOCH};
        let show = |entry: CommandLog| {
            let mut captured: Vec<String> = Vec::new();
            {
                let mut sink = |m: &str| captured.push(m.to_owned());
                CommandPromptDisplay::show_log("h1", false, &[entry], None, &mut sink);
            }
            captured
        };
        let stamped = show(
            CommandLog::new("t", "out\n", "", 0, 4)
                .with_started(UNIX_EPOCH + Duration::from_millis(1_797_071_467_412)),
        );
        assert_eq!(
            stamped[2], "[runtime 4 s, started 2026-12-12T10:31:07.412Z]",
            "{stamped:?}"
        );
        assert_eq!(stamped[3], "stdout:", "{stamped:?}");
        let plain = show(CommandLog::new("t", "out\n", "", 0, 4));
        assert_eq!(plain[2], "stdout:", "{plain:?}");
    }

    #[test]
    fn show_log_omits_only_a_successful_dry_runs_xml() {
        let ok = "<?xml version='1.0'?>\n<stream>\n</stream>";
        let failed = "<?xml version='1.0'?>\n<stream>\n<message type=\"error\">Problem: x</message>\n</stream>";
        let show_command = |cmdline: &str, stdout: &str, exitcode: i32| {
            use mtui_types::hostlog::CommandLog;
            let mut captured: Vec<String> = Vec::new();
            {
                let mut sink = |m: &str| captured.push(m.to_owned());
                CommandPromptDisplay::show_log(
                    "test_host",
                    false,
                    &[CommandLog::new(cmdline, stdout, "", exitcode as i16, 0)],
                    None,
                    &mut sink,
                );
            }
            captured
        };
        let show = |stdout: &str, exitcode: i32| {
            show_command("zypper -x -n rm --dry-run libfoo", stdout, exitcode)
        };

        let captured = show(ok, 0);
        assert_eq!(
            captured[1..4],
            [
                "test_host:~> zypper -x -n rm --dry-run libfoo [0] (log:test_host:1)",
                "stdout:",
                "(dry-run XML omitted)"
            ]
        );
        assert!(
            !captured.iter().any(|l| l.contains("<stream>")),
            "{captured:?}"
        );

        // A transactional host's install-side dry run reads no repository.
        let captured = show_command("zypper -x -n --no-refresh in --dry-run -y -l libfoo", ok, 0);
        assert_eq!(captured[3], "(dry-run XML omitted)", "{captured:?}");

        for (stdout, exitcode) in [(failed, 4), (failed, 104), ("<stream>", 0)] {
            let captured = show(stdout, exitcode);
            assert!(
                captured.iter().any(|l| l == "<stream>"),
                "exit {exitcode}: {captured:?}"
            );
            assert!(
                !captured.iter().any(|l| l.contains("omitted")),
                "exit {exitcode}: {captured:?}"
            );
        }
    }

    #[test]
    fn show_log_windowed_header() {
        use mtui_types::hostlog::CommandLog;
        let entry = CommandLog::new("cmd", "out", "err", 0, 0);

        let mut captured: Vec<String> = Vec::new();
        {
            let mut sink = |m: &str| captured.push(m.to_owned());
            CommandPromptDisplay::show_log("test_host", false, &[entry], Some((2, 5)), &mut sink);
        }
        assert_eq!(
            captured[0],
            "log from test_host: (showing entries 2-2 of 5)"
        );

        let mut empty: Vec<String> = Vec::new();
        {
            let mut sink = |m: &str| empty.push(m.to_owned());
            CommandPromptDisplay::show_log("test_host", false, &[], Some((3, 5)), &mut sink);
        }
        assert_eq!(empty[0], "log from test_host: (showing entries 0 of 5)");
    }

    #[test]
    fn page_non_interactive_writer_strips_line_endings() {
        let mut captured: Vec<String> = Vec::new();
        {
            let mut w = |m: &str| captured.push(m.to_owned());
            let text = vec![
                "alpha".to_owned(),
                "beta\n".to_owned(),
                "gamma\r\n".to_owned(),
            ];
            page(&text, &mut w);
        }
        assert_eq!(captured, vec!["alpha", "beta", "gamma"]);
    }

    #[test]
    #[serial_test::serial(env)]
    #[allow(unsafe_code)]
    fn termsize_from_env_returns_cols_then_rows() {
        // The fallback must return (cols, rows), never the transposed pair.
        // `set_var` is `unsafe` in edition 2024; `#[serial(env)]` makes it
        // exclusive.
        unsafe {
            std::env::set_var("ACCTEST_COLS", "80");
            std::env::set_var("ACCTEST_ROWS", "24");
        }
        assert_eq!(termsize_from_env(), Some((80, 24)));
        unsafe {
            std::env::remove_var("ACCTEST_COLS");
            std::env::remove_var("ACCTEST_ROWS");
        }
        assert_eq!(termsize_from_env(), None);
    }

    #[test]
    fn page_screen_wraps_to_width_and_stops_at_height() {
        // width=3, height=3 → 2 display rows per screen. "abcdef" wraps to
        // "abc"/"def" (2 rows), filling the screen; the second line spills over.
        let text = vec!["abcdef".to_owned(), "next".to_owned()];
        let mut out: Vec<String> = Vec::new();
        let step = page_screen(&text, 3, 3, &mut |l| out.push(l.to_owned()));
        assert_eq!(out, vec!["abc", "def"]);
        assert_eq!(step, PageStep::More(vec!["next".to_owned()]));
    }

    #[test]
    fn page_screen_empty_line_is_one_row_and_done_when_all_fit() {
        let text = vec!["a".to_owned(), String::new(), "b".to_owned()];
        let mut out: Vec<String> = Vec::new();
        // height=10 → plenty of room; all three rows print, nothing remains.
        let step = page_screen(&text, 80, 10, &mut |l| out.push(l.to_owned()));
        assert_eq!(out, vec!["a", "", "b"]);
        assert_eq!(step, PageStep::Done);
    }

    #[test]
    fn page_screen_exact_fill_is_done_not_more() {
        // Two lines exactly fill a 2-row screen with nothing left → Done, not
        // More(empty) (the rows_left==0 && rest.is_empty() edge).
        let text = vec!["a".to_owned(), "b".to_owned()];
        let mut out: Vec<String> = Vec::new();
        let step = page_screen(&text, 80, 3, &mut |l| out.push(l.to_owned()));
        assert_eq!(out, vec!["a", "b"]);
        assert_eq!(step, PageStep::Done);
    }

    #[test]
    fn page_screen_full_screen_with_remainder_is_more() {
        // Three lines, 2-row screen: fills exactly, one line remains → More.
        let text = vec!["a".to_owned(), "b".to_owned(), "c".to_owned()];
        let mut out: Vec<String> = Vec::new();
        let step = page_screen(&text, 80, 3, &mut |l| out.push(l.to_owned()));
        assert_eq!(out, vec!["a", "b"]);
        assert_eq!(step, PageStep::More(vec!["c".to_owned()]));
    }

    #[test]
    fn page_screen_carries_overflow_of_a_single_wrapped_line() {
        // width=2, height=3 → 2 rows/screen. "abcdef" = ab|cd|ef → prints ab,cd
        // and carries "ef" forward.
        let text = vec!["abcdef".to_owned()];
        let mut out: Vec<String> = Vec::new();
        let step = page_screen(&text, 2, 3, &mut |l| out.push(l.to_owned()));
        assert_eq!(out, vec!["ab", "cd"]);
        assert_eq!(step, PageStep::More(vec!["ef".to_owned()]));
    }

    /// A prompter whose reader always returns `answer`, for driving the pager.
    fn fixed_prompter(answer: &'static str) -> mtui_hosts::Prompter {
        mtui_hosts::Prompter::new(std::sync::Arc::new(move |_t: String| {
            Box::pin(async move { Ok(answer.to_owned()) })
                as std::pin::Pin<
                    Box<dyn std::future::Future<Output = std::io::Result<String>> + Send>,
                >
        }))
    }

    #[tokio::test]
    #[serial_test::serial(env)]
    #[allow(unsafe_code)]
    async fn page_interactive_quits_on_q_after_first_screen() {
        // Force a tiny screen so paging actually happens: 2 rows/screen.
        unsafe {
            std::env::set_var("ACCTEST_COLS", "80");
            std::env::set_var("ACCTEST_ROWS", "3");
        }
        let (mut d, buf) = buffered(ColorMode::Never);
        let text: Vec<String> = (0..10).map(|i| format!("line{i}")).collect();
        page_interactive(&text, &mut d, Some(&fixed_prompter("q"))).await;
        unsafe {
            std::env::remove_var("ACCTEST_COLS");
            std::env::remove_var("ACCTEST_ROWS");
        }
        let out = rendered(&buf);
        // First screen (2 rows) shown, then `q` stopped it.
        assert!(out.contains("line0") && out.contains("line1"), "{out}");
        assert!(
            !out.contains("line2"),
            "should have quit after first screen: {out}"
        );
    }

    #[tokio::test]
    #[serial_test::serial(env)]
    #[allow(unsafe_code)]
    async fn page_interactive_enter_pages_to_end() {
        unsafe {
            std::env::set_var("ACCTEST_COLS", "80");
            std::env::set_var("ACCTEST_ROWS", "3");
        }
        let (mut d, buf) = buffered(ColorMode::Never);
        let text: Vec<String> = (0..5).map(|i| format!("line{i}")).collect();
        // Empty answer (Enter) continues through every screen.
        page_interactive(&text, &mut d, Some(&fixed_prompter(""))).await;
        unsafe {
            std::env::remove_var("ACCTEST_COLS");
            std::env::remove_var("ACCTEST_ROWS");
        }
        let out = rendered(&buf);
        for i in 0..5 {
            assert!(out.contains(&format!("line{i}")), "missing line{i}: {out}");
        }
    }

    #[tokio::test]
    #[serial_test::serial(env)]
    #[allow(unsafe_code)]
    async fn page_interactive_without_prompter_dumps_all() {
        unsafe {
            std::env::set_var("ACCTEST_COLS", "80");
            std::env::set_var("ACCTEST_ROWS", "3");
        }
        let (mut d, buf) = buffered(ColorMode::Never);
        let text: Vec<String> = (0..5).map(|i| format!("line{i}")).collect();
        page_interactive(&text, &mut d, None).await;
        unsafe {
            std::env::remove_var("ACCTEST_COLS");
            std::env::remove_var("ACCTEST_ROWS");
        }
        let out = rendered(&buf);
        for i in 0..5 {
            assert!(out.contains(&format!("line{i}")), "missing line{i}: {out}");
        }
    }
}
