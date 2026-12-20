//! Commit-time collection of a report's local artifacts and their upload
//! through teregen v2's document + artifact write clients — the `commit`
//! command.
//!
//! [`collect_artifacts`] gathers the report directory's artifacts
//! (`install_logs/`, `results/`, `checkers.log`), entirely offline.
//! [`upload_current`] then sends the loaded document (conditional on its
//! stored `ETag`) followed by each artifact, sequentially — the server's
//! per-id `minion->guard($id, 60)` makes two concurrent writes to one id fail
//! the second with a `503`, so this is not an optimization opportunity.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use mtui_datasources::MAX_API_BODY;
use mtui_datasources::teregen::{
    ArtifactStored, ArtifactUploadError, DocumentFetch, Precondition, TeregenV2, TeregenV2Error,
    TeregenV2WriteError, is_valid_artifact_name,
};
use mtui_types::report_document::Unmodelled;
use mtui_types::report_document::statistics::Statistics;
use thiserror::Error;

use crate::testreport::TestReportBase;

/// The checkers' log: uploaded beside the install logs, but not one of them.
pub const CHECKERS_LOG: &str = "checkers.log";

/// The report directory's folder of other files `commit` uploads.
pub const RESULTS_DIR: &str = "results";

/// Whether an artifact named `name` is an install log: a `.log` file other
/// than [`CHECKERS_LOG`], as `export` names them (`<host>.log`), or one
/// packed to `.log.gz`.
#[must_use]
pub fn is_install_log_name(name: &str) -> bool {
    (name.ends_with(".log") || name.ends_with(".log.gz")) && name != CHECKERS_LOG
}

/// The install logs [`collect_artifacts`] finds in `<report_wd>/<install_logs>/`,
/// by name, sorted.
///
/// # Errors
///
/// The [`CollectError`] [`collect_artifacts`] would stop on in that directory.
pub fn install_log_names(
    report_wd: &Path,
    install_logs: &Path,
) -> Result<Vec<String>, CollectError> {
    let mut by_name = BTreeMap::new();
    collect_dir(
        &report_wd.join(install_logs),
        &mut by_name,
        &mut Vec::new(),
        &mut Found::new(u64::MAX),
    )?;
    Ok(by_name
        .into_keys()
        .filter(|name| is_install_log_name(name))
        .collect())
}

/// The artifacts [`collect_artifacts`] found: `files` in upload order (sorted
/// by name for determinism), `skipped` the non-regular-file entries seen in
/// an artifact source directory (subdirectories, symlinks — never followed).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Collected {
    /// `(artifact name, source file path)`, sorted by name.
    pub files: Vec<(String, PathBuf)>,
    /// Paths skipped because they were not a regular file.
    pub skipped: Vec<PathBuf>,
}

/// Errors from [`collect_artifacts`] — every one is checked before any network
/// request is sent.
#[derive(Debug, Error)]
pub enum CollectError {
    /// A file's basename is not a valid teregen artifact name (the server's
    /// `^[A-Za-z0-9_.-]+$`, not starting with `.`).
    #[error("{}: invalid artifact name {name:?}", path.display())]
    InvalidName {
        /// The offending file.
        path: PathBuf,
        /// Its basename.
        name: String,
    },
    /// Two files from different source directories share a basename.
    #[error("artifact name collision {name:?}: both {} and {}", a.display(), b.display())]
    Collision {
        /// The colliding name.
        name: String,
        /// The first file seen with this name.
        a: PathBuf,
        /// The second.
        b: PathBuf,
    },
    /// Files over [`MAX_API_BODY`], even after `commit` packed its logs.
    #[error("over the {MAX_API_BODY}-byte artifact limit: {}", sizes(files))]
    TooLarge {
        /// Every oversize file with its size in bytes, by path.
        files: Vec<(PathBuf, u64)>,
    },
    /// A filesystem operation failed.
    #[error("{}: {source}", path.display())]
    Io {
        /// The path being read.
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

fn sizes(files: &[(PathBuf, u64)]) -> String {
    files
        .iter()
        .map(|(path, size)| format!("{} ({size} bytes)", path.display()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The files over the cap a collection saw.
struct Found {
    cap: u64,
    oversized: Vec<(PathBuf, u64)>,
}

impl Found {
    fn new(cap: u64) -> Self {
        Self {
            cap,
            oversized: Vec::new(),
        }
    }

    fn check(&mut self, path: &Path, len: u64) {
        if len > self.cap {
            self.oversized.push((path.to_path_buf(), len));
        }
    }
}

/// Adds every regular file directly under `dir` to `by_name` (keyed by
/// basename), pushing anything else (a subdirectory, a symlink) to `skipped`.
/// A missing `dir` contributes nothing. Uses `DirEntry`'s own (`lstat`-based)
/// file type, so a symlink is never followed to decide whether to include it.
fn collect_dir(
    dir: &Path,
    by_name: &mut BTreeMap<String, PathBuf>,
    skipped: &mut Vec<PathBuf>,
    found: &mut Found,
) -> Result<(), CollectError> {
    if !dir.is_dir() {
        return Ok(());
    }
    let entries = std::fs::read_dir(dir).map_err(|e| CollectError::Io {
        path: dir.to_path_buf(),
        source: e,
    })?;
    for entry in entries {
        let entry = entry.map_err(|e| CollectError::Io {
            path: dir.to_path_buf(),
            source: e,
        })?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|e| CollectError::Io {
            path: path.clone(),
            source: e,
        })?;
        if !file_type.is_file() {
            skipped.push(path);
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_valid_artifact_name(&name) {
            return Err(CollectError::InvalidName { path, name });
        }
        let len = entry
            .metadata()
            .map_err(|e| CollectError::Io {
                path: path.clone(),
                source: e,
            })?
            .len();
        found.check(&path, len);
        if let Some(existing) = by_name.insert(name.clone(), path.clone()) {
            return Err(CollectError::Collision {
                name,
                a: existing,
                b: path,
            });
        }
    }
    Ok(())
}

/// Collects every regular file directly under `<report_wd>/<install_logs>/`,
/// under `<report_wd>/results/`, plus `<report_wd>/checkers.log`. Absent
/// sources contribute nothing; a subdirectory or a symlink is skipped rather
/// than followed or erroring.
///
/// # Errors
///
/// See [`CollectError`].
pub fn collect_artifacts(report_wd: &Path, install_logs: &Path) -> Result<Collected, CollectError> {
    collect_with(report_wd, install_logs, MAX_API_BODY as u64)
}

pub(crate) fn collect_with(
    report_wd: &Path,
    install_logs: &Path,
    cap: u64,
) -> Result<Collected, CollectError> {
    let mut skipped = Vec::new();
    let mut by_name: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut found = Found::new(cap);

    collect_dir(
        &report_wd.join(install_logs),
        &mut by_name,
        &mut skipped,
        &mut found,
    )?;
    collect_dir(
        &report_wd.join(RESULTS_DIR),
        &mut by_name,
        &mut skipped,
        &mut found,
    )?;

    let checkers_log = report_wd.join(CHECKERS_LOG);
    match std::fs::symlink_metadata(&checkers_log) {
        Ok(meta) if meta.is_file() => {
            found.check(&checkers_log, meta.len());
            if let Some(existing) = by_name.insert(CHECKERS_LOG.to_owned(), checkers_log.clone()) {
                return Err(CollectError::Collision {
                    name: CHECKERS_LOG.to_owned(),
                    a: existing,
                    b: checkers_log,
                });
            }
        }
        Ok(_) => skipped.push(checkers_log),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(CollectError::Io {
                path: checkers_log,
                source: e,
            });
        }
    }

    if !found.oversized.is_empty() {
        return Err(CollectError::TooLarge {
            files: found.oversized,
        });
    }
    Ok(Collected {
        files: by_name.into_iter().collect(),
        skipped,
    })
}

/// The outcome of a successful [`upload_current`] call: the document's fresh
/// `ETag`, and each artifact's own upload result (a partial failure does not
/// fail the whole call — every artifact is attempted and reported).
#[derive(Debug)]
pub struct CommitReport {
    /// The document's `ETag` after the upload, as adopted onto
    /// [`TestReportBase::document_etag`].
    pub etag: Option<String>,
    /// `(artifact name, upload result)`, in the order artifacts were sent.
    pub artifacts: Vec<(String, Result<ArtifactStored, ArtifactUploadError>)>,
    /// What became of the report's statistics.
    pub statistics: StatisticsOutcome,
}

/// What [`upload_current`] did with the report's statistics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatisticsOutcome {
    /// Sent with the document, or there were none to send.
    Sent,
    /// TeReGen refused these parts, so the document was stored with the
    /// server's section as it came.
    Rejected(Vec<String>),
    /// TeReGen's section could not be read, so it went back as it came and
    /// none of mtui's parts were sent.
    ServerUnreadable,
}

/// Errors from [`upload_current`] that abort before any artifact is sent — an
/// artifact-level failure is instead reported per-file in
/// [`CommitReport::artifacts`].
#[derive(Debug, Error)]
pub enum CommitUploadError {
    /// The report carries no loaded document, or no stored `ETag` (mtui never
    /// falls back to an unconditional write).
    #[error("no document ETag on this report — reload before committing")]
    NoEtag,
    /// Uncommitted edits an earlier run saved are pending; uploading the
    /// loaded copy would drop them.
    #[error(transparent)]
    SavedEditsPending(crate::uncommitted::SaveError),
    /// The document upload itself failed.
    #[error(transparent)]
    Document(#[from] TeregenV2WriteError),
}

/// Uploads `base`'s loaded document (conditional on its stored `ETag`), then
/// each of `artifacts` in order, sequentially — never concurrently (the
/// server's per-id guard would fail the second write with a `503`).
///
/// Only on a successful document upload are `base.document`/`document_etag`
/// adopted from the server's response; a `412`, or any other document-upload
/// failure, returns before touching `base` or sending an artifact.
///
/// # Errors
///
/// [`CommitUploadError::NoEtag`] when the report carries no document or no
/// stored `ETag`, with no request sent.
/// [`CommitUploadError::Document`] when the document upload itself fails.
pub async fn upload_current(
    base: &mut TestReportBase,
    client: &TeregenV2,
    artifacts: Vec<(String, PathBuf)>,
) -> Result<CommitReport, CommitUploadError> {
    if let Some(refusal) = base.pending_refusal() {
        return Err(CommitUploadError::SavedEditsPending(refusal));
    }
    let Some(document) = base.document.clone() else {
        return Err(CommitUploadError::NoEtag);
    };
    let Some(etag) = base.document_etag.clone() else {
        return Err(CommitUploadError::NoEtag);
    };
    let id = document.id.clone();

    // Unserved, nothing of mtui's is written: the server's section goes back
    // as it came, in case a schema that could not be checked serves it.
    let server = base.statistics.clone().unwrap_or_default();
    let raw = base.statistics_raw.as_deref();
    let (sent, written) = if base.statistics_served {
        base.statistics_to_send()
            .unwrap_or_default()
            .onto(&server, raw)
    } else {
        (server.onto(&server, raw).0, true)
    };
    let mut statistics = if written {
        StatisticsOutcome::Sent
    } else {
        StatisticsOutcome::ServerUnreadable
    };
    let precondition = Precondition::Match(etag);
    let upload = |statistics| {
        client.upload_document_with(
            &id,
            &document,
            &base.document_unmodelled,
            Some(statistics),
            &precondition,
        )
    };
    let outcome = match upload(&sent).await {
        Err(TeregenV2WriteError::Invalid { pointers, omitted })
            if omitted == 0
                && !pointers.is_empty()
                && pointers.iter().all(|p| p.starts_with("/statistics")) =>
        {
            tracing::warn!(
                pointers = %pointers.join(", "),
                "statistics: TeReGen refused these parts; storing the document with its own section"
            );
            statistics = StatisticsOutcome::Rejected(pointers);
            upload(&server.onto(&server, raw).0).await?
        }
        other => other?,
    };
    let new_etag = outcome.etag;
    let raw = outcome.raw;
    let outcome_document = outcome.document;
    base.document = Some(*outcome_document);
    base.adopt_unmodelled(&raw);
    base.document_etag = new_etag.clone();
    base.clear_uncommitted().await;

    let mut results = Vec::with_capacity(artifacts.len());
    for (name, path) in artifacts {
        let outcome = match tokio::fs::read(&path).await {
            Ok(bytes) => client.upload_artifact(&id, &name, bytes).await,
            // A rare TOCTOU (the file vanished between `collect_artifacts` and
            // now); there is no distinct local-read variant, so it is reported
            // like any other failure to send the artifact.
            Err(e) => Err(ArtifactUploadError::Transport(format!(
                "reading {}: {e}",
                path.display()
            ))),
        };
        results.push((name, outcome));
    }

    Ok(CommitReport {
        etag: new_etag,
        artifacts: results,
        statistics,
    })
}

/// TeReGen's copy a [`sync_statistics`] wrote onto, and the copy it stored.
#[derive(Debug)]
pub struct Synced {
    /// The `ETag` of the copy the section was written onto.
    pub based_on: String,
    /// The stored copy's `ETag`.
    pub etag: Option<String>,
    /// The stored copy, as the server sent it.
    pub raw: String,
}

/// Why [`sync_statistics`] stored nothing.
#[derive(Debug, Error)]
pub enum SyncError {
    /// Reading TeReGen's copy failed.
    #[error("reading the report failed: {0}")]
    Fetch(#[from] TeregenV2Error),
    /// TeReGen's copy came without an `ETag` to write against.
    #[error("teregen sent the report without an ETag")]
    NoEtag,
    /// TeReGen's copy could not be read whole, so its other keys could not
    /// be sent back.
    #[error("teregen's copy could not be read whole; commit sends the statistics instead")]
    Unreadable,
    /// TeReGen's copy is a minimal report nobody uploaded to: a write would
    /// stop TeReGen replacing it with the full report.
    #[error(
        "skipped: a minimal report with no tester content yet, which this write would stop \
         TeReGen replacing with the full report; the statistics go with the next `commit` of \
         this report, do not commit for them alone"
    )]
    Minimal,
    /// TeReGen's section is not a JSON object, so none of mtui's parts
    /// could be written into it.
    #[error("teregen's statistics section could not be read; nothing was written")]
    SectionUnreadable,
    /// The write itself failed.
    #[error(transparent)]
    Upload(#[from] TeregenV2WriteError),
}

/// Writes `local` over the `statistics` of TeReGen's current copy of `rrid`,
/// conditional on that copy's `ETag`; the rest of the document goes back as
/// the server holds it, so uncommitted edits are not sent. `None` when the
/// copy already holds `local`: nothing is written, so its `ETag` stays.
///
/// # Errors
///
/// See [`SyncError`].
pub async fn sync_statistics(
    client: &TeregenV2,
    rrid: &str,
    local: Statistics,
) -> Result<Option<Synced>, SyncError> {
    let DocumentFetch::Fresh {
        document,
        raw,
        etag,
    } = client.fetch_document(rrid, None).await?
    else {
        return Err(SyncError::NoEtag);
    };
    let based_on = etag.ok_or(SyncError::NoEtag)?;
    let unmodelled = Unmodelled::of(&raw, &document);
    if matches!(unmodelled, Unmodelled::Unreadable) {
        return Err(SyncError::Unreadable);
    }
    let server = crate::testreport::document_statistics(&raw)
        .0
        .unwrap_or_default();
    let (merged, dropped) = local.over(server.clone()).fit();
    crate::testreport::log_dropped("the merged section", &dropped);
    if merged == server {
        return Ok(None);
    }
    if document.install.no_targets.is_some() && !document.has_tester_content() {
        return Err(SyncError::Minimal);
    }
    let (sent, written) = merged.onto(&server, Statistics::raw_of_document(&raw).as_deref());
    if !written {
        return Err(SyncError::SectionUnreadable);
    }
    let outcome = client
        .upload_document_with(
            rrid,
            &document,
            &unmodelled,
            Some(&sent),
            &Precondition::Match(based_on.clone()),
        )
        .await?;
    Ok(Some(Synced {
        based_on,
        etag: outcome.etag,
        raw: outcome.raw,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, rel: &str, content: &[u8]) -> PathBuf {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn only_a_log_file_in_the_install_logs_directory_is_an_install_log() {
        let tmp = tempfile::tempdir().unwrap();
        let wd = tmp.path();
        let logs = Path::new("install_logs");
        assert!(install_log_names(wd, logs).unwrap().is_empty(), "absent");
        write(wd, "install_logs", b"not a directory");
        assert!(
            install_log_names(wd, logs).unwrap().is_empty(),
            "not a directory"
        );
        std::fs::remove_file(wd.join("install_logs")).unwrap();
        write(wd, "install_logs/checkers.log", b"c");
        write(wd, "install_logs/notes.txt", b"n");
        write(wd, "results/h2.log", b"r");
        assert!(
            install_log_names(wd, logs).unwrap().is_empty(),
            "no install log name"
        );
        write(wd, "install_logs/h1.log", b"a");
        assert_eq!(install_log_names(wd, logs).unwrap(), ["h1.log"]);
        write(wd, "install_logs/h0.suse.de.log", b"a");
        assert_eq!(
            install_log_names(wd, logs).unwrap(),
            ["h0.suse.de.log", "h1.log"]
        );
    }

    #[test]
    fn collects_install_logs_results_and_checkers_log() {
        let tmp = tempfile::tempdir().unwrap();
        let wd = tmp.path();
        write(wd, "install_logs/h1.log", b"a");
        write(wd, "results/summary.txt", b"b");
        write(wd, "checkers.log", b"c");

        let collected = collect_artifacts(wd, Path::new("install_logs")).unwrap();
        let names: Vec<&str> = collected.files.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, vec!["checkers.log", "h1.log", "summary.txt"]);
        assert!(collected.skipped.is_empty());
    }

    /// `source.diff` is a cache of a backend fetch, not a report artifact.
    #[test]
    fn the_cached_source_diff_is_not_collected() {
        let tmp = tempfile::tempdir().unwrap();
        let wd = tmp.path();
        write(wd, "source.diff", b"d");
        write(wd, "install_logs/h1.log", b"a");

        let collected = collect_artifacts(wd, Path::new("install_logs")).unwrap();
        let names: Vec<&str> = collected.files.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, vec!["h1.log"]);
        assert!(collected.skipped.is_empty());
    }

    #[test]
    fn missing_sources_yield_an_empty_result_not_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let collected = collect_artifacts(tmp.path(), Path::new("install_logs")).unwrap();
        assert!(collected.files.is_empty());
        assert!(collected.skipped.is_empty());
    }

    #[test]
    fn subdir_and_symlink_are_skipped_not_uploaded() {
        let tmp = tempfile::tempdir().unwrap();
        let wd = tmp.path();
        std::fs::create_dir_all(wd.join("install_logs/nested")).unwrap();
        let real = write(wd, "outside.log", b"x");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, wd.join("install_logs/link.log")).unwrap();

        let collected = collect_artifacts(wd, Path::new("install_logs")).unwrap();
        assert!(collected.files.is_empty());
        #[cfg(unix)]
        assert_eq!(collected.skipped.len(), 2, "{:?}", collected.skipped);
        #[cfg(not(unix))]
        assert_eq!(collected.skipped.len(), 1, "{:?}", collected.skipped);
    }

    #[test]
    fn collision_between_install_logs_and_results_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let wd = tmp.path();
        write(wd, "install_logs/dup.log", b"a");
        write(wd, "results/dup.log", b"b");

        let err = collect_artifacts(wd, Path::new("install_logs")).unwrap_err();
        assert!(matches!(err, CollectError::Collision { name, .. } if name == "dup.log"));
    }

    #[test]
    fn invalid_name_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let wd = tmp.path();
        write(wd, "install_logs/bad name!.log", b"a");

        let err = collect_artifacts(wd, Path::new("install_logs")).unwrap_err();
        assert!(matches!(err, CollectError::InvalidName { name, .. } if name == "bad name!.log"));
    }

    #[test]
    fn oversize_file_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let wd = tmp.path();
        let huge = write(wd, "install_logs/huge.log", &vec![0u8; MAX_API_BODY + 1]);

        let err = collect_artifacts(wd, Path::new("install_logs")).unwrap_err();
        let size = MAX_API_BODY as u64 + 1;
        assert!(
            matches!(&err, CollectError::TooLarge { files } if *files == [(huge, size)]),
            "{err:?}"
        );
    }

    /// `checkers.log` is refused rather than packed.
    #[test]
    fn oversize_checkers_log_is_refused_and_left_plain() {
        let tmp = tempfile::tempdir().unwrap();
        let wd = tmp.path();
        write(wd, "checkers.log", &[b'c'; 200]);

        crate::packed::pack_over(wd, Path::new("install_logs"), 64).unwrap();
        let err = collect_with(wd, Path::new("install_logs"), 64).unwrap_err();
        assert!(
            matches!(&err, CollectError::TooLarge { files } if *files == [(wd.join("checkers.log"), 200)]),
            "{err:?}"
        );
    }

    /// Every file still over the cap once packed is named with its size.
    /// Mutation caught: returning on the first oversize file.
    #[test]
    fn every_file_still_over_the_cap_after_packing_is_named() {
        let tmp = tempfile::tempdir().unwrap();
        let wd = tmp.path();
        let logs = Path::new("install_logs");
        write(wd, "install_logs/a.log", &crate::packed::noise(1, 300));
        write(wd, "results/b.log", &crate::packed::noise(2, 400));
        write(wd, "results/ok.log", &[b'k'; 300]);

        crate::packed::pack_over(wd, logs, 64).unwrap();
        let err = collect_with(wd, logs, 64).unwrap_err();
        let CollectError::TooLarge { files } = &err else {
            panic!("{err:?}");
        };
        let names: Vec<_> = files.iter().map(|(p, _)| p.clone()).collect();
        assert_eq!(
            names,
            [
                wd.join("install_logs/a.log.gz"),
                wd.join("results/b.log.gz")
            ]
        );
        assert!(files.iter().all(|(_, size)| *size > 64), "{files:?}");
        let message = err.to_string();
        for (path, size) in files {
            assert!(
                message.contains(&format!("{} ({size} bytes)", path.display())),
                "{message}"
            );
        }
    }

    #[test]
    fn a_packed_install_log_is_an_install_log() {
        assert!(is_install_log_name("h1.log.gz"));
        assert!(!is_install_log_name("h1.gz"));
        assert!(!is_install_log_name(CHECKERS_LOG));
    }

    #[test]
    fn checkers_log_colliding_with_install_logs_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let wd = tmp.path();
        write(wd, "install_logs/checkers.log", b"a");
        write(wd, "checkers.log", b"b");

        let err = collect_artifacts(wd, Path::new("install_logs")).unwrap_err();
        assert!(matches!(err, CollectError::Collision { name, .. } if name == "checkers.log"));
    }

    /// The rare TOCTOU: `collect_artifacts` has already proved a path is a
    /// regular file, but `upload_current` reads it just in time and the file
    /// has since vanished. That single artifact fails with the local read
    /// error, reported the same way any other failed artifact send is —
    /// the document upload itself still succeeds.
    #[tokio::test]
    async fn upload_current_reports_a_vanished_file_as_a_failed_artifact() {
        use mtui_config::options::Config;
        use mtui_datasources::teregen::{ArtifactUploadError, TeregenAuth, TeregenV2, TokenStore};
        use mtui_datasources::{HttpClient, VerifyPolicy};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let key_dir = tempfile::tempdir().unwrap();
        let key = key_dir.path().join("id_ed25519");
        std::fs::write(&key, mtui_types::fixtures::SSH_ID_ED25519).unwrap();
        Mock::given(method("POST"))
            .and(path("/auth/ssh/challenge"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "nonce": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/auth/ssh/verify"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "token": "a".repeat(64),
            })))
            .mount(&server)
            .await;

        let raw = r#"{
            "schema_version": "1.0", "id": "x", "kind": "pi",
            "workflow": "obs", "generated_at": "2026-01-01T00:00:00Z",
            "verdict": null, "comment": null,
            "people": {"testers": [], "reviewer": {"name": null}},
            "update": {"packager": "p", "source_packages": ["a"], "origin": {},
                       "products": [{"name": "n", "version": "v", "archs": ["x86_64"]}],
                       "patches": [{"id": "1", "title": "t"}]},
            "install": {"repository": "http://x/", "targets": [{
                "product": "n", "version": "v", "arch": "x86_64",
                "repository": "http://x/r", "binaries": {"a": "1-1.x86_64"}
            }], "test_platforms": []},
            "issues": {}, "testing": {}
        }"#;
        let doc: mtui_types::report_document::ReportDocument = raw.parse().unwrap();
        Mock::given(method("PUT"))
            .and(path("/reports/x"))
            .respond_with(
                ResponseTemplate::new(202).set_body_string(serde_json::to_string(&doc).unwrap()),
            )
            .mount(&server)
            .await;

        let mut base = TestReportBase::new(Config::default());
        base.document = Some(doc);
        base.document_etag = Some("\"x\"".to_owned());

        let tmp = tempfile::tempdir().unwrap();
        let store_file = tmp.path().join("teregen-token.json");
        let auth = TeregenAuth::new(
            server.uri(),
            "alice".to_owned(),
            Some(key),
            None,
            HttpClient::new(VerifyPolicy::Default(true)).unwrap(),
        )
        .with_store(Some(TokenStore::at(store_file)));
        let http = HttpClient::new(VerifyPolicy::Default(false)).unwrap();
        let client = TeregenV2::with_client(http, &server.uri()).with_auth(auth);

        let missing = tmp.path().join("does-not-exist.log");
        let report = upload_current(&mut base, &client, vec![("gone.log".to_owned(), missing)])
            .await
            .expect("the document upload still succeeds");

        assert_eq!(report.artifacts.len(), 1);
        assert!(
            matches!(&report.artifacts[0].1, Err(ArtifactUploadError::Transport(msg)) if msg.contains("reading")),
            "{:?}",
            report.artifacts[0]
        );
    }
}
