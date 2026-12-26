//! The `run` command.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use async_trait::async_trait;
use clap::{Arg, ArgMatches};
use mtui_hosts::{ContendedSurface, LockOutcome, contended_lock_reason};

use super::support::{
    CompletionFlags, add_hosts_arg, complete_fanout_flags, completion_flags, page_host_output,
    per_host, select_hosts, stranded_locks,
};
use crate::command::{Command, Scope};
use crate::error::{CommandError, CommandResult};
use crate::session::Session;

static FLAGS: LazyLock<CompletionFlags> =
    LazyLock::new(|| completion_flags(&Run, &["hosts", "template", "all_templates"]));

/// Runs a command on a specified host or on all enabled targets.
///
/// Not guarded by the removal check `install`/`uninstall` run, which its help
/// points package transactions to.
///
/// Dispatched in parallel across every selected target; each host's input line,
/// exit code, stdout and any stderr are then paged to the display.
///
/// The positional tokens are re-quoted with `shlex::try_join`, so a token carrying
/// shell metacharacters (`sh -c "a; b"`, `$(...)`) reaches the remote shell
/// intact instead of being re-split by it.
pub struct Run;

#[async_trait]
impl Command for Run {
    fn name(&self) -> &'static str {
        "run"
    }

    fn about(&self) -> Option<&'static str> {
        Some(
            "Runs a command on a specified host or on all enabled targets. Package \
             transactions belong in install/uninstall, where the removal check applies.",
        )
    }

    fn scope(&self) -> Scope {
        Scope::Explicit
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        add_hosts_arg(cmd).arg(
            Arg::new("command")
                .num_args(0..)
                .trailing_var_arg(true)
                .allow_hyphen_values(true)
                .value_name("COMMAND")
                .help(
                    "Command as argv tokens (no shell); pipelines need three tokens: sh, -c, <line>",
                ),
        )
    }

    fn complete(&self, session: &Session, text: &str, line: &str) -> Vec<String> {
        complete_fanout_flags(session, &FLAGS, line, text)
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        let tokens: Vec<String> = args
            .get_many::<String>("command")
            .map(|it| it.cloned().collect())
            .unwrap_or_default();
        let command = shlex::try_join(tokens.iter().map(String::as_str))
            .map_err(|e| CommandError::Other(format!("invalid command: {e}")))?;

        let session_user = session.config.session_user.clone();
        let targets = session.targets_mut();
        let hosts = select_hosts(targets, args, true)?;
        if hosts.is_empty() {
            return Err(CommandError::NoRefhostsDefined);
        }

        // Every selected host must be `Acquired`. Unlike `hostslock`,
        // `Contended` and `Failed` block: running while another owner holds the
        // operation lock breaks the serialization it exists for. Anything else
        // rolls back and aborts without running.
        let selected: BTreeSet<String> = hosts.iter().cloned().collect();
        let outcomes = targets.lock("", Some(&selected)).await;

        // Classify under the `targets` borrow; display writes would be a second
        // `session` borrow, so they wait until it is released.
        let mut acquired: BTreeSet<String> = BTreeSet::new();
        let mut blocked: Vec<String> = Vec::new();
        let mut report: Vec<String> = Vec::new();
        for (host, outcome) in &outcomes {
            match outcome {
                LockOutcome::Acquired => {
                    acquired.insert(host.clone());
                }
                LockOutcome::Contended(owner) => {
                    report.push(format!(
                        "{host}: skipped, {}",
                        contended_lock_reason(owner, &session_user, ContendedSurface::Repl)
                    ));
                    blocked.push(host.clone());
                }
                LockOutcome::Failed(reason) => {
                    report.push(format!("{host}: lock FAILED ({reason})"));
                    blocked.push(host.clone());
                }
                LockOutcome::Skipped(reason) => {
                    report.push(format!("{host}: skipped, {reason}"));
                    blocked.push(host.clone());
                }
                LockOutcome::Released => {}
            }
        }

        if !blocked.is_empty() {
            if !acquired.is_empty() {
                report.extend(stranded_locks(
                    "run",
                    &targets.unlock(Some(&acquired)).await,
                ));
            }
            for line in &report {
                session.display.println(line);
            }
            blocked.sort();
            return Err(CommandError::Other(format!(
                "could not lock: {}",
                blocked.join(", ")
            )));
        }

        targets.run(per_host(&command, &hosts)).await;
        let stranded = stranded_locks("run", &targets.unlock(Some(&selected)).await);

        let mut output: Vec<String> = Vec::new();
        // A non-zero remote exit is often expected, so this stays `Ok` and the
        // summary line below is the signal. Collected under the `targets`
        // borrow; hosts that ran nothing are skipped.
        let mut failed: Vec<(String, i16)> = Vec::new();
        let mut roll: Vec<String> = Vec::new();
        // Snapshot per-host results for block folding; grouping preserves
        // first-seen order so output stays deterministic.
        struct HostOut {
            name: String,
            lastin: String,
            lastout: String,
            lasterr: String,
            lastexit: Option<i16>,
        }
        let mut snaps: Vec<HostOut> = Vec::new();
        for name in &hosts {
            let Some(t) = targets.get(name) else {
                continue;
            };
            roll.push(roll_entry(name, t.lastexit()));
            snaps.push(HostOut {
                name: name.clone(),
                lastin: t.lastin().to_owned(),
                lastout: t.lastout().to_owned(),
                lasterr: t.lasterr().to_owned(),
                lastexit: t.lastexit(),
            });
            if let Some(code) = t.lastexit()
                && code != 0
            {
                failed.push((name.clone(), code));
            }
        }
        // Group identical clean-success blocks in first-seen order (h1,h3 can
        // precede h2); errors never share a body.
        let mut groups: Vec<(HostOut, Vec<String>)> = Vec::new();
        for snap in snaps {
            let mut placed = false;
            for (rep, names) in &mut groups {
                if rep.lastin == snap.lastin
                    && rep.lastout == snap.lastout
                    && rep.lasterr == snap.lasterr
                    && rep.lastexit == snap.lastexit
                    && crate::fold::can_fold_block(&snap.lastout, &snap.lasterr, snap.lastexit)
                {
                    names.push(snap.name.clone());
                    placed = true;
                    break;
                }
            }
            if !placed {
                let name = snap.name.clone();
                groups.push((snap, vec![name]));
            }
        }
        // Fold only clean-success bodies; a failed host's lines stay verbatim
        // so keyword-less repeats on a failure never fold away.
        for (rep, names) in &groups {
            if names.len() > 1 {
                output.push(format!(
                    "{}:-> {} [{}]",
                    names.join(", "),
                    rep.lastin,
                    fmt_exit(rep.lastexit)
                ));
                if !rep.lastout.trim().is_empty() {
                    let body: Vec<String> = rep.lastout.split('\n').map(str::to_owned).collect();
                    output.extend(crate::fold::fold_output(&body));
                }
                output.push(crate::fold::hosts_marker(names.len()));
            } else {
                output.push(format!(
                    "{}:-> {} [{}]",
                    names[0],
                    rep.lastin,
                    fmt_exit(rep.lastexit)
                ));
                if !rep.lastout.trim().is_empty()
                    && crate::fold::can_fold_block(&rep.lastout, &rep.lasterr, rep.lastexit)
                {
                    let body: Vec<String> = rep.lastout.split('\n').map(str::to_owned).collect();
                    output.extend(crate::fold::fold_output(&body));
                } else if !rep.lastout.trim().is_empty() {
                    output.extend(rep.lastout.split('\n').map(str::to_owned));
                }
                if !rep.lasterr.is_empty() {
                    output.push("stderr:".to_owned());
                    output.extend(rep.lasterr.split('\n').map(str::to_owned));
                }
            }
        }
        failed.sort();
        let mut verdict: Vec<String> = Vec::new();
        if !failed.is_empty() {
            let summary: Vec<String> = failed
                .iter()
                .map(|(name, code)| format!("{name} (exit {code})"))
                .collect();
            verdict.push(format!("FAILED on {}", summary.join(", ")));
        }
        // The command ran, so a lock left behind is reported without failing it.
        verdict.extend(stranded);

        // Printed above the paged body so the verdict survives
        // `mcp_max_output_bytes`'s head-keeping cap even when the body is cut.
        if !roll.is_empty() {
            session
                .display
                .println(&format!("run completed on {}", roll.join(", ")));
        }
        for line in &verdict {
            session.display.println(line);
        }

        page_host_output(session, &output).await;

        // The REPL also gets a trailing verdict, since a terminal user reads
        // the bottom of a paged screen, not the (already scrolled-off) head.
        if session.is_repl {
            for line in &verdict {
                session.display.println(line);
            }
        }
        Ok(())
    }
}

/// Renders an optional exit code, printing `None` when absent.
fn fmt_exit(code: Option<i16>) -> String {
    match code {
        Some(c) => c.to_string(),
        None => "None".to_owned(),
    }
}

/// One roll-call entry, e.g. `h1 (exit 0)`, via [`fmt_exit`] so a host that
/// never ran (`exit` is `None`) matches the per-host banner's `[None]` rather
/// than silently rendering `(exit 0)`.
fn roll_entry(name: &str, exit: Option<i16>) -> String {
    format!("{name} (exit {})", fmt_exit(exit))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testkit::{
        empty_session, fake_report, matches, session_scripting_multi, session_with_hosts,
    };

    #[test]
    fn name_and_fanout_scope() {
        assert_eq!(Run.name(), "run");
        assert_eq!(Run.scope(), Scope::Explicit);
    }

    #[test]
    fn fmt_exit_renders_none_and_code() {
        assert_eq!(fmt_exit(None), "None");
        assert_eq!(fmt_exit(Some(0)), "0");
        assert_eq!(fmt_exit(Some(7)), "7");
    }

    #[test]
    fn complete_offers_target_flag_templates_and_hosts() {
        let (session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1", "h2"], "linux");
        // Empty tail → the -t flag, the loaded RRID, and every host name.
        let all = Run.complete(&session, "", "run ");
        assert!(all.contains(&"-t".to_owned()), "{all:?}");
        assert!(all.contains(&"--target".to_owned()), "{all:?}");
        assert!(all.contains(&"SUSE:Maintenance:1:1".to_owned()), "{all:?}");
        assert!(
            all.contains(&"h1".to_owned()) && all.contains(&"h2".to_owned()),
            "{all:?}"
        );

        assert_eq!(Run.complete(&session, "h1", "run h1"), vec!["h1"]);

        // Once -t is on the line, neither synonym is offered again.
        let after = Run.complete(&session, "", "run -t h1 ");
        assert!(!after.contains(&"-t".to_owned()) && !after.contains(&"--target".to_owned()));
    }

    fn run_complete(text: &str, line: &str) -> Vec<String> {
        let (session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1", "h2"], "linux");
        Run.complete(&session, text, line)
    }

    #[test]
    fn complete_menu_order_is_target_templates_rrids_hosts() {
        assert_eq!(
            run_complete("", "run "),
            [
                "-t",
                "--target",
                "-T",
                "--template",
                "--all-templates",
                "SUSE:Maintenance:1:1",
                "h1",
                "h2",
            ]
        );
        assert_eq!(
            run_complete("--", "run --"),
            ["--target", "--template", "--all-templates"]
        );
    }

    #[test]
    fn complete_drops_a_used_flag_under_either_spelling() {
        assert_eq!(
            run_complete("-", "run --target h1 -"),
            ["-T", "--template", "--all-templates"]
        );
        assert_eq!(
            run_complete("-", "run -T SUSE:Maintenance:1:1 -"),
            ["-t", "--target", "--all-templates"]
        );
    }

    #[test]
    fn complete_ignores_the_spelling_of_the_command_word() {
        assert_eq!(
            run_complete("-", "r --all-templates -"),
            ["-t", "--target", "-T", "--template"]
        );
    }

    #[test]
    fn complete_exact_flag_short_circuits_and_prefixes_reach_dynamic_names() {
        assert_eq!(run_complete("-T", "run "), ["-T"]);
        assert_eq!(run_complete("--target", "run "), ["--target"]);
        assert_eq!(run_complete("SUSE", "run SUSE"), ["SUSE:Maintenance:1:1"]);
        assert_eq!(run_complete("h", "run h"), ["h1", "h2"]);
        assert_eq!(run_complete("h1", "run h1"), ["h1"]);
    }

    #[test]
    fn complete_on_empty_session_does_not_panic() {
        let (session, _buf) = empty_session();
        let out = Run.complete(&session, "-", "run -");
        assert!(out.contains(&"-t".to_owned()));
    }

    #[tokio::test]
    async fn a_reservation_a_reboot_wiped_is_back_and_kept_after_the_run() {
        use mtui_hosts::Connection as _;
        for comment in ["testing of SUSE:PI:1.2:5", "my test"] {
            let mut conn = MockConnection::new("h1");
            let mut target =
                Target::with_connection("h1", TargetState::Enabled, Box::new(conn.clone()));
            target.lock(comment).await.unwrap();
            conn.sftp_remove(std::path::Path::new(LOCK_PATH))
                .await
                .unwrap();
            let (mut session, _buf) = session_with_targets("SUSE:Maintenance:1:1", vec![target]);

            Run.call(&mut session, &matches(&Run, &["true"]))
                .await
                .unwrap();

            let line = String::from_utf8(conn.file_contents(LOCK_PATH).unwrap_or_default());
            assert!(line.as_ref().unwrap().ends_with(comment), "{line:?}");
        }
    }

    #[tokio::test]
    async fn runs_across_all_hosts_and_aggregates_output() {
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1", "h2"], "linux");
        let args = matches(&Run, &["uname", "-a"]);
        Run.call(&mut session, &args).await.unwrap();

        let out = buf.contents();
        // Identical clean blocks share one body with a combined banner.
        assert!(out.contains("h1, h2:->"), "missing combined banner: {out}");
        assert!(
            out.contains("…[output identical on 2 hosts folded]"),
            "{out}"
        );
        assert_eq!(out.matches("linux").count(), 1, "shared body once: {out}");
        assert!(
            out.contains("run completed on h1 (exit 0), h2 (exit 0)"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn quotes_metacharacters_as_a_single_token() {
        // The mock echoes the exact command it received into `lastin`.
        let (mut session, buf) = session_scripting_multi(
            "SUSE:Maintenance:1:1",
            "h1",
            &[("sh -c 'a; b'", "done"), ("sh -c 'a | b'", "done")],
        );
        let args = matches(&Run, &["sh", "-c", "a; b"]);
        Run.call(&mut session, &args).await.unwrap();
        assert_eq!(
            session.targets().get("h1").unwrap().lastin(),
            "sh -c 'a; b'"
        );
        assert!(buf.contents().contains("h1:-> sh -c 'a; b' [0]"));

        // The pipeline form the COMMAND help sends callers to must survive
        // try_join as three tokens, not collapse into one quoted word.
        let args = matches(&Run, &["sh", "-c", "a | b"]);
        Run.call(&mut session, &args).await.unwrap();
        assert_eq!(
            session.targets().get("h1").unwrap().lastin(),
            "sh -c 'a | b'"
        );
    }

    #[tokio::test]
    async fn nonzero_exit_appends_failed_summary_but_returns_ok() {
        use crate::commands::testkit::session_with_targets;
        use mtui_hosts::{MockConnection, Target};
        use mtui_types::enums::TargetState;
        use mtui_types::hostlog::CommandLog;

        // The summary lists only the failures, sorted, and the command still
        // succeeds.
        let targets: Vec<Target> = [("h1", 0i16), ("h3", 127), ("h2", 1)]
            .into_iter()
            .map(|(name, code)| {
                let conn =
                    MockConnection::new(name).with_default(CommandLog::new("", "out", "", code, 0));
                Target::with_connection(name, TargetState::Enabled, Box::new(conn))
            })
            .collect();
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", targets);
        let args = matches(&Run, &["false"]);
        Run.call(&mut session, &args).await.unwrap();

        let out = buf.contents();
        let verdict = out
            .find("FAILED on h2 (exit 1), h3 (exit 127)")
            .expect("missing/wrong summary");
        let diag = out.find("h1:->").expect("missing h1 banner");
        assert!(verdict < diag, "verdict must precede the body: {out:?}");
        assert_eq!(
            out.matches("FAILED on").count(),
            1,
            "headless session prints the verdict exactly once: {out:?}"
        );
    }

    #[tokio::test]
    async fn all_zero_exit_appends_no_failed_summary() {
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1", "h2"], "linux");
        let args = matches(&Run, &["true"]);
        Run.call(&mut session, &args).await.unwrap();

        let out = buf.contents();
        assert!(!out.contains("FAILED on"), "unexpected summary: {out}");
        let roll = out
            .find("run completed on h1 (exit 0), h2 (exit 0)")
            .expect("missing roll-call");
        let diag = out.find("h1, h2:->").expect("missing combined banner");
        assert!(roll < diag, "roll-call must precede the body: {out:?}");
    }

    #[test]
    fn roll_entry_renders_none_exit_not_zero() {
        // Guards the roll-call composition against a silent `unwrap_or(0)`: a
        // host that never ran must render `(exit None)`, matching the
        // per-host banner's `[None]`.
        assert_eq!(roll_entry("h1", None), "h1 (exit None)");
        assert_eq!(roll_entry("h1", Some(0)), "h1 (exit 0)");
    }

    #[tokio::test]
    #[serial_test::serial(env)]
    #[allow(unsafe_code)]
    async fn interactive_pages_output_and_keeps_failed_summary() {
        use crate::commands::testkit::session_with_targets;
        use mtui_hosts::{MockConnection, Prompter, Target};
        use mtui_types::enums::TargetState;
        use mtui_types::hostlog::CommandLog;

        // A tiny screen forces paging and the prompter quits after the first
        // screen; the FAILED summary prints after the body, so it must survive
        // that. `ACCTEST_*` is process-global, hence `#[serial(env)]`.
        unsafe {
            std::env::set_var("ACCTEST_COLS", "80");
            std::env::set_var("ACCTEST_ROWS", "3");
        }
        let targets: Vec<Target> = [("h1", 0i16), ("h2", 1)]
            .into_iter()
            .map(|(name, code)| {
                let conn =
                    MockConnection::new(name).with_default(CommandLog::new("", "out", "", code, 0));
                Target::with_connection(name, TargetState::Enabled, Box::new(conn))
            })
            .collect();
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", targets);
        session.is_repl = true;
        session.set_prompter(Prompter::new(std::sync::Arc::new(|_t: String| {
            Box::pin(async move { Ok("q".to_owned()) })
                as std::pin::Pin<
                    Box<dyn std::future::Future<Output = std::io::Result<String>> + Send>,
                >
        })));
        let args = matches(&Run, &["false"]);
        Run.call(&mut session, &args).await.unwrap();
        unsafe {
            std::env::remove_var("ACCTEST_COLS");
            std::env::remove_var("ACCTEST_ROWS");
        }

        let out = buf.contents();
        assert_eq!(
            out.matches("FAILED on h2 (exit 1)").count(),
            2,
            "REPL prints the verdict above the body and again after it: {out}"
        );
        let first = out.find("FAILED on h2 (exit 1)").expect("verdict present");
        let diag = out.find("h1:->").expect("missing h1 banner");
        assert!(first < diag, "first verdict must precede the body: {out}");
    }

    /// The REPL's pager shows no userinfo of a URL its filter joins, and no
    /// less of a line with nothing to drop; headless output is the record.
    #[tokio::test]
    #[serial_test::serial(env)]
    #[allow(unsafe_code)]
    async fn paged_host_output_is_masked_as_it_is_shown() {
        use crate::commands::testkit::session_with_targets;
        use mtui_hosts::{MockConnection, Target};
        use mtui_types::enums::TargetState;
        use mtui_types::hostlog::CommandLog;

        let given = "see https://alice:s3cret\u{9b}@host.example/p\u{7}";
        let record = r#"{"a":"https://host","email":"a@b.c"}"#;
        let shown = |is_repl: bool| async move {
            let conn = MockConnection::new("h1").with_default(CommandLog::new(
                "",
                format!("{given}\n{record}\r\n"),
                "",
                0,
                0,
            ));
            let target = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
            let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", vec![target]);
            session.is_repl = is_repl;
            Run.call(&mut session, &matches(&Run, &["true"]))
                .await
                .unwrap();
            buf.contents()
        };
        unsafe {
            std::env::set_var("ACCTEST_COLS", "80");
            std::env::set_var("ACCTEST_ROWS", "40");
        }
        let (repl, headless) = (shown(true).await, shown(false).await);
        unsafe {
            std::env::remove_var("ACCTEST_COLS");
            std::env::remove_var("ACCTEST_ROWS");
        }
        assert!(
            repl.contains("\nsee https://***@host.example/p\n"),
            "{repl:?}"
        );
        assert!(repl.contains(&format!("\n{record}\n")), "{repl:?}");
        // Headless output is the stored record, unfiltered but masked.
        assert!(
            headless.contains("\nsee https://***@host.example/p\u{7}\n"),
            "{headless:?}"
        );
    }

    #[tokio::test]
    async fn no_hosts_is_no_refhosts_defined() {
        let (mut session, _buf) = empty_session();
        let args = matches(&Run, &["true"]);
        let err = Run.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::NoRefhostsDefined));
    }

    #[tokio::test]
    async fn unknown_named_host_errors() {
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(&Run, &["-t", "ghost", "true"]);
        let err = Run.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(_)));
    }

    /// Where a foreign lock is planted to script a `Contended` outcome; mirrors
    /// `TARGET_LOCK_PATH` in `mtui-hosts`.
    const LOCK_PATH: &str = "/var/lock/mtui.lock";

    use crate::commands::testkit::session_with_targets;
    use mtui_hosts::{MockConnection, Target};
    use mtui_types::enums::TargetState;
    use mtui_types::hostlog::CommandLog;

    /// A free, enabled host that locks cleanly (Acquired) and echoes its run.
    fn free_host(name: &str) -> Target {
        let conn = MockConnection::new(name).with_default(CommandLog::new("", "ok", "", 0, 0));
        Target::with_connection(name, TargetState::Enabled, Box::new(conn))
    }

    /// An enabled host carrying a foreign operation lock → `Contended`.
    fn foreign_locked_host(name: &str) -> Target {
        let conn = MockConnection::new(name)
            .with_default(CommandLog::new("", "ok", "", 0, 0))
            .with_file(LOCK_PATH, b"1700000000:alice:4242:busy".to_vec());
        Target::with_connection(name, TargetState::Enabled, Box::new(conn))
    }

    /// An enabled host whose lock-file write hard-fails → `Failed`.
    fn lock_failing_host(name: &str) -> Target {
        let conn = MockConnection::new(name)
            .with_default(CommandLog::new("", "ok", "", 0, 0))
            .with_exclusive_write_error(LOCK_PATH);
        Target::with_connection(name, TargetState::Enabled, Box::new(conn))
    }

    /// An enabled host carrying *this* user's lock stamped by a different PID.
    ///
    /// `TargetLock::is_mine` matches on the PID too, so this is contention —
    /// but it is the caller's own leftover, and the report must say so (#521).
    fn own_stranded_lock_line() -> Vec<u8> {
        let me = mtui_config::Config::default().session_user;
        format!("1700000000:{me}:{}", std::process::id() + 1).into_bytes()
    }

    #[tokio::test]
    async fn contended_host_aborts_without_running_and_rolls_back() {
        // One `Contended` host must abort the whole run: neither host executes,
        // and h1's acquired lock is rolled back.
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![free_host("h1"), foreign_locked_host("h2")],
        );
        // Pin the caller's identity so the "not you" branch is the one taken
        // whatever `$USER` the suite runs as.
        session.config.session_user = "bob".to_owned();
        let args = matches(&Run, &["true"]);
        let err = Run.call(&mut session, &args).await.unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("could not lock") && m.contains("h2")),
            "expected lock-abort error naming h2, got {err:?}"
        );
        let out = buf.contents();
        assert!(
            out.contains(
                "h2: skipped, held by alice since Tuesday, 14.11.2023 22:13 UTC, possibly a \
                 live mtui; check list_locks (unlock --force clears every selected host)"
            ),
            "{out}"
        );
        assert!(
            !out.contains("mtui of yours") && !out.contains("(you)"),
            "a colleague's lock must not be reported as the caller's own: {out}"
        );

        let targets = session.targets_mut();
        assert!(targets.get("h1").unwrap().lastexit().is_none(), "h1 ran");
        assert!(targets.get("h2").unwrap().lastexit().is_none(), "h2 ran");
        assert!(
            !targets.get_mut("h1").unwrap().is_locked().await.unwrap(),
            "h1 lock not rolled back"
        );
    }

    #[tokio::test]
    async fn contention_on_the_callers_own_stranded_lock_names_them() {
        // Same user, foreign PID: still not `is_mine` (the PID check serialises
        // one tester's concurrent zypper transactions), so the report must name
        // the caller — hedged, because that signature is a *live* sibling mtui
        // as readily as a strand — and send them to `list_locks` rather than at
        // the whole-group `--force` (#521). The lock stays put.
        let line = own_stranded_lock_line();
        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "ok", "", 0, 0))
            .with_file(LOCK_PATH, line.clone());
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(conn.clone()),
            )],
        );
        let me = session.config.session_user.clone();
        let args = matches(&Run, &["true"]);
        let err = Run.call(&mut session, &args).await.unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("could not lock") && m.contains("h1")),
            "{err:?}"
        );
        let out = buf.contents();
        assert!(out.contains(&format!("held by {me} (you)")), "{out}");
        assert!(out.contains("possibly another mtui of yours"), "{out}");
        assert!(
            out.contains("check list_locks and your other sessions"),
            "{out}"
        );
        assert!(
            out.contains("unlock --force clears every selected host"),
            "{out}"
        );
        assert!(!out.contains("possibly a live mtui"), "{out}");
        assert_eq!(conn.file_contents(LOCK_PATH), Some(line));
        assert!(
            session
                .targets_mut()
                .get("h1")
                .unwrap()
                .lastexit()
                .is_none(),
            "h1 ran under a lock it does not hold"
        );
    }

    #[tokio::test]
    async fn lock_failure_aborts_without_running_and_rolls_back() {
        // A `Failed` host aborts on the same terms as a `Contended` one.
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![free_host("h1"), lock_failing_host("h2")],
        );
        let args = matches(&Run, &["true"]);
        let err = Run.call(&mut session, &args).await.unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("could not lock") && m.contains("h2")),
            "expected lock-abort error naming h2, got {err:?}"
        );
        assert!(buf.contents().contains("h2: lock FAILED"));

        let targets = session.targets_mut();
        assert!(targets.get("h1").unwrap().lastexit().is_none(), "h1 ran");
        assert!(targets.get("h2").unwrap().lastexit().is_none(), "h2 ran");
        assert!(
            !targets.get_mut("h1").unwrap().is_locked().await.unwrap(),
            "h1 lock not rolled back"
        );
    }

    #[tokio::test]
    async fn unselected_bad_host_does_not_block_scoped_run() {
        // h2 is foreign-locked but unselected, so its lock must stay untouched.
        let (mut session, _buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![free_host("h1"), foreign_locked_host("h2")],
        );
        let args = matches(&Run, &["-t", "h1", "true"]);
        Run.call(&mut session, &args).await.unwrap();

        let targets = session.targets_mut();
        assert_eq!(
            targets.get("h1").unwrap().lastexit(),
            Some(0),
            "h1 should have run"
        );
        assert!(
            targets.get("h2").unwrap().lastexit().is_none(),
            "unselected h2 must not run"
        );
        assert!(
            targets.get_mut("h2").unwrap().is_locked().await.unwrap(),
            "unselected h2 lock must be untouched"
        );
    }

    #[tokio::test]
    async fn all_acquired_runs_and_unlocks_selected() {
        let (mut session, _buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![free_host("h1"), free_host("h2")],
        );
        let args = matches(&Run, &["true"]);
        Run.call(&mut session, &args).await.unwrap();

        let targets = session.targets_mut();
        assert_eq!(targets.get("h1").unwrap().lastexit(), Some(0));
        assert_eq!(targets.get("h2").unwrap().lastexit(), Some(0));
        assert!(!targets.get_mut("h1").unwrap().is_locked().await.unwrap());
        assert!(!targets.get_mut("h2").unwrap().is_locked().await.unwrap());
    }

    /// An enabled host that locks and runs, but whose lock file cannot be removed.
    fn unlock_failing_host(name: &str) -> Target {
        let conn = MockConnection::new(name)
            .with_default(CommandLog::new("", "ok", "", 0, 0))
            .failing_sftp_remove();
        Target::with_connection(name, TargetState::Enabled, Box::new(conn))
    }

    /// The reply lines about an unreleased operation lock.
    fn stranded_lines(out: &str) -> Vec<&str> {
        out.lines()
            .filter(|l| l.contains("operation lock did not release"))
            .collect()
    }

    fn assert_names_stranded_host(line: &str, host: &str) {
        assert!(
            line.starts_with(&format!(
                "the run operation lock did not release on {host}: "
            )) && line.ends_with(
                " (check with `list_locks` and retry `unlock -t <host>` once the host is \
                 reachable)"
            ),
            "{line}"
        );
    }

    #[tokio::test]
    async fn a_lock_that_does_not_release_is_named_above_the_output() {
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![
                unlock_failing_host("h1"),
                free_host("h2"),
                unlock_failing_host("h3"),
            ],
        );
        let args = matches(&Run, &["true"]);
        Run.call(&mut session, &args)
            .await
            .expect("the command itself ran");

        let out = buf.contents();
        let lines = stranded_lines(&out);
        assert_eq!(lines.len(), 2, "{out}");
        assert_names_stranded_host(lines[0], "h1");
        assert_names_stranded_host(lines[1], "h3");
        let rest: Vec<&str> = out.lines().filter(|l| !lines.contains(l)).collect();
        assert_eq!(
            rest,
            [
                "run completed on h1 (exit 0), h2 (exit 0), h3 (exit 0)",
                "h1, h2, h3:->  [0]",
                "ok",
                "\u{2026}[output identical on 3 hosts folded]",
            ],
            "{out}"
        );
        assert!(
            out.find(lines[1]) < out.find(":->"),
            "must survive the head-keeping cap: {out}"
        );
    }

    #[tokio::test]
    #[serial_test::serial(env)]
    #[allow(unsafe_code)]
    async fn the_repl_repeats_an_unreleased_lock_after_the_output() {
        unsafe {
            std::env::set_var("ACCTEST_COLS", "80");
            std::env::set_var("ACCTEST_ROWS", "40");
        }
        let (mut session, buf) =
            session_with_targets("SUSE:Maintenance:1:1", vec![unlock_failing_host("h1")]);
        session.is_repl = true;
        let args = matches(&Run, &["true"]);
        let result = Run.call(&mut session, &args).await;
        unsafe {
            std::env::remove_var("ACCTEST_COLS");
            std::env::remove_var("ACCTEST_ROWS");
        }
        result.unwrap();

        let out = buf.contents();
        assert_eq!(stranded_lines(&out).len(), 2, "{out}");
        assert_names_stranded_host(out.lines().last().unwrap(), "h1");
    }

    #[tokio::test]
    async fn a_rollback_that_does_not_release_is_named_beside_the_lock_error() {
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![unlock_failing_host("h1"), foreign_locked_host("h2")],
        );
        let args = matches(&Run, &["true"]);
        let err = Run.call(&mut session, &args).await.unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m) if m == "could not lock: h2"),
            "{err:?}"
        );
        let out = buf.contents();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2, "{out}");
        assert!(lines[0].starts_with("h2: skipped, held by alice"), "{out}");
        assert_names_stranded_host(lines[1], "h1");
    }

    /// A host whose lock file is created, but whose lease write then fails.
    fn lease_write_failing_conn(name: &str) -> MockConnection {
        MockConnection::new(name)
            .with_default(CommandLog::new("", "ok", "", 0, 0))
            .with_host_time(1_700_000_000)
            .with_failing_touch()
            .with_overwrite_error(LOCK_PATH)
    }

    fn leased(conn: &MockConnection) -> Target {
        let mut target =
            Target::with_connection("h1", TargetState::Enabled, Box::new(conn.clone()));
        target.set_lease(mtui_hosts::lease::LeaseKeeper::new(
            "inst01",
            &mtui_config::Config::default(),
        ));
        target
    }

    #[tokio::test]
    async fn a_lock_created_before_its_acquire_failed_is_released() {
        let conn = lease_write_failing_conn("h1");
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", vec![leased(&conn)]);
        let args = matches(&Run, &["true"]);
        let err = Run.call(&mut session, &args).await.unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m) if m == "could not lock: h1"),
            "{err:?}"
        );
        assert_eq!(
            buf.contents(),
            "h1: lock FAILED (sftp error on h1: scripted overwrite failure: \
             /var/lock/mtui.lock)\n"
        );
        assert_eq!(conn.file_contents(LOCK_PATH), None);
    }

    #[tokio::test]
    async fn a_lock_created_before_its_acquire_failed_is_named_when_it_stays() {
        let conn = lease_write_failing_conn("h1").failing_sftp_remove();
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", vec![leased(&conn)]);
        let args = matches(&Run, &["true"]);
        Run.call(&mut session, &args).await.unwrap_err();

        assert_eq!(
            buf.contents(),
            "h1: lock FAILED (sftp error on h1: scripted overwrite failure: \
             /var/lock/mtui.lock; the operation lock did not release on h1: sftp error on h1: \
             scripted sftp_remove failure (check with `list_locks` and retry `unlock -t <host>` \
             once the host is reachable))\n"
        );
        assert!(conn.file_contents(LOCK_PATH).is_some());
    }

    #[tokio::test]
    async fn a_reservation_kept_by_the_release_is_not_reported() {
        let (mut session, buf) =
            session_with_targets("SUSE:Maintenance:1:1", vec![free_host("h1")]);
        session.targets_mut().lock("mine", None).await;
        let args = matches(&Run, &["true"]);
        Run.call(&mut session, &args).await.unwrap();
        assert_eq!(
            buf.contents(),
            "run completed on h1 (exit 0)\nh1:->  [0]\nok\n"
        );
    }

    #[tokio::test]
    async fn repetitive_success_folds_to_budget() {
        let spam = "spam\n".repeat(20).trim_end().to_owned();
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![
                Target::with_connection(
                    "h1",
                    TargetState::Enabled,
                    Box::new(
                        MockConnection::new("h1")
                            .with_default(CommandLog::new("", &spam, "", 0, 0)),
                    ),
                ),
                Target::with_connection(
                    "h2",
                    TargetState::Enabled,
                    Box::new(
                        MockConnection::new("h2")
                            .with_default(CommandLog::new("", &spam, "", 0, 0)),
                    ),
                ),
            ],
        );
        let args = matches(&Run, &["true"]);
        Run.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(
            out.contains("run completed on h1 (exit 0), h2 (exit 0)"),
            "{out}"
        );
        assert!(out.contains("identical"), "success spam must fold: {out}");
        assert!(out.lines().count() < 15, "folded to budget: {out}");
    }

    #[tokio::test]
    async fn non_adjacent_identical_hosts_regroup_in_first_seen_order() {
        // h1/h3 match around a differing h2: only first-seen grouping shares
        // one `h1, h3` body with h2 separate; merging with just the preceding
        // group would print three solo banners instead.
        let target = |name: &str, out: &str| {
            Target::with_connection(
                name,
                TargetState::Enabled,
                Box::new(
                    MockConnection::new(name).with_default(CommandLog::new("", out, "", 0, 0)),
                ),
            )
        };
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![
                target("h1", "same"),
                target("h2", "other"),
                target("h3", "same"),
            ],
        );
        let args = matches(&Run, &["true"]);
        Run.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        let shared = out
            .find("h1, h3:->")
            .expect("missing regrouped banner: {out}");
        let solo = out.find("h2:->").expect("missing h2 banner: {out}");
        assert!(shared < solo, "first-seen order: {out:?}");
        assert_eq!(out.matches("same").count(), 1, "shared body once: {out:?}");
        assert!(
            out.contains("…[output identical on 2 hosts folded]"),
            "{out:?}"
        );
        assert_eq!(out.matches(":->").count(), 2, "two banners: {out:?}");
    }

    #[tokio::test]
    async fn differing_outputs_do_not_fold() {
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![
                Target::with_connection(
                    "h1",
                    TargetState::Enabled,
                    Box::new(
                        MockConnection::new("h1")
                            .with_default(CommandLog::new("", "one", "", 0, 0)),
                    ),
                ),
                Target::with_connection(
                    "h2",
                    TargetState::Enabled,
                    Box::new(
                        MockConnection::new("h2")
                            .with_default(CommandLog::new("", "two", "", 0, 0)),
                    ),
                ),
            ],
        );
        let args = matches(&Run, &["true"]);
        Run.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("h1:->"), "{out}");
        assert!(out.contains("h2:->"), "{out}");
        assert!(
            !out.contains("identical"),
            "distinct bodies must not fold: {out}"
        );
    }

    #[tokio::test]
    async fn error_output_never_folds_and_verdict_survives() {
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![
                Target::with_connection(
                    "h1",
                    TargetState::Enabled,
                    Box::new(
                        MockConnection::new("h1").with_default(CommandLog::new("", "ok", "", 0, 0)),
                    ),
                ),
                Target::with_connection(
                    "h2",
                    TargetState::Enabled,
                    Box::new(
                        MockConnection::new("h2")
                            .with_default(CommandLog::new("", "ok", "boom", 1, 0)),
                    ),
                ),
            ],
        );
        let args = matches(&Run, &["false"]);
        Run.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(
            out.contains("run completed on h1 (exit 0), h2 (exit 1)"),
            "{out}"
        );
        assert!(out.contains("FAILED on h2 (exit 1)"), "{out}");
        assert!(out.contains("stderr:"), "{out}");
        assert!(out.contains("boom"), "{out}");
        assert!(!out.contains("identical on 2 hosts"), "{out}");
    }

    #[tokio::test]
    async fn failed_host_repeats_never_fold() {
        let spam = "boom\n".repeat(5).trim_end().to_owned();
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(
                    MockConnection::new("h1").with_default(CommandLog::new("", &spam, "", 1, 0)),
                ),
            )],
        );
        let args = matches(&Run, &["false"]);
        Run.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("FAILED on h1 (exit 1)"), "{out}");
        assert_eq!(out.matches("boom").count(), 5, "all repeats survive: {out}");
        assert!(
            !out.contains("identical"),
            "failure repeats must not fold: {out}"
        );
    }

    #[tokio::test]
    async fn failed_stderr_repeats_never_fold() {
        let spam = "boom\n".repeat(5).trim_end().to_owned();
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(
                    MockConnection::new("h1").with_default(CommandLog::new("", "ok", &spam, 1, 0)),
                ),
            )],
        );
        let args = matches(&Run, &["false"]);
        Run.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("stderr:"), "{out}");
        assert_eq!(
            out.matches("boom").count(),
            5,
            "all stderr repeats survive: {out}"
        );
        assert!(!out.contains("identical lines folded"), "{out}");
    }

    #[tokio::test]
    async fn single_host_success_spam_folds() {
        let spam = "spam\n".repeat(5).trim_end().to_owned();
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(
                    MockConnection::new("h1").with_default(CommandLog::new("", &spam, "", 0, 0)),
                ),
            )],
        );
        let args = matches(&Run, &["true"]);
        Run.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("…[4 identical lines folded]"), "{out}");
        assert_eq!(out.matches("spam").count(), 1, "{out}");
    }

    #[tokio::test]
    async fn error_content_blocks_sharing_despite_equal_blocks() {
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![
                Target::with_connection(
                    "h1",
                    TargetState::Enabled,
                    Box::new(MockConnection::new("h1").with_default(CommandLog::new(
                        "",
                        "error: boom",
                        "",
                        0,
                        0,
                    ))),
                ),
                Target::with_connection(
                    "h2",
                    TargetState::Enabled,
                    Box::new(MockConnection::new("h2").with_default(CommandLog::new(
                        "",
                        "error: boom",
                        "",
                        0,
                        0,
                    ))),
                ),
            ],
        );
        let args = matches(&Run, &["true"]);
        Run.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("h1:->"), "{out}");
        assert!(out.contains("h2:->"), "{out}");
        assert!(!out.contains("identical on 2 hosts"), "{out}");
        assert_eq!(out.matches("error: boom").count(), 2, "{out}");
    }

    #[tokio::test]
    async fn empty_success_shares_one_banner() {
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![
                Target::with_connection(
                    "h1",
                    TargetState::Enabled,
                    Box::new(
                        MockConnection::new("h1").with_default(CommandLog::new("", "", "", 0, 0)),
                    ),
                ),
                Target::with_connection(
                    "h2",
                    TargetState::Enabled,
                    Box::new(
                        MockConnection::new("h2").with_default(CommandLog::new("", "", "", 0, 0)),
                    ),
                ),
            ],
        );
        let args = matches(&Run, &["true"]);
        Run.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("h1, h2:->"), "{out}");
        assert!(
            out.contains("…[output identical on 2 hosts folded]"),
            "{out}"
        );
        assert_eq!(out.matches(":->").count(), 1, "one shared banner: {out}");
    }

    #[tokio::test]
    async fn benign_substring_shares_banner() {
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![
                Target::with_connection(
                    "h1",
                    TargetState::Enabled,
                    Box::new(MockConnection::new("h1").with_default(CommandLog::new(
                        "",
                        "liberror0 installed",
                        "",
                        0,
                        0,
                    ))),
                ),
                Target::with_connection(
                    "h2",
                    TargetState::Enabled,
                    Box::new(MockConnection::new("h2").with_default(CommandLog::new(
                        "",
                        "liberror0 installed",
                        "",
                        0,
                        0,
                    ))),
                ),
            ],
        );
        let args = matches(&Run, &["true"]);
        Run.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("h1, h2:->"), "{out}");
        assert!(out.contains("identical on 2 hosts"), "{out}");
    }

    #[tokio::test]
    async fn folded_run_snapshot() {
        let spam = "spam\n".repeat(5).trim_end().to_owned();
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![
                Target::with_connection(
                    "h1",
                    TargetState::Enabled,
                    Box::new(
                        MockConnection::new("h1")
                            .with_default(CommandLog::new("", &spam, "", 0, 0)),
                    ),
                ),
                Target::with_connection(
                    "h2",
                    TargetState::Enabled,
                    Box::new(
                        MockConnection::new("h2")
                            .with_default(CommandLog::new("", &spam, "", 0, 0)),
                    ),
                ),
            ],
        );
        let args = matches(&Run, &["true"]);
        Run.call(&mut session, &args).await.unwrap();
        insta::assert_snapshot!(buf.contents());
    }

    /// A template holding `-t h1` only as a retained removed-host log is
    /// skipped by a host-action fan-out, not failed with `HostNotConnected`.
    ///
    /// Through `run()`, not `call()`: the skip lives in the fan-out driver,
    /// and `show_log`'s detached-host rule must not leak into it.
    #[tokio::test]
    async fn removed_host_template_skipped_in_named_fanout() {
        use crate::commands::removehost::RemoveHost;

        const OTHER: &str = "SUSE:Maintenance:2:2";
        let (mut session, _buf) =
            session_scripting_multi("SUSE:Maintenance:1:1", "h1", &[("c1", "one\n")]);
        session.targets_mut().run("c1").await;
        session.templates.add(fake_report(OTHER, &["h1"], "ok"));
        assert!(session.activate(OTHER).is_active());
        session.targets_mut().run("c1").await;
        let args = matches(&RemoveHost, &["-t", "h1"]);
        RemoveHost.call(&mut session, &args).await.unwrap();
        // Anti-vacuity: without a retained log the skip needs no limit.
        assert_eq!(session.detached_hosts(OTHER), ["h1"]);

        let parser = crate::engine::command_parser(&Run);
        let args = parser
            .try_get_matches_from(["-t", "h1", "--all-templates", "c1"])
            .expect("argv should parse");
        Run.run(&mut session, &args)
            .await
            .expect("a template holding h1 only as a retained log must be skipped");
    }
}
