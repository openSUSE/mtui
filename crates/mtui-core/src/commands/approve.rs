//! The `approve` command — approve the loaded update via OSC or Gitea.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use async_trait::async_trait;
use clap::{Arg, ArgAction, ArgMatches};
use mtui_datasources::obs::gates_on_report_document;
use mtui_datasources::obs::qam::OpenReview;
use mtui_datasources::teregen::verdict::StrongEtag;
use mtui_datasources::teregen::{Decision, DocumentFetch, TeregenV2, VerdictRefusal, verdict_gate};
use mtui_datasources::{Gitea, GiteaError, HttpClient, Osc, Slack, is_ack_reaction, is_commit_id};
use mtui_testreport::HashCheck;
use mtui_types::report_document::check::{Finding, FindingSeverity, check};
use mtui_types::report_document::statistics::Timestamp;
use mtui_types::report_document::{ReportDocument, Req, policy};
use mtui_types::sanitize::sanitize_log;
use mtui_types::{RequestReviewID, Workflow};

use crate::command::{Command, OneTemplate, Scope};
use crate::commands::apicall::{
    approve_content_check, gitea_client_and_http, is_gitea_workflow, obs_failure, osc_client,
    require_committed_report, require_gitea_override_verdict, require_gitea_verdict_checked,
    slow_answer_note, teregen_reader, teregen_v2_writer,
};
use crate::commands::commit::{
    RecordError, ReviewAction, ReviewerRecord, has_artifacts, prepare_reviewer,
    record_onto_document,
};
use crate::commands::decided_at;
use crate::commands::open_groups;
use crate::commands::support::{
    CompletionFlags, completion_flags, if_revision_arg, one_line, print_revision, require_document,
    require_update, revision_gate, revision_pin, template_completion, untouched_minimal_guard,
};
use crate::error::{CommandError, CommandResult};
use crate::session::Session;

static FLAGS: LazyLock<CompletionFlags> = LazyLock::new(|| {
    completion_flags(
        &Approve,
        &[
            "group",
            "user",
            "reviewer",
            "accept_head",
            "override",
            "if_revision",
        ],
    )
});

/// The backend client, built before anything is uploaded.
enum Backend {
    /// The client, and the PR head the hash gate vouched for, if it knows one.
    Gitea(Box<Gitea>, Option<String>),
    Obs(Box<Osc>),
}

/// Approves the loaded update, dispatching to OSC or Gitea like the other
/// backend-API commands.
///
/// With `-r/--reviewer` the reviewer is stored on the report document and
/// uploaded to teregen with the artifacts *before* the approval; either failing
/// (or no document being loaded) aborts it. The reviewer and document checks,
/// the Slack gate, the backend client and the backend's own pre-checks (on
/// Gitea the hash gate and the assignment, on OBS the `-g` and assignment
/// checks) run before that upload, so an approval they refuse publishes
/// nothing; the verdict check cannot, as it reads the uploaded document, and
/// on Gitea the LGTM is refused if the PR head moves during the upload.
/// Without `-r` nothing is uploaded before the approval: on OBS and Gitea alike (not on a PI) a
/// report with uncommitted edits is refused with a `commit` hint, because the
/// verdict gate reads the server's copy. On the Gitea path a checkout-hash mismatch prompts
/// for confirmation in the REPL (default no) and refuses non-interactively
/// unless `--accept-head SHA` names the PR head as it is now; a missing token
/// or a failed call always refuses.
/// After an OBS approval the request is read again and the reply names the QA
/// group reviews still open on it; a failed read is reported, not an error.
/// With `[report] approve_check` on, `--override REASON` approves over the
/// content check's errors once the reason is committed onto the document's
/// top comment, and only on the revision that record left; a failed record
/// posts nothing.
/// With `--if-revision`, refuses before anything is uploaded or posted unless
/// the loaded document still has that revision, and prints the revision the
/// records left before the approval is posted.
/// An accepted approval is stamped on the report, best effort
/// (`decided_at::stamp`).
pub struct Approve;

#[async_trait]
impl Command for Approve {
    fn name(&self) -> &'static str {
        "approve"
    }

    fn about(&self) -> Option<&'static str> {
        Some(
            "Approves the loaded update, dispatching to OSC or Gitea like the other backend-API commands. Once accepted, tries to store the time as the report's decided_at, replacing one already stored. Stores nothing and adds no line when report_statistics_write set a decided_at since the template was loaded, while TeReGen does not serve the statistics section, or when no report document is loaded. A failed or uncertain upload adds a last `note:` line.",
        )
    }

    fn scope(&self) -> Scope {
        Scope::Explicit
    }

    fn one_template(&self, args: &ArgMatches) -> Option<OneTemplate> {
        revision_pin(args)
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        cmd.arg(
            Arg::new("group")
                .short('g')
                .long("group")
                .value_name("GROUP")
                .action(ArgAction::Append)
                .help("Group to approve (not valid for the Gitea workflow)"),
        )
        .arg(
            Arg::new("user")
                .short('u')
                .long("user")
                .value_name("USER")
                .default_value("")
                .help("User override for the Gitea workflow (Gitea only)"),
        )
        .arg(
            Arg::new("reviewer")
                .short('r')
                .long("reviewer")
                .value_name("NAME")
                .help("Record reviewer on the report document, then approve"),
        )
        .arg(
            Arg::new("accept_head")
                .long("accept-head")
                .value_name("SHA")
                .help(
                    "Approve only if the PR head is exactly SHA; this is also what lets a head \
                     that moved since the report was generated through non-interactively \
                     (Gitea only)",
                ),
        )
        .arg(
            Arg::new("override")
                .long("override")
                .value_name("REASON")
                .help(
                    "With [report] approve_check on, approve although TeReGen's copy owes \
                     report_check errors: REASON and the errors are first appended to the \
                     report's top comment and committed, and a failed record approves nothing; \
                     refused with approve_check off, and from MCP unless the operator set \
                     [report] approve_override_mcp = true",
                ),
        )
        .arg(if_revision_arg(
            "Approve only while the loaded document is the one this revision names (the \
             `revision` the MCP report_* tools and session_info return); nothing is \
             uploaded or posted otherwise. The revision the document has after -r or \
             --override recorded onto it is printed.",
        ))
    }

    fn complete(&self, session: &Session, text: &str, _line: &str) -> Vec<String> {
        let mut out: Vec<String> = FLAGS
            .iter()
            .flatten()
            .filter(|f| f.starts_with(text))
            .cloned()
            .collect();
        out.extend(template_completion(session, text));
        out
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        let rrid = require_update(session)?;
        let revision_given = revision_gate(session, args, "nothing was uploaded or posted")?;
        let groups: Vec<String> = args
            .get_many::<String>("group")
            .map(|it| it.cloned().collect())
            .unwrap_or_default();
        let user = args
            .get_one::<String>("user")
            .filter(|s| !s.is_empty())
            .cloned();

        // Everything that can refuse runs before the first upload, so a
        // refused approval leaves nothing published. Only the verdict check
        // follows it: it reads the document the upload is about to store.
        let reviewer = args
            .get_one::<String>("reviewer")
            .map(|name| prepare_reviewer(session, name, ReviewAction::Approve))
            .transpose()?;
        let override_ = args
            .get_one::<String>("override")
            .map(|reason| prepare_override(session, &rrid, reason))
            .transpose()?;
        if reviewer.is_none() {
            require_committed_report(session, &rrid, "approve")?;
        }
        slack_review_gate(session, &rrid).await?;
        let backend = if is_gitea_workflow(session) {
            let (gitea, http) = gitea_client_and_http(session)?;
            let head = hash_gate(
                session,
                &http,
                args.get_one::<String>("accept_head").map(String::as_str),
            )
            .await?;
            gitea
                .check_decidable(user.as_deref())
                .await
                .map_err(|e| CommandError::Other(format!("gitea approve failed: {e}")))?;
            Backend::Gitea(Box::new(gitea), head)
        } else {
            let osc = osc_client(session, &rrid)?;
            osc.approve_preflight(&groups)
                .await
                .map_err(|e| CommandError::Other(format!("obs approve failed: {e}")))?;
            Backend::Obs(Box::new(osc))
        };

        // On Gitea the live hash verdict above replaces the stale flag
        // recorded at load time.
        let live_verdict = matches!(backend, Backend::Gitea(..));
        let recorded =
            prepare_approval_report(session, &rrid, reviewer, override_, live_verdict).await;
        // Before a failed record or post returns: the record may have moved it.
        if revision_given {
            print_revision(session);
        }
        let content_policy = recorded?;

        let (decided, lines) = publish_approval(
            session,
            &rrid,
            backend,
            user.as_deref(),
            &groups,
            content_policy,
        )
        .await?;

        for line in lines {
            session.display.println(&line);
        }
        decided_at::stamp(session, decided).await;
        Ok(())
    }
}

/// How the content check applies to the approval about to be posted.
#[derive(Debug, PartialEq, Eq)]
enum ApprovalContentPolicy {
    /// `[report] approve_check` is off.
    Disabled,
    /// The post must pass the content check under this workflow.
    Required(Workflow),
    /// A stored override stands in for the content check, on exactly the
    /// revision it was recorded on; `None` when no strong `ETag` named that
    /// revision, which refuses the post.
    OverrideRecorded(Option<StrongEtag>),
}

/// The report writes an approval needs, once the backend pre-flight has
/// passed: the reviewer, then the override. Returns the content policy the
/// post runs under.
async fn prepare_approval_report(
    session: &mut Session,
    rrid: &RequestReviewID,
    reviewer: Option<ReviewerRecord>,
    override_: Option<Override>,
    live_verdict: bool,
) -> Result<ApprovalContentPolicy, CommandError> {
    if let Some(reviewer) = reviewer {
        reviewer.record(session, live_verdict).await?;
        require_committed_report(session, rrid, "approve")?;
    }
    Ok(match override_ {
        Some(o) => match o.record(session, rrid, live_verdict).await? {
            OverrideOutcome::Recorded(revision) => {
                if session.cancel_requested() {
                    return Err(CommandError::Cancelled(
                        "approve stopped after recording the override: the reason is \
                         stored on teregen, but no approval was posted"
                            .to_owned(),
                    ));
                }
                ApprovalContentPolicy::OverrideRecorded(revision)
            }
            OverrideOutcome::NothingOwed => ApprovalContentPolicy::Required(o.workflow),
        },
        None => approve_content_check(session).map_or(
            ApprovalContentPolicy::Disabled,
            ApprovalContentPolicy::Required,
        ),
    })
}

/// Posts the approval to the backend. Returns the time the backend accepted
/// it and the lines to print; recording that time is the caller's.
async fn publish_approval(
    session: &mut Session,
    rrid: &RequestReviewID,
    backend: Backend,
    user: Option<&str>,
    groups: &[String],
    content_policy: ApprovalContentPolicy,
) -> Result<(Timestamp, Vec<String>), CommandError> {
    Ok(match backend {
        Backend::Gitea(gitea, head) => {
            match content_policy {
                ApprovalContentPolicy::Disabled => {
                    require_gitea_verdict_checked(session, rrid, Decision::Approve, None).await
                }
                ApprovalContentPolicy::Required(workflow) => {
                    let check = Some(workflow);
                    require_gitea_verdict_checked(session, rrid, Decision::Approve, check).await
                }
                ApprovalContentPolicy::OverrideRecorded(revision) => {
                    require_gitea_override_verdict(session, rrid, revision.as_ref()).await
                }
            }?;
            let approved = match head.as_deref() {
                Some(head) => gitea.approve_if_head(user, head).await,
                None => gitea.approve(user).await,
            };
            approved.map_err(|e| {
                let hint = match e {
                    GiteaError::HeadMoved { .. } => "; review the new head, then re-run approve",
                    _ => "",
                };
                CommandError::Other(format!("gitea approve failed: {e}{hint}"))
            })?;
            (decided_at::now(), vec![format!("approved {rrid}")])
        }
        Backend::Obs(osc) => {
            tracing::info!("Approving request {}", rrid.review_id);
            let change = match content_policy {
                ApprovalContentPolicy::Disabled => osc.approve(groups, None).await,
                ApprovalContentPolicy::Required(workflow) => {
                    osc.approve(groups, Some(workflow)).await
                }
                ApprovalContentPolicy::OverrideRecorded(revision) => {
                    osc.approve_override(groups, revision.as_ref()).await
                }
            }
            .map_err(|e| obs_failure("approve", e))?;
            let decided = decided_at::now();
            // The approval has happened: a failed read must not turn it into a failure.
            let mut lines: Vec<String> = slow_answer_note(change, "accept").into_iter().collect();
            let budget = open_groups::LOAD_REVIEW_BUDGET;
            let read = match tokio::time::timeout(budget, osc.open_overview()).await {
                Ok(Ok(o)) => Ok(open_review_lines(rrid, &o.open, o.member_of.as_ref())),
                Ok(Err(e)) => Err(e.to_string()),
                Err(_) => Err(format!("OBS did not answer within {budget:?}")),
            };
            // The approval changed the reviews the last read saw.
            open_groups::store(session, None);
            lines.extend(read.unwrap_or_else(|cause| {
                vec![format!(
                    "approved {rrid}; could not re-read its reviews ({}), check them",
                    one_line(&cause, Some(500))
                )]
            }));
            (decided, lines)
        }
    })
}

/// The most findings an override line names.
const MAX_OVERRIDDEN: usize = 5;
/// The longest override reason accepted, in characters.
const REASON_LIMIT: usize = 500;
/// The fewest non-whitespace characters an override reason must hold.
const REASON_MIN: usize = 10;
/// The longest list of overridden findings recorded, in characters.
const NAMED_LIMIT: usize = 1000;

/// `--override`, checked before anything is sent: a reason, the content check
/// on, a report document to record it in and a TeReGen writer.
struct Override {
    reason: String,
    workflow: Workflow,
    client: TeregenV2,
}

/// What [`Override::record`] did.
#[derive(Debug, PartialEq, Eq)]
enum OverrideOutcome {
    /// The line is stored on TeReGen in the revision this strong `ETag`
    /// names, if one does: post on it without the content check.
    Recorded(Option<StrongEtag>),
    /// TeReGen's copy owes no error, so nothing was recorded: post as usual.
    NothingOwed,
}

fn prepare_override(
    session: &Session,
    rrid: &RequestReviewID,
    reason: &str,
) -> Result<Override, CommandError> {
    if !session.is_repl && !session.config.report_approve_override_mcp {
        return Err(CommandError::Other(
            "--override from an MCP session needs [report] approve_override_mcp = true in the \
             operator's configuration; not approving"
                .to_owned(),
        ));
    }
    let reason = one_line(reason, None);
    let reason = reason.trim();
    if reason.chars().filter(|c| !c.is_whitespace()).count() < REASON_MIN {
        return Err(CommandError::Other(format!(
            "--override needs a reason of at least {REASON_MIN} non-space characters; not \
             approving"
        )));
    }
    let length = reason.chars().count();
    if length > REASON_LIMIT {
        return Err(CommandError::Other(format!(
            "--override's reason is {length} characters, over the {REASON_LIMIT} allowed; \
             shorten it; not approving"
        )));
    }
    if let Some(at) = policy::find_ref_open(reason) {
        let open = if reason[at..].starts_with(policy::FILE_REF_OPEN) {
            policy::FILE_REF_OPEN
        } else {
            policy::LOG_REF_OPEN
        };
        return Err(CommandError::Other(format!(
            "--override's reason holds `{open}`, which the report would take for a log \
             reference; reword it; not approving"
        )));
    }
    let Some(workflow) = approve_content_check(session) else {
        return Err(CommandError::Other(
            "--override has nothing to override: [report] approve_check is off; not approving"
                .to_owned(),
        ));
    };
    if !gates_on_report_document(rrid) {
        return Err(CommandError::Other(
            "--override has nothing to override: a Product Increment's approval reads no \
             report document; not approving"
                .to_owned(),
        ));
    }
    require_document(session)?;
    untouched_minimal_guard(session, "approve", "the override")?;
    Ok(Override {
        reason: reason.to_owned(),
        workflow,
        client: teregen_v2_writer(session)?,
    })
}

impl Override {
    /// Reads TeReGen's copy as the gate does and, when only its content check
    /// refuses, commits the override line onto the top comment. Any other
    /// refusal is returned, and outranks a cancel during the read.
    async fn record(
        &self,
        session: &mut Session,
        rrid: &RequestReviewID,
        allow_stale: bool,
    ) -> Result<OverrideOutcome, CommandError> {
        let v2 = teregen_reader(session)?;
        let owed = match verdict_gate(&v2, rrid, Decision::Approve, Some(self.workflow)).await {
            Ok(()) => false,
            Err(VerdictRefusal::Unfinished { .. }) => true,
            Err(refusal) => {
                return Err(CommandError::Other(format!(
                    "approve failed: {}",
                    one_line(&refusal.to_string(), None)
                )));
            }
        };
        if session.cancel_requested() {
            return Err(CommandError::Cancelled(
                "approve stopped after reading the report document; nothing was recorded or \
                 posted"
                    .to_owned(),
            ));
        }
        if !owed {
            session.display.println(
                "note: TeReGen's copy owes no report_check error; the override was not recorded",
            );
            return Ok(OverrideOutcome::NothingOwed);
        }
        // Named from the copy uploaded, which the conditional upload pins to
        // the one read.
        let findings = self.errors_of_loaded(session);
        if findings.is_empty() {
            return Err(CommandError::Other(
                "TeReGen's copy owes report_check errors the loaded document does not; it is \
                 not the copy loaded, so reload the template; nothing was recorded or posted"
                    .to_owned(),
            ));
        }
        let line = OverrideLine::new(
            &findings,
            &self.reason,
            &session.config.session_user,
            !session.is_repl,
            unix_now(),
        );
        let loaded = session.metadata().base().document.as_ref();
        if let Some(stored) = loaded.and_then(|doc| recorded_paragraph(doc, &line)) {
            let etag = session.metadata().base().document_etag.clone();
            // A failed run may have left artifacts unsent, which only the upload retries.
            let unchanged = match etag {
                Some(etag) if !has_artifacts(session) => matches!(
                    v2.fetch_document(&rrid.to_string(), Some(&etag)).await,
                    Ok(DocumentFetch::NotModified)
                )
                .then_some(etag),
                _ => None,
            };
            if session.cancel_requested() {
                return Err(CommandError::Cancelled(
                    "approve stopped after reading the report document; nothing was recorded or \
                     posted"
                        .to_owned(),
                ));
            }
            // Otherwise the conditional upload below decides whether it is still stored.
            if let Some(confirmed) = unchanged {
                session.display.println(&format!(
                    "approve_check override already recorded: {stored}"
                ));
                return Ok(OverrideOutcome::Recorded(StrongEtag::parse(&confirmed)));
            }
        }
        let mut kept = None;
        record_onto_document(session, &self.client, &["comment"], allow_stale, |doc| {
            kept = append_to_comment(doc, &line);
        })
        .await
        .map_err(record_error)?;
        session.display.println(&match kept {
            Some(stored) => format!("approve_check override already recorded: {stored}"),
            None => format!("approve_check override recorded: {}", line.text()),
        });
        // The tag the upload adopted from TeReGen's answer, not the loaded one.
        let written = session.metadata().base().document_etag.as_deref();
        Ok(OverrideOutcome::Recorded(
            written.and_then(StrongEtag::parse),
        ))
    }

    /// The loaded document's `report_check` errors, as the gate judges them.
    fn errors_of_loaded(&self, session: &Session) -> Vec<Finding> {
        session
            .metadata()
            .base()
            .document
            .as_ref()
            .map(|doc| {
                check(doc, self.workflow)
                    .into_iter()
                    .filter(|f| f.severity() == FindingSeverity::Error)
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Why recording the override failed, as the refusal of the approval.
fn record_error(e: RecordError) -> CommandError {
    match e {
        RecordError::Refused(e) => e,
        RecordError::Upload(e) => CommandError::Other(format!(
            "failed to record the override on teregen, not approving: {e}"
        )),
        RecordError::ArtifactsFailed(n) => CommandError::Other(format!(
            "{n} artifact upload(s) failed, not approving; the override is already stored on \
             teregen, run commit to retry the artifacts, then re-run approve"
        )),
    }
}

/// The current Unix time in seconds; `chrono` is built without its clock.
fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// How an override line gives its time, as `list_history` shows one.
const OVERRIDE_TIME: &str = "%A, %d.%m.%Y %H:%M UTC";

/// `approve --override [via mcp ]by <user> on <UTC time>: approving over <n>
/// report_check errors (<code> <pointer>, ...): <reason>`: who meant what,
/// not that the post succeeded. `via mcp` marks a session other than the
/// REPL, whose user is operator configuration, not an authenticated person.
struct OverrideLine {
    actor: String,
    when: String,
    body: String,
}

impl OverrideLine {
    fn new(findings: &[Finding], reason: &str, user: &str, via_mcp: bool, now: i64) -> Self {
        let mut named: Vec<String> = findings
            .iter()
            .take(MAX_OVERRIDDEN)
            .map(|f| format!("{} {}", f.code, f.pointer))
            .collect();
        if findings.len() > MAX_OVERRIDDEN {
            named.push(format!("and {} more", findings.len() - MAX_OVERRIDDEN));
        }
        let named = one_line(&named.join(", "), Some(NAMED_LIMIT));
        Self {
            actor: format!(
                "approve --override {}by {} on ",
                if via_mcp { "via mcp " } else { "" },
                one_line(user, Some(100))
            ),
            when: chrono::DateTime::from_timestamp(now, 0)
                .unwrap_or_default()
                .format(OVERRIDE_TIME)
                .to_string(),
            body: format!(
                ": approving over {} report_check errors ({named}): {reason}",
                findings.len()
            ),
        }
    }

    fn text(&self) -> String {
        format!("{}{}{}", self.actor, self.when, self.body)
    }

    /// Whether paragraph `p` records this override, at whatever time.
    fn recorded_in(&self, p: &str) -> bool {
        p.strip_prefix(&self.actor)
            .and_then(|rest| rest.strip_suffix(&self.body))
            .is_some_and(|when| chrono::NaiveDateTime::parse_from_str(when, OVERRIDE_TIME).is_ok())
    }
}

/// The paragraph of `doc`'s top comment that already records `line`.
fn recorded_paragraph(doc: &ReportDocument, line: &OverrideLine) -> Option<String> {
    doc.comment
        .0
        .as_deref()?
        .split("\n\n")
        .map(str::trim)
        .find(|p| line.recorded_in(p))
        .map(str::to_owned)
}

/// Appends `line` as its own paragraph, unless one already records it: then
/// the document is left as it is and that paragraph returned.
fn append_to_comment(doc: &mut ReportDocument, line: &OverrideLine) -> Option<String> {
    if let Some(stored) = recorded_paragraph(doc, line) {
        return Some(stored);
    }
    let comment = match doc.comment.0.take() {
        Some(c) if !c.trim().is_empty() => format!("{}\n\n{}", c.trim_end(), line.text()),
        _ => line.text(),
    };
    doc.comment = Req(Some(comment));
    None
}

/// The most open reviews named one per line after an approval.
const MAX_OPEN_LISTED: usize = 10;

/// The reply to a completed OBS approval, given the reviews still open after it.
fn open_review_lines(
    rrid: &mtui_types::RequestReviewID,
    open: &[OpenReview],
    mine: Option<&BTreeSet<String>>,
) -> Vec<String> {
    let mut lines = vec![format!("approved {rrid}")];
    if open.is_empty() {
        lines.push(format!("no QA review left open on {rrid}"));
        return lines;
    }
    lines.extend(open.iter().take(MAX_OPEN_LISTED).map(|review| {
        let yours = match review {
            OpenReview::Group(g) if mine.is_some_and(|m| m.contains(g)) => {
                format!(
                    " (yours: assign -g {}, then approve again)",
                    one_line(g, None)
                )
            }
            _ => String::new(),
        };
        format!(
            "still open: review by {}{yours}",
            one_line(&review.to_string(), Some(120))
        )
    }));
    if open.len() > MAX_OPEN_LISTED {
        lines.push(format!("still open: {} more", open.len() - MAX_OPEN_LISTED));
    }
    lines
}

/// Refuse the approval unless the update's Slack review request was acked.
///
/// A no-op unless `[slack] enabled = true`. Once on there is deliberately no
/// per-invocation bypass — a gate with one is not a gate; turning it off is an
/// explicit, auditable `config set slack_enabled false`.
///
/// Three things must hold, each ruling out a way of approving something nobody
/// reviewed: a marker exists (else no review was requested); the marked message
/// still names this RRID (else a marker copied from another template would
/// launder an approval for an unexamined update); and someone other than the bot
/// left an approving reaction. Only `approve` is gated — blocking `reject` would
/// strand an update a reviewer wants stopped.
async fn slack_review_gate(
    session: &mut Session,
    rrid: &mtui_types::RequestReviewID,
) -> Result<(), CommandError> {
    if !session.config.slack_enabled {
        return Ok(());
    }

    let Some(marker) = session.metadata().base().slack_review.clone() else {
        return Err(CommandError::Other(format!(
            "Slack review is enabled but no review was requested for {rrid}; \
             run `request_review` first (or disable the gate with \
             `config set slack_enabled false`)"
        )));
    };

    let slack = Slack::from_config_with(&session.config, || session.http_client())
        .map_err(|e| CommandError::Other(format!("could not check the Slack review: {e}")))?;
    let message = slack
        .get_message(&marker.channel, &marker.ts)
        .await
        .map_err(|e| {
            CommandError::Other(format!(
                "could not read the Slack review request for {rrid}, not approving: {e}"
            ))
        })?;

    // A message that does not name this RRID is not this update's review,
    // whatever the template claims.
    if !message_mentions_rrid(&message.text, &rrid.to_string()) {
        return Err(CommandError::Other(format!(
            "the recorded Slack message does not mention {rrid}, not approving; \
             re-run `request_review`"
        )));
    }

    // Without the bot's ID its own reaction cannot be told from a human's.
    let bot = slack.auth_test().await.map_err(|e| {
        CommandError::Other(format!(
            "could not verify the Slack bot identity for {rrid}, not approving: {e}"
        ))
    })?;
    let acked: Vec<String> = message
        .reactions
        .iter()
        .filter(|r| is_ack_reaction(&r.name))
        .flat_map(|r| r.users.clone())
        // The bot acking its own request would approve nothing.
        .filter(|u| *u != bot)
        .collect();

    if acked.is_empty() {
        return Err(CommandError::Other(format!(
            "the Slack review request for {rrid} has not been acknowledged, not approving; \
             ask a reviewer for a :+1: on the request"
        )));
    }

    session.display.println(&format!(
        "Slack review acknowledged by {}",
        acked.join(", ")
    ));
    Ok(())
}

/// Whether `text` names `rrid` as a whole whitespace-delimited token.
///
/// A substring test would take `SUSE:Maintenance:1:1` for a mention inside
/// `SUSE:Maintenance:1:10`. Only presentation punctuation is trimmed from a
/// token's edges; `:`, `_`, `-`, letters and digits never are, so a longer RRID
/// cannot reduce to this one.
fn message_mentions_rrid(text: &str, rrid: &str) -> bool {
    const EDGE: &[char] = &[
        '<', '>', '[', ']', '(', ')', '*', '`', '\'', '"', ',', ';', '.', '!', '?',
    ];
    text.split_whitespace()
        .any(|token| token.trim_matches(EDGE) == rrid)
}

/// Verifies the checked-out template's hash against the Gitea PR head before
/// approving, and returns the head the approval is vouched for (`None` when the
/// report records none to compare), so the LGTM can be refused if it moves.
///
/// `accept_head` is a pin: it must equal the PR head as it stands, whether or
/// not the report is stale, so a head that moved again is never waved through;
/// a different value refuses and names the current head. A
/// [`HashCheck::Mismatch`] is the only verdict an operator can otherwise act
/// on: in the REPL with a prompter installed it asks (default no), anywhere
/// else it refuses. [`HashCheck::MissingToken`], [`HashCheck::Failed`] and
/// [`HashCheck::BadHead`] produced no verdict at all, so all three always
/// refuse, as does a recorded hash that is not a commit id when it would
/// stand in for the head.
async fn hash_gate(
    session: &mut Session,
    http: &HttpClient,
    accept_head: Option<&str>,
) -> Result<Option<String>, CommandError> {
    let accept_head = accept_head.map(str::trim);
    match session.metadata().check_hash(http).await {
        HashCheck::Ok => {
            // A match means the live head is the recorded hash.
            let head = session
                .metadata()
                .base()
                .giteacohash
                .clone()
                .filter(|h| !h.is_empty());
            // A report that compared nothing passes `Ok` with TeReGen's value.
            if head.as_deref().is_some_and(|h| !is_commit_id(h)) {
                return Err(CommandError::Other(
                    "the report's recorded PR hash is malformed; not approving".to_owned(),
                ));
            }
            match (accept_head, head.as_deref()) {
                (Some(given), Some(head)) if given != head => Err(CommandError::Other(format!(
                    "PR head is {head}, not {given}; not approving"
                ))),
                (Some(_), None) => Err(CommandError::Other(
                    "the report records no PR hash, so --accept-head cannot be checked; \
                     not approving"
                        .to_owned(),
                )),
                _ => Ok(head),
            }
        }
        HashCheck::Mismatch { expected, actual } => {
            tracing::error!(
                expected = %sanitize_log(&expected, None),
                %actual,
                "GiteaPR hash differs from testreport"
            );
            let expected = one_line(&expected, Some(120));
            if let Some(given) = accept_head {
                if given == actual {
                    session.display.println(&format!(
                        "PR head {actual} accepted (testreport has {expected})"
                    ));
                    return Ok(Some(actual));
                }
                return Err(CommandError::Other(format!(
                    "PR head is {actual}, not {given}; not approving"
                )));
            }
            if session.is_repl
                && let Some(p) = session.prompter()
            {
                let confirmed = p
                    .confirm(
                        &format!(
                            "GiteaPR hash differs from testreport ({expected} -> {actual}); \
                             approve anyway? [y/N]: "
                        ),
                        false,
                    )
                    .await;
                if confirmed {
                    return Ok(Some(actual));
                }
                return Err(CommandError::Other(format!(
                    "GiteaPR hash differs from testreport ({expected} -> {actual}); \
                     not approving"
                )));
            }
            Err(CommandError::Other(format!(
                "GiteaPR hash differs from testreport ({expected} -> {actual}); \
                 refusing to approve non-interactively"
            )))
        }
        HashCheck::MissingToken => Err(CommandError::Other(
            "no Gitea token configured; cannot verify the PR hash, not approving".to_owned(),
        )),
        HashCheck::Failed(e) | HashCheck::BadHead(e) => Err(CommandError::Other(format!(
            "Gitea call failed: {e}; cannot verify the PR hash, not approving"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testkit::{empty_session, matches, session_with_hosts};

    fn http() -> HttpClient {
        HttpClient::new(mtui_datasources::VerifyPolicy::Default(true)).unwrap()
    }

    const NEW: &str = "89abcdef0123456789abcdef0123456789abcdef";
    const MOVED: &str = "fedcba9876543210fedcba9876543210fedcba98";
    const PINNED: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn name_and_fanout_scope() {
        assert_eq!(Approve.name(), "approve");
        assert_eq!(Approve.scope(), Scope::Explicit);
    }

    #[test]
    fn completion_offers_reviewer_flag() {
        let (session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let out = Approve.complete(&session, "-r", "");
        assert_eq!(out, vec!["-r"]);
    }

    fn approve_complete(text: &str, line: &str) -> Vec<String> {
        let (session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        Approve.complete(&session, text, line)
    }

    #[test]
    fn completion_menu_is_own_flags_in_declaration_order_without_templates_or_hosts() {
        assert_eq!(
            approve_complete("-", "approve -"),
            [
                "-g",
                "--group",
                "-u",
                "--user",
                "-r",
                "--reviewer",
                "--accept-head",
                "--override",
                "--if-revision"
            ]
        );
        assert_eq!(
            approve_complete("--", "approve --"),
            [
                "--group",
                "--user",
                "--reviewer",
                "--accept-head",
                "--override",
                "--if-revision"
            ]
        );
        assert_eq!(
            approve_complete("", "approve "),
            [
                "-g",
                "--group",
                "-u",
                "--user",
                "-r",
                "--reviewer",
                "--accept-head",
                "--override",
                "--if-revision",
                "SUSE:Maintenance:1:1",
            ]
        );
    }

    #[test]
    fn completion_does_not_suppress_flags_already_on_the_line() {
        assert_eq!(
            approve_complete("-", "approve -g a -g b -u me -r x --accept-head sha -"),
            [
                "-g",
                "--group",
                "-u",
                "--user",
                "-r",
                "--reviewer",
                "--accept-head",
                "--override",
                "--if-revision"
            ]
        );
    }

    #[test]
    fn completion_offers_loaded_rrids_by_prefix_only() {
        assert_eq!(
            approve_complete("SUSE", "approve SUSE"),
            ["SUSE:Maintenance:1:1"]
        );
        assert!(approve_complete("h", "approve h").is_empty());
    }

    #[test]
    fn message_mentions_rrid_matches_whole_tokens_only() {
        const ID: &str = "SUSE:Maintenance:1:1";
        for text in [
            "Please review SUSE:Maintenance:1:1",
            "Please review SUSE:Maintenance:1:1 (recommended)",
            "Please review (SUSE:Maintenance:1:1)",
            "Please review *SUSE:Maintenance:1:1*",
            "Please review `SUSE:Maintenance:1:1`.",
            "Please review <SUSE:Maintenance:1:1>!",
            "SUSE:Maintenance:1:1",
            "Please review SUSE:Maintenance:9:9 and SUSE:Maintenance:1:1",
            "Please review SUSE:Maintenance:1:1\nnote: other SUSE:Maintenance:1:10",
            "Please\u{a0}review\u{2003}SUSE:Maintenance:1:1",
        ] {
            assert!(message_mentions_rrid(text, ID), "{text:?}");
        }
        for text in [
            "",
            "Please review SUSE:Maintenance:1:10",
            "Please review SUSE:Maintenance:1:1:2",
            "Please review SUSE:Maintenance:1:1_extra",
            "Please review SUSE:Maintenance:1:1-extra",
            "Please review SUSE:Maintenance:1:1.0",
            "Please review preSUSE:Maintenance:1:1",
            "Please review xSUSE:Maintenance:1:1",
            "Please review SUSE:Maintenance:9:9",
        ] {
            assert!(!message_mentions_rrid(text, ID), "{text:?}");
        }
    }

    /// Enable the Slack gate against a mock server, with a marker recorded.
    fn gated_session(
        server: &wiremock::MockServer,
        rrid: &str,
        marker: Option<(&str, &str)>,
    ) -> (Session, crate::commands::testkit::Buffer) {
        let (mut session, buf) = session_with_hosts(rrid, &["h1"], "ok");
        session.config.slack_enabled = true;
        session.config.slack_token = "xoxb-test".to_owned();
        session.config.slack_channel = "C1".to_owned();
        session.config.slack_api_url = server.uri();
        if let Some((channel, ts)) = marker {
            session.metadata_mut().base_mut().slack_review =
                Some(mtui_testreport::SlackReviewMarker {
                    channel: channel.to_owned(),
                    ts: ts.to_owned(),
                });
        }
        (session, buf)
    }

    async fn mount_reactions(
        server: &wiremock::MockServer,
        text: &str,
        reactions: serde_json::Value,
    ) {
        use wiremock::matchers::path;
        use wiremock::{Mock, ResponseTemplate};
        Mock::given(path("/reactions.get"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "message": { "text": text, "reactions": reactions }
            })))
            .mount(server)
            .await;
    }

    async fn mount_auth(server: &wiremock::MockServer, response: wiremock::ResponseTemplate) {
        use wiremock::Mock;
        use wiremock::matchers::path;
        Mock::given(path("/auth.test"))
            .respond_with(response)
            .mount(server)
            .await;
    }

    async fn mount_message(
        server: &wiremock::MockServer,
        text: &str,
        reactions: serde_json::Value,
    ) {
        mount_reactions(server, text, reactions).await;
        mount_auth(
            server,
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "ok": true, "user_id": "UBOT" })),
        )
        .await;
    }

    #[tokio::test]
    async fn slack_gate_is_inert_when_the_integration_is_off() {
        // The default posture, under which every other approve test runs.
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        assert!(!session.config.slack_enabled);
        let rrid = require_update(&session).unwrap();
        slack_review_gate(&mut session, &rrid).await.unwrap();
    }

    #[tokio::test]
    async fn slack_gate_refuses_when_no_review_was_requested() {
        let server = wiremock::MockServer::start().await;
        let (mut session, _buf) = gated_session(&server, "SUSE:Maintenance:1:1", None);
        let rrid = require_update(&session).unwrap();

        let err = slack_review_gate(&mut session, &rrid).await.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("no review was requested"), "{msg}");
        assert!(msg.contains("request_review"), "says what to do: {msg}");
        // Nothing was asked of Slack: the marker check short-circuits.
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// Mutation caught: the revision gate after the Slack gate.
    #[tokio::test]
    async fn a_stale_revision_is_refused_before_slack_is_asked() {
        let server = wiremock::MockServer::start().await;
        let rrid = "SUSE:Maintenance:1:1";
        let (mut session, _buf) = gated_session(&server, rrid, Some(("C1", "1.0")));
        session.metadata_mut().base_mut().document =
            Some(crate::commands::testkit::teregen::minimal_document(rrid));

        let args = matches(&Approve, &["--if-revision", "r000000000000"]);
        let err = Approve.call(&mut session, &args).await.unwrap_err();
        assert!(server.received_requests().await.unwrap().is_empty());
        assert!(
            err.to_string()
                .starts_with("the report changed since you read it (revision r000000000000,"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn slack_gate_refuses_a_marker_pointing_at_another_update() {
        // A marker copied between templates: the message must name this RRID.
        let server = wiremock::MockServer::start().await;
        mount_message(
            &server,
            "Please review SUSE:Maintenance:9:9",
            serde_json::json!([{ "name": "+1", "users": ["U1"] }]),
        )
        .await;
        let (mut session, _buf) =
            gated_session(&server, "SUSE:Maintenance:1:1", Some(("C1", "1.0")));
        let rrid = require_update(&session).unwrap();

        let err = slack_review_gate(&mut session, &rrid).await.unwrap_err();
        assert!(err.to_string().contains("does not mention"), "{err}");
    }

    #[tokio::test]
    async fn slack_gate_refuses_a_prefix_collision() {
        // `…:1:1` is a string prefix of `…:1:10`, a different request.
        let server = wiremock::MockServer::start().await;
        mount_message(
            &server,
            "Please review SUSE:Maintenance:1:10",
            serde_json::json!([{ "name": "+1", "users": ["U1"] }]),
        )
        .await;
        let (mut session, _buf) =
            gated_session(&server, "SUSE:Maintenance:1:1", Some(("C1", "1.0")));
        let rrid = require_update(&session).unwrap();

        let err = slack_review_gate(&mut session, &rrid).await.unwrap_err();
        assert!(err.to_string().contains("does not mention"), "{err}");
    }

    #[tokio::test]
    async fn slack_gate_refuses_an_unacknowledged_request() {
        let server = wiremock::MockServer::start().await;
        mount_message(
            &server,
            "Please review SUSE:Maintenance:1:1",
            serde_json::json!([{ "name": "eyes", "users": ["U1"] }]),
        )
        .await;
        let (mut session, _buf) =
            gated_session(&server, "SUSE:Maintenance:1:1", Some(("C1", "1.0")));
        let rrid = require_update(&session).unwrap();

        let err = slack_review_gate(&mut session, &rrid).await.unwrap_err();
        assert!(err.to_string().contains("not been acknowledged"), "{err}");
    }

    #[tokio::test]
    async fn slack_gate_ignores_the_bots_own_acknowledgement() {
        // A workspace that auto-reacts must not be able to self-approve.
        let server = wiremock::MockServer::start().await;
        mount_message(
            &server,
            "Please review SUSE:Maintenance:1:1",
            serde_json::json!([{ "name": "+1", "users": ["UBOT"] }]),
        )
        .await;
        let (mut session, _buf) =
            gated_session(&server, "SUSE:Maintenance:1:1", Some(("C1", "1.0")));
        let rrid = require_update(&session).unwrap();

        let err = slack_review_gate(&mut session, &rrid).await.unwrap_err();
        assert!(err.to_string().contains("not been acknowledged"), "{err}");
    }

    #[tokio::test]
    async fn slack_gate_passes_on_a_human_acknowledgement() {
        let server = wiremock::MockServer::start().await;
        mount_message(
            &server,
            "Please review SUSE:Maintenance:1:1 (recommended)",
            serde_json::json!([{ "name": "+1::skin-tone-2", "users": ["U1", "UBOT"] }]),
        )
        .await;
        let (mut session, buf) =
            gated_session(&server, "SUSE:Maintenance:1:1", Some(("C1", "1.0")));
        let rrid = require_update(&session).unwrap();

        slack_review_gate(&mut session, &rrid).await.unwrap();
        // The human is named; the bot sharing the reaction is not.
        let out = buf.contents();
        assert!(out.contains("acknowledged by U1"), "{out}");
        assert!(!out.contains("UBOT"), "{out}");
    }

    /// Without a bot ID there is no telling the bot's reaction from a human's,
    /// so no acknowledgement can be trusted, whoever left it.
    #[tokio::test]
    async fn slack_gate_refuses_when_bot_identity_cannot_be_established() {
        use wiremock::ResponseTemplate;
        let bad_auth = [
            ("http 503", ResponseTemplate::new(503)),
            (
                "invalid_auth",
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "ok": false, "error": "invalid_auth" })),
            ),
            (
                "missing user_id",
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })),
            ),
            (
                "empty user_id",
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "ok": true, "user_id": "" })),
            ),
            (
                "blank user_id",
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "ok": true, "user_id": "  " })),
            ),
        ];
        for (case, auth) in bad_auth {
            for user in ["UBOT", "U1"] {
                let server = wiremock::MockServer::start().await;
                mount_reactions(
                    &server,
                    "Please review SUSE:Maintenance:1:1",
                    serde_json::json!([{ "name": "+1", "users": [user] }]),
                )
                .await;
                mount_auth(&server, auth.clone()).await;
                let (mut session, buf) =
                    gated_session(&server, "SUSE:Maintenance:1:1", Some(("C1", "1.0")));
                let rrid = require_update(&session).unwrap();

                let err = slack_review_gate(&mut session, &rrid).await.unwrap_err();

                let msg = err.to_string();
                assert!(msg.contains("bot identity"), "{case}/{user}: {msg}");
                assert!(msg.contains("not approving"), "{case}/{user}: {msg}");
                assert!(!msg.contains("xoxb"), "{case}/{user}: {msg}");
                assert!(!buf.contents().contains("acknowledged"), "{case}/{user}");
            }
        }
    }

    #[tokio::test]
    async fn slack_gate_refuses_when_slack_is_unreachable() {
        // Fail closed: an unreadable review request is not an approved one.
        let server = wiremock::MockServer::start().await;
        use wiremock::matchers::path;
        use wiremock::{Mock, ResponseTemplate};
        Mock::given(path("/reactions.get"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let (mut session, _buf) =
            gated_session(&server, "SUSE:Maintenance:1:1", Some(("C1", "1.0")));
        let rrid = require_update(&session).unwrap();

        let err = slack_review_gate(&mut session, &rrid).await.unwrap_err();
        assert!(err.to_string().contains("not approving"), "{err}");
    }

    #[tokio::test]
    async fn errors_when_no_report_loaded() {
        let (mut session, _buf) = empty_session();
        let args = matches(&Approve, &[]);
        let err = Approve.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(_)));
    }

    #[tokio::test]
    async fn reviewer_without_a_document_aborts_the_approval() {
        // No document to record the reviewer on, so the approval must abort
        // with a surfaced error rather than dispatching.
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(&Approve, &["-r", "alice"]);
        let err = Approve.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::NoDocument), "{err:?}");
        assert_eq!(session.metadata().base().reviewer, "");
    }

    #[tokio::test]
    async fn empty_reviewer_errors() {
        // A whitespace-only reviewer is rejected before any I/O.
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(&Approve, &["-r", "  "]);
        let err = Approve.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(m) if m.contains("non-empty string")));
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    // `set_var`/`remove_var` are `unsafe` in edition 2024; `#[serial]` makes the
    // mutation of the process-global `$OSC_CONFIG` exclusive.
    #[allow(unsafe_code)]
    async fn osc_dispatch_runs_for_maintenance_rrid() {
        // A missing oscrc makes credential resolution fail fast offline, so the
        // non-gitea dispatch and its error mapping run without a real backend.
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        session.config.session_user = "tester".to_owned();
        // SAFETY: inside the `#[serial(osc_config_env)]` critical section.
        unsafe { std::env::set_var("OSC_CONFIG", "/nonexistent/oscrc-for-tests") };
        let args = matches(&Approve, &["-g", "qam-sle"]);
        let res = Approve.call(&mut session, &args).await;
        // SAFETY: still inside that critical section.
        unsafe { std::env::remove_var("OSC_CONFIG") };
        if let Err(e) = res {
            assert!(matches!(e, CommandError::Other(m) if m.contains("obs approve failed")));
        }
    }

    #[tokio::test]
    async fn gitea_hash_match_proceeds_to_approve() {
        use mtui_datasources::assign_marker;
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // check_hash matches, and the comments GET has the acting user assigned
        // with no decision yet, so the LGTM posts and the Gitea path succeeds.
        let server = MockServer::start().await;
        mount_passed_document(&server).await;
        Mock::given(method("GET"))
            .and(path_regex(r"/comments$"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                    "id": 1,
                    "body": assign_marker("tester", "qam-sle"),
                    "updated_at": "2026-01-01T00:00:00Z"
                }])),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "requested_reviewers": [], "state": "open", "head": {"sha": "abc"}
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;

        let (mut session, buf) = session_with_hosts("SUSE:SLFO:1.2:5", &["h1"], "ok");
        session.metadata_mut().base_mut().giteaprapi = Some(server.uri());
        session.metadata_mut().base_mut().update_source = mtui_types::UpdateSource::Git;
        session.config.gitea_url = server.uri();
        session.config.gitea_token = "tok".to_owned();
        session.config.session_user = "tester".to_owned();
        session.config.teregen_api_v2 = server.uri();
        let args = matches(&Approve, &[]);
        Approve.call(&mut session, &args).await.unwrap();
        assert!(
            buf.contents().contains("approved SUSE:SLFO:1.2:5"),
            "expected success confirmation, got: {}",
            buf.contents()
        );
    }

    #[tokio::test]
    async fn gitea_approve_failure_is_surfaced() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // A 500 must surface as a CommandError, not an empty success.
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
        session.metadata_mut().base_mut().update_source = mtui_types::UpdateSource::Git;
        session.config.gitea_url = server.uri();
        session.config.gitea_token = "tok".to_owned();
        let args = matches(&Approve, &[]);
        let err = Approve.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(m) if m.contains("gitea approve failed")));
    }

    /// Serves a `PASSED` report document for `SUSE:SLFO:1.2:5`, so a Gitea
    /// approval gets past the verdict check.
    async fn mount_passed_document(server: &wiremock::MockServer) {
        use crate::commands::testkit::teregen::{decided_document_json, mount_document};

        let id = "SUSE:SLFO:1.2:5";
        let doc = decided_document_json(
            id,
            "slfo",
            Some(mtui_types::report_document::Verdict::Passed),
            None,
        );
        mount_document(server, id, &doc).await;
    }

    // Drives the hash-gate branches without a real Gitea PR head.
    use async_trait::async_trait;
    use mtui_testreport::{TestReport, TestReportBase};
    use std::collections::HashMap;

    struct FixedHashReport {
        base: TestReportBase,
        verdict: HashCheck,
    }
    #[async_trait]
    impl TestReport for FixedHashReport {
        fn base(&self) -> &TestReportBase {
            &self.base
        }
        fn base_mut(&mut self) -> &mut TestReportBase {
            &mut self.base
        }
        fn id(&self) -> String {
            "SUSE:SLFO:1.2:5".to_owned()
        }
        fn update_repos_parser(&self) -> HashMap<mtui_types::SystemProduct, String> {
            HashMap::new()
        }
        async fn check_hash(&self, _http: &mtui_datasources::HttpClient) -> HashCheck {
            self.verdict.clone()
        }
    }

    /// A session with an active Gitea-workflow report whose `check_hash`
    /// returns `verdict`, pointed at `giteaprapi`.
    fn fixed_hash_session(
        verdict: HashCheck,
        giteaprapi: &str,
    ) -> (Session, crate::commands::testkit::Buffer) {
        let (mut session, buf) = empty_session();
        let mut base = TestReportBase::new(mtui_config::Config::default());
        base.rrid = "SUSE:SLFO:1.2:5".parse().ok();
        base.update_source = mtui_types::UpdateSource::Git;
        base.giteaprapi = Some(giteaprapi.to_owned());
        session.config.gitea_token = "tok".to_owned();
        session.config.session_user = "tester".to_owned();
        session
            .templates
            .add(Box::new(FixedHashReport { base, verdict }));
        assert!(
            session.activate("SUSE:SLFO:1.2:5").is_active(),
            "seeded template must activate"
        );
        (session, buf)
    }

    /// A prompter that always answers `answer`, ignoring the prompt text.
    fn fixed_prompter(answer: &'static str) -> mtui_hosts::Prompter {
        mtui_hosts::Prompter::new(std::sync::Arc::new(move |_t: String| {
            Box::pin(async move { Ok(answer.to_owned()) })
                as std::pin::Pin<
                    Box<dyn std::future::Future<Output = std::io::Result<String>> + Send>,
                >
        }))
    }

    #[tokio::test]
    async fn gitea_hash_mismatch_aborts_headless() {
        // is_repl is false (the default), so the guard refuses without ever
        // consulting a prompter.
        let (mut session, _buf) = fixed_hash_session(
            HashCheck::Mismatch {
                expected: "old".to_owned(),
                actual: "new".to_owned(),
            },
            "http://gitea.invalid/api",
        );

        let args = matches(&Approve, &[]);
        let err = Approve.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(m) if m.contains("hash differs")));
    }

    /// `expected` is the hash the document records, so TeReGen's text.
    #[tokio::test]
    async fn gitea_hash_mismatch_logs_the_recorded_hash_on_one_line() {
        let (mut session, _buf) = fixed_hash_session(
            HashCheck::Mismatch {
                expected: "old\u{9b}2J\u{202e}\nFORGED record".to_owned(),
                actual: "new".to_owned(),
            },
            "http://gitea.invalid/api",
        );

        let args = matches(&Approve, &[]);
        crate::commands::testkit::log_capture::start();
        let err = Approve.call(&mut session, &args).await.unwrap_err();
        let logged = crate::commands::testkit::log_capture::take();

        let line = logged
            .iter()
            .find(|c| c.message.as_deref() == Some("GiteaPR hash differs from testreport"))
            .map(|c| c.fields.clone())
            .expect("the mismatch is logged");
        assert!(line.contains(" expected=old\\nFORGED record "), "{line:?}");
        assert!(!line.contains(['\u{9b}', '\u{202e}']), "{line:?}");
        // MCP returns the error as the tool result and the REPL logs it.
        assert_eq!(
            err.to_string(),
            "GiteaPR hash differs from testreport (old FORGED record -> new); \
             refusing to approve non-interactively"
        );
    }

    /// The recorded hash reaches the prompt and the decline error as one
    /// clean line.
    #[tokio::test]
    async fn gitea_hash_mismatch_prompt_and_decline_show_the_hash_on_one_line() {
        let (mut session, _buf) = fixed_hash_session(
            HashCheck::Mismatch {
                expected: "old\u{9b}2J\u{202e}\nFORGED record".to_owned(),
                actual: "new".to_owned(),
            },
            "http://gitea.invalid/api",
        );
        session.is_repl = true;
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = asked.clone();
        session.set_prompter(mtui_hosts::Prompter::new(std::sync::Arc::new(
            move |t: String| {
                seen.lock().unwrap().push(t);
                Box::pin(async move { Ok("n".to_owned()) })
                    as std::pin::Pin<
                        Box<dyn std::future::Future<Output = std::io::Result<String>> + Send>,
                    >
            },
        )));

        let args = matches(&Approve, &[]);
        let err = Approve.call(&mut session, &args).await.unwrap_err();

        assert_eq!(
            *asked.lock().unwrap(),
            [
                "GiteaPR hash differs from testreport (old FORGED record -> new); \
                 approve anyway? [y/N]: "
            ]
        );
        assert_eq!(
            err.to_string(),
            "GiteaPR hash differs from testreport (old FORGED record -> new); not approving"
        );
    }

    /// `--accept-head` prints the recorded hash before it approves.
    #[tokio::test]
    async fn accept_head_shows_the_recorded_hash_on_one_line() {
        let server = wiremock::MockServer::start().await;
        let (mut session, buf) = fixed_hash_session(
            HashCheck::Mismatch {
                expected: "old\u{9b}2J\u{202e}\nFORGED record".to_owned(),
                actual: "new".to_owned(),
            },
            &server.uri(),
        );
        session.config.gitea_url = server.uri();

        let args = matches(&Approve, &["--accept-head", "new"]);
        // The unmounted mock fails the approval itself; the line comes first.
        let _ = Approve.call(&mut session, &args).await;

        assert!(
            buf.contents()
                .contains("PR head new accepted (testreport has old FORGED record)\n"),
            "{}",
            buf.contents()
        );
    }

    #[tokio::test]
    async fn gitea_hash_mismatch_declined_in_repl_never_approves() {
        // The mock has no mounts, so an empty request log is positive proof
        // gitea.approve was never reached.
        let server = wiremock::MockServer::start().await;
        let (mut session, _buf) = fixed_hash_session(
            HashCheck::Mismatch {
                expected: "old".to_owned(),
                actual: "new".to_owned(),
            },
            &server.uri(),
        );
        session.config.gitea_url = server.uri();
        session.is_repl = true;
        session.set_prompter(fixed_prompter("n"));

        let args = matches(&Approve, &[]);
        let err = Approve.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(m) if m.contains("not approving")));
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn gitea_hash_mismatch_confirmed_in_repl_approves() {
        use mtui_datasources::assign_marker;
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        mount_passed_document(&server).await;
        Mock::given(method("GET"))
            .and(path_regex(r"/comments$"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                    "id": 1,
                    "body": assign_marker("tester", "qam-sle"),
                    "updated_at": "2026-01-01T00:00:00Z"
                }])),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "requested_reviewers": [], "state": "open", "head": {"sha": NEW}
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;

        let (mut session, buf) = fixed_hash_session(
            HashCheck::Mismatch {
                expected: "old".to_owned(),
                actual: NEW.to_owned(),
            },
            &server.uri(),
        );
        session.config.gitea_url = server.uri();
        session.config.teregen_api_v2 = server.uri();
        session.is_repl = true;
        session.set_prompter(fixed_prompter("y"));

        let args = matches(&Approve, &[]);
        Approve.call(&mut session, &args).await.unwrap();
        assert!(
            buf.contents().contains("approved SUSE:SLFO:1.2:5"),
            "expected success confirmation, got: {}",
            buf.contents()
        );
        let requests = server.received_requests().await.unwrap();
        assert!(
            requests
                .iter()
                .any(|r| r.method == wiremock::http::Method::POST),
            "expected a POST, got: {requests:?}"
        );
    }

    #[tokio::test]
    async fn gitea_hash_mismatch_in_repl_without_prompter_refuses() {
        // is_repl with no prompter (the `mtui-mcp` posture) must still refuse,
        // without ever calling Gitea.
        let server = wiremock::MockServer::start().await;
        let (mut session, _buf) = fixed_hash_session(
            HashCheck::Mismatch {
                expected: "old".to_owned(),
                actual: "new".to_owned(),
            },
            &server.uri(),
        );
        session.config.gitea_url = server.uri();
        session.is_repl = true;

        let args = matches(&Approve, &[]);
        let err = Approve.call(&mut session, &args).await.unwrap_err();
        assert!(
            matches!(err, CommandError::Other(m) if m.contains("refusing to approve non-interactively"))
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn gitea_hash_check_failure_refuses_in_repl() {
        // `Failed` produced no verdict, so there is nothing to confirm: it must
        // refuse without consulting this prompter, which would answer yes.
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_clone = calls.clone();
        let prompter = mtui_hosts::Prompter::new(std::sync::Arc::new(move |_t: String| {
            calls_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move { Ok("y".to_owned()) })
                as std::pin::Pin<
                    Box<dyn std::future::Future<Output = std::io::Result<String>> + Send>,
                >
        }));

        let (mut session, _buf) = fixed_hash_session(
            HashCheck::Failed("boom".to_owned()),
            "http://gitea.invalid/api",
        );
        session.is_repl = true;
        session.set_prompter(prompter);

        let args = matches(&Approve, &[]);
        let err = Approve.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(m) if m.contains("boom")));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// `approve -r` must not publish anything when a later, side-effect-free
    /// check would refuse the approval.
    mod gates_first {
        use std::str::FromStr;

        use mtui_types::report_document::{ReportDocument, Verdict};
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        use super::*;
        use crate::commands::testkit::NoOscrc;
        use crate::commands::testkit::teregen::{
            CancelWhileReading, EchoDocument, decided_document_json, document_json,
            document_put_body, document_reads, hold_unsent_edits, load_minimal_report,
            minimal_report_json, mount_auth_success, mount_report, set_bare_report_wd, stored,
            teregen_answering, unknown_verdict_document_json, untouched_minimal_refusal,
            warnings_only, write_oscrc, writes,
        };

        const ID: &str = "SUSE:SLFO:1.2:5";

        fn mismatch() -> HashCheck {
            HashCheck::Mismatch {
                expected: "old".to_owned(),
                actual: NEW.to_owned(),
            }
        }

        /// A teregen mock that expects exactly `puts` document uploads and
        /// stores a `PASSED` document.
        async fn teregen_expecting(puts: u64) -> MockServer {
            teregen_answering(ID, "slfo", puts, with_verdict(Some(Verdict::Passed))).await
        }

        /// TeReGen's copy of the document, with top `verdict` `verdict`.
        fn with_verdict(verdict: Option<Verdict>) -> ResponseTemplate {
            stored(&decided_document_json(ID, "slfo", verdict, Some("ok")))
        }

        /// A Gitea-workflow session holding a report document, whose teregen
        /// writer is wired to `teregen`. `OSC_CONFIG` is left to the caller.
        fn gitea_session(
            verdict: HashCheck,
            gitea: &str,
            teregen: &MockServer,
        ) -> (Session, tempfile::TempDir) {
            let (session, _buf, tmp) = gitea_session_with_display(verdict, gitea, teregen);
            (session, tmp)
        }

        /// [`gitea_session`] keeping its display buffer.
        fn gitea_session_with_display(
            verdict: HashCheck,
            gitea: &str,
            teregen: &MockServer,
        ) -> (Session, crate::commands::testkit::Buffer, tempfile::TempDir) {
            let (mut session, buf) = fixed_hash_session(verdict, gitea);
            session.config.gitea_url = gitea.to_owned();
            session.config.obs_api_url = teregen.uri();
            session.config.teregen_api_v2 = teregen.uri();
            let tmp = set_bare_report_wd(&mut session);
            let base = session.metadata_mut().base_mut();
            base.document = Some(ReportDocument::from_str(&document_json(ID, "slfo")).unwrap());
            base.document_etag = Some("\"stale\"".to_owned());
            (session, buf, tmp)
        }

        /// Gitea mock for an approval: the acting user is assigned and no
        /// decision exists yet, so the LGTM POST goes through. The PR head is
        /// `head`.
        async fn gitea_approving(head: &str) -> MockServer {
            let server = MockServer::start().await;
            gitea_approving_mounts(&server, head, 201).await;
            server
        }

        /// [`gitea_approving`]'s mocks on `server`, the LGTM POST answering
        /// `post`.
        async fn gitea_approving_mounts(server: &MockServer, head: &str, post: u16) {
            gitea_assigned_mounts(server, "tester", head, post).await;
        }

        /// [`gitea_approving_mounts`] with the PR assigned to `user`.
        async fn gitea_assigned_mounts(server: &MockServer, user: &str, head: &str, post: u16) {
            use mtui_datasources::assign_marker;
            use wiremock::matchers::path_regex;

            Mock::given(method("GET"))
                .and(path_regex(r"/comments$"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                        "id": 1,
                        "body": assign_marker(user, "qam-sle"),
                        "updated_at": "2026-01-01T00:00:00Z"
                    }])),
                )
                .mount(server)
                .await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "requested_reviewers": [], "state": "open", "head": {"sha": head}
                })))
                .mount(server)
                .await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(post).set_body_json(serde_json::json!({})))
                .mount(server)
                .await;
        }

        async fn approvals(gitea: &MockServer) -> usize {
            gitea
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|r| r.method == wiremock::http::Method::POST)
                .count()
        }

        #[tokio::test]
        async fn accept_head_naming_the_current_head_approves_headless() {
            let gitea = gitea_approving(NEW).await;
            let teregen = teregen_expecting(0).await;
            let (mut session, _tmp) = gitea_session(mismatch(), &gitea.uri(), &teregen);
            assert!(!session.is_repl, "premise: no prompter to answer for us");

            let args = matches(&Approve, &["--accept-head", NEW]);
            Approve.call(&mut session, &args).await.unwrap();

            assert_eq!(approvals(&gitea).await, 1);
        }

        /// `--user` names whose assignment the decision is for; the post must
        /// act as them too, with and without a pinned head. Mutation caught:
        /// either post taking `None` for the user.
        #[tokio::test]
        async fn the_user_named_by_user_reaches_the_post() {
            type Verdict = fn() -> HashCheck;
            let cases: [(Verdict, &[&str]); 2] =
                [(|| HashCheck::Ok, &[]), (mismatch, &["--accept-head", NEW])];
            for (verdict, head_args) in cases {
                // Without `--user` the PR is not the token user's, so nothing posts.
                for (user, posts) in [(None, 0), (Some("bob"), 1)] {
                    let gitea = MockServer::start().await;
                    gitea_assigned_mounts(&gitea, "bob", NEW, 201).await;
                    let teregen = teregen_expecting(0).await;
                    let (mut session, _tmp) = gitea_session(verdict(), &gitea.uri(), &teregen);
                    let mut argv = head_args.to_vec();
                    argv.extend(user.iter().flat_map(|u| ["--user", u]));

                    let res = Approve.call(&mut session, &matches(&Approve, &argv)).await;

                    assert_eq!(res.is_ok(), user.is_some(), "{argv:?}: {res:?}");
                    assert_eq!(approvals(&gitea).await, posts, "{argv:?}");
                }
            }
        }

        #[tokio::test]
        async fn accept_head_naming_another_head_refuses_and_names_the_current_one() {
            let gitea = gitea_approving(NEW).await;
            let teregen = teregen_expecting(0).await;
            let (mut session, _tmp) = gitea_session(mismatch(), &gitea.uri(), &teregen);

            let args = matches(&Approve, &["--accept-head", "older"]);
            let err = Approve.call(&mut session, &args).await.unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m)
                    if m.contains(&format!("PR head is {NEW}, not older"))),
                "{err:?}"
            );
            assert_eq!(approvals(&gitea).await, 0);
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn an_unassigned_gitea_pr_publishes_nothing() {
            let gitea = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
                .mount(&gitea)
                .await;
            let teregen = teregen_expecting(0).await;
            let dir = tempfile::tempdir().unwrap();
            let (mut session, _tmp) = gitea_session(HashCheck::Ok, &gitea.uri(), &teregen);

            let args = matches(&Approve, &["-r", "alice"]);
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
            let err = Approve.call(&mut session, &args).await.unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m) if m.starts_with("gitea approve failed")),
                "{err:?}"
            );
            assert_eq!(session.metadata().base().reviewer, "");
            teregen.verify().await;
        }

        const STALE_REVISION: &str = "r000000000000";

        fn revision_lines(out: &str) -> Vec<&str> {
            out.lines()
                .filter(|l| l.starts_with("document revision: "))
                .collect()
        }

        /// `--if-revision` naming another document records and approves
        /// nothing; the current revision, and no flag at all, are the controls
        /// that prove the same fixture can do both. Mutations caught: the gate
        /// removed, placed after the reviewer is recorded, or refusing every
        /// revision; the new revision printed without the flag.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_stale_revision_uploads_and_approves_nothing() {
            for case in ["stale", "current", "none"] {
                let approves = case != "stale";
                let gitea = gitea_approving(NEW).await;
                let teregen = teregen_expecting(u64::from(approves)).await;
                let dir = tempfile::tempdir().unwrap();
                let (mut session, buf, _tmp) =
                    gitea_session_with_display(HashCheck::Ok, &gitea.uri(), &teregen);
                session.metadata_mut().base_mut().document_dirty = true;
                let read = session.metadata().base().document_revision().unwrap();
                let read = read.unwrap();
                let argv = match case {
                    "stale" => vec!["-r", "alice", "--if-revision", STALE_REVISION],
                    "current" => vec!["-r", "alice", "--if-revision", &read],
                    _ => vec!["-r", "alice"],
                };

                let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
                let res = Approve.call(&mut session, &matches(&Approve, &argv)).await;

                let out = buf.contents();
                let base = session.metadata().base();
                if approves {
                    res.unwrap();
                    assert_eq!(base.reviewer, "alice", "{case}");
                    assert_eq!(approvals(&gitea).await, 1, "{case}");
                    let now = base.document_revision().unwrap().unwrap();
                    let wants = if case == "current" {
                        vec![format!("document revision: {now}")]
                    } else {
                        Vec::new()
                    };
                    assert_eq!(revision_lines(&out), wants, "{case}: {out}");
                } else {
                    assert_eq!(
                        res.unwrap_err().to_string(),
                        format!(
                            "the report changed since you read it (revision {STALE_REVISION}, \
                             now {read}); nothing was uploaded or posted. Read it again and \
                             retry with its revision"
                        )
                    );
                    assert_eq!(base.reviewer, "");
                    assert!(base.document_dirty);
                    assert!(gitea.received_requests().await.unwrap().is_empty());
                    assert_eq!(revision_lines(&out), Vec::<&str>::new(), "{out}");
                }
                teregen.verify().await;
            }
        }

        /// The record moved the revision, so a post that then fails still
        /// names the new one. Mutation caught: the line printed after the post.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_failed_post_still_prints_the_recorded_revision() {
            use wiremock::matchers::path as wpath;

            let gitea = MockServer::start().await;
            gitea_approving_mounts(&gitea, NEW, 500).await;
            let teregen = MockServer::start().await;
            mount_auth_success(&teregen).await;
            Mock::given(method("GET"))
                .and(wpath(format!("/reports/{ID}")))
                .respond_with(with_verdict(Some(Verdict::Passed)))
                .mount(&teregen)
                .await;
            Mock::given(method("PUT"))
                .and(wpath(format!("/reports/{ID}")))
                .respond_with(EchoDocument)
                .expect(1)
                .mount(&teregen)
                .await;
            let dir = tempfile::tempdir().unwrap();
            let (mut session, buf, _tmp) =
                gitea_session_with_display(HashCheck::Ok, &gitea.uri(), &teregen);
            let read = session.metadata().base().document_revision().unwrap();
            let read = read.unwrap();
            let args = matches(&Approve, &["-r", "alice", "--if-revision", &read]);

            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
            let err = Approve.call(&mut session, &args).await.unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m) if m.starts_with("gitea approve failed: ")),
                "{err:?}"
            );
            let now = session.metadata().base().document_revision().unwrap();
            let now = now.unwrap();
            assert_ne!(now, read, "premise: the record moved the revision");
            let out = buf.contents();
            assert_eq!(
                revision_lines(&out),
                [format!("document revision: {now}")],
                "{out}"
            );
        }

        /// A verdict read that refuses once the reviewer is stored still names
        /// the new revision. Mutation caught: the line printed after that
        /// read unless the record failed.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_verdict_refused_after_the_record_prints_the_revision() {
            use wiremock::matchers::path as wpath;

            let gitea = gitea_approving(NEW).await;
            let teregen = MockServer::start().await;
            mount_auth_success(&teregen).await;
            Mock::given(method("GET"))
                .and(wpath(format!("/reports/{ID}")))
                .respond_with(with_verdict(Some(Verdict::Failed)))
                .expect(1)
                .mount(&teregen)
                .await;
            Mock::given(method("PUT"))
                .and(wpath(format!("/reports/{ID}")))
                .respond_with(EchoDocument)
                .expect(1)
                .mount(&teregen)
                .await;
            let dir = tempfile::tempdir().unwrap();
            let (mut session, buf, _tmp) =
                gitea_session_with_display(HashCheck::Ok, &gitea.uri(), &teregen);
            let read = session.metadata().base().document_revision().unwrap();
            let read = read.unwrap();
            let args = matches(&Approve, &["-r", "alice", "--if-revision", &read]);

            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
            let err = Approve.call(&mut session, &args).await.unwrap_err();

            assert_eq!(
                err.to_string(),
                format!(
                    "gitea approve failed: report document for {ID} has verdict FAILED, not \
                     PASSED; set it and `commit` the report first (refusing to approve)"
                )
            );
            assert_eq!(approvals(&gitea).await, 0);
            assert_eq!(session.metadata().base().reviewer, "alice");
            let now = session.metadata().base().document_revision().unwrap();
            let now = now.unwrap();
            assert_ne!(now, read, "premise: the record moved the revision");
            let out = buf.contents();
            assert_eq!(
                revision_lines(&out),
                [format!("document revision: {now}")],
                "{out}"
            );
            teregen.verify().await;
        }

        /// On OBS too an accept that fails after the record names the new
        /// revision. Mutation caught: the line printed in the Gitea arm only,
        /// unless the record failed.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_failed_obs_post_still_prints_the_recorded_revision() {
            use wiremock::matchers::path as wpath;

            let server = MockServer::start().await;
            mount_auth_success(&server).await;
            let passed =
                decided_document_json(OBS_ID, "maintenance", Some(Verdict::Passed), Some("ok"));
            Mock::given(method("GET"))
                .and(wpath(format!("/reports/{OBS_ID}")))
                .respond_with(stored(&passed))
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
                     <review state='accepted' by_group='qam-sle'>\
                     <history who='alice' when='2020-01-01T00:00:00'>\
                     <description>Review got accepted</description></history></review>\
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
            base.document = Some(ReportDocument::from_str(&passed).unwrap());
            base.document_etag = Some("\"stored\"".to_owned());
            let read = session.metadata().base().document_revision().unwrap();
            let read = read.unwrap();
            let args = matches(&Approve, &["-r", "alice", "--if-revision", &read]);

            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &server));
            let err = Approve.call(&mut session, &args).await.unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m) if m.starts_with("obs approve failed: ")),
                "{err:?}"
            );
            assert_eq!(session.metadata().base().reviewer, "alice");
            let now = session.metadata().base().document_revision().unwrap();
            let now = now.unwrap();
            assert_ne!(now, read, "premise: the record moved the revision");
            let out = buf.contents();
            assert_eq!(
                revision_lines(&out),
                [format!("document revision: {now}")],
                "{out}"
            );
            server.verify().await;
        }

        /// With nothing to record the revision is still answered. Mutation
        /// caught: the line printed only when a reviewer or override is given.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn the_revision_is_printed_with_nothing_to_record() {
            let gitea = gitea_approving(NEW).await;
            let teregen = teregen_expecting(0).await;
            let dir = tempfile::tempdir().unwrap();
            let (mut session, buf, _tmp) =
                gitea_session_with_display(HashCheck::Ok, &gitea.uri(), &teregen);
            let read = session.metadata().base().document_revision().unwrap();
            let read = read.unwrap();
            let args = matches(&Approve, &["--if-revision", &read]);

            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
            Approve.call(&mut session, &args).await.unwrap();

            assert_eq!(approvals(&gitea).await, 1);
            let out = buf.contents();
            assert_eq!(
                revision_lines(&out),
                [format!("document revision: {read}")],
                "{out}"
            );
            teregen.verify().await;
        }

        /// A guard that was asked for must not pass for want of a document to
        /// check. Mutation caught: relying on `check_revision`, which passes
        /// when no document is loaded.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn if_revision_without_a_document_is_refused() {
            let _oscrc = NoOscrc::set();
            let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
            let args = matches(&Approve, &["--if-revision", STALE_REVISION]);

            let err = Approve.call(&mut session, &args).await.unwrap_err();

            assert!(matches!(err, CommandError::NoDocument), "{err:?}");
        }

        /// `-g` is argument validation, and an unassigned request is a read:
        /// neither needs the upload, so neither may follow it.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn the_obs_group_and_assignment_checks_publish_nothing() {
            use wiremock::matchers::path as any_path;

            let id = "SUSE:Maintenance:1:1";
            for (argv, wants) in [
                (vec!["-r", "alice", "-g", "qam-sle"], "group approval"),
                (vec!["-r", "alice"], "is not assigned"),
            ] {
                let teregen = teregen_expecting(0).await;
                Mock::given(method("GET"))
                    .and(any_path("/request/1"))
                    .respond_with(ResponseTemplate::new(200).set_body_string(
                        "<request id='1'><state name='review'/>\
                         <review state='new' by_group='qam-sle'/></request>",
                    ))
                    .mount(&teregen)
                    .await;
                let dir = tempfile::tempdir().unwrap();
                let (mut session, _buf) = session_with_hosts(id, &["h1"], "ok");
                session.config.obs_api_url = teregen.uri();
                session.config.teregen_api_v2 = teregen.uri();
                let _tmp = set_bare_report_wd(&mut session);
                let base = session.metadata_mut().base_mut();
                base.document =
                    Some(ReportDocument::from_str(&document_json(id, "maintenance")).unwrap());
                base.document_etag = Some("\"stale\"".to_owned());

                let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
                let err = Approve
                    .call(&mut session, &matches(&Approve, &argv))
                    .await
                    .unwrap_err();

                assert!(
                    matches!(&err, CommandError::Other(m)
                        if m.starts_with("obs approve failed") && m.contains(wants)),
                    "{wants}: {err:?}"
                );
                assert_eq!(session.metadata().base().reviewer, "", "{wants}");
                teregen.verify().await;
            }
        }

        /// Gate the session on a Slack review request whose message reads `text`
        /// and carries a `+1` from each of `users`. `/auth.test` is left to the
        /// caller.
        async fn enable_slack(
            session: &mut Session,
            slack: &MockServer,
            text: &str,
            users: &[&str],
        ) {
            mount_reactions(
                slack,
                text,
                serde_json::json!([{ "name": "+1", "users": users }]),
            )
            .await;
            session.config.slack_enabled = true;
            session.config.slack_token = "xoxb-test".to_owned();
            session.config.slack_channel = "C1".to_owned();
            session.config.slack_api_url = slack.uri();
            session.metadata_mut().base_mut().slack_review =
                Some(mtui_testreport::SlackReviewMarker {
                    channel: "C1".to_owned(),
                    ts: "1.0".to_owned(),
                });
        }

        fn bot_is(id: &str) -> ResponseTemplate {
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "ok": true, "user_id": id }))
        }

        /// The review request is for another request whose RRID merely starts
        /// with this one's: nothing may be recorded or approved. The matching
        /// message is the control that proves the same fixture can approve.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_slack_message_for_a_longer_rrid_publishes_and_approves_nothing() {
            for (text, approves) in [
                ("Please review SUSE:SLFO:1.2:50", false),
                ("Please review SUSE:SLFO:1.2:5", true),
            ] {
                let gitea = gitea_approving(NEW).await;
                let teregen = teregen_expecting(u64::from(approves)).await;
                let slack = MockServer::start().await;
                let dir = tempfile::tempdir().unwrap();
                let (mut session, _tmp) = gitea_session(HashCheck::Ok, &gitea.uri(), &teregen);
                enable_slack(&mut session, &slack, text, &["U1"]).await;
                mount_auth(&slack, bot_is("UBOT")).await;
                let args = matches(&Approve, &["-r", "alice"]);

                let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
                let res = Approve.call(&mut session, &args).await;

                if approves {
                    res.unwrap();
                    assert_eq!(session.metadata().base().reviewer, "alice");
                    assert_eq!(approvals(&gitea).await, 1);
                } else {
                    let err = res.unwrap_err();
                    assert!(
                        matches!(&err, CommandError::Other(m) if m.contains("does not mention")),
                        "{err:?}"
                    );
                    assert_eq!(session.metadata().base().reviewer, "");
                    assert!(!session.metadata().base().document_dirty);
                    assert_eq!(approvals(&gitea).await, 0);
                    assert!(gitea.received_requests().await.unwrap().is_empty());
                }
                teregen.verify().await;
            }
        }

        /// A bot-only `+1` approves nothing once the bot's identity cannot be
        /// checked. The healthy `auth.test` with a human `+1` is the control
        /// that proves the same fixture can approve.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn an_unverifiable_slack_bot_identity_publishes_and_approves_nothing() {
            for (auth, users, approves) in [
                (ResponseTemplate::new(503), ["UBOT"], false),
                (bot_is(" "), ["UBOT"], false),
                (bot_is("UBOT"), ["U1"], true),
            ] {
                let gitea = gitea_approving(NEW).await;
                let teregen = teregen_expecting(u64::from(approves)).await;
                let slack = MockServer::start().await;
                let dir = tempfile::tempdir().unwrap();
                let (mut session, _tmp) = gitea_session(HashCheck::Ok, &gitea.uri(), &teregen);
                enable_slack(
                    &mut session,
                    &slack,
                    "Please review SUSE:SLFO:1.2:5",
                    &users,
                )
                .await;
                mount_auth(&slack, auth).await;
                let args = matches(&Approve, &["-r", "alice"]);

                let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
                let res = Approve.call(&mut session, &args).await;

                if approves {
                    res.unwrap();
                    assert_eq!(session.metadata().base().reviewer, "alice");
                    assert_eq!(approvals(&gitea).await, 1);
                } else {
                    let err = res.unwrap_err();
                    assert!(
                        matches!(&err, CommandError::Other(m) if m.contains("bot identity")),
                        "{err:?}"
                    );
                    assert_eq!(session.metadata().base().reviewer, "");
                    assert!(!session.metadata().base().document_dirty);
                    assert!(gitea.received_requests().await.unwrap().is_empty());
                }
                teregen.verify().await;
            }
        }

        /// A bad reviewer name is refused before any Slack or Gitea round trip.
        #[tokio::test]
        async fn a_bad_reviewer_is_refused_before_any_round_trip() {
            let slack = MockServer::start().await;
            let (mut session, _buf) = gated_session(&slack, "SUSE:Maintenance:1:1", None);

            let err = Approve
                .call(&mut session, &matches(&Approve, &["-r", "  "]))
                .await
                .unwrap_err();
            assert!(err.to_string().contains("non-empty string"), "{err}");
            let bad = format!("ali{}ce", char::from_u32(0).unwrap());
            let err = Approve
                .call(&mut session, &matches(&Approve, &["-r", bad.as_str()]))
                .await
                .unwrap_err();
            assert!(err.to_string().contains("--reviewer"), "{err}");
            assert!(err.to_string().contains("U+0000"), "{err}");
            let err = Approve
                .call(&mut session, &matches(&Approve, &["-r", "alice"]))
                .await
                .unwrap_err();
            assert!(matches!(err, CommandError::NoDocument), "{err:?}");

            assert!(slack.received_requests().await.unwrap().is_empty());
        }

        /// The head can move while the document uploads: the LGTM then goes
        /// unposted. Mutation caught: calling the unpinned `approve`.
        #[tokio::test]
        async fn a_head_that_moves_before_the_lgtm_is_not_approved() {
            let gitea = gitea_approving(MOVED).await;
            let teregen = teregen_expecting(0).await;
            let (mut session, _tmp) = gitea_session(mismatch(), &gitea.uri(), &teregen);

            let args = matches(&Approve, &["--accept-head", NEW]);
            let err = Approve.call(&mut session, &args).await.unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m)
                    if m.contains(&format!("PR head moved from {NEW} to {MOVED}")) && m.contains("re-run")),
                "{err:?}"
            );
            assert_eq!(approvals(&gitea).await, 0);
        }

        /// A malformed PR head is refused at the LGTM and never quoted.
        /// Mutation caught: `get_hash` passing the raw head, which reads as a
        /// moved head and prints it.
        #[tokio::test]
        async fn a_malformed_head_is_refused_without_quoting_it() {
            let gitea = gitea_approving("new\u{1b}[2J").await;
            let teregen = teregen_expecting(0).await;
            let (mut session, _tmp) = gitea_session(mismatch(), &gitea.uri(), &teregen);

            let args = matches(&Approve, &["--accept-head", NEW]);
            let err = Approve.call(&mut session, &args).await.unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m)
                    if m.contains("malformed head.sha") && !m.contains('\u{1b}')),
                "{err:?}"
            );
            assert_eq!(approvals(&gitea).await, 0);
        }

        /// `--accept-head` pins the head even when the report is not stale.
        #[tokio::test]
        async fn accept_head_pins_the_head_of_a_matching_report_too() {
            let gitea = gitea_approving(PINNED).await;
            let teregen = teregen_expecting(0).await;
            let (mut session, _tmp) = gitea_session(HashCheck::Ok, &gitea.uri(), &teregen);
            session.metadata_mut().base_mut().giteacohash = Some(PINNED.to_owned());

            let other = matches(&Approve, &["--accept-head", "zzz"]);
            let err = Approve.call(&mut session, &other).await.unwrap_err();
            assert!(
                matches!(&err, CommandError::Other(m) if m.contains(&format!("PR head is {PINNED}, not zzz"))),
                "{err:?}"
            );
            assert_eq!(approvals(&gitea).await, 0);

            let same = matches(&Approve, &["--accept-head", PINNED]);
            Approve.call(&mut session, &same).await.unwrap();
            assert_eq!(approvals(&gitea).await, 1);
        }

        #[tokio::test]
        async fn accept_head_cannot_be_checked_against_a_report_without_a_hash() {
            let gitea = gitea_approving("abc").await;
            let teregen = teregen_expecting(0).await;
            let (mut session, _tmp) = gitea_session(HashCheck::Ok, &gitea.uri(), &teregen);
            assert_eq!(session.metadata().base().giteacohash, None);

            let args = matches(&Approve, &["--accept-head", "abc"]);
            let err = Approve.call(&mut session, &args).await.unwrap_err();

            assert!(err.to_string().contains("records no PR hash"), "{err}");
            assert_eq!(approvals(&gitea).await, 0);
        }

        #[tokio::test]
        async fn accept_head_is_trimmed_but_never_a_prefix() {
            let server = MockServer::start().await;
            let teregen = teregen_expecting(0).await;
            let verdict = HashCheck::Mismatch {
                expected: "old".to_owned(),
                actual: "abcdef0123".to_owned(),
            };
            let (mut session, _tmp) = gitea_session(verdict, &server.uri(), &teregen);

            hash_gate(&mut session, &http(), Some(" abcdef0123\n"))
                .await
                .unwrap();
            let err = hash_gate(&mut session, &http(), Some("abcdef"))
                .await
                .unwrap_err();

            assert!(err.to_string().contains("not abcdef;"), "{err}");
        }

        /// A report whose `check_hash` compares nothing (an OBS-shaped report
        /// whose document says Gitea) never offers its recorded hash as the PR
        /// head unless it is a commit id. Mutation caught: taking
        /// `giteacohash` as the head unchecked.
        #[tokio::test]
        async fn a_malformed_recorded_hash_is_refused_unquoted_on_both_paths() {
            const ID: &str = "SUSE:Maintenance:1:2";
            for accept_head in [Some("zzz"), None] {
                let (mut session, _buf) = empty_session();
                let mut report = mtui_testreport::ObsReport::new(session.config.clone());
                let base = report.base_mut();
                base.rrid = ID.parse().ok();
                base.update_source = mtui_types::UpdateSource::Git;
                base.giteacohash = Some("abc\u{1b}[2J\nFORGED".to_owned());
                session.templates.add(Box::new(report));
                assert!(session.activate(ID).is_active());

                let err = hash_gate(&mut session, &http(), accept_head)
                    .await
                    .unwrap_err();

                assert_eq!(
                    err.to_string(),
                    "the report's recorded PR hash is malformed; not approving",
                    "{accept_head:?}"
                );
            }
        }

        /// A head Gitea sent malformed is no verdict: nothing is approved, with
        /// or without a pin. Mutations caught: `BadHead` passing as `Ok(None)`,
        /// which posts an unpinned LGTM; passing as the `--accept-head` value.
        #[tokio::test]
        async fn a_malformed_pr_head_verdict_approves_nothing() {
            for args in [&[][..], &["--accept-head", NEW][..]] {
                let gitea = gitea_approving(NEW).await;
                let teregen = teregen_expecting(0).await;
                let verdict = HashCheck::BadHead(format!(
                    "Gitea API call failed: {}/pulls/1 - malformed head.sha",
                    gitea.uri()
                ));
                let (mut session, _tmp) = gitea_session(verdict, &gitea.uri(), &teregen);

                let err = Approve
                    .call(&mut session, &matches(&Approve, args))
                    .await
                    .unwrap_err();

                assert!(
                    err.to_string().contains("malformed head.sha"),
                    "{args:?}: {err}"
                );
                assert_eq!(approvals(&gitea).await, 0, "{args:?}");
            }
        }

        #[tokio::test]
        async fn accept_head_does_not_override_a_missing_verdict() {
            let server = MockServer::start().await;
            let teregen = teregen_expecting(0).await;
            let (mut session, _tmp) = gitea_session(
                HashCheck::Failed("boom".to_owned()),
                &server.uri(),
                &teregen,
            );

            let err = hash_gate(&mut session, &http(), Some(NEW))
                .await
                .unwrap_err();

            assert!(err.to_string().contains("boom"), "{err}");
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn accept_head_lets_a_stale_loaded_report_be_recorded_then_approved() {
            let gitea = gitea_approving(NEW).await;
            let teregen = teregen_expecting(1).await;
            let dir = tempfile::tempdir().unwrap();
            let (mut session, _tmp) = gitea_session(mismatch(), &gitea.uri(), &teregen);
            session.metadata_mut().base_mut().stale_hash_warning =
                Some("template hash mismatch (stale checkout)".to_owned());

            let args = matches(&Approve, &["-r", "alice", "--accept-head", NEW]);
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
            Approve.call(&mut session, &args).await.unwrap();

            assert_eq!(session.metadata().base().reviewer, "alice");
            teregen.verify().await;
            assert_eq!(approvals(&gitea).await, 1);
        }

        #[test]
        fn accept_head_completes() {
            let (session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
            assert_eq!(
                Approve.complete(&session, "--acc", ""),
                vec!["--accept-head"]
            );
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_refused_hash_gate_publishes_nothing() {
            let teregen = teregen_expecting(0).await;
            let dir = tempfile::tempdir().unwrap();
            let gitea = MockServer::start().await;
            let (mut session, _tmp) = gitea_session(mismatch(), &gitea.uri(), &teregen);
            let args = matches(&Approve, &["-r", "alice"]);

            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
            let err = Approve.call(&mut session, &args).await.unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m) if m.contains("hash differs")),
                "{err:?}"
            );
            assert_eq!(session.metadata().base().reviewer, "");
            teregen.verify().await;
            assert!(gitea.received_requests().await.unwrap().is_empty());
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_missing_gitea_token_publishes_nothing() {
            let teregen = teregen_expecting(0).await;
            let dir = tempfile::tempdir().unwrap();
            let (mut session, _tmp) =
                gitea_session(HashCheck::Ok, "http://gitea.invalid/api", &teregen);
            session.config.gitea_token = String::new();
            let args = matches(&Approve, &["-r", "alice"]);

            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
            let err = Approve.call(&mut session, &args).await.unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m) if m.contains("could not build Gitea client")),
                "{err:?}"
            );
            assert_eq!(session.metadata().base().reviewer, "");
            teregen.verify().await;
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn an_unbuildable_http_client_publishes_nothing() {
            use mtui_config::SslVerify;

            let teregen = teregen_expecting(0).await;
            let dir = tempfile::tempdir().unwrap();
            let id = "SUSE:Maintenance:1:1";
            let (mut session, _buf) = session_with_hosts(id, &["h1"], "ok");
            session.config.obs_api_url = teregen.uri();
            session.config.teregen_api_v2 = teregen.uri();
            session.config.ssl_verify = SslVerify::CaBundle("/nonexistent/mtui-685-ca.pem".into());
            let _tmp = set_bare_report_wd(&mut session);
            let base = session.metadata_mut().base_mut();
            base.document =
                Some(ReportDocument::from_str(&document_json(id, "maintenance")).unwrap());
            base.document_etag = Some("\"stale\"".to_owned());
            let args = matches(&Approve, &["-r", "alice"]);

            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
            let err = Approve.call(&mut session, &args).await.unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m) if m.starts_with("could not build ")),
                "{err:?}"
            );
            assert_eq!(session.metadata().base().reviewer, "");
            teregen.verify().await;
        }

        /// Only the server's copy decides: the loaded one says `PASSED` in each
        /// row. Mutations caught: skipping the check, or running it after the
        /// LGTM, posts; accepting anything but `PASSED` posts on `null` or
        /// `FAILED`; folding an unreadable verdict into a pass posts on the
        /// lowercase openQA spelling, which the top `verdict` does not allow.
        #[tokio::test]
        async fn gitea_approve_refuses_a_server_verdict_that_is_not_passed() {
            use mtui_types::report_document::Req;

            for (verdict, body, wants) in [
                (
                    "null",
                    decided_document_json(ID, "slfo", None, Some("ok")),
                    "has verdict null, not PASSED",
                ),
                (
                    "FAILED",
                    decided_document_json(ID, "slfo", Some(Verdict::Failed), Some("ok")),
                    "has verdict FAILED, not PASSED",
                ),
                (
                    "passed",
                    unknown_verdict_document_json(ID, "slfo", "passed"),
                    "cannot read the report document for SUSE:SLFO:1.2:5",
                ),
            ] {
                let gitea = gitea_approving("abc").await;
                let teregen = teregen_answering(ID, "slfo", 0, stored(&body)).await;
                let (mut session, _tmp) = gitea_session(HashCheck::Ok, &gitea.uri(), &teregen);
                if let Some(doc) = session.metadata_mut().base_mut().document.as_mut() {
                    doc.verdict = Req(Some(Verdict::Passed));
                }

                let err = Approve
                    .call(&mut session, &matches(&Approve, &[]))
                    .await
                    .unwrap_err();

                assert!(
                    matches!(&err, CommandError::Other(m)
                        if m.starts_with("gitea approve failed: ")
                            && m.contains(wants)
                            && m.contains("refusing to approve")),
                    "{verdict}: {err:?}"
                );
                assert_eq!(
                    writes(&gitea.received_requests().await.unwrap()),
                    0,
                    "{verdict}"
                );
                assert_eq!(
                    document_reads(&teregen.received_requests().await.unwrap(), ID),
                    1,
                    "{verdict}"
                );
            }
        }

        /// Recording a reviewer or an override onto a minimal report with no
        /// tester content is refused before any request: the upload would stop
        /// TeReGen replacing it. A pending saved copy is refused as that, and
        /// uncommitted edits are named. Mutations caught: either guard
        /// removed, which uploads; the saved-copy check dropped; a dirty
        /// report taken for an untouched one, or let through.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn an_untouched_minimal_report_takes_no_reviewer_and_no_override() {
            for (argv, what, state) in [
                (vec!["-r", "alice"], "the reviewer", "untouched"),
                (vec!["-r", "alice"], "the reviewer", "dirty"),
                (vec!["-r", "alice"], "the reviewer", "pending"),
                (
                    vec!["--override", "openQA covers it"],
                    "the override",
                    "untouched",
                ),
                (
                    vec!["--override", "openQA covers it"],
                    "the override",
                    "dirty",
                ),
                (
                    vec!["--override", "openQA covers it"],
                    "the override",
                    "pending",
                ),
            ] {
                let gitea = gitea_approving("abc").await;
                let teregen = teregen_expecting(0).await;
                let (mut session, _buf, _tmp) = override_session(&gitea, &teregen);
                load_minimal_report(&mut session, |_| {});
                let wanted = match state {
                    "untouched" => untouched_minimal_refusal(ID, "approve", what),
                    _ => hold_unsent_edits(&mut session, state == "pending", "approve", what),
                };
                let dir = tempfile::tempdir().unwrap();

                let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
                let err = Approve
                    .call(&mut session, &matches(&Approve, &argv))
                    .await
                    .unwrap_err();

                assert_eq!(err.to_string(), wanted, "{what}, {state}");
                assert!(gitea.received_requests().await.unwrap().is_empty());
                assert!(teregen.received_requests().await.unwrap().is_empty());
                let doc = session.metadata().base().document.clone().unwrap();
                assert!(!doc.has_tester_content(), "{what}, {state}");
            }
        }

        /// A verdict written locally and not yet committed is tester content:
        /// `-r` uploads it with the reviewer, as the tester asked, and the
        /// approval goes on. Mutation caught: judging TeReGen's copy, or
        /// refusing every minimal report.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_minimal_report_with_an_uncommitted_verdict_takes_a_reviewer() {
            let gitea = gitea_approving("abc").await;
            let teregen = teregen_expecting(1).await;
            let (mut session, _tmp) = gitea_session(HashCheck::Ok, &gitea.uri(), &teregen);
            load_minimal_report(&mut session, |doc| doc["verdict"] = "PASSED".into());
            session.metadata_mut().base_mut().document_dirty = true;
            let dir = tempfile::tempdir().unwrap();

            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
            Approve
                .call(&mut session, &matches(&Approve, &["-r", "alice"]))
                .await
                .unwrap();

            let sent = document_put_body(&teregen, ID).await;
            assert_eq!(sent["verdict"], "PASSED");
            assert_eq!(sent["people"]["reviewer"]["name"], "alice");
            assert_eq!(
                sent["install"]["no_targets"]["reason"], "not_composed",
                "{sent}"
            );
            assert_eq!(approvals(&gitea).await, 1);
            teregen.verify().await;
        }

        /// A finished minimal report passes `approve_check` under the manual
        /// workflow with no `--override`: it cannot record an install check.
        /// The same copy without its regression section is still refused.
        /// Mutations caught: `/testing/install` owed again, or the regression
        /// section waived too.
        #[tokio::test]
        async fn a_finished_minimal_report_approves_under_the_content_check() {
            let finish = |doc: &mut serde_json::Value| {
                doc["verdict"] = "PASSED".into();
                doc["comment"] = "no product composes it".into();
                let source = &mut doc["review"]["source"];
                source["new_version_or_package"] = false.into();
                source["untracked_changes"] = false.into();
                source["comment"] = "diff reviewed".into();
                let log = &mut doc["review"]["build_log"];
                log["test_suite_sufficient"] = true.into();
                log["test_suite_passed"] = true.into();
                log["comment"] = "the suite passed".into();
            };
            for regression in [true, false] {
                let copy = minimal_report_json(ID, |doc| {
                    finish(doc);
                    if regression {
                        doc["testing"]["regression"] = serde_json::json!({
                            "verdict": "PASSED", "comment": "checked by hand",
                        });
                    }
                });
                let gitea = gitea_approving("abc").await;
                let teregen = teregen_answering(ID, "slfo", 0, stored(&copy)).await;
                let (mut session, _tmp) = gitea_session(HashCheck::Ok, &gitea.uri(), &teregen);
                session.config.report_approve_check = true;
                session.metadata_mut().base_mut().workflow = mtui_types::Workflow::Manual;
                session.metadata_mut().base_mut().document = Some(copy.parse().unwrap());

                let result = Approve.call(&mut session, &matches(&Approve, &[])).await;

                if regression {
                    result.unwrap();
                    assert_eq!(approvals(&gitea).await, 1);
                } else {
                    let err = result.unwrap_err().to_string();
                    assert!(
                        err.starts_with(
                            "gitea approve failed: report document for SUSE:SLFO:1.2:5 still \
                             owes 1 error under the manual workflow of the loaded template \
                             (set_workflow changes it): missing-section /testing/regression;"
                        ),
                        "{err}"
                    );
                    assert_eq!(approvals(&gitea).await, 0);
                }
                teregen.verify().await;
            }
        }

        /// `[report] approve_check` refuses a `PASSED` server copy that still
        /// owes the manual workflow's sections, posting nothing, from the one
        /// document read. Mutations caught: ignoring the key (posts), or
        /// checking only on OBS.
        #[tokio::test]
        async fn the_opt_in_content_check_refuses_an_unfinished_server_copy() {
            let gitea = gitea_approving("abc").await;
            let teregen = teregen_expecting(0).await;
            let (mut session, _tmp) = gitea_session(HashCheck::Ok, &gitea.uri(), &teregen);
            session.config.report_approve_check = true;
            session.metadata_mut().base_mut().workflow = mtui_types::Workflow::Manual;

            let err = Approve
                .call(&mut session, &matches(&Approve, &[]))
                .await
                .unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m)
                    if m.starts_with("gitea approve failed: report document for SUSE:SLFO:1.2:5 \
                        still owes 2 errors under the manual workflow of the loaded template \
                        (set_workflow changes it): missing-section /testing/install, \
                        missing-section /testing/regression;")
                        && m.ends_with("(refusing to approve)")),
                "{err:?}"
            );
            assert_eq!(approvals(&gitea).await, 0);
            assert_eq!(
                document_reads(&teregen.received_requests().await.unwrap(), ID),
                1
            );
        }

        /// The same unfinished copy approves with the key off, as before it
        /// existed, and with it on under a workflow that owes nothing more.
        #[tokio::test]
        async fn the_content_check_is_off_by_default_and_follows_the_workflow() {
            for (on, workflow) in [
                (false, mtui_types::Workflow::Manual),
                (true, mtui_types::Workflow::Auto),
            ] {
                let gitea = gitea_approving("abc").await;
                let teregen = teregen_expecting(0).await;
                let (mut session, _tmp) = gitea_session(HashCheck::Ok, &gitea.uri(), &teregen);
                assert!(!mtui_config::Config::default().report_approve_check);
                session.config.report_approve_check = on;
                session.metadata_mut().base_mut().workflow = workflow;

                Approve
                    .call(&mut session, &matches(&Approve, &[]))
                    .await
                    .unwrap_or_else(|e| panic!("{on} {workflow}: {e:?}"));
                assert_eq!(approvals(&gitea).await, 1, "{on} {workflow}");
                assert_eq!(
                    document_reads(&teregen.received_requests().await.unwrap(), ID),
                    1,
                    "{on} {workflow}: one read of TeReGen's copy, as before the key"
                );
                assert_eq!(teregen.received_requests().await.unwrap().len(), 1);
            }
        }

        /// The line `--override` appends for the manual workflow's two
        /// missing sections.
        const OVERRIDDEN: &str = "approve --override by tester on <time>: approving over 2 \
                                  report_check errors (missing-section /testing/install, \
                                  missing-section /testing/regression): openQA covers it";

        /// `text` with each override line's time, which must be one, as
        /// `<time>`.
        fn untimed(text: &str) -> String {
            static TIME: LazyLock<regex::Regex> = LazyLock::new(|| {
                regex::Regex::new(r" on \w+day, \d\d\.\d\d\.\d{4} \d\d:\d\d UTC: ").unwrap()
            });
            TIME.replace_all(text, " on <time>: ").into_owned()
        }

        /// [`gitea_session`] keeping its display buffer, with `approve_check`
        /// on under the manual workflow, which the `PASSED` fixture fails.
        fn override_session(
            gitea: &MockServer,
            teregen: &MockServer,
        ) -> (Session, crate::commands::testkit::Buffer, tempfile::TempDir) {
            let (mut session, buf) = fixed_hash_session(HashCheck::Ok, &gitea.uri());
            session.config.gitea_url = gitea.uri();
            session.config.obs_api_url = teregen.uri();
            session.config.teregen_api_v2 = teregen.uri();
            session.config.report_approve_check = true;
            session.config.report_approve_override_mcp = true;
            session.is_repl = true;
            let tmp = set_bare_report_wd(&mut session);
            let base = session.metadata_mut().base_mut();
            base.workflow = mtui_types::Workflow::Manual;
            // The copy TeReGen serves, as a committed load holds it.
            let passed = decided_document_json(ID, "slfo", Some(Verdict::Passed), Some("ok"));
            base.document = Some(ReportDocument::from_str(&passed).unwrap());
            base.document_etag = Some("\"stored\"".to_owned());
            (session, buf, tmp)
        }

        /// TeReGen as it stores the document, starting from a copy under
        /// `"stored"`: a read serves the stored copy under its tag, and a PUT
        /// naming that tag stores what it sent, answered and then served
        /// under the next of its tags (`None`: no `ETag`).
        #[derive(Clone)]
        struct Storing(std::sync::Arc<std::sync::Mutex<StoredCopy>>);

        struct StoredCopy {
            body: Vec<u8>,
            etag: Option<&'static str>,
            tags: std::collections::VecDeque<Option<&'static str>>,
        }

        impl Storing {
            /// Writes answered under `"fresh"`, then `"fresh-2"`.
            fn new(body: &str) -> Self {
                Self::tagged(body, &[Some("\"fresh\""), Some("\"fresh-2\"")])
            }

            fn tagged(body: &str, tags: &[Option<&'static str>]) -> Self {
                Self(std::sync::Arc::new(std::sync::Mutex::new(StoredCopy {
                    body: body.as_bytes().to_vec(),
                    etag: Some("\"stored\""),
                    tags: tags.iter().copied().collect(),
                })))
            }

            /// Serves `id`'s document, expecting `puts` uploads of it.
            async fn mount(&self, server: &MockServer, id: &str, puts: u64) {
                let path = format!("/reports/{id}");
                Mock::given(method("GET"))
                    .and(wiremock::matchers::path(path.as_str()))
                    .respond_with(self.clone())
                    .mount(server)
                    .await;
                Mock::given(method("PUT"))
                    .and(wiremock::matchers::path(path.as_str()))
                    .respond_with(self.clone())
                    .expect(puts)
                    .mount(server)
                    .await;
            }
        }

        impl wiremock::Respond for Storing {
            fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
                let mut copy = self.0.lock().unwrap();
                let mut status = 200;
                if request.method == wiremock::http::Method::PUT {
                    let if_match = request.headers.get("if-match").map(|v| v.as_bytes());
                    if if_match != copy.etag.map(str::as_bytes) {
                        return ResponseTemplate::new(412);
                    }
                    copy.body = request.body.clone();
                    copy.etag = copy.tags.pop_front().expect("a tag for each write");
                    status = 202;
                }
                let answer = ResponseTemplate::new(status).set_body_bytes(copy.body.clone());
                match copy.etag {
                    Some(etag) => answer.insert_header("etag", etag),
                    None => answer,
                }
            }
        }

        /// [`teregen_expecting`] that stores what it is sent, so the read
        /// after an upload serves the uploaded copy under the tag it left.
        async fn teregen_storing(puts: u64) -> MockServer {
            let server = MockServer::start().await;
            mount_auth_success(&server).await;
            let passed = decided_document_json(ID, "slfo", Some(Verdict::Passed), Some("ok"));
            Storing::new(&passed).mount(&server, ID, puts).await;
            server
        }

        /// `--override` appends the reason and the errors it overrides to the
        /// top comment, commits it, then approves the copy the content check
        /// refuses. Mutations caught: not recording (no PUT), or keeping the
        /// content check on the post (refused).
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn an_override_records_the_reason_then_approves_an_unfinished_copy() {
            use mtui_types::report_document::Req;

            let gitea = gitea_approving("abc").await;
            let teregen = teregen_storing(1).await;
            let (mut session, buf, _tmp) = override_session(&gitea, &teregen);
            if let Some(doc) = session.metadata_mut().base_mut().document.as_mut() {
                doc.comment = Req(Some("tested on h1".to_owned()));
            }
            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));

            Approve
                .call(
                    &mut session,
                    &matches(&Approve, &["--override", "openQA covers it"]),
                )
                .await
                .unwrap();

            let put = document_put_body(&teregen, ID).await;
            assert_eq!(
                untimed(put["comment"].as_str().unwrap()),
                format!("tested on h1\n\n{OVERRIDDEN}")
            );
            assert_eq!(approvals(&gitea).await, 1);
            let out = untimed(&buf.contents());
            assert!(
                out.lines()
                    .any(|l| l == format!("approve_check override recorded: {OVERRIDDEN}")),
                "{out}"
            );
            teregen.verify().await;
        }

        /// The record failing approves nothing and leaves the loaded document
        /// as it was. Mutation caught: posting before, or despite, the record.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn an_override_that_cannot_be_recorded_approves_nothing() {
            use wiremock::matchers::path as wpath;

            let gitea = gitea_approving("abc").await;
            let teregen = MockServer::start().await;
            mount_auth_success(&teregen).await;
            Mock::given(method("GET"))
                .and(wpath(format!("/reports/{ID}")))
                .respond_with(with_verdict(Some(Verdict::Passed)))
                .mount(&teregen)
                .await;
            Mock::given(method("PUT"))
                .and(wpath(format!("/reports/{ID}")))
                .respond_with(ResponseTemplate::new(412))
                .expect(1)
                .mount(&teregen)
                .await;
            let (mut session, _buf, _tmp) = override_session(&gitea, &teregen);
            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));

            let err = Approve
                .call(
                    &mut session,
                    &matches(&Approve, &["--override", "openQA covers it"]),
                )
                .await
                .unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m)
                    if m.starts_with("failed to record the override on teregen, not approving: ")),
                "{err:?}"
            );
            assert_eq!(approvals(&gitea).await, 0);
            let base = session.metadata().base();
            assert_eq!(
                base.document.as_ref().unwrap().comment.0.as_deref(),
                Some("ok")
            );
            assert!(!base.document_dirty);
            teregen.verify().await;
        }

        /// A reviewer write TeReGen refuses approves nothing on Gitea, leaves
        /// the loaded document as it was and names the record. The stored
        /// write is the control that proves the same fixture can approve.
        /// Mutation caught: the record's failure swallowed, so the approval
        /// goes on.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_refused_reviewer_write_approves_nothing_on_gitea() {
            use wiremock::matchers::path as wpath;

            for stored in [true, false] {
                let gitea = gitea_approving("abc").await;
                let teregen = MockServer::start().await;
                mount_auth_success(&teregen).await;
                Mock::given(method("GET"))
                    .and(wpath(format!("/reports/{ID}")))
                    .respond_with(with_verdict(Some(Verdict::Passed)))
                    .mount(&teregen)
                    .await;
                let put = if stored {
                    put_ok(ID, "slfo")
                } else {
                    ResponseTemplate::new(412).set_body_json(serde_json::json!({}))
                };
                Mock::given(method("PUT"))
                    .and(wpath(format!("/reports/{ID}")))
                    .respond_with(put)
                    .expect(1)
                    .mount(&teregen)
                    .await;
                let dir = tempfile::tempdir().unwrap();
                let (mut session, _tmp) = gitea_session(HashCheck::Ok, &gitea.uri(), &teregen);
                let before = session.metadata().base().document.clone();

                let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
                let res = Approve
                    .call(&mut session, &matches(&Approve, &["-r", "alice"]))
                    .await;

                let base = session.metadata().base();
                if stored {
                    res.unwrap();
                    assert_eq!(base.reviewer, "alice");
                    assert_eq!(approvals(&gitea).await, 1);
                } else {
                    let err = res.unwrap_err();
                    assert!(
                        matches!(&err, CommandError::Other(m) if m.starts_with(
                            "failed to record reviewer on teregen, not approving: ")),
                        "{err:?}"
                    );
                    assert_eq!(base.reviewer, "");
                    assert_eq!(base.document, before);
                    assert!(!base.document_dirty);
                    assert_eq!(writes(&gitea.received_requests().await.unwrap()), 0);
                }
                teregen.verify().await;
            }
        }

        /// On OBS a reviewer that cannot be recorded approves nothing, whether
        /// TeReGen refuses the write or the report was loaded stale, which OBS
        /// has no live hash verdict to excuse. The stored write is the control.
        /// Mutations caught: the record's failure swallowed; the record always
        /// allowed to ignore a stale load, as on Gitea.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_reviewer_that_cannot_be_recorded_approves_nothing_on_obs() {
            use wiremock::matchers::path as wpath;

            // (case, stale load, the PUT's answer, what the record attempts)
            for (case, stale, put, puts) in [
                ("stored", false, put_ok(OBS_ID, "maintenance"), 1),
                (
                    "refused",
                    false,
                    ResponseTemplate::new(412).set_body_json(serde_json::json!({})),
                    1,
                ),
                ("stale", true, put_ok(OBS_ID, "maintenance"), 0),
            ] {
                let server = MockServer::start().await;
                mount_auth_success(&server).await;
                let passed =
                    decided_document_json(OBS_ID, "maintenance", Some(Verdict::Passed), Some("ok"));
                Mock::given(method("GET"))
                    .and(wpath(format!("/reports/{OBS_ID}")))
                    .respond_with(stored(&passed))
                    .mount(&server)
                    .await;
                Mock::given(method("PUT"))
                    .and(wpath(format!("/reports/{OBS_ID}")))
                    .respond_with(put)
                    .mount(&server)
                    .await;
                Mock::given(method("GET"))
                    .and(wpath("/request/1"))
                    .respond_with(ResponseTemplate::new(200).set_body_string(
                        "<request id='1'><state name='review'/>\
                         <review state='accepted' by_group='qam-sle'>\
                         <history who='alice' when='2020-01-01T00:00:00'>\
                         <description>Review got accepted</description></history></review>\
                         <review state='new' by_user='alice'/></request>",
                    ))
                    .mount(&server)
                    .await;
                Mock::given(method("POST"))
                    .and(wpath("/request/1"))
                    .respond_with(ResponseTemplate::new(200).set_body_string("<status code='ok'/>"))
                    .mount(&server)
                    .await;
                let (mut session, _buf) = session_with_hosts(OBS_ID, &["h1"], "ok");
                session.config.obs_api_url = server.uri();
                session.config.teregen_api_v2 = server.uri();
                let _tmp = set_bare_report_wd(&mut session);
                let base = session.metadata_mut().base_mut();
                base.document = Some(ReportDocument::from_str(&passed).unwrap());
                base.document_etag = Some("\"stored\"".to_owned());
                if stale {
                    base.stale_hash_warning =
                        Some("template hash mismatch (stale checkout)".to_owned());
                }
                let dir = tempfile::tempdir().unwrap();

                let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &server));
                let res = Approve
                    .call(&mut session, &matches(&Approve, &["-r", "alice"]))
                    .await;

                let requests = server.received_requests().await.unwrap();
                let sent = |verb: &str, at: &str| {
                    requests
                        .iter()
                        .filter(|r| r.method.as_str() == verb && r.url.path() == at)
                        .count()
                };
                assert_eq!(sent("PUT", &format!("/reports/{OBS_ID}")), puts, "{case}");
                let accepts = sent("POST", "/request/1");
                let base = session.metadata().base();
                match case {
                    "stored" => {
                        res.unwrap();
                        assert_eq!(base.reviewer, "alice");
                        assert_eq!(accepts, 1);
                    }
                    _ => {
                        let err = res.unwrap_err();
                        let wants = if stale {
                            "template hash mismatch (stale checkout); pass --allow-stale"
                        } else {
                            "failed to record reviewer on teregen, not approving: "
                        };
                        assert!(
                            matches!(&err, CommandError::Other(m) if m.contains(wants)),
                            "{case}: {err:?}"
                        );
                        assert_eq!(base.reviewer, "", "{case}");
                        assert_eq!(accepts, 0, "{case}");
                    }
                }
            }
        }

        /// `--override` alone does not commit a dirty report, as `-r` does by
        /// recording and uploading it: the report is refused before any
        /// request, and the committed report is the control. Mutation caught:
        /// the committed-report check skipped once an override is given, which
        /// records onto the unsent edits.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn an_override_does_not_commit_a_dirty_report() {
            for dirty in [true, false] {
                let gitea = gitea_approving("abc").await;
                let teregen = teregen_storing(u64::from(!dirty)).await;
                let (mut session, _buf, _tmp) = override_session(&gitea, &teregen);
                session.metadata_mut().base_mut().document_dirty = dirty;
                let dir = tempfile::tempdir().unwrap();

                let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
                let res = Approve
                    .call(
                        &mut session,
                        &matches(&Approve, &["--override", "openQA covers it"]),
                    )
                    .await;

                if dirty {
                    let err = res.unwrap_err();
                    assert!(
                        matches!(&err, CommandError::Other(m)
                            if m.contains("has document edits not yet committed")
                                && m.contains("approve reads the server's copy")),
                        "{err:?}"
                    );
                    assert!(gitea.received_requests().await.unwrap().is_empty());
                    assert!(teregen.received_requests().await.unwrap().is_empty());
                    assert!(session.metadata().base().document_dirty);
                } else {
                    res.unwrap();
                    assert_eq!(approvals(&gitea).await, 1);
                }
                teregen.verify().await;
            }
        }

        /// `--override` is refused before any request with `approve_check`
        /// off, with a blank reason, and on a Product Increment, whose
        /// approval reads no report document. Mutation caught: dropping any
        /// of the three guards (the call goes on to read or approve).
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn an_override_with_nothing_to_override_is_refused_before_any_request() {
            for (check, reason, wants) in [
                (false, "openQA covers it", "[report] approve_check is off"),
                (true, "  ", "--override needs a reason"),
            ] {
                let gitea = gitea_approving("abc").await;
                let teregen = teregen_expecting(0).await;
                let (mut session, _buf, _tmp) = override_session(&gitea, &teregen);
                session.config.report_approve_check = check;
                let dir = tempfile::tempdir().unwrap();
                let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));

                let err = Approve
                    .call(&mut session, &matches(&Approve, &["--override", reason]))
                    .await
                    .unwrap_err();

                assert!(
                    matches!(&err, CommandError::Other(m) if m.contains(wants)),
                    "{wants}: {err:?}"
                );
                assert_eq!(gitea.received_requests().await.unwrap().len(), 0);
                assert_eq!(teregen.received_requests().await.unwrap().len(), 0);
            }

            let (mut session, _buf) = session_with_hosts("SUSE:PI:1.1:70000", &["h1"], "ok");
            session.config.report_approve_check = true;
            session.config.report_approve_override_mcp = true;
            session.config.obs_api_url = "http://127.0.0.1:1".to_owned();
            let err = Approve
                .call(
                    &mut session,
                    &matches(&Approve, &["--override", "the suite is flaky"]),
                )
                .await
                .unwrap_err();
            assert!(
                matches!(&err, CommandError::Other(m)
                    if m.contains("a Product Increment's approval reads no report document")),
                "{err:?}"
            );
        }

        /// An MCP session (`is_repl` false) may override only with
        /// `[report] approve_override_mcp` on; the REPL needs no key. A refusal
        /// names the key and sends nothing. Mutations caught: dropping the
        /// gate (MCP approves with the key off), or gating the REPL too.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn an_mcp_override_needs_the_operator_opt_in() {
            for (repl, key, approves) in [
                (false, false, false),
                (false, true, true),
                (true, false, true),
                (true, true, true),
            ] {
                let gitea = gitea_approving("abc").await;
                let teregen = teregen_storing(u64::from(approves)).await;
                let (mut session, _buf, _tmp) = override_session(&gitea, &teregen);
                session.is_repl = repl;
                session.config.report_approve_override_mcp = key;
                let dir = tempfile::tempdir().unwrap();
                let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));

                let result = Approve
                    .call(
                        &mut session,
                        &matches(&Approve, &["--override", "the suite is flaky"]),
                    )
                    .await;

                if approves {
                    assert!(result.is_ok(), "repl {repl} key {key}: {result:?}");
                    assert_eq!(approvals(&gitea).await, 1, "repl {repl} key {key}");
                } else {
                    assert!(
                        matches!(&result, Err(CommandError::Other(m)) if m
                            == "--override from an MCP session needs [report] \
                                approve_override_mcp = true in the operator's \
                                configuration; not approving"),
                        "{result:?}"
                    );
                    assert_eq!(gitea.received_requests().await.unwrap().len(), 0);
                    assert_eq!(teregen.received_requests().await.unwrap().len(), 0);
                }
                teregen.verify().await;
            }
        }

        /// A reason holding a log reference's opening is refused before any
        /// request, naming `--override`, not the `comment` field it would
        /// land in. Mutation caught: dropping the check (the upload refuses
        /// later, after the verdict read, with the field's wording).
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_reason_holding_a_log_reference_is_refused_before_any_request() {
            let gitea = gitea_approving("abc").await;
            let teregen = teregen_expecting(0).await;
            let (mut session, _buf, _tmp) = override_session(&gitea, &teregen);
            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));

            let err = Approve
                .call(
                    &mut session,
                    &matches(&Approve, &["--override", "see {{log:h1:2}}"]),
                )
                .await
                .unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m) if m
                    == "--override's reason holds `{{log:`, which the report would take for a \
                        log reference; reword it; not approving"),
                "{err:?}"
            );
            let err = Approve
                .call(
                    &mut session,
                    &matches(&Approve, &["--override", "see {{file:h1:/t.sh}}"]),
                )
                .await
                .unwrap_err();
            assert!(
                matches!(&err, CommandError::Other(m) if m.starts_with(
                    "--override's reason holds `{{file:`")),
                "{err:?}"
            );
            assert_eq!(gitea.received_requests().await.unwrap().len(), 0);
            assert_eq!(teregen.received_requests().await.unwrap().len(), 0);
        }

        /// A reason needs ten non-space characters and may hold 500; outside
        /// that it is refused before any request, and inside it is recorded
        /// whole. Mutations caught: dropping either bound, an off-by-one at
        /// either, counting the spaces, or cutting the reason.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_reason_is_refused_outside_ten_to_five_hundred_characters() {
            let long = "x".repeat(REASON_LIMIT);
            let too_long = "x".repeat(REASON_LIMIT + 1);
            for (reason, refusal) in [
                (
                    "a b c d e f g h i",
                    Some(
                        "--override needs a reason of at least 10 non-space characters; not \
                         approving",
                    ),
                ),
                ("a b c d e f g h i j", None),
                (long.as_str(), None),
                (
                    too_long.as_str(),
                    Some(
                        "--override's reason is 501 characters, over the 500 allowed; shorten \
                         it; not approving",
                    ),
                ),
            ] {
                let gitea = gitea_approving("abc").await;
                let teregen = teregen_storing(u64::from(refusal.is_none())).await;
                let (mut session, _buf, _tmp) = override_session(&gitea, &teregen);
                let dir = tempfile::tempdir().unwrap();
                let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));

                let result = Approve
                    .call(&mut session, &matches(&Approve, &["--override", reason]))
                    .await;

                match refusal {
                    Some(refusal) => {
                        assert!(
                            matches!(&result, Err(CommandError::Other(m)) if m == refusal),
                            "{result:?}"
                        );
                        assert_eq!(gitea.received_requests().await.unwrap().len(), 0);
                        assert_eq!(teregen.received_requests().await.unwrap().len(), 0);
                    }
                    None => {
                        assert!(result.is_ok(), "{reason}: {result:?}");
                        let put = document_put_body(&teregen, ID).await;
                        let comment = put["comment"].as_str().unwrap();
                        assert!(comment.ends_with(&format!("): {reason}")), "{comment}");
                        assert_eq!(approvals(&gitea).await, 1);
                    }
                }
                teregen.verify().await;
            }
        }

        /// An MCP session's override says so: the line reads `via mcp by`.
        /// Mutation caught: recording it as the REPL's.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn an_mcp_override_is_recorded_as_via_mcp() {
            let gitea = gitea_approving("abc").await;
            let teregen = teregen_storing(1).await;
            let (mut session, buf, _tmp) = override_session(&gitea, &teregen);
            session.is_repl = false;
            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));

            Approve
                .call(
                    &mut session,
                    &matches(&Approve, &["--override", "openQA covers it"]),
                )
                .await
                .unwrap();

            let via_mcp = OVERRIDDEN.replace("--override by", "--override via mcp by");
            let put = document_put_body(&teregen, ID).await;
            assert_eq!(
                untimed(put["comment"].as_str().unwrap()),
                format!("ok\n\n{via_mcp}")
            );
            assert!(
                untimed(&buf.contents())
                    .lines()
                    .any(|l| l == format!("approve_check override recorded: {via_mcp}")),
                "{}",
                buf.contents()
            );
            teregen.verify().await;
        }

        /// The override line a REPL run by `tester` recorded at 1 700 000 000.
        const STORED_OVERRIDE: &str = "approve --override by tester on Tuesday, 14.11.2023 \
                                       22:13 UTC: approving over 2 report_check errors \
                                       (missing-section /testing/install, missing-section \
                                       /testing/regression): openQA covers it";

        /// [`override_session`] whose loaded comment, like TeReGen's stored
        /// copy, already holds [`STORED_OVERRIDE`], against a TeReGen that
        /// answers a read conditional on the loaded etag with `conditional`
        /// and expects `puts` document uploads.
        async fn rerun_session(
            gitea: &MockServer,
            conditional: ResponseTemplate,
            puts: u64,
        ) -> (
            MockServer,
            Session,
            crate::commands::testkit::Buffer,
            tempfile::TempDir,
        ) {
            use wiremock::matchers::{header, path as wpath};

            let teregen = MockServer::start().await;
            mount_auth_success(&teregen).await;
            Mock::given(method("GET"))
                .and(wpath(format!("/reports/{ID}")))
                .and(header("if-none-match", "\"stored\""))
                .respond_with(conditional)
                .with_priority(1)
                .mount(&teregen)
                .await;
            let mut copy: serde_json::Value = serde_json::from_str(&decided_document_json(
                ID,
                "slfo",
                Some(Verdict::Passed),
                Some("ok"),
            ))
            .unwrap();
            copy["comment"] = format!("ok\n\n{STORED_OVERRIDE}").into();
            let copy = copy.to_string();
            Storing::new(&copy).mount(&teregen, ID, puts).await;
            let (mut session, buf, tmp) = override_session(gitea, &teregen);
            session.metadata_mut().base_mut().document =
                Some(ReportDocument::from_str(&copy).unwrap());
            (teregen, session, buf, tmp)
        }

        /// A re-run whose override TeReGen's unchanged copy already holds
        /// uploads nothing and prints the stored paragraph, with its own
        /// time, then approves. Mutations caught: uploading anyway, or
        /// printing the new line as recorded.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_rerun_prints_the_stored_override_and_uploads_nothing() {
            let gitea = gitea_approving("abc").await;
            let (teregen, mut session, buf, _tmp) =
                rerun_session(&gitea, ResponseTemplate::new(304), 0).await;
            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));

            Approve
                .call(
                    &mut session,
                    &matches(&Approve, &["--override", "openQA covers it"]),
                )
                .await
                .unwrap();

            let out = buf.contents();
            assert!(
                out.lines()
                    .any(|l| l
                        == format!("approve_check override already recorded: {STORED_OVERRIDE}")),
                "{out}"
            );
            assert!(!out.contains("override recorded:"), "{out}");
            assert_eq!(approvals(&gitea).await, 1);
            teregen.verify().await;
        }

        /// Preparation tells an approval with the check off from one a stored
        /// override covers, and an override that records nothing keeps the
        /// check. A recorded override carries the revision it was recorded
        /// on: the tag its write left, not the loaded one; after a reviewer,
        /// the second write's; the tag a `304` confirmed; and none when that
        /// tag is missing or weak. Mutations caught: the loaded, the
        /// reviewer's or no tag taken, or a weak one kept.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn preparation_names_the_effective_content_policy() {
            use ApprovalContentPolicy::{Disabled, OverrideRecorded, Required};
            use mtui_types::Workflow::{Auto, Manual};

            async fn prepare(
                session: &mut Session,
                reviewer: Option<&str>,
                reason: Option<&str>,
            ) -> ApprovalContentPolicy {
                let rrid = require_update(session).unwrap();
                let reviewer =
                    reviewer.map(|r| prepare_reviewer(session, r, ReviewAction::Approve).unwrap());
                let override_ = reason.map(|r| prepare_override(session, &rrid, r).unwrap());
                prepare_approval_report(session, &rrid, reviewer, override_, true)
                    .await
                    .unwrap()
            }
            let tag = StrongEtag::parse;

            let gitea = MockServer::start().await;
            let dir = tempfile::tempdir().unwrap();
            let fresh = [Some("\"fresh\""), Some("\"fresh-2\"")];
            let reason = Some("openQA covers it");
            for (check_on, workflow, reviewer, reason, tags, puts, want) in [
                (false, Manual, None, None, &fresh[..], 0, Disabled),
                (true, Manual, None, None, &fresh, 0, Required(Manual)),
                (
                    true,
                    Auto,
                    None,
                    Some("the suite is flaky"),
                    &fresh,
                    0,
                    Required(Auto),
                ),
                (
                    true,
                    Manual,
                    None,
                    reason,
                    &fresh,
                    1,
                    OverrideRecorded(tag("\"fresh\"")),
                ),
                (
                    true,
                    Manual,
                    Some("alice"),
                    reason,
                    &fresh,
                    2,
                    OverrideRecorded(tag("\"fresh-2\"")),
                ),
                (
                    true,
                    Manual,
                    None,
                    reason,
                    &[None],
                    1,
                    OverrideRecorded(None),
                ),
                (
                    true,
                    Manual,
                    None,
                    reason,
                    &[Some("W/\"fresh\"")],
                    1,
                    OverrideRecorded(None),
                ),
            ] {
                let teregen = MockServer::start().await;
                mount_auth_success(&teregen).await;
                let passed = decided_document_json(ID, "slfo", Some(Verdict::Passed), Some("ok"));
                Storing::tagged(&passed, tags)
                    .mount(&teregen, ID, puts)
                    .await;
                let (mut session, _buf, _tmp) = override_session(&gitea, &teregen);
                session.config.report_approve_check = check_on;
                session.metadata_mut().base_mut().workflow = workflow;
                let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
                let got = prepare(&mut session, reviewer, reason).await;
                assert_eq!(got, want, "{reviewer:?} {tags:?}");
                teregen.verify().await;
            }

            let (teregen, mut session, _buf, _tmp) =
                rerun_session(&gitea, ResponseTemplate::new(304), 0).await;
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
            let reused = prepare(&mut session, None, reason).await;
            assert_eq!(reused, OverrideRecorded(tag("\"stored\"")));
            teregen.verify().await;
        }

        /// When TeReGen's copy may have changed since it was loaded, the
        /// re-run uploads the unchanged comment, conditional on the loaded
        /// etag, and still prints the stored paragraph. Mutations caught:
        /// skipping the upload on a changed copy, appending a second line,
        /// or printing the new line as recorded.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_rerun_against_a_changed_copy_uploads_it_unchanged() {
            let gitea = gitea_approving("abc").await;
            let (teregen, mut session, buf, _tmp) =
                rerun_session(&gitea, with_verdict(Some(Verdict::Passed)), 1).await;
            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));

            Approve
                .call(
                    &mut session,
                    &matches(&Approve, &["--override", "openQA covers it"]),
                )
                .await
                .unwrap();

            let put = document_put_body(&teregen, ID).await;
            assert_eq!(
                put["comment"].as_str(),
                Some(format!("ok\n\n{STORED_OVERRIDE}").as_str())
            );
            let out = buf.contents();
            assert!(
                out.lines()
                    .any(|l| l
                        == format!("approve_check override already recorded: {STORED_OVERRIDE}")),
                "{out}"
            );
            assert!(!out.contains("override recorded:"), "{out}");
            assert_eq!(approvals(&gitea).await, 1);
            teregen.verify().await;
        }

        /// A run whose artifact upload failed stored the override; the
        /// re-run, though TeReGen still holds the loaded copy, uploads it and
        /// the artifact again and approves only once the artifact is stored.
        /// Mutation caught: taking the unchanged-copy shortcut with
        /// artifacts to upload (approves without retrying the artifact).
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_rerun_after_a_failed_artifact_retries_it_before_approving() {
            use wiremock::matchers::{header, path as wpath};

            let gitea = gitea_approving("abc").await;
            let teregen = MockServer::start().await;
            mount_auth_success(&teregen).await;
            Mock::given(method("GET"))
                .and(wpath(format!("/reports/{ID}")))
                .and(header("if-none-match", "\"fresh\""))
                .respond_with(ResponseTemplate::new(304))
                .with_priority(1)
                .mount(&teregen)
                .await;
            let passed = decided_document_json(ID, "slfo", Some(Verdict::Passed), Some("ok"));
            Storing::new(&passed).mount(&teregen, ID, 2).await;
            let artifact = format!("/reports/{ID}/artifacts/h1.log");
            Mock::given(method("PUT"))
                .and(wpath(artifact.as_str()))
                .respond_with(ResponseTemplate::new(500))
                .up_to_n_times(1)
                .with_priority(1)
                .mount(&teregen)
                .await;
            Mock::given(method("PUT"))
                .and(wpath(artifact.as_str()))
                .respond_with(ResponseTemplate::new(201))
                .mount(&teregen)
                .await;
            let (mut session, buf, tmp) = override_session(&gitea, &teregen);
            std::fs::create_dir_all(tmp.path().join("install_logs")).unwrap();
            std::fs::write(tmp.path().join("install_logs/h1.log"), b"log").unwrap();
            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
            let args = matches(&Approve, &["--override", "openQA covers it"]);

            let err = Approve.call(&mut session, &args).await.unwrap_err();
            assert!(
                matches!(&err, CommandError::Other(m)
                    if m.starts_with("1 artifact upload(s) failed, not approving")),
                "{err:?}"
            );
            assert_eq!(approvals(&gitea).await, 0);

            Approve.call(&mut session, &args).await.unwrap();

            let requests = teregen.received_requests().await.unwrap();
            let artifact_puts = requests
                .iter()
                .filter(|r| r.method.as_str() == "PUT" && r.url.path() == artifact)
                .count();
            assert_eq!(artifact_puts, 2);
            assert_eq!(approvals(&gitea).await, 1);
            let recorded = untimed(&buf.contents())
                .lines()
                .filter(|l| l.starts_with("approve_check override "))
                .map(str::to_owned)
                .collect::<Vec<_>>();
            assert_eq!(
                recorded,
                [format!(
                    "approve_check override already recorded: {OVERRIDDEN}"
                )]
            );
            teregen.verify().await;
        }

        /// A cancel during the re-read of a copy that changed stops before
        /// the upload: nothing is uploaded or posted. Mutation caught:
        /// dropping the cancel check after the re-read.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_cancel_during_the_override_reread_uploads_and_posts_nothing() {
            use mtui_types::report_document::Req;
            use wiremock::matchers::{header, path as wpath};

            let gitea = gitea_approving("abc").await;
            let teregen = MockServer::start().await;
            mount_auth_success(&teregen).await;
            let (mut session, _buf, _tmp) = override_session(&gitea, &teregen);
            if let Some(doc) = session.metadata_mut().base_mut().document.as_mut() {
                doc.comment = Req(Some(format!("ok\n\n{STORED_OVERRIDE}")));
            }
            Mock::given(method("GET"))
                .and(wpath(format!("/reports/{ID}")))
                .and(header("if-none-match", "\"stored\""))
                .respond_with(CancelWhileReading(
                    session.cancel_token(),
                    with_verdict(Some(Verdict::Passed)),
                ))
                .expect(1)
                .with_priority(1)
                .mount(&teregen)
                .await;
            mount_report(&teregen, ID, "slfo", 0, with_verdict(Some(Verdict::Passed))).await;
            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));

            let err = Approve
                .call(
                    &mut session,
                    &matches(&Approve, &["--override", "openQA covers it"]),
                )
                .await
                .unwrap_err();

            assert!(matches!(&err, CommandError::Cancelled(_)), "{err:?}");
            assert_eq!(approvals(&gitea).await, 0);
            teregen.verify().await;
        }

        /// Errors that appear between the override's read and the post's
        /// are refused: the first read owes nothing, so nothing is recorded,
        /// and the post's own read owes the manual sections. Mutation caught:
        /// posting without the content check once nothing was recorded.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn errors_appearing_after_the_override_read_refuse_the_approval() {
            use wiremock::matchers::path as wpath;

            let gitea = gitea_approving("abc").await;
            let teregen = MockServer::start().await;
            mount_auth_success(&teregen).await;
            let mut clean: serde_json::Value =
                serde_json::from_str(&warnings_only(ID, "slfo")).unwrap();
            clean["testing"]["regression"] =
                serde_json::json!({"verdict": "PASSED", "comment": "ran the suite"});
            Mock::given(method("GET"))
                .and(wpath(format!("/reports/{ID}")))
                .respond_with(stored(&clean.to_string()))
                .up_to_n_times(1)
                .with_priority(1)
                .mount(&teregen)
                .await;
            mount_report(&teregen, ID, "slfo", 0, with_verdict(Some(Verdict::Passed))).await;
            let (mut session, buf, _tmp) = override_session(&gitea, &teregen);
            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));

            let err = Approve
                .call(
                    &mut session,
                    &matches(&Approve, &["--override", "openQA covers it"]),
                )
                .await
                .unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m)
                    if m.contains("still owes 2 errors") && m.ends_with("(refusing to approve)")),
                "{err:?}"
            );
            assert!(
                buf.contents().lines().any(|l| l
                    == "note: TeReGen's copy owes no report_check error; the override was \
                        not recorded"),
                "{}",
                buf.contents()
            );
            assert_eq!(approvals(&gitea).await, 0);
            assert_eq!(
                document_reads(&teregen.received_requests().await.unwrap(), ID),
                2
            );
            teregen.verify().await;
        }

        /// A post that fails after the override was recorded is an error, and
        /// the line stays both on TeReGen and in the loaded document, which
        /// is left committed. Mutations caught: swallowing the failed post,
        /// or rolling the record back on it.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_post_that_fails_after_the_record_leaves_the_line() {
            let gitea = MockServer::start().await;
            gitea_approving_mounts(&gitea, "abc", 500).await;
            // Stores what it is sent, so the loaded copy is the uploaded one.
            let teregen = teregen_storing(1).await;
            let (mut session, _buf, _tmp) = override_session(&gitea, &teregen);
            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));

            let err = Approve
                .call(
                    &mut session,
                    &matches(&Approve, &["--override", "openQA covers it"]),
                )
                .await
                .unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m) if m.starts_with("gitea approve failed: ")),
                "{err:?}"
            );
            assert_eq!(approvals(&gitea).await, 1);
            let put = document_put_body(&teregen, ID).await;
            assert_eq!(
                untimed(put["comment"].as_str().unwrap()),
                format!("ok\n\n{OVERRIDDEN}")
            );
            let base = session.metadata().base();
            assert_eq!(
                untimed(
                    base.document
                        .as_ref()
                        .unwrap()
                        .comment
                        .0
                        .as_deref()
                        .unwrap()
                ),
                format!("ok\n\n{OVERRIDDEN}")
            );
            assert!(!base.document_dirty);
            teregen.verify().await;
        }

        /// `--reviewer` with `--override` uploads twice, each PUT pinned to
        /// the etag the one before it left: the loaded copy's, then the
        /// reviewer upload's. Both records land, then the approval posts on
        /// the revision the second left. Mutations caught: an unconditional
        /// PUT (no `If-Match`), reusing the loaded etag for the second PUT,
        /// dropping either record, or binding the approval to the first.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_reviewer_and_an_override_are_both_recorded_on_pinned_etags() {
            let gitea = gitea_approving("abc").await;
            let teregen = teregen_storing(2).await;
            let (mut session, _buf, _tmp) = override_session(&gitea, &teregen);
            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));

            Approve
                .call(
                    &mut session,
                    &matches(
                        &Approve,
                        &["--reviewer", "alice", "--override", "the suite is flaky"],
                    ),
                )
                .await
                .unwrap();

            let path = format!("/reports/{ID}");
            let puts: Vec<_> = teregen
                .received_requests()
                .await
                .unwrap()
                .into_iter()
                .filter(|r| r.method.as_str() == "PUT" && r.url.path() == path)
                .collect();
            let if_match: Vec<Option<&str>> = puts
                .iter()
                .map(|r| r.headers.get("if-match").and_then(|v| v.to_str().ok()))
                .collect();
            assert_eq!(if_match, [Some("\"stored\""), Some("\"fresh\"")]);
            let first: serde_json::Value = serde_json::from_slice(&puts[0].body).unwrap();
            assert_eq!(
                first.pointer("/people/reviewer/name"),
                Some(&"alice".into())
            );
            let second: serde_json::Value = serde_json::from_slice(&puts[1].body).unwrap();
            let comment = untimed(second["comment"].as_str().unwrap());
            assert!(
                comment.split("\n\n").last().is_some_and(|p| p
                    .starts_with("approve --override by tester on <time>: ")
                    && p.ends_with("): the suite is flaky")),
                "{comment}"
            );
            assert_eq!(approvals(&gitea).await, 1);
            teregen.verify().await;
        }

        /// A copy that owes no error, or that the gate refuses for another
        /// reason, records nothing: the post's own gate decides. Mutations
        /// caught: recording an override that overrode nothing, or letting it
        /// through a wrong verdict.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn an_override_records_nothing_unless_the_content_check_refuses() {
            let gitea = gitea_approving("abc").await;
            let teregen = teregen_expecting(0).await;
            let (mut session, buf, _tmp) = override_session(&gitea, &teregen);
            session.metadata_mut().base_mut().workflow = mtui_types::Workflow::Auto;
            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
            Approve
                .call(
                    &mut session,
                    &matches(&Approve, &["--override", "the suite is flaky"]),
                )
                .await
                .unwrap();
            assert_eq!(approvals(&gitea).await, 1);
            assert!(
                buf.contents().lines().any(|l| l
                    == "note: TeReGen's copy owes no report_check error; the override was \
                        not recorded"),
                "{}",
                buf.contents()
            );
            teregen.verify().await;

            let gitea = gitea_approving("abc").await;
            let teregen = teregen_answering(ID, "slfo", 0, with_verdict(None)).await;
            let (mut session, _buf, _tmp) = override_session(&gitea, &teregen);
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
            let err = Approve
                .call(
                    &mut session,
                    &matches(&Approve, &["--override", "the suite is flaky"]),
                )
                .await
                .unwrap_err();
            assert!(
                matches!(&err, CommandError::Other(m) if m.contains("has verdict null, not PASSED")),
                "{err:?}"
            );
            assert_eq!(approvals(&gitea).await, 0);
            teregen.verify().await;
        }

        /// A cancel during the read the override decides on records and
        /// posts nothing. Mutation caught: dropping the cancel check.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_cancel_during_the_override_read_records_and_posts_nothing() {
            let gitea = gitea_approving("abc").await;
            // The token exists only once the session does; the URLs move below.
            let placeholder = MockServer::start().await;
            let (mut session, _buf, _tmp) = override_session(&gitea, &placeholder);
            let teregen = teregen_answering(
                ID,
                "slfo",
                0,
                CancelWhileReading(session.cancel_token(), with_verdict(Some(Verdict::Passed))),
            )
            .await;
            session.config.obs_api_url = teregen.uri();
            session.config.teregen_api_v2 = teregen.uri();
            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));

            let err = Approve
                .call(
                    &mut session,
                    &matches(&Approve, &["--override", "the suite is flaky"]),
                )
                .await
                .unwrap_err();

            assert!(matches!(&err, CommandError::Cancelled(_)), "{err:?}");
            assert_eq!(approvals(&gitea).await, 0);
            teregen.verify().await;
        }

        /// One server playing OBS and TeReGen for an OBS override: `alice` is
        /// assigned, the copy is `PASSED` but owes the manual sections, the
        /// document PUT answers `put` and the accept is expected `accepts`
        /// times. The session is wired to it.
        async fn obs_override(
            put: impl wiremock::Respond + 'static,
            accepts: u64,
        ) -> (MockServer, Session, tempfile::TempDir) {
            use wiremock::matchers::path as wpath;

            let server = MockServer::start().await;
            mount_auth_success(&server).await;
            let passed =
                decided_document_json(OBS_ID, "maintenance", Some(Verdict::Passed), Some("ok"));
            Mock::given(method("GET"))
                .and(wpath(format!("/reports/{OBS_ID}")))
                .respond_with(stored(&passed))
                .mount(&server)
                .await;
            Mock::given(method("PUT"))
                .and(wpath(format!("/reports/{OBS_ID}")))
                .respond_with(put)
                .expect(1)
                .mount(&server)
                .await;
            let (session, tmp) = obs_world(&server, accepts).await;
            (server, session, tmp)
        }

        /// The OBS half of `server`, `alice` assigned and the accept expected
        /// `accepts` times, and a session on it holding the `PASSED` copy
        /// under `"stored"`.
        async fn obs_world(server: &MockServer, accepts: u64) -> (Session, tempfile::TempDir) {
            use wiremock::matchers::path as wpath;

            let passed =
                decided_document_json(OBS_ID, "maintenance", Some(Verdict::Passed), Some("ok"));
            Mock::given(method("GET"))
                .and(wpath("/request/1"))
                .respond_with(ResponseTemplate::new(200).set_body_string(
                    "<request id='1'><state name='review'/>\
                     <review state='accepted' by_group='qam-sle'>\
                     <history who='alice' when='2020-01-01T00:00:00'>\
                     <description>Review got accepted</description></history></review>\
                     <review state='new' by_user='alice'/></request>",
                ))
                .mount(server)
                .await;
            Mock::given(method("POST"))
                .and(wpath("/request/1"))
                .respond_with(ResponseTemplate::new(200).set_body_string("<status code='ok'/>"))
                .expect(accepts)
                .mount(server)
                .await;
            let (mut session, _buf) = session_with_hosts(OBS_ID, &["h1"], "ok");
            session.config.obs_api_url = server.uri();
            session.config.teregen_api_v2 = server.uri();
            session.config.report_approve_check = true;
            session.config.report_approve_override_mcp = true;
            session.config.session_user = "tester".to_owned();
            session.is_repl = true;
            let tmp = set_bare_report_wd(&mut session);
            let base = session.metadata_mut().base_mut();
            base.workflow = mtui_types::Workflow::Manual;
            base.document = Some(ReportDocument::from_str(&passed).unwrap());
            base.document_etag = Some("\"stored\"".to_owned());
            (session, tmp)
        }

        const OBS_ID: &str = "SUSE:Maintenance:1:1";

        /// The document PUT's success answer.
        fn put_ok(id: &str, kind: &str) -> ResponseTemplate {
            ResponseTemplate::new(202)
                .set_body_string(document_json(id, kind))
                .insert_header("etag", "\"fresh\"")
        }

        /// On OBS too the override is committed, then the review accepted.
        /// Mutation caught: OBS keeping the content check (refused).
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn an_obs_override_records_the_reason_then_accepts_the_review() {
            let passed =
                decided_document_json(OBS_ID, "maintenance", Some(Verdict::Passed), Some("ok"));
            let teregen = Storing::new(&passed);
            let (server, mut session, _tmp) = obs_override(teregen.clone(), 1).await;
            // Reads serve what the PUT stored, not the helper's fixed copy.
            Mock::given(method("GET"))
                .and(wiremock::matchers::path(format!("/reports/{OBS_ID}")))
                .respond_with(teregen)
                .with_priority(1)
                .mount(&server)
                .await;
            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &server));

            Approve
                .call(
                    &mut session,
                    &matches(&Approve, &["--override", "openQA covers it"]),
                )
                .await
                .unwrap();

            let put = document_put_body(&server, OBS_ID).await;
            assert_eq!(
                untimed(put["comment"].as_str().unwrap()),
                format!("ok\n\n{OVERRIDDEN}")
            );
            server.verify().await;
        }

        /// What a cancel between the override's record and the post says.
        const CANCELLED_AFTER_RECORD: &str = "approve stopped after recording the override: \
                                              the reason is stored on teregen, but no \
                                              approval was posted";

        /// A cancel arriving while the override is uploaded posts nothing on
        /// OBS, and says the reason is stored. Mutation caught: dropping the
        /// cancel check between the record and the post (OBS accepts).
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_cancel_during_an_obs_override_upload_posts_nothing() {
            let token = tokio_util::sync::CancellationToken::new();
            let (server, mut session, _tmp) = obs_override(
                CancelWhileReading(token.clone(), put_ok(OBS_ID, "maintenance")),
                0,
            )
            .await;
            session.set_cancel_token(token);
            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &server));

            let err = Approve
                .call(
                    &mut session,
                    &matches(&Approve, &["--override", "the suite is flaky"]),
                )
                .await
                .unwrap_err();

            assert!(
                matches!(&err, CommandError::Cancelled(m) if m == CANCELLED_AFTER_RECORD),
                "{err:?}"
            );
            server.verify().await;
        }

        /// [`obs_override`] over a TeReGen that stores what it is sent,
        /// expecting `puts` uploads.
        async fn obs_storing(puts: u64, accepts: u64) -> (MockServer, Session, tempfile::TempDir) {
            let server = MockServer::start().await;
            mount_auth_success(&server).await;
            let passed =
                decided_document_json(OBS_ID, "maintenance", Some(Verdict::Passed), Some("ok"));
            Storing::new(&passed).mount(&server, OBS_ID, puts).await;
            let (session, tmp) = obs_world(&server, accepts).await;
            (server, session, tmp)
        }

        /// The `If-Match` of each upload of `id`'s document, in order.
        async fn if_matches(server: &MockServer, id: &str) -> Vec<String> {
            let path = format!("/reports/{id}");
            server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|r| r.method == wiremock::http::Method::PUT && r.url.path() == path)
                .map(|r| r.headers["if-match"].to_str().unwrap().to_owned())
                .collect()
        }

        /// On OBS too the approval binds to the revision the second write
        /// left. Mutation caught: the first write's revision, the reviewer's, bound.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn an_obs_reviewer_and_override_bind_the_last_write() {
            let (server, mut session, _tmp) = obs_storing(2, 1).await;
            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &server));

            Approve
                .call(
                    &mut session,
                    &matches(
                        &Approve,
                        &["--reviewer", "alice", "--override", "openQA covers it"],
                    ),
                )
                .await
                .unwrap();

            assert_eq!(
                if_matches(&server, OBS_ID).await,
                ["\"stored\"", "\"fresh\""]
            );
            server.verify().await;
        }

        /// An override of a copy owing nothing records nothing, and OBS still
        /// runs the content check on its own read. Mutation caught: the check
        /// dropped once `--override` was given.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn an_unnecessary_obs_override_keeps_the_content_check() {
            let (server, mut session, _tmp) = obs_storing(0, 1).await;
            session.metadata_mut().base_mut().workflow = mtui_types::Workflow::Auto;
            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &server));
            Approve
                .call(
                    &mut session,
                    &matches(&Approve, &["--override", "openQA covers it"]),
                )
                .await
                .unwrap();
            server.verify().await;

            let (server, mut session, _tmp) = obs_storing(0, 0).await;
            let mut clean: serde_json::Value =
                serde_json::from_str(&warnings_only(OBS_ID, "maintenance")).unwrap();
            clean["testing"]["regression"] =
                serde_json::json!({"verdict": "PASSED", "comment": "ran the suite"});
            Mock::given(method("GET"))
                .and(wiremock::matchers::path(format!("/reports/{OBS_ID}")))
                .respond_with(stored(&clean.to_string()))
                .up_to_n_times(1)
                .with_priority(1)
                .mount(&server)
                .await;
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &server));
            let err = Approve
                .call(
                    &mut session,
                    &matches(&Approve, &["--override", "openQA covers it"]),
                )
                .await
                .unwrap_err();
            assert!(
                matches!(&err, CommandError::Other(m)
                    if m.starts_with("obs approve failed: ") && m.contains("still owes 2 errors")),
                "{err:?}"
            );
            server.verify().await;
        }

        /// Mutation caught: OBS accepting despite a failed record.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn an_obs_override_that_cannot_be_recorded_approves_nothing() {
            let (server, mut session, _tmp) = obs_override(ResponseTemplate::new(412), 0).await;
            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &server));

            let err = Approve
                .call(
                    &mut session,
                    &matches(&Approve, &["--override", "openQA covers it"]),
                )
                .await
                .unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m)
                    if m.starts_with("failed to record the override on teregen, not approving: ")),
                "{err:?}"
            );
            server.verify().await;
        }

        /// A refused accept is an error that leaves the line and writes no
        /// `decided_at`: one upload only. Mutations caught: the failure
        /// swallowed, or the receipt sent before the accept.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn an_obs_post_that_fails_after_the_record_leaves_the_line() {
            let (server, mut session, _tmp) = obs_storing(1, 0).await;
            session.metadata_mut().base_mut().statistics_served = true;
            Mock::given(method("POST"))
                .and(wiremock::matchers::path("/request/1"))
                .respond_with(ResponseTemplate::new(403))
                .with_priority(1)
                .expect(1)
                .mount(&server)
                .await;
            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &server));

            let err = Approve
                .call(
                    &mut session,
                    &matches(&Approve, &["--override", "openQA covers it"]),
                )
                .await
                .unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m) if m.starts_with("obs approve failed: ")),
                "{err:?}"
            );
            let base = session.metadata().base();
            let comment = base.document.as_ref().unwrap().comment.0.as_deref();
            assert_eq!(untimed(comment.unwrap()), format!("ok\n\n{OVERRIDDEN}"));
            server.verify().await;
        }

        /// [`Storing`] that cancels on a read of an uploaded copy: on OBS, the
        /// gate's read just before the accept.
        struct CancelOnRereading(Storing, tokio_util::sync::CancellationToken);

        impl wiremock::Respond for CancelOnRereading {
            fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
                if self.0.0.lock().unwrap().etag != Some("\"stored\"") {
                    self.1.cancel();
                }
                self.0.respond(request)
            }
        }

        /// A cancel during the gate's read of the recorded revision posts
        /// nothing on OBS. Mutation caught: the accept sent regardless of the
        /// session's token.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_cancel_during_the_obs_override_verdict_read_posts_nothing() {
            let server = MockServer::start().await;
            mount_auth_success(&server).await;
            let (mut session, _tmp) = obs_world(&server, 0).await;
            let passed =
                decided_document_json(OBS_ID, "maintenance", Some(Verdict::Passed), Some("ok"));
            let copy = Storing::new(&passed);
            let path = format!("/reports/{OBS_ID}");
            Mock::given(method("GET"))
                .and(wiremock::matchers::path(path.as_str()))
                .respond_with(CancelOnRereading(copy.clone(), session.cancel_token()))
                .mount(&server)
                .await;
            Mock::given(method("PUT"))
                .and(wiremock::matchers::path(path.as_str()))
                .respond_with(copy)
                .expect(1)
                .mount(&server)
                .await;
            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &server));

            let err = Approve
                .call(
                    &mut session,
                    &matches(&Approve, &["--override", "openQA covers it"]),
                )
                .await
                .unwrap_err();

            assert!(
                matches!(&err, CommandError::Cancelled(m) if m.starts_with("obs approve stopped")),
                "{err:?}"
            );
            server.verify().await;
        }

        /// The same on Gitea. Mutation caught: dropping that check (Gitea's
        /// own answers without saying the reason is stored).
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_cancel_during_a_gitea_override_upload_posts_nothing() {
            use wiremock::matchers::path as wpath;

            let gitea = gitea_approving("abc").await;
            let teregen = MockServer::start().await;
            let (mut session, _buf, _tmp) = override_session(&gitea, &teregen);
            mount_auth_success(&teregen).await;
            Mock::given(method("GET"))
                .and(wpath(format!("/reports/{ID}")))
                .respond_with(with_verdict(Some(Verdict::Passed)))
                .mount(&teregen)
                .await;
            Mock::given(method("PUT"))
                .and(wpath(format!("/reports/{ID}")))
                .respond_with(CancelWhileReading(
                    session.cancel_token(),
                    put_ok(ID, "slfo"),
                ))
                .expect(1)
                .mount(&teregen)
                .await;
            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));

            let err = Approve
                .call(
                    &mut session,
                    &matches(&Approve, &["--override", "the suite is flaky"]),
                )
                .await
                .unwrap_err();

            assert!(
                matches!(&err, CommandError::Cancelled(m) if m == CANCELLED_AFTER_RECORD),
                "{err:?}"
            );
            assert_eq!(approvals(&gitea).await, 0);
            teregen.verify().await;
        }

        /// A record that moved the revision still names it when the run fails
        /// before the post. Mutation caught: the line printed only after
        /// every record succeeded.
        async fn failure_after_a_record_prints_the_revision(case: &str) {
            use wiremock::matchers::path as wpath;

            let (argv, served, wants): (&[&str], _, _) = match case {
                "refused" => (
                    &["-r", "alice", "--override", "openQA covers it"],
                    Verdict::Failed,
                    "approve failed: ",
                ),
                "cancelled" => (
                    &["--override", "openQA covers it"],
                    Verdict::Passed,
                    CANCELLED_AFTER_RECORD,
                ),
                _ => (
                    &["-r", "alice"],
                    Verdict::Passed,
                    "1 artifact upload(s) failed, not approving; the reviewer is already stored",
                ),
            };
            let gitea = gitea_approving("abc").await;
            let teregen = MockServer::start().await;
            mount_auth_success(&teregen).await;
            let (mut session, buf, tmp) = override_session(&gitea, &teregen);
            Mock::given(method("GET"))
                .and(wpath(format!("/reports/{ID}")))
                .respond_with(with_verdict(Some(served)))
                .mount(&teregen)
                .await;
            let put = Mock::given(method("PUT")).and(wpath(format!("/reports/{ID}")));
            let put = if case == "cancelled" {
                put.respond_with(CancelWhileReading(
                    session.cancel_token(),
                    put_ok(ID, "slfo"),
                ))
            } else {
                put.respond_with(EchoDocument)
            };
            put.expect(1).mount(&teregen).await;
            if case == "artifacts" {
                Mock::given(method("PUT"))
                    .and(wpath(format!("/reports/{ID}/artifacts/h1.log")))
                    .respond_with(ResponseTemplate::new(500))
                    .expect(1)
                    .mount(&teregen)
                    .await;
                std::fs::create_dir_all(tmp.path().join("install_logs")).unwrap();
                std::fs::write(tmp.path().join("install_logs/h1.log"), b"log").unwrap();
            }
            let read = session.metadata().base().document_revision().unwrap();
            let read = read.unwrap();
            let mut argv = argv.to_vec();
            argv.extend(["--if-revision", &read]);
            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));

            let err = Approve
                .call(&mut session, &matches(&Approve, &argv))
                .await
                .unwrap_err();

            assert!(err.to_string().contains(wants), "{case}: {err:?}");
            assert_eq!(approvals(&gitea).await, 0, "{case}");
            let now = session.metadata().base().document_revision().unwrap();
            let now = now.unwrap();
            assert_ne!(now, read, "{case}: premise, the record moved the revision");
            let out = buf.contents();
            assert_eq!(
                revision_lines(&out),
                [format!("document revision: {now}")],
                "{case}: {out}"
            );
            teregen.verify().await;
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn an_override_refused_after_the_reviewer_record_prints_the_revision() {
            failure_after_a_record_prints_the_revision("refused").await;
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_cancel_after_the_override_record_prints_the_revision() {
            failure_after_a_record_prints_the_revision("cancelled").await;
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn artifacts_failing_after_the_reviewer_record_print_the_revision() {
            failure_after_a_record_prints_the_revision("artifacts").await;
        }

        /// A verdict refusal read during a cancel outranks the cancel.
        /// Mutation caught: checking the cancel before the refusal.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_refusal_outranks_a_cancel_during_the_override_read() {
            let gitea = gitea_approving("abc").await;
            let placeholder = MockServer::start().await;
            let (mut session, _buf, _tmp) = override_session(&gitea, &placeholder);
            let teregen = teregen_answering(
                ID,
                "slfo",
                0,
                CancelWhileReading(session.cancel_token(), with_verdict(None)),
            )
            .await;
            session.config.obs_api_url = teregen.uri();
            session.config.teregen_api_v2 = teregen.uri();
            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));

            let err = Approve
                .call(
                    &mut session,
                    &matches(&Approve, &["--override", "the suite is flaky"]),
                )
                .await
                .unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m)
                    if m.contains("has verdict null, not PASSED")),
                "{err:?}"
            );
            assert_eq!(approvals(&gitea).await, 0);
            teregen.verify().await;
        }

        /// The `PASSED` copy with `testing` filled as `edit` says.
        fn loaded_with(edit: impl FnOnce(&mut serde_json::Value)) -> ReportDocument {
            let mut doc: serde_json::Value =
                serde_json::from_str(&warnings_only(ID, "slfo")).unwrap();
            edit(&mut doc);
            ReportDocument::from_str(&doc.to_string()).unwrap()
        }

        /// The recorded line names the errors of the document it uploads,
        /// not those of the copy it read. Mutation caught: naming the read
        /// copy's two missing sections.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn the_override_names_the_errors_of_the_document_it_uploads() {
            let gitea = gitea_approving("abc").await;
            let teregen = teregen_storing(1).await;
            let (mut session, _buf, _tmp) = override_session(&gitea, &teregen);
            session.metadata_mut().base_mut().document = Some(loaded_with(|_| {}));
            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));

            Approve
                .call(
                    &mut session,
                    &matches(&Approve, &["--override", "the suite is flaky"]),
                )
                .await
                .unwrap();

            let put = document_put_body(&teregen, ID).await;
            assert_eq!(
                untimed(put["comment"].as_str().unwrap()),
                "ok\n\napprove --override by tester on <time>: approving over 1 report_check \
                 errors (missing-section /testing/regression): the suite is flaky"
            );
            teregen.verify().await;
        }

        /// A loaded document owing none of the read copy's errors is not that
        /// copy: refused before anything is recorded or posted. Mutation
        /// caught: recording an override of nothing.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn an_override_of_a_copy_other_than_the_loaded_one_records_nothing() {
            let gitea = gitea_approving("abc").await;
            let teregen = teregen_expecting(0).await;
            let (mut session, _buf, _tmp) = override_session(&gitea, &teregen);
            session.metadata_mut().base_mut().document = Some(loaded_with(|doc| {
                doc["testing"]["regression"] =
                    serde_json::json!({"verdict": "PASSED", "comment": "ran the suite"});
            }));
            let dir = tempfile::tempdir().unwrap();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));

            let err = Approve
                .call(
                    &mut session,
                    &matches(&Approve, &["--override", "the suite is flaky"]),
                )
                .await
                .unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m)
                    if m.contains("it is not the copy loaded")),
                "{err:?}"
            );
            assert_eq!(approvals(&gitea).await, 0);
            teregen.verify().await;
        }

        /// Past five findings the line counts the rest, after the user and
        /// the UTC time. Mutations caught: naming every finding, miscounting
        /// the rest, or dropping the actor or the time.
        #[test]
        fn an_override_line_names_five_findings_and_counts_the_rest() {
            let finding = |n: usize| Finding {
                code: mtui_types::report_document::check::FindingCode::Unanswered,
                pointer: format!("/issues/bsc#{n}/comment"),
                message: "not answered".to_owned(),
            };
            let findings: Vec<Finding> = (1..=7).map(finding).collect();
            assert_eq!(
                OverrideLine::new(&findings, "why", "alice", false, 1_700_000_000).text(),
                "approve --override by alice on Tuesday, 14.11.2023 22:13 UTC: approving over \
                 7 report_check errors (unanswered /issues/bsc#1/comment, unanswered \
                 /issues/bsc#2/comment, unanswered /issues/bsc#3/comment, unanswered \
                 /issues/bsc#4/comment, unanswered /issues/bsc#5/comment, and 2 more): why"
            );
        }

        /// A re-run appends the same override once, whatever its time, and
        /// hands back the paragraph it kept; a paragraph that merely contains
        /// the line, another reason that extends this one (`why` after `why
        /// not`), another user or the other surface (`via mcp`) is a
        /// paragraph of its own. Mutations caught: dropping the dedupe,
        /// matching by substring, returning the new line instead of the
        /// stored one, or ignoring the surface.
        #[test]
        fn the_override_line_is_appended_once() {
            let finding = Finding {
                code: mtui_types::report_document::check::FindingCode::Unanswered,
                pointer: "/issues/bsc#1/comment".to_owned(),
                message: "not answered".to_owned(),
            };
            let line = |reason: &str, user: &str, mcp: bool, now: i64| {
                OverrideLine::new(std::slice::from_ref(&finding), reason, user, mcp, now)
            };
            let mut doc = ReportDocument::from_str(&decided_document_json(
                ID,
                "slfo",
                Some(Verdict::Passed),
                Some("ok\n"),
            ))
            .unwrap();
            let why_not = line("why not", "alice", false, 0);
            assert_eq!(append_to_comment(&mut doc, &why_not), None);
            assert_eq!(
                append_to_comment(&mut doc, &line("why not", "alice", false, 3_600)),
                Some(why_not.text())
            );
            append_to_comment(&mut doc, &line("why", "alice", false, 0));
            append_to_comment(&mut doc, &line("why", "bob", false, 0));
            assert_eq!(
                append_to_comment(&mut doc, &line("why", "bob", true, 0)),
                None
            );
            append_to_comment(&mut doc, &line("why", "bob", true, 60));
            let quoted = format!("quoted: {}", line("again", "alice", false, 0).text());
            doc.comment = Req(Some(format!("{}\n\n{quoted}", doc.comment.0.unwrap())));
            append_to_comment(&mut doc, &line("again", "alice", false, 0));
            assert_eq!(
                doc.comment.0.as_deref(),
                Some(
                    [
                        "ok".to_owned(),
                        why_not.text(),
                        line("why", "alice", false, 0).text(),
                        line("why", "bob", false, 0).text(),
                        line("why", "bob", true, 0).text(),
                        quoted,
                        line("again", "alice", false, 0).text(),
                    ]
                    .join("\n\n")
                    .as_str()
                )
            );
            assert!(
                line("why", "bob", true, 0)
                    .text()
                    .starts_with("approve --override via mcp by bob on ")
            );
        }

        /// The three ways a record fails, as approve's refusals. Mutation
        /// caught: losing the "already stored" in the artifacts case.
        #[test]
        fn a_failed_record_maps_to_its_refusal() {
            use crate::commands::commit::RecordError;

            let refused = record_error(RecordError::Refused(CommandError::Other("stale".into())));
            assert!(matches!(&refused, CommandError::Other(m) if m == "stale"));
            let upload = record_error(RecordError::Upload(CommandError::Other("412".into())));
            assert!(matches!(&upload, CommandError::Other(m)
                if m == "failed to record the override on teregen, not approving: 412"));
            let artifacts = record_error(RecordError::ArtifactsFailed(2));
            assert!(matches!(&artifacts, CommandError::Other(m)
                if m == "2 artifact upload(s) failed, not approving; the override is already \
                         stored on teregen, run commit to retry the artifacts, then re-run \
                         approve"));
        }

        /// Without `approve_check` and `--override`, `approve` is as before:
        /// one read, no write to TeReGen, one LGTM and one line.
        #[tokio::test]
        async fn without_approve_check_approve_is_unchanged() {
            let gitea = gitea_approving("abc").await;
            let teregen = teregen_expecting(0).await;
            let (mut session, buf, _tmp) = override_session(&gitea, &teregen);
            session.config.report_approve_check = false;

            Approve
                .call(&mut session, &matches(&Approve, &[]))
                .await
                .unwrap();

            assert_eq!(buf.contents(), "approved SUSE:SLFO:1.2:5\n");
            assert_eq!(approvals(&gitea).await, 1);
            let requests = teregen.received_requests().await.unwrap();
            assert_eq!(document_reads(&requests, ID), 1);
            assert_eq!(requests.len(), 1);
        }

        /// An approval that records no override posts whatever `ETag` the
        /// verdict read carries, or none. Mutation caught: requiring a usable
        /// validator of such an approval.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn an_approval_that_records_no_override_needs_no_usable_etag() {
            let argvs: [&[&str]; 2] = [&[], &["--override", "the suite is flaky"]];
            for etag in [None, Some("W/\"stored\""), Some("stored"), Some("")] {
                for argv in argvs {
                    let gitea = gitea_approving("abc").await;
                    let mut read =
                        ResponseTemplate::new(200).set_body_string(warnings_only(ID, "slfo"));
                    if let Some(etag) = etag {
                        read = read.insert_header("etag", etag);
                    }
                    let teregen = teregen_answering(ID, "slfo", 0, read).await;
                    let (mut session, buf, _tmp) = override_session(&gitea, &teregen);
                    session.metadata_mut().base_mut().workflow = mtui_types::Workflow::Auto;
                    let dir = tempfile::tempdir().unwrap();
                    let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));

                    Approve
                        .call(&mut session, &matches(&Approve, argv))
                        .await
                        .unwrap_or_else(|e| panic!("{etag:?} {argv:?}: {e:?}"));

                    assert_eq!(approvals(&gitea).await, 1, "{etag:?} {argv:?}");
                    assert_eq!(
                        buf.contents().contains("the override was not recorded"),
                        !argv.is_empty(),
                        "{etag:?} {argv:?}"
                    );
                    teregen.verify().await;
                }
            }
        }

        /// Warnings never refuse: a copy whose only finding is an install row
        /// approves with the key on. Mutation caught: dropping the error filter.
        #[tokio::test]
        async fn a_copy_with_only_warnings_approves_with_the_content_check_on() {
            let gitea = gitea_approving("abc").await;
            let teregen =
                teregen_answering(ID, "slfo", 0, stored(&warnings_only(ID, "slfo"))).await;
            let (mut session, _tmp) = gitea_session(HashCheck::Ok, &gitea.uri(), &teregen);
            session.config.report_approve_check = true;
            session.metadata_mut().base_mut().workflow = mtui_types::Workflow::Auto;

            Approve
                .call(&mut session, &matches(&Approve, &[]))
                .await
                .unwrap();
            assert_eq!(approvals(&gitea).await, 1);
        }

        /// The gate runs `check`, not the text rules: a copy whose only errors
        /// are a typed block and an unshown reproducer, which `report_check`
        /// lists as errors, approves with the key on. Mutation caught: gating
        /// on the lint too.
        #[tokio::test]
        async fn an_unshown_reproducer_does_not_refuse_the_approval() {
            use mtui_types::report_document::check::{FindingCode, FindingSeverity};
            use mtui_types::report_document::lint::{LintPolicy, lint};
            let mut doc: serde_json::Value = serde_json::from_str(&decided_document_json(
                ID,
                "slfo",
                Some(Verdict::Passed),
                Some("ok"),
            ))
            .unwrap();
            doc["issues"]["bsc#1234567"] = serde_json::json!({
                "title": "t", "new": true, "reproducer": true, "status": "FIXED",
                "comment": "```\n$ gcc-7 /tmp/chain.c -o /tmp/chain\n```",
            });
            let parsed: ReportDocument = doc.to_string().parse().unwrap();
            let errors: Vec<FindingCode> = lint(&parsed, &LintPolicy::default())
                .into_iter()
                .filter(|f| f.severity() == FindingSeverity::Error)
                .map(|f| f.code)
                .collect();
            assert_eq!(
                errors,
                [
                    FindingCode::UnreferencedEvidence,
                    FindingCode::ReproducerUnshown
                ],
                "anti-vacuity"
            );

            let gitea = gitea_approving("abc").await;
            let teregen = teregen_answering(ID, "slfo", 0, stored(&doc.to_string())).await;
            let (mut session, _tmp) = gitea_session(HashCheck::Ok, &gitea.uri(), &teregen);
            session.config.report_approve_check = true;
            session.metadata_mut().base_mut().workflow = mtui_types::Workflow::Auto;

            Approve
                .call(&mut session, &matches(&Approve, &[]))
                .await
                .unwrap();
            assert_eq!(approvals(&gitea).await, 1);
        }

        #[tokio::test]
        async fn gitea_approve_posts_the_lgtm_on_a_passed_server_verdict() {
            let gitea = gitea_approving("abc").await;
            let teregen = teregen_expecting(0).await;
            let (mut session, _tmp) = gitea_session(HashCheck::Ok, &gitea.uri(), &teregen);

            Approve
                .call(&mut session, &matches(&Approve, &[]))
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
            assert!(posted[0].contains("@qam-sle-review: LGTM"), "{posted:?}");
            assert_eq!(
                document_reads(&teregen.received_requests().await.unwrap(), ID),
                1
            );
        }

        /// A 404, a 5xx and an unreachable teregen each refuse and name the
        /// cause. Mutation caught: taking a failed read for a pass.
        #[tokio::test]
        async fn a_failed_teregen_read_refuses_the_approval_and_posts_nothing() {
            for (status, wants) in [
                (Some(404), "no document yet"),
                (Some(500), "teregen v2 request failed"),
                (None, "teregen v2 request failed"),
            ] {
                let gitea = gitea_approving("abc").await;
                let get = ResponseTemplate::new(status.unwrap_or(200));
                let teregen = teregen_answering(ID, "slfo", 0, get).await;
                let (mut session, _tmp) = gitea_session(HashCheck::Ok, &gitea.uri(), &teregen);
                if status.is_none() {
                    session.config.teregen_api_v2 = "http://127.0.0.1:1".to_owned();
                }

                let err = Approve
                    .call(&mut session, &matches(&Approve, &[]))
                    .await
                    .unwrap_err();

                assert!(
                    matches!(&err, CommandError::Other(m)
                        if m.contains("cannot read the report document")
                            && m.contains(wants)
                            && m.contains("refusing to approve")),
                    "{status:?}: {err:?}"
                );
                assert_eq!(
                    writes(&gitea.received_requests().await.unwrap()),
                    0,
                    "{status:?}"
                );
            }
        }

        /// `approve -r` on Gitea: the upload, then the verdict read, then the
        /// head pin, then the LGTM. One server plays teregen and Gitea, so its
        /// request log is one ordered record. Mutations caught: reading the
        /// verdict before the upload, or after the head pin.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn approve_r_uploads_then_reads_the_verdict_then_pins_the_head_then_posts() {
            use mtui_datasources::assign_marker;
            use wiremock::matchers::path_regex;

            let server = MockServer::start().await;
            mount_auth_success(&server).await;
            mount_report(&server, ID, "slfo", 1, with_verdict(Some(Verdict::Passed))).await;
            Mock::given(method("GET"))
                .and(path_regex(r"/comments$"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                        "id": 1,
                        "body": assign_marker("tester", "qam-sle"),
                        "updated_at": "2026-01-01T00:00:00Z"
                    }])),
                )
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "requested_reviewers": [], "state": "open", "head": {"sha": NEW}
                })))
                .with_priority(10)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({})))
                .with_priority(10)
                .mount(&server)
                .await;
            let dir = tempfile::tempdir().unwrap();
            let (mut session, _tmp) = gitea_session(mismatch(), &server.uri(), &server);

            let args = matches(&Approve, &["-r", "alice", "--accept-head", NEW]);
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &server));
            Approve.call(&mut session, &args).await.unwrap();

            let requests = server.received_requests().await.unwrap();
            let report = format!("/reports/{ID}");
            let at = |pred: &dyn Fn(&wiremock::Request) -> bool| {
                requests
                    .iter()
                    .position(pred)
                    .unwrap_or_else(|| panic!("missing request in {requests:?}"))
            };
            let put = at(&|r| r.method == wiremock::http::Method::PUT && r.url.path() == report);
            let read = at(&|r| r.method == wiremock::http::Method::GET && r.url.path() == report);
            // The PR itself (`giteaprapi` is the server root): only the pin
            // fetches it here, as no decision comment exists.
            let pin = at(&|r| r.method == wiremock::http::Method::GET && r.url.path() == "/");
            let lgtm = at(&|r| String::from_utf8_lossy(&r.body).contains("LGTM"));
            assert!(put < read && read < pin && pin < lgtm, "{requests:?}");
            server.verify().await;
        }

        /// The verdict is read after the upload, so `-r` stores the reviewer
        /// and still refuses on what the server holds, posting nothing.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn approve_r_refuses_a_stored_verdict_that_is_not_passed() {
            let gitea = gitea_approving("abc").await;
            let teregen = teregen_answering(ID, "slfo", 1, with_verdict(None)).await;
            let dir = tempfile::tempdir().unwrap();
            let (mut session, _tmp) = gitea_session(HashCheck::Ok, &gitea.uri(), &teregen);

            let args = matches(&Approve, &["-r", "alice"]);
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
            let err = Approve.call(&mut session, &args).await.unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m) if m.contains("has verdict null, not PASSED")),
                "{err:?}"
            );
            assert_eq!(session.metadata().base().reviewer, "alice");
            teregen.verify().await;
            assert_eq!(writes(&gitea.received_requests().await.unwrap()), 0);
        }

        /// A head that moves during `-r`'s upload is still refused at the LGTM.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn approve_r_still_refuses_a_head_that_moved() {
            let gitea = gitea_approving(MOVED).await;
            let teregen = teregen_expecting(1).await;
            let dir = tempfile::tempdir().unwrap();
            let (mut session, _tmp) = gitea_session(mismatch(), &gitea.uri(), &teregen);

            let args = matches(&Approve, &["-r", "alice", "--accept-head", NEW]);
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &teregen));
            let err = Approve.call(&mut session, &args).await.unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m) if m.contains(&format!("PR head moved from {NEW} to {MOVED}"))),
                "{err:?}"
            );
            teregen.verify().await;
            assert_eq!(writes(&gitea.received_requests().await.unwrap()), 0);
        }

        /// A cancel that lands while the verdict is read stops the approval
        /// before the LGTM, though the verdict allows it. Mutation caught:
        /// dropping the cancel check after the gate.
        #[tokio::test]
        async fn a_cancel_during_the_verdict_read_posts_nothing() {
            let gitea = gitea_approving("abc").await;
            let teregen = MockServer::start().await;
            let (mut session, _tmp) = gitea_session(HashCheck::Ok, &gitea.uri(), &teregen);
            let read =
                CancelWhileReading(session.cancel_token(), with_verdict(Some(Verdict::Passed)));
            mount_report(&teregen, ID, "slfo", 0, read).await;

            let err = Approve
                .call(&mut session, &matches(&Approve, &[]))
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
            let gitea = gitea_approving("abc").await;
            let teregen = MockServer::start().await;
            let (mut session, _tmp) = gitea_session(HashCheck::Ok, &gitea.uri(), &teregen);
            let read = CancelWhileReading(session.cancel_token(), with_verdict(None));
            mount_report(&teregen, ID, "slfo", 0, read).await;

            let err = Approve
                .call(&mut session, &matches(&Approve, &[]))
                .await
                .unwrap_err();

            assert!(session.cancel_requested(), "premise: the read cancelled");
            assert!(
                matches!(&err, CommandError::Other(m)
                    if m.starts_with("gitea approve failed: ")
                        && m.contains("has verdict null, not PASSED")),
                "{err:?}"
            );
            assert_eq!(writes(&gitea.received_requests().await.unwrap()), 0);
        }

        /// TeReGen's own words reach the Gitea refusal as one printable line:
        /// an OSC 52 clipboard write, a forged line and a tab are gone, the
        /// words stay.
        #[tokio::test]
        async fn a_hostile_document_error_reaches_the_refusal_as_one_clean_line() {
            let gitea = gitea_approving("abc").await;
            let hostile = ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error": "bad id\u{1b}]52;c;aGk=\u{7}\nforged: line\twith tab"
            }));
            let teregen = teregen_answering(ID, "slfo", 0, hostile).await;
            let (mut session, _tmp) = gitea_session(HashCheck::Ok, &gitea.uri(), &teregen);

            let err = Approve
                .call(&mut session, &matches(&Approve, &[]))
                .await
                .unwrap_err();

            let msg = err.to_string();
            assert!(
                msg.contains("the server rejects this id: bad id forged: line with tab"),
                "{msg:?}"
            );
            assert!(!msg.contains(['\u{1b}', '\u{7}', '\n', '\t']), "{msg:?}");
            assert_eq!(writes(&gitea.received_requests().await.unwrap()), 0);
        }

        /// The longest detail TeReGen's cap lets through (2048 bytes) reaches
        /// the Gitea refusal whole, as on OBS.
        #[tokio::test]
        async fn a_long_clean_document_error_reaches_the_refusal_whole() {
            let gitea = gitea_approving("abc").await;
            let detail = format!("bad id {}", "x".repeat(2041));
            let rejected =
                ResponseTemplate::new(400).set_body_json(serde_json::json!({ "error": detail }));
            let teregen = teregen_answering(ID, "slfo", 0, rejected).await;
            let (mut session, _tmp) = gitea_session(HashCheck::Ok, &gitea.uri(), &teregen);

            let msg = Approve
                .call(&mut session, &matches(&Approve, &[]))
                .await
                .unwrap_err()
                .to_string();

            assert!(
                msg.contains(&format!(
                    "(the server rejects this id: {detail}); refusing to approve"
                )),
                "{msg}"
            );
            assert_eq!(writes(&gitea.received_requests().await.unwrap()), 0);
        }

        /// A recorded override against a TeReGen that stores what it is sent,
        /// so the read before the post answers with the written document. One
        /// mock server plays every service, to keep one ordered request log.
        mod report_drift {
            use std::sync::{Arc, Mutex};

            use serde_json::Value;
            use wiremock::matchers::{path as wpath, path_regex};
            use wiremock::{Request, Respond};

            use super::*;

            #[derive(Debug, Clone, Copy)]
            enum Forge {
                Gitea,
                Obs,
            }

            impl Forge {
                fn id(self) -> &'static str {
                    match self {
                        Self::Gitea => ID,
                        Self::Obs => OBS_ID,
                    }
                }

                /// Whether `r` publishes an approval.
                fn is_decision(self, r: &Request) -> bool {
                    let post = r.method == wiremock::http::Method::POST;
                    post && match self {
                        Self::Gitea => String::from_utf8_lossy(&r.body).contains("-review: LGTM"),
                        Self::Obs => {
                            r.url.path() == "/request/1"
                                && r.url
                                    .query_pairs()
                                    .any(|(k, v)| k == "cmd" && v == "changereviewstate")
                                && r.url
                                    .query_pairs()
                                    .any(|(k, v)| k == "newstate" && v == "accepted")
                        }
                    }
                }
            }

            /// What follows the override's read, which owes `X` on the copy
            /// tagged `"a"`.
            #[derive(Clone, Copy)]
            struct Scenario {
                /// The loaded copy, like TeReGen's, already holds the override,
                /// so a `304` to a read conditional on `"a"` confirms it in
                /// place of a PUT.
                reuse: bool,
                /// The tag the override's PUT answers, if any.
                put: Option<&'static str>,
                /// Another writer's edit, once the override is confirmed.
                later: fn(&mut Value),
                /// The tag TeReGen serves its copy under from then on, if any.
                after: Option<&'static str>,
                /// The PR head Gitea reports, against the vetted `PINNED`.
                head: &'static str,
            }

            fn unchanged(_: &mut Value) {}

            /// The override written, then answered and stored under `"b"`.
            const WRITTEN: Scenario = Scenario {
                reuse: false,
                put: Some("\"b\""),
                later: unchanged,
                after: Some("\"b\""),
                head: PINNED,
            };

            /// The stored override confirmed by a `304` on `"a"`.
            const REUSED: Scenario = Scenario {
                reuse: true,
                put: None,
                later: unchanged,
                after: Some("\"a\""),
                head: PINNED,
            };

            /// TeReGen's stored copy, and the tag it is served under.
            struct Store {
                body: Vec<u8>,
                etag: Option<&'static str>,
                /// `(tag, document)` each `200` read answered, in order.
                read: Vec<(Option<&'static str>, Vec<u8>)>,
                scenario: Scenario,
                /// Whether the override's PUT or confirming `304` was answered.
                confirmed: bool,
            }

            impl Store {
                /// The override is confirmed: another writer may now edit.
                fn confirm(&mut self) {
                    self.confirmed = true;
                    let mut doc: Value = serde_json::from_slice(&self.body).unwrap();
                    let before = doc.clone();
                    (self.scenario.later)(&mut doc);
                    if doc != before {
                        self.body = serde_json::to_vec(&doc).unwrap();
                    }
                    self.etag = self.scenario.after;
                }

                /// Whether `request`'s `header` names the stored tag.
                fn named_by(&self, request: &Request, header: &str) -> bool {
                    request
                        .headers
                        .get(header)
                        .is_some_and(|v| Some(v.as_bytes()) == self.etag.map(str::as_bytes))
                }
            }

            /// `answer`, carrying `etag` when there is one.
            fn tagged(answer: ResponseTemplate, etag: Option<&str>) -> ResponseTemplate {
                match etag {
                    Some(etag) => answer.insert_header("etag", etag),
                    None => answer,
                }
            }

            /// A read conditional on the stored tag is answered `304`, the
            /// first one confirming a stored override; any other is served.
            #[derive(Clone)]
            struct Get(Arc<Mutex<Store>>);

            impl Respond for Get {
                fn respond(&self, request: &Request) -> ResponseTemplate {
                    let mut store = self.0.lock().unwrap();
                    let etag = store.etag;
                    if store.named_by(request, "if-none-match") {
                        if !store.confirmed {
                            store.confirm();
                        }
                        return tagged(ResponseTemplate::new(304), etag);
                    }
                    let body = store.body.clone();
                    store.read.push((etag, body.clone()));
                    tagged(ResponseTemplate::new(200).set_body_bytes(body), etag)
                }
            }

            /// A PUT naming the stored tag stores what it sent: the override's
            /// is answered under the scenario's `put` tag and confirms it; a
            /// later one (the `decided_at` receipt) is stored under `"d"`.
            #[derive(Clone)]
            struct Put(Arc<Mutex<Store>>);

            impl Respond for Put {
                fn respond(&self, request: &Request) -> ResponseTemplate {
                    let mut store = self.0.lock().unwrap();
                    if !store.named_by(request, "if-match") {
                        return ResponseTemplate::new(412);
                    }
                    store.body = request.body.clone();
                    let answered = if store.confirmed {
                        store.etag = Some("\"d\"");
                        store.etag
                    } else {
                        store.confirm();
                        store.scenario.put
                    };
                    tagged(
                        ResponseTemplate::new(202).set_body_bytes(request.body.clone()),
                        answered,
                    )
                }
            }

            struct Run {
                result: Result<(), CommandError>,
                trace: Vec<String>,
                decisions: usize,
                /// `(tag, document)` of each read of TeReGen's copy, in order.
                read: Vec<(Option<&'static str>, ReportDocument)>,
                /// The first document PUT's body, if there was one.
                put: Option<Value>,
                recorded_etag: Option<String>,
                out: String,
            }

            fn first_put(requests: &[Request], id: &str) -> Option<Value> {
                let path = format!("/reports/{id}");
                requests
                    .iter()
                    .find(|r| r.method == wiremock::http::Method::PUT && r.url.path() == path)
                    .map(|put| serde_json::from_slice(&put.body).unwrap())
            }

            /// The `report_check` errors of `doc`, as `code pointer`.
            fn errors(doc: &ReportDocument) -> Vec<String> {
                check(doc, mtui_types::Workflow::Manual)
                    .iter()
                    .filter(|f| f.severity() == FindingSeverity::Error)
                    .map(|f| format!("{} {}", f.code, f.pointer))
                    .collect()
            }

            const X: [&str; 2] = [
                "missing-section /testing/install",
                "missing-section /testing/regression",
            ];

            async fn run(forge: Forge, scenario: Scenario) -> Run {
                let id = forge.id();
                let server = MockServer::start().await;
                mount_auth_success(&server).await;
                let kind = match forge {
                    Forge::Gitea => "slfo",
                    Forge::Obs => "maintenance",
                };
                let mut copy = decided_document_json(id, kind, Some(Verdict::Passed), Some("ok"));
                if scenario.reuse {
                    let mut doc: Value = serde_json::from_str(&copy).unwrap();
                    doc["comment"] = format!("ok\n\n{STORED_OVERRIDE}").into();
                    copy = doc.to_string();
                }
                let store = Arc::new(Mutex::new(Store {
                    body: copy.clone().into_bytes(),
                    etag: Some("\"a\""),
                    read: Vec::new(),
                    scenario,
                    confirmed: false,
                }));
                Mock::given(method("GET"))
                    .and(wpath(format!("/reports/{id}")))
                    .respond_with(Get(store.clone()))
                    .mount(&server)
                    .await;
                Mock::given(method("PUT"))
                    .and(wpath(format!("/reports/{id}")))
                    .respond_with(Put(store.clone()))
                    .mount(&server)
                    .await;
                Mock::given(method("GET"))
                    .and(path_regex(r"/mirror$"))
                    .respond_with(ResponseTemplate::new(404))
                    .mount(&server)
                    .await;

                let (mut session, buf, _tmp) = match forge {
                    Forge::Gitea => {
                        gitea_approving_mounts(&server, scenario.head, 201).await;
                        let (mut session, buf, tmp) = override_session(&server, &server);
                        // The head the LGTM is pinned to.
                        session.metadata_mut().base_mut().giteacohash = Some(PINNED.to_owned());
                        (session, buf, tmp)
                    }
                    Forge::Obs => {
                        Mock::given(method("GET"))
                            .and(wpath("/request/1"))
                            .respond_with(ResponseTemplate::new(200).set_body_string(
                                "<request id='1'><state name='review'/>\
                                         <review state='accepted' by_group='qam-sle'>\
                                         <history who='alice' when='2020-01-01T00:00:00'>\
                                         <description>Review got accepted</description></history></review>\
                                         <review state='new' by_user='alice'/></request>",
                            ))
                            .mount(&server)
                            .await;
                        Mock::given(method("POST"))
                            .and(wpath("/request/1"))
                            .respond_with(
                                ResponseTemplate::new(200).set_body_string("<status code='ok'/>"),
                            )
                            .mount(&server)
                            .await;
                        let (mut session, buf) = session_with_hosts(OBS_ID, &["h1"], "ok");
                        session.config.obs_api_url = server.uri();
                        session.config.teregen_api_v2 = server.uri();
                        session.config.report_approve_check = true;
                        session.config.session_user = "tester".to_owned();
                        session.is_repl = true;
                        let tmp = set_bare_report_wd(&mut session);
                        session.metadata_mut().base_mut().workflow = mtui_types::Workflow::Manual;
                        (session, buf, tmp)
                    }
                };
                let base = session.metadata_mut().base_mut();
                base.document = Some(ReportDocument::from_str(&copy).unwrap());
                base.document_etag = Some("\"a\"".to_owned());
                // So an accepted approval also writes its `decided_at` receipt.
                base.statistics_served = true;
                let dir = tempfile::tempdir().unwrap();
                let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &server));

                let result = Approve
                    .call(
                        &mut session,
                        &matches(&Approve, &["--override", "openQA covers it"]),
                    )
                    .await;

                let requests = server.received_requests().await.unwrap();
                let mut trace: Vec<String> = requests
                    .iter()
                    .map(|r| {
                        let mut line = format!("{} {}", r.method, r.url.path());
                        if let Some(q) = r.url.query() {
                            line = format!("{line}?{q}");
                        }
                        for name in ["if-match", "if-none-match"] {
                            if let Some(v) = r.headers.get(name) {
                                line = format!("{line} {name}={}", v.to_str().unwrap());
                            }
                        }
                        if forge.is_decision(r) {
                            line.push_str(" [DECISION]");
                        }
                        line
                    })
                    .collect();
                // The open-reviews read sends these two at once, so either may land first.
                if let Some(at) = trace
                    .windows(2)
                    .position(|w| w == ["GET /group?login=alice", "GET /request/1"])
                {
                    trace.swap(at, at + 1);
                }
                let read = store
                    .lock()
                    .unwrap()
                    .read
                    .iter()
                    .map(|(etag, body)| {
                        let text = std::str::from_utf8(body).unwrap();
                        (*etag, ReportDocument::from_str(text).unwrap())
                    })
                    .collect();
                Run {
                    result,
                    trace,
                    decisions: requests.iter().filter(|r| forge.is_decision(r)).count(),
                    read,
                    put: first_put(&requests, id),
                    recorded_etag: session.metadata().base().document_etag.clone(),
                    out: untimed(&buf.contents()),
                }
            }

            /// The override's read owed `X` on the copy tagged `"a"`, and the
            /// override was recorded onto it, or with `reuse` found stored on
            /// it and confirmed.
            fn assert_confirmed(run: &Run, reuse: bool) {
                assert!(!run.read.is_empty(), "{:#?}", run.trace);
                assert_eq!(run.read[0].0, Some("\"a\""));
                assert_eq!(errors(&run.read[0].1), X);
                let line = if reuse {
                    untimed(&format!(
                        "approve_check override already recorded: {STORED_OVERRIDE}"
                    ))
                } else {
                    let put = run.put.as_ref().expect("the override was uploaded");
                    let comment = put["comment"].as_str().unwrap();
                    assert_eq!(untimed(comment), format!("ok\n\n{OVERRIDDEN}"));
                    let at = run
                        .trace
                        .iter()
                        .position(|l| l.starts_with("PUT "))
                        .unwrap();
                    assert!(
                        run.trace[at].ends_with(" if-match=\"a\""),
                        "{:#?}",
                        run.trace
                    );
                    format!("approve_check override recorded: {OVERRIDDEN}")
                };
                assert!(run.out.lines().any(|l| l == line), "{}", run.out);
            }

            /// How far a run went after the override was confirmed.
            #[derive(Debug, Clone, Copy)]
            enum End {
                /// Refused before the gate's final read.
                Unread,
                /// Refused on the gate's final read.
                Read,
                /// Decided, the `decided_at` receipt sent onto this tag.
                Decided(&'static str),
            }

            /// Every request of a run, the override confirmed by a PUT or with
            /// `reuse` by a `304`, through `end`.
            fn expected_trace(forge: Forge, reuse: bool, end: End) -> Vec<String> {
                let report = format!("/reports/{}", forge.id());
                let get = format!("GET {report}");
                let auth = ["POST /auth/ssh/challenge", "POST /auth/ssh/verify"].map(str::to_owned);
                let preflight: &[&str] = match forge {
                    Forge::Gitea => &["GET /api/v1/user", "GET /comments"],
                    Forge::Obs => &["GET /request/1?withfullhistory=1"],
                };
                let mut out: Vec<String> = preflight.iter().map(|l| (*l).to_owned()).collect();
                out.push(get.clone());
                if reuse {
                    out.push(format!("{get} if-none-match=\"a\""));
                } else {
                    out.extend(auth.clone());
                    out.extend([
                        format!("PUT {report} if-match=\"a\""),
                        format!("GET {report}/mirror"),
                    ]);
                }
                if matches!(forge, Forge::Obs) {
                    out.push("GET /request/1?withfullhistory=1".to_owned());
                }
                if matches!(end, End::Unread) {
                    return out;
                }
                out.push(get.clone());
                if let End::Decided(onto) = end {
                    let post: &[&str] = match forge {
                        Forge::Gitea => &["GET /comments", "GET /", "POST /comments [DECISION]"],
                        Forge::Obs => &[
                            "POST /request/1?cmd=changereviewstate&newstate=accepted&by_user=alice \
                                     [DECISION]",
                            "GET /request/1",
                            "GET /group?login=alice",
                        ],
                    };
                    out.extend(post.iter().map(|l| (*l).to_owned()));
                    // The `decided_at` receipt, the first write of a reuse.
                    out.push(get);
                    if reuse {
                        out.extend(auth);
                    }
                    out.push(format!("PUT {report} if-match={onto}"));
                }
                out
            }

            /// The approval was refused for `why`, naming its backend and no
            /// tag of the run.
            fn assert_refused(run: &Run, forge: Forge, scenario: Scenario, why: &str) {
                let err = run.result.as_ref().unwrap_err().to_string();
                let backend = match forge {
                    Forge::Gitea => "gitea approve failed: ",
                    Forge::Obs => "obs approve failed: ",
                };
                assert!(err.starts_with(backend), "{forge:?}: {err}");
                assert!(err.contains(why), "{forge:?}: {err}");
                for tag in [Some("\"a\""), scenario.put, scenario.after]
                    .into_iter()
                    .flatten()
                    .filter(|tag| tag.len() > 2)
                {
                    assert!(!err.contains(tag), "{forge:?}: {tag} in {err}");
                }
            }

            /// Mutations caught: a matching revision refused, or posted twice.
            #[tokio::test]
            #[serial_test::serial(osc_config_env)]
            async fn a_recorded_override_on_the_stored_revision_approves_once() {
                for forge in [Forge::Gitea, Forge::Obs] {
                    let run = run(forge, WRITTEN).await;

                    assert!(run.result.is_ok(), "{forge:?}: {:?}", run.result);
                    assert_confirmed(&run, false);
                    assert_eq!(run.read[1].0, Some("\"b\""), "{forge:?}");
                    assert_eq!(errors(&run.read[1].1), X, "{forge:?}");
                    assert_eq!(run.decisions, 1, "{forge:?}");
                    let trace = expected_trace(forge, false, End::Decided("\"b\""));
                    assert_eq!(run.trace, trace, "{forge:?}");
                    assert_eq!(run.recorded_etag.as_deref(), Some("\"d\""), "{forge:?}");
                }
            }

            /// Synthetic: the tag is held while the content changes, so only
            /// the verdict check can refuse.
            #[tokio::test]
            #[serial_test::serial(osc_config_env)]
            async fn a_recorded_override_does_not_skip_the_final_verdict() {
                let failed = Scenario {
                    later: |doc| doc["verdict"] = "FAILED".into(),
                    ..WRITTEN
                };
                for forge in [Forge::Gitea, Forge::Obs] {
                    let run = run(forge, failed).await;

                    let err = run.result.as_ref().unwrap_err().to_string();
                    assert!(
                        err.contains("has verdict FAILED, not PASSED"),
                        "{forge:?}: {err}"
                    );
                    assert_confirmed(&run, false);
                    assert_eq!(run.read[1].0, Some("\"b\""), "{forge:?}");
                    assert_eq!(run.decisions, 0, "{forge:?}");
                    assert_eq!(
                        run.trace,
                        expected_trace(forge, false, End::Read),
                        "{forge:?}"
                    );
                    assert_eq!(run.recorded_etag.as_deref(), Some("\"b\""), "{forge:?}");
                }
            }

            /// The revision holding does not cover the head: a push after the
            /// vetting still stops the LGTM, the override left stored. Mutation
            /// caught: the override path calling the unpinned `approve`.
            #[tokio::test]
            #[serial_test::serial(osc_config_env)]
            async fn a_recorded_override_does_not_approve_a_moved_head() {
                let moved = Scenario {
                    head: MOVED,
                    ..WRITTEN
                };
                let run = run(Forge::Gitea, moved).await;

                let err = run.result.as_ref().unwrap_err().to_string();
                assert_eq!(
                    err,
                    format!(
                        "gitea approve failed: PR head moved from {PINNED} to {MOVED}; review \
                         the new head, then re-run approve"
                    )
                );
                assert_confirmed(&run, false);
                assert_eq!(run.decisions, 0);
                let mut trace = expected_trace(Forge::Gitea, false, End::Read);
                trace.extend(["GET /comments", "GET /"].map(str::to_owned));
                assert_eq!(run.trace, trace);
                assert_eq!(run.recorded_etag.as_deref(), Some("\"b\""));
            }

            /// A copy that is both another revision and `FAILED` is refused as
            /// changed: its verdict is not the reviewed report's to fix.
            /// Mutation caught: the verdict judged before the revision.
            #[tokio::test]
            #[serial_test::serial(osc_config_env)]
            async fn a_later_revision_is_refused_before_its_verdict() {
                let failed = Scenario {
                    later: |doc| doc["verdict"] = "FAILED".into(),
                    after: Some("\"c\""),
                    ..WRITTEN
                };
                for forge in [Forge::Gitea, Forge::Obs] {
                    let run = run(forge, failed).await;

                    assert_confirmed(&run, false);
                    assert_eq!(run.read[1].0, Some("\"c\""), "{forge:?}");
                    assert_eq!(run.read[1].1.verdict.0, Some(Verdict::Failed), "{forge:?}");
                    assert_eq!(run.decisions, 0, "{forge:?}");
                    let trace = expected_trace(forge, false, End::Read);
                    assert_eq!(run.trace, trace, "{forge:?}");
                    assert_refused(&run, forge, failed, CHANGED);
                }
            }

            const Y: [&str; 1] = ["contradiction /testing/regression/verdict"];

            /// X resolved, and a different error introduced under `PASSED`.
            fn change_findings(doc: &mut Value) {
                let section = |verdict: &str| serde_json::json!({"verdict": verdict, "comment": "later edit", "checks": []});
                doc["testing"]["install"] = section("PASSED");
                doc["testing"]["regression"] = section("FAILED");
            }

            /// What refusing a revision the override was not recorded on says.
            const CHANGED: &str = "changed after the override was recorded on it, so no \
                                           approval was posted; reload the template and review the \
                                           report before approving again";

            /// A later revision, `PASSED` and holding `found`, is refused on
            /// the final read, before any decision or receipt.
            async fn assert_a_later_revision_is_refused(
                forge: Forge,
                scenario: Scenario,
                found: &[&str],
            ) {
                let run = run(forge, scenario).await;

                assert_confirmed(&run, scenario.reuse);
                assert_eq!(run.read[1].0, scenario.after, "{forge:?}");
                assert_eq!(run.read[1].1.verdict.0, Some(Verdict::Passed), "{forge:?}");
                assert_eq!(errors(&run.read[1].1), found, "{forge:?}");
                assert_eq!(
                    run.decisions, 0,
                    "{forge:?}: approved a revision the override never saw"
                );
                let trace = expected_trace(forge, scenario.reuse, End::Read);
                assert_eq!(run.trace, trace, "{forge:?}");
                let recorded = if scenario.reuse { "\"a\"" } else { "\"b\"" };
                assert_eq!(run.recorded_etag.as_deref(), Some(recorded), "{forge:?}");
                assert_refused(&run, forge, scenario, CHANGED);
            }

            /// Mutation caught: the recorded revision not compared.
            #[tokio::test]
            #[serial_test::serial(osc_config_env)]
            async fn gitea_refuses_a_later_revision_with_other_findings() {
                let later = Scenario {
                    later: change_findings,
                    after: Some("\"c\""),
                    ..WRITTEN
                };
                assert_a_later_revision_is_refused(Forge::Gitea, later, &Y).await;
            }

            /// Mutation caught: the recorded revision not compared.
            #[tokio::test]
            #[serial_test::serial(osc_config_env)]
            async fn obs_refuses_a_later_revision_with_other_findings() {
                let later = Scenario {
                    later: change_findings,
                    after: Some("\"c\""),
                    ..WRITTEN
                };
                assert_a_later_revision_is_refused(Forge::Obs, later, &Y).await;
            }

            /// Synthetic: only the tag changes. Mutation caught: the content
            /// compared in place of the revision.
            #[tokio::test]
            #[serial_test::serial(osc_config_env)]
            async fn gitea_refuses_a_later_revision_with_the_same_content() {
                let later = Scenario {
                    after: Some("\"c\""),
                    ..WRITTEN
                };
                assert_a_later_revision_is_refused(Forge::Gitea, later, &X).await;
            }

            /// Synthetic: only the tag changes. Mutation caught: the content
            /// compared in place of the revision.
            #[tokio::test]
            #[serial_test::serial(osc_config_env)]
            async fn obs_refuses_a_later_revision_with_the_same_content() {
                let later = Scenario {
                    after: Some("\"c\""),
                    ..WRITTEN
                };
                assert_a_later_revision_is_refused(Forge::Obs, later, &X).await;
            }

            /// A stored override a `304` confirmed covers the copy it
            /// confirmed, with no write before the decision. Mutation caught:
            /// the reuse bound to no revision, or to another.
            #[tokio::test]
            #[serial_test::serial(osc_config_env)]
            async fn a_reused_override_on_the_confirmed_revision_approves_once() {
                for forge in [Forge::Gitea, Forge::Obs] {
                    let run = run(forge, REUSED).await;

                    assert!(run.result.is_ok(), "{forge:?}: {:?}", run.result);
                    assert_confirmed(&run, true);
                    assert_eq!(run.read[1].0, Some("\"a\""), "{forge:?}");
                    assert_eq!(run.decisions, 1, "{forge:?}");
                    let trace = expected_trace(forge, true, End::Decided("\"a\""));
                    assert_eq!(run.trace, trace, "{forge:?}");
                }
            }

            /// Mutation caught: a `304` taken as covering whatever is read
            /// next.
            #[tokio::test]
            #[serial_test::serial(osc_config_env)]
            async fn a_reused_override_does_not_cover_a_later_revision() {
                let later = Scenario {
                    after: Some("\"c\""),
                    ..REUSED
                };
                for forge in [Forge::Gitea, Forge::Obs] {
                    assert_a_later_revision_is_refused(forge, later, &X).await;
                }
            }

            /// What refusing a revision no strong `ETag` names says.
            const UNVERIFIED: &str = "is the revision the override was recorded on, as TeReGen \
                                              named one without a strong ETag, so no approval was \
                                              posted; reload the template and review the report \
                                              before approving again";

            /// Only a strong `ETag` names an exact revision: a missing, weak,
            /// blank, empty or unquoted one on either side is refused however
            /// the two compare, and on the recorded side before the final
            /// read. Mutations caught: two absent or equal unusable tags taken
            /// for a match, `W/` stripped, an unquoted tag accepted.
            #[tokio::test]
            #[serial_test::serial(osc_config_env)]
            async fn a_revision_no_strong_etag_names_is_refused() {
                // (case, the PUT's tag, the stored tag)
                for (case, put, after) in [
                    ("neither tag", None, None),
                    ("no recorded tag", None, Some("\"b\"")),
                    ("weak tags", Some("W/\"b\""), Some("W/\"b\"")),
                    ("blank tags", Some(""), Some("")),
                    ("empty tags", Some("\"\""), Some("\"\"")),
                    ("unquoted tags", Some("b"), Some("b")),
                    ("no final tag", Some("\"b\""), None),
                    ("weak final tag", Some("\"b\""), Some("W/\"b\"")),
                ] {
                    let scenario = Scenario {
                        put,
                        after,
                        ..WRITTEN
                    };
                    let end = if put == Some("\"b\"") {
                        End::Read
                    } else {
                        End::Unread
                    };
                    for forge in [Forge::Gitea, Forge::Obs] {
                        let run = run(forge, scenario).await;

                        assert_confirmed(&run, false);
                        assert_eq!(run.decisions, 0, "{case} {forge:?}");
                        let trace = expected_trace(forge, false, end);
                        assert_eq!(run.trace, trace, "{case} {forge:?}");
                        assert_eq!(run.recorded_etag.as_deref(), put, "{case} {forge:?}");
                        assert_refused(&run, forge, scenario, UNVERIFIED);
                    }
                }
            }
        }
    }

    mod document_path {
        use wiremock::matchers::{method, path as wpath};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        use mtui_types::report_document::Req;

        use super::*;
        use crate::commands::commit::record_reviewer_document;
        use crate::commands::testkit::teregen::{
            document_put_body, minimal_document, mount_auth_success, set_bare_report_wd,
            store_path, teregen_v2_client,
        };

        const ID: &str = "SUSE:Maintenance:1:1";

        fn stored_document(reviewer: &str) -> String {
            let mut doc = minimal_document(ID);
            doc.people.reviewer.name = Req(Some(reviewer.to_owned()));
            serde_json::to_string(&doc).unwrap()
        }

        /// A document-loaded session whose report dir holds `install_logs/h1.log`.
        fn session_with_artifact() -> (Session, tempfile::TempDir) {
            let (mut session, _buf) = session_with_hosts(ID, &["h1"], "ok");
            let tmp = set_bare_report_wd(&mut session);
            std::fs::create_dir_all(tmp.path().join("install_logs")).unwrap();
            std::fs::write(tmp.path().join("install_logs/h1.log"), b"log").unwrap();
            let base = session.metadata_mut().base_mut();
            base.document = Some(minimal_document(ID));
            base.document_etag = Some("\"stale\"".to_owned());
            (session, tmp)
        }

        async fn mount_artifact(server: &MockServer, status: u16, expected: u64) {
            Mock::given(method("PUT"))
                .and(wpath(format!("/reports/{ID}/artifacts/h1.log")))
                .respond_with(ResponseTemplate::new(status))
                .expect(expected)
                .mount(server)
                .await;
        }

        #[tokio::test]
        async fn records_the_reviewer_on_the_document_and_uploads_the_artifacts() {
            let server = MockServer::start().await;
            let (_store, store_file) = store_path();
            mount_auth_success(&server).await;
            Mock::given(method("PUT"))
                .and(wpath(format!("/reports/{ID}")))
                .respond_with(
                    ResponseTemplate::new(202)
                        .set_body_string(stored_document("alice"))
                        .insert_header("etag", "\"fresh\""),
                )
                .mount(&server)
                .await;
            mount_artifact(&server, 201, 1).await;
            let (mut session, tmp) = session_with_artifact();
            let client = teregen_v2_client(&server, store_file);

            record_reviewer_document(&mut session, &client, "alice", ReviewAction::Approve, false)
                .await
                .unwrap();

            let body = document_put_body(&server, ID).await;
            assert_eq!(body.pointer("/people/reviewer/name"), Some(&"alice".into()));
            let base = session.metadata().base();
            assert_eq!(base.reviewer, "alice");
            assert!(!base.document_dirty);
            assert!(!tmp.path().join("log").exists());
        }

        #[tokio::test]
        async fn a_412_refuses_and_leaves_everything_as_it_was() {
            let server = MockServer::start().await;
            let (_store, store_file) = store_path();
            mount_auth_success(&server).await;
            Mock::given(method("PUT"))
                .and(wpath(format!("/reports/{ID}")))
                .respond_with(ResponseTemplate::new(412).set_body_json(serde_json::json!({})))
                .mount(&server)
                .await;
            mount_artifact(&server, 201, 0).await;
            let (mut session, _tmp) = session_with_artifact();
            let before = session.metadata().base().document.clone();
            let client = teregen_v2_client(&server, store_file);

            let err = record_reviewer_document(
                &mut session,
                &client,
                "alice",
                ReviewAction::Approve,
                false,
            )
            .await
            .unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m) if m.contains("not approving")),
                "{err:?}"
            );
            let base = session.metadata().base();
            assert_eq!(base.reviewer, "");
            assert_eq!(base.document, before);
            assert!(!base.document_dirty);
        }

        #[tokio::test]
        async fn a_failed_artifact_refuses_but_the_document_is_already_stored() {
            let server = MockServer::start().await;
            let (_store, store_file) = store_path();
            mount_auth_success(&server).await;
            Mock::given(method("PUT"))
                .and(wpath(format!("/reports/{ID}")))
                .respond_with(
                    ResponseTemplate::new(202)
                        .set_body_string(stored_document("alice"))
                        .insert_header("etag", "\"fresh\""),
                )
                .mount(&server)
                .await;
            mount_artifact(&server, 500, 1).await;
            let (mut session, _tmp) = session_with_artifact();
            let client = teregen_v2_client(&server, store_file);

            let err = record_reviewer_document(
                &mut session,
                &client,
                "alice",
                ReviewAction::Approve,
                false,
            )
            .await
            .unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m)
                    if m.contains("1 artifact") && m.contains("re-run approve")),
                "{err:?}"
            );
            let base = session.metadata().base();
            assert_eq!(base.reviewer, "");
            assert_eq!(base.document_etag.as_deref(), Some("\"fresh\""));
        }

        /// `approve --reviewer` on a document report reaches the teregen writer
        /// (and so fails on the missing oscrc) before any OBS call.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        // `set_var`/`remove_var` are `unsafe` in edition 2024; `#[serial]` makes
        // the mutation of the process-global `$OSC_CONFIG` exclusive.
        #[allow(unsafe_code)]
        async fn the_call_routes_a_document_report_to_teregen() {
            let (mut session, _buf) = session_with_hosts(ID, &["h1"], "ok");
            session.metadata_mut().base_mut().document = Some(minimal_document(ID));
            let args = matches(&Approve, &["-r", "alice"]);

            // SAFETY: inside the `#[serial(osc_config_env)]` critical section.
            unsafe { std::env::set_var("OSC_CONFIG", "/nonexistent/oscrc-for-tests") };
            let res = Approve.call(&mut session, &args).await;
            // SAFETY: still inside that critical section.
            unsafe { std::env::remove_var("OSC_CONFIG") };

            let err = res.unwrap_err();
            assert!(
                matches!(&err, CommandError::Other(m) if m.contains("could not read the OBS credentials")),
                "{err:?}"
            );
        }
    }

    /// What an OBS approval reports about the reviews left open after it.
    mod open_reviews {
        use wiremock::matchers::{method, path as wpath};
        use wiremock::{Mock, MockBuilder, MockServer, ResponseTemplate};

        use super::*;
        use crate::commands::testkit::NoOscrc;
        use crate::commands::testkit::teregen::write_oscrc;

        const ID: &str = "SUSE:PI:1.1:70000";

        /// Before the approval: `alice` holds qam-sle, qam-kernel is unassigned.
        const BEFORE: &str = "<request id='70000'><state name='review'/>\
             <review state='accepted' by_group='qam-sle'>\
             <history who='alice' when='2020-01-01T00:00:00'>\
             <description>Review got accepted</description></history></review>\
             <review state='new' by_user='alice'/>\
             <review state='new' by_group='qam-kernel'/></request>";

        /// The read of the request, before or after the approval.
        fn read() -> MockBuilder {
            Mock::given(method("GET")).and(wpath("/request/70000"))
        }

        /// An OBS mock serving `BEFORE` to the two pre-approval reads, then
        /// `after`, and answering the accept with `accept`.
        async fn obs(after: Mock, accept: u16) -> MockServer {
            let server = MockServer::start().await;
            read()
                .respond_with(ResponseTemplate::new(200).set_body_string(BEFORE))
                .up_to_n_times(2)
                .mount(&server)
                .await;
            after.mount(&server).await;
            Mock::given(method("POST"))
                .and(wpath("/request/70000"))
                .respond_with(ResponseTemplate::new(accept).set_body_string("<status code='ok'/>"))
                .mount(&server)
                .await;
            server
        }

        #[test]
        fn the_acting_users_own_open_review_is_named_as_a_user() {
            let rrid = mtui_types::RequestReviewID::parse(ID).unwrap();
            let lines = open_review_lines(
                &rrid,
                &[
                    OpenReview::User("alice".to_owned()),
                    OpenReview::Group("qam-sle".to_owned()),
                ],
                None,
            );
            assert_eq!(
                lines,
                [
                    format!("approved {ID}"),
                    "still open: review by user alice".to_owned(),
                    "still open: review by group qam-sle".to_owned(),
                ]
            );
        }

        /// A group name OBS serves cannot forge a `still open:` line.
        #[test]
        fn the_yours_suffix_keeps_the_group_name_on_one_line() {
            let rrid = mtui_types::RequestReviewID::parse(ID).unwrap();
            let evil = "qam-x\nstill open: nothing".to_owned();
            let mine: BTreeSet<String> = [evil.clone()].into();
            let lines = open_review_lines(&rrid, &[OpenReview::Group(evil)], Some(&mine));
            assert_eq!(lines.len(), 2, "{lines:?}");
            assert!(
                lines[1].contains("(yours: assign -g qam-x still"),
                "{lines:?}"
            );
            assert!(!lines[1].contains('\n'), "{lines:?}");
        }

        /// A shortened name would make the suggested command fail.
        #[test]
        fn the_suggested_assign_command_names_the_whole_group() {
            let rrid = mtui_types::RequestReviewID::parse(ID).unwrap();
            let long = format!("qam-{}", "x".repeat(200));
            let mine: BTreeSet<String> = [long.clone()].into();
            let lines = open_review_lines(&rrid, &[OpenReview::Group(long.clone())], Some(&mine));
            assert!(
                lines[1].ends_with(&format!("(yours: assign -g {long}, then approve again)")),
                "{lines:?}"
            );
        }

        fn after(reviews: &str) -> Mock {
            read().respond_with(ResponseTemplate::new(200).set_body_string(format!(
                "<request id='70000'><state name='review'/>{reviews}</request>"
            )))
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

        /// Run `approve` against `server`, returning its result and output lines.
        async fn approve(server: &MockServer) -> (CommandResult, Vec<String>) {
            let dir = tempfile::tempdir().unwrap();
            let (mut session, buf) = session_with_hosts(ID, &["h1"], "ok");
            session.config.obs_api_url = server.uri();
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), server));
            let res = Approve.call(&mut session, &matches(&Approve, &[])).await;
            let lines = buf.contents().lines().map(str::to_owned).collect();
            (res, lines)
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn names_the_qam_group_reviews_left_open_after_the_approval() {
            // qam-cloud is only in the post-approval read, so the lines cannot
            // come from the snapshot taken before it; bob's review is a user's.
            let server = obs(
                after(
                    "<review state='accepted' by_group='qam-sle'/>\
                     <review state='accepted' by_user='alice'/>\
                     <review state='new' by_group='qam-kernel'/>\
                     <review state='new' by_user='bob'/>\
                     <review state='new' by_group='qam-cloud'/>",
                ),
                200,
            )
            .await;

            let (res, lines) = approve(&server).await;

            res.unwrap();
            assert_eq!(
                lines,
                [
                    format!("approved {ID}"),
                    "still open: review by group qam-kernel".to_owned(),
                    "still open: review by group qam-cloud".to_owned(),
                ]
            );
        }

        /// The post-approval read with `alice` in the groups `directory`
        /// lists (or the directory read answering 500 when `None`).
        async fn approve_with_groups(directory: Option<&str>) -> (CommandResult, Vec<String>) {
            let server = obs(
                after(
                    "<review state='accepted' by_group='qam-sle'/>\
                     <review state='accepted' by_user='alice'/>\
                     <review state='new' by_group='qam-kernel'/>\
                     <review state='new' by_group='qam-openqa'/>",
                ),
                200,
            )
            .await;
            let groups = Mock::given(method("GET")).and(wpath("/group"));
            match directory {
                Some(body) => groups.respond_with(ResponseTemplate::new(200).set_body_string(body)),
                None => groups.respond_with(ResponseTemplate::new(500)),
            }
            .mount(&server)
            .await;
            approve(&server).await
        }

        /// Mutation caught: the membership suffix dropped, or put on every group.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_group_of_yours_left_open_names_the_way_to_close_it() {
            let (res, lines) = approve_with_groups(Some(
                "<directory><entry name='qam-kernel'/><entry name='qam-openqa'/></directory>",
            ))
            .await;

            res.unwrap();
            assert_eq!(
                lines,
                [
                    format!("approved {ID}"),
                    "still open: review by group qam-kernel (yours: assign -g qam-kernel, then \
                     approve again)"
                        .to_owned(),
                    "still open: review by group qam-openqa (automated)".to_owned(),
                ]
            );
        }

        /// Not a member, or membership unreadable: the plain line.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_group_not_known_to_be_yours_reads_as_before() {
            let plain = [
                format!("approved {ID}"),
                "still open: review by group qam-kernel".to_owned(),
                "still open: review by group qam-openqa (automated)".to_owned(),
            ];
            for directory in [Some("<directory><entry name='qam-sle'/></directory>"), None] {
                let (res, lines) = approve_with_groups(directory).await;
                res.unwrap();
                assert_eq!(lines, plain, "{directory:?}");
            }
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn says_so_when_no_qam_review_is_left_open() {
            let server = obs(
                after(
                    "<review state='accepted' by_group='qam-sle'/>\
                     <review state='accepted' by_user='alice'/>\
                     <review state='accepted' by_group='qam-kernel'/>\
                     <review state='accepted' by_group='qam-openqa'/>\
                     <review state='new' by_group='maintenance-team'/>\
                     <review state='new' by_user='bob'/>",
                ),
                200,
            )
            .await;

            let (res, lines) = approve(&server).await;

            res.unwrap();
            assert_eq!(
                lines,
                [
                    format!("approved {ID}"),
                    format!("no QA review left open on {ID}")
                ]
            );
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn an_open_automation_review_is_named_and_withholds_the_all_clear() {
            let server = obs(
                after(
                    "<review state='accepted' by_group='qam-sle'/>\
                     <review state='accepted' by_user='alice'/>\
                     <review state='accepted' by_group='qam-kernel'/>\
                     <review state='new' by_group='qam-openqa'/>\
                     <review state='new' by_group='qam-auto'/>",
                ),
                200,
            )
            .await;

            let (res, lines) = approve(&server).await;

            res.unwrap();
            assert_eq!(
                lines,
                [
                    format!("approved {ID}"),
                    "still open: review by group qam-openqa (automated)".to_owned(),
                    "still open: review by group qam-auto (automated)".to_owned(),
                ]
            );
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn names_the_acting_users_own_review_left_open() {
            let server = obs(
                after(
                    "<review state='accepted' by_group='qam-sle'/>\
                     <review state='new' by_user='alice'/>\
                     <review state='accepted' by_group='qam-kernel'/>",
                ),
                200,
            )
            .await;

            let (res, lines) = approve(&server).await;

            res.unwrap();
            assert_eq!(
                lines,
                [
                    format!("approved {ID}"),
                    "still open: review by user alice".to_owned(),
                ]
            );
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_failed_re_read_still_reports_the_approval_and_never_the_all_clear() {
            let server = obs(read().respond_with(ResponseTemplate::new(503)), 200).await;

            let (res, lines) = approve(&server).await;

            res.unwrap();
            assert_eq!(
                lines,
                [format!(
                    "approved {ID}; could not re-read its reviews \
                     (OBS API returned 503 for {}/request/70000), check them",
                    server.uri()
                )]
            );
            assert_eq!(
                count(&server, "POST").await,
                1,
                "the approval is not retried"
            );
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_transport_error_on_the_re_read_still_reports_the_approval() {
            let reset =
                |_: &wiremock::Request| std::io::Error::from(std::io::ErrorKind::ConnectionReset);
            let server = obs(read().respond_with_err(reset), 200).await;

            let (res, lines) = approve(&server).await;

            res.unwrap();
            assert_eq!(lines.len(), 1, "{lines:?}");
            let cause = lines[0]
                .strip_prefix(&format!("approved {ID}; could not re-read its reviews ("))
                .and_then(|rest| rest.strip_suffix("), check them"))
                .unwrap_or_else(|| panic!("{lines:?}"));
            assert!(
                !cause.is_empty() && !cause.contains("OBS API returned"),
                "{cause}"
            );
            assert_eq!(
                count(&server, "POST").await,
                1,
                "the approval is not retried"
            );
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_failed_approval_makes_no_re_read() {
            let server = obs(after(""), 500).await;

            let (res, lines) = approve(&server).await;

            assert!(
                matches!(&res, Err(CommandError::Other(m)) if m.starts_with("obs approve failed")),
                "{res:?}"
            );
            assert!(lines.is_empty(), "{lines:?}");
            let verbs: Vec<String> = server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .map(|r| r.method.to_string())
                .collect();
            let accept = verbs.iter().position(|v| v == "POST").expect("the accept");
            assert!(
                !verbs[accept..].iter().any(|v| v == "GET"),
                "no read after the failed accept: {verbs:?}"
            );
        }

        /// The approval changed the reviews the stored read saw, so it goes
        /// whether or not the re-read worked. Mutation caught: the snapshot
        /// left in place, or dropped only when the re-read succeeds.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn an_approval_drops_the_stored_review_read() {
            use mtui_datasources::obs::gate::{RequestGate, ReviewOverview};

            for re_read in [after(""), read().respond_with(ResponseTemplate::new(503))] {
                let server = obs(re_read, 200).await;
                let (mut session, _buf) = session_with_hosts(ID, &["h1"], "ok");
                session.config.obs_api_url = server.uri();
                let dir = tempfile::tempdir().unwrap();
                let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &server));
                open_groups::store(
                    &mut session,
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
                assert!(session.metadata().base().review_snapshot.is_some());

                Approve
                    .call(&mut session, &matches(&Approve, &[]))
                    .await
                    .unwrap();

                assert!(session.metadata().base().review_snapshot.is_none());
            }
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_refused_approval_makes_no_re_read() {
            // alice holds no review, so the preflight refuses on its one read.
            let server = MockServer::start().await;
            read()
                .respond_with(ResponseTemplate::new(200).set_body_string(
                    "<request id='70000'><state name='review'/>\
                     <review state='new' by_group='qam-kernel'/></request>",
                ))
                .mount(&server)
                .await;

            let (res, lines) = approve(&server).await;

            assert!(
                matches!(&res, Err(CommandError::Other(m)) if m.contains("not assigned")),
                "{res:?}"
            );
            assert!(lines.is_empty(), "{lines:?}");
            assert_eq!(count(&server, "POST").await, 0);
            assert_eq!(count(&server, "GET").await, 1, "only the preflight read");
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_hostile_group_name_cannot_forge_a_line() {
            let server = obs(
                after(&format!(
                    "<review state='new' by_group='qam-x&#27;[2J&#10;no QA review left open on {ID}'/>"
                )),
                200,
            )
            .await;

            let (res, lines) = approve(&server).await;

            res.unwrap();
            assert_eq!(
                lines,
                [
                    format!("approved {ID}"),
                    format!("still open: review by group qam-x no QA review left open on {ID}"),
                ]
            );
        }

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn a_long_list_is_bounded() {
            let reviews: String = (0..15)
                .map(|i| format!("<review state='new' by_group='qam-g{i}'/>"))
                .collect();
            let server = obs(after(&reviews), 200).await;

            let (res, lines) = approve(&server).await;

            res.unwrap();
            let mut want = vec![format!("approved {ID}")];
            want.extend((0..10).map(|i| format!("still open: review by group qam-g{i}")));
            want.push("still open: 5 more".to_owned());
            assert_eq!(lines, want);
        }
    }

    /// The OBS arm of `approve` with `[report] approve_check`: the copy the
    /// verdict gate reads is checked under the loaded workflow.
    mod obs_content_check {
        use wiremock::matchers::{method, path as wpath};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        use super::*;
        use crate::commands::testkit::NoOscrc;
        use crate::commands::testkit::teregen::{
            decided_document_json, warnings_only, write_oscrc,
        };
        use mtui_types::Workflow;
        use mtui_types::report_document::Verdict;

        const ID: &str = "SUSE:Maintenance:1:56789";

        /// `alice` holds the accepted qam-sle review, so only the gate decides.
        const REQUEST: &str = "<request id='56789'><state name='review'/>\
             <review state='accepted' by_group='qam-sle'>\
             <history who='alice' when='2020-01-01T00:00:00'>\
             <description>Review got accepted</description></history></review></request>";

        /// One mock playing OBS and TeReGen, serving `doc` as the stored copy.
        async fn server(doc: String) -> MockServer {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(wpath("/request/56789"))
                .respond_with(ResponseTemplate::new(200).set_body_string(REQUEST))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(wpath("/request/56789"))
                .respond_with(ResponseTemplate::new(200).set_body_string("<status code='ok'/>"))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(wpath(format!("/reports/{ID}")))
                .respond_with(ResponseTemplate::new(200).set_body_string(doc))
                .mount(&server)
                .await;
            server
        }

        async fn approve(server: &MockServer, on: bool, workflow: Workflow) -> CommandResult {
            let dir = tempfile::tempdir().unwrap();
            let (mut session, _buf) = session_with_hosts(ID, &["h1"], "ok");
            session.config.obs_api_url = server.uri();
            session.config.teregen_api_v2 = server.uri();
            session.config.report_approve_check = on;
            session.metadata_mut().base_mut().workflow = workflow;
            let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), server));
            Approve.call(&mut session, &matches(&Approve, &[])).await
        }

        async fn posts(server: &MockServer) -> usize {
            server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|r| r.method == wiremock::http::Method::POST)
                .count()
        }

        /// Mutation caught: the OBS arm passing no workflow to the gate.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn an_unfinished_copy_is_refused_and_nothing_is_posted() {
            let doc = decided_document_json(ID, "maintenance", Some(Verdict::Passed), Some("ok"));
            let server = server(doc).await;
            let err = approve(&server, true, Workflow::Manual).await.unwrap_err();
            assert!(
                matches!(&err, CommandError::Other(m)
                    if m.starts_with("obs approve failed: ")
                        && m.contains("still owes 2 errors under the manual workflow")),
                "{err:?}"
            );
            assert_eq!(posts(&server).await, 0);
        }

        /// The same copy approves with the key off; a warnings-only copy
        /// approves with it on.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn the_key_off_or_warnings_only_approve() {
            let doc = decided_document_json(ID, "maintenance", Some(Verdict::Passed), Some("ok"));
            let off = server(doc).await;
            approve(&off, false, Workflow::Manual).await.unwrap();
            assert_eq!(posts(&off).await, 1);

            let warned = server(warnings_only(ID, "maintenance")).await;
            approve(&warned, true, Workflow::Auto).await.unwrap();
            assert_eq!(posts(&warned).await, 1);
        }
    }
}
