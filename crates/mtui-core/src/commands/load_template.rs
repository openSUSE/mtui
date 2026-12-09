//! The `load_template` command.

use async_trait::async_trait;
use clap::{Arg, ArgAction, ArgGroup, ArgMatches};
use mtui_testreport::{LoadCancelled, UpdateKind};
use mtui_types::UpdateID;

use crate::command::{Command, Scope};
use crate::commands::support::document_edits_guard;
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
                     holds edits that were never committed",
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
        document_edits_guard(
            session,
            &update.to_string(),
            args.get_flag("discard_authored"),
        )?;

        // Autoconnect is always *requested*; the update kind decides whether a
        // connect actually happens.
        let (loaded, reason) = session
            .load_update_reported(&update, true, kind, force_continue)
            .await
            .map_err(|e| match e {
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
}
