//! The `list_history` command.

use async_trait::async_trait;
use clap::{Arg, ArgAction, ArgMatches};
use mtui_types::enums::TargetState;
use mtui_types::system::System;

use super::support::{add_hosts_arg, per_host, select_hosts, unanswered};
use crate::command::{Command, Scope};
use crate::error::{CommandError, CommandResult};
use crate::session::Session;

/// The event types `-e/--event` accepts.
const EVENTS: [&str; 7] = [
    "connect",
    "disconnect",
    "install",
    "uninstall",
    "update",
    "downgrade",
    "prepare",
];

/// Lists the history of mtui events recorded on the reference hosts.
///
/// Fetches the tail of `/var/log/mtui.log` from each selected host (optionally
/// `grep`-filtered by `-e/--event`) and renders its `when:who:event` lines
/// through `list_history`, which shows the text of a row as one clean, bounded
/// line. Disabled hosts are skipped and named, and so are hosts that did not
/// answer; one whose answer was cut short is listed as far as it came and named.
pub struct ListHistory;

/// Builds the log-fetch command for `count` entries and optional `events`.
fn history_command(count: usize, events: &[String]) -> String {
    if events.is_empty() {
        format!("tail -n {count} /var/log/mtui.log")
    } else {
        let grep_args = events
            .iter()
            .map(|e| format!("-e \":{e}\""))
            .collect::<Vec<_>>()
            .join(" ");
        format!("tac /var/log/mtui.log | grep -m {count} {grep_args} | tac")
    }
}

#[async_trait]
impl Command for ListHistory {
    fn name(&self) -> &'static str {
        "list_history"
    }

    fn about(&self) -> Option<&'static str> {
        Some("Lists the history of mtui events recorded on the reference hosts.")
    }

    fn scope(&self) -> Scope {
        Scope::Fanout
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        add_hosts_arg(cmd).arg(
            Arg::new("event")
                .short('e')
                .long("event")
                .action(ArgAction::Append)
                .value_parser(clap::builder::PossibleValuesParser::new(EVENTS))
                .help("event type to list (repeatable)"),
        )
    }

    fn complete(&self, session: &Session, text: &str, _line: &str) -> Vec<String> {
        EVENTS
            .into_iter()
            .map(str::to_owned)
            .chain(session.targets().names())
            .filter(|c| c.starts_with(text))
            .collect()
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        let events: Vec<String> = args
            .try_get_many::<String>("event")
            .ok()
            .flatten()
            .map(|it| it.cloned().collect())
            .unwrap_or_default();

        let targets = session.targets_mut();
        // enabled=false: a disabled host is named below, not asked.
        let hosts = select_hosts(targets, args, false)?;
        if hosts.is_empty() {
            return Err(CommandError::NoRefhostsDefined);
        }

        let (enabled, disabled): (Vec<String>, Vec<String>) = hosts.into_iter().partition(|h| {
            targets
                .get(h)
                .is_some_and(|t| t.state() == TargetState::Enabled)
        });

        // Caps at 50 entries, dropping to 10 once 3+ hosts are queried.
        let count = if enabled.len() >= 3 { 10 } else { 50 };
        targets
            .run(per_host(&history_command(count, &events), &enabled))
            .await;

        // A missing log exits non-zero too, but with an exit code.
        let unanswered = unanswered(targets, &enabled);
        let rows: Vec<(String, System, Vec<String>)> = enabled
            .iter()
            .filter_map(|name| {
                let t = targets.get(name)?;
                (!t.lastout().is_empty() || !unanswered.contains(name)).then(|| {
                    let lines = t.lastout().split('\n').map(str::to_owned).collect();
                    (name.clone(), t.system().clone(), lines)
                })
            })
            .collect();
        for (name, system, lines) in rows {
            session.display.list_history(&name, &system, &lines, count);
        }
        if !unanswered.is_empty() {
            session.display.println(&format!(
                "no complete answer from: {}",
                unanswered.join(", ")
            ));
        }
        if !disabled.is_empty() {
            session
                .display
                .println(&format!("skipped disabled: {}", disabled.join(", ")));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use mtui_hosts::MockConnection;
    use mtui_types::hostlog::CommandLog;

    use super::*;
    use crate::commands::testkit::{
        empty_session, host_with_own_system, matches, session_with_hosts, session_with_targets,
    };

    #[test]
    fn name_and_fanout_scope() {
        assert_eq!(ListHistory.name(), "list_history");
        assert_eq!(ListHistory.scope(), Scope::Fanout);
    }

    #[test]
    fn history_command_tail_vs_grep() {
        assert_eq!(history_command(50, &[]), "tail -n 50 /var/log/mtui.log");
        assert_eq!(
            history_command(10, &["install".to_owned()]),
            "tac /var/log/mtui.log | grep -m 10 -e \":install\" | tac"
        );
    }

    #[test]
    fn prepare_is_a_selectable_event() {
        // `prepare` writes its own `/var/log/mtui.log` rows (#407), so it must be
        // selectable. `matches` panics on an argv the value parser rejects.
        let args = matches(&ListHistory, &["-e", "prepare"]);
        let events: Vec<String> = args
            .get_many::<String>("event")
            .expect("the event arg parsed")
            .cloned()
            .collect();
        assert_eq!(events, vec!["prepare".to_owned()]);
        assert_eq!(
            history_command(10, &["prepare".to_owned()]),
            "tac /var/log/mtui.log | grep -m 10 -e \":prepare\" | tac"
        );
        // And it is offered by tab-completion.
        let (session, _buf) = empty_session();
        assert_eq!(
            ListHistory.complete(&session, "prep", "list_history -e prep"),
            vec!["prepare".to_owned()]
        );
    }

    #[test]
    fn uninstall_is_a_selectable_event() {
        // One pattern for both rows an uninstall writes: `uninstall-sent` and
        // `uninstall`.
        let args = matches(&ListHistory, &["-e", "uninstall"]);
        let events: Vec<String> = args
            .get_many::<String>("event")
            .expect("the event arg parsed")
            .cloned()
            .collect();
        assert_eq!(
            history_command(10, &events),
            "tac /var/log/mtui.log | grep -m 10 -e \":uninstall\" | tac"
        );
        let (session, _buf) = empty_session();
        assert_eq!(
            ListHistory.complete(&session, "unin", "list_history -e unin"),
            vec!["uninstall".to_owned()]
        );
    }

    #[tokio::test]
    async fn renders_history_lines() {
        let (mut session, buf) = session_with_hosts(
            "SUSE:Maintenance:1:1",
            &["h1"],
            "1678886400:user:test command\n",
        );
        let args = matches(&ListHistory, &["-t", "h1"]);
        ListHistory.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("history from h1"), "{out}");
        assert!(out.contains("test command"), "{out}");
    }

    /// What `list_history -t h1` prints for a host answering `stdout`, below its header.
    async fn listed(stdout: &str) -> String {
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], stdout);
        let header = format!(
            "history from h1 ({}):\n",
            session.targets().get("h1").expect("h1").system()
        );
        ListHistory
            .call(&mut session, &matches(&ListHistory, &["-t", "h1"]))
            .await
            .unwrap();
        buf.contents()
            .strip_prefix(&header)
            .expect("the header")
            .to_owned()
    }

    #[tokio::test]
    async fn a_hostile_row_is_listed_as_one_clean_line() {
        let out = listed(
            "1678886400:us\rer\u{202e}:install\u{1b}[2J\u{9d}0;x\u{9c}:pkg\u{2028}forged\n\
             1678886400\u{200b}:user:hidden\n",
        )
        .await;
        assert_eq!(
            out,
            "Wednesday, 15.03.2023 13:20, user: install:pkg forged\n\n"
        );
    }

    #[tokio::test]
    async fn rows_past_the_count_asked_for_are_counted_not_listed() {
        let rows = |n: usize| {
            (1..=n)
                .map(|i| format!("1678886400:user:e{i}\n"))
                .collect::<String>()
        };
        let newest_50 = (2..=51)
            .rev()
            .map(|i| format!("Wednesday, 15.03.2023 13:20, user: e{i}\n"))
            .collect::<String>();
        assert_eq!(
            listed(&rows(51)).await,
            format!("{newest_50}(rows not shown: 1)\n\n")
        );
        let all_50 = (1..=50)
            .rev()
            .map(|i| format!("Wednesday, 15.03.2023 13:20, user: e{i}\n"))
            .collect::<String>();
        assert_eq!(listed(&rows(50)).await, format!("{all_50}\n"));
    }

    /// A history of `n` rows that name `host`.
    fn rows_of(host: &str, n: usize) -> String {
        (1..=n)
            .map(|i| format!("1678886400:user:{host}-e{i}\n"))
            .collect()
    }

    /// The listing of `host` with `n` rows of its own and a limit of `limit`.
    fn listing_of(host: &str, n: usize, limit: usize) -> String {
        let hidden = n.saturating_sub(limit);
        let rows = (hidden + 1..=n)
            .rev()
            .map(|i| format!("Wednesday, 15.03.2023 13:20, user: {host}-e{i}\n"))
            .collect::<String>();
        let notice = match hidden {
            0 => String::new(),
            n => format!("(rows not shown: {n})\n"),
        };
        format!("history from {host} (sles-{host}-x86_64):\n{rows}{notice}\n")
    }

    #[tokio::test]
    async fn three_hosts_list_ten_rows_each() {
        let lens = [("h1", 11), ("h2", 10), ("h3", 13)];
        let (out, _) = asked(&lens, &[]).await;
        assert_eq!(out, lens.map(|(h, n)| listing_of(h, n, 10)).concat());
    }

    /// What `list_history` with `argv` prints for `hosts`, each answering that many
    /// rows of its own, and the commands each host received.
    async fn asked(hosts: &[(&str, usize)], argv: &[&str]) -> (String, Vec<Vec<String>>) {
        let (out, received, _) = asked_beside(hosts, &[], argv).await;
        (out, received)
    }

    /// [`asked`] with the hosts named in `disabled` disabled, and the session.
    async fn asked_beside(
        hosts: &[(&str, usize)],
        disabled: &[&str],
        argv: &[&str],
    ) -> (String, Vec<Vec<String>>, Session) {
        let conns: Vec<MockConnection> = hosts
            .iter()
            .map(|&(h, n)| {
                MockConnection::new(h).with_default(CommandLog::new("", rows_of(h, n), "", 0, 0))
            })
            .collect();
        let targets = hosts
            .iter()
            .zip(&conns)
            .map(|(&(h, _), c)| {
                let mut target = host_with_own_system(h, c.clone());
                if disabled.contains(&h) {
                    target.set_state(TargetState::Disabled);
                }
                target
            })
            .collect();
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", targets);
        ListHistory
            .call(&mut session, &matches(&ListHistory, argv))
            .await
            .unwrap();
        let received = conns.iter().map(MockConnection::commands).collect();
        (buf.contents(), received, session)
    }

    #[tokio::test]
    async fn each_host_is_asked_for_the_count_that_is_listed() {
        let tail = |n: usize| vec![format!("tail -n {n} /var/log/mtui.log")];
        let grep = |n: usize| {
            vec![format!(
                "tac /var/log/mtui.log | grep -m {n} -e \":update\" -e \":install\" | tac"
            )]
        };
        let events = ["-e", "update", "-e", "install"];
        let one_host = [("h1", 0)];
        let three_hosts = [("h1", 0), ("h2", 0), ("h3", 0)];
        let (_, one) = asked(&one_host, &[]).await;
        assert_eq!(one, [tail(50)]);
        let (_, one) = asked(&one_host, &events).await;
        assert_eq!(one, [grep(50)]);
        let (_, three) = asked(&three_hosts, &[]).await;
        assert_eq!(three, [tail(10), tail(10), tail(10)]);
        let (_, three) = asked(&three_hosts, &events).await;
        assert_eq!(three, [grep(10), grep(10), grep(10)]);
    }

    #[tokio::test]
    async fn two_hosts_list_fifty_rows_each() {
        let lens = [("h1", 51), ("h2", 53)];
        let (out, received) = asked(&lens, &[]).await;
        assert_eq!(out, lens.map(|(h, n)| listing_of(h, n, 50)).concat());
        let tail = vec!["tail -n 50 /var/log/mtui.log".to_owned()];
        assert_eq!(received, [tail.clone(), tail]);
    }

    #[tokio::test]
    async fn a_disabled_host_is_named_not_listed_or_counted() {
        let hosts = [("h1", 11), ("h2", 11), ("h3", 11)];
        let (out, received, session) = asked_beside(&hosts, &["h2"], &[]).await;
        assert_eq!(
            out,
            format!(
                "{}{}skipped disabled: h2\n",
                listing_of("h1", 11, 50),
                listing_of("h3", 11, 50)
            )
        );
        let tail = vec!["tail -n 50 /var/log/mtui.log".to_owned()];
        assert_eq!(received, [tail.clone(), Vec::new(), tail]);
        assert!(session.targets().get("h2").unwrap().out().is_empty());
    }

    #[tokio::test]
    async fn four_enabled_hosts_beside_a_disabled_one_list_ten_rows_each() {
        let hosts = ["h1", "h2", "h3", "h4", "h5"].map(|h| (h, 11));
        let (out, received, _) = asked_beside(&hosts, &["h2"], &[]).await;
        let listings = ["h1", "h3", "h4", "h5"]
            .map(|h| listing_of(h, 11, 10))
            .concat();
        assert_eq!(out, format!("{listings}skipped disabled: h2\n"));
        let tail = vec!["tail -n 10 /var/log/mtui.log".to_owned()];
        let tails = [tail.clone(), tail.clone(), tail];
        assert_eq!(received[0], tails[0]);
        assert_eq!(received[2..], tails);
    }

    #[tokio::test]
    async fn a_disabled_host_not_selected_is_not_named() {
        let hosts = [("h1", 1), ("h2", 1)];
        let (out, _, _) = asked_beside(&hosts, &["h2"], &["-t", "h1"]).await;
        assert_eq!(out, listing_of("h1", 1, 50));
    }

    #[tokio::test]
    async fn only_disabled_hosts_are_named_and_nothing_is_listed() {
        let (out, _, session) = asked_beside(&[("h1", 1), ("h2", 1)], &["h1", "h2"], &[]).await;
        assert_eq!(out, "skipped disabled: h1, h2\n");
        for host in ["h1", "h2"] {
            assert!(session.targets().get(host).unwrap().out().is_empty());
        }
    }

    #[tokio::test]
    async fn no_hosts_errors() {
        let (mut session, _buf) = empty_session();
        let args = matches(&ListHistory, &[]);
        let err = ListHistory.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::NoRefhostsDefined));
    }

    #[tokio::test]
    async fn a_hostile_system_is_listed_as_one_bounded_line() {
        use crate::commands::testkit::{hostile_host, hostile_system_shown, session_with_targets};
        let host = hostile_host("h1", "1678886400:user:test command\n");
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", vec![host]);
        ListHistory
            .call(&mut session, &matches(&ListHistory, &["-t", "h1"]))
            .await
            .unwrap();
        assert_eq!(
            buf.contents(),
            format!(
                "history from h1 ({}):\nWednesday, 15.03.2023 13:20, user: test command\n\n",
                hostile_system_shown()
            )
        );
    }

    #[tokio::test]
    async fn a_host_that_never_answered_is_named_not_listed_without_rows() {
        let answers = [
            ("h1", String::new(), "", -1),
            ("h2", String::new(), "tail: cannot open the log\n", 1),
            ("h3", rows_of("h3", 2), "", -1),
            ("h4", rows_of("h4", 1), "", 0),
            ("h5", String::new(), "", 0),
        ];
        let targets = answers
            .into_iter()
            .map(|(h, stdout, stderr, exit)| {
                // The disabled host keeps an unanswered command from before.
                let earlier = if h == "h5" { -1 } else { 0 };
                let conn = MockConnection::new(h)
                    .with_response(
                        "true",
                        CommandLog::new("true", rows_of(h, 3), "", earlier, 0),
                    )
                    .with_default(CommandLog::new("", stdout, stderr, exit, 0));
                host_with_own_system(h, conn)
            })
            .collect();
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", targets);
        let targets = session.targets_mut();
        targets.run("true").await;
        targets
            .get_mut("h5")
            .unwrap()
            .set_state(TargetState::Disabled);
        ListHistory
            .call(&mut session, &matches(&ListHistory, &[]))
            .await
            .unwrap();
        assert_eq!(
            buf.contents(),
            format!(
                "{}{}{}no complete answer from: h1, h3\nskipped disabled: h5\n",
                listing_of("h2", 0, 10),
                listing_of("h3", 2, 10),
                listing_of("h4", 1, 10)
            )
        );
    }
}
