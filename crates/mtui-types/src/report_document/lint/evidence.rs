//! Rules over the evidence blocks a report quotes and the hosts they name.

use super::blocks::{Piece, QuotedBlock, block_header, is_command_line, pieces, quoted_blocks};
use super::classify::{Class, classify};
use super::{Field, quote};
use crate::report_document::ReportDocument;
use crate::report_document::check::{Finding, FindingCode};
use std::collections::{BTreeMap, BTreeSet};

/// `unreferenced-evidence`, `run-order` and `borrowed-evidence`, per evidence
/// field; `unreferenced-evidence` only where runs on reference hosts belong.
pub(super) fn evidence_rules(doc: &ReportDocument, fields: &[Field], out: &mut Vec<Finding>) {
    let others = Others::of(doc);
    for field in fields.iter().filter(|f| f.evidence) {
        let mut unreferenced = Vec::new();
        let mut last: BTreeMap<&str, usize> = BTreeMap::new();
        let mut reported: BTreeSet<&str> = BTreeSet::new();
        let mut borrowed = Vec::new();
        for piece in pieces(&field.text) {
            match piece {
                Piece::Block(body) => match block_header(&body) {
                    Some((host, entry)) => {
                        let before = last.entry(host).or_insert(entry);
                        if entry < *before && reported.insert(host) {
                            out.push(Finding::new(
                                FindingCode::RunOrder,
                                field.pointer.clone(),
                                format!(
                                    "{host}: entry {entry} is quoted after entry {before}; quote \
                                     one host's blocks in the order they ran"
                                ),
                            ));
                        }
                        *before = (*before).max(entry);
                    }
                    None => {
                        if let Some(line) = body.iter().find(|l| is_command_line(l)) {
                            unreferenced.push(*line);
                        }
                    }
                },
                Piece::Line(line) => {
                    if others.borrowed(line) {
                        borrowed.push(line);
                    }
                }
            }
        }
        if let Some(first) = unreferenced.first()
            && field.host_runs
        {
            out.push(Finding::new(
                FindingCode::UnreferencedEvidence,
                field.pointer.clone(),
                format!(
                    "{} evidence block(s) carry no log reference, so mtui cannot tie them to \
                     what ran; quote the entry by the reference show_log prints: {}",
                    unreferenced.len(),
                    quote(first)
                ),
            ));
        }
        if let Some(first) = borrowed.first() {
            out.push(Finding::new(
                FindingCode::BorrowedEvidence,
                field.pointer.clone(),
                format!(
                    "points at other evidence instead of quoting this host's own: {}",
                    quote(first)
                ),
            ));
        }
    }
}

/// The hosts and architectures a report names, which borrowed evidence
/// points at.
pub(super) struct Others {
    hosts: Vec<String>,
    arches: BTreeSet<String>,
}

impl Others {
    fn of(doc: &ReportDocument) -> Self {
        let checks = doc.testing.install.iter().flat_map(|i| &i.checks);
        let mut hosts: Vec<String> = checks.clone().map(|c| c.refhost.clone()).collect();
        hosts.extend(quoted_blocks(doc).into_iter().map(|b| b.host));
        let arches = doc
            .install
            .test_platforms
            .iter()
            .flat_map(|p| p.archs.iter().cloned())
            .chain(doc.install.targets.iter().map(|t| t.arch.clone()))
            .chain(checks.map(|c| c.target.arch.clone()))
            .map(|a| a.to_lowercase())
            .collect();
        Self { hosts, arches }
    }

    /// Whether `line` says its evidence is another host's or arch's: `same
    /// as`, `identical to`/`on` or `as on`, then within three words a host or
    /// arch of the report, or `other host(s)`/`arch(es)`.
    fn borrowed(&self, line: &str) -> bool {
        let lower = line.to_lowercase();
        let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
        ["same as", "identical to", "identical on", "as on"]
            .iter()
            .flat_map(|phrase| lower.match_indices(phrase))
            .filter(|(at, p)| {
                !word(lower[..*at].chars().next_back())
                    && !word(lower[at + p.len()..].chars().next())
            })
            .map(|(at, p)| at + p.len())
            .any(|end| {
                let words: Vec<&str> = lower[end..]
                    .split_whitespace()
                    .take(3)
                    .map(|w| w.trim_end_matches(['.', ',', ';', ':', ')', '!']))
                    .collect();
                words
                    .iter()
                    .any(|w| self.arches.contains(*w) || self.hosts.iter().any(|h| same_host(h, w)))
                    || words.windows(2).any(|p| {
                        p[0] == "other" && ["host", "hosts", "arch", "arches"].contains(&p[1])
                    })
            })
    }
}

/// Whether `a` and `b` name one host, ignoring case: equal, or one a short
/// name without a dot that is the other's first label. An IP literal is
/// never shortened.
#[must_use]
pub fn same_host(a: &str, b: &str) -> bool {
    if a.eq_ignore_ascii_case(b) {
        return true;
    }
    let ip = |h: &str| h.parse::<std::net::IpAddr>().is_ok();
    let short_of = |short: &str, full: &str| {
        !short.contains('.')
            && !ip(full)
            && full
                .split_once('.')
                .is_some_and(|(first, _)| first.eq_ignore_ascii_case(short))
    };
    short_of(a, b) || short_of(b, a)
}

/// `teardown-evidence` and `no-final-health-check`, a host's short and full
/// names taken as one host.
pub(super) fn host_rules(doc: &ReportDocument, out: &mut Vec<Finding>) {
    let quoted: Vec<(QuotedBlock, Option<Class>)> = quoted_blocks(doc)
        .into_iter()
        .map(|b| {
            let class = classify(&[b.command()]);
            (b, class)
        })
        .collect();
    if let Some(install) = &doc.testing.install {
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        for (index, row) in install.checks.iter().enumerate() {
            if !seen.insert(&row.refhost) {
                continue;
            }
            let classes: Vec<Class> = quoted
                .iter()
                .filter(|(b, _)| same_host(&b.host, &row.refhost))
                .filter_map(|(_, c)| *c)
                .collect();
            let missing: Vec<&str> = [(Class::Rollback, "rollback"), (Class::Cleanup, "cleanup")]
                .into_iter()
                .filter(|(c, _)| !classes.contains(c))
                .map(|(_, name)| name)
                .collect();
            if !missing.is_empty() {
                out.push(Finding::new(
                    FindingCode::TeardownEvidence,
                    format!("/testing/install/checks/{index}"),
                    format!(
                        "{}: got the update but no quoted {} block of its own",
                        row.refhost,
                        missing.join(" or ")
                    ),
                ));
            }
        }
    }
    let mut hosts: Vec<&str> = Vec::new();
    for (b, _) in &quoted {
        if !hosts.iter().any(|h| same_host(h, &b.host)) {
            hosts.push(&b.host);
        }
    }
    for host in hosts {
        let mine: Vec<_> = quoted
            .iter()
            .filter(|(b, _)| same_host(&b.host, host))
            .collect();
        let torn_down = mine
            .iter()
            .any(|(_, c)| matches!(c, Some(Class::Rollback | Class::Cleanup)));
        let Some((last, class)) = mine.iter().max_by_key(|(b, _)| b.entry) else {
            continue;
        };
        if torn_down && *class != Some(Class::Health) {
            out.push(Finding::new(
                FindingCode::NoFinalHealthCheck,
                last.pointer.clone(),
                format!(
                    "{host}: the last quoted command (entry {}) is not a health check run \
                     after the rollback and cleanup",
                    last.entry
                ),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report_document::lint::testkit::*;

    #[test]
    fn a_hand_typed_evidence_block_is_a_warning_in_evidence_fields_only() {
        let mut v = clean();
        let text = format!(
            "{}\n```\nint main() {{ return 0; }}\n```\n",
            v["testing"]["regression"]["comment"].as_str().unwrap()
        );
        v["testing"]["regression"]["comment"] = json!(text);
        assert_eq!(codes(&v), [], "a source listing is no evidence");
        v["testing"]["regression"]["comment"] =
            json!(format!("{text}\n```\n$ uname -r\n6.4.0\n```\n"));
        v["review"]["source"]["comment"] = json!("```\n$ osc diff\n+fix\n```");
        assert_eq!(
            codes(&v),
            [(FindingCode::UnreferencedEvidence, REGRESSION.to_owned())]
        );
        assert!(
            messages(&v)[0].starts_with("1 evidence block(s)"),
            "{:?}",
            messages(&v)
        );
        assert!(
            messages(&v)[0].ends_with(": $ uname -r"),
            "{:?}",
            messages(&v)
        );
    }

    #[test]
    fn blocks_of_one_host_out_of_run_order_are_a_warning() {
        let mut v = clean();
        v["testing"]["regression"]["comment"] =
            json!(regression(&[cleanup(4), rollback(3), health(5)]));
        assert_eq!(codes(&v), [(FindingCode::RunOrder, REGRESSION.to_owned())]);
        assert_eq!(
            messages(&v),
            [format!(
                "{HOST}: entry 3 is quoted after entry 4; quote one host's blocks in the order \
                 they ran"
            )]
        );
        let mut v = clean();
        let other = block("h2", 1, "uname -r", "6.4\n", 0);
        v["testing"]["regression"]["comment"] =
            json!(regression(&[rollback(3), other, cleanup(4), health(5)]));
        assert_eq!(codes(&v), [], "hosts are ordered apart");
    }

    #[test]
    fn prose_pointing_at_another_hosts_evidence_is_a_warning() {
        let mut v = clean();
        let text = v["testing"]["regression"]["comment"]
            .as_str()
            .unwrap()
            .to_owned();
        v["testing"]["regression"]["comment"] =
            json!(format!("{text}\naarch64: Same as x86_64.\n"));
        assert_eq!(
            codes(&v),
            [(FindingCode::BorrowedEvidence, REGRESSION.to_owned())]
        );
        v["testing"]["regression"]["comment"] =
            json!(format!("{text}\naarch64: identical to x86_64.\n"));
        assert_eq!(codes(&v).len(), 1);
    }

    #[test]
    fn an_updated_host_needs_its_own_rollback_and_cleanup() {
        let row = "/testing/install/checks/0".to_owned();
        for (blocks, missing) in [
            (vec![cleanup(4), health(5)], "rollback"),
            (vec![rollback(3), health(5)], "cleanup"),
        ] {
            let mut v = clean();
            v["testing"]["regression"]["comment"] = json!(regression(&blocks));
            assert_eq!(
                codes(&v),
                [(FindingCode::TeardownEvidence, row.clone())],
                "{missing}"
            );
            assert_eq!(
                messages(&v),
                [format!(
                    "{HOST}: got the update but no quoted {missing} block of its own"
                )]
            );
        }
        let mut v = clean();
        v["testing"]["regression"]["comment"] = json!("Exercised examplepkg.");
        assert_eq!(
            messages(&v),
            [format!(
                "{HOST}: got the update but no quoted rollback or cleanup block of its own"
            )]
        );
        let mut v = clean();
        let short = |b: String| b.replace(HOST, "host-x86-1");
        v["testing"]["regression"]["comment"] = json!(regression(&[
            short(rollback(3)),
            short(cleanup(4)),
            short(health(5))
        ]));
        assert_eq!(codes(&v), [], "a short name is the same host");
    }

    #[test]
    fn the_last_quoted_command_after_a_cleanup_is_a_health_check() {
        for blocks in [
            vec![rollback(3), cleanup(4)],
            vec![rollback(3), health(4), cleanup(5)],
        ] {
            let mut v = clean();
            v["testing"]["regression"]["comment"] = json!(regression(&blocks));
            assert_eq!(
                codes(&v),
                [(FindingCode::NoFinalHealthCheck, REGRESSION.to_owned())]
            );
        }
        let mut v = clean();
        v["testing"]["regression"]["comment"] =
            json!(regression(&[block("h2", 1, "uname -r", "6.4\n", 0)]));
        v["testing"]["install"]["checks"] = json!([]);
        assert!(
            !codes(&v)
                .iter()
                .any(|(c, _)| *c == FindingCode::NoFinalHealthCheck),
            "a host nobody tore down owes no health check"
        );
    }

    /// Mutation caught: classing a block by its output lines too.
    #[test]
    fn only_the_command_line_classes_a_block() {
        let mut v = clean();
        let notes = block(HOST, 5, "cat notes", "systemctl --failed\n", 0);
        v["testing"]["regression"]["comment"] =
            json!(regression(&[rollback(3), cleanup(4), notes]));
        assert_eq!(
            codes(&v),
            [(FindingCode::NoFinalHealthCheck, REGRESSION.to_owned())]
        );
        let mut v = clean();
        let notes = block(HOST, 4, "uname -r", "zypper -n rm examplepkg-devel\n", 0);
        v["testing"]["regression"]["comment"] = json!(regression(&[rollback(3), notes, health(5)]));
        assert_eq!(
            codes(&v),
            [(
                FindingCode::TeardownEvidence,
                "/testing/install/checks/0".to_owned()
            )]
        );
    }

    /// Mutation caught: judging run order outside the evidence fields.
    #[test]
    fn run_order_is_judged_in_evidence_fields_only() {
        let mut v = clean();
        v["review"]["source"]["comment"] = json!(regression(&[cleanup(4), rollback(3)]));
        assert_eq!(codes(&v), []);
    }

    /// Mutation caught: grouping a host's blocks by the exact name.
    #[test]
    fn a_short_and_a_full_host_name_are_one_host_for_the_health_check() {
        let mut v = clean();
        let short = health(5).replace(HOST, "host-x86-1");
        v["testing"]["regression"]["comment"] =
            json!(regression(&[rollback(3), cleanup(4), short]));
        assert_eq!(codes(&v), []);
    }

    /// Mutations caught: shortening a dotted name or an IP literal.
    #[test]
    fn only_a_short_name_matches_a_full_one() {
        for (a, b) in [
            ("host-x86-1", "host-x86-1.suse.de"),
            ("host-x86-1.SUSE.de", "HOST-x86-1.suse.de"),
            ("10.1.1.1", "10.1.1.1"),
            ("fe80::1", "FE80::1"),
        ] {
            assert!(same_host(a, b), "{a} {b}");
            assert!(same_host(b, a), "{b} {a}");
        }
        for (a, b) in [
            ("10.1.1.1", "10.9.9.9"),
            ("10.1.1.1", "10"),
            ("a.suse.de", "a.example.com"),
            ("a.suse.de", "a.suse.de.example.com"),
            ("fe80::1", "fe80::2"),
            ("::ffff:10.1.1.1", "::ffff:10.9.9.9"),
            ("host-x86-1", "host-x86-2.suse.de"),
        ] {
            assert!(!same_host(a, b), "{a} {b}");
            assert!(!same_host(b, a), "{b} {a}");
        }
    }

    /// Mutation caught: crediting a host with a same-named host's teardown
    /// in another domain.
    #[test]
    fn another_domains_host_does_not_tear_this_one_down() {
        let mut v = clean();
        let other = |b: String| b.replace(HOST, "host-x86-1.example.com");
        v["testing"]["regression"]["comment"] = json!(regression(&[
            other(rollback(3)),
            other(cleanup(4)),
            other(health(5))
        ]));
        assert_eq!(
            codes(&v),
            [(
                FindingCode::TeardownEvidence,
                "/testing/install/checks/0".to_owned()
            )]
        );
    }

    /// Mutation caught: reading any "same as" as borrowed evidence.
    #[test]
    fn borrowed_evidence_points_at_another_host_or_arch() {
        for line in [
            "aarch64: same as on host-x86-1.",
            "Identical to the other hosts.",
            "Output as on x86_64.",
        ] {
            assert_eq!(
                codes(&with_regression_line(line)),
                [(FindingCode::BorrowedEvidence, REGRESSION.to_owned())],
                "{line}"
            );
        }
        for line in [
            "The output is the same as expected.",
            "Identical to the released version.",
            "Ran as on any other day.",
            "The install was on x86_64 only",
            "the same assertion held, x86_64",
        ] {
            assert_eq!(codes(&with_regression_line(line)), [], "{line}");
        }
    }

    /// Mutation caught: flagging command blocks outside the fields that
    /// record runs on reference hosts.
    #[test]
    fn an_unreferenced_block_off_the_host_testing_fields_is_no_warning() {
        let mut v = clean();
        v["issues"]["bsc#1234567"]["comment"] =
            json!("Checked the upstream fix:\n```\n$ git log -1 --oneline\nabc fix\n```");
        assert_eq!(codes(&v), []);
        let v = with_regression_line("```\n$ git log -1 --oneline\nabc fix\n```");
        assert_eq!(
            codes(&v),
            [(FindingCode::UnreferencedEvidence, REGRESSION.to_owned())]
        );
    }
}
