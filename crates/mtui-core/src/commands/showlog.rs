//! The `show_log` command.

use async_trait::async_trait;
use clap::{Arg, ArgAction, ArgMatches};
use serde_json::{Value, json};

use super::support::{add_hosts_arg, complete_fanout, hosts_arg, page_host_output, select_hosts};
use crate::command::{Command, OneTemplate, Scope};
use crate::display::CommandPromptDisplay;
use crate::error::{CommandError, CommandResult};
use crate::session::{LogEntry, Session};
use mtui_types::enums::TargetState;
use mtui_types::hostlog::{HostLog, Phase, PhaseSeconds, host_time, phase_of};

/// Prints the command protocol (issued commands + output) from the hosts.
///
/// Fans each host's log through `display.show_log` into an accumulator and pages
/// the result — useful for dumping the command history into a template's
/// reproducer section. The per-host log is snapshotted first so the report borrow
/// does not overlap the display borrow.
pub struct ShowLog;

#[async_trait]
impl Command for ShowLog {
    fn name(&self) -> &'static str {
        "show_log"
    }

    fn about(&self) -> Option<&'static str> {
        Some("Prints the command protocol (issued commands + output) from the hosts.")
    }

    fn scope(&self) -> Scope {
        Scope::Fanout
    }

    fn one_template(&self, args: &ArgMatches) -> Option<OneTemplate> {
        timing_flag(args).then_some(OneTemplate::Arg("timing", "reports one template"))
    }

    /// Opts out of the driver's host-less skip: it reads the *in-memory*
    /// protocol (`Target::out`) with no SSH, so `--all-templates` must not skip a
    /// host-less template. Only such local-read commands override the default.
    fn skip_hostless_templates(&self) -> bool {
        false
    }

    /// Opts into the driver's retained-log ownership: a template holding a
    /// named `-t` host only as a removed host's retained log still dispatches,
    /// so a detached-only fan-out answers instead of skipping everywhere.
    fn includes_detached_hosts(&self) -> bool {
        true
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        add_hosts_arg(cmd)
            .arg(
                Arg::new("offset")
                    .long("offset")
                    .value_name("N")
                    .value_parser(clap::builder::RangedU64ValueParser::<usize>::new().range(1..))
                    .default_value("1")
                    .help("First log entry to show per host (1-based)"),
            )
            .arg(
                Arg::new("limit")
                    .long("limit")
                    .value_name("N")
                    .value_parser(clap::value_parser!(usize))
                    .help("Max log entries per host (0: headers with entry totals only)"),
            )
            .arg(
                Arg::new("timing")
                    .long("timing")
                    .action(ArgAction::SetTrue)
                    .help(
                        "print one JSON document {command, template, entries: [{host, n, cmd, \
                         started, runtime, exit, timed_out, truncated, detached, via, phase}], \
                         host_time: {<host>: {install, update, test, cleanup, reboot, other}}} \
                         instead of the log: no output, for one template (-T, else the only one \
                         loaded; in the REPL the active one); refuses --all-templates. exit is \
                         null when the command did not finish: timed_out tells a timeout, whose \
                         runtime is the wait, from a transport failure or, on a reboot entry, an \
                         unconfirmed reboot. `via` is the mtui command that ran the entry, \
                         `phase` its validation step; `host_time` sums each host's entry runtimes \
                         per phase over the whole log, past any --offset/--limit window, \
                         timed-out waits included. host_time.reboot counts only an explicit \
                         reboot command: a transactional reboot, or the rollback of a failed \
                         update, counts with the command that ran it. A reply cut at \
                         [mcp] max_output_bytes keeps host_time and has truncated: true and \
                         next: [{host, offset}], each resumed with -t <host> --offset <offset>.",
                    ),
            )
    }

    fn complete(&self, session: &Session, text: &str, line: &str) -> Vec<String> {
        let rrid = session.templates.active_rrid().unwrap_or_default();
        complete_fanout(
            session,
            &[&["--offset"], &["--limit"], &["--timing"]],
            session.detached_hosts(rrid),
            line,
            text,
        )
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        // Live hosts plus removed ones with a retained log: `remove_host`
        // keeps the verbatim protocol in the session until `unload`.
        let rrid = session
            .templates
            .active_rrid()
            .unwrap_or_default()
            .to_owned();
        let detached: std::collections::BTreeSet<String> =
            session.detached_hosts(&rrid).into_iter().collect();
        // Names only: whether a selected host reads live or detached is
        // decided at render time from `session.targets()`, so a re-added host
        // reads live and a racing `unload` still errors explicitly-named hosts.
        let requested = hosts_arg(args);
        let explicit = requested
            .as_ref()
            .is_some_and(|names| !names.is_empty() && !names.iter().any(|h| h == "all"));
        let hosts: Vec<String> = if explicit {
            let Some(names) = requested else {
                unreachable!("explicit -t without hostnames");
            };
            let mut selected = Vec::new();
            for name in names {
                let live = session
                    .targets()
                    .get(&name)
                    .is_some_and(|t| t.state() != TargetState::Disabled);
                let gone_with_log = !session.targets().contains(&name) && detached.contains(&name);
                if live || gone_with_log {
                    selected.push(name);
                } else if !session.targets().contains(&name) {
                    return Err(CommandError::Other(
                        mtui_hosts::HostError::NotConnected { host: name }.to_string(),
                    ));
                }
                // Else live but disabled: keeps the old silent drop.
            }
            selected
        } else {
            let live = select_hosts(session.targets(), args, true)?;
            // Detached hosts a re-add made live again read from the live
            // group; only the still-gone ones extend the view.
            live.into_iter()
                .chain(
                    detached
                        .into_iter()
                        .filter(|h| !session.targets().contains(h)),
                )
                .collect()
        };

        // Selected before rendering: the MCP byte budget is spent at write time,
        // so a trailing host is only reachable if the window narrows the writes.
        let offset = args.get_one::<usize>("offset").copied().unwrap_or(1);
        let limit = args.get_one::<usize>("limit").copied();
        let windowed = offset != 1 || limit.is_some();
        let start = offset.saturating_sub(1);
        let end = limit.map_or(usize::MAX, |l| start.saturating_add(l));

        // Windowed against the live log, so only selected entries are cloned and
        // `--limit 0` clones none. `total` is the pre-window count for the header.
        // Attached hosts always read live: a disabled one keeps the
        // select_hosts silent drop and must never resurface its stale retained
        // log as detached. Only a truly gone host reads detached, and a
        // detached entry lost to a racing `unload` still errors when
        // explicitly named.
        let mut per_host: Vec<HostWindow> = Vec::new();
        for name in &hosts {
            if session.targets().contains(name) {
                if let Some(t) = session
                    .targets()
                    .get(name)
                    .filter(|t| t.state() != TargetState::Disabled)
                {
                    let log = t.out();
                    let (total, entries) = windowed_log(log, offset, limit);
                    per_host.push(HostWindow {
                        host: name.clone(),
                        detached: false,
                        total,
                        entries,
                    });
                }
                continue;
            }
            match session.detached_window(&rrid, name, start, end) {
                Some((total, entries)) => per_host.push(HostWindow {
                    host: name.clone(),
                    detached: true,
                    total,
                    entries,
                }),
                None if explicit => {
                    return Err(CommandError::Other(
                        mtui_hosts::HostError::NotConnected { host: name.clone() }.to_string(),
                    ));
                }
                None => {}
            }
        }

        let mut output: Vec<String> = Vec::new();
        if timing_flag(args) {
            // Over MCP the reply must stay JSON within the output cap.
            let cap = session.config.mcp_max_output_bytes;
            let budget = (!session.is_repl && cap > 0).then(|| cap - 1);
            let attribution: Vec<Attribution> = per_host
                .iter()
                .map(|w| {
                    let len = w.entries.len();
                    if w.detached {
                        let log = session.detached_log(&rrid, &w.host);
                        Attribution::of(log.as_deref(), offset, len)
                    } else {
                        let log = session.targets().get(&w.host).map(|t| t.out());
                        Attribution::of(log, offset, len)
                    }
                })
                .collect();
            let doc = timing_doc(&rrid, &per_host, &attribution, offset, budget);
            session.display.println(&doc);
            return Ok(());
        }
        for window in &per_host {
            let mut sink = |line: &str| output.push(line.to_owned());
            CommandPromptDisplay::show_log(
                &window.host,
                window.detached,
                &window.entries,
                windowed.then_some((offset, window.total)),
                &mut sink,
            );
        }

        page_host_output(session, &output).await;
        Ok(())
    }
}

/// One host's windowed log, as `show_log` renders it.
struct HostWindow {
    host: String,
    /// Read from the log `remove_host` retained.
    detached: bool,
    /// Entries before windowing.
    total: usize,
    entries: Vec<LogEntry>,
}

/// Which mtui command ran each entry of a [`HostWindow`], and the host's
/// whole-log [`host_time`].
struct Attribution {
    via: Vec<Option<&'static str>>,
    host_time: Option<PhaseSeconds>,
}

impl Attribution {
    /// `len` entries from 1-based `offset` of `log`.
    fn of(log: Option<&HostLog>, offset: usize, len: usize) -> Self {
        let start = offset.saturating_sub(1);
        Self {
            via: (start..start + len)
                .map(|i| log.and_then(|l| l.origin_of(i)))
                .collect(),
            host_time: log.filter(|l| !l.is_empty()).map(host_time),
        }
    }
}

/// The `--timing` document: [`fit_entries`] over one row per entry, with
/// `host_time` in the always-emitted head.
fn timing_doc(
    rrid: &str,
    per_host: &[HostWindow],
    attribution: &[Attribution],
    offset: usize,
    budget: Option<usize>,
) -> String {
    let rows: Vec<(usize, usize, String)> = per_host
        .iter()
        .zip(attribution)
        .enumerate()
        .flat_map(|(h, (w, a))| {
            (offset..)
                .zip(&w.entries)
                .zip(&a.via)
                .map(move |((n, e), via)| {
                    let row = json!({
                        "host": w.host,
                        "n": n,
                        "cmd": e.command,
                        "started": e.started_utc(),
                        "runtime": e.runtime,
                        "exit": (e.exitcode >= 0).then_some(e.exitcode),
                        "timed_out": e.timed_out,
                        "truncated": e.truncated,
                        "detached": w.detached,
                        "via": via,
                        "phase": via.and_then(phase_of).map(Phase::as_str),
                    });
                    (h, n, row.to_string())
                })
        })
        .collect();
    let times: serde_json::Map<String, Value> = per_host
        .iter()
        .zip(attribution)
        .filter_map(|(w, a)| {
            let s = a.host_time?;
            Some((
                w.host.clone(),
                json!({"install": s.install, "update": s.update, "test": s.test,
                       "cleanup": s.cleanup, "reboot": s.reboot, "other": s.other}),
            ))
        })
        .collect();
    let head = json!({
        "command": "show_log",
        "template": (!rrid.is_empty()).then_some(rrid),
        "host_time": times,
    });
    let next = |shown: usize| {
        let (cut, n, _) = rows[shown];
        let later = per_host
            .iter()
            .skip(cut + 1)
            .filter(|w| !w.entries.is_empty())
            .map(|w| json!({"host": w.host, "offset": offset}));
        Value::Array(
            std::iter::once(json!({"host": per_host[cut].host, "offset": n}))
                .chain(later)
                .collect(),
        )
    };
    let rows: Vec<&str> = rows.iter().map(|(_, _, r)| r.as_str()).collect();
    fit_entries(head, &rows, budget, next)
}

/// `head` (an object, always emitted whole) plus `"entries"`: the serialised
/// `rows`. Past `budget` bytes it keeps the longest prefix of rows that fits
/// and adds `truncated` and `next(shown)`, where the rows not shown resume.
fn fit_entries(
    head: Value,
    rows: &[&str],
    budget: Option<usize>,
    next: impl Fn(usize) -> Value,
) -> String {
    let render = |shown: usize, next: Option<Value>| {
        let mut head = head.clone();
        if let Some(next) = next {
            head["truncated"] = json!(true);
            head["next"] = next;
        }
        let head = head.to_string();
        let entries = rows[..shown].join(",");
        format!("{},\"entries\":[{entries}]}}", &head[..head.len() - 1])
    };
    let whole = render(rows.len(), None);
    let Some(budget) = budget.filter(|&b| whole.len() > b && !rows.is_empty()) else {
        return whole;
    };
    // The longest prefix that fits; with none, `next` still names every row.
    let mut fit = 0;
    let mut used = 0;
    for (k, row) in rows.iter().enumerate().take(rows.len() - 1) {
        used += row.len() + usize::from(k > 0);
        if render(0, Some(next(k + 1))).len() + used > budget {
            break;
        }
        fit = k + 1;
    }
    render(fit, Some(next(fit)))
}

/// Whether `--timing` was given; tolerates a parser that never declared it.
fn timing_flag(args: &ArgMatches) -> bool {
    args.try_get_one::<bool>("timing")
        .ok()
        .flatten()
        .copied()
        .unwrap_or(false)
}

/// Slice a host log to the `--offset`/`--limit` window, returning the
/// pre-window total for the header plus the cloned entries.
fn windowed_log(
    log: &mtui_types::hostlog::HostLog,
    offset: usize,
    limit: Option<usize>,
) -> (usize, Vec<LogEntry>) {
    let total = log.len();
    let start = offset.saturating_sub(1).min(total);
    let end = limit.map_or(total, |l| start.saturating_add(l).min(total));
    let entries = log[start..end].to_vec();
    (total, entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::listversions::ListVersions;
    use crate::commands::removehost::RemoveHost;
    use crate::commands::testkit::{
        Buffer, empty_session, fake_report, matches, session_scripting, session_scripting_hosts,
        session_scripting_multi, session_with_hosts, session_with_targets,
    };
    use crate::commands::unload::Unload;

    /// One host running `cmds` in order, so each log entry names its command.
    async fn scripted_session(cmds: &[(&str, &str)]) -> (Session, Buffer) {
        let (mut session, buf) = session_scripting_multi("SUSE:Maintenance:1:1", "h1", cmds);
        for (cmd, _) in cmds {
            session.targets_mut().run(*cmd).await;
        }
        (session, buf)
    }

    /// A removed host's verbatim protocol survives for `show_log` until
    /// `unload`, marked detached.
    #[tokio::test]
    async fn removed_host_log_survives_for_show_log() {
        let (mut session, buf) =
            scripted_session(&[("cmd-one", "one-out\n"), ("cmd-two", "two-out\n")]).await;
        let args = matches(&RemoveHost, &["-t", "h1"]);
        RemoveHost.call(&mut session, &args).await.unwrap();
        assert!(!session.targets().contains("h1"));

        let args = matches(&ShowLog, &["-t", "h1"]);
        ShowLog.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("log from h1 (detached):"), "{out}");
        assert!(out.contains("cmd-one"), "{out}");
        assert!(out.contains("cmd-two"), "{out}");
    }

    /// A re-added host reads live: the all-view must not duplicate it with
    /// its own retained log.
    #[tokio::test]
    async fn readded_host_shows_live_once_in_all_view() {
        use mtui_hosts::{MockConnection, Target};
        use mtui_types::enums::TargetState;

        let (mut session, buf) = scripted_session(&[("cmd-one", "one-out\n")]).await;
        let args = matches(&RemoveHost, &["-t", "h1"]);
        RemoveHost.call(&mut session, &args).await.unwrap();
        assert_eq!(session.detached_hosts("SUSE:Maintenance:1:1"), ["h1"]);

        session.targets_mut().add(Target::with_connection(
            "h1",
            TargetState::Enabled,
            Box::new(MockConnection::new("h1")),
        ));
        let args = matches(&ShowLog, &[]);
        ShowLog.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert_eq!(
            out.lines().filter(|l| l.starts_with("log from h1")).count(),
            1,
            "live host must render exactly once, never duplicated: {out}"
        );
        assert!(!out.contains("(detached)"), "{out}");
        assert!(
            !out.contains("cmd-one"),
            "stale detached entries must not render for a live host: {out}"
        );
    }

    /// `unload` drops the retained logs with the template.
    #[tokio::test]
    async fn unload_drops_retained_logs() {
        let (mut session, _buf) = scripted_session(&[("cmd-one", "one-out\n")]).await;
        let args = matches(&RemoveHost, &["-t", "h1"]);
        RemoveHost.call(&mut session, &args).await.unwrap();
        assert_eq!(session.detached_hosts("SUSE:Maintenance:1:1"), ["h1"]);

        let args = matches(&Unload, &["SUSE:Maintenance:1:1"]);
        Unload.call(&mut session, &args).await.unwrap();
        assert!(session.detached_hosts("SUSE:Maintenance:1:1").is_empty());

        let args = matches(&ShowLog, &["-t", "h1"]);
        let err = ShowLog.call(&mut session, &args).await.unwrap_err();
        assert!(
            matches!(err, CommandError::Other(_)) && err.to_string().contains("not connected"),
            "{err:?}"
        );
    }

    /// Three hosts at different log lengths — h1 three entries, h2 one, h3 none
    /// — since a `PerHost` map skips the hosts it does not name.
    async fn uneven_hosts_session() -> (Session, Buffer) {
        let (mut session, buf) = session_scripting_hosts(
            "SUSE:Maintenance:1:1",
            &["h1", "h2", "h3"],
            &[("c1", "one\n"), ("c2", "two\n"), ("c3", "three\n")],
        );
        for pairs in [
            &[("h1", "c1"), ("h2", "c1")][..],
            &[("h1", "c2")],
            &[("h1", "c3")],
        ] {
            let map: std::collections::BTreeMap<String, String> = pairs
                .iter()
                .map(|(h, c)| ((*h).to_owned(), (*c).to_owned()))
                .collect();
            session.targets_mut().run(map).await;
        }
        (session, buf)
    }

    #[tokio::test]
    async fn windowed_middle_entry_only() {
        let (mut session, buf) = scripted_session(&[
            ("cmd-one", "one-out\n"),
            ("cmd-two", "two-out\n"),
            ("cmd-three", "three-out\n"),
        ])
        .await;
        let args = matches(&ShowLog, &["-t", "h1", "--offset", "2", "--limit", "1"]);
        ShowLog.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(
            out.contains("log from h1: (showing entries 2-2 of 3)"),
            "{out}"
        );
        assert!(out.contains("cmd-two"), "{out}");
        assert!(!out.contains("cmd-one"), "{out}");
        assert!(!out.contains("cmd-three"), "{out}");
    }

    #[tokio::test]
    async fn offset_only_windows_to_end() {
        let (mut session, buf) = scripted_session(&[
            ("cmd-one", "one-out\n"),
            ("cmd-two", "two-out\n"),
            ("cmd-three", "three-out\n"),
        ])
        .await;
        let args = matches(&ShowLog, &["-t", "h1", "--offset", "2"]);
        ShowLog.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(
            out.contains("log from h1: (showing entries 2-3 of 3)"),
            "{out}"
        );
        assert!(out.contains("cmd-two"), "{out}");
        assert!(out.contains("cmd-three"), "{out}");
        assert!(!out.contains("cmd-one"), "{out}");
    }

    #[tokio::test]
    async fn limit_zero_is_count_only_probe() {
        let (mut session, buf) =
            scripted_session(&[("cmd-one", "one-out\n"), ("cmd-two", "two-out\n")]).await;
        let args = matches(&ShowLog, &["-t", "h1", "--limit", "0"]);
        ShowLog.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(
            out.contains("log from h1: (showing entries 0 of 2)"),
            "{out}"
        );
        assert!(!out.contains(":~>"), "{out}");
    }

    #[tokio::test]
    async fn offset_past_end_empty_window_no_error() {
        let (mut session, buf) =
            scripted_session(&[("cmd-one", "one-out\n"), ("cmd-two", "two-out\n")]).await;
        let args = matches(&ShowLog, &["-t", "h1", "--offset", "5", "--limit", "2"]);
        ShowLog.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(
            out.contains("log from h1: (showing entries 0 of 2)"),
            "{out}"
        );
        assert!(!out.contains(":~>"), "{out}");
    }

    #[tokio::test]
    async fn limit_zero_reports_each_host_own_total() {
        let (mut session, buf) = uneven_hosts_session().await;
        let args = matches(&ShowLog, &["--limit", "0"]);
        ShowLog.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(
            out.contains("log from h1: (showing entries 0 of 3)"),
            "{out}"
        );
        assert!(
            out.contains("log from h2: (showing entries 0 of 1)"),
            "{out}"
        );
        assert!(
            out.contains("log from h3: (showing entries 0 of 0)"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn window_is_applied_per_host() {
        let (mut session, buf) = uneven_hosts_session().await;
        let args = matches(&ShowLog, &["--offset", "2", "--limit", "1"]);
        ShowLog.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(
            out.contains("log from h1: (showing entries 2-2 of 3)"),
            "{out}"
        );
        assert!(out.contains("h1:~> c2 [0]"), "{out}");
        // h2's only entry sits before the window; h3 has none.
        assert!(
            out.contains("log from h2: (showing entries 0 of 1)"),
            "{out}"
        );
        assert!(
            out.contains("log from h3: (showing entries 0 of 0)"),
            "{out}"
        );
        assert!(!out.contains(":~> c1 "), "{out}");
    }

    #[test]
    fn offset_zero_rejected_by_clap_parser() {
        // The synthesised MCP schema erases the range bound, so both surfaces
        // rely on this parse-time rejection.
        let err = ShowLog
            .configure(clap::Command::new("show_log").no_binary_name(true))
            .try_get_matches_from(["--offset", "0"])
            .unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
        assert!(err.to_string().contains("--offset"), "{err}");
    }

    #[tokio::test]
    async fn unwindowed_output_byte_identical() {
        let (mut session, buf) =
            scripted_session(&[("cmd-one", "one-out\n"), ("cmd-two", "two-out\n")]).await;
        let args = matches(&ShowLog, &["-t", "h1"]);
        ShowLog.call(&mut session, &args).await.unwrap();
        assert_eq!(
            buf.contents(),
            "log from h1:\nh1:~> cmd-one [0] (log:h1:1)\nstdout:\none-out\n\nstderr:\n\nh1:~> cmd-two [0] (log:h1:2)\nstdout:\ntwo-out\n\nstderr:\n\n"
        );
    }

    /// h1 ran `a` (stamped, exit 0, 4 s, output cut), `b` (exit -1,
    /// unstamped: a transport failure) and `c` (timed out after 30 s).
    async fn timed_session() -> (Session, Buffer) {
        use mtui_hosts::{MockConnection, Target};
        use mtui_types::enums::TargetState;
        use mtui_types::hostlog::CommandLog;
        use std::time::{Duration, UNIX_EPOCH};
        let at = UNIX_EPOCH + Duration::from_millis(1_797_071_467_412);
        let conn = MockConnection::new("h1")
            .with_response(
                "a",
                CommandLog::new("a", "a-out\n", "", 0, 4)
                    .with_started(at)
                    .with_flags(true, false),
            )
            .with_response("b", CommandLog::new("b", "b-out\n", "", -1, 2))
            .with_response(
                "c",
                CommandLog::new("c", "", "", -1, 30).with_flags(false, true),
            );
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(conn),
            )],
        );
        session.targets_mut().run("a").await;
        session.targets_mut().run("b").await;
        session.targets_mut().run("c").await;
        (session, buf)
    }

    /// `--timing` prints one JSON document of entry metadata, no output.
    /// Mutations caught: `n` counted from 0 or from the window, a missing
    /// `started`, a negative exit not mapped to null, `timed_out` or
    /// `truncated` dropped or swapped, text output printed.
    #[tokio::test]
    async fn timing_prints_one_json_document() {
        use serde_json::{Value, json};
        let (mut session, buf) = timed_session().await;
        let args = matches(&ShowLog, &["--timing"]);
        ShowLog.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        let doc: Value = serde_json::from_str(out.trim()).expect("one JSON document");
        assert_eq!(doc["command"], "show_log");
        assert_eq!(doc["template"], "SUSE:Maintenance:1:1");
        assert_eq!(
            doc["entries"][0],
            json!({"host": "h1", "n": 1, "cmd": "a",
                   "started": "2026-12-12T10:31:07.412Z", "runtime": 4, "exit": 0,
                   "timed_out": false, "truncated": true, "detached": false,
                   "via": null, "phase": null}),
        );
        assert_eq!(
            doc["entries"][1],
            json!({"host": "h1", "n": 2, "cmd": "b", "started": null, "runtime": 2,
                   "exit": null, "timed_out": false, "truncated": false, "detached": false,
                   "via": null, "phase": null}),
        );
        assert_eq!(
            doc["entries"][2],
            json!({"host": "h1", "n": 3, "cmd": "c", "started": null, "runtime": 30,
                   "exit": null, "timed_out": true, "truncated": false, "detached": false,
                   "via": null, "phase": null}),
        );
        assert_eq!(doc.get("truncated"), None, "{doc}");
        assert!(!out.contains("stdout:"), "{out}");
        assert!(!out.contains("a-out"), "{out}");

        let (mut session, buf) = timed_session().await;
        let args = matches(
            &ShowLog,
            &["--timing", "--offset", "2", "--limit", "1", "-t", "h1"],
        );
        ShowLog.call(&mut session, &args).await.unwrap();
        let doc: Value = serde_json::from_str(buf.contents().trim()).expect("one JSON document");
        assert_eq!(
            doc["entries"],
            json!([{"host": "h1", "n": 2, "cmd": "b", "started": null, "runtime": 2,
                    "exit": null, "timed_out": false, "truncated": false, "detached": false,
                   "via": null, "phase": null}]),
            "{doc}"
        );

        let (mut session, buf) = timed_session().await;
        let args = matches(&RemoveHost, &["-t", "h1"]);
        RemoveHost.call(&mut session, &args).await.unwrap();
        let seen = buf.contents().len();
        let args = matches(&ShowLog, &["--timing", "-t", "h1"]);
        ShowLog.call(&mut session, &args).await.unwrap();
        let doc: Value =
            serde_json::from_str(buf.contents()[seen..].trim()).expect("one JSON document");
        assert_eq!(doc["entries"][0]["detached"], true, "{doc}");
        assert_eq!(doc["entries"][0]["n"], 1, "{doc}");
    }

    /// A command-shaped probe: runs one scripted host command, so the driver
    /// marks the log with `name` exactly as it would for the real command.
    struct PhaseProbe {
        name: &'static str,
        cmd: &'static str,
    }

    #[async_trait]
    impl Command for PhaseProbe {
        fn name(&self) -> &'static str {
            self.name
        }
        async fn call(&self, session: &mut Session, _args: &ArgMatches) -> CommandResult {
            session.targets_mut().run(self.cmd).await;
            Ok(())
        }
    }

    /// A real `reboot` logs one entry attributed to the reboot phase, and
    /// `host_time` measures it from dispatch to the confirmed reconnect.
    /// Mutations caught: no entry pushed for reboots (the bucket stays 0);
    /// the runtime read from a clock the paused test time does not drive.
    #[tokio::test(start_paused = true)]
    async fn timing_attributes_a_real_reboot() {
        use mtui_hosts::{MockConnection, Target};
        use mtui_types::enums::TargetState;
        use std::time::Duration;

        use crate::commands::reboot::Reboot;
        let conn = MockConnection::new("h1")
            .with_changing_boot_id()
            .with_reconnect_delay(Duration::from_secs(90));
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(conn),
            )],
        );
        let reboot = Reboot;
        reboot
            .run(&mut session, &matches(&reboot, &[]))
            .await
            .unwrap();
        let seen = buf.contents().len();
        let args = matches(&ShowLog, &["--timing"]);
        ShowLog.call(&mut session, &args).await.unwrap();
        let doc: Value =
            serde_json::from_str(buf.contents()[seen..].trim()).expect("one JSON document");
        assert_eq!(doc["entries"].as_array().map(Vec::len), Some(1));
        let entry = &doc["entries"][0];
        for (key, want) in [
            ("host", json!("h1")),
            ("n", json!(1)),
            ("cmd", json!("reboot")),
            ("exit", json!(0)),
            ("detached", json!(false)),
            ("via", json!("reboot")),
            ("phase", json!("reboot")),
        ] {
            assert_eq!(entry[key], want, "{doc}");
        }
        assert!(doc["entries"][0]["started"].is_string(), "{doc}");
        assert_eq!(doc["entries"][0]["runtime"], json!(90), "{doc}");
        assert_eq!(doc["host_time"]["h1"]["reboot"], json!(90), "{doc}");
    }

    /// `--timing` names each entry's mtui command (`via`) and phase, and
    /// `host_time` sums the whole log even past the `--offset` window.
    /// Mutations caught: `host_time` computed from the window, a missing `via`.
    #[tokio::test]
    async fn timing_names_via_phase_and_host_time() {
        use mtui_hosts::{MockConnection, Target};
        use mtui_types::enums::TargetState;
        use mtui_types::hostlog::CommandLog;
        let conn = MockConnection::new("h1")
            .with_response("do-update", CommandLog::new("do-update", "", "", 0, 10))
            .with_response("do-run", CommandLog::new("do-run", "", "", 0, 4));
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(conn),
            )],
        );
        let update = PhaseProbe {
            name: "update",
            cmd: "do-update",
        };
        update
            .run(&mut session, &matches(&update, &[]))
            .await
            .unwrap();
        let run = PhaseProbe {
            name: "run",
            cmd: "do-run",
        };
        run.run(&mut session, &matches(&run, &[])).await.unwrap();

        let args = matches(&ShowLog, &["--timing", "--offset", "2"]);
        ShowLog.call(&mut session, &args).await.unwrap();
        let doc: Value = serde_json::from_str(buf.contents().trim()).expect("one JSON document");
        assert_eq!(
            doc["entries"],
            json!([{"host": "h1", "n": 2, "cmd": "do-run",
                    "started": null, "runtime": 4, "exit": 0, "timed_out": false,
                    "truncated": false, "detached": false,
                    "via": "run", "phase": "test"}]),
            "{doc}"
        );
        assert_eq!(
            doc["host_time"],
            json!({"h1": {"install": 0, "update": 10, "test": 4, "cleanup": 0,
                           "reboot": 0, "other": 0}}),
            "{doc}"
        );
    }

    /// h1 and h2 each ran `cmd-1`..`cmd-4`; headless with output capped at `cap`.
    async fn capped_timing(cap: usize, is_repl: bool) -> String {
        use mtui_hosts::{MockConnection, Target};
        use mtui_types::enums::TargetState;
        let target = |h: &str| {
            Target::with_connection(h, TargetState::Enabled, Box::new(MockConnection::new(h)))
        };
        let (mut session, buf) =
            session_with_targets("SUSE:Maintenance:1:1", vec![target("h1"), target("h2")]);
        session.is_repl = is_repl;
        session.config.mcp_max_output_bytes = cap;
        for n in 1..=4 {
            session.targets_mut().run(format!("cmd-{n}").as_str()).await;
        }
        let args = matches(&ShowLog, &["--timing", "-t", "h1", "-t", "h2"]);
        ShowLog.call(&mut session, &args).await.unwrap();
        buf.contents()
    }

    /// `update` then `run`, two entries each, on h1 (3 s per entry) and h2
    /// (5 s); headless with output capped at `cap`.
    async fn attributed_timing(cap: usize) -> String {
        use mtui_hosts::{MockConnection, Target};
        use mtui_types::enums::TargetState;
        use mtui_types::hostlog::CommandLog;
        let target = |h: &str, runtime| {
            let conn = MockConnection::new(h).with_default(CommandLog::new("", "", "", 0, runtime));
            Target::with_connection(h, TargetState::Enabled, Box::new(conn))
        };
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![target("h1", 3), target("h2", 5)],
        );
        session.config.mcp_max_output_bytes = cap;
        for name in ["update", "update", "run", "run"] {
            let probe = PhaseProbe { name, cmd: "step" };
            probe
                .run(&mut session, &matches(&probe, &[]))
                .await
                .unwrap();
        }
        let args = matches(&ShowLog, &["--timing", "-t", "h1", "-t", "h2"]);
        ShowLog.call(&mut session, &args).await.unwrap();
        buf.contents()
    }

    /// A multi-host reply cut at the MCP output cap still parses and carries
    /// every host's whole-log `host_time`, within the cap.
    /// Mutations caught: `host_time` added after fitting (the reply passes
    /// the cap), or dropped from a cut reply.
    #[tokio::test]
    async fn timing_keeps_host_time_within_the_output_cap() {
        use serde_json::{Value, json};
        let whole = attributed_timing(0).await;
        let all: Value = serde_json::from_str(whole.trim()).expect("one JSON document");
        assert_eq!(all["entries"].as_array().map(Vec::len), Some(8), "{all}");
        let want = json!({
            "h1": {"install": 0, "update": 6, "test": 6, "cleanup": 0, "reboot": 0, "other": 0},
            "h2": {"install": 0, "update": 10, "test": 10, "cleanup": 0, "reboot": 0, "other": 0},
        });
        assert_eq!(all["host_time"], want, "{all}");
        let cap = whole.len() / 2;
        let out = attributed_timing(cap).await;
        assert!(out.len() <= cap, "{} > {cap}: {out}", out.len());
        let doc: Value = serde_json::from_str(out.trim()).expect("still one JSON document");
        assert_eq!(doc["truncated"], true, "{doc}");
        assert!(doc["entries"].as_array().unwrap().len() < 8, "{doc}");
        assert_eq!(doc["host_time"], want, "{doc}");
    }

    /// Over the MCP output cap the reply stays one JSON document: the entries
    /// that fit, `truncated`, and in `next` where each cut host resumes.
    /// Mutations caught: no budget, the newline not counted, a prefix shorter
    /// than fits, `next` naming the wrong entry or dropping a later host.
    #[tokio::test]
    async fn timing_stays_json_within_the_output_cap() {
        use serde_json::{Value, json};
        let whole = capped_timing(0, false).await;
        let all: Value = serde_json::from_str(whole.trim()).expect("one JSON document");
        let rows = all["entries"].as_array().unwrap().clone();
        assert_eq!(rows.len(), 8, "{all}");
        assert_eq!(capped_timing(whole.len(), false).await, whole);
        assert_eq!(capped_timing(whole.len() - 1, true).await, whole);

        let mut shown_before = 0;
        let caps = (400..whole.len()).step_by(7).chain([whole.len() - 1]);
        for cap in caps {
            let out = capped_timing(cap, false).await;
            assert!(out.len() <= cap, "{} > {cap}: {out}", out.len());
            let doc: Value = serde_json::from_str(out.trim()).expect("still one JSON document");
            assert_eq!(doc["truncated"], true, "{doc}");
            let shown = doc["entries"].as_array().unwrap().len();
            assert_eq!(
                doc["entries"].as_array().unwrap()[..],
                rows[..shown],
                "{doc}"
            );
            assert!(shown >= shown_before, "cap {cap}: {doc}");
            shown_before = shown;
            let next = |k: usize| {
                let first = &rows[k];
                let mut v = vec![json!({"host": first["host"], "offset": first["n"]})];
                if first["host"] == "h1" {
                    v.push(json!({"host": "h2", "offset": 1}));
                }
                Value::Array(v)
            };
            assert_eq!(doc["next"], next(shown), "cap {cap}: {doc}");
            // Key order aside, the serialised length is the reply's.
            assert_eq!(doc.to_string().len() + 1, out.len());
            if shown + 1 < rows.len() {
                let mut more = doc.clone();
                more["entries"] = Value::Array(rows[..=shown].to_vec());
                more["next"] = next(shown + 1);
                assert!(
                    more.to_string().len() + 1 > cap,
                    "cap {cap} fits one more: {doc}"
                );
            }
        }
        assert_eq!(
            shown_before,
            rows.len() - 1,
            "the largest cap shows all but one"
        );
    }

    #[tokio::test]
    async fn timing_refuses_all_templates() {
        let (mut session, _buf) = timed_session().await;
        let args = crate::command_parser(&ShowLog)
            .try_get_matches_from(["--timing", "--all-templates"])
            .expect("--timing --all-templates parses");
        let err = ShowLog.run(&mut session, &args).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "timing reports one template; drop all_templates and pick one with template=<RRID>"
        );
        session.is_repl = true;
        let err = ShowLog.run(&mut session, &args).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "--timing reports one template; drop --all-templates and pick one with -T"
        );
    }

    /// Kills offering `all_templates`, which `--timing` refuses.
    #[tokio::test]
    async fn timing_with_two_templates_headless_offers_only_a_template() {
        const RRID_B: &str = "SUSE:Maintenance:2:2";
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "linux");
        session.templates.add(fake_report(RRID_B, &["h2"], "linux"));
        let args = crate::command_parser(&ShowLog)
            .try_get_matches_from(["--timing"])
            .expect("--timing parses");
        let err = ShowLog.run(&mut session, &args).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "more than one template is loaded (SUSE:Maintenance:1:1, SUSE:Maintenance:2:2); \
             pass template=<RRID>"
        );
    }

    /// `--timing` resolves one template like `check_hosts --json`; plain
    /// `show_log` still fans out.
    #[test]
    fn timing_template_resolution_follows_the_json_rule() {
        use crate::command::{ResolvedTemplates, resolve_command_templates};
        const RRID_B: &str = "SUSE:Maintenance:2:2";
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "linux");
        session.templates.add(fake_report(RRID_B, &["h2"], "linux"));
        let argv = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            resolve_command_templates(&ShowLog, &session, &argv(&["--timing"])),
            ResolvedTemplates::Unresolved
        );
        assert_eq!(
            resolve_command_templates(&ShowLog, &session, &argv(&["--timing", "-T", RRID_B])),
            ResolvedTemplates::Loaded(vec![RRID_B.to_owned()])
        );
        let ResolvedTemplates::Loaded(all) =
            resolve_command_templates(&ShowLog, &session, &argv(&[]))
        else {
            panic!("plain show_log fans out over every template");
        };
        assert_eq!(all.len(), 2);
    }

    /// The reference is the host's unwindowed entry number, so a window
    /// starting at 2 labels its first entry 2, and a detached host's
    /// reference names the host without the `(detached)` marker.
    #[tokio::test]
    async fn entry_references_follow_offset_numbering() {
        let (mut session, buf) = scripted_session(&[
            ("cmd-one", "one-out\n"),
            ("cmd-two", "two-out\n"),
            ("cmd-three", "three-out\n"),
        ])
        .await;
        let args = matches(&ShowLog, &["-t", "h1", "--offset", "2", "--limit", "1"]);
        ShowLog.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert_eq!(
            out.lines().nth(1),
            Some("h1:~> cmd-two [0] (log:h1:2)"),
            "{out}"
        );

        let args = matches(&RemoveHost, &["-t", "h1"]);
        RemoveHost.call(&mut session, &args).await.unwrap();
        let seen = buf.contents().len();
        let args = matches(&ShowLog, &["-t", "h1", "--offset", "3"]);
        ShowLog.call(&mut session, &args).await.unwrap();
        let out = buf.contents()[seen..].to_owned();
        assert_eq!(
            out.lines().nth(1),
            Some("h1 (detached):~> cmd-three [0] (log:h1:3)"),
            "{out}"
        );
    }

    #[test]
    fn complete_offers_own_flags_template_flags_and_hosts() {
        // The paging flags belong on the surface alongside the shared fan-out /
        // template flags and host names.
        let (session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "linux");
        let out = ShowLog.complete(&session, "", "show_log ");
        for f in [
            "-t",
            "--target",
            "--offset",
            "--limit",
            "--timing",
            "-T",
            "--template",
            "--all-templates",
        ] {
            assert!(out.contains(&f.to_owned()), "missing {f}: {out:?}");
        }
        assert!(out.contains(&"h1".to_owned()), "missing host: {out:?}");
    }

    #[test]
    fn name_and_fanout_scope() {
        assert_eq!(ShowLog.name(), "show_log");
        assert_eq!(ShowLog.scope(), Scope::Fanout);
    }

    #[test]
    fn opts_out_of_hostless_skip() {
        assert!(!ShowLog.skip_hostless_templates());
    }

    #[test]
    fn ssh_dependent_fanout_command_keeps_default_skip() {
        // Negative control: SSH-driven Fanout commands stay skippable.
        assert!(ListVersions.skip_hostless_templates());
    }

    #[tokio::test]
    async fn runs_across_all_hostless_templates_without_error() {
        // The driver would skip a default host-action command here
        // (NoRefhostsDefined), but show_log opts out and must run on each.
        let (mut session, _buf) = empty_session();
        session
            .templates
            .add(fake_report("SUSE:Maintenance:1:1", &[], ""));
        session
            .templates
            .add(fake_report("SUSE:Maintenance:2:2", &[], ""));
        let args = matches(&ShowLog, &[]);
        ShowLog.run(&mut session, &args).await.unwrap();
    }

    #[tokio::test]
    async fn shows_ran_command_log() {
        let (mut session, buf) =
            session_scripting("SUSE:Maintenance:1:1", "h1", "uname -a", "Linux\n");
        session.targets_mut().run("uname -a").await;
        let args = matches(&ShowLog, &["-t", "h1"]);
        ShowLog.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("log from h1"), "{out}");
        assert!(out.contains("uname -a"), "{out}");
    }

    #[tokio::test]
    #[serial_test::serial(env)]
    #[allow(unsafe_code)]
    async fn interactive_paging_reads_prompter() {
        use mtui_hosts::Prompter;

        // A tall screen fits the whole log, so no prompt read is needed and the
        // interactive path must still print it all. `ACCTEST_*` is
        // process-global, hence `#[serial(env)]`.
        unsafe {
            std::env::set_var("ACCTEST_COLS", "80");
            std::env::set_var("ACCTEST_ROWS", "40");
        }
        let (mut session, buf) =
            session_scripting("SUSE:Maintenance:1:1", "h1", "uname -a", "Linux\n");
        session.targets_mut().run("uname -a").await;
        session.is_repl = true;
        session.set_prompter(Prompter::new(std::sync::Arc::new(|_t: String| {
            Box::pin(async move { Ok(String::new()) })
                as std::pin::Pin<
                    Box<dyn std::future::Future<Output = std::io::Result<String>> + Send>,
                >
        })));
        let args = matches(&ShowLog, &["-t", "h1"]);
        ShowLog.call(&mut session, &args).await.unwrap();
        unsafe {
            std::env::remove_var("ACCTEST_COLS");
            std::env::remove_var("ACCTEST_ROWS");
        }
        let out = buf.contents();
        assert!(
            out.contains("log from h1") && out.contains("uname -a"),
            "{out}"
        );
    }

    /// The REPL's pager shows no userinfo of a URL in the log that its filter
    /// joins.
    #[tokio::test]
    #[serial_test::serial(env)]
    #[allow(unsafe_code)]
    async fn paged_log_is_masked_as_it_is_shown() {
        unsafe {
            std::env::set_var("ACCTEST_COLS", "80");
            std::env::set_var("ACCTEST_ROWS", "40");
        }
        let (mut session, buf) = session_scripting(
            "SUSE:Maintenance:1:1",
            "h1",
            "zypper lr -u",
            "https://alice:s3cret\u{1b}]0;title\u{7}@host.example/p\n",
        );
        session.targets_mut().run("zypper lr -u").await;
        session.is_repl = true;
        let args = matches(&ShowLog, &["-t", "h1"]);
        ShowLog.call(&mut session, &args).await.unwrap();
        unsafe {
            std::env::remove_var("ACCTEST_COLS");
            std::env::remove_var("ACCTEST_ROWS");
        }
        let out = buf.contents();
        assert!(out.contains("\nhttps://***@host.example/p\n"), "{out:?}");
    }

    /// A template holding `-t h1` only as a retained log still answers a
    /// `show_log` fan-out: the detached-host rule belongs to this command, so
    /// the driver must not skip the template for it.
    ///
    /// Through `run()`, not `call()`: the skip lives in the fan-out driver.
    #[tokio::test]
    async fn detached_only_template_answers_named_fanout() {
        const OTHER: &str = "SUSE:Maintenance:2:2";
        let (mut session, buf) = scripted_session(&[("cmd-one", "one-out\n")]).await;
        let args = matches(&RemoveHost, &["-t", "h1"]);
        RemoveHost.call(&mut session, &args).await.unwrap();
        assert_eq!(session.detached_hosts("SUSE:Maintenance:1:1"), ["h1"]);
        session.templates.add(fake_report(OTHER, &["h1"], "ok"));

        let args = matches(&ShowLog, &["-t", "h1"]);
        ShowLog.run(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(
            out.contains("log from h1 (detached):"),
            "the detached-only template must answer, not be skipped: {out}"
        );
        assert!(
            out.contains("cmd-one"),
            "the retained protocol must render: {out}"
        );
        assert_eq!(
            out.lines().filter(|l| l.starts_with("log from h1")).count(),
            2,
            "both the detached and the live template answer: {out}"
        );
    }

    /// An explicit `-t` naming one live and one removed host renders each
    /// from its own source: live without the marker, detached with it.
    /// Distinguishes the two render branches — collapsing either into the
    /// other drops the marker or the entries.
    #[tokio::test]
    async fn explicit_mixed_live_and_detached_renders_each_source() {
        let (mut session, buf) = session_scripting_hosts(
            "SUSE:Maintenance:1:1",
            &["h1", "h2"],
            &[("cmd-live", "live-out\n"), ("cmd-gone", "gone-out\n")],
        );
        for pairs in [&[("h1", "cmd-live")][..], &[("h2", "cmd-gone")][..]] {
            let map: std::collections::BTreeMap<String, String> = pairs
                .iter()
                .map(|(h, c)| ((*h).to_owned(), (*c).to_owned()))
                .collect();
            session.targets_mut().run(map).await;
        }
        let args = matches(&RemoveHost, &["-t", "h2"]);
        RemoveHost.call(&mut session, &args).await.unwrap();
        assert!(!session.targets().contains("h2"));

        let args = matches(&ShowLog, &["-t", "h1", "-t", "h2"]);
        ShowLog.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("log from h1:"), "{out}");
        assert!(!out.contains("log from h1 (detached)"), "{out}");
        assert!(out.contains("cmd-live"), "{out}");
        assert!(out.contains("log from h2 (detached):"), "{out}");
        assert!(out.contains("cmd-gone"), "{out}");
    }

    /// A live but disabled host with a retained log reads as no host at all —
    /// like any disabled host — never its stale log labeled `(detached)`.
    #[tokio::test]
    async fn disabled_readded_host_never_shows_stale_detached() {
        use mtui_hosts::{MockConnection, Target};
        use mtui_types::enums::TargetState;

        let (mut session, buf) = scripted_session(&[("cmd-one", "one-out\n")]).await;
        let args = matches(&RemoveHost, &["-t", "h1"]);
        RemoveHost.call(&mut session, &args).await.unwrap();
        session.targets_mut().add(Target::with_connection(
            "h1",
            TargetState::Disabled,
            Box::new(MockConnection::new("h1")),
        ));

        let args = matches(&ShowLog, &["-t", "h1"]);
        ShowLog.call(&mut session, &args).await.unwrap();
        assert!(
            !buf.contents().contains("(detached)"),
            "an attached host must never show its stale log as detached: {}",
            buf.contents()
        );
        let args = matches(&ShowLog, &[]);
        ShowLog.call(&mut session, &args).await.unwrap();
        assert!(
            !buf.contents().contains("(detached)"),
            "the all-view must not resurface it either: {}",
            buf.contents()
        );
    }
}
