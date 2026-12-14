//! Low-level read-only HTTP client for the QEM Dashboard API.
//!
//! Every endpoint is a thin GET-to-JSON wrapper over the shared [`HttpClient`].
//! Any transport, non-2xx or JSON-parse failure is logged at `debug` and folded
//! into `None` (`incident`) or an empty `Vec` (the list endpoints), so the
//! caller sees the same "no data" shape whether the dashboard was unreachable
//! or genuinely empty.

use std::time::Duration;

use mtui_types::UpdateSource;
use serde_json::Value;

use crate::error::{HttpError, QemDashboardError};
use crate::http::{HttpClient, VerifyPolicy, join_url};

use super::embargo::IncidentList;
use super::key::IncidentKey;

/// openQA job result statuses reported individually in the exported log.
///
/// Every other status (`passed`, `softfailed`, …) is collapsed into a per-group
/// summary count to keep the report short and reviewable.
pub(crate) const FAILED_RESULTS: [&str; 3] = ["failed", "incomplete", "timeout_exceeded"];

/// Wall-clock cap per future in the parallel fan-out.
///
/// Defence-in-depth on top of the shared per-request HTTP timeout, so a stuck
/// worker cannot block the whole batch. Consumed by
/// [`DashboardAutoOpenQA`](super::DashboardAutoOpenQA).
pub(crate) const FUTURE_TIMEOUT: Duration = Duration::from_secs(60);

/// A small read-only client for the QEM Dashboard API.
///
/// Pins the resolved TLS-verify policy on a shared [`HttpClient`] and exposes
/// one method per dashboard endpoint.
#[derive(Debug, Clone)]
pub struct QemDashboardClient {
    apiurl: String,
    http: HttpClient,
}

impl QemDashboardClient {
    /// Build a client for `apiurl` with the given TLS-verify `policy`.
    ///
    /// A trailing slash on `apiurl` is stripped.
    ///
    /// # Errors
    ///
    /// Returns [`QemDashboardError::Http`] if the shared HTTP client cannot be
    /// built (e.g. a configured CA bundle cannot be read or parsed).
    pub fn new(apiurl: impl Into<String>, policy: VerifyPolicy) -> Result<Self, QemDashboardError> {
        let http = HttpClient::new(policy)?;
        Ok(Self::with_client(http, apiurl))
    }

    /// Build a client from an already-constructed [`HttpClient`].
    ///
    /// The test/composition seam: a caller already holding a shared client, or
    /// a test aiming at a mock server, injects it here without a second TLS
    /// build.
    #[must_use]
    pub fn with_client(http: HttpClient, apiurl: impl Into<String>) -> Self {
        Self {
            apiurl: apiurl.into().trim_end_matches('/').to_string(),
            http,
        }
    }

    /// GET `path` and parse the body as JSON, folding any failure into `None`.
    ///
    /// A transport error, non-2xx status or malformed JSON body is logged at
    /// `debug` and returns `None`.
    async fn get(&self, path: &str) -> Option<Value> {
        match self.fetch(path).await {
            Ok(value) => Some(value),
            Err(e) => {
                tracing::debug!("QEM Dashboard request failed: {e}");
                None
            }
        }
    }

    /// GET a list endpoint, folding any failure (or a non-array body) into `[]`.
    ///
    /// Treats a non-array JSON body as empty too, rather than relying on the
    /// endpoint always returning a list.
    async fn get_list(&self, path: &str) -> Vec<Value> {
        match self.get(path).await {
            Some(Value::Array(items)) => items,
            _ => Vec::new(),
        }
    }

    /// GET `path` and parse the body as JSON, surfacing failures as `Err`.
    ///
    /// The fallible sibling of [`get`](Self::get): failures become
    /// [`QemDashboardError::Fetch`] instead of `None`, so a caller can
    /// distinguish "unreachable" from "empty", while a valid-but-`null` body is
    /// `Ok(None)`. The description is URL-free because the URL is stripped where
    /// the `reqwest::Error` becomes an [`HttpError`] (#431).
    async fn try_get(&self, path: &str) -> Result<Option<Value>, QemDashboardError> {
        Ok(Some(self.fetch(path).await?).filter(|v| !v.is_null()))
    }

    async fn fetch(&self, path: &str) -> Result<Value, QemDashboardError> {
        let url = join_url(&self.apiurl, path, "");
        self.http.get_json(&url).await.map_err(|e| match e {
            HttpError::Json(e) => QemDashboardError::Fetch(format!("invalid JSON: {e}")),
            other => QemDashboardError::Fetch(other.to_string()),
        })
    }

    /// GET a list endpoint, surfacing failures as `Err`.
    ///
    /// The fallible sibling of [`get_list`](Self::get_list). A successful
    /// non-array body is still an empty list, so only a real fetch failure —
    /// not a shape surprise — is an error.
    async fn try_get_list(&self, path: &str) -> Result<Vec<Value>, QemDashboardError> {
        match self.try_get(path).await? {
            Some(Value::Array(items)) => Ok(items),
            _ => Ok(Vec::new()),
        }
    }

    /// Work out the dashboard [`IncidentKey`] for an incident.
    ///
    /// Derives it locally when it can. Otherwise looks the incident up in the
    /// incident list by `number` and `source`, and accepts the row only when
    /// exactly one matches. `None` when the key stays unresolved, including an
    /// unreachable dashboard.
    pub async fn resolve_key(
        &self,
        number: &str,
        source: UpdateSource,
        pr_url: Option<&str>,
    ) -> Option<IncidentKey> {
        if let Some(key) = IncidentKey::derive(number, source, pr_url) {
            return Some(key);
        }
        let wanted: i64 = number.parse().ok()?;
        let list = self.get_list("incidents").await;
        let mut rows = matching_rows(&list, wanted, source, None);
        let row = rows.next()?;
        if rows.next().is_some() {
            return None;
        }
        let project = row.get("project").and_then(Value::as_str)?;
        Some(IncidentKey {
            number: number.to_owned(),
            project: project.to_owned(),
            source,
        })
    }

    /// Fetch the whole incident list in one read, for pairing many updates
    /// with their incidents.
    ///
    /// # Errors
    ///
    /// [`QemDashboardError::Fetch`] on a transport error, a non-2xx status, a
    /// malformed or non-array body, or no answer within the 60s fan-out cap.
    pub async fn incident_list(&self) -> Result<IncidentList, QemDashboardError> {
        self.incident_list_within(FUTURE_TIMEOUT).await
    }

    async fn incident_list_within(&self, cap: Duration) -> Result<IncidentList, QemDashboardError> {
        match tokio::time::timeout(cap, self.try_get("incidents")).await {
            Err(_) => Err(QemDashboardError::Fetch(format!(
                "no answer within {}s",
                cap.as_secs_f32()
            ))),
            Ok(Ok(Some(Value::Array(rows)))) => Ok(IncidentList::new(rows)),
            Ok(Ok(_)) => Err(QemDashboardError::Fetch(
                "the incident list is not a JSON array".to_owned(),
            )),
            Ok(Err(e)) => Err(e),
        }
    }

    /// Fetch the incident record for `key`.
    ///
    /// Returns `None` on any failure.
    pub(crate) async fn incident(&self, key: &IncidentKey) -> Option<Value> {
        self.get(&format!("incidents/{}?{}", key.number, key.query()))
            .await
    }

    /// Fetch the openQA jobs for an incident settings id (empty on failure).
    pub(crate) async fn incident_jobs(&self, incident_settings_id: i64) -> Vec<Value> {
        self.get_list(&format!("jobs/incident/{incident_settings_id}"))
            .await
    }

    /// Fetch the openQA jobs for an update settings id (empty on failure).
    pub(crate) async fn update_jobs(&self, update_settings_id: i64) -> Vec<Value> {
        self.get_list(&format!("jobs/update/{update_settings_id}"))
            .await
    }

    /// Fallible sibling of `incident_settings`, returning
    /// [`QemDashboardError::Fetch`] instead of `[]`.
    ///
    /// # Errors
    ///
    /// [`QemDashboardError::Fetch`] on a transport error, non-2xx status, or
    /// malformed JSON body.
    pub(crate) async fn try_incident_settings(
        &self,
        key: &IncidentKey,
    ) -> Result<Vec<Value>, QemDashboardError> {
        self.try_get_list(&format!("incident_settings/{}?{}", key.number, key.query()))
            .await
    }

    /// Fallible sibling of `update_settings`, returning
    /// [`QemDashboardError::Fetch`] instead of `[]`.
    ///
    /// # Errors
    ///
    /// [`QemDashboardError::Fetch`] on a transport error, non-2xx status, or
    /// malformed JSON body.
    pub(crate) async fn try_update_settings(
        &self,
        key: &IncidentKey,
    ) -> Result<Vec<Value>, QemDashboardError> {
        self.try_get_list(&format!("update_settings/{}?{}", key.number, key.query()))
            .await
    }
}

/// The incident-list rows of one incident: `number` and `type` must match,
/// and so must `project` when the caller knows it. Callers accept a row only
/// when it is the sole match.
pub(crate) fn matching_rows<'a>(
    rows: &'a [Value],
    number: i64,
    source: UpdateSource,
    project: Option<&'a str>,
) -> impl Iterator<Item = &'a Value> {
    rows.iter().filter(move |row| {
        row.get("number").and_then(Value::as_i64) == Some(number)
            && UpdateSource::from_qem_type(row.get("type").and_then(Value::as_str).unwrap_or(""))
                == source
            && project.is_none_or(|p| row.get("project").and_then(Value::as_str) == Some(p))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client_for(server: &MockServer) -> QemDashboardClient {
        let http = HttpClient::new(VerifyPolicy::Default(true)).unwrap();
        QemDashboardClient::with_client(http, format!("{}/api", server.uri()))
    }

    fn smelt(number: &str) -> IncidentKey {
        IncidentKey::derive(number, UpdateSource::Obs, None).unwrap()
    }

    #[test]
    fn new_strips_trailing_slash() {
        let http = HttpClient::new(VerifyPolicy::Default(true)).unwrap();
        let client = QemDashboardClient::with_client(http, "https://d/api/");
        assert_eq!(client.apiurl, "https://d/api");
    }

    #[tokio::test]
    async fn incident_returns_parsed_json() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/incidents/12358"))
            .and(query_param("project", "SUSE:Maintenance:12358"))
            .and(query_param("type", "smelt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "number": 12358,
                "packages": ["bash"],
            })))
            .mount(&server)
            .await;

        let client = client_for(&server);
        let data = client.incident(&smelt("12358")).await.unwrap();
        assert_eq!(data["number"], 12358);
    }

    #[tokio::test]
    async fn incident_folds_error_to_none() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/incidents/999"))
            .and(query_param("project", "SUSE:Maintenance:999"))
            .and(query_param("type", "smelt"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let client = client_for(&server);
        assert!(client.incident(&smelt("999")).await.is_none());
    }

    #[tokio::test]
    async fn incident_folds_invalid_json_to_none() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/incidents/5"))
            .and(query_param("project", "SUSE:Maintenance:5"))
            .and(query_param("type", "smelt"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
            .mount(&server)
            .await;

        let client = client_for(&server);
        assert!(client.incident(&smelt("5")).await.is_none());
    }

    #[tokio::test]
    async fn list_endpoints_fold_error_to_empty() {
        let server = MockServer::start().await;
        // No mounts: every request 404s, so each list endpoint returns [].
        let client = client_for(&server);
        assert!(client.incident_jobs(7).await.is_empty());
        assert!(client.update_jobs(23).await.is_empty());
    }

    #[tokio::test]
    async fn list_endpoint_returns_items() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/incident_settings/12358"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!([{"id": 7}, {"id": 8}])),
            )
            .mount(&server)
            .await;

        let client = client_for(&server);
        let settings = client.get_list("incident_settings/12358").await;
        assert_eq!(settings.len(), 2);
        assert_eq!(settings[0]["id"], 7);
    }

    #[tokio::test]
    async fn non_array_list_body_is_empty() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/incident_settings/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"x": 1})))
            .mount(&server)
            .await;

        let client = client_for(&server);
        assert!(client.get_list("incident_settings/1").await.is_empty());
    }

    #[tokio::test]
    async fn try_settings_invalid_json_names_the_parse_failure() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/incident_settings/1"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
            .mount(&server)
            .await;

        let err = client_for(&server)
            .try_incident_settings(&smelt("1"))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, QemDashboardError::Fetch(m) if m.starts_with("invalid JSON: ")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn null_body_is_some_null_when_best_effort_and_none_when_fallible() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/null"))
            .respond_with(ResponseTemplate::new(200).set_body_string("null"))
            .mount(&server)
            .await;

        let client = client_for(&server);
        assert_eq!(client.get("null").await, Some(Value::Null));
        assert_eq!(client.try_get("null").await.unwrap(), None);
    }

    #[tokio::test]
    async fn try_settings_error_status_is_err() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/incident_settings/1"))
            .and(query_param("project", "SUSE:Maintenance:1"))
            .and(query_param("type", "smelt"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let client = client_for(&server);
        let err = client.try_incident_settings(&smelt("1")).await.unwrap_err();
        assert!(matches!(err, QemDashboardError::Fetch(_)));
    }

    #[tokio::test]
    async fn try_settings_invalid_json_is_err() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/update_settings/1"))
            .and(query_param("project", "SUSE:Maintenance:1"))
            .and(query_param("type", "smelt"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
            .mount(&server)
            .await;

        let client = client_for(&server);
        let err = client.try_update_settings(&smelt("1")).await.unwrap_err();
        assert!(matches!(err, QemDashboardError::Fetch(_)));
    }

    #[tokio::test]
    async fn try_settings_empty_success_is_ok() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/incident_settings/1"))
            .and(query_param("project", "SUSE:Maintenance:1"))
            .and(query_param("type", "smelt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;

        let client = client_for(&server);
        assert!(
            client
                .try_incident_settings(&smelt("1"))
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn try_settings_non_array_success_is_ok_empty() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/incident_settings/1"))
            .and(query_param("project", "SUSE:Maintenance:1"))
            .and(query_param("type", "smelt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"x": 1})))
            .mount(&server)
            .await;

        let client = client_for(&server);
        assert!(
            client
                .try_incident_settings(&smelt("1"))
                .await
                .unwrap()
                .is_empty()
        );
    }

    const PR_URL: &str = "https://src.suse.de/products/SLFO/pulls/8938";

    /// The read is capped even when the server holds the answer back.
    #[tokio::test]
    async fn incident_list_is_capped() {
        let server = crate::unpooled_server::unpooled_server().await;
        Mock::given(method("GET"))
            .and(path("/api/incidents"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!([]))
                    .set_delay(Duration::from_secs(30)),
            )
            .mount(&server)
            .await;
        let err = client_for(&server)
            .incident_list_within(Duration::from_millis(50))
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "QEM Dashboard fetch failed: no answer within 0.05s"
        );
    }

    async fn mount_list(server: &MockServer, body: serde_json::Value) {
        Mock::given(method("GET"))
            .and(path("/api/incidents"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn resolve_key_derives_locally_without_listing() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/incidents"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(0)
            .mount(&server)
            .await;

        let client = client_for(&server);
        let smelt = client.resolve_key("30071", UpdateSource::Obs, None).await;
        assert_eq!(smelt.unwrap().project, "SUSE:Maintenance:30071");
        let git = client
            .resolve_key("8938", UpdateSource::Git, Some(PR_URL))
            .await;
        assert_eq!(git.unwrap().project, "products/SLFO");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn resolve_key_falls_back_to_the_list_for_git_without_a_url() {
        let server = MockServer::start().await;
        mount_list(
            &server,
            serde_json::json!([
                {"number": 8938, "project": "products/SLFO", "type": "git"},
                {"number": 8938, "project": "SUSE:Maintenance:8938", "type": "smelt"},
                {"number": 1, "project": "other/repo", "type": "git"},
            ]),
        )
        .await;

        let client = client_for(&server);
        let key = client
            .resolve_key("8938", UpdateSource::Git, None)
            .await
            .unwrap();
        assert_eq!(key.project, "products/SLFO");
        assert_eq!(key.source, UpdateSource::Git);
        assert_eq!(key.number, "8938");
    }

    #[tokio::test]
    async fn resolve_key_is_unresolved_when_no_row_matches() {
        let server = MockServer::start().await;
        mount_list(
            &server,
            serde_json::json!([{"number": 8938, "project": "SUSE:Maintenance:8938", "type": "smelt"}]),
        )
        .await;

        let client = client_for(&server);
        assert!(
            client
                .resolve_key("8938", UpdateSource::Git, None)
                .await
                .is_none()
        );
        assert!(
            client
                .resolve_key("7", UpdateSource::Git, None)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn resolve_key_is_unresolved_when_several_rows_match() {
        let server = MockServer::start().await;
        mount_list(
            &server,
            serde_json::json!([
                {"number": 8938, "project": "products/SLFO", "type": "git"},
                {"number": 8938, "project": "other/repo", "type": "git"},
            ]),
        )
        .await;

        let client = client_for(&server);
        assert!(
            client
                .resolve_key("8938", UpdateSource::Git, None)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn resolve_key_is_unresolved_when_the_dashboard_is_down() {
        let server = MockServer::start().await;
        let client = client_for(&server);
        assert!(
            client
                .resolve_key("8938", UpdateSource::Git, None)
                .await
                .is_none()
        );
    }
}
