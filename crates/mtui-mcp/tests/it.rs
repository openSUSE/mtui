//! Consolidated integration-test entry point.
//!
//! Every integration test in this crate is compiled into this single binary
//! (see `autotests = false` + `[[test]] name = "it"` in Cargo.toml) so the
//! crate + its heavy deps (rmcp/axum under `--all-features`) link once, not once
//! per file. Add new integration tests as a module here, not as a new top-level
//! `tests/*.rs`. Each module keeps its own `#![cfg(feature = "mcp")]` gate.

#[path = "ambiguous_template.rs"]
mod ambiguous_template;
#[path = "document_tools.rs"]
mod document_tools;
#[path = "http_body_limit.rs"]
mod http_body_limit;
#[path = "http_isolation.rs"]
mod http_isolation;
#[path = "json_crush.rs"]
mod json_crush;
#[path = "log_fold.rs"]
mod log_fold;
#[path = "log_level.rs"]
mod log_level;
#[path = "mcp_jobs.rs"]
mod mcp_jobs;
#[path = "nonempty_success.rs"]
mod nonempty_success;
#[path = "published_tools.rs"]
mod published_tools;
#[path = "session_close.rs"]
mod session_close;
#[path = "session_concurrency.rs"]
mod session_concurrency;
#[path = "session_registry.rs"]
mod session_registry;
#[path = "session_tools.rs"]
mod session_tools;
#[path = "slim_profile.rs"]
mod slim_profile;
#[path = "stdio_roundtrip.rs"]
mod stdio_roundtrip;
#[path = "tools_synthesis.rs"]
mod tools_synthesis;
#[path = "transfer_tools.rs"]
mod transfer_tools;
#[path = "unlock_force_scope.rs"]
mod unlock_force_scope;
