//! The `openqa_jobs` command — list the individual openQA jobs for an update.

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use clap::{Arg, ArgAction, ArgMatches};
use futures::stream::{self, StreamExt};
use mtui_datasources::oqa_search as oqa;
use tokio_util::sync::CancellationToken;

use super::row_budget::{add_window_args, crush, window};
use crate::command::{Command, Scope};
use crate::commands::support::{
    one_line, openqa_client_err, require_update, resolve_dashboard_key, session_http,
    session_openqa_transport, template_completion,
};
use crate::display::sanitize_line;
use crate::error::{CommandError, CommandResult};
use crate::session::Session;

/// openQA results that count as "not a failure" for the `--failed` filter.
const PASSING: &[&str] = &["passed", "softfailed"];
/// openQA results that are neutral (neither pass nor fail).
const NEUTRAL: &[&str] = &["obsoleted", "skipped"];
/// Whether a job has not finished. `--failed` must not count these as failures;
/// they are surfaced separately as "N still pending".
fn is_pending(job: &oqa::JobResult) -> bool {
    !job.is_finished()
}

/// Whether a job finished red: the rows `--failed` keeps.
fn is_failed(job: &oqa::JobResult) -> bool {
    !is_pending(job)
        && !PASSING.contains(&job.result.as_str())
        && !NEUTRAL.contains(&job.result.as_str())
}

/// Failed modules named on a red row before the rest is folded into `+N`.
const SHOWN_MODULES: usize = 5;
/// Characters of a module name kept on a row.
const MODULE_NAME_LIMIT: usize = 80;
/// Characters of openQA's reason kept on a row.
const REASON_LIMIT: usize = 200;
/// Scenario histories read at once.
const HISTORY_CONCURRENCY: usize = 4;
/// Wall-clock budget for every history read of one call.
const HISTORY_BUDGET: Duration = Duration::from_secs(120);
/// Characters of a build name kept on a history line.
const BUILD_NAME_LIMIT: usize = 120;

/// Narrowing flags named in the truncation notice.
const JOBS_HINT: &str = "--failed/--arch/--test/--flavor/--version/--limit/--offset";

/// Row-budget severity: failed jobs (`failed`, `incomplete`,
/// `timeout_exceeded`, ...) outrank pending ones, which outrank passing and
/// neutral jobs, so the actionable rows survive a truncation.
fn anomaly_severity(job: &oqa::JobResult) -> u8 {
    if is_pending(job) {
        1
    } else if PASSING.contains(&job.result.as_str()) || NEUTRAL.contains(&job.result.as_str()) {
        0
    } else {
        2
    }
}

/// Compiles a shell-style glob (`*` and `?`) into an anchored regex.
fn glob_regex(glob: &str) -> Result<regex::Regex, regex::Error> {
    let pattern = regex::escape(glob).replace(r"\*", ".*").replace(r"\?", ".");
    regex::Regex::new(&format!("^{pattern}$"))
}

/// The `VERSION FLAVOR MACHINE` settings of a job, skipping empty ones.
fn job_settings(job: &oqa::JobResult) -> String {
    [&job.version, &job.flavor, &job.machine]
        .into_iter()
        .filter(|s| !s.is_empty())
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(" ")
}

/// The lines telling what the default listing leaves out: earlier attempts of
/// the listed scenarios, and jobs past the read limit.
fn fetch_notes(superseded: usize, complete: bool) -> Vec<String> {
    let mut notes = Vec::new();
    if superseded > 0 {
        let attempts = if superseded == 1 {
            "attempt"
        } else {
            "attempts"
        };
        notes.push(format!(
            "{superseded} earlier {attempts} not listed (--all lists every attempt)"
        ));
    }
    if !complete {
        notes.push(
            "…[not every job of this build could be read; older jobs may be missing]".to_string(),
        );
    }
    notes
}

/// Job ids grouped by result, in `--summary` print order.
#[derive(Debug, Default, PartialEq, Eq)]
struct IdSummary {
    /// Red results first, then passing, then neutral; alphabetical within each.
    results: Vec<(String, Vec<i64>)>,
    pending: Vec<i64>,
}

/// Groups `jobs` by result; ids ascend. `only_failed` drops finished non-red
/// jobs, never pending ones.
fn id_summary(jobs: &[oqa::JobResult], only_failed: bool) -> IdSummary {
    let mut by_result: BTreeMap<(u8, &str), Vec<i64>> = BTreeMap::new();
    let mut pending = Vec::new();
    for j in jobs {
        if is_pending(j) {
            pending.push(j.job_id);
            continue;
        }
        let class = if is_failed(j) {
            0
        } else if PASSING.contains(&j.result.as_str()) {
            1
        } else {
            2
        };
        if only_failed && class != 0 {
            continue;
        }
        by_result
            .entry((class, j.result.as_str()))
            .or_default()
            .push(j.job_id);
    }
    pending.sort_unstable();
    let results = by_result
        .into_iter()
        .map(|((_, result), mut ids)| {
            ids.sort_unstable();
            (result.to_owned(), ids)
        })
        .collect();
    IdSummary { results, pending }
}

/// `label (n): id, id, …` — `n` is always the number of ids on the line.
fn id_line(label: &str, ids: &[i64]) -> String {
    let label = sanitize_line(label);
    let label = if label.is_empty() { "?" } else { &label };
    let list = ids
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    format!("{label} ({}): {list}", ids.len())
}

/// Lists the individual openQA jobs for the loaded update's incident build.
///
/// It lists the newest non-obsoleted job of each scenario by default, as
/// openQA's `latest=1` does; `--all` lists every attempt. `--failed`
/// shows only genuinely failed jobs (pending/unfinished jobs are excluded and
/// reported as "N still pending"), and `--arch`, `--test` (glob), `--flavor`
/// and `--version` narrow by job settings. The listing is paged with
/// `--offset`/`--limit` and capped by the shared row budget, keeping failed,
/// then pending jobs ahead of passing ones. Each red row ends with its failed
/// modules from the same listing; `--history N` adds a line under each printed
/// red row telling how its scenario did on the newest `N` other builds.
/// `--summary` prints, instead of the rows, every listed job id grouped by result.
/// Requires a loaded update.
pub struct OpenQAJobs;

#[async_trait]
impl Command for OpenQAJobs {
    fn name(&self) -> &'static str {
        "openqa_jobs"
    }

    fn about(&self) -> Option<&'static str> {
        Some(
            "Lists the individual openQA jobs for the loaded update's incident build; red \
             jobs name their failed modules, and --history N shows how each red job's \
             scenario did on other builds.",
        )
    }

    fn scope(&self) -> Scope {
        Scope::Fanout
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        let cmd = cmd
            .arg(Arg::new("all").long("all").action(ArgAction::SetTrue).help(
                "list every attempt: earlier runs of a retriggered scenario and \
                     obsoleted jobs too (default: the newest non-obsoleted job of each scenario)",
            ))
            .arg(
                Arg::new("failed")
                    .long("failed")
                    .action(ArgAction::SetTrue)
                    .help("show only genuinely failed jobs (pending/unfinished excluded)"),
            )
            .arg(
                Arg::new("arch")
                    .long("arch")
                    .value_name("ARCH")
                    .help("only jobs for this architecture"),
            )
            .arg(Arg::new("test").long("test").value_name("GLOB").help(
                "only jobs whose test name matches this glob (* and ?), e.g. '*incidentinstall*'",
            ))
            .arg(
                Arg::new("flavor")
                    .long("flavor")
                    .value_name("FLAVOR")
                    .help("only jobs with this FLAVOR setting"),
            )
            .arg(
                Arg::new("version")
                    .long("version")
                    .value_name("VERSION")
                    .help("only jobs with this VERSION setting, e.g. 15-SP6"),
            )
            .arg(
                Arg::new("history")
                    .long("history")
                    .value_name("N")
                    .value_parser(
                        clap::builder::RangedU64ValueParser::<usize>::new()
                            .range(0..=oqa::MAX_HISTORY_BUILDS as u64),
                    )
                    .default_value("0")
                    .help(
                        "under each listed red job, how its scenario did on the newest N \
                         other builds (0-50, default 0: off)",
                    ),
            )
            .arg(
                Arg::new("summary")
                    .long("summary")
                    .action(ArgAction::SetTrue)
                    .help(
                        "instead of the rows, one line per result with its count and every \
                         job id, e.g. \"failed (2): 11, 12\"; not with --limit/--offset/--history",
                    ),
            );
        add_window_args(cmd)
            .arg(
                Arg::new("url_openqa")
                    .long("url-openqa")
                    .value_name("URL")
                    .help("Override openQA URL (default: config openqa_instance)"),
            )
            .arg(
                Arg::new("url_dashboard_qam")
                    .long("url-dashboard-qam")
                    .value_name("URL")
                    .help("Override QAM Dashboard base URL (default: derived from config)"),
            )
    }

    fn complete(&self, session: &Session, text: &str, _line: &str) -> Vec<String> {
        let mut out: Vec<String> = [
            "--all",
            "--failed",
            "--arch",
            "--test",
            "--flavor",
            "--version",
            "--history",
            "--summary",
            "--limit",
            "--offset",
            "--url-openqa",
            "--url-dashboard-qam",
        ]
        .iter()
        .filter(|f| f.starts_with(text))
        .map(|s| (*s).to_owned())
        .collect();
        out.extend(template_completion(session, text));
        out
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        let rrid = require_update(session)?;

        let every_attempt = args.get_flag("all");
        let only_failed = args.get_flag("failed");
        let arch_filter = args.get_one::<String>("arch").cloned();
        let test_filter = args
            .get_one::<String>("test")
            .map(|glob| {
                glob_regex(glob)
                    .map_err(|e| CommandError::Other(format!("invalid --test glob {glob:?}: {e}")))
            })
            .transpose()?;
        let flavor_filter = args.get_one::<String>("flavor").cloned();
        let version_filter = args.get_one::<String>("version").cloned();
        let history = args.get_one::<usize>("history").copied().unwrap_or(0);
        let summary = args.get_flag("summary");
        let windowed = ["limit", "offset"]
            .iter()
            .any(|a| args.get_one::<usize>(a).is_some_and(|n| *n > 0));
        if summary && (windowed || history > 0) {
            return Err(CommandError::Other(
                "--summary names every job id; it cannot be combined with --limit, --offset \
                 or --history"
                    .to_owned(),
            ));
        }

        let url_openqa = args
            .get_one::<String>("url_openqa")
            .cloned()
            .unwrap_or_else(|| session.config.openqa_instance.clone());
        let url_dashboard_qam = args
            .get_one::<String>("url_dashboard_qam")
            .cloned()
            .unwrap_or_else(|| {
                session
                    .config
                    .qem_dashboard_api
                    .trim_end_matches('/')
                    .strip_suffix("/api")
                    .unwrap_or(session.config.qem_dashboard_api.trim_end_matches('/'))
                    .to_owned()
            });

        let http = session_http(session)?;
        let openqa_transport = session_openqa_transport(session)?;
        let oqa_client = mtui_datasources::openqa::build_openqa_client_with_transport(
            openqa_transport,
            &url_openqa,
        )
        .map_err(openqa_client_err)?;

        // The incident id is the maintenance id, but SLFO's is not an integer
        // ("1.2"), so fall back to the review id there. As `openqa_overview`.
        let effective_incident_id = if rrid.maintenance_id.parse::<i64>().is_ok() {
            rrid.maintenance_id.clone()
        } else {
            rrid.review_id.to_string()
        };

        let source = session.metadata().update_source();
        let pr_url = session.metadata().base().giteapr.clone();
        let key = resolve_dashboard_key(
            &http,
            &url_dashboard_qam,
            &effective_incident_id,
            source,
            pr_url.as_deref(),
        )
        .await?;
        let info = match oqa::incident_info(&http, &url_dashboard_qam, &key).await {
            Ok(v) => v,
            Err(e) => {
                return Err(CommandError::Other(format!(
                    "QEM Dashboard query failed: {e}"
                )));
            }
        };
        let build = info.build.clone();

        let fetched = match oqa::incident_jobs(&oqa_client, &build, every_attempt).await {
            Ok(j) => j,
            Err(e) => {
                return Err(CommandError::Other(format!(
                    "openQA jobs query failed: {e}"
                )));
            }
        };
        let matches = |j: &oqa::JobResult| {
            arch_filter.as_ref().is_none_or(|a| &j.arch == a)
                && test_filter.as_ref().is_none_or(|t| t.is_match(&j.test))
                && flavor_filter.as_ref().is_none_or(|f| &j.flavor == f)
                && version_filter.as_ref().is_none_or(|v| &j.version == v)
        };
        let mut jobs = fetched.jobs;
        jobs.retain(|j| matches(j));
        // Counted before `--failed` filters them out, so the message reflects
        // reality regardless of the active filter.
        let pending_count = jobs.iter().filter(|j| is_pending(j)).count();
        let ids = summary.then(|| {
            let prefix = jobs.first().map(|j| {
                j.url
                    .strip_suffix(&j.job_id.to_string())
                    .unwrap_or(&j.url)
                    .to_owned()
            });
            (id_summary(&jobs, only_failed), prefix)
        });
        if only_failed {
            jobs.retain(is_failed);
        }
        // Earlier attempts the same filters would have listed.
        let superseded = fetched
            .superseded
            .iter()
            .filter(|j| matches(j) && (!only_failed || is_failed(j)))
            .count();
        let notes = fetch_notes(superseded, fetched.complete);

        if let Some((ids, prefix)) = ids {
            print_id_summary(session, &build, &ids, prefix.as_deref(), &notes);
            return Ok(());
        }

        if jobs.is_empty() {
            let msg = session.display.yellow(&format!(
                "No openQA jobs for build \"{}\"",
                sanitize_line(&build)
            ));
            session.display.println(&msg);
            if pending_count > 0 {
                let pending = session
                    .display
                    .yellow(&format!("{pending_count} still pending"));
                session.display.println(&pending);
            }
            for note in &notes {
                session.display.println(note);
            }
            return Ok(());
        }

        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for j in &jobs {
            *counts.entry(j.result.clone()).or_default() += 1;
        }
        let summary = counts
            .iter()
            .map(|(k, v)| format!("{}={v}", sanitize_line(k)))
            .collect::<Vec<_>>()
            .join(", ");
        let total = jobs.len();

        // Header counts cover the full filtered set; only the listing is
        // windowed (--offset/--limit) and then crushed to the row budget, as
        // in `list_refhosts`.
        let windowed = window(args, jobs);
        let crushed = crush(windowed, |j| j.url.clone(), anomaly_severity);
        let reads = if history == 0 {
            HistoryReads::default()
        } else {
            let (client, own_builds) = (&oqa_client, &info.builds);
            read_histories(
                red_scenarios(&crushed.kept),
                |scenario| async move {
                    let read = oqa::scenario_history(client, &scenario, own_builds, history)
                        .await
                        .map_err(HistoryError::Lookup);
                    (scenario, read)
                },
                &session.cancel_token(),
                HISTORY_BUDGET,
            )
            .await
        };
        let verdict = history_verdict(&reads);
        match &verdict {
            Err(CommandError::Other(msg)) => {
                let warning = session.display.red(&format!("warning: {msg}"));
                session.display.println(&warning);
            }
            Err(CommandError::Cancelled(msg)) => {
                let warning = session.display.yellow(&format!("warning: {msg}"));
                session.display.println(&warning);
            }
            _ => {}
        }
        session.display.println(&format!(
            "openQA jobs for build {} ({total}): {summary}",
            sanitize_line(&build)
        ));
        if pending_count > 0 {
            let pending = session
                .display
                .yellow(&format!("{pending_count} still pending"));
            session.display.println(&pending);
        }
        for note in &notes {
            session.display.println(note);
        }
        session.display.println("");

        for j in &crushed.kept {
            // Padded after cleaning; the width counts characters, not display columns.
            let shown = format!("{:<15}", sanitize_line(&j.result));
            let result = if is_pending(j) {
                session.display.yellow(&shown)
            } else if PASSING.contains(&j.result.as_str()) {
                session.display.green(&shown)
            } else if NEUTRAL.contains(&j.result.as_str()) {
                session.display.yellow(&shown)
            } else {
                session.display.red(&shown)
            };
            let arch = sanitize_line(&j.arch);
            let test = sanitize_line(&j.test);
            let settings = sanitize_line(&job_settings(j));
            let modules = failed_modules_cell(j);
            if settings.is_empty() {
                session
                    .display
                    .println(&format!("  {result} {arch:<8} {test}  {}{modules}", j.url));
            } else {
                session.display.println(&format!(
                    "  {result} {arch:<8} {test}  [{settings}]  {}{modules}",
                    j.url
                ));
            }
            if let Some(line) = history_line(j, &reads.reads) {
                session.display.println(&line);
            }
        }
        if let Some(notice) = crushed.notice(JOBS_HINT) {
            session.display.println(&notice);
        }
        verdict
    }
}

/// Prints the `--summary` report: header and `notes`, one line per result, then
/// the pending line.
fn print_id_summary(
    session: &mut Session,
    build: &str,
    ids: &IdSummary,
    prefix: Option<&str>,
    notes: &[String],
) {
    let build = sanitize_line(build);
    let pending = (!ids.pending.is_empty()).then(|| id_line("still pending", &ids.pending));
    if ids.results.is_empty() {
        let what = if pending.is_some() { "finished " } else { "" };
        let msg = session
            .display
            .yellow(&format!("No {what}openQA jobs for build \"{build}\""));
        session.display.println(&msg);
        for line in pending.iter().chain(notes) {
            session.display.println(line);
        }
        return;
    }
    let total: usize = ids.results.iter().map(|(_, v)| v.len()).sum();
    let results = ids.results.len();
    session.display.println(&format!(
        "openQA job ids for build {build}: {total} finished job{} in {results} result{}; job URL: {}<id>",
        if total == 1 { "" } else { "s" },
        if results == 1 { "" } else { "s" },
        prefix.unwrap_or_default()
    ));
    for note in notes {
        session.display.println(note);
    }
    for (result, job_ids) in &ids.results {
        session.display.println(&id_line(result, job_ids));
    }
    if let Some(line) = pending {
        session.display.println(&line);
    }
}

/// What ends a red row: its failed modules, or why there is none. Empty for
/// any other row.
fn failed_modules_cell(job: &oqa::JobResult) -> String {
    if !is_failed(job) {
        return String::new();
    }
    match &job.failed_modules {
        None => "  failed modules: unknown (the listing carries no module list)".to_owned(),
        Some(names) if names.is_empty() => match &job.reason {
            None => "  no failed module (reason not in the listing)".to_owned(),
            Some(reason) => {
                let reason = one_line(reason, Some(REASON_LIMIT));
                if reason.trim().is_empty() {
                    "  no failed module; openQA gives no reason".to_owned()
                } else {
                    format!("  no failed module: {reason}")
                }
            }
        },
        Some(names) => {
            let shown = names
                .iter()
                .take(SHOWN_MODULES)
                .map(|n| match one_line(n, Some(MODULE_NAME_LIMIT)) {
                    n if n.trim().is_empty() => "?".to_owned(),
                    n => n,
                })
                .collect::<Vec<_>>()
                .join(", ");
            let rest = names.len().saturating_sub(SHOWN_MODULES);
            if rest > 0 {
                format!("  failed modules: {shown} +{rest}")
            } else {
                format!("  failed modules: {shown}")
            }
        }
    }
}

/// The distinct scenarios of the red rows among `rows`, each read once.
fn red_scenarios(rows: &[oqa::JobResult]) -> Vec<oqa::Scenario> {
    let mut scenarios: Vec<oqa::Scenario> = rows
        .iter()
        .filter(|j| is_failed(j))
        .map(oqa::JobResult::scenario)
        .collect();
    scenarios.sort();
    scenarios.dedup();
    scenarios
}

/// Why a scenario's history is missing.
#[derive(Debug, thiserror::Error)]
enum HistoryError {
    /// openQA could not be read.
    #[error("lookup failed: {0}")]
    Lookup(#[from] mtui_datasources::OqaSearchError),
    /// The call's time budget ran out first.
    #[error("lookup failed: time budget of {0:?} exceeded")]
    TimeBudget(Duration),
    /// The session was cancelled first.
    #[error("not read: cancelled")]
    Cancelled,
}

/// A scenario's history, or why it is missing.
type HistoryRead = Result<oqa::ScenarioHistory, HistoryError>;

/// The outcome of [`read_histories`].
#[derive(Debug, Default)]
struct HistoryReads {
    /// One entry per scenario asked for.
    reads: BTreeMap<oqa::Scenario, HistoryRead>,
    /// Whether the session's cancel stopped the reads.
    cancelled: bool,
}

/// Reads the history of each scenario with `read`, at most
/// [`HISTORY_CONCURRENCY`] at a time and within `budget`. A scenario still
/// unread when the budget runs out is a failed lookup; one still unread at a
/// cancel is marked cancelled, and what was read is kept.
async fn read_histories<F, Fut>(
    scenarios: Vec<oqa::Scenario>,
    read: F,
    cancel: &CancellationToken,
    budget: Duration,
) -> HistoryReads
where
    F: FnMut(oqa::Scenario) -> Fut,
    Fut: std::future::Future<Output = (oqa::Scenario, HistoryRead)>,
{
    if scenarios.is_empty() {
        return HistoryReads::default();
    }
    let mut reads = stream::iter(scenarios.clone())
        .map(read)
        .buffer_unordered(HISTORY_CONCURRENCY);
    let deadline = tokio::time::sleep(budget);
    tokio::pin!(deadline);
    let mut done = BTreeMap::new();
    let mut cancelled = false;
    loop {
        tokio::select! {
            // Cancel first, so a cancelled token sends no request.
            biased;
            () = cancel.cancelled() => {
                cancelled = true;
                break;
            }
            () = &mut deadline => break,
            next = reads.next() => match next {
                Some((scenario, history)) => {
                    done.insert(scenario, history);
                }
                None => break,
            },
        }
    }
    for scenario in scenarios {
        done.entry(scenario).or_insert_with(|| {
            Err(if cancelled {
                HistoryError::Cancelled
            } else {
                HistoryError::TimeBudget(budget)
            })
        });
    }
    HistoryReads {
        reads: done,
        cancelled,
    }
}

/// How the history reads end the command: a lookup that failed or ran out of
/// time fails it, and outranks a cancel that came after it; a cancel alone
/// ends it cancelled.
fn history_verdict(reads: &HistoryReads) -> CommandResult {
    let scenarios = reads.reads.len();
    let count = |unread: fn(&HistoryError) -> bool| {
        reads
            .reads
            .values()
            .filter(|r| r.as_ref().err().is_some_and(unread))
            .count()
    };
    let failed = count(|e| matches!(e, HistoryError::Lookup(_) | HistoryError::TimeBudget(_)));
    if failed > 0 {
        return Err(CommandError::Other(format!(
            "history of {failed} of {scenarios} scenarios could not be read"
        )));
    }
    if reads.cancelled {
        let not_read = count(|e| matches!(e, HistoryError::Cancelled));
        return Err(CommandError::Cancelled(format!(
            "history reads cancelled; {not_read} of {scenarios} scenarios not read"
        )));
    }
    Ok(())
}

/// The indented line under a red row telling how its scenario did on other
/// builds, `None` for any other row or without `--history`.
fn history_line(
    job: &oqa::JobResult,
    histories: &BTreeMap<oqa::Scenario, HistoryRead>,
) -> Option<String> {
    if !is_failed(job) {
        return None;
    }
    let scenario = job.scenario();
    let history = match histories.get(&scenario)? {
        Ok(history) => history,
        Err(e) => {
            return Some(format!(
                "      history: {}",
                one_line(&e.to_string(), Some(REASON_LIMIT))
            ));
        }
    };
    let without_build = match history.jobs_without_build {
        0 => String::new(),
        n => format!("; {n} jobs without a build"),
    };
    let Some(newest) = history.builds.first() else {
        let unread = if history.complete {
            ""
        } else {
            "; not every job could be read"
        };
        return Some(format!(
            "      other builds: none ({}; {} jobs read{without_build}{unread})",
            one_line(&scenario.to_string(), Some(REASON_LIMIT)),
            history.jobs_read
        ));
    };
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for b in &history.builds {
        *counts.entry(one_line(&b.result, None)).or_default() += 1;
    }
    // Passing results first, then the failures, as openQA's overview does.
    let mut counts: Vec<(String, usize)> = counts.into_iter().collect();
    counts.sort_by_key(|(r, _)| PASSING.iter().position(|p| p == r).unwrap_or(PASSING.len()));
    let counts = counts
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(", ");
    let unread = if history.complete {
        ""
    } else {
        " (not every job could be read)"
    };
    Some(format!(
        "      other builds {}{unread}: {counts}; newest: {} {} {}{without_build}",
        history.builds.len(),
        one_line(&newest.build, Some(BUILD_NAME_LIMIT)),
        one_line(&newest.result, None),
        mtui_datasources::sanitize_url(&newest.url),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testkit::{empty_session, matches, session_with_hosts};
    use wiremock::matchers::{
        header, header_exists, method, path, query_param, query_param_is_missing,
    };
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn name_and_fanout_scope() {
        assert_eq!(OpenQAJobs.name(), "openqa_jobs");
        assert_eq!(OpenQAJobs.scope(), Scope::Fanout);
    }

    #[test]
    fn completion_offers_flags_and_templates() {
        let (session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let out = OpenQAJobs.complete(&session, "--f", "");
        assert_eq!(out, vec!["--failed", "--flavor"]);
    }

    #[tokio::test]
    async fn errors_when_no_report_loaded() {
        let (mut session, _buf) = empty_session();
        let args = matches(&OpenQAJobs, &[]);
        let err = OpenQAJobs.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(_)));
    }

    /// Mounts a dashboard build lookup + an openQA jobs list on one server.
    async fn server_with_jobs(jobs: serde_json::Value) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/incident_settings/1"))
            .and(query_param("project", "SUSE:Maintenance:1"))
            .and(query_param("type", "smelt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"settings": {"BUILD": "BUILD-42", "DISTRI": "sle", "VERSION": "15-SP5"}}
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/jobs"))
            .and(query_param("build", "BUILD-42"))
            .and(query_param_is_missing("before"))
            .respond_with(ResponseTemplate::new(200).set_body_json(jobs))
            .mount(&server)
            .await;
        // Every job is on the first page; the next one is empty.
        Mock::given(method("GET"))
            .and(path("/api/v1/jobs"))
            .and(|req: &wiremock::Request| req.url.query_pairs().any(|(k, _)| k == "before"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "jobs": [] })),
            )
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn lists_jobs_with_summary() {
        let server = server_with_jobs(serde_json::json!({
            "jobs": [
                {"id": 1, "test": "install", "arch": "x86_64", "result": "passed", "state": "done", "clone_id": null},
                {"id": 2, "test": "boot", "arch": "x86_64", "result": "failed", "state": "done", "clone_id": null},
            ]
        }))
        .await;

        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(
            &OpenQAJobs,
            &[
                "--url-dashboard-qam",
                &server.uri(),
                "--url-openqa",
                &server.uri(),
            ],
        );
        OpenQAJobs.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("openQA jobs for build BUILD-42 (2)"), "{out}");
        assert!(out.contains("failed=1"), "{out}");
        assert!(out.contains("passed=1"), "{out}");
        assert!(out.contains("install"), "{out}");
        assert!(!out.contains("still pending"), "{out}");
        // Jobs without settings print no empty `[]`.
        assert!(!out.contains("[]"), "{out}");
    }

    #[tokio::test]
    async fn git_update_queries_the_dashboard_with_its_pr_repository() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/incident_settings/1"))
            .and(query_param("project", "products/SLFO"))
            .and(query_param("type", "git"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"settings": {"BUILD": "BUILD-42", "DISTRI": "sle", "VERSION": "16.0"}}
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/jobs"))
            .and(query_param("build", "BUILD-42"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "jobs": [{"id": 1, "test": "install", "arch": "x86_64", "result": "passed", "state": "done", "clone_id": null}]
            })))
            .mount(&server)
            .await;

        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let base = session.metadata_mut().base_mut();
        base.update_source = mtui_types::UpdateSource::Git;
        base.giteapr = Some("https://src.suse.de/products/SLFO/pulls/1".to_owned());
        let args = matches(
            &OpenQAJobs,
            &[
                "--url-dashboard-qam",
                &server.uri(),
                "--url-openqa",
                &server.uri(),
            ],
        );
        OpenQAJobs.call(&mut session, &args).await.unwrap();
        assert!(buf.contents().contains("openQA jobs for build BUILD-42"));
    }

    #[tokio::test]
    async fn unidentifiable_incident_is_reported_not_queried() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/incidents"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;

        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        session.metadata_mut().base_mut().update_source = mtui_types::UpdateSource::Git;
        let args = matches(
            &OpenQAJobs,
            &[
                "--url-dashboard-qam",
                &server.uri(),
                "--url-openqa",
                &server.uri(),
            ],
        );
        let err = OpenQAJobs.call(&mut session, &args).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("could not identify incident 1 on the QEM Dashboard"),
            "{err}"
        );
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|r| r.url.path() == "/api/incidents"));
    }

    #[tokio::test]
    async fn failed_filter_drops_passing_jobs() {
        let server = server_with_jobs(serde_json::json!({
            "jobs": [
                {"id": 1, "test": "install", "arch": "x86_64", "result": "passed", "state": "done", "clone_id": null},
                {"id": 2, "test": "boot", "arch": "aarch64", "result": "failed", "state": "done", "clone_id": null},
            ]
        }))
        .await;

        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(
            &OpenQAJobs,
            &[
                "--failed",
                "--url-dashboard-qam",
                &server.uri(),
                "--url-openqa",
                &server.uri(),
            ],
        );
        OpenQAJobs.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("failed=1"), "{out}");
        assert!(
            !out.contains("passed="),
            "passing job should be filtered: {out}"
        );
        assert!(!out.contains("install"), "{out}");
    }

    /// `--failed` must not list unfinished jobs (`result:none`, non-terminal
    /// `state`) as failures, and must report them as pending.
    #[tokio::test]
    async fn failed_filter_excludes_pending_and_reports_count() {
        let server = server_with_jobs(serde_json::json!({
            "jobs": [
                {"id": 1, "test": "install", "arch": "x86_64", "result": "passed", "state": "done", "clone_id": null},
                {"id": 2, "test": "boot", "arch": "x86_64", "result": "failed", "state": "done", "clone_id": null},
                {"id": 3, "test": "kdump", "arch": "x86_64", "result": "none", "state": "scheduled", "clone_id": null},
            ]
        }))
        .await;

        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(
            &OpenQAJobs,
            &[
                "--failed",
                "--url-dashboard-qam",
                &server.uri(),
                "--url-openqa",
                &server.uri(),
            ],
        );
        OpenQAJobs.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("boot"), "{out}");
        assert!(out.contains("failed=1"), "{out}");
        assert!(
            !out.contains("kdump"),
            "pending job must not be listed as failed: {out}"
        );
        assert!(out.contains("1 still pending"), "{out}");
    }

    /// A 5xx on the dashboard build lookup surfaces as Err, not an empty Ok the
    /// MCP surface would render as a bare success.
    #[tokio::test]
    async fn dashboard_failure_returns_err() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(
            &OpenQAJobs,
            &[
                "--url-dashboard-qam",
                &server.uri(),
                "--url-openqa",
                &server.uri(),
            ],
        );
        let err = OpenQAJobs.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(_)));
    }

    /// The same for a 5xx on the openQA jobs query itself.
    #[tokio::test]
    async fn openqa_jobs_failure_returns_err() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/incident_settings/1"))
            .and(query_param("project", "SUSE:Maintenance:1"))
            .and(query_param("type", "smelt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"settings": {"BUILD": "BUILD-42", "DISTRI": "sle", "VERSION": "15-SP5"}}
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/jobs"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(
            &OpenQAJobs,
            &[
                "--url-dashboard-qam",
                &server.uri(),
                "--url-openqa",
                &server.uri(),
            ],
        );
        let err = OpenQAJobs.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(_)));
    }

    /// In the default listing a pending job is still shown and counted. Color is
    /// stripped under `ColorMode::Never`, so the yellow-vs-red branch runs for
    /// coverage but is not asserted on.
    #[tokio::test]
    async fn pending_job_listed_and_counted_in_default_listing() {
        let server = server_with_jobs(serde_json::json!({
            "jobs": [
                {"id": 1, "test": "kdump", "arch": "x86_64", "result": "none", "state": "running", "clone_id": null},
            ]
        }))
        .await;

        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(
            &OpenQAJobs,
            &[
                "--url-dashboard-qam",
                &server.uri(),
                "--url-openqa",
                &server.uri(),
            ],
        );
        OpenQAJobs.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("kdump"), "{out}");
        assert!(out.contains("1 still pending"), "{out}");
    }

    /// One openQA job as the jobs API returns it, with settings.
    fn job(
        id: i64,
        test: &str,
        result: &str,
        state: &str,
        settings: [&str; 3],
    ) -> serde_json::Value {
        let [flavor, version, machine] = settings;
        serde_json::json!({
            "id": id, "test": test, "result": result, "state": state, "clone_id": null,
            "settings": {"ARCH": "x86_64", "FLAVOR": flavor, "VERSION": version, "MACHINE": machine}
        })
    }

    /// Runs `openqa_jobs` with `extra` flags against `jobs`; returns stdout.
    async fn run_with(jobs: Vec<serde_json::Value>, extra: &[&str]) -> String {
        let server = server_with_jobs(serde_json::json!({ "jobs": jobs })).await;
        let uri = server.uri();
        let mut argv: Vec<&str> = extra.to_vec();
        argv.extend(["--url-dashboard-qam", &uri, "--url-openqa", &uri]);
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(&OpenQAJobs, &argv);
        OpenQAJobs.call(&mut session, &args).await.unwrap();
        buf.contents()
    }

    /// The build is the Dashboard's `BUILD`, and openQA lists every job posted
    /// with it, so each printed field is server text.
    #[tokio::test]
    async fn prints_the_build_and_job_fields_sanitized() {
        let build = "BUILD-\u{1b}[31m42\u{9b}2J\u{202e}\nforged";
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/incident_settings/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"settings": {"BUILD": build, "DISTRI": "sle", "VERSION": "15-SP5"}}
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/jobs"))
            .and(query_param("build", build))
            .and(query_param_is_missing("before"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"jobs": [{
                    "id": 1, "test": "bo\u{1b}[31mo\u{9b}2Jt\u{202e}\n  passed\tx",
                    "result": "failed\u{1b}[0m\u{9b}0m\u{202e}",
                    "state": "done", "clone_id": null,
                    "settings": {
                        "ARCH": "x86\u{1b}[2J\u{9b}1m_64\u{202e}", "FLAVOR": "Server\u{9d}0;title\u{7}",
                        "VERSION": "15-SP6", "MACHINE": "64bit\u{202e}"
                    }
                }]})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/jobs"))
            .and(query_param("before", "1"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "jobs": [] })),
            )
            .mount(&server)
            .await;

        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let uri = server.uri();
        let args = matches(
            &OpenQAJobs,
            &["--url-dashboard-qam", &uri, "--url-openqa", &uri],
        );
        OpenQAJobs.call(&mut session, &args).await.unwrap();
        assert_eq!(
            buf.contents(),
            format!(
                "openQA jobs for build BUILD-42 forged (1): failed=1\n\n\
                 \x20 failed          x86_64   boot   passed x  [15-SP6 Server 64bit]  {uri}/t1  \
                 failed modules: unknown (the listing carries no module list)\n"
            )
        );
    }

    /// Listed job rows (each carries its `/t<id>` URL).
    fn row_lines(out: &str) -> Vec<&str> {
        out.lines().filter(|l| l.contains("/t")).collect()
    }

    const DVD: [&str; 3] = ["Server-DVD-Incidents", "15-SP6", "64bit"];
    const MICRO: [&str; 3] = ["Micro-Incidents", "6.1", "64bit-2G"];

    #[test]
    fn glob_regex_matches_whole_name_with_wildcards() {
        let re = glob_regex("*incidentins?all*").unwrap();
        assert!(re.is_match("qam-incidentinstall"));
        assert!(re.is_match("incidentinstall-ha"));
        assert!(!re.is_match("install"));
        // Anchored: a pattern without wildcards matches the whole name only.
        assert!(
            !glob_regex("incidentinstall")
                .unwrap()
                .is_match("qam-incidentinstall")
        );
        assert!(
            !glob_regex("qam-*")
                .unwrap()
                .is_match("xqam-incidentinstall")
        );
        // Regex metacharacters in the glob are literal.
        let dot = glob_regex("a.b").unwrap();
        assert!(dot.is_match("a.b"));
        assert!(!dot.is_match("axb"));
    }

    #[test]
    fn severity_ranks_failed_over_pending_over_passing() {
        let mk = |result: &str, state: &str| {
            let mut job = oqa::JobResult::default();
            result.clone_into(&mut job.result);
            state.clone_into(&mut job.state);
            job
        };
        for failed in [
            "failed",
            "incomplete",
            "timeout_exceeded",
            "parallel_failed",
        ] {
            assert_eq!(anomaly_severity(&mk(failed, "done")), 2, "{failed}");
        }
        assert_eq!(anomaly_severity(&mk("none", "scheduled")), 1);
        for ok in ["passed", "softfailed", "obsoleted", "skipped"] {
            assert_eq!(anomaly_severity(&mk(ok, "done")), 0, "{ok}");
        }
    }

    /// `--test` keeps every matching job, passed ones included (#643).
    #[tokio::test]
    async fn test_glob_filter_keeps_matching_jobs_of_any_result() {
        let out = run_with(
            vec![
                job(1, "qam-incidentinstall", "passed", "done", DVD),
                job(2, "qam-incidentinstall-ha", "failed", "done", DVD),
                job(3, "mau-extratests", "failed", "done", DVD),
            ],
            &["--test", "*incidentinstall*"],
        )
        .await;
        assert_eq!(row_lines(&out).len(), 2, "{out}");
        assert!(out.contains("openQA jobs for build BUILD-42 (2)"), "{out}");
        assert!(!out.contains("mau-extratests"), "{out}");
    }

    /// `--flavor` and `--version` narrow by job settings, and every row shows
    /// the job's VERSION, FLAVOR and MACHINE (#643).
    #[tokio::test]
    async fn flavor_and_version_filters_and_rows_show_settings() {
        let jobs = vec![
            job(1, "dvd-test", "passed", "done", DVD),
            job(2, "micro-test", "passed", "done", MICRO),
        ];
        let out = run_with(jobs.clone(), &["--flavor", "Micro-Incidents"]).await;
        assert_eq!(row_lines(&out).len(), 1, "{out}");
        assert!(out.contains("micro-test"), "{out}");
        assert!(out.contains("[6.1 Micro-Incidents 64bit-2G]"), "{out}");

        let out = run_with(jobs, &["--version", "15-SP6"]).await;
        assert_eq!(row_lines(&out).len(), 1, "{out}");
        assert!(out.contains("dvd-test"), "{out}");
        assert!(out.contains("[15-SP6 Server-DVD-Incidents 64bit]"), "{out}");
    }

    /// `--offset`/`--limit` page any slice; windowing alone never prints a
    /// truncation notice, and the header still counts the full set (#643).
    #[tokio::test]
    async fn offset_and_limit_page_rows_without_notice() {
        let jobs: Vec<_> = (0..10)
            .map(|i| job(i, &format!("test-{i:02}"), "passed", "done", DVD))
            .collect();
        let out = run_with(jobs, &["--offset", "4", "--limit", "3"]).await;
        let rows = row_lines(&out);
        assert_eq!(rows.len(), 3, "{out}");
        assert!(rows[0].contains("test-04"), "{out}");
        assert!(rows[2].contains("test-06"), "{out}");
        assert!(out.contains("openQA jobs for build BUILD-42 (10)"), "{out}");
        assert!(!out.contains("truncated"), "{out}");
    }

    /// By default only the newest attempt of each scenario is listed and the
    /// earlier ones are counted; `--all` lists every attempt (#643).
    #[tokio::test]
    async fn default_lists_newest_attempt_and_all_lists_every_attempt() {
        let jobs = vec![
            job(1, "kdump", "failed", "done", DVD),
            job(2, "kdump", "failed", "done", DVD),
            job(3, "kdump", "passed", "done", DVD),
            job(4, "boot", "failed", "done", DVD),
            job(5, "boot", "obsoleted", "done", MICRO),
        ];
        let out = run_with(jobs.clone(), &[]).await;
        let rows = row_lines(&out);
        assert_eq!(rows.len(), 2, "{out}");
        assert!(rows.iter().any(|r| r.contains("/t3")), "{out}");
        assert!(rows.iter().any(|r| r.contains("/t4")), "{out}");
        assert!(out.contains("openQA jobs for build BUILD-42 (2)"), "{out}");
        assert!(
            out.contains("2 earlier attempts not listed (--all lists every attempt)"),
            "{out}"
        );

        assert!(!out.contains("not every job"), "{out}");

        let out = run_with(jobs, &["--all"]).await;
        assert_eq!(row_lines(&out).len(), 5, "{out}");
        assert!(!out.contains("earlier attempt"), "{out}");
    }

    /// An obsoleted newest job does not hide its scenario: the newest
    /// non-obsoleted attempt is listed, so `--failed` still shows the failure
    /// (#643 review).
    #[tokio::test]
    async fn obsoleted_newest_job_lists_the_newest_non_obsoleted_attempt() {
        let jobs = vec![
            job(1, "kdump", "passed", "done", DVD),
            job(2, "kdump", "failed", "done", DVD),
            job(3, "kdump", "obsoleted", "done", DVD),
        ];
        let out = run_with(jobs.clone(), &["--failed"]).await;
        let rows = row_lines(&out);
        assert_eq!(rows.len(), 1, "{out}");
        assert!(rows[0].contains("/t2"), "{out}");
        // The earlier attempt passed, so `--failed` does not count it.
        assert!(!out.contains("earlier attempt"), "{out}");

        // Without `--failed` it is counted; the obsoleted job never is.
        let out = run_with(jobs, &[]).await;
        assert_eq!(row_lines(&out).len(), 1, "{out}");
        assert!(out.contains("1 earlier attempt not listed"), "{out}");
    }

    /// A running newest attempt is the scenario's current state: `--failed`
    /// does not list the older failure it retries, and says the newest one is
    /// still pending and that an earlier attempt was left out.
    #[tokio::test]
    async fn pending_newest_attempt_hides_the_older_failure_from_failed() {
        let jobs = vec![
            job(1, "kdump", "failed", "done", DVD),
            job(2, "kdump", "none", "running", DVD),
        ];
        let out = run_with(jobs, &["--failed"]).await;
        assert!(row_lines(&out).is_empty(), "{out}");
        assert!(out.contains("1 still pending"), "{out}");
        assert!(out.contains("1 earlier attempt not listed"), "{out}");
    }

    /// A retriggered scenario whose newest attempt passed is not a failure:
    /// `--failed` finds nothing, and the note counts only the hidden failed
    /// attempts that match the other filters (#643).
    #[tokio::test]
    async fn failed_filter_counts_only_matching_hidden_attempts() {
        let jobs = vec![
            job(1, "kdump", "failed", "done", DVD),
            job(2, "kdump", "passed", "done", DVD),
            job(3, "other", "passed", "done", DVD),
            job(4, "other", "passed", "done", DVD),
        ];
        let out = run_with(jobs.clone(), &["--failed"]).await;
        assert!(row_lines(&out).is_empty(), "{out}");
        assert!(
            out.contains("1 earlier attempt not listed (--all lists every attempt)"),
            "{out}"
        );

        let out = run_with(jobs.clone(), &["--failed", "--all"]).await;
        assert_eq!(row_lines(&out).len(), 1, "{out}");

        let out = run_with(jobs, &["--test", "other"]).await;
        assert_eq!(row_lines(&out).len(), 1, "{out}");
        assert!(out.contains("1 earlier attempt not listed"), "{out}");
    }

    #[test]
    fn fetch_notes_say_what_is_left_out() {
        assert!(fetch_notes(0, true).is_empty());
        assert_eq!(
            fetch_notes(3, true),
            vec!["3 earlier attempts not listed (--all lists every attempt)"]
        );
        assert_eq!(
            fetch_notes(0, false),
            vec!["…[not every job of this build could be read; older jobs may be missing]"]
        );
    }

    /// Over the row budget, at most `ROW_CAP` rows plus one notice are
    /// printed, the header counts every match, and failed and pending jobs
    /// survive ahead of passing ones (#643).
    #[tokio::test]
    async fn row_budget_caps_listing_and_keeps_failed_and_pending() {
        use super::super::row_budget::ROW_CAP;

        let mut jobs: Vec<_> = (0..140)
            .map(|i| job(i, &format!("pass-{i:03}"), "passed", "done", DVD))
            .collect();
        jobs.extend((0..10).map(|i| job(200 + i, &format!("fail-{i}"), "failed", "done", DVD)));
        jobs.extend((0..5).map(|i| job(300 + i, &format!("pend-{i}"), "none", "running", DVD)));

        let out = run_with(jobs, &[]).await;
        let rows = row_lines(&out);
        assert!(rows.len() <= ROW_CAP, "{} rows", rows.len());
        assert!(
            out.contains("openQA jobs for build BUILD-42 (155)"),
            "{out}"
        );
        for i in 0..10 {
            assert!(out.contains(&format!("fail-{i}")), "fail-{i} dropped");
        }
        for i in 0..5 {
            assert!(out.contains(&format!("pend-{i}")), "pend-{i} dropped");
        }
        let notices: Vec<_> = out.lines().filter(|l| l.contains("…[truncated")).collect();
        assert_eq!(notices.len(), 1, "{out}");
        assert!(notices[0].contains("(15/15 anomalies kept)"), "{out}");
        assert!(notices[0].contains(JOBS_HINT), "{out}");
    }

    /// Clears `$OPENQA_API_KEY`/`$OPENQA_API_SECRET` for the guard's lifetime:
    /// `ruoqa` 0.2 resolves that pair *ahead of* `client.conf`, so a test
    /// asserting a `client.conf` credential must not see an ambient shell one.
    /// Only valid inside `#[serial(openqa_config_env)]`.
    struct ApiEnvGuard {
        prev_key: Option<std::ffi::OsString>,
        prev_secret: Option<std::ffi::OsString>,
    }

    impl ApiEnvGuard {
        #[allow(unsafe_code)]
        fn new() -> Self {
            let prev_key = std::env::var_os("OPENQA_API_KEY");
            let prev_secret = std::env::var_os("OPENQA_API_SECRET");
            // SAFETY: guarded by `#[serial(openqa_config_env)]`.
            unsafe {
                std::env::remove_var("OPENQA_API_KEY");
                std::env::remove_var("OPENQA_API_SECRET");
            }
            Self {
                prev_key,
                prev_secret,
            }
        }
    }

    impl Drop for ApiEnvGuard {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            // SAFETY: guarded by `#[serial(openqa_config_env)]`.
            unsafe {
                match self.prev_key.take() {
                    Some(v) => std::env::set_var("OPENQA_API_KEY", v),
                    None => std::env::remove_var("OPENQA_API_KEY"),
                }
                match self.prev_secret.take() {
                    Some(v) => std::env::set_var("OPENQA_API_SECRET", v),
                    None => std::env::remove_var("OPENQA_API_SECRET"),
                }
            }
        }
    }

    /// `openqa_jobs` authenticates when `client.conf` has credentials for the
    /// instance, rather than relying on openQA accepting an unauthenticated GET.
    #[tokio::test]
    #[serial_test::serial(openqa_config_env)]
    // `set_var`/`remove_var` are `unsafe` in edition 2024; `#[serial]` makes the
    // process-global mutation exclusive.
    #[allow(unsafe_code)]
    async fn authenticates_against_an_instance_requiring_x_api_hash() {
        let _env = ApiEnvGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/incident_settings/1"))
            .and(query_param("project", "SUSE:Maintenance:1"))
            .and(query_param("type", "smelt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"settings": {"BUILD": "BUILD-42", "DISTRI": "sle", "VERSION": "15-SP5"}}
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/jobs"))
            .and(header("X-API-Key", "MYKEY"))
            .and(header_exists("X-API-Hash"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"jobs": []})))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let host = server.uri();
        let host = host.split_once("://").map_or(host.as_str(), |(_, h)| h);
        std::fs::write(
            dir.path().join("client.conf"),
            format!("[{host}]\nkey = MYKEY\nsecret = MYSECRET\n"),
        )
        .unwrap();
        // SAFETY: serialised via `#[serial(openqa_config_env)]`.
        unsafe { std::env::set_var("OPENQA_CONFIG", dir.path()) };

        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(
            &OpenQAJobs,
            &[
                "--url-dashboard-qam",
                &server.uri(),
                "--url-openqa",
                &server.uri(),
            ],
        );
        let result = OpenQAJobs.call(&mut session, &args).await;
        // SAFETY: still inside that critical section.
        unsafe { std::env::remove_var("OPENQA_CONFIG") };
        result.unwrap();
        assert!(
            buf.contents().contains("No openQA jobs"),
            "{}",
            buf.contents()
        );
    }
    /// The empty-result line names the build too; it must not lean on `Debug`
    /// escaping, whose escape set is not a documented contract.
    #[tokio::test]
    async fn no_jobs_line_prints_the_build_sanitized() {
        let build = "B\u{1b}[31m\u{9b}2J\u{202e}\n1\t2";
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/incident_settings/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"settings": {"BUILD": build, "DISTRI": "sle", "VERSION": "15-SP5"}}
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/jobs"))
            .and(query_param("build", build))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "jobs": [] })),
            )
            .mount(&server)
            .await;
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let uri = server.uri();
        let args = matches(
            &OpenQAJobs,
            &["--url-dashboard-qam", &uri, "--url-openqa", &uri],
        );
        OpenQAJobs.call(&mut session, &args).await.unwrap();
        assert_eq!(buf.contents(), "No openQA jobs for build \"B 1 2\"\n");
    }

    /// The job URLs are built on the openQA client's base URL; a configured
    /// instance URL carrying credentials must not reach the output.
    #[tokio::test]
    async fn job_urls_carry_no_credential() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/incident_settings/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"settings": {"BUILD": "B1", "DISTRI": "sle", "VERSION": "15-SP5"}}
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/jobs"))
            .and(query_param_is_missing("before"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"jobs": [{
                    "id": 7, "test": "boot", "result": "passed", "state": "done",
                    "clone_id": null, "settings": {"ARCH": "x86_64"}
                }]})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/jobs"))
            .and(query_param("before", "7"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "jobs": [] })),
            )
            .mount(&server)
            .await;
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let uri = server.uri();
        let with_userinfo = uri.replace("http://", "http://alice:s3cret@");
        let args = matches(
            &OpenQAJobs,
            &["--url-dashboard-qam", &uri, "--url-openqa", &with_userinfo],
        );
        OpenQAJobs.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.ends_with(&format!("boot  {uri}/t7\n")), "{out:?}");
        assert!(!out.contains("alice") && !out.contains("s3cret"), "{out:?}");
    }

    /// `job` with extra top-level fields (`modules`, `reason`, ...).
    fn job_with(
        id: i64,
        test: &str,
        result: &str,
        state: &str,
        extra: serde_json::Value,
    ) -> serde_json::Value {
        let mut job = job(id, test, result, state, DVD);
        job.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        job
    }

    /// A `modules` list of `failed` modules named `names`, plus a passed one.
    fn failed(names: &[&str]) -> serde_json::Value {
        let mut modules: Vec<_> = names
            .iter()
            .map(|n| serde_json::json!({"name": n, "category": "c", "result": "failed"}))
            .collect();
        modules.push(serde_json::json!({"name": "boot", "category": "c", "result": "passed"}));
        serde_json::json!({ "modules": modules })
    }

    /// The listed row of the job with `id`.
    fn row_of(out: &str, id: i64) -> String {
        let suffix = format!("/t{id}");
        out.lines()
            .find(|l| l.split_whitespace().any(|w| w.ends_with(&suffix)))
            .unwrap_or_else(|| panic!("no row for t{id}: {out}"))
            .to_owned()
    }

    /// The text after a row's job URL.
    fn row_tail(out: &str, id: i64) -> String {
        let row = row_of(out, id);
        let suffix = format!("/t{id}");
        row[row.find(&suffix).unwrap() + suffix.len()..].to_owned()
    }

    /// Red rows end with their failed modules (five, then `+N`), or why there
    /// is none; passing and pending rows are unchanged; and no request is made
    /// beyond the build listing.
    #[tokio::test]
    async fn red_rows_name_failed_modules_from_the_listing() {
        let jobs = vec![
            job_with(
                1,
                "many",
                "failed",
                "done",
                failed(&["m1", "m2", "m3", "m4", "m5", "m6", "m7"]),
            ),
            job_with(2, "two", "failed", "done", failed(&["zypper_lr", "yast"])),
            job_with(
                3,
                "timeout",
                "timeout_exceeded",
                "done",
                serde_json::json!({"modules": [], "reason": "the reason openQA gives"}),
            ),
            job_with(
                4,
                "noreason",
                "incomplete",
                "done",
                serde_json::json!({"modules": []}),
            ),
            job_with(
                8,
                "emptyreason",
                "incomplete",
                "done",
                serde_json::json!({"modules": [], "reason": ""}),
            ),
            job_with(
                9,
                "nameless",
                "failed",
                "done",
                serde_json::json!({"modules": [{"category": "c", "result": "failed"}]}),
            ),
            job_with(5, "nolist", "failed", "done", serde_json::json!({})),
            job_with(6, "green", "passed", "done", failed(&["odd"])),
            job_with(7, "pending", "none", "running", failed(&["odd"])),
        ];
        let server = server_with_jobs(serde_json::json!({ "jobs": jobs })).await;
        let uri = server.uri();
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(
            &OpenQAJobs,
            &["--url-dashboard-qam", &uri, "--url-openqa", &uri],
        );
        OpenQAJobs.call(&mut session, &args).await.unwrap();
        let out = buf.contents();

        assert_eq!(row_tail(&out, 1), "  failed modules: m1, m2, m3, m4, m5 +2");
        assert_eq!(row_tail(&out, 2), "  failed modules: zypper_lr, yast");
        assert_eq!(
            row_tail(&out, 3),
            "  no failed module: the reason openQA gives"
        );
        assert_eq!(
            row_tail(&out, 4),
            "  no failed module (reason not in the listing)"
        );
        assert_eq!(
            row_tail(&out, 8),
            "  no failed module; openQA gives no reason"
        );
        assert_eq!(row_tail(&out, 9), "  failed modules: ?");
        assert_eq!(
            row_tail(&out, 5),
            "  failed modules: unknown (the listing carries no module list)"
        );
        assert_eq!(row_tail(&out, 6), "");
        assert_eq!(row_tail(&out, 7), "");
        let requests = server.received_requests().await.unwrap();
        assert!(
            requests
                .iter()
                .all(|r| r.url.path() == "/api/incident_settings/1"
                    || r.url.query_pairs().any(|(k, _)| k == "build")
                    || r.url.query_pairs().any(|(k, _)| k == "before")),
            "only the build listing is read: {requests:?}"
        );
    }

    /// Module names and reasons come from openQA: escape sequences, C1
    /// controls and bidi overrides are dropped before printing.
    #[tokio::test]
    async fn module_names_and_reasons_are_printed_without_controls() {
        let hostile = "a\u{1b}[31mb\u{9b}2Jc\u{202e}d\nnext";
        let out = run_with(
            vec![
                job_with(1, "mods", "failed", "done", failed(&[hostile])),
                job_with(
                    2,
                    "why",
                    "incomplete",
                    "done",
                    serde_json::json!({"modules": [], "reason": hostile}),
                ),
            ],
            &[],
        )
        .await;
        assert_eq!(row_tail(&out, 1), "  failed modules: abcd next");
        assert_eq!(row_tail(&out, 2), "  no failed module: abcd next");
        for bad in ['\u{1b}', '\u{9b}', '\u{202e}'] {
            assert!(!out.contains(bad), "{bad:?} printed: {out:?}");
        }
    }

    /// Module names and reasons are cut to a bounded length, so one row
    /// cannot grow without limit.
    #[tokio::test]
    async fn module_names_and_reasons_are_bounded() {
        let long = "x".repeat(1000);
        let out = run_with(
            vec![
                job_with(1, "mods", "failed", "done", failed(&[&long])),
                job_with(
                    2,
                    "why",
                    "incomplete",
                    "done",
                    serde_json::json!({"modules": [], "reason": long}),
                ),
            ],
            &[],
        )
        .await;
        let mark = mtui_types::sanitize::TRUNCATION_MARK;
        assert_eq!(
            row_tail(&out, 1),
            format!("  failed modules: {}{mark}", "x".repeat(MODULE_NAME_LIMIT))
        );
        assert_eq!(
            row_tail(&out, 2),
            format!("  no failed module: {}{mark}", "x".repeat(REASON_LIMIT))
        );
    }

    /// Mounts a scenario-history listing for test `test` on `server`: its first
    /// page is `jobs`; the follow-up page (with `before`) is the empty one
    /// `server_with_jobs` mounts.
    async fn mount_history(server: &MockServer, test: &str, jobs: Vec<serde_json::Value>) {
        Mock::given(method("GET"))
            .and(path("/api/v1/jobs"))
            .and(query_param_is_missing("build"))
            .and(query_param_is_missing("before"))
            .and(query_param("test", test))
            .and(query_param("flavor", DVD[0]))
            .and(query_param("version", DVD[1]))
            .and(query_param("machine", DVD[2]))
            .and(query_param("arch", "x86_64"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "jobs": jobs })),
            )
            .mount(server)
            .await;
    }

    /// A job of `test` in `build` as a history page lists it.
    fn other(id: i64, test: &str, build: &str, result: &str) -> serde_json::Value {
        let mut j = job(id, test, result, "done", DVD);
        j["settings"]["BUILD"] = build.into();
        j
    }

    /// History requests made by a run (no `build`, no `before`), by test.
    async fn history_requests(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| {
                r.url.path() == "/api/v1/jobs"
                    && !r
                        .url
                        .query_pairs()
                        .any(|(k, _)| k == "build" || k == "before")
            })
            .filter_map(|r| {
                r.url
                    .query_pairs()
                    .find(|(k, _)| k == "test")
                    .map(|(_, v)| v.into_owned())
            })
            .collect()
    }

    /// Runs `openqa_jobs` with `extra` against `server`; returns the result
    /// and stdout.
    async fn run_on(server: &MockServer, extra: &[&str]) -> (CommandResult, String) {
        let uri = server.uri();
        let mut argv: Vec<&str> = extra.to_vec();
        argv.extend(["--url-dashboard-qam", &uri, "--url-openqa", &uri]);
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(&OpenQAJobs, &argv);
        let result = OpenQAJobs.call(&mut session, &args).await;
        (result, buf.contents())
    }

    /// `--history N` adds one line under each red row: the update's own build
    /// left out, a retried build counted once, at most `N` builds, and a
    /// scenario shared by two rows read once.
    #[tokio::test]
    async fn history_line_counts_other_builds_of_each_red_scenario() {
        let server = server_with_jobs(serde_json::json!({ "jobs": [
            job_with(20, "boot", "failed", "done", failed(&["grub"])),
            job_with(10, "boot", "failed", "done", failed(&["grub"])),
            job_with(30, "install", "failed", "done", failed(&["zypper"])),
            job_with(40, "green", "passed", "done", serde_json::json!({"modules": []})),
        ]}))
        .await;
        mount_history(
            &server,
            "boot",
            vec![
                other(90, "boot", "BUILD-42", "failed"),
                other(80, "boot", "C", "failed"),
                other(70, "boot", "B", "passed"),
                other(60, "boot", "B", "failed"),
                other(50, "boot", "A", "incomplete"),
                other(45, "boot", "Z", "passed"),
            ],
        )
        .await;
        mount_history(
            &server,
            "install",
            vec![other(85, "install", "C", "passed")],
        )
        .await;

        let (result, out) = run_on(&server, &["--all", "--history", "3"]).await;
        result.unwrap();
        let lines: Vec<&str> = out.lines().collect();
        let below = |id: i64| {
            let row = row_of(&out, id);
            let at = lines.iter().position(|l| *l == row).unwrap();
            lines.get(at + 1).copied().unwrap_or_default().to_owned()
        };
        let uri = server.uri();
        let boot = format!(
            "      other builds 3: passed=1, failed=1, incomplete=1; newest: C failed {uri}/t80"
        );
        assert_eq!(below(20), boot);
        assert_eq!(below(10), boot);
        assert_eq!(
            below(30),
            format!("      other builds 1: passed=1; newest: C passed {uri}/t85")
        );
        assert!(!below(40).starts_with("      "), "{out}");
        let mut asked = history_requests(&server).await;
        asked.sort();
        assert_eq!(asked, vec!["boot", "install"]);
    }

    /// Without `--history` no scenario is read and no line is added.
    #[tokio::test]
    async fn history_is_off_by_default() {
        let server = server_with_jobs(serde_json::json!({ "jobs": [
            job_with(20, "boot", "failed", "done", failed(&["grub"])),
        ]}))
        .await;
        mount_history(&server, "boot", vec![other(80, "boot", "C", "failed")]).await;
        let (result, out) = run_on(&server, &[]).await;
        result.unwrap();
        assert!(history_requests(&server).await.is_empty());
        assert!(!out.contains("other builds"), "{out}");
    }

    /// `--history 1` reads the red row's scenario once: the route the
    /// default leaves alone is the one it uses.
    #[tokio::test]
    async fn history_one_reads_the_scenario_once() {
        let server = server_with_jobs(serde_json::json!({ "jobs": [
            job_with(20, "boot", "failed", "done", failed(&["grub"])),
        ]}))
        .await;
        mount_history(&server, "boot", vec![other(80, "boot", "C", "failed")]).await;
        let (result, out) = run_on(&server, &["--history", "1"]).await;
        result.unwrap();
        assert_eq!(history_requests(&server).await, vec!["boot"]);
        assert!(out.contains("other builds 1: failed=1"), "{out}");
    }

    /// A scenario no other build ran prints `none` with its filter and the
    /// jobs read, never an empty count.
    #[tokio::test]
    async fn scenario_without_other_builds_prints_none_and_jobs_read() {
        let server = server_with_jobs(serde_json::json!({ "jobs": [
            job_with(20, "boot", "failed", "done", failed(&["grub"])),
        ]}))
        .await;
        mount_history(
            &server,
            "boot",
            vec![other(90, "boot", "BUILD-42", "failed")],
        )
        .await;
        let (result, out) = run_on(&server, &["--history", "5"]).await;
        result.unwrap();
        let below: Vec<&str> = out.lines().skip_while(|l| !l.contains("/t20")).collect();
        assert_eq!(
            below[1],
            "      other builds: none (version=15-SP6 flavor=Server-DVD-Incidents \
             arch=x86_64 test=boot machine=64bit; 1 jobs read)"
        );
        assert!(!out.contains("other builds 0"), "{out}");
    }

    /// A failed history lookup says so on the row, warns before the listing,
    /// and fails the command after it, naming the scenarios not read.
    #[tokio::test]
    async fn failed_history_lookup_fails_the_command_after_the_listing() {
        let server = server_with_jobs(serde_json::json!({ "jobs": [
            job_with(20, "boot", "failed", "done", failed(&["grub"])),
            job_with(30, "install", "failed", "done", failed(&["zypper"])),
        ]}))
        .await;
        mount_history(
            &server,
            "install",
            vec![other(85, "install", "C", "passed")],
        )
        .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/jobs"))
            .and(query_param("test", "boot"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let (result, out) = run_on(&server, &["--history", "5"]).await;
        let err = result.unwrap_err();
        assert!(
            err.to_string()
                .contains("history of 1 of 2 scenarios could not be read"),
            "{err}"
        );
        let lines: Vec<&str> = out.lines().collect();
        let row = row_of(&out, 20);
        let at = lines.iter().position(|l| *l == row).unwrap();
        assert!(
            lines[at + 1].starts_with("      history: lookup failed: "),
            "{out}"
        );
        let warning = lines
            .iter()
            .position(|l| l.contains("history of 1 of 2 scenarios could not be read"))
            .expect("warning printed");
        let summary = lines
            .iter()
            .position(|l| l.starts_with("openQA jobs for build"))
            .expect("summary printed");
        assert!(warning < summary, "warning comes first: {out}");
        // The other row still gets its line.
        assert!(out.contains("other builds 1: passed=1"), "{out}");
    }

    /// Paging that stops before `N` builds gives the builds found and says
    /// not every job could be read.
    #[tokio::test]
    async fn incomplete_history_says_not_every_job_was_read() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/incident_settings/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"settings": {"BUILD": "BUILD-42"}}
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/jobs"))
            .and(query_param("build", "BUILD-42"))
            .and(query_param_is_missing("before"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "jobs": [
                    job_with(20, "boot", "failed", "done", failed(&["grub"])),
                ]})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/jobs"))
            .and(query_param("build", "BUILD-42"))
            .and(query_param("before", "20"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "jobs": [] })),
            )
            .mount(&server)
            .await;
        // Ignores `before`, so paging cannot move past the first page.
        Mock::given(method("GET"))
            .and(path("/api/v1/jobs"))
            .and(query_param("test", "boot"))
            .and(query_param_is_missing("build"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "jobs": [
                    other(80, "boot", "C", "failed"),
                ]})),
            )
            .mount(&server)
            .await;

        let (result, out) = run_on(&server, &["--history", "5"]).await;
        result.unwrap();
        let uri = server.uri();
        assert!(
            out.contains(&format!(
                "      other builds 1 (not every job could be read): failed=1; newest: C failed {uri}/t80"
            )),
            "{out}"
        );
    }

    /// A cancel during the history reads stops the command as cancelled.
    #[tokio::test]
    async fn cancel_stops_the_history_reads() {
        let server = server_with_jobs(serde_json::json!({ "jobs": [
            job_with(20, "boot", "failed", "done", failed(&["grub"])),
        ]}))
        .await;
        let uri = server.uri();
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let token = tokio_util::sync::CancellationToken::new();
        token.cancel();
        session.set_cancel_token(token);
        let args = matches(
            &OpenQAJobs,
            &[
                "--history",
                "5",
                "--url-dashboard-qam",
                &uri,
                "--url-openqa",
                &uri,
            ],
        );
        let err = OpenQAJobs.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Cancelled(_)), "{err:?}");
        assert!(history_requests(&server).await.is_empty());
        // What was read is still printed.
        let out = buf.contents();
        assert_eq!(row_tail(&out, 20), "  failed modules: grub");
        assert!(out.contains("      history: not read: cancelled"), "{out}");
    }

    /// Cancels the session token when openQA is asked for a history, and
    /// never answers in time.
    struct CancelOnHistory(CancellationToken);

    impl wiremock::Respond for CancelOnHistory {
        fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
            self.0.cancel();
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "jobs": [] }))
                .set_delay(Duration::from_secs(3600))
        }
    }

    /// A cancel during a history read keeps the listing: every row prints,
    /// the unread history says so, and the command ends cancelled.
    #[tokio::test]
    async fn cancel_mid_history_prints_the_rows_then_cancels() {
        let server = server_with_jobs(serde_json::json!({ "jobs": [
            job_with(20, "boot", "failed", "done", failed(&["grub"])),
            job_with(30, "green", "passed", "done", serde_json::json!({"modules": []})),
        ]}))
        .await;
        let token = CancellationToken::new();
        Mock::given(method("GET"))
            .and(path("/api/v1/jobs"))
            .and(query_param("test", "boot"))
            .respond_with(CancelOnHistory(token.clone()))
            .mount(&server)
            .await;
        let uri = server.uri();
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        session.set_cancel_token(token);
        let args = matches(
            &OpenQAJobs,
            &[
                "--history",
                "5",
                "--url-dashboard-qam",
                &uri,
                "--url-openqa",
                &uri,
            ],
        );
        let err = OpenQAJobs.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Cancelled(_)), "{err:?}");
        let out = buf.contents();
        assert_eq!(row_tail(&out, 20), "  failed modules: grub");
        row_of(&out, 30);
        let lines: Vec<&str> = out.lines().collect();
        let at = lines.iter().position(|l| *l == row_of(&out, 20)).unwrap();
        assert_eq!(lines[at + 1], "      history: not read: cancelled");
        assert!(
            out.lines()
                .next()
                .unwrap()
                .contains("history reads cancelled; 1 of 1"),
            "{out}"
        );
    }

    /// Scenarios still unread when the time budget runs out count as failed
    /// lookups, not as missing history; finished ones keep their result.
    #[tokio::test(start_paused = true)]
    async fn history_past_the_time_budget_is_a_failed_lookup() {
        let quick = oqa::Scenario {
            test: "quick".into(),
            ..Default::default()
        };
        let stuck = oqa::Scenario {
            test: "stuck".into(),
            ..Default::default()
        };
        let read = read_histories(
            vec![quick.clone(), stuck.clone()],
            |scenario| async move {
                if scenario.test == "stuck" {
                    std::future::pending::<()>().await;
                }
                (scenario, Ok(history_of(3)))
            },
            &CancellationToken::new(),
            Duration::from_millis(50),
        )
        .await;
        assert!(!read.cancelled);
        assert_eq!(read.reads[&quick].as_ref().unwrap().jobs_read, 3);
        let reason = read.reads[&stuck].as_ref().unwrap_err();
        assert_eq!(
            reason.to_string(),
            "lookup failed: time budget of 50ms exceeded"
        );
    }

    /// An empty, complete history of `jobs_read` jobs.
    fn history_of(jobs_read: usize) -> oqa::ScenarioHistory {
        oqa::ScenarioHistory {
            builds: Vec::new(),
            jobs_read,
            jobs_without_build: 0,
            complete: true,
        }
    }

    /// No more than `HISTORY_CONCURRENCY` scenarios are read at once.
    #[tokio::test(start_paused = true)]
    async fn history_reads_run_at_most_the_concurrency_limit_at_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let running = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let scenarios: Vec<oqa::Scenario> = (0..10)
            .map(|i| oqa::Scenario {
                test: format!("t{i}"),
                ..Default::default()
            })
            .collect();
        let read = read_histories(
            scenarios,
            |scenario| {
                let (running, peak) = (&running, &peak);
                async move {
                    let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    running.fetch_sub(1, Ordering::SeqCst);
                    (scenario, Ok(history_of(0)))
                }
            },
            &CancellationToken::new(),
            Duration::from_secs(3600),
        )
        .await;
        assert_eq!(read.reads.len(), 10);
        assert_eq!(peak.load(Ordering::SeqCst), HISTORY_CONCURRENCY);
    }

    /// `--history` takes 0 to 50.
    #[test]
    fn history_accepts_up_to_fifty() {
        let cmd = OpenQAJobs.configure(clap::Command::new("openqa_jobs"));
        let parse = |n: &str| {
            cmd.clone()
                .try_get_matches_from(["openqa_jobs", "--history", n])
        };
        assert_eq!(parse("50").unwrap().get_one::<usize>("history"), Some(&50));
        assert!(parse("51").is_err());
    }

    /// A cancel while a read is in flight stops the reads as cancelled.
    #[tokio::test]
    async fn cancel_during_a_history_read_is_cancelled() {
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        let read = read_histories(
            vec![oqa::Scenario::default()],
            |scenario| {
                trigger.cancel();
                async move {
                    std::future::pending::<()>().await;
                    (scenario, Ok(history_of(0)))
                }
            },
            &cancel,
            Duration::from_secs(3600),
        )
        .await;
        assert!(read.cancelled);
        assert!(matches!(
            read.reads[&oqa::Scenario::default()],
            Err(HistoryError::Cancelled)
        ));
    }

    #[test]
    fn completion_offers_history() {
        let (session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        assert_eq!(OpenQAJobs.complete(&session, "--h", ""), vec!["--history"]);
    }

    /// Build names come from openQA: controls are dropped from the history
    /// line too; jobs without a build are counted, not silently dropped.
    #[tokio::test]
    async fn history_line_sanitises_build_names_and_counts_jobs_without_a_build() {
        let server = server_with_jobs(serde_json::json!({ "jobs": [
            job_with(20, "boot", "failed", "done", failed(&["grub"])),
        ]}))
        .await;
        let mut nameless = other(70, "boot", "", "failed");
        nameless["settings"]
            .as_object_mut()
            .unwrap()
            .remove("BUILD");
        mount_history(
            &server,
            "boot",
            vec![
                other(80, "boot", "a\u{1b}[31mb\u{9b}2Jc\u{202e}d", "failed"),
                nameless,
            ],
        )
        .await;
        let (result, out) = run_on(&server, &["--history", "5"]).await;
        result.unwrap();
        let uri = server.uri();
        let lines: Vec<&str> = out.lines().collect();
        let at = lines.iter().position(|l| *l == row_of(&out, 20)).unwrap();
        assert_eq!(
            lines[at + 1],
            format!(
                "      other builds 1: failed=1; newest: abcd failed {uri}/t80; 1 jobs without a build"
            )
        );
    }

    /// Every build of the update is its own, not only the one listed: a job
    /// of a second build of this incident is not another build.
    #[tokio::test]
    async fn every_build_of_the_update_is_left_out_of_the_history() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/incident_settings/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"settings": {"BUILD": "BUILD-42"}},
                {"settings": {"BUILD": "BUILD-43"}}
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/jobs"))
            .and(query_param("build", "BUILD-42"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "jobs": [
                    job_with(20, "boot", "failed", "done", failed(&["grub"])),
                ]})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/jobs"))
            .and(query_param("test", "boot"))
            .and(query_param_is_missing("build"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "jobs": [
                    other(90, "boot", "BUILD-43", "failed"),
                    other(80, "boot", "C", "passed"),
                ]})),
            )
            .mount(&server)
            .await;
        let (result, out) = run_on(&server, &["--history", "1"]).await;
        result.unwrap();
        assert!(
            out.contains("other builds 1: passed=1; newest: C passed"),
            "{out}"
        );
    }

    /// Many red jobs with long module names and reasons, and a failed history
    /// read: the warning and the summary come first, so a head-keeping output
    /// cap (MCP's `max_output_bytes`) cannot drop them, and every line stays
    /// bounded.
    #[tokio::test]
    async fn many_red_jobs_keep_the_warning_and_summary_ahead_of_bounded_rows() {
        let long = "m".repeat(5000);
        let names = [long.as_str(); 7];
        let jobs: Vec<_> = (0..60)
            .map(|i| {
                job_with(
                    100 + i,
                    &format!("red-{i:02}"),
                    "failed",
                    "done",
                    failed(&names),
                )
            })
            .chain((0..60).map(|i| {
                job_with(
                    300 + i,
                    &format!("why-{i:02}"),
                    "incomplete",
                    "done",
                    serde_json::json!({"modules": [], "reason": long}),
                )
            }))
            .collect();
        let server = server_with_jobs(serde_json::json!({ "jobs": jobs })).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/jobs"))
            .and(query_param_is_missing("build"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let (result, out) = run_on(&server, &["--history", "1"]).await;
        assert!(result.is_err());
        let lines: Vec<&str> = out.lines().collect();
        assert!(lines[0].starts_with("warning: history of "), "{}", lines[0]);
        assert!(
            lines[1].starts_with("openQA jobs for build BUILD-42 (120)"),
            "{}",
            lines[1]
        );
        let longest = lines.iter().map(|l| l.chars().count()).max().unwrap();
        assert!(longest < 600, "a line of {longest} characters");
    }

    /// With nothing red there is no history to read, so a cancel has
    /// nothing to stop: the listing succeeds without a cancel warning.
    #[tokio::test]
    async fn history_with_no_red_row_ignores_a_cancel() {
        let server = server_with_jobs(serde_json::json!({ "jobs": [
            job_with(30, "green", "passed", "done", serde_json::json!({"modules": []})),
        ]}))
        .await;
        let uri = server.uri();
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let token = CancellationToken::new();
        token.cancel();
        session.set_cancel_token(token);
        let args = matches(
            &OpenQAJobs,
            &[
                "--history",
                "5",
                "--url-dashboard-qam",
                &uri,
                "--url-openqa",
                &uri,
            ],
        );
        OpenQAJobs.call(&mut session, &args).await.unwrap();
        assert!(!buf.contents().contains("cancelled"), "{}", buf.contents());
    }

    /// The filter printed on a `none` line comes from openQA too, so it is
    /// cut like the other fields.
    #[tokio::test]
    async fn none_line_bounds_the_scenario_filter() {
        let flavor = "f".repeat(1000);
        let mut red = job_with(20, "boot", "failed", "done", failed(&["grub"]));
        red["settings"]["FLAVOR"] = flavor.as_str().into();
        let server = server_with_jobs(serde_json::json!({ "jobs": [red] })).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/jobs"))
            .and(query_param("test", "boot"))
            .and(query_param_is_missing("build"))
            .and(query_param_is_missing("before"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({ "jobs": [other(1, "boot", "BUILD-42", "failed")] }),
            ))
            .mount(&server)
            .await;
        let (result, out) = run_on(&server, &["--history", "5"]).await;
        result.unwrap();
        let line = out
            .lines()
            .find(|l| l.starts_with("      other builds: none ("))
            .expect("none line");
        assert!(
            line.contains(mtui_types::sanitize::TRUNCATION_MARK),
            "{line}"
        );
        assert!(line.chars().count() < 300, "{line}");
    }

    /// The line printed under the row of job `id`.
    fn line_below(out: &str, id: i64) -> String {
        let lines: Vec<&str> = out.lines().collect();
        let at = lines.iter().position(|l| *l == row_of(out, id)).unwrap();
        lines.get(at + 1).copied().unwrap_or_default().to_owned()
    }

    /// A dashboard naming BUILD-42 and a one-page listing of `red`.
    async fn server_with_red(red: serde_json::Value) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/incident_settings/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"settings": {"BUILD": "BUILD-42"}}
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/jobs"))
            .and(query_param("build", "BUILD-42"))
            .and(query_param_is_missing("before"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "jobs": [red] })),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/jobs"))
            .and(query_param("build", "BUILD-42"))
            .and(query_param("before", "20"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "jobs": [] })),
            )
            .mount(&server)
            .await;
        server
    }

    /// A red `qam-incidentinstall` job of a real SLE scenario.
    fn sle_red_job() -> serde_json::Value {
        let mut red = job_with(
            20,
            "qam-incidentinstall",
            "failed",
            "done",
            failed(&["zypper"]),
        );
        red["settings"]["DISTRI"] = "sle".into();
        red
    }

    /// A failed history read names openQA's status on the row, for the first
    /// page and for a `before=` page alike; the long request URL is left out,
    /// since the row already names the scenario.
    #[tokio::test]
    async fn failed_history_lookup_shows_the_status_on_the_row() {
        let server = server_with_red(sle_red_job()).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/jobs"))
            .and(query_param("test", "qam-incidentinstall"))
            .and(query_param_is_missing("build"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let (result, out) = run_on(&server, &["--history", "5"]).await;
        assert!(result.is_err());
        assert_eq!(
            line_below(&out, 20),
            "      history: lookup failed: openQA/Dashboard request failed: \
             openQA answered 503 Service Unavailable"
        );

        let paged = server_with_red(sle_red_job()).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/jobs"))
            .and(query_param("test", "qam-incidentinstall"))
            .and(query_param_is_missing("build"))
            .and(query_param_is_missing("before"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "jobs": [
                    other(80, "qam-incidentinstall", "C", "failed"),
                ]})),
            )
            .mount(&paged)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/jobs"))
            .and(query_param("test", "qam-incidentinstall"))
            .and(query_param("before", "80"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&paged)
            .await;
        let (result, out) = run_on(&paged, &["--history", "5"]).await;
        assert!(result.is_err());
        let line = line_below(&out, 20);
        assert!(line.contains("503 Service Unavailable"), "{line}");
    }

    /// A lookup that failed before the cancel came outranks it: the cancel is
    /// fired by the second read itself, after the first has failed.
    #[tokio::test]
    async fn failure_before_a_cancel_fails_the_command() {
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        let boot = oqa::Scenario {
            test: "boot".into(),
            ..Default::default()
        };
        let install = oqa::Scenario {
            test: "install".into(),
            ..Default::default()
        };
        let reads = read_histories(
            vec![boot, install],
            |scenario| {
                let trigger = trigger.clone();
                async move {
                    if scenario.test == "boot" {
                        let e = mtui_datasources::OqaSearchError::Http("500".into());
                        return (scenario, Err(HistoryError::Lookup(e)));
                    }
                    trigger.cancel();
                    std::future::pending::<()>().await;
                    (scenario, Ok(history_of(0)))
                }
            },
            &cancel,
            Duration::from_secs(3600),
        )
        .await;
        assert!(reads.cancelled);
        let err = history_verdict(&reads).unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m) if m == "history of 1 of 2 scenarios could not be read"),
            "{err:?}"
        );
    }

    /// A read still unread when the budget ran out fails the command; a
    /// cancel alone ends it cancelled; all read is a success.
    #[test]
    fn verdict_counts_a_timed_out_read_as_unread() {
        let scenario = |t: &str| oqa::Scenario {
            test: t.into(),
            ..Default::default()
        };
        let timed_out = HistoryReads {
            reads: BTreeMap::from([
                (scenario("a"), Ok(history_of(1))),
                (scenario("b"), Err(HistoryError::TimeBudget(HISTORY_BUDGET))),
            ]),
            cancelled: false,
        };
        assert!(matches!(
            history_verdict(&timed_out),
            Err(CommandError::Other(m)) if m == "history of 1 of 2 scenarios could not be read"
        ));
        let cancelled = HistoryReads {
            reads: BTreeMap::from([(scenario("a"), Err(HistoryError::Cancelled))]),
            cancelled: true,
        };
        assert!(matches!(
            history_verdict(&cancelled),
            Err(CommandError::Cancelled(m)) if m == "history reads cancelled; 1 of 1 scenarios not read"
        ));
        let read = HistoryReads {
            reads: BTreeMap::from([(scenario("a"), Ok(history_of(1)))]),
            cancelled: false,
        };
        assert!(history_verdict(&read).is_ok());
    }

    /// Only the printed rows' scenarios are read: `--limit 1` over two red
    /// scenarios makes one history request.
    #[tokio::test]
    async fn only_printed_rows_have_their_history_read() {
        let server = server_with_jobs(serde_json::json!({ "jobs": [
            job_with(20, "boot", "failed", "done", failed(&["grub"])),
            job_with(30, "install", "failed", "done", failed(&["zypper"])),
        ]}))
        .await;
        mount_history(&server, "boot", vec![other(80, "boot", "C", "failed")]).await;
        mount_history(
            &server,
            "install",
            vec![other(85, "install", "C", "failed")],
        )
        .await;
        let (result, _out) = run_on(&server, &["--history", "1", "--limit", "1"]).await;
        result.unwrap();
        assert_eq!(history_requests(&server).await.len(), 1);
    }

    /// Results and error text come from openQA: controls are dropped from
    /// the counts, the newest result and a failed lookup's reason.
    #[tokio::test]
    async fn history_results_and_errors_are_printed_without_controls() {
        let server = server_with_jobs(serde_json::json!({ "jobs": [
            job_with(20, "boot", "failed", "done", failed(&["grub"])),
        ]}))
        .await;
        mount_history(
            &server,
            "boot",
            vec![other(80, "boot", "C", "fa\u{1b}[31mil\u{9b}2J\u{202e}ed")],
        )
        .await;
        let (result, out) = run_on(&server, &["--history", "1"]).await;
        result.unwrap();
        let uri = server.uri();
        assert_eq!(
            line_below(&out, 20),
            format!("      other builds 1: failed=1; newest: C failed {uri}/t80")
        );

        let mut red = oqa::JobResult::default();
        red.result = "failed".into();
        red.state = "done".into();
        let hostile =
            mtui_datasources::OqaSearchError::Http("a\u{1b}[31mb\u{9b}2Jc\u{202e}d".into());
        let histories = BTreeMap::from([(red.scenario(), Err(HistoryError::Lookup(hostile)))]);
        assert_eq!(
            history_line(&red, &histories).unwrap(),
            "      history: lookup failed: openQA/Dashboard request failed: abcd"
        );
    }

    /// A `none` line whose read stopped early says not every job was read.
    #[tokio::test]
    async fn incomplete_none_line_says_not_every_job_was_read() {
        let server =
            server_with_red(job_with(20, "boot", "failed", "done", failed(&["grub"]))).await;
        // Ignores `before`, so paging cannot move past the first page.
        Mock::given(method("GET"))
            .and(path("/api/v1/jobs"))
            .and(query_param("test", "boot"))
            .and(query_param_is_missing("build"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "jobs": [
                    other(90, "boot", "BUILD-42", "failed"),
                ]})),
            )
            .mount(&server)
            .await;
        let (result, out) = run_on(&server, &["--history", "5"]).await;
        result.unwrap();
        assert!(
            line_below(&out, 20).ends_with("; 1 jobs read; not every job could be read)"),
            "{out}"
        );
    }

    /// Only the rows the row budget keeps have their history read: more red
    /// scenarios than `ROW_CAP` make exactly `ROW_CAP` history requests.
    #[tokio::test]
    async fn history_reads_stop_at_the_row_budget() {
        use super::super::row_budget::ROW_CAP;
        let jobs: Vec<_> = (0..150)
            .map(|i| {
                job_with(
                    1000 + i,
                    &format!("red-{i:03}"),
                    "failed",
                    "done",
                    failed(&["m"]),
                )
            })
            .collect();
        let server = server_with_jobs(serde_json::json!({ "jobs": jobs })).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/jobs"))
            .and(query_param_is_missing("build"))
            .and(query_param_is_missing("before"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({ "jobs": [other(1, "red-000", "BUILD-42", "failed")] }),
            ))
            .mount(&server)
            .await;
        let (result, out) = run_on(&server, &["--history", "1"]).await;
        result.unwrap();
        assert_eq!(row_lines(&out).len(), ROW_CAP, "{out}");
        assert_eq!(history_requests(&server).await.len(), ROW_CAP);
    }

    /// A history reply that is not a job list (a proxy's maintenance page)
    /// is a failed lookup, never an empty history.
    #[tokio::test]
    async fn history_page_without_a_job_list_is_a_failed_lookup() {
        let server =
            server_with_red(job_with(20, "boot", "failed", "done", failed(&["grub"]))).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/jobs"))
            .and(query_param("test", "boot"))
            .and(query_param_is_missing("build"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw("<html>maintenance</html>", "text/html"),
            )
            .mount(&server)
            .await;
        let (result, out) = run_on(&server, &["--history", "5"]).await;
        assert!(
            matches!(&result, Err(CommandError::Other(m)) if m == "history of 1 of 1 scenarios could not be read"),
            "{result:?}"
        );
        assert_eq!(
            line_below(&out, 20),
            "      history: lookup failed: openQA/Dashboard request failed: openQA sent no job list"
        );
    }

    /// An empty first history page is a failed lookup: the update's own job
    /// is of the scenario, so a working server lists at least that one.
    #[tokio::test]
    async fn empty_first_history_page_is_a_failed_lookup() {
        let server =
            server_with_red(job_with(20, "boot", "failed", "done", failed(&["grub"]))).await;
        Mock::given(method("GET"))
            .and(path("/api/v1/jobs"))
            .and(query_param("test", "boot"))
            .and(query_param_is_missing("build"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "jobs": [] })),
            )
            .mount(&server)
            .await;
        let (result, out) = run_on(&server, &["--history", "5"]).await;
        assert!(
            matches!(&result, Err(CommandError::Other(m)) if m == "history of 1 of 1 scenarios could not be read"),
            "{result:?}"
        );
        assert_eq!(
            line_below(&out, 20),
            "      history: lookup failed: openQA/Dashboard request failed: \
             openQA listed no job of the scenario"
        );
    }

    /// Runs `openqa_jobs` with `extra` flags against `jobs`; returns the
    /// result and every request the server saw.
    async fn try_run_with(
        jobs: Vec<serde_json::Value>,
        extra: &[&str],
    ) -> (CommandResult, Vec<wiremock::Request>) {
        let server = server_with_jobs(serde_json::json!({ "jobs": jobs })).await;
        let uri = server.uri();
        let mut argv: Vec<&str> = extra.to_vec();
        argv.extend(["--url-dashboard-qam", &uri, "--url-openqa", &uri]);
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(&OpenQAJobs, &argv);
        let res = OpenQAJobs.call(&mut session, &args).await;
        (res, server.received_requests().await.unwrap())
    }

    /// Splits `label (n): a, b` into its label, stated count and ids.
    fn parse_id_line(line: &str) -> (String, usize, Vec<i64>) {
        let (head, list) = line.split_once("): ").expect(line);
        let (label, n) = head.rsplit_once(" (").expect(line);
        let ids = if list.is_empty() {
            Vec::new()
        } else {
            list.split(", ").map(|i| i.parse().expect(line)).collect()
        };
        (label.to_owned(), n.parse().expect(line), ids)
    }

    #[test]
    fn summary_count_equals_ids_on_every_line() {
        const RESULTS: &[&str] = &[
            "passed",
            "softfailed",
            "failed",
            "parallel_failed",
            "incomplete",
            "timeout_exceeded",
            "user_cancelled",
            "user_restarted",
            "skipped",
            "obsoleted",
            "none",
            "",
        ];
        const STATES: &[&str] = &["done", "cancelled", "running", "scheduled"];
        for seed in 1..=200u64 {
            let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
            let mut next = |n: usize| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                usize::try_from(x % n as u64).unwrap()
            };
            let count = next(61);
            let mut ids: Vec<i64> = (1..=500).collect();
            let jobs: Vec<oqa::JobResult> = (0..count)
                .map(|_| {
                    let mut job = oqa::JobResult::default();
                    RESULTS[next(RESULTS.len())].clone_into(&mut job.result);
                    STATES[next(STATES.len())].clone_into(&mut job.state);
                    job.job_id = ids.swap_remove(next(ids.len()));
                    job
                })
                .collect();
            for only_failed in [false, true] {
                let expected: std::collections::BTreeSet<i64> = jobs
                    .iter()
                    .filter(|j| {
                        !matches!(j.state.as_str(), "done" | "cancelled")
                            || !only_failed
                            || ![PASSING, NEUTRAL].concat().contains(&j.result.as_str())
                    })
                    .map(|j| j.job_id)
                    .collect();
                let sum = id_summary(&jobs, only_failed);
                let mut lines: Vec<String> =
                    sum.results.iter().map(|(r, v)| id_line(r, v)).collect();
                if !sum.pending.is_empty() {
                    lines.push(id_line("still pending", &sum.pending));
                }
                let mut seen = std::collections::BTreeSet::new();
                for line in &lines {
                    let (_, n, line_ids) = parse_id_line(line);
                    assert_eq!(n, line_ids.len(), "seed {seed}: {line}");
                    for id in line_ids {
                        assert!(seen.insert(id), "seed {seed}: {id} twice in {lines:?}");
                    }
                }
                assert_eq!(seen, expected, "seed {seed} only_failed {only_failed}");
            }
        }
    }

    #[tokio::test]
    async fn summary_prints_one_line_per_result_with_every_id() {
        let jobs = vec![
            job(30, "a", "failed", "done", DVD),
            job(4, "b", "failed", "done", DVD),
            job(17, "c", "failed", "done", DVD),
            job(5, "d", "incomplete", "done", DVD),
            job(6, "e", "parallel_failed", "done", DVD),
            job(7, "f", "timeout_exceeded", "done", DVD),
            job(8, "g", "softfailed", "done", DVD),
            job(9, "h", "passed", "done", DVD),
            job(10, "i", "skipped", "done", DVD),
            job(11, "j", "none", "running", DVD),
        ];
        let server = server_with_jobs(serde_json::json!({ "jobs": jobs })).await;
        let uri = server.uri();
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(
            &OpenQAJobs,
            &[
                "--summary",
                "--url-dashboard-qam",
                &uri,
                "--url-openqa",
                &uri,
            ],
        );
        OpenQAJobs.call(&mut session, &args).await.unwrap();
        assert_eq!(
            buf.contents(),
            format!(
                "openQA job ids for build BUILD-42: 9 finished jobs in 7 results; job URL: {uri}/t<id>\n\
                 failed (3): 4, 17, 30\n\
                 incomplete (1): 5\n\
                 parallel_failed (1): 6\n\
                 timeout_exceeded (1): 7\n\
                 passed (1): 9\n\
                 softfailed (1): 8\n\
                 skipped (1): 10\n\
                 still pending (1): 11\n"
            )
        );
    }

    #[tokio::test]
    async fn failed_summary_names_nine_of_nine() {
        let mut jobs: Vec<_> = (101..=109)
            .map(|i| job(i, &format!("t{i}"), "failed", "done", DVD))
            .collect();
        jobs.push(job(110, "soft", "softfailed", "done", DVD));
        jobs.push(job(111, "ok", "passed", "done", DVD));
        jobs.push(job(112, "run", "none", "running", DVD));
        let out = run_with(jobs, &["--failed", "--summary"]).await;
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 3, "{out}");
        assert!(lines[0].contains(": 9 finished jobs in 1 result;"), "{out}");
        assert_eq!(
            lines[1],
            "failed (9): 101, 102, 103, 104, 105, 106, 107, 108, 109"
        );
        assert_eq!(lines[2], "still pending (1): 112");
    }

    #[tokio::test]
    async fn summary_is_not_cut_by_the_row_budget() {
        let jobs: Vec<_> = (1..=150)
            .map(|i| job(i, &format!("t{i}"), "failed", "done", DVD))
            .collect();
        let out = run_with(jobs, &["--summary"]).await;
        let line = out.lines().nth(1).expect(&out);
        let (label, n, ids) = parse_id_line(line);
        assert_eq!((label.as_str(), n), ("failed", 150), "{out}");
        assert_eq!(ids, (1..=150).collect::<Vec<i64>>());
        assert!(!out.contains("truncated"), "{out}");
    }

    #[tokio::test]
    async fn summary_names_the_newest_attempt_and_all_names_every_one() {
        let jobs = vec![
            job(1, "kdump", "failed", "done", DVD),
            job(2, "kdump", "failed", "done", DVD),
            job(3, "boot", "obsoleted", "done", MICRO),
        ];
        let out = run_with(jobs.clone(), &["--summary"]).await;
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(
            lines[1..],
            [
                "1 earlier attempt not listed (--all lists every attempt)",
                "failed (1): 2"
            ],
            "{out}"
        );

        let out = run_with(jobs, &["--summary", "--all"]).await;
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(
            lines[1..],
            ["failed (2): 1, 2", "obsoleted (1): 3"],
            "{out}"
        );
    }

    #[tokio::test]
    async fn summary_keeps_to_the_setting_filters() {
        let mut arm = job(3, "kdump", "failed", "done", DVD);
        arm["settings"]["ARCH"] = "aarch64".into();
        let jobs = vec![
            job(1, "kdump", "failed", "done", MICRO),
            job(2, "boot", "failed", "done", DVD),
            arm,
        ];
        let out = run_with(jobs.clone(), &["--summary", "--test", "kd*"]).await;
        assert_eq!(out.lines().nth(1), Some("failed (2): 1, 3"), "{out}");
        let out = run_with(jobs, &["--summary", "--arch", "aarch64"]).await;
        assert_eq!(out.lines().nth(1), Some("failed (1): 3"), "{out}");
    }

    #[tokio::test]
    async fn summary_refuses_window_and_history() {
        let jobs = || vec![job(1, "kdump", "failed", "done", DVD)];
        for flag in [["--limit", "5"], ["--offset", "1"], ["--history", "2"]] {
            let argv = ["--summary", flag[0], flag[1]];
            let (res, requests) = try_run_with(jobs(), &argv).await;
            assert!(
                matches!(&res, Err(CommandError::Other(m)) if m == "--summary names every \
                    job id; it cannot be combined with --limit, --offset or --history"),
                "{argv:?}: {res:?}"
            );
            assert!(requests.is_empty(), "{argv:?}: {requests:?}");
        }
        let (res, _) = try_run_with(
            jobs(),
            &[
                "--summary",
                "--limit",
                "0",
                "--offset",
                "0",
                "--history",
                "0",
            ],
        )
        .await;
        res.unwrap();
    }

    #[tokio::test]
    async fn summary_without_results_still_names_pending() {
        let jobs = vec![
            job(2, "kdump", "none", "running", DVD),
            job(1, "boot", "none", "scheduled", DVD),
            job(3, "ok", "passed", "done", DVD),
        ];
        let out = run_with(jobs, &["--summary", "--failed"]).await;
        assert_eq!(
            out,
            "No finished openQA jobs for build \"BUILD-42\"\nstill pending (2): 1, 2\n"
        );
    }

    #[tokio::test]
    async fn summary_labels_are_sanitised_and_url_has_no_credential() {
        let jobs = vec![
            job(1, "a", "fa\u{1b}[31mil\u{202e}", "done", DVD),
            job(2, "b", "", "done", DVD),
        ];
        let server = server_with_jobs(serde_json::json!({ "jobs": jobs })).await;
        let uri = server.uri();
        let secret_uri = uri.replacen("http://", "http://user:hunter2@", 1);
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(
            &OpenQAJobs,
            &[
                "--summary",
                "--url-dashboard-qam",
                &uri,
                "--url-openqa",
                &secret_uri,
            ],
        );
        OpenQAJobs.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(!out.contains("hunter2"), "{out}");
        assert!(out.contains(&format!("job URL: {uri}/t<id>\n")), "{out}");
        assert!(out.contains("\n? (1): 2\n"), "{out}");
        let label = sanitize_line("fa\u{1b}[31mil\u{202e}");
        assert!(!label.contains('\u{1b}') && !label.contains('\u{202e}'));
        assert!(out.contains(&format!("\n{label} (1): 1\n")), "{out}");
        assert!(
            !out.contains('\u{1b}') && !out.contains('\u{202e}'),
            "{out:?}"
        );
    }

    #[test]
    fn completion_offers_summary() {
        let (session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        assert_eq!(OpenQAJobs.complete(&session, "--s", ""), vec!["--summary"]);
    }
}
