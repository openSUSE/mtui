//! The `checkers` command — list TeReGen's checker results for the loaded update.

use async_trait::async_trait;
use clap::{Arg, ArgAction, ArgMatches};
use mtui_datasources::CheckerRun;
use mtui_types::RequestKind;

use crate::command::{Command, OneTemplate, Scope};
use crate::commands::apicall::{teregen_client, teregen_failure};
use crate::commands::support::{
    one_line, one_line_or_mark, require_update, template_completion, unless_cancelled,
    unloaded_rrid,
};
use crate::display::{CommandPromptDisplay, sanitize_external};
use crate::error::{CommandError, CommandResult};
use crate::session::Session;

/// Indent of a `--full-output` continuation line: `"  "` + the status column +
/// `' '`. It clears the status column rather than aligning with the first
/// output line, which is printed inline after `check_type` so a one-line finding
/// costs one row.
const OUTPUT_INDENT: usize = 13;

/// Characters of server-supplied text a single row may show before it is cut
/// and marked.
///
/// The whole payload is untrusted and only capped at `MAX_API_BODY` (16 MiB), so
/// `output.lines().next()` on a newline-free body would put all of it on one row
/// — flooding scrollback and the MCP transcript, and holding the worker for the
/// duration of the write. A real summary is one diagnostic (an rpmlint verdict,
/// an install-check `requires … but none of the providers can be installed`),
/// 80–140 characters, so 200 keeps every genuine one whole while bounding the
/// row at roughly two 80-column lines. `--full-output` lifts it for the check
/// *output* only; a label is an identifier and stays bounded there too.
const ROW_LIMIT: usize = 200;

/// How a checker status renders.
///
/// The vocabulary is the one [`CheckerRun`]'s `*_count` fields enumerate, but
/// the classification is deliberately **open**: anything else is
/// [`Verdict::Other`] and prints verbatim, so a status the server adds degrades
/// to visible text.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// `pass`/`skip` — green, and the only verdict whose output is suppressed.
    Pass,
    /// `warn` — yellow.
    Warn,
    /// `fail`/`error`/`recerror` — red.
    Fail,
    /// `running`/`wait`/`unknown` — dim; the run has not decided yet.
    Pending,
    /// Unrecognised — uncolored, rendered as sent.
    Other,
}

impl Verdict {
    /// Classifies `status` case-insensitively.
    fn classify(status: &str) -> Self {
        match status.to_lowercase().as_str() {
            "pass" | "skip" => Self::Pass,
            "warn" => Self::Warn,
            "fail" | "error" | "recerror" => Self::Fail,
            "running" | "wait" | "unknown" => Self::Pending,
            _ => Self::Other,
        }
    }

    /// Paints `text` in this verdict's color.
    fn paint(self, display: &CommandPromptDisplay, text: &str) -> String {
        match self {
            Self::Pass => display.green(text),
            Self::Warn => display.yellow(text),
            Self::Fail => display.red(text),
            Self::Pending => display.dim(text),
            Self::Other => text.to_owned(),
        }
    }
}

/// The per-run header: the run's label and its non-zero counts.
fn run_header(rrid: &str, run: &CheckerRun) -> String {
    let counts = [
        ("pass", run.pass_count),
        ("fail", run.fail_count),
        ("warn", run.warn_count),
        ("skip", run.skip_count),
        ("error", run.error_count),
        ("recerror", run.recerror_count),
        ("running", run.running_count),
        ("wait", run.wait_count),
        ("unknown", run.unknown_count),
    ];
    let summary: Vec<String> = counts
        .iter()
        .filter(|(_, n)| *n > 0)
        .map(|(name, n)| format!("{n} {name}"))
        .collect();
    let label = if run.checker_type.is_empty() {
        "unnamed".to_owned()
    } else {
        one_line_or_mark(&run.checker_type, ROW_LIMIT)
    };
    let mut header = format!("Checker results for {rrid} — {label} run");
    if !summary.is_empty() {
        header.push_str(&format!(", {}", summary.join(" / ")));
    }
    header.push(':');
    header
}

/// Prints one run: its header, then a `<status> <check_type>` row per result.
///
/// A non-passing result also carries its output — its first line inline, the
/// rest only under `full_output`, since some checks emit long diffs.
///
/// **Every field printed here comes from the TeReGen payload**, so all of them
/// are filtered: the label, status and check name through [`one_line_or_mark`],
/// each output line through [`sanitize_external`]. `full_output` waives the
/// [`ROW_LIMIT`] cut on the output but never the filtering — a `--full-output`
/// body is more escape surface, not less.
fn print_run(display: &mut CommandPromptDisplay, rrid: &str, run: &CheckerRun, full_output: bool) {
    let header = run_header(rrid, run);
    display.println(&header);
    let summary_limit = if full_output { None } else { Some(ROW_LIMIT) };
    for result in &run.results {
        // Classify the *sanitized* status, so the verdict and the text the user
        // reads are decided by the same string.
        let status = one_line_or_mark(&result.status, ROW_LIMIT);
        let verdict = Verdict::classify(&status);
        let status = verdict.paint(display, &format!("{status:<10}"));
        let check_type = one_line_or_mark(&result.check_type, ROW_LIMIT);
        let mut row = format!("  {status} {check_type}");
        let body = if verdict == Verdict::Pass {
            ""
        } else {
            result.output.as_str()
        };
        let mut lines = body.lines();
        let summary = lines.next().map(|l| sanitize_external(l, summary_limit));
        if let Some(summary) = summary.filter(|s| !s.is_empty()) {
            row.push_str("  ");
            row.push_str(&summary);
        }
        display.println(&row);
        if full_output {
            for line in lines {
                display.println(&format!(
                    "{:OUTPUT_INDENT$}{}",
                    "",
                    sanitize_external(line, None)
                ));
            }
        }
    }
}

/// Lists TeReGen's checker result runs for the loaded update.
///
/// Fetches the live checker results from the TeReGen report API
/// (`GET /reports/{id}/checkers`) and prints, per run, a header with the run's
/// non-zero counts followed by one colored `<status> <check_type>` row per
/// result. Requires a loaded update, unless `--rrid` names one: that reads the
/// named update's results once, whatever is loaded, and loads nothing.
///
/// TeReGen serves checker results for SLFO ids only, so any other id is answered
/// without asking it. For an SLFO id an empty list prints `No checker results
/// for <id>`, and a failed lookup fails the command, naming the status and
/// TeReGen's own reason. A 404 is one: TeReGen answers it, with its reason, when
/// it has none to give (SMELT does not know the update). A 502 or 504 means SMELT
/// failed or timed out, so the results are unknown rather than none.
///
/// The payload is external, so every field it contributes is filtered of
/// terminal control sequences and bounded to 200 characters per row before
/// printing; `--full-output` waives the bound on the check output alone.
pub struct Checkers;

#[async_trait]
impl Command for Checkers {
    fn name(&self) -> &'static str {
        "checkers"
    }

    fn about(&self) -> Option<&'static str> {
        Some(
            "Lists TeReGen's checker result runs for the loaded update, or for --rrid's update \
             without loading it; TeReGen serves them for SLFO ids only.",
        )
    }

    fn scope(&self) -> Scope {
        Scope::Fanout
    }

    fn unloaded_target(&self, args: &ArgMatches) -> Option<String> {
        args.get_one::<String>("rrid").cloned()
    }

    fn one_template(&self, args: &ArgMatches) -> Option<OneTemplate> {
        args.get_one::<String>("rrid")
            .map(|_| OneTemplate::Own("rrid"))
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        cmd.arg(Arg::new("rrid").long("rrid").value_name("RRID").help(
            "read the checker results of this update instead of a loaded one; it need \
                     not be loaded, and nothing is loaded",
        ))
        .arg(
            Arg::new("full_output")
                .long("full-output")
                .action(ArgAction::SetTrue)
                .help(
                    "print every line of a non-passing check's output, untruncated, \
                     instead of a bounded first-line summary (some checks emit long diffs)",
                ),
        )
    }

    fn complete(&self, session: &Session, text: &str, _line: &str) -> Vec<String> {
        template_completion(session, text)
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        let rrid = match args.get_one::<String>("rrid") {
            Some(raw) => unloaded_rrid(raw).map_err(|why| {
                CommandError::Other(format!(
                    "invalid --rrid {:?}: {why}",
                    one_line(raw, Some(80))
                ))
            })?,
            None => require_update(session)?,
        };
        // TeReGen's answer for any other id is fixed, whatever the update's
        // state; its checker path reads products/SLFO only, so not SLFO_Kernel.
        if rrid.kind != RequestKind::Slfo {
            session.display.println(&format!(
                "No checker results for {rrid} (TeReGen serves checker results for SLFO ids only)"
            ));
            return Ok(());
        }
        let teregen = teregen_client(session)?;
        let full_output = args.get_flag("full_output");

        let cancel = session.cancel_token();
        let id = rrid.to_string();
        let Some(lookup) = unless_cancelled(&cancel, teregen.checkers(&id)).await else {
            return Err(CommandError::Cancelled(
                "checkers cancelled while waiting for TeReGen".to_owned(),
            ));
        };
        let runs = lookup.map_err(|e| {
            CommandError::Other(format!(
                "Checker lookup for {rrid}: {}",
                teregen_failure(&e)
            ))
        })?;
        if runs.is_empty() {
            session
                .display
                .println(&format!("No checker results for {rrid}"));
            return Ok(());
        }

        let rrid = rrid.to_string();
        for run in &runs {
            print_run(&mut session.display, &rrid, run, full_output);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testkit::{Buffer, empty_session, matches, session_with_hosts};
    use crate::display::{ColorMode, TRUNCATION_MARK};
    use crate::error::CommandError;
    use mtui_config::Config;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// An SLFO id: TeReGen serves checker results for no other kind.
    const RRID: &str = "SUSE:SLFO:1.2:5";

    /// ANSI SGR introducers the row colors must actually emit.
    const GREEN: &str = "\u{1b}[32m";
    const YELLOW: &str = "\u{1b}[33m";
    const RED: &str = "\u{1b}[31m";
    const DIM: &str = "\u{1b}[2m";
    /// owo-colors' foreground reset, closing a `red()`/`yellow()` span.
    const RESET: &str = "\u{1b}[39m";

    /// A session pointed at a wiremock TeReGen serving `body`, with color forced
    /// on: with the default `ColorMode::Never` the green/red assertions below
    /// could not fail.
    async fn session_serving(body: serde_json::Value) -> (MockServer, Session, Buffer) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(format!("/reports/{RRID}/checkers")))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;

        let (mut session, buf) = session_with_hosts(RRID, &["h1"], "ok");
        let mut config = Config::default();
        config.teregen_api = server.uri();
        session.config = config;
        session.display.set_color(ColorMode::Always);
        (server, session, buf)
    }

    /// Every `  `-indented line, i.e. one per rendered result row (a wrapped
    /// `--full-output` line is indented further).
    fn rows(out: &str) -> Vec<&str> {
        out.lines()
            .filter(|l| l.starts_with("  ") && !l.starts_with("   "))
            .collect()
    }

    /// One synthetic run: 12 `PASS` + 3 `WARN` results. Only two warns carry
    /// output, so the third pins that an empty `output` adds no separator.
    ///
    /// The timestamp and `run_id` keys are served but unmodelled; they stay in
    /// the fixture to pin that an unknown key is ignored rather than fatal.
    fn nested_body() -> serde_json::Value {
        let mut results: Vec<serde_json::Value> = (1..=12)
            .map(|i| {
                serde_json::json!({
                    "check_type": format!("check-pass-{i:02}"),
                    "status": "PASS",
                    "output": "synthetic passing output that must stay hidden",
                    "created": "2026-01-01T00:00:00Z",
                    "changed": "2026-01-01T00:01:00Z",
                })
            })
            .collect();
        for (i, output) in [
            (1, "synthetic warn 1 line one\nsynthetic warn 1 line two"),
            (2, "synthetic warn 2 line one\nsynthetic warn 2 line two"),
            (3, ""),
        ] {
            results.push(serde_json::json!({
                "check_type": format!("check-warn-{i:02}"),
                "status": "WARN",
                "output": output,
                "created": "2026-01-01T00:00:00Z",
                "changed": "2026-01-01T00:01:00Z",
            }));
        }
        serde_json::json!({"checkers": [{
            "checker_type": "checker-alpha",
            "run_id": "run-0001",
            "started": "2026-01-01T00:00:00Z",
            "finished": "2026-01-01T00:05:00Z",
            "pass_count": 12,
            "warn_count": 3,
            "fail_count": 0,
            "error_count": 0,
            "skip_count": 0,
            "recerror_count": 0,
            "running_count": 0,
            "wait_count": 0,
            "unknown_count": 0,
            "results": results,
        }]})
    }

    /// A single-result run with `status`, for the vocabulary regressions.
    fn run_with_status(status: &str, output: &str) -> serde_json::Value {
        serde_json::json!({"checkers": [{
            "checker_type": "checker-beta",
            "results": [{"check_type": "check-99", "status": status, "output": output}],
        }]})
    }

    #[test]
    fn name_and_fanout_scope() {
        assert_eq!(Checkers.name(), "checkers");
        assert_eq!(Checkers.scope(), Scope::Fanout);
    }

    /// Catches a case-sensitive match (`PASS` is what the server sends) and a
    /// closed vocabulary that would swallow an unseen status.
    #[test]
    fn classify_is_case_insensitive_and_open() {
        for s in ["PASS", "pass", "Skip"] {
            assert!(matches!(Verdict::classify(s), Verdict::Pass), "{s}");
        }
        assert!(matches!(Verdict::classify("WARN"), Verdict::Warn));
        for s in ["FAIL", "error", "RecError"] {
            assert!(matches!(Verdict::classify(s), Verdict::Fail), "{s}");
        }
        for s in ["RUNNING", "wait", "UNKNOWN"] {
            assert!(matches!(Verdict::classify(s), Verdict::Pending), "{s}");
        }
        for s in ["QUARANTINED", ""] {
            assert!(matches!(Verdict::classify(s), Verdict::Other), "{s:?}");
        }
    }

    #[tokio::test]
    async fn errors_when_no_report_loaded() {
        let (mut session, _buf) = empty_session();
        let args = matches(&Checkers, &[]);
        let err = Checkers.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(_)));
    }

    #[tokio::test]
    async fn renders_nested_run_rows_with_counts_and_colors() {
        let (_server, mut session, buf) = session_serving(nested_body()).await;
        let args = matches(&Checkers, &[]);
        Checkers.call(&mut session, &args).await.unwrap();
        let out = buf.contents();

        // The header names the run and its non-zero counts, not the run count.
        assert!(
            out.contains(&format!(
                "Checker results for {RRID} — checker-alpha run, 12 pass / 3 warn:"
            )),
            "{out}"
        );
        // One row per result, not per run.
        assert_eq!(rows(&out).len(), 15, "{out}");
        // The bug's signature: a flat-shape parse produced `?` for both columns.
        assert!(!out.contains('?'), "{out}");
        // Fails on the old PASSING list, which lacked "pass" and painted red.
        assert!(out.contains(&format!("{GREEN}PASS")), "{out:?}");
        assert!(!out.contains(&format!("{RED}PASS")), "{out:?}");
        assert!(out.contains(&format!("{YELLOW}WARN")), "{out:?}");
        // A non-passing result carries its first output line, and only that.
        assert!(
            out.contains("check-warn-01  synthetic warn 1 line one"),
            "{out}"
        );
        assert!(
            out.contains("check-warn-02  synthetic warn 2 line one"),
            "{out}"
        );
        assert!(!out.contains("line two"), "{out}");
        // A passing result's output stays out of the summary.
        assert!(!out.contains("must stay hidden"), "{out}");
        // An empty output leaves no dangling separator.
        assert!(out.contains("check-warn-03\n"), "{out}");
    }

    #[tokio::test]
    async fn full_output_flag_prints_every_output_line() {
        let (_server, mut session, buf) = session_serving(nested_body()).await;
        let args = matches(&Checkers, &["--full-output"]);
        Checkers.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("synthetic warn 1 line two"), "{out}");
        assert!(out.contains("synthetic warn 2 line two"), "{out}");
        // Still suppressed for a passing result.
        assert!(!out.contains("must stay hidden"), "{out}");
        // A continuation line clears the status column: 2 + the 10-wide status
        // + 1. The width is spelled out rather than read from OUTPUT_INDENT,
        // which would make the assertion move with the constant it pins.
        assert!(
            out.contains(&format!("\n{}synthetic warn 1 line two\n", " ".repeat(13))),
            "{out:?}"
        );
    }

    /// Regression (#522): the statuses a reviewer acts on must reach `paint`,
    /// and a status shorter than the column must be padded to it — the verbatim
    /// test above uses an 11-char status, so it pins the *un*-padded path.
    #[tokio::test]
    async fn failing_status_is_red_and_padded_to_the_column() {
        let (_server, mut session, buf) =
            session_serving(run_with_status("FAIL", "synthetic failure")).await;
        let args = matches(&Checkers, &[]);
        Checkers.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains(&format!("{RED}FAIL      ")), "{out:?}");
        assert!(out.contains("check-99  synthetic failure"), "{out}");
    }

    /// Regression (#522): a run whose `checker_type` is absent still gets a
    /// header — the counts are the useful half of it.
    #[tokio::test]
    async fn nameless_run_is_labelled_unnamed() {
        let body = serde_json::json!({"checkers": [{"pass_count": 1}]});
        let (_server, mut session, buf) = session_serving(body).await;
        let args = matches(&Checkers, &[]);
        Checkers.call(&mut session, &args).await.unwrap();
        assert!(
            buf.contents().contains(&format!(
                "Checker results for {RRID} — unnamed run, 1 pass:"
            )),
            "{}",
            buf.contents()
        );
    }

    /// Regression (#522): `null` is the wire form of an in-progress run's
    /// timestamps and a drifted verdict is a single bad row — neither may cost
    /// the run, its header or its good siblings, which would render as
    /// "No checker results".
    #[tokio::test]
    async fn null_and_drifted_keys_cost_at_most_one_row() {
        let body = serde_json::json!({"checkers": [{
            "checker_type": "checker-alpha",
            "run_id": 1234,
            "started": "2026-01-01T00:00:00Z",
            "finished": null,
            "pass_count": 1,
            "running_count": 1,
            "results": [
                {"check_type": "check-ok", "status": "PASS", "created": null},
                {"check_type": "check-drifted", "status": 7},
            ],
        }]});
        let (_server, mut session, buf) = session_serving(body).await;
        let args = matches(&Checkers, &[]);
        Checkers.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(!out.contains("No checker results"), "{out}");
        assert!(
            out.contains(&format!(
                "Checker results for {RRID} — checker-alpha run, 1 pass / 1 running:"
            )),
            "{out}"
        );
        assert_eq!(rows(&out).len(), 1, "{out}");
        assert!(out.contains(&format!("{GREEN}PASS")), "{out:?}");
        assert!(out.contains("check-ok"), "{out}");
        assert!(!out.contains("check-drifted"), "{out}");
    }

    /// Regression (#522): an unseen status must reach the user as itself.
    #[tokio::test]
    async fn unrecognised_status_renders_verbatim() {
        let (_server, mut session, buf) =
            session_serving(run_with_status("QUARANTINED", "synthetic quarantine note")).await;
        let args = matches(&Checkers, &[]);
        Checkers.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(!out.contains('?'), "{out}");
        // Verbatim and uncolored — no color introducer precedes the status.
        assert!(
            out.contains("  QUARANTINED check-99  synthetic quarantine note"),
            "{out:?}"
        );
    }

    /// Regression (#522): a run with no `results` key is an empty run, not a
    /// parse failure and not a `?` row.
    #[tokio::test]
    async fn run_without_results_renders_header_and_no_rows() {
        let body = serde_json::json!({"checkers": [{"checker_type": "checker-beta"}]});
        let (_server, mut session, buf) = session_serving(body).await;
        let args = matches(&Checkers, &[]);
        Checkers.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(
            out.contains(&format!("Checker results for {RRID} — checker-beta run:")),
            "{out}"
        );
        assert!(rows(&out).is_empty(), "{out}");
        assert!(!out.contains('?'), "{out}");
    }

    #[tokio::test]
    async fn pending_status_is_dimmed() {
        let (_server, mut session, buf) = session_serving(run_with_status("RUNNING", "")).await;
        let args = matches(&Checkers, &[]);
        Checkers.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains(&format!("{DIM}RUNNING")), "{out:?}");
    }

    /// A checker output with no newline in it is a whole 16 MiB response body on
    /// one row unless the summary is bounded. Also pins the mark, so a cut row
    /// cannot read as the complete finding.
    #[tokio::test]
    async fn summary_is_bounded_and_marked() {
        let output = format!("{}TAIL", "x".repeat(10_000));
        let (_server, mut session, buf) = session_serving(run_with_status("FAIL", &output)).await;
        let args = matches(&Checkers, &[]);
        Checkers.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(!out.contains("TAIL"), "unbounded summary");
        assert!(out.contains(&"x".repeat(ROW_LIMIT)), "{out}");
        assert!(!out.contains(&"x".repeat(ROW_LIMIT + 1)), "{out}");
        assert!(out.contains(TRUNCATION_MARK), "{out}");
    }

    /// A multibyte body must cut on a `char`: `&s[..200]` panics mid-UTF-8.
    #[tokio::test]
    async fn multibyte_summary_cuts_without_panicking() {
        let (_server, mut session, buf) =
            session_serving(run_with_status("FAIL", &"é".repeat(10_000))).await;
        let args = matches(&Checkers, &[]);
        Checkers.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(
            out.contains(&format!("{}{TRUNCATION_MARK}", "é".repeat(ROW_LIMIT))),
            "{out}"
        );
    }

    /// `--full-output` is the escape-*worse* path, so it waives the cut on the
    /// output body and nothing else.
    #[tokio::test]
    async fn full_output_waives_the_cut_for_the_body_only() {
        let output = format!("{}TAIL", "x".repeat(1_000));
        let (_server, mut session, buf) = session_serving(run_with_status("FAIL", &output)).await;
        let args = matches(&Checkers, &["--full-output"]);
        Checkers.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("TAIL"), "{out}");
        assert!(!out.contains(TRUNCATION_MARK), "{out}");

        // A label is an identifier, not output: the flag does not unbound it.
        let body = serde_json::json!({"checkers": [{
            "checker_type": "c".repeat(1_000),
            "results": [{"check_type": "n".repeat(1_000), "status": "FAIL"}],
        }]});
        let (_server, mut session, buf) = session_serving(body).await;
        let args = matches(&Checkers, &["--full-output"]);
        Checkers.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(!out.contains(&"c".repeat(ROW_LIMIT + 1)), "{out}");
        assert!(!out.contains(&"n".repeat(ROW_LIMIT + 1)), "{out}");
        assert_eq!(out.matches(TRUNCATION_MARK).count(), 2, "{out}");
    }

    /// Regression: TeReGen's payload is external. A control sequence in it must
    /// never reach the terminal — OSC 52 writes the user's clipboard, CSI
    /// repaints the screen, CR overwrites the row's own `<status> <check_type>`
    /// prefix — on either the summary or the `--full-output` path.
    #[tokio::test]
    async fn control_sequences_never_reach_the_terminal() {
        let output = concat!(
            "start\u{1b}[2J\u{1b}]52;c;cGF5bG9hZA==\u{7}mid\r  PASS       forged\n",
            "second\u{9b}31m\u{9d}52;c;bQ==\u{9c}line\u{202e}rtl",
        );
        for flags in [vec![], vec!["--full-output"]] {
            let (_server, mut session, buf) =
                session_serving(run_with_status("FAIL", output)).await;
            let args = matches(&Checkers, &flags);
            Checkers.call(&mut session, &args).await.unwrap();
            let out = buf.contents();
            // Strip the row color mtui itself emits, then nothing may remain.
            let external: String = out.replace(RED, "").replace(RESET, "");
            for bad in ['\u{1b}', '\u{7}', '\r', '\u{9b}', '\u{9d}', '\u{202e}'] {
                assert!(!external.contains(bad), "{flags:?} leaked {bad:?}: {out:?}");
            }
            // The text around the sequences survives; only the control does not.
            assert!(out.contains("startmid  PASS       forged"), "{out:?}");
            if !flags.is_empty() {
                assert!(out.contains("secondlinertl"), "{out:?}");
            }
        }
    }

    /// The label, status and check name come from the same untrusted payload as
    /// the output body, and are printed outside it.
    #[tokio::test]
    async fn label_status_and_check_name_are_sanitized() {
        let body = serde_json::json!({"checkers": [{
            "checker_type": "alpha\u{1b}]0;pwned\u{7}beta",
            "results": [{
                "check_type": "check\u{1b}[2J-99",
                "status": "WARN\u{9b}31m",
                "output": "",
            }],
        }]});
        let (_server, mut session, buf) = session_serving(body).await;
        let args = matches(&Checkers, &[]);
        Checkers.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("alphabeta run:"), "{out}");
        assert!(out.contains("check-99"), "{out}");
        assert!(!out.contains("pwned"), "{out:?}");
        assert!(!out.contains('\u{9b}'), "{out:?}");
        // The sanitized status still classifies, so the row keeps its color.
        assert!(out.contains(&format!("{YELLOW}WARN")), "{out:?}");
    }

    /// A line break in a label, status or check name would add a row, and one
    /// with nothing printable would leave the column blank.
    #[tokio::test]
    async fn label_status_and_check_name_are_each_one_line() {
        let long = "n".repeat(201);
        let body = serde_json::json!({"checkers": [
            {
                "checker_type": "alpha\nbeta\u{1b}[2J",
                "results": [
                    {"check_type": "one\n  PASS       forged\u{1b}[2J", "status": "O\nK\u{2028}x"},
                    {"check_type": long, "status": long},
                    {"check_type": "\u{200b}", "status": "\u{1b}[2J"},
                ],
            },
            {"checker_type": "\u{200b}"},
            {"checker_type": long},
        ]});
        let (_server, mut session, buf) = session_serving(body).await;
        Checkers
            .call(&mut session, &matches(&Checkers, &[]))
            .await
            .unwrap();
        let cut = format!("{}{TRUNCATION_MARK}", "n".repeat(200));
        assert_eq!(
            buf.contents(),
            format!(
                "Checker results for {RRID} — alpha beta run:\n\
                 \x20 O K x      one   PASS       forged\n\
                 \x20 {cut} {cut}\n\
                 \x20 ?          ?\n\
                 Checker results for {RRID} — ? run:\n\
                 Checker results for {RRID} — {cut} run:\n"
            )
        );
    }

    /// Ordinary whitespace is not a control sequence: a tab-aligned or indented
    /// finding must survive the filter unchanged.
    #[tokio::test]
    async fn ordinary_whitespace_survives() {
        let (_server, mut session, buf) =
            session_serving(run_with_status("FAIL", "  col\tone\tcol two")).await;
        let args = matches(&Checkers, &[]);
        Checkers.call(&mut session, &args).await.unwrap();
        assert!(
            buf.contents().contains("check-99    col\tone\tcol two"),
            "{}",
            buf.contents()
        );
    }

    /// A base URL where nothing listens, so the lookup fails before any status.
    const CLOSED_PORT: &str = "http://127.0.0.1:1";

    /// A session whose TeReGen answers `rrid`'s checker lookup with `response`,
    /// or one pointed at [`CLOSED_PORT`] when there is none. The mock must be
    /// hit: wiremock answers an unmatched path with a 404 of its own.
    async fn session_answering(
        rrid: &str,
        response: Option<ResponseTemplate>,
    ) -> (Option<MockServer>, Session, Buffer) {
        let (server, uri) = match response {
            Some(response) => {
                let server = MockServer::start().await;
                Mock::given(method("GET"))
                    .and(path(format!("/reports/{rrid}/checkers")))
                    .respond_with(response)
                    .expect(1)
                    .mount(&server)
                    .await;
                let uri = server.uri();
                (Some(server), uri)
            }
            None => (None, CLOSED_PORT.to_owned()),
        };
        let (mut session, buf) = session_with_hosts(rrid, &["h1"], "ok");
        let mut config = Config::default();
        config.teregen_api = uri;
        session.config = config;
        (server, session, buf)
    }

    /// The lookup's error, after checking it printed no "none" line.
    async fn failed_lookup(response: Option<ResponseTemplate>) -> String {
        let (_server, mut session, buf) = session_answering(RRID, response).await;
        let err = Checkers
            .call(&mut session, &matches(&Checkers, &[]))
            .await
            .unwrap_err();
        assert!(buf.contents().is_empty(), "{}", buf.contents());
        let msg = err.to_string();
        assert!(
            msg.starts_with(&format!("Checker lookup for {RRID}: TeReGen ")),
            "{msg}"
        );
        msg
    }

    /// TeReGen's answer for any other id is fixed, so it is given without
    /// asking: a request would print this server's run and fail its expectation.
    #[tokio::test]
    async fn non_slfo_id_is_answered_without_a_request() {
        for rrid in ["SUSE:Maintenance:1:1", "SUSE:PI:1:1"] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(run_with_status("FAIL", "finding")),
                )
                .expect(0)
                .mount(&server)
                .await;
            let (mut session, buf) = session_with_hosts(rrid, &["h1"], "ok");
            let mut config = Config::default();
            config.teregen_api = server.uri();
            session.config = config;
            Checkers
                .call(&mut session, &matches(&Checkers, &[]))
                .await
                .unwrap();
            assert_eq!(
                buf.contents(),
                format!(
                    "No checker results for {rrid} (TeReGen serves checker results for SLFO ids \
                     only)\n"
                )
            );
        }
    }

    #[tokio::test]
    async fn empty_list_is_no_results() {
        let (_server, mut session, buf) = session_answering(
            RRID,
            Some(ResponseTemplate::new(200).set_body_json(serde_json::json!({"checkers": []}))),
        )
        .await;
        Checkers
            .call(&mut session, &matches(&Checkers, &[]))
            .await
            .unwrap();
        assert_eq!(buf.contents(), format!("No checker results for {RRID}\n"));
    }

    /// 404 is TeReGen's "nothing to give", with its reason: it stays a failure,
    /// and prints no "none" line.
    #[tokio::test]
    async fn not_found_fails_naming_the_status_and_reason() {
        let msg = failed_lookup(Some(
            ResponseTemplate::new(404)
                .set_body_json(serde_json::json!({"error": "SMELT does not know update 5702"})),
        ))
        .await;
        assert!(
            msg.ends_with("TeReGen answered 404 Not Found: SMELT does not know update 5702"),
            "{msg}"
        );
    }

    #[tokio::test]
    async fn smelt_failure_fails_naming_status_and_reason() {
        let msg = failed_lookup(Some(ResponseTemplate::new(502).set_body_json(
            serde_json::json!({"error": "SMELT checker lookup failed: SMELT is unreachable"}),
        )))
        .await;
        assert!(
            msg.ends_with(
                "TeReGen answered 502 Bad Gateway: SMELT checker lookup failed: SMELT is unreachable"
            ),
            "{msg}"
        );
    }

    #[tokio::test]
    async fn smelt_timeout_fails_naming_status_and_reason() {
        let msg = failed_lookup(Some(
            ResponseTemplate::new(504)
                .set_body_json(serde_json::json!({"error": "SMELT checker lookup timed out"})),
        ))
        .await;
        assert!(
            msg.ends_with("TeReGen answered 504 Gateway Timeout: SMELT checker lookup timed out"),
            "{msg}"
        );
    }

    #[tokio::test]
    async fn server_error_without_a_reason_fails_naming_the_status() {
        let msg = failed_lookup(Some(ResponseTemplate::new(503))).await;
        assert!(
            msg.ends_with("TeReGen answered 503 Service Unavailable"),
            "{msg}"
        );
    }

    /// TeReGen's text is external: escapes and bidi overrides must not reach the
    /// terminal or the MCP transcript, and the text around them survives.
    #[tokio::test]
    async fn reason_is_stripped_of_terminal_controls() {
        let msg = failed_lookup(Some(ResponseTemplate::new(502).set_body_json(
            serde_json::json!({
                "error": "bad \u{1b}]52;c;ZXZpbA==\u{7}gateway \u{1b}[31mred\r\u{202e}rtl"
            }),
        )))
        .await;
        for bad in ['\u{1b}', '\u{7}', '\r', '\u{202e}'] {
            assert!(!msg.contains(bad), "{bad:?} survived: {msg:?}");
        }
        assert!(msg.ends_with("bad gateway redrtl"), "{msg:?}");
    }

    /// The reason is bounded, and the cut is marked.
    #[tokio::test]
    async fn long_reason_is_bounded_and_marked() {
        let msg = failed_lookup(Some(
            ResponseTemplate::new(502)
                .set_body_json(serde_json::json!({"error": "x".repeat(2000)})),
        ))
        .await;
        assert!(msg.ends_with(TRUNCATION_MARK), "{msg}");
        assert!(msg.chars().count() < 700, "{} chars", msg.chars().count());
    }

    #[tokio::test]
    async fn unreachable_teregen_fails_naming_the_transport_error() {
        let msg = failed_lookup(None).await;
        assert!(msg.contains("error sending request"), "{msg}");
    }

    #[tokio::test]
    async fn non_json_body_fails_naming_it() {
        let msg = failed_lookup(Some(ResponseTemplate::new(200).set_body_string("<html>"))).await;
        assert!(msg.contains("invalid JSON"), "{msg}");
    }

    #[tokio::test]
    async fn body_without_checkers_array_fails_naming_it() {
        let msg = failed_lookup(Some(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({})),
        ))
        .await;
        assert!(msg.contains("no `checkers` array"), "{msg}");
    }

    /// A cancel while TeReGen is still deciding (it can take a minute behind a
    /// slow SMELT) ends the wait as `Cancelled`, not as a failed lookup. The
    /// outer timeout is the assertion: an unobserved cancel waits out the delay.
    #[tokio::test]
    async fn a_cancel_while_waiting_stops_the_lookup() {
        let (_server, mut session, buf) = session_answering(
            RRID,
            Some(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"checkers": []}))
                    .set_delay(std::time::Duration::from_secs(5)),
            ),
        )
        .await;
        let cancel = session.cancel_token();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            cancel.cancel();
        });
        let err = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            Checkers.call(&mut session, &matches(&Checkers, &[])),
        )
        .await
        .expect("the wait must observe the cancel")
        .unwrap_err();
        assert!(matches!(err, CommandError::Cancelled(_)), "{err:?}");
        assert!(buf.contents().is_empty(), "{}", buf.contents());
    }

    /// A configured TeReGen URL may carry credentials, and the error reaches
    /// scrollback and the MCP result. reqwest moves them into a header before
    /// sending, so the request URL its error renders is credential-free; the
    /// configured one, interpolated raw, would not be.
    #[tokio::test]
    async fn failed_lookup_renders_no_url_or_credentials() {
        let (_server, mut session, _buf) = session_answering(RRID, None).await;
        session.config.teregen_api = "http://user:hunter2@127.0.0.1:1".to_owned();
        let err = Checkers
            .call(&mut session, &matches(&Checkers, &[]))
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("error sending request"), "{msg}");
        assert!(!msg.contains(" for url ("), "{msg}");
        assert!(!msg.contains("hunter2"), "{msg}");
    }

    // ---- `--rrid`: an update that is not loaded ---------------------------- //

    /// A TeReGen serving `body` as `RRID`'s checker results, and a config
    /// pointing at it.
    async fn teregen_serving(body: serde_json::Value) -> (MockServer, Config) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(format!("/reports/{RRID}/checkers")))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
        let mut config = Config::default();
        config.teregen_api = server.uri();
        (server, config)
    }

    async fn dispatch(session: &mut Session, argv: &[&str]) -> Result<(), crate::EngineError> {
        let argv: Vec<String> = argv.iter().map(|a| (*a).to_owned()).collect();
        crate::dispatch_command(&Checkers, session, &argv).await
    }

    /// Every request the server saw was a `GET` carrying no credentials.
    async fn only_anonymous_gets(server: &MockServer) -> usize {
        let requests = server.received_requests().await.unwrap();
        for r in &requests {
            assert_eq!(r.method.as_str(), "GET", "{}", r.url);
            assert!(!r.headers.contains_key("authorization"), "{}", r.url);
        }
        requests.len()
    }

    /// With two other updates loaded, `--rrid` reads the named one exactly once
    /// (a fan-out would print it per loaded template, under banners) and leaves
    /// the registry, the active template and every host as they were.
    #[tokio::test]
    async fn rrid_reads_an_unloaded_update_once_and_touches_nothing_loaded() {
        let (server, config) = teregen_serving(nested_body()).await;
        let conn = mtui_hosts::MockConnection::new("h1");
        let probe = conn.clone();
        let target = mtui_hosts::Target::with_connection(
            "h1",
            mtui_types::enums::TargetState::Enabled,
            Box::new(conn),
        );
        let (mut session, buf) =
            crate::commands::testkit::session_with_targets("SUSE:Maintenance:1:1", vec![target]);
        session.templates.add(crate::commands::testkit::fake_report(
            "SUSE:Maintenance:2:2",
            &["h2"],
            "ok",
        ));
        session.config = config;
        let loaded = session.templates.rrids();
        let active = session.templates.active_rrid().map(str::to_owned);

        dispatch(&mut session, &["--rrid", RRID]).await.unwrap();

        let out = buf.contents();
        assert_eq!(
            out.matches(&format!("Checker results for {RRID}")).count(),
            1,
            "{out}"
        );
        assert!(!out.contains("==="), "no fan-out banner: {out}");
        assert_eq!(session.templates.rrids(), loaded);
        assert_eq!(session.templates.active_rrid().map(str::to_owned), active);
        assert!(probe.commands().is_empty(), "{:?}", probe.commands());
        assert!(probe.sftp_ops().is_empty(), "{:?}", probe.sftp_ops());
        assert_eq!(only_anonymous_gets(&server).await, 1);
    }

    #[tokio::test]
    async fn rrid_needs_nothing_loaded_and_loads_nothing() {
        let (server, config) = teregen_serving(nested_body()).await;
        let (mut session, buf) = empty_session();
        session.config = config;

        dispatch(&mut session, &["--rrid", RRID]).await.unwrap();

        assert!(
            buf.contents()
                .starts_with(&format!("Checker results for {RRID} — checker-alpha run")),
            "{}",
            buf.contents()
        );
        assert!(session.templates.rrids().is_empty());
        assert_eq!(session.templates.active_rrid(), None);
        assert_eq!(only_anonymous_gets(&server).await, 1);
    }

    /// The short spelling names the same update, so the request uses the
    /// canonical id.
    #[tokio::test]
    async fn rrid_takes_the_short_spelling() {
        let (server, config) = teregen_serving(serde_json::json!({"checkers": []})).await;
        let (mut session, buf) = empty_session();
        session.config = config;

        dispatch(&mut session, &["--rrid", "S:S:1.2:5"])
            .await
            .unwrap();

        assert_eq!(buf.contents(), format!("No checker results for {RRID}\n"));
        assert_eq!(only_anonymous_gets(&server).await, 1);
    }

    #[tokio::test]
    async fn rrid_of_a_classic_or_pi_update_is_answered_without_a_request() {
        for rrid in [
            "SUSE:Maintenance:46455:423390",
            "SUSE:PI:16.0:1",
            "SUSE:SLFO_Kernel:1.0:420",
        ] {
            let (server, config) = teregen_serving(nested_body()).await;
            let (mut session, buf) = empty_session();
            session.config = config;

            dispatch(&mut session, &["--rrid", rrid]).await.unwrap();

            assert_eq!(
                buf.contents(),
                format!(
                    "No checker results for {rrid} (TeReGen serves checker results for SLFO ids only)\n"
                )
            );
            assert_eq!(only_anonymous_gets(&server).await, 0, "{rrid}");
        }
    }

    /// A malformed id, or one whose maintenance component would add a URL path
    /// segment or a query, is refused before any request.
    #[tokio::test]
    async fn an_invalid_rrid_is_refused_before_any_request() {
        for bad in [
            "nonsense",
            "SUSE:SLFO:1.2/../../x:5",
            "SUSE:SLFO:1.2?a=b:5",
            "SUSE:SLFO:1\u{1b}[31m:5",
        ] {
            let (server, config) = teregen_serving(nested_body()).await;
            let (mut session, buf) = empty_session();
            session.config = config;

            let err = dispatch(&mut session, &["--rrid", bad]).await.unwrap_err();

            let msg = err.to_string();
            assert!(msg.contains("invalid --rrid"), "{bad}: {msg}");
            assert!(!msg.contains('\u{1b}'), "{bad}: {msg}");
            assert!(buf.contents().is_empty(), "{}", buf.contents());
            assert_eq!(only_anonymous_gets(&server).await, 0, "{bad}");
        }
    }

    #[tokio::test]
    async fn rrid_with_a_template_selector_is_refused() {
        for extra in [
            &["-T", "SUSE:Maintenance:1:1"][..],
            &["--all-templates"][..],
            &["--all-templates=false"][..],
        ] {
            let (server, config) = teregen_serving(nested_body()).await;
            let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
            session.config = config;
            let mut argv = vec!["--rrid", RRID];
            argv.extend_from_slice(extra);

            let err = dispatch(&mut session, &argv).await.unwrap_err();

            assert_eq!(
                err.to_string(),
                "rrid names its own update; it takes no template or all_templates",
                "{extra:?}"
            );
            session.is_repl = true;
            let err = dispatch(&mut session, &argv).await.unwrap_err();
            assert_eq!(
                err.to_string(),
                "--rrid names its own update; it takes no -T/--template or --all-templates",
                "{extra:?}"
            );
            assert_eq!(only_anonymous_gets(&server).await, 0, "{extra:?}");
        }
    }

    #[tokio::test]
    async fn a_cancelled_session_reads_nothing_for_rrid() {
        let (server, config) = teregen_serving(nested_body()).await;
        let (mut session, _buf) = empty_session();
        session.config = config;
        session.cancel_token().cancel();

        let err = dispatch(&mut session, &["--rrid", RRID]).await.unwrap_err();

        assert!(
            matches!(err, crate::EngineError::Command(CommandError::Cancelled(_))),
            "{err:?}"
        );
        assert_eq!(only_anonymous_gets(&server).await, 0);
    }

    /// Same contract as the loaded path: an unobserved cancel waits out the
    /// delay and the outer timeout fails the test.
    #[tokio::test]
    async fn a_cancel_while_waiting_stops_the_rrid_lookup() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(format!("/reports/{RRID}/checkers")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"checkers": []}))
                    .set_delay(std::time::Duration::from_secs(5)),
            )
            .mount(&server)
            .await;
        let (mut session, buf) = empty_session();
        session.config.teregen_api = server.uri();
        let cancel = session.cancel_token();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            cancel.cancel();
        });

        let err = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            dispatch(&mut session, &["--rrid", RRID]),
        )
        .await
        .expect("the wait must observe the cancel")
        .unwrap_err();

        assert!(
            matches!(err, crate::EngineError::Command(CommandError::Cancelled(_))),
            "{err:?}"
        );
        assert!(buf.contents().is_empty(), "{}", buf.contents());
    }
}
