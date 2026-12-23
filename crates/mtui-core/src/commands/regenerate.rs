//! The `regenerate` command — regenerate the loaded update's template.

use async_trait::async_trait;
use clap::{Arg, ArgAction, ArgMatches};
use mtui_datasources::TeReGenError;
use mtui_datasources::teregen::{DocumentFetch, RegenRequest, TeregenV2, TeregenV2Error};
use mtui_testreport::UpdateKind;
use mtui_types::report_document::ReportDocument;
use mtui_types::{UpdateID, Workflow};
use serde_json::Value;
use tracing::info;

use crate::command::{Command, Scope};
use crate::commands::apicall::teregen_client;
use crate::commands::load_template::load_closed;
use crate::commands::support::{
    discard_saved_copy, document_edits_guard, note_minimal_report, one_line,
    reload_update_left_guard, require_update, template_completion,
};
use crate::error::{CommandError, CommandResult};
use crate::session::{LoadStopped, Session};
use crate::template_scope::canonical_template_name;

/// Regenerates a test-report template via the TeReGen API.
///
/// Enqueues `POST /reports/{id}/regenerate` and, by default, waits for the Minion
/// job. `--force` overwrites an existing but unedited template,
/// `--ignore-inconsistent` regenerates despite inconsistent metadata, `--no-wait`
/// enqueues and returns.
///
/// The optional `RRID` positional is regenerated *without* being loaded first
/// (a missing SLFO template cannot be loaded, and TeReGen is what creates it);
/// omitted, the one loaded template is used, or with several loaded the
/// active one in the REPL, while a headless call must name it with `-T`.
///
/// After a successful wait the new template is loaded in place via
/// [`Session::load_update`] without autoconnect. The kind is inferred from the
/// loaded report when one exists; for a standalone RRID it is
/// [`UpdateKind::Auto`], or [`UpdateKind::Kernel`] with `-k/--kernel`. The
/// regenerated RRID then becomes the active template unconditionally,
/// announced in the output when it moves the pointer.
///
/// Unless `--force-reload` is passed, a reload of a template is refused before
/// any request while an update this session applied, or packages its `prepare`
/// ran for, are still not rolled back on one of its hosts; `--no-wait` never
/// reloads.
///
/// It names its own target and never fans out ([`Scope::Single`]).
pub struct Regenerate;

#[async_trait]
impl Command for Regenerate {
    fn name(&self) -> &'static str {
        "regenerate"
    }

    fn about(&self) -> Option<&'static str> {
        Some(
            "Regenerates a test-report template via the TeReGen API \
             (a given RRID need not be loaded first).",
        )
    }

    fn scope(&self) -> Scope {
        Scope::Single
    }

    /// Without an RRID it acts on the resolved template, which must be named
    /// headlessly while several are loaded.
    fn invocation_scope(&self, args: &ArgMatches) -> Result<Scope, CommandError> {
        Ok(if args.contains_id("rrid") {
            Scope::Single
        } else {
            Scope::Explicit
        })
    }

    fn requires_canonical_session(&self, _argv: &[String]) -> bool {
        true
    }

    /// The regenerated RRID always becomes active unconditionally — not only a
    /// standalone one — so `call` announces the move when it changes the
    /// pointer.
    fn repoints_active(&self) -> bool {
        true
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        cmd.arg(
            Arg::new("force")
                .long("force")
                .action(ArgAction::SetTrue)
                .help("overwrite an existing (but unedited) template"),
        )
        .arg(
            Arg::new("ignore_inconsistent")
                .long("ignore-inconsistent")
                .action(ArgAction::SetTrue)
                .help("regenerate despite inconsistent metadata (e.g. arch mismatch)"),
        )
        .arg(
            Arg::new("no_wait")
                .long("no-wait")
                .action(ArgAction::SetTrue)
                .help("enqueue the job and return without waiting or reloading"),
        )
        .arg(
            Arg::new("kernel")
                .short('k')
                .long("kernel")
                .action(ArgAction::SetTrue)
                .help("load the standalone RRID as a kernel update (default: auto)"),
        )
        .arg(
            Arg::new("discard_authored")
                .long("discard-authored")
                .action(ArgAction::SetTrue)
                .help(
                    "override mtui's own guards against regenerating a document that already \
                     carries tester content (verdict, testers, issue answers, install/regression \
                     results), loaded or on the server, or holds edits that were never \
                     committed; without it the REPL asks before discarding such content and \
                     MCP refuses; teregen itself still refuses on a verdict, testers or \
                     tester-filed issues (new_issues)",
                ),
        )
        .arg(
            Arg::new("force_reload")
                .long("force-reload")
                .action(ArgAction::SetTrue)
                .help(
                    "reload a loaded template even though an update this session applied, or \
                     packages its prepare ran for, were not rolled back on one of its hosts",
                ),
        )
        .arg(Arg::new("rrid").value_name("RRID").help(
            "template to regenerate even if not loaded (default: the only loaded \
                     template; with several loaded, the active one in the REPL, while over MCP \
                     `template` must name it)",
        ))
    }

    fn complete(&self, session: &Session, text: &str, _line: &str) -> Vec<String> {
        let mut out: Vec<String> = [
            "--force",
            "--ignore-inconsistent",
            "--no-wait",
            "-k",
            "--discard-authored",
            "--force-reload",
        ]
        .iter()
        .filter(|f| f.starts_with(text))
        .map(|s| (*s).to_owned())
        .collect();
        out.extend(template_completion(session, text));
        out
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        let force = args.get_flag("force");
        let ignore_inconsistent = args.get_flag("ignore_inconsistent");
        let no_wait = args.get_flag("no_wait");
        let kernel = args.get_flag("kernel");
        let discard_authored = args.get_flag("discard_authored");

        // Only the fallback goes through the "load first" guard; an explicit
        // RRID breaks the load/regenerate catch-22.
        // Parsed before it names any path under the template directory.
        let rrid_str = match args.get_one::<String>("rrid") {
            Some(rrid) => UpdateID::parse(&canonical_template_name(rrid))
                .map_err(|e| {
                    CommandError::Other(format!("invalid RRID {:?}: {e}", one_line(rrid, Some(80))))
                })?
                .to_string(),
            None => require_update(session)?.to_string(),
        };

        // Registry-wide: also covers a loaded-but-inactive RRID, and the edits
        // `has_tester_content` misses (`testing.openqa`-only authoring). Local
        // only, so it runs before the gate's server read.
        document_edits_guard(session, &rrid_str, discard_authored)?;
        saved_edits_gate(session, &rrid_str, discard_authored)?;
        if !no_wait {
            reload_update_left_guard(
                session,
                "regenerate",
                &rrid_str,
                "force_reload",
                args.get_flag("force_reload"),
            )?;
        }

        tester_content_gate(session, &rrid_str, discard_authored).await?;

        let teregen = teregen_client(session)?;

        if no_wait {
            let result = teregen
                .regenerate(&rrid_str, force, ignore_inconsistent)
                .await;
            report_enqueue(
                session,
                &rrid_str,
                result.as_ref(),
                force,
                ignore_inconsistent,
            );
            if discard_authored && matches!(result, Some(RegenRequest::Enqueued { .. })) {
                discard_saved_edits(session, &rrid_str).await;
            }
            return Ok(());
        }

        // REPL-only, like the fan-out spinner; a no-op off a TTY / over MCP.
        let spin = session
            .is_repl
            .then(|| mtui_hosts::spinner(format!("Regenerating {rrid_str}")));
        // Cooperative-cancel hook off the session seam, so a Ctrl-C or an MCP
        // `job_cancel` abandons the wait at its next step, not the next poll.
        // The spinner's own stop flag stays in the predicate: the display layer
        // sets it and a cancel never does, so neither covers for the other.
        let cancel = session.cancel_token();
        let should_stop = || {
            cancel.is_cancelled()
                || spin
                    .as_ref()
                    .is_some_and(mtui_hosts::SpinnerGuard::is_stopped)
        };
        let outcome = teregen
            .regenerate_and_wait(&rrid_str, force, ignore_inconsistent, should_stop)
            .await;
        drop(spin);

        if outcome.unreachable {
            session.display.println(&format!(
                "Regeneration request for {rrid_str} failed (TeReGen unreachable)"
            ));
            return Ok(());
        }
        if let Some(error) = &outcome.error {
            print_refusal(session, error, force, ignore_inconsistent);
            return Ok(());
        }
        if let Some(failed) = &outcome.failed {
            print_failure(session, &rrid_str, failed);
            return Ok(());
        }
        if !outcome.ok {
            let state = one_line(outcome.state.as_deref().unwrap_or("unknown"), Some(500));
            let mut msg = format!("Regeneration of {rrid_str} did not finish (state: {state})");
            if let Some(err) = &outcome.minion_error {
                msg.push_str(&format!(": {}", one_line(err, Some(500))));
            }
            session.display.println(&msg);
            return Ok(());
        }

        session
            .display
            .println(&format!("Template for {rrid_str} regenerated — reloading"));
        let previously_active = session.templates.active_rrid().map(str::to_owned);
        if discard_authored {
            discard_saved_edits(session, &rrid_str).await;
        }
        reload(session, &rrid_str, kernel).await?;
        // `repoints_active` leaves the reloaded RRID active unconditionally, so
        // announce it whenever that actually moved the pointer away from what
        // was active before — the reload's own output otherwise gives no hint.
        if session.templates.active_rrid() == Some(rrid_str.as_str())
            && previously_active.as_deref() != Some(rrid_str.as_str())
        {
            session
                .display
                .println(&format!("{rrid_str} is now the active template"));
        }
        Ok(())
    }
}

/// Refuses, unless `discard_authored`, to regenerate `rrid` while uncommitted
/// edits an earlier run saved for it are on disk: the reload deletes the
/// report's working directory with them.
fn saved_edits_gate(
    session: &Session,
    rrid: &str,
    discard_authored: bool,
) -> Result<(), CommandError> {
    let saved = mtui_testreport::uncommitted::file_in(&session.config.template_dir.join(rrid));
    if discard_authored || !saved.is_file() {
        return Ok(());
    }
    Err(CommandError::Other(format!(
        "{rrid} has uncommitted edits saved in {}; load_template reports and restores them, \
         or pass --discard-authored to regenerate anyway and delete them",
        saved.display()
    )))
}

/// Empties `trdir` except for the saved copy and its lock file, which another
/// running mtui owns.
async fn keep_only_the_held_copy(trdir: &std::path::Path) {
    let keep = [
        mtui_testreport::uncommitted::FILE_NAME,
        mtui_testreport::uncommitted::LOCK_NAME,
    ];
    let Ok(mut entries) = tokio::fs::read_dir(trdir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        if keep.iter().any(|k| entry.file_name() == *k) {
            continue;
        }
        let path = entry.path();
        let removed = match entry.file_type().await {
            Ok(t) if t.is_dir() => tokio::fs::remove_dir_all(&path).await,
            _ => tokio::fs::remove_file(&path).await,
        };
        if let Err(e) = removed {
            info!(
                "Could not remove stale {}: {e} (continuing)",
                path.display()
            );
        }
    }
}

/// Deletes `rrid`'s saved uncommitted edits once a regeneration was
/// enqueued (`--no-wait`) or finished (before the reload): through the loaded
/// report, which may hold the copy's lock, or else from disk. A copy another
/// running mtui owns is left alone; that, and a failed delete, are printed.
async fn discard_saved_edits(session: &mut Session, rrid: &str) {
    let dir = session.config.template_dir.join(rrid);
    let outcome = match discard_saved_copy(session, rrid).await {
        Some((_, outcome)) => outcome,
        None => {
            let dir = dir.clone();
            tokio::task::spawn_blocking(move || mtui_testreport::uncommitted::discard_at(&dir))
                .await
                .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()))
        }
    };
    match outcome {
        Ok(mtui_testreport::Discarded::Held) => session.display.println(&format!(
            "warning: the uncommitted edits in {} belong to another running mtui and were \
             not deleted",
            mtui_testreport::uncommitted::file_in(&dir).display()
        )),
        Ok(_) => {}
        Err(e) => session.display.println(&format!("warning: {e}")),
    }
}

/// Stops `regenerate` from wiping tester-authored content unless the operator
/// accepts the loss: the loaded document is checked first, then the server's
/// copy (an anonymous `GET`, so a report that is not loaded is covered too).
/// Content found is a `[y/N]` question in the REPL with a prompter and a
/// refusal anywhere else, as in `approve`'s hash gate.
///
/// `404`/`409` mean there is nothing to lose. Any other failure to read the
/// server's copy refuses: an unchecked document must not pass as clean.
/// `discard_authored` skips the check, and the `GET` with it.
async fn tester_content_gate(
    session: &mut Session,
    rrid: &str,
    discard_authored: bool,
) -> Result<(), CommandError> {
    if discard_authored {
        return Ok(());
    }
    let local = session
        .metadata()
        .rrid()
        .is_some_and(|r| r.to_string() == rrid)
        && session
            .metadata()
            .base()
            .document
            .as_ref()
            .is_some_and(ReportDocument::has_tester_content);
    if !local {
        let http = session
            .http_client()
            .map_err(|e| CommandError::Other(format!("could not build TeReGen client: {e}")))?;
        let client = TeregenV2::with_client(http, &session.config.teregen_api_v2);
        if !server_has_tester_content(&client, rrid).await? {
            return Ok(());
        }
    }

    let (place, advice) = if local {
        ("loaded document", "run `commit` first, or pass")
    } else {
        ("document on the server", "pass")
    };
    if session.is_repl
        && let Some(prompter) = session.prompter()
    {
        let confirmed = prompter
            .confirm(
                &format!(
                    "{rrid}'s {place} carries tester-authored content; regenerate and discard \
                     it? [y/N]: "
                ),
                false,
            )
            .await;
        return if confirmed {
            Ok(())
        } else {
            Err(CommandError::Other(format!(
                "not regenerating {rrid}: its {place} carries tester-authored content"
            )))
        };
    }
    Err(CommandError::Other(format!(
        "{rrid}'s {place} already carries tester-authored content (a verdict, testers, issue \
         answers, or install/regression results); {advice} --discard-authored to regenerate \
         anyway — teregen itself still refuses on a verdict, testers or tester-filed issues"
    )))
}

async fn server_has_tester_content(client: &TeregenV2, rrid: &str) -> Result<bool, CommandError> {
    match client.fetch_document(rrid, None).await {
        Ok(DocumentFetch::Fresh { document, .. }) => Ok(document.has_tester_content()),
        Ok(DocumentFetch::NotModified) | Err(TeregenV2Error::NotFound | TeregenV2Error::Stale) => {
            Ok(false)
        }
        Err(e) => Err(CommandError::Other(format!(
            "cannot check {rrid}'s document on the server for tester-authored content: {e}; \
             pass --discard-authored to regenerate anyway"
        ))),
    }
}

/// Drops any stale local checkout (`template_dir/<rrid>`, best-effort) and loads
/// the freshly built template **without** autoconnect — no live-host grab on a
/// regen-reload. The kind comes from a loaded report whose RRID matches `rrid`
/// ([`Workflow::Kernel`] → [`UpdateKind::Kernel`], else [`UpdateKind::Auto`]),
/// falling back to `kernel_hint` for a standalone RRID with no workflow to read.
/// A cancel while the reload waits for TeReGen is [`CommandError::Cancelled`].
async fn reload(session: &mut Session, rrid: &str, kernel_hint: bool) -> CommandResult {
    let loaded_matches = session
        .metadata()
        .rrid()
        .is_some_and(|r| r.to_string() == rrid);
    let kind = if loaded_matches {
        match session.metadata().workflow() {
            Workflow::Kernel => UpdateKind::Kernel,
            _ => UpdateKind::Auto,
        }
    } else if kernel_hint {
        UpdateKind::Kernel
    } else {
        UpdateKind::Auto
    };

    // Drop the stale checkout so the reload re-checks-out the new build, but
    // never a saved copy another running mtui owns, nor its lock.
    let trdir = session.config.template_dir.join(rrid);
    let held = {
        let trdir = trdir.clone();
        tokio::task::spawn_blocking(move || mtui_testreport::uncommitted::held_by_other(&trdir))
            .await
            .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()))
    };
    if trdir.exists() && held {
        keep_only_the_held_copy(&trdir).await;
    } else if trdir.exists() {
        match tokio::fs::remove_dir_all(&trdir).await {
            Ok(()) => info!("Removed stale checked out template {}", trdir.display()),
            Err(e) => info!(
                "Could not remove stale template {}: {e} (continuing)",
                trdir.display()
            ),
        }
    }

    // Skip the reload rather than abort the whole command on an unparseable RRID.
    let update = match UpdateID::parse(rrid) {
        Ok(u) => u,
        Err(e) => {
            info!("Skipping reload of {rrid}: could not parse RRID: {e}");
            return Ok(());
        }
    };

    // `false`: reloading a template TeReGen just regenerated, not one it refused.
    match session.load_update(&update, false, kind, false).await {
        Ok(loaded) => {
            // An empty id is a failed load: the session keeps the copy loaded before.
            if !loaded.is_empty() {
                note_minimal_report(session);
            }
            Ok(())
        }
        Err(stopped @ (LoadStopped::Cancelled(_) | LoadStopped::Connecting(_))) => Err(
            CommandError::Cancelled(format!("regenerated {rrid}, but reloading it: {stopped}")),
        ),
        Err(LoadStopped::Closed(rrid)) => Err(load_closed(session, rrid)),
        Err(LoadStopped::Busy(rrid)) => {
            session.display.println(&format!(
                "regenerated {rrid}, but another call holds it, so the session keeps the copy \
                 loaded before; load it again with load_template once that call ends"
            ));
            Err(CommandError::TemplateBusy(rrid))
        }
    }
}

/// Reports the `--no-wait` enqueue outcome.
fn report_enqueue(
    session: &mut Session,
    rrid: &str,
    result: Option<&RegenRequest>,
    force: bool,
    ignore_inconsistent: bool,
) {
    let job = match result {
        None => {
            session.display.println(&format!(
                "Regeneration request for {rrid} failed (TeReGen unreachable)"
            ));
            return;
        }
        Some(RegenRequest::Refused(error)) => {
            print_refusal(session, error, force, ignore_inconsistent);
            return;
        }
        Some(RegenRequest::Failed { status, error }) => {
            let failed = TeReGenError::Status {
                status: *status,
                error: error.clone(),
            };
            print_failure(session, rrid, &failed.to_string());
            return;
        }
        Some(RegenRequest::Enqueued { job }) => job,
        Some(_) => {
            session.display.println(&format!(
                "Regeneration request for {rrid}: TeReGen's reply is not one this mtui understands"
            ));
            return;
        }
    };
    let id = match job {
        Some(Value::Number(id)) => Some(id.to_string()),
        Some(Value::String(id)) if is_job_id(id) => Some(id.clone()),
        Some(
            Value::String(_) | Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_),
        )
        | None => None,
    };
    let line = match id {
        Some(id) => format!("Regeneration job {id} enqueued for {rrid}"),
        None => format!("Regeneration job enqueued for {rrid} (TeReGen named no job id)"),
    };
    session.display.println(&line);
    session
        .display
        .println("Not waiting (--no-wait); reload the template once it is built.");
}

/// A string job id worth printing: 1 to 100 characters of `[A-Za-z0-9._:-]`.
/// Anything else, whitespace included, could forge a line of output.
fn is_job_id(id: &str) -> bool {
    (1..=100).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
}

/// A 409: TeReGen's own refusal, which a flag may lift.
fn print_refusal(session: &mut Session, error: &str, force: bool, ignore_inconsistent: bool) {
    session.display.println(&format!(
        "Regeneration refused: {}",
        one_line(error, Some(500))
    ));
    println_retry_hint(session, force, ignore_inconsistent);
}

/// Any other error status: the request failed, and no flag lifts that.
fn print_failure(session: &mut Session, rrid: &str, failed: &str) {
    session.display.println(&format!(
        "Regeneration request for {rrid} failed: {}",
        one_line(failed, Some(500))
    ));
}

/// Suggests the flags that might lift a refusal, skipping ones already set.
fn println_retry_hint(session: &mut Session, force: bool, ignore_inconsistent: bool) {
    let mut flags = Vec::new();
    if !force {
        flags.push("--force");
    }
    if !ignore_inconsistent {
        flags.push("--ignore-inconsistent");
    }
    if !flags.is_empty() {
        session.display.println(&format!(
            "Retry with {} if appropriate.",
            flags.join(" and/or ")
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testkit::{empty_session, fake_report, matches, session_with_hosts};
    use crate::error::CommandError;
    use mtui_config::Config;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn name_and_single_scope() {
        assert_eq!(Regenerate.name(), "regenerate");
        // It names its own target, so it must never fan out across siblings.
        assert_eq!(Regenerate.scope(), Scope::Single);
    }

    /// Headless with two templates loaded, naming no RRID resolves to nothing
    /// and the run refuses before any request, naming both; `-T`, a
    /// positional RRID, the REPL and a single template resolve as before.
    #[tokio::test]
    async fn several_loaded_headless_needs_a_named_target() {
        use crate::command::{ResolvedTemplates, resolve_command_templates};
        const A: &str = "SUSE:Maintenance:1:1";
        const B: &str = "SUSE:Maintenance:2:2";
        let resolve = |session: &Session, argv: &[&str]| {
            let argv: Vec<String> = argv.iter().map(|a| (*a).to_owned()).collect();
            resolve_command_templates(&Regenerate, session, &argv)
        };
        let loaded = |rrid: &str| ResolvedTemplates::Loaded(vec![rrid.to_owned()]);
        let (mut session, _buf) = session_with_hosts(A, &["h1"], "ok");
        session.is_repl = false;
        assert_eq!(resolve(&session, &[]), loaded(A));

        session.templates.add(fake_report(B, &["h2"], "ok"));
        assert_eq!(session.templates.active_rrid(), Some(A));
        assert_eq!(resolve(&session, &[]), ResolvedTemplates::Unresolved);
        assert_eq!(resolve(&session, &["-T", B]), loaded(B));
        assert_eq!(resolve(&session, &[B]), loaded(A));

        let args = crate::engine::command_parser(&Regenerate)
            .try_get_matches_from(Vec::<String>::new())
            .expect("parses");
        let err = Regenerate.run(&mut session, &args).await.unwrap_err();
        assert!(
            matches!(&err, CommandError::AmbiguousTemplate { loaded, .. } if loaded == &[A, B]),
            "{err:?}"
        );
        assert_eq!(
            err.to_string(),
            format!("more than one template is loaded ({A}, {B}); pass template=<RRID>")
        );

        session.is_repl = true;
        assert_eq!(resolve(&session, &[]), loaded(A));
    }

    #[test]
    fn completion_offers_flags() {
        let (session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let mut out = Regenerate.complete(&session, "--", "");
        out.retain(|c| c.starts_with("--"));
        assert!(out.contains(&"--force".to_owned()));
        assert!(out.contains(&"--no-wait".to_owned()));
        assert!(out.contains(&"--force-reload".to_owned()));
    }

    #[tokio::test]
    async fn errors_when_no_report_loaded() {
        let (mut session, _buf) = empty_session();
        let args = matches(&Regenerate, &[]);
        let err = Regenerate.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(_)));
    }

    fn config_for(server: &MockServer) -> Config {
        let mut c = Config::default();
        c.teregen_api = server.uri();
        c.teregen_api_v2 = server.uri();
        c
    }

    #[tokio::test]
    async fn no_wait_reports_enqueued_job() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/reports/SUSE:Maintenance:1:1/regenerate"))
            .respond_with(ResponseTemplate::new(202).set_body_json(serde_json::json!({"job": 77})))
            .mount(&server)
            .await;

        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        session.config = config_for(&server);
        let args = matches(&Regenerate, &["--no-wait"]);
        Regenerate.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("Regeneration job 77 enqueued"), "{out}");
        assert!(out.contains("Not waiting"), "{out}");
    }

    #[tokio::test]
    async fn no_wait_reports_refusal_with_retry_hint() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/reports/SUSE:Maintenance:1:1/regenerate"))
            .respond_with(
                ResponseTemplate::new(409)
                    .set_body_json(serde_json::json!({"error": "template exists"})),
            )
            .mount(&server)
            .await;

        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        session.config = config_for(&server);
        let args = matches(&Regenerate, &["--no-wait"]);
        Regenerate.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(
            out.contains("Regeneration refused: template exists"),
            "{out}"
        );
        assert!(out.contains("--force"), "{out}");
    }

    /// The output of `regenerate` against a server answering `response` to the
    /// POST, with `flags` (the waiting path when none says `--no-wait`).
    async fn regenerate_output(response: ResponseTemplate, flags: &[&str]) -> String {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/reports/SUSE:Maintenance:1:1/regenerate"))
            .respond_with(response)
            .expect(1)
            .mount(&server)
            .await;
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        session.config = config_for(&server);
        Regenerate
            .call(&mut session, &matches(&Regenerate, flags))
            .await
            .unwrap();
        buf.contents()
    }

    /// A 409 is TeReGen refusing: say so and offer the flags that may lift it,
    /// whether or not the command waits.
    #[tokio::test]
    async fn a_409_is_a_refusal_with_a_retry_hint_on_both_paths() {
        for flags in [&["--no-wait"][..], &[]] {
            let out = regenerate_output(
                ResponseTemplate::new(409)
                    .set_body_json(serde_json::json!({"error": "ed\u{1b}[2Ki\u{9b}31mted"})),
                flags,
            )
            .await;
            assert!(
                out.contains("Regeneration refused: edited"),
                "{flags:?}: {out:?}"
            );
            assert!(out.contains("Retry with --force"), "{flags:?}: {out}");
        }
    }

    /// TeReGen's refusal text stays on the refusal line. Mutation caught: a
    /// newline in it forging a second line.
    #[tokio::test]
    async fn a_refusal_reason_is_one_line() {
        let out = regenerate_output(
            ResponseTemplate::new(409)
                .set_body_json(serde_json::json!({"error": "edited\nRetry with nothing"})),
            &["--no-wait"],
        )
        .await;
        assert!(
            out.contains("Regeneration refused: edited Retry with nothing\n"),
            "{out:?}"
        );
    }

    /// TeReGen's failure text stays on the failure line. Mutation caught: a
    /// newline in it forging a second line.
    #[tokio::test]
    async fn a_failure_reason_is_one_line() {
        let out = regenerate_output(
            ResponseTemplate::new(500)
                .set_body_json(serde_json::json!({"error": "db\nRegeneration refused: forged"})),
            &["--no-wait"],
        )
        .await;
        assert!(
            out.contains(
                "Regeneration request for SUSE:Maintenance:1:1 failed: TeReGen answered \
                 500 Internal Server Error: db Regeneration refused: forged"
            ),
            "{out:?}"
        );
    }

    /// A 500 or a validator's 400 is a failed request: no flag lifts it, so no
    /// retry hint, and TeReGen's reason (sanitized) is named.
    #[tokio::test]
    async fn an_error_status_is_a_failed_request_without_a_retry_hint() {
        for flags in [&["--no-wait"][..], &[]] {
            let out = regenerate_output(
                ResponseTemplate::new(500)
                    .set_body_json(serde_json::json!({"error": "db \u{1b}[31mdown"})),
                flags,
            )
            .await;
            assert!(
                out.contains(
                    "Regeneration request for SUSE:Maintenance:1:1 failed: TeReGen answered \
                     500 Internal Server Error: db down"
                ),
                "{flags:?}: {out}"
            );
            assert!(!out.contains('\u{1b}'), "{flags:?}: {out:?}");
            assert!(!out.contains("refused"), "{flags:?}: {out}");
            assert!(!out.contains("--force"), "{flags:?}: {out}");

            let out = regenerate_output(
                ResponseTemplate::new(400).set_body_json(serde_json::json!({
                    "errors": [{"message": "Missing property.", "path": "/x"}], "status": 400
                })),
                flags,
            )
            .await;
            assert!(
                out.contains("400 Bad Request: Missing property."),
                "{flags:?}: {out}"
            );
            assert!(!out.contains("--force"), "{flags:?}: {out}");
        }
    }

    #[tokio::test]
    async fn a_202_without_a_body_is_enqueued() {
        let out = regenerate_output(ResponseTemplate::new(202), &["--no-wait"]).await;
        assert!(
            out.contains(
                "Regeneration job enqueued for SUSE:Maintenance:1:1 (TeReGen named no job id)"
            ),
            "{out}"
        );
    }

    /// A job id is shown as TeReGen gave it, a string unquoted; a string with
    /// any other character, or longer than 100, and a non-id value are no id.
    #[tokio::test]
    async fn an_enqueued_job_id_is_shown_only_when_it_is_one() {
        let none = "Regeneration job enqueued for SUSE:Maintenance:1:1 (TeReGen named no job id)";
        let longest = "a".repeat(100);
        let shown = format!("Regeneration job {longest} enqueued");
        for (job, want) in [
            (serde_json::json!(42), "Regeneration job 42 enqueued"),
            (
                serde_json::json!("Job-7.a:b_c"),
                "Regeneration job Job-7.a:b_c enqueued",
            ),
            (serde_json::json!(longest), shown.as_str()),
            (serde_json::json!("a".repeat(101)), none),
            (serde_json::json!(""), none),
            (serde_json::json!("7\nRegeneration refused: forged"), none),
            (serde_json::json!("7\tx"), none),
            (serde_json::json!("7 x"), none),
            (serde_json::json!("j\u{1b}[31m-7"), none),
            (serde_json::json!({"id": 1}), none),
        ] {
            let out = regenerate_output(
                ResponseTemplate::new(202).set_body_json(serde_json::json!({"job": job})),
                &["--no-wait"],
            )
            .await;
            assert!(out.contains(want), "{job}: {out:?}");
        }
    }

    /// Mounts the success mocks (regenerate → 202, status → finished) on `server`.
    async fn mount_success(server: &MockServer, rrid: &str) {
        Mock::given(method("POST"))
            .and(path(format!("/reports/{rrid}/regenerate")))
            .respond_with(ResponseTemplate::new(202).set_body_json(serde_json::json!({"job": 5})))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/reports/{rrid}/status")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"minion_state": "finished"})),
            )
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn success_reloads_and_drops_stale_checkout() {
        let rrid = "SUSE:Maintenance:1:1";
        let server = MockServer::start().await;
        mount_success(&server, rrid).await;

        let (mut session, buf) = session_with_hosts(rrid, &["h1"], "ok");
        let tmp = tempfile::tempdir().unwrap();
        // Seed a stale checkout with a marker file; the reload must remove it.
        let trdir = tmp.path().join(rrid);
        std::fs::create_dir_all(&trdir).unwrap();
        let marker = trdir.join("stale-marker");
        std::fs::write(&marker, "old\n").unwrap();

        session.config = config_for(&server);
        session.config.template_dir = tmp.path().to_path_buf();

        let args = matches(&Regenerate, &[]);
        Regenerate.call(&mut session, &args).await.unwrap();

        let out = buf.contents();
        assert!(out.contains("regenerated — reloading"), "{out}");
        assert!(!marker.exists(), "stale checkout should have been removed");
        assert!(
            !trdir.exists(),
            "stale checkout dir should have been removed"
        );
        assert!(
            !out.contains("is now the active template"),
            "regenerating the already-active template must not announce a move: {out}"
        );
    }

    /// A cancel that lands while the reload waits for TeReGen's document is
    /// `Cancelled`, naming the regeneration that did complete.
    #[tokio::test]
    async fn a_cancel_during_the_reload_is_cancelled() {
        let rrid = "SUSE:Maintenance:1:1";
        let server = MockServer::start().await;
        mount_success(&server, rrid).await;
        Mock::given(method("GET"))
            .and(path(format!("/reports/{rrid}")))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;

        let (mut session, _buf) = session_with_hosts(rrid, &["h1"], "ok");
        let tmp = tempfile::tempdir().unwrap();
        session.config = config_for(&server);
        session.config.template_dir = tmp.path().to_path_buf();
        session.cancel_token().cancel();

        let args = matches(&Regenerate, &["--discard-authored"]);
        let err = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            Regenerate.call(&mut session, &args),
        )
        .await
        .expect("the reload must observe the cancel")
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "cancelled: regenerated {rrid}, but reloading it: stopped waiting for \
                 TeReGen's document; nothing was loaded"
            )
        );
    }

    /// A reload the closing session refuses is the cancel's when a cancel
    /// stopped the call, and a failure when only the session closed.
    #[tokio::test]
    async fn a_refused_reload_is_cancelled_only_after_a_cancel() {
        let rrid = "SUSE:Maintenance:1:1";
        for cancels in [true, false] {
            let server = MockServer::start().await;
            mount_success(&server, rrid).await;
            crate::commands::testkit::teregen::mount_document(
                &server,
                rrid,
                &crate::commands::testkit::teregen::document_json(rrid, "maintenance"),
            )
            .await;
            crate::commands::testkit::teregen::mount_schema(&server).await;
            let (mut session, _buf) = session_with_hosts(rrid, &["h1"], "ok");
            let tmp = tempfile::tempdir().unwrap();
            session.config = config_for(&server);
            session.config.template_dir = tmp.path().to_path_buf();
            let cancel = session.cancel_token();
            session.set_load_publisher(std::sync::Arc::new(
                crate::commands::testkit::TestPublisher {
                    cancel: cancels.then_some(cancel),
                    ..Default::default()
                },
            ));

            let args = matches(&Regenerate, &["--discard-authored"]);
            let err = Regenerate.call(&mut session, &args).await.unwrap_err();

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

    #[tokio::test]
    async fn success_reload_does_not_autoconnect() {
        let rrid = "SUSE:Maintenance:2:2";
        let server = MockServer::start().await;
        mount_success(&server, rrid).await;

        let (mut session, _buf) = session_with_hosts(rrid, &["h1"], "ok");
        session.metadata_mut().base_mut().workflow = Workflow::Kernel;
        let tmp = tempfile::tempdir().unwrap();
        session.config = config_for(&server);
        session.config.template_dir = tmp.path().to_path_buf();

        let before = session.targets().len();
        let args = matches(&Regenerate, &[]);
        Regenerate.call(&mut session, &args).await.unwrap();

        // autoconnect=false: the regen-reload grabs no additional pool hosts.
        assert_eq!(session.targets().len(), before);
    }

    /// `rrid` loaded with `h1`, on which this session's update is (`applied`)
    /// or is not left, and a teregen that regenerates it and serves it clean.
    async fn regenerate_over_h1(
        rrid: &str,
        applied: bool,
    ) -> (
        Session,
        crate::commands::testkit::Buffer,
        tempfile::TempDir,
        MockServer,
    ) {
        use crate::commands::testkit::teregen;
        let server = MockServer::start().await;
        mount_success(&server, rrid).await;
        teregen::mount_document(&server, rrid, &teregen::document_json(rrid, "maintenance")).await;
        teregen::mount_schema(&server).await;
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
        session.config = config_for(&server);
        session.config.template_dir = tmp.path().to_path_buf();
        (session, buf, tmp, server)
    }

    #[tokio::test]
    async fn an_update_left_applied_refuses_before_any_request() {
        let rrid = "SUSE:Maintenance:1:1";
        let (mut session, buf, _tmp, server) = regenerate_over_h1(rrid, true).await;

        let args = matches(&Regenerate, &[]);
        let err = Regenerate.call(&mut session, &args).await.unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "regenerate refused, {rrid} was not reloaded: this session's update or \
                 `prepare` is still on h1; run `downgrade` there first (`uninstall` also \
                 settles packages only `prepare` ran for), or pass --force-reload \
                 (force_reload=true over MCP) to reload anyway"
            )
        );
        assert_eq!(
            buf.contents(),
            format!("h1: {rrid} applied (pkg-a) and not rolled back\n")
        );
        assert!(server.received_requests().await.unwrap().is_empty());
        assert!(session.targets().contains("h1"));
    }

    #[tokio::test]
    async fn force_reload_regenerates_over_an_update_left_applied() {
        let rrid = "SUSE:Maintenance:1:1";
        let (mut session, buf, _tmp, _server) = regenerate_over_h1(rrid, true).await;

        let args = matches(&Regenerate, &["--force-reload"]);
        Regenerate.call(&mut session, &args).await.unwrap();

        assert!(!session.targets().contains("h1"));
        let out = buf.contents();
        assert!(
            out.contains(&format!(
                "warning: h1: {rrid} applied (pkg-a) and not rolled back"
            )),
            "{out}"
        );
        assert!(out.contains("regenerated — reloading"), "{out}");
    }

    #[tokio::test]
    async fn settled_hosts_regenerate_and_reload() {
        let rrid = "SUSE:Maintenance:1:1";
        let (mut session, buf, _tmp, _server) = regenerate_over_h1(rrid, false).await;

        let args = matches(&Regenerate, &[]);
        Regenerate.call(&mut session, &args).await.unwrap();

        assert!(!session.targets().contains("h1"));
        assert!(buf.contents().contains("regenerated — reloading"));
    }

    /// A regeneration that yields a minimal report again says so.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_reload_of_a_minimal_report_notes_what_it_is() {
        use crate::commands::testkit::teregen::{mount_document, mount_schema};
        let rrid = "SUSE:SLFO:1.2:7819";
        let server = MockServer::start().await;
        mount_success(&server, rrid).await;
        let doc =
            mtui_types::fixtures::slfo_minimal().replace("https://src.suse.de", &server.uri());
        let commit =
            serde_json::from_str::<Value>(&doc).unwrap()["update"]["origin"]["commit"].clone();
        mount_document(&server, rrid, &doc).await;
        mount_schema(&server).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/repos/products/SLFO/pulls/7819"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"head": {"sha": commit}})),
            )
            .mount(&server)
            .await;
        let (mut session, buf) = session_with_hosts(rrid, &[], "ok");
        let tmp = tempfile::tempdir().unwrap();
        session.config = config_for(&server);
        session.config.template_dir = tmp.path().to_path_buf();
        session.config.gitea_url = server.uri();
        session.config.gitea_token = "tok".to_owned();
        let _oscrc = crate::commands::testkit::NoOscrc::set();

        Regenerate
            .call(&mut session, &matches(&Regenerate, &[]))
            .await
            .unwrap();

        assert_eq!(
            buf.contents(),
            format!(
                "Template for {rrid} regenerated — reloading\nnote: {rrid} is a minimal report: \
                 no product composes this update, so there is nothing to install; TeReGen \
                 searched \
                 https://download.suse.de/ibs/SUSE:/SLFO:/1.2:/PullRequest:/7819:/SLES/product/repo \
                 and replaces this report with the full one if a product composes the update, \
                 unless an upload changed it\n"
            )
        );
    }

    /// A reload that loads nothing leaves the old copy active and says nothing
    /// about it.
    #[tokio::test]
    async fn a_failed_reload_of_a_minimal_report_prints_no_note() {
        let rrid = "SUSE:SLFO:1.2:7819";
        let server = MockServer::start().await;
        mount_success(&server, rrid).await;
        let (mut session, buf, _conns) = crate::commands::testkit::no_targets_session(&[]);
        let tmp = tempfile::tempdir().unwrap();
        session.config = config_for(&server);
        session.config.template_dir = tmp.path().to_path_buf();

        Regenerate
            .call(&mut session, &matches(&Regenerate, &[]))
            .await
            .unwrap();

        assert!(
            crate::commands::support::minimal_report(&session).is_some(),
            "the minimal copy stays active"
        );
        assert_eq!(
            buf.contents(),
            format!("Template for {rrid} regenerated — reloading\n")
        );
    }

    /// `--no-wait` never reloads, so it drops no host and is not refused.
    #[tokio::test]
    async fn no_wait_is_not_refused_over_an_update_left_applied() {
        let rrid = "SUSE:Maintenance:1:1";
        let (mut session, buf, _tmp, _server) = regenerate_over_h1(rrid, true).await;

        let args = matches(&Regenerate, &["--no-wait"]);
        Regenerate.call(&mut session, &args).await.unwrap();

        assert!(session.targets().contains("h1"));
        assert!(buf.contents().contains("Regeneration job 5 enqueued"));
    }

    /// `--discard-authored` skips the edits checks, so only the update check
    /// reads a held entry: it must refuse at once, before any request.
    #[tokio::test]
    async fn a_held_template_is_busy_before_any_request() {
        let rrid = "SUSE:Maintenance:2:2";
        let server = MockServer::start().await;
        mount_success(&server, rrid).await;
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        session.templates.add(fake_report(rrid, &["h2"], "ok"));
        let tmp = tempfile::tempdir().unwrap();
        session.config = config_for(&server);
        session.config.template_dir = tmp.path().to_path_buf();
        let entry = session.templates.handle(rrid).unwrap();
        let _held = entry.lock().await;

        let args = matches(&Regenerate, &[rrid, "--discard-authored"]);
        let err = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            Regenerate.call(&mut session, &args),
        )
        .await
        .expect("refused at once")
        .unwrap_err();

        assert!(
            matches!(&err, CommandError::TemplateBusy(r) if r == rrid),
            "{err:?}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// Signals the test the first time the mocked endpoint is hit, so a cancel
    /// can be timed to land *during* the wait rather than before it.
    struct SignalOnFirstHit {
        hit: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        body: serde_json::Value,
    }

    impl wiremock::Respond for SignalOnFirstHit {
        fn respond(&self, _req: &wiremock::Request) -> ResponseTemplate {
            if let Some(tx) = self.hit.lock().unwrap().take() {
                let _ = tx.send(());
            }
            ResponseTemplate::new(200).set_body_json(self.body.clone())
        }
    }

    /// A cancel arriving **mid-wait** abandons the long-polling wait promptly.
    ///
    /// Cancelling *before* the call would not prove it: a predicate reading the
    /// token once at closure-build time would pass that way and still leave a
    /// live Ctrl-C waiting out the poll interval. So the cancel fires only after
    /// one TeReGen poll, with the wait inside its inter-poll sleep. The timeout
    /// is the assertion, set below the 1 s first wait: the job never finishes, so
    /// a sleep that stops observing the seam wakes only after that wait.
    #[tokio::test]
    async fn a_cancel_mid_wait_abandons_it_promptly() {
        let rrid = "SUSE:Maintenance:1:1";
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(format!("/reports/{rrid}/regenerate")))
            .respond_with(ResponseTemplate::new(202).set_body_json(serde_json::json!({"job": 9})))
            .mount(&server)
            .await;
        // Still running, forever: only the cancel can end this wait.
        let (hit_tx, hit_rx) = tokio::sync::oneshot::channel();
        Mock::given(method("GET"))
            .and(path(format!("/reports/{rrid}/status")))
            .respond_with(SignalOnFirstHit {
                hit: std::sync::Mutex::new(Some(hit_tx)),
                body: serde_json::json!({"minion_state": "running"}),
            })
            .mount(&server)
            .await;

        let (mut session, buf) = session_with_hosts(rrid, &["h1"], "ok");
        session.config = config_for(&server);
        let cancel = session.cancel_token();
        tokio::spawn(async move {
            hit_rx
                .await
                .expect("the wait must poll TeReGen at least once");
            // Past the response, so the wait is inside its sleep, not at the check after the poll.
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            cancel.cancel();
        });

        let args = matches(&Regenerate, &[]);
        tokio::time::timeout(
            std::time::Duration::from_millis(800),
            Regenerate.call(&mut session, &args),
        )
        .await
        .expect("the wait must observe the cancel, not poll on")
        .unwrap();

        // It reports what it saw rather than claiming success or failure.
        let out = buf.contents();
        assert!(out.contains("did not finish (state: running)"), "{out}");
    }

    /// The state and job error of an unfinished wait are TeReGen's text: the
    /// state is the last one seen, so a cancel is what surfaces an arbitrary one.
    #[tokio::test]
    async fn an_unfinished_wait_sanitizes_the_state_and_the_job_error() {
        let rrid = "SUSE:Maintenance:1:1";
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(format!("/reports/{rrid}/regenerate")))
            .respond_with(ResponseTemplate::new(202).set_body_json(serde_json::json!({"job": 9})))
            .mount(&server)
            .await;
        let (hit_tx, hit_rx) = tokio::sync::oneshot::channel();
        Mock::given(method("GET"))
            .and(path(format!("/reports/{rrid}/status")))
            .respond_with(SignalOnFirstHit {
                hit: std::sync::Mutex::new(Some(hit_tx)),
                body: serde_json::json!({
                    "minion_state": format!("run\u{9b}2Jning\u{202e}\n{}", "x".repeat(600)),
                    "minion_error": format!("boom\u{1b}[31m!\n{}", "x".repeat(600)),
                }),
            })
            .mount(&server)
            .await;

        let (mut session, buf) = session_with_hosts(rrid, &["h1"], "ok");
        session.config = config_for(&server);
        let cancel = session.cancel_token();
        tokio::spawn(async move {
            hit_rx.await.unwrap();
            cancel.cancel();
        });

        let args = matches(&Regenerate, &[]);
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            Regenerate.call(&mut session, &args),
        )
        .await
        .unwrap()
        .unwrap();

        let out = buf.contents();
        // Each is cut to the 500 characters the refusal gets.
        let mark = crate::display::TRUNCATION_MARK;
        assert!(
            out.contains(&format!(
                "did not finish (state: running {}{mark}): boom! {}{mark}",
                "x".repeat(492),
                "x".repeat(494)
            )),
            "{out:?}"
        );
        assert!(!out.contains(['\u{9b}', '\u{202e}', '\u{1b}']), "{out:?}");
    }

    #[tokio::test]
    async fn unreachable_teregen_reports_cleanly() {
        // Point at a closed port so the POST fails at the transport layer.
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let mut c = Config::default();
        c.teregen_api = "http://127.0.0.1:1/api".to_owned();
        session.config = c;
        let args = matches(&Regenerate, &["--no-wait", "--discard-authored"]);
        Regenerate.call(&mut session, &args).await.unwrap();
        assert!(
            buf.contents().contains("TeReGen unreachable"),
            "{}",
            buf.contents()
        );
    }

    /// A reload refused because another call takes the template after the
    /// regeneration was requested says the regeneration happened: a bare
    /// `template busy` reads as if nothing did.
    #[tokio::test]
    async fn a_reload_of_a_held_template_says_the_regeneration_happened() {
        use crate::template_registry::tests::{CLOSE_TIMEOUT_LOCK, CLOSE_TIMEOUT_MS};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct Posted(Arc<AtomicBool>);
        impl wiremock::Respond for Posted {
            fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
                self.0.store(true, Ordering::SeqCst);
                ResponseTemplate::new(202).set_body_json(serde_json::json!({"job": 5}))
            }
        }

        let _budget = CLOSE_TIMEOUT_LOCK.lock().await;
        let rrid = "SUSE:Maintenance:24993:275518";
        let server = MockServer::start().await;
        let posted = Arc::new(AtomicBool::new(false));
        Mock::given(method("POST"))
            .and(path(format!("/reports/{rrid}/regenerate")))
            .respond_with(Posted(Arc::clone(&posted)))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/reports/{rrid}/status")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"minion_state": "finished"}))
                    .set_delay(std::time::Duration::from_millis(300)),
            )
            .mount(&server)
            .await;
        {
            use crate::commands::testkit::teregen::{document_json, mount_document, mount_schema};
            mount_document(&server, rrid, &document_json(rrid, "maintenance")).await;
            mount_schema(&server).await;
        }
        let (mut session, buf) = session_with_hosts(rrid, &["h1"], "ok");
        let tmp = tempfile::tempdir().unwrap();
        session.config = config_for(&server);
        session.config.template_dir = tmp.path().to_path_buf();
        session.release_active_guard();
        let entry = session.templates.handle(rrid).expect("seeded");
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let holder = tokio::spawn(async move {
            while !posted.load(Ordering::SeqCst) {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            let _held = entry.lock_owned().await;
            let _ = released.await;
        });

        CLOSE_TIMEOUT_MS.store(50, Ordering::SeqCst);
        let args = matches(&Regenerate, &[rrid]);
        let err = Regenerate.call(&mut session, &args).await;
        CLOSE_TIMEOUT_MS.store(u64::MAX, Ordering::SeqCst);
        let _ = release.send(());
        holder.await.unwrap();

        assert!(
            matches!(err, Err(CommandError::TemplateBusy(ref r)) if r == rrid),
            "got: {err:?}"
        );
        let out = buf.contents();
        assert!(
            out.contains(&format!("regenerated {rrid}, but another call holds it")),
            "{out}"
        );
    }

    /// `regenerate <RRID>` on an empty session reaches the TeReGen POST (the
    /// finished status only comes back if it landed) instead of erroring
    /// `Metadata not loaded`. The auto workflow's Gitea hash-check needs a token
    /// this offline test can't satisfy, so the load degrades to a NullReport —
    /// registration on success is proven by the kernel test below.
    #[tokio::test]
    async fn standalone_rrid_regenerates_without_load_first() {
        let rrid = "SUSE:SLFO:1.2:6311";
        let server = MockServer::start().await;
        mount_success(&server, rrid).await;

        let (mut session, buf) = empty_session();
        let tmp = tempfile::tempdir().unwrap();
        session.config = config_for(&server);
        session.config.template_dir = tmp.path().to_path_buf();

        let args = matches(&Regenerate, &[rrid]);
        // Crucially: no `require_update` error despite nothing being loaded.
        Regenerate.call(&mut session, &args).await.unwrap();

        let out = buf.contents();
        assert!(out.contains("regenerated — reloading"), "{out}");
    }

    /// `regenerate` is `Scope::Single` but reads the report it was handed
    /// (`require_update`), so the busy refusal applies: off the null sentinel a
    /// bare `regenerate` reported "no update loaded" over a template that very
    /// much is (#524).
    #[tokio::test]
    async fn contended_template_is_refused() {
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        session.release_active_guard();
        let entry = session
            .templates
            .handle("SUSE:Maintenance:1:1")
            .expect("seeded");
        let _held = entry.try_lock_owned().expect("uncontended");

        let args = matches(&Regenerate, &[]);
        let err = Regenerate
            .run(&mut session, &args)
            .await
            .expect_err("a report-reading Single-scope command must refuse a held entry");
        assert!(
            matches!(err, CommandError::TemplateBusy(ref r) if r == "SUSE:Maintenance:1:1"),
            "got: {err:?}"
        );
    }

    /// A standalone `-k <RRID>` loads with the kernel workflow, proving the
    /// success path registers the RRID (`load_update`'s registration is
    /// kind-agnostic). Also drives `Command::run` (not `call`) with a different
    /// template already active: the regenerated RRID must end up active, and a
    /// reverted pointer would fail the `workflow() == Kernel` assert below too
    /// (the restored template carries no workflow).
    #[tokio::test]
    async fn standalone_rrid_kernel_hint_loads_kernel_workflow() {
        let rrid = "SUSE:Maintenance:24993:275518";
        let server = MockServer::start().await;
        mount_success(&server, rrid).await;
        crate::commands::testkit::teregen::mount_document(
            &server,
            rrid,
            &crate::commands::testkit::teregen::document_json(rrid, "maintenance"),
        )
        .await;
        crate::commands::testkit::teregen::mount_schema(&server).await;

        let (mut session, buf) = empty_session();
        // A different template is already active; the regenerated RRID must
        // still end up active (openSUSE/mtui#564).
        session
            .templates
            .add(fake_report("SUSE:Maintenance:1:1", &["h1"], "ok"));
        assert!(session.activate("SUSE:Maintenance:1:1").is_active());
        let tmp = tempfile::tempdir().unwrap();

        session.config = config_for(&server);
        session.config.template_dir = tmp.path().join("templates");

        let args = matches(&Regenerate, &["-k", rrid]);
        Regenerate.run(&mut session, &args).await.unwrap();

        assert!(
            session.templates.contains(rrid),
            "RRID should be registered"
        );
        assert_eq!(session.metadata().workflow(), Workflow::Kernel);
        assert_eq!(
            session.templates.active_rrid(),
            Some(rrid),
            "the regenerated RRID must end up active, even with another already active"
        );
        assert!(
            buf.contents()
                .contains(&format!("{rrid} is now the active template")),
            "moving the pointer away from the prior active template must be \
             announced: {:?}",
            buf.contents()
        );
    }

    /// `--no-wait` with an explicit RRID on an empty session enqueues and
    /// returns without loading anything.
    #[tokio::test]
    async fn standalone_rrid_no_wait_enqueues_without_load() {
        let rrid = "SUSE:SLFO:1.2:6311";
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(format!("/reports/{rrid}/regenerate")))
            .respond_with(ResponseTemplate::new(202).set_body_json(serde_json::json!({"job": 9})))
            .mount(&server)
            .await;

        let (mut session, buf) = empty_session();
        session.config = config_for(&server);
        let args = matches(&Regenerate, &["--no-wait", rrid]);
        Regenerate.call(&mut session, &args).await.unwrap();

        let out = buf.contents();
        assert!(out.contains("Regeneration job 9 enqueued"), "{out}");
        assert!(out.contains("Not waiting"), "{out}");
        assert!(
            !session.templates.contains(rrid),
            "--no-wait must not load the template"
        );
    }

    #[tokio::test]
    async fn short_rrid_no_wait_enqueues_the_canonical_id() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/reports/SUSE:Maintenance:1:1/regenerate"))
            .respond_with(ResponseTemplate::new(202).set_body_json(serde_json::json!({"job": 9})))
            .expect(1)
            .mount(&server)
            .await;

        let (mut session, buf) = empty_session();
        session.config = config_for(&server);
        let args = matches(&Regenerate, &["--no-wait", "S:M:1:1"]);
        Regenerate.call(&mut session, &args).await.unwrap();

        let out = buf.contents();
        assert!(
            out.contains("Regeneration job 9 enqueued for SUSE:Maintenance:1:1"),
            "{out}"
        );
        assert!(!out.contains("S:M:"), "{out}");
    }

    #[test]
    fn accepts_optional_rrid_and_kernel_hint() {
        let cmd = Regenerate.configure(clap::Command::new("regenerate").no_binary_name(true));
        assert!(cmd.clone().try_get_matches_from([] as [&str; 0]).is_ok());
        assert!(
            cmd.clone()
                .try_get_matches_from(["SUSE:SLFO:1.2:6311"])
                .is_ok()
        );
        assert!(
            cmd.try_get_matches_from(["-k", "SUSE:Maintenance:1:1"])
                .is_ok()
        );
    }

    // --- --discard-authored guard ---

    /// A schema-valid document for `id`, with `testing` set to `extra_testing`
    /// verbatim (a JSON object literal).
    fn document_json(id: &str, extra_testing: &str) -> String {
        format!(
            r#"{{
                "schema_version": "1.0", "id": "{id}", "kind": "pi",
                "workflow": "obs", "generated_at": "2026-01-01T00:00:00Z",
                "verdict": null, "comment": null,
                "people": {{"testers": [], "reviewer": {{"name": null}}}},
                "update": {{"packager": "p", "source_packages": ["a"], "origin": {{}},
                           "products": [{{"name": "n", "version": "v", "archs": ["x86_64"]}}],
                           "patches": [{{"id": "1", "title": "t"}}]}},
                "install": {{"repository": "http://x/", "targets": [{{
                    "product": "n", "version": "v", "arch": "x86_64",
                    "repository": "http://x/r", "binaries": {{"a": "1-1.x86_64"}}
                }}], "test_platforms": []}},
                "issues": {{}}, "testing": {extra_testing}
            }}"#
        )
    }

    fn doc_with_verdict(id: &str) -> ReportDocument {
        document_json(id, "{}")
            .replace("\"verdict\": null", "\"verdict\": \"PASSED\"")
            .parse()
            .unwrap()
    }

    fn doc_with_openqa_only(id: &str) -> ReportDocument {
        document_json(id, r#"{"openqa": {}}"#).parse().unwrap()
    }

    #[tokio::test]
    async fn discard_authored_refuses_regenerating_loaded_tester_content_without_the_flag() {
        let rrid = "SUSE:Maintenance:1:1";
        let server = MockServer::start().await;
        // Deliberately no mocks mounted: any request is a hard failure.
        let (mut session, _buf) = session_with_hosts(rrid, &["h1"], "ok");
        session.config = config_for(&server);
        session.metadata_mut().base_mut().document = Some(doc_with_verdict(rrid));

        let args = matches(&Regenerate, &[]);
        let err = Regenerate.call(&mut session, &args).await.unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("--discard-authored")),
            "{err:?}"
        );

        let requests = server.received_requests().await.unwrap();
        assert!(
            requests.is_empty(),
            "the guard must send nothing: {requests:?}"
        );
    }

    #[tokio::test]
    async fn discard_authored_flag_proceeds_past_the_guard() {
        let rrid = "SUSE:Maintenance:1:1";
        let server = MockServer::start().await;
        mount_success(&server, rrid).await;

        let (mut session, buf) = session_with_hosts(rrid, &["h1"], "ok");
        session.config = config_for(&server);
        session.metadata_mut().base_mut().document = Some(doc_with_verdict(rrid));
        let tmp = tempfile::tempdir().unwrap();
        session.config.template_dir = tmp.path().to_path_buf();

        let args = matches(&Regenerate, &["--discard-authored"]);
        Regenerate.call(&mut session, &args).await.unwrap();

        let out = buf.contents();
        assert!(out.contains("regenerated — reloading"), "{out}");
    }

    #[tokio::test]
    async fn dirty_openqa_only_document_is_refused_without_any_request() {
        let rrid = "SUSE:Maintenance:1:1";
        let server = MockServer::start().await;
        let (mut session, _buf) = session_with_hosts(rrid, &["h1"], "ok");
        session.config = config_for(&server);
        let base = session.metadata_mut().base_mut();
        base.document = Some(doc_with_openqa_only(rrid));
        base.document_dirty = true;

        let args = matches(&Regenerate, &[]);
        let err = Regenerate.call(&mut session, &args).await.unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("--discard-authored")),
            "{err:?}"
        );
        let requests = server.received_requests().await.unwrap();
        assert!(requests.is_empty(), "{requests:?}");
    }

    #[tokio::test]
    async fn short_rrid_cannot_bypass_the_document_edits_guard() {
        let rrid = "SUSE:Maintenance:1:1";
        let server = MockServer::start().await;
        let (mut session, _buf) = session_with_hosts(rrid, &["h1"], "ok");
        session.config = config_for(&server);
        session.metadata_mut().base_mut().document_dirty = true;

        let args = matches(&Regenerate, &["S:M:1:1"]);
        let err = Regenerate.call(&mut session, &args).await.unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("--discard-authored")),
            "{err:?}"
        );
        let requests = server.received_requests().await.unwrap();
        assert!(requests.is_empty(), "{requests:?}");
    }

    #[tokio::test]
    async fn discard_authored_lifts_the_dirty_guard() {
        let rrid = "SUSE:Maintenance:1:1";
        let server = MockServer::start().await;
        mount_success(&server, rrid).await;
        let (mut session, buf) = session_with_hosts(rrid, &["h1"], "ok");
        session.config = config_for(&server);
        let base = session.metadata_mut().base_mut();
        base.document = Some(doc_with_openqa_only(rrid));
        base.document_dirty = true;
        let tmp = tempfile::tempdir().unwrap();
        session.config.template_dir = tmp.path().to_path_buf();

        let args = matches(&Regenerate, &["--discard-authored"]);
        Regenerate.call(&mut session, &args).await.unwrap();

        assert!(buf.contents().contains("regenerated — reloading"));
    }

    /// The dirty guard is registry-wide: a loaded RRID that is not the active
    /// one is covered too.
    #[tokio::test]
    async fn a_dirty_inactive_template_is_refused_when_named() {
        let server = MockServer::start().await;
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        session.config = config_for(&server);
        let mut other = mtui_testreport::TestReportBase::new(Config::default());
        other.rrid = "SUSE:Maintenance:2:2".parse().ok();
        other.document_dirty = true;
        session
            .templates
            .add(crate::commands::testkit::fake_report_from_base(other));

        let args = matches(&Regenerate, &["SUSE:Maintenance:2:2"]);
        let err = Regenerate.call(&mut session, &args).await.unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("--discard-authored")),
            "{err:?}"
        );
        let requests = server.received_requests().await.unwrap();
        assert!(requests.is_empty(), "{requests:?}");
    }

    /// The guard only ever consults the *loaded* report's document for the
    /// RRID it is actually loaded under — an explicit RRID naming a different,
    /// standalone update is never refused, even while the loaded report
    /// itself carries tester content.
    #[tokio::test]
    async fn explicit_rrid_different_from_the_loaded_one_is_never_refused() {
        let loaded_rrid = "SUSE:Maintenance:1:1";
        let other_rrid = "SUSE:SLFO:1.2:6311";
        let server = MockServer::start().await;
        mount_success(&server, other_rrid).await;

        let (mut session, buf) = session_with_hosts(loaded_rrid, &["h1"], "ok");
        session.config = config_for(&server);
        session.metadata_mut().base_mut().document = Some(doc_with_verdict(loaded_rrid));
        let tmp = tempfile::tempdir().unwrap();
        session.config.template_dir = tmp.path().to_path_buf();

        let args = matches(&Regenerate, &[other_rrid]);
        Regenerate.call(&mut session, &args).await.unwrap();

        let out = buf.contents();
        assert!(out.contains("regenerated — reloading"), "{out}");
    }

    /// `testing.openqa` alone is never evidence of tester content
    /// (`ReportDocument::has_tester_content`), so the guard must not fire.
    #[tokio::test]
    async fn openqa_only_document_is_not_refused() {
        let rrid = "SUSE:Maintenance:1:1";
        let server = MockServer::start().await;
        mount_success(&server, rrid).await;

        let (mut session, buf) = session_with_hosts(rrid, &["h1"], "ok");
        session.config = config_for(&server);
        session.metadata_mut().base_mut().document = Some(doc_with_openqa_only(rrid));
        let tmp = tempfile::tempdir().unwrap();
        session.config.template_dir = tmp.path().to_path_buf();

        let args = matches(&Regenerate, &[]);
        Regenerate.call(&mut session, &args).await.unwrap();

        let out = buf.contents();
        assert!(out.contains("regenerated — reloading"), "{out}");
    }

    // --- server-side tester-content gate ---

    fn doc_with_issue_status(id: &str) -> String {
        document_json(id, "{}").replace(
            "\"issues\": {}",
            "\"issues\": {\"bsc#1\": {\"title\": \"t\", \"reproducer\": null, \
             \"status\": \"FIXED\", \"comment\": null}}",
        )
    }

    async fn mount_document(server: &MockServer, rrid: &str, response: ResponseTemplate) {
        Mock::given(method("GET"))
            .and(path(format!("/reports/{rrid}")))
            .respond_with(response)
            .mount(server)
            .await;
    }

    async fn mount_enqueue(server: &MockServer, rrid: &str) {
        Mock::given(method("POST"))
            .and(path(format!("/reports/{rrid}/regenerate")))
            .respond_with(ResponseTemplate::new(202).set_body_json(serde_json::json!({"job": 3})))
            .mount(server)
            .await;
    }

    async fn count(server: &MockServer, verb: &str) -> usize {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == verb)
            .count()
    }

    fn fixed_prompter(answer: &'static str) -> mtui_hosts::Prompter {
        mtui_hosts::Prompter::new(std::sync::Arc::new(move |_t: String| {
            Box::pin(async move { Ok(answer.to_owned()) })
                as std::pin::Pin<
                    Box<dyn std::future::Future<Output = std::io::Result<String>> + Send>,
                >
        }))
    }

    #[tokio::test]
    async fn server_content_refuses_without_a_prompter_and_enqueues_nothing() {
        let rrid = "SUSE:Maintenance:1:1";
        let server = MockServer::start().await;
        mount_document(
            &server,
            rrid,
            ResponseTemplate::new(200).set_body_string(doc_with_issue_status(rrid)),
        )
        .await;
        mount_enqueue(&server, rrid).await;
        let (mut session, _buf) = session_with_hosts(rrid, &["h1"], "ok");
        session.config = config_for(&server);

        let args = matches(&Regenerate, &["--no-wait"]);
        let err = Regenerate.call(&mut session, &args).await.unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("on the server") && m.contains("--discard-authored")),
            "{err:?}"
        );
        assert_eq!(count(&server, "POST").await, 0);
    }

    #[tokio::test]
    async fn repl_declined_prompt_refuses_and_enqueues_nothing() {
        let rrid = "SUSE:Maintenance:1:1";
        let server = MockServer::start().await;
        mount_document(
            &server,
            rrid,
            ResponseTemplate::new(200).set_body_string(doc_with_issue_status(rrid)),
        )
        .await;
        mount_enqueue(&server, rrid).await;
        let (mut session, _buf) = session_with_hosts(rrid, &["h1"], "ok");
        session.config = config_for(&server);
        session.is_repl = true;
        session.set_prompter(fixed_prompter("n"));

        let args = matches(&Regenerate, &["--no-wait"]);
        let err = Regenerate.call(&mut session, &args).await.unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("not regenerating")),
            "{err:?}"
        );
        assert_eq!(count(&server, "POST").await, 0);
    }

    #[tokio::test]
    async fn repl_confirmed_prompt_enqueues_once() {
        let rrid = "SUSE:Maintenance:1:1";
        let server = MockServer::start().await;
        mount_document(
            &server,
            rrid,
            ResponseTemplate::new(200).set_body_string(doc_with_issue_status(rrid)),
        )
        .await;
        mount_enqueue(&server, rrid).await;
        let (mut session, buf) = session_with_hosts(rrid, &["h1"], "ok");
        session.config = config_for(&server);
        session.is_repl = true;
        session.set_prompter(fixed_prompter("y"));

        let args = matches(&Regenerate, &["--no-wait"]);
        Regenerate.call(&mut session, &args).await.unwrap();

        assert_eq!(count(&server, "POST").await, 1);
        assert!(buf.contents().contains("enqueued"), "{}", buf.contents());
    }

    #[tokio::test]
    async fn a_missing_server_document_has_nothing_to_lose() {
        let rrid = "SUSE:Maintenance:1:1";
        let server = MockServer::start().await;
        mount_document(&server, rrid, ResponseTemplate::new(404)).await;
        mount_enqueue(&server, rrid).await;
        let (mut session, _buf) = session_with_hosts(rrid, &["h1"], "ok");
        session.config = config_for(&server);

        let args = matches(&Regenerate, &["--no-wait"]);
        Regenerate.call(&mut session, &args).await.unwrap();

        assert_eq!(count(&server, "POST").await, 1);
    }

    #[tokio::test]
    async fn a_stale_server_document_has_nothing_to_lose() {
        let rrid = "SUSE:Maintenance:1:1";
        let server = MockServer::start().await;
        mount_document(&server, rrid, ResponseTemplate::new(409)).await;
        mount_enqueue(&server, rrid).await;
        let (mut session, _buf) = session_with_hosts(rrid, &["h1"], "ok");
        session.config = config_for(&server);

        let args = matches(&Regenerate, &["--no-wait"]);
        Regenerate.call(&mut session, &args).await.unwrap();

        assert_eq!(count(&server, "POST").await, 1);
    }

    #[tokio::test]
    async fn a_clean_server_document_proceeds() {
        let rrid = "SUSE:Maintenance:1:1";
        let server = MockServer::start().await;
        mount_document(
            &server,
            rrid,
            ResponseTemplate::new(200).set_body_string(document_json(rrid, "{}")),
        )
        .await;
        mount_enqueue(&server, rrid).await;
        let (mut session, _buf) = session_with_hosts(rrid, &["h1"], "ok");
        session.config = config_for(&server);

        let args = matches(&Regenerate, &["--no-wait"]);
        Regenerate.call(&mut session, &args).await.unwrap();

        assert_eq!(count(&server, "POST").await, 1);
    }

    #[tokio::test]
    async fn an_unreadable_server_document_fails_closed() {
        let rrid = "SUSE:Maintenance:1:1";
        let server = MockServer::start().await;
        mount_document(&server, rrid, ResponseTemplate::new(500)).await;
        mount_enqueue(&server, rrid).await;
        let (mut session, _buf) = session_with_hosts(rrid, &["h1"], "ok");
        session.config = config_for(&server);

        let args = matches(&Regenerate, &["--no-wait"]);
        let err = Regenerate.call(&mut session, &args).await.unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("cannot check") && m.contains("--discard-authored")),
            "{err:?}"
        );
        assert_eq!(count(&server, "POST").await, 0);
    }

    #[tokio::test]
    async fn discard_authored_never_reads_the_server_document() {
        let rrid = "SUSE:Maintenance:1:1";
        let server = MockServer::start().await;
        mount_enqueue(&server, rrid).await;
        let (mut session, _buf) = session_with_hosts(rrid, &["h1"], "ok");
        session.config = config_for(&server);

        let args = matches(&Regenerate, &["--no-wait", "--discard-authored"]);
        Regenerate.call(&mut session, &args).await.unwrap();

        assert_eq!(count(&server, "GET").await, 0);
        assert_eq!(count(&server, "POST").await, 1);
    }

    /// The loaded document is judged on its own: a clean server copy does not
    /// excuse content the tester has only here.
    #[tokio::test]
    async fn local_content_is_gated_even_when_the_server_document_is_clean() {
        let rrid = "SUSE:Maintenance:1:1";
        let server = MockServer::start().await;
        mount_document(
            &server,
            rrid,
            ResponseTemplate::new(200).set_body_string(document_json(rrid, "{}")),
        )
        .await;
        mount_enqueue(&server, rrid).await;
        let (mut session, _buf) = session_with_hosts(rrid, &["h1"], "ok");
        session.config = config_for(&server);
        session.metadata_mut().base_mut().document = Some(doc_with_verdict(rrid));

        let args = matches(&Regenerate, &["--no-wait"]);
        let err = Regenerate.call(&mut session, &args).await.unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("loaded document")),
            "{err:?}"
        );
        assert_eq!(count(&server, "POST").await, 0);
    }

    /// `regenerate` and the uncommitted edits saved for its RRID.
    mod saved_edits {
        use crate::commands::saved_edits_testkit::*;

        /// An RRID that does not parse names no path and sends nothing.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn regenerate_refuses_a_path_or_a_non_rrid_before_anything() {
            let _oscrc = crate::commands::testkit::NoOscrc::set();
            let tmp = tempfile::tempdir().unwrap();
            let server = MockServer::start().await;
            let (mut session, _buf) = session_in(tmp.path(), &server);
            session.config.teregen_api = server.uri();

            for raw in ["../x", "not-an-rrid"] {
                let args = matches(
                    &crate::commands::Regenerate,
                    &[raw, "--no-wait", "--discard-authored"],
                );
                let err = crate::commands::Regenerate
                    .call(&mut session, &args)
                    .await
                    .unwrap_err();
                assert!(
                    matches!(&err, CommandError::Other(m) if m.starts_with("invalid RRID")),
                    "{raw}: {err:?}"
                );
            }
            assert!(server.received_requests().await.unwrap().is_empty());
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn regenerate_refuses_an_unloaded_template_with_saved_edits() {
            let _oscrc = crate::commands::testkit::NoOscrc::set();
            let tmp = tempfile::tempdir().unwrap();
            let server = serving().await;
            edit_in_a_session_that_ends(tmp.path(), &server, None).await;
            let (mut session, _buf) = session_in(tmp.path(), &server);

            let args = matches(&crate::commands::Regenerate, &[RRID, "--no-wait"]);
            let err = crate::commands::Regenerate
                .call(&mut session, &args)
                .await
                .unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m) if m.contains("uncommitted edits saved in")),
                "{err:?}"
            );
            assert!(saved_file(tmp.path()).is_file());
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn regenerate_with_discard_leaves_a_copy_a_live_session_owns() {
            let _oscrc = crate::commands::testkit::NoOscrc::set();
            let tmp = tempfile::tempdir().unwrap();
            let server = serving().await;
            regeneration_accepted(&server).await;
            let (mut owner, _owner_buf) = session_in(tmp.path(), &server);
            load(&mut owner, &[]).await.unwrap();
            owner
                .with_report_mut(RRID, |r| r.base_mut().mark_document_authored(&["/comment"]))
                .unwrap()
                .expect("saved");
            let before = std::fs::read(saved_file(tmp.path())).unwrap();
            let (mut other, buf) = session_in(tmp.path(), &server);
            other.config.teregen_api = server.uri();

            let args = matches(&crate::commands::Regenerate, &[RRID, "--discard-authored"]);
            crate::commands::Regenerate
                .call(&mut other, &args)
                .await
                .unwrap();

            assert_eq!(std::fs::read(saved_file(tmp.path())).unwrap(), before);
            assert!(mtui_testreport::uncommitted::held_by_other(
                &tmp.path().join(RRID)
            ));
            assert!(
                buf.contents().contains("belong to another running mtui"),
                "{}",
                buf.contents()
            );
        }

        /// TeReGen accepts a regeneration and, for the waiting path, reports it done.
        async fn regeneration_accepted(server: &MockServer) {
            Mock::given(method("POST"))
                .and(path(format!("/reports/{RRID}/regenerate")))
                .respond_with(
                    ResponseTemplate::new(202).set_body_json(serde_json::json!({"job": 5})),
                )
                .expect(1)
                .mount(server)
                .await;
            Mock::given(method("GET"))
                .and(path(format!("/reports/{RRID}/status")))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"minion_state": "finished"})),
                )
                .mount(server)
                .await;
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn regenerate_with_discard_proceeds_and_deletes_the_copy() {
            let _oscrc = crate::commands::testkit::NoOscrc::set();
            let tmp = tempfile::tempdir().unwrap();
            let server = serving().await;
            regeneration_accepted(&server).await;
            edit_in_a_session_that_ends(tmp.path(), &server, None).await;
            let (mut session, _buf) = session_in(tmp.path(), &server);
            session.config.teregen_api = server.uri();

            let args = matches(&crate::commands::Regenerate, &[RRID, "--discard-authored"]);
            crate::commands::Regenerate
                .call(&mut session, &args)
                .await
                .unwrap();

            assert!(!saved_file(tmp.path()).exists());
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn regenerate_no_wait_with_discard_deletes_the_copy() {
            let _oscrc = crate::commands::testkit::NoOscrc::set();
            let tmp = tempfile::tempdir().unwrap();
            let server = serving().await;
            regeneration_accepted(&server).await;
            edit_in_a_session_that_ends(tmp.path(), &server, None).await;
            let (mut session, _buf) = session_in(tmp.path(), &server);
            session.config.teregen_api = server.uri();

            let args = matches(
                &crate::commands::Regenerate,
                &[RRID, "--no-wait", "--discard-authored"],
            );
            crate::commands::Regenerate
                .call(&mut session, &args)
                .await
                .unwrap();

            assert!(!saved_file(tmp.path()).exists());
        }
    }
}
