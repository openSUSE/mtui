use std::collections::HashSet;

use super::super::Updates;
use super::*;
use crate::command::Command;
use crate::commands::testkit::teregen::{document_json, write_oscrc};
use crate::commands::testkit::{Buffer, NoOscrc, empty_session, matches};
use crate::display::TRUNCATION_MARK;
use serde_json::json;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

fn ts(day: u32) -> String {
    format!("2026-01-{day:02}T00:00:00+00:00")
}

fn slfo(n: u64) -> String {
    format!("SUSE:SLFO:1.2:{n}")
}

fn slfo_row(n: u64) -> Value {
    json!({"priority": 100 - n, "status": "testing", "kind": "SLFO",
           "id": slfo(n), "review_groups": ["qam-sle", "qam-openqa"]})
}

/// An SLFO row TeReGen lists for `groups`.
fn slfo_row_for(n: u64, groups: &[&str]) -> Value {
    let mut row = slfo_row(n);
    row["review_groups"] = json!(groups);
    row
}

fn session_at(server: &MockServer) -> (Session, Buffer) {
    let (mut session, buf) = empty_session();
    session.config.teregen_api = server.uri();
    session.config.teregen_api_v2 = format!("{}/v2", server.uri());
    session.config.gitea_url = server.uri();
    session.config.gitea_token = "tok".to_owned();
    session.config.obs_api_url = server.uri();
    (session, buf)
}

async fn get(server: &MockServer, at: &str, response: ResponseTemplate) {
    Mock::given(method("GET"))
        .and(path(at))
        .respond_with(response)
        .mount(server)
        .await;
}

fn ok(body: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(body)
}

async fn mount_queue(server: &MockServer, rows: Value) {
    get(server, "/updates", ok(json!({ "updates": rows }))).await;
}

async fn mount_status(server: &MockServer, rrid: &str) {
    get(
        server,
        &format!("/reports/{rrid}/status"),
        ok(json!({"template": true, "minion_state": "finished"})),
    )
    .await;
}

/// Everything an SLFO row's live read asks for: the template status, the
/// document naming pull request `n`, the pull request in `state`, its one
/// page of `reviews` (null: every page answers 503) and its `comments`.
async fn mount_slfo(server: &MockServer, n: u64, state: &str, reviews: Value, comments: Value) {
    mount_slfo_at(server, n, state, reviews, comments, HEAD, "slfo-1.2").await;
}

/// [`mount_slfo`] with the pull request head `head` and base branch `base`.
async fn mount_slfo_at(
    server: &MockServer,
    n: u64,
    state: &str,
    reviews: Value,
    comments: Value,
    head: &str,
    base: &str,
) {
    let rrid = slfo(n);
    mount_status(server, &rrid).await;
    let origin = format!(
        r#""origin": {{"api": "{}/api/v1/repos/products/SLFO/pulls/{n}", "commit": "{HEAD}"}}"#,
        server.uri()
    );
    let doc = document_json(&rrid, "slfo").replace(r#""origin": {}"#, &origin);
    get(
        server,
        &format!("/v2/reports/{rrid}"),
        ResponseTemplate::new(200).set_body_string(doc),
    )
    .await;
    mount_pull_in(
        server,
        "products/SLFO",
        n,
        state,
        reviews,
        comments,
        head,
        base,
    )
    .await;
}

/// Pull request `n` of `repo` as [`mount_slfo_at`] mounts it, without a
/// report document.
#[allow(clippy::too_many_arguments)]
async fn mount_pull_in(
    server: &MockServer,
    repo: &str,
    n: u64,
    state: &str,
    reviews: Value,
    comments: Value,
    head: &str,
    base: &str,
) {
    let pr = format!("/api/v1/repos/{repo}/pulls/{n}");
    get(
        server,
        &pr,
        ok(
            json!({"state": state, "created_at": ts(1), "head": {"sha": head},
                  "base": {"ref": base}}),
        ),
    )
    .await;
    if reviews.is_null() {
        get(server, &format!("{pr}/reviews"), ResponseTemplate::new(503)).await;
    }
    for (page, body) in [("1", reviews), ("2", json!([]))] {
        Mock::given(method("GET"))
            .and(path(format!("{pr}/reviews")))
            .and(query_param("page", page))
            .respond_with(ok(body))
            .mount(server)
            .await;
    }
    get(
        server,
        &format!("/api/v1/repos/{repo}/issues/{n}/comments"),
        ok(comments),
    )
    .await;
}

/// One review by `group`'s review login.
fn review_by(id: i64, group: &str, state: &str) -> Value {
    json!({"id": id, "state": state, "dismissed": false, "stale": false,
           "commit_id": HEAD, "submitted_at": ts(3),
           "user": {"login": format!("{group}-review")}})
}

fn review(state: &str) -> Value {
    json!([review_by(3, "qam-sle", state)])
}

fn assigned_to(user: &str) -> Value {
    json!([{"body": mtui_datasources::assign_marker(user, "qam-sle"), "updated_at": ts(2)}])
}

async fn run(session: &mut Session, argv: &[&str]) -> CommandResult {
    Updates.call(session, &matches(&Updates, argv)).await
}

async fn paths(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| r.url.path().to_owned())
        .collect()
}

fn line_with<'a>(out: &'a str, needle: &str) -> &'a str {
    out.lines()
        .find(|l| l.contains(needle))
        .unwrap_or_else(|| panic!("no line with {needle}: {out}"))
}

/// The indented lines right after `header`.
fn section(out: &str, header: &str) -> String {
    let (_, rest) = out
        .split_once(header)
        .unwrap_or_else(|| panic!("no section {header}: {out}"));
    rest.lines()
        .take_while(|l| l.starts_with("  "))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Without `--live` nothing beyond the one queue query is sent and the
/// listing is the plain one, though every live source is mounted.
#[tokio::test]
async fn without_live_the_output_and_the_requests_are_unchanged() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row(7)])).await;
    mount_slfo(&server, 7, "open", review("APPROVED"), json!([])).await;
    for argv in [&[][..], &["-F", "Rating"], &["--json"]] {
        let (mut session, buf) = session_at(&server);
        run(&mut session, argv).await.unwrap();
        let want = match argv.first() {
            None => "Update queue (1):\n  prio=93    testing    SLFO         -           \
                     SUSE:SLFO:1.2:7 assignee=unassigned\n"
                .to_owned(),
            Some(&"-F") => "Update queue (1):\n  Rating: -\n".to_owned(),
            Some(_) => format!(
                "{}\n",
                serde_json::to_string_pretty(&json!([slfo_row(7)])).unwrap()
            ),
        };
        assert_eq!(buf.contents(), want, "{argv:?}");
    }
    assert_eq!(paths(&server).await, ["/updates", "/updates", "/updates"]);
}

/// The default view drops the approved and the closed pull request, says
/// why and how to see them, and keeps the owed one with its live cells.
#[tokio::test]
async fn given_verdicts_are_dropped_and_counted() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row(7), slfo_row(8), slfo_row(9)])).await;
    mount_slfo(&server, 7, "open", review("REQUEST_REVIEW"), json!([])).await;
    mount_slfo(&server, 8, "open", review("APPROVED"), json!([])).await;
    mount_slfo(&server, 9, "closed", review("REQUEST_REVIEW"), json!([])).await;
    let (mut session, buf) = session_at(&server);
    run(&mut session, &["--live"]).await.unwrap();
    let out = buf.contents();
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(
        lines[0],
        "live: read 3 of 3 shown rows: 1 owed, 0 held, 2 given, 0 not concluded, 0 failed"
    );
    assert_eq!(
        lines[1],
        "dropped 2 rows whose verdict is no longer owed: 1 approved, 1 pull request closed; \
         list them with --all-assignees --live"
    );
    assert!(
        lines[2].starts_with("the untracked list was not read: "),
        "{out}"
    );
    assert_eq!(lines[3], "Update queue (1):");
    assert!(lines[4].contains("SUSE:SLFO:1.2:7"), "{out}");
    assert!(
        lines[4].ends_with(&format!(
            "owner=- gate=owed since={} created={} template=current composed=n v only",
            ts(3),
            ts(1)
        )),
        "{out}"
    );
    assert_eq!(lines[5], format!("note: {}", crate::review::COMPOSED_NOTE));
    assert_eq!(lines.len(), 6, "{out}");
}

/// A comment-only review leaves the verdict owed: the row stays.
#[tokio::test]
async fn a_comment_only_review_is_owed_and_kept() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row(7)])).await;
    mount_slfo(&server, 7, "open", review("COMMENT"), json!([])).await;
    let (mut session, buf) = session_at(&server);
    run(&mut session, &["--live"]).await.unwrap();
    let out = buf.contents();
    let queue = section(&out, "Update queue (1):\n");
    assert!(
        line_with(&queue, "SUSE:SLFO:1.2:7").contains("gate=owed"),
        "{out}"
    );
}

/// No review of the group (only a team request) is not a verdict: the row
/// is neither dropped nor free, but listed as not concluded.
#[tokio::test]
async fn no_review_of_the_group_is_kept_not_dropped() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row(7)])).await;
    let team = json!([{"id": 4, "state": "REQUEST_REVIEW", "dismissed": false,
                       "stale": false, "team": {"name": "qam"}}]);
    mount_slfo(&server, 7, "open", team, json!([])).await;
    let (mut session, buf) = session_at(&server);
    run(&mut session, &["--live"]).await.unwrap();
    let out = buf.contents();
    assert!(
        out.contains("\ndropped 0 rows whose verdict is no longer owed\n"),
        "{out}"
    );
    assert!(out.contains("\nUpdate queue (0):\n"), "{out}");
    let unsettled = section(&out, "Not concluded, see each gate (1):\n");
    assert!(
        line_with(&unsettled, "SUSE:SLFO:1.2:7").contains("gate=-"),
        "{out}"
    );
}

/// `--all-assignees` and `--assignee` keep the given row and show its gate;
/// nothing is dropped and no dropped line is printed.
#[tokio::test]
async fn every_assignee_view_keeps_given_rows() {
    let server = MockServer::start().await;
    let mut row = slfo_row(8);
    row["assignee"] = json!("alice");
    mount_queue(&server, json!([row])).await;
    mount_slfo(&server, 8, "open", review("APPROVED"), assigned_to("alice")).await;
    for flag in ["--all-assignees", "--assignee=alice"] {
        let (mut session, buf) = session_at(&server);
        run(&mut session, &["--live", flag]).await.unwrap();
        let out = buf.contents();
        assert!(!out.contains("dropped"), "{flag}: {out}");
        assert!(
            line_with(&out, "SUSE:SLFO:1.2:8").contains("owner=alice gate=approved"),
            "{flag}: {out}"
        );
    }
}

/// `--mine` drops a verdict already given, keeps the owed one held by the
/// login it asked for, and lists apart the one the live read gives to bob.
#[tokio::test]
#[serial_test::serial(osc_config_env)]
async fn mine_drops_given_verdicts_and_lists_others_apart() {
    let _guard = NoOscrc::set();
    let server = MockServer::start().await;
    get(&server, "/api/v1/user", ok(json!({"login": "alice"}))).await;
    mount_queue(&server, json!([slfo_row(7), slfo_row(8), slfo_row(9)])).await;
    for (n, state, holder) in [
        (7, "REQUEST_REVIEW", "alice"),
        (8, "REQUEST_CHANGES", "alice"),
        (9, "REQUEST_REVIEW", "bob"),
    ] {
        mount_slfo(&server, n, "open", review(state), assigned_to(holder)).await;
    }
    let (mut session, buf) = session_at(&server);
    run(&mut session, &["--live", "--mine"]).await.unwrap();
    let out = buf.contents();
    assert!(
        out.contains(
            "\ndropped 1 row whose verdict is no longer owed: 1 changes requested; list them \
             with --assignee <login> --live\n"
        ),
        "{out}"
    );
    let queue = section(&out, "Update queue (1):\n");
    assert!(
        line_with(&queue, "SUSE:SLFO:1.2:7").contains("owner=alice"),
        "{out}"
    );
    let apart = section(&out, "Not held by you by the live read (1):\n");
    assert!(
        line_with(&apart, "SUSE:SLFO:1.2:9").contains("owner=bob"),
        "{out}"
    );
    assert!(!out.contains("SUSE:SLFO:1.2:8"), "{out}");
}

/// TeReGen lists both unassigned; the live read names a holder for one and
/// an unnamed holder for the other, so neither is in the pickup queue.
#[tokio::test]
async fn a_holder_teregen_does_not_record_is_held_never_free() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row(7), slfo_row(8)])).await;
    mount_slfo(
        &server,
        7,
        "open",
        review("REQUEST_REVIEW"),
        assigned_to("bob"),
    )
    .await;
    mount_slfo(
        &server,
        8,
        "open",
        review("REQUEST_REVIEW"),
        assigned_to(""),
    )
    .await;
    let (mut session, buf) = session_at(&server);
    run(&mut session, &["--live"]).await.unwrap();
    let out = buf.contents();
    assert!(
        out.starts_with(
            "live: read 2 of 2 shown rows: 0 owed, 2 held, 0 given, 0 not concluded, 0 failed\n"
        ),
        "{out}"
    );
    assert!(out.contains("\nUpdate queue (0):\n"), "{out}");
    let held = section(&out, "Held, though TeReGen lists them unassigned (2):\n");
    assert!(
        line_with(&held, "SUSE:SLFO:1.2:7").contains("owner=bob"),
        "{out}"
    );
    assert!(
        line_with(&held, "SUSE:SLFO:1.2:8").contains("owner=?"),
        "{out}"
    );
}

async fn failing_server() -> MockServer {
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row(7), slfo_row(10)])).await;
    mount_slfo(&server, 7, "open", review("REQUEST_REVIEW"), json!([])).await;
    mount_slfo(&server, 10, "open", Value::Null, json!([])).await;
    server
}

/// A failed read keeps the row apart with `?`, is neither dropped nor free,
/// and fails the command after the listing.
#[tokio::test]
async fn a_failed_read_is_listed_with_unknowns_and_fails() {
    let server = failing_server().await;
    let (mut session, buf) = session_at(&server);
    let err = run(&mut session, &["--live"]).await.unwrap_err();
    let out = buf.contents();
    assert!(
        out.starts_with(
            "live: read 2 of 2 shown rows: 1 owed, 0 held, 0 given, 0 not concluded, 1 failed\n"
        ),
        "{out}"
    );
    let queue = section(&out, "Update queue (1):\n");
    assert!(!queue.contains("SUSE:SLFO:1.2:10"), "{out}");
    let failed = section(&out, "Live read failed (1):\n");
    assert!(
        line_with(&failed, "SUSE:SLFO:1.2:10").contains("owner=? gate=?"),
        "{out}"
    );
    assert!(
        out.contains("could not read:\n  SUSE:SLFO:1.2:10: gitea: "),
        "{out}"
    );
    assert!(
        matches!(&err, CommandError::Other(m) if m == "the live read failed for 1 shown row: \
            SUSE:SLFO:1.2:10; listed with ?, neither dropped nor counted as free"),
        "{err:?}"
    );
}

/// A pull request off its RRID's codestream branch is a failed read, never
/// a row in the queue.
#[tokio::test]
async fn a_pull_request_off_its_codestream_is_a_failed_read() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row(7)])).await;
    mount_slfo_at(
        &server,
        7,
        "open",
        review("REQUEST_REVIEW"),
        json!([]),
        HEAD,
        "slfo-main",
    )
    .await;
    let (mut session, buf) = session_at(&server);
    let err = run(&mut session, &["--live"]).await.unwrap_err();
    let out = buf.contents();
    let failed = section(&out, "Live read failed (1):\n");
    assert!(
        line_with(&failed, "SUSE:SLFO:1.2:7").contains("owner=? gate=?"),
        "{out}"
    );
    assert!(
        out.contains(
            "could not read:\n  SUSE:SLFO:1.2:7: gitea: pull request 7's base branch is \
             slfo-main, not slfo-1.2\n"
        ),
        "{out}"
    );
    assert!(
        matches!(&err, CommandError::Other(m) if m.starts_with("the live read failed for 1 shown row")),
        "{err:?}"
    );
}

/// Read for two groups, one read failing and the other on the wrong base
/// branch: both are listed, the failed read included.
#[tokio::test]
async fn a_failed_group_read_is_listed_beside_a_wrong_base() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row_for(9, &["qam-sle", "qam-cloud"])])).await;
    // Whichever group asks first gets the 503; the other reads the pull request.
    Mock::given(method("GET"))
        .and(path("/api/v1/repos/products/SLFO/pulls/9"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    mount_slfo_at(&server, 9, "open", json!([]), json!([]), HEAD, "slfo-main").await;
    let (mut session, buf) = session_at(&server);
    run(&mut session, &["--live", "--json"]).await.unwrap_err();
    let doc: Value = serde_json::from_str(&buf.contents()).unwrap();
    let failures = &doc["live_failed"][0]["live"]["failures"];
    assert_eq!(
        failures[0],
        json!({"update": slfo(9), "source": "gitea",
               "reason": "pull request 9's base branch is slfo-main, not slfo-1.2"})
    );
    assert_eq!(failures.as_array().unwrap().len(), 2, "{failures}");
    assert_eq!(failures[1]["source"], "gitea");
    assert!(
        failures[1]["reason"].as_str().unwrap().contains("503"),
        "{failures}"
    );
}

/// `--json` is one document, summary first, the row's cells as it shows
/// them (unknown as null), the failed row under `live_failed`, and the call
/// still fails.
#[tokio::test]
async fn json_is_one_document_and_carries_live_failed() {
    let server = failing_server().await;
    let (mut session, buf) = session_at(&server);
    run(&mut session, &["--live", "--json"]).await.unwrap_err();
    let raw = buf.contents();
    assert!(raw.starts_with("{\n  \"summary\": {"), "{raw}");
    let doc: Value = serde_json::from_str(&raw).expect("one JSON document");
    assert_eq!(doc["summary"]["failed"], 1);
    assert_eq!(doc["summary"]["owed"], 1);
    assert_eq!(doc["rows"].as_array().unwrap().len(), 1);
    let live = &doc["rows"][0]["live"];
    assert_eq!(doc["rows"][0]["id"], slfo(7));
    assert_eq!(live["standing"], json!({"status": "owed"}));
    assert_eq!(live["owner"], "none");
    assert_eq!(live["gate"], "owed");
    assert_eq!(live["since"], ts(3));
    assert_eq!(live["created"], ts(1));
    assert_eq!(live["template"], "current");
    assert_eq!(live["review"]["template"], json!({"status": "current"}));
    let failed = &doc["live_failed"][0];
    assert_eq!(failed["id"], slfo(10));
    assert_eq!(failed["live"]["standing"], json!({"status": "failed"}));
    assert_eq!(failed["live"]["owner"], Value::Null);
    assert_eq!(failed["live"]["gate"], Value::Null);
    assert_eq!(failed["live"]["failures"][0]["source"], "gitea");
    assert_eq!(doc["untracked"]["status"], "not_read");
}

/// A dropped row in `--json` is named with its reason and counted.
#[tokio::test]
async fn json_names_the_dropped_rows() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row(8)])).await;
    mount_slfo(&server, 8, "open", review("APPROVED"), json!([])).await;
    let (mut session, buf) = session_at(&server);
    run(&mut session, &["--live", "--json"]).await.unwrap();
    let doc: Value = serde_json::from_str(&buf.contents()).unwrap();
    assert_eq!(
        doc["dropped"],
        json!([{"id": slfo(8), "reason": "approved"}])
    );
    assert_eq!(doc["summary"]["dropped_by_reason"], json!({"approved": 1}));
    assert_eq!(doc["rows"], json!([]));
}

/// `-F` cannot ride `--json`, live or not, so `--live --json` reads no OBS
/// `-F` field.
#[test]
fn json_refuses_fields_with_live() {
    let cmd = Updates.configure(clap::Command::new("updates").no_binary_name(true));
    assert!(
        cmd.try_get_matches_from(["--live", "--json", "-F", "Comments"])
            .is_err()
    );
}

/// `-G` with a group of its own: the pull request is read for that group,
/// so its owed review keeps the row; the default group is not asked.
#[tokio::test]
async fn a_g_group_is_read_for_that_group() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row_for(8, &["qam-cloud"])])).await;
    let reviews = json!([
        review_by(3, "qam-sle", "APPROVED"),
        review_by(4, "qam-cloud", "REQUEST_REVIEW")
    ]);
    let comments = json!([{"body": mtui_datasources::assign_marker("carol", "qam-sle"),
                           "updated_at": ts(2)}]);
    mount_slfo(&server, 8, "open", reviews, comments).await;
    let (mut session, buf) = session_at(&server);
    run(&mut session, &["--live", "-G", "qam-cloud-review"])
        .await
        .unwrap();
    let out = buf.contents();
    let queue = section(&out, "Update queue (1):\n");
    assert!(
        line_with(&queue, "SUSE:SLFO:1.2:8").contains("owner=- gate=owed"),
        "{out}"
    );
}

/// A row listed for two tester groups is read for both: one owes, one gave
/// its verdict, so it is not concluded rather than judged on qam-sle alone.
#[tokio::test]
async fn every_wanted_group_decides_a_gitea_row() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row_for(8, &["qam-sle", "qam-cloud"])])).await;
    let reviews = json!([
        review_by(3, "qam-sle", "APPROVED"),
        review_by(4, "qam-cloud", "REQUEST_REVIEW")
    ]);
    mount_slfo(&server, 8, "open", reviews, json!([])).await;
    let (mut session, buf) = session_at(&server);
    run(&mut session, &["--live", "--json"]).await.unwrap();
    let doc: Value = serde_json::from_str(&buf.contents()).unwrap();
    assert_eq!(doc["dropped"], json!([]));
    assert_eq!(doc["rows"], json!([]));
    assert_eq!(
        doc["unsettled"][0]["live"]["standing"],
        json!({"status": "unsettled", "reason": "groups_disagree"})
    );
    let groups: Vec<&Value> = doc["unsettled"][0]["live"]["review"]["reviews"]["value"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| &g["group"])
        .collect();
    assert_eq!(groups, [&json!("qam-sle"), &json!("qam-cloud")]);
}

/// Two groups' verdicts given, one approved and one owed on a closed pull
/// request: the verdict outranks the closure in the reason.
#[tokio::test]
async fn a_given_verdict_outranks_a_closed_pull_request() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row_for(8, &["qam-cloud", "qam-sle"])])).await;
    let reviews = json!([
        review_by(3, "qam-sle", "APPROVED"),
        review_by(4, "qam-cloud", "REQUEST_REVIEW")
    ]);
    mount_slfo(&server, 8, "closed", reviews, json!([])).await;
    let (mut session, buf) = session_at(&server);
    run(&mut session, &["--live", "--json"]).await.unwrap();
    let doc: Value = serde_json::from_str(&buf.contents()).unwrap();
    assert_eq!(
        doc["dropped"],
        json!([{"id": slfo(8), "reason": "approved"}])
    );
}

/// Only the row `--limit`/`--offset` shows is read.
#[tokio::test]
async fn only_the_shown_rows_are_read() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row(7), slfo_row(8), slfo_row(9)])).await;
    for n in [7, 8, 9] {
        mount_slfo(&server, n, "open", review("REQUEST_REVIEW"), json!([])).await;
    }
    let (mut session, buf) = session_at(&server);
    run(&mut session, &["--live", "--limit", "1", "--offset", "1"])
        .await
        .unwrap();
    assert!(
        buf.contents().contains("live: read 1 of 1 shown row: "),
        "{}",
        buf.contents()
    );
    let seen = paths(&server).await;
    assert!(seen.iter().any(|p| p.ends_with("/pulls/8")), "{seen:?}");
    assert!(
        seen.iter().all(|p| !p.contains("SLFO:1.2:7")
            && !p.contains("SLFO:1.2:9")
            && !p.ends_with("/pulls/7")
            && !p.ends_with("/pulls/9")),
        "{seen:?}"
    );
}

fn obs_row(n: u64, groups: &[&str]) -> Value {
    json!({"priority": 1, "status": "testing", "kind": "Maintenance",
           "id": format!("SUSE:Maintenance:1:{n}"), "review_groups": groups})
}

/// OBS request `n` in `state` with `reviews`, its comments answering
/// `comments`, and its template status.
async fn mount_obs(server: &MockServer, n: u64, state: &str, reviews: &str, comments: u16) {
    let body = format!(
        "<request id='{n}'><action type='maintenance_release'>\
         <source project='SUSE:Maintenance:1' package='p'/></action>\
         <state name='{state}' when='2026-09-02T07:25:47' created='2026-09-01T00:33:57'/>\
         {reviews}</request>"
    );
    get(
        server,
        &format!("/request/{n}"),
        ResponseTemplate::new(200).set_body_string(body),
    )
    .await;
    get(
        server,
        &format!("/comments/request/{n}"),
        ResponseTemplate::new(comments).set_body_string("<comments/>"),
    )
    .await;
    mount_status(server, &format!("SUSE:Maintenance:1:{n}")).await;
}

const OPEN: &str = "<review state='new' by_group='qam-sle'/>";
/// qam-sle accepted by alice, no user review open; qam-manager still new.
const SLE_ACCEPTED_MANAGER_NEW: &str = "<review state='accepted' by_group='qam-sle'>\
    <history who='alice' when='2026-09-01T00:33:57'>\
    <description>Review got accepted</description></history></review>\
    <review state='new' by_group='qam-manager'/>";

/// With an oscrc for `server`, runs `argv` and returns the output, the
/// result and the paths `server` saw.
async fn run_obs(server: &MockServer, argv: &[&str]) -> (String, CommandResult, Vec<String>) {
    let dir = tempfile::TempDir::new().unwrap();
    let _guard = NoOscrc::set_to(&write_oscrc(dir.path(), server));
    let (mut session, buf) = session_at(server);
    let result = run(&mut session, argv).await;
    (buf.contents(), result, paths(server).await)
}

/// An OBS row listed for qam-sle and qam-manager, accepted by one and new
/// for the other: not concluded by default, given for `-G qam-sle`, owed for
/// `-G qam-manager`.
#[tokio::test]
#[serial_test::serial(osc_config_env)]
async fn an_obs_row_is_judged_on_its_wanted_groups() {
    let server = MockServer::start().await;
    mount_queue(
        &server,
        json!([obs_row(11, &["qam-sle", "qam-openqa", "qam-manager"])]),
    )
    .await;
    mount_obs(&server, 11, "review", SLE_ACCEPTED_MANAGER_NEW, 200).await;
    let (out, result, _) = run_obs(&server, &["--live"]).await;
    result.unwrap();
    assert!(out.contains("\nUpdate queue (0):\n"), "{out}");
    let unsettled = section(&out, "Not concluded, see each gate (1):\n");
    assert!(unsettled.contains("SUSE:Maintenance:1:11"), "{out}");

    let (out, result, _) = run_obs(&server, &["--live", "-G", "qam-sle"]).await;
    result.unwrap();
    assert!(
        out.contains("dropped 1 row whose verdict is no longer owed: 1 accepted;"),
        "{out}"
    );

    let (out, result, _) = run_obs(&server, &["--live", "-G", "qam-manager"]).await;
    result.unwrap();
    let queue = section(&out, "Update queue (1):\n");
    assert!(queue.contains("SUSE:Maintenance:1:11"), "{out}");
}

/// `-F` with `--live`: the dropped row costs no OBS `-F` read, the kept one
/// carries its OBS field and its live lines.
#[tokio::test]
#[serial_test::serial(osc_config_env)]
async fn field_reads_skip_dropped_rows() {
    let server = MockServer::start().await;
    mount_queue(
        &server,
        json!([obs_row(11, &["qam-sle"]), obs_row(12, &["qam-sle"])]),
    )
    .await;
    mount_obs(&server, 11, "review", OPEN, 200).await;
    mount_obs(&server, 12, "accepted", OPEN, 200).await;
    let (out, result, seen) = run_obs(&server, &["--live", "-F", "Package-Streams"]).await;
    result.unwrap();
    assert!(
        out.contains("Update queue (1):\n  Package-Streams: p\n  Owner: -\n  Gate: new\n"),
        "{out}"
    );
    assert!(
        out.contains("dropped 1 row whose verdict is no longer owed: 1 request left review;"),
        "{out}"
    );
    assert!(
        seen.contains(&"/comments/request/11".to_owned()),
        "{seen:?}"
    );
    assert!(
        !seen.contains(&"/comments/request/12".to_owned()),
        "{seen:?}"
    );
}

/// A refused `-F` read still prints the live listing, marks the field
/// unavailable and fails the call after it, naming the row.
#[tokio::test]
#[serial_test::serial(osc_config_env)]
async fn a_refused_field_read_prints_the_listing_then_fails() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([obs_row(11, &["qam-sle"])])).await;
    mount_obs(&server, 11, "review", OPEN, 500).await;
    let (out, result, _) = run_obs(&server, &["--live", "-F", "Comments"]).await;
    assert!(
        out.contains("Update queue (1):\n  Comments: unavailable\n  Owner: -\n"),
        "{out}"
    );
    let err = result.unwrap_err();
    assert!(
        matches!(&err, CommandError::Other(m) if m == "the -F fields read from OBS are \
            unavailable for 1 shown row: SUSE:Maintenance:1:11"),
        "{err:?}"
    );
}

/// OBS refuses the `-F` read of every row (the bare request document) while
/// the live read (`withfullhistory`) answers: the listing still prints, the
/// fields read `unavailable`, and the call fails after it.
#[tokio::test]
#[serial_test::serial(osc_config_env)]
async fn a_refusal_of_every_field_read_still_prints_the_listing() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([obs_row(11, &["qam-sle"])])).await;
    let body = "<request id='11'><action type='maintenance_release'>\
        <source project='SUSE:Maintenance:1' package='p'/></action>\
        <state name='review' when='2026-09-02T07:25:47' created='2026-09-01T00:33:57'/>\
        <review state='new' by_group='qam-sle'/></request>";
    Mock::given(method("GET"))
        .and(path("/request/11"))
        .and(query_param("withfullhistory", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;
    get(&server, "/request/11", ResponseTemplate::new(500)).await;
    mount_status(&server, "SUSE:Maintenance:1:11").await;
    let (out, result, _) = run_obs(&server, &["--live", "-F", "Issues"]).await;
    assert!(
        out.contains("Update queue (1):\n  Issues: unavailable\n  Owner: -\n  Gate: new\n"),
        "{out}"
    );
    let err = result.unwrap_err();
    assert!(
        matches!(&err, CommandError::Other(m) if m.starts_with("the -F fields read from OBS \
            are unavailable for 1 shown row: SUSE:Maintenance:1:11 (OBS details unavailable \
            for all 1 shown rows (") && m.contains("returned 500")
            && m.ends_with("check [obs] api_url and the oscrc credentials)")),
        "{err:?}"
    );
}

/// Cancels `token` as the request arrives and never answers in time: a cancel
/// caused by the read, not by a timer. The delay is never waited for.
struct CancelOnRequest {
    token: tokio_util::sync::CancellationToken,
}

impl wiremock::Respond for CancelOnRequest {
    fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
        self.token.cancel();
        ok(json!({"template": true})).set_delay(std::time::Duration::from_secs(30))
    }
}

/// Row 7's template status read cancels the session as it arrives.
async fn mount_cancel(server: &MockServer, session: &mut Session) {
    let token = tokio_util::sync::CancellationToken::new();
    session.set_cancel_token(token.clone());
    Mock::given(method("GET"))
        .and(path(format!("/reports/{}/status", slfo(7))))
        .respond_with(CancelOnRequest { token })
        .mount(server)
        .await;
}

#[tokio::test]
async fn a_cancel_alone_is_cancelled() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row(7)])).await;
    let (mut session, buf) = session_at(&server);
    mount_cancel(&server, &mut session).await;
    let err = run(&mut session, &["--live"]).await.unwrap_err();
    assert!(
        matches!(&err, CommandError::Cancelled(m)
            if m == "live read cancelled after reading 0 of 1 shown row"),
        "{err:?}"
    );
    assert!(
        buf.contents()
            .starts_with("live: cancelled after reading 0 of 1 shown row; "),
        "{}",
        buf.contents()
    );
}

/// A row naming no RRID fails at once; that failure outranks the later cancel.
#[tokio::test]
async fn a_failure_before_a_cancel_outranks_it() {
    let server = MockServer::start().await;
    let idless = json!({"priority": 1, "status": "testing", "kind": "SLFO"});
    mount_queue(&server, json!([slfo_row(7), idless])).await;
    let (mut session, buf) = session_at(&server);
    mount_cancel(&server, &mut session).await;
    let err = run(&mut session, &["--live"]).await.unwrap_err();
    assert!(
        matches!(&err, CommandError::Other(m) if m == "the live read failed for 1 shown row: \
            ?; listed with ?, neither dropped nor counted as free; cancelled after reading \
            1 of 2 shown rows"),
        "{err:?}"
    );
    assert!(
        buf.contents()
            .contains("  ?: teregen: the queue row names no RRID to read"),
        "{}",
        buf.contents()
    );
}

/// Mutations caught: the failed row named without the mark or past the limit,
/// and the row printed as the server sent it.
#[tokio::test]
async fn an_unprintable_or_long_id_is_marked_in_the_row_and_in_its_failure() {
    let server = MockServer::start().await;
    let row = json!({"id": "\u{200b}", "priority": 1, "status": "test\ning", "kind": "SLFO"});
    let long = json!({"id": "i".repeat(301), "priority": 1});
    mount_queue(&server, json!([row, long])).await;
    let (mut session, buf) = session_at(&server);
    let err = run(&mut session, &["--live"])
        .await
        .unwrap_err()
        .to_string();
    let cut = format!("{}…[truncated]", "i".repeat(300));
    assert!(
        err.contains(&format!("failed for 2 shown rows: ?, {cut}; ")),
        "{err}"
    );
    let out = buf.contents();
    assert!(
        out.contains("  ?: teregen: the queue row names no RRID to read"),
        "{out}"
    );
    assert!(
        out.contains(&format!("  {cut}: teregen: the queue row names no RRID")),
        "{out}"
    );
    assert!(out.contains("prio=1     test ing   SLFO "), "{out}");
}

#[tokio::test]
async fn obs_comments_a_queue_row_brought_are_not_shown() {
    let server = MockServer::start().await;
    let row = json!({"priority": 1, "obs_comments": ["first\n  forged\u{1b}[2J"]});
    mount_queue(&server, json!([row])).await;
    let (mut session, buf) = session_at(&server);
    run(&mut session, &["--live", "-F", "Comments"])
        .await
        .unwrap_err();
    let out = buf.contents();
    assert!(out.contains("  Comments: -\n"), "{out}");
}

/// Reads run four at a time, so row 7 (fifth) starts only once OBS row 11
/// has finished; rows 1..3 never answer. Row 7's arrival cancels: row 11 was
/// read and is printed, and its `-F` field is not read after the cancel.
#[tokio::test]
#[serial_test::serial(osc_config_env)]
async fn a_row_read_before_a_cancel_is_printed_and_no_field_read_follows() {
    let server = MockServer::start().await;
    mount_queue(
        &server,
        json!([
            obs_row(11, &["qam-sle"]),
            slfo_row(1),
            slfo_row(2),
            slfo_row(3),
            slfo_row(7)
        ]),
    )
    .await;
    mount_obs(&server, 11, "review", OPEN, 200).await;
    for n in [1, 2, 3] {
        get(
            &server,
            &format!("/reports/{}/status", slfo(n)),
            ok(json!({"template": true})).set_delay(std::time::Duration::from_secs(30)),
        )
        .await;
    }
    let dir = tempfile::TempDir::new().unwrap();
    let _guard = NoOscrc::set_to(&write_oscrc(dir.path(), &server));
    let (mut session, buf) = session_at(&server);
    mount_cancel(&server, &mut session).await;
    let err = run(&mut session, &["--live", "-F", "Comments"])
        .await
        .unwrap_err();
    let out = buf.contents();
    assert!(
        matches!(&err, CommandError::Cancelled(m)
            if m == "live read cancelled after reading 1 of 5 shown rows"),
        "{err:?}"
    );
    assert!(
        out.contains("Update queue (1):\n  Comments: unavailable\n  Owner: -\n  Gate: new\n"),
        "{out}"
    );
    assert!(
        !paths(&server)
            .await
            .contains(&"/comments/request/11".to_owned()),
        "{out}"
    );
}

/// An empty queue still says the untracked list was not read.
#[tokio::test]
async fn an_empty_queue_says_the_untracked_list_was_not_read() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([])).await;
    let (mut session, buf) = session_at(&server);
    run(&mut session, &["--live"]).await.unwrap();
    assert_eq!(
        buf.contents(),
        "live: read 0 of 0 shown rows: 0 owed, 0 held, 0 given, 0 not concluded, 0 failed\n\
         dropped 0 rows whose verdict is no longer owed\n\
         the untracked list was not read: no [gitea] pulls_repo is set; set it to list the \
         open pull requests TeReGen has not ingested\n\
         No updates in the queue\n"
    );
    let (mut session, buf) = session_at(&server);
    run(&mut session, &["--live", "--json"]).await.unwrap();
    let doc: Value = serde_json::from_str(&buf.contents()).unwrap();
    assert_eq!(doc["untracked"]["status"], "not_read");
    assert_eq!(doc["summary"]["shown"], 0);
}

fn group(name: &str, owner: Owner, gate: Gate) -> GroupReview {
    GroupReview {
        group: name.to_owned(),
        automated: false,
        owner,
        gate,
        since: Field::None,
    }
}

fn known(state: GateState) -> Gate {
    Gate::Known {
        state,
        stale: false,
        closed: false,
    }
}

fn standing(groups: &[GroupReview], wanted: Option<&[String]>) -> Result<Standing, String> {
    judge(groups, wanted, true).map(|j| j.standing)
}

#[test]
fn judge_reads_each_gate_and_owner() {
    let alice = || Owner::Known {
        login: "alice".to_owned(),
    };
    let disputed = Owner::Disputed {
        hold: None,
        history: vec!["bob".to_owned()],
    };
    let cases = [
        (
            group("qam-sle", Owner::None, known(GateState::New)),
            Standing::Owed,
        ),
        (
            group("qam-sle", alice(), known(GateState::Assigned)),
            Standing::Held,
        ),
        (
            group("qam-sle", disputed, known(GateState::Owed)),
            Standing::Held,
        ),
        (
            group("qam-sle", Owner::None, known(GateState::Accepted)),
            Standing::Given(Given::Accepted),
        ),
        (
            group("qam-sle", Owner::None, Gate::None),
            Standing::Unsettled(Unsettled::NoReview),
        ),
        (
            group("qam-sle", alice(), known(GateState::ChangesRequested)),
            Standing::Given(Given::ChangesRequested),
        ),
    ];
    for (g, want) in cases {
        assert_eq!(standing(std::slice::from_ref(&g), None), Ok(want), "{g:?}");
    }
    let mut auto = group("qam-openqa", Owner::None, known(GateState::New));
    auto.automated = true;
    assert!(standing(&[auto], None).is_err());
    let unknown = group("qam-sle", Owner::None, Gate::Unknown);
    assert!(standing(&[unknown], None).is_err());
}

#[test]
fn judge_needs_every_wanted_group_and_their_agreement() {
    let sle_given = group("qam-sle", Owner::None, known(GateState::Accepted));
    let manager_new = group("qam-manager", Owner::None, known(GateState::New));
    let both = [sle_given.clone(), manager_new.clone()];
    let names = |n: &[&str]| n.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    assert_eq!(
        standing(&both, None),
        Ok(Standing::Unsettled(Unsettled::GroupsDisagree))
    );
    assert_eq!(
        standing(&both, Some(&names(&["qam-sle"]))),
        Ok(Standing::Given(Given::Accepted))
    );
    assert_eq!(
        standing(&both, Some(&names(&["qam-manager"]))),
        Ok(Standing::Owed)
    );
    assert_eq!(
        standing(&[sle_given], Some(&names(&["qam-sle", "qam-manager"]))),
        Err("the live read has no review of qam-manager".to_owned())
    );
    let closed = Gate::Known {
        state: GateState::Owed,
        stale: false,
        closed: true,
    };
    let approved = group("qam-sle", Owner::None, known(GateState::Approved));
    let closed_owed = group("qam-cloud", Owner::None, closed);
    assert_eq!(
        standing(&[closed_owed, approved], None),
        Ok(Standing::Given(Given::Approved))
    );
    assert_eq!(
        judge(&both, None, false).map(|j| j.standing),
        Ok(Standing::Given(Given::Accepted))
    );
    assert_eq!(
        judge(&[manager_new], None, false).map(|j| j.standing),
        Ok(Standing::Given(Given::RequestClosed))
    );
}

#[test]
fn wanted_groups_take_the_g_groups_the_row_names() {
    let row = json!({"review_groups": ["qam-sle-review", "qam-openqa", "other-team"]});
    let g = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
    assert_eq!(wanted_groups(&row, &[]), Some(g(&["qam-sle"])));
    assert_eq!(
        wanted_groups(&row, &g(&["qam-sle", "qam-cloud", "qam-auto"])),
        Some(g(&["qam-sle"]))
    );
    assert_eq!(wanted_groups(&row, &g(&["qam-cloud"])), Some(g(&[])));
    assert_eq!(
        wanted_groups(&json!({}), &g(&["qam-sle-review", "qam-cloud"])),
        Some(g(&["qam-sle", "qam-cloud"]))
    );
    assert_eq!(wanted_groups(&json!({"review_groups": []}), &[]), None);
    assert_eq!(wanted_groups(&json!({}), &[]), None);
    assert_eq!(
        judged_filter(&g(&["qam-sle-review", "qam-sle", "qam-cloud"])),
        g(&["qam-sle", "qam-cloud"])
    );
    assert!(names_automation(&g(&["qam-sle", "qam-openqa-review"])));
    assert!(names_automation(&g(&["qam-auto"])));
    assert!(!names_automation(&g(&["qam-sle", "qam-cloud"])));
}

#[test]
fn mine_keeps_only_rows_its_logins_hold() {
    let mine = View::Mine(vec!["alice".to_owned()]);
    let held = |login: &str| Judged {
        standing: Standing::Held,
        owners: vec![Owner::Known {
            login: login.to_owned(),
        }],
    };
    assert_eq!(place(&mine, &held("alice")), Section::Queue);
    assert_eq!(place(&mine, &held("bob")), Section::Apart);
    assert_eq!(
        place(
            &mine,
            &Judged {
                standing: Standing::Owed,
                owners: vec![Owner::None]
            }
        ),
        Section::Apart
    );
    assert_eq!(place(&View::Every, &held("bob")), Section::Queue);
}

// ------------------------------------------------------------- untracked

const PULLS: &str = "/api/v1/repos/products/SLFO/pulls";

fn open_pull(number: u64, draft: bool, requested: &[&str]) -> Value {
    let reviewers: Vec<Value> = requested.iter().map(|l| json!({"login": l})).collect();
    json!({"number": number, "state": "open", "draft": draft,
           "requested_reviewers": reviewers})
}

/// Listing page `page` of `last`, with the headers the capture shows; its
/// `Link` URLs name `link_base`, so a client following them goes there.
async fn mount_listing_linking(
    server: &MockServer,
    link_base: &str,
    page: u32,
    last: u32,
    pulls: Value,
    total: u64,
) {
    mount_listing_of(server, PULLS, link_base, page, last, pulls, total).await;
}

/// [`mount_listing_linking`] of the repository whose pull requests are at
/// `at`.
async fn mount_listing_of(
    server: &MockServer,
    at: &str,
    link_base: &str,
    page: u32,
    last: u32,
    pulls: Value,
    total: u64,
) {
    // As Gitea links: next and last while a later page exists, first and prev
    // past the first page, and no `Link` header for a single page.
    let link = |p: u32| format!("<{link_base}{at}?limit=50&page={p}&sort=oldest&state=open>");
    let mut links = Vec::new();
    if page < last {
        links.push(format!("{}; rel=\"next\"", link(page + 1)));
        links.push(format!("{}; rel=\"last\"", link(last)));
    }
    if page > 1 {
        links.push(format!("{}; rel=\"first\"", link(1)));
        links.push(format!("{}; rel=\"prev\"", link(page.min(last) - 1)));
    }
    let mut response = ok(pulls).insert_header("X-Total-Count", total.to_string().as_str());
    if !links.is_empty() {
        response = response.insert_header("Link", links.join(",").as_str());
    }
    Mock::given(method("GET"))
        .and(path(at))
        .and(query_param("state", "open"))
        .and(query_param("sort", "oldest"))
        .and(query_param("page", page.to_string()))
        .respond_with(response)
        .mount(server)
        .await;
}

async fn mount_listing(server: &MockServer, page: u32, last: u32, pulls: Value, total: u64) {
    mount_listing_linking(server, &server.uri(), page, last, pulls, total).await;
}

fn untracked_session(server: &MockServer) -> (Session, Buffer) {
    let (mut session, buf) = session_at(server);
    session.config.gitea_pulls_repo = "products/SLFO".to_owned();
    (session, buf)
}

/// TeReGen lists 7; the repository has 7, 12 (requests qam-sle), 13 (a draft
/// requesting qam-sle) and 14 (requests only qam-openqa).
async fn untracked_server(gate_12: &str) -> MockServer {
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row(7)])).await;
    mount_slfo(&server, 7, "open", review("REQUEST_REVIEW"), json!([])).await;
    mount_slfo(&server, 12, "open", review(gate_12), json!([])).await;
    mount_listing(
        &server,
        1,
        1,
        json!([
            open_pull(14, false, &["qam-openqa-review"]),
            open_pull(13, true, &["qam-sle-review"]),
            open_pull(12, false, &["qam-openqa-review", "qam-sle-review"]),
            open_pull(7, false, &["qam-sle-review"])
        ]),
        4,
    )
    .await;
    server
}

/// The untracked pull request is listed apart with its live cells; the
/// tracked one is read once, as the shown row, and the draft and the one for
/// another group are not read.
#[tokio::test]
async fn an_untracked_pull_request_is_listed_and_read() {
    let server = untracked_server("REQUEST_REVIEW").await;
    let (mut session, buf) = untracked_session(&server);
    run(&mut session, &["--live"]).await.unwrap();
    let out = buf.contents();
    assert!(
        out.contains(
            "\nuntracked list: 4 of 4 open pull requests in products/SLFO listed; 1 request \
             the review of qam-sle and are not in TeReGen's testing list; 1 read live, 0 not \
             read; drafts are not part of the list (1 skipped)\n"
        ),
        "{out}"
    );
    let untracked = section(
        &out,
        "Untracked: open pull requests requesting the review of qam-sle that are not in \
         TeReGen's testing list (1):\n",
    );
    let row = line_with(&untracked, "/products/SLFO/pulls/12");
    assert!(row.contains("owner=- gate=owed"), "{out}");
    assert!(!untracked.contains("/pulls/7"), "{out}");
    let seen = paths(&server).await;
    assert_eq!(
        seen.iter()
            .filter(|p| *p == "/api/v1/repos/products/SLFO/pulls/7")
            .count(),
        1,
        "the tracked pull request is read once, as a shown row: {seen:?}"
    );
    for absent in ["/pulls/13", "/pulls/14"] {
        assert!(
            seen.iter().all(|p| !p.ends_with(absent)),
            "{absent}: {seen:?}"
        );
    }
}

/// An untracked pull request whose verdict was given is dropped and counted.
#[tokio::test]
async fn an_untracked_pull_request_with_a_given_verdict_is_dropped() {
    let server = untracked_server("APPROVED").await;
    let (mut session, buf) = untracked_session(&server);
    run(&mut session, &["--live"]).await.unwrap();
    let out = buf.contents();
    assert!(
        out.contains("(1 skipped); 1 dropped whose verdict is no longer owed\n"),
        "{out}"
    );
    assert!(!out.contains("Untracked:"), "{out}");
}

/// `--json` carries the untracked list as one object with its rows.
#[tokio::test]
async fn json_carries_the_untracked_list() {
    let server = untracked_server("REQUEST_REVIEW").await;
    let (mut session, buf) = untracked_session(&server);
    run(&mut session, &["--live", "--json"]).await.unwrap();
    let doc: Value = serde_json::from_str(&buf.contents()).unwrap();
    let untracked = &doc["untracked"];
    assert_eq!(untracked["status"], "complete");
    assert_eq!(untracked["open_read"], 4);
    assert_eq!(untracked["open_total"], 4);
    assert_eq!(untracked["candidates"], 1);
    assert_eq!(untracked["drafts"], 1);
    assert_eq!(untracked["rows"][0]["number"], 12);
    assert_eq!(untracked["rows"][0]["live"]["gate"], "owed");
}

/// A pull request TeReGen tracks under a row `--limit` hides is kept out of
/// the untracked list by the testing list alone.
#[tokio::test]
async fn a_hidden_tracked_row_keeps_its_pull_request_out_of_the_untracked_list() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row(7), slfo_row(8)])).await;
    for n in [7, 8] {
        mount_slfo(&server, n, "open", review("REQUEST_REVIEW"), json!([])).await;
    }
    mount_listing(
        &server,
        1,
        1,
        json!([
            open_pull(8, false, &["qam-sle-review"]),
            open_pull(7, false, &["qam-sle-review"])
        ]),
        2,
    )
    .await;
    let (mut session, buf) = untracked_session(&server);
    run(&mut session, &["--live", "--limit", "1"])
        .await
        .unwrap();
    let out = buf.contents();
    assert!(out.contains("SUSE:SLFO:1.2:7 "), "{out}");
    assert!(!out.contains("SUSE:SLFO:1.2:8 "), "{out}");
    assert!(
        out.contains(
            "\nuntracked list: 2 of 2 open pull requests in products/SLFO listed; 0 request \
             the review of qam-sle and are not in TeReGen's testing list;"
        ),
        "{out}"
    );
    assert!(!out.contains("Untracked:"), "{out}");
    assert!(!out.contains("/pulls/8"), "{out}");

    let (mut session, buf) = untracked_session(&server);
    run(&mut session, &["--live", "--limit", "1", "--json"])
        .await
        .unwrap();
    let doc: Value = serde_json::from_str(&buf.contents()).unwrap();
    assert_eq!(doc["untracked"]["candidates"], 0, "{doc}");
    assert_eq!(doc["untracked"]["rows"], json!([]), "{doc}");
}

/// Two pages are followed by their `Link` header; the next page is asked
/// for by number, never at the URL the header names (another server here).
#[tokio::test]
async fn the_listing_follows_the_next_page() {
    let server = MockServer::start().await;
    let elsewhere = MockServer::start().await;
    mount_queue(&server, json!([])).await;
    mount_slfo(&server, 12, "open", review("REQUEST_REVIEW"), json!([])).await;
    for (page, pull) in [
        (1, open_pull(13, false, &["reviewer-a"])),
        (2, open_pull(12, false, &["qam-sle-review"])),
    ] {
        mount_listing_linking(&server, &elsewhere.uri(), page, 2, json!([pull]), 2).await;
    }
    let (mut session, buf) = untracked_session(&server);
    run(&mut session, &["--live"]).await.unwrap();
    let out = buf.contents();
    assert!(
        out.contains("untracked list: 2 of 2 open pull requests"),
        "{out}"
    );
    assert!(out.contains("/products/SLFO/pulls/12 owner=-"), "{out}");
    assert!(elsewhere.received_requests().await.unwrap().is_empty());
}

/// A page without a `Link` header may not be the last: the list says it is
/// partial, up front.
#[tokio::test]
async fn a_listing_without_link_headers_is_partial() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([])).await;
    Mock::given(method("GET"))
        .and(path(PULLS))
        .respond_with(ok(json!([open_pull(13, false, &["reviewer-a"])])))
        .mount(&server)
        .await;
    let (mut session, buf) = untracked_session(&server);
    run(&mut session, &["--live"]).await.unwrap();
    let out = buf.contents();
    assert!(
        out.contains(
            "untracked list PARTIAL (Gitea sent no Link header and no count, so more pages may \
             exist): 1 of ?"
        ),
        "{out}"
    );
}

/// A failed listing is unknown, not empty, and fails the call after the
/// listing.
#[tokio::test]
async fn a_failed_listing_fails_the_call() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row(7)])).await;
    mount_slfo(&server, 7, "open", review("REQUEST_REVIEW"), json!([])).await;
    get(&server, PULLS, ResponseTemplate::new(502)).await;
    let (mut session, buf) = untracked_session(&server);
    let err = run(&mut session, &["--live"]).await.unwrap_err();
    let out = buf.contents();
    assert!(
        out.contains("the untracked list could not be read: ")
            && out.contains("; it is unknown, not empty\n"),
        "{out}"
    );
    assert!(out.contains("Update queue (1):"), "{out}");
    assert!(
        matches!(&err, CommandError::Other(m) if m.starts_with("the untracked list could not \
            be read: ")),
        "{err:?}"
    );
}

/// A repository is set but no token: nothing is listed and the call fails.
#[tokio::test]
async fn a_repository_without_a_token_fails() {
    let server = untracked_server("REQUEST_REVIEW").await;
    let (mut session, buf) = untracked_session(&server);
    session.config.gitea_token = String::new();
    run(&mut session, &["--live"]).await.unwrap_err();
    assert!(
        buf.contents()
            .contains("the untracked list could not be read: no [gitea] token is set"),
        "{}",
        buf.contents()
    );
    assert!(paths(&server).await.iter().all(|p| p != PULLS));
}

/// Page 2's arrival cancels: the list is not read, and a row failure
/// collected before it outranks the cancel.
#[tokio::test]
async fn a_cancel_between_pages_stops_the_listing() {
    for with_failure in [false, true] {
        let server = MockServer::start().await;
        let rows = if with_failure {
            json!([{"priority": 1, "status": "testing", "kind": "SLFO"}])
        } else {
            json!([])
        };
        mount_queue(&server, rows).await;
        let (mut session, buf) = untracked_session(&server);
        let token = tokio_util::sync::CancellationToken::new();
        session.set_cancel_token(token.clone());
        Mock::given(method("GET"))
            .and(path(PULLS))
            .and(query_param("page", "2"))
            .respond_with(CancelOnRequest { token })
            .mount(&server)
            .await;
        mount_listing(
            &server,
            1,
            2,
            json!([open_pull(13, false, &["reviewer-a"])]),
            2,
        )
        .await;
        let err = run(&mut session, &["--live"]).await.unwrap_err();
        let out = buf.contents();
        assert!(
            out.contains(
                "the untracked list was cancelled after listing 1 open pull requests and \
                 reading 0 of 0 candidates; it is unknown, not complete"
            ),
            "{out}"
        );
        if with_failure {
            assert!(matches!(&err, CommandError::Other(_)), "{err:?}");
        } else {
            assert!(matches!(&err, CommandError::Cancelled(_)), "{err:?}");
        }
    }
}

/// One OBS row 11, its comments answering 500, and a listing whose page 2
/// cancels the session.
async fn untracked_cancel_after_shown_rows() -> (MockServer, Session, Buffer) {
    let server = MockServer::start().await;
    mount_queue(&server, json!([obs_row(11, &["qam-sle"])])).await;
    mount_obs(&server, 11, "review", OPEN, 500).await;
    let (mut session, buf) = untracked_session(&server);
    let token = tokio_util::sync::CancellationToken::new();
    session.set_cancel_token(token.clone());
    Mock::given(method("GET"))
        .and(path(PULLS))
        .and(query_param("page", "2"))
        .respond_with(CancelOnRequest { token })
        .mount(&server)
        .await;
    mount_listing(
        &server,
        1,
        2,
        json!([open_pull(13, false, &["qam-sle-review"])]),
        2,
    )
    .await;
    (server, session, buf)
}

/// A cancel in the untracked list after every shown row was read starts no
/// `-F` read, stays a cancel, and names the untracked list, not the rows.
#[tokio::test]
#[serial_test::serial(osc_config_env)]
async fn a_cancel_in_the_untracked_list_starts_no_field_read() {
    let (server, mut session, buf) = untracked_cancel_after_shown_rows().await;
    let dir = tempfile::TempDir::new().unwrap();
    let _guard = NoOscrc::set_to(&write_oscrc(dir.path(), &server));
    let err = run(&mut session, &["--live", "-F", "Comments"])
        .await
        .unwrap_err();
    let out = buf.contents();
    assert!(
        !paths(&server)
            .await
            .contains(&"/comments/request/11".to_owned()),
        "{out}"
    );
    assert!(
        matches!(&err, CommandError::Cancelled(m)
            if m == "untracked list cancelled after listing 1 open pull requests and \
                     reading 0 of 0 candidates"),
        "{err:?}"
    );
    assert_eq!(
        out.lines().next(),
        Some("live: read 1 of 1 shown row: 1 owed, 0 held, 0 given, 0 not concluded, 0 failed"),
        "{out}"
    );
}

/// `--json`'s `summary.cancelled` is the shown-row read's alone.
#[tokio::test]
#[serial_test::serial(osc_config_env)]
async fn a_cancel_in_the_untracked_list_leaves_the_json_summary_uncancelled() {
    let (server, mut session, buf) = untracked_cancel_after_shown_rows().await;
    let dir = tempfile::TempDir::new().unwrap();
    let _guard = NoOscrc::set_to(&write_oscrc(dir.path(), &server));
    let err = run(&mut session, &["--live", "--json"]).await.unwrap_err();
    assert!(matches!(&err, CommandError::Cancelled(_)), "{err:?}");
    let doc: Value = serde_json::from_str(&buf.contents()).unwrap();
    assert_eq!(doc["summary"]["read"], 1, "{doc}");
    assert_eq!(doc["summary"]["cancelled"], false, "{doc}");
    assert_eq!(doc["untracked"]["status"], "cancelled", "{doc}");
}

/// The pages hold fewer pull requests than Gitea counts: the list is partial.
#[tokio::test]
async fn a_listing_short_of_its_total_is_partial() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([])).await;
    mount_listing(
        &server,
        1,
        1,
        json!([open_pull(13, false, &["reviewer-a"])]),
        5,
    )
    .await;
    let (mut session, buf) = untracked_session(&server);
    run(&mut session, &["--live"]).await.unwrap();
    let out = buf.contents();
    assert!(
        out.contains(
            "untracked list PARTIAL (Gitea counts 5 open pull requests but its pages held 1): \
             1 of 5"
        ),
        "{out}"
    );
}

/// A pull request listed on two pages means the pages moved: partial.
#[tokio::test]
async fn a_pull_request_listed_twice_is_partial() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([])).await;
    for page in [1, 2] {
        mount_listing(
            &server,
            page,
            2,
            json!([open_pull(13, false, &["reviewer-a"])]),
            1,
        )
        .await;
    }
    let (mut session, buf) = untracked_session(&server);
    run(&mut session, &["--live"]).await.unwrap();
    let out = buf.contents();
    assert!(
        out.contains(
            "untracked list PARTIAL (1 pull request(s) listed twice, so the pages moved while \
             read): 1 of 1"
        ),
        "{out}"
    );
}

/// TeReGen's second answer without an `updates` array leaves nothing to
/// compare with: the list is unknown and the call fails.
#[tokio::test]
async fn a_malformed_testing_list_fails_the_untracked_list() {
    for body in [json!({"other": 1}), json!({"updates": {"rows": []}})] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/updates"))
            .and(query_param("unassigned", "1"))
            .respond_with(ok(json!({"updates": []})))
            .mount(&server)
            .await;
        get(&server, "/updates", ok(body.clone())).await;
        mount_listing(
            &server,
            1,
            1,
            json!([open_pull(12, false, &["qam-sle-review"])]),
            1,
        )
        .await;
        let (mut session, buf) = untracked_session(&server);
        let err = run(&mut session, &["--live"]).await.unwrap_err();
        assert!(
            buf.contents().contains(
                "the untracked list could not be read: TeReGen's testing list came without an \
                 updates array; it is unknown, not empty"
            ),
            "{body}: {}",
            buf.contents()
        );
        assert!(matches!(err, CommandError::Other(_)), "{err:?}");
        assert!(paths(&server).await.iter().all(|p| p != PULLS), "{body}");
    }
}

/// `-G qam-cloud`: a pull request requesting qam-cloud is a candidate, the
/// login compares ignoring case, and TeReGen's testing list is asked for every
/// group, not narrowed to `-G`.
#[tokio::test]
async fn g_picks_the_group_and_the_testing_list_is_not_narrowed() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([])).await;
    let reviews = json!([review_by(4, "qam-cloud", "REQUEST_REVIEW")]);
    mount_slfo(&server, 12, "open", reviews, json!([])).await;
    mount_listing(
        &server,
        1,
        1,
        json!([
            open_pull(12, false, &["QAM-Cloud-Review"]),
            open_pull(11, false, &["qam-sle-review"])
        ]),
        2,
    )
    .await;
    let (mut session, buf) = untracked_session(&server);
    run(&mut session, &["--live", "-G", "qam-cloud"])
        .await
        .unwrap();
    let out = buf.contents();
    assert!(
        out.contains("1 request the review of qam-cloud and are not in TeReGen's testing list"),
        "{out}"
    );
    assert!(
        out.contains("/products/SLFO/pulls/12 owner=- gate=owed"),
        "{out}"
    );
    let queries: Vec<Vec<(String, String)>> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/updates")
        .map(|r| {
            r.url
                .query_pairs()
                .map(|(k, v)| (k.into(), v.into()))
                .collect()
        })
        .collect();
    let testing = queries
        .iter()
        .find(|q| !q.iter().any(|(k, _)| k == "unassigned"))
        .expect("the testing list was asked for");
    assert!(
        testing.iter().all(|(k, _)| k != "review_group"),
        "{testing:?}"
    );
    assert!(
        queries
            .iter()
            .any(|q| q.contains(&("review_group".to_owned(), "qam-cloud".to_owned()))),
        "{queries:?}"
    );
}

/// The SLFO queue's list alone.
async fn find_slfo(session: &mut Session, limits: untracked::Limits) -> untracked::Found {
    untracked::find(session, vec![(Queue::Slfo, HashSet::new())], &[], limits)
        .await
        .remove(0)
}

fn limits(pages: u32, kept: usize, reads: usize, budget_ms: u64) -> untracked::Limits {
    untracked::Limits {
        pages,
        kept,
        reads,
        budget: std::time::Duration::from_millis(budget_ms),
        batch: 1,
    }
}

/// A given verdict does not use up a kept slot: with room for one kept row,
/// the approved newest is read, then the owed next one, then reading stops
/// and the rest is counted as not read.
#[tokio::test]
async fn reading_stops_at_the_kept_cap_and_counts_the_rest() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([])).await;
    mount_slfo(&server, 13, "open", review("APPROVED"), json!([])).await;
    mount_slfo(&server, 12, "open", review("REQUEST_REVIEW"), json!([])).await;
    mount_slfo(&server, 11, "open", review("REQUEST_REVIEW"), json!([])).await;
    let pulls: Vec<Value> = [11, 12, 13]
        .iter()
        .map(|n| open_pull(*n, false, &["qam-sle-review"]))
        .collect();
    mount_listing(&server, 1, 1, json!(pulls), 3).await;
    let (mut session, _buf) = untracked_session(&server);
    let found = find_slfo(&mut session, limits(30, 1, 10, 10_000)).await;
    let read: Vec<u64> = found.reads.iter().map(|c| c.number).collect();
    assert_eq!(read, [13, 12]);
    assert_eq!(found.summary.not_read, 1);
    assert_eq!(found.summary.status, untracked::Status::Partial);
    assert_eq!(
        found.summary.reason.as_deref(),
        Some("1 candidate(s) not read past 1 kept or 10 read")
    );
    let found = find_slfo(&mut session, limits(30, 10, 2, 10_000)).await;
    assert_eq!(found.reads.len(), 2);
    assert_eq!(found.summary.not_read, 1);
}

/// The page cap, the budget and an unreadable entry each end the listing,
/// the first as partial, the others as failed.
#[tokio::test]
async fn the_listing_stops_at_its_cap_budget_and_unreadable_entries() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([])).await;
    for page in 1..=3 {
        mount_listing(&server, page, 9, json!([]), 0).await;
    }
    let (mut session, _buf) = untracked_session(&server);
    let found = find_slfo(&mut session, limits(2, 10, 10, 10_000)).await;
    assert_eq!(found.summary.status, untracked::Status::Partial);
    assert_eq!(
        found.summary.reason.as_deref(),
        Some("stopped at the cap of 2 pages")
    );

    let slow = MockServer::start().await;
    mount_queue(&slow, json!([])).await;
    Mock::given(method("GET"))
        .and(path(PULLS))
        .respond_with(ok(json!([])).set_delay(std::time::Duration::from_secs(5)))
        .mount(&slow)
        .await;
    let (mut session, _buf) = untracked_session(&slow);
    let found = find_slfo(&mut session, limits(30, 10, 10, 300)).await;
    assert_eq!(found.summary.status, untracked::Status::Failed);
    assert_eq!(
        found.summary.reason.as_deref(),
        Some("no full listing within 300ms")
    );

    let broken = MockServer::start().await;
    mount_queue(&broken, json!([])).await;
    mount_listing(
        &broken,
        1,
        1,
        json!([{"state": "open", "draft": false, "requested_reviewers": []}]),
        1,
    )
    .await;
    let (mut session, _buf) = untracked_session(&broken);
    let found = find_slfo(&mut session, limits(30, 10, 10, 10_000)).await;
    assert_eq!(found.summary.status, untracked::Status::Failed);
    assert_eq!(
        found.summary.reason.as_deref(),
        Some("1 listed pull request(s) could not be read, first: entry 0 has no number")
    );
}

// ----------------------------------------------- several -G groups, guards

/// `-G` is a union: with two groups, an OBS row listed for one of them is
/// judged on that one, so its owed review keeps it in the queue.
#[tokio::test]
#[serial_test::serial(osc_config_env)]
async fn two_g_groups_judge_an_obs_row_on_the_group_it_lists() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([obs_row(11, &["qam-sle"])])).await;
    mount_obs(&server, 11, "review", OPEN, 200).await;
    let (out, result, _) = run_obs(&server, &["--live", "-G", "qam-sle", "-G", "qam-cloud"]).await;
    result.unwrap();
    let queue = section(&out, "Update queue (1):\n");
    assert!(
        line_with(&queue, "SUSE:Maintenance:1:11").contains("gate=new"),
        "{out}"
    );
}

/// With two `-G` groups an approved Gitea row listed for one of them is
/// read for that group alone and dropped as approved.
#[tokio::test]
async fn two_g_groups_drop_an_approved_gitea_row_listed_for_one() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row_for(8, &["qam-sle"])])).await;
    mount_slfo(&server, 8, "open", review("APPROVED"), json!([])).await;
    let (mut session, buf) = session_at(&server);
    run(
        &mut session,
        &["--live", "-G", "qam-sle", "-G", "qam-cloud"],
    )
    .await
    .unwrap();
    let out = buf.contents();
    assert!(
        out.contains("\ndropped 1 row whose verdict is no longer owed: 1 approved;"),
        "{out}"
    );
}

/// `-G` naming only automation groups judges no row: `--live` refuses before
/// any request.
#[tokio::test]
async fn live_refuses_g_with_only_automation_groups() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row(7)])).await;
    let (mut session, buf) = session_at(&server);
    let err = run(
        &mut session,
        &["--live", "-G", "qam-openqa-review", "-G", "qam-auto"],
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&err, CommandError::Other(m) if m.contains("-G names an automation group")),
        "{err:?}"
    );
    assert!(buf.contents().is_empty(), "{}", buf.contents());
    assert!(paths(&server).await.is_empty());
}

/// A `-G` naming a tester group and an automation group is refused before
/// any request: a row listed only for the automation group has no group to
/// be judged on.
#[tokio::test]
async fn live_refuses_g_naming_any_automation_group() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row_for(8, &["qam-openqa"])])).await;
    mount_slfo(&server, 8, "open", review("REQUEST_REVIEW"), json!([])).await;
    let (mut session, buf) = session_at(&server);
    let err = run(
        &mut session,
        &["--live", "-G", "qam-sle", "-G", "qam-openqa"],
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&err, CommandError::Other(m) if m.contains("-G names an automation group")),
        "{err:?}"
    );
    assert!(buf.contents().is_empty(), "{}", buf.contents());
    assert!(paths(&server).await.is_empty());
}

/// The refusal comes before `--mine` asks Gitea who the token belongs to.
#[tokio::test]
#[serial_test::serial(osc_config_env)]
async fn live_refuses_an_automation_g_before_mine_asks_gitea() {
    let _guard = NoOscrc::set();
    let server = MockServer::start().await;
    get(&server, "/api/v1/user", ok(json!({"login": "alice"}))).await;
    mount_queue(&server, json!([slfo_row(7)])).await;
    let (mut session, buf) = session_at(&server);
    let err = run(&mut session, &["--live", "--mine", "-G", "qam-openqa"])
        .await
        .unwrap_err();
    assert!(
        matches!(&err, CommandError::Other(m) if m.contains("-G names an automation group")),
        "{err:?}"
    );
    assert!(buf.contents().is_empty(), "{}", buf.contents());
    assert!(paths(&server).await.is_empty());
}

/// An empty `-G` value names no group: `--live -G ""` judges rows as plain
/// `--live` does.
#[tokio::test]
async fn an_empty_g_value_is_ignored() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row(7)])).await;
    mount_slfo(&server, 7, "open", review("REQUEST_REVIEW"), json!([])).await;
    let (mut session, buf) = session_at(&server);
    run(&mut session, &["--live", "-G", ""]).await.unwrap();
    let out = buf.contents();
    let queue = section(&out, "Update queue (1):\n");
    assert!(
        line_with(&queue, "SUSE:SLFO:1.2:7").contains("gate=owed"),
        "{out}"
    );
}

/// A failed template status on an approved row is a failed read: the row is
/// listed with the failures, never dropped, and the call fails.
#[tokio::test]
async fn a_failed_template_status_keeps_an_approved_row_and_fails() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row(8)])).await;
    get(
        &server,
        &format!("/reports/{}/status", slfo(8)),
        ResponseTemplate::new(500),
    )
    .await;
    mount_slfo(&server, 8, "open", review("APPROVED"), json!([])).await;
    let (mut session, buf) = session_at(&server);
    let err = run(&mut session, &["--live"]).await.unwrap_err();
    let out = buf.contents();
    assert!(
        out.contains("\ndropped 0 rows whose verdict is no longer owed\n"),
        "{out}"
    );
    let failed = section(&out, "Live read failed (1):\n");
    assert!(failed.contains("SUSE:SLFO:1.2:8"), "{out}");
    assert!(out.contains("  SUSE:SLFO:1.2:8: teregen: "), "{out}");
    assert!(
        matches!(&err, CommandError::Other(m) if m.starts_with("the live read failed for 1 \
            shown row: SUSE:SLFO:1.2:8;")),
        "{err:?}"
    );
}

/// A held row in `--json` is under `held`, not among the rows.
#[tokio::test]
async fn json_lists_a_held_row_under_held() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row(7)])).await;
    mount_slfo(
        &server,
        7,
        "open",
        review("REQUEST_REVIEW"),
        assigned_to("bob"),
    )
    .await;
    let (mut session, buf) = session_at(&server);
    run(&mut session, &["--live", "--json"]).await.unwrap();
    let doc: Value = serde_json::from_str(&buf.contents()).unwrap();
    assert_eq!(doc["rows"], json!([]));
    assert_eq!(doc["held"][0]["id"], slfo(7));
    assert_eq!(doc["held"][0]["live"]["owner"], "bob");
    assert_eq!(
        doc["held"][0]["live"]["standing"],
        json!({"status": "held"})
    );
}

/// A login carrying an escape sequence and a bidi override in the assignment
/// marker reaches neither the text nor the JSON.
#[tokio::test]
async fn control_characters_in_an_owner_reach_neither_text_nor_json() {
    let login = "bob\u{1b}[31m\u{202e}x";
    for argv in [&["--live"][..], &["--live", "--json"]] {
        let server = MockServer::start().await;
        mount_queue(&server, json!([slfo_row(7)])).await;
        mount_slfo(
            &server,
            7,
            "open",
            review("REQUEST_REVIEW"),
            assigned_to(login),
        )
        .await;
        let (mut session, buf) = session_at(&server);
        run(&mut session, argv).await.unwrap();
        let out = buf.contents();
        for bad in ['\u{1b}', '\u{202e}'] {
            assert!(!out.contains(bad), "{argv:?}: {out:?}");
        }
        if argv.len() == 2 {
            let doc: Value = serde_json::from_str(&out).unwrap();
            let owner = doc["held"][0]["live"]["owner"].as_str().unwrap();
            assert!(
                !owner.contains('\u{1b}') && !owner.contains('\u{202e}'),
                "{owner:?}"
            );
            let login = doc["held"][0]["live"]["review"]["reviews"]["value"][0]["owner"]["login"]
                .as_str()
                .unwrap();
            assert!(
                !login.contains('\u{1b}') && !login.contains('\u{202e}'),
                "{login:?}"
            );
        } else {
            assert!(out.contains("owner=bob"), "{out}");
        }
    }
}

// ------------------------------------------------------- with --embargoed

/// A dashboard answering `answer` to the incident list, and a session whose
/// TeReGen, Gitea and OBS are `server` and whose dashboard is that one.
async fn with_dashboard(
    server: &MockServer,
    answer: ResponseTemplate,
) -> (MockServer, Session, Buffer) {
    let dashboard = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/incidents"))
        .respond_with(answer)
        .mount(&dashboard)
        .await;
    let (mut session, buf) = session_at(server);
    session.config.qem_dashboard_api = format!("{}/api", dashboard.uri());
    (dashboard, session, buf)
}

fn slfo_row_with_package(n: u64) -> Value {
    let mut row = slfo_row(n);
    row["srcrpms"] = json!(["demo"]);
    row
}

/// A dashboard that cannot be read fails `--live --embargoed` after the
/// listing, in text and in JSON, as it fails the plain listing.
#[tokio::test]
async fn an_unread_dashboard_fails_the_live_call() {
    let mut text_error = None;
    for json_out in [false, true] {
        let server = MockServer::start().await;
        mount_queue(&server, json!([slfo_row(7)])).await;
        mount_slfo(&server, 7, "open", review("REQUEST_REVIEW"), json!([])).await;
        let (_dashboard, mut session, buf) =
            with_dashboard(&server, ResponseTemplate::new(500)).await;
        let argv: &[&str] = if json_out {
            &["--live", "--embargoed", "all", "--json"]
        } else {
            &["--live", "--embargoed", "all"]
        };
        let err = run(&mut session, argv).await.unwrap_err();
        let CommandError::Other(message) = err else {
            panic!("{json_out}: {err:?}");
        };
        let out = buf.contents();
        if json_out {
            let doc: Value = serde_json::from_str(&out).expect("one JSON document");
            assert_eq!(doc["rows"][0]["qem_embargoed"], "unknown", "{out}");
            assert_eq!(Some(message), text_error.take());
        } else {
            let failure = out
                .lines()
                .next()
                .and_then(|l| {
                    l.strip_prefix(
                        "warning: every embargo state below is unknown: the QEM Dashboard \
                         could not be read (",
                    )
                })
                .and_then(|l| l.strip_suffix(')'))
                .unwrap_or_else(|| panic!("{out}"));
            assert_eq!(
                message,
                format!("embargo state unknown: the QEM Dashboard could not be read ({failure})")
            );
            assert!(out.contains("\nUpdate queue (1):\n"), "{out}");
            text_error = Some(message);
        }
    }
}

/// A filter that leaves no row over an unread dashboard prints the empty live
/// listing and still fails: the blank result is not an answer.
#[tokio::test]
async fn an_unread_dashboard_that_empties_the_filter_still_fails() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row(7)])).await;
    let (_dashboard, mut session, buf) = with_dashboard(&server, ResponseTemplate::new(500)).await;
    let err = run(&mut session, &["--live", "--embargoed", "yes"])
        .await
        .unwrap_err();
    assert!(
        matches!(&err, CommandError::Other(m)
            if m.starts_with("embargo state unknown: the QEM Dashboard could not be read (")),
        "{err:?}"
    );
    let out = buf.contents();
    assert!(
        out.contains(
            "\nthe untracked list was not read: no [gitea] pulls_repo is set; set it to list \
             the open pull requests TeReGen has not ingested\nNo updates in the queue match \
             --embargoed yes\n"
        ),
        "{out}"
    );
}

/// The dashboard failure is read first, so it is named ahead of a live read
/// failure.
#[tokio::test]
async fn an_unread_dashboard_is_named_ahead_of_a_live_failure() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row(10)])).await;
    mount_slfo(&server, 10, "open", Value::Null, json!([])).await;
    let (_dashboard, mut session, _buf) = with_dashboard(&server, ResponseTemplate::new(500)).await;
    let err = run(&mut session, &["--live", "--embargoed", "all"])
        .await
        .unwrap_err();
    assert!(
        matches!(&err, CommandError::Other(m)
            if m.starts_with("embargo state unknown: the QEM Dashboard could not be read (")
                && m.contains("); the live read failed for 1 shown row: SUSE:SLFO:1.2:10;")),
        "{err:?}"
    );
}

/// The unread dashboard is a failure collected before the live reads, so it
/// outranks a cancel during them.
#[tokio::test]
async fn an_unread_dashboard_outranks_a_cancel() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row(7)])).await;
    let (_dashboard, mut session, _buf) = with_dashboard(&server, ResponseTemplate::new(500)).await;
    mount_cancel(&server, &mut session).await;
    let err = run(&mut session, &["--live", "--embargoed", "all"])
        .await
        .unwrap_err();
    assert!(
        matches!(&err, CommandError::Other(m)
            if m.starts_with("embargo state unknown: the QEM Dashboard could not be read (")
                && m.ends_with("; cancelled after reading 0 of 1 shown row")),
        "{err:?}"
    );
}

/// The default layout shows the embargo state exactly when the plain listing
/// does: with `--embargoed`, not without.
#[tokio::test]
async fn the_live_layout_shows_the_embargo_state_when_asked() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row(7)])).await;
    mount_slfo(&server, 7, "open", review("REQUEST_REVIEW"), json!([])).await;
    let (_dashboard, mut session, buf) = with_dashboard(&server, ok(json!([]))).await;
    run(&mut session, &["--live", "--embargoed", "all"])
        .await
        .unwrap();
    let out = buf.contents();
    let row = line_with(&out, "SUSE:SLFO:1.2:7");
    assert!(
        row.contains(
            " assignee=unassigned embargoed=unknown (the QEM Dashboard lists no incident for \
             it) owner=- gate=owed"
        ),
        "{out}"
    );
    let (mut session, buf) = session_at(&server);
    run(&mut session, &["--live"]).await.unwrap();
    assert!(!buf.contents().contains("embargoed="), "{}", buf.contents());
}

/// A filter that leaves no row prints the live empty listing: the message and
/// the untracked line in text, the live document in JSON.
#[tokio::test]
async fn an_embargo_filter_leaving_no_row_prints_the_live_empty_listing() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row(7)])).await;
    let (_dashboard, mut session, buf) = with_dashboard(&server, ok(json!([]))).await;
    run(&mut session, &["--live", "--embargoed", "yes"])
        .await
        .unwrap();
    assert_eq!(
        buf.contents(),
        "live: read 0 of 0 shown rows: 0 owed, 0 held, 0 given, 0 not concluded, 0 failed\n\
         dropped 0 rows whose verdict is no longer owed\n\
         the untracked list was not read: no [gitea] pulls_repo is set; set it to list the \
         open pull requests TeReGen has not ingested\n\
         No updates in the queue match --embargoed yes\n"
    );
    let (_dashboard, mut session, buf) = with_dashboard(&server, ok(json!([]))).await;
    run(&mut session, &["--live", "--embargoed", "yes", "--json"])
        .await
        .unwrap();
    let doc: Value = serde_json::from_str(&buf.contents()).expect("one JSON document");
    assert_eq!(doc["summary"]["shown"], 0);
    assert_eq!(doc["rows"], json!([]));
    assert_eq!(doc["untracked"]["status"], "not_read");
}

/// The embargo filter runs before the live reads: a row it drops costs no
/// Gitea or TeReGen read.
#[tokio::test]
async fn a_row_the_embargo_filter_drops_is_not_read() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row(7), slfo_row_with_package(8)])).await;
    mount_slfo(&server, 7, "open", review("REQUEST_REVIEW"), json!([])).await;
    mount_slfo(&server, 8, "open", review("REQUEST_REVIEW"), json!([])).await;
    let not_embargoed = json!([crate::commands::testkit::qem::incident(
        8,
        "products/SLFO",
        "git",
        Some(json!(false))
    )]);
    let (_dashboard, mut session, buf) = with_dashboard(&server, ok(not_embargoed)).await;
    run(&mut session, &["--live", "--embargoed", "no"])
        .await
        .unwrap();
    let out = buf.contents();
    assert!(out.contains("live: read 1 of 1 shown row: "), "{out}");
    let seen = paths(&server).await;
    assert!(
        seen.iter()
            .all(|p| !p.ends_with("/pulls/7") && !p.contains("SLFO:1.2:7")),
        "{seen:?}"
    );
}

// ------------------------------------------- untracked list with --embargoed

/// A SHA-256 commit id, as a Gitea with SHA-256 repositories sends it.
const HEAD64: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// The untracked server with a dashboard answering an empty incident list.
async fn untracked_with_dashboard() -> (MockServer, MockServer, Session, Buffer) {
    let server = untracked_server("REQUEST_REVIEW").await;
    let (dashboard, mut session, buf) = with_dashboard(&server, ok(json!([]))).await;
    session.config.gitea_pulls_repo = "products/SLFO".to_owned();
    (server, dashboard, session, buf)
}

/// An untracked pull request has no queue row to pair with an incident, so
/// its state is unknown: `--embargoed yes` reads no untracked list and says
/// why.
#[tokio::test]
async fn embargoed_yes_reads_no_untracked_list() {
    let (server, _dashboard, mut session, buf) = untracked_with_dashboard().await;
    run(&mut session, &["--live", "--embargoed", "yes"])
        .await
        .unwrap();
    assert!(
        buf.contents().contains(
            "\nthe untracked list was not read: --embargoed yes keeps no untracked pull \
             request: with no queue row its embargo state is unknown\n"
        ),
        "{}",
        buf.contents()
    );
    assert!(paths(&server).await.iter().all(|p| p != PULLS));
}

/// `--embargoed all` reads the untracked list, and each of its rows shows the
/// unknown state, in text and in JSON.
#[tokio::test]
async fn embargoed_all_shows_the_unknown_state_of_untracked_rows() {
    let (_server, _dashboard, mut session, buf) = untracked_with_dashboard().await;
    run(&mut session, &["--live", "--embargoed", "all"])
        .await
        .unwrap();
    let out = buf.contents();
    assert!(
        line_with(&out, "/products/SLFO/pulls/12").contains(
            "/products/SLFO/pulls/12 embargoed=unknown (no QEM Dashboard incident can be \
             paired with it) owner=- gate=owed"
        ),
        "{out}"
    );
    let (_server, _dashboard, mut session, buf) = untracked_with_dashboard().await;
    run(&mut session, &["--live", "--embargoed", "all", "--json"])
        .await
        .unwrap();
    let doc: Value = serde_json::from_str(&buf.contents()).unwrap();
    assert_eq!(doc["untracked"]["rows"][0]["qem_embargoed"], "unknown");
}

/// A candidate whose head is a 64-character commit id is read like any other.
#[tokio::test]
async fn an_untracked_pull_request_with_a_sha256_head_is_read() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([])).await;
    mount_slfo_at(
        &server,
        12,
        "open",
        review("REQUEST_REVIEW"),
        json!([]),
        HEAD64,
        "slfo-1.2",
    )
    .await;
    mount_listing(
        &server,
        1,
        1,
        json!([open_pull(12, false, &["qam-sle-review"])]),
        1,
    )
    .await;
    let (mut session, buf) = untracked_session(&server);
    run(&mut session, &["--live"]).await.unwrap();
    let out = buf.contents();
    assert!(
        line_with(&out, "/products/SLFO/pulls/12").ends_with("owner=- gate=owed since=2026-01-03T00:00:00+00:00 created=2026-01-01T00:00:00+00:00 template=n/a composed=?"),
        "{out}"
    );
    // No composition is known, so nothing is said about one.
    assert!(!out.contains("note: composed"), "{out}");
}

/// `-G` compares ignoring case, as Gitea logins do: `-G QAM-SLE` judges a row
/// listed for qam-sle on that group and finds its holder.
#[tokio::test]
async fn g_compares_groups_ignoring_case() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row(7)])).await;
    mount_slfo(
        &server,
        7,
        "open",
        review("REQUEST_REVIEW"),
        assigned_to("alice"),
    )
    .await;
    let (mut session, buf) = session_at(&server);
    run(
        &mut session,
        &["--live", "--all-assignees", "-G", "QAM-SLE"],
    )
    .await
    .unwrap();
    let out = buf.contents();
    assert!(
        line_with(&out, "SUSE:SLFO:1.2:7").contains("owner=alice gate=owed"),
        "{out}"
    );
}

// ----------------------------------------------- listing review follow-ups

/// A reason with an `@` but no URL is kept whole, not cut at the `@`.
#[test]
fn an_untracked_failure_reason_with_an_at_sign_is_kept() {
    let reason = "decoding pull requests: unknown reviewer bot@example at line 1";
    let mut failed = untracked::Untracked::not_read(Queue::Slfo, "");
    failed.fail(reason);
    assert_eq!(failed.reason.as_deref(), Some(reason));
}

/// The reason shows no userinfo of a URL that the filter joins, whose `@` it
/// drops or whose separator it takes, and is masked, then cut.
#[test]
fn an_untracked_failure_reason_is_masked_as_it_is_shown() {
    let reason = |text: &str| {
        let mut failed = untracked::Untracked::not_read(Queue::Slfo, "");
        failed.fail(text);
        failed.reason.unwrap()
    };
    let long = format!(
        "GET https://alice:{}\u{1b}]x/\u{7}@host.example/p",
        "s".repeat(2 * TEXT_LIMIT)
    );
    let tail = "x".repeat(2 * TEXT_LIMIT);
    let cut = format!("GET https://alice:s3cret\u{9b}@host.example/p {tail}");
    let shown = format!("GET https://***@host.example/p {tail}");
    let shown = format!("{}{TRUNCATION_MARK}", &shown[..TEXT_LIMIT]);
    let given = [
        "GET https://alice:s3cret\u{1b}]x/\u{7}@host.example/p\nfailed",
        "GET https://alice:s3cret\u{9b}@host.example/p\nfailed",
        "GET https://alice:s3cret\u{1b}[/@host.example/p\nfailed",
        "GET https://alice:s3cret\u{9b}/@host.example/p\nfailed",
        "GET https\u{9b}://alice:s3cret@host.example/p failed",
        &long,
        &cut,
    ];
    assert_eq!(
        given.map(reason),
        [
            "GET https://***@host.example/p failed",
            "GET https://***@host.example/p failed",
            "GET https://***@host.example/p failed",
            "GET https://***@host.example/p failed",
            "GET https***@host.example/p failed",
            "GET https://***@host.example/p",
            &shown,
        ]
    );
}

/// A pull request closed on an earlier page shifts the later ones back, so one
/// open pull request is never listed while the count drops to match: the
/// count changing between pages makes the list partial.
#[tokio::test]
async fn a_count_that_changes_between_pages_is_partial() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([])).await;
    let pull = |n| open_pull(n, false, &["reviewer-a"]);
    mount_listing(&server, 1, 2, json!([pull(10), pull(11)]), 4).await;
    mount_listing(&server, 2, 2, json!([pull(13)]), 3).await;
    let (mut session, buf) = untracked_session(&server);
    run(&mut session, &["--live"]).await.unwrap();
    assert!(
        buf.contents().contains(
            "untracked list PARTIAL (Gitea's count of open pull requests went from 4 to 3 \
             while the pages were read): 3 of 3"
        ),
        "{}",
        buf.contents()
    );
}

/// One page and no `Link` header, as Gitea sends a listing that fits on one
/// page: the count settles it, so the list is complete.
#[tokio::test]
async fn a_single_page_whose_count_matches_is_complete() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([])).await;
    mount_listing(
        &server,
        1,
        1,
        json!([open_pull(13, false, &["reviewer-a"])]),
        1,
    )
    .await;
    let (mut session, buf) = untracked_session(&server);
    run(&mut session, &["--live"]).await.unwrap();
    assert!(
        buf.contents()
            .contains("\nuntracked list: 1 of 1 open pull requests in products/SLFO listed;"),
        "{}",
        buf.contents()
    );
}

/// A failed read of an untracked pull request is not called a shown row.
#[tokio::test]
async fn a_failed_untracked_read_is_named_as_untracked() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([])).await;
    mount_slfo(&server, 12, "open", Value::Null, json!([])).await;
    mount_listing(
        &server,
        1,
        1,
        json!([open_pull(12, false, &["qam-sle-review"])]),
        1,
    )
    .await;
    let (mut session, _buf) = untracked_session(&server);
    let err = run(&mut session, &["--live"]).await.unwrap_err();
    assert!(
        matches!(&err, CommandError::Other(m) if *m == format!(
            "the live read failed for 1 untracked pull request: {}/products/SLFO/pulls/12; \
             listed with ?, neither dropped nor counted as free",
            server.uri()
        )),
        "{err:?}"
    );
}

/// An unread dashboard is named ahead of a failed untracked read.
#[tokio::test]
async fn an_unread_dashboard_is_named_ahead_of_an_untracked_failure() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row(7)])).await;
    mount_slfo(&server, 7, "open", review("REQUEST_REVIEW"), json!([])).await;
    mount_slfo(&server, 12, "open", Value::Null, json!([])).await;
    mount_listing(
        &server,
        1,
        1,
        json!([open_pull(12, false, &["qam-sle-review"])]),
        1,
    )
    .await;
    let (_dashboard, mut session, _buf) = with_dashboard(&server, ResponseTemplate::new(500)).await;
    session.config.gitea_pulls_repo = "products/SLFO".to_owned();
    let err = run(&mut session, &["--live", "--embargoed", "all"])
        .await
        .unwrap_err();
    assert!(
        matches!(&err, CommandError::Other(m)
            if m.starts_with("embargo state unknown: the QEM Dashboard could not be read (")
                && m.contains("); the live read failed for 1 untracked pull request: ")),
        "{err:?}"
    );
}

/// `--embargoed no` reads no untracked list; `unknown` and `-F Embargoed`
/// read it and show the unknown state.
#[tokio::test]
async fn the_untracked_list_follows_each_embargo_filter() {
    let (server, _dashboard, mut session, buf) = untracked_with_dashboard().await;
    run(&mut session, &["--live", "--embargoed", "no"])
        .await
        .unwrap();
    assert!(
        buf.contents().contains(
            "\nthe untracked list was not read: --embargoed no keeps no untracked pull request:"
        ),
        "{}",
        buf.contents()
    );
    assert!(paths(&server).await.iter().all(|p| p != PULLS));
    for argv in [
        &["--live", "--embargoed", "unknown"][..],
        &["--live", "-F", "Embargoed"],
    ] {
        let (_server, _dashboard, mut session, buf) = untracked_with_dashboard().await;
        run(&mut session, argv).await.unwrap();
        let out = buf.contents();
        assert!(
            line_with(&out, "/products/SLFO/pulls/12")
                .contains("pulls/12 embargoed=unknown (no QEM Dashboard incident can be paired"),
            "{argv:?}: {out}"
        );
    }
}

/// Reading stops exactly at the kept cap, even inside a batch.
#[tokio::test]
async fn reading_stops_exactly_at_the_kept_cap() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([])).await;
    for n in [11, 12, 13] {
        mount_slfo(&server, n, "open", review("REQUEST_REVIEW"), json!([])).await;
    }
    let pulls: Vec<Value> = [11, 12, 13]
        .iter()
        .map(|n| open_pull(*n, false, &["qam-sle-review"]))
        .collect();
    mount_listing(&server, 1, 1, json!(pulls), 3).await;
    let (mut session, _buf) = untracked_session(&server);
    let mut caps = limits(30, 2, 10, 10_000);
    caps.batch = 4;
    let found = find_slfo(&mut session, caps).await;
    assert_eq!(found.reads.len(), 2);
    assert_eq!(found.summary.not_read, 1);
}

/// A cancel during the candidate reads reports the list as cancelled, as a
/// cancel during the listing does, with what was read so far.
#[tokio::test]
async fn a_cancel_during_the_reads_is_cancelled() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([])).await;
    mount_slfo(&server, 13, "open", review("REQUEST_REVIEW"), json!([])).await;
    let pulls: Vec<Value> = [12, 13]
        .iter()
        .map(|n| open_pull(*n, false, &["qam-sle-review"]))
        .collect();
    mount_listing(&server, 1, 1, json!(pulls), 2).await;
    let (mut session, _buf) = untracked_session(&server);
    let token = tokio_util::sync::CancellationToken::new();
    session.set_cancel_token(token.clone());
    // Pull 12's other reads outlast the cancel, so its read is pending when the cancel lands.
    for at in [
        "/api/v1/repos/products/SLFO/pulls/12/reviews",
        "/api/v1/repos/products/SLFO/issues/12/comments",
    ] {
        get(
            &server,
            at,
            ok(json!([])).set_delay(std::time::Duration::from_secs(30)),
        )
        .await;
    }
    Mock::given(method("GET"))
        .and(path("/api/v1/repos/products/SLFO/pulls/12"))
        .respond_with(CancelOnRequest { token })
        .mount(&server)
        .await;
    let found = find_slfo(&mut session, limits(30, 10, 10, 10_000)).await;
    assert_eq!(found.summary.status, untracked::Status::Cancelled);
    assert_eq!(found.reads.len(), 1);
    assert_eq!(
        found.summary.line(),
        "the untracked list was cancelled after listing 2 open pull requests and reading 1 \
         of 2 candidates; it is unknown, not complete"
    );
}

// ------------------------------------------------------ the kernel queue

const KERNEL_PULLS: &str = "/api/v1/repos/products/SLFO_Kernel/pulls";

/// Kernel pull request `n`, its gate owed to qam-sle.
async fn mount_kernel_pull(server: &MockServer, n: u64) {
    mount_pull_in(
        server,
        "products/SLFO_Kernel",
        n,
        "open",
        review("REQUEST_REVIEW"),
        json!([]),
        HEAD,
        "slfo-kernel-1.0",
    )
    .await;
}

async fn mount_kernel_listing(server: &MockServer, pulls: Value, total: u64) {
    mount_listing_of(server, KERNEL_PULLS, &server.uri(), 1, 1, pulls, total).await;
}

fn with_kernel(mut pair: (Session, Buffer)) -> (Session, Buffer) {
    pair.0.config.gitea_kernel_pulls_repo = "products/SLFO_Kernel".to_owned();
    pair
}

/// TeReGen lists SLFO 12; both repositories hold an open pull request 12
/// requesting qam-sle.
async fn two_queue_server() -> MockServer {
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row(12)])).await;
    mount_slfo(&server, 12, "open", review("REQUEST_REVIEW"), json!([])).await;
    mount_kernel_pull(&server, 12).await;
    let twelve = json!([open_pull(12, false, &["qam-sle-review"])]);
    mount_listing(&server, 1, 1, twelve.clone(), 1).await;
    mount_kernel_listing(&server, twelve, 1).await;
    server
}

/// TeReGen's row SUSE:SLFO:1.2:12 tracks the SLFO pull request 12 only: the
/// kernel repository's pull request 12 is listed apart, under its own line.
#[tokio::test]
async fn the_kernel_queue_is_listed_apart_and_tracked_on_its_own() {
    let server = two_queue_server().await;
    let (mut session, buf) = with_kernel(untracked_session(&server));
    run(&mut session, &["--live"]).await.unwrap();
    let out = buf.contents();
    assert!(
        out.contains(
            "\nuntracked list: 1 of 1 open pull requests in products/SLFO listed; 0 request \
             the review of qam-sle and are not in TeReGen's testing list; 0 read live, 0 not \
             read; drafts are not part of the list (0 skipped)\nuntracked kernel list: 1 of 1 \
             open pull requests in products/SLFO_Kernel listed; 1 request the review of \
             qam-sle and are not in TeReGen's testing list; 1 read live, 0 not read; drafts \
             are not part of the list (0 skipped)\n"
        ),
        "{out}"
    );
    let kernel = section(
        &out,
        "Untracked (kernel): open pull requests requesting the review of qam-sle that are not \
         in TeReGen's testing list (1):\n",
    );
    assert!(
        line_with(&kernel, "/products/SLFO_Kernel/pulls/12").contains("owner=- gate=owed"),
        "{out}"
    );
    assert!(!out.contains("Untracked: "), "{out}");
    let testing_reads = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/updates")
        .count();
    assert_eq!(testing_reads, 2, "the queue and one testing list");

    let (mut session, buf) = with_kernel(untracked_session(&server));
    run(&mut session, &["--live", "--json"]).await.unwrap();
    let doc: Value = serde_json::from_str(&buf.contents()).unwrap();
    assert_eq!(doc["untracked"]["candidates"], 0, "{doc}");
    let kernel = &doc["untracked_kernel"];
    assert_eq!(kernel["status"], "complete", "{doc}");
    assert_eq!(kernel["repository"], "products/SLFO_Kernel", "{doc}");
    assert_eq!(kernel["rows"][0]["number"], 12, "{doc}");
    assert_eq!(kernel["rows"][0]["live"]["gate"], "owed", "{doc}");
}

/// The unset kernel queue leaves the text listing as it is without it, byte
/// for byte.
#[tokio::test]
async fn an_unset_kernel_queue_leaves_the_text_listing_unchanged() {
    let server = untracked_server("REQUEST_REVIEW").await;
    let (mut session, buf) = untracked_session(&server);
    run(&mut session, &["--live"]).await.unwrap();
    assert_eq!(
        buf.contents().replace(&server.uri(), "<gitea>"),
        "live: read 1 of 1 shown row: 1 owed, 0 held, 0 given, 0 not concluded, 0 failed\n\
         dropped 0 rows whose verdict is no longer owed\n\
         untracked list: 4 of 4 open pull requests in products/SLFO listed; 1 request the \
         review of qam-sle and are not in TeReGen's testing list; 1 read live, 0 not read; \
         drafts are not part of the list (1 skipped)\n\
         Update queue (1):\n  \
         prio=93    testing    SLFO         -           SUSE:SLFO:1.2:7 assignee=unassigned \
         owner=- gate=owed since=2026-01-03T00:00:00+00:00 \
         created=2026-01-01T00:00:00+00:00 template=current composed=n v only\n\
         Untracked: open pull requests requesting the review of qam-sle that are not in \
         TeReGen's testing list (1):\n  \
         <gitea>/products/SLFO/pulls/12 owner=- gate=owed \
         since=2026-01-03T00:00:00+00:00 created=2026-01-01T00:00:00+00:00 template=n/a \
         composed=?\n\
         note: composed names only the binaries some product composes; where the report has \
         no install.not_composed it does not say which built binaries no product composes\n"
    );
    assert!(paths(&server).await.iter().all(|p| p != KERNEL_PULLS));
}

/// `--json` always carries the kernel list: not read while its key is unset.
#[tokio::test]
async fn an_unset_kernel_queue_is_not_read_in_json() {
    let server = untracked_server("REQUEST_REVIEW").await;
    let (mut session, buf) = untracked_session(&server);
    run(&mut session, &["--live", "--json"]).await.unwrap();
    let doc: Value = serde_json::from_str(&buf.contents()).unwrap();
    assert_eq!(doc["untracked"]["status"], "complete", "{doc}");
    let kernel = &doc["untracked_kernel"];
    assert_eq!(kernel["status"], "not_read", "{doc}");
    assert_eq!(
        kernel["reason"],
        "no [gitea] kernel_pulls_repo is set; set it to list the open pull requests TeReGen \
         has not ingested",
        "{doc}"
    );
    assert_eq!(kernel["rows"], json!([]), "{doc}");
}

/// A kernel listing that fails leaves the SLFO list printed and fails the
/// call after the listing, naming the kernel list.
#[tokio::test]
async fn a_failed_kernel_listing_fails_after_the_slfo_list() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([])).await;
    mount_slfo(&server, 12, "open", review("REQUEST_REVIEW"), json!([])).await;
    mount_listing(
        &server,
        1,
        1,
        json!([open_pull(12, false, &["qam-sle-review"])]),
        1,
    )
    .await;
    get(&server, KERNEL_PULLS, ResponseTemplate::new(500)).await;
    let (mut session, buf) = with_kernel(untracked_session(&server));
    let err = run(&mut session, &["--live"]).await.unwrap_err();
    let out = buf.contents();
    let untracked = section(
        &out,
        "Untracked: open pull requests requesting the review of qam-sle that are not in \
         TeReGen's testing list (1):\n",
    );
    assert!(untracked.contains("/products/SLFO/pulls/12"), "{out}");
    let kernel = line_with(&out, "the untracked kernel list could not be read: ");
    assert!(kernel.ends_with("; it is unknown, not empty"), "{out}");
    assert!(
        matches!(&err, CommandError::Other(m)
            if m.starts_with("the untracked kernel list could not be read: ")),
        "{err:?}"
    );
}

/// Cancels `token` as the request arrives and answers it at once.
struct CancelAndAnswer {
    token: tokio_util::sync::CancellationToken,
    answer: Value,
}

impl wiremock::Respond for CancelAndAnswer {
    fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
        self.token.cancel();
        ok(self.answer.clone())
    }
}

/// A cancel once the SLFO list was read keeps it; the kernel list, read
/// after it, is cancelled.
#[tokio::test]
async fn a_cancel_between_the_queues_keeps_the_slfo_list() {
    for as_json in [false, true] {
        let server = MockServer::start().await;
        mount_queue(&server, json!([])).await;
        let (mut session, buf) = with_kernel(untracked_session(&server));
        let token = tokio_util::sync::CancellationToken::new();
        session.set_cancel_token(token.clone());
        Mock::given(method("GET"))
            .and(path(KERNEL_PULLS))
            .respond_with(CancelAndAnswer {
                token,
                answer: json!([open_pull(12, false, &["qam-sle-review"])]),
            })
            .mount(&server)
            .await;
        mount_slfo(&server, 12, "open", review("REQUEST_REVIEW"), json!([])).await;
        mount_listing(
            &server,
            1,
            1,
            json!([open_pull(12, false, &["qam-sle-review"])]),
            1,
        )
        .await;
        let argv: &[&str] = if as_json {
            &["--live", "--json"]
        } else {
            &["--live"]
        };
        let err = run(&mut session, argv).await.unwrap_err();
        assert!(
            matches!(&err, CommandError::Cancelled(m)
                if m == "untracked kernel list cancelled after listing 0 open pull requests \
                         and reading 0 of 0 candidates"),
            "{err:?}"
        );
        let out = buf.contents();
        if as_json {
            let doc: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(doc["untracked"]["status"], "complete", "{doc}");
            assert_eq!(doc["untracked"]["rows"][0]["number"], 12, "{doc}");
            assert_eq!(doc["untracked_kernel"]["status"], "cancelled", "{doc}");
        } else {
            assert!(
                out.contains(
                    "\nthe untracked kernel list was cancelled after listing 0 open pull \
                     requests and reading 0 of 0 candidates; it is unknown, not complete\n"
                ),
                "{out}"
            );
            assert!(out.contains("1 read live, 0 not read"), "{out}");
        }
    }
}

/// With only the kernel queue set, the SLFO line is the unset one and the
/// kernel queue is listed.
#[tokio::test]
async fn only_the_kernel_queue_set_lists_it() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([])).await;
    mount_kernel_pull(&server, 12).await;
    mount_kernel_listing(
        &server,
        json!([open_pull(12, false, &["qam-sle-review"])]),
        1,
    )
    .await;
    let (mut session, buf) = with_kernel(session_at(&server));
    run(&mut session, &["--live"]).await.unwrap();
    let out = buf.contents();
    assert!(
        out.contains(
            "\nthe untracked list was not read: no [gitea] pulls_repo is set; set it to list \
             the open pull requests TeReGen has not ingested\nuntracked kernel list: 1 of 1 \
             open pull requests in products/SLFO_Kernel listed; 1 request"
        ),
        "{out}"
    );
    assert!(out.contains("/products/SLFO_Kernel/pulls/12 "), "{out}");
    assert!(paths(&server).await.iter().all(|p| p != PULLS));
}

/// `--embargoed yes` reads neither queue, and says so for each.
#[tokio::test]
async fn embargoed_yes_reads_no_kernel_list() {
    let server = two_queue_server().await;
    let (_dashboard, session, buf) = with_dashboard(&server, ok(json!([]))).await;
    let (mut session, buf) = with_kernel((session, buf));
    session.config.gitea_pulls_repo = "products/SLFO".to_owned();
    run(&mut session, &["--live", "--embargoed", "yes"])
        .await
        .unwrap();
    assert!(
        buf.contents().contains(
            "\nthe untracked kernel list was not read: --embargoed yes keeps no untracked pull \
             request: with no queue row its embargo state is unknown\n"
        ),
        "{}",
        buf.contents()
    );
    assert!(paths(&server).await.iter().all(|p| p != KERNEL_PULLS));
}

/// The `composed` cell follows `template`: the products composing the
/// update's binaries, read from the published document.
#[tokio::test]
async fn the_composed_cell_names_the_products_composing_the_update() {
    let server = MockServer::start().await;
    mount_trento_row(&server, |doc| doc).await;
    let (mut session, buf) = session_at(&server);
    run(&mut session, &["--live"]).await.unwrap();
    let out = buf.contents();
    assert!(
        line_with(&out, &slfo(7)).ends_with("template=current composed=SLES-SAP 16.0 only"),
        "{out}"
    );

    let (mut session, buf) = session_at(&server);
    run(&mut session, &["--live", "--json"]).await.unwrap();
    let doc: Value = serde_json::from_str(&buf.contents()).unwrap();
    assert_eq!(
        doc["rows"][0]["live"]["composed"],
        json!("SLES-SAP 16.0 only"),
        "{doc}"
    );
    // The row's copy carries no groups: the cell summarises them.
    assert_eq!(
        doc["rows"][0]["live"]["review"]["composition"],
        json!({"status": "known", "not_composed": {"status": "unknown"}}),
    );
    let notes = doc["notes"].as_array().unwrap();
    assert_eq!(notes.last(), Some(&json!(crate::review::COMPOSED_NOTE)));
}

/// One SLFO queue row whose published document is the trento one, as `recast`
/// returns it, at the pull request head.
async fn mount_trento_row(server: &MockServer, recast: impl FnOnce(String) -> String) {
    mount_queue(server, json!([slfo_row(7)])).await;
    mount_status(server, &slfo(7)).await;
    let doc = crate::commands::testkit::teregen::trento_document_json(
        &slfo(7),
        &format!("{}/api/v1/repos/products/SLFO/pulls/7", server.uri()),
        HEAD,
    );
    get(
        server,
        &format!("/v2/reports/{}", slfo(7)),
        ResponseTemplate::new(200).set_body_string(recast(doc)),
    )
    .await;
    mount_pull_in(
        server,
        "products/SLFO",
        7,
        "open",
        review("REQUEST_REVIEW"),
        json!([]),
        HEAD,
        "slfo-1.2",
    )
    .await;
}

/// The document's product and version do not reach the JSON as sent.
#[tokio::test]
async fn hostile_product_text_does_not_reach_the_json() {
    use crate::commands::testkit::teregen::{HOSTILE_SUMMARY, hostile_left, hostile_targets};
    let server = MockServer::start().await;
    mount_trento_row(&server, |doc| hostile_targets(&doc)).await;
    let (mut session, buf) = session_at(&server);
    run(&mut session, &["--live", "--json"]).await.unwrap();
    let raw = buf.contents();
    assert_eq!(hostile_left(&raw), [""; 0], "{raw:?}");
    let doc: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(doc["rows"][0]["live"]["composed"], json!(HOSTILE_SUMMARY));
}

/// Row `n` as [`mount_slfo`] mounts it, owed, with `document` (given its pull
/// request API URL) as its published document.
async fn mount_slfo_with(server: &MockServer, n: u64, document: impl Fn(&str, &str) -> String) {
    let rrid = slfo(n);
    mount_status(server, &rrid).await;
    let api = format!("{}/api/v1/repos/products/SLFO/pulls/{n}", server.uri());
    get(
        server,
        &format!("/v2/reports/{rrid}"),
        ResponseTemplate::new(200).set_body_string(document(&rrid, &api)),
    )
    .await;
    let reviews = review("REQUEST_REVIEW");
    mount_pull_in(
        server,
        "products/SLFO",
        n,
        "open",
        reviews,
        json!([]),
        HEAD,
        "slfo-1.2",
    )
    .await;
}

fn minimal_document(rrid: &str, api: &str) -> String {
    crate::commands::testkit::teregen::minimal_document_json(rrid, api, HEAD)
}

/// A full and a minimal report side by side: only the minimal row's
/// `composed` cell says so, and only it has `nothing_to_install`.
#[tokio::test]
async fn a_minimal_report_is_named_in_its_composed_cell() {
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row(7), slfo_row(8)])).await;
    mount_slfo(&server, 7, "open", review("REQUEST_REVIEW"), json!([])).await;
    mount_slfo_with(&server, 8, minimal_document).await;

    let (mut session, buf) = session_at(&server);
    run(&mut session, &["--live"]).await.unwrap();
    let out = buf.contents();
    let cells = format!(
        "owner=- gate=owed since={} created={} template=current composed=",
        ts(3),
        ts(1)
    );
    assert_eq!(
        out.lines().skip(3).collect::<Vec<_>>(),
        [
            "Update queue (2):".to_owned(),
            format!(
                "  prio=93    testing    SLFO         -           SUSE:SLFO:1.2:7 \
                 assignee=unassigned {cells}n v only"
            ),
            format!(
                "  prio=92    testing    SLFO         -           SUSE:SLFO:1.2:8 \
                 assignee=unassigned {cells}none (minimal report with nothing to install: no \
                 product composes this update)"
            ),
            format!("note: {}", crate::review::COMPOSED_NOTE),
        ],
        "{out}"
    );
    let per_row = |n: u64| {
        let mark = [format!(":{n}"), format!("/{n}")];
        move |p: &String| {
            mark.iter()
                .any(|m| p.ends_with(m) || p.contains(&format!("{m}/")))
        }
    };
    let seen = paths(&server).await;
    assert_eq!(
        seen.iter().filter(|p| per_row(7)(p)).count(),
        seen.iter().filter(|p| per_row(8)(p)).count(),
        "{seen:?}"
    );

    let (mut session, buf) = session_at(&server);
    run(&mut session, &["--live", "--json"]).await.unwrap();
    let doc: Value = serde_json::from_str(&buf.contents()).unwrap();
    let (full, minimal) = (&doc["rows"][0]["live"], &doc["rows"][1]["live"]);
    assert_eq!(full["composed"], "n v only");
    assert_eq!(full["review"].get("nothing_to_install"), None, "{full}");
    assert_eq!(
        minimal["composed"],
        "none (minimal report with nothing to install: no product composes this update)"
    );
    // Without `searched`: every row's list would fill the output cap.
    assert_eq!(
        minimal["review"]["nothing_to_install"],
        json!({"reason": "not_composed"})
    );
    assert_eq!(
        minimal["review"]["composition"],
        json!({"status": "known", "not_composed": {"status": "unknown"}})
    );
    assert_eq!(minimal["standing"], full["standing"]);
    assert_eq!(minimal["template"], "current");
}

#[tokio::test]
async fn a_hostile_minimal_report_stays_in_its_bounded_cell() {
    use crate::commands::testkit::teregen::{hostile_no_targets, hostile_no_targets_cleaned};
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row(8)])).await;
    mount_slfo_with(&server, 8, |rrid, api| {
        hostile_no_targets(&minimal_document(rrid, api))
    })
    .await;
    let (reason, _) = hostile_no_targets_cleaned();
    let cell = format!(
        "none (minimal report with nothing to install: TeReGen gave the reason \"{reason}\")"
    );

    let (mut session, buf) = session_at(&server);
    run(&mut session, &["--live"]).await.unwrap();
    let out = buf.contents();
    // No note either: a minimal report has no binary to hide.
    assert_eq!(out.lines().count(), 5, "{out:?}");
    assert!(
        out.lines()
            .nth(4)
            .unwrap()
            .ends_with(&format!(" composed={cell}")),
        "{out:?}"
    );

    let (mut session, buf) = session_at(&server);
    run(&mut session, &["--live", "--json"]).await.unwrap();
    let doc: Value = serde_json::from_str(&buf.contents()).unwrap();
    let live = &doc["rows"][0]["live"];
    assert_eq!(live["composed"], cell.as_str());
    assert_eq!(
        live["review"]["nothing_to_install"],
        json!({"reason": reason})
    );
    assert_eq!(doc["notes"], json!([]));
}

/// A document with `no_targets` and a target is shown by its composition.
#[tokio::test]
async fn no_targets_beside_a_target_changes_nothing() {
    use crate::commands::testkit::teregen::{no_targets_beside_targets, trento_document_json};
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row(8)])).await;
    mount_slfo_with(&server, 8, |rrid, api| {
        no_targets_beside_targets(&trento_document_json(rrid, api, HEAD))
    })
    .await;

    let (mut session, buf) = session_at(&server);
    run(&mut session, &["--live"]).await.unwrap();
    let out = buf.contents();
    assert!(
        out.lines()
            .nth(4)
            .unwrap()
            .ends_with(" composed=SLES-SAP 16.0 only"),
        "{out:?}"
    );
    assert_eq!(
        out.lines().last(),
        Some(format!("note: {}", crate::review::COMPOSED_NOTE).as_str()),
        "{out:?}"
    );

    let (mut session, buf) = session_at(&server);
    run(&mut session, &["--live", "--json"]).await.unwrap();
    let doc: Value = serde_json::from_str(&buf.contents()).unwrap();
    let live = &doc["rows"][0]["live"];
    assert_eq!(live["composed"], "SLES-SAP 16.0 only");
    assert_eq!(live["review"].get("nothing_to_install"), None, "{live}");
    let notes = doc["notes"].as_array().unwrap();
    assert_eq!(notes.last(), Some(&json!(crate::review::COMPOSED_NOTE)));
}

/// The cell counts the binaries no product composes and the JSON carries
/// the count, not the names; a known count drops the note.
#[tokio::test]
async fn names_no_product_composes_are_counted_not_listed() {
    use crate::commands::testkit::teregen::{trento_document_json, with_not_composed};
    let server = MockServer::start().await;
    mount_queue(&server, json!([slfo_row(7), slfo_row(8)])).await;
    mount_slfo_with(&server, 7, |rrid, api| {
        with_not_composed(&trento_document_json(rrid, api, HEAD), &["a", "b", "c"])
    })
    .await;
    mount_slfo_with(&server, 8, |rrid, api| {
        with_not_composed(&trento_document_json(rrid, api, HEAD), &[])
    })
    .await;

    let (mut session, buf) = session_at(&server);
    run(&mut session, &["--live"]).await.unwrap();
    let out = buf.contents();
    assert!(
        out.lines()
            .any(|l| l.ends_with(" composed=SLES-SAP 16.0 only (3 built binaries not composed)")),
        "{out:?}"
    );
    assert!(
        out.lines()
            .any(|l| l.ends_with(" composed=SLES-SAP 16.0 only (every built binary composed)")),
        "{out:?}"
    );
    assert!(!out.contains(crate::review::COMPOSED_NOTE), "{out:?}");

    let (mut session, buf) = session_at(&server);
    run(&mut session, &["--live", "--json"]).await.unwrap();
    let doc: Value = serde_json::from_str(&buf.contents()).unwrap();
    let (three, none) = (&doc["rows"][0]["live"], &doc["rows"][1]["live"]);
    assert_eq!(
        three["composed"],
        "SLES-SAP 16.0 only (3 built binaries not composed)"
    );
    assert_eq!(
        three["review"]["composition"],
        json!({"status": "known", "not_composed": {"status": "known", "count": 3}})
    );
    assert_eq!(
        none["review"]["composition"],
        json!({"status": "known", "not_composed": {"status": "known", "count": 0}})
    );
    assert!(
        !doc["notes"]
            .as_array()
            .unwrap()
            .contains(&json!(crate::review::COMPOSED_NOTE)),
        "{doc}"
    );
}

/// A row whose report lists none and one whose report does not say read
/// apart, and a single name and a minimal report's names are counted too.
#[tokio::test]
async fn known_empty_unknown_and_minimal_rows_read_apart() {
    use crate::commands::testkit::teregen::{trento_document_json, with_not_composed};
    let server = MockServer::start().await;
    mount_queue(
        &server,
        json!([slfo_row(7), slfo_row(8), slfo_row(9), slfo_row(10)]),
    )
    .await;
    mount_slfo_with(&server, 7, |rrid, api| {
        with_not_composed(&trento_document_json(rrid, api, HEAD), &[])
    })
    .await;
    mount_slfo_with(&server, 8, |rrid, api| {
        trento_document_json(rrid, api, HEAD)
    })
    .await;
    mount_slfo_with(&server, 9, |rrid, api| {
        with_not_composed(&trento_document_json(rrid, api, HEAD), &["a"])
    })
    .await;
    mount_slfo_with(&server, 10, |rrid, api| {
        with_not_composed(&minimal_document(rrid, api), &["a", "b"])
    })
    .await;
    const MINIMAL: &str =
        "none (minimal report with nothing to install: no product composes this update)";
    let cells = [
        (
            7,
            "SLES-SAP 16.0 only (every built binary composed)".to_owned(),
        ),
        (8, "SLES-SAP 16.0 only".to_owned()),
        (
            9,
            "SLES-SAP 16.0 only (1 built binary not composed)".to_owned(),
        ),
        (10, format!("{MINIMAL} (2 built binaries not composed)")),
    ];

    let (mut session, buf) = session_at(&server);
    run(&mut session, &["--live"]).await.unwrap();
    let out = buf.contents();
    for (n, cell) in &cells {
        let line = out.lines().find(|l| l.contains(&format!("{} ", slfo(*n))));
        assert!(
            line.is_some_and(|l| l.ends_with(&format!(" composed={cell}"))),
            "{out:?}"
        );
    }
    assert!(
        out.lines()
            .any(|l| l == format!("note: {}", crate::review::COMPOSED_NOTE)),
        "{out:?}"
    );

    let (mut session, buf) = session_at(&server);
    run(&mut session, &["--live", "--json"]).await.unwrap();
    let doc: Value = serde_json::from_str(&buf.contents()).unwrap();
    for (row, (_, cell)) in cells.iter().enumerate() {
        assert_eq!(doc["rows"][row]["live"]["composed"], json!(cell), "{doc}");
    }
    assert_eq!(
        doc["rows"][3]["live"]["review"]["composition"]["not_composed"],
        json!({"status": "known", "count": 2})
    );
}

/// The cell names the failure's code; the lists are left to `review_state`.
#[tokio::test]
async fn a_missing_template_names_its_failure_code() {
    const CODED: &str = "SUSE:Maintenance:1:11";
    const CODELESS: &str = "SUSE:Maintenance:1:12";
    let server = MockServer::start().await;
    mount_queue(
        &server,
        json!([{"id": CODED, "status": "testing"}, {"id": CODELESS, "status": "testing"}]),
    )
    .await;
    let failed = json!({"template": false, "minion_state": "failed", "minion_error": "nothing"});
    let mut coded = failed.clone();
    coded["minion_error_code"] = json!("no_qa_rpms");
    coded["minion_error_detail"] = json!({
        "searched": vec!["https://download.example.com/repo"; 11],
        "binaries": ["a"],
        "src_rpms": ["b"],
    });
    for (rrid, status) in [(CODED, coded), (CODELESS, failed)] {
        get(&server, &format!("/reports/{rrid}/status"), ok(status)).await;
    }

    let (mut session, buf) = session_at(&server);
    run(&mut session, &["--live"]).await.unwrap_err();
    let out = buf.contents();
    let cells = |rrid: &str| {
        let line = line_with(&out, &format!("{rrid} assignee"));
        line.split_once(" template=").unwrap().1.to_owned()
    };
    assert_eq!(cells(CODED), "missing (no_qa_rpms): nothing composed=n/a");
    assert_eq!(cells(CODELESS), "missing: nothing composed=n/a");
    assert!(!out.contains("download.example.com"), "{out}");

    let (mut session, buf) = session_at(&server);
    run(&mut session, &["--live", "--json"]).await.unwrap_err();
    let doc: Value = serde_json::from_str(&buf.contents()).unwrap();
    let live = |n: usize| &doc["live_failed"][n]["live"];
    assert_eq!(live(0)["template"], "missing (no_qa_rpms): nothing");
    assert_eq!(
        live(0)["review"]["template"],
        json!({"status": "missing", "error": "nothing", "code": "no_qa_rpms"})
    );
    assert_eq!(live(1)["template"], "missing: nothing");
    assert_eq!(
        live(1)["review"]["template"],
        json!({"status": "missing", "error": "nothing"})
    );
}
