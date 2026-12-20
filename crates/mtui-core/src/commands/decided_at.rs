//! `approve` and `reject` record when the decision was made, as the report's
//! `statistics.time.timeline.decided_at`.

use std::time::{Duration, SystemTime};

use mtui_datasources::teregen::{TeregenAuthError, TeregenV2WriteError};
use mtui_testreport::{SyncError, sync_statistics};
use mtui_types::report_document::statistics::{Statistics, Time, Timeline, Timestamp};

use crate::commands::apicall::teregen_v2_writer;
use crate::commands::support::one_line;
use crate::session::Session;

/// How long a decision waits for its stamp to be stored.
const BUDGET: Duration = Duration::from_secs(15);

/// The current time as the schema's `date-time`: UTC, to the second.
pub(crate) fn now() -> Timestamp {
    let now = chrono::DateTime::<chrono::Utc>::from(SystemTime::now());
    Timestamp(now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

/// Why a stamp is not known to be stored; `maybe` when its upload may have
/// been sent, so TeReGen may hold it under an `ETag` the session lacks.
struct Unstored {
    maybe: bool,
    cause: String,
}

impl From<String> for Unstored {
    fn from(cause: String) -> Self {
        Self {
            maybe: false,
            cause,
        }
    }
}

/// Records `at` as the active report's `decided_at` on TeReGen, over any
/// TeReGen's copy holds, unless the client wrote one in this session, sent or
/// not.
/// Call it only once the backend has accepted the decision: nothing here is
/// an error, and a stamp not known to be stored prints one line.
pub(crate) async fn stamp(session: &mut Session, at: Timestamp) {
    stamp_within(session, at, BUDGET).await;
}

async fn stamp_within(session: &mut Session, at: Timestamp, budget: Duration) {
    if let Err(Unstored { maybe, cause }) = try_stamp(session, &at, budget).await {
        let (verb, advice) = if maybe {
            (
                "may not have been",
                "; if the next commit of this template is refused as changed, reload it",
            )
        } else {
            ("was not", "")
        };
        session.display.println(&format!(
            "note: decided_at {} {verb} recorded in the report's statistics: {}{advice}",
            at.0,
            one_line(&cause, Some(500))
        ));
    }
}

async fn try_stamp(
    session: &mut Session,
    at: &Timestamp,
    budget: Duration,
) -> Result<(), Unstored> {
    let base = session.metadata().base();
    let Some(document) = &base.document else {
        return Ok(());
    };
    let client_wrote = base
        .statistics_local
        .as_ref()
        .and_then(|local| local.time.as_ref()?.timeline.as_ref()?.decided_at.as_ref())
        .is_some();
    if !base.statistics_served || client_wrote {
        return Ok(());
    }
    if let Some(drift) = &base.schema_drift {
        return Err(format!("teregen's report schema differs from this mtui's ({drift})").into());
    }
    let id = document.id.clone();
    let client = teregen_v2_writer(session).map_err(|e| e.to_string())?;
    let cancel = session.cancel_token();
    if cancel.is_cancelled() {
        return Err("cancelled".to_owned().into());
    }
    let timeline = Timeline {
        decided_at: Some(at.clone()),
        ..Timeline::default()
    };
    let time = Time {
        timeline: Some(timeline),
        ..Time::default()
    };
    let stamp = Statistics {
        time: Some(time),
        ..Statistics::default()
    };
    // Dropping the round trip does not recall an upload already sent.
    let maybe = |cause: String| Unstored { maybe: true, cause };
    let stored = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(maybe("cancelled".to_owned())),
        stored = tokio::time::timeout(budget, sync_statistics(&client, &id, stamp)) => stored,
    };
    let synced = stored
        .map_err(|_| maybe(format!("TeReGen did not answer within {budget:?}")))?
        .map_err(|e| match e {
            SyncError::Unreadable => "TeReGen's copy could not be read whole".to_owned().into(),
            SyncError::Upload(TeregenV2WriteError::PreconditionFailed { .. }) => {
                "TeReGen's copy changed while it was written"
                    .to_owned()
                    .into()
            }
            SyncError::Upload(
                TeregenV2WriteError::Transport(_)
                | TeregenV2WriteError::ResponseInvalid(_)
                | TeregenV2WriteError::BodyTooLarge
                | TeregenV2WriteError::Auth(TeregenAuthError::Transport(_)),
            ) => maybe(e.to_string()),
            e => e.to_string().into(),
        })?;
    if let Some(synced) = synced {
        session.metadata_mut().base_mut().adopt_synced(&synced);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use mtui_datasources::assign_marker;
    use mtui_testreport::TestReportBase;
    use mtui_types::UpdateSource;
    use mtui_types::report_document::{ReportDocument, Verdict};
    use serde_json::{Value, json};
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{method, path, path_regex};
    use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

    use super::*;
    use crate::command::Command;
    use crate::commands::apicall::Reject;
    use crate::commands::approve::Approve;
    use crate::commands::testkit::teregen::{
        CancelWhileReading, EchoDocument, decided_document_json, mount_auth_success, write_oscrc,
    };
    use crate::commands::testkit::{Buffer, NoOscrc, fake_report, matches, session_with_hosts};
    use crate::error::{CommandError, CommandResult};

    const PI: &str = "SUSE:PI:1.1:70000";
    const SLFO: &str = "SUSE:SLFO:1.2:5";
    const HEAD: &str = "89abcdef0123456789abcdef0123456789abcdef";
    const EARLIER: &str = "2026-01-02T03:04:05Z";

    /// A decision and the backend it is posted to.
    #[derive(Clone, Copy, Debug)]
    enum Case {
        ObsApprove,
        ObsReject,
        GiteaApprove,
        GiteaReject,
    }

    const CASES: [Case; 4] = [
        Case::ObsApprove,
        Case::ObsReject,
        Case::GiteaApprove,
        Case::GiteaReject,
    ];

    impl Case {
        fn gitea(self) -> bool {
            matches!(self, Self::GiteaApprove | Self::GiteaReject)
        }

        fn approve(self) -> bool {
            matches!(self, Self::ObsApprove | Self::GiteaApprove)
        }

        fn id(self) -> &'static str {
            if self.gitea() { SLFO } else { PI }
        }

        /// The line an accepted decision prints.
        fn done(self) -> String {
            let verb = if self.approve() {
                "approved"
            } else {
                "rejected"
            };
            format!("{verb} {}", self.id())
        }

        /// Everything an accepted decision prints against these mocks.
        fn printed(self) -> Vec<String> {
            let mut lines = vec![self.done()];
            if matches!(self, Self::ObsApprove) {
                lines.push("still open: review by user alice".to_owned());
            }
            lines
        }

        /// The backend's answer to an accepted decision.
        fn accepted(self) -> ResponseTemplate {
            if self.gitea() {
                ResponseTemplate::new(201).set_body_json(json!({}))
            } else {
                ResponseTemplate::new(200).set_body_string("<status code='ok'/>")
            }
        }
    }

    /// TeReGen's copy of `id`, on which the verdict gate allows the decision:
    /// with a key mtui does not model and statistics from an earlier upload.
    fn copy_of(id: &str, gitea: bool, approve: bool) -> Value {
        let kind = if gitea { "slfo" } else { "pi" };
        let verdict = if approve {
            Verdict::Passed
        } else {
            Verdict::Failed
        };
        let text = decided_document_json(id, kind, Some(verdict), Some("stored on teregen"));
        let mut copy: Value = serde_json::from_str(&text).unwrap();
        copy["testing"]["zz_unmodelled"] = json!({"kept": 1});
        copy["statistics"] = json!({"time": {"wall": {"total": 5}}, "tokens": {"harness": "h 1"}});
        copy
    }

    fn copy(case: Case) -> Value {
        copy_of(case.id(), case.gitea(), case.approve())
    }

    /// `copy` as TeReGen serves it.
    fn served(copy: &Value) -> ResponseTemplate {
        ResponseTemplate::new(200)
            .set_body_string(copy.to_string())
            .insert_header("etag", "\"srv\"")
    }

    /// Loads `copy` as the current one, its statistics section served.
    fn load(base: &mut TestReportBase, copy: &Value) {
        let raw = copy.to_string();
        base.document = Some(ReportDocument::from_str(&raw).unwrap());
        base.document_etag = Some("\"srv\"".to_owned());
        base.adopt_unmodelled(&raw);
        base.statistics_served = true;
    }

    async fn mount_teregen(
        server: &MockServer,
        id: &str,
        get: impl Respond + 'static,
        put: impl Respond + 'static,
    ) {
        Mock::given(method("GET"))
            .and(path(format!("/reports/{id}")))
            .respond_with(get)
            .mount(server)
            .await;
        Mock::given(method("PUT"))
            .and(path(format!("/reports/{id}")))
            .respond_with(put)
            .mount(server)
            .await;
    }

    /// OBS for `id`: `alice` holds the review, and the decision answers `post`.
    async fn mount_obs(server: &MockServer, id: &str, post: impl Respond + 'static) {
        let request = id.rsplit(':').next().unwrap();
        Mock::given(method("GET"))
            .and(path(format!("/request/{request}")))
            .respond_with(ResponseTemplate::new(200).set_body_string(format!(
                "<request id='{request}'><state name='review'/>\
                 <review state='accepted' by_group='qam-sle'>\
                 <history who='alice' when='2020-01-01T00:00:00'>\
                 <description>Review got accepted</description></history></review>\
                 <review state='new' by_user='alice'/></request>"
            )))
            .mount(server)
            .await;
        Mock::given(method("POST"))
            .and(path(format!("/request/{request}")))
            .respond_with(post)
            .mount(server)
            .await;
    }

    /// Gitea: `tester` is assigned and nothing is decided; the decision
    /// answers `post`.
    async fn mount_gitea(server: &MockServer, post: impl Respond + 'static) {
        Mock::given(method("GET"))
            .and(path_regex(r"/comments$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
                "id": 1,
                "body": assign_marker("tester", "qam-sle"),
                "updated_at": "2026-01-01T00:00:00Z"
            }])))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "requested_reviewers": [], "state": "open", "head": {"sha": HEAD}
            })))
            .mount(server)
            .await;
        Mock::given(method("POST"))
            .respond_with(post)
            .mount(server)
            .await;
    }

    /// A session about to decide, and the servers it talks to.
    struct World {
        case: Case,
        session: Session,
        out: Buffer,
        teregen: MockServer,
        /// Gitea; OBS is played by `teregen`.
        gitea: Option<MockServer>,
        oscrc: Option<NoOscrc>,
        _dir: tempfile::TempDir,
    }

    /// The session has `copy(case)` loaded; TeReGen answers the read of its
    /// copy with `get` and the upload with `put`, the backend the decision
    /// with `post`.
    async fn world(
        case: Case,
        get: impl Respond + 'static,
        put: impl Respond + 'static,
        post: impl Respond + 'static,
    ) -> World {
        let teregen = MockServer::start().await;
        mount_auth_success(&teregen).await;
        mount_teregen(&teregen, case.id(), get, put).await;
        let (mut session, out) = session_with_hosts(case.id(), &["h1"], "ok");
        session.config.obs_api_url = teregen.uri();
        session.config.teregen_api_v2 = teregen.uri();
        let gitea = if case.gitea() {
            let gitea = MockServer::start().await;
            mount_gitea(&gitea, post).await;
            session.config.gitea_url = gitea.uri();
            session.config.gitea_token = "tok".to_owned();
            session.config.session_user = "tester".to_owned();
            let base = session.metadata_mut().base_mut();
            base.giteaprapi = Some(gitea.uri());
            base.update_source = UpdateSource::Git;
            Some(gitea)
        } else {
            mount_obs(&teregen, case.id(), post).await;
            None
        };
        load(session.metadata_mut().base_mut(), &copy(case));
        let dir = tempfile::tempdir().unwrap();
        let oscrc = Some(NoOscrc::set_to(&write_oscrc(dir.path(), &teregen)));
        World {
            case,
            session,
            out,
            teregen,
            gitea,
            oscrc,
            _dir: dir,
        }
    }

    /// [`world`] where everything succeeds.
    async fn willing(case: Case) -> World {
        world(case, served(&copy(case)), EchoDocument, case.accepted()).await
    }

    impl World {
        async fn decide(&mut self, extra: &[&str]) -> CommandResult {
            if self.case.approve() {
                let args = matches(&Approve, extra);
                Approve.call(&mut self.session, &args).await
            } else {
                let argv = [&["-r", "regression"], extra].concat();
                Reject
                    .call(&mut self.session, &matches(&Reject, &argv))
                    .await
            }
        }

        fn base(&self) -> &TestReportBase {
            self.session.metadata().base()
        }

        fn lines(&self) -> Vec<String> {
            self.out.contents().lines().map(str::to_owned).collect()
        }

        /// The decisions posted to the backend.
        async fn posts(&self) -> usize {
            let backend = self.gitea.as_ref().unwrap_or(&self.teregen);
            let posted =
                |r: &&Request| r.method.as_str() == "POST" && !r.url.path().starts_with("/auth/");
            let requests = backend.received_requests().await.unwrap();
            requests.iter().filter(posted).count()
        }

        /// What the stamp sent TeReGen: its login and its uploads.
        async fn stamp_requests(&self) -> Vec<String> {
            let sent = |r: &Request| {
                (r.url.path().starts_with("/auth/") || r.method.as_str() == "PUT")
                    .then(|| format!("{} {}", r.method, r.url.path()))
            };
            let requests = self.teregen.received_requests().await.unwrap();
            requests.iter().filter_map(sent).collect()
        }
    }

    async fn uploads(server: &MockServer) -> Vec<Request> {
        let mut requests = server.received_requests().await.unwrap();
        requests.retain(|r| r.method.as_str() == "PUT");
        requests
    }

    fn unix_now() -> i64 {
        chrono::DateTime::<chrono::Utc>::from(SystemTime::now()).timestamp()
    }

    /// `at`, which must be a UTC `date-time` to the second, as Unix seconds.
    fn utc_seconds(at: &str) -> i64 {
        assert!(at.len() == 20 && at.ends_with('Z'), "{at}");
        assert!(Timestamp(at.to_owned()).is_valid(), "{at}");
        chrono::DateTime::parse_from_rfc3339(at)
            .unwrap()
            .timestamp()
    }

    fn decided_at_of(upload: &Request) -> String {
        let body: Value = serde_json::from_slice(&upload.body).unwrap();
        let at = &body["statistics"]["time"]["timeline"]["decided_at"];
        at.as_str().expect("a decided_at").to_owned()
    }

    fn statistics(value: Value) -> mtui_types::report_document::statistics::Statistics {
        serde_json::from_value(value).unwrap()
    }

    /// The cause of the one line about a stamp not known to be stored, which
    /// is the last line, names a UTC time and reads `<verb> recorded ...`.
    fn note<'a>(lines: &'a [String], verb: &str, advice: &str) -> &'a str {
        let notes = lines.iter().filter(|l| l.starts_with("note: "));
        assert_eq!(notes.count(), 1, "{lines:?}");
        let note = lines.last().unwrap().strip_prefix("note: decided_at ");
        let middle = format!(" {verb} recorded in the report's statistics: ");
        let (at, cause) = note
            .and_then(|n| n.strip_suffix(advice)?.split_once(&middle))
            .unwrap_or_else(|| panic!("{lines:?}"));
        utc_seconds(at);
        cause
    }

    /// The cause of the line saying the stamp was not stored.
    fn not_recorded(lines: &[String]) -> &str {
        note(lines, "was not", "")
    }

    /// The cause of the line saying the stamp may be stored all the same.
    fn maybe_recorded(lines: &[String]) -> &str {
        let advice = "; if the next commit of this template is refused as changed, reload it";
        note(lines, "may not have been", advice)
    }

    /// An accepted approval or rejection is stamped, on OBS and on Gitea, and
    /// prints only its own lines; while the section is not served nothing is
    /// sent. Mutations caught: the stamp dropped from `approve` or `reject`,
    /// a time that is not UTC to the second, a line printed on success, the
    /// stored copy not adopted, the stamp sent while not served.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn an_accepted_decision_is_stamped_and_prints_nothing_more() {
        for case in CASES {
            for is_served in [true, false] {
                let mut w = willing(case).await;
                w.session.metadata_mut().base_mut().statistics_served = is_served;
                let before = unix_now();

                w.decide(&[]).await.unwrap();

                assert_eq!(w.posts().await, 1, "{case:?}");
                let sent = uploads(&w.teregen).await;
                if is_served {
                    assert_eq!(sent.len(), 1, "{case:?}");
                    let at = decided_at_of(&sent[0]);
                    let decided = utc_seconds(&at);
                    assert!(before <= decided && decided <= unix_now(), "{case:?} {at}");
                    assert_eq!(w.base().document_etag.as_deref(), Some("\"fresh\""));
                    let held = w.base().statistics.clone().unwrap().time.unwrap();
                    assert_eq!(held.timeline.unwrap().decided_at, Some(Timestamp(at)));
                } else {
                    assert_eq!(w.stamp_requests().await, [""; 0], "{case:?}");
                    assert_eq!(w.base().document_etag.as_deref(), Some("\"srv\""));
                }
                assert_eq!(w.lines(), case.printed(), "{case:?}");
            }
        }
    }

    /// The upload is TeReGen's current copy with `decided_at` added and
    /// nothing else: not the loaded document, its unsaved edits or the
    /// client's unsent statistics. Mutation caught: the stamp sent with the
    /// session's statistics, as `report_statistics_sync` sends them.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn the_upload_differs_from_teregens_copy_by_decided_at_only() {
        let case = Case::ObsApprove;
        let mut w = willing(case).await;
        let mut edited = copy(case);
        edited["comment"] = json!("an unsaved edit");
        edited["statistics"] = json!({"time": {"wall": {"total": 1}}});
        let unsent = statistics(json!({"tokens": {"harness": "unsent"}}));
        let base = w.session.metadata_mut().base_mut();
        load(base, &edited);
        base.document_dirty = true;
        base.statistics_local = Some(unsent.clone());

        w.decide(&[]).await.unwrap();

        let sent = uploads(&w.teregen).await;
        assert_eq!(sent.len(), 1);
        let mut wanted = copy(case);
        wanted["statistics"]["time"]["timeline"] = json!({"decided_at": decided_at_of(&sent[0])});
        let body: Value = serde_json::from_slice(&sent[0].body).unwrap();
        assert_eq!(body, wanted);
        assert_eq!(sent[0].headers["if-match"], "\"srv\"");
        let base = w.base();
        assert!(base.document_dirty);
        let comment = base.document.as_ref().unwrap().comment.as_deref();
        assert_eq!(comment, Some("an unsaved edit"));
        assert_eq!(base.statistics_local, Some(unsent));
    }

    /// A `decided_at` the client wrote and has not sent is not stamped over,
    /// and nothing is sent for it. Mutation caught: the check for the
    /// client's value dropped.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn the_clients_decided_at_is_kept() {
        for case in CASES {
            let mut w = willing(case).await;
            let written = statistics(json!({"time": {"timeline": {"decided_at": EARLIER}}}));
            w.session.metadata_mut().base_mut().statistics_local = Some(written);

            w.decide(&[]).await.unwrap();

            assert_eq!(w.stamp_requests().await, [""; 0], "{case:?}");
            assert_eq!(w.lines(), case.printed(), "{case:?}");
        }
    }

    /// A `decided_at` the client wrote stays kept once it was sent, so the
    /// next `commit` does not write it back over a stamp. Mutation caught:
    /// the client's value kept only while TeReGen's copy lacks it.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn the_clients_decided_at_is_kept_once_sent() {
        let case = Case::GiteaApprove;
        let mut sent = copy(case);
        sent["statistics"]["time"]["timeline"] = json!({"decided_at": EARLIER});
        let mut w = world(case, served(&sent), EchoDocument, case.accepted()).await;
        let written = statistics(json!({"time": {"timeline": {"decided_at": EARLIER}}}));
        let base = w.session.metadata_mut().base_mut();
        load(base, &sent);
        base.statistics_local = Some(written);

        w.decide(&[]).await.unwrap();

        assert_eq!(w.stamp_requests().await, [""; 0]);
        assert_eq!(w.lines(), case.printed());
    }

    /// The accepted decision's time replaces a `decided_at` TeReGen's copy
    /// holds, and the rest of that `timeline` goes back as it came, a key
    /// mtui does not model included. Mutations caught: a held value kept,
    /// the `timeline` written whole.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_decided_at_teregen_holds_is_replaced() {
        let held = [
            json!({"decided_at": EARLIER}),
            json!({"decided_at": EARLIER, "picked_at": EARLIER, "zz": 1}),
        ];
        for case in CASES {
            for timeline in &held {
                let mut current = copy(case);
                current["statistics"]["time"]["timeline"] = timeline.clone();
                let mut w = world(case, served(&current), EchoDocument, case.accepted()).await;

                w.decide(&[]).await.unwrap();

                let sent = uploads(&w.teregen).await;
                assert_eq!(sent.len(), 1, "{case:?} {timeline}");
                let at = decided_at_of(&sent[0]);
                assert_ne!(at, EARLIER, "{case:?} {timeline}");
                let mut wanted = current.clone();
                wanted["statistics"]["time"]["timeline"]["decided_at"] = json!(at);
                let body: Value = serde_json::from_slice(&sent[0].body).unwrap();
                assert_eq!(body, wanted, "{case:?} {timeline}");
                assert_eq!(w.lines(), case.printed(), "{case:?} {timeline}");
            }
        }
    }

    /// A decision the backend did not accept is not stamped. Mutation caught:
    /// the stamp sent before the post, in `approve` or in `reject`.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_failed_decision_is_not_stamped() {
        for case in CASES {
            let failing = ResponseTemplate::new(500);
            let mut w = world(case, served(&copy(case)), EchoDocument, failing).await;

            let err = w.decide(&[]).await.unwrap_err();

            assert!(matches!(err, CommandError::Other(_)), "{case:?}: {err:?}");
            assert_eq!(w.stamp_requests().await, [""; 0], "{case:?}");
            assert_eq!(w.lines(), [""; 0], "{case:?}");
        }
    }

    /// A decision cancelled before its post is not stamped: on Gitea during
    /// the verdict read, on OBS before the call. Mutation caught: the stamp
    /// sent before the post without watching the cancel.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_cancelled_decision_is_not_stamped() {
        for case in [Case::GiteaApprove, Case::GiteaReject, Case::ObsReject] {
            let token = CancellationToken::new();
            let read = CancelWhileReading(token.clone(), served(&copy(case)));
            let mut w = world(case, read, EchoDocument, case.accepted()).await;
            if !case.gitea() {
                token.cancel();
            }
            w.session.set_cancel_token(token);

            let err = w.decide(&[]).await.unwrap_err();

            assert!(matches!(err, CommandError::Cancelled(_)), "{err:?}");
            assert_eq!(w.posts().await, 0, "{case:?}");
            assert_eq!(w.stamp_requests().await, [""; 0], "{case:?}");
        }
    }

    /// A cancel that lands once the decision is posted leaves it a success
    /// and sends no stamp. Mutations caught: the cancel not watched, which
    /// is reported as possibly stored; the cancel reported as the command's
    /// failure.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_cancel_after_the_post_keeps_the_decision_and_sends_no_stamp() {
        for case in [Case::GiteaApprove, Case::GiteaReject] {
            let token = CancellationToken::new();
            let post = CancelWhileReading(token.clone(), case.accepted());
            let mut w = world(case, served(&copy(case)), EchoDocument, post).await;
            w.session.set_cancel_token(token);

            w.decide(&[]).await.unwrap();

            assert_eq!(w.posts().await, 1, "{case:?}");
            assert_eq!(w.stamp_requests().await, [""; 0], "{case:?}");
            let lines = w.lines();
            assert_eq!(not_recorded(&lines), "cancelled", "{case:?}");
            assert!(lines.contains(&case.done()), "{case:?}");
        }
    }

    /// A cancel that lands while the upload is on its way cannot recall it,
    /// so the line says the time may be stored. Mutation caught: the cancel
    /// reported as a stamp that was not stored.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_cancel_during_the_upload_says_the_stamp_may_be_stored() {
        for case in [Case::ObsApprove, Case::GiteaReject] {
            let token = CancellationToken::new();
            let slow = ResponseTemplate::new(202).set_delay(Duration::from_secs(2));
            let put = CancelWhileReading(token.clone(), slow);
            let mut w = world(case, served(&copy(case)), put, case.accepted()).await;
            w.session.set_cancel_token(token);

            w.decide(&[]).await.unwrap();

            assert_eq!(uploads(&w.teregen).await.len(), 1, "{case:?}");
            let lines = w.lines();
            assert_eq!(maybe_recorded(&lines), "cancelled", "{case:?}");
            assert!(lines.contains(&case.done()), "{case:?}");
        }
    }

    /// However the stamp fails, the decision stands: the command succeeds,
    /// prints its lines and then one saying the time was not recorded.
    /// Mutations caught: the failure returned as the command's error, the
    /// line dropped.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_stamp_that_cannot_be_stored_leaves_the_decision_standing() {
        let refused = |status: u16, body: Value| ResponseTemplate::new(status).set_body_json(body);
        let invalid = json!({
            "error": "invalid document",
            "pointers": ["/statistics/time/timeline/decided_at"],
        });
        let rows = [
            (
                "changed",
                Case::ObsReject,
                refused(412, json!({"error": "precondition failed"})),
                "TeReGen's copy changed while it was written",
            ),
            (
                "invalid",
                Case::GiteaApprove,
                refused(422, invalid),
                "the document failed schema validation: \"/statistics/time/timeline/decided_at\"",
            ),
            (
                "busy",
                Case::ObsApprove,
                refused(503, json!({"error": "busy"})),
                "the server is busy committing a previous upload",
            ),
            (
                "unread",
                Case::ObsReject,
                ResponseTemplate::new(200),
                "reading the report failed: ",
            ),
            (
                "partly read",
                Case::ObsApprove,
                ResponseTemplate::new(202),
                "TeReGen's copy could not be read whole",
            ),
            (
                "drift",
                Case::ObsApprove,
                ResponseTemplate::new(202),
                "(/properties/kind: changed)",
            ),
            (
                "oscrc",
                Case::GiteaApprove,
                ResponseTemplate::new(202),
                "could not read oscrc",
            ),
        ];
        for (row, case, put, cause) in rows {
            let get = match row {
                "unread" => ResponseTemplate::new(500),
                "partly read" => {
                    let whole = copy(case).to_string();
                    let cut = whole.strip_suffix('}').unwrap();
                    ResponseTemplate::new(200)
                        .set_body_string(format!(r#"{cut},"zz":1e400}}"#))
                        .insert_header("etag", "\"srv\"")
                }
                _ => served(&copy(case)),
            };
            let mut w = world(case, get, put, case.accepted()).await;
            match row {
                "drift" => {
                    w.session.metadata_mut().base_mut().schema_drift =
                        Some("/properties/kind: changed".to_owned());
                }
                "oscrc" => {
                    drop(w.oscrc.take());
                    w.oscrc = Some(NoOscrc::set());
                }
                _ => {}
            }

            w.decide(&[]).await.unwrap();

            assert_eq!(w.posts().await, 1, "{row}");
            let lines = w.lines();
            let said = not_recorded(&lines);
            assert!(said.contains(cause), "{row}: {said}");
            assert!(lines.contains(&case.done()), "{row}");
            assert_eq!(w.base().document_etag.as_deref(), Some("\"srv\""), "{row}");
            if matches!(row, "partly read" | "drift" | "oscrc") {
                assert_eq!(w.stamp_requests().await, [""; 0], "{row}");
            }
        }
    }

    /// A failure that does not prove the upload was refused or never sent
    /// says the time may be stored: an unmodelled status, a `202` whose body
    /// cannot be read. Mutation caught: such a failure reported as a stamp
    /// that was not stored.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn an_upload_that_may_have_been_stored_says_so() {
        let rows = [
            (
                Case::ObsApprove,
                ResponseTemplate::new(409).set_body_json(json!({"error": "locked"})),
                "teregen v2 write failed: unexpected status 409",
            ),
            (
                Case::GiteaReject,
                ResponseTemplate::new(423).set_body_json(json!({"error": "locked"})),
                "teregen v2 write failed: unexpected status 423",
            ),
            (
                Case::ObsReject,
                ResponseTemplate::new(202).set_body_string("stored, then cut"),
                "the server's response failed to parse: /: expected value at line 1 column 1",
            ),
        ];
        for (case, put, cause) in rows {
            let mut w = world(case, served(&copy(case)), put, case.accepted()).await;

            w.decide(&[]).await.unwrap();

            assert_eq!(w.posts().await, 1, "{cause}");
            assert_eq!(uploads(&w.teregen).await.len(), 1, "{cause}");
            let lines = w.lines();
            assert_eq!(maybe_recorded(&lines), cause);
            assert!(lines.contains(&case.done()), "{cause}");
            assert_eq!(w.base().document_etag.as_deref(), Some("\"srv\""));
        }
    }

    /// An upload TeReGen does not answer is given up within the budget, and
    /// the line says it may be stored. Mutations caught: the wait unbounded,
    /// which stores the stamp late; the timeout reported as not stored.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn an_unanswered_upload_is_given_up_within_the_budget() {
        let case = Case::ObsApprove;
        let slow = ResponseTemplate::new(202).set_delay(Duration::from_secs(8));
        let mut w = world(case, served(&copy(case)), slow, case.accepted()).await;
        let started = std::time::Instant::now();

        stamp_within(&mut w.session, now(), Duration::from_secs(1)).await;

        assert!(started.elapsed() < Duration::from_secs(6));
        let lines = w.lines();
        let said = maybe_recorded(&lines);
        assert_eq!(said, "TeReGen did not answer within 1s");
        assert_eq!(w.base().document_etag.as_deref(), Some("\"srv\""));
    }

    /// With `--all-templates` each template's copy gets its own stamp.
    /// Mutation caught: every stamp written to the first loaded template.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn each_template_of_a_fan_out_is_stamped() {
        const OTHER: &str = "SUSE:PI:1.1:70001";
        let mut w = willing(Case::ObsReject).await;
        let other = copy_of(OTHER, false, false);
        mount_teregen(&w.teregen, OTHER, served(&other), EchoDocument).await;
        mount_obs(&w.teregen, OTHER, Case::ObsReject.accepted()).await;
        let mut report = fake_report(OTHER, &["h2"], "ok");
        load(report.base_mut(), &other);
        w.session.templates.add(report);
        let args = crate::engine::command_parser(&Reject)
            .try_get_matches_from(["-r", "regression", "--all-templates"])
            .unwrap();

        Reject.run(&mut w.session, &args).await.unwrap();

        let mut stamped: Vec<String> = uploads(&w.teregen)
            .await
            .iter()
            .map(|upload| {
                let body: Value = serde_json::from_slice(&upload.body).unwrap();
                utc_seconds(&decided_at_of(upload));
                assert_eq!(
                    upload.url.path(),
                    format!("/reports/{}", body["id"].as_str().unwrap())
                );
                upload.url.path().to_owned()
            })
            .collect();
        stamped.sort();
        assert_eq!(
            stamped,
            [format!("/reports/{PI}"), format!("/reports/{OTHER}")]
        );
    }

    /// The stamp leaves the revision `--if-revision` printed before the post:
    /// statistics are no part of it, and the loaded document is not replaced
    /// by TeReGen's. Mutation caught: the stored copy's document adopted.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn the_stamp_does_not_move_the_revision() {
        for case in [Case::GiteaApprove, Case::ObsReject] {
            let mut w = willing(case).await;
            let mut loaded = copy(case);
            loaded["comment"] = json!("loaded before teregen's copy changed");
            load(w.session.metadata_mut().base_mut(), &loaded);
            let read = w.base().document_revision().unwrap().unwrap();

            w.decide(&["--if-revision", &read]).await.unwrap();

            assert_eq!(uploads(&w.teregen).await.len(), 1, "{case:?}");
            assert_eq!(
                w.lines()[0],
                format!("document revision: {read}"),
                "{case:?}"
            );
            let now = w.base().document_revision().unwrap().unwrap();
            assert_eq!(now, read, "{case:?}");
        }
    }
}
