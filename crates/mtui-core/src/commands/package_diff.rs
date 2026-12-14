//! The `package_diff` command.

use std::collections::BTreeSet;

use async_trait::async_trait;
use clap::ArgMatches;
use mtui_types::enums::TargetState;

use super::support::{add_hosts_arg, host_completion, one_line, select_hosts};
use crate::command::{Command, Scope};
use crate::error::{CommandError, CommandResult};
use crate::session::Session;

/// Compares each host's installed packages with those it held at connect.
///
/// Writes one `mtui package_diff` entry per host to its log, which a report can
/// quote with `{{log:HOST:N}}`, and prints it. Disabled hosts are skipped and
/// named.
pub struct PackageDiff;

#[async_trait]
impl Command for PackageDiff {
    fn name(&self) -> &'static str {
        "package_diff"
    }

    fn about(&self) -> Option<&'static str> {
        Some(
            "Lists the packages added, removed and changed on each host since mtui connected \
             it, as a log entry a report can quote.",
        )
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
        let hosts = select_hosts(targets, args, false)?;
        if hosts.is_empty() {
            return Err(CommandError::NoRefhostsDefined);
        }
        let (enabled, disabled): (Vec<String>, Vec<String>) = hosts.into_iter().partition(|h| {
            targets
                .get(h)
                .is_some_and(|t| t.state() == TargetState::Enabled)
        });
        targets
            .package_diff(Some(&enabled.iter().cloned().collect::<BTreeSet<_>>()))
            .await;

        let mut lines = Vec::new();
        for host in &enabled {
            let Some(t) = targets.get(host) else { continue };
            let entry = t.out().len();
            lines.push(format!("{host} (log:{host}:{entry}):"));
            lines.extend(
                t.lastout()
                    .lines()
                    .map(|l| format!("  {}", one_line(l, None))),
            );
        }
        if !disabled.is_empty() {
            lines.push(format!("skipped disabled: {}", disabled.join(", ")));
        }
        for line in &lines {
            session.display.println(line);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use mtui_hosts::Target;
    use mtui_hosts::connection::MockConnection;
    use mtui_hosts::target::package_set::{
        BOOTED_PACKAGES_PROBE, PACKAGE_DIFF_COMMAND, PACKAGE_SET_END,
    };
    use mtui_types::hostlog::CommandLog;

    use super::*;
    use crate::commands::testkit::{matches, session_with_targets};

    fn complete(packages: &str) -> CommandLog {
        CommandLog::new("", format!("{packages}{PACKAGE_SET_END}\n"), "", 0, 0)
    }

    async fn host(name: &str, first: &str, then: &str) -> (Target, MockConnection) {
        let conn = MockConnection::new(name)
            .with_response(BOOTED_PACKAGES_PROBE, complete(first))
            .with_response_from(BOOTED_PACKAGES_PROBE, 2, complete(then));
        let mut t = Target::with_connection(name, TargetState::Enabled, Box::new(conn.clone()));
        t.record_package_baseline().await;
        (t, conn)
    }

    #[tokio::test]
    async fn each_enabled_host_gets_one_entry_and_disabled_ones_are_named() {
        let (h1, _) = host("h1", "a 0:1-1 x86_64\n", "a 0:1-2 x86_64\n").await;
        let (h2, _) = host("h2", "a 0:1-1 x86_64\n", "a 0:1-1 x86_64\n").await;
        let (mut h3, c3) = host("h3", "a 0:1-1 x86_64\n", "\n").await;
        h3.set_state(TargetState::Disabled);
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", vec![h1, h2, h3]);

        PackageDiff
            .call(&mut session, &matches(&PackageDiff, &[]))
            .await
            .unwrap();

        assert_eq!(
            buf.contents(),
            "h1 (log:h1:1):\n  added 0, removed 0, changed 1\n  changed:\n    a.x86_64 1-1 -> 1-2\n\
             h2 (log:h2:1):\n  no package changes\n\
             skipped disabled: h3\n"
        );
        let entry = session.targets().get("h1").unwrap().out()[0].clone();
        assert_eq!(entry.command, PACKAGE_DIFF_COMMAND);
        assert_eq!(entry.exitcode, 0);
        assert!(session.targets().get("h3").unwrap().out().is_empty());
        assert_eq!(c3.commands(), [BOOTED_PACKAGES_PROBE]);
    }

    #[tokio::test]
    async fn a_named_host_is_the_only_one_read() {
        let (h1, c1) = host("h1", "a 0:1-1 x86_64\n", "a 0:1-1 x86_64\n").await;
        let (h2, c2) = host("h2", "a 0:1-1 x86_64\n", "a 0:1-1 x86_64\n").await;
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", vec![h1, h2]);

        PackageDiff
            .call(&mut session, &matches(&PackageDiff, &["-t", "h2"]))
            .await
            .unwrap();

        assert_eq!(buf.contents(), "h2 (log:h2:1):\n  no package changes\n");
        assert_eq!(c1.commands().len(), 1);
        assert_eq!(c2.commands().len(), 2);
    }

    #[tokio::test]
    async fn a_package_name_cannot_drive_the_terminal() {
        let (h1, _) = host("h1", "a 0:1-1 x86_64\n", "ev\x1b[2Jil 0:1-1 x86_64\n").await;
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", vec![h1]);

        PackageDiff
            .call(&mut session, &matches(&PackageDiff, &[]))
            .await
            .unwrap();

        let shown = buf.contents();
        assert!(!shown.contains('\x1b'), "{shown:?}");
        assert!(shown.contains("  evil.x86_64 1-1\n"), "{shown:?}");
    }

    /// The comparison is `package_diff`'s alone: tearing a host down or
    /// unlocking it reads no package set.
    #[tokio::test]
    async fn quit_and_unlock_read_no_package_set() {
        use crate::commands::{HostsUnlock, Quit};

        let listings = |c: &MockConnection| {
            c.commands()
                .iter()
                .filter(|c| c.contains(PACKAGE_SET_END))
                .count()
        };
        for quit in [false, true] {
            let (mut t, conn) = host("h1", "a 0:1-1 x86_64\n", "a 0:1-2 x86_64\n").await;
            t.lock("").await.unwrap();
            let (mut session, _) = session_with_targets("SUSE:Maintenance:1:1", vec![t]);
            assert!(conn.file_contents(mtui_hosts::TARGET_LOCK_PATH).is_some());

            if quit {
                Quit.call(&mut session, &matches(&Quit, &[])).await.unwrap();
                assert!(conn.is_closed());
            } else {
                HostsUnlock
                    .call(&mut session, &matches(&HostsUnlock, &[]))
                    .await
                    .unwrap();
            }

            assert!(
                conn.file_contents(mtui_hosts::TARGET_LOCK_PATH).is_none(),
                "quit={quit}: the lock was not released, so nothing reached the host"
            );
            assert_eq!(listings(&conn), 1, "quit={quit}: {:?}", conn.commands());
        }
    }
}
