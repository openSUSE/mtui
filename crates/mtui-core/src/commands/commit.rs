//! The `commit` command: uploads the report document and its artifacts to
//! teregen's v2 API.

use async_trait::async_trait;
use clap::{Arg, ArgAction, ArgMatches};
use mtui_datasources::teregen::{ArtifactStored, TeregenV2};
use mtui_testreport::{collect_artifacts, upload_current};
use mtui_types::report_document::{ReportDocument, Req, Unmodelled, control};

use super::apicall::teregen_v2_writer;
use super::support::{complete_with_templates, one_line, require_document, stale_hash_gate};
use crate::command::{Command, Scope};
use crate::error::{CommandError, CommandResult};
use crate::session::Session;

/// Stores the report document and its local artifacts in teregen: uploads the
/// document (conditional on its stored `ETag`) and every artifact
/// [`collect_artifacts`] finds through teregen's write API. Requires a loaded
/// report document.
///
/// Refuses on a template that loaded with a stale Gitea hash
/// (`load_template --force-continue`) unless `--allow-stale` is given —
/// `stale_hash_gate`.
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
    }

    fn complete(&self, session: &Session, text: &str, line: &str) -> Vec<String> {
        complete_with_templates(session, &[&["--allow-stale"]], Vec::new(), line, text)
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        stale_hash_gate(session, args.get_flag("allow_stale"))?;

        require_document(session)?;
        let client = teregen_v2_writer(session)?;
        commit_document(session, &client).await
    }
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
async fn commit_document(session: &mut Session, client: &TeregenV2) -> CommandResult {
    let summary = upload_and_report(session, client).await?;
    session
        .display
        .println("note: the legacy log view may lag behind the uploaded document");

    if summary.failed > 0 {
        return Err(CommandError::Other(format!(
            "{} of {} artifacts failed; re-run commit to retry",
            summary.failed, summary.total
        )));
    }
    let viewer_url = format!(
        "{}/{}/report",
        session.config.fancy_reports_url.trim_end_matches('/'),
        session.metadata().id()
    );
    session
        .display
        .println(&format!("document viewer: {viewer_url}"));
    Ok(())
}

/// How many artifacts an [`upload_and_report`] sent and how many of those failed.
pub(crate) struct UploadSummary {
    pub total: usize,
    pub failed: usize,
}

/// Uploads the loaded document and every local artifact, printing the
/// "document stored", per-artifact and "skipped" lines. A document failure is
/// an `Err`, and so are a report schema that drifted from this build's, an
/// unreadable document with a schema addition or an unchecked schema, and a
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
            n => format!(" (and {} more fields)", n - 1),
        };
        return Err(CommandError::Other(format!(
            "{} is a control character, which makes the report unreadable on TeReGen, so \
             nothing was sent{more}; remove it with the `edit` editor, or on MCP with \
             report_field_write (report_section_write where that refuses the field, \
             report_new_issue_write for a bug you filed). The edits stay in the loaded report",
            one_line(&first.to_string(), Some(200))
        )));
    }
    let report_wd = session
        .metadata()
        .base()
        .report_wd()
        .map_err(|e| CommandError::Other(format!("no report working directory: {e}")))?;
    let install_logs = session.config.install_logs.clone();

    let collected = collect_artifacts(&report_wd, &install_logs)
        .map_err(|e| CommandError::Other(format!("collecting artifacts failed: {e}")))?;

    let base = session.metadata_mut().base_mut();
    let report = upload_current(base, client, collected.files)
        .await
        .map_err(|e| CommandError::Other(format!("uploading to teregen failed: {e}")))?;

    session.display.println(&format!(
        "document stored in teregen (etag {}); SVN mirror pending — teregen commits it itself \
         within ~10 min",
        report.etag.as_deref().unwrap_or("<none>")
    ));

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
    Ok(UploadSummary { total, failed })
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
    let base = session.metadata_mut().base_mut();
    let saved = base.document.clone();
    let was_dirty = base.document_dirty;
    let Some(document) = base.document.as_mut() else {
        return Err(RecordError::Upload(CommandError::Other(
            "no report document is loaded".to_owned(),
        )));
    };
    edit(document);
    base.mark_document_authored(touched);

    match upload_and_report(session, client).await {
        Ok(summary) if summary.failed == 0 => Ok(()),
        Ok(summary) => Err(RecordError::ArtifactsFailed(summary.failed)),
        Err(e) => {
            let base = session.metadata_mut().base_mut();
            base.document = saved;
            base.document_dirty = was_dirty;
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
        commit_document(&mut session, &client).await.unwrap();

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
        let err = commit_document(&mut session, &client).await.unwrap_err();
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
        let err = commit_document(&mut session, &client).await.unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m)
                if m.contains("upgrade mtui") && m.contains("/properties/kind")),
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
        let err = commit_document(&mut session, &client).await.unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m) if m == "/comment line 1: U+0000 is a control character, which makes the report unreadable on TeReGen, so nothing was sent; remove it with the `edit` editor, or on MCP with report_field_write (report_section_write where that refuses the field, report_new_issue_write for a bug you filed). The edits stay in the loaded report"),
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
        let (mut session, _buf) = session_with_hosts(doc_id, &["h1"], "ok");
        let _tmp = set_bare_report_wd(&mut session);
        let base = session.metadata_mut().base_mut();
        base.document = Some(doc);
        base.document_etag = Some("\"x\"".to_owned());

        let client = teregen_v2_client(&server, store_file);
        commit_document(&mut session, &client).await.unwrap();

        let sent = server.received_requests().await.unwrap();
        let puts = sent
            .iter()
            .filter(|r| r.method.as_str() == "PUT" && r.url.path() == format!("/reports/{doc_id}"))
            .count();
        assert_eq!(puts, 1);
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
        let err = commit_document(&mut session, &client).await.unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m) if m.starts_with("/new_issues/0/comment line 1: U+0000 is a control character") && !m.contains("more field")),
            "{err:?}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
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
        let err = commit_document(&mut session, &client).await.unwrap_err();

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
        commit_document(&mut session, &client).await.unwrap();

        let body = document_put_body(&server, doc_id).await;
        assert_eq!(body.pointer("/zz_top"), Some(&serde_json::json!(1)));
    }

    /// The additions TeReGen's schema of 2026-12-14 makes (`statistics`) do not
    /// stop a `commit`, and the PUT carries `statistics`. Mutation caught: a
    /// gate that refuses on schema additions alone.
    #[tokio::test]
    async fn the_live_schema_additions_of_2026_12_14_do_not_stop_a_commit() {
        use crate::commands::testkit::teregen::document_put_body;

        let live: serde_json::Value =
            serde_json::from_str(mtui_types::fixtures::LIVE_SCHEMA_2026_12_14).unwrap();
        let drift = mtui_types::report_document::classify_drift(&live);
        assert_eq!(drift.additive.len(), 7, "{:?}", drift.additive);

        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        mount_auth_success(&server).await;
        let doc_id = "SUSE:Maintenance:1:1";
        let mut raw_value = serde_json::to_value(minimal_document(doc_id)).unwrap();
        raw_value["statistics"] = serde_json::json!({"tokens": {"in": 3}});
        let raw = raw_value.to_string();
        let doc: ReportDocument = raw.parse().unwrap();
        Mock::given(method("PUT"))
            .and(wpath(format!("/reports/{doc_id}")))
            .respond_with(
                ResponseTemplate::new(202)
                    .set_body_string(raw.clone())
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
        base.schema_additions = drift.additive;

        let client = teregen_v2_client(&server, store_file);
        commit_document(&mut session, &client).await.unwrap();

        let body = document_put_body(&server, doc_id).await;
        assert_eq!(
            body.pointer("/statistics"),
            Some(&serde_json::json!({"tokens": {"in": 3}}))
        );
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
        let err = commit_document(&mut session, &client).await.unwrap_err();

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
        let err = commit_document(&mut session, &client).await.unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m)
                if m == "teregen's report schema adds properties this mtui does not model, and the loaded document could not be read whole to keep them; upgrade mtui before writing"),
            "{err:?}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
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
        let err = commit_document(&mut session, &client).await.unwrap_err();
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
        let err = commit_document(&mut session, &client).await.unwrap_err();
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
        commit_document(&mut session, &client).await.unwrap_err();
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
        let err = commit_document(&mut session, &client).await.unwrap_err();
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
        let err = commit_document(&mut session, &client).await.unwrap_err();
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
            matches!(&err, CommandError::Other(m) if m.contains("could not read oscrc credentials")),
            "{err:?}"
        );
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

        /// A control in tester text refuses a reviewer record as it does a commit,
        /// and the record is rolled back. Mutation caught: gating `commit` only
        /// sends the document.
        #[tokio::test]
        async fn a_control_character_refuses_a_reviewer_record_and_sends_nothing() {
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
            let nul = char::from_u32(0).unwrap();
            session
                .metadata_mut()
                .base_mut()
                .document
                .as_mut()
                .unwrap()
                .comment = Req(Some(format!("a{nul}b")));
            let before = session.metadata().base().document.clone();
            let client = teregen_v2_client(&server, store_file);

            let err = record_reviewer_document(
                &mut session,
                &client,
                "alice",
                ReviewAction::Approve,
                false,
            )
            .await
            .unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m) if m.contains("/comment line 1: U+0000")),
                "{err:?}"
            );
            assert_eq!(session.metadata().base().document, before);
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
}
