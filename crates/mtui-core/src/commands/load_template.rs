//! The `load_template` command.

use std::time::Duration;

use async_trait::async_trait;
use clap::{Arg, ArgAction, ArgGroup, ArgMatches};
use mtui_datasources::teregen::{DocumentFetch, TeregenV2};
use mtui_testreport::uncommitted::DiskHandle;
use mtui_testreport::{
    Discarded, HashCheck, LoadCancelled, RestoreError, SavedEdits, TestReportBase, UpdateKind,
    restore_uncommitted,
};
use mtui_types::{RequestKind, UpdateID, Workflow};
use tracing::debug;

use crate::command::{Command, Scope};
use crate::commands::apicall::{is_gitea_workflow, osc_client};
use crate::commands::open_groups::{self, LOAD_REVIEW_BUDGET};
use crate::commands::support::{
    arch_notes, discard_saved_copy, document_edits_guard, note_minimal_report, one_line,
    reload_update_left_guard,
};
use crate::error::{CommandError, CommandResult};
use crate::session::{LoadStopped, Session};

/// Loads a maintenance-update template into the session and connects its
/// reference hosts.
///
/// Exactly one of `-a`/`--auto-review-id` (an automatic OBS update) or
/// `-k`/`--kernel-review-id` (a kernel/live-patch update) is required. The
/// template is **added** to the registry (keyed by RRID) and made active;
/// re-loading an already-loaded RRID replaces its stored report and re-activates
/// it, leaving siblings untouched. Without `--reload`, `--force-continue`,
/// `--discard-authored` or `--restore-uncommitted`, a re-load only re-activates
/// the loaded copy, keeping its hosts and edits, when its server copy is
/// unchanged, its template hash holds and it is on the kernel workflow exactly
/// when `-k` is asked for; `-a` reloads a manual one without openQA results in
/// full.
///
/// It names its own target RRID and connects only that template's reference
/// hosts, so it runs once ([`Scope::Single`]); fanning out under MCP would
/// re-run the autoconnect and grab pool hosts per template. `-a` autoconnects;
/// `-k` starts the kernel workflow and does not.
///
/// `--force-continue` is the non-interactive escape hatch for a stale template
/// hash: it reaches the same outcome as the REPL's "Force continue loading
/// template ?" "y" answer (load the existing checked-out report as-is) and does
/// not affect the "Regenerate via TeReGen?" question (`regenerate` is the
/// non-interactive tool for that).
///
/// Re-loading an RRID whose document holds edits no `commit` has uploaded
/// would silently replace them, so it is refused before any I/O unless
/// `--discard-authored` is passed.
///
/// So is re-loading one while an update this session applied, or packages its
/// `prepare` ran for, are still not rolled back on one of its hosts, unless
/// `--force` is passed: the reload closes them and drops that record.
///
/// Uncommitted edits an earlier run saved for the RRID are reported and leave
/// the report dirty until `--restore-uncommitted` restores them (only when
/// they were made on the server's current copy) or `--discard-authored`
/// deletes them.
pub struct LoadTemplate;

#[async_trait]
impl Command for LoadTemplate {
    fn name(&self) -> &'static str {
        "load_template"
    }

    fn about(&self) -> Option<&'static str> {
        Some(
            "Loads a maintenance-update template into the session and connects its reference hosts.",
        )
    }

    fn scope(&self) -> Scope {
        Scope::Single
    }

    fn reads_resolved_report(&self) -> bool {
        // Reads the report it just loaded, never the one it was handed.
        false
    }

    fn requires_canonical_session(&self, _argv: &[String]) -> bool {
        true
    }

    /// Any of `--reload`, `--force-continue`, `--discard-authored` and
    /// `--restore-uncommitted` asks for a full reload.
    fn reactivates_loaded(&self, args: &ArgMatches) -> bool {
        ![
            "reload",
            "force_continue",
            "discard_authored",
            "restore_uncommitted",
        ]
        .into_iter()
        .any(|flag| args.get_flag(flag))
    }

    fn loaded_target(&self, args: &ArgMatches) -> Option<String> {
        let raw = args
            .get_one::<String>("auto")
            .or_else(|| args.get_one::<String>("kernel"))?;
        UpdateID::parse(raw).ok().map(|update| update.to_string())
    }

    /// The newly loaded template must become active unconditionally, even with
    /// another one already active.
    fn repoints_active(&self) -> bool {
        true
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        cmd.arg(
            Arg::new("auto")
                .short('a')
                .long("auto-review-id")
                .value_name("RequestReviewID")
                .help("OBS request review id, e.g. SUSE:Maintenance:1:1"),
        )
        .arg(
            Arg::new("kernel")
                .short('k')
                .long("kernel-review-id")
                .value_name("RequestReviewID")
                .help("OBS kernel/live-patch request review id, e.g. SUSE:Maintenance:1:1"),
        )
        // Mutually exclusive, and exactly one is required.
        .group(
            ArgGroup::new("review_id")
                .args(["auto", "kernel"])
                .required(true)
                .multiple(false),
        )
        .arg(
            Arg::new("reload")
                .long("reload")
                .action(ArgAction::SetTrue)
                .help(
                    "reload an already-loaded template in full, re-reading openQA and QEM \
                     results, the review state and arch notes, even when TeReGen reports \
                     it unchanged",
                ),
        )
        .arg(
            Arg::new("force_continue")
                .long("force-continue")
                .action(ArgAction::SetTrue)
                .help(
                    "Load a stale checked-out template as-is, instead of aborting, once \
                     TeReGen has refused to regenerate it non-interactively.",
                ),
        )
        .arg(
            Arg::new("discard_authored")
                .long("discard-authored")
                .action(ArgAction::SetTrue)
                .help(
                    "re-load an already-loaded template even though its report document \
                     holds edits that were never committed, and delete the uncommitted \
                     edits an earlier run saved for it",
                ),
        )
        .arg(
            Arg::new("force")
                .long("force")
                .action(ArgAction::SetTrue)
                .help(
                    "re-load an already-loaded template even though an update this session \
                     applied, or packages its prepare ran for, were not rolled back on one of \
                     its hosts",
                ),
        )
        .arg(
            Arg::new("restore_uncommitted")
                .long("restore-uncommitted")
                .action(ArgAction::SetTrue)
                .conflicts_with("discard_authored")
                .help(
                    "restore the uncommitted edits an earlier run saved for this template, \
                     when they were made on the server's current copy",
                ),
        )
    }

    fn complete(&self, _session: &Session, text: &str, _line: &str) -> Vec<String> {
        [
            "SUSE:Maintenance:",
            "openSUSE:Maintenance:",
            "-a",
            "--auto-review-id",
            "-k",
            "--kernel-review-id",
            "--reload",
            "--force-continue",
            "--force",
            "--discard-authored",
            "--restore-uncommitted",
        ]
        .into_iter()
        .filter(|c| c.starts_with(text))
        .map(str::to_owned)
        .collect()
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        self.call_with_budget(session, args, LOAD_REVIEW_BUDGET)
            .await
    }
}

impl LoadTemplate {
    /// [`call`](Command::call), waiting at most `budget` for OBS's reviews.
    pub(crate) async fn call_with_budget(
        &self,
        session: &mut Session,
        args: &ArgMatches,
        budget: Duration,
    ) -> CommandResult {
        let (rrid, kind) = match (
            args.get_one::<String>("auto"),
            args.get_one::<String>("kernel"),
        ) {
            (Some(rrid), None) => (rrid, UpdateKind::Auto),
            (None, Some(rrid)) => (rrid, UpdateKind::Kernel),
            _ => unreachable!(
                "the required, exclusive `review_id` ArgGroup admits exactly one of -a/-k"
            ),
        };

        let update = UpdateID::parse(rrid)
            .map_err(|e| CommandError::Other(format!("invalid RRID {rrid:?}: {e}")))?;

        let force_continue = args.get_flag("force_continue");
        let discard = args.get_flag("discard_authored");
        let restore = args.get_flag("restore_uncommitted");
        let key = update.to_string();
        if session.templates.contains(&key) && self.reactivates_loaded(args) {
            if let Some(connected) = current_copy(session, &key, kind)
                .await
                .map_err(|e| load_cancelled(&update, e))?
            {
                if !session.reactivate(&key).await {
                    return Err(load_closed(session, key));
                }
                note_minimal_report(session);
                session.display.println(&format!(
                    "activated {key}, already loaded and unchanged on the server \
                     ({connected} hosts connected); openQA and QEM results and the review \
                     state were not re-read, --reload re-reads them"
                ));
                return Ok(());
            }
            if session.loads_through_publisher() {
                return Err(CommandError::ReloadNeedsSession(key));
            }
        }
        // The reload re-reads the pending copy, so restoring it drops nothing.
        let restoring = restore && matches!(session.pending_uncommitted(&key), Some(Some(_)));
        document_edits_guard(session, &key, discard || restoring)?;
        reload_update_left_guard(
            session,
            "load_template",
            &key,
            "force",
            args.get_flag("force"),
        )?;
        // The reload must be able to take the saved copy's lock this report
        // holds; a reload that does not replace the report hands it back.
        let handle = session.with_report(&key, |r| r.base().disk_handle()).ok();
        let released = match &handle {
            Some(handle) => handle.clone().off_thread(DiskHandle::release).await,
            None => false,
        };

        // Only a Maintenance or PI request has QAM group reviews on OBS.
        let osc = matches!(update.id.kind, RequestKind::Maintenance | RequestKind::Pi)
            .then(|| osc_client(session, &update.id).ok())
            .flatten();
        // Runs beside the load; never delays a failed or cancelled one.
        let cancel = session.cancel_token();
        let review = osc.map(|osc| {
            AbortOnDrop(tokio::spawn(async move {
                tokio::select! {
                    read = open_groups::read(&osc, budget) => Some(read),
                    () = cancel.cancelled() => None,
                }
            }))
        });
        // Autoconnect is always *requested*; the update kind decides whether a
        // connect actually happens.
        let outcome = session
            .load_update_reported(&update, true, kind, force_continue)
            .await;
        if released
            && !matches!(&outcome, Err(LoadStopped::Connecting(_)))
            && !matches!(&outcome, Ok((loaded, _)) if !loaded.is_empty())
            && let Some(handle) = handle
        {
            handle.off_thread(DiskHandle::retake).await;
        }
        let (loaded, reason, stopped) = match outcome {
            Ok((loaded, reason)) => (loaded, reason, false),
            Err(LoadStopped::Connecting(rrid)) => (rrid, None, true),
            Err(LoadStopped::Cancelled(e)) => return Err(load_cancelled(&update, e)),
            Err(LoadStopped::Busy(rrid)) => return Err(CommandError::TemplateBusy(rrid)),
            Err(LoadStopped::Closed(rrid)) => return Err(load_closed(session, rrid)),
        };
        if loaded.is_empty() {
            return Err(CommandError::Other(match reason {
                Some(why) => format!("could not load template for {update}: {why}"),
                None => format!("could not load template for {update}"),
            }));
        }
        let saved_edits = resolve_saved_edits(session, &loaded, discard, restore).await?;
        if let Some(line) = saved_edits {
            session.display.println(&line);
        }
        let connected = session.targets().len();
        // Surface a force-continued stale hash in the tool result, not just
        // `tracing::warn!` (never seen under mtui-mcp). Cloned first: holding
        // `session.metadata()`'s borrow live would collide with `println`'s
        // `&mut session.display` below.
        let stale_warning = session.metadata().base().stale_hash_warning.clone();
        if let Some(warning) = stale_warning {
            session.display.println(&format!("warning: {warning}"));
        }
        if let Some(mut task) = review.filter(|_| !is_gitea_workflow(session))
            && let Ok(Some(read)) = (&mut task.0).await
        {
            for line in open_groups::record(session, read) {
                session.display.println(&line);
            }
        }
        let notes = session
            .metadata()
            .base()
            .document
            .as_ref()
            .map(arch_notes)
            .unwrap_or_default();
        for line in notes {
            session.display.println(&format!("note: {line}"));
        }
        note_minimal_report(session);
        let summary = format!("loaded {loaded} ({connected} hosts connected)");
        if stopped {
            return Err(CommandError::Cancelled(format!(
                "{summary}, stopped before every reference host was connected"
            )));
        }
        session.display.println(&summary);
        Ok(())
    }
}

/// How many hosts `key`'s loaded copy holds, when it is the copy a load would
/// give now: TeReGen answers its `ETag` with `304`, it is on the kernel
/// workflow exactly when `kind` is, it is not a manual one without openQA
/// results under `-a`, and its template hash still holds. `None` on any
/// doubt, a held entry or a failed call included, which leaves it to the full
/// reload; an error when the session's cancel token fires first.
async fn current_copy(
    session: &mut Session,
    key: &str,
    kind: UpdateKind,
) -> Result<Option<usize>, LoadCancelled> {
    let http = match session.http_client() {
        Ok(http) => http,
        Err(e) => {
            debug!(rrid = key, error = %e, "full reload: no HTTP client");
            return Ok(None);
        }
    };
    let teregen = TeregenV2::with_client(http.clone(), &session.config.teregen_api_v2);
    let cancel = session.cancel_token();
    // Our own guard may hold the entry; the check below needs it across awaits.
    session.release_active_guard();
    let held = session
        .templates
        .handle(key)
        .and_then(|entry| entry.try_lock_owned().ok());
    let check = async {
        let Some(report) = held else {
            debug!(rrid = key, "full reload: the loaded copy is held");
            return None;
        };
        let base = report.base();
        if (kind == UpdateKind::Kernel) != (base.workflow == Workflow::Kernel) {
            debug!(rrid = key, "full reload: another workflow asked for");
            return None;
        }
        // Only `-a` gets here on manual; without openQA results that may be its load's
        // downgrade, which `-a` retries.
        if base.workflow == Workflow::Manual
            && base
                .openqa
                .auto
                .as_ref()
                .is_none_or(|auto| auto.results.is_none())
        {
            debug!(rrid = key, "full reload: openQA had no results");
            return None;
        }
        let Some(etag) = base.document_etag.clone() else {
            debug!(rrid = key, "full reload: no stored ETag");
            return None;
        };
        match teregen.fetch_document(key, Some(&etag)).await {
            Ok(DocumentFetch::NotModified) => {}
            Ok(_) => {
                debug!(rrid = key, "full reload: TeReGen's copy changed");
                return None;
            }
            Err(e) => {
                debug!(rrid = key, error = %e, "full reload: the TeReGen check failed");
                return None;
            }
        }
        match report.check_hash(&http).await {
            HashCheck::Ok => Some(report.base().targets.len()),
            other => {
                debug!(rrid = key, hash = ?other, "full reload: the template hash check failed");
                None
            }
        }
    };
    let current = tokio::select! {
        biased;
        () = cancel.cancelled() => Err(LoadCancelled::Document),
        current = check => Ok(current),
    };
    session.refresh_active_guard();
    current
}

/// Acts on the uncommitted edits an earlier run saved for `rrid`, found by the
/// load: deletes them with `discard`, restores them with `restore` when they
/// were made on the server's current copy, and otherwise describes them. The
/// line to print, if any. A restore that restores nothing is an error naming
/// why; the template stays loaded.
async fn resolve_saved_edits(
    session: &mut Session,
    rrid: &str,
    discard: bool,
    restore: bool,
) -> Result<Option<String>, CommandError> {
    let busy = |_| CommandError::TemplateBusy(rrid.to_owned());
    if discard {
        let (path, outcome) = discard_saved_copy(session, rrid)
            .await
            .ok_or_else(|| CommandError::TemplateBusy(rrid.to_owned()))?;
        let path = path.map(|p| p.display().to_string()).unwrap_or_default();
        return match outcome {
            Ok(Discarded::Deleted) => Ok(Some(format!(
                "deleted the uncommitted edits saved in {path}"
            ))),
            Ok(Discarded::Absent) => Ok(None),
            Ok(Discarded::Held) => Ok(Some(format!(
                "warning: the uncommitted edits in {path} belong to another running mtui and \
                 were not deleted"
            ))),
            Err(e) => Err(CommandError::Other(e.to_string())),
        };
    }
    if restore {
        let restored = session
            .with_report_mut(rrid, restore_uncommitted)
            .map_err(busy)?;
        let why = match restored {
            Ok(r) => {
                return Ok(Some(format!(
                    "restored uncommitted edits from {} ({}); commit uploads them",
                    one_line(&r.saved_at, Some(64)),
                    sections_text(&r.sections)
                )));
            }
            Err(RestoreError::BaseChanged) => session
                .with_report(rrid, |r| describe_pending(r.base()))
                .map_err(busy)?
                .unwrap_or_else(|| RestoreError::BaseChanged.to_string()),
            Err(e) => one_line(&e.to_string(), Some(500)),
        };
        return Err(CommandError::Other(format!(
            "loaded {rrid}, but not restored: {}",
            why.trim_start_matches("warning: ")
        )));
    }
    session
        .with_report(rrid, |r| describe_pending(r.base()))
        .map_err(busy)
}

/// What a load of `rrid` found saved, for a caller that loaded it without
/// `load_template` (the `mtui -a/-k` startup), or `None`.
#[must_use]
pub fn saved_edits_notice(session: &Session, rrid: &str) -> Option<String> {
    session
        .with_report(rrid, |r| describe_pending(r.base()))
        .ok()
        .flatten()
}

/// `pid … on …` for a copy's writer, or nothing for one that named none.
fn by_writer(saved: &SavedEdits) -> String {
    format!(" by {}", one_line(&saved.writer.to_string(), Some(200)))
}

/// What the load found saved, and what the tester can do about it.
fn describe_pending(base: &TestReportBase) -> Option<String> {
    if let Some(held) = &base.held_uncommitted {
        let by = held
            .saved
            .as_ref()
            .map(|s| by_writer(s))
            .unwrap_or_default();
        return Some(format!(
            "warning: the uncommitted edits in {} belong to another running mtui{by}; they \
             are not offered for restore, and edits made here are not saved to disk until \
             that mtui commits or discards them",
            held.path.display()
        ));
    }
    let pending = base.pending_uncommitted.as_ref()?;
    let path = pending.path.display();
    let saved = match &pending.saved {
        Ok(saved) => saved,
        Err(reason) => {
            return Some(format!(
                "warning: uncommitted edits saved in {path} cannot be read ({}); \
                 --discard-authored deletes them",
                one_line(reason, Some(200))
            ));
        }
    };
    let when = one_line(&saved.saved_at, Some(64));
    let by = by_writer(saved);
    let sections = base
        .document
        .as_ref()
        .map(|doc| pending.sections_differing(doc))
        .unwrap_or_default();
    if pending.base_matches(base.document_etag.as_deref()) {
        return Some(format!(
            "uncommitted edits from {when}{by} found ({}) in {path}; --restore-uncommitted \
             restores them, --discard-authored deletes them",
            sections_text(&sections)
        ));
    }
    Some(format!(
        "warning: uncommitted edits from {when}{by} in {path} were made on an older copy \
         of the document, and the server's has changed since; sections that differ: {}; \
         read the saved values first (over MCP: report_section_read with source=uncommitted), \
         then --discard-authored deletes the saved copy and they can be re-applied by hand",
        if sections.is_empty() {
            "none".to_owned()
        } else {
            sections.join(", ")
        }
    ))
}

/// `<n> section(s): a, b`.
fn sections_text(sections: &[&str]) -> String {
    let noun = if sections.len() == 1 {
        "section"
    } else {
        "sections"
    };
    if sections.is_empty() {
        format!("0 {noun}")
    } else {
        format!("{} {noun}: {}", sections.len(), sections.join(", "))
    }
}

/// A spawned task aborted when dropped, so an early return leaves no read behind.
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The [`CommandError::Cancelled`] for a load stopped while waiting for TeReGen.
fn load_cancelled(update: &UpdateID, e: LoadCancelled) -> CommandError {
    CommandError::Cancelled(format!("loading {update}: {e}"))
}

/// The error for a load of `rrid` the closing session refused: a stop where
/// the cancel came with the close, as in a server's shutdown.
pub(super) fn load_closed(session: &Session, rrid: String) -> CommandError {
    let text = LoadStopped::Closed(rrid).to_string();
    if session.cancel_requested() {
        CommandError::Cancelled(text)
    } else {
        CommandError::Other(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testkit::teregen::{
        document_json, mount_document, mount_schema, write_oscrc,
    };
    use crate::commands::testkit::{NoOscrc, empty_session, matches, session_with_hosts};
    use wiremock::MockServer;

    /// A teregen serving `rrid`'s document, and the session config pointing at it.
    async fn serving(session: &mut Session, rrid: &str, kind: &str) -> MockServer {
        let server = MockServer::start().await;
        mount_document(&server, rrid, &document_json(rrid, kind)).await;
        mount_schema(&server).await;
        session.config.teregen_api_v2 = server.uri();
        server
    }

    #[test]
    fn name_and_single_scope() {
        assert_eq!(LoadTemplate.name(), "load_template");
        assert_eq!(LoadTemplate.scope(), Scope::Single);
    }

    #[test]
    fn requires_exactly_one_review_id() {
        let cmd = LoadTemplate.configure(clap::Command::new("load_template"));
        assert!(cmd.clone().try_get_matches_from(["load_template"]).is_err());
        assert!(
            cmd.clone()
                .try_get_matches_from([
                    "load_template",
                    "-a",
                    "SUSE:Maintenance:1:1",
                    "-k",
                    "SUSE:Maintenance:2:2",
                ])
                .is_err()
        );
        assert!(
            cmd.try_get_matches_from(["load_template", "-a", "SUSE:Maintenance:1:1"])
                .is_ok()
        );
    }

    #[tokio::test]
    async fn invalid_rrid_is_reported() {
        let (mut session, _buf) = empty_session();
        let args = matches(&LoadTemplate, &["-a", "not-an-rrid"]);
        let err = LoadTemplate.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(m) if m.contains("invalid RRID")));
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn unloadable_template_reports_error() {
        let _oscrc = NoOscrc::set();
        // An un-checkout-able RRID must error, not register a phantom.
        let (mut session, _buf) = empty_session();
        let tmp = tempfile::tempdir().unwrap();
        session.config.template_dir = tmp.path().to_path_buf();
        let server = MockServer::start().await;
        session.config.teregen_api_v2 = server.uri();

        let args = matches(&LoadTemplate, &["-k", "SUSE:Maintenance:1:1"]);
        let err = LoadTemplate.call(&mut session, &args).await.unwrap_err();
        // The threaded-through cause, so the operator sees *why* it failed.
        assert!(
            matches!(&err, CommandError::Other(m)
            if m.contains("could not load") && m.contains("no document yet")),
            "{err:?}"
        );
        assert!(session.templates.is_empty());
    }

    /// A rejected id's reason is TeReGen's text; it reaches the REPL and MCP
    /// through this error.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_rejected_id_reports_the_server_reason_sanitized() {
        let _oscrc = NoOscrc::set();
        let (mut session, _buf) = empty_session();
        let tmp = tempfile::tempdir().unwrap();
        session.config.template_dir = tmp.path().to_path_buf();
        let server = MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/reports/SUSE:Maintenance:1:1"))
            .respond_with(
                wiremock::ResponseTemplate::new(400)
                    .set_body_json(serde_json::json!({"error": "bad \u{9b}2J\u{202e}id"})),
            )
            .mount(&server)
            .await;
        session.config.teregen_api_v2 = server.uri();

        let args = matches(&LoadTemplate, &["-k", "SUSE:Maintenance:1:1"]);
        let err = LoadTemplate.call(&mut session, &args).await.unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m)
                if m.contains("the server rejects this id: bad id")
                    && !m.contains(['\u{9b}', '\u{202e}'])),
            "{err:?}"
        );
    }

    /// Loads `-k SUSE:Maintenance:1:1` under an already-cancelled session token
    /// against a teregen answering every document `GET` with `status`.
    async fn load_cancelled_against(status: u16) -> (Session, CommandResult) {
        let (mut session, _buf) = empty_session();
        let tmp = tempfile::tempdir().unwrap();
        session.config.template_dir = tmp.path().to_path_buf();
        let server = MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(status))
            .mount(&server)
            .await;
        session.config.teregen_api_v2 = server.uri();
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        session.set_cancel_token(cancel);

        let args = matches(&LoadTemplate, &["-k", "SUSE:Maintenance:1:1"]);
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            LoadTemplate.call(&mut session, &args),
        )
        .await
        .expect("a cancelled load must not wait out the busy poll");
        (session, out)
    }

    /// A cancel while TeReGen is still generating ends the load as cancelled.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_cancel_during_the_generating_wait_is_cancelled() {
        let _oscrc = NoOscrc::set();
        let (session, out) = load_cancelled_against(503).await;

        assert_eq!(
            out.unwrap_err().to_string(),
            "cancelled: loading SUSE:Maintenance:1:1: stopped waiting for TeReGen's \
             document; nothing was loaded"
        );
        assert!(session.templates.is_empty());
    }

    /// A cancel during a stale template's regeneration says the job TeReGen
    /// was asked for keeps running, unlike one during the document wait.
    #[test]
    fn a_cancelled_regeneration_wait_says_the_job_continues() {
        let update = UpdateID::parse("SUSE:Maintenance:1:1").unwrap();

        assert_eq!(
            load_cancelled(&update, LoadCancelled::Regeneration).to_string(),
            "cancelled: loading SUSE:Maintenance:1:1: stopped waiting for TeReGen to \
             regenerate the stale template; nothing was loaded, and the requested \
             regeneration continues on the server"
        );
    }

    /// A real failure that coincides with a cancel is still reported as itself.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_real_failure_outranks_a_coinciding_cancel() {
        let _oscrc = NoOscrc::set();
        let (_session, out) = load_cancelled_against(500).await;

        let err = out.unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("could not load")),
            "{err:?}"
        );
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn kernel_load_registers_and_activates() {
        let _oscrc = NoOscrc::set();
        // Kernel does not autoconnect, so this registers and activates only.
        let (mut session, buf) = empty_session();
        let tmp = tempfile::tempdir().unwrap();
        let rrid = "SUSE:Maintenance:24993:275518";
        session.config.template_dir = tmp.path().to_path_buf();
        let _teregen = serving(&mut session, rrid, "maintenance").await;

        let args = matches(&LoadTemplate, &["-k", rrid]);
        LoadTemplate.call(&mut session, &args).await.unwrap();

        assert!(session.templates.contains(rrid));
        assert_eq!(session.templates.active_rrid(), Some(rrid));
        assert!(session.targets().is_empty());
        // A success line reaches the display so the MCP result is never empty.
        let out = buf.contents();
        assert!(out.contains(&format!("loaded {rrid}")), "{out:?}");
        assert!(out.contains("hosts connected"), "{out:?}");
    }

    /// An architecture the targets compose that no test platform lists is a
    /// `note:` line before `loaded`; a listed one prints none.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn an_arch_the_platforms_omit_is_a_note() {
        let _oscrc = NoOscrc::set();
        let rrid = "SUSE:Maintenance:1:1";
        for (archs, noted) in [(r#"["aarch64"]"#, true), (r#"["x86_64"]"#, false)] {
            let (mut session, buf) = empty_session();
            let tmp = tempfile::tempdir().unwrap();
            session.config.template_dir = tmp.path().to_path_buf();
            let server = MockServer::start().await;
            let platform = format!(
                r#""test_platforms": [{{"base": {{"class": "SLES", "major": "15", "minor": "SP6"}}, "archs": {archs}}}]"#
            );
            let doc =
                document_json(rrid, "maintenance").replace(r#""test_platforms": []"#, &platform);
            mount_document(&server, rrid, &doc).await;
            mount_schema(&server).await;
            session.config.teregen_api_v2 = server.uri();

            let args = matches(&LoadTemplate, &["-k", rrid]);
            LoadTemplate.call(&mut session, &args).await.unwrap();

            let out = buf.contents();
            let note = "note: x86_64: install.targets has n v x86_64, but no entry of \
                        install.test_platforms lists it";
            assert_eq!(out.contains(note), noted, "{archs}: {out:?}");
            if noted {
                assert!(
                    out.find(note) < out.find(&format!("loaded {rrid}")),
                    "{out:?}"
                );
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn short_rrid_load_prints_the_canonical_key() {
        let _oscrc = NoOscrc::set();
        let (mut session, buf) = empty_session();
        let tmp = tempfile::tempdir().unwrap();
        session.config.template_dir = tmp.path().to_path_buf();
        let _teregen = serving(&mut session, "SUSE:Maintenance:1:1", "maintenance").await;

        let args = matches(&LoadTemplate, &["-k", "S:M:1:1"]);
        LoadTemplate.call(&mut session, &args).await.unwrap();

        let out = buf.contents();
        assert!(out.contains("loaded SUSE:Maintenance:1:1 ("), "{out:?}");
        assert!(!out.contains("S:M:"), "{out:?}");
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn short_rrid_failure_names_the_canonical_id() {
        let _oscrc = NoOscrc::set();
        let (mut session, _buf) = empty_session();
        let tmp = tempfile::tempdir().unwrap();
        session.config.template_dir = tmp.path().to_path_buf();
        let server = MockServer::start().await;
        session.config.teregen_api_v2 = server.uri();

        let args = matches(&LoadTemplate, &["-k", "S:M:1:1"]);
        let err = LoadTemplate.call(&mut session, &args).await.unwrap_err();

        let CommandError::Other(m) = &err else {
            panic!("{err:?}");
        };
        assert!(m.contains("SUSE:Maintenance:1:1"), "{m}");
        assert!(!m.contains("S:M:"), "{m}");
    }

    /// Through `Command::run`, not `call` — `run` is what restores the
    /// pre-dispatch pointer, so only driving it this way can see the revert
    /// `call`-only tests can't.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn load_over_a_prior_active_template_activates_the_new_one() {
        let _oscrc = NoOscrc::set();
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let tmp = tempfile::tempdir().unwrap();
        let rrid = "SUSE:Maintenance:24993:275518";
        session.config.template_dir = tmp.path().to_path_buf();
        let _teregen = serving(&mut session, rrid, "maintenance").await;

        let args = matches(&LoadTemplate, &["-k", rrid]);
        LoadTemplate.run(&mut session, &args).await.unwrap();

        assert_eq!(session.templates.active_rrid(), Some(rrid));
    }

    /// The opt-out does not strand the pointer when `load_update_reported`
    /// never moved it: an unloadable RRID leaves the prior template active.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn failed_load_keeps_the_prior_active_template() {
        let _oscrc = NoOscrc::set();
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let tmp = tempfile::tempdir().unwrap();
        session.config.template_dir = tmp.path().to_path_buf();
        let server = MockServer::start().await;
        session.config.teregen_api_v2 = server.uri();

        let args = matches(&LoadTemplate, &["-k", "SUSE:Maintenance:2:2"]);
        let err = LoadTemplate.run(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(_)));
        assert_eq!(
            session.templates.active_rrid(),
            Some("SUSE:Maintenance:1:1")
        );
    }

    /// A session with `rrid` loaded, its document marked dirty, and a teregen
    /// that has no document for anything: any load attempt fails, so a refusal
    /// is distinguishable from a load that ran.
    async fn dirty_session_with_no_document(
        rrid: &str,
    ) -> (Session, tempfile::TempDir, MockServer) {
        let (mut session, _buf) = session_with_hosts(rrid, &["h1"], "ok");
        session.metadata_mut().base_mut().document_dirty = true;
        let tmp = tempfile::tempdir().unwrap();
        session.config.template_dir = tmp.path().to_path_buf();
        let server = MockServer::start().await;
        session.config.teregen_api_v2 = server.uri();
        (session, tmp, server)
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn reload_of_a_dirty_template_is_refused_before_any_load() {
        let _oscrc = NoOscrc::set();
        let rrid = "SUSE:Maintenance:1:1";
        let (mut session, _tmp, _teregen) = dirty_session_with_no_document(rrid).await;

        let args = matches(&LoadTemplate, &["-k", rrid]);
        let err = LoadTemplate.call(&mut session, &args).await.unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("--discard-authored")),
            "{err:?}"
        );
        assert!(session.metadata().base().document_dirty);
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn discard_authored_lets_a_dirty_template_reload() {
        let _oscrc = NoOscrc::set();
        let rrid = "SUSE:Maintenance:1:1";
        let (mut session, _tmp, _teregen) = dirty_session_with_no_document(rrid).await;

        let args = matches(&LoadTemplate, &["-k", rrid, "--discard-authored"]);
        let err = LoadTemplate.call(&mut session, &args).await.unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("no document yet")),
            "the load must have been attempted: {err:?}"
        );
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn reload_of_a_clean_template_is_not_refused() {
        let _oscrc = NoOscrc::set();
        let rrid = "SUSE:Maintenance:1:1";
        let (mut session, _tmp, _teregen) = dirty_session_with_no_document(rrid).await;
        session.metadata_mut().base_mut().document_dirty = false;

        let args = matches(&LoadTemplate, &["-k", rrid]);
        let err = LoadTemplate.call(&mut session, &args).await.unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("no document yet")),
            "{err:?}"
        );
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_dirty_sibling_does_not_block_loading_another_template() {
        let _oscrc = NoOscrc::set();
        let (mut session, _tmp, _teregen) =
            dirty_session_with_no_document("SUSE:Maintenance:1:1").await;

        let args = matches(&LoadTemplate, &["-k", "SUSE:Maintenance:2:2"]);
        let err = LoadTemplate.call(&mut session, &args).await.unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("no document yet")),
            "{err:?}"
        );
    }

    /// `rrid` loaded with `h1`, on which this session's update is (`applied`)
    /// or is not left, and a teregen serving `rrid`'s document.
    async fn reload_over_h1(
        rrid: &str,
        applied: bool,
    ) -> (
        Session,
        crate::commands::testkit::Buffer,
        tempfile::TempDir,
        MockServer,
    ) {
        let mut h1 = mtui_hosts::Target::with_connection(
            "h1",
            mtui_types::enums::TargetState::Enabled,
            Box::new(mtui_hosts::MockConnection::new("h1")),
        );
        if applied {
            h1.note_update_applied(
                Some(rrid),
                &["pkg-a".to_owned()],
                mtui_hosts::Applied::Confirmed,
            );
        }
        let (mut session, buf) = crate::commands::testkit::session_with_targets(rrid, vec![h1]);
        let tmp = tempfile::tempdir().unwrap();
        session.config.template_dir = tmp.path().to_path_buf();
        let server = serving(&mut session, rrid, "maintenance").await;
        (session, buf, tmp, server)
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn reload_over_an_update_left_applied_is_refused_before_any_load() {
        let _oscrc = NoOscrc::set();
        let rrid = "SUSE:Maintenance:1:1";
        let (mut session, buf, _tmp, teregen) = reload_over_h1(rrid, true).await;

        let args = matches(&LoadTemplate, &["-k", rrid]);
        let err = LoadTemplate.call(&mut session, &args).await.unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "load_template refused, {rrid} was not reloaded: this session's update or \
                 `prepare` is still on h1; run `downgrade` there first (`uninstall` also \
                 settles packages only `prepare` ran for), or pass --force (force=true over \
                 MCP) to reload anyway"
            )
        );
        assert_eq!(
            buf.contents(),
            format!("h1: {rrid} applied (pkg-a) and not rolled back\n")
        );
        assert!(teregen.received_requests().await.unwrap().is_empty());
        assert!(session.targets().contains("h1"));
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn force_reloads_over_an_update_left_applied() {
        let _oscrc = NoOscrc::set();
        let rrid = "SUSE:Maintenance:1:1";
        let (mut session, buf, _tmp, _teregen) = reload_over_h1(rrid, true).await;

        let args = matches(&LoadTemplate, &["-k", rrid, "--force"]);
        LoadTemplate.call(&mut session, &args).await.unwrap();

        assert!(!session.targets().contains("h1"));
        let out = buf.contents();
        assert!(
            out.contains(&format!(
                "warning: h1: {rrid} applied (pkg-a) and not rolled back"
            )),
            "{out}"
        );
        assert!(out.contains(&format!("loaded {rrid}")), "{out}");
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn reload_over_settled_hosts_is_not_refused() {
        let _oscrc = NoOscrc::set();
        let rrid = "SUSE:Maintenance:1:1";
        let (mut session, buf, _tmp, _teregen) = reload_over_h1(rrid, false).await;

        let args = matches(&LoadTemplate, &["-k", rrid]);
        LoadTemplate.call(&mut session, &args).await.unwrap();

        assert!(!session.targets().contains("h1"));
        assert!(buf.contents().contains(&format!("loaded {rrid}")));
    }

    /// `--discard-authored` skips the edits check, so only the update check
    /// reads a held entry: it must refuse at once, before any request.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_held_template_is_busy_before_any_load() {
        let _oscrc = NoOscrc::set();
        let rrid = "SUSE:Maintenance:2:2";
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        session
            .templates
            .add(crate::commands::testkit::fake_report(rrid, &["h2"], "ok"));
        let tmp = tempfile::tempdir().unwrap();
        session.config.template_dir = tmp.path().to_path_buf();
        let teregen = serving(&mut session, rrid, "maintenance").await;
        let entry = session.templates.handle(rrid).unwrap();
        let _held = entry.lock().await;

        let args = matches(&LoadTemplate, &["-k", rrid, "--discard-authored"]);
        let err = tokio::time::timeout(
            Duration::from_secs(10),
            LoadTemplate.call(&mut session, &args),
        )
        .await
        .expect("refused at once")
        .unwrap_err();

        assert!(
            matches!(&err, CommandError::TemplateBusy(r) if r == rrid),
            "{err:?}"
        );
        assert!(teregen.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn force_flag_is_offered_and_defaults_false() {
        let (session, _buf) = empty_session();
        assert_eq!(
            LoadTemplate.complete(&session, "--force", ""),
            ["--force-continue", "--force"]
        );
        let args = matches(&LoadTemplate, &["-k", "SUSE:Maintenance:1:1"]);
        assert!(!args.get_flag("force"));
    }

    /// Reloading an RRID starts a fresh generation: the retained removed-host
    /// logs of the earlier load are dropped with it, not resurfaced as
    /// detached for the new live group.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn reload_drops_retained_logs() {
        let _oscrc = NoOscrc::set();
        use crate::commands::removehost::RemoveHost;
        use mtui_hosts::{MockConnection, Target};
        use mtui_types::enums::TargetState;
        use mtui_types::hostlog::CommandLog;

        let (mut session, _buf) = empty_session();
        let tmp = tempfile::tempdir().unwrap();
        let rrid = "SUSE:Maintenance:1:1";
        session.config.template_dir = tmp.path().to_path_buf();
        let _teregen = serving(&mut session, rrid, "maintenance").await;

        let args = matches(&LoadTemplate, &["-k", rrid]);
        LoadTemplate.call(&mut session, &args).await.unwrap();
        session.targets_mut().add(Target::with_connection(
            "h1",
            TargetState::Enabled,
            Box::new(MockConnection::new("h1").with_default(CommandLog::new(
                "",
                "one-out\n",
                "",
                0,
                0,
            ))),
        ));
        session.targets_mut().run("cmd-one").await;
        let args = matches(&RemoveHost, &["-t", "h1"]);
        RemoveHost.call(&mut session, &args).await.unwrap();
        assert_eq!(session.detached_hosts(rrid), ["h1"]);

        let args = matches(&LoadTemplate, &["-k", rrid]);
        LoadTemplate.call(&mut session, &args).await.unwrap();
        assert!(
            session.detached_hosts(rrid).is_empty(),
            "a reload must not keep the earlier load's retained logs"
        );
    }

    /// With a log directory, a reload, an unload or a restart keeps the
    /// command logs, an attached host's too. Mutations caught: the replaced
    /// report's live log not written before it drops, or a load not reading
    /// the kept logs back.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_reload_and_a_restart_keep_the_logs() {
        let _oscrc = NoOscrc::set();
        use crate::commands::Unload;
        use mtui_hosts::{MockConnection, Target};
        use mtui_types::enums::TargetState;
        use mtui_types::hostlog::CommandLog;

        let (mut session, _buf) = empty_session();
        let tmp = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let rrid = "SUSE:Maintenance:1:1";
        session.config.template_dir = tmp.path().to_path_buf();
        session.config.command_log_dir = Some(store.path().to_path_buf());
        let _teregen = serving(&mut session, rrid, "maintenance").await;
        let load = matches(&LoadTemplate, &["-k", rrid]);

        LoadTemplate.call(&mut session, &load).await.unwrap();
        session.targets_mut().add(Target::with_connection(
            "h1",
            TargetState::Enabled,
            Box::new(MockConnection::new("h1").with_default(CommandLog::new(
                "cmd-one",
                "one-out\n",
                "",
                0,
                0,
            ))),
        ));
        session.targets_mut().run("cmd-one").await;
        LoadTemplate.call(&mut session, &load).await.unwrap();
        assert_eq!(session.detached_hosts(rrid), ["h1"], "after a reload");

        let args = matches(&Unload, &[rrid]);
        Unload.call(&mut session, &args).await.unwrap();
        assert!(session.detached_hosts(rrid).is_empty());

        let (mut restarted, _buf) = empty_session();
        restarted.config = session.config.clone();
        let _teregen = serving(&mut restarted, rrid, "maintenance").await;
        LoadTemplate.call(&mut restarted, &load).await.unwrap();
        let log = restarted
            .detached_log(rrid, "h1")
            .expect("kept after a restart");
        assert_eq!(
            (log.len(), log[0].command.as_str(), log[0].stdout.as_str()),
            (1, "cmd-one", "one-out\n")
        );
        assert_eq!(restarted.kept_logs(rrid, "h1").len(), 1, "kept once");
    }

    /// A log that could not be written stays in memory across a reload.
    /// Mutation caught: the reload dropping the replaced report's live log
    /// whatever the write did.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_reload_that_cannot_write_keeps_the_log_in_memory() {
        let _oscrc = NoOscrc::set();
        use mtui_hosts::{MockConnection, Target};
        use mtui_types::enums::TargetState;
        use mtui_types::hostlog::CommandLog;

        let (mut session, _buf) = empty_session();
        let tmp = tempfile::tempdir().unwrap();
        let blocker = tmp.path().join("not-a-dir");
        std::fs::write(&blocker, "").unwrap();
        let rrid = "SUSE:Maintenance:1:1";
        session.config.template_dir = tmp.path().to_path_buf();
        session.config.command_log_dir = Some(blocker);
        let _teregen = serving(&mut session, rrid, "maintenance").await;
        let load = matches(&LoadTemplate, &["-k", rrid]);

        LoadTemplate.call(&mut session, &load).await.unwrap();
        session.targets_mut().add(Target::with_connection(
            "h1",
            TargetState::Enabled,
            Box::new(MockConnection::new("h1").with_default(CommandLog::new(
                "cmd-one",
                "one-out\n",
                "",
                0,
                0,
            ))),
        ));
        session.targets_mut().run("cmd-one").await;
        LoadTemplate.call(&mut session, &load).await.unwrap();
        assert_eq!(session.detached_hosts(rrid), ["h1"]);
    }

    /// A loaded `h1` that ran `cmd-one`, under `store`, for the reload
    /// tests below.
    async fn reload_session(
        store: std::path::PathBuf,
    ) -> (Session, tempfile::TempDir, MockServer, clap::ArgMatches) {
        use mtui_hosts::{MockConnection, Target};
        use mtui_types::enums::TargetState;
        use mtui_types::hostlog::CommandLog;
        let (mut session, _buf) = empty_session();
        let tmp = tempfile::tempdir().unwrap();
        let rrid = "SUSE:Maintenance:1:1";
        session.config.template_dir = tmp.path().to_path_buf();
        session.config.command_log_dir = Some(store);
        let teregen = serving(&mut session, rrid, "maintenance").await;
        let load = matches(&LoadTemplate, &["-k", rrid]);
        LoadTemplate.call(&mut session, &load).await.unwrap();
        session.targets_mut().add(Target::with_connection(
            "h1",
            TargetState::Enabled,
            Box::new(MockConnection::new("h1").with_default(CommandLog::new(
                "cmd-one",
                "one-out\n",
                "",
                0,
                0,
            ))),
        ));
        session.targets_mut().run("cmd-one").await;
        (session, tmp, teregen, load)
    }

    /// A log no write took survives a later reload whose file reads fine.
    /// Mutation caught: that reload replacing memory with the file alone.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn an_unwritten_log_survives_a_later_reload() {
        let _oscrc = NoOscrc::set();
        let rrid = "SUSE:Maintenance:1:1";
        let scratch = tempfile::tempdir().unwrap();
        let blocker = scratch.path().join("not-a-dir");
        std::fs::write(&blocker, "").unwrap();
        let (mut session, _tmp, _teregen, load) = reload_session(blocker).await;
        LoadTemplate.call(&mut session, &load).await.unwrap();
        session.config.command_log_dir = Some(scratch.path().join("logs"));
        LoadTemplate.call(&mut session, &load).await.unwrap();
        assert_eq!(session.detached_hosts(rrid), ["h1"]);
    }

    /// A log written to a file that then cannot be read stays in memory.
    /// Mutation caught: the replaced report's log dropped because the write
    /// succeeded.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_written_log_whose_file_cannot_be_read_stays_in_memory() {
        use std::os::unix::fs::PermissionsExt as _;
        let _oscrc = NoOscrc::set();
        let rrid = "SUSE:Maintenance:1:1";
        let store = tempfile::tempdir().unwrap();
        let (mut session, _tmp, _teregen, load) = reload_session(store.path().to_path_buf()).await;
        assert!(session.unsaved_logs(rrid).write().await);
        let file = store.path().join(format!("{rrid}.jsonl"));
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o200)).unwrap();
        LoadTemplate.call(&mut session, &load).await.unwrap();
        assert_eq!(session.detached_hosts(rrid), ["h1"]);
    }

    #[test]
    fn loaded_target_is_the_canonical_rrid_it_names() {
        let target = |argv: &[&str]| LoadTemplate.loaded_target(&matches(&LoadTemplate, argv));
        assert_eq!(
            target(&["-a", "S:M:1:2"]).as_deref(),
            Some("SUSE:Maintenance:1:2")
        );
        assert_eq!(
            target(&["-k", "SUSE:Maintenance:3:4"]).as_deref(),
            Some("SUSE:Maintenance:3:4")
        );
        assert_eq!(target(&["-k", "not-an-rrid"]), None);
    }

    /// A load on a fork hands the publisher the very entry it registered, so
    /// the hosts it connects next land in the session the fork came from.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_load_with_a_publisher_hands_it_the_registered_entry() {
        let _oscrc = NoOscrc::set();
        use std::sync::Arc;

        let (mut canonical, _buf) = empty_session();
        let tmp = tempfile::tempdir().unwrap();
        let rrid = "SUSE:Maintenance:24993:275518";
        canonical.config.template_dir = tmp.path().to_path_buf();
        let _teregen = serving(&mut canonical, rrid, "maintenance").await;
        let mut fork = canonical.fork_for_call(crate::display::CommandPromptDisplay::with_sink(
            Box::new(std::io::sink()),
            crate::display::ColorMode::Never,
        ));
        let publisher = Arc::new(crate::commands::testkit::TestPublisher {
            accept: true,
            ..Default::default()
        });
        fork.set_load_publisher(publisher.clone());

        let args = matches(&LoadTemplate, &["-k", rrid]);
        LoadTemplate.run(&mut fork, &args).await.unwrap();

        let mut published = std::mem::take(&mut *publisher.published.lock().unwrap());
        assert_eq!(published.len(), 1);
        let (name, entry, _) = published.remove(0);
        assert_eq!(name, rrid);
        let registered = fork.templates.handle(rrid).expect("registered on the fork");
        assert!(std::sync::Arc::ptr_eq(&entry, &registered));
        assert!(
            !canonical.templates.contains(rrid),
            "only the publisher adopts"
        );
        assert!(canonical.adopt_template(rrid, entry));
        assert_eq!(canonical.templates.active_rrid(), Some(rrid));
    }

    /// A load the closing session refuses is the cancel's when a cancel stopped
    /// the call, and a failure when only the session closed.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_refused_publish_is_cancelled_only_after_a_cancel() {
        let _oscrc = NoOscrc::set();
        let rrid = "SUSE:Maintenance:24993:275518";
        for cancels in [true, false] {
            let (mut session, _buf) = empty_session();
            let tmp = tempfile::tempdir().unwrap();
            session.config.template_dir = tmp.path().to_path_buf();
            let _teregen = serving(&mut session, rrid, "maintenance").await;
            let cancel = session.cancel_token();
            session.set_load_publisher(std::sync::Arc::new(
                crate::commands::testkit::TestPublisher {
                    cancel: cancels.then_some(cancel),
                    ..Default::default()
                },
            ));

            let args = matches(&LoadTemplate, &["-k", rrid]);
            let err = LoadTemplate.call(&mut session, &args).await.unwrap_err();

            let text = format!("the session closed while loading {rrid}");
            assert!(
                match &err {
                    CommandError::Cancelled(m) => cancels && *m == text,
                    CommandError::Other(m) => !cancels && *m == text,
                    _ => false,
                },
                "{cancels}: {err:?}"
            );
        }
    }

    #[test]
    fn complete_offers_prefixes_and_flags() {
        let (session, _buf) = empty_session();
        let all = LoadTemplate.complete(&session, "", "load_template ");
        assert!(all.contains(&"SUSE:Maintenance:".to_owned()));
        assert!(all.contains(&"-a".to_owned()));
        assert!(all.contains(&"--force-continue".to_owned()));
        // Prefix filtering works.
        let filtered = LoadTemplate.complete(&session, "-k", "load_template -k");
        assert_eq!(filtered, vec!["-k".to_owned()]);
    }

    /// `--force-continue` defaults to unset and parses as a plain boolean flag
    /// alongside the required `-a`/`-k` group.
    #[test]
    fn force_continue_flag_defaults_false_and_parses() {
        let cmd = LoadTemplate.configure(clap::Command::new("load_template"));
        let without = cmd
            .clone()
            .try_get_matches_from(["load_template", "-a", "SUSE:Maintenance:1:1"])
            .unwrap();
        assert!(!without.get_flag("force_continue"));

        let with = cmd
            .try_get_matches_from([
                "load_template",
                "-a",
                "SUSE:Maintenance:1:1",
                "--force-continue",
            ])
            .unwrap();
        assert!(with.get_flag("force_continue"));
    }

    /// End-to-end: `--force-continue` reaches all the way from the parsed
    /// clap flag through `Session::load_update_reported` to
    /// `make_testreport`/`handle_stale_hash` and actually loads a
    /// stale-hash SLFO template that would otherwise abandon the load — the
    /// same shape `kernel_load_registers_and_activates` proves for `-k`
    /// alone, but for the new flag specifically. Uses `-k`
    /// (not `-a`) to skip the QEM-dashboard auto-openQA enrichment `-a`
    /// would trigger on a successful load — `tr_factory` selects the report
    /// class (and hence `check_hash`'s real Gitea comparison) from the RRID
    /// kind, not from `-a`/`-k`, so the stale-hash path is identical either
    /// way. Also pins that the force-continued load prints a `warning:` line
    /// to the command's display output — the tool-result-visibility half of
    /// the fix, not just that the load succeeds.
    #[tokio::test]
    async fn force_continue_flag_loads_stale_edited_template() {
        const FRESH: &str = "89abcdef0123456789abcdef0123456789abcdef";
        let gitea = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "head": { "sha": FRESH } })),
            )
            .mount(&gitea)
            .await;

        let (mut session, buf) = empty_session();
        let tmp = tempfile::tempdir().unwrap();
        let rrid = "SUSE:SLFO:1.2:4413";
        // The document carries a commit that differs from the mocked PR head
        // (`FRESH`) — the hash mismatch this whole path exists to
        // force-continue past.
        let teregen = MockServer::start().await;
        let doc = document_json(rrid, "slfo").replace(
            "\"origin\": {}",
            &format!(
                "\"origin\": {{\"api\": \"{}/pulls/1\", \"commit\": \"stalesha\", \
                 \"pull_request\": \"https://x/pr/1\"}}",
                gitea.uri()
            ),
        );
        mount_document(&teregen, rrid, &doc).await;
        mount_schema(&teregen).await;
        session.config.teregen_api_v2 = teregen.uri();
        session.config.template_dir = tmp.path().to_path_buf();
        session.config.gitea_token = "tok".to_owned();
        session.config.gitea_url = gitea.uri();

        let args = matches(&LoadTemplate, &["-k", rrid, "--force-continue"]);
        LoadTemplate.call(&mut session, &args).await.unwrap();

        assert!(
            session.templates.contains(rrid),
            "a stale-but-force-continued template must register"
        );
        assert_eq!(session.templates.active_rrid(), Some(rrid));
        let out = buf.contents();
        assert!(
            out.contains("warning:") && out.contains("stale checkout"),
            "the tool result must flag the stale hash, not just silently load: {out:?}"
        );
        assert!(out.contains(&format!("loaded {rrid}")), "{out:?}");
    }

    /// Uncommitted edits saved to disk and what a later load does with them.
    mod saved_edits {
        use crate::commands::saved_edits_testkit::*;

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn edits_outlive_the_session_and_restore_dirty_for_commit() {
            let _oscrc = crate::commands::testkit::NoOscrc::set();
            let tmp = tempfile::tempdir().unwrap();
            let server = serving().await;
            let edited = edit_in_a_session_that_ends(tmp.path(), &server, None).await;

            let (mut second, buf) = session_in(tmp.path(), &server);
            load(&mut second, &[]).await.unwrap();
            let out = buf.contents();
            assert!(
                out.contains("uncommitted edits from ")
                    && out.contains(" found (1 section: verdict) in "),
                "{out}"
            );
            assert_ne!(document(&second), edited, "not restored unasked");
            assert_eq!(second.document_dirty(RRID), Some(true));
            assert!(uncommitted_report_guard(&second, RRID, "approve").is_err());

            load(&mut second, &["--restore-uncommitted"]).await.unwrap();
            assert!(
                buf.contents().contains("restored uncommitted edits from "),
                "{}",
                buf.contents()
            );
            assert_eq!(document(&second), edited);
            assert_eq!(second.document_dirty(RRID), Some(true));

            let (_store, store_file) = store_path();
            mount_auth_success(&server).await;
            Mock::given(method("PUT"))
                .and(path(format!("/reports/{RRID}")))
                .and(header("if-match", "\"fixture\""))
                .and(body_partial_json(serde_json::json!({"verdict": "PASSED"})))
                .respond_with(
                    ResponseTemplate::new(202)
                        .set_body_string(serde_json::to_string(&edited).unwrap())
                        .insert_header("etag", "\"fresh\""),
                )
                .expect(1)
                .mount(&server)
                .await;
            let client = teregen_v2_client(&server, store_file);
            crate::commands::commit::upload_and_report(&mut second, &client)
                .await
                .unwrap();
            assert!(!saved_file(tmp.path()).exists(), "commit removes the copy");
            assert_eq!(second.document_dirty(RRID), Some(false));
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_changed_server_copy_refuses_the_restore_and_names_the_sections() {
            let _oscrc = crate::commands::testkit::NoOscrc::set();
            let tmp = tempfile::tempdir().unwrap();
            let server = serving().await;
            edit_in_a_session_that_ends(tmp.path(), &server, Some("\"older\"")).await;

            let (mut second, _buf) = session_in(tmp.path(), &server);
            let err = load(&mut second, &["--restore-uncommitted"])
                .await
                .unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m)
                    if m.starts_with(&format!("loaded {RRID}, but not restored: "))
                        && m.contains("sections that differ: verdict")),
                "{err:?}"
            );
            let m = err.to_string();
            let read = m.find("read the saved values first (over MCP: report_section_read with source=uncommitted)");
            let discard = m.find("--discard-authored");
            assert!(read.is_some() && read < discard, "{m}");
            assert!(document(&second).verdict.is_none());
            assert_eq!(second.document_dirty(RRID), Some(true));
            assert!(saved_file(tmp.path()).is_file());
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn discard_deletes_the_copy_and_loads_clean() {
            let _oscrc = crate::commands::testkit::NoOscrc::set();
            let tmp = tempfile::tempdir().unwrap();
            let server = serving().await;
            edit_in_a_session_that_ends(tmp.path(), &server, None).await;

            let (mut second, buf) = session_in(tmp.path(), &server);
            load(&mut second, &["--discard-authored"]).await.unwrap();

            assert!(!saved_file(tmp.path()).exists());
            assert_eq!(second.document_dirty(RRID), Some(false));
            assert!(
                buf.contents()
                    .contains("deleted the uncommitted edits saved in"),
                "{}",
                buf.contents()
            );
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_pending_copy_refuses_a_plain_reload_and_commit() {
            let _oscrc = crate::commands::testkit::NoOscrc::set();
            let tmp = tempfile::tempdir().unwrap();
            let server = serving().await;
            edit_in_a_session_that_ends(tmp.path(), &server, None).await;
            let (mut second, _buf) = session_in(tmp.path(), &server);
            load(&mut second, &[]).await.unwrap();

            let err = load(&mut second, &[]).await.unwrap_err();
            assert!(
                matches!(&err, CommandError::Other(m) if m.contains("--restore-uncommitted")),
                "{err:?}"
            );

            let (_store, store_file) = store_path();
            let client = teregen_v2_client(&server, store_file);
            let Err(err) = crate::commands::commit::upload_and_report(&mut second, &client).await
            else {
                panic!("commit must refuse a pending copy");
            };
            assert!(
                matches!(&err, CommandError::Other(m) if m.contains("an earlier run are waiting")),
                "{err:?}"
            );
            assert!(saved_file(tmp.path()).is_file());
        }

        #[test]
        #[serial_test::serial(osc_config_env)]
        fn restore_and_discard_cannot_be_combined() {
            let _oscrc = crate::commands::testkit::NoOscrc::set();
            let cmd = LoadTemplate.configure(clap::Command::new("load_template"));
            assert!(
                cmd.try_get_matches_from([
                    "load_template",
                    "-k",
                    RRID,
                    "--restore-uncommitted",
                    "--discard-authored",
                ])
                .is_err()
            );
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_failed_reload_keeps_the_loaded_report_saving() {
            let _oscrc = crate::commands::testkit::NoOscrc::set();
            let tmp = tempfile::tempdir().unwrap();
            let server = serving().await;
            let (mut session, _buf) = session_in(tmp.path(), &server);
            load(&mut session, &[]).await.unwrap();
            let mark = |session: &mut Session| {
                session
                    .with_report_mut(RRID, |r| r.base_mut().mark_document_authored(&["/comment"]))
                    .unwrap()
            };
            mark(&mut session).expect("saved");
            let gone = MockServer::start().await;
            session.config.teregen_api_v2 = gone.uri();

            load(&mut session, &["--discard-authored"])
                .await
                .unwrap_err();

            mark(&mut session).expect("still saving after the failed reload");
            assert!(mtui_testreport::uncommitted::held_by_other(
                &tmp.path().join(RRID)
            ));
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_copy_a_live_session_owns_is_named_and_not_offered() {
            let _oscrc = crate::commands::testkit::NoOscrc::set();
            let tmp = tempfile::tempdir().unwrap();
            let server = serving().await;
            let (mut owner, _owner_buf) = session_in(tmp.path(), &server);
            load(&mut owner, &[]).await.unwrap();
            owner
                .with_report_mut(RRID, |r| r.base_mut().mark_document_authored(&["/comment"]))
                .unwrap()
                .expect("saved");
            let before = std::fs::read(saved_file(tmp.path())).unwrap();

            let (mut other, buf) = session_in(tmp.path(), &server);
            load(&mut other, &[]).await.unwrap();

            let out = buf.contents();
            assert!(
                out.contains("belong to another running mtui by pid ")
                    && out.contains("edits made here are not saved to disk"),
                "{out}"
            );
            assert_eq!(other.document_dirty(RRID), Some(false));
            let err = load(&mut other, &["--restore-uncommitted"])
                .await
                .unwrap_err();
            assert!(
                matches!(&err, CommandError::Other(m) if m.contains("belong to another running mtui")),
                "{err:?}"
            );
            assert_eq!(std::fs::read(saved_file(tmp.path())).unwrap(), before);
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_restore_over_an_unparseable_copy_fails_and_changes_nothing() {
            let _oscrc = crate::commands::testkit::NoOscrc::set();
            let tmp = tempfile::tempdir().unwrap();
            let server = serving().await;
            plant(tmp.path(), b"{not json");

            let (mut session, _buf) = session_in(tmp.path(), &server);
            let err = load(&mut session, &["--restore-uncommitted"])
                .await
                .unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m)
                    if m.starts_with(&format!("loaded {RRID}, but not restored: "))),
                "{err:?}"
            );
            assert!(document(&session).verdict.is_none());
            assert_eq!(std::fs::read(saved_file(tmp.path())).unwrap(), b"{not json");
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_restore_of_a_document_no_report_can_drive_fails_and_changes_nothing() {
            let _oscrc = crate::commands::testkit::NoOscrc::set();
            let tmp = tempfile::tempdir().unwrap();
            let server = serving().await;
            let mut doc: serde_json::Value =
                serde_json::from_str(&document_json(RRID, "maintenance")).unwrap();
            doc["kind"] = "slfo".into();
            doc["workflow"] = "obs".into();
            doc["verdict"] = "PASSED".into();
            let raw = serde_json::to_vec(&serde_json::json!({
                "format": 2, "saved_at": "2026-12-09T10:00:00Z", "etag": "\"fixture\"",
                "writer": mtui_testreport::uncommitted::this_writer(), "document": doc,
            }))
            .unwrap();
            plant(tmp.path(), &raw);

            let (mut session, _buf) = session_in(tmp.path(), &server);
            let err = load(&mut session, &["--restore-uncommitted"])
                .await
                .unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m)
                    if m.starts_with(&format!("loaded {RRID}, but not restored: "))
                        && m.contains("SLFO")),
                "{err:?}"
            );
            assert!(document(&session).verdict.is_none());
            assert_eq!(std::fs::read(saved_file(tmp.path())).unwrap(), raw);
        }
    }

    /// What OBS serves a load of [`OBS_RRID`]: `alice` holds qam-sle,
    /// qam-teradata is open, and she is in both.
    const OBS_RRID: &str = "SUSE:Maintenance:24993:275518";

    async fn obs_serving(session: &mut Session, delay: std::time::Duration) -> MockServer {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        let obs = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/request/275518"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(
                        "<request id='275518'><state name='review'/>\
                         <review state='accepted' by_group='qam-sle'>\
                         <history who='alice' when='2020-01-01T00:00:00'>\
                         <description>Review got accepted</description></history></review>\
                         <review state='new' by_user='alice'/>\
                         <review state='new' by_group='qam-teradata'/></request>",
                    )
                    .set_delay(delay),
            )
            .mount(&obs)
            .await;
        Mock::given(method("GET"))
            .and(path("/group"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                "<directory><entry name='qam-sle'/><entry name='qam-teradata'/></directory>",
            ))
            .mount(&obs)
            .await;
        session.config.obs_api_url = obs.uri();
        obs
    }

    /// Mutation caught: the read not made, or printed after `loaded`.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_load_names_the_open_qam_reviews_before_loaded() {
        let (mut session, buf) = empty_session();
        let tmp = tempfile::tempdir().unwrap();
        session.config.template_dir = tmp.path().to_path_buf();
        let _teregen = serving(&mut session, OBS_RRID, "maintenance").await;
        let obs = obs_serving(&mut session, std::time::Duration::ZERO).await;
        let _oscrc = NoOscrc::set_to(&write_oscrc(tmp.path(), &obs));

        let args = matches(&LoadTemplate, &["-k", OBS_RRID]);
        LoadTemplate.call(&mut session, &args).await.unwrap();

        assert_eq!(
            buf.contents().lines().collect::<Vec<_>>(),
            [
                "open QAM reviews: qam-sle (you), qam-teradata (unassigned)",
                "hint: assign --all-groups takes qam-teradata",
                &format!("loaded {OBS_RRID} (0 hosts connected)"),
            ]
        );
        assert!(session.metadata().base().review_snapshot.is_some());
    }

    /// Mutation caught: the budget not applied (the load waits out OBS).
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_slow_obs_does_not_hold_the_load() {
        let (mut session, buf) = empty_session();
        let tmp = tempfile::tempdir().unwrap();
        session.config.template_dir = tmp.path().to_path_buf();
        let _teregen = serving(&mut session, OBS_RRID, "maintenance").await;
        let obs = obs_serving(&mut session, std::time::Duration::from_secs(5)).await;
        let _oscrc = NoOscrc::set_to(&write_oscrc(tmp.path(), &obs));

        let args = matches(&LoadTemplate, &["-k", OBS_RRID]);
        let started = std::time::Instant::now();
        LoadTemplate
            .call_with_budget(&mut session, &args, std::time::Duration::from_millis(200))
            .await
            .unwrap();

        assert!(started.elapsed() < std::time::Duration::from_secs(4));
        let lines: Vec<String> = buf.contents().lines().map(str::to_owned).collect();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[0].starts_with("open QAM reviews: not read ("),
            "{lines:?}"
        );
        assert_eq!(lines[1], format!("loaded {OBS_RRID} (0 hosts connected)"));
        assert!(session.metadata().base().review_snapshot.is_none());
    }

    /// Mutation caught: the RRID-kind gate dropped (an SLFO load reads OBS).
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn an_slfo_load_reads_nothing_from_obs() {
        let (mut session, _buf) = empty_session();
        let tmp = tempfile::tempdir().unwrap();
        let rrid = "SUSE:SLFO:1.2:4413";
        session.config.template_dir = tmp.path().to_path_buf();
        let _teregen = serving(&mut session, rrid, "slfo").await;
        let obs = MockServer::start().await;
        session.config.obs_api_url = obs.uri();
        let _oscrc = NoOscrc::set_to(&write_oscrc(tmp.path(), &obs));

        let args = matches(&LoadTemplate, &["-k", rrid]);
        let _ = LoadTemplate.call(&mut session, &args).await;

        assert!(obs.received_requests().await.unwrap().is_empty());
    }

    const KERNEL: &str = "SUSE:SLFO_Kernel:1.0:420";
    const PULL: &str = "/api/v1/repos/products/SLFO_Kernel/pulls/420";

    /// A kernel update loads from its document as a Gitea update and reads
    /// nothing from OBS.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_kernel_load_is_a_gitea_update_that_reads_nothing_from_obs() {
        let (mut session, buf) = empty_session();
        let tmp = tempfile::tempdir().unwrap();
        session.config.template_dir = tmp.path().to_path_buf();
        let teregen = MockServer::start().await;
        let doc = mtui_types::fixtures::slfo_kernel_gitea()
            .replace(r"https:\/\/src.suse.de", &teregen.uri());
        let commit =
            serde_json::from_str::<serde_json::Value>(&doc).unwrap()["update"]["origin"]["commit"]
                .clone();
        mount_document(&teregen, KERNEL, &doc).await;
        mount_schema(&teregen).await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(PULL))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"head": {"sha": commit}})),
            )
            .mount(&teregen)
            .await;
        session.config.teregen_api_v2 = teregen.uri();
        session.config.gitea_url = teregen.uri();
        session.config.gitea_token = "tok".to_owned();
        let obs = MockServer::start().await;
        session.config.obs_api_url = obs.uri();
        let _oscrc = NoOscrc::set_to(&write_oscrc(tmp.path(), &obs));

        let args = matches(&LoadTemplate, &["-k", "S:K:1.0:420"]);
        LoadTemplate.call(&mut session, &args).await.unwrap();

        assert!(session.templates.contains(KERNEL), "{}", buf.contents());
        assert!(crate::commands::apicall::is_gitea_workflow(&session));
        assert_eq!(
            session.metadata().giteaprapi(),
            Some(format!("{}{PULL}", teregen.uri()).as_str())
        );
        assert!(obs.received_requests().await.unwrap().is_empty());
    }

    /// A minimal report says what it is and what was searched, on a load and on
    /// the activation of an unchanged copy.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_minimal_report_loads_with_a_note_naming_what_was_searched() {
        const MINIMAL: &str = "SUSE:SLFO:1.2:7819";
        let (mut session, buf) = empty_session();
        let tmp = tempfile::tempdir().unwrap();
        session.config.template_dir = tmp.path().to_path_buf();
        let teregen = MockServer::start().await;
        let doc =
            mtui_types::fixtures::slfo_minimal().replace("https://src.suse.de", &teregen.uri());
        let commit =
            serde_json::from_str::<serde_json::Value>(&doc).unwrap()["update"]["origin"]["commit"]
                .clone();
        mount_document(&teregen, MINIMAL, &doc).await;
        mount_schema(&teregen).await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/api/v1/repos/products/SLFO/pulls/7819",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"head": {"sha": commit}})),
            )
            .mount(&teregen)
            .await;
        session.config.teregen_api_v2 = teregen.uri();
        session.config.gitea_url = teregen.uri();
        session.config.gitea_token = "tok".to_owned();
        let _oscrc = NoOscrc::set();

        let args = matches(&LoadTemplate, &["-k", MINIMAL]);
        LoadTemplate.call(&mut session, &args).await.unwrap();

        let note = format!(
            "note: {MINIMAL} is a minimal report: no product composes this update, so \
                 there is nothing to install; TeReGen searched \
                 https://download.suse.de/ibs/SUSE:/SLFO:/1.2:/PullRequest:/7819:/SLES/product/repo \
                 and replaces this report with the full one if a product composes the update, \
                 unless an upload changed it\n"
        );
        assert_eq!(
            buf.contents(),
            format!("{note}loaded {MINIMAL} (0 hosts connected)\n")
        );

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!("/reports/{MINIMAL}")))
            .and(wiremock::matchers::header("if-none-match", "\"fixture\""))
            .respond_with(wiremock::ResponseTemplate::new(304))
            .with_priority(1)
            .mount(&teregen)
            .await;
        let skip = buf.contents().len();
        LoadTemplate.call(&mut session, &args).await.unwrap();
        assert_eq!(
            buf.contents()[skip..],
            format!(
                "{note}activated {MINIMAL}, already loaded and unchanged on the server \
                 (0 hosts connected); openQA and QEM results and the review state were not \
                 re-read, --reload re-reads them\n"
            )
        );
    }

    /// Until TeReGen serves the kernel id, its refusal is relayed and nothing
    /// loads.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_kernel_id_teregen_rejects_loads_nothing() {
        let _oscrc = NoOscrc::set();
        let (mut session, _buf) = empty_session();
        let tmp = tempfile::tempdir().unwrap();
        session.config.template_dir = tmp.path().to_path_buf();
        let server = MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!("/reports/{KERNEL}")))
            .respond_with(
                wiremock::ResponseTemplate::new(400)
                    .set_body_json(serde_json::json!({"error": "invalid update id"})),
            )
            .mount(&server)
            .await;
        session.config.teregen_api_v2 = server.uri();

        let args = matches(&LoadTemplate, &["-k", KERNEL]);
        let err = LoadTemplate.call(&mut session, &args).await.unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m)
                if m.contains("the server rejects this id: invalid update id")),
            "{err:?}"
        );
        assert!(session.templates.is_empty());
    }

    /// Without oscrc credentials the load says nothing about reviews.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn without_credentials_a_load_prints_no_review_line() {
        let (mut session, buf) = empty_session();
        let tmp = tempfile::tempdir().unwrap();
        session.config.template_dir = tmp.path().to_path_buf();
        let _teregen = serving(&mut session, OBS_RRID, "maintenance").await;
        let _oscrc = NoOscrc::set();

        let args = matches(&LoadTemplate, &["-k", OBS_RRID]);
        LoadTemplate.call(&mut session, &args).await.unwrap();

        assert_eq!(
            buf.contents(),
            format!("loaded {OBS_RRID} (0 hosts connected)\n")
        );
    }

    /// Mutation caught: the load waiting for the read (a `join!`) before
    /// reporting its own failure.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_failed_load_does_not_wait_for_obs() {
        let (mut session, _buf) = empty_session();
        let tmp = tempfile::tempdir().unwrap();
        session.config.template_dir = tmp.path().to_path_buf();
        let teregen = MockServer::start().await;
        session.config.teregen_api_v2 = teregen.uri();
        let obs = obs_serving(&mut session, std::time::Duration::from_secs(5)).await;
        let _oscrc = NoOscrc::set_to(&write_oscrc(tmp.path(), &obs));

        let args = matches(&LoadTemplate, &["-k", OBS_RRID]);
        let started = std::time::Instant::now();
        let err = LoadTemplate.call(&mut session, &args).await.unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("could not load")),
            "{err:?}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
    }

    /// A maintenance request whose document says Gitea is reviewed there: the
    /// OBS read is dropped. Mutation caught: the Gitea filter removed.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_gitea_workflow_load_prints_no_obs_reviews() {
        let (mut session, buf) = empty_session();
        let tmp = tempfile::tempdir().unwrap();
        session.config.template_dir = tmp.path().to_path_buf();
        let teregen = MockServer::start().await;
        let doc = document_json(OBS_RRID, "maintenance")
            .replace(r#""workflow": "obs""#, r#""workflow": "gitea""#);
        mount_document(&teregen, OBS_RRID, &doc).await;
        mount_schema(&teregen).await;
        session.config.teregen_api_v2 = teregen.uri();
        let obs = obs_serving(&mut session, std::time::Duration::ZERO).await;
        let _oscrc = NoOscrc::set_to(&write_oscrc(tmp.path(), &obs));

        let args = matches(&LoadTemplate, &["-k", OBS_RRID]);
        LoadTemplate.call(&mut session, &args).await.unwrap();

        assert!(is_gitea_workflow(&session));
        assert_eq!(
            buf.contents(),
            format!("loaded {OBS_RRID} (0 hosts connected)\n")
        );
        assert!(session.metadata().base().review_snapshot.is_none());
    }

    /// A reload of an already-loaded template whose server copy is unchanged.
    mod reactivation {
        use super::*;
        use std::sync::Arc;
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, ResponseTemplate};

        const ACTIVE: &str = "SUSE:Maintenance:1:1";
        const RELOADED: &str = "SUSE:Maintenance:2:2";

        /// A teregen serving `RELOADED`, answering a request for the copy
        /// already loaded with `304` when `unchanged`.
        async fn teregen(session: &mut Session, unchanged: bool) -> MockServer {
            let server = serving(session, RELOADED, "maintenance").await;
            if unchanged {
                Mock::given(method("GET"))
                    .and(path(format!("/reports/{RELOADED}")))
                    .and(header("if-none-match", "\"fixture\""))
                    .respond_with(ResponseTemplate::new(304))
                    .with_priority(1)
                    .mount(&server)
                    .await;
            }
            server
        }

        /// `ACTIVE` with a host, `RELOADED` loaded beside it, `ACTIVE` active
        /// again, and `RELOADED`'s entry before the reload.
        async fn loaded_beside(
            unchanged: bool,
        ) -> (
            Session,
            crate::commands::testkit::Buffer,
            MockServer,
            tempfile::TempDir,
            crate::ReportEntry,
        ) {
            let (mut session, buf) = session_with_hosts(ACTIVE, &["h1"], "ok");
            let tmp = tempfile::tempdir().unwrap();
            session.config.template_dir = tmp.path().to_path_buf();
            let server = teregen(&mut session, unchanged).await;
            let args = matches(&LoadTemplate, &["-k", RELOADED]);
            LoadTemplate.run(&mut session, &args).await.unwrap();
            assert_eq!(session.activate(ACTIVE), crate::Activation::Active);
            session.release_active_guard();
            let entry = session.templates.handle(RELOADED).expect("loaded");
            (session, buf, server, tmp, entry)
        }

        fn edit(session: &mut Session) {
            session
                .with_report_mut(RELOADED, |r| {
                    let base = r.base_mut();
                    base.document.as_mut().expect("document").comment =
                        mtui_types::report_document::Req(Some("local".to_owned()));
                    base.document_dirty = true;
                })
                .unwrap();
        }

        fn comment(session: &Session) -> Option<String> {
            session
                .with_report(RELOADED, |r| {
                    r.base().document.as_ref().and_then(|d| d.comment.0.clone())
                })
                .unwrap()
        }

        /// Mutation caught: the fast path disabled (a full reload replaces the
        /// entry and prints `loaded`), or a reply that does not name what it
        /// skipped and the flag that re-reads it.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn an_unchanged_reload_only_activates_the_loaded_copy() {
            let _oscrc = NoOscrc::set();
            let (mut session, buf, _teregen, _tmp, before) = loaded_beside(true).await;
            let skip = buf.contents().len();

            let args = matches(&LoadTemplate, &["-k", RELOADED]);
            LoadTemplate.run(&mut session, &args).await.unwrap();

            assert_eq!(session.templates.active_rrid(), Some(RELOADED));
            let after = session.templates.handle(RELOADED).expect("still loaded");
            assert!(Arc::ptr_eq(&before, &after), "the loaded copy was replaced");
            assert_eq!(
                buf.contents()[skip..],
                format!(
                    "activated {RELOADED}, already loaded and unchanged on the server \
                     (0 hosts connected); openQA and QEM results and the review state \
                     were not re-read, --reload re-reads them\n"
                )
            );
        }

        /// `add_host` leaves a template on the manual workflow, its openQA
        /// results kept; a plain `-a` reload of it reactivates it and keeps
        /// that workflow. Mutation caught: requiring the exact workflow `-a`
        /// starts in.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_manual_template_is_reactivated_by_an_auto_reload() {
            use mtui_datasources::{
                DashboardAutoOpenQA, QemDashboardClient, QemIncident, VerifyPolicy,
            };
            let _oscrc = NoOscrc::set();
            let (mut session, _buf, _teregen, _tmp, before) = loaded_beside(true).await;
            let rrid: mtui_types::RequestReviewID = RELOADED.parse().unwrap();
            let incident = QemIncident {
                rrid: rrid.clone(),
                incident_number: "2".to_owned(),
                key: None,
                source: mtui_types::UpdateSource::Obs,
                client: QemDashboardClient::new(
                    "http://dashboard.invalid/api",
                    VerifyPolicy::Default(false),
                )
                .unwrap(),
                data: None,
            };
            let mut auto = DashboardAutoOpenQA::new("http://oqa.invalid", &incident, rrid, 1);
            auto.results = Some(vec![mtui_types::URLs::new(
                "SLES",
                "x86_64",
                "15-SP5",
                "",
                "http://oqa.invalid/log",
                "passed",
            )]);
            session
                .with_report_mut(RELOADED, |r| {
                    let base = r.base_mut();
                    base.workflow = Workflow::Manual;
                    base.openqa.auto = Some(auto);
                })
                .unwrap();

            let args = matches(&LoadTemplate, &["-a", RELOADED]);
            LoadTemplate.run(&mut session, &args).await.unwrap();

            let after = session.templates.handle(RELOADED).expect("still loaded");
            assert!(Arc::ptr_eq(&before, &after), "the loaded copy was replaced");
            assert_eq!(
                session
                    .with_report(RELOADED, |r| r.base().workflow)
                    .unwrap(),
                Workflow::Manual
            );
        }

        /// An `-a` load that found no openQA results downgraded the template
        /// to manual; retrying `-a` asks openQA again even when the copy is
        /// unchanged. Mutation caught: the fast path taken for it.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn an_auto_reload_of_a_downgraded_template_reloads_in_full() {
            let _oscrc = NoOscrc::set();
            let (mut session, _buf) = session_with_hosts(ACTIVE, &["h1"], "ok");
            let tmp = tempfile::tempdir().unwrap();
            session.config.template_dir = tmp.path().to_path_buf();
            session.config.qem_dashboard_api = "http://127.0.0.1:1".to_owned();
            let _teregen = teregen(&mut session, true).await;
            let args = matches(&LoadTemplate, &["-a", RELOADED]);
            LoadTemplate.run(&mut session, &args).await.unwrap();
            let downgraded = session
                .with_report(RELOADED, |r| {
                    let base = r.base();
                    (
                        base.workflow,
                        base.openqa.auto.as_ref().map(|a| a.results.is_none()),
                    )
                })
                .unwrap();
            assert_eq!(downgraded, (Workflow::Manual, Some(true)));
            session.release_active_guard();
            let before = session.templates.handle(RELOADED).expect("loaded");

            LoadTemplate.run(&mut session, &args).await.unwrap();

            let after = session.templates.handle(RELOADED).expect("reloaded");
            assert!(!Arc::ptr_eq(&before, &after), "the copy was not replaced");
        }

        /// A manual template that never asked openQA is reloaded in full by
        /// `-a` too. Mutation caught: only a stored openQA query without
        /// results counted as having none.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn an_auto_reload_of_a_manual_template_without_openqa_reloads_in_full() {
            let _oscrc = NoOscrc::set();
            let (mut session, _buf, _teregen, _tmp, before) = loaded_beside(true).await;
            session.config.qem_dashboard_api = "http://127.0.0.1:1".to_owned();
            session
                .with_report_mut(RELOADED, |r| {
                    let base = r.base_mut();
                    base.workflow = Workflow::Manual;
                    base.openqa.auto = None;
                })
                .unwrap();

            let args = matches(&LoadTemplate, &["-a", RELOADED]);
            LoadTemplate.run(&mut session, &args).await.unwrap();

            let after = session.templates.handle(RELOADED).expect("reloaded");
            assert!(!Arc::ptr_eq(&before, &after), "the copy was not replaced");
        }

        /// Mutation caught: the edits guard run before the fast path, which
        /// refuses the reload, or a fast path that reloads anyway.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn local_edits_survive_an_unchanged_reload() {
            let _oscrc = NoOscrc::set();
            let (mut session, _buf, _teregen, _tmp, _before) = loaded_beside(true).await;
            edit(&mut session);

            let args = matches(&LoadTemplate, &["-k", RELOADED]);
            LoadTemplate.run(&mut session, &args).await.unwrap();

            assert_eq!(comment(&session).as_deref(), Some("local"));
            assert!(
                session
                    .with_report(RELOADED, |r| r.base().document_dirty)
                    .unwrap()
            );
            assert_eq!(session.templates.active_rrid(), Some(RELOADED));
        }

        /// Mutation caught: the server's answer ignored, so a changed copy is
        /// only re-activated.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_changed_copy_reloads_in_full() {
            let _oscrc = NoOscrc::set();
            let (mut session, buf, _teregen, _tmp, before) = loaded_beside(false).await;
            let skip = buf.contents().len();

            let args = matches(&LoadTemplate, &["-k", RELOADED]);
            LoadTemplate.run(&mut session, &args).await.unwrap();

            let after = session.templates.handle(RELOADED).expect("reloaded");
            assert!(!Arc::ptr_eq(&before, &after), "the copy was not replaced");
            assert!(
                buf.contents()[skip..].contains(&format!("loaded {RELOADED} (")),
                "{}",
                buf.contents()
            );
        }

        /// Mutation caught: the edits guard skipped for a changed copy, which
        /// would replace the edits.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_changed_copy_with_local_edits_is_refused_as_before() {
            let _oscrc = NoOscrc::set();
            let (mut session, _buf, _teregen, _tmp, before) = loaded_beside(false).await;
            edit(&mut session);

            let args = matches(&LoadTemplate, &["-k", RELOADED]);
            let err = LoadTemplate.run(&mut session, &args).await.unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m) if m.contains("--discard-authored")),
                "{err:?}"
            );
            assert_eq!(comment(&session).as_deref(), Some("local"));
            let after = session.templates.handle(RELOADED).expect("still loaded");
            assert!(Arc::ptr_eq(&before, &after));
        }

        /// Mutation caught: the flags ignored, so a forced reload of an
        /// unchanged copy is only re-activated.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn force_continue_reloads_an_unchanged_copy_in_full() {
            let _oscrc = NoOscrc::set();
            let (mut session, _buf, _teregen, _tmp, before) = loaded_beside(true).await;

            let args = matches(&LoadTemplate, &["-k", RELOADED, "--force-continue"]);
            assert!(!LoadTemplate.reactivates_loaded(&args));
            LoadTemplate.run(&mut session, &args).await.unwrap();

            let after = session.templates.handle(RELOADED).expect("reloaded");
            assert!(!Arc::ptr_eq(&before, &after), "the copy was not replaced");
        }

        /// Mutation caught: `--reload` not opting out of the fast path.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn reload_rereads_an_unchanged_copy_in_full() {
            let _oscrc = NoOscrc::set();
            let (mut session, buf, _teregen, _tmp, before) = loaded_beside(true).await;
            let skip = buf.contents().len();

            let args = matches(&LoadTemplate, &["-k", RELOADED, "--reload"]);
            LoadTemplate.run(&mut session, &args).await.unwrap();

            let after = session.templates.handle(RELOADED).expect("reloaded");
            assert!(!Arc::ptr_eq(&before, &after), "the copy was not replaced");
            assert!(
                buf.contents()[skip..].contains(&format!("loaded {RELOADED} (")),
                "{}",
                buf.contents()
            );
        }

        #[test]
        fn every_reload_flag_opts_out_of_reactivation() {
            for flag in [
                "--reload",
                "--force-continue",
                "--discard-authored",
                "--restore-uncommitted",
            ] {
                let args = matches(&LoadTemplate, &["-k", RELOADED, flag]);
                assert!(!LoadTemplate.reactivates_loaded(&args), "{flag}");
            }
            let args = matches(&LoadTemplate, &["-k", RELOADED]);
            assert!(LoadTemplate.reactivates_loaded(&args));
        }

        /// Mutation caught: the workflow comparison dropped, so a reload asking
        /// for another workflow keeps the loaded one.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_reload_into_another_workflow_reloads_in_full() {
            let _oscrc = NoOscrc::set();
            let (mut session, _buf, _teregen, _tmp, before) = loaded_beside(true).await;
            session
                .with_report_mut(RELOADED, |r| r.base_mut().workflow = Workflow::Manual)
                .unwrap();

            let args = matches(&LoadTemplate, &["-k", RELOADED]);
            LoadTemplate.run(&mut session, &args).await.unwrap();

            let after = session.templates.handle(RELOADED).expect("reloaded");
            assert!(!Arc::ptr_eq(&before, &after), "the copy was not replaced");
            assert_eq!(
                session
                    .with_report(RELOADED, |r| r.base().workflow)
                    .unwrap(),
                Workflow::Kernel
            );
        }

        /// A cancel while TeReGen is still answering stops the reload at once,
        /// and leaves the active template as it was. Mutation caught: the
        /// fetch not raced against the session's cancel token.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_cancel_during_the_server_check_reactivates_nothing() {
            let _oscrc = NoOscrc::set();
            let (mut session, _buf, teregen, _tmp, before) = loaded_beside(false).await;
            Mock::given(method("GET"))
                .and(path(format!("/reports/{RELOADED}")))
                .and(header("if-none-match", "\"fixture\""))
                .respond_with(ResponseTemplate::new(304).set_delay(Duration::from_secs(4)))
                .with_priority(1)
                .mount(&teregen)
                .await;
            let cancel = session.cancel_token();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(200)).await;
                cancel.cancel();
            });

            let started = std::time::Instant::now();
            let args = matches(&LoadTemplate, &["-k", RELOADED]);
            let err = LoadTemplate.run(&mut session, &args).await.unwrap_err();

            assert!(matches!(err, CommandError::Cancelled(_)), "{err:?}");
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "the cancel waited"
            );
            assert_eq!(session.templates.active_rrid(), Some(ACTIVE));
            let after = session.templates.handle(RELOADED).expect("still loaded");
            assert!(Arc::ptr_eq(&before, &after));
        }

        /// A template hash that no longer holds sends an unchanged copy to the
        /// full reload, which then reports the hash. Mutation caught: the hash
        /// check dropped from the fast path.
        #[tokio::test]
        async fn a_failed_hash_check_reloads_an_unchanged_copy_in_full() {
            const SLFO: &str = "SUSE:SLFO:1.2:4413";
            const HEAD: &str = "89abcdef0123456789abcdef0123456789abcdef";
            async fn gitea_head(gitea: &MockServer, sha: &str) {
                gitea.reset().await;
                Mock::given(method("GET"))
                    .respond_with(
                        ResponseTemplate::new(200)
                            .set_body_json(serde_json::json!({ "head": { "sha": sha } })),
                    )
                    .mount(gitea)
                    .await;
            }
            let gitea = MockServer::start().await;
            gitea_head(&gitea, HEAD).await;
            let (mut session, buf) = empty_session();
            let tmp = tempfile::tempdir().unwrap();
            session.config.template_dir = tmp.path().to_path_buf();
            session.config.gitea_token = "tok".to_owned();
            session.config.gitea_url = gitea.uri();
            let teregen = MockServer::start().await;
            let doc = document_json(SLFO, "slfo").replace(
                "\"origin\": {}",
                &format!(
                    "\"origin\": {{\"api\": \"{}/pulls/1\", \"commit\": \"{HEAD}\", \
                     \"pull_request\": \"https://example.com/pr/1\"}}",
                    gitea.uri()
                ),
            );
            mount_document(&teregen, SLFO, &doc).await;
            mount_schema(&teregen).await;
            Mock::given(method("GET"))
                .and(path(format!("/reports/{SLFO}")))
                .and(header("if-none-match", "\"fixture\""))
                .respond_with(ResponseTemplate::new(304))
                .with_priority(1)
                .mount(&teregen)
                .await;
            session.config.teregen_api_v2 = teregen.uri();
            let args = matches(&LoadTemplate, &["-k", SLFO]);
            LoadTemplate.run(&mut session, &args).await.unwrap();
            LoadTemplate.run(&mut session, &args).await.unwrap();
            assert!(
                buf.contents().contains(&format!("activated {SLFO}")),
                "the fixture reaches the fast path: {}",
                buf.contents()
            );

            gitea_head(&gitea, "not-a-commit").await;
            let err = LoadTemplate.run(&mut session, &args).await.unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m) if m.contains("check the pull request")),
                "{err:?}"
            );
        }

        /// A fork with a publisher in front of `session`, as MCP runs a reload.
        fn fork_of(
            session: &Session,
            accept: bool,
        ) -> (Session, Arc<crate::commands::testkit::TestPublisher>) {
            let mut fork = session.fork_for_call(crate::display::CommandPromptDisplay::with_sink(
                Box::new(std::io::sink()),
                crate::display::ColorMode::Never,
            ));
            let publisher = Arc::new(crate::commands::testkit::TestPublisher {
                accept,
                ..Default::default()
            });
            fork.set_load_publisher(publisher.clone());
            (fork, publisher)
        }

        /// Mutation caught: a fork activating only its own snapshot.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn on_a_fork_the_publisher_activates_an_unchanged_copy() {
            let _oscrc = NoOscrc::set();
            let (session, _buf, _teregen, _tmp, _before) = loaded_beside(true).await;
            let (mut fork, publisher) = fork_of(&session, true);

            let args = matches(&LoadTemplate, &["-k", RELOADED]);
            LoadTemplate.run(&mut fork, &args).await.unwrap();

            assert_eq!(*publisher.activated.lock().unwrap(), [RELOADED]);
            assert!(publisher.published.lock().unwrap().is_empty());
        }

        /// A refused activation (the session closing) is an error, not a
        /// silent success.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_refused_activation_fails_the_reload() {
            let _oscrc = NoOscrc::set();
            let (session, _buf, _teregen, _tmp, _before) = loaded_beside(true).await;
            let (mut fork, _publisher) = fork_of(&session, false);

            let args = matches(&LoadTemplate, &["-k", RELOADED]);
            let err = LoadTemplate.run(&mut fork, &args).await.unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m) if m.contains("session closed")),
                "{err:?}"
            );
        }

        /// The same refusal once a cancel stopped the call is the cancel's.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_refused_activation_after_a_cancel_is_cancelled() {
            let _oscrc = NoOscrc::set();
            let (session, _buf, _teregen, _tmp, _before) = loaded_beside(true).await;
            let (mut fork, _publisher) = fork_of(&session, false);
            let cancel = tokio_util::sync::CancellationToken::new();
            fork.set_cancel_token(cancel.clone());
            fork.set_load_publisher(Arc::new(crate::commands::testkit::TestPublisher {
                cancel: Some(cancel),
                ..Default::default()
            }));

            let args = matches(&LoadTemplate, &["-k", RELOADED]);
            let err = LoadTemplate.run(&mut fork, &args).await.unwrap_err();

            assert!(
                matches!(&err, CommandError::Cancelled(m) if m.contains("session closed")),
                "{err:?}"
            );
        }

        /// Mutation caught: a fork reloading a changed copy in place, where
        /// the new copy would never reach the session it came from.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn on_a_fork_a_changed_copy_asks_for_the_whole_session() {
            let _oscrc = NoOscrc::set();
            let (session, _buf, _teregen, _tmp, before) = loaded_beside(false).await;
            let (mut fork, publisher) = fork_of(&session, true);

            let args = matches(&LoadTemplate, &["-k", RELOADED]);
            let err = LoadTemplate.run(&mut fork, &args).await.unwrap_err();

            assert!(
                matches!(&err, CommandError::ReloadNeedsSession(r) if r == RELOADED),
                "{err:?}"
            );
            assert!(publisher.activated.lock().unwrap().is_empty());
            let after = fork.templates.handle(RELOADED).expect("still loaded");
            assert!(Arc::ptr_eq(&before, &after));
        }
    }
}
