//! Fixtures shared by the saved-uncommitted-edits tests of several commands:
//! a TeReGen serving one document, sessions over one template directory, and
//! an edit saved by a session that then ends.

pub(crate) use mtui_datasources::teregen::TeregenV2;
pub(crate) use mtui_types::report_document::{ReportDocument, Req, Section};
pub(crate) use wiremock::matchers::{body_partial_json, header, method, path};
pub(crate) use wiremock::{Mock, MockServer, ResponseTemplate};

pub(crate) use crate::Command;
pub(crate) use crate::commands::LoadTemplate;
pub(crate) use crate::commands::support::uncommitted_report_guard;
pub(crate) use crate::commands::testkit::teregen::{
    document_json, mount_auth_success, mount_document, mount_schema, store_path, teregen_v2_client,
};
pub(crate) use crate::commands::testkit::{Buffer, empty_session, matches};
pub(crate) use crate::error::{CommandError, CommandResult};
pub(crate) use crate::session::Session;

pub(crate) const RRID: &str = "SUSE:Maintenance:24993:275518";

/// A session whose templates live in `dir`, served by `server`.
pub(crate) fn session_in(dir: &std::path::Path, server: &MockServer) -> (Session, Buffer) {
    let (mut session, buf) = empty_session();
    session.config.template_dir = dir.to_path_buf();
    session.config.teregen_api_v2 = server.uri();
    (session, buf)
}

pub(crate) async fn load(session: &mut Session, flags: &[&str]) -> CommandResult {
    let mut argv = vec!["-k", RRID];
    argv.extend_from_slice(flags);
    LoadTemplate
        .call(session, &matches(&LoadTemplate, &argv))
        .await
}

pub(crate) fn saved_file(dir: &std::path::Path) -> std::path::PathBuf {
    mtui_testreport::uncommitted::file_in(&dir.join(RRID))
}

pub(crate) fn document(session: &Session) -> ReportDocument {
    session
        .with_report(RRID, |r| r.base().document.clone().unwrap())
        .unwrap()
}

/// Loads `RRID` in a first session, writes `verdict: PASSED` with its
/// etag set to `etag`, and drops the session without a commit.
pub(crate) async fn edit_in_a_session_that_ends(
    dir: &std::path::Path,
    server: &MockServer,
    etag: Option<&str>,
) -> ReportDocument {
    let (mut first, _buf) = session_in(dir, server);
    load(&mut first, &[]).await.unwrap();
    first
        .with_report_mut(RRID, |r| {
            let base = r.base_mut();
            if let Some(etag) = etag {
                base.document_etag = Some(etag.to_owned());
            }
            let edited = base
                .document
                .as_ref()
                .unwrap()
                .with_section(Section::Verdict, serde_json::json!("PASSED"))
                .unwrap();
            base.document = Some(edited.clone());
            base.mark_document_authored(&["/verdict"]).expect("saved");
            edited
        })
        .unwrap()
}

pub(crate) async fn serving() -> MockServer {
    let server = MockServer::start().await;
    mount_document(&server, RRID, &document_json(RRID, "maintenance")).await;
    mount_schema(&server).await;
    server
}

/// Writes `raw` as the saved copy of `RRID` under `dir`.
pub(crate) fn plant(dir: &std::path::Path, raw: &[u8]) {
    let path = saved_file(dir);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, raw).unwrap();
}
