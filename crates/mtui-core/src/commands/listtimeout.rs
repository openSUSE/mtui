//! The `list_timeout` command.

use async_trait::async_trait;
use clap::ArgMatches;
use mtui_types::system::System;

use crate::command::{Command, Scope};
use crate::error::CommandResult;
use crate::session::Session;

/// Prints the current command timeout per host, in seconds.
///
/// Each host's `(hostname, system, timeout_secs)` (the
/// [`Reporter::timeout`](mtui_hosts) fields) is snapshotted, then rendered.
pub struct ListTimeout;

#[async_trait]
impl Command for ListTimeout {
    fn name(&self) -> &'static str {
        "list_timeout"
    }

    fn about(&self) -> Option<&'static str> {
        Some("Prints the current command timeout per host, in seconds.")
    }

    fn scope(&self) -> Scope {
        Scope::Fanout
    }

    async fn call(&self, session: &mut Session, _args: &ArgMatches) -> CommandResult {
        let rows: Vec<(String, System, u64)> = session
            .targets()
            .targets()
            .map(|t| {
                (
                    t.hostname().to_owned(),
                    t.system().clone(),
                    t.timeout_secs(),
                )
            })
            .collect();
        if rows.is_empty() {
            session.display.println("No hosts connected.");
            return Ok(());
        }
        for (name, system, secs) in rows {
            session.display.list_timeout(&name, &system, secs);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testkit::{empty_session, matches, session_with_hosts};

    #[test]
    fn name_and_fanout_scope() {
        assert_eq!(ListTimeout.name(), "list_timeout");
        assert_eq!(ListTimeout.scope(), Scope::Fanout);
    }

    #[tokio::test]
    async fn no_hosts_prints_none_line() {
        let (mut session, buf) = empty_session();
        let args = matches(&ListTimeout, &[]);
        ListTimeout.call(&mut session, &args).await.unwrap();
        assert!(
            buf.contents().contains("No hosts connected."),
            "{}",
            buf.contents()
        );
    }

    #[tokio::test]
    async fn prints_seconds_per_host() {
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(&ListTimeout, &[]);
        ListTimeout.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("h1"), "{out}");
        assert!(out.contains('s'), "{out}");
    }

    #[tokio::test]
    async fn a_hostile_system_is_listed_as_one_bounded_line() {
        use crate::commands::testkit::{hostile_host, hostile_system_shown, session_with_targets};
        let (mut session, buf) =
            session_with_targets("SUSE:Maintenance:1:1", vec![hostile_host("h1", "")]);
        ListTimeout
            .call(&mut session, &matches(&ListTimeout, &[]))
            .await
            .unwrap();
        assert_eq!(
            buf.contents(),
            format!("h1                   ({}): 300s\n", hostile_system_shown())
        );
    }
}
