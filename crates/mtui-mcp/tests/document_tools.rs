//! Integration test for the `report_*` document tools.
//!
//! Drives the public `dispatch_document_tool` seam over a session holding a
//! report whose document comes from the `mtui-types` fixtures, plus a
//! full-schema snapshot of the five descriptors.

#![cfg(feature = "mcp")]

use std::sync::Arc;

use mtui_config::Config;
use mtui_mcp::{McpCommandError, McpSession, dispatch_document_tool, document_tool_descriptors};
use mtui_testreport::{ObsReport, TestReport};
use mtui_types::RequestReviewID;
use mtui_types::report_document::ReportDocument;
use serde_json::{Map, Value, json};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const RRID: &str = "SUSE:Maintenance:1:1";
const OTHER: &str = "SUSE:Maintenance:2:2";
const MAINTENANCE_OBS: &str = mtui_types::fixtures::MAINTENANCE_OBS;
const MAINTENANCE_NEW_ISSUES: &str = mtui_types::fixtures::MAINTENANCE_NEW_ISSUES;
const PI: &str = mtui_types::fixtures::PI;
const MAXIMAL: &str = mtui_types::fixtures::MAXIMAL;

fn report(session: &mtui_core::Session, rrid: &str, document: Option<&str>) -> ObsReport {
    let mut report = ObsReport::new(session.config.clone());
    report.base_mut().rrid = Some(RequestReviewID::parse(rrid).unwrap());
    report.base_mut().document = document.map(|raw| raw.parse::<ReportDocument>().unwrap());
    report
}

/// A session with one active report holding `document`.
async fn loaded(document: Option<&str>) -> Arc<McpSession> {
    let session = McpSession::new(Config::default());
    {
        let mut guard = session.session().lock().await;
        let report = report(&guard, RRID, document);
        guard.templates.add(Box::new(report));
        guard.templates.set_active(RRID);
    }
    session
}

async fn try_call(
    session: &McpSession,
    name: &str,
    kwargs: Value,
) -> Result<Value, McpCommandError> {
    let map: Map<String, Value> = kwargs.as_object().cloned().unwrap_or_default();
    dispatch_document_tool(session, name, &map, None).await
}

async fn call(session: &McpSession, name: &str, kwargs: Value) -> Value {
    try_call(session, name, kwargs)
        .await
        .unwrap_or_else(|e| panic!("{name} failed: {e:?}"))
}

async fn refusal(session: &McpSession, name: &str, kwargs: Value) -> String {
    match try_call(session, name, kwargs).await {
        Ok(v) => panic!("{name} should have been refused, got {v}"),
        Err(e) => e.stderr,
    }
}

/// The serialised document and dirty flag of the report under `RRID`.
async fn state(session: &McpSession, rrid: &str) -> (String, bool) {
    let guard = session.session().lock().await;
    guard
        .with_report(rrid, |r| {
            let base = r.base();
            (
                serde_json::to_string(&base.document).unwrap(),
                base.document_dirty,
            )
        })
        .expect("report reachable")
}

#[tokio::test]
async fn a_section_write_reads_back_and_marks_the_report_dirty() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let before = call(&session, "report_sections", json!({})).await;
    assert_eq!(before["dirty"], false);

    let value = json!({"regression": {"verdict": "PASSED", "comment": "all green"}});
    let written = call(
        &session,
        "report_section_write",
        json!({"section": "testing", "value": value}),
    )
    .await;
    assert_eq!(written["section"], "testing");
    assert_eq!(written["dirty"], true);
    assert_eq!(written["size"], value.to_string().len());

    let read = call(
        &session,
        "report_section_read",
        json!({"section": "testing"}),
    )
    .await;
    assert_eq!(read["data"], value);
    assert_eq!(read["section"], "testing");

    let after = call(&session, "report_sections", json!({})).await;
    assert_eq!(after["dirty"], true);
    assert!(state(&session, RRID).await.1, "the base flag is set too");
}

#[tokio::test]
async fn a_rejected_write_leaves_the_document_untouched_and_clean() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let (document, _) = state(&session, RRID).await;

    let msg = refusal(
        &session,
        "report_section_write",
        json!({"section": "verdict", "value": "MAYBE"}),
    )
    .await;
    assert!(msg.contains("/verdict"), "{msg}");

    let mut people = call(
        &session,
        "report_section_read",
        json!({"section": "people"}),
    )
    .await["data"]
        .clone();
    people["reviewer"]["bogus"] = json!(1);
    let msg = refusal(
        &session,
        "report_section_write",
        json!({"section": "people", "value": people}),
    )
    .await;
    assert!(msg.contains("/people/reviewer/bogus"), "{msg}");

    assert_eq!(state(&session, RRID).await, (document, false));
}

#[tokio::test]
async fn a_control_character_write_is_refused_and_leaves_the_report_clean() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let before = state(&session, RRID).await;
    let nul = char::from_u32(0).unwrap();

    let msg = refusal(
        &session,
        "report_field_write",
        json!({"pointer": "/issues/bnc#1276308/comment", "value": format!("a{nul}b")}),
    )
    .await;
    assert!(
        msg.contains("/issues/bnc#1276308/comment line 1: U+0000"),
        "{msg}"
    );
    assert!(!msg.contains(nul), "{msg}");

    let msg = refusal(
        &session,
        "report_section_write",
        json!({"section": "comment", "value": format!("a{nul}b")}),
    )
    .await;
    assert!(msg.contains("/comment line 1: U+0000"), "{msg}");
    assert!(!msg.contains(nul), "{msg}");

    let mut issue = call(
        &session,
        "report_issue_read",
        json!({"issue_id": "bnc#1276308"}),
    )
    .await["issue"]
        .clone();
    issue["comment"] = json!(format!("a{nul}b"));
    let msg = refusal(
        &session,
        "report_issue_write",
        json!({"issue_id": "bnc#1276308", "value": issue}),
    )
    .await;
    assert!(
        msg.contains("/issues/bnc#1276308/comment line 1: U+0000"),
        "{msg}"
    );
    assert!(!msg.contains(nul), "{msg}");

    let msg = refusal(
        &session,
        "report_new_issue_write",
        json!({"issue_id": "bsc#1234567", "title": "t", "comment": format!("a{nul}b")}),
    )
    .await;
    assert!(
        msg.contains("/issues/bsc#1234567/comment line 1: U+0000"),
        "{msg}"
    );
    assert!(!msg.contains(nul), "{msg}");

    assert_eq!(state(&session, RRID).await, before);
}

#[tokio::test]
async fn a_pipeline_owned_section_write_is_refused() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let (document, _) = state(&session, RRID).await;
    let current = call(
        &session,
        "report_section_read",
        json!({"section": "update"}),
    )
    .await["data"]
        .clone();

    let msg = refusal(
        &session,
        "report_section_write",
        json!({"section": "update", "value": current}),
    )
    .await;

    assert!(msg.contains("read-only"), "{msg}");
    assert_eq!(state(&session, RRID).await, (document, false));
}

/// A pipeline-owned section refuses as read-only whatever the value is, a
/// string that is not JSON included.
#[tokio::test]
async fn a_pipeline_owned_section_refuses_a_non_json_string_as_read_only() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let (document, _) = state(&session, RRID).await;

    for section in ["update", "install"] {
        let msg = refusal(
            &session,
            "report_section_write",
            json!({"section": section, "value": "not json"}),
        )
        .await;
        assert!(msg.contains("read-only"), "{section}: {msg}");
    }
    assert_eq!(state(&session, RRID).await, (document, false));
}

/// Read as served, an empty map apart from an absent one, and never
/// writable. Mutations caught: the field not serialised or skipped when
/// empty, `/install/not_composed` made editable.
#[tokio::test]
async fn not_composed_is_read_as_served_and_never_written() {
    for served in [None, Some(json!({})), Some(json!({"b": ["1-1.noarch"]}))] {
        let mut raw: Value = serde_json::from_str(MAINTENANCE_OBS).unwrap();
        if let Some(served) = &served {
            raw["install"]["not_composed"] = served.clone();
        }
        let session = loaded(Some(&raw.to_string())).await;
        let (document, _) = state(&session, RRID).await;

        let mut install = call(
            &session,
            "report_section_read",
            json!({"section": "install"}),
        )
        .await["data"]
            .clone();
        assert_eq!(install.get("not_composed"), served.as_ref());

        let msg = refusal(
            &session,
            "report_field_write",
            json!({"pointer": "/install/not_composed", "value": {"c": ["1-1.noarch"]}}),
        )
        .await;
        assert!(msg.contains("read-only"), "{msg}");
        install["not_composed"] = json!({"c": ["1-1.noarch"]});
        let msg = refusal(
            &session,
            "report_section_write",
            json!({"section": "install", "value": install}),
        )
        .await;
        assert!(msg.contains("read-only"), "{msg}");
        assert_eq!(state(&session, RRID).await, (document, false));
    }
}

#[tokio::test]
async fn a_section_the_report_lacks_reads_and_writes_as_a_refusal() {
    let session = loaded(Some(PI)).await;
    let names: Vec<String> = call(&session, "report_sections", json!({})).await["sections"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap().to_owned())
        .collect();
    assert!(!names.contains(&"review".to_owned()), "{names:?}");

    let msg = refusal(
        &session,
        "report_section_read",
        json!({"section": "review"}),
    )
    .await;
    assert!(msg.contains("not present"), "{msg}");
    let msg = refusal(
        &session,
        "report_section_write",
        json!({"section": "review", "value": {}}),
    )
    .await;
    assert!(msg.contains("not present"), "{msg}");
}

#[tokio::test]
async fn sections_report_completeness_with_a_pointer_per_null_leaf() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let out = call(&session, "report_sections", json!({})).await;

    assert_eq!(out["complete"], false);
    let unfilled: Vec<&str> = out["unfilled"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p.as_str().unwrap())
        .collect();
    assert!(unfilled.contains(&"/verdict"), "{unfilled:?}");
    assert!(unfilled.contains(&"/people/reviewer/name"), "{unfilled:?}");
    assert_eq!(out["sections"].as_array().unwrap().len(), 8);
}

/// One valid call per document tool.
fn every_tool_call() -> [(&'static str, Value); 13] {
    [
        ("report_sections", json!({})),
        ("report_section_read", json!({"section": "verdict"})),
        (
            "report_section_write",
            json!({"section": "verdict", "value": null}),
        ),
        ("report_section_clear", json!({"section": "verdict"})),
        (
            "report_field_write",
            json!({"pointer": "/verdict", "value": null}),
        ),
        ("report_field_read", json!({"pointer": "/verdict"})),
        (
            "report_field_patch",
            json!({"pointer": "/comment", "old_text": "a", "new_text": "b"}),
        ),
        ("report_issue_read", json!({})),
        (
            "report_issue_write",
            json!({"issue_id": "bsc#1", "value": {}}),
        ),
        (
            "report_new_issue_write",
            json!({"issue_id": "bsc#1", "title": "t"}),
        ),
        ("report_new_issue_delete", json!({"issue_id": "bsc#1"})),
        ("report_files", json!({})),
        ("report_file_read", json!({"path": "checkers.log"})),
    ]
}

#[tokio::test]
async fn a_report_without_a_document_refuses_every_tool() {
    let session = loaded(None).await;
    for (name, kwargs) in every_tool_call() {
        let msg = refusal(&session, name, kwargs).await;
        assert!(
            msg.contains("no report document loaded — run load_template or regenerate"),
            "{name}: {msg}"
        );
    }
}

/// The transfer tools fall back to hosts added with nothing loaded (#781); the
/// document tools have no such fallback and must keep refusing.
#[tokio::test]
async fn nothing_loaded_refuses_every_document_tool() {
    let session = McpSession::new(Config::default());

    for (name, kwargs) in every_tool_call() {
        let msg = refusal(&session, name, kwargs).await;
        assert!(
            msg.contains("no report loaded, please use load_template first"),
            "{name}: {msg}"
        );
    }
}

#[tokio::test]
async fn more_than_one_loaded_template_needs_a_template_argument() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    {
        let mut guard = session.session().lock().await;
        let second = report(&guard, OTHER, Some(PI));
        guard.templates.add(Box::new(second));
    }

    let msg = refusal(&session, "report_sections", json!({})).await;
    assert!(msg.contains("more than one template is loaded"), "{msg}");

    let out = call(&session, "report_sections", json!({"template": OTHER})).await;
    assert_eq!(out["id"], serde_json::from_str::<Value>(PI).unwrap()["id"]);
}

#[tokio::test]
async fn a_template_held_elsewhere_is_busy() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let _held = {
        let guard = session.session().lock().await;
        guard
            .templates
            .handle(RRID)
            .unwrap()
            .try_lock_owned()
            .unwrap()
    };

    let msg = refusal(&session, "report_sections", json!({"template": RRID})).await;
    assert_eq!(msg, format!("template busy: {RRID}"));
}

#[tokio::test]
async fn the_issue_index_and_a_single_issue_read() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;

    let index = call(&session, "report_issue_read", json!({})).await;
    let rows = index["issues"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], "bnc#1276308");
    assert_eq!(rows[0]["severity"], "major");
    assert_eq!(rows[0]["status"], Value::Null);
    assert!(rows[0]["title"].is_string());

    let one = call(
        &session,
        "report_issue_read",
        json!({"issue_id": "bnc#1276308"}),
    )
    .await;
    assert_eq!(one["issue_id"], "bnc#1276308");
    assert_eq!(one["issue"]["title"], rows[0]["title"]);

    let msg = refusal(&session, "report_issue_read", json!({"issue_id": "bsc#1"})).await;
    assert!(msg.contains("no issue"), "{msg}");
}

#[tokio::test]
async fn an_issue_write_changes_one_entry_and_marks_dirty() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let mut issue = call(
        &session,
        "report_issue_read",
        json!({"issue_id": "bnc#1276308"}),
    )
    .await["issue"]
        .clone();
    issue["status"] = json!("FIXED");
    issue["reproducer"] = json!(true);

    let written = call(
        &session,
        "report_issue_write",
        json!({"issue_id": "bnc#1276308", "value": issue}),
    )
    .await;
    assert_eq!(written["dirty"], true);

    let back = call(
        &session,
        "report_issue_read",
        json!({"issue_id": "bnc#1276308"}),
    )
    .await;
    assert_eq!(back["issue"]["status"], "FIXED");
    assert!(state(&session, RRID).await.1);
}

#[tokio::test]
async fn an_issue_write_to_an_unknown_issue_is_refused_and_clean() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let (document, _) = state(&session, RRID).await;

    let msg = refusal(
        &session,
        "report_issue_write",
        json!({"issue_id": "bsc#999", "value": {}}),
    )
    .await;

    assert!(msg.contains("no issue"), "{msg}");
    assert_eq!(state(&session, RRID).await, (document, false));
}

#[tokio::test]
async fn an_issues_section_write_cannot_change_the_key_set() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let (document, _) = state(&session, RRID).await;

    let msg = refusal(
        &session,
        "report_section_write",
        json!({"section": "issues", "value": {}}),
    )
    .await;

    assert!(msg.contains("bnc#1276308"), "{msg}");
    assert_eq!(state(&session, RRID).await, (document, false));
}

#[tokio::test]
async fn an_unanswered_value_can_be_written_as_null() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    call(
        &session,
        "report_section_write",
        json!({"section": "verdict", "value": "PASSED"}),
    )
    .await;
    call(
        &session,
        "report_section_write",
        json!({"section": "verdict", "value": null}),
    )
    .await;

    let read = call(
        &session,
        "report_section_read",
        json!({"section": "verdict"}),
    )
    .await;
    assert_eq!(read["data"], Value::Null);
}

async fn unfilled(session: &McpSession) -> Vec<String> {
    call(session, "report_sections", json!({})).await["unfilled"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p.as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn a_scalar_section_is_cleared_back_to_unanswered() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    for (section, value) in [("verdict", "PASSED"), ("comment", "all green")] {
        call(
            &session,
            "report_section_write",
            json!({"section": section, "value": value}),
        )
        .await;
    }
    let filled = unfilled(&session).await;
    assert!(
        !filled.iter().any(|p| p == "/verdict" || p == "/comment"),
        "{filled:?}"
    );

    for section in ["verdict", "comment"] {
        let cleared = call(
            &session,
            "report_section_clear",
            json!({"section": section}),
        )
        .await;
        assert_eq!(cleared["section"], section);
        assert_eq!(cleared["dirty"], true);
        let read = call(&session, "report_section_read", json!({"section": section})).await;
        assert_eq!(read["data"], Value::Null, "{section}");
    }

    let pointers = unfilled(&session).await;
    assert!(pointers.contains(&"/verdict".to_owned()), "{pointers:?}");
    assert!(pointers.contains(&"/comment".to_owned()), "{pointers:?}");
}

#[tokio::test]
async fn clearing_a_section_that_cannot_be_unanswered_is_refused() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let (document, _) = state(&session, RRID).await;

    for section in [
        "people",
        "update",
        "install",
        "issues",
        "new_issues",
        "testing",
        "review",
    ] {
        let msg = refusal(
            &session,
            "report_section_clear",
            json!({"section": section}),
        )
        .await;
        assert_eq!(
            msg,
            format!(
                "section {section} cannot be cleared: only verdict and comment can be unanswered"
            )
        );
    }
    assert_eq!(state(&session, RRID).await, (document, false));
}

/// Clearing has its own tool, so `report_section_write` keeps taking a scalar
/// section's string literally and only a JSON `null` as unanswered.
#[tokio::test]
async fn a_scalar_section_write_still_takes_its_strings_literally() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let write = |section: &str, value: Value| json!({"section": section, "value": value});
    let read = |section: &str| json!({"section": section});

    call(
        &session,
        "report_section_write",
        write("verdict", json!("PASSED")),
    )
    .await;
    let msg = refusal(
        &session,
        "report_section_write",
        write("verdict", json!("null")),
    )
    .await;
    assert_eq!(
        msg,
        "value does not fit the report schema: /verdict: unknown variant `null`, expected `PASSED` or `FAILED`"
    );
    let verdict = call(&session, "report_section_read", read("verdict")).await;
    assert_eq!(verdict["data"], "PASSED");

    for text in ["null", ""] {
        call(
            &session,
            "report_section_write",
            write("comment", json!(text)),
        )
        .await;
        let comment = call(&session, "report_section_read", read("comment")).await;
        assert_eq!(comment["data"], text);
        let pointers = unfilled(&session).await;
        assert!(
            !pointers.contains(&"/comment".to_owned()),
            "{text:?}: {pointers:?}"
        );
    }

    for section in ["verdict", "comment"] {
        call(
            &session,
            "report_section_write",
            write(section, Value::Null),
        )
        .await;
        let back = call(&session, "report_section_read", read(section)).await;
        assert_eq!(back["data"], Value::Null, "{section}");
    }
}

#[tokio::test]
async fn a_stringified_object_section_value_is_decoded() {
    let value = json!({"regression": {"verdict": "PASSED", "comment": "all green"}});
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    call(
        &session,
        "report_section_write",
        json!({"section": "testing", "value": value.to_string()}),
    )
    .await;

    let read = call(
        &session,
        "report_section_read",
        json!({"section": "testing"}),
    )
    .await;
    assert_eq!(read["data"], value);
}

#[tokio::test]
async fn a_stringified_issue_value_is_decoded() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let mut issue = call(
        &session,
        "report_issue_read",
        json!({"issue_id": "bnc#1276308"}),
    )
    .await["issue"]
        .clone();
    issue["status"] = json!("FIXED");

    call(
        &session,
        "report_issue_write",
        json!({"issue_id": "bnc#1276308", "value": issue.to_string()}),
    )
    .await;

    let back = call(
        &session,
        "report_issue_read",
        json!({"issue_id": "bnc#1276308"}),
    )
    .await;
    assert_eq!(back["issue"], issue);
}

#[tokio::test]
async fn a_comment_that_is_valid_json_stays_literal_text() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    call(
        &session,
        "report_section_write",
        json!({"section": "comment", "value": "{\"a\":1}"}),
    )
    .await;

    let read = call(
        &session,
        "report_section_read",
        json!({"section": "comment"}),
    )
    .await;
    assert_eq!(read["data"], "{\"a\":1}");
}

#[tokio::test]
async fn a_non_json_string_for_a_container_section_is_still_refused() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let (document, _) = state(&session, RRID).await;

    let msg = refusal(
        &session,
        "report_section_write",
        json!({"section": "testing", "value": "all green"}),
    )
    .await;

    assert_eq!(
        msg,
        "`value` is a string that is not valid JSON: expected value at line 1 column 1"
    );
    assert_eq!(state(&session, RRID).await, (document, false));
}

#[tokio::test]
async fn a_string_with_a_surplus_brace_is_refused_as_invalid_json_without_echoing_it() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let (document, _) = state(&session, RRID).await;
    let text = "{\"regression\": {\"verdict\": \"PASSED\", \"comment\": \"zebra-canary\"}}}";

    let msg = refusal(
        &session,
        "report_section_write",
        json!({"section": "testing", "value": text}),
    )
    .await;

    assert_eq!(
        msg,
        format!(
            "`value` is a string that is not valid JSON: trailing characters at line 1 column {}",
            text.len()
        )
    );
    assert!(!msg.contains("zebra-canary"), "{msg}");
    assert_eq!(state(&session, RRID).await, (document, false));
}

#[tokio::test]
async fn a_string_holding_a_json_scalar_is_refused_by_kind() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let (document, _) = state(&session, RRID).await;
    let object = json!({"regression": {"verdict": "PASSED", "comment": "zebra-canary"}});
    let double_encoded = Value::String(object.to_string()).to_string();

    for (text, kind) in [
        (double_encoded.as_str(), "string"),
        ("42", "number"),
        ("true", "boolean"),
        ("null", "null"),
    ] {
        let msg = refusal(
            &session,
            "report_section_write",
            json!({"section": "testing", "value": text}),
        )
        .await;

        assert_eq!(
            msg,
            format!("`value` is a string holding a JSON {kind}, not an object or array"),
            "{text}"
        );
        assert!(!msg.contains("zebra-canary"), "{msg}");
    }
    assert_eq!(state(&session, RRID).await, (document, false));
}

#[tokio::test]
async fn a_non_json_string_for_an_issue_is_refused_as_invalid_json() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let mut issue = call(
        &session,
        "report_issue_read",
        json!({"issue_id": "bnc#1276308"}),
    )
    .await["issue"]
        .clone();
    issue["comment"] = json!("zebra-canary");
    let text = format!("{issue}}}");
    let (document, _) = state(&session, RRID).await;

    let msg = refusal(
        &session,
        "report_issue_write",
        json!({"issue_id": "bnc#1276308", "value": text}),
    )
    .await;

    assert_eq!(
        msg,
        format!(
            "`value` is a string that is not valid JSON: trailing characters at line 1 column {}",
            text.len()
        )
    );
    assert!(!msg.contains("zebra-canary"), "{msg}");
    assert_eq!(state(&session, RRID).await, (document, false));
}

#[tokio::test]
async fn bad_arguments_are_refused() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;

    let msg = refusal(&session, "report_sections", json!({"bogus": 1})).await;
    assert!(msg.contains("bogus"), "{msg}");

    let msg = refusal(
        &session,
        "report_section_read",
        json!({"section": "Verdict"}),
    )
    .await;
    assert!(msg.contains("valid sections"), "{msg}");

    let msg = refusal(&session, "report_section_read", json!({})).await;
    assert!(msg.contains("`section` is required"), "{msg}");

    let msg = refusal(
        &session,
        "report_section_write",
        json!({"section": "verdict"}),
    )
    .await;
    assert!(msg.contains("`value` is required"), "{msg}");

    let msg = refusal(
        &session,
        "report_section_clear",
        json!({"section": "verdict", "value": null}),
    )
    .await;
    assert_eq!(msg, "unknown argument(s): value");

    let msg = refusal(&session, "report_section_clear", json!({})).await;
    assert!(msg.contains("`section` is required"), "{msg}");

    let msg = refusal(&session, "report_issue_write", json!({"value": {}})).await;
    assert!(msg.contains("`issue_id` is required"), "{msg}");

    let msg = refusal(&session, "report_nope", json!({})).await;
    assert!(msg.contains("unknown document tool"), "{msg}");
}

#[tokio::test]
async fn an_over_budget_result_is_flagged_not_clipped_into_invalid_json() {
    let mut config = Config::default();
    config.mcp_max_output_bytes = 200;
    let session = McpSession::new(config);
    {
        let mut guard = session.session().lock().await;
        let report = report(&guard, RRID, Some(MAINTENANCE_OBS));
        guard.templates.add(Box::new(report));
        guard.templates.set_active(RRID);
    }

    let out = call(
        &session,
        "report_section_read",
        json!({"section": "update"}),
    )
    .await;

    assert_eq!(out["truncated"], true);
    assert!(out["size"].as_u64().unwrap() > 200);
    assert!(out["content"].as_str().unwrap().contains("truncated"));
}

#[tokio::test]
async fn a_new_issue_is_filed_listed_and_marks_dirty() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;

    let written = call(
        &session,
        "report_new_issue_write",
        json!({"issue_id": "bsc#999", "title": "regression", "comment": "on s390x"}),
    )
    .await;
    assert_eq!(written["dirty"], true);
    assert!(state(&session, RRID).await.1);

    let index = call(&session, "report_issue_read", json!({})).await;
    let rows = index["issues"].as_array().unwrap();
    let row = |id: &str| rows.iter().find(|r| r["id"] == id).unwrap();
    assert_eq!(row("bsc#999")["new"], true);
    assert_eq!(row("bnc#1276308")["new"], Value::Null);

    let one = call(
        &session,
        "report_issue_read",
        json!({"issue_id": "bsc#999"}),
    )
    .await;
    assert_eq!(one["issue"]["title"], "regression");
    assert_eq!(one["issue"]["comment"], "on s390x");
}

#[tokio::test]
async fn updating_a_new_issue_keeps_its_answers() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let filed = json!({"issue_id": "bsc#999", "title": "first"});
    call(&session, "report_new_issue_write", filed).await;
    let mut issue = call(
        &session,
        "report_issue_read",
        json!({"issue_id": "bsc#999"}),
    )
    .await["issue"]
        .clone();
    issue["status"] = json!("FIXED");
    call(
        &session,
        "report_issue_write",
        json!({"issue_id": "bsc#999", "value": issue}),
    )
    .await;

    call(
        &session,
        "report_new_issue_write",
        json!({"issue_id": "bsc#999", "title": "second"}),
    )
    .await;

    let one = call(
        &session,
        "report_issue_read",
        json!({"issue_id": "bsc#999"}),
    )
    .await;
    assert_eq!(one["issue"]["title"], "second");
    assert_eq!(one["issue"]["status"], "FIXED");
}

/// Answering a filed bug's reproducer and status with a value that leaves
/// `new` out keeps it a filed bug, so it can still be deleted.
#[tokio::test]
async fn answering_a_new_issue_without_its_flag_keeps_it_deletable() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let filed = json!({"issue_id": "bsc#999", "title": "first"});
    call(&session, "report_new_issue_write", filed).await;
    let value =
        json!({"title": "first", "reproducer": false, "status": "NOT_FIXED", "comment": null});
    call(
        &session,
        "report_issue_write",
        json!({"issue_id": "bsc#999", "value": value}),
    )
    .await;

    let one = call(
        &session,
        "report_issue_read",
        json!({"issue_id": "bsc#999"}),
    )
    .await;
    assert_eq!(one["issue"]["new"], true);
    call(
        &session,
        "report_new_issue_delete",
        json!({"issue_id": "bsc#999"}),
    )
    .await;
}

/// The server folds a `new_issues` that differs from its stored view, so the
/// view has to follow an edit made through `issues`.
#[tokio::test]
async fn an_issue_write_on_a_new_issue_shows_in_the_new_issues_section() {
    let session = loaded(Some(MAINTENANCE_NEW_ISSUES)).await;
    let mut issue = call(
        &session,
        "report_issue_read",
        json!({"issue_id": "bsc#999"}),
    )
    .await["issue"]
        .clone();
    issue["comment"] = json!("edited");
    call(
        &session,
        "report_issue_write",
        json!({"issue_id": "bsc#999", "value": issue}),
    )
    .await;

    let view = call(
        &session,
        "report_section_read",
        json!({"section": "new_issues"}),
    )
    .await;
    assert_eq!(view["data"][0]["comment"], "edited");
}

#[tokio::test]
async fn a_new_issues_section_write_files_a_bug() {
    let session = loaded(Some(MAINTENANCE_NEW_ISSUES)).await;
    let value = json!([{"id": "bsc#1000", "title": "another"}]);
    call(
        &session,
        "report_section_write",
        json!({"section": "new_issues", "value": value}),
    )
    .await;

    let index = call(&session, "report_issue_read", json!({})).await;
    let ids: Vec<&str> = index["issues"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["bnc#1276308", "bsc#1000"]);
}

#[tokio::test]
async fn a_new_issue_write_refuses_a_pipeline_issue_a_bad_id_and_a_missing_title() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let before = state(&session, RRID).await;

    let msg = refusal(
        &session,
        "report_new_issue_write",
        json!({"issue_id": "bnc#1276308", "title": "t"}),
    )
    .await;
    assert!(msg.contains("not tester-filed"), "{msg}");
    let msg = refusal(
        &session,
        "report_new_issue_write",
        json!({"issue_id": "cve#1", "title": "t"}),
    )
    .await;
    assert!(msg.contains("invalid issue key"), "{msg}");
    let msg = refusal(
        &session,
        "report_new_issue_write",
        json!({"issue_id": "bsc#pending", "title": "t"}),
    )
    .await;
    assert!(msg.contains("\"bsc#pending\" is not a bug id"), "{msg}");
    assert!(!msg.contains('\n'), "{msg}");
    let msg = refusal(
        &session,
        "report_new_issue_write",
        json!({"issue_id": "bsc#1"}),
    )
    .await;
    assert!(msg.contains("`title` is required"), "{msg}");
    let msg = refusal(
        &session,
        "report_new_issue_write",
        json!({"issue_id": "bsc#1", "title": "t", "bogus": 1}),
    )
    .await;
    assert!(msg.contains("bogus"), "{msg}");

    assert_eq!(state(&session, RRID).await, before);
}

#[tokio::test]
async fn a_new_issue_is_deleted_but_a_pipeline_or_unknown_issue_is_refused() {
    let session = loaded(Some(MAINTENANCE_NEW_ISSUES)).await;

    for (id, needle) in [("bnc#1276308", "not tester-filed"), ("bsc#1", "no issue")] {
        let msg = refusal(&session, "report_new_issue_delete", json!({"issue_id": id})).await;
        assert!(msg.contains(needle), "{msg}");
    }
    assert!(!state(&session, RRID).await.1, "refusals leave it clean");

    let out = call(
        &session,
        "report_new_issue_delete",
        json!({"issue_id": "bsc#999"}),
    )
    .await;
    assert_eq!(out["dirty"], true);
    assert!(state(&session, RRID).await.1, "the base flag is set");
    let msg = refusal(
        &session,
        "report_issue_read",
        json!({"issue_id": "bsc#999"}),
    )
    .await;
    assert!(msg.contains("no issue"), "{msg}");
    let view = call(
        &session,
        "report_section_read",
        json!({"section": "new_issues"}),
    )
    .await;
    assert_eq!(view["data"], json!([]));
}

// ---- report_field_write ----------------------------------------------- //

async fn testing_of(session: &McpSession) -> Value {
    call(
        session,
        "report_section_read",
        json!({"section": "testing"}),
    )
    .await["data"]
        .clone()
}

/// MAXIMAL with the second check row left unanswered by `export`, and both
/// rows tracking many packages, as a product increment's do.
fn with_an_unanswered_check() -> String {
    let mut doc: Value = serde_json::from_str(MAXIMAL).unwrap();
    let checks = doc["testing"]["install"]["checks"].as_array_mut().unwrap();
    for (row, arch) in checks.iter_mut().zip(["x86_64", "aarch64"]) {
        for n in 0..150 {
            row["before"][format!("pkg{n:03}")] = json!(format!("1.{n}-1.1.{arch}"));
            row["after"][format!("pkg{n:03}")] = json!(format!("1.{n}-2.1.{arch}"));
        }
    }
    checks[1]["verdict"] = Value::Null;
    doc.to_string()
}

#[tokio::test]
async fn a_field_write_creates_an_absent_regression_with_null_keys_and_sets_the_field() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    assert_eq!(testing_of(&session).await, json!({}));

    let written = call(
        &session,
        "report_field_write",
        json!({"pointer": "/testing/regression/comment", "value": "zypper ps clean"}),
    )
    .await;

    assert_eq!(written["section"], "testing");
    assert_eq!(written["dirty"], true);
    assert_eq!(
        testing_of(&session).await,
        json!({"regression": {"verdict": null, "comment": "zypper ps clean"}})
    );
    let sections = call(&session, "report_sections", json!({})).await;
    assert_eq!(sections["dirty"], true);
    assert!(
        sections["unfilled"]
            .as_array()
            .unwrap()
            .contains(&json!("/testing/regression/verdict")),
        "{sections}"
    );
    assert!(
        state(&session, RRID).await.1,
        "the section is marked authored"
    );
}

#[tokio::test]
async fn a_field_write_sets_the_install_verdict_and_nothing_else() {
    let session = loaded(Some(MAXIMAL)).await;
    let mut expected = testing_of(&session).await;
    assert_eq!(expected["install"]["verdict"], "PASSED");
    expected["install"]["verdict"] = json!("FAILED");

    call(
        &session,
        "report_field_write",
        json!({"pointer": "/testing/install/verdict", "value": "FAILED"}),
    )
    .await;

    assert_eq!(testing_of(&session).await, expected);
}

#[tokio::test]
async fn a_field_write_answers_one_check_row_and_keeps_the_rows_export_wrote() {
    let session = loaded(Some(&with_an_unanswered_check())).await;
    let before = testing_of(&session).await;
    let rows = |testing: &Value| testing["install"]["checks"].as_array().unwrap().clone();
    assert!(before.to_string().len() > 15_000, "rows as big as a PI's");
    assert_eq!(rows(&before)[1]["verdict"], Value::Null);

    call(
        &session,
        "report_field_write",
        json!({"pointer": "/testing/install/checks/1/verdict", "value": "PASSED"}),
    )
    .await;

    let after = testing_of(&session).await;
    assert_eq!(rows(&after)[1]["verdict"], "PASSED");
    assert_eq!(rows(&after)[0].to_string(), rows(&before)[0].to_string());
    for map in ["before", "after", "refhost", "target"] {
        assert_eq!(
            rows(&after)[1][map].to_string(),
            rows(&before)[1][map].to_string(),
            "{map}"
        );
    }
    let mut expected = before.clone();
    expected["install"]["checks"][1]["verdict"] = json!("PASSED");
    assert_eq!(after, expected);
}

#[tokio::test]
async fn a_field_write_refuses_what_the_editor_shows_read_only() {
    let session = loaded(Some(&with_an_unanswered_check())).await;
    let (document, _) = state(&session, RRID).await;

    // Each value fits the schema, so only the policy can refuse it.
    for (pointer, value) in [
        ("/testing/install/checks/1/before", json!({"pkg": "1-1"})),
        ("/testing/install/checks/1/after", json!({"pkg": "1-1"})),
        ("/testing/install/checks/1/before/pkg000", json!("0-0")),
        (
            "/testing/install/checks/1/refhost",
            json!("elsewhere.suse.de"),
        ),
        ("/testing/openqa/install/verdict", json!("failed")),
        ("/update/packager", json!("someone")),
    ] {
        let msg = refusal(
            &session,
            "report_field_write",
            json!({"pointer": pointer, "value": value}),
        )
        .await;
        assert!(msg.contains(pointer), "{pointer}: {msg}");
        assert!(msg.contains("read-only"), "{pointer}: {msg}");
    }
    assert_eq!(state(&session, RRID).await, (document, false));
}

#[tokio::test]
async fn a_field_write_refuses_a_pointer_outside_the_tester_sections() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let (document, _) = state(&session, RRID).await;

    for (pointer, needle) in [
        ("/bogus/comment", "names no section"),
        ("testing/regression/comment", "not an RFC 6901 pointer"),
        ("/schema_version", "names no section"),
        ("/", "names no section"),
        (
            "/testing/install/verdict",
            "/testing/install cannot be created by hand; export builds it",
        ),
    ] {
        let msg = refusal(
            &session,
            "report_field_write",
            json!({"pointer": pointer, "value": "PASSED"}),
        )
        .await;
        assert!(msg.contains(needle), "{pointer}: {msg}");
    }
    assert_eq!(state(&session, RRID).await, (document, false));
}

#[tokio::test]
async fn a_field_write_refuses_a_pointer_that_holds_fields_as_not_a_field() {
    let session = loaded(Some(&with_an_unanswered_check())).await;
    let (document, _) = state(&session, RRID).await;

    for (pointer, value) in [
        ("", json!("x")),
        ("/testing/regression", json!("x")),
        ("/testing/install/checks", json!("x")),
        ("/testing/install/checks/1", json!("x")),
    ] {
        let msg = refusal(
            &session,
            "report_field_write",
            json!({"pointer": pointer, "value": value}),
        )
        .await;
        assert!(msg.contains("not a field"), "{pointer:?}: {msg}");
    }
    assert_eq!(state(&session, RRID).await, (document, false));
}

#[tokio::test]
async fn a_field_write_refuses_a_field_this_report_does_not_have() {
    let session = loaded(Some(&with_an_unanswered_check())).await;
    let (document, _) = state(&session, RRID).await;
    for pointer in [
        "/testing/install/checks/-/verdict",
        "/testing/install/checks/01/verdict",
        "/testing/install/checks/2/verdict",
        "/testing/install/checks/18446744073709551616/verdict",
        "/issues/bsc#424242/status",
    ] {
        let msg = refusal(
            &session,
            "report_field_write",
            json!({"pointer": pointer, "value": "PASSED"}),
        )
        .await;
        assert!(
            msg.contains("not present in this report"),
            "{pointer}: {msg}"
        );
    }
    assert_eq!(state(&session, RRID).await, (document, false));

    let session = loaded(Some(PI)).await;
    let (document, _) = state(&session, RRID).await;
    let msg = refusal(
        &session,
        "report_field_write",
        json!({"pointer": "/review/source/comment", "value": "x"}),
    )
    .await;
    assert!(msg.contains("not present in this report"), "{msg}");
    assert_eq!(state(&session, RRID).await, (document, false));
}

#[tokio::test]
async fn a_refused_value_on_the_creation_path_creates_nothing() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let (document, _) = state(&session, RRID).await;

    let msg = refusal(
        &session,
        "report_field_write",
        json!({"pointer": "/testing/regression/verdict", "value": "MAYBE"}),
    )
    .await;

    assert!(msg.contains("/testing/regression/verdict"), "{msg}");
    assert_eq!(state(&session, RRID).await, (document, false));
    assert_eq!(testing_of(&session).await, json!({}));
}

#[tokio::test]
async fn a_filed_bug_is_edited_in_place_when_the_report_has_no_new_issues_list() {
    let mut doc: Value = serde_json::from_str(MAINTENANCE_NEW_ISSUES).unwrap();
    doc.as_object_mut().unwrap().remove("new_issues");
    let session = loaded(Some(&doc.to_string())).await;

    call(
        &session,
        "report_field_write",
        json!({"pointer": "/issues/bsc#999/status", "value": "FIXED"}),
    )
    .await;

    let issue = call(
        &session,
        "report_issue_read",
        json!({"issue_id": "bsc#999"}),
    )
    .await;
    assert_eq!(issue["issue"]["status"], "FIXED");
    assert_eq!(issue["issue"]["new"], true);
}

#[tokio::test]
async fn a_filed_bugs_comment_can_be_set_again_after_it_was_cleared() {
    let session = loaded(Some(MAINTENANCE_NEW_ISSUES)).await;
    let comment = |text: Value| json!({"pointer": "/new_issues/0/comment", "value": text});

    for value in [json!("first"), Value::Null, json!("second")] {
        call(&session, "report_field_write", comment(value.clone())).await;
        let view = call(
            &session,
            "report_section_read",
            json!({"section": "new_issues"}),
        )
        .await;
        assert_eq!(
            view["data"][0].get("comment").unwrap_or(&Value::Null),
            &value
        );
    }
}

#[tokio::test]
async fn a_yes_no_field_takes_a_json_boolean() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;

    call(
        &session,
        "report_field_write",
        json!({"pointer": "/issues/bnc#1276308/reproducer", "value": true}),
    )
    .await;

    let issue = call(
        &session,
        "report_issue_read",
        json!({"issue_id": "bnc#1276308"}),
    )
    .await;
    assert_eq!(issue["issue"]["reproducer"], true);
}

#[tokio::test]
async fn a_field_write_refuses_an_issue_listed_under_new_issues() {
    let session = loaded(Some(MAINTENANCE_NEW_ISSUES)).await;

    let msg = refusal(
        &session,
        "report_field_write",
        json!({"pointer": "/issues/bsc#999/status", "value": "FIXED"}),
    )
    .await;
    assert!(msg.contains("tester-filed bug"), "{msg}");

    call(
        &session,
        "report_field_write",
        json!({"pointer": "/issues/bnc#1276308/status", "value": "FIXED"}),
    )
    .await;
    let issue = call(
        &session,
        "report_issue_read",
        json!({"issue_id": "bnc#1276308"}),
    )
    .await;
    assert_eq!(issue["issue"]["status"], "FIXED");
}

#[tokio::test]
async fn a_field_write_takes_a_string_literally_and_still_validates() {
    let session = loaded(Some(MAXIMAL)).await;

    for text in [r#"{"looks": "like json"}"#, "[1, 2]", "null", ""] {
        call(
            &session,
            "report_field_write",
            json!({"pointer": "/testing/regression/comment", "value": text}),
        )
        .await;
        assert_eq!(
            testing_of(&session).await["regression"]["comment"],
            json!(text)
        );
    }

    let msg = refusal(
        &session,
        "report_field_write",
        json!({"pointer": "/testing/regression/verdict", "value": "MAYBE"}),
    )
    .await;
    assert!(msg.contains("/testing/regression/verdict"), "{msg}");

    call(
        &session,
        "report_field_write",
        json!({"pointer": "/testing/regression/verdict", "value": null}),
    )
    .await;
    assert_eq!(
        testing_of(&session).await["regression"]["verdict"],
        Value::Null
    );
}

#[tokio::test]
async fn a_section_write_takes_no_pointer_and_still_replaces_the_whole_section() {
    let session = loaded(Some(MAXIMAL)).await;
    let msg = refusal(
        &session,
        "report_section_write",
        json!({"section": "testing", "pointer": "/testing/regression/comment", "value": "x"}),
    )
    .await;
    assert!(msg.contains("unknown argument(s): pointer"), "{msg}");

    let value = json!({"regression": {"verdict": "PASSED", "comment": "whole"}});
    call(
        &session,
        "report_section_write",
        json!({"section": "testing", "value": value}),
    )
    .await;
    assert_eq!(testing_of(&session).await, value);
}

/// Full-schema golden: pins the tool names, descriptions, input schemas
/// and read-only hints.
#[test]
fn document_tool_schemas_snapshot() {
    let rendered: Vec<Value> = document_tool_descriptors()
        .iter()
        .map(|d| {
            json!({
                "name": d.name,
                "read_only": d.read_only,
                "description": d.description,
                "input_schema": Value::Object(d.input_schema.clone()),
            })
        })
        .collect();
    let pretty = serde_json::to_string_pretty(&Value::Array(rendered)).unwrap();
    insta::assert_snapshot!(pretty);
}

// ---- report_files / report_file_read ------------------------------------ //

/// A document-loaded report whose working directory is a temp dir and whose
/// teregen API is `server`.
struct Files {
    session: Arc<McpSession>,
    dir: std::path::PathBuf,
    id: String,
    _tmp: tempfile::TempDir,
}

impl Files {
    async fn new(server: &MockServer) -> Self {
        Self::with_input_cap(server, Config::default().mcp_max_input_bytes).await
    }

    async fn with_input_cap(server: &MockServer, cap: usize) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("report");
        std::fs::create_dir_all(&dir).unwrap();
        let mut config = Config::default();
        config.teregen_api_v2 = server.uri();
        config.mcp_max_input_bytes = cap;
        let session = McpSession::new(config);
        {
            let mut guard = session.session().lock().await;
            let mut report = report(&guard, RRID, Some(MAINTENANCE_OBS));
            report.base_mut().path = Some(dir.join("log"));
            guard.templates.add(Box::new(report));
            guard.templates.set_active(RRID);
        }
        let id = serde_json::from_str::<Value>(MAINTENANCE_OBS).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        Self {
            session,
            dir,
            id,
            _tmp: tmp,
        }
    }

    fn write(&self, rel: &str, body: &str) {
        let path = self.dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    async fn serve_artifacts(&self, server: &MockServer, status: u16, body: Value) {
        Mock::given(method("GET"))
            .and(path(format!("/reports/{}/artifacts", self.id)))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(server)
            .await;
    }
}

fn artifact(name: &str, size: u64, origin: &str) -> Value {
    json!({"name": name, "size": size, "at": 1_700_000_000, "origin": origin})
}

fn artifact_in(name: &str, origin: &str, dir: &str) -> Value {
    json!({"name": name, "size": 3, "at": 1_700_000_000, "origin": origin, "dir": dir})
}

impl Files {
    async fn serve_file(&self, server: &MockServer, dir: &str, name: &str, body: &str) {
        Mock::given(method("GET"))
            .and(path(format!("/reports/{}/artifacts/{dir}/{name}", self.id)))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .expect(1)
            .mount(server)
            .await;
    }
}

fn paths(out: &Value) -> Vec<&str> {
    out["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn files_list_over_the_session_client() {
    let server = MockServer::start().await;
    let f = Files::new(&server).await;
    f.serve_artifacts(
        &server,
        200,
        json!({"id": f.id, "artifacts": [artifact("b.log", 3, "uploaded")]}),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let bundle = dir.path().join("empty-ca.pem");
    std::fs::write(&bundle, "no certificates in here\n").unwrap();
    {
        let mut guard = f.session.session().lock().await;
        guard.config.ssl_verify = mtui_config::SslVerify::CaBundle(bundle.clone());
        guard
            .http_client()
            .expect("premise: a bundle without certificates builds a client");
    }
    drop(dir);
    assert!(!bundle.exists(), "premise: the bundle is gone");

    let out = call(&f.session, "report_files", json!({})).await;

    assert!(out.get("server_error").is_none(), "{out}");
    assert_eq!(out["server_only"][0]["name"], "b.log");
}

#[tokio::test]
async fn files_merge_local_and_server_entries_by_name() {
    let server = MockServer::start().await;
    let f = Files::new(&server).await;
    f.write("install_logs/a.log", "12345");
    f.serve_artifacts(
        &server,
        200,
        json!({"id": f.id, "artifacts": [
            artifact("a.log", 9, "pipeline"),
            artifact("b.log", 3, "uploaded"),
        ]}),
    )
    .await;

    let out = call(&f.session, "report_files", json!({})).await;

    assert_eq!(out["id"], json!(f.id));
    assert_eq!(
        out["files"],
        json!([{
            "path": "install_logs/a.log", "name": "a.log", "size": 5,
            "server": {"dir": null, "origin": "pipeline", "size": 9, "at": 1_700_000_000},
        }])
    );
    assert_eq!(
        out["server_only"],
        json!([{
            "name": "b.log", "dir": null, "path": null, "origin": "uploaded", "size": 3,
            "at": 1_700_000_000,
        }])
    );
    assert!(out.get("server_error").is_none());
}

/// The same name in two server directories is two files: neither is dropped,
/// and each says where it lives.
#[tokio::test]
async fn same_named_server_files_are_listed_per_directory() {
    let server = MockServer::start().await;
    let f = Files::new(&server).await;
    f.serve_artifacts(
        &server,
        200,
        json!({"id": f.id, "artifacts": [
            artifact_in("x.log", "pipeline", "install_logs"),
            artifact_in("x.log", "uploaded", "uploads"),
        ]}),
    )
    .await;

    let out = call(&f.session, "report_files", json!({})).await;

    let listed: Vec<(&str, &str)> = out["server_only"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["name"].as_str().unwrap(), e["dir"].as_str().unwrap()))
        .collect();
    assert_eq!(listed, [("x.log", "install_logs"), ("x.log", "uploads")]);
}

/// A local file is matched with the server copy `report_file_read` would read
/// for its path, not with any file of the same name: `build_checks/x.log` has
/// nothing in `uploads`, which stays server-only.
#[tokio::test]
async fn a_local_file_does_not_borrow_another_directory_server_copy() {
    let server = MockServer::start().await;
    let f = Files::new(&server).await;
    f.write("build_checks/x.log", "x");
    f.serve_artifacts(
        &server,
        200,
        json!({"id": f.id, "artifacts": [artifact_in("x.log", "uploaded", "uploads")]}),
    )
    .await;

    let out = call(&f.session, "report_files", json!({})).await;

    assert_eq!(out["files"][0]["server"], Value::Null);
    assert_eq!(out["server_only"][0]["dir"], "uploads");
}

/// The committed copy in `uploads` is the one reported for an install log
/// that also exists in the pipeline's directory, and neither server copy is
/// listed again as server-only.
#[tokio::test]
async fn an_install_log_reports_the_committed_server_copy() {
    let server = MockServer::start().await;
    let f = Files::new(&server).await;
    f.write("install_logs/h1.log", "x");
    f.serve_artifacts(
        &server,
        200,
        json!({"id": f.id, "artifacts": [
            artifact_in("h1.log", "pipeline", "install_logs"),
            artifact_in("h1.log", "uploaded", "uploads"),
        ]}),
    )
    .await;

    let out = call(&f.session, "report_files", json!({})).await;

    assert_eq!(out["files"][0]["server"]["dir"], "uploads");
    assert_eq!(out["server_only"], json!([]));
}

/// The best copy is chosen by directory, not by where the listing puts it, and
/// a copy with no `dir` ranks behind every copy that names one.
#[tokio::test]
async fn the_reported_server_copy_does_not_depend_on_listing_order() {
    let dirless = artifact("h1.log", 3, "pipeline");
    let pipeline = artifact_in("h1.log", "pipeline", "install_logs");
    let committed = artifact_in("h1.log", "uploaded", "uploads");
    for (artifacts, want) in [
        (json!([committed.clone(), pipeline.clone()]), "uploads"),
        (json!([dirless.clone(), pipeline]), "install_logs"),
        (json!([dirless, committed]), "uploads"),
    ] {
        let server = MockServer::start().await;
        let f = Files::new(&server).await;
        f.write("install_logs/h1.log", "x");
        f.serve_artifacts(&server, 200, json!({"id": f.id, "artifacts": artifacts}))
            .await;

        let out = call(&f.session, "report_files", json!({})).await;

        assert_eq!(out["files"][0]["server"]["dir"], want, "{artifacts}");
    }
}

/// Each server-only copy names the path `report_file_read` reads it back
/// from, or null when that path would read a preferred same-named copy.
#[tokio::test]
async fn a_server_only_copy_names_the_path_that_reads_it() {
    let server = MockServer::start().await;
    let f = Files::new(&server).await;
    f.serve_artifacts(
        &server,
        200,
        json!({"id": f.id, "artifacts": [
            artifact_in("x.log", "pipeline", "install_logs"),
            artifact_in("x.log", "uploaded", "uploads"),
            artifact_in("y.log", "pipeline", "install_logs"),
            artifact_in("c.log", "pipeline", "build_checks"),
            artifact_in("checkers.log", "uploaded", "uploads"),
            artifact("d.log", 3, "pipeline"),
        ]}),
    )
    .await;
    f.serve_file(&server, "install_logs", "y.log", "pipeline\n")
        .await;

    let out = call(&f.session, "report_files", json!({})).await;

    let listed: Vec<(&str, &Value, &Value)> = out["server_only"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["name"].as_str().unwrap(), &e["dir"], &e["path"]))
        .collect();
    assert_eq!(
        listed,
        [
            (
                "c.log",
                &json!("build_checks"),
                &json!("build_checks/c.log")
            ),
            ("checkers.log", &json!("uploads"), &json!("checkers.log")),
            ("d.log", &Value::Null, &Value::Null),
            ("x.log", &json!("install_logs"), &Value::Null),
            ("x.log", &json!("uploads"), &json!("results/x.log")),
            (
                "y.log",
                &json!("install_logs"),
                &json!("install_logs/y.log")
            ),
        ]
    );

    let read = call(
        &f.session,
        "report_file_read",
        json!({"path": "install_logs/y.log"}),
    )
    .await;
    assert_eq!(read["content"], "pipeline\n");
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    std::io::Write::write_all(&mut enc, bytes).unwrap();
    enc.finish().unwrap()
}

fn packed_text() -> String {
    (0..20).map(|i| format!("zypper line {i}\n")).collect()
}

/// A packed log reads, by its plain or its packed name, exactly as the plain
/// file does. Mutation caught: no plain-name fallback, or no gzip sniffing.
#[tokio::test]
async fn a_packed_log_reads_like_the_plain_file_by_either_name() {
    let server = MockServer::start().await;
    let f = Files::new(&server).await;
    f.write("install_logs/plain.log", &packed_text());
    std::fs::write(
        f.dir.join("install_logs/h.log.gz"),
        gzip(packed_text().as_bytes()),
    )
    .unwrap();

    let read = |path: &str| {
        call(
            &f.session,
            "report_file_read",
            json!({"path": path, "offset": 3, "limit": 4}),
        )
    };
    let plain = read("install_logs/plain.log").await;
    assert_eq!(plain["returned_lines"], 4);
    for path in ["install_logs/h.log", "install_logs/h.log.gz"] {
        let packed = read(path).await;
        for key in ["content", "total_lines", "offset", "returned_lines"] {
            assert_eq!(packed[key], plain[key], "{path} {key}");
        }
        assert!(packed.get("source").is_none(), "{packed}");
    }
}

/// A plain name the server holds as both `x.log` and the `x.log.gz` a later
/// commit uploaded reads the newer copy. Mutation caught: preferring the
/// plain name whatever its age.
#[tokio::test]
async fn a_server_read_of_a_plain_name_takes_the_newer_packed_copy() {
    let server = MockServer::start().await;
    let f = Files::new(&server).await;
    let mut old = artifact_in("x.log", "uploaded", "uploads");
    old["at"] = json!(1_700_000_000);
    let mut new = artifact_in("x.log.gz", "uploaded", "uploads");
    new["at"] = json!(1_700_000_100);
    f.serve_artifacts(&server, 200, json!({"id": f.id, "artifacts": [old, new]}))
        .await;
    Mock::given(method("GET"))
        .and(path(format!(
            "/reports/{}/artifacts/uploads/x.log.gz",
            f.id
        )))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(gzip(packed_text().as_bytes())))
        .expect(1)
        .mount(&server)
        .await;

    let out = call(
        &f.session,
        "report_file_read",
        json!({"path": "results/x.log"}),
    )
    .await;
    assert_eq!(out["content"], packed_text());
    assert_eq!(out["source"], "server");
}

/// Mutation caught: dropping the marker from any of the three listings.
#[tokio::test]
async fn packed_files_are_listed_with_their_encoding() {
    let server = MockServer::start().await;
    let f = Files::new(&server).await;
    f.write("install_logs/h.log.gz", "x");
    f.write("install_logs/p.log", "x");
    f.serve_artifacts(
        &server,
        200,
        json!({"id": f.id, "artifacts": [
            artifact_in("h.log.gz", "uploaded", "uploads"),
            artifact_in("s.log.gz", "uploaded", "uploads"),
        ]}),
    )
    .await;

    let out = call(&f.session, "report_files", json!({})).await;

    assert_eq!(out["files"][0]["name"], "h.log.gz");
    assert_eq!(out["files"][0]["encoding"], "gzip");
    assert_eq!(out["files"][0]["server"]["encoding"], "gzip");
    assert!(out["files"][1].get("encoding").is_none(), "{out}");
    assert_eq!(out["server_only"][0]["name"], "s.log.gz");
    assert_eq!(out["server_only"][0]["encoding"], "gzip");
}

#[tokio::test]
async fn files_covers_the_four_roots_and_only_regular_files() {
    let server = MockServer::start().await;
    let f = Files::new(&server).await;
    f.serve_artifacts(&server, 200, json!({"id": f.id, "artifacts": []}))
        .await;
    for rel in [
        "build_checks/c.log",
        "install_logs/a.log",
        "results/r.txt",
        "checkers.log",
        "log",
        "metadata.json",
        "install_logs/nested/deep.log",
    ] {
        f.write(rel, "x");
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(f.dir.join("log"), f.dir.join("install_logs/link.log")).unwrap();

    let out = call(&f.session, "report_files", json!({})).await;

    assert_eq!(
        paths(&out),
        [
            "build_checks/c.log",
            "checkers.log",
            "install_logs/a.log",
            "results/r.txt"
        ]
    );
    assert!(
        out["files"]
            .as_array()
            .unwrap()
            .iter()
            .all(|f| f["server"].is_null())
    );
}

#[tokio::test]
async fn a_failed_server_listing_keeps_the_local_list() {
    let server = MockServer::start().await;
    let f = Files::new(&server).await;
    f.write("install_logs/a.log", "x");
    f.serve_artifacts(&server, 503, json!({"error": "busy"}))
        .await;

    let out = call(&f.session, "report_files", json!({})).await;

    assert_eq!(paths(&out), ["install_logs/a.log"]);
    assert_eq!(out["files"][0]["server"], Value::Null);
    assert_eq!(out["server_only"], json!([]));
    assert!(
        out["server_error"].as_str().unwrap().contains("committing"),
        "{out}"
    );
}

#[tokio::test]
async fn a_generating_server_listing_says_so() {
    let server = MockServer::start().await;
    let f = Files::new(&server).await;
    f.write("install_logs/a.log", "x");
    f.serve_artifacts(&server, 503, json!({"error": "generating"}))
        .await;

    let out = call(&f.session, "report_files", json!({})).await;

    assert!(
        out["server_error"].as_str().unwrap().contains("generating"),
        "{out}"
    );
}

#[tokio::test]
async fn a_file_read_pages_by_line_window() {
    let server = MockServer::start().await;
    let f = Files::new(&server).await;
    f.write("install_logs/a.log", "l1\nl2\nl3\nl4\nl5\n");
    // A local hit never asks the server.
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;

    let whole = call(
        &f.session,
        "report_file_read",
        json!({"path": "install_logs/a.log"}),
    )
    .await;
    assert_eq!(whole["path"], "install_logs/a.log");
    assert_eq!(whole["total_lines"], 5);
    assert_eq!(whole["content"], "l1\nl2\nl3\nl4\nl5\n");
    assert!(whole.get("offset").is_none());

    let window = call(
        &f.session,
        "report_file_read",
        json!({"path": "install_logs/a.log", "offset": 2, "limit": 2}),
    )
    .await;
    assert_eq!(window["content"], "l2\nl3\n");
    assert_eq!(window["total_lines"], 5);
    assert_eq!(window["offset"], 2);
    assert_eq!(window["returned_lines"], 2);

    let root_file = {
        f.write("checkers.log", "ok\n");
        call(
            &f.session,
            "report_file_read",
            json!({"path": "checkers.log"}),
        )
        .await
    };
    assert_eq!(root_file["content"], "ok\n");
}

#[tokio::test]
async fn a_file_read_stops_at_the_source_cap_mid_line() {
    let server = MockServer::start().await;
    let f = Files::with_input_cap(&server, 4).await;
    f.write("checkers.log", "ab\ncd\nef\n");
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;

    let whole = call(
        &f.session,
        "report_file_read",
        json!({"path": "checkers.log"}),
    )
    .await;
    let content = whole["content"].as_str().unwrap();
    assert!(
        content.starts_with("ab\nc\n…[source read stopped at 4 bytes"),
        "{content}"
    );
    assert_eq!(whole["total_lines"], 2);
    assert!(whole.get("offset").is_none());

    let skipped = call(
        &f.session,
        "report_file_read",
        json!({"path": "checkers.log", "offset": 3, "limit": 1}),
    )
    .await;
    assert!(
        skipped["content"]
            .as_str()
            .unwrap()
            .starts_with("\n…[source read stopped")
    );
    assert_eq!(skipped["total_lines"], 2);
    assert_eq!(skipped["returned_lines"], 0);
    assert_eq!(skipped["offset"], 3);

    let empty_window = call(
        &f.session,
        "report_file_read",
        json!({"path": "checkers.log", "limit": 0}),
    )
    .await;
    assert_eq!(empty_window["returned_lines"], 0);
    assert_eq!(empty_window["total_lines"], 2);
}

#[tokio::test]
async fn a_file_read_within_the_source_cap_carries_no_notice() {
    let server = MockServer::start().await;
    let f = Files::with_input_cap(&server, 6).await;
    f.write("checkers.log", "ab\ncd\n");

    let out = call(
        &f.session,
        "report_file_read",
        json!({"path": "checkers.log"}),
    )
    .await;

    assert_eq!(out["content"], "ab\ncd\n");
    assert_eq!(out["total_lines"], 2);
}

#[tokio::test]
async fn a_file_read_outside_the_report_files_is_refused() {
    let server = MockServer::start().await;
    let f = Files::new(&server).await;
    f.write("log", "secret\n");
    f.write("metadata.json", "{}");
    f.write("install_logs/nested/deep.log", "x");
    f.write("elsewhere/x.log", "x");

    for (rel, needle) in [
        ("../x", "escapes"),
        ("/etc/passwd", "escapes"),
        ("log", "not a report file"),
        ("metadata.json", "not a report file"),
        ("elsewhere/x.log", "not a report file"),
        ("install_logs/nested/deep.log", "not a report file"),
        ("build_checks/../log", "not a report file"),
        ("install_logs", "not a report file"),
    ] {
        let msg = refusal(&f.session, "report_file_read", json!({"path": rel})).await;
        assert!(msg.contains(needle), "{rel}: {msg}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_symlink_out_of_the_report_is_refused() {
    let server = MockServer::start().await;
    let f = Files::new(&server).await;
    let outside = f.dir.parent().unwrap().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret"), "top secret\n").unwrap();
    std::fs::create_dir_all(f.dir.join("install_logs")).unwrap();
    std::os::unix::fs::symlink(&outside, f.dir.join("escape")).unwrap();
    std::os::unix::fs::symlink(outside.join("secret"), f.dir.join("install_logs/s.log")).unwrap();

    for rel in ["escape/secret", "install_logs/s.log"] {
        let msg = refusal(&f.session, "report_file_read", json!({"path": rel})).await;
        assert!(msg.contains("escapes"), "{rel}: {msg}");
    }
}

#[tokio::test]
async fn a_missing_file_is_told_apart_from_a_server_only_one() {
    let server = MockServer::start().await;
    let f = Files::new(&server).await;
    f.serve_artifacts(
        &server,
        200,
        json!({"id": f.id, "artifacts": [artifact("b.log", 3, "uploaded")]}),
    )
    .await;

    let msg = refusal(
        &f.session,
        "report_file_read",
        json!({"path": "results/b.log"}),
    )
    .await;
    assert!(
        msg.contains("b.log exists only on the server")
            && msg.contains("no endpoint for a single server-only file"),
        "{msg}"
    );

    let msg = refusal(
        &f.session,
        "report_file_read",
        json!({"path": "results/c.log"}),
    )
    .await;
    assert!(
        msg.contains("no such file") && !msg.contains("no endpoint"),
        "{msg}"
    );
}

#[tokio::test]
async fn a_server_only_file_is_read_from_the_server() {
    let server = MockServer::start().await;
    let f = Files::new(&server).await;
    f.serve_artifacts(
        &server,
        200,
        json!({"id": f.id, "artifacts": [
            artifact_in("x.log", "pipeline", "build_checks"),
            artifact_in("h1.log", "uploaded", "uploads"),
        ]}),
    )
    .await;
    f.serve_file(&server, "build_checks", "x.log", "checks\n")
        .await;
    f.serve_file(&server, "uploads", "h1.log", "result\n").await;

    let out = call(
        &f.session,
        "report_file_read",
        json!({"path": "build_checks/x.log"}),
    )
    .await;
    assert_eq!(out["content"], "checks\n");
    assert_eq!(out["source"], "server");
    assert_eq!(out["total_lines"], 1);

    let out = call(
        &f.session,
        "report_file_read",
        json!({"path": "results/h1.log"}),
    )
    .await;
    assert_eq!(out["content"], "result\n");
    assert_eq!(out["source"], "server");
}

#[tokio::test]
async fn the_committed_copy_wins_over_the_pipeline_install_log() {
    let server = MockServer::start().await;
    let f = Files::new(&server).await;
    f.serve_artifacts(
        &server,
        200,
        json!({"id": f.id, "artifacts": [
            artifact_in("h.log", "pipeline", "install_logs"),
            artifact_in("h.log", "uploaded", "uploads"),
        ]}),
    )
    .await;
    f.serve_file(&server, "uploads", "h.log", "tester\n").await;
    Mock::given(method("GET"))
        .and(path(format!(
            "/reports/{}/artifacts/install_logs/h.log",
            f.id
        )))
        .respond_with(ResponseTemplate::new(200).set_body_string("pipeline\n"))
        .expect(0)
        .mount(&server)
        .await;

    let out = call(
        &f.session,
        "report_file_read",
        json!({"path": "install_logs/h.log"}),
    )
    .await;
    assert_eq!(out["content"], "tester\n");
}

#[tokio::test]
async fn a_server_read_is_bounded_by_the_input_cap() {
    let server = MockServer::start().await;
    let f = Files::with_input_cap(&server, 4).await;
    f.serve_artifacts(
        &server,
        200,
        json!({"id": f.id, "artifacts": [artifact_in("h1.log", "uploaded", "uploads")]}),
    )
    .await;
    Mock::given(method("GET"))
        .and(path(format!("/reports/{}/artifacts/uploads/h1.log", f.id)))
        .and(header("range", "bytes=0-4"))
        .respond_with(ResponseTemplate::new(206).set_body_string("abcde"))
        .expect(1)
        .mount(&server)
        .await;

    let out = call(
        &f.session,
        "report_file_read",
        json!({"path": "results/h1.log"}),
    )
    .await;
    let content = out["content"].as_str().unwrap();
    assert!(content.starts_with("abcd\n…["), "{content}");
    assert!(
        content.contains("source read stopped at 4 bytes"),
        "{content}"
    );
}

#[tokio::test]
async fn a_server_read_honours_the_line_window() {
    let server = MockServer::start().await;
    let f = Files::new(&server).await;
    f.serve_artifacts(
        &server,
        200,
        json!({"id": f.id, "artifacts": [artifact_in("h1.log", "uploaded", "uploads")]}),
    )
    .await;
    f.serve_file(&server, "uploads", "h1.log", "l1\nl2\nl3\n")
        .await;

    let out = call(
        &f.session,
        "report_file_read",
        json!({"path": "results/h1.log", "offset": 2, "limit": 1}),
    )
    .await;
    assert_eq!(out["content"], "l2\n");
    assert_eq!(out["returned_lines"], 1);
    assert_eq!(out["source"], "server");
}

#[tokio::test]
async fn a_name_the_server_does_not_list_is_not_fetched() {
    let server = MockServer::start().await;
    let f = Files::new(&server).await;
    f.serve_artifacts(
        &server,
        200,
        json!({"id": f.id, "artifacts": [
            artifact_in("other.log", "uploaded", "uploads"),
            artifact_in("h.log", "pipeline", "install_logs"),
        ]}),
    )
    .await;
    Mock::given(method("GET"))
        .and(wiremock::matchers::path_regex(r"/artifacts/[^/]+/[^/]+$"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    // Absent by name, and present only in a directory that path cannot map to.
    for rel in ["results/c.log", "results/h.log"] {
        let msg = refusal(&f.session, "report_file_read", json!({"path": rel})).await;
        assert!(msg.contains("no such file"), "{rel}: {msg}");
    }
}

#[tokio::test]
async fn a_file_that_vanishes_between_listing_and_fetch_is_not_found() {
    let server = MockServer::start().await;
    let f = Files::new(&server).await;
    f.serve_artifacts(
        &server,
        200,
        json!({"id": f.id, "artifacts": [artifact_in("h1.log", "uploaded", "uploads")]}),
    )
    .await;
    Mock::given(method("GET"))
        .and(path(format!("/reports/{}/artifacts/uploads/h1.log", f.id)))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    let msg = refusal(
        &f.session,
        "report_file_read",
        json!({"path": "results/h1.log"}),
    )
    .await;
    assert!(msg.contains("no such file"), "{msg}");
}

#[tokio::test]
async fn a_report_that_is_generating_asks_for_a_retry() {
    let server = MockServer::start().await;
    let f = Files::new(&server).await;
    f.serve_artifacts(
        &server,
        200,
        json!({"id": f.id, "artifacts": [artifact_in("h1.log", "uploaded", "uploads")]}),
    )
    .await;
    Mock::given(method("GET"))
        .and(path(format!("/reports/{}/artifacts/uploads/h1.log", f.id)))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;

    let msg = refusal(
        &f.session,
        "report_file_read",
        json!({"path": "results/h1.log"}),
    )
    .await;
    assert!(msg.contains("generating") && msg.contains("retry"), "{msg}");
}

#[tokio::test]
async fn a_busy_server_is_not_reported_as_generating() {
    let server = MockServer::start().await;
    let f = Files::new(&server).await;
    f.serve_artifacts(
        &server,
        200,
        json!({"id": f.id, "artifacts": [artifact_in("h1.log", "uploaded", "uploads")]}),
    )
    .await;
    Mock::given(method("GET"))
        .and(path(format!("/reports/{}/artifacts/uploads/h1.log", f.id)))
        .respond_with(ResponseTemplate::new(503).set_body_json(json!({"error": "busy"})))
        .mount(&server)
        .await;

    let msg = refusal(
        &f.session,
        "report_file_read",
        json!({"path": "results/h1.log"}),
    )
    .await;
    assert!(msg.contains("committing") && msg.contains("retry"), "{msg}");
    assert!(!msg.contains("generating"), "{msg}");
}

/// The listing's 400 reason is TeReGen's text, and it reaches the refusal.
#[tokio::test]
async fn a_rejected_listing_reason_is_sanitized_in_the_refusal() {
    let server = MockServer::start().await;
    let f = Files::new(&server).await;
    f.serve_artifacts(&server, 400, json!({"error": "bad \u{9b}2J\u{202e}id"}))
        .await;

    let msg = refusal(
        &f.session,
        "report_file_read",
        json!({"path": "results/b.log"}),
    )
    .await;
    assert!(
        msg.contains("server listing failed: the server rejects this id: bad id"),
        "{msg:?}"
    );
    assert!(!msg.contains(['\u{9b}', '\u{202e}']), "{msg:?}");
}

#[tokio::test]
async fn a_missing_file_stays_not_found_when_the_server_cannot_answer() {
    let server = MockServer::start().await;
    let f = Files::new(&server).await;
    f.serve_artifacts(&server, 503, json!({"error": "busy"}))
        .await;

    let msg = refusal(
        &f.session,
        "report_file_read",
        json!({"path": "results/b.log"}),
    )
    .await;
    assert!(msg.contains("no such file"), "{msg}");
}

#[tokio::test]
async fn file_tool_arguments_are_checked() {
    let server = MockServer::start().await;
    let f = Files::new(&server).await;

    for (name, kwargs, needle) in [
        ("report_files", json!({"bogus": 1}), "bogus"),
        ("report_file_read", json!({}), "`path` is required"),
        (
            "report_file_read",
            json!({"path": "checkers.log", "bogus": 1}),
            "bogus",
        ),
        (
            "report_file_read",
            json!({"path": "checkers.log", "offset": 0}),
            "offset must be >= 1",
        ),
        (
            "report_file_read",
            json!({"path": "checkers.log", "limit": -1}),
            "limit must be >= 0",
        ),
        (
            "report_file_read",
            json!({"path": "checkers.log", "limit": "2"}),
            "limit must be an integer",
        ),
    ] {
        let msg = refusal(&f.session, name, kwargs).await;
        assert!(msg.contains(needle), "{name}: {msg}");
    }
}

/// A host whose log holds one entry per `(command, stdout, stderr, exit)`.
async fn logged_target(host: &str, entries: &[(&str, &str, &str, i16)]) -> mtui_hosts::Target {
    use mtui_hosts::{MockConnection, Target};
    use mtui_types::enums::TargetState;
    use mtui_types::hostlog::CommandLog;

    let conn = entries
        .iter()
        .fold(MockConnection::new(host), |c, (cmd, out, err, code)| {
            c.with_response(*cmd, CommandLog::new(*cmd, *out, *err, *code, 2))
        });
    let mut group = mtui_hosts::HostsGroup::new(
        vec![Target::with_connection(
            host,
            TargetState::Enabled,
            Box::new(conn),
        )],
        false,
    );
    for (cmd, ..) in entries {
        group.run(*cmd).await;
    }
    group.remove(host).unwrap()
}

/// [`loaded`] with `targets` on the report, plus `OTHER` holding host `h9`
/// when `other` is set.
async fn loaded_with_logs(targets: Vec<mtui_hosts::Target>, other: bool) -> Arc<McpSession> {
    let session = McpSession::new(Config::default());
    {
        let mut guard = session.session().lock().await;
        if other {
            let mut sibling = report(&guard, OTHER, Some(MAINTENANCE_OBS));
            let h9 = logged_target("h9", &[("uname -m", "s390x\n", "", 0)]).await;
            sibling.base_mut().targets = mtui_hosts::HostsGroup::new(vec![h9], false);
            guard.templates.add(Box::new(sibling));
        }
        let mut report = report(&guard, RRID, Some(MAINTENANCE_OBS));
        report.base_mut().targets = mtui_hosts::HostsGroup::new(targets, false);
        guard.templates.add(Box::new(report));
        guard.templates.set_active(RRID);
    }
    session
}

async fn two_logged_hosts() -> Vec<mtui_hosts::Target> {
    vec![
        logged_target(
            "h1",
            &[
                ("rpm -q kernel", "kernel-a\n", "", 0),
                (
                    "uname -m | grep x",
                    "x86_64\nline2\nline3\nline4\n",
                    "warn: a\n",
                    3,
                ),
            ],
        )
        .await,
        logged_target("h2", &[("uname -m | grep x", "aarch64\n", "", 1)]).await,
    ]
}

async fn regression_comment(session: &McpSession) -> Value {
    call(
        session,
        "report_section_read",
        json!({"section": "testing"}),
    )
    .await["data"]["regression"]["comment"]
        .clone()
}

#[tokio::test]
async fn a_log_reference_writes_each_hosts_entry_verbatim_and_in_order() {
    let session = loaded_with_logs(two_logged_hosts().await, false).await;
    let comment = "before {{log:h1:2}}\n{{log:h2:1}}\nafter";
    call(
        &session,
        "report_section_write",
        json!({"section": "testing", "value": {"regression": {"verdict": "PASSED", "comment": comment}}}),
    )
    .await;

    assert_eq!(
        regression_comment(&session).await,
        "before \n```text\nh1 (log:h1:2)\n$ uname -m | grep x\nx86_64\nline2\nline3\nline4\n\
         [stderr]\nwarn: a\n[exit code 3, runtime 2 s, seal 10d8649bd8e1f7f0]\n```\n\
         ```text\nh2 (log:h2:1)\n$ uname -m | grep x\naarch64\n[exit code 1, runtime 2 s, seal c794fe06af2bb0b6]\n```\nafter"
    );
    let (document, dirty) = state(&session, RRID).await;
    assert!(dirty);
    assert!(!document.contains("{{log:"), "{document}");
}

#[tokio::test]
async fn a_log_reference_quotes_the_start_time() {
    use mtui_hosts::{MockConnection, Target};
    use mtui_types::enums::TargetState;
    use mtui_types::hostlog::CommandLog;
    use std::time::{Duration, UNIX_EPOCH};
    let at = UNIX_EPOCH + Duration::from_millis(1_797_071_467_412);
    let conn = MockConnection::new("h1").with_response(
        "uname -m",
        CommandLog::new("uname -m", "x86_64\n", "", 0, 2).with_started(at),
    );
    let mut group = mtui_hosts::HostsGroup::new(
        vec![Target::with_connection(
            "h1",
            TargetState::Enabled,
            Box::new(conn),
        )],
        false,
    );
    group.run("uname -m").await;
    let session = loaded_with_logs(vec![group.remove("h1").unwrap()], false).await;
    call(
        &session,
        "report_section_write",
        json!({"section": "testing", "value": {"regression": {"verdict": "PASSED", "comment": "see {{log:h1:1}}"}}}),
    )
    .await;
    let comment = regression_comment(&session).await;
    let text = comment.as_str().unwrap();
    let block = mtui_types::report_document::lint::sealed(
        "h1 (log:h1:1)\n$ uname -m\nx86_64\n\
         [exit code 0, runtime 2 s, started 2026-12-12T10:31:07.412Z]\n",
    );
    assert!(text.ends_with(&format!("```text\n{block}```")), "{text}");
}

#[tokio::test]
async fn a_log_reference_to_output_holding_a_nul_writes_it_as_hex() {
    let nul = char::from_u32(0).unwrap();
    let out = format!("unconfined{nul}");
    let session = loaded_with_logs(
        vec![
            logged_target(
                "h1",
                &[("cat /proc/self/attr/current", out.as_str(), "", 0)],
            )
            .await,
        ],
        false,
    )
    .await;
    call(
        &session,
        "report_field_write",
        json!({"pointer": "/testing/regression/comment", "value": "{{log:h1:1}}"}),
    )
    .await;

    let comment = regression_comment(&session).await;
    let text = comment.as_str().unwrap();
    assert!(text.contains("unconfined\\x00\n"), "{text}");
    assert!(!text.contains(nul), "{text}");
    assert!(state(&session, RRID).await.1);
}

#[tokio::test]
async fn a_trimmed_reference_marks_the_cut_lines() {
    let session = loaded_with_logs(two_logged_hosts().await, false).await;
    for (reference, kept, seal) in [
        (
            "{{log:h1:2:tail=1}}",
            "[... 3 lines cut by mtui ...]\nline4\n",
            "6c72f770e54bea96",
        ),
        (
            "{{log:h1:2:lines=2-3}}",
            "[... 1 line cut by mtui ...]\nline2\nline3\n[... 1 line cut by mtui ...]\n",
            "5fdb52fc9945b856",
        ),
        (
            "{{log:h1:2:head=1}}",
            "x86_64\n[... 3 lines cut by mtui ...]\n",
            "577cdba81b486eb4",
        ),
    ] {
        call(
            &session,
            "report_section_write",
            json!({"section": "testing", "value": {"regression": {"verdict": "PASSED", "comment": reference}}}),
        )
        .await;
        assert_eq!(
            regression_comment(&session).await,
            format!(
                "```text\nh1 (log:h1:2)\n$ uname -m | grep x\n{kept}[stderr]\nwarn: a\n\
                 [exit code 3, runtime 2 s, seal {seal}]\n```"
            ),
            "{reference}"
        );
    }
}

#[tokio::test]
async fn an_unresolvable_reference_refuses_every_writer_and_writes_nothing() {
    let session = loaded_with_logs(two_logged_hosts().await, true).await;
    let (document, _) = state(&session, RRID).await;
    let section = |text: &str| {
        (
            "report_section_write",
            json!({"section": "testing", "template": RRID,
                   "value": {"regression": {"verdict": "PASSED", "comment": format!("ok {{{{log:h1:1}}}} {text}")}}}),
        )
    };
    let cases = [
        (section("{{log:nohost:1}}"), "{{log:nohost:1}}"),
        (section("{{log:h1:3}}"), "{{log:h1:3}}"),
        (section("{{log:h9:1}}"), "{{log:h9:1}}"),
        (section("{{log:h1:0}}"), "{{log:h1:0}}"),
        (section("{{log:h1:1:tail=x}}"), "{{log:h1:1:tail=x}}"),
        (section("{{log:h1:1:lines=5-9}}"), "{{log:h1:1:lines=5-9}}"),
        (section("{{log:h1:1"), "{{log:h1:1"),
        (
            (
                "report_field_write",
                json!({"pointer": "/testing/regression/comment", "value": "{{log:h1:9}}", "template": RRID}),
            ),
            "{{log:h1:9}}",
        ),
        (
            (
                "report_issue_write",
                json!({"issue_id": "bnc#1276308", "template": RRID, "value": {
                    "comment": "{{log:h2:2}}", "reproducer": null, "severity": "major",
                    "status": null, "title": "SLES 15 SP7 - Add patches from smc-tools 1.8.8"}}),
            ),
            "{{log:h2:2}}",
        ),
        (
            (
                "report_new_issue_write",
                json!({"issue_id": "bsc#1", "title": "t", "comment": "{{log:h2}}", "template": RRID}),
            ),
            "{{log:h2}}",
        ),
        (
            (
                "report_section_write",
                json!({"section": "testing", "template": RRID, "value": {"regression": {
                    "verdict": "PASSED", "comment": "ok", "{{log:h1:1}}": "x"}}}),
            ),
            "object key {{log:h1:1}}",
        ),
    ];
    for ((tool, kwargs), reference) in cases {
        let msg = refusal(&session, tool, kwargs).await;
        assert!(msg.contains(reference), "{tool}: {msg}");
        assert_eq!(
            state(&session, RRID).await,
            (document.clone(), false),
            "{tool} {reference} changed the document"
        );
    }
}

#[tokio::test]
async fn the_resolved_references_reach_issue_and_new_issue_text() {
    let session = loaded_with_logs(two_logged_hosts().await, false).await;
    let block = "```text\nh2 (log:h2:1)\n$ uname -m | grep x\naarch64\n[exit code 1, runtime 2 s, seal c794fe06af2bb0b6]\n```";
    call(
        &session,
        "report_issue_write",
        json!({"issue_id": "bnc#1276308", "value": {
            "comment": "{{log:h2:1}}", "reproducer": null, "severity": "major",
            "status": null, "title": "SLES 15 SP7 - Add patches from smc-tools 1.8.8"}}),
    )
    .await;
    let issue = call(
        &session,
        "report_issue_read",
        json!({"issue_id": "bnc#1276308"}),
    )
    .await;
    assert_eq!(issue["issue"]["comment"], block);

    call(
        &session,
        "report_new_issue_write",
        json!({"issue_id": "bsc#1", "title": "t", "comment": "{{log:h2:1}}"}),
    )
    .await;
    let filed = call(&session, "report_issue_read", json!({"issue_id": "bsc#1"})).await;
    assert_eq!(filed["issue"]["comment"], block);
}

#[tokio::test]
async fn a_removed_hosts_retained_log_resolves() {
    let session = loaded_with_logs(two_logged_hosts().await, false).await;
    let registry = mtui_core::register_all();
    session
        .run_command(
            &registry,
            "remove_host",
            &["-t".to_owned(), "h2".to_owned()],
        )
        .await
        .expect("remove_host");
    call(
        &session,
        "report_section_write",
        json!({"section": "testing", "value": {"regression": {"verdict": "PASSED", "comment": "{{log:h2:1}}"}}}),
    )
    .await;
    assert_eq!(
        regression_comment(&session).await,
        "```text\nh2 (log:h2:1)\n$ uname -m | grep x\naarch64\n[exit code 1, runtime 2 s, seal c794fe06af2bb0b6]\n```"
    );
}

#[tokio::test]
async fn an_entry_over_the_input_budget_is_refused() {
    let mut config = Config::default();
    config.mcp_max_input_bytes = 64;
    let session = McpSession::new(config);
    {
        let mut guard = session.session().lock().await;
        let mut report = report(&guard, RRID, Some(MAINTENANCE_OBS));
        report.base_mut().targets = mtui_hosts::HostsGroup::new(two_logged_hosts().await, false);
        guard.templates.add(Box::new(report));
        guard.templates.set_active(RRID);
    }
    let (document, _) = state(&session, RRID).await;
    let msg = refusal(
        &session,
        "report_section_write",
        json!({"section": "testing", "value": {"regression": {"verdict": "PASSED", "comment": "{{log:h1:2}}"}}}),
    )
    .await;
    assert!(
        msg.contains("{{log:h1:2}}") && msg.contains("tail="),
        "{msg}"
    );
    assert_eq!(state(&session, RRID).await, (document, false));
}

#[tokio::test]
async fn a_field_write_stores_the_expanded_entry() {
    let session = loaded_with_logs(two_logged_hosts().await, false).await;
    call(
        &session,
        "report_field_write",
        json!({"pointer": "/testing/regression/comment", "value": "see {{log:h2:1}}"}),
    )
    .await;
    assert_eq!(
        regression_comment(&session).await,
        "see \n```text\nh2 (log:h2:1)\n$ uname -m | grep x\naarch64\n[exit code 1, runtime 2 s, seal c794fe06af2bb0b6]\n```"
    );
}

#[tokio::test]
async fn a_disabled_hosts_reference_is_refused_and_nothing_is_written() {
    let session = loaded_with_logs(two_logged_hosts().await, false).await;
    session
        .session()
        .lock()
        .await
        .with_report_mut(RRID, |r| {
            r.base_mut()
                .targets
                .get_mut("h2")
                .unwrap()
                .set_state(mtui_types::enums::TargetState::Disabled);
        })
        .unwrap();
    let (document, _) = state(&session, RRID).await;
    let msg = refusal(
        &session,
        "report_section_write",
        json!({"section": "testing", "value": {"regression": {"verdict": "PASSED", "comment": "{{log:h2:1}}"}}}),
    )
    .await;
    assert_eq!(msg, "log reference {{log:h2:1}}: host h2 is disabled");
    assert_eq!(state(&session, RRID).await, (document, false));
}

#[tokio::test]
async fn a_reference_to_an_unloaded_templates_host_names_itself() {
    let session = loaded_with_logs(two_logged_hosts().await, true).await;
    let registry = mtui_core::register_all();
    for (command, args) in [
        ("remove_host", vec!["-T", RRID, "-t", "h2"]),
        ("unload", vec![RRID]),
    ] {
        let args: Vec<String> = args.into_iter().map(str::to_owned).collect();
        session
            .run_command(&registry, command, &args)
            .await
            .unwrap_or_else(|e| panic!("{command}: {e:?}"));
    }
    let (document, _) = state(&session, OTHER).await;
    let msg = refusal(
        &session,
        "report_section_write",
        json!({"section": "testing", "template": OTHER,
               "value": {"regression": {"verdict": "PASSED", "comment": "{{log:h2:1}}"}}}),
    )
    .await;
    assert_eq!(
        msg,
        "log reference {{log:h2:1}}: host h2 has no command log in SUSE:Maintenance:2:2"
    );
    assert_eq!(state(&session, OTHER).await, (document, false));
}

/// A host a reference names is client text: its refusal quotes it cleaned
/// and bounded.
#[tokio::test]
async fn an_unknown_hosts_refusal_is_one_bounded_line() {
    let session = loaded_with_logs(two_logged_hosts().await, false).await;
    let write = |host: String| {
        json!({"section": "testing",
               "value": {"regression": {"verdict": "PASSED", "comment": format!("{{{{log:{host}:1}}}}")}}})
    };
    let msg = refusal(
        &session,
        "report_section_write",
        write("h\u{1b}[2J9".to_owned()),
    )
    .await;
    assert_eq!(
        msg,
        "log reference {{log:h9:1}}: host h9 has no command log in SUSE:Maintenance:1:1"
    );

    let msg = refusal(&session, "report_section_write", write("h".repeat(5000))).await;
    assert!(msg.contains(mtui_types::sanitize::TRUNCATION_MARK), "{msg}");
    assert!(msg.len() < 400, "{}", msg.len());
}

/// A block may land only in a comment field, whichever writer carries it.
/// Mutation caught: dropping the pointer check expands into each of these.
#[tokio::test]
async fn a_reference_outside_a_comment_field_is_refused_by_every_writer() {
    let session = loaded_with_logs(two_logged_hosts().await, false).await;
    let (document, _) = state(&session, RRID).await;
    let mut issues = call(
        &session,
        "report_section_read",
        json!({"section": "issues"}),
    )
    .await["data"]
        .clone();
    issues["bnc#1276308"]["title"] = json!("see {{log:h2:1}}");
    let issue = issues["bnc#1276308"].clone();
    let cases = [
        (
            "report_new_issue_write",
            json!({"issue_id": "bsc#1", "title": "see {{log:h2:1}}", "comment": "{{log:h2:1}}"}),
            "/issues/bsc#1/title",
        ),
        (
            "report_issue_write",
            json!({"issue_id": "bnc#1276308", "value": issue}),
            "/issues/bnc#1276308/title",
        ),
        (
            "report_field_write",
            json!({"pointer": "/issues/bnc#1276308/title", "value": "see {{log:h2:1}}"}),
            "/issues/bnc#1276308/title",
        ),
        (
            "report_section_write",
            json!({"section": "issues", "value": issues}),
            "/issues/bnc#1276308/title",
        ),
        (
            "report_field_write",
            json!({"pointer": "/people/reviewer/name", "value": "{{log:h2:1}}"}),
            "/people/reviewer/name",
        ),
    ];
    for (tool, kwargs, pointer) in cases {
        assert_eq!(
            refusal(&session, tool, kwargs).await,
            format!(
                "{pointer} contains `{{{{log:`; references are expanded in comment fields \
                 only, as a title, a name or a fixed word is one line"
            ),
            "{tool}"
        );
        assert_eq!(
            state(&session, RRID).await,
            (document.clone(), false),
            "{tool} {pointer} changed the document"
        );
    }
}

const PIPELINE_TITLE: &str = "smc-tools: {{log:h1:1}} printed literally";

/// [`loaded_with_logs`] whose pipeline issue title holds a resolvable
/// `{{log:` reference.
async fn loaded_with_a_referencing_title() -> Arc<McpSession> {
    let session = loaded_with_logs(two_logged_hosts().await, false).await;
    let raw = MAINTENANCE_OBS.replace(
        "SLES 15 SP7 - Add patches from smc-tools 1.8.8",
        PIPELINE_TITLE,
    );
    session
        .session()
        .lock()
        .await
        .with_report_mut(RRID, |r| r.base_mut().document = Some(raw.parse().unwrap()))
        .unwrap();
    session
}

async fn issue_title(session: &McpSession) -> Value {
    call(
        session,
        "report_issue_read",
        json!({"issue_id": "bnc#1276308"}),
    )
    .await["issue"]["title"]
        .clone()
}

/// A title sent back as read is not the tester's text: it is neither refused
/// nor expanded. Mutations caught: judging every string refuses the write;
/// expanding every string rewrites the title.
#[tokio::test]
async fn an_issue_write_changing_only_its_comment_keeps_a_referencing_title() {
    let session = loaded_with_a_referencing_title().await;
    let mut issue = call(
        &session,
        "report_issue_read",
        json!({"issue_id": "bnc#1276308"}),
    )
    .await["issue"]
        .clone();
    issue["comment"] = json!("{{log:h2:1}}");
    call(
        &session,
        "report_issue_write",
        json!({"issue_id": "bnc#1276308", "value": issue}),
    )
    .await;

    assert_eq!(issue_title(&session).await, PIPELINE_TITLE);
    let comment = call(
        &session,
        "report_issue_read",
        json!({"issue_id": "bnc#1276308"}),
    )
    .await["issue"]["comment"]
        .clone();
    assert_eq!(
        comment,
        "```text\nh2 (log:h2:1)\n$ uname -m | grep x\naarch64\n[exit code 1, runtime 2 s, seal c794fe06af2bb0b6]\n```"
    );
}

#[tokio::test]
async fn a_section_write_changing_only_a_comment_keeps_a_referencing_title() {
    let session = loaded_with_a_referencing_title().await;
    let mut issues = call(
        &session,
        "report_section_read",
        json!({"section": "issues"}),
    )
    .await["data"]
        .clone();
    issues["bnc#1276308"]["comment"] = json!("checked");
    call(
        &session,
        "report_section_write",
        json!({"section": "issues", "value": issues}),
    )
    .await;

    assert_eq!(issue_title(&session).await, PIPELINE_TITLE);
    let (document, dirty) = state(&session, RRID).await;
    assert!(dirty);
    assert!(document.contains(r#""comment":"checked""#), "{document}");
}

/// [`loaded_with_logs`] whose document is `raw`, edited by `edit` first.
async fn loaded_with_document(raw: &str, edit: impl FnOnce(&mut Value)) -> Arc<McpSession> {
    let session = loaded_with_logs(two_logged_hosts().await, false).await;
    let mut doc: Value = serde_json::from_str(raw).unwrap();
    edit(&mut doc);
    session
        .session()
        .lock()
        .await
        .with_report_mut(RRID, |r| {
            r.base_mut().document = Some(serde_json::from_value(doc).unwrap());
        })
        .unwrap();
    session
}

/// Removing a filed bug moves the next one up a place, where it is still
/// paired with its stored entry by `id`; a bug filed in the same write is
/// new text. Mutations caught: pairing by index expands the next bug's stored
/// comment against the current log, or refuses its stored title as newly
/// written.
#[tokio::test]
async fn removing_a_filed_bug_keeps_the_next_ones_stored_reference() {
    let title = "second {{log:h1:1}} regression";
    let second = json!({"id": "bsc#99999", "title": title, "comment": "see {{log:h2:1}}"});
    let session = loaded_with_document(MAINTENANCE_NEW_ISSUES, |doc| {
        doc["issues"]["bsc#99999"] = json!({
            "title": title, "comment": "see {{log:h2:1}}",
            "new": true, "reproducer": null, "status": null
        });
        doc["new_issues"]
            .as_array_mut()
            .unwrap()
            .push(second.clone());
    })
    .await;
    let read = call(
        &session,
        "report_section_read",
        json!({"section": "new_issues"}),
    )
    .await["data"]
        .clone();
    assert_eq!(read[1], second);

    call(
        &session,
        "report_section_write",
        json!({"section": "new_issues", "value": [
            read[1].clone(),
            {"id": "bsc#1", "title": "third", "comment": "{{log:h1:1}}"},
        ]}),
    )
    .await;

    let after = call(
        &session,
        "report_section_read",
        json!({"section": "new_issues"}),
    )
    .await["data"]
        .clone();
    let filed = json!({"id": "bsc#1", "title": "third",
        "comment": "```text\nh1 (log:h1:1)\n$ rpm -q kernel\nkernel-a\n[exit code 0, runtime 2 s, seal e96096f218fe93ef]\n```"});
    assert_eq!(after, json!([filed, second]));
}

/// A field write names its one field, so its value is the writer's text even
/// when it equals the stored one. Mutations caught: keeping text equal to the
/// stored one leaves the placeholder `commit` refuses, and lets it stand in a
/// title.
#[tokio::test]
async fn a_field_write_of_the_stored_text_is_judged_as_written() {
    let session = loaded_with_document(MAINTENANCE_OBS, |doc| {
        doc["comment"] = json!("see {{log:h2:1}}");
    })
    .await;
    call(
        &session,
        "report_field_write",
        json!({"pointer": "/comment", "value": "see {{log:h2:1}}"}),
    )
    .await;
    let (document, _) = state(&session, RRID).await;
    let document: Value = serde_json::from_str(&document).unwrap();
    assert_eq!(
        document["comment"],
        "see \n```text\nh2 (log:h2:1)\n$ uname -m | grep x\naarch64\n[exit code 1, runtime 2 s, seal c794fe06af2bb0b6]\n```"
    );

    let session = loaded_with_a_referencing_title().await;
    let (document, _) = state(&session, RRID).await;
    let msg = refusal(
        &session,
        "report_field_write",
        json!({"pointer": "/issues/bnc#1276308/title", "value": PIPELINE_TITLE}),
    )
    .await;
    assert_eq!(
        msg,
        "/issues/bnc#1276308/title contains `{{log:`; references are expanded in comment \
         fields only, as a title, a name or a fixed word is one line"
    );
    assert_eq!(state(&session, RRID).await, (document, false));
}

/// A new-issue write names one filed bug, so its `title` and `comment` are
/// the writer's text even when they equal the stored ones. Mutation caught:
/// keeping text equal to the stored one leaves the placeholder `commit`
/// refuses, and lets one stand in a title.
#[tokio::test]
async fn a_new_issue_write_of_the_stored_text_is_judged_as_written() {
    let session = loaded_with_document(MAINTENANCE_NEW_ISSUES, |doc| {
        doc["issues"]["bsc#999"]["comment"] = json!("see {{log:h2:1}}");
        doc["new_issues"][0]["comment"] = json!("see {{log:h2:1}}");
    })
    .await;
    call(
        &session,
        "report_new_issue_write",
        json!({"issue_id": "bsc#999", "title": "regression in foo", "comment": "see {{log:h2:1}}"}),
    )
    .await;
    let filed = call(
        &session,
        "report_issue_read",
        json!({"issue_id": "bsc#999"}),
    )
    .await;
    assert_eq!(
        filed["issue"]["comment"],
        "see \n```text\nh2 (log:h2:1)\n$ uname -m | grep x\naarch64\n[exit code 1, runtime 2 s, seal c794fe06af2bb0b6]\n```"
    );

    let title = "regression {{log:h1:1}} in foo";
    let session = loaded_with_document(MAINTENANCE_NEW_ISSUES, |doc| {
        doc["issues"]["bsc#999"]["title"] = json!(title);
        doc["new_issues"][0]["title"] = json!(title);
    })
    .await;
    let (document, _) = state(&session, RRID).await;
    let msg = refusal(
        &session,
        "report_new_issue_write",
        json!({"issue_id": "bsc#999", "title": title, "comment": "checked"}),
    )
    .await;
    assert_eq!(
        msg,
        "/issues/bsc#999/title contains `{{log:`; references are expanded in comment \
         fields only, as a title, a name or a fixed word is one line"
    );
    assert_eq!(state(&session, RRID).await, (document, false));
}

/// A session whose one report keeps its working directory in `dir`.
async fn loaded_in(dir: &std::path::Path) -> Arc<McpSession> {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    {
        let mut guard = session.session().lock().await;
        guard
            .with_report_mut(RRID, |r| {
                r.base_mut().path = Some(dir.join("log"));
                r.base_mut().document_etag = Some("\"e1\"".to_owned());
            })
            .unwrap();
    }
    session
}

#[tokio::test]
async fn a_write_saves_the_document_beside_the_report() {
    let tmp = tempfile::tempdir().unwrap();
    let session = loaded_in(tmp.path()).await;

    let written = call(
        &session,
        "report_section_write",
        json!({"section": "verdict", "value": "PASSED"}),
    )
    .await;

    assert!(written.get("unsaved").is_none(), "{written}");
    let saved: Value = serde_json::from_slice(
        &std::fs::read(tmp.path().join(mtui_testreport::uncommitted::FILE_NAME)).unwrap(),
    )
    .unwrap();
    assert_eq!(saved["etag"], "\"e1\"");
    assert_eq!(saved["document"]["verdict"], "PASSED");
}

#[cfg(unix)]
#[tokio::test]
async fn a_write_that_cannot_be_saved_says_so() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir(tmp.path().join(mtui_testreport::uncommitted::LOCK_NAME)).unwrap();
    let session = loaded_in(tmp.path()).await;

    let written = call(
        &session,
        "report_section_write",
        json!({"section": "verdict", "value": "PASSED"}),
    )
    .await;

    let unsaved = written["unsaved"].as_str().unwrap_or_default();
    assert!(
        unsaved.contains(mtui_testreport::uncommitted::LOCK_NAME)
            && unsaved.contains("in memory only"),
        "{written}"
    );
    assert_eq!(written["dirty"], true);
}

#[tokio::test]
async fn a_write_over_a_pending_saved_copy_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let session = loaded_in(tmp.path()).await;
    let path = tmp.path().join(mtui_testreport::uncommitted::FILE_NAME);
    {
        let mut guard = session.session().lock().await;
        guard
            .with_report_mut(RRID, |r| {
                r.base_mut().pending_uncommitted = Some(mtui_testreport::PendingEdits {
                    path: path.clone(),
                    saved: Err("unread".to_owned()),
                });
            })
            .unwrap();
    }
    let (before, _) = state(&session, RRID).await;

    let msg = refusal(
        &session,
        "report_section_write",
        json!({"section": "verdict", "value": "PASSED"}),
    )
    .await;

    assert!(msg.contains("--restore-uncommitted"), "{msg}");
    assert_eq!(state(&session, RRID).await.0, before);
    assert!(!path.exists());
}

/// The loaded document of `session`'s report with `verdict` set to PASSED, as
/// an earlier run saved it on the server copy `etag`.
async fn saved_passed(session: &McpSession, etag: &str) -> mtui_testreport::SavedEdits {
    let guard = session.session().lock().await;
    let doc = guard
        .with_report(RRID, |r| r.base().document.clone().unwrap())
        .unwrap();
    mtui_testreport::SavedEdits {
        saved_at: "2026-12-09T10:00:00Z".to_owned(),
        etag: Some(etag.to_owned()),
        writer: mtui_testreport::uncommitted::this_writer().clone(),
        document: doc
            .with_section(
                mtui_types::report_document::Section::Verdict,
                json!("PASSED"),
            )
            .unwrap(),
    }
}

/// Leaves `saved` waiting in `session`'s report, as a load that found it
/// does: pending, or held by another running mtui.
async fn waiting(
    session: &McpSession,
    path: &std::path::Path,
    saved: Result<mtui_testreport::SavedEdits, &str>,
    held: bool,
) {
    let pending = mtui_testreport::PendingEdits {
        path: path.to_owned(),
        saved: saved.map(Box::new).map_err(str::to_owned),
    };
    let mut guard = session.session().lock().await;
    guard
        .with_report_mut(RRID, |r| {
            let base = r.base_mut();
            if held {
                base.held_uncommitted = Some(pending);
            } else {
                base.pending_uncommitted = Some(pending);
                base.document_dirty = true;
            }
        })
        .unwrap();
}

#[tokio::test]
async fn the_saved_section_reads_beside_the_loaded_one() {
    for (etag, restorable) in [("\"older\"", false), ("\"e1\"", true)] {
        let tmp = tempfile::tempdir().unwrap();
        let session = loaded_in(tmp.path()).await;
        let path = tmp.path().join(mtui_testreport::uncommitted::FILE_NAME);
        let saved = saved_passed(&session, etag).await;
        waiting(&session, &path, Ok(saved), false).await;

        let read = call(
            &session,
            "report_section_read",
            json!({"section": "verdict", "source": "uncommitted"}),
        )
        .await;

        assert_eq!(read["data"], "PASSED", "{read}");
        assert_eq!(read["source"], "uncommitted");
        assert_eq!(read["differs"], true);
        assert_eq!(read["differing"], json!(["verdict"]));
        assert_eq!(read["saved_at"], "2026-12-09T10:00:00Z");
        assert_eq!(read["restorable"], restorable, "{etag}");

        let local = call(
            &session,
            "report_section_read",
            json!({"section": "verdict"}),
        )
        .await;
        assert_eq!(local["data"], Value::Null);
        assert!(local.get("source").is_none(), "{local}");
    }
}

#[tokio::test]
async fn reading_the_saved_copy_changes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let session = loaded_in(tmp.path()).await;
    let path = tmp.path().join(mtui_testreport::uncommitted::FILE_NAME);
    std::fs::write(&path, b"planted").unwrap();
    let saved = saved_passed(&session, "\"older\"").await;
    waiting(&session, &path, Ok(saved), false).await;
    let before = state(&session, RRID).await;

    call(
        &session,
        "report_section_read",
        json!({"section": "verdict", "source": "uncommitted"}),
    )
    .await;
    call(
        &session,
        "report_issue_read",
        json!({"source": "uncommitted"}),
    )
    .await;
    call(
        &session,
        "report_field_read",
        json!({"pointer": "/verdict", "source": "uncommitted"}),
    )
    .await;

    assert_eq!(state(&session, RRID).await, before);
    let guard = session.session().lock().await;
    assert!(
        guard
            .with_report(RRID, |r| r.base().pending_uncommitted.is_some())
            .unwrap()
    );
    assert_eq!(std::fs::read(&path).unwrap(), b"planted");
    assert!(
        !tmp.path()
            .join(mtui_testreport::uncommitted::LOCK_NAME)
            .exists()
    );
}

#[tokio::test]
async fn an_unchanged_section_reads_as_not_differing() {
    let tmp = tempfile::tempdir().unwrap();
    let session = loaded_in(tmp.path()).await;
    let saved = saved_passed(&session, "\"older\"").await;
    waiting(&session, &tmp.path().join("saved"), Ok(saved), false).await;

    let read = call(
        &session,
        "report_section_read",
        json!({"section": "comment", "source": "uncommitted"}),
    )
    .await;

    assert_eq!(read["differs"], false, "{read}");
    assert_eq!(read["differing"], json!(["verdict"]));
}

#[tokio::test]
async fn no_saved_copy_refuses_the_uncommitted_source() {
    let tmp = tempfile::tempdir().unwrap();
    let session = loaded_in(tmp.path()).await;

    for (tool, args) in [
        (
            "report_section_read",
            json!({"section": "verdict", "source": "uncommitted"}),
        ),
        ("report_issue_read", json!({"source": "uncommitted"})),
        (
            "report_field_read",
            json!({"pointer": "/verdict", "source": "uncommitted"}),
        ),
    ] {
        let msg = refusal(&session, tool, args).await;
        assert_eq!(
            msg,
            "no uncommitted edits from an earlier run are waiting for \
             SUSE:Maintenance:46455:423390; the loaded document (source \"local\") is the only copy",
            "{tool}"
        );
    }
}

#[tokio::test]
async fn a_held_copy_is_not_read() {
    let tmp = tempfile::tempdir().unwrap();
    let session = loaded_in(tmp.path()).await;
    let path = tmp.path().join(mtui_testreport::uncommitted::FILE_NAME);
    let saved = saved_passed(&session, "\"e1\"").await;
    waiting(&session, &path, Ok(saved), true).await;

    let msg = refusal(
        &session,
        "report_section_read",
        json!({"section": "verdict", "source": "uncommitted"}),
    )
    .await;

    assert!(msg.contains("belong to another running mtui"), "{msg}");
    assert!(msg.contains(&path.display().to_string()), "{msg}");
    assert!(!msg.contains("PASSED"), "{msg}");
}

#[tokio::test]
async fn an_unreadable_copy_refuses_with_its_reason() {
    let tmp = tempfile::tempdir().unwrap();
    let session = loaded_in(tmp.path()).await;
    let path = tmp.path().join(mtui_testreport::uncommitted::FILE_NAME);
    waiting(&session, &path, Err("larger than 8 MiB"), false).await;

    let msg = refusal(
        &session,
        "report_issue_read",
        json!({"issue_id": "bnc#1276308", "source": "uncommitted"}),
    )
    .await;

    assert!(msg.contains("larger than 8 MiB"), "{msg}");
    assert!(msg.contains("discard_authored"), "{msg}");
}

#[tokio::test]
async fn saved_issues_list_and_read_with_differs() {
    let tmp = tempfile::tempdir().unwrap();
    let session = loaded_in(tmp.path()).await;
    session
        .session()
        .lock()
        .await
        .with_report_mut(RRID, |r| {
            r.base_mut().document = Some(MAINTENANCE_NEW_ISSUES.parse().unwrap());
        })
        .unwrap();
    let mut saved = saved_passed(&session, "\"older\"").await;
    let mut issue = saved
        .document
        .section(mtui_types::report_document::Section::Issues)
        .unwrap()["bnc#1276308"]
        .clone();
    issue["comment"] = json!("reproduced, fixed");
    saved.document = saved.document.with_issue("bnc#1276308", issue).unwrap();
    waiting(&session, &tmp.path().join("saved"), Ok(saved), false).await;

    let list = call(
        &session,
        "report_issue_read",
        json!({"source": "uncommitted"}),
    )
    .await;
    assert_eq!(list["source"], "uncommitted");
    assert_eq!(list["saved_at"], "2026-12-09T10:00:00Z");
    let differs: Vec<(String, bool)> = list["issues"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            (
                i["id"].as_str().unwrap().to_owned(),
                i["differs"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        differs,
        [
            ("bnc#1276308".to_owned(), true),
            ("bsc#999".to_owned(), false)
        ]
    );

    let one = call(
        &session,
        "report_issue_read",
        json!({"issue_id": "bnc#1276308", "source": "uncommitted"}),
    )
    .await;
    assert_eq!(one["issue"]["comment"], "reproduced, fixed", "{one}");
    assert_eq!(one["differs"], true);
    let same = call(
        &session,
        "report_issue_read",
        json!({"issue_id": "bsc#999", "source": "uncommitted"}),
    )
    .await;
    assert_eq!(same["differs"], false, "{same}");

    let msg = refusal(
        &session,
        "report_issue_read",
        json!({"issue_id": "bsc#1", "source": "uncommitted"}),
    )
    .await;
    assert_eq!(msg, "no issue \"bsc#1\" in the saved copy");
}

#[tokio::test]
async fn an_unknown_source_is_refused() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;

    let msg = refusal(
        &session,
        "report_section_read",
        json!({"section": "verdict", "source": "server"}),
    )
    .await;

    assert_eq!(
        msg,
        "`source` must be `local` or `uncommitted` (got \"server\")"
    );
}

/// The save runs after the session mutex is released: while it is stuck on
/// the lock file (a FIFO with no reader), the session can be locked.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_saves_with_the_session_unlocked() {
    use std::time::{Duration, Instant};
    let tmp = tempfile::tempdir().unwrap();
    let fifo = tmp.path().join(mtui_testreport::uncommitted::LOCK_NAME);
    nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
    let session = loaded_in(tmp.path()).await;

    let writer = {
        let session = Arc::clone(&session);
        tokio::spawn(async move {
            try_call(
                &session,
                "report_section_write",
                json!({"section": "verdict", "value": "PASSED"}),
            )
            .await
        })
    };
    // Applied (dirty) while the save still waits on the FIFO, and the session
    // lockable meanwhile.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut unlocked_while_saving = false;
    while Instant::now() < deadline && !writer.is_finished() {
        if let Ok(guard) =
            tokio::time::timeout(Duration::from_millis(50), session.session().lock()).await
        {
            let dirty = guard
                .with_report(RRID, |r| r.base().document_dirty)
                .unwrap();
            drop(guard);
            if dirty && !writer.is_finished() {
                unlocked_while_saving = true;
                break;
            }
        }
        tokio::task::yield_now().await;
    }
    // Lets the stuck open finish, so the save and the test end either way.
    let reader = std::thread::spawn(move || std::fs::File::open(&fifo));
    let reply = tokio::time::timeout(Duration::from_secs(10), writer)
        .await
        .expect("the write finishes once the FIFO has a reader");
    drop(reader.join());

    assert!(
        unlocked_while_saving,
        "the session stayed locked during the save"
    );
    assert!(reply.unwrap().is_ok());
}

// ---- report_field_read / over-cap section and issue reads -------------- //

/// A session with the `MAINTENANCE_OBS` report active under output cap `cap`.
async fn loaded_capped(cap: usize) -> Arc<McpSession> {
    let mut config = Config::default();
    config.mcp_max_output_bytes = cap;
    let session = McpSession::new(config);
    {
        let mut guard = session.session().lock().await;
        let report = report(&guard, RRID, Some(MAINTENANCE_OBS));
        guard.templates.add(Box::new(report));
        guard.templates.set_active(RRID);
    }
    session
}

async fn set_field(session: &McpSession, pointer: &str, text: &str) {
    call(
        session,
        "report_field_write",
        json!({"pointer": pointer, "value": text}),
    )
    .await;
}

/// Reads `pointer` page by page from line 1, returning the pages.
async fn pages(session: &McpSession, pointer: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let mut offset = 1;
    loop {
        let page = call(
            session,
            "report_field_read",
            json!({"pointer": pointer, "offset": offset}),
        )
        .await;
        let next = page.get("next_offset").and_then(Value::as_u64);
        out.push(page);
        match next {
            Some(n) => offset = n,
            None => return out,
        }
        assert!(out.len() < 100, "paging does not end");
    }
}

/// Reads `pointer` of the saved copy page by page, resuming cut lines by byte.
async fn saved_pages(session: &McpSession, pointer: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let (mut offset, mut byte) = (1, 0);
    loop {
        let page = call(
            session,
            "report_field_read",
            json!({"pointer": pointer, "offset": offset, "byte": byte, "source": "uncommitted"}),
        )
        .await;
        let next = page.get("next_offset").and_then(Value::as_u64);
        byte = page.get("next_byte").and_then(Value::as_u64).unwrap_or(0);
        out.push(page);
        match next {
            Some(n) => offset = n,
            None => return out,
        }
        assert!(out.len() < 200, "paging does not end");
    }
}

/// Follows a stub of the saved copy to the text it names.
async fn follow_saved_stub(session: &McpSession, stub: &Value) -> String {
    assert_eq!(stub["elided"], true, "{stub}");
    assert_eq!(stub["source"], "uncommitted", "{stub}");
    let pointer = stub["pointer"].as_str().unwrap();
    saved_pages(session, pointer)
        .await
        .iter()
        .map(|p| p["content"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn a_saved_field_pages_from_the_saved_copy() {
    let cap = 400;
    let tmp = tempfile::tempdir().unwrap();
    let session = loaded_capped(cap).await;
    let text: String = (0..100)
        .map(|i| format!("line {i:03} of the saved comment\n"))
        .collect();
    let mut saved = saved_passed(&session, "\"older\"").await;
    saved.document = saved
        .document
        .with_section(mtui_types::report_document::Section::Comment, json!(text))
        .unwrap();
    waiting(&session, &tmp.path().join("saved"), Ok(saved), false).await;

    let pages = saved_pages(&session, "/comment").await;
    assert!(pages.len() > 1, "{} page(s)", pages.len());
    let mut joined = String::new();
    for page in &pages {
        assert!(page.to_string().len() <= cap, "{page}");
        assert_eq!(page["source"], "uncommitted", "{page}");
        assert_eq!(page["differs"], true, "{page}");
        assert!(page.get("revision").is_none(), "{page}");
        joined.push_str(page["content"].as_str().unwrap());
    }
    assert_eq!(joined, text);

    let local = call(
        &session,
        "report_field_read",
        json!({"pointer": "/comment"}),
    )
    .await;
    assert!(local.get("source").is_none(), "{local}");
    assert_ne!(local.get("content"), Some(&json!(text)), "{local}");

    let same = call(
        &session,
        "report_field_read",
        json!({"pointer": "/review", "source": "uncommitted"}),
    )
    .await;
    assert_eq!(same["differs"], false, "{same}");
    assert!(same["value"].is_object(), "{same}");

    let msg = refusal(
        &session,
        "report_field_read",
        json!({"pointer": "/nowhere", "source": "uncommitted"}),
    )
    .await;
    assert_eq!(msg, "no value at /nowhere in the saved copy");
}

/// A cut page fills its budget, so it is the one that needs room for `source` and `differs`.
#[tokio::test]
async fn a_cut_saved_line_keeps_every_page_in_budget() {
    let cap = 400;
    let tmp = tempfile::tempdir().unwrap();
    let session = loaded_capped(cap).await;
    let line = "ř".repeat(3000);
    let mut saved = saved_passed(&session, "\"older\"").await;
    saved.document = saved
        .document
        .with_section(mtui_types::report_document::Section::Comment, json!(line))
        .unwrap();
    waiting(&session, &tmp.path().join("saved"), Ok(saved), false).await;

    let pages = saved_pages(&session, "/comment").await;
    assert!(pages.len() > 1, "{} page(s)", pages.len());
    let mut joined = String::new();
    for page in &pages {
        assert!(
            page.to_string().len() <= cap,
            "{} bytes: {page}",
            page.to_string().len()
        );
        joined.push_str(page["content"].as_str().unwrap());
    }
    assert_eq!(joined, line);
}

#[tokio::test]
async fn an_over_budget_saved_section_elides_to_stubs_of_the_saved_copy() {
    let cap = 2_000;
    let tmp = tempfile::tempdir().unwrap();
    let session = loaded_capped(cap).await;
    let big = "x".repeat(10_000);
    let mut saved = saved_passed(&session, "\"older\"").await;
    saved.document = saved
        .document
        .with_section(mtui_types::report_document::Section::Comment, json!(big))
        .unwrap();
    waiting(&session, &tmp.path().join("saved"), Ok(saved), false).await;

    let read = call(
        &session,
        "report_section_read",
        json!({"section": "comment", "source": "uncommitted"}),
    )
    .await;

    assert!(read.to_string().len() <= cap, "{read}");
    assert_eq!(read["source"], "uncommitted", "{read}");
    assert_eq!(read["elided"], json!(["/comment"]), "{read}");
    assert_eq!(
        read["data"],
        json!({"elided": true, "pointer": "/comment", "bytes": 10_000, "lines": 1, "source": "uncommitted"})
    );
    let note = read["note"].as_str().unwrap();
    assert!(note.contains("source \"uncommitted\""), "{note}");
    assert_eq!(follow_saved_stub(&session, &read["data"]).await, big);
}

#[tokio::test]
async fn an_over_budget_saved_issue_elides_to_stubs_of_the_saved_copy() {
    let cap = 2_000;
    let tmp = tempfile::tempdir().unwrap();
    let session = loaded_capped(cap).await;
    let big = "x".repeat(10_000);
    let mut saved = saved_passed(&session, "\"older\"").await;
    let mut issue = saved
        .document
        .section(mtui_types::report_document::Section::Issues)
        .unwrap()["bnc#1276308"]
        .clone();
    issue["comment"] = json!(big);
    saved.document = saved.document.with_issue("bnc#1276308", issue).unwrap();
    waiting(&session, &tmp.path().join("saved"), Ok(saved), false).await;

    let read = call(
        &session,
        "report_issue_read",
        json!({"issue_id": "bnc#1276308", "source": "uncommitted"}),
    )
    .await;

    assert!(read.to_string().len() <= cap, "{read}");
    assert_eq!(
        read["elided"],
        json!(["/issues/bnc#1276308/comment"]),
        "{read}"
    );
    assert_eq!(
        follow_saved_stub(&session, &read["issue"]["comment"]).await,
        big
    );
}

#[tokio::test]
async fn an_over_budget_saved_container_field_elides_to_stubs_of_the_saved_copy() {
    let cap = 2_000;
    let tmp = tempfile::tempdir().unwrap();
    let session = loaded_capped(cap).await;
    let big = "x".repeat(10_000);
    let mut saved = saved_passed(&session, "\"older\"").await;
    let mut issue = saved
        .document
        .section(mtui_types::report_document::Section::Issues)
        .unwrap()["bnc#1276308"]
        .clone();
    issue["comment"] = json!(big);
    saved.document = saved.document.with_issue("bnc#1276308", issue).unwrap();
    waiting(&session, &tmp.path().join("saved"), Ok(saved), false).await;

    let read = call(
        &session,
        "report_field_read",
        json!({"pointer": "/issues/bnc#1276308", "source": "uncommitted"}),
    )
    .await;

    assert!(read.to_string().len() <= cap, "{read}");
    assert_eq!(read["source"], "uncommitted", "{read}");
    assert_eq!(read["differs"], true, "{read}");
    assert!(read.get("revision").is_none(), "{read}");
    assert_eq!(
        read["elided"],
        json!(["/issues/bnc#1276308/comment"]),
        "{read}"
    );
    assert_eq!(
        follow_saved_stub(&session, &read["value"]["comment"]).await,
        big
    );
}

/// A cut reply of the saved copy still says it is the saved copy, and its
/// notice points the next read at it.
#[tokio::test]
async fn a_cut_saved_container_value_keeps_source_and_differs() {
    let tmp = tempfile::tempdir().unwrap();
    let session = loaded_capped(300).await;
    let saved = saved_passed(&session, "\"older\"").await;
    waiting(&session, &tmp.path().join("saved"), Ok(saved), false).await;

    let read = call(
        &session,
        "report_field_read",
        json!({"pointer": "/review", "source": "uncommitted"}),
    )
    .await;

    assert_eq!(read["truncated"], true, "{read}");
    assert_eq!(read["source"], "uncommitted", "{read}");
    assert_eq!(read["differs"], false, "{read}");
    let content = read["content"].as_str().unwrap();
    assert!(
        content.ends_with(
            "report_field_read with source \"uncommitted\"), or raise [mcp] max_output_bytes]"
        ),
        "{content}"
    );

    let local = call(&session, "report_field_read", json!({"pointer": "/review"})).await;
    assert_eq!(local["truncated"], true, "{local}");
    assert!(local.get("source").is_none(), "{local}");
    assert!(
        local["content"]
            .as_str()
            .unwrap()
            .ends_with("report_field_read), or raise [mcp] max_output_bytes]"),
        "{local}"
    );
}
/// A client's `source` or `issue_id` comes back cleaned and bounded.
#[tokio::test]
async fn refusals_echo_client_text_cleaned_and_bounded() {
    let tmp = tempfile::tempdir().unwrap();
    let session = loaded_in(tmp.path()).await;
    let saved = saved_passed(&session, "\"older\"").await;
    waiting(&session, &tmp.path().join("saved"), Ok(saved), false).await;

    for bad in ["a".repeat(5_000), "\u{1b}[31mred\u{1b}[0m".to_owned()] {
        let msg = refusal(
            &session,
            "report_section_read",
            json!({"section": "verdict", "source": bad}),
        )
        .await;
        assert!(msg.len() < 200, "{} bytes: {msg:.200}", msg.len());
        assert!(!msg.contains("1b") && !msg.contains("[31m"), "{msg:.200}");

        let msg = refusal(
            &session,
            "report_issue_read",
            json!({"issue_id": bad, "source": "uncommitted"}),
        )
        .await;
        assert!(msg.len() < 200, "{} bytes: {msg:.200}", msg.len());
        assert!(!msg.contains("1b") && !msg.contains("[31m"), "{msg:.200}");
    }
}

#[tokio::test]
async fn field_pages_concatenate_to_the_stored_text() {
    let session = loaded_capped(100_000).await;
    let mut text: String = (0..9000)
        .map(|i| format!("žluťoučký kůň {i:05} úpěl ďábelské ódy\n"))
        .collect();
    text.push_str("no final newline");
    assert!(text.len() > 250_000);
    set_field(&session, "/review/build_log/comment", &text).await;

    let pages = pages(&session, "/review/build_log/comment").await;
    assert!(pages.len() > 2, "{} page(s)", pages.len());
    let mut joined = String::new();
    let mut expected_offset = 1;
    for page in &pages {
        assert_eq!(page["offset"], expected_offset);
        assert_eq!(page["total_lines"], 9001);
        assert_eq!(page["size"], text.len());
        assert!(page.get("truncated").is_none(), "{page}");
        assert!(page.to_string().len() <= 100_000);
        joined.push_str(page["content"].as_str().unwrap());
        expected_offset += page["returned_lines"].as_u64().unwrap();
    }
    assert_eq!(expected_offset, 9002);
    assert_eq!(joined, text);
}

#[tokio::test]
async fn the_field_page_budget_counts_escaped_bytes() {
    let cap = 4096;
    let session = loaded_capped(cap).await;
    let text = "\"\n".repeat(5000);
    set_field(&session, "/review/source/comment", &text).await;

    let pages = pages(&session, "/review/source/comment").await;
    let joined: String = pages
        .iter()
        .map(|p| {
            assert!(p.to_string().len() <= cap, "{} bytes", p.to_string().len());
            p["content"].as_str().unwrap().to_owned()
        })
        .collect();
    assert_eq!(joined, text);
}

#[tokio::test]
async fn a_field_line_over_the_budget_is_cut_at_a_char_boundary() {
    let cap = 4096;
    let session = loaded_capped(cap).await;
    let text = format!("short\na{}\ntail", "ř".repeat(5000));
    set_field(&session, "/review/source/comment", &text).await;

    let page = call(
        &session,
        "report_field_read",
        json!({"pointer": "/review/source/comment", "offset": 2}),
    )
    .await;
    assert_eq!(page["cut_line"], 2);
    assert_eq!(page["truncated"], true);
    assert_eq!(page["returned_lines"], 0);
    assert_eq!(page["next_offset"], 2);
    let content = page["content"].as_str().unwrap();
    assert_eq!(page["next_byte"], content.len());
    let rest = content.strip_prefix('a').expect("the line's start");
    assert!(rest.len() > 1000, "{} bytes", rest.len());
    assert!(rest.chars().all(|c| c == 'ř'), "{content:?}");
    assert!(page.to_string().len() <= cap);
}

/// Reads `pointer` from line 1 byte 0, following `next_offset`/`next_byte`.
async fn byte_pages(session: &McpSession, pointer: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let (mut offset, mut byte) = (1, 0);
    loop {
        let page = call(
            session,
            "report_field_read",
            json!({"pointer": pointer, "offset": offset, "byte": byte}),
        )
        .await;
        let next = page.get("next_offset").and_then(Value::as_u64);
        byte = page.get("next_byte").and_then(Value::as_u64).unwrap_or(0);
        out.push(page);
        match next {
            Some(n) => offset = n,
            None => return out,
        }
        assert!(out.len() < 200, "paging does not end");
    }
}

#[tokio::test]
async fn a_single_line_field_pages_whole_by_byte() {
    let cap = 16_384;
    let session = loaded_capped(cap).await;
    let text = "příliš \"žluťoučký\" kůň úpěl ďábelské ódy; ".repeat(6000);
    assert!(text.len() > 300_000 && !text.contains('\n'));
    set_field(&session, "/review/build_log/comment", &text).await;

    let pages = byte_pages(&session, "/review/build_log/comment").await;
    assert!(pages.len() > 10, "{} page(s)", pages.len());
    let mut joined = String::new();
    for page in &pages {
        assert!(
            page.to_string().len() <= cap,
            "{} bytes",
            page.to_string().len()
        );
        let content = page["content"].as_str().unwrap();
        // A cut page stops within one escaped char of its budget.
        if page.get("next_byte").is_some() {
            let escaped = serde_json::to_string(content).unwrap().len() - 2;
            assert!(escaped + 6 > cap - 512, "{escaped} escaped bytes");
        }
        joined.push_str(content);
    }
    let last = pages.last().unwrap();
    assert!(last.get("next_byte").is_none(), "{last}");
    assert_eq!(last["returned_lines"], 1);
    assert_eq!(joined, text);
}

#[tokio::test]
async fn a_byte_off_a_char_boundary_or_past_the_line_is_refused() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    set_field(&session, "/review/source/comment", "ab\nřř").await;

    let msg = refusal(
        &session,
        "report_field_read",
        json!({"pointer": "/review/source/comment", "offset": 2, "byte": 1}),
    )
    .await;
    assert!(
        msg.contains("byte 1 is not on a character boundary of line 2"),
        "{msg}"
    );
    let msg = refusal(
        &session,
        "report_field_read",
        json!({"pointer": "/review/source/comment", "offset": 1, "byte": 4}),
    )
    .await;
    assert!(
        msg.contains("byte 4 is at or past the end of line 1 (3 bytes)"),
        "{msg}"
    );
    let msg = refusal(
        &session,
        "report_field_read",
        json!({"pointer": "/review/source/comment", "offset": 1, "byte": 3}),
    )
    .await;
    assert!(
        msg.contains("byte 3 is at or past the end of line 1 (3 bytes)"),
        "{msg}"
    );
    let page = call(
        &session,
        "report_field_read",
        json!({"pointer": "/review/source/comment", "offset": 2, "byte": 2}),
    )
    .await;
    assert_eq!(page["content"], "ř");
    assert!(page.get("next_offset").is_none(), "{page}");
}

#[tokio::test]
async fn a_field_read_windows_and_refusals() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    set_field(&session, "/review/source/comment", "a\nb\nc\n").await;

    let page = call(
        &session,
        "report_field_read",
        json!({"pointer": "/review/source/comment", "offset": 2, "limit": 1}),
    )
    .await;
    assert_eq!(page["content"], "b\n");
    assert_eq!(page["returned_lines"], 1);
    assert_eq!(page["total_lines"], 3);
    assert_eq!(page["next_offset"], 3);

    let last = call(
        &session,
        "report_field_read",
        json!({"pointer": "/review/source/comment", "offset": 3}),
    )
    .await;
    assert_eq!(last["content"], "c\n");
    assert!(last.get("next_offset").is_none(), "{last}");

    let past = call(
        &session,
        "report_field_read",
        json!({"pointer": "/review/source/comment", "offset": 9}),
    )
    .await;
    assert_eq!(past["content"], "");
    assert_eq!(past["returned_lines"], 0);
    assert!(past.get("next_offset").is_none(), "{past}");

    let flag = call(
        &session,
        "report_field_read",
        json!({"pointer": "/review/source/new_version_or_package"}),
    )
    .await;
    assert_eq!(flag["value"], true);
    assert!(flag.get("content").is_none(), "{flag}");

    let msg = refusal(
        &session,
        "report_field_read",
        json!({"pointer": "/review/nope"}),
    )
    .await;
    assert!(
        msg.contains("no value at /review/nope in this report"),
        "{msg}"
    );
    let msg = refusal(
        &session,
        "report_field_read",
        json!({"pointer": "/review/source/comment", "offset": 0}),
    )
    .await;
    assert!(msg.contains("offset must be >= 1 (got 0)"), "{msg}");
}

#[tokio::test]
async fn an_over_cap_section_read_keeps_its_json_and_stubs_only_the_largest_field() {
    let session = loaded_capped(100_000).await;
    let big = "x".repeat(120_000);
    let small = "y".repeat(10_000);
    set_field(&session, "/review/build_log/comment", &big).await;
    set_field(&session, "/review/source/comment", &small).await;

    let out = call(
        &session,
        "report_section_read",
        json!({"section": "review"}),
    )
    .await;
    assert!(
        out.to_string().len() <= 100_000,
        "{} bytes",
        out.to_string().len()
    );
    assert_eq!(out["section"], "review");
    assert_eq!(out["truncated"], true);
    assert!(out["size"].as_u64().unwrap() > 130_000);
    assert_eq!(out["elided"], json!(["/review/build_log/comment"]));
    assert_eq!(
        out["data"]["build_log"]["comment"],
        json!({"elided": true, "pointer": "/review/build_log/comment", "bytes": 120_000, "lines": 1})
    );
    assert_eq!(out["data"]["source"]["comment"], small);
    assert_eq!(out["data"]["build_log"]["test_suite_passed"], true);
    let note = out["note"].as_str().unwrap();
    assert!(note.contains("report_field_read"), "{note}");
    assert!(note.contains("max_output_bytes=100000"), "{note}");
}

#[tokio::test]
async fn an_over_cap_issue_read_stubs_the_large_comment() {
    let session = loaded_capped(100_000).await;
    set_field(
        &session,
        "/issues/bnc#1276308/comment",
        &"z".repeat(120_000),
    )
    .await;

    let out = call(
        &session,
        "report_issue_read",
        json!({"issue_id": "bnc#1276308"}),
    )
    .await;
    assert_eq!(out["truncated"], true);
    assert_eq!(out["elided"], json!(["/issues/bnc#1276308/comment"]));
    assert_eq!(out["issue"]["comment"]["elided"], true);
    assert_eq!(
        out["issue"]["title"],
        "SLES 15 SP7 - Add patches from smc-tools 1.8.8"
    );
}

#[tokio::test]
async fn a_stub_written_back_is_refused_and_the_document_is_unchanged() {
    let session = loaded_capped(100_000).await;
    set_field(&session, "/review/build_log/comment", &"x".repeat(120_000)).await;
    set_field(
        &session,
        "/issues/bnc#1276308/comment",
        &"z".repeat(120_000),
    )
    .await;
    let (before, _) = state(&session, RRID).await;

    let section = call(
        &session,
        "report_section_read",
        json!({"section": "review"}),
    )
    .await;
    let msg = refusal(
        &session,
        "report_section_write",
        json!({"section": "review", "value": section["data"]}),
    )
    .await;
    assert!(
        msg.contains(
            "value holds the stub of an elided field at /review/build_log/comment from a truncated read"
        ),
        "{msg}"
    );

    let issue = call(
        &session,
        "report_issue_read",
        json!({"issue_id": "bnc#1276308"}),
    )
    .await;
    let msg = refusal(
        &session,
        "report_issue_write",
        json!({"issue_id": "bnc#1276308", "value": issue["issue"]}),
    )
    .await;
    assert!(
        msg.contains("value holds the stub of an elided field at /issues/bnc#1276308/comment"),
        "{msg}"
    );
    assert_eq!(state(&session, RRID).await.0, before);
}

/// The stub's pointer is built from the client's own keys.
#[tokio::test]
async fn a_stub_under_a_hostile_key_is_quoted_on_one_line() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let msg = refusal(
        &session,
        "report_section_write",
        json!({"section": "testing",
               "value": {"a\u{1b}[2J\nb": {"elided": true}}}),
    )
    .await;
    assert!(
        msg.starts_with("value holds the stub of an elided field at /testing/a b from"),
        "{msg:?}"
    );
}

#[tokio::test]
async fn an_under_cap_section_read_is_unchanged() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    // A leaf longer than its stub, so an elision that ignored the cap would stub it.
    let comment = "looks fine ".repeat(50);
    set_field(&session, "/review/source/comment", &comment).await;
    let out = call(
        &session,
        "report_section_read",
        json!({"section": "review"}),
    )
    .await;
    let mut doc: Value = serde_json::from_str(MAINTENANCE_OBS).unwrap();
    doc["review"]["source"]["comment"] = json!(comment);
    let expected = json!({
        "id": doc["id"],
        "revision": out["revision"],
        "section": "review",
        "data": doc["review"],
    });
    assert_eq!(out.to_string(), expected.to_string());
}

#[tokio::test]
async fn a_field_read_refuses_a_non_field_pointer_and_an_empty_window() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    for pointer in ["", "review/source/comment"] {
        let msg = refusal(&session, "report_field_read", json!({"pointer": pointer})).await;
        assert!(msg.contains("is not a field pointer"), "{pointer:?}: {msg}");
    }
    let msg = refusal(
        &session,
        "report_field_read",
        json!({"pointer": "/review/source/comment", "limit": 0}),
    )
    .await;
    assert!(msg.contains("limit must be >= 1 (got 0)"), "{msg}");
}

#[tokio::test]
async fn every_field_page_under_a_small_cap_keeps_its_paging_keys() {
    let cap = 400;
    let session = loaded_capped(cap).await;
    let text: String = (0..100)
        .map(|i| format!("line {i:03} of the field\n"))
        .collect();
    set_field(&session, "/review/source/comment", &text).await;

    let pages = pages(&session, "/review/source/comment").await;
    let mut joined = String::new();
    for (i, page) in pages.iter().enumerate() {
        assert!(page.to_string().len() <= cap, "{page}");
        assert!(page["revision"].is_string(), "{page}");
        if i + 1 < pages.len() {
            assert!(page.get("next_offset").is_some(), "{page}");
        }
        joined.push_str(page["content"].as_str().unwrap());
    }
    assert_eq!(joined, text);

    // A cut page fills its budget, so it is the one that needs the paging keys' room.
    let line = "ř".repeat(3000);
    set_field(&session, "/review/build_log/comment", &line).await;
    let pages = byte_pages(&session, "/review/build_log/comment").await;
    let mut joined = String::new();
    for (i, page) in pages.iter().enumerate() {
        assert!(page.to_string().len() <= cap, "{page}");
        assert!(page["revision"].is_string(), "{page}");
        if i + 1 < pages.len() {
            assert!(page.get("next_byte").is_some(), "{page}");
        }
        joined.push_str(page["content"].as_str().unwrap());
    }
    assert_eq!(joined, line);

    let tiny = loaded_capped(150).await;
    set_field(&tiny, "/review/source/comment", &text).await;
    let msg = refusal(
        &tiny,
        "report_field_read",
        json!({"pointer": "/review/source/comment"}),
    )
    .await;
    assert!(
        msg.contains(
            "max_output_bytes=150 cannot hold a page of /review/source/comment; raise [mcp] max_output_bytes"
        ),
        "{msg}"
    );
}

#[tokio::test]
async fn a_read_that_cannot_be_elided_to_fit_is_truncated_once() {
    let uncapped = loaded(Some(MAINTENANCE_OBS)).await;
    let full = call(
        &uncapped,
        "report_section_read",
        json!({"section": "update"}),
    )
    .await
    .to_string()
    .len();
    let capped = loaded_capped(200).await;
    let out = call(&capped, "report_section_read", json!({"section": "update"})).await;
    assert_eq!(out["size"], full);
    let content = out["content"].as_str().unwrap();
    assert_eq!(content.matches("…[truncated").count(), 1, "{content}");
}

#[tokio::test]
async fn an_over_cap_container_field_read_stubs_its_largest_text() {
    let cap = 20_000;
    let session = loaded_capped(cap).await;
    set_field(&session, "/review/source/comment", &"c".repeat(60_000)).await;

    let out = call(&session, "report_field_read", json!({"pointer": "/review"})).await;
    assert!(
        out.to_string().len() <= cap,
        "{} bytes",
        out.to_string().len()
    );
    assert_eq!(out["truncated"], true);
    assert_eq!(out["elided"], json!(["/review/source/comment"]));
    assert_eq!(out["value"]["source"]["comment"]["elided"], true);
    assert_eq!(out["value"]["source"]["new_version_or_package"], true);
}

// ---- refusal text ------------------------------------------------------- //

const MARK: &str = mtui_types::sanitize::TRUNCATION_MARK;

fn long() -> String {
    "x".repeat(5000)
}

/// One line, no terminal control, and nowhere near the 5000 characters sent.
fn assert_bounded(msg: &str) {
    assert!(!msg.contains(['\u{1b}', '\n']), "{msg:?}");
    assert!(msg.contains(MARK), "{msg}");
    assert!(msg.len() < 600, "{}", msg.len());
}

#[tokio::test]
async fn report_issue_read_bounds_the_unknown_issue_id() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let id = format!("bsc#{}", "9".repeat(5000));
    let msg = refusal(&session, "report_issue_read", json!({"issue_id": id})).await;
    assert!(msg.starts_with("no issue \"bsc#9"), "{msg}");
    assert_bounded(&msg);
}

#[tokio::test]
async fn report_field_read_bounds_a_bad_pointer() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let msg = refusal(&session, "report_field_read", json!({"pointer": long()})).await;
    assert!(msg.contains("is not a field pointer"), "{msg}");
    assert_bounded(&msg);

    let msg = refusal(
        &session,
        "report_field_read",
        json!({"pointer": "/review/\u{1b}[2J\nnope"}),
    )
    .await;
    assert_eq!(msg, "no value at /review/ nope in this report");
}

#[tokio::test]
async fn report_field_write_refusal_is_one_line() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let msg = refusal(
        &session,
        "report_field_write",
        json!({"pointer": "/bogus/\u{1b}[2J\nx", "value": 1}),
    )
    .await;
    assert!(!msg.contains(['\u{1b}', '\n']), "{msg:?}");
    assert!(msg.contains("/bogus/ x: names no section"), "{msg}");

    let msg = refusal(
        &session,
        "report_field_write",
        json!({"pointer": format!("/{}", long()), "value": 1}),
    )
    .await;
    assert_bounded(&msg);
}

#[tokio::test]
async fn a_non_string_argument_is_not_echoed_whole() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let msg = refusal(&session, "report_field_read", json!({"pointer": [long()]})).await;
    assert!(
        msg.starts_with("pointer must be a string, got [\"x"),
        "{msg}"
    );
    assert_bounded(&msg);

    let msg = refusal(
        &session,
        "report_field_read",
        json!({"pointer": "/review/source/comment", "offset": "9".repeat(5000)}),
    )
    .await;
    assert!(
        msg.starts_with("offset must be an integer, got \"9"),
        "{msg}"
    );
    assert_bounded(&msg);
}

#[tokio::test]
async fn report_file_read_bounds_the_path() {
    let server = MockServer::start().await;
    let f = Files::new(&server).await;
    f.serve_artifacts(&server, 200, json!({"id": f.id, "artifacts": []}))
        .await;

    for (rel, prefix) in [
        (format!("../{}", long()), "path \"../x"),
        (long(), "\"xxx"),
        (
            format!("install_logs/{}", long()),
            "no such file in the report directory: install_logs/x",
        ),
    ] {
        let msg = refusal(&f.session, "report_file_read", json!({"path": rel})).await;
        assert!(msg.starts_with(prefix), "{msg}");
        assert_bounded(&msg);
    }
}

#[tokio::test]
async fn an_unloaded_template_name_is_bounded() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let msg = refusal(
        &session,
        "report_section_read",
        json!({"section": "testing", "template": long()}),
    )
    .await;
    assert!(msg.starts_with("template x"), "{msg}");
    assert_bounded(&msg);
}

// ---- report_field_patch ------------------------------------------------- //

const REGRESSION: &str = "/testing/regression/comment";

async fn field_text(session: &McpSession, pointer: &str) -> String {
    let guard = session.session().lock().await;
    guard
        .with_report(RRID, |r| {
            let doc = serde_json::to_value(r.base().document.as_ref().unwrap()).unwrap();
            doc.pointer(pointer).unwrap().as_str().unwrap().to_owned()
        })
        .expect("report reachable")
}

/// A field over 112 KB, quoting a block of a host this session never had,
/// takes a one-sentence patch: the rest is byte-identical and no reference
/// in it is resolved again. Mutation caught: an offset slip. The match is
/// unique, so replacing every occurrence is the count tests' to catch.
#[tokio::test]
async fn a_sentence_in_a_large_field_is_patched_and_the_rest_kept_byte_for_byte() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let line = "glibc testsuite: no regressions on this host — ok.\n";
    let gone = "```text\ngone (log:gone:7)\n$ make check\nPASS\n[exit code 0, runtime 9 s]\n```\n";
    let sentence = "The locale archive was rebuilt before the run.";
    let prefix = format!("{gone}{}", line.repeat(1100));
    let suffix = line.repeat(1100);
    let stored = format!("{prefix}{sentence}\n{suffix}");
    assert!(stored.len() > 112_000, "{}", stored.len());
    set_field(&session, REGRESSION, &stored).await;

    let new = "The locale archive was rebuilt after the run.";
    let out = call(
        &session,
        "report_field_patch",
        json!({"pointer": REGRESSION, "old_text": sentence, "new_text": new}),
    )
    .await;

    let want = format!("{prefix}{new}\n{suffix}");
    assert_eq!(field_text(&session, REGRESSION).await, want);
    assert_eq!(
        out,
        json!({
            "id": out["id"],
            "pointer": REGRESSION,
            "section": "testing",
            "dirty": true,
            "replaced": 1,
            "at_lines": [1107],
            "size": want.len(),
            "total_lines": 2207,
            "blocks_removed": [],
            "blocks_added": [],
            "revision": revision(&session).await,
        })
    );
    assert!(state(&session, RRID).await.1);
}

/// Mutations caught: no count check, or a refusal that still writes.
#[tokio::test]
async fn an_absent_or_repeated_old_text_is_refused_and_nothing_changes() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    set_field(&session, REGRESSION, "needle a\nb\nneedle\nneedle c\n").await;
    {
        let mut guard = session.session().lock().await;
        guard
            .with_report_mut(RRID, |r| r.base_mut().document_dirty = false)
            .unwrap();
    }
    let before = state(&session, RRID).await;

    let cases = [
        (
            json!({"old_text": "needle", "new_text": "pin"}),
            format!(
                "old_text occurs 3 times in {REGRESSION}, at lines 1, 3, 4, not 1; nothing was \
                 changed. Add surrounding text until it is unique, or set expected_occurrences \
                 to 3 to replace every one"
            ),
        ),
        (
            json!({"old_text": "needle", "new_text": "pin", "expected_occurrences": 2}),
            format!(
                "old_text occurs 3 times in {REGRESSION}, at lines 1, 3, 4, not 2; nothing was \
                 changed. Add surrounding text until it is unique, or set expected_occurrences \
                 to 3 to replace every one"
            ),
        ),
        (
            json!({"old_text": "needle  a", "new_text": "pin"}),
            format!(
                "old_text does not occur in {REGRESSION} (27 bytes, 4 lines); nothing was \
                 changed. It must match byte for byte, spaces and line ends included: read the \
                 lines again with report_field_read"
            ),
        ),
    ];
    for (mut kwargs, want) in cases {
        kwargs["pointer"] = json!(REGRESSION);
        assert_eq!(refusal(&session, "report_field_patch", kwargs).await, want);
        assert_eq!(state(&session, RRID).await, before);
    }

    let out = call(
        &session,
        "report_field_patch",
        json!({"pointer": REGRESSION, "old_text": "needle", "new_text": "pin", "expected_occurrences": 3}),
    )
    .await;
    assert_eq!(out["replaced"], 3);
    assert_eq!(
        field_text(&session, REGRESSION).await,
        "pin a\nb\npin\npin c\n"
    );
}

#[tokio::test]
async fn patch_arguments_and_targets_are_checked() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    set_field(&session, REGRESSION, "text").await;
    let before = state(&session, RRID).await;
    let cases = [
        (
            json!({"pointer": REGRESSION, "new_text": "x"}),
            "give exactly one of old_text and old_block".to_owned(),
        ),
        (
            json!({"pointer": REGRESSION, "old_text": "t", "old_block": "h1:1", "new_text": "x"}),
            "give exactly one of old_text and old_block".to_owned(),
        ),
        (
            json!({"pointer": REGRESSION, "old_text": "t"}),
            "`new_text` is required".to_owned(),
        ),
        (
            json!({"pointer": REGRESSION, "old_text": "t", "new_text": "x", "expected_occurrences": 0}),
            "expected_occurrences must be >= 1 (got 0)".to_owned(),
        ),
        (
            json!({"pointer": REGRESSION, "old_block": "h1", "new_text": "x"}),
            "old_block must be <host>:<n>, as the block's header names it (log:<host>:<n>)"
                .to_owned(),
        ),
        (
            json!({"pointer": REGRESSION, "old_text": "", "new_text": "x"}),
            "old_text is empty; to set the whole field use report_field_write".to_owned(),
        ),
        (
            json!({"pointer": REGRESSION, "old_text": "text", "new_text": "text"}),
            "old_text and new_text are equal; nothing to change".to_owned(),
        ),
        (
            json!({"pointer": "/testing/install/comment", "old_text": "t", "new_text": "x"}),
            "/testing/install/comment holds no text to patch; set it with report_field_write"
                .to_owned(),
        ),
        (
            json!({"pointer": "/update/rating", "old_text": "t", "new_text": "x"}),
            "/update/rating: read-only: the pipeline or export owns it, and the report editor \
             shows it read-only"
                .to_owned(),
        ),
        (
            json!({"pointer": REGRESSION, "old_block": "h1:1", "new_text": ""}),
            format!("{REGRESSION} quotes no block of h1 entry 1; it quotes: none"),
        ),
    ];
    for (kwargs, want) in cases {
        assert_eq!(
            refusal(&session, "report_field_patch", kwargs.clone()).await,
            want,
            "{kwargs}"
        );
        assert_eq!(state(&session, RRID).await, before, "{kwargs}");
    }
}

/// Mutations caught: a block span short of or past its fences, and the
/// four-backtick fence read as closed by the ``` in its output.
#[tokio::test]
async fn old_block_removes_exactly_one_quoted_block() {
    let session = loaded_with_logs(
        vec![
            logged_target(
                "h1",
                &[
                    ("cat notes", "has ``` inside\n", "", 0),
                    ("uname -m", "x86_64\n", "", 0),
                ],
            )
            .await,
        ],
        false,
    )
    .await;
    set_field(
        &session,
        REGRESSION,
        "before\n{{log:h1:1}}\n{{log:h1:2}}\nafter",
    )
    .await;
    let written = field_text(&session, REGRESSION).await;
    assert!(written.contains("````text\nh1 (log:h1:1)"), "{written}");
    let second = "```text\nh1 (log:h1:2)\n$ uname -m\nx86_64\n\
                  [exit code 0, runtime 2 s, seal e78ef50f47c2ec8c]\n```";

    let out = call(
        &session,
        "report_field_patch",
        json!({"pointer": REGRESSION, "old_block": "h1:1", "new_text": ""}),
    )
    .await;
    assert_eq!(
        field_text(&session, REGRESSION).await,
        format!("before\n{second}\nafter")
    );
    assert_eq!(out["blocks_removed"], json!(["h1:1"]));
    assert_eq!(out["blocks_added"], json!([]));
}

/// A reference spliced mid-line gets lines of its own, so the block reads
/// back as the one a whole-field write stores. Mutation caught: no seam
/// line break, which leaves the fence mid-line and no block found.
#[tokio::test]
async fn a_reference_patched_in_mid_line_is_quoted_as_a_whole_write_quotes_it() {
    use mtui_types::report_document::lint::quoted_blocks;

    let session = loaded_with_logs(two_logged_hosts().await, false).await;
    set_field(&session, REGRESSION, "{{log:h2:1}}").await;
    let whole = field_text(&session, REGRESSION).await;
    set_field(&session, REGRESSION, "checked HERE on aarch64").await;

    let out = call(
        &session,
        "report_field_patch",
        json!({"pointer": REGRESSION, "old_text": "HERE", "new_text": "{{log:h2:1}}"}),
    )
    .await;
    let patched = field_text(&session, REGRESSION).await;
    assert_eq!(patched, format!("checked \n{whole}\n on aarch64"));
    assert_eq!(out["blocks_added"], json!(["h2:1"]));

    let guard = session.session().lock().await;
    let blocks = guard
        .with_report(RRID, |r| quoted_blocks(r.base().document.as_ref().unwrap()))
        .unwrap();
    let quoted: Vec<_> = blocks
        .iter()
        .filter(|b| b.pointer == REGRESSION)
        .map(|b| (b.host.as_str(), b.entry))
        .collect();
    assert_eq!(quoted, [("h2", 1)]);
}

#[tokio::test]
async fn a_reference_in_new_text_outside_a_comment_field_is_refused() {
    let session = loaded_with_logs(two_logged_hosts().await, false).await;
    let before = state(&session, RRID).await;
    let pointer = "/issues/bnc#1276308/title";
    let title = call(&session, "report_field_read", json!({"pointer": pointer})).await["content"]
        .as_str()
        .unwrap()
        .to_owned();
    let old: String = title.chars().take(3).collect();
    assert_eq!(
        refusal(
            &session,
            "report_field_patch",
            json!({"pointer": pointer, "old_text": old, "new_text": "{{log:h2:1}}"}),
        )
        .await,
        format!(
            "{pointer} contains `{{{{log:`; references are expanded in comment fields only, as a \
             title, a name or a fixed word is one line"
        )
    );
    assert_eq!(state(&session, RRID).await, before);
}

async fn patch(session: &McpSession, kwargs: Value) -> Value {
    call(session, "report_field_patch", kwargs).await
}

/// The `end` seam alone: `new_text` ends in a reference followed by stored
/// text on the same line. Mutation caught: `reference_seams` never closing.
#[tokio::test]
async fn a_reference_closing_new_text_gets_a_line_break_after_it() {
    let session = loaded_with_logs(two_logged_hosts().await, false).await;
    set_field(&session, REGRESSION, "{{log:h2:1}}").await;
    let block = field_text(&session, REGRESSION).await;
    set_field(&session, REGRESSION, "a\nsee HERE then").await;

    patch(
        &session,
        json!({"pointer": REGRESSION, "old_text": "HERE", "new_text": "log: {{log:h2:1}}"}),
    )
    .await;
    assert_eq!(
        field_text(&session, REGRESSION).await,
        format!("a\nsee log: \n{block}\n then")
    );
}

/// Two references in one `new_text` each become their own block.
#[tokio::test]
async fn two_references_in_new_text_are_both_quoted() {
    let session = loaded_with_logs(two_logged_hosts().await, false).await;
    set_field(&session, REGRESSION, "checked HERE done").await;
    let out = patch(
        &session,
        json!({"pointer": REGRESSION, "old_text": "HERE", "new_text": "{{log:h1:1}} and {{log:h2:1}}"}),
    )
    .await;
    assert_eq!(out["blocks_added"], json!(["h1:1", "h2:1"]));
    let text = field_text(&session, REGRESSION).await;
    assert!(
        text.starts_with("checked \n```text\nh1 (log:h1:1)\n"),
        "{text}"
    );
    assert!(
        text.contains("```\n and \n```text\nh2 (log:h2:1)\n"),
        "{text}"
    );
    assert!(text.ends_with("```\n done"), "{text}");
}

/// The blocks a reference in `new_text` expands to are budgeted by
/// `[mcp] max_input_bytes`, as for report_field_write.
#[tokio::test]
async fn a_reference_in_new_text_over_the_input_budget_is_refused() {
    let mut config = Config::default();
    config.mcp_max_input_bytes = 64;
    let session = McpSession::new(config);
    {
        let mut guard = session.session().lock().await;
        let mut report = report(&guard, RRID, Some(MAINTENANCE_OBS));
        report.base_mut().targets = mtui_hosts::HostsGroup::new(two_logged_hosts().await, false);
        guard.templates.add(Box::new(report));
        guard.templates.set_active(RRID);
    }
    set_field(&session, REGRESSION, "HERE").await;
    let before = state(&session, RRID).await;
    let msg = refusal(
        &session,
        "report_field_patch",
        json!({"pointer": REGRESSION, "old_text": "HERE", "new_text": "{{log:h1:2}}"}),
    )
    .await;
    assert!(
        msg.contains("{{log:h1:2}}") && msg.contains("tail="),
        "{msg}"
    );
    assert_eq!(state(&session, RRID).await, before);
}

/// Mutation caught: the result size not checked against
/// `[mcp] max_input_bytes`.
#[tokio::test]
async fn a_patch_growing_a_field_over_the_input_cap_is_refused() {
    let mut config = Config::default();
    config.mcp_max_input_bytes = 1000;
    let session = McpSession::new(config);
    {
        let mut guard = session.session().lock().await;
        let report = report(&guard, RRID, Some(MAINTENANCE_OBS));
        guard.templates.add(Box::new(report));
        guard.templates.set_active(RRID);
    }
    set_field(&session, REGRESSION, &"e".repeat(100)).await;
    let before = state(&session, RRID).await;
    let msg = refusal(
        &session,
        "report_field_patch",
        json!({"pointer": REGRESSION, "old_text": "e", "new_text": "xxxxxxxxxxxx", "expected_occurrences": 100}),
    )
    .await;
    assert_eq!(
        msg,
        format!(
            "the patched {REGRESSION} would be 1200 bytes, over the 1000-byte limit ([mcp] \
             max_input_bytes); nothing was changed"
        )
    );
    assert_eq!(state(&session, RRID).await, before);
}

/// More replacements than the reply lists are flagged.
#[tokio::test]
async fn at_lines_past_the_listed_hundred_are_flagged() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    set_field(&session, REGRESSION, &"n\n".repeat(150)).await;
    let out = patch(
        &session,
        json!({"pointer": REGRESSION, "old_text": "n", "new_text": "m", "expected_occurrences": 150}),
    )
    .await;
    assert_eq!(out["at_lines"].as_array().unwrap().len(), 100);
    assert_eq!(out["at_lines_truncated"], true);
    assert_eq!(out["replaced"], 150);
}

#[tokio::test]
async fn a_patch_the_schema_rejects_changes_nothing() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    set_field(&session, "/verdict", "PASSED").await;
    let before = state(&session, RRID).await;
    let msg = refusal(
        &session,
        "report_field_patch",
        json!({"pointer": "/verdict", "old_text": "PASSED", "new_text": "PASSES"}),
    )
    .await;
    assert!(
        msg.starts_with("value does not fit the report schema"),
        "{msg}"
    );
    assert_eq!(state(&session, RRID).await, before);
}

/// Mutation caught: the patch path skipping the write check `with_field` runs.
#[tokio::test]
async fn a_patch_adding_a_control_character_is_refused_and_changes_nothing() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    set_field(&session, REGRESSION, "ok\nlabel: x\n").await;
    let before = state(&session, RRID).await;
    let nul = char::from_u32(0).unwrap();
    let msg = refusal(
        &session,
        "report_field_patch",
        json!({"pointer": REGRESSION, "old_text": "x", "new_text": format!("x{nul}")}),
    )
    .await;
    assert!(
        msg.contains(&format!("{REGRESSION} line 2: U+0000")),
        "{msg}"
    );
    assert!(!msg.contains(nul), "{msg}");
    assert_eq!(state(&session, RRID).await, before);
}

/// A field already holding a control is judged whole, as `report_field_write`
/// judges it: a patch elsewhere is refused, one taking the control out passes.
/// Mutation caught: passing a changed string whose stored copy held a control.
#[tokio::test]
async fn a_patch_to_a_field_holding_a_control_must_take_it_out() {
    let nul = char::from_u32(0).unwrap();
    let session = loaded_with_document(MAINTENANCE_OBS, |doc| {
        doc["comment"] = json!(format!("attr: a{nul}\nnote: x\n"));
    })
    .await;
    let msg = refusal(
        &session,
        "report_field_patch",
        json!({"pointer": "/comment", "old_text": "x", "new_text": "y"}),
    )
    .await;
    assert!(msg.contains("/comment line 1: U+0000"), "{msg}");
    call(
        &session,
        "report_field_patch",
        json!({"pointer": "/comment", "old_text": format!("a{nul}"), "new_text": "a"}),
    )
    .await;
    assert_eq!(field_text(&session, "/comment").await, "attr: a\nnote: x\n");
}

#[tokio::test]
async fn a_patch_goes_to_the_template_it_names() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    {
        let mut guard = session.session().lock().await;
        let second = report(&guard, OTHER, Some(MAINTENANCE_OBS));
        guard.templates.add(Box::new(second));
    }
    for rrid in [RRID, OTHER] {
        call(
            &session,
            "report_field_write",
            json!({"pointer": REGRESSION, "value": "one two", "template": rrid}),
        )
        .await;
    }
    let msg = refusal(
        &session,
        "report_field_patch",
        json!({"pointer": REGRESSION, "old_text": "one", "new_text": "1"}),
    )
    .await;
    assert!(msg.contains("more than one template is loaded"), "{msg}");
    let untouched = state(&session, RRID).await;

    patch(
        &session,
        json!({"pointer": REGRESSION, "old_text": "one", "new_text": "1", "template": OTHER}),
    )
    .await;
    assert_eq!(state(&session, RRID).await, untouched);
    let text = |rrid: &'static str| {
        let session = session.clone();
        async move {
            let guard = session.session().lock().await;
            guard
                .with_report(rrid, |r| {
                    serde_json::to_value(r.base().document.as_ref().unwrap()).unwrap()
                        ["testing"]["regression"]["comment"]
                        .clone()
                })
                .unwrap()
        }
    };
    assert_eq!(text(OTHER).await, "1 two");
    assert_eq!(text(RRID).await, "one two");
}

#[tokio::test]
async fn a_patch_over_a_pending_saved_copy_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let session = loaded_in(tmp.path()).await;
    set_field(&session, REGRESSION, "one two").await;
    let path = tmp.path().join(mtui_testreport::uncommitted::FILE_NAME);
    std::fs::remove_file(&path).unwrap();
    {
        let mut guard = session.session().lock().await;
        guard
            .with_report_mut(RRID, |r| {
                r.base_mut().pending_uncommitted = Some(mtui_testreport::PendingEdits {
                    path: path.clone(),
                    saved: Err("unread".to_owned()),
                });
            })
            .unwrap();
    }
    let (before, _) = state(&session, RRID).await;
    let msg = refusal(
        &session,
        "report_field_patch",
        json!({"pointer": REGRESSION, "old_text": "one", "new_text": "1"}),
    )
    .await;
    assert!(msg.contains("--restore-uncommitted"), "{msg}");
    assert_eq!(state(&session, RRID).await.0, before);
    assert!(!path.exists());
}

#[tokio::test]
async fn a_patch_is_saved_beside_the_report() {
    let tmp = tempfile::tempdir().unwrap();
    let session = loaded_in(tmp.path()).await;
    set_field(&session, REGRESSION, "one two").await;
    let out = patch(
        &session,
        json!({"pointer": REGRESSION, "old_text": "one", "new_text": "1"}),
    )
    .await;
    assert!(out.get("unsaved").is_none(), "{out}");
    let saved: Value = serde_json::from_slice(
        &std::fs::read(tmp.path().join(mtui_testreport::uncommitted::FILE_NAME)).unwrap(),
    )
    .unwrap();
    assert_eq!(
        saved["document"]["testing"]["regression"]["comment"],
        "1 two"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_patch_that_cannot_be_saved_says_so() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir(tmp.path().join(mtui_testreport::uncommitted::LOCK_NAME)).unwrap();
    let session = loaded_in(tmp.path()).await;
    set_field(&session, REGRESSION, "one two").await;
    let out = patch(
        &session,
        json!({"pointer": REGRESSION, "old_text": "one", "new_text": "1"}),
    )
    .await;
    let unsaved = out["unsaved"].as_str().unwrap_or_default();
    assert!(
        unsaved.contains(mtui_testreport::uncommitted::LOCK_NAME)
            && unsaved.contains("in memory only"),
        "{out}"
    );
    assert_eq!(out["dirty"], true);
}

/// Mutation caught: a patch refusal echoing the client's host or pointer raw.
#[tokio::test]
async fn patch_refusals_echo_client_text_on_one_bounded_line() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    set_field(&session, REGRESSION, "text").await;
    let host = format!("evil\u{1b}[2J\n{}", long());
    let msg = refusal(
        &session,
        "report_field_patch",
        json!({"pointer": REGRESSION, "old_block": format!("{host}:1"), "new_text": ""}),
    )
    .await;
    assert!(msg.contains("quotes no block of evil"), "{msg}");
    assert_bounded(&msg);

    let pointer = format!("/issues/\u{1b}]52;c;x\u{7}\n{}/comment", long());
    let msg = refusal(
        &session,
        "report_field_patch",
        json!({"pointer": pointer, "old_text": "a", "new_text": "b"}),
    )
    .await;
    assert!(
        msg.ends_with("holds no text to patch; set it with report_field_write"),
        "{msg}"
    );
    assert_bounded(&msg);
}

// ---- revision / if_revision --------------------------------------------- //

const STALE: &str = "the report changed since you read it";

/// The `revision` report_sections returns.
async fn revision(session: &McpSession) -> String {
    call(session, "report_sections", json!({})).await["revision"]
        .as_str()
        .expect("a revision")
        .to_owned()
}

fn stale_message(given: &str, now: &str) -> String {
    format!(
        "{STALE} (revision {given}, now {now}); nothing was written. Read the current content \
         again and retry with its revision"
    )
}

/// Every write tool, in an order where each call changes the
/// `MAINTENANCE_OBS` document.
const WRITE_TOOLS: [&str; 7] = [
    "report_section_write",
    "report_section_clear",
    "report_field_write",
    "report_field_patch",
    "report_issue_write",
    "report_new_issue_write",
    "report_new_issue_delete",
];

/// Arguments that make `tool` change the document as [`WRITE_TOOLS`] leaves it.
async fn write_kwargs(session: &McpSession, tool: &str) -> Value {
    match tool {
        "report_section_write" => json!({"section": "verdict", "value": "PASSED"}),
        "report_section_clear" => json!({"section": "verdict"}),
        "report_field_write" => json!({"pointer": "/review/source/comment", "value": "one"}),
        "report_field_patch" => {
            json!({"pointer": "/review/source/comment", "old_text": "one", "new_text": "two"})
        }
        "report_issue_write" => {
            let mut issue = call(
                session,
                "report_issue_read",
                json!({"issue_id": "bnc#1276308"}),
            )
            .await["issue"]
                .clone();
            issue["status"] = json!("FIXED");
            json!({"issue_id": "bnc#1276308", "value": issue})
        }
        "report_new_issue_write" => json!({"issue_id": "bsc#999", "title": "found"}),
        "report_new_issue_delete" => json!({"issue_id": "bsc#999"}),
        other => panic!("no write kwargs for {other}"),
    }
}

fn with_if_revision(mut kwargs: Value, revision: &str) -> Value {
    kwargs["if_revision"] = json!(revision);
    kwargs
}

/// Mutation caught: the revision check removed.
#[tokio::test]
async fn the_second_writer_from_one_revision_is_refused() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let read = revision(&session).await;

    let first = call(
        &session,
        "report_section_write",
        json!({"section": "verdict", "value": "PASSED", "if_revision": read}),
    )
    .await;
    let now = first["revision"].as_str().unwrap().to_owned();

    let msg = refusal(
        &session,
        "report_section_write",
        json!({"section": "verdict", "value": "FAILED", "if_revision": read}),
    )
    .await;
    assert_eq!(msg, stale_message(&read, &now));
    let verdict = call(
        &session,
        "report_section_read",
        json!({"section": "verdict"}),
    )
    .await;
    assert_eq!(verdict["data"], "PASSED");
}

/// Mutation caught: the check moved after the write or after the save is
/// prepared.
#[tokio::test]
async fn a_refused_stale_write_changes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let session = loaded_in(tmp.path()).await;
    let saved = tmp.path().join(mtui_testreport::uncommitted::FILE_NAME);

    let clean = state(&session, RRID).await;
    refusal(
        &session,
        "report_section_write",
        json!({"section": "verdict", "value": "PASSED", "if_revision": "r000000000000"}),
    )
    .await;
    assert_eq!(state(&session, RRID).await, clean);
    assert!(!saved.exists());

    let read = revision(&session).await;
    call(
        &session,
        "report_field_write",
        json!({"pointer": "/review/source/comment", "value": "one"}),
    )
    .await;
    let before = (state(&session, RRID).await, std::fs::read(&saved).unwrap());
    refusal(
        &session,
        "report_field_write",
        json!({"pointer": "/review/source/comment", "value": "two", "if_revision": read}),
    )
    .await;
    assert_eq!(
        (state(&session, RRID).await, std::fs::read(&saved).unwrap()),
        before
    );
}

/// Write tools on the statistics, which live beside the document, so no
/// revision names them.
const BESIDE_THE_DOCUMENT: [&str; 2] = ["report_statistics_write", "report_statistics_sync"];

/// Mutations caught: a writer that drops `if_revision`; a new write tool
/// without the property.
#[tokio::test]
async fn every_write_tool_takes_if_revision() {
    let writers: std::collections::BTreeSet<String> = document_tool_descriptors()
        .into_iter()
        .filter(|d| !d.read_only)
        .map(|d| d.name)
        .filter(|name| !BESIDE_THE_DOCUMENT.contains(&name.as_str()))
        .collect();
    assert_eq!(
        writers,
        WRITE_TOOLS.iter().map(|t| (*t).to_owned()).collect(),
        "every write tool is in the table"
    );
    for d in document_tool_descriptors()
        .iter()
        .filter(|d| !d.read_only && !BESIDE_THE_DOCUMENT.contains(&d.name.as_str()))
    {
        let prop = &d.input_schema["properties"]["if_revision"];
        assert_eq!(prop["type"], "string", "{}", d.name);
        let required = d.input_schema.get("required").cloned().unwrap_or_default();
        assert!(
            !required.as_array().unwrap().contains(&json!("if_revision")),
            "{}",
            d.name
        );
    }

    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let mut previous = "r000000000000".to_owned();
    for tool in WRITE_TOOLS {
        let kwargs = write_kwargs(&session, tool).await;
        let current = revision(&session).await;
        let before = state(&session, RRID).await;

        let msg = refusal(&session, tool, with_if_revision(kwargs.clone(), &previous)).await;
        assert_eq!(msg, stale_message(&previous, &current), "{tool}");
        assert_eq!(state(&session, RRID).await, before, "{tool}");

        let out = call(&session, tool, with_if_revision(kwargs, &current)).await;
        let next = revision(&session).await;
        assert_eq!(out["revision"], json!(next), "{tool}");
        assert_ne!(next, current, "{tool} changed the document");
        previous = current;
    }
}

/// Mutation caught: `if_revision` made required.
#[tokio::test]
async fn a_write_without_if_revision_still_overwrites() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    call(
        &session,
        "report_section_write",
        json!({"section": "verdict", "value": "PASSED"}),
    )
    .await;
    let out = call(
        &session,
        "report_section_write",
        json!({"section": "verdict", "value": "FAILED"}),
    )
    .await;
    assert_eq!(out["revision"], json!(revision(&session).await));
    let verdict = call(
        &session,
        "report_section_read",
        json!({"section": "verdict"}),
    )
    .await;
    assert_eq!(verdict["data"], "FAILED");
}

/// Mutation caught: a read that names a section, or bumps a counter.
#[tokio::test]
async fn reads_agree_on_the_revision_and_do_not_change_it() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    set_field(&session, "/review/source/comment", "a\nb\n").await;
    let before = state(&session, RRID).await;
    let rev = revision(&session).await;

    let reads = [
        ("report_section_read", json!({"section": "review"})),
        ("report_section_read", json!({"section": "verdict"})),
        ("report_issue_read", json!({})),
        ("report_issue_read", json!({"issue_id": "bnc#1276308"})),
        (
            "report_field_read",
            json!({"pointer": "/review/source/comment", "limit": 1}),
        ),
        ("report_field_read", json!({"pointer": "/review/source"})),
    ];
    for (tool, kwargs) in reads {
        let out = call(&session, tool, kwargs.clone()).await;
        assert_eq!(out["revision"], json!(rev), "{tool} {kwargs}");
    }
    assert_eq!(revision(&session).await, rev);
    assert_eq!(state(&session, RRID).await, before);
}

/// Mutation caught: `revision` added to the whole read, the saved copy's
/// reply included, so a write would be checked against a document never read.
#[tokio::test]
async fn an_uncommitted_read_carries_no_revision() {
    let with_source: std::collections::BTreeSet<String> = document_tool_descriptors()
        .into_iter()
        .filter(|d| d.input_schema["properties"].get("source").is_some())
        .map(|d| d.name)
        .collect();
    assert_eq!(
        with_source,
        [
            "report_field_read",
            "report_issue_read",
            "report_section_read"
        ]
        .map(str::to_owned)
        .into(),
        "a new `source` tool belongs below"
    );

    let tmp = tempfile::tempdir().unwrap();
    let session = loaded_in(tmp.path()).await;
    let path = tmp.path().join(mtui_testreport::uncommitted::FILE_NAME);
    let saved = saved_passed(&session, "\"e1\"").await;
    waiting(&session, &path, Ok(saved), false).await;
    let rev = revision(&session).await;

    let reads = [
        ("report_section_read", json!({"section": "verdict"})),
        ("report_issue_read", json!({})),
        ("report_issue_read", json!({"issue_id": "bnc#1276308"})),
        ("report_field_read", json!({"pointer": "/verdict"})),
        (
            "report_field_read",
            json!({"pointer": "/issues/bnc#1276308"}),
        ),
    ];
    for (tool, kwargs) in reads {
        let local = call(&session, tool, kwargs.clone()).await;
        assert_eq!(local["revision"], json!(rev), "{tool} {kwargs}");

        let mut kwargs = kwargs;
        kwargs["source"] = json!("uncommitted");
        let saved = call(&session, tool, kwargs.clone()).await;
        assert_eq!(saved["source"], "uncommitted", "{tool} {kwargs}");
        assert!(saved.get("revision").is_none(), "{tool} {kwargs}: {saved}");
    }
}

/// Mutation caught: a reply cut whole to `content` drops `revision`, so an
/// oversized read leaves the client nothing to pass as `if_revision`.
#[tokio::test]
async fn a_read_cut_to_the_budget_keeps_its_revision() {
    let session = loaded_capped(100).await;
    let (id, rev) = {
        let guard = session.session().lock().await;
        guard
            .with_report(RRID, |r| {
                let base = r.base();
                let id = base.document.as_ref().expect("a document").id.clone();
                (id, base.document_revision().unwrap().expect("a revision"))
            })
            .unwrap()
    };

    let reads = [
        ("report_sections", json!({})),
        ("report_section_read", json!({"section": "update"})),
        ("report_issue_read", json!({})),
    ];
    for (tool, kwargs) in reads {
        let out = call(&session, tool, kwargs.clone()).await;
        assert!(
            out["content"].is_string(),
            "{tool} {kwargs}: not cut whole: {out}"
        );
        assert_eq!(out["truncated"], true, "{tool} {kwargs}");
        assert_eq!(out["revision"], json!(rev), "{tool} {kwargs}: {out}");
        assert_eq!(out["id"], json!(id), "{tool} {kwargs}");
    }
}

/// Mutation caught: a revision counting writes rather than naming content.
#[tokio::test]
async fn the_revision_names_content_not_history() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let first = revision(&session).await;
    let changed = call(
        &session,
        "report_section_write",
        json!({"section": "verdict", "value": "PASSED"}),
    )
    .await;
    assert_ne!(changed["revision"], json!(first));
    let back = call(
        &session,
        "report_section_clear",
        json!({"section": "verdict"}),
    )
    .await;
    assert_eq!(back["revision"], json!(first));
}

/// Mutation caught: a revision moved only by the write tools' own marking.
#[tokio::test]
async fn a_change_made_outside_the_report_tools_is_seen() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let read = revision(&session).await;
    {
        let mut guard = session.session().lock().await;
        guard
            .with_report_mut(RRID, |r| {
                let base = r.base_mut();
                let doc = base.document.as_ref().unwrap();
                base.document = Some(
                    doc.with_section(
                        mtui_types::report_document::Section::Verdict,
                        json!("PASSED"),
                    )
                    .unwrap(),
                );
            })
            .unwrap();
    }
    let now = revision(&session).await;
    assert_ne!(now, read);
    let msg = refusal(
        &session,
        "report_section_write",
        json!({"section": "verdict", "value": "FAILED", "if_revision": read}),
    )
    .await;
    assert_eq!(msg, stale_message(&read, &now));
}

/// Mutation caught: the check taken outside the locks the write holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_racing_writers_cannot_both_win() {
    for _ in 0..20 {
        let session = loaded(Some(MAINTENANCE_OBS)).await;
        let read = revision(&session).await;
        let write = |value: &'static str| {
            let session = Arc::clone(&session);
            let read = read.clone();
            tokio::spawn(async move {
                try_call(
                    &session,
                    "report_section_write",
                    json!({"section": "verdict", "value": value, "if_revision": read}),
                )
                .await
            })
        };
        let (a, b) = tokio::join!(write("PASSED"), write("FAILED"));
        let won = [a.unwrap(), b.unwrap()]
            .into_iter()
            .filter(Result::is_ok)
            .count();
        assert_eq!(won, 1);
    }
}

#[tokio::test]
async fn a_bad_if_revision_is_refused() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let now = revision(&session).await;
    let msg = refusal(
        &session,
        "report_section_write",
        json!({"section": "verdict", "value": "PASSED", "if_revision": 1}),
    )
    .await;
    assert_eq!(msg, "if_revision must be a string, got 1");
    let msg = refusal(
        &session,
        "report_section_write",
        json!({"section": "verdict", "value": "PASSED", "if_revision": ""}),
    )
    .await;
    assert_eq!(msg, stale_message("", &now));
    let msg = refusal(
        &session,
        "report_section_read",
        json!({"section": "verdict", "if_revision": now}),
    )
    .await;
    assert_eq!(msg, "unknown argument(s): if_revision");
    assert!(!state(&session, RRID).await.1);
}

/// Mutation caught: the client's `if_revision` quoted raw.
#[tokio::test]
async fn a_stale_refusal_quotes_the_given_revision_on_one_bounded_line() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let given = format!("r\u{1b}[2J\n{}", "x".repeat(500));
    let msg = refusal(
        &session,
        "report_section_write",
        json!({"section": "verdict", "value": "PASSED", "if_revision": given}),
    )
    .await;
    assert!(msg.starts_with(STALE), "{msg}");
    assert!(!msg.contains('\n') && !msg.contains('\u{1b}'), "{msg}");
    assert!(msg.len() < 250, "{msg}");
}

/// This session's statistics for `rrid`, as JSON.
async fn local_statistics(session: &McpSession, rrid: &str) -> Value {
    let guard = session.session().lock().await;
    guard
        .with_report(rrid, |r| json!(r.base().statistics_local))
        .expect("report reachable")
}

async fn serve_statistics(session: &McpSession, rrid: &str) {
    let mut guard = session.session().lock().await;
    guard
        .with_report_mut(rrid, |r| r.base_mut().statistics_served = true)
        .expect("report reachable");
}

/// Statistics TeReGen cannot take are not kept. Mutation caught: a write
/// stored while the section is not served.
#[tokio::test]
async fn statistics_write_is_refused_while_teregen_does_not_serve_the_section() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;

    let msg = refusal(
        &session,
        "report_statistics_write",
        json!({"statistics": {"tokens": {"harness": "h"}}}),
    )
    .await;

    assert!(
        msg.contains("TeReGen's schema was not confirmed to serve the `statistics` section"),
        "{msg}"
    );
    assert_eq!(local_statistics(&session, RRID).await, Value::Null);
}

/// Mutations caught: a later write replacing the whole copy (`active`), an
/// earlier value winning (`total`), a dropped part not named, and a key the
/// model lacks costing the value beside it (`total`).
#[tokio::test]
async fn statistics_write_merges_part_by_part_and_names_what_it_dropped() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    serve_statistics(&session, RRID).await;
    call(
        &session,
        "report_statistics_write",
        json!({"statistics": {"time": {"wall": {"total": 5, "active": 1}}}}),
    )
    .await;

    let out = call(
        &session,
        "report_statistics_write",
        json!({"statistics": {
            "time": {"wall": {"total": 6, "zz": 1}, "waits": {"Bad": 1}},
            "tokens": {"zz": 1},
        }}),
    )
    .await;

    assert_eq!(
        out["dropped"],
        json!([
            {"pointer": "/statistics/time/wall/zz", "reason": "not a part this model reads"},
            {"pointer": "/statistics/tokens/zz", "reason": "not a part this model reads"},
            {"pointer": "/statistics/time/waits/Bad", "reason": "not a name"},
        ])
    );
    assert_eq!(
        local_statistics(&session, RRID).await,
        json!({"time": {"wall": {"total": 6.0, "active": 1.0}}})
    );
}

/// Mutations caught: a list in an object's place stored by position, one
/// costing the parts beside it, a null inside a list not named, and an item
/// named by its place among the items left.
#[tokio::test]
async fn statistics_write_names_a_list_in_an_objects_place_and_a_null_in_a_list() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    serve_statistics(&session, RRID).await;

    let out = call(
        &session,
        "report_statistics_write",
        json!({"statistics": {
            "time": {"wall": [5], "waits": {"a": 1}},
            "tokens": {
                "by_phase": {"refute": [10, 20], "validate": {"input": 1}},
                "by_tool": [["grep", 3], {"tool": "ok", "calls": null}, {"tool": "x\u{7}"}],
            },
        }}),
    )
    .await;

    let unreadable = "not a value this model reads";
    assert_eq!(
        out["dropped"],
        json!([
            {"pointer": "/statistics/time/wall", "reason": unreadable},
            {"pointer": "/statistics/tokens/by_phase/refute", "reason": unreadable},
            {"pointer": "/statistics/tokens/by_tool/0", "reason": unreadable},
            {"pointer": "/statistics/tokens/by_tool/1/calls", "reason": "null is not a value"},
            {"pointer": "/statistics/tokens/by_tool/2", "reason": TEXT_REFUSAL},
        ])
    );
    assert_eq!(
        local_statistics(&session, RRID).await,
        json!({
            "time": {"waits": {"a": 1.0}},
            "tokens": {"by_phase": {"validate": {"input": 1}}, "by_tool": [{"tool": "ok"}]},
        })
    );
}

/// Mutations caught: an empty write accepted, and a write without a
/// document.
#[tokio::test]
async fn statistics_write_refuses_when_nothing_fits_or_no_document() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let msg = refusal(
        &session,
        "report_statistics_write",
        json!({"statistics": {"tokens": {"zz": 1}}}),
    )
    .await;
    assert!(msg.contains("nothing in `statistics` fits: ["), "{msg}");
    assert_eq!(local_statistics(&session, RRID).await, Value::Null);
    let msg = refusal(
        &session,
        "report_statistics_write",
        json!({"statistics": {"time": {"wall": null}}}),
    )
    .await;
    assert!(msg.contains("/statistics/time/wall"), "{msg}");
    assert_eq!(local_statistics(&session, RRID).await, Value::Null);

    let bare = loaded(None).await;
    let msg = refusal(
        &bare,
        "report_statistics_write",
        json!({"statistics": {"tokens": {"harness": "h"}}}),
    )
    .await;
    assert!(msg.contains("no report document loaded"), "{msg}");
}

/// `MAINTENANCE_OBS`'s `id`.
const DOCUMENT_ID: &str = "SUSE:Maintenance:46455:423390";

/// Sets what mtui read of TeReGen's section and the waits it measured.
async fn seed_statistics(session: &McpSession, rrid: &str, server: Value, waits: Value) {
    let mut guard = session.session().lock().await;
    guard
        .with_report_mut(rrid, |r| {
            let base = r.base_mut();
            base.statistics = Some(serde_json::from_value(server).unwrap());
            base.statistics_waits = serde_json::from_value(waits).unwrap();
        })
        .expect("report reachable");
}

/// Mutations caught: only this session's writes returned (`harness`,
/// `session_busy` missing), only TeReGen's copy returned (`total` 9), and
/// `served` not reported.
#[tokio::test]
async fn statistics_read_lays_written_and_measured_parts_over_teregens() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    serve_statistics(&session, RRID).await;
    call(
        &session,
        "report_statistics_write",
        json!({"statistics": {"time": {"wall": {"total": 6}}}}),
    )
    .await;
    seed_statistics(
        &session,
        RRID,
        json!({"time": {"wall": {"total": 9}}, "tokens": {"harness": "srv"}}),
        json!({"session_busy": 2}),
    )
    .await;

    let out = call(&session, "report_statistics_read", json!({})).await;

    assert_eq!(
        out,
        json!({
            "id": DOCUMENT_ID,
            "served": true,
            "statistics": {
                "time": {"wall": {"total": 6.0}, "waits": {"session_busy": 2.0}},
                "tokens": {"harness": "srv"},
            },
        })
    );
}

/// Unserved, `commit` sends TeReGen's section as it came. Mutations caught:
/// mtui's measured part shown as if it were sent (`session_busy`), `served`
/// true, and the note dropped.
#[tokio::test]
async fn statistics_read_of_an_unserved_template_shows_only_teregens_copy() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    seed_statistics(
        &session,
        RRID,
        json!({"tokens": {"harness": "srv"}}),
        json!({"session_busy": 2}),
    )
    .await;

    let out = call(&session, "report_statistics_read", json!({})).await;

    assert_eq!(
        out,
        json!({
            "id": DOCUMENT_ID,
            "served": false,
            "statistics": {"tokens": {"harness": "srv"}},
            "not_served": "TeReGen's schema was not confirmed to serve the statistics \
                           section; `commit` sends none of mtui's parts",
        })
    );
}

/// The reason a statistics text is dropped for a character it holds.
const TEXT_REFUSAL: &str = "holds a control character other than tab, newline and carriage \
                            return, an invisible format character, or a line or paragraph separator";

/// A C1 control (a one-character CSI), a bidi control and a line separator.
const UNSHOWN: [&str; 3] = ["\u{9b}", "\u{202e}", "\u{2028}"];

/// `report_statistics_read` of a served template whose TeReGen copy holds
/// `tokens`, read as a load reads it.
async fn read_of_teregens_tokens(tokens: Value) -> Value {
    read_of_tokens(tokens, true).await
}

async fn read_of_tokens(tokens: Value, served: bool) -> Value {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    if served {
        serve_statistics(&session, RRID).await;
    }
    let mut raw: Value = serde_json::from_str(MAINTENANCE_OBS).unwrap();
    raw["statistics"] = json!({ "tokens": tokens });
    session
        .session()
        .lock()
        .await
        .with_report_mut(RRID, |r| r.base_mut().adopt_unmodelled(&raw.to_string()))
        .expect("report reachable");
    call(&session, "report_statistics_read", json!({})).await
}

fn read_reply(tokens: Value) -> Value {
    json!({ "id": DOCUMENT_ID, "served": true, "statistics": { "tokens": tokens } })
}

/// Mutations caught: only C0 controls refused in statistics text, the
/// format characters let through, and the separators let through.
#[tokio::test]
async fn statistics_read_shows_no_harness_holding_a_character_it_refuses() {
    for bad in UNSHOWN {
        let out = read_of_teregens_tokens(json!({
            "harness": format!("open{bad}code"),
            "attribution": "exact",
        }))
        .await;
        assert_eq!(out, read_reply(json!({"attribution": "exact"})), "{bad:?}");
    }
}

/// The unserved reply is TeReGen's copy alone, read by the same rule.
/// Mutations as for `harness` above.
#[tokio::test]
async fn statistics_read_of_an_unserved_template_shows_no_text_it_refuses() {
    for bad in UNSHOWN {
        let out = read_of_tokens(
            json!({
                "harness": format!("open{bad}code"),
                "model": ["fine", format!("m{bad}1")],
                "by_tool": [{"tool": format!("run{bad}"), "calls": 2}, {"tool": "ok"}],
            }),
            false,
        )
        .await;
        assert_eq!(
            out,
            json!({
                "id": DOCUMENT_ID,
                "served": false,
                "statistics": {"tokens": {"model": ["fine"], "by_tool": [{"tool": "ok"}]}},
                "not_served": "TeReGen's schema was not confirmed to serve the statistics \
                               section; `commit` sends none of mtui's parts",
            }),
            "{bad:?}"
        );
    }
}

/// Mutations as for `harness`, for a single `model` and for one in a list.
#[tokio::test]
async fn statistics_read_shows_no_model_holding_a_character_it_refuses() {
    for bad in UNSHOWN {
        let name = format!("m{bad}1");
        let one = read_of_teregens_tokens(json!({"model": name, "attribution": "exact"})).await;
        assert_eq!(one, read_reply(json!({"attribution": "exact"})), "{bad:?}");
        let many = read_of_teregens_tokens(json!({"model": ["fine", name]})).await;
        assert_eq!(many, read_reply(json!({"model": ["fine"]})), "{bad:?}");
    }
}

/// Mutations as for `harness`, for a `by_tool` item's `tool`.
#[tokio::test]
async fn statistics_read_shows_no_tool_holding_a_character_it_refuses() {
    for bad in UNSHOWN {
        let out = read_of_teregens_tokens(json!({"by_tool": [
            {"tool": format!("run{bad}"), "calls": 2},
            {"tool": "ok", "calls": 1},
        ]}))
        .await;
        assert_eq!(
            out,
            read_reply(json!({"by_tool": [{"tool": "ok", "calls": 1}]})),
            "{bad:?}"
        );
    }
}

/// A written text holding such a character is named and not stored.
/// Mutations as for `harness` above.
#[tokio::test]
async fn statistics_write_drops_and_names_text_holding_a_character_it_refuses() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    serve_statistics(&session, RRID).await;

    let out = call(
        &session,
        "report_statistics_write",
        json!({"statistics": {"tokens": {
            "harness": "a\u{9b}31m",
            "model": ["m", "x\u{202e}"],
            "by_tool": [{"tool": "t\u{2028}"}],
            "attribution": "exact",
        }}}),
    )
    .await;

    assert_eq!(
        out["dropped"],
        json!([
            {"pointer": "/statistics/tokens/model/1", "reason": TEXT_REFUSAL},
            {"pointer": "/statistics/tokens/harness", "reason": TEXT_REFUSAL},
            {"pointer": "/statistics/tokens/by_tool/0", "reason": TEXT_REFUSAL},
        ])
    );
    assert_eq!(
        local_statistics(&session, RRID).await,
        json!({"tokens": {"model": ["m"], "attribution": "exact"}})
    );
}

/// Mutations caught: a section left with nothing answered as `{"tokens": {}}`
/// or with an empty list in it, instead of null.
#[tokio::test]
async fn statistics_read_is_null_when_mtui_refuses_all_of_teregens() {
    for tokens in [
        json!({"harness": "open\u{9b}code"}),
        json!({"by_tool": [{"tool": "my\u{ad}tool", "calls": 3}]}),
        json!({"by_phase": {"Bad": {"input": 1}}}),
    ] {
        for served in [true, false] {
            let out = read_of_tokens(tokens.clone(), served).await;
            assert_eq!(out["served"], json!(served));
            assert_eq!(out["statistics"], Value::Null, "{out}");
        }
    }
}

/// A write with no part to store and none dropped is refused as empty and
/// leaves an earlier one alone.
/// Mutations caught: the empty list of dropped parts given as the reason, and
/// an empty write accepted.
#[tokio::test]
async fn statistics_write_refuses_an_empty_value_as_empty() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    serve_statistics(&session, RRID).await;
    let earlier = json!({"tokens": {"harness": "h"}});
    let write = |statistics: &Value| json!({ "statistics": statistics });
    call(&session, "report_statistics_write", write(&earlier)).await;

    let mut wrong = Vec::new();
    for statistics in [
        json!({}),
        json!({"time": {}}),
        json!({"tokens": {}}),
        json!({"time": {"wall": {}}, "tokens": {}}),
        json!({"time": {"by_phase": {}, "host_time": {"h1": {}}}}),
        json!({"tokens": {"by_phase": {"review": {}}}}),
    ] {
        let msg = refusal(&session, "report_statistics_write", write(&statistics)).await;
        if msg != "`statistics` is empty: nothing in it holds a value" {
            wrong.push(format!("{statistics}: {msg}"));
        }
        assert_eq!(local_statistics(&session, RRID).await, earlier);
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A write whose parts were all dropped is refused with their list and leaves
/// an earlier one alone; a list sent empty is stored.
/// Mutations caught: an object or a list left with nothing stored, and a list
/// sent empty refused.
#[tokio::test]
async fn statistics_write_stores_no_part_left_with_nothing_but_a_list_sent_empty() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    serve_statistics(&session, RRID).await;
    let write = |statistics: Value| json!({ "statistics": statistics });
    let earlier = json!({"tokens": {"by_tool": [{"tool": "ok", "calls": 5}]}});
    call(&session, "report_statistics_write", write(earlier.clone())).await;

    for (statistics, dropped) in [
        (
            json!({"tokens": {"harness": "x\u{ad}"}}),
            json!([{"pointer": "/statistics/tokens/harness", "reason": TEXT_REFUSAL}]),
        ),
        (
            json!({"tokens": {"by_tool": [{"tool": "my\u{ad}tool", "calls": 3}]}}),
            json!([{"pointer": "/statistics/tokens/by_tool/0", "reason": TEXT_REFUSAL}]),
        ),
        (
            json!({"time": {}, "tokens": {"model": []}}),
            json!([{"pointer": "/statistics/tokens/model", "reason": "an empty model list"}]),
        ),
    ] {
        let msg = refusal(&session, "report_statistics_write", write(statistics)).await;
        assert_eq!(msg, format!("nothing in `statistics` fits: {dropped}"));
        assert_eq!(local_statistics(&session, RRID).await, earlier);
    }

    let empty = json!({"tokens": {"by_tool": []}});
    let out = call(&session, "report_statistics_write", write(empty.clone())).await;
    assert_eq!(out, json!({"id": DOCUMENT_ID, "dropped": []}));
    assert_eq!(local_statistics(&session, RRID).await, empty);
}

/// Mutations caught: the `template` argument ignored, and an unscoped read
/// with two templates loaded answered from the active one.
#[tokio::test]
async fn statistics_read_reads_the_named_template_and_needs_one_named_among_two() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    {
        let mut guard = session.session().lock().await;
        let second = report(&guard, OTHER, Some(PI));
        guard.templates.add(Box::new(second));
    }
    serve_statistics(&session, OTHER).await;
    seed_statistics(
        &session,
        OTHER,
        json!({"tokens": {"harness": "other"}}),
        json!({}),
    )
    .await;

    let out = call(
        &session,
        "report_statistics_read",
        json!({"template": OTHER}),
    )
    .await;
    assert_eq!(
        out,
        json!({
            "id": serde_json::from_str::<Value>(PI).unwrap()["id"],
            "served": true,
            "statistics": {"tokens": {"harness": "other"}},
        })
    );

    let msg = refusal(&session, "report_statistics_read", json!({})).await;
    assert!(msg.contains("more than one template is loaded"), "{msg}");
}

/// Mutations caught: a served template with nothing to send answering `{}`
/// instead of null, and a read without a document answered.
#[tokio::test]
async fn statistics_read_is_null_with_nothing_to_send_and_refused_without_a_document() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    serve_statistics(&session, RRID).await;
    assert_eq!(
        call(&session, "report_statistics_read", json!({})).await,
        json!({"id": DOCUMENT_ID, "served": true, "statistics": null})
    );

    let bare = loaded(None).await;
    let msg = refusal(&bare, "report_statistics_read", json!({})).await;
    assert!(msg.contains("no report document loaded"), "{msg}");
}

/// Without the section on the server, sync names every template once and
/// sends nothing; a served template with nothing to send needs no client.
/// Mutation caught: uploading regardless of `statistics_served`.
#[tokio::test]
async fn report_statistics_sync_uploads_nothing_the_server_cannot_take() {
    let server = MockServer::start().await;
    let mut config = Config::default();
    config.teregen_api_v2 = server.uri();
    let session = McpSession::new(config);
    {
        let mut guard = session.session().lock().await;
        for (rrid, served) in [(RRID, false), (OTHER, true)] {
            let mut report = report(&guard, rrid, Some(MAINTENANCE_OBS));
            report.base_mut().statistics_served = served;
            if !served {
                report.base_mut().statistics_local =
                    Some(serde_json::from_value(json!({"tokens": {"harness": "h"}})).unwrap());
            }
            guard.templates.add(Box::new(report));
        }
    }

    let out = call(&session, "report_statistics_sync", json!({})).await;

    assert_eq!(
        out,
        json!({
            "results": {OTHER: "nothing to send"},
            "not_served": format!(
                "TeReGen's schema was not confirmed to serve the statistics section; nothing \
                 was uploaded for {RRID}"
            ),
        })
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}

const NONCE: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// A TeReGen write client against `server`, signed with a fixture key, so no
/// test reads the user's credentials.
fn fixture_writer(server: &MockServer, store: std::path::PathBuf) -> mtui_mcp::TeregenWriter {
    use mtui_datasources::teregen::{TeregenAuth, TeregenV2, TokenStore};
    use mtui_datasources::{HttpClient, VerifyPolicy};
    let uri = server.uri();
    let key =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/obs/id_ed25519");
    Arc::new(move |_| {
        let http = HttpClient::new(VerifyPolicy::Default(false)).map_err(|e| e.to_string())?;
        let auth = TeregenAuth::new(
            uri.clone(),
            "alice".to_owned(),
            Some(key.clone()),
            None,
            http.clone(),
        )
        .with_store(Some(TokenStore::at(store.clone())));
        Ok(TeregenV2::with_client(http, &uri).with_auth(auth))
    })
}

async fn mount_teregen_auth(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/auth/ssh/challenge"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"nonce": NONCE})))
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/auth/ssh/verify"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"token": "a".repeat(64)})))
        .mount(server)
        .await;
}

/// TeReGen's copy of `rrid`, served at `etag` and stored as `"new"`.
async fn mount_teregen_copy(server: &MockServer, rrid: &str) {
    mount_teregen_copy_with(server, rrid, |get| get).await;
}

/// [`mount_teregen_copy`], with the GET's answer handed to `get` to respond.
async fn mount_teregen_copy_with<R: wiremock::Respond + 'static>(
    server: &MockServer,
    rrid: &str,
    get: impl FnOnce(ResponseTemplate) -> R,
) {
    let mut copy: Value = serde_json::from_str(MAINTENANCE_OBS).unwrap();
    copy["id"] = json!(rrid);
    Mock::given(method("GET"))
        .and(path(format!("/reports/{rrid}")))
        .respond_with(get(ResponseTemplate::new(200)
            .set_body_string(copy.to_string())
            .insert_header("etag", "\"srv\"")))
        .mount(server)
        .await;
    Mock::given(method("PUT"))
        .and(path(format!("/reports/{rrid}")))
        .and(header("if-match", "\"srv\""))
        .respond_with(
            ResponseTemplate::new(202)
                .set_body_string(copy.to_string())
                .insert_header("etag", "\"new\""),
        )
        .mount(server)
        .await;
}

/// A session against `server` holding RRID and OTHER, both served; RRID has
/// statistics to send and was loaded at TeReGen's current `ETag`.
async fn sync_session(server: &MockServer, store: std::path::PathBuf) -> Arc<McpSession> {
    let mut config = Config::default();
    config.teregen_api_v2 = server.uri();
    let session = McpSession::new(config);
    session.set_teregen_writer(fixture_writer(server, store));
    {
        let mut guard = session.session().lock().await;
        for rrid in [RRID, OTHER] {
            let mut report = report(&guard, rrid, Some(MAINTENANCE_OBS));
            let base = report.base_mut();
            base.statistics_served = true;
            base.document_etag = Some("\"srv\"".to_owned());
            guard.templates.add(Box::new(report));
        }
        guard
            .with_report_mut(RRID, |r| {
                r.base_mut().statistics_local =
                    Some(serde_json::from_value(json!({"tokens": {"harness": "h"}})).unwrap());
            })
            .unwrap();
    }
    session
}

fn puts_to(requests: &[wiremock::Request], rrid: &str) -> Vec<Value> {
    requests
        .iter()
        .filter(|r| {
            r.method == wiremock::http::Method::PUT && r.url.path() == format!("/reports/{rrid}")
        })
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect()
}

/// Sync writes a served template, adopts the stored copy, and refuses one
/// whose schema drifted. Mutations caught: the result not adopted (`ETag`),
/// the drift refusal dropped, and the waits not replaced by this session's
/// (an earlier `stale` wait sent).
#[tokio::test]
async fn report_statistics_sync_writes_adopts_and_refuses_a_drifted_schema() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    mount_teregen_auth(&server).await;
    mount_teregen_copy(&server, RRID).await;
    let session = sync_session(&server, dir.path().join("token.json")).await;
    {
        let mut guard = session.session().lock().await;
        guard
            .with_report_mut(RRID, |r| {
                r.base_mut().statistics_waits =
                    serde_json::from_value(json!({"stale": 9})).unwrap();
            })
            .unwrap();
        guard
            .with_report_mut(OTHER, |r| {
                let base = r.base_mut();
                base.schema_drift = Some("/properties/zz".to_owned());
                base.statistics_local =
                    Some(serde_json::from_value(json!({"tokens": {"harness": "o"}})).unwrap());
            })
            .unwrap();
    }

    let out = call(&session, "report_statistics_sync", json!({})).await;

    assert_eq!(out["results"][RRID], json!("stored"), "{out}");
    let other = out["results"][OTHER].as_str().unwrap();
    assert!(other.contains("differs"), "{other}");
    let requests = server.received_requests().await.unwrap();
    let sent = puts_to(&requests, RRID);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["statistics"], json!({"tokens": {"harness": "h"}}));
    assert!(requests.iter().all(|r| !r.url.path().ends_with(OTHER)));
    let etag = {
        let guard = session.session().lock().await;
        guard
            .with_report(RRID, |r| r.base().document_etag.clone())
            .unwrap()
    };
    assert_eq!(etag.as_deref(), Some("\"new\""));
}

/// Sync moves the saved copy of a template's uncommitted edits to the stored
/// copy's `ETag`, so a restart still restores them. Mutation caught: the
/// saved copy left on the `ETag` TeReGen no longer holds.
#[tokio::test]
async fn report_statistics_sync_moves_the_saved_edits_to_the_stored_copy() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    mount_teregen_auth(&server).await;
    mount_teregen_copy(&server, RRID).await;
    let session = sync_session(&server, dir.path().join("token.json")).await;
    let wd = dir.path().join("report");
    session
        .session()
        .lock()
        .await
        .with_report_mut(RRID, |r| {
            let base = r.base_mut();
            base.path = Some(wd.join("log"));
            base.mark_document_authored(&["/comment"]).expect("saved");
        })
        .unwrap();
    let saved = || -> Value {
        let file = mtui_testreport::uncommitted::file_in(&wd);
        serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap()
    };
    assert_eq!(saved()["etag"], json!("\"srv\""));

    let out = call(&session, "report_statistics_sync", json!({})).await;

    assert_eq!(out["results"][RRID], json!("stored"), "{out}");
    assert_eq!(saved()["etag"], json!("\"new\""));
}

/// Saved edits that cannot be moved to the stored copy's `ETag`, here in a
/// report directory that is not writable, are only logged: the write is
/// `stored` and adopted, and the saved file stays as it was. Mutations
/// caught: the failure reported as the template's result, the warning dropped.
#[cfg(unix)]
#[tokio::test]
#[serial_test::serial(log_level)]
async fn report_statistics_sync_only_logs_saved_edits_it_cannot_move() {
    use std::fs::{Permissions, set_permissions};
    use std::os::unix::fs::PermissionsExt as _;
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    mount_teregen_auth(&server).await;
    mount_teregen_copy(&server, RRID).await;
    let session = sync_session(&server, dir.path().join("token.json")).await;
    let wd = dir.path().join("report");
    session
        .session()
        .lock()
        .await
        .with_report_mut(RRID, |r| {
            let base = r.base_mut();
            base.path = Some(wd.join("log"));
            base.mark_document_authored(&["/comment"]).expect("saved");
        })
        .unwrap();
    let file = mtui_testreport::uncommitted::file_in(&wd);
    let saved = std::fs::read(&file).unwrap();
    set_permissions(&wd, Permissions::from_mode(0o500)).unwrap();
    std::fs::write(wd.join("probe"), b"")
        .expect_err("premise: the directory is not writable (root?)");

    let sync = try_call(&session, "report_statistics_sync", json!({}));
    let (out, logged) = crate::log_level::logged_by(sync).await;

    // Lets `tempdir` clean up.
    set_permissions(&wd, Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        out.expect("the tool succeeds"),
        json!({"results": {RRID: "stored", OTHER: "nothing to send"}})
    );
    let warning = "uncommitted document edits not saved";
    let warned = logged.iter().filter(|line| *line == warning).count();
    assert_eq!(warned, 1, "{logged:?}");
    let guard = session.session().lock().await;
    let etag = guard.with_report(RRID, |r| r.base().document_etag.clone());
    assert_eq!(etag.unwrap().as_deref(), Some("\"new\""));
    assert!(std::fs::read(&file).unwrap() == saved);
}

/// Sync saves after the session mutex is released: while the save is stuck
/// on the lock file (a FIFO with no reader), the session can be locked.
/// Mutations caught: the save run inside the session lock, or not at all.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn report_statistics_sync_saves_with_the_session_unlocked() {
    use std::time::{Duration, Instant};
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    mount_teregen_auth(&server).await;
    mount_teregen_copy(&server, RRID).await;
    let session = sync_session(&server, dir.path().join("token.json")).await;
    let wd = dir.path().join("report");
    std::fs::create_dir(&wd).unwrap();
    let fifo = wd.join(mtui_testreport::uncommitted::LOCK_NAME);
    nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
    session
        .session()
        .lock()
        .await
        .with_report_mut(RRID, |r| {
            let base = r.base_mut();
            base.path = Some(wd.join("log"));
            base.document_dirty = true;
        })
        .unwrap();

    let sync = {
        let session = Arc::clone(&session);
        tokio::spawn(async move { call(&session, "report_statistics_sync", json!({})).await })
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut unlocked_while_saving = false;
    // Polled without the runtime's timer: a save run inside the lock stalls it.
    while Instant::now() < deadline && !sync.is_finished() {
        if let Ok(guard) = session.session().try_lock() {
            let etag = guard.with_report(RRID, |r| r.base().document_etag.clone());
            drop(guard);
            if matches!(etag, Ok(Some(etag)) if etag == "\"new\"") && !sync.is_finished() {
                unlocked_while_saving = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    // Frees a stuck save; opened read-write, as a read-only open waits for one.
    let _reader = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&fifo)
        .unwrap();
    let out = tokio::time::timeout(Duration::from_secs(10), sync)
        .await
        .expect("the sync finishes once the FIFO has a reader")
        .unwrap();

    let saved = mtui_testreport::uncommitted::file_in(&wd);
    assert!(saved.is_file(), "the sync saved nothing");
    assert!(
        unlocked_while_saving,
        "the session stayed locked during the save"
    );
    assert_eq!(out["results"][RRID], json!("stored"), "{out}");
}

/// With a minimal and a full report loaded, sync writes the full one and
/// skips the minimal one nobody uploaded to, saying why. Mutation caught: the
/// minimal copy written, which would stop TeReGen replacing it.
#[tokio::test]
async fn report_statistics_sync_skips_a_minimal_report_with_no_tester_content() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    mount_teregen_auth(&server).await;
    mount_teregen_copy(&server, RRID).await;
    let mut minimal: Value = serde_json::from_str(&mtui_types::fixtures::slfo_minimal()).unwrap();
    minimal["id"] = json!(OTHER);
    Mock::given(method("GET"))
        .and(path(format!("/reports/{OTHER}")))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(minimal.to_string())
                .insert_header("etag", "\"srv\""),
        )
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(format!("/reports/{OTHER}")))
        .respond_with(
            ResponseTemplate::new(202)
                .set_body_string(minimal.to_string())
                .insert_header("etag", "\"new\""),
        )
        .mount(&server)
        .await;
    let session = sync_session(&server, dir.path().join("token.json")).await;
    {
        let mut guard = session.session().lock().await;
        guard
            .with_report_mut(OTHER, |r| {
                r.base_mut().statistics_local =
                    Some(serde_json::from_value(json!({"tokens": {"harness": "o"}})).unwrap());
            })
            .unwrap();
    }

    let out = call(&session, "report_statistics_sync", json!({})).await;

    assert_eq!(
        out,
        json!({"results": {
            RRID: "stored",
            OTHER: "skipped: a minimal report with no tester content yet, which this write \
                    would stop TeReGen replacing with the full report; the statistics go with \
                    the next `commit` of this report, do not commit for them alone",
        }})
    );
    let requests = server.received_requests().await.unwrap();
    assert_eq!(puts_to(&requests, RRID).len(), 1);
    assert!(puts_to(&requests, OTHER).is_empty());
}

/// A section TeReGen already holds is not written again, so its `ETag` stays.
/// Mutation caught: the early return dropped, which PUTs the same section.
#[tokio::test]
async fn report_statistics_sync_sends_nothing_teregen_already_holds() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    mount_teregen_auth(&server).await;
    let mut copy: Value = serde_json::from_str(MAINTENANCE_OBS).unwrap();
    copy["id"] = json!(RRID);
    copy["statistics"] = json!({"tokens": {"harness": "h"}});
    Mock::given(method("GET"))
        .and(path(format!("/reports/{RRID}")))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(copy.to_string())
                .insert_header("etag", "\"srv\""),
        )
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(202).insert_header("etag", "\"new\""))
        .mount(&server)
        .await;
    let session = sync_session(&server, dir.path().join("token.json")).await;

    let out = call(&session, "report_statistics_sync", json!({})).await;

    assert_eq!(out["results"][RRID], json!("nothing to send"), "{out}");
    assert!(puts_to(&server.received_requests().await.unwrap(), RRID).is_empty());
    let etag = {
        let guard = session.session().lock().await;
        guard
            .with_report(RRID, |r| r.base().document_etag.clone())
            .unwrap()
    };
    assert_eq!(etag.as_deref(), Some("\"srv\""));
}

/// Tells the test its request arrived, then answers only once the test
/// releases it (or drops the release).
struct HeldOpen {
    arrived: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    response: ResponseTemplate,
}

impl wiremock::Respond for HeldOpen {
    fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
        if let Some(arrived) = self.arrived.lock().unwrap().take() {
            let _ = arrived.send(());
        }
        let _ = self.release.lock().unwrap().recv();
        self.response.clone()
    }
}

/// Another template's call returns while the sync's GET is still open.
/// Mutation caught: the session mutex held across the round trip, which
/// leaves the other call waiting on a GET that waits for it.
#[tokio::test]
async fn report_statistics_sync_does_not_hold_the_session_across_its_round_trip() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    mount_teregen_auth(&server).await;
    let (arrived, on_arrival) = tokio::sync::oneshot::channel();
    let (release, released) = std::sync::mpsc::channel();
    mount_teregen_copy_with(&server, RRID, |response| HeldOpen {
        arrived: std::sync::Mutex::new(Some(arrived)),
        release: std::sync::Mutex::new(released),
        response,
    })
    .await;
    let session = sync_session(&server, dir.path().join("token.json")).await;

    let syncing = {
        let session = Arc::clone(&session);
        tokio::spawn(async move { call(&session, "report_statistics_sync", json!({})).await })
    };
    on_arrival.await.unwrap();
    let probe = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        call(&session, "report_sections", json!({"template": OTHER})),
    )
    .await;
    release.send(()).unwrap();

    assert!(probe.is_ok(), "the other call waited for the sync's GET");
    assert_eq!(syncing.await.unwrap()["results"][RRID], json!("stored"));
}

/// A call dropped while its PUT is open still adopts the stored copy, so the
/// next `commit` does not meet a stale `ETag`. Mutation caught: the write
/// awaited inline instead of spawned, which drops it with the call.
#[tokio::test]
async fn report_statistics_sync_dropped_mid_put_still_adopts_the_write() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    mount_teregen_auth(&server).await;
    let mut copy: Value = serde_json::from_str(MAINTENANCE_OBS).unwrap();
    copy["id"] = json!(RRID);
    Mock::given(method("GET"))
        .and(path(format!("/reports/{RRID}")))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(copy.to_string())
                .insert_header("etag", "\"srv\""),
        )
        .mount(&server)
        .await;
    let (arrived, on_arrival) = tokio::sync::oneshot::channel();
    let (release, released) = std::sync::mpsc::channel();
    Mock::given(method("PUT"))
        .and(path(format!("/reports/{RRID}")))
        .and(header("if-match", "\"srv\""))
        .respond_with(HeldOpen {
            arrived: std::sync::Mutex::new(Some(arrived)),
            release: std::sync::Mutex::new(released),
            response: ResponseTemplate::new(202)
                .set_body_string(copy.to_string())
                .insert_header("etag", "\"new\""),
        })
        .mount(&server)
        .await;
    let session = sync_session(&server, dir.path().join("token.json")).await;

    tokio::select! {
        out = call(&session, "report_statistics_sync", json!({})) => {
            panic!("the call returned while its PUT was held open: {out}")
        }
        put = on_arrival => put.unwrap(),
    }
    release.send(()).unwrap();
    let landed = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.scoped_lock(Some(RRID)),
    )
    .await
    .expect("the write still holds RRID's lock");
    drop(landed);

    let etag = {
        let guard = session.session().lock().await;
        guard
            .with_report(RRID, |r| r.base().document_etag.clone())
            .unwrap()
    };
    assert_eq!(etag.as_deref(), Some("\"new\""));
}

/// A cancel stops the sync before its next template and says so. Mutation
/// caught: the token not checked, which writes RRID.
#[tokio::test]
async fn report_statistics_sync_stops_on_a_cancel() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    mount_teregen_auth(&server).await;
    mount_teregen_copy(&server, RRID).await;
    let session = sync_session(&server, dir.path().join("token.json")).await;
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();

    let out = mtui_mcp::dispatch_document_tool_cancellable(
        &session,
        "report_statistics_sync",
        &Map::new(),
        None,
        &cancel,
    )
    .await
    .unwrap();

    assert_eq!(out, json!({"results": {}, "cancelled": true}));
    assert!(server.received_requests().await.unwrap().is_empty());
}

/// Cancels `token` as its request arrives: a cancel caused by the request,
/// not by a timer.
struct CancelOnRequest {
    token: tokio_util::sync::CancellationToken,
    response: ResponseTemplate,
}

impl wiremock::Respond for CancelOnRequest {
    fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
        self.token.cancel();
        self.response.clone()
    }
}

/// A cancel during one template's write finishes that template and stops
/// before the next. Mutation caught: the token checked only before the first
/// template, which writes OTHER too.
#[tokio::test]
async fn report_statistics_sync_stops_before_the_next_template_on_a_cancel() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    mount_teregen_auth(&server).await;
    let cancel = tokio_util::sync::CancellationToken::new();
    mount_teregen_copy_with(&server, RRID, |response| CancelOnRequest {
        token: cancel.clone(),
        response,
    })
    .await;
    mount_teregen_copy(&server, OTHER).await;
    let session = sync_session(&server, dir.path().join("token.json")).await;
    {
        let mut guard = session.session().lock().await;
        guard
            .with_report_mut(OTHER, |r| {
                r.base_mut().statistics_local =
                    Some(serde_json::from_value(json!({"tokens": {"harness": "o"}})).unwrap());
            })
            .unwrap();
    }

    let out = mtui_mcp::dispatch_document_tool_cancellable(
        &session,
        "report_statistics_sync",
        &Map::new(),
        None,
        &cancel,
    )
    .await
    .unwrap();

    assert_eq!(out, json!({"results": {RRID: "stored"}, "cancelled": true}));
    let requests = server.received_requests().await.unwrap();
    assert_eq!(puts_to(&requests, RRID).len(), 1);
    assert!(requests.iter().all(|r| !r.url.path().ends_with(OTHER)));
}

/// Mutation caught: an empty success with nothing loaded.
#[tokio::test]
async fn report_statistics_sync_is_refused_with_nothing_loaded() {
    let session = McpSession::new(Config::default());

    let msg = refusal(&session, "report_statistics_sync", json!({})).await;

    assert!(msg.contains("no report loaded"), "{msg}");
}

// ---- writer / takeover -------------------------------------------------- //

fn held_message(rrid: &str, holder: &str) -> String {
    format!(
        "template {rrid} is held by writer `{holder}`; nothing was written. To replace that \
         writer, repeat the write with your own `writer` and `takeover=\"{holder}\"`"
    )
}

/// A verdict write to `rrid` carrying `extra`, `writer` and `takeover` among it.
async fn try_verdict(
    session: &McpSession,
    rrid: &str,
    value: &str,
    extra: Value,
) -> Result<Value, String> {
    let mut kwargs = json!({"section": "verdict", "value": value, "template": rrid});
    for (key, arg) in extra.as_object().unwrap() {
        kwargs[key] = arg.clone();
    }
    try_call(session, "report_section_write", kwargs)
        .await
        .map_err(|e| e.stderr)
}

async fn verdict(session: &McpSession, rrid: &str) -> Value {
    let args = json!({"section": "verdict", "template": rrid});
    call(session, "report_section_read", args).await["data"].clone()
}

/// A session with `RRID` and `OTHER` loaded.
async fn loaded_two() -> Arc<McpSession> {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let mut guard = session.session().lock().await;
    let second = report(&guard, OTHER, Some(MAINTENANCE_OBS));
    guard.templates.add(Box::new(second));
    drop(guard);
    session
}

/// Mutations caught: the hold never taken; the holder's own tag refused; a
/// held template admitting another tag or an untagged write; an unheld one
/// refusing an untagged write.
#[tokio::test]
async fn a_tagged_write_holds_the_template_against_other_writers() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    try_verdict(&session, RRID, "FAILED", json!({}))
        .await
        .unwrap();
    try_verdict(&session, RRID, "PASSED", json!({}))
        .await
        .unwrap();

    try_verdict(&session, RRID, "FAILED", json!({"writer": "agent-a"}))
        .await
        .unwrap();
    try_verdict(&session, RRID, "PASSED", json!({"writer": "agent-a"}))
        .await
        .unwrap();

    let held = state(&session, RRID).await;
    for extra in [json!({"writer": "agent-b"}), json!({})] {
        let msg = try_verdict(&session, RRID, "FAILED", extra.clone())
            .await
            .unwrap_err();
        assert_eq!(msg, held_message(RRID, "agent-a"), "{extra}");
        assert_eq!(state(&session, RRID).await, held, "{extra}");
    }
}

/// Mutations caught: `takeover` ignored; the hold left with the replaced
/// writer; a retried takeover refused once it has landed.
#[tokio::test]
async fn a_takeover_naming_the_holder_moves_the_hold() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    try_verdict(&session, RRID, "PASSED", json!({"writer": "agent-a"}))
        .await
        .unwrap();

    let takeover = json!({"writer": "agent-b", "takeover": "agent-a"});
    try_verdict(&session, RRID, "FAILED", takeover.clone())
        .await
        .unwrap();
    assert_eq!(verdict(&session, RRID).await, "FAILED");

    let msg = try_verdict(&session, RRID, "PASSED", json!({"writer": "agent-a"})).await;
    assert_eq!(msg.unwrap_err(), held_message(RRID, "agent-b"));
    try_verdict(&session, RRID, "PASSED", takeover)
        .await
        .unwrap();
    try_verdict(&session, RRID, "FAILED", json!({"writer": "agent-b"}))
        .await
        .unwrap();
}

/// Mutation caught: a takeover admitted whoever holds the template.
#[tokio::test]
async fn a_takeover_naming_a_replaced_holder_is_refused() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    try_verdict(&session, RRID, "PASSED", json!({"writer": "agent-a"}))
        .await
        .unwrap();
    let first = json!({"writer": "agent-b", "takeover": "agent-a"});
    try_verdict(&session, RRID, "FAILED", first).await.unwrap();

    let held = state(&session, RRID).await;
    let late = json!({"writer": "agent-c", "takeover": "agent-a"});
    let msg = try_verdict(&session, RRID, "PASSED", late)
        .await
        .unwrap_err();
    assert_eq!(msg, held_message(RRID, "agent-b"));
    assert_eq!(state(&session, RRID).await, held);
    try_verdict(&session, RRID, "PASSED", json!({"writer": "agent-b"}))
        .await
        .unwrap();
}

/// Mutation caught: a takeover refused because nobody holds the template.
#[tokio::test]
async fn a_takeover_of_an_unheld_template_takes_the_hold() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let takeover = json!({"writer": "agent-b", "takeover": "agent-a"});
    try_verdict(&session, RRID, "PASSED", takeover)
        .await
        .unwrap();
    let msg = try_verdict(&session, RRID, "FAILED", json!({}))
        .await
        .unwrap_err();
    assert_eq!(msg, held_message(RRID, "agent-b"));
}

/// Mutation caught: `takeover` alone taken as a tag of its own, or as a way
/// past the holder.
#[tokio::test]
async fn a_takeover_without_a_writer_is_refused() {
    const NEEDS_WRITER: &str = "`takeover` needs `writer`, the tag that takes the template over";
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let clean = state(&session, RRID).await;
    let alone = json!({"takeover": "agent-a"});
    let msg = try_verdict(&session, RRID, "PASSED", alone.clone())
        .await
        .unwrap_err();
    assert_eq!(msg, NEEDS_WRITER);
    assert_eq!(state(&session, RRID).await, clean);

    try_verdict(&session, RRID, "PASSED", json!({"writer": "agent-a"}))
        .await
        .unwrap();
    let msg = try_verdict(&session, RRID, "FAILED", alone)
        .await
        .unwrap_err();
    assert_eq!(msg, NEEDS_WRITER);
    assert_eq!(verdict(&session, RRID).await, "PASSED");
}

/// Mutation caught: the hold taken before the write is known to land.
#[tokio::test]
async fn a_refused_write_does_not_take_the_hold() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let tagged = json!({"writer": "agent-a"});
    let invalid = try_verdict(&session, RRID, "NOT-A-VERDICT", tagged).await;
    assert!(invalid.unwrap_err().contains("/verdict"));
    let old = json!({"writer": "agent-a", "if_revision": "r000000000000"});
    let msg = try_verdict(&session, RRID, "PASSED", old)
        .await
        .unwrap_err();
    assert!(msg.starts_with(STALE), "{msg}");
    try_verdict(&session, RRID, "PASSED", json!({}))
        .await
        .unwrap();
}

/// Mutation caught: the hold moved before the takeover's write is known to
/// land.
#[tokio::test]
async fn a_refused_takeover_does_not_move_the_hold() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let holder = json!({"writer": "agent-a"});
    try_verdict(&session, RRID, "PASSED", holder.clone())
        .await
        .unwrap();

    let old = json!({"writer": "agent-b", "takeover": "agent-a", "if_revision": "r000000000000"});
    let msg = try_verdict(&session, RRID, "FAILED", old)
        .await
        .unwrap_err();
    assert!(msg.starts_with(STALE), "{msg}");
    let invalid = json!({"writer": "agent-b", "takeover": "agent-a"});
    let msg = try_verdict(&session, RRID, "NOT-A-VERDICT", invalid).await;
    assert!(msg.unwrap_err().contains("/verdict"));
    try_verdict(&session, RRID, "FAILED", holder).await.unwrap();
}

/// Mutation caught: the revision checked before the holder.
#[tokio::test]
async fn the_holder_is_checked_before_the_revision() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let holder = json!({"writer": "agent-a"});
    try_verdict(&session, RRID, "PASSED", holder).await.unwrap();
    let other = json!({"writer": "agent-b", "if_revision": "r000000000000"});
    let msg = try_verdict(&session, RRID, "FAILED", other)
        .await
        .unwrap_err();
    assert_eq!(msg, held_message(RRID, "agent-a"));
}

/// Mutation caught: a hold matched by RRID, or without comparing the loaded
/// entry, so it outlives the template it was taken on.
#[tokio::test]
async fn an_unload_or_a_reload_drops_the_hold() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    try_verdict(&session, RRID, "PASSED", json!({"writer": "agent-a"}))
        .await
        .unwrap();
    {
        let mut guard = session.session().lock().await;
        let again = report(&guard, RRID, Some(MAINTENANCE_OBS));
        guard.templates.add(Box::new(again));
    }
    try_verdict(&session, RRID, "FAILED", json!({}))
        .await
        .unwrap();

    try_verdict(&session, RRID, "PASSED", json!({"writer": "agent-a"}))
        .await
        .unwrap();
    {
        let mut guard = session.session().lock().await;
        guard.templates.remove(RRID).await.unwrap();
        let again = report(&guard, RRID, Some(MAINTENANCE_OBS));
        guard.templates.add(Box::new(again));
    }
    try_verdict(&session, RRID, "FAILED", json!({"writer": "agent-b"}))
        .await
        .unwrap();
}

/// Mutation caught: one hold for the session instead of one per template.
#[tokio::test]
async fn each_template_has_its_own_writer() {
    let session = loaded_two().await;
    try_verdict(&session, RRID, "PASSED", json!({"writer": "agent-a"}))
        .await
        .unwrap();
    try_verdict(&session, OTHER, "PASSED", json!({}))
        .await
        .unwrap();
    try_verdict(&session, OTHER, "FAILED", json!({"writer": "agent-b"}))
        .await
        .unwrap();

    let msg = try_verdict(&session, RRID, "FAILED", json!({"writer": "agent-b"})).await;
    assert_eq!(msg.unwrap_err(), held_message(RRID, "agent-a"));
    let msg = try_verdict(&session, OTHER, "PASSED", json!({"writer": "agent-a"})).await;
    assert_eq!(msg.unwrap_err(), held_message(OTHER, "agent-b"));
    try_verdict(&session, RRID, "FAILED", json!({"writer": "agent-a"}))
        .await
        .unwrap();
}

/// Mutation caught: one board for the process. The two sessions share one
/// loaded entry, as nothing else could tell their boards apart.
#[tokio::test]
async fn each_session_has_its_own_writers() {
    let first = loaded(Some(MAINTENANCE_OBS)).await;
    let second = McpSession::new(Config::default());
    let entry = first.session().lock().await.templates.handle(RRID).unwrap();
    assert!(second.session().lock().await.adopt_template(RRID, entry));

    try_verdict(&first, RRID, "PASSED", json!({"writer": "agent-a"}))
        .await
        .unwrap();
    try_verdict(&second, RRID, "FAILED", json!({}))
        .await
        .unwrap();
    try_verdict(&second, RRID, "PASSED", json!({"writer": "agent-b"}))
        .await
        .unwrap();
    let msg = try_verdict(&first, RRID, "FAILED", json!({"writer": "agent-b"})).await;
    assert_eq!(msg.unwrap_err(), held_message(RRID, "agent-a"));
}

/// Mutations caught: the length bound off by one or dropped; a tag holding
/// whitespace, a C0 or C1 control character, an escape sequence, DEL, a
/// quote, a line separator or a non-ASCII letter accepted; the refused tag
/// echoed; `takeover` left unchecked.
#[tokio::test]
async fn a_bad_tag_is_refused_and_never_echoed() {
    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let clean = state(&session, RRID).await;
    let long = "a".repeat(65);
    for bad in [
        "",
        " ",
        "a b",
        "a\nb",
        "a\u{7}",
        "a\u{1b}",
        "a\u{1b}[31m",
        "a\u{0}",
        "a\u{7f}",
        "a`b",
        "a\"b",
        "é",
        "a\u{9b}",
        "a\u{2028}",
        "a\u{202e}b",
        &long,
    ] {
        for key in ["writer", "takeover"] {
            let extra = if key == "writer" {
                json!({"writer": bad})
            } else {
                json!({"writer": "agent-a", "takeover": bad})
            };
            let msg = try_verdict(&session, RRID, "PASSED", extra)
                .await
                .unwrap_err();
            assert_eq!(
                msg,
                format!("`{key}` must be 1 to 64 ASCII letters, digits or `._:@-`"),
                "{bad:?}"
            );
        }
    }
    let msg = try_verdict(&session, RRID, "PASSED", json!({"writer": 1})).await;
    assert_eq!(msg.unwrap_err(), "writer must be a string, got 1");
    assert_eq!(state(&session, RRID).await, clean);

    let longest = format!("{}.A_z:9@-", "a".repeat(56));
    assert_eq!(longest.len(), 64);
    try_verdict(&session, RRID, "PASSED", json!({"writer": longest}))
        .await
        .unwrap();
    let msg = try_verdict(&session, RRID, "FAILED", json!({}))
        .await
        .unwrap_err();
    assert_eq!(msg, held_message(RRID, &longest));
}

/// Mutations caught: a write tool without the properties, or one that skips
/// the holder check; the statistics tools gated by a tag that names the
/// document's writer, or taking a `writer` they do not advertise.
#[tokio::test]
async fn every_write_tool_is_held_by_the_writer_tag() {
    for d in document_tool_descriptors().iter().filter(|d| !d.read_only) {
        let props = d.input_schema["properties"].as_object().unwrap();
        let tagged = WRITE_TOOLS.contains(&d.name.as_str());
        for key in ["writer", "takeover"] {
            assert_eq!(props.contains_key(key), tagged, "{} {key}", d.name);
            let required = d.input_schema.get("required").and_then(Value::as_array);
            assert!(
                required.is_none_or(|r| !r.contains(&json!(key))),
                "{}",
                d.name
            );
        }
    }

    let session = loaded(Some(MAINTENANCE_OBS)).await;
    let tag = |mut kwargs: Value, writer: &str| {
        kwargs["writer"] = json!(writer);
        kwargs
    };
    for tool in WRITE_TOOLS {
        let kwargs = write_kwargs(&session, tool).await;
        if tool == WRITE_TOOLS[0] {
            call(&session, tool, tag(kwargs, "agent-a")).await;
            continue;
        }
        let before = state(&session, RRID).await;
        for refused in [kwargs.clone(), tag(kwargs.clone(), "agent-b")] {
            let msg = refusal(&session, tool, refused).await;
            assert_eq!(msg, held_message(RRID, "agent-a"), "{tool}");
        }
        assert_eq!(state(&session, RRID).await, before, "{tool}");
        call(&session, tool, tag(kwargs, "agent-a")).await;
        assert_ne!(state(&session, RRID).await, before, "{tool}");
    }

    serve_statistics(&session, RRID).await;
    let untagged = json!({"statistics": {"time": {"wall": {"total": 5}}}});
    call(&session, "report_statistics_write", untagged).await;
    assert_eq!(
        local_statistics(&session, RRID).await["time"]["wall"]["total"],
        5.0
    );
    let tagged = json!({"statistics": {"time": {"wall": {"total": 7}}}, "writer": "agent-a"});
    for (tool, kwargs) in [
        ("report_statistics_write", tagged),
        ("report_statistics_sync", json!({"writer": "agent-a"})),
    ] {
        let msg = refusal(&session, tool, kwargs).await;
        assert_eq!(msg, "unknown argument(s): writer", "{tool}");
    }
    assert_eq!(
        local_statistics(&session, RRID).await["time"]["wall"]["total"],
        5.0
    );
}
