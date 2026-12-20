//! `mtui-datasources` — shared HTTP client, refhosts, openQA/QEM/Gitea/osc-qam.
//!
//! Every outbound integration lives here; consumers (commands, MCP) get typed
//! clients. The shared HTTP policy layer ([`mod@http`]) is the base: one
//! client with a unified timeout and TLS-verify posture that every client in
//! this crate builds on.

mod clock;
pub mod error;
pub mod gitea;
pub mod http;
pub mod obs;
pub mod openqa;
pub mod oqa_search;
pub mod qem_dashboard;
pub mod refhost;
pub mod repo_check;
pub mod slack;
pub mod sshsig;
pub mod teregen;

#[cfg(test)]
#[path = "../tests/log_capture.rs"]
mod log_capture;

#[cfg(test)]
#[path = "../tests/unpooled_server.rs"]
mod unpooled_server;

pub use error::{
    GiteaError, HttpError, OpenQAError, OqaSearchError, QemDashboardError, RefhostError, Result,
    SlackError, TeReGenError,
};
pub use gitea::{
    Gitea, Gitlink, MAX_CANDIDATES, MAX_UNTRIED, Named, OpenPull, PackagePr, PullGate, PullHold,
    PullPage, PullReviewGate, PullState, PullVerdict, SubmoduleBump, Unread, assign_marker,
    diff_new_path, gitlinks, is_commit_id, open_pulls_page, package_prs, submodule_bumps,
};
pub use http::{HttpClient, MAX_API_BODY, VerifyPolicy, sanitize_url};
pub use obs::{NoAuth, ObsAuth, ObsClient, ObsError, ObsRealmCache, Osc};
pub use openqa::{IncidentName, Job, KernelOpenQA, OpenQABase, build_openqa_client_with_transport};
pub use oqa_search::{
    BuildCheckResult, GroupResult, JobGroups, JobResult, OVERVIEW_BEGIN_MARKER,
    OVERVIEW_END_MARKER, OpenQAOverviewResult, VersionResult, aggregated_updates, build_checks,
    fetch_job_groups, get_incident_info, incident_jobs, render_overview, single_incidents,
};
pub use qem_dashboard::{DashboardAutoOpenQA, IncidentKey, QemDashboardClient, QemIncident};
pub use refhost::{Attributes, ProductDiff, Refhosts};
pub use slack::{
    Message, PostedMessage, Reaction, Reply, Slack, is_ack_reaction, is_nack_reaction,
};
pub use teregen::{
    AuthHint, AuthStage, CachedToken, CheckerResult, CheckerRun, DocumentFetch, MinionErrorDetail,
    Precondition, RegenOutcome, RegenRequest, TeReGen, TemplateStatus, TeregenAuth,
    TeregenAuthError, TeregenV2, TeregenV2Error, TeregenV2WriteError, TokenStore, UpdatesQuery,
    UploadOutcome, describe_age,
};
