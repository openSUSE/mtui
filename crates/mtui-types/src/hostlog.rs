//! Command-log storage.
//!
//! A [`CommandLog`] records one command executed on a target host and its
//! outcome; a [`HostLog`] is an ordered list of them.
//!
//! Read access is via [`Deref`] to a `[CommandLog]` slice, giving iteration,
//! indexing, `len` and friends for free.

use std::ops::Deref;
use std::time::SystemTime;

use crate::url_redaction::sanitize_urls_in_text;

/// A single command-execution log entry.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CommandLog {
    /// The command that was run.
    pub command: String,
    /// The command's standard output.
    pub stdout: String,
    /// The command's standard error.
    pub stderr: String,
    /// The command's exit code.
    ///
    /// A genuine POSIX exit code is 0–255; negative values are sentinels for
    /// "no exit code" (killed by a signal, timed out), with `-1` the convention.
    pub exitcode: i16,
    /// The command's runtime, in seconds.
    pub runtime: i64,
    /// Whether the captured `stdout`/`stderr` was truncated because the command
    /// exceeded the connection layer's output byte caps.
    ///
    /// `false` for every non-SSH producer; only [`mtui-hosts`](../../mtui_hosts)'
    /// bounded capture sets it, and then the fields hold the capped prefix.
    pub truncated: bool,
    /// Whether the command was aborted because it hit the connection layer's
    /// absolute execution deadline (as opposed to completing on its own).
    ///
    /// `false` for every non-SSH producer; only the SSH `run` path sets it.
    pub timed_out: bool,
    /// When the producer dispatched the command, by this machine's clock;
    /// `None` when nothing stamped it (a disabled host's placeholder, a fixture).
    pub started: Option<SystemTime>,
}

impl CommandLog {
    /// Creates a new [`CommandLog`] with the truncation/timeout flags cleared:
    /// the constructor for every producer that cannot truncate or deadline
    /// output. The SSH layer, which can, adds [`with_flags`](Self::with_flags).
    #[must_use]
    pub fn new(
        command: impl Into<String>,
        stdout: impl Into<String>,
        stderr: impl Into<String>,
        exitcode: i16,
        runtime: i64,
    ) -> Self {
        Self {
            command: command.into(),
            stdout: stdout.into(),
            stderr: stderr.into(),
            exitcode,
            runtime,
            truncated: false,
            timed_out: false,
            started: None,
        }
    }

    /// Sets the [`truncated`](Self::truncated) / [`timed_out`](Self::timed_out)
    /// flags, returning the updated log; the SSH `run` path records capping and
    /// deadline aborts here so [`new`](Self::new) stays small.
    #[must_use]
    pub fn with_flags(mut self, truncated: bool, timed_out: bool) -> Self {
        self.truncated = truncated;
        self.timed_out = timed_out;
        self
    }

    /// Records when the command was dispatched.
    #[must_use]
    pub fn with_started(mut self, at: SystemTime) -> Self {
        self.started = Some(at);
        self
    }

    /// [`started`](Self::started) as RFC 3339 UTC with milliseconds,
    /// e.g. `2026-12-12T10:31:07.412Z`.
    ///
    /// `None` when out of range (before the epoch, or past what RFC 3339
    /// reaches): [`chrono`] panics on such times, so they read as unstamped.
    #[must_use]
    pub fn started_utc(&self) -> Option<String> {
        let elapsed = self.started?.duration_since(std::time::UNIX_EPOCH).ok()?;
        let at = chrono::DateTime::<chrono::Utc>::from_timestamp(
            i64::try_from(elapsed.as_secs()).ok()?,
            elapsed.subsec_nanos(),
        )?;
        Some(at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
    }

    /// Masks the userinfo of every `scheme://` URL in the command and both
    /// output streams, leaving the exit code, runtime and flags untouched.
    ///
    /// A log is stored, displayed and exported, so it must not carry the
    /// credentials a repository URL may embed even though the command that ran
    /// did.
    #[must_use]
    pub fn with_urls_masked(mut self) -> Self {
        for field in [&mut self.command, &mut self.stdout, &mut self.stderr] {
            if field.contains("://") {
                *field = sanitize_urls_in_text(field);
            }
        }
        self
    }
}

/// The build a host ran an entry on, as mtui's own `update` and `downgrade`
/// of the host divide its log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Build {
    /// Before the host's first `update` in this log.
    Released,
    /// After an `update` and before any later `downgrade`.
    Update,
    /// After a `downgrade`, the update's rollback included.
    RolledBack,
}

impl Build {
    /// The words a message names it with.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Released => "released",
            Self::Update => "update",
            Self::RolledBack => "rolled back",
        }
    }
}

/// Where and when mtui dispatched a host's first `prepare` or `update`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FirstInstall {
    /// The 0-based index of the first entry the dispatch logged.
    pub at: usize,
    /// When, in seconds since the Unix epoch by this machine's clock.
    pub when: u64,
}

/// An ordered list of [`CommandLog`] entries for a single host, dereferencing to
/// a `[CommandLog]` slice for read access.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostLog {
    entries: Vec<CommandLog>,
    /// Where each build starts: the index of the first entry run on it.
    builds: Vec<(usize, Build)>,
    first_install: Option<FirstInstall>,
}

impl HostLog {
    /// Creates an empty [`HostLog`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends a command-log entry.
    pub fn push(&mut self, entry: CommandLog) {
        self.entries.push(entry);
    }

    /// Records that every entry pushed from now on runs on `build`.
    pub fn mark(&mut self, build: Build) {
        self.builds.push((self.entries.len(), build));
    }

    /// The build the entry at 0-based `index` ran on: the last one marked at
    /// or before it, [`Build::Released`] before any mark.
    #[must_use]
    pub fn build_of(&self, index: usize) -> Build {
        self.builds
            .iter()
            .rev()
            .find(|(at, _)| *at <= index)
            .map_or(Build::Released, |(_, build)| *build)
    }

    /// Records that the entry at 0-based `at` is a `prepare` or `update`
    /// dispatched at `when`; only the first call counts.
    pub fn mark_install(&mut self, at: usize, when: u64) {
        self.first_install.get_or_insert(FirstInstall { at, when });
    }

    /// The host's first `prepare` or `update`, if mtui dispatched one.
    #[must_use]
    pub fn first_install(&self) -> Option<FirstInstall> {
        self.first_install
    }
}

impl Deref for HostLog {
    type Target = [CommandLog];

    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

impl FromIterator<CommandLog> for HostLog {
    fn from_iter<I: IntoIterator<Item = CommandLog>>(iter: I) -> Self {
        Self {
            entries: iter.into_iter().collect(),
            builds: Vec::new(),
            first_install: None,
        }
    }
}

impl IntoIterator for HostLog {
    type Item = CommandLog;
    type IntoIter = std::vec::IntoIter<CommandLog>;

    fn into_iter(self) -> Self::IntoIter {
        self.entries.into_iter()
    }
}

impl<'a> IntoIterator for &'a HostLog {
    type Item = &'a CommandLog;
    type IntoIter = std::slice::Iter<'a, CommandLog>;

    fn into_iter(self) -> Self::IntoIter {
        self.entries.iter()
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;

    fn stamped() -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(1_797_071_467_412)
    }

    fn entry(cmd: &str, code: i16) -> CommandLog {
        CommandLog::new(cmd, "out", "err", code, 1)
    }

    #[test]
    fn command_log_fields() {
        let c = CommandLog::new("ls", "a\nb", "", 0, 2);
        assert_eq!(c.command, "ls");
        assert_eq!(c.stdout, "a\nb");
        assert_eq!(c.stderr, "");
        assert_eq!(c.exitcode, 0);
        assert_eq!(c.runtime, 2);
    }

    #[test]
    fn command_log_new_clears_flags() {
        let c = CommandLog::new("ls", "", "", 0, 0);
        assert!(!c.truncated);
        assert!(!c.timed_out);
    }

    #[test]
    fn command_log_with_flags_sets_both() {
        let c = CommandLog::new("ls", "x", "", 0, 1).with_flags(true, true);
        assert!(c.truncated);
        assert!(c.timed_out);
        assert_eq!(c.stdout, "x");
        assert_eq!(c.exitcode, 0);
    }

    #[test]
    fn with_urls_masked_masks_text_fields_only() {
        let c = CommandLog::new(
            "zypper rr 'https://u:p@h/r'",
            "removed https://u:p@h/r\n",
            "failed https://a:b@j/q and https://c@k\n",
            4,
            9,
        )
        .with_flags(true, true)
        .with_urls_masked();
        assert_eq!(c.command, "zypper rr 'https://***@h/r'");
        assert_eq!(c.stdout, "removed https://***@h/r\n");
        assert_eq!(c.stderr, "failed https://***@j/q and https://***@k\n");
        assert_eq!(
            (c.exitcode, c.runtime, c.truncated, c.timed_out),
            (4, 9, true, true)
        );
    }

    #[test]
    fn with_urls_masked_leaves_url_free_text_alone() {
        let c = CommandLog::new("ls", "a@b: x\n", "", 0, 0);
        assert_eq!(c.clone().with_urls_masked(), c);
    }

    #[test]
    fn started_utc_is_rfc3339_utc_with_millis() {
        let at = stamped();
        assert_eq!(
            CommandLog::new("ls", "", "", 0, 0)
                .with_started(at)
                .started_utc()
                .as_deref(),
            Some("2026-12-12T10:31:07.412Z")
        );
        assert_eq!(
            CommandLog::new("ls", "", "", 0, 0)
                .with_started(UNIX_EPOCH + Duration::from_secs(1_797_071_467))
                .started_utc()
                .as_deref(),
            Some("2026-12-12T10:31:07.000Z")
        );
        assert_eq!(CommandLog::new("ls", "", "", 0, 0).started_utc(), None);
    }

    #[test]
    fn started_utc_is_none_out_of_range() {
        // Past what RFC 3339 reaches, but representable as a `SystemTime`.
        let past = std::time::UNIX_EPOCH
            .checked_add(Duration::from_secs(1 << 62))
            .expect("representable");
        assert_eq!(
            CommandLog::new("ls", "", "", 0, 0)
                .with_started(past)
                .started_utc(),
            None
        );
        let before = std::time::UNIX_EPOCH
            .checked_sub(Duration::from_secs(1))
            .expect("representable");
        assert_eq!(
            CommandLog::new("ls", "", "", 0, 0)
                .with_started(before)
                .started_utc(),
            None
        );
    }

    #[test]
    fn with_urls_masked_keeps_the_start() {
        let c = CommandLog::new("zypper rr 'https://u:p@h/r'", "out", "", 0, 1)
            .with_started(stamped())
            .with_urls_masked();
        assert_eq!(c.started, Some(stamped()));
        assert_eq!(c.command, "zypper rr 'https://***@h/r'");
    }

    #[test]
    fn push_and_len() {
        let mut log = HostLog::new();
        assert!(log.is_empty());
        log.push(entry("a", 0));
        log.push(entry("b", 1));
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].command, "a");
        assert_eq!(log[1].exitcode, 1);
    }

    /// Mutations caught: ignoring a mark, starting a build at the entry
    /// before its mark, or a later mark not overriding an earlier one.
    #[test]
    fn marks_divide_the_log_into_builds() {
        let mut log = HostLog::new();
        log.push(entry("before", 0));
        log.push(entry("patch", 0));
        log.mark(Build::Update);
        log.push(entry("after", 0));
        log.push(entry("downgrade", 0));
        log.mark(Build::RolledBack);
        log.push(entry("rolled", 0));
        log.mark(Build::Update);
        log.push(entry("again", 0));
        let builds: Vec<Build> = (0..log.len()).map(|i| log.build_of(i)).collect();
        assert_eq!(
            builds,
            [
                Build::Released,
                Build::Released,
                Build::Update,
                Build::Update,
                Build::RolledBack,
                Build::Update
            ]
        );
        assert_eq!(HostLog::new().build_of(0), Build::Released);
    }

    /// Mutation caught: a later stamp overwriting the first.
    #[test]
    fn the_first_install_stamp_is_kept() {
        let mut log = HostLog::new();
        assert_eq!(log.first_install(), None);
        log.push(entry("prepare", 0));
        log.mark_install(0, 100);
        log.push(entry("update", 0));
        log.mark_install(1, 200);
        assert_eq!(log.first_install(), Some(FirstInstall { at: 0, when: 100 }));
    }

    #[test]
    fn iteration_by_ref_and_value() {
        let log: HostLog = [entry("a", 0), entry("b", 0)].into_iter().collect();
        let by_ref: Vec<&str> = (&log).into_iter().map(|e| e.command.as_str()).collect();
        assert_eq!(by_ref, ["a", "b"]);
        let by_val: Vec<String> = log.into_iter().map(|e| e.command).collect();
        assert_eq!(by_val, ["a", "b"]);
    }
}
