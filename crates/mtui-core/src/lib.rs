//! `mtui-core` — the command engine and composition root.
//!
//! This crate wires the lower crates together behind a uniform command surface
//! consumed by both the REPL and MCP:
//!
//! * [`Command`] — the trait every command implements, with the template
//!   fan-out engine ([`Command::run`]) and its [`Scope`] policy.
//! * [`CommandError`] / [`CommandResult`] — the command-layer error hierarchy.
//! * [`Session`] — the explicitly-passed command state, holding the
//!   [`TemplateRegistry`] and [`CommandPromptDisplay`].
//! * The command [`Registry`] and the line-dispatch [`engine`].
//! * [`args`] — the top-level process argument parser.
//! * [`log_filter`] — the `tracing` filter policy shared by both entrypoints.
//! * The [`display`] surface: the `list_*` family, `show_log`, the three-way
//!   [`ColorMode`], and the `page` pager.
//! * [`entrypoint`] — the process [`ExitStatus`] contract.

pub mod args;
mod attaching;
pub mod command;
pub mod commands;
pub mod display;
pub mod engine;
pub mod entrypoint;
pub mod error;
pub(crate) mod fold;
pub mod instance;
pub mod log_filter;
pub mod log_ref;
pub(crate) mod protocol_store;
pub mod registry;
pub mod review;
pub(crate) mod route;
pub mod session;
pub mod template_registry;
pub mod template_scope;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

pub use args::{Args, ColorArg, LONG_VERSION, Sut, Update};
pub use command::{
    Command, OneTemplate, ResolvedTemplates, Scope, accepts_all_templates, addresses_template,
    resolve_command_templates, resolved_scope,
};
pub use display::{ColorMode, CommandPromptDisplay};
pub use engine::{EngineError, command_parser, dispatch_argv, dispatch_command, dispatch_line};
pub use entrypoint::ExitStatus;
pub use error::{CommandError, CommandResult};
pub use instance::Instance;
pub use log_filter::{
    LogDirectives, TRANSPORT_DEBUG_NOTICE, TRANSPORT_LOG_CARVE_OUT, TRANSPORT_LOG_TARGETS,
    level_directive, resolve_log_directives, resolve_log_directives_from,
};
pub use registry::{MCP_DENYLIST, Registry, register_all};
pub use session::{
    Activation, HOST_CLOSE_TIMEOUT, LoadPublisher, LoadStopped, LogLevel, LogLevelSink, NotifySink,
    ReportAccess, Session,
};
pub use template_registry::{ReportEntry, TemplateRegistry};
pub use template_scope::{SingleTemplate, ambiguous_template_message, canonical_template_name};
