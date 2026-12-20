//! The verdict gate `approve` and `reject` apply to a report document on
//! TeReGen v2, shared by the OBS and Gitea backends.

use std::fmt;

use mtui_types::report_document::check::{Finding, FindingSeverity, check};
use mtui_types::report_document::{ReportDocument, Verdict};
use mtui_types::sanitize::one_line;
use mtui_types::{RequestReviewID, Workflow};
use thiserror::Error;

use super::document::{DocumentFetch, MAX_DETAIL_LEN, TeregenV2};

/// The longest cause a refusal carries: a server detail, already capped at
/// [`MAX_DETAIL_LEN`] bytes, arrives whole with room for the error's own
/// words; a parse error repeating a huge value does not.
const MAX_CAUSE: usize = 2 * MAX_DETAIL_LEN;
/// The most findings an [`Unfinished`](VerdictRefusal::Unfinished) refusal names.
const MAX_NAMED: usize = 5;

/// The review decision a [`verdict_gate`] is asked to allow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// `approve`: needs verdict `PASSED`.
    Approve,
    /// `reject`: needs verdict `FAILED` and a non-blank top `comment`.
    Reject,
}

impl Decision {
    fn required(self) -> Verdict {
        match self {
            Self::Approve => Verdict::Passed,
            Self::Reject => Verdict::Failed,
        }
    }
}

impl fmt::Display for Decision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Approve => "approve",
            Self::Reject => "reject",
        })
    }
}

/// `null`, `PASSED` or `FAILED`, as the document spells it.
struct Label(Option<Verdict>);

impl fmt::Display for Label {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.0 {
            Some(Verdict::Passed) => "PASSED",
            Some(Verdict::Failed) => "FAILED",
            None => "null",
        })
    }
}

/// Why a [`verdict_gate`] refused a decision. Each `Display` is the refusal as
/// the user reads it, naming the next step.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum VerdictRefusal {
    /// The server's copy could not be read: no document, a stale one, or a
    /// transport/status failure. [`verdict_gate`] makes `cause` one
    /// printable line of at most 4096 characters.
    #[error("cannot read the report document for {rrid} ({cause}); refusing to {decision}")]
    Unreadable {
        /// The report the document belongs to.
        rrid: String,
        /// The decision refused.
        decision: Decision,
        /// What went wrong.
        cause: String,
    },
    /// The verdict is not the one `decision` needs.
    #[error(
        "report document for {rrid} has verdict {found}, not {required}; set it and `commit` the \
         report first (refusing to {decision})",
        found = Label(*.found),
        required = Label(Some(.decision.required()))
    )]
    WrongVerdict {
        /// The report the document belongs to.
        rrid: String,
        /// The decision refused.
        decision: Decision,
        /// The verdict the document holds.
        found: Option<Verdict>,
    },
    /// The document still owes a `report_check` error; only with the opt-in
    /// content check.
    #[error(
        "report document for {rrid} still owes {count}{under}: {named}; {hint} (refusing to \
         approve)",
        count = owed_count(.findings.len()),
        under = Under(*.workflow, .findings),
        named = Named(.findings),
        hint = Hint(.findings)
    )]
    Unfinished {
        /// The report the document belongs to.
        rrid: String,
        /// The workflow the document was checked under.
        workflow: Workflow,
        /// The error findings, in check order.
        findings: Vec<Finding>,
    },
    /// A `FAILED` document without a reason to reject on.
    #[error(
        "report document for {rrid} has no comment; set one and `commit` the report \
         first (refusing to reject)"
    )]
    NoComment {
        /// The report the document belongs to.
        rrid: String,
    },
}

fn owed_count(n: usize) -> String {
    format!("{n} {}", if n == 1 { "error" } else { "errors" })
}

/// The workflow clause, only when a finding depends on the workflow.
struct Under<'a>(Workflow, &'a [Finding]);

impl fmt::Display for Under<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.1.iter().any(Finding::depends_on_workflow) {
            write!(
                f,
                " under the {} workflow of the loaded template (set_workflow changes it)",
                self.0
            )?;
        }
        Ok(())
    }
}

/// What can clear the findings: a fix and `commit` for what a tester can
/// edit; for an absent `review`, which `commit` cannot add, a new document.
struct Hint<'a>(&'a [Finding]);

impl fmt::Display for Hint<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let absent_review = self.0.iter().any(Finding::is_absent_review);
        if self.0.iter().any(|x| !x.is_absent_review()) {
            f.write_str("run `report_check --source server`, fix and `commit` the report first")?;
            if absent_review {
                f.write_str("; ")?;
            }
        }
        if absent_review {
            f.write_str(
                "the server copy has no review section, which `commit` cannot add: regenerate \
                 the document or report it to TeReGen",
            )?;
        }
        Ok(())
    }
}

/// The first [`MAX_NAMED`] findings as `code pointer`, one printable line.
struct Named<'a>(&'a [Finding]);

impl fmt::Display for Named<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let named: Vec<String> = self
            .0
            .iter()
            .take(MAX_NAMED)
            .map(|x| format!("{} {}", x.code, x.pointer))
            .collect();
        let line = one_line(&named.join(", "), Some(MAX_CAUSE));
        f.write_str(&line)?;
        match self.0.len().saturating_sub(MAX_NAMED) {
            0 => Ok(()),
            more => write!(f, " and {more} more"),
        }
    }
}

/// The report document, fetched fresh.
///
/// # Errors
///
/// The cause, ready to embed in a refusal: no document, a stale one, or the
/// transport/status failure.
async fn report_document(v2: &TeregenV2, rrid: &RequestReviewID) -> Result<ReportDocument, String> {
    match v2.fetch_document(&rrid.to_string(), None).await {
        Ok(DocumentFetch::Fresh { document, .. }) => Ok(*document),
        Ok(DocumentFetch::NotModified) => {
            Err("the server answered 304 to an unconditional request".to_owned())
        }
        Err(e) => Err(e.to_string()),
    }
}

/// `cause` can carry TeReGen's own words; keep it one printable line.
fn unreadable(rrid: &RequestReviewID, decision: Decision, cause: &str) -> VerdictRefusal {
    VerdictRefusal::Unreadable {
        rrid: rrid.to_string(),
        decision,
        cause: one_line(cause, Some(MAX_CAUSE)),
    }
}

/// Whether TeReGen's copy of `rrid`'s report document, fetched fresh, allows
/// `decision`. With `content_check`, an approval also needs the document to
/// have no `report_check` error under that workflow; it reads the same copy.
///
/// # Errors
///
/// The [`VerdictRefusal`] naming why not.
pub async fn verdict_gate(
    v2: &TeregenV2,
    rrid: &RequestReviewID,
    decision: Decision,
    content_check: Option<Workflow>,
) -> Result<(), VerdictRefusal> {
    let document = report_document(v2, rrid)
        .await
        .map_err(|cause| unreadable(rrid, decision, &cause))?;
    let (verdict, comment) = (document.verdict.0, document.comment.0.as_deref());
    if verdict != Some(decision.required()) {
        return Err(VerdictRefusal::WrongVerdict {
            rrid: rrid.to_string(),
            decision,
            found: verdict,
        });
    }
    if decision == Decision::Reject && comment.is_none_or(|c| c.trim().is_empty()) {
        return Err(VerdictRefusal::NoComment {
            rrid: rrid.to_string(),
        });
    }
    if let (Decision::Approve, Some(workflow)) = (decision, content_check) {
        let findings: Vec<Finding> = check(&document, workflow)
            .into_iter()
            .filter(|f| f.severity() == FindingSeverity::Error)
            .collect();
        if !findings.is_empty() {
            return Err(VerdictRefusal::Unfinished {
                rrid: rrid.to_string(),
                workflow,
                findings,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mtui_types::sanitize::TRUNCATION_MARK;

    const ID: &str = "SUSE:Maintenance:1:56789";

    /// `unanswered` findings at `pointers`, as the check reports them.
    fn unanswered(pointers: &[&str]) -> Vec<Finding> {
        let doc: ReportDocument = mtui_types::fixtures::PI.parse().unwrap();
        let template = check(&doc, Workflow::Auto).remove(0);
        pointers
            .iter()
            .map(|p| Finding {
                pointer: (*p).to_owned(),
                ..template.clone()
            })
            .collect()
    }

    /// A `missing-section` finding at `pointer`, as the check reports it.
    fn missing(pointer: &str) -> Finding {
        Finding {
            code: mtui_types::report_document::check::FindingCode::MissingSection,
            pointer: pointer.to_owned(),
            message: "absent".to_owned(),
        }
    }

    /// Mutation caught: U+2028 and U+2029 kept in a named pointer.
    #[test]
    fn named_findings_are_one_line() {
        assert_eq!(
            Named(&unanswered(&["/a\u{2028}b\u{2029}c\nd\te", "/f"])).to_string(),
            "unanswered /a b c d e, unanswered /f"
        );
    }

    /// Mutations caught: the limit dropped, raised or lowered by one.
    #[test]
    fn named_findings_are_cut_at_max_cause() {
        let fill = "x".repeat(MAX_CAUSE - "unanswered ".len());
        let named = |pointer: &str| Named(&unanswered(&[pointer])).to_string();
        assert_eq!(named(&fill), format!("unanswered {fill}"));
        assert_eq!(
            named(&format!("{fill}x")),
            format!("unanswered {fill}{TRUNCATION_MARK}")
        );
    }

    /// Mutations caught: U+2028, U+2029, a newline or a tab kept in the cause,
    /// and the limit dropped, raised or lowered by one.
    #[test]
    fn an_unreadable_cause_is_one_line_cut_at_max_cause() {
        let shown =
            |cause: &str| unreadable(&ID.parse().unwrap(), Decision::Approve, cause).to_string();
        let text = |cause: &str| {
            format!("cannot read the report document for {ID} ({cause}); refusing to approve")
        };
        assert_eq!(shown("a\u{2028}b\u{2029}c\nd\te"), text("a b c d e"));
        let fill = "x".repeat(MAX_CAUSE);
        assert_eq!(shown(&fill), text(&fill));
        assert_eq!(
            shown(&format!("{fill}x")),
            text(&format!("{fill}{TRUNCATION_MARK}"))
        );
    }

    /// The refusals are a user-facing contract shared by both backends: pin
    /// every one byte for byte. Mutations caught: naming the workflow when no
    /// finding depends on it (an owed field under `/testing/` does not), and
    /// sending an absent `review` to `commit`.
    #[test]
    fn each_refusal_renders_its_exact_text() {
        let rrid = || ID.to_owned();
        for (refusal, text) in [
            (
                VerdictRefusal::Unreadable {
                    rrid: rrid(),
                    decision: Decision::Approve,
                    cause: "boom".to_owned(),
                },
                "cannot read the report document for SUSE:Maintenance:1:56789 (boom); \
                 refusing to approve",
            ),
            (
                VerdictRefusal::Unreadable {
                    rrid: rrid(),
                    decision: Decision::Reject,
                    cause: "boom".to_owned(),
                },
                "cannot read the report document for SUSE:Maintenance:1:56789 (boom); \
                 refusing to reject",
            ),
            (
                VerdictRefusal::WrongVerdict {
                    rrid: rrid(),
                    decision: Decision::Approve,
                    found: None,
                },
                "report document for SUSE:Maintenance:1:56789 has verdict null, not PASSED; \
                 set it and `commit` the report first (refusing to approve)",
            ),
            (
                VerdictRefusal::WrongVerdict {
                    rrid: rrid(),
                    decision: Decision::Reject,
                    found: Some(Verdict::Passed),
                },
                "report document for SUSE:Maintenance:1:56789 has verdict PASSED, not FAILED; \
                 set it and `commit` the report first (refusing to reject)",
            ),
            (
                VerdictRefusal::Unfinished {
                    rrid: rrid(),
                    workflow: Workflow::Auto,
                    findings: unanswered(&["/verdict"]),
                },
                "report document for SUSE:Maintenance:1:56789 still owes 1 error: unanswered \
                 /verdict; run `report_check --source server`, fix and `commit` the report first \
                 (refusing to approve)",
            ),
            (
                VerdictRefusal::Unfinished {
                    rrid: rrid(),
                    workflow: Workflow::Manual,
                    findings: unanswered(&["/a\nforged", "/b", "/c", "/d", "/e", "/f", "/g"]),
                },
                "report document for SUSE:Maintenance:1:56789 still owes 7 errors: unanswered \
                 /a forged, unanswered /b, unanswered /c, unanswered /d, unanswered /e and 2 more; \
                 run `report_check --source server`, fix and `commit` the report first (refusing \
                 to approve)",
            ),
            (
                VerdictRefusal::Unfinished {
                    rrid: rrid(),
                    workflow: Workflow::Manual,
                    findings: vec![missing("/testing/install")],
                },
                "report document for SUSE:Maintenance:1:56789 still owes 1 error under the manual \
                 workflow of the loaded template (set_workflow changes it): missing-section \
                 /testing/install; run `report_check --source server`, fix and `commit` the report \
                 first (refusing to approve)",
            ),
            (
                VerdictRefusal::Unfinished {
                    rrid: rrid(),
                    workflow: Workflow::Manual,
                    findings: unanswered(&["/testing/install/verdict"]),
                },
                "report document for SUSE:Maintenance:1:56789 still owes 1 error: unanswered \
                 /testing/install/verdict; run `report_check --source server`, fix and `commit` \
                 the report first (refusing to approve)",
            ),
            (
                VerdictRefusal::Unfinished {
                    rrid: rrid(),
                    workflow: Workflow::Auto,
                    findings: vec![missing("/review")],
                },
                "report document for SUSE:Maintenance:1:56789 still owes 1 error: missing-section \
                 /review; the server copy has no review section, which `commit` cannot add: \
                 regenerate the document or report it to TeReGen (refusing to approve)",
            ),
            (
                VerdictRefusal::Unfinished {
                    rrid: rrid(),
                    workflow: Workflow::Kernel,
                    findings: [unanswered(&["/verdict"]), vec![missing("/review")]].concat(),
                },
                "report document for SUSE:Maintenance:1:56789 still owes 2 errors: unanswered \
                 /verdict, missing-section /review; run `report_check --source server`, fix and \
                 `commit` the report first; the server copy has no review section, which `commit` \
                 cannot add: regenerate the document or report it to TeReGen (refusing to approve)",
            ),
            (
                VerdictRefusal::NoComment { rrid: rrid() },
                "report document for SUSE:Maintenance:1:56789 has no comment; set one and \
                 `commit` the report first (refusing to reject)",
            ),
        ] {
            assert_eq!(refusal.to_string(), text);
        }
    }
}
