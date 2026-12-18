//! Command-log storage.
//!
//! A [`CommandLog`] records one command executed on a target host and its
//! outcome; a [`HostLog`] is an ordered list of them.
//!
//! Read access is via [`Deref`] to a `[CommandLog]` slice, giving iteration,
//! indexing, `len` and friends for free.

use std::ops::Deref;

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
    /// "no exit code" (e.g. the command was killed by a signal or timed out),
    /// with `-1` as the convention. `i16` covers both ranges without the width
    /// of a C `int`.
    pub exitcode: i16,
    /// The command's runtime, in seconds.
    pub runtime: i64,
    /// Whether the captured `stdout`/`stderr` was truncated because the command
    /// exceeded the connection layer's output byte caps.
    ///
    /// `false` for every non-SSH producer (mocks, synthesised logs); only
    /// [`mtui-hosts`](../../mtui_hosts)' bounded capture sets it, and then the
    /// fields hold the capped prefix — the overflow was discarded, not buffered.
    pub truncated: bool,
    /// Whether the command was aborted because it hit the connection layer's
    /// absolute execution deadline (as opposed to completing on its own).
    ///
    /// `false` for every non-SSH producer; only the SSH `run` path sets it.
    pub timed_out: bool,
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
        }
    }

    /// Sets the [`truncated`](Self::truncated) / [`timed_out`](Self::timed_out)
    /// flags, returning the updated log — the SSH `run` path records capping and
    /// deadline aborts here rather than in [`new`](Self::new)'s signature, which
    /// the many callers that can do neither would have to carry.
    #[must_use]
    pub fn with_flags(mut self, truncated: bool, timed_out: bool) -> Self {
        self.truncated = truncated;
        self.timed_out = timed_out;
        self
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

/// An ordered list of [`CommandLog`] entries for a single host, dereferencing to
/// a `[CommandLog]` slice for read access.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostLog {
    entries: Vec<CommandLog>,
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
    use super::*;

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
    fn with_urls_masked_masks_a_password_with_metacharacters() {
        let c = CommandLog::new(
            "zypper ar https://u:se$cret@h/r x; echo \"$URL\"",
            "https://u:a(b)c@h/r\n",
            "https://u:x;y'z@h/r\n",
            0,
            0,
        )
        .with_urls_masked();
        assert_eq!(c.command, "zypper ar https://***@h/r x; echo \"$URL\"");
        assert_eq!(c.stdout, "https://***@h/r\n");
        assert_eq!(c.stderr, "https://***@h/r\n");
    }

    #[test]
    fn with_urls_masked_leaves_url_free_text_alone() {
        let c = CommandLog::new("ls", "a@b: x\n", "", 0, 0);
        assert_eq!(c.clone().with_urls_masked(), c);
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

    #[test]
    fn iteration_by_ref_and_value() {
        let log: HostLog = [entry("a", 0), entry("b", 0)].into_iter().collect();
        let by_ref: Vec<&str> = (&log).into_iter().map(|e| e.command.as_str()).collect();
        assert_eq!(by_ref, ["a", "b"]);
        let by_val: Vec<String> = log.into_iter().map(|e| e.command).collect();
        assert_eq!(by_val, ["a", "b"]);
    }
}
