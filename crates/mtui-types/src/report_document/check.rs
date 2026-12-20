//! What a report document still owes: the fields the template asks the tester
//! to answer, the sections the workflow writes, and verdicts that contradict
//! each other (errors), plus rows only the tester can explain (warnings).
//!
//! Pure: the caller supplies the workflow (the loaded template's; the document
//! does not store it) and whether an install log exists.

use std::fmt;

use serde::ser::{Serialize, SerializeStruct, Serializer};
use serde_json::Value;

use super::lint::same_host;
use super::testing::{
    KERNEL_BLOCK_BEGIN, KERNEL_BLOCK_END, OPENQA_AGGREGATED_UPDATES, OPENQA_ROW_RUNNING,
    OPENQA_SINGLE_INCIDENTS,
};
use super::{DocumentKind, InstallCheck, ReportDocument, Req, Verdict, policy};
use crate::enums::Workflow;

/// How much a [`Finding`] weighs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FindingSeverity {
    /// Owed before the report is finished.
    Error,
    /// Needs the tester's explanation; mtui cannot judge it.
    Warning,
    /// Worth knowing, owed by nobody: a gap the configuration accepts.
    Note,
}

impl FindingSeverity {
    /// The wire spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Note => "note",
        }
    }
}

impl fmt::Display for FindingSeverity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a [`Finding`] is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FindingCode {
    /// An owed field is `null`, or a string that is empty or only whitespace.
    Unanswered,
    /// A section the workflow writes, or the tester fills, is absent.
    MissingSection,
    /// The report verdict is `PASSED` over a `FAILED` install or regression.
    Contradiction,
    /// The report verdict is `FAILED` with no comment saying why.
    RejectReason,
    /// An install check row that does not show the update installed.
    InstallRow,
    /// The regression comment holds only the kernel export's block.
    ExportOnly,
    /// A `PASSED` report over overview rows still running at export.
    OpenqaRunning,
    /// Install checks are recorded but no install log is.
    NoInstallLog,
    /// A quoted block differs from the protocol entry it names, or from its
    /// own seal.
    LogMismatch,
    /// A file block whose content does not have its recorded hash, or whose
    /// seal is broken or gone.
    FileMismatch,
    /// Quoted blocks that cannot be compared with what ran: their entry or
    /// host is missing from the template's protocol, or, on the server copy,
    /// they carry no seal.
    LogUnverified,
    /// An evidence block with a command line, no log reference and no
    /// off-log declaration.
    UnreferencedEvidence,
    /// One host's quoted blocks out of run order.
    RunOrder,
    /// A host's last quoted command is not a health check after its cleanup.
    NoFinalHealthCheck,
    /// An updated host without its own quoted rollback or cleanup.
    TeardownEvidence,
    /// Prose pointing at another host's evidence instead of quoting its own.
    BorrowedEvidence,
    /// A declared test-platform slot with no install check and no stated gap.
    SlotOwed,
    /// [`SlotOwed`](Self::SlotOwed) on an architecture the configuration accepts.
    SlotGapAccepted,
    /// An architecture the build log or a composed target names while no test
    /// platform lists it.
    ArchNotInTemplate,
    /// Review flags that contradict each other.
    FlagConflict,
    /// A `FIXED` bug of a security update with no run before and after.
    FixedWithoutBeforeAfter,
    /// A `FIXED` bug whose quoted blocks lack a run on the update or one on
    /// another build.
    FixEvidenceOneBuild,
    /// A leftover check whose mark was taken after the host's first
    /// `prepare` or `update`.
    LeftoverMarkAfterPrepare,
    /// A leftover check run right after its mark, so nothing ran between.
    LeftoverVacuous,
    /// `reproducer` false while the L3 record names one.
    ReproducerUnclaimed,
    /// `reproducer` false while the bug's title or L3 summary names a trigger.
    TriggerWithoutReproducer,
    /// A `Not on host` line not in the fixed form.
    NotOnHostForm,
    /// A `Not on host` line on a slot an install check ran on.
    NotOnHostRan,
    /// A `Not on host` line whose reason the inventory or the hosts' locks
    /// contradict now.
    NotOnHostReason,
    /// A `Not on host` line covered by an install-only openQA job.
    InstallOnlyCover,
    /// A `Not on host` line's `install-only` cover naming no install job of
    /// its slot.
    InstallOnlyUnlisted,
    /// A `Not on host` line with `cover: none` on a slot an openQA install
    /// job ran on, naming that job nowhere.
    CoverUnnamedInstallJob,
    /// An openQA result claimed without a job id.
    OpenqaClaimWithoutJob,
    /// An openQA softfail claimed without its module or its reason.
    SoftfailUnexplained,
    /// A package the update added not shown gone after the host's cleanup.
    LeftoverUnchecked,
    /// An updated package whose version after the host's last rollback or
    /// cleanup no quoted query shows.
    RollbackUnshown,
    /// A quoted query after the host's last rollback or cleanup that shows a
    /// package still at the update's version, or one the update added still
    /// installed.
    RollbackIncomplete,
    /// A script run from a scratch directory whose source is not shown.
    UnshownScript,
    /// [`UnshownScript`](Self::UnshownScript) in a bug's reproducer: an issue
    /// comment whose `reproducer` is true or that the tester filed.
    ReproducerUnshown,
    /// A literal password, token or key in the report.
    SecretInText,
    /// A bug id that is a placeholder, such as `bsc#TBD`.
    PlaceholderBugId,
    /// A host with an install log that no check row and no tester-written field names.
    HostUnaccounted,
    /// An attached reproducer whose name breaks the name standard, or whose
    /// bug is not one of the report's.
    ReproducerName,
    /// A C0 control character other than tab, newline and carriage return in
    /// text the tester can write; TeReGen cannot read the report back.
    ControlCharacter,
    /// [`ControlCharacter`](Self::ControlCharacter) in pipeline-owned text,
    /// which no mtui write can change.
    PipelineControlCharacter,
    /// A part of the `statistics` section mtui left out of its reading, or
    /// the whole section when it is not JSON; never a key the model lacks.
    StatisticsMalformed,
}

impl FindingCode {
    /// Every code, errors first.
    #[cfg(test)]
    const ALL: [Self; 46] = [
        Self::Unanswered,
        Self::MissingSection,
        Self::Contradiction,
        Self::RejectReason,
        Self::LogMismatch,
        Self::FileMismatch,
        Self::UnreferencedEvidence,
        Self::ReproducerUnshown,
        Self::RollbackIncomplete,
        Self::ControlCharacter,
        Self::InstallRow,
        Self::ExportOnly,
        Self::OpenqaRunning,
        Self::NoInstallLog,
        Self::LogUnverified,
        Self::RunOrder,
        Self::NoFinalHealthCheck,
        Self::TeardownEvidence,
        Self::BorrowedEvidence,
        Self::SlotOwed,
        Self::SlotGapAccepted,
        Self::ArchNotInTemplate,
        Self::FlagConflict,
        Self::FixedWithoutBeforeAfter,
        Self::FixEvidenceOneBuild,
        Self::LeftoverMarkAfterPrepare,
        Self::LeftoverVacuous,
        Self::ReproducerUnclaimed,
        Self::TriggerWithoutReproducer,
        Self::NotOnHostForm,
        Self::NotOnHostRan,
        Self::NotOnHostReason,
        Self::InstallOnlyCover,
        Self::InstallOnlyUnlisted,
        Self::CoverUnnamedInstallJob,
        Self::OpenqaClaimWithoutJob,
        Self::SoftfailUnexplained,
        Self::LeftoverUnchecked,
        Self::RollbackUnshown,
        Self::UnshownScript,
        Self::SecretInText,
        Self::PlaceholderBugId,
        Self::HostUnaccounted,
        Self::ReproducerName,
        Self::PipelineControlCharacter,
        Self::StatisticsMalformed,
    ];

    /// The code's severity.
    #[must_use]
    pub const fn severity(self) -> FindingSeverity {
        match self {
            Self::Unanswered
            | Self::MissingSection
            | Self::Contradiction
            | Self::RejectReason
            | Self::LogMismatch
            | Self::FileMismatch
            | Self::UnreferencedEvidence
            | Self::ReproducerUnshown
            | Self::RollbackIncomplete
            | Self::ControlCharacter => FindingSeverity::Error,
            Self::InstallRow
            | Self::ExportOnly
            | Self::OpenqaRunning
            | Self::NoInstallLog
            | Self::LogUnverified
            | Self::RunOrder
            | Self::NoFinalHealthCheck
            | Self::TeardownEvidence
            | Self::BorrowedEvidence
            | Self::SlotOwed
            | Self::ArchNotInTemplate
            | Self::FlagConflict
            | Self::FixedWithoutBeforeAfter
            | Self::FixEvidenceOneBuild
            | Self::LeftoverMarkAfterPrepare
            | Self::LeftoverVacuous
            | Self::ReproducerUnclaimed
            | Self::TriggerWithoutReproducer
            | Self::NotOnHostForm
            | Self::NotOnHostRan
            | Self::NotOnHostReason
            | Self::InstallOnlyCover
            | Self::InstallOnlyUnlisted
            | Self::CoverUnnamedInstallJob
            | Self::OpenqaClaimWithoutJob
            | Self::SoftfailUnexplained
            | Self::LeftoverUnchecked
            | Self::RollbackUnshown
            | Self::UnshownScript
            | Self::SecretInText
            | Self::PlaceholderBugId
            | Self::HostUnaccounted
            | Self::ReproducerName
            | Self::PipelineControlCharacter
            | Self::StatisticsMalformed => FindingSeverity::Warning,
            Self::SlotGapAccepted => FindingSeverity::Note,
        }
    }

    /// The wire spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unanswered => "unanswered",
            Self::MissingSection => "missing-section",
            Self::Contradiction => "contradiction",
            Self::RejectReason => "reject-reason",
            Self::InstallRow => "install-row",
            Self::ExportOnly => "export-only",
            Self::OpenqaRunning => "openqa-running",
            Self::NoInstallLog => "no-install-log",
            Self::LogMismatch => "log-mismatch",
            Self::FileMismatch => "file-mismatch",
            Self::LogUnverified => "log-unverified",
            Self::UnreferencedEvidence => "unreferenced-evidence",
            Self::RunOrder => "run-order",
            Self::NoFinalHealthCheck => "no-final-health-check",
            Self::TeardownEvidence => "teardown-evidence",
            Self::BorrowedEvidence => "borrowed-evidence",
            Self::SlotOwed => "slot-owed",
            Self::SlotGapAccepted => "slot-gap-accepted",
            Self::ArchNotInTemplate => "arch-not-in-template",
            Self::FlagConflict => "flag-conflict",
            Self::FixedWithoutBeforeAfter => "fixed-without-before-after",
            Self::FixEvidenceOneBuild => "fix-evidence-one-build",
            Self::LeftoverMarkAfterPrepare => "leftover-mark-after-prepare",
            Self::LeftoverVacuous => "leftover-vacuous",
            Self::ReproducerUnclaimed => "reproducer-unclaimed",
            Self::TriggerWithoutReproducer => "trigger-without-reproducer",
            Self::NotOnHostForm => "not-on-host-form",
            Self::NotOnHostRan => "not-on-host-ran",
            Self::NotOnHostReason => "not-on-host-reason",
            Self::InstallOnlyCover => "install-only-cover",
            Self::InstallOnlyUnlisted => "install-only-unlisted",
            Self::CoverUnnamedInstallJob => "cover-unnamed-install-job",
            Self::OpenqaClaimWithoutJob => "openqa-claim-without-job",
            Self::SoftfailUnexplained => "softfail-unexplained",
            Self::LeftoverUnchecked => "leftover-unchecked",
            Self::RollbackUnshown => "rollback-unshown",
            Self::RollbackIncomplete => "rollback-incomplete",
            Self::UnshownScript => "unshown-script",
            Self::ReproducerUnshown => "reproducer-unshown",
            Self::SecretInText => "secret-in-text",
            Self::PlaceholderBugId => "placeholder-bug-id",
            Self::HostUnaccounted => "host-unaccounted",
            Self::ReproducerName => "reproducer-name",
            Self::ControlCharacter => "control-character",
            Self::PipelineControlCharacter => "pipeline-control-character",
            Self::StatisticsMalformed => "statistics-malformed",
        }
    }
}

impl fmt::Display for FindingCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One thing the document still owes. `message` may quote document text
/// (a refhost, a package name): sanitise it before printing. Serialises as
/// `{code, severity, pointer, message}`, the severity the code's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub code: FindingCode,
    /// RFC 6901 pointer to the field or section concerned.
    pub pointer: String,
    pub message: String,
}

impl Finding {
    /// A finding of `code` at `pointer`.
    pub fn new(code: FindingCode, pointer: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code,
            pointer: pointer.into(),
            message: message.into(),
        }
    }

    /// The finding's severity, its code's.
    #[must_use]
    pub const fn severity(&self) -> FindingSeverity {
        self.code.severity()
    }

    /// Whether the finding depends on the workflow it was judged under: a
    /// `testing` section the workflow needs.
    #[must_use]
    pub fn depends_on_workflow(&self) -> bool {
        self.code == FindingCode::MissingSection && self.pointer.starts_with("/testing/")
    }

    /// Whether the finding is a `review` section the copy lacks, which no
    /// tester edit can add.
    #[must_use]
    pub fn is_absent_review(&self) -> bool {
        self.code == FindingCode::MissingSection && self.pointer == REVIEW
    }
}

/// The pointer of the `review` section.
const REVIEW: &str = "/review";

impl Serialize for FindingCode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl Serialize for Finding {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut s = serializer.serialize_struct("Finding", 4)?;
        s.serialize_field("code", self.code.as_str())?;
        s.serialize_field("severity", self.severity().as_str())?;
        s.serialize_field("pointer", &self.pointer)?;
        s.serialize_field("message", &self.message)?;
        s.end()
    }
}

/// Error, warning and note counts of a set of findings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
pub struct Tally {
    pub errors: usize,
    pub warnings: usize,
    pub notes: usize,
}

impl Tally {
    /// Counts `findings` by severity.
    #[must_use]
    pub fn of(findings: &[Finding]) -> Self {
        findings.iter().fold(Self::default(), |mut t, f| {
            match f.severity() {
                FindingSeverity::Error => t.errors += 1,
                FindingSeverity::Warning => t.warnings += 1,
                FindingSeverity::Note => t.notes += 1,
            }
            t
        })
    }
}

/// `1 error, 2 warnings`, then `, 1 note` when there are notes: the nouns
/// agree with their counts.
impl fmt::Display for Tally {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let noun =
            |n: usize, one: &'static str, many: &'static str| if n == 1 { one } else { many };
        write!(
            f,
            "{} {}, {} {}",
            self.errors,
            noun(self.errors, "error", "errors"),
            self.warnings,
            noun(self.warnings, "warning", "warnings")
        )?;
        if self.notes > 0 {
            write!(f, ", {} {}", self.notes, noun(self.notes, "note", "notes"))?;
        }
        Ok(())
    }
}

/// The most running overview rows one `openqa-running` finding names.
const MAX_ROWS_NAMED: usize = 3;

/// Says which workflow a `missing-section` finding was judged under: the
/// loaded template's, which the document does not store.
fn judged_under(workflow: Workflow) -> String {
    format!(
        " [judged under the {workflow} workflow of the loaded template; set_workflow changes it]"
    )
}

fn blank(text: &Req<String>) -> bool {
    text.as_deref().is_none_or(|t| t.trim().is_empty())
}

/// Every finding about `doc` under `workflow`, errors first, each group in
/// document order. The install-log warning needs a file read and is
/// [`install_log_finding`]'s.
#[must_use]
pub fn check(doc: &ReportDocument, workflow: Workflow) -> Vec<Finding> {
    let mut out = Vec::new();
    owe_value(&mut out, "/verdict", doc.verdict.is_none());
    if doc.verdict.0 == Some(Verdict::Failed) && blank(&doc.comment) {
        out.push(Finding::new(
            FindingCode::RejectReason,
            "/comment",
            "the report verdict is FAILED and no comment says why",
        ));
    }
    for (key, issue) in doc.issues.iter().filter(|(_, i)| i.new != Some(true)) {
        let base = format!("/issues/{key}");
        owe_value(
            &mut out,
            &format!("{base}/reproducer"),
            issue.reproducer.is_none(),
        );
        owe_value(&mut out, &format!("{base}/status"), issue.status.is_none());
        owe_text(&mut out, &format!("{base}/comment"), &issue.comment);
    }
    if let Some(review) = &doc.review {
        let source = &review.source;
        owe_value(
            &mut out,
            "/review/source/new_version_or_package",
            source.new_version_or_package.is_none(),
        );
        owe_value(
            &mut out,
            "/review/source/all_tracked_issues_documented",
            source.all_tracked_issues_documented.is_none(),
        );
        owe_value(
            &mut out,
            "/review/source/untracked_changes",
            source.untracked_changes.is_none(),
        );
        owe_text(&mut out, "/review/source/comment", &source.comment);
        let log = &review.build_log;
        owe_value(
            &mut out,
            "/review/build_log/test_suite_present",
            log.test_suite_present.is_none(),
        );
        owe_value(
            &mut out,
            "/review/build_log/test_suite_sufficient",
            log.test_suite_sufficient.is_none(),
        );
        if log.test_suite_present.0 == Some(true) {
            owe_value(
                &mut out,
                "/review/build_log/test_suite_passed",
                log.test_suite_passed.is_none(),
            );
        }
        owe_text(&mut out, "/review/build_log/comment", &log.comment);
    } else if doc.kind != DocumentKind::Pi {
        // The parse tolerates its absence; the schema does not.
        out.push(Finding::new(
            FindingCode::MissingSection,
            REVIEW,
            "absent: a maintenance or SLFO report carries the source and build-log review",
        ));
    }
    let testing = &doc.testing;
    match &testing.install {
        Some(install) => {
            owe_value(
                &mut out,
                "/testing/install/verdict",
                install.verdict.is_none(),
            );
            owe_text(&mut out, "/testing/install/comment", &install.comment);
        }
        // A report with nothing to install can record no install check.
        None if workflow == Workflow::Manual && doc.install.no_targets.is_none() => {
            out.push(Finding::new(
                FindingCode::MissingSection,
                "/testing/install",
                format!(
                    "absent: the manual workflow records its install checks here (export with \
                     hosts){}",
                    judged_under(workflow)
                ),
            ))
        }
        None => {}
    }
    match &testing.regression {
        Some(regression) => {
            owe_value(
                &mut out,
                "/testing/regression/verdict",
                regression.verdict.is_none(),
            );
            owe_text(&mut out, "/testing/regression/comment", &regression.comment);
        }
        None => {
            let why = match workflow {
                Workflow::Manual => {
                    Some("absent: the manual workflow's regression summary goes here")
                }
                Workflow::Kernel => {
                    Some("absent: the kernel workflow's export writes its openQA results here")
                }
                Workflow::Auto => None,
            };
            if let Some(why) = why {
                out.push(Finding::new(
                    FindingCode::MissingSection,
                    "/testing/regression",
                    format!("{why}{}", judged_under(workflow)),
                ));
            }
        }
    }
    if doc.verdict.0 == Some(Verdict::Passed) {
        let sub = [
            ("install", testing.install.as_ref().map(|i| i.verdict.0)),
            (
                "regression",
                testing.regression.as_ref().map(|r| r.verdict.0),
            ),
        ];
        for (name, verdict) in sub {
            if verdict == Some(Some(Verdict::Failed)) {
                out.push(Finding::new(
                    FindingCode::Contradiction,
                    format!("/testing/{name}/verdict"),
                    format!("{name} is FAILED while the report verdict is PASSED"),
                ));
            }
        }
    }

    if let Some(install) = &testing.install {
        for (index, row) in install.checks.iter().enumerate() {
            if let Some(why) = install_row_problem(row) {
                out.push(Finding::new(
                    FindingCode::InstallRow,
                    format!("/testing/install/checks/{index}"),
                    format!("{}: {why}", row.refhost),
                ));
            }
        }
    }
    if let Some(comment) = testing
        .regression
        .as_ref()
        .and_then(|r| r.comment.as_deref())
        && export_block_only(comment)
    {
        out.push(Finding::new(
            FindingCode::ExportOnly,
            "/testing/regression/comment",
            "holds only the kernel export's block; add your own summary",
        ));
    }
    if doc.verdict.0 == Some(Verdict::Passed)
        && let Some(openqa) = &testing.openqa
    {
        let rows = running_rows(&openqa.extra);
        if let Some(first) = rows.first() {
            let mut named = rows
                .iter()
                .take(MAX_ROWS_NAMED)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            if rows.len() > MAX_ROWS_NAMED {
                named.push_str(", …");
            }
            let noun = if rows.len() == 1 {
                "row was"
            } else {
                "rows were"
            };
            out.push(Finding::new(
                FindingCode::OpenqaRunning,
                first.clone(),
                format!(
                    "{} openqa_overview {noun} still running at the last export, but the report \
                     verdict is PASSED: {named}",
                    rows.len()
                ),
            ));
        }
    }
    if let Ok(value) = serde_json::to_value(doc) {
        out.extend(super::control::in_document(&value).into_iter().map(|found| {
            let c = found.at;
            let at = format!("line {}: U+{:04X} is a control character", c.line, u32::from(c.ch));
            match found.owner {
                super::control::Owner::Tester => Finding::new(
                    FindingCode::ControlCharacter,
                    c.pointer,
                    format!(
                        "{at}, which makes the report unreadable on TeReGen; commit refuses it; {}",
                        super::control::REMEDY
                    ),
                ),
                super::control::Owner::Pipeline => Finding::new(
                    FindingCode::PipelineControlCharacter,
                    c.pointer,
                    format!(
                        "{at} in pipeline-owned text, which makes the report unreadable on \
                         TeReGen; mtui cannot change this field, so report it to TeReGen"
                    ),
                ),
            }
        }));
    }
    out.sort_by_key(|f| f.code.severity());
    out
}

/// The `no-install-log` warning: `doc` records install checks and
/// `has_install_log` says no log backs them.
#[must_use]
pub fn install_log_finding(doc: &ReportDocument, has_install_log: bool) -> Option<Finding> {
    let checks = doc.testing.install.as_ref()?;
    (!checks.checks.is_empty() && !has_install_log).then(|| {
        Finding::new(
            FindingCode::NoInstallLog,
            "/testing/install/checks",
            "install checks are recorded but no install log was found",
        )
    })
}

/// The `host-unaccounted` warnings: one per host of `logged`, the hosts
/// whose install log `commit` uploads, that neither a `testing.install.checks`
/// row nor a tester-written field names.
#[must_use]
pub fn host_unaccounted_findings(doc: &ReportDocument, logged: &[&str]) -> Vec<Finding> {
    let rows: Vec<&str> = doc
        .testing
        .install
        .as_ref()
        .map(|i| i.checks.iter().map(|c| c.refhost.as_str()).collect())
        .unwrap_or_default();
    let mut text = Vec::new();
    if let Ok(value) = serde_json::to_value(doc) {
        tester_text(&value, "", &mut text);
    }
    text.extend(
        doc.issues
            .values()
            .filter(|i| i.new == Some(true))
            .map(|i| i.title.clone()),
    );
    let words: Vec<&str> = text.iter().flat_map(|t| host_words(t)).collect();
    logged
        .iter()
        .filter(|host| {
            !rows.iter().any(|r| same_host(r, host)) && !words.iter().any(|w| same_host(w, host))
        })
        .map(|host| {
            Finding::new(
                FindingCode::HostUnaccounted,
                "/testing/install/checks",
                format!(
                    "{host}: commit uploads its install log, but no testing.install.checks row \
                     and no tester-written field names the host; add its row, or say in a \
                     comment what it was used for"
                ),
            )
        })
        .collect()
}

/// Every string under `value`, at `pointer`, that a tester may edit.
fn tester_text(value: &Value, pointer: &str, out: &mut Vec<String>) {
    match value {
        Value::String(s) if policy::is_editable(pointer) => out.push(s.clone()),
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                tester_text(item, &format!("{pointer}/{i}"), out);
            }
        }
        Value::Object(map) => {
            for (key, item) in map {
                let key = key.replace('~', "~0").replace('/', "~1");
                tester_text(item, &format!("{pointer}/{key}"), out);
            }
        }
        _ => {}
    }
}

/// The words of `text` that could be a host name: runs of letters, digits,
/// `-`, `_` and `.`, without the dots that end or open a sentence.
fn host_words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
        .map(|w| w.trim_matches('.'))
        .filter(|w| !w.is_empty())
}

/// An `unanswered` finding for an owed field that is `null`.
fn owe_value(out: &mut Vec<Finding>, pointer: &str, unanswered: bool) {
    if unanswered {
        out.push(Finding::new(
            FindingCode::Unanswered,
            pointer,
            "not answered",
        ));
    }
}

/// An `unanswered` finding for an owed string that is `null` or blank.
fn owe_text(out: &mut Vec<Finding>, pointer: &str, text: &Req<String>) {
    match text.as_deref() {
        None => owe_value(out, pointer, true),
        Some(t) if t.trim().is_empty() => out.push(Finding::new(
            FindingCode::Unanswered,
            pointer,
            "empty or only whitespace",
        )),
        Some(_) => {}
    }
}

/// Why `row` does not show the update installed, if it does not.
fn install_row_problem(row: &InstallCheck) -> Option<String> {
    match row.verdict.0 {
        None => return Some("row verdict not answered".to_owned()),
        Some(Verdict::Failed) => return Some("row verdict is FAILED".to_owned()),
        Some(Verdict::Passed) => {}
    }
    if row.before.is_empty() && row.after.is_empty() {
        return Some("no package listed before or after the update".to_owned());
    }
    if row.before == row.after {
        return Some("no package version changed".to_owned());
    }
    row.before
        .keys()
        .find(|name| !row.after.contains_key(*name))
        .map(|name| format!("package {name} is missing after the update"))
}

/// Whether `comment` holds the kernel export's marked block and nothing else.
/// Finds the block the way the export's splice does: the first end marker and
/// the last begin marker before it.
fn export_block_only(comment: &str) -> bool {
    let Some(end) = comment.find(KERNEL_BLOCK_END) else {
        return false;
    };
    let Some(start) = comment[..end].rfind(KERNEL_BLOCK_BEGIN) else {
        return false;
    };
    let outside = format!(
        "{}{}",
        &comment[..start],
        &comment[end + KERNEL_BLOCK_END.len()..]
    );
    outside.trim().is_empty()
}

/// Pointers of the overview rows in `extra` whose `status` is running.
fn running_rows(extra: &std::collections::BTreeMap<String, Value>) -> Vec<String> {
    let running =
        |row: &Value| row.get("status").and_then(Value::as_str) == Some(OPENQA_ROW_RUNNING);
    let rows = |key: &str| {
        extra
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .enumerate()
    };
    let mut out: Vec<String> = rows(OPENQA_SINGLE_INCIDENTS)
        .filter(|(_, row)| running(row))
        .map(|(i, _)| format!("/testing/openqa/{OPENQA_SINGLE_INCIDENTS}/{i}"))
        .collect();
    for (g, group) in rows(OPENQA_AGGREGATED_UPDATES) {
        let versions = group.get("versions").and_then(Value::as_array);
        for (v, row) in versions.into_iter().flatten().enumerate() {
            if running(row) {
                out.push(format!(
                    "/testing/openqa/{OPENQA_AGGREGATED_UPDATES}/{g}/versions/{v}"
                ));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::fixtures::{
        MAINTENANCE_NEW_ISSUES, MAINTENANCE_OBS, MAINTENANCE_OPENQA_L3, MAXIMAL, PI, SLFO_GITEA,
    };

    fn value(raw: &str) -> Value {
        serde_json::from_str(raw).unwrap()
    }

    fn doc(v: &Value) -> ReportDocument {
        v.to_string().parse().unwrap()
    }

    fn findings(v: &Value, workflow: Workflow) -> Vec<(FindingCode, String)> {
        check(&doc(v), workflow)
            .into_iter()
            .map(|f| (f.code, f.pointer))
            .collect()
    }

    fn has(v: &Value, workflow: Workflow, code: FindingCode, pointer: &str) -> bool {
        findings(v, workflow).contains(&(code, pointer.to_owned()))
    }

    /// Answers every owed field a generated document leaves open.
    fn answer(v: &mut Value) {
        v["verdict"] = json!("PASSED");
        for issue in v["issues"].as_object_mut().unwrap().values_mut() {
            issue["reproducer"] = json!(false);
            issue["status"] = json!("NOT_REPRODUCIBLE");
            issue["comment"] = json!("checked the changelog");
        }
        if v["review"].is_object() {
            let source = &mut v["review"]["source"];
            for key in [
                "new_version_or_package",
                "all_tracked_issues_documented",
                "untracked_changes",
            ] {
                if source[key].is_null() {
                    source[key] = json!(false);
                }
            }
            source["comment"] = json!("diff reviewed");
            let log = &mut v["review"]["build_log"];
            for key in [
                "test_suite_present",
                "test_suite_sufficient",
                "test_suite_passed",
            ] {
                if log[key].is_null() {
                    log[key] = json!(true);
                }
            }
            log["comment"] = json!("build logs reviewed");
        }
    }

    /// The maximal fixture with its one failed row dropped and its regression
    /// passed: a manual report a tester has finished.
    fn finished_manual() -> Value {
        let mut v = value(MAXIMAL);
        v["testing"]["install"]["checks"]
            .as_array_mut()
            .unwrap()
            .truncate(1);
        v["testing"]["regression"]["verdict"] = json!("PASSED");
        v
    }

    fn block(body: &str) -> String {
        format!("{KERNEL_BLOCK_BEGIN}\n{body}\n{KERNEL_BLOCK_END}")
    }

    fn finished_kernel() -> Value {
        let mut v = value(MAINTENANCE_OBS);
        answer(&mut v);
        v["testing"]["regression"] = json!({
            "verdict": "PASSED",
            "comment": format!("no regression in the kernel runs\n\n{}", block("ltp: passed")),
        });
        v
    }

    fn finished_auto(raw: &str) -> Value {
        let mut v = value(raw);
        answer(&mut v);
        v
    }

    /// Every owed field, unanswered one at a time on a finished report of
    /// each workflow, is exactly one `unanswered` finding at its pointer; an
    /// owed string is also unanswered when blank. Mutation caught: deleting
    /// any one owed-field check.
    #[test]
    fn each_owed_field_left_unanswered_is_exactly_one_finding() {
        const STRINGS: &[&str] = &[
            "/review/source/comment",
            "/review/build_log/comment",
            "/testing/install/comment",
            "/testing/regression/comment",
        ];
        const VALUES: &[&str] = &[
            "/verdict",
            "/review/source/new_version_or_package",
            "/review/source/all_tracked_issues_documented",
            "/review/source/untracked_changes",
            "/review/build_log/test_suite_present",
            "/review/build_log/test_suite_sufficient",
            "/review/build_log/test_suite_passed",
            "/testing/install/verdict",
            "/testing/regression/verdict",
        ];
        let docs = [
            ("manual", finished_manual(), Workflow::Manual),
            ("kernel", finished_kernel(), Workflow::Kernel),
            ("auto", finished_auto(MAINTENANCE_OPENQA_L3), Workflow::Auto),
            ("auto pi", finished_auto(PI), Workflow::Auto),
        ];
        let mut covered = std::collections::BTreeSet::new();
        for (name, finished, workflow) in docs {
            let mut owed: Vec<(String, Value)> = VALUES
                .iter()
                .map(|p| ((*p).to_owned(), Value::Null))
                .chain(STRINGS.iter().map(|p| ((*p).to_owned(), Value::Null)))
                .chain(STRINGS.iter().map(|p| ((*p).to_owned(), json!(" "))))
                .collect();
            for (key, issue) in finished["issues"].as_object().unwrap() {
                if issue.get("new") != Some(&json!(true)) {
                    for field in ["reproducer", "status", "comment"] {
                        owed.push((format!("/issues/{key}/{field}"), Value::Null));
                    }
                    owed.push((format!("/issues/{key}/comment"), json!(" ")));
                }
            }
            for (pointer, blank) in owed {
                let present = finished.pointer(&pointer).is_some_and(|v| !v.is_null());
                let owed_here = pointer != "/review/build_log/test_suite_passed"
                    || finished.pointer("/review/build_log/test_suite_present")
                        == Some(&json!(true));
                if !present || !owed_here {
                    continue;
                }
                let mut v = finished.clone();
                *v.pointer_mut(&pointer).unwrap() = blank.clone();
                assert_eq!(
                    findings(&v, workflow),
                    [(FindingCode::Unanswered, pointer.clone())],
                    "{name}: {pointer} = {blank}"
                );
                covered.insert(
                    pointer
                        .split('/')
                        .filter(|t| !t.contains('#'))
                        .collect::<Vec<_>>()
                        .join("/"),
                );
            }
        }
        for pointer in VALUES.iter().chain(STRINGS) {
            assert!(covered.contains(*pointer), "never exercised: {pointer}");
        }
        for field in ["reproducer", "status", "comment"] {
            assert!(
                covered.contains(&format!("/issues/{field}")),
                "never exercised: issue {field}"
            );
        }
    }

    #[test]
    fn a_finished_report_of_each_workflow_has_no_finding() {
        for (name, v, workflow) in [
            ("manual", finished_manual(), Workflow::Manual),
            ("kernel", finished_kernel(), Workflow::Kernel),
            (
                "auto obs",
                finished_auto(MAINTENANCE_OPENQA_L3),
                Workflow::Auto,
            ),
            ("auto gitea", finished_auto(SLFO_GITEA), Workflow::Auto),
            ("auto pi", finished_auto(PI), Workflow::Auto),
        ] {
            assert_eq!(findings(&v, workflow), [], "{name}");
        }
    }

    #[test]
    fn a_generated_report_owes_every_open_answer() {
        let got = findings(&value(MAINTENANCE_OBS), Workflow::Auto);
        let unanswered: Vec<&str> = got
            .iter()
            .filter(|(c, _)| *c == FindingCode::Unanswered)
            .map(|(_, p)| p.as_str())
            .collect();
        assert_eq!(
            unanswered,
            [
                "/verdict",
                "/issues/bnc#1276308/reproducer",
                "/issues/bnc#1276308/status",
                "/issues/bnc#1276308/comment",
                "/review/source/untracked_changes",
                "/review/source/comment",
                "/review/build_log/test_suite_sufficient",
                "/review/build_log/comment",
            ]
        );
        assert_eq!(got.len(), unanswered.len());
    }

    #[test]
    fn a_whitespace_string_is_unanswered() {
        let mut v = finished_manual();
        v["testing"]["install"]["comment"] = json!(" \n\t");
        assert!(has(
            &v,
            Workflow::Manual,
            FindingCode::Unanswered,
            "/testing/install/comment"
        ));
        let f = check(&doc(&v), Workflow::Manual);
        assert_eq!(f[0].message, "empty or only whitespace");
    }

    #[test]
    fn test_suite_passed_is_owed_only_while_a_test_suite_is_present() {
        let pointer = "/review/build_log/test_suite_passed";
        let mut v = finished_auto(MAINTENANCE_OBS);
        v["review"]["build_log"]["test_suite_present"] = json!(false);
        v["review"]["build_log"]["test_suite_passed"] = Value::Null;
        assert!(!has(&v, Workflow::Auto, FindingCode::Unanswered, pointer));
        v["review"]["build_log"]["test_suite_present"] = json!(true);
        assert!(has(&v, Workflow::Auto, FindingCode::Unanswered, pointer));
    }

    #[test]
    fn the_top_comment_reviewer_and_filed_issues_are_not_owed() {
        let mut v = finished_manual();
        v["comment"] = Value::Null;
        v["people"]["reviewer"]["name"] = Value::Null;
        let issue = &mut v["issues"]["bsc#1234567"];
        assert_eq!(issue["new"], json!(true));
        issue["reproducer"] = Value::Null;
        issue["status"] = Value::Null;
        issue["comment"] = json!(" ");
        assert_eq!(findings(&v, Workflow::Manual), []);
    }

    #[test]
    fn an_issue_nobody_filed_owes_its_answers() {
        let mut v = finished_manual();
        v["issues"]["bsc#1234567"]
            .as_object_mut()
            .unwrap()
            .remove("new");
        v["issues"]["bsc#1234567"]["status"] = Value::Null;
        assert_eq!(
            findings(&v, Workflow::Manual),
            [(
                FindingCode::Unanswered,
                "/issues/bsc#1234567/status".to_owned()
            )]
        );
    }

    /// A maintenance or SLFO copy without `review` is missing it under any
    /// workflow; a PI report has none to miss. Mutation caught: checking the
    /// review answers only when the section is there.
    #[test]
    fn a_maintenance_or_slfo_report_without_review_is_missing_it() {
        for (name, raw) in [("obs", MAINTENANCE_OPENQA_L3), ("gitea", SLFO_GITEA)] {
            let mut v = finished_auto(raw);
            v.as_object_mut().unwrap().remove("review");
            for workflow in [Workflow::Auto, Workflow::Manual, Workflow::Kernel] {
                let got: Vec<_> = findings(&v, workflow)
                    .into_iter()
                    .filter(|(_, p)| p == "/review")
                    .collect();
                assert_eq!(
                    got,
                    [(FindingCode::MissingSection, "/review".to_owned())],
                    "{name} {workflow}"
                );
            }
            assert_eq!(
                findings(&v, Workflow::Auto),
                [(FindingCode::MissingSection, "/review".to_owned())],
                "{name}: the only finding"
            );
        }
        assert_eq!(findings(&finished_auto(PI), Workflow::Auto), []);
    }

    #[test]
    fn a_report_without_review_has_no_review_finding() {
        let v = value(PI);
        assert!(v.get("review").is_none());
        assert!(
            findings(&v, Workflow::Auto)
                .iter()
                .all(|(_, p)| !p.starts_with("/review"))
        );
    }

    #[test]
    fn a_missing_section_depends_on_the_workflow() {
        let mut v = finished_manual();
        let testing = v["testing"].as_object_mut().unwrap();
        testing.remove("install");
        testing.remove("regression");
        let missing = |workflow| -> Vec<String> {
            findings(&v, workflow)
                .into_iter()
                .filter(|(c, _)| *c == FindingCode::MissingSection)
                .map(|(_, p)| p)
                .collect()
        };
        assert_eq!(
            missing(Workflow::Manual),
            ["/testing/install", "/testing/regression"]
        );
        assert_eq!(missing(Workflow::Kernel), ["/testing/regression"]);
        assert_eq!(missing(Workflow::Auto), Vec::<String>::new());
    }

    /// A report with nothing to install owes no install section, and still
    /// owes the regression one. Mutations caught: the `no_targets` condition
    /// dropped, or applied to the regression section too.
    #[test]
    fn a_minimal_report_owes_no_install_section() {
        let missing = |raw: &str| -> Vec<String> {
            findings(&value(raw), Workflow::Manual)
                .into_iter()
                .filter(|(c, _)| *c == FindingCode::MissingSection)
                .map(|(_, p)| p)
                .collect()
        };
        assert_eq!(
            missing(&crate::fixtures::slfo_minimal()),
            ["/testing/regression"]
        );
        assert_eq!(
            missing(crate::fixtures::SLFO_GITEA),
            ["/testing/install", "/testing/regression"]
        );
    }

    #[test]
    fn a_missing_section_names_the_workflow_it_was_judged_under() {
        let mut v = finished_manual();
        v["testing"] = json!({});
        let f = check(&doc(&v), Workflow::Kernel);
        assert_eq!(
            f[0].message,
            "absent: the kernel workflow's export writes its openQA results here [judged \
             under the kernel workflow of the loaded template; set_workflow changes it]"
        );
    }

    #[test]
    fn many_running_rows_are_named_up_to_a_bound() {
        let mut v = finished_auto(MAINTENANCE_OPENQA_L3);
        let rows: Vec<Value> = (0..5)
            .map(|_| json!({"version": "12", "status": OPENQA_ROW_RUNNING}))
            .collect();
        v["testing"]["openqa"][OPENQA_SINGLE_INCIDENTS] = json!(rows);
        let f = check(&doc(&v), Workflow::Auto);
        assert_eq!(f.len(), 1);
        assert!(
            f[0].message.starts_with("5 openqa_overview rows"),
            "{}",
            f[0].message
        );
        assert!(
            f[0].message.ends_with("single_incidents/2, …"),
            "{}",
            f[0].message
        );
    }

    #[test]
    fn a_finding_serialises_with_its_codes_severity() {
        let f = check(&doc(&value(MAXIMAL)), Workflow::Manual);
        assert_eq!(
            serde_json::to_value(&f[0]).unwrap(),
            json!({
                "code": "contradiction",
                "severity": "error",
                "pointer": "/testing/regression/verdict",
                "message": "regression is FAILED while the report verdict is PASSED",
            })
        );
    }

    #[test]
    fn an_empty_testing_object_is_missing_its_sections() {
        let mut v = finished_manual();
        v["testing"] = json!({});
        assert!(has(
            &v,
            Workflow::Manual,
            FindingCode::MissingSection,
            "/testing/install"
        ));
    }

    #[test]
    fn a_passed_verdict_over_a_failed_part_is_a_contradiction() {
        let v = value(MAXIMAL);
        assert!(has(
            &v,
            Workflow::Manual,
            FindingCode::Contradiction,
            "/testing/regression/verdict"
        ));
        let mut v = finished_manual();
        v["testing"]["install"]["verdict"] = json!("FAILED");
        assert!(has(
            &v,
            Workflow::Manual,
            FindingCode::Contradiction,
            "/testing/install/verdict"
        ));
        v["verdict"] = json!("FAILED");
        assert!(
            !findings(&v, Workflow::Manual)
                .iter()
                .any(|(c, _)| *c == FindingCode::Contradiction)
        );
    }

    #[test]
    fn a_failed_report_needs_a_reason() {
        let mut v = finished_manual();
        v["verdict"] = json!("FAILED");
        assert!(!has(
            &v,
            Workflow::Manual,
            FindingCode::RejectReason,
            "/comment"
        ));
        v["comment"] = json!("  ");
        assert!(has(
            &v,
            Workflow::Manual,
            FindingCode::RejectReason,
            "/comment"
        ));
        v["comment"] = Value::Null;
        assert!(has(
            &v,
            Workflow::Manual,
            FindingCode::RejectReason,
            "/comment"
        ));
    }

    #[test]
    fn an_install_row_that_shows_no_update_is_a_warning() {
        let row = "/testing/install/checks/0";
        let base = finished_manual();
        assert!(!has(&base, Workflow::Manual, FindingCode::InstallRow, row));
        let cases: [(&str, Value); 5] = [
            ("verdict", json!({"verdict": null})),
            ("failed", json!({"verdict": "FAILED"})),
            (
                "unchanged",
                json!({"after": {"examplepkg": "1.2.2-1.1.x86_64"}}),
            ),
            ("empty", json!({"before": {}, "after": {}})),
            (
                "removed",
                json!({"after": {"examplepkg-devel": "1.2.3-1.1.x86_64"}}),
            ),
        ];
        for (name, patch) in cases {
            let mut v = base.clone();
            for (k, val) in patch.as_object().unwrap() {
                v["testing"]["install"]["checks"][0][k] = val.clone();
            }
            assert!(
                has(&v, Workflow::Manual, FindingCode::InstallRow, row),
                "{name}"
            );
        }
    }

    #[test]
    fn an_install_row_message_names_the_refhost_and_the_reason() {
        let mut v = finished_manual();
        v["testing"]["install"]["checks"][0]["after"] = json!({});
        let f = check(&doc(&v), Workflow::Manual);
        assert_eq!(
            f[0].message,
            "host-x86-1.suse.de: package examplepkg is missing after the update"
        );
        assert_eq!(f[0].severity(), FindingSeverity::Warning);
    }

    #[test]
    fn a_regression_comment_of_only_the_export_block_is_a_warning() {
        let pointer = "/testing/regression/comment";
        let mut v = finished_kernel();
        assert!(!has(&v, Workflow::Kernel, FindingCode::ExportOnly, pointer));
        v["testing"]["regression"]["comment"] = json!(format!("\n{}\n", block("ltp: passed")));
        assert!(has(&v, Workflow::Kernel, FindingCode::ExportOnly, pointer));
        v["testing"]["regression"]["comment"] =
            json!(format!("{}\nchecked by hand", block("ltp: passed")));
        assert!(!has(&v, Workflow::Kernel, FindingCode::ExportOnly, pointer));
    }

    #[test]
    fn a_passed_report_over_a_running_overview_row_is_a_warning() {
        let mut v = finished_auto(MAINTENANCE_OPENQA_L3);
        v["testing"]["openqa"][OPENQA_SINGLE_INCIDENTS] = json!([
            {"version": "12-SP5", "status": "passed"},
            {"version": "12", "status": OPENQA_ROW_RUNNING},
        ]);
        v["testing"]["openqa"][OPENQA_AGGREGATED_UPDATES] = json!([
            {"group": "core", "versions": [{"version": "12", "status": OPENQA_ROW_RUNNING}]},
        ]);
        let running: Vec<Finding> = check(&doc(&v), Workflow::Auto)
            .into_iter()
            .filter(|f| f.code == FindingCode::OpenqaRunning)
            .collect();
        assert_eq!(running.len(), 1, "one finding however many rows run");
        assert_eq!(running[0].pointer, "/testing/openqa/single_incidents/1");
        assert_eq!(
            running[0].message,
            "2 openqa_overview rows were still running at the last export, but the report \
             verdict is PASSED: /testing/openqa/single_incidents/1, \
             /testing/openqa/aggregated_updates/0/versions/0"
        );
        v["verdict"] = json!("FAILED");
        v["comment"] = json!("openQA still running");
        assert!(
            !findings(&v, Workflow::Auto)
                .iter()
                .any(|(c, _)| *c == FindingCode::OpenqaRunning)
        );
    }

    #[test]
    fn recorded_install_checks_without_a_log_are_a_warning() {
        let manual = doc(&finished_manual());
        assert_eq!(
            install_log_finding(&manual, false).map(|f| (f.code, f.pointer)),
            Some((
                FindingCode::NoInstallLog,
                "/testing/install/checks".to_owned()
            ))
        );
        assert_eq!(install_log_finding(&manual, true), None);
        let mut v = finished_manual();
        v["testing"]["install"]["checks"] = json!([]);
        assert_eq!(install_log_finding(&doc(&v), false), None);
        assert_eq!(install_log_finding(&doc(&finished_kernel()), false), None);
    }

    const STAND_IN: &str = "stand-in.suse.de";

    /// The hosts `host_unaccounted_findings` warns about among `logged`.
    fn unaccounted(v: &Value, logged: &[&str]) -> Vec<String> {
        host_unaccounted_findings(&doc(v), logged)
            .into_iter()
            .map(|f| {
                assert_eq!(
                    (f.code, f.pointer.as_str()),
                    (FindingCode::HostUnaccounted, "/testing/install/checks")
                );
                f.message
            })
            .collect()
    }

    fn warns_about(host: &str) -> String {
        format!(
            "{host}: commit uploads its install log, but no testing.install.checks row and no \
             tester-written field names the host; add its row, or say in a comment what it was \
             used for"
        )
    }

    /// Mutation caught: no finding at all (the stub), or one per row-less
    /// host whatever the fields say.
    #[test]
    fn a_logged_host_nothing_names_is_unaccounted() {
        let v = value(MAXIMAL);
        assert_eq!(unaccounted(&v, &[STAND_IN]), [warns_about(STAND_IN)]);
    }

    /// A row names its host in full or short, in any case. Mutation caught:
    /// ignoring the rows, or comparing them byte for byte.
    #[test]
    fn a_host_with_a_check_row_is_accounted() {
        let mut v = value(MAXIMAL);
        v["testing"]["install"]["comment"] = json!("all fine");
        for logged in ["host-x86-1.suse.de", "host-x86-1", "HOST-X86-1.suse.de"] {
            assert_eq!(unaccounted(&v, &[logged]), Vec::<String>::new(), "{logged}");
        }
    }

    /// Each kind of tester-written text accounts for the host, by its full
    /// or its short name. Mutation caught: reading no field, or only some.
    #[test]
    fn a_host_named_only_in_a_tester_field_is_accounted() {
        type Place = fn(&mut Value, &str);
        let places: [(&str, Place); 5] = [
            ("top comment", |v, t| v["comment"] = json!(t)),
            ("install comment", |v, t| {
                v["testing"]["install"]["comment"] = json!(t);
            }),
            ("regression comment", |v, t| {
                v["testing"]["regression"]["comment"] = json!(t);
            }),
            ("issue comment", |v, t| {
                v["issues"]["bsc#1234567"]["comment"] = json!(t);
            }),
            ("filed issue title", |v, t| {
                v["issues"]["bsc#1234567"]["title"] = json!(t);
            }),
        ];
        for (name, place) in places {
            for text in [
                "re-tested on stand-in.suse.de.",
                "stand-in: used for the rollback",
                "(STAND-IN.suse.de) ok",
            ] {
                let mut v = value(MAXIMAL);
                place(&mut v, text);
                assert_eq!(
                    unaccounted(&v, &[STAND_IN]),
                    Vec::<String>::new(),
                    "{name}: {text}"
                );
            }
        }
    }

    /// Text the pipeline writes is not the tester's account of the host.
    /// Mutation caught: reading every string of the document.
    #[test]
    fn a_host_named_only_in_a_pipeline_field_is_unaccounted() {
        let mut v = value(MAXIMAL);
        let issue = v["issues"]["bsc#1234567"].as_object_mut().unwrap();
        issue.remove("new");
        issue.insert("title".to_owned(), json!("crash on stand-in.suse.de"));
        assert_eq!(unaccounted(&v, &[STAND_IN]), [warns_about(STAND_IN)]);
    }

    /// A host name inside a longer word is not the host. Mutation caught: a
    /// substring match.
    #[test]
    fn a_host_inside_another_word_is_not_named() {
        for text in [
            "re-tested on stand-in-2.suse.de",
            "xstand-in.suse.de",
            "stand-in_old",
            "stand-ins",
        ] {
            let mut v = value(MAXIMAL);
            v["comment"] = json!(text);
            assert_eq!(
                unaccounted(&v, &[STAND_IN]),
                [warns_about(STAND_IN)],
                "{text}"
            );
        }
    }

    #[test]
    fn errors_come_before_warnings() {
        let f = check(&doc(&value(MAXIMAL)), Workflow::Manual);
        let first_warning = f
            .iter()
            .position(|f| f.severity() == FindingSeverity::Warning)
            .unwrap();
        assert!(
            f[..first_warning]
                .iter()
                .all(|f| f.severity() == FindingSeverity::Error)
        );
        assert!(
            f[first_warning..]
                .iter()
                .all(|f| f.severity() == FindingSeverity::Warning)
        );
        assert!(first_warning > 0);
    }

    #[test]
    fn the_tally_counts_by_severity_and_agrees_in_number() {
        let f = check(&doc(&value(MAXIMAL)), Workflow::Manual);
        let tally = Tally::of(&f);
        assert_eq!(
            tally,
            Tally {
                errors: 1,
                warnings: 1,
                notes: 0
            }
        );
        assert_eq!(tally.to_string(), "1 error, 1 warning");
        assert_eq!(
            Tally {
                errors: 0,
                warnings: 2,
                notes: 0
            }
            .to_string(),
            "0 errors, 2 warnings"
        );
        let notes = |notes| Tally {
            errors: 0,
            warnings: 0,
            notes,
        };
        assert_eq!(notes(1).to_string(), "0 errors, 0 warnings, 1 note");
        assert_eq!(notes(2).to_string(), "0 errors, 0 warnings, 2 notes");
    }

    #[test]
    fn each_code_has_its_severity_and_spelling() {
        for code in FindingCode::ALL {
            assert_eq!(
                serde_json::to_value(code).unwrap(),
                json!(code.as_str()),
                "{code}"
            );
        }
        let errors: Vec<&str> = FindingCode::ALL
            .into_iter()
            .filter(|c| c.severity() == FindingSeverity::Error)
            .map(FindingCode::as_str)
            .collect();
        assert_eq!(
            errors,
            [
                "unanswered",
                "missing-section",
                "contradiction",
                "reject-reason",
                "log-mismatch",
                "file-mismatch",
                "unreferenced-evidence",
                "reproducer-unshown",
                "rollback-incomplete",
                "control-character"
            ]
        );
        let notes: Vec<&str> = FindingCode::ALL
            .into_iter()
            .filter(|c| c.severity() == FindingSeverity::Note)
            .map(FindingCode::as_str)
            .collect();
        assert_eq!(notes, ["slot-gap-accepted"]);
        assert!(FindingCode::ALL.contains(&FindingCode::ReproducerName));
        assert_eq!(
            FindingCode::ReproducerName.severity(),
            FindingSeverity::Warning
        );
        assert_eq!(FindingCode::ReproducerName.as_str(), "reproducer-name");
        assert_eq!(
            FindingCode::ArchNotInTemplate.severity(),
            FindingSeverity::Warning
        );
        assert_eq!(
            FindingCode::ArchNotInTemplate.as_str(),
            "arch-not-in-template"
        );
        assert_eq!(
            FindingCode::PipelineControlCharacter.severity(),
            FindingSeverity::Warning
        );
        assert_eq!(
            FindingCode::PipelineControlCharacter.as_str(),
            "pipeline-control-character"
        );
        assert_eq!(
            FindingCode::StatisticsMalformed.severity(),
            FindingSeverity::Warning
        );
        assert_eq!(
            FindingCode::StatisticsMalformed.as_str(),
            "statistics-malformed"
        );
    }
    #[test]
    fn a_control_in_tester_text_is_an_error_and_in_pipeline_text_a_warning() {
        let nul = char::from_u32(0).unwrap();
        let esc = char::from_u32(0x1b).unwrap();
        let mut v = value(MAINTENANCE_OBS);
        v["comment"] = json!(format!("ok{nul}"));
        v["issues"]["bnc#1276308"]["title"] = json!(format!("t{esc}"));
        v["update"]["packager"] = json!(format!("p{nul}"));
        let got: Vec<Finding> = check(&doc(&v), Workflow::Auto)
            .into_iter()
            .filter(|f| {
                matches!(
                    f.code,
                    FindingCode::ControlCharacter | FindingCode::PipelineControlCharacter
                )
            })
            .collect();
        let pairs: Vec<(&str, &str)> = got
            .iter()
            .map(|f| (f.code.as_str(), f.pointer.as_str()))
            .collect();
        assert_eq!(
            pairs,
            [
                ("control-character", "/comment"),
                ("pipeline-control-character", "/issues/bnc#1276308/title"),
                ("pipeline-control-character", "/update/packager"),
            ]
        );
        assert!(
            got[0].message.starts_with("line 1: U+0000"),
            "{}",
            got[0].message
        );
        assert!(got[0].message.contains("`edit`"), "{}", got[0].message);
        assert!(
            got[2]
                .message
                .ends_with("mtui cannot change this field, so report it to TeReGen"),
            "{}",
            got[2].message
        );
    }

    #[test]
    fn a_filed_bugs_control_is_one_finding_under_new_issues() {
        let nul = char::from_u32(0).unwrap();
        let mut v = value(MAINTENANCE_NEW_ISSUES);
        v["issues"]["bsc#999"]["comment"] = json!(format!("seen{nul}"));
        v["new_issues"][0]["comment"] = json!(format!("seen{nul}"));
        let parsed = doc(&v);
        let raw = serde_json::to_value(&parsed).unwrap();
        assert_eq!(
            raw["issues"]["bsc#999"]["comment"],
            json!(format!("seen{nul}"))
        );
        assert_eq!(raw["new_issues"][0]["comment"], json!(format!("seen{nul}")));
        let all = check(&parsed, Workflow::Auto);
        let got: Vec<&Finding> = all
            .iter()
            .filter(|f| f.code == FindingCode::ControlCharacter)
            .collect();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].pointer, "/new_issues/0/comment");
        assert_eq!(got[0].severity(), FindingSeverity::Error);
    }

    /// `testing` and `testing.openqa` keep unknown keys in the typed document,
    /// so their controls are judged; a key only the upload graft keeps is not.
    #[test]
    fn a_control_in_a_kept_unknown_key_is_judged_and_in_a_grafted_one_is_not() {
        let nul = char::from_u32(0).unwrap();
        let mut v = value(MAXIMAL);
        v["testing"]["an_unknown_testing_key"] = json!(format!("t{nul}"));
        v["testing"]["openqa"]["an_unknown_openqa_key"] = json!(format!("o{nul}"));
        v["update"]["an_unknown_update_key"] = json!(format!("u{nul}"));
        let raw = v.to_string();
        let parsed = super::super::parse_and_log_dropped_keys(&raw).unwrap();
        assert_eq!(
            super::super::Unmodelled::of(&raw, &parsed).pointers(),
            ["/update/an_unknown_update_key"]
        );
        let got: Vec<(FindingCode, String)> = check(&parsed, Workflow::Manual)
            .into_iter()
            .filter(|f| {
                matches!(
                    f.code,
                    FindingCode::ControlCharacter | FindingCode::PipelineControlCharacter
                )
            })
            .map(|f| (f.code, f.pointer))
            .collect();
        assert_eq!(
            got,
            [
                (
                    FindingCode::ControlCharacter,
                    "/testing/an_unknown_testing_key".to_owned()
                ),
                (
                    FindingCode::ControlCharacter,
                    "/testing/openqa/an_unknown_openqa_key".to_owned()
                ),
            ]
        );
    }
}
