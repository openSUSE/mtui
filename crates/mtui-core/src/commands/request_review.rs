//! The `request_review` command — ask for review of the loaded update in Slack.
//!
//! Posts a request naming the update's RRID into the configured channel, records
//! the resulting message on the report document, and optionally watches it for
//! reviewer reactions. Three deliberate choices:
//!
//! * **The watch is opt-in (`--watch`).** It runs for up to an hour, and over
//!   MCP a blocking call outliving the client's timeout looks like a hang.
//! * **The marker is uploaded, not just recorded.** `approve` gates on it and
//!   the approver is often someone else.
//! * **Rate limiting is not failure.** A `429` leaves the watch running;
//!   counting it would end the watch early and report "no reaction".

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use clap::{Arg, ArgAction, ArgMatches};
use mtui_datasources::teregen::TeregenV2;
use mtui_datasources::{PostedMessage, Slack, SlackError, is_ack_reaction, is_nack_reaction};
use mtui_testreport::SlackReviewMarker;
use mtui_types::report_document::SlackRef;
use tokio_util::sync::CancellationToken;

use crate::command::{Command, OneTemplate, Scope};
use crate::commands::apicall::teregen_v2_writer;
use crate::commands::commit::{RecordError, record_onto_document};
use crate::commands::support::{
    if_revision_arg, pending_edits_guard, print_revision, require_document, require_update,
    revision_gate, revision_pin, stale_hash_gate, template_completion, untouched_minimal_guard,
};
use crate::error::{CommandError, CommandResult};
use crate::session::Session;

/// How long to wait after a rate-limit reply that carried no `Retry-After`.
const DEFAULT_BACKOFF: Duration = Duration::from_secs(30);

/// Upper bound on any single back-off, so a hostile or mistaken `Retry-After`
/// cannot park the watch for hours.
const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// Lower bound on any single back-off, so `Retry-After: 0` is not a tight loop.
const MIN_BACKOFF: Duration = Duration::from_secs(1);

/// Consecutive hard failures tolerated before the watch gives up.
const MAX_CONSECUTIVE_FAILURES: u32 = 5;

/// How a watch ended, so the summary can say something true.
#[derive(Debug, PartialEq, Eq)]
enum WatchOutcome {
    /// A reviewer reacted with an approval emoji.
    Approved(Vec<String>),
    /// A reviewer reacted with a rejection emoji.
    Rejected(Vec<String>),
    /// The watch window elapsed with no verdict.
    TimedOut,
    /// The user pressed Ctrl-C.
    Interrupted,
    /// The watch stopped because Slack kept failing.
    Failed(String),
}

/// Spreads a poll interval by ±15% so instances watching one channel do not
/// converge; clock noise suffices (decorrelation, not unpredictability).
fn jittered(base: Duration) -> Duration {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::from(d.subsec_nanos()));
    // Map the noise onto [0.85, 1.15] in integer arithmetic.
    let factor = 85 + (nanos % 31);
    Duration::from_millis(base.as_millis() as u64 * factor / 100)
}

/// The message posted to Slack. The RRID appears verbatim so the request traces
/// back to the update, and later verification binds to this message.
fn review_message(rrid: &str, category: &str, note: Option<&str>) -> String {
    let mut msg = format!("Please review {rrid}");
    if !category.is_empty() {
        msg.push_str(&format!(" ({category})"));
    }
    if let Some(note) = note.filter(|n| !n.trim().is_empty()) {
        msg.push('\n');
        msg.push_str(note.trim());
    }
    msg
}

/// Build a Slack client from the session config, mapping the refusal reasons
/// to command errors that say what to do about them.
fn slack_client(session: &Session) -> Result<Slack, CommandError> {
    Slack::from_config_with(&session.config, || session.http_client()).map_err(|e| match e {
        SlackError::Disabled => CommandError::Other(
            "Slack integration is disabled; enable it with `config set slack_enabled true` \
             or the `[slack] enabled` config key"
                .to_owned(),
        ),
        other => CommandError::Other(format!("could not build Slack client: {other}")),
    })
}

/// Resolve the channel to post to: `--channel` wins over the configured one.
fn resolve_channel(session: &Session, args: &ArgMatches) -> Result<String, CommandError> {
    let channel = args
        .get_one::<String>("channel")
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| session.config.slack_channel.clone());
    if channel.is_empty() {
        return Err(CommandError::Other(format!(
            "{}",
            SlackError::MissingChannel
        )));
    }
    Ok(channel)
}

/// Poll `posted` until a verdict, the deadline, or a cancellation.
///
/// `cancel` is the session's cancellation seam — the REPL fires it on Ctrl-C,
/// the MCP job layer on `job_cancel` — and either stops the watch at its next
/// sleep with [`WatchOutcome::Interrupted`]. Returns the outcome rather than
/// printing it, so the caller owns all display.
async fn watch(
    slack: &Slack,
    posted: &PostedMessage,
    poll: Duration,
    timeout: Duration,
    bot_id: Option<&str>,
    cancel: &CancellationToken,
) -> WatchOutcome {
    let deadline = Instant::now() + timeout;
    let mut failures: u32 = 0;

    loop {
        // Poll before sleeping, so an already-acked request is recognised at
        // once and an elapsed deadline still gets exactly one look.
        match slack.reactions(&posted.channel, &posted.ts).await {
            Ok(reactions) => {
                failures = 0;
                let voters = |names: &[String]| -> Vec<String> {
                    let mut v: Vec<String> = names.to_vec();
                    // The bot's own reactions are not review decisions.
                    if let Some(bot) = bot_id {
                        v.retain(|u| u != bot);
                    }
                    v.sort();
                    v.dedup();
                    v
                };
                let acked: Vec<String> = voters(
                    &reactions
                        .iter()
                        .filter(|r| is_ack_reaction(&r.name))
                        .flat_map(|r| r.users.clone())
                        .collect::<Vec<_>>(),
                );
                let nacked: Vec<String> = voters(
                    &reactions
                        .iter()
                        .filter(|r| is_nack_reaction(&r.name))
                        .flat_map(|r| r.users.clone())
                        .collect::<Vec<_>>(),
                );
                // Checked first: an objection must not be silently outvoted.
                if !nacked.is_empty() {
                    return WatchOutcome::Rejected(nacked);
                }
                if !acked.is_empty() {
                    return WatchOutcome::Approved(acked);
                }
            }
            // Throttling is not a failure — it is Slack asking us to wait.
            Err(SlackError::RateLimited { retry_after }) => {
                let wait = retry_after
                    .map_or(DEFAULT_BACKOFF, Duration::from_secs)
                    .clamp(MIN_BACKOFF, MAX_BACKOFF);
                tracing::debug!(?wait, "rate limited; backing off");
                if sleep_or_interrupt(cancel, jittered(wait), deadline).await {
                    return WatchOutcome::Interrupted;
                }
                if Instant::now() >= deadline {
                    return WatchOutcome::TimedOut;
                }
                continue;
            }
            Err(e) => {
                failures += 1;
                let msg = e.to_string();
                tracing::warn!(failures, "Slack reaction poll failed: {msg}");
                if failures >= MAX_CONSECUTIVE_FAILURES {
                    return WatchOutcome::Failed(msg);
                }
            }
        }

        if Instant::now() >= deadline {
            return WatchOutcome::TimedOut;
        }
        if sleep_or_interrupt(cancel, jittered(poll), deadline).await {
            return WatchOutcome::Interrupted;
        }
    }
}

/// Sleep for `dur` (never past `deadline`), returning `true` if `cancel` fired.
/// Interrupting the sleep rather than letting the press kill the process is what
/// tells the user their request *was* posted — only the watching stopped.
///
/// Selects the session's cancellation token, never `tokio::signal::ctrl_c`: one
/// *attributable* interrupt source, reached by the REPL's forwarded Ctrl-C and
/// an MCP `job_cancel` alike. A raw signal branch is unreachable from a headless
/// tool call, and on a stdio server sharing the operator's terminal it fires
/// every listener at once, stopping watches nobody asked to stop.
async fn sleep_or_interrupt(cancel: &CancellationToken, dur: Duration, deadline: Instant) -> bool {
    let remaining = deadline.saturating_duration_since(Instant::now());
    let dur = dur.min(remaining);
    tokio::select! {
        () = tokio::time::sleep(dur) => false,
        () = cancel.cancelled() => true,
    }
}

/// Store the marker on the report document and upload it to teregen — the
/// upload matters because `approve` gates on the marker and the approver may be
/// on another machine. Mirrors `approve`'s reviewer record including its
/// ordering: the in-memory field is set only once the write succeeded, so a
/// caller treating failure as fatal cannot proceed otherwise.
async fn record_marker(
    session: &mut Session,
    marker: &SlackReviewMarker,
    allow_stale: bool,
) -> Result<(), CommandError> {
    require_document(session)?;
    let client = teregen_v2_writer(session)?;
    record_marker_document(session, &client, marker, allow_stale).await
}

/// The document-path half of [`record_marker`]: set `people.reviewer.slack` on
/// the document and upload it with the artifacts. The in-memory marker is set
/// only once the upload succeeded.
async fn record_marker_document(
    session: &mut Session,
    client: &TeregenV2,
    marker: &SlackReviewMarker,
    allow_stale: bool,
) -> Result<(), CommandError> {
    record_onto_document(session, client, &["people.reviewer"], allow_stale, |doc| {
        doc.people.reviewer.slack = Some(SlackRef {
            channel: marker.channel.clone(),
            ts: marker.ts.clone(),
        });
    })
    .await
    .map_err(|e| match e {
        RecordError::Refused(e) => e,
        RecordError::Upload(e) => {
            CommandError::Other(format!("failed to record the marker on teregen: {e}"))
        }
        RecordError::ArtifactsFailed(n) => CommandError::Other(format!(
            "{n} artifact upload(s) failed; the marker is stored on teregen, re-run \
             request_review to retry the artifacts"
        )),
    })?;
    session.metadata_mut().base_mut().slack_review = Some(marker.clone());
    Ok(())
}

/// Requests review of the loaded update in Slack.
///
/// With `--if-revision`, refuses before anything is posted or uploaded unless
/// the loaded document still has that revision, and prints the revision the
/// recorded marker left.
pub struct RequestReview;

#[async_trait]
impl Command for RequestReview {
    fn name(&self) -> &'static str {
        "request_review"
    }

    fn about(&self) -> Option<&'static str> {
        Some("Requests review of the loaded update in Slack.")
    }

    fn scope(&self) -> Scope {
        Scope::Explicit
    }

    fn one_template(&self, args: &ArgMatches) -> Option<OneTemplate> {
        revision_pin(args)
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        cmd.arg(
            Arg::new("channel")
                .short('c')
                .long("channel")
                .value_name("CHANNEL")
                .help("Channel to post to, overriding the configured one"),
        )
        .arg(
            Arg::new("message")
                .short('m')
                .long("message")
                .value_name("TEXT")
                .help("Extra context appended to the review request"),
        )
        .arg(
            Arg::new("watch")
                .short('w')
                .long("watch")
                .action(ArgAction::SetTrue)
                .help(
                    "After posting, watch the message for reviewer reactions until a \
                     verdict or timeout (Ctrl-C / job_cancel stops it). Over MCP, pair this with \
                     background=true so the call does not outlive the client timeout",
                ),
        )
        .arg(
            Arg::new("allow_stale")
                .long("allow-stale")
                .action(ArgAction::SetTrue)
                .help(
                    "Request review of a template that loaded with a stale Gitea hash \
                     (load_template --force-continue); refused otherwise.",
                ),
        )
        .arg(if_revision_arg(
            "Request review only while the loaded document is the one this revision names \
             (the `revision` the MCP report_* tools and session_info return); nothing is \
             posted to Slack or uploaded otherwise. The revision the document has after \
             the request was recorded onto it is printed.",
        ))
    }

    fn complete(&self, session: &Session, text: &str, _line: &str) -> Vec<String> {
        let mut out: Vec<String> = [
            "-c",
            "--channel",
            "-m",
            "--message",
            "-w",
            "--watch",
            "--allow-stale",
            "--if-revision",
        ]
        .iter()
        .filter(|f| f.starts_with(text))
        .map(|s| (*s).to_owned())
        .collect();
        out.extend(template_completion(session, text));
        out
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        let rrid = require_update(session)?;
        // Before the post, so a stale-loaded report is refused with nothing
        // in Slack.
        stale_hash_gate(session, args.get_flag("allow_stale"))?;
        let revision_given =
            revision_gate(session, args, "nothing was posted to Slack or uploaded")?;
        let slack = slack_client(session)?;
        let channel = resolve_channel(session, args)?;
        untouched_minimal_guard(session, "request_review", "the request")?;
        // The record refuses these too, but only once the message is out.
        pending_edits_guard(session, &rrid.to_string())?;

        // Validate first, so a bad token is reported as such rather than as a
        // confusing failure on the post.
        let bot_id = match slack.auth_test().await {
            Ok(id) => Some(id),
            Err(e) => {
                return Err(CommandError::Other(format!(
                    "Slack authentication failed: {e}"
                )));
            }
        };

        let category = session.metadata().base().category.clone();
        let note = args.get_one::<String>("message").map(String::as_str);
        let text = review_message(&rrid.to_string(), &category, note);

        let posted = slack
            .post_message(&channel, &text)
            .await
            .map_err(|e| CommandError::Other(format!("failed to post review request: {e}")))?;

        // From here on the request exists in Slack; the template must say so
        // even if the watch below is interrupted.
        let marker = SlackReviewMarker {
            channel: posted.channel.clone(),
            ts: posted.ts.clone(),
        };
        let recorded = match record_marker(session, &marker, true).await {
            Ok(()) => true,
            Err(e) => {
                // Failing here would misreport a real, visible message as
                // not sent; but the approval gate reads this marker, so say
                // now that approve will refuse.
                let msg = session.display.yellow(&format!(
                    "warning: review request posted, but recording it failed: {e}\n\
                     approve will not see this request; re-run request_review once fixed"
                ));
                session.display.println(&msg);
                false
            }
        };

        session
            .display
            .println(&format!("requested review of {rrid} in {channel}"));
        if recorded {
            session
                .display
                .println("recorded the request on the report document and uploaded it");
        }
        if revision_given {
            print_revision(session);
        }

        if !args.get_flag("watch") {
            return Ok(());
        }

        let poll = Duration::from_secs(session.config.slack_poll_interval);
        let timeout = Duration::from_secs(session.config.slack_watch_timeout);
        // Both surfaces read this line: Ctrl-C in the REPL, `job_cancel` over
        // MCP, where there is no Ctrl-C at all.
        session.display.println(&format!(
            "watching for reactions (up to {}s, Ctrl-C / job_cancel to stop)",
            timeout.as_secs()
        ));

        let cancel = session.cancel_token();
        let outcome = watch(&slack, &posted, poll, timeout, bot_id.as_deref(), &cancel).await;
        report(session, &rrid.to_string(), &outcome);

        // Over MCP the caller needs a failed tool call, not a success whose
        // text happens to say otherwise.
        if let WatchOutcome::Failed(e) = outcome {
            return Err(CommandError::Other(format!("Slack watch failed: {e}")));
        }
        Ok(())
    }
}

/// Print the watch result.
fn report(session: &mut Session, rrid: &str, outcome: &WatchOutcome) {
    let line = match outcome {
        WatchOutcome::Approved(users) => session.display.green(&format!(
            "{rrid}: review approved in Slack by {}",
            users.join(", ")
        )),
        WatchOutcome::Rejected(users) => session.display.red(&format!(
            "{rrid}: review rejected in Slack by {}",
            users.join(", ")
        )),
        WatchOutcome::TimedOut => session
            .display
            .yellow(&format!("{rrid}: no review reaction before the timeout")),
        WatchOutcome::Interrupted => session.display.yellow(&format!(
            "{rrid}: stopped watching; the request is still posted"
        )),
        WatchOutcome::Failed(e) => session.display.red(&format!(
            "{rrid}: stopped watching after repeated errors: {e}"
        )),
    };
    session.display.println(&line);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testkit::{matches, session_with_hosts};
    use mtui_datasources::{HttpClient, VerifyPolicy};
    use serde_json::json;
    use wiremock::matchers::path;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const CHANNEL: &str = "C0123456789";
    const TS: &str = "1700000000.000100";

    #[test]
    fn scope_is_explicit() {
        // A remote-write command (#575): posting a Slack review request must
        // never implicitly fan out over every loaded template.
        assert_eq!(RequestReview.scope(), Scope::Explicit);
    }

    fn slack_for(server: &MockServer) -> Slack {
        let http = HttpClient::new(VerifyPolicy::Default(true)).expect("client builds");
        Slack::with_client(http, "xoxb-test".to_owned(), &server.uri()).expect("builds")
    }

    async fn mount(server: &MockServer, api_method: &str, body: serde_json::Value) {
        Mock::given(path(format!("/{api_method}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    /// Mount the auth + post endpoints a successful `call` needs.
    async fn mount_post_path(server: &MockServer) {
        mount(
            server,
            "auth.test",
            json!({ "ok": true, "user_id": "UBOT" }),
        )
        .await;
        mount(
            server,
            "chat.postMessage",
            json!({ "ok": true, "channel": CHANNEL, "ts": TS }),
        )
        .await;
    }

    /// A session with Slack enabled and pointed at `server`.
    fn slack_session(server: &MockServer) -> (Session, crate::commands::testkit::Buffer) {
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:2", &["h1"], "ok");
        session.config.slack_enabled = true;
        session.config.slack_token = "xoxb-test".to_owned();
        session.config.slack_channel = CHANNEL.to_owned();
        session.config.slack_api_url = server.uri();
        (session, buf)
    }

    #[test]
    fn review_message_names_the_rrid_verbatim() {
        // The RRID ties the Slack thread back to an update.
        let msg = review_message("SUSE:Maintenance:1:2", "recommended", None);
        assert!(msg.contains("SUSE:Maintenance:1:2"), "{msg}");
        assert!(msg.contains("recommended"), "{msg}");

        // An extra note is appended, and an empty one adds no stray blank line.
        let with_note = review_message("SUSE:Maintenance:1:2", "", Some("  urgent  "));
        assert!(with_note.ends_with("urgent"), "{with_note}");
        assert_eq!(review_message("R", "", Some("   ")), "Please review R");
    }

    #[test]
    fn jitter_stays_within_fifteen_percent() {
        let base = Duration::from_secs(100);
        for _ in 0..50 {
            let j = jittered(base);
            assert!(
                j >= Duration::from_secs(85) && j <= Duration::from_secs(115),
                "jitter out of range: {j:?}"
            );
        }
    }

    #[tokio::test]
    async fn disabled_slack_refuses_with_an_actionable_message() {
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:2", &["h1"], "ok");
        // The default state: the integration is off.
        let args = matches(&RequestReview, &[]);
        let err = RequestReview.call(&mut session, &args).await.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("disabled"), "{msg}");
        assert!(msg.contains("slack_enabled"), "says how to fix it: {msg}");
    }

    #[tokio::test]
    async fn missing_channel_refuses_before_posting() {
        let server = MockServer::start().await;
        let (mut session, _buf) = slack_session(&server);
        session.config.slack_channel = String::new();

        let args = matches(&RequestReview, &[]);
        let err = RequestReview.call(&mut session, &args).await.unwrap_err();
        assert!(err.to_string().contains("channel"), "{err}");
        // Nothing was sent: the guard runs before any request.
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn posts_and_reports_the_request() {
        let server = MockServer::start().await;
        mount_post_path(&server).await;
        let (mut session, buf) = slack_session(&server);

        let args = matches(&RequestReview, &[]);
        RequestReview.call(&mut session, &args).await.unwrap();

        let out = buf.contents();
        assert!(out.contains("requested review"), "{out}");
    }

    #[tokio::test]
    async fn a_failed_marker_write_warns_but_keeps_the_post_reported() {
        let server = MockServer::start().await;
        mount_post_path(&server).await;
        let (mut session, buf) = slack_session(&server);
        // No document: recording the marker is refused after the post.
        assert!(session.metadata().base().document.is_none());

        let args = matches(&RequestReview, &[]);
        RequestReview.call(&mut session, &args).await.unwrap();

        let out = buf.contents();
        // The message really was posted; reporting failure would be a lie.
        assert!(out.contains("requested review"), "{out}");
        assert!(out.contains("warning"), "{out}");
        assert!(out.contains("no report document loaded"), "{out}");
        // And the user is told the consequence: approve will refuse.
        assert!(out.contains("approve will not see"), "{out}");
        // The success line must NOT appear when nothing was recorded.
        assert!(!out.contains("uploaded it"), "{out}");
    }

    #[tokio::test]
    async fn without_watch_no_reactions_are_polled() {
        let server = MockServer::start().await;
        mount_post_path(&server).await;
        let (mut session, _buf) = slack_session(&server);

        let args = matches(&RequestReview, &[]);
        RequestReview.call(&mut session, &args).await.unwrap();

        let polled = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .any(|r| r.url.path().contains("reactions.get"));
        assert!(!polled, "watch is opt-in; nothing should have been polled");
    }

    #[tokio::test]
    async fn watch_reports_an_approval() {
        let server = MockServer::start().await;
        mount_post_path(&server).await;
        mount(
            &server,
            "reactions.get",
            json!({ "ok": true, "message": { "reactions": [
                { "name": "+1::skin-tone-3", "users": ["U1"] }
            ]}}),
        )
        .await;
        let (mut session, buf) = slack_session(&server);
        session.config.slack_watch_timeout = 5;

        let args = matches(&RequestReview, &["--watch"]);
        RequestReview.call(&mut session, &args).await.unwrap();

        let out = buf.contents();
        assert!(out.contains("approved"), "{out}");
        assert!(out.contains("U1"), "{out}");
    }

    #[tokio::test]
    async fn a_rejection_outranks_a_simultaneous_approval() {
        let server = MockServer::start().await;
        mount_post_path(&server).await;
        // Two reviewers disagree. The objection must not be outvoted silently.
        mount(
            &server,
            "reactions.get",
            json!({ "ok": true, "message": { "reactions": [
                { "name": "+1", "users": ["U1"] },
                { "name": "-1", "users": ["U2"] }
            ]}}),
        )
        .await;
        let (mut session, buf) = slack_session(&server);
        session.config.slack_watch_timeout = 5;

        let args = matches(&RequestReview, &["--watch"]);
        RequestReview.call(&mut session, &args).await.unwrap();

        let out = buf.contents();
        assert!(out.contains("rejected"), "{out}");
        assert!(out.contains("U2"), "{out}");
    }

    #[tokio::test]
    async fn the_bots_own_reaction_is_not_a_review() {
        let server = MockServer::start().await;
        mount_post_path(&server).await;
        // Some workspaces auto-react; that must not self-approve.
        mount(
            &server,
            "reactions.get",
            json!({ "ok": true, "message": { "reactions": [
                { "name": "+1", "users": ["UBOT"] }
            ]}}),
        )
        .await;
        let (mut session, buf) = slack_session(&server);
        session.config.slack_watch_timeout = 1;
        session.config.slack_poll_interval = 1;

        let args = matches(&RequestReview, &["--watch"]);
        RequestReview.call(&mut session, &args).await.unwrap();

        let out = buf.contents();
        assert!(out.contains("no review reaction"), "{out}");
        assert!(!out.contains("approved"), "{out}");
    }

    /// A cancel stops the watch at its next sleep and says so, but the command
    /// still succeeds: the request was posted and stays posted. The cancel is
    /// the session's own token, which both a REPL Ctrl-C and an MCP
    /// `job_cancel` fire — nothing raises a real signal here.
    #[tokio::test]
    async fn a_cancel_stops_the_watch_but_keeps_the_request_posted() {
        let server = MockServer::start().await;
        mount_post_path(&server).await;
        // Nobody reacted: without the cancel this polls until the timeout.
        mount(
            &server,
            "reactions.get",
            json!({ "ok": true, "message": { "reactions": [] }}),
        )
        .await;
        let (mut session, buf) = slack_session(&server);
        // The interval exceeds the deadline, so the one sleep is deadline-
        // bounded: ignoring the cancel would time out seconds later, not stop.
        session.config.slack_watch_timeout = 5;
        session.config.slack_poll_interval = 60;
        // Cancelled before the call, so the first inter-poll sleep observes it
        // — no timing race, and the poll before it still gets one honest look.
        session.cancel_token().cancel();

        let args = matches(&RequestReview, &["--watch"]);
        // Not an error: the posting succeeded, only the watching stopped.
        RequestReview.call(&mut session, &args).await.unwrap();

        let out = buf.contents();
        assert!(
            out.contains("stopped watching; the request is still posted"),
            "{out}"
        );
        assert!(!out.contains("no review reaction"), "not a timeout: {out}");
    }

    /// The rate-limit branch takes its own sleep, so it needs its own
    /// interrupt arm: a Ctrl-C waiting out a minute-long 429 looks like a hang.
    #[tokio::test]
    async fn a_cancel_interrupts_the_rate_limit_backoff() {
        let server = MockServer::start().await;
        // Slack asking us to wait a full minute.
        Mock::given(path("/reactions.get"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "60"))
            .mount(&server)
            .await;
        let slack = slack_for(&server);
        let posted = PostedMessage {
            channel: CHANNEL.to_owned(),
            ts: TS.to_owned(),
        };
        let cancel = CancellationToken::new();
        cancel.cancel();

        // The bound is the assertion: this back-off asks for 60s, so a branch
        // ignoring the token could not return this quickly.
        let outcome = tokio::time::timeout(
            Duration::from_secs(2),
            watch(
                &slack,
                &posted,
                Duration::from_millis(10),
                Duration::from_secs(600),
                None,
                &cancel,
            ),
        )
        .await
        .expect("the back-off must observe the cancel");

        assert_eq!(outcome, WatchOutcome::Interrupted);
    }

    /// The seam is the *only* interrupt source: an uncancelled watch runs to
    /// its deadline exactly as before.
    #[tokio::test]
    async fn an_uncancelled_token_does_not_interrupt_the_watch() {
        let server = MockServer::start().await;
        mount(
            &server,
            "reactions.get",
            json!({ "ok": true, "message": { "reactions": [] }}),
        )
        .await;
        let slack = slack_for(&server);
        let posted = PostedMessage {
            channel: CHANNEL.to_owned(),
            ts: TS.to_owned(),
        };

        let outcome = watch(
            &slack,
            &posted,
            Duration::from_millis(10),
            Duration::from_millis(50),
            None,
            &CancellationToken::new(),
        )
        .await;

        assert_eq!(outcome, WatchOutcome::TimedOut);
    }

    #[tokio::test]
    async fn watch_gives_up_after_repeated_failures_and_fails_the_command() {
        let server = MockServer::start().await;
        mount_post_path(&server).await;
        mount(
            &server,
            "reactions.get",
            json!({ "ok": false, "error": "message_not_found" }),
        )
        .await;
        let (mut session, buf) = slack_session(&server);
        session.config.slack_watch_timeout = 60;
        session.config.slack_poll_interval = 1;

        let args = matches(&RequestReview, &["--watch"]);
        let err = RequestReview.call(&mut session, &args).await.unwrap_err();

        // A watch that could never see the message is a failed command, so an
        // MCP caller gets a failed tool call, not a hopeful summary.
        assert!(err.to_string().contains("message_not_found"), "{err}");
        assert!(
            buf.contents().contains("repeated errors"),
            "{}",
            buf.contents()
        );
    }

    #[tokio::test]
    async fn rate_limiting_does_not_count_as_a_failure() {
        let server = MockServer::start().await;
        Mock::given(path("/reactions.get"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "1"))
            .mount(&server)
            .await;
        let slack = slack_for(&server);
        let posted = PostedMessage {
            channel: CHANNEL.to_owned(),
            ts: TS.to_owned(),
        };

        // Deadline well inside MAX_CONSECUTIVE_FAILURES worth of polls, so
        // throttling counting as failure would show up as Failed.
        let outcome = watch(
            &slack,
            &posted,
            Duration::from_millis(10),
            Duration::from_millis(1200),
            None,
            &CancellationToken::new(),
        )
        .await;

        assert_eq!(outcome, WatchOutcome::TimedOut);
    }

    #[tokio::test]
    async fn watch_times_out_with_an_elapsed_deadline_after_one_poll() {
        let server = MockServer::start().await;
        mount(
            &server,
            "reactions.get",
            json!({ "ok": true, "message": { "reactions": [] }}),
        )
        .await;
        let slack = slack_for(&server);
        let posted = PostedMessage {
            channel: CHANNEL.to_owned(),
            ts: TS.to_owned(),
        };

        // Zero puts the deadline at the loop's start, already reached when the
        // first poll returns however fast the machine. A small non-zero one
        // races: answered inside it, the loop sleeps ~0 and polls again.
        let outcome = watch(
            &slack,
            &posted,
            Duration::from_secs(60),
            Duration::ZERO,
            None,
            &CancellationToken::new(),
        )
        .await;

        assert_eq!(outcome, WatchOutcome::TimedOut);
        // The loop polls before it sleeps, so an already-expired watch still
        // reports what the message looks like rather than nothing.
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_zero_retry_after_does_not_become_a_tight_loop() {
        let server = MockServer::start().await;
        // "Retry after 0 seconds" taken literally is a zero-length back-off,
        // spinning against the endpoint that asked us to slow down.
        Mock::given(path("/reactions.get"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "0"))
            .mount(&server)
            .await;
        let slack = slack_for(&server);
        let posted = PostedMessage {
            channel: CHANNEL.to_owned(),
            ts: TS.to_owned(),
        };

        let outcome = watch(
            &slack,
            &posted,
            Duration::from_millis(10),
            Duration::from_millis(250),
            None,
            &CancellationToken::new(),
        )
        .await;

        assert_eq!(outcome, WatchOutcome::TimedOut);
        // The floor holds the second poll past the deadline, so the quarter
        // second buys one request; without MIN_BACKOFF, thousands.
        let polls = server.received_requests().await.unwrap().len();
        assert!(
            polls <= 2,
            "backed off instead of spinning, got {polls} polls"
        );
    }

    #[test]
    fn completion_offers_the_flags() {
        let (session, _buf) = session_with_hosts("SUSE:Maintenance:1:2", &["h1"], "ok");
        let out = RequestReview.complete(&session, "--w", "");
        assert!(out.contains(&"--watch".to_owned()), "{out:?}");
    }

    #[test]
    fn channel_flag_overrides_the_configured_channel() {
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:2", &["h1"], "ok");
        session.config.slack_channel = "#configured".to_owned();
        let args = matches(&RequestReview, &["--channel", "#override"]);
        assert_eq!(resolve_channel(&session, &args).unwrap(), "#override");

        let args = matches(&RequestReview, &[]);
        assert_eq!(resolve_channel(&session, &args).unwrap(), "#configured");
    }

    mod document_path {
        use wiremock::matchers::{method, path as wpath};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        use super::*;
        use crate::commands::testkit::teregen::{
            EchoDocument, document_put_body, hold_unsent_edits, load_minimal_report,
            minimal_document, mount_auth_success, set_bare_report_wd, store_path,
            teregen_v2_client, untouched_minimal_refusal, write_oscrc,
        };
        use crate::commands::testkit::{NoOscrc, fake_report};
        use crate::session::Activation;

        const ID: &str = "SUSE:Maintenance:1:2";

        fn marker() -> SlackReviewMarker {
            SlackReviewMarker {
                channel: CHANNEL.to_owned(),
                ts: TS.to_owned(),
            }
        }

        fn document_session() -> (Session, tempfile::TempDir) {
            let (mut session, _buf) = session_with_hosts(ID, &["h1"], "ok");
            let tmp = set_bare_report_wd(&mut session);
            let base = session.metadata_mut().base_mut();
            base.document = Some(minimal_document(ID));
            base.document_etag = Some("\"stale\"".to_owned());
            (session, tmp)
        }

        #[tokio::test]
        async fn records_the_marker_on_the_document() {
            let server = MockServer::start().await;
            let (_store, store_file) = store_path();
            mount_auth_success(&server).await;
            Mock::given(method("PUT"))
                .and(wpath(format!("/reports/{ID}")))
                .respond_with(
                    ResponseTemplate::new(202)
                        .set_body_string(serde_json::to_string(&minimal_document(ID)).unwrap()),
                )
                .mount(&server)
                .await;
            let (mut session, tmp) = document_session();
            let client = teregen_v2_client(&server, store_file);

            record_marker_document(&mut session, &client, &marker(), false)
                .await
                .unwrap();

            let body = document_put_body(&server, ID).await;
            assert_eq!(
                body.pointer("/people/reviewer/slack"),
                Some(&json!({ "channel": CHANNEL, "ts": TS }))
            );
            assert_eq!(session.metadata().base().slack_review, Some(marker()));
            assert!(!tmp.path().join("log").exists());
        }

        /// The marker upload is a document upload, so it prints the SVN mirror
        /// line too. Mutation caught: reading the mirror only on `commit`.
        #[tokio::test]
        async fn recording_the_marker_prints_the_mirror_state() {
            let server = MockServer::start().await;
            let (_store, store_file) = store_path();
            mount_auth_success(&server).await;
            Mock::given(method("PUT"))
                .and(wpath(format!("/reports/{ID}")))
                .respond_with(
                    ResponseTemplate::new(202)
                        .set_body_string(serde_json::to_string(&minimal_document(ID)).unwrap())
                        .insert_header("etag", "\"fresh\""),
                )
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(wpath(format!("/reports/{ID}/mirror")))
                .respond_with(ResponseTemplate::new(200).set_body_json(
                    json!({"state": "pending", "document_etag": "fresh", "job": {"id": 7}}),
                ))
                .mount(&server)
                .await;
            let (mut session, buf) = session_with_hosts(ID, &["h1"], "ok");
            let _tmp = set_bare_report_wd(&mut session);
            let base = session.metadata_mut().base_mut();
            base.document = Some(minimal_document(ID));
            base.document_etag = Some("\"stale\"".to_owned());
            let client = teregen_v2_client(&server, store_file);

            record_marker_document(&mut session, &client, &marker(), false)
                .await
                .unwrap();

            let out = buf.contents();
            assert!(
                out.lines()
                    .any(|l| l == "SVN mirror: commit pending (job 7)"),
                "{out}"
            );
        }

        #[tokio::test]
        async fn a_412_leaves_the_marker_unset() {
            let server = MockServer::start().await;
            let (_store, store_file) = store_path();
            mount_auth_success(&server).await;
            Mock::given(method("PUT"))
                .and(wpath(format!("/reports/{ID}")))
                .respond_with(ResponseTemplate::new(412).set_body_json(json!({})))
                .mount(&server)
                .await;
            let (mut session, _tmp) = document_session();
            let before = session.metadata().base().document.clone();
            let client = teregen_v2_client(&server, store_file);

            record_marker_document(&mut session, &client, &marker(), false)
                .await
                .unwrap_err();

            let base = session.metadata().base();
            assert_eq!(base.slack_review, None);
            assert_eq!(base.document, before);
        }

        /// `record_marker` on a document report reaches the teregen writer (and so
        /// fails on the missing oscrc).
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        // `set_var`/`remove_var` are `unsafe` in edition 2024; `#[serial]` makes
        // the mutation of the process-global `$OSC_CONFIG` exclusive.
        #[allow(unsafe_code)]
        async fn record_marker_routes_a_document_report_to_teregen() {
            let (mut session, _tmp) = document_session();

            // SAFETY: inside the `#[serial(osc_config_env)]` critical section.
            unsafe { std::env::set_var("OSC_CONFIG", "/nonexistent/oscrc-for-tests") };
            let res = record_marker(&mut session, &marker(), false).await;
            // SAFETY: still inside that critical section.
            unsafe { std::env::remove_var("OSC_CONFIG") };

            let err = res.unwrap_err();
            assert!(
                err.to_string()
                    .contains("could not read the OBS credentials"),
                "{err}"
            );
        }

        /// `request_review` on a stale-loaded template refuses before anything
        /// is posted; `--allow-stale` posts and records. Both mounts accept 2xx
        /// with a call count, so neither a post nor an upload can hide.
        async fn stale_world(
            posts: u64,
            puts: u64,
        ) -> (Session, MockServer, MockServer, tempfile::TempDir) {
            let (mut session, _buf, slack, teregen, tmp) = world(posts, puts).await;
            session.metadata_mut().base_mut().stale_hash_warning =
                Some("template hash mismatch (stale checkout)".to_owned());
            (session, slack, teregen, tmp)
        }

        /// [`stale_world`] without the stale hash, keeping its display buffer.
        async fn world(
            posts: u64,
            puts: u64,
        ) -> (
            Session,
            crate::commands::testkit::Buffer,
            MockServer,
            MockServer,
            tempfile::TempDir,
        ) {
            let slack = MockServer::start().await;
            mount(
                &slack,
                "auth.test",
                json!({ "ok": true, "user_id": "UBOT" }),
            )
            .await;
            Mock::given(path("/chat.postMessage"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({ "ok": true, "channel": CHANNEL, "ts": TS })),
                )
                .expect(posts)
                .mount(&slack)
                .await;
            let teregen = MockServer::start().await;
            mount_auth_success(&teregen).await;
            Mock::given(method("PUT"))
                .and(wpath(format!("/reports/{ID}")))
                .respond_with(EchoDocument)
                .expect(puts)
                .mount(&teregen)
                .await;

            let (mut session, buf) = slack_session(&slack);
            session.config.obs_api_url = teregen.uri();
            session.config.teregen_api_v2 = teregen.uri();
            let tmp = set_bare_report_wd(&mut session);
            let base = session.metadata_mut().base_mut();
            base.document = Some(minimal_document(ID));
            base.document_etag = Some("\"stale\"".to_owned());
            (session, buf, slack, teregen, tmp)
        }

        #[tokio::test]
        async fn a_stale_loaded_template_posts_and_uploads_nothing() {
            let (mut session, slack, teregen, _tmp) = stale_world(0, 0).await;

            let err = RequestReview
                .call(&mut session, &matches(&RequestReview, &[]))
                .await
                .unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m) if m.contains("--allow-stale")),
                "{err:?}"
            );
            assert_eq!(session.metadata().base().slack_review, None);
            slack.verify().await;
            teregen.verify().await;
        }

        /// A stale-loaded template is refused as such even when the revision
        /// is stale too. Mutation caught: the revision gate ahead of the
        /// stale-hash gate.
        #[tokio::test]
        async fn a_stale_hash_outranks_a_stale_revision() {
            let (mut session, slack, teregen, _tmp) = stale_world(0, 0).await;
            let args = matches(&RequestReview, &["--if-revision", "r000000000000"]);

            let err = RequestReview.call(&mut session, &args).await.unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m) if m.contains("--allow-stale")),
                "{err:?}"
            );
            slack.verify().await;
            teregen.verify().await;
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn allow_stale_posts_and_records_the_marker() {
            let (mut session, slack, teregen, _tmp) = stale_world(1, 1).await;
            let dir = tempfile::tempdir().unwrap();
            let args = matches(&RequestReview, &["--allow-stale"]);

            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
            RequestReview.call(&mut session, &args).await.unwrap();

            assert_eq!(session.metadata().base().slack_review, Some(marker()));
            slack.verify().await;
            teregen.verify().await;
        }

        /// A minimal report nobody wrote to is refused before Slack hears of
        /// it: recording the marker would upload it. With a verdict written
        /// locally the request is posted and recorded. A pending saved copy
        /// is refused as that, and uncommitted edits with no tester content
        /// are named. Mutations caught: the guard removed or placed after the
        /// post; refusing every minimal report; the saved-copy check dropped;
        /// a dirty report taken for an untouched one, or let through.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn an_untouched_minimal_report_is_not_posted_or_uploaded() {
            for state in ["untouched", "dirty", "pending", "touched"] {
                let touched = state == "touched";
                let sent = u64::from(touched);
                let (mut session, _buf, slack, teregen, _tmp) = world(sent, sent).await;
                load_minimal_report(&mut session, |doc| {
                    if touched {
                        doc["verdict"] = "PASSED".into();
                    }
                });
                let (verb, what) = ("request_review", "the request");
                let wanted = match state {
                    "dirty" | "pending" => {
                        hold_unsent_edits(&mut session, state == "pending", verb, what)
                    }
                    _ => untouched_minimal_refusal(ID, verb, what),
                };
                let dir = tempfile::tempdir().unwrap();

                let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
                let result = RequestReview
                    .call(&mut session, &matches(&RequestReview, &[]))
                    .await;

                if touched {
                    result.unwrap();
                    assert_eq!(session.metadata().base().slack_review, Some(marker()));
                } else {
                    assert_eq!(result.unwrap_err().to_string(), wanted, "{state}");
                    assert!(slack.received_requests().await.unwrap().is_empty());
                    assert!(teregen.received_requests().await.unwrap().is_empty());
                    assert_eq!(session.metadata().base().slack_review, None);
                }
                slack.verify().await;
                teregen.verify().await;
            }
        }

        /// While a saved copy of earlier edits is pending, a full report and a
        /// minimal one with tester content are refused before Slack hears of
        /// it; a report that is only dirty is posted and its marker uploaded.
        /// Mutations caught: the guard removed, placed after the post, or
        /// refusing every dirty report.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn pending_saved_edits_are_not_posted_or_uploaded() {
            for (minimal, pending) in [(false, true), (true, true), (false, false), (true, false)] {
                let case = format!("minimal: {minimal}, pending: {pending}");
                let calls = u64::from(!pending);
                let (mut session, _buf, slack, teregen, _tmp) = world(calls, calls).await;
                if minimal {
                    load_minimal_report(&mut session, |doc| doc["verdict"] = "PASSED".into());
                }
                let wanted =
                    hold_unsent_edits(&mut session, pending, "request_review", "the request");
                let dir = tempfile::tempdir().unwrap();

                let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
                let result = RequestReview
                    .call(&mut session, &matches(&RequestReview, &[]))
                    .await;

                let recorded = session.metadata().base().slack_review.clone();
                if pending {
                    let sent = slack.received_requests().await.unwrap();
                    assert!(sent.is_empty(), "{case}: {sent:?}");
                    assert_eq!(result.unwrap_err().to_string(), wanted, "{case}");
                    assert!(teregen.received_requests().await.unwrap().is_empty());
                    assert_eq!(recorded, None, "{case}");
                } else {
                    result.unwrap();
                    assert_eq!(recorded, Some(marker()), "{case}");
                }
                slack.verify().await;
                teregen.verify().await;
            }
        }

        /// With two templates loaded, the active one's saved edits count,
        /// whichever was loaded first. Mutation caught: the guard asking about
        /// the first or the last loaded template.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn the_active_templates_pending_edits_refuse_beside_another() {
            const OTHER: &str = "SUSE:Maintenance:2:2";
            for holder in [ID, OTHER] {
                let (mut session, _buf, slack, teregen, _tmp) = world(0, 0).await;
                session.templates.add(fake_report(OTHER, &["h2"], "ok"));
                assert_eq!(session.templates.rrids(), [ID, OTHER]);
                assert!(matches!(session.activate(holder), Activation::Active));
                let base = session.metadata_mut().base_mut();
                base.document = Some(minimal_document(holder));
                base.document_etag = Some("\"e1\"".to_owned());
                let wanted = hold_unsent_edits(&mut session, true, "request_review", "the request");
                assert!(wanted.starts_with(holder), "{wanted}");
                let dir = tempfile::tempdir().unwrap();

                let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
                let err = RequestReview
                    .call(&mut session, &matches(&RequestReview, &[]))
                    .await
                    .unwrap_err();

                assert_eq!(err.to_string(), wanted);
                for server in [&slack, &teregen] {
                    let sent = server.received_requests().await.unwrap();
                    assert!(sent.is_empty(), "{holder}: {sent:?}");
                }
            }
        }

        /// Mutation caught: the record relying on the check made before the
        /// post.
        #[tokio::test]
        async fn recording_the_marker_refuses_pending_saved_edits() {
            let (mut session, _buf, _slack, teregen, _tmp) = world(0, 0).await;
            let wanted = hold_unsent_edits(&mut session, true, "request_review", "the request");
            let (_store, store_file) = store_path();
            let client = teregen_v2_client(&teregen, store_file);

            let err = record_marker_document(&mut session, &client, &marker(), false)
                .await
                .unwrap_err();

            assert_eq!(err.to_string(), wanted);
            assert_eq!(session.metadata().base().slack_review, None);
            teregen.verify().await;
        }

        /// `--if-revision` naming another document posts and uploads nothing;
        /// the current revision, and no flag at all, are the controls that
        /// prove the same fixture can do both. Mutations caught: the gate
        /// removed, placed after the post, or refusing every revision; the
        /// new revision printed without the flag, or before the marker is
        /// recorded.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_stale_revision_posts_and_uploads_nothing() {
            let stale = "r000000000000";
            for case in ["stale", "current", "none"] {
                let posts = u64::from(case != "stale");
                let (mut session, buf, slack, teregen, _tmp) = world(posts, posts).await;
                let dir = tempfile::tempdir().unwrap();
                let read = session.metadata().base().document_revision().unwrap();
                let read = read.unwrap();
                let argv = match case {
                    "stale" => vec!["--if-revision", stale],
                    "current" => vec!["--if-revision", &read],
                    _ => Vec::new(),
                };

                let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
                let res = RequestReview
                    .call(&mut session, &matches(&RequestReview, &argv))
                    .await;

                let out = buf.contents();
                let lines: Vec<&str> = out
                    .lines()
                    .filter(|l| l.starts_with("document revision: "))
                    .collect();
                let base = session.metadata().base();
                if case == "stale" {
                    assert_eq!(
                        res.unwrap_err().to_string(),
                        format!(
                            "the report changed since you read it (revision {stale}, now \
                             {read}); nothing was posted to Slack or uploaded. Read it again \
                             and retry with its revision"
                        )
                    );
                    assert_eq!(base.slack_review, None);
                    assert_eq!(lines, Vec::<&str>::new(), "{out}");
                } else {
                    res.unwrap();
                    assert_eq!(base.slack_review, Some(marker()), "{case}");
                    let now = base.document_revision().unwrap().unwrap();
                    assert_ne!(now, read, "{case}: premise, the record moved the revision");
                    let wants = if case == "current" {
                        vec![format!("document revision: {now}")]
                    } else {
                        Vec::new()
                    };
                    assert_eq!(lines, wants, "{case}: {out}");
                }
                slack.verify().await;
                teregen.verify().await;
            }
        }

        /// A marker stored before its artifacts failed moved the revision, so
        /// the run that warns still names it. Mutation caught: the line
        /// printed only when the record succeeded.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_failed_record_still_prints_the_revision() {
            let (mut session, buf, slack, teregen, tmp) = world(1, 1).await;
            Mock::given(method("PUT"))
                .and(wpath(format!("/reports/{ID}/artifacts/h1.log")))
                .respond_with(ResponseTemplate::new(500))
                .expect(1)
                .mount(&teregen)
                .await;
            std::fs::create_dir_all(tmp.path().join("install_logs")).unwrap();
            std::fs::write(tmp.path().join("install_logs/h1.log"), b"log").unwrap();
            let dir = tempfile::tempdir().unwrap();
            let read = session.metadata().base().document_revision().unwrap();
            let read = read.unwrap();
            let args = matches(&RequestReview, &["--if-revision", &read]);

            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
            RequestReview.call(&mut session, &args).await.unwrap();

            let base = session.metadata().base();
            assert_eq!(base.slack_review, None, "premise: the record failed");
            let now = base.document_revision().unwrap().unwrap();
            assert_ne!(now, read, "premise: the stored marker moved the revision");
            let out = buf.contents();
            let from_warning = &out[out.find("warning: ").expect(&out)..];
            assert_eq!(
                from_warning,
                format!(
                    "warning: review request posted, but recording it failed: 1 artifact \
                     upload(s) failed; the marker is stored on teregen, re-run request_review \
                     to retry the artifacts\n\
                     approve will not see this request; re-run request_review once fixed\n\
                     requested review of SUSE:Maintenance:1:2 in {CHANNEL}\n\
                     document revision: {now}\n"
                )
            );
            slack.verify().await;
            teregen.verify().await;
        }

        /// With `--watch` the revision is named before the watch starts, as
        /// the watch can run for an hour or fail. Mutation caught: the line
        /// printed after the watch.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn the_revision_is_printed_before_the_watch() {
            let (mut session, buf, slack, teregen, _tmp) = world(1, 1).await;
            mount(
                &slack,
                "reactions.get",
                json!({ "ok": true, "message": { "reactions": [] }}),
            )
            .await;
            session.config.slack_watch_timeout = 5;
            session.config.slack_poll_interval = 60;
            let dir = tempfile::tempdir().unwrap();
            let read = session.metadata().base().document_revision().unwrap();
            let read = read.unwrap();
            let args = matches(&RequestReview, &["--watch", "--if-revision", &read]);
            // Cancelled up front, so the watch stops at its first sleep.
            session.cancel_token().cancel();

            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
            RequestReview.call(&mut session, &args).await.unwrap();

            let now = session.metadata().base().document_revision().unwrap();
            let now = now.unwrap();
            assert_ne!(now, read, "premise: the record moved the revision");
            let out = buf.contents();
            let from_request = &out[out.find("requested review of ").expect(&out)..];
            assert_eq!(
                from_request,
                format!(
                    "requested review of SUSE:Maintenance:1:2 in {CHANNEL}\n\
                     recorded the request on the report document and uploaded it\n\
                     document revision: {now}\n\
                     watching for reactions (up to 5s, Ctrl-C / job_cancel to stop)\n\
                     SUSE:Maintenance:1:2: stopped watching; the request is still posted\n"
                )
            );
            teregen.verify().await;
        }

        /// Mutation caught: relying on `check_revision`, which passes when no
        /// document is loaded.
        #[tokio::test]
        async fn if_revision_without_a_document_posts_nothing() {
            let slack = MockServer::start().await;
            let (mut session, _buf) = slack_session(&slack);
            let args = matches(&RequestReview, &["--if-revision", "r000000000000"]);

            let err = RequestReview.call(&mut session, &args).await.unwrap_err();

            assert!(matches!(err, CommandError::NoDocument), "{err:?}");
            assert!(slack.received_requests().await.unwrap().is_empty());
        }

        #[test]
        fn allow_stale_completes() {
            let (session, _buf) = session_with_hosts(ID, &["h1"], "ok");
            assert_eq!(
                RequestReview.complete(&session, "--allow", ""),
                vec!["--allow-stale"]
            );
        }
    }
}
