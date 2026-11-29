//! The QEM Dashboard connector.
//!
//! The QEM Dashboard is the read-only source of truth for an incident's openQA
//! state in the *auto* update workflow. This module is split along three
//! seams:
//!
//! * [`client`] — [`QemDashboardClient`], the low-level read-only HTTP client
//!   over the shared [`HttpClient`](crate::http::HttpClient). Every fetch folds
//!   any failure into `None`/`[]`.
//! * [`incident`] — [`QemIncident`], the incident-metadata model: it resolves
//!   the dashboard incident number from an [`RequestReviewID`] and fetches the
//!   incident record.
//! * [`key`] — [`IncidentKey`], the `(number, project, type)` identity the
//!   dashboard's per-incident endpoints require.
//! * [`embargo`] — [`Embargo`], whether the dashboard marks an update's
//!   incident as embargoed, read from one fetch of the incident list.
//! * [`dashboard_openqa`] — [`DashboardAutoOpenQA`], the auto-workflow data
//!   provider that loads the incident + aggregate openQA jobs and renders the
//!   review-facing `Results from openQA jobs` block.
//!
//! Jobs are fanned out concurrently with `tokio`, each fetch guarded by
//! [`tokio::time::timeout`] with a 60s per-future cap (`FUTURE_TIMEOUT`), while
//! preserving a fixed ordering (incident settings first, then update settings;
//! jobs in submission order) and warn-and-skip on timeout. [`DashboardAutoOpenQA`]
//! takes no config: the openQA install distri and log file name are pinned
//! (`OPENQA_INSTALL_DISTRI`, `install_logfile_for`).
//!
//! [`RequestReviewID`]: mtui_types::RequestReviewID

pub mod client;
pub mod dashboard_openqa;
pub mod embargo;
pub mod incident;
pub mod key;

pub use client::QemDashboardClient;
pub use dashboard_openqa::DashboardAutoOpenQA;
pub use embargo::{Embargo, EmbargoUnknown, IncidentList};
pub use incident::QemIncident;
pub use key::IncidentKey;
