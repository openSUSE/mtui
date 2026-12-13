//! `leftover-vacuous` and `leftover-mark-after-prepare` judged from the
//! document alone: the quoted `(log:<host>:<n>)` entry numbers order a
//! host's blocks where no command protocol is at hand.

use std::collections::{BTreeMap, BTreeSet};

use super::blocks::{QuotedBlock, quoted_blocks};
use super::classify::{Class, basename, classify_simple, parse_commands, verb};
use super::evidence::{block_output, same_host};
use crate::report_document::ReportDocument;
use crate::report_document::check::{Finding, FindingCode};

/// What every finding judged from the document alone ends with.
const FROM_QUOTES: &str =
    "(judged from the quoted entry numbers: this copy's host log is not in this session)";

/// The file the last `leftover mark: <n> lines in <file>` line of `stdout`
/// names: the mark a `--mark` run wrote.
#[must_use]
pub fn marked_file(stdout: &str) -> Option<&str> {
    stdout.lines().rev().find_map(|l| {
        l.strip_prefix("leftover mark: ")
            .and_then(|r| r.split_once(" lines in "))
            .map(|(_, f)| f)
    })
}

/// The file a leftover check's `command` names after `--leftover`: the
/// check prints no file name.
#[must_use]
pub fn leftover_file(command: &str) -> Option<&str> {
    command
        .split_whitespace()
        .skip_while(|w| *w != "--leftover")
        .nth(1)
        .map(|f| f.trim_matches(['\'', '"']))
}

/// A finding about one quoted block, with the host and entry its header names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuoteFinding {
    /// The host the block's header names.
    pub host: String,
    /// The protocol entry the block's header names.
    pub entry: usize,
    /// What was found.
    pub finding: Finding,
}

/// `leftover-vacuous` and `leftover-mark-after-prepare` of every quoted
/// `--leftover` block, each host's blocks (short and full names as one)
/// ordered by the entry numbers they quote; an entry quoted twice is judged
/// once, at its first quote. A block not quoted is not guessed at, and no
/// time is read.
#[must_use]
pub fn leftover_quote_findings(doc: &ReportDocument) -> Vec<QuoteFinding> {
    let packages: BTreeSet<&str> = doc
        .install
        .targets
        .iter()
        .flat_map(|t| t.binaries.keys().map(String::as_str))
        .collect();
    let quoted = quoted_blocks(doc);
    let mut hosts: Vec<BTreeMap<usize, &QuotedBlock>> = Vec::new();
    for b in &quoted {
        match hosts.iter_mut().find(|h| {
            h.values()
                .next()
                .is_some_and(|f| same_host(&f.host, &b.host))
        }) {
            Some(host) => {
                host.entry(b.entry).or_insert(b);
            }
            None => hosts.push(BTreeMap::from([(b.entry, b)])),
        }
    }
    let mut out = Vec::new();
    for host in &hosts {
        for (&n, b) in host {
            let Some(file) = leftover_file(b.command()) else {
                continue;
            };
            let stdout = stdout(b);
            let mut push = |code, message: String| {
                out.push(QuoteFinding {
                    host: b.host.clone(),
                    entry: n,
                    finding: Finding::new(
                        code,
                        b.pointer.clone(),
                        format!("{} entry {n}: {message} {FROM_QUOTES}", b.host),
                    ),
                });
            };
            if let Some(why) = late_mark(host, n, file, &stdout, &packages) {
                push(
                    FindingCode::LeftoverMarkAfterPrepare,
                    format!(
                        "the leftover check's mark was {why}, so it cannot show their packages \
                         gone; show them gone with `rpm -q`"
                    ),
                );
            }
            if let Some(from) = vacuous_from(host, n, file, &stdout) {
                push(
                    FindingCode::LeftoverVacuous,
                    format!(
                        "the leftover check's mark was written {from}, so nothing ran in \
                         between and it shows nothing; take the mark before prepare"
                    ),
                );
            }
        }
    }
    out
}

/// The stdout a block quotes.
fn stdout(b: &QuotedBlock) -> String {
    block_output(b).0.join("\n")
}

/// Where the mark of the check at entry `n` was written, when nothing ran
/// between it and the check.
fn vacuous_from(
    host: &BTreeMap<usize, &QuotedBlock>,
    n: usize,
    file: &str,
    stdout: &str,
) -> Option<String> {
    let (before, _) = stdout.split_once("leftover since the mark")?;
    if marked_file(before) == Some(file) {
        return Some("in the same command".to_owned());
    }
    let previous = host.get(&n.checked_sub(1)?)?;
    (marked_file(&self::stdout(previous)) == Some(file))
        .then(|| format!("by the entry right before it ({})", n - 1))
}

/// Why the mark of the check at entry `n` is late: the last quoted mark run
/// of `file` before it comes after a quoted block that patches or installs
/// one of `packages`.
fn late_mark(
    host: &BTreeMap<usize, &QuotedBlock>,
    n: usize,
    file: &str,
    stdout: &str,
    packages: &BTreeSet<&str>,
) -> Option<String> {
    if !stdout
        .lines()
        .any(|l| l.starts_with("leftover since the mark"))
    {
        return None;
    }
    let (&m, _) = host
        .range(..n)
        .rev()
        .find(|(_, b)| marked_file(&self::stdout(b)) == Some(file))?;
    let (&p, _) = host.range(..m).find(|(_, b)| prepares(b, packages))?;
    Some(format!(
        "written by entry {m}, after the prepare or update of entry {p}"
    ))
}

/// Whether `b` applied a patch to the host or an install of one of
/// `packages`: a dry run or a failed block applied nothing.
fn prepares(b: &QuotedBlock, packages: &BTreeSet<&str>) -> bool {
    // zypper's 102 and 103 report a successful run that wants a reboot or a restart.
    if block_output(b)
        .1
        .is_some_and(|code| !matches!(code, 0 | 102 | 103))
    {
        return false;
    }
    parse_commands(b.command()).iter().any(|c| {
        let dry = c.words[1..].iter().any(|a| a == "--dry-run" || a == "-D");
        !dry && (classify_simple(&c.words) == Some(Class::Update) || installs(&c.words, packages))
    })
}

/// Whether a simple command installs one of `packages`, named alone or as
/// `name=<version>`; a rollback installs nothing.
fn installs(words: &[String], packages: &BTreeSet<&str>) -> bool {
    let args = &words[1..];
    if args.iter().any(|a| a == "--oldpackage") {
        return false;
    }
    let operands = match basename(&words[0]) {
        "zypper" if matches!(verb(args), "in" | "install") => args,
        "transactional-update" => {
            let Some(at) = args
                .windows(2)
                .position(|w| w[0] == "pkg" && matches!(w[1].as_str(), "in" | "install"))
            else {
                return false;
            };
            &args[at + 2..]
        }
        _ => return false,
    };
    operands
        .iter()
        .filter(|a| !a.starts_with('-'))
        .any(|a| packages.contains(a.split_once('=').map_or(a.as_str(), |(name, _)| name)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report_document::lint::testkit::*;

    fn mark(host: &str, n: usize, file: &str) -> String {
        block(
            host,
            n,
            &format!("sh host_baseline_check.sh --mark {file}"),
            &format!("leftover mark: 812 lines in {file}\n"),
            0,
        )
    }

    fn check(host: &str, n: usize) -> String {
        block(
            host,
            n,
            "sh host_baseline_check.sh --leftover /var/tmp/m1",
            "mark taken unknown\nleftover since the mark: none\n",
            0,
        )
    }

    fn prepare(n: usize, cmd: &str) -> String {
        block(HOST, n, cmd, "done\n", 0)
    }

    /// The findings of `prepare_block` quoted as entry 2, before a mark at 3
    /// and its check at 9.
    fn before_the_mark(prepare_block: String) -> Vec<(FindingCode, usize)> {
        found(&[prepare_block, mark(HOST, 3, "/var/tmp/m1"), check(HOST, 9)])
    }

    /// The leftover findings of a report whose regression comment quotes
    /// `blocks`, as `(code, entry)`.
    fn found(blocks: &[String]) -> Vec<(FindingCode, usize)> {
        let mut v = clean();
        v["testing"]["regression"]["comment"] = json!(regression(blocks));
        let doc: ReportDocument = v.to_string().parse().unwrap();
        leftover_quote_findings(&doc)
            .into_iter()
            .map(|q| (q.finding.code, q.entry))
            .collect()
    }

    const VACUOUS: FindingCode = FindingCode::LeftoverVacuous;
    const LATE: FindingCode = FindingCode::LeftoverMarkAfterPrepare;
    const PREPARE: &str = "zypper -n in -y -l examplepkg";

    /// Mutations caught: the rule dropped, or the entry before the mark
    /// taken as the pair.
    #[test]
    fn a_check_right_after_its_quoted_mark_is_vacuous() {
        assert_eq!(
            found(&[mark(HOST, 4, "/var/tmp/m1"), check(HOST, 5)]),
            [(VACUOUS, 5)]
        );
        assert_eq!(found(&[mark(HOST, 3, "/var/tmp/m1"), check(HOST, 5)]), []);
    }

    #[test]
    fn the_finding_names_the_host_entry_and_how_it_was_judged() {
        let mut v = clean();
        v["testing"]["regression"]["comment"] =
            json!(regression(&[mark(HOST, 4, "/var/tmp/m1"), check(HOST, 5)]));
        let doc: ReportDocument = v.to_string().parse().unwrap();
        let found = leftover_quote_findings(&doc);
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].host.as_str(), found[0].entry), (HOST, 5));
        assert_eq!(found[0].finding.pointer, REGRESSION);
        assert_eq!(
            found[0].finding.message,
            format!(
                "{HOST} entry 5: the leftover check's mark was written by the entry right \
                 before it (4), so nothing ran in between and it shows nothing; take the mark \
                 before prepare (judged from the quoted entry numbers: this copy's host log is \
                 not in this session)"
            )
        );
    }

    /// Mutation caught: a mark of any file paired with the check.
    #[test]
    fn a_mark_of_another_file_is_not_this_checks_mark() {
        assert_eq!(found(&[mark(HOST, 4, "/var/tmp/m2"), check(HOST, 5)]), []);
    }

    /// Mutations caught: the same-command case dropped, or the order of its
    /// lines ignored.
    #[test]
    fn a_mark_in_the_same_command_is_vacuous() {
        let both = |out: &str| {
            block(
                HOST,
                5,
                "sh h.sh --mark /var/tmp/m1; sh host_baseline_check.sh --leftover /var/tmp/m1",
                out,
                0,
            )
        };
        assert_eq!(
            found(&[both(
                "leftover mark: 812 lines in /var/tmp/m1\nleftover since the mark: none\n"
            )]),
            [(VACUOUS, 5)]
        );
        assert_eq!(
            found(&[both(
                "leftover since the mark: none\nleftover mark: 812 lines in /var/tmp/m1\n"
            )]),
            []
        );
    }

    /// Mutation caught: the nearest earlier quoted mark taken as entry n-1.
    #[test]
    fn an_unquoted_previous_entry_is_not_guessed() {
        assert_eq!(found(&[mark(HOST, 2, "/var/tmp/m1"), check(HOST, 5)]), []);
        assert_eq!(found(&[check(HOST, 5)]), []);
    }

    /// Mutations caught: the rule dropped, or the order of prepare and mark
    /// ignored.
    #[test]
    fn a_mark_quoted_after_the_prepare_is_late() {
        assert_eq!(
            found(&[
                prepare(2, PREPARE),
                mark(HOST, 3, "/var/tmp/m1"),
                check(HOST, 9)
            ]),
            [(LATE, 9)]
        );
        assert_eq!(
            found(&[
                mark(HOST, 2, "/var/tmp/m1"),
                prepare(3, PREPARE),
                check(HOST, 9)
            ]),
            []
        );
        assert_eq!(
            found(&[
                prepare(2, "zypper -n patch"),
                mark(HOST, 3, "/var/tmp/m1"),
                check(HOST, 9)
            ]),
            [(LATE, 9)],
            "a patch is an update"
        );
        assert_eq!(
            found(&[
                prepare(
                    2,
                    "transactional-update -n pkg install examplepkg=1.2.3-1.1"
                ),
                mark(HOST, 3, "/var/tmp/m1"),
                check(HOST, 9)
            ]),
            [(LATE, 9)],
            "a transactional install of name=version"
        );
    }

    /// The last mark run before the check decides. Mutation caught: the
    /// first mark run taken.
    #[test]
    fn the_last_quoted_mark_decides() {
        assert_eq!(
            found(&[
                mark(HOST, 1, "/var/tmp/m1"),
                prepare(2, PREPARE),
                mark(HOST, 3, "/var/tmp/m1"),
                check(HOST, 9)
            ]),
            [(LATE, 9)]
        );
    }

    /// Mutation caught: any install counted as the prepare.
    #[test]
    fn an_install_of_an_unrelated_package_is_no_prepare() {
        for cmd in ["zypper -n in -y vim", "zypper -n se examplepkg"] {
            assert_eq!(
                found(&[
                    prepare(2, cmd),
                    mark(HOST, 3, "/var/tmp/m1"),
                    check(HOST, 9)
                ]),
                [],
                "{cmd}"
            );
        }
    }

    /// Mutation caught: the rollback and dry-run exclusion dropped.
    #[test]
    fn a_rollback_is_no_prepare() {
        for cmd in [
            "zypper -n in -C --force-resolution --oldpackage -y examplepkg=1.2.2-1.1",
            "zypper -n in --dry-run examplepkg",
        ] {
            assert_eq!(
                found(&[
                    prepare(2, cmd),
                    mark(HOST, 3, "/var/tmp/m1"),
                    check(HOST, 9)
                ]),
                [],
                "{cmd}"
            );
        }
    }

    /// A dry run applies nothing, whatever it runs. Mutation caught: the
    /// dry-run exclusion confined to installs.
    #[test]
    fn a_dry_run_patch_is_no_prepare() {
        for cmd in ["zypper -n patch --dry-run", "zypper -n patch -D"] {
            assert_eq!(before_the_mark(prepare(2, cmd)), [], "{cmd}");
        }
        assert_eq!(before_the_mark(prepare(2, "zypper -n patch")), [(LATE, 9)]);
    }

    /// Only a block that applied counts, zypper's 102 and 103 included.
    /// Mutations caught: the exit code ignored, or 102/103 read as failures.
    #[test]
    fn a_failed_block_is_no_prepare() {
        assert_eq!(before_the_mark(block(HOST, 2, PREPARE, "done\n", 104)), []);
        for code in [102, 103] {
            assert_eq!(
                before_the_mark(block(HOST, 2, PREPARE, "done\n", code)),
                [(LATE, 9)],
                "exit {code}"
            );
        }
    }

    /// A block whose footer records no exit code is not known to have
    /// failed, so it counts. Mutation caught: a missing code read as a
    /// failure.
    #[test]
    fn a_block_with_no_exit_code_still_counts() {
        let block = format!(
            "```text\n{HOST} (log:{HOST}:2)\n$ {PREPARE}\ndone\n\
             [no exit code recorded, runtime 1 s]\n```"
        );
        assert_eq!(before_the_mark(block), [(LATE, 9)]);
    }

    /// A `prepare --installed` quotes the same install as a plain prepare,
    /// so on quotes it counts, though the protocol path stamps no first
    /// install for it. Mutation caught: an install no longer counted.
    #[test]
    fn an_installed_only_prepare_counts_on_quotes() {
        assert_eq!(
            before_the_mark(prepare(2, "zypper -n in -y -l examplepkg")),
            [(LATE, 9)]
        );
    }

    /// Short and full names are one host; another host's blocks are not
    /// this host's. Mutations caught: grouping by exact name, or not by
    /// host at all.
    #[test]
    fn blocks_of_another_host_do_not_count() {
        assert_eq!(
            found(&[mark("host-x86-1", 4, "/var/tmp/m1"), check(HOST, 5)]),
            [(VACUOUS, 5)]
        );
        assert_eq!(
            found(&[mark("host-arm-1.suse.de", 4, "/var/tmp/m1"), check(HOST, 5)]),
            []
        );
    }

    #[test]
    fn the_file_helpers_read_the_helpers_lines() {
        assert_eq!(
            leftover_file("sh x.sh --leftover '/var/tmp/m1'"),
            Some("/var/tmp/m1")
        );
        assert_eq!(leftover_file("sh x.sh --mark /m"), None);
        assert_eq!(
            marked_file("leftover mark: 1 lines in /a\nleftover mark: 2 lines in /b\n"),
            Some("/b")
        );
        assert_eq!(marked_file("nothing"), None);
    }
}
