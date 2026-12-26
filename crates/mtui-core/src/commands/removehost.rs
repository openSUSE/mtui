//! The `remove_host` command.

use std::collections::BTreeMap;

use async_trait::async_trait;
use clap::{Arg, ArgAction, ArgMatches};

use super::support::{
    Removal, add_hosts_arg, host_completion, host_op_budget, leftover_notices,
    package_diff_notices, select_hosts, update_left_guard,
};
use crate::command::{Command, Scope};
use crate::error::{CommandError, CommandResult};
use crate::session::Session;

/// Disconnects from a host and removes it from the list.
///
/// The selected hosts move into their own group and are
/// [`close`](mtui_hosts::HostsGroup::close)d there (dropping the remote
/// operation and pool-claim lock files) concurrently, under one shared
/// [`HOST_CLOSE_TIMEOUT`](crate::session::HOST_CLOSE_TIMEOUT) budget for the
/// whole call. Each in-process arbiter claim is then released via
/// [`TestReport::release_pool_claim`](mtui_testreport::TestReport::release_pool_claim),
/// *outside* the budget so an abandoned teardown never skips it — otherwise a
/// scarce pool host stays busy in the process-global
/// [`HostArbiter`](mtui_hosts::HostArbiter) for the life of an MCP session. Only
/// hosts the budget cut short are named. With no `-t` every host is removed.
///
/// Unless `--force` is passed, the whole call is refused, before anything is
/// torn down, while an update this session applied, or packages its `prepare`
/// ran for, are not rolled back on a selected host. The reply warns about
/// anything this session left on a removed host (see
/// [`HostLeftovers`](mtui_hosts::HostLeftovers)), and about each enabled host
/// whose packages changed since connect or could not be compared; that
/// comparison is written to the host's log first, as `package_diff` does.
pub struct RemoveHost;

#[async_trait]
impl Command for RemoveHost {
    fn name(&self) -> &'static str {
        "remove_host"
    }

    fn about(&self) -> Option<&'static str> {
        Some("Disconnects from a host and removes it from the list.")
    }

    fn scope(&self) -> Scope {
        Scope::Explicit
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        add_hosts_arg(cmd).arg(
            Arg::new("force")
                .long("force")
                .action(ArgAction::SetTrue)
                .help(
                    "remove a host even though an update this session applied, or packages its \
                     prepare ran for, were not rolled back on it",
                ),
        )
    }

    fn complete(&self, session: &Session, text: &str, _line: &str) -> Vec<String> {
        host_completion(session, text)
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        // enabled=false: remove disabled hosts too.
        let hosts = select_hosts(session.targets_mut(), args, false)?;
        let mut leftovers = session.targets().leftovers();
        leftovers.retain(|h, _| hosts.contains(h));
        update_left_guard(session, &leftovers, Removal::Hosts, args.get_flag("force"))?;
        // Dropping a target alone never runs `close`, so the doomed hosts need
        // their own group to be torn down in — concurrently. The `Err` is
        // unreachable, `select_hosts` having validated membership already.
        let mut split = session
            .split_targets(Some(&hosts), false)
            .map_err(|e| CommandError::Other(e.to_string()))?;
        let (session, doomed) = split.parts();

        // Best-effort: the target is being dropped anyway, so the budget only
        // bounds how long a dead peer can hold the session.
        let budget = host_op_budget();
        // Before the close, so the entry lands in the log retained below.
        let diffs = doomed.package_diff_since_connect(budget).await;
        // Caller-owned, so hosts that finished before the budget expired are
        // still attributed once the fan-out future is dropped.
        let collected = std::sync::Mutex::new(BTreeMap::new());
        let timed_out = tokio::time::timeout(budget, doomed.close_collecting(None, &collected))
            .await
            .is_err();
        let outcomes = collected.into_inner().unwrap();
        for (host, outcome) in &outcomes {
            if let Err(e) = outcome {
                tracing::warn!("failed to disconnect from {host}: {e}");
            }
        }
        // Only the cut-short hosts; blaming the whole call would name hosts
        // whose close already completed.
        if timed_out {
            let secs = budget.as_secs();
            for host in hosts.iter().filter(|h| !outcomes.contains_key(*h)) {
                session.display.println(&format!(
                    "still disconnecting from {host} after {secs} seconds; abandoning"
                ));
            }
        }
        // Keep the verbatim protocol before the targets drop: `show_log`
        // answers removed hosts from here until `unload`. Nothing is loaded
        // in the null-report group, so there is no lifecycle to end the
        // retention — skip it there rather than leaking entries no `unload`
        // can ever drop.
        if let Some(rrid) = session.templates.active_rrid() {
            session.unsaved_group_logs(rrid, doomed).write().await;
            session.retain_detached_logs(rrid, doomed);
        }
        let mut notices = leftover_notices(&doomed.leftovers());
        notices.extend(package_diff_notices(&diffs));

        // Outside the budget: an in-process claim must be released even when the
        // remote teardown was abandoned. Also prunes slot candidates.
        for name in &hosts {
            doomed.remove(name);
            session.metadata_mut().release_pool_claim(name);
        }
        session
            .display
            .println(&format!("Removed {}", hosts.join(", ")));
        for line in &notices {
            session.display.println(line);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use mtui_hosts::{MockConnection, Target};
    use mtui_types::enums::TargetState;

    use super::*;
    use crate::commands::testkit;
    use crate::commands::testkit::{
        matches, session_host_no_template, session_with_hosts, session_with_targets,
    };

    /// A target on a mock that stays *locally* active — the shape of a peer that
    /// vanished without closing its SSH link.
    fn target_with(host: &str, conn: MockConnection) -> Target {
        Target::with_connection(host, TargetState::Enabled, Box::new(conn))
    }

    const LOCK_LEFT_LINK_DOWN: &str = "warning: h1: operation lock not released (link down); \
        unless the host reboots, it stays until it is older than [lock] stale_age or someone \
        runs `unlock -t h1 -f` once the host is attached (`add_host -t h1` with \
        no update loaded)";

    /// A target over `conn` that took the operation lock.
    async fn locked(host: &str, conn: MockConnection) -> Target {
        let mut t = target_with(host, conn);
        t.lock("").await.expect("operation lock taken");
        assert!(t.holds_operation_lock(), "fixture must hold the lock");
        t
    }

    async fn remove_all(session: &mut Session) {
        let args = matches(&RemoveHost, &[]);
        RemoveHost.call(session, &args).await.unwrap();
    }

    /// An abort drops the call's future wherever it is parked.
    #[tokio::test(start_paused = true)]
    async fn an_aborted_removal_keeps_every_host() {
        let hung = MockConnection::new("h1").with_close_delay(Duration::from_secs(3600));
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![
                target_with("h1", hung),
                target_with("h2", MockConnection::new("h2")),
            ],
        );
        let args = matches(&RemoveHost, &["-t", "h1"]);
        let call = RemoveHost.call(&mut session, &args);
        assert!(
            tokio::time::timeout(Duration::from_millis(1), call)
                .await
                .is_err(),
            "the call must still run when it is dropped"
        );
        assert_eq!(buf.contents(), "", "nothing was removed");
        assert_eq!(session.targets().names(), vec!["h1", "h2"]);

        RemoveHost.call(&mut session, &args).await.unwrap();
        assert_eq!(session.targets().names(), vec!["h2"]);
    }

    #[tokio::test]
    async fn names_a_lock_left_because_the_link_was_down() {
        let t = locked("h1", MockConnection::new("h1").inactive()).await;
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", vec![t]);
        remove_all(&mut session).await;
        let out = buf.contents();
        assert!(out.contains("Removed h1"), "{out}");
        assert!(out.contains(LOCK_LEFT_LINK_DOWN), "{out}");
    }

    #[tokio::test]
    async fn names_a_lock_and_claim_whose_release_failed() {
        let mut t = locked("h1", MockConnection::new("h1").failing_sftp_remove()).await;
        t.set_rrid("SUSE:Maintenance:1:1");
        assert!(
            t.pool_claim("mtui pool SUSE:Maintenance:1:1")
                .await
                .expect("claim written"),
            "fixture must hold the pool claim"
        );
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", vec![t]);
        remove_all(&mut session).await;
        let out = buf.contents();
        assert!(
            out.contains(
                "warning: h1: operation lock not released (release failed); unless the host \
                 reboots, it stays until it is older than [lock] stale_age or someone runs \
                 `unlock -t h1 -f` once the host is attached (`add_host -t h1` with \
                 no update loaded)"
            ),
            "{out}"
        );
        assert!(
            out.contains(
                "warning: h1: pool claim not released (release failed); unless the host \
                 reboots, it stays until it is older than [lock] pool_stale_age or someone runs \
                 `unlock -t h1 -p -f` once the host is attached (`add_host -t h1` with \
                 no update loaded)"
            ),
            "{out}"
        );
    }

    /// The host is named as `-t` takes it, port included.
    const NAME: &str = "h1:2222";
    const RRID: &str = "SUSE:Maintenance:1:1";

    /// The removal of `NAME`, whose release fails, from a session on `RRID`:
    /// the host's connection for a later attach, and the warning.
    async fn left_on_removal(path: &str) -> (MockConnection, String) {
        let h1 = testkit::product_host("h1", "SLES", "15", "6", false);
        let mut left = target_with(NAME, h1.clone().failing_sftp_remove());
        left.set_rrid(RRID);
        if path == mtui_hosts::POOL_LOCK_PATH {
            assert!(left.pool_claim(&format!("mtui pool {RRID}")).await.unwrap());
        } else {
            left.lock("").await.unwrap();
        }
        let (mut session, buf) = session_with_targets(RRID, vec![left]);
        remove_all(&mut session).await;
        assert!(
            h1.file_contents(path).is_some(),
            "fixture must leave {path}"
        );
        let out = buf.contents();
        let warning = out.lines().find(|l| l.contains("not released"));
        (h1, warning.expect("a warning").to_owned())
    }

    /// A session on `rrid` that attaches `NAME` over `h1`.
    fn session_reaching(rrid: Option<&str>, h1: &MockConnection) -> Session {
        let mut session = match rrid {
            Some(rrid) => {
                let (mut session, _) = session_with_targets(rrid, Vec::new());
                let base = session.metadata_mut().base_mut();
                base.arbiter = Some(Box::leak(Box::new(mtui_hosts::HostArbiter::new())));
                base.owner = Some(("reg".to_owned(), rrid.to_owned()));
                session
            }
            None => testkit::empty_session().0,
        };
        session.config.refhosts_resolvers = "path".to_owned();
        session.config.refhosts_path = "/nonexistent/refhosts.yml".into();
        session.inject_mock_connection(NAME, h1.clone());
        session
    }

    /// Runs `command` as a user would type it.
    async fn typed(session: &mut Session, command: &str) -> Result<(), String> {
        let registry = crate::register_all();
        match crate::dispatch_line(&registry, session, command).await {
            Ok(_) => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }

    #[tokio::test]
    async fn the_advice_over_a_left_lock_works_as_written_and_spares_another_host() {
        use mtui_hosts::{POOL_LOCK_PATH, TARGET_LOCK_PATH};

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let theirs = format!("{now}:alice:4242:mtui pool SUSE:Maintenance:9:9").into_bytes();
        for (path, on_forced_exit) in [(TARGET_LOCK_PATH, "--force"), (POOL_LOCK_PATH, "--pool")] {
            for (is_repl, as_warned) in [(true, true), (false, true), (true, false)] {
                let (h1, warning) = left_on_removal(path).await;
                assert!(warning.contains("with no update loaded"), "{warning}");
                let command = |name: &str| {
                    warning
                        .split('`')
                        .find(|c| c.starts_with(name))
                        .unwrap_or_else(|| panic!("no {name} in {warning}"))
                        .to_owned()
                };
                let unlock = if as_warned {
                    command("unlock")
                } else {
                    format!("unlock -t {NAME} {on_forced_exit}")
                };
                let mut session = session_reaching(None, &h1);
                session.is_repl = is_repl;
                let h2 = MockConnection::new("h2").with_file(path, theirs.clone());
                session.targets_mut().add(target_with("h2", h2.clone()));

                let detached = typed(&mut session, &unlock).await.unwrap_err();
                assert!(detached.contains("not connected"), "{detached}");
                typed(&mut session, &command("add_host")).await.unwrap();
                assert!(
                    h1.file_contents(path).is_some(),
                    "the attach alone does not clear {path}"
                );
                typed(&mut session, &unlock).await.unwrap();

                assert_eq!(h1.file_contents(path), None, "`{unlock}`");
                assert_eq!(
                    h2.file_contents(path).as_ref(),
                    Some(&theirs),
                    "`{unlock}` removed another tester's {path} on h2"
                );
            }
        }
    }

    /// Why the advice says "with no update loaded".
    #[tokio::test]
    async fn an_attach_with_the_same_update_makes_the_left_lock_a_live_one() {
        use mtui_hosts::{POOL_LOCK_PATH, TARGET_LOCK_PATH};

        for (path, flags) in [(TARGET_LOCK_PATH, "-f"), (POOL_LOCK_PATH, "-p -f")] {
            for forced in [false, true] {
                let (h1, _) = left_on_removal(path).await;
                let mut session = session_reaching(Some(RRID), &h1);
                if path == TARGET_LOCK_PATH {
                    // As a Product Increment sets it.
                    session.metadata_mut().base_mut().lock_comment = format!("testing of {RRID}");
                }
                typed(&mut session, &format!("add_host -t {NAME}"))
                    .await
                    .unwrap();
                let held = |s: &Session| {
                    let left = s.targets().leftovers().remove(NAME).unwrap_or_default();
                    match path {
                        TARGET_LOCK_PATH => left.operation_lock.is_some(),
                        _ => left.pool_claim.is_some(),
                    }
                };
                assert!(held(&session), "the attach takes {path} over");
                if forced {
                    typed(&mut session, &format!("unlock -t {NAME} {flags}"))
                        .await
                        .unwrap();
                    assert!(!held(&session), "still attached, without {path}");
                } else {
                    remove_all(&mut session).await;
                }
                assert_eq!(h1.file_contents(path), None, "{path}, forced: {forced}");
            }
        }
    }

    #[tokio::test]
    async fn a_left_claim_refuses_the_host_under_another_update() {
        let (h1, _) = left_on_removal(mtui_hosts::POOL_LOCK_PATH).await;
        let mut session = session_reaching(Some("SUSE:Maintenance:2:1"), &h1);
        let refused = typed(&mut session, &format!("add_host -t {NAME}"))
            .await
            .unwrap_err();
        assert!(refused.contains(RRID), "{refused}");
    }

    /// The release wedges past the budget, so the close never finishes it.
    #[tokio::test]
    async fn names_a_lock_left_because_the_teardown_was_abandoned() {
        let gate = Arc::new(tokio::sync::Notify::new());
        let conn = MockConnection::new("h1").with_blocking_sftp_remove(Arc::clone(&gate));
        let t = locked("h1", conn).await;
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", vec![t]);
        testkit::with_shrunk_budget(50, remove_all(&mut session)).await;
        let out = buf.contents();
        assert!(
            out.contains(
                "warning: h1: operation lock not released (teardown abandoned); unless the \
                 host reboots, it stays until it is older than [lock] stale_age or someone runs \
                 `unlock -t h1 -f` once the host is attached (`add_host -t h1` with \
                 no update loaded)"
            ),
            "{out}"
        );
        gate.notify_waiters();
    }

    /// Another owner's lock is not ours to force, so no `unlock -f` advice.
    #[tokio::test]
    async fn a_lock_taken_over_by_another_owner_is_left_to_it() {
        use mtui_hosts::TARGET_LOCK_PATH;

        let conn = MockConnection::new("h1");
        let t = locked("h1", conn.clone()).await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let _ = conn.with_file(TARGET_LOCK_PATH, format!("{now}:otheruser:99").into_bytes());
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", vec![t]);
        remove_all(&mut session).await;
        let out = buf.contents();
        assert!(
            out.contains(
                "warning: h1: operation lock now belongs to another owner, so the close did not \
                 release it"
            ),
            "{out}"
        );
        assert!(!out.contains("unlock -f"), "{out}");
    }

    /// The claim's own release outcome, not the operation lock's, decides the line.
    #[tokio::test]
    async fn names_a_claim_taken_over_by_another_template() {
        use mtui_hosts::POOL_LOCK_PATH;

        let conn = MockConnection::new("h1");
        let mut t = target_with("h1", conn.clone());
        t.set_rrid("SUSE:Maintenance:1:1");
        assert!(
            t.pool_claim("mtui pool SUSE:Maintenance:1:1")
                .await
                .expect("claim written"),
            "fixture must hold the pool claim"
        );
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let _ = conn.with_file(
            POOL_LOCK_PATH,
            format!("{now}:otheruser:99:mtui pool SUSE:Maintenance:2:2").into_bytes(),
        );
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", vec![t]);
        remove_all(&mut session).await;
        let out = buf.contents();
        assert!(
            out.contains(
                "warning: h1: pool claim now belongs to another owner, so the close did not \
                 release it"
            ),
            "{out}"
        );
        assert!(!out.contains("unlock -f"), "{out}");
    }

    /// The lock is held right up to the close, so a notice built from the
    /// pre-close record would name it here.
    #[tokio::test]
    async fn a_clean_close_prints_no_notice() {
        let t = locked("h1", MockConnection::new("h1")).await;
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", vec![t]);
        remove_all(&mut session).await;
        assert_eq!(buf.contents().trim_end(), "Removed h1");
    }

    const REPOS_LEFT: &str = "warning: h1: the test update repositories are still configured; \
        with the update loaded, reconnect the host and run `set_repo --remove`";

    async fn set_repo(session: &mut Session, flag: &str) {
        use crate::commands::setrepo::SetRepo;
        let args = matches(&SetRepo, &[flag]);
        SetRepo.call(session, &args).await.unwrap();
    }

    #[tokio::test]
    async fn names_repositories_left_added() {
        let (mut session, buf) = testkit::session_with_targets_and_set_repo(
            "SUSE:Maintenance:1:1",
            vec![target_with("h1", MockConnection::new("h1"))],
        );
        set_repo(&mut session, "-A").await;
        remove_all(&mut session).await;
        assert!(buf.contents().contains(REPOS_LEFT), "{}", buf.contents());
    }

    #[tokio::test]
    async fn repositories_added_then_removed_print_no_notice() {
        let (mut session, buf) = testkit::session_with_targets_and_set_repo(
            "SUSE:Maintenance:1:1",
            vec![target_with("h1", MockConnection::new("h1"))],
        );
        set_repo(&mut session, "-A").await;
        set_repo(&mut session, "-R").await;
        remove_all(&mut session).await;
        assert!(!buf.contents().contains("warning:"), "{}", buf.contents());
    }

    #[tokio::test]
    async fn names_packages_left_installed_and_strips_escapes() {
        let mut t = target_with("h1", MockConnection::new("h1"));
        t.note_installed(&["pkg-a".to_owned(), "pkg-\u{1b}[31mb".to_owned()]);
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", vec![t]);
        remove_all(&mut session).await;
        assert!(
            buf.contents().contains(
                "warning: h1: `install` ran for pkg-a, pkg-b and no later `uninstall` removed \
                 them (some may have been installed before)"
            ),
            "{:?}",
            buf.contents()
        );
    }

    fn applied(host: &str, conn: MockConnection) -> Target {
        let mut t = target_with(host, conn);
        t.note_update_applied(
            Some("SUSE:Maintenance:1:1"),
            &["pkg-a".to_owned()],
            mtui_hosts::Applied::Confirmed,
        );
        t
    }

    const APPLIED_LINE: &str = "h1: SUSE:Maintenance:1:1 applied (pkg-a) and not rolled back";

    fn refusal(hosts: &str) -> String {
        format!(
            "remove_host refused, nothing was removed: this session's update or `prepare` is \
             still on {hosts}; run `downgrade` there first (`uninstall` also settles packages \
             only `prepare` ran for), or pass --force (force=true over MCP) to remove anyway"
        )
    }

    #[tokio::test]
    async fn refuses_a_host_with_an_update_left_applied() {
        let probe = MockConnection::new("h1");
        let (mut session, buf) =
            session_with_targets("SUSE:Maintenance:1:1", vec![applied("h1", probe.clone())]);
        let args = matches(&RemoveHost, &[]);
        let err = RemoveHost.call(&mut session, &args).await.unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m) if *m == refusal("h1")),
            "{err:?}"
        );
        assert!(session.targets().contains("h1"));
        assert!(!probe.is_closed(), "nothing was torn down");
        assert_eq!(buf.contents().trim_end(), APPLIED_LINE);
    }

    #[tokio::test]
    async fn refuses_a_host_whose_prepare_was_not_undone() {
        let mut t = target_with("h1", MockConnection::new("h1"));
        t.note_prepared(&["pkg-a".to_owned()]);
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", vec![t]);
        let args = matches(&RemoveHost, &[]);
        let err = RemoveHost.call(&mut session, &args).await.unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m) if *m == refusal("h1")),
            "{err:?}"
        );
        assert!(session.targets().contains("h1"));
        assert_eq!(
            buf.contents().trim_end(),
            "h1: `prepare` ran for pkg-a and neither a `downgrade` nor an `uninstall` followed \
             (it may have been installed before)"
        );
    }

    #[tokio::test]
    async fn force_removes_and_still_warns() {
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![applied("h1", MockConnection::new("h1"))],
        );
        let args = matches(&RemoveHost, &["--force"]);
        RemoveHost.call(&mut session, &args).await.unwrap();
        assert!(!session.targets().contains("h1"));
        assert_eq!(
            buf.contents(),
            format!("Removed h1\nwarning: {APPLIED_LINE}\n")
        );
    }

    #[tokio::test]
    async fn one_unsettled_host_refuses_the_whole_call() {
        let p1 = MockConnection::new("h1");
        let p2 = MockConnection::new("h2");
        let (mut session, _buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![target_with("h1", p1.clone()), applied("h2", p2.clone())],
        );
        let args = matches(&RemoveHost, &[]);
        let err = RemoveHost.call(&mut session, &args).await.unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m) if *m == refusal("h2")),
            "{err:?}"
        );
        assert!(session.targets().contains("h1") && session.targets().contains("h2"));
        assert!(!p1.is_closed() && !p2.is_closed(), "nothing was torn down");
    }

    #[tokio::test]
    async fn a_named_clean_host_is_removed_beside_an_unsettled_one() {
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![
                applied("h1", MockConnection::new("h1")),
                target_with("h2", MockConnection::new("h2")),
            ],
        );
        let args = matches(&RemoveHost, &["-t", "h2"]);
        RemoveHost.call(&mut session, &args).await.unwrap();
        assert!(!session.targets().contains("h2"));
        assert!(session.targets().contains("h1"));
        assert_eq!(buf.contents().trim_end(), "Removed h2");
    }

    #[tokio::test]
    async fn refuses_a_disabled_host_with_an_update() {
        let mut t = Target::with_connection(
            "h1",
            TargetState::Disabled,
            Box::new(MockConnection::new("h1")),
        );
        t.note_update_applied(
            Some("SUSE:Maintenance:1:1"),
            &["pkg-a".to_owned()],
            mtui_hosts::Applied::Confirmed,
        );
        let (mut session, _buf) = session_with_targets("SUSE:Maintenance:1:1", vec![t]);
        let args = matches(&RemoveHost, &["-t", "h1"]);
        let err = RemoveHost.call(&mut session, &args).await.unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m) if *m == refusal("h1")),
            "{err:?}"
        );
        assert!(session.targets().contains("h1"));
    }

    #[tokio::test]
    async fn a_completed_downgrade_or_uninstall_lifts_the_refusal() {
        let mut down = applied("h1", MockConnection::new("h1"));
        down.note_prepared(&["pkg-b".to_owned()]);
        let mut gone = target_with("h2", MockConnection::new("h2"));
        gone.note_prepared(&["pkg-c".to_owned()]);
        assert!(down.leftovers().applied.is_some() && !gone.leftovers().prepared.is_empty());
        down.note_downgraded();
        gone.note_uninstalled(&["pkg-c".to_owned()]);
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", vec![down, gone]);
        remove_all(&mut session).await;
        assert!(session.targets().is_empty());
        assert_eq!(buf.contents().trim_end(), "Removed h1, h2");
    }

    #[tokio::test]
    async fn a_history_finding_never_refuses() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let row = format!("{now}:someone:update:SUSE:Maintenance:2:2:pkg-a\n");
        let mut t = target_with(
            "h1",
            MockConnection::new("h1")
                .with_default(mtui_types::hostlog::CommandLog::new("", &row, "", 0, 0)),
        );
        t.read_earlier_updates().await;
        assert!(
            !t.earlier_updates().is_empty(),
            "fixture must arm the check"
        );
        let (mut session, _buf) = session_with_targets("SUSE:Maintenance:1:1", vec![t]);
        remove_all(&mut session).await;
        assert!(session.targets().is_empty());
    }

    const A1: &str = "a 0:1-1 x86_64\n";
    const A2_C1: &str = "a 0:1-2 x86_64\nc 0:1-1 noarch\n";

    /// Catches a removal that skips the comparison (no warning, one listing) or
    /// runs it after the close (the listing follows the lock's release).
    #[tokio::test]
    async fn a_changed_host_is_diffed_into_its_log_and_named() {
        use mtui_hosts::{MockEvent, MockSftpOp, TARGET_LOCK_PATH};

        let (mut t, conn) = testkit::baselined("h1", A1, A2_C1).await;
        t.lock("").await.expect("operation lock taken");
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", vec![t]);
        remove_all(&mut session).await;
        assert_eq!(
            buf.contents(),
            "Removed h1\nwarning: h1: packages changed since mtui connected it: added 1, \
             removed 0, changed 1\n"
        );
        assert_eq!(testkit::listings(&conn), 2);
        let events = conn.events();
        let at = |hit: &dyn Fn(&MockEvent) -> bool| events.iter().rposition(hit);
        let listed = at(&|e| matches!(e, MockEvent::Command(c) if c.contains("rpm")));
        let released = at(
            &|e| matches!(e, MockEvent::Sftp(MockSftpOp::Remove(p)) if p.as_path() == std::path::Path::new(TARGET_LOCK_PATH)),
        );
        assert!(
            listed.zip(released).is_some_and(|(l, r)| l < r),
            "{events:?}"
        );
        let (_, log) = session
            .detached_window("SUSE:Maintenance:1:1", "h1", 0, usize::MAX)
            .expect("the log is retained");
        let entry = log.last().expect("an entry");
        assert_eq!(
            entry.command,
            mtui_hosts::target::package_set::PACKAGE_DIFF_COMMAND
        );
        assert_eq!(entry.exitcode, 0);
        assert!(entry.stdout.starts_with("added 1, removed 0, changed 1\n"));
    }

    /// Catches a warning printed whatever the diff holds.
    #[tokio::test]
    async fn an_unchanged_host_is_diffed_without_a_warning() {
        let (t, conn) = testkit::baselined("h1", A1, A1).await;
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", vec![t]);
        remove_all(&mut session).await;
        assert_eq!(buf.contents(), "Removed h1\n");
        assert_eq!(testkit::listings(&conn), 2);
        let (_, log) = session
            .detached_window("SUSE:Maintenance:1:1", "h1", 0, usize::MAX)
            .expect("the log is retained");
        assert_eq!(log.last().unwrap().stdout, "no package changes\n");
    }

    /// Catches a failed comparison that refuses the removal, or one that
    /// passes silently as an empty diff.
    #[tokio::test]
    async fn a_host_that_could_not_be_compared_is_named_and_removed() {
        let (no_baseline, _) = testkit::baselined("h1", "", A1).await;
        let (unread, _) = testkit::baselined("h2", A1, "a 0:1-1\n").await;
        let (mut session, buf) =
            session_with_targets("SUSE:Maintenance:1:1", vec![no_baseline, unread]);
        remove_all(&mut session).await;
        assert!(session.targets().is_empty());
        assert_eq!(
            buf.contents(),
            "Removed h1, h2\n\
             warning: h1: packages not compared with those at connect: no package baseline: \
             the listing named no package\n\
             warning: h2: packages not compared with those at connect: the current package \
             set was not read: the listing has an unreadable line \"a 0:1-1\"\n"
        );
    }

    /// Catches a comparison outside the budget, which would hold the call for
    /// the whole 10 s listing.
    #[tokio::test(start_paused = true)]
    async fn a_host_that_answers_past_the_budget_is_named_and_removed() {
        let slow = |c: MockConnection| c.with_run_delay(Duration::from_secs(10));
        let (t, _) = testkit::baselined_with("h1", A1, A2_C1, slow).await;
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", vec![t]);
        let start = tokio::time::Instant::now();
        testkit::with_shrunk_budget(50, remove_all(&mut session)).await;
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "{:?}",
            start.elapsed()
        );
        assert!(session.targets().is_empty());
        assert!(
            buf.contents().contains(
                "warning: h1: packages not compared with those at connect: no answer within \
                 the budget\n"
            ),
            "{}",
            buf.contents()
        );
    }

    /// Catches a comparison that reaches a disabled host.
    #[tokio::test]
    async fn a_disabled_host_is_removed_without_a_comparison() {
        let (mut t, conn) = testkit::baselined("h1", A1, A2_C1).await;
        t.set_state(TargetState::Disabled);
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", vec![t]);
        remove_all(&mut session).await;
        assert_eq!(buf.contents(), "Removed h1\n");
        assert_eq!(testkit::listings(&conn), 1);
    }

    #[test]
    fn force_flag_parses_long_only() {
        let cmd = RemoveHost.configure(clap::Command::new("remove_host").no_binary_name(true));
        let m = cmd.clone().try_get_matches_from(["--force"]).unwrap();
        assert!(m.get_flag("force"));
        assert!(
            !cmd.clone()
                .try_get_matches_from::<_, &str>([])
                .unwrap()
                .get_flag("force")
        );
        assert!(cmd.try_get_matches_from(["-f"]).is_err());
    }

    /// `remove_host` passes `enabled = false` to `split_targets` precisely so a
    /// disabled host is still torn down. Nothing else pins that argument: flipping
    /// it to `true` leaves the rest of the crate's suite green.
    #[tokio::test]
    async fn removes_a_disabled_host() {
        let targets = vec![
            target_with("h1", MockConnection::new("h1")),
            Target::with_connection(
                "h2",
                TargetState::Disabled,
                Box::new(MockConnection::new("h2")),
            ),
        ];
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", targets);
        let args = matches(&RemoveHost, &["-t", "h2"]);
        RemoveHost.call(&mut session, &args).await.unwrap();
        assert!(
            !session.targets().contains("h2"),
            "a disabled host must still be removed"
        );
        assert!(session.targets().contains("h1"), "the enabled host stays");
        assert!(buf.contents().contains("Removed h2"), "{}", buf.contents());
    }

    #[test]
    fn name_and_fanout_scope() {
        assert_eq!(RemoveHost.name(), "remove_host");
        assert_eq!(RemoveHost.scope(), Scope::Explicit);
    }

    #[tokio::test]
    async fn removes_named_host() {
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1", "h2"], "ok");
        let args = matches(&RemoveHost, &["-t", "h1"]);
        RemoveHost.call(&mut session, &args).await.unwrap();
        assert!(!session.targets().contains("h1"));
        assert!(session.targets().contains("h2"));
        // A success line reaches the display so the MCP result is never empty.
        assert!(
            buf.contents().contains("Removed h1"),
            "{:?}",
            buf.contents()
        );
    }

    #[tokio::test]
    async fn removes_all_when_no_target() {
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1", "h2"], "ok");
        let args = matches(&RemoveHost, &[]);
        RemoveHost.call(&mut session, &args).await.unwrap();
        assert!(session.targets().is_empty());
    }

    #[tokio::test]
    async fn unknown_host_errors() {
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(&RemoveHost, &["-t", "ghost"]);
        let err = RemoveHost.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(_)));
    }

    #[tokio::test]
    async fn removed_pool_host_is_reacquirable_in_process() {
        use mtui_hosts::{HostArbiter, Owner};

        // Leaked to the `&'static` the report field needs, without touching the
        // process-global singleton.
        let arbiter: &'static HostArbiter = Box::leak(Box::new(HostArbiter::new()));
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());

        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1", "h2"], "ok");
        {
            let base = session.metadata_mut().base_mut();
            base.arbiter = Some(arbiter);
            base.owner = Some(owner.clone());
            base.pool_claims.insert("h1".to_owned());
            base.slot_candidates
                .insert("slot0".to_owned(), vec!["h1".to_owned()]);
        }
        assert!(arbiter.try_acquire("h1", &owner));
        // A foreign owner cannot take it while we hold the claim.
        let other: Owner = ("reg".to_owned(), "SUSE:Maintenance:2:2".to_owned());
        assert!(!arbiter.try_acquire("h1", &other));

        let args = matches(&RemoveHost, &["-t", "h1"]);
        RemoveHost.call(&mut session, &args).await.unwrap();

        // A sibling session can re-acquire the freed pool host.
        assert!(!session.targets().contains("h1"));
        assert!(arbiter.try_acquire("h1", &other));
        assert!(!session.metadata().base().pool_claims.contains("h1"));
    }

    #[tokio::test]
    async fn remove_host_is_bounded_when_a_close_wedges() {
        // The healthy sibling must still really be torn down, which a bound that
        // skipped the work would break.
        let gate = Arc::new(tokio::sync::Notify::new());
        let good = MockConnection::new("good");
        let targets = vec![
            target_with("good", good.clone()),
            target_with(
                "dead",
                MockConnection::new("dead").with_blocking_close(Arc::clone(&gate)),
            ),
        ];
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", targets);

        let args = matches(&RemoveHost, &[]);
        testkit::with_shrunk_budget(50, async {
            tokio::time::timeout(Duration::from_secs(5), RemoveHost.call(&mut session, &args))
                .await
                .expect("remove_host must return despite the wedged host")
                .expect("remove_host ok")
        })
        .await;

        assert!(session.targets().is_empty());
        assert!(good.is_closed(), "the healthy host was really torn down");
        assert!(buf.contents().contains("Removed"), "{}", buf.contents());
        // `good`'s close really lands in the outcomes map inside the 50ms
        // budget, so warning for every host in the call fails here.
        assert!(
            buf.contents().contains("still disconnecting from dead"),
            "{}",
            buf.contents()
        );
        assert!(
            !buf.contents().contains("still disconnecting from good"),
            "{}",
            buf.contents()
        );

        gate.notify_waiters();
    }

    #[tokio::test(start_paused = true)]
    async fn remove_host_closes_hosts_concurrently() {
        // Three 10s teardowns under the production 45s budget: ~10s concurrent
        // against 30s serial. Virtual time, so the wall cost is nil, and the
        // budget override is task-local so no sibling test's can reach here.
        let slow = |h: &str| MockConnection::new(h).with_close_delay(Duration::from_secs(10));
        let (c1, c2, c3) = (slow("h1"), slow("h2"), slow("h3"));
        let targets = vec![
            target_with("h1", c1.clone()),
            target_with("h2", c2.clone()),
            target_with("h3", c3.clone()),
        ];
        let (mut session, _buf) = session_with_targets("SUSE:Maintenance:1:1", targets);

        let args = matches(&RemoveHost, &[]);
        let start = tokio::time::Instant::now();
        RemoveHost.call(&mut session, &args).await.unwrap();
        let elapsed = start.elapsed();

        assert!(
            elapsed < Duration::from_secs(20),
            "closes must overlap (serial would be 30s), took {elapsed:?}"
        );
        assert!(c1.is_closed() && c2.is_closed() && c3.is_closed());
        assert!(session.targets().is_empty());
    }

    #[tokio::test]
    async fn abandoned_close_still_releases_pool_claim() {
        use mtui_hosts::{HostArbiter, Owner};

        // The arbiter release is the one part of teardown that always works;
        // inside the budget, losing it strands a scarce pool host for the
        // session's life.
        let arbiter: &'static HostArbiter = Box::leak(Box::new(HostArbiter::new()));
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        let gate = Arc::new(tokio::sync::Notify::new());
        let (mut session, _buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![target_with(
                "dead",
                MockConnection::new("dead").with_blocking_close(Arc::clone(&gate)),
            )],
        );
        {
            let base = session.metadata_mut().base_mut();
            base.arbiter = Some(arbiter);
            base.owner = Some(owner.clone());
            base.pool_claims.insert("dead".to_owned());
        }
        assert!(arbiter.try_acquire("dead", &owner));
        let other: Owner = ("reg".to_owned(), "SUSE:Maintenance:2:2".to_owned());
        assert!(!arbiter.try_acquire("dead", &other));

        let args = matches(&RemoveHost, &[]);
        testkit::with_shrunk_budget(50, async {
            tokio::time::timeout(Duration::from_secs(5), RemoveHost.call(&mut session, &args))
                .await
                .expect("remove_host must return despite the wedged host")
                .expect("remove_host ok")
        })
        .await;

        assert!(
            arbiter.try_acquire("dead", &other),
            "the claim is released even though the remote teardown was abandoned"
        );
        assert!(!session.metadata().base().pool_claims.contains("dead"));

        gate.notify_waiters();
    }

    #[tokio::test]
    async fn close_error_is_warned_not_timed_out() {
        // An erroring close lands in the outcomes map with an `Err`, driving the
        // `Ok(outcomes)` arm's warn — distinct from the abandonment arm, which
        // never sees the host's outcome at all.
        testkit::log_capture::start();
        let (mut session, _buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![target_with(
                "flaky",
                MockConnection::new("flaky").with_failing_close(),
            )],
        );

        let args = matches(&RemoveHost, &[]);
        RemoveHost.call(&mut session, &args).await.unwrap();

        let logged = testkit::log_capture::take();
        assert!(
            logged.iter().any(|c| c
                .message
                .as_deref()
                .is_some_and(|m| m.contains("failed to disconnect from flaky"))),
            "expected a 'failed to disconnect from flaky' warning, got {:?}",
            logged
                .iter()
                .filter_map(|c| c.message.clone())
                .collect::<Vec<_>>()
        );
        assert!(session.targets().is_empty());
    }

    #[test]
    fn complete_offers_host_names() {
        let (session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        assert_eq!(
            RemoveHost.complete(&session, "h", "remove_host h"),
            vec!["h1".to_owned()]
        );
    }

    /// Removing from the null group (nothing loaded) retains nothing: with no
    /// template lifecycle no `unload` could ever release the entry.
    #[tokio::test]
    async fn null_group_removal_retains_nothing() {
        const RRID: &str = "SUSE:Maintenance:1:1";
        let (mut session, buf) = session_host_no_template(&["h1"], "ok");
        // Anti-vacuity: the log is non-empty, so the old code retained it.
        session.targets_mut().run("true").await;
        assert!(
            !session
                .targets()
                .get("h1")
                .expect("h1 attached")
                .out()
                .is_empty()
        );

        let args = matches(&RemoveHost, &["-t", "h1"]);
        RemoveHost.call(&mut session, &args).await.unwrap();
        assert!(session.targets().is_empty());
        assert!(
            session.detached_hosts("").is_empty(),
            "no entry may be retained under the empty RRID"
        );
        assert!(session.detached_hosts(RRID).is_empty());
        assert!(buf.contents().contains("Removed h1"), "{}", buf.contents());
    }

    /// A second removal keeps a second generation: the newest is the one
    /// `show_log` reads, the earlier one stays for `report_check`.
    #[tokio::test]
    async fn second_remove_replaces_retained_log() {
        use mtui_types::hostlog::CommandLog;

        const RRID: &str = "SUSE:Maintenance:1:1";
        let (mut session, _buf) = crate::commands::testkit::session_scripting_multi(
            RRID,
            "h1",
            &[("cmd-one", "one-out\n"), ("cmd-two", "two-out\n")],
        );
        session.targets_mut().run("cmd-one").await;
        let args = matches(&RemoveHost, &["-t", "h1"]);
        RemoveHost.call(&mut session, &args).await.unwrap();
        assert_eq!(session.detached_hosts(RRID), ["h1"]);

        session.targets_mut().add(Target::with_connection(
            "h1",
            TargetState::Enabled,
            Box::new(
                MockConnection::new("h1")
                    .with_response("cmd-two", CommandLog::new("cmd-two", "two-out\n", "", 0, 0)),
            ),
        ));
        session.targets_mut().run("cmd-two").await;
        let args = matches(&RemoveHost, &["-t", "h1"]);
        RemoveHost.call(&mut session, &args).await.unwrap();

        let (_, entries) = session
            .detached_window(RRID, "h1", 0, usize::MAX)
            .expect("retained log survives the second removal");
        let cmds: Vec<&str> = entries.iter().map(|c| c.command.as_str()).collect();
        assert_eq!(cmds, ["cmd-two"], "the newest generation wins");
        assert_eq!(session.kept_logs(RRID, "h1").len(), 2);
    }

    /// Removing a re-added host with an empty log keeps nothing and drops
    /// nothing: the earlier generation stays.
    #[tokio::test]
    async fn empty_second_remove_keeps_the_earlier_log() {
        const RRID: &str = "SUSE:Maintenance:1:1";
        let (mut session, _buf) = crate::commands::testkit::session_scripting_multi(
            RRID,
            "h1",
            &[("cmd-one", "one-out\n")],
        );
        session.targets_mut().run("cmd-one").await;
        let args = matches(&RemoveHost, &["-t", "h1"]);
        RemoveHost.call(&mut session, &args).await.unwrap();
        assert_eq!(session.detached_hosts(RRID), ["h1"]);

        session.targets_mut().add(Target::with_connection(
            "h1",
            TargetState::Enabled,
            Box::new(MockConnection::new("h1")),
        ));
        let args = matches(&RemoveHost, &["-t", "h1"]);
        RemoveHost.call(&mut session, &args).await.unwrap();
        let kept = session.kept_logs(RRID, "h1");
        assert_eq!(kept.len(), 1, "an empty log is no generation");
        assert_eq!(kept[0][0].command, "cmd-one");
    }
}
