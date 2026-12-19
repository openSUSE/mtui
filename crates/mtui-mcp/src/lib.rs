//! `mtui-mcp` library — MCP server internals synthesised from the command
//! registry.
//!
//! The `mtui-mcp` binary is a thin runner over this crate ([`run`]). The server
//! modules ([`capture`], [`session`], [`provider`], [`server`], …) are gated
//! behind the `mcp` feature so the default build (and the `mtui` REPL, which
//! never depends on this crate's server) does not pull in the rmcp SDK.

// `args` is ungated — it is only the process-arg parser, no rmcp/server code — so
// the `xtask` completion/man generator can reach `McpArgs::command()` without
// dragging the MCP server graph into that build.
pub mod args;
#[cfg(feature = "mcp")]
pub(crate) mod argv;
#[cfg(feature = "mcp")]
pub(crate) mod audit;
#[cfg(feature = "mcp")]
pub(crate) mod call_log;
#[cfg(feature = "mcp")]
pub mod capture;
#[cfg(feature = "mcp")]
pub mod deny;
#[cfg(feature = "mcp")]
pub mod document_tools;
#[cfg(feature = "mcp")]
pub(crate) mod instance_ids;
#[cfg(feature = "mcp")]
pub(crate) mod lock_board;
#[cfg(feature = "mcp")]
pub(crate) mod otel;
#[cfg(feature = "mcp")]
pub(crate) mod panic_guard;
#[cfg(feature = "mcp")]
pub mod profiles;
#[cfg(feature = "mcp")]
pub mod provider;
#[cfg(feature = "mcp")]
pub(crate) mod published_tools;
#[cfg(feature = "mcp")]
pub(crate) mod report_files;
#[cfg(feature = "mcp")]
pub(crate) mod schema;
#[cfg(feature = "mcp")]
pub mod server;
#[cfg(feature = "mcp")]
pub mod session;
#[cfg(feature = "mcp")]
pub mod session_tools;
#[cfg(feature = "mcp")]
pub mod slim;
/// One `tracing` capture shared by the crate's unit tests: `set_global_default`
/// succeeds once, so a second copy in a test module would capture nothing.
#[cfg(all(test, feature = "mcp"))]
pub(crate) mod test_log;
#[cfg(all(test, feature = "mcp"))]
pub(crate) mod testkit;
#[cfg(feature = "mcp")]
pub(crate) mod tool_args;
#[cfg(feature = "mcp")]
pub mod tools;
#[cfg(feature = "mcp")]
pub mod transfer_tools;
#[cfg(feature = "mcp")]
pub(crate) mod util;
#[cfg(feature = "mcp")]
pub(crate) mod writers;

pub use args::{McpArgs, Transport};
#[cfg(feature = "mcp")]
pub use document_tools::{
    dispatch_document_tool, dispatch_document_tool_cancellable, document_tool_descriptors,
};
#[cfg(feature = "mcp")]
pub use profiles::{CORE, resolve_keep_set};
#[cfg(feature = "mcp")]
pub use provider::{LogLevelControl, SessionRegistry};
#[cfg(feature = "mcp")]
pub use server::McpServer;
#[cfg(feature = "mcp")]
pub use session::{JobState, JobView, McpCommandError, McpSession, TeregenWriter};
#[cfg(feature = "mcp")]
pub use session_tools::session_tool_descriptors;
#[cfg(feature = "mcp")]
pub use slim::slim_input_schema;
#[cfg(feature = "mcp")]
pub use tools::{ToolDescriptor, ToolRoute, build_tools, job_tool_descriptors};
#[cfg(feature = "mcp")]
pub use transfer_tools::{dispatch_transfer_tool, transfer_tool_descriptors};

#[cfg(feature = "mcp")]
mod runner;
#[cfg(feature = "mcp")]
pub use runner::{http_app, http_sessions, install_log_subscriber, run};
