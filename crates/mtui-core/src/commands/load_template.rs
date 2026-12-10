//! The `load_template` command.

use async_trait::async_trait;
use clap::{Arg, ArgAction, ArgGroup, ArgMatches};
use mtui_testreport::uncommitted::DiskHandle;
use mtui_testreport::{
    Discarded, LoadCancelled, RestoreError, SavedEdits, TestReportBase, UpdateKind,
    restore_uncommitted,
};
use mtui_types::UpdateID;

use crate::command::{Command, Scope};
use crate::commands::support::{discard_saved_copy, document_edits_guard, one_line};
use crate::error::{CommandError, CommandResult};
use crate::session::{LoadStopped, Session};

/// Loads a maintenance-update template into the session and connects its
/// reference hosts.
///
/// Exactly one of `-a`/`--auto-review-id` (an automatic OBS update) or
/// `-k`/`--kernel-review-id` (a kernel/live-patch update) is required. The
/// template is **added** to the registry (keyed by RRID) and made active;
/// re-loading an already-loaded RRID replaces its stored report and re-activates
/// it, leaving siblings untouched.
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
            "--force-continue",
            "--discard-authored",
            "--restore-uncommitted",
        ]
        .into_iter()
        .filter(|c| c.starts_with(text))
        .map(str::to_owned)
        .collect()
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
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
        // The reload re-reads the pending copy, so restoring it drops nothing.
        let restoring = restore && matches!(session.pending_uncommitted(&key), Some(Some(_)));
        document_edits_guard(session, &key, discard || restoring)?;
        // The reload must be able to take the saved copy's lock this report
        // holds; a reload that does not replace the report hands it back.
        let handle = session.with_report(&key, |r| r.base().disk_handle()).ok();
        let released = match &handle {
            Some(handle) => handle.clone().off_thread(DiskHandle::release).await,
            None => false,
        };

        // Autoconnect is always *requested*; the update kind decides whether a
        // connect actually happens.
        let outcome = session
            .load_update_reported(&update, true, kind, force_continue)
            .await;
        if released
            && !matches!(&outcome, Ok((loaded, _)) if !loaded.is_empty())
            && let Some(handle) = handle
        {
            handle.off_thread(DiskHandle::retake).await;
        }
        let (loaded, reason) = outcome.map_err(|e| match e {
            LoadStopped::Cancelled(e) => load_cancelled(&update, e),
            LoadStopped::Busy(rrid) => CommandError::TemplateBusy(rrid),
            closed @ LoadStopped::Closed(_) => CommandError::Other(closed.to_string()),
        })?;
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
        session
            .display
            .println(&format!("loaded {loaded} ({connected} hosts connected)"));
        Ok(())
    }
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
         re-apply them by hand, after --discard-authored deletes the saved copy",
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

/// The [`CommandError::Cancelled`] for a load stopped while waiting for TeReGen.
fn load_cancelled(update: &UpdateID, e: LoadCancelled) -> CommandError {
    CommandError::Cancelled(format!("loading {update}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testkit::teregen::{document_json, mount_document, mount_schema};
    use crate::commands::testkit::{empty_session, matches, session_with_hosts};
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
    async fn unloadable_template_reports_error() {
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
    async fn a_rejected_id_reports_the_server_reason_sanitized() {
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
    async fn a_cancel_during_the_generating_wait_is_cancelled() {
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
    async fn a_real_failure_outranks_a_coinciding_cancel() {
        let (_session, out) = load_cancelled_against(500).await;

        let err = out.unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("could not load")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn kernel_load_registers_and_activates() {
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

    #[tokio::test]
    async fn short_rrid_load_prints_the_canonical_key() {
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
    async fn short_rrid_failure_names_the_canonical_id() {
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
    async fn load_over_a_prior_active_template_activates_the_new_one() {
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
    async fn failed_load_keeps_the_prior_active_template() {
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
    async fn reload_of_a_dirty_template_is_refused_before_any_load() {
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
    async fn discard_authored_lets_a_dirty_template_reload() {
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
    async fn reload_of_a_clean_template_is_not_refused() {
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
    async fn a_dirty_sibling_does_not_block_loading_another_template() {
        let (mut session, _tmp, _teregen) =
            dirty_session_with_no_document("SUSE:Maintenance:1:1").await;

        let args = matches(&LoadTemplate, &["-k", "SUSE:Maintenance:2:2"]);
        let err = LoadTemplate.call(&mut session, &args).await.unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("no document yet")),
            "{err:?}"
        );
    }

    /// Reloading an RRID starts a fresh generation: the retained removed-host
    /// logs of the earlier load are dropped with it, not resurfaced as
    /// detached for the new live group.
    #[tokio::test]
    async fn reload_drops_retained_logs() {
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
    async fn a_load_with_a_publisher_hands_it_the_registered_entry() {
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
        async fn edits_outlive_the_session_and_restore_dirty_for_commit() {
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
        async fn a_changed_server_copy_refuses_the_restore_and_names_the_sections() {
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
            assert!(document(&second).verdict.is_none());
            assert_eq!(second.document_dirty(RRID), Some(true));
            assert!(saved_file(tmp.path()).is_file());
        }

        #[tokio::test]
        async fn discard_deletes_the_copy_and_loads_clean() {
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
        async fn a_pending_copy_refuses_a_plain_reload_and_commit() {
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
        fn restore_and_discard_cannot_be_combined() {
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
        async fn a_failed_reload_keeps_the_loaded_report_saving() {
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
        async fn a_copy_a_live_session_owns_is_named_and_not_offered() {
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
        async fn a_restore_over_an_unparseable_copy_fails_and_changes_nothing() {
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
        async fn a_restore_of_a_document_no_report_can_drive_fails_and_changes_nothing() {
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
}
