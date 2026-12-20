//! The `list_sessions` command.

use async_trait::async_trait;
use clap::ArgMatches;
use mtui_types::system::System;

use super::support::{add_hosts_arg, host_completion, per_host, select_hosts};
use crate::command::{Command, Scope};
use crate::error::{CommandError, CommandResult};
use crate::session::Session;

/// The `ss`-based session probe.
const SESSION_CMD: &str = r"ss -r  | sed -n 's/^[^:]*:ssh *\([^ ]*\):.*/\1/p' | sort -u";

/// Lists the active SSH sessions connected to each reference host.
///
/// Runs the `ss`/`sed` probe on the selected hosts and then reports each
/// host's last stdout through `display.list_sessions`, line by line, each as
/// one clean, bounded line.
pub struct ListSessions;

#[async_trait]
impl Command for ListSessions {
    fn name(&self) -> &'static str {
        "list_sessions"
    }

    fn about(&self) -> Option<&'static str> {
        Some("Lists the active SSH sessions connected to each reference host.")
    }

    fn scope(&self) -> Scope {
        Scope::Fanout
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        add_hosts_arg(cmd)
    }

    fn complete(&self, session: &Session, text: &str, _line: &str) -> Vec<String> {
        host_completion(session, text)
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        let targets = session.targets_mut();
        let hosts = select_hosts(targets, args, true)?;
        if hosts.is_empty() {
            return Err(CommandError::NoRefhostsDefined);
        }
        targets.run(per_host(SESSION_CMD, &hosts)).await;

        let rows: Vec<(String, System, String)> = hosts
            .iter()
            .filter_map(|name| {
                targets
                    .get(name)
                    .map(|t| (name.clone(), t.system().clone(), t.lastout().to_owned()))
            })
            .collect();
        for (name, system, stdout) in rows {
            session.display.list_sessions(&name, &system, &stdout);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testkit::{matches, session_with_hosts};

    #[test]
    fn name_and_fanout_scope() {
        assert_eq!(ListSessions.name(), "list_sessions");
        assert_eq!(ListSessions.scope(), Scope::Fanout);
    }

    #[tokio::test]
    async fn reports_probe_output() {
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "10.0.0.1\n");
        let args = matches(&ListSessions, &["-t", "h1"]);
        ListSessions.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("sessions on h1"), "{out}");
        assert!(out.contains("10.0.0.1"), "{out}");
    }

    #[tokio::test]
    async fn hostile_probe_output_is_listed_as_clean_lines() {
        let (mut session, buf) = session_with_hosts(
            "SUSE:Maintenance:1:1",
            &["h1"],
            "10.0.0.1\r\u{1b}[2Jforged\u{202e}\n\u{9b}31mpeer\u{2028}two\tx\n",
        );
        let header = format!(
            "sessions on h1 ({}):\n",
            session.targets().get("h1").expect("h1").system()
        );
        ListSessions
            .call(&mut session, &matches(&ListSessions, &["-t", "h1"]))
            .await
            .unwrap();
        assert_eq!(
            buf.contents(),
            format!("{header}10.0.0.1forged\npeer two x\n\n")
        );
    }

    #[tokio::test]
    async fn each_host_lists_its_own_sessions() {
        use crate::commands::testkit::{host_with_own_system, session_with_targets};
        use mtui_hosts::MockConnection;
        use mtui_types::hostlog::CommandLog;
        let host = |name: &str| {
            let log = CommandLog::new("", format!("peer-of-{name}\n"), "", 0, 0);
            host_with_own_system(name, MockConnection::new(name).with_default(log))
        };
        let targets = vec![host("h1"), host("h2")];
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", targets);
        ListSessions
            .call(&mut session, &matches(&ListSessions, &[]))
            .await
            .unwrap();
        assert_eq!(
            buf.contents(),
            ["h1", "h2"]
                .map(|h| format!("sessions on {h} (sles-{h}-x86_64):\npeer-of-{h}\n\n"))
                .concat()
        );
    }

    #[tokio::test]
    async fn no_hosts_errors() {
        let (mut session, _buf) = crate::commands::testkit::empty_session();
        let args = matches(&ListSessions, &[]);
        let err = ListSessions.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::NoRefhostsDefined));
    }

    #[test]
    fn complete_offers_matching_host_names() {
        let (session, _buf) =
            session_with_hosts("SUSE:Maintenance:1:1", &["host-a", "host-b"], "ok");
        let got = ListSessions.complete(&session, "host-a", "list_sessions host-a");
        assert_eq!(got, vec!["host-a".to_owned()]);
    }

    #[tokio::test]
    async fn unknown_host_errors() {
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(&ListSessions, &["-t", "ghost"]);
        let err = ListSessions.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(_)));
    }

    #[tokio::test]
    async fn a_hostile_system_is_listed_as_one_bounded_line() {
        use crate::commands::testkit::{hostile_host, hostile_system_shown, session_with_targets};
        let host = hostile_host("h1", "10.0.0.1\n");
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", vec![host]);
        ListSessions
            .call(&mut session, &matches(&ListSessions, &["-t", "h1"]))
            .await
            .unwrap();
        assert_eq!(
            buf.contents(),
            format!("sessions on h1 ({}):\n10.0.0.1\n\n", hostile_system_shown())
        );
    }
}
