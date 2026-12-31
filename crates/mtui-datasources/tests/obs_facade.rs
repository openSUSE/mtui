//! Integration tests for the never-raise `OSC(config, rrid)` facade
//! (`mtui_datasources::obs::facade`).
//!
//! The never-raise escape hatches — a non-PEM key file, a no-home `~` path, a
//! lone-surrogate MCP body — must each yield a *logged failure* (a typed
//! `ObsError`), never a panic. Also covers the happy path through the injectable
//! factory and the production `Osc::new` path against a real oscrc file.
//!
//! HTTP is mocked with `wiremock`; oscrc/keys are written to `tempfile` dirs.
//! `$OSC_CONFIG` (the osc-native oscrc override) is set only inside
//! `#[serial(osc_config_env)]` tests and always removed afterwards.

use std::sync::Arc;
use std::time::Duration;

use mtui_config::{Config, SslVerify};
use mtui_datasources::HttpError;
use mtui_datasources::http::{HttpClient, VerifyPolicy};
use mtui_datasources::obs::client::{NoAuth, ObsClient};
use mtui_datasources::obs::errors::ObsError;
use mtui_datasources::obs::facade::Osc;
use mtui_datasources::teregen::VerdictRefusal;
use mtui_datasources::teregen::verdict::StrongEtag;
use mtui_types::RequestReviewID;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::unpooled_server::unpooled_server;

/// The session-scoped transport the production path injects.
fn http() -> HttpClient {
    HttpClient::new(VerifyPolicy::Default(true)).expect("client builds")
}

fn rrid() -> RequestReviewID {
    RequestReviewID::parse("SUSE:Maintenance:1:56789").unwrap()
}

/// A PI RRID: `approve`/`reject` skip the `qam.suse.de` testreport
/// preconditions for this kind, so the facade's op wrappers can be exercised
/// against a single wiremock OBS server (no reports server needed).
fn pi_rrid() -> RequestReviewID {
    RequestReviewID::parse("SUSE:PI:1.1:70000").unwrap()
}

/// The facade's injectable client-factory type (mirrors the private alias).
type Factory = Arc<dyn Fn(&Config) -> Result<(ObsClient, String), ObsError> + Send + Sync>;

/// A factory that hands the facade an unauthenticated ObsClient pointed at `uri`.
fn factory_for(uri: String) -> Factory {
    Arc::new(move |_cfg: &Config| {
        let client = ObsClient::with_http(
            HttpClient::new(VerifyPolicy::Default(true))?,
            &uri,
            Duration::from_secs(180),
            Arc::new(NoAuth),
        );
        Ok((client, "qamuser".to_owned()))
    })
}

// --------------------------------------------------------------------------- //
// Happy path (injectable factory)                                             //
// --------------------------------------------------------------------------- //

#[tokio::test]
async fn comment_happy_path_posts_via_injected_client() {
    // A wiremock OBS server backs an unauthenticated ObsClient; the facade's
    // comment op is one POST to comments/request/{id}. The factory injects the
    // already-built client + acting user, so no oscrc/agent is touched.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/comments/request/56789"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<status code='ok'/>"))
        .mount(&server)
        .await;

    let uri = server.uri();
    let osc = Osc::with_factory(
        Config::default(),
        rrid(),
        Arc::new(move |_cfg: &Config| {
            let client = ObsClient::with_http(
                HttpClient::new(VerifyPolicy::Default(true))?,
                &uri,
                Duration::from_secs(180),
                Arc::new(NoAuth),
            );
            Ok((client, "qamuser".to_owned()))
        }),
    );

    osc.comment("looks good").await.unwrap();
    // The server recorded exactly the one comment POST.
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
}

#[tokio::test]
async fn request_diff_posts_cmd_diff_and_returns_the_body() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/request/56789"))
        .and(wiremock::matchers::query_param("cmd", "diff"))
        .respond_with(ResponseTemplate::new(200).set_body_string("changes files:\n-----\n"))
        .expect(1)
        .mount(&server)
        .await;

    let osc = Osc::with_factory(Config::default(), rrid(), factory_for(server.uri()));

    assert_eq!(osc.request_diff().await.unwrap(), "changes files:\n-----\n");
}

#[tokio::test]
async fn request_diff_factory_error_is_a_typed_err() {
    let osc = Osc::with_factory(
        Config::default(),
        rrid(),
        Arc::new(|_cfg: &Config| Err(ObsError::Config("no credentials".to_owned()))),
    );
    let err = osc.request_diff().await.unwrap_err();
    assert!(matches!(err, ObsError::Config(_)), "{err:?}");
}

#[tokio::test]
async fn empty_comment_is_refused_not_panicked() {
    // A whitespace-only comment is an ObsError::Op refusal from the op itself;
    // the factory still builds a (never-contacted) client.
    let osc = Osc::with_factory(
        Config::default(),
        rrid(),
        Arc::new(|_cfg: &Config| {
            let client = ObsClient::with_http(
                HttpClient::new(VerifyPolicy::Default(true))?,
                "https://api.invalid",
                Duration::from_secs(180),
                Arc::new(NoAuth),
            );
            Ok((client, "qamuser".to_owned()))
        }),
    );
    let err = osc.comment("   ").await.unwrap_err();
    assert!(matches!(err, ObsError::Op(_)), "{err:?}");
}

#[tokio::test]
async fn factory_error_folds_into_logged_err() {
    // A factory that fails (e.g. unresolvable credentials) surfaces as a typed
    // Err, not a panic — the never-raise seam.
    let osc = Osc::with_factory(
        Config::default(),
        rrid(),
        Arc::new(|_cfg: &Config| Err(ObsError::Config("no credentials".to_owned()))),
    );
    let err = osc.assign(&[], false, false).await.unwrap_err();
    assert!(matches!(err, ObsError::Config(m) if m == "no credentials"));
}

/// #599: `force` reaches the op — a held group is refused bare and taken
/// over with `force`. PI, so no qam.suse.de precondition round-trip.
#[tokio::test]
async fn assign_forwards_force_to_the_op() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let reviews = "<review state='accepted' by_group='qam-sle'>\
         <history who='bob' when='2026-09-06T11:24:48'>\
         <description>Review got accepted</description></history></review>\
         <review state='new' when='2026-09-06T11:24:48' who='bob' by_user='bob'>\
         <comment>reassigned review for group qam-sle to user bob</comment></review>";
    Mock::given(method("GET"))
        .and(path("/request/70000"))
        .respond_with(ResponseTemplate::new(200).set_body_string(format!(
            "<request id='70000'><state name='review'/>{reviews}</request>"
        )))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/request/70000"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<ok/>"))
        .mount(&server)
        .await;
    let osc = Osc::with_factory(Config::default(), pi_rrid(), factory_for(server.uri()));
    let group = ["qam-sle".to_owned()];

    let err = osc.assign(&group, false, false).await.unwrap_err();
    assert!(err.to_string().contains("bob has an open review"), "{err}");
    osc.assign(&group, true, false)
        .await
        .expect("force takes over");
    let posts = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.method == wiremock::http::Method::POST)
        .count();
    assert_eq!(posts, 1, "the forced call alone posts");
}

#[tokio::test]
async fn approve_happy_path_accepts_via_injected_client() {
    // PI approve (no groups): the op GETs the request (USER is assigned via an
    // accepted by_group review) then POSTs the changereviewstate. Preconditions
    // are skipped for PI, so one wiremock OBS server suffices.
    let server = MockServer::start().await;
    let request_xml = "<request id='70000'><state name='review'/>\
         <action type='maintenance_release'>\
         <source project='SUSE:PI:1.1' package='p'/></action>\
         <review state='accepted' by_group='qam-sle'>\
         <history who='qamuser' when='2020-01-01T00:00:00'>\
         <description>Review got accepted</description></history></review></request>";
    Mock::given(method("GET"))
        .and(path("/request/70000"))
        .respond_with(ResponseTemplate::new(200).set_body_string(request_xml))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/request/70000"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<status code='ok'/>"))
        .mount(&server)
        .await;

    let osc = Osc::with_factory(Config::default(), pi_rrid(), factory_for(server.uri()));
    osc.approve(&[], None).await.unwrap();
}

/// The PI skip is `approve`'s alone: an override approval never posts without
/// matching its revision. Mutation caught: the skip extended to
/// `approve_override`, silently dropping the binding.
#[tokio::test]
async fn approve_override_does_not_skip_the_document_for_pi() {
    let server = MockServer::start().await;
    let request_xml = "<request id='70000'><state name='review'/>\
         <review state='accepted' by_group='qam-sle'>\
         <history who='qamuser' when='2020-01-01T00:00:00'>\
         <description>Review got accepted</description></history></review></request>";
    Mock::given(method("GET"))
        .and(path("/request/70000"))
        .respond_with(ResponseTemplate::new(200).set_body_string(request_xml))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<status code='ok'/>"))
        .expect(0)
        .mount(&server)
        .await;
    let mut config = Config::default();
    config.teregen_api_v2 = server.uri();
    let osc = Osc::with_factory(config, pi_rrid(), factory_for(server.uri()));

    let err = osc.approve_override(&[], None).await.unwrap_err();
    assert!(
        matches!(
            err,
            ObsError::Verdict(VerdictRefusal::RevisionUnverified { .. })
        ),
        "{err:?}"
    );

    let recorded = StrongEtag::parse("\"b\"");
    let err = osc
        .approve_override(&[], recorded.as_ref())
        .await
        .unwrap_err();
    assert!(
        matches!(err, ObsError::Verdict(VerdictRefusal::Unreadable { .. })),
        "{err:?}"
    );
}

/// The pre-report checks of `approve` run on their own and post nothing.
#[tokio::test]
async fn approve_preflight_checks_groups_and_assignment_without_posting() {
    let server = MockServer::start().await;
    let held = "<request id='70000'><state name='review'/>\
         <action type='maintenance_release'>\
         <source project='SUSE:PI:1.1' package='p'/></action>\
         <review state='accepted' by_group='qam-sle'>\
         <history who='qamuser' when='2020-01-01T00:00:00'>\
         <description>Review got accepted</description></history></review></request>";
    Mock::given(method("GET"))
        .and(path("/request/70000"))
        .respond_with(ResponseTemplate::new(200).set_body_string(held))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<status code='ok'/>"))
        .mount(&server)
        .await;
    let osc = Osc::with_factory(Config::default(), pi_rrid(), factory_for(server.uri()));

    osc.approve_preflight(&[]).await.unwrap();
    let err = osc
        .approve_preflight(&["qam-sle".to_owned()])
        .await
        .unwrap_err();
    assert!(err.to_string().contains("group approval"), "{err}");

    let other = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/request/70000"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "<request id='70000'><state name='review'/>\
             <review state='new' by_group='qam-sle'/></request>",
        ))
        .mount(&other)
        .await;
    let osc = Osc::with_factory(Config::default(), pi_rrid(), factory_for(other.uri()));
    let err = osc.approve_preflight(&[]).await.unwrap_err();
    assert!(err.to_string().contains("not assigned"), "{err}");

    for s in [&server, &other] {
        let posts = s
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method == wiremock::http::Method::POST)
            .count();
        assert_eq!(posts, 0);
    }
}

/// Only open QAM group reviews and the acting user's own open review count:
/// not accepted or declined ones, not the automation groups, not a non-QAM
/// group, not another user's.
#[tokio::test]
async fn review_overview_lists_open_qam_and_automation_groups_and_the_own_user_review() {
    use mtui_datasources::obs::qam::OpenReview;

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/request/70000"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "<request id='70000'><state name='review'/>\
             <review state='accepted' by_group='qam-sle'/>\
             <review state='accepted' by_user='qamuser'/>\
             <review state='new' by_group='qam-cloud'/>\
             <review state='declined' by_group='qam-kernel'/>\
             <review state='new' by_group='qam-auto'/>\
             <review state='new' by_group='qam-openqa'/>\
             <review state='new' by_group='maintenance-team'/>\
             <review state='new' by_user='bob'/>\
             <review state='new' by_user='qamuser'/>\
             <review state='new' by_group='qam-kernel'/></request>",
        ))
        .expect(1)
        .mount(&server)
        .await;

    let osc = Osc::with_factory(Config::default(), pi_rrid(), factory_for(server.uri()));
    let open = osc.review_overview().await.unwrap().open;

    assert_eq!(
        open,
        vec![
            OpenReview::Group("qam-cloud".to_owned()),
            OpenReview::AutomatedGroup("qam-auto".to_owned()),
            OpenReview::AutomatedGroup("qam-openqa".to_owned()),
            OpenReview::User("qamuser".to_owned()),
            OpenReview::Group("qam-kernel".to_owned()),
        ]
    );
}

#[tokio::test]
async fn review_overview_surfaces_a_failed_read() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/request/70000"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;

    let osc = Osc::with_factory(Config::default(), pi_rrid(), factory_for(server.uri()));
    let err = osc.review_overview().await.unwrap_err();
    assert!(matches!(err, ObsError::Api { status: 503, .. }), "{err:?}");
}

#[tokio::test]
async fn reject_happy_path_declines_via_injected_client() {
    // PI reject: preconditions + reject-reason attribute are skipped for PI,
    // so the op GETs the request then POSTs the declined changereviewstate.
    let server = MockServer::start().await;
    let request_xml = "<request id='70000'><state name='review'/>\
         <action type='maintenance_release'>\
         <source project='SUSE:PI:1.1' package='p'/></action>\
         <review state='new' by_group='qam-sle'/></request>";
    Mock::given(method("GET"))
        .and(path("/request/70000"))
        .respond_with(ResponseTemplate::new(200).set_body_string(request_xml))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/request/70000"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<status code='ok'/>"))
        .mount(&server)
        .await;

    let osc = Osc::with_factory(Config::default(), pi_rrid(), factory_for(server.uri()));
    osc.reject(&[], "regression", "broke on boot")
        .await
        .unwrap();
}

/// A Maintenance approve/reject reads the verdict from the document at the
/// configured `teregen_api_v2`, not from any text log.
#[tokio::test]
async fn maintenance_approve_and_reject_read_the_verdict_from_the_configured_teregen() {
    let doc = |verdict: Option<&str>, comment: Option<&str>| {
        let mut doc: serde_json::Value =
            serde_json::from_str(mtui_types::fixtures::MAINTENANCE_OBS).unwrap();
        doc["verdict"] = verdict.into();
        doc["comment"] = comment.into();
        doc.to_string()
    };
    let api = MockServer::start().await;
    let teregen = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/request/56789"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "<request id='56789'><state name='review'/>\
             <action type='maintenance_release'>\
             <source project='SUSE:Maintenance:1' package='p'/></action>\
             <review state='accepted' by_group='qam-sle'>\
             <history who='qamuser' when='2020-01-01T00:00:00'>\
             <description>Review got accepted</description></history></review></request>",
        ))
        .mount(&api)
        .await;
    Mock::given(method("POST"))
        .and(path("/request/56789"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<status code='ok'/>"))
        .mount(&api)
        .await;
    let mut config = Config::default();
    config.teregen_api_v2 = teregen.uri();
    let osc = Osc::with_factory(config, rrid(), factory_for(api.uri()));

    Mock::given(method("GET"))
        .and(path("/reports/SUSE:Maintenance:1:56789"))
        .respond_with(ResponseTemplate::new(200).set_body_string(doc(Some("PASSED"), None)))
        .up_to_n_times(1)
        .mount(&teregen)
        .await;
    osc.approve(&[], None)
        .await
        .expect("PASSED verdict approves");

    Mock::given(method("GET"))
        .and(path("/reports/SUSE:Maintenance:1:56789"))
        .respond_with(ResponseTemplate::new(200).set_body_string(doc(None, None)))
        .mount(&teregen)
        .await;
    let err = osc.approve(&[], None).await.unwrap_err();
    assert!(err.to_string().contains("not PASSED"), "{err}");
    let err = osc.reject(&[], "regression", "m").await.unwrap_err();
    assert!(err.to_string().contains("not FAILED"), "{err}");

    let posts = api
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.method == wiremock::http::Method::POST)
        .count();
    assert_eq!(posts, 1, "only the approved call posts");
}

// --------------------------------------------------------------------------- //
// Never-raise escape hatches through the production Osc::new path             //
// --------------------------------------------------------------------------- //

/// Write a `[<apiurl>]` oscrc section pointing `sshkey` at `key_path`.
fn write_oscrc(
    dir: &std::path::Path,
    apiurl: &str,
    key_path: &std::path::Path,
) -> std::path::PathBuf {
    let oscrc = dir.join("oscrc");
    std::fs::write(
        &oscrc,
        format!(
            "[{apiurl}]\nuser = qamuser\nsshkey = {}\n",
            key_path.display()
        ),
    )
    .unwrap();
    oscrc
}

#[tokio::test]
#[serial_test::serial(osc_config_env)]
// `std::env::set_var`/`remove_var` are `unsafe` in edition 2024; the
// `#[serial(osc_config_env)]` guard makes the mutation exclusive.
#[allow(unsafe_code)]
async fn non_pem_key_yields_logged_failure_not_panic() {
    // Escape hatch #1 (PR#323): the oscrc references an existing-but-garbage
    // key, so the 401 Signature challenge makes the signer fail loading it with
    // a typed ObsError::Config rather than panicking. Discovery is via
    // `$OSC_CONFIG` (process-global → `#[serial]`).
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/request/56789"))
        .respond_with(
            ResponseTemplate::new(401).insert_header("WWW-Authenticate", "Signature realm=\"OBS\""),
        )
        .mount(&server)
        .await;

    let dir = tempfile::TempDir::new().unwrap();
    let key = dir.path().join("id_bad");
    std::fs::write(&key, "this is not a PEM private key\n").unwrap();
    let apiurl = server.uri();
    let oscrc = write_oscrc(dir.path(), &apiurl, &key);

    let mut config = Config::default();
    config.obs_api_url = apiurl;
    // SAFETY: serialised via `#[serial(osc_config_env)]`.
    unsafe { std::env::set_var("OSC_CONFIG", &oscrc) };

    // unassign hits GET request/{id} first, triggering the 401 -> sign -> fail.
    let osc = Osc::new(config, rrid(), http());
    let err = osc.unassign(&[]).await.unwrap_err();
    // SAFETY: still inside the `#[serial(osc_config_env)]` critical section.
    unsafe { std::env::remove_var("OSC_CONFIG") };
    assert!(matches!(err, ObsError::Config(_)), "{err:?}");
}

#[tokio::test]
#[serial_test::serial(osc_config_env)]
// `std::env::set_var`/`remove_var` are `unsafe` in edition 2024; the
// `#[serial(osc_config_env)]` guard makes the mutation exclusive.
#[allow(unsafe_code)]
async fn expanduser_oscrc_yields_logged_failure_not_panic() {
    // Escape hatch #2 (PR#323): `$OSC_CONFIG` is honoured verbatim and
    // `~`-expanded, and with or without `$HOME` the reader never panics — it
    // expands, or leaves `~` in place, and the missing file becomes a typed
    // ObsError::NoCredentials. The no-home half is unit-tested in `obs::oscrc`;
    // this asserts the facade folds it into a logged Err.
    let config = Config::default();
    // SAFETY: serialised via `#[serial(osc_config_env)]`.
    unsafe { std::env::set_var("OSC_CONFIG", "~/.oscrc-mtui-rs-facade-test-does-not-exist") };
    let osc = Osc::new(config, rrid(), http());
    let err = osc.comment("hi").await.unwrap_err();
    // SAFETY: still inside the `#[serial(osc_config_env)]` critical section.
    unsafe { std::env::remove_var("OSC_CONFIG") };
    assert!(matches!(err, ObsError::NoCredentials(_)), "{err:?}");
}

/// Nothing configured and a broken setup are told apart: a missing section is
/// `NoCredentials`, a configured key that does not exist is `Config`.
/// Mutation caught: either fault folded into the other variant.
#[tokio::test]
#[serial_test::serial(osc_config_env)]
// `std::env::set_var`/`remove_var` are `unsafe` in edition 2024; the
// `#[serial(osc_config_env)]` guard makes the mutation exclusive.
#[allow(unsafe_code)]
async fn missing_credentials_and_a_broken_key_are_distinct() {
    let dir = tempfile::TempDir::new().unwrap();
    let oscrc = write_oscrc(
        dir.path(),
        "https://api.example.invalid",
        &dir.path().join("id_missing"),
    );
    let mut config = Config::default();
    // SAFETY: serialised via `#[serial(osc_config_env)]`.
    unsafe { std::env::set_var("OSC_CONFIG", &oscrc) };

    config.obs_api_url = "https://other.example.invalid".to_owned();
    let no_section = Osc::new(config.clone(), rrid(), http())
        .comment("hi")
        .await
        .unwrap_err();
    config.obs_api_url = "https://api.example.invalid".to_owned();
    let no_key = Osc::new(config, rrid(), http())
        .comment("hi")
        .await
        .unwrap_err();
    // SAFETY: still inside the `#[serial(osc_config_env)]` critical section.
    unsafe { std::env::remove_var("OSC_CONFIG") };

    assert!(
        matches!(no_section, ObsError::NoCredentials(_)),
        "{no_section:?}"
    );
    assert!(
        matches!(&no_key, ObsError::Config(m) if m.contains("does not exist")),
        "{no_key:?}"
    );
}

/// `[obs] write_timeout` reaches the production client: a comment answered
/// after 4 s times out at the configured 1 s rather than waiting it out.
#[tokio::test]
#[serial_test::serial(osc_config_env)]
// `std::env::set_var`/`remove_var` are `unsafe` in edition 2024; the
// `#[serial(osc_config_env)]` guard makes the mutation exclusive.
#[allow(unsafe_code)]
async fn configured_write_timeout_bounds_a_write() {
    let server = unpooled_server().await;
    Mock::given(method("POST"))
        .and(path("/comments/request/56789"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(4)))
        .mount(&server)
        .await;

    let dir = tempfile::TempDir::new().unwrap();
    let apiurl = server.uri();
    let key = dir.path().join("id_unused");
    std::fs::write(&key, "never read: no 401 is served\n").unwrap();
    let oscrc = write_oscrc(dir.path(), &apiurl, &key);

    let mut config = Config::default();
    config.obs_api_url = apiurl;
    config.obs_write_timeout = 1;
    // SAFETY: serialised via `#[serial(osc_config_env)]`.
    unsafe { std::env::set_var("OSC_CONFIG", &oscrc) };
    let err = Osc::new(config, rrid(), http())
        .comment("hi")
        .await
        .unwrap_err();
    // SAFETY: still inside the `#[serial(osc_config_env)]` critical section.
    unsafe { std::env::remove_var("OSC_CONFIG") };
    assert!(err.to_string().contains("(read timeout)"), "{err}");
}

/// Operations on one `Osc` share the learned realm: only the first call pays
/// the challenge. Mutation caught: `run` not attaching the cache (4 requests).
#[tokio::test]
#[serial_test::serial(osc_config_env)]
// `std::env::set_var`/`remove_var` are `unsafe` in edition 2024; the
// `#[serial(osc_config_env)]` guard makes the mutation exclusive.
#[allow(unsafe_code)]
async fn osc_ops_share_the_realm() {
    use wiremock::matchers::header_exists;

    let server = MockServer::start().await;
    let request = "<request id='70000'><state name='review'/>\
         <action type='maintenance_release'>\
         <source project='SUSE:PI:1.1' package='p'/></action>\
         <review state='accepted' by_group='qam-sle'>\
         <history who='qamuser' when='2020-01-01T00:00:00'>\
         <description>Review got accepted</description></history></review></request>";
    Mock::given(method("GET"))
        .and(path("/request/70000"))
        .and(header_exists("authorization"))
        .respond_with(ResponseTemplate::new(200).set_body_string(request))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/request/70000"))
        .respond_with(
            ResponseTemplate::new(401).insert_header("WWW-Authenticate", "Signature realm=\"OBS\""),
        )
        .mount(&server)
        .await;

    let dir = tempfile::TempDir::new().unwrap();
    let apiurl = server.uri();
    let key =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/obs/id_ed25519");
    let oscrc = write_oscrc(dir.path(), &apiurl, &key);

    let mut config = Config::default();
    config.obs_api_url = apiurl;
    // SAFETY: serialised via `#[serial(osc_config_env)]`.
    unsafe { std::env::set_var("OSC_CONFIG", &oscrc) };
    let osc = Osc::new(config, pi_rrid(), http());
    let first = osc.approve_preflight(&[]).await;
    let second = osc.request_gate().await;
    // SAFETY: still inside the `#[serial(osc_config_env)]` critical section.
    unsafe { std::env::remove_var("OSC_CONFIG") };

    first.unwrap();
    second.unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
}

#[test]
fn lone_surrogate_body_is_rejected_at_the_json_boundary() {
    // Escape hatch #3 (PR#323): a lone surrogate in an MCP-supplied body cannot
    // reach the facade to panic on encode — `String`/`&str` cannot hold one and
    // serde_json refuses to decode `\ud800` without a low surrogate. This pins
    // that boundary guarantee.
    let json = r#""\ud800""#;
    let decoded: Result<String, _> = serde_json::from_str(json);
    assert!(
        decoded.is_err(),
        "serde_json must reject a lone surrogate before it reaches the facade"
    );
}

// --------------------------------------------------------------------------- //
// #594: the operation rides the injected transport, never one of its own      //
// --------------------------------------------------------------------------- //

/// A config whose own TLS posture cannot be built into a client, so a
/// transport re-derived from `config.ssl_verify` cannot carry the operation.
/// (A rebuild with a hard-coded posture would; the pooled-connection test
/// below is what rules that out.)
fn config_with_unbuildable_posture(apiurl: &str) -> Config {
    let mut config = Config::default();
    config.obs_api_url = apiurl.to_owned();
    config.ssl_verify = SslVerify::CaBundle("/nonexistent/mtui-594-ca.pem".into());
    // Premise guard: a client built from this config must fail, or the
    // assertions below could pass with a transport rebuilt from `config`.
    assert!(
        matches!(
            HttpClient::new(VerifyPolicy::from_config(&config.ssl_verify)),
            Err(HttpError::CaBundle { .. })
        ),
        "premise gone: the fixture posture builds a client"
    );
    config
}

#[tokio::test]
#[serial_test::serial(osc_config_env)]
// `std::env::set_var`/`remove_var` are `unsafe` in edition 2024; the
// `#[serial(osc_config_env)]` guard makes the mutation exclusive.
#[allow(unsafe_code)]
async fn comment_uses_the_injected_http_client_not_one_rebuilt_from_config() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/comments/request/56789"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<ok/>"))
        .mount(&server)
        .await;

    let dir = tempfile::TempDir::new().unwrap();
    let key = dir.path().join("id_unused");
    std::fs::write(&key, "never read: no 401 is served\n").unwrap();
    let apiurl = server.uri();
    let oscrc = write_oscrc(dir.path(), &apiurl, &key);
    let osc = Osc::new(config_with_unbuildable_posture(&apiurl), rrid(), http());
    // SAFETY: serialised via `#[serial(osc_config_env)]`.
    unsafe { std::env::set_var("OSC_CONFIG", &oscrc) };

    let res = osc.comment("hi").await;
    // SAFETY: still inside the `#[serial(osc_config_env)]` critical section.
    unsafe { std::env::remove_var("OSC_CONFIG") };

    res.expect("the comment rides the injected transport");
    let posts = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.method == wiremock::http::Method::POST)
        .count();
    assert_eq!(posts, 1, "exactly one comment POST");
}

#[tokio::test]
#[serial_test::serial(osc_config_env)]
// `std::env::set_var`/`remove_var` are `unsafe` in edition 2024; the
// `#[serial(osc_config_env)]` guard makes the mutation exclusive.
#[allow(unsafe_code)]
async fn assign_precondition_get_uses_the_injected_http_client() {
    // One server plays both the OBS API and the qam.suse.de reports host; the
    // testreport GET is the hop that used to build a second client of its own.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/request/56789"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "<request id='56789'><state name='review'/>\
             <action type='maintenance_release'>\
             <source project='SUSE:Maintenance:1' package='p'/></action>\
             <review state='new' by_group='qam-sle'/></request>",
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/SUSE:Maintenance:1:56789/log"))
        .respond_with(ResponseTemplate::new(200).set_body_string("SUMMARY: PASSED\n"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/request"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<collection/>"))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/request/56789"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<status code='ok'/>"))
        .mount(&server)
        .await;

    let dir = tempfile::TempDir::new().unwrap();
    let key = dir.path().join("id_unused");
    std::fs::write(&key, "never read: no 401 is served\n").unwrap();
    let apiurl = server.uri();
    let oscrc = write_oscrc(dir.path(), &apiurl, &key);
    let mut config = config_with_unbuildable_posture(&apiurl);
    config.reports_url = apiurl.clone();
    let osc = Osc::new(config, rrid(), http());
    // SAFETY: serialised via `#[serial(osc_config_env)]`.
    unsafe { std::env::set_var("OSC_CONFIG", &oscrc) };

    let res = osc.assign(&["qam-sle".to_owned()], false, false).await;
    // SAFETY: still inside the `#[serial(osc_config_env)]` critical section.
    unsafe { std::env::remove_var("OSC_CONFIG") };

    res.expect("the testreport GET rides the injected transport");
    let received = server.received_requests().await.unwrap();
    assert!(
        received
            .iter()
            .any(|r| r.url.path() == "/SUSE:Maintenance:1:56789/log"),
        "the testreport precondition GET was never made"
    );
    assert!(
        received
            .iter()
            .any(|r| r.method == wiremock::http::Method::POST && r.url.path() == "/request/56789"),
        "the assignreview POST was never made"
    );
}

#[tokio::test]
#[serial_test::serial(osc_config_env)]
// `std::env::set_var`/`remove_var` are `unsafe` in edition 2024; the
// `#[serial(osc_config_env)]` guard makes the mutation exclusive.
#[allow(unsafe_code)]
async fn comment_rides_the_injected_clients_pooled_connection() {
    use super::keepalive_host::{counting_host, warm_pool};

    // The one shape the unbuildable-posture guard cannot catch: a rebuild
    // with a hard-coded posture. Only the injected client owns the warm
    // pooled connection, so a second socket means a second client. A comment
    // rides the transport's write client, so the warm-up is a first comment.
    let api = counting_host("<ok/>").await;
    let http = http();
    warm_pool(&http, &api).await;

    let dir = tempfile::TempDir::new().unwrap();
    let key = dir.path().join("id_unused");
    std::fs::write(&key, "never read: no 401 is served\n").unwrap();
    let oscrc = write_oscrc(dir.path(), &api.base, &key);
    let mut config = Config::default();
    config.obs_api_url = api.base.clone();
    // SAFETY: serialised via `#[serial(osc_config_env)]`.
    unsafe { std::env::set_var("OSC_CONFIG", &oscrc) };

    let first = Osc::new(config.clone(), rrid(), http.clone())
        .comment("hi")
        .await;
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    let res = Osc::new(config, rrid(), http).comment("hi").await;
    // SAFETY: still inside the `#[serial(osc_config_env)]` critical section.
    unsafe { std::env::remove_var("OSC_CONFIG") };

    first.expect("the first comment rides the injected transport");
    res.expect("the comment rides the injected transport");
    assert_eq!(
        api.accepts(),
        2,
        "the second comment opened its own connection instead of reusing the pool"
    );
}
