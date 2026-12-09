//! Updates an earlier session may have left applied, read at connect from
//! the host's `/var/log/mtui.log`.
//!
//! An `update` or `downgrade` row records a dispatch, not an outcome, so an
//! open entry says only that the update may still be applied.

use std::time::Duration;

use super::Target;

/// How many trailing bytes of the history file a connect reads.
pub const TAIL_BYTES: usize = 65_536;

/// The read: a missing file exits non-zero with nothing on stdout.
const TAIL_COMMAND: &str = "tail -c 65536 /var/log/mtui.log 2>/dev/null";

/// Wall-clock bound on the read.
const READ_LIMIT: Duration = Duration::from_secs(10);

/// An entry at least this old (seconds) is not reported.
pub const MAX_AGE_SECS: u64 = 14 * 24 * 60 * 60;

/// An `update` row of the host's history that no later `downgrade` or
/// overlapping `update` row follows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EarlierUpdate {
    /// The RRID the row names, as written.
    pub rrid: String,
    /// The session user that wrote the row.
    pub user: String,
    /// The row's timestamp, in epoch seconds of the writer's clock.
    pub when: u64,
    /// The packages the row names.
    pub packages: Vec<String>,
}

/// The `update` rows of `tail` still open, newest first, dropping those at
/// least [`MAX_AGE_SECS`] away from `now` in either direction.
///
/// Rows are walked in file order, since writer clocks differ. A `tail` of
/// [`TAIL_BYTES`] or more may start mid-line, so its first line is dropped.
#[must_use]
pub fn open_updates(tail: &str, now: u64) -> Vec<EarlierUpdate> {
    let mut lines = tail.lines();
    if tail.len() >= TAIL_BYTES {
        lines.next();
    }
    let mut open: Vec<EarlierUpdate> = Vec::new();
    for row in lines.filter_map(Row::parse) {
        if !matches!(row.verb, "update" | "downgrade") {
            continue;
        }
        open.retain(|e| !row.touches(e));
        if row.verb == "update"
            && let Some(rrid) = row.rrid
        {
            open.push(EarlierUpdate {
                rrid: rrid.to_owned(),
                user: row.user.to_owned(),
                when: row.when,
                packages: row.packages.iter().map(|p| (*p).to_owned()).collect(),
            });
        }
    }
    open.retain(|e| now.abs_diff(e.when) < MAX_AGE_SECS);
    open.reverse();
    open
}

/// One well-formed row: `when:user:verb[:rrid]:packages`.
struct Row<'a> {
    when: u64,
    user: &'a str,
    verb: &'a str,
    rrid: Option<&'a str>,
    packages: Vec<&'a str>,
}

impl<'a> Row<'a> {
    fn parse(line: &'a str) -> Option<Self> {
        let mut parts = line.splitn(3, ':');
        let (when, user, rest) = (parts.next()?, parts.next()?, parts.next()?);
        let when = when
            .parse::<f64>()
            .ok()
            .filter(|t| t.is_finite() && *t >= 0.0 && *t < i64::MAX as f64)?;
        let (verb, tail) = rest.split_once(':').unwrap_or((rest, ""));
        if verb.is_empty() {
            return None;
        }
        // An RRID holds colons and a package list none.
        let (rrid, packages) = match tail.rsplit_once(':') {
            Some((rrid, packages)) => (Some(rrid).filter(|r| !r.is_empty()), packages),
            None => (None, tail),
        };
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Some(Self {
            when: when as u64,
            user,
            verb,
            rrid,
            packages: packages.split_whitespace().collect(),
        })
    }

    /// Whether this row settles `entry`: the same RRID or a shared package.
    fn touches(&self, entry: &EarlierUpdate) -> bool {
        self.rrid == Some(entry.rrid.as_str())
            || self
                .packages
                .iter()
                .any(|p| entry.packages.iter().any(|q| q == p))
    }
}

impl Target {
    /// Reads the host's history and keeps the updates it records as open
    /// (see [`earlier_updates`](Self::earlier_updates)).
    ///
    /// Best-effort: a timeout, a non-zero exit or a missing file leaves the
    /// list empty and never fails the connect.
    pub async fn read_earlier_updates(&mut self) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let found = match self.run_unlogged(TAIL_COMMAND, READ_LIMIT).await {
            Some(log) if log.exitcode == 0 => open_updates(&log.stdout, now),
            Some(log) => {
                tracing::debug!(host = %self.hostname, exit = log.exitcode, "history not read");
                Vec::new()
            }
            None => {
                tracing::debug!(host = %self.hostname, "history read timed out");
                Vec::new()
            }
        };
        // The session prints each entry as a `warning:` line; this is the log trail.
        for entry in &found {
            tracing::debug!(
                host = %self.hostname, rrid = ?entry.rrid, by = ?entry.user,
                "history records an update with no later downgrade"
            );
        }
        self.earlier_updates = found;
    }

    /// The updates the host's history recorded as open at connect, newest
    /// first; empty before [`read_earlier_updates`](Self::read_earlier_updates).
    #[must_use]
    pub fn earlier_updates(&self) -> &[EarlierUpdate] {
        &self.earlier_updates
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connection::MockConnection;
    use crate::target::test_support::enabled_with;
    use mtui_types::hostlog::CommandLog;

    const NOW: u64 = 1_765_000_000;
    const DAY: u64 = 24 * 60 * 60;

    /// `(rrid, user, when)` of each open entry, newest first.
    fn open(log: &str, now: u64) -> Vec<(String, String, u64)> {
        open_updates(log, now)
            .into_iter()
            .map(|e| (e.rrid, e.user, e.when))
            .collect()
    }

    fn row(when: u64, user: &str, rest: &str) -> String {
        format!("{when}:{user}:{rest}\n")
    }

    #[test]
    fn open_updates_table() {
        let t = NOW - 100;
        let a = "SUSE:Maintenance:1:2";
        let b = "SUSE:Maintenance:3:4";
        type Case = (&'static str, String, Vec<(&'static str, &'static str, u64)>);
        let cases: Vec<Case> = vec![
            (
                "an open update is reported, packages split from the RRID's right",
                row(t, "alice", &format!("update:{a}:pkg-a pkg-b")),
                vec![(a, "alice", t)],
            ),
            (
                "a same-RRID downgrade by another user closes it",
                row(t, "alice", &format!("update:{a}:pkg-a"))
                    + &row(t + 1, "bob", &format!("downgrade:{a}:other")),
                vec![],
            ),
            (
                "a different-RRID downgrade with an overlapping package closes it",
                row(t, "alice", &format!("update:{a}:pkg-a pkg-b"))
                    + &row(t + 1, "bob", &format!("downgrade:{b}:pkg-b pkg-c")),
                vec![],
            ),
            (
                "a disjoint downgrade leaves it open",
                row(t, "alice", &format!("update:{a}:pkg-a"))
                    + &row(t + 1, "bob", &format!("downgrade:{b}:pkg-z")),
                vec![(a, "alice", t)],
            ),
            (
                "an earlier downgrade leaves it open, even with a later clock",
                row(t + 50, "bob", &format!("downgrade:{a}:pkg-a"))
                    + &row(t, "alice", &format!("update:{a}:pkg-a")),
                vec![(a, "alice", t)],
            ),
            (
                "a later downgrade closes it, even with an earlier clock",
                row(t, "alice", &format!("update:{a}:pkg-a"))
                    + &row(t - 50, "bob", &format!("downgrade:{a}:pkg-a")),
                vec![],
            ),
            (
                "a re-run keeps the latest user and time",
                row(t - 10, "alice", &format!("update:{a}:pkg-a"))
                    + &row(t, "bob", &format!("update:{a}:pkg-a")),
                vec![(a, "bob", t)],
            ),
            (
                "an overlapping update supersedes it",
                row(t - 10, "alice", &format!("update:{a}:pkg-a pkg-b"))
                    + &row(t, "bob", &format!("update:{b}:pkg-b")),
                vec![(b, "bob", t)],
            ),
            (
                "an update without an RRID opens nothing but supersedes",
                row(t - 10, "alice", &format!("update:{a}:pkg-a")) + &row(t, "bob", "update:pkg-a"),
                vec![],
            ),
            (
                "prepare, install and uninstall rows are ignored",
                row(t, "alice", &format!("update:{a}:pkg-a"))
                    + &row(t + 1, "bob", "prepare:pkg-a")
                    + &row(t + 2, "bob", "install:pkg-a")
                    + &row(t + 3, "bob", "uninstall:pkg-a"),
                vec![(a, "alice", t)],
            ),
            (
                "malformed lines are skipped",
                row(t, "alice", &format!("update:{a}:pkg-a"))
                    + "garbage\n"
                    + "1:bob\n"
                    + &format!("soon:bob:downgrade:{a}:pkg-a\n")
                    + &row(t + 1, "bob", &format!(":{a}:pkg-a"))
                    + "\n",
                vec![(a, "alice", t)],
            ),
            (
                "a non-finite or out-of-range timestamp is skipped",
                format!("inf:bob:update:{a}:pkg-a\n")
                    + &format!("1e400:bob:update:{b}:pkg-b\n")
                    + "1e30:bob:update:SUSE:Maintenance:5:6:pkg-c\n",
                vec![],
            ),
            (
                "a row dated 14 days or more ahead of the reader is dropped",
                format!("9000000000000000000:bob:update:{b}:pkg-b\n")
                    + &row(NOW + MAX_AGE_SECS, "bob", &format!("update:{a}:pkg-a"))
                    + &row(
                        NOW + MAX_AGE_SECS - 1,
                        "carol",
                        "update:SUSE:Maintenance:5:6:pkg-c",
                    ),
                vec![("SUSE:Maintenance:5:6", "carol", NOW + MAX_AGE_SECS - 1)],
            ),
            (
                "newest first",
                row(t - 10, "alice", &format!("update:{a}:pkg-a"))
                    + &row(t, "bob", &format!("update:{b}:pkg-b")),
                vec![(b, "bob", t), (a, "alice", t - 10)],
            ),
        ];
        for (name, log, want) in cases {
            let want: Vec<(String, String, u64)> = want
                .into_iter()
                .map(|(r, u, w)| (r.to_owned(), u.to_owned(), w))
                .collect();
            assert_eq!(open(&log, NOW), want, "{name}");
        }
    }

    #[test]
    fn open_updates_keeps_the_packages() {
        let log = row(NOW, "alice", "update:SUSE:Maintenance:1:2:pkg-a  pkg-b");
        let got = open_updates(&log, NOW);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].packages, ["pkg-a", "pkg-b"]);
    }

    #[test]
    fn open_updates_skips_non_utf8_lines() {
        let mut bytes = b"17\xff6:bob:downgrade:SUSE:Maintenance:1:2:pkg-a\n".to_vec();
        bytes.splice(
            0..0,
            row(NOW, "alice", "update:SUSE:Maintenance:1:2:pkg-a").into_bytes(),
        );
        bytes.extend_from_slice(b"\xfe\xff:\xff\n");
        let log = String::from_utf8_lossy(&bytes);
        assert_eq!(
            open(&log, NOW),
            [("SUSE:Maintenance:1:2".to_owned(), "alice".to_owned(), NOW)]
        );
    }

    #[test]
    fn open_updates_age_boundary() {
        let log = |when| row(when, "alice", "update:SUSE:Maintenance:1:2:pkg-a");
        assert!(open(&log(NOW - 14 * DAY), NOW).is_empty());
        assert_eq!(open(&log(NOW - 14 * DAY + 1), NOW).len(), 1);
    }

    #[test]
    fn open_updates_drops_a_partial_first_line_only_at_the_cap() {
        // The open row first, then ignored rows and a malformed tail up to `len`.
        let at = |len: usize| {
            let mut s = row(NOW, "alice", "update:SUSE:Maintenance:1:2:pkg-a");
            let filler = row(NOW, "bob", "prepare:pkg-z");
            while s.len() + filler.len() <= len {
                s.push_str(&filler);
            }
            let rest = len - s.len();
            s.push_str(&"x".repeat(rest));
            s
        };
        let full = at(TAIL_BYTES);
        assert_eq!(full.len(), TAIL_BYTES);
        assert!(open(&full, NOW).is_empty(), "the cut first line was read");
        let short = at(TAIL_BYTES - 1);
        assert_eq!(
            open(&short, NOW).len(),
            1,
            "a whole file lost its first row"
        );
    }

    #[tokio::test]
    async fn read_earlier_updates_runs_one_command() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let stdout = row(now, "alice", "update:SUSE:Maintenance:1:2:pkg-a");
        let conn = MockConnection::new("h").with_response(
            TAIL_COMMAND,
            CommandLog::new(TAIL_COMMAND, stdout, "", 0, 0),
        );
        let handle = conn.clone();
        let mut t = enabled_with(conn);

        t.read_earlier_updates().await;

        let got: Vec<&str> = t
            .earlier_updates()
            .iter()
            .map(|e| e.rrid.as_str())
            .collect();
        assert_eq!(got, ["SUSE:Maintenance:1:2"]);
        assert_eq!(handle.commands(), [TAIL_COMMAND]);
        assert!(handle.sftp_ops().is_empty(), "{:?}", handle.sftp_ops());
        assert!(t.out().is_empty(), "the read was logged");
    }

    #[tokio::test]
    async fn read_earlier_updates_ignores_a_failed_read() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let stdout = row(now, "alice", "update:SUSE:Maintenance:1:2:pkg-a");
        let conn = MockConnection::new("h").with_response(
            TAIL_COMMAND,
            CommandLog::new(TAIL_COMMAND, stdout, "", -1, 0),
        );
        let mut t = enabled_with(conn);

        t.read_earlier_updates().await;

        assert!(t.earlier_updates().is_empty());
    }
}
