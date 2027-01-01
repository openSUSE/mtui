//! The `commit` command: uploads the report document and its artifacts to
//! teregen's v2 API.

use std::time::Duration;

use async_trait::async_trait;
use clap::{Arg, ArgAction, ArgMatches};
use mtui_datasources::teregen::{ArtifactStored, TeregenV2};
use mtui_testreport::{StatisticsOutcome, collect_artifacts, pack_oversized, upload_current};
use mtui_types::report_document::check::{Finding, FindingCode, Tally};
use mtui_types::report_document::{ReportDocument, Req, Unmodelled, control, policy};

use super::apicall::teregen_v2_writer;
use super::mirror::{self, MirrorRead, POLL_INTERVAL, PublishWait, WaitOutcome};
use super::report_check::{ReportCheckError, local_findings};
use super::support::{
    complete_with_templates, if_revision_arg, note_minimal_upload, one_line, pending_edits_guard,
    require_document, revision_gate, revision_pin, stale_hash_gate, untouched_minimal,
    untouched_minimal_guard, with_minimal_report,
};
use crate::command::{Command, OneTemplate, Scope, resolve_templates};
use crate::error::{CommandError, CommandResult};
use crate::session::Session;

/// Stores the report document and its local artifacts in teregen: uploads the
/// document (conditional on its stored `ETag`) and every artifact
/// [`collect_artifacts`] finds through teregen's write API. Requires a loaded
/// report document.
///
/// Refuses on a template that loaded with a stale Gitea hash
/// (`load_template --force-continue`) unless `--allow-stale` is given —
/// `stale_hash_gate`. With `--if-revision`, refuses before anything is
/// uploaded unless the loaded document still has that revision.
pub struct Commit;

#[async_trait]
impl Command for Commit {
    fn name(&self) -> &'static str {
        "commit"
    }

    fn about(&self) -> Option<&'static str> {
        Some("Stores the report document and artifacts in teregen.")
    }

    fn scope(&self) -> Scope {
        Scope::Explicit
    }

    fn one_template(&self, args: &ArgMatches) -> Option<OneTemplate> {
        revision_pin(args)
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        cmd.arg(
            Arg::new("allow_stale")
                .long("allow-stale")
                .action(ArgAction::SetTrue)
                .help(
                    "Commit a template that loaded with a stale Gitea hash \
                     (load_template --force-continue); refused otherwise.",
                ),
        )
        .arg(if_revision_arg(
            "Commit only while the document is the one this revision names (the `revision` \
             the MCP report_* tools return); nothing is uploaded otherwise.",
        ))
        .arg(
            Arg::new("wait_published")
                .long("wait-published")
                .action(ArgAction::SetTrue)
                .help(
                    "After the upload, wait until TeReGen's SVN mirror has published it; fails \
                     on a failed mirror commit, a timeout, or a mirror state that cannot be read \
                     four times in a row.",
                ),
        )
        .arg(
            Arg::new("publish_timeout")
                .long("publish-timeout")
                .value_name("SECS")
                .value_parser(clap::value_parser!(u64).range(1..=3600))
                .default_value("900")
                .help("Seconds --wait-published waits at most (1-3600, default 900)."),
        )
    }

    fn complete(&self, session: &Session, text: &str, line: &str) -> Vec<String> {
        complete_with_templates(
            session,
            &[
                &["--allow-stale"],
                &["--if-revision"],
                &["--wait-published"],
                &["--publish-timeout"],
            ],
            Vec::new(),
            line,
            text,
        )
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        stale_hash_gate(session, args.get_flag("allow_stale"))?;

        require_document(session)?;
        revision_gate(session, args, "nothing was uploaded")?;
        let fans_out = resolve_templates(self, self.invocation_scope(args)?, session, args)
            .is_ok_and(|resolved| resolved.len() > 1);
        if fans_out && untouched_minimal(session) && !has_artifacts(session) {
            let line = with_minimal_report(
                session,
                "skipped: the loaded copy holds no tester content and there is no artifact to \
                 upload, and an upload that changes it stops TeReGen replacing a minimal report \
                 with the full one; a `commit` of this template alone uploads it",
            );
            session.display.println(&line);
            return Ok(());
        }
        let client = teregen_v2_writer(session)?;
        let wait = args.get_flag("wait_published").then(|| PublishWait {
            timeout: Duration::from_secs(
                args.get_one::<u64>("publish_timeout")
                    .copied()
                    .unwrap_or(900),
            ),
            interval: POLL_INTERVAL,
        });
        commit_document(session, &client, wait).await
    }
}

/// Whether `commit` would send an artifact; an unreadable directory counts as
/// one, so the upload reports why.
pub(crate) fn has_artifacts(session: &Session) -> bool {
    let Ok(wd) = session.metadata().base().report_wd() else {
        return true;
    };
    collect_artifacts(&wd, &session.config.install_logs)
        .map_or(true, |collected| !collected.files.is_empty())
}

/// The body of [`Commit::call`]: upload the loaded document
/// (conditional on its stored `ETag`) plus every artifact
/// [`collect_artifacts`] finds, then report the outcome. Split out so tests
/// can inject `client` instead of hitting the real teregen v2 API.
///
/// A document failure aborts before any artifact is sent
/// ([`CommitUploadError::Document`](mtui_testreport::CommitUploadError::Document));
/// an artifact failure does not — every artifact is attempted and reported,
/// and the command fails only afterwards, naming how many failed. Re-running
/// `commit` is the recovery path: every upload is replace-by-name, so it is
/// idempotent.
///
/// With `wait`, a stored upload is followed by [`mirror::wait_published`].
async fn commit_document(
    session: &mut Session,
    client: &TeregenV2,
    wait: Option<PublishWait>,
) -> CommandResult {
    let doc = session
        .metadata()
        .base()
        .document
        .as_ref()
        .ok_or(CommandError::NoDocument)?;
    let (line, unaccounted) = match local_findings(session, doc) {
        Ok(found) => (check_line(Ok(Tally::of(&found))), unaccounted_lines(&found)),
        Err(e) => (check_line(Err(e)), Vec::new()),
    };
    // First, so a truncated reply still shows them.
    for warning in &unaccounted {
        session.display.println(warning);
    }
    let summary = upload_and_report(session, client).await?;
    session.display.println(&line);
    session
        .display
        .println("note: the legacy log view may lag behind the uploaded document");

    if summary.failed > 0 {
        return Err(CommandError::Other(format!(
            "{} of {} artifacts failed; re-run commit to retry",
            summary.failed, summary.total
        )));
    }
    let viewer_url = session.metadata().document_viewer_url();
    session
        .display
        .println(&format!("document viewer: {viewer_url}"));

    let Some(wait) = wait else {
        return Ok(());
    };
    let id = doc_id(session);
    let etag = summary.etag.as_deref();
    let cancel = session.cancel_token();
    let stored = format!(
        "the document is stored in teregen (etag {})",
        one_line(etag.unwrap_or("<none>"), Some(80))
    );
    match mirror::wait_published(
        || client.mirror_status(&id),
        summary.mirror,
        etag,
        wait,
        &cancel,
    )
    .await
    {
        WaitOutcome::Published => {
            session.display.println(&format!(
                "SVN mirror: published (etag {})",
                one_line(etag.unwrap_or("<none>"), Some(80))
            ));
            Ok(())
        }
        WaitOutcome::Stopped(why) => Err(CommandError::Other(format!("{why}; {stored}"))),
        WaitOutcome::Cancelled(last) => Err(CommandError::Cancelled(format!(
            "stopped waiting for the SVN mirror (last state: {last}); {stored}"
        ))),
    }
}

/// The loaded document's id, which its uploads are filed under.
fn doc_id(session: &Session) -> String {
    session
        .metadata()
        .base()
        .document
        .as_ref()
        .map(|doc| doc.id.clone())
        .unwrap_or_default()
}

/// [`check_line`] for `doc`, the loaded document, checked as `report_check`
/// checks the local copy.
pub(crate) fn document_check_line(session: &Session, doc: &ReportDocument) -> String {
    check_line(local_findings(session, doc).map(|f| Tally::of(&f)))
}

/// One `warning host-unaccounted <pointer>: <message>` line per such finding,
/// as `report_check` prints it.
fn unaccounted_lines(found: &[Finding]) -> Vec<String> {
    found
        .iter()
        .filter(|f| f.code == FindingCode::HostUnaccounted)
        .map(|f| {
            one_line(
                &format!("{} {} {}: {}", f.severity(), f.code, f.pointer, f.message),
                Some(500),
            )
        })
        .collect()
}

/// `report_check: <n> errors, <m> warnings` for the committed or exported
/// document, the nouns plural whatever the count so the line matches one
/// pattern, or why the check could not run. Never refuses: committing or
/// exporting an unfinished report is normal.
fn check_line(tally: Result<Tally, ReportCheckError>) -> String {
    match tally {
        Ok(t) => format!("report_check: {} errors, {} warnings", t.errors, t.warnings),
        Err(e) => format!("report_check: could not run ({e})"),
    }
}

/// How many artifacts an [`upload_and_report`] sent and how many of those
/// failed, the stored document's ETag and the mirror state read after it.
pub(crate) struct UploadSummary {
    pub total: usize,
    pub failed: usize,
    pub etag: Option<String>,
    pub mirror: MirrorRead,
}

/// Uploads the loaded document and every local artifact, printing the
/// "document stored", per-artifact, "skipped" and SVN mirror lines. The mirror
/// state is read once, best-effort: it never fails the upload. A document
/// failure is an `Err`, and so are a report schema that drifted from this build's, an
/// unreadable document with a schema addition or an unchecked schema, a
/// comment field holding an unexpanded `{{log:` or `{{file:` reference, and a
/// tester-writable field holding a C0 control character other than tab,
/// newline and carriage return, refused before anything is sent; an artifact
/// failure is only counted, so every artifact is still attempted.
pub(crate) async fn upload_and_report(
    session: &mut Session,
    client: &TeregenV2,
) -> Result<UploadSummary, CommandError> {
    if let Some(drift) = &session.metadata().base().schema_drift {
        return Err(CommandError::Other(format!(
            "teregen's report schema differs from this mtui's ({}); upgrade mtui before writing",
            one_line(drift, Some(500))
        )));
    }
    let base = session.metadata().base();
    if matches!(base.document_unmodelled, Unmodelled::Unreadable)
        && (!base.schema_additions.is_empty() || base.schema_unchecked)
    {
        return Err(CommandError::Other(
            "teregen's report schema adds properties this mtui does not model, and the loaded document could not be read whole to keep them; upgrade mtui before writing"
                .to_owned(),
        ));
    }
    // Expanded later, a placeholder would quote whatever log the session then holds.
    let placeholder = session.metadata().base().document.as_ref().and_then(|doc| {
        serde_json::to_value(doc)
            .ok()
            .and_then(|value| policy::unexpanded_log_comment(&value, ""))
    });
    if let Some((pointer, open)) = placeholder {
        return Err(CommandError::Other(format!(
            "{} holds an unexpanded `{open}` reference; remove it, or on MCP rewrite the \
             field with report_field_write, which expands the references it is sent",
            one_line(&pointer, Some(200))
        )));
    }
    let controls: Vec<control::ControlChar> = session
        .metadata()
        .base()
        .document
        .as_ref()
        .and_then(|doc| serde_json::to_value(doc).ok())
        .map(|value| control::in_document(&value))
        .unwrap_or_default()
        .into_iter()
        .filter(|found| found.owner == control::Owner::Tester)
        .map(|found| found.at)
        .collect();
    if let Some(first) = controls.first() {
        let more = match controls.len() {
            1 => String::new(),
            n => format!(" ({n} fields hold one; report_check lists each)"),
        };
        return Err(CommandError::Other(format!(
            "{} is a control character, which makes the report unreadable on TeReGen, so \
             nothing was sent{more}; {}. The edits stay saved",
            one_line(&first.to_string(), Some(200)),
            control::REMEDY
        )));
    }
    let report_wd = session
        .metadata()
        .base()
        .report_wd()
        .map_err(|e| CommandError::Other(format!("no report working directory: {e}")))?;
    let install_logs = session.config.install_logs.clone();

    let (wd, logs) = (report_wd.clone(), install_logs.clone());
    tokio::task::spawn_blocking(move || pack_oversized(&wd, &logs))
        .await
        .map_err(|e| CommandError::Other(format!("packing oversized logs failed: {e}")))?
        .map_err(|e| CommandError::Other(format!("packing oversized logs failed: {e}")))?;
    let collected = collect_artifacts(&report_wd, &install_logs)
        .map_err(|e| CommandError::Other(format!("collecting artifacts failed: {e}")))?;

    let base = session.metadata_mut().base_mut();
    let loaded_etag = base.document_etag.clone();
    let report = upload_current(base, client, collected.files)
        .await
        .map_err(|e| CommandError::Other(format!("uploading to teregen failed: {e}")))?;
    if let Some(line) = super::support::delete_failure_line(session, "committed, but ") {
        session.display.println(&line);
    }

    session.display.println(&format!(
        "document stored in teregen (etag {})",
        report.etag.as_deref().unwrap_or("<none>")
    ));
    match &report.statistics {
        StatisticsOutcome::Sent => {}
        StatisticsOutcome::Rejected(pointers) => session.display.println(&format!(
            "statistics not stored: teregen refused {}; the document was stored with teregen's own",
            one_line(&pointers.join(", "), Some(500))
        )),
        StatisticsOutcome::ServerUnreadable => session.display.println(
            "statistics not stored: teregen's copy could not be read, so it was sent back unchanged",
        ),
    }

    let total = report.artifacts.len();
    let mut failed = 0usize;
    for (name, result) in &report.artifacts {
        match result {
            Ok(ArtifactStored::Created) => {
                session.display.println(&format!("artifact {name}: new"));
            }
            Ok(ArtifactStored::Replaced) => {
                session
                    .display
                    .println(&format!("artifact {name}: replaced"));
            }
            Err(e) => {
                failed += 1;
                session
                    .display
                    .println(&format!("artifact {name}: FAILED: {e}"));
            }
        }
    }
    for path in &collected.skipped {
        session
            .display
            .println(&format!("skipped {} (not a regular file)", path.display()));
    }
    let mirror = client.mirror_status(&doc_id(session)).await;
    for line in mirror::report_lines(&mirror, report.etag.as_deref()) {
        session.display.println(&line);
    }
    // An unchanged document keeps its ETag, and TeReGen still replaces it.
    if total > failed || report.etag != loaded_etag {
        note_minimal_upload(session);
    }
    Ok(UploadSummary {
        total,
        failed,
        etag: report.etag,
        mirror,
    })
}

/// Why [`record_onto_document`] did not finish.
pub(crate) enum RecordError {
    /// Refused before the document was touched.
    Refused(CommandError),
    /// Nothing was stored: the document edit was rolled back.
    Upload(CommandError),
    /// The document was stored, but this many artifacts were not.
    ArtifactsFailed(usize),
}

/// Applies `edit` to the loaded document, marks `touched` as authored, then
/// uploads the document and the artifacts as `commit` does.
///
/// Refuses a stale-loaded report first unless `allow_stale` is set
/// ([`stale_hash_gate`]), as [`Refused`](RecordError::Refused). On an
/// [`Upload`](RecordError::Upload) error the document and its dirty flag are
/// restored, so a failed action leaves nothing half-done.
pub(crate) async fn record_onto_document(
    session: &mut Session,
    client: &TeregenV2,
    touched: &[&str],
    allow_stale: bool,
    edit: impl FnOnce(&mut ReportDocument),
) -> Result<(), RecordError> {
    stale_hash_gate(session, allow_stale).map_err(RecordError::Refused)?;
    if let Some(rrid) = session.metadata().rrid().map(ToString::to_string) {
        pending_edits_guard(session, &rrid).map_err(RecordError::Refused)?;
    }
    let base = session.metadata_mut().base_mut();
    let saved = base.document.clone();
    let was_dirty = base.document_dirty;
    let Some(document) = base.document.as_mut() else {
        return Err(RecordError::Upload(CommandError::Other(
            "no report document is loaded".to_owned(),
        )));
    };
    edit(document);
    // Uploaded next, so a failed save only matters if the upload fails too.
    if let Ok(Some(job)) = base.mark_document_authored_deferred(touched)
        && let Err(e) = tokio::task::spawn_blocking(move || job.run())
            .await
            .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()))
    {
        tracing::warn!(error = %e, "uncommitted document edits not saved");
    }

    match upload_and_report(session, client).await {
        Ok(summary) if summary.failed == 0 => Ok(()),
        Ok(summary) => Err(RecordError::ArtifactsFailed(summary.failed)),
        Err(e) => {
            let base = session.metadata_mut().base_mut();
            base.document = saved;
            base.document_dirty = was_dirty;
            base.sync_uncommitted().await;
            Err(RecordError::Upload(e))
        }
    }
}

/// The review action a reviewer is recorded for; only shapes the refusal text.
#[derive(Clone, Copy)]
pub(crate) enum ReviewAction {
    Approve,
    Reject,
}

impl ReviewAction {
    fn verb(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::Reject => "reject",
        }
    }

    fn gerund(self) -> &'static str {
        match self {
            Self::Approve => "approving",
            Self::Reject => "rejecting",
        }
    }
}

/// A reviewer record whose inputs are checked, so nothing but the upload is
/// left to fail: build it with [`prepare_reviewer`] before any other check
/// that might refuse the action, then [`record`](Self::record).
pub(crate) struct ReviewerRecord {
    name: String,
    action: ReviewAction,
    client: TeregenV2,
}

/// Checks what recording a reviewer needs and reads no state beyond oscrc: a
/// non-empty name, a loaded document and a teregen writer.
pub(crate) fn prepare_reviewer(
    session: &Session,
    name: &str,
    action: ReviewAction,
) -> Result<ReviewerRecord, CommandError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(CommandError::Other(format!(
            "reviewer must be a non-empty string; not {}",
            action.gerund()
        )));
    }
    if let Some(c) = name.chars().find(|c| control::is_refused(*c)) {
        return Err(CommandError::Other(format!(
            "--reviewer holds U+{:04X}, a control character the report cannot hold; not {}",
            u32::from(c),
            action.gerund()
        )));
    }
    require_document(session)?;
    untouched_minimal_guard(session, action.verb(), "the reviewer")?;
    Ok(ReviewerRecord {
        name: name.to_owned(),
        action,
        client: teregen_v2_writer(session)?,
    })
}

impl ReviewerRecord {
    /// Records the reviewer on the report document and uploads it with the
    /// artifacts to teregen. `Err` aborts the action rather than swallowing the
    /// record/upload failure. A stale-loaded report is refused unless
    /// `allow_stale`.
    pub(crate) async fn record(
        &self,
        session: &mut Session,
        allow_stale: bool,
    ) -> Result<(), CommandError> {
        record_reviewer_document(session, &self.client, &self.name, self.action, allow_stale).await
    }
}

/// The document-path half of [`ReviewerRecord::record`]: set `people.reviewer.name` on
/// the document and upload it with the artifacts, as `commit` does. The
/// in-memory reviewer is set only once the upload succeeded.
pub(crate) async fn record_reviewer_document(
    session: &mut Session,
    client: &TeregenV2,
    name: &str,
    action: ReviewAction,
    allow_stale: bool,
) -> Result<(), CommandError> {
    record_onto_document(session, client, &["people.reviewer"], allow_stale, |doc| {
        doc.people.reviewer.name = Req(Some(name.to_owned()));
    })
    .await
    .map_err(|e| match e {
        RecordError::Refused(e) => e,
        RecordError::Upload(e) => CommandError::Other(format!(
            "failed to record reviewer on teregen, not {}: {e}",
            action.gerund()
        )),
        RecordError::ArtifactsFailed(n) => CommandError::Other(format!(
            "{n} artifact upload(s) failed, not {}; the reviewer is already stored on \
             teregen, re-run {} to retry the artifacts",
            action.gerund(),
            action.verb()
        )),
    })?;
    session.metadata_mut().base_mut().reviewer = name.to_owned();
    Ok(())
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{method, path as wpath};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::commands::testkit::teregen::{
        minimal_document, mount_auth_success, set_bare_report_wd, store_path, teregen_v2_client,
    };
    use crate::commands::testkit::{empty_session, matches, session_with_hosts};

    #[test]
    fn complete_offers_allow_stale_and_templates_no_hosts() {
        let (session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let out = Commit.complete(&session, "", "commit ");
        assert!(out.contains(&"--allow-stale".to_owned()), "{out:?}");
        assert!(out.contains(&"--if-revision".to_owned()), "{out:?}");
        assert!(!out.contains(&"--msg".to_owned()), "{out:?}");
        assert!(out.contains(&"SUSE:Maintenance:1:1".to_owned()), "{out:?}");
        assert!(!out.contains(&"h1".to_owned()), "{out:?}");
    }

    #[test]
    fn name_and_fanout_scope() {
        assert_eq!(Commit.name(), "commit");
        assert_eq!(Commit.scope(), Scope::Explicit);
    }

    #[tokio::test]
    async fn no_report_is_refused() {
        let (mut session, _buf) = empty_session();
        let args = matches(&Commit, &[]);
        let err = Commit.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::NoDocument), "{err:?}");
    }

    /// A template that loaded with a stale Gitea hash (`load_template
    /// --force-continue`) refuses `commit` unless `--allow-stale` is given —
    /// checked before the document is looked at.
    #[tokio::test]
    async fn refuses_stale_template_without_allow_stale() {
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        session.metadata_mut().base_mut().stale_hash_warning =
            Some("template hash mismatch (stale checkout)".to_owned());

        let args = matches(&Commit, &[]);
        let err = Commit.call(&mut session, &args).await.unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("--allow-stale")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn document_path_happy_prints_stored_and_artifact_lines() {
        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        mount_auth_success(&server).await;
        let doc_id = "SUSE:Maintenance:1:1";
        let doc = minimal_document(doc_id);
        Mock::given(method("PUT"))
            .and(wpath(format!("/reports/{doc_id}")))
            .respond_with(
                ResponseTemplate::new(202)
                    .set_body_string(serde_json::to_string(&doc).unwrap())
                    .insert_header("etag", "\"fresh\""),
            )
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(wpath(format!("/reports/{doc_id}/artifacts/h1.log")))
            .respond_with(ResponseTemplate::new(201))
            .mount(&server)
            .await;

        let (mut session, buf) = session_with_hosts(doc_id, &["h1"], "ok");
        let tmp = set_bare_report_wd(&mut session);
        std::fs::create_dir_all(tmp.path().join("install_logs")).unwrap();
        std::fs::write(tmp.path().join("install_logs/h1.log"), b"log").unwrap();
        session.metadata_mut().base_mut().document = Some(doc);
        session.metadata_mut().base_mut().document_etag = Some("\"stale\"".to_owned());

        let client = teregen_v2_client(&server, store_file);
        commit_document(&mut session, &client, None).await.unwrap();

        let out = buf.contents();
        assert!(
            out.contains("document stored in teregen (etag \"fresh\")"),
            "{out}"
        );
        assert!(out.contains("artifact h1.log: new"), "{out}");
        assert!(
            out.contains(
                "document viewer: https://qam.suse.de/reports/SUSE:Maintenance:1:1/report"
            ),
            "{out}"
        );
        assert!(out.contains("legacy log view may lag"), "{out}");
        // The verdict and the manual workflow's two sections; nothing names h1.
        assert!(
            out.lines()
                .any(|l| l == "report_check: 3 errors, 1 warnings"),
            "{out}"
        );
    }

    const NOTE: &str = "is a minimal report that was written to, so TeReGen keeps it and will \
                        not replace it with the full report when a product composes the update; ";
    const ASK: &str = "`regenerate --force` asks for the full report";
    const DISCARD: &str = "`regenerate --force --discard-authored` asks for the full report and \
                           discards what this one holds";
    const EDITED: &str = "TeReGen refuses `regenerate` once its copy holds a verdict, a tester \
                          or a tester-filed issue";

    /// After `commit` stored something on a minimal report, one note says
    /// TeReGen will not replace it, and how `regenerate` can still ask for
    /// the full report. An unchanged document with no stored artifact stores
    /// nothing new, and a full report is not a minimal one: no note.
    /// Mutations caught: the note unconditional, the artifact or the `ETag`
    /// half of its condition dropped, a failed artifact counted as stored,
    /// the endings swapped, or the note printed for a report with targets.
    #[tokio::test]
    async fn commit_notes_that_a_minimal_report_was_written_to() {
        use crate::commands::testkit::no_targets_session;
        for (case, minimal, edit, etag, artifact, ending) in [
            ("changed", true, "", "\"fresh\"", None, Some(ASK)),
            (
                "commented",
                true,
                "comment",
                "\"fresh\"",
                None,
                Some(DISCARD),
            ),
            ("decided", true, "verdict", "\"fresh\"", None, Some(EDITED)),
            ("unchanged", true, "", "\"loaded\"", None, None),
            ("artifact", true, "", "\"loaded\"", Some(201), Some(ASK)),
            ("failed artifact", true, "", "\"loaded\"", Some(500), None),
            ("full", false, "verdict", "\"fresh\"", Some(201), None),
        ] {
            let server = MockServer::start().await;
            let (_dir, store_file) = store_path();
            mount_auth_success(&server).await;
            let (mut session, buf) = if minimal {
                let (session, buf, _conns) = no_targets_session(&[]);
                (session, buf)
            } else {
                let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &[], "ok");
                session.metadata_mut().base_mut().document =
                    Some(minimal_document("SUSE:Maintenance:1:1"));
                (session, buf)
            };
            let tmp = set_bare_report_wd(&mut session);
            if artifact.is_some() {
                std::fs::create_dir_all(tmp.path().join("install_logs")).unwrap();
                std::fs::write(tmp.path().join("install_logs/h1.log"), b"log").unwrap();
            }
            let base = session.metadata_mut().base_mut();
            base.document_etag = Some("\"loaded\"".to_owned());
            let doc = base.document.as_mut().unwrap();
            match edit {
                "verdict" => {
                    doc.verdict = Req(Some(mtui_types::report_document::Verdict::Passed));
                }
                "comment" => doc.comment = Req(Some("fine".to_owned())),
                _ => {}
            }
            let id = doc.id.clone();
            Mock::given(method("PUT"))
                .and(wpath(format!("/reports/{id}")))
                .respond_with(
                    ResponseTemplate::new(202)
                        .set_body_string(serde_json::to_string(doc).unwrap())
                        .insert_header("etag", etag),
                )
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("PUT"))
                .and(wpath(format!("/reports/{id}/artifacts/h1.log")))
                .respond_with(ResponseTemplate::new(artifact.unwrap_or(201)))
                .expect(u64::from(artifact.is_some()))
                .mount(&server)
                .await;

            let client = teregen_v2_client(&server, store_file);
            let res = commit_document(&mut session, &client, None).await;

            assert_eq!(res.is_err(), artifact == Some(500), "{case}: {res:?}");
            let out = buf.contents();
            let notes: Vec<&str> = out
                .lines()
                .filter(|l| l.starts_with("note: ") && !l.contains("legacy log view"))
                .collect();
            let wanted: Vec<String> = ending
                .map(|ending| format!("note: {id} {NOTE}{ending}"))
                .into_iter()
                .collect();
            assert_eq!(notes, wanted, "{case}: {out}");
            server.verify().await;
        }
    }

    /// A record onto a minimal report (`approve -r`, `request_review`) is an
    /// upload too: the note comes once, after the upload's own lines.
    /// Mutations caught: the note left to `commit` alone, or printed twice.
    #[tokio::test]
    async fn a_record_onto_a_minimal_report_notes_that_it_was_written_to() {
        use crate::commands::testkit::no_targets_session;
        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        mount_auth_success(&server).await;
        let (mut session, buf, _conns) = no_targets_session(&[]);
        let _tmp = set_bare_report_wd(&mut session);
        let base = session.metadata_mut().base_mut();
        base.document_etag = Some("\"loaded\"".to_owned());
        let doc = base.document.as_mut().unwrap();
        doc.comment = Req(Some("fine".to_owned()));
        let id = doc.id.clone();
        Mock::given(method("PUT"))
            .and(wpath(format!("/reports/{id}")))
            .respond_with(
                ResponseTemplate::new(202)
                    .set_body_string(serde_json::to_string(doc).unwrap())
                    .insert_header("etag", "\"fresh\""),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = teregen_v2_client(&server, store_file);
        let res = record_onto_document(&mut session, &client, &["people"], false, |_| {}).await;

        assert!(res.is_ok());
        let out = buf.contents();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], "document stored in teregen (etag \"fresh\")");
        let notes: Vec<usize> = (0..lines.len())
            .filter(|&at| lines[at].starts_with("note: "))
            .collect();
        assert_eq!(notes, [lines.len() - 1], "{out}");
        assert_eq!(
            lines[lines.len() - 1],
            format!("note: {id} {NOTE}{DISCARD}")
        );
        server.verify().await;
    }

    /// `commit --all-templates` leaves a minimal report alone that holds no
    /// tester content, no uncommitted edit and no artifact, and says why; a
    /// `commit` of that template alone uploads it; a pending saved copy is
    /// refused as on any report. Mutations caught: the skip dropped or applied
    /// to a single commit, one of its conditions dropped, or a report
    /// directory that cannot be read taken for one with no artifact.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_fan_out_commit_skips_an_untouched_minimal_report() {
        use crate::commands::testkit::{fake_report, no_targets_session};
        const FULL: &str = "SUSE:Maintenance:1:1";
        for (case, fan_out, edit, skipped) in [
            ("untouched", true, "", true),
            ("commented", true, "comment", false),
            ("pending", true, "pending", false),
            ("dirty", true, "dirty", false),
            ("artifact", true, "artifact", false),
            ("no directory", true, "no directory", false),
            ("bad artifact", true, "bad artifact", false),
            ("alone", false, "", false),
        ] {
            let server = MockServer::start().await;
            mount_auth_success(&server).await;
            let (mut session, buf, _conns) = no_targets_session(&[]);
            session.config.teregen_api_v2 = server.uri();
            session.config.obs_api_url = server.uri();
            let dir = tempfile::tempdir().unwrap();
            let _oscrc = crate::test_support::NoOscrc::set_to(
                &crate::commands::testkit::teregen::write_oscrc(dir.path(), &server),
            );
            let tmp = set_bare_report_wd(&mut session);
            let base = session.metadata_mut().base_mut();
            base.document_etag = Some("\"loaded\"".to_owned());
            match edit {
                "comment" => {
                    base.document.as_mut().unwrap().comment = Req(Some("fine".to_owned()));
                }
                "dirty" => base.document_dirty = true,
                "pending" => {
                    base.document_dirty = true;
                    base.pending_uncommitted = Some(mtui_testreport::PendingEdits {
                        path: "/nowhere/document.uncommitted.json".into(),
                        saved: Err("unread".to_owned()),
                    });
                }
                "artifact" => {
                    std::fs::create_dir_all(tmp.path().join("results")).unwrap();
                    std::fs::write(tmp.path().join("results/h1.log"), b"log").unwrap();
                }
                "no directory" => base.path = None,
                "bad artifact" => {
                    std::fs::create_dir_all(tmp.path().join("results")).unwrap();
                    std::fs::write(tmp.path().join("results/not a name"), b"log").unwrap();
                }
                _ => {}
            }
            let minimal = base.document.clone().unwrap();
            let id = minimal.id.clone();
            let mut full = fake_report(FULL, &[], "ok");
            let full_wd = tempfile::tempdir().unwrap();
            full.base_mut().document = Some(minimal_document(FULL));
            full.base_mut().document_etag = Some("\"loaded\"".to_owned());
            full.base_mut().path = Some(full_wd.path().join("metadata.json"));
            session.templates.add(full);
            for (rrid, body) in [
                (
                    FULL,
                    serde_json::to_string(&minimal_document(FULL)).unwrap(),
                ),
                (id.as_str(), serde_json::to_string(&minimal).unwrap()),
            ] {
                Mock::given(method("PUT"))
                    .and(wpath(format!("/reports/{rrid}")))
                    .respond_with(
                        ResponseTemplate::new(202)
                            .set_body_string(body)
                            .insert_header("etag", "\"fresh\""),
                    )
                    .mount(&server)
                    .await;
            }
            Mock::given(method("PUT"))
                .and(wpath(format!("/reports/{id}/artifacts/h1.log")))
                .respond_with(ResponseTemplate::new(201))
                .mount(&server)
                .await;

            let argv: &[&str] = if fan_out {
                &["--all-templates"]
            } else {
                &["-T", &id]
            };
            let args = crate::engine::command_parser(&Commit)
                .try_get_matches_from(argv)
                .unwrap();
            let res = Commit.run(&mut session, &args).await;

            let unreadable = matches!(case, "no directory" | "bad artifact" | "pending");
            assert_eq!(res.is_err(), unreadable, "{case}: {res:?}");
            if case == "pending" {
                assert_eq!(
                    res.as_ref().unwrap_err().to_string(),
                    format!(
                        "fan-out failed on {id} ({id}: uploading to teregen failed: uncommitted \
                         edits saved by an earlier run are waiting at \
                         /nowhere/document.uncommitted.json; load_template with \
                         --restore-uncommitted or --discard-authored first)"
                    )
                );
            }
            let out = buf.contents();
            let skips: Vec<&str> = out.lines().filter(|l| l.starts_with("skipped")).collect();
            let wanted: Vec<String> = skipped
                .then(|| {
                    format!(
                        "skipped: the loaded copy holds no tester content and there is no \
                         artifact to upload, and an upload that changes it stops TeReGen replacing \
                         a minimal report with the full one; a `commit` of this template \
                         alone uploads it ({id} is a minimal report: no product composes this \
                         update, so \
                         there is nothing to install)"
                    )
                })
                .into_iter()
                .collect();
            assert_eq!(skips, wanted, "{case}: {out}");
            let requests = server.received_requests().await.unwrap();
            let puts = |rrid: &str| {
                let path = format!("/reports/{rrid}");
                requests
                    .iter()
                    .filter(|r| r.method == wiremock::http::Method::PUT && r.url.path() == path)
                    .count()
            };
            assert_eq!(puts(&id), usize::from(!skipped && !unreadable), "{case}");
            assert_eq!(puts(FULL), usize::from(fan_out), "{case}");
        }
    }

    /// An install log over the artifact cap is uploaded gzipped, under its
    /// `.log.gz` name, after the document. Mutation caught: packing after the
    /// artifacts are collected.
    #[tokio::test]
    async fn an_oversized_install_log_is_uploaded_packed() {
        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        mount_auth_success(&server).await;
        let doc_id = "SUSE:Maintenance:1:1";
        let doc = minimal_document(doc_id);
        Mock::given(method("PUT"))
            .and(wpath(format!("/reports/{doc_id}")))
            .respond_with(
                ResponseTemplate::new(202).set_body_string(serde_json::to_string(&doc).unwrap()),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(wpath(format!("/reports/{doc_id}/artifacts/h1.log.gz")))
            .respond_with(ResponseTemplate::new(201))
            .expect(1)
            .mount(&server)
            .await;

        let (mut session, buf) = session_with_hosts(doc_id, &["h1"], "ok");
        let tmp = set_bare_report_wd(&mut session);
        std::fs::create_dir_all(tmp.path().join("install_logs")).unwrap();
        let big = vec![b'z'; mtui_datasources::MAX_API_BODY + 1];
        std::fs::write(tmp.path().join("install_logs/h1.log"), &big).unwrap();
        session.metadata_mut().base_mut().document = Some(doc);
        session.metadata_mut().base_mut().document_etag = Some("\"x\"".to_owned());

        let client = teregen_v2_client(&server, store_file);
        commit_document(&mut session, &client, None).await.unwrap();

        assert!(buf.contents().contains("artifact h1.log.gz: new"));
        assert!(!tmp.path().join("install_logs/h1.log").exists());
        let sent = server.received_requests().await.unwrap();
        let body = &sent
            .iter()
            .rfind(|r| r.method.as_str() == "PUT")
            .unwrap()
            .body;
        let mut unpacked = Vec::new();
        std::io::Read::read_to_end(
            &mut mtui_testreport::maybe_gunzip(body.as_slice()).unwrap(),
            &mut unpacked,
        )
        .unwrap();
        assert!(unpacked == big, "the upload decodes to the log");
    }

    /// `commit` prints each uploaded install log of a host the document never
    /// names, before anything else, and nothing once a comment names it.
    /// Mutation caught: counting the warning without printing it.
    #[tokio::test]
    async fn commit_prints_an_unaccounted_host_first() {
        for (comment, warned) in [(None, true), (Some("h1 was a stand-in"), false)] {
            let server = MockServer::start().await;
            let (_dir, store_file) = store_path();
            mount_auth_success(&server).await;
            let doc_id = "SUSE:Maintenance:1:1";
            let mut doc = minimal_document(doc_id);
            doc.comment = Req(comment.map(str::to_owned));
            Mock::given(method("PUT"))
                .and(wpath(format!("/reports/{doc_id}")))
                .respond_with(
                    ResponseTemplate::new(202)
                        .set_body_string(serde_json::to_string(&doc).unwrap())
                        .insert_header("etag", "\"fresh\""),
                )
                .mount(&server)
                .await;
            Mock::given(method("PUT"))
                .and(wpath(format!("/reports/{doc_id}/artifacts/h1.log")))
                .respond_with(ResponseTemplate::new(201))
                .mount(&server)
                .await;
            let (mut session, buf) = session_with_hosts(doc_id, &["h1"], "ok");
            let tmp = set_bare_report_wd(&mut session);
            std::fs::create_dir_all(tmp.path().join("install_logs")).unwrap();
            std::fs::write(tmp.path().join("install_logs/h1.log"), b"log").unwrap();
            session.metadata_mut().base_mut().document = Some(doc);
            session.metadata_mut().base_mut().document_etag = Some("\"stale\"".to_owned());

            let client = teregen_v2_client(&server, store_file);
            commit_document(&mut session, &client, None).await.unwrap();

            let out = buf.contents();
            let warning = "warning host-unaccounted /testing/install/checks: h1: commit uploads \
                           its install log, but no testing.install.checks row and no \
                           tester-written field names the host; add its row, or say in a \
                           comment what it was used for";
            let count = format!("report_check: 3 errors, {} warnings", u8::from(warned));
            assert_eq!(out.lines().next() == Some(warning), warned, "{out}");
            assert_eq!(
                out.lines().filter(|l| *l == warning).count(),
                usize::from(warned)
            );
            assert!(out.lines().any(|l| l == count), "{out}");
        }
    }

    #[test]
    fn the_check_line_is_plural_whatever_the_count_or_says_it_could_not_run() {
        assert_eq!(
            check_line(Ok(Tally {
                errors: 1,
                warnings: 1,
                notes: 1
            })),
            "report_check: 1 errors, 1 warnings"
        );
        assert_eq!(
            check_line(Err(ReportCheckError::NoWorkingDirectory)),
            "report_check: could not run (cannot look for install logs: the report has no \
             working directory)"
        );
    }

    /// A file where the install logs directory should be holds no log, for the
    /// check as for the upload: the commit succeeds, and its line counts the
    /// warning. Mutations caught: refusing on findings, a singular noun at a
    /// count of one, a check that reads the directory differently from the
    /// upload.
    #[tokio::test]
    async fn commit_succeeds_on_findings_and_counts_them_in_plural() {
        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        mount_auth_success(&server).await;
        let doc_id = "SUSE:Maintenance:99999:999999";
        let doc: ReportDocument = mtui_types::fixtures::MAXIMAL.parse().unwrap();
        Mock::given(method("PUT"))
            .and(wpath(format!("/reports/{doc_id}")))
            .respond_with(
                ResponseTemplate::new(202)
                    .set_body_string(serde_json::to_string(&doc).unwrap())
                    .insert_header("etag", "\"fresh\""),
            )
            .mount(&server)
            .await;

        let (mut session, buf) = session_with_hosts(doc_id, &["h1"], "ok");
        let tmp = set_bare_report_wd(&mut session);
        session.config.install_logs = "install_logs".into();
        std::fs::write(tmp.path().join("install_logs"), b"not a directory").unwrap();
        session.metadata_mut().base_mut().document = Some(doc);
        session.metadata_mut().base_mut().document_etag = Some("\"stale\"".to_owned());

        session.metadata_mut().base_mut().workflow = mtui_types::Workflow::Manual;
        let client = teregen_v2_client(&server, store_file);
        commit_document(&mut session, &client, None).await.unwrap();

        let out = buf.contents();
        assert!(out.contains("document stored in teregen"), "{out}");
        // The contradiction; the failed row, the missing install log and two
        // updated hosts quoting no rollback or cleanup.
        assert!(
            out.lines()
                .any(|l| l == "report_check: 1 errors, 4 warnings"),
            "{out}"
        );
    }

    /// A malformed value in the `statistics` TeReGen last sent is one more
    /// warning in the count. Mutation caught: the warning raised by
    /// `report_check` alone, outside what `commit` counts.
    #[tokio::test]
    async fn commit_counts_a_malformed_statistics_value() {
        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        mount_auth_success(&server).await;
        let doc_id = "SUSE:Maintenance:99999:999999";
        let doc: ReportDocument = mtui_types::fixtures::MAXIMAL.parse().unwrap();
        Mock::given(method("PUT"))
            .and(wpath(format!("/reports/{doc_id}")))
            .respond_with(
                ResponseTemplate::new(202)
                    .set_body_string(serde_json::to_string(&doc).unwrap())
                    .insert_header("etag", "\"fresh\""),
            )
            .mount(&server)
            .await;
        let mut raw = serde_json::to_value(&doc).unwrap();
        raw["statistics"] = serde_json::json!({"time": {"wall": {"total": -1}}});

        let mut counts = Vec::new();
        for malformed in [false, true] {
            let (mut session, buf) = session_with_hosts(doc_id, &["h1"], "ok");
            let _tmp = set_bare_report_wd(&mut session);
            let base = session.metadata_mut().base_mut();
            base.document = Some(doc.clone());
            base.document_etag = Some("\"stale\"".to_owned());
            if malformed {
                base.adopt_unmodelled(&raw.to_string());
            }
            let client = teregen_v2_client(&server, store_file.clone());
            commit_document(&mut session, &client, None).await.unwrap();
            let out = buf.contents();
            let line = out.lines().find(|l| l.starts_with("report_check: "));
            counts.push(line.map(str::to_owned));
        }

        assert_eq!(
            counts,
            [
                Some("report_check: 1 errors, 4 warnings".to_owned()),
                Some("report_check: 1 errors, 5 warnings".to_owned()),
            ]
        );
    }

    /// `commit` counts the document offline: a stale `no host` over an
    /// inventory that serves the slot adds no warning. Mutation caught:
    /// running `report_check`'s live step in the count.
    #[tokio::test]
    async fn commit_does_not_probe_a_stated_gap() {
        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        mount_auth_success(&server).await;
        let doc_id = "SUSE:Maintenance:99999:999999";
        let mut v: serde_json::Value = serde_json::from_str(mtui_types::fixtures::MAXIMAL).unwrap();
        v["install"]["test_platforms"] = serde_json::json!([
            {"base": {"class": "sles", "major": "15", "minor": "5"}, "archs": ["x86_64"]}
        ]);
        v["comment"] = serde_json::json!("Not on host: SLES 15-SP5 x86_64 — no host; cover: none");
        let doc: ReportDocument = v.to_string().parse().unwrap();
        Mock::given(method("PUT"))
            .and(wpath(format!("/reports/{doc_id}")))
            .respond_with(
                ResponseTemplate::new(202)
                    .set_body_string(serde_json::to_string(&doc).unwrap())
                    .insert_header("etag", "\"fresh\""),
            )
            .mount(&server)
            .await;

        let (mut session, buf) = session_with_hosts(doc_id, &["h1"], "ok");
        let tmp = set_bare_report_wd(&mut session);
        let inventory = tmp.path().join("refhosts.yml");
        std::fs::write(&inventory, mtui_types::fixtures::REFHOSTS_YML).unwrap();
        session.config.refhosts_resolvers = "path".to_owned();
        session.config.refhosts_path = inventory;
        let offline = check_line(local_findings(&session, &doc).map(|f| Tally::of(&f)));
        session.metadata_mut().base_mut().document = Some(doc);
        session.metadata_mut().base_mut().document_etag = Some("\"stale\"".to_owned());
        let client = teregen_v2_client(&server, store_file);
        commit_document(&mut session, &client, None).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("document stored in teregen"), "{out}");
        assert!(out.lines().any(|l| l == offline), "{offline}\n{out}");
    }

    /// Quoted blocks no log can be compared with are counted. Mutation
    /// caught: skipping a host's blocks without a finding, which leaves the
    /// count line clean.
    #[tokio::test]
    async fn blocks_not_compared_with_the_protocol_are_counted() {
        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        mount_auth_success(&server).await;
        let doc_id = "SUSE:Maintenance:99999:999999";
        let mut v: serde_json::Value = serde_json::from_str(mtui_types::fixtures::MAXIMAL).unwrap();
        v["testing"]["regression"]["comment"] = serde_json::json!(
            "```text\nh1 (log:h1:1)\n$ uname -r\n6.4.0\n[exit code 0, runtime 1 s]\n```"
        );
        let doc: ReportDocument = v.to_string().parse().unwrap();
        Mock::given(method("PUT"))
            .and(wpath(format!("/reports/{doc_id}")))
            .respond_with(
                ResponseTemplate::new(202)
                    .set_body_string(serde_json::to_string(&doc).unwrap())
                    .insert_header("etag", "\"fresh\""),
            )
            .mount(&server)
            .await;

        let (mut session, buf) = session_with_hosts(doc_id, &["h1"], "ok");
        let tmp = set_bare_report_wd(&mut session);
        session.config.install_logs = "install_logs".into();
        std::fs::write(tmp.path().join("install_logs"), b"not a directory").unwrap();
        session.metadata_mut().base_mut().document = Some(doc);
        session.metadata_mut().base_mut().document_etag = Some("\"stale\"".to_owned());
        session.metadata_mut().base_mut().workflow = mtui_types::Workflow::Manual;
        let client = teregen_v2_client(&server, store_file);
        commit_document(&mut session, &client, None).await.unwrap();

        let out = buf.contents();
        // The plural test's findings, and h1's block that no log holds.
        assert!(
            out.lines()
                .any(|l| l == "report_check: 1 errors, 5 warnings"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn document_path_412_errors_and_leaves_document_unchanged() {
        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        mount_auth_success(&server).await;
        let doc_id = "SUSE:Maintenance:1:1";
        Mock::given(method("PUT"))
            .and(wpath(format!("/reports/{doc_id}")))
            .respond_with(
                ResponseTemplate::new(412)
                    .set_body_json(serde_json::json!({"error": "precondition failed"})),
            )
            .mount(&server)
            .await;

        let (mut session, _buf) = session_with_hosts(doc_id, &["h1"], "ok");
        let _tmp = set_bare_report_wd(&mut session);
        session.metadata_mut().base_mut().document = Some(minimal_document(doc_id));
        session.metadata_mut().base_mut().document_etag = Some("\"stale\"".to_owned());
        let before_doc = session.metadata().base().document.clone();
        let before_etag = session.metadata().base().document_etag.clone();

        let client = teregen_v2_client(&server, store_file);
        let err = commit_document(&mut session, &client, None)
            .await
            .unwrap_err();
        assert!(matches!(err, CommandError::Other(_)));
        assert_eq!(session.metadata().base().document, before_doc);
        assert_eq!(session.metadata().base().document_etag, before_etag);

        let requests = server.received_requests().await.unwrap();
        let artifact_puts = requests
            .iter()
            .filter(|r| r.url.path().contains("/artifacts/"))
            .count();
        assert_eq!(artifact_puts, 0, "a 412 must send no artifacts");
    }

    /// A schema that drifted from this build's refuses every write: no request
    /// of any kind reaches teregen. Mutation caught: removing the guard sends
    /// the document PUT.
    #[tokio::test]
    async fn document_path_schema_drift_sends_nothing() {
        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        let doc_id = "SUSE:Maintenance:1:1";
        let (mut session, _buf) = session_with_hosts(doc_id, &["h1"], "ok");
        let _tmp = set_bare_report_wd(&mut session);
        let base = session.metadata_mut().base_mut();
        base.document = Some(minimal_document(doc_id));
        base.document_etag = Some("\"x\"".to_owned());
        base.schema_drift = Some("/properties/kind: \"a\" != \"b\"".to_owned());

        let client = teregen_v2_client(&server, store_file);
        let err = commit_document(&mut session, &client, None)
            .await
            .unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m)
                if m.contains("upgrade mtui") && m.contains("/properties/kind")),
            "{err:?}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// A `{{log:` placeholder never reaches teregen. Mutation caught: removing
    /// the guard sends the document PUT.
    #[tokio::test]
    async fn document_path_log_placeholder_sends_nothing() {
        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        mount_auth_success(&server).await;
        let doc_id = "SUSE:Maintenance:1:1";
        let mut doc = minimal_document(doc_id);
        Mock::given(method("PUT"))
            .and(wpath(format!("/reports/{doc_id}")))
            .respond_with(
                ResponseTemplate::new(202)
                    .set_body_string(serde_json::to_string(&doc).unwrap())
                    .insert_header("etag", "\"fresh\""),
            )
            .mount(&server)
            .await;
        doc.comment = Req(Some("see {{log:h1:3}}".to_owned()));
        let (mut session, _buf) = session_with_hosts(doc_id, &["h1"], "ok");
        let _tmp = set_bare_report_wd(&mut session);
        let base = session.metadata_mut().base_mut();
        base.document = Some(doc);
        base.document_etag = Some("\"x\"".to_owned());

        let client = teregen_v2_client(&server, store_file);
        let err = commit_document(&mut session, &client, None)
            .await
            .unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m)
                if m == "/comment holds an unexpanded `{{log:` reference; remove it, or on \
                         MCP rewrite the field with report_field_write, which expands the \
                         references it is sent"),
            "{err:?}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// A `{{file:` placeholder never reaches teregen either, and the refusal
    /// names its kind. Mutation caught: a guard matching only `{{log:` sends
    /// the document PUT.
    #[tokio::test]
    async fn document_path_file_placeholder_sends_nothing() {
        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        mount_auth_success(&server).await;
        let doc_id = "SUSE:Maintenance:1:1";
        let mut doc = minimal_document(doc_id);
        Mock::given(method("PUT"))
            .and(wpath(format!("/reports/{doc_id}")))
            .respond_with(
                ResponseTemplate::new(202)
                    .set_body_string(serde_json::to_string(&doc).unwrap())
                    .insert_header("etag", "\"fresh\""),
            )
            .mount(&server)
            .await;
        doc.comment = Req(Some("ran {{file:h1:/tmp/t.sh}}".to_owned()));
        let (mut session, _buf) = session_with_hosts(doc_id, &["h1"], "ok");
        let _tmp = set_bare_report_wd(&mut session);
        let base = session.metadata_mut().base_mut();
        base.document = Some(doc);
        base.document_etag = Some("\"x\"".to_owned());

        let client = teregen_v2_client(&server, store_file);
        let err = commit_document(&mut session, &client, None)
            .await
            .unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m)
                if m == "/comment holds an unexpanded `{{file:` reference; remove it, or on \
                         MCP rewrite the field with report_field_write, which expands the \
                         references it is sent"),
            "{err:?}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// A C0 control in tester-writable text refuses the commit before
    /// anything is sent, keeping the document and the dirty flag.
    /// Mutation caught: removing the gate sends the PUT.
    #[tokio::test]
    async fn document_path_control_character_sends_nothing() {
        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        mount_auth_success(&server).await;
        let doc_id = "SUSE:Maintenance:1:1";
        let nul = char::from_u32(0).unwrap();
        let mut doc = minimal_document(doc_id);
        Mock::given(method("PUT"))
            .and(wpath(format!("/reports/{doc_id}")))
            .respond_with(
                ResponseTemplate::new(202)
                    .set_body_string(serde_json::to_string(&doc).unwrap())
                    .insert_header("etag", "\"fresh\""),
            )
            .mount(&server)
            .await;
        doc.comment = Req(Some(format!("a{nul}b")));
        let (mut session, _buf) = session_with_hosts(doc_id, &["h1"], "ok");
        let _tmp = set_bare_report_wd(&mut session);
        let base = session.metadata_mut().base_mut();
        base.document = Some(doc);
        base.document_etag = Some("\"x\"".to_owned());
        base.document_dirty = true;
        let before = base.document.clone();

        let client = teregen_v2_client(&server, store_file);
        let err = commit_document(&mut session, &client, None)
            .await
            .unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m) if m == "/comment line 1: U+0000 is a control character, which makes the report unreadable on TeReGen, so nothing was sent; remove it with the `edit` editor, or on MCP with report_field_write (report_section_write where that refuses the field, report_new_issue_write for a bug you filed). The edits stay saved"),
            "{err:?}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
        assert_eq!(session.metadata().base().document, before);
        assert!(session.metadata().base().document_dirty);
    }

    /// A C0 control in pipeline-owned text does not stop the upload: no mtui
    /// write can change that text. Mutations caught: gating on every control
    /// refuses the commit; classifying the issue title as tester-owned does.
    #[tokio::test]
    async fn a_control_in_pipeline_text_uploads() {
        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        mount_auth_success(&server).await;
        let doc_id = "SUSE:Maintenance:1:1";
        let nul = char::from_u32(0).unwrap();
        let esc = char::from_u32(0x1b).unwrap();
        let mut raw = serde_json::to_value(minimal_document(doc_id)).unwrap();
        raw["update"]["patches"][0]["title"] = serde_json::json!(format!("fix{esc}[31m parsing"));
        raw["issues"]["bsc#1"] = serde_json::json!({"title": format!("crash on {nul}"), "severity": "major", "status": null, "reproducer": null, "comment": null});
        let doc: ReportDocument = serde_json::from_value(raw).unwrap();
        Mock::given(method("PUT"))
            .and(wpath(format!("/reports/{doc_id}")))
            .respond_with(
                ResponseTemplate::new(202)
                    .set_body_string(serde_json::to_string(&doc).unwrap())
                    .insert_header("etag", "\"fresh\""),
            )
            .expect(1)
            .mount(&server)
            .await;
        let (mut session, buf) = session_with_hosts(doc_id, &["h1"], "ok");
        let _tmp = set_bare_report_wd(&mut session);
        let base = session.metadata_mut().base_mut();
        base.document = Some(doc);
        base.document_etag = Some("\"x\"".to_owned());

        let client = teregen_v2_client(&server, store_file);
        commit_document(&mut session, &client, None).await.unwrap();

        let sent = server.received_requests().await.unwrap();
        let puts: Vec<_> = sent
            .iter()
            .filter(|r| r.method.as_str() == "PUT" && r.url.path() == format!("/reports/{doc_id}"))
            .collect();
        assert_eq!(puts.len(), 1);
        assert!(
            !buf.contents().contains("is a control character"),
            "{}",
            buf.contents()
        );
    }

    /// A filed bug's control is named once, by its `new_issues` pointer: the
    /// mirrored `/issues` copy is the same text. Mutation caught: no dedupe
    /// in the gate names `/issues/bsc#999/comment` first.
    #[tokio::test]
    async fn a_filed_bugs_control_is_named_by_its_new_issues_pointer() {
        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        mount_auth_success(&server).await;
        let doc_id = "SUSE:Maintenance:1:1";
        let nul = char::from_u32(0).unwrap();
        let mut raw = serde_json::to_value(minimal_document(doc_id)).unwrap();
        raw["issues"]["bsc#999"] = serde_json::json!({"title": "regression in foo", "new": true, "status": null, "reproducer": null, "comment": format!("c{nul}")});
        raw["new_issues"] = serde_json::json!([{"id": "bsc#999", "title": "regression in foo", "comment": format!("c{nul}")}]);
        let doc: ReportDocument = serde_json::from_value(raw).unwrap();
        let (mut session, _buf) = session_with_hosts(doc_id, &["h1"], "ok");
        let _tmp = set_bare_report_wd(&mut session);
        let base = session.metadata_mut().base_mut();
        base.document = Some(doc);
        base.document_etag = Some("\"x\"".to_owned());

        let client = teregen_v2_client(&server, store_file);
        let err = commit_document(&mut session, &client, None)
            .await
            .unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m) if m.starts_with("/new_issues/0/comment line 1: U+0000 is a control character") && !m.contains("report_check lists each")),
            "{err:?}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// Pipeline text is not the tester's to change, so a `{{log:` in it
    /// uploads. Mutation caught: checking every string refuses the commit.
    #[tokio::test]
    async fn a_log_reference_in_pipeline_text_uploads() {
        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        mount_auth_success(&server).await;
        let doc_id = "SUSE:Maintenance:1:1";
        let mut raw = serde_json::to_value(minimal_document(doc_id)).unwrap();
        raw["update"]["patches"][0]["title"] = serde_json::json!("fix {{log:h1:3}} parsing");
        raw["issues"]["bsc#1"] = serde_json::json!({
            "title": "smc-tools: {{log:h1:1}} printed literally", "severity": "major",
            "status": null, "reproducer": null, "comment": null
        });
        let doc: ReportDocument = serde_json::from_value(raw).unwrap();
        Mock::given(method("PUT"))
            .and(wpath(format!("/reports/{doc_id}")))
            .respond_with(
                ResponseTemplate::new(202)
                    .set_body_string(serde_json::to_string(&doc).unwrap())
                    .insert_header("etag", "\"fresh\""),
            )
            .expect(1)
            .mount(&server)
            .await;
        let (mut session, _buf) = session_with_hosts(doc_id, &["h1"], "ok");
        let _tmp = set_bare_report_wd(&mut session);
        let base = session.metadata_mut().base_mut();
        base.document = Some(doc);
        base.document_etag = Some("\"x\"".to_owned());

        let client = teregen_v2_client(&server, store_file);
        commit_document(&mut session, &client, None).await.unwrap();

        let sent = server.received_requests().await.unwrap();
        let put = sent
            .iter()
            .find(|r| r.method.as_str() == "PUT" && r.url.path() == format!("/reports/{doc_id}"))
            .expect("the document PUT reached teregen");
        let body: serde_json::Value = serde_json::from_slice(&put.body).unwrap();
        assert_eq!(
            body["update"]["patches"][0]["title"],
            "fix {{log:h1:3}} parsing"
        );
        assert_eq!(
            body["issues"]["bsc#1"]["title"],
            "smc-tools: {{log:h1:1}} printed literally"
        );
    }

    /// The drift names keys from TeReGen's live schema, so it is server text.
    #[tokio::test]
    async fn document_path_schema_drift_error_is_sanitized() {
        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        let doc_id = "SUSE:Maintenance:1:1";
        let (mut session, _buf) = session_with_hosts(doc_id, &["h1"], "ok");
        let _tmp = set_bare_report_wd(&mut session);
        let base = session.metadata_mut().base_mut();
        base.document = Some(minimal_document(doc_id));
        base.schema_drift = Some("/k\u{9b}2Jey\u{202e}\nFORGED: added to live".to_owned());

        let client = teregen_v2_client(&server, store_file);
        let err = commit_document(&mut session, &client, None)
            .await
            .unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m)
                if m == "teregen's report schema differs from this mtui's (/key FORGED: added to live); upgrade mtui before writing"),
            "{err:?}"
        );
    }

    /// Additive drift commits: the PUT carries the kept keys. Mutation
    /// caught: the Unreadable gate refusing every additive commit, or an
    /// inverted gate refusing `Kept`.
    #[tokio::test]
    async fn additive_drift_commits_and_keeps_the_keys() {
        use crate::commands::testkit::teregen::document_put_body;

        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        mount_auth_success(&server).await;
        let doc_id = "SUSE:Maintenance:1:1";
        let mut raw_value = serde_json::to_value(minimal_document(doc_id)).unwrap();
        raw_value["zz_top"] = serde_json::json!(1);
        let raw = raw_value.to_string();
        let doc: ReportDocument = raw.parse().unwrap();
        Mock::given(method("PUT"))
            .and(wpath(format!("/reports/{doc_id}")))
            .respond_with(
                ResponseTemplate::new(202)
                    .set_body_string(serde_json::to_string(&doc).unwrap())
                    .insert_header("etag", "\"fresh\""),
            )
            .mount(&server)
            .await;

        let (mut session, _buf) = session_with_hosts(doc_id, &["h1"], "ok");
        let _tmp = set_bare_report_wd(&mut session);
        let base = session.metadata_mut().base_mut();
        base.document = Some(doc);
        base.document_etag = Some("\"x\"".to_owned());
        base.adopt_unmodelled(&raw);
        base.schema_additions = vec!["/properties/zz_top: added to live as optional".to_owned()];

        let client = teregen_v2_client(&server, store_file);
        commit_document(&mut session, &client, None).await.unwrap();

        let body = document_put_body(&server, doc_id).await;
        assert_eq!(body.pointer("/zz_top"), Some(&serde_json::json!(1)));
    }

    /// An unreadable document with an unchecked schema refuses: additive
    /// drift cannot be ruled out when the live schema could not be read.
    /// Mutation caught: the gate keying off `schema_additions` only.
    #[tokio::test]
    async fn unreadable_document_with_an_unchecked_schema_sends_nothing() {
        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        let doc_id = "SUSE:Maintenance:1:1";
        let (mut session, _buf) = session_with_hosts(doc_id, &["h1"], "ok");
        let _tmp = set_bare_report_wd(&mut session);
        let base = session.metadata_mut().base_mut();
        base.document = Some(minimal_document(doc_id));
        base.document_etag = Some("\"x\"".to_owned());
        base.document_unmodelled = Unmodelled::Unreadable;
        base.schema_unchecked = true;
        Mock::given(method("PUT"))
            .and(wpath(format!("/reports/{doc_id}")))
            .respond_with(ResponseTemplate::new(202))
            .expect(0)
            .mount(&server)
            .await;

        let client = teregen_v2_client(&server, store_file);
        let err = commit_document(&mut session, &client, None)
            .await
            .unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m)
                if m == "teregen's report schema adds properties this mtui does not model, and the loaded document could not be read whole to keep them; upgrade mtui before writing"),
            "{err:?}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// Additive drift with a document that could not be read whole refuses:
    /// the added keys cannot be carried. Mutation caught: the gate removed
    /// (the PUT goes out without the keys).
    #[tokio::test]
    async fn additive_drift_with_an_unreadable_document_sends_nothing() {
        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        let doc_id = "SUSE:Maintenance:1:1";
        let (mut session, _buf) = session_with_hosts(doc_id, &["h1"], "ok");
        let _tmp = set_bare_report_wd(&mut session);
        let base = session.metadata_mut().base_mut();
        base.document = Some(minimal_document(doc_id));
        base.document_etag = Some("\"x\"".to_owned());
        base.document_unmodelled = Unmodelled::Unreadable;
        base.schema_additions = vec!["/properties/zz_top: added to live as optional".to_owned()];
        Mock::given(method("PUT"))
            .and(wpath(format!("/reports/{doc_id}")))
            .respond_with(ResponseTemplate::new(202))
            .expect(0)
            .mount(&server)
            .await;

        let client = teregen_v2_client(&server, store_file);
        let err = commit_document(&mut session, &client, None)
            .await
            .unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m)
                if m == "teregen's report schema adds properties this mtui does not model, and the loaded document could not be read whole to keep them; upgrade mtui before writing"),
            "{err:?}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// The deployed schema serves `statistics`, which mtui carries apart from
    /// the document, so an unreadable document still sends them back.
    /// Mutation caught: the gate still refusing on `statistics_served`.
    #[tokio::test]
    async fn served_statistics_with_an_unreadable_document_are_sent_back() {
        use crate::commands::testkit::teregen::document_put_body;

        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        mount_auth_success(&server).await;
        let doc_id = "SUSE:Maintenance:1:1";
        let (mut session, _buf) = session_with_hosts(doc_id, &["h1"], "ok");
        let _tmp = set_bare_report_wd(&mut session);
        let live: serde_json::Value =
            serde_json::from_str(mtui_types::report_document::SCHEMA_JSON).unwrap();
        let drift = mtui_types::report_document::classify_drift(&live);
        let doc = minimal_document(doc_id);
        let base = session.metadata_mut().base_mut();
        base.document = Some(doc.clone());
        base.document_etag = Some("\"x\"".to_owned());
        base.document_unmodelled = Unmodelled::Unreadable;
        base.schema_additions = drift.additive;
        base.statistics_served = drift.statistics_served;
        let section = r#"{"time":{"wall":{"total":5}}}"#;
        base.statistics = Some(serde_json::from_str(section).unwrap());
        base.statistics_raw =
            Some(serde_json::value::RawValue::from_string(section.to_owned()).unwrap());
        Mock::given(method("PUT"))
            .and(wpath(format!("/reports/{doc_id}")))
            .respond_with(
                ResponseTemplate::new(202)
                    .set_body_string(serde_json::to_string(&doc).unwrap())
                    .insert_header("etag", "\"fresh\""),
            )
            .mount(&server)
            .await;

        let client = teregen_v2_client(&server, store_file);
        commit_document(&mut session, &client, None).await.unwrap();

        let body = document_put_body(&server, doc_id).await;
        assert_eq!(
            body.pointer("/statistics/time/wall/total"),
            Some(&serde_json::json!(5))
        );
    }

    /// A served section carries each host's seconds per step and the waits
    /// mtui measured. Each command runs a different number of seconds, so a
    /// step summed into another shows. Mutations caught: the measured parts
    /// left out, and any step's seconds taken from another step.
    #[tokio::test]
    async fn a_served_commit_sends_host_time_and_waits() {
        use crate::commands::testkit::session_with_targets;
        use crate::commands::testkit::teregen::document_put_body;
        use mtui_hosts::{MockConnection, Target};
        use mtui_types::enums::TargetState;
        use mtui_types::hostlog::CommandLog;
        use mtui_types::report_document::statistics::{Name, Seconds};

        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        mount_auth_success(&server).await;
        let doc_id = "SUSE:Maintenance:1:1";
        let doc = minimal_document(doc_id);
        Mock::given(method("PUT"))
            .and(wpath(format!("/reports/{doc_id}")))
            .respond_with(
                ResponseTemplate::new(202)
                    .set_body_string(serde_json::to_string(&doc).unwrap())
                    .insert_header("etag", "\"fresh\""),
            )
            .mount(&server)
            .await;
        let steps = [
            ("prepare", 1),
            ("update", 2),
            ("run", 4),
            ("downgrade", 8),
            ("reboot", 16),
        ];
        let conn = steps
            .iter()
            .fold(MockConnection::new("h1"), |conn, (cmd, secs)| {
                conn.with_response(*cmd, CommandLog::new(*cmd, "", "", 0, *secs))
            });
        let target = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        let (mut session, _buf) = session_with_targets(doc_id, vec![target]);
        let _tmp = set_bare_report_wd(&mut session);
        let base = session.metadata_mut().base_mut();
        for (cmd, _) in steps {
            base.targets.mark_origin_all(cmd);
            base.targets.run(cmd).await;
        }
        base.document = Some(doc);
        base.document_etag = Some("\"x\"".to_owned());
        base.statistics_served = true;
        base.statistics_waits = [(Name("session_busy".to_owned()), Seconds(2.5))].into();

        let client = teregen_v2_client(&server, store_file);
        commit_document(&mut session, &client, None).await.unwrap();

        let body = document_put_body(&server, doc_id).await;
        assert_eq!(
            body.pointer("/statistics/time"),
            Some(&serde_json::json!({
                "host_time": {"h1": {
                    "install": 1.0, "update": 2.0, "test": 4.0, "cleanup": 8.0, "reboot": 16.0,
                }},
                "waits": {"session_busy": 2.5},
            }))
        );
    }

    /// Without the section on the server, the commit sends none and says
    /// nothing about statistics. Mutation caught: the measured waits sent
    /// regardless of `statistics_served`.
    #[tokio::test]
    async fn an_unserved_commit_sends_and_prints_no_statistics() {
        use crate::commands::testkit::teregen::document_put_body;
        use mtui_types::report_document::statistics::{Name, Seconds};

        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        mount_auth_success(&server).await;
        let doc_id = "SUSE:Maintenance:1:1";
        let doc = minimal_document(doc_id);
        Mock::given(method("PUT"))
            .and(wpath(format!("/reports/{doc_id}")))
            .respond_with(
                ResponseTemplate::new(202)
                    .set_body_string(serde_json::to_string(&doc).unwrap())
                    .insert_header("etag", "\"fresh\""),
            )
            .mount(&server)
            .await;
        let (mut session, buf) = session_with_hosts(doc_id, &["h1"], "ok");
        let _tmp = set_bare_report_wd(&mut session);
        let base = session.metadata_mut().base_mut();
        base.document = Some(doc);
        base.document_etag = Some("\"x\"".to_owned());
        base.statistics_waits = [(Name("session_busy".to_owned()), Seconds(2.5))].into();

        let client = teregen_v2_client(&server, store_file);
        commit_document(&mut session, &client, None).await.unwrap();

        let body = document_put_body(&server, doc_id).await;
        assert_eq!(body.get("statistics"), None);
        let out = buf.contents();
        assert!(!out.contains("statistics"), "{out}");
    }

    /// The tester is told which statistics TeReGen refused, and that a
    /// section it could not read went back unchanged. Mutations caught: either
    /// line not printed.
    #[tokio::test]
    async fn statistics_not_stored_are_printed() {
        let doc_id = "SUSE:Maintenance:1:1";
        let doc = minimal_document(doc_id);
        let mut raw = serde_json::to_string(&doc).unwrap();
        raw.pop();
        raw.push_str(r#","statistics":{"time":{"wall":{"total":1e400}}}}"#);
        for (refuse, raw, expected) in [
            (
                true,
                serde_json::to_string(&doc).unwrap(),
                "statistics not stored: teregen refused /statistics/time/wall/total",
            ),
            (
                false,
                raw,
                "statistics not stored: teregen's copy could not be read",
            ),
        ] {
            let server = MockServer::start().await;
            let (_dir, store_file) = store_path();
            mount_auth_success(&server).await;
            if refuse {
                Mock::given(method("PUT"))
                    .and(wpath(format!("/reports/{doc_id}")))
                    .and(wiremock::matchers::body_string_contains("\"total\""))
                    .respond_with(ResponseTemplate::new(422).set_body_json(
                        serde_json::json!({"pointers": ["/statistics/time/wall/total"]}),
                    ))
                    .with_priority(1)
                    .mount(&server)
                    .await;
            }
            Mock::given(method("PUT"))
                .and(wpath(format!("/reports/{doc_id}")))
                .respond_with(
                    ResponseTemplate::new(202)
                        .set_body_string(serde_json::to_string(&doc).unwrap())
                        .insert_header("etag", "\"fresh\""),
                )
                .mount(&server)
                .await;
            let (mut session, buf) = session_with_hosts(doc_id, &["h1"], "ok");
            let _tmp = set_bare_report_wd(&mut session);
            let base = session.metadata_mut().base_mut();
            base.document = Some(doc.clone());
            base.document_etag = Some("\"x\"".to_owned());
            base.adopt_unmodelled(&raw);
            base.statistics_served = true;
            base.statistics_local = Some(
                serde_json::from_value(serde_json::json!({"time": {"wall": {"total": 5}}}))
                    .unwrap(),
            );

            let client = teregen_v2_client(&server, store_file);
            commit_document(&mut session, &client, None).await.unwrap();

            let out = buf.contents();
            assert!(out.contains(expected), "{out}");
        }
    }

    #[tokio::test]
    async fn document_path_artifact_failure_errors_naming_the_count() {
        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        mount_auth_success(&server).await;
        let doc_id = "SUSE:Maintenance:1:1";
        let doc = minimal_document(doc_id);
        Mock::given(method("PUT"))
            .and(wpath(format!("/reports/{doc_id}")))
            .respond_with(
                ResponseTemplate::new(202).set_body_string(serde_json::to_string(&doc).unwrap()),
            )
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(wpath(format!("/reports/{doc_id}/artifacts/h1.log")))
            .respond_with(ResponseTemplate::new(413))
            .mount(&server)
            .await;

        let (mut session, buf) = session_with_hosts(doc_id, &["h1"], "ok");
        let tmp = set_bare_report_wd(&mut session);
        std::fs::create_dir_all(tmp.path().join("install_logs")).unwrap();
        std::fs::write(tmp.path().join("install_logs/h1.log"), b"log").unwrap();
        session.metadata_mut().base_mut().document = Some(doc);
        session.metadata_mut().base_mut().document_etag = Some("\"x\"".to_owned());

        let client = teregen_v2_client(&server, store_file);
        let err = commit_document(&mut session, &client, None)
            .await
            .unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("1 of 1 artifacts failed")),
            "{err:?}"
        );

        let out = buf.contents();
        assert!(out.contains("document stored in teregen"), "{out}");
        assert!(out.contains("artifact h1.log: FAILED"), "{out}");
        assert!(!out.contains("document viewer:"), "{out}");
    }

    /// A 400's error message is TeReGen's text, on the document and on an
    /// artifact alike.
    #[tokio::test]
    async fn document_path_upload_rejections_are_sanitized() {
        let rejected = || {
            ResponseTemplate::new(400)
                .set_body_json(serde_json::json!({"error": "bad \u{9b}2J\u{202e}id"}))
        };
        let doc_id = "SUSE:Maintenance:1:1";
        let doc = minimal_document(doc_id);
        let unsafe_chars = ['\u{9b}', '\u{202e}'];

        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        mount_auth_success(&server).await;
        Mock::given(method("PUT"))
            .and(wpath(format!("/reports/{doc_id}")))
            .respond_with(rejected())
            .mount(&server)
            .await;
        let (mut session, _buf) = session_with_hosts(doc_id, &["h1"], "ok");
        let _tmp = set_bare_report_wd(&mut session);
        session.metadata_mut().base_mut().document = Some(doc.clone());
        session.metadata_mut().base_mut().document_etag = Some("\"x\"".to_owned());
        let client = teregen_v2_client(&server, store_file);
        let err = commit_document(&mut session, &client, None)
            .await
            .unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m)
                if m.contains("bad id") && !m.contains(unsafe_chars)),
            "{err:?}"
        );

        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        mount_auth_success(&server).await;
        Mock::given(method("PUT"))
            .and(wpath(format!("/reports/{doc_id}")))
            .respond_with(
                ResponseTemplate::new(202).set_body_string(serde_json::to_string(&doc).unwrap()),
            )
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(wpath(format!("/reports/{doc_id}/artifacts/h1.log")))
            .respond_with(rejected())
            .mount(&server)
            .await;
        let (mut session, buf) = session_with_hosts(doc_id, &["h1"], "ok");
        let tmp = set_bare_report_wd(&mut session);
        std::fs::create_dir_all(tmp.path().join("install_logs")).unwrap();
        std::fs::write(tmp.path().join("install_logs/h1.log"), b"log").unwrap();
        session.metadata_mut().base_mut().document = Some(doc);
        session.metadata_mut().base_mut().document_etag = Some("\"x\"".to_owned());
        let client = teregen_v2_client(&server, store_file);
        commit_document(&mut session, &client, None)
            .await
            .unwrap_err();
        let out = buf.contents();
        assert!(
            out.contains("artifact h1.log: FAILED") && out.contains("bad id"),
            "{out:?}"
        );
        assert!(!out.contains(unsafe_chars), "{out:?}");
    }

    /// A 422's pointers are TeReGen's text: each reaches the error as one clean
    /// line. Mutation caught: keeping the pointers verbatim.
    #[tokio::test]
    async fn document_path_422_pointers_are_sanitized() {
        let doc_id = "SUSE:Maintenance:1:1";
        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        mount_auth_success(&server).await;
        Mock::given(method("PUT"))
            .and(wpath(format!("/reports/{doc_id}")))
            .respond_with(ResponseTemplate::new(422).set_body_json(serde_json::json!({
                "error": "invalid document",
                "pointers": ["/a\u{1b}[31m\u{202e}b\nforged", "/c"],
            })))
            .mount(&server)
            .await;
        let (mut session, _buf) = session_with_hosts(doc_id, &["h1"], "ok");
        let _tmp = set_bare_report_wd(&mut session);
        session.metadata_mut().base_mut().document = Some(minimal_document(doc_id));
        session.metadata_mut().base_mut().document_etag = Some("\"x\"".to_owned());
        let client = teregen_v2_client(&server, store_file);
        let err = commit_document(&mut session, &client, None)
            .await
            .unwrap_err();
        let CommandError::Other(m) = &err else {
            panic!("{err:?}");
        };
        assert!(
            m.ends_with(r#"schema validation: "/ab forged", "/c""#),
            "{m:?}"
        );
        assert!(!m.contains(['\u{1b}', '\u{202e}', '\n']), "{m:?}");
    }

    #[tokio::test]
    async fn document_path_no_etag_sends_zero_requests() {
        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        // Deliberately no mocks mounted: any request is a hard failure.
        let doc_id = "SUSE:Maintenance:1:1";
        let (mut session, _buf) = session_with_hosts(doc_id, &["h1"], "ok");
        let _tmp = set_bare_report_wd(&mut session);
        session.metadata_mut().base_mut().document = Some(minimal_document(doc_id));
        // document_etag stays unset.

        let client = teregen_v2_client(&server, store_file);
        let err = commit_document(&mut session, &client, None)
            .await
            .unwrap_err();
        assert!(matches!(err, CommandError::Other(_)));

        let requests = server.received_requests().await.unwrap();
        assert!(
            requests.is_empty(),
            "no etag must send nothing: {requests:?}"
        );
    }

    /// Proves `Commit::call` actually routes a document-loaded report to the
    /// teregen builder — using a broken `$OSC_CONFIG` so the
    /// call fails immediately at credential resolution rather than reaching
    /// the network (the real builder must never be exercised against the
    /// ambient environment in a test).
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    // `set_var`/`remove_var` are `unsafe` in edition 2024; `#[serial]` makes the
    // mutation of the process-global `$OSC_CONFIG` exclusive.
    #[allow(unsafe_code)]
    async fn document_loaded_dispatches_to_teregen_builder() {
        let doc_id = "SUSE:Maintenance:1:1";
        let (mut session, _buf) = session_with_hosts(doc_id, &["h1"], "ok");
        session.metadata_mut().base_mut().document = Some(minimal_document(doc_id));
        session.metadata_mut().base_mut().document_etag = Some("\"x\"".to_owned());

        let args = matches(&Commit, &[]);
        // SAFETY: inside the `#[serial(osc_config_env)]` critical section.
        unsafe { std::env::set_var("OSC_CONFIG", "/nonexistent/oscrc-for-tests") };
        let res = Commit.call(&mut session, &args).await;
        // SAFETY: still inside that critical section.
        unsafe { std::env::remove_var("OSC_CONFIG") };

        let err = res.unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("could not read the OBS credentials")),
            "{err:?}"
        );
    }

    /// A document-loaded session whose teregen v2 API is `server`.
    fn revision_session(server: &MockServer) -> (Session, String) {
        let doc_id = "SUSE:Maintenance:1:1";
        let (mut session, _buf) = session_with_hosts(doc_id, &["h1"], "ok");
        session.config.teregen_api_v2 = server.uri();
        let base = session.metadata_mut().base_mut();
        base.document = Some(minimal_document(doc_id));
        base.document_etag = Some("\"x\"".to_owned());
        let revision = base.document_revision().unwrap().unwrap();
        (session, revision)
    }

    /// Mutation caught: the revision check removed or placed after the upload.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn commit_with_a_stale_revision_uploads_nothing() {
        let _oscrc = crate::test_support::NoOscrc::set();
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(202))
            .expect(0)
            .mount(&server)
            .await;
        let (mut session, current) = revision_session(&server);
        let before = session.metadata().base().document.clone();

        let args = matches(&Commit, &["--if-revision", "r000000000000"]);
        let err = Commit.call(&mut session, &args).await.unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "the report changed since you read it (revision r000000000000, now {current}); \
                 nothing was uploaded. Read it again and retry with its revision"
            )
        );
        assert_eq!(session.metadata().base().document, before);
    }

    /// Mutation caught: a check that refuses every revision.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn commit_with_the_current_revision_uploads() {
        let server = MockServer::start().await;
        mount_auth_success(&server).await;
        let doc_id = "SUSE:Maintenance:1:1";
        Mock::given(method("PUT"))
            .and(wpath(format!("/reports/{doc_id}")))
            .respond_with(
                ResponseTemplate::new(202)
                    .set_body_string(serde_json::to_string(&minimal_document(doc_id)).unwrap())
                    .insert_header("etag", "\"fresh\""),
            )
            .expect(1)
            .mount(&server)
            .await;
        let (mut session, current) = revision_session(&server);
        session.config.obs_api_url = server.uri();
        let _tmp = set_bare_report_wd(&mut session);
        let dir = tempfile::tempdir().unwrap();
        let _oscrc = crate::test_support::NoOscrc::set_to(
            &crate::commands::testkit::teregen::write_oscrc(dir.path(), &server),
        );

        let args = matches(&Commit, &["--if-revision", &current]);
        Commit.call(&mut session, &args).await.unwrap();

        server.verify().await;
    }

    mod reviewer {
        use super::*;
        use crate::commands::support::uncommitted_report_guard;
        use crate::commands::testkit::teregen::document_put_body;

        const ID: &str = "SUSE:Maintenance:1:1";

        fn stored_document() -> String {
            let mut doc = minimal_document(ID);
            doc.people.reviewer.name = Req(Some("alice".to_owned()));
            serde_json::to_string(&doc).unwrap()
        }

        /// A dirty, document-loaded session whose report dir holds one artifact.
        fn dirty_session_with_artifact() -> (Session, tempfile::TempDir) {
            let (mut session, _buf) = session_with_hosts(ID, &["h1"], "ok");
            let tmp = set_bare_report_wd(&mut session);
            std::fs::create_dir_all(tmp.path().join("install_logs")).unwrap();
            std::fs::write(tmp.path().join("install_logs/h1.log"), b"log").unwrap();
            let base = session.metadata_mut().base_mut();
            base.document = Some(minimal_document(ID));
            base.document_etag = Some("\"stale\"".to_owned());
            base.document_dirty = true;
            (session, tmp)
        }

        async fn mount_put(server: &MockServer, document: ResponseTemplate, artifact: u16) {
            Mock::given(method("PUT"))
                .and(wpath(format!("/reports/{ID}")))
                .respond_with(document)
                .mount(server)
                .await;
            Mock::given(method("PUT"))
                .and(wpath(format!("/reports/{ID}/artifacts/h1.log")))
                .respond_with(ResponseTemplate::new(artifact))
                .mount(server)
                .await;
        }

        fn stored() -> ResponseTemplate {
            ResponseTemplate::new(202)
                .set_body_string(stored_document())
                .insert_header("etag", "\"fresh\"")
        }

        /// The upload clears the dirty flag, so the pre-flight that follows
        /// passes on the one-shot path.
        #[tokio::test]
        async fn recording_a_reviewer_stores_the_edits_and_satisfies_the_pre_flight() {
            let server = MockServer::start().await;
            let (_store, store_file) = store_path();
            mount_auth_success(&server).await;
            mount_put(&server, stored(), 201).await;
            let (mut session, _tmp) = dirty_session_with_artifact();
            assert!(uncommitted_report_guard(&session, ID, "reject").is_err());
            let client = teregen_v2_client(&server, store_file);

            record_reviewer_document(&mut session, &client, "alice", ReviewAction::Reject, false)
                .await
                .unwrap();

            let body = document_put_body(&server, ID).await;
            assert_eq!(body.pointer("/people/reviewer/name"), Some(&"alice".into()));
            assert_eq!(session.metadata().base().reviewer, "alice");
            assert!(uncommitted_report_guard(&session, ID, "reject").is_ok());
        }

        #[tokio::test]
        async fn a_failed_upload_names_the_action_and_restores_the_document() {
            for (action, gerund) in [
                (ReviewAction::Approve, "not approving"),
                (ReviewAction::Reject, "not rejecting"),
            ] {
                let server = MockServer::start().await;
                let (_store, store_file) = store_path();
                mount_auth_success(&server).await;
                mount_put(
                    &server,
                    ResponseTemplate::new(412).set_body_json(serde_json::json!({})),
                    201,
                )
                .await;
                let (mut session, _tmp) = dirty_session_with_artifact();
                let before = session.metadata().base().document.clone();
                let client = teregen_v2_client(&server, store_file);

                let err = record_reviewer_document(&mut session, &client, "alice", action, false)
                    .await
                    .unwrap_err();

                assert!(
                    matches!(&err, CommandError::Other(m) if m.contains(gerund)),
                    "{gerund}: {err:?}"
                );
                let base = session.metadata().base();
                assert_eq!(base.reviewer, "");
                assert_eq!(base.document, before);
                assert!(base.document_dirty, "{gerund}: the edits stay uncommitted");
            }
        }

        /// A stale-loaded report is refused before the edit is applied, with the
        /// PUT mount accepting 2xx so an upload could not hide behind a 404.
        /// Mutation caught: dropping the gate sends the PUT and runs the edit.
        #[tokio::test]
        async fn a_stale_loaded_report_is_not_recorded_without_allow_stale() {
            let server = MockServer::start().await;
            let (_store, store_file) = store_path();
            mount_auth_success(&server).await;
            Mock::given(method("PUT"))
                .and(wpath(format!("/reports/{ID}")))
                .respond_with(stored())
                .expect(0)
                .mount(&server)
                .await;
            let (mut session, _tmp) = dirty_session_with_artifact();
            session.metadata_mut().base_mut().stale_hash_warning =
                Some("template hash mismatch (stale checkout)".to_owned());
            let before = session.metadata().base().document.clone();
            let client = teregen_v2_client(&server, store_file);
            let mut edited = false;

            let res = record_onto_document(&mut session, &client, &["people"], false, |_| {
                edited = true;
            })
            .await;

            let Err(RecordError::Refused(CommandError::Other(m))) = res else {
                panic!("expected a refusal");
            };
            assert!(m.contains("--allow-stale"), "{m}");
            assert!(!edited, "the edit must not run on a refused record");
            let base = session.metadata().base();
            assert_eq!(base.document, before);
            assert!(base.document_dirty);
            server.verify().await;
        }

        #[tokio::test]
        async fn allow_stale_records_a_stale_loaded_report() {
            let server = MockServer::start().await;
            let (_store, store_file) = store_path();
            mount_auth_success(&server).await;
            mount_put(&server, stored(), 201).await;
            let (mut session, _tmp) = dirty_session_with_artifact();
            session.metadata_mut().base_mut().stale_hash_warning =
                Some("template hash mismatch (stale checkout)".to_owned());
            let client = teregen_v2_client(&server, store_file);

            record_reviewer_document(&mut session, &client, "alice", ReviewAction::Reject, true)
                .await
                .unwrap();

            assert_eq!(session.metadata().base().reviewer, "alice");
            document_put_body(&server, ID).await;
        }

        #[tokio::test]
        async fn a_failed_artifact_tells_the_reviewer_which_command_to_re_run() {
            for (action, retry) in [
                (ReviewAction::Approve, "re-run approve"),
                (ReviewAction::Reject, "re-run reject"),
            ] {
                let server = MockServer::start().await;
                let (_store, store_file) = store_path();
                mount_auth_success(&server).await;
                mount_put(&server, stored(), 500).await;
                let (mut session, _tmp) = dirty_session_with_artifact();
                let client = teregen_v2_client(&server, store_file);

                let err = record_reviewer_document(&mut session, &client, "alice", action, false)
                    .await
                    .unwrap_err();

                assert!(
                    matches!(&err, CommandError::Other(m)
                        if m.contains("1 artifact") && m.contains(retry)),
                    "{retry}: {err:?}"
                );
                assert_eq!(session.metadata().base().reviewer, "");
            }
        }
    }

    /// `commit` and a reviewer record against the saved copy.
    mod saved_edits {
        use crate::commands::saved_edits_testkit::*;

        /// A reviewer record over a pending saved copy is refused as that, before
        /// TeReGen is asked, not reported as a failed upload.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_reviewer_record_over_a_pending_copy_is_refused_before_teregen() {
            let _oscrc = crate::commands::testkit::NoOscrc::set();
            let tmp = tempfile::tempdir().unwrap();
            let server = serving().await;
            edit_in_a_session_that_ends(tmp.path(), &server, None).await;
            let (mut session, _buf) = session_in(tmp.path(), &server);
            load(&mut session, &[]).await.unwrap();
            let (_store, store_file) = store_path();
            let client = teregen_v2_client(&server, store_file);
            let before = document(&session);

            let err = crate::commands::commit::record_reviewer_document(
                &mut session,
                &client,
                "rev",
                crate::commands::commit::ReviewAction::Approve,
                false,
            )
            .await
            .unwrap_err();

            let msg = err.to_string();
            assert!(
                msg.contains("--restore-uncommitted") && !msg.contains("teregen"),
                "{msg}"
            );
            assert_eq!(document(&session), before);
            assert!(
                server
                    .received_requests()
                    .await
                    .unwrap()
                    .iter()
                    .all(|r| r.method.as_str() == "GET")
            );
        }

        /// A PUT of `RRID`'s document that fails with a 500.
        async fn failing_upload(server: &MockServer) -> TeregenV2 {
            let (store, store_file) = store_path();
            std::mem::forget(store);
            mount_auth_success(server).await;
            Mock::given(method("PUT"))
                .and(path(format!("/reports/{RRID}")))
                .respond_with(ResponseTemplate::new(500))
                .mount(server)
                .await;
            teregen_v2_client(server, store_file)
        }

        async fn record_reviewer(session: &mut Session, client: &TeregenV2) -> bool {
            let out = crate::commands::commit::record_onto_document(
                session,
                client,
                &["people.reviewer"],
                false,
                |doc| doc.people.reviewer.name = Req(Some("rev".to_owned())),
            )
            .await;
            matches!(out, Err(crate::commands::commit::RecordError::Upload(_)))
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_failed_reviewer_upload_leaves_the_saved_copy_as_rolled_back() {
            let _oscrc = crate::commands::testkit::NoOscrc::set();
            let tmp = tempfile::tempdir().unwrap();
            let server = serving().await;
            let (mut session, _buf) = session_in(tmp.path(), &server);
            load(&mut session, &[]).await.unwrap();
            session
                .with_report_mut(RRID, |r| {
                    let base = r.base_mut();
                    let edited = base
                        .document
                        .as_ref()
                        .unwrap()
                        .with_section(Section::Verdict, serde_json::json!("PASSED"))
                        .unwrap();
                    base.document = Some(edited);
                    base.mark_document_authored(&["/verdict"]).expect("saved");
                })
                .unwrap();
            let client = failing_upload(&server).await;

            assert!(record_reviewer(&mut session, &client).await);

            let saved: serde_json::Value =
                serde_json::from_slice(&std::fs::read(saved_file(tmp.path())).unwrap()).unwrap();
            let memory = serde_json::to_value(document(&session)).unwrap();
            assert_eq!(saved["document"], memory);
            assert_eq!(
                memory["people"]["reviewer"]["name"],
                serde_json::Value::Null
            );
            assert_eq!(memory["verdict"], "PASSED");
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_failed_reviewer_upload_on_a_clean_report_leaves_no_copy() {
            let _oscrc = crate::commands::testkit::NoOscrc::set();
            let tmp = tempfile::tempdir().unwrap();
            let server = serving().await;
            let (mut session, _buf) = session_in(tmp.path(), &server);
            load(&mut session, &[]).await.unwrap();
            let client = failing_upload(&server).await;

            assert!(record_reviewer(&mut session, &client).await);

            assert!(!saved_file(tmp.path()).exists());
            assert_eq!(session.document_dirty(RRID), Some(false));
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_failed_delete_after_a_commit_is_reported_and_the_commit_stands() {
            let _oscrc = crate::commands::testkit::NoOscrc::set();
            let tmp = tempfile::tempdir().unwrap();
            let server = serving().await;
            let (mut session, buf) = session_in(tmp.path(), &server);
            load(&mut session, &[]).await.unwrap();
            session
                .with_report_mut(RRID, |r| r.base_mut().mark_document_authored(&["/comment"]))
                .unwrap()
                .expect("saved");
            let path_ = saved_file(tmp.path());
            std::fs::remove_file(&path_).unwrap();
            std::fs::create_dir(&path_).unwrap();
            std::fs::write(path_.join("keep"), b"x").unwrap();
            let (_store, store_file) = store_path();
            mount_auth_success(&server).await;
            let fixture: ReportDocument = document_json(RRID, "maintenance").parse().unwrap();
            Mock::given(method("PUT"))
                .and(path(format!("/reports/{RRID}")))
                .respond_with(
                    ResponseTemplate::new(202)
                        .set_body_string(serde_json::to_string(&fixture).unwrap())
                        .insert_header("etag", "\"fresh\""),
                )
                .mount(&server)
                .await;

            let client = teregen_v2_client(&server, store_file);
            crate::commands::commit::upload_and_report(&mut session, &client)
                .await
                .unwrap();

            let want = format!(
                "warning: committed, but could not delete the saved edits in {}",
                path_.display()
            );
            assert!(buf.contents().contains(&want), "{}", buf.contents());
        }

        /// A C0 control in tester text refuses the commit before anything is
        /// sent, keeping the saved edits. Mutations caught: gating after
        /// `upload_current`, or clearing the saved copy on refusal.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_control_character_refuses_the_commit_and_keeps_the_saved_edits() {
            let _oscrc = crate::commands::testkit::NoOscrc::set();
            let nul = char::from_u32(0).unwrap();
            let tmp = tempfile::tempdir().unwrap();
            let server = serving().await;
            let (mut session, _buf) = session_in(tmp.path(), &server);
            load(&mut session, &[]).await.unwrap();
            session
                .with_report_mut(RRID, |r| {
                    let base = r.base_mut();
                    let mut v = serde_json::to_value(base.document.as_ref().unwrap()).unwrap();
                    v["comment"] = serde_json::json!(format!("a{nul}b"));
                    base.document = Some(serde_json::from_value(v).unwrap());
                    base.mark_document_authored(&["/comment"]).expect("saved");
                })
                .unwrap();
            let (_store, store_file) = store_path();
            mount_auth_success(&server).await;
            let client = teregen_v2_client(&server, store_file);

            let err = match crate::commands::commit::upload_and_report(&mut session, &client).await
            {
                Ok(_) => panic!("a control must refuse the commit"),
                Err(err) => err,
            };
            assert!(err.to_string().contains("control character"), "{err:?}");

            let path_ = saved_file(tmp.path());
            assert!(path_.exists());
            let saved: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path_).unwrap()).unwrap();
            assert_eq!(
                saved["document"],
                serde_json::to_value(document(&session)).unwrap()
            );
            assert_eq!(session.document_dirty(RRID), Some(true));
            assert!(
                server
                    .received_requests()
                    .await
                    .unwrap()
                    .iter()
                    .all(|r| r.method.as_str() != "PUT")
            );
        }
    }

    /// The SVN mirror state read once after each document upload.
    mod mirror_state {
        use serde_json::json;
        use wiremock::matchers::{method, path as wpath};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        use super::super::*;
        use crate::commands::testkit::session_with_hosts;
        use crate::commands::testkit::teregen::{
            minimal_document, mount_auth_success, set_bare_report_wd, store_path, teregen_v2_client,
        };

        pub(super) const ID: &str = "SUSE:Maintenance:1:1";

        /// A session holding [`ID`]'s document, a server that stores it under
        /// `"fresh"`, and its client.
        pub(super) async fn uploading(
            server: &MockServer,
        ) -> (
            Session,
            crate::commands::testkit::Buffer,
            TeregenV2,
            tempfile::TempDir,
            tempfile::TempDir,
        ) {
            let (store, store_file) = store_path();
            mount_auth_success(server).await;
            let doc = minimal_document(ID);
            Mock::given(method("PUT"))
                .and(wpath(format!("/reports/{ID}")))
                .respond_with(
                    ResponseTemplate::new(202)
                        .set_body_string(serde_json::to_string(&doc).unwrap())
                        .insert_header("etag", "\"fresh\""),
                )
                .mount(server)
                .await;
            let (mut session, buf) = session_with_hosts(ID, &["h1"], "ok");
            let wd = set_bare_report_wd(&mut session);
            session.metadata_mut().base_mut().document = Some(doc);
            session.metadata_mut().base_mut().document_etag = Some("\"stale\"".to_owned());
            let client = teregen_v2_client(server, store_file);
            (session, buf, client, wd, store)
        }

        pub(super) async fn serve_mirror(server: &MockServer, response: ResponseTemplate) {
            Mock::given(method("GET"))
                .and(wpath(format!("/reports/{ID}/mirror")))
                .respond_with(response)
                .mount(server)
                .await;
        }

        pub(super) fn state(state: &str, etag: &str) -> serde_json::Value {
            json!({
                "id": ID, "state": state, "document_etag": etag, "job": null,
                "last_failure": null, "last_success": null, "queue": {"degraded": false},
            })
        }

        pub(super) fn failed() -> serde_json::Value {
            json!({
                "id": ID, "state": "failed", "document_etag": "fresh",
                "job": {"id": 41, "state": "failed", "retries": 3, "attempts": 0,
                        "result": "svn: E170013\nsecond line"},
                "last_failure": {"job": 41, "error": "svn: E170013: Unable to connect\u{1b}[2J",
                                 "finished": "2026-12-15T10:00:00Z"},
                "last_success": null, "queue": {"degraded": false},
            })
        }

        async fn mirror_requests(server: &MockServer) -> usize {
            server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|r| r.url.path().ends_with("/mirror"))
                .count()
        }

        /// Mutations caught: dropping the read (no warning), keeping the fixed
        /// "pending" line, or printing the server's error unbounded (the escape
        /// and the newline would reach the terminal).
        #[tokio::test]
        async fn a_failed_mirror_warns_with_the_job_and_its_error() {
            let server = MockServer::start().await;
            let (mut session, buf, client, _wd, _store) = uploading(&server).await;
            serve_mirror(&server, ResponseTemplate::new(200).set_body_json(failed())).await;

            commit_document(&mut session, &client, None).await.unwrap();

            let out = buf.contents();
            let warning = out
                .lines()
                .find(|l| l.starts_with("warning: SVN mirror commit failed"))
                .unwrap_or_else(|| panic!("{out}"));
            assert!(warning.contains("job 41"), "{warning}");
            assert!(
                warning.contains("svn: E170013: Unable to connect"),
                "{warning}"
            );
            assert!(!warning.contains('\u{1b}'), "{warning:?}");
            assert!(!out.contains("SVN mirror pending"), "{out}");
            assert!(!out.contains("~10 min"), "{out}");
            assert_eq!(mirror_requests(&server).await, 1);
        }

        /// Mutation caught: ignoring `queue.degraded`.
        #[tokio::test]
        async fn a_degraded_queue_warns() {
            let server = MockServer::start().await;
            let (mut session, buf, client, _wd, _store) = uploading(&server).await;
            let mut body = state("pending", "fresh");
            body["queue"]["degraded"] = json!(true);
            serve_mirror(&server, ResponseTemplate::new(200).set_body_json(body)).await;

            commit_document(&mut session, &client, None).await.unwrap();

            let out = buf.contents();
            assert!(
                out.lines()
                    .any(|l| l.starts_with("warning:") && l.contains("queue is degraded")),
                "{out}"
            );
            assert!(out.contains("SVN mirror: commit pending"), "{out}");
        }

        /// Mutations caught: failing the commit on a missing endpoint, or
        /// still printing the fixed "pending" claim.
        #[tokio::test]
        async fn a_404_prints_the_neutral_line_and_the_commit_succeeds() {
            let server = MockServer::start().await;
            let (mut session, buf, client, _wd, _store) = uploading(&server).await;
            serve_mirror(&server, ResponseTemplate::new(404)).await;

            commit_document(&mut session, &client, None).await.unwrap();

            let out = buf.contents();
            assert!(
                out.lines()
                    .any(|l| l.starts_with("SVN mirror: mirror state unavailable")),
                "{out}"
            );
            assert!(
                out.contains("document stored in teregen (etag \"fresh\")"),
                "{out}"
            );
            assert!(!out.contains("SVN mirror pending"), "{out}");
        }

        /// `approve --reviewer` and `reject --reviewer` store the document
        /// through the same upload, so each reads the state once and warns.
        /// Mutation caught: reading only on `commit`.
        #[tokio::test]
        async fn approve_and_reject_read_the_state_once_and_warn_on_failed() {
            for action in [ReviewAction::Approve, ReviewAction::Reject] {
                let server = MockServer::start().await;
                let (mut session, buf, client, _wd, _store) = uploading(&server).await;
                serve_mirror(&server, ResponseTemplate::new(200).set_body_json(failed())).await;

                record_reviewer_document(&mut session, &client, "alice", action, false)
                    .await
                    .unwrap();

                let out = buf.contents();
                assert!(
                    out.lines()
                        .any(|l| l.starts_with("warning: SVN mirror commit failed")),
                    "{}: {out}",
                    action.verb()
                );
                assert_eq!(mirror_requests(&server).await, 1, "{}", action.verb());
            }
        }

        fn fast(timeout_ms: u64) -> Option<PublishWait> {
            Some(PublishWait {
                timeout: Duration::from_millis(timeout_ms),
                interval: Duration::from_millis(20),
            })
        }

        async fn serve_mirror_times(server: &MockServer, response: ResponseTemplate, n: u64) {
            Mock::given(method("GET"))
                .and(wpath(format!("/reports/{ID}/mirror")))
                .respond_with(response)
                .up_to_n_times(n)
                .mount(server)
                .await;
        }

        fn ok(body: serde_json::Value) -> ResponseTemplate {
            ResponseTemplate::new(200).set_body_json(body)
        }

        #[test]
        fn the_wait_flags_parse() {
            let args = crate::commands::testkit::matches(
                &Commit,
                &["--wait-published", "--publish-timeout", "5"],
            );
            assert!(args.get_flag("wait_published"));
            assert_eq!(args.get_one::<u64>("publish_timeout"), Some(&5));
            let args = crate::commands::testkit::matches(&Commit, &[]);
            assert_eq!(args.get_one::<u64>("publish_timeout"), Some(&900));
        }

        /// A timeout past the bound is a parse error naming the bound, so
        /// `call` (and the upload) never runs. Mutation caught: the bound
        /// dropped from the parser.
        #[test]
        fn publish_timeout_past_the_bound_is_refused() {
            let cmd = Commit.configure(clap::Command::new("commit").no_binary_name(true));
            for refused in ["0", "3601", "18446744073709551615"] {
                let err = cmd
                    .clone()
                    .try_get_matches_from(["--publish-timeout", refused])
                    .expect_err(refused);
                assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
                assert!(err.to_string().contains("1..=3600"), "{err}");
            }
            assert!(
                cmd.try_get_matches_from(["--publish-timeout", "3600"])
                    .is_ok()
            );
        }

        /// One line per way the single read can fail. Mutations caught:
        /// folding `NotFound` into the generic arm, or dropping the reason.
        #[tokio::test]
        async fn each_unreadable_mirror_state_says_why() {
            for (response, want) in [
                (
                    ResponseTemplate::new(404),
                    "SVN mirror: mirror state unavailable (no mirror endpoint on this TeReGen)",
                ),
                (
                    ResponseTemplate::new(503).set_body_json(json!({"error": "busy"})),
                    "SVN mirror: state not available yet (TeReGen is busy with this report)",
                ),
                (
                    ResponseTemplate::new(500),
                    "SVN mirror: mirror state unavailable (read failed: teregen v2 request failed",
                ),
            ] {
                let server = MockServer::start().await;
                let (mut session, buf, client, _wd, _store) = uploading(&server).await;
                serve_mirror(&server, response).await;

                commit_document(&mut session, &client, None).await.unwrap();

                let out = buf.contents();
                assert!(out.lines().any(|l| l.starts_with(want)), "{want}\n{out}");
            }
        }

        /// The single read checks the ETag too. Mutation caught: a `published`
        /// state taken as this upload's whatever document it names.
        #[tokio::test]
        async fn a_published_state_for_another_document_is_not_ours() {
            let server = MockServer::start().await;
            let (mut session, buf, client, _wd, _store) = uploading(&server).await;
            serve_mirror(&server, ok(state("published", "someone-else"))).await;

            commit_document(&mut session, &client, None).await.unwrap();

            let out = buf.contents();
            assert!(
                out.lines().any(|l| l
                    == "SVN mirror: published, but for another document than this upload \
                        (etag someone-else)"),
                "{out}"
            );
            assert!(!out.lines().any(|l| l == "SVN mirror: published"), "{out}");
        }

        /// Without a `last_failure` the warning names the current job and its
        /// result. Mutation caught: dropping that fallback.
        #[tokio::test]
        async fn a_failed_mirror_without_last_failure_names_the_job() {
            let server = MockServer::start().await;
            let (mut session, buf, client, _wd, _store) = uploading(&server).await;
            let mut body = failed();
            body["last_failure"] = serde_json::Value::Null;
            serve_mirror(&server, ok(body)).await;

            commit_document(&mut session, &client, None).await.unwrap();

            let out = buf.contents();
            assert!(
                out.lines().any(|l| l.starts_with(
                    "warning: SVN mirror commit failed (job 41: svn: E170013 second line)"
                )),
                "{out}"
            );
        }

        /// Mutation caught: returning before the mirror publishes, or never
        /// polling again after the first read.
        #[tokio::test]
        async fn wait_returns_once_pending_turns_published_for_this_upload() {
            let server = MockServer::start().await;
            let (mut session, buf, client, _wd, _store) = uploading(&server).await;
            serve_mirror_times(&server, ok(state("pending", "fresh")), 2).await;
            serve_mirror(&server, ok(state("published", "fresh"))).await;

            commit_document(&mut session, &client, fast(5_000))
                .await
                .unwrap();

            assert_eq!(mirror_requests(&server).await, 3);
            let out = buf.contents();
            assert!(
                out.lines().last() == Some("SVN mirror: published (etag \"fresh\")"),
                "{out}"
            );
        }

        /// Mutation caught: treating `failed` as still pending (the wait would
        /// run into its timeout and name it instead of the failed job).
        #[tokio::test]
        async fn wait_fails_on_a_failed_mirror() {
            let server = MockServer::start().await;
            let (mut session, _buf, client, _wd, _store) = uploading(&server).await;
            serve_mirror_times(&server, ok(state("pending", "fresh")), 1).await;
            serve_mirror(&server, ok(failed())).await;

            let err = commit_document(&mut session, &client, fast(5_000))
                .await
                .unwrap_err();

            let msg = err.to_string();
            assert!(msg.contains("SVN mirror commit failed (job 41"), "{msg}");
            assert!(!msg.contains("timed out"), "{msg}");
            assert!(msg.contains("document is stored"), "{msg}");
        }

        /// The timeout end to end; `mirror::tests` pins it on paused time.
        #[tokio::test]
        async fn wait_fails_on_a_timeout() {
            let server = MockServer::start().await;
            let (mut session, _buf, client, _wd, _store) = uploading(&server).await;
            serve_mirror(&server, ok(state("pending", "fresh"))).await;

            let err = commit_document(&mut session, &client, fast(100))
                .await
                .unwrap_err();

            assert!(
                err.to_string().contains("timed out") && err.to_string().contains("pending"),
                "{err}"
            );
        }

        /// Mutation caught: stopping on a 503 instead of reading again.
        #[tokio::test]
        async fn wait_retries_a_503() {
            let server = MockServer::start().await;
            let (mut session, _buf, client, _wd, _store) = uploading(&server).await;
            serve_mirror_times(
                &server,
                ResponseTemplate::new(503).set_body_json(json!({"error": "generating"})),
                2,
            )
            .await;
            serve_mirror(&server, ok(state("published", "fresh"))).await;

            commit_document(&mut session, &client, fast(5_000))
                .await
                .unwrap();

            assert_eq!(mirror_requests(&server).await, 3);
        }

        /// Mutation caught: taking `published` without comparing the ETag,
        /// which would claim another writer's copy as this upload's.
        #[tokio::test]
        async fn wait_reports_an_etag_mismatch_instead_of_published() {
            let server = MockServer::start().await;
            let (mut session, buf, client, _wd, _store) = uploading(&server).await;
            serve_mirror_times(&server, ok(state("pending", "fresh")), 1).await;
            serve_mirror(&server, ok(state("published", "someone-else"))).await;

            let err = commit_document(&mut session, &client, fast(5_000))
                .await
                .unwrap_err();

            assert!(
                err.to_string()
                    .contains("TeReGen's document changed after this upload"),
                "{err}"
            );
            assert!(err.to_string().contains("someone-else"), "{err}");
            assert!(
                !buf.contents()
                    .lines()
                    .any(|l| l.starts_with("SVN mirror: published")),
                "{}",
                buf.contents()
            );
        }

        /// Without the endpoint the upload stands and the wait fails after it.
        #[tokio::test]
        async fn wait_fails_after_the_upload_without_the_endpoint() {
            let server = MockServer::start().await;
            let (mut session, buf, client, _wd, _store) = uploading(&server).await;
            serve_mirror(&server, ResponseTemplate::new(404)).await;

            let err = commit_document(&mut session, &client, fast(5_000))
                .await
                .unwrap_err();

            assert!(
                err.to_string().contains("mirror state unavailable"),
                "{err}"
            );
            assert!(buf.contents().contains("document stored in teregen"));
            assert_eq!(
                session.metadata().base().document_etag.as_deref(),
                Some("\"fresh\"")
            );
        }

        /// A cancel landing between two reads ends the wait promptly as
        /// `Cancelled`, naming the stored upload. Mutation caught: a sleep
        /// that ignores the token (the wait would run its full minute).
        #[tokio::test]
        async fn a_cancel_between_polls_is_cancelled() {
            let server = MockServer::start().await;
            let (mut session, _buf, client, _wd, _store) = uploading(&server).await;
            serve_mirror(&server, ok(state("pending", "fresh"))).await;
            let token = session.cancel_token();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(200)).await;
                token.cancel();
            });
            let wait = Some(PublishWait {
                timeout: Duration::from_secs(900),
                interval: Duration::from_secs(60),
            });
            let start = std::time::Instant::now();

            let err = commit_document(&mut session, &client, wait)
                .await
                .unwrap_err();

            assert!(
                start.elapsed() < Duration::from_secs(30),
                "{:?}",
                start.elapsed()
            );
            let CommandError::Cancelled(msg) = &err else {
                panic!("{err:?}");
            };
            assert!(msg.contains("document is stored"), "{msg}");
            assert!(msg.contains("pending"), "{msg}");
        }
    }
}
