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

/// Records `at` as the active report's `decided_at` on TeReGen, replacing the
/// one TeReGen's copy holds, unless the client wrote one in this session, sent
/// or not.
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
    let adopted = synced.and_then(|s| session.metadata_mut().base_mut().adopt_synced(&s));
    if let Some(job) = adopted.flatten()
        && let Err(e) = tokio::task::spawn_blocking(move || job.run())
            .await
            .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()))
    {
        tracing::warn!(error = %e, "uncommitted document edits not saved");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::str::FromStr;
    use std::sync::{Arc, Mutex};

    use mtui_datasources::{MAX_API_BODY, assign_marker};
    use mtui_testreport::TestReportBase;
    use mtui_types::UpdateSource;
    use mtui_types::report_document::{ReportDocument, Req, Verdict};
    use mtui_types::sanitize::TRUNCATION_MARK;
    use serde_json::{Value, json};
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{method, path, path_regex};
    use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

    use super::*;
    use crate::command::Command;
    use crate::commands::LoadTemplate;
    use crate::commands::apicall::Reject;
    use crate::commands::approve::Approve;
    use crate::commands::testkit::teregen::{
        CancelWhileReading, EchoDocument, decided_document_json, mount_auth_success, mount_schema,
        set_bare_report_wd, write_oscrc,
    };
    use crate::commands::testkit::{
        Buffer, NoOscrc, empty_session, fake_report, log_capture, matches, session_with_hosts,
    };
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

    async fn decide(case: Case, session: &mut Session, extra: &[&str]) -> CommandResult {
        if case.approve() {
            Approve.call(session, &matches(&Approve, extra)).await
        } else {
            let argv = [&["-r", "regression"], extra].concat();
            Reject.call(session, &matches(&Reject, &argv)).await
        }
    }

    impl World {
        async fn decide(&mut self, extra: &[&str]) -> CommandResult {
            decide(self.case, &mut self.session, extra).await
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

    /// TeReGen's copy of one report: a read serves it, and an upload against
    /// its `ETag` replaces it under the next one.
    #[derive(Clone)]
    struct Stored(Arc<Mutex<(Value, u32)>>);

    impl Stored {
        fn new(copy: Value) -> Self {
            Self(Arc::new(Mutex::new((copy, 0))))
        }

        fn copy(&self) -> Value {
            self.0.lock().unwrap().0.clone()
        }

        fn etag(&self) -> String {
            format!("\"v{}\"", self.0.lock().unwrap().1)
        }

        /// Another client's upload of the document with `comment`.
        fn change_comment(&self, comment: &str) {
            let mut held = self.0.lock().unwrap();
            held.0["comment"] = json!(comment);
            held.1 += 1;
        }
    }

    impl Respond for Stored {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            let mut held = self.0.lock().unwrap();
            let etag = format!("\"v{}\"", held.1);
            let (status, etag) = if request.method.as_str() == "GET" {
                (200, etag)
            } else if request
                .headers
                .get("if-match")
                .and_then(|v| v.to_str().ok())
                == Some(&etag)
            {
                held.0 = serde_json::from_slice(&request.body).unwrap();
                held.1 += 1;
                (202, format!("\"v{}\"", held.1))
            } else {
                return ResponseTemplate::new(412)
                    .set_body_json(json!({"error": "precondition failed"}));
            };
            ResponseTemplate::new(status)
                .set_body_string(held.0.to_string())
                .insert_header("etag", etag.as_str())
        }
    }

    /// A TeReGen holding `case`'s report in `stored`, and the OBS that accepts
    /// its decision, for sessions whose templates live in a directory.
    async fn serving(case: Case, stored: &Stored) -> MockServer {
        let server = MockServer::start().await;
        mount_auth_success(&server).await;
        mount_schema(&server).await;
        mount_teregen(&server, case.id(), stored.clone(), stored.clone()).await;
        mount_obs(&server, case.id(), case.accepted()).await;
        server
    }

    /// A session loading `case`'s template from `server` into `dir`, and how
    /// the load ended.
    async fn load_in(
        dir: &Path,
        server: &MockServer,
        case: Case,
        flag: &[&str],
    ) -> (Session, CommandResult) {
        let (mut session, _out) = empty_session();
        session.config.template_dir = dir.to_path_buf();
        session.config.teregen_api_v2 = server.uri();
        session.config.obs_api_url = server.uri();
        let args = matches(&LoadTemplate, &[&["-k", case.id()], flag].concat());
        let loaded = LoadTemplate.call(&mut session, &args).await;
        (session, loaded)
    }

    async fn loaded_in(dir: &Path, server: &MockServer, case: Case, flag: &[&str]) -> Session {
        let (session, loaded) = load_in(dir, server, case, flag).await;
        loaded.unwrap();
        session
    }

    const EDIT: &str = "an unsaved edit";

    /// Writes [`EDIT`] as the comment and saves it, as an authored write does.
    fn edit(session: &mut Session) {
        let base = session.metadata_mut().base_mut();
        base.document.as_mut().unwrap().comment = Req(Some(EDIT.to_owned()));
        base.mark_document_authored(&["/comment"]).expect("saved");
    }

    fn comment(session: &Session) -> Option<String> {
        let document = session.metadata().base().document.as_ref().unwrap();
        document.comment.as_deref().map(str::to_owned)
    }

    /// The saved copy of `case`'s uncommitted edits under `dir`.
    fn saved_copy(dir: &Path, case: Case) -> Value {
        let file = mtui_testreport::uncommitted::file_in(&dir.join(case.id()));
        serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap()
    }

    /// Turns that copy into one another process saved at a past time.
    fn saved_by_another_process(dir: &Path, case: Case) -> Value {
        let mut saved = saved_copy(dir, case);
        saved["saved_at"] = json!(EARLIER);
        saved["writer"] = json!({
            "pid": std::process::id() + 1, "host": "another-host", "started": EARLIER,
        });
        let file = mtui_testreport::uncommitted::file_in(&dir.join(case.id()));
        std::fs::write(file, saved.to_string()).unwrap();
        saved
    }

    /// The address of a relay to `teregen` that passes an upload on and then
    /// drops the connection without relaying the answer.
    async fn dropping_uploads(teregen: std::net::SocketAddr) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut client, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut server = tokio::net::TcpStream::connect(teregen).await.unwrap();
                    let (mut sent, mut answer) = ([0; 65536], [0; 65536]);
                    let mut upload = false;
                    loop {
                        tokio::select! {
                            n = client.read(&mut sent) => {
                                let n = n.unwrap_or(0);
                                upload |= sent.starts_with(b"PUT ");
                                if n == 0 || server.write_all(&sent[..n]).await.is_err() {
                                    break;
                                }
                            }
                            n = server.read(&mut answer) => {
                                let n = n.unwrap_or(0);
                                if n == 0 || upload || client.write_all(&answer[..n]).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                });
            }
        });
        address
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
    /// failure; the session's `ETag` moved though nothing was uploaded.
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
            let etag = w.base().document_etag.as_deref();
            assert_eq!(etag, Some("\"srv\""), "{case:?}");
        }
    }

    /// A cancel that lands while the upload is on its way cannot recall it,
    /// so the line says the time may be stored, and the session stays on the
    /// `ETag` it holds. Mutations caught: the cancel reported as a stamp that
    /// was not stored, the session's `ETag` moved.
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
            let etag = w.base().document_etag.as_deref();
            assert_eq!(etag, Some("\"srv\""), "{case:?}");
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
                "could not read the OBS credentials",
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
    /// cannot be read or is too large. Mutation caught: such a failure
    /// reported as a stamp that was not stored.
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
            (
                Case::GiteaApprove,
                ResponseTemplate::new(202).set_body_bytes(vec![b' '; MAX_API_BODY + 1]),
                "response body exceeds the 16777216-byte limit",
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

    /// An upload TeReGen does not answer is given up within the budget, 15
    /// seconds for a decision, and the line says it may be stored. Mutations
    /// caught: the wait unbounded, which stores the stamp late; the timeout
    /// reported as not stored; another budget than the documented one.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn an_unanswered_upload_is_given_up_within_the_budget() {
        let case = Case::ObsApprove;
        let slow = ResponseTemplate::new(202).set_delay(Duration::from_secs(8));
        let mut w = world(case, served(&copy(case)), slow, case.accepted()).await;
        let started = std::time::Instant::now();
        assert_eq!(BUDGET, Duration::from_secs(15));

        stamp_within(&mut w.session, now(), Duration::from_secs(1)).await;

        assert!(started.elapsed() < Duration::from_secs(6));
        let lines = w.lines();
        let said = maybe_recorded(&lines);
        assert_eq!(said, "TeReGen did not answer within 1s");
        assert_eq!(w.base().document_etag.as_deref(), Some("\"srv\""));
    }

    /// A decision on a PI report with uncommitted edits stamps it, and the
    /// saved copy follows the stamp's `ETag`: a later session restores the
    /// edits. Mutation caught: the saved copy left on the `ETag` TeReGen no
    /// longer holds.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_decision_on_a_dirty_report_leaves_its_saved_edits_restorable() {
        for case in [Case::ObsApprove, Case::ObsReject] {
            let dir = tempfile::tempdir().unwrap();
            let stored = Stored::new(copy(case));
            let server = serving(case, &stored).await;
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &server));
            let mut first = loaded_in(dir.path(), &server, case, &[]).await;
            edit(&mut first);

            decide(case, &mut first, &[]).await.unwrap();

            assert_eq!(stored.etag(), "\"v1\"", "{case:?}");
            let base = first.metadata().base();
            assert_eq!(base.document_etag, Some(stored.etag()), "{case:?}");
            let saved = saved_copy(dir.path(), case);
            assert_eq!(saved["etag"], json!(stored.etag()), "{case:?}");
            assert_eq!(saved["document"]["comment"], json!(EDIT), "{case:?}");
            drop(first);
            let later = loaded_in(dir.path(), &server, case, &["--restore-uncommitted"]).await;
            assert_eq!(comment(&later).as_deref(), Some(EDIT), "{case:?}");
        }
    }

    /// Edits an earlier session saved and this one neither restored nor
    /// discarded are not overwritten by the stamp: the saved copy keeps them
    /// and the time and process they were saved by, and only its `ETag` moves,
    /// so a later session restores them. Mutations caught: the loaded document
    /// saved over the edits, the saved copy left on the older `ETag`, this
    /// process or the current time written into it.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_decision_keeps_the_edits_an_earlier_session_saved() {
        for case in [Case::ObsApprove, Case::ObsReject] {
            let dir = tempfile::tempdir().unwrap();
            let stored = Stored::new(copy(case));
            let server = serving(case, &stored).await;
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &server));
            let mut first = loaded_in(dir.path(), &server, case, &[]).await;
            edit(&mut first);
            drop(first);
            let mut wanted = saved_by_another_process(dir.path(), case);
            let mut second = loaded_in(dir.path(), &server, case, &[]).await;
            assert_eq!(comment(&second).as_deref(), Some("stored on teregen"));

            decide(case, &mut second, &[]).await.unwrap();

            assert_eq!(stored.etag(), "\"v1\"", "{case:?}");
            wanted["etag"] = json!("\"v1\"");
            assert_eq!(saved_copy(dir.path(), case), wanted, "{case:?}");
            assert_eq!(wanted["document"]["comment"], json!(EDIT), "{case:?}");
            drop(second);
            let later = loaded_in(dir.path(), &server, case, &["--restore-uncommitted"]).await;
            assert_eq!(comment(&later).as_deref(), Some(EDIT), "{case:?}");
        }
    }

    /// Saved edits that cannot be moved to the stamp's `ETag`, here in a report
    /// directory that is not writable, are only logged: the decision succeeds,
    /// prints no further line and the session is on the stored copy, while the
    /// saved file stays as it was. Mutations caught: the failure reported as a
    /// stamp that was not stored, the warning dropped.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn saved_edits_that_cannot_be_moved_are_only_logged() {
        use std::fs::{Permissions, set_permissions};
        use std::os::unix::fs::PermissionsExt as _;
        for case in [Case::ObsApprove, Case::ObsReject] {
            let mut w = willing(case).await;
            let dir = tempfile::tempdir().unwrap();
            w.session.metadata_mut().base_mut().path = Some(dir.path().join("log"));
            edit(&mut w.session);
            let file = mtui_testreport::uncommitted::file_in(dir.path());
            let saved = std::fs::read(&file).unwrap();
            set_permissions(dir.path(), Permissions::from_mode(0o500)).unwrap();
            let denied = std::fs::write(dir.path().join("probe"), b"")
                .expect_err("premise: the directory is not writable (root?)");

            log_capture::start();
            let decided = w.decide(&[]).await;
            let logged = log_capture::take();

            // Lets `tempdir` clean up.
            set_permissions(dir.path(), Permissions::from_mode(0o700)).unwrap();
            decided.unwrap();
            assert_eq!(w.lines(), case.printed(), "{case:?}");
            let warned: Vec<String> = logged
                .into_iter()
                .filter(|e| e.message.as_deref() == Some("uncommitted document edits not saved"))
                .filter_map(|e| e.error)
                .collect();
            let wanted = format!("writing {}: {denied}", file.display());
            assert_eq!(warned, [wanted], "{case:?}");
            let etag = w.base().document_etag.as_deref();
            assert_eq!(etag, Some("\"fresh\""), "{case:?}");
            assert!(std::fs::read(&file).unwrap() == saved, "{case:?}");
        }
    }

    /// When another client changed the document since the edits were made,
    /// the stamp is written onto that copy and the saved edits stay on the
    /// older `ETag`: the session's next write and a later restore both still
    /// meet the conflict. Mutation caught: the saved copy and the session
    /// moved to the stamp's `ETag` whatever copy it was written onto.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_decision_after_another_clients_change_keeps_the_conflict() {
        for case in [Case::ObsApprove, Case::ObsReject] {
            let dir = tempfile::tempdir().unwrap();
            let stored = Stored::new(copy(case));
            let server = serving(case, &stored).await;
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &server));
            let mut first = loaded_in(dir.path(), &server, case, &[]).await;
            edit(&mut first);
            let saved = saved_copy(dir.path(), case);
            stored.change_comment("changed by another client");

            decide(case, &mut first, &[]).await.unwrap();

            assert_eq!(stored.etag(), "\"v2\"", "{case:?}");
            let at = &stored.copy()["statistics"]["time"]["timeline"]["decided_at"];
            assert!(at.is_string(), "{case:?}");
            let base = first.metadata().base();
            assert_eq!(base.document_etag.as_deref(), Some("\"v0\""), "{case:?}");
            assert_eq!(saved_copy(dir.path(), case), saved, "{case:?}");
            assert_eq!(saved["etag"], json!("\"v0\""), "{case:?}");
            let client = teregen_v2_writer(&first).unwrap();
            let commit = crate::commands::commit::upload_and_report(&mut first, &client).await;
            let refused = commit.err().map(|e| e.to_string());
            let changed = "uploading to teregen failed: the report changed under you; reload \
                           before writing again";
            assert_eq!(refused.as_deref(), Some(changed), "{case:?}");
            drop(first);
            let flag = ["--restore-uncommitted"];
            let (_later, restored) = load_in(dir.path(), &server, case, &flag).await;
            let err = restored.unwrap_err().to_string();
            let refused = format!("loaded {}, but not restored: ", case.id());
            assert!(err.starts_with(&refused), "{case:?}: {err}");
            assert!(
                err.contains("the server's has changed since"),
                "{case:?}: {err}"
            );
        }
    }

    /// A decision that first records onto the document (`approve -r`,
    /// `reject --reviewer`, `approve --override`) is stamped onto the copy
    /// the record stored, and the session ends on the stamp's `ETag`.
    /// Mutation caught: the stamp skipped after a record.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_decision_that_records_first_is_stamped_on_the_recorded_copy() {
        let rows: [(Case, &[&str]); 4] = [
            (Case::ObsApprove, &["-r", "bob"]),
            (Case::GiteaApprove, &["-r", "bob"]),
            (Case::ObsReject, &["--reviewer", "bob"]),
            (Case::GiteaApprove, &["--override", "known and accepted"]),
        ];
        for (case, extra) in rows {
            let stored = Stored::new(copy(case));
            let mut w = world(case, stored.clone(), stored.clone(), case.accepted()).await;
            let overriding = extra[0] == "--override";
            w.session.config.report_approve_check = overriding;
            w.session.config.report_approve_override_mcp = overriding;
            w.session.metadata_mut().base_mut().document_etag = Some(stored.etag());
            let _wd = set_bare_report_wd(&mut w.session);

            w.decide(extra).await.unwrap();

            let sent = uploads(&w.teregen).await;
            let onto: Vec<&str> = sent
                .iter()
                .map(|upload| upload.headers["if-match"].to_str().unwrap())
                .collect();
            assert_eq!(onto, ["\"v0\"", "\"v1\""], "{case:?} {extra:?}");
            assert_eq!(w.base().document_etag, Some("\"v2\"".to_owned()));
            let first: Value = serde_json::from_slice(&sent[0].body).unwrap();
            let mut wanted = first.clone();
            wanted["statistics"]["time"]["timeline"] =
                json!({"decided_at": decided_at_of(&sent[1])});
            assert_eq!(stored.copy(), wanted, "{case:?} {extra:?}");
            assert_ne!(first, copy(case), "{case:?} {extra:?}");
            assert!(w.lines().contains(&case.done()), "{case:?} {extra:?}");
        }
    }

    /// A connection that drops once the upload was sent leaves no answer, so
    /// the line says the time may be stored. Mutation caught: a transport
    /// failure of the upload reported as a stamp that was not stored.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn an_upload_whose_connection_drops_may_have_been_stored() {
        for case in [Case::ObsReject, Case::GiteaApprove] {
            let mut w = willing(case).await;
            w.session.config.teregen_api_v2 = dropping_uploads(*w.teregen.address()).await;

            w.decide(&[]).await.unwrap();

            assert_eq!(uploads(&w.teregen).await.len(), 1, "{case:?}");
            let lines = w.lines();
            assert_eq!(
                maybe_recorded(&lines),
                "error sending request: connection closed before message completed",
                "{case:?}"
            );
            assert!(lines.contains(&case.done()), "{case:?}");
            assert_eq!(w.base().document_etag.as_deref(), Some("\"srv\""));
        }
    }

    /// When that happens on a PI report with uncommitted edits, the session and
    /// the saved copy stay on the older `ETag`, though TeReGen stored the
    /// stamp. Mutations caught: the session's `ETag` moved, the saved copy
    /// rewritten or deleted.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn an_upload_whose_connection_drops_leaves_the_saved_edits_alone() {
        for case in [Case::ObsApprove, Case::ObsReject] {
            let dir = tempfile::tempdir().unwrap();
            let stored = Stored::new(copy(case));
            let server = serving(case, &stored).await;
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &server));
            let mut session = loaded_in(dir.path(), &server, case, &[]).await;
            edit(&mut session);
            let file = mtui_testreport::uncommitted::file_in(&dir.path().join(case.id()));
            let saved = std::fs::read(&file).unwrap();
            session.config.teregen_api_v2 = dropping_uploads(*server.address()).await;

            decide(case, &mut session, &[]).await.unwrap();

            assert_eq!(stored.etag(), "\"v1\"", "{case:?}");
            let base = session.metadata().base();
            assert_eq!(base.document_etag.as_deref(), Some("\"v0\""), "{case:?}");
            assert!(std::fs::read(&file).ok() == Some(saved), "{case:?}");
        }
    }

    /// The cause is printed as one line of at most 500 characters, whatever
    /// it carries. Mutations caught: the cause printed as it came, or
    /// uncapped.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn the_cause_is_printed_as_one_bounded_line() {
        let case = Case::ObsApprove;
        let mut w = willing(case).await;
        let long = "x".repeat(600);
        w.session.metadata_mut().base_mut().schema_drift = Some(format!("a\nb\u{1b}[31m{long}"));

        w.decide(&[]).await.unwrap();

        let whole = format!("teregen's report schema differs from this mtui's (a b{long})");
        let kept: String = whole.chars().take(500).collect();
        let lines = w.lines();
        assert_eq!(lines.len(), case.printed().len() + 1, "{lines:?}");
        assert_eq!(not_recorded(&lines), format!("{kept}{TRUNCATION_MARK}"));
    }

    /// The time is taken once the backend has answered, not when it was
    /// asked: the second named ends later than the post's delay. Mutation
    /// caught: the time taken before the post, in `reject` or on either
    /// backend in `approve`.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn the_time_is_taken_once_the_backend_has_answered() {
        let mut worlds = Vec::new();
        let mut oscrc = String::new();
        for case in CASES {
            let slow = case.accepted().set_delay(Duration::from_millis(1200));
            let mut w = world(case, served(&copy(case)), EchoDocument, slow).await;
            oscrc += &std::fs::read_to_string(w._dir.path().join("oscrc")).unwrap();
            drop(w.oscrc.take());
            worlds.push(w);
        }
        // One oscrc for all four, which decide at once to wait only once.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("oscrc"), oscrc).unwrap();
        let _oscrc = NoOscrc::set_to(&dir.path().join("oscrc"));
        let before = chrono::DateTime::<chrono::Utc>::from(SystemTime::now()).timestamp_millis();

        let decided = worlds.iter_mut().map(|w| w.decide(&[]));
        let results = futures::future::join_all(decided).await;

        for (w, result) in worlds.iter().zip(results) {
            result.unwrap();
            let sent = uploads(&w.teregen).await;
            assert_eq!(sent.len(), 1, "{:?}", w.case);
            let at = decided_at_of(&sent[0]);
            let ends = (utc_seconds(&at) + 1) * 1000;
            assert!(ends > before + 1100, "{:?} {at} {before}", w.case);
        }
    }

    /// Without a report document there is nothing to stamp: nothing is sent
    /// and nothing more printed. Mutation caught: the missing document
    /// reported as a stamp that was not stored.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_report_without_a_document_is_not_stamped() {
        for case in [Case::ObsApprove, Case::ObsReject] {
            let mut w = willing(case).await;
            w.session.metadata_mut().base_mut().document = None;

            w.decide(&[]).await.unwrap();

            assert_eq!(w.posts().await, 1, "{case:?}");
            assert_eq!(w.stamp_requests().await, [""; 0], "{case:?}");
            assert_eq!(w.lines(), case.printed(), "{case:?}");
        }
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
