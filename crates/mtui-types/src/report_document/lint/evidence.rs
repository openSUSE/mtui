//! Rules over the evidence blocks a report quotes and the hosts they name.

use super::blocks::{
    Piece, QuotedBlock, Seal, block_header, declared_off_log, file_blocks, file_header,
    holds_sealed_footer, is_command_line, pieces, quoted_blocks, split_seal,
};
use super::classify::{
    ARCHES, Class, Simple, basename, classify, parse_commands, removes_packages, short_flag,
    simple_commands, verb,
};
use super::rollback::rollback_rules;
use super::{Field, quote};
use crate::report_document::check::{Finding, FindingCode};
use crate::report_document::{InstallCheck, ReportDocument, Verdict};
use std::collections::{BTreeMap, BTreeSet};

/// `log-mismatch` for each quoted block whose seal is broken and each sealed
/// block whose header is gone, `file-mismatch` likewise for file blocks, then
/// `unreferenced-evidence`, `run-order` and `borrowed-evidence` per evidence
/// field.
pub(super) fn evidence_rules(doc: &ReportDocument, fields: &[Field], out: &mut Vec<Finding>) {
    for b in quoted_blocks(doc)
        .into_iter()
        .filter(|b| b.seal == Seal::Broken)
    {
        out.push(Finding::new(
            FindingCode::LogMismatch,
            b.pointer,
            format!(
                "{} entry {}: the block was changed after mtui wrote it (its seal does not \
                 match); quote the entry again",
                b.host, b.entry
            ),
        ));
    }
    for b in file_blocks(doc) {
        let why = match b.seal {
            Seal::Broken => "the block was changed after mtui wrote it (its seal does not match)",
            Seal::Absent => "it carries no seal, so it was not written by mtui",
            Seal::Valid if !b.hash_holds => {
                "its content does not have the sha256 its footer states"
            }
            Seal::Valid => continue,
        };
        out.push(Finding::new(
            FindingCode::FileMismatch,
            b.pointer,
            format!(
                "{} {} upload {}: {why}; quote the upload again",
                b.host, b.path, b.upload
            ),
        ));
    }
    for field in fields {
        let mut headless = (false, false);
        for p in pieces(&field.text) {
            if let Piece::Block(body) = p
                && block_header(&body).is_none()
                && !body.first().is_some_and(|l| file_header(l).is_some())
                && holds_sealed_footer(body.iter().copied())
            {
                let text = body.join("\n");
                let file = split_seal(&text)
                    .0
                    .lines()
                    .next_back()
                    .is_some_and(|l| l.starts_with("[sha256 "));
                if file {
                    headless.1 = true;
                } else {
                    headless.0 = true;
                }
            }
        }
        if headless.0 {
            out.push(Finding::new(
                FindingCode::LogMismatch,
                field.pointer.clone(),
                "a block mtui sealed has lost its `<host> (log:<host>:<n>)` header, so it was \
                 changed after mtui wrote it; quote the entry again",
            ));
        }
        if headless.1 {
            out.push(Finding::new(
                FindingCode::FileMismatch,
                field.pointer.clone(),
                "a file block mtui sealed has lost its `<host> (file:<host>:<path>:upload=<k>)` \
                 header, so it was changed after mtui wrote it; quote the upload again",
            ));
        }
    }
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
                    // A sealed or file block is judged by its seal, never exempted.
                    None if holds_sealed_footer(body.iter().copied()) => {}
                    None if body.first().is_some_and(|l| file_header(l).is_some()) => {}
                    None if declared_off_log(&body) => {}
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
        if let Some(first) = unreferenced.first() {
            out.push(Finding::new(
                FindingCode::UnreferencedEvidence,
                field.pointer.clone(),
                format!(
                    "{} evidence block(s) carry no log reference, so mtui cannot tie them to \
                     what ran; quote the entry by the reference show_log prints, or open a \
                     block that is no run on a reference host with \
                     `[not from the mtui log: <why>]`: {}",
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

/// Host-scoped `teardown-evidence`, `no-final-health-check`,
/// `leftover-unchecked`, `rollback-unshown` and `rollback-incomplete`
/// findings. Short and full names are taken as one host.
pub(super) fn host_rules(doc: &ReportDocument, out: &mut Vec<Finding>) {
    let quoted: Vec<(QuotedBlock, Option<Class>)> = quoted_blocks(doc)
        .into_iter()
        .map(|b| {
            let class = classify(&[b.command()]);
            (b, class)
        })
        .collect();
    leftover_rules(doc, &quoted, out);
    rollback_rules(doc, &quoted, out);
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

/// `leftover-unchecked`: a host that got the update and quotes a package
/// removal (a cleanup other than `zypper rr`), where a package the update
/// added (one in a `PASSED` install check row's `after` and not its `before`)
/// is not shown gone by a block after its last removal. A block shows a package
/// gone when it is an `rpm` command naming it (or `<name>.<arch>`, or
/// `<name>-<version>[-<release>]` of the version the update installed) that
/// prints `package <name> is not installed`, a `zypper search
/// --installed-only` of it that prints `No matching items found`, an `rpm
/// -qa | grep <name>` whose grep printed nothing, or any run of a script
/// whose name holds `leftover` or `baseline`.
fn leftover_rules(
    doc: &ReportDocument,
    quoted: &[(QuotedBlock, Option<Class>)],
    out: &mut Vec<Finding>,
) {
    let Some(install) = &doc.testing.install else {
        return;
    };
    let removes = |b: &QuotedBlock| {
        simple_commands(b.command())
            .iter()
            .any(|w| removes_packages(w))
    };
    if !quoted.iter().any(|(b, _)| removes(b)) {
        return;
    }
    let mut seen: Vec<&str> = Vec::new();
    for (index, row) in install.checks.iter().enumerate() {
        let host = row.refhost.as_str();
        if seen.iter().any(|h| same_host(h, host)) {
            continue;
        }
        seen.push(host);
        let mut added: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for r in install
            .checks
            .iter()
            .filter(|r| same_host(&r.refhost, host) && records_all(r))
        {
            for (name, version) in r.after.iter().filter(|(p, _)| !r.before.contains_key(*p)) {
                added.entry(name).or_default().push(version);
            }
        }
        if added.is_empty() {
            continue;
        }
        let mine: Vec<&(QuotedBlock, Option<Class>)> = quoted
            .iter()
            .filter(|(b, _)| same_host(&b.host, host))
            .collect();
        let Some(cleanup) = mine
            .iter()
            .filter(|(b, _)| removes(b))
            .map(|(b, _)| b.entry)
            .max()
        else {
            continue;
        };
        let mut gone: BTreeSet<&str> = BTreeSet::new();
        let mut checked = false;
        for (block, _) in mine.iter().filter(|(b, _)| b.entry > cleanup) {
            let commands = parse_commands(block.command());
            checked |= commands.iter().any(|c| leftover_script(&c.words));
            gone.extend(
                shown_gone(block, &commands)
                    .iter()
                    .filter_map(|shown| added_name(&added, shown)),
            );
        }
        let left: Vec<&str> = added
            .keys()
            .filter(|p| !gone.contains(*p))
            .copied()
            .collect();
        if checked || left.is_empty() {
            continue;
        }
        out.push(Finding::new(
            FindingCode::LeftoverUnchecked,
            format!("/testing/install/checks/{index}"),
            format!(
                "{host}: no block after its cleanup (entry {cleanup}) shows what the update \
                 added gone; quote `rpm -q` of it, or a leftover check, after the cleanup: {}",
                quote(&left.join(", "))
            ),
        ));
    }
}

/// Whether a package `row` leaves out was not installed: `export` also leaves
/// out a version it could not record, and then never writes `PASSED`. A tester
/// who sets `PASSED` on such a row hides the gap.
pub(super) fn records_all(row: &InstallCheck) -> bool {
    *row.verdict == Some(Verdict::Passed)
}

/// The package of `added` that `shown` names: the name itself, or the name
/// followed by `-<version>` or `-<version>-<release>` of one it was
/// installed at, as `rpm -q` takes it.
pub(super) fn added_name<'a>(added: &BTreeMap<&'a str, Vec<&str>>, shown: &str) -> Option<&'a str> {
    let named = |name: &str| added.get_key_value(name).map(|(n, v)| (*n, v));
    if let Some((name, _)) = named(shown) {
        return Some(name);
    }
    shown.match_indices('-').find_map(|(at, _)| {
        let (name, versions) = named(&shown[..at])?;
        let v = &shown[at + 1..];
        versions
            .iter()
            .any(|installed| {
                let evr = without_arch(installed);
                v == evr || evr.split_once('-').is_some_and(|(version, _)| v == version)
            })
            .then_some(name)
    })
}

/// A block's stdout lines and recorded exit code, as a log reference writes
/// them: stdout, then `[stderr]` and its lines, then the `[exit code …]` or
/// `[no exit code recorded …]` footer.
pub(super) fn block_output(block: &QuotedBlock) -> (Vec<&str>, Option<i64>) {
    let rest: Vec<&str> = block.body.lines().skip(2).collect();
    let Some((footer, rest)) = rest.split_last() else {
        return (Vec::new(), None);
    };
    let code = footer
        .strip_prefix("[exit code ")
        .and_then(|f| f.split_once(','))
        .and_then(|(n, _)| n.parse().ok());
    let stdout = rest.iter().take_while(|l| **l != "[stderr]").copied();
    (stdout.collect(), code)
}

/// `name` without a trailing `.<arch>`.
pub(super) fn without_arch(name: &str) -> &str {
    name.rsplit_once('.')
        .filter(|(_, arch)| ARCHES.contains(arch))
        .map_or(name, |(base, _)| base)
}

/// The packages `block`, whose simple commands are `commands`, shows are
/// not installed.
pub(super) fn shown_gone(block: &QuotedBlock, commands: &[Simple]) -> Vec<String> {
    let (stdout, code) = block_output(block);
    let operands = |args: &[String]| -> Vec<String> {
        args.iter()
            .filter(|a| !a.starts_with('-'))
            .cloned()
            .collect()
    };
    let mut out = Vec::new();
    for command in commands {
        let words = &command.words;
        // What it prints elsewhere is not the output quoted.
        if command.redirects_stdout() {
            continue;
        }
        match basename(&words[0]) {
            "rpm" => {
                let args: BTreeSet<&str> = words[1..].iter().map(String::as_str).collect();
                out.extend(stdout.iter().filter_map(|l| {
                    let name = l
                        .strip_prefix("package ")?
                        .strip_suffix(" is not installed")?;
                    args.contains(name).then(|| without_arch(name).to_owned())
                }));
            }
            "zypper"
                if matches!(verb(&words[1..]), "se" | "search")
                    && words[1..]
                        .iter()
                        .any(|a| a == "--installed-only" || short_flag(a, 'i'))
                    && stdout
                        .iter()
                        .any(|l| l.trim_start().starts_with("No matching items found")) =>
            {
                // The verb and a `--root` directory are operands too; only added
                // packages are kept.
                out.extend(operands(&words[1..]));
            }
            _ => {}
        }
    }
    // `rpm -qa | grep <name>`, neither redirecting its stdout, perhaps
    // followed by `echo`s grep does not feed:
    // stdout holding nothing but what they echo, and some of it, says grep
    // matched nothing.
    if let [rpm, grep, rest @ ..] = commands
        && rpm.piped
        && !grep.piped
        && basename(&rpm.words[0]) == "rpm"
        && rpm.words[1..].iter().any(|a| short_flag(a, 'q'))
        && rpm.words[1..]
            .iter()
            .any(|a| a == "--all" || short_flag(a, 'a'))
        && !rpm.redirects_stdout()
        && basename(&grep.words[0]) == "grep"
        && !grep.redirects_stdout()
        && !grep.words[1..].iter().any(|a| {
            ["--invert-match", "--count", "--quiet", "--silent"].contains(&a.as_str())
                || ['v', 'c', 'q'].iter().any(|f| short_flag(a, *f))
        })
        && rest.iter().all(|c| basename(&c.words[0]) == "echo")
        && if rest.is_empty() {
            code == Some(1)
        } else {
            !stdout.is_empty()
        }
        && stdout
            .iter()
            .all(|l| rest.iter().any(|c| c.words[1..].join(" ") == *l))
        && let Some(pattern) = operands(&grep.words[1..]).into_iter().next()
    {
        out.push(pattern);
    }
    out
}

/// Whether a command runs a leftover or baseline check script.
fn leftover_script(words: &[String]) -> bool {
    let script = match basename(&words[0]) {
        "sh" | "bash" => words[1..].iter().find(|a| !a.starts_with('-')),
        _ => words.first(),
    };
    script.is_some_and(|s| {
        let name = basename(s).to_ascii_lowercase();
        name.contains("leftover") || name.contains("baseline")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report_document::check::FindingSeverity;
    use crate::report_document::lint::testkit::*;

    /// The findings of `v` but the rollback rules', which `rollback`'s tests
    /// judge.
    fn findings(v: &Value) -> Vec<Finding> {
        let doc: ReportDocument = v.to_string().parse().unwrap();
        lint(&doc, &LintPolicy::default())
            .into_iter()
            .filter(|f| {
                !matches!(
                    f.code,
                    FindingCode::RollbackUnshown | FindingCode::RollbackIncomplete
                )
            })
            .collect()
    }

    fn codes(v: &Value) -> Vec<(FindingCode, String)> {
        findings(v)
            .into_iter()
            .map(|f| (f.code, f.pointer))
            .collect()
    }

    fn messages(v: &Value) -> Vec<String> {
        findings(v).into_iter().map(|f| f.message).collect()
    }

    #[test]
    fn a_hand_typed_evidence_block_is_judged_in_evidence_fields_only() {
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

    /// The clean report whose update also installed `examplepkg-extra`, its
    /// regression quoting `blocks`.
    fn added(blocks: &[String]) -> Value {
        let mut v = clean();
        v["testing"]["install"]["checks"][0]["after"]["examplepkg-extra"] =
            json!("1.2.3-1.1.x86_64");
        v["testing"]["regression"]["comment"] = json!(regression(blocks));
        v
    }

    fn rpm_q(n: usize, out: &str) -> String {
        block(HOST, n, "rpm -q examplepkg-extra", out, 1)
    }

    const GONE: &str = "package examplepkg-extra is not installed\n";
    const ROW: &str = "/testing/install/checks/0";

    #[test]
    fn a_package_the_update_added_must_be_shown_gone_after_the_cleanup() {
        let v = added(&[rollback(3), cleanup(4), health(5)]);
        assert_eq!(
            codes(&v),
            [(FindingCode::LeftoverUnchecked, ROW.to_owned())]
        );
        assert_eq!(
            messages(&v),
            [format!(
                "{HOST}: no block after its cleanup (entry 4) shows what the update added \
                 gone; quote `rpm -q` of it, or a leftover check, after the cleanup: \
                 examplepkg-extra"
            )]
        );
        let v = added(&[rollback(3), rpm_q(4, GONE), cleanup(5), health(6)]);
        assert_eq!(
            codes(&v),
            [(FindingCode::LeftoverUnchecked, ROW.to_owned())],
            "a query before the cleanup shows nothing"
        );
        let grep = |cmd: &str, out: &str, code: i16| block(HOST, 5, cmd, out, code);
        let found = "examplepkg-extra-1.2.3-1.1.x86_64\n";
        let not_installed = |name: &str| format!("package {name} is not installed\n");
        // Each check that shows nothing, then the nearest one that shows the
        // package gone, so a rule that never sees a package gone fails too.
        for (miss, hit) in [
            (rpm_q(5, found), rpm_q(5, GONE)),
            (grep("rpm -q examplepkg", GONE, 1), rpm_q(5, GONE)),
            (grep("cat examplepkg-extra", GONE, 1), rpm_q(5, GONE)),
            (
                grep("rpm -qa | grep examplepkg-extra", found, 0),
                grep("rpm -qa | grep examplepkg-extra", "", 1),
            ),
            (
                grep("rpm -qa | grep -v examplepkg-extra", "", 1),
                grep("rpm -qa | grep examplepkg-extra", "", 1),
            ),
            (
                grep("rpm -qa | grep -q examplepkg-extra", "", 0),
                grep("rpm -qa | grep examplepkg-extra", "", 1),
            ),
            (
                grep("rpm -qa | grep examplepkg-extra", "", 2),
                grep("rpm -qa | grep examplepkg-extra", "", 1),
            ),
            (
                grep("rpm -qa | grep examplepkg-extra", found, 1),
                grep("rpm -qa | grep examplepkg-extra", "", 1),
            ),
            (
                grep("rpm -qa 2>&1 | grep examplepkg-extra", found, 0),
                grep("rpm -qa 2>&1 | grep examplepkg-extra", "", 1),
            ),
            (
                grep("rpm -qa | grep examplepkg-extra | echo none", "none\n", 0),
                grep("rpm -qa | grep examplepkg-extra || echo none", "none\n", 0),
            ),
            (
                grep(
                    "rpm -qa | grep examplepkg-extra; echo none",
                    &format!("{found}none\n"),
                    0,
                ),
                grep("rpm -qa | grep examplepkg-extra; echo none", "none\n", 0),
            ),
            (
                grep(
                    "rpm -qa | grep examplepkg-extra && echo found",
                    &format!("{found}found\n"),
                    0,
                ),
                grep("rpm -qa | grep examplepkg-extra || echo none", "none\n", 0),
            ),
            (
                grep("rpm -qa | grep examplepkg-extra && echo found", "", 1),
                grep("rpm -qa | grep examplepkg-extra || echo none", "none\n", 0),
            ),
            (
                grep("rpm -qa | grep -q examplepkg-extra || echo none", "", 0),
                grep("rpm -qa | grep examplepkg-extra || echo none", "none\n", 0),
            ),
            (
                grep(
                    "rpm -qa | grep -q examplepkg-extra && echo still-installed",
                    "still-installed\n",
                    0,
                ),
                grep("rpm -qa | grep examplepkg-extra || echo none", "none\n", 0),
            ),
            (
                grep(
                    "rpm -qa | grep examplepkg-extra >/dev/null && echo still-installed || echo none",
                    "still-installed\n",
                    0,
                ),
                grep(
                    "rpm -qa | grep examplepkg-extra && echo still-installed || echo none",
                    "none\n",
                    0,
                ),
            ),
            (
                grep(
                    "rpm -qa | grep examplepkg-extra >/dev/null; echo done",
                    "done\n",
                    0,
                ),
                grep("rpm -qa | grep examplepkg-extra; echo done", "done\n", 0),
            ),
            (
                grep(
                    "rpm -qa | grep examplepkg-extra &>/dev/null; echo done",
                    "done\n",
                    0,
                ),
                grep(
                    "rpm -qa | grep examplepkg-extra 2>/dev/null; echo done",
                    "done\n",
                    0,
                ),
            ),
            (
                grep(
                    "rpm -qa | grep examplepkg-extra > /tmp/o; echo ok",
                    "ok\n",
                    0,
                ),
                grep("rpm -qa | grep examplepkg-extra; echo ok", "ok\n", 0),
            ),
            (
                grep(
                    "rpm -qa | grep examplepkg-extra>>/tmp/o; echo ok",
                    "ok\n",
                    0,
                ),
                grep("rpm -qa | grep examplepkg-extra; echo ok", "ok\n", 0),
            ),
            (
                grep("rpm -qa | grep examplepkg-extra 1>/tmp/o", "", 1),
                grep("rpm -qa | grep examplepkg-extra 2>/tmp/e", "", 1),
            ),
            (
                grep("rpm -qa | grep examplepkg-extra >|/tmp/o", "", 1),
                grep("rpm -qa | grep examplepkg-extra 2>>/tmp/e", "", 1),
            ),
            (
                grep(
                    "rpm -qa | grep examplepkg-extra 2>&1>/dev/null; echo done",
                    "done\n",
                    0,
                ),
                grep(
                    "rpm -qa | grep examplepkg-extra 2>&1; echo done",
                    "done\n",
                    0,
                ),
            ),
            (
                grep(
                    "rpm -q examplepkg-extra >/dev/null; echo 'package examplepkg-extra is not \
                     installed'",
                    GONE,
                    0,
                ),
                grep("rpm -q examplepkg-extra 2>/dev/null", GONE, 1),
            ),
            (
                grep(
                    "zypper -n se -i examplepkg-extra >/dev/null; echo 'No matching items found.'",
                    "No matching items found.\n",
                    0,
                ),
                grep(
                    "zypper -n se -i examplepkg-extra 2>/dev/null",
                    "No matching items found.\n",
                    104,
                ),
            ),
            (
                grep("rpm -qa >/tmp/all | grep examplepkg-extra", "", 1),
                grep("rpm -qa 2>/dev/null | grep examplepkg-extra", "", 1),
            ),
            (
                grep("rpm -qa | grep --quiet examplepkg-extra", "", 1),
                grep("rpm -qa | grep examplepkg-extra", "", 1),
            ),
            (
                grep("rpm -qa | grep --silent examplepkg-extra", "", 1),
                grep("rpm -qa | grep examplepkg-extra", "", 1),
            ),
            (
                grep(
                    "rpm -q examplepkg-extra-1.2.2",
                    &not_installed("examplepkg-extra-1.2.2"),
                    1,
                ),
                grep(
                    "rpm -q examplepkg-extra-1.2.3",
                    &not_installed("examplepkg-extra-1.2.3"),
                    1,
                ),
            ),
            (
                grep(
                    "rpm -q examplepkg-extra-devel",
                    &not_installed("examplepkg-extra-devel"),
                    1,
                ),
                grep(
                    "rpm -q examplepkg-extra-1.2.3-1.1",
                    &not_installed("examplepkg-extra-1.2.3-1.1"),
                    1,
                ),
            ),
            (
                grep(
                    "zypper -n se examplepkg-extra",
                    "No matching items found.\n",
                    104,
                ),
                grep(
                    "zypper -n se -i examplepkg-extra",
                    "No matching items found.\n",
                    104,
                ),
            ),
            (
                grep(
                    "zypper --root /mnt se examplepkg-extra",
                    "No matching items found.\n",
                    104,
                ),
                grep(
                    "zypper --root /mnt se -i examplepkg-extra",
                    "No matching items found.\n",
                    104,
                ),
            ),
        ] {
            let blocks = |b: &String| vec![rollback(3), cleanup(4), b.clone(), health(6)];
            assert_eq!(
                codes(&added(&blocks(&miss))),
                [(FindingCode::LeftoverUnchecked, ROW.to_owned())],
                "{miss}"
            );
            assert_eq!(codes(&added(&blocks(&hit))), [], "{hit}");
        }
    }

    /// Mutations caught: trying only the last `-` of the shown name, or
    /// only its first, as the end of the package name.
    #[test]
    fn a_shown_name_is_the_package_and_perhaps_its_version() {
        let added: BTreeMap<&str, Vec<&str>> = BTreeMap::from([
            ("foo", vec!["1.0-1.1.x86_64"]),
            ("foo-bar", vec!["2.0-3.noarch"]),
        ]);
        for (shown, want) in [
            ("foo", Some("foo")),
            ("foo-bar", Some("foo-bar")),
            ("foo-1.0", Some("foo")),
            ("foo-1.0-1.1", Some("foo")),
            ("foo-bar-2.0", Some("foo-bar")),
            ("foo-bar-2.0-3", Some("foo-bar")),
            ("foo-2.0", None),
            ("foo-bar-1.0", None),
            ("foo-baz", None),
        ] {
            assert_eq!(added_name(&added, shown), want, "{shown}");
        }
    }

    /// Mutation caught: an architecture list without the Arm or RISC-V names.
    #[test]
    fn an_architecture_suffix_is_no_part_of_the_name() {
        for arch in ["x86_64", "armv7l", "armv6l", "riscv64"] {
            assert_eq!(without_arch(&format!("examplepkg.{arch}")), "examplepkg");
        }
        assert_eq!(without_arch("libexample.so"), "libexample.so");
    }

    /// Mutations caught: taking a version missing from `before` as added
    /// whatever the row's verdict, and letting an undecided row hide what a
    /// `PASSED` row of the same host added.
    #[test]
    fn only_a_passed_row_says_the_update_added_a_package() {
        let owed = [(FindingCode::LeftoverUnchecked, ROW.to_owned())];
        let mut v = added(&[rollback(3), cleanup(4), health(5)]);
        let passed = v["testing"]["install"]["checks"][0].clone();
        assert_eq!(codes(&v), owed);
        for verdict in [json!(null), json!("FAILED")] {
            v["testing"]["install"]["checks"][0]["verdict"] = verdict.clone();
            assert_eq!(codes(&v), [], "{verdict}");
        }
        v["testing"]["install"]["checks"]
            .as_array_mut()
            .unwrap()
            .push(passed);
        assert_eq!(codes(&v), owed);
    }

    /// Mutation caught: judging from the first cleanup, not the last.
    #[test]
    fn a_check_before_the_last_cleanup_does_not_count() {
        let v = added(&[
            rollback(3),
            cleanup(4),
            rpm_q(5, GONE),
            cleanup(6),
            health(7),
        ]);
        assert_eq!(
            codes(&v),
            [(FindingCode::LeftoverUnchecked, ROW.to_owned())]
        );
        assert!(messages(&v)[0].contains("(entry 6)"), "{:?}", messages(&v));
    }

    /// Mutations caught: owing a check for a repository removal, and taking
    /// one for the last cleanup.
    #[test]
    fn a_repository_removal_owes_no_leftover_check() {
        let rr = |n| block(HOST, n, "zypper -n rr update-repo", "", 0);
        assert_eq!(codes(&added(&[rollback(3), rr(4), health(5)])), []);
        assert_eq!(
            codes(&added(&[
                rollback(3),
                cleanup(4),
                rpm_q(5, GONE),
                rr(6),
                health(7)
            ])),
            []
        );
    }

    /// Mutations caught: judging a host once per row, and reading only its
    /// first row's packages.
    #[test]
    fn a_host_is_judged_once_on_every_row_of_its_own() {
        let mut v = added(&[]);
        let rows = v["testing"]["install"]["checks"].as_array_mut().unwrap();
        let mut second = rows[0].clone();
        second["after"] =
            json!({"examplepkg": "1.2.3-1.1.x86_64", "examplepkg-other": "1.0-1.1.x86_64"});
        let mut other = rows[0].clone();
        other["refhost"] = json!("h2.suse.de");
        rows.push(second);
        rows.push(other);
        let h2 = |b: String| b.replace(HOST, "h2.suse.de");
        v["testing"]["regression"]["comment"] = json!(regression(&[
            rollback(3),
            cleanup(4),
            rpm_q(5, GONE),
            health(6),
            h2(rollback(3)),
            h2(cleanup(4)),
            h2(rpm_q(5, GONE)),
            h2(health(6)),
        ]));
        let leftovers: Vec<_> = codes(&v)
            .into_iter()
            .filter(|(c, _)| *c == FindingCode::LeftoverUnchecked)
            .collect();
        assert_eq!(
            leftovers,
            [(FindingCode::LeftoverUnchecked, ROW.to_owned())]
        );
        assert!(
            messages(&v)
                .iter()
                .any(|m| m.starts_with(&format!("{HOST}:")) && m.ends_with(": examplepkg-other")),
            "{:?}",
            messages(&v)
        );
    }

    /// Mutations caught: owing a check for an upgraded package, for a host
    /// with no cleanup, or for another host's query; and not reading a short
    /// host name, a query among several commands, or a leftover script.
    #[test]
    fn a_query_or_leftover_check_after_the_cleanup_shows_it_gone() {
        for blocks in [
            vec![rollback(3), cleanup(4), rpm_q(5, GONE), health(6)],
            vec![
                rollback(3),
                cleanup(4),
                rpm_q(5, GONE).replace(HOST, "HOST-x86-1"),
                health(6),
            ],
            vec![
                rollback(3),
                cleanup(4),
                block(
                    HOST,
                    5,
                    "uname -r; rpm -q examplepkg examplepkg-extra",
                    &format!("6.4\nexamplepkg-1.2.2-1.1.x86_64\n{GONE}"),
                    1,
                ),
                health(6),
            ],
            vec![
                rollback(3),
                cleanup(4),
                block(HOST, 5, "bash ./leftover_check.sh", "clean\n", 0),
                health(6),
            ],
            vec![
                rollback(3),
                cleanup(4),
                block(
                    HOST,
                    5,
                    "rpm -q examplepkg-extra.x86_64",
                    "package examplepkg-extra.x86_64 is not installed\n",
                    1,
                ),
                health(6),
            ],
            vec![
                rollback(3),
                cleanup(4),
                block(
                    HOST,
                    5,
                    "zypper -n se -i examplepkg-extra",
                    "Loading repository data...\nReading installed packages...\nNo matching items found.\n",
                    104,
                ),
                health(6),
            ],
            vec![
                rollback(3),
                cleanup(4),
                block(
                    HOST,
                    5,
                    "zypper --non-interactive search examplepkg-extra --installed-only",
                    "No matching items found.\n",
                    104,
                ),
                health(6),
            ],
            vec![
                rollback(3),
                cleanup(4),
                block(
                    HOST,
                    5,
                    "zypper -R /mnt se -i examplepkg-extra",
                    "No matching items found.\n",
                    104,
                ),
                health(6),
            ],
            vec![
                rollback(3),
                cleanup(4),
                block(HOST, 5, "rpm -qa | grep examplepkg-extra", "", 1),
                health(6),
            ],
            vec![
                rollback(3),
                cleanup(4),
                block(HOST, 5, "rpm -qa | grep -w examplepkg-extra", "", 1),
                health(6),
            ],
        ] {
            assert_eq!(codes(&added(&blocks)), [], "{blocks:?}");
        }
        let v = added(&[rollback(3), health(5)]);
        assert_eq!(
            codes(&v),
            [(FindingCode::TeardownEvidence, ROW.to_owned())],
            "no cleanup, nothing after it to owe"
        );
        let other = block("h2", 6, "rpm -q examplepkg-extra", GONE, 1);
        let v = added(&[rollback(3), cleanup(4), health(5), other]);
        assert_eq!(
            codes(&v),
            [(FindingCode::LeftoverUnchecked, ROW.to_owned())]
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

    /// Mutations caught: judging only the host-testing fields, judging the
    /// top-level or review comments, or keeping the warning severity.
    #[test]
    fn a_typed_block_is_an_error_in_every_evidence_field() {
        let typed = "```\n$ git log -1 --oneline\nabc fix\n```";
        let mut v = clean();
        v["issues"]["bsc#1234567"]["comment"] = json!(format!("Checked the fix:\n{typed}"));
        v["testing"]["install"]["comment"] = json!(format!(
            "{}\n{typed}",
            v["testing"]["install"]["comment"].as_str().unwrap()
        ));
        let found = findings(&v);
        assert_eq!(
            found
                .iter()
                .map(|f| (f.code, f.pointer.as_str(), f.severity()))
                .collect::<Vec<_>>(),
            [
                (
                    FindingCode::UnreferencedEvidence,
                    "/issues/bsc#1234567/comment",
                    FindingSeverity::Error
                ),
                (
                    FindingCode::UnreferencedEvidence,
                    INSTALL,
                    FindingSeverity::Error
                )
            ]
        );
        let mut v = clean();
        v["comment"] = json!(typed);
        v["review"]["source"]["comment"] = json!(typed);
        v["review"]["build_log"]["comment"] = json!(typed);
        assert_eq!(codes(&v), []);
    }

    /// Mutations caught: not reading the declaration, accepting it with no
    /// reason, or accepting it anywhere but the block's first line.
    #[test]
    fn a_declared_off_log_block_is_not_judged() {
        let declared = |first: &str| {
            with_regression_line(&format!("```\n{first}\n$ git log -1 --oneline\nabc\n```"))
        };
        assert_eq!(
            codes(&declared("[not from the mtui log: upstream checkout]")),
            []
        );
        for first in [
            "[not from the mtui log: ]",
            "[not from the mtui log:  ]",
            "[not from the mtui log: upstream checkout",
            "not from the mtui log: upstream checkout",
        ] {
            assert_eq!(
                codes(&declared(first)),
                [(FindingCode::UnreferencedEvidence, REGRESSION.to_owned())],
                "{first}"
            );
        }
        let late = with_regression_line(
            "```\n$ git log -1 --oneline\n[not from the mtui log: upstream]\n```",
        );
        assert_eq!(
            codes(&late),
            [(FindingCode::UnreferencedEvidence, REGRESSION.to_owned())]
        );
    }

    /// Mutations caught: letting the off-log label exempt a sealed block,
    /// or judging only blocks whose header survived.
    #[test]
    fn a_relabelled_sealed_block_is_a_mismatch() {
        let sealed = sealed_block("h2", 7, "uname -r", "6.4.0\n", 0);
        let label = "[not from the mtui log: typed]";
        for edited in [
            sealed.replacen("```text\n", &format!("```text\n{label}\n"), 1),
            sealed.replacen("h2 (log:h2:7)", label, 1),
            sealed.replacen("h2 (log:h2:7)\n", "", 1),
        ] {
            let mut v = clean();
            v["issues"]["bsc#1234567"]["comment"] = json!(edited.clone());
            assert_eq!(
                codes(&v),
                [(
                    FindingCode::LogMismatch,
                    "/issues/bsc#1234567/comment".to_owned()
                )],
                "{edited}"
            );
        }
    }

    /// Mutations caught: not reading the seal, reading it only in the
    /// host-testing fields, or reporting an intact one.
    #[test]
    fn an_edited_sealed_block_is_a_mismatch_without_any_protocol() {
        let mut v = clean();
        let sealed = sealed_block("h2", 7, "uname -r", "6.4.0\n", 0);
        v["issues"]["bsc#1234567"]["comment"] = json!(sealed.clone());
        assert_eq!(codes(&v), []);
        let edited = sealed.replace("6.4.0", "6.4.1");
        for pointer in ["/issues/bsc#1234567/comment", "/comment"] {
            let mut v = clean();
            let field = if pointer == "/comment" {
                &mut v["comment"]
            } else {
                &mut v["issues"]["bsc#1234567"]["comment"]
            };
            *field = json!(edited.clone());
            assert_eq!(
                codes(&v),
                [(FindingCode::LogMismatch, pointer.to_owned())],
                "{pointer}"
            );
            assert_eq!(
                messages(&v),
                [String::from(
                    "h2 entry 7: the block was changed after mtui wrote it (its seal does not \
                     match); quote the entry again"
                )]
            );
        }
    }

    /// Mutations caught: not judging a file block, letting its content read
    /// as typed evidence, accepting one with no seal, or trusting a seal
    /// over content that does not have the stated hash.
    #[test]
    fn a_file_block_is_judged_by_its_seal_and_hash() {
        use crate::report_document::lint::{sealed, split_seal};
        const ISSUE: &str = "/issues/bsc#1234567/comment";
        let shown = file_block("h2", "/tmp/repro.sh", 1, "$ not run here\necho ok\n");
        let mut v = clean();
        v["issues"]["bsc#1234567"]["comment"] = json!(shown.clone());
        assert_eq!(codes(&v), []);
        let body = shown
            .strip_prefix("```text\n")
            .and_then(|b| b.strip_suffix("```"))
            .unwrap();
        let edited = body.replace("echo ok", "echo no");
        let resealed = sealed(&split_seal(&edited).0);
        let unsealed = split_seal(body).0;
        for (block, why) in [
            (
                edited,
                "the block was changed after mtui wrote it (its seal does not match)",
            ),
            (
                resealed,
                "its content does not have the sha256 its footer states",
            ),
            (
                unsealed,
                "it carries no seal, so it was not written by mtui",
            ),
        ] {
            v["issues"]["bsc#1234567"]["comment"] = json!(format!("```text\n{block}```"));
            assert_eq!(
                codes(&v),
                [(FindingCode::FileMismatch, ISSUE.to_owned())],
                "{block}"
            );
            assert_eq!(
                messages(&v),
                [format!(
                    "h2 /tmp/repro.sh upload 1: {why}; quote the upload again"
                )]
            );
        }
        let headless = shown.replacen("h2 (file:h2:/tmp/repro.sh:upload=1)\n", "", 1);
        v["issues"]["bsc#1234567"]["comment"] = json!(headless);
        assert_eq!(codes(&v), [(FindingCode::FileMismatch, ISSUE.to_owned())]);
    }
}
