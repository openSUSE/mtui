//! The rows of a host's `/var/log/mtui.log`, and the updates an earlier
//! session may have left applied, read from them at connect.
//!
//! An `update` row records a dispatch, not an outcome, so an open entry says
//! only that the update may still be applied. A `downgrade-sent` row records
//! a dispatched rollback and a `downgrade` row a verified one; only the latter
//! settles an entry. A `prepare` row naming an RRID opens an entry for the
//! packages it installed, which a later `update` absorbs and an `uninstall`
//! of all its packages settles; an `uninstall-sent` row settles nothing.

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

/// The verb of an `update` row.
pub const UPDATE: &str = "update";

/// The verb of a `prepare` row.
pub const PREPARE: &str = "prepare";

/// The verb of an `uninstall` row.
pub const UNINSTALL: &str = "uninstall";

/// The verb of a row naming a host whose rollback was verified.
pub const DOWNGRADE: &str = "downgrade";

/// The verb of a row naming a host a downgrade command was sent to.
pub const DOWNGRADE_SENT: &str = "downgrade-sent";

/// The verb of a row naming a host an uninstall command was sent to; the
/// `uninstall` row follows only where its check and reboot passed.
pub const UNINSTALL_SENT: &str = "uninstall-sent";

/// The fields of a workflow op's row, `op[:id]:pkg-a pkg-b`, for
/// [`Target::add_history`].
#[must_use]
pub fn op_fields(op: &str, id: Option<&str>, packages: &[String]) -> Vec<String> {
    let mut fields = vec![op.to_owned()];
    if let Some(id) = id {
        fields.push(id.to_owned());
    }
    fields.push(packages.join(" "));
    fields
}

/// Who wrote a row, and when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attempt {
    /// The session user that wrote the row.
    pub user: String,
    /// The row's timestamp, in epoch seconds of the writer's clock.
    pub when: u64,
}

/// Which row opened an [`EarlierUpdate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EarlierKind {
    /// An `update` row.
    Update,
    /// A `prepare` row naming an RRID.
    Prepare,
}

/// An `update` or RRID-naming `prepare` row of the host's history that no
/// later row settles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EarlierUpdate {
    /// Which row opened it.
    pub kind: EarlierKind,
    /// The RRID the row names, as written.
    pub rrid: String,
    /// The session user that wrote the row.
    pub user: String,
    /// The row's timestamp, in epoch seconds of the writer's clock.
    pub when: u64,
    /// The packages the row names; for a prepare, those no `uninstall` removed.
    pub packages: Vec<String>,
    /// The latest later `downgrade-sent` row touching an update, which settles
    /// nothing; always `None` for a prepare.
    pub rollback_sent: Option<Attempt>,
}

/// The `update` and `prepare` entries of `tail` still open, newest first,
/// dropping those at least [`MAX_AGE_SECS`] away from `now` in either
/// direction.
///
/// A `downgrade` row touching an entry closes it, and an `update` row touching
/// one supersedes it. A `prepare` row opens nothing for an RRID with an open
/// update and merges into an open prepare of its RRID; an `uninstall` row
/// removes its packages from a prepare. Neither touches an update.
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
        if row.verb == DOWNGRADE_SENT {
            for entry in open
                .iter_mut()
                .filter(|e| e.kind == EarlierKind::Update && row.touches(e))
            {
                entry.rollback_sent = Some(Attempt {
                    user: row.user.to_owned(),
                    when: row.when,
                });
            }
            continue;
        }
        if row.verb == UNINSTALL {
            for entry in open.iter_mut().filter(|e| e.kind == EarlierKind::Prepare) {
                entry
                    .packages
                    .retain(|p| !row.packages.contains(&p.as_str()));
            }
            open.retain(|e| !e.packages.is_empty());
            continue;
        }
        if row.verb == PREPARE {
            let Some(rrid) = row.rrid else { continue };
            if open
                .iter()
                .any(|e| e.kind == EarlierKind::Update && e.rrid == rrid)
            {
                continue;
            }
            let mut entry = row.entry(EarlierKind::Prepare, rrid);
            if let Some(at) = open
                .iter()
                .position(|e| e.kind == EarlierKind::Prepare && e.rrid == rrid)
            {
                let mut packages = open.remove(at).packages;
                for p in entry.packages {
                    if !packages.contains(&p) {
                        packages.push(p);
                    }
                }
                entry.packages = packages;
            }
            open.push(entry);
            continue;
        }
        if row.verb != UPDATE && row.verb != DOWNGRADE {
            continue;
        }
        open.retain(|e| !row.touches(e));
        if row.verb == UPDATE
            && let Some(rrid) = row.rrid
        {
            open.push(row.entry(EarlierKind::Update, rrid));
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

    fn entry(&self, kind: EarlierKind, rrid: &str) -> EarlierUpdate {
        EarlierUpdate {
            kind,
            rrid: rrid.to_owned(),
            user: self.user.to_owned(),
            when: self.when,
            packages: self.packages.iter().map(|p| (*p).to_owned()).collect(),
            rollback_sent: None,
        }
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
    /// Reads the host's history and keeps the updates and prepares it records as open
    /// (see [`earlier_updates`](Self::earlier_updates)), and when it records
    /// any, the pool claim (see [`earlier_claim`](Self::earlier_claim)).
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
                host = %self.hostname, kind = ?entry.kind, rrid = ?entry.rrid, by = ?entry.user,
                "history records an entry nothing later settled"
            );
        }
        self.earlier_claim = if found.is_empty() {
            None
        } else {
            self.try_lock_status(true).await.ok()
        };
        self.earlier_updates = found;
    }

    /// The updates the host's history recorded as open at connect, newest
    /// first; empty before [`read_earlier_updates`](Self::read_earlier_updates).
    #[must_use]
    pub fn earlier_updates(&self) -> &[EarlierUpdate] {
        &self.earlier_updates
    }

    /// The host's pool claim as read beside a non-empty history, or `None`
    /// when the history was empty or the claim unreadable.
    #[must_use]
    pub fn earlier_claim(&self) -> Option<&super::LockRow> {
        self.earlier_claim.as_ref()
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
    fn a_sent_downgrade_annotates_without_settling() {
        let t = NOW - 100;
        let a = "SUSE:Maintenance:1:2";
        let b = "SUSE:Maintenance:3:4";
        let sent = |user: &str, when| {
            Some(Attempt {
                user: user.to_owned(),
                when,
            })
        };
        type Case = (&'static str, String, Vec<(&'static str, Option<Attempt>)>);
        let cases: Vec<Case> = vec![
            (
                "a sent downgrade leaves it open, naming who sent it",
                row(t, "alice", &format!("update:{a}:pkg-a"))
                    + &row(t + 1, "bob", &format!("downgrade-sent:{a}:pkg-a")),
                vec![(a, sent("bob", t + 1))],
            ),
            (
                "a sent downgrade of a shared package annotates it",
                row(t, "alice", &format!("update:{a}:pkg-a pkg-b"))
                    + &row(t + 1, "bob", "downgrade-sent:pkg-b"),
                vec![(a, sent("bob", t + 1))],
            ),
            (
                "a verified downgrade after the sent one closes it",
                row(t, "alice", &format!("update:{a}:pkg-a"))
                    + &row(t + 1, "bob", &format!("downgrade-sent:{a}:pkg-a"))
                    + &row(t + 2, "bob", &format!("downgrade:{a}:pkg-a")),
                vec![],
            ),
            (
                "a disjoint sent downgrade does not annotate it",
                row(t, "alice", &format!("update:{a}:pkg-a"))
                    + &row(t + 1, "bob", &format!("downgrade-sent:{b}:pkg-z")),
                vec![(a, None)],
            ),
            (
                "an update re-run after the sent downgrade clears it",
                row(t, "alice", &format!("update:{a}:pkg-a"))
                    + &row(t + 1, "bob", &format!("downgrade-sent:{a}:pkg-a"))
                    + &row(t + 2, "carol", &format!("update:{a}:pkg-a")),
                vec![(a, None)],
            ),
            (
                "the latest sent downgrade is named",
                row(t, "alice", &format!("update:{a}:pkg-a"))
                    + &row(t + 1, "bob", &format!("downgrade-sent:{a}:pkg-a"))
                    + &row(t + 2, "carol", &format!("downgrade-sent:{a}:pkg-a")),
                vec![(a, sent("carol", t + 2))],
            ),
        ];
        for (name, log, want) in cases {
            let got: Vec<(String, Option<Attempt>)> = open_updates(&log, NOW)
                .into_iter()
                .map(|e| (e.rrid, e.rollback_sent))
                .collect();
            let want: Vec<(String, Option<Attempt>)> =
                want.into_iter().map(|(r, s)| (r.to_owned(), s)).collect();
            assert_eq!(got, want, "{name}");
        }
    }

    #[test]
    fn open_prepares_table() {
        use EarlierKind::{Prepare, Update};
        let t = NOW - 100;
        let a = "SUSE:Maintenance:1:2";
        let b = "SUSE:Maintenance:3:4";
        type Case = (
            &'static str,
            String,
            Vec<(EarlierKind, &'static str, &'static str, u64, &'static str)>,
        );
        let cases: Vec<Case> = vec![
            (
                "a prepare naming an RRID opens a prepare entry",
                row(t, "alice", &format!("prepare:{a}:pkg-a pkg-b")),
                vec![(Prepare, a, "alice", t, "pkg-a pkg-b")],
            ),
            (
                "a prepare without an RRID opens nothing",
                row(t, "alice", "prepare:pkg-a pkg-b"),
                vec![],
            ),
            (
                "a later update of the RRID absorbs the prepare",
                row(t, "alice", &format!("prepare:{a}:pkg-a pkg-b"))
                    + &row(t + 1, "alice", &format!("update:{a}:pkg-a pkg-b")),
                vec![(Update, a, "alice", t + 1, "pkg-a pkg-b")],
            ),
            (
                "a later update of a shared package absorbs the prepare",
                row(t, "alice", &format!("prepare:{a}:pkg-a pkg-b"))
                    + &row(t + 1, "bob", &format!("update:{b}:pkg-b")),
                vec![(Update, b, "bob", t + 1, "pkg-b")],
            ),
            (
                "a prepare of an RRID with an open update opens nothing",
                row(t, "alice", &format!("update:{a}:pkg-a"))
                    + &row(t + 1, "alice", &format!("prepare:{a}:pkg-a pkg-b")),
                vec![(Update, a, "alice", t, "pkg-a")],
            ),
            (
                "an uninstall removes its packages from the prepare",
                row(t, "alice", &format!("prepare:{a}:pkg-a pkg-b"))
                    + &row(t + 1, "bob", "uninstall:pkg-b"),
                vec![(Prepare, a, "alice", t, "pkg-a")],
            ),
            (
                "an uninstall of all its packages settles the prepare",
                row(t, "alice", &format!("prepare:{a}:pkg-a pkg-b"))
                    + &row(t + 1, "bob", "uninstall:pkg-a")
                    + &row(t + 2, "bob", "uninstall:pkg-b pkg-c"),
                vec![],
            ),
            (
                "a sent uninstall settles nothing",
                row(t, "alice", &format!("prepare:{a}:pkg-a"))
                    + &row(t + 1, "bob", "uninstall-sent:pkg-a"),
                vec![(Prepare, a, "alice", t, "pkg-a")],
            ),
            (
                "an uninstall does not settle an update",
                row(t, "alice", &format!("update:{a}:pkg-a"))
                    + &row(t + 1, "bob", "uninstall:pkg-a"),
                vec![(Update, a, "alice", t, "pkg-a")],
            ),
            (
                "a verified downgrade settles the prepare",
                row(t, "alice", &format!("prepare:{a}:pkg-a"))
                    + &row(t + 1, "bob", &format!("downgrade:{b}:pkg-a")),
                vec![],
            ),
            (
                "a sent downgrade neither settles nor annotates the prepare",
                row(t, "alice", &format!("prepare:{a}:pkg-a"))
                    + &row(t + 1, "bob", &format!("downgrade-sent:{a}:pkg-a")),
                vec![(Prepare, a, "alice", t, "pkg-a")],
            ),
            (
                "a re-run merges the packages, keeping the latest user and time",
                row(t - 10, "alice", &format!("prepare:{a}:pkg-a pkg-b"))
                    + &row(t - 5, "carol", &format!("prepare:{b}:pkg-z"))
                    + &row(t, "bob", &format!("prepare:{a}:pkg-b pkg-c")),
                vec![
                    (Prepare, a, "bob", t, "pkg-a pkg-b pkg-c"),
                    (Prepare, b, "carol", t - 5, "pkg-z"),
                ],
            ),
            (
                "a prepare does not touch another RRID's update",
                row(t, "alice", &format!("update:{a}:pkg-a"))
                    + &row(t + 1, "bob", &format!("prepare:{b}:pkg-a")),
                vec![
                    (Prepare, b, "bob", t + 1, "pkg-a"),
                    (Update, a, "alice", t, "pkg-a"),
                ],
            ),
        ];
        for (name, log, want) in cases {
            let got: Vec<(EarlierKind, String, String, u64, String)> = open_updates(&log, NOW)
                .into_iter()
                .map(|e| {
                    assert_eq!(e.rollback_sent, None, "{name}");
                    (e.kind, e.rrid, e.user, e.when, e.packages.join(" "))
                })
                .collect();
            let want: Vec<(EarlierKind, String, String, u64, String)> = want
                .into_iter()
                .map(|(k, r, u, w, p)| (k, r.to_owned(), u.to_owned(), w, p.to_owned()))
                .collect();
            assert_eq!(got, want, "{name}");
        }
    }

    #[test]
    fn op_fields_name_the_id_only_when_given() {
        let packages = ["pkg-a".to_owned(), "pkg-b".to_owned()];
        assert_eq!(
            op_fields(DOWNGRADE_SENT, Some("SUSE:Maintenance:1:2"), &packages),
            ["downgrade-sent", "SUSE:Maintenance:1:2", "pkg-a pkg-b"]
        );
        assert_eq!(
            op_fields("prepare", None, &packages),
            ["prepare", "pkg-a pkg-b"]
        );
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
        assert!(t.out().is_empty(), "the read was logged");
    }

    /// A leased pool claim of `rrid` by `user`, renewed at `mtime` by a host
    /// whose clock reads `host_now`.
    fn claimed(
        conn: MockConnection,
        user: &str,
        rrid: &str,
        mtime: u64,
        host_now: u64,
    ) -> MockConnection {
        conn.with_file(
            crate::target::locks::POOL_LOCK_PATH,
            format!("{mtime}:{user}:1:mtui pool {rrid} [{rrid}] lease=abc\n"),
        )
        .with_mtime(crate::target::locks::POOL_LOCK_PATH, mtime)
        .with_host_time(host_now)
    }

    #[tokio::test]
    async fn read_earlier_updates_reads_the_pool_claim_beside_an_open_entry() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let stdout = row(now, "alice", "update:SUSE:Maintenance:1:2:pkg-a");
        let conn = MockConnection::new("h").with_response(
            TAIL_COMMAND,
            CommandLog::new(TAIL_COMMAND, stdout, "", 0, 0),
        );
        let conn = claimed(conn, "alice", "SUSE:Maintenance:1:2", now - 300, now);
        let mut t = enabled_with(conn);

        t.read_earlier_updates().await;

        let claim = t.earlier_claim().expect("the claim was read");
        assert_eq!(
            (claim.locked_by.as_str(), claim.comment.as_str()),
            ("alice", "SUSE:Maintenance:1:2")
        );
        assert_eq!(claim.lease, Some(crate::LeaseState::Live));
        assert_eq!(claim.lease_age_secs, Some(300));
    }

    #[tokio::test]
    async fn read_earlier_updates_with_nothing_open_reads_no_claim() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let stdout = format!(
            "{}{}",
            row(now, "alice", "update:SUSE:Maintenance:1:2:pkg-a"),
            row(now, "alice", "downgrade:SUSE:Maintenance:1:2:pkg-a")
        );
        let conn = MockConnection::new("h").with_response(
            TAIL_COMMAND,
            CommandLog::new(TAIL_COMMAND, stdout, "", 0, 0),
        );
        let conn = claimed(conn, "alice", "SUSE:Maintenance:1:2", now - 300, now);
        let handle = conn.clone();
        let mut t = enabled_with(conn);

        t.read_earlier_updates().await;

        assert!(
            t.earlier_updates().is_empty(),
            "fixture must settle the entry"
        );
        assert!(t.earlier_claim().is_none());
        assert_eq!(handle.commands(), [TAIL_COMMAND]);
        assert!(handle.sftp_ops().is_empty(), "{:?}", handle.sftp_ops());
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
