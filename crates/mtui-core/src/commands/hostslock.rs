//! The `lock` command (host operation lock).

use std::collections::BTreeSet;

use async_trait::async_trait;
use clap::{Arg, ArgAction, ArgMatches};
use mtui_hosts::{ContendedSurface, LockOutcome, contended_lock_reason};

use super::support::{add_hosts_arg, host_completion, named_disabled_line, select_hosts};
use crate::command::{Command, Scope};
use crate::error::{CommandError, CommandResult};
use crate::session::Session;

/// Locks hosts for exclusive usage (the operation/zypper lock).
///
/// Locks all repository transactions on the target hosts (or only those named
/// with `-t`) with a `timestamp:user:pid[:comment]` remote lock, removed
/// automatically on session exit; a `-c` comment makes it a reservation that
/// this session's own flows leave in place until `unlock` or session exit.
pub struct HostLock;

#[async_trait]
impl Command for HostLock {
    fn name(&self) -> &'static str {
        "lock"
    }

    fn about(&self) -> Option<&'static str> {
        Some("Locks hosts for exclusive usage (the operation/zypper lock).")
    }

    fn scope(&self) -> Scope {
        Scope::Explicit
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        add_hosts_arg(cmd).arg(
            Arg::new("comment")
                .short('c')
                .long("comment")
                .num_args(1..)
                .action(ArgAction::Append)
                .value_name("COMMENT")
                .help("Lock comment (held across operations until unlock or session exit)"),
        )
    }

    fn complete(&self, session: &Session, text: &str, _line: &str) -> Vec<String> {
        host_completion(session, text)
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        let given = args
            .get_many::<String>("comment")
            .map(|it| it.cloned().collect::<Vec<_>>().join(" "));
        let blank = given.as_ref().is_some_and(|c| c.trim().is_empty());
        let comment = given.unwrap_or_default();
        let session_user = session.config.session_user.clone();
        let names: BTreeSet<String> = select_hosts(session.targets(), args, true)?
            .into_iter()
            .collect();
        if let Some(line) = named_disabled_line(session.targets(), args) {
            session.display.println(&line);
        }
        let targets = session.targets_mut();
        let outcomes = targets.lock(&comment, Some(&names)).await;
        // `Contended` is benign — another owner holds the lock — so only a real
        // transport error (`Failed`) fails the command.
        let mut failed: Vec<String> = Vec::new();
        let unmarked: BTreeSet<String> = names
            .into_iter()
            .filter(|h| {
                targets
                    .get(h)
                    .is_some_and(mtui_hosts::Target::holds_unmarked_operation_lock)
            })
            .collect();
        for (host, outcome) in &outcomes {
            match outcome {
                // A blank comment leaves an earlier reservation standing.
                LockOutcome::Acquired if blank && unmarked.contains(host) => {
                    session.display.println(&format!(
                        "{host}: locked; the comment is blank and makes no reservation"
                    ));
                }
                LockOutcome::Acquired => session.display.println(&format!("{host}: locked")),
                LockOutcome::Contended(owner) => session.display.println(&format!(
                    "{host}: skipped, {}",
                    contended_lock_reason(owner, &session_user, ContendedSurface::Repl)
                )),
                LockOutcome::Failed(reason) => {
                    session
                        .display
                        .println(&format!("{host}: FAILED ({reason})"));
                    failed.push(host.clone());
                }
                LockOutcome::Skipped(reason) => session
                    .display
                    .println(&format!("{host}: skipped, {reason}")),
                LockOutcome::Released => {}
            }
        }

        if failed.is_empty() {
            Ok(())
        } else {
            Err(CommandError::Other(format!(
                "lock failed on: {}",
                failed.join(", ")
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use mtui_hosts::{MockConnection, TARGET_LOCK_PATH, Target};
    use mtui_types::enums::TargetState;

    use super::*;
    use crate::commands::testkit::{
        matches, session_with_hosts, session_with_lock_outcomes, session_with_targets,
    };

    #[tokio::test]
    async fn a_hostile_lock_owner_is_named_as_one_clean_bounded_line() {
        use mtui_types::fixtures::{hostile_inline, hostile_inline_shown};
        let line = format!("1700000000:{}:4242", hostile_inline(80));
        let conn = MockConnection::new("h1").with_file(TARGET_LOCK_PATH, line.into_bytes());
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(conn),
            )],
        );
        HostLock
            .call(&mut session, &matches(&HostLock, &[]))
            .await
            .unwrap();
        assert_eq!(
            buf.contents(),
            format!(
                "h1: skipped, held by {} since Tuesday, 14.11.2023 22:13 UTC, possibly a live \
                 mtui; check list_locks (unlock --force clears every selected host)\n",
                hostile_inline_shown(80)
            )
        );
    }

    #[test]
    fn name_and_fanout_scope() {
        assert_eq!(HostLock.name(), "lock");
        assert_eq!(HostLock.scope(), Scope::Explicit);
    }

    #[tokio::test]
    async fn lock_without_comment_succeeds() {
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(&HostLock, &[]);
        HostLock.call(&mut session, &args).await.unwrap();
        assert!(buf.contents().contains("h1: locked"), "{}", buf.contents());
    }

    #[tokio::test]
    async fn lock_failure_errors_and_names_host() {
        let (mut session, buf) =
            session_with_lock_outcomes("SUSE:Maintenance:1:1", &[("h1", true), ("h2", false)]);
        let args = matches(&HostLock, &[]);
        let err = HostLock.call(&mut session, &args).await.unwrap_err();
        match err {
            CommandError::Other(msg) => {
                assert!(msg.contains("h2"), "{msg}");
                assert!(!msg.contains("h1"), "only h2 failed: {msg}");
            }
            other => panic!("expected Other, got {other:?}"),
        }
        let out = buf.contents();
        assert!(out.contains("h1: locked"), "{out}");
        assert!(out.contains("h2: FAILED"), "{out}");
    }

    #[tokio::test]
    async fn lock_names_the_owner_of_a_contended_host() {
        // `lock`'s skip stayed anonymous while `run`/`unlock` learned to name
        // the owner (#521), which would have left it the one contention report
        // in the tree naming nobody. The payload is already in hand.
        let conn = MockConnection::new("h2")
            .with_file(TARGET_LOCK_PATH, b"1700000000:alice:4242:busy".to_vec());
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![Target::with_connection(
                "h2",
                TargetState::Enabled,
                Box::new(conn.clone()),
            )],
        );
        session.config.session_user = "bob".to_owned();
        let args = matches(&HostLock, &[]);
        HostLock.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(
            out.contains("h2: skipped, held by alice since Tuesday, 14.11.2023 22:13 UTC"),
            "{out}"
        );
        assert!(
            !out.contains("(you)") && !out.contains("mtui of yours"),
            "a colleague's lock must not read as the caller's own: {out}"
        );
        assert!(
            conn.file_contents(TARGET_LOCK_PATH).is_some(),
            "a contended lock must survive `lock`"
        );
    }

    #[tokio::test]
    async fn lock_reports_an_invalid_lock_file_as_a_failure_and_leaves_it() {
        let conn = MockConnection::new("h1").with_file(TARGET_LOCK_PATH, Vec::new());
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(conn.clone()),
            )],
        );
        let args = matches(&HostLock, &[]);

        let err = HostLock.call(&mut session, &args).await.unwrap_err();

        assert!(matches!(err, CommandError::Other(m) if m.contains("h1")));
        let out = buf.contents();
        assert!(
            out.contains("h1: FAILED (h1: lock file /var/lock/mtui.lock is invalid")
                && out.contains("unlock -t h1 --force"),
            "{out}"
        );
        assert_eq!(conn.file_contents(TARGET_LOCK_PATH), Some(Vec::new()));
    }

    #[tokio::test]
    async fn lock_scoped_by_t_never_touches_the_unselected_host() {
        // Mutation to catch: reverting to the whole-group `targets.lock(..)`
        // fan-out would also lock h2, and this only fails on the file, not the
        // printed lines.
        let c1 = MockConnection::new("h1");
        let c2 = MockConnection::new("h2");
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![
                Target::with_connection("h1", TargetState::Enabled, Box::new(c1.clone())),
                Target::with_connection("h2", TargetState::Enabled, Box::new(c2.clone())),
            ],
        );
        let args = matches(&HostLock, &["-t", "h1"]);
        HostLock.call(&mut session, &args).await.unwrap();
        assert!(buf.contents().contains("h1: locked"), "{}", buf.contents());
        assert!(
            c2.file_contents(TARGET_LOCK_PATH).is_none(),
            "an unselected host must never be locked"
        );
    }

    #[tokio::test]
    async fn lock_named_host_not_connected_errors_and_writes_nothing() {
        let c1 = MockConnection::new("h1");
        let (mut session, _buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(c1.clone()),
            )],
        );
        let args = matches(&HostLock, &["-t", "nosuchhost"]);
        let err = HostLock.call(&mut session, &args).await.unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("nosuchhost") && m.contains("not connected")),
            "{err}"
        );
        assert!(c1.file_contents(TARGET_LOCK_PATH).is_none());
    }

    #[tokio::test]
    async fn lock_excludes_a_disabled_host() {
        let c1 = MockConnection::new("h1");
        let c2 = MockConnection::new("h2");
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![
                Target::with_connection("h1", TargetState::Enabled, Box::new(c1.clone())),
                Target::with_connection("h2", TargetState::Disabled, Box::new(c2.clone())),
            ],
        );
        let args = matches(&HostLock, &[]);
        HostLock.call(&mut session, &args).await.unwrap();
        assert!(buf.contents().contains("h1: locked"), "{}", buf.contents());
        assert!(
            !buf.contents().contains("h2"),
            "a disabled host must not appear in a bare lock: {}",
            buf.contents()
        );
        assert!(c2.file_contents(TARGET_LOCK_PATH).is_none());
    }

    #[tokio::test]
    async fn lock_names_a_disabled_host_given_with_t_and_leaves_it() {
        for (argv, want) in [
            (&["-t", "h2"][..], "skipped disabled: h2\n"),
            (
                &["-t", "h1", "-t", "h2"],
                "skipped disabled: h2\nh1: locked\n",
            ),
        ] {
            let c2 = MockConnection::new("h2");
            let (mut session, buf) = session_with_targets(
                "SUSE:Maintenance:1:1",
                vec![
                    Target::with_connection(
                        "h1",
                        TargetState::Enabled,
                        Box::new(MockConnection::new("h1")),
                    ),
                    Target::with_connection("h2", TargetState::Disabled, Box::new(c2.clone())),
                ],
            );
            HostLock
                .call(&mut session, &matches(&HostLock, argv))
                .await
                .unwrap();
            assert_eq!(buf.contents(), want, "{argv:?}");
            assert!(c2.file_contents(TARGET_LOCK_PATH).is_none());
        }
    }

    #[tokio::test]
    async fn lock_reports_an_unconnected_host_as_skipped_not_locked() {
        // Mutation to catch: dropping `lock_where`'s `has_operation_lock` guard
        // makes an unconnected target print `locked` again (`Target::lock` is
        // a no-op `Ok(())` on `self.lock == None`).
        let unconnected = Target::new(&mtui_config::Config::default(), "h1", TargetState::Enabled);
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", vec![unconnected]);
        let args = matches(&HostLock, &[]);
        HostLock.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("h1: skipped, not connected"), "{out}");
        assert!(!out.contains("h1: locked"), "{out}");
    }

    #[tokio::test]
    async fn lock_with_multiword_comment_joins_it() {
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        // A REMAINDER-style multi-word value, joined with spaces.
        let args = matches(&HostLock, &["-c", "under", "test"]);
        HostLock.call(&mut session, &args).await.unwrap();
    }

    #[tokio::test]
    async fn lock_says_that_a_blank_comment_makes_no_reservation() {
        for (argv, want) in [
            (
                &["-c", " \n"][..],
                "h1: locked; the comment is blank and makes no reservation\n",
            ),
            (&["-c", "why"], "h1: locked\n"),
            (&[], "h1: locked\n"),
        ] {
            let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
            HostLock
                .call(&mut session, &matches(&HostLock, argv))
                .await
                .unwrap();
            assert_eq!(buf.contents(), want, "{argv:?}");
        }
        // A reservation from before stands, on the host that has one.
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1", "h2"], "ok");
        for argv in [&["-t", "h1", "-c", "why"][..], &["-c", " "]] {
            HostLock
                .call(&mut session, &matches(&HostLock, argv))
                .await
                .unwrap();
        }
        assert_eq!(
            buf.contents(),
            "h1: locked\nh1: locked\n\
             h2: locked; the comment is blank and makes no reservation\n"
        );
        assert!(
            !session
                .targets()
                .get("h1")
                .unwrap()
                .holds_unmarked_operation_lock()
        );
        // Nothing was locked, so there is nothing to say about it.
        let conn = MockConnection::new("h1")
            .with_file(TARGET_LOCK_PATH, b"1700000000:alice:4242:busy".to_vec());
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![Target::with_connection(
                "h1",
                TargetState::Enabled,
                Box::new(conn),
            )],
        );
        HostLock
            .call(&mut session, &matches(&HostLock, &["-c", " "]))
            .await
            .unwrap();
        let out = buf.contents();
        assert!(out.starts_with("h1: skipped, held by alice"), "{out}");
        assert!(!out.contains("reservation"), "{out}");
    }

    #[test]
    fn complete_offers_host_names() {
        let (session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        assert_eq!(
            HostLock.complete(&session, "h", "lock h"),
            vec!["h1".to_owned()]
        );
    }
}
