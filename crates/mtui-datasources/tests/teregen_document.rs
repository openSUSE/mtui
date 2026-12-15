//! Wiremock matrix for the teregen v2 read client
//! (`mtui_datasources::teregen::document`).
//!
//! Covers every [`TeregenV2Error`] status mapping (404/409/503/400), the
//! 200+ETag / 304 conditional-GET pair, a dotted SLFO id round-tripping intact
//! through the path, invalid JSON producing a pointer, a body over the cap,
//! an unreachable base, and the #431 log-secrecy discipline (no URL reaches a
//! `tracing` event).

use mtui_config::Config;
use mtui_datasources::teregen::{ArtifactOrigin, DocumentFetch, TeregenV2, TeregenV2Error};
use mtui_datasources::{HttpClient, MAX_API_BODY, VerifyPolicy};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::log_capture::capture_logs;

/// A base URL where nothing listens, so a request fails inside `send` rather
/// than on a status.
const CLOSED_PORT: &str = "http://127.0.0.1:1";

fn client(server: &MockServer) -> TeregenV2 {
    let http = HttpClient::new(VerifyPolicy::Default(false)).unwrap();
    TeregenV2::with_client(http, &server.uri())
}

fn unreachable_client() -> TeregenV2 {
    let http = HttpClient::new(VerifyPolicy::Default(false)).unwrap();
    TeregenV2::with_client(http, CLOSED_PORT)
}

/// A minimal, schema-valid document body for `id`.
fn minimal_document(id: &str) -> String {
    format!(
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
    )
}

const RRID: &str = "SUSE:Maintenance:1:2";

#[tokio::test]
async fn fresh_200_carries_the_document_and_etag() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/reports/{RRID}")))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(minimal_document(RRID))
                .insert_header("etag", "\"abc123\""),
        )
        .mount(&server)
        .await;

    let fetch = client(&server).fetch_document(RRID, None).await.unwrap();
    let DocumentFetch::Fresh {
        document,
        raw,
        etag,
    } = fetch
    else {
        panic!("expected Fresh, got NotModified");
    };
    assert_eq!(document.id, RRID);
    assert!(raw.contains(RRID));
    assert_eq!(etag.as_deref(), Some("\"abc123\""));
}

/// A dotted SLFO id must reach the server with its colons intact.
#[tokio::test]
async fn dotted_slfo_id_round_trips_through_the_path() {
    let slfo_id = "SUSE:SLFO:1.2:7787";
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/reports/{slfo_id}")))
        .respond_with(ResponseTemplate::new(200).set_body_string(minimal_document(slfo_id)))
        .mount(&server)
        .await;

    let fetch = client(&server).fetch_document(slfo_id, None).await.unwrap();
    let DocumentFetch::Fresh { document, .. } = fetch else {
        panic!("expected Fresh");
    };
    assert_eq!(document.id, slfo_id);
}

#[tokio::test]
async fn if_none_match_sent_when_etag_given() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/reports/{RRID}")))
        .and(header("if-none-match", "\"abc123\""))
        .respond_with(ResponseTemplate::new(304))
        .mount(&server)
        .await;

    let fetch = client(&server)
        .fetch_document(RRID, Some("\"abc123\""))
        .await
        .unwrap();
    assert_eq!(fetch, DocumentFetch::NotModified);
}

#[tokio::test]
async fn no_etag_omits_if_none_match() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/reports/{RRID}")))
        .respond_with(ResponseTemplate::new(200).set_body_string(minimal_document(RRID)))
        .mount(&server)
        .await;

    let _ = client(&server).fetch_document(RRID, None).await;
    let requests = server.received_requests().await.unwrap();
    assert!(requests[0].headers.get("if-none-match").is_none());
}

/// Reads are anonymous: no `Authorization` header on any request.
#[tokio::test]
async fn sends_no_authorization_header() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/reports/{RRID}")))
        .respond_with(ResponseTemplate::new(200).set_body_string(minimal_document(RRID)))
        .mount(&server)
        .await;

    let _ = client(&server).fetch_document(RRID, None).await;
    let requests = server.received_requests().await.unwrap();
    assert!(requests[0].headers.get("authorization").is_none());
}

#[tokio::test]
async fn not_found_maps_to_no_document_yet() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/reports/{RRID}")))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    let err = client(&server)
        .fetch_document(RRID, None)
        .await
        .unwrap_err();
    assert!(matches!(err, TeregenV2Error::NotFound));
    assert!(err.to_string().contains("regenerate"));
}

#[tokio::test]
async fn conflict_maps_to_stale() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/reports/{RRID}")))
        .respond_with(
            ResponseTemplate::new(409)
                .set_body_json(serde_json::json!({"error": "stale document"})),
        )
        .mount(&server)
        .await;

    let err = client(&server)
        .fetch_document(RRID, None)
        .await
        .unwrap_err();
    assert!(matches!(err, TeregenV2Error::Stale));
    assert!(err.to_string().contains("stale"));
}

#[tokio::test]
async fn service_unavailable_maps_to_generating() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/reports/{RRID}")))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;

    let err = client(&server)
        .fetch_document(RRID, None)
        .await
        .unwrap_err();
    assert!(matches!(err, TeregenV2Error::Generating));
}

/// A read's `503` is `Busy` only when the body says `{"error":"busy"}`; any
/// other body is the conservative `Generating`, never "safe to retry".
#[tokio::test]
async fn read_503_busy_is_told_apart_from_generating() {
    for (body, busy) in [
        (Some(serde_json::json!({"error": "busy"})), true),
        (Some(serde_json::json!({"error": "generating"})), false),
        (Some(serde_json::json!({"error": "nope"})), false),
        (None, false),
    ] {
        let server = MockServer::start().await;
        let response = match &body {
            Some(b) => ResponseTemplate::new(503).set_body_json(b),
            None => ResponseTemplate::new(503).set_body_string("<html>"),
        };
        for p in [
            format!("/reports/{RRID}"),
            artifacts_path(RRID),
            artifact_path(RRID, "uploads", "x.log"),
        ] {
            Mock::given(method("GET"))
                .and(path(p))
                .respond_with(response.clone())
                .mount(&server)
                .await;
        }
        let c = client(&server);
        let errs = [
            c.fetch_document(RRID, None).await.unwrap_err(),
            c.list_artifacts(RRID).await.unwrap_err(),
            c.read_artifact(RRID, "uploads", "x.log", 0)
                .await
                .unwrap_err(),
        ];
        for err in errs {
            assert_eq!(
                matches!(err, TeregenV2Error::Busy),
                busy,
                "{body:?}: {err:?}"
            );
            assert_eq!(
                matches!(err, TeregenV2Error::Generating),
                !busy,
                "{body:?}: {err:?}"
            );
        }
    }
}

/// A `400` carries the server's own detail message.
#[tokio::test]
async fn bad_request_carries_the_servers_detail() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/reports/{RRID}")))
        .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
            "errors": [{"message": "String does not match ^[A-Za-z0-9:.]+$.", "path": "/id"}]
        })))
        .mount(&server)
        .await;

    let err = client(&server)
        .fetch_document(RRID, None)
        .await
        .unwrap_err();
    let TeregenV2Error::RejectedId { detail } = err else {
        panic!("expected RejectedId, got {err:?}");
    };
    // Not the `{"error": ...}` shape, so the raw body is the fallback detail.
    assert!(detail.contains("does not match"));
}

#[tokio::test]
async fn invalid_json_reports_a_pointer() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/reports/{RRID}")))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"id": "x"}"#))
        .mount(&server)
        .await;

    let err = client(&server)
        .fetch_document(RRID, None)
        .await
        .unwrap_err();
    let TeregenV2Error::Invalid(doc_err) = err else {
        panic!("expected Invalid, got {err:?}");
    };
    assert!(!doc_err.pointer.is_empty());
}

#[tokio::test]
async fn body_over_the_cap_is_rejected() {
    let server = MockServer::start().await;
    let oversized = "x".repeat(MAX_API_BODY + 1);
    Mock::given(method("GET"))
        .and(path(format!("/reports/{RRID}")))
        .respond_with(ResponseTemplate::new(200).set_body_string(oversized))
        .mount(&server)
        .await;

    let err = client(&server)
        .fetch_document(RRID, None)
        .await
        .unwrap_err();
    assert!(matches!(err, TeregenV2Error::BodyTooLarge));
}

#[tokio::test]
async fn unreachable_base_is_a_transport_error() {
    let err = unreachable_client()
        .fetch_document(RRID, None)
        .await
        .unwrap_err();
    assert!(matches!(err, TeregenV2Error::Transport(_)));
}

/// #431: neither the transport-failure log line nor the `Transport` message
/// itself may carry a reqwest-appended URL.
#[tokio::test]
async fn transport_failure_logs_and_errors_without_a_url() {
    let mut err = None;
    let logs = capture_logs(|| async {
        err = unreachable_client().fetch_document(RRID, None).await.err();
    })
    .await;

    let Some(TeregenV2Error::Transport(msg)) = &err else {
        panic!("expected Transport, got {err:?}");
    };
    assert!(!msg.contains(" for url ("), "error rendered the URL: {msg}");
    let line = logs
        .lines()
        .find(|l| l.contains("TeReGen v2 GET"))
        .unwrap_or_else(|| panic!("no `TeReGen v2 GET` line in capture: {logs}"));
    assert!(!line.contains(" for url ("), "log rendered the URL: {line}");
}

/// `TeregenV2::new` (the `Config`-driven constructor, mirroring
/// `TeReGen::new`) builds a working client, not just `with_client`.
#[tokio::test]
async fn new_builds_a_working_client_from_config() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/reports/{RRID}")))
        .respond_with(ResponseTemplate::new(200).set_body_string(minimal_document(RRID)))
        .mount(&server)
        .await;

    let client = TeregenV2::new(&Config::default(), &server.uri()).unwrap();
    let fetch = client.fetch_document(RRID, None).await.unwrap();
    assert!(matches!(fetch, DocumentFetch::Fresh { .. }));
}

/// An unmodelled non-2xx status (not one of 304/404/409/503/400) falls
/// through to the generic `error_for_status` arm.
#[tokio::test]
async fn an_unmodelled_status_is_a_transport_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/reports/{RRID}")))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let err = client(&server)
        .fetch_document(RRID, None)
        .await
        .unwrap_err();
    assert!(matches!(err, TeregenV2Error::Transport(_)));
}

/// A `400` body's `error` detail longer than the cap is truncated.
#[tokio::test]
async fn bad_request_detail_is_truncated_at_the_cap() {
    let server = MockServer::start().await;
    let long_detail = "x".repeat(3000);
    Mock::given(method("GET"))
        .and(path(format!("/reports/{RRID}")))
        .respond_with(
            ResponseTemplate::new(400).set_body_json(serde_json::json!({"error": long_detail})),
        )
        .mount(&server)
        .await;

    let err = client(&server)
        .fetch_document(RRID, None)
        .await
        .unwrap_err();
    let TeregenV2Error::RejectedId { detail } = err else {
        panic!("expected RejectedId, got {err:?}");
    };
    assert_eq!(detail.len(), 2048);
}

#[tokio::test]
async fn fetch_schema_returns_the_served_json_and_sends_no_authorization() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/schema"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"a": [1]})))
        .expect(1)
        .mount(&server)
        .await;

    let schema = client(&server).fetch_schema().await.unwrap();

    assert_eq!(schema, serde_json::json!({"a": [1]}));
    let requests = server.received_requests().await.unwrap();
    assert!(requests[0].headers.get("authorization").is_none());
}

#[tokio::test]
async fn fetch_schema_failures_are_transport_errors_or_too_large() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/schema"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let err = client(&server).fetch_schema().await.unwrap_err();
    assert!(matches!(err, TeregenV2Error::Transport(_)), "{err:?}");

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/schema"))
        .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
        .mount(&server)
        .await;
    let err = client(&server).fetch_schema().await.unwrap_err();
    assert!(
        matches!(&err, TeregenV2Error::Transport(m) if m.contains("malformed schema")),
        "{err:?}"
    );

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/schema"))
        .respond_with(ResponseTemplate::new(200).set_body_string("x".repeat(MAX_API_BODY + 1)))
        .mount(&server)
        .await;
    let err = client(&server).fetch_schema().await.unwrap_err();
    assert!(matches!(err, TeregenV2Error::BodyTooLarge), "{err:?}");
}

fn artifacts_path(id: &str) -> String {
    format!("/reports/{id}/artifacts")
}

#[tokio::test]
async fn list_artifacts_parses_entries_and_tolerates_an_unknown_origin() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(artifacts_path(RRID)))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": RRID,
            "artifacts": [
                {"name": "a.log", "size": 12, "at": 1_700_000_000, "origin": "pipeline"},
                {"name": "b.log", "size": 3, "at": 1_700_000_001, "origin": "uploaded"},
                {"name": "c.log", "size": 0, "at": 1, "origin": "somewhere-new"},
            ]
        })))
        .mount(&server)
        .await;

    let entries = client(&server).list_artifacts(RRID).await.unwrap();
    let got: Vec<_> = entries
        .iter()
        .map(|e| (e.name.as_str(), e.size, e.at, e.origin))
        .collect();
    assert_eq!(
        got,
        [
            ("a.log", 12, 1_700_000_000, ArtifactOrigin::Pipeline),
            ("b.log", 3, 1_700_000_001, ArtifactOrigin::Uploaded),
            ("c.log", 0, 1, ArtifactOrigin::Unknown),
        ]
    );
}

#[tokio::test]
async fn list_artifacts_keeps_a_dotted_slfo_id_intact() {
    let slfo_id = "SUSE:SLFO:1.2:7787";
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(artifacts_path(slfo_id)))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"id": slfo_id, "artifacts": []})),
        )
        .expect(1)
        .mount(&server)
        .await;

    assert!(
        client(&server)
            .list_artifacts(slfo_id)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn list_artifacts_maps_each_refusal_to_its_own_variant() {
    for (status, expect) in [(404, "not-found"), (503, "generating"), (400, "rejected")] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(artifacts_path(RRID)))
            .respond_with(
                ResponseTemplate::new(status).set_body_json(serde_json::json!({"error": "nope"})),
            )
            .mount(&server)
            .await;

        let err = client(&server).list_artifacts(RRID).await.unwrap_err();
        let got = match &err {
            TeregenV2Error::NotFound => "not-found",
            TeregenV2Error::Generating => "generating",
            TeregenV2Error::RejectedId { detail } if detail == "nope" => "rejected",
            other => panic!("status {status} mapped to {other:?}"),
        };
        assert_eq!(got, expect);
    }
}

#[tokio::test]
async fn list_artifacts_unmodelled_status_and_malformed_body_are_transport_errors() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(artifacts_path("SUSE:Maintenance:1:500")))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(artifacts_path(RRID)))
        .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
        .mount(&server)
        .await;

    let c = client(&server);
    assert!(matches!(
        c.list_artifacts("SUSE:Maintenance:1:500")
            .await
            .unwrap_err(),
        TeregenV2Error::Transport(_)
    ));
    assert!(matches!(
        c.list_artifacts(RRID).await.unwrap_err(),
        TeregenV2Error::Transport(m) if m.contains("malformed artifact list")
    ));
}

#[tokio::test]
async fn list_artifacts_body_over_the_cap_is_rejected() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(artifacts_path(RRID)))
        .respond_with(ResponseTemplate::new(200).set_body_string("x".repeat(MAX_API_BODY + 1)))
        .mount(&server)
        .await;

    let err = client(&server).list_artifacts(RRID).await.unwrap_err();
    assert!(matches!(err, TeregenV2Error::BodyTooLarge));
}

#[tokio::test]
async fn list_artifacts_unreachable_base_is_a_transport_error() {
    let err = unreachable_client().list_artifacts(RRID).await.unwrap_err();
    assert!(matches!(err, TeregenV2Error::Transport(_)));
}

#[tokio::test]
async fn list_artifacts_parses_dir_and_gives_none_when_the_server_omits_it() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(artifacts_path(RRID)))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": RRID,
            "artifacts": [
                {"name": "a.log", "size": 1, "at": 1, "origin": "uploaded", "dir": "uploads"},
                {"name": "b.log", "size": 1, "at": 1, "origin": "pipeline"},
            ]
        })))
        .mount(&server)
        .await;

    let dirs: Vec<_> = client(&server)
        .list_artifacts(RRID)
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.dir)
        .collect();
    assert_eq!(dirs, [Some("uploads".to_owned()), None]);
}

fn artifact_path(id: &str, dir: &str, name: &str) -> String {
    format!("/reports/{id}/artifacts/{dir}/{name}")
}

#[tokio::test]
async fn read_artifact_sends_a_range_one_byte_past_the_cap() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(artifact_path(RRID, "uploads", "h1.log")))
        .and(header("range", "bytes=0-4"))
        .and(header("accept-encoding", "identity"))
        .respond_with(ResponseTemplate::new(206).set_body_bytes(b"abcde".to_vec()))
        .expect(1)
        .mount(&server)
        .await;

    let bytes = client(&server)
        .read_artifact(RRID, "uploads", "h1.log", 4)
        .await
        .unwrap();
    assert_eq!(bytes, b"abcde");
}

#[tokio::test]
async fn read_artifact_with_no_cap_sends_no_range() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(artifact_path(RRID, "build_checks", "x.log")))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"whole".to_vec()))
        .mount(&server)
        .await;

    let bytes = client(&server)
        .read_artifact(RRID, "build_checks", "x.log", 0)
        .await
        .unwrap();
    assert_eq!(bytes, b"whole");
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert!(!requests[0].headers.contains_key("range"));
    assert_eq!(
        requests[0].headers.get("accept-encoding").unwrap(),
        "identity",
        "an uncapped read must not be decoded either"
    );
}

#[tokio::test]
async fn read_artifact_truncates_a_server_that_ignores_range() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(artifact_path(RRID, "uploads", "big.log")))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b'x'; 1000]))
        .mount(&server)
        .await;

    let bytes = client(&server)
        .read_artifact(RRID, "uploads", "big.log", 10)
        .await
        .unwrap();
    assert_eq!(bytes.len(), 11);
}

#[tokio::test]
async fn read_artifact_maps_each_refusal_to_its_own_variant() {
    let server = MockServer::start().await;
    for (status, name) in [(404, "nf.log"), (503, "gen.log"), (400, "bad.log")] {
        Mock::given(method("GET"))
            .and(path(artifact_path(RRID, "uploads", name)))
            .respond_with(
                ResponseTemplate::new(status).set_body_json(serde_json::json!({"error": "nope"})),
            )
            .mount(&server)
            .await;
    }
    let c = client(&server);
    let read = |name: &'static str| {
        let c = &c;
        async move { c.read_artifact(RRID, "uploads", name, 0).await.unwrap_err() }
    };
    assert!(matches!(read("nf.log").await, TeregenV2Error::NotFound));
    assert!(matches!(read("gen.log").await, TeregenV2Error::Generating));
    assert!(matches!(
        read("bad.log").await,
        TeregenV2Error::RejectedId { .. }
    ));
}

#[tokio::test]
async fn read_artifact_unsatisfiable_range_is_an_empty_file() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(artifact_path(RRID, "uploads", "empty.log")))
        .respond_with(ResponseTemplate::new(416))
        .mount(&server)
        .await;

    let bytes = client(&server)
        .read_artifact(RRID, "uploads", "empty.log", 4)
        .await
        .unwrap();
    assert!(bytes.is_empty());
}

#[tokio::test]
async fn read_artifact_unmodelled_status_and_unreachable_base_are_transport_errors() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(artifact_path(RRID, "uploads", "a.log")))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let err = client(&server)
        .read_artifact(RRID, "uploads", "a.log", 0)
        .await
        .unwrap_err();
    assert!(matches!(err, TeregenV2Error::Transport(_)), "{err:?}");

    let err = unreachable_client()
        .read_artifact(RRID, "uploads", "a.log", 0)
        .await
        .unwrap_err();
    assert!(matches!(err, TeregenV2Error::Transport(_)));
}

#[tokio::test]
async fn read_artifact_keeps_a_dotted_slfo_id_intact() {
    let slfo_id = "SUSE:SLFO:1.1.99:42";
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(artifact_path(slfo_id, "uploads", "a.log")))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"ok".to_vec()))
        .expect(1)
        .mount(&server)
        .await;

    let bytes = client(&server)
        .read_artifact(slfo_id, "uploads", "a.log", 0)
        .await
        .unwrap();
    assert_eq!(bytes, b"ok");
}

#[tokio::test]
async fn gzip_document_is_decoded_and_its_etag_passed_through() {
    let json = minimal_document(RRID);
    let wire = crate::gzip_util::gzip(json.as_bytes());

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/reports/{RRID}")))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-encoding", "gzip")
                .insert_header("etag", "\"abc\"")
                .set_body_bytes(wire),
        )
        .mount(&server)
        .await;

    let fetch = client(&server).fetch_document(RRID, None).await.unwrap();
    let DocumentFetch::Fresh { raw, etag, .. } = fetch else {
        panic!("expected Fresh, got NotModified");
    };
    assert_eq!(etag.as_deref(), Some("\"abc\""));
    assert_eq!(raw, json);
}

fn mirror_path(id: &str) -> String {
    format!("/reports/{id}/mirror")
}

async fn serve_mirror(server: &MockServer, response: ResponseTemplate) {
    Mock::given(method("GET"))
        .and(path(mirror_path(RRID)))
        .respond_with(response)
        .mount(server)
        .await;
}

#[tokio::test]
async fn mirror_status_parses_a_200_and_sends_no_auth() {
    use mtui_datasources::teregen::MirrorState;
    let server = MockServer::start().await;
    serve_mirror(
        &server,
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": RRID, "state": "pending", "document_etag": "e1", "job": {"id": 4},
            "last_failure": null, "last_success": null, "queue": {"degraded": false},
        })),
    )
    .await;

    let status = client(&server).mirror_status(RRID).await.unwrap();

    assert_eq!(status.state, MirrorState::Pending);
    assert_eq!(status.document_etag.as_deref(), Some("e1"));
    assert_eq!(status.job.and_then(|j| j.id), Some(4));
    let requests = server.received_requests().await.unwrap();
    assert!(!requests[0].headers.contains_key("authorization"));
}

/// Mutation caught: mapping a status to the wrong variant, which would make a
/// 503 end `commit --wait-published` instead of being retried.
#[tokio::test]
async fn mirror_status_maps_each_refusal() {
    for (response, want) in [
        (ResponseTemplate::new(404), "NotFound"),
        (
            ResponseTemplate::new(503).set_body_json(serde_json::json!({"error": "generating"})),
            "Generating",
        ),
        (
            ResponseTemplate::new(503).set_body_json(serde_json::json!({"error": "busy"})),
            "Busy",
        ),
        (
            ResponseTemplate::new(400).set_body_json(serde_json::json!({"error": "invalid id"})),
            "RejectedId",
        ),
        (ResponseTemplate::new(500), "Transport"),
        (
            ResponseTemplate::new(200).set_body_string("<html>"),
            "Transport",
        ),
    ] {
        let server = MockServer::start().await;
        serve_mirror(&server, response).await;
        let err = client(&server).mirror_status(RRID).await.unwrap_err();
        assert!(format!("{err:?}").starts_with(want), "{want}: {err:?}");
    }
    let err = unreachable_client().mirror_status(RRID).await.unwrap_err();
    assert!(matches!(err, TeregenV2Error::Transport(_)), "{err:?}");
}
