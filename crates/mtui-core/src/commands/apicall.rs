//! Backend-API commands (`assign`, `unassign`, `reject`, `comment`).
//!
//! Each command dispatches to the OSC or Gitea backend by the loaded report's
//! own [`UpdateSource`] — resolved at load from the report document's
//! `workflow`, never inferred from the RRID's shape. A Product Increment's reference-host lock is bracketed around the
//! loaded report, not these review actions: `Session::load_update_reported`
//! seeds `lock_comment`, `Target::close` releases on unload/quit. `approve`
//! lives in [`approve`](super::approve) and reuses the dispatch helpers here.

use async_trait::async_trait;
use clap::{Arg, ArgAction, ArgMatches};
use mtui_datasources::obs::qam::{AssignOutcome, ReviewChange};
use mtui_datasources::obs::{ObsError, gates_on_report_document, oscrc};
use mtui_datasources::teregen::verdict::{StrongEtag, override_verdict_gate};
use mtui_datasources::teregen::{Decision, TeregenAuth, TeregenV2, VerdictRefusal, verdict_gate};
use mtui_datasources::{Gitea, GiteaError, Osc, TeReGen, TeReGenError};
use mtui_types::{RequestReviewID, UpdateSource};

use crate::command::{Command, OneTemplate, Scope};
use crate::commands::commit::{ReviewAction, prepare_reviewer};
use crate::commands::decided_at;
use crate::commands::open_groups;
use crate::commands::support::{
    if_revision_arg, one_line, print_revision, require_update, revision_gate, revision_pin,
    template_completion, uncommitted_report_guard,
};
use crate::error::{CommandError, CommandResult};
use crate::session::Session;

/// Whether the loaded report is handled by the Gitea backend.
///
/// `Git` routes to Gitea, `Obs` to OSC. A Product Increment carries no Gitea
/// metadata and so always resolves `Obs`, whatever its RRID looks like.
pub(crate) fn is_gitea_workflow(session: &Session) -> bool {
    session.metadata().update_source() == UpdateSource::Git
}

/// The pre-flight for `approve`/`reject`: wherever the verdict gate reads the
/// report document, on OBS or Gitea, refuse while the document has uncommitted
/// edits.
pub(crate) fn require_committed_report(
    session: &Session,
    rrid: &RequestReviewID,
    verb: &str,
) -> Result<(), CommandError> {
    if !gates_on_report_document(rrid) {
        return Ok(());
    }
    uncommitted_report_guard(session, &rrid.to_string(), verb)
}

/// The workflow `approve` checks the server copy's content under, when
/// `[report] approve_check` turns that on.
pub(crate) fn approve_content_check(session: &Session) -> Option<mtui_types::Workflow> {
    session
        .config
        .report_approve_check
        .then(|| session.metadata().workflow())
}

/// An unauthenticated TeReGen v2 client on the session's HTTP client, for
/// reading the report document the verdict gate judges.
pub(crate) fn teregen_reader(session: &Session) -> Result<TeregenV2, CommandError> {
    let http = session
        .http_client()
        .map_err(|e| CommandError::Other(format!("could not build TeReGen client: {e}")))?;
    Ok(TeregenV2::with_client(http, &session.config.teregen_api_v2))
}

/// The report-document verdict gate on a Gitea pull request: TeReGen's copy,
/// read immediately before posting, must allow `decision`.
pub(crate) async fn require_gitea_verdict(
    session: &mut Session,
    rrid: &RequestReviewID,
    decision: Decision,
) -> Result<(), CommandError> {
    let check = match decision {
        Decision::Approve => approve_content_check(session),
        Decision::Reject => None,
    };
    require_gitea_verdict_checked(session, rrid, decision, check).await
}

/// [`require_gitea_verdict`] with the content check given: `approve
/// --override` posts with none once it has recorded why.
pub(crate) async fn require_gitea_verdict_checked(
    session: &mut Session,
    rrid: &RequestReviewID,
    decision: Decision,
    check: Option<mtui_types::Workflow>,
) -> Result<(), CommandError> {
    if !gates_on_report_document(rrid) {
        return Ok(());
    }
    let v2 = teregen_reader(session)?;
    let read = verdict_gate(&v2, rrid, decision, check).await;
    gitea_verdict(session, decision, read)
}

/// [`require_gitea_verdict_checked`] for an approval over a recorded override:
/// TeReGen's copy must be exactly the `recorded` revision, and `PASSED`. An
/// override is never recorded on a Product Increment, so nothing is skipped.
pub(crate) async fn require_gitea_override_verdict(
    session: &mut Session,
    rrid: &RequestReviewID,
    recorded: Option<&StrongEtag>,
) -> Result<(), CommandError> {
    let v2 = teregen_reader(session)?;
    let read = override_verdict_gate(&v2, rrid, recorded).await;
    gitea_verdict(session, Decision::Approve, read)
}

/// What a Gitea verdict gate's `read` means for the post.
fn gitea_verdict(
    session: &Session,
    decision: Decision,
    read: Result<(), VerdictRefusal>,
) -> Result<(), CommandError> {
    read.map_err(|refusal| {
        CommandError::Other(format!(
            "gitea {decision} failed: {}",
            one_line(&refusal.to_string(), None)
        ))
    })?;
    // A cancel during the read stops the post; a refusal it found outranks it.
    if session.cancel_requested() {
        return Err(CommandError::Cancelled(format!(
            "{decision} stopped after reading the report document; nothing was posted"
        )));
    }
    Ok(())
}

/// The `-g/--group` values (repeatable), defaulting to an empty slice.
fn groups(args: &ArgMatches) -> Vec<String> {
    args.get_many::<String>("group")
        .map(|it| it.cloned().collect())
        .unwrap_or_default()
}

/// The `-u/--user` Gitea override, or `None` when unset/empty.
fn user_override(args: &ArgMatches) -> Option<String> {
    args.get_one::<String>("user")
        .filter(|s| !s.is_empty())
        .cloned()
}

/// Builds a Gitea client for the loaded report, mapping the missing-PR-URL and
/// build errors onto [`CommandError`]. Reuses the session-scoped
/// [`HttpClient`](mtui_datasources::HttpClient) via [`Gitea::with_client`],
/// while preserving [`Gitea::new`]'s empty-token guard.
pub(crate) fn gitea_client(session: &Session) -> Result<Gitea, CommandError> {
    gitea_client_and_http(session).map(|(gitea, _)| gitea)
}

/// [`gitea_client`] plus the session [`HttpClient`](mtui_datasources::HttpClient)
/// it was built over, for a caller making further requests of its own.
pub(crate) fn gitea_client_and_http(
    session: &Session,
) -> Result<(Gitea, mtui_datasources::HttpClient), CommandError> {
    let apiurl = session
        .metadata()
        .giteaprapi()
        .ok_or_else(|| CommandError::Other("no Gitea PR API URL on this report".to_owned()))?
        .to_owned();
    if session.config.gitea_token.is_empty() {
        return Err(CommandError::Other(format!(
            "could not build Gitea client: {}",
            GiteaError::MissingToken
        )));
    }
    let http = session
        .http_client()
        .map_err(|e| CommandError::Other(format!("could not build Gitea client: {e}")))?;
    let gitea = Gitea::with_client(
        http.clone(),
        session.config.gitea_token.clone(),
        session.config.session_user.clone(),
        &apiurl,
        &session.config.gitea_url,
        None,
    )
    .map_err(|e| CommandError::Other(format!("could not build Gitea client: {e}")))?;
    Ok((gitea, http))
}

/// The native OBS backend for `rrid` over the session-scoped
/// [`HttpClient`](mtui_datasources::HttpClient), like [`gitea_client`], so
/// concurrent MCP forks share one connection pool.
pub(crate) fn osc_client(session: &Session, rrid: &RequestReviewID) -> Result<Osc, CommandError> {
    // A leaked feature must never stop a release build.
    #[cfg(any(test, all(feature = "test-support", debug_assertions)))]
    assert!(
        std::env::var_os("OSC_CONFIG").is_some(),
        "a test built an OBS client with $OSC_CONFIG unset, so it would read the real oscrc: \
         hold #[serial(osc_config_env)] and a NoOscrc guard"
    );
    let http = session
        .http_client()
        .map_err(|e| CommandError::Other(format!("could not build OBS client: {e}")))?;
    Ok(Osc::new(session.config.clone(), rrid.clone(), http).with_cancel(session.cancel_token()))
}

/// `obs <verb> failed: …`, or a cancellation when the OBS flow stopped on one.
pub(crate) fn obs_failure(verb: &str, e: ObsError) -> CommandError {
    if e.is_cancelled() {
        CommandError::Cancelled(format!("obs {verb} stopped: {e}"))
    } else {
        CommandError::Other(format!("obs {verb} failed: {e}"))
    }
}

/// The line saying OBS was slow to apply a review change, if it was.
pub(crate) fn slow_answer_note(change: ReviewChange, what: &str) -> Option<String> {
    match change {
        ReviewChange::Applied => None,
        ReviewChange::AppliedAfterSlowAnswer => Some(format!(
            "OBS answered slowly: the {what} timed out, but re-reading the request shows it applied"
        )),
        ReviewChange::AppliedOnRetry { attempts } => Some(format!(
            "OBS answered slowly: the {what} was applied on attempt {attempts}, after re-reading \
             the request showed the earlier attempts had not been"
        )),
    }
}

/// Builds a TeReGen client for the loaded report, reusing the session-scoped
/// [`HttpClient`](mtui_datasources::HttpClient) via [`TeReGen::with_client`].
///
/// # Errors
///
/// [`CommandError::Other`] when the shared HTTP client cannot be built.
pub(crate) fn teregen_client(session: &Session) -> Result<TeReGen, CommandError> {
    let http = session
        .http_client()
        .map_err(|e| CommandError::Other(format!("could not build TeReGen client: {e}")))?;
    Ok(TeReGen::with_client(http, &session.config.teregen_api))
}

/// A failed TeReGen v1 read as one line safe to print: TeReGen's own `error`
/// text is external, so it is stripped of terminal controls and bounded.
pub(crate) fn teregen_failure(e: &TeReGenError) -> String {
    one_line(&e.to_string(), Some(500))
}

/// Builds an authenticated teregen v2 write client for `commit`'s document
/// path, reusing the session-scoped [`HttpClient`](mtui_datasources::HttpClient)
/// like `teregen_client`. The signing identity is the oscrc SSH-signature
/// credentials for `config.obs_api_url` — teregen reuses the OBS identity, no
/// separate config key.
///
/// # Errors
///
/// [`CommandError::Other`] when the oscrc credentials cannot be read, or the
/// shared HTTP client cannot be built.
pub fn teregen_v2_writer(session: &Session) -> Result<TeregenV2, CommandError> {
    let creds = oscrc::read_credentials(&session.config.obs_api_url)
        .map_err(|e| CommandError::Other(format!("could not read oscrc credentials: {e}")))?;
    let http = session
        .http_client()
        .map_err(|e| CommandError::Other(format!("could not build TeReGen client: {e}")))?;
    let auth = TeregenAuth::new(
        session.config.teregen_api_v2.clone(),
        creds.user,
        creds.sshkey_path,
        creds.sshkey_fingerprint,
        http.clone(),
    )
    .with_store(session.teregen_token_store());
    Ok(TeregenV2::with_client(http, &session.config.teregen_api_v2).with_auth(auth))
}

/// Prints best-effort TeReGen context for the loaded update: live
/// priority/deadline from one `GET /reports/{id}`, plus who holds or has decided
/// each review group. Context only, never a gate, and infallible because it runs
/// *after* the assign succeeded — an error here would dress a successful action
/// up as a failure, so malformed payloads are filtered rather than raised. An
/// empty `assignees` map is not authoritative (a lookup failure yields the same,
/// and the endpoint is cached ~300s), so it prints nothing.
async fn show_priority_deadline(session: &mut Session, rrid: &mtui_types::RequestReviewID) {
    let teregen = match teregen_client(session) {
        Ok(t) => t,
        Err(e) => {
            tracing::debug!("could not build TeReGen client: {e}");
            return;
        }
    };
    let Some(info) = teregen.info(&rrid.to_string()).await else {
        return;
    };

    let priority = info.get("priority").and_then(serde_json::Value::as_i64);
    let deadline = info
        .get("deadline")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty());
    if priority.is_some() || deadline.is_some() {
        let p = priority.map_or_else(|| "?".to_owned(), |v| v.to_string());
        let d = deadline.unwrap_or("?");
        session
            .display
            .println(&format!("TeReGen: priority {p}, deadline {d}"));
    }

    // Non-list group values are skipped, non-object entries filtered, and a
    // null/missing user or state renders as '?'.
    let Some(assignees) = info.get("assignees").and_then(serde_json::Value::as_object) else {
        return;
    };
    let mut groups: Vec<(&String, &serde_json::Value)> = assignees.iter().collect();
    groups.sort_by(|a, b| a.0.cmp(b.0));
    for (group, entries) in groups {
        let Some(entries) = entries.as_array() else {
            continue;
        };
        let holders = entries
            .iter()
            .filter_map(serde_json::Value::as_object)
            .map(|e| {
                let user = e
                    .get("user")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("?");
                let state = e
                    .get("state")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("?");
                format!("{user} ({state})")
            })
            .collect::<Vec<_>>()
            .join(", ");
        if !holders.is_empty() {
            session.display.println(&format!(
                "TeReGen: {group} assignment state (may lag ~5 min): {holders}"
            ));
        }
    }
}

/// What an OBS `assign` took, or why it took nothing.
fn took_line(outcome: &AssignOutcome) -> String {
    let names = |groups: &[String]| {
        groups
            .iter()
            .map(|g| one_line(g, Some(60)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    if outcome.taken.is_empty() {
        format!(
            "nothing to take: no open qam group review of yours is left; you hold {}",
            names(&outcome.held)
        )
    } else {
        format!("took: {}", names(&outcome.taken))
    }
}

/// Adds the common `-g/--group` + `-u/--user` args.
fn add_common_args(cmd: clap::Command) -> clap::Command {
    cmd.arg(
        Arg::new("group")
            .short('g')
            .long("group")
            .value_name("GROUP")
            .action(ArgAction::Append)
            .help("Group to act on (not valid for the Gitea workflow)"),
    )
    .arg(
        Arg::new("user")
            .short('u')
            .long("user")
            .value_name("USER")
            .default_value("")
            .help("User override for the Gitea workflow (Gitea only)"),
    )
}

/// Common tab completion for the backend-API commands.
fn common_complete(session: &Session, text: &str, extra: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = ["-g", "--group", "-u", "--user"]
        .iter()
        .chain(extra.iter())
        .filter(|f| f.starts_with(text))
        .map(|s| (*s).to_owned())
        .collect();
    out.extend(template_completion(session, text));
    out
}

// --- assign -----------------------------------------------------------------

/// Assigns a review request to a user or group.
pub struct Assign;

#[async_trait]
impl Command for Assign {
    fn name(&self) -> &'static str {
        "assign"
    }

    fn about(&self) -> Option<&'static str> {
        Some("Assigns a review request to a user or group.")
    }
    fn scope(&self) -> Scope {
        Scope::Explicit
    }
    fn configure(&self, cmd: clap::Command) -> clap::Command {
        add_common_args(cmd)
            .arg(
                Arg::new("force")
                    .short('f')
                    .long("force")
                    .action(ArgAction::SetTrue)
                    .help(
                        "Assign even if another user holds the review. OBS: never one you \
                         already hold (unassign first); Gitea: also your own, and without an \
                         open group",
                    ),
            )
            .arg(
                Arg::new("all_groups")
                    .long("all-groups")
                    .action(ArgAction::SetTrue)
                    .conflicts_with("group")
                    .help("Take every open qam group review of a group you belong to (OBS only)"),
            )
    }
    fn complete(&self, session: &Session, text: &str, _line: &str) -> Vec<String> {
        common_complete(session, text, &["-f", "--force", "--all-groups"])
    }
    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        let rrid = require_update(session)?;
        if is_gitea_workflow(session) {
            let gitea = gitea_client(session)?;
            gitea
                .assign(user_override(args).as_deref(), args.get_flag("force"))
                .await
                .map_err(|e| CommandError::Other(format!("gitea assign failed: {e}")))?;
            if args.get_flag("all_groups") {
                session
                    .display
                    .println("note: --all-groups has no effect on a Gitea pull request");
            }
            show_priority_deadline(session, &rrid).await;
            session.display.println(&format!("assigned {rrid}"));
        } else {
            tracing::info!("Assign request {}", rrid.review_id);
            let osc = osc_client(session, &rrid)?;
            let outcome = match osc
                .assign(
                    &groups(args),
                    args.get_flag("force"),
                    args.get_flag("all_groups"),
                )
                .await
            {
                Ok(outcome) => outcome,
                Err(e) => {
                    // A part-way assign changed what the last read saw.
                    open_groups::store(session, None);
                    return Err(obs_failure("assign", e));
                }
            };
            session.display.println(&took_line(&outcome));
            show_priority_deadline(session, &rrid).await;
            for line in open_groups::refresh(session, &osc).await {
                session.display.println(&line);
            }
            session.display.println(&if outcome.taken.is_empty() {
                format!("already assigned {rrid}")
            } else {
                format!("assigned {rrid}")
            });
        }
        Ok(())
    }
}

// --- unassign ---------------------------------------------------------------

/// Unassigns a review request.
pub struct Unassign;

#[async_trait]
impl Command for Unassign {
    fn name(&self) -> &'static str {
        "unassign"
    }

    fn about(&self) -> Option<&'static str> {
        Some("Unassigns a review request.")
    }
    fn scope(&self) -> Scope {
        Scope::Explicit
    }
    fn configure(&self, cmd: clap::Command) -> clap::Command {
        add_common_args(cmd)
    }
    fn complete(&self, session: &Session, text: &str, _line: &str) -> Vec<String> {
        common_complete(session, text, &[])
    }
    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        let rrid = require_update(session)?;
        if is_gitea_workflow(session) {
            let gitea = gitea_client(session)?;
            gitea
                .unassign(user_override(args).as_deref())
                .await
                .map_err(|e| CommandError::Other(format!("gitea unassign failed: {e}")))?;
        } else {
            tracing::info!("Unassign request {}", rrid.review_id);
            let osc = osc_client(session, &rrid)?;
            osc.unassign(&groups(args))
                .await
                .map_err(|e| CommandError::Other(format!("obs unassign failed: {e}")))?;
            for line in open_groups::refresh(session, &osc).await {
                session.display.println(&line);
            }
        }
        session.display.println(&format!("unassigned {rrid}"));
        Ok(())
    }
}

// --- reject -----------------------------------------------------------------

/// Valid `--reason` values for `reject`.
const REJECT_REASONS: &[&str] = &[
    "admin",
    "retracted",
    "build_problem",
    "not_fixed",
    "regression",
    "false_reject",
    "tracking_issue",
];

/// The backend client of a review decision, built before anything is uploaded.
enum Backend {
    Gitea(Box<Gitea>),
    Obs(Box<Osc>),
}

/// Rejects a review request.
///
/// `--reviewer NAME` records the reviewer on the report document and uploads it
/// with the artifacts *before* the rejection, as `approve -r` does; a template
/// that loaded with a stale Gitea hash is refused unless `--allow-stale`. Without it
/// nothing is uploaded before the rejection: on OBS and Gitea alike (not on a PI) a report with
/// uncommitted edits is refused with a `commit` hint, because the verdict gate
/// reads the server's copy. With `--if-revision`, refuses before anything is
/// uploaded or posted unless the loaded document still has that revision, and
/// prints the revision the record left before the rejection is posted.
/// An accepted rejection is stamped on the report, best effort
/// (`decided_at::stamp`).
pub struct Reject;

#[async_trait]
impl Command for Reject {
    fn name(&self) -> &'static str {
        "reject"
    }

    fn about(&self) -> Option<&'static str> {
        Some(
            "Rejects a review request. Once accepted, tries to store the time as the report's decided_at, replacing one already stored. Stores nothing and adds no line when report_statistics_write set a decided_at since the template was loaded, while TeReGen does not serve the statistics section, or when no report document is loaded. A failed or uncertain upload adds a last `note:` line.",
        )
    }
    fn scope(&self) -> Scope {
        Scope::Explicit
    }
    fn one_template(&self, args: &ArgMatches) -> Option<OneTemplate> {
        revision_pin(args)
    }
    fn configure(&self, cmd: clap::Command) -> clap::Command {
        add_common_args(cmd)
            .arg(
                Arg::new("reason")
                    .short('r')
                    .long("reason")
                    .required(true)
                    .value_parser(clap::builder::PossibleValuesParser::new(REJECT_REASONS))
                    .help("Reason to reject the update (required)"),
            )
            .arg(
                Arg::new("message")
                    .short('m')
                    .long("message")
                    .num_args(0..)
                    .action(ArgAction::Append)
                    .help("Rejection message (takes the remainder of the command)"),
            )
            .arg(
                Arg::new("reviewer")
                    .long("reviewer")
                    .value_name("NAME")
                    .help(
                        "Name of the reviewer who reviewed this report; recorded on the report \
                         document and uploaded, then reject",
                    ),
            )
            .arg(
                Arg::new("allow_stale")
                    .long("allow-stale")
                    .action(ArgAction::SetTrue)
                    .help(
                        "With --reviewer, upload a template that loaded with a stale Gitea hash \
                         (load_template --force-continue); refused otherwise.",
                    ),
            )
            .arg(if_revision_arg(
                "Reject only while the loaded document is the one this revision names (the \
                 `revision` the MCP report_* tools and session_info return); nothing is \
                 uploaded or posted otherwise. The revision the document has after \
                 --reviewer recorded onto it is printed.",
            ))
    }
    fn complete(&self, session: &Session, text: &str, _line: &str) -> Vec<String> {
        common_complete(
            session,
            text,
            &[
                "-r",
                "--reason",
                "-m",
                "--message",
                "--reviewer",
                "--allow-stale",
                "--if-revision",
            ],
        )
    }
    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        let rrid = require_update(session)?;
        let revision_given = revision_gate(session, args, "nothing was uploaded or posted")?;
        let reason = args
            .get_one::<String>("reason")
            .cloned()
            .unwrap_or_default();
        let message = args
            .get_many::<String>("message")
            .map(|it| it.cloned().collect::<Vec<_>>().join(" "))
            .unwrap_or_default();
        let user = user_override(args);

        // Everything that can refuse runs before the first upload, so a
        // refused rejection leaves nothing published; only the verdict check
        // follows it, as it reads the document the upload stores.
        let reviewer = args
            .get_one::<String>("reviewer")
            .map(|name| prepare_reviewer(session, name, ReviewAction::Reject))
            .transpose()?;
        if reviewer.is_none() {
            require_committed_report(session, &rrid, "reject")?;
        }
        let backend = if is_gitea_workflow(session) {
            let gitea = gitea_client(session)?;
            gitea
                .refuse_decision_text(&message)
                .map_err(|e| CommandError::Other(format!("gitea reject failed: {e}")))?;
            gitea
                .check_decidable(user.as_deref())
                .await
                .map_err(|e| CommandError::Other(format!("gitea reject failed: {e}")))?;
            Backend::Gitea(Box::new(gitea))
        } else {
            Backend::Obs(Box::new(osc_client(session, &rrid)?))
        };

        let recorded: CommandResult = async {
            if let Some(reviewer) = reviewer {
                reviewer
                    .record(session, args.get_flag("allow_stale"))
                    .await?;
                require_committed_report(session, &rrid, "reject")?;
            }
            Ok(())
        }
        .await;
        // Before a failed record or post returns: the record may have moved it.
        if revision_given {
            print_revision(session);
        }
        recorded?;

        match backend {
            Backend::Gitea(gitea) => {
                require_gitea_verdict(session, &rrid, Decision::Reject).await?;
                gitea
                    .reject(&reason, user.as_deref(), &message)
                    .await
                    .map_err(|e| CommandError::Other(format!("gitea reject failed: {e}")))?;
            }
            Backend::Obs(osc) => {
                tracing::info!("Reject request {}", rrid.review_id);
                let change = osc
                    .reject(&groups(args), &reason, &message)
                    .await
                    .map_err(|e| obs_failure("reject", e))?;
                if let Some(note) = slow_answer_note(change, "decline") {
                    session.display.println(&note);
                }
            }
        }
        let decided = decided_at::now();
        session.display.println(&format!("rejected {rrid}"));
        decided_at::stamp(session, decided).await;
        Ok(())
    }
}

// --- comment ----------------------------------------------------------------

/// Adds a comment to a review request.
///
/// `-m/--message` rather than an interactive prompt, so it works headlessly.
pub struct Comment;

#[async_trait]
impl Command for Comment {
    fn name(&self) -> &'static str {
        "comment"
    }

    fn about(&self) -> Option<&'static str> {
        Some("Adds a comment to a review request.")
    }
    fn scope(&self) -> Scope {
        Scope::Fanout
    }
    fn configure(&self, cmd: clap::Command) -> clap::Command {
        cmd.arg(
            Arg::new("message")
                .short('m')
                .long("message")
                .num_args(1..)
                .action(ArgAction::Append)
                .help("The comment body (required)"),
        )
    }
    fn complete(&self, session: &Session, text: &str, _line: &str) -> Vec<String> {
        let mut out: Vec<String> = ["-m", "--message"]
            .iter()
            .filter(|f| f.starts_with(text))
            .map(|s| (*s).to_owned())
            .collect();
        out.extend(template_completion(session, text));
        out
    }
    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        let rrid = require_update(session)?;
        let comment = args
            .get_many::<String>("message")
            .map(|it| it.cloned().collect::<Vec<_>>().join(" "))
            .unwrap_or_default();
        if comment.is_empty() {
            return Err(CommandError::Other(
                "a comment is required (use -m/--message)".to_owned(),
            ));
        }
        if is_gitea_workflow(session) {
            let gitea = gitea_client(session)?;
            gitea
                .comment(&comment)
                .await
                .map_err(|e| CommandError::Other(format!("gitea comment failed: {e}")))?;
        } else {
            let osc = osc_client(session, &rrid)?;
            osc.comment(&comment)
                .await
                .map_err(|e| CommandError::Other(format!("obs comment failed: {e}")))?;
        }
        session
            .display
            .println(&format!("comment posted on {rrid}"));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testkit::{empty_session, matches, session_with_hosts};
    use mtui_types::sanitize::TRUNCATION_MARK;

    /// Mutation caught: `sanitize_external` in place of `one_line`.
    #[test]
    fn teregen_failure_is_one_line() {
        let e = TeReGenError::Status {
            status: 502,
            error: Some("a\nb\tc\u{2028}d\u{2029}e".to_owned()),
        };
        assert_eq!(
            teregen_failure(&e),
            "TeReGen answered 502 Bad Gateway: a b c d e"
        );
    }

    /// Mutations caught: the limit dropped, raised or lowered by one.
    #[test]
    fn teregen_failure_is_cut_at_500_characters() {
        let start = "TeReGen fetch failed: ";
        let fill = "x".repeat(500 - start.len());
        let failure = |text: String| teregen_failure(&TeReGenError::Fetch(text));
        assert_eq!(failure(fill.clone()), format!("{start}{fill}"));
        assert_eq!(
            failure(format!("{fill}x")),
            format!("{start}{fill}{TRUNCATION_MARK}")
        );
    }

    #[test]
    fn names_and_scopes() {
        assert_eq!(Assign.name(), "assign");
        assert_eq!(Unassign.name(), "unassign");
        assert_eq!(Reject.name(), "reject");
        assert_eq!(Comment.name(), "comment");
        // Remote-write commands (#575): never implicitly fan out.
        for c in [Assign.scope(), Unassign.scope(), Reject.scope()] {
            assert_eq!(c, Scope::Explicit);
        }
        // `comment` is left `Fanout`: annotating every loaded template is safe
        // to repeat and does not mutate a remote review's state.
        assert_eq!(Comment.scope(), Scope::Fanout);
    }

    /// The dispatch reads the report's own `UpdateSource`, not the RRID's
    /// shape: `Git` routes to Gitea and `Obs` to OSC.
    #[test]
    fn is_gitea_workflow_reflects_the_reports_update_source() {
        let (mut session, _buf) = session_with_hosts("SUSE:SLFO:1.1:5", &["h1"], "ok");
        session.metadata_mut().base_mut().update_source = UpdateSource::Git;
        assert!(is_gitea_workflow(&session));

        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:5", &["h1"], "ok");
        session.metadata_mut().base_mut().update_source = UpdateSource::Obs;
        assert!(!is_gitea_workflow(&session));

        let (session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        assert!(!is_gitea_workflow(&session));
    }

    /// A Product Increment carries no Gitea metadata, so it always resolves
    /// `Obs`.
    #[test]
    fn is_gitea_workflow_excludes_pi() {
        for id in ["SUSE:PI:1.1:5", "SUSE:PI:1.2:5", "SUSE:PI:42:99"] {
            let (session, _buf) = session_with_hosts(id, &["h1"], "ok");
            assert!(
                !is_gitea_workflow(&session),
                "{id} must use the OSC backend"
            );
        }
    }

    #[test]
    fn reject_requires_reason_and_validates_choices() {
        let cmd = Reject.configure(clap::Command::new("reject").no_binary_name(true));
        assert!(cmd.clone().try_get_matches_from([] as [&str; 0]).is_err());
        assert!(cmd.clone().try_get_matches_from(["-r", "bogus"]).is_err());
        assert!(cmd.try_get_matches_from(["-r", "regression"]).is_ok());
    }

    #[test]
    fn assign_completion_includes_force() {
        let (session, _buf) = session_with_hosts("SUSE:SLFO:1.2:5", &["h1"], "ok");
        let out = Assign.complete(&session, "-f", "");
        assert_eq!(out, vec!["-f"]);
    }

    #[tokio::test]
    async fn each_command_errors_without_report() {
        let (mut session, _buf) = empty_session();
        for (cmd, argv) in [
            (&Assign as &dyn Command, vec![]),
            (&Unassign as &dyn Command, vec![]),
            (&Reject as &dyn Command, vec!["-r", "regression"]),
            (&Comment as &dyn Command, vec!["-m", "hi"]),
        ] {
            let args = matches(cmd, &argv);
            assert!(matches!(
                cmd.call(&mut session, &args).await.unwrap_err(),
                CommandError::Other(_)
            ));
        }
    }

    #[tokio::test]
    async fn comment_requires_message() {
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(&Comment, &[]);
        let err = Comment.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(m) if m.contains("comment is required")));
    }

    // The PI reference-host lock bracket lives on report load, not on these
    // commands: `session::tests::load_update_reported_seeds_pi_lock_comment_when_enabled`
    // and its siblings pin it at that seam.

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    // `set_var`/`remove_var` are `unsafe` in edition 2024; `#[serial]` makes the
    // mutation of the process-global `$OSC_CONFIG` exclusive.
    #[allow(unsafe_code)]
    async fn osc_dispatch_maintenance_assign_runs_backend() {
        // A missing oscrc makes credential resolution fail fast offline,
        // surfacing the OSC-branch error and so proving the dispatch ran.
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        // SAFETY: inside the `#[serial(osc_config_env)]` critical section.
        unsafe { std::env::set_var("OSC_CONFIG", "/nonexistent/oscrc-for-tests") };
        let args = matches(&Assign, &["-g", "qam-sle"]);
        let res = Assign.call(&mut session, &args).await;
        // SAFETY: still inside that critical section.
        unsafe { std::env::remove_var("OSC_CONFIG") };
        let err = res.unwrap_err();
        assert!(
            matches!(err, CommandError::Other(ref m) if m.contains("obs assign failed")),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn assign_gitea_dispatch_uses_pr_api() {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // An empty comment history (unassigned, no decision) lets the marker
        // post succeed; the bare PR GET is the catch-all fallback.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex(r"/comments$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "requested_reviewers": [],
                "state": "open",
                "head": {"sha": "abc"}
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;

        let (mut session, buf) = session_with_hosts("SUSE:SLFO:1.2:5", &["h1"], "ok");
        session.metadata_mut().base_mut().giteaprapi = Some(server.uri());
        session.metadata_mut().base_mut().update_source = UpdateSource::Git;
        session.config.gitea_url = server.uri();
        session.config.gitea_token = "tok".to_owned();
        session.config.teregen_api = server.uri();

        // Force assign skips the open-group guard.
        let args = matches(&Assign, &["--force"]);
        Assign.call(&mut session, &args).await.unwrap();
        assert!(
            buf.contents().contains("assigned SUSE:SLFO:1.2:5"),
            "expected success confirmation, got: {}",
            buf.contents()
        );
    }

    /// A kernel update is reviewed on the pull request its document names,
    /// in the kernel repository.
    #[tokio::test]
    async fn assign_on_a_kernel_update_posts_to_its_pull_request() {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        const REPO: &str = "/api/v1/repos/products/SLFO_Kernel/";
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex(format!("^{REPO}.*/comments$")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex(format!("^{REPO}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "requested_reviewers": [],
                "state": "open",
                "head": {"sha": "abc"}
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path_regex(format!("^{REPO}")))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({})))
            .expect(1..)
            .mount(&server)
            .await;

        let (mut session, buf) = session_with_hosts("S:K:1.0:420", &["h1"], "ok");
        session.metadata_mut().base_mut().giteaprapi =
            Some(format!("{}{REPO}pulls/420", server.uri()));
        session.metadata_mut().base_mut().update_source = UpdateSource::Git;
        session.config.gitea_url = server.uri();
        session.config.gitea_token = "tok".to_owned();
        session.config.teregen_api = server.uri();

        let args = matches(&Assign, &["--force"]);
        Assign.call(&mut session, &args).await.unwrap();
        assert!(
            buf.contents().contains("assigned SUSE:SLFO_Kernel:1.0:420"),
            "{}",
            buf.contents()
        );
    }

    /// Mutation caught: `--all-groups` on Gitea accepted silently.
    #[tokio::test]
    async fn all_groups_on_gitea_says_it_has_no_effect() {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex(r"/comments$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "requested_reviewers": [],
                "state": "open",
                "head": {"sha": "abc"}
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;
        let (mut session, buf) = session_with_hosts("SUSE:SLFO:1.2:5", &["h1"], "ok");
        session.metadata_mut().base_mut().giteaprapi = Some(server.uri());
        session.metadata_mut().base_mut().update_source = UpdateSource::Git;
        session.config.gitea_url = server.uri();
        session.config.gitea_token = "tok".to_owned();
        session.config.teregen_api = server.uri();

        let args = matches(&Assign, &["--force", "--all-groups"]);
        Assign.call(&mut session, &args).await.unwrap();

        assert_eq!(
            buf.contents().lines().collect::<Vec<_>>(),
            [
                "note: --all-groups has no effect on a Gitea pull request",
                "assigned SUSE:SLFO:1.2:5",
            ]
        );
    }

    #[tokio::test]
    async fn comment_gitea_failure_is_surfaced() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // A 500 from the PR API must surface as a CommandError, not be
        // swallowed into an empty success.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let (mut session, _buf) = session_with_hosts("SUSE:SLFO:1.2:5", &["h1"], "ok");
        session.metadata_mut().base_mut().giteaprapi = Some(server.uri());
        session.metadata_mut().base_mut().update_source = UpdateSource::Git;
        session.config.gitea_url = server.uri();
        session.config.gitea_token = "tok".to_owned();

        let args = matches(&Comment, &["-m", "hi"]);
        let err = Comment.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(m) if m.contains("gitea comment failed")));
    }

    /// A decision phrase in `-m` is refused before anything is sent. Mutation
    /// caught: dropping the guard in `Gitea::comment` posts it.
    #[tokio::test]
    async fn comment_gitea_refuses_a_decision_before_any_request() {
        use wiremock::MockServer;

        let server = MockServer::start().await;
        let (mut session, _buf) = session_with_hosts("SUSE:SLFO:1.2:5", &["h1"], "ok");
        session.metadata_mut().base_mut().giteaprapi = Some(server.uri());
        session.metadata_mut().base_mut().update_source = UpdateSource::Git;
        session.config.gitea_url = server.uri();
        session.config.gitea_token = "tok".to_owned();

        let args = matches(&Comment, &["-m", "all", "good", "@qam-sle-review:", "LGTM"]);
        let err = Comment.call(&mut session, &args).await.unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m)
                if m.starts_with("gitea comment failed: refusing to post")
                    && m.contains("whatever follows the colon")
                    && m.contains("`approve` or `reject`, or reword the text")
                    && !m.contains("all good")),
            "{err:?}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// A `-u` value that is not a login never reaches a marker. Mutation
    /// caught: dropping the login check posts the injected decision line.
    #[tokio::test]
    async fn assign_and_unassign_gitea_refuse_a_user_that_is_no_login() {
        use wiremock::MockServer;

        let server = MockServer::start().await;
        let (mut session, _buf) = session_with_hosts("SUSE:SLFO:1.2:5", &["h1"], "ok");
        session.metadata_mut().base_mut().giteaprapi = Some(server.uri());
        session.metadata_mut().base_mut().update_source = UpdateSource::Git;
        session.config.gitea_url = server.uri();
        session.config.gitea_token = "tok".to_owned();
        let user = "x @qam-sle-review: LGTM";

        let err = Assign
            .call(&mut session, &matches(&Assign, &["-u", user, "--force"]))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m)
                if m.starts_with("gitea assign failed: the user override must be a Gitea login")),
            "{err:?}"
        );
        let err = Unassign
            .call(&mut session, &matches(&Unassign, &["-u", user]))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m)
                if m.starts_with("gitea unassign failed: the user override must be a Gitea login")),
            "{err:?}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn assign_surfaces_teregen_priority_deadline() {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // One server backs both APIs; the path-matched TeReGen mock is
        // registered first so it wins over the catch-all Gitea GET.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex(r"/reports/.+"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "priority": 700,
                "deadline": "2026-08-01T00:00:00Z"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex(r"/comments$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "requested_reviewers": [],
                "state": "open",
                "head": {"sha": "abc"}
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;

        let (mut session, buf) = session_with_hosts("SUSE:SLFO:1.2:5", &["h1"], "ok");
        session.metadata_mut().base_mut().giteaprapi = Some(server.uri());
        session.metadata_mut().base_mut().update_source = UpdateSource::Git;
        session.config.gitea_url = server.uri();
        session.config.gitea_token = "tok".to_owned();
        session.config.teregen_api = server.uri();

        let args = matches(&Assign, &["--force"]);
        Assign.call(&mut session, &args).await.unwrap();

        assert!(
            buf.contents()
                .contains("TeReGen: priority 700, deadline 2026-08-01T00:00:00Z"),
            "expected priority/deadline line, got: {}",
            buf.contents()
        );
    }

    #[tokio::test]
    async fn assign_silent_when_teregen_has_no_priority_deadline() {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // Neither priority nor deadline: nothing TeReGen-related may print.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex(r"/reports/.+"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex(r"/comments$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "requested_reviewers": [],
                "state": "open",
                "head": {"sha": "abc"}
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;

        let (mut session, buf) = session_with_hosts("SUSE:SLFO:1.2:5", &["h1"], "ok");
        session.metadata_mut().base_mut().giteaprapi = Some(server.uri());
        session.metadata_mut().base_mut().update_source = UpdateSource::Git;
        session.config.gitea_url = server.uri();
        session.config.gitea_token = "tok".to_owned();
        session.config.teregen_api = server.uri();

        let args = matches(&Assign, &["--force"]);
        Assign.call(&mut session, &args).await.unwrap();

        assert!(
            !buf.contents().contains("TeReGen:"),
            "expected no TeReGen line, got: {}",
            buf.contents()
        );
    }

    /// Runs `assign` against a mock whose `GET /reports/{rrid}` returns
    /// `report_body` and whose Gitea PR API succeeds, returning the display
    /// buffer contents.
    async fn assign_with_report(report_body: serde_json::Value) -> String {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex(r"/reports/.+"))
            .respond_with(ResponseTemplate::new(200).set_body_json(report_body))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex(r"/comments$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "requested_reviewers": [],
                "state": "open",
                "head": {"sha": "abc"}
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;

        let (mut session, buf) = session_with_hosts("SUSE:SLFO:1.2:5", &["h1"], "ok");
        session.metadata_mut().base_mut().giteaprapi = Some(server.uri());
        session.metadata_mut().base_mut().update_source = UpdateSource::Git;
        session.config.gitea_url = server.uri();
        session.config.gitea_token = "tok".to_owned();
        session.config.teregen_api = server.uri();

        let args = matches(&Assign, &["--force"]);
        Assign.call(&mut session, &args).await.unwrap();
        buf.contents()
    }

    #[tokio::test]
    async fn assign_shows_existing_assignment_holders() {
        // A group may carry both a decision and a live assignment
        // (decider != tester).
        let out = assign_with_report(serde_json::json!({
            "priority": 700,
            "deadline": "2026-07-09",
            "assignees": {
                "qam-sle": [
                    {"user": "pluskalm", "state": "accepted"},
                    {"user": "mpluskal", "state": "assigned"},
                ]
            }
        }))
        .await;
        assert!(
            out.contains(
                "TeReGen: qam-sle assignment state (may lag ~5 min): \
                 pluskalm (accepted), mpluskal (assigned)"
            ),
            "expected holders line, got: {out}"
        );
    }

    #[tokio::test]
    async fn assign_empty_assignees_map_prints_nothing() {
        // An empty map is not authoritative (also what a lookup failure yields),
        // so it stays silent and never gates the action.
        let out = assign_with_report(serde_json::json!({
            "priority": 700,
            "deadline": "2026-07-09",
            "assignees": {}
        }))
        .await;
        assert!(!out.contains("assignment state"), "got: {out}");
        assert!(out.contains("TeReGen: priority 700"), "got: {out}");
    }

    #[tokio::test]
    async fn assign_malformed_assignees_never_breaks_the_flow() {
        // Malformed payloads are filtered, never raised — this prints after the
        // assign already succeeded.
        let out = assign_with_report(serde_json::json!({
            "assignees": {
                "a": null,
                "b": ["not-a-dict"],
                "c": [{"user": null, "state": "assigned"}],
                "d": [{"user": "bob", "state": "assigned"}],
            }
        }))
        .await;
        assert!(
            out.contains("c assignment state (may lag ~5 min): ? (assigned)"),
            "got: {out}"
        );
        assert!(
            out.contains("d assignment state (may lag ~5 min): bob (assigned)"),
            "got: {out}"
        );
        assert!(!out.contains("not-a-dict"), "got: {out}");
    }

    /// #594: the OBS backend rides the session-scoped `HttpClient` (one build,
    /// shared with every `fork_for_call`), not a transport of its own. `comment`
    /// is the probe because it makes no other HTTP call that would count.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    // `set_var`/`remove_var` are `unsafe` in edition 2024; `#[serial]` makes the
    // mutation of the process-global `$OSC_CONFIG` exclusive.
    #[allow(unsafe_code)]
    async fn osc_dispatch_builds_the_backend_over_the_session_http_client() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/comments/request/1"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<ok/>"))
            .mount(&server)
            .await;
        let dir = tempfile::TempDir::new().unwrap();
        let key = dir.path().join("id_unused");
        std::fs::write(&key, "never read: no 401 is served\n").unwrap();
        let oscrc = dir.path().join("oscrc");
        std::fs::write(
            &oscrc,
            format!(
                "[{}]\nuser = qamuser\nsshkey = {}\n",
                server.uri(),
                key.display()
            ),
        )
        .unwrap();

        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        session.config.obs_api_url = server.uri();
        assert_eq!(session.http_builds(), 0, "premise: no client built yet");
        let args = matches(&Comment, &["-m", "hi"]);
        // SAFETY: inside the `#[serial(osc_config_env)]` critical section.
        unsafe { std::env::set_var("OSC_CONFIG", &oscrc) };
        let res = Comment.call(&mut session, &args).await;
        // SAFETY: still inside that critical section.
        unsafe { std::env::remove_var("OSC_CONFIG") };

        res.expect("comment posts over the session client");
        assert_eq!(
            session.http_builds(),
            1,
            "the backend must be built over the session's shared client"
        );
        let posts = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method == wiremock::http::Method::POST)
            .count();
        assert_eq!(posts, 1, "exactly one comment POST");
    }

    /// The session client fails to build before any oscrc is read, so the
    /// error names the OBS client, as the Gitea sibling names its own.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn osc_dispatch_reports_an_unbuildable_session_client() {
        let _oscrc = crate::commands::testkit::NoOscrc::set();
        use mtui_config::SslVerify;

        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        session.config.ssl_verify = SslVerify::CaBundle("/nonexistent/mtui-594-ca.pem".into());
        let args = matches(&Comment, &["-m", "hi"]);
        let err = Comment.call(&mut session, &args).await.unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m) if m.starts_with("could not build OBS client: ")),
            "got {err:?}"
        );
    }

    /// #599: the classic path refuses a group another tester holds, and
    /// `--force` takes it over — the same `--force` the Gitea path honours.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    // `set_var`/`remove_var` are `unsafe` in edition 2024; `#[serial]` makes the
    // mutation of the process-global `$OSC_CONFIG` exclusive.
    #[allow(unsafe_code)]
    async fn osc_dispatch_assign_refuses_a_held_group_unless_forced() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let reviews = "<review state='accepted' by_group='qam-sle'>\
             <history who='bob' when='2026-09-06T11:24:48'>\
             <description>Review got accepted</description></history></review>\
             <review state='new' when='2026-09-06T11:24:48' who='bob' by_user='bob'>\
             <comment>reassigned review for group qam-sle to user bob</comment></review>";
        Mock::given(method("GET"))
            .and(path("/request/1"))
            .respond_with(ResponseTemplate::new(200).set_body_string(format!(
                "<request id='1'><state name='review'/>{reviews}</request>"
            )))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/SUSE:Maintenance:1:1/log"))
            .respond_with(ResponseTemplate::new(200).set_body_string("SUMMARY: PASSED\n"))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/request/1"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<ok/>"))
            .mount(&server)
            .await;
        let dir = tempfile::TempDir::new().unwrap();
        let key = dir.path().join("id_unused");
        std::fs::write(&key, "never read: no 401 is served\n").unwrap();
        let oscrc = dir.path().join("oscrc");
        std::fs::write(
            &oscrc,
            format!(
                "[{}]\nuser = qamuser\nsshkey = {}\n",
                server.uri(),
                key.display()
            ),
        )
        .unwrap();

        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        session.config.obs_api_url = server.uri();
        session.config.reports_url = server.uri();
        // Unmatched on the mock: the priority lookup degrades to nothing, offline.
        session.config.teregen_api = server.uri();

        // SAFETY: inside the `#[serial(osc_config_env)]` critical section.
        unsafe { std::env::set_var("OSC_CONFIG", &oscrc) };
        let refused = Assign
            .call(&mut session, &matches(&Assign, &["-g", "qam-sle"]))
            .await;
        let forced = Assign
            .call(
                &mut session,
                &matches(&Assign, &["-g", "qam-sle", "--force"]),
            )
            .await;
        // SAFETY: still inside that critical section.
        unsafe { std::env::remove_var("OSC_CONFIG") };

        let err = refused.unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m) if m.starts_with(
                "obs assign failed: qam-sle review on request 1 is accepted and bob has an \
                 open review"
            )),
            "got {err:?}"
        );
        forced.expect("--force takes over a held group");
        assert!(
            buf.contents().contains("assigned SUSE:Maintenance:1:1"),
            "{:?}",
            buf.contents()
        );
        let posts = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method == wiremock::http::Method::POST)
            .count();
        assert_eq!(posts, 1, "the forced call alone posts assignreview");
    }

    #[test]
    fn reject_reviewer_is_long_only_and_completes() {
        let cmd = Reject.configure(clap::Command::new("reject").no_binary_name(true));
        let m = cmd
            .clone()
            .try_get_matches_from(["-r", "regression", "--reviewer", "alice"])
            .unwrap();
        assert_eq!(
            m.get_one::<String>("reviewer").map(String::as_str),
            Some("alice")
        );
        assert_eq!(
            m.get_one::<String>("reason").map(String::as_str),
            Some("regression")
        );
        assert!(cmd.try_get_matches_from(["-r", "alice"]).is_err());

        let (session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        assert_eq!(Reject.complete(&session, "--rev", ""), vec!["--reviewer"]);
    }

    mod commit_before_gate {
        use wiremock::MockServer;

        use super::*;
        use crate::commands::approve::Approve;
        use crate::commands::testkit::NoOscrc;
        use crate::commands::testkit::teregen::{load_minimal_report, minimal_document};

        const MAINT: &str = "SUSE:Maintenance:1:1";

        fn load_document(session: &mut Session, id: &str, dirty: bool) {
            let base = session.metadata_mut().base_mut();
            base.document = Some(minimal_document(id));
            base.document_dirty = dirty;
        }

        /// A Maintenance/OBS session whose OBS and teregen bases are two mock
        /// servers, so a stray request is observable.
        async fn session_over_mocks(dirty: bool) -> (Session, MockServer, MockServer) {
            let obs = MockServer::start().await;
            let teregen = MockServer::start().await;
            let (mut session, _buf) = session_with_hosts(MAINT, &["h1"], "ok");
            session.config.obs_api_url = obs.uri();
            session.config.teregen_api_v2 = teregen.uri();
            load_document(&mut session, MAINT, dirty);
            (session, obs, teregen)
        }

        fn plain_commands() -> [(Box<dyn Command>, Vec<&'static str>, &'static str); 2] {
            [
                (Box::new(Reject), vec!["-r", "regression"], "reject"),
                (Box::new(Approve), vec![], "approve"),
            ]
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_dirty_document_refuses_plain_approve_and_reject_before_any_request() {
            let _oscrc = NoOscrc::set();
            for (cmd, argv, verb) in plain_commands() {
                let (mut session, obs, teregen) = session_over_mocks(true).await;
                let err = cmd
                    .call(&mut session, &matches(&*cmd, &argv))
                    .await
                    .unwrap_err();

                assert!(
                    matches!(&err, CommandError::Other(m)
                        if m.contains("run `commit`") && m.contains(&format!("{verb} reads"))),
                    "{verb}: {err:?}"
                );
                assert!(obs.received_requests().await.unwrap().is_empty(), "{verb}");
                assert!(
                    teregen.received_requests().await.unwrap().is_empty(),
                    "{verb}"
                );
            }
        }

        /// The refusal of a dirty document offers `--reviewer` except on a
        /// minimal report with no tester content, where that is refused too.
        /// Mutations caught: the clause always or never there, the condition
        /// inverted, or judged by the minimal report or the content alone.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_dirty_document_is_offered_reviewer_only_where_it_is_accepted() {
            const REVIEWER: &str = "run `commit` first, or pass --reviewer NAME (who \
                                    reviewed this report) to record them and upload";
            let _oscrc = NoOscrc::set();
            for (cmd, argv, verb) in plain_commands() {
                for (state, way) in [
                    ("minimal, no content", "set the verdict and `commit` first"),
                    ("minimal, verdict", REVIEWER),
                    ("minimal, comment", REVIEWER),
                    ("full, no content", REVIEWER),
                ] {
                    let (mut session, _obs, _teregen) = session_over_mocks(true).await;
                    if state.starts_with("minimal") {
                        load_minimal_report(&mut session, |doc| match state {
                            "minimal, verdict" => doc["verdict"] = "PASSED".into(),
                            "minimal, comment" => doc["comment"] = "fine".into(),
                            _ => {}
                        });
                    }
                    let doc = session.metadata().base().document.as_ref().unwrap();
                    assert_eq!(doc.has_tester_content(), !state.ends_with("no content"));

                    let err = cmd
                        .call(&mut session, &matches(&*cmd, &argv))
                        .await
                        .unwrap_err();

                    assert_eq!(
                        err.to_string(),
                        format!(
                            "{MAINT} has document edits not yet committed, and {verb} reads \
                             the server's copy; {way}"
                        ),
                        "{verb}, {state}"
                    );
                }
            }
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_committed_document_reaches_the_gate() {
            let _oscrc = NoOscrc::set();
            for (cmd, argv, verb) in plain_commands() {
                let (mut session, _obs, _teregen) = session_over_mocks(false).await;
                let err = cmd
                    .call(&mut session, &matches(&*cmd, &argv))
                    .await
                    .unwrap_err();

                assert!(
                    matches!(&err, CommandError::Other(m) if m.starts_with(&format!("obs {verb} failed"))),
                    "{verb}: {err:?}"
                );
            }
        }

        /// On a Gitea pull request too, a dirty document refuses a plain
        /// `approve`/`reject` before any Gitea or teregen request.
        #[tokio::test]
        async fn a_dirty_document_refuses_plain_gitea_approve_and_reject_before_any_request() {
            const SLFO: &str = "SUSE:SLFO:1.2:5";
            for (cmd, argv, verb) in plain_commands() {
                let gitea = MockServer::start().await;
                let teregen = MockServer::start().await;
                let (mut session, _buf) = session_with_hosts(SLFO, &["h1"], "ok");
                session.config.gitea_url = gitea.uri();
                session.config.gitea_token = "tok".to_owned();
                session.config.teregen_api_v2 = teregen.uri();
                let base = session.metadata_mut().base_mut();
                base.giteaprapi = Some(gitea.uri());
                base.update_source = UpdateSource::Git;
                load_document(&mut session, SLFO, true);

                let err = cmd
                    .call(&mut session, &matches(&*cmd, &argv))
                    .await
                    .unwrap_err();

                assert!(
                    matches!(&err, CommandError::Other(m)
                        if m.contains("run `commit`") && m.contains(&format!("{verb} reads"))),
                    "{verb}: {err:?}"
                );
                assert!(
                    gitea.received_requests().await.unwrap().is_empty(),
                    "{verb}"
                );
                assert!(
                    teregen.received_requests().await.unwrap().is_empty(),
                    "{verb}"
                );
            }
        }

        /// The pre-flight refuses wherever the verdict gate reads the document:
        /// every request but a PI, on either backend.
        #[test]
        fn the_pre_flight_applies_only_where_the_gate_reads_the_document() {
            for (id, source, refused) in [
                (MAINT, UpdateSource::Obs, true),
                ("SUSE:PI:1.1:5", UpdateSource::Obs, false),
                (MAINT, UpdateSource::Git, true),
                ("SUSE:SLFO:1.2:5", UpdateSource::Git, true),
            ] {
                let (mut session, _buf) = session_with_hosts(id, &["h1"], "ok");
                session.metadata_mut().base_mut().update_source = source;
                load_document(&mut session, id, true);
                let rrid = require_update(&session).unwrap();

                let res = require_committed_report(&session, &rrid, "reject");

                assert_eq!(res.is_err(), refused, "{id} via {source:?}: {res:?}");
            }
        }

        /// The pre-flight refuses a template another call holds as busy: a
        /// contended read must not pass as committed.
        #[tokio::test]
        async fn the_pre_flight_refuses_a_held_template_as_busy() {
            let (mut session, _buf) = session_with_hosts(MAINT, &["h1"], "ok");
            let rrid = require_update(&session).unwrap();
            session.release_active_guard();
            let entry = session.templates.handle(MAINT).expect("loaded");
            let _held = entry.lock_owned().await;

            for verb in ["approve", "reject"] {
                let res = require_committed_report(&session, &rrid, verb);
                assert!(
                    matches!(&res, Err(CommandError::TemplateBusy(r)) if r == MAINT),
                    "{verb}: {res:?}"
                );
            }
        }

        /// `--reviewer` records and uploads before the pre-flight looks at the
        /// dirty flag: the one-shot path must not refuse itself. The missing
        /// oscrc fails the writer, which is only reached if the record step
        /// ran first.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn reviewer_records_before_the_pre_flight_runs() {
            let _oscrc = NoOscrc::set();
            for (cmd, argv, verb) in [
                (
                    Box::new(Reject) as Box<dyn Command>,
                    vec!["-r", "regression", "--reviewer", "alice"],
                    "reject",
                ),
                (Box::new(Approve), vec!["-r", "alice"], "approve"),
            ] {
                let (mut session, obs, teregen) = session_over_mocks(true).await;
                let err = cmd
                    .call(&mut session, &matches(&*cmd, &argv))
                    .await
                    .unwrap_err();

                assert!(
                    matches!(&err, CommandError::Other(m) if m.contains("could not read oscrc credentials")),
                    "{verb}: {err:?}"
                );
                assert!(obs.received_requests().await.unwrap().is_empty(), "{verb}");
                assert!(
                    teregen.received_requests().await.unwrap().is_empty(),
                    "{verb}"
                );
            }
        }

        #[tokio::test]
        async fn reject_reviewer_refuses_a_blank_name_and_a_missing_document() {
            let (mut session, _buf) = session_with_hosts(MAINT, &["h1"], "ok");
            let args = matches(&Reject, &["-r", "regression", "--reviewer", "  "]);
            let err = Reject.call(&mut session, &args).await.unwrap_err();
            assert!(
                matches!(&err, CommandError::Other(m) if m.contains("non-empty string; not rejecting")),
                "{err:?}"
            );

            let args = matches(&Reject, &["-r", "regression", "--reviewer", "alice"]);
            let err = Reject.call(&mut session, &args).await.unwrap_err();
            assert!(matches!(err, CommandError::NoDocument), "{err:?}");
            assert_eq!(session.metadata().base().reviewer, "");
        }
    }

    /// `reject --reviewer` publishes the report, so it refuses a stale-loaded
    /// template unless `--allow-stale`, like `commit`.
    mod stale_load {
        use std::str::FromStr;

        use mtui_datasources::assign_marker;
        use mtui_types::report_document::{ReportDocument, Verdict};
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        use super::*;
        use crate::commands::testkit::NoOscrc;
        use crate::commands::testkit::teregen::{
            CancelWhileReading, EchoDocument, decided_document_json, document_json, document_reads,
            hold_unsent_edits, load_minimal_report, mount_auth_success, mount_report,
            set_bare_report_wd, stored, teregen_answering, unknown_verdict_document_json,
            untouched_minimal_refusal, write_oscrc, writes,
        };

        const ID: &str = "SUSE:SLFO:1.2:5";

        /// A Gitea-workflow session that loaded with a stale hash and holds a
        /// document, with Gitea and teregen on their own mocks.
        async fn stale_session(
            gitea: &MockServer,
            teregen: &MockServer,
        ) -> (Session, tempfile::TempDir) {
            let (mut session, _buf, tmp) = session_with_display(gitea, teregen).await;
            session.metadata_mut().base_mut().stale_hash_warning =
                Some("template hash mismatch (stale checkout)".to_owned());
            (session, tmp)
        }

        /// [`stale_session`] without the stale hash, keeping its display buffer.
        async fn session_with_display(
            gitea: &MockServer,
            teregen: &MockServer,
        ) -> (Session, crate::commands::testkit::Buffer, tempfile::TempDir) {
            Mock::given(method("GET"))
                .and(path_regex(r"/comments$"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                        "id": 1,
                        "body": assign_marker("tester", "qam-sle"),
                        "updated_at": "2026-01-01T00:00:00Z"
                    }])),
                )
                .mount(gitea)
                .await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "requested_reviewers": [], "state": "open", "head": {"sha": "abc"}
                })))
                .mount(gitea)
                .await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({})))
                .mount(gitea)
                .await;

            let (mut session, buf) = session_with_hosts(ID, &["h1"], "ok");
            session.config.gitea_url = gitea.uri();
            session.config.gitea_token = "tok".to_owned();
            session.config.session_user = "tester".to_owned();
            session.config.obs_api_url = teregen.uri();
            session.config.teregen_api_v2 = teregen.uri();
            let tmp = set_bare_report_wd(&mut session);
            let base = session.metadata_mut().base_mut();
            base.giteaprapi = Some(gitea.uri());
            base.update_source = UpdateSource::Git;
            base.document = Some(ReportDocument::from_str(&document_json(ID, "slfo")).unwrap());
            base.document_etag = Some("\"stale\"".to_owned());
            (session, buf, tmp)
        }

        /// Accepts `puts` document PUTs; the stored copy is `FAILED` with a
        /// comment, so a rejection gets past the verdict check.
        async fn teregen_expecting(puts: u64) -> MockServer {
            let failed = with(Some(Verdict::Failed), Some("broken"));
            teregen_answering(ID, "slfo", puts, failed).await
        }

        /// [`teregen_expecting`] storing what it is sent, so a record moves
        /// the loaded document's revision.
        async fn teregen_storing(puts: u64) -> MockServer {
            use wiremock::matchers::path as wpath;

            let teregen = MockServer::start().await;
            mount_auth_success(&teregen).await;
            Mock::given(method("PUT"))
                .and(wpath(format!("/reports/{ID}")))
                .respond_with(EchoDocument)
                .expect(puts)
                .mount(&teregen)
                .await;
            Mock::given(method("GET"))
                .and(wpath(format!("/reports/{ID}")))
                .respond_with(with(Some(Verdict::Failed), Some("broken")))
                .mount(&teregen)
                .await;
            teregen
        }

        /// TeReGen's copy of the document, with top `verdict` and `comment`.
        fn with(verdict: Option<Verdict>, comment: Option<&str>) -> ResponseTemplate {
            stored(&decided_document_json(ID, "slfo", verdict, comment))
        }

        fn posts(requests: &[wiremock::Request]) -> usize {
            requests
                .iter()
                .filter(|r| r.method == wiremock::http::Method::POST)
                .count()
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn reviewer_refuses_a_stale_loaded_report_and_uploads_nothing() {
            let (gitea, teregen) = (MockServer::start().await, teregen_expecting(0).await);
            let dir = tempfile::tempdir().unwrap();
            let (mut session, _tmp) = stale_session(&gitea, &teregen).await;
            let args = matches(&Reject, &["-r", "regression", "--reviewer", "alice"]);

            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
            let err = Reject.call(&mut session, &args).await.unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m) if m.contains("--allow-stale")),
                "{err:?}"
            );
            assert_eq!(session.metadata().base().reviewer, "");
            teregen.verify().await;
            assert_eq!(posts(&gitea.received_requests().await.unwrap()), 0);
        }

        /// `reject --reviewer` on a minimal report nobody wrote to is refused
        /// before any request; with a verdict written locally the reviewer is
        /// recorded with it. A pending saved copy is refused as that, and
        /// uncommitted edits with no tester content are named. Mutations
        /// caught: the guard removed, which uploads; refusing every minimal
        /// report; the saved-copy check dropped; a dirty report taken for an
        /// untouched one, or let through.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn reviewer_is_not_recorded_on_an_untouched_minimal_report() {
            for state in ["untouched", "dirty", "pending", "touched"] {
                let touched = state == "touched";
                let gitea = MockServer::start().await;
                let teregen = teregen_expecting(u64::from(touched)).await;
                let dir = tempfile::tempdir().unwrap();
                let (mut session, _buf, _tmp) = session_with_display(&gitea, &teregen).await;
                load_minimal_report(&mut session, |doc| {
                    if touched {
                        doc["verdict"] = "FAILED".into();
                        doc["comment"] = "broken".into();
                    }
                });
                let wanted = match state {
                    "dirty" | "pending" => {
                        let pending = state == "pending";
                        hold_unsent_edits(&mut session, pending, "reject", "the reviewer")
                    }
                    _ => untouched_minimal_refusal(ID, "reject", "the reviewer"),
                };
                let args = matches(&Reject, &["-r", "regression", "--reviewer", "alice"]);

                let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
                let result = Reject.call(&mut session, &args).await;

                if touched {
                    result.unwrap();
                    assert_eq!(posts(&gitea.received_requests().await.unwrap()), 1);
                } else {
                    assert_eq!(result.unwrap_err().to_string(), wanted, "{state}");
                    assert!(gitea.received_requests().await.unwrap().is_empty());
                    assert!(teregen.received_requests().await.unwrap().is_empty());
                    assert_eq!(session.metadata().base().reviewer, "");
                }
                teregen.verify().await;
            }
        }

        /// `--if-revision` naming another document records and rejects
        /// nothing; the current revision, and no flag at all, are the controls
        /// that prove the same fixture can do both. Mutations caught: the gate
        /// removed, placed after the reviewer is recorded, or refusing every
        /// revision; the new revision printed without the flag, or before the
        /// reviewer is recorded.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_stale_revision_uploads_and_rejects_nothing() {
            let stale = "r000000000000";
            for case in ["stale", "current", "none"] {
                let rejects = case != "stale";
                let gitea = MockServer::start().await;
                let teregen = teregen_storing(u64::from(rejects)).await;
                let dir = tempfile::tempdir().unwrap();
                let (mut session, buf, _tmp) = session_with_display(&gitea, &teregen).await;
                session.metadata_mut().base_mut().document_dirty = true;
                let read = session.metadata().base().document_revision().unwrap();
                let read = read.unwrap();
                let mut argv = vec!["-r", "regression", "--reviewer", "alice"];
                match case {
                    "stale" => argv.extend(["--if-revision", stale]),
                    "current" => argv.extend(["--if-revision", &read]),
                    _ => {}
                }

                let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
                let res = Reject.call(&mut session, &matches(&Reject, &argv)).await;

                let out = buf.contents();
                let lines: Vec<&str> = out
                    .lines()
                    .filter(|l| l.starts_with("document revision: "))
                    .collect();
                let base = session.metadata().base();
                let requests = gitea.received_requests().await.unwrap();
                if rejects {
                    res.unwrap();
                    assert_eq!(base.reviewer, "alice", "{case}");
                    assert_eq!(posts(&requests), 1, "{case}");
                    let now = base.document_revision().unwrap().unwrap();
                    assert_ne!(now, read, "{case}: premise, the record moved the revision");
                    let wants = if case == "current" {
                        vec![format!("document revision: {now}")]
                    } else {
                        Vec::new()
                    };
                    assert_eq!(lines, wants, "{case}: {out}");
                } else {
                    assert_eq!(
                        res.unwrap_err().to_string(),
                        format!(
                            "the report changed since you read it (revision {stale}, now \
                             {read}); nothing was uploaded or posted. Read it again and retry \
                             with its revision"
                        )
                    );
                    assert_eq!(base.reviewer, "");
                    assert!(base.document_dirty);
                    assert!(requests.is_empty());
                    assert_eq!(lines, Vec::<&str>::new(), "{out}");
                }
                teregen.verify().await;
            }
        }

        /// The record moved the revision, so a run that then fails still names
        /// the new one: the post refused, the verdict read refusing, or
        /// artifacts failing once the document is stored. Mutations caught:
        /// the line printed after the post, after the verdict read, or only
        /// after the record succeeded.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_failure_after_the_record_still_prints_the_revision() {
            for (case, wants) in [
                ("post", "gitea reject failed: "),
                (
                    "verdict",
                    "gitea reject failed: report document for SUSE:SLFO:1.2:5 has verdict PASSED",
                ),
                (
                    "artifacts",
                    "1 artifact upload(s) failed, not rejecting; the reviewer is already stored",
                ),
            ] {
                let gitea = MockServer::start().await;
                Mock::given(method("POST"))
                    .respond_with(ResponseTemplate::new(500))
                    .with_priority(1)
                    .mount(&gitea)
                    .await;
                let teregen = teregen_storing(1).await;
                if case == "verdict" {
                    Mock::given(method("GET"))
                        .and(wiremock::matchers::path(format!("/reports/{ID}")))
                        .respond_with(with(Some(Verdict::Passed), Some("ok")))
                        .with_priority(1)
                        .expect(1)
                        .mount(&teregen)
                        .await;
                }
                let dir = tempfile::tempdir().unwrap();
                let (mut session, buf, tmp) = session_with_display(&gitea, &teregen).await;
                if case == "artifacts" {
                    std::fs::create_dir_all(tmp.path().join("install_logs")).unwrap();
                    std::fs::write(tmp.path().join("install_logs/h1.log"), b"log").unwrap();
                }
                let read = session.metadata().base().document_revision().unwrap();
                let read = read.unwrap();
                let argv = ["-r", "regression", "--reviewer", "alice"];
                let args = matches(&Reject, &[&argv[..], &["--if-revision", &read]].concat());

                let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
                let err = Reject.call(&mut session, &args).await.unwrap_err();

                assert!(err.to_string().starts_with(wants), "{case}: {err:?}");
                let posted = posts(&gitea.received_requests().await.unwrap());
                assert_eq!(posted, usize::from(case == "post"), "{case}");
                let now = session.metadata().base().document_revision().unwrap();
                let now = now.unwrap();
                assert_ne!(now, read, "{case}: premise, the record moved the revision");
                let out = buf.contents();
                let lines: Vec<&str> = out
                    .lines()
                    .filter(|l| l.starts_with("document revision: "))
                    .collect();
                assert_eq!(
                    lines,
                    [format!("document revision: {now}")],
                    "{case}: {out}"
                );
                teregen.verify().await;
            }
        }

        /// On OBS too a decline that fails after the record names the new
        /// revision. Mutation caught: the line printed in the Gitea arm only,
        /// unless the record failed.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_failed_obs_post_still_prints_the_recorded_revision() {
            use wiremock::matchers::path as wpath;

            const OBS_ID: &str = "SUSE:Maintenance:1:1";
            let server = MockServer::start().await;
            mount_auth_success(&server).await;
            let failed =
                decided_document_json(OBS_ID, "maintenance", Some(Verdict::Failed), Some("broken"));
            Mock::given(method("GET"))
                .and(wpath(format!("/reports/{OBS_ID}")))
                .respond_with(stored(&failed))
                .mount(&server)
                .await;
            Mock::given(method("PUT"))
                .and(wpath(format!("/reports/{OBS_ID}")))
                .respond_with(EchoDocument)
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(wpath("/request/1"))
                .respond_with(ResponseTemplate::new(200).set_body_string(
                    "<request id='1'><state name='review'/>\
                     <review state='new' by_user='alice'/></request>",
                ))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(wpath("/request/1"))
                .respond_with(ResponseTemplate::new(500))
                .expect(1)
                .mount(&server)
                .await;
            let (mut session, buf) = session_with_hosts(OBS_ID, &["h1"], "ok");
            session.config.obs_api_url = server.uri();
            session.config.teregen_api_v2 = server.uri();
            let _tmp = set_bare_report_wd(&mut session);
            let base = session.metadata_mut().base_mut();
            base.document = Some(ReportDocument::from_str(&failed).unwrap());
            base.document_etag = Some("\"stored\"".to_owned());
            let read = session.metadata().base().document_revision().unwrap();
            let read = read.unwrap();
            let argv = ["-r", "regression", "--reviewer", "alice"];
            let args = matches(&Reject, &[&argv[..], &["--if-revision", &read]].concat());

            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &server));
            let err = Reject.call(&mut session, &args).await.unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m) if m.starts_with("obs reject failed: ")),
                "{err:?}"
            );
            assert_eq!(session.metadata().base().reviewer, "alice");
            let now = session.metadata().base().document_revision().unwrap();
            let now = now.unwrap();
            assert_ne!(now, read, "premise: the record moved the revision");
            let out = buf.contents();
            let lines: Vec<&str> = out
                .lines()
                .filter(|l| l.starts_with("document revision: "))
                .collect();
            assert_eq!(lines, [format!("document revision: {now}")], "{out}");
            server.verify().await;
        }

        /// With nothing to record the revision is still answered. Mutation
        /// caught: the line printed only when a reviewer is given.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn the_revision_is_printed_with_nothing_to_record() {
            let gitea = MockServer::start().await;
            let teregen = teregen_storing(0).await;
            let dir = tempfile::tempdir().unwrap();
            let (mut session, buf, _tmp) = session_with_display(&gitea, &teregen).await;
            let read = session.metadata().base().document_revision().unwrap();
            let read = read.unwrap();
            let args = matches(&Reject, &["-r", "regression", "--if-revision", &read]);

            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
            Reject.call(&mut session, &args).await.unwrap();

            assert_eq!(posts(&gitea.received_requests().await.unwrap()), 1);
            let out = buf.contents();
            let lines: Vec<&str> = out
                .lines()
                .filter(|l| l.starts_with("document revision: "))
                .collect();
            assert_eq!(lines, [format!("document revision: {read}")], "{out}");
            teregen.verify().await;
        }

        /// Mutation caught: relying on `check_revision`, which passes when no
        /// document is loaded.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn if_revision_without_a_document_is_refused() {
            let _oscrc = NoOscrc::set();
            let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
            let args = matches(
                &Reject,
                &["-r", "regression", "--if-revision", "r000000000000"],
            );

            let err = Reject.call(&mut session, &args).await.unwrap_err();

            assert!(matches!(err, CommandError::NoDocument), "{err:?}");
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn allow_stale_uploads_and_rejects() {
            let (gitea, teregen) = (MockServer::start().await, teregen_expecting(1).await);
            let dir = tempfile::tempdir().unwrap();
            let (mut session, _tmp) = stale_session(&gitea, &teregen).await;
            let args = matches(
                &Reject,
                &["-r", "regression", "--reviewer", "alice", "--allow-stale"],
            );

            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
            Reject.call(&mut session, &args).await.unwrap();

            assert_eq!(session.metadata().base().reviewer, "alice");
            teregen.verify().await;
            assert_eq!(posts(&gitea.received_requests().await.unwrap()), 1);
            // The verdict is read from what the upload stored.
            let methods: Vec<String> = teregen
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|r| r.url.path() == format!("/reports/{ID}"))
                .map(|r| r.method.to_string())
                .collect();
            assert_eq!(methods, ["PUT", "GET"]);
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn minted_token_is_cached_in_the_session_store_not_the_real_one() {
            let (gitea, teregen) = (MockServer::start().await, teregen_expecting(1).await);
            let dir = tempfile::tempdir().unwrap();
            let (mut session, _tmp) = stale_session(&gitea, &teregen).await;
            let args = matches(
                &Reject,
                &["-r", "regression", "--reviewer", "alice", "--allow-stale"],
            );

            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
            Reject.call(&mut session, &args).await.unwrap();

            let store = session.teregen_token_store().unwrap();
            assert!(store.path().is_file(), "token cached at {:?}", store.path());
            if let Some(data) = mtui_config::data_dir() {
                assert!(!store.path().starts_with(data));
            }
        }

        /// The Gitea client and the assignment check come before the upload.
        /// `--allow-stale` keeps the stale gate out of the way.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_refusal_from_the_backend_uploads_nothing() {
            for (what, wants) in [
                ("token", "could not build Gitea client"),
                ("user", "assigned different user"),
            ] {
                let (gitea, teregen) = (MockServer::start().await, teregen_expecting(0).await);
                let dir = tempfile::tempdir().unwrap();
                let (mut session, _tmp) = stale_session(&gitea, &teregen).await;
                match what {
                    "token" => session.config.gitea_token = String::new(),
                    _ => session.config.session_user = "someone".to_owned(),
                }
                let args = matches(
                    &Reject,
                    &["-r", "regression", "--reviewer", "alice", "--allow-stale"],
                );

                let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
                let err = Reject.call(&mut session, &args).await.unwrap_err();

                assert!(
                    matches!(&err, CommandError::Other(m) if m.contains(wants)),
                    "{what}: {err:?}"
                );
                assert_eq!(session.metadata().base().reviewer, "", "{what}");
                teregen.verify().await;
                assert_eq!(
                    posts(&gitea.received_requests().await.unwrap()),
                    0,
                    "{what}"
                );
            }
        }

        #[tokio::test]
        async fn without_a_reviewer_nothing_is_uploaded_so_a_stale_load_still_rejects() {
            let (gitea, teregen) = (MockServer::start().await, teregen_expecting(0).await);
            let (mut session, _tmp) = stale_session(&gitea, &teregen).await;
            let args = matches(&Reject, &["-r", "regression"]);

            Reject.call(&mut session, &args).await.unwrap();

            teregen.verify().await;
            assert_eq!(posts(&gitea.received_requests().await.unwrap()), 1);
        }

        /// Only the server's copy decides: the loaded one is `FAILED` with a
        /// comment in each row. Mutations caught: skipping the check, or
        /// running it after the decline, posts; accepting a `PASSED` or `null`
        /// verdict, or a blank comment, posts; folding an unreadable verdict
        /// into a reject posts on the lowercase openQA spelling.
        #[tokio::test]
        async fn gitea_reject_refuses_a_server_verdict_it_cannot_reject_on() {
            use mtui_types::report_document::Req;

            let decided = |verdict, comment| decided_document_json(ID, "slfo", verdict, comment);
            for (row, body, wants) in [
                (
                    "PASSED",
                    decided(Some(Verdict::Passed), Some("broken")),
                    "has verdict PASSED, not FAILED",
                ),
                (
                    "null",
                    decided(None, Some("broken")),
                    "has verdict null, not FAILED",
                ),
                (
                    "no comment",
                    decided(Some(Verdict::Failed), None),
                    "has no comment",
                ),
                (
                    "blank comment",
                    decided(Some(Verdict::Failed), Some("  ")),
                    "has no comment",
                ),
                (
                    "failed",
                    unknown_verdict_document_json(ID, "slfo", "failed"),
                    "cannot read the report document for SUSE:SLFO:1.2:5",
                ),
            ] {
                let gitea = MockServer::start().await;
                let teregen = teregen_answering(ID, "slfo", 0, stored(&body)).await;
                let (mut session, _tmp) = stale_session(&gitea, &teregen).await;
                if let Some(doc) = session.metadata_mut().base_mut().document.as_mut() {
                    doc.verdict = Req(Some(Verdict::Failed));
                    doc.comment = Req(Some("broken".to_owned()));
                }

                let err = Reject
                    .call(&mut session, &matches(&Reject, &["-r", "regression"]))
                    .await
                    .unwrap_err();

                assert!(
                    matches!(&err, CommandError::Other(m)
                        if m.starts_with("gitea reject failed: ")
                            && m.contains(wants)
                            && m.contains("refusing to reject")),
                    "{row}: {err:?}"
                );
                assert_eq!(
                    writes(&gitea.received_requests().await.unwrap()),
                    0,
                    "{row}"
                );
                assert_eq!(
                    document_reads(&teregen.received_requests().await.unwrap(), ID),
                    1,
                    "{row}"
                );
            }
        }

        #[tokio::test]
        async fn gitea_reject_posts_the_decline_on_failed_with_a_comment() {
            let (gitea, teregen) = (MockServer::start().await, teregen_expecting(0).await);
            let (mut session, _tmp) = stale_session(&gitea, &teregen).await;

            Reject
                .call(&mut session, &matches(&Reject, &["-r", "regression"]))
                .await
                .unwrap();

            let posted: Vec<String> = gitea
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|r| r.method == wiremock::http::Method::POST)
                .map(|r| String::from_utf8_lossy(&r.body).into_owned())
                .collect();
            assert_eq!(posted.len(), 1, "{posted:?}");
            assert!(posted[0].contains("@qam-sle-review: decline"), "{posted:?}");
            assert_eq!(
                document_reads(&teregen.received_requests().await.unwrap(), ID),
                1
            );
        }

        /// A decision line in the rejection message is refused before the
        /// reviewer upload and before any Gitea request. Mutation caught:
        /// moving the check into `Gitea::reject` alone uploads the document.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn gitea_reject_refuses_a_decision_in_the_message_before_any_upload() {
            let (gitea, teregen) = (MockServer::start().await, teregen_expecting(0).await);
            let dir = tempfile::tempdir().unwrap();
            let (mut session, _tmp) = stale_session(&gitea, &teregen).await;
            let args = matches(
                &Reject,
                &[
                    "-r",
                    "regression",
                    "--reviewer",
                    "alice",
                    "--allow-stale",
                    "-m",
                    "@qam-sle-review: LGTM",
                ],
            );

            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
            let err = Reject.call(&mut session, &args).await.unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m)
                    if m.starts_with("gitea reject failed: refusing to post")),
                "{err:?}"
            );
            teregen.verify().await;
            assert!(gitea.received_requests().await.unwrap().is_empty());
        }

        /// A cancel that lands while the verdict is read stops the rejection
        /// before the decline, though the verdict allows it. Mutation caught:
        /// dropping the cancel check after the gate.
        #[tokio::test]
        async fn a_cancel_during_the_verdict_read_posts_nothing() {
            let (gitea, teregen) = (MockServer::start().await, MockServer::start().await);
            let (mut session, _tmp) = stale_session(&gitea, &teregen).await;
            let read = CancelWhileReading(
                session.cancel_token(),
                with(Some(Verdict::Failed), Some("broken")),
            );
            mount_report(&teregen, ID, "slfo", 0, read).await;

            let err = Reject
                .call(&mut session, &matches(&Reject, &["-r", "regression"]))
                .await
                .unwrap_err();

            assert!(
                matches!(&err, CommandError::Cancelled(m) if m.contains("nothing was posted")),
                "{err:?}"
            );
            assert_eq!(
                document_reads(&teregen.received_requests().await.unwrap(), ID),
                1
            );
            assert_eq!(writes(&gitea.received_requests().await.unwrap()), 0);
        }

        /// A refusal found by the read outranks a cancel that landed during it.
        /// Mutation caught: checking the cancel before mapping the refusal.
        #[tokio::test]
        async fn a_refusal_outranks_a_cancel_during_the_verdict_read() {
            let (gitea, teregen) = (MockServer::start().await, MockServer::start().await);
            let (mut session, _tmp) = stale_session(&gitea, &teregen).await;
            let read =
                CancelWhileReading(session.cancel_token(), with(Some(Verdict::Failed), None));
            mount_report(&teregen, ID, "slfo", 0, read).await;

            let err = Reject
                .call(&mut session, &matches(&Reject, &["-r", "regression"]))
                .await
                .unwrap_err();

            assert!(session.cancel_requested(), "premise: the read cancelled");
            assert!(
                matches!(&err, CommandError::Other(m)
                    if m.starts_with("gitea reject failed: ") && m.contains("has no comment")),
                "{err:?}"
            );
            assert_eq!(writes(&gitea.received_requests().await.unwrap()), 0);
        }

        /// A PI carries no maintenance document: the Gitea verdict gate does
        /// not read one. Mutation caught: dropping the PI early return.
        #[tokio::test]
        async fn a_pi_skips_the_verdict_read() {
            let teregen = MockServer::start().await;
            let (mut session, _buf) = session_with_hosts("SUSE:PI:1.1:5", &["h1"], "ok");
            session.config.teregen_api_v2 = teregen.uri();
            let rrid = require_update(&session).unwrap();

            require_gitea_verdict(&mut session, &rrid, Decision::Approve)
                .await
                .unwrap();

            assert!(teregen.received_requests().await.unwrap().is_empty());
        }

        /// A 404, a 503 and an unreachable teregen each refuse and name the
        /// cause. Mutation caught: taking a failed read for a reject verdict.
        #[tokio::test]
        async fn a_failed_teregen_read_refuses_the_rejection_and_posts_nothing() {
            for (status, wants) in [
                (Some(404), "no document yet"),
                (Some(503), "still generating"),
                (None, "teregen v2 request failed"),
            ] {
                let gitea = MockServer::start().await;
                let get = ResponseTemplate::new(status.unwrap_or(200));
                let teregen = teregen_answering(ID, "slfo", 0, get).await;
                let (mut session, _tmp) = stale_session(&gitea, &teregen).await;
                if status.is_none() {
                    session.config.teregen_api_v2 = "http://127.0.0.1:1".to_owned();
                }

                let err = Reject
                    .call(&mut session, &matches(&Reject, &["-r", "regression"]))
                    .await
                    .unwrap_err();

                assert!(
                    matches!(&err, CommandError::Other(m)
                        if m.contains("cannot read the report document")
                            && m.contains(wants)
                            && m.contains("refusing to reject")),
                    "{status:?}: {err:?}"
                );
                assert_eq!(
                    writes(&gitea.received_requests().await.unwrap()),
                    0,
                    "{status:?}"
                );
            }
        }

        #[test]
        fn allow_stale_completes() {
            let (session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
            assert_eq!(
                Reject.complete(&session, "--allow", ""),
                vec!["--allow-stale"]
            );
        }
    }
}

#[cfg(test)]
mod content_check_tests {
    use super::*;
    use crate::commands::testkit::session_with_hosts;
    use crate::commands::testkit::teregen::{decided_document_json, stored, teregen_answering};
    use mtui_types::Workflow;
    use mtui_types::report_document::Verdict;

    const ID: &str = "SUSE:SLFO:1.2:5";

    #[test]
    fn the_content_check_names_the_workflow_only_when_turned_on() {
        let (mut session, _buf) = session_with_hosts(ID, &[], "ok");
        session.metadata_mut().base_mut().workflow = Workflow::Kernel;
        assert_eq!(approve_content_check(&session), None);
        session.config.report_approve_check = true;
        assert_eq!(approve_content_check(&session), Some(Workflow::Kernel));
    }

    /// `reject` keeps its own checks with the key on: a `FAILED` copy with a
    /// comment passes though it lacks the manual workflow's sections.
    #[tokio::test]
    async fn reject_is_not_content_checked() {
        let body = decided_document_json(ID, "slfo", Some(Verdict::Failed), Some("broken"));
        let teregen = teregen_answering(ID, "slfo", 0, stored(&body)).await;
        let (mut session, _buf) = session_with_hosts(ID, &[], "ok");
        session.config.teregen_api_v2 = teregen.uri();
        session.config.report_approve_check = true;
        session.metadata_mut().base_mut().workflow = Workflow::Manual;
        let rrid = RequestReviewID::parse(ID).unwrap();
        require_gitea_verdict(&mut session, &rrid, Decision::Reject)
            .await
            .unwrap();
    }

    /// The OBS review write as the commands drive it: the session's cancel
    /// token reaches the retry, and a slow answer is said first.
    mod obs_review_write {
        use std::time::Duration;

        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        use super::*;
        use crate::commands::testkit::teregen::write_oscrc;
        use crate::commands::testkit::{NoOscrc, matches, session_with_hosts};

        const PI: &str = "SUSE:PI:1.1:70000";

        /// The PI request with the oscrc principal's review in `state`.
        fn request(state: &str) -> ResponseTemplate {
            ResponseTemplate::new(200).set_body_string(format!(
                "<request id='70000'><state name='review'/>\
                 <review state='{state}' by_user='alice'/></request>"
            ))
        }

        async fn obs_session(obs: &MockServer) -> Session {
            let (mut session, _buf) = session_with_hosts(PI, &["h1"], "ok");
            session.config.obs_api_url = obs.uri();
            session
        }

        fn posts(requests: &[wiremock::Request]) -> usize {
            requests
                .iter()
                .filter(|r| r.method == wiremock::http::Method::POST)
                .count()
        }

        /// `assign --all-groups` says what it took, then the reviews as OBS now
        /// reads them, and `assigned` last.
        /// Mutation caught: the refresh dropped, or printed after `assigned`.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn all_groups_names_what_it_took_then_the_reviews() {
            let obs = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/request/70000"))
                .respond_with(ResponseTemplate::new(200).set_body_string(
                    "<request id='70000'><state name='review'/>\
                     <review state='new' by_group='qam-sle'/>\
                     <review state='new' by_group='qam-teradata'/></request>",
                ))
                .up_to_n_times(1)
                .mount(&obs)
                .await;
            Mock::given(method("GET"))
                .and(path("/request/70000"))
                .respond_with(ResponseTemplate::new(200).set_body_string(
                    "<request id='70000'><state name='review'/>\
                     <review state='accepted' by_group='qam-sle'>\
                     <history who='alice' when='2020-01-01T00:00:00'>\
                     <description>Review got accepted</description></history></review>\
                     <review state='new' by_user='alice'/>\
                     <review state='new' by_group='qam-teradata'/></request>",
                ))
                .mount(&obs)
                .await;
            Mock::given(method("GET"))
                .and(path("/group"))
                .respond_with(ResponseTemplate::new(200).set_body_string(
                    "<directory><entry name='qam-sle'/><entry name='qam-teradata'/></directory>",
                ))
                .mount(&obs)
                .await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&obs)
                .await;
            let (mut session, buf) = session_with_hosts(PI, &["h1"], "ok");
            session.config.obs_api_url = obs.uri();
            session.config.teregen_api = obs.uri();
            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &obs));

            Assign
                .call(&mut session, &matches(&Assign, &["--all-groups"]))
                .await
                .unwrap();

            assert_eq!(
                buf.contents().lines().collect::<Vec<_>>(),
                [
                    "took: qam-sle, qam-teradata",
                    "open QAM reviews: qam-sle (you), qam-teradata (unassigned)",
                    "hint: assign --all-groups takes qam-teradata",
                    &format!("assigned {PI}"),
                ]
            );
            assert_eq!(posts(&obs.received_requests().await.unwrap()), 2);
            assert!(session.metadata().base().review_snapshot.is_some());
        }

        /// Group names OBS serves cannot forge a line.
        #[test]
        fn took_line_keeps_obs_group_names_on_one_line() {
            let evil = "qam-x\nassigned SUSE:PI:1.1:70000".to_owned();
            let took = AssignOutcome {
                user: "alice".to_owned(),
                taken: vec![evil.clone()],
                held: Vec::new(),
            };
            let held = AssignOutcome {
                user: "alice".to_owned(),
                taken: Vec::new(),
                held: vec![evil],
            };
            for line in [took_line(&took), took_line(&held)] {
                assert!(!line.contains('\n'), "{line:?}");
            }
        }

        /// `alice` holds qam-sle on the PI request.
        const HELD: &str = "<request id='70000'><state name='review'/>\
             <review state='accepted' by_group='qam-sle'>\
             <history who='alice' when='2020-01-01T00:00:00'>\
             <description>Review got accepted</description></history></review>\
             <review state='new' by_user='alice'/></request>";

        /// An OBS mock serving `request` and `alice`'s groups, answering every
        /// POST with `post`.
        async fn obs_serving(request: &str, post: u16) -> MockServer {
            let obs = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/request/70000"))
                .respond_with(ResponseTemplate::new(200).set_body_string(request))
                .mount(&obs)
                .await;
            Mock::given(method("GET"))
                .and(path("/group"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_string("<directory><entry name='qam-sle'/></directory>"),
                )
                .mount(&obs)
                .await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(post))
                .mount(&obs)
                .await;
            obs
        }

        fn some_snapshot(session: &mut Session) {
            use mtui_datasources::obs::gate::{RequestGate, ReviewOverview};
            open_groups::store(
                session,
                Some(ReviewOverview {
                    user: "alice".to_owned(),
                    gate: RequestGate {
                        state: "review".to_owned(),
                        state_since: None,
                        created: None,
                        source_project: None,
                        groups: Vec::new(),
                    },
                    open: Vec::new(),
                    member_of: None,
                }),
            );
        }

        /// Mutation caught: the unassign refresh dropped.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn unassign_names_the_reviews_before_unassigned() {
            let obs = obs_serving(HELD, 200).await;
            let (mut session, buf) = session_with_hosts(PI, &["h1"], "ok");
            session.config.obs_api_url = obs.uri();
            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &obs));

            Unassign
                .call(&mut session, &matches(&Unassign, &[]))
                .await
                .unwrap();

            assert_eq!(
                buf.contents().lines().collect::<Vec<_>>(),
                [
                    "open QAM reviews: qam-sle (you)",
                    &format!("unassigned {PI}")
                ]
            );
        }

        /// Mutation caught: a failed assign keeping the stale snapshot.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_failed_assign_drops_the_review_snapshot() {
            let obs = obs_serving(
                "<request id='70000'><state name='review'/>\
                 <review state='new' by_group='qam-sle'/></request>",
                500,
            )
            .await;
            let (mut session, _buf) = session_with_hosts(PI, &["h1"], "ok");
            session.config.obs_api_url = obs.uri();
            some_snapshot(&mut session);
            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &obs));

            Assign
                .call(&mut session, &matches(&Assign, &[]))
                .await
                .unwrap_err();

            assert!(session.metadata().base().review_snapshot.is_none());
        }

        /// Nothing taken: the last line does not read as a fresh assignment.
        /// Mutation caught: `assigned` printed whatever was taken.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn nothing_taken_ends_with_already_assigned() {
            let obs = obs_serving(HELD, 200).await;
            let (mut session, buf) = session_with_hosts(PI, &["h1"], "ok");
            session.config.obs_api_url = obs.uri();
            session.config.teregen_api = obs.uri();
            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &obs));

            Assign
                .call(&mut session, &matches(&Assign, &["--all-groups"]))
                .await
                .unwrap();

            assert_eq!(
                buf.contents().lines().collect::<Vec<_>>(),
                [
                    "nothing to take: no open qam group review of yours is left; you hold qam-sle",
                    "open QAM reviews: qam-sle (you)",
                    &format!("already assigned {PI}"),
                ]
            );
            assert_eq!(posts(&obs.received_requests().await.unwrap()), 0);
        }

        /// `--all-groups` and `-g` name the groups two ways: refused.
        #[test]
        fn all_groups_conflicts_with_group() {
            let cmd = Assign.configure(clap::Command::new("assign"));
            assert!(
                cmd.try_get_matches_from(["assign", "--all-groups", "-g", "qam-sle"])
                    .is_err()
            );
        }

        /// A cancel after the reject reason was written is still a cancellation.
        #[test]
        fn a_cancel_after_the_reject_reason_is_a_cancellation() {
            let err = ObsError::AfterRejectReason {
                source: Box::new(ObsError::Cancelled("cancelled".to_owned())),
                project: "SUSE:Maintenance:1".to_owned(),
                value: "1:not_fixed".to_owned(),
            };
            assert!(
                matches!(obs_failure("reject", err), CommandError::Cancelled(m)
                    if m.starts_with("obs reject stopped: cancelled; the reject reason 1:not_fixed")),
            );
        }

        /// A cancelled session sends no decline and reports a cancellation.
        /// Mutation caught: `osc_client` not passing the session token on.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_cancelled_session_rejects_nothing() {
            let obs = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/request/70000"))
                .respond_with(request("new"))
                .mount(&obs)
                .await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&obs)
                .await;
            let mut session = obs_session(&obs).await;
            session.cancel_token().cancel();
            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &obs));

            let err = Reject
                .call(&mut session, &matches(&Reject, &["-r", "regression"]))
                .await
                .unwrap_err();

            assert!(
                matches!(&err, CommandError::Cancelled(m) if m.starts_with("obs reject stopped: ")),
                "{err:?}"
            );
            assert_eq!(posts(&obs.received_requests().await.unwrap()), 0);
        }

        /// A decline OBS applied after the write timed out succeeds, and says
        /// so before the usual line.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_slow_decline_found_applied_says_so_first() {
            let obs = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/request/70000"))
                .respond_with(request("new"))
                .up_to_n_times(1)
                .mount(&obs)
                .await;
            Mock::given(method("GET"))
                .and(path("/request/70000"))
                .respond_with(request("declined"))
                .mount(&obs)
                .await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(4)))
                .mount(&obs)
                .await;
            let (mut session, buf) = session_with_hosts(PI, &["h1"], "ok");
            session.config.obs_api_url = obs.uri();
            session.config.obs_write_timeout = 1;
            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &obs));

            Reject
                .call(&mut session, &matches(&Reject, &["-r", "regression"]))
                .await
                .unwrap();

            assert_eq!(
                buf.contents(),
                format!(
                    "OBS answered slowly: the decline timed out, but re-reading the request \
                     shows it applied\nrejected {PI}\n"
                )
            );
            assert_eq!(posts(&obs.received_requests().await.unwrap()), 1);
        }

        /// `approve` says so too, before the open-review lines.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_slow_accept_found_applied_says_so_first() {
            let assigned = "<review state='accepted' by_group='qam-sle'>\
                <history who='alice' when='2020-01-01T00:00:00'>\
                <description>Review got accepted</description></history></review>";
            let obs = MockServer::start().await;
            // `approve` reads the request twice before it posts: its own
            // pre-flight, then the one `Osc::approve` repeats.
            for (state, times) in [("new", Some(2)), ("accepted", None)] {
                let mock = Mock::given(method("GET"))
                    .and(path("/request/70000"))
                    .respond_with(ResponseTemplate::new(200).set_body_string(format!(
                        "<request id='70000'><state name='review'/>{assigned}\
                         <review state='{state}' by_user='alice'/></request>"
                    )));
                match times {
                    Some(n) => mock.up_to_n_times(n).mount(&obs).await,
                    None => mock.mount(&obs).await,
                }
            }
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(4)))
                .mount(&obs)
                .await;
            let (mut session, buf) = session_with_hosts(PI, &["h1"], "ok");
            session.config.obs_api_url = obs.uri();
            session.config.obs_write_timeout = 1;
            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &obs));

            crate::commands::approve::Approve
                .call(
                    &mut session,
                    &matches(&crate::commands::approve::Approve, &[]),
                )
                .await
                .unwrap();

            let out = buf.contents();
            assert!(
                out.starts_with(
                    "OBS answered slowly: the accept timed out, but re-reading the request \
                     shows it applied\n"
                ),
                "{out}"
            );
            assert_eq!(posts(&obs.received_requests().await.unwrap()), 1);
        }
    }
}
