//! Wire contracts of the session-lifecycle tools and the `session` argument.

#![cfg(feature = "mcp")]

use std::sync::Arc;

use mtui_config::Config;
use mtui_core::register_all;
use mtui_mcp::{McpServer, McpSession, session_tool_descriptors};
use serde_json::{Value, json};

/// Full-schema golden of the three lifecycle tools: names, descriptions,
/// read-only hints and (empty) input schemas.
#[test]
fn session_tool_schemas_snapshot() {
    let rendered: Vec<Value> = session_tool_descriptors()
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
    insta::assert_snapshot!(serde_json::to_string_pretty(&Value::Array(rendered)).unwrap());
}

/// The schemas as served, which the descriptors never show: every tool but
/// `session_open` gains the optional `session` handle argument.
#[test]
fn served_schemas_snapshot() {
    let server = McpServer::new(Arc::new(register_all()), McpSession::new(Config::default()));
    let tools = server.served_tool_list();
    let rendered: Vec<Value> = ["session_open", "session_info", "job_status", "whoami"]
        .iter()
        .map(|name| {
            let tool = tools
                .iter()
                .find(|t| t.name == *name)
                .unwrap_or_else(|| panic!("{name} is served"));
            json!({
                "name": tool.name,
                "input_schema": Value::Object((*tool.input_schema).clone()),
            })
        })
        .collect();
    insta::assert_snapshot!(serde_json::to_string_pretty(&Value::Array(rendered)).unwrap());
}
