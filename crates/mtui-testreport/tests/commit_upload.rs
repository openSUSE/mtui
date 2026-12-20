//! Wiremock coverage for `mtui_testreport::commit_upload::upload_current`:
//! the document-then-artifacts sequence, the `If-Match` precondition, the
//! adopt-only-on-success rule, and per-artifact failure reporting.

use std::path::{Path, PathBuf};

use mtui_config::options::Config;
use mtui_datasources::teregen::{ArtifactUploadError, TeregenAuth, TeregenV2, TokenStore};
use mtui_datasources::{HttpClient, VerifyPolicy};
use mtui_testreport::{
    CommitUploadError, StatisticsOutcome, SyncError, Synced, TestReportBase, sync_statistics,
    upload_current,
};
use mtui_types::report_document::ReportDocument;
use mtui_types::report_document::statistics::{Dropped, DroppedKind, Statistics};
use std::str::FromStr;
use wiremock::matchers::{body_string_contains, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const RRID: &str = "SUSE:Maintenance:1:2";
const NONCE: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const PRINCIPAL: &str = "alice";

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/obs")
        .join(name)
}

fn minimal_document(id: &str) -> ReportDocument {
    let raw = format!(
        r#"{{
            "schema_version": "1.0", "id": "{id}", "kind": "pi",
            "workflow": "obs", "generated_at": "2026-01-01T00:00:00Z",
            "verdict": null, "comment": null,
            "people": {{"testers": [], "reviewer": {{"name": null}}}},
            "update": {{"packager": "p", "source_packages": ["a"], "origin": {{}},
                       "products": [{{"name": "n", "version": "v", "archs": ["x86_64"]}}],
                       "patches": [{{"id": "1", "title": "t"}}]}},
            "install": {{"repository": "http://x/", "targets": [{{
                "product": "n", "version": "v", "arch": "x86_64",
                "repository": "http://x/r", "binaries": {{"a": "1-1.x86_64"}}
            }}], "test_platforms": []}},
            "issues": {{}}, "testing": {{}}
        }}"#
    );
    ReportDocument::from_str(&raw).expect("fixture document parses")
}

fn auth_for(server: &MockServer, store_path: PathBuf) -> TeregenAuth {
    TeregenAuth::new(
        server.uri(),
        PRINCIPAL.to_owned(),
        Some(fixture("id_ed25519")),
        None,
        HttpClient::new(VerifyPolicy::Default(true)).expect("client builds"),
    )
    .with_store(Some(TokenStore::at(store_path)))
}

fn store_path() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let store_file = dir.path().join("teregen-token.json");
    (dir, store_file)
}

fn client(server: &MockServer, store_file: PathBuf) -> TeregenV2 {
    let http = HttpClient::new(VerifyPolicy::Default(false)).unwrap();
    TeregenV2::with_client(http, &server.uri()).with_auth(auth_for(server, store_file))
}

async fn mount_auth_success(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/auth/ssh/challenge"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"nonce": NONCE})))
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/auth/ssh/verify"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "token": "a".repeat(64),
        })))
        .mount(server)
        .await;
}

/// A `TestReportBase` with `document`/`document_etag` set as if freshly
/// loaded from teregen v2.
fn base_with_document(etag: &str) -> TestReportBase {
    let mut base = TestReportBase::new(Config::default());
    base.document = Some(minimal_document(RRID));
    base.document_etag = Some(etag.to_owned());
    base
}

// --- all-success ---

#[tokio::test]
async fn happy_path_sends_if_match_and_adopts_the_new_document_and_etag() {
    let server = MockServer::start().await;
    let (_dir, store_file) = store_path();
    mount_auth_success(&server).await;

    let mut response_doc = minimal_document(RRID);
    response_doc.comment = mtui_types::report_document::Req(Some("server re-read".to_owned()));
    Mock::given(method("PUT"))
        .and(path(format!("/reports/{RRID}")))
        .and(header("if-match", "\"stale-etag\""))
        .respond_with(
            ResponseTemplate::new(202)
                .set_body_string(serde_json::to_string(&response_doc).unwrap())
                .insert_header("etag", "\"fresh-etag\""),
        )
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(format!("/reports/{RRID}/artifacts/h1.log")))
        .respond_with(ResponseTemplate::new(201))
        .mount(&server)
        .await;

    let mut base = base_with_document("\"stale-etag\"");
    base.document_dirty = true;
    let tmp = tempfile::tempdir().unwrap();
    let log = tmp.path().join("h1.log");
    std::fs::write(&log, b"log body").unwrap();

    let report = upload_current(
        &mut base,
        &client(&server, store_file),
        vec![("h1.log".to_owned(), log)],
    )
    .await
    .expect("all-success");

    assert_eq!(report.etag.as_deref(), Some("\"fresh-etag\""));
    assert_eq!(report.artifacts.len(), 1);
    assert!(report.artifacts[0].1.is_ok());
    assert_eq!(base.document_etag.as_deref(), Some("\"fresh-etag\""));
    assert_eq!(
        base.document.as_ref().unwrap().comment.0,
        Some("server re-read".to_owned())
    );
    assert!(!base.document_dirty, "a stored document is no longer dirty");
}

#[tokio::test]
async fn an_unmodelled_key_survives_load_edit_and_put() {
    let server = MockServer::start().await;
    let (_dir, store_file) = store_path();
    mount_auth_success(&server).await;

    let mut raw_value = serde_json::to_value(minimal_document(RRID)).unwrap();
    raw_value["issues"]["bsc#1"] = serde_json::json!({
        "title": "t", "severity": "major", "status": null,
        "reproducer": null, "comment": null, "zz": {"a": [1]},
    });
    let raw = raw_value.to_string();
    let doc = ReportDocument::from_str(&raw).expect("fixture document parses");

    let mut base = TestReportBase::new(Config::default());
    base.document = Some(doc);
    base.document_etag = Some("\"x\"".to_owned());
    base.adopt_unmodelled(&raw);
    assert!(
        matches!(
            base.document_unmodelled,
            mtui_types::report_document::Unmodelled::Kept(_)
        ),
        "the loaded copy carries an unknown key"
    );

    let mut issue_value = serde_json::to_value(base.document.as_ref().unwrap()).unwrap();
    let mut issue = issue_value["issues"]["bsc#1"].take();
    issue["comment"] = serde_json::json!("x");
    let edited = base
        .document
        .as_ref()
        .unwrap()
        .with_issue("bsc#1", issue)
        .unwrap();
    base.document = Some(edited);

    let mut response_value = serde_json::to_value(minimal_document(RRID)).unwrap();
    response_value["zz_resp"] = serde_json::json!(2);
    let response_body = response_value.to_string();
    Mock::given(method("PUT"))
        .and(path(format!("/reports/{RRID}")))
        .respond_with(
            ResponseTemplate::new(202)
                .set_body_string(response_body.clone())
                .insert_header("etag", "\"fresh\""),
        )
        .mount(&server)
        .await;

    upload_current(&mut base, &client(&server, store_file), vec![])
        .await
        .expect("upload succeeds");

    let requests = server.received_requests().await.unwrap();
    let put = requests
        .iter()
        .find(|r| r.url.path() == format!("/reports/{RRID}"))
        .expect("the document PUT reached teregen");
    let sent: serde_json::Value = serde_json::from_slice(&put.body).unwrap();
    assert_eq!(sent["issues"]["bsc#1"]["zz"], serde_json::json!({"a": [1]}));
    assert_eq!(sent["issues"]["bsc#1"]["comment"], serde_json::json!("x"));

    match &base.document_unmodelled {
        mtui_types::report_document::Unmodelled::Kept(_) => {
            assert_eq!(
                base.document_unmodelled.pointers(),
                &["/zz_resp".to_owned()]
            );
        }
        other => panic!("expected Kept, got {other:?}"),
    }
}

/// Mutation caught: `install.no_targets` left to the unmodelled keys, which
/// a body that cannot be read whole does not keep.
#[tokio::test]
async fn no_targets_goes_back_unchanged_even_from_an_unreadable_body() {
    let minimal = mtui_types::fixtures::slfo_minimal();
    let no_targets =
        serde_json::from_str::<serde_json::Value>(&minimal).unwrap()["install"]["no_targets"]
            .clone();
    assert!(
        no_targets.is_object(),
        "the fixture says nothing to install"
    );
    let unreadable = format!(
        "{}, \"zz\": 1e400}}",
        minimal
            .strip_suffix('}')
            .expect("the fixture is one object")
    );

    for raw in [minimal, unreadable] {
        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        mount_auth_success(&server).await;
        let doc = ReportDocument::from_str(&raw).expect("fixture document parses");
        let id = doc.id.clone();
        Mock::given(method("PUT"))
            .and(path(format!("/reports/{id}")))
            .respond_with(
                ResponseTemplate::new(202)
                    .set_body_string(serde_json::to_string(&doc).unwrap())
                    .insert_header("etag", "\"fresh\""),
            )
            .mount(&server)
            .await;
        let mut base = TestReportBase::new(Config::default());
        base.document = Some(doc);
        base.document_etag = Some("\"x\"".to_owned());
        base.adopt_unmodelled(&raw);
        let whole = !raw.contains("1e400");
        assert_eq!(
            matches!(
                base.document_unmodelled,
                mtui_types::report_document::Unmodelled::Unreadable
            ),
            !whole
        );

        upload_current(&mut base, &client(&server, store_file), vec![])
            .await
            .expect("upload succeeds");

        let requests = server.received_requests().await.unwrap();
        let put = requests
            .iter()
            .find(|r| r.url.path() == format!("/reports/{id}"))
            .expect("the document PUT reached teregen");
        let sent: serde_json::Value = serde_json::from_slice(&put.body).unwrap();
        assert_eq!(sent["install"]["no_targets"], no_targets, "whole: {whole}");
    }
}

/// A full and a minimal report, each served without `install.not_composed`,
/// with an empty one and with names; the body that cannot be read whole proves
/// the key is sent by the typed model. Mutations caught: the field not
/// serialised, an empty map skipped, an absent one sent.
#[tokio::test]
async fn not_composed_goes_back_as_served_after_an_edit() {
    let names = serde_json::json!({"b": ["1-1.aarch64", "1-1.x86_64"]});
    for report in [
        mtui_types::fixtures::SLFO_GITEA.to_owned(),
        mtui_types::fixtures::slfo_minimal(),
    ] {
        for served in [None, Some(serde_json::json!({})), Some(names.clone())] {
            let mut value: serde_json::Value = serde_json::from_str(&report).unwrap();
            if let Some(served) = &served {
                value["install"]["not_composed"] = served.clone();
            }
            let whole = value.to_string();
            let unreadable = format!("{}, \"zz\": 1e400}}", whole.strip_suffix('}').unwrap());
            for raw in [whole, unreadable] {
                let server = MockServer::start().await;
                let (_dir, store_file) = store_path();
                mount_auth_success(&server).await;
                let doc = ReportDocument::from_str(&raw).expect("fixture document parses");
                let document_path = format!("/reports/{}", doc.id);
                Mock::given(method("PUT"))
                    .and(path(document_path.clone()))
                    .respond_with(
                        ResponseTemplate::new(202)
                            .set_body_string(serde_json::to_string(&doc).unwrap())
                            .insert_header("etag", "\"fresh\""),
                    )
                    .mount(&server)
                    .await;
                let mut base = TestReportBase::new(Config::default());
                base.document = Some(
                    doc.with_field("/comment", serde_json::json!("edited"))
                        .unwrap(),
                );
                base.document_etag = Some("\"x\"".to_owned());
                base.adopt_unmodelled(&raw);

                upload_current(&mut base, &client(&server, store_file), vec![])
                    .await
                    .expect("upload succeeds");

                let requests = server.received_requests().await.unwrap();
                let put = requests
                    .iter()
                    .find(|r| r.url.path() == document_path)
                    .expect("the document PUT reached teregen");
                let sent: serde_json::Value = serde_json::from_slice(&put.body).unwrap();
                assert_eq!(sent["comment"], "edited");
                assert_eq!(
                    sent["install"].get("not_composed"),
                    served.as_ref(),
                    "{raw}"
                );
            }
        }
    }
}

/// The document PUT must precede any artifact PUT.
#[tokio::test]
async fn document_is_sent_before_artifacts() {
    let server = MockServer::start().await;
    let (_dir, store_file) = store_path();
    mount_auth_success(&server).await;
    let doc = minimal_document(RRID);
    Mock::given(method("PUT"))
        .and(path(format!("/reports/{RRID}")))
        .respond_with(
            ResponseTemplate::new(202).set_body_string(serde_json::to_string(&doc).unwrap()),
        )
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(format!("/reports/{RRID}/artifacts/a.log")))
        .respond_with(ResponseTemplate::new(201))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(format!("/reports/{RRID}/artifacts/b.log")))
        .respond_with(ResponseTemplate::new(201))
        .mount(&server)
        .await;

    let mut base = base_with_document("\"x\"");
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a.log");
    let b = tmp.path().join("b.log");
    std::fs::write(&a, b"a").unwrap();
    std::fs::write(&b, b"b").unwrap();

    upload_current(
        &mut base,
        &client(&server, store_file),
        vec![("a.log".to_owned(), a), ("b.log".to_owned(), b)],
    )
    .await
    .expect("all-success");

    let requests = server.received_requests().await.unwrap();
    let put_paths: Vec<&str> = requests
        .iter()
        .filter(|r| r.method == wiremock::http::Method::PUT)
        .map(|r| r.url.path())
        .collect();
    assert_eq!(
        put_paths,
        vec![
            format!("/reports/{RRID}"),
            format!("/reports/{RRID}/artifacts/a.log"),
            format!("/reports/{RRID}/artifacts/b.log"),
        ]
    );
}

// --- 412: zero artifact PUTs, local state unchanged ---

#[tokio::test]
async fn precondition_failed_sends_no_artifacts_and_leaves_state_unchanged() {
    let server = MockServer::start().await;
    let (_dir, store_file) = store_path();
    mount_auth_success(&server).await;
    Mock::given(method("PUT"))
        .and(path(format!("/reports/{RRID}")))
        .respond_with(
            ResponseTemplate::new(412)
                .set_body_json(serde_json::json!({"error": "precondition failed"}))
                .insert_header("etag", "\"current-etag\""),
        )
        .mount(&server)
        .await;

    let mut base = base_with_document("\"stale\"");
    base.document_dirty = true;
    let before_doc = base.document.clone();
    let before_etag = base.document_etag.clone();
    let tmp = tempfile::tempdir().unwrap();
    let log = tmp.path().join("h1.log");
    std::fs::write(&log, b"x").unwrap();

    let err = upload_current(
        &mut base,
        &client(&server, store_file),
        vec![("h1.log".to_owned(), log)],
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommitUploadError::Document(_)));

    assert_eq!(base.document, before_doc, "document must be unchanged");
    assert_eq!(base.document_etag, before_etag, "etag must be unchanged");
    assert!(
        base.document_dirty,
        "a refused upload keeps the edits dirty"
    );

    let requests = server.received_requests().await.unwrap();
    let artifact_puts = requests
        .iter()
        .filter(|r| r.url.path().contains("/artifacts/"))
        .count();
    assert_eq!(artifact_puts, 0, "a 412 must send no artifacts");
}

// --- partial artifact failure ---

#[tokio::test]
async fn one_artifact_413_does_not_block_the_others() {
    let server = MockServer::start().await;
    let (_dir, store_file) = store_path();
    mount_auth_success(&server).await;
    let doc = minimal_document(RRID);
    Mock::given(method("PUT"))
        .and(path(format!("/reports/{RRID}")))
        .respond_with(
            ResponseTemplate::new(202).set_body_string(serde_json::to_string(&doc).unwrap()),
        )
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(format!("/reports/{RRID}/artifacts/ok1.log")))
        .respond_with(ResponseTemplate::new(201))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(format!("/reports/{RRID}/artifacts/big.log")))
        .respond_with(ResponseTemplate::new(413))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(format!("/reports/{RRID}/artifacts/ok2.log")))
        .respond_with(ResponseTemplate::new(201))
        .mount(&server)
        .await;

    let mut base = base_with_document("\"x\"");
    let tmp = tempfile::tempdir().unwrap();
    let mk = |name: &str| {
        let p = tmp.path().join(name);
        std::fs::write(&p, b"x").unwrap();
        (name.to_owned(), p)
    };

    let report = upload_current(
        &mut base,
        &client(&server, store_file),
        vec![mk("ok1.log"), mk("big.log"), mk("ok2.log")],
    )
    .await
    .expect("document succeeded; per-artifact results carry the failure");

    assert_eq!(report.artifacts.len(), 3);
    assert!(report.artifacts[0].1.is_ok(), "ok1.log should succeed");
    assert!(
        matches!(&report.artifacts[1].1, Err(ArtifactUploadError::TooLarge { name }) if name == "big.log"),
        "{:?}",
        report.artifacts[1]
    );
    assert!(report.artifacts[2].1.is_ok(), "ok2.log should still upload");
}

// --- no etag: zero requests ---

#[tokio::test]
async fn no_etag_sends_zero_requests() {
    let server = MockServer::start().await;
    let (_dir, store_file) = store_path();
    // Deliberately no mocks mounted: any request is a hard failure.
    let mut base = TestReportBase::new(Config::default());
    base.document = Some(minimal_document(RRID));
    // document_etag stays None.

    let err = upload_current(&mut base, &client(&server, store_file), vec![])
        .await
        .unwrap_err();
    assert!(matches!(err, CommitUploadError::NoEtag));

    let requests = server.received_requests().await.unwrap();
    assert!(
        requests.is_empty(),
        "no etag must send nothing: {requests:?}"
    );
}

#[tokio::test]
async fn no_document_sends_zero_requests() {
    let server = MockServer::start().await;
    let (_dir, store_file) = store_path();
    let mut base = TestReportBase::new(Config::default());

    let err = upload_current(&mut base, &client(&server, store_file), vec![])
        .await
        .unwrap_err();
    assert!(matches!(err, CommitUploadError::NoEtag));

    let requests = server.received_requests().await.unwrap();
    assert!(requests.is_empty());
}

// --- statistics ---

fn statistics(value: serde_json::Value) -> Statistics {
    serde_json::from_value(value).unwrap()
}

/// A base loaded from a server copy carrying `server_statistics`.
fn base_with_statistics(server_statistics: Option<serde_json::Value>) -> TestReportBase {
    let mut raw = serde_json::to_value(minimal_document(RRID)).unwrap();
    if let Some(section) = server_statistics {
        raw["statistics"] = section;
    }
    let raw = raw.to_string();
    let mut base = TestReportBase::new(Config::default());
    base.document = Some(ReportDocument::from_str(&raw).unwrap());
    base.document_etag = Some("\"x\"".to_owned());
    base.adopt_unmodelled(&raw);
    base
}

async fn mount_document_put(server: &MockServer) {
    Mock::given(method("PUT"))
        .and(path(format!("/reports/{RRID}")))
        .respond_with(
            ResponseTemplate::new(202)
                .set_body_string(serde_json::to_string(&minimal_document(RRID)).unwrap())
                .insert_header("etag", "\"fresh\""),
        )
        .mount(server)
        .await;
}

async fn sent_documents(server: &MockServer) -> Vec<serde_json::Value> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| {
            r.method == wiremock::http::Method::PUT && r.url.path() == format!("/reports/{RRID}")
        })
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect()
}

/// Mutations caught: the local values not written in (`total`), a server-only
/// part lost (`active`), and a server value mtui's model refuses not sent
/// back as it came (`session_busy`).
#[tokio::test]
async fn served_statistics_go_back_with_local_values_written_into_the_server_section() {
    let server = MockServer::start().await;
    let (_dir, store_file) = store_path();
    mount_auth_success(&server).await;
    mount_document_put(&server).await;
    let mut base = base_with_statistics(Some(serde_json::json!({"time": {
        "wall": {"total": 9, "active": 3},
        "waits": {"session_busy": -1, "host_locked": 4},
    }})));
    base.statistics_served = true;
    base.statistics_local = Some(statistics(
        serde_json::json!({"time": {"wall": {"total": 5}}}),
    ));

    let report = upload_current(&mut base, &client(&server, store_file), vec![])
        .await
        .unwrap();

    assert_eq!(report.statistics, StatisticsOutcome::Sent);
    let sent = sent_documents(&server).await;
    assert_eq!(
        sent[0]["statistics"],
        serde_json::json!({"time": {
            "wall": {"total": 5.0, "active": 3},
            "waits": {"session_busy": -1, "host_locked": 4},
        }})
    );
}

/// Texts mtui does not read for a character they hold go back as TeReGen
/// sent them, beside a part written next to them. Mutation caught: the
/// section rebuilt from mtui's reading, which loses all three.
#[tokio::test]
async fn statistics_text_mtui_refuses_goes_back_as_it_came() {
    let server = MockServer::start().await;
    let (_dir, store_file) = store_path();
    mount_auth_success(&server).await;
    mount_document_put(&server).await;
    let section = serde_json::json!({"tokens": {
        "harness": "a\u{9b}31m",
        "model": ["m", "x\u{202e}"],
        "by_tool": [{"tool": "t\u{2028}", "calls": 1}, {"tool": "ok"}],
    }});
    let mut base = base_with_statistics(Some(section.clone()));
    assert_eq!(
        serde_json::to_value(&base.statistics).unwrap(),
        serde_json::json!({"tokens": {"model": ["m"], "by_tool": [{"tool": "ok"}]}})
    );
    base.statistics_served = true;
    base.statistics_local = Some(statistics(
        serde_json::json!({"tokens": {"attribution": "exact"}}),
    ));

    let report = upload_current(&mut base, &client(&server, store_file), vec![])
        .await
        .unwrap();

    assert_eq!(report.statistics, StatisticsOutcome::Sent);
    let mut expected = section;
    expected["tokens"]["attribution"] = serde_json::json!("exact");
    assert_eq!(sent_documents(&server).await[0]["statistics"], expected);
}

/// A list the client wrote differently from mtui's reading replaces
/// TeReGen's, so the item and the model name mtui left out are not sent back;
/// the `harness` beside them is. Mutation caught: a list TeReGen holds kept
/// when the client wrote another.
#[tokio::test]
async fn a_written_list_replaces_teregens_with_the_items_mtui_refused() {
    let server = MockServer::start().await;
    let (_dir, store_file) = store_path();
    mount_auth_success(&server).await;
    mount_document_put(&server).await;
    let section = serde_json::json!({"tokens": {
        "harness": "a\u{9b}31m",
        "model": ["fine", "m\u{202e}1"],
        "by_tool": [{"tool": "run\u{9b}", "calls": 2}, {"tool": "ok", "calls": 1}],
    }});
    let mut base = base_with_statistics(Some(section.clone()));
    assert_eq!(
        serde_json::to_value(&base.statistics).unwrap(),
        serde_json::json!({"tokens": {
            "model": ["fine"],
            "by_tool": [{"tool": "ok", "calls": 1}],
        }})
    );
    base.statistics_served = true;
    let written = serde_json::json!({"tokens": {
        "model": ["fine", "new"],
        "by_tool": [{"tool": "ok", "calls": 2}],
    }});
    base.statistics_local = Some(statistics(written.clone()));

    let report = upload_current(&mut base, &client(&server, store_file), vec![])
        .await
        .unwrap();

    assert_eq!(report.statistics, StatisticsOutcome::Sent);
    let mut expected = written;
    expected["tokens"]["harness"] = section["tokens"]["harness"].clone();
    assert_eq!(sent_documents(&server).await[0]["statistics"], expected);
}

/// The `statistics` a commit sends once a client wrote `written` over a copy
/// of TeReGen's holding `section`.
async fn sent_statistics(
    section: &serde_json::Value,
    written: serde_json::Value,
) -> serde_json::Value {
    let server = MockServer::start().await;
    let (_dir, store_file) = store_path();
    mount_auth_success(&server).await;
    mount_document_put(&server).await;
    let mut base = base_with_statistics(Some(section.clone()));
    base.statistics_served = true;
    base.statistics_local = Some(Statistics::read(written).0);

    let report = upload_current(&mut base, &client(&server, store_file), vec![])
        .await
        .unwrap();

    assert_eq!(report.statistics, StatisticsOutcome::Sent);
    sent_documents(&server).await[0]["statistics"].clone()
}

/// A list TeReGen holds where an object belongs goes back as it came, and a
/// written part replaces it even when its values match by position. Mutations
/// caught: the list read by position, which takes the written `wall` for
/// unchanged, and the section rebuilt from mtui's reading.
#[tokio::test]
async fn a_list_in_an_objects_place_goes_back_as_it_came_until_written() {
    let section = serde_json::json!({
        "time": {"wall": [5], "timeline": ["2026-12-14T08:00:00Z"]},
        "tokens": {"by_phase": {"a": [1, 2]}, "by_tool": [["grep", 3], {"tool": "ok"}, null]},
    });
    let written = serde_json::json!({"time": {"wall": {"total": 5}}});

    let mut expected = section.clone();
    expected["time"]["wall"] = serde_json::json!({"total": 5.0});
    assert_eq!(sent_statistics(&section, written).await, expected);
}

/// TeReGen's counts survive a write whose items mtui all refused, and go when
/// the client sends the lists empty. Mutations caught: a list whose items were
/// all refused written as an empty one, and a list sent empty not written.
#[tokio::test]
async fn only_a_list_sent_empty_empties_teregens() {
    let section = serde_json::json!({
        "time": {"rounds": [{"kind": "refute", "n": 1, "seconds": 5}]},
        "tokens": {
            "rounds": [{"kind": "refute", "n": 1, "counts": {"input": 1}}],
            "by_tool": [{"tool": "ok", "calls": 5}],
        },
    });
    let refused = serde_json::json!({
        "time": {"rounds": [{"kind": "refute", "n": 0, "seconds": 9}]},
        "tokens": {
            "attribution": "exact",
            "rounds": [{"kind": "Bad", "n": 1, "counts": {"input": 9}}],
            "by_tool": [{"tool": "my\u{ad}tool", "calls": 3}],
        },
    });
    let mut expected = section.clone();
    expected["tokens"]["attribution"] = serde_json::json!("exact");
    assert_eq!(sent_statistics(&section, refused).await, expected);

    let empty = serde_json::json!({
        "time": {"rounds": []},
        "tokens": {"rounds": [], "by_tool": []},
    });
    assert_eq!(sent_statistics(&section, empty.clone()).await, empty);
}

/// Parts of TeReGen's that mtui reads nothing of go back as they came beside
/// a written one; a list the client sends empty still replaces its own.
/// Mutations caught: the section rebuilt from mtui's reading, and a list
/// whose items were all refused read as an empty one, which the empty list
/// sent equals.
#[tokio::test]
async fn teregens_parts_left_with_nothing_go_back_unless_written() {
    let section = serde_json::json!({
        "time": {"wall": {}, "by_phase": {"Bad": 1}, "rounds": [{"kind": "refute", "n": 0}]},
        "tokens": {"by_tool": [{"tool": "t\u{ad}", "calls": 1}, {"tool": "u\u{9b}"}]},
    });
    assert_eq!(base_with_statistics(Some(section.clone())).statistics, None);

    let mut expected = section.clone();
    expected["tokens"]["attribution"] = serde_json::json!("exact");
    let written = serde_json::json!({"tokens": {"attribution": "exact"}});
    assert_eq!(sent_statistics(&section, written).await, expected);

    let mut expected = section.clone();
    expected["tokens"]["by_tool"] = serde_json::json!([]);
    let written = serde_json::json!({"tokens": {"by_tool": []}});
    assert_eq!(sent_statistics(&section, written).await, expected);
}

/// A key mtui does not model goes back as it came at every depth, the value
/// beside it read and written. Mutations caught: an object holding a written
/// value replaced whole (`wall.paused`), the section rebuilt from mtui's
/// reading, and an unmodelled key costing the values beside it (`active`).
#[tokio::test]
async fn unmodelled_statistics_keys_go_back_at_every_depth() {
    let server = MockServer::start().await;
    let (_dir, store_file) = store_path();
    mount_auth_success(&server).await;
    mount_document_put(&server).await;
    let section = serde_json::json!({
        "future": {"a": 1},
        "time": {
            "paused": 2,
            "wall": {"total": 9, "active": 3, "paused": 2},
            "rounds": [{"kind": "refute", "n": 1, "note": "x"}],
        },
    });
    let mut base = base_with_statistics(Some(section.clone()));
    assert_eq!(
        base.statistics,
        Some(statistics(serde_json::json!({"time": {
            "wall": {"total": 9, "active": 3},
            "rounds": [{"kind": "refute", "n": 1}],
        }})))
    );
    base.statistics_served = true;
    base.statistics_local = Some(statistics(
        serde_json::json!({"time": {"wall": {"total": 5}}}),
    ));

    let report = upload_current(&mut base, &client(&server, store_file), vec![])
        .await
        .unwrap();

    assert_eq!(report.statistics, StatisticsOutcome::Sent);
    let mut expected = section;
    expected["time"]["wall"]["total"] = serde_json::json!(5.0);
    assert_eq!(sent_documents(&server).await[0]["statistics"], expected);
}

/// Unserved, mtui writes nothing of its own but the server's section goes
/// back as it came. Mutation caught: the section left out of the PUT.
#[tokio::test]
async fn an_unserved_commit_sends_the_server_section_back_as_it_came() {
    let server = MockServer::start().await;
    let (_dir, store_file) = store_path();
    mount_auth_success(&server).await;
    mount_document_put(&server).await;
    let section = serde_json::json!({"time": {"wall": {"active": 3}}, "zz": 1});
    let mut base = base_with_statistics(Some(section.clone()));
    base.statistics_local = Some(statistics(
        serde_json::json!({"time": {"wall": {"total": 5}}}),
    ));

    upload_current(&mut base, &client(&server, store_file), vec![])
        .await
        .unwrap();

    assert_eq!(sent_documents(&server).await[0]["statistics"], section);
}

/// A list the client writes differently replaces the server's list, one of as
/// many items included. Mutation caught: a written list merged item by item into
/// the server's, which keeps a key mtui does not model (`note`).
#[tokio::test]
async fn a_written_statistics_list_replaces_the_server_s_whole() {
    let server = MockServer::start().await;
    let (_dir, store_file) = store_path();
    mount_auth_success(&server).await;
    mount_document_put(&server).await;
    let mut base = base_with_statistics(Some(serde_json::json!({
        "time": {"rounds": [{"kind": "refute", "n": 1, "note": "x"}]},
        "tokens": {
            "rounds": [{"kind": "refute", "n": 1, "counts": {"input": 1}, "note": "x"}],
            "by_tool": [{"tool": "run", "calls": 1, "note": "x"}],
        },
    })));
    base.statistics_served = true;
    let written = serde_json::json!({
        "time": {"rounds": [{"kind": "refute", "n": 2}]},
        "tokens": {
            "rounds": [{"kind": "refute", "n": 1, "counts": {"input": 2}}],
            "by_tool": [{"tool": "run", "calls": 2}],
        },
    });
    base.statistics_local = Some(statistics(written.clone()));

    let report = upload_current(&mut base, &client(&server, store_file), vec![])
        .await
        .unwrap();

    assert_eq!(report.statistics, StatisticsOutcome::Sent);
    assert_eq!(sent_documents(&server).await[0]["statistics"], written);
}

/// A whole number written as a float fits the schema's `integer` and no
/// `u64`: its list is named as one mtui cannot read and goes back as it came
/// on an upload that writes another part. Mutations caught: the list not
/// named, named as an unmodelled key, or rebuilt from mtui's reading.
#[tokio::test]
async fn an_integral_float_is_named_as_unreadable_and_goes_back_unchanged() {
    let server = MockServer::start().await;
    let (_dir, store_file) = store_path();
    mount_auth_success(&server).await;
    mount_document_put(&server).await;
    let section = serde_json::json!({
        "time": {"wall": {"total": 9}, "rounds": [{"kind": "refute", "n": 2.0}]},
        "tokens": {"by_tool": [{"tool": "x", "calls": 1e30}]},
    });
    let mut base = base_with_statistics(Some(section.clone()));
    assert_eq!(
        base.statistics,
        Some(statistics(
            serde_json::json!({"time": {"wall": {"total": 9}}})
        ))
    );
    let unreadable = |pointer: &str| Dropped {
        pointer: pointer.to_owned(),
        kind: DroppedKind::Refused,
        reason: "not a value this model reads".to_owned(),
    };
    assert_eq!(
        base.statistics_dropped,
        [
            unreadable("/statistics/time/rounds"),
            unreadable("/statistics/tokens/by_tool"),
        ]
    );
    base.statistics_served = true;
    base.statistics_local = Some(statistics(
        serde_json::json!({"time": {"wall": {"total": 5}}}),
    ));

    let report = upload_current(&mut base, &client(&server, store_file), vec![])
        .await
        .unwrap();

    assert_eq!(report.statistics, StatisticsOutcome::Sent);
    let mut expected = section;
    expected["time"]["wall"]["total"] = serde_json::json!(5.0);
    let sent = &sent_documents(&server).await[0]["statistics"];
    assert_eq!(*sent, expected);
    assert!(sent["time"]["rounds"][0]["n"].is_f64(), "{sent}");
}

/// Mutation caught: statistics sent to a server whose schema would refuse
/// the whole document for them.
#[tokio::test]
async fn unserved_statistics_are_not_sent() {
    let server = MockServer::start().await;
    let (_dir, store_file) = store_path();
    mount_auth_success(&server).await;
    mount_document_put(&server).await;
    let mut base = base_with_statistics(None);
    base.statistics_local = Some(statistics(
        serde_json::json!({"time": {"wall": {"total": 5}}}),
    ));

    let report = upload_current(&mut base, &client(&server, store_file), vec![])
        .await
        .unwrap();

    assert_eq!(report.statistics, StatisticsOutcome::Sent);
    assert_eq!(sent_documents(&server).await[0].get("statistics"), None);
}

/// A 422 naming only statistics parts stores the document without them.
/// Mutations caught: the 422 failing the commit, and a retry that still
/// carries the section.
#[tokio::test]
async fn a_refused_statistics_part_is_dropped_and_the_document_still_goes() {
    let server = MockServer::start().await;
    let (_dir, store_file) = store_path();
    mount_auth_success(&server).await;
    Mock::given(method("PUT"))
        .and(path(format!("/reports/{RRID}")))
        .and(body_string_contains("\"statistics\""))
        .respond_with(
            ResponseTemplate::new(422)
                .set_body_json(serde_json::json!({"pointers": ["/statistics/time/wall/total"]})),
        )
        .with_priority(1)
        .mount(&server)
        .await;
    mount_document_put(&server).await;
    let mut base = base_with_statistics(None);
    base.statistics_served = true;
    base.statistics_local = Some(statistics(
        serde_json::json!({"time": {"wall": {"total": 5}}}),
    ));

    let report = upload_current(&mut base, &client(&server, store_file), vec![])
        .await
        .unwrap();

    assert_eq!(
        report.statistics,
        StatisticsOutcome::Rejected(vec!["/statistics/time/wall/total".to_owned()])
    );
    let sent = sent_documents(&server).await;
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[1].get("statistics"), None);
    assert_eq!(base.document_etag.as_deref(), Some("\"fresh\""));
}

/// The retry after a refusal keeps the section TeReGen already holds.
/// Mutation caught: the retry sent without any section, erasing `active`.
#[tokio::test]
async fn a_refused_statistics_part_keeps_the_server_section_on_the_retry() {
    let server = MockServer::start().await;
    let (_dir, store_file) = store_path();
    mount_auth_success(&server).await;
    Mock::given(method("PUT"))
        .and(path(format!("/reports/{RRID}")))
        .and(body_string_contains("\"total\""))
        .respond_with(
            ResponseTemplate::new(422)
                .set_body_json(serde_json::json!({"pointers": ["/statistics/time/wall/total"]})),
        )
        .with_priority(1)
        .mount(&server)
        .await;
    mount_document_put(&server).await;
    let mut base = base_with_statistics(Some(serde_json::json!({"time": {"wall": {"active": 3}}})));
    base.statistics_served = true;
    base.statistics_local = Some(statistics(
        serde_json::json!({"time": {"wall": {"total": 5}}}),
    ));

    let report = upload_current(&mut base, &client(&server, store_file), vec![])
        .await
        .unwrap();

    assert!(matches!(report.statistics, StatisticsOutcome::Rejected(_)));
    let sent = sent_documents(&server).await;
    assert_eq!(sent.len(), 2);
    assert_eq!(
        sent[1]["statistics"],
        serde_json::json!({"time": {"wall": {"active": 3}}})
    );
}

/// A refusal whose pointer list was cut short may name more than statistics,
/// so it fails the commit. Mutation caught: retrying with `omitted` ignored.
#[tokio::test]
async fn a_refusal_with_omitted_pointers_still_fails_the_commit() {
    let server = MockServer::start().await;
    let (_dir, store_file) = store_path();
    mount_auth_success(&server).await;
    Mock::given(method("PUT"))
        .and(path(format!("/reports/{RRID}")))
        .respond_with(ResponseTemplate::new(422).set_body_json(serde_json::json!({
            "pointers": ["/statistics/time/wall/total", 7]
        })))
        .mount(&server)
        .await;
    let mut base = base_with_statistics(None);
    base.statistics_served = true;
    base.statistics_local = Some(statistics(
        serde_json::json!({"time": {"wall": {"total": 5}}}),
    ));

    let err = upload_current(&mut base, &client(&server, store_file), vec![])
        .await
        .unwrap_err();

    assert!(matches!(err, CommitUploadError::Document(_)), "{err:?}");
    assert_eq!(sent_documents(&server).await.len(), 1);
}

/// A 422 naming any other part still fails the commit, with one PUT.
/// Mutation caught: retrying whenever statistics were sent.
#[tokio::test]
async fn a_refusal_beyond_statistics_still_fails_the_commit() {
    let server = MockServer::start().await;
    let (_dir, store_file) = store_path();
    mount_auth_success(&server).await;
    Mock::given(method("PUT"))
        .and(path(format!("/reports/{RRID}")))
        .respond_with(ResponseTemplate::new(422).set_body_json(serde_json::json!({
            "pointers": ["/statistics/time/wall/total", "/comment"]
        })))
        .mount(&server)
        .await;
    let mut base = base_with_statistics(None);
    base.statistics_served = true;
    base.statistics_local = Some(statistics(
        serde_json::json!({"time": {"wall": {"total": 5}}}),
    ));

    let err = upload_current(&mut base, &client(&server, store_file), vec![])
        .await
        .unwrap_err();

    assert!(matches!(err, CommitUploadError::Document(_)), "{err:?}");
    assert_eq!(sent_documents(&server).await.len(), 1);
}

/// Parts of the server's section mtui's model lacks go back as they came,
/// beside the local values. Mutations caught: an unmodelled key dropped
/// (`zz`, `extra`), and the local value not written in (`total`).
#[tokio::test]
async fn an_unmodelled_server_part_goes_back_beside_the_local_values() {
    let server = MockServer::start().await;
    let (_dir, store_file) = store_path();
    mount_auth_success(&server).await;
    mount_document_put(&server).await;
    let mut base = base_with_statistics(Some(serde_json::json!({
        "time": {"wall": {"total": 2, "zz": 1}},
        "extra": {"a": [1]},
    })));
    base.statistics_served = true;
    base.statistics_local = Some(statistics(
        serde_json::json!({"time": {"wall": {"total": 5}}}),
    ));

    upload_current(&mut base, &client(&server, store_file), vec![])
        .await
        .unwrap();

    assert_eq!(
        sent_documents(&server).await[0]["statistics"],
        serde_json::json!({
            "time": {"wall": {"total": 5.0, "zz": 1}},
            "extra": {"a": [1]},
        })
    );
}

/// A server section that is not JSON mtui can read goes back unchanged and
/// the local parts are not sent. Mutations caught: the local section sent
/// over it, and the outcome claiming they were sent.
#[tokio::test]
async fn an_unreadable_server_section_goes_back_unchanged() {
    let server = MockServer::start().await;
    let (_dir, store_file) = store_path();
    mount_auth_success(&server).await;
    mount_document_put(&server).await;
    let section = r#"{"time":{"wall":{"total":1e400}}}"#;
    let mut raw = serde_json::to_string(&minimal_document(RRID)).unwrap();
    raw.pop();
    raw.push_str(&format!(r#","statistics":{section}}}"#));
    let mut base = TestReportBase::new(Config::default());
    base.document = Some(ReportDocument::from_str(&raw).unwrap());
    base.document_etag = Some("\"x\"".to_owned());
    base.adopt_unmodelled(&raw);
    base.statistics_served = true;
    base.statistics_local = Some(statistics(
        serde_json::json!({"time": {"wall": {"active": 5}}}),
    ));

    let report = upload_current(&mut base, &client(&server, store_file), vec![])
        .await
        .unwrap();

    assert_eq!(report.statistics, StatisticsOutcome::ServerUnreadable);
    let requests = server.received_requests().await.unwrap();
    let put = requests
        .iter()
        .find(|r| r.method == wiremock::http::Method::PUT)
        .expect("the document was sent");
    let body = String::from_utf8(put.body.clone()).unwrap();
    assert!(
        body.contains(&format!(r#""statistics":{section}"#)),
        "{body}"
    );
}

/// Sync stores nothing over a copy it cannot read whole. Mutation caught: the
/// `Unreadable` guard removed, which writes over keys it could not keep.
#[tokio::test]
async fn sync_refuses_a_copy_it_cannot_read_whole() {
    let server = MockServer::start().await;
    let (_dir, store_file) = store_path();
    mount_auth_success(&server).await;
    let mut current = serde_json::to_string(&minimal_document(RRID)).unwrap();
    current.pop();
    current.push_str(r#","zz":1e400}"#);
    Mock::given(method("GET"))
        .and(path(format!("/reports/{RRID}")))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(current)
                .insert_header("etag", "\"srv\""),
        )
        .mount(&server)
        .await;
    mount_document_put(&server).await;
    let local = statistics(serde_json::json!({"time": {"wall": {"total": 5}}}));

    let err = sync_statistics(&client(&server, store_file), RRID, local)
        .await
        .unwrap_err();

    assert!(matches!(err, SyncError::Unreadable), "{err:?}");
    assert!(sent_documents(&server).await.is_empty());
}

/// Sync leaves a minimal copy nobody uploaded to alone, and writes onto one
/// that holds a verdict and onto a full report. A minimal copy that already
/// holds the section has nothing to send. Mutations caught: the guard
/// removed, one of its two conditions dropped, or run before the comparison.
#[tokio::test]
async fn sync_skips_a_minimal_copy_with_no_tester_content() {
    let minimal: serde_json::Value =
        serde_json::from_str(&mtui_types::fixtures::slfo_minimal()).unwrap();
    let mut decided = minimal.clone();
    decided["verdict"] = serde_json::json!("PASSED");
    let mut held = minimal.clone();
    held["statistics"] = serde_json::json!({"time": {"wall": {"total": 5}}});
    let full: serde_json::Value = serde_json::from_str(mtui_types::fixtures::SLFO_GITEA).unwrap();
    for (name, copy, want) in [
        ("minimal", minimal, "skipped"),
        ("held", held, "nothing to send"),
        ("decided", decided, "stored"),
        ("full", full, "stored"),
    ] {
        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        mount_auth_success(&server).await;
        let id = copy["id"].as_str().unwrap().to_owned();
        Mock::given(method("GET"))
            .and(path(format!("/reports/{id}")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(copy.to_string())
                    .insert_header("etag", "\"srv\""),
            )
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path(format!("/reports/{id}")))
            .respond_with(
                ResponseTemplate::new(202)
                    .set_body_string(copy.to_string())
                    .insert_header("etag", "\"new\""),
            )
            .mount(&server)
            .await;
        let local = statistics(serde_json::json!({"time": {"wall": {"total": 5}}}));

        let outcome = sync_statistics(&client(&server, store_file), &id, local).await;

        let puts = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method == wiremock::http::Method::PUT)
            .count();
        if want == "nothing to send" {
            assert!(matches!(outcome, Ok(None)), "{name}: {outcome:?}");
            assert_eq!(puts, 0, "{name}");
        } else if want == "skipped" {
            let err = outcome.unwrap_err();
            assert!(matches!(err, SyncError::Minimal), "{name}: {err:?}");
            assert_eq!(
                err.to_string(),
                "skipped: a minimal report with no tester content yet, which this write would \
                 stop TeReGen replacing with the full report; the statistics go with the next \
                 `commit` of this report, do not commit for them alone"
            );
            assert_eq!(puts, 0, "{name}");
        } else {
            assert!(outcome.unwrap().is_some(), "{name}");
            assert_eq!(puts, 1, "{name}");
        }
    }
}

/// Sync stores nothing over a section that is JSON but not an object.
/// Mutation caught: `onto`'s flag ignored, which PUTs the server's section
/// back and reports it stored.
#[tokio::test]
async fn sync_refuses_a_section_it_cannot_write_into() {
    for section in [
        serde_json::json!("oops"),
        serde_json::json!([1, 2]),
        serde_json::json!(7),
    ] {
        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        mount_auth_success(&server).await;
        let mut current = serde_json::to_value(minimal_document(RRID)).unwrap();
        current["statistics"] = section.clone();
        Mock::given(method("GET"))
            .and(path(format!("/reports/{RRID}")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(current.to_string())
                    .insert_header("etag", "\"srv\""),
            )
            .mount(&server)
            .await;
        mount_document_put(&server).await;
        let local = statistics(serde_json::json!({"time": {"wall": {"total": 5}}}));

        let err = sync_statistics(&client(&server, store_file), RRID, local)
            .await
            .unwrap_err();

        assert!(
            matches!(err, SyncError::SectionUnreadable),
            "{section}: {err:?}"
        );
        assert!(sent_documents(&server).await.is_empty(), "{section}");
    }
}

/// Sync writes onto TeReGen's current copy, not the loaded one, and adopts the
/// result only onto the copy it was written over. Mutations caught: the
/// loaded document sent (`comment`), the server's section not kept
/// (`active`), the write not conditional on the fetched `ETag`, adopting
/// onto a stale loaded copy, and the part left out of the merged section
/// (`waiting`) not logged.
#[tokio::test]
async fn sync_writes_the_section_onto_the_current_copy_only() {
    let server = MockServer::start().await;
    let (_dir, store_file) = store_path();
    mount_auth_success(&server).await;
    let mut current = serde_json::to_value(minimal_document(RRID)).unwrap();
    current["comment"] = serde_json::json!("stored");
    current["statistics"] = serde_json::json!({"time": {"wall": {"active": 3}}});
    Mock::given(method("GET"))
        .and(path(format!("/reports/{RRID}")))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(current.to_string())
                .insert_header("etag", "\"srv\""),
        )
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(format!("/reports/{RRID}")))
        .and(header("if-match", "\"srv\""))
        .respond_with(
            ResponseTemplate::new(202)
                .set_body_string(current.to_string())
                .insert_header("etag", "\"new\""),
        )
        .mount(&server)
        .await;
    let local = statistics(serde_json::json!({"time": {"wall": {"total": 5, "waiting": -1}}}));

    let mut synced = None;
    let log = crate::log_capture::capture_events_async(async {
        synced = sync_statistics(&client(&server, store_file), RRID, local)
            .await
            .unwrap();
    })
    .await;
    let synced = synced.expect("a section to write");

    assert_eq!(
        log.lines()
            .filter(|line| line.starts_with(" message=statistics:"))
            .collect::<Vec<_>>(),
        [
            " message=statistics: left out a part of the merged section \
          pointer=/statistics/time/wall/waiting \
          reason=not a finite, non-negative number of seconds"
        ]
    );
    let sent = sent_documents(&server).await;
    assert_eq!(sent[0]["comment"], serde_json::json!("stored"));
    assert_eq!(
        sent[0]["statistics"],
        serde_json::json!({"time": {"wall": {"total": 5.0, "active": 3}}})
    );
    let mut stale = base_with_document("\"old\"");
    assert!(stale.adopt_synced(&synced).is_none());
    assert_eq!(stale.document_etag.as_deref(), Some("\"old\""));
    let mut loaded = base_with_document("\"srv\"");
    assert!(matches!(loaded.adopt_synced(&synced), Some(None)));
    assert_eq!(loaded.document_etag.as_deref(), Some("\"new\""));
    assert!(loaded.statistics.is_some());
}

/// The dropped statistics parts are those of the copy last adopted, at a
/// load, a refresh, a commit or a sync. Mutations caught: the list not kept,
/// carried over to a later copy (appended to, or not reset by the commit or
/// the sync), adopted from a stale sync, or kept without a document.
#[tokio::test]
async fn the_dropped_statistics_parts_follow_the_adopted_copy() {
    let with = |section: Option<serde_json::Value>| {
        let mut body = serde_json::to_value(minimal_document(RRID)).unwrap();
        if let Some(section) = section {
            body["statistics"] = section;
        }
        body.to_string()
    };
    let malformed = with(Some(
        serde_json::json!({"time": {"wall": {"total": -1, "active": 3}}}),
    ));
    let readable = with(Some(serde_json::json!({"time": {"wall": {"active": 3}}})));
    let dropped = |base: &TestReportBase| -> Vec<(String, String)> {
        base.statistics_dropped
            .iter()
            .map(|d| (d.pointer.clone(), d.reason.clone()))
            .collect()
    };
    let total = [(
        "/statistics/time/wall/total".to_owned(),
        "not a finite, non-negative number of seconds".to_owned(),
    )];

    let mut base = base_with_document("\"srv\"");
    base.adopt_unmodelled(&malformed);
    assert_eq!(dropped(&base), total);
    base.adopt_unmodelled(&malformed);
    assert_eq!(dropped(&base), total, "a second read replaces the first");
    base.adopt_unmodelled(&readable);
    assert_eq!(dropped(&base), []);
    base.adopt_unmodelled(&malformed);
    base.adopt_unmodelled(&with(None));
    assert_eq!(dropped(&base), []);

    let synced = |based_on: &str| Synced {
        based_on: based_on.to_owned(),
        etag: Some("\"srv\"".to_owned()),
        raw: readable.clone(),
    };
    base.adopt_unmodelled(&malformed);
    assert!(base.adopt_synced(&synced("\"other\"")).is_none());
    assert_eq!(dropped(&base), total);
    assert!(base.adopt_synced(&synced("\"srv\"")).is_some());
    assert_eq!(dropped(&base), []);

    let server = MockServer::start().await;
    let (_dir, store_file) = store_path();
    mount_auth_success(&server).await;
    Mock::given(method("PUT"))
        .and(path(format!("/reports/{RRID}")))
        .respond_with(ResponseTemplate::new(202).set_body_string(readable.clone()))
        .mount(&server)
        .await;
    base.adopt_unmodelled(&malformed);
    upload_current(&mut base, &client(&server, store_file), Vec::new())
        .await
        .expect("the commit stores the document");
    assert_eq!(dropped(&base), []);

    let mut bare = TestReportBase::new(Config::default());
    bare.adopt_unmodelled(&malformed);
    assert_eq!(dropped(&bare), []);

    base.adopt_unmodelled("not json");
    assert_eq!(
        dropped(&base),
        [(
            "/statistics".to_owned(),
            "not JSON mtui can read".to_owned()
        )]
    );
}
