//! Integration tests for the native QAM operations (`mtui_datasources::obs::qam`).
//!
//! Two `wiremock` servers: the OBS API base behind the `ObsClient` calls, and
//! the report host the preconditions read with no OBS auth (the text log for
//! `assign`, the TeReGen v2 document for `approve`/`reject`).
//! Pinned query params and bodies are asserted from `received_requests()`.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use mtui_datasources::http::{HttpClient, VerifyPolicy};
use mtui_datasources::obs::ObsError;
use mtui_datasources::obs::client::{Clock, NoAuth, ObsClient, Wait};
use mtui_datasources::obs::qam;
use mtui_datasources::teregen::TeregenV2;
use mtui_types::RequestReviewID;
use mtui_types::sanitize::one_line;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::unpooled_server::unpooled_server;

const USER: &str = "qamuser";

fn rrid() -> RequestReviewID {
    RequestReviewID::parse("SUSE:Maintenance:1:56789").unwrap()
}

/// A PI-kind RRID, which skips the `qam.suse.de` preconditions.
fn pi_rrid() -> RequestReviewID {
    RequestReviewID::parse("SUSE:PI:1.1:70000").unwrap()
}

fn client_for(server: &MockServer) -> ObsClient {
    ObsClient::with_http(
        HttpClient::new(VerifyPolicy::Default(true)).unwrap(),
        &server.uri(),
        Duration::from_secs(180),
        Arc::new(NoAuth),
    )
}

fn request_xml(state: &str, reviews: &str) -> String {
    format!(
        "<request id='56789'><state name='{state}'/>\
         <action type='maintenance_release'>\
         <source project='SUSE:Maintenance:1' package='p'/></action>\
         {reviews}</request>"
    )
}

fn history(events: &[(&str, &str, &str)]) -> String {
    events
        .iter()
        .map(|(w, t, d)| {
            format!("<history who='{w}' when='{t}'><description>{d}</description></history>")
        })
        .collect()
}

fn group_review(group: &str, state: &str, events: &[(&str, &str, &str)]) -> String {
    format!(
        "<review state='{state}' by_group='{group}'>{}</review>",
        history(events)
    )
}

fn user_review(user: &str, state: &str, events: &[(&str, &str, &str)]) -> String {
    format!(
        "<review state='{state}' by_user='{user}'>{}</review>",
        history(events)
    )
}

const ACCEPT: &str = "Review got accepted";
const ASSIGN: &str = "Review got assigned";
const REOPEN: &str = "Review got reopened";

// Timestamps of the request in #596 (users anonymised).
const T_PRIOR_ASSIGN: &str = "2026-09-01T00:33:57";
const T_PRIOR_APPROVE: &str = "2026-09-01T07:01:36";
const T_REASSIGN: &str = "2026-09-06T08:58:47";

/// The #596 shape: `prior` was assigned and approved; `USER` was then
/// assigned on the already-accepted group review, which OBS records as a
/// reopen by `USER`, plus `USER`'s open user review, whose `Review got
/// assigned` carries the reopen's instant.
fn reassigned_reviews(prior: &str) -> String {
    format!(
        "{}{}{}",
        group_review(
            "qam-sle",
            "accepted",
            &[(prior, T_PRIOR_ASSIGN, ACCEPT), (USER, T_REASSIGN, REOPEN)],
        ),
        user_review(
            prior,
            "accepted",
            &[
                (prior, T_PRIOR_ASSIGN, ASSIGN),
                (prior, T_PRIOR_APPROVE, ACCEPT),
            ],
        ),
        user_review(USER, "new", &[(USER, T_REASSIGN, ASSIGN)]),
    )
}

// The testreport log path is `{reports_url}/{rrid}/log` where `{rrid}` is the
// full RRID string.
const LOG_PATH: &str = "/SUSE:Maintenance:1:56789/log";

// A GET testreport log mock on the reports server.
async fn mount_log(server: &MockServer, body: &str) {
    Mock::given(method("GET"))
        .and(path(LOG_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(server)
        .await;
}

async fn mount_log_status(server: &MockServer, status: u16) {
    Mock::given(method("GET"))
        .and(path(LOG_PATH))
        .respond_with(ResponseTemplate::new(status))
        .mount(server)
        .await;
}

// A GET request/56789 mock on the OBS API server.
async fn mount_get_request(server: &MockServer, body: String) {
    Mock::given(method("GET"))
        .and(path("/request/56789"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(server)
        .await;
}

// A POST request/56789 mock (assign/unassign/changereviewstate).
async fn mount_post_request(server: &MockServer, id: &str) {
    Mock::given(method("POST"))
        .and(path(format!("/request/{id}")))
        .respond_with(ResponseTemplate::new(200).set_body_string("<ok/>"))
        .mount(server)
        .await;
}

// A GET request (collection) mock.
async fn mount_collection(server: &MockServer, body: &str) {
    Mock::given(method("GET"))
        .and(path("/request"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(server)
        .await;
}

async fn mount_group(server: &MockServer, body: &str) {
    Mock::given(method("GET"))
        .and(path("/group"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(server)
        .await;
}

/// The parsed query of the first recorded call matching method + URL path.
async fn query_of(
    server: &MockServer,
    verb: wiremock::http::Method,
    url_path: &str,
) -> Vec<(String, String)> {
    let reqs = server.received_requests().await.unwrap();
    let call = reqs
        .into_iter()
        .find(|r| r.method == verb && r.url.path() == url_path)
        .unwrap_or_else(|| panic!("no {verb:?} call to {url_path} was recorded"));
    call.url
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

fn query_val<'a>(q: &'a [(String, String)], key: &str) -> Option<&'a str> {
    q.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

/// The body of the last recorded POST to `url_path`.
async fn last_post_body(server: &MockServer, url_path: &str) -> String {
    let reqs = server.received_requests().await.unwrap();
    let call = reqs
        .into_iter()
        .rfind(|r| r.method == wiremock::http::Method::POST && r.url.path() == url_path)
        .unwrap_or_else(|| panic!("no POST to {url_path}"));
    String::from_utf8_lossy(&call.body).into_owned()
}

// --------------------------------------------------------------------------- //
// comment                                                                      //
// --------------------------------------------------------------------------- //
#[tokio::test]
async fn comment_posts_raw_unprefixed() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/comments/request/56789"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<ok/>"))
        .mount(&server)
        .await;
    qam::comment(&client_for(&server), &rrid(), "looks good")
        .await
        .unwrap();
    let body = last_post_body(&server, "/comments/request/56789").await;
    assert_eq!(body, "looks good");
}

#[tokio::test]
async fn comment_empty_refused() {
    let server = MockServer::start().await;
    let err = qam::comment(&client_for(&server), &rrid(), "   ")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("empty comment"), "{err}");
}

// --------------------------------------------------------------------------- //
// assign                                                                       //
// --------------------------------------------------------------------------- //

const T_ASSIGNED: &str = "2026-09-01T00:33:57";
const T_APPROVED: &str = "2026-09-02T07:25:47";
const T_REASSIGNED: &str = "2026-09-06T11:24:48";

/// A `<review by_user>` as `withfullhistory=1` renders it: `when`/`who`, its
/// `<comment>`, and its nested `<history>` — the same document both halves of
/// the assign/unassign advice read. [`user_review`] omits the comment.
fn commented_user_review(
    user: &str,
    state: &str,
    when: &str,
    comment: &str,
    events: &[(&str, &str, &str)],
) -> String {
    format!(
        "<review state='{state}' when='{when}' who='{user}' by_user='{user}'>\
         <comment>{comment}</comment>{}</review>",
        history(events)
    )
}

fn reassigned_to(group: &str, user: &str) -> String {
    format!("reassigned review for group {group} to user {user}")
}

fn approving(user: &str) -> String {
    format!(
        "[oscqam] Approving SUSE:Maintenance:1:56789 for {user}. Testreport: \
         https://qam.suse.de/reports/SUSE:Maintenance:1:56789/report"
    )
}

/// `approver` assigned then approved `group`: the group review accepted
/// (event at T_ASSIGNED), their user review accepted at T_APPROVED.
fn approved_reviews(group: &str, approver: &str) -> String {
    group_review(group, "accepted", &[(approver, T_ASSIGNED, ACCEPT)])
        + &commented_user_review(
            approver,
            "accepted",
            T_APPROVED,
            &approving(approver),
            &[
                (approver, T_ASSIGNED, ASSIGN),
                (approver, T_APPROVED, ACCEPT),
            ],
        )
}

/// The #599 request: `approver` approved qam-sle, then `assignee` ran
/// `assign -g qam-sle` (a reason-change event plus an open user review).
fn reassigned_after_approval(approver: &str, assignee: &str) -> String {
    group_review(
        "qam-sle",
        "accepted",
        &[
            (approver, T_ASSIGNED, ACCEPT),
            (assignee, T_REASSIGNED, REOPEN),
        ],
    ) + &commented_user_review(
        approver,
        "accepted",
        T_APPROVED,
        &approving(approver),
        &[
            (approver, T_ASSIGNED, ASSIGN),
            (approver, T_APPROVED, ACCEPT),
        ],
    ) + &commented_user_review(
        assignee,
        "new",
        T_REASSIGNED,
        &reassigned_to("qam-sle", assignee),
        &[(assignee, T_REASSIGNED, ASSIGN)],
    )
}

/// Log + collection mocks, so a refusal is provably the hold check, plus an
/// assignreview POST mock that must never be hit.
async fn mount_refused_assign(api: &MockServer, reports: &MockServer) {
    mount_log(reports, "SUMMARY: PASSED\n").await;
    mount_collection(api, "<collection/>").await;
    Mock::given(method("POST"))
        .and(path("/request/56789"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<ok/>"))
        .expect(0)
        .mount(api)
        .await;
}

async fn assign_groups(
    api: &MockServer,
    reports: &MockServer,
    groups: &[&str],
    force: bool,
) -> Result<qam::AssignOutcome, mtui_datasources::obs::ObsError> {
    let groups: Vec<String> = groups.iter().map(|g| (*g).to_owned()).collect();
    qam::assign(
        &client_for(api),
        &reports.uri(),
        &rrid(),
        USER,
        &groups,
        force,
        false,
    )
    .await
}

async fn post_count(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.method == wiremock::http::Method::POST)
        .count()
}

/// #599: an approved group review is never re-opened by a second assign.
#[tokio::test]
async fn assign_refused_when_group_already_approved() {
    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    mount_get_request(
        &api,
        request_xml("review", &approved_reviews("qam-sle", "alice")),
    )
    .await;
    mount_refused_assign(&api, &reports).await;

    let err = assign_groups(&api, &reports, &["qam-sle"], false)
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "qam-sle review on request 56789 was already accepted by alice on \
         2026-09-01T00:33:57; refusing to assign (it would open a new review for qamuser). \
         If the group must test it again, re-request its review first — mtui has no command \
         for that; `osc review add -G qam-sle 56789` does it"
    );
}

/// `--force` lifts "held by someone else", never "approved" (Gitea's ceiling).
#[tokio::test]
async fn assign_refused_when_approved_even_with_force() {
    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    mount_get_request(
        &api,
        request_xml("review", &approved_reviews("qam-sle", "alice")),
    )
    .await;
    mount_refused_assign(&api, &reports).await;

    let err = assign_groups(&api, &reports, &["qam-sle"], true)
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .starts_with("qam-sle review on request 56789 was already accepted by alice"),
        "{err}"
    );
}

#[tokio::test]
async fn assign_refused_when_held_by_other() {
    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    mount_get_request(
        &api,
        request_xml("review", &reassigned_after_approval("alice", "bob")),
    )
    .await;
    mount_refused_assign(&api, &reports).await;

    let err = assign_groups(&api, &reports, &["qam-sle"], false)
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "qam-sle review on request 56789 is accepted and bob has an open review on the \
         request; refusing to assign (pass --force to override)"
    );
    assert!(
        reports.received_requests().await.unwrap().is_empty(),
        "refused before the qam.suse.de round-trip"
    );
}

/// Green before the fix too — the control for `assign_refused_when_held_by_other`.
#[tokio::test]
async fn assign_force_overrides_held_by_other() {
    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    mount_get_request(
        &api,
        request_xml("review", &reassigned_after_approval("alice", "bob")),
    )
    .await;
    mount_log(&reports, "SUMMARY: PASSED\n").await;
    mount_collection(&api, "<collection/>").await;
    mount_post_request(&api, "56789").await;

    assign_groups(&api, &reports, &["qam-sle"], true)
        .await
        .unwrap();

    let q = query_of(&api, wiremock::http::Method::POST, "/request/56789").await;
    assert_eq!(query_val(&q, "by_group"), Some("qam-sle"));
    assert_eq!(post_count(&api).await, 1);
}

/// One tester, two groups: OBS rewrote alice's single user review to name
/// qam-manager, so qam-sle carries no comment evidence and falls back to its
/// own last actor. A hold alice can still be forced off — not an approval she
/// never made, whose remedy would open a second qam-sle review under her.
#[tokio::test]
async fn assign_refused_when_the_holders_comment_names_their_other_group() {
    let reviews = group_review("qam-sle", "accepted", &[("alice", T_ASSIGNED, ACCEPT)])
        + &group_review(
            "qam-manager",
            "accepted",
            &[("alice", T_REASSIGNED, ACCEPT)],
        )
        + &commented_user_review(
            "alice",
            "new",
            T_REASSIGNED,
            &reassigned_to("qam-manager", "alice"),
            &[("alice", T_REASSIGNED, ASSIGN)],
        );

    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    mount_get_request(&api, request_xml("review", &reviews)).await;
    mount_refused_assign(&api, &reports).await;

    let err = assign_groups(&api, &reports, &["qam-sle"], false)
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "qam-sle review on request 56789 is accepted and alice has an open review on the \
         request; refusing to assign (pass --force to override)"
    );
    assert_eq!(post_count(&api).await, 0);

    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    mount_get_request(&api, request_xml("review", &reviews)).await;
    mount_log(&reports, "SUMMARY: PASSED\n").await;
    mount_collection(&api, "<collection/>").await;
    mount_post_request(&api, "56789").await;

    assign_groups(&api, &reports, &["qam-sle"], true)
        .await
        .expect("--force takes the group over");
    assert_eq!(post_count(&api).await, 1);
    let q = query_of(&api, wiremock::http::Method::POST, "/request/56789").await;
    assert_eq!(query_val(&q, "by_group"), Some("qam-sle"));
}

/// A re-POST would print `assigned` for a no-op and log another reopen.
#[tokio::test]
async fn assign_refused_when_caller_already_holds_it() {
    for force in [false, true] {
        let api = MockServer::start().await;
        let reports = MockServer::start().await;
        mount_get_request(
            &api,
            request_xml("review", &reassigned_after_approval("alice", USER)),
        )
        .await;
        mount_refused_assign(&api, &reports).await;

        let err = assign_groups(&api, &reports, &["qam-sle"], force)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "qamuser already holds the qam-sle review on request 56789; nothing to do — \
             `unassign` to hand it back, unless someone else assigned qamuser: OBS records \
             that against them, so `unassign` refuses too (--force does not re-assign your \
             own review)",
            "force={force}"
        );
    }
}

/// Neither unforceable refusal dead-ends the caller.
#[tokio::test]
async fn assign_refusals_name_a_next_step() {
    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    mount_get_request(
        &api,
        request_xml("review", &approved_reviews("qam-sle", "alice")),
    )
    .await;
    mount_refused_assign(&api, &reports).await;

    let err = assign_groups(&api, &reports, &["qam-sle"], false)
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .ends_with("mtui has no command for that; `osc review add -G qam-sle 56789` does it"),
        "{err}"
    );
    assert_eq!(post_count(&api).await, 0);

    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    mount_get_request(
        &api,
        request_xml("review", &reassigned_after_approval("alice", USER)),
    )
    .await;
    mount_refused_assign(&api, &reports).await;

    let err = assign_groups(&api, &reports, &["qam-sle"], false)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("`unassign` to hand it back"),
        "{err}"
    );
    assert_eq!(post_count(&api).await, 0);

    // The advice, not its wording: `unassign` has to work on the very document
    // that advised it.
    let api = MockServer::start().await;
    mount_get_request(
        &api,
        request_xml("review", &reassigned_after_approval("alice", USER)),
    )
    .await;
    mount_post_request(&api, "56789").await;

    qam::unassign(&client_for(&api), &rrid(), USER, &[])
        .await
        .expect("the advised `unassign` must succeed on this document");
    assert_eq!(post_count(&api).await, 1);
    let q = query_of(&api, wiremock::http::Method::POST, "/request/56789").await;
    assert_eq!(query_val(&q, "revert"), Some("1"));
    assert_eq!(query_val(&q, "by_group"), Some("qam-sle"));
}

/// `osc review accept -G` leaves no user review; the history actor names the approver.
#[tokio::test]
async fn assign_refused_when_group_accepted_directly() {
    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    let reviews = group_review("qam-sle", "accepted", &[("bob", T_APPROVED, ACCEPT)]);
    mount_get_request(&api, request_xml("review", &reviews)).await;
    mount_refused_assign(&api, &reports).await;

    let err = assign_groups(&api, &reports, &["qam-sle"], false)
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "qam-sle review on request 56789 was already accepted by bob on \
         2026-09-02T07:25:47; refusing to assign (it would open a new review for qamuser). \
         If the group must test it again, re-request its review first — mtui has no command \
         for that; `osc review add -G qam-sle 56789` does it"
    );
}

/// `a`, then line breaks, terminal escapes and a bidi control, then `b`, as XML
/// character references; it prints as `a  b`.
const HOSTILE: &str = "a&#10;&#13;&#27;[31m&#27;]0;t&#7;&#x9b;2J&#x202e;&#x2028;b";

/// [`HOSTILE`] as OBS means it.
const HOSTILE_RAW: &str = "a\n\r\u{1b}[31m\u{1b}]0;t\u{7}\u{9b}2J\u{202e}\u{2028}b";

/// [`request_xml`] with the id `id`.
fn request_with_id(id: &str, state: &str, reviews: &str) -> String {
    request_xml(state, reviews).replacen("56789", id, 1)
}

/// The refusal of `assign -g <group>` on `request`, nothing posted.
async fn assign_refusal(request: String, group: &str) -> String {
    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    mount_get_request(&api, request).await;
    mount_refused_assign(&api, &reports).await;
    assign_groups(&api, &reports, &[group], false)
        .await
        .unwrap_err()
        .to_string()
}

#[tokio::test]
async fn held_refusals_print_obs_values_as_one_clean_line() {
    let accepted = |who, when| group_review(HOSTILE, "accepted", &[(who, when, ACCEPT)]);
    let open = |who| user_review(who, "new", &[(who, T_ASSIGNED, ASSIGN)]);

    let approved = request_with_id(HOSTILE, "review", &accepted(HOSTILE, HOSTILE));
    let text = assign_refusal(approved, HOSTILE_RAW).await;
    assert!(
        text.starts_with(
            "a  b review on request a  b was already accepted by a  b on a  b; refusing to assign \
             (it would open a new review for qamuser). If the group must test it again, "
        ),
        "{text:?}"
    );
    assert_eq!(text, one_line(&text, None));

    let held = request_with_id(
        HOSTILE,
        "review",
        &(accepted(HOSTILE, T_ASSIGNED) + &open(HOSTILE)),
    );
    assert_eq!(
        assign_refusal(held, HOSTILE_RAW).await,
        "a  b review on request a  b is accepted and a  b has an open review on the request; \
         refusing to assign (pass --force to override)"
    );

    let own = request_with_id(
        HOSTILE,
        "review",
        &(accepted(USER, T_ASSIGNED) + &open(USER)),
    );
    assert_eq!(
        assign_refusal(own, HOSTILE_RAW).await,
        "qamuser already holds the a  b review on request a  b; nothing to do — `unassign` to \
         hand it back, unless someone else assigned qamuser: OBS records that against them, so \
         `unassign` refuses too (--force does not re-assign your own review)"
    );
}

#[tokio::test]
async fn held_refusals_cut_each_value_past_the_quote_limit() {
    let full = "x".repeat(80);
    let longer = "x".repeat(81);
    for (long, cut, whole) in [
        (full.clone(), full.clone(), &full),
        (longer.clone(), format!("{full}…[truncated]"), &longer),
        // Escape sequences do not use up the limit.
        (
            format!("{}{full}", "\u{1b}[31m".repeat(40)),
            full.clone(),
            &full,
        ),
    ] {
        let accepted = group_review(&long, "accepted", &[(&long, &long, ACCEPT)]);
        let text = assign_refusal(request_with_id(&long, "review", &accepted), &long).await;
        assert!(
            text.starts_with(&format!(
                "{cut} review on request {cut} was already accepted by {cut} on {cut}; refusing"
            )),
            "{text:?}"
        );
        // A cut name would make the suggested command fail.
        assert!(text.contains(&format!(" -G {whole} {whole}`")), "{text:?}");

        let held = group_review("qam-sle", "accepted", &[(&long, T_ASSIGNED, ACCEPT)])
            + &user_review(&long, "new", &[(&long, T_ASSIGNED, ASSIGN)]);
        assert_eq!(
            assign_refusal(request_xml("review", &held), "qam-sle").await,
            format!(
                "qam-sle review on request 56789 is accepted and {cut} has an open review on the \
                 request; refusing to assign (pass --force to override)"
            )
        );
    }
}

#[tokio::test]
async fn a_reviewer_who_only_prints_like_the_caller_is_another_user() {
    let who = "qam&#x202e;user";
    let reviews = group_review("qam-sle", "accepted", &[(who, T_ASSIGNED, ACCEPT)])
        + &user_review(who, "new", &[(who, T_ASSIGNED, ASSIGN)]);
    assert_eq!(
        assign_refusal(request_xml("review", &reviews), "qam-sle").await,
        "qam-sle review on request 56789 is accepted and qamuser has an open review on the \
         request; refusing to assign (pass --force to override)"
    );
}

#[tokio::test]
async fn an_accepted_group_that_only_prints_like_the_asked_one_does_not_refuse_it() {
    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    let reviews = group_review(
        "qam-&#x200b;sle",
        "accepted",
        &[("alice", T_ASSIGNED, ACCEPT)],
    );
    mount_get_request(&api, request_xml("review", &reviews)).await;
    mount_log(&reports, "SUMMARY: PASSED\n").await;
    mount_collection(&api, "<collection/>").await;
    mount_post_request(&api, "56789").await;

    assign_groups(&api, &reports, &["qam-sle"], false)
        .await
        .expect("qam-sle itself is not accepted");
    let q = query_of(&api, wiremock::http::Method::POST, "/request/56789").await;
    assert_eq!(query_val(&q, "by_group"), Some("qam-sle"));
}

/// [`USER`] with a zero-width space: another login that prints the same.
const LOOKALIKE: &str = "qam\u{200b}user";

#[tokio::test]
async fn a_last_actor_who_only_prints_like_one_of_two_holders_does_not_pick_them() {
    let open =
        |who, when| commented_user_review(who, "new", when, &reassigned_to("qam-sle", who), &[]);
    let reviews = group_review(
        "qam-sle",
        "accepted",
        &[("al\u{200b}ice", T_ASSIGNED, ACCEPT)],
    ) + &open("alice", T_ASSIGNED)
        + &open("bob", T_REASSIGNED);
    assert_eq!(
        assign_refusal(request_xml("review", &reviews), "qam-sle").await,
        "qam-sle review on request 56789 is accepted and bob has an open review on the \
         request; refusing to assign (pass --force to override)"
    );
}

/// Callers with a document on which they hold nothing, as the login that
/// prints like theirs holds qam-sle, by an accept or a reopen, or has the open
/// review that would make the caller's own reopen an assignment.
fn held_only_by_a_lookalike() -> [(&'static str, String); 4] {
    [
        (USER, LOOKALIKE, LOOKALIKE, ACCEPT),
        (USER, LOOKALIKE, LOOKALIKE, REOPEN),
        (USER, LOOKALIKE, USER, REOPEN),
        (LOOKALIKE, USER, LOOKALIKE, REOPEN),
    ]
    .map(|(caller, assigned, who, event)| {
        let reviews = group_review("qam-sle", "accepted", &[(who, T_ASSIGNED, event)])
            + &user_review(assigned, "new", &[(assigned, T_ASSIGNED, ASSIGN)]);
        (caller, reviews)
    })
}

#[tokio::test]
async fn unassign_refuses_a_caller_who_only_prints_like_the_holder() {
    for (caller, reviews) in held_only_by_a_lookalike() {
        let api = MockServer::start().await;
        mount_get_request(&api, request_xml("review", &reviews)).await;
        mount_post_request(&api, "56789").await;
        assert_eq!(
            qam::unassign(&client_for(&api), &rrid(), caller, &[])
                .await
                .map_err(|e| e.to_string()),
            Err(format!(
                "{caller} holds no review assignment on request 56789; nothing to unassign"
            )),
            "{reviews:?}"
        );
        assert_eq!(post_count(&api).await, 0);
    }
}

#[tokio::test]
async fn approve_refuses_a_caller_who_only_prints_like_the_holder() {
    for (caller, reviews) in held_only_by_a_lookalike() {
        let api = MockServer::start().await;
        let teregen = MockServer::start().await;
        mount_get_request(&api, request_xml("review", &reviews)).await;
        mount_document(&teregen, document(Some("PASSED"), None)).await;
        mount_post_request(&api, "56789").await;
        assert_eq!(
            approve_as(caller, &api, &teregen)
                .await
                .map_err(|e| e.to_string()),
            Err(format!(
                "{caller} is not assigned to request 56789; assign it to yourself before approving"
            )),
            "{reviews:?}"
        );
        assert_eq!(post_count(&api).await, 0);
    }
}

#[tokio::test]
async fn an_approval_or_revert_by_a_lookalike_does_not_end_the_callers_assignment() {
    let approval = |holder, approver| {
        group_review("qam-sle", "accepted", &[(holder, T_ASSIGNED, ACCEPT)])
            + &user_review(approver, "accepted", &[(approver, T_APPROVED, ACCEPT)])
    };
    let revert = group_review(
        "qam-sle",
        "accepted",
        &[(USER, T_ASSIGNED, ACCEPT), (LOOKALIKE, T_APPROVED, REOPEN)],
    );
    for (caller, reviews) in [
        (USER, approval(USER, LOOKALIKE)),
        (LOOKALIKE, approval(LOOKALIKE, USER)),
        (USER, revert),
    ] {
        let api = MockServer::start().await;
        mount_get_request(&api, request_xml("review", &reviews)).await;
        mount_post_request(&api, "56789").await;
        assert_eq!(
            qam::unassign(&client_for(&api), &rrid(), caller, &[])
                .await
                .map_err(|e| e.to_string()),
            Ok(()),
            "{reviews:?}"
        );
        assert_eq!(posted_groups(&api).await, ["qam-sle"]);
    }
}

#[tokio::test]
async fn unassign_reverts_the_group_as_read() {
    let api = MockServer::start().await;
    let reviews = group_review("qam-\u{200b}sle", "accepted", &[(USER, T_ASSIGNED, ACCEPT)]);
    mount_get_request(&api, request_xml("review", &reviews)).await;
    mount_post_request(&api, "56789").await;
    qam::unassign(&client_for(&api), &rrid(), USER, &[])
        .await
        .unwrap();
    assert_eq!(posted_groups(&api).await, ["qam-\u{200b}sle"]);
}

#[tokio::test]
async fn auto_infer_refuses_an_open_group_that_only_prints_like_the_callers() {
    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    let reviews = group_review("qam-\u{200b}sle", "new", &[]);
    mount_get_request(&api, request_xml("review", &reviews)).await;
    mount_group(&api, MY_GROUPS).await;
    mount_refused_assign(&api, &reports).await;
    assert_eq!(
        assign_groups(&api, &reports, &[], false)
            .await
            .map_err(|e| e.to_string()),
        Err(
            "cannot auto-infer a single qam group to assign qamuser to (open groups the user is \
             in: none); pass -g"
                .to_owned()
        )
    );
}

#[tokio::test]
async fn a_prior_reviewer_who_only_prints_like_the_caller_does_not_lift_the_decline() {
    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    mount_get_request(&api, request_xml("review", "")).await;
    mount_log(&reports, "SUMMARY: PASSED\n").await;
    mount_collection(
        &api,
        &format!(
            "<collection><request id='9'><state name='declined'/>{}{}</request></collection>",
            group_review("qam-sle", "declined", &[]),
            user_review(LOOKALIKE, "declined", &[])
        ),
    )
    .await;
    mount_post_request(&api, "56789").await;
    assert_eq!(
        assign_groups(&api, &reports, &["qam-sle"], false)
            .await
            .map_err(|e| e.to_string()),
        Err(
            "request was previously declined and qamuser was not a prior reviewer; refusing to \
             assign (a re-review needs the original reviewer)"
                .to_owned()
        )
    );
    assert_eq!(post_count(&api).await, 0);
}

#[tokio::test]
async fn refusals_print_the_request_id_as_one_clean_bounded_line() {
    let cut = format!("{}…[truncated]", "1".repeat(80));
    for (id, want) in [(HOSTILE, "a  b"), (&"1".repeat(81), &cut)] {
        assert_eq!(
            assign_refusal(request_with_id(id, "declined", ""), "qam-sle").await,
            format!(
                "request {want} is not open for review (state=\"declined\"); refusing to assign"
            )
        );

        let api = MockServer::start().await;
        mount_get_request(&api, request_with_id(id, "review", "")).await;
        mount_group(&api, "<directory/>").await;
        let client = client_for(&api);
        let err = qam::assign(&client, &api.uri(), &rrid(), USER, &[], false, true)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "no open qam group review on request {want} is in a group qamuser belongs to \
                 (open qam groups: none); pass -g <group> to take one anyway"
            )
        );
        let err = qam::unassign(&client, &rrid(), USER, &[])
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("qamuser holds no review assignment on request {want}; nothing to unassign")
        );
        let err = qam::approve_preflight(&client, &rrid(), USER, &[])
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "qamuser is not assigned to request {want}; assign it to yourself before approving"
            )
        );
    }
}

/// No history (an OBS answer without `withfullhistory`): approved by nobody the
/// document names, still refused.
#[tokio::test]
async fn assign_refused_when_group_accepted_without_history() {
    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    let reviews = "<review state='accepted' by_group='qam-sle'/>";
    mount_get_request(&api, request_xml("review", reviews)).await;
    mount_refused_assign(&api, &reports).await;

    let err = assign_groups(&api, &reports, &["qam-sle"], false)
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "qam-sle review on request 56789 was already accepted; refusing to assign (it would \
         open a new review for qamuser). If the group must test it again, re-request its \
         review first — mtui has no command for that; `osc review add -G qam-sle 56789` \
         does it"
    );
}

/// A group review re-requested after an acceptance is open again: assignable.
/// Green before the fix too — the control for the hold check.
#[tokio::test]
async fn assign_proceeds_when_group_review_was_re_requested() {
    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    let reviews = group_review("qam-sle", "accepted", &[("alice", T_ASSIGNED, ACCEPT)])
        + "<review state='new' by_group='qam-sle'/>";
    mount_get_request(&api, request_xml("review", &reviews)).await;
    mount_log(&reports, "SUMMARY: PASSED\n").await;
    mount_collection(&api, "<collection/>").await;
    mount_post_request(&api, "56789").await;

    assign_groups(&api, &reports, &["qam-sle"], false)
        .await
        .unwrap();
    assert_eq!(post_count(&api).await, 1);
}

/// Every resolved group is checked before any POST, so a refusal never leaves
/// the request half-assigned.
#[tokio::test]
async fn assign_multi_group_refuses_before_any_post() {
    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    let reviews = "<review state='new' by_group='qam-sle'/>".to_owned()
        + &approved_reviews("qam-cloud", "alice");
    mount_get_request(&api, request_xml("review", &reviews)).await;
    mount_refused_assign(&api, &reports).await;

    let err = assign_groups(&api, &reports, &["qam-sle", "qam-cloud"], false)
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .starts_with("qam-cloud review on request 56789 was already accepted"),
        "{err}"
    );
    assert_eq!(
        post_count(&api).await,
        0,
        "qam-sle must not be posted first"
    );
}

#[tokio::test]
async fn assign_explicit_group() {
    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    mount_get_request(&api, request_xml("review", "")).await;
    mount_log(&reports, "SUMMARY: PASSED\n").await;
    mount_collection(&api, "<collection/>").await;
    mount_post_request(&api, "56789").await;

    qam::assign(
        &client_for(&api),
        &reports.uri(),
        &rrid(),
        USER,
        &["qam-sle".to_owned()],
        false,
        false,
    )
    .await
    .unwrap();

    let q = query_of(&api, wiremock::http::Method::POST, "/request/56789").await;
    assert_eq!(query_val(&q, "cmd"), Some("assignreview"));
    assert_eq!(query_val(&q, "reviewer"), Some(USER));
    assert_eq!(query_val(&q, "by_group"), Some("qam-sle"));
}

#[tokio::test]
async fn assign_auto_infers_single_group() {
    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    let reviews =
        "<review state='new' by_group='qam-sle'/><review state='new' by_group='qam-cloud'/>";
    mount_get_request(&api, request_xml("review", reviews)).await;
    mount_log(&reports, "SUMMARY: PASSED\n").await;
    mount_group(&api, "<directory><entry name=\"qam-sle\"/></directory>").await;
    mount_collection(&api, "<collection/>").await;
    mount_post_request(&api, "56789").await;

    qam::assign(
        &client_for(&api),
        &reports.uri(),
        &rrid(),
        USER,
        &[],
        false,
        false,
    )
    .await
    .unwrap();

    let q = query_of(&api, wiremock::http::Method::POST, "/request/56789").await;
    assert_eq!(query_val(&q, "by_group"), Some("qam-sle"));
}

#[tokio::test]
async fn assign_auto_infer_ambiguous_refused() {
    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    let reviews =
        "<review state='new' by_group='qam-sle'/><review state='new' by_group='qam-cloud'/>";
    mount_get_request(&api, request_xml("review", reviews)).await;
    mount_group(
        &api,
        "<directory><entry name=\"qam-sle\"/><entry name=\"qam-cloud\"/></directory>",
    )
    .await;

    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&api)
        .await;

    let err = qam::assign(
        &client_for(&api),
        &reports.uri(),
        &rrid(),
        USER,
        &[],
        false,
        false,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("auto-infer a single"), "{err}");
    assert!(
        err.to_string()
            .ends_with("; pass -g <group>, or --all-groups to take them all"),
        "{err}"
    );
}

#[tokio::test]
async fn assign_refused_when_not_open() {
    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    mount_get_request(&api, request_xml("accepted", "")).await;
    let err = qam::assign(
        &client_for(&api),
        &reports.uri(),
        &rrid(),
        USER,
        &["qam-sle".to_owned()],
        false,
        false,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("not open for review"), "{err}");
}

#[tokio::test]
async fn assign_accepts_state_new() {
    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    mount_get_request(&api, request_xml("new", "")).await;
    mount_log(&reports, "SUMMARY: PASSED\n").await;
    mount_collection(&api, "<collection/>").await;
    mount_post_request(&api, "56789").await;

    qam::assign(
        &client_for(&api),
        &reports.uri(),
        &rrid(),
        USER,
        &["qam-sle".to_owned()],
        false,
        false,
    )
    .await
    .unwrap();
    let q = query_of(&api, wiremock::http::Method::POST, "/request/56789").await;
    assert_eq!(query_val(&q, "by_group"), Some("qam-sle"));
}

#[tokio::test]
async fn assign_refused_when_no_testreport() {
    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    mount_get_request(&api, request_xml("review", "")).await;
    mount_log_status(&reports, 404).await;

    let err = qam::assign(
        &client_for(&api),
        &reports.uri(),
        &rrid(),
        USER,
        &["qam-sle".to_owned()],
        false,
        false,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("no testreport"), "{err}");
}

#[tokio::test]
async fn assign_previous_reject_refused() {
    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    mount_get_request(&api, request_xml("review", "")).await;
    mount_log(&reports, "SUMMARY: PASSED\n").await;
    let declined = "<collection><request id='9'><state name='declined'/>\
         <review state='declined' by_group='qam-sle'/>\
         <review state='declined' by_user='someone-else'/></request></collection>";
    mount_collection(&api, declined).await;

    let err = qam::assign(
        &client_for(&api),
        &reports.uri(),
        &rrid(),
        USER,
        &["qam-sle".to_owned()],
        false,
        false,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("previously declined"), "{err}");
}

#[tokio::test]
async fn assign_previous_reject_proceeds_when_user_was_prior_reviewer() {
    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    mount_get_request(&api, request_xml("review", "")).await;
    mount_log(&reports, "SUMMARY: PASSED\n").await;
    let declined = format!(
        "<collection><request id='9'><state name='declined'/>\
         <review state='declined' by_group='qam-sle'/>\
         <review state='declined' by_user='{USER}'/></request></collection>"
    );
    mount_collection(&api, &declined).await;
    mount_post_request(&api, "56789").await;

    qam::assign(
        &client_for(&api),
        &reports.uri(),
        &rrid(),
        USER,
        &["qam-sle".to_owned()],
        false,
        false,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn assign_previous_reject_proceeds_when_none_declined() {
    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    mount_get_request(&api, request_xml("review", "")).await;
    mount_log(&reports, "SUMMARY: PASSED\n").await;
    let open_related = "<collection><request id='9'><state name='review'/>\
         <review state='new' by_group='qam-sle'/></request></collection>";
    mount_collection(&api, open_related).await;
    mount_post_request(&api, "56789").await;

    qam::assign(
        &client_for(&api),
        &reports.uri(),
        &rrid(),
        USER,
        &["qam-sle".to_owned()],
        false,
        false,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn assign_pins_get_queries() {
    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    let reviews = "<review state='new' by_group='qam-sle'/>";
    mount_get_request(&api, request_xml("review", reviews)).await;
    mount_log(&reports, "SUMMARY: PASSED\n").await;
    mount_group(&api, "<directory><entry name=\"qam-sle\"/></directory>").await;
    mount_collection(&api, "<collection/>").await;
    mount_post_request(&api, "56789").await;

    qam::assign(
        &client_for(&api),
        &reports.uri(),
        &rrid(),
        USER,
        &[],
        false,
        false,
    )
    .await
    .unwrap();

    let get_req = query_of(&api, wiremock::http::Method::GET, "/request/56789").await;
    assert_eq!(query_val(&get_req, "withfullhistory"), Some("1"));
    let get_group = query_of(&api, wiremock::http::Method::GET, "/group").await;
    assert_eq!(query_val(&get_group, "login"), Some(USER));
}

#[tokio::test]
async fn assign_previous_reject_ignores_non_qam_declined() {
    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    mount_get_request(&api, request_xml("review", "")).await;
    mount_log(&reports, "SUMMARY: PASSED\n").await;
    let non_qam = "<collection><request id='9'><state name='declined'/>\
         <review state='declined' by_group='maintenance-team'/></request></collection>";
    mount_collection(&api, non_qam).await;
    mount_post_request(&api, "56789").await;

    qam::assign(
        &client_for(&api),
        &reports.uri(),
        &rrid(),
        USER,
        &["qam-sle".to_owned()],
        false,
        false,
    )
    .await
    .unwrap();
    let q = query_of(&api, wiremock::http::Method::POST, "/request/56789").await;
    assert_eq!(query_val(&q, "by_group"), Some("qam-sle"));
}

/// Asserts `assign` skipped the `qam.suse.de` preconditions for `rrid`: only
/// the request GET and the assign POST reach OBS, and the reports server is
/// never contacted.
async fn assert_assign_skips_preconditions(rrid: &RequestReviewID) {
    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/request/70000"))
        .respond_with(ResponseTemplate::new(200).set_body_string(request_xml("review", "")))
        .mount(&api)
        .await;
    mount_post_request(&api, "70000").await;

    qam::assign(
        &client_for(&api),
        &reports.uri(),
        rrid,
        USER,
        &["qam-sle".to_owned()],
        false,
        false,
    )
    .await
    .unwrap();

    // Only the request GET and the assign POST — no testreport / collection.
    assert_eq!(api.received_requests().await.unwrap().len(), 2);
    assert!(reports.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn assign_skips_preconditions_for_pi() {
    assert_assign_skips_preconditions(&pi_rrid()).await;
}

// --------------------------------------------------------------------------- //
// unassign                                                                     //
// --------------------------------------------------------------------------- //
#[tokio::test]
async fn unassign_reverts_inferred_group() {
    let api = MockServer::start().await;
    let reviews = group_review(
        "qam-sle",
        "accepted",
        &[(USER, "2020-01-01T00:00:00", ACCEPT)],
    );
    mount_get_request(&api, request_xml("review", &reviews)).await;
    mount_post_request(&api, "56789").await;

    qam::unassign(&client_for(&api), &rrid(), USER, &[])
        .await
        .unwrap();
    let q = query_of(&api, wiremock::http::Method::POST, "/request/56789").await;
    assert_eq!(query_val(&q, "revert"), Some("1"));
    assert_eq!(query_val(&q, "by_group"), Some("qam-sle"));
}

#[tokio::test]
async fn unassign_reassigned_reviewer_reverts_inferred_group() {
    let api = MockServer::start().await;
    mount_get_request(
        &api,
        request_xml("review", &reassigned_reviews("prior-tester")),
    )
    .await;
    mount_post_request(&api, "56789").await;

    qam::unassign(&client_for(&api), &rrid(), USER, &[])
        .await
        .unwrap();
    // One GET + exactly one POST: `query_of` returns the *first* POST and the
    // fan-out is sorted, so a phantom revert would hide behind this assertion.
    assert_eq!(api.received_requests().await.unwrap().len(), 2);
    let q = query_of(&api, wiremock::http::Method::POST, "/request/56789").await;
    assert_eq!(query_val(&q, "cmd"), Some("assignreview"));
    assert_eq!(query_val(&q, "revert"), Some("1"));
    assert_eq!(query_val(&q, "reviewer"), Some(USER));
    assert_eq!(query_val(&q, "by_group"), Some("qam-sle"));
}

/// A group the reviewer took and gave back is no longer theirs: without
/// `-g`, `unassign` reverts only the group they still hold.
#[tokio::test]
async fn unassign_skips_a_group_the_reviewer_self_reverted() {
    let api = MockServer::start().await;
    let reviews = format!(
        "{}{}{}",
        group_review(
            "qam-sle",
            "new",
            &[
                (USER, "2026-09-01T00:00:00", ACCEPT),
                (USER, "2026-09-02T00:00:00", REOPEN),
            ],
        ),
        group_review(
            "qam-manager",
            "new",
            &[(USER, "2026-09-03T00:00:00", ACCEPT)],
        ),
        user_review(USER, "new", &[(USER, "2026-09-03T00:00:00", ASSIGN)]),
    );
    mount_get_request(&api, request_xml("review", &reviews)).await;
    mount_post_request(&api, "56789").await;

    qam::unassign(&client_for(&api), &rrid(), USER, &[])
        .await
        .unwrap();
    assert_eq!(api.received_requests().await.unwrap().len(), 2);
    let q = query_of(&api, wiremock::http::Method::POST, "/request/56789").await;
    assert_eq!(query_val(&q, "cmd"), Some("assignreview"));
    assert_eq!(query_val(&q, "revert"), Some("1"));
    assert_eq!(query_val(&q, "by_group"), Some("qam-manager"));
}

/// The reused-review shape: `USER` approved qam-sle, then was assigned
/// qam-manager on that same `by_user` review. Without `-g`, `unassign` must
/// not revert the group they already approved.
#[tokio::test]
async fn unassign_leaves_an_approved_group_alone() {
    let api = MockServer::start().await;
    let reviews = format!(
        "{}{}{}",
        group_review("qam-sle", "accepted", &[(USER, T_PRIOR_ASSIGN, ACCEPT)]),
        group_review("qam-manager", "new", &[(USER, T_REASSIGN, ACCEPT)]),
        user_review(
            USER,
            "new",
            &[
                (USER, T_PRIOR_ASSIGN, ASSIGN),
                (USER, T_PRIOR_APPROVE, ACCEPT),
                (USER, T_REASSIGN, REOPEN),
            ],
        ),
    );
    mount_get_request(&api, request_xml("review", &reviews)).await;
    mount_post_request(&api, "56789").await;

    qam::unassign(&client_for(&api), &rrid(), USER, &[])
        .await
        .unwrap();
    assert_eq!(api.received_requests().await.unwrap().len(), 2);
    let q = query_of(&api, wiremock::http::Method::POST, "/request/56789").await;
    assert_eq!(query_val(&q, "revert"), Some("1"));
    assert_eq!(query_val(&q, "by_group"), Some("qam-manager"));
}

#[tokio::test]
async fn unassign_reverts_explicit_group_over_inferred() {
    let api = MockServer::start().await;
    let reviews = group_review(
        "qam-sle",
        "accepted",
        &[(USER, "2020-01-01T00:00:00", ACCEPT)],
    );
    mount_get_request(&api, request_xml("review", &reviews)).await;
    mount_post_request(&api, "56789").await;

    qam::unassign(&client_for(&api), &rrid(), USER, &["qam-cloud".to_owned()])
        .await
        .unwrap();
    let q = query_of(&api, wiremock::http::Method::POST, "/request/56789").await;
    assert_eq!(query_val(&q, "revert"), Some("1"));
    assert_eq!(query_val(&q, "by_group"), Some("qam-cloud"));
}

#[tokio::test]
async fn unassign_refused_without_assignment() {
    let api = MockServer::start().await;
    mount_get_request(&api, request_xml("review", "")).await;
    let err = qam::unassign(&client_for(&api), &rrid(), USER, &["qam-sle".to_owned()])
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("holds no review assignment"),
        "{err}"
    );
}

// --------------------------------------------------------------------------- //
// approve / reject read the verdict from the report document                  //
// --------------------------------------------------------------------------- //

const DOCUMENT: &str = mtui_types::fixtures::MAINTENANCE_OBS;
const DOCUMENT_PATH: &str = "/reports/SUSE:Maintenance:1:56789";

/// The maintenance fixture with `verdict` and the top-level `comment` set.
fn document(verdict: Option<&str>, comment: Option<&str>) -> String {
    let mut doc: serde_json::Value = serde_json::from_str(DOCUMENT).unwrap();
    doc["verdict"] = verdict.into();
    doc["comment"] = comment.into();
    doc.to_string()
}

fn v2_for(server: &MockServer) -> TeregenV2 {
    TeregenV2::with_client(
        HttpClient::new(VerifyPolicy::Default(true)).unwrap(),
        &server.uri(),
    )
}

async fn mount_document(server: &MockServer, body: String) {
    Mock::given(method("GET"))
        .and(path(DOCUMENT_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(server)
        .await;
}

async fn mount_document_status(server: &MockServer, status: u16) {
    Mock::given(method("GET"))
        .and(path(DOCUMENT_PATH))
        .respond_with(ResponseTemplate::new(status))
        .mount(server)
        .await;
}

/// The user is assigned (their own accepted group review), so the document
/// verdict is the only thing left to refuse on.
async fn mount_assigned_request(api: &MockServer) {
    let reviews = group_review(
        "qam-sle",
        "accepted",
        &[(USER, "2020-01-01T00:00:00", ACCEPT)],
    );
    mount_get_request(api, request_xml("review", &reviews)).await;
}

async fn approve_with(api: &MockServer, teregen: &MockServer) -> Result<(), ObsError> {
    approve_as(USER, api, teregen).await
}

async fn approve_as(caller: &str, api: &MockServer, teregen: &MockServer) -> Result<(), ObsError> {
    qam::approve(
        &client_for(api),
        &v2_for(teregen),
        "https://qam.suse.de/reports",
        &rrid(),
        caller,
        &[],
        None,
    )
    .await
    .map(|_| ())
}

/// `approve` with the opt-in content check under `workflow`: the document read
/// for the verdict is the one checked, and an error finding posts nothing.
#[tokio::test]
async fn the_content_check_refuses_an_unfinished_document_and_posts_nothing() {
    let api = MockServer::start().await;
    let teregen = MockServer::start().await;
    mount_assigned_request(&api).await;
    mount_document(&teregen, document(Some("PASSED"), None)).await;
    mount_post_request(&api, "56789").await;

    let err = qam::approve(
        &client_for(&api),
        &v2_for(&teregen),
        "http://unused",
        &rrid(),
        USER,
        &[],
        Some(mtui_types::Workflow::Auto),
    )
    .await
    .unwrap_err();

    let msg = err.to_string();
    assert!(
        msg.contains("still owes 7 errors: unanswered /issues/bnc#1276308/reproducer"),
        "{msg}"
    );
    assert!(msg.contains(" and 2 more;"), "{msg}");
    assert_eq!(post_count(&api).await, 0);
    assert_eq!(teregen.received_requests().await.unwrap().len(), 1);
}

/// Warnings never refuse: a document whose only finding is an install row
/// approves with the content check on. Mutation caught: dropping the error
/// filter.
#[tokio::test]
async fn the_content_check_approves_a_document_with_only_warnings() {
    let api = MockServer::start().await;
    let teregen = MockServer::start().await;
    mount_assigned_request(&api).await;
    let mut doc: serde_json::Value =
        serde_json::from_str(&document(Some("PASSED"), Some("ok"))).unwrap();
    let issue = &mut doc["issues"]["bnc#1276308"];
    issue["reproducer"] = false.into();
    issue["status"] = "NOT_REPRODUCIBLE".into();
    issue["comment"] = "checked the changelog".into();
    doc["review"]["source"]["untracked_changes"] = false.into();
    doc["review"]["source"]["comment"] = "diff reviewed".into();
    doc["review"]["build_log"]["test_suite_sufficient"] = false.into();
    doc["review"]["build_log"]["comment"] = "build logs reviewed".into();
    let target = doc["install"]["targets"][0].clone();
    doc["testing"]["install"] = serde_json::json!({
        "verdict": "PASSED",
        "comment": "installed",
        "checks": [{
            "target": {"product": target["product"], "version": target["version"], "arch": target["arch"]},
            "refhost": "h1",
            "verdict": "PASSED",
            "before": target["binaries"],
            "after": target["binaries"],
        }],
    });
    mount_document(&teregen, doc.to_string()).await;
    mount_post_request(&api, "56789").await;

    qam::approve(
        &client_for(&api),
        &v2_for(&teregen),
        "http://unused",
        &rrid(),
        USER,
        &[],
        Some(mtui_types::Workflow::Auto),
    )
    .await
    .unwrap();
    assert_eq!(post_count(&api).await, 1);
}

async fn reject_with(api: &MockServer, teregen: &MockServer) -> Result<(), ObsError> {
    qam::reject(
        &client_for(api),
        &v2_for(teregen),
        "http://unused",
        &rrid(),
        USER,
        &[],
        "not_fixed",
        "some message",
    )
    .await
    .map(|_| ())
}

// --------------------------------------------------------------------------- //
// approve                                                                      //
// --------------------------------------------------------------------------- //
#[tokio::test]
async fn approve_user_path_prefixed() {
    let api = MockServer::start().await;
    let teregen = MockServer::start().await;
    mount_assigned_request(&api).await;
    mount_document(&teregen, document(Some("PASSED"), None)).await;
    mount_post_request(&api, "56789").await;

    approve_with(&api, &teregen).await.unwrap();

    let q = query_of(&api, wiremock::http::Method::POST, "/request/56789").await;
    assert_eq!(query_val(&q, "newstate"), Some("accepted"));
    assert_eq!(query_val(&q, "by_user"), Some(USER));
    let body = last_post_body(&api, "/request/56789").await;
    assert!(body.starts_with("[oscqam] "), "{body}");
    assert!(
        body.contains("https://qam.suse.de/reports/SUSE:Maintenance:1:56789/report"),
        "{body}"
    );
}

#[tokio::test]
async fn approve_pi_comment_keeps_the_legacy_log_url() {
    let api = MockServer::start().await;
    let teregen = MockServer::start().await;
    let reviews = group_review(
        "qam-sle",
        "accepted",
        &[(USER, "2020-01-01T00:00:00", ACCEPT)],
    );
    Mock::given(method("GET"))
        .and(path("/request/70000"))
        .respond_with(ResponseTemplate::new(200).set_body_string(request_xml("review", &reviews)))
        .mount(&api)
        .await;
    mount_post_request(&api, "70000").await;

    qam::approve(
        &client_for(&api),
        &v2_for(&teregen),
        "https://qam.suse.de/reports",
        &pi_rrid(),
        USER,
        &[],
        None,
    )
    .await
    .unwrap();

    let body = last_post_body(&api, "/request/70000").await;
    assert!(
        body.contains("https://qam.suse.de/reports/SUSE:PI:1.1:70000/log"),
        "{body}"
    );
    assert!(teregen.received_requests().await.unwrap().is_empty());
}

/// The verdict is read fresh from the server on every call: one unconditional
/// document GET, never a conditional one against a cached copy.
#[tokio::test]
async fn approve_fetches_the_document_fresh_and_only_the_document() {
    let api = MockServer::start().await;
    let teregen = MockServer::start().await;
    mount_assigned_request(&api).await;
    mount_document(&teregen, document(Some("PASSED"), None)).await;
    mount_post_request(&api, "56789").await;

    approve_with(&api, &teregen).await.unwrap();

    let calls = teregen.received_requests().await.unwrap();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0].url.path(), DOCUMENT_PATH);
    assert!(calls[0].headers.get("if-none-match").is_none());
}

/// A reviewer assigned after a prior tester approved must be able to approve:
/// the group review's "reopened" is their assignment record.
#[tokio::test]
async fn approve_reassigned_reviewer_after_prior_approval() {
    let api = MockServer::start().await;
    let teregen = MockServer::start().await;
    mount_get_request(
        &api,
        request_xml("review", &reassigned_reviews("prior-tester")),
    )
    .await;
    mount_document(&teregen, document(Some("PASSED"), None)).await;
    mount_post_request(&api, "56789").await;

    approve_with(&api, &teregen).await.unwrap();

    let q = query_of(&api, wiremock::http::Method::POST, "/request/56789").await;
    assert_eq!(query_val(&q, "cmd"), Some("changereviewstate"));
    assert_eq!(query_val(&q, "newstate"), Some("accepted"));
    assert_eq!(query_val(&q, "by_user"), Some(USER));
}

#[tokio::test]
async fn approve_group_refused() {
    let api = MockServer::start().await;
    let teregen = MockServer::start().await;
    let err = qam::approve(
        &client_for(&api),
        &v2_for(&teregen),
        "http://unused",
        &rrid(),
        USER,
        &["qam-sle".to_owned()],
        None,
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("group approval is not supported"),
        "{err}"
    );
}

#[tokio::test]
async fn approve_refused_when_not_assigned() {
    let api = MockServer::start().await;
    let teregen = MockServer::start().await;
    mount_get_request(&api, request_xml("review", "")).await;
    let err = approve_with(&api, &teregen).await.unwrap_err();
    assert!(err.to_string().contains("not assigned"), "{err}");
}

#[tokio::test]
async fn approve_refused_unless_the_verdict_is_passed() {
    for (verdict, label) in [(None, "null"), (Some("FAILED"), "FAILED")] {
        let api = MockServer::start().await;
        let teregen = MockServer::start().await;
        mount_assigned_request(&api).await;
        mount_document(&teregen, document(verdict, None)).await;
        mount_post_request(&api, "56789").await;

        let err = approve_with(&api, &teregen).await.unwrap_err();

        let msg = err.to_string();
        assert!(
            msg.contains(&format!("has verdict {label}, not PASSED")),
            "{msg}"
        );
        assert!(msg.contains("`commit`"), "names the next step: {msg}");
        assert_eq!(post_count(&api).await, 0, "{label}: nothing is posted");
    }
}

/// The verdict is the typed enum, not text: a qualified value is not `PASSED`
/// (the server schema would refuse it too), and nothing is posted.
#[tokio::test]
async fn approve_refused_when_the_verdict_is_not_a_known_value() {
    let api = MockServer::start().await;
    let teregen = MockServer::start().await;
    mount_assigned_request(&api).await;
    mount_document(&teregen, document(Some("PASSED with notes"), None)).await;
    mount_post_request(&api, "56789").await;

    let err = approve_with(&api, &teregen).await.unwrap_err();

    assert!(err.to_string().contains("refusing to approve"), "{err}");
    assert_eq!(post_count(&api).await, 0);
}

/// Every way the document cannot be read refuses, names the cause, and posts
/// nothing.
#[tokio::test]
async fn approve_refused_when_the_document_cannot_be_read() {
    for (status, cause) in [
        (404, "run `regenerate`"),
        (409, "stale"),
        (503, "generating"),
        (500, "500"),
    ] {
        let api = MockServer::start().await;
        let teregen = MockServer::start().await;
        mount_assigned_request(&api).await;
        mount_document_status(&teregen, status).await;
        mount_post_request(&api, "56789").await;

        let err = approve_with(&api, &teregen).await.unwrap_err();

        let msg = err.to_string();
        assert!(
            msg.contains("cannot read the report document") && msg.contains(cause),
            "{status}: {msg}"
        );
        assert_eq!(post_count(&api).await, 0, "{status}: nothing is posted");
    }
}

#[tokio::test]
async fn approve_refused_when_the_document_host_is_unreachable() {
    let api = MockServer::start().await;
    mount_assigned_request(&api).await;
    mount_post_request(&api, "56789").await;
    let v2 = TeregenV2::with_client(
        HttpClient::new(VerifyPolicy::Default(true)).unwrap(),
        "http://127.0.0.1:1",
    );

    let err = qam::approve(
        &client_for(&api),
        &v2,
        "http://unused",
        &rrid(),
        USER,
        &[],
        None,
    )
    .await
    .unwrap_err();

    assert!(
        err.to_string().contains("cannot read the report document"),
        "{err}"
    );
    assert_eq!(post_count(&api).await, 0);
}

/// PI carries no maintenance document gate: approve proceeds without a
/// single call to the report host.
#[tokio::test]
async fn approve_skips_the_document_for_pi() {
    let target = pi_rrid();
    let api = MockServer::start().await;
    let teregen = MockServer::start().await;
    let reviews = group_review(
        "qam-sle",
        "accepted",
        &[(USER, "2020-01-01T00:00:00", ACCEPT)],
    );
    Mock::given(method("GET"))
        .and(path("/request/70000"))
        .respond_with(ResponseTemplate::new(200).set_body_string(request_xml("review", &reviews)))
        .mount(&api)
        .await;
    mount_post_request(&api, "70000").await;

    qam::approve(
        &client_for(&api),
        &v2_for(&teregen),
        "http://unused",
        &target,
        USER,
        &[],
        None,
    )
    .await
    .unwrap();

    assert!(
        teregen.received_requests().await.unwrap().is_empty(),
        "{target}: the report host must not be contacted"
    );
    assert_eq!(post_count(&api).await, 1, "{target}");
}

// --------------------------------------------------------------------------- //
// reject                                                                       //
// --------------------------------------------------------------------------- //
#[tokio::test]
async fn reject_writes_reason_and_declines() {
    let api = MockServer::start().await;
    let teregen = MockServer::start().await;
    mount_get_request(&api, request_xml("review", "")).await;
    mount_document(&teregen, document(Some("FAILED"), Some("broken"))).await;
    let attr_path = "/source/SUSE:Maintenance:1/_attribute/MAINT:RejectReason";
    Mock::given(method("GET"))
        .and(path(attr_path))
        .respond_with(ResponseTemplate::new(200).set_body_string("<attributes/>"))
        .mount(&api)
        .await;
    Mock::given(method("POST"))
        .and(path(attr_path))
        .respond_with(ResponseTemplate::new(200).set_body_string("<ok/>"))
        .mount(&api)
        .await;
    mount_post_request(&api, "56789").await;

    reject_with(&api, &teregen).await.unwrap();

    let attr_body = last_post_body(&api, attr_path).await;
    assert!(attr_body.contains("56789:not_fixed"), "{attr_body}");
    let q = query_of(&api, wiremock::http::Method::POST, "/request/56789").await;
    assert_eq!(query_val(&q, "newstate"), Some("declined"));
    let decline_body = last_post_body(&api, "/request/56789").await;
    assert!(decline_body.starts_with("[oscqam] "), "{decline_body}");
    assert!(
        decline_body.contains("http://unused/SUSE:Maintenance:1:56789/report"),
        "{decline_body}"
    );
    // The reviewer's -M message is not part of the decline comment.
    assert!(!decline_body.contains("some message"), "{decline_body}");
}

#[tokio::test]
async fn reject_appends_to_existing_reject_reason() {
    let api = MockServer::start().await;
    let teregen = MockServer::start().await;
    mount_get_request(&api, request_xml("review", "")).await;
    mount_document(&teregen, document(Some("FAILED"), Some("broken"))).await;
    let attr_path = "/source/SUSE:Maintenance:1/_attribute/MAINT:RejectReason";
    Mock::given(method("GET"))
        .and(path(attr_path))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "<attributes><attribute name=\"RejectReason\" namespace=\"MAINT\">\
             <value>100:regression</value></attribute></attributes>",
        ))
        .mount(&api)
        .await;
    Mock::given(method("POST"))
        .and(path(attr_path))
        .respond_with(ResponseTemplate::new(200).set_body_string("<ok/>"))
        .mount(&api)
        .await;
    mount_post_request(&api, "56789").await;

    reject_with(&api, &teregen).await.unwrap();

    let posted = last_post_body(&api, attr_path).await;
    assert!(posted.contains("100:regression"), "{posted}"); // pre-existing preserved
    assert!(posted.contains("56789:not_fixed"), "{posted}"); // new appended
}

#[tokio::test]
async fn reject_refused_unless_the_verdict_is_failed() {
    for (verdict, label) in [(None, "null"), (Some("PASSED"), "PASSED")] {
        let api = MockServer::start().await;
        let teregen = MockServer::start().await;
        mount_get_request(&api, request_xml("review", "")).await;
        mount_document(&teregen, document(verdict, Some("a comment"))).await;
        mount_post_request(&api, "56789").await;

        let err = reject_with(&api, &teregen).await.unwrap_err();

        let msg = err.to_string();
        assert!(
            msg.contains(&format!("has verdict {label}, not FAILED")),
            "{msg}"
        );
        assert!(msg.contains("`commit`"), "names the next step: {msg}");
        assert_eq!(post_count(&api).await, 0, "{label}: nothing is posted");
    }
}

/// A `FAILED` verdict needs a reason a reader can act on: a missing, empty or
/// whitespace-only `comment` refuses before any attribute or decline POST.
#[tokio::test]
async fn reject_refused_without_comment() {
    for comment in [None, Some(""), Some("  \n")] {
        let api = MockServer::start().await;
        let teregen = MockServer::start().await;
        mount_get_request(&api, request_xml("review", "")).await;
        mount_document(&teregen, document(Some("FAILED"), comment)).await;
        mount_post_request(&api, "56789").await;

        let err = reject_with(&api, &teregen).await.unwrap_err();

        let msg = err.to_string();
        assert!(msg.contains("no comment"), "{comment:?}: {msg}");
        assert!(
            msg.contains("`commit`"),
            "{comment:?}: names the next step: {msg}"
        );
        assert_eq!(post_count(&api).await, 0, "{comment:?}: nothing is posted");
    }
}

#[tokio::test]
async fn reject_refused_when_the_document_cannot_be_read() {
    let api = MockServer::start().await;
    let teregen = MockServer::start().await;
    mount_get_request(&api, request_xml("review", "")).await;
    mount_document_status(&teregen, 409).await;
    mount_post_request(&api, "56789").await;

    let err = reject_with(&api, &teregen).await.unwrap_err();

    let msg = err.to_string();
    assert!(
        msg.contains("cannot read the report document") && msg.contains("stale"),
        "{msg}"
    );
    assert_eq!(post_count(&api).await, 0);
}

/// TeReGen's own words reach the refusal as one printable line: an OSC 52
/// clipboard write, a newline that would forge a line and a tab are gone, and
/// the words themselves stay.
#[tokio::test]
async fn a_hostile_document_error_reaches_the_refusal_as_one_clean_line() {
    let hostile = "bad id\u{1b}]52;c;aGk=\u{7}\nforged: line\twith tab";
    for decision in ["approve", "reject"] {
        let api = MockServer::start().await;
        let teregen = MockServer::start().await;
        mount_assigned_request(&api).await;
        Mock::given(method("GET"))
            .and(path(DOCUMENT_PATH))
            .respond_with(
                ResponseTemplate::new(400).set_body_json(serde_json::json!({ "error": hostile })),
            )
            .mount(&teregen)
            .await;
        mount_post_request(&api, "56789").await;

        let err = match decision {
            "approve" => approve_with(&api, &teregen).await,
            _ => reject_with(&api, &teregen).await,
        }
        .unwrap_err();

        let msg = err.to_string();
        assert!(
            msg.contains("the server rejects this id: bad id forged: line with tab"),
            "{decision}: {msg:?}"
        );
        assert!(
            !msg.contains(['\u{1b}', '\u{7}', '\n', '\t']),
            "{decision}: {msg:?}"
        );
        assert_eq!(post_count(&api).await, 0, "{decision}");
    }
}

/// Cleaning the cause drops only what a terminal would act on: the longest
/// clean detail TeReGen's cap lets through (2048 bytes) arrives whole.
#[tokio::test]
async fn a_long_clean_document_error_reaches_the_refusal_whole() {
    let detail = format!("bad id {}", "x".repeat(2041));
    assert_eq!(detail.len(), 2048, "premise: the detail cap");
    let api = MockServer::start().await;
    let teregen = MockServer::start().await;
    mount_assigned_request(&api).await;
    Mock::given(method("GET"))
        .and(path(DOCUMENT_PATH))
        .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
            "error": detail
        })))
        .mount(&teregen)
        .await;
    mount_post_request(&api, "56789").await;

    let msg = approve_with(&api, &teregen).await.unwrap_err().to_string();

    assert!(
        msg.contains(&format!(
            "(the server rejects this id: {detail}); refusing to approve"
        )),
        "{msg}"
    );
    assert_eq!(post_count(&api).await, 0);
}

/// A document that fails to parse is not under TeReGen's detail cap: serde
/// repeats the bad value, so the refusal bounds the cause itself.
#[tokio::test]
async fn an_unparsable_document_error_is_bounded_in_the_refusal() {
    let api = MockServer::start().await;
    let teregen = MockServer::start().await;
    mount_assigned_request(&api).await;
    mount_document(&teregen, document(Some(&"y".repeat(20_000)), None)).await;
    mount_post_request(&api, "56789").await;

    let msg = approve_with(&api, &teregen).await.unwrap_err().to_string();

    assert!(msg.contains("the document failed to parse"), "{msg}");
    assert!(msg.ends_with("…[truncated]); refusing to approve"), "{msg}");
    assert!(msg.chars().count() < 5_000, "{}", msg.chars().count());
    assert_eq!(post_count(&api).await, 0);
}

#[tokio::test]
async fn reject_pi_skips_attribute_and_document() {
    let api = MockServer::start().await;
    let teregen = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/request/70000"))
        .respond_with(ResponseTemplate::new(200).set_body_string(request_xml("review", "")))
        .mount(&api)
        .await;
    mount_post_request(&api, "70000").await;

    qam::reject(
        &client_for(&api),
        &v2_for(&teregen),
        "http://unused",
        &pi_rrid(),
        USER,
        &[],
        "not_fixed",
        "",
    )
    .await
    .unwrap();

    // Only request GET + decline POST; no document, no attribute calls.
    assert_eq!(api.received_requests().await.unwrap().len(), 2);
    assert!(teregen.received_requests().await.unwrap().is_empty());
    let body = last_post_body(&api, "/request/70000").await;
    assert!(
        body.contains("http://unused/SUSE:PI:1.1:70000/log"),
        "{body}"
    );
}

#[tokio::test]
async fn reject_ignores_group() {
    // With -g given on a PI request, reject still proceeds by_user (2 calls).
    let api = MockServer::start().await;
    let teregen = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/request/70000"))
        .respond_with(ResponseTemplate::new(200).set_body_string(request_xml("review", "")))
        .mount(&api)
        .await;
    mount_post_request(&api, "70000").await;

    qam::reject(
        &client_for(&api),
        &v2_for(&teregen),
        "http://unused",
        &pi_rrid(),
        USER,
        &["qam-sle".to_owned()],
        "not_fixed",
        "",
    )
    .await
    .unwrap();

    let q = query_of(&api, wiremock::http::Method::POST, "/request/70000").await;
    assert_eq!(query_val(&q, "newstate"), Some("declined"));
    assert_eq!(query_val(&q, "by_user"), Some(USER));
}

// --------------------------------------------------------------------------- //
// #594: the precondition GET reuses the injected client's pool               //
// --------------------------------------------------------------------------- //

// --------------------------------------------------------------------------- //
// request_extras (the `updates -F` OBS fallback)                             //
// --------------------------------------------------------------------------- //

/// A request document carrying the fallback fields, plus its comments.
fn extras_request_xml() -> String {
    "<request id='56789'>\
     <action type='maintenance_incident'>\
     <source project='SUSE:Maintenance:1' package='glibc'/>\
     <source project='SUSE:Maintenance:1' package='glibc-obsolete'/></action>\
     <action type='maintenance_incident'>\
     <source project='SUSE:Maintenance:1' package='glibc'/></action>\
     <issue tracker='bnc' name='123'/><issue tracker='jsc' name='SLE-1'/>\
     <state name='review'/></request>"
        .to_owned()
}

fn extras_comments_xml() -> String {
    "<comments>\
     <comment who='carol' when='2024-01-01T00:00:00'>looks good</comment>\
     </comments>"
        .to_owned()
}

async fn mount_extras(server: &MockServer) {
    mount_get_request(server, extras_request_xml()).await;
    Mock::given(method("GET"))
        .and(path("/comments/request/56789"))
        .respond_with(ResponseTemplate::new(200).set_body_string(extras_comments_xml()))
        .mount(server)
        .await;
}

#[tokio::test]
async fn request_extras_serves_packages_issues_and_comments() {
    // Kills a fallback that drops any of the three OBS-side fields, or that
    // reads `codestreams`-shaped project ids instead of `src_package` names.
    let server = MockServer::start().await;
    mount_extras(&server).await;

    let extras = qam::request_extras(&client_for(&server), &rrid())
        .await
        .unwrap();
    assert_eq!(extras.src_packages, vec!["glibc", "glibc-obsolete"]);
    assert_eq!(extras.issues, vec!["bnc#123", "jsc#SLE-1"]);
    assert_eq!(extras.comments.len(), 1);
    assert_eq!(extras.comments[0].who, "carol");
    assert_eq!(extras.comments[0].body, "looks good");
    assert!(!extras.comments_unavailable);
}

#[tokio::test]
async fn request_extras_request_failure_is_an_error() {
    // Kills swallowing a missing/unparsable request document into empty
    // extras: without the document there is nothing to serve.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/request/56789"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    let err = qam::request_extras(&client_for(&server), &rrid())
        .await
        .unwrap_err();
    assert!(matches!(err, ObsError::Api { .. }), "{err:?}");
}

#[tokio::test]
async fn request_extras_comments_failure_marks_them_unavailable() {
    // Kills rendering a broken comments document as "no comments": a
    // comments GET that errors still serves the packages and issues from the
    // request document, with the comments flagged unreadable so the caller
    // renders `unavailable` rather than `-`.
    let server = MockServer::start().await;
    mount_get_request(&server, extras_request_xml()).await;
    Mock::given(method("GET"))
        .and(path("/comments/request/56789"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let extras = qam::request_extras(&client_for(&server), &rrid())
        .await
        .unwrap();
    assert_eq!(extras.src_packages, vec!["glibc", "glibc-obsolete"]);
    assert_eq!(extras.issues, vec!["bnc#123", "jsc#SLE-1"]);
    assert!(extras.comments.is_empty());
    assert!(extras.comments_unavailable);
}

#[tokio::test]
async fn request_extras_malformed_comments_mark_them_unavailable() {
    // Kills rendering a malformed comments document as "no comments": an
    // unparseable comments document flags exactly like a failed comments
    // GET, keeping the packages and issues from the successful request
    // document.
    let server = MockServer::start().await;
    mount_get_request(&server, extras_request_xml()).await;
    Mock::given(method("GET"))
        .and(path("/comments/request/56789"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<comments><comment>oops"))
        .mount(&server)
        .await;

    let extras = qam::request_extras(&client_for(&server), &rrid())
        .await
        .unwrap();
    assert_eq!(extras.src_packages, vec!["glibc", "glibc-obsolete"]);
    assert_eq!(extras.issues, vec!["bnc#123", "jsc#SLE-1"]);
    assert!(extras.comments.is_empty());
    assert!(extras.comments_unavailable);
}

#[tokio::test]
async fn requests_extras_batch_preserves_order() {
    // Kills a batch that reorders rows: two ids map back positionally.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/request/56789"))
        .respond_with(ResponseTemplate::new(200).set_body_string(extras_request_xml()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/request/70000"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/comments/request/56789"))
        .respond_with(ResponseTemplate::new(200).set_body_string(extras_comments_xml()))
        .mount(&server)
        .await;

    let ids = vec![rrid(), pi_rrid()];
    let out = qam::requests_extras(&client_for(&server), &ids).await;
    assert_eq!(out.len(), 2);
    assert!(
        out[0]
            .as_ref()
            .is_ok_and(|e| e.src_packages == vec!["glibc", "glibc-obsolete"])
    );
    assert!(out[1].as_ref().is_err());
}

#[tokio::test]
async fn request_extras_fetches_without_full_history() {
    // Extras need no review histories: the request GET omits withfullhistory,
    // sparing the full-history payload on every shown row.
    let server = MockServer::start().await;
    mount_extras(&server).await;

    qam::request_extras(&client_for(&server), &rrid())
        .await
        .unwrap();
    let q = query_of(&server, wiremock::http::Method::GET, "/request/56789").await;
    assert_eq!(query_val(&q, "withfullhistory"), None);
}

#[tokio::test]
async fn precondition_get_rides_the_injected_clients_pooled_connection() {
    use super::keepalive_host::{counting_host, warm_pool};

    let api = MockServer::start().await;
    mount_get_request(&api, request_xml("review", "")).await;
    mount_collection(&api, "<collection/>").await;
    mount_post_request(&api, "56789").await;
    let reports = counting_host("SUMMARY: PASSED\n").await;

    let http = HttpClient::new(VerifyPolicy::Default(true)).unwrap();
    warm_pool(&http, &reports).await;

    let client = ObsClient::with_http(http, &api.uri(), Duration::from_secs(180), Arc::new(NoAuth));
    qam::assign(
        &client,
        &reports.base,
        &rrid(),
        USER,
        &["qam-sle".to_owned()],
        false,
        false,
    )
    .await
    .unwrap();

    assert_eq!(
        reports.accepts(),
        1,
        "the testreport GET opened its own connection instead of reusing the pool"
    );
}

// --------------------------------------------------------------------------- //
// write timeout                                                                //
// --------------------------------------------------------------------------- //

/// Shorter than the shared 30 s read timeout, so only a call riding the write
/// client can time out against [`SLOW_ANSWER`].
const WRITE_TIMEOUT: Duration = Duration::from_millis(300);
const SLOW_ANSWER: Duration = Duration::from_secs(3);

fn write_timeout_client(server: &MockServer) -> ObsClient {
    client_for(server).with_write_timeout(WRITE_TIMEOUT)
}

async fn mount_slow_post(server: &MockServer, url_path: &str) {
    Mock::given(method("POST"))
        .and(path(url_path))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("<ok/>")
                .set_delay(SLOW_ANSWER),
        )
        .mount(server)
        .await;
}

/// The write gave up after [`WRITE_TIMEOUT`]: on the shared client it would
/// have waited out [`SLOW_ANSWER`] and succeeded.
fn assert_write_timed_out<T: std::fmt::Debug>(result: Result<T, ObsError>) {
    let msg = result
        .expect_err("the slow write must time out")
        .to_string();
    assert!(msg.contains("(read timeout)"), "{msg}");
}

#[tokio::test]
async fn comment_reads_with_the_write_timeout() {
    let api = unpooled_server().await;
    mount_slow_post(&api, "/comments/request/56789").await;
    assert_write_timed_out(qam::comment(&write_timeout_client(&api), &rrid(), "hi").await);
}

#[tokio::test]
async fn assign_reads_with_the_write_timeout() {
    let api = unpooled_server().await;
    Mock::given(method("GET"))
        .and(path("/request/70000"))
        .respond_with(ResponseTemplate::new(200).set_body_string(request_xml("review", "")))
        .mount(&api)
        .await;
    mount_slow_post(&api, "/request/70000").await;
    assert_write_timed_out(
        qam::assign(
            &write_timeout_client(&api),
            "http://unused",
            &pi_rrid(),
            USER,
            &["qam-sle".to_owned()],
            false,
            false,
        )
        .await,
    );
}

#[tokio::test]
async fn unassign_reads_with_the_write_timeout() {
    let api = unpooled_server().await;
    mount_assigned_request(&api).await;
    mount_slow_post(&api, "/request/56789").await;
    assert_write_timed_out(qam::unassign(&write_timeout_client(&api), &rrid(), USER, &[]).await);
}

#[tokio::test]
async fn reject_reason_write_reads_with_the_write_timeout() {
    let api = unpooled_server().await;
    let teregen = MockServer::start().await;
    mount_get_request(&api, request_xml("review", "")).await;
    mount_document(&teregen, document(Some("FAILED"), Some("broken"))).await;
    let attr_path = "/source/SUSE:Maintenance:1/_attribute/MAINT:RejectReason";
    Mock::given(method("GET"))
        .and(path(attr_path))
        .respond_with(ResponseTemplate::new(200).set_body_string("<attributes/>"))
        .mount(&api)
        .await;
    mount_slow_post(&api, attr_path).await;
    let result = qam::reject(
        &write_timeout_client(&api),
        &v2_for(&teregen),
        "http://unused",
        &rrid(),
        USER,
        &[],
        "not_fixed",
        "",
    )
    .await;
    // OBS may still append it, so a re-run could add it twice.
    let msg = result.as_ref().map_err(ToString::to_string).unwrap_err();
    assert!(
        msg.ends_with(
            "; the reject reason 56789:not_fixed may already be in SUSE:Maintenance:1's \
             MAINT:RejectReason: check it before running reject again"
        ),
        "{msg}"
    );
    assert_write_timed_out(result);
    assert_eq!(posts_to(&api, "/request/56789").await, 0);
}

/// An error status on the reason write is OBS's answer: it was not added.
/// Mutation caught: calling every reason-write failure ambiguous.
#[tokio::test]
async fn a_refused_reject_reason_is_not_called_ambiguous() {
    let api = MockServer::start().await;
    let teregen = MockServer::start().await;
    mount_get_request(&api, request_xml("review", "")).await;
    mount_document(&teregen, document(Some("FAILED"), Some("broken"))).await;
    let attr_path = "/source/SUSE:Maintenance:1/_attribute/MAINT:RejectReason";
    Mock::given(method("GET"))
        .and(path(attr_path))
        .respond_with(ResponseTemplate::new(200).set_body_string("<attributes/>"))
        .mount(&api)
        .await;
    Mock::given(method("POST"))
        .and(path(attr_path))
        .respond_with(ResponseTemplate::new(403))
        .mount(&api)
        .await;

    let err = qam::reject(
        &write_timeout_client(&api),
        &v2_for(&teregen),
        "http://unused",
        &rrid(),
        USER,
        &[],
        "not_fixed",
        "",
    )
    .await
    .unwrap_err();

    assert!(matches!(err, ObsError::Api { status: 403, .. }), "{err:?}");
}

/// Reads keep the shared timeout: a GET slower than the write timeout still
/// answers. Mutation caught: routing reads through the write client.
#[tokio::test]
async fn reads_do_not_ride_the_write_timeout() {
    let api = unpooled_server().await;
    Mock::given(method("GET"))
        .and(path("/request/56789"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("<request/>")
                .set_delay(WRITE_TIMEOUT * 3),
        )
        .mount(&api)
        .await;
    let body = write_timeout_client(&api)
        .get("request/56789", &[])
        .await
        .expect("a read is not cut by the write timeout");
    assert_eq!(body, "<request/>");
}

#[tokio::test]
async fn decline_reads_with_the_write_timeout() {
    let api = unpooled_server().await;
    let teregen = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/request/70000"))
        .respond_with(ResponseTemplate::new(200).set_body_string(request_xml("review", "")))
        .mount(&api)
        .await;
    mount_slow_post(&api, "/request/70000").await;
    // The write timed out, and the request shows no review by the user to
    // read back.
    let err = qam::reject(
        &write_timeout_client(&api),
        &v2_for(&teregen),
        "http://unused",
        &pi_rrid(),
        USER,
        &[],
        "not_fixed",
        "",
    )
    .await
    .unwrap_err();
    assert!(matches!(err, ObsError::WriteUnknown { .. }), "{err:?}");
}

#[tokio::test]
async fn accept_reads_with_the_write_timeout() {
    let api = unpooled_server().await;
    let teregen = MockServer::start().await;
    mount_assigned_request(&api).await;
    mount_document(&teregen, document(Some("PASSED"), None)).await;
    mount_slow_post(&api, "/request/56789").await;
    // The write timed out, and the request shows no review by the user to
    // read back.
    let err = qam::approve(
        &write_timeout_client(&api),
        &v2_for(&teregen),
        "http://unused",
        &rrid(),
        USER,
        &[],
        None,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, ObsError::WriteUnknown { .. }), "{err:?}");
}

// --------------------------------------------------------------------------- //
// read-back before retry                                                       //
// --------------------------------------------------------------------------- //

type Waits = Arc<std::sync::Mutex<Vec<Duration>>>;

/// A wait that records each backoff and returns at once, so no test sleeps.
fn recording_wait() -> (Wait, Waits) {
    let waits: Waits = Arc::default();
    let seen = Arc::clone(&waits);
    let wait: Wait = Arc::new(move |d| {
        seen.lock().unwrap().push(d);
        Box::pin(async {})
    });
    (wait, waits)
}

fn retry_client(api: &MockServer, budget: Duration, wait: Wait) -> ObsClient {
    ObsClient::with_http(
        HttpClient::new(VerifyPolicy::Default(true)).unwrap(),
        &api.uri(),
        budget,
        Arc::new(NoAuth),
    )
    .with_write_timeout(WRITE_TIMEOUT)
    .with_wait(wait)
}

const RETRY_BUDGET: Duration = Duration::from_secs(600);
const PI_REQUEST: &str = "/request/70000";

/// The PI request as each GET in turn sees it: `reject`'s own read, then the
/// read-backs. The last state answers every later GET.
async fn mount_review_states(api: &MockServer, states: &[&str]) {
    for (i, state) in states.iter().enumerate() {
        let body = request_xml("review", &user_review(USER, state, &[]));
        let mock = Mock::given(method("GET"))
            .and(path(PI_REQUEST))
            .respond_with(ResponseTemplate::new(200).set_body_string(body));
        let mock = if i + 1 < states.len() {
            mock.up_to_n_times(1)
        } else {
            mock
        };
        mock.mount(api).await;
    }
}

/// The first `slow` decline POSTs outlast the write timeout; later ones answer.
async fn mount_declines(api: &MockServer, slow: u64) {
    if slow > 0 {
        Mock::given(method("POST"))
            .and(path(PI_REQUEST))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string("<ok/>")
                    .set_delay(SLOW_ANSWER),
            )
            .up_to_n_times(slow)
            .mount(api)
            .await;
    }
    mount_post_request(api, "70000").await;
}

async fn decline(client: &ObsClient) -> Result<qam::ReviewChange, ObsError> {
    let teregen = MockServer::start().await;
    qam::reject(
        client,
        &v2_for(&teregen),
        "http://unused",
        &pi_rrid(),
        USER,
        &[],
        "not_fixed",
        "",
    )
    .await
}

async fn count(api: &MockServer, verb: wiremock::http::Method) -> usize {
    api.received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.method == verb)
        .count()
}

#[tokio::test]
async fn a_read_back_does_not_take_a_lookalikes_declined_review_for_the_callers() {
    let api = unpooled_server().await;
    let reviews = user_review(LOOKALIKE, "declined", &[]);
    Mock::given(method("GET"))
        .and(path(PI_REQUEST))
        .respond_with(ResponseTemplate::new(200).set_body_string(request_xml("review", &reviews)))
        .mount(&api)
        .await;
    mount_declines(&api, u64::MAX).await;
    let (wait, _) = recording_wait();

    assert_eq!(
        decline(&retry_client(&api, RETRY_BUDGET, wait))
            .await
            .map_err(|e| e.to_string()),
        Err(
            "declining qamuser's review on request 70000 timed out and whether OBS applied it is \
             unknown (the request shows no review by qamuser); check the request before retrying"
                .to_owned()
        )
    );
    assert_eq!(count(&api, wiremock::http::Method::POST).await, 1);
}

/// OBS applied the decline after the client gave up: success, never resent.
/// Mutation caught: resending without reading back.
#[tokio::test]
async fn a_timed_out_decline_read_back_as_declined_is_not_resent() {
    let api = unpooled_server().await;
    mount_review_states(&api, &["new", "declined"]).await;
    mount_declines(&api, u64::MAX).await;
    let (wait, waits) = recording_wait();

    let change = decline(&retry_client(&api, RETRY_BUDGET, wait))
        .await
        .unwrap();

    assert_eq!(change, qam::ReviewChange::AppliedAfterSlowAnswer);
    assert_eq!(count(&api, wiremock::http::Method::POST).await, 1);
    assert!(waits.lock().unwrap().is_empty());
}

/// Not applied: wait 30 s, then 60 s, reading back before each resend.
/// Mutations caught: no retry, a fixed backoff, no read-back before resend.
#[tokio::test]
async fn a_timed_out_decline_still_new_is_resent_after_a_growing_backoff() {
    let api = unpooled_server().await;
    mount_review_states(&api, &["new"]).await;
    mount_declines(&api, 2).await;
    let (wait, waits) = recording_wait();

    let change = decline(&retry_client(&api, RETRY_BUDGET, wait))
        .await
        .unwrap();

    assert_eq!(change, qam::ReviewChange::AppliedOnRetry { attempts: 3 });
    assert_eq!(count(&api, wiremock::http::Method::POST).await, 3);
    assert_eq!(
        *waits.lock().unwrap(),
        [Duration::from_secs(30), Duration::from_secs(60)]
    );
    // reject's own read, then a read-back after each timeout and before each resend.
    assert_eq!(count(&api, wiremock::http::Method::GET).await, 1 + 2 * 2);
}

/// The read-back after the backoff finds it applied: no resend.
#[tokio::test]
async fn a_decline_applied_during_the_backoff_is_not_resent() {
    let api = unpooled_server().await;
    mount_review_states(&api, &["new", "new", "declined"]).await;
    mount_declines(&api, u64::MAX).await;
    let (wait, waits) = recording_wait();

    let change = decline(&retry_client(&api, RETRY_BUDGET, wait))
        .await
        .unwrap();

    assert_eq!(change, qam::ReviewChange::AppliedAfterSlowAnswer);
    assert_eq!(count(&api, wiremock::http::Method::POST).await, 1);
    assert_eq!(waits.lock().unwrap().len(), 1);
}

/// The budget's clock: real time plus a skew a test moves forward.
fn skewed_clock() -> (Clock, Arc<AtomicU64>) {
    let skew = Arc::new(AtomicU64::new(0));
    let read = Arc::clone(&skew);
    let clock: Clock =
        Arc::new(move || Instant::now() + Duration::from_secs(read.load(Ordering::SeqCst)));
    (clock, skew)
}

/// Far past any budget a test gives.
const SPEND_BUDGET: u64 = 24 * 3600;

/// A slow decline that spends the budget as it arrives.
struct SpendBudgetOnArrival(Arc<AtomicU64>);

impl wiremock::Respond for SpendBudgetOnArrival {
    fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
        self.0.store(SPEND_BUDGET, Ordering::SeqCst);
        ResponseTemplate::new(200)
            .set_body_string("<ok/>")
            .set_delay(SLOW_ANSWER)
    }
}

/// The budget ran out during the write: the read-back still runs, and the
/// failure says the change was not applied. Mutation caught: a budget check
/// on the read-back.
#[tokio::test]
async fn a_spent_budget_fails_as_not_applied_and_safe_to_retry() {
    let api = unpooled_server().await;
    mount_review_states(&api, &["new"]).await;
    let (clock, skew) = skewed_clock();
    Mock::given(method("POST"))
        .and(path(PI_REQUEST))
        .respond_with(SpendBudgetOnArrival(skew))
        .mount(&api)
        .await;
    let (wait, waits) = recording_wait();

    let err = decline(&retry_client(&api, RETRY_BUDGET, wait).with_clock(clock))
        .await
        .unwrap_err();

    match &err {
        ObsError::WriteNotApplied {
            attempts, state, ..
        } => {
            assert_eq!(*attempts, 1);
            assert_eq!(state, "new");
        }
        other => panic!("expected WriteNotApplied, got {other:?}"),
    }
    assert!(err.to_string().ends_with("it is safe to retry"), "{err}");
    assert_eq!(count(&api, wiremock::http::Method::POST).await, 1);
    assert!(waits.lock().unwrap().is_empty());
}

/// The budget ran out during the backoff: the resend is refused before it is
/// sent, so the failure still says not applied and safe to retry.
/// Mutations caught: the bare budget error at the resend; counting the
/// refused resend as an attempt.
#[tokio::test]
async fn a_budget_spent_during_the_backoff_fails_as_not_applied() {
    let api = unpooled_server().await;
    mount_review_states(&api, &["new"]).await;
    mount_declines(&api, u64::MAX).await;
    let (clock, skew) = skewed_clock();
    let wait: Wait = Arc::new(move |_| {
        skew.store(SPEND_BUDGET, Ordering::SeqCst);
        Box::pin(async {})
    });

    let err = decline(&retry_client(&api, RETRY_BUDGET, wait).with_clock(clock))
        .await
        .unwrap_err();

    match &err {
        ObsError::WriteNotApplied {
            attempts, state, ..
        } => {
            assert_eq!(*attempts, 1);
            assert_eq!(state, "new");
        }
        other => panic!("expected WriteNotApplied, got {other:?}"),
    }
    assert!(err.to_string().ends_with("it is safe to retry"), "{err}");
    assert_eq!(count(&api, wiremock::http::Method::POST).await, 1);
    // reject's own read, the read-back after the timeout and after the backoff.
    assert_eq!(count(&api, wiremock::http::Method::GET).await, 3);
}

/// A failed read-back leaves the state unknown: fail, and never resend.
#[tokio::test]
async fn a_failed_read_back_fails_as_unknown_without_resending() {
    let api = unpooled_server().await;
    Mock::given(method("GET"))
        .and(path(PI_REQUEST))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(request_xml("review", &user_review(USER, "new", &[]))),
        )
        .up_to_n_times(1)
        .mount(&api)
        .await;
    Mock::given(method("GET"))
        .and(path(PI_REQUEST))
        .respond_with(ResponseTemplate::new(500))
        .mount(&api)
        .await;
    mount_declines(&api, u64::MAX).await;
    let (wait, waits) = recording_wait();

    let err = decline(&retry_client(&api, RETRY_BUDGET, wait))
        .await
        .unwrap_err();

    assert!(matches!(err, ObsError::WriteUnknown { .. }), "{err:?}");
    assert_eq!(count(&api, wiremock::http::Method::POST).await, 1);
    assert!(waits.lock().unwrap().is_empty());
}

/// A cancel during the backoff stops the retry: nothing is resent.
#[tokio::test]
async fn a_cancel_during_the_backoff_sends_nothing_more() {
    let api = unpooled_server().await;
    mount_review_states(&api, &["new"]).await;
    mount_declines(&api, 1).await;
    let cancel = tokio_util::sync::CancellationToken::new();
    let trip = cancel.clone();
    // The wait never ends on its own: only the cancel can stop it.
    let wait: Wait = Arc::new(move |_| {
        trip.cancel();
        Box::pin(std::future::pending())
    });

    let err = tokio::time::timeout(
        Duration::from_secs(10),
        decline(&retry_client(&api, RETRY_BUDGET, wait).with_cancel(cancel)),
    )
    .await
    .expect("the cancel ends the wait")
    .unwrap_err();

    assert!(matches!(err, ObsError::Cancelled(_)), "{err:?}");
    assert_eq!(count(&api, wiremock::http::Method::POST).await, 1);
}

/// An already cancelled session sends no decline at all.
#[tokio::test]
async fn a_cancelled_session_sends_no_decline() {
    let api = MockServer::start().await;
    mount_review_states(&api, &["new"]).await;
    mount_declines(&api, 0).await;
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    let (wait, _) = recording_wait();

    let err = decline(&retry_client(&api, RETRY_BUDGET, wait).with_cancel(cancel))
        .await
        .unwrap_err();

    assert!(matches!(err, ObsError::Cancelled(_)), "{err:?}");
    assert_eq!(count(&api, wiremock::http::Method::POST).await, 0);
}

/// An error status is OBS's answer, not a lost one: no read-back, no resend.
#[tokio::test]
async fn an_error_status_is_neither_read_back_nor_resent() {
    let api = MockServer::start().await;
    mount_review_states(&api, &["new"]).await;
    Mock::given(method("POST"))
        .and(path(PI_REQUEST))
        .respond_with(ResponseTemplate::new(500))
        .mount(&api)
        .await;
    let (wait, waits) = recording_wait();

    let err = decline(&retry_client(&api, RETRY_BUDGET, wait))
        .await
        .unwrap_err();

    assert!(matches!(err, ObsError::Api { status: 500, .. }), "{err:?}");
    assert_eq!(count(&api, wiremock::http::Method::POST).await, 1);
    assert_eq!(count(&api, wiremock::http::Method::GET).await, 1);
    assert!(waits.lock().unwrap().is_empty());
}

// --------------------------------------------------------------------------- //
// cancel around the reject reason                                              //
// --------------------------------------------------------------------------- //

const ATTR_PATH: &str = "/source/SUSE:Maintenance:1/_attribute/MAINT:RejectReason";

/// Answers the reject-reason POST, cancelling the session as it does.
struct CancelOnAnswer(tokio_util::sync::CancellationToken);

impl wiremock::Respond for CancelOnAnswer {
    fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
        self.0.cancel();
        ResponseTemplate::new(200).set_body_string("<ok/>")
    }
}

/// A maintenance reject up to the decline: the request, a `FAILED` document,
/// an empty `MAINT:RejectReason` and a decline that would answer.
async fn mount_maintenance_reject(api: &MockServer, teregen: &MockServer) {
    mount_reason_write(api, teregen).await;
    mount_post_request(api, "56789").await;
}

/// [`mount_maintenance_reject`] up to the decline: the request reads as
/// still `new` (mounted last, so a test's earlier GET mocks win).
async fn mount_reason_write(api: &MockServer, teregen: &MockServer) {
    mount_document(teregen, document(Some("FAILED"), Some("broken"))).await;
    Mock::given(method("GET"))
        .and(path(ATTR_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_string("<attributes/>"))
        .mount(api)
        .await;
    Mock::given(method("POST"))
        .and(path(ATTR_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_string("<ok/>"))
        .mount(api)
        .await;
    mount_get_request(api, request_xml("review", &user_review(USER, "new", &[]))).await;
}

async fn posts_to(api: &MockServer, url_path: &str) -> usize {
    api.received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.method == wiremock::http::Method::POST && r.url.path() == url_path)
        .count()
}

async fn cancellable_reject(
    client: ObsClient,
    teregen: &MockServer,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<qam::ReviewChange, ObsError> {
    qam::reject(
        &client.with_cancel(cancel),
        &v2_for(teregen),
        "http://unused",
        &rrid(),
        USER,
        &[],
        "not_fixed",
        "",
    )
    .await
}

/// The written reason is the point of no return: a cancel arriving while it
/// is written still sends the decline, so the reason never stands alone.
/// Mutation caught: the first-attempt cancel check after the reason.
#[tokio::test]
async fn a_cancel_during_the_reject_reason_still_sends_the_decline() {
    let (api, teregen) = (MockServer::start().await, MockServer::start().await);
    let cancel = tokio_util::sync::CancellationToken::new();
    Mock::given(method("POST"))
        .and(path(ATTR_PATH))
        .respond_with(CancelOnAnswer(cancel.clone()))
        .mount(&api)
        .await;
    mount_maintenance_reject(&api, &teregen).await;

    let change = cancellable_reject(client_for(&api), &teregen, cancel)
        .await
        .unwrap();

    assert_eq!(change, qam::ReviewChange::Applied);
    assert_eq!(posts_to(&api, ATTR_PATH).await, 1);
    assert_eq!(posts_to(&api, "/request/56789").await, 1);
}

/// A cancel during a retry after the reason was written stops the retry and
/// names the reason: a re-run would add it again. Mutation caught: the plain
/// cancel message.
#[tokio::test]
async fn a_cancel_while_retrying_after_the_reject_reason_names_it() {
    let (api, teregen) = (unpooled_server().await, MockServer::start().await);
    mount_reason_write(&api, &teregen).await;
    mount_slow_post(&api, "/request/56789").await;
    let cancel = tokio_util::sync::CancellationToken::new();
    let trip = cancel.clone();
    let wait: Wait = Arc::new(move |_| {
        trip.cancel();
        Box::pin(std::future::pending())
    });

    let err = cancellable_reject(retry_client(&api, RETRY_BUDGET, wait), &teregen, cancel)
        .await
        .unwrap_err();

    assert!(err.is_cancelled(), "{err:?}");
    let msg = err.to_string();
    assert!(
        msg.ends_with(
            "the reject reason 56789:not_fixed was already added to SUSE:Maintenance:1's \
             MAINT:RejectReason, so running reject again would add it a second time"
        ),
        "{msg}"
    );
    assert_eq!(posts_to(&api, ATTR_PATH).await, 1);
    assert_eq!(posts_to(&api, "/request/56789").await, 1);
}

/// Answers the read-back after the backoff with the review still `new`,
/// cancelling the session as it does.
struct CancelOnReadBack(tokio_util::sync::CancellationToken);

impl wiremock::Respond for CancelOnReadBack {
    fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
        self.0.cancel();
        ResponseTemplate::new(200)
            .set_body_string(request_xml("review", &user_review(USER, "new", &[])))
    }
}

/// After the reason, only the first decline ignores a cancel: one landing
/// before a resend stops it. Mutation caught: skipping the cancel check on
/// every attempt once the reason is written.
#[tokio::test]
async fn a_cancel_before_a_resend_after_the_reject_reason_stops_it() {
    let (api, teregen) = (unpooled_server().await, MockServer::start().await);
    let cancel = tokio_util::sync::CancellationToken::new();
    // reject's own read and the first read-back, then the one after the backoff.
    Mock::given(method("GET"))
        .and(path("/request/56789"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(request_xml("review", &user_review(USER, "new", &[]))),
        )
        .up_to_n_times(2)
        .mount(&api)
        .await;
    Mock::given(method("GET"))
        .and(path("/request/56789"))
        .respond_with(CancelOnReadBack(cancel.clone()))
        .mount(&api)
        .await;
    mount_reason_write(&api, &teregen).await;
    mount_slow_post(&api, "/request/56789").await;
    let (wait, _) = recording_wait();

    let err = cancellable_reject(retry_client(&api, RETRY_BUDGET, wait), &teregen, cancel)
        .await
        .unwrap_err();

    assert!(err.is_cancelled(), "{err:?}");
    assert!(err.to_string().ends_with(REASON_NOTE), "{err}");
    assert_eq!(posts_to(&api, "/request/56789").await, 1);
}

/// A cancel before the reject reason writes nothing at all.
/// Mutation caught: dropping the cancel check before the reason write.
#[tokio::test]
async fn a_cancel_before_the_reject_reason_changes_nothing() {
    let (api, teregen) = (MockServer::start().await, MockServer::start().await);
    mount_maintenance_reject(&api, &teregen).await;
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();

    let err = cancellable_reject(client_for(&api), &teregen, cancel)
        .await
        .unwrap_err();

    let ObsError::Cancelled(msg) = &err else {
        panic!("expected Cancelled, got {err:?}");
    };
    assert!(msg.ends_with("nothing was changed"), "{msg}");
    assert_eq!(posts_to(&api, ATTR_PATH).await, 0);
    assert_eq!(posts_to(&api, "/request/56789").await, 0);
}

// --------------------------------------------------------------------------- //
// a failed decline after the reject reason                                     //
// --------------------------------------------------------------------------- //

const REASON_NOTE: &str = "the reject reason 56789:not_fixed was already added to \
     SUSE:Maintenance:1's MAINT:RejectReason, so running reject again would add it a second time";

async fn maintenance_reject(api: &MockServer, teregen: &MockServer, budget: Duration) -> ObsError {
    let (wait, _) = recording_wait();
    qam::reject(
        &retry_client(api, budget, wait),
        &v2_for(teregen),
        "http://unused",
        &rrid(),
        USER,
        &[],
        "not_fixed",
        "",
    )
    .await
    .unwrap_err()
}

/// The written reason travels with the decline's own error.
fn assert_after_reason(err: &ObsError) -> &ObsError {
    let ObsError::AfterRejectReason {
        source,
        project,
        value,
    } = err
    else {
        panic!("expected AfterRejectReason, got {err:?}");
    };
    assert_eq!(project, "SUSE:Maintenance:1");
    assert_eq!(value, "56789:not_fixed");
    assert!(err.to_string().ends_with(REASON_NOTE), "{err}");
    source
}

/// Not applied after the reason was written: the review change is safe to
/// retry, `reject` is not. Mutation caught: the unqualified "safe to retry".
#[tokio::test]
async fn a_not_applied_decline_after_the_reason_qualifies_safe_to_retry() {
    let (api, teregen) = (unpooled_server().await, MockServer::start().await);
    mount_reason_write(&api, &teregen).await;
    mount_slow_post(&api, "/request/56789").await;

    let err = maintenance_reject(&api, &teregen, Duration::from_secs(5)).await;

    let source = assert_after_reason(&err);
    assert!(
        matches!(source, ObsError::WriteNotApplied { .. }),
        "{source:?}"
    );
    let msg = err.to_string();
    assert!(
        msg.contains("; the review change is safe to retry, but the reject reason"),
        "{msg}"
    );
    assert!(!msg.contains("it is safe to retry"), "{msg}");
}

/// An error status after the reason was written names it.
#[tokio::test]
async fn an_error_status_after_the_reason_names_it() {
    let (api, teregen) = (MockServer::start().await, MockServer::start().await);
    mount_reason_write(&api, &teregen).await;
    Mock::given(method("POST"))
        .and(path("/request/56789"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&api)
        .await;

    let err = maintenance_reject(&api, &teregen, RETRY_BUDGET).await;

    let source = assert_after_reason(&err);
    assert!(
        matches!(source, ObsError::Api { status: 500, .. }),
        "{source:?}"
    );
}

/// An unknown outcome after the reason was written names it.
#[tokio::test]
async fn an_unknown_decline_after_the_reason_names_it() {
    let (api, teregen) = (unpooled_server().await, MockServer::start().await);
    Mock::given(method("GET"))
        .and(path("/request/56789"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(request_xml("review", &user_review(USER, "new", &[]))),
        )
        .up_to_n_times(1)
        .mount(&api)
        .await;
    Mock::given(method("GET"))
        .and(path("/request/56789"))
        .respond_with(ResponseTemplate::new(500))
        .up_to_n_times(1)
        .mount(&api)
        .await;
    mount_reason_write(&api, &teregen).await;
    mount_slow_post(&api, "/request/56789").await;

    let err = maintenance_reject(&api, &teregen, RETRY_BUDGET).await;

    let source = assert_after_reason(&err);
    assert!(
        matches!(source, ObsError::WriteUnknown { .. }),
        "{source:?}"
    );
}

// --------------------------------------------------------------------------- //
// assign --all-groups                                                          //
// --------------------------------------------------------------------------- //

const MY_GROUPS: &str =
    "<directory><entry name=\"qam-sle\"/><entry name=\"qam-teradata\"/></directory>";

/// `USER` holds qam-sle: its group review accepted for them, their user
/// review open.
fn held_by_me(group: &str) -> String {
    group_review(group, "accepted", &[(USER, T_ASSIGNED, ACCEPT)])
        + &user_review(USER, "new", &[(USER, T_ASSIGNED, ASSIGN)])
}

async fn assign_all(
    api: &MockServer,
    reports: &MockServer,
) -> Result<qam::AssignOutcome, ObsError> {
    assign_all_with(&client_for(api), reports).await
}

async fn assign_all_with(
    client: &ObsClient,
    reports: &MockServer,
) -> Result<qam::AssignOutcome, ObsError> {
    qam::assign(client, &reports.uri(), &rrid(), USER, &[], false, true).await
}

/// The `by_group` of every assignreview POST, in the order sent.
async fn posted_groups(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.method == wiremock::http::Method::POST)
        .filter_map(|r| {
            r.url
                .query_pairs()
                .find(|(k, _)| k == "by_group")
                .map(|(_, v)| v.into_owned())
        })
        .collect()
}

/// Mutations caught: `all` ignored (the single-group inference refuses two),
/// and the membership filter dropped (qam-kernel would be posted too).
#[tokio::test]
async fn all_groups_takes_every_open_group_the_user_is_in() {
    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    let reviews = "<review state='new' by_group='qam-teradata'/>\
                   <review state='new' by_group='qam-kernel'/>\
                   <review state='new' by_group='qam-sle'/>";
    mount_get_request(&api, request_xml("review", reviews)).await;
    mount_group(&api, MY_GROUPS).await;
    mount_log(&reports, "SUMMARY: PASSED\n").await;
    mount_collection(&api, "<collection/>").await;
    mount_post_request(&api, "56789").await;

    let outcome = assign_all(&api, &reports).await.unwrap();

    assert_eq!(posted_groups(&api).await, ["qam-sle", "qam-teradata"]);
    assert_eq!(outcome.taken, ["qam-sle", "qam-teradata"]);
    assert!(outcome.held.is_empty(), "{outcome:?}");
}

/// Mutation caught: re-posting a group the caller already holds.
#[tokio::test]
async fn all_groups_skips_a_group_already_held() {
    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    let reviews = held_by_me("qam-sle") + "<review state='new' by_group='qam-teradata'/>";
    mount_get_request(&api, request_xml("review", &reviews)).await;
    mount_group(&api, MY_GROUPS).await;
    mount_log(&reports, "SUMMARY: PASSED\n").await;
    mount_collection(&api, "<collection/>").await;
    mount_post_request(&api, "56789").await;

    let outcome = assign_all(&api, &reports).await.unwrap();

    assert_eq!(posted_groups(&api).await, ["qam-teradata"]);
    assert_eq!(outcome.taken, ["qam-teradata"]);
    assert_eq!(outcome.held, ["qam-sle"]);
}

/// A re-run with everything already taken succeeds without posting, and
/// without the testreport and previous-decline reads.
#[tokio::test]
async fn all_groups_with_nothing_open_but_a_hold_is_a_no_op() {
    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    mount_get_request(&api, request_xml("review", &held_by_me("qam-sle"))).await;
    mount_group(&api, MY_GROUPS).await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&api)
        .await;

    let outcome = assign_all(&api, &reports).await.unwrap();

    assert!(outcome.taken.is_empty(), "{outcome:?}");
    assert_eq!(outcome.held, ["qam-sle"]);
    assert!(reports.received_requests().await.unwrap().is_empty());
}

/// Nothing to take and nothing held is a refusal naming the open groups.
#[tokio::test]
async fn all_groups_with_nothing_open_and_no_hold_is_refused() {
    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    let reviews = "<review state='new' by_group='qam-kernel'/>\
                   <review state='new' by_group='qam-openqa'/>";
    mount_get_request(&api, request_xml("review", reviews)).await;
    mount_group(&api, MY_GROUPS).await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&api)
        .await;

    let err = assign_all(&api, &reports).await.unwrap_err();

    assert_eq!(
        err.to_string(),
        "no open qam group review on request 56789 is in a group qamuser belongs to \
         (open qam groups: qam-kernel); pass -g <group> to take one anyway"
    );
}

/// Mutation caught: a plain `?` on the second POST, which loses the group the
/// first one took.
#[tokio::test]
async fn a_second_post_failure_names_what_was_taken() {
    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    let reviews = "<review state='new' by_group='qam-sle'/>\
                   <review state='new' by_group='qam-teradata'/>";
    mount_get_request(&api, request_xml("review", reviews)).await;
    mount_group(&api, MY_GROUPS).await;
    mount_log(&reports, "SUMMARY: PASSED\n").await;
    mount_collection(&api, "<collection/>").await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<ok/>"))
        .up_to_n_times(1)
        .mount(&api)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&api)
        .await;

    let err = assign_all(&api, &reports).await.unwrap_err();

    assert!(
        matches!(&err, ObsError::AssignPartial { taken, failed, pending, .. }
            if taken == &["qam-sle"] && failed == "qam-teradata" && pending.is_empty()),
        "{err:?}"
    );
    assert!(!err.is_cancelled());
    assert_eq!(
        err.to_string(),
        format!(
            "assigned qam-sle but assigning qam-teradata failed: OBS API returned 500 for \
             {}/request/56789?cmd=assignreview&reviewer=qamuser&by_group=qam-teradata; \
             qam-sle stay assigned — re-run assign for qam-teradata (assign --all-groups \
             takes whatever is still open), or unassign to hand them back",
            api.uri()
        )
    );
}

/// Mutation caught: the cancel check between POSTs removed.
#[tokio::test]
async fn a_cancel_between_posts_stops_and_names_both() {
    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    let reviews = "<review state='new' by_group='qam-sle'/>\
                   <review state='new' by_group='qam-teradata'/>";
    mount_get_request(&api, request_xml("review", reviews)).await;
    mount_group(&api, MY_GROUPS).await;
    mount_log(&reports, "SUMMARY: PASSED\n").await;
    mount_collection(&api, "<collection/>").await;
    let cancel = tokio_util::sync::CancellationToken::new();
    Mock::given(method("POST"))
        .respond_with(CancelOnAnswer(cancel.clone()))
        .mount(&api)
        .await;

    let err = assign_all_with(&client_for(&api).with_cancel(cancel), &reports)
        .await
        .unwrap_err();

    assert!(err.is_cancelled(), "{err:?}");
    assert_eq!(
        err.to_string(),
        "cancelled after assigning qam-sle; qam-teradata not assigned"
    );
    assert_eq!(posted_groups(&api).await, ["qam-sle"]);
}

/// Mutation caught: the cancel check skipped before the first POST.
#[tokio::test]
async fn a_cancel_before_the_first_post_assigns_nothing() {
    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    let reviews = "<review state='new' by_group='qam-sle'/>\
                   <review state='new' by_group='qam-teradata'/>";
    mount_get_request(&api, request_xml("review", reviews)).await;
    mount_group(&api, MY_GROUPS).await;
    mount_log(&reports, "SUMMARY: PASSED\n").await;
    mount_collection(&api, "<collection/>").await;
    mount_post_request(&api, "56789").await;
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();

    let err = assign_all_with(&client_for(&api).with_cancel(cancel), &reports)
        .await
        .unwrap_err();

    assert!(err.is_cancelled(), "{err:?}");
    assert_eq!(
        err.to_string(),
        "cancelled before assigning qam-sle, qam-teradata; nothing was assigned"
    );
    assert!(posted_groups(&api).await.is_empty());
}

/// Group names OBS serves cannot forge a line in a refusal.
#[tokio::test]
async fn a_refusal_keeps_obs_group_names_on_one_line() {
    let api = MockServer::start().await;
    let reports = MockServer::start().await;
    let reviews = "<review state='new' by_group='qam-x&#10;forged'/>\
                   <review state='new' by_group='qam-sle'/>";
    mount_get_request(&api, request_xml("review", reviews)).await;
    mount_group(
        &api,
        "<directory><entry name='qam-x&#10;forged'/><entry name='qam-sle'/></directory>",
    )
    .await;

    let err = qam::assign(
        &client_for(&api),
        &reports.uri(),
        &rrid(),
        USER,
        &[],
        false,
        false,
    )
    .await
    .unwrap_err();

    let text = err.to_string();
    assert!(text.contains("qam-sle, qam-x forged"), "{text:?}");
    assert!(!text.contains('\n'), "{text:?}");
}

/// The approve `-g` refusal names the route that works.
#[tokio::test]
async fn approve_with_a_group_names_the_assign_route() {
    let api = MockServer::start().await;
    let err = qam::approve_preflight(&client_for(&api), &rrid(), USER, &["qam-sle".to_owned()])
        .await
        .unwrap_err();
    let text = err.to_string();
    assert!(
        text.starts_with("group approval is not supported by the native OBS backend"),
        "{text}"
    );
    assert!(
        text.ends_with(
            "take the group with assign -g <group> (or assign --all-groups), then approve \
             without -g: one approval covers every group review assigned to you"
        ),
        "{text}"
    );
}

/// An unreadable group directory leaves membership unknown; an unreadable
/// request fails the read.
#[tokio::test]
async fn overview_survives_an_unreadable_group_directory() {
    use mtui_datasources::obs::gate::{GroupVerdict, read_review_overview};

    let api = MockServer::start().await;
    mount_get_request(
        &api,
        request_xml("review", "<review state='new' by_group='qam-sle'/>"),
    )
    .await;
    Mock::given(method("GET"))
        .and(path("/group"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&api)
        .await;

    let overview = read_review_overview(&client_for(&api), &rrid(), USER)
        .await
        .unwrap();

    assert_eq!(overview.member_of, None);
    assert_eq!(overview.user, USER);
    assert_eq!(overview.gate.groups.len(), 1);
    assert_eq!(overview.gate.groups[0].group, "qam-sle");
    assert_eq!(overview.gate.groups[0].verdict, GroupVerdict::Open);

    let api = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/request/56789"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&api)
        .await;
    mount_group(&api, MY_GROUPS).await;
    let err = read_review_overview(&client_for(&api), &rrid(), USER)
        .await
        .unwrap_err();
    assert!(matches!(err, ObsError::Api { status: 500, .. }), "{err:?}");
}
