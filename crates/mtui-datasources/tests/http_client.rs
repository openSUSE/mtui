//! Integration tests for the shared [`HttpClient`] GET-to-bytes path.
//!
//! Exercises the `get_bytes` group against a real HTTP transport (`wiremock`):
//! a 2xx returns the body bytes, a non-2xx surfaces as an error.

use crate::gzip_util::gzip;
use mtui_datasources::{HttpClient, HttpError, VerifyPolicy};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Build a plain (verifying-default) client for the wiremock HTTP endpoint.
/// wiremock serves plain HTTP, so the TLS posture is never exercised here.
fn client() -> HttpClient {
    HttpClient::new(VerifyPolicy::Default(true)).expect("client builds")
}

#[tokio::test]
async fn get_bytes_returns_response_content() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/file"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"payload-bytes".to_vec()))
        .mount(&server)
        .await;

    let out = client()
        .get_bytes(&format!("{}/file", server.uri()))
        .await
        .expect("2xx returns bytes");

    assert_eq!(out, b"payload-bytes");
}

#[tokio::test]
async fn get_bytes_raises_on_http_error_status() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/missing"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    let err = client()
        .get_bytes(&format!("{}/missing", server.uri()))
        .await
        .expect_err("404 is an error");

    // Braced `{ .. }`, not `(_)`: the variant is `#[non_exhaustive]` so no crate
    // outside this one can build it and bypass the URL strip (#431), which also
    // makes its tuple-pattern form unnameable. This pins that matching stays
    // possible via the braced form.
    assert!(
        matches!(err, mtui_datasources::HttpError::Request { .. }),
        "expected HttpError::Request, got {err:?}"
    );
}

#[tokio::test]
async fn get_bytes_returns_empty_body() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/empty"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let out = client()
        .get_bytes(&format!("{}/empty", server.uri()))
        .await
        .expect("empty 2xx body is Ok");

    assert!(out.is_empty());
}

// --- Bounded response bodies ---

#[tokio::test]
async fn get_bytes_capped_accepts_body_at_the_limit() {
    let server = MockServer::start().await;
    let body = vec![b'x'; 64];
    Mock::given(method("GET"))
        .and(path("/exact"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(body.clone()))
        .mount(&server)
        .await;

    let out = client()
        .get_bytes_capped(&format!("{}/exact", server.uri()), 64)
        .await
        .expect("a body exactly at the limit is accepted");

    assert_eq!(out, body);
}

#[tokio::test]
async fn get_bytes_capped_rejects_oversized_content_length_early() {
    let server = MockServer::start().await;
    // An honest Content-Length over the cap is rejected before any read.
    let body = vec![b'x'; 1024];
    Mock::given(method("GET"))
        .and(path("/big"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
        .mount(&server)
        .await;

    let err = client()
        .get_bytes_capped(&format!("{}/big", server.uri()), 100)
        .await
        .expect_err("oversized body is rejected");

    match err {
        HttpError::BodyTooLarge { limit, seen } => {
            assert_eq!(limit, 100);
            assert_eq!(seen, Some(1024), "honest Content-Length rejected early");
        }
        other => panic!("expected BodyTooLarge, got {other:?}"),
    }
}

#[tokio::test]
async fn get_bytes_capped_rejects_chunked_over_limit_mid_stream() {
    let server = MockServer::start().await;
    // Chunked with no Content-Length: unknown length, so the cap must trip
    // while streaming.
    let body = vec![b'x'; 1024];
    Mock::given(method("GET"))
        .and(path("/chunked"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("transfer-encoding", "chunked")
                .set_body_bytes(body),
        )
        .mount(&server)
        .await;

    let err = client()
        .get_bytes_capped(&format!("{}/chunked", server.uri()), 100)
        .await
        .expect_err("oversized chunked body is rejected");

    match err {
        HttpError::BodyTooLarge { limit, seen } => {
            assert_eq!(limit, 100);
            assert_eq!(seen, None, "unknown-length body rejected mid-stream");
        }
        other => panic!("expected BodyTooLarge, got {other:?}"),
    }
}

#[tokio::test]
async fn get_bytes_capped_returns_normal_json_body() {
    let server = MockServer::start().await;
    let json = br#"{"jobs":[]}"#.to_vec();
    Mock::given(method("GET"))
        .and(path("/api"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(json.clone()))
        .mount(&server)
        .await;

    let out = client()
        .get_bytes_capped(&format!("{}/api", server.uri()), 16 * 1024)
        .await
        .expect("a small JSON body under the cap succeeds");

    assert_eq!(out, json);
}

#[tokio::test]
async fn body_too_large_error_message_carries_no_url() {
    let err = HttpError::BodyTooLarge {
        limit: 42,
        seen: Some(1000),
    };
    let msg = err.to_string();
    assert!(msg.contains("42"), "message names the limit: {msg}");
    assert!(!msg.contains("http"), "message must not leak a URL: {msg}");
}

/// #431, the credential vector: reqwest scrubs userinfo out of the URL only at
/// `RequestBuilder` construction, never again, so a `Location` header puts it
/// straight back into the `Response`'s URL — which `error_for_status` copies
/// verbatim into its `reqwest::Error`. A hostile datasource can thereby force
/// mtui to render `user:pass@host` out of a plain non-2xx. The failure must
/// stay a failure: only the URL is dropped, not the status.
#[tokio::test]
async fn credentialed_redirect_target_never_reaches_a_status_error() {
    let target = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/moved"))
        .respond_with(ResponseTemplate::new(404))
        // The redirect hop must actually be served: were a future reqwest to
        // strip userinfo from a `Location`, the credential half of this test
        // would go vacuous rather than fail.
        .expect(1)
        .mount(&target)
        .await;

    let entry = MockServer::start().await;
    let location = target.uri().replace("http://", "http://alice:s3cret@");
    Mock::given(method("GET"))
        .and(path("/start"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("Location", format!("{location}/moved")),
        )
        .expect(1)
        .mount(&entry)
        .await;

    let err = client()
        .get_bytes(&format!("{}/start", entry.uri()))
        .await
        .expect_err("the redirect target answers 404");

    let msg = err.to_string();
    let dbg = format!("{err:?}");
    assert!(!msg.contains("s3cret"), "error leaked credential: {msg}");
    assert!(!dbg.contains("s3cret"), "debug leaked credential: {dbg}");
    assert!(!msg.contains(" for url ("), "error rendered the URL: {msg}");
    assert!(
        msg.contains("404"),
        "the status must survive the URL strip: {msg}"
    );
}

// --- Gzip response bodies ---

#[tokio::test]
async fn get_bytes_decodes_a_gzip_body() {
    let server = MockServer::start().await;
    let json = br#"{"jobs":[1,2,3]}"#.to_vec();
    Mock::given(method("GET"))
        .and(path("/api"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-encoding", "gzip")
                .set_body_bytes(gzip(&json)),
        )
        .mount(&server)
        .await;

    let out = client()
        .get_bytes(&format!("{}/api", server.uri()))
        .await
        .expect("a gzip body is decoded");

    assert_eq!(out, json);
}

#[tokio::test]
async fn request_advertises_gzip() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(wiremock::matchers::header("accept-encoding", "gzip"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"ok".to_vec()))
        .mount(&server)
        .await;

    let out = client()
        .get_bytes(&format!("{}/api", server.uri()))
        .await
        .expect("the request advertises gzip");

    assert_eq!(out, b"ok");
}

/// The cap bounds what the caller receives, not what crossed the wire, so a
/// compressed bomb cannot slip under it.
#[tokio::test]
async fn gzip_cap_counts_decompressed_bytes() {
    let server = MockServer::start().await;
    let zeros = vec![0u8; 1024 * 1024];
    let wire = gzip(&zeros);
    assert!(wire.len() < 64 * 1024, "the bomb must fit under the cap");
    Mock::given(method("GET"))
        .and(path("/bomb"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-encoding", "gzip")
                .set_body_bytes(wire),
        )
        .mount(&server)
        .await;

    let err = client()
        .get_bytes_capped(&format!("{}/bomb", server.uri()), 64 * 1024)
        .await
        .expect_err("the decompressed body is over the cap");

    match err {
        HttpError::BodyTooLarge { limit, seen } => {
            assert_eq!(limit, 64 * 1024);
            assert_eq!(seen, None, "a decoded body has no honest length up front");
        }
        other => panic!("expected BodyTooLarge, got {other:?}"),
    }
}
