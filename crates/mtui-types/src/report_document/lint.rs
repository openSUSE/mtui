//! Rules over what the tester wrote: the fenced blocks a `{{log:}}`
//! reference expands to, the hosts they name, the test-platform slots the
//! report declares and the review flags, and the QE policy over issues,
//! stated gaps, scripts and text that must not be in a report.
//!
//! Pure: [`lint`] reads the document only. Comparing a quoted block with the
//! command protocol it names is the caller's, through [`quoted_blocks`].

use std::collections::{BTreeMap, BTreeSet};

use super::check::{Finding, FindingCode};
use super::testing::{KERNEL_BLOCK_BEGIN, KERNEL_BLOCK_END};
use super::{IssueStatus, PlatformRef, ReportDocument, Verdict};

/// What the configuration lets [`lint`] accept.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LintPolicy {
    /// Architectures whose uncovered slots are a note, not a warning.
    pub accepted_gap_arches: Vec<String>,
}

/// One fenced block a log reference expanded to, as the document holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotedBlock {
    /// The field holding it.
    pub pointer: String,
    /// The host its header names.
    pub host: String,
    /// The 1-based protocol entry its header names.
    pub entry: usize,
    /// The text between the fences, each line ended by `\n`.
    pub body: String,
}

impl QuotedBlock {
    /// The command its `$` line shows.
    fn command(&self) -> &str {
        let line = self.body.lines().nth(1).unwrap_or_default();
        line.strip_prefix("$ ").unwrap_or(line)
    }
}

/// A string field the tester writes.
struct Field {
    pointer: String,
    text: String,
    /// Whether command evidence belongs here.
    evidence: bool,
    /// Whether it records runs on the reference hosts.
    host_runs: bool,
}

/// One line of prose, or one fenced block's lines.
enum Piece<'t> {
    Line(&'t str),
    Block(Vec<&'t str>),
}

/// What a quoted command does to the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Rollback,
    Update,
    Cleanup,
    Health,
}

fn escape(token: &str) -> String {
    token.replace('~', "~0").replace('/', "~1")
}

/// `text` without the block the kernel export rewrites, found as its splice
/// finds it: the first end marker and the last begin marker before it.
fn without_export_block(text: &str) -> String {
    let Some(end) = text.find(KERNEL_BLOCK_END) else {
        return text.to_owned();
    };
    let Some(start) = text[..end].rfind(KERNEL_BLOCK_BEGIN) else {
        return text.to_owned();
    };
    format!(
        "{}{}",
        &text[..start],
        &text[end + KERNEL_BLOCK_END.len()..]
    )
}

/// Every string field the tester writes, in document order.
fn fields(doc: &ReportDocument) -> Vec<Field> {
    let mut out = Vec::new();
    let mut push = |pointer: String, text: Option<&String>, evidence: bool, host_runs: bool| {
        if let Some(text) = text {
            out.push(Field {
                pointer,
                text: without_export_block(text),
                evidence,
                host_runs,
            });
        }
    };
    push("/comment".to_owned(), doc.comment.as_ref(), false, false);
    for (key, issue) in &doc.issues {
        push(
            format!("/issues/{}/comment", escape(key.as_str())),
            issue.comment.as_ref(),
            true,
            false,
        );
    }
    if let Some(install) = &doc.testing.install {
        push(
            "/testing/install/comment".to_owned(),
            install.comment.as_ref(),
            true,
            true,
        );
    }
    if let Some(regression) = &doc.testing.regression {
        push(
            "/testing/regression/comment".to_owned(),
            regression.comment.as_ref(),
            true,
            true,
        );
    }
    if let Some(review) = &doc.review {
        push(
            "/review/source/comment".to_owned(),
            review.source.comment.as_ref(),
            false,
            false,
        );
        push(
            "/review/build_log/comment".to_owned(),
            review.build_log.comment.as_ref(),
            false,
            false,
        );
    }
    out
}

/// The fence character and length opening a block, if `line` opens one.
fn fence_open(line: &str) -> Option<(char, usize)> {
    let t = line.trim_start_matches(' ');
    if line.len() - t.len() > 3 {
        return None;
    }
    let ch = t.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let n = t.chars().take_while(|c| *c == ch).count();
    (n >= 3 && !(ch == '`' && t[n..].contains('`'))).then_some((ch, n))
}

fn fence_close(line: &str, ch: char, n: usize) -> bool {
    let t = line.trim();
    t.chars().count() >= n && t.chars().all(|c| c == ch)
}

/// `text` as prose lines and fenced blocks; an unclosed fence runs to the end.
fn pieces(text: &str) -> Vec<Piece<'_>> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if let Some((ch, n)) = fence_open(lines[i]) {
            let body: Vec<&str> = lines[i + 1..]
                .iter()
                .take_while(|l| !fence_close(l, ch, n))
                .copied()
                .collect();
            i += body.len() + 2;
            out.push(Piece::Block(body));
        } else {
            out.push(Piece::Line(lines[i]));
            i += 1;
        }
    }
    out
}

/// The host and entry of a `<host> (log:<host>:<n>)` header line.
fn log_header(line: &str) -> Option<(&str, usize)> {
    let inner = line.strip_suffix(')')?;
    let at = inner.rfind(" (log:")?;
    let host = &inner[..at];
    let (named, entry) = inner[at + " (log:".len()..].rsplit_once(':')?;
    let positive = !entry.is_empty() && entry.bytes().all(|b| b.is_ascii_digit());
    let entry: usize = entry.parse().ok().filter(|n| positive && *n > 0)?;
    (!host.is_empty() && named == host).then_some((host, entry))
}

/// Whether `line` reads as a command someone ran: `$ cmd`, a shell prompt
/// such as `host:~ # cmd`, or the command line `run` and `show_log` print
/// (`host:-> cmd [0]`, `host:~> cmd [0]`).
fn is_command_line(line: &str) -> bool {
    let t = line.trim();
    if let Some(rest) = t.strip_prefix("$ ") {
        return !rest.trim().is_empty();
    }
    let Some((who, rest)) = t.split_once(':') else {
        return false;
    };
    if (rest.starts_with("-> ") || rest.starts_with("~> ")) && t.ends_with(']') {
        return !who.is_empty();
    }
    let host_like = |w: &str| {
        !w.is_empty()
            && w.chars()
                .all(|c| c.is_ascii_alphanumeric() || ".@-_".contains(c))
    };
    if !host_like(who) {
        return false;
    }
    // `\S*\s?[#$] +\S`: a path, at most one space, the prompt, the command.
    let path = rest.split(char::is_whitespace).next().unwrap_or_default();
    let after = match path.strip_suffix(['#', '$']) {
        Some(_) => &rest[path.len()..],
        None => match rest[path.len()..].strip_prefix(' ') {
            Some(a) => match a.strip_prefix(['#', '$']) {
                Some(a) => a,
                None => return false,
            },
            None => return false,
        },
    };
    after.starts_with(' ') && !after.trim().is_empty()
}

/// A block's header, when a log reference wrote it.
fn block_header<'t>(body: &[&'t str]) -> Option<(&'t str, usize)> {
    let header = log_header(body.first()?)?;
    body.get(1)?.starts_with("$ ").then_some(header)
}

/// The simple commands of `line`: split on `;`, `&&`, `||` and `|`, each as
/// words, with `sudo`, `env` and leading assignments dropped.
fn simple_commands(line: &str) -> Vec<Vec<String>> {
    line.split([';', '|', '&'])
        .map(|part| {
            let words = shlex::split(part)
                .unwrap_or_else(|| part.split_whitespace().map(str::to_owned).collect());
            words
                .into_iter()
                .skip_while(|w| w == "sudo" || w == "env" || is_assignment(w))
                .collect::<Vec<String>>()
        })
        .filter(|words| !words.is_empty())
        .collect()
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

fn basename(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// The verb of a zypper-like command: its first word that is no option.
fn verb(args: &[String]) -> &str {
    args.iter()
        .map(String::as_str)
        .find(|a| !a.starts_with('-'))
        .unwrap_or("")
}

fn patch_type(args: &[String]) -> bool {
    args.windows(2)
        .any(|w| (w[0] == "-t" || w[0] == "--type") && w[1] == "patch")
        || args.iter().any(|a| a == "-tpatch" || a == "--type=patch")
}

/// What one simple command does, if it is one of the classes the rules need.
fn classify_simple(words: &[String]) -> Option<Class> {
    let name = basename(&words[0]);
    let args = &words[1..];
    if args.iter().any(|a| a == "--oldpackage") {
        return Some(Class::Rollback);
    }
    let has = |word: &str| args.iter().any(|a| a == word);
    let dry = has("--dry-run") || has("-D");
    match name {
        "zypper" => match verb(args) {
            "patch" | "up" | "update" | "dup" | "dist-upgrade" => Some(Class::Update),
            "in" | "install" if patch_type(args) => Some(Class::Update),
            "rm" | "remove" | "rr" | "removerepo" if !dry => Some(Class::Cleanup),
            "ve" | "verify" => Some(Class::Health),
            _ => None,
        },
        "rpm" => {
            if args.iter().any(|a| a == "--erase" || short_flag(a, 'e')) {
                Some(Class::Cleanup)
            } else if args.iter().any(|a| a == "--verify" || short_flag(a, 'V')) {
                Some(Class::Health)
            } else {
                None
            }
        }
        "transactional-update" => {
            if has("rollback") {
                Some(Class::Rollback)
            } else if has("patch") || has("up") || has("dup") || patch_type(args) {
                Some(Class::Update)
            } else if args
                .windows(2)
                .any(|w| w[0] == "pkg" && (w[1] == "rm" || w[1] == "remove"))
            {
                Some(Class::Cleanup)
            } else {
                None
            }
        }
        "snapper" if has("rollback") => Some(Class::Rollback),
        "yum" | "dnf" => match verb(args) {
            "downgrade" => Some(Class::Rollback),
            "update" | "upgrade" => Some(Class::Update),
            "remove" | "erase" => Some(Class::Cleanup),
            _ => None,
        },
        "systemctl"
            if has("--failed") || has("--state=failed") || verb(args) == "is-system-running" =>
        {
            Some(Class::Health)
        }
        _ => {
            let script = match name {
                "sh" | "bash" => args
                    .iter()
                    .find(|a| !a.starts_with('-'))
                    .map(String::as_str),
                _ => Some(words[0].as_str()),
            };
            script
                .map(|s| basename(s).to_ascii_lowercase())
                .filter(|s| s.contains("health") || s.contains("baseline"))
                .map(|_| Class::Health)
        }
    }
}

/// Whether `arg` is a short-option cluster holding `flag`, such as `-evh`.
fn short_flag(arg: &str, flag: char) -> bool {
    arg.strip_prefix('-')
        .is_some_and(|f| !f.starts_with('-') && f.contains(flag))
}

/// The class of a quoted command, the strongest of its simple commands:
/// rollback, then update, cleanup, health check.
fn classify(lines: &[&str]) -> Option<Class> {
    let mut found: Vec<Class> = lines
        .iter()
        .flat_map(|l| simple_commands(l))
        .filter_map(|w| classify_simple(&w))
        .collect();
    found.sort_by_key(|c| *c as u8);
    found.first().copied()
}

/// Every block a log reference wrote, in document order.
#[must_use]
pub fn quoted_blocks(doc: &ReportDocument) -> Vec<QuotedBlock> {
    let mut out = Vec::new();
    for field in fields(doc) {
        for piece in pieces(&field.text) {
            if let Piece::Block(body) = piece
                && let Some((host, entry)) = block_header(&body)
            {
                let mut text = body.join("\n");
                text.push('\n');
                out.push(QuotedBlock {
                    pointer: field.pointer.clone(),
                    host: host.to_owned(),
                    entry,
                    body: text,
                });
            }
        }
    }
    out
}

/// The first `LIMIT` characters of `text`, every secret masked first so no
/// finding carries one.
fn quote(text: &str) -> String {
    const LIMIT: usize = 120;
    let text: Vec<String> = text
        .lines()
        .map(|l| masked_secrets(l).unwrap_or_else(|| l.to_owned()))
        .collect();
    let text = text.join("\n");
    let line: String = text.trim().chars().take(LIMIT).collect();
    if text.trim().chars().count() > LIMIT {
        format!("{line}…")
    } else {
        line
    }
}

/// A slot's version as its digits, so `15-SP6` and `15.6` are one version.
fn version_key(version: &str) -> Vec<String> {
    version
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

fn platform_version(base: &PlatformRef) -> String {
    if base.minor.to_ascii_uppercase().starts_with("SP") {
        format!("{}-{}", base.major, base.minor)
    } else if base.minor.is_empty() {
        base.major.clone()
    } else {
        format!("{}.{}", base.major, base.minor)
    }
}

/// A `Not on host: <product> <version> <arch> — <why>; cover: <cover>` line.
#[derive(Debug, Clone, PartialEq, Eq)]
struct NotOnHost {
    version: String,
    arch: String,
    cover: Vec<i64>,
}

const NOT_ON_HOST: &str = "Not on host: ";

/// The fixed-form gap line, or `None` when `line` is not one.
fn not_on_host(line: &str) -> Option<NotOnHost> {
    let rest = line.trim().strip_prefix(NOT_ON_HOST)?;
    let (head, tail) = rest.split_once(" — ")?;
    let [_, version, arch] = head.split_whitespace().collect::<Vec<_>>()[..] else {
        return None;
    };
    let (why, cover) = tail.rsplit_once("; cover: ")?;
    if why.trim().is_empty() {
        return None;
    }
    let cover = match cover.trim() {
        "none" => Vec::new(),
        jobs => {
            let ids: Vec<&str> = jobs
                .strip_prefix("openQA ")?
                .split([',', ' '])
                .filter(|s| !s.is_empty())
                .collect();
            let ids: Option<Vec<i64>> = ids.iter().map(|s| s.parse().ok()).collect();
            ids.filter(|v| !v.is_empty())?
        }
    };
    Some(NotOnHost {
        version: version.to_owned(),
        arch: arch.to_owned(),
        cover,
    })
}

/// Every finding about the tester's text and flags under `policy`.
#[must_use]
pub fn lint(doc: &ReportDocument, policy: &LintPolicy) -> Vec<Finding> {
    let fields = fields(doc);
    let mut out = Vec::new();
    evidence_rules(doc, &fields, &mut out);
    host_rules(doc, &mut out);
    slot_rules(doc, &fields, policy, &mut out);
    flag_rules(doc, &mut out);
    issue_rules(doc, &mut out);
    gap_rules(doc, &fields, &mut out);
    script_rules(&fields, &mut out);
    secret_rules(&fields, &mut out);
    placeholder_rules(doc, &fields, &mut out);
    out.sort_by_key(Finding::severity);
    out
}

/// `unreferenced-evidence`, `run-order` and `borrowed-evidence`, per evidence
/// field; `unreferenced-evidence` only where runs on reference hosts belong.
fn evidence_rules(doc: &ReportDocument, fields: &[Field], out: &mut Vec<Finding>) {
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
struct Others {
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
        ["same as", "identical to", "identical on", "as on"]
            .iter()
            .flat_map(|phrase| lower.match_indices(phrase).map(|(at, p)| at + p.len()))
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

/// Whether `a` and `b` name one host, either by its short name perhaps,
/// ignoring case.
#[must_use]
pub fn same_host(a: &str, b: &str) -> bool {
    let short = |h: &str| h.split('.').next().unwrap_or(h).to_ascii_lowercase();
    a.eq_ignore_ascii_case(b) || short(a) == short(b)
}

/// `teardown-evidence` and `no-final-health-check`, a host's short and full
/// names taken as one host.
fn host_rules(doc: &ReportDocument, out: &mut Vec<Finding>) {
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

/// `slot-owed` and `slot-gap-accepted`: on a `PASSED` report that records
/// host testing, a declared slot needs an install check row or a stated gap.
fn slot_rules(doc: &ReportDocument, fields: &[Field], policy: &LintPolicy, out: &mut Vec<Finding>) {
    let Some(install) = &doc.testing.install else {
        return;
    };
    if doc.verdict.0 != Some(Verdict::Passed) {
        return;
    }
    let checks = &install.checks;
    let kernel = doc
        .testing
        .regression
        .as_ref()
        .and_then(|r| r.comment.as_deref())
        .is_some_and(|c| c.contains(KERNEL_BLOCK_END));
    if checks.is_empty() && kernel {
        return;
    }
    let tested: BTreeSet<(Vec<String>, &str)> = checks
        .iter()
        .map(|c| (version_key(&c.target.version), c.target.arch.as_str()))
        .collect();
    let hosted: BTreeSet<&str> = checks.iter().map(|c| c.target.arch.as_str()).collect();
    let gaps: BTreeSet<(Vec<String>, String)> = fields
        .iter()
        .flat_map(|f| f.text.lines().filter_map(not_on_host))
        .map(|g| (version_key(&g.version), g.arch))
        .collect();
    let mut seen = BTreeSet::new();
    for (index, platform) in doc.install.test_platforms.iter().enumerate() {
        let version = platform_version(&platform.base);
        let key = version_key(&version);
        for arch in &platform.archs {
            if key.is_empty()
                || !seen.insert((key.clone(), arch.clone()))
                || tested.contains(&(key.clone(), arch.as_str()))
                || gaps.contains(&(key.clone(), arch.clone()))
            {
                continue;
            }
            let listed = policy.accepted_gap_arches.contains(arch);
            let accepted = listed && !hosted.contains(arch.as_str());
            let code = if accepted {
                FindingCode::SlotGapAccepted
            } else {
                FindingCode::SlotOwed
            };
            let tail = if accepted {
                "; [lint] accepted_gap_arches accepts the architecture"
            } else if listed {
                "; [lint] accepted_gap_arches lists the architecture, but the report names a \
                 reference host on it"
            } else {
                ""
            };
            out.push(Finding::new(
                code,
                format!("/install/test_platforms/{index}"),
                format!(
                    "{} {version} {arch}: no install check row and no `{}` line{tail}",
                    platform.base.class,
                    NOT_ON_HOST.trim_end()
                ),
            ));
        }
    }
}

/// `flag-conflict`: a test suite judged sufficient that is not present.
/// `test_suite_passed` is left alone: generated documents set it `true` with
/// no suite present, and nothing owes it then.
fn flag_rules(doc: &ReportDocument, out: &mut Vec<Finding>) {
    let Some(review) = &doc.review else {
        return;
    };
    let log = &review.build_log;
    if log.test_suite_present.0 == Some(false) && log.test_suite_sufficient.0 == Some(true) {
        out.push(Finding::new(
            FindingCode::FlagConflict,
            "/review/build_log/test_suite_sufficient",
            "true while test_suite_present is false",
        ));
    }
}

/// The command a hand-typed command line shows, its `$ ` dropped.
fn typed_command(line: &str) -> &str {
    let t = line.trim();
    t.strip_prefix("$ ").unwrap_or(t).trim()
}

/// The commands a field quotes: each block's `$` line, and each hand-typed
/// command line.
fn commands(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for piece in pieces(text) {
        if let Piece::Block(body) = piece {
            if block_header(&body).is_some() {
                out.push(typed_command(body[1]).to_owned());
            } else {
                out.extend(
                    body.iter()
                        .filter(|l| is_command_line(l))
                        .map(|l| typed_command(l).to_owned()),
                );
            }
        }
    }
    out
}

/// `fixed-without-before-after` and `reproducer-unclaimed`, per issue.
fn issue_rules(doc: &ReportDocument, out: &mut Vec<Finding>) {
    let security = doc
        .update
        .category
        .as_deref()
        .is_some_and(|c| c.eq_ignore_ascii_case("security"));
    for (key, issue) in &doc.issues {
        let base = format!("/issues/{}", escape(key.as_str()));
        if let Some(steps) = issue
            .l3
            .as_ref()
            .and_then(|l3| l3.reproducer.as_deref())
            .filter(|r| !r.trim().is_empty())
            && issue.reproducer.0 == Some(false)
        {
            out.push(Finding::new(
                FindingCode::ReproducerUnclaimed,
                format!("{base}/reproducer"),
                format!(
                    "false while the L3 record names a reproducer: {}",
                    quote(steps)
                ),
            ));
        }
        if !security || issue.new == Some(true) || issue.status.0 != Some(IssueStatus::Fixed) {
            continue;
        }
        let text = issue.comment.as_deref().unwrap_or_default();
        let quoted = commands(text);
        let pair = quoted
            .iter()
            .enumerate()
            .any(|(i, c)| quoted[i + 1..].contains(c));
        let blocker = text.lines().any(|l| l.trim_start().starts_with("Blocker:"));
        if !pair && !(blocker && !quoted.is_empty()) {
            out.push(Finding::new(
                FindingCode::FixedWithoutBeforeAfter,
                format!("{base}/comment"),
                "FIXED on a security update, but no command is quoted twice (on the released \
                 build and on the update) and no `Blocker:` line names what stopped it, with \
                 the steps tried quoted",
            ));
        }
    }
}

/// `not-on-host-form`, `not-on-host-ran`, `install-only-cover` and
/// `openqa-claim-without-job`.
fn gap_rules(doc: &ReportDocument, fields: &[Field], out: &mut Vec<Finding>) {
    let tested: BTreeSet<(Vec<String>, &str)> = doc
        .testing
        .install
        .iter()
        .flat_map(|i| &i.checks)
        .map(|c| (version_key(&c.target.version), c.target.arch.as_str()))
        .collect();
    let install_jobs: BTreeSet<i64> = doc
        .testing
        .openqa
        .iter()
        .flat_map(|o| &o.install)
        .flat_map(|i| &i.jobs)
        .filter_map(|j| j.job)
        .collect();
    for field in fields {
        let mut claims = Vec::new();
        let pieces = pieces(&field.text);
        for (at, piece) in pieces.iter().enumerate() {
            let Piece::Line(line) = *piece else {
                continue;
            };
            let lower = line.trim_start().to_lowercase();
            if lower.starts_with("not on host") {
                let Some(gap) = not_on_host(line) else {
                    out.push(Finding::new(
                        FindingCode::NotOnHostForm,
                        field.pointer.clone(),
                        format!(
                            "not the form `Not on host: <product> <version> <arch> — <why>; \
                             cover: <none | openQA <job id>>`: {}",
                            quote(line)
                        ),
                    ));
                    continue;
                };
                if tested.contains(&(version_key(&gap.version), gap.arch.as_str())) {
                    out.push(Finding::new(
                        FindingCode::NotOnHostRan,
                        field.pointer.clone(),
                        format!(
                            "an install check row ran on {} {}, so it is not a gap: {}",
                            gap.version,
                            gap.arch,
                            quote(line)
                        ),
                    ));
                }
                for job in gap.cover.iter().filter(|j| install_jobs.contains(j)) {
                    out.push(Finding::new(
                        FindingCode::InstallOnlyCover,
                        field.pointer.clone(),
                        format!(
                            "openQA job {job} is one of testing.openqa's install jobs, which \
                             cover no function: {}",
                            quote(line)
                        ),
                    ));
                }
            } else if field.evidence
                && lower.contains("openqa")
                && ["passed", "green", "covered", "covers", "succeeded"]
                    .iter()
                    .any(|w| lower.contains(w))
                && !paragraph_has_job_id(&pieces, at)
            {
                claims.push(line);
            }
        }
        if let Some(first) = claims.first() {
            out.push(Finding::new(
                FindingCode::OpenqaClaimWithoutJob,
                field.pointer.clone(),
                format!(
                    "an openQA result claimed without a job id: {}",
                    quote(first)
                ),
            ));
        }
    }
}

/// Whether the paragraph of the line at `at` (the prose lines around it, up
/// to a blank line) holds a job id.
fn paragraph_has_job_id(pieces: &[Piece<'_>], at: usize) -> bool {
    let prose = |p: &&Piece<'_>| matches!(p, Piece::Line(l) if !l.trim().is_empty());
    let before = pieces[..at].iter().rev().take_while(prose);
    let after = pieces[at..].iter().take_while(prose);
    before
        .chain(after)
        .any(|p| matches!(p, Piece::Line(l) if has_job_id(l)))
}

/// Whether `line` holds a run of at least five digits, as an openQA job id.
fn has_job_id(line: &str) -> bool {
    line.split(|c: char| !c.is_ascii_digit())
        .any(|run| run.len() >= 5)
}

/// The path a command runs from a scratch directory, if it runs one.
fn scratch_script(words: &[String]) -> Option<&str> {
    let first = words.first()?;
    let script = match basename(first) {
        "sh" | "bash" | "source" | "." | "perl" | "ruby" => {
            words[1..].iter().find(|a| !a.starts_with('-'))?
        }
        name if name.starts_with("python") => words[1..].iter().find(|a| !a.starts_with('-'))?,
        _ => first,
    };
    ["/tmp/", "/var/tmp/"]
        .iter()
        .any(|dir| script.starts_with(dir))
        .then_some(script.as_str())
}

/// `unshown-script`: a script run from a scratch directory, whose source no
/// `cat` of it and no listing under a line naming it shows.
fn script_rules(fields: &[Field], out: &mut Vec<Finding>) {
    let mut run: Vec<(String, String)> = Vec::new();
    let mut shown: BTreeSet<String> = BTreeSet::new();
    for field in fields {
        let mut lead = "";
        for piece in pieces(&field.text) {
            match piece {
                Piece::Line(line) => {
                    if !line.trim().is_empty() {
                        lead = line;
                    }
                }
                Piece::Block(body) => {
                    let lines: Vec<&str> = if block_header(&body).is_some() {
                        vec![typed_command(body[1])]
                    } else {
                        body.iter()
                            .filter(|l| is_command_line(l))
                            .map(|l| typed_command(l))
                            .collect()
                    };
                    if lines.is_empty() {
                        shown.extend(lead.split_whitespace().map(|w| {
                            basename(w.trim_matches(|c: char| "`'\":,.()".contains(c))).to_owned()
                        }));
                    }
                    for words in lines.iter().flat_map(|l| simple_commands(l)) {
                        if basename(&words[0]) == "cat" {
                            shown.extend(words[1..].iter().map(|w| basename(w).to_owned()));
                        }
                        if let Some(path) = scratch_script(&words)
                            && !run.iter().any(|(_, p)| p == path)
                        {
                            run.push((field.pointer.clone(), path.to_owned()));
                        }
                    }
                }
            }
        }
    }
    for (pointer, path) in run {
        if !shown.contains(basename(&path)) {
            out.push(Finding::new(
                FindingCode::UnshownScript,
                pointer,
                format!(
                    "runs {path}, whose source the report does not show: quote a `cat` of it, \
                     or list it under a line naming it"
                ),
            ));
        }
    }
}

const SECRET_KEYS: [&str; 6] = ["password", "passwd", "secret", "token", "api_key", "apikey"];

/// A value that reads as a real secret rather than a placeholder.
fn plausible_secret(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    value.chars().count() >= 4
        && !value.starts_with(['<', '$', '*', '{', '%', '['])
        && !value.chars().all(|c| c == 'x' || c == 'X' || c == '*')
        && ![
            "none", "null", "redacted", "masked", "<set>", "true", "false",
        ]
        .contains(&lower.as_str())
}

/// `line` with the first literal secret it holds replaced by `***`, if any:
/// a `<key>: <value>` or `<key>=<value>` for a password-like key, an
/// `Authorization: Bearer|Basic <value>` header, or a URL's password.
fn masked_secret(line: &str) -> Option<String> {
    let lower = line.to_ascii_lowercase();
    let mask = |start: usize, len: usize| format!("{}***{}", &line[..start], &line[start + len..]);
    let value_at = |from: usize| -> (usize, usize) {
        let rest = &line[from..];
        let skip = rest.len() - rest.trim_start_matches([' ', '"', '\'']).len();
        let value = &rest[skip..];
        let len = match rest[..skip].chars().next_back().filter(|c| *c != ' ') {
            Some(quote) => value.find(quote),
            None => value.find(|c: char| c.is_whitespace() || "\"',;)}]".contains(c)),
        }
        .unwrap_or(value.len());
        (from + skip, len)
    };
    for key in SECRET_KEYS {
        for (at, _) in lower.match_indices(key) {
            let after = at + key.len();
            let rest = &line[after..];
            let sep = rest.len() - rest.trim_start_matches(['"', '\'', ' ']).len();
            let Some(next) = line[after + sep..].chars().next() else {
                continue;
            };
            if next != ':' && next != '=' {
                continue;
            }
            let (start, len) = value_at(after + sep + 1);
            if plausible_secret(&line[start..start + len]) {
                return Some(mask(start, len));
            }
        }
    }
    if let Some(at) = lower.find("authorization:") {
        let rest = lower[at + "authorization:".len()..].trim_start();
        for scheme in ["bearer ", "basic "] {
            if rest.starts_with(scheme) {
                let from = line.len() - rest.len() + scheme.len();
                let (start, len) = value_at(from);
                if plausible_secret(&line[start..start + len]) {
                    return Some(mask(start, len));
                }
            }
        }
    }
    for (at, _) in line.match_indices("://") {
        let authority = &line[at + 3..];
        let end = authority
            .find(|c: char| c == '/' || c.is_whitespace())
            .unwrap_or(authority.len());
        let Some((userinfo, _)) = authority[..end].rsplit_once('@') else {
            continue;
        };
        if let Some((_, password)) = userinfo.split_once(':')
            && plausible_secret(password)
        {
            let start = at + 3 + userinfo.len() - password.len();
            return Some(mask(start, password.len()));
        }
    }
    None
}

/// `line` with every literal secret masked, or `None` when it holds none.
/// Terminates: a mask is never itself a plausible secret.
fn masked_secrets(line: &str) -> Option<String> {
    let mut masked = masked_secret(line)?;
    while let Some(more) = masked_secret(&masked) {
        masked = more;
    }
    Some(masked)
}

/// `secret-in-text`: one finding per field, every value masked.
fn secret_rules(fields: &[Field], out: &mut Vec<Finding>) {
    for field in fields {
        let found: Vec<String> = field.text.lines().filter_map(masked_secrets).collect();
        if let Some(first) = found.first() {
            out.push(Finding::new(
                FindingCode::SecretInText,
                field.pointer.clone(),
                format!(
                    "{} line(s) hold a literal password, token or key; remove it and rotate \
                     it: {}",
                    found.len(),
                    quote(first)
                ),
            ));
        }
    }
}

/// Trackers whose ids are numbers.
const NUMERIC_TRACKERS: [&str; 5] = ["bsc#", "boo#", "bnc#", "bug#", "poo#"];

/// The bug ids in `text` that hold no real number, such as `bsc#TBD`.
fn placeholder_ids(text: &str) -> Vec<&str> {
    let lower = text.to_ascii_lowercase();
    let mut out = Vec::new();
    for tracker in NUMERIC_TRACKERS {
        for (at, _) in lower.match_indices(tracker) {
            if lower[..at]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric())
            {
                continue;
            }
            let from = at + tracker.len();
            let len = text[from..]
                .find(|c: char| c.is_whitespace() || ",.;:)]}\"'".contains(c))
                .unwrap_or(text.len() - from);
            let id = &text[from..from + len];
            if id.is_empty()
                || !id.bytes().all(|b| b.is_ascii_digit())
                || id.bytes().all(|b| b == b'0')
            {
                out.push(&text[at..from + len]);
            }
        }
    }
    out
}

/// `placeholder-bug-id`, in an issue key or in the tester's text.
fn placeholder_rules(doc: &ReportDocument, fields: &[Field], out: &mut Vec<Finding>) {
    for key in doc.issues.keys() {
        if !placeholder_ids(key.as_str()).is_empty() {
            out.push(Finding::new(
                FindingCode::PlaceholderBugId,
                format!("/issues/{}", escape(key.as_str())),
                format!("{key} is a placeholder, not a bug id"),
            ));
        }
    }
    for field in fields {
        let ids = placeholder_ids(&field.text);
        if !ids.is_empty() {
            out.push(Finding::new(
                FindingCode::PlaceholderBugId,
                field.pointer.clone(),
                format!("placeholder bug id(s): {}", quote(&ids.join(", "))),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::fixtures::MAXIMAL;

    const HOST: &str = "host-x86-1.suse.de";

    /// A block as a log reference expands it.
    fn block(host: &str, n: usize, cmd: &str, out: &str, code: i16) -> String {
        format!(
            "```text\n{host} (log:{host}:{n})\n$ {cmd}\n{out}[exit code {code}, runtime 1 s]\n```"
        )
    }

    fn rollback(n: usize) -> String {
        block(
            HOST,
            n,
            "rpm -q examplepkg &>/dev/null  && zypper -n in -C --force-resolution --oldpackage \
             -y examplepkg=1.2.2-1.1",
            "done\n",
            0,
        )
    }

    fn cleanup(n: usize) -> String {
        block(HOST, n, "zypper -n rm examplepkg-devel", "", 0)
    }

    fn health(n: usize) -> String {
        block(HOST, n, "systemctl --failed", "0 loaded units listed.\n", 0)
    }

    fn regression(blocks: &[String]) -> String {
        format!("Exercised examplepkg.\n\n{}\n", blocks.join("\n\n"))
    }

    /// The maximal fixture finished, its one updated host's rollback, cleanup
    /// and final health check quoted, its other slot a stated gap.
    fn clean() -> Value {
        let mut v: Value = serde_json::from_str(MAXIMAL).unwrap();
        v["testing"]["install"]["checks"]
            .as_array_mut()
            .unwrap()
            .truncate(1);
        v["testing"]["install"]["comment"] = json!(
            "host-x86-1: ok\n\nNot on host: SLES 15-SP6 aarch64 — no reference host; cover: none"
        );
        v["testing"]["regression"] = json!({
            "verdict": "PASSED",
            "comment": regression(&[rollback(3), cleanup(4), health(5)]),
        });
        v
    }

    fn run(v: &Value, policy: &LintPolicy) -> Vec<(FindingCode, String)> {
        let doc: ReportDocument = v.to_string().parse().unwrap();
        lint(&doc, policy)
            .into_iter()
            .map(|f| (f.code, f.pointer))
            .collect()
    }

    fn codes(v: &Value) -> Vec<(FindingCode, String)> {
        run(v, &LintPolicy::default())
    }

    fn messages(v: &Value) -> Vec<String> {
        let doc: ReportDocument = v.to_string().parse().unwrap();
        lint(&doc, &LintPolicy::default())
            .into_iter()
            .map(|f| f.message)
            .collect()
    }

    const REGRESSION: &str = "/testing/regression/comment";

    #[test]
    fn a_clean_report_has_no_finding() {
        assert_eq!(codes(&clean()), []);
    }

    #[test]
    fn quoted_blocks_are_read_back_as_written() {
        let doc: ReportDocument = clean().to_string().parse().unwrap();
        let blocks = quoted_blocks(&doc);
        assert_eq!(
            blocks
                .iter()
                .map(|b| (b.pointer.as_str(), b.host.as_str(), b.entry))
                .collect::<Vec<_>>(),
            [
                (REGRESSION, HOST, 3),
                (REGRESSION, HOST, 4),
                (REGRESSION, HOST, 5)
            ]
        );
        assert_eq!(
            blocks[2].body,
            format!(
                "{HOST} (log:{HOST}:5)\n$ systemctl --failed\n0 loaded units listed.\n\
                     [exit code 0, runtime 1 s]\n"
            )
        );
    }

    #[test]
    fn a_header_names_one_host_twice_and_a_positive_entry() {
        assert_eq!(log_header("h1 (log:h1:2)"), Some(("h1", 2)));
        assert_eq!(
            log_header("fe80::1 (log:fe80::1:12)"),
            Some(("fe80::1", 12))
        );
        for line in [
            "h1 (log:h2:2)",
            "h1 (log:h1:0)",
            "h1 (log:h1:+1)",
            "(log::1)",
            "h1",
        ] {
            assert_eq!(log_header(line), None, "{line}");
        }
    }

    #[test]
    fn command_lines_are_prompts_not_prose() {
        for line in [
            "$ uname -r",
            "host-x86-1:~ # zypper lr",
            "host:~# ls",
            "h1:/tmp $ ./t.sh",
            "h1:-> uname -r [0]",
            "h1, h2:~> ls [-1]",
        ] {
            assert!(is_command_line(line), "{line}");
        }
        for line in [
            "Result: passed",
            "$",
            "int main() {",
            "a b:~ # ls",
            "see: #12",
        ] {
            assert!(!is_command_line(line), "{line}");
        }
    }

    #[test]
    fn commands_are_classed_by_what_they_do_to_the_host() {
        for (cmd, want) in [
            (
                "rpm -q a &>/dev/null  && zypper -n in -C --force-resolution --oldpackage -y a=1",
                Some(Class::Rollback),
            ),
            ("transactional-update -n rollback", Some(Class::Rollback)),
            ("snapper rollback 42", Some(Class::Rollback)),
            (
                "zypper -n in -l -y -t patch SUSE-2026-1",
                Some(Class::Update),
            ),
            ("zypper -n patch", Some(Class::Update)),
            ("zypper -n rm a b", Some(Class::Cleanup)),
            ("sudo zypper -n rr repo", Some(Class::Cleanup)),
            ("rpm -evh a", Some(Class::Cleanup)),
            ("transactional-update -n pkg rm a", Some(Class::Cleanup)),
            ("zypper -x -n rm --dry-run a", None),
            ("zypper -n ve", Some(Class::Health)),
            ("rpm -Va", Some(Class::Health)),
            ("systemctl --failed", Some(Class::Health)),
            ("sh /tmp/host_baseline_check.sh", Some(Class::Health)),
            ("/tmp/healthcheck", Some(Class::Health)),
            ("rpm -q a", None),
            ("uname -r", None),
            ("zypper -n se a", None),
        ] {
            assert_eq!(classify(&[cmd]), want, "{cmd}");
        }
        // The strongest class of a multi-command script wins.
        assert_eq!(
            classify(&["zypper -n rr r", "zypper -n in -l -y -t patch P"]),
            Some(Class::Update)
        );
    }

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

    #[test]
    fn a_passed_report_owes_every_declared_slot() {
        let pointer = "/install/test_platforms/0".to_owned();
        let mut v = clean();
        v["testing"]["install"]["comment"] = json!("host-x86-1: ok");
        assert_eq!(codes(&v), [(FindingCode::SlotOwed, pointer.clone())]);
        assert_eq!(
            messages(&v),
            ["SLES 15-SP6 aarch64: no install check row and no `Not on host:` line"]
        );
        let accepted = LintPolicy {
            accepted_gap_arches: vec!["aarch64".to_owned()],
        };
        assert_eq!(
            run(&v, &accepted),
            [(FindingCode::SlotGapAccepted, pointer.clone())]
        );
        let other = LintPolicy {
            accepted_gap_arches: vec!["s390x".to_owned()],
        };
        assert_eq!(run(&v, &other), [(FindingCode::SlotOwed, pointer)]);
        v["verdict"] = json!("FAILED");
        assert_eq!(codes(&v), [], "a rejected report owes no slot");
        v["verdict"] = json!("PASSED");
        v["testing"].as_object_mut().unwrap().remove("install");
        assert!(
            !codes(&v).iter().any(|(c, _)| *c == FindingCode::SlotOwed),
            "openQA covers the slots of a report without host testing"
        );
    }

    #[test]
    fn a_gap_line_names_its_slot_in_the_fixed_form() {
        assert_eq!(
            not_on_host("Not on host: SLES 15-SP6 s390x — no host; cover: openQA 123, 456"),
            Some(NotOnHost {
                version: "15-SP6".to_owned(),
                arch: "s390x".to_owned(),
                cover: vec![123, 456],
            })
        );
        for line in [
            "Not on host: SLES 15-SP6 s390x — no host; cover: openQA",
            "Not on host: SLES 15-SP6 s390x — ; cover: none",
            "Not on host: SLES s390x — no host; cover: none",
            "Not on host: SLES 15-SP6 s390x - no host; cover: none",
            "not on host: SLES 15-SP6 s390x — no host; cover: none",
        ] {
            assert_eq!(not_on_host(line), None, "{line}");
        }
    }

    #[test]
    fn a_suite_judged_sufficient_without_being_present_is_a_conflict() {
        let mut v = clean();
        v["review"]["build_log"]["test_suite_present"] = json!(false);
        v["review"]["build_log"]["test_suite_sufficient"] = json!(false);
        assert_eq!(codes(&v), [], "a generated `passed: true` is no conflict");
        v["review"]["build_log"]["test_suite_sufficient"] = json!(true);
        assert_eq!(
            codes(&v),
            [(
                FindingCode::FlagConflict,
                "/review/build_log/test_suite_sufficient".to_owned()
            )]
        );
        v["review"]["build_log"]["test_suite_present"] = json!(true);
        assert_eq!(codes(&v), []);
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

    /// Mutation caught: reading any "same as" as borrowed evidence.
    #[test]
    fn borrowed_evidence_points_at_another_host_or_arch() {
        for line in [
            "aarch64: same as on host-x86-1.",
            "Identical to the other hosts.",
            "Output as on x86_64.",
        ] {
            assert_eq!(
                codes(&with_line(line)),
                [(FindingCode::BorrowedEvidence, REGRESSION.to_owned())],
                "{line}"
            );
        }
        for line in [
            "The output is the same as expected.",
            "Identical to the released version.",
            "Ran as on any other day.",
        ] {
            assert_eq!(codes(&with_line(line)), [], "{line}");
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
        let v = with_line("```\n$ git log -1 --oneline\nabc fix\n```");
        assert_eq!(
            codes(&v),
            [(FindingCode::UnreferencedEvidence, REGRESSION.to_owned())]
        );
    }

    /// Mutation caught: accepting the gap while the report names a reference
    /// host on the architecture.
    #[test]
    fn an_accepted_arch_with_a_reference_host_still_owes_the_slot() {
        let mut v = clean();
        v["testing"]["install"]["comment"] = json!("host-x86-1: ok");
        let mut row = v["testing"]["install"]["checks"][0].clone();
        row["target"]["version"] = json!("15-SP5");
        row["target"]["arch"] = json!("aarch64");
        row["refhost"] = json!("host-aarch64-1.suse.de");
        v["testing"]["install"]["checks"]
            .as_array_mut()
            .unwrap()
            .push(row);
        let accepted = LintPolicy {
            accepted_gap_arches: vec!["aarch64".to_owned()],
        };
        let slots: Vec<_> = run(&v, &accepted)
            .into_iter()
            .filter(|(_, p)| p.starts_with("/install/"))
            .collect();
        assert_eq!(
            slots,
            [(
                FindingCode::SlotOwed,
                "/install/test_platforms/0".to_owned()
            )]
        );
    }

    /// Mutations caught: dropping the kernel exemption, or granting it to a
    /// kernel report that has install check rows.
    #[test]
    fn a_kernel_report_without_install_rows_owes_no_slot() {
        let owed = |v: &Value| {
            codes(v)
                .into_iter()
                .filter(|(c, _)| *c == FindingCode::SlotOwed)
                .count()
        };
        let kernel = format!("{KERNEL_BLOCK_BEGIN}\nltp: ok\n{KERNEL_BLOCK_END}");
        let mut v = clean();
        v["testing"]["install"]["comment"] = json!("host-x86-1: ok");
        v["testing"]["regression"]["comment"] = json!(kernel);
        assert_eq!(owed(&v), 1, "a row keeps the slots owed");
        v["testing"]["install"]["checks"] = json!([]);
        assert_eq!(owed(&v), 0);
        v["testing"]["regression"]["comment"] = json!("Exercised examplepkg.");
        assert_eq!(owed(&v), 2);
    }

    fn with_line(line: &str) -> Value {
        let mut v = clean();
        let text = v["testing"]["regression"]["comment"]
            .as_str()
            .unwrap()
            .to_owned();
        v["testing"]["regression"]["comment"] = json!(format!("{text}\n{line}\n"));
        v
    }

    #[test]
    fn the_kernel_export_block_is_not_the_testers_evidence() {
        use super::super::testing::KERNEL_BLOCK_BEGIN;
        let mut v = clean();
        let text = v["testing"]["regression"]["comment"]
            .as_str()
            .unwrap()
            .to_owned();
        v["testing"]["regression"]["comment"] = json!(format!(
            "{text}\n{KERNEL_BLOCK_BEGIN}\n```\n$ ltp\nok\n```\n{KERNEL_BLOCK_END}\n"
        ));
        assert_eq!(codes(&v), []);
    }

    fn with_regression_line(line: &str) -> Value {
        let mut v = clean();
        let text = v["testing"]["regression"]["comment"]
            .as_str()
            .unwrap()
            .to_owned();
        v["testing"]["regression"]["comment"] = json!(format!("{text}\n{line}\n"));
        v
    }

    /// The fixture's issue, filed by the pipeline rather than the tester.
    fn pipeline_issue(comment: &str) -> Value {
        let mut v = clean();
        let issue = &mut v["issues"]["bsc#1234567"];
        issue.as_object_mut().unwrap().remove("new");
        issue["comment"] = json!(comment);
        v
    }

    #[test]
    fn a_fixed_security_bug_needs_a_before_and_after_run_or_a_blocker() {
        let pointer = "/issues/bsc#1234567/comment".to_owned();
        let run = |cmd: &str, n: usize| block("h2", n, cmd, "ok\n", 0);
        let tripped = [
            pipeline_issue("Verified the fix."),
            pipeline_issue(&format!("After:\n{}", run("examplepkg --check", 2))),
            pipeline_issue("Blocker: no reproducer environment."),
        ];
        for v in &tripped {
            assert_eq!(
                codes(v),
                [(FindingCode::FixedWithoutBeforeAfter, pointer.clone())]
            );
        }
        let held = [
            pipeline_issue(&format!(
                "Before:\n{}\nAfter:\n{}",
                run("examplepkg --check", 1),
                run("examplepkg --check", 2)
            )),
            pipeline_issue(&format!(
                "Blocker: the trigger needs a cluster.\n{}",
                run("examplepkg --cluster", 1)
            )),
        ];
        for v in &held {
            assert_eq!(codes(v), []);
        }
        let mut v = tripped[0].clone();
        v["update"]["category"] = json!("recommended");
        assert_eq!(codes(&v), [], "only a security update owes it");
        let mut v = tripped[0].clone();
        v["issues"]["bsc#1234567"]["new"] = json!(true);
        assert_eq!(codes(&v), [], "a bug the tester filed owes no fix run");
        let mut v = tripped[0].clone();
        v["issues"]["bsc#1234567"]["status"] = json!("NOT_FIXED");
        assert_eq!(codes(&v), []);
    }

    #[test]
    fn no_reproducer_while_the_l3_record_names_one_is_a_warning() {
        let mut v = clean();
        v["issues"]["bsc#1234567"]["reproducer"] = json!(false);
        assert_eq!(
            codes(&v),
            [(
                FindingCode::ReproducerUnclaimed,
                "/issues/bsc#1234567/reproducer".to_owned()
            )]
        );
        assert_eq!(
            messages(&v),
            ["false while the L3 record names a reproducer: steps to reproduce"]
        );
        v["issues"]["bsc#1234567"]["l3"]["reproducer"] = json!(" ");
        assert_eq!(codes(&v), []);
    }

    fn with_gap(line: &str) -> Value {
        let mut v = clean();
        v["testing"]["install"]["comment"] = json!(format!("host-x86-1: ok\n\n{line}"));
        v
    }

    const INSTALL: &str = "/testing/install/comment";

    #[test]
    fn a_gap_line_not_in_the_fixed_form_is_a_warning() {
        let v = with_gap("Not on host: SLES 15-SP6 aarch64 - no reference host");
        let got = codes(&v);
        assert!(
            got.contains(&(FindingCode::NotOnHostForm, INSTALL.to_owned())),
            "{got:?}"
        );
        assert!(
            got.iter().any(|(c, _)| *c == FindingCode::SlotOwed),
            "a malformed line states no gap: {got:?}"
        );
    }

    #[test]
    fn a_gap_on_a_slot_a_host_ran_is_a_warning() {
        let line = "Not on host: SLES 15-SP6 x86_64 — openQA only; cover: none";
        let mut v = clean();
        let text = v["testing"]["install"]["comment"]
            .as_str()
            .unwrap()
            .to_owned();
        v["testing"]["install"]["comment"] = json!(format!("{text}\n{line}"));
        assert_eq!(codes(&v), [(FindingCode::NotOnHostRan, INSTALL.to_owned())]);
    }

    #[test]
    fn an_install_job_is_no_cover() {
        let v =
            with_gap("Not on host: SLES 15-SP6 aarch64 — no reference host; cover: openQA 1234567");
        assert_eq!(
            codes(&v),
            [(FindingCode::InstallOnlyCover, INSTALL.to_owned())]
        );
        let v =
            with_gap("Not on host: SLES 15-SP6 aarch64 — no reference host; cover: openQA 1234568");
        assert_eq!(codes(&v), []);
    }

    #[test]
    fn an_openqa_claim_needs_a_job_id() {
        let v = with_regression_line("openQA passed on all architectures.");
        assert_eq!(
            codes(&v),
            [(FindingCode::OpenqaClaimWithoutJob, REGRESSION.to_owned())]
        );
        let v = with_regression_line("openQA passed: job 1234568.");
        assert_eq!(codes(&v), []);
    }

    #[test]
    fn a_script_run_from_a_scratch_directory_needs_its_source_shown() {
        let ran = block("h2", 1, "sh /tmp/repro.sh", "ok\n", 0);
        let v = with_regression_line(&ran);
        assert_eq!(
            codes(&v),
            [(FindingCode::UnshownScript, REGRESSION.to_owned())]
        );
        assert_eq!(
            messages(&v),
            [
                "runs /tmp/repro.sh, whose source the report does not show: quote a `cat` of it, \
              or list it under a line naming it"
            ]
        );
        let cat = block("h2", 2, "cat /tmp/repro.sh", "echo ok\n", 0);
        assert_eq!(codes(&with_regression_line(&format!("{ran}\n\n{cat}"))), []);
        let listing = "The reproducer, repro.sh:\n\n```sh\necho ok\n```";
        assert_eq!(
            codes(&with_regression_line(&format!("{listing}\n\n{ran}"))),
            []
        );
        let elsewhere = block("h2", 1, "sh ./repro.sh", "ok\n", 0);
        assert_eq!(codes(&with_regression_line(&elsewhere)), []);
    }

    #[test]
    fn a_literal_secret_is_a_warning_with_the_value_masked() {
        for (line, shown) in [
            ("db password: hunter2x", "db password: ***"),
            ("export API_KEY=abcd1234", "export API_KEY=***"),
            (
                "curl https://user:s3cretpw@host/x",
                "curl https://user:***@host/x",
            ),
            (
                "Authorization: Bearer abcdef123",
                "Authorization: Bearer ***",
            ),
        ] {
            let v = with_regression_line(line);
            assert_eq!(
                codes(&v),
                [(FindingCode::SecretInText, REGRESSION.to_owned())],
                "{line}"
            );
            let message = &messages(&v)[0];
            assert!(message.ends_with(&format!(": {shown}")), "{message}");
        }
        for line in [
            "password: <set>",
            "token: none",
            "https://user:***@host/x",
            "tokens: 5",
            "the password is rotated",
            "password: abc",
            "password: <your password>",
        ] {
            assert_eq!(codes(&with_regression_line(line)), [], "{line}");
        }
    }

    /// Mutation caught: ending the mask at the first space of a quoted value.
    #[test]
    fn a_quoted_secret_is_masked_to_its_closing_quote() {
        for (line, shown) in [
            (
                r#"password = "correct horse battery""#,
                r#"password = "***""#,
            ),
            ("token: 'a b c d' and more", "token: '***' and more"),
            (
                r#"$ mysql --user=root --password="correct horse battery" -e 'select 1'"#,
                r#"$ mysql --user=root --password="***" -e 'select 1'"#,
            ),
            (
                "$ mysql --password=hunter2x -e 'select 1'",
                "$ mysql --password=*** -e 'select 1'",
            ),
        ] {
            let messages = messages(&with_regression_line(line));
            assert!(messages[0].ends_with(&format!(": {shown}")), "{messages:?}");
        }
    }

    /// Mutation caught: masking in the secret rule only.
    #[test]
    fn no_finding_quotes_a_secret() {
        let mut v = with_regression_line(
            "Same as on x86_64, password: hunter2x\n\nopenQA passed, token=hunter2x\n\n```\n$ \
             curl --password=hunter2x\n```",
        );
        v["issues"]["bsc#1234567"]["reproducer"] = json!(false);
        v["issues"]["bsc#1234567"]["l3"]["reproducer"] = json!("mysql -p password=hunter2x");
        let doc: ReportDocument = v.to_string().parse().unwrap();
        let found = lint(&doc, &LintPolicy::default());
        let quoting: Vec<FindingCode> = found
            .iter()
            .filter(|f| f.message.contains("***"))
            .map(|f| f.code)
            .collect();
        for code in [
            FindingCode::BorrowedEvidence,
            FindingCode::OpenqaClaimWithoutJob,
            FindingCode::UnreferencedEvidence,
            FindingCode::ReproducerUnclaimed,
            FindingCode::SecretInText,
        ] {
            assert!(quoting.contains(&code), "{code}: {found:?}");
        }
        assert!(
            found.iter().all(|f| !f.message.contains("hunter2x")),
            "{found:?}"
        );
    }

    /// Mutation caught: reading the job id on the claim's line only.
    #[test]
    fn an_openqa_claim_may_name_its_job_in_its_paragraph() {
        let v = with_regression_line("openQA passed on all architectures:\njobs 1234568, 1234569.");
        assert_eq!(codes(&v), []);
        let v = with_regression_line("openQA passed on all architectures.\n\nJob 1234568 failed.");
        assert_eq!(
            codes(&v),
            [(FindingCode::OpenqaClaimWithoutJob, REGRESSION.to_owned())]
        );
    }

    #[test]
    fn every_secret_on_a_line_is_masked() {
        let v = with_regression_line("user=a1 password=hunter2x token=tok3n123");
        let message = &messages(&v)[0];
        assert!(
            message.ends_with(": user=a1 password=*** token=***"),
            "{message}"
        );
        let v = with_regression_line("Authorization: Bearer abcdef123 password: hunter2x");
        assert!(
            messages(&v)[0].ends_with(": Authorization: Bearer *** password: ***"),
            "{:?}",
            messages(&v)
        );
    }

    #[test]
    fn a_placeholder_bug_id_is_a_warning() {
        let v = with_regression_line("Filed bsc#TBD and boo#0 for it.");
        assert_eq!(
            codes(&v),
            [(FindingCode::PlaceholderBugId, REGRESSION.to_owned())]
        );
        assert_eq!(messages(&v), ["placeholder bug id(s): bsc#TBD, boo#0"]);
        for line in ["Filed bsc#1234567.", "Tracked as jsc#PED-1234.", "absc#TBD"] {
            assert_eq!(codes(&with_regression_line(line)), [], "{line}");
        }
        let mut v = clean();
        let issue = v["issues"]["bsc#1234567"].clone();
        v["issues"]["bsc#TBD"] = issue;
        assert_eq!(
            codes(&v),
            [(FindingCode::PlaceholderBugId, "/issues/bsc#TBD".to_owned())]
        );
    }
}
