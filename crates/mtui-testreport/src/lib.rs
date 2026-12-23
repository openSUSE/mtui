//! `mtui-testreport` — TestReport lifecycle, document ingest, update workflow.
//!
//! Provides the [`TestReport`] trait, the shared-state [`TestReportBase`]
//! carrier, the [`NullReport`] null object, and the concrete reports (SL, PI,
//! OBS — with the [`repoparse`](reports::repoparse) helpers), plus the
//! report-document ingest, product-normalization tables, and update workflow.

pub mod authoring;
pub mod commit_upload;
pub mod document_refresh;
pub mod export;
pub mod export_authoring;
pub mod ingest;
pub mod lifecycle;
pub mod packed;
pub mod products;
pub mod reports;
pub mod revision;
pub mod support;
pub mod testreport;
pub mod uncommitted;
pub mod update_workflow;

pub use authoring::auto::openqa_install_from_auto;
pub use authoring::kernel::regression_from_kernel;
pub use authoring::manual::install_from_hosts;
pub use authoring::overview::openqa_extra_from_overview;
pub use authoring::{ChecksScope, author_document};
pub use commit_upload::{
    CHECKERS_LOG, CollectError, Collected, CommitReport, CommitUploadError, RESULTS_DIR,
    StatisticsOutcome, SyncError, Synced, collect_artifacts, install_log_names,
    is_install_log_name, sync_statistics, upload_current,
};
pub use document_refresh::{RefreshError, Refreshed, refresh_document};
pub use export::{
    AutoExport, BytesFetcher, DenyOverwrite, DownloadError, ErrorMode, ExportContext, KernelExport,
    ManualExport, ManualHost, OverwritePrompt, ResultsMissingError, download_logs,
};
pub use export_authoring::author_export;
pub use ingest::{apply_document, testplatform_lines};
pub use lifecycle::{LoadCancelled, LoadContext, UpdateKind, make_testreport};
pub use packed::{PackError, maybe_gunzip, pack_oversized};
pub use products::{normalize, normalize_16};
pub use reports::repoparse::{ProductParseError, gitrepoparse, parse_product, reporepoparse};
pub use reports::{NullReport, ObsReport, PiReport, SlReport};
pub use revision::{RevisionError, RevisionMismatch, document_revision};
pub use support::{SystemInfo, atomic_write_file, detect_system};
pub use testreport::{
    HashCheck, HostPackages, ReportOpenQA, ReviewSnapshot, SlackReviewMarker, TestReport,
    TestReportBase, Unattached, UnattachedHosts, read_document_statistics,
};
pub use uncommitted::{
    DiscardError, Discarded, PendingEdits, RestoreError, Restored, SaveError, SaveJob, SavedEdits,
    Writer, restore_uncommitted,
};
pub use update_workflow::{Diagnostic, UpdateError, UpdateOptions};

/// Crate-private parsers the detached `fuzz/` crate drives. Not API: only
/// built with the `fuzzing` feature, and hidden from the docs.
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub mod fuzzing {
    use std::collections::HashMap;

    use mtui_types::report_document::ReportDocument;

    /// Forwards to `ingest::check_document`.
    pub fn check_document(doc: &ReportDocument) -> Result<(), String> {
        crate::ingest::check_document(doc)
    }

    /// Forwards to `reports::update_flow::parse_downgrade_versions`.
    #[must_use]
    pub fn parse_downgrade_versions(output: &str) -> HashMap<String, String> {
        crate::reports::update_flow::parse_downgrade_versions(output)
    }
}
