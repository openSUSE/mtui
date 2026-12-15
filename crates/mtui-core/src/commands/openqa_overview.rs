//! The `openqa_overview` command — openQA / Dashboard / build-check overview.

use std::sync::Arc;

use async_trait::async_trait;
use clap::{Arg, ArgAction, ArgMatches};
use mtui_datasources::oqa_search as oqa;
use mtui_datasources::sanitize_url;

use crate::command::{Command, Scope};
use crate::commands::support::{
    openqa_client_err, pending_edits_guard, require_document, require_update,
    resolve_dashboard_key, session_http, session_openqa_transport, template_completion,
};
use crate::display::sanitize_line;
use crate::error::{CommandError, CommandResult};
use crate::session::{JobGroupsCache, Session};

use super::row_budget::crush_slice;

/// Narrowing flags named in the row-budget notices.
// Per-section caps sum to ~600 rows total (single 100 + up to 4 aggregated groups +
// build checks 100); row-cap is not byte-cap: MCP max_output_bytes can still cut
// mid-display on huge rows, while --export always writes the full overview.
const OPENQA_HINT: &str = "--no-aggregated/--aggregated-groups/--days/--test-pattern";

/// Non-`passed` rows survive the crush: the actionable openQA signal.
/// Severity: `failed` and `error` (2) outrank other non-`passed` (1).
fn version_key(r: &oqa::VersionResult) -> (&str, &str, &str, usize, usize, &str) {
    (
        &r.version,
        &r.url,
        &r.status,
        r.failed_count,
        r.running_count,
        &r.note,
    )
}

fn anomaly_severity_version(row: &oqa::VersionResult) -> u8 {
    match row.status.as_str() {
        "passed" => 0,
        "failed" | "error" => 2,
        _ => 1,
    }
}

/// Build checks with extracted matches survive the crush.
fn anomaly_severity_build(entry: &oqa::BuildCheckResult) -> u8 {
    u8::from(!entry.matches.is_empty())
}

/// The aggregated-update job groups offered for tab completion.
const AGGREGATED_GROUP_CHOICES: &[&str] = &["core", "containers", "yast", "security"];

/// Prints an openQA / QAM Dashboard / build-checks overview for the loaded MU.
///
/// Fetches and prints three sections — single incidents, aggregated updates,
/// build checks. The full (not row-limited) result is saved on the report, and
/// `export` writes it to the document's `testing.openqa.extra`; `--export` does
/// that at once, and refuses when no document is loaded.
///
/// `--no-fetch` cache reuse is not implemented: it logs and fetches anyway.
pub struct OpenQAOverview;

#[async_trait]
impl Command for OpenQAOverview {
    fn name(&self) -> &'static str {
        "openqa_overview"
    }

    fn about(&self) -> Option<&'static str> {
        Some("Prints an openQA / QAM Dashboard / build-checks overview for the loaded MU.")
    }

    fn scope(&self) -> Scope {
        Scope::Fanout
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        cmd.arg(
            Arg::new("no_aggregated")
                .long("no-aggregated")
                .action(ArgAction::SetTrue)
                .help("Skip the Aggregated Updates section"),
        )
        .arg(
            Arg::new("days")
                .long("days")
                .value_name("N")
                .value_parser(clap::value_parser!(u32).range(1..=30))
                .default_value("5")
                .help("How many days to scan back for aggregated builds (1-30, default 5)"),
        )
        .arg(
            Arg::new("aggregated_groups")
                .long("aggregated-groups")
                .value_name("GROUP")
                .action(ArgAction::Append)
                .value_parser(clap::builder::PossibleValuesParser::new(
                    AGGREGATED_GROUP_CHOICES,
                ))
                .help("Job groups to search in Aggregated Updates (default: core)"),
        )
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
        .arg(
            Arg::new("url_qam")
                .long("url-qam")
                .value_name("URL")
                .help("Override QAM base URL (default: derived from config reports_url)"),
        )
        .arg(
            Arg::new("test_pattern")
                .long("test-pattern")
                .value_name("REGEX")
                .help("Custom regex to extract test results from build-check logs"),
        )
        .arg(
            Arg::new("export")
                .long("export")
                .action(ArgAction::SetTrue)
                .help("Also author the overview onto the report document (testing.openqa.extra)"),
        )
        .arg(
            Arg::new("no_fetch")
                .long("no-fetch")
                .action(ArgAction::SetTrue)
                .help("(deferred) reuse cached overview; currently fetches anyway"),
        )
    }

    fn complete(&self, session: &Session, text: &str, _line: &str) -> Vec<String> {
        let mut out: Vec<String> = [
            "--no-aggregated",
            "--days",
            "--aggregated-groups",
            "--url-openqa",
            "--url-dashboard-qam",
            "--url-qam",
            "--test-pattern",
            "--export",
            "--no-fetch",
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
        if args.get_flag("export") {
            require_document(session)?;
            pending_edits_guard(session, &rrid.to_string())?;
        }

        if args.get_flag("no_fetch") {
            tracing::warn!(
                "--no-fetch given but the overview cache is not yet available; fetching anyway"
            );
        }

        let no_aggregated = args.get_flag("no_aggregated");
        let opts = OverviewOpts {
            no_aggregated,
            days: args.get_one::<u32>("days").copied().unwrap_or(DEFAULT_DAYS),
            groups: args
                .get_many::<String>("aggregated_groups")
                .map(|it| it.cloned().collect())
                .unwrap_or_else(default_groups),
            url_openqa: args.get_one::<String>("url_openqa").cloned(),
            url_dashboard_qam: args.get_one::<String>("url_dashboard_qam").cloned(),
            url_qam: args.get_one::<String>("url_qam").cloned(),
            test_pattern: args.get_one::<String>("test_pattern").cloned(),
        };
        let params = OverviewParams::resolve(session, rrid, opts)?;

        session.display.println(&session.display.blue("OpenQA:"));
        session.display.println(&session.display.blue("#######"));

        let overview = fetch_overview(params).await?;
        let oqa::OpenQAOverviewResult {
            single_incidents,
            aggregated_updates: aggregated,
            build_checks,
            ..
        } = &overview;

        // One row per openQA version, so empty means the incident has no builds.
        if !single_incidents.is_empty() {
            session
                .display
                .println(&session.display.blue("Single incidents - Core"));
            // Row budget backstops many-version incidents: head+tail+anomalies.
            let single = crush_slice(single_incidents, version_key, anomaly_severity_version);
            for row in &single.kept {
                print_version_row(session, row);
            }
            if let Some(notice) = single.notice(OPENQA_HINT) {
                session.display.println(&notice);
            }

            if !no_aggregated {
                session.display.println("-------");
                for group in aggregated {
                    session.display.println(&session.display.blue(&format!(
                        "\nAggregated updates - {}",
                        title_case(&group.group)
                    )));
                    let versions =
                        crush_slice(&group.versions, version_key, anomaly_severity_version);
                    for row in &versions.kept {
                        print_version_row(session, row);
                    }
                    if let Some(notice) = versions.notice(OPENQA_HINT) {
                        session.display.println(&notice);
                    }
                }
                if aggregated.is_empty() {
                    let msg = session
                        .display
                        .yellow("No aggregated updates builds available for this incident");
                    session.display.println(&msg);
                }
            }
        } else {
            let msg = session
                .display
                .yellow("No openQA builds for this incident yet");
            session.display.println(&msg);
        }

        session.display.println("-------");
        session
            .display
            .println(&session.display.blue("\nBuild checks:"));
        session
            .display
            .println(&session.display.blue("#############"));

        if build_checks.is_empty() {
            session.display.println("No build checks for this incident");
        } else {
            let checks = crush_slice(
                build_checks,
                |e: &oqa::BuildCheckResult| {
                    (e.url.as_str(), e.matches.as_slice(), e.summary.as_str())
                },
                anomaly_severity_build,
            );
            for entry in &checks.kept {
                print_build_check(session, entry);
            }
            if let Some(notice) = checks.notice(OPENQA_HINT) {
                session.display.println(&notice);
            }
        }

        session.metadata_mut().openqa_mut().overview = Some(overview.clone());
        if args.get_flag("export") {
            export_to_testreport(session, &overview)?;
        }
        Ok(())
    }
}

const DEFAULT_DAYS: u32 = 5;

fn default_groups() -> Vec<String> {
    vec!["core".to_owned()]
}

/// What the user chose; unset URLs resolve from the session config.
pub(crate) struct OverviewOpts {
    no_aggregated: bool,
    days: u32,
    groups: Vec<String>,
    url_openqa: Option<String>,
    url_dashboard_qam: Option<String>,
    url_qam: Option<String>,
    test_pattern: Option<String>,
}

impl Default for OverviewOpts {
    fn default() -> Self {
        Self {
            no_aggregated: false,
            days: DEFAULT_DAYS,
            groups: default_groups(),
            url_openqa: None,
            url_dashboard_qam: None,
            url_qam: None,
            test_pattern: None,
        }
    }
}

/// [`fetch_overview`]'s inputs, all owned: `Session` is not `Sync`, so it
/// cannot be held across the fetch's `.await`s.
pub(crate) struct OverviewParams {
    rrid: mtui_types::RequestReviewID,
    packages: Vec<String>,
    no_aggregated: bool,
    days: u32,
    groups: Vec<String>,
    test_pattern: Option<String>,
    url_openqa: String,
    url_dashboard_qam: String,
    url_qam: String,
    max_oqa_parallel: usize,
    source: mtui_types::UpdateSource,
    pr_url: Option<String>,
    http: mtui_datasources::HttpClient,
    openqa_transport: reqwest::Client,
    job_groups: JobGroupsCache,
}

impl OverviewParams {
    pub(crate) fn resolve(
        session: &Session,
        rrid: mtui_types::RequestReviewID,
        opts: OverviewOpts,
    ) -> Result<Self, CommandError> {
        let config = &session.config;
        let http = session_http(session)?;
        let openqa_transport = session_openqa_transport(session)?;
        Ok(Self {
            rrid,
            packages: session.metadata().get_package_list(),
            no_aggregated: opts.no_aggregated,
            days: opts.days,
            groups: opts.groups,
            test_pattern: opts.test_pattern,
            url_openqa: opts
                .url_openqa
                .unwrap_or_else(|| config.openqa_instance.clone()),
            url_dashboard_qam: opts
                .url_dashboard_qam
                .unwrap_or_else(|| derive_dashboard_url(&config.qem_dashboard_api)),
            url_qam: opts
                .url_qam
                .unwrap_or_else(|| derive_qam_url(&config.reports_url)),
            max_oqa_parallel: config.max_oqa_parallel as usize,
            source: session.metadata().update_source(),
            pr_url: session.metadata().base().giteapr.clone(),
            http,
            openqa_transport,
            job_groups: session.job_groups_cache(),
        })
    }
}

/// Fetches the full (not row-limited) overview: dashboard incident info, then
/// the single-incident, aggregated and build-check sections concurrently.
pub(crate) async fn fetch_overview(
    params: OverviewParams,
) -> Result<oqa::OpenQAOverviewResult, CommandError> {
    let OverviewParams {
        rrid,
        mut packages,
        no_aggregated,
        days,
        groups,
        test_pattern,
        url_openqa,
        url_dashboard_qam,
        url_qam,
        max_oqa_parallel,
        source,
        pr_url,
        http,
        openqa_transport,
        job_groups: job_groups_cache,
    } = params;

    let oqa_client =
        mtui_datasources::openqa::build_openqa_client_with_transport(openqa_transport, &url_openqa)
            .map_err(openqa_client_err)?;

    // SLFO's maintenance id is not an integer ("1.2"), so fall back to the
    // review id (the Gitea PR number) there.
    let incident_id = rrid.maintenance_id.clone();
    let request_id = rrid.review_id;
    let product = rrid.kind.as_str().to_owned();
    let effective_incident_id = if incident_id.parse::<i64>().is_ok() {
        incident_id.clone()
    } else {
        request_id.to_string()
    };

    let key = resolve_dashboard_key(
        &http,
        &url_dashboard_qam,
        &effective_incident_id,
        source,
        pr_url.as_deref(),
    )
    .await?;
    let (build, versions) = oqa::get_incident_info(&http, &url_dashboard_qam, &key)
        .await
        .map_err(|e| CommandError::Other(format!("QEM Dashboard query failed: {e}")))?;

    if packages.is_empty()
        && !build.is_empty()
        && let Some(last) = build.rsplit(':').next()
    {
        packages = vec![last.to_owned()];
    }

    // Independent fetches, so concurrent — but rendered in a fixed order by
    // the caller, keeping the output byte-identical to a sequential flow.
    let openqa_versions = versions.as_ref().filter(|v| !v.is_empty());
    let openqa_fut = async {
        let Some(versions) = openqa_versions else {
            return (Vec::new(), Vec::new());
        };
        // The group list is large, so it is fetched once for both sections and
        // reused across overviews.
        let job_groups = match job_groups_cache.get(&url_openqa) {
            Some(cached) => Ok(cached),
            None => {
                let fetched = oqa::fetch_job_groups(&oqa_client).await.map(Arc::new);
                match &fetched {
                    Ok(groups) => job_groups_cache.put(&url_openqa, Arc::clone(groups)),
                    Err(e) => tracing::warn!("openQA job-group fetch failed: {e}"),
                }
                fetched
            }
        };
        let job_groups = job_groups.as_ref().map(Arc::as_ref);
        let single_fut =
            oqa::single_incidents(&oqa_client, job_groups, &build, versions, max_oqa_parallel);
        let aggregated_fut = async {
            if no_aggregated {
                return Vec::new();
            }
            oqa::aggregated_updates(
                &oqa_client,
                job_groups,
                &effective_incident_id,
                versions,
                days,
                &groups,
                max_oqa_parallel,
            )
            .await
        };
        tokio::join!(single_fut, aggregated_fut)
    };
    let build_checks_fut = oqa::build_checks(
        &http,
        &product,
        &incident_id,
        i64::try_from(request_id).unwrap_or(0),
        &packages,
        &url_qam,
        test_pattern.as_deref(),
        max_oqa_parallel,
    );
    let ((single_incidents, aggregated_updates), build_checks) =
        tokio::join!(openqa_fut, build_checks_fut);

    Ok(oqa::OpenQAOverviewResult {
        single_incidents,
        aggregated_updates,
        build_checks,
        skip_aggregated: no_aggregated,
    })
}

/// Authors the overview onto the report document's `testing.openqa.extra`.
fn export_to_testreport(
    session: &mut Session,
    overview: &oqa::OpenQAOverviewResult,
) -> CommandResult {
    let base = session.metadata_mut().base_mut();
    if base.pending_uncommitted.is_some() {
        session.display.println("nothing to export");
        return Ok(());
    }
    let touched =
        mtui_testreport::author_export(&mut base.document, None, None, &[], Some(overview), None);
    if let Err(e) = base.mark_document_authored(&touched) {
        session
            .display
            .println(&format!("warning: edits held in memory only: {e}"));
    }
    let msg = if touched.is_empty() {
        "nothing to export".to_owned()
    } else {
        "document: testing.openqa updated".to_owned()
    };
    session.display.println(&msg);
    Ok(())
}

/// Drops a trailing `/api` to recover the Dashboard base URL.
fn derive_dashboard_url(qem_dashboard_api: &str) -> String {
    qem_dashboard_api
        .trim_end_matches('/')
        .strip_suffix("/api")
        .unwrap_or(qem_dashboard_api.trim_end_matches('/'))
        .to_owned()
}

/// Drops a trailing `/testreports` to recover the QAM base URL.
fn derive_qam_url(reports_url: &str) -> String {
    reports_url
        .trim_end_matches('/')
        .strip_suffix("/testreports")
        .unwrap_or(reports_url.trim_end_matches('/'))
        .to_owned()
}

/// Title-cases each whitespace-separated word, scoped to the simple group names
/// used here.
fn title_case(s: &str) -> String {
    s.split(' ')
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Prints one PASSED/FAILED/RUNNING/MISSING/ERROR row: `version -> url` (or a bare
/// `version`), the status label colored by state, then any note in yellow.
fn print_version_row(session: &mut Session, row: &oqa::VersionResult) {
    let version = sanitize_line(&row.version);
    let note = sanitize_line(&row.note);
    if row.status == "missing" {
        let msg = session.display.yellow(&format!("{version} -> {note}"));
        session.display.println(&msg);
        return;
    }
    if row.url.is_empty() {
        session.display.println(&version);
    } else {
        session
            .display
            .println(&format!("{version} -> {}", sanitize_url(&row.url)));
    }

    let label = match row.status.as_str() {
        "failed" => {
            let text = if row.failed_count != 0 {
                format!("FAILED ({} jobs)", row.failed_count)
            } else {
                "FAILED".to_owned()
            };
            session.display.red(&text)
        }
        "running" => {
            let text = if row.running_count != 0 {
                format!("RUNNING/SCHEDULED ({} jobs)", row.running_count)
            } else {
                "RUNNING/SCHEDULED".to_owned()
            };
            session.display.yellow(&text)
        }
        "error" => session.display.red("ERROR"),
        "passed" => session.display.green("PASSED"),
        other => session.display.yellow(&other.to_uppercase()),
    };
    session.display.println(&label);

    if !note.is_empty() {
        let note = session.display.yellow(&note);
        session.display.println(&note);
    }
}

/// Prints one build-check entry.
fn print_build_check(session: &mut Session, entry: &oqa::BuildCheckResult) {
    session.display.println(&sanitize_url(&entry.url));
    for line in &entry.matches {
        session
            .display
            .println(&format!("  {}", sanitize_line(line)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testkit::{empty_session, matches, session_with_hosts};

    #[test]
    fn name_and_fanout_scope() {
        assert_eq!(OpenQAOverview.name(), "openqa_overview");
        assert_eq!(OpenQAOverview.scope(), Scope::Fanout);
    }

    #[test]
    fn url_derivation_strips_suffixes() {
        assert_eq!(
            derive_dashboard_url("http://dashboard.qam.suse.de/api"),
            "http://dashboard.qam.suse.de"
        );
        assert_eq!(
            derive_qam_url("https://qam.suse.de/testreports"),
            "https://qam.suse.de"
        );
        assert_eq!(derive_dashboard_url("http://x/"), "http://x");
    }

    #[test]
    fn title_case_capitalizes_words() {
        assert_eq!(title_case("core"), "Core");
        assert_eq!(title_case("yast security"), "Yast Security");
        assert_eq!(title_case(""), "");
    }

    fn version_row(
        status: &str,
        url: &str,
        failed: usize,
        running: usize,
        note: &str,
    ) -> oqa::VersionResult {
        oqa::VersionResult {
            version: "15-SP5".to_owned(),
            url: url.to_owned(),
            status: status.to_owned(),
            failed_count: failed,
            running_count: running,
            note: note.to_owned(),
        }
    }

    #[test]
    fn version_row_failed_prints_red_label_and_note() {
        let (mut session, buf) = empty_session();
        print_version_row(
            &mut session,
            &version_row("failed", "http://oqa/x", 3, 0, "flaky"),
        );
        let out = buf.contents();
        assert!(out.contains("15-SP5 -> http://oqa/x"));
        assert!(out.contains("FAILED (3 jobs)"));
        assert!(out.contains("flaky"));
    }

    #[test]
    fn version_row_failed_without_count_omits_parenthetical() {
        let (mut session, buf) = empty_session();
        print_version_row(&mut session, &version_row("failed", "", 0, 0, ""));
        let out = buf.contents();
        // No url → a bare version line, not "version -> note".
        assert!(out.contains("15-SP5\n"));
        assert!(out.contains("FAILED\n"));
        assert!(!out.contains("FAILED ("));
    }

    #[test]
    fn version_row_running_prints_yellow_label() {
        let (mut session, buf) = empty_session();
        print_version_row(&mut session, &version_row("running", "", 0, 2, ""));
        let out = buf.contents();
        assert!(out.contains("RUNNING/SCHEDULED (2 jobs)"));
    }

    #[test]
    fn version_row_passed_prints_passed() {
        let (mut session, buf) = empty_session();
        print_version_row(
            &mut session,
            &version_row("passed", "http://oqa/ok", 0, 0, ""),
        );
        let out = buf.contents();
        assert!(out.contains("PASSED"));
        assert!(!out.contains("FAILED"));
    }

    #[test]
    fn version_row_error_prints_error_and_note_never_failed_or_passed() {
        let (mut session, buf) = empty_session();
        print_version_row(
            &mut session,
            &version_row("error", "", 0, 0, "openQA job-group lookup failed: boom"),
        );
        let out = buf.contents();
        assert!(out.contains("ERROR\n"), "{out}");
        assert!(out.contains("job-group lookup failed: boom"), "{out}");
        assert!(!out.contains("FAILED"), "{out}");
        assert!(!out.contains("PASSED"), "{out}");
    }

    #[test]
    fn version_row_unknown_status_is_never_passed() {
        let (mut session, buf) = empty_session();
        print_version_row(&mut session, &version_row("bogus", "", 0, 0, ""));
        let out = buf.contents();
        assert!(out.contains("BOGUS"), "{out}");
        assert!(!out.contains("PASSED"), "{out}");
    }

    #[test]
    fn error_row_has_the_severity_of_a_failed_one() {
        assert_eq!(
            anomaly_severity_version(&version_row("error", "", 0, 0, "")),
            2
        );
        assert_eq!(
            anomaly_severity_version(&version_row("failed", "", 0, 0, "")),
            2
        );
    }

    #[test]
    fn version_row_missing_is_unchanged() {
        let (mut session, buf) = empty_session();
        print_version_row(&mut session, &version_row("missing", "", 0, 0, "no build"));
        let out = buf.contents();
        assert!(out.contains("15-SP5 -> no build"));
        assert!(!out.contains("PASSED"));
        assert!(!out.contains("FAILED"));
    }

    /// The version label is the Dashboard's, and it reaches the URL and the
    /// note too.
    #[test]
    fn version_row_prints_server_text_sanitized() {
        let (mut session, buf) = empty_session();
        let mut row = version_row(
            "error",
            "http://oqa/x?version=15\u{1b}[2J\u{9b}2J\u{202e}",
            0,
            0,
            "no group for 15\u{1b}[1m\u{9b}2J\u{202e}\tPASSED",
        );
        row.version = "15-\u{1b}]52;c;Zm9v\u{7}SP5\u{9b}2J\u{202e}\nPASSED".to_owned();
        print_version_row(&mut session, &row);
        assert_eq!(
            buf.contents(),
            "15-SP5 PASSED -> http://oqa/x?version=15\nERROR\nno group for 15 PASSED\n"
        );

        let (mut session, buf) = empty_session();
        row.status = "missing".to_owned();
        print_version_row(&mut session, &row);
        assert_eq!(buf.contents(), "15-SP5 PASSED -> no group for 15 PASSED\n");
    }

    /// Build-check lines come from the output of upstream test suites, and the
    /// URL from `[url] testreports`, which may carry credentials.
    #[test]
    fn build_check_prints_url_and_lines_sanitized() {
        let (mut session, buf) = empty_session();
        let entry = oqa::BuildCheckResult {
            url: "http://alice:s3cret@qam/\u{1b}[2J\u{9b}2J\u{202e}bash.log".to_owned(),
            matches: vec![
                "\u{1b}[32m5 tests passed\u{1b}[0m".to_owned(),
                "1 failed\u{9b}2J\u{202e}\r\n  2 passed".to_owned(),
            ],
            summary: String::new(),
        };
        print_build_check(&mut session, &entry);
        assert_eq!(
            buf.contents(),
            "http://***@qam/bash.log\n  5 tests passed\n  1 failed   2 passed\n"
        );
    }

    #[test]
    fn version_row_labels_are_colored_under_always() {
        use crate::commands::testkit::Buffer;
        use crate::display::{ColorMode, CommandPromptDisplay};

        let buf = Buffer::new();
        let display = CommandPromptDisplay::with_sink(Box::new(buf.clone()), ColorMode::Always);
        let mut session =
            crate::Session::with_display(mtui_config::Config::default(), false, display);

        print_version_row(&mut session, &version_row("failed", "", 1, 0, ""));
        let out = buf.contents();
        assert!(out.contains('\u{1b}'), "expected ANSI escape, got: {out:?}");
        assert!(out.contains("FAILED (1 jobs)"));
    }

    #[test]
    fn aggregated_groups_reject_unknown_choice() {
        let base = clap::Command::new("openqa_overview").no_binary_name(true);
        let cmd = OpenQAOverview.configure(base);
        assert!(
            cmd.clone()
                .try_get_matches_from(["--aggregated-groups", "bogus"])
                .is_err()
        );
        assert!(
            cmd.try_get_matches_from(["--aggregated-groups", "core"])
                .is_ok()
        );
    }

    #[test]
    fn days_out_of_range_rejected() {
        let base = clap::Command::new("openqa_overview").no_binary_name(true);
        let cmd = OpenQAOverview.configure(base);
        assert!(cmd.clone().try_get_matches_from(["--days", "0"]).is_err());
        assert!(cmd.clone().try_get_matches_from(["--days", "31"]).is_err());
        assert!(cmd.try_get_matches_from(["--days", "5"]).is_ok());
    }

    #[test]
    fn completion_offers_flags_and_templates() {
        let (session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let out = OpenQAOverview.complete(&session, "--no", "");
        assert!(out.iter().any(|c| c == "--no-aggregated"));
        assert!(out.iter().any(|c| c == "--no-fetch"));
    }

    #[tokio::test]
    async fn errors_when_no_report_loaded() {
        let (mut session, _buf) = empty_session();
        let args = matches(&OpenQAOverview, &[]);
        let err = OpenQAOverview.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(_)));
    }

    fn maintenance_document() -> mtui_types::report_document::ReportDocument {
        mtui_types::fixtures::MAINTENANCE_OBS.parse().unwrap()
    }

    #[tokio::test]
    async fn full_fetch_renders_sections_and_exports() {
        use wiremock::matchers::{method, path_regex, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex(r"^/api/incident_settings/.*$"))
            .and(query_param("project", "SUSE:Maintenance:1"))
            .and(query_param("type", "smelt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"settings": {"BUILD": "20260101-1", "DISTRI": "sle", "VERSION": "15-SP5"}}
            ])))
            .mount(&server)
            .await;
        // Empty groups/jobs so `single_incidents` yields rows without failing,
        // and the build_checks index 404s.
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "JobGroups": [], "jobs": []
            })))
            .mount(&server)
            .await;

        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        session.metadata_mut().base_mut().document = Some(maintenance_document());

        let args = matches(
            &OpenQAOverview,
            &[
                "--export",
                "--url-dashboard-qam",
                &server.uri(),
                "--url-openqa",
                &server.uri(),
                "--url-qam",
                &server.uri(),
            ],
        );
        OpenQAOverview.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("Single incidents - Core"), "{out}");
        assert!(out.contains("Build checks:"), "{out}");
        assert!(out.contains("document: testing.openqa updated"), "{out}");
        assert!(session.metadata().base().document_dirty);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_export_that_cannot_be_kept_on_disk_warns() {
        use wiremock::matchers::{method, path_regex, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex(r"^/api/incident_settings/.*$"))
            .and(query_param("project", "SUSE:Maintenance:1"))
            .and(query_param("type", "smelt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"settings": {"BUILD": "20260101-1", "DISTRI": "sle", "VERSION": "15-SP5"}}
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "JobGroups": [], "jobs": []
            })))
            .mount(&server)
            .await;
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join(mtui_testreport::uncommitted::LOCK_NAME)).unwrap();
        let base = session.metadata_mut().base_mut();
        base.document = Some(maintenance_document());
        base.path = Some(tmp.path().join("log"));

        let uri = server.uri();
        let args = matches(
            &OpenQAOverview,
            &[
                "--export",
                "--url-dashboard-qam",
                &uri,
                "--url-openqa",
                &uri,
                "--url-qam",
                &uri,
            ],
        );
        OpenQAOverview.call(&mut session, &args).await.unwrap();

        let out = buf.contents();
        assert!(
            out.contains("warning: edits held in memory only: ")
                && out.contains("document: testing.openqa updated"),
            "{out}"
        );
    }

    /// The configured openQA and QAM URLs may carry credentials; neither the
    /// printed rows nor the rows `--export` writes into the document carry them.
    /// The version URL is built on the openQA client's base URL, the build-check
    /// URL on `[url] testreports` and masked where the row is built.
    #[tokio::test]
    async fn exported_urls_carry_no_credential() {
        use wiremock::matchers::{method, path, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex(r"^/api/incident_settings/.*$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"version": "15-SP5", "settings": {"BUILD": ":1:bash", "DISTRI": "sle"}}
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/job_groups"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": 490, "name": "SLE 15 SP5 Core Incidents", "template": "tpl"}
            ])))
            .mount(&server)
            .await;
        let checks = "/testreports/SUSE:Maintenance:1:1/build_checks";
        Mock::given(method("GET"))
            .and(path(checks))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"<a href="bash.x86_64.log">x</a><a href="bash.s390x.log">y</a>"#,
            ))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("{checks}/bash.x86_64.log")))
            .respond_with(ResponseTemplate::new(200).set_body_string("5 tests passed\n"))
            .mount(&server)
            .await;
        // An unreadable log still yields a row, with its URL.
        Mock::given(method("GET"))
            .and(path(format!("{checks}/bash.s390x.log")))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;

        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        session.metadata_mut().base_mut().document = Some(maintenance_document());
        let uri = server.uri();
        let with_userinfo = uri.replace("http://", "http://alice:p$a(s;s@");
        let args = matches(
            &OpenQAOverview,
            &[
                "--export",
                "--no-aggregated",
                "--url-dashboard-qam",
                &uri,
                "--url-openqa",
                &with_userinfo,
                "--url-qam",
                &with_userinfo,
            ],
        );
        OpenQAOverview.call(&mut session, &args).await.unwrap();

        let out = buf.contents();
        assert!(!out.contains("alice") && !out.contains("p$a(s;s"), "{out}");
        let document = session.metadata().base().document.clone().unwrap();
        let extra = &document.testing.openqa.expect("openqa exported").extra;
        assert!(
            !serde_json::to_string(extra).unwrap().contains("p$a(s;s"),
            "{extra:?}"
        );
        let version_url = extra["single_incidents"][0]["url"].as_str().unwrap();
        assert!(
            version_url.starts_with(&format!("{uri}/tests/overview?")),
            "{version_url}"
        );
        let masked = uri.replace("http://", "http://***@");
        let urls: Vec<&str> = extra["build_checks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["url"].as_str().unwrap())
            .collect();
        assert_eq!(
            urls,
            [
                format!("{masked}{checks}/bash.x86_64.log"),
                format!("{masked}{checks}/bash.s390x.log"),
            ]
        );
    }

    /// The job-group list is large, so both openQA sections share one fetch.
    #[tokio::test]
    async fn job_groups_are_fetched_once_for_both_sections() {
        use wiremock::matchers::{method, path, path_regex, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex(r"^/api/incident_settings/.*$"))
            .and(query_param("project", "SUSE:Maintenance:1"))
            .and(query_param("type", "smelt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"version": "15-SP5", "settings": {"BUILD": "20260101-1", "DISTRI": "sle"}}
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/job_groups"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": 490, "name": "SLE 15 SP5 Core Incidents", "template": "tpl"},
                {"id": 367, "name": "Core Maintenance Updates 15-SP5", "template": "tpl"}
            ])))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;

        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let uri = server.uri();
        let args = matches(
            &OpenQAOverview,
            &[
                "--days",
                "1",
                "--url-dashboard-qam",
                &uri,
                "--url-openqa",
                &uri,
                "--url-qam",
                &uri,
            ],
        );
        OpenQAOverview.call(&mut session, &args).await.unwrap();

        let saved = session.metadata().openqa().overview.clone().unwrap();
        assert_eq!(saved.single_incidents[0].status, "passed", "{saved:?}");
        assert_eq!(saved.aggregated_updates.len(), 1, "both sections ran");
    }

    async fn mount_overview_server(job_groups_hits: u64) -> wiremock::MockServer {
        use wiremock::matchers::{method, path, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex(r"^/api/incident_settings/.*$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"version": "15-SP5", "settings": {"BUILD": "20260101-1", "DISTRI": "sle"}}
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/job_groups"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": 490, "name": "SLE 15 SP5 Core Incidents", "template": "tpl"}
            ])))
            .expect(job_groups_hits)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;
        server
    }

    async fn run_overview(session: &mut Session, dashboard: &str, openqa: &str) {
        let args = matches(
            &OpenQAOverview,
            &[
                "--no-aggregated",
                "--url-dashboard-qam",
                dashboard,
                "--url-openqa",
                openqa,
                "--url-qam",
                dashboard,
            ],
        );
        OpenQAOverview.call(session, &args).await.unwrap();
    }

    /// The group list is the overview's largest download, so back-to-back
    /// overviews (and the export that follows one) share a single fetch.
    #[tokio::test]
    async fn overview_fetches_job_groups_once_per_ttl() {
        let server = mount_overview_server(1).await;
        let uri = server.uri();
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        run_overview(&mut session, &uri, &uri).await;
        run_overview(&mut session, &uri, &uri).await;
        let saved = session.metadata().openqa().overview.clone().unwrap();
        assert_eq!(saved.single_incidents[0].status, "passed", "{saved:?}");
    }

    /// A list fetched from one openQA is never served for another.
    #[tokio::test]
    async fn job_groups_cache_is_keyed_by_base_url() {
        let first = mount_overview_server(1).await;
        let second = mount_overview_server(1).await;
        let dashboard = first.uri();
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        run_overview(&mut session, &dashboard, &first.uri()).await;
        run_overview(&mut session, &dashboard, &second.uri()).await;
    }

    /// A failed fetch is not cached: the next overview asks again.
    #[tokio::test]
    async fn failed_job_group_fetch_is_not_cached() {
        use wiremock::matchers::{method, path, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex(r"^/api/incident_settings/.*$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"version": "15-SP5", "settings": {"BUILD": "20260101-1", "DISTRI": "sle"}}
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/job_groups"))
            .respond_with(ResponseTemplate::new(500))
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;
        let uri = server.uri();
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        run_overview(&mut session, &uri, &uri).await;
        run_overview(&mut session, &uri, &uri).await;
    }

    /// A failed group-list fetch shows as `error` rows with the cause, not as
    /// `failed` rows saying the version is invalid.
    #[tokio::test]
    async fn failed_job_group_fetch_shows_error_rows() {
        use wiremock::matchers::{method, path, path_regex, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex(r"^/api/incident_settings/.*$"))
            .and(query_param("project", "SUSE:Maintenance:1"))
            .and(query_param("type", "smelt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"version": "15-SP5", "settings": {"BUILD": "20260101-1", "DISTRI": "sle"}}
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/job_groups"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;

        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let uri = server.uri();
        let args = matches(
            &OpenQAOverview,
            &[
                "--url-dashboard-qam",
                &uri,
                "--url-openqa",
                &uri,
                "--url-qam",
                &uri,
            ],
        );
        OpenQAOverview.call(&mut session, &args).await.unwrap();

        let out = buf.contents();
        assert!(out.contains("ERROR"), "{out}");
        assert!(out.contains("job-group lookup failed"), "{out}");
        assert!(!out.contains("Not a valid version"), "{out}");
        assert!(!out.contains("FAILED"), "{out}");
    }

    /// The full result stays on the report for `export`, with or without `--export`.
    #[tokio::test]
    async fn overview_is_saved_on_the_report() {
        use wiremock::matchers::{method, path_regex, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex(r"^/api/incident_settings/.*$"))
            .and(query_param("project", "SUSE:Maintenance:1"))
            .and(query_param("type", "smelt"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"settings": {"BUILD": "20260101-1", "DISTRI": "sle", "VERSION": "15-SP5"}}
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "JobGroups": [], "jobs": []
            })))
            .mount(&server)
            .await;
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        assert!(session.metadata().openqa().overview.is_none());

        let uri = server.uri();
        let args = matches(
            &OpenQAOverview,
            &[
                "--url-dashboard-qam",
                &uri,
                "--url-openqa",
                &uri,
                "--url-qam",
                &uri,
            ],
        );
        OpenQAOverview.call(&mut session, &args).await.unwrap();

        let saved = session
            .metadata()
            .openqa()
            .overview
            .clone()
            .expect("overview saved");
        assert!(!saved.single_incidents.is_empty());
        assert!(!saved.skip_aggregated);
    }

    /// `--export` with no document is refused before any fetch: the URLs point
    /// nowhere, so a fetch would fail with a different error.
    #[tokio::test]
    async fn export_without_a_document_is_refused_before_any_fetch() {
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(
            &OpenQAOverview,
            &[
                "--export",
                "--url-dashboard-qam",
                "http://127.0.0.1:1",
                "--url-openqa",
                "http://127.0.0.1:1",
            ],
        );

        let err = OpenQAOverview.call(&mut session, &args).await.unwrap_err();

        assert!(matches!(err, CommandError::NoDocument), "{err:?}");
        assert!(buf.contents().is_empty(), "{}", buf.contents());
    }

    #[tokio::test]
    async fn dashboard_unreachable_returns_err() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        // An Err, not an empty Ok the LLM would hallucinate over.
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(
            &OpenQAOverview,
            &[
                "--url-dashboard-qam",
                &server.uri(),
                "--url-openqa",
                &server.uri(),
            ],
        );
        let err = OpenQAOverview.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(_)));
        // The header was still printed before the failure.
        assert!(buf.contents().contains("OpenQA:"));
        assert!(session.metadata().openqa().overview.is_none());
    }

    /// Behind the command's own refusal, the export itself leaves a report with
    /// a pending saved copy alone.
    #[tokio::test]
    async fn the_export_leaves_a_pending_report_untouched() {
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let base = session.metadata_mut().base_mut();
        base.document = Some(maintenance_document());
        base.pending_uncommitted = Some(mtui_testreport::PendingEdits {
            path: "/nowhere/document.uncommitted.json".into(),
            saved: Err("unread".to_owned()),
        });
        let before = base.document.clone();
        let overview = oqa::OpenQAOverviewResult {
            single_incidents: vec![oqa::VersionResult {
                version: "15-SP6".to_owned(),
                status: "passed".to_owned(),
                ..Default::default()
            }],
            ..Default::default()
        };

        export_to_testreport(&mut session, &overview).unwrap();

        assert_eq!(session.metadata().base().document, before);
    }

    /// The export never reads or creates a `log` file,
    /// and authors the rows under `testing.openqa.extra`.
    #[tokio::test]
    async fn export_on_the_document_path_never_touches_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let base = session.metadata_mut().base_mut();
        base.path = Some(log.clone());
        base.document = Some(maintenance_document());
        let rows = [oqa::VersionResult {
            version: "15-SP6".to_owned(),
            status: "passed".to_owned(),
            ..Default::default()
        }];

        let overview = oqa::OpenQAOverviewResult {
            single_incidents: rows.to_vec(),
            ..Default::default()
        };
        export_to_testreport(&mut session, &overview).unwrap();

        assert!(!log.exists());
        let out = buf.contents();
        assert!(!out.contains("NOT exported"), "{out}");
        assert!(!out.contains("written to"), "{out}");
        let base = session.metadata().base();
        assert!(base.document_dirty);
        let openqa = base
            .document
            .as_ref()
            .and_then(|d| d.testing.openqa.as_ref())
            .expect("testing.openqa authored");
        assert!(openqa.extra.contains_key("single_incidents"));
    }

    // ------------------------------------------------------------ row budget

    /// 150 version rows with one mid-list `failed` anomaly and exact duplicates.
    fn crush_versions() -> Vec<oqa::VersionResult> {
        let mut rows: Vec<oqa::VersionResult> = (0..150)
            .map(|i| oqa::VersionResult {
                version: format!("15-SP{i:03}"),
                url: format!("http://oqa/{i}"),
                status: "passed".to_owned(),
                ..Default::default()
            })
            .collect();
        rows[100].status = "failed".to_owned();
        rows[100].failed_count = 3;
        rows.push(rows[0].clone());
        rows
    }

    #[test]
    fn row_budget_crushes_versions_and_keeps_failed_anomaly() {
        use super::super::row_budget::{ROW_CAP, crush_slice};
        let rows = crush_versions();
        let out = crush_slice(
            &rows,
            |r: &oqa::VersionResult| {
                (
                    r.version.as_str(),
                    r.url.as_str(),
                    r.status.as_str(),
                    r.failed_count,
                    r.running_count,
                    r.note.as_str(),
                )
            },
            anomaly_severity_version,
        );
        assert_eq!(out.total, 150, "deduped total");
        assert!(out.kept.len() <= ROW_CAP, "{}", out.kept.len());
        assert!(out.kept.iter().any(|r| r.status == "failed"));
        assert!(!out.kept.iter().any(|r| r.version == "15-SP060"));
        assert!(out.truncated > 0);
        assert_eq!((out.anomaly_kept, out.anomaly_total), (1, 1));
    }

    #[test]
    fn failed_version_outranks_running_when_overflowing() {
        use super::super::row_budget::crush_slice;
        // 300 rows: mild `running` everywhere middle except severe `failed`
        // at 250 — only 50 middle anomalies fit.
        let rows: Vec<oqa::VersionResult> = (0..300)
            .map(|i| oqa::VersionResult {
                version: format!("15-SP{i:03}"),
                url: format!("http://oqa/{i}"),
                status: if i == 250 {
                    "failed".to_owned()
                } else if (super::super::row_budget::ROW_HEAD
                    ..300 - super::super::row_budget::ROW_TAIL)
                    .contains(&i)
                {
                    "running".to_owned()
                } else {
                    "passed".to_owned()
                },
                ..Default::default()
            })
            .collect();
        assert_eq!(anomaly_severity_version(&rows[250]), 2);
        assert_eq!(anomaly_severity_version(&rows[41]), 1);
        assert_eq!(anomaly_severity_version(&rows[0]), 0);
        let out = crush_slice(
            &rows,
            |r: &oqa::VersionResult| {
                (
                    r.version.as_str(),
                    r.url.as_str(),
                    r.status.as_str(),
                    r.failed_count,
                    r.running_count,
                    r.note.as_str(),
                )
            },
            anomaly_severity_version,
        );
        assert!(out.kept.iter().any(|r| r.version == "15-SP250"));
        assert!(!out.kept.iter().any(|r| r.version == "15-SP200"));
        assert_eq!((out.anomaly_kept, out.anomaly_total), (50, 250));
    }

    #[test]
    fn row_budget_crushes_build_checks_and_keeps_matches() {
        use super::super::row_budget::crush_slice;
        let mut entries: Vec<oqa::BuildCheckResult> = (0..150)
            .map(|i| oqa::BuildCheckResult {
                url: format!("http://qam/{i}.log"),
                ..Default::default()
            })
            .collect();
        entries[100].matches = vec!["FAIL line".to_owned()];
        let out = crush_slice(
            &entries,
            |e: &oqa::BuildCheckResult| (e.url.as_str(), e.matches.as_slice(), e.summary.as_str()),
            anomaly_severity_build,
        );
        assert!(out.kept.iter().any(|e| e.url == "http://qam/100.log"));
        assert!(!out.kept.iter().any(|e| e.url == "http://qam/60.log"));
    }

    #[test]
    fn row_budget_notice_names_narrowing_flags() {
        use super::super::row_budget::row_notice;
        let n = row_notice(90, 150, 5, 60, OPENQA_HINT);
        assert!(n.starts_with("…[truncated"), "{n}");
        assert!(n.contains("5/60 anomalies kept"), "{n}");
        assert!(
            n.contains("--no-aggregated/--aggregated-groups/--days"),
            "{n}"
        );
    }

    #[tokio::test]
    async fn export_bypasses_crush_keeps_dropped_middle() {
        // 150 passed rows: crush would drop the middle, but --export writes the full overview.
        let versions: Vec<oqa::VersionResult> = (0..150)
            .map(|i| oqa::VersionResult {
                version: format!("15-SP{i:03}"),
                url: format!("http://oqa/{i}"),
                status: "passed".to_owned(),
                ..Default::default()
            })
            .collect();
        let crushed = super::super::row_budget::crush_slice(
            &versions,
            |r: &oqa::VersionResult| {
                (
                    r.version.as_str(),
                    r.url.as_str(),
                    r.status.as_str(),
                    r.failed_count,
                    r.running_count,
                    r.note.as_str(),
                )
            },
            anomaly_severity_version,
        );
        assert!(!crushed.kept.iter().any(|r| r.version == "15-SP060"));
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        session.metadata_mut().base_mut().document = Some(maintenance_document());
        let overview = oqa::OpenQAOverviewResult {
            single_incidents: versions,
            skip_aggregated: true,
            ..Default::default()
        };
        export_to_testreport(&mut session, &overview).unwrap();
        let written = serde_json::to_string(&session.metadata().base().document).unwrap();
        assert!(written.contains("15-SP060"), "{written}");
        assert!(
            written.contains("15-SP000") && written.contains("15-SP149"),
            "{written}"
        );
    }

    /// `openqa_overview --export` while a saved copy is pending.
    mod saved_edits {
        use crate::commands::saved_edits_testkit::*;

        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        async fn openqa_overview_export_is_refused_while_a_copy_is_pending() {
            let _oscrc = crate::commands::testkit::NoOscrc::set();
            let tmp = tempfile::tempdir().unwrap();
            let server = serving().await;
            edit_in_a_session_that_ends(tmp.path(), &server, None).await;
            let (mut session, _buf) = session_in(tmp.path(), &server);
            session.config.openqa_instance = server.uri();
            session.config.qem_dashboard_api = server.uri();
            session.config.reports_url = server.uri();
            load(&mut session, &[]).await.unwrap();
            let before = document(&session);

            let args = matches(&crate::commands::OpenQAOverview, &["--export"]);
            let err = crate::commands::OpenQAOverview
                .call(&mut session, &args)
                .await
                .unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m) if m.contains("--restore-uncommitted")),
                "{err:?}"
            );
            assert_eq!(document(&session), before);
        }
    }
}
