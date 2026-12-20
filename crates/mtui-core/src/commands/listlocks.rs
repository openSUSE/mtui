//! The `list_locks` command.

use std::collections::BTreeSet;

use async_trait::async_trait;
use clap::{Arg, ArgAction, ArgMatches};

use super::support::{add_hosts_arg, select_hosts};
use crate::command::{Command, Scope};
use crate::display::LockStatus;
use crate::error::{CommandError, CommandResult};
use crate::session::Session;

/// Lists the lock state of all connected hosts.
///
/// By default the zypper/operation locks (set by `lock` and the
/// install/update/prepare/downgrade flows); `-p`/`--pool` lists the host *pool*
/// claims taken during pool selection instead.
///
/// The enabled hosts (honouring `-t`) are read concurrently through
/// [`HostsGroup::lock_rows`](mtui_hosts::HostsGroup::lock_rows) and printed in
/// selection order. The reads need `&mut` targets, so they finish before
/// `display`, which borrows the session mutably, is driven.
pub struct ListLocks;

#[async_trait]
impl Command for ListLocks {
    fn name(&self) -> &'static str {
        "list_locks"
    }

    fn about(&self) -> Option<&'static str> {
        Some("Lists the lock state of all connected hosts.")
    }

    fn scope(&self) -> Scope {
        Scope::Fanout
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        add_hosts_arg(cmd).arg(
            Arg::new("pool")
                .short('p')
                .long("pool")
                .action(ArgAction::SetTrue)
                .help("list pool-claim locks instead of zypper/operation locks"),
        )
    }

    fn complete(&self, session: &Session, text: &str, _line: &str) -> Vec<String> {
        ["-p", "--pool"]
            .into_iter()
            .map(str::to_owned)
            .chain(session.targets().names())
            .filter(|s| s.starts_with(text))
            .collect()
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        let pool = args.get_flag("pool");
        let targets = session.targets_mut();
        let hosts = select_hosts(targets, args, true)?;
        if hosts.is_empty() {
            return Err(CommandError::NoRefhostsDefined);
        }

        let scope: BTreeSet<String> = hosts.iter().cloned().collect();
        let rows = targets.lock_rows(pool, Some(&scope)).await;

        for name in &hosts {
            let Some((system, row)) = rows.get(name) else {
                continue;
            };
            let status = LockStatus {
                is_locked: row.is_locked,
                is_mine: row.is_mine,
                locked_by: row.locked_by.clone(),
                time: row.time.clone(),
                comment: row.comment.clone(),
                sibling: row.sibling.clone(),
                invalid: row.invalid,
                lease: row.lease,
            };
            session.display.list_locks(name, system, &status);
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
        assert_eq!(ListLocks.name(), "list_locks");
        assert_eq!(ListLocks.scope(), Scope::Fanout);
    }

    #[tokio::test]
    async fn reports_not_locked_for_free_host() {
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(&ListLocks, &["-t", "h1"]);
        ListLocks.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("h1"), "{out}");
        assert!(out.contains("not locked"), "{out}");
    }

    #[tokio::test]
    async fn an_invalid_lock_file_is_listed_as_invalid_not_as_free() {
        use mtui_hosts::{MockConnection, POOL_LOCK_PATH, TARGET_LOCK_PATH, Target};
        use mtui_types::enums::TargetState;

        for (path, flags) in [(TARGET_LOCK_PATH, &[][..]), (POOL_LOCK_PATH, &["-p"][..])] {
            let conn = MockConnection::new("h1").with_file(path, Vec::new());
            let (mut session, buf) = crate::commands::testkit::session_with_targets(
                "SUSE:Maintenance:1:1",
                vec![Target::with_connection(
                    "h1",
                    TargetState::Enabled,
                    Box::new(conn),
                )],
            );
            let args = matches(&ListLocks, flags);
            ListLocks.call(&mut session, &args).await.unwrap();
            let out = buf.contents();
            assert!(
                out.contains("invalid lock file (empty or unparseable)"),
                "{out}"
            );
            assert!(!out.contains("not locked"), "{out}");
        }
    }

    #[tokio::test]
    async fn a_hostile_lock_is_listed_as_one_clean_bounded_line() {
        use mtui_hosts::{MockConnection, POOL_LOCK_PATH, TARGET_LOCK_PATH, Target};
        use mtui_types::enums::TargetState;
        use mtui_types::fixtures::{hostile_inline, hostile_inline_shown};

        let by = hostile_inline(80);
        let conn = MockConnection::new("h1")
            .with_file(
                TARGET_LOCK_PATH,
                format!("1700000000:{by}:4242:{}", hostile_inline(300)).into_bytes(),
            )
            .with_file(
                POOL_LOCK_PATH,
                format!("1700000000:{by}:4242:mtui pool SUSE:\u{1b}[2JMaintenance:\u{202e}9:9 [x]")
                    .into_bytes(),
            );
        for (flags, comment) in [
            (&[][..], hostile_inline_shown(300)),
            (&["-p"][..], "SUSE:Maintenance:9:9".to_owned()),
        ] {
            let target =
                Target::with_connection("h1", TargetState::Enabled, Box::new(conn.clone()));
            let system = target.system().to_string();
            let (mut session, buf) = crate::commands::testkit::session_with_targets(
                "SUSE:Maintenance:1:1",
                vec![target],
            );
            ListLocks
                .call(&mut session, &matches(&ListLocks, flags))
                .await
                .unwrap();
            assert_eq!(
                buf.contents(),
                format!(
                    "{:20} {system:20}: since Tuesday, 14.11.2023 22:13 UTC by {} : {comment}\n",
                    "h1",
                    hostile_inline_shown(80)
                )
            );
        }
    }

    fn delayed_targets(names: &[&str], delay: std::time::Duration) -> Vec<mtui_hosts::Target> {
        use mtui_hosts::{MockConnection, Target};
        use mtui_types::enums::TargetState;

        names
            .iter()
            .map(|&n| {
                let conn = MockConnection::new(n).with_sftp_session_delay(delay);
                Target::with_connection(n, TargetState::Enabled, Box::new(conn))
            })
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn reads_hosts_in_parallel() {
        let delay = std::time::Duration::from_secs(10);
        let (mut session, buf) = crate::commands::testkit::session_with_targets(
            "SUSE:Maintenance:1:1",
            delayed_targets(&["h1", "h2", "h3"], delay),
        );
        let args = matches(&ListLocks, &[]);

        let start = tokio::time::Instant::now();
        ListLocks.call(&mut session, &args).await.unwrap();

        assert!(start.elapsed() < delay * 2, "{:?}", start.elapsed());
        let out = buf.contents();
        for host in ["h1", "h2", "h3"] {
            assert!(out.contains(host), "{out}");
        }
    }

    #[tokio::test]
    async fn keeps_target_order() {
        let (mut session, buf) =
            session_with_hosts("SUSE:Maintenance:1:1", &["h1", "h2", "h3"], "ok");
        let args = matches(&ListLocks, &["-t", "h3", "-t", "h1"]);
        ListLocks.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        let (h3, h1) = (out.find("h3").expect(&out), out.find("h1").expect(&out));
        assert!(h3 < h1, "{out}");
        assert!(!out.contains("h2"), "{out}");
    }

    #[tokio::test]
    async fn never_reads_a_disabled_host() {
        use mtui_hosts::{MockConnection, TARGET_LOCK_PATH, Target};
        use mtui_types::enums::TargetState;

        let foreign = MockConnection::new("h2")
            .with_file(TARGET_LOCK_PATH, b"1700000000:alice:4242:busy".to_vec());
        let (mut session, buf) = crate::commands::testkit::session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![
                Target::with_connection(
                    "h1",
                    TargetState::Enabled,
                    Box::new(MockConnection::new("h1")),
                ),
                Target::with_connection("h2", TargetState::Disabled, Box::new(foreign.clone())),
            ],
        );
        let args = matches(&ListLocks, &[]);
        ListLocks.call(&mut session, &args).await.unwrap();

        assert!(foreign.sftp_ops().is_empty(), "{:?}", foreign.sftp_ops());
        let out = buf.contents();
        assert!(!out.contains("h2"), "{out}");
        assert!(!out.contains("alice"), "{out}");
    }

    #[tokio::test]
    async fn no_hosts_errors() {
        let (mut session, _buf) = crate::commands::testkit::empty_session();
        let args = matches(&ListLocks, &[]);
        let err = ListLocks.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::NoRefhostsDefined));
    }

    #[tokio::test]
    async fn unknown_host_errors() {
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(&ListLocks, &["-t", "ghost"]);
        let err = ListLocks.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(_)));
    }

    #[tokio::test]
    async fn pool_flag_is_accepted() {
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(&ListLocks, &["-p"]);
        ListLocks.call(&mut session, &args).await.unwrap();
        // A free host reports "not locked" on the pool path too.
        assert!(buf.contents().contains("not locked"));
    }

    #[test]
    fn complete_offers_pool_flag_and_matching_hosts() {
        let (session, _buf) =
            session_with_hosts("SUSE:Maintenance:1:1", &["host-a", "host-b"], "ok");
        let got = ListLocks.complete(&session, "-p", "list_locks -p");
        assert_eq!(got, vec!["-p".to_owned()]);
        let got = ListLocks.complete(&session, "host-a", "list_locks host-a");
        assert_eq!(got, vec!["host-a".to_owned()]);
    }

    #[tokio::test]
    async fn a_hostile_system_is_listed_as_one_bounded_line() {
        use crate::commands::testkit::{hostile_host, hostile_system_shown, session_with_targets};
        let (mut session, buf) =
            session_with_targets("SUSE:Maintenance:1:1", vec![hostile_host("h1", "")]);
        ListLocks
            .call(&mut session, &matches(&ListLocks, &["-t", "h1"]))
            .await
            .unwrap();
        assert_eq!(
            buf.contents(),
            format!(
                "h1                   {}: not locked\n",
                hostile_system_shown()
            )
        );
    }
}
