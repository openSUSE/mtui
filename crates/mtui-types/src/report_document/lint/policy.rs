//! QE policy over issues, stated gaps, openQA claims, scripts and bug ids.

use super::blocks::{Piece, block_header, commands, is_command_line, pieces, typed_command};
use super::classify::{basename, simple_commands};
use super::slots::{Slot, not_on_host};
use super::{Field, quote};
use crate::report_document::check::{Finding, FindingCode};
use crate::report_document::{IssueStatus, ReportDocument, escape_token};
use std::collections::BTreeSet;

/// `fixed-without-before-after` and `reproducer-unclaimed`, per issue.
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
        v["issues"]["bsc#1234567"]["l3"]["reproducer"] = json!(" ");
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
