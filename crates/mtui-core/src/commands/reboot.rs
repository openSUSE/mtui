//! The `reboot` command.

use async_trait::async_trait;
use clap::ArgMatches;
use mtui_hosts::{ContendedSurface, LockOutcome, contended_lock_reason};

use super::support::{add_hosts_arg, complete_fanout, named_hosts, stranded_locks};
use crate::command::{Command, Scope};
use crate::error::{CommandError, CommandResult};
use crate::session::Session;

/// Reboots reference hosts under their operation locks and reconnects once they are back up.
///
/// Reboots every connected host (or only those given with `-t`), dispatching
/// without waiting since the SSH connection is expected to drop, then
/// reconnecting each with retries and backoff. Transactional or not.
///
/// A reboot clears `/var/lock` (tmpfs), so the reservations (`lock -c`), pool
/// claims and a Product Increment's testing lock (the report's `lock_comment`)
/// this session held are re-applied once the host is back; another owner's lock
/// is never overwritten. A hold that could not be re-taken is reported on its own
/// line naming the host and the hold, and the reboot outcome stays a success.
///
/// Before rebooting, the command takes an operation lock on every selected host.
/// If a selected host is locked by another tester, or any lock cannot be acquired,
/// it refuses the entire selection and names the blocked host. Locks it acquired
/// only for this reboot are not re-taken after reconnect; pre-existing reservations
/// and the report's testing lock are restored by the reboot lifecycle.
pub struct Reboot;

#[async_trait]
impl Command for Reboot {
    fn name(&self) -> &'static str {
        "reboot"
    }

    fn about(&self) -> Option<&'static str> {
        Some(
            "Locks all selected hosts first; refuses the entire reboot if another owner holds one.",
        )
    }

    fn scope(&self) -> Scope {
        Scope::Explicit
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        add_hosts_arg(cmd)
    }

    fn complete(&self, session: &Session, text: &str, line: &str) -> Vec<String> {
        complete_fanout(session, &[], Vec::new(), line, text)
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        // An explicit host that is not connected is rejected; the deprecated
        // `all` sentinel, like no `-t` at all, means every connected host.
        let targets = session.targets();
        if targets.is_empty() {
            return Err(CommandError::NoRefhostsDefined);
        }
        let all_names: std::collections::BTreeSet<String> = targets.names().into_iter().collect();
        let selected: std::collections::BTreeSet<String> = if named_hosts(args) {
            match super::support::hosts_arg(args) {
                Some(hosts) if hosts.iter().any(|h| h == "all") => all_names.clone(),
                Some(hosts) => {
                    for name in &hosts {
                        if !all_names.contains(name) {
                            return Err(CommandError::HostNotConnected(name.clone()));
                        }
                    }
                    hosts.into_iter().collect()
                }
                None => all_names.clone(),
            }
        } else {
            all_names.clone()
        };

        // Claim every selected host before the first reboot. A partial lock
        // acquisition must roll back and leave the entire selection untouched.
        let session_user = session.config.session_user.clone();
        let relock = session.metadata().base().lock_comment.clone();
        let targets = session.targets_mut();
        let lock_outcomes = targets.lock("", Some(&selected)).await;
        // Only hosts that actually hold an unmarked operation lock are temporary.
        // This includes a temporary lock retained after an earlier failed reconnect,
        // while comment-marked reservations stay persistent.
        let mut temporary = selected.clone();
        temporary.retain(|host| {
            targets
                .get(host)
                .is_some_and(|target| target.holds_unmarked_operation_lock())
        });
        let mut blocked = Vec::new();
        let mut lock_lines = Vec::new();
        for (host, outcome) in &lock_outcomes {
            match outcome {
                LockOutcome::Acquired => {}
                LockOutcome::Contended(owner) => {
                    blocked.push(host.clone());
                    lock_lines.push(format!(
                        "{host}: skipped, {}",
                        contended_lock_reason(owner, &session_user, ContendedSurface::Repl)
                    ));
                }
                LockOutcome::Failed(reason) => {
                    blocked.push(host.clone());
                    lock_lines.push(format!("{host}: lock FAILED ({reason})"));
                }
                LockOutcome::Skipped(reason) => {
                    blocked.push(host.clone());
                    lock_lines.push(format!("{host}: skipped, {reason}"));
                }
                LockOutcome::Released => {}
            }
        }
        if !blocked.is_empty() {
            lock_lines.extend(stranded_locks(
                "reboot",
                &targets.unlock_taken(&temporary).await,
            ));
            for line in &lock_lines {
                session.display.println(line);
            }
            blocked.sort();
            return Err(CommandError::Other(format!(
                "could not lock: {}",
                blocked.join(", ")
            )));
        }

        let report = targets
            .reboot_selected_with_temporary_locks("reboot", &relock, &selected, &temporary)
            .await;
        lock_lines.extend(report.lost_holds.iter().map(|loss| loss.describe()));
        // Release only temporary locks still owned by this target. A PI
        // reservation re-applied during reconnect is comment-marked and is
        // deliberately excluded. This also cleans up hosts that never rebooted
        // and therefore still have the temporary lock file.
        let cleanup: std::collections::BTreeSet<String> = temporary
            .iter()
            .filter(|host| {
                targets
                    .get(host)
                    .is_some_and(|target| target.holds_unmarked_operation_lock())
            })
            .cloned()
            .collect();
        lock_lines.extend(stranded_locks(
            "reboot",
            &targets.unlock_taken(&cleanup).await,
        ));
        let outcomes = &report.outcomes;

        // `Err` is a failed reconnect *or* an unchanged boot id (the host never
        // rebooted); either must fail the command, so an MCP caller never sees a
        // silent success on a host that did not reboot.
        let mut failed: Vec<String> = Vec::new();
        let mut ok: Vec<String> = Vec::new();
        let mut failed_lines: Vec<String> = Vec::new();
        for (host, outcome) in outcomes {
            match outcome {
                Ok(()) => ok.push(host.clone()),
                Err(reason) => {
                    failed_lines.push(format!("{host}: FAILED ({reason})"));
                    failed.push(host.clone());
                }
            }
        }
        // Identical successes share one verdict; failures stay per-host.
        // `outcomes` is a BTreeMap so `ok` is already sorted.
        if ok.len() > 1 {
            session
                .display
                .println(&format!("rebooted & reconnected on {}", ok.join(", ")));
        } else if let Some(host) = ok.first() {
            session
                .display
                .println(&format!("{host}: rebooted & reconnected"));
        }
        for line in &failed_lines {
            session.display.println(line);
        }
        // Lock losses are degradation, not reboot failure. They use the same
        // line collection as preflight lock messages so MCP sees every re-take
        // failure as well.
        for line in &lock_lines {
            session.display.println(line);
        }

        if failed.is_empty() {
            Ok(())
        } else {
            Err(CommandError::Other(format!(
                "reboot failed on: {}",
                failed.join(", ")
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testkit::{
        empty_session, matches, session_with_hosts, session_with_reboot_outcomes,
    };

    fn booting_host(name: &str) -> (mtui_hosts::Target, mtui_hosts::MockConnection) {
        use mtui_hosts::{MockConnection, Target};
        use mtui_types::enums::TargetState;
        use mtui_types::hostlog::CommandLog;

        let conn = MockConnection::new(name)
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_changing_boot_id();
        let target = Target::with_connection(name, TargetState::Enabled, Box::new(conn.clone()));
        (target, conn)
    }

    const OP_LOCK_PATH: &str = "/var/lock/mtui.lock";

    #[tokio::test]
    async fn unlocked_host_reboots_and_releases_operation_lock() {
        use crate::commands::testkit::session_with_targets;

        let (target, conn) = booting_host("h1");
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", vec![target]);

        Reboot
            .call(&mut session, &matches(&Reboot, &[]))
            .await
            .unwrap();

        assert_eq!(conn.fired_commands(), ["reboot"]);
        assert!(buf.contents().contains("rebooted & reconnected"));
        assert!(
            !session
                .targets_mut()
                .get_mut("h1")
                .unwrap()
                .is_locked()
                .await
                .unwrap(),
            "successful reboot must release its operation lock"
        );
    }

    #[tokio::test]
    async fn foreign_operation_lock_refuses_reboot_and_names_owner() {
        use crate::commands::testkit::session_with_targets;
        use mtui_hosts::{MockConnection, Target};
        use mtui_types::enums::TargetState;
        use mtui_types::hostlog::CommandLog;

        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_changing_boot_id()
            .with_file(OP_LOCK_PATH, b"1700000000:alice:4242:busy".to_vec());
        let target = Target::with_connection("h1", TargetState::Enabled, Box::new(conn.clone()));
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", vec![target]);
        session.config.session_user = "bob".to_owned();

        let err = Reboot
            .call(&mut session, &matches(&Reboot, &[]))
            .await
            .unwrap_err();

        assert!(matches!(err, CommandError::Other(msg) if msg.contains("h1")));
        assert!(
            buf.contents().contains("held by alice"),
            "{}",
            buf.contents()
        );
        assert!(conn.fired_commands().is_empty(), "locked host rebooted");
    }

    #[tokio::test]
    async fn one_foreign_locked_host_prevents_every_selected_reboot() {
        use crate::commands::testkit::session_with_targets;
        use mtui_hosts::{MockConnection, Target};
        use mtui_types::enums::TargetState;
        use mtui_types::hostlog::CommandLog;

        let (h1, conn1) = booting_host("h1");
        let (mut h3, conn3) = booting_host("h3");
        h3.lock("").await.unwrap();
        let conn2 = MockConnection::new("h2")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_changing_boot_id()
            .with_file(OP_LOCK_PATH, b"1700000000:alice:4242:busy".to_vec());
        let h2 = Target::with_connection("h2", TargetState::Enabled, Box::new(conn2.clone()));
        let (mut session, _buf) = session_with_targets("SUSE:Maintenance:1:1", vec![h1, h2, h3]);
        session.config.session_user = "bob".to_owned();

        assert!(
            Reboot
                .call(&mut session, &matches(&Reboot, &[]))
                .await
                .is_err()
        );

        assert!(conn1.fired_commands().is_empty(), "unlocked peer rebooted");
        assert!(conn2.fired_commands().is_empty(), "locked host rebooted");
        assert!(conn3.fired_commands().is_empty(), "locked peer rebooted");
        assert!(
            !session
                .targets_mut()
                .get_mut("h1")
                .unwrap()
                .is_locked()
                .await
                .unwrap(),
            "the lock acquired on h1 should be rolled back"
        );
        assert!(
            session
                .targets_mut()
                .get_mut("h3")
                .unwrap()
                .is_locked()
                .await
                .unwrap(),
            "a pre-existing unmarked lock should remain held"
        );
    }

    #[tokio::test]
    async fn lock_failure_rolls_back_other_selected_hosts_without_rebooting() {
        use crate::commands::testkit::session_with_targets;
        use mtui_hosts::{MockConnection, Target};
        use mtui_types::enums::TargetState;
        use mtui_types::hostlog::CommandLog;

        let (h1, conn1) = booting_host("h1");
        let conn2 = MockConnection::new("h2")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_exclusive_write_error(OP_LOCK_PATH);
        let h2 = Target::with_connection("h2", TargetState::Enabled, Box::new(conn2.clone()));
        let (mut session, _buf) = session_with_targets("SUSE:Maintenance:1:1", vec![h1, h2]);

        assert!(
            Reboot
                .call(&mut session, &matches(&Reboot, &[]))
                .await
                .is_err()
        );

        assert!(
            conn1.fired_commands().is_empty(),
            "h1 rebooted before all locks"
        );
        assert!(
            conn2.fired_commands().is_empty(),
            "h2 rebooted without a lock"
        );
        assert!(
            !session
                .targets_mut()
                .get_mut("h1")
                .unwrap()
                .is_locked()
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn failed_reboot_releases_operation_lock() {
        use crate::commands::testkit::session_with_targets;
        use mtui_hosts::{MockConnection, Target};
        use mtui_types::enums::TargetState;
        use mtui_types::hostlog::CommandLog;

        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_response(
                "cat /proc/sys/kernel/random/boot_id",
                CommandLog::new(
                    "cat /proc/sys/kernel/random/boot_id",
                    "boot-fixed\n",
                    "",
                    0,
                    0,
                ),
            );
        let target = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        let (mut session, _buf) = session_with_targets("SUSE:Maintenance:1:1", vec![target]);

        assert!(
            Reboot
                .call(&mut session, &matches(&Reboot, &[]))
                .await
                .is_err()
        );

        assert!(
            !session
                .targets_mut()
                .get_mut("h1")
                .unwrap()
                .is_locked()
                .await
                .unwrap(),
            "failed reboot must release its operation lock"
        );
    }

    #[tokio::test]
    async fn failed_reconnect_temporary_lock_is_released_on_the_next_reboot() {
        use crate::commands::testkit::session_with_targets;
        use mtui_hosts::{MockConnection, Target};
        use mtui_types::enums::TargetState;
        use mtui_types::hostlog::CommandLog;

        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_changing_boot_id()
            .failing_reconnect()
            .failing_first_sftp_removes(1);
        let target = Target::with_connection("h1", TargetState::Enabled, Box::new(conn.clone()));
        let (mut session, _buf) = session_with_targets("SUSE:Maintenance:1:1", vec![target]);

        assert!(
            Reboot
                .call(&mut session, &matches(&Reboot, &[]))
                .await
                .is_err()
        );
        assert!(conn.file_contents(OP_LOCK_PATH).is_some());
        assert!(
            session
                .targets_mut()
                .get_mut("h1")
                .unwrap()
                .holds_unmarked_operation_lock(),
            "failed first cleanup must retain the temporary local hold"
        );

        assert!(
            Reboot
                .call(&mut session, &matches(&Reboot, &[]))
                .await
                .is_err()
        );
        assert!(conn.file_contents(OP_LOCK_PATH).is_none());
        assert!(
            !session
                .targets_mut()
                .get_mut("h1")
                .unwrap()
                .holds_operation_lock(),
            "a retained temporary hold must be cleaned on the next reboot"
        );
    }

    #[tokio::test]
    async fn reboot_preserves_an_existing_comment_marked_operation_lock() {
        use crate::commands::testkit::session_with_targets;
        use mtui_hosts::{MockConnection, Target};
        use mtui_types::enums::TargetState;
        use mtui_types::hostlog::CommandLog;

        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_changing_boot_id()
            .with_fire_and_forget_wipe(OP_LOCK_PATH);
        let mut target =
            Target::with_connection("h1", TargetState::Enabled, Box::new(conn.clone()));
        target.lock("operator hold").await.unwrap();
        let (mut session, _buf) = session_with_targets("SUSE:Maintenance:1:1", vec![target]);

        Reboot
            .call(&mut session, &matches(&Reboot, &[]))
            .await
            .unwrap();

        assert!(
            session
                .targets_mut()
                .get_mut("h1")
                .unwrap()
                .is_locked()
                .await
                .unwrap()
        );
        assert!(
            String::from_utf8(conn.file_contents(OP_LOCK_PATH).unwrap())
                .unwrap()
                .contains("operator hold")
        );
    }

    #[tokio::test]
    async fn reboot_restores_comment_marked_hold_when_remote_lock_file_was_missing() {
        use crate::commands::testkit::session_with_targets;

        use mtui_hosts::{Connection, MockConnection, Target};
        use mtui_types::enums::TargetState;
        use mtui_types::hostlog::CommandLog;

        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_changing_boot_id();
        let mut target =
            Target::with_connection("h1", TargetState::Enabled, Box::new(conn.clone()));
        target.lock("operator hold").await.unwrap();
        let mut handle = conn.clone();
        handle
            .sftp_remove(std::path::Path::new(OP_LOCK_PATH))
            .await
            .expect("remove remote lock before reboot");
        let (mut session, _buf) = session_with_targets("SUSE:Maintenance:1:1", vec![target]);

        Reboot
            .call(&mut session, &matches(&Reboot, &[]))
            .await
            .unwrap();

        assert!(
            session
                .targets_mut()
                .get_mut("h1")
                .unwrap()
                .is_locked()
                .await
                .unwrap()
        );
        assert!(
            String::from_utf8(conn.file_contents(OP_LOCK_PATH).unwrap())
                .unwrap()
                .contains("operator hold")
        );
    }

    #[tokio::test]
    async fn reboot_restores_comment_reservation_after_lock_write_error_left_no_hold() {
        use crate::commands::testkit::session_with_targets;
        use mtui_hosts::{MockConnection, Target};
        use mtui_types::enums::TargetState;
        use mtui_types::hostlog::CommandLog;

        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_changing_boot_id()
            .with_fire_and_forget_wipe(OP_LOCK_PATH);
        let creating = conn
            .clone()
            .with_exclusive_write_unanswered(OP_LOCK_PATH)
            .with_open_error_after_create(OP_LOCK_PATH);
        let mut earlier = Target::with_connection("h1", TargetState::Enabled, Box::new(creating));
        earlier
            .lock("operator hold")
            .await
            .expect_err("the lock request's reply and recovery read fail");
        assert!(
            !earlier.holds_operation_lock(),
            "the failed lock call left no local hold"
        );
        assert!(
            String::from_utf8(conn.file_contents(OP_LOCK_PATH).unwrap())
                .unwrap()
                .contains("operator hold"),
            "the reservation write reached the host"
        );

        let mut target =
            Target::with_connection("h1", TargetState::Enabled, Box::new(conn.clone()));
        target.inherit_unwritten(&mut earlier);
        assert!(
            !target.holds_operation_lock(),
            "transferring the landed write must not invent a local hold"
        );

        let (mut session, _buf) = session_with_targets("SUSE:Maintenance:1:1", vec![target]);
        Reboot
            .call(&mut session, &matches(&Reboot, &[]))
            .await
            .expect("the landed reservation is recognized and rebooted safely");

        assert_eq!(conn.fired_commands(), ["reboot"]);
        let target = session.targets_mut().get_mut("h1").unwrap();
        assert!(target.holds_operation_lock());
        let lock_line = String::from_utf8(conn.file_contents(OP_LOCK_PATH).unwrap())
            .expect("reboot restored a UTF-8 lock line");
        assert_eq!(
            lock_line.splitn(4, ':').nth(3),
            Some("operator hold"),
            "reboot restored the existing reservation"
        );
    }

    #[tokio::test]
    async fn reboot_releases_an_existing_unmarked_operation_lock_after_wipe() {
        use crate::commands::testkit::session_with_targets;
        use mtui_hosts::{MockConnection, Target};
        use mtui_types::enums::TargetState;
        use mtui_types::hostlog::CommandLog;

        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_changing_boot_id()
            .with_fire_and_forget_wipe(OP_LOCK_PATH);
        let mut target =
            Target::with_connection("h1", TargetState::Enabled, Box::new(conn.clone()));
        target.lock("").await.unwrap();
        let (mut session, _buf) = session_with_targets("SUSE:Maintenance:1:1", vec![target]);

        Reboot
            .call(&mut session, &matches(&Reboot, &[]))
            .await
            .unwrap();

        assert!(
            !session
                .targets_mut()
                .get_mut("h1")
                .unwrap()
                .holds_operation_lock(),
            "temporary unmarked operation lock must be released after reconnect"
        );
        assert!(conn.file_contents(OP_LOCK_PATH).is_none());
    }

    #[tokio::test]
    async fn reboot_reapplies_the_report_lock_comment_to_an_initially_unlocked_host() {
        use crate::commands::testkit::session_with_targets;

        let (target, conn) = booting_host("h1");
        let (mut session, _buf) = session_with_targets("SUSE:Maintenance:1:1", vec![target]);
        session.metadata_mut().base_mut().lock_comment = "PI testing".to_owned();

        Reboot
            .call(&mut session, &matches(&Reboot, &[]))
            .await
            .unwrap();

        assert!(
            session
                .targets_mut()
                .get_mut("h1")
                .unwrap()
                .is_locked()
                .await
                .unwrap()
        );
        assert!(
            String::from_utf8(conn.file_contents(OP_LOCK_PATH).unwrap())
                .unwrap()
                .contains("PI testing")
        );
    }

    #[tokio::test]
    async fn lost_hold_is_printed_on_the_display() {
        // A reservation lost in the reboot gap must reach the display (and so
        // an MCP caller), not only the server log — while the reboot outcome
        // itself stays a success.
        use mtui_hosts::{MockConnection, TARGET_LOCK_PATH, Target};
        use mtui_types::enums::TargetState;
        use mtui_types::hostlog::CommandLog;

        use crate::commands::testkit::session_with_targets;

        let mock = MockConnection::new("h1")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_changing_boot_id()
            .with_fire_and_forget_plant(TARGET_LOCK_PATH, b"1700000000:alice:4242:busy".to_vec());
        let mut target = Target::with_connection("h1", TargetState::Enabled, Box::new(mock));
        target.lock("operator hold").await.expect("setup lock held");
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", vec![target]);

        let args = matches(&Reboot, &[]);
        Reboot.call(&mut session, &args).await.unwrap();

        assert_eq!(
            buf.contents(),
            "h1: rebooted & reconnected\n\
             h1: reboot cleared the operation lock (operator hold); h1 is locked by alice (busy).\n"
        );
    }

    #[tokio::test]
    async fn a_testing_lock_that_is_not_re_applied_is_named() {
        use mtui_hosts::{HostsGroup, MockConnection, TARGET_LOCK_PATH, Target};
        use mtui_types::enums::TargetState;
        use mtui_types::hostlog::CommandLog;

        let conn = MockConnection::new("h1")
            .with_default(CommandLog::new("", "", "", 0, 0))
            .with_changing_boot_id()
            .with_exclusive_write_error(TARGET_LOCK_PATH);
        let target = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
        let mut targets = HostsGroup::new(vec![target], false);
        let selected = std::collections::BTreeSet::from(["h1".to_owned()]);
        let report = targets
            .reboot_selected_with_temporary_locks(
                "reboot",
                "testing of SUSE:PI:1.2:5",
                &selected,
                &selected,
            )
            .await;

        assert!(report.outcomes["h1"].is_ok());
        assert_eq!(
            report
                .lost_holds
                .iter()
                .map(|loss| loss.describe())
                .collect::<Vec<_>>(),
            [
                "h1: re-take of the operation lock (testing of SUSE:PI:1.2:5) failed; sftp error on \
                 h1: scripted exclusive-create failure: /var/lock/mtui.lock; the host may be \
                 unlocked"
            ]
        );
    }

    #[test]
    fn complete_offers_target_and_hosts() {
        let (session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let out = Reboot.complete(&session, "", "reboot ");
        assert!(
            out.contains(&"-t".to_owned()) && out.contains(&"h1".to_owned()),
            "{out:?}"
        );
    }

    #[test]
    fn name_and_fanout_scope() {
        assert_eq!(Reboot.name(), "reboot");
        assert_eq!(Reboot.scope(), Scope::Explicit);
    }

    #[tokio::test]
    async fn reboots_connected_hosts() {
        let (mut session, buf) =
            session_with_reboot_outcomes("SUSE:Maintenance:1:1", &[("h1", true), ("h2", true)]);
        let args = matches(&Reboot, &[]);
        Reboot.call(&mut session, &args).await.unwrap();
        // Reboot mutates in place and drops no host.
        assert_eq!(session.targets().names(), vec!["h1", "h2"]);
        let out = buf.contents();
        assert!(out.contains("rebooted & reconnected on h1, h2"), "{out}");
        assert!(!out.contains("FAILED"), "{out}");
    }

    #[tokio::test]
    async fn target_selection_reboots_only_named_host() {
        // Both hosts would reboot cleanly if the whole group were rebooted, so
        // the absence of any h2 line proves `-t h1` skipped it.
        let (mut session, buf) =
            session_with_reboot_outcomes("SUSE:Maintenance:1:1", &[("h1", true), ("h2", true)]);
        let args = matches(&Reboot, &["-t", "h1"]);
        Reboot.call(&mut session, &args).await.unwrap();
        assert_eq!(session.targets().names(), vec!["h1", "h2"]);
        let out = buf.contents();
        assert!(out.contains("h1: rebooted & reconnected"), "{out}");
        assert!(
            !out.contains("h2"),
            "h2 was not selected and must be untouched: {out}"
        );
    }

    #[tokio::test]
    async fn a_disabled_host_is_rebooted_named_or_not() {
        use mtui_hosts::{MockConnection, Target};
        use mtui_types::enums::TargetState;
        use mtui_types::hostlog::CommandLog;

        use crate::commands::testkit::session_with_targets;

        for argv in [&[][..], &["-t", "h1"]] {
            let conn = MockConnection::new("h1")
                .with_default(CommandLog::new("", "", "", 0, 0))
                .with_changing_boot_id();
            let target =
                Target::with_connection("h1", TargetState::Disabled, Box::new(conn.clone()));
            let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", vec![target]);
            Reboot
                .call(&mut session, &matches(&Reboot, argv))
                .await
                .unwrap();
            assert_eq!(conn.fired_commands(), ["reboot"]);
            assert_eq!(buf.contents(), "h1: rebooted & reconnected\n");
        }
    }

    #[tokio::test]
    async fn one_host_never_rebooted_errors_and_reports_both() {
        // h2's boot id is unchanged → recorded failure; h1 rebooted cleanly.
        let (mut session, buf) =
            session_with_reboot_outcomes("SUSE:Maintenance:1:1", &[("h1", true), ("h2", false)]);
        let args = matches(&Reboot, &[]);
        let err = Reboot.call(&mut session, &args).await.unwrap_err();
        match err {
            CommandError::Other(msg) => {
                assert!(msg.contains("h2"), "{msg}");
                assert!(!msg.contains("h1"), "only h2 failed: {msg}");
            }
            other => panic!("expected Other, got {other:?}"),
        }
        let out = buf.contents();
        assert!(out.contains("h1: rebooted & reconnected"), "{out}");
        assert!(out.contains("h2: FAILED"), "{out}");
    }

    #[tokio::test]
    async fn no_hosts_is_no_refhosts_defined() {
        let (mut session, _buf) = empty_session();
        let args = matches(&Reboot, &[]);
        let err = Reboot.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::NoRefhostsDefined));
    }

    #[tokio::test]
    async fn two_successes_and_a_failure_combine_successes() {
        let (mut session, buf) = session_with_reboot_outcomes(
            "SUSE:Maintenance:1:1",
            &[("h1", true), ("h2", true), ("h3", false)],
        );
        let args = matches(&Reboot, &[]);
        let err = Reboot.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(m) if m.contains("h3")));
        let out = buf.contents();
        assert!(out.contains("rebooted & reconnected on h1, h2"), "{out}");
        assert!(out.contains("h3: FAILED"), "{out}");
        for host in ["h1", "h2", "h3"] {
            assert!(
                !session
                    .targets_mut()
                    .get_mut(host)
                    .unwrap()
                    .is_locked()
                    .await
                    .unwrap(),
                "{host}: operation lock remained after a partial reboot failure"
            );
        }
    }

    #[tokio::test]
    async fn all_fail_prints_only_failures() {
        let (mut session, buf) =
            session_with_reboot_outcomes("SUSE:Maintenance:1:1", &[("h1", false), ("h2", false)]);
        let args = matches(&Reboot, &[]);
        let err = Reboot.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(m) if m.contains("h1") && m.contains("h2")));
        let out = buf.contents();
        assert!(!out.contains("rebooted & reconnected"), "{out}");
        assert!(out.contains("h1: FAILED"), "{out}");
        assert!(out.contains("h2: FAILED"), "{out}");
    }

    #[tokio::test]
    async fn unknown_named_host_is_not_connected() {
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(&Reboot, &["-t", "ghost"]);
        let err = Reboot.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::HostNotConnected(h) if h == "ghost"));
    }
}
