//! Whether the QEM Dashboard marks an update's incident as embargoed.
//!
//! The flag is read from one fetch of the dashboard's incident list
//! ([`QemDashboardClient::incident_list`]), so a whole queue costs one request.
//! An update is paired with its incident by the dashboard number
//! ([`QemIncident`]'s), the `type`, and the project when it can be derived
//! locally: for a git update, from a pull request URL that names the
//! update's own pull number ([`IncidentKey::derive_matching`]), where
//! [`QemDashboardClient::resolve_key`], as used by `openqa_jobs` and
//! `openqa_overview`, accepts any such URL. Without a project, a number can
//! belong to another repository's pull request, so such a pairing must also
//! share a package with the update.
//! Only an entry that was read, paired, and carries a boolean `embargoed`
//! answers yes or no; everything else is [`Embargo::Unknown`].

use std::fmt;

use mtui_types::sanitize::sanitize_line;
use mtui_types::{RequestKind, RequestReviewID, UpdateSource};
use serde_json::Value;

use crate::error::QemDashboardError;

use super::client::{QemDashboardClient, matching_rows};
use super::incident::QemIncident;
use super::key::{IncidentKey, names_another_pull};

/// The dashboard's embargo state for one update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Embargo {
    /// The paired incident is embargoed.
    Yes,
    /// The paired incident was read and is not embargoed.
    No,
    /// The state is not known, and why.
    Unknown(EmbargoUnknown),
}

impl Embargo {
    /// How [`Yes`](Self::Yes) is spelled.
    pub const YES: &'static str = "yes";
    /// How [`No`](Self::No) is spelled.
    pub const NO: &'static str = "no";
    /// How [`Unknown`](Self::Unknown) is spelled.
    pub const UNKNOWN: &'static str = "unknown";

    /// The state as `yes`, `no` or `unknown`.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Yes => Self::YES,
            Self::No => Self::NO,
            Self::Unknown(_) => Self::UNKNOWN,
        }
    }

    /// Why the state is unknown; `None` for yes and no.
    #[must_use]
    pub const fn reason(&self) -> Option<&EmbargoUnknown> {
        match self {
            Self::Unknown(reason) => Some(reason),
            Self::Yes | Self::No => None,
        }
    }
}

impl fmt::Display for Embargo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why an update's embargo state is unknown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmbargoUnknown {
    /// The incident list could not be read; carries the sanitised failure.
    Unreadable(String),
    /// The read was cancelled before it answered.
    Cancelled,
    /// The update has no dashboard number mtui can pair (a Product Increment,
    /// or an id that is not a number).
    Unpairable,
    /// No incident in the list pairs with the update.
    NoIncident,
    /// More than one incident pairs with the update.
    Ambiguous,
    /// An incident has the update's number and type, but with no project to
    /// check, no package in common confirms it is this update's.
    Unconfirmed,
    /// The update's pull request URL names another pull number, so it gives
    /// no repository, and no package in common confirms the incident.
    OtherPullRequest,
    /// The paired incident carries no boolean `embargoed` value.
    NoFlag,
}

impl fmt::Display for EmbargoUnknown {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreadable(e) => write!(f, "the QEM Dashboard could not be read: {e}"),
            Self::Cancelled => f.write_str("the QEM Dashboard read was cancelled"),
            Self::Unpairable => f.write_str("no QEM Dashboard incident can be paired with it"),
            Self::NoIncident => f.write_str("the QEM Dashboard lists no incident for it"),
            Self::Ambiguous => f.write_str("the QEM Dashboard lists more than one incident for it"),
            Self::Unconfirmed => f.write_str(
                "a QEM Dashboard incident has its number, but no shared package confirms it is this update",
            ),
            Self::OtherPullRequest => f.write_str(
                "its pull request URL names another pull request, and no shared package confirms \
                 the QEM Dashboard incident of its number",
            ),
            Self::NoFlag => f.write_str("its QEM Dashboard incident has no boolean embargoed flag"),
        }
    }
}

impl EmbargoUnknown {
    /// [`Unreadable`](Self::Unreadable) for a failed read, carrying its
    /// sanitised cause once.
    #[must_use]
    pub fn unreadable(e: &QemDashboardError) -> Self {
        Self::Unreadable(Self::cause_of(e))
    }

    /// The cause of a failed read as one clean line, without the error's own
    /// "QEM Dashboard fetch failed" prefix.
    #[must_use]
    pub fn cause_of(e: &QemDashboardError) -> String {
        sanitize_line(&match e {
            QemDashboardError::Fetch(cause) => cause.clone(),
            other => other.to_string(),
        })
    }
}

/// The dashboard number of `rrid`, or `None` when it has none mtui can pair.
fn pairable_number(rrid: &RequestReviewID) -> Option<i64> {
    if rrid.kind == RequestKind::Pi {
        return None;
    }
    QemIncident::incident_number(rrid).parse().ok()
}

/// One successful read of the dashboard's incident list.
#[derive(Debug, Clone)]
pub struct IncidentList {
    rows: Vec<Value>,
}

impl IncidentList {
    pub(crate) const fn new(rows: Vec<Value>) -> Self {
        Self { rows }
    }

    /// The embargo state of the update `rrid`, whose workflow is `source` and,
    /// for a git update, whose pull request is `pr_url` (ignored unless it
    /// names `rrid`'s pull number). When no project can be derived, the
    /// paired incident's `packages` must include one of `packages`, the
    /// update's source package names.
    #[must_use]
    pub fn embargo(
        &self,
        rrid: &RequestReviewID,
        source: UpdateSource,
        pr_url: Option<&str>,
        packages: &[String],
    ) -> Embargo {
        let Some(number) = pairable_number(rrid) else {
            return Embargo::Unknown(EmbargoUnknown::Unpairable);
        };
        let number_text = number.to_string();
        let key = IncidentKey::derive_matching(&number_text, source, pr_url);
        let project = key.as_ref().map(|k| k.project.as_str());
        let mut rows = matching_rows(&self.rows, number, source, project);
        let Some(row) = rows.next() else {
            return Embargo::Unknown(EmbargoUnknown::NoIncident);
        };
        if rows.next().is_some() {
            return Embargo::Unknown(EmbargoUnknown::Ambiguous);
        }
        if project.is_none() && !shares_a_package(row, packages) {
            return Embargo::Unknown(
                if pr_url.is_some_and(|u| names_another_pull(u, &number_text)) {
                    EmbargoUnknown::OtherPullRequest
                } else {
                    EmbargoUnknown::Unconfirmed
                },
            );
        }
        match row.get("embargoed") {
            Some(Value::Bool(true)) => Embargo::Yes,
            Some(Value::Bool(false)) => Embargo::No,
            _ => Embargo::Unknown(EmbargoUnknown::NoFlag),
        }
    }
}

fn shares_a_package(row: &Value, packages: &[String]) -> bool {
    row.get("packages")
        .and_then(Value::as_array)
        .is_some_and(|listed| {
            listed
                .iter()
                .filter_map(Value::as_str)
                .any(|name| packages.iter().any(|p| p == name))
        })
}

impl QemDashboardClient {
    /// The embargo state of one update, reading the incident list only when
    /// the update can be paired at all. A failed read is
    /// [`EmbargoUnknown::Unreadable`], never [`Embargo::No`].
    pub async fn embargo(
        &self,
        rrid: &RequestReviewID,
        source: UpdateSource,
        pr_url: Option<&str>,
        packages: &[String],
    ) -> Embargo {
        if pairable_number(rrid).is_none() {
            return Embargo::Unknown(EmbargoUnknown::Unpairable);
        }
        match self.incident_list().await {
            Ok(list) => list.embargo(rrid, source, pr_url, packages),
            Err(e) => Embargo::Unknown(EmbargoUnknown::unreadable(&e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::{HttpClient, VerifyPolicy};
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client_at(apiurl: String) -> QemDashboardClient {
        let http = HttpClient::new(VerifyPolicy::Default(true)).unwrap();
        QemDashboardClient::with_client(http, apiurl)
    }

    fn client_for(server: &MockServer) -> QemDashboardClient {
        client_at(format!("{}/api", server.uri()))
    }

    fn rrid(s: &str) -> RequestReviewID {
        s.parse().unwrap()
    }

    /// One incident-list entry in the dashboard's shape, invented values.
    fn entry(number: i64, project: &str, kind: &str, embargoed: Option<Value>) -> Value {
        let mut e = json!({
            "approved": false,
            "channels": ["SUSE:Updates:Demo:1:x86_64"],
            "emu": false,
            "inReview": true,
            "inReviewQAM": true,
            "isActive": true,
            "number": number,
            "packages": ["demo"],
            "priority": 100,
            "project": project,
            "rejection_reason": "",
            "rr_number": null,
            "scminfo": "",
            "type": kind,
            "url": "",
        });
        if let Some(flag) = embargoed {
            e["embargoed"] = flag;
        }
        e
    }

    /// Serves `body` for exactly one `/api/incidents` read.
    async fn list_server(body: Value) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/incidents"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(&server)
            .await;
        server
    }

    const MAINT: &str = "SUSE:Maintenance:4100:900001";
    const SLFO: &str = "SUSE:SLFO:1.2:41";
    const PR_URL: &str = "https://src.example.com/products/SLFO/pulls/41";

    async fn smelt_embargo(body: Value) -> Embargo {
        let server = list_server(body).await;
        client_for(&server)
            .embargo(&rrid(MAINT), UpdateSource::Obs, None, &[])
            .await
    }

    #[tokio::test]
    async fn a_true_flag_is_yes() {
        let got = smelt_embargo(json!([
            entry(4099, "SUSE:Maintenance:4099", "smelt", Some(json!(false))),
            entry(4100, "SUSE:Maintenance:4100", "smelt", Some(json!(true))),
        ]))
        .await;
        assert_eq!(got, Embargo::Yes);
    }

    #[tokio::test]
    async fn a_false_flag_is_no() {
        let got = smelt_embargo(json!([
            entry(4099, "SUSE:Maintenance:4099", "smelt", Some(json!(true))),
            entry(4100, "SUSE:Maintenance:4100", "smelt", Some(json!(false))),
        ]))
        .await;
        assert_eq!(got, Embargo::No);
    }

    #[tokio::test]
    async fn no_paired_entry_is_unknown() {
        let got = smelt_embargo(json!([entry(
            4099,
            "SUSE:Maintenance:4099",
            "smelt",
            Some(json!(false))
        )]))
        .await;
        assert_eq!(got, Embargo::Unknown(EmbargoUnknown::NoIncident));
        assert_eq!(
            smelt_embargo(json!([])).await,
            Embargo::Unknown(EmbargoUnknown::NoIncident)
        );
    }

    /// Pairing keys on the type and the derived project too, not the number
    /// alone: a git incident or another project's smelt one with the same
    /// number is a different incident.
    #[tokio::test]
    async fn an_entry_of_another_type_or_project_does_not_pair() {
        let got = smelt_embargo(json!([
            entry(4100, "products/SLFO", "git", Some(json!(false))),
            entry(4100, "SUSE:Maintenance:9", "smelt", Some(json!(false))),
        ]))
        .await;
        assert_eq!(got, Embargo::Unknown(EmbargoUnknown::NoIncident));
    }

    #[tokio::test]
    async fn a_missing_flag_is_unknown() {
        let got = smelt_embargo(json!([entry(4100, "SUSE:Maintenance:4100", "smelt", None)])).await;
        assert_eq!(got, Embargo::Unknown(EmbargoUnknown::NoFlag));
    }

    #[tokio::test]
    async fn a_non_boolean_flag_is_unknown() {
        for flag in [json!("false"), json!(0), Value::Null] {
            let got = smelt_embargo(json!([entry(
                4100,
                "SUSE:Maintenance:4100",
                "smelt",
                Some(flag.clone())
            )]))
            .await;
            assert_eq!(got, Embargo::Unknown(EmbargoUnknown::NoFlag), "{flag}");
        }
    }

    #[tokio::test]
    async fn a_server_error_is_unknown_with_the_reason() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/incidents"))
            .respond_with(ResponseTemplate::new(500))
            .expect(1)
            .mount(&server)
            .await;
        let got = client_for(&server)
            .embargo(&rrid(MAINT), UpdateSource::Obs, None, &[])
            .await;
        let Embargo::Unknown(EmbargoUnknown::Unreadable(reason)) = &got else {
            panic!("{got:?}");
        };
        assert!(reason.contains("500"), "{reason}");
        assert!(!reason.contains("QEM Dashboard"), "{reason}");
        assert!(!reason.contains(&server.uri()), "{reason}");
    }

    #[tokio::test]
    async fn a_transport_failure_is_unknown() {
        let refused = std::net::TcpStream::connect("127.0.0.1:1").expect_err("nothing listens");
        assert_eq!(refused.kind(), std::io::ErrorKind::ConnectionRefused);
        let got = client_at("http://127.0.0.1:1/api".to_owned())
            .embargo(&rrid(MAINT), UpdateSource::Obs, None, &[])
            .await;
        let Embargo::Unknown(EmbargoUnknown::Unreadable(reason)) = &got else {
            panic!("{got:?}");
        };
        // The wording is the system's own, so compare with a refusal it gave.
        assert!(reason.ends_with(&refused.to_string()), "{reason}");
    }

    #[tokio::test]
    async fn an_unparseable_or_non_list_body_is_unknown() {
        for body in [
            ResponseTemplate::new(200).set_body_string("not json"),
            ResponseTemplate::new(200).set_body_json(json!({"incidents": []})),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/api/incidents"))
                .respond_with(body)
                .expect(1)
                .mount(&server)
                .await;
            let got = client_for(&server)
                .embargo(&rrid(MAINT), UpdateSource::Obs, None, &[])
                .await;
            assert!(
                matches!(got, Embargo::Unknown(EmbargoUnknown::Unreadable(_))),
                "{got:?}"
            );
        }
    }

    /// A git update pairs on its pull request's repository, so another
    /// repository's pull request with the same number does not pair.
    #[tokio::test]
    async fn a_git_update_pairs_on_its_repository() {
        let server = list_server(json!([
            entry(41, "other/repo", "git", Some(json!(true))),
            entry(41, "products/SLFO", "git", Some(json!(false))),
        ]))
        .await;
        let got = client_for(&server)
            .embargo(&rrid(SLFO), UpdateSource::Git, Some(PR_URL), &[])
            .await;
        assert_eq!(got, Embargo::No);
    }

    /// A kernel pull request pairs on its own repository and pull request
    /// number, not on the SLFO pull request of the same number.
    #[test]
    fn a_kernel_update_pairs_on_the_kernel_repository() {
        let list = IncidentList::new(vec![
            entry(420, "products/SLFO", "git", Some(json!(true))),
            entry(420, "products/SLFO_Kernel", "git", Some(json!(false))),
        ]);
        let url = "https://src.example.com/products/SLFO_Kernel/pulls/420";
        assert_eq!(
            list.embargo(
                &rrid("SUSE:SLFO_Kernel:1.0:420"),
                UpdateSource::Git,
                Some(url),
                &[]
            ),
            Embargo::No
        );
    }

    /// A pull request URL of another number is not the update's: it is not
    /// paired in the URL's repository, and the reason names the URL. Kills
    /// `derive` in place of `derive_matching`, and reporting the package
    /// reason for it.
    #[test]
    fn a_pull_request_url_of_another_number_does_not_pair() {
        let list = IncidentList::new(vec![entry(41, "products/SLFO", "git", Some(json!(false)))]);
        let other = "https://src.example.com/products/SLFO/pulls/42";
        assert_eq!(
            list.embargo(&rrid(SLFO), UpdateSource::Git, Some(other), &[]),
            Embargo::Unknown(EmbargoUnknown::OtherPullRequest)
        );
        assert_eq!(
            list.embargo(&rrid(SLFO), UpdateSource::Git, Some(PR_URL), &[]),
            Embargo::No
        );
    }

    /// Without a pull request URL a git update pairs by number and type, must
    /// share a package with the entry, and refuses to choose between two
    /// candidates.
    #[tokio::test]
    async fn a_git_update_without_a_url_needs_a_single_confirmed_candidate() {
        let demo = ["demo".to_owned()];
        let list = IncidentList::new(vec![
            entry(41, "products/SLFO", "git", Some(json!(true))),
            entry(41, "SUSE:Maintenance:41", "smelt", Some(json!(false))),
        ]);
        assert_eq!(
            list.embargo(&rrid(SLFO), UpdateSource::Git, None, &demo),
            Embargo::Yes
        );
        let list = IncidentList::new(vec![
            entry(41, "products/SLFO", "git", Some(json!(false))),
            entry(41, "other/repo", "git", Some(json!(false))),
        ]);
        assert_eq!(
            list.embargo(&rrid(SLFO), UpdateSource::Git, None, &demo),
            Embargo::Unknown(EmbargoUnknown::Ambiguous)
        );
    }

    /// A git update whose own pull request is not on the dashboard must not
    /// borrow another repository's entry that happens to share its number.
    #[test]
    fn a_git_number_from_another_repository_is_not_no() {
        let list = IncidentList::new(vec![entry(41, "other/repo", "git", Some(json!(false)))]);
        for packages in [vec![], vec!["unrelated".to_owned()]] {
            assert_eq!(
                list.embargo(&rrid(SLFO), UpdateSource::Git, None, &packages),
                Embargo::Unknown(EmbargoUnknown::Unconfirmed),
                "{packages:?}"
            );
        }
    }

    /// A failed read's cause may carry server text: it is shown as one clean
    /// line.
    #[test]
    fn a_read_failure_cause_is_one_clean_line() {
        let e = QemDashboardError::Fetch("bad\u{1b}[2J gateway\nforged row".to_owned());
        assert_eq!(EmbargoUnknown::cause_of(&e), "bad gateway forged row");
    }

    /// A Product Increment has no dashboard incident: nothing is read.
    #[tokio::test]
    async fn a_product_increment_is_unpairable_without_a_request() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/incidents"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .expect(0)
            .mount(&server)
            .await;
        let got = client_for(&server)
            .embargo(&rrid("SUSE:PI:16:900001"), UpdateSource::Obs, None, &[])
            .await;
        assert_eq!(got, Embargo::Unknown(EmbargoUnknown::Unpairable));
    }

    #[test]
    fn states_render_as_yes_no_unknown() {
        assert_eq!(Embargo::Yes.to_string(), "yes");
        assert_eq!(Embargo::No.to_string(), "no");
        let unknown = Embargo::Unknown(EmbargoUnknown::NoFlag);
        assert_eq!(unknown.to_string(), "unknown");
        assert_eq!(unknown.reason(), Some(&EmbargoUnknown::NoFlag));
        assert_eq!(Embargo::No.reason(), None);
    }
}
