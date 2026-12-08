//! QE policy over issues, stated gaps, openQA claims, scripts and bug ids.

use super::blocks::{Piece, block_header, commands, is_command_line, pieces, typed_command};
use super::classify::{basename, parse_commands, sends_stdout};
use super::slots::{Slot, not_on_host};
use super::{Field, quote};
use crate::report_document::check::{Finding, FindingCode};
use crate::report_document::{IssueStatus, ReportDocument, escape_token};
use std::collections::BTreeSet;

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

/// `not-on-host-form`, `not-on-host-ran`, `install-only-cover` and
/// `openqa-claim-without-job`.
pub(super) fn gap_rules(
    doc: &ReportDocument,
    fields: &[Field],
    tested: &BTreeSet<Slot>,
    out: &mut Vec<Finding>,
) {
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
                if tested.contains(&Slot::new(&gap.version, &gap.arch)) {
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

/// The path a command runs from a scratch directory, if it runs one.
pub(super) fn scratch_script(words: &[String]) -> Option<&str> {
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
pub(super) fn script_rules(fields: &[Field], out: &mut Vec<Finding>) {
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
                    for command in lines.iter().flat_map(|l| parse_commands(l)) {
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
                        if let Some(path) = scratch_script(words)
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
