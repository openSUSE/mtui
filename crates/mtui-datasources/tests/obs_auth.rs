//! Integration tests for OBS SSH-signature auth
//! (`mtui_datasources::obs::auth`).
//!
//! Covers the retry-once 401 Signature flow through the real transport
//! (`wiremock`), the "no Signature scheme → no retry" / "non-401 passes through"
//! branches, and the ssh-agent selection paths (SHA256 fingerprint,
//! `.pub`-matched counterpart, `.pub`-only on disk) plus their fail-closed
//! cases — all offline via a mock [`AgentKeys`]. Also covers signing up front
//! once a realm is learned, and asserts the Authorization header/signature is
//! never logged.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use mtui_datasources::obs::{ObsAuth, ObsClient, ObsError, ObsRealmCache, ObsSignatureAuth};
use mtui_datasources::{HttpClient, VerifyPolicy};
use ssh_key::{HashAlg, PrivateKey};
use wiremock::matchers::{header_exists, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::log_capture::capture_logs;
use crate::mock_agent::MockAgent;

const REALM: &str = "Use your developer account";

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/obs")
        .join(name)
}

fn auth_with_agent(
    sshkey_path: Option<PathBuf>,
    sshkey_fingerprint: Option<String>,
    agent: MockAgent,
) -> ObsSignatureAuth<MockAgent> {
    ObsSignatureAuth::with_agent("qamuser".to_owned(), sshkey_path, sshkey_fingerprint, agent)
}

/// Verify the Authorization header's embedded SSHSIG against `signer`'s key.
fn assert_authz_verifies(signer: &PrivateKey, authz: &str) {
    use base64ct::{Base64, Encoding as _};
    use mtui_datasources::obs::sshsig;
    use ssh_key::SshSig;
    use ssh_key::encoding::{Decode, Decoder};

    let b64 = authz
        .split("signature=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let created: i64 = authz
        .split("created=")
        .nth(1)
        .unwrap()
        .split(',')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let bytes = Base64::decode_vec(b64).unwrap();
    let sig = SshSig::decode(&mut Decoder::new(bytes.as_slice()).unwrap()).unwrap();
    assert_eq!(sig.public_key(), signer.public_key().key_data());
    assert_eq!(sig.hash_alg(), HashAlg::Sha512);
    let msg = sshsig::created_message(created);
    signer
        .public_key()
        .verify(REALM, &msg, &sig)
        .expect("Authorization SSHSIG verifies");
}

// ---- 401 challenge/response through the real transport --------------------

#[tokio::test]
async fn signs_and_retries_once_on_401() {
    let server = MockServer::start().await;
    // First GET (unauthenticated) → 401 Signature challenge.
    Mock::given(method("GET"))
        .and(path("/request/1"))
        .respond_with(ResponseTemplate::new(401).append_header(
            "WWW-Authenticate",
            format!("Signature realm=\"{REALM}\"").as_str(),
        ))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    // Second GET (signed) → 200.
    Mock::given(method("GET"))
        .and(path("/request/1"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<ok/>"))
        .mount(&server)
        .await;

    let auth = ObsSignatureAuth::new("qamuser".to_owned(), Some(fixture("id_ed25519")), None);
    let client = ObsClient::with_http(
        HttpClient::new(VerifyPolicy::Default(true)).unwrap(),
        &server.uri(),
        Duration::from_secs(180),
        Arc::new(auth),
    );

    let body = client
        .get("request/1", &[])
        .await
        .expect("signed retry succeeds");
    assert_eq!(body, "<ok/>");

    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 2, "exactly one retry");
    assert!(
        reqs[0].headers.get("Authorization").is_none(),
        "first request is unauthenticated"
    );
    let authz = reqs[1]
        .headers
        .get("Authorization")
        .expect("second request carries Authorization")
        .to_str()
        .unwrap();
    assert!(authz.starts_with("Signature keyId=\"qamuser\",algorithm=\"ssh\""));
    assert!(authz.contains("headers=\"(created)\""));
    assert!(authz.contains("created="));
    assert!(authz.contains("signature=\""));
}

#[tokio::test]
async fn no_signature_scheme_does_not_retry() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/request/1"))
        .respond_with(
            ResponseTemplate::new(401).append_header("WWW-Authenticate", "Basic realm=\"x\""),
        )
        .mount(&server)
        .await;

    let auth = ObsSignatureAuth::new("qamuser".to_owned(), Some(fixture("id_ed25519")), None);
    let client = ObsClient::with_http(
        HttpClient::new(VerifyPolicy::Default(true)).unwrap(),
        &server.uri(),
        Duration::from_secs(180),
        Arc::new(auth),
    );

    let err = client
        .get("request/1", &[])
        .await
        .expect_err("401 stays an error");
    assert!(
        matches!(err, ObsError::Api { status: 401, .. }),
        "got {err:?}"
    );
    assert_eq!(
        server.received_requests().await.unwrap().len(),
        1,
        "no retry"
    );
}

#[tokio::test]
async fn non_401_passes_through() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/request/1"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<ok/>"))
        .mount(&server)
        .await;

    let auth = ObsSignatureAuth::new("qamuser".to_owned(), Some(fixture("id_ed25519")), None);
    let client = ObsClient::with_http(
        HttpClient::new(VerifyPolicy::Default(true)).unwrap(),
        &server.uri(),
        Duration::from_secs(180),
        Arc::new(auth),
    );

    assert_eq!(client.get("request/1", &[]).await.unwrap(), "<ok/>");
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

/// A server answering `200` to a signed request and a Signature challenge to
/// an unsigned one.
async fn challenging_server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/request/1"))
        .and(header_exists("authorization"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<ok/>"))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/request/1"))
        .respond_with(ResponseTemplate::new(401).append_header(
            "WWW-Authenticate",
            format!("Signature realm=\"{REALM}\"").as_str(),
        ))
        .mount(&server)
        .await;
    server
}

fn signing_client(uri: &str) -> ObsClient {
    ObsClient::with_http(
        HttpClient::new(VerifyPolicy::Default(true)).unwrap(),
        uri,
        Duration::from_secs(180),
        Arc::new(ObsSignatureAuth::new(
            "qamuser".to_owned(),
            Some(fixture("id_ed25519")),
            None,
        )),
    )
}

#[tokio::test]
async fn second_call_is_signed_up_front() {
    let server = challenging_server().await;
    let client = signing_client(&server.uri());

    client.get("request/1", &[]).await.unwrap();
    client.get("request/1", &[]).await.unwrap();

    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 3, "challenge + signed resend + one presigned");
    assert!(reqs[0].headers.get("Authorization").is_none());
    assert!(reqs[2].headers.get("Authorization").is_some());
}

/// Learn the realm on `client`, then swap the server's behaviour.
async fn learned(server: &MockServer, client: &ObsClient) {
    client.get("request/1", &[]).await.unwrap();
    server.reset().await;
}

fn challenge() -> ResponseTemplate {
    ResponseTemplate::new(401).append_header(
        "WWW-Authenticate",
        format!("Signature realm=\"{REALM}\"").as_str(),
    )
}

#[tokio::test]
async fn presigned_401_falls_back_once() {
    let server = challenging_server().await;
    let client = signing_client(&server.uri());
    learned(&server, &client).await;
    // The presigned request is refused once (a rotated realm); the re-sign is accepted.
    Mock::given(method("GET"))
        .and(path("/request/1"))
        .respond_with(challenge())
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/request/1"))
        .and(header_exists("authorization"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<ok/>"))
        .mount(&server)
        .await;

    assert_eq!(client.get("request/1", &[]).await.unwrap(), "<ok/>");
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 2);
    assert!(
        reqs[0].headers.get("Authorization").is_some(),
        "the first request is presigned"
    );
    assert!(reqs[1].headers.get("Authorization").is_some());
}

#[tokio::test]
async fn always_401_stops_after_two() {
    let server = challenging_server().await;
    let client = signing_client(&server.uri());
    learned(&server, &client).await;
    Mock::given(method("GET"))
        .and(path("/request/1"))
        .respond_with(challenge())
        .mount(&server)
        .await;

    let err = client.get("request/1", &[]).await.unwrap_err();
    assert!(matches!(err, ObsError::Api { status: 401, .. }), "{err:?}");
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn a_realm_refused_twice_is_forgotten() {
    let server = challenging_server().await;
    let client = signing_client(&server.uri());
    learned(&server, &client).await;
    Mock::given(method("GET"))
        .and(path("/request/1"))
        .respond_with(challenge())
        .mount(&server)
        .await;

    client.get("request/1", &[]).await.unwrap_err();
    client.get("request/1", &[]).await.unwrap_err();

    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 4, "presign + re-sign, then challenge + re-sign");
    assert!(reqs[0].headers.get("Authorization").is_some());
    assert!(
        reqs[2].headers.get("Authorization").is_none(),
        "the refused realm is not presigned again"
    );
}

#[tokio::test]
async fn a_shared_cache_never_presigns_to_another_base() {
    let (a, b) = (challenging_server().await, challenging_server().await);
    let cache = Arc::new(ObsRealmCache::default());
    let client_a = signing_client(&a.uri()).with_realm_cache(cache.clone());
    let client_b = signing_client(&b.uri()).with_realm_cache(cache);

    client_a.get("request/1", &[]).await.unwrap();
    client_b.get("request/1", &[]).await.unwrap();

    let reqs = b.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 2, "B is challenged itself, then re-signs");
    assert!(
        reqs[0].headers.get("Authorization").is_none(),
        "B's first request carries no Authorization"
    );
}

#[tokio::test]
async fn a_realm_the_server_refuses_is_not_remembered() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/request/1"))
        .respond_with(challenge())
        .mount(&server)
        .await;
    let client = signing_client(&server.uri());

    for _ in 0..2 {
        client.get("request/1", &[]).await.unwrap_err();
    }

    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 4, "two calls, each challenge + one resend");
    assert!(reqs[2].headers.get("Authorization").is_none());
}

/// A signer that never signs, counting how often it is asked.
struct CountingNone(std::sync::atomic::AtomicUsize);

#[async_trait::async_trait]
impl ObsAuth for CountingNone {
    async fn authorization(&self, _realm: &str) -> Result<Option<String>, ObsError> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(None)
    }
}

#[tokio::test]
async fn an_unsigned_challenge_is_never_cached() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/request/1"))
        .respond_with(challenge())
        .mount(&server)
        .await;
    let auth = Arc::new(CountingNone(std::sync::atomic::AtomicUsize::new(0)));
    let client = ObsClient::with_http(
        HttpClient::new(VerifyPolicy::Default(true)).unwrap(),
        &server.uri(),
        Duration::from_secs(180),
        auth.clone(),
    );

    for _ in 0..2 {
        client.get("request/1", &[]).await.unwrap_err();
    }

    assert_eq!(server.received_requests().await.unwrap().len(), 2);
    assert_eq!(
        auth.0.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "one ask per challenge, none up front"
    );
}

// ---- key-file signing -----------------------------------------------------

#[tokio::test]
async fn rsa_and_ecdsa_files_sign() {
    for name in ["id_rsa", "id_ecdsa"] {
        let auth = ObsSignatureAuth::new("qamuser".to_owned(), Some(fixture(name)), None);
        let authz = auth.authorization(REALM).await.expect("file key signs");
        assert!(
            authz.contains("signature=\""),
            "{name} produced a signature"
        );
    }
}

// ---- ssh-agent selection --------------------------------------------------

#[tokio::test]
async fn agent_fingerprint_signs_with_and_without_prefix() {
    let signer = PrivateKey::read_openssh_file(fixture("id_ecdsa")).unwrap();
    let fp = signer.public_key().fingerprint(HashAlg::Sha256).to_string();
    let bare = fp.split_once(':').unwrap().1.to_owned();

    for locator in [fp.clone(), bare] {
        let agent = MockAgent::with(vec![signer.clone()]);
        let auth = auth_with_agent(None, Some(locator), agent);
        let authz = auth.authorization(REALM).await.expect("agent signs");
        assert_authz_verifies(&signer, &authz);
    }
}

#[tokio::test]
async fn agent_fingerprint_not_found_fails_closed() {
    let other = PrivateKey::read_openssh_file(fixture("id_ecdsa")).unwrap();
    let agent = MockAgent::with(vec![other]);
    let auth = auth_with_agent(None, Some("SHA256:missing".to_owned()), agent);
    let err = auth
        .authorization(REALM)
        .await
        .expect_err("missing fp fails");
    assert!(matches!(err, ObsError::Config(m) if m.contains("no key matching fingerprint")));
}

#[tokio::test]
async fn agent_query_error_fails_closed() {
    let auth = auth_with_agent(None, Some("SHA256:x".to_owned()), MockAgent::failing());
    let err = auth
        .authorization(REALM)
        .await
        .expect_err("agent error fails");
    assert!(matches!(err, ObsError::Config(m) if m.contains("ssh-agent")));
}

#[tokio::test]
async fn encrypted_key_falls_back_to_agent() {
    // An encrypted private key on disk whose .pub identifies the agent's key.
    let dir = tempfile::tempdir().unwrap();
    let signer = PrivateKey::read_openssh_file(fixture("id_rsa")).unwrap();

    let enc = signer.encrypt(&mut rand::rng(), "hunter2").unwrap();
    let priv_path = dir.path().join("id_rsa");
    enc.write_openssh_file(&priv_path, ssh_key::LineEnding::LF)
        .unwrap();
    std::fs::write(
        dir.path().join("id_rsa.pub"),
        signer.public_key().to_openssh().unwrap(),
    )
    .unwrap();

    let agent = MockAgent::with(vec![signer.clone()]);
    let auth = auth_with_agent(Some(priv_path), None, agent);
    let authz = auth.authorization(REALM).await.expect("encrypted → agent");
    assert_authz_verifies(&signer, &authz);
}

#[tokio::test]
async fn pub_only_file_uses_agent() {
    // Only <name>.pub exists on disk; the private half lives in the agent.
    let dir = tempfile::tempdir().unwrap();
    let signer = PrivateKey::read_openssh_file(fixture("id_rsa")).unwrap();
    let priv_path = dir.path().join("id_rsa"); // does not exist
    std::fs::write(
        dir.path().join("id_rsa.pub"),
        signer.public_key().to_openssh().unwrap(),
    )
    .unwrap();

    let agent = MockAgent::with(vec![signer.clone()]);
    let auth = auth_with_agent(Some(priv_path), None, agent);
    let authz = auth.authorization(REALM).await.expect("pub-only → agent");
    assert_authz_verifies(&signer, &authz);
}

#[tokio::test]
async fn missing_file_no_pub_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let auth = auth_with_agent(
        Some(dir.path().join("absent")),
        None,
        MockAgent::with(vec![]),
    );
    let err = auth
        .authorization(REALM)
        .await
        .expect_err("no key resolves");
    assert!(matches!(err, ObsError::Config(m) if m.contains("passphrase-protected")));
}

#[tokio::test]
async fn encrypted_key_pub_not_in_agent_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let signer = PrivateKey::read_openssh_file(fixture("id_rsa")).unwrap();
    let enc = signer.encrypt(&mut rand::rng(), "hunter2").unwrap();
    let priv_path = dir.path().join("id_rsa");
    enc.write_openssh_file(&priv_path, ssh_key::LineEnding::LF)
        .unwrap();
    std::fs::write(
        dir.path().join("id_rsa.pub"),
        signer.public_key().to_openssh().unwrap(),
    )
    .unwrap();

    // The agent holds a *different* key.
    let other = PrivateKey::read_openssh_file(fixture("id_ecdsa")).unwrap();
    let auth = auth_with_agent(Some(priv_path), None, MockAgent::with(vec![other]));
    let err = auth
        .authorization(REALM)
        .await
        .expect_err("mismatched agent fails");
    assert!(matches!(err, ObsError::Config(m) if m.contains("passphrase-protected")));
}

#[tokio::test]
async fn the_capture_sees_structured_fields() {
    let logs = capture_logs(|| async {
        tracing::debug!(auth = "field-secret", "message-text");
    })
    .await;

    assert!(logs.contains("message-text"), "{logs:?}");
    assert!(logs.contains("field-secret"), "{logs:?}");
}

#[tokio::test]
async fn presigned_authorization_is_never_logged() {
    let server = challenging_server().await;
    let client = signing_client(&server.uri());

    let logs = capture_logs(|| async {
        client.get("request/1", &[]).await.unwrap();
        client.get("request/1", &[]).await.unwrap();
    })
    .await;

    assert!(logs.contains("OBS GET"), "capture saw nothing: {logs:?}");
    let reqs = server.received_requests().await.unwrap();
    for req in reqs
        .iter()
        .filter(|r| r.headers.get("Authorization").is_some())
    {
        let authz = req.headers.get("Authorization").unwrap().to_str().unwrap();
        let signature = authz.split("signature=\"").nth(1).unwrap();
        assert!(
            !logs.contains(&signature[..40]),
            "signature leaked into logs: {logs}"
        );
    }
    assert!(
        !logs.contains("Authorization"),
        "Authorization header name leaked into logs: {logs}"
    );
}

#[tokio::test]
async fn unusable_key_file_fails_closed() {
    // A binary/non-key file is not loadable and has no .pub → typed error.
    let dir = tempfile::tempdir().unwrap();
    let bad = dir.path().join("id_bin");
    std::fs::write(&bad, (0u8..=255).collect::<Vec<_>>()).unwrap();
    let auth = auth_with_agent(Some(bad), None, MockAgent::with(vec![]));
    let err = auth
        .authorization(REALM)
        .await
        .expect_err("binary key fails");
    // A non-OpenSSH file is "not a usable private key", or — if it looks absent
    // to the loader — takes the agent path; both are Config.
    assert!(matches!(err, ObsError::Config(_)), "got {err:?}");
}

#[tokio::test]
async fn unreadable_key_dir_fails_closed() {
    // A key path that cannot be read (here a directory) fails closed with a
    // typed error rather than a panic.
    let dir = tempfile::tempdir().unwrap();
    let keydir = dir.path().join("keydir");
    std::fs::create_dir(&keydir).unwrap();
    let auth = auth_with_agent(Some(keydir), None, MockAgent::with(vec![]));
    let err = auth
        .authorization(REALM)
        .await
        .expect_err("directory key fails");
    assert!(matches!(err, ObsError::Config(_)), "got {err:?}");
}
