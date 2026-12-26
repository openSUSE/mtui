//! The `report_check` command: what the report document still owes.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use clap::{Arg, ArgAction, ArgMatches};
use mtui_datasources::teregen::{
    ArtifactEntry, ArtifactOrigin, DocumentFetch, TeregenV2, TeregenV2Error, UPLOADS_DIR,
};
use mtui_testreport::{CollectError, install_log_names, is_install_log_name};
use mtui_types::Workflow;
use mtui_types::hostlog::{Build, HostLog};
use mtui_types::report_document::check::{
    Finding, FindingCode, Tally, check, host_unaccounted_findings, install_log_finding,
};
use mtui_types::report_document::lint::{
    FileBlock, LintPolicy, QuotedBlock, Seal, file_blocks, leftover_file, leftover_quote_findings,
    lint, marked_file, quoted_blocks, same_host,
};
use mtui_types::report_document::statistics::{Dropped, DroppedKind};
use mtui_types::report_document::{IssueStatus, ReportDocument, Verdict, control};
use serde::Serialize;
use thiserror::Error;
use tokio_util::sync::CancellationToken;

use super::gap_reasons::{GapReasons, Probe, check_gaps};
use super::report_artifact_put::{
    NameFault, REPRODUCER_PREFIX, STANDARD, attached_names, local_reproducers, not_an_issue,
    report_bug_ids, reproducer_basename, stored_name_fault,
};
use super::support::{
    Connector, complete_with_templates, json_pin, one_line, require_update, session_http,
    ssh_target,
};
use crate::command::{Command, OneTemplate, Scope};
use crate::commands::open_groups;
use crate::error::{CommandError, CommandResult};
use crate::log_ref::{Quote, compare_quote};
use crate::session::{ReportAccess, Session};

/// The most findings listed; the counts always cover all of them.
const MAX_LISTED: usize = 50;
/// The longest message printed, in characters.
const MESSAGE_LIMIT: usize = 300;

/// Lists what the report document still owes: unanswered fields, missing
/// sections, contradicting verdicts (errors) and rows only the tester can
/// explain (warnings). Reads the loaded document, or with `--source server`
/// TeReGen's stored copy, the one `approve` reads. Fails, after printing the
/// whole report, when the copy owes an error; warnings and notes alone pass.
pub struct ReportCheck;

/// Which copy of the document is checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Source {
    Local,
    Server,
}

impl Source {
    fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Server => "server",
        }
    }
}

/// Why `report_check` could not run. Each `Display` is one printable line.
#[derive(Debug, Error)]
pub enum ReportCheckError {
    /// TeReGen's copy of the document could not be read.
    #[error("cannot read the report document from TeReGen: {}", clean(.0))]
    Document(#[source] TeregenV2Error),
    /// TeReGen answered `304` to a request that named no `ETag`.
    #[error(
        "cannot read the report document from TeReGen: the server answered 304 to an \
         unconditional request"
    )]
    NotModified,
    /// TeReGen's artifact listing could not be read.
    #[error("cannot list the report's artifacts on TeReGen: {}", clean(.0))]
    Artifacts(#[source] TeregenV2Error),
    /// The local install logs directory could not be read.
    #[error("cannot look for install logs: {}", clean(.0))]
    InstallLogs(#[source] CollectError),
    /// The loaded report has no working directory to look in.
    #[error("cannot look for install logs: the report has no working directory")]
    NoWorkingDirectory,
    /// The loaded template's command protocol could not be read.
    #[error("cannot read the command protocol: the template is {0}")]
    Protocol(ReportAccess),
    /// The local `results/` directory could not be read for reproducers.
    #[error("cannot look for attached reproducers: {}", clean(.0))]
    Reproducers(#[source] std::io::Error),
}

/// Why quoted blocks were not compared with the command protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
enum NotCompared {
    /// On the server copy, they carry no seal.
    ServerCopy,
    /// Their hosts have no command log, live or kept.
    NoSessionLog,
    /// No block of the host matches its log.
    OtherSession,
    /// Their hosts are not hosts of the loaded template.
    UnknownHost,
}

impl NotCompared {
    const fn why(self) -> &'static str {
        match self {
            Self::ServerCopy => {
                "they carry no seal (written by an older mtui, or typed), so the server copy \
                 cannot tell them from what ran"
            }
            Self::NoSessionLog => {
                "their hosts have no command log, in this session or kept from an earlier one, \
                 so what ran is unknown"
            }
            Self::OtherSession => {
                "none of the host's logs, this session's or kept ones, holds these entries"
            }
            Self::UnknownHost => "their hosts are unknown to this template",
        }
    }

    /// The `log-unverified` message for `host`'s `n` blocks not compared.
    fn finding(self, host: &str, n: usize) -> String {
        match self {
            Self::ServerCopy => format!(
                "{host}: {n} quoted block(s) carry no seal (written by an older mtui, or typed), \
                 so the server copy cannot tell them from what ran; check --source local where \
                 they were run"
            ),
            Self::NoSessionLog => format!(
                "{host}: the host has no command log, in this session or kept from an earlier \
                 one, so its {n} quoted block(s) cannot be compared with what ran"
            ),
            Self::OtherSession => format!(
                "{host}: none of the host's logs, this session's or kept ones, holds any of its \
                 {n} quoted block(s), so they cannot be compared with what ran"
            ),
            Self::UnknownHost => format!(
                "{host}: the host is unknown to this template (never attached, no kept \
                 log), so its {n} quoted block(s) cannot be compared with what ran"
            ),
        }
    }
}

/// The blocks a log reference wrote, how many carry an intact seal, and how
/// many were compared with the protocol entry they name (on the server copy,
/// with their seal).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
struct LogBlocks {
    quoted: usize,
    sealed: usize,
    compared: usize,
    /// Of `compared`, the blocks matched in a log kept from an earlier host
    /// generation or session.
    from_kept: usize,
    not_compared: usize,
    reasons: BTreeSet<NotCompared>,
}

impl LogBlocks {
    fn skip(&mut self, n: usize, reason: NotCompared) {
        self.not_compared += n;
        self.reasons.insert(reason);
    }
}

fn clean(e: &dyn Display) -> String {
    one_line(&e.to_string(), None)
}

/// The `--json` document, summary first.
#[derive(Debug, Serialize)]
struct Outcome {
    ok: bool,
    #[serde(flatten)]
    tally: Tally,
    id: String,
    source: Source,
    workflow: &'static str,
    verdict: Option<Verdict>,
    etag: Option<String>,
    dirty: bool,
    log_blocks: LogBlocks,
    gap_reasons: GapReasons,
    not_evaluated: Vec<FindingCode>,
    listed: usize,
    omitted: Tally,
    findings: Vec<Finding>,
}

#[async_trait]
impl Command for ReportCheck {
    fn name(&self) -> &'static str {
        "report_check"
    }

    fn about(&self) -> Option<&'static str> {
        Some("Lists what the report document still owes before it can be approved.")
    }

    fn scope(&self) -> Scope {
        Scope::Fanout
    }

    fn one_template(&self, args: &ArgMatches) -> Option<OneTemplate> {
        json_pin(args)
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        cmd.arg(
            Arg::new("source")
                .long("source")
                .value_name("SOURCE")
                .value_parser(["local", "server"])
                .default_value("local")
                .help(
                    "local: the loaded document, uncommitted edits included; server: the copy \
                     TeReGen stores, which approve reads (an unauthenticated read; a failed \
                     read fails the command)",
                ),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help(
                    "print one JSON object {ok, errors, warnings, notes, id, source, workflow, \
                     verdict, etag, dirty, log_blocks: {quoted, sealed, compared, \
                     from_kept, not_compared, reasons}, gap_reasons: {stated, checked, not_checked: \
                     [{slot, why}]}, not_evaluated: [code], listed, omitted: {errors, warnings, notes}, findings: [{code, \
                     severity, pointer, message}]} for one template, at most 50 findings \
                     listed, errors first: with --json the command never fans out, so \
                     --all-templates is refused and, with several templates loaded, -T picks \
                     one",
                ),
        )
    }

    fn complete(&self, session: &Session, text: &str, line: &str) -> Vec<String> {
        complete_with_templates(
            session,
            &[&["--source"], &["--json"]],
            vec!["local".to_owned(), "server".to_owned()],
            line,
            text,
        )
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        self.call_with(session, args, ssh_target).await
    }
}

impl ReportCheck {
    /// [`Command::call`] with the gap-reason probe's [`Connector`] injected.
    async fn call_with(
        &self,
        session: &mut Session,
        args: &ArgMatches,
        connect: Connector,
    ) -> CommandResult {
        let rrid = require_update(session)?;
        let source = match args.get_one::<String>("source").map(String::as_str) {
            Some("server") => Source::Server,
            _ => Source::Local,
        };
        let workflow = session.metadata().workflow();
        let base = session.metadata().base();
        let local = base.document.as_ref().ok_or(CommandError::NoDocument)?;
        let dirty = base.document_dirty;
        let outcome = match source {
            Source::Local => {
                let (mut findings, blocks) = local_check(session, local)?;
                let (stale, gaps) = check_gaps(&Probe::of(session, connect), local).await?;
                findings.extend(stale);
                // A dirty copy is no longer the content that ETag names.
                let etag = base.document_etag.clone().filter(|_| !dirty);
                let mut checked = outcome(local, source, workflow, (etag, dirty), blocks, findings);
                checked.gap_reasons = gaps;
                checked
            }
            Source::Server => {
                let v2 =
                    TeregenV2::with_client(session_http(session)?, &session.config.teregen_api_v2);
                let (doc, etag, findings) = server_findings(
                    &session.cancel_token(),
                    &v2,
                    &rrid.to_string(),
                    workflow,
                    local,
                    lint_policy(session),
                )
                .await?;
                let (unsealed, blocks) = server_blocks(&doc);
                let (stale, gaps) = check_gaps(&Probe::of(session, connect), &doc).await?;
                let findings = findings.into_iter().chain(unsealed).chain(stale).collect();
                let mut checked = outcome(&doc, source, workflow, (etag, dirty), blocks, findings);
                checked.gap_reasons = gaps;
                // The host logs `commit` uploads are only on this machine.
                if workflow == Workflow::Manual {
                    checked.not_evaluated.push(FindingCode::HostUnaccounted);
                }
                checked
            }
        };
        if args.get_flag("json") {
            let json = serde_json::to_string(&outcome).expect("the outcome serialises");
            session.display.println(&json);
        } else {
            let reviews = session
                .metadata()
                .base()
                .review_snapshot
                .as_ref()
                .map(|r| (open_groups::summary(&r.overview), r.at.elapsed()));
            for line in text_lines(&outcome, reviews) {
                session.display.println(&line);
            }
        }
        // Plural whatever the count, like `commit`'s line: one pattern to match.
        match outcome.tally.errors {
            0 => Ok(()),
            n => Err(CommandError::Other(format!(
                "report_check: the copy checked owes {n} errors"
            ))),
        }
    }
}

/// Whether the no-install-log warning needs a look for logs.
fn needs_install_log(doc: &ReportDocument) -> bool {
    doc.testing
        .install
        .as_ref()
        .is_some_and(|i| !i.checks.is_empty())
}

/// Reads TeReGen's copy, then its artifact list once; `loaded` is the
/// session's copy, which may hold issues not committed yet.
async fn server_findings(
    cancel: &CancellationToken,
    v2: &TeregenV2,
    rrid: &str,
    workflow: Workflow,
    loaded: &ReportDocument,
    mut policy: LintPolicy,
) -> Result<(ReportDocument, Option<String>, Vec<Finding>), CommandError> {
    if cancel.is_cancelled() {
        return Err(CommandError::Cancelled(
            "report_check stopped before the document was read".to_owned(),
        ));
    }
    let (doc, raw, etag) = match v2
        .fetch_document(rrid, None)
        .await
        .map_err(ReportCheckError::Document)?
    {
        DocumentFetch::Fresh {
            document,
            raw,
            etag,
        } => (*document, raw, etag),
        DocumentFetch::NotModified => return Err(ReportCheckError::NotModified.into()),
    };
    if cancel.is_cancelled() {
        return Err(CommandError::Cancelled(
            "report_check stopped before the artifacts were listed; nothing was reported"
                .to_owned(),
        ));
    }
    let entries = v2
        .list_artifacts(rrid)
        .await
        .map_err(ReportCheckError::Artifacts)?;
    let mut findings = check(&doc, workflow);
    if needs_install_log(&doc) {
        findings.extend(install_log_finding(&doc, server_has_install_log(&entries)));
    }
    let stored = server_reproducers(&entries);
    policy.attached = attached_names(stored.iter().map(String::as_str));
    findings.extend(lint(&doc, &policy));
    findings.extend(reproducer_name_findings(&doc, loaded, &stored));
    findings.extend(leftover_quote_findings(&doc).into_iter().map(|q| q.finding));
    findings.extend(statistics_findings(
        &mtui_testreport::read_document_statistics(&raw).1,
    ));
    Ok((doc, etag, findings))
}

/// One `statistics-malformed` warning per part of TeReGen's `statistics`
/// mtui left out of its reading; a key mtui does not model is not one.
fn statistics_findings(dropped: &[Dropped]) -> impl Iterator<Item = Finding> + '_ {
    dropped
        .iter()
        .filter(|part| part.kind == DroppedKind::Refused)
        .map(|part| {
            Finding::new(
                FindingCode::StatisticsMalformed,
                part.pointer.clone(),
                format!(
                    "{}; left out of what mtui read of TeReGen's copy",
                    part.reason
                ),
            )
        })
}

/// The server copy's quoted blocks judged by their seal alone, the lint
/// having reported each broken one: one `log-unverified` warning per host
/// for those with no seal.
fn server_blocks(doc: &ReportDocument) -> (Vec<Finding>, LogBlocks) {
    let quoted = quoted_blocks(doc);
    let mut blocks = LogBlocks {
        quoted: quoted.len(),
        ..LogBlocks::default()
    };
    let mut unsealed: BTreeMap<&str, Vec<&QuotedBlock>> = BTreeMap::new();
    for b in &quoted {
        match b.seal {
            Seal::Absent => unsealed.entry(b.host.as_str()).or_default().push(b),
            Seal::Valid => {
                blocks.sealed += 1;
                blocks.compared += 1;
            }
            Seal::Broken => blocks.compared += 1,
        }
    }
    let mut findings = Vec::new();
    for (host, mine) in unsealed {
        blocks.skip(mine.len(), NotCompared::ServerCopy);
        findings.push(Finding::new(
            FindingCode::LogUnverified,
            mine[0].pointer.clone(),
            NotCompared::ServerCopy.finding(host, mine.len()),
        ));
    }
    (findings, blocks)
}

/// Whether `finding` is a run whose source an attached reproducer can show.
fn owes_source(finding: &Finding) -> bool {
    matches!(
        finding.code,
        FindingCode::UnshownScript | FindingCode::ReproducerUnshown
    )
}

/// The stored names of the reproducers TeReGen's listing holds among the
/// tester's uploads.
fn server_reproducers(listed: &[ArtifactEntry]) -> BTreeSet<String> {
    listed
        .iter()
        .filter(|a| match a.dir.as_deref() {
            Some(dir) => dir == UPLOADS_DIR,
            None => a.origin == ArtifactOrigin::Uploaded,
        })
        .filter(|a| reproducer_basename(&a.name).is_some())
        .map(|a| a.name.clone())
        .collect()
}

/// One `reproducer-name` warning per `stored` reproducer whose name breaks
/// the standard or names a bug `doc` lacks; a bug only the `loaded` copy has
/// is cleared by committing it, not by attaching again.
fn reproducer_name_findings(
    doc: &ReportDocument,
    loaded: &ReportDocument,
    stored: &BTreeSet<String>,
) -> Vec<Finding> {
    let ids = report_bug_ids(doc);
    let loaded = report_bug_ids(loaded);
    let again = format!("attach it again as {STANDARD}");
    stored
        .iter()
        .filter_map(|name| {
            let message = match stored_name_fault(name, &ids)? {
                NameFault::Name(e) => format!("{name}: {e}; {again}"),
                NameFault::NotAnIssue(bug) if loaded.contains(&bug) => format!(
                    "{name}: {}; the loaded copy has it, so commit the report",
                    not_an_issue(&bug, &ids)
                ),
                NameFault::NotAnIssue(bug) => {
                    format!("{name}: {}; {again}", not_an_issue(&bug, &ids))
                }
            };
            Some(Finding::new(
                FindingCode::ReproducerName,
                "/issues",
                message,
            ))
        })
        .collect()
}

/// Whether TeReGen's listing holds an install log: an install-log name in
/// `install_logs/` (the pipeline's) or in `uploads/` (where `commit` sends
/// `install_logs/<host>.log`, flattened beside the `results/` files, so a
/// `.log` among those counts too). From a server that names no directory,
/// an uploaded install-log name. An attached reproducer is never one.
fn server_has_install_log(listed: &[ArtifactEntry]) -> bool {
    listed.iter().any(|a| {
        let in_place = match a.dir.as_deref() {
            Some(dir) => dir == "install_logs" || dir == UPLOADS_DIR,
            None => a.origin == ArtifactOrigin::Uploaded,
        };
        in_place && is_install_log_name(&a.name) && !a.name.starts_with(REPRODUCER_PREFIX)
    })
}

/// Every finding about `doc`, the loaded document, its install log looked for
/// in the report's install logs directory as `commit` collects it.
///
/// # Errors
///
/// [`ReportCheckError`] when it records install checks and has no working
/// directory, when it records install checks or the workflow is manual
/// and the directory cannot be read the way `commit` reads it, or when
/// `results/` cannot be read.
pub(crate) fn local_findings(
    session: &Session,
    doc: &ReportDocument,
) -> Result<Vec<Finding>, ReportCheckError> {
    local_check(session, doc).map(|(findings, _)| findings)
}

fn lint_policy(session: &Session) -> LintPolicy {
    LintPolicy {
        accepted_gap_arches: session.config.lint_accepted_gap_arches.clone(),
        ..LintPolicy::default()
    }
}

/// The loaded report's working directory, as `report_wd()` names it but never created: a check only reads.
fn report_dir(session: &Session) -> Option<&Path> {
    session
        .metadata()
        .base()
        .path
        .as_deref()
        .and_then(Path::parent)
}

/// [`lint`] of the loaded document, the copies kept in `results/` counted as
/// attached, and their `reproducer-name` warnings.
fn local_lint(session: &Session, doc: &ReportDocument) -> Result<Vec<Finding>, ReportCheckError> {
    let stored = match report_dir(session) {
        Some(wd) => local_reproducers(wd).map_err(ReportCheckError::Reproducers)?,
        None => BTreeSet::new(),
    };
    let policy = LintPolicy {
        attached: attached_names(stored.iter().map(String::as_str)),
        ..lint_policy(session)
    };
    let mut found = lint(doc, &policy);
    for finding in found.iter_mut().filter(|f| owes_source(f)) {
        finding.message.push_str(OTHER_MACHINE);
    }
    found.extend(reproducer_name_findings(doc, doc, &stored));
    Ok(found)
}

/// What a local `unshown-script` or `reproducer-unshown` finding adds: the local check is offline.
const OTHER_MACHINE: &str =
    "; an attachment stored from another machine is seen only with --source server";

/// [`local_findings`], with how the quoted blocks were compared.
fn local_check(
    session: &Session,
    doc: &ReportDocument,
) -> Result<(Vec<Finding>, LogBlocks), ReportCheckError> {
    let mut findings = check(doc, session.metadata().workflow());
    findings.extend(local_lint(session, doc)?);
    let (protocol, blocks, compared) = protocol_findings(session, doc)?;
    findings.extend(protocol);
    findings.extend(upload_findings(session, doc)?);
    findings.extend(statistics_findings(
        &session.metadata().base().statistics_dropped,
    ));
    findings.extend(
        leftover_quote_findings(doc)
            .into_iter()
            .filter(|q| !compared.iter().any(|host| same_host(host, &q.host)))
            .map(|q| q.finding),
    );
    let manual = session.metadata().workflow() == Workflow::Manual;
    if needs_install_log(doc) || manual {
        let logs = match report_dir(session) {
            Some(wd) => install_log_names(wd, &session.config.install_logs)
                .map_err(ReportCheckError::InstallLogs)?,
            None if needs_install_log(doc) => return Err(ReportCheckError::NoWorkingDirectory),
            None => Vec::new(),
        };
        if needs_install_log(doc) {
            findings.extend(install_log_finding(doc, !logs.is_empty()));
        }
        // Only the manual export names an install log `<host>.log`.
        if manual {
            let hosts: Vec<&str> = logs
                .iter()
                .filter_map(|n| n.strip_suffix(".log.gz").or_else(|| n.strip_suffix(".log")))
                .collect();
            findings.extend(host_unaccounted_findings(doc, &hosts));
        }
    }
    Ok((findings, blocks))
}

/// `file-mismatch` for each intact file block whose hash is not the one its
/// host's logs record for the upload it names, and `log-unverified` for one
/// whose upload no log records.
fn upload_findings(
    session: &Session,
    doc: &ReportDocument,
) -> Result<Vec<Finding>, ReportCheckError> {
    let files: Vec<FileBlock> = file_blocks(doc)
        .into_iter()
        .filter(|b| b.seal == Seal::Valid && b.hash_holds)
        .collect();
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let logs = match session.metadata().rrid() {
        Some(rrid) => session
            .protocol_logs(&rrid.to_string())
            .map_err(ReportCheckError::Protocol)?,
        None => Default::default(),
    };
    let mut out = Vec::new();
    for b in files {
        let gens = logs.get(&b.host).or_else(|| {
            logs.iter()
                .find(|(h, _)| same_host(h, &b.host))
                .map(|(_, g)| g)
        });
        let recorded: Vec<&str> = gens
            .into_iter()
            .flatten()
            .filter_map(|(log, _)| {
                // The block's header shows the path rendered.
                log.iter()
                    .filter_map(|e| e.upload.as_ref())
                    .filter(|u| control::render(&u.path) == b.path)
                    .nth(b.upload - 1)
            })
            .map(|u| u.sha256.as_str())
            .collect();
        let Some(first) = recorded.first() else {
            out.push(Finding::new(
                FindingCode::LogUnverified,
                b.pointer.clone(),
                format!(
                    "{} {} upload {}: none of the host's logs, this session's or kept ones, \
                     records this upload, so the block cannot be compared with what was sent",
                    b.host, b.path, b.upload
                ),
            ));
            continue;
        };
        if !recorded.contains(&b.sha256.as_str()) {
            out.push(Finding::new(
                FindingCode::FileMismatch,
                b.pointer.clone(),
                format!(
                    "{} {} upload {}: the content differs from the upload the command protocol \
                     records, sha256 {first}; quote the upload again",
                    b.host, b.path, b.upload
                ),
            ));
        }
    }
    Ok(out)
}

/// The hosts whose blocks the protocol compared.
type Compared = BTreeSet<String>;

/// Compares every quoted block with the entry it names in the host's live
/// log or, failing that, in one of its kept logs, newest first. A host with
/// no log, or whose logs match none of its blocks, is not compared and is one
/// `log-unverified` warning. A host that matches one block has every block
/// judged, a block with a broken seal aside, one no log holds against the
/// host's live log (its newest kept one when it is not attached); those hosts
/// come third.
fn protocol_findings(
    session: &Session,
    doc: &ReportDocument,
) -> Result<(Vec<Finding>, LogBlocks, Compared), ReportCheckError> {
    let quoted = quoted_blocks(doc);
    let mut blocks = LogBlocks {
        quoted: quoted.len(),
        sealed: quoted.iter().filter(|b| b.seal == Seal::Valid).count(),
        ..LogBlocks::default()
    };
    if quoted.is_empty() {
        return Ok((Vec::new(), blocks, BTreeSet::new()));
    }
    let logs = match session.metadata().rrid() {
        Some(rrid) => session
            .protocol_logs(&rrid.to_string())
            .map_err(ReportCheckError::Protocol)?,
        None => Default::default(),
    };
    let mut findings = Vec::new();
    // The build of each block that matches its entry; `None` for an unknown one
    // and for any other block.
    let mut builds: BTreeMap<&str, Vec<Option<Build>>> = BTreeMap::new();
    let mut by_host: BTreeMap<&str, Vec<&QuotedBlock>> = BTreeMap::new();
    let mut skipped: BTreeMap<(&str, NotCompared), Vec<&QuotedBlock>> = BTreeMap::new();
    let mut marked: BTreeSet<(&str, usize, *const HostLog)> = BTreeSet::new();
    let mut compared = BTreeSet::new();
    for b in &quoted {
        // The lint reported it; it is judged by its seal, as on the server copy.
        if b.seal == Seal::Broken {
            blocks.compared += 1;
            builds.entry(b.pointer.as_str()).or_default().push(None);
            continue;
        }
        let found = logs
            .get_key_value(&b.host)
            .or_else(|| logs.iter().find(|(h, _)| same_host(h, &b.host)));
        let (host, reason) = match found {
            // No host at all yet: nothing to tell a forged header from.
            None if logs.is_empty() => (b.host.as_str(), NotCompared::NoSessionLog),
            None => (b.host.as_str(), NotCompared::UnknownHost),
            Some((host, gens)) if gens.iter().all(|(log, _)| log.is_empty()) => {
                (host.as_str(), NotCompared::NoSessionLog)
            }
            Some((host, _)) => {
                by_host.entry(host).or_default().push(b);
                continue;
            }
        };
        skipped.entry((host, reason)).or_default().push(b);
    }
    for (host, mine) in by_host {
        let gens = &logs[host];
        // The first log, live before kept and newer before older, that holds
        // the block as quoted.
        let hits: Vec<_> = mine
            .iter()
            .map(|b| {
                gens.iter().find(|(log, _)| {
                    log.get(b.entry - 1).is_some_and(|e| {
                        matches!(compare_quote(&b.host, b.entry, &b.body, e), Quote::Matches)
                    })
                })
            })
            .collect();
        if hits.iter().all(Option::is_none) {
            skipped.insert((host, NotCompared::OtherSession), mine);
            continue;
        }
        blocks.compared += mine.len();
        compared.insert(host.to_owned());
        // A block no log holds is judged against the one the host quotes now.
        let (current, current_kept) = &gens[0];
        for (b, hit) in mine.into_iter().zip(hits) {
            if let Some((log, kept)) = hit {
                blocks.from_kept += usize::from(*kept);
                if marked.insert((host, b.entry, Arc::as_ptr(log))) {
                    findings.extend(mark_finding(b, log));
                    findings.extend(vacuous_finding(b, log));
                }
                let build = log.build_of(b.entry - 1);
                builds
                    .entry(b.pointer.as_str())
                    .or_default()
                    .push((build != Build::Unknown).then_some(build));
                continue;
            }
            builds.entry(b.pointer.as_str()).or_default().push(None);
            let mismatch = |why: String| {
                Finding::new(
                    FindingCode::LogMismatch,
                    b.pointer.clone(),
                    format!("{} entry {}: {why}", b.host, b.entry),
                )
            };
            let Some(entry) = current.get(b.entry - 1) else {
                findings.push(Finding::new(
                    FindingCode::LogUnverified,
                    b.pointer.clone(),
                    format!(
                        "{} entry {}: {} holds {} entries; quote the entry again from it",
                        b.host,
                        b.entry,
                        if *current_kept {
                            "the newest log kept for the host"
                        } else {
                            "the host's log in this session"
                        },
                        current.len()
                    ),
                ));
                continue;
            };
            match compare_quote(&b.host, b.entry, &b.body, entry) {
                Quote::Matches => {}
                Quote::NothingRun => findings.push(Finding::new(
                    FindingCode::LogUnverified,
                    b.pointer.clone(),
                    format!(
                        "{} entry {}: the command protocol records no command there, as a \
                         disabled host ran nothing, so no block can quote it",
                        b.host, b.entry
                    ),
                )),
                Quote::OtherCommand => findings.push(mismatch(
                    "the quoted command differs from the one the command protocol records there"
                        .to_owned(),
                )),
                Quote::Differs => findings.push(mismatch(format!(
                    "the quoted output, exit code, runtime or start time differ from the command \
                     protocol, which records exit code {}",
                    entry.exitcode
                ))),
            }
        }
    }
    for ((host, reason), mine) in skipped {
        for b in &mine {
            builds.entry(b.pointer.as_str()).or_default().push(None);
        }
        blocks.skip(mine.len(), reason);
        findings.push(Finding::new(
            FindingCode::LogUnverified,
            mine[0].pointer.clone(),
            reason.finding(host, mine.len()),
        ));
    }
    findings.extend(build_findings(doc, &builds));
    Ok((findings, blocks, compared))
}

/// How far, in seconds, a leftover check's mark time may pass the end of the
/// first install before it counts as after it: the two times are two clocks.
const MARK_CLOCK_SLACK_SECS: u64 = 60;
/// The UTC form `host_baseline_check.sh` prints its mark time in.
const UTC: &str = "%Y-%m-%dT%H:%M:%SZ";

/// `leftover-mark-after-prepare`: block `b`, matched to its entry of `log`,
/// is a leftover check whose mark was taken after the host's first `prepare`
/// or `update`. Read from the entry, as the quote may trim the mark time out.
fn mark_finding(b: &QuotedBlock, log: &HostLog) -> Option<Finding> {
    let m = b.entry - 1;
    let check = &log[m];
    if !check
        .stdout
        .lines()
        .any(|l| l.starts_with("leftover since the mark"))
    {
        return None;
    }
    let first = log.first_install()?;
    let file = leftover_file(&check.command);
    let why = match (0..m)
        .rev()
        .find(|&k| file.is_some() && marked_file(&log[k].stdout) == file)
    {
        Some(k) if k >= first.at => format!(
            "written by entry {}, after the host's first prepare or update (entry {})",
            k + 1,
            first.at + 1
        ),
        Some(_) => return None,
        None => {
            let line = check
                .stdout
                .lines()
                .find_map(|l| l.strip_prefix("mark taken "))?;
            let Some(taken) = parse_mark_time(line) else {
                if line != "unknown" {
                    tracing::debug!(host = %b.host, entry = b.entry, line, "mark time not parsed");
                }
                return None;
            };
            // The stamped entry's runtime ends the install: a mark taken
            // while it ran still predates its packages.
            let ran = log
                .get(first.at)
                .map_or(0, |e| u64::try_from(e.runtime).unwrap_or(0));
            let ended = first.when.saturating_add(ran);
            if u64::try_from(taken.timestamp()).ok()? <= ended.saturating_add(MARK_CLOCK_SLACK_SECS)
            {
                return None;
            }
            let ended = chrono::DateTime::from_timestamp(i64::try_from(ended).ok()?, 0)?;
            format!(
                "taken {}, after the host's first prepare or update (which ended {} by this \
                 machine's clock; the mark's time is the host's)",
                taken.format(UTC),
                ended.format(UTC)
            )
        }
    };
    Some(Finding::new(
        FindingCode::LeftoverMarkAfterPrepare,
        b.pointer.clone(),
        format!(
            "{} entry {}: the mark of this leftover check was {why}, so the check cannot show \
             their packages gone; show those gone with `rpm -q`",
            b.host, b.entry
        ),
    ))
}

/// `leftover-vacuous`: block `b`, matched to its entry of `log`, is a
/// leftover check whose mark was written by the entry right before it, or
/// earlier in the same command.
fn vacuous_finding(b: &QuotedBlock, log: &HostLog) -> Option<Finding> {
    let m = b.entry - 1;
    let check = &log[m];
    let file = leftover_file(&check.command)?;
    let (before, _) = check.stdout.split_once("leftover since the mark")?;
    let from = if marked_file(before) == Some(file) {
        "in the same command".to_owned()
    } else if m > 0 && marked_file(&log[m - 1].stdout) == Some(file) {
        format!("by the entry right before it ({m})")
    } else {
        return None;
    };
    Some(Finding::new(
        FindingCode::LeftoverVacuous,
        b.pointer.clone(),
        format!(
            "{} entry {}: the leftover check compares with a mark written {from}, so nothing \
             ran in between and the check shows nothing; take the mark before prepare and check \
             after the cleanup",
            b.host, b.entry
        ),
    ))
}

/// A `mark taken` time: the helper's UTC form, or any RFC 3339 time.
fn parse_mark_time(line: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::NaiveDateTime::parse_from_str(line, UTC)
        .map(|t| t.and_utc())
        .or_else(|_| chrono::DateTime::parse_from_rfc3339(line).map(|t| t.to_utc()))
        .ok()
}

/// `fix-evidence-one-build`: a `FIXED` issue whose comment quotes blocks
/// that all matched this session's protocol, none of them run on the update
/// or none on another build. A block of unknown build could be the missing
/// one, so an issue quoting one is not judged.
fn build_findings(
    doc: &ReportDocument,
    builds: &BTreeMap<&str, Vec<Option<Build>>>,
) -> Vec<Finding> {
    const WHERE: &str = "(after a host's `update` and before any `downgrade` in this session)";
    const ASK: &str = "quote the reproducer on the released build and on the update";
    let mut out = Vec::new();
    for (key, issue) in &doc.issues {
        if issue.status.0 != Some(IssueStatus::Fixed) {
            continue;
        }
        // An issue key holds no `/` or `~`, so the pointer needs no escaping.
        let pointer = format!("/issues/{key}/comment");
        let Some(Some(known)) = builds
            .get(pointer.as_str())
            .map(|seen| seen.iter().copied().collect::<Option<BTreeSet<Build>>>())
        else {
            continue;
        };
        let n = builds[pointer.as_str()].len();
        let message = if !known.contains(&Build::Update) {
            let seen: Vec<&str> = known.iter().map(|b| b.as_str()).collect();
            let noun = if seen.len() == 1 { "build" } else { "builds" };
            format!(
                "FIXED, but none of its {n} quoted block(s) ran on the update {WHERE}: they ran \
                 on the {} {noun}; {ASK}",
                seen.join(" and ")
            )
        } else if known.len() == 1 {
            format!(
                "FIXED, but all {n} of its quoted block(s) ran on the update {WHERE}, none on \
                 the released build or after a rollback; {ASK}"
            )
        } else {
            continue;
        };
        out.push(Finding::new(
            FindingCode::FixEvidenceOneBuild,
            pointer,
            message,
        ));
    }
    out
}

/// The outcome to print: every error is listed before any warning is left
/// out, at most [`MAX_LISTED`] in all.
fn outcome(
    doc: &ReportDocument,
    source: Source,
    workflow: Workflow,
    (etag, dirty): (Option<String>, bool),
    log_blocks: LogBlocks,
    mut findings: Vec<Finding>,
) -> Outcome {
    // A section can hold many malformed values, and only the first rows are listed.
    findings.sort_by_key(|f| (f.severity(), f.code == FindingCode::StatisticsMalformed));
    let tally = Tally::of(&findings);
    let findings: Vec<Finding> = findings
        .into_iter()
        .take(MAX_LISTED)
        .map(|f| Finding {
            pointer: one_line(&f.pointer, Some(MESSAGE_LIMIT)),
            message: one_line(&f.message, Some(MESSAGE_LIMIT)),
            ..f
        })
        .collect();
    let shown = Tally::of(&findings);
    Outcome {
        ok: tally.errors == 0,
        tally,
        id: one_line(&doc.id, Some(MESSAGE_LIMIT)),
        source,
        workflow: workflow.as_str(),
        verdict: doc.verdict.0,
        etag: etag.map(|e| one_line(&e, Some(MESSAGE_LIMIT))),
        dirty,
        log_blocks,
        gap_reasons: GapReasons::default(),
        not_evaluated: Vec::new(),
        listed: findings.len(),
        omitted: Tally {
            errors: tally.errors - shown.errors,
            warnings: tally.warnings - shown.warnings,
            notes: tally.notes - shown.notes,
        },
        findings,
    }
}

/// `3 min ago`, or `<1 min ago` under a minute.
pub(crate) fn ago(age: Duration) -> String {
    match age.as_secs() / 60 {
        0 => "<1 min ago".to_owned(),
        n => format!("{n} min ago"),
    }
}

/// The summary, the session's last OBS review read with its age, then one
/// line per listed finding, then what was left out.
fn text_lines(o: &Outcome, reviews: Option<(String, Duration)>) -> Vec<String> {
    let verdict = if o.ok { "ok" } else { "not ok" };
    let mut lines = vec![format!(
        "report_check ({} copy, {} workflow): {} — {verdict}",
        o.source.as_str(),
        o.workflow,
        o.tally
    )];
    if let Some((summary, age)) = reviews {
        lines.push(format!(
            "note: open QAM reviews (read {}): {summary}",
            ago(age)
        ));
    }
    if !o.log_blocks.reasons.is_empty() {
        let why: Vec<&str> = o.log_blocks.reasons.iter().map(|r| r.why()).collect();
        let why = why.join("; ");
        lines.push(format!(
            "note: {} of {} log-referenced blocks not compared with the command protocol: {why}",
            o.log_blocks.not_compared, o.log_blocks.quoted
        ));
    }
    if let Some(note) = o.gap_reasons.note() {
        lines.push(note);
    }
    if o.source == Source::Server && o.dirty {
        lines.push(
            "note: the loaded document has edits not yet committed; the server copy checked \
             here lacks them"
                .to_owned(),
        );
    }
    for code in &o.not_evaluated {
        lines.push(format!(
            "note: {code} not evaluated: the install logs commit uploads are read from the local \
             report directory only; run report_check without --source server"
        ));
    }
    for f in &o.findings {
        lines.push(format!(
            "{} {} {}: {}",
            f.severity(),
            f.code,
            f.pointer,
            f.message
        ));
    }
    if o.omitted != Tally::default() {
        lines.push(format!("… not listed: {}", o.omitted));
    }
    lines
}

#[cfg(test)]
mod tests {
    use mtui_types::fixtures::{MAINTENANCE_OBS, MAXIMAL};
    use mtui_types::hostlog::{Build, CommandLog};
    use serde_json::{Value, json};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::commands::testkit::{Buffer, matches, session_with_hosts};

    const RRID: &str = "SUSE:Maintenance:99999:999999";

    fn parse(raw: &str) -> ReportDocument {
        raw.parse().unwrap()
    }

    const HOST: &str = "host-x86-1.suse.de";

    /// A block as `{{log:HOST:n}}` expands `entry`.
    fn quoted(n: usize, entry: &CommandLog) -> String {
        let footer = format!(
            "[exit code {}, runtime {} s]",
            entry.exitcode, entry.runtime
        );
        format!(
            "```text\n{HOST} (log:{HOST}:{n})\n$ {}\n{}{footer}\n```",
            entry.command, entry.stdout
        )
    }

    /// [`quoted`] as this mtui writes it, sealed.
    fn sealed_quoted(n: usize, entry: &CommandLog) -> String {
        let body = quoted(n, entry);
        let body = body
            .strip_prefix("```text\n")
            .and_then(|b| b.strip_suffix("```"))
            .unwrap();
        format!(
            "```text\n{}```",
            mtui_types::report_document::lint::sealed(body)
        )
    }

    /// [`finished_manual`] with its blocks sealed, as this mtui writes them.
    fn sealed_manual() -> Value {
        let ran = protocol();
        with_regression(|t| {
            (0..ran.len()).fold(t.to_owned(), |t, i| {
                t.replacen(&quoted(i + 1, &ran[i]), &sealed_quoted(i + 1, &ran[i]), 1)
            })
        })
    }

    /// The protocol the finished manual report quotes, entries 1 to 4.
    fn protocol() -> Vec<CommandLog> {
        vec![
            CommandLog::new(
                "zypper -n in -C --force-resolution --oldpackage -y examplepkg=1.2.2-1.1",
                "done\n",
                "",
                0,
                2,
            ),
            CommandLog::new("zypper -n rm examplepkg-devel", "removed\n", "", 0, 1),
            CommandLog::new(
                "rpm -q examplepkg",
                "examplepkg-1.2.2-1.1.x86_64\n",
                "",
                0,
                1,
            ),
            CommandLog::new("systemctl --failed", "1\n2\n3\n4\n", "", 0, 1),
        ]
    }

    /// The maximal fixture with its failed row dropped, its regression
    /// passed with the host's rollback, cleanup, the version it left and
    /// health check quoted, and its other slot a stated gap: a finished
    /// manual report.
    fn finished_manual() -> Value {
        let mut v: Value = serde_json::from_str(MAXIMAL).unwrap();
        v["testing"]["install"]["checks"]
            .as_array_mut()
            .unwrap()
            .truncate(1);
        v["testing"]["install"]["comment"] = json!(
            "host-x86-1: ok\n\nNot on host: SLES 15-SP6 aarch64 — no reference host; cover: none"
        );
        let blocks: Vec<String> = protocol()
            .iter()
            .enumerate()
            .map(|(i, e)| quoted(i + 1, e))
            .collect();
        v["testing"]["regression"] = json!({
            "verdict": "PASSED",
            "comment": format!("Exercised examplepkg.\n\n{}\n", blocks.join("\n\n")),
        });
        v
    }

    /// The maintenance fixture with every owed answer filled.
    fn answered() -> Value {
        let mut v: Value = serde_json::from_str(MAINTENANCE_OBS).unwrap();
        v["verdict"] = json!("PASSED");
        let issue = &mut v["issues"]["bnc#1276308"];
        issue["reproducer"] = json!(false);
        issue["status"] = json!("NOT_REPRODUCIBLE");
        issue["comment"] = json!("checked the changelog");
        v["review"]["source"]["untracked_changes"] = json!(false);
        v["review"]["source"]["comment"] = json!("diff reviewed");
        v["review"]["build_log"]["test_suite_sufficient"] = json!(false);
        v["review"]["build_log"]["comment"] = json!("build logs reviewed");
        v
    }

    fn finished_auto() -> Value {
        answered()
    }

    fn finished_kernel() -> Value {
        use mtui_types::report_document::testing::{KERNEL_BLOCK_BEGIN, KERNEL_BLOCK_END};
        let mut v = answered();
        v["testing"]["regression"] = json!({
            "verdict": "PASSED",
            "comment": format!("no regression\n\n{KERNEL_BLOCK_BEGIN}\nltp: passed\n{KERNEL_BLOCK_END}"),
        });
        v
    }

    fn session(doc: Option<ReportDocument>, workflow: Workflow) -> (Session, Buffer) {
        let (mut s, b) = session_with_hosts(RRID, &[], "ok");
        let base = s.metadata_mut().base_mut();
        base.document = doc;
        base.workflow = workflow;
        (s, b)
    }

    async fn run(session: &mut Session, argv: &[&str]) -> CommandResult {
        ReportCheck
            .call(session, &matches(&ReportCheck, argv))
            .await
    }

    fn json_out(buf: &Buffer) -> Value {
        serde_json::from_str(buf.contents().trim()).unwrap()
    }

    /// Runs a check of a copy that owes `errors` errors: it fails, naming
    /// them, and only after printing.
    async fn run_owing(session: &mut Session, argv: &[&str], errors: &str) {
        let err = run(session, argv).await.unwrap_err();
        let want = format!("report_check: the copy checked owes {errors}");
        assert!(
            matches!(&err, CommandError::Other(m) if *m == want),
            "{err:?}"
        );
    }

    /// An error fails the command, after the whole listing is printed.
    /// Mutations caught: succeeding on an error (no `Err`), or failing before
    /// printing (an empty buffer).
    #[tokio::test]
    async fn a_report_owing_an_error_fails_after_printing_all_of_it() {
        let (mut s, buf) = session(Some(parse(MAINTENANCE_OBS)), Workflow::Auto);
        run_owing(&mut s, &[], "8 errors").await;
        let out = buf.contents();
        assert!(
            out.starts_with("report_check (local copy, auto workflow): 8 errors"),
            "{out}"
        );
        assert_eq!(out.lines().count(), 9, "{out}");

        let (mut s, buf) = session(Some(parse(MAINTENANCE_OBS)), Workflow::Auto);
        run_owing(&mut s, &["--json"], "8 errors").await;
        let out = json_out(&buf);
        assert_eq!(out["ok"], false);
        assert_eq!(out["listed"], 8);
        assert_eq!(out["findings"].as_array().unwrap().len(), 8);
    }

    /// A snapshot of the reviews `alice` last read, `age` ago.
    fn with_review_snapshot(session: &mut Session, age: std::time::Duration) {
        use mtui_datasources::obs::gate::{
            GroupGate, GroupOwner, GroupVerdict, RequestGate, ReviewOverview,
        };

        let gate = |group: &str, owner, verdict| GroupGate {
            group: group.to_owned(),
            automated: false,
            owner,
            verdict,
            since: None,
        };
        session.metadata_mut().base_mut().review_snapshot = Some(mtui_testreport::ReviewSnapshot {
            overview: ReviewOverview {
                user: "alice".to_owned(),
                gate: RequestGate {
                    state: "review".to_owned(),
                    state_since: None,
                    created: None,
                    source_project: None,
                    groups: vec![
                        gate(
                            "qam-sle",
                            GroupOwner::User("alice".to_owned()),
                            GroupVerdict::Assigned,
                        ),
                        gate("qam-teradata", GroupOwner::Nobody, GroupVerdict::Open),
                    ],
                },
                open: Vec::new(),
                member_of: Some(["qam-sle".to_owned(), "qam-teradata".to_owned()].into()),
            },
            at: std::time::Instant::now().checked_sub(age).unwrap(),
        });
    }

    /// Mutation caught: the note dropped, or its age not passed through.
    #[tokio::test]
    async fn a_review_snapshot_is_repeated_with_its_age() {
        let (mut s, buf) = session(Some(parse(MAINTENANCE_OBS)), Workflow::Auto);
        with_review_snapshot(&mut s, std::time::Duration::from_secs(185));
        run_owing(&mut s, &[], "8 errors").await;
        let out = buf.contents();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(
            lines[1],
            "note: open QAM reviews (read 3 min ago): qam-sle (you), qam-teradata (unassigned)"
        );
        assert_eq!(lines.len(), 10, "{out}");

        let (mut s, buf) = session(Some(parse(MAINTENANCE_OBS)), Workflow::Auto);
        with_review_snapshot(&mut s, std::time::Duration::from_secs(5));
        run_owing(&mut s, &[], "8 errors").await;
        assert!(
            buf.contents()
                .contains("note: open QAM reviews (read <1 min ago): "),
            "{}",
            buf.contents()
        );
    }

    /// Without a snapshot nothing is said, and `--json` never carries one.
    #[tokio::test]
    async fn no_snapshot_no_note_and_json_is_unchanged() {
        let (mut s, buf) = session(Some(parse(MAINTENANCE_OBS)), Workflow::Auto);
        run_owing(&mut s, &[], "8 errors").await;
        assert!(
            !buf.contents().contains("open QAM reviews"),
            "{}",
            buf.contents()
        );

        let (mut s, without) = session(Some(parse(MAINTENANCE_OBS)), Workflow::Auto);
        run_owing(&mut s, &["--json"], "8 errors").await;
        let (mut s, with) = session(Some(parse(MAINTENANCE_OBS)), Workflow::Auto);
        with_review_snapshot(&mut s, std::time::Duration::from_secs(185));
        run_owing(&mut s, &["--json"], "8 errors").await;
        assert_eq!(with.contents(), without.contents());
    }

    /// One error fails as many do, in the one plural pattern; warnings and
    /// notes alone succeed (see `a_local_check_without_an_install_log_warns`).
    #[tokio::test]
    async fn one_owed_error_keeps_the_plural_pattern() {
        let mut v = answered();
        v["verdict"] = Value::Null;
        let (mut s, _buf) = session(Some(parse(&v.to_string())), Workflow::Auto);
        run_owing(&mut s, &[], "1 errors").await;
    }

    #[tokio::test]
    async fn a_generated_report_lists_its_open_answers_summary_first() {
        let (mut s, buf) = session(Some(parse(MAINTENANCE_OBS)), Workflow::Auto);
        run_owing(&mut s, &[], "8 errors").await;
        let out = buf.contents();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(
            lines[0],
            "report_check (local copy, auto workflow): 8 errors, 0 warnings — not ok"
        );
        assert_eq!(lines[1], "error unanswered /verdict: not answered");
        assert_eq!(lines.len(), 9, "{out}");
    }

    #[tokio::test]
    async fn json_is_one_document_with_the_counts_first() {
        let (mut s, buf, _wd) = session_with_protocol(&finished_manual()).await;
        s.metadata_mut().base_mut().document_etag = Some("\"e1\"".to_owned());
        run(&mut s, &["--json"]).await.unwrap();
        let raw = buf.contents();
        assert!(
            raw.trim()
                .starts_with(r#"{"ok":true,"errors":0,"warnings":0,"#),
            "{raw}"
        );
        let out = json_out(&buf);
        assert_eq!(out["source"], "local");
        assert_eq!(out["workflow"], "manual");
        assert_eq!(out["verdict"], "PASSED");
        assert_eq!(out["etag"], "\"e1\"");
        assert_eq!(out["not_evaluated"], json!([]));
        assert_eq!(out["findings"], json!([]));
    }

    /// A finished report of each workflow is `ok` through the command too.
    #[tokio::test]
    async fn a_finished_report_of_each_workflow_is_ok() {
        for (name, v, workflow) in [
            ("manual", finished_manual(), Workflow::Manual),
            ("kernel", finished_kernel(), Workflow::Kernel),
            ("auto", finished_auto(), Workflow::Auto),
        ] {
            let (mut s, buf, _wd) = session_with_protocol(&v).await;
            s.metadata_mut().base_mut().workflow = workflow;
            run(&mut s, &["--json"]).await.unwrap();
            let out = json_out(&buf);
            assert_eq!(out["ok"], true, "{name}: {out}");
            assert_eq!(out["findings"], json!([]), "{name}");
        }
    }

    /// A dirty local copy is no longer the content its stored `ETag` names.
    #[tokio::test]
    async fn a_dirty_local_copy_reports_no_etag() {
        let (mut s, buf) = session(Some(parse(MAINTENANCE_OBS)), Workflow::Auto);
        s.metadata_mut().base_mut().document_etag = Some("\"e1\"".to_owned());
        s.metadata_mut().base_mut().document_dirty = true;
        run(&mut s, &["--json"]).await.unwrap_err();
        let out = json_out(&buf);
        assert_eq!(out["etag"], Value::Null);
        assert_eq!(out["dirty"], true);
    }

    /// A file where the install logs directory should be holds no log, as
    /// `commit` reads it: a warning, not a failed check.
    #[tokio::test]
    async fn a_non_directory_install_logs_path_holds_no_log() {
        let doc = parse(&finished_manual().to_string());
        let (mut s, buf) = session(Some(doc), Workflow::Manual);
        let wd = tempfile::tempdir().unwrap();
        std::fs::write(wd.path().join("install_logs"), "not a directory").unwrap();
        s.config.install_logs = "install_logs".into();
        s.metadata_mut().base_mut().path = Some(wd.path().join("log"));
        run(&mut s, &["--json"]).await.unwrap();
        let out = json_out(&buf);
        assert!(
            out["findings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["code"] == "no-install-log"),
            "{out}"
        );
    }

    /// An install logs directory `commit` could not collect fails the check
    /// with the typed cause.
    #[tokio::test]
    async fn an_uncollectable_install_logs_directory_is_a_typed_error() {
        let doc = parse(&finished_manual().to_string());
        let (mut s, buf) = session(Some(doc), Workflow::Manual);
        let wd = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(wd.path().join("install_logs")).unwrap();
        std::fs::write(wd.path().join("install_logs/bad name!.log"), "x").unwrap();
        s.config.install_logs = "install_logs".into();
        s.metadata_mut().base_mut().path = Some(wd.path().join("log"));
        let err = run(&mut s, &[]).await.unwrap_err();
        assert!(
            matches!(
                err,
                CommandError::ReportCheck(ReportCheckError::InstallLogs(
                    CollectError::InvalidName { .. }
                ))
            ),
            "{err:?}"
        );
        assert_eq!(buf.contents(), "");
    }

    #[tokio::test]
    async fn a_local_check_without_an_install_log_warns() {
        let (mut s, buf, wd) = session_with_protocol(&finished_manual()).await;
        std::fs::remove_file(wd.path().join(host_log(HOST))).unwrap();
        run(&mut s, &["--json"]).await.unwrap();
        let out = json_out(&buf);
        assert_eq!(out["ok"], true);
        assert_eq!(out["warnings"], 1);
        assert_eq!(out["findings"][0]["code"], "no-install-log");
        assert_eq!(out["findings"][0]["severity"], "warning");
    }

    /// A log `commit` packed is still the host's install log, and a packed
    /// log of a host the report never names still warns. Mutations caught:
    /// an install-log name that must end in `.log`, or a host name that keeps
    /// the `.gz`.
    #[tokio::test]
    async fn a_packed_install_log_counts_as_the_install_log() {
        let (mut s, buf, wd) = session_with_protocol(&finished_manual()).await;
        let log = wd.path().join(host_log(HOST));
        std::fs::rename(&log, log.with_extension("log.gz")).unwrap();
        std::fs::write(
            wd.path()
                .join(host_log("stray-host"))
                .with_extension("log.gz"),
            "log",
        )
        .unwrap();
        run(&mut s, &["--json"]).await.unwrap();
        let out = json_out(&buf);
        assert_eq!(
            (&out["ok"], &out["warnings"]),
            (&json!(true), &json!(1)),
            "{out}"
        );
        let found = unaccounted(&out);
        assert_eq!(found.len(), 1, "{out}");
        assert!(found[0].starts_with("stray-host: commit uploads"), "{out}");
    }

    #[tokio::test]
    async fn a_report_without_a_working_directory_is_a_typed_error() {
        let doc = parse(&finished_manual().to_string());
        let (mut s, _buf) = session(Some(doc), Workflow::Manual);
        s.metadata_mut().base_mut().path = None;
        let err = run(&mut s, &[]).await.unwrap_err();
        assert!(
            matches!(
                err,
                CommandError::ReportCheck(ReportCheckError::NoWorkingDirectory)
            ),
            "{err:?}"
        );
    }

    /// A control finding's pointer renders a key verbatim, so a line break in
    /// the key must not split the row or forge a second one.
    #[tokio::test]
    async fn a_line_break_in_a_controls_key_keeps_its_row_one_line() {
        let nul = char::from_u32(0).unwrap();
        let mut v: Value = serde_json::from_str(MAINTENANCE_OBS).unwrap();
        let key = format!("k\nerror control-character /forged: {}", "x".repeat(1000));
        v["testing"][key.as_str()] = json!(format!("v{nul}"));
        let (mut s, buf) = session(Some(parse(&v.to_string())), Workflow::Auto);
        run(&mut s, &[]).await.unwrap_err();
        let text = buf.contents();
        let rows: Vec<&str> = text
            .lines()
            .filter(|l| l.contains("control-character"))
            .collect();
        assert_eq!(rows.len(), 1, "{text}");
        assert!(rows[0].contains("/testing/k error"), "{}", rows[0]);
        assert!(
            rows[0].chars().count() < 2 * MESSAGE_LIMIT + 50,
            "{}",
            rows[0]
        );
    }

    #[tokio::test]
    async fn findings_past_the_cap_are_counted_not_listed() {
        let mut v: Value = serde_json::from_str(MAINTENANCE_OBS).unwrap();
        let issue = v["issues"]["bnc#1276308"].clone();
        for n in 0..30 {
            v["issues"][format!("bsc#{}", n + 1)] = issue.clone();
        }
        let (mut s, buf) = session(Some(parse(&v.to_string())), Workflow::Auto);
        run(&mut s, &["--json"]).await.unwrap_err();
        let out = json_out(&buf);
        let total = 8 + 30 * 3;
        assert_eq!(out["errors"], total);
        assert_eq!(out["listed"], MAX_LISTED);
        assert_eq!(out["findings"].as_array().unwrap().len(), MAX_LISTED);
        assert_eq!(
            out["omitted"],
            json!({"errors": total - MAX_LISTED, "warnings": 0, "notes": 0})
        );

        let (mut s, buf) = session(Some(parse(&v.to_string())), Workflow::Auto);
        run(&mut s, &[]).await.unwrap_err();
        let text = buf.contents();
        assert_eq!(
            text.lines().last(),
            Some(format!("… not listed: {} errors, 0 warnings", total - MAX_LISTED).as_str())
        );
    }

    /// Warnings are what falls off the cap, never an error: with 49 errors
    /// and two warnings, all 49 errors and one warning are listed.
    #[test]
    fn the_cap_drops_warnings_before_any_error() {
        let doc = parse(MAINTENANCE_OBS);
        let all = check(&doc, Workflow::Auto);
        let error = all[0].clone();
        let warning = install_log_finding(&parse(&finished_manual().to_string()), false).unwrap();
        let mut findings = vec![warning.clone(), warning];
        findings.extend(std::iter::repeat_n(error, MAX_LISTED - 1));
        let o = outcome(
            &doc,
            Source::Local,
            Workflow::Auto,
            (None, false),
            LogBlocks::default(),
            findings,
        );
        assert_eq!(o.listed, MAX_LISTED);
        assert_eq!(
            Tally::of(&o.findings),
            Tally {
                errors: MAX_LISTED - 1,
                warnings: 1,
                notes: 0
            }
        );
        assert_eq!(
            o.omitted,
            Tally {
                errors: 0,
                warnings: 1,
                notes: 0
            }
        );
        assert_eq!(
            text_lines(&o, None).last().map(String::as_str),
            Some("… not listed: 0 errors, 1 warning")
        );
    }

    /// A note falls off the cap before any statistics warning, and those
    /// before any other warning. Mutation caught: the statistics code sorted
    /// ahead of the severity, which lists the note in a warning's place.
    #[test]
    fn the_cap_drops_notes_then_statistics_warnings() {
        let doc = parse(MAINTENANCE_OBS);
        let warning = install_log_finding(&parse(&finished_manual().to_string()), false).unwrap();
        let malformed = Finding::new(FindingCode::StatisticsMalformed, "/statistics", "why");
        let mut findings = vec![Finding::new(
            FindingCode::SlotGapAccepted,
            "/testing",
            "why",
        )];
        findings.extend(std::iter::repeat_n(malformed, MAX_LISTED));
        findings.push(warning.clone());
        let o = outcome(
            &doc,
            Source::Local,
            Workflow::Auto,
            (None, false),
            LogBlocks::default(),
            findings,
        );
        let mut want = vec![warning.code];
        want.extend(std::iter::repeat_n(
            FindingCode::StatisticsMalformed,
            MAX_LISTED - 1,
        ));
        assert_eq!(o.findings.iter().map(|f| f.code).collect::<Vec<_>>(), want);
        assert_eq!(
            o.omitted,
            Tally {
                errors: 0,
                warnings: 1,
                notes: 1
            }
        );
    }

    #[tokio::test]
    async fn a_message_quoting_the_document_is_one_sanitised_line() {
        let mut v = finished_manual();
        v["testing"]["install"]["checks"][0]["refhost"] = json!("evil\n\u{1b}[31mhost");
        v["testing"]["install"]["checks"][0]["verdict"] = Value::Null;
        let (mut s, buf) = session(Some(parse(&v.to_string())), Workflow::Manual);
        let wd = tempfile::tempdir().unwrap();
        s.metadata_mut().base_mut().path = Some(wd.path().join("log"));
        run(&mut s, &[]).await.unwrap_err();
        let out = buf.contents();
        let row = out
            .lines()
            .find(|l| l.starts_with("warning install-row"))
            .expect(&out);
        assert!(!row.contains('\u{1b}'), "{row}");
        assert!(row.ends_with("row verdict not answered"), "{row}");
        assert!(!out.contains('\u{1b}'), "{out}");
        let control = out
            .lines()
            .find(|l| l.starts_with("error control-character /testing/install/checks/0/refhost"))
            .expect(&out);
        assert!(!control.contains('\u{1b}'), "{control}");
        // The summary, the not-compared note, the gap reason not checked,
        // the row, its host's missing teardown evidence, its blocks no log
        // holds, the missing install log, and the refhost's control character.
        assert_eq!(out.lines().count(), 8, "{out}");
    }

    #[test]
    fn json_refuses_all_templates() {
        let parsed = |argv: &[&str]| {
            crate::engine::command_parser(&ReportCheck)
                .try_get_matches_from(argv)
                .unwrap()
        };
        let scope =
            |argv: &[&str], repl| crate::command::resolved_scope(&ReportCheck, &parsed(argv), repl);
        assert_eq!(
            scope(&["--json", "--all-templates"], true)
                .unwrap_err()
                .to_string(),
            "--json reports one template; drop --all-templates and pick one with -T"
        );
        assert_eq!(
            scope(&["--json", "--all-templates"], false)
                .unwrap_err()
                .to_string(),
            "json reports one template; drop all_templates and pick one with template=<RRID>"
        );
        assert_eq!(scope(&["--json"], false).unwrap(), Scope::Explicit);
        assert_eq!(scope(&[], false).unwrap(), Scope::Fanout);
        assert_eq!(
            scope(&["--all-templates"], false).unwrap(),
            Scope::Fanout,
            "the text listing still takes all_templates"
        );
    }

    async fn server_session(server_uri: &str) -> (Session, Buffer) {
        let (mut s, buf) = session(Some(parse(MAINTENANCE_OBS)), Workflow::Manual);
        s.config.teregen_api_v2 = server_uri.to_owned();
        (s, buf)
    }

    /// Serves the document `response` and, unless a test mounts its own,
    /// an empty artifact listing, which every server check reads.
    async fn serve(server: &MockServer, response: ResponseTemplate) {
        Mock::given(method("GET"))
            .and(path(format!("/reports/{RRID}")))
            .respond_with(response)
            .mount(server)
            .await;
        artifacts(json!([])).with_priority(10).mount(server).await;
    }

    fn artifacts(list: Value) -> Mock {
        Mock::given(method("GET"))
            .and(path(format!("/reports/{RRID}/artifacts")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "artifacts": list })))
    }

    /// The server copy is judged under the loaded template's workflow, as the
    /// approve gate judges it. Mutation caught: checking it under a fixed
    /// workflow.
    #[tokio::test]
    async fn the_server_copy_is_judged_under_the_loaded_workflow() {
        for (workflow, want) in [
            (
                Workflow::Manual,
                json!(["/testing/install", "/testing/regression"]),
            ),
            (Workflow::Auto, json!([])),
        ] {
            let server = MockServer::start().await;
            serve(
                &server,
                ResponseTemplate::new(200).set_body_string(finished_auto().to_string()),
            )
            .await;
            let (mut s, buf) = server_session(&server.uri()).await;
            s.metadata_mut().base_mut().workflow = workflow;
            // The server copy owing an error fails the command too.
            let argv = ["--source", "server", "--json"];
            if workflow == Workflow::Manual {
                run_owing(&mut s, &argv, "2 errors").await;
            } else {
                run(&mut s, &argv).await.unwrap();
            }
            let out = json_out(&buf);
            let missing: Vec<&Value> = out["findings"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|f| f["code"] == "missing-section")
                .map(|f| &f["pointer"])
                .collect();
            assert_eq!(json!(missing), want, "{workflow}: {out}");
            assert_eq!(out["workflow"], workflow.as_str());
        }
    }

    #[tokio::test]
    async fn the_server_copy_is_checked_not_the_local_one() {
        let server = MockServer::start().await;
        let stored = finished_manual().to_string();
        serve(
            &server,
            ResponseTemplate::new(200)
                .set_body_string(stored)
                .insert_header("etag", "\"s1\""),
        )
        .await;
        artifacts(json!([
                {"name": "checkers.log", "size": 1, "at": 1, "origin": "uploaded"},
                {"name": "h1.log", "size": 1, "at": 1, "origin": "uploaded"},
        ]))
        .expect(1)
        .mount(&server)
        .await;
        let (mut s, buf) = server_session(&server.uri()).await;
        run(&mut s, &["--source", "server", "--json"])
            .await
            .unwrap();
        let out = json_out(&buf);
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(out["source"], "server");
        assert_eq!(out["etag"], "\"s1\"");
        assert_eq!(
            out["findings"],
            json!([{
                "code": "log-unverified",
                "severity": "warning",
                "pointer": "/testing/regression/comment",
                "message": format!(
                    "{HOST}: 4 quoted block(s) carry no seal (written by an older mtui, or \
                     typed), so the server copy cannot tell them from what ran; check --source \
                     local where they were run"
                ),
            }])
        );
        assert_eq!(
            out["log_blocks"],
            json!({"quoted": 4, "sealed": 0, "compared": 0, "from_kept": 0, "not_compared": 4, "reasons": ["server-copy"]})
        );
    }

    /// Mutations caught: skipping sealed blocks as not compared, not counting
    /// them, warning once per block instead of per host, or not judging a
    /// typed block on the server copy.
    #[tokio::test]
    async fn the_server_copy_reports_a_typed_block_and_counts_sealed_ones() {
        let ran = protocol();
        let mut v = with_regression(|t| {
            t.replacen(&quoted(1, &ran[0]), &sealed_quoted(1, &ran[0]), 1)
                .replacen(&quoted(2, &ran[1]), &sealed_quoted(2, &ran[1]), 1)
        });
        v["issues"]["bsc#1234567"]["comment"] = json!("```\n$ uname -r\n6.4.0\n```");
        let server = MockServer::start().await;
        serve(
            &server,
            ResponseTemplate::new(200).set_body_string(v.to_string()),
        )
        .await;
        artifacts(json!([{"name": "h1.log", "size": 1, "at": 1, "origin": "uploaded"}]))
            .mount(&server)
            .await;
        let (mut s, buf) = server_session(&server.uri()).await;
        run_owing(&mut s, &["--source", "server", "--json"], "1 errors").await;
        let out = json_out(&buf);
        let found: Vec<(&Value, &Value)> = out["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| (&f["code"], &f["pointer"]))
            .collect();
        assert_eq!(
            json!(found),
            json!([
                ["unreferenced-evidence", "/issues/bsc#1234567/comment"],
                ["log-unverified", "/testing/regression/comment"]
            ]),
            "{out}"
        );
        assert!(
            out["findings"][1]["message"]
                .as_str()
                .unwrap()
                .starts_with(&format!("{HOST}: 2 quoted block(s) carry no seal")),
            "{out}"
        );
        assert_eq!(
            out["log_blocks"],
            json!({"quoted": 4, "sealed": 2, "compared": 2, "from_kept": 0, "not_compared": 2, "reasons": ["server-copy"]})
        );
    }

    /// Mutation caught: not reading the seal on the server copy.
    #[tokio::test]
    async fn an_edited_sealed_block_is_a_mismatch_on_the_server_copy() {
        let ran = protocol();
        let edited = sealed_quoted(2, &ran[1]).replacen("removed", "removed cleanly", 1);
        let v = with_regression(|t| t.replacen(&quoted(2, &ran[1]), &edited, 1));
        let server = MockServer::start().await;
        serve(
            &server,
            ResponseTemplate::new(200).set_body_string(v.to_string()),
        )
        .await;
        artifacts(json!([{"name": "h1.log", "size": 1, "at": 1, "origin": "uploaded"}]))
            .mount(&server)
            .await;
        let (mut s, buf) = server_session(&server.uri()).await;
        run_owing(&mut s, &["--source", "server", "--json"], "1 errors").await;
        let out = json_out(&buf);
        assert_eq!(out["findings"][0]["code"], "log-mismatch", "{out}");
        assert_eq!(
            out["log_blocks"],
            json!({"quoted": 4, "sealed": 0, "compared": 1, "from_kept": 0, "not_compared": 3, "reasons": ["server-copy"]})
        );
    }

    /// A file block as `{{file:}}` writes it, of `content` sent as upload
    /// `k` of `/tmp/t.sh` to [`HOST`].
    fn file_quoted(k: usize, content: &str) -> String {
        let sha = mtui_types::digest::sha256_hex(content.as_bytes());
        let body =
            mtui_types::report_document::lint::file_body(HOST, "/tmp/t.sh", k, content, &sha);
        format!("```text\n{body}```")
    }

    /// Mutation caught: not judging a file block on the server copy.
    #[tokio::test]
    async fn an_edited_file_block_is_a_mismatch_on_the_server_copy() {
        let edited = file_quoted(1, "echo ok\n").replacen("echo ok", "echo no", 1);
        let v = with_regression(|t| format!("{t}\n{edited}\n"));
        let server = MockServer::start().await;
        serve(
            &server,
            ResponseTemplate::new(200).set_body_string(v.to_string()),
        )
        .await;
        artifacts(json!([{"name": "h1.log", "size": 1, "at": 1, "origin": "uploaded"}]))
            .mount(&server)
            .await;
        let (mut s, buf) = server_session(&server.uri()).await;
        run_owing(&mut s, &["--source", "server", "--json"], "1 errors").await;
        let out = json_out(&buf);
        assert_eq!(out["findings"][0]["code"], "file-mismatch", "{out}");
    }

    /// A file block whose content and hash agree, sealed anew, still
    /// differs from the upload the protocol records. Mutations caught: not
    /// comparing with the recorded upload, comparing with another upload of
    /// the path, or reporting the block that matches.
    #[tokio::test]
    async fn a_file_block_of_other_content_is_a_mismatch_on_the_local_copy() {
        for (k, content, mismatch) in [
            (1, "echo ok\n", false),
            (2, "echo two\n", false),
            (1, "echo two\n", true),
            (3, "echo ok\n", false),
        ] {
            let v = with_regression(|t| format!("{t}\n{}\n", file_quoted(k, content)));
            let (mut s, buf, _wd) = session_with_protocol(&v).await;
            for sent in [&b"echo ok\n"[..], b"echo two\n"] {
                s.targets_mut()
                    .sftp_put_bytes(sent, std::path::Path::new("/tmp/t.sh"), None)
                    .await;
            }
            let _ = run(&mut s, &["--json"]).await;
            let out = json_out(&buf);
            let found: Vec<&Value> = out["findings"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|f| f["code"] == "file-mismatch")
                .collect();
            assert_eq!(found.len(), usize::from(mismatch), "{k} {content}: {out}");
            if mismatch {
                assert_eq!(
                    found[0]["message"],
                    format!(
                        "{HOST} /tmp/t.sh upload 1: the content differs from the upload the \
                         command protocol records, sha256 {}; quote the upload again",
                        mtui_types::digest::sha256_hex(b"echo ok\n")
                    )
                );
            }
        }
    }

    /// A sealed file block naming an upload no log records cannot be compared
    /// and says so, as a log block does; one only a detached host's older kept
    /// log records is compared with it. Mutations caught: staying silent when
    /// no log records the upload, pairing a block with another path's upload
    /// or another host's log, or reading only a host's first log.
    #[tokio::test]
    async fn a_file_block_no_log_records_is_unverified_on_the_local_copy() {
        const OTHER: &str = "h2.example.com";
        let sent = &b"echo ok\n"[..];
        let unverified = |host: &str, path: &str, k: usize| {
            json!([{
                "code": "log-unverified",
                "severity": "warning",
                "pointer": "/testing/regression/comment",
                "message": format!(
                    "{host} {path} upload {k}: none of the host's logs, this session's or \
                     kept ones, records this upload, so the block cannot be compared with \
                     what was sent"
                ),
            }])
        };
        let mismatch = json!([{
            "code": "file-mismatch",
            "severity": "error",
            "pointer": "/testing/regression/comment",
            "message": format!(
                "{OTHER} /tmp/t.sh upload 1: the content differs from the upload the command \
                 protocol records, sha256 {}; quote the upload again",
                mtui_types::digest::sha256_hex(sent)
            ),
        }]);
        // (block host, path, k and content; put to HOST; kept for OTHER; expected)
        let cases = [
            (
                HOST,
                "/tmp/t.sh",
                2,
                "echo ok\n",
                false,
                false,
                unverified(HOST, "/tmp/t.sh", 2),
            ),
            (
                HOST,
                "/tmp/t.sh",
                2,
                "echo ok\n",
                true,
                false,
                unverified(HOST, "/tmp/t.sh", 2),
            ),
            (
                HOST,
                "/tmp/b.sh",
                1,
                "echo ok\n",
                true,
                false,
                unverified(HOST, "/tmp/b.sh", 1),
            ),
            (
                OTHER,
                "/tmp/t.sh",
                1,
                "echo ok\n",
                true,
                false,
                unverified(OTHER, "/tmp/t.sh", 1),
            ),
            (OTHER, "/tmp/t.sh", 1, "echo ok\n", false, true, json!([])),
            (OTHER, "/tmp/t.sh", 1, "echo two\n", false, true, mismatch),
        ];
        for (host, path, k, content, put, kept, expected) in cases {
            let sha = mtui_types::digest::sha256_hex(content.as_bytes());
            let body = mtui_types::report_document::lint::file_body(host, path, k, content, &sha);
            let v = with_regression(|t| format!("{t}\n```text\n{body}```\n"));
            let (mut s, buf, _wd) = session_with_protocol(&v).await;
            if put {
                s.targets_mut()
                    .sftp_put_bytes(sent, std::path::Path::new("/tmp/t.sh"), None)
                    .await;
            }
            if kept {
                // The newest kept log, read first, lacks the upload.
                let upload = mtui_types::hostlog::Upload::of("/tmp/t.sh", sent).unwrap();
                for entry in [
                    CommandLog::uploaded(upload),
                    CommandLog::new("true", "", "", 0, 1),
                ] {
                    let mut log = HostLog::new();
                    log.push(entry);
                    s.keep_logs(RRID, vec![(OTHER.to_owned(), Arc::new(log))]);
                }
            }
            let _ = run(&mut s, &["--json"]).await;
            let out = json_out(&buf);
            let found: Vec<&Value> = out["findings"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|f| f["message"].as_str().unwrap().contains(path))
                .collect();
            assert_eq!(json!(found), expected, "{host} {path} {content:?}: {out}");
        }
    }

    /// A file block is paired with its host's log under another spelling of
    /// the host, and with any generation that records its upload. Mutations
    /// caught: looking the host up only by its exact name, or comparing with
    /// only the first generation's record.
    #[tokio::test]
    async fn a_file_block_matches_any_generation_of_its_host_under_any_spelling() {
        const OTHER: &str = "h2.example.com";
        let sha = |c: &str| mtui_types::digest::sha256_hex(c.as_bytes());
        let mismatch = |host: &str, recorded: &str| {
            json!([{
                "code": "file-mismatch",
                "severity": "error",
                "pointer": "/testing/regression/comment",
                "message": format!(
                    "{host} /tmp/t.sh upload 1: the content differs from the upload the command \
                     protocol records, sha256 {}; quote the upload again",
                    sha(recorded)
                ),
            }])
        };
        // (block host and content; expected). HOST's live log holds "echo ok";
        // OTHER's kept logs hold "echo old", then the newer "echo new".
        let cases = [
            ("host-x86-1", "echo ok\n", json!([])),
            (
                "HOST-X86-1",
                "echo no\n",
                mismatch("HOST-X86-1", "echo ok\n"),
            ),
            (OTHER, "echo old\n", json!([])),
            (OTHER, "echo new\n", json!([])),
            (OTHER, "echo no\n", mismatch(OTHER, "echo new\n")),
        ];
        for (host, content, expected) in cases {
            let body = mtui_types::report_document::lint::file_body(
                host,
                "/tmp/t.sh",
                1,
                content,
                &sha(content),
            );
            let v = with_regression(|t| format!("{t}\n```text\n{body}```\n"));
            let (mut s, buf, _wd) = session_with_protocol(&v).await;
            s.targets_mut()
                .sftp_put_bytes(b"echo ok\n", std::path::Path::new("/tmp/t.sh"), None)
                .await;
            for sent in ["echo old\n", "echo new\n"] {
                let upload = mtui_types::hostlog::Upload::of("/tmp/t.sh", sent.as_bytes()).unwrap();
                let mut log = HostLog::new();
                log.push(CommandLog::uploaded(upload));
                s.keep_logs(RRID, vec![(OTHER.to_owned(), Arc::new(log))]);
            }
            let _ = run(&mut s, &["--json"]).await;
            let out = json_out(&buf);
            let found: Vec<&Value> = out["findings"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|f| f["message"].as_str().unwrap().contains("/tmp/t.sh"))
                .collect();
            assert_eq!(json!(found), expected, "{host} {content:?}: {out}");
        }
    }

    /// A file block shows a control character in its path rendered, and is
    /// still paired with the upload. Mutation caught: comparing the raw
    /// recorded path with the block's.
    #[tokio::test]
    async fn a_file_block_of_a_path_with_a_control_is_paired_with_its_upload() {
        let raw = "/tmp/a\x1bb.sh";
        let content = "echo ok\n";
        let sha = mtui_types::digest::sha256_hex(content.as_bytes());
        let body = mtui_types::report_document::lint::file_body(
            HOST,
            &control::render(raw),
            1,
            content,
            &sha,
        );
        let v = with_regression(|t| format!("{t}\n```text\n{body}```\n"));
        let (mut s, buf, _wd) = session_with_protocol(&v).await;
        s.targets_mut()
            .sftp_put_bytes(content.as_bytes(), std::path::Path::new(raw), None)
            .await;
        let _ = run(&mut s, &["--json"]).await;
        let out = json_out(&buf);
        let found: Vec<&Value> = out["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["message"].as_str().unwrap().contains("/tmp/a"))
            .collect();
        assert!(found.is_empty(), "{out}");
    }

    /// A block whose seal clause was deleted is an unsealed block: the server
    /// copy only warns, the local copy's protocol still sees the edit.
    /// Mutations caught: trusting an unsealed block as compared, or making
    /// a missing seal an error.
    #[tokio::test]
    async fn a_block_with_its_seal_clause_removed_is_unverified_not_mismatched() {
        let ran = protocol();
        let sealed = sealed_quoted(2, &ran[1]);
        let (head, tail) = sealed.split_once(", seal ").unwrap();
        let edited = format!("{head}{}", &tail[16..]).replacen("removed", "removed cleanly", 1);
        let mut v = sealed_manual();
        let text = v["testing"]["regression"]["comment"].as_str().unwrap();
        let text = text.replacen(&sealed, &edited, 1);
        assert!(!text.contains(&sealed));
        v["testing"]["regression"]["comment"] = json!(text);

        let server = MockServer::start().await;
        serve(
            &server,
            ResponseTemplate::new(200).set_body_string(v.to_string()),
        )
        .await;
        artifacts(json!([{"name": "h1.log", "size": 1, "at": 1, "origin": "uploaded"}]))
            .mount(&server)
            .await;
        let (mut s, buf) = server_session(&server.uri()).await;
        s.config.lint_accepted_gap_arches = vec!["aarch64".to_owned()];
        run(&mut s, &["--source", "server", "--json"])
            .await
            .unwrap();
        let out = json_out(&buf);
        let found: Vec<(&Value, &Value)> = out["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["severity"] != "note")
            .map(|f| (&f["code"], &f["severity"]))
            .collect();
        assert_eq!(
            json!(found),
            json!([["log-unverified", "warning"]]),
            "{out}"
        );
        assert_eq!(
            out["log_blocks"],
            json!({"quoted": 4, "sealed": 3, "compared": 3, "from_kept": 0, "not_compared": 1, "reasons": ["server-copy"]})
        );

        let (mut s, buf, _wd) = session_with_protocol(&v).await;
        run_owing(&mut s, &["--json"], "1 errors").await;
        let out = json_out(&buf);
        assert_eq!(out["findings"][0]["code"], "log-mismatch", "{out}");
        assert!(
            out["findings"][0]["message"]
                .as_str()
                .unwrap()
                .contains("differ from the command protocol"),
            "{out}"
        );
    }

    /// The server copy gets the evidence rules too, under the configured
    /// accepted gaps. Mutation caught: linting the local copy only.
    #[tokio::test]
    async fn the_server_copy_is_linted_with_the_configured_gaps() {
        let mut v = sealed_manual();
        v["testing"]["install"]["comment"] = json!("host-x86-1: ok");
        let server = MockServer::start().await;
        serve(
            &server,
            ResponseTemplate::new(200).set_body_string(v.to_string()),
        )
        .await;
        artifacts(json!([{"name": "h1.log", "size": 1, "at": 1, "origin": "uploaded"}]))
            .mount(&server)
            .await;
        let (mut s, buf) = server_session(&server.uri()).await;
        s.config.lint_accepted_gap_arches = vec!["aarch64".to_owned()];
        run(&mut s, &["--source", "server", "--json"])
            .await
            .unwrap();
        let out = json_out(&buf);
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!((&out["warnings"], &out["notes"]), (&json!(0), &json!(1)));
        assert_eq!(out["findings"][0]["code"], "slot-gap-accepted", "{out}");
        assert_eq!(out["findings"][0]["severity"], "note");
    }

    /// The listing's directory decides where an install log may be; a server
    /// naming none falls back to the origin. Mutations caught: counting
    /// `checkers.log`, a non-`.log` name, a `build_checks/` log, or a
    /// directory-less pipeline file.
    #[test]
    fn an_install_log_on_the_server_is_a_log_name_where_install_logs_land() {
        let entry = |name: &str, origin: &str, dir: Option<&str>| -> ArtifactEntry {
            serde_json::from_value(
                json!({"name": name, "size": 1, "at": 1, "origin": origin, "dir": dir}),
            )
            .unwrap()
        };
        for (want, e) in [
            (true, entry("h1.log", "uploaded", Some("uploads"))),
            (
                false,
                entry("reproducers__x.log", "uploaded", Some("uploads")),
            ),
            (false, entry("reproducers__x.log", "uploaded", None)),
            (true, entry("h1.log", "pipeline", Some("install_logs"))),
            (true, entry("h1.log", "uploaded", None)),
            (false, entry("checkers.log", "uploaded", Some("uploads"))),
            (false, entry("notes.txt", "uploaded", Some("uploads"))),
            (false, entry("h1.log", "pipeline", Some("build_checks"))),
            (false, entry("h1.log", "pipeline", None)),
        ] {
            assert_eq!(
                server_has_install_log(std::slice::from_ref(&e)),
                want,
                "{e:?}"
            );
        }
    }

    #[tokio::test]
    async fn only_an_uploaded_log_other_than_checkers_log_is_an_install_log() {
        for (name, list) in [
            (
                "checkers only",
                json!([{"name": "checkers.log", "size": 1, "at": 1, "origin": "uploaded"}]),
            ),
            (
                "pipeline log",
                json!([{"name": "h1.log", "size": 1, "at": 1, "origin": "pipeline"}]),
            ),
            (
                "not a log",
                json!([{"name": "notes.txt", "size": 1, "at": 1, "origin": "uploaded"}]),
            ),
        ] {
            let server = MockServer::start().await;
            serve(
                &server,
                ResponseTemplate::new(200).set_body_string(finished_manual().to_string()),
            )
            .await;
            artifacts(list).mount(&server).await;
            let (mut s, buf) = server_session(&server.uri()).await;
            run(&mut s, &["--source", "server", "--json"])
                .await
                .unwrap();
            let out = json_out(&buf);
            assert_eq!(
                out["findings"][0]["code"], "no-install-log",
                "{name}: {out}"
            );
        }
    }

    /// Each failed read is its own typed cause, matched by variant.
    #[tokio::test]
    async fn a_failed_server_read_is_an_error_naming_the_cause() {
        type Is = fn(&TeregenV2Error) -> bool;
        let cases: Vec<(&str, Option<ResponseTemplate>, Is)> = vec![
            ("404", Some(ResponseTemplate::new(404)), |e| {
                matches!(e, TeregenV2Error::NotFound)
            }),
            ("500", Some(ResponseTemplate::new(500)), |e| {
                matches!(e, TeregenV2Error::Transport(_))
            }),
            (
                "unparseable",
                Some(ResponseTemplate::new(200).set_body_string("{\"id\": 1}")),
                |e| matches!(e, TeregenV2Error::Invalid(_)),
            ),
            ("transport", None, |e| {
                matches!(e, TeregenV2Error::Transport(_))
            }),
        ];
        for (name, response, is) in cases {
            let server = MockServer::start().await;
            let uri = match response {
                Some(r) => {
                    serve(&server, r).await;
                    server.uri()
                }
                None => "http://127.0.0.1:1".to_owned(),
            };
            let (mut s, buf) = server_session(&uri).await;
            let err = run(&mut s, &["--source", "server", "--json"])
                .await
                .unwrap_err();
            let CommandError::ReportCheck(ReportCheckError::Document(cause)) = &err else {
                panic!("{name}: {err:?}");
            };
            assert!(is(cause), "{name}: {cause:?}");
            assert!(
                err.to_string()
                    .starts_with("cannot read the report document from TeReGen: "),
                "{name}: {err}"
            );
            assert_eq!(buf.contents(), "", "{name}: nothing may read as a result");
        }
    }

    #[tokio::test]
    async fn a_failed_artifact_listing_is_an_error_not_a_clean_check() {
        let server = MockServer::start().await;
        serve(
            &server,
            ResponseTemplate::new(200).set_body_string(finished_manual().to_string()),
        )
        .await;
        Mock::given(method("GET"))
            .and(path(format!("/reports/{RRID}/artifacts")))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let (mut s, buf) = server_session(&server.uri()).await;
        let err = run(&mut s, &["--source", "server"]).await.unwrap_err();
        assert!(
            matches!(
                &err,
                CommandError::ReportCheck(ReportCheckError::Artifacts(TeregenV2Error::Transport(
                    _
                )))
            ),
            "{err:?}"
        );
        assert_eq!(buf.contents(), "");
    }

    #[tokio::test]
    async fn a_cancel_before_the_read_sends_nothing() {
        let server = MockServer::start().await;
        let (mut s, buf) = server_session(&server.uri()).await;
        s.cancel_token().cancel();
        let err = run(&mut s, &["--source", "server"]).await.unwrap_err();
        assert!(matches!(err, CommandError::Cancelled(_)), "{err:?}");
        assert!(server.received_requests().await.unwrap().is_empty());
        assert_eq!(buf.contents(), "");
    }

    #[tokio::test]
    async fn a_cancel_after_the_document_read_does_not_list_artifacts() {
        use crate::commands::testkit::teregen::CancelWhileReading;
        let server = MockServer::start().await;
        let (mut s, buf) = server_session(&server.uri()).await;
        serve(
            &server,
            ResponseTemplate::new(200).set_body_string(finished_manual().to_string()),
        )
        .await;
        Mock::given(method("GET"))
            .and(path(format!("/reports/{RRID}")))
            .respond_with(CancelWhileReading(
                s.cancel_token(),
                ResponseTemplate::new(200).set_body_string(finished_manual().to_string()),
            ))
            .with_priority(1)
            .mount(&server)
            .await;
        let err = run(&mut s, &["--source", "server"]).await.unwrap_err();
        assert!(matches!(err, CommandError::Cancelled(_)), "{err:?}");
        let paths: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.url.path().to_owned())
            .collect();
        assert_eq!(paths, [format!("/reports/{RRID}")]);
        assert_eq!(buf.contents(), "");
    }

    #[tokio::test]
    async fn a_server_failure_read_before_a_cancel_outranks_it() {
        use crate::commands::testkit::teregen::CancelWhileReading;
        let server = MockServer::start().await;
        let (mut s, _buf) = server_session(&server.uri()).await;
        Mock::given(method("GET"))
            .and(path(format!("/reports/{RRID}")))
            .respond_with(CancelWhileReading(
                s.cancel_token(),
                ResponseTemplate::new(404),
            ))
            .with_priority(1)
            .mount(&server)
            .await;
        let err = run(&mut s, &["--source", "server"]).await.unwrap_err();
        assert!(
            matches!(
                err,
                CommandError::ReportCheck(ReportCheckError::Document(TeregenV2Error::NotFound))
            ),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn a_server_check_with_local_edits_says_the_server_copy_lacks_them() {
        let server = MockServer::start().await;
        serve(
            &server,
            ResponseTemplate::new(200).set_body_string(MAINTENANCE_OBS),
        )
        .await;
        let (mut s, buf) = server_session(&server.uri()).await;
        s.metadata_mut().base_mut().document_dirty = true;
        run(&mut s, &["--source", "server"]).await.unwrap_err();
        let out = buf.contents();
        let lines: Vec<&str> = out.lines().collect();
        assert!(
            lines[0].starts_with("report_check (server copy, manual workflow): "),
            "{out}"
        );
        assert!(lines[1].starts_with("note: the loaded document has edits not yet committed"));
    }

    /// Where the manual export writes `host`'s install log.
    fn host_log(host: &str) -> String {
        format!("install_logs/{host}.log")
    }

    const STAND_IN: &str = "stand-in.suse.de";

    /// The `host-unaccounted` messages of a `--json` reply.
    fn unaccounted(out: &Value) -> Vec<&str> {
        out["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["code"] == "host-unaccounted")
            .map(|f| f["message"].as_str().unwrap())
            .collect()
    }

    /// A manual install log of a host neither a check row nor a tester field
    /// names is a warning; naming the host in a comment clears it. Mutation
    /// caught: not reading the install logs, or not judging them.
    #[tokio::test]
    async fn an_install_log_of_a_host_the_report_never_names_warns() {
        let (mut s, buf, wd) = session_with_protocol(&finished_manual()).await;
        std::fs::write(wd.path().join(host_log(STAND_IN)), "log").unwrap();
        run(&mut s, &["--json"]).await.unwrap();
        let out = json_out(&buf);
        assert_eq!((&out["ok"], &out["warnings"]), (&json!(true), &json!(1)));
        let found = unaccounted(&out);
        assert_eq!(found.len(), 1, "{out}");
        assert!(
            found[0].starts_with("stand-in.suse.de: commit uploads"),
            "{out}"
        );

        let mut v = finished_manual();
        let comment = v["testing"]["regression"]["comment"].as_str().unwrap();
        v["testing"]["regression"]["comment"] =
            json!(format!("stand-in: re-ran the rollback\n\n{comment}"));
        let (mut s, buf, wd) = session_with_protocol(&v).await;
        std::fs::write(wd.path().join(host_log(STAND_IN)), "log").unwrap();
        run(&mut s, &["--json"]).await.unwrap();
        let out = json_out(&buf);
        assert_eq!(unaccounted(&out), Vec::<&str>::new(), "{out}");
    }

    /// [`finished_manual`] without install-check rows, so no install log is
    /// owed, its x86_64 slot a stated gap instead.
    fn manual_without_install_checks() -> Value {
        let mut v = finished_manual();
        v["testing"]["install"]["checks"] = json!([]);
        v["testing"]["install"]["comment"] = json!(
            "Not on host: SLES 15-SP6 x86_64 — no install check row, openQA install job \
             1234567 ran; cover: none\n\
             Not on host: SLES 15-SP6 aarch64 — no reference host; cover: none"
        );
        v
    }

    fn codes(out: &Value) -> Vec<&str> {
        out["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["code"].as_str().unwrap())
            .collect()
    }

    /// A manual report with no install-check rows still has its install logs
    /// judged, and owes none. Mutations caught: judging them only when checks
    /// are recorded, or not reading the directory without checks.
    #[tokio::test]
    async fn a_manual_report_without_install_checks_still_judges_its_logs() {
        let (mut s, buf, wd) = session_with_protocol(&manual_without_install_checks()).await;
        std::fs::write(wd.path().join(host_log(STAND_IN)), "log").unwrap();
        run(&mut s, &["--json"]).await.unwrap();
        let out = json_out(&buf);
        let found = unaccounted(&out);
        assert_eq!(found.len(), 1, "{out}");
        assert!(found[0].starts_with("stand-in.suse.de: "), "{out}");
        assert!(!codes(&out).contains(&"no-install-log"), "{out}");
    }

    /// Without install checks a report with no working directory owes no log,
    /// so there is nothing to read and the check runs. Mutation caught:
    /// failing with `NoWorkingDirectory` whenever the directory is missing.
    #[tokio::test]
    async fn a_manual_report_without_install_checks_needs_no_working_directory() {
        let (mut s, buf, _wd) = session_with_protocol(&manual_without_install_checks()).await;
        s.metadata_mut().base_mut().path = None;
        run(&mut s, &["--json"]).await.unwrap();
        let out = json_out(&buf);
        assert_eq!(out["findings"], json!([]), "{out}");
    }

    /// Without install checks an install log `commit` could not collect still
    /// fails the check. Mutation caught: skipping the read without checks.
    #[tokio::test]
    async fn a_manual_report_without_install_checks_fails_on_a_bad_log_name() {
        let (mut s, buf, wd) = session_with_protocol(&manual_without_install_checks()).await;
        std::fs::write(wd.path().join("install_logs/bad name!.log"), "x").unwrap();
        let err = run(&mut s, &[]).await.unwrap_err();
        assert!(
            matches!(
                err,
                CommandError::ReportCheck(ReportCheckError::InstallLogs(
                    CollectError::InvalidName { .. }
                ))
            ),
            "{err:?}"
        );
        assert_eq!(buf.contents(), "");
    }

    /// The kernel export's install logs are named for openQA jobs, not hosts.
    /// Mutation caught: judging install logs under every workflow.
    #[tokio::test]
    async fn a_kernel_install_log_is_no_host() {
        let (mut s, buf, wd) = session_with_protocol(&finished_kernel()).await;
        s.metadata_mut().base_mut().workflow = Workflow::Kernel;
        std::fs::write(wd.path().join(host_log(STAND_IN)), "log").unwrap();
        run(&mut s, &["--json"]).await.unwrap();
        let out = json_out(&buf);
        assert_eq!(unaccounted(&out), Vec::<&str>::new(), "{out}");
        assert_eq!(out["not_evaluated"], json!([]));
    }

    /// The server copy cannot see the local install logs, so it says it did
    /// not judge them rather than reading silence as accounted. Mutation
    /// caught: no `not_evaluated` entry, or no note line.
    #[tokio::test]
    async fn the_server_copy_says_it_did_not_judge_the_host_logs() {
        let server = MockServer::start().await;
        serve(
            &server,
            ResponseTemplate::new(200).set_body_string(finished_auto().to_string()),
        )
        .await;
        for (workflow, want) in [
            (Workflow::Manual, json!(["host-unaccounted"])),
            (Workflow::Auto, json!([])),
        ] {
            let (mut s, buf) = server_session(&server.uri()).await;
            s.metadata_mut().base_mut().workflow = workflow;
            let _ = run(&mut s, &["--source", "server", "--json"]).await;
            assert_eq!(json_out(&buf)["not_evaluated"], want, "{workflow}");
            let (mut s, buf) = server_session(&server.uri()).await;
            s.metadata_mut().base_mut().workflow = workflow;
            let _ = run(&mut s, &["--source", "server"]).await;
            let note = "note: host-unaccounted not evaluated: the install logs commit uploads are \
                        read from the local report directory only; run report_check without \
                        --source server";
            let out = buf.contents();
            assert_eq!(
                out.lines().any(|l| l == note),
                workflow == Workflow::Manual,
                "{workflow}: {out}"
            );
        }
    }

    /// A manual session whose host ran [`protocol`], with `doc` loaded and an
    /// install log in place.
    async fn session_with_protocol(doc: &Value) -> (Session, Buffer, tempfile::TempDir) {
        session_with_log(doc, protocol()).await
    }

    /// A session whose one host, [`HOST`], ran `ran`, each `(n, build)` of
    /// `marks` marked and each `(n, when)` of `installs` stamped before entry
    /// `n` ran, or after the last when past it.
    async fn with_marked_log(
        ran: Vec<CommandLog>,
        marks: &[(usize, Build)],
        installs: &[(usize, u64)],
    ) -> (Session, Buffer) {
        use mtui_hosts::{MockConnection, Target};
        use mtui_types::enums::TargetState;
        let conn = ran.iter().cloned().fold(MockConnection::new(HOST), |c, e| {
            c.with_response(e.command.clone(), e)
        });
        let target = Target::with_connection(HOST, TargetState::Enabled, Box::new(conn));
        let (mut s, buf) = crate::commands::testkit::session_with_targets(RRID, vec![target]);
        let host = [HOST.to_owned()];
        let len = ran.len();
        for (i, e) in ran.into_iter().enumerate() {
            for (_, build) in marks.iter().filter(|(n, _)| *n == i + 1) {
                s.targets_mut().mark_build(&host, *build);
            }
            for (_, when) in installs.iter().filter(|(n, _)| *n == i + 1) {
                let ends = s.targets().log_ends(&host);
                s.targets_mut().mark_install(&ends, *when);
            }
            s.targets_mut().run(e.command.as_str()).await;
        }
        for (_, build) in marks.iter().filter(|(n, _)| *n > len) {
            s.targets_mut().mark_build(&host, *build);
        }
        for (_, when) in installs.iter().filter(|(n, _)| *n > len) {
            let ends = s.targets().log_ends(&host);
            s.targets_mut().mark_install(&ends, *when);
        }
        (s, buf)
    }

    /// A manual session whose host ran `ran`, with `doc` loaded and an
    /// install log in place.
    async fn session_with_log(
        doc: &Value,
        ran: Vec<CommandLog>,
    ) -> (Session, Buffer, tempfile::TempDir) {
        session_with_marked_log(doc, ran, &[]).await
    }

    /// [`session_with_log`] over [`with_marked_log`].
    async fn session_with_marked_log(
        doc: &Value,
        ran: Vec<CommandLog>,
        marks: &[(usize, Build)],
    ) -> (Session, Buffer, tempfile::TempDir) {
        session_with_stamped_log(doc, ran, marks, &[]).await
    }

    /// [`session_with_marked_log`] with install stamps.
    async fn session_with_stamped_log(
        doc: &Value,
        ran: Vec<CommandLog>,
        marks: &[(usize, Build)],
        installs: &[(usize, u64)],
    ) -> (Session, Buffer, tempfile::TempDir) {
        let (mut s, buf) = with_marked_log(ran, marks, installs).await;
        let base = s.metadata_mut().base_mut();
        base.document = Some(parse(&doc.to_string()));
        base.workflow = Workflow::Manual;
        let wd = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(wd.path().join("install_logs")).unwrap();
        std::fs::write(wd.path().join(host_log(HOST)), "log").unwrap();
        s.config.install_logs = "install_logs".into();
        s.metadata_mut().base_mut().path = Some(wd.path().join("log"));
        (s, buf, wd)
    }

    fn with_regression(edit: impl FnOnce(&str) -> String) -> Value {
        let mut v = finished_manual();
        let text = v["testing"]["regression"]["comment"]
            .as_str()
            .unwrap()
            .to_owned();
        v["testing"]["regression"]["comment"] = json!(edit(&text));
        v
    }

    #[tokio::test]
    async fn blocks_that_match_the_protocol_are_clean_and_counted_compared() {
        let (mut s, buf, _wd) = session_with_protocol(&finished_manual()).await;
        run(&mut s, &["--json"]).await.unwrap();
        let out = json_out(&buf);
        assert_eq!(out["findings"], json!([]), "{out}");
        assert_eq!(
            out["log_blocks"],
            json!({"quoted": 4, "sealed": 0, "compared": 4, "from_kept": 0, "not_compared": 0, "reasons": []})
        );
    }

    /// Mutations caught: dropping the comparison, or reading a mismatch as a
    /// match or as unverified.
    #[tokio::test]
    async fn an_edited_block_is_a_log_mismatch_error() {
        for (name, from, to) in [
            ("output", "removed\n", "removed cleanly\n"),
            (
                "exit code",
                "removed\n[exit code 0",
                "removed\n[exit code 1",
            ),
            ("stderr", "removed\n", "removed\n[stderr]\nnone\n"),
        ] {
            let v = with_regression(|t| t.replacen(from, to, 1));
            let (mut s, buf, _wd) = session_with_protocol(&v).await;
            run(&mut s, &["--json"]).await.unwrap_err();
            let out = json_out(&buf);
            assert_eq!(out["ok"], false, "{name}: {out}");
            assert_eq!(
                out["findings"],
                json!([{
                    "code": "log-mismatch",
                    "severity": "error",
                    "pointer": "/testing/regression/comment",
                    "message": format!(
                        "{HOST} entry 2: the quoted output, exit code, runtime or start time differ \
                         from the command protocol, which records exit code 0"
                    ),
                }]),
                "{name}"
            );
        }
    }

    /// Mutations caught: dropping the protocol's skip of a broken seal (two
    /// errors), or skipping every sealed block's comparison.
    #[tokio::test]
    async fn a_broken_seal_is_one_error_on_the_local_copy() {
        let ran = protocol();
        let edited = sealed_quoted(2, &ran[1]).replacen("removed", "removed cleanly", 1);
        let v = with_regression(|t| t.replacen(&quoted(2, &ran[1]), &edited, 1));
        let (mut s, buf, _wd) = session_with_protocol(&v).await;
        run_owing(&mut s, &["--json"], "1 errors").await;
        let out = json_out(&buf);
        assert_eq!(
            out["findings"],
            json!([{
                "code": "log-mismatch",
                "severity": "error",
                "pointer": "/testing/regression/comment",
                "message": format!(
                    "{HOST} entry 2: the block was changed after mtui wrote it (its seal does \
                     not match); quote the entry again"
                ),
            }]),
            "{out}"
        );
        // A seal that still holds over a block the protocol disagrees with
        // is the protocol's to report.
        let mut wrong = ran.clone();
        wrong[1] = CommandLog::new("zypper -n rm examplepkg-devel", "kept\n", "", 0, 1);
        let resealed = sealed_quoted(2, &wrong[1]);
        let v = with_regression(|t| t.replacen(&quoted(2, &ran[1]), &resealed, 1));
        let (mut s, buf, _wd) = session_with_protocol(&v).await;
        run_owing(&mut s, &["--json"], "1 errors").await;
        let out = json_out(&buf);
        assert_eq!(out["findings"][0]["code"], "log-mismatch", "{out}");
        assert!(
            out["findings"][0]["message"]
                .as_str()
                .unwrap()
                .contains("differ from the command protocol"),
            "{out}"
        );
        assert_eq!(out["log_blocks"]["sealed"], 1, "{out}");
    }

    /// Mutation caught: matching an edited block to its host's log, which
    /// reads a host whose every block was edited as another session's.
    #[tokio::test]
    async fn a_host_whose_blocks_were_all_edited_is_compared_not_unverified() {
        let ran = protocol();
        let v = with_regression(|t| {
            (0..ran.len()).fold(t.to_owned(), |t, i| {
                let edited = sealed_quoted(i + 1, &ran[i]).replacen(
                    &ran[i].stdout,
                    &format!("x{}", ran[i].stdout),
                    1,
                );
                t.replacen(&quoted(i + 1, &ran[i]), &edited, 1)
            })
        });
        let (mut s, buf, _wd) = session_with_protocol(&v).await;
        run(&mut s, &["--json"]).await.unwrap_err();
        let out = json_out(&buf);
        let codes: Vec<&Value> = out["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| &f["code"])
            .collect();
        assert_eq!(
            codes.iter().filter(|c| **c == "log-mismatch").count(),
            4,
            "{out}"
        );
        assert!(!codes.iter().any(|c| *c == "log-unverified"), "{out}");
        assert_eq!(
            out["log_blocks"],
            json!({"quoted": 4, "sealed": 0, "compared": 4, "from_kept": 0, "not_compared": 0, "reasons": []})
        );
    }

    /// Mutations caught: rendering in `block_body` but not in a pre-filter
    /// gives no failure here; rendering only at expansion and not in the
    /// compare gives `log-mismatch`.
    #[tokio::test]
    async fn a_block_quoting_output_with_a_nul_matches_its_entry() {
        let nul = char::from_u32(0).unwrap();
        let mut ran = protocol();
        ran[1] = CommandLog::new(
            "zypper -n rm examplepkg-devel",
            format!("removed{nul}\n"),
            "",
            0,
            1,
        );
        let v = with_regression(|t| t.replacen("removed\n", "removed\\x00\n", 1));
        let (mut s, buf, _wd) = session_with_log(&v, ran.clone()).await;
        run(&mut s, &["--json"]).await.unwrap();
        let out = json_out(&buf);
        assert_eq!(out["findings"], json!([]));
        assert_eq!(out["log_blocks"]["compared"], 4);

        // The block as mtui writes it now: sealed over the rendered text.
        let mut rendered = ran[1].clone();
        rendered.stdout = "removed\\x00\n".to_owned();
        let block = sealed_quoted(2, &rendered);
        let v = with_regression(|t| t.replacen(&quoted(2, &protocol()[1]), &block, 1));
        let (mut s, buf, _wd) = session_with_log(&v, ran).await;
        run(&mut s, &["--json"]).await.unwrap();
        let out = json_out(&buf);
        assert_eq!(out["findings"], json!([]), "{out}");
        assert_eq!(out["log_blocks"]["sealed"], 1, "{out}");
        assert_eq!(out["log_blocks"]["compared"], 4, "{out}");
    }

    /// Mutations caught: running the walk only in `local_check` instead of
    /// `check()`; pipeline text raised as an error ("2 errors").
    #[tokio::test]
    async fn the_server_copy_holding_a_control_character_is_an_error() {
        let nul = char::from_u32(0).unwrap();
        let mut v = finished_manual();
        v["comment"] = json!(format!("ok{nul}"));
        v["update"]["packager"] = json!(format!("p{nul}"));
        let server = MockServer::start().await;
        serve(
            &server,
            ResponseTemplate::new(200).set_body_string(v.to_string()),
        )
        .await;
        let (mut s, buf) = server_session(server.uri().as_str()).await;
        run_owing(&mut s, &["--source", "server", "--json"], "1 errors").await;
        let out = json_out(&buf);
        let findings = out["findings"].as_array().unwrap();
        assert!(
            findings.iter().any(|f| f["code"] == "control-character"
                && f["severity"] == "error"
                && f["pointer"] == "/comment"),
            "{out}"
        );
        assert!(
            findings
                .iter()
                .any(|f| f["code"] == "pipeline-control-character"
                    && f["severity"] == "warning"
                    && f["pointer"] == "/update/packager"),
            "{out}"
        );
    }

    /// 2026-01-01T00:00:00Z, the first install's time in the leftover tests.
    const INSTALLED: u64 = 1_767_225_600;

    /// Blocks quoted before entries carried a start time still pass, and
    /// blocks quoted now do too. Mutations caught: dropping the `unstamped`
    /// fallback (legacy blocks go unverified with `compared == 0`).
    #[tokio::test]
    async fn blocks_quoted_before_start_times_pass_report_check() {
        use std::time::{Duration, UNIX_EPOCH};
        let at = UNIX_EPOCH + Duration::from_millis(1_797_071_467_412);
        let ran: Vec<CommandLog> = protocol().into_iter().map(|e| e.with_started(at)).collect();
        let no_mismatch = |out: &Value| {
            let findings = out["findings"].as_array().unwrap();
            assert!(
                findings.iter().all(|f| f["code"] != "log-mismatch"),
                "{out}"
            );
            assert!(
                findings.iter().all(|f| f["code"] != "log-unverified"),
                "{out}"
            );
            assert!(
                out["log_blocks"]["compared"].as_u64().unwrap_or(0) > 0,
                "{out}"
            );
        };
        let doc = quoting(&ran, &[1, 2, 3, 4]);
        let (mut s, buf, _wd) = session_with_stamped_log(&doc, ran.clone(), &[], &[]).await;
        run(&mut s, &["--json"]).await.unwrap();
        no_mismatch(&json_out(&buf));

        let (s0, _b0) = with_marked_log(ran.clone(), &[], &[]).await;
        let mut stamped = Vec::new();
        for n in 1..=ran.len() {
            let v = s0
                .expand_log_refs(
                    RRID,
                    "/comment",
                    json!(format!("{{{{log:{HOST}:{n}}}}}")),
                    0,
                )
                .unwrap();
            stamped.push(v.as_str().unwrap().to_owned());
        }
        let mut doc = finished_manual();
        doc["testing"]["regression"]["comment"] = json!(format!(
            "Exercised examplepkg.\n\n{}\n",
            stamped.join("\n\n")
        ));
        let (mut s, buf, _wd) = session_with_stamped_log(&doc, ran, &[], &[]).await;
        run(&mut s, &["--json"]).await.unwrap();
        no_mismatch(&json_out(&buf));
    }

    fn prepare_run() -> CommandLog {
        CommandLog::new("zypper -n in -y examplepkg", "done\n", "", 0, 5)
    }

    fn mark_run(file: &str) -> CommandLog {
        CommandLog::new(
            format!("sh host_baseline_check.sh --mark {file}"),
            format!("leftover mark: 812 lines in {file}\n"),
            "",
            0,
            3,
        )
    }

    fn leftover_run(taken: &str) -> CommandLog {
        CommandLog::new(
            "sh host_baseline_check.sh --leftover /var/tmp/m1",
            format!("mark taken {taken}\nleftover since the mark: none\n"),
            "",
            0,
            3,
        )
    }

    /// [`finished_manual`] whose regression comment quotes `entries` of `ran`.
    fn quoting(ran: &[CommandLog], entries: &[usize]) -> Value {
        let blocks: Vec<String> = entries.iter().map(|&n| quoted(n, &ran[n - 1])).collect();
        let mut v = finished_manual();
        v["testing"]["regression"]["comment"] = json!(format!(
            "Exercised examplepkg.\n\n{}\n",
            blocks.join("\n\n")
        ));
        v
    }

    fn leftover_only(out: &Value) -> Vec<Value> {
        out["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["code"] == "leftover-mark-after-prepare")
            .cloned()
            .collect()
    }

    /// The `leftover-mark-after-prepare` findings of a local check of `ran`
    /// quoted whole, each `(n, when)` of `installs` stamped before entry `n`.
    async fn leftover_findings(ran: Vec<CommandLog>, installs: &[(usize, u64)]) -> Vec<Value> {
        let entries: Vec<usize> = (1..=ran.len()).collect();
        let doc = quoting(&ran, &entries);
        let (mut s, buf, _wd) = session_with_stamped_log(&doc, ran, &[], installs).await;
        let _ = run(&mut s, &["--json"]).await;
        leftover_only(&json_out(&buf))
    }

    fn leftover_finding(message: &str) -> Vec<Value> {
        vec![json!({
            "code": "leftover-mark-after-prepare",
            "severity": "warning",
            "pointer": "/testing/regression/comment",
            "message": message,
        })]
    }

    fn by_order(m: usize, k: usize, p: usize) -> String {
        format!(
            "{HOST} entry {m}: the mark of this leftover check was written by entry {k}, after \
             the host's first prepare or update (entry {p}), so the check cannot show their \
             packages gone; show those gone with `rpm -q`"
        )
    }

    fn by_clock(m: usize, taken: &str, when: &str) -> String {
        format!(
            "{HOST} entry {m}: the mark of this leftover check was taken {taken}, after the \
             host's first prepare or update (which ended {when} by this machine's clock; the \
             mark's time is the host's), so the check cannot show their packages gone; show \
             those gone with `rpm -q`"
        )
    }

    /// A mark run after the prepare decides even when the clocks say the mark
    /// is older. Mutation caught: judging by the clocks alone.
    #[tokio::test]
    async fn a_mark_run_after_the_prepare_warns_by_order() {
        let ran = vec![
            prepare_run(),
            mark_run("/var/tmp/m1"),
            leftover_run("2025-12-31T00:00:00Z"),
        ];
        assert_eq!(
            leftover_findings(ran, &[(1, INSTALLED)]).await,
            leftover_finding(&by_order(3, 2, 1))
        );
    }

    /// A mark run before the prepare decides even when the clocks say the
    /// mark is newer. Mutation caught: the clocks consulted although the
    /// mark run is in the log.
    #[tokio::test]
    async fn a_mark_run_before_the_prepare_is_clean_whatever_the_clocks() {
        let ran = vec![
            mark_run("/var/tmp/m1"),
            prepare_run(),
            leftover_run("2026-01-02T00:00:00Z"),
        ];
        assert_eq!(
            leftover_findings(ran, &[(2, INSTALLED)]).await,
            Vec::<Value>::new()
        );
    }

    /// With no mark run in the log the clocks decide, with 60 s of slack
    /// after the prepare's 5 s run ends. Mutations caught: `>=` for `>`, the
    /// slack dropped, or measured from the prepare's start.
    #[tokio::test]
    async fn without_a_mark_run_the_clocks_decide_past_the_slack() {
        let ran = |taken: &str| vec![prepare_run(), leftover_run(taken)];
        assert_eq!(
            leftover_findings(ran("2026-01-01T00:01:06Z"), &[(1, INSTALLED)]).await,
            leftover_finding(&by_clock(2, "2026-01-01T00:01:06Z", "2026-01-01T00:00:05Z"))
        );
        assert_eq!(
            leftover_findings(ran("2026-01-01T00:01:05Z"), &[(1, INSTALLED)]).await,
            Vec::<Value>::new()
        );
    }

    /// A first update that timed out ends after its recorded wait, so a mark
    /// taken while it was still running predates it like any other.
    /// Mutation caught: a failed entry's runtime read as `0`.
    #[tokio::test]
    async fn a_timed_out_first_update_ends_after_its_wait() {
        let timed_out = CommandLog::new("zypper -n patch", "", "", -1, 300).with_flags(false, true);
        let ran = |taken: &str| vec![timed_out.clone(), leftover_run(taken)];
        assert_eq!(
            leftover_findings(ran("2026-01-01T00:03:20Z"), &[(1, INSTALLED)]).await,
            Vec::<Value>::new()
        );
        assert_eq!(
            leftover_findings(ran("2026-01-01T00:06:01Z"), &[(1, INSTALLED)]).await,
            leftover_finding(&by_clock(2, "2026-01-01T00:06:01Z", "2026-01-01T00:05:00Z"))
        );
    }

    /// An unknown mark time is judged only by order. Mutation caught: an
    /// unknown time read as after the prepare, or stopping the order path.
    #[tokio::test]
    async fn an_unknown_mark_time_is_judged_only_by_order() {
        assert_eq!(
            leftover_findings(
                vec![prepare_run(), leftover_run("unknown")],
                &[(1, INSTALLED)]
            )
            .await,
            Vec::<Value>::new()
        );
        assert_eq!(
            leftover_findings(
                vec![
                    prepare_run(),
                    mark_run("/var/tmp/m1"),
                    leftover_run("unknown")
                ],
                &[(1, INSTALLED)]
            )
            .await,
            leftover_finding(&by_order(3, 2, 1))
        );
    }

    /// A host this session never prepared or updated is not judged.
    /// Mutation caught: a missing stamp read as one at entry 1, time 0.
    #[tokio::test]
    async fn a_host_never_prepared_here_is_not_judged() {
        let ran = vec![
            mark_run("/var/tmp/m1"),
            leftover_run("2026-01-02T00:00:00Z"),
        ];
        assert_eq!(leftover_findings(ran, &[]).await, Vec::<Value>::new());
    }

    /// The last mark run before the check decides, and one after it is
    /// ignored. Mutations caught: the first mark run taken, or one after the
    /// check counted.
    #[tokio::test]
    async fn the_last_mark_run_before_the_check_decides() {
        let remark = CommandLog::new(
            "sh host_baseline_check.sh --mark /var/tmp/m1 # again",
            "leftover mark: 815 lines in /var/tmp/m1\n",
            "",
            0,
            3,
        );
        let ran = vec![
            mark_run("/var/tmp/m1"),
            prepare_run(),
            remark,
            leftover_run("2025-12-31T00:00:00Z"),
        ];
        assert_eq!(
            leftover_findings(ran, &[(2, INSTALLED)]).await,
            leftover_finding(&by_order(4, 3, 2))
        );
        let ran = vec![
            prepare_run(),
            leftover_run("2025-12-31T00:00:00Z"),
            mark_run("/var/tmp/m1"),
        ];
        assert_eq!(
            leftover_findings(ran, &[(1, INSTALLED)]).await,
            Vec::<Value>::new()
        );
    }

    /// Only a mark run of the file the check compares with counts. Mutation
    /// caught: the mark run's file ignored.
    #[tokio::test]
    async fn only_a_mark_run_of_the_checked_file_counts() {
        let ran = vec![
            mark_run("/var/tmp/m1"),
            prepare_run(),
            mark_run("/var/tmp/m2"),
            leftover_run("2025-12-31T00:00:00Z"),
        ];
        assert_eq!(
            leftover_findings(ran, &[(2, INSTALLED)]).await,
            Vec::<Value>::new()
        );
        let ran = vec![
            mark_run("/var/tmp/m2"),
            prepare_run(),
            mark_run("/var/tmp/m1"),
            leftover_run("2025-12-31T00:00:00Z"),
        ];
        assert_eq!(
            leftover_findings(ran, &[(2, INSTALLED)]).await,
            leftover_finding(&by_order(4, 3, 2))
        );
    }

    /// A check whose command names no file pairs with no mark run, not with
    /// every entry that wrote none. Mutation caught: the missing file
    /// matching a missing mark.
    #[tokio::test]
    async fn a_check_naming_no_file_pairs_with_no_mark_run() {
        let check = CommandLog::new(
            "sh check_leftovers.sh",
            "mark taken 2025-12-31T00:00:00Z\nleftover since the mark: none\n",
            "",
            0,
            3,
        );
        let ran = vec![prepare_run(), check];
        assert_eq!(
            leftover_findings(ran, &[(1, INSTALLED)]).await,
            Vec::<Value>::new()
        );
    }

    /// The first stamp is the one judged against, a later update's ignored.
    /// Mutation caught: a later stamp replacing the first.
    #[tokio::test]
    async fn the_first_of_two_stamps_is_judged() {
        let ran = vec![
            prepare_run(),
            mark_run("/var/tmp/m1"),
            CommandLog::new("zypper -n patch -t patch x", "done\n", "", 0, 9),
            leftover_run("2025-12-31T00:00:00Z"),
        ];
        assert_eq!(
            leftover_findings(ran, &[(1, INSTALLED), (3, INSTALLED + 600)]).await,
            leftover_finding(&by_order(4, 2, 1))
        );
    }

    /// A mark time in RFC 3339 with an offset is read too. Mutation caught:
    /// only the helper's `Z` form parsed.
    #[tokio::test]
    async fn an_rfc3339_mark_time_is_read() {
        let ran = vec![prepare_run(), leftover_run("2026-01-01T01:05:00+01:00")];
        assert_eq!(
            leftover_findings(ran, &[(1, INSTALLED)]).await,
            leftover_finding(&by_clock(2, "2026-01-01T00:05:00Z", "2026-01-01T00:00:05Z"))
        );
    }

    /// The helper's failing `--leftover` output as it prints it. Mutation
    /// caught: only a `leftover since the mark: none` line read as a check.
    #[tokio::test]
    async fn the_helpers_failing_output_is_judged() {
        let check = CommandLog::new(
            "sh /tmp/host_baseline_check.sh --leftover /var/lib/qam-1.mark",
            "host: host-x86-1   kernel: 6.4.0-150600.23.25-default\n\
             boot-critical: core-ok\n\
             mark taken 2026-01-01T00:05:00Z\n\
             leftover since the mark:\n  + pkg examplepkg-devel\n\
             !! baseline FAILED: packages left since the mark\n",
            "",
            1,
            41,
        );
        assert_eq!(
            leftover_findings(vec![prepare_run(), check], &[(1, INSTALLED)]).await,
            leftover_finding(&by_clock(2, "2026-01-01T00:05:00Z", "2026-01-01T00:00:05Z"))
        );
    }

    fn vacuous(m: usize, k: Option<usize>) -> Value {
        let from = match k {
            Some(k) => format!("by the entry right before it ({k})"),
            None => "in the same command".to_owned(),
        };
        json!({
            "code": "leftover-vacuous",
            "severity": "warning",
            "pointer": "/testing/regression/comment",
            "message": format!(
                "{HOST} entry {m}: the leftover check compares with a mark written {from}, so \
                 nothing ran in between and the check shows nothing; take the mark before \
                 prepare and check after the cleanup"
            ),
        })
    }

    /// The `leftover-vacuous` and `leftover-mark-after-prepare` findings of
    /// a local check of `ran` quoted whole.
    async fn leftover_rules(ran: Vec<CommandLog>, installs: &[(usize, u64)]) -> Vec<Value> {
        let entries: Vec<usize> = (1..=ran.len()).collect();
        let doc = quoting(&ran, &entries);
        let (mut s, buf, _wd) = session_with_stamped_log(&doc, ran, &[], installs).await;
        let _ = run(&mut s, &["--json"]).await;
        let out = json_out(&buf);
        let mut found: Vec<Value> = out["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| {
                f["code"] == "leftover-vacuous" || f["code"] == "leftover-mark-after-prepare"
            })
            .cloned()
            .collect();
        found.sort_by_key(|f| f["code"].as_str().unwrap().to_owned());
        found
    }

    /// A check run right after its mark shows nothing. Mutation caught: the
    /// rule dropped, or the entry before the mark taken as the pair.
    #[tokio::test]
    async fn a_check_right_after_its_mark_is_vacuous() {
        let ran = vec![mark_run("/var/tmp/m1"), leftover_run("unknown")];
        assert_eq!(leftover_rules(ran, &[]).await, vec![vacuous(2, Some(1))]);
    }

    /// Mutation caught: any earlier mark run read as right before.
    #[tokio::test]
    async fn a_check_with_an_entry_after_its_mark_is_not_vacuous() {
        let ran = vec![
            mark_run("/var/tmp/m1"),
            prepare_run(),
            leftover_run("unknown"),
        ];
        assert_eq!(leftover_rules(ran, &[]).await, Vec::<Value>::new());
    }

    /// A mark and a check in one command are vacuous; a check before a
    /// fresh mark in one command is not. Mutations caught: the same-command
    /// case dropped, or the order of its lines ignored.
    #[tokio::test]
    async fn a_mark_and_check_in_one_command_are_vacuous() {
        let both = |stdout: &str| {
            CommandLog::new(
                "sh h.sh --mark /var/tmp/m1; sh host_baseline_check.sh --leftover /var/tmp/m1",
                stdout,
                "",
                0,
                6,
            )
        };
        let ran = vec![both(
            "leftover mark: 812 lines in /var/tmp/m1\nmark taken unknown\n\
             leftover since the mark: none\n",
        )];
        assert_eq!(leftover_rules(ran, &[]).await, vec![vacuous(1, None)]);
        let ran = vec![both(
            "mark taken unknown\nleftover since the mark: none\n\
             leftover mark: 812 lines in /var/tmp/m1\n",
        )];
        assert_eq!(leftover_rules(ran, &[]).await, Vec::<Value>::new());
    }

    /// Mutation caught: a mark run of another file paired with the check.
    #[tokio::test]
    async fn a_mark_of_another_file_is_not_vacuous() {
        let ran = vec![mark_run("/var/tmp/m2"), leftover_run("unknown")];
        assert_eq!(leftover_rules(ran, &[]).await, Vec::<Value>::new());
    }

    /// A check right after a mark taken after the prepare trips both rules.
    /// Mutation caught: one rule's finding suppressing the other's.
    #[tokio::test]
    async fn both_leftover_rules_fire_on_one_block() {
        let ran = vec![
            prepare_run(),
            mark_run("/var/tmp/m1"),
            leftover_run("unknown"),
        ];
        let mut want = leftover_finding(&by_order(3, 2, 1));
        want.push(vacuous(3, Some(2)));
        assert_eq!(leftover_rules(ran, &[(1, INSTALLED)]).await, want);
    }

    const FROM_QUOTES: &str =
        " (judged from the quoted entry numbers: this copy's host log is not in this session)";

    /// Both leftover findings of [`both_leftover_rules_fire_on_one_block`]'s
    /// blocks, judged from their entry numbers.
    fn judged_from_quotes() -> Vec<Value> {
        let mut want = leftover_finding(&format!(
            "{HOST} entry 3: the leftover check's mark was written by entry 2, after the \
             prepare or update of entry 1, so it cannot show their packages gone; show them \
             gone with `rpm -q`{FROM_QUOTES}"
        ));
        let mut vacuous = vacuous(3, Some(2));
        vacuous["message"] = json!(format!(
            "{HOST} entry 3: the leftover check's mark was written by the entry right before it \
             (2), so nothing ran in between and it shows nothing; take the mark before \
             prepare{FROM_QUOTES}"
        ));
        want.push(vacuous);
        want
    }

    fn leftover_codes(out: &Value) -> Vec<Value> {
        let mut found: Vec<Value> = out["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| {
                f["code"] == "leftover-vacuous" || f["code"] == "leftover-mark-after-prepare"
            })
            .cloned()
            .collect();
        found.sort_by_key(|f| f["code"].as_str().unwrap().to_owned());
        found
    }

    /// [`quoting`] with every block sealed, as this mtui writes them.
    fn sealed_quoting(ran: &[CommandLog]) -> Value {
        let entries: Vec<usize> = (1..=ran.len()).collect();
        let mut v = quoting(ran, &entries);
        let text = v["testing"]["regression"]["comment"].as_str().unwrap();
        let text = (0..ran.len()).fold(text.to_owned(), |t, i| {
            t.replacen(&quoted(i + 1, &ran[i]), &sealed_quoted(i + 1, &ran[i]), 1)
        });
        v["testing"]["regression"]["comment"] = json!(text);
        v
    }

    /// A seal compares a server copy's block with its own text, not with a
    /// protocol, so a sealed block is judged from its entry number too.
    /// Mutations caught: the server copy's blocks not judged, or its sealed
    /// blocks taken as judged.
    #[tokio::test]
    async fn the_server_copy_is_judged_from_entry_numbers() {
        let ran = vec![
            prepare_run(),
            mark_run("/var/tmp/m1"),
            leftover_run("unknown"),
        ];
        for (doc, sealed) in [(quoting(&ran, &[1, 2, 3]), 0), (sealed_quoting(&ran), 3)] {
            let server = MockServer::start().await;
            serve(
                &server,
                ResponseTemplate::new(200).set_body_string(doc.to_string()),
            )
            .await;
            let (mut s, buf) = server_session(&server.uri()).await;
            let _ = run(&mut s, &["--source", "server", "--json"]).await;
            let out = json_out(&buf);
            assert_eq!(out["log_blocks"]["sealed"], sealed, "{out}");
            assert_eq!(leftover_codes(&out), judged_from_quotes(), "{out}");
        }
    }

    /// A block whose seal broke on a host the protocol compared is its
    /// `log-mismatch` alone: the protocol skips it, and its edited text is
    /// not judged from the quotes either. Mutation caught: the compared
    /// filter keyed on the blocks the protocol judged, not on their hosts.
    #[tokio::test]
    async fn a_broken_seal_on_a_compared_host_is_not_judged_from_the_quotes() {
        let ran = vec![
            prepare_run(),
            mark_run("/var/tmp/m1"),
            leftover_run("unknown"),
        ];
        let mut doc = sealed_quoting(&ran);
        let text = doc["testing"]["regression"]["comment"]
            .as_str()
            .unwrap()
            .replacen("mark taken unknown", "mark taken earlier", 1);
        doc["testing"]["regression"]["comment"] = json!(text);
        let (mut s, buf, _wd) = session_with_log(&doc, ran).await;
        let _ = run(&mut s, &["--json"]).await;
        let out = json_out(&buf);
        assert_eq!(out["log_blocks"]["compared"], 3, "{out}");
        assert_eq!(out["log_blocks"]["sealed"], 2, "{out}");
        assert!(
            out["findings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["code"] == "log-mismatch"),
            "{out}"
        );
        assert_eq!(leftover_codes(&out), Vec::<Value>::new(), "{out}");
    }

    /// After a restart the host's log is empty, so the document decides.
    /// Mutation caught: the local copy's uncompared blocks not judged.
    #[tokio::test]
    async fn a_host_without_a_session_log_is_judged_from_the_document() {
        let ran = vec![
            prepare_run(),
            mark_run("/var/tmp/m1"),
            leftover_run("unknown"),
        ];
        let (mut s, buf, _wd) = session_with_log(&quoting(&ran, &[1, 2, 3]), Vec::new()).await;
        let _ = run(&mut s, &["--json"]).await;
        let out = json_out(&buf);
        assert_eq!(out["log_blocks"]["compared"], 0, "{out}");
        assert_eq!(leftover_codes(&out), judged_from_quotes(), "{out}");
    }

    /// After a restart the host's log may already hold an entry of its own
    /// that no block matches; the host is not compared, so the document
    /// decides. Mutation caught: the host marked compared before a block of
    /// it matched.
    #[tokio::test]
    async fn a_host_whose_log_no_block_matches_is_judged_from_the_document() {
        let ran = vec![
            prepare_run(),
            mark_run("/var/tmp/m1"),
            leftover_run("unknown"),
        ];
        let since = vec![CommandLog::new("uname -r", "6.4.0\n", "", 0, 1)];
        let (mut s, buf, _wd) = session_with_log(&quoting(&ran, &[1, 2, 3]), since).await;
        let _ = run(&mut s, &["--json"]).await;
        let out = json_out(&buf);
        assert_eq!(out["log_blocks"]["compared"], 0, "{out}");
        assert_eq!(leftover_codes(&out), judged_from_quotes(), "{out}");
    }

    /// A block the protocol matched is judged from the protocol alone,
    /// though the document would flag it too. Mutation caught: the
    /// document's findings not filtered by the compared blocks.
    #[tokio::test]
    async fn a_block_the_protocol_matched_is_judged_once() {
        let ran = vec![mark_run("/var/tmp/m1"), leftover_run("unknown")];
        assert_eq!(leftover_rules(ran, &[]).await, vec![vacuous(2, Some(1))]);
    }

    /// One host compared (quoted by its short name), one restarted, quoting
    /// the same entry numbers: each gets its own finding. Mutations caught:
    /// the compared filter matching every host, or only on the exact name.
    #[tokio::test]
    async fn a_compared_host_does_not_hide_another_hosts_entries() {
        use mtui_hosts::{MockConnection, Target};
        use mtui_types::enums::TargetState;
        const SHORT: &str = "host-x86-1";
        const OTHER: &str = "host-arm-1.suse.de";
        let ran = vec![mark_run("/var/tmp/m1"), leftover_run("unknown")];
        let blocks = |host: &str| -> Vec<String> {
            ran.iter()
                .enumerate()
                .map(|(i, e)| {
                    quoted(i + 1, e).replace(
                        &format!("{HOST} (log:{HOST}:"),
                        &format!("{host} (log:{host}:"),
                    )
                })
                .collect()
        };
        let mut doc = finished_manual();
        doc["testing"]["regression"]["comment"] = json!(format!(
            "Exercised examplepkg.\n\n{}\n\n{}\n",
            blocks(SHORT).join("\n\n"),
            blocks(OTHER).join("\n\n")
        ));
        let (mut s, buf, _wd) = session_with_log(&doc, ran.clone()).await;
        s.targets_mut().add(Target::with_connection(
            OTHER,
            TargetState::Enabled,
            Box::new(MockConnection::new(OTHER)),
        ));
        let _ = run(&mut s, &["--json"]).await;
        let out = json_out(&buf);
        assert_eq!(out["log_blocks"]["compared"], 2, "{out}");
        let messages: Vec<String> = leftover_codes(&out)
            .iter()
            .map(|f| {
                format!(
                    "{} {}",
                    f["code"].as_str().unwrap(),
                    f["message"].as_str().unwrap()
                )
            })
            .collect();
        assert_eq!(
            messages,
            [
                format!(
                    "leftover-vacuous {SHORT} entry 2: the leftover check compares with a mark \
                     written by the entry right before it (1), so nothing ran in between and the \
                     check shows nothing; take the mark before prepare and check after the cleanup"
                ),
                format!(
                    "leftover-vacuous {OTHER} entry 2: the leftover check's mark was written by \
                     the entry right before it (1), so nothing ran in between and it shows \
                     nothing; take the mark before prepare{FROM_QUOTES}"
                ),
            ],
            "{out}"
        );
    }

    /// The skill quotes the check without its `mark taken` line; the entry
    /// still has it. Mutation caught: reading the quoted block, not the entry.
    #[tokio::test]
    async fn a_trimmed_quote_is_judged_from_its_entry() {
        let ran = vec![prepare_run(), leftover_run("2026-01-01T00:05:00Z")];
        let e = &ran[1];
        let block = format!(
            "```text\n{HOST} (log:{HOST}:2)\n$ {}\n[... 1 line cut by mtui ...]\n\
             leftover since the mark: none\n[exit code 0, runtime 3 s]\n```",
            e.command
        );
        let mut doc = finished_manual();
        doc["testing"]["regression"]["comment"] = json!(format!("Checked.\n\n{block}\n"));
        let (mut s, buf, _wd) = session_with_stamped_log(&doc, ran, &[], &[(1, INSTALLED)]).await;
        let _ = run(&mut s, &["--json"]).await;
        let out = json_out(&buf);
        assert_eq!(out["log_blocks"]["compared"], 1, "{out}");
        assert_eq!(
            leftover_only(&out),
            leftover_finding(&by_clock(2, "2026-01-01T00:05:00Z", "2026-01-01T00:00:05Z"))
        );
    }

    /// The same entry quoted in two fields is one finding, at the first.
    /// Mutation caught: no dedupe.
    #[tokio::test]
    async fn an_entry_quoted_twice_is_one_finding() {
        let ran = vec![
            prepare_run(),
            mark_run("/var/tmp/m1"),
            leftover_run("2025-12-31T00:00:00Z"),
        ];
        let mut doc = quoting(&ran, &[1, 2, 3]);
        doc["testing"]["install"]["comment"] = json!(format!(
            "{}\n\n{}\n",
            doc["testing"]["install"]["comment"].as_str().unwrap(),
            quoted(3, &ran[2])
        ));
        let (mut s, buf, _wd) = session_with_stamped_log(&doc, ran, &[], &[(1, INSTALLED)]).await;
        let _ = run(&mut s, &["--json"]).await;
        let found = leftover_only(&json_out(&buf));
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0]["message"], json!(by_order(3, 2, 1)));
    }

    /// A block that differs from its entry is a mismatch and nothing more.
    /// Mutation caught: judging blocks that do not match.
    #[tokio::test]
    async fn a_differing_leftover_block_is_only_a_mismatch() {
        let ran = vec![
            prepare_run(),
            mark_run("/var/tmp/m1"),
            leftover_run("2025-12-31T00:00:00Z"),
        ];
        let doc = quoting(&ran, &[1, 2, 3]);
        let text = doc["testing"]["regression"]["comment"].as_str().unwrap();
        let mut doc = doc.clone();
        doc["testing"]["regression"]["comment"] = json!(text.replacen(
            "leftover since the mark: none",
            "leftover since the mark: nothing",
            1
        ));
        let (mut s, buf, _wd) = session_with_stamped_log(&doc, ran, &[], &[(1, INSTALLED)]).await;
        let _ = run(&mut s, &["--json"]).await;
        let out = json_out(&buf);
        assert_eq!(leftover_only(&out), Vec::<Value>::new(), "{out}");
        assert!(codes(&out).contains(&"log-mismatch"), "{out}");
    }

    /// A removed host's retained log keeps its stamp. Mutation caught: the
    /// stamp not carried into the retained log.
    #[tokio::test]
    async fn a_removed_host_is_still_judged() {
        use crate::commands::removehost::RemoveHost;
        let ran = vec![
            prepare_run(),
            mark_run("/var/tmp/m1"),
            leftover_run("2025-12-31T00:00:00Z"),
        ];
        let doc = quoting(&ran, &[1, 2, 3]);
        let (mut s, buf, _wd) = session_with_stamped_log(&doc, ran, &[], &[(1, INSTALLED)]).await;
        RemoveHost
            .call(&mut s, &matches(&RemoveHost, &[]))
            .await
            .unwrap();
        assert!(s.targets().is_empty());
        let _ = run(&mut s, &["--json"]).await;
        let contents = buf.contents();
        let out: Value = serde_json::from_str(contents.trim().lines().last().unwrap()).unwrap();
        assert_eq!(leftover_only(&out), leftover_finding(&by_order(3, 2, 1)));
    }

    const ISSUE: &str = "/issues/bsc#1234567/comment";

    /// [`finished_manual`] whose issue has `status` and quotes the protocol
    /// entries `entries`; one past the protocol quotes entry 1 under its number.
    fn issue_quoting(status: &str, entries: &[usize]) -> Value {
        let ran = protocol();
        let blocks: Vec<String> = entries
            .iter()
            .map(|&n| quoted(n, ran.get(n - 1).unwrap_or(&ran[0])))
            .collect();
        let mut v = finished_manual();
        let issue = &mut v["issues"]["bsc#1234567"];
        issue["status"] = json!(status);
        issue["comment"] = json!(format!("Reproduced.\n\n{}\n", blocks.join("\n\n")));
        v
    }

    /// The `fix-evidence-one-build` findings of a local check of `doc`, its
    /// host's protocol marked with `marks`.
    async fn one_build(doc: &Value, marks: &[(usize, Build)]) -> Vec<Value> {
        let (mut s, buf, _wd) = session_with_marked_log(doc, protocol(), marks).await;
        let _ = run(&mut s, &["--json"]).await;
        let out = json_out(&buf);
        out["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["code"] == "fix-evidence-one-build")
            .cloned()
            .collect()
    }

    fn one_build_finding(message: &str) -> Vec<Value> {
        vec![json!({
            "code": "fix-evidence-one-build",
            "severity": "warning",
            "pointer": ISSUE,
            "message": message,
        })]
    }

    const NO_UPDATE_RUN: &str = "FIXED, but none of its 2 quoted block(s) ran on the update \
        (after a host's `update` and before any `downgrade` in this session): they ran on the \
        released build; quote the reproducer on the released build and on the update";

    /// Blocks run before the host's update, or on a host never updated in
    /// this session, show only the released build. Mutation caught: the rule
    /// deleted, or reading the entry after the one named.
    #[tokio::test]
    async fn a_fixed_issue_quoting_only_the_released_build_warns() {
        let doc = issue_quoting("FIXED", &[1, 2]);
        assert_eq!(
            one_build(&doc, &[(3, Build::Update)]).await,
            one_build_finding(NO_UPDATE_RUN)
        );
        assert_eq!(one_build(&doc, &[]).await, one_build_finding(NO_UPDATE_RUN));
    }

    /// Mutation caught: an update block read as a pair on its own.
    #[tokio::test]
    async fn a_fixed_issue_quoting_only_the_update_warns() {
        let doc = issue_quoting("FIXED", &[1, 2]);
        assert_eq!(
            one_build(&doc, &[(1, Build::Update)]).await,
            one_build_finding(
                "FIXED, but all 2 of its quoted block(s) ran on the update (after a host's \
                 `update` and before any `downgrade` in this session), none on the released \
                 build or after a rollback; quote the reproducer on the released build and on \
                 the update"
            )
        );
    }

    /// The entry right after the update's mark runs on the update, the one
    /// before it on the released build. Mutations caught: the rule firing on
    /// a pair, or the boundary off by one either way.
    #[tokio::test]
    async fn a_released_and_an_update_block_are_a_pair() {
        let marks = [(2, Build::Update)];
        let (mut s, buf, _wd) =
            session_with_marked_log(&issue_quoting("FIXED", &[1, 2]), protocol(), &marks).await;
        run(&mut s, &["--json"]).await.unwrap();
        assert_eq!(json_out(&buf)["findings"], json!([]));
        assert_eq!(
            one_build(&issue_quoting("FIXED", &[1]), &marks).await,
            one_build_finding(&NO_UPDATE_RUN.replace("its 2", "its 1"))
        );
        assert_eq!(
            one_build(&issue_quoting("FIXED", &[2]), &marks).await,
            one_build_finding(
                "FIXED, but all 1 of its quoted block(s) ran on the update (after a host's \
                 `update` and before any `downgrade` in this session), none on the released \
                 build or after a rollback; quote the reproducer on the released build and on \
                 the update"
            )
        );
    }

    /// After a downgrade a block runs on the rolled-back build: beside an
    /// update block it is a pair, beside a released one it is not. Mutation
    /// caught: a rolled-back block read as the update.
    #[tokio::test]
    async fn a_rolled_back_block_pairs_only_with_the_update() {
        let marks = [(2, Build::Update), (3, Build::RolledBack)];
        assert_eq!(
            one_build(&issue_quoting("FIXED", &[2, 3]), &marks).await,
            Vec::<Value>::new()
        );
        assert_eq!(
            one_build(&issue_quoting("FIXED", &[1, 3]), &marks).await,
            one_build_finding(&NO_UPDATE_RUN.replace(
                "released build; quote",
                "released and rolled back builds; quote"
            ))
        );
    }

    /// Mutation caught: the status check dropped.
    #[tokio::test]
    async fn an_issue_not_fixed_is_not_judged() {
        let doc = issue_quoting("NOT_FIXED", &[1, 2]);
        assert_eq!(
            one_build(&doc, &[(3, Build::Update)]).await,
            Vec::<Value>::new()
        );
    }

    /// A block not matched to this session's protocol ran on a build nobody
    /// knows, so the issue is not judged. Mutation caught: the unknown block
    /// skipped instead of stopping the rule.
    #[tokio::test]
    async fn an_issue_with_a_block_of_unknown_build_is_not_judged() {
        let doc = issue_quoting("FIXED", &[1, 9]);
        assert_eq!(
            one_build(&doc, &[(3, Build::Update)]).await,
            Vec::<Value>::new()
        );
        let doc = issue_quoting("FIXED", &[1]);
        assert_eq!(
            one_build(&doc, &[(3, Build::Update)]).await.len(),
            1,
            "the same issue without the unknown block is judged"
        );
    }

    /// A block that matches its entry can still have run on a build mtui could
    /// not tell. Mutation caught: the unknown build judged like a known one.
    #[tokio::test]
    async fn an_issue_quoting_a_run_on_an_unknown_build_is_not_judged() {
        for before in [Build::Released, Build::Update] {
            let marks = [(1, before), (2, Build::Unknown)];
            assert_eq!(
                one_build(&issue_quoting("FIXED", &[1, 2]), &marks).await,
                Vec::<Value>::new(),
                "{before:?}"
            );
            assert_eq!(
                one_build(&issue_quoting("FIXED", &[1]), &marks).await.len(),
                1,
                "{before:?}"
            );
        }
    }

    /// The server copy is never compared with the protocol, so no block's
    /// build is known. Mutation caught: judging the server copy's blocks.
    #[tokio::test]
    async fn the_server_copy_is_not_judged_for_builds() {
        let doc = issue_quoting("FIXED", &[1, 2]);
        let (mut s, buf, _wd) =
            session_with_marked_log(&doc, protocol(), &[(3, Build::Update)]).await;
        let server = MockServer::start().await;
        serve(
            &server,
            ResponseTemplate::new(200).set_body_string(doc.to_string()),
        )
        .await;
        artifacts(json!([])).mount(&server).await;
        s.config.teregen_api_v2 = server.uri();
        let _ = run(&mut s, &["--source", "server", "--json"]).await;
        let out = json_out(&buf);
        assert_eq!(out["source"], "server", "{out}");
        assert!(
            out["findings"]
                .as_array()
                .unwrap()
                .iter()
                .all(|f| f["code"] != "fix-evidence-one-build"),
            "{out}"
        );
        assert_eq!(out["log_blocks"]["not_compared"], 6, "{out}");
    }

    /// Mutation caught: reading an entry past the end of the log as clean.
    #[tokio::test]
    async fn a_block_naming_no_entry_is_unverified() {
        let v = with_regression(|t| {
            t.replacen(
                "(log:host-x86-1.suse.de:4)",
                "(log:host-x86-1.suse.de:9)",
                1,
            )
        });
        let (mut s, buf, _wd) = session_with_protocol(&v).await;
        run(&mut s, &["--json"]).await.unwrap();
        let out = json_out(&buf);
        assert_eq!(
            out["findings"],
            json!([{
                "code": "log-unverified",
                "severity": "warning",
                "pointer": "/testing/regression/comment",
                "message": format!(
                    "{HOST} entry 9: the host's log in this session holds 4 entries; quote the \
                     entry again from it"
                ),
            }]),
            "{out}"
        );
    }

    /// Mutation caught: reading a block whose `$` line is not the entry's
    /// command as unverified, while another block of the host matches.
    #[tokio::test]
    async fn a_block_quoting_another_command_is_a_log_mismatch_error() {
        let v = with_regression(|t| {
            t.replacen(
                "$ zypper -n rm examplepkg-devel",
                "$ zypper -n rm examplepkg-doc",
                1,
            )
        });
        let (mut s, buf, _wd) = session_with_protocol(&v).await;
        run(&mut s, &["--json"]).await.unwrap_err();
        let out = json_out(&buf);
        assert_eq!(out["ok"], false, "{out}");
        assert_eq!(
            out["findings"],
            json!([{
                "code": "log-mismatch",
                "severity": "error",
                "pointer": "/testing/regression/comment",
                "message": format!(
                    "{HOST} entry 2: the quoted command differs from the one the command \
                     protocol records there"
                ),
            }]),
            "{out}"
        );
        assert_eq!(
            out["log_blocks"],
            json!({"quoted": 4, "sealed": 0, "compared": 4, "from_kept": 0, "not_compared": 0, "reasons": []})
        );
    }

    /// A disabled host's run records an entry with no command, which no
    /// reference can quote. Mutation caught: reading it as a mismatch.
    #[tokio::test]
    async fn a_block_naming_an_entry_that_ran_nothing_is_unverified() {
        let block = quoted(
            5,
            &CommandLog::new("systemctl --failed", "1\n2\n3\n4\n", "", 0, 1),
        );
        let v = with_regression(|t| format!("{}\n{block}\n", t.trim_end()));
        let (mut s, buf, _wd) = session_with_protocol(&v).await;
        let set = |s: &mut Session, state| s.targets_mut().get_mut(HOST).unwrap().set_state(state);
        set(&mut s, mtui_types::enums::TargetState::Disabled);
        s.targets_mut().run("systemctl --failed").await;
        set(&mut s, mtui_types::enums::TargetState::Enabled);
        run(&mut s, &["--json"]).await.unwrap();
        let out = json_out(&buf);
        assert_eq!(
            out["findings"],
            json!([{
                "code": "log-unverified",
                "severity": "warning",
                "pointer": "/testing/regression/comment",
                "message": format!(
                    "{HOST} entry 5: the command protocol records no command there, as a \
                     disabled host ran nothing, so no block can quote it"
                ),
            }]),
            "{out}"
        );
    }

    /// After a restart the host is attached again with an empty log.
    /// Mutations caught: counting its blocks as compared and each
    /// unverified, or skipping them without a finding.
    #[tokio::test]
    async fn a_host_with_an_empty_log_is_not_compared() {
        let (mut s, buf, _wd) = session_with_log(&finished_manual(), Vec::new()).await;
        run(&mut s, &["--json"]).await.unwrap();
        let out = json_out(&buf);
        assert_eq!(
            out["findings"],
            json!([{
                "code": "log-unverified",
                "severity": "warning",
                "pointer": "/testing/regression/comment",
                "message": format!(
                    "{HOST}: the host has no command log, in this session or kept from an \
                     earlier one, so its 4 quoted block(s) cannot be compared with what ran"
                ),
            }]),
            "{out}"
        );
        assert_eq!(
            out["log_blocks"],
            json!({"quoted": 4, "sealed": 0, "compared": 0, "from_kept": 0, "not_compared": 4, "reasons": ["no-session-log"]})
        );
        let (mut s, buf, _wd) = session_with_log(&finished_manual(), Vec::new()).await;
        run(&mut s, &[]).await.unwrap();
        let out = buf.contents();
        assert_eq!(
            out.lines().nth(1),
            Some(
                "note: 4 of 4 log-referenced blocks not compared with the command protocol: \
                 their hosts have no command log, in this session or kept from an earlier \
                 one, so what ran is unknown"
            ),
            "{out}"
        );
    }

    /// A restarted host ran other commands since; none of its blocks
    /// matches. Mutations caught: flagging each block instead, or nothing.
    #[tokio::test]
    async fn a_host_whose_log_holds_none_of_its_blocks_is_not_compared() {
        let ran = vec![
            CommandLog::new("uname -r", "6.4.0\n", "", 0, 1),
            CommandLog::new("zypper -n lr", "repos\n", "", 0, 1),
            CommandLog::new("rpm -qa", "a\nb\n", "", 0, 1),
        ];
        let (mut s, buf, _wd) = session_with_log(&finished_manual(), ran).await;
        run(&mut s, &["--json"]).await.unwrap();
        let out = json_out(&buf);
        assert_eq!(
            out["findings"],
            json!([{
                "code": "log-unverified",
                "severity": "warning",
                "pointer": "/testing/regression/comment",
                "message": format!(
                    "{HOST}: none of the host's logs, this session's or kept ones, holds any \
                     of its 4 quoted block(s), so they cannot be compared with what ran"
                ),
            }]),
            "{out}"
        );
        assert_eq!(
            out["log_blocks"],
            json!({"quoted": 4, "sealed": 0, "compared": 0, "from_kept": 0, "not_compared": 4, "reasons": ["other-session"]})
        );
        let (mut s, buf, _wd) =
            session_with_log(&finished_manual(), protocol()[..1].to_vec()).await;
        run(&mut s, &["--json"]).await.unwrap();
        let out = json_out(&buf);
        let codes: Vec<&Value> = out["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| &f["code"])
            .collect();
        assert_eq!(
            codes,
            ["log-unverified", "log-unverified", "log-unverified"],
            "one matching block makes the host's blocks judged strictly: {out}"
        );
    }

    /// Mutation caught: a forged header for a host this template never had
    /// ending in a clean count.
    #[tokio::test]
    async fn a_block_of_a_host_unknown_to_the_template_is_a_warning() {
        let v = with_regression(|t| t.replace(HOST, "forged.suse.de"));
        let (mut s, buf, _wd) = session_with_protocol(&v).await;
        run(&mut s, &["--json"]).await.unwrap();
        let out = json_out(&buf);
        let unknown: Vec<&Value> = out["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["code"] == "log-unverified")
            .collect();
        assert_eq!(
            unknown,
            [&json!({
                "code": "log-unverified",
                "severity": "warning",
                "pointer": "/testing/regression/comment",
                "message": "forged.suse.de: the host is unknown to this template (never \
                            attached, no kept log), so its 4 quoted block(s) cannot be \
                            compared with what ran",
            })],
            "one finding per host, not per block: {out}"
        );
        assert_eq!(
            out["log_blocks"],
            json!({"quoted": 4, "sealed": 0, "compared": 0, "from_kept": 0, "not_compared": 4, "reasons": ["unknown-host"]})
        );
    }

    /// A report opened before any host is connected. Mutation caught:
    /// warning about every host as unknown to the template.
    #[tokio::test]
    async fn a_template_without_any_host_log_compares_nothing() {
        let doc = parse(&finished_manual().to_string());
        let (mut s, buf) = session(Some(doc), Workflow::Manual);
        let wd = tempfile::tempdir().unwrap();
        s.metadata_mut().base_mut().path = Some(wd.path().join("log"));
        run(&mut s, &["--json"]).await.unwrap();
        let out = json_out(&buf);
        let codes: Vec<&Value> = out["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| &f["code"])
            .collect();
        assert_eq!(codes, ["log-unverified", "no-install-log"], "{out}");
        assert_eq!(
            out["findings"][0]["message"],
            format!(
                "{HOST}: the host has no command log, in this session or kept from an \
                 earlier one, so its 4 quoted block(s) cannot be compared with what ran"
            ),
            "{out}"
        );
        assert_eq!(
            out["log_blocks"],
            json!({"quoted": 4, "sealed": 0, "compared": 0, "from_kept": 0, "not_compared": 4, "reasons": ["no-session-log"]})
        );
    }

    /// Mutation caught: looking a host's log up by the exact header name.
    #[tokio::test]
    async fn a_short_host_name_finds_the_full_names_log() {
        let v = with_regression(|t| t.replace(HOST, "host-x86-1"));
        let (mut s, buf, _wd) = session_with_protocol(&v).await;
        run(&mut s, &["--json"]).await.unwrap();
        let out = json_out(&buf);
        assert_eq!(out["findings"], json!([]), "{out}");
        assert_eq!(
            out["log_blocks"],
            json!({"quoted": 4, "sealed": 0, "compared": 4, "from_kept": 0, "not_compared": 0, "reasons": []})
        );
    }

    /// Mutation caught: shortening a dotted name or an IP literal to find a
    /// host's log, which compares a block with another host's protocol.
    #[tokio::test]
    async fn another_domain_or_address_does_not_find_the_hosts_log() {
        for other in ["host-x86-1.example.com", "host-x86-1.suse.de.example.com"] {
            let v = with_regression(|t| t.replace(HOST, other));
            let (mut s, buf, _wd) = session_with_protocol(&v).await;
            run(&mut s, &["--json"]).await.unwrap();
            let out = json_out(&buf);
            assert_eq!(
                out["log_blocks"]["reasons"],
                json!(["unknown-host"]),
                "{other}: {out}"
            );
        }
    }

    /// Mutation caught: a finding other than `secret-in-text` printing the
    /// line it quotes unmasked.
    #[tokio::test]
    async fn no_output_quotes_a_secret() {
        let v = with_regression(|t| {
            format!("{t}\n```\n$ mysql --password=\"correct horse battery\" -e 'select 1'\n```\n")
        });
        let (mut s, buf, _wd) = session_with_protocol(&v).await;
        run_owing(&mut s, &["--json"], "1 errors").await;
        let raw = buf.contents();
        assert!(!raw.contains("horse"), "{raw}");
        let out = json_out(&buf);
        let unreferenced: Vec<&Value> = out["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["code"] == "unreferenced-evidence")
            .collect();
        assert_eq!(unreferenced.len(), 1, "{out}");
        assert!(
            unreferenced[0]["message"]
                .as_str()
                .unwrap()
                .ends_with(r#": $ mysql --password="***" -e 'select 1'"#),
            "{out}"
        );
        let (mut s, buf, _wd) = session_with_protocol(&v).await;
        run_owing(&mut s, &[], "1 errors").await;
        let text = buf.contents();
        assert!(!text.contains("horse"), "{text}");
        assert!(
            text.lines()
                .any(|l| l.starts_with("error unreferenced-evidence")
                    && l.ends_with(r#": $ mysql --password="***" -e 'select 1'"#)),
            "{text}"
        );
    }

    #[tokio::test]
    async fn without_a_loaded_template_it_refuses() {
        let (mut s, _buf) = crate::commands::testkit::empty_session();
        let err = run(&mut s, &[]).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(m) if m.contains("load_template")));
    }

    const REPRO: &str = "/issues/bsc#1234567/comment";

    /// The finished manual report, its filed bug's comment compiling a
    /// scratch source it does not show.
    fn with_unshown_reproducer() -> Value {
        let mut v = sealed_manual();
        v["issues"]["bsc#1234567"]["comment"] = json!(
            "Reproduced:\n\n```\n[not from the mtui log: typed]\n$ gcc-7 /tmp/chain.c -o /tmp/chain\n```"
        );
        v
    }

    /// Each finding as `(code, pointer)`.
    fn found(out: &Value) -> Vec<(String, String)> {
        out["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| (f["code"].to_string(), f["pointer"].to_string()))
            .collect()
    }

    fn unshown(code: &str, pointer: &str) -> Vec<(String, String)> {
        vec![(json!(code).to_string(), json!(pointer).to_string())]
    }

    /// Runs a check that fails exactly when it owes the errors `want` lists.
    async fn run_wanting(session: &mut Session, argv: &[&str], want: &[(String, String)]) {
        if want.is_empty() {
            run(session, argv).await.unwrap();
        } else {
            run_owing(session, argv, &format!("{} errors", want.len())).await;
        }
    }

    /// Locally, the copy `report_artifact_put` keeps in `results/` shows the
    /// source by its slug, an error before it. Mutations caught: ignoring the
    /// local copies, counting a file that is not one, aliasing a capture or
    /// another slug.
    #[tokio::test]
    async fn a_local_reproducer_copy_shows_the_source() {
        let repro = |file: &str| format!("reproducers__bsc1234567__bsc1234567-{file}");
        for (files, want) in [
            (vec![], unshown("reproducer-unshown", REPRO)),
            (
                vec!["chain.c".to_owned()],
                unshown("reproducer-unshown", REPRO),
            ),
            (
                vec![repro("capture-chain-update.c")],
                unshown("reproducer-unshown", REPRO),
            ),
            (
                vec![repro("repro-other.c")],
                unshown("reproducer-unshown", REPRO),
            ),
            (vec![repro("repro-chain.c")], vec![]),
        ] {
            let (mut s, buf, wd) = session_with_protocol(&with_unshown_reproducer()).await;
            std::fs::create_dir_all(wd.path().join("results")).unwrap();
            for f in &files {
                std::fs::write(wd.path().join("results").join(f), "x").unwrap();
            }
            run_wanting(&mut s, &["--json"], &want).await;
            let out = json_out(&buf);
            assert_eq!(out["ok"], json!(want.is_empty()), "an error until shown");
            assert_eq!(found(&out), want, "{files:?}: {out}");
        }
    }

    /// The local check cannot see an attachment stored from another machine,
    /// so its finding says where it would be seen; the server's does not.
    /// Mutation caught: dropping the note, or adding it on the server copy.
    #[tokio::test]
    async fn a_local_finding_says_the_server_check_sees_other_uploads() {
        let note = "; an attachment stored from another machine is seen only with --source \
                    server";
        let (mut s, buf, _wd) = session_with_protocol(&with_unshown_reproducer()).await;
        run_owing(&mut s, &["--json"], "1 errors").await;
        let out = json_out(&buf);
        let message = out["findings"][0]["message"].as_str().unwrap();
        assert!(message.ends_with(note), "{message}");
        assert!(
            message.starts_with("compiles /tmp/chain.c, a reproducer"),
            "{message}"
        );

        let server = MockServer::start().await;
        serve(
            &server,
            ResponseTemplate::new(200).set_body_string(with_unshown_reproducer().to_string()),
        )
        .await;
        let log = entry("h1.log", "pipeline", Some("install_logs"));
        artifacts(json!([log])).mount(&server).await;
        let (mut s, buf) = server_session(&server.uri()).await;
        run_owing(&mut s, &["--source", "server", "--json"], "1 errors").await;
        let out = json_out(&buf);
        let message = out["findings"][0]["message"].as_str().unwrap();
        assert!(!message.contains("another machine"), "{message}");
        assert!(
            message.starts_with("compiles /tmp/chain.c, a reproducer"),
            "{message}"
        );
    }

    /// An attached `.log` reproducer is no install log: a server copy with
    /// install checks still owes one. Mutation caught: counting it.
    #[tokio::test]
    async fn an_attached_log_is_no_install_log() {
        let server = MockServer::start().await;
        serve(
            &server,
            ResponseTemplate::new(200).set_body_string(finished_manual().to_string()),
        )
        .await;
        let upload = entry("reproducers__x.log", "uploaded", Some("uploads"));
        artifacts(json!([upload])).mount(&server).await;
        let (mut s, buf) = server_session(&server.uri()).await;
        run(&mut s, &["--source", "server", "--json"])
            .await
            .unwrap();
        let out = json_out(&buf);
        assert_eq!(out["findings"][0]["code"], "no-install-log", "{out}");
    }

    /// `results/` is read on every check, its names judged, so an unreadable
    /// one is a typed failure, not a silent pass, whether or not a run owes
    /// its source. Mutation caught: reading it only when one does.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unreadable_results_directory_is_an_error() {
        for doc in [finished_manual(), with_unshown_reproducer()] {
            let (mut s, _buf, wd) = session_with_protocol(&doc).await;
            std::fs::write(wd.path().join("results"), "not a directory").unwrap();
            let err = run(&mut s, &["--json"]).await.unwrap_err();
            assert!(
                matches!(
                    err,
                    CommandError::ReportCheck(ReportCheckError::Reproducers(_))
                ),
                "{err:?}"
            );
        }
    }

    /// The `reproducer-name` findings of `out`, as `(pointer, message)`.
    fn name_findings(out: &Value) -> Vec<(String, String)> {
        out["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["code"] == "reproducer-name")
            .map(|f| {
                assert_eq!(f["severity"], "warning", "{f}");
                (
                    f["pointer"].as_str().unwrap().to_owned(),
                    f["message"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    }

    /// The two warnings the attachments `reproducers__bsc1__bsc1-repro-x.c`
    /// and `reproducers__probe.c` earn on a report whose one issue is `ids`.
    fn name_warnings(ids: &str) -> Vec<(String, String)> {
        let again = "; attach it again as \
                     reproducers/<bug>/<bug>-<kind>-<slug>[-<build>][-<arch>].<ext>";
        [
            format!(
                "reproducers__bsc1__bsc1-repro-x.c: bsc1 is not an issue of this report \
                 ({ids}){again}"
            ),
            format!(
                "reproducers__probe.c: the basename names no bug (bsc, boo or bnc and digits, \
                 or jsc or ijsc, the Jira key, `_` and its number, such as jscPED_1234){again}"
            ),
        ]
        .map(|m| ("/issues".to_owned(), m))
        .to_vec()
    }

    /// Each local copy named against the standard, or for a bug the report
    /// lacks, is one warning; the check still passes. Mutations caught: no
    /// warning, an error, skipping the membership check, judging a file
    /// that is no reproducer.
    #[tokio::test]
    async fn a_local_copy_named_against_the_standard_warns() {
        let (mut s, buf, wd) = session_with_protocol(&finished_manual()).await;
        let results = wd.path().join("results");
        std::fs::create_dir_all(&results).unwrap();
        for f in [
            "reproducers__probe.c",
            "reproducers__bsc1__bsc1-repro-x.c",
            "reproducers__bsc1234567__bsc1234567-repro-x.c",
            "probe.c",
        ] {
            std::fs::write(results.join(f), "x").unwrap();
        }
        run(&mut s, &["--json"]).await.unwrap();
        let out = json_out(&buf);
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(name_findings(&out), name_warnings("bsc1234567"), "{out}");
    }

    /// The same on the server copy, among the tester's uploads only.
    /// Mutations caught: dropping the `uploads` filter, or the warning.
    #[tokio::test]
    async fn an_upload_named_against_the_standard_warns() {
        let server = MockServer::start().await;
        serve(
            &server,
            ResponseTemplate::new(200).set_body_string(answered().to_string()),
        )
        .await;
        let uploaded = |name: &str| entry(name, "uploaded", Some("uploads"));
        artifacts(json!([
            uploaded("reproducers__probe.c"),
            uploaded("reproducers__bsc1__bsc1-repro-x.c"),
            uploaded("reproducers__bnc1276308__bnc1276308-repro-x.c"),
            uploaded("probe.c"),
            entry("reproducers__bad.c", "pipeline", Some("build_checks")),
        ]))
        .mount(&server)
        .await;
        let (mut s, buf) = server_session(&server.uri()).await;
        s.metadata_mut().base_mut().workflow = Workflow::Auto;
        run(&mut s, &["--source", "server", "--json"])
            .await
            .unwrap();
        let out = json_out(&buf);
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(name_findings(&out), name_warnings("bnc1276308"), "{out}");
    }

    /// A bug the loaded copy has and the server copy lacks is filed but not
    /// committed: committing clears it, attaching again cannot. Mutation
    /// caught: judging only against the server copy.
    #[tokio::test]
    async fn an_upload_for_an_uncommitted_bug_says_to_commit() {
        let server = MockServer::start().await;
        serve(
            &server,
            ResponseTemplate::new(200).set_body_string(answered().to_string()),
        )
        .await;
        artifacts(json!([entry(
            "reproducers__bsc1__bsc1-repro-x.c",
            "uploaded",
            Some("uploads")
        )]))
        .mount(&server)
        .await;
        let (mut s, buf) = server_session(&server.uri()).await;
        s.metadata_mut().base_mut().workflow = Workflow::Auto;
        let loaded = s.metadata_mut().base_mut().document.as_mut().unwrap();
        let issue = loaded.issues.values().next().unwrap().clone();
        loaded.issues.insert("bsc#1".parse().unwrap(), issue);
        run(&mut s, &["--source", "server", "--json"])
            .await
            .unwrap();
        let out = json_out(&buf);
        assert_eq!(
            name_findings(&out),
            [(
                "/issues".to_owned(),
                "reproducers__bsc1__bsc1-repro-x.c: bsc1 is not an issue of this report \
                 (bnc1276308); the loaded copy has it, so commit the report"
                    .to_owned()
            )],
            "{out}"
        );
    }

    fn entry(name: &str, origin: &str, dir: Option<&str>) -> Value {
        json!({"name": name, "size": 1, "at": 1, "origin": origin, "dir": dir})
    }

    fn artifact_reads(requests: &[wiremock::Request]) -> usize {
        requests
            .iter()
            .filter(|r| r.url.path() == format!("/reports/{RRID}/artifacts"))
            .count()
    }

    /// On the server copy, a reproducer among the tester's uploads shows the
    /// source; the one listing serves the install log too. Mutations caught:
    /// counting a pipeline file or an unprefixed name, or listing twice.
    #[tokio::test]
    async fn a_reproducer_upload_on_the_server_shows_the_source() {
        let stored = "reproducers__bsc1234567__bsc1234567-repro-chain.c";
        let log = entry("h1.log", "pipeline", Some("install_logs"));
        for (name, upload, want) in [
            (
                "uploaded",
                entry(stored, "uploaded", Some("uploads")),
                vec![],
            ),
            ("dir-less upload", entry(stored, "uploaded", None), vec![]),
            (
                "pipeline file",
                entry(stored, "pipeline", Some("build_checks")),
                unshown("reproducer-unshown", REPRO),
            ),
            (
                "unprefixed",
                entry("chain.c", "uploaded", Some("uploads")),
                unshown("reproducer-unshown", REPRO),
            ),
            (
                "capture",
                entry(
                    "reproducers__bsc1234567__bsc1234567-capture-chain-update.c",
                    "uploaded",
                    Some("uploads"),
                ),
                unshown("reproducer-unshown", REPRO),
            ),
        ] {
            let server = MockServer::start().await;
            serve(
                &server,
                ResponseTemplate::new(200).set_body_string(with_unshown_reproducer().to_string()),
            )
            .await;
            artifacts(json!([log, upload])).mount(&server).await;
            let (mut s, buf) = server_session(&server.uri()).await;
            run_wanting(&mut s, &["--source", "server", "--json"], &want).await;
            let out = json_out(&buf);
            assert_eq!(out["ok"], json!(want.is_empty()), "{name}: {out}");
            assert_eq!(found(&out), want, "{name}: {out}");
            let requests = server.received_requests().await.unwrap();
            assert_eq!(artifact_reads(&requests), 1, "{name}");
        }
    }

    /// The listing is read once on every check, with no install check and
    /// whether or not a run owes its source. Mutations caught: listing only
    /// when a source or the install log is owed, or twice.
    #[tokio::test]
    async fn the_listing_is_read_once_on_every_check() {
        let mut ran = answered();
        ran["issues"]["bnc#1276308"]["comment"] =
            json!("```\n[not from the mtui log: typed]\n$ sh /tmp/repro.sh\n```");
        let upload = entry(
            "reproducers__bnc1276308__bnc1276308-repro-repro.sh",
            "uploaded",
            Some("uploads"),
        );
        for (name, doc, reads) in [("a run", ran, 1), ("no run", answered(), 1)] {
            let server = MockServer::start().await;
            serve(
                &server,
                ResponseTemplate::new(200).set_body_string(doc.to_string()),
            )
            .await;
            artifacts(json!([upload])).mount(&server).await;
            let (mut s, buf) = server_session(&server.uri()).await;
            s.metadata_mut().base_mut().workflow = Workflow::Auto;
            run(&mut s, &["--source", "server", "--json"])
                .await
                .unwrap();
            let out = json_out(&buf);
            assert_eq!(found(&out), vec![], "{name}: {out}");
            let requests = server.received_requests().await.unwrap();
            assert_eq!(artifact_reads(&requests), reads, "{name}");
        }
    }

    /// `finished_auto` declaring the fixture inventory's `sles` 15.5 aarch64
    /// slot, with `gap` as its comment.
    fn with_gap(gap: &str) -> Value {
        let mut v = finished_auto();
        v["install"]["test_platforms"] =
            json!([{"base": {"class": "sles", "major": "15", "minor": "5"}, "archs": ["aarch64"]}]);
        v["comment"] = json!(format!(
            "Not on host: SLES 15-SP5 aarch64 — {gap}; cover: none"
        ));
        v
    }

    fn with_inventory(s: &mut Session) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("refhosts.yml");
        std::fs::write(&path, mtui_types::fixtures::REFHOSTS_YML).unwrap();
        s.config.refhosts_resolvers = "path".to_owned();
        s.config.refhosts_path = path;
        dir
    }

    fn never(_: &mtui_config::Config, name: &str) -> mtui_hosts::Target {
        panic!("dialled {name}")
    }

    fn reason_findings(out: &Value) -> Vec<&Value> {
        out["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["code"] == "not-on-host-reason")
            .collect()
    }

    /// Mutations caught: dropping the note line, or `gap_reasons` from
    /// `--json`, or counting a reason not checked as a finding.
    #[tokio::test]
    async fn a_reason_not_checked_is_one_note_and_listed_in_json() {
        let v = with_gap("waiting for a host");
        let (mut s, buf) = session(Some(parse(&v.to_string())), Workflow::Auto);
        ReportCheck
            .call_with(&mut s, &matches(&ReportCheck, &["--json"]), never)
            .await
            .unwrap();
        let out = json_out(&buf);
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(
            out["gap_reasons"],
            json!({"stated": 1, "checked": 0, "not_checked": [{
                "slot": "SLES 15-SP5 aarch64",
                "why": "not one of `no host`, `busy: <host> (<holder>)`, `locked: <host>`, \
                        `down: <host>`",
            }]})
        );
        assert_eq!(reason_findings(&out), Vec::<&Value>::new());

        let (mut s, buf) = session(Some(parse(&v.to_string())), Workflow::Auto);
        ReportCheck
            .call_with(&mut s, &matches(&ReportCheck, &[]), never)
            .await
            .unwrap();
        let notes: Vec<String> = buf
            .contents()
            .lines()
            .filter(|l| l.contains("Not on host reasons"))
            .map(str::to_owned)
            .collect();
        assert_eq!(
            notes,
            [
                "note: 1 of 1 Not on host reasons not checked: SLES 15-SP5 aarch64: not one of \
              `no host`, `busy: <host> (<holder>)`, `locked: <host>`, `down: <host>`"
            ]
        );
    }

    /// The local copy's stale `no host` is a warning, and does not fail the
    /// call. Mutation caught: not running the step on the local copy.
    #[tokio::test]
    async fn a_stale_no_host_on_the_local_copy_warns() {
        let (mut s, buf) = session(
            Some(parse(&with_gap("no host").to_string())),
            Workflow::Auto,
        );
        let _dir = with_inventory(&mut s);
        ReportCheck
            .call_with(&mut s, &matches(&ReportCheck, &["--json"]), never)
            .await
            .unwrap();
        let out = json_out(&buf);
        assert_eq!(reason_findings(&out).len(), 1, "{out}");
        assert_eq!(out["gap_reasons"]["checked"], 1);
    }

    /// `--source server` judges the stored copy's lines, not the loaded
    /// one's. Mutation caught: judging the local copy on the server path.
    #[tokio::test]
    async fn the_server_copy_s_reasons_are_the_ones_judged() {
        let server = MockServer::start().await;
        serve(
            &server,
            ResponseTemplate::new(200).set_body_string(with_gap("no host").to_string()),
        )
        .await;
        let (mut s, buf) = server_session(&server.uri()).await;
        s.metadata_mut().base_mut().workflow = Workflow::Auto;
        s.metadata_mut().base_mut().document = Some(parse(&finished_auto().to_string()));
        let _dir = with_inventory(&mut s);
        ReportCheck
            .call_with(
                &mut s,
                &matches(&ReportCheck, &["--source", "server", "--json"]),
                never,
            )
            .await
            .unwrap();
        let out = json_out(&buf);
        assert_eq!(out["gap_reasons"]["stated"], 1, "{out}");
        assert_eq!(
            reason_findings(&out)[0]["message"],
            "`no host` does not hold now: host-default-aarch64 serves SLES 15-SP5 aarch64: Not \
             on host: SLES 15-SP5 aarch64 — no host; cover: none"
        );
    }

    /// The `--json` document, past what earlier commands printed.
    fn last_json(buf: &Buffer) -> Value {
        serde_json::from_str(buf.contents().trim().lines().last().unwrap()).unwrap()
    }

    /// A session holding `doc` whose [`HOST`] is not attached, its kept
    /// logs read from `dir` as a load reads them.
    async fn session_with_kept_logs(
        doc: &Value,
        dir: &std::path::Path,
    ) -> (Session, Buffer, tempfile::TempDir) {
        let (mut s, buf, wd) = session_with_log(doc, Vec::new()).await;
        s.config.command_log_dir = Some(dir.to_path_buf());
        crate::commands::removehost::RemoveHost
            .call(
                &mut s,
                &matches(&crate::commands::removehost::RemoveHost, &[]),
            )
            .await
            .unwrap();
        let kept = crate::protocol_store::read_kept(Some(dir.to_path_buf()), RRID).await;
        s.install_kept_logs(RRID, kept.unwrap());
        (s, buf, wd)
    }

    /// Logs written by one session answer the next one's references and
    /// block comparison, builds included. Mutations caught: the kept logs not
    /// consulted, `from_kept` not counted, or their builds dropped (the
    /// FIXED pair would then read as released only).
    #[tokio::test]
    async fn blocks_compare_against_logs_kept_from_an_earlier_session() {
        let store = tempfile::tempdir().unwrap();
        let doc = issue_quoting("FIXED", &[1, 2]);
        let marks = [(2, Build::Update)];
        let (mut first, _buf, _wd) = session_with_marked_log(&doc, protocol(), &marks).await;
        first.config.command_log_dir = Some(store.path().to_path_buf());
        first.unsaved_logs(RRID).write().await;
        let reference = json!(format!("{{{{log:{HOST}:2}}}}"));
        let live = first
            .expand_written_log_refs(RRID, ISSUE, reference.clone(), 0)
            .unwrap();
        crate::commands::Unload
            .call(&mut first, &matches(&crate::commands::Unload, &[RRID]))
            .await
            .unwrap();

        let (mut s, buf, _wd) = session_with_kept_logs(&doc, store.path()).await;
        assert!(s.targets().is_empty());
        assert_eq!(
            s.expand_written_log_refs(RRID, ISSUE, reference, 0)
                .unwrap(),
            live
        );
        run(&mut s, &["--json"]).await.unwrap();
        let out = last_json(&buf);
        assert_eq!(out["findings"], json!([]), "{out}");
        assert_eq!(
            out["log_blocks"],
            json!({"quoted": 6, "sealed": 0, "compared": 6, "from_kept": 6, "not_compared": 0, "reasons": []})
        );
    }

    /// Start-stamped blocks quoted from a log that was since kept and read
    /// back still match it. Mutation caught: the kept line dropping
    /// `started`, which turns every stamped block into a mismatch.
    #[tokio::test]
    async fn stamped_blocks_compare_against_a_kept_log() {
        use std::time::{Duration, UNIX_EPOCH};
        let store = tempfile::tempdir().unwrap();
        let at = UNIX_EPOCH + Duration::from_millis(1_797_071_467_412);
        let ran: Vec<CommandLog> = protocol().into_iter().map(|e| e.with_started(at)).collect();
        let (mut first, _buf, _wd) = session_with_log(&finished_manual(), ran.clone()).await;
        let stamped: Vec<String> = (1..=ran.len())
            .map(|n| {
                let block = first
                    .expand_log_refs(
                        RRID,
                        "/comment",
                        json!(format!("{{{{log:{HOST}:{n}}}}}")),
                        0,
                    )
                    .unwrap();
                block.as_str().unwrap().to_owned()
            })
            .collect();
        assert!(
            stamped.iter().all(|b| b.contains(", started ")),
            "{stamped:?}"
        );
        first.config.command_log_dir = Some(store.path().to_path_buf());
        first.unsaved_logs(RRID).write().await;
        crate::commands::Unload
            .call(&mut first, &matches(&crate::commands::Unload, &[RRID]))
            .await
            .unwrap();

        let mut doc = finished_manual();
        doc["testing"]["regression"]["comment"] = json!(format!(
            "Exercised examplepkg.\n\n{}\n",
            stamped.join("\n\n")
        ));
        let (mut s, buf, _wd) = session_with_kept_logs(&doc, store.path()).await;
        run(&mut s, &["--json"]).await.unwrap();
        let out = last_json(&buf);
        assert!(
            codes(&out)
                .iter()
                .all(|c| *c != "log-mismatch" && *c != "log-unverified"),
            "{out}"
        );
        let blocks = &out["log_blocks"];
        assert_eq!(blocks["from_kept"], blocks["quoted"], "{out}");
        assert_eq!(blocks["compared"], json!(4), "{out}");
    }

    /// A host attached again starts a new log: a block of the earlier one
    /// matches the kept log, one of the new log the live one. Mutation
    /// caught: a re-added host's blocks read against its live log only.
    #[tokio::test]
    async fn a_re_added_host_quotes_both_its_logs() {
        use crate::commands::removehost::RemoveHost;
        use mtui_hosts::{MockConnection, Target};
        use mtui_types::enums::TargetState;
        let store = tempfile::tempdir().unwrap();
        let ran = protocol();
        let old = quoted(1, &ran[0]);
        let new = quoted(1, &ran[2]);
        let mut doc = finished_manual();
        doc["testing"]["regression"]["comment"] = json!(format!("{old}\n\n{new}\n"));
        let (mut s, buf, _wd) = session_with_log(&doc, vec![ran[0].clone()]).await;
        s.config.command_log_dir = Some(store.path().to_path_buf());
        RemoveHost
            .call(&mut s, &matches(&RemoveHost, &[]))
            .await
            .unwrap();
        let conn = MockConnection::new(HOST).with_response(ran[2].command.clone(), ran[2].clone());
        s.targets_mut().add(Target::with_connection(
            HOST,
            TargetState::Enabled,
            Box::new(conn),
        ));
        s.targets_mut().run(ran[2].command.as_str()).await;
        run(&mut s, &["--json"]).await.unwrap();
        let out = last_json(&buf);
        let codes = codes(&out);
        assert!(
            !codes.contains(&"log-mismatch") && !codes.contains(&"log-unverified"),
            "{out}"
        );
        assert_eq!(
            out["log_blocks"],
            json!({"quoted": 2, "sealed": 0, "compared": 2, "from_kept": 1, "not_compared": 0, "reasons": []})
        );
    }

    /// The same entry number quoted from a kept log and from the live one is
    /// two entries, each judged. Mutation caught: the per-entry rules
    /// deduplicated by host and entry number across logs.
    #[tokio::test]
    async fn an_entry_number_quoted_from_two_logs_is_judged_in_each() {
        use crate::commands::removehost::RemoveHost;
        use mtui_hosts::{MockConnection, Target};
        use mtui_types::enums::TargetState;
        let old = vec![mark_run("/var/tmp/m1"), leftover_run("unknown")];
        let both = CommandLog::new(
            "sh h.sh --mark /var/tmp/m1; sh host_baseline_check.sh --leftover /var/tmp/m1",
            "leftover mark: 812 lines in /var/tmp/m1\nmark taken unknown\n\
             leftover since the mark: none\n",
            "",
            0,
            6,
        );
        let new = vec![CommandLog::new("uname -r", "6.4\n", "", 0, 1), both];
        let mut doc = finished_manual();
        doc["testing"]["regression"]["comment"] = json!(format!(
            "{}\n\n{}\n",
            quoted(2, &old[1]),
            quoted(2, &new[1])
        ));
        let (mut s, buf, _wd) = session_with_log(&doc, old).await;
        RemoveHost
            .call(&mut s, &matches(&RemoveHost, &[]))
            .await
            .unwrap();
        let conn = new.iter().cloned().fold(MockConnection::new(HOST), |c, e| {
            c.with_response(e.command.clone(), e)
        });
        s.targets_mut().add(Target::with_connection(
            HOST,
            TargetState::Enabled,
            Box::new(conn),
        ));
        for e in &new {
            s.targets_mut().run(e.command.as_str()).await;
        }
        let _ = run(&mut s, &["--json"]).await;
        let out = last_json(&buf);
        assert_eq!(out["log_blocks"]["compared"], 2, "{out}");
        let mut found: Vec<Value> = out["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["code"] == "leftover-vacuous")
            .cloned()
            .collect();
        found.sort_by_key(|f| f["message"].as_str().unwrap().to_owned());
        assert_eq!(found, vec![vacuous(2, Some(1)), vacuous(2, None)], "{out}");
    }

    /// A log read back from disk keeps where the host was first prepared.
    /// Mutation caught: the stamp not written or not restored.
    #[tokio::test]
    async fn a_log_read_back_from_disk_keeps_its_first_install() {
        let store = tempfile::tempdir().unwrap();
        let ran = vec![
            prepare_run(),
            mark_run("/var/tmp/m1"),
            leftover_run("2025-12-31T00:00:00Z"),
        ];
        let doc = quoting(&ran, &[1, 2, 3]);
        let (mut first, _buf, _wd) =
            session_with_stamped_log(&doc, ran, &[], &[(1, INSTALLED)]).await;
        first.config.command_log_dir = Some(store.path().to_path_buf());
        first.unsaved_logs(RRID).write().await;

        let (mut s, buf, _wd) = session_with_kept_logs(&doc, store.path()).await;
        let _ = run(&mut s, &["--json"]).await;
        let out = last_json(&buf);
        assert_eq!(out["log_blocks"]["from_kept"], 3, "{out}");
        assert_eq!(leftover_only(&out), leftover_finding(&by_order(3, 2, 1)));
    }

    /// `doc` as TeReGen would send it with `statistics` as its section.
    fn with_statistics(doc: &Value, statistics: Value) -> String {
        let mut v = doc.clone();
        v["statistics"] = statistics;
        v.to_string()
    }

    const BAD_TOTAL: &str = "warning statistics-malformed /statistics/time/wall/total: not a \
                             finite, non-negative number of seconds; left out of what mtui read \
                             of TeReGen's copy";

    /// Mutations caught: no finding for a dropped part, the finding an error
    /// (the exit status and the error count change), or its pointer or reason
    /// not passed through.
    #[tokio::test]
    async fn a_malformed_statistics_value_is_one_warning_and_never_an_error() {
        let malformed = json!({"time": {"wall": {"total": -1, "active": 5}}});
        let doc = finished_manual();
        let raw = with_statistics(&doc, malformed.clone());

        let (mut s, plain, _wd) = session_with_protocol(&doc).await;
        run(&mut s, &[]).await.unwrap();
        let plain = plain.contents();
        let mut want: Vec<&str> = plain.lines().collect();
        assert_eq!(
            want[0],
            "report_check (local copy, manual workflow): 0 errors, 0 warnings — ok"
        );
        want[0] = "report_check (local copy, manual workflow): 0 errors, 1 warning — ok";
        want.push(BAD_TOTAL);
        let (mut s, buf, _wd) = session_with_protocol(&doc).await;
        s.metadata_mut().base_mut().adopt_unmodelled(&raw);
        run(&mut s, &[]).await.unwrap();
        assert_eq!(buf.contents().lines().collect::<Vec<_>>(), want);

        let (mut s, buf, _wd) = session_with_protocol(&doc).await;
        s.metadata_mut().base_mut().adopt_unmodelled(&raw);
        run(&mut s, &["--json"]).await.unwrap();
        let out = json_out(&buf);
        assert_eq!(
            (&out["ok"], &out["errors"], &out["warnings"]),
            (&json!(true), &json!(0), &json!(1))
        );
        assert_eq!(
            out["findings"],
            json!([{
                "code": "statistics-malformed",
                "severity": "warning",
                "pointer": "/statistics/time/wall/total",
                "message": "not a finite, non-negative number of seconds; left out of what \
                            mtui read of TeReGen's copy",
            }])
        );

        // A copy owing errors owes as many with the malformed value.
        let owing: Value = serde_json::from_str(MAINTENANCE_OBS).unwrap();
        let (mut s, buf) = session(Some(parse(MAINTENANCE_OBS)), Workflow::Auto);
        s.metadata_mut()
            .base_mut()
            .adopt_unmodelled(&with_statistics(&owing, malformed));
        run_owing(&mut s, &[], "8 errors").await;
        let out = buf.contents();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(
            lines[0],
            "report_check (local copy, auto workflow): 8 errors, 1 warning — not ok"
        );
        assert_eq!(lines[9..], [BAD_TOTAL], "{out}");
    }

    /// Mutations caught: only C0 controls refused in statistics text, the
    /// format characters let through, and the separators let through.
    #[tokio::test]
    async fn a_statistics_text_holding_a_refused_character_is_a_warning() {
        const WHY: &str = "holds a control character other than tab, newline and carriage \
                           return, an invisible format character, or a line or paragraph \
                           separator; left out of what mtui read of TeReGen's copy";
        let doc = finished_manual();
        let raw = with_statistics(
            &doc,
            json!({"tokens": {
                "harness": "a\u{9b}31m",
                "model": "x\u{202e}",
                "by_tool": [{"tool": "t\u{2028}"}],
            }}),
        );

        let (mut s, buf, _wd) = session_with_protocol(&doc).await;
        s.metadata_mut().base_mut().adopt_unmodelled(&raw);
        run(&mut s, &[]).await.unwrap();
        let out = buf.contents();
        let warnings: Vec<&str> = out.lines().filter(|l| l.starts_with("warning")).collect();
        assert_eq!(
            warnings,
            [
                format!("warning statistics-malformed /statistics/tokens/model: {WHY}"),
                format!("warning statistics-malformed /statistics/tokens/harness: {WHY}"),
                format!("warning statistics-malformed /statistics/tokens/by_tool/0: {WHY}"),
            ],
            "{out}"
        );
    }

    /// Mutations caught: a line whenever the section is present, whenever it is
    /// absent, or for an empty object the schema accepts.
    #[tokio::test]
    async fn absent_or_readable_statistics_add_no_line() {
        let doc = finished_manual();
        let readable = json!({
            "time": {"wall": {"total": 5}, "timeline": {}},
            "tokens": {"harness": "opencode"},
        });
        for argv in [&[][..], &["--json"]] {
            let (mut s, plain, _wd) = session_with_protocol(&doc).await;
            run(&mut s, argv).await.unwrap();
            for (statistics, read) in [(None, false), (Some(readable.clone()), true)] {
                let raw = match statistics {
                    Some(section) => with_statistics(&doc, section),
                    None => doc.to_string(),
                };
                let (mut s, buf, _wd) = session_with_protocol(&doc).await;
                s.metadata_mut().base_mut().adopt_unmodelled(&raw);
                assert_eq!(s.metadata().base().statistics.is_some(), read);
                run(&mut s, argv).await.unwrap();
                assert_eq!(buf.contents(), plain.contents(), "read: {read}");
                assert!(!buf.contents().contains("statistics"), "read: {read}");
            }
        }
    }

    /// The server check judges the body it reads, one warning per part, not
    /// what the load kept. Mutations caught: the loaded copy's list used for
    /// `--source server`, the body's statistics not read, or only its first
    /// part reported.
    #[tokio::test]
    async fn the_server_copy_s_own_statistics_are_judged() {
        fn statistics_findings(out: &Value) -> Vec<(&str, &str)> {
            out["findings"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|f| f["code"] == "statistics-malformed")
                .map(|f| {
                    (
                        f["pointer"].as_str().unwrap(),
                        f["severity"].as_str().unwrap(),
                    )
                })
                .collect()
        }
        let doc = finished_auto();
        let malformed = json!({"time": {"wall": {"total": -1}}, "tokens": 7});
        let argv = ["--source", "server", "--json"];

        let server = MockServer::start().await;
        let stored = with_statistics(&doc, malformed.clone());
        serve(&server, ResponseTemplate::new(200).set_body_string(stored)).await;
        let (mut s, buf) = server_session(&server.uri()).await;
        s.metadata_mut().base_mut().workflow = Workflow::Auto;
        run(&mut s, &argv).await.unwrap();
        let out = json_out(&buf);
        assert_eq!(
            statistics_findings(&out),
            [
                ("/statistics/tokens", "warning"),
                ("/statistics/time/wall/total", "warning")
            ],
            "{out}"
        );
        assert_eq!(out["errors"], 0);

        let server = MockServer::start().await;
        serve(
            &server,
            ResponseTemplate::new(200).set_body_string(doc.to_string()),
        )
        .await;
        let (mut s, buf) = server_session(&server.uri()).await;
        let base = s.metadata_mut().base_mut();
        base.workflow = Workflow::Auto;
        base.adopt_unmodelled(&with_statistics(&doc, malformed));
        run(&mut s, &argv).await.unwrap();
        let out = json_out(&buf);
        assert_eq!(statistics_findings(&out), [], "{out}");
    }

    /// A section that is not JSON `serde_json` can hold is one warning for
    /// the whole of it, from either copy. Mutations caught: the server check
    /// passing over a section it could not read, or wording it differently.
    #[tokio::test]
    async fn an_unreadable_statistics_section_is_one_warning_from_either_copy() {
        let doc = finished_auto();
        let raw = with_statistics(&doc, json!("SECTION"))
            .replace("\"SECTION\"", r#"{"time":{"wall":{"total":1e400}}}"#);
        assert!(serde_json::from_str::<Value>(&raw).is_err());
        let whole = json!({
            "code": "statistics-malformed",
            "severity": "warning",
            "pointer": "/statistics",
            "message": "not JSON mtui can read; left out of what mtui read of TeReGen's copy",
        });
        let found = |out: &Value| -> Vec<Value> {
            let all = out["findings"].as_array().unwrap().iter();
            all.filter(|f| f["code"] == "statistics-malformed")
                .cloned()
                .collect()
        };

        let server = MockServer::start().await;
        serve(
            &server,
            ResponseTemplate::new(200).set_body_string(raw.clone()),
        )
        .await;
        let (mut s, buf) = server_session(&server.uri()).await;
        s.metadata_mut().base_mut().workflow = Workflow::Auto;
        run(&mut s, &["--source", "server", "--json"])
            .await
            .unwrap();
        assert_eq!(found(&json_out(&buf)), std::slice::from_ref(&whole));

        let (mut s, buf) = session(Some(parse(&doc.to_string())), Workflow::Auto);
        s.metadata_mut().base_mut().adopt_unmodelled(&raw);
        assert!(s.metadata().base().statistics.is_none());
        run(&mut s, &["--json"]).await.unwrap();
        assert_eq!(found(&json_out(&buf)), std::slice::from_ref(&whole));
    }

    /// A key mtui does not model is not malformed: no line at any depth, and
    /// the values beside it are read. Mutations caught: a warning for an
    /// unmodelled key, and such a key costing the part that holds it.
    #[tokio::test]
    async fn a_statistics_key_mtui_does_not_model_adds_no_line() {
        let doc = finished_manual();
        let (mut s, plain, _wd) = session_with_protocol(&doc).await;
        run(&mut s, &[]).await.unwrap();
        for section in [
            json!({"future": {"a": 1}, "time": {"wall": {"active": 5}}}),
            json!({"time": {"paused": 2, "wall": {"active": 5}}}),
            json!({"time": {"wall": {"active": 5, "paused": 2}}}),
        ] {
            let (mut s, buf, _wd) = session_with_protocol(&doc).await;
            let base = s.metadata_mut().base_mut();
            base.adopt_unmodelled(&with_statistics(&doc, section.clone()));
            assert_eq!(
                serde_json::to_value(&base.statistics).unwrap(),
                json!({"time": {"wall": {"active": 5.0}}}),
                "{section}"
            );
            assert_eq!(base.statistics_dropped.len(), 1, "{section}");
            run(&mut s, &[]).await.unwrap();
            assert_eq!(buf.contents(), plain.contents(), "{section}");
        }
    }

    /// Mutations caught: an unmodelled key hiding the malformed value beside
    /// it, or warned about with it; and the list kept only with a section
    /// that read as something.
    #[tokio::test]
    async fn a_malformed_statistics_value_is_the_one_warning_whatever_is_beside_it() {
        const BAD_WALL: &str = "warning statistics-malformed /statistics/time/wall: not a value \
                                this model reads; left out of what mtui read of TeReGen's copy";
        let doc = finished_manual();
        let (mut s, plain, _wd) = session_with_protocol(&doc).await;
        run(&mut s, &[]).await.unwrap();
        let plain = plain.contents();
        for (section, read, line) in [
            (json!({"time": {"wall": 7}}), false, BAD_WALL),
            (
                json!({"zz": 1, "time": {"zz": 1, "wall": 7}}),
                false,
                BAD_WALL,
            ),
            (
                json!({"zz": 1, "time": {"zz": 1, "wall": {"total": -1, "active": 5, "zz": 1}}}),
                true,
                BAD_TOTAL,
            ),
        ] {
            let (mut s, buf, _wd) = session_with_protocol(&doc).await;
            let base = s.metadata_mut().base_mut();
            base.adopt_unmodelled(&with_statistics(&doc, section.clone()));
            assert_eq!(base.statistics.is_some(), read, "{section}");
            run(&mut s, &[]).await.unwrap();
            let mut want: Vec<&str> = plain.lines().collect();
            want[0] = "report_check (local copy, manual workflow): 0 errors, 1 warning — ok";
            want.push(line);
            assert_eq!(
                buf.contents().lines().collect::<Vec<_>>(),
                want,
                "{section}"
            );
        }
    }

    /// The statistics warnings are listed after every other warning and
    /// before any note, so many of them cannot push one the tester can act
    /// on past the listing. Mutations caught: the findings sorted by
    /// severity alone, or by the statistics code before the severity.
    #[tokio::test]
    async fn statistics_warnings_are_listed_after_the_other_warnings() {
        let mut doc = finished_manual();
        doc["testing"]["install"]["comment"] = json!("host-x86-1: ok");
        let (mut s, buf) = session(Some(parse(&doc.to_string())), Workflow::Manual);
        s.config.lint_accepted_gap_arches = vec!["aarch64".to_owned()];
        let wd = tempfile::tempdir().unwrap();
        std::fs::write(wd.path().join("install_logs"), "not a directory").unwrap();
        s.config.install_logs = "install_logs".into();
        let base = s.metadata_mut().base_mut();
        base.path = Some(wd.path().join("log"));
        base.adopt_unmodelled(&with_statistics(
            &doc,
            json!({"time": {"wall": {"total": -1}}}),
        ));
        run(&mut s, &["--json"]).await.unwrap();
        let out = json_out(&buf);
        let listed: Vec<(&str, &str)> = out["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| (f["severity"].as_str().unwrap(), f["code"].as_str().unwrap()))
            .collect();
        assert_eq!(
            listed,
            [
                ("warning", "log-unverified"),
                ("warning", "no-install-log"),
                ("warning", "statistics-malformed"),
                ("note", "slot-gap-accepted"),
            ],
            "{out}"
        );
    }
}
