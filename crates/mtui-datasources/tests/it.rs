//! Consolidated integration-test entry point.
//!
//! Every integration test in this crate is compiled into this single binary
//! (see `autotests = false` + `[[test]] name = "it"` in Cargo.toml) so the
//! crate + its heavy deps are linked once, not once per file. Add new
//! integration tests as a module here, not as a new top-level `tests/*.rs`.
//!
//! `log_capture`, `mock_agent`, `gzip_util` and `unpooled_server` are shared
//! test support rather than test modules: `log_capture` installs one
//! process-global tracing subscriber, which cannot be done per file.

#[path = "gitea.rs"]
mod gitea;
#[path = "gitea_packages.rs"]
mod gitea_packages;
#[path = "gitea_pulls.rs"]
mod gitea_pulls;
#[path = "gzip_util.rs"]
mod gzip_util;
#[path = "http_client.rs"]
mod http_client;
#[path = "keepalive_host.rs"]
mod keepalive_host;
#[path = "log_capture.rs"]
mod log_capture;
#[path = "mock_agent.rs"]
mod mock_agent;
#[path = "obs_auth.rs"]
mod obs_auth;
#[path = "obs_client.rs"]
mod obs_client;
#[path = "obs_facade.rs"]
mod obs_facade;
#[path = "obs_oscrc.rs"]
mod obs_oscrc;
#[path = "obs_qam.rs"]
mod obs_qam;
#[path = "obs_sshsig.rs"]
mod obs_sshsig;
#[path = "openqa.rs"]
mod openqa;
#[path = "oqa_search.rs"]
mod oqa_search;
#[path = "qem_dashboard.rs"]
mod qem_dashboard;
#[path = "refhost.rs"]
mod refhost;
#[path = "refhosts_benchmark.rs"]
mod refhosts_benchmark;
#[path = "repo_check.rs"]
mod repo_check;
#[path = "slack.rs"]
mod slack;
#[path = "teregen_artifacts.rs"]
mod teregen_artifacts;
#[path = "teregen_auth.rs"]
mod teregen_auth;
#[path = "teregen_document.rs"]
mod teregen_document;
#[path = "teregen_sshsig_golden.rs"]
mod teregen_sshsig_golden;
#[path = "teregen_tokens.rs"]
mod teregen_tokens;
#[path = "teregen_write.rs"]
mod teregen_write;
#[path = "unpooled_server.rs"]
mod unpooled_server;
