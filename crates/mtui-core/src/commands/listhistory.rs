//! The `list_history` command.

use async_trait::async_trait;
use clap::{Arg, ArgAction, ArgMatches};
use mtui_types::system::System;

use super::support::{add_hosts_arg, per_host, select_hosts};
use crate::command::{Command, Scope};
use crate::error::{CommandError, CommandResult};
use crate::session::Session;

/// The event types `-e/--event` accepts.
const EVENTS: [&str; 6] = [
    "connect",
    "disconnect",
    "install",
    "update",
    "downgrade",
    "prepare",
];

/// Lists the history of mtui events recorded on the reference hosts.
///
/// Fetches the tail of `/var/log/mtui.log` from each selected host (optionally
/// `grep`-filtered by `-e/--event`) and renders its `when:who:event` lines
/// through `list_history`, which shows the text of a row as one clean, bounded
/// line. Disabled hosts are included.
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
        // enabled=false: history is read even from disabled hosts.
        let hosts = select_hosts(targets, args, false)?;
        if hosts.is_empty() {
            return Err(CommandError::NoRefhostsDefined);
        }

        // Caps at 50 entries, dropping to 10 once 3+ hosts are queried.
        let count = if hosts.len() >= 3 { 10 } else { 50 };
        targets
            .run(per_host(&history_command(count, &events), &hosts))
            .await;

        let rows: Vec<(String, System, Vec<String>)> = hosts
            .iter()
            .filter_map(|name| {
                targets.get(name).map(|t| {
                    let lines = t.lastout().split('\n').map(str::to_owned).collect();
                    (name.clone(), t.system().clone(), lines)
                })
            })
            .collect();
        for (name, system, lines) in rows {
            session.display.list_history(&name, &system, &lines, count);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use mtui_hosts::{MockConnection, Target};
    use mtui_types::enums::TargetState;
    use mtui_types::hostlog::CommandLog;

    use super::*;
    use crate::commands::testkit::{
        empty_session, matches, session_with_hosts, session_with_targets,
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

    #[tokio::test]
    async fn three_hosts_list_ten_rows_each() {
        let rows = (1..=11)
            .map(|i| format!("1678886400:user:e{i}\n"))
            .collect::<String>();
        let (mut session, buf) =
            session_with_hosts("SUSE:Maintenance:1:1", &["h1", "h2", "h3"], &rows);
        ListHistory
            .call(&mut session, &matches(&ListHistory, &[]))
            .await
            .unwrap();
        let newest_10 = (2..=11)
            .rev()
            .map(|i| format!("Wednesday, 15.03.2023 13:20, user: e{i}\n"))
            .collect::<String>();
        let expected = ["h1", "h2", "h3"]
            .iter()
            .map(|h| {
                let system = session.targets().get(h).expect("host").system();
                format!("history from {h} ({system}):\n{newest_10}(rows not shown: 1)\n\n")
            })
            .collect::<String>();
        assert_eq!(buf.contents(), expected);
    }

    /// What `list_history` with `argv` prints for `hosts` answering `stdout`, and
    /// the commands each host received.
    async fn asked(hosts: &[&str], argv: &[&str], stdout: &str) -> (String, Vec<Vec<String>>) {
        let conns: Vec<MockConnection> = hosts
            .iter()
            .map(|h| MockConnection::new(*h).with_default(CommandLog::new("", stdout, "", 0, 0)))
            .collect();
        let targets = hosts
            .iter()
            .zip(&conns)
            .map(|(h, c)| Target::with_connection(*h, TargetState::Enabled, Box::new(c.clone())))
            .collect();
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", targets);
        ListHistory
            .call(&mut session, &matches(&ListHistory, argv))
            .await
            .unwrap();
        let received = conns.iter().map(MockConnection::commands).collect();
        (buf.contents(), received)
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
        let (_, one) = asked(&["h1"], &[], "").await;
        assert_eq!(one, [tail(50)]);
        let (_, one) = asked(&["h1"], &events, "").await;
        assert_eq!(one, [grep(50)]);
        let (_, three) = asked(&["h1", "h2", "h3"], &[], "").await;
        assert_eq!(three, [tail(10), tail(10), tail(10)]);
        let (_, three) = asked(&["h1", "h2", "h3"], &events, "").await;
        assert_eq!(three, [grep(10), grep(10), grep(10)]);
    }

    #[tokio::test]
    async fn two_hosts_list_fifty_rows_each() {
        let rows = (1..=51)
            .map(|i| format!("1678886400:user:e{i}\n"))
            .collect::<String>();
        let (out, received) = asked(&["h1", "h2"], &[], &rows).await;
        let newest_50 = (2..=51)
            .rev()
            .map(|i| format!("Wednesday, 15.03.2023 13:20, user: e{i}\n"))
            .collect::<String>();
        let bare = Target::with_connection(
            "h",
            TargetState::Enabled,
            Box::new(MockConnection::new("h")),
        );
        let system = bare.system();
        let expected = ["h1", "h2"]
            .iter()
            .map(|h| format!("history from {h} ({system}):\n{newest_50}(rows not shown: 1)\n\n"))
            .collect::<String>();
        assert_eq!(out, expected);
        let tail = vec!["tail -n 50 /var/log/mtui.log".to_owned()];
        assert_eq!(received, [tail.clone(), tail]);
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
}
