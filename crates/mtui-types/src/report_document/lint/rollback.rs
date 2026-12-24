//! What a host's rollback left: the versions a quoted query shows after it.

use super::blocks::QuotedBlock;
use super::classify::{Class, Simple, basename, parse_commands, removes_packages, simple_commands};
use super::evidence::{added_name, records_all, same_host, shown_gone, without_arch};
use super::quote;
use crate::report_document::ReportDocument;
use crate::report_document::check::{Finding, FindingCode};
use crate::rpmver::RPMVersion;
use std::collections::{BTreeMap, BTreeSet};

/// The `--queryformat` of the version query mtui runs after `downgrade`'s
/// rollback (`mtui-hosts`' `RPM_QUERY`): one `<name> <version>-<release>`
/// line per installed package.
const MTUI_QUERY_FORMAT: &str = "%{Name} %{Version}-%{Release}\n";

/// A package the update changed on a host.
struct Owed<'a> {
    /// The versions its rows installed, each `version-release[.arch]`.
    updates: Vec<&'a str>,
    before: Before,
}

/// What the rows that make a package owed say of it before the update.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Before {
    Installed,
    /// A `PASSED` row has it in `after` only, and no row of the host in `before`.
    NotInstalled,
    /// None of them is `PASSED` or has it in `before`.
    Unrecorded,
}

/// What one line of a query said of a package.
enum Answer {
    NotInstalled,
    At(String),
}

/// How a recognised `rpm -q` prints an installed package.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Shape {
    /// rpm's default `<name>-<version>-<release>.<arch>`; no capture of it is
    /// in the repo, only the test reports' lines.
    Nvra,
    /// [`MTUI_QUERY_FORMAT`].
    Mtui,
}

/// `rollback-unshown` and `rollback-incomplete`: a host whose rollback and
/// cleanup `teardown-evidence` finds, where a package one of its rows
/// changed (one in `after` that is not in `before`, or above it) is not
/// shown below that version, or not installed when the update added it, by
/// the latest block of that host after its last rollback or package removal
/// that answers for it. `rollback-unshown` also names a package that a row
/// that is not `PASSED` has in `before` and no row has in `after`, unless a
/// `PASSED` row with it in `before` shows that the update removed it.
pub(super) fn rollback_rules(
    doc: &ReportDocument,
    quoted: &[(QuotedBlock, Option<Class>)],
    out: &mut Vec<Finding>,
) {
    let Some(install) = &doc.testing.install else {
        return;
    };
    let mut seen: Vec<&str> = Vec::new();
    for (index, row) in install.checks.iter().enumerate() {
        let host = row.refhost.as_str();
        if seen.iter().any(|h| same_host(h, host)) {
            continue;
        }
        seen.push(host);
        let rows: Vec<_> = install
            .checks
            .iter()
            .filter(|r| same_host(&r.refhost, host))
            .collect();
        let mut owed: BTreeMap<&str, Owed> = BTreeMap::new();
        for r in &rows {
            for (name, after) in &r.after {
                let changed = match r.before.get(name) {
                    None => true,
                    Some(before) => version(after) > version(before),
                };
                if changed && version(after).is_some() {
                    let o = owed.entry(name).or_insert(Owed {
                        updates: Vec::new(),
                        before: Before::Unrecorded,
                    });
                    o.updates.push(after);
                    if records_all(r) || r.before.contains_key(name) {
                        o.before = Before::Installed;
                    }
                }
            }
        }
        for (name, o) in &mut owed {
            if !rows.iter().any(|r| r.before.contains_key(*name))
                && rows
                    .iter()
                    .any(|r| records_all(r) && r.after.contains_key(*name))
            {
                o.before = Before::NotInstalled;
            }
        }
        let unjudged: BTreeSet<&str> = rows
            .iter()
            .flat_map(|r| r.before.keys())
            .filter(|name| {
                !rows.iter().any(|r| {
                    r.after.contains_key(*name) || (records_all(r) && r.before.contains_key(*name))
                })
            })
            .map(String::as_str)
            .collect();
        if owed.is_empty() && unjudged.is_empty() {
            continue;
        }
        let mut mine: Vec<&(QuotedBlock, Option<Class>)> = quoted
            .iter()
            .filter(|(b, _)| same_host(&b.host, host))
            .collect();
        let torn_down = |class| mine.iter().any(|(_, c)| *c == Some(class));
        if !torn_down(Class::Rollback) || !torn_down(Class::Cleanup) {
            continue;
        }
        // Unstamped blocks come from older logs and precede stamped blocks.
        mine.sort_by_key(|(b, _)| (started(b), b.entry));
        // A repository removal changes no installed package.
        let Some(boundary_index) = mine.iter().rposition(|(b, c)| {
            *c == Some(Class::Rollback)
                || simple_commands(b.command())
                    .iter()
                    .any(|w| removes_packages(w))
        }) else {
            continue;
        };
        let boundary = block_id(&mine[boundary_index].0);
        let updates: BTreeMap<&str, Vec<&str>> =
            owed.iter().map(|(n, o)| (*n, o.updates.clone())).collect();
        let mut shown: BTreeMap<&str, (&QuotedBlock, Vec<Answer>)> = BTreeMap::new();
        for (block, _) in mine.iter().skip(boundary_index + 1) {
            for (name, answers) in answers(block, &updates) {
                shown.insert(name, (block, answers));
            }
        }
        let mut incomplete = Vec::new();
        let mut unshown = Vec::new();
        for (name, o) in &owed {
            let Some((block, answers)) = shown.get(name) else {
                unshown.push(*name);
                continue;
            };
            let entry = block_id(block);
            let lowest = o.updates.iter().copied().min_by_key(|u| version(u));
            let still = answers.iter().find_map(|a| match a {
                Answer::At(v) if o.before == Before::NotInstalled => {
                    Some(format!("{name} {v} ({entry}; the update added it)"))
                }
                Answer::At(v) => {
                    lowest
                        .filter(|u| version(v) >= version(u))
                        .map(|u| match o.before {
                            Before::Unrecorded => format!(
                                "{name} {v} ({entry}; {u} after the update in a row with no \
                             earlier version)"
                            ),
                            _ => format!("{name} {v} ({entry}; the update's is {u})"),
                        })
                }
                Answer::NotInstalled => None,
            });
            incomplete.extend(still);
        }
        let pointer = format!("/testing/install/checks/{index}");
        if !incomplete.is_empty() {
            out.push(Finding::new(
                FindingCode::RollbackIncomplete,
                pointer.clone(),
                format!(
                    "{host}: the update's packages remain after its last rollback or cleanup \
                     ({boundary}): {}",
                    quote(&incomplete.join(", "))
                ),
            ));
        }
        if !unjudged.is_empty() {
            let names: Vec<&str> = unjudged.into_iter().collect();
            out.push(Finding::new(
                FindingCode::RollbackUnshown,
                pointer.clone(),
                format!(
                    "{host}: no version after the update is recorded for these in a row that \
                     is not PASSED, so their rollback is not judged: {}",
                    quote(&names.join(", "))
                ),
            ));
        }
        if !unshown.is_empty() {
            out.push(Finding::new(
                FindingCode::RollbackUnshown,
                pointer,
                format!(
                    "{host}: no block after its last rollback or cleanup ({boundary}) \
                     shows the version it left; quote `rpm -q` of these, or the version query \
                     `downgrade` runs, after it: {}",
                    quote(&unshown.join(", "))
                ),
            ));
        }
    }
}

/// A block's entry and, when recorded, its start time.
fn block_id(block: &QuotedBlock) -> String {
    match started(block) {
        Some(at) => format!(
            "entry {}, started {}",
            block.entry,
            at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        ),
        None => format!("entry {}", block.entry),
    }
}

/// The UTC start time in a block's footer, when recorded.
fn started(block: &QuotedBlock) -> Option<chrono::DateTime<chrono::Utc>> {
    let footer = block.body.lines().next_back()?;
    if !(footer.starts_with("[exit code ") || footer.starts_with("[no exit code recorded")) {
        return None;
    }
    let stamp = footer
        .split_once(", started ")?
        .1
        .split([',', ']'])
        .next()?;
    chrono::DateTime::parse_from_rfc3339(stamp)
        .ok()
        .map(|t| t.to_utc())
}

/// `v`, a `version-release` perhaps ending in an architecture, for rpm's
/// comparison; `None` when empty.
fn version(v: &str) -> Option<RPMVersion> {
    RPMVersion::parse(without_arch(v)).ok()
}

/// A block's command, continued over the lines an open quote runs it onto,
/// and its stdout lines.
fn command_and_stdout(block: &QuotedBlock) -> (String, Vec<&str>) {
    let lines: Vec<&str> = block.body.lines().skip(1).collect();
    let Some((_footer, rest)) = lines.split_last() else {
        return (String::new(), Vec::new());
    };
    let mut command = rest
        .first()
        .map(|l| l.strip_prefix("$ ").unwrap_or(l).to_owned())
        .unwrap_or_default();
    let mut at = 1;
    while shlex::split(&command).is_none() && at < rest.len() {
        command.push('\n');
        command.push_str(rest[at]);
        at += 1;
    }
    let stdout = rest
        .get(at..)
        .unwrap_or_default()
        .iter()
        .take_while(|l| **l != "[stderr]")
        .copied()
        .collect();
    (command, stdout)
}

/// The shape a plain `rpm -q` prints and the names it queries; `None` for
/// any other command, an option it does not know, or a stdout sent
/// elsewhere.
fn rpm_query(command: &Simple) -> Option<(Shape, Vec<&str>)> {
    let words = &command.words;
    if basename(&words[0]) != "rpm" || command.redirects_stdout() {
        return None;
    }
    let (mut query, mut format, mut names, mut operands) = (false, None, Vec::new(), false);
    let mut args = words[1..].iter();
    while let Some(arg) = args.next() {
        if operands || !arg.starts_with('-') {
            names.push(arg.as_str());
        } else if arg == "--" {
            operands = true;
        } else if arg == "-q" || arg == "--query" {
            query = true;
        } else if arg == "--queryformat" || arg == "--qf" {
            format = Some(args.next()?.as_str());
        } else {
            let f = arg
                .strip_prefix("--queryformat=")
                .or_else(|| arg.strip_prefix("--qf="))?;
            format = Some(f);
        }
    }
    let shape = match format {
        None => Shape::Nvra,
        Some(MTUI_QUERY_FORMAT) => Shape::Mtui,
        Some(_) => return None,
    };
    query.then_some((shape, names))
}

/// What `block` says of each package of `updates`, keyed by its name.
fn answers<'a>(
    block: &QuotedBlock,
    updates: &BTreeMap<&'a str, Vec<&str>>,
) -> BTreeMap<&'a str, Vec<Answer>> {
    let (command, stdout) = command_and_stdout(block);
    let commands = parse_commands(&command);
    let mut shapes: BTreeSet<Shape> = BTreeSet::new();
    let mut queried = BTreeSet::new();
    for (shape, names) in commands.iter().filter_map(rpm_query) {
        shapes.insert(shape);
        queried.extend(names.into_iter().map(without_arch));
    }
    let owed = |name: &str| {
        queried
            .contains(name)
            .then(|| updates.get_key_value(name).map(|(n, _)| *n))
            .flatten()
    };
    let mut out: BTreeMap<&str, Vec<Answer>> = BTreeMap::new();
    for line in stdout {
        let installed = if shapes.contains(&Shape::Mtui)
            && let [name, v] = line.split_whitespace().collect::<Vec<_>>()[..]
        {
            Some((name, v.to_owned()))
        } else if shapes.contains(&Shape::Nvra) {
            let mut parts = without_arch(line).rsplitn(3, '-');
            match (parts.next(), parts.next(), parts.next()) {
                (Some(rel), Some(ver), Some(name)) => Some((name, format!("{ver}-{rel}"))),
                _ => None,
            }
        } else {
            None
        };
        if let Some((name, v)) = installed
            && let Some(name) = owed(name)
        {
            out.entry(name).or_default().push(Answer::At(v));
        }
    }
    for shown in shown_gone(block, &commands) {
        if let Some(name) = added_name(updates, &shown) {
            out.entry(name).or_default().push(Answer::NotInstalled);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::blocks::{Seal, sealed, split_seal};
    use super::{QuotedBlock, started};
    use crate::report_document::lint::testkit::*;

    const ROW: &str = "/testing/install/checks/0";

    /// The clean report, its regression quoting `blocks`.
    fn quoting(blocks: &[String]) -> Value {
        let mut v = clean();
        v["testing"]["regression"]["comment"] = json!(regression(blocks));
        v
    }

    /// [`quoting`], the update also adding `examplepkg-extra`.
    fn added(blocks: &[String]) -> Value {
        let mut v = quoting(blocks);
        v["testing"]["install"]["checks"][0]["after"]["examplepkg-extra"] =
            json!("1.2.3-1.1.x86_64");
        v
    }

    fn query(n: usize, cmd: &str, out: &str) -> String {
        block(HOST, n, cmd, out, 0)
    }

    fn rpm_q(n: usize, out: &str) -> String {
        query(n, "rpm -q examplepkg", out)
    }

    fn stamped(block: String, at: &str) -> String {
        let fence = &block[..3];
        let body = block
            .split_once('\n')
            .unwrap()
            .1
            .strip_suffix(fence)
            .unwrap();
        let (body, seal) = split_seal(body);
        let body = body.replace("runtime 1 s]", &format!("runtime 1 s, started {at}]"));
        let body = if seal == Seal::Valid {
            sealed(&body)
        } else {
            body
        };
        format!("{fence}text\n{body}{fence}")
    }

    /// `blocks` quoted after the clean report's rollback and cleanup, then
    /// its health check.
    fn after_teardown(blocks: &[String]) -> Vec<String> {
        let mut out = vec![rollback(3), cleanup(4)];
        out.extend(blocks.iter().cloned());
        out.push(health(5 + blocks.len()));
        out
    }

    fn incomplete() -> Vec<(FindingCode, String)> {
        vec![(FindingCode::RollbackIncomplete, ROW.to_owned())]
    }

    #[test]
    fn a_query_after_a_restart_follows_the_previous_sessions_cleanup() {
        let v = quoting(&[
            stamped(rollback(40), "2026-12-12T10:00:00.000Z"),
            stamped(cleanup(41), "2026-12-12T10:01:00.000Z"),
            stamped(
                sealed_block(
                    HOST,
                    1,
                    "rpm -q examplepkg",
                    "examplepkg-1.2.2-1.1.x86_64\n",
                    0,
                ),
                "2026-12-12T10:02:00.000Z",
            ),
            stamped(health(2), "2026-12-12T10:03:00.000Z"),
        ]);
        let findings = codes(&v);
        assert!(!findings.iter().any(|(code, _)| matches!(
            code,
            FindingCode::RollbackIncomplete | FindingCode::RollbackUnshown
        )));
    }

    #[test]
    fn a_query_before_a_restart_does_not_show_the_later_rollback() {
        let v = quoting(&[
            stamped(
                rpm_q(40, "examplepkg-1.2.2-1.1.x86_64\n"),
                "2026-12-12T10:00:00.000Z",
            ),
            stamped(rollback(1), "2026-12-12T10:01:00.000Z"),
            stamped(cleanup(2), "2026-12-12T10:02:00.000Z"),
            stamped(health(3), "2026-12-12T10:03:00.000Z"),
        ]);
        let findings: Vec<_> = codes(&v)
            .into_iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    FindingCode::RollbackIncomplete | FindingCode::RollbackUnshown
                )
            })
            .collect();
        assert_eq!(findings, unshown());
    }

    #[test]
    fn an_unstamped_update_baseline_precedes_the_stamped_rollback() {
        let v = quoting(&[
            rpm_q(61, "examplepkg-1.2.3-1.1.x86_64\n"),
            stamped(rollback(1), "2026-12-12T10:01:00.000Z"),
            stamped(cleanup(2), "2026-12-12T10:02:00.000Z"),
            stamped(
                rpm_q(3, "examplepkg-1.2.2-1.1.x86_64\n"),
                "2026-12-12T10:03:00.000Z",
            ),
            stamped(health(4), "2026-12-12T10:04:00.000Z"),
        ]);
        assert!(!codes(&v).iter().any(|(code, _)| matches!(
            code,
            FindingCode::RollbackIncomplete | FindingCode::RollbackUnshown
        )));
    }

    #[test]
    fn an_unstamped_released_baseline_does_not_show_the_stamped_rollback() {
        let v = quoting(&[
            rpm_q(61, "examplepkg-1.2.2-1.1.x86_64\n"),
            stamped(rollback(1), "2026-12-12T10:01:00.000Z"),
            stamped(cleanup(2), "2026-12-12T10:02:00.000Z"),
            stamped(health(3), "2026-12-12T10:03:00.000Z"),
        ]);
        let findings: Vec<_> = codes(&v)
            .into_iter()
            .filter(|(code, _)| {
                matches!(
                    code,
                    FindingCode::RollbackIncomplete | FindingCode::RollbackUnshown
                )
            })
            .collect();
        assert_eq!(findings, unshown());
    }

    #[test]
    fn started_reads_sealed_and_no_exit_code_footers() {
        let body = "host (log:host:1)\n$ cmd\n[exit code 0, runtime 1 s, started 2026-12-12T10:00:00.123Z]\n";
        let block = QuotedBlock {
            pointer: String::new(),
            host: "host".to_owned(),
            entry: 1,
            body: sealed(body),
            seal: Seal::Valid,
        };
        assert_eq!(
            started(&block).unwrap().to_rfc3339(),
            "2026-12-12T10:00:00.123+00:00"
        );
        let block = QuotedBlock {
            body: body.replace("exit code 0", "no exit code recorded"),
            seal: Seal::Absent,
            ..block
        };
        assert_eq!(
            started(&block).unwrap().to_rfc3339(),
            "2026-12-12T10:00:00.123+00:00"
        );
    }

    fn unshown() -> Vec<(FindingCode, String)> {
        vec![(FindingCode::RollbackUnshown, ROW.to_owned())]
    }

    /// Mutation caught: owing no query at all.
    #[test]
    fn a_host_with_no_query_after_its_rollback_is_unshown() {
        let v = quoting(&after_teardown(&[]));
        assert_eq!(codes(&v), unshown());
        assert_eq!(
            messages(&v),
            [format!(
                "{HOST}: no block after its last rollback or cleanup (entry 4) shows the \
                 version it left; quote `rpm -q` of these, or the version query `downgrade` \
                 runs, after it: examplepkg"
            )]
        );
    }

    /// Mutations caught: judging by `==` rather than `>=`, comparing the
    /// version only or as a string, and reading the earliest query.
    #[test]
    fn a_query_showing_the_update_version_is_incomplete() {
        let v = quoting(&after_teardown(&[rpm_q(
            5,
            "examplepkg-1.2.3-1.1.x86_64\n",
        )]));
        assert_eq!(codes(&v), incomplete());
        assert_eq!(
            messages(&v),
            [format!(
                "{HOST}: the update's packages remain after its last rollback or cleanup \
                 (entry 4): examplepkg 1.2.3-1.1 (entry 5; the update's is 1.2.3-1.1.x86_64)"
            )]
        );
        let v = quoting(&after_teardown(&[rpm_q(
            5,
            "examplepkg-1.2.4-0.1.x86_64\n",
        )]));
        assert_eq!(codes(&v), incomplete(), "above the update's version");
        let v = quoting(&after_teardown(&[rpm_q(
            5,
            "examplepkg-1.2.3-1.0.x86_64\n",
        )]));
        assert_eq!(codes(&v), [], "a lower release is below the update");
        let mut v = quoting(&after_teardown(&[rpm_q(
            5,
            "examplepkg-1.2.9-1.1.x86_64\n",
        )]));
        v["testing"]["install"]["checks"][0]["after"]["examplepkg"] = json!("1.2.10-1.1.x86_64");
        assert_eq!(codes(&v), [], "versions compare as rpm does, not as text");
        let v = quoting(&after_teardown(&[
            rpm_q(5, "examplepkg-1.2.3-1.1.x86_64\n"),
            rpm_q(6, "examplepkg-1.2.2-1.1.x86_64\n"),
        ]));
        assert_eq!(
            codes(&v),
            [],
            "the latest query is what the host was left at"
        );
        let v = quoting(&after_teardown(&[
            rpm_q(5, "examplepkg-1.2.2-1.1.x86_64\n"),
            rpm_q(6, "examplepkg-1.2.3-1.1.x86_64\n"),
        ]));
        assert_eq!(codes(&v), incomplete());
    }

    #[test]
    fn a_timestamped_query_identifies_the_block_in_the_finding() {
        let v = quoting(&[
            stamped(rollback(1), "2026-12-12T10:01:00.000Z"),
            stamped(cleanup(2), "2026-12-12T10:02:00.000Z"),
            stamped(
                rpm_q(3, "examplepkg-1.2.3-1.1.x86_64\n"),
                "2026-12-12T10:03:00.000Z",
            ),
            stamped(health(4), "2026-12-12T10:04:00.000Z"),
        ]);
        assert_eq!(
            messages(&v),
            [format!(
                "{HOST}: the update's packages remain after its last rollback or cleanup \
                 (entry 2, started 2026-12-12T10:02:00.000Z): examplepkg 1.2.3-1.1 \
                 (entry 3, started 2026-12-12T10:03:00.000Z; the update's is 1.2.3-1.1.x86_64)"
            )]
        );
    }

    /// Mutation caught: owing the version the package was at before.
    #[test]
    fn a_query_showing_a_version_below_the_update_is_silent() {
        for out in [
            "examplepkg-1.2.2-1.1.x86_64\n",
            "examplepkg-1.2.2-1.5.x86_64\n",
            "package examplepkg is not installed\n",
        ] {
            assert_eq!(
                codes(&quoting(&after_teardown(&[rpm_q(5, out)]))),
                [],
                "{out}"
            );
        }
    }

    /// Mutations caught: reading a new package's absence as unshown, and
    /// not reading a query among other commands.
    #[test]
    fn a_new_package_shown_not_installed_is_silent() {
        for cmd in [
            "rpm -q examplepkg examplepkg-extra",
            "uname -r; rpm -q examplepkg examplepkg-extra.x86_64",
        ] {
            let extra = if cmd.ends_with(".x86_64") {
                "examplepkg-extra.x86_64"
            } else {
                "examplepkg-extra"
            };
            let out = format!("examplepkg-1.2.2-1.1.x86_64\npackage {extra} is not installed\n");
            assert_eq!(
                codes(&added(&after_teardown(&[query(5, cmd, &out)]))),
                [],
                "{cmd}"
            );
        }
    }

    /// Mutation caught: judging a new package by the version alone.
    #[test]
    fn a_new_package_still_installed_is_incomplete() {
        for extra in ["1.2.3-1.1", "1.0-1"] {
            let out = format!("examplepkg-1.2.2-1.1.x86_64\nexamplepkg-extra-{extra}.x86_64\n");
            let v = added(&after_teardown(&[query(
                5,
                "rpm -q examplepkg examplepkg-extra",
                &out,
            )]));
            assert_eq!(
                codes(&v),
                [
                    (FindingCode::LeftoverUnchecked, ROW.to_owned()),
                    (FindingCode::RollbackIncomplete, ROW.to_owned())
                ],
                "{extra}"
            );
            assert_eq!(
                messages(&v)[1..],
                [format!(
                    "{HOST}: the update's packages remain after its last rollback or \
                     cleanup (entry 4): examplepkg-extra {extra} (entry 5; the update added it)"
                )]
            );
        }
    }

    #[test]
    fn a_timestamped_query_identifies_the_added_package() {
        let v = added(&[
            stamped(rollback(1), "2026-12-12T10:01:00.000Z"),
            stamped(cleanup(2), "2026-12-12T10:02:00.000Z"),
            stamped(
                query(
                    3,
                    "rpm -q examplepkg examplepkg-extra",
                    "examplepkg-1.2.2-1.1.x86_64\nexamplepkg-extra-1.2.3-1.1.x86_64\n",
                ),
                "2026-12-12T10:03:00.000Z",
            ),
            stamped(health(4), "2026-12-12T10:04:00.000Z"),
        ]);
        assert_eq!(
            messages(&v)[1..],
            [format!(
                "{HOST}: the update's packages remain after its last rollback or \
                 cleanup (entry 2, started 2026-12-12T10:02:00.000Z): examplepkg-extra 1.2.3-1.1 \
                 (entry 3, started 2026-12-12T10:03:00.000Z; the update added it)"
            )]
        );
    }

    /// Mutations caught: taking the first rollback or cleanup as the
    /// boundary, and taking a repository removal as one.
    #[test]
    fn a_query_before_the_last_rollback_or_cleanup_does_not_count() {
        let released_at = |n| rpm_q(n, "examplepkg-1.2.2-1.1.x86_64\n");
        for blocks in [
            vec![released_at(2), rollback(3), cleanup(4), health(5)],
            vec![rollback(3), released_at(4), cleanup(5), health(6)],
        ] {
            assert_eq!(codes(&quoting(&blocks)), unshown(), "{blocks:?}");
        }
        let rr = block(HOST, 6, "zypper -n rr update-repo", "", 0);
        let v = quoting(&[rollback(3), cleanup(4), released_at(5), rr, health(7)]);
        assert_eq!(codes(&v), [], "a repository removal changes no package");
    }

    /// Mutation caught: taking a package as shown because the block names
    /// it, not because a line answers for it.
    #[test]
    fn a_partial_query_names_the_packages_it_left_out() {
        let v = added(&after_teardown(&[released(5)]));
        assert_eq!(
            codes(&v),
            [
                (FindingCode::LeftoverUnchecked, ROW.to_owned()),
                (FindingCode::RollbackUnshown, ROW.to_owned())
            ]
        );
        assert!(
            messages(&v)[1].ends_with(", after it: examplepkg-extra"),
            "{:?}",
            messages(&v)
        );
        let v = added(&after_teardown(&[query(
            5,
            "rpm -q examplepkg examplepkg-extra",
            "examplepkg-1.2.2-1.1.x86_64\n",
        )]));
        assert!(
            messages(&v)[1].ends_with(", after it: examplepkg-extra"),
            "{:?}",
            messages(&v)
        );
    }

    /// The query `downgrade` runs after its rollback, as the host log holds
    /// it: its format string's newline splits the `$` line.
    #[test]
    fn the_version_query_downgrade_runs_shows_the_versions() {
        let cmd = "LC_ALL=C rpm -q --queryformat \"%{Name} %{Version}-%{Release}\n\" examplepkg";
        let v = quoting(&after_teardown(&[query(5, cmd, "examplepkg 1.2.2-1.1\n")]));
        assert_eq!(codes(&v), []);
        let v = quoting(&after_teardown(&[query(5, cmd, "examplepkg 1.2.3-1.1\n")]));
        assert_eq!(codes(&v), incomplete());
        for (spelling, out) in [
            (
                "rpm -q --queryformat \"%{Name} %{Version}-%{Release}\n\" examplepkg",
                "examplepkg 1.2.3-1.1\n",
            ),
            (
                "LC_ALL=C rpm -q --queryformat \"%{Name} %{Version}-%{Release}\n\" -- examplepkg",
                "examplepkg 1.2.3-1.1\n",
            ),
            (
                "rpm -q --queryformat=\"%{Name} %{Version}-%{Release}\n\" examplepkg",
                "examplepkg 1.2.3-1.1\n",
            ),
            (
                "rpm -q --qf=\"%{Name} %{Version}-%{Release}\n\" examplepkg",
                "examplepkg 1.2.3-1.1\n",
            ),
            (
                "rpm -q --qf \"%{Name} %{Version}-%{Release}\n\" examplepkg",
                "examplepkg 1.2.3-1.1\n",
            ),
            ("rpm --query examplepkg", "examplepkg-1.2.3-1.1.x86_64\n"),
        ] {
            let v = quoting(&after_teardown(&[query(5, spelling, out)]));
            assert_eq!(codes(&v), incomplete(), "{spelling}");
        }
        let cmd = format!("{cmd} examplepkg-extra");
        let v = added(&after_teardown(&[query(
            5,
            &cmd,
            "examplepkg 1.2.2-1.1\npackage examplepkg-extra is not installed\n",
        )]));
        assert!(
            !codes(&v).iter().any(|(c, _)| matches!(
                c,
                FindingCode::RollbackUnshown | FindingCode::RollbackIncomplete
            )),
            "{:?}",
            codes(&v)
        );
    }

    /// Mutations caught: reading a query that prints something else, or
    /// whose stdout goes elsewhere, or another host's.
    #[test]
    fn only_a_plain_query_of_this_host_shows_a_version() {
        let out = "examplepkg-1.2.3-1.1.x86_64\n";
        for b in [
            query(5, "rpm -qi examplepkg", out),
            query(5, "rpm -q --last examplepkg", out),
            query(5, "rpm -q examplepkg >/tmp/v; cat /tmp/v", out),
            query(5, "rpm -q --qf '%{VERSION}\\n' examplepkg", out),
            query(
                5,
                "rpm -q --queryformat \"%{Name} %{Version}-%{Release}\n\" examplepkg",
                "examplepkg 1.2.3-1.1 x86_64\n",
            ),
            query(
                5,
                "rpm -q examplepkg-devel",
                "examplepkg-devel-1.2.3-1.1.x86_64\n",
            ),
            block("h2", 5, "rpm -q examplepkg", out, 0),
        ] {
            assert_eq!(
                codes(&quoting(&after_teardown(std::slice::from_ref(&b)))),
                unshown(),
                "{b}"
            );
        }
        let short = rpm_q(5, out).replace(HOST, "host-x86-1");
        assert_eq!(
            codes(&quoting(&after_teardown(&[short]))),
            incomplete(),
            "a short name is the same host"
        );
    }

    /// Mutations caught: owing a package the update did not change, and
    /// judging a host once per row.
    #[test]
    fn a_host_owes_the_packages_its_rows_changed_once() {
        let mut v = quoting(&after_teardown(&[]));
        v["testing"]["install"]["checks"][0]["after"]["examplepkg"] = json!("1.2.2-1.1.x86_64");
        assert!(
            !codes(&v)
                .iter()
                .any(|(c, _)| *c == FindingCode::RollbackUnshown),
            "{:?}",
            codes(&v)
        );
        let mut v = quoting(&after_teardown(&[]));
        let rows = v["testing"]["install"]["checks"].as_array_mut().unwrap();
        let second = rows[0].clone();
        rows.push(second);
        assert_eq!(codes(&v), unshown());
    }

    /// `v` with its install row's verdict set to `verdict`.
    fn decided(mut v: Value, verdict: &Value) -> Value {
        v["testing"]["install"]["checks"][0]["verdict"] = verdict.clone();
        v
    }

    fn extra_at(version: &str) -> Vec<String> {
        let out = format!("examplepkg-1.2.2-1.1.x86_64\nexamplepkg-extra-{version}.x86_64\n");
        after_teardown(&[query(5, "rpm -q examplepkg examplepkg-extra", &out)])
    }

    /// Mutations caught: reading a version missing from `before` as a new
    /// package whatever the row's verdict, and a recorded one as missing.
    #[test]
    fn a_rollback_of_a_package_with_no_recorded_before_is_judged_by_its_version() {
        for verdict in [json!(null), json!("FAILED")] {
            let v = decided(added(&extra_at("1.2.2-1.1")), &verdict);
            assert_eq!(messages(&v), [""; 0], "{verdict}");
            let v = decided(added(&extra_at("1.2.3-1.1")), &verdict);
            assert_eq!(codes(&v), incomplete(), "{verdict}");
            assert_eq!(
                messages(&v),
                [format!(
                    "{HOST}: the update's packages remain after its last rollback or \
                     cleanup (entry 4): examplepkg-extra 1.2.3-1.1 (entry 5; 1.2.3-1.1.x86_64 \
                     after the update in a row with no earlier version)"
                )],
                "{verdict}"
            );
            let recorded = rpm_q(5, "examplepkg-1.2.3-1.1.x86_64\n");
            let v = decided(quoting(&after_teardown(&[recorded])), &verdict);
            assert_eq!(
                messages(&v),
                [format!(
                    "{HOST}: the update's packages remain after its last rollback or \
                     cleanup (entry 4): examplepkg 1.2.3-1.1 (entry 5; the update's is \
                     1.2.3-1.1.x86_64)"
                )],
                "{verdict}"
            );
        }
    }

    /// Mutations caught: owing nothing when another row has the package at the
    /// same version before and after, taking that row's `before` for the owing
    /// row's, and passing over a row that shows the update raised it.
    #[test]
    fn another_rows_before_is_not_taken_for_the_owing_rows() {
        for (before, says) in [
            (
                "1.2.3-1.1.x86_64",
                "1.2.3-1.1.x86_64 after the update in a row with no earlier version",
            ),
            ("1.2.2-1.1.x86_64", "the update's is 1.2.3-1.1.x86_64"),
        ] {
            let shown = rpm_q(5, "examplepkg-1.2.3-1.1.x86_64\n");
            let mut v = decided(quoting(&after_teardown(&[shown])), &json!(null));
            let rows = v["testing"]["install"]["checks"].as_array_mut().unwrap();
            let mut other = rows[0].clone();
            other["verdict"] = json!("FAILED");
            other["before"]["examplepkg"] = json!(before);
            rows[0]["before"] = json!({});
            rows.push(other);
            assert_eq!(codes(&v), incomplete(), "{before}");
            assert_eq!(
                messages(&v),
                [format!(
                    "{HOST}: the update's packages remain after its last rollback or \
                     cleanup (entry 4): examplepkg 1.2.3-1.1 (entry 5; {says})"
                )]
            );
        }
    }

    /// Mutations caught: taking every package of a host with an undecided row
    /// as unrecorded, and one a `PASSED` row added as recorded.
    #[test]
    fn a_passed_row_of_the_host_still_says_the_update_added_a_package() {
        let mut v = added(&extra_at("1.2.2-1.1"));
        let rows = v["testing"]["install"]["checks"].as_array_mut().unwrap();
        let mut undecided = rows[0].clone();
        undecided["verdict"] = json!(null);
        rows.insert(0, undecided);
        assert_eq!(
            messages(&v)[1..],
            [format!(
                "{HOST}: the update's packages remain after its last rollback or cleanup \
                 (entry 4): examplepkg-extra 1.2.2-1.1 (entry 5; the update added it)"
            )]
        );
    }

    /// Mutation caught: saying the update added a package because some
    /// `PASSED` row of the host exists, though that row does not have it.
    #[test]
    fn a_passed_row_without_the_package_does_not_say_the_update_added_it() {
        let mut v = added(&extra_at("1.2.2-1.1"));
        let rows = v["testing"]["install"]["checks"].as_array_mut().unwrap();
        let mut passed = rows[0].clone();
        passed["after"]
            .as_object_mut()
            .unwrap()
            .remove("examplepkg-extra");
        rows[0]["verdict"] = json!(null);
        rows.push(passed);
        assert_eq!(messages(&v), [""; 0]);
    }

    /// Mutation caught: reading a package a `PASSED` row added as having no
    /// earlier version, when another row has it unchanged.
    #[test]
    fn a_passed_row_judges_a_package_another_row_has_unchanged() {
        let mut v = added(&extra_at("1.2.3-1.1"));
        let rows = v["testing"]["install"]["checks"].as_array_mut().unwrap();
        let mut unchanged = rows[0].clone();
        unchanged["verdict"] = json!(null);
        unchanged["before"]["examplepkg-extra"] = json!("1.2.3-1.1.x86_64");
        rows.push(unchanged);
        assert_eq!(
            messages(&v)[1..],
            [format!(
                "{HOST}: the update's packages remain after its last rollback or cleanup \
                 (entry 4): examplepkg-extra 1.2.3-1.1 (entry 5; the update's is \
                 1.2.3-1.1.x86_64)"
            )]
        );
    }

    /// Mutations caught: owing nothing for a package missing from `after`,
    /// naming it in a `PASSED` row, and naming one another row has in `after`
    /// or a `PASSED` row shows removed.
    #[test]
    fn a_package_with_no_recorded_after_is_named_as_not_judged() {
        let removed = |verdict: &Value| {
            let mut v = decided(
                quoting(&after_teardown(&[query(
                    5,
                    "rpm -q examplepkg",
                    "examplepkg-1.2.3-1.1.x86_64\n",
                )])),
                verdict,
            );
            v["testing"]["install"]["checks"][0]["after"] = json!({});
            v
        };
        assert_eq!(messages(&removed(&json!("PASSED"))), [""; 0]);
        for verdict in [json!(null), json!("FAILED")] {
            let v = removed(&verdict);
            assert_eq!(codes(&v), unshown(), "{verdict}");
            assert_eq!(
                messages(&v),
                [format!(
                    "{HOST}: no version after the update is recorded for these in a row that \
                     is not PASSED, so their rollback is not judged: examplepkg"
                )],
                "{verdict}"
            );
        }
        let mut v = removed(&json!(null));
        let rows = v["testing"]["install"]["checks"].as_array_mut().unwrap();
        let mut full = rows[0].clone();
        full["verdict"] = json!("FAILED");
        full["after"] = json!({"examplepkg": "1.2.3-1.1.x86_64"});
        rows.push(full);
        assert_eq!(codes(&v), incomplete());
        for (before, named) in [
            (json!({"examplepkg": "1.2.2-1.1.x86_64"}), vec![]),
            (json!({}), unshown()),
        ] {
            let mut v = removed(&json!(null));
            let rows = v["testing"]["install"]["checks"].as_array_mut().unwrap();
            let mut passed = rows[0].clone();
            passed["verdict"] = json!("PASSED");
            passed["before"] = before;
            rows.push(passed);
            assert_eq!(codes(&v), named);
        }
    }

    /// Mutations caught: naming a package as not judged only when the host
    /// owes nothing else, and in place of what it owes.
    #[test]
    fn a_package_not_judged_is_named_beside_the_judged_ones() {
        let mut v = decided(quoting(&after_teardown(&[])), &json!(null));
        v["testing"]["install"]["checks"][0]["before"]["examplepkg-old"] =
            json!("1.2.2-1.1.x86_64");
        let messages = messages(&v);
        assert_eq!(messages.len(), 2, "{messages:?}");
        assert!(
            messages[0].ends_with("is not judged: examplepkg-old"),
            "{messages:?}"
        );
        assert!(
            messages[1].ends_with(", after it: examplepkg"),
            "{messages:?}"
        );
    }

    /// Mutations caught: separating the names not judged other than by a
    /// comma, and listing them in row order rather than sorted.
    #[test]
    fn packages_not_judged_are_listed_sorted() {
        let mut v = decided(quoting(&after_teardown(&[released(5)])), &json!(null));
        let rows = v["testing"]["install"]["checks"].as_array_mut().unwrap();
        let mut other = rows[0].clone();
        rows[0]["before"]["examplepkg-old"] = json!("1.2.2-1.1.x86_64");
        other["before"]["examplepkg-devel"] = json!("1.2.2-1.1.x86_64");
        rows.push(other);
        assert_eq!(
            messages(&v),
            [format!(
                "{HOST}: no version after the update is recorded for these in a row that \
                 is not PASSED, so their rollback is not judged: examplepkg-devel, \
                 examplepkg-old"
            )]
        );
    }

    /// Mutations caught: judging a host teardown-evidence already owes, and
    /// naming its packages as not judged.
    #[test]
    fn a_host_without_its_teardown_owes_teardown_evidence_only() {
        for blocks in [vec![rollback(3), health(4)], vec![cleanup(3), health(4)]] {
            let owed = [(FindingCode::TeardownEvidence, ROW.to_owned())];
            assert_eq!(codes(&quoting(&blocks)), owed, "{blocks:?}");
            let mut v = decided(quoting(&blocks), &json!(null));
            v["testing"]["install"]["checks"][0]["after"] = json!({});
            assert_eq!(codes(&v), owed, "no recorded after: {blocks:?}");
        }
    }
}
