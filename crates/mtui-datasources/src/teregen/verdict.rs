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
    /// The copy is not the revision a recorded override was recorded on.
    #[error(
        "report document for {rrid} changed after the override was recorded on it, so no \
         approval was posted; reload the template and review the report before approving again"
    )]
    RevisionChanged {
        /// The report the document belongs to.
        rrid: String,
    },
    /// The copy, or the revision a recorded override was recorded on, has no
    /// strong `ETag`, so the two cannot be matched.
    #[error(
        "cannot verify that the report document for {rrid} is the revision the override was \
         recorded on, as TeReGen named one without a strong ETag, so no approval was posted; \
         reload the template and review the report before approving again"
    )]
    RevisionUnverified {
        /// The report the document belongs to.
        rrid: String,
    },
}

/// A strong entity tag, `"opaque"` (RFC 9110, section 8.8.3): what names one
/// exact representation of a report document. Opaque and compared byte for
/// byte, never normalised; deliberately not `Display`, so no refusal prints
/// one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StrongEtag(String);

impl StrongEtag {
    /// `etag` when it is a strong validator; `None` when it is weak (`W/`),
    /// empty or malformed, none of which can prove an exact revision.
    #[must_use]
    pub fn parse(etag: &str) -> Option<Self> {
        let opaque = etag.strip_prefix('"')?.strip_suffix('"')?;
        let etagc = |b: u8| b == 0x21 || (0x23..=0x7e).contains(&b);
        (!opaque.is_empty() && opaque.bytes().all(etagc)).then(|| Self(etag.to_owned()))
    }
}

/// What an approval's final read needs beyond the `PASSED` verdict.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ApprovalRead<'a> {
    /// No `report_check` error under the workflow, when one is given.
    Content(Option<Workflow>),
    /// Exactly the revision a recorded override was recorded on, which stands
    /// in for the content check; `None` when no strong `ETag` named it.
    Revision(Option<&'a StrongEtag>),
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

/// The report document, fetched fresh, and the `ETag` it was served under.
///
/// # Errors
///
/// The cause, ready to embed in a refusal: no document, a stale one, or the
/// transport/status failure.
async fn report_document(
    v2: &TeregenV2,
    rrid: &RequestReviewID,
) -> Result<(ReportDocument, Option<String>), String> {
    match v2.fetch_document(&rrid.to_string(), None).await {
        Ok(DocumentFetch::Fresh { document, etag, .. }) => Ok((*document, etag)),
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

/// Whether `served`, the `ETag` of the copy just read, names exactly the
/// `recorded` revision: both strong and byte for byte the same.
fn same_revision(
    rrid: &RequestReviewID,
    recorded: &StrongEtag,
    served: Option<&str>,
) -> Result<(), VerdictRefusal> {
    match served.and_then(StrongEtag::parse) {
        None => Err(VerdictRefusal::RevisionUnverified {
            rrid: rrid.to_string(),
        }),
        Some(served) if served != *recorded => Err(VerdictRefusal::RevisionChanged {
            rrid: rrid.to_string(),
        }),
        Some(_) => Ok(()),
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
    gate(v2, rrid, decision, ApprovalRead::Content(content_check)).await
}

/// [`verdict_gate`] for an approval over a recorded override: the copy must
/// be exactly the `recorded` revision, and `PASSED`. The override stands in
/// for the content check. Without a `recorded` revision nothing is read.
///
/// # Errors
///
/// [`VerdictRefusal::RevisionUnverified`] when `recorded` is `None` or the
/// copy has no strong `ETag`, [`VerdictRefusal::RevisionChanged`] when it
/// names another revision, or the refusals of [`verdict_gate`].
pub async fn override_verdict_gate(
    v2: &TeregenV2,
    rrid: &RequestReviewID,
    recorded: Option<&StrongEtag>,
) -> Result<(), VerdictRefusal> {
    gate(
        v2,
        rrid,
        Decision::Approve,
        ApprovalRead::Revision(recorded),
    )
    .await
}

/// The gate both backends post through: `decision`'s verdict, and what `read`
/// needs, on one fresh read of the copy.
pub(crate) async fn gate(
    v2: &TeregenV2,
    rrid: &RequestReviewID,
    decision: Decision,
    read: ApprovalRead<'_>,
) -> Result<(), VerdictRefusal> {
    if let ApprovalRead::Revision(None) = read {
        return Err(VerdictRefusal::RevisionUnverified {
            rrid: rrid.to_string(),
        });
    }
    let (document, etag) = report_document(v2, rrid)
        .await
        .map_err(|cause| unreadable(rrid, decision, &cause))?;
    if let ApprovalRead::Revision(Some(recorded)) = read {
        same_revision(rrid, recorded, etag.as_deref())?;
    }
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
    if let (Decision::Approve, ApprovalRead::Content(Some(workflow))) = (decision, read) {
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
            (
                VerdictRefusal::RevisionChanged { rrid: rrid() },
                "report document for SUSE:Maintenance:1:56789 changed after the override was \
                 recorded on it, so no approval was posted; reload the template and review the \
                 report before approving again",
            ),
            (
                VerdictRefusal::RevisionUnverified { rrid: rrid() },
                "cannot verify that the report document for SUSE:Maintenance:1:56789 is the \
                 revision the override was recorded on, as TeReGen named one without a strong \
                 ETag, so no approval was posted; reload the template and review the report \
                 before approving again",
            ),
        ] {
            assert_eq!(refusal.to_string(), text);
        }
    }

    /// Only `"opaque"` of visible ASCII but `"` is strong, of any length or
    /// alphabet. Mutations caught: `W/` or the quotes stripped, an empty,
    /// spaced, unterminated or inner-quoted tag accepted, a byte of the
    /// range dropped.
    #[test]
    fn only_a_strong_etag_parses() {
        for strong in [
            "\"b\"",
            "\"5f2c0a1e9b7d3c4f6a8e0b1d2c3f4a5b6c7d8e9f\"",
            "\"!#~\"",
            "\"a-b_c.d/e\"",
        ] {
            assert_eq!(
                StrongEtag::parse(strong),
                Some(StrongEtag(strong.to_owned())),
                "{strong}"
            );
        }
        for unusable in [
            "",
            "\"",
            "\"\"",
            "b",
            "W/\"b\"",
            "w/\"b\"",
            " \"b\"",
            "\"b\" ",
            "\"b",
            "b\"",
            "\"a\"b\"",
            "\"a b\"",
            "\"a\tb\"",
            "\"\u{e9}\"",
        ] {
            assert_eq!(StrongEtag::parse(unusable), None, "{unusable:?}");
        }
    }

    /// Mutations caught: an absent or weak tag taken for the recorded one,
    /// `W/` stripped before comparing, a differing tag accepted.
    #[test]
    fn a_revision_matches_only_the_same_strong_etag() {
        let rrid: RequestReviewID = ID.parse().unwrap();
        let recorded = StrongEtag::parse("\"b\"").unwrap();
        let changed = Err(VerdictRefusal::RevisionChanged {
            rrid: ID.to_owned(),
        });
        let unverified = Err(VerdictRefusal::RevisionUnverified {
            rrid: ID.to_owned(),
        });
        for (served, want) in [
            (Some("\"b\""), Ok(())),
            (Some("\"c\""), changed.clone()),
            (Some("\"b \""), unverified.clone()),
            (Some("W/\"b\""), unverified.clone()),
            (Some("b"), unverified.clone()),
            (Some(""), unverified.clone()),
            (None, unverified),
        ] {
            assert_eq!(same_revision(&rrid, &recorded, served), want, "{served:?}");
        }
    }

    mod gate {
        use super::*;
        use crate::http::{HttpClient, VerifyPolicy};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        /// A `PASSED` copy owing `report_check` errors under the manual
        /// workflow, served with `etag` when there is one.
        async fn serving(etag: Option<&str>, verdict: &str) -> (MockServer, TeregenV2) {
            let mut doc: serde_json::Value =
                serde_json::from_str(mtui_types::fixtures::MAINTENANCE_OBS).unwrap();
            doc["verdict"] = verdict.into();
            let mut answer = ResponseTemplate::new(200).set_body_string(doc.to_string());
            if let Some(etag) = etag {
                answer = answer.insert_header("etag", etag);
            }
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path(format!("/reports/{ID}")))
                .respond_with(answer)
                .mount(&server)
                .await;
            let http = HttpClient::new(VerifyPolicy::Default(false)).unwrap();
            let v2 = TeregenV2::with_client(http, &server.uri());
            (server, v2)
        }

        fn rrid() -> RequestReviewID {
            ID.parse().unwrap()
        }

        async fn reads(server: &MockServer) -> usize {
            server.received_requests().await.unwrap().len()
        }

        /// The matching revision passes on the verdict alone, the errors it
        /// owes overridden, in one read; an ordinary approval still checks
        /// them. Mutations caught: the content check kept, a second read.
        #[tokio::test]
        async fn the_recorded_revision_passes_on_its_verdict_in_one_read() {
            let (server, v2) = serving(Some("\"b\""), "PASSED").await;
            let recorded = StrongEtag::parse("\"b\"");

            override_verdict_gate(&v2, &rrid(), recorded.as_ref())
                .await
                .unwrap();
            assert_eq!(reads(&server).await, 1);

            let checked =
                verdict_gate(&v2, &rrid(), Decision::Approve, Some(Workflow::Manual)).await;
            assert!(
                matches!(checked, Err(VerdictRefusal::Unfinished { .. })),
                "premise: the copy owes errors"
            );
        }

        /// A verdict other than `PASSED` is refused on the matching revision.
        /// Mutation caught: the verdict skipped once the revision matches.
        #[tokio::test]
        async fn the_recorded_revision_still_needs_passed() {
            let (_server, v2) = serving(Some("\"b\""), "FAILED").await;
            let recorded = StrongEtag::parse("\"b\"");

            let refusal = override_verdict_gate(&v2, &rrid(), recorded.as_ref()).await;

            assert_eq!(
                refusal,
                Err(VerdictRefusal::WrongVerdict {
                    rrid: ID.to_owned(),
                    decision: Decision::Approve,
                    found: Some(Verdict::Failed),
                })
            );
        }

        /// Another revision, or one without a strong tag, is refused on the
        /// read; no recorded revision is refused before any. Mutations
        /// caught: the served tag ignored, a missing one matched, a read
        /// sent without a recorded revision.
        #[tokio::test]
        async fn another_or_an_unverifiable_revision_is_refused() {
            let recorded = StrongEtag::parse("\"b\"");
            let changed = Err(VerdictRefusal::RevisionChanged {
                rrid: ID.to_owned(),
            });
            let unverified = Err(VerdictRefusal::RevisionUnverified {
                rrid: ID.to_owned(),
            });
            for (served, recorded, want, sent) in [
                (Some("\"c\""), recorded.as_ref(), changed, 1),
                (Some("W/\"b\""), recorded.as_ref(), unverified.clone(), 1),
                (None, recorded.as_ref(), unverified.clone(), 1),
                (Some("\"b\""), None, unverified.clone(), 0),
                (None, None, unverified, 0),
            ] {
                let (server, v2) = serving(served, "PASSED").await;

                let refusal = override_verdict_gate(&v2, &rrid(), recorded).await;

                assert_eq!(refusal, want, "{served:?} {recorded:?}");
                assert_eq!(reads(&server).await, sent, "{served:?} {recorded:?}");
            }
        }

        /// An unreadable copy is refused as before, its tag unseen; an
        /// ordinary gate needs no tag at all. Mutations caught: a transport
        /// failure reported as a revision refusal, a tag required of every
        /// approval.
        #[tokio::test]
        async fn an_unreadable_copy_and_the_ordinary_gate_are_unchanged() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(500).insert_header("etag", "\"b\""))
                .mount(&server)
                .await;
            let http = HttpClient::new(VerifyPolicy::Default(false)).unwrap();
            let v2 = TeregenV2::with_client(http, &server.uri());
            let recorded = StrongEtag::parse("\"b\"");
            let refusal = override_verdict_gate(&v2, &rrid(), recorded.as_ref()).await;
            assert!(
                matches!(refusal, Err(VerdictRefusal::Unreadable { .. })),
                "{refusal:?}"
            );

            let (_server, v2) = serving(None, "PASSED").await;
            verdict_gate(&v2, &rrid(), Decision::Approve, None)
                .await
                .unwrap();
        }
    }
}
