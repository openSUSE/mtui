//! Integration test for the `published_*` tools: TeReGen's copy of a report,
//! read by RRID with nothing loaded, against a `wiremock` TeReGen.

#![cfg(feature = "mcp")]

use std::sync::Arc;

use mtui_config::Config;
use mtui_mcp::{
    McpCommandError, McpSession, dispatch_document_tool, dispatch_document_tool_cancellable,
};
use mtui_testreport::{ObsReport, TestReport};
use mtui_types::RequestReviewID;
use mtui_types::fixtures::{MAINTENANCE_OBS, PI, SLFO_GITEA};
use mtui_types::report_document::{ReportDocument, Section};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const CLASSIC: &str = "SUSE:Maintenance:46455:423390";
const LOADED: &str = "SUSE:Maintenance:1:1";

fn session_for(server: &MockServer) -> Arc<McpSession> {
    session_with(server, |_| {})
}

fn session_with(server: &MockServer, tune: impl FnOnce(&mut Config)) -> Arc<McpSession> {
    let mut config = Config::default();
    config.teregen_api_v2 = server.uri();
    tune(&mut config);
    McpSession::new(config)
}

async fn try_call(
    session: &McpSession,
    name: &str,
    kwargs: Value,
) -> Result<Value, McpCommandError> {
    let map: Map<String, Value> = kwargs.as_object().cloned().unwrap_or_default();
    dispatch_document_tool(session, name, &map, None).await
}

async fn call(session: &McpSession, name: &str, kwargs: Value) -> Value {
    try_call(session, name, kwargs)
        .await
        .unwrap_or_else(|e| panic!("{name} failed: {e:?}"))
}

async fn refusal(session: &McpSession, name: &str, kwargs: Value) -> String {
    match try_call(session, name, kwargs).await {
        Ok(v) => panic!("{name} should have failed, got {v}"),
        Err(e) => e.stderr,
    }
}

async fn serve(server: &MockServer, url: &str, response: ResponseTemplate) {
    Mock::given(method("GET"))
        .and(path(url))
        .respond_with(response)
        .mount(server)
        .await;
}

async fn serve_document(server: &MockServer, raw: &str) -> String {
    let id = id_of(raw);
    serve(
        server,
        &format!("/reports/{id}"),
        ResponseTemplate::new(200).set_body_string(raw),
    )
    .await;
    id
}

fn id_of(raw: &str) -> String {
    serde_json::from_str::<Value>(raw).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// Every request was an anonymous `GET`; returns how many there were.
async fn only_anonymous_gets(server: &MockServer) -> usize {
    let requests = server.received_requests().await.unwrap();
    for r in &requests {
        assert_eq!(r.method.as_str(), "GET", "{}", r.url);
        assert!(!r.headers.contains_key("authorization"), "{}", r.url);
    }
    requests.len()
}

/// A CA bundle whose file is deleted after the session built its client, so any
/// client rebuilt from the config cannot be built.
async fn session_with_deleted_bundle(server: &MockServer) -> Arc<McpSession> {
    let dir = tempfile::tempdir().unwrap();
    let bundle = dir.path().join("empty-ca.pem");
    std::fs::write(&bundle, "no certificates in here\n").unwrap();
    let session = session_with(server, |c| {
        c.ssl_verify = mtui_config::SslVerify::CaBundle(bundle.clone());
    });
    session
        .session()
        .lock()
        .await
        .http_client()
        .expect("premise: a bundle without certificates builds a client");
    drop(dir);
    assert!(!bundle.exists(), "premise: the bundle is gone");
    session
}

// ---- published_report ---------------------------------------------------- //

/// One fixture per workflow: classic OBS, SLFO on Gitea, and a PI.
#[tokio::test]
async fn the_section_list_of_each_workflow_matches_the_document() {
    for raw in [MAINTENANCE_OBS, SLFO_GITEA, PI] {
        let server = MockServer::start().await;
        let id = serve_document(&server, raw).await;
        let session = session_for(&server);
        let doc: ReportDocument = raw.parse().unwrap();

        let out = call(&session, "published_report", json!({"rrid": id})).await;

        assert_eq!(out["published"], true, "{id}");
        assert_eq!(out["rrid"], id);
        assert_eq!(out["id"], id);
        assert_eq!(out["kind"], json!(doc.kind), "{id}");
        assert_eq!(out["workflow"], json!(doc.workflow), "{id}");
        assert_eq!(out["sections"], json!(doc.section_summaries()), "{id}");
        let completeness = doc.completeness();
        assert_eq!(out["complete"], completeness.complete, "{id}");
        assert_eq!(out["unfilled"], json!(completeness.unfilled), "{id}");
        assert!(!out["sections"].as_array().unwrap().is_empty(), "{id}");
    }
}

#[tokio::test]
async fn published_report_uses_the_session_client() {
    let server = MockServer::start().await;
    let id = serve_document(&server, PI).await;
    let session = session_with_deleted_bundle(&server).await;

    let out = call(&session, "published_report", json!({"rrid": id})).await;

    assert_eq!(out["published"], true);
}

#[tokio::test]
async fn one_section_reads_as_its_json() {
    for (raw, section) in [
        (MAINTENANCE_OBS, Section::Issues),
        (SLFO_GITEA, Section::Update),
        (PI, Section::Testing),
    ] {
        let server = MockServer::start().await;
        let id = serve_document(&server, raw).await;
        let session = session_for(&server);
        let doc: ReportDocument = raw.parse().unwrap();

        let out = call(
            &session,
            "published_report",
            json!({"rrid": id, "section": section.as_str()}),
        )
        .await;

        assert_eq!(out["section"], section.as_str());
        assert_eq!(out["data"], doc.section(section).unwrap(), "{id}");
        assert_ne!(out["data"], Value::Null, "{id}");
    }
}

#[tokio::test]
async fn a_section_the_report_lacks_is_refused() {
    let server = MockServer::start().await;
    let id = serve_document(&server, PI).await;
    let doc: ReportDocument = PI.parse().unwrap();
    assert!(doc.section(Section::Review).is_none(), "fixture premise");

    let msg = refusal(
        &for_server(&server),
        "published_report",
        json!({"rrid": id, "section": "review"}),
    )
    .await;
    assert!(msg.contains("section review is not present"), "{msg}");
}

fn for_server(server: &MockServer) -> Arc<McpSession> {
    session_for(server)
}

/// A short spelling reads the canonical id.
#[tokio::test]
async fn the_short_rrid_spelling_reads_the_canonical_id() {
    let server = MockServer::start().await;
    serve_document(&server, MAINTENANCE_OBS).await;

    let out = call(
        &for_server(&server),
        "published_report",
        json!({"rrid": "S:M:46455:423390"}),
    )
    .await;
    assert_eq!(out["rrid"], CLASSIC);
    assert_eq!(out["published"], true);
}

#[tokio::test]
async fn a_404_on_the_document_is_no_report_published() {
    let server = MockServer::start().await;
    serve(
        &server,
        &format!("/reports/{CLASSIC}"),
        ResponseTemplate::new(404).set_body_json(json!({"error": "not found"})),
    )
    .await;

    let out = call(
        &for_server(&server),
        "published_report",
        json!({"rrid": CLASSIC}),
    )
    .await;
    assert_eq!(
        out,
        json!({
            "rrid": CLASSIC,
            "source": "published",
            "published": false,
            "message": format!("No report is published for {CLASSIC}"),
        })
    );
}

/// Every failure but the 404 is an error naming its cause, never an empty or
/// unpublished report.
#[tokio::test]
async fn every_other_document_failure_is_an_error() {
    let other_id = MAINTENANCE_OBS.replace(CLASSIC, "SUSE:Maintenance:9:9");
    let future_schema = MAINTENANCE_OBS.replacen("\"1.0\"", "\"9.9\"", 1);
    assert_ne!(future_schema, MAINTENANCE_OBS, "fixture premise");
    let cases: Vec<(ResponseTemplate, &str)> = vec![
        (
            ResponseTemplate::new(503).set_body_json(json!({"error": "generating"})),
            "still generating",
        ),
        (
            ResponseTemplate::new(503).set_body_json(json!({"error": "busy"})),
            "committing an earlier upload",
        ),
        (ResponseTemplate::new(409), "stale"),
        (
            ResponseTemplate::new(400).set_body_json(json!({"error": "invalid id"})),
            "rejects the id",
        ),
        (ResponseTemplate::new(500), "failed to read the report"),
        (
            ResponseTemplate::new(200).set_body_string("not json"),
            "not a report document this mtui reads",
        ),
        (
            ResponseTemplate::new(200).set_body_string(future_schema),
            "unsupported schema_version \"9.9\"",
        ),
        (
            ResponseTemplate::new(200).set_body_string(other_id),
            "with the report of SUSE:Maintenance:9:9",
        ),
    ];
    for (response, expect) in cases {
        let server = MockServer::start().await;
        serve(&server, &format!("/reports/{CLASSIC}"), response).await;

        let msg = refusal(
            &for_server(&server),
            "published_report",
            json!({"rrid": CLASSIC}),
        )
        .await;
        assert!(msg.contains(expect), "expected {expect:?} in {msg:?}");
    }
}

/// A body that is not JSON is told apart from a document of a schema this
/// mtui does not read: each names its own cause.
#[tokio::test]
async fn a_non_json_body_and_a_future_schema_fail_for_their_own_reasons() {
    let server = MockServer::start().await;
    serve(
        &server,
        &format!("/reports/{CLASSIC}"),
        ResponseTemplate::new(200).set_body_string("not json"),
    )
    .await;
    let msg = refusal(
        &for_server(&server),
        "published_report",
        json!({"rrid": CLASSIC}),
    )
    .await;
    assert!(msg.contains("not a report document"), "{msg}");
    assert!(!msg.contains("schema_version"), "{msg}");
}

/// A TeReGen that cannot be reached is an error for every tool, never an
/// empty or unpublished answer.
#[tokio::test]
async fn an_unreachable_teregen_is_an_error() {
    let mut config = Config::default();
    config.teregen_api_v2 = "http://127.0.0.1:1".to_owned();
    let session = McpSession::new(config);
    for (tool, what) in [
        ("published_report", "failed to read the report"),
        ("published_files", "failed to read the file listing"),
        ("published_file_read", "failed to read the file listing"),
    ] {
        let mut kwargs = json!({"rrid": CLASSIC});
        if tool == "published_file_read" {
            kwargs["path"] = json!("checkers.log");
        }
        let msg = refusal(&session, tool, kwargs).await;
        assert!(msg.contains(what), "{tool}: {msg}");
    }
}

/// TeReGen's rejection text reaches the result as one line, free of terminal
/// controls.
#[tokio::test]
async fn teregens_rejection_text_is_one_sanitised_line() {
    let server = MockServer::start().await;
    serve(
        &server,
        &format!("/reports/{CLASSIC}"),
        ResponseTemplate::new(400).set_body_json(json!({"error": "bad\nid\u{1b}[31m red\ttab"})),
    )
    .await;

    let msg = refusal(
        &for_server(&server),
        "published_report",
        json!({"rrid": CLASSIC}),
    )
    .await;
    assert!(msg.contains("bad id"), "{msg:?}");
    assert!(!msg.contains('\n') && !msg.contains('\t'), "{msg:?}");
    assert!(!msg.contains('\u{1b}'), "{msg:?}");
}

/// A malformed id, or one that would add a URL segment, a query or a fragment,
/// is refused before any request.
#[tokio::test]
async fn an_invalid_rrid_is_refused_before_any_request() {
    for bad in [
        "nonsense",
        "SUSE:Maintenance:1/../../x:2",
        "SUSE:Maintenance:1?x=1:2",
        "SUSE:Maintenance:1#x:2",
    ] {
        for tool in ["published_report", "published_files", "published_file_read"] {
            let server = MockServer::start().await;
            let mut kwargs = json!({"rrid": bad});
            if tool == "published_file_read" {
                kwargs["path"] = json!("checkers.log");
            }
            let msg = refusal(&for_server(&server), tool, kwargs).await;
            assert!(msg.contains("invalid rrid"), "{tool} {bad}: {msg}");
            assert_eq!(only_anonymous_gets(&server).await, 0, "{tool} {bad}");
        }
    }
}

/// The parse error quotes the offending component whole; the refusal cuts it.
#[tokio::test]
async fn an_invalid_rrid_refusal_is_cleaned_and_bounded() {
    let long = "y".repeat(5000);
    for bad in [
        format!("a\u{1b}[31mb\nFORGED{long}"),
        format!("SUSE:{long}:1:1"),
        format!("SUSE:Maintenance:1:{long}"),
    ] {
        for tool in ["published_report", "published_files", "published_file_read"] {
            let server = MockServer::start().await;
            let mut kwargs = json!({"rrid": bad});
            if tool == "published_file_read" {
                kwargs["path"] = json!("checkers.log");
            }
            let msg = refusal(&for_server(&server), tool, kwargs).await;
            assert!(msg.starts_with("invalid rrid "), "{tool}: {msg}");
            assert!(
                !msg.contains('\u{1b}') && !msg.contains('\n'),
                "{tool}: {msg:?}"
            );
            assert!(msg.len() < 1000, "{tool}: unbounded, {} bytes", msg.len());
        }
    }
}

#[tokio::test]
async fn rrid_is_required() {
    let server = MockServer::start().await;
    for tool in ["published_report", "published_files", "published_file_read"] {
        let msg = refusal(&for_server(&server), tool, json!({})).await;
        assert!(msg.contains("`rrid` is required"), "{tool}: {msg}");
    }
}

/// Reading another update's published copy leaves the loaded one, the active
/// pointer and the registry exactly as they were, and sends only anonymous
/// GETs.
#[tokio::test]
async fn the_loaded_session_is_untouched_and_only_gets_are_sent() {
    let server = MockServer::start().await;
    let id = serve_document(&server, SLFO_GITEA).await;
    serve(
        &server,
        &format!("/reports/{id}/artifacts"),
        ResponseTemplate::new(200).set_body_json(json!({"id": id, "artifacts": [
            {"name": "checkers.log", "size": 3, "at": 1, "origin": "uploaded", "dir": "uploads"},
        ]})),
    )
    .await;
    serve(
        &server,
        &format!("/reports/{id}/artifacts/uploads/checkers.log"),
        ResponseTemplate::new(200).set_body_string("ok\n"),
    )
    .await;
    let session = for_server(&server);
    let loaded_doc = {
        let mut guard = session.session().lock().await;
        let mut report = ObsReport::new(guard.config.clone());
        report.base_mut().rrid = Some(RequestReviewID::parse(LOADED).unwrap());
        report.base_mut().document = Some(MAINTENANCE_OBS.parse::<ReportDocument>().unwrap());
        guard.templates.add(Box::new(report));
        guard.templates.set_active(LOADED);
        serde_json::to_string(
            &guard
                .with_report(LOADED, |r| r.base().document.clone())
                .unwrap(),
        )
        .unwrap()
    };

    call(&session, "published_report", json!({"rrid": id})).await;
    call(&session, "published_files", json!({"rrid": id})).await;
    call(
        &session,
        "published_file_read",
        json!({"rrid": id, "path": "checkers.log"}),
    )
    .await;

    let guard = session.session().lock().await;
    assert_eq!(guard.templates.rrids(), [LOADED]);
    assert_eq!(guard.templates.active_rrid(), Some(LOADED));
    let after = guard
        .with_report(LOADED, |r| {
            (
                serde_json::to_string(&r.base().document).unwrap(),
                r.base().document_dirty,
            )
        })
        .unwrap();
    assert_eq!(after, (loaded_doc, false));
    drop(guard);
    assert_eq!(only_anonymous_gets(&server).await, 4);
}

// ---- published_files ----------------------------------------------------- //

fn artifact(name: &str, origin: &str, dir: Option<&str>) -> Value {
    let mut v = json!({"name": name, "size": 3, "at": 1_700_000_000, "origin": origin});
    if let Some(dir) = dir {
        v["dir"] = json!(dir);
    }
    v
}

async fn serve_listing(server: &MockServer, id: &str, artifacts: Vec<Value>) {
    serve(
        server,
        &format!("/reports/{id}/artifacts"),
        ResponseTemplate::new(200).set_body_json(json!({"id": id, "artifacts": artifacts})),
    )
    .await;
}

#[tokio::test]
async fn the_listing_names_the_path_each_file_is_read_from() {
    let server = MockServer::start().await;
    serve_listing(
        &server,
        CLASSIC,
        vec![
            artifact("h1.log", "pipeline", Some("install_logs")),
            artifact("h1.log", "uploaded", Some("uploads")),
            artifact("rpmlint.log", "pipeline", Some("build_checks")),
            artifact("checkers.log", "uploaded", Some("uploads")),
            artifact("old.log", "pipeline", None),
            artifact("..", "uploaded", Some("uploads")),
        ],
    )
    .await;

    let out = call(
        &for_server(&server),
        "published_files",
        json!({"rrid": CLASSIC}),
    )
    .await;

    assert_eq!(out["count"], 6);
    let rows: Vec<(String, Value, Value)> = out["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            (
                f["name"].as_str().unwrap().to_owned(),
                f["dir"].clone(),
                f["path"].clone(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            ("h1.log".to_owned(), json!("install_logs"), Value::Null),
            // `results/` is the first report path that reads from `uploads`.
            (
                "h1.log".to_owned(),
                json!("uploads"),
                json!("results/h1.log")
            ),
            (
                "rpmlint.log".to_owned(),
                json!("build_checks"),
                json!("build_checks/rpmlint.log")
            ),
            (
                "checkers.log".to_owned(),
                json!("uploads"),
                json!("checkers.log")
            ),
            ("old.log".to_owned(), Value::Null, Value::Null),
            ("..".to_owned(), json!("uploads"), Value::Null),
        ]
    );
}

/// A packed log is listed with its encoding and read decoded by its plain
/// name. Mutation caught: no marker in published_files, or no plain-name
/// fallback.
#[tokio::test]
async fn a_packed_log_is_marked_and_read_by_its_plain_name() {
    let server = MockServer::start().await;
    serve_listing(
        &server,
        CLASSIC,
        vec![
            artifact("h1.log", "pipeline", Some("install_logs")),
            artifact("h1.log.gz", "uploaded", Some("uploads")),
        ],
    )
    .await;
    let text = "LC_ALL=C zypper -n in foo\ndone\n";
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    std::io::Write::write_all(&mut enc, text.as_bytes()).unwrap();
    serve(
        &server,
        &format!("/reports/{CLASSIC}/artifacts/uploads/h1.log.gz"),
        ResponseTemplate::new(200).set_body_bytes(enc.finish().unwrap()),
    )
    .await;
    let session = for_server(&server);

    let out = call(&session, "published_files", json!({"rrid": CLASSIC})).await;
    assert!(out["files"][0].get("encoding").is_none(), "{out}");
    assert_eq!(out["files"][1]["encoding"], "gzip");

    let read = call(
        &session,
        "published_file_read",
        json!({"rrid": CLASSIC, "path": "install_logs/h1.log"}),
    )
    .await;
    assert_eq!(read["content"], text);
    assert_eq!(read["dir"], "uploads");
}

#[tokio::test]
async fn an_empty_listing_is_an_empty_list() {
    let server = MockServer::start().await;
    serve_listing(&server, CLASSIC, vec![]).await;

    let out = call(
        &for_server(&server),
        "published_files",
        json!({"rrid": CLASSIC}),
    )
    .await;
    assert_eq!(
        out,
        json!({"rrid": CLASSIC, "source": "published", "count": 0, "files": []})
    );
}

/// A failed listing is an error, never an empty one.
#[tokio::test]
async fn a_failed_listing_is_an_error() {
    for (status, expect) in [
        (404, "answered not found for the file listing"),
        (503, "still generating"),
        (500, "failed to read the file listing"),
    ] {
        let server = MockServer::start().await;
        serve(
            &server,
            &format!("/reports/{CLASSIC}/artifacts"),
            ResponseTemplate::new(status).set_body_json(json!({"error": "x"})),
        )
        .await;

        let msg = refusal(
            &for_server(&server),
            "published_files",
            json!({"rrid": CLASSIC}),
        )
        .await;
        assert!(msg.contains(expect), "{status}: {msg}");
    }
}

// ---- published_file_read ------------------------------------------------- //

async fn serve_file(server: &MockServer, dir: &str, name: &str, response: ResponseTemplate) {
    Mock::given(method("GET"))
        .and(path(format!("/reports/{CLASSIC}/artifacts/{dir}/{name}")))
        .respond_with(response)
        .expect(1)
        .mount(server)
        .await;
}

#[tokio::test]
async fn a_listed_file_is_read_from_its_preferred_directory() {
    let server = MockServer::start().await;
    serve_listing(
        &server,
        CLASSIC,
        vec![
            artifact("h1.log", "pipeline", Some("install_logs")),
            artifact("h1.log", "uploaded", Some("uploads")),
        ],
    )
    .await;
    serve_file(
        &server,
        "uploads",
        "h1.log",
        ResponseTemplate::new(200).set_body_string("one\ntwo\nthree\n"),
    )
    .await;

    let out = call(
        &for_server(&server),
        "published_file_read",
        json!({"rrid": CLASSIC, "path": "install_logs/h1.log"}),
    )
    .await;
    assert_eq!(
        out,
        json!({
            "rrid": CLASSIC,
            "source": "published",
            "path": "install_logs/h1.log",
            "dir": "uploads",
            "total_lines": 3,
            "content": "one\ntwo\nthree\n",
        })
    );
}

#[tokio::test]
async fn a_file_read_pages_by_line_window() {
    let server = MockServer::start().await;
    serve_listing(
        &server,
        CLASSIC,
        vec![artifact("rpmlint.log", "pipeline", Some("build_checks"))],
    )
    .await;
    serve_file(
        &server,
        "build_checks",
        "rpmlint.log",
        ResponseTemplate::new(200).set_body_string("a\nb\nc\nd\n"),
    )
    .await;

    let out = call(
        &for_server(&server),
        "published_file_read",
        json!({"rrid": CLASSIC, "path": "build_checks/rpmlint.log", "offset": 2, "limit": 2}),
    )
    .await;
    assert_eq!(out["content"], "b\nc\n");
    assert_eq!(out["total_lines"], 4);
    assert_eq!(out["offset"], 2);
    assert_eq!(out["returned_lines"], 2);
}

/// Path shapes outside the report files are refused before any request.
#[tokio::test]
async fn a_path_outside_the_report_files_is_refused_before_any_request() {
    for bad in [
        "../checkers.log",
        "/etc/passwd",
        "install_logs/../../etc/passwd",
        "install_logs/..",
        "install_logs/.",
        "install_logs/",
        "install_logs/a/b.log",
        "uploads/h1.log",
        "build_checks//x.log",
        "notes.txt",
        "",
    ] {
        let server = MockServer::start().await;
        let msg = refusal(
            &for_server(&server),
            "published_file_read",
            json!({"rrid": CLASSIC, "path": bad}),
        )
        .await;
        assert!(msg.contains("is not a report file"), "{bad:?}: {msg}");
        assert_eq!(only_anonymous_gets(&server).await, 0, "{bad:?}");
    }
}

/// Only a name the listing holds is fetched: a plausible path the server does
/// not list costs one listing and no file request.
#[tokio::test]
async fn a_name_the_listing_does_not_hold_is_refused_without_fetching_it() {
    let server = MockServer::start().await;
    serve_listing(
        &server,
        CLASSIC,
        vec![
            artifact("h1.log", "uploaded", Some("uploads")),
            artifact("rpmlint.log", "pipeline", Some("build_checks")),
        ],
    )
    .await;

    for missing in ["install_logs/h2.log", "build_checks/h1.log", "checkers.log"] {
        let msg = refusal(
            &for_server(&server),
            "published_file_read",
            json!({"rrid": CLASSIC, "path": missing}),
        )
        .await;
        assert!(msg.contains("lists no file"), "{missing}: {msg}");
    }
    let long = format!("install_logs/{}.log", "x".repeat(5000));
    let msg = refusal(
        &for_server(&server),
        "published_file_read",
        json!({"rrid": CLASSIC, "path": long}),
    )
    .await;
    assert!(msg.contains("lists no file install_logs/x"), "{msg}");
    assert!(msg.contains(mtui_types::sanitize::TRUNCATION_MARK), "{msg}");
    assert!(msg.len() < 300, "{}", msg.len());
    let requests = server.received_requests().await.unwrap();
    assert!(
        requests
            .iter()
            .all(|r| r.url.path().ends_with("/artifacts")),
        "{:?}",
        requests.iter().map(|r| r.url.path()).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn a_file_listed_without_a_directory_is_refused() {
    let server = MockServer::start().await;
    serve_listing(&server, CLASSIC, vec![artifact("h1.log", "pipeline", None)]).await;

    let msg = refusal(
        &for_server(&server),
        "published_file_read",
        json!({"rrid": CLASSIC, "path": "install_logs/h1.log"}),
    )
    .await;
    assert!(msg.contains("listed without a directory"), "{msg}");
}

/// The read asks for one byte past the input cap and says where it stopped.
#[tokio::test]
async fn a_file_read_is_bounded_by_the_input_cap() {
    let server = MockServer::start().await;
    serve_listing(
        &server,
        CLASSIC,
        vec![artifact("h1.log", "uploaded", Some("uploads"))],
    )
    .await;
    Mock::given(method("GET"))
        .and(path(format!("/reports/{CLASSIC}/artifacts/uploads/h1.log")))
        .and(wiremock::matchers::header("range", "bytes=0-8"))
        .respond_with(ResponseTemplate::new(206).set_body_string("0123456789"))
        .expect(1)
        .mount(&server)
        .await;
    let session = session_with(&server, |c| c.mcp_max_input_bytes = 8);

    let out = call(
        &session,
        "published_file_read",
        json!({"rrid": CLASSIC, "path": "install_logs/h1.log"}),
    )
    .await;
    let content = out["content"].as_str().unwrap();
    assert!(
        content.starts_with("01234567\n…[source read stopped at 8 bytes"),
        "{content}"
    );
}

/// The returned text is bounded by the output cap.
#[tokio::test]
async fn a_file_read_is_bounded_by_the_output_cap() {
    let server = MockServer::start().await;
    serve_listing(
        &server,
        CLASSIC,
        vec![artifact("h1.log", "uploaded", Some("uploads"))],
    )
    .await;
    serve_file(
        &server,
        "uploads",
        "h1.log",
        ResponseTemplate::new(200).set_body_string("x".repeat(10_000)),
    )
    .await;
    let session = session_with(&server, |c| c.mcp_max_output_bytes = 2_000);

    let out = call(
        &session,
        "published_file_read",
        json!({"rrid": CLASSIC, "path": "install_logs/h1.log"}),
    )
    .await;
    // Still the tool's own result, every field kept, not the outer wrap.
    assert!(out.get("truncated").is_none(), "{out}");
    assert_eq!(out["total_lines"], 1);
    assert_eq!(out["source"], "published");
    let content = out["content"].as_str().unwrap();
    assert!(content.starts_with("xxxx"), "{content}");
    assert!(content.contains("…[truncated"), "{content}");
    assert!(out.to_string().len() <= 2_000, "{}", out.to_string().len());
}

#[tokio::test]
async fn a_cut_listing_keeps_its_source_and_names_no_saved_copy() {
    let server = MockServer::start().await;
    let files = (0..40)
        .map(|i| artifact(&format!("host-{i}.log"), "uploaded", Some("uploads")))
        .collect();
    serve_listing(&server, CLASSIC, files).await;
    let session = session_with(&server, |c| c.mcp_max_output_bytes = 300);

    let out = call(&session, "published_files", json!({"rrid": CLASSIC})).await;

    assert_eq!(out["truncated"], true, "{out}");
    assert_eq!(out["source"], "published", "{out}");
    let content = out["content"].as_str().unwrap();
    assert!(content.contains("…[truncated"), "{content}");
    assert!(!content.contains("uncommitted"), "{content}");
}

#[tokio::test]
async fn an_empty_file_says_it_is_empty() {
    for response in [
        ResponseTemplate::new(200).set_body_string(""),
        ResponseTemplate::new(416),
    ] {
        let server = MockServer::start().await;
        serve_listing(
            &server,
            CLASSIC,
            vec![artifact("checkers.log", "uploaded", Some("uploads"))],
        )
        .await;
        serve_file(&server, "uploads", "checkers.log", response).await;

        let out = call(
            &for_server(&server),
            "published_file_read",
            json!({"rrid": CLASSIC, "path": "checkers.log"}),
        )
        .await;
        assert_eq!(out["total_lines"], 0);
        assert_eq!(out["empty"], true);
        assert_eq!(out["message"], "checkers.log is empty");
        assert_eq!(out["content"], "");
    }
}

/// Bytes are decoded as `report_file_read` decodes them; a NUL is text.
#[tokio::test]
async fn a_file_with_nul_bytes_is_decoded_like_report_file_read() {
    let server = MockServer::start().await;
    serve_listing(
        &server,
        CLASSIC,
        vec![artifact("core.bin", "uploaded", Some("uploads"))],
    )
    .await;
    serve(
        &server,
        &format!("/reports/{CLASSIC}/artifacts/uploads/core.bin"),
        ResponseTemplate::new(200).set_body_bytes(vec![0x7f, b'E', 0, 0xff, b'\n', b'x']),
    )
    .await;

    let out = call(
        &for_server(&server),
        "published_file_read",
        json!({"rrid": CLASSIC, "path": "results/core.bin", "offset": 2}),
    )
    .await;
    assert_eq!(out["total_lines"], 2);
    assert_eq!(out["content"], "x");
    assert!(out.get("binary").is_none(), "{out}");

    let whole = call(
        &for_server(&server),
        "published_file_read",
        json!({"rrid": CLASSIC, "path": "results/core.bin"}),
    )
    .await;
    assert_eq!(whole["content"], "\u{7f}E\u{0}\u{fffd}\nx");
}

/// Short server strings come back as one printable line; a name that changes
/// under that gets no `path`. File content is returned as stored.
#[tokio::test]
async fn server_strings_are_one_line_and_content_is_verbatim() {
    let server = MockServer::start().await;
    serve_listing(
        &server,
        CLASSIC,
        vec![
            artifact("bad\u{1b}[31m\nname.log", "uploaded", Some("uploads")),
            artifact("h1.log", "uploaded", Some("up\u{1b}[2Jloads")),
            artifact("h1.log", "uploaded", Some("uploads")),
        ],
    )
    .await;
    serve_file(
        &server,
        "uploads",
        "h1.log",
        ResponseTemplate::new(200).set_body_string("red \u{1b}[31mtext\n"),
    )
    .await;
    let session = for_server(&server);

    let out = call(&session, "published_files", json!({"rrid": CLASSIC})).await;
    let files = out["files"].as_array().unwrap();
    let name = files[0]["name"].as_str().unwrap();
    assert!(!name.contains('\u{1b}') && !name.contains('\n'), "{name:?}");
    assert!(name.starts_with("bad"), "{name:?}");
    assert_eq!(files[0]["path"], Value::Null);
    let dir = files[1]["dir"].as_str().unwrap();
    assert!(!dir.contains('\u{1b}'), "{dir:?}");

    let read = call(
        &session,
        "published_file_read",
        json!({"rrid": CLASSIC, "path": "install_logs/h1.log"}),
    )
    .await;
    assert_eq!(read["content"], "red \u{1b}[31mtext\n");
}

#[tokio::test]
async fn a_failed_file_read_is_an_error() {
    for (status, expect) in [
        (503, "still generating"),
        (404, "answered not found for install_logs/h1.log"),
        (500, "failed to read install_logs/h1.log"),
    ] {
        let server = MockServer::start().await;
        serve_listing(
            &server,
            CLASSIC,
            vec![artifact("h1.log", "uploaded", Some("uploads"))],
        )
        .await;
        serve_file(
            &server,
            "uploads",
            "h1.log",
            ResponseTemplate::new(status).set_body_json(json!({"error": "x"})),
        )
        .await;

        let msg = refusal(
            &for_server(&server),
            "published_file_read",
            json!({"rrid": CLASSIC, "path": "install_logs/h1.log"}),
        )
        .await;
        assert!(msg.contains(expect), "{status}: {msg}");
    }
}

#[tokio::test]
async fn unknown_arguments_are_refused() {
    let server = MockServer::start().await;
    let msg = refusal(
        &for_server(&server),
        "published_report",
        json!({"rrid": CLASSIC, "template": LOADED}),
    )
    .await;
    assert!(msg.contains("unknown argument(s): template"), "{msg}");
    assert_eq!(only_anonymous_gets(&server).await, 0);
}

// ---- cancellation and the local copy ------------------------------------- //

async fn call_with_cancel(
    session: &McpSession,
    name: &str,
    kwargs: Value,
    cancel: &CancellationToken,
) -> Result<Value, McpCommandError> {
    let map: Map<String, Value> = kwargs.as_object().cloned().unwrap_or_default();
    dispatch_document_tool_cancellable(session, name, &map, None, cancel).await
}

/// A cancel that fired before the call starts no request.
#[tokio::test]
async fn a_cancelled_call_sends_no_request() {
    for tool in ["published_report", "published_files", "published_file_read"] {
        let server = MockServer::start().await;
        let cancel = CancellationToken::new();
        cancel.cancel();
        let mut kwargs = json!({"rrid": CLASSIC});
        if tool == "published_file_read" {
            kwargs["path"] = json!("checkers.log");
        }
        let err = call_with_cancel(&for_server(&server), tool, kwargs, &cancel)
            .await
            .unwrap_err();
        assert!(
            err.stderr.starts_with("cancelled before reading"),
            "{tool}: {}",
            err.stderr
        );
        assert_eq!(only_anonymous_gets(&server).await, 0, "{tool}");
    }
}

/// A cancel during the listing stops the call there: the file is never
/// fetched. The outer timeout is the assertion that the wait observed it.
#[tokio::test]
async fn a_cancel_during_the_listing_stops_before_the_file_read() {
    let server = MockServer::start().await;
    serve(
        &server,
        &format!("/reports/{CLASSIC}/artifacts"),
        ResponseTemplate::new(200)
            .set_body_json(json!({"id": CLASSIC, "artifacts": [
                artifact("checkers.log", "uploaded", Some("uploads")),
            ]}))
            .set_delay(std::time::Duration::from_secs(5)),
    )
    .await;
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        trigger.cancel();
    });

    let err = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        call_with_cancel(
            &for_server(&server),
            "published_file_read",
            json!({"rrid": CLASSIC, "path": "checkers.log"}),
            &cancel,
        ),
    )
    .await
    .expect("the wait must observe the cancel")
    .unwrap_err();
    assert!(
        err.stderr
            .contains("cancelled before reading the file listing"),
        "{}",
        err.stderr
    );
    let requests = server.received_requests().await.unwrap();
    assert!(
        requests
            .iter()
            .all(|r| r.url.path().ends_with("/artifacts")),
        "no file request"
    );
}

/// Loads `rrid` into `session` with `MAINTENANCE_OBS` as its document.
async fn load(session: &McpSession, rrid: &str, dirty: bool) {
    let mut guard = session.session().lock().await;
    let mut report = ObsReport::new(guard.config.clone());
    report.base_mut().rrid = Some(RequestReviewID::parse(rrid).unwrap());
    report.base_mut().document = Some(MAINTENANCE_OBS.parse::<ReportDocument>().unwrap());
    report.base_mut().document_dirty = dirty;
    guard.templates.add(Box::new(report));
    guard.templates.set_active(rrid);
}

/// With the same update loaded and edited locally, every result says the
/// published copy lacks those edits; a clean or different loaded update adds
/// no note.
#[tokio::test]
async fn a_dirty_local_copy_of_the_same_update_is_noted() {
    let server = MockServer::start().await;
    serve_document(&server, MAINTENANCE_OBS).await;
    serve_listing(
        &server,
        CLASSIC,
        vec![artifact("checkers.log", "uploaded", Some("uploads"))],
    )
    .await;
    serve(
        &server,
        &format!("/reports/{CLASSIC}/artifacts/uploads/checkers.log"),
        ResponseTemplate::new(200).set_body_string("ok\n"),
    )
    .await;

    let calls = [
        ("published_report", json!({"rrid": CLASSIC})),
        ("published_files", json!({"rrid": CLASSIC})),
        (
            "published_file_read",
            json!({"rrid": CLASSIC, "path": "checkers.log"}),
        ),
    ];

    let dirty = for_server(&server);
    load(&dirty, CLASSIC, true).await;
    for (tool, kwargs) in &calls {
        let out = call(&dirty, tool, kwargs.clone()).await;
        assert_eq!(out["source"], "published", "{tool}");
        let note = out["note"]
            .as_str()
            .unwrap_or_else(|| panic!("{tool}: {out}"));
        assert!(
            note.contains("unsaved report-document edits"),
            "{tool}: {note}"
        );
    }

    for (rrid, dirty) in [(CLASSIC, false), (LOADED, true)] {
        let session = for_server(&server);
        load(&session, rrid, dirty).await;
        for (tool, kwargs) in &calls {
            let out = call(&session, tool, kwargs.clone()).await;
            assert!(
                out.get("note").is_none(),
                "{rrid} dirty={dirty} {tool}: {out}"
            );
        }
    }
}

/// `offset` 0 is refused, not read: the window maths would underflow.
#[tokio::test]
async fn an_offset_of_zero_is_refused() {
    let server = MockServer::start().await;
    serve_listing(
        &server,
        CLASSIC,
        vec![artifact("checkers.log", "uploaded", Some("uploads"))],
    )
    .await;
    serve(
        &server,
        &format!("/reports/{CLASSIC}/artifacts/uploads/checkers.log"),
        ResponseTemplate::new(200).set_body_string("a\nb\n"),
    )
    .await;

    let msg = refusal(
        &for_server(&server),
        "published_file_read",
        json!({"rrid": CLASSIC, "path": "checkers.log", "offset": 0}),
    )
    .await;
    assert_eq!(msg, "offset must be >= 1 (got 0)");
}

/// With the same update loaded but its entry held by another call, whether it
/// has unsaved edits cannot be read, and the note says so.
#[tokio::test]
async fn a_busy_local_copy_of_the_same_update_is_noted_as_unknown() {
    let server = MockServer::start().await;
    serve_document(&server, MAINTENANCE_OBS).await;
    let session = for_server(&server);
    load(&session, CLASSIC, false).await;
    let handle = session
        .session()
        .lock()
        .await
        .templates
        .handle(CLASSIC)
        .expect("loaded");
    let _held = handle.try_lock_owned().expect("entry free");

    let out = call(&session, "published_report", json!({"rrid": CLASSIC})).await;
    let note = out["note"].as_str().unwrap_or_else(|| panic!("{out}"));
    assert!(note.contains("busy") && note.contains("unknown"), "{note}");
}

// ---- published_status ---------------------------------------------------- //

fn mirror_body(state: &str, etag: &str) -> Value {
    json!({
        "id": CLASSIC, "state": state, "document_etag": etag,
        "job": {"id": 9, "state": "failed", "created": "c", "finished": "f",
                "retries": 3, "attempts": 0, "result": "svn: E1\nmore\u{1b}[2J"},
        "last_failure": {"job": 9, "error": "svn: E1\tdetail", "finished": "f"},
        "last_success": {"job": 2, "finished": "s"},
        "queue": {"degraded": true},
        "new_field": 1,
    })
}

/// Mutations caught: dropping a field, passing server text through unbounded
/// (the escape and newline survive), or reading the queue flag wrongly.
#[tokio::test]
async fn published_status_returns_the_mirror_fields() {
    let server = MockServer::start().await;
    serve(
        &server,
        &format!("/reports/{CLASSIC}/mirror"),
        ResponseTemplate::new(200).set_body_json(mirror_body("failed", "e1")),
    )
    .await;

    let out = call(
        &for_server(&server),
        "published_status",
        json!({"rrid": CLASSIC}),
    )
    .await;

    assert_eq!(out["available"], true);
    assert_eq!(out["state"], "failed");
    assert_eq!(out["document_etag"], "e1");
    assert_eq!(out["job"]["id"], 9);
    assert_eq!(out["job"]["attempts"], 0);
    assert_eq!(out["job"]["result"], "svn: E1 more");
    assert_eq!(out["last_failure"]["error"], "svn: E1 detail");
    assert_eq!(out["last_success"]["job"], 2);
    assert_eq!(out["queue_degraded"], true);
    assert_eq!(out["rrid"], CLASSIC);
    assert_eq!(out["source"], "published");
    assert!(out.get("loaded_etag_matches").is_none(), "{out}");
    assert_eq!(only_anonymous_gets(&server).await, 1);
}

/// The short server fields reach the client as one line each. Mutation
/// caught: passing them through unbounded (`text.clone()`).
#[tokio::test]
async fn published_status_bounds_the_short_server_fields() {
    let server = MockServer::start().await;
    let forged = "a\u{1b}[2J\nb";
    let mut body = mirror_body("failed", forged);
    for pointer in [
        "/job/state",
        "/job/created",
        "/job/finished",
        "/last_failure/finished",
        "/last_success/finished",
    ] {
        *body.pointer_mut(pointer).unwrap() = json!(forged);
    }
    serve(
        &server,
        &format!("/reports/{CLASSIC}/mirror"),
        ResponseTemplate::new(200).set_body_json(body),
    )
    .await;

    let out = call(
        &for_server(&server),
        "published_status",
        json!({"rrid": CLASSIC}),
    )
    .await;

    for pointer in [
        "/document_etag",
        "/job/state",
        "/job/created",
        "/job/finished",
        "/last_failure/finished",
        "/last_success/finished",
    ] {
        assert_eq!(
            out.pointer(pointer),
            Some(&json!("a b")),
            "{pointer}: {out}"
        );
    }
}

/// Without `rrid` the active template is read, and its stored ETag is
/// compared. Mutation caught: comparing the ETags with their quotes.
#[tokio::test]
async fn published_status_defaults_to_the_loaded_template() {
    for (served, matches) in [("e1", true), ("e2", false)] {
        let server = MockServer::start().await;
        serve(
            &server,
            &format!("/reports/{LOADED}/mirror"),
            ResponseTemplate::new(200).set_body_json(mirror_body("published", served)),
        )
        .await;
        let session = for_server(&server);
        {
            let mut guard = session.session().lock().await;
            let mut report = ObsReport::new(guard.config.clone());
            report.base_mut().rrid = Some(RequestReviewID::parse(LOADED).unwrap());
            report.base_mut().document_etag = Some("\"e1\"".to_owned());
            guard.templates.add(Box::new(report));
            guard.templates.set_active(LOADED);
        }

        let out = call(&session, "published_status", json!({})).await;

        assert_eq!(out["rrid"], LOADED);
        assert_eq!(out["state"], "published");
        assert_eq!(out["loaded_etag_matches"], matches, "{served}");
    }
}

#[tokio::test]
async fn published_status_without_rrid_or_template_is_refused() {
    let server = MockServer::start().await;
    let msg = refusal(&for_server(&server), "published_status", json!({})).await;
    assert!(msg.contains("`rrid` is required"), "{msg}");
    assert_eq!(only_anonymous_gets(&server).await, 0);
}

/// A 404 (an older TeReGen) and a 503 are answers, not errors; a 500 is one.
#[tokio::test]
async fn published_status_404_and_503_are_unavailable() {
    for (response, said) in [
        (ResponseTemplate::new(404), "no report on disk"),
        (
            ResponseTemplate::new(503).set_body_json(json!({"error": "generating"})),
            "not available yet",
        ),
    ] {
        let server = MockServer::start().await;
        serve(&server, &format!("/reports/{CLASSIC}/mirror"), response).await;
        let out = call(
            &for_server(&server),
            "published_status",
            json!({"rrid": CLASSIC}),
        )
        .await;
        assert_eq!(out["available"], false, "{said}");
        assert!(out["message"].as_str().unwrap().contains(said), "{out}");
    }
    let server = MockServer::start().await;
    serve(
        &server,
        &format!("/reports/{CLASSIC}/mirror"),
        ResponseTemplate::new(500),
    )
    .await;
    let msg = refusal(
        &for_server(&server),
        "published_status",
        json!({"rrid": CLASSIC}),
    )
    .await;
    assert!(msg.contains("failed to read the mirror state"), "{msg}");
}

/// Like its siblings, `published_status` is a full-profile tool.
#[test]
fn published_status_is_not_in_the_core_profile() {
    assert!(!mtui_mcp::CORE.contains(&"published_status"));
    assert!(!mtui_mcp::CORE.contains(&"published_report"));
}
