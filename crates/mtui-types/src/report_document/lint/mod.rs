//! Rules over what the tester wrote: the fenced blocks a `{{log:}}`
//! reference expands to, the hosts they name, the test-platform slots the
//! report declares and the review flags, and the QE policy over issues,
//! stated gaps, scripts and text that must not be in a report.
//!
//! Pure: [`lint`] reads the document only. Comparing a quoted block with the
//! command protocol it names is the caller's, through [`quoted_blocks`].

mod blocks;
mod classify;
mod evidence;
mod leftover;
mod policy;
mod rollback;
mod secrets;
mod slots;
#[cfg(test)]
mod testkit;

pub(crate) use blocks::block_spans;
pub use blocks::{
    FileBlock, OFF_LOG_PREFIX, QuotedBlock, Seal, file_blocks, file_body, quoted_blocks, sealed,
    split_seal,
};
pub use evidence::same_host;
pub use leftover::{QuoteFinding, leftover_file, leftover_quote_findings, marked_file};
pub use slots::{GapReason, StatedGap, UnlistedArch, stated_gaps, uncovered_arches};

use crate::report_document::check::{Finding, FindingCode};
use crate::report_document::testing::{KERNEL_BLOCK_BEGIN, KERNEL_BLOCK_END};
use crate::report_document::{ReportDocument, escape_token};
use evidence::{evidence_rules, host_rules};
use policy::{gap_rules, issue_rules, placeholder_rules, script_rules, softfail_rules};
use secrets::{masked_secrets, secret_rules};
use slots::{Slot, arch_rules, slot_rules};
use std::collections::BTreeSet;

/// What the configuration lets [`lint`] accept.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LintPolicy {
    /// Architectures whose uncovered slots are a note, not a warning.
    pub accepted_gap_arches: Vec<String>,
    /// Basenames of the report's attached reproducers: a scratch-directory
    /// run of one counts as shown.
    pub attached: BTreeSet<String>,
}

/// A string field the tester writes.
struct Field {
    pointer: String,
    text: String,
    /// Whether command evidence belongs here.
    evidence: bool,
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
    let mut push = |pointer: String, text: Option<&String>, evidence: bool| {
        if let Some(text) = text {
            out.push(Field {
                pointer,
                text: without_export_block(text),
                evidence,
            });
        }
    };
    push("/comment".to_owned(), doc.comment.as_ref(), false);
    for (key, issue) in &doc.issues {
        push(
            format!("/issues/{}/comment", escape_token(key.as_str())),
            issue.comment.as_ref(),
            true,
        );
    }
    if let Some(install) = &doc.testing.install {
        push(
            "/testing/install/comment".to_owned(),
            install.comment.as_ref(),
            true,
        );
    }
    if let Some(regression) = &doc.testing.regression {
        push(
            "/testing/regression/comment".to_owned(),
            regression.comment.as_ref(),
            true,
        );
    }
    if let Some(review) = &doc.review {
        push(
            "/review/source/comment".to_owned(),
            review.source.comment.as_ref(),
            false,
        );
        push(
            "/review/build_log/comment".to_owned(),
            review.build_log.comment.as_ref(),
            false,
        );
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

/// Every finding about the tester's text and flags under `policy`, in rule
/// order; the caller sorts them.
#[must_use]
pub fn lint(doc: &ReportDocument, policy: &LintPolicy) -> Vec<Finding> {
    let fields = fields(doc);
    let tested = Slot::tested(doc);
    let mut out = Vec::new();
    evidence_rules(doc, &fields, &mut out);
    host_rules(doc, &mut out);
    slot_rules(doc, &fields, &tested, policy, &mut out);
    arch_rules(doc, &fields, &tested, &mut out);
    flag_rules(doc, &mut out);
    issue_rules(doc, &mut out);
    gap_rules(doc, &fields, &tested, &mut out);
    softfail_rules(&fields, &mut out);
    script_rules(doc, &fields, policy, &mut out);
    secret_rules(&fields, &mut out);
    placeholder_rules(doc, &fields, &mut out);
    out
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

#[cfg(test)]
mod tests {
    use crate::report_document::lint::testkit::*;

    #[test]
    fn a_clean_report_has_no_finding() {
        assert_eq!(codes(&clean()), []);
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
}
