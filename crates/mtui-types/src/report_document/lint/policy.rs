//! QE policy over issues, stated gaps, openQA claims, scripts and bug ids.

use super::blocks::{
    Piece, block_header, commands, file_blocks, file_header, is_command_line, pieces,
    quoted_blocks, typed_command,
};
use super::classify::{Simple, basename, parse_commands, sends_stdout};
use super::evidence::same_host;
use super::slots::{Slot, not_on_host, scenario_parts};
use super::{Field, LintPolicy, quote};
use crate::report_document::check::{Finding, FindingCode};
use crate::report_document::{IssueStatus, ReportDocument, escape_token};
use std::collections::{BTreeMap, BTreeSet};

/// `fixed-without-before-after`, `reproducer-unclaimed` and
/// `trigger-without-reproducer`, per issue.
pub(super) fn issue_rules(doc: &ReportDocument, out: &mut Vec<Finding>) {
    let security = doc
        .update
        .category
        .as_deref()
        .is_some_and(|c| c.eq_ignore_ascii_case("security"));
    for (key, issue) in &doc.issues {
        let base = format!("/issues/{}", escape_token(key.as_str()));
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
                    quote_flat(steps)
                ),
            ));
        } else if issue.reproducer.0 == Some(false)
            && let Some((what, text)) = [
                ("title", Some(issue.title.as_str())),
                (
                    "L3 summary",
                    issue.l3.as_ref().and_then(|l3| l3.summary.as_deref()),
                ),
            ]
            .into_iter()
            .find_map(|(what, text)| text.filter(|t| names_trigger(t)).map(|t| (what, t)))
        {
            out.push(Finding::new(
                FindingCode::TriggerWithoutReproducer,
                format!("{base}/reproducer"),
                format!(
                    "false while the bug's {what} names what triggers it: {}",
                    quote_flat(text)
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

/// [`quote`] on one line, so a multi-line field stays a one-line finding.
fn quote_flat(text: &str) -> String {
    quote(text).replace('\n', " ")
}

/// The words a bug title states its trigger with: `when`, `whenever`,
/// `upon` or `triggered by`, each a whole word. Only the document's own
/// title and L3 summary are read; the bug's description is not in it.
fn names_trigger(text: &str) -> bool {
    let words = words(text);
    words
        .iter()
        .any(|w| matches!(w.as_str(), "when" | "whenever" | "upon"))
        || words
            .windows(2)
            .any(|p| p[0] == "triggered" && p[1] == "by")
}

/// `text`'s words, lower-cased: runs of letters, digits, `_`, `-` and `#`.
fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !(c.is_alphanumeric() || "_-#".contains(c)))
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// The length of the softfail word at the start of `words`: 1 for
/// `softfail…` or `soft-fail…`, 2 for `soft` then `fail…`.
fn softfail_at(words: &[String]) -> Option<usize> {
    match words {
        [w, ..] if w.starts_with("softfail") || w.starts_with("soft-fail") => Some(1),
        [w, n, ..] if w == "soft" && n.starts_with("fail") => Some(2),
        _ => None,
    }
}

/// Whether `text` says something softfailed: a softfail word, in a clause
/// (up to a `,`, `;`, `.`, `!` or `?`), not denied by `no`, `0`, `zero`,
/// `not` or `without` within the three words before it, such as `no new
/// softfails`, nor by `0`, `zero` or `none` within the two after it, such
/// as `softfailed modules: 0`, nor by a `no` that is all of the clause after
/// it, as in `softfails: no`; neither window reaches past `and`, `but` or
/// `also`, so "did not pass and softfailed" claims one, and the one before
/// it not past a `(`, `:` or standalone `-` either, so "no failures:
/// softfailed" claims one too.
fn claims_softfail(text: &str) -> bool {
    let joins = |w: &String| matches!(w.as_str(), "and" | "but" | "also");
    let dash = |w: &String| w.bytes().all(|b| b == b'-');
    text.split([',', ';', '.', '!', '?']).any(|clause| {
        let words = words(&clause.replace(['(', ':'], " - "));
        (0..words.len()).any(|i| {
            softfail_at(&words[i..]).is_some_and(|len| {
                let before = &words[i.saturating_sub(3)..i];
                let before = before
                    .iter()
                    .rposition(|w| joins(w) || dash(w))
                    .map_or(before, |at| &before[at + 1..]);
                let rest: Vec<&String> = words[i + len..].iter().filter(|w| !dash(w)).collect();
                let after: Vec<&String> = rest
                    .iter()
                    .copied()
                    .take(2)
                    .take_while(|w| !joins(w))
                    .collect();
                !before
                    .iter()
                    .any(|p| matches!(p.as_str(), "no" | "0" | "zero" | "not" | "without"))
                    && !after
                        .iter()
                        .any(|p| matches!(p.as_str(), "0" | "zero" | "none"))
                    && !matches!(rest.as_slice(), [w] if w.as_str() == "no")
            })
        })
    })
}

/// Whether `word`, stripped of punctuation but not lower-cased, reads as an
/// openQA module name: only `[a-z0-9_/]`, no part (between `_` and `/`)
/// starting with a digit, holding `_`, such as `zypper_lr`, or a path whose
/// last part does, such as `console/zypper_ref`. A one-letter part, as in
/// `a/b_c`, or parts that are all plain words, as in `pass_fail`, make it
/// none.
fn module_like(word: &str) -> bool {
    // No openQA category list is at hand to check a path's head against.
    let last = word.rsplit('/').next().unwrap_or(word);
    let parts: Vec<&str> = word.split(['_', '/']).collect();
    last.contains('_')
        && word
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'/')
        && !parts
            .iter()
            .any(|p| p.as_bytes().first().is_some_and(u8::is_ascii_digit))
        && !(word.contains('/') && parts.iter().any(|p| p.chars().count() < 2))
        && !parts
            .iter()
            .all(|p| matches!(*p, "and" | "or" | "pass" | "passed" | "fail" | "failed"))
        && word.chars().any(char::is_alphabetic)
}

/// `w` as a module name would read inside markdown, brackets or quotes: the
/// text of a `[x](url)` link, trimmed at both ends of all but ASCII letters,
/// digits, `_`, `/` and `$` (a shell variable is no module), without a
/// trailing `'s`.
fn module_word(w: &str) -> &str {
    let w = w.split_once("](").map_or(w, |(text, _)| text);
    // A leading `-` stays, so an option name is never read as a module.
    fn trim(w: &str) -> &str {
        let keep = |c: char| c.is_ascii_alphanumeric() || "_/$".contains(c);
        w.trim_end_matches(|c| !keep(c))
            .trim_start_matches(|c| !keep(c) && c != '-')
    }
    let w = trim(w);
    w.strip_suffix("'s")
        .or_else(|| w.strip_suffix("\u{2019}s"))
        .map_or(w, trim)
}

/// Whether `text` names a test module: a module-like word anywhere, or a
/// word beside `module`/`modules` that holds `-` or a digit, or that is
/// followed by `:` (or follows `module:`).
fn names_module(text: &str) -> bool {
    let raw: Vec<&str> = text.split_whitespace().collect();
    fn trimmed(w: &str) -> &str {
        w.trim_matches(|c: char| ",.;:()[]'\"`".contains(c))
    }
    let bare = |w: &str| -> String { trimmed(w).to_lowercase() };
    if raw.iter().any(|w| module_like(module_word(w))) {
        return true;
    }
    raw.iter().enumerate().any(|(i, w)| {
        let neighbour = |n: &str, colon: bool| {
            let b = bare(n);
            !b.is_empty()
                && !b.starts_with("module")
                && (colon || b.contains('-') || b.chars().any(|c| c.is_ascii_digit()))
        };
        matches!(bare(w).as_str(), "module" | "modules")
            && (raw.get(i + 1).is_some_and(|n| {
                neighbour(
                    n,
                    n.trim_end_matches(['.', ',']).ends_with(':') || w.ends_with(':'),
                )
            }) || i
                .checked_sub(1)
                .is_some_and(|p| neighbour(raw[p], raw[p].ends_with(':'))))
    })
}

/// Whether `id` is a real numeric bug id: digits, not all zero.
fn real_numeric_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) && !id.bytes().all(|b| b == b'0')
}

/// Whether `words` give a reason: `because`, `reason`, `due to`, `caused
/// by`, `known issue`, or a `bsc#`, `boo#`, `bnc#`, `bug#` or `poo#` id that
/// is a non-zero number.
fn names_reason(words: &[String]) -> bool {
    let bug = |w: &String| {
        NUMERIC_TRACKERS
            .iter()
            .any(|t| w.strip_prefix(t).is_some_and(real_numeric_id))
    };
    words
        .iter()
        .any(|w| matches!(w.as_str(), "because" | "reason" | "reasons") || bug(w))
        || words.windows(2).any(|p| {
            matches!(
                (p[0].as_str(), p[1].as_str()),
                ("due", "to") | ("caused", "by") | ("known", "issue")
            )
        })
}

/// `softfail-unexplained`: a paragraph of an evidence field (its prose lines
/// up to a blank line or a block) that says something softfailed without
/// naming the module and the reason.
pub(super) fn softfail_rules(fields: &[Field], out: &mut Vec<Finding>) {
    for field in fields.iter().filter(|f| f.evidence) {
        let mut paragraph: Vec<&str> = Vec::new();
        let mut unexplained = None;
        let pieces = pieces(&field.text);
        for piece in pieces.iter().map(Some).chain([None]) {
            if let Some(Piece::Line(line)) = piece
                && !line.trim().is_empty()
            {
                paragraph.push(line);
                continue;
            }
            let text = paragraph.join("\n");
            let said = words(&text);
            if claims_softfail(&text) {
                let missing = match (names_module(&text), names_reason(&said)) {
                    (true, true) => None,
                    (false, true) => Some("module"),
                    (true, false) => Some("reason"),
                    (false, false) => Some("module or reason"),
                };
                if let Some(missing) = missing {
                    // A claim split over lines is in no one line of it.
                    let line = paragraph
                        .iter()
                        .find(|l| claims_softfail(l))
                        .map_or_else(|| paragraph.join(" "), |l| (*l).to_owned());
                    unexplained = Some((missing, line));
                    break;
                }
            }
            paragraph.clear();
        }
        if let Some((missing, line)) = unexplained {
            out.push(Finding::new(
                FindingCode::SoftfailUnexplained,
                field.pointer.clone(),
                format!(
                    "an openQA softfail that names no {missing}: {}",
                    quote(&line)
                ),
            ));
        }
    }
}

/// `not-on-host-form`, `not-on-host-ran`, `install-only-cover`,
/// `install-only-unlisted`, `cover-unnamed-install-job` and
/// `openqa-claim-without-job`.
pub(super) fn gap_rules(
    doc: &ReportDocument,
    fields: &[Field],
    tested: &BTreeSet<Slot>,
    out: &mut Vec<Finding>,
) {
    let install: Vec<(&str, i64)> = doc
        .testing
        .openqa
        .iter()
        .flat_map(|o| &o.install)
        .flat_map(|i| &i.jobs)
        .filter_map(|j| Some((j.scenario.as_str(), j.job?)))
        .collect();
    let install_jobs: BTreeSet<i64> = install.iter().map(|&(_, job)| job).collect();
    // A job no scenario places on a slot cannot be said to be on another one.
    let placed: BTreeSet<i64> = install
        .iter()
        .filter(|(scenario, _)| scenario_parts(scenario).is_some())
        .map(|&(_, job)| job)
        .collect();
    let unplaced: BTreeSet<i64> = install_jobs.difference(&placed).copied().collect();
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
                             cover: <none | openQA <job id> | install-only <job id>>`: {}",
                            quote(line)
                        ),
                    ));
                    continue;
                };
                let slot = Slot::new(&gap.version, &gap.arch);
                let ran = tested.contains(&slot);
                if ran {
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
                let slot_jobs: Vec<i64> = install
                    .iter()
                    .filter(|(scenario, _)| slot.has_scenario(scenario))
                    .map(|&(_, job)| job)
                    .collect();
                for job in gap
                    .install_only
                    .iter()
                    .filter(|j| !slot_jobs.contains(j) && !unplaced.contains(j))
                {
                    let what = if install_jobs.contains(job) {
                        format!(
                            "is an install job of testing.openqa, but not one on {} {}",
                            gap.version, gap.arch
                        )
                    } else {
                        "is not one of testing.openqa's install jobs".to_owned()
                    };
                    out.push(Finding::new(
                        FindingCode::InstallOnlyUnlisted,
                        field.pointer.clone(),
                        format!("openQA job {job} {what}: {}", quote(line)),
                    ));
                }
                let named = gap
                    .why
                    .split(|c: char| !c.is_ascii_digit())
                    .filter_map(|n| n.parse::<i64>().ok())
                    .any(|n| slot_jobs.contains(&n));
                if gap.cover.is_empty()
                    && gap.install_only.is_empty()
                    && !slot_jobs.is_empty()
                    && !named
                    && !ran
                {
                    let jobs: Vec<String> = slot_jobs.iter().map(i64::to_string).collect();
                    let s = if jobs.len() == 1 { "" } else { "s" };
                    out.push(Finding::new(
                        FindingCode::CoverUnnamedInstallJob,
                        field.pointer.clone(),
                        format!(
                            "openQA install job{s} {} ran on {} {}; name it as `cover: \
                             install-only <job id>` or in the reason: {}",
                            jobs.join(", "),
                            gap.version,
                            gap.arch,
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
pub(super) fn paragraph_has_job_id(pieces: &[Piece<'_>], at: usize) -> bool {
    let prose = |p: &&Piece<'_>| matches!(p, Piece::Line(l) if !l.trim().is_empty());
    let before = pieces[..at].iter().rev().take_while(prose);
    let after = pieces[at..].iter().take_while(prose);
    before
        .chain(after)
        .any(|p| matches!(p, Piece::Line(l) if has_job_id(l)))
}

/// Whether `line` names an openQA job: a `/tests/<n>` URL, a `t<n>` word,
/// or `job`, `jobs`, `job id` or `openQA` followed by `<n>` or `#<n>`. A
/// bare number, such as a date, a build or a tracker id, is none.
pub(super) fn has_job_id(line: &str) -> bool {
    let lower = line.to_lowercase();
    let digits = |w: &str| !w.is_empty() && w.bytes().all(|b| b.is_ascii_digit());
    if lower
        .match_indices("/tests/")
        .any(|(at, p)| lower[at + p.len()..].starts_with(|c: char| c.is_ascii_digit()))
    {
        return true;
    }
    let words: Vec<&str> = lower
        .split(|c: char| c.is_whitespace() || ",.;:()[]".contains(c))
        .filter(|w| !w.is_empty())
        .collect();
    words.iter().enumerate().any(|(i, w)| {
        let named = || {
            let rest = &words[i + 1..];
            let rest = rest.strip_prefix(&["id"]).unwrap_or(rest);
            rest.first()
                .is_some_and(|n| digits(n.strip_prefix('#').unwrap_or(n)))
        };
        w.strip_prefix('t').is_some_and(digits)
            || (matches!(*w, "job" | "jobs" | "openqa") && named())
    })
}

/// Compilers whose scratch-directory arguments are sources, each also with a
/// `-<n>` version suffix.
const COMPILERS: [&str; 8] = [
    "cc", "gcc", "g++", "c++", "clang", "clang++", "gfortran", "gccgo",
];

/// Whether `name` is one of [`COMPILERS`], such as `gcc-7`, and not a tool
/// named after one, such as `gcc-ar`.
fn is_compiler(name: &str) -> bool {
    let bare = match name.rsplit_once('-') {
        Some((stem, n)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => stem,
        _ => name,
    };
    COMPILERS.contains(&bare)
}

/// Compiler options whose value is the next word and no source. `-include`
/// is left out: the header it pulls in is source the maintainer needs.
const VALUED_OPTIONS: [&str; 27] = [
    "-I",
    "-isystem",
    "-iquote",
    "-idirafter",
    "-L",
    "-MF",
    "-MT",
    "-MQ",
    "-imacros",
    "-x",
    "-D",
    "-U",
    "-Xlinker",
    "-isysroot",
    "--sysroot",
    "-Xassembler",
    "-Xpreprocessor",
    "-T",
    "-B",
    "-iprefix",
    "-iwithprefix",
    "-iwithprefixbefore",
    "-imultilib",
    "-aux-info",
    "-MJ",
    // Usually given as `-Wl,-rpath,<dir>`; clang also takes it bare.
    "-rpath",
    "-Xclang",
];

fn in_scratch(path: &str) -> bool {
    ["/tmp/", "/var/tmp/"]
        .iter()
        .any(|dir| path.starts_with(dir))
}

/// Whether the shell expands `word` before it reaches the command.
fn expands(word: &str) -> bool {
    word.starts_with('~') || word.contains(['$', '`', '*', '?', '[', '{'])
}

/// `word` as an absolute path, `.` and `..` folded: a relative one read
/// against `cwd`, and none when `cwd` is unknown. A word the shell expands
/// is kept as typed when absolute and has no path when relative.
fn resolve(cwd: Option<&str>, word: &str) -> Option<String> {
    if expands(word) {
        return word.starts_with('/').then(|| word.to_owned());
    }
    let joined = if word.starts_with('/') {
        word.to_owned()
    } else {
        format!("{}/{word}", cwd?)
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in joined.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    Some(format!("/{}", parts.join("/")))
}

/// The simple commands of `line`, each with the directory a plain
/// `cd <dir>` before it in the line left it in; any other `cd` leaves it
/// unknown, and a `cd` inside `sh -c` ends with the script.
fn with_cwd(line: &str) -> Vec<(Simple, Option<String>)> {
    let mut cwd: Option<String> = None;
    let mut outer = Vec::new();
    let mut piped = false;
    let mut out = Vec::new();
    for command in parse_commands(line) {
        outer.extend(std::iter::repeat_n(cwd.clone(), command.opens));
        let in_pipeline = piped || command.piped;
        piped = command.piped;
        // A pipeline runs its `cd` in a subshell.
        if command.words[0] == "cd" && !in_pipeline {
            cwd = match &command.words[1..] {
                [dir] if !command.prefixed && !dir.starts_with('-') && !expands(dir) => {
                    resolve(cwd.as_deref(), dir)
                }
                _ => None,
            };
        }
        let at = cwd.clone();
        for _ in 0..command.closes {
            cwd = outer.pop().flatten();
        }
        out.push((command, at));
    }
    out
}

/// What a command runs from a scratch directory.
#[derive(Default)]
pub(super) struct ScratchRuns {
    /// The script it runs, or each source a compiler is given.
    pub(super) paths: Vec<String>,
    /// Whether `paths` are compiled.
    pub(super) compiled: bool,
    /// A compiler's `-o` or `--output` output, wherever it is.
    pub(super) output: Option<String>,
}

/// The files `words`, a simple command's words with its redirections split
/// off, runs from a scratch directory, each path read against `cwd`; a
/// command word is a path only when it holds a `/`.
pub(super) fn scratch_runs(words: &[String], cwd: Option<&str>) -> ScratchRuns {
    let Some(first) = words.first() else {
        return ScratchRuns::default();
    };
    let name = basename(first);
    if is_compiler(name) {
        let mut runs = ScratchRuns {
            compiled: true,
            ..ScratchRuns::default()
        };
        let mut args = words[1..].iter();
        while let Some(arg) = args.next() {
            let arg = arg.as_str();
            if arg == "-o" || arg == "--output" {
                runs.output = args.next().and_then(|o| resolve(cwd, o));
            } else if let Some(output) = arg
                .strip_prefix("--output=")
                .or_else(|| arg.strip_prefix("-o"))
            {
                runs.output = resolve(cwd, output);
            } else if VALUED_OPTIONS.contains(&arg) {
                args.next();
            } else if !arg.starts_with('-') {
                runs.paths
                    .extend(resolve(cwd, arg).filter(|p| in_scratch(p)));
            }
        }
        return runs;
    }
    let shell = matches!(name, "sh" | "bash");
    // The first operand, past options and the values of `valued`; none when
    // an option in `instead` runs inline code, a module or stdin. A short
    // option cluster such as `-ne` is read letter by letter, up to a letter
    // whose value is the rest of it or the next word.
    let operand = |instead: &[&str], valued: &[&str]| {
        let has = |list: &[&str], c: char| {
            list.iter()
                .any(|o| o.strip_prefix('-') == Some(c.encode_utf8(&mut [0; 4])))
        };
        let mut args = words[1..].iter();
        while let Some(arg) = args.next() {
            let a = arg.as_str();
            if a == "--" {
                return args.next();
            } else if instead.contains(&a) {
                return None;
            } else if let Some(flags) = a.strip_prefix('-').filter(|f| !f.starts_with('-')) {
                for (at, c) in flags.char_indices() {
                    if has(instead, c) {
                        return None;
                    }
                    if has(valued, c) {
                        if at + c.len_utf8() == flags.len() {
                            args.next();
                        }
                        break;
                    }
                }
            } else if shell && a.starts_with('+') {
                if valued.contains(&a) {
                    args.next();
                }
            } else if !a.starts_with('-') {
                return Some(arg);
            }
        }
        None
    };
    let script = match name {
        _ if shell => operand(&["-c", "-s", "-"], &["-o", "+o", "-O", "+O"]),
        // A name with no `/` is looked up in PATH.
        "source" | "." => operand(&[], &[]).filter(|w| w.contains('/')),
        "perl" => operand(&["-e", "-E"], &["-I", "-M", "-m"]),
        "ruby" => operand(&["-e"], &["-I", "-r", "-E", "-C"]),
        name if name.starts_with("python") => operand(&["-c", "-m", "-"], &["-W", "-X"]),
        _ => Some(first).filter(|w| w.contains('/')),
    };
    ScratchRuns {
        paths: script
            .and_then(|s| resolve(cwd, s))
            .filter(|s| in_scratch(s))
            .into_iter()
            .collect(),
        ..ScratchRuns::default()
    }
}

/// A file run from a scratch directory, where it was first quoted.
struct ScratchRun {
    pointer: String,
    path: String,
    compiled: bool,
    reproducer: bool,
}

/// `unshown-script`: a script run, or a source compiled, from a scratch
/// directory, whose source no `cat` of it, no listing under a line naming it
/// and no attached file of its name shows (a program a quoted compile built
/// owes nothing itself); `reproducer-unshown` when one run
/// of it, or of a program compiled from it, is in a reproducer, an issue
/// comment whose `reproducer` is true or that the tester filed. A relative
/// path is read against a plain `cd <dir>` earlier in its command line.
pub(super) fn script_rules(
    doc: &ReportDocument,
    fields: &[Field],
    policy: &LintPolicy,
    out: &mut Vec<Finding>,
) {
    let reproducers: BTreeSet<String> = doc
        .issues
        .iter()
        .filter(|(_, i)| i.reproducer.0 == Some(true) || i.new == Some(true))
        .map(|(key, _)| format!("/issues/{}/comment", escape_token(key.as_str())))
        .collect();
    let mut runs: Vec<ScratchRun> = Vec::new();
    let mut shown: BTreeSet<String> = BTreeSet::new();
    // A program built from a quoted compile owes its sources, not itself.
    let mut built: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for field in fields {
        let reproducer = reproducers.contains(&field.pointer);
        let mut lead = "";
        for piece in pieces(&field.text) {
            match piece {
                Piece::Line(line) => {
                    if !line.trim().is_empty() {
                        lead = line;
                    }
                }
                Piece::Block(body) => {
                    if let Some((_, path, _)) = body.first().and_then(|l| file_header(l)) {
                        shown.insert(basename(path).to_owned());
                        continue;
                    }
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
                    for (command, cwd) in lines.iter().flat_map(|l| with_cwd(l)) {
                        let words = &command.words;
                        if basename(&words[0]) == "cat" {
                            shown.extend(words[1..].iter().map(|w| basename(w).to_owned()));
                            // A heredoc's lines follow in the quoted block, so
                            // the file it writes is shown.
                            if command
                                .redirections
                                .iter()
                                .any(|(op, _)| op.starts_with("<<") && op != "<<<")
                            {
                                shown.extend(
                                    command
                                        .redirections
                                        .iter()
                                        .filter(|(op, _)| sends_stdout(op))
                                        .map(|(_, target)| basename(target).to_owned()),
                                );
                            }
                        }
                        let found = scratch_runs(words, cwd.as_deref());
                        let compiled = found.compiled;
                        if let Some(output) = found.output {
                            built
                                .entry(output)
                                .or_default()
                                .extend(found.paths.iter().cloned());
                        }
                        for path in found.paths {
                            match runs.iter_mut().find(|r| r.path == path) {
                                // One run is one finding, a reproducer's if any.
                                Some(seen) if reproducer && !seen.reproducer => {
                                    seen.pointer.clone_from(&field.pointer);
                                    seen.reproducer = true;
                                }
                                Some(_) => {}
                                None => runs.push(ScratchRun {
                                    pointer: field.pointer.clone(),
                                    path,
                                    compiled,
                                    reproducer,
                                }),
                            }
                        }
                    }
                }
            }
        }
    }
    shown.extend(renamed_copies(doc));
    // A reproducer that runs a built program owes its sources, and theirs.
    let mut queue: Vec<(String, String)> = runs
        .iter()
        .filter(|r| r.reproducer)
        .map(|r| (r.path.clone(), r.pointer.clone()))
        .collect();
    let mut visited: BTreeSet<String> = BTreeSet::new();
    while let Some((path, pointer)) = queue.pop() {
        for source in built.get(&path).into_iter().flatten() {
            if !visited.insert(source.clone()) {
                continue;
            }
            if let Some(run) = runs.iter_mut().find(|r| &r.path == source && !r.reproducer) {
                run.pointer.clone_from(&pointer);
                run.reproducer = true;
            }
            queue.push((source.clone(), pointer.clone()));
        }
    }
    for run in runs {
        let name = basename(&run.path);
        if built.contains_key(&run.path) || shown.contains(name) || policy.attached.contains(name) {
            continue;
        }
        let (code, what) = if run.reproducer {
            (FindingCode::ReproducerUnshown, "a reproducer whose")
        } else {
            (FindingCode::UnshownScript, "whose")
        };
        let verb = if run.compiled { "compiles" } else { "runs" };
        out.push(Finding::new(
            code,
            run.pointer,
            format!(
                "{verb} {}, {what} source the report does not show: quote a `cat` of it, list \
                 it under a line naming it, or attach it with report_artifact_put",
                run.path
            ),
        ));
    }
}

/// The names of the copies of an uploaded file: a quoted `sha256sum` on the
/// host a file block shows prints the block's hash for them.
fn renamed_copies(doc: &ReportDocument) -> Vec<String> {
    let files = file_blocks(doc);
    if files.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for b in quoted_blocks(doc) {
        if b.command().split_whitespace().next().map(basename) != Some("sha256sum") {
            continue;
        }
        for line in b.body.lines().skip(2) {
            let Some((hash, name)) = line.split_once(' ') else {
                continue;
            };
            let name = name.strip_prefix([' ', '*']).unwrap_or(name);
            if files
                .iter()
                .any(|f| f.sha256 == hash && same_host(&f.host, &b.host))
            {
                out.push(basename(name).to_owned());
            }
        }
    }
    out
}

/// Trackers whose ids are numbers.
pub(super) const NUMERIC_TRACKERS: [&str; 5] = ["bsc#", "boo#", "bnc#", "bug#", "poo#"];

/// The bug ids in `text` that hold no real number, such as `bsc#TBD`.
pub(super) fn placeholder_ids(text: &str) -> Vec<&str> {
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
            if !real_numeric_id(id) {
                out.push(&text[at..from + len]);
            }
        }
    }
    out
}

/// `placeholder-bug-id`, in an issue key or in the tester's text.
pub(super) fn placeholder_rules(doc: &ReportDocument, fields: &[Field], out: &mut Vec<Finding>) {
    for key in doc.issues.keys() {
        if !placeholder_ids(key.as_str()).is_empty() {
            out.push(Finding::new(
                FindingCode::PlaceholderBugId,
                format!("/issues/{}", escape_token(key.as_str())),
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
    use super::*;
    use crate::report_document::lint::testkit::*;

    /// Mutation caught: reading an uploaded file's `$` lines as commands run
    /// makes its repeated line a before and after pair.
    #[test]
    fn a_fixed_security_bug_needs_a_before_and_after_run_or_a_blocker() {
        let pointer = "/issues/bsc#1234567/comment".to_owned();
        let run = |cmd: &str, n: usize| block("h2", n, cmd, "ok\n", 0);
        let tripped = [
            pipeline_issue("Verified the fix."),
            pipeline_issue(&format!("After:\n{}", run("examplepkg --check", 2))),
            pipeline_issue("Blocker: no reproducer environment."),
            pipeline_issue(&file_block(
                "h2",
                "/tmp/check.sh",
                1,
                "$ examplepkg --check\n$ examplepkg --check\n",
            )),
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
        v["issues"]["bsc#1234567"]["l3"]["reproducer"] = json!("step one\nstep two");
        assert_eq!(
            messages(&v),
            ["false while the L3 record names a reproducer: step one step two"]
        );
        v["issues"]["bsc#1234567"]["l3"]["reproducer"] = json!(" ");
        assert_eq!(codes(&v), []);
    }

    /// The fixture's issue answered `reproducer: false` with no L3
    /// reproducer, under `title`.
    fn denied(title: &str) -> Value {
        let mut v = clean();
        let issue = &mut v["issues"]["bsc#1234567"];
        issue["reproducer"] = json!(false);
        issue["title"] = json!(title);
        issue["l3"].as_object_mut().unwrap().remove("reproducer");
        v
    }

    const REPRODUCER: &str = "/issues/bsc#1234567/reproducer";

    #[test]
    fn no_reproducer_while_the_title_names_a_trigger_is_a_warning() {
        for title in [
            "examplepkg crashes when the config file is empty",
            "Hang upon reload",
            "examplepkg fails whenever the cache is cold",
            "Leak triggered by a long header",
        ] {
            assert_eq!(
                codes(&denied(title)),
                [(FindingCode::TriggerWithoutReproducer, REPRODUCER.to_owned())],
                "{title}"
            );
        }
        assert_eq!(
            messages(&denied("examplepkg crashes when the config file is empty")),
            [
                "false while the bug's title names what triggers it: examplepkg crashes when the \
              config file is empty"
            ]
        );
        let mut v = denied("Example bug title");
        v["issues"]["bsc#1234567"]["l3"]["summary"] = json!("Crash\nwhen the disk is full");
        assert_eq!(
            messages(&v),
            [
                "false while the bug's L3 summary names what triggers it: Crash when the disk is \
              full"
            ],
            "a finding stays one line"
        );
    }

    /// Mutations caught: matching inside a word, judging an answered or
    /// unanswered `reproducer`, and reporting a bug the L3 rule reports.
    #[test]
    fn a_trigger_is_a_whole_word_on_a_denied_reproducer_only() {
        for title in [
            "Example bug title",
            "Fix ifconfig output",
            "Update the whence handling",
            "Aftermath of the rename",
            "use after free in examplepkg",
            "Regression after update",
            "examplepkg: segfault if HOME is unset",
        ] {
            assert_eq!(codes(&denied(title)), [], "{title}");
        }
        let mut v = denied("examplepkg crashes when the config file is empty");
        v["issues"]["bsc#1234567"]["reproducer"] = json!(true);
        assert_eq!(codes(&v), []);
        v["issues"]["bsc#1234567"]["reproducer"] = json!(null);
        assert!(
            !codes(&v)
                .iter()
                .any(|(c, _)| *c == FindingCode::TriggerWithoutReproducer)
        );
        let mut v = denied("examplepkg crashes when the config file is empty");
        v["issues"]["bsc#1234567"]["l3"]["reproducer"] = json!("steps");
        assert_eq!(
            codes(&v),
            [(FindingCode::ReproducerUnclaimed, REPRODUCER.to_owned())]
        );
    }

    #[test]
    fn a_softfail_needs_its_module_and_reason() {
        for (line, missing) in [
            ("openQA job 1234568 softfailed.", "module or reason"),
            (
                "openQA job 1234568 softfailed in module zypper_lr.",
                "reason",
            ),
            ("openQA job 1234568 soft-failed: bsc#1234567.", "module"),
            (
                "openQA job 1234568 softfailed in module zypper_lr: bsc#TBD.",
                "reason",
            ),
            (
                "openQA job 1234568 softfailed, the module failed. bsc#1234567.",
                "module",
            ),
            (
                "openQA job 1234568 softfailed in a module because of bsc#1.",
                "module",
            ),
            (
                "openQA softfailed on x86_64: https://openqa.suse.de/tests/1234568 bsc#1234567",
                "module",
            ),
            (
                "openQA job 1234568 softfailed, see openqa.suse.de/tests/1234568 because \
                 bsc#1234567.",
                "module",
            ),
            (
                "openQA job 1234568 softfailed and/or warned because of bsc#1234567.",
                "module",
            ),
            (
                "openQA job 1234568 did not pass, softfailed in zypper_lr.",
                "reason",
            ),
            ("openQA job 1234568 soft failed in zypper_lr.", "reason"),
            (
                "openQA job 1234568 did not pass and softfailed in zypper_lr.",
                "reason",
            ),
            (
                "openQA job 1234568 did not pass but softfailed in zypper_lr.",
                "reason",
            ),
            (
                "openQA job 1234568 had no failures and softfailed in zypper_lr.",
                "reason",
            ),
            (
                "openQA job 1234568 (0 failed) and softfailed in zypper_lr.",
                "reason",
            ),
            (
                "openQA job 1234568 had no failures also softfailed in zypper_lr.",
                "reason",
            ),
            (
                "openQA job 1234568 softfailed and 0 others in zypper_lr.",
                "reason",
            ),
            (
                "openQA job 1234568 softfailed in pass/fail because of bsc#1234567.",
                "module",
            ),
            (
                "openQA job 1234568 softfailed on I/O because of bsc#1234567.",
                "module",
            ),
            (
                "openQA job 1234568 softfailed, see tests/1234568 because of bsc#1234567.",
                "module",
            ),
            (
                "openQA job 1234568 softfailed on SLE_15 because of bsc#1234567.",
                "module",
            ),
            ("openQA job 1234568 soft-failed in zypper_lr.", "reason"),
            (
                "openQA job 1234568 had no failures (softfailed in zypper_lr).",
                "reason",
            ),
            (
                "openQA job 1234568: 0 failed - softfailed in zypper_lr.",
                "reason",
            ),
            (
                "openQA job 1234568 softfailed with no explanation.",
                "module or reason",
            ),
            (
                "openQA job 1234568 softfailed: no explanation.",
                "module or reason",
            ),
            (
                "openQA job 1234568 had no hard failures: softfailed in zypper_lr.",
                "reason",
            ),
        ] {
            let got = codes(&with_regression_line(line));
            assert!(
                got.contains(&(FindingCode::SoftfailUnexplained, REGRESSION.to_owned())),
                "{line}: {got:?}"
            );
            assert!(
                messages(&with_regression_line(line)).contains(&format!(
                    "an openQA softfail that names no {missing}: {line}"
                )),
                "{line}"
            );
        }
    }

    /// Mutations caught: lower-casing before the check, accepting a
    /// character outside `[a-z0-9_/]` or a part that starts with a digit,
    /// taking a slash path for a module when its last part is no
    /// underscored name, dropping the one-letter or plain-words rule, and
    /// not trimming markdown, brackets, quotes or a possessive off a module.
    #[test]
    fn a_platform_name_or_word_pair_is_no_module() {
        for word in [
            "SLE_15-SP6",
            "SLE_15SP6",
            "SLE_Micro",
            "openSUSE_Leap",
            "sle_15sp6",
            "yes/no",
            "TCP/IP",
            "read/write",
            "client/server",
            "on/off",
            "var/log/messages",
            "$zypper_lr",
            "zypper_lr/console",
            "a/b_c",
            "pass_fail",
            "--some_option",
        ] {
            let line = format!("openQA job 1234568 softfailed on {word} because of bsc#1234567.");
            assert!(
                messages(&with_regression_line(&line))
                    .contains(&format!("an openQA softfail that names no module: {line}")),
                "{word}"
            );
        }
        for word in [
            "zypper_lr",
            "console/zypper_ref",
            "(zypper_lr)",
            "**zypper_lr**",
            "*zypper_lr*",
            "<zypper_lr>",
            "{zypper_lr}",
            "zypper_lr|",
            "\u{201c}zypper_lr\u{201d}",
            "zypper_lr\u{2019}s",
            "zypper_lr's",
            "zypper_lr\u{2026}",
            "[zypper_lr](https://openqa.suse.de/tests/1234568#step/zypper_lr/1)",
        ] {
            let line = format!("openQA job 1234568 softfailed in {word} because of bsc#1234567.");
            assert_eq!(codes(&with_regression_line(&line)), [], "{word}");
        }
    }

    /// Mutation caught: quoting only a line that claims the softfail alone.
    #[test]
    fn a_softfail_split_over_lines_is_quoted_whole() {
        assert_eq!(
            messages(&with_regression_line("openQA job 1234568 soft\nfailed.")),
            ["an openQA softfail that names no module or reason: openQA job 1234568 soft failed."]
        );
    }

    /// Mutations caught: reading the claim's line only, matching inside a
    /// word, reading a denied softfail (before or after the word), and
    /// judging non-evidence fields.
    #[test]
    fn an_explained_or_denied_softfail_is_no_warning() {
        for line in [
            "openQA job 1234568 softfailed in module zypper_lr: bsc#1234567.",
            "openQA job 1234568 softfailed\nin the zypper_lr module, due to a known kernel warning.",
            "Module zypper_lr: bsc#1234567.\nopenQA job 1234568 softfailed there.",
            "openQA job 1234568 passed, no softfails.",
            "openQA job 1234568 softfailed in zypper_lr: bsc#1234567.",
            "openQA job 1234568 softfailed in console/zypper_ref, due to bsc#1234567.",
            "openQA job 1234568 softfailed in module boot: bsc#1234567.",
            "openQA job 1234568 passed, no openQA softfails.",
            "openQA job 1234568 passed, no new softfails.",
            "openQA job 1234568 passed without any softfail.",
            "openQA job 1234568 passed with 0 softfailed modules.",
            "The nosoftfail flag was set.",
            "openQA job 1234568 passed, softfailed modules: 0.",
            "openQA job 1234568 passed, soft failures: none.",
            "openQA job 1234568 passed, softfails: no.",
            "openQA job 1234568 soft failed in zypper_lr: bsc#1234567.",
        ] {
            assert_eq!(codes(&with_regression_line(line)), [], "{line}");
        }
        let v = with_regression_line(
            "openQA job 1234568 softfailed.\n\nModule zypper_lr: bsc#1234567.",
        );
        assert_eq!(
            codes(&v),
            [(FindingCode::SoftfailUnexplained, REGRESSION.to_owned())],
            "another paragraph explains nothing"
        );
        let mut v = clean();
        v["review"]["build_log"]["comment"] = json!("openQA job 1234568 softfailed.");
        assert_eq!(codes(&v), []);
    }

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

    /// `with_gap(line)` whose `testing.openqa.install` also lists job `id`
    /// on `scenario`.
    fn with_install_job(line: &str, scenario: &str, id: i64) -> Value {
        let mut v = with_gap(line);
        v["testing"]["openqa"]["install"]["jobs"]
            .as_array_mut()
            .unwrap()
            .push(json!({"scenario": scenario, "result": "passed", "job": id}));
        v
    }

    const AARCH64_JOB: &str = "sles_15-SP6_aarch64";

    /// Mutations caught: still raising `install-only-cover` on a tagged
    /// cover, or not parsing the tag.
    #[test]
    fn a_tagged_install_job_is_named_without_a_warning() {
        let line =
            "Not on host: SLES 15-SP6 aarch64 — no reference host; cover: install-only 1234569";
        assert_eq!(codes(&with_install_job(line, AARCH64_JOB, 1234569)), []);
        let untagged =
            "Not on host: SLES 15-SP6 aarch64 — no reference host; cover: openQA 1234569";
        assert_eq!(
            codes(&with_install_job(untagged, AARCH64_JOB, 1234569)),
            [(FindingCode::InstallOnlyCover, INSTALL.to_owned())],
            "an install job claimed as test cover still warns"
        );
    }

    /// Mutations caught: dropping the check, or taking any install job of
    /// the report for the slot's.
    #[test]
    fn a_tagged_job_must_be_an_install_job_of_its_slot() {
        let unknown =
            "Not on host: SLES 15-SP6 aarch64 — no reference host; cover: install-only 7654321";
        let v = with_install_job(unknown, AARCH64_JOB, 1234569);
        assert_eq!(
            codes(&v),
            [(FindingCode::InstallOnlyUnlisted, INSTALL.to_owned())]
        );
        assert_eq!(
            messages(&v),
            [format!(
                "openQA job 7654321 is not one of testing.openqa's install jobs: {}",
                quote(unknown)
            )]
        );
        let other_slot =
            "Not on host: SLES 15-SP6 aarch64 — no reference host; cover: install-only 1234567";
        let v = with_install_job(other_slot, AARCH64_JOB, 1234569);
        assert_eq!(
            codes(&v),
            [(FindingCode::InstallOnlyUnlisted, INSTALL.to_owned())],
            "the fixture's x86_64 install job is not the aarch64 slot's"
        );
        assert_eq!(
            messages(&v),
            [format!(
                "openQA job 1234567 is an install job of testing.openqa, but not one on 15-SP6 \
                 aarch64: {}",
                quote(other_slot)
            )]
        );
    }

    /// Mutations caught: raising the slot mismatch on a job whose scenario
    /// places it on no slot, or on one whose version has no digits, or
    /// silencing it when another of the job's scenarios places it.
    #[test]
    fn a_tagged_job_on_an_unparseable_scenario_is_not_misplaced() {
        let line =
            "Not on host: SLES 15-SP6 aarch64 — no reference host; cover: install-only 1234569";
        for scenario in ["sles-15-SP6-aarch64", "sles_unknown_aarch64"] {
            assert_eq!(
                codes(&with_install_job(line, scenario, 1234569)),
                [],
                "{scenario}"
            );
        }
        let placed =
            "Not on host: SLES 15-SP6 aarch64 — no reference host; cover: install-only 1234567";
        assert_eq!(
            messages(&with_install_job(placed, "sles-15-SP6-aarch64", 1234567)),
            [format!(
                "openQA job 1234567 is an install job of testing.openqa, but not one on 15-SP6 \
                 aarch64: {}",
                quote(placed)
            )],
            "the fixture's x86_64 scenario still places the job"
        );
    }

    /// Mutations caught: the plural's condition, or its job list's separator.
    #[test]
    fn cover_none_names_every_install_job_of_its_slot() {
        let none = "Not on host: SLES 15-SP6 aarch64 — no reference host; cover: none";
        let mut v = with_install_job(
            none,
            "SLES_15-SP6_aarch64_Server-DVD-Incidents-Install",
            1234569,
        );
        v["testing"]["openqa"]["install"]["jobs"]
            .as_array_mut()
            .unwrap()
            .push(json!({
                "scenario": "SLES_15-SP6_aarch64_Server-DVD-HA-Incidents-Install",
                "result": "passed",
                "job": 1234570,
            }));
        assert_eq!(
            messages(&v),
            [format!(
                "openQA install jobs 1234569, 1234570 ran on 15-SP6 aarch64; name it as `cover: \
                 install-only <job id>` or in the reason: {}",
                quote(none)
            )]
        );
    }

    /// Mutations caught: dropping the rule, or ignoring the reason.
    #[test]
    fn cover_none_must_name_the_slots_install_job() {
        let none = "Not on host: SLES 15-SP6 aarch64 — no reference host; cover: none";
        let v = with_install_job(none, AARCH64_JOB, 1234569);
        assert_eq!(
            codes(&v),
            [(FindingCode::CoverUnnamedInstallJob, INSTALL.to_owned())]
        );
        assert_eq!(
            messages(&v),
            [format!(
                "openQA install job 1234569 ran on 15-SP6 aarch64; name it as `cover: \
                 install-only <job id>` or in the reason: {}",
                quote(none)
            )]
        );
        let flavored = "SLES_15-SP6_aarch64_Server-DVD-Incidents-Install";
        assert_eq!(
            codes(&with_install_job(none, flavored, 1234569)),
            [(FindingCode::CoverUnnamedInstallJob, INSTALL.to_owned())],
            "the scenario's flavor follows its architecture"
        );
        let named = "Not on host: SLES 15-SP6 aarch64 — no reference host, install job \
                     https://openqa.suse.de/tests/1234569 passed; cover: none";
        assert_eq!(codes(&with_install_job(named, AARCH64_JOB, 1234569)), []);
        let another = "Not on host: SLES 15-SP6 aarch64 — no reference host, see job 1234567; \
                       cover: none";
        assert_eq!(
            codes(&with_install_job(another, AARCH64_JOB, 1234569)),
            [(FindingCode::CoverUnnamedInstallJob, INSTALL.to_owned())],
            "another slot's install job does not name this one's"
        );
    }

    /// Mutation caught: matching an install job on its version or its
    /// architecture alone, or on an architecture's prefix.
    #[test]
    fn cover_none_is_silent_without_an_install_job_on_its_slot() {
        let none = "Not on host: SLES 15-SP6 aarch64 — no reference host; cover: none";
        assert_eq!(codes(&with_gap(none)), [], "only an x86_64 install job");
        for scenario in [
            "sles_15-SP5_aarch64",
            "sles_15-SP6_ppc64le",
            "sles_15-SP6_aarch6",
            "sles_15-SP6_aarch64x",
        ] {
            assert_eq!(
                codes(&with_install_job(none, scenario, 1234569)),
                [],
                "{scenario}"
            );
        }
    }

    #[test]
    fn an_openqa_claim_needs_a_job_id() {
        let v = with_regression_line("openQA passed on all architectures.");
        assert_eq!(
            codes(&v),
            [(FindingCode::OpenqaClaimWithoutJob, REGRESSION.to_owned())]
        );
        for line in [
            "openQA passed: job 1234568.",
            "openQA passed: https://openqa.suse.de/tests/1234568",
            "openQA passed (t1234568).",
            "openQA job id 1234568 passed.",
            "openQA job #1234568 passed.",
            "openQA 1234568 passed.",
        ] {
            assert_eq!(codes(&with_regression_line(line)), [], "{line}");
        }
    }

    /// Mutation caught: taking any long digit run for a job id.
    #[test]
    fn a_tracker_id_date_or_build_is_no_job_id() {
        for line in [
            "openQA passed, see bsc#1234567.",
            "openQA passed for boo#1234567 and bnc#1234567.",
            "openQA passed (jsc#PED-12345, CVE-2026-12345).",
            "openQA passed on 20261204.",
            "openQA passed on build 20261204.1.",
        ] {
            assert_eq!(
                codes(&with_regression_line(line)),
                [(FindingCode::OpenqaClaimWithoutJob, REGRESSION.to_owned())],
                "{line}"
            );
        }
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
                 list it under a line naming it, or attach it with report_artifact_put"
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

    /// Mutations caught: not reading a file block as showing its path, or
    /// reading a script its content runs as one that must be shown.
    #[test]
    fn a_file_block_shows_the_uploaded_script() {
        let ran = block("h2", 1, "sh /tmp/repro.sh", "ok\n", 0);
        let shown = file_block("h2", "/tmp/repro.sh", 1, "echo ok\n$ sh /tmp/inner.sh\n");
        assert_eq!(
            codes(&with_regression_line(&format!("{shown}\n\n{ran}"))),
            []
        );
        let other = file_block("h2", "/tmp/other.sh", 1, "echo ok\n");
        assert_eq!(
            codes(&with_regression_line(&format!("{other}\n\n{ran}"))),
            [(FindingCode::UnshownScript, REGRESSION.to_owned())]
        );
    }

    /// Mutations caught: accepting a copy whose `sha256sum` prints another
    /// hash, or one printed on another host.
    #[test]
    fn a_file_block_shows_a_renamed_copy_with_the_same_hash() {
        let content = "echo ok\n";
        let sha = crate::digest::sha256_hex(content.as_bytes());
        let shown = file_block("h2", "/tmp/repro.sh", 1, content);
        let ran = block("h2", 3, "sh /tmp/copy.sh", "ok\n", 0);
        let summed = |host: &str, hash: &str| {
            block(
                host,
                2,
                "sha256sum /tmp/copy.sh",
                &format!("{hash}  /tmp/copy.sh\n"),
                0,
            )
        };
        let text = |sum: String| with_regression_line(&format!("{shown}\n\n{sum}\n\n{ran}"));
        assert_eq!(codes(&text(summed("h2", &sha))), []);
        let unshown = [(FindingCode::UnshownScript, REGRESSION.to_owned())];
        assert_eq!(codes(&text(summed("h2", &"0".repeat(64)))), unshown);
        assert_eq!(codes(&text(summed("h3", &sha))), unshown);
    }

    /// Mutations caught: not reading a heredoc's target as shown, reading
    /// any file `cat` writes, or its stderr, as shown, and missing `>|`.
    #[test]
    fn a_script_a_quoted_heredoc_writes_is_shown() {
        let ran = block("h2", 2, "sh /tmp/repro.sh", "ok\n", 0);
        for cmd in [
            "cat > /tmp/repro.sh <<'EOF'\necho ok\nEOF",
            "cat <<EOF >/tmp/repro.sh\necho ok\nEOF",
            "cat >| /tmp/repro.sh <<'EOF'\necho ok\nEOF",
            "cat >/tmp/repro.sh<<'EOF'\necho ok\nEOF",
            "cat <<EOF>/tmp/repro.sh\necho ok\nEOF",
        ] {
            let wrote = block("h2", 1, cmd, "", 0);
            assert_eq!(
                codes(&with_regression_line(&format!("{wrote}\n\n{ran}"))),
                [],
                "{cmd}"
            );
        }
        for cmd in [
            "cat /root/r.sh > /tmp/repro.sh",
            "cat 2>/tmp/repro.sh <<'EOF'\necho ok\nEOF",
        ] {
            let copied = block("h2", 1, cmd, "", 0);
            assert_eq!(
                codes(&with_regression_line(&format!("{copied}\n\n{ran}"))),
                [(FindingCode::UnshownScript, REGRESSION.to_owned())],
                "{cmd}"
            );
        }
    }

    /// Mutations caught: dropping a compiler, its version suffix, or the
    /// `-o` skip in either spelling.
    #[test]
    fn a_source_compiled_from_a_scratch_directory_needs_its_source_shown() {
        for cmd in [
            "cc /tmp/probe.c",
            "gcc /tmp/probe.c",
            "gcc-7 /tmp/probe.c -o /tmp/probe",
            "g++-13 -O2 -o /tmp/probe /tmp/probe.c",
            "c++ /var/tmp/probe.c",
            "clang -o/tmp/probe /tmp/probe.c",
            "clang++ /tmp/probe.c",
            "gfortran /tmp/probe.c",
            "gccgo /tmp/probe.c",
            "/usr/bin/gcc-13 /tmp/probe.c",
        ] {
            let v = with_regression_line(&block("h2", 1, cmd, "", 0));
            assert_eq!(
                codes(&v),
                [(FindingCode::UnshownScript, REGRESSION.to_owned())],
                "{cmd}"
            );
            let dir = if cmd.contains("/var/tmp/") {
                "/var/tmp"
            } else {
                "/tmp"
            };
            assert_eq!(
                messages(&v),
                [format!(
                    "compiles {dir}/probe.c, whose source the report does not show: quote a \
                     `cat` of it, list it under a line naming it, or attach it with \
                     report_artifact_put"
                )],
                "{cmd}: the output is no source"
            );
        }
        let ran = block("h2", 1, "gcc-7 /tmp/probe.c -o /tmp/probe", "", 0);
        let cat = block("h2", 2, "cat /tmp/probe.c", "int main(void){}\n", 0);
        assert_eq!(codes(&with_regression_line(&format!("{ran}\n\n{cat}"))), []);
    }

    /// A program a quoted compile built owes its sources, not itself.
    /// Mutation caught: dropping the built set, or reading only one `-o`
    /// spelling into it.
    #[test]
    fn a_program_built_from_a_quoted_compile_owes_only_its_source() {
        let cat = block("h2", 1, "cat /tmp/probe.c", "int main(void){}\n", 0);
        let exec = block("h2", 2, "/tmp/probe", "ok\n", 0);
        for compile in [
            "gcc /tmp/probe.c -o /tmp/probe",
            "gcc -o/tmp/probe /tmp/probe.c",
        ] {
            let built = block("h2", 3, compile, "", 0);
            let v = with_regression_line(&format!("{cat}\n\n{exec}\n\n{built}"));
            assert_eq!(codes(&v), [], "{compile}");
        }
        assert_eq!(
            messages(&with_regression_line(&format!("{cat}\n\n{exec}"))),
            [
                "runs /tmp/probe, whose source the report does not show: quote a `cat` of it, \
                 list it under a line naming it, or attach it with report_artifact_put"
            ],
            "with no compile quoted, the program is a script"
        );
    }

    /// Mutation caught: taking any name that starts like a compiler, such as
    /// binutils' `gcc-ar`, or any suffix for a version.
    #[test]
    fn a_compiler_tool_or_a_non_numeric_suffix_compiles_nothing() {
        for cmd in [
            "gcc-ar rcs /tmp/libx.a /tmp/x.o",
            "gcc-nm /tmp/x.o",
            "gcc-ranlib /tmp/libx.a",
            "gcc-x /tmp/probe.c",
            "gcc- /tmp/probe.c",
            "gcc /home/probe.c -o /tmp/probe",
        ] {
            let v = with_regression_line(&block("h2", 1, cmd, "", 0));
            assert_eq!(codes(&v), [], "{cmd}");
        }
    }

    fn compiles_only(source: &str) -> Vec<String> {
        vec![format!(
            "compiles {source}, whose source the report does not show: quote a `cat` of it, \
             list it under a line naming it, or attach it with report_artifact_put"
        )]
    }

    /// The value of an option that takes one is no source, whether it is
    /// given apart or joined. Mutation caught: dropping any one option.
    #[test]
    fn an_option_value_is_no_compiled_source() {
        for opt in [
            "-I",
            "-isystem",
            "-iquote",
            "-idirafter",
            "-L",
            "-MF",
            "-MT",
            "-MQ",
            "-imacros",
            "-x",
            "-D",
            "-U",
            "-Xlinker",
            "-isysroot",
            "--sysroot",
            "-Xassembler",
            "-Xpreprocessor",
            "-T",
            "-B",
            "-iprefix",
            "-iwithprefix",
            "-iwithprefixbefore",
            "-imultilib",
            "-aux-info",
            "-MJ",
            "-rpath",
            "-Xclang",
        ] {
            let cmd = format!("gcc {opt} /tmp/value /tmp/probe.c -o /tmp/probe");
            let v = with_regression_line(&block("h2", 1, &cmd, "", 0));
            assert_eq!(messages(&v), compiles_only("/tmp/probe.c"), "{cmd}");
        }
        for joined in [
            "-I/tmp/inc",
            "-L/tmp/lib",
            "-Wl,-rpath,/tmp/lib",
            "-DDIR=/tmp/x",
            "--sysroot=/tmp/sr",
        ] {
            let cmd = format!("gcc {joined} /tmp/probe.c");
            let v = with_regression_line(&block("h2", 1, &cmd, "", 0));
            assert_eq!(messages(&v), compiles_only("/tmp/probe.c"), "{cmd}");
        }
    }

    /// `sudo`, `env` and its assignments before a compiler are skipped.
    /// Mutation caught: reading the compiler only as the first word typed.
    #[test]
    fn a_compiler_after_sudo_or_env_is_recognised() {
        for cmd in [
            "sudo gcc /tmp/probe.c",
            "env gcc /tmp/probe.c",
            "env CFLAGS=-O2 gcc /tmp/probe.c",
        ] {
            let v = with_regression_line(&block("h2", 1, cmd, "", 0));
            assert_eq!(messages(&v), compiles_only("/tmp/probe.c"), "{cmd}");
        }
    }

    /// A header `-include` pulls in is part of the source the maintainer
    /// needs. Mutation caught: skipping its value as an option's.
    #[test]
    fn an_included_header_is_owed() {
        let cmd = "gcc -include /tmp/defs.h /tmp/probe.c";
        let cat = block("h2", 2, "cat /tmp/probe.c", "x\n", 0);
        let v = with_regression_line(&format!("{}\n\n{cat}", block("h2", 1, cmd, "", 0)));
        assert_eq!(messages(&v), compiles_only("/tmp/defs.h"));
    }

    /// `--output` is the output in both spellings: no source, and a built
    /// program. Mutation caught: reading either spelling as anything else.
    #[test]
    fn a_long_output_option_names_the_built_program() {
        let cat = block("h2", 1, "cat /tmp/probe.c", "x\n", 0);
        let exec = block("h2", 2, "/tmp/probe", "ok\n", 0);
        for compile in [
            "gcc /tmp/probe.c --output /tmp/probe",
            "gcc --output=/tmp/probe /tmp/probe.c",
        ] {
            let built = block("h2", 3, compile, "", 0);
            let v = with_regression_line(&format!("{cat}\n\n{exec}\n\n{built}"));
            assert_eq!(codes(&v), [], "{compile}");
        }
    }

    /// Mutation caught: stopping at the first source.
    #[test]
    fn each_compiled_source_is_owed() {
        let ran = block("h2", 1, "gcc /tmp/a.c /tmp/b.c -o /tmp/ab", "", 0);
        let cat = block("h2", 2, "cat /tmp/a.c", "x\n", 0);
        let v = with_regression_line(&format!("{ran}\n\n{cat}"));
        assert_eq!(
            messages(&v),
            [
                "compiles /tmp/b.c, whose source the report does not show: quote a `cat` of it, \
                 list it under a line naming it, or attach it with report_artifact_put"
            ]
        );
    }

    /// The fixture's issue with `reproducer` and `new` set, its comment
    /// `comment` and no L3 record, on an update that owes no run before and
    /// after.
    fn with_issue(reproducer: &Value, new: bool, comment: &str) -> Value {
        let mut v = pipeline_issue(comment);
        let issue = &mut v["issues"]["bsc#1234567"];
        issue["reproducer"] = reproducer.clone();
        issue.as_object_mut().unwrap().remove("l3");
        if new {
            issue["new"] = json!(true);
        }
        v["update"]["category"] = json!("recommended");
        v
    }

    const ISSUE: &str = "/issues/bsc#1234567/comment";

    /// Mutations caught: keeping the warning for a reproducer, reading
    /// `reproducer` but not `new` (or the reverse), and judging every issue.
    #[test]
    fn an_unshown_reproducer_is_an_error() {
        let ran = block("h2", 1, "gcc-7 /tmp/chain.c -o /tmp/chain", "", 0);
        for (reproducer, new) in [
            (json!(true), false),
            (json!(false), true),
            (json!(null), true),
        ] {
            let v = with_issue(&reproducer, new, &ran);
            assert_eq!(
                codes(&v),
                [(FindingCode::ReproducerUnshown, ISSUE.to_owned())],
                "reproducer {reproducer}, new {new}"
            );
            assert_eq!(
                messages(&v),
                [
                    "compiles /tmp/chain.c, a reproducer whose source the report does not show: \
                     quote a `cat` of it, list it under a line naming it, or attach it with \
                     report_artifact_put"
                ]
            );
        }
        for reproducer in [json!(false), json!(null)] {
            let v = with_issue(&reproducer, false, &ran);
            assert_eq!(
                codes(&v),
                [(FindingCode::UnshownScript, ISSUE.to_owned())],
                "reproducer {reproducer} of a pipeline issue"
            );
        }
    }

    /// One run is one finding: quoted in another field too, before or after
    /// the reproducer, it is the reproducer's error, never a warning beside
    /// it. Mutation caught: keeping the first field's warning.
    #[test]
    fn a_run_in_a_reproducer_and_elsewhere_is_one_error() {
        let ran = block("h2", 1, "sh /tmp/repro.sh", "ok\n", 0);
        let mut v = with_issue(&json!(true), false, &ran);
        let text = v["testing"]["regression"]["comment"]
            .as_str()
            .unwrap()
            .to_owned();
        v["testing"]["regression"]["comment"] = json!(format!("{text}\n{ran}\n"));
        assert_eq!(
            codes(&v),
            [(FindingCode::ReproducerUnshown, ISSUE.to_owned())]
        );
        let mut earlier = v["issues"]["bsc#1234567"].clone();
        earlier["reproducer"] = json!(false);
        v["issues"]["bsc#1000001"] = earlier;
        assert_eq!(
            codes(&v),
            [(FindingCode::ReproducerUnshown, ISSUE.to_owned())],
            "an issue sorted before the reproducer quotes it first"
        );
    }

    /// Mutation caught: ignoring the attached files.
    #[test]
    fn an_attached_file_counts_as_shown() {
        let ran = block("h2", 1, "gcc-7 /tmp/chain.c -o /tmp/chain", "", 0);
        let v = with_issue(&json!(true), false, &ran);
        let attached = |names: &[&str]| LintPolicy {
            attached: names.iter().map(|n| (*n).to_owned()).collect(),
            ..LintPolicy::default()
        };
        assert_eq!(run(&v, &attached(&["chain.c"])), []);
        assert_eq!(
            run(&v, &attached(&["chain", "other.c"])),
            [(FindingCode::ReproducerUnshown, ISSUE.to_owned())],
            "the binary, or another file, is not the source"
        );
        let script = with_regression_line(&block("h2", 1, "sh /tmp/repro.sh", "ok\n", 0));
        assert_eq!(run(&script, &attached(&["repro.sh"])), []);
    }

    fn attaching(names: &[&str]) -> LintPolicy {
        LintPolicy {
            attached: names.iter().map(|n| (*n).to_owned()).collect(),
            ..LintPolicy::default()
        }
    }

    /// A compile quoted after a `cd` builds the absolute program its
    /// reproducer runs, from a source the attachment shows. Mutations
    /// caught: keeping `-o` or a source as written, and not reading `cd`
    /// inside `sh -c`.
    #[test]
    fn a_compile_after_cd_builds_the_absolute_program() {
        let compile = block(
            "h2",
            15,
            "sh -c \"mv /tmp/qam11022_probe.c /tmp/qam-11022-run/probe.c; cd \
             /tmp/qam-11022-run; sha256sum probe.c; gcc -O0 -g -Wall -o probe probe.c \
             -l:libyang.so.2; sha256sum probe\"",
            "",
            0,
        );
        let exec = block("h2", 16, "/tmp/qam-11022-run/probe", "ok\n", 0);
        let v = with_issue(&json!(true), false, &format!("{compile}\n\n{exec}"));
        assert_eq!(run(&v, &attaching(&["probe.c"])), []);
        let doc: ReportDocument = v.to_string().parse().unwrap();
        let unshown: Vec<_> = lint(&doc, &LintPolicy::default())
            .into_iter()
            .map(|f| (f.code, f.message))
            .collect();
        assert_eq!(
            unshown,
            [(
                FindingCode::ReproducerUnshown,
                "compiles /tmp/qam-11022-run/probe.c, a reproducer whose source the report \
                 does not show: quote a `cat` of it, list it under a line naming it, or \
                 attach it with report_artifact_put"
                    .to_owned()
            )]
        );
    }

    /// A reproducer that runs a built program owes its compile's sources,
    /// wherever the compile is quoted. Mutation caught: dropping the
    /// inheritance, which leaves the regression field's warning.
    #[test]
    fn a_binary_run_in_a_reproducer_makes_its_source_the_reproducers() {
        let compile = block("h2", 1, "gcc -o /tmp/probe /tmp/probe.c", "", 0);
        let exec = block("h2", 2, "/tmp/probe", "ok\n", 0);
        let mut v = with_issue(&json!(true), false, &exec);
        let text = v["testing"]["regression"]["comment"]
            .as_str()
            .unwrap()
            .to_owned();
        v["testing"]["regression"]["comment"] = json!(format!("{text}\n{compile}\n"));
        assert_eq!(
            codes(&v),
            [(FindingCode::ReproducerUnshown, ISSUE.to_owned())]
        );
        assert_eq!(run(&v, &attaching(&["probe.c"])), []);
    }

    /// Mutations caught: passing the status down one compile only, and a
    /// walk that never ends on a cycle of outputs.
    #[test]
    fn a_reproducer_owes_the_sources_of_a_chain_of_compiles() {
        let with_compile = |compile: &str| {
            let exec = block("h2", 2, "/tmp/a", "ok\n", 0);
            let mut v = with_issue(&json!(true), false, &exec);
            let text = v["testing"]["regression"]["comment"]
                .as_str()
                .unwrap()
                .to_owned();
            let compile = block("h2", 1, compile, "", 0);
            v["testing"]["regression"]["comment"] = json!(format!("{text}\n{compile}\n"));
            v
        };
        let v = with_compile("gcc -o /tmp/a.o /tmp/a.c; gcc -o /tmp/a /tmp/a.o");
        assert_eq!(
            codes(&v),
            [(FindingCode::ReproducerUnshown, ISSUE.to_owned())]
        );
        let v = with_compile("gcc -o /tmp/a /tmp/b; gcc -o /tmp/b /tmp/a");
        assert_eq!(codes(&v), []);
    }

    /// Mutations caught: carrying `cd` to the next command line, resolving
    /// against an unreadable `cd`, and not judging a relative run at all.
    #[test]
    fn cd_does_not_carry_to_the_next_entry_and_an_unknown_cd_resolves_nothing() {
        let entries = format!(
            "{}\n\n{}",
            block("h2", 1, "cd /tmp/x", "", 0),
            block("h2", 2, "./r.sh", "ok\n", 0)
        );
        assert_eq!(codes(&with_regression_line(&entries)), []);
        let typed = "```\n[not from the mtui log: typed]\n$ cd /tmp/x\n$ ./r.sh\n```";
        assert_eq!(codes(&with_issue(&json!(false), false, typed)), []);
        assert_eq!(
            codes(&with_issue(
                &json!(false),
                false,
                "```\n[not from the mtui log: typed]\n$ cd /tmp/x; ./r.sh\n```"
            )),
            [(FindingCode::UnshownScript, ISSUE.to_owned())],
            "one typed line keeps its cd"
        );
        for cmd in [
            "cd /tmp; cd $D; ./r.sh",
            "cd /tmp; cd; ./r.sh",
            "cd /tmp; cd -; ./r.sh",
            "cd /tmp; cd ~/x; ./r.sh",
            "cd /tmp; cd -P /tmp/x; ./r.sh",
            "cd x; ./r.sh",
            "cd /tmp/x | true; ./r.sh",
            "true | cd /tmp/x; ./r.sh",
            "cd /tmp/$D; ./r.sh",
            "cd /tmp/x; sh *.sh",
            "cd /tmp/x; gcc r?.c",
            "cd /tmp/x; python3 -c print",
            "cd /tmp/x; python3 -m venv",
            "cd /tmp/x; perl -e 1",
            "cd /tmp/x; ruby -E utf-8 -e 1",
            "cd /tmp/x; cd -L; ./r.sh",
            "cd /tmp/x; cd -P; ./r.sh",
        ] {
            let v = with_regression_line(&block("h2", 1, cmd, "ok\n", 0));
            assert_eq!(codes(&v), [], "{cmd}");
        }
        for (cmd, path) in [
            ("cd /tmp/x && ./r.sh", "/tmp/x/r.sh"),
            ("cd /tmp/x; sh r.sh", "/tmp/x/r.sh"),
            ("cd /tmp; cd x/y; ../r.sh", "/tmp/x/r.sh"),
            ("cd /home && ../var/tmp/r.sh", "/var/tmp/r.sh"),
            ("cd /tmp/x; python3 -u r.py", "/tmp/x/r.py"),
            ("cd /tmp/x; perl -w r.pl", "/tmp/x/r.pl"),
            ("cd /tmp/x; bash -e r.sh", "/tmp/x/r.sh"),
            ("cd /tmp/x; cd /tmp/y | true; ./r.sh", "/tmp/x/r.sh"),
            ("cd /tmp/x; true | cd /tmp/y; ./r.sh", "/tmp/x/r.sh"),
        ] {
            let v = with_regression_line(&block("h2", 1, cmd, "ok\n", 0));
            assert_eq!(
                messages(&v),
                [format!(
                    "runs {path}, whose source the report does not show: quote a `cat` of it, \
                     list it under a line naming it, or attach it with report_artifact_put"
                )],
                "{cmd}"
            );
        }
    }

    /// A `cd` inside `sh -c` ends with the script. Mutation caught: dropping
    /// the script boundary, which reads the outer `./r.sh` from `/tmp/x`.
    #[test]
    fn a_cd_inside_sh_c_does_not_leak_into_the_outer_line() {
        for cmd in [
            "sh -c \"cd /tmp/x\"; ./r.sh",
            "bash -lc 'cd /tmp/x' && ./r.sh",
            "sh -c \"bash -c 'cd /tmp/x'; cd /tmp/y\"; ./r.sh",
        ] {
            let v = with_regression_line(&block("h2", 1, cmd, "ok\n", 0));
            assert_eq!(codes(&v), [], "{cmd}");
        }
        for (cmd, path) in [
            ("cd /tmp/y; sh -c \"cd /tmp/x\"; ./r.sh", "/tmp/y/r.sh"),
            (
                "cd /tmp/y; sh -c \"bash -c 'cd /tmp/z'; ./r.sh\"",
                "/tmp/y/r.sh",
            ),
            ("sh -c \"cd /tmp/x; ./r.sh\"", "/tmp/x/r.sh"),
            ("sh -c \"cd /tmp; sh -c 'cd x; ./r.sh'\"", "/tmp/x/r.sh"),
        ] {
            let v = with_regression_line(&block("h2", 1, cmd, "ok\n", 0));
            assert_eq!(
                messages(&v),
                [format!(
                    "runs {path}, whose source the report does not show: quote a `cat` of it, \
                     list it under a line naming it, or attach it with report_artifact_put"
                )],
                "{cmd}"
            );
        }
    }

    /// A `sudo cd` or `env cd` changes no directory the line can rely on.
    /// Mutation caught: stripping the prefix and reading it as a plain `cd`.
    #[test]
    fn a_sudo_or_env_cd_leaves_the_directory_unknown() {
        for cmd in [
            "sudo cd /tmp/x; ./r.sh",
            "env cd /tmp/x && ./r.sh",
            "cd /tmp/y; sudo cd /tmp/x; ./r.sh",
            "cd /tmp/y; env FOO=1 cd /tmp/x; ./r.sh",
        ] {
            let v = with_regression_line(&block("h2", 1, cmd, "ok\n", 0));
            assert_eq!(codes(&v), [], "{cmd}");
        }
    }

    /// An interpreter's script is its first operand past option values and
    /// `--`; stdin, and a `source` name PATH looks up, run no such file.
    /// Mutations caught: dropping any interpreter's value-taking options,
    /// `--`, the stdin options, or the `/` a sourced file needs.
    #[test]
    fn an_interpreters_script_is_its_first_operand() {
        let unshown = |path: &str| {
            vec![format!(
                "runs {path}, whose source the report does not show: quote a `cat` of it, \
                 list it under a line naming it, or attach it with report_artifact_put"
            )]
        };
        for cmd in [
            "bash -o pipefail r.sh",
            "bash +o posix r.sh",
            "sh -O extglob r.sh",
            "bash +O extglob r.sh",
            "bash +x r.sh",
            "sh -- r.sh",
            "perl -I lib r.sh",
            "perl -M strict r.sh",
            "ruby -I lib r.sh",
            "ruby -r json r.sh",
            "ruby -E utf-8 r.sh",
            "ruby -C /tmp/x r.sh",
            "python3 -W ignore r.sh",
            "python3 -X dev r.sh",
            "python3 -- r.sh",
            ". ./r.sh",
            "perl -m strict r.sh",
            "perl -lI lib r.sh",
            "perl -Mfeature=say r.sh",
            "ruby -wEutf-8 r.sh",
            "python3 -Wdefault::DeprecationWarning r.sh",
            "bash -xo pipefail r.sh",
        ] {
            let v = with_regression_line(&block("h2", 1, &format!("cd /tmp/x; {cmd}"), "", 0));
            assert_eq!(messages(&v), unshown("/tmp/x/r.sh"), "{cmd}");
        }
        let v = with_regression_line(&block("h2", 1, "cd /tmp/x; bash -- -r.sh", "", 0));
        assert_eq!(messages(&v), unshown("/tmp/x/-r.sh"), "an operand after --");
        for cmd in [
            "bash -s r.sh",
            "bash -xs r.sh",
            "sh - r.sh",
            "source r.sh",
            ". r.sh",
            "perl -ne print r.sh",
            "perl -eprint r.sh",
            "perl -lE say r.sh",
            "ruby -ne print r.sh",
            "python3 -Bc print r.sh",
            "python3 -mvenv r.sh",
            "python3 - r.sh",
            "bash -O extglob -c r.sh",
            "bash -xc r.sh",
        ] {
            let v = with_regression_line(&block("h2", 1, &format!("cd /tmp/x; {cmd}"), "", 0));
            assert_eq!(codes(&v), [], "{cmd}");
        }
    }

    /// An absolute word the shell expands is judged as typed, never folded.
    /// Mutations caught: folding it, or dropping it.
    #[test]
    fn an_expanding_absolute_word_is_kept_as_typed() {
        let v = with_regression_line(&block("h2", 1, "sh /tmp/$D/../r.sh", "", 0));
        assert_eq!(
            messages(&v),
            [
                "runs /tmp/$D/../r.sh, whose source the report does not show: quote a `cat` of \
                 it, list it under a line naming it, or attach it with report_artifact_put"
            ]
        );
    }

    /// Mutation caught: reading a command word without a `/` as a path.
    #[test]
    fn a_bare_command_word_is_not_read_against_cd() {
        let v = with_regression_line(&block("h2", 1, "cd /tmp/x; make", "", 0));
        assert_eq!(codes(&v), []);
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
