//! Anti-drift test for #575: the three surfaces that resolve "which template
//! does this call address" — the core fan-out driver's `Scope::Explicit` path,
//! the `get`/`put` transfer tools, and the `report_*` tools — must render
//! the byte-identical ambiguity stem when several templates are loaded and none
//! is named. All three ultimately call
//! [`mtui_core::ambiguous_template_message`]; this test is what would catch one
//! of them re-hand-rolling its own wording instead.

#![cfg(feature = "mcp")]

use std::sync::Arc;
use std::time::Duration;

use mtui_config::Config;
use mtui_core::{Registry, ambiguous_template_message, register_all};
use mtui_mcp::{McpSession, dispatch_document_tool, dispatch_transfer_tool};
use mtui_testreport::{ObsReport, TestReport};
use mtui_types::RequestReviewID;
use mtui_types::report_document::ReportDocument;
use serde_json::{Map, Value, json};

const RRID_A: &str = "SUSE:Maintenance:1:1";
const RRID_B: &str = "SUSE:Maintenance:2:2";

/// A session with two loaded templates, neither active pointer addressable
/// from outside (headless, like every real MCP session).
async fn two_loaded() -> Arc<McpSession> {
    let session = McpSession::new(Config::default());
    let mut guard = session.session().lock().await;
    for rrid in [RRID_A, RRID_B] {
        let mut report = ObsReport::new(guard.config.clone());
        report.base_mut().rrid = Some(RequestReviewID::parse(rrid).unwrap());
        guard.templates.add(Box::new(report));
    }
    drop(guard);
    session
}

/// The stem every surface's refusal must contain verbatim.
fn expected_stem() -> String {
    let loaded = vec![RRID_A.to_owned(), RRID_B.to_owned()];
    // Only the stem — "more than one template is loaded (...)" — is shared;
    // each surface's own remedy differs by design (#575 decision 5), so this
    // helper strips the remedy off `ambiguous_template_message`'s output.
    let full = ambiguous_template_message(&loaded, "REMEDY");
    full.split("; REMEDY").next().unwrap().to_owned()
}

#[tokio::test]
async fn core_dispatch_explicit_scope_matches_the_shared_stem() {
    let session = two_loaded().await;
    let registry: Registry = register_all();

    let err = session
        .run_command(&registry, "update", &[])
        .await
        .expect_err("ambiguous headless dispatch must refuse");
    assert!(
        err.stderr.contains(&expected_stem()),
        "core dispatch stderr must contain the shared stem: {}",
        err.stderr
    );
}

/// Kills the REPL's flags in an MCP reply, and offering `all_templates` to a pinned call.
#[tokio::test]
async fn the_refusal_offers_only_what_the_call_accepts() {
    let session = two_loaded().await;
    let registry: Registry = register_all();
    let named = format!("{}; pass template=<RRID>", expected_stem());
    let offered = format!("{named}, or all_templates=true to run it on all 2");
    let pinned = "if_revision names one template's document; drop all_templates and pick one \
                  with template=<RRID>"
        .to_owned();
    let argv = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();

    for (name, args, expected) in [
        ("update", argv(&[]), &offered),
        ("commit", argv(&[]), &offered),
        ("check_hosts", argv(&["--all-templates=false"]), &offered),
        ("check_hosts", argv(&["--json"]), &named),
        (
            "check_hosts",
            argv(&["--json", "--all-templates=false"]),
            &named,
        ),
        ("show_log", argv(&["--timing"]), &named),
        (
            "show_log",
            argv(&["--timing", "--all-templates=false"]),
            &named,
        ),
        ("list_metadata", argv(&["--json"]), &named),
        ("report_check", argv(&["--json"]), &named),
        ("show_update_repos", argv(&["--check", "--json"]), &named),
        (
            "show_update_repos",
            argv(&["--check", "--json", "--all-templates=false"]),
            &named,
        ),
        (
            "report_artifact_put",
            argv(&["probe.c", "--content", "x"]),
            &named,
        ),
        ("regenerate", argv(&[]), &named),
        ("commit", argv(&["--if-revision", "r0"]), &named),
        ("approve", argv(&["--if-revision", "r0"]), &named),
        (
            "reject",
            argv(&["-r", "regression", "--if-revision", "r0"]),
            &named,
        ),
        ("request_review", argv(&["--if-revision", "r0"]), &named),
        ("export", argv(&["--if-revision", "r0"]), &named),
        (
            "export",
            argv(&["--if-revision", "r0", "--all-templates=false"]),
            &named,
        ),
        (
            "commit",
            argv(&["--if-revision", "r0", "--all-templates"]),
            &pinned,
        ),
        (
            "approve",
            argv(&["--if-revision", "r0", "--all-templates"]),
            &pinned,
        ),
        (
            "reject",
            argv(&["-r", "regression", "--if-revision", "r0", "--all-templates"]),
            &pinned,
        ),
        (
            "request_review",
            argv(&["--if-revision", "r0", "--all-templates"]),
            &pinned,
        ),
        (
            "export",
            argv(&["--if-revision", "r0", "--all-templates"]),
            &pinned,
        ),
    ] {
        let err = session
            .run_command(&registry, name, &args)
            .await
            .expect_err("ambiguous headless dispatch must refuse");
        assert_eq!(&err.stderr, expected, "{name} {args:?}");
    }

    // The offered remedy is accepted: the call gets past template resolution.
    let err = session
        .run_command(&registry, "commit", &argv(&["--all-templates"]))
        .await
        .expect_err("neither template has a document");
    assert!(err.stderr.contains("fan-out failed on"), "{}", err.stderr);
}

#[tokio::test]
async fn transfer_tool_get_matches_the_shared_stem() {
    let session = two_loaded().await;
    let mut kwargs = Map::new();
    kwargs.insert("remote".to_owned(), json!("/etc/hostname"));

    let err = dispatch_transfer_tool(&session, "get", &kwargs, None)
        .await
        .expect_err("ambiguous get must refuse");
    assert!(
        err.stderr.contains(&expected_stem()),
        "get stderr must contain the shared stem: {}",
        err.stderr
    );
}

#[tokio::test]
async fn report_sections_matches_the_shared_stem() {
    let session = two_loaded().await;

    let err = dispatch_document_tool(&session, "report_sections", &Map::new(), None)
        .await
        .expect_err("ambiguous report_sections must refuse");
    assert!(
        err.stderr.contains(&expected_stem()),
        "report_sections stderr must contain the shared stem: {}",
        err.stderr
    );
}

/// [`two_loaded`] with a document in each, `RRID_A` active.
async fn two_documents() -> Arc<McpSession> {
    let session = two_loaded().await;
    let mut guard = session.session().lock().await;
    for rrid in [RRID_A, RRID_B] {
        guard
            .with_report_mut(rrid, |report| {
                report.base_mut().document = Some(
                    mtui_types::fixtures::MAINTENANCE_OBS
                        .parse::<ReportDocument>()
                        .unwrap(),
                );
            })
            .unwrap();
    }
    assert_eq!(guard.templates.active_rrid(), Some(RRID_A));
    drop(guard);
    session
}

/// Each template's serialised document.
async fn documents(session: &McpSession) -> Vec<String> {
    let guard = session.session().lock().await;
    [RRID_A, RRID_B]
        .map(|rrid| {
            guard
                .with_report(rrid, |r| serde_json::to_string(&r.base().document).unwrap())
                .unwrap()
        })
        .to_vec()
}

fn kwargs(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap()
}

/// With several templates loaded, a call naming no template is refused at
/// once, naming them, while another call holds the active one, and a write
/// changes nothing; naming one writes only it. Kills: the tool taking the
/// active template's lock before resolving its target, which waits out the
/// hold.
#[tokio::test]
async fn a_call_naming_no_template_is_refused_before_any_lock() {
    let session = two_documents().await;
    let before = documents(&session).await;
    let held = session.scoped_lock(Some(RRID_A)).await;
    let writes = [
        (
            "report_section_write",
            json!({"section": "comment", "value": "x"}),
        ),
        ("report_section_clear", json!({"section": "verdict"})),
        (
            "report_field_write",
            json!({"pointer": "/comment", "value": "x"}),
        ),
        (
            "report_field_patch",
            json!({"pointer": "/comment", "old_text": "a", "new_text": "b"}),
        ),
        (
            "report_issue_write",
            json!({"issue_id": "bsc#1", "value": {}}),
        ),
        (
            "report_new_issue_write",
            json!({"issue_id": "bsc#1", "title": "t"}),
        ),
        ("report_new_issue_delete", json!({"issue_id": "bsc#1"})),
        (
            "report_statistics_write",
            json!({"statistics": {"tokens": {"harness": "h"}}}),
        ),
        ("report_section_read", json!({"section": "verdict"})),
        ("report_files", json!({})),
        ("report_file_read", json!({"path": "checkers.log"})),
    ];
    let mut refusals = Vec::new();
    for (name, args) in writes {
        let args = kwargs(args);
        let call = dispatch_document_tool(&session, name, &args, None);
        refusals.push((
            name,
            tokio::time::timeout(Duration::from_secs(10), call).await,
        ));
    }
    let args = kwargs(json!({"content": "x", "filename": "f"}));
    let put = dispatch_transfer_tool(&session, "put", &args, None);
    refusals.push((
        "put",
        tokio::time::timeout(Duration::from_secs(10), put).await,
    ));
    let args = kwargs(json!({"remote": "/etc/hostname"}));
    let get = dispatch_transfer_tool(&session, "get", &args, None);
    refusals.push((
        "get",
        tokio::time::timeout(Duration::from_secs(10), get).await,
    ));
    let registry = register_all();
    let regenerate = session.run_command(&registry, "regenerate", &[]);
    let regenerate = tokio::time::timeout(Duration::from_secs(10), regenerate).await;
    let regenerate = regenerate.map(|out| out.map(|_| Value::Null));
    refusals.push(("regenerate", regenerate));

    let wrong: Vec<String> = refusals
        .into_iter()
        .filter_map(|(name, out)| match out {
            Err(_) => Some(format!("{name} waited on the active template's lock")),
            Ok(Ok(_)) => Some(format!("{name} succeeded")),
            Ok(Err(e)) if !e.stderr.contains(&expected_stem()) => {
                Some(format!("{name}: {}", e.stderr))
            }
            Ok(Err(_)) => None,
        })
        .collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
    assert_eq!(documents(&session).await, before);

    let args = kwargs(json!({"section": "comment", "value": "x", "template": RRID_B}));
    let named = dispatch_document_tool(&session, "report_section_write", &args, None);
    tokio::time::timeout(Duration::from_secs(10), named)
        .await
        .expect("B is not held")
        .expect("a write naming B succeeds");
    let after = documents(&session).await;
    assert_eq!(after[0], before[0]);
    assert_ne!(after[1], before[1]);
    drop(held);
}

/// With one template loaded, a write naming none still takes its lock, and
/// waits while another call holds it. Kills: the refusal skipping the lock.
#[tokio::test(start_paused = true)]
async fn a_write_naming_no_template_on_one_loaded_still_waits_for_its_lock() {
    let session = McpSession::new(Config::default());
    {
        let mut guard = session.session().lock().await;
        let mut report = ObsReport::new(guard.config.clone());
        report.base_mut().rrid = Some(RequestReviewID::parse(RRID_A).unwrap());
        report.base_mut().document = Some(
            mtui_types::fixtures::MAINTENANCE_OBS
                .parse::<ReportDocument>()
                .unwrap(),
        );
        guard.templates.add(Box::new(report));
    }
    let held = session.scoped_lock(Some(RRID_A)).await;
    let args = kwargs(json!({"section": "comment", "value": "x"}));
    let write = dispatch_document_tool(&session, "report_section_write", &args, None);
    assert!(
        tokio::time::timeout(Duration::from_secs(60), write)
            .await
            .is_err(),
        "the write ran under another call's hold"
    );
    drop(held);
    dispatch_document_tool(&session, "report_section_write", &args, None)
        .await
        .expect("the write succeeds once the lock is free");
}
