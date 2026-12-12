//! Contract test for tool synthesis.
//!
//! Library-level (not stdio) checks that the tool set synthesised from the
//! command registry honours the deny-list, the `config` fan-out, the slow-command
//! `background` flag, and the read-only allow-list. The full stdio round-trip
//! (`tools/list` + `tools/call` over a transport) is gated by
//! `stdio_roundtrip.rs`.

#![cfg(feature = "mcp")]

use mtui_core::register_all;
use mtui_mcp::{build_tools, document_tool_descriptors, job_tool_descriptors};
use serde_json::{Value, json};

/// Deny-listed commands never appear as tools.
#[test]
fn deny_list_is_filtered() {
    let tools = build_tools(&register_all());
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
    for denied in [
        "quit",
        "exit",
        "EOF",
        "edit",
        "shell",
        "help",
        "switch",
        "config_set",
    ] {
        assert!(!names.contains(&denied), "{denied} leaked into tools");
    }
    // Representative exposed commands are present.
    for exposed in ["run", "config_show"] {
        assert!(names.contains(&exposed), "{exposed} should be a tool");
    }
}

/// `config` is fanned out; the bare `config` tool is absent, `config_show`
/// stays for verification, and `config_set` is denied (#410).
#[test]
fn config_fan_out() {
    let tools = build_tools(&register_all());
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
    assert!(!names.contains(&"config"), "bare config must be absent");
    assert!(names.contains(&"config_show"));
    assert!(
        !names.contains(&"config_set"),
        "config_set must be denied: {names:?}"
    );
}

/// #410, listing half: the openQA operator overrides are absent from the
/// synthesised schemas, while the kept surface is intact.
#[test]
fn openqa_override_args_are_absent_from_schemas() {
    use serde_json::Value;

    let tools = build_tools(&register_all());
    let props = |name: &str| {
        tools
            .iter()
            .find(|t| t.name == name)
            .unwrap_or_else(|| panic!("{name} missing"))
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
            .expect("properties object")
            .keys()
            .cloned()
            .collect::<Vec<_>>()
    };
    let overview = props("openqa_overview");
    for denied in [
        "url_openqa",
        "url_dashboard_qam",
        "url_qam",
        "test_pattern",
        "no_fetch",
    ] {
        assert!(
            !overview.contains(&denied.to_owned()),
            "openqa_overview.{denied} exposed: {overview:?}"
        );
    }
    for kept in ["days", "export", "aggregated_groups", "no_aggregated"] {
        assert!(
            overview.contains(&kept.to_owned()),
            "openqa_overview.{kept} missing: {overview:?}"
        );
    }
    let jobs = props("openqa_jobs");
    for denied in ["url_openqa", "url_dashboard_qam"] {
        assert!(
            !jobs.contains(&denied.to_owned()),
            "openqa_jobs.{denied} exposed: {jobs:?}"
        );
    }
    for kept in ["arch", "test", "failed", "limit", "offset", "summary"] {
        assert!(
            jobs.contains(&kept.to_owned()),
            "openqa_jobs.{kept} missing: {jobs:?}"
        );
    }
}

/// Snapshot the synthesised surface — tool name + read_only flag — plus the job
/// tools, so an accidental deny/rename/hint change surfaces in review. The
/// full-schema goldens are `slim_profile.rs`'s job.
#[test]
fn tool_surface_snapshot() {
    let mut rows: Vec<String> = build_tools(&register_all())
        .iter()
        .map(|t| format!("{} read_only={}", t.name, t.read_only))
        .collect();
    rows.sort();

    let mut jobs: Vec<String> = job_tool_descriptors()
        .iter()
        .map(|t| format!("{} read_only={}", t.name, t.read_only))
        .collect();
    jobs.sort();

    let rendered = format!(
        "command tools:\n{}\n\njob tools:\n{}\n",
        rows.join("\n"),
        jobs.join("\n"),
    );
    insta::assert_snapshot!(rendered);
}

/// Full-schema golden for the four job tools: names, descriptions, input schemas
/// (the `wait_seconds` bounds included) and read-only hints. The dispatch derives
/// its allow-list from these `properties`, so this pins that too.
#[test]
fn job_tool_schemas_snapshot() {
    let rendered: Vec<Value> = job_tool_descriptors()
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

/// Every advertised tool schema — synthesised, job and hand-written document
/// alike — must be strict (`additionalProperties: false`), so a client cannot
/// silently pass a misspelled field. A tool regressing to an open schema fails here.
#[test]
fn every_tool_schema_rejects_unknown_properties() {
    let all = build_tools(&register_all())
        .into_iter()
        .chain(job_tool_descriptors())
        .chain(document_tool_descriptors());
    for tool in all {
        assert_eq!(
            tool.input_schema.get("additionalProperties"),
            Some(&Value::Bool(false)),
            "tool `{}` schema must set additionalProperties:false, got {:?}",
            tool.name,
            tool.input_schema.get("additionalProperties"),
        );
    }
}
