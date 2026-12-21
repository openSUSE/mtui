//! Integration + golden-fixture tests for the openQA / QAM Dashboard overview
//! search.
//!
//! The HTTP-facing tests use `wiremock`; the heuristic tests replay the
//! vendored `.log` / `.matches` fixture pairs, which are the byte-for-byte
//! parity signal for the `TESTSUITE_*` constants copied verbatim from the
//! oqa-search tool.

use std::path::{Path, PathBuf};

use super::log_capture::capture_logs;
use mtui_datasources::oqa_search::search::{
    aggregated_updates, build_checks, extract_test_results, fetch_job_groups, get_incident_info,
    incident_info, incident_jobs, scenario_history, single_incidents, summarize_test_results,
};
use mtui_datasources::oqa_search::{BuildOutcome, Scenario};
use mtui_datasources::{GroupResult, HttpClient, IncidentKey, VerifyPolicy, VersionResult};
use mtui_types::UpdateSource;
use wiremock::matchers::{method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn client() -> HttpClient {
    HttpClient::new(VerifyPolicy::Default(true)).expect("client builds")
}

/// A `ruoqa::Client` for the openQA-targeted entry points
/// (`single_incidents`/`aggregated_updates`/`incident_jobs`), pointed at
/// `server_uri` with credential discovery disabled (`config_paths(vec![])`)
/// so tests are hermetic.
fn oqa_client(server_uri: &str) -> ruoqa::Client {
    let transport =
        HttpClient::openqa_transport(VerifyPolicy::Default(true)).expect("transport builds");
    ruoqa::ClientBuilder::new()
        .server(server_uri)
        .http_client(transport)
        .config_paths(vec![])
        .retry(ruoqa::RetryPolicy::default().max_retries(0).deadline(None))
        .build()
        .expect("ruoqa client builds")
}

/// Fetch the job groups once, then run [`single_incidents`] on them.
async fn single_incidents_of(
    server_uri: &str,
    build: &str,
    versions: &[String],
    max_parallel: usize,
) -> Vec<VersionResult> {
    let oqa = oqa_client(server_uri);
    let groups = fetch_job_groups(&oqa).await;
    single_incidents(&oqa, groups.as_ref(), build, versions, max_parallel).await
}

/// Fetch the job groups once, then run [`aggregated_updates`] on them.
async fn aggregated_updates_of(
    server_uri: &str,
    incident_id: &str,
    versions: &[String],
    days: u32,
    groups_wanted: &[String],
    max_parallel: usize,
) -> Vec<GroupResult> {
    let oqa = oqa_client(server_uri);
    let groups = fetch_job_groups(&oqa).await;
    aggregated_updates(
        &oqa,
        groups.as_ref(),
        incident_id,
        versions,
        days,
        groups_wanted,
        max_parallel,
    )
    .await
}

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/oqa_search")
}

// A job-group JSON object.
fn job_group(id: i64, name: &str) -> serde_json::Value {
    serde_json::json!({"id": id, "name": name, "template": "tpl"})
}

/// Mount the `/api/v1/job_groups` endpoint returning the given groups.
async fn mount_job_groups(server: &MockServer, groups: Vec<serde_json::Value>) {
    Mock::given(method("GET"))
        .and(path("/api/v1/job_groups"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::Value::Array(groups)))
        .mount(server)
        .await;
}

// --- single_incidents ---

#[tokio::test]
async fn single_incidents_passed() {
    let server = MockServer::start().await;
    mount_job_groups(
        &server,
        vec![
            job_group(490, "SLE 15 SP5 Core Incidents"),
            job_group(521, "SLE 12 SP4 TERADATA Core Incidents"),
        ],
    )
    .await;
    // Both running and failed overview queries return empty -> PASSED.
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs/overview"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&server)
        .await;

    let rows = single_incidents_of(&server.uri(), ":12358:bash", &["15-SP5".to_string()], 4).await;

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].version, "15-SP5");
    assert_eq!(rows[0].status, "passed");
    assert!(
        rows[0]
            .url
            .starts_with(&format!("{}/tests/overview", server.uri()))
    );
    assert!(rows[0].url.contains("groupid=490"));
}

#[tokio::test]
async fn single_incidents_failed_counts_jobs() {
    let server = MockServer::start().await;
    mount_job_groups(&server, vec![job_group(490, "SLE 15 SP5 Core Incidents")]).await;

    // query_version_status hits the overview endpoint twice (running, failed);
    // wiremock ignores registration order, so distinguish by the state params.
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs/overview"))
        .and(query_param("state", "running"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs/overview"))
        .and(query_param("result", "failed"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!([{"id": 1}, {"id": 2}, {"id": 3}])),
        )
        .mount(&server)
        .await;

    let rows = single_incidents_of(&server.uri(), ":12358:bash", &["15-SP5".to_string()], 4).await;
    assert_eq!(rows[0].status, "failed");
    assert_eq!(rows[0].failed_count, 3);
}

#[tokio::test]
async fn single_incidents_unknown_version_records_note() {
    let server = MockServer::start().await;
    mount_job_groups(&server, vec![job_group(490, "SLE 15 SP5 Core Incidents")]).await;

    let rows = single_incidents_of(&server.uri(), ":12358:bash", &["99-SP99".to_string()], 4).await;
    assert_eq!(rows[0].status, "missing");
    assert_eq!(
        rows[0].note,
        "no openQA job group found for version 99-SP99"
    );
}

#[tokio::test]
async fn single_incidents_lookup_failure_is_an_error_row_per_version() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/job_groups"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let versions = ["15-SP5".to_string(), "12-SP5".to_string()];
    let rows = single_incidents_of(&server.uri(), ":12358:bash", &versions, 4).await;

    assert_eq!(rows.len(), 2);
    for (row, version) in rows.iter().zip(&versions) {
        assert_eq!(&row.version, version);
        assert_eq!(row.status, "error");
        assert!(row.note.contains("job-group lookup failed"), "{}", row.note);
        assert!(!row.note.contains("Not a valid version"), "{}", row.note);
    }
    let reqs = server.received_requests().await.unwrap();
    assert!(
        reqs.iter().all(|r| r.url.path() == "/api/v1/job_groups"),
        "no per-version query after a failed lookup"
    );
}

#[tokio::test]
async fn single_incidents_query_failure_is_an_error_row() {
    let server = MockServer::start().await;
    mount_job_groups(&server, vec![job_group(490, "SLE 15 SP5 Core Incidents")]).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs/overview"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let rows = single_incidents_of(&server.uri(), ":12358:bash", &["15-SP5".to_string()], 4).await;

    assert_eq!(rows[0].status, "error");
    assert!(
        rows[0].note.contains("openQA query failed"),
        "{}",
        rows[0].note
    );
}

#[tokio::test]
async fn single_incidents_teradata_uses_base_version_in_url() {
    let server = MockServer::start().await;
    mount_job_groups(
        &server,
        vec![job_group(106, "SLE 12 SP3 TERADATA Core Incidents")],
    )
    .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs/overview"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&server)
        .await;

    let rows = single_incidents_of(
        &server.uri(),
        ":12358:bash",
        &["12-SP3-TERADATA".to_string()],
        4,
    )
    .await;

    assert_eq!(rows[0].version, "12-SP3-TERADATA");
    // URL uses the *base* version, not the TERADATA-suffixed one.
    assert!(rows[0].url.contains("version=12-SP3&"));
    assert!(!rows[0].url.contains("TERADATA"));
}

// --- aggregated_updates ---

#[tokio::test]
async fn aggregated_updates_skips_excluded_versions() {
    let server = MockServer::start().await;
    mount_job_groups(
        &server,
        vec![job_group(367, "Core Maintenance Updates 15-SP5")],
    )
    .await;

    let out = aggregated_updates_of(
        &server.uri(),
        "12358",
        &["15-SP4-TERADATA".to_string(), "16.0".to_string()],
        5,
        &["core".to_string()],
        4,
    )
    .await;
    assert!(out.is_empty());
}

#[tokio::test]
async fn aggregated_updates_finds_matching_build() {
    let server = MockServer::start().await;
    mount_job_groups(
        &server,
        vec![job_group(367, "Core Maintenance Updates 15-SP5")],
    )
    .await;

    // The unfiltered per-day query gets the lowest priority so the more
    // specific running/failed mocks below win (wiremock: lower number = higher
    // priority, default 5).
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs/overview"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([{"id": 999}])))
        .with_priority(10)
        .mount(&server)
        .await;
    // Job-issues lookup for job 999 -> includes 12358 (match).
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs/999"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "job": {"settings": {"INCIDENT_TEST_ISSUES": "12358,12359"}}
        })))
        .mount(&server)
        .await;
    // Both empty -> PASSED. These carry the state/result params, so at the
    // default priority they out-rank the priority-10 mock above.
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs/overview"))
        .and(query_param("state", "running"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs/overview"))
        .and(query_param("result", "failed"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&server)
        .await;

    let out = aggregated_updates_of(
        &server.uri(),
        "12358",
        &["15-SP5".to_string()],
        5,
        &["core".to_string()],
        4,
    )
    .await;

    assert_eq!(out.len(), 1);
    let group = &out[0];
    assert_eq!(group.group, "core");
    assert_eq!(group.versions.len(), 1);
    assert_eq!(group.versions[0].version, "15-SP5");
    assert_eq!(group.versions[0].status, "passed");
}

#[tokio::test]
async fn aggregated_updates_missing_after_window() {
    let server = MockServer::start().await;
    mount_job_groups(
        &server,
        vec![job_group(367, "Core Maintenance Updates 15-SP5")],
    )
    .await;
    // Every per-day query returns empty -> exhaust the window.
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs/overview"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&server)
        .await;

    let out = aggregated_updates_of(
        &server.uri(),
        "12358",
        &["15-SP5".to_string()],
        3,
        &["core".to_string()],
        4,
    )
    .await;
    let row = &out[0].versions[0];
    assert_eq!(row.status, "missing");
    assert!(row.note.contains("in the last 3 days"));
}

#[tokio::test]
async fn aggregated_updates_preserves_group_and_version_order() {
    let server = MockServer::start().await;
    mount_job_groups(
        &server,
        vec![
            job_group(367, "Core Maintenance Updates 15-SP5"),
            job_group(368, "Public Cloud Maintenance Updates 15-SP5"),
        ],
    )
    .await;
    // Everything resolves to "missing" after the window; the small delay lets
    // the fan-out overlap so an out-of-order completion would surface.
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs/overview"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!([]))
                .set_delay(std::time::Duration::from_millis(20)),
        )
        .mount(&server)
        .await;

    let out = aggregated_updates_of(
        &server.uri(),
        "12358",
        &["15-SP5".to_string(), "15-SP4".to_string()],
        2,
        &["core".to_string(), "cloud".to_string()],
        8,
    )
    .await;

    // Groups in `groups_wanted` order; versions in filtered-input order.
    assert_eq!(out.len(), 2);
    assert_eq!(out[0].group, "core");
    assert_eq!(out[1].group, "cloud");
    for group in &out {
        assert_eq!(group.versions.len(), 2);
        assert_eq!(group.versions[0].version, "15-SP5");
        assert_eq!(group.versions[1].version, "15-SP4");
    }
}

#[tokio::test]
async fn aggregated_updates_lookup_failure_is_an_error_row_per_group_and_version() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/job_groups"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let out = aggregated_updates_of(
        &server.uri(),
        "12358",
        &["15-SP5".to_string(), "15-SP4".to_string()],
        5,
        &["core".to_string(), "cloud".to_string()],
        4,
    )
    .await;

    assert_eq!(out.len(), 2);
    assert_eq!(out[0].group, "core");
    assert_eq!(out[1].group, "cloud");
    for group in &out {
        assert_eq!(group.versions.len(), 2);
        for row in &group.versions {
            assert_eq!(row.status, "error");
            assert!(row.note.contains("job-group lookup failed"), "{}", row.note);
        }
    }
}

#[tokio::test]
async fn aggregated_updates_query_failure_is_an_error_row() {
    let server = MockServer::start().await;
    mount_job_groups(
        &server,
        vec![job_group(367, "Core Maintenance Updates 15-SP5")],
    )
    .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs/overview"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([{"id": 999}])))
        .with_priority(10)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs/999"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "job": {"settings": {"INCIDENT_TEST_ISSUES": "12358"}}
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs/overview"))
        .and(query_param("state", "running"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let out = aggregated_updates_of(
        &server.uri(),
        "12358",
        &["15-SP5".to_string()],
        5,
        &["core".to_string()],
        4,
    )
    .await;

    let row = &out[0].versions[0];
    assert_eq!(row.status, "error");
    assert!(row.note.contains("openQA query failed"), "{}", row.note);
}

#[tokio::test]
async fn aggregated_updates_lookup_failure_still_skips_excluded_versions() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/job_groups"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let out = aggregated_updates_of(
        &server.uri(),
        "12358",
        &["16.0".to_string()],
        5,
        &["core".to_string()],
        4,
    )
    .await;

    assert!(out.is_empty());
}

// --- build_checks ---

const HTML_INDEX: &str = r#"
<html><body>
<a href="bash.SUSE_SLE-15-SP5_Update.x86_64.log">log1</a>
<a href="bash.SUSE_SLE-15-SP5_Update.aarch64.log">log2</a>
<a href="other-package.log">unrelated</a>
<a href="README.txt">no-log</a>
</body></html>
"#;

const LOG_SHORT: &str =
    "\n[   12s] === 5 tests passed ===\n[   13s] some other line\n[   14s] 100% tests passed\n";

fn log_long() -> String {
    [
        "[   12s] === run start ===",
        "[   13s] 5 tests passed",
        "[   14s] 6 tests passed",
        "[   15s] 7 tests passed",
        "[   16s] 8 tests passed",
        "[   17s] 9 tests passed",
        "[   18s] === run end ===",
    ]
    .join("\n")
}

const BUILD_CHECKS_PATH: &str = "/testreports/SUSE:Maintenance:12358:199773/build_checks";

#[tokio::test]
async fn build_checks_filters_logs_by_package_and_parses() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(BUILD_CHECKS_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_string(HTML_INDEX))
        .mount(&server)
        .await;
    for arch in ["x86_64", "aarch64"] {
        Mock::given(method("GET"))
            .and(path(format!(
                "{BUILD_CHECKS_PATH}/bash.SUSE_SLE-15-SP5_Update.{arch}.log"
            )))
            .respond_with(ResponseTemplate::new(200).set_body_string(LOG_SHORT))
            .mount(&server)
            .await;
    }

    let out = build_checks(
        &client(),
        "Maintenance",
        "12358",
        199773,
        &["bash".to_string()],
        &server.uri(),
        None,
        4,
    )
    .await;

    assert_eq!(out.len(), 2);
    assert!(out.iter().all(|e| e.summary.is_empty()));
    assert!(out.iter().all(|e| !e.matches.is_empty()));
}

#[tokio::test]
async fn build_checks_folds_long_match_lists() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(BUILD_CHECKS_PATH))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(r#"<a href="bash.x86_64.log">x</a>"#),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{BUILD_CHECKS_PATH}/bash.x86_64.log")))
        .respond_with(ResponseTemplate::new(200).set_body_string(log_long()))
        .mount(&server)
        .await;

    let out = build_checks(
        &client(),
        "Maintenance",
        "12358",
        199773,
        &["bash".to_string()],
        &server.uri(),
        None,
        4,
    )
    .await;
    assert_eq!(out.len(), 1);
    assert!(!out[0].summary.is_empty());
    assert_eq!(out[0].matches.len(), 2);
}

#[tokio::test]
async fn build_checks_index_404_returns_empty() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(BUILD_CHECKS_PATH))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    let out = build_checks(
        &client(),
        "Maintenance",
        "12358",
        199773,
        &["bash".to_string()],
        &server.uri(),
        None,
        4,
    )
    .await;
    assert!(out.is_empty());
}

#[tokio::test]
async fn build_checks_filters_multiple_packages() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(BUILD_CHECKS_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_string(HTML_INDEX))
        .mount(&server)
        .await;
    // Delay the *first* link's log longest so, under concurrent fetching, it
    // completes last — proving the output is re-ordered back to link order.
    Mock::given(method("GET"))
        .and(path(format!(
            "{BUILD_CHECKS_PATH}/bash.SUSE_SLE-15-SP5_Update.x86_64.log"
        )))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(LOG_SHORT)
                .set_delay(std::time::Duration::from_millis(120)),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!(
            "{BUILD_CHECKS_PATH}/bash.SUSE_SLE-15-SP5_Update.aarch64.log"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_string(LOG_SHORT))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{BUILD_CHECKS_PATH}/other-package.log")))
        .respond_with(ResponseTemplate::new(200).set_body_string(LOG_SHORT))
        .mount(&server)
        .await;

    let out = build_checks(
        &client(),
        "Maintenance",
        "12358",
        199773,
        &["bash".to_string(), "other-package".to_string()],
        &server.uri(),
        None,
        4,
    )
    .await;
    assert_eq!(out.len(), 3);
    // Output preserves the HTML link order, not the (delayed) completion order.
    assert!(
        out[0]
            .url
            .ends_with("bash.SUSE_SLE-15-SP5_Update.x86_64.log")
    );
    assert!(
        out[1]
            .url
            .ends_with("bash.SUSE_SLE-15-SP5_Update.aarch64.log")
    );
    assert!(out[2].url.ends_with("other-package.log"));
}

#[tokio::test]
async fn build_checks_matches_flavored_python_package_to_source_log() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(BUILD_CHECKS_PATH))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(r#"<a href="python-ecdsa.x86_64.log">x</a>"#),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{BUILD_CHECKS_PATH}/python-ecdsa.x86_64.log")))
        .respond_with(ResponseTemplate::new(200).set_body_string(LOG_SHORT))
        .mount(&server)
        .await;

    let out = build_checks(
        &client(),
        "Maintenance",
        "12358",
        199773,
        &["python313-ecdsa".to_string()],
        &server.uri(),
        None,
        4,
    )
    .await;
    assert_eq!(out.len(), 1);
    assert!(out[0].url.ends_with("python-ecdsa.x86_64.log"));
}

// --- get_incident_info ---

fn smelt_key(number: &str) -> IncidentKey {
    IncidentKey::derive(number, UpdateSource::Obs, None).expect("smelt keys always derive")
}

#[tokio::test]
async fn get_incident_info_returns_build_and_versions() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/incident_settings/12358"))
        .and(query_param("project", "SUSE:Maintenance:12358"))
        .and(query_param("type", "smelt"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {"settings": {"BUILD": ":12358:bash", "DISTRI": "sle"}, "version": "15-SP5", "flavor": "Server-DVD-Incidents"},
            {"settings": {"BUILD": ":12358:bash", "DISTRI": "sle"}, "version": "15-SP4", "flavor": "Server-DVD-Incidents"},
            {"settings": {"BUILD": ":12358:bash", "DISTRI": "sle"}, "version": "12-SP3", "flavor": "Server-TERADATA"}
        ])))
        .mount(&server)
        .await;

    let (build, versions) = get_incident_info(&client(), &server.uri(), &smelt_key("12358"))
        .await
        .expect("ok");
    assert_eq!(build, ":12358:bash");
    let versions = versions.expect("some versions");
    assert!(versions.contains(&"12-SP3-TERADATA".to_string()));
    assert!(versions.contains(&"15-SP4".to_string()));
    assert!(versions.contains(&"15-SP5".to_string()));
}

#[tokio::test]
async fn get_incident_info_no_builds_falls_back_to_package_name() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/incident_settings/12358"))
        .and(query_param("project", "SUSE:Maintenance:12358"))
        .and(query_param("type", "smelt"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/incidents/12358"))
        .and(query_param("project", "SUSE:Maintenance:12358"))
        .and(query_param("type", "smelt"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"packages": ["bash"]})),
        )
        .mount(&server)
        .await;

    let (build, versions) = get_incident_info(&client(), &server.uri(), &smelt_key("12358"))
        .await
        .expect("ok");
    assert_eq!(build, ":12358:bash");
    assert!(versions.is_none());
}

#[tokio::test]
async fn get_incident_info_sends_the_git_project_and_type() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/incident_settings/8938"))
        .and(query_param("project", "products/SLFO"))
        .and(query_param("type", "git"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {"settings": {"BUILD": ":git:8938:bash", "DISTRI": "sle"}, "version": "16.0", "flavor": "Online-Increments"}
        ])))
        .mount(&server)
        .await;

    let key = IncidentKey::derive(
        "8938",
        UpdateSource::Git,
        Some("https://src.suse.de/products/SLFO/pulls/8938"),
    )
    .expect("key derives");
    let (build, versions) = get_incident_info(&client(), &server.uri(), &key)
        .await
        .expect("ok");
    assert_eq!(build, ":git:8938:bash");
    assert_eq!(versions, Some(vec!["16.0".to_string()]));
}

// --- incident_jobs ---

/// Serves `body` as the only page of `/api/v1/jobs`: the request without
/// `before` gets it, and any follow-up page (with `before`) is empty, as
/// openQA answers past the oldest job.
async fn mount_single_page(server: &MockServer, body: serde_json::Value) {
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs"))
        .and(query_param_is_missing("before"))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs"))
        .and(|req: &wiremock::Request| req.url.query_pairs().any(|(k, _)| k == "before"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "jobs": [] })))
        .mount(server)
        .await;
}

#[tokio::test]
async fn incident_jobs_drops_obsoleted_by_default() {
    let server = MockServer::start().await;
    mount_single_page(
        &server,
        serde_json::json!({
            "jobs": [
                {"id": 1, "test": "fips_smoke", "result": "passed", "settings": {"ARCH": "s390x"}},
                {"id": 2, "test": "ha_2nodes", "result": "failed", "settings": {"ARCH": "s390x"}},
                {"id": 3, "test": "old_run", "result": "obsoleted", "settings": {"ARCH": "x86_64"}}
            ]
        }),
    )
    .await;

    let found = incident_jobs(&oqa_client(&server.uri()), ":git:5137:libica", false)
        .await
        .expect("ok");
    assert!(found.complete);
    let rows = found.jobs;
    let results: Vec<&str> = rows.iter().map(|r| r.result.as_str()).collect();
    assert_eq!(results, vec!["failed", "passed"]);
    let failed = rows.iter().find(|r| r.result == "failed").unwrap();
    assert_eq!(failed.test, "ha_2nodes");
    assert_eq!(failed.arch, "s390x");
    assert_eq!(failed.url, format!("{}/t2", server.uri()));
}

#[tokio::test]
async fn incident_jobs_include_obsoleted() {
    let server = MockServer::start().await;
    mount_single_page(
        &server,
        serde_json::json!({
            "jobs": [{"id": 3, "test": "x", "result": "obsoleted", "settings": {"ARCH": "x86_64"}}]
        }),
    )
    .await;
    let found = incident_jobs(&oqa_client(&server.uri()), ":b", true)
        .await
        .expect("ok");
    assert!(found.complete);
    let rows = found.jobs;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].result, "obsoleted");
}

/// `FLAVOR`, `VERSION` and `MACHINE` come from the job settings; a job
/// without them yields empty strings rather than failing (#643).
#[tokio::test]
async fn incident_jobs_read_flavor_version_machine_from_settings() {
    let server = MockServer::start().await;
    mount_single_page(
        &server,
        serde_json::json!({
            "jobs": [
                {"id": 1, "test": "a", "result": "passed", "settings": {
                    "ARCH": "x86_64", "FLAVOR": "Server-DVD-Incidents",
                    "VERSION": "15-SP6", "MACHINE": "64bit"
                }},
                {"id": 2, "test": "b", "result": "passed", "settings": {"ARCH": "x86_64"}}
            ]
        }),
    )
    .await;
    let found = incident_jobs(&oqa_client(&server.uri()), ":b", false)
        .await
        .expect("ok");
    assert!(found.complete);
    let rows = found.jobs;
    let full = rows.iter().find(|r| r.test == "a").unwrap();
    assert_eq!(full.flavor, "Server-DVD-Incidents");
    assert_eq!(full.version, "15-SP6");
    assert_eq!(full.machine, "64bit");
    let bare = rows.iter().find(|r| r.test == "b").unwrap();
    assert_eq!(
        (
            bare.flavor.as_str(),
            bare.version.as_str(),
            bare.machine.as_str()
        ),
        ("", "", "")
    );
}

/// One openQA job of scenario `test` on `machine`.
fn oqa_job(id: i64, test: &str, machine: &str, result: &str) -> serde_json::Value {
    serde_json::json!({
        "id": id, "test": test, "result": result, "state": "done",
        "settings": {
            "DISTRI": "sle", "VERSION": "15-SP6", "FLAVOR": "Server-DVD-Incidents",
            "ARCH": "x86_64", "MACHINE": machine
        }
    })
}

/// #643: by default only the newest job of each scenario (DISTRI, VERSION,
/// FLAVOR, ARCH, TEST, MACHINE) is listed, as openQA's `latest=1`; earlier
/// attempts come back in `superseded`. `every_attempt` lists everything.
#[tokio::test]
async fn incident_jobs_keeps_the_newest_job_of_each_scenario() {
    let server = MockServer::start().await;
    // The page after the lowest id (10) is empty, as openQA answers it.
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs"))
        .and(query_param("before", "10"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "jobs": [] })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs"))
        .and(query_param_is_missing("before"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            // Deliberately not newest first: the order openQA sends must not matter.
            "jobs": [
                oqa_job(10, "install", "64bit", "failed"),
                oqa_job(30, "install", "64bit", "passed"),
                oqa_job(20, "install", "64bit", "incomplete"),
                // Same test on another MACHINE is another scenario.
                oqa_job(15, "install", "uefi", "failed"),
                // Newest of its scenario but obsoleted: dropped by default.
                oqa_job(40, "boot", "64bit", "obsoleted"),
            ]
        })))
        .mount(&server)
        .await;

    let found = incident_jobs(&oqa_client(&server.uri()), ":b", false)
        .await
        .expect("ok");
    let ids = |rows: &[mtui_datasources::JobResult]| {
        let mut ids: Vec<String> = rows.iter().map(|r| r.url.clone()).collect();
        ids.sort();
        ids
    };
    let uri = server.uri();
    assert_eq!(
        ids(&found.jobs),
        vec![format!("{uri}/t15"), format!("{uri}/t30")]
    );
    assert_eq!(
        found
            .superseded
            .iter()
            .map(|r| r.url.clone())
            .collect::<Vec<_>>(),
        vec![format!("{uri}/t20"), format!("{uri}/t10")],
        "earlier attempts, newest first"
    );
    assert!(found.complete);

    let every = incident_jobs(&oqa_client(&server.uri()), ":b", true)
        .await
        .expect("ok");
    assert_eq!(every.jobs.len(), 5);
    assert!(every.superseded.is_empty());
}

/// A fake openQA `/api/v1/jobs` for a build of `total` jobs with ids
/// `1..=total`, paging like openQA: newest first, `limit` jobs below `before`.
/// The other fields make it misbehave the ways a server might.
#[derive(Default)]
struct PagedJobs {
    total: i64,
    /// Serve at most this many jobs per page, whatever `limit` asks for.
    cap: Option<usize>,
    /// Ignore `before`, so every request returns the first page.
    ignore_before: bool,
    /// List each page oldest first instead of newest first.
    reverse_pages: bool,
    /// Leave the `id` out of every job.
    no_ids: bool,
}

impl PagedJobs {
    fn new(total: i64) -> Self {
        Self {
            total,
            ..Self::default()
        }
    }
}

impl wiremock::Respond for PagedJobs {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let param = |key: &str| {
            request
                .url
                .query_pairs()
                .find(|(k, _)| k == key)
                .and_then(|(_, v)| v.parse::<i64>().ok())
        };
        let limit = usize::try_from(param("limit").unwrap_or(1000)).unwrap();
        let limit = self.cap.map_or(limit, |cap| limit.min(cap));
        let before = param("before").filter(|_| !self.ignore_before);
        let top = before.map_or(self.total, |b| b - 1);
        let mut jobs: Vec<_> = (1..=top)
            .rev()
            .take(limit)
            .map(|id| {
                let mut job = oqa_job(id, &format!("t{id}"), "64bit", "passed");
                if self.no_ids {
                    job.as_object_mut().unwrap().remove("id");
                }
                job
            })
            .collect();
        if self.reverse_pages {
            jobs.reverse();
        }
        ResponseTemplate::new(200).set_body_json(serde_json::json!({ "jobs": jobs }))
    }
}

/// #643: every page is read, continuing with `before=<lowest id>`, so a
/// build with more jobs than one page is listed in full.
#[tokio::test]
async fn incident_jobs_reads_every_page() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs"))
        .respond_with(PagedJobs::new(450))
        .mount(&server)
        .await;

    let found = incident_jobs(&oqa_client(&server.uri()), ":b", false)
        .await
        .expect("ok");

    assert_eq!(found.jobs.len(), 450);
    assert!(found.complete);
    let requests = server.received_requests().await.unwrap();
    let before_params: Vec<Option<String>> = requests
        .iter()
        .map(|r| {
            r.url
                .query_pairs()
                .find(|(k, _)| k == "before")
                .map(|(_, v)| v.into_owned())
        })
        .collect();
    assert_eq!(
        before_params,
        vec![
            None,
            Some("251".into()),
            Some("51".into()),
            Some("1".into())
        ]
    );
    assert!(
        requests
            .iter()
            .all(|r| r.url.query().unwrap().contains(&format!(
                "limit={}",
                mtui_datasources::oqa_search::JOBS_PAGE_SIZE
            ))),
        "every request is limited to one page"
    );
}

/// #643: past `MAX_INCIDENT_JOBS` the oldest jobs are not read, and the
/// result says so instead of silently listing a truncated build.
#[tokio::test]
async fn incident_jobs_marks_a_build_past_the_read_limit_incomplete() {
    let max = i64::try_from(mtui_datasources::oqa_search::MAX_INCIDENT_JOBS).unwrap();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs"))
        .respond_with(PagedJobs::new(max + 1))
        .mount(&server)
        .await;

    let found = incident_jobs(&oqa_client(&server.uri()), ":b", false)
        .await
        .expect("ok");
    assert_eq!(found.jobs.len() as i64, max);
    assert!(!found.complete);

    // Exactly the limit is complete: the page after it comes back empty.
    let exact = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs"))
        .respond_with(PagedJobs::new(max))
        .mount(&exact)
        .await;
    let found = incident_jobs(&oqa_client(&exact.uri()), ":b", false)
        .await
        .expect("ok");
    assert!(found.complete);
}

#[tokio::test]
async fn incident_jobs_empty_build_makes_no_request() {
    // A falsy build short-circuits with no HTTP call (no server needed).
    let rows = incident_jobs(&oqa_client("https://openqa.invalid"), "", false)
        .await
        .expect("ok");
    assert!(rows.jobs.is_empty());
    assert!(rows.complete);
}

/// `OqaSearchError`'s `From<ruoqa::Error>` conversion never leaks a credential
/// embedded in a server-controlled `Location` header (a cross-origin
/// redirect `ruoqa` refuses to follow but whose error message embeds both
/// URLs). `ruoqa` >= 0.1.4 redacts both itself; pins the exact `***` marker,
/// not just credential absence, so a `ruoqa 0.1.3` downgrade (raw URLs) turns
/// this red. Mirrors
/// `openqa.rs::try_get_jobs_error_never_leaks_a_credential_from_a_redirect_location`
/// for the `oqa_search` call sites migrated in Phase 2.
#[tokio::test]
async fn incident_jobs_error_never_leaks_a_credential_from_a_redirect_location() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("Location", "https://alice:s3cret@evil.example.com/x"),
        )
        .mount(&server)
        .await;

    let err = incident_jobs(&oqa_client(&server.uri()), ":git:5137:libica", false)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.ends_with("to a different origin https://***@evil.example.com/x"),
        "expected the redacted redirect target, got: {err}"
    );
}

// --- Golden-fixture heuristic tests (parity with the vendored .matches) ---

/// Pair each `.log` with its sibling arch-named `.matches` file.
fn fixture_pairs(package: &str) -> Vec<(PathBuf, PathBuf)> {
    let pkg_dir = fixtures_dir().join(package);
    let mut logs: Vec<PathBuf> = std::fs::read_dir(&pkg_dir)
        .expect("fixture dir")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("log"))
        .collect();
    logs.sort();
    logs.into_iter()
        .map(|log| {
            // "...x86_64.log" -> stem "...x86_64" -> arch after the last '.'.
            let stem = log.file_stem().unwrap().to_str().unwrap();
            let arch = stem.rsplit('.').next().unwrap();
            let matches = pkg_dir.join(format!("{arch}.matches"));
            assert!(matches.exists(), "missing matches fixture for {log:?}");
            (log, matches)
        })
        .collect()
}

#[test]
fn extract_test_results_real_logs() {
    for package in ["iniparser", "rust"] {
        for (log_path, matches_path) in fixture_pairs(package) {
            let log_text = std::fs::read_to_string(&log_path).expect("read log");
            let expected: Vec<String> = std::fs::read_to_string(&matches_path)
                .expect("read matches")
                .lines()
                .map(str::to_string)
                .collect();
            let actual = extract_test_results(&log_text, None);
            assert_eq!(
                actual,
                expected,
                "heuristic drift for {package} / {:?}",
                log_path.file_name().unwrap()
            );
        }
    }
}

#[test]
fn extract_test_results_rust_folds_via_summarize() {
    let log_path = fixtures_dir().join("rust/rust1.95.SUSE_SLE-15-SP3_Update_test.aarch64.log");
    let log_text = std::fs::read_to_string(&log_path).expect("read log");
    let matches = extract_test_results(&log_text, None);
    assert!(
        matches.len() > 4,
        "expected the aarch64 fixture to produce >4 matches"
    );
    let summary = summarize_test_results(&matches);
    assert!(summary.contains("more results"));
    assert!(!summary.contains("0 passed"));
    assert!(summary.contains("0 failed"));
}

// --- 0mop.7: parallelization oracles ---
//
// These pin the two invariants of the bounded-concurrent fan-out: exact request
// counts (no extra/duplicate fetches introduced by concurrency) and observable
// overlap under the bound (proving the fetches actually run in parallel). The
// request-count assert is the authoritative gate; the timing assert uses a
// generous margin against the sequential lower bound to stay non-flaky.

/// Mount the empty running + failed overview endpoints so every version resolves
/// to PASSED, delaying each response by `delay` to make overlap observable.
async fn mount_passing_overview(server: &MockServer, delay: std::time::Duration) {
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs/overview"))
        .and(query_param("state", "running"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!([]))
                .set_delay(delay),
        )
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs/overview"))
        .and(query_param("result", "failed"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!([]))
                .set_delay(delay),
        )
        .mount(server)
        .await;
}

#[tokio::test]
async fn single_incidents_request_count_is_exact() {
    let server = MockServer::start().await;
    mount_job_groups(
        &server,
        vec![
            job_group(490, "SLE 15 SP5 Core Incidents"),
            job_group(491, "SLE 15 SP4 Core Incidents"),
            job_group(492, "SLE 12 SP5 Core Incidents"),
        ],
    )
    .await;
    mount_passing_overview(&server, std::time::Duration::ZERO).await;

    let versions = [
        "15-SP5".to_string(),
        "15-SP4".to_string(),
        "12-SP5".to_string(),
    ];
    let rows = single_incidents_of(&server.uri(), ":12358:bash", &versions, 4).await;
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|r| r.status == "passed"));
    // Output order matches the input order regardless of completion order.
    assert_eq!(rows[0].version, "15-SP5");
    assert_eq!(rows[1].version, "15-SP4");
    assert_eq!(rows[2].version, "12-SP5");

    // Exactly one job_groups fetch + two overview fetches (running + failed) per
    // version. No dedup regression, no extra fetches from concurrency.
    let reqs = server.received_requests().await.unwrap();
    let job_groups = reqs
        .iter()
        .filter(|r| r.url.path() == "/api/v1/job_groups")
        .count();
    let overview = reqs
        .iter()
        .filter(|r| r.url.path() == "/api/v1/jobs/overview")
        .count();
    assert_eq!(job_groups, 1, "job_groups fetched once");
    assert_eq!(overview, 2 * versions.len(), "2 overview GETs per version");
}

#[tokio::test]
async fn single_incidents_runs_versions_concurrently() {
    let server = MockServer::start().await;
    mount_job_groups(
        &server,
        vec![
            job_group(490, "SLE 15 SP5 Core Incidents"),
            job_group(491, "SLE 15 SP4 Core Incidents"),
            job_group(492, "SLE 12 SP5 Core Incidents"),
            job_group(493, "SLE 12 SP4 Core Incidents"),
        ],
    )
    .await;
    let delay = std::time::Duration::from_millis(100);
    mount_passing_overview(&server, delay).await;

    let versions = [
        "15-SP5".to_string(),
        "15-SP4".to_string(),
        "12-SP5".to_string(),
        "12-SP4".to_string(),
    ];
    // 4 versions × 2 delayed GETs = 8 delayed requests. Within a version the two
    // GETs are tokio::join!ed (~1 delay); across versions they overlap under the
    // bound. Sequential lower bound would be 8×delay = 800ms; bounded-parallel
    // (bound ≥ 4) is closer to ~2×delay. Assert well under the sequential bound.
    let start = std::time::Instant::now();
    let rows = single_incidents_of(&server.uri(), ":12358:bash", &versions, 8).await;
    let elapsed = start.elapsed();

    assert_eq!(rows.len(), 4);
    assert!(rows.iter().all(|r| r.status == "passed"));
    assert!(
        elapsed < delay * 6,
        "expected concurrent fan-out well under the {}ms sequential bound, took {elapsed:?}",
        (delay * 8).as_millis(),
    );
}

#[tokio::test]
async fn single_incidents_respects_bound_of_one() {
    let server = MockServer::start().await;
    mount_job_groups(
        &server,
        vec![
            job_group(490, "SLE 15 SP5 Core Incidents"),
            job_group(491, "SLE 15 SP4 Core Incidents"),
        ],
    )
    .await;
    let delay = std::time::Duration::from_millis(80);
    mount_passing_overview(&server, delay).await;

    let versions = ["15-SP5".to_string(), "15-SP4".to_string()];
    // bound=1 serialises the two versions. Each version join!s its 2 GETs (~1
    // delay), so serialised ≈ 2×delay while bound≥2 would be ≈ 1×delay. Assert
    // it takes at least the serialised lower bound.
    let start = std::time::Instant::now();
    let rows = single_incidents_of(&server.uri(), ":12358:bash", &versions, 1).await;
    let elapsed = start.elapsed();

    assert_eq!(rows.len(), 2);
    assert!(
        elapsed >= delay + delay / 2,
        "bound=1 should serialise the two versions, took {elapsed:?}",
    );
}

/// #431: `build_checks` builds its log URLs from `[url] testreports`, which is
/// taken from config verbatim (no validation strips userinfo), so a credentialed
/// value reaches this WARN — visible at the *default* log level, unlike the
/// DEBUG-only leaks elsewhere.
#[tokio::test]
async fn build_check_log_failure_warns_without_the_credential() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(BUILD_CHECKS_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_string(HTML_INDEX))
        .expect(1)
        .mount(&server)
        .await;
    // The log itself is deliberately not mounted: wiremock answers 404, so
    // `fetch_url_content` fails and the warn arm runs.

    let url_qam = server.uri().replace("http://", "http://alice:s3cret@");
    let mut out = Vec::new();
    let logs = capture_logs(|| async {
        out = build_checks(
            &client(),
            "Maintenance",
            "12358",
            199773,
            &["bash".to_string()],
            &url_qam,
            None,
            4,
        )
        .await;
    })
    .await;

    // Anti-vacuity: the unavailable-log arm is what produced these rows.
    assert_eq!(out.len(), 2, "the index must yield two matching logs");
    let line = logs
        .lines()
        .find(|l| l.contains("build_check log"))
        .unwrap_or_else(|| panic!("the unavailable-log arm never ran: {logs}"));
    assert!(!line.contains("s3cret"), "warn leaked credential: {line}");
    assert!(
        line.contains("***@127.0.0.1"),
        "warn lost its sanitized URL context: {line}"
    );
}

/// Runs `incident_jobs` against `responder`; returns the result and the
/// number of requests it made.
async fn incident_jobs_with(
    responder: PagedJobs,
) -> (mtui_datasources::oqa_search::IncidentJobs, usize) {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs"))
        .respond_with(responder)
        .mount(&server)
        .await;
    let found = incident_jobs(&oqa_client(&server.uri()), ":b", false)
        .await
        .expect("ok");
    let requests = server.received_requests().await.unwrap().len();
    (found, requests)
}

/// A server that returns fewer jobs per page than asked is still read to the
/// end: paging stops at an empty page, not at a short one.
#[tokio::test]
async fn incident_jobs_reads_past_short_pages() {
    let (found, requests) = incident_jobs_with(PagedJobs {
        cap: Some(50),
        ..PagedJobs::new(120)
    })
    .await;
    assert_eq!(found.jobs.len(), 120);
    assert!(found.complete);
    assert_eq!(requests, 4, "pages of 50, 50, 20, then the empty page");
}

/// A server that ignores `before` cannot be paged: the result is incomplete
/// and the same page is not read forever.
#[tokio::test]
async fn incident_jobs_marks_a_stalled_paging_incomplete() {
    let (found, requests) = incident_jobs_with(PagedJobs {
        ignore_before: true,
        ..PagedJobs::new(450)
    })
    .await;
    assert_eq!(
        found.jobs.len(),
        200,
        "the repeated page is not listed twice"
    );
    assert!(!found.complete);
    assert_eq!(requests, 2);
}

/// A page without job ids cannot be continued, so the result is incomplete.
#[tokio::test]
async fn incident_jobs_marks_a_page_without_ids_incomplete() {
    let (found, requests) = incident_jobs_with(PagedJobs {
        no_ids: true,
        ..PagedJobs::new(450)
    })
    .await;
    assert!(!found.complete);
    assert!(found.jobs.is_empty(), "jobs without an id are not listed");
    assert_eq!(requests, 1);
}

/// Past the limit the newest jobs are kept, even when the limit falls inside
/// a page that lists its jobs oldest first.
#[tokio::test]
async fn incident_jobs_keeps_the_newest_jobs_past_the_limit() {
    let max = i64::try_from(mtui_datasources::oqa_search::MAX_INCIDENT_JOBS).unwrap();
    let (found, _) = incident_jobs_with(PagedJobs {
        cap: Some(150),
        reverse_pages: true,
        ..PagedJobs::new(max + 100)
    })
    .await;
    assert!(!found.complete);
    assert_eq!(found.jobs.len() as i64, max);
    let oldest_kept = found
        .jobs
        .iter()
        .map(|j| j.url.rsplit("/t").next().unwrap().parse::<i64>().unwrap())
        .min();
    assert_eq!(oldest_kept, Some(101), "jobs 1..=100 are the oldest");
}

/// #643 review: an obsoleted newest job does not hide the scenario. The newest
/// non-obsoleted attempt is listed, and obsoleted jobs are not counted as
/// earlier attempts.
#[tokio::test]
async fn incident_jobs_lists_the_newest_non_obsoleted_attempt() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs"))
        .and(query_param_is_missing("before"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "jobs": [
                oqa_job(30, "install", "64bit", "obsoleted"),
                oqa_job(20, "install", "64bit", "failed"),
                oqa_job(15, "install", "64bit", "obsoleted"),
                oqa_job(10, "install", "64bit", "passed"),
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs"))
        .and(query_param("before", "10"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "jobs": [] })))
        .mount(&server)
        .await;

    let found = incident_jobs(&oqa_client(&server.uri()), ":b", false)
        .await
        .expect("ok");
    let uri = server.uri();
    let urls = |rows: &[mtui_datasources::JobResult]| {
        rows.iter().map(|r| r.url.clone()).collect::<Vec<_>>()
    };
    assert_eq!(urls(&found.jobs), vec![format!("{uri}/t20")]);
    assert_eq!(urls(&found.superseded), vec![format!("{uri}/t10")]);
    assert!(found.complete);
}

/// The job group is not part of the scenario key, as in openQA's
/// `latest_jobs`: the same scenario in two groups is listed once.
#[tokio::test]
async fn incident_jobs_scenario_key_ignores_the_group() {
    let mut in_core = oqa_job(20, "install", "64bit", "passed");
    in_core["group"] = "Core".into();
    let mut in_ha = oqa_job(10, "install", "64bit", "failed");
    in_ha["group"] = "HA".into();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs"))
        .and(query_param_is_missing("before"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "jobs": [in_core, in_ha] })),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs"))
        .and(query_param("before", "10"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "jobs": [] })))
        .mount(&server)
        .await;

    let found = incident_jobs(&oqa_client(&server.uri()), ":b", false)
        .await
        .expect("ok");
    assert_eq!(found.jobs.len(), 1);
    assert_eq!(found.superseded.len(), 1);
}

/// A job without an id is skipped: it has no link and cannot be
/// de-duplicated. The other jobs of the page are still listed.
#[tokio::test]
async fn incident_jobs_skip_jobs_without_an_id() {
    let server = MockServer::start().await;
    let mut no_id = oqa_job(0, "no_id", "64bit", "failed");
    no_id.as_object_mut().unwrap().remove("id");
    mount_single_page(
        &server,
        serde_json::json!({ "jobs": [oqa_job(20, "install", "64bit", "passed"), no_id] }),
    )
    .await;
    let found = incident_jobs(&oqa_client(&server.uri()), ":b", true)
        .await
        .expect("ok");
    let urls: Vec<String> = found.jobs.iter().map(|r| r.url.clone()).collect();
    assert_eq!(urls, vec![format!("{}/t20", server.uri())]);
    assert!(found.complete);
}

/// A response without a `jobs` list after the first page leaves the result
/// incomplete; on the first page it means the build has no jobs.
#[tokio::test]
async fn incident_jobs_missing_jobs_key_mid_paging_is_incomplete() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs"))
        .and(query_param_is_missing("before"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "jobs": [oqa_job(20, "install", "64bit", "passed")]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs"))
        .and(query_param("before", "20"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(&server)
        .await;
    let found = incident_jobs(&oqa_client(&server.uri()), ":b", false)
        .await
        .expect("ok");
    assert_eq!(found.jobs.len(), 1);
    assert!(!found.complete);

    let empty = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(&empty)
        .await;
    let found = incident_jobs(&oqa_client(&empty.uri()), ":b", false)
        .await
        .expect("ok");
    assert!(found.jobs.is_empty());
    assert!(found.complete);
}

/// The build-check URL is shown and exported into the report document, and
/// `[url] testreports` may carry credentials: they are masked where the row is
/// built, and the rest of the URL is kept as it was requested.
#[tokio::test]
async fn build_check_urls_carry_no_credential() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(BUILD_CHECKS_PATH))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(r#"<a href="bash.x86_64.log">x</a>"#),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{BUILD_CHECKS_PATH}/bash.x86_64.log")))
        .respond_with(ResponseTemplate::new(200).set_body_string(LOG_SHORT))
        .mount(&server)
        .await;

    let url_qam = server.uri().replace("http://", "http://alice:p$a(s;s@");
    let out = build_checks(
        &client(),
        "Maintenance",
        "12358",
        199773,
        &["bash".to_string()],
        &url_qam,
        None,
        4,
    )
    .await;

    assert_eq!(out.len(), 1);
    assert!(!out[0].matches.is_empty(), "the log must have been read");
    assert_eq!(
        out[0].url,
        format!(
            "{}{BUILD_CHECKS_PATH}/bash.x86_64.log",
            server.uri().replace("http://", "http://***@")
        )
    );
}

/// The `/` and `\` a URL parser skips after `http://` hide no credential
/// from the shown URL.
#[tokio::test]
async fn build_check_urls_carry_no_credential_past_leading_slashes() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(BUILD_CHECKS_PATH))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(r#"<a href="bash.x86_64.log">x</a>"#),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{BUILD_CHECKS_PATH}/bash.x86_64.log")))
        .respond_with(ResponseTemplate::new(200).set_body_string(LOG_SHORT))
        .mount(&server)
        .await;

    for credentials in ["http:///alice:password@", "http://\\/alice:password@"] {
        let url_qam = server.uri().replace("http://", credentials);
        let out = build_checks(
            &client(),
            "Maintenance",
            "12358",
            199773,
            &["bash".to_string()],
            &url_qam,
            None,
            4,
        )
        .await;

        assert_eq!(out.len(), 1, "{credentials:?}");
        assert!(!out[0].matches.is_empty(), "{credentials:?}: log not read");
        assert_eq!(
            out[0].url,
            format!(
                "{}{BUILD_CHECKS_PATH}/bash.x86_64.log",
                server.uri().replace("http://", "http://***@")
            )
        );
    }
}

/// The version label is the Dashboard's text; it must not start a log record.
#[tokio::test]
async fn unknown_version_warns_on_one_sanitized_line() {
    let server = MockServer::start().await;
    mount_job_groups(&server, vec![job_group(490, "SLE 15 SP5 Core Incidents")]).await;

    let version = "99-SP99\nforged \u{1b}[31mrecord\u{9b}2J\u{202e}".to_string();
    let logs = capture_logs(|| async {
        single_incidents_of(&server.uri(), ":12358:bash", &[version], 4).await;
    })
    .await;

    let line = logs
        .lines()
        .find(|l| l.starts_with("no openQA job group"))
        .unwrap_or_else(|| panic!("the missing-group arm never ran: {logs:?}"));
    assert_eq!(
        line,
        "no openQA job group found for version 99-SP99\\nforged record"
    );
}

/// As above, for the aggregated scan's failed-query line.
#[tokio::test]
async fn aggregated_query_failure_logs_the_version_on_one_line() {
    let server = MockServer::start().await;
    mount_job_groups(
        &server,
        vec![job_group(367, "Core Maintenance Updates 15-SP5")],
    )
    .await;
    // The overview query is not mounted, so every day's query fails.

    let version = "15-SP5\nforged \u{1b}[31mrecord\u{9b}2J\u{202e}".to_string();
    let logs = capture_logs(|| async {
        aggregated_updates_of(
            &server.uri(),
            "12358",
            &[version],
            1,
            &["core".to_string()],
            4,
        )
        .await;
    })
    .await;

    let line = logs
        .lines()
        .find(|l| l.starts_with("aggregated query for"))
        .unwrap_or_else(|| panic!("the failed-query arm never ran: {logs:?}"));
    assert!(
        line.starts_with("aggregated query for 15-SP5\\nforged record/"),
        "{line:?}"
    );
    assert!(!line.contains(['\u{1b}', '\u{9b}', '\u{202e}']), "{line:?}");
}

// --- failed modules and scenario history ---

/// Each listed job names its `failed` modules and carries openQA's `reason`;
/// a job the listing gives no module list for has unknown failed modules,
/// not an empty list.
#[tokio::test]
async fn incident_jobs_name_failed_modules_and_keep_the_reason() {
    let server = MockServer::start().await;
    let job = |id: i64, test: &str, extra: serde_json::Value| {
        let mut job = oqa_job(id, test, "64bit", "failed");
        job.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        job
    };
    mount_single_page(
        &server,
        serde_json::json!({
            "jobs": [
                job(1, "modules", serde_json::json!({"modules": [
                    {"name": "boot", "category": "x", "result": "passed"},
                    {"name": "zypper_lr", "category": "x", "result": "failed"},
                    {"name": "soft", "category": "x", "result": "softfailed"},
                    {"name": "yast", "category": "x", "result": "failed"}
                ]})),
                job(2, "none_failed", serde_json::json!({
                    "modules": [], "reason": "the reason openQA gives"
                })),
                job(3, "no_list", serde_json::json!({})),
                job(4, "empty_reason", serde_json::json!({"modules": [], "reason": ""})),
                job(5, "null_reason", serde_json::json!({"modules": [], "reason": null})),
            ]
        }),
    )
    .await;

    let found = incident_jobs(&oqa_client(&server.uri()), ":b", false)
        .await
        .expect("ok");
    let by_test = |t: &str| found.jobs.iter().find(|j| j.test == t).unwrap();
    assert_eq!(
        by_test("modules").failed_modules,
        Some(vec!["zypper_lr".to_owned(), "yast".to_owned()])
    );
    assert_eq!(by_test("modules").reason, None);
    assert_eq!(by_test("none_failed").failed_modules, Some(Vec::new()));
    assert_eq!(
        by_test("none_failed").reason.as_deref(),
        Some("the reason openQA gives")
    );
    assert_eq!(by_test("no_list").failed_modules, None);
    // An absent `reason` is not one openQA gave as empty.
    assert_eq!(by_test("no_list").reason, None);
    assert_eq!(by_test("empty_reason").reason.as_deref(), Some(""));
    assert_eq!(by_test("null_reason").reason.as_deref(), Some(""));
    assert_eq!(by_test("no_list").distri, "sle");
}

/// The update's own build names.
fn own(builds: &[&str]) -> std::collections::BTreeSet<String> {
    builds.iter().map(|b| (*b).to_owned()).collect()
}

/// The scenario of [`oqa_job`] on `64bit`.
fn history_scenario() -> Scenario {
    Scenario {
        distri: "sle".into(),
        version: "15-SP6".into(),
        flavor: "Server-DVD-Incidents".into(),
        arch: "x86_64".into(),
        test: "install".into(),
        machine: "64bit".into(),
    }
}

/// An [`oqa_job`] of `install` on `machine` in `build`, in `state`.
fn build_job(id: i64, build: &str, machine: &str, result: &str, state: &str) -> serde_json::Value {
    let mut job = oqa_job(id, "install", machine, result);
    job["state"] = state.into();
    if !build.is_empty() {
        job["settings"]["BUILD"] = build.into();
    }
    job
}

/// The update's own build is left out, a build counts once by its newest
/// finished non-obsoleted job, another scenario's job is dropped even when the
/// server sends it, and builds come newest first.
#[tokio::test]
async fn scenario_history_counts_each_other_build_once() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs"))
        .and(query_param("distri", "sle"))
        .and(query_param("version", "15-SP6"))
        .and(query_param("flavor", "Server-DVD-Incidents"))
        .and(query_param("arch", "x86_64"))
        .and(query_param("test", "install"))
        .and(query_param("machine", "64bit"))
        .and(query_param_is_missing("build"))
        .and(query_param_is_missing("before"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "jobs": [
                build_job(90, ":own", "64bit", "failed", "done"),
                build_job(85, ":own2", "64bit", "failed", "done"),
                build_job(80, "", "64bit", "failed", "done"),
                build_job(77, "", "uefi", "failed", "done"),
                build_job(75, "D", "uefi", "failed", "done"),
                build_job(70, "C", "64bit", "none", "running"),
                build_job(60, "B", "64bit", "obsoleted", "cancelled"),
                build_job(50, "B", "64bit", "passed", "done"),
                build_job(40, "B", "64bit", "failed", "done"),
                build_job(30, "C", "64bit", "failed", "done"),
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs"))
        .and(query_param("before", "30"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "jobs": [] })))
        .mount(&server)
        .await;

    let history = scenario_history(
        &oqa_client(&server.uri()),
        &history_scenario(),
        &own(&[":own", ":own2"]),
        10,
    )
    .await
    .expect("ok");
    let uri = server.uri();
    assert_eq!(
        history.builds,
        vec![
            BuildOutcome {
                build: "B".into(),
                result: "passed".into(),
                url: format!("{uri}/t50")
            },
            BuildOutcome {
                build: "C".into(),
                result: "failed".into(),
                url: format!("{uri}/t30")
            },
        ]
    );
    assert_eq!(history.jobs_read, 10);
    // The build-less job of another scenario is not this scenario's.
    assert_eq!(history.jobs_without_build, 1);
    assert!(history.complete);
}

/// Reading stops at `max_builds` builds: the page that found them is the last
/// one asked for.
#[tokio::test]
async fn scenario_history_stops_at_max_builds() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs"))
        .and(query_param_is_missing("before"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "jobs": [
                build_job(30, "C", "64bit", "passed", "done"),
                build_job(20, "B", "64bit", "failed", "done"),
                build_job(10, "A", "64bit", "passed", "done"),
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs"))
        .and(query_param("before", "10"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "jobs": [] })))
        .expect(0)
        .mount(&server)
        .await;

    let history = scenario_history(
        &oqa_client(&server.uri()),
        &history_scenario(),
        &own(&[":own"]),
        2,
    )
    .await
    .expect("ok");
    let builds: Vec<&str> = history.builds.iter().map(|b| b.build.as_str()).collect();
    assert_eq!(builds, vec!["C", "B"]);
    assert!(history.complete);
}

/// Paging that cannot continue (a server ignoring `before`) ends incomplete
/// with the builds found so far; a failing server is an error, not an empty
/// history.
#[tokio::test]
async fn scenario_history_says_when_not_every_job_was_read() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "jobs": [build_job(10, "A", "64bit", "passed", "done")]
        })))
        .mount(&server)
        .await;
    let history = scenario_history(
        &oqa_client(&server.uri()),
        &history_scenario(),
        &own(&[":own"]),
        5,
    )
    .await
    .expect("ok");
    assert_eq!(history.builds.len(), 1);
    assert_eq!(history.jobs_read, 1);
    assert!(!history.complete);

    let broken = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&broken)
        .await;
    assert!(
        scenario_history(
            &oqa_client(&broken.uri()),
            &history_scenario(),
            &own(&[":own"]),
            5
        )
        .await
        .is_err()
    );
}

/// An empty setting is not sent as a filter, whose meaning to openQA no
/// capture shows; jobs are still matched on it here.
#[tokio::test]
async fn scenario_history_omits_empty_settings_from_the_query() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs"))
        .and(query_param_is_missing("machine"))
        .and(query_param("test", "install"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "jobs": [
                build_job(20, "B", "64bit", "failed", "done"),
                build_job(10, "A", "", "passed", "done"),
            ]
        })))
        .mount(&server)
        .await;
    let scenario = Scenario {
        machine: String::new(),
        ..history_scenario()
    };
    let history = scenario_history(&oqa_client(&server.uri()), &scenario, &own(&[":own"]), 5)
        .await
        .expect("ok");
    let builds: Vec<&str> = history.builds.iter().map(|b| b.build.as_str()).collect();
    assert_eq!(builds, vec!["A"]);
}

/// Scenario settings are URL-encoded: `+`, a space, `&` and `#` reach openQA
/// as the values themselves.
#[tokio::test]
async fn scenario_history_encodes_the_settings() {
    let server = MockServer::start().await;
    let scenario = Scenario {
        version: "15 SP6+".into(),
        flavor: "A&B#c".into(),
        test: "t+1 2".into(),
        ..history_scenario()
    };
    let mut job = build_job(10, "A", "64bit", "passed", "done");
    job["test"] = "t+1 2".into();
    job["settings"]["VERSION"] = "15 SP6+".into();
    job["settings"]["FLAVOR"] = "A&B#c".into();
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs"))
        .and(query_param("version", "15 SP6+"))
        .and(query_param("flavor", "A&B#c"))
        .and(query_param("test", "t+1 2"))
        .and(query_param("machine", "64bit"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "jobs": [job] })),
        )
        .mount(&server)
        .await;
    let history = scenario_history(&oqa_client(&server.uri()), &scenario, &own(&[":own"]), 1)
        .await
        .expect("the encoded request matched");
    assert_eq!(history.builds.len(), 1);
}

/// Every build name the incident's settings carry is the update's own.
#[tokio::test]
async fn incident_info_names_every_build_of_the_incident() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/incident_settings/12358"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {"settings": {"BUILD": ":12358:bash", "DISTRI": "sle"}, "version": "15-SP5", "flavor": "Server-DVD-Incidents"},
            {"settings": {"BUILD": ":12358:bash-2", "DISTRI": "sle"}, "version": "15-SP4", "flavor": "Server-DVD-Incidents"}
        ])))
        .mount(&server)
        .await;
    let info = incident_info(&client(), &server.uri(), &smelt_key("12358"))
        .await
        .expect("ok");
    assert_eq!(info.build, ":12358:bash");
    assert_eq!(info.builds, own(&[":12358:bash", ":12358:bash-2"]));
}

/// A history read that cannot connect names the cause without the request
/// URL, whose six scenario filters would push the cause past a row's cap.
#[tokio::test]
async fn scenario_history_names_a_connection_failure_without_the_url() {
    let err = scenario_history(
        &oqa_client("http://127.0.0.1:1"),
        &history_scenario(),
        &own(&[":own"]),
        5,
    )
    .await
    .expect_err("nothing listens on port 1")
    .to_string();
    assert!(
        err.starts_with("openQA/Dashboard request failed: could not connect: "),
        "{err}"
    );
    assert!(!err.contains("/api/v1/jobs"), "{err}");
}

/// A JSON history page cut short reads as a parse failure, not as an empty
/// reason.
#[tokio::test]
async fn scenario_history_names_an_unreadable_page() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw("{\"jobs\": [{\"id\": 1", "application/json"),
        )
        .mount(&server)
        .await;
    let err = scenario_history(
        &oqa_client(&server.uri()),
        &history_scenario(),
        &own(&[":own"]),
        5,
    )
    .await
    .expect_err("the page is not JSON")
    .to_string();
    assert!(err.contains("failed to parse response body"), "{err}");
}

/// A history reply without a `jobs` list is an error: the update's own job
/// is of the scenario, so a working server lists at least one job.
#[tokio::test]
async fn scenario_history_refuses_a_reply_without_a_job_list() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(&server)
        .await;
    let err = scenario_history(
        &oqa_client(&server.uri()),
        &history_scenario(),
        &own(&[":own"]),
        5,
    )
    .await
    .expect_err("no job list")
    .to_string();
    assert_eq!(
        err,
        "openQA/Dashboard request failed: openQA sent no job list"
    );

    // A later page without a list fails the read too, not only the first.
    let paged = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs"))
        .and(query_param_is_missing("before"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "jobs": [build_job(10, "A", "64bit", "passed", "done")]
        })))
        .mount(&paged)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs"))
        .and(query_param("before", "10"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(&paged)
        .await;
    let err = scenario_history(
        &oqa_client(&paged.uri()),
        &history_scenario(),
        &own(&[":own"]),
        5,
    )
    .await
    .expect_err("no job list on page 2")
    .to_string();
    assert_eq!(
        err,
        "openQA/Dashboard request failed: openQA sent no job list"
    );
}

/// An empty first page lists not even the update's own job of the scenario,
/// so it is an error, not an empty history.
#[tokio::test]
async fn scenario_history_refuses_an_empty_first_page() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/jobs"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "jobs": [] })))
        .mount(&server)
        .await;
    let err = scenario_history(
        &oqa_client(&server.uri()),
        &history_scenario(),
        &own(&[":own"]),
        5,
    )
    .await
    .expect_err("empty first page")
    .to_string();
    assert_eq!(
        err,
        "openQA/Dashboard request failed: openQA listed no job of the scenario"
    );
}
