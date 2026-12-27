//! The `unlock` command (host operation lock / pool claim).

use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use clap::{Arg, ArgAction, ArgMatches};
use mtui_hosts::{
    ContendedSurface, LockKind, LockOutcome, LockOwner, RemoteLock, contended_lock_reason,
    shown_lock_user,
};

use super::support::{
    Connector, ProbeConfig, add_hosts_arg, host_completion, host_op_budget, hosts_arg,
    named_disabled_line, resolve_inventory, select_hosts, ssh_target,
};
use crate::command::{Command, Scope};
use crate::error::{CommandError, CommandResult};
use crate::session::Session;

/// Unlocks hosts previously locked with `lock`.
///
/// By default releases only the operation lock **this session's own group
/// took** on the target hosts (or only those named with `-t`), via
/// [`HostsGroup::unlock_taken`](mtui_hosts::HostsGroup::unlock_taken). A lock
/// this session never took (a stranger's, or a sibling template's hold on a
/// shared refhost) is skipped, since the wire's PID-based ownership check cannot
/// tell two same-process holders apart. `-f`/`--force` also removes locks set by
/// others
/// ([`HostsGroup::unlock_force`](mtui_hosts::HostsGroup::unlock_force)), under
/// the [`HOST_CLOSE_TIMEOUT`](crate::session::HOST_CLOSE_TIMEOUT) budget so a
/// dead peer cannot hold the session.
///
/// `-p`/`--pool` removes the host *pool* claim (RRID-based ownership) instead
/// ([`HostsGroup::pool_unlock_collecting`](mtui_hosts::HostsGroup::pool_unlock_collecting));
/// with `--force` a claim owned by another template goes too. Only the file on
/// the host goes: the reply names a template that still holds the host in-process.
///
/// `--expired` sweeps both lockfiles of the `-t` hosts, or of the whole
/// inventory, connecting to each on its own: it removes only a lease of this
/// user's that expired, and reports what it removed.
pub struct HostsUnlock;

#[async_trait]
impl Command for HostsUnlock {
    fn name(&self) -> &'static str {
        "unlock"
    }

    fn about(&self) -> Option<&'static str> {
        Some("Unlocks hosts previously locked with `lock`.")
    }

    fn scope(&self) -> Scope {
        Scope::Explicit
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        add_hosts_arg(cmd)
            .arg(
                Arg::new("force")
                    .short('f')
                    .long("force")
                    .action(ArgAction::SetTrue)
                    .help("Force unlock - remove locks set by other users or sessions"),
            )
            .arg(
                Arg::new("pool")
                    .short('p')
                    .long("pool")
                    .action(ArgAction::SetTrue)
                    .help("Remove the pool claim instead of the zypper/operation lock"),
            )
            .arg(
                Arg::new("expired")
                    .long("expired")
                    .action(ArgAction::SetTrue)
                    .conflicts_with_all(["force", "pool"])
                    .help(
                        "Remove your user's expired leases (operation locks and pool claims) \
                         on the -t hosts, or on every refhost when none is given",
                    ),
            )
    }

    fn complete(&self, session: &Session, text: &str, _line: &str) -> Vec<String> {
        host_completion(session, text)
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        if args.get_flag("expired") {
            return reap_expired(session, args, ssh_target).await;
        }
        let force = args.get_flag("force");
        let targets = session.targets_mut();
        let names = select_hosts(targets, args, true)?;
        let selected: BTreeSet<String> = names.iter().cloned().collect();
        // Before the fan-out, so a call cut short still says it.
        if let Some(line) = named_disabled_line(session.targets(), args) {
            session.display.println(&line);
        }

        if args.get_flag("pool") {
            // Reaches the same possibly-dead links as `unlock_force`, so it gets
            // the same budget and per-host attribution.
            let budget = host_op_budget();
            let collected = std::sync::Mutex::new(BTreeMap::new());
            let timed_out = tokio::time::timeout(
                budget,
                session
                    .targets_mut()
                    .pool_unlock_collecting(force, &selected, &collected),
            )
            .await
            .is_err();
            let outcomes = collected.into_inner().unwrap();
            return bounded_unlock(
                session,
                budget,
                UnlockKind::Pool,
                names,
                timed_out,
                outcomes,
            );
        }

        if force {
            // `unlock_force` reaches foreign locks, which the plain fan-out
            // reports as contended instead. Bounded: remote work over a link that
            // may be open locally but dead.
            let budget = host_op_budget();
            // Caller-owned, so hosts that finished before the budget expired are
            // still attributed once the fan-out future is dropped.
            let collected = std::sync::Mutex::new(BTreeMap::new());
            let timed_out = tokio::time::timeout(
                budget,
                session.targets_mut().unlock_force(&selected, &collected),
            )
            .await
            .is_err();
            let outcomes = collected.into_inner().unwrap();
            return bounded_unlock(
                session,
                budget,
                UnlockKind::Force,
                names,
                timed_out,
                outcomes,
            );
        }

        // `Force` picks labels only; `--force` never emits `Contended`
        // (`TargetLock::unlock`'s only contended arm is `&& !force`), so that
        // variant's contended line is plain unlock's alone.
        //
        // `unlock_taken` (not `unlock_selected`): a plain `unlock` must
        // release only the lock **this session's own group** took, so a
        // sibling `HostsGroup` sharing a refhost (a second loaded template, a
        // second MCP session) is never stripped of its hold.
        let outcomes = session.targets_mut().unlock_taken(&selected).await;
        verdict(
            &UnlockKind::Force,
            report_outcomes(session, &UnlockKind::Force, &outcomes),
        )
    }
}

/// Why an `--expired` sweep stopped before every host answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SweepStop {
    Deadline,
    Cancelled,
}

/// What `--expired` found on one host.
enum Sweep {
    /// The lines removed, by lock kind.
    Reaped(Vec<(LockKind, RemoteLock)>),
    /// Connected, but this process has leasing off, so nothing was judged.
    LeasesOff,
    /// The host could not be connected to or read.
    Failed(String),
}

/// One host's `--expired` sweep: one dial, then only the two lock reads and
/// removals, with a config that reaps nothing else.
async fn sweep_host(config: &mtui_config::Config, name: &str, connect: Connector) -> Sweep {
    let mut target = connect(config, name);
    if let Err(e) = target.dial().await {
        return Sweep::Failed(e.to_string());
    }
    if !target.leases() {
        return Sweep::LeasesOff;
    }
    let mut reaped = Vec::new();
    for kind in [LockKind::Op, LockKind::Pool] {
        match target.reap_expired_mine(kind).await {
            Ok(Some(line)) => reaped.push((kind, line)),
            Ok(None) => {}
            Err(e) => return Sweep::Failed(e.to_string()),
        }
    }
    Sweep::Reaped(reaped)
}

/// `unlock --expired`: sweeps the named hosts, or the whole inventory, for
/// leases of this user's that expired, at most `max_parallel` at a time, within
/// `[connection] probe_timeout` and until the session is cancelled.
async fn reap_expired(
    session: &mut Session,
    args: &ArgMatches,
    connect: Connector,
) -> CommandResult {
    let probe = ProbeConfig::new(&session.config);
    let config = probe.get().clone();
    let cancel = session.cancel_token();
    let names = match hosts_arg(args) {
        Some(names) => names,
        None => {
            let mut names: Vec<String> = resolve_inventory(&config, session.http_client().ok())
                .await?
                .query(None, None, &[], None, None, &[])
                .into_iter()
                .map(|h| h.name)
                .collect();
            names.sort();
            names.dedup();
            names
        }
    };
    if names.is_empty() {
        return Err(CommandError::NoRefhostsDefined);
    }
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(
        usize::try_from(config.max_parallel)
            .unwrap_or(usize::MAX)
            .max(1),
    ));
    let mut set = tokio::task::JoinSet::new();
    for name in names.iter().cloned() {
        let (config, sem) = (config.clone(), std::sync::Arc::clone(&sem));
        set.spawn(async move {
            let _permit = sem.acquire_owned().await.expect("semaphore is not closed");
            let sweep = sweep_host(&config, &name, connect).await;
            (name, sweep)
        });
    }
    let deadline = tokio::time::sleep(probe.deadline());
    tokio::pin!(deadline);
    let mut sweeps = BTreeMap::new();
    let stopped = loop {
        tokio::select! {
            biased;
            joined = set.join_next() => match joined {
                Some(Ok((name, sweep))) => {
                    sweeps.insert(name, sweep);
                }
                Some(Err(_)) => {}
                None => break None,
            },
            () = &mut deadline => break Some(SweepStop::Deadline),
            () = cancel.cancelled() => break Some(SweepStop::Cancelled),
        }
    };
    // A sweep cut mid-reap can leave `<lockfile>.reap`, holding off other reapers until its TTL.
    set.abort_all();

    let reaped: usize = sweeps
        .values()
        .map(|s| match s {
            Sweep::Reaped(lines) => lines.len(),
            _ => 0,
        })
        .sum();
    let failed: Vec<&String> = names
        .iter()
        .filter(|n| !matches!(sweeps.get(*n), Some(Sweep::Reaped(_))))
        .collect();
    let user = session.config.session_user.clone();
    if let Some(stop) = stopped {
        let why = match stop {
            SweepStop::Deadline => "hit its deadline ([connection] probe_timeout)",
            SweepStop::Cancelled => "was cancelled",
        };
        session.display.println(&format!(
            "warning: the sweep {why}: hosts it did not finish are not checked"
        ));
    }
    session.display.println(&format!(
        "removed {reaped} expired lease(s) of {user} on {} host(s); {} not checked",
        names.len() - failed.len(),
        failed.len()
    ));
    for name in &names {
        let line = match sweeps.get(name) {
            Some(Sweep::Reaped(lines)) if lines.is_empty() => {
                "no expired lease of yours".to_owned()
            }
            Some(Sweep::Reaped(lines)) => lines
                .iter()
                .map(|(kind, line)| {
                    format!("removed expired {}: {}", kind.label(), line.shown_line())
                })
                .collect::<Vec<_>>()
                .join("; "),
            Some(Sweep::LeasesOff) => {
                "not checked: leases are off here ([lock] lease_age = 0)".to_owned()
            }
            Some(Sweep::Failed(reason)) => format!("not checked: {reason}"),
            None => "not checked: the sweep did not finish".to_owned(),
        };
        session.display.println(&format!("{name}: {line}"));
    }
    if stopped == Some(SweepStop::Cancelled) {
        Err(CommandError::Cancelled(format!(
            "unlock --expired stopped with {} host(s) not checked",
            failed.len()
        )))
    } else if failed.is_empty() {
        Ok(())
    } else {
        Err(CommandError::Other(format!(
            "expired-lease sweep not checked on: {}",
            failed
                .iter()
                .map(|n| n.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )))
    }
}

/// Distinguishes `--force`'s and `--pool`'s bounded fan-outs in the messages
/// [`bounded_unlock`] prints; the fan-out call itself stays at each call site,
/// `unlock_force` and `pool_unlock_collecting` being different methods.
enum UnlockKind {
    Force,
    Pool,
}

impl UnlockKind {
    /// The per-stuck-host line's verb phrase, e.g. `"{host}: {phrase} within
    /// {secs}s"`.
    fn not_confirmed(&self) -> &'static str {
        match self {
            Self::Force => "unlock not confirmed",
            Self::Pool => "pool claim release not confirmed",
        }
    }

    /// The `CommandError`'s leading clause, e.g. `"{clause}: {stuck hosts}"`.
    fn timed_out_on(&self) -> &'static str {
        match self {
            Self::Force => "unlock timed out on",
            Self::Pool => "pool unlock timed out on",
        }
    }

    /// [`LockOutcome::Released`]'s per-host line, e.g. `"{host}: {label}"`.
    fn released_label(&self) -> &'static str {
        match self {
            Self::Force => "unlocked",
            Self::Pool => "pool claim removed",
        }
    }

    /// [`LockOutcome::Contended`]'s per-host line, e.g. `"{host}: {label}"`,
    /// naming the owner the fan-out carried out of the refused release.
    fn contended_label(&self, owner: &LockOwner, session_user: &str) -> String {
        match self {
            Self::Force => contended_lock_reason(owner, session_user, ContendedSurface::Repl),
            // Pool ownership is RRID-based, so the owning *user* matching says
            // nothing about which process holds the claim: no own/foreign split
            // to draw, only the same list_locks-first steer and the same scope
            // note, since `--pool --force` is whole-group too.
            Self::Pool if owner.by.is_empty() => {
                "pool claim held by an unknown owner; check list_locks \
                 (unlock --pool --force clears every selected host)"
                    .to_owned()
            }
            Self::Pool => format!(
                "pool claim held by {} since {}; check list_locks \
                 (unlock --pool --force clears every selected host)",
                shown_lock_user(&owner.by),
                owner.since
            ),
        }
    }

    /// [`verdict`]'s leading clause when a host's release really failed.
    fn failed_on_label(&self) -> &'static str {
        match self {
            Self::Force => "unlock failed on",
            Self::Pool => "pool unlock failed on",
        }
    }
}

/// Reports `outcomes` and returns the budget's verdict, naming only the hosts it
/// cut short. Shared tail of the `--force` and `--pool` branches: both fan out
/// under [`host_op_budget`] into a caller-owned map, so a host abandoned
/// mid-flight is simply absent from `outcomes` and `stuck` is exactly that
/// absence — kept distinct from `failed` (answered, but the release errored).
fn bounded_unlock(
    session: &mut Session,
    budget: std::time::Duration,
    kind: UnlockKind,
    names: Vec<String>,
    timed_out: bool,
    outcomes: BTreeMap<String, LockOutcome>,
) -> CommandResult {
    let failed = report_outcomes(session, &kind, &outcomes);

    let stuck: Vec<String> = names
        .into_iter()
        .filter(|n| !outcomes.contains_key(n))
        .collect();
    if timed_out && !stuck.is_empty() {
        let secs = budget.as_secs();
        let not_confirmed = kind.not_confirmed();
        for name in &stuck {
            session
                .display
                .println(&format!("{name}: {not_confirmed} within {secs}s"));
        }
        let mut msg = format!("{}: {}", kind.timed_out_on(), stuck.join(", "));
        if !failed.is_empty() {
            msg.push_str(&format!("; failed on: {}", failed.join(", ")));
        }
        return Err(CommandError::Other(msg));
    }
    verdict(&kind, failed)
}

/// Names the template that holds `host` in this process, or is empty. The claim
/// is not freed here: its holder may be running a command on the host.
fn still_held_note(session: &Session, host: &str) -> String {
    let Some(holder) = super::support::arbiter_of(session).owner_of(host) else {
        return String::new();
    };
    let holder = super::support::holder_name(session.metadata().base().owner.as_ref(), holder);
    format!(
        "; {holder} still holds the host in this mtui process; remove_host or unload \
         there frees it for another template"
    )
}

/// Prints each host's [`LockOutcome`] and returns those whose release really
/// failed. A `Contended` host is a benign foreign lock (skipped without
/// `--force`), not a failure; only a real transport error (`Failed`) counts.
/// `kind` picks the `Released`/`Contended` wording so an unlocked host and one
/// whose pool claim was removed are never reported in each other's words.
fn report_outcomes(
    session: &mut Session,
    kind: &UnlockKind,
    outcomes: &BTreeMap<String, LockOutcome>,
) -> Vec<String> {
    let session_user = session.config.session_user.clone();
    let mut failed: Vec<String> = Vec::new();
    for (host, outcome) in outcomes {
        match outcome {
            LockOutcome::Released => {
                let note = match kind {
                    UnlockKind::Pool => still_held_note(session, host),
                    UnlockKind::Force => String::new(),
                };
                session
                    .display
                    .println(&format!("{host}: {}{note}", kind.released_label()));
            }
            LockOutcome::Contended(owner) => session.display.println(&format!(
                "{host}: {}",
                kind.contended_label(owner, &session_user)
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
            LockOutcome::Acquired => {}
        }
    }
    failed
}

/// `Ok` unless a host's release really failed.
fn verdict(kind: &UnlockKind, failed: Vec<String>) -> CommandResult {
    if failed.is_empty() {
        Ok(())
    } else {
        Err(CommandError::Other(format!(
            "{}: {}",
            kind.failed_on_label(),
            failed.join(", ")
        )))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use mtui_hosts::{MockConnection, POOL_LOCK_PATH, TARGET_LOCK_PATH, Target};
    use mtui_types::enums::TargetState;

    use super::*;
    use crate::commands::testkit;
    use crate::commands::testkit::{matches, session_with_hosts, session_with_targets};

    /// The wire format of a lock owned by somebody else: `timestamp:user:pid`.
    /// Only `--force` may remove it.
    fn foreign_lock(host: &str) -> MockConnection {
        MockConnection::new(host)
            .with_file(TARGET_LOCK_PATH, b"1700000000:otheruser:99999".to_vec())
    }

    fn target(host: &str, conn: MockConnection) -> Target {
        Target::with_connection(host, TargetState::Enabled, Box::new(conn))
    }

    const NOW: u64 = 1_700_000_000;

    /// Every mock connection [`expiry_target`] built, by host.
    static EXPIRY_HANDLES: std::sync::Mutex<Vec<(String, MockConnection)>> =
        std::sync::Mutex::new(Vec::new());

    /// A connector leasing as `inst01` (except on `off-*`), at host time
    /// [`NOW`]. `mine-*` holds an expired lease of `testuser`'s on both files,
    /// `live-*` a live one, `alice-*` alice's expired one, `old-*` an unleased
    /// day-old line of `testuser`'s.
    fn expiry_target(config: &mtui_config::Config, name: &str) -> Target {
        let pool = "mtui pool SUSE:Maintenance:9:9 [x]";
        let (op, claim, mtime) = match name.split('-').next().unwrap() {
            "mine" | "off" => (
                "1699999000:testuser:4242:lease=dead01".to_owned(),
                Some(format!("1699999000:testuser:4242:{pool} lease=dead01")),
                NOW - 1000,
            ),
            "evil" => (
                format!(
                    "1699999000:testuser:4242:{} lease=dead01",
                    mtui_types::fixtures::hostile_inline(300)
                ),
                None,
                NOW - 1000,
            ),
            "live" => (
                "1699999000:testuser:4242:lease=live01".to_owned(),
                None,
                NOW - 10,
            ),
            "alice" => (
                "1699999000:alice:4242:lease=dead01".to_owned(),
                None,
                NOW - 1000,
            ),
            _ => ("1600000000:testuser:4242".to_owned(), None, NOW - 1000),
        };
        let mut conn = MockConnection::new(name)
            .with_host_time(NOW)
            .with_file(TARGET_LOCK_PATH, op.into_bytes())
            .with_mtime(TARGET_LOCK_PATH, mtime);
        if let Some(claim) = claim {
            conn = conn
                .with_file(POOL_LOCK_PATH, claim.into_bytes())
                .with_mtime(POOL_LOCK_PATH, mtime);
        }
        EXPIRY_HANDLES
            .lock()
            .unwrap()
            .push((name.to_owned(), conn.clone()));
        let mut target =
            Target::with_connection_and_config(config, name, TargetState::Enabled, Box::new(conn));
        if !name.starts_with("off") {
            target.set_lease(mtui_hosts::lease::LeaseKeeper::new("inst01", config));
        }
        target
    }

    fn expiry_handle(name: &str) -> MockConnection {
        EXPIRY_HANDLES
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(n, _)| n == name)
            .unwrap()
            .1
            .clone()
    }

    #[tokio::test]
    async fn expired_removes_only_my_expired_leases_and_says_so() {
        let (mut session, buf) = crate::commands::testkit::empty_session();
        session.config.session_user = "testuser".to_owned();
        let hosts = ["mine-1", "live-1", "alice-1", "old-1"];
        let mut argv = vec!["--expired"];
        for h in &hosts {
            argv.extend(["-t", h]);
        }
        let args = matches(&HostsUnlock, &argv);
        reap_expired(&mut session, &args, expiry_target)
            .await
            .unwrap();
        let out = buf.contents();

        assert_eq!(
            out.lines().next(),
            Some("removed 2 expired lease(s) of testuser on 4 host(s); 0 not checked"),
            "{out}"
        );
        assert!(
            out.contains(
                "mine-1: removed expired operation lock: 1699999000:testuser:4242:lease=dead01; \
                 removed expired pool claim: 1699999000:testuser:4242:mtui pool \
                 SUSE:Maintenance:9:9 [x] lease=dead01"
            ),
            "{out}"
        );
        assert!(expiry_handle("mine-1").file_paths().is_empty());
        for kept in ["live-1", "alice-1", "old-1"] {
            assert!(
                out.contains(&format!("{kept}: no expired lease of yours")),
                "{out}"
            );
            assert_eq!(
                expiry_handle(kept).file_paths(),
                vec![std::path::PathBuf::from(TARGET_LOCK_PATH)],
                "{kept}"
            );
        }
    }

    #[tokio::test]
    async fn expired_names_a_hostile_line_as_one_clean_bounded_line() {
        let (mut session, buf) = crate::commands::testkit::empty_session();
        session.config.session_user = "testuser".to_owned();
        let args = matches(&HostsUnlock, &["--expired", "-t", "evil-1"]);
        reap_expired(&mut session, &args, expiry_target)
            .await
            .unwrap();
        assert_eq!(
            buf.contents(),
            format!(
                "removed 1 expired lease(s) of testuser on 1 host(s); 0 not checked\n\
                 evil-1: removed expired operation lock: 1699999000:testuser:4242:{} \
                 lease=dead01\n",
                mtui_types::fixtures::hostile_inline_shown(300)
            )
        );
    }

    #[tokio::test]
    async fn expired_with_leases_off_checks_nothing_and_fails() {
        let (mut session, buf) = crate::commands::testkit::empty_session();
        session.config.session_user = "testuser".to_owned();
        let args = matches(&HostsUnlock, &["--expired", "-t", "off-1"]);
        let err = reap_expired(&mut session, &args, expiry_target)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("off-1"), "{err}");
        assert!(
            buf.contents()
                .contains("off-1: not checked: leases are off here ([lock] lease_age = 0)"),
            "{}",
            buf.contents()
        );
        assert_eq!(expiry_handle("off-1").file_paths().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn expired_stops_at_the_probe_deadline_and_says_so() {
        fn hung(config: &mtui_config::Config, name: &str) -> Target {
            let conn = MockConnection::new(name)
                .with_host_time(NOW)
                .with_sftp_session_delay(Duration::from_secs(86_400))
                .with_file(
                    TARGET_LOCK_PATH,
                    b"1699999000:testuser:4242:lease=dead01".to_vec(),
                )
                .with_mtime(TARGET_LOCK_PATH, NOW - 1000);
            let mut target = Target::with_connection_and_config(
                config,
                name,
                TargetState::Enabled,
                Box::new(conn),
            );
            target.set_lease(mtui_hosts::lease::LeaseKeeper::new("inst01", config));
            target
        }
        let (mut session, buf) = crate::commands::testkit::empty_session();
        session.config.session_user = "testuser".to_owned();
        let args = matches(&HostsUnlock, &["--expired", "-t", "hung-1"]);
        let started = tokio::time::Instant::now();
        let err = reap_expired(&mut session, &args, hung).await.unwrap_err();
        assert!(
            started.elapsed() <= Duration::from_secs(session.config.probe_timeout + 1),
            "{:?}",
            started.elapsed()
        );
        assert!(err.to_string().contains("hung-1"), "{err}");
        let out = buf.contents();
        assert_eq!(
            out.lines().next(),
            Some(
                "warning: the sweep hit its deadline ([connection] probe_timeout): hosts it did not finish are not checked"
            ),
            "{out}"
        );
        assert!(
            out.contains("hung-1: not checked: the sweep did not finish"),
            "{out}"
        );
    }

    #[test]
    fn expired_conflicts_with_force_and_pool() {
        for flag in ["--force", "--pool"] {
            let parser = crate::engine::command_parser(&HostsUnlock);
            assert!(
                parser.try_get_matches_from(["--expired", flag]).is_err(),
                "{flag}"
            );
        }
    }

    #[test]
    fn name_and_fanout_scope() {
        assert_eq!(HostsUnlock.name(), "unlock");
        assert_eq!(HostsUnlock.scope(), Scope::Explicit);
    }

    #[tokio::test]
    async fn unlock_op_lock_succeeds() {
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        // This session must have taken the lock itself for a plain `unlock`
        // to release it (#C: it skips a lock it never took).
        session.targets_mut().lock("", None).await;
        let args = matches(&HostsUnlock, &[]);
        HostsUnlock.call(&mut session, &args).await.unwrap();
        assert!(
            buf.contents().contains("h1: unlocked"),
            "{}",
            buf.contents()
        );
    }

    #[tokio::test]
    async fn unlock_force_succeeds() {
        // The lock-free no-op path: nothing to release still reports released.
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(&HostsUnlock, &["-f"]);
        HostsUnlock.call(&mut session, &args).await.unwrap();
        assert!(
            buf.contents().contains("h1: unlocked"),
            "{}",
            buf.contents()
        );
    }

    #[tokio::test]
    async fn unlock_reports_an_unconnected_host_as_skipped_not_unlocked() {
        // Mutation to catch: dropping `unlock_where`'s `has_operation_lock`
        // guard makes an unconnected target print `unlocked` again
        // (`Target::unlock_reporting` is a no-op `Ok(())` on `self.lock ==
        // None`).
        let unconnected = Target::new(&mtui_config::Config::default(), "h1", TargetState::Enabled);
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", vec![unconnected]);
        let args = matches(&HostsUnlock, &[]);
        HostsUnlock.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("h1: skipped, not connected"), "{out}");
        assert!(!out.contains("h1: unlocked"), "{out}");
    }

    #[tokio::test]
    async fn force_unlock_reports_an_unconnected_host_as_skipped_not_unlocked() {
        let unconnected = Target::new(&mtui_config::Config::default(), "h1", TargetState::Enabled);
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", vec![unconnected]);
        let args = matches(&HostsUnlock, &["-f"]);
        HostsUnlock.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("h1: skipped, not connected"), "{out}");
        assert!(!out.contains("h1: unlocked"), "{out}");
    }

    #[tokio::test]
    async fn pool_unlock_reports_an_unconnected_host_as_skipped_not_removed() {
        let unconnected = Target::new(&mtui_config::Config::default(), "h1", TargetState::Enabled);
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", vec![unconnected]);
        let args = matches(&HostsUnlock, &["-p"]);
        HostsUnlock.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("h1: skipped, not connected"), "{out}");
        assert!(!out.contains("h1: pool claim removed"), "{out}");
    }

    #[tokio::test]
    async fn unlock_skips_a_foreign_lock_without_probing_it() {
        // Commit C: a plain `unlock` only releases what *this session's own
        // group* took (`Target::holds_operation_lock`), so a foreign lock is
        // skipped without even a wire read — no owner-naming round trip, just
        // a pointer at `list_locks`/`--force` (the detailed "held by X since
        // Y" report is still `--force`'s and `run`'s, via
        // `contended_lock_reason`). Mutation to catch: reverting to
        // `unlock_selected` re-attempts the release and reports `Contended`
        // with the owner detail instead.
        let foreign = foreign_lock("h1");
        let (mut session, buf) =
            session_with_targets("SUSE:Maintenance:1:1", vec![target("h1", foreign.clone())]);
        let args = matches(&HostsUnlock, &[]);
        HostsUnlock.call(&mut session, &args).await.unwrap();
        assert!(
            buf.contents().contains(
                "h1: skipped, not locked by this session; check list_locks, or unlock -t h1 --force\n"
            ),
            "{}",
            buf.contents()
        );
        assert!(foreign.file_contents(TARGET_LOCK_PATH).is_some());
    }

    fn invalid_lock(host: &str, path: &str) -> MockConnection {
        MockConnection::new(host).with_file(path, Vec::new())
    }

    #[tokio::test]
    async fn force_unlock_removes_an_op_lock_file_that_plain_unlock_skips() {
        let conn = invalid_lock("h1", TARGET_LOCK_PATH);
        let (mut session, buf) =
            session_with_targets("SUSE:Maintenance:1:1", vec![target("h1", conn.clone())]);

        let args = matches(&HostsUnlock, &[]);
        HostsUnlock.call(&mut session, &args).await.unwrap();
        assert!(
            buf.contents()
                .contains("h1: skipped, not locked by this session")
        );
        assert!(conn.file_contents(TARGET_LOCK_PATH).is_some());

        let args = matches(&HostsUnlock, &["-f"]);
        HostsUnlock.call(&mut session, &args).await.unwrap();
        assert!(
            buf.contents().contains("h1: unlocked"),
            "{}",
            buf.contents()
        );
        assert!(conn.file_contents(TARGET_LOCK_PATH).is_none());
    }

    #[tokio::test]
    async fn pool_unlock_names_an_invalid_claim_without_force_and_removes_it_with_force() {
        let conn = invalid_lock("h1", POOL_LOCK_PATH);
        let (mut session, buf) =
            session_with_targets("SUSE:Maintenance:1:1", vec![target("h1", conn.clone())]);

        let args = matches(&HostsUnlock, &["-p"]);
        let err = HostsUnlock.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(_)), "{err:?}");
        let out = buf.contents();
        assert!(
            out.contains("h1: FAILED (h1: lock file /var/lock/mtui-pool.lock is invalid")
                && out.contains("unlock -t h1 --pool --force"),
            "{out}"
        );
        assert!(conn.file_contents(POOL_LOCK_PATH).is_some());

        let args = matches(&HostsUnlock, &["-p", "-f"]);
        HostsUnlock.call(&mut session, &args).await.unwrap();
        assert!(buf.contents().contains("h1: pool claim removed"));
        assert!(conn.file_contents(POOL_LOCK_PATH).is_none());
    }

    #[tokio::test]
    async fn unlock_skips_the_callers_own_stranded_lock_without_probing_it() {
        // Same user, foreign PID: this instance never took the lock either
        // way (its own `held` is unset), so Commit C skips it exactly like a
        // stranger's lock — the hedge that used to name the caller as the
        // likely owner (#521) is `--force`'s reporting now, not plain
        // `unlock`'s.
        let me = mtui_config::Config::default().session_user;
        let line = format!("1700000000:{me}:{}", std::process::id() + 1).into_bytes();
        let conn = MockConnection::new("h1").with_file(TARGET_LOCK_PATH, line.clone());
        let (mut session, buf) =
            session_with_targets("SUSE:Maintenance:1:1", vec![target("h1", conn.clone())]);
        let args = matches(&HostsUnlock, &[]);
        HostsUnlock.call(&mut session, &args).await.unwrap();
        assert!(
            buf.contents().contains(
                "h1: skipped, not locked by this session; check list_locks, or unlock -t h1 --force\n"
            ),
            "{}",
            buf.contents()
        );
        assert_eq!(conn.file_contents(TARGET_LOCK_PATH), Some(line));
    }

    /// The wire format of an operation lock this test process itself holds:
    /// `TargetLock::is_mine` matches on user *and* pid, unlike the pool claim's
    /// RRID-based check (user + RRID, pid ignored; user-only with no RRID).
    fn own_op_lock() -> Vec<u8> {
        let me = mtui_config::Config::default().session_user;
        let pid = std::process::id();
        format!("1700000000:{me}:{pid}").into_bytes()
    }

    #[tokio::test]
    async fn unlock_scoped_by_t_leaves_the_unselected_hosts_lock_intact() {
        // The reporter's verbatim repro: `unlock -t h2` with both h1 and h2
        // locked by this session must leave h1's lock file byte-identical.
        // Mutation to catch: reverting to the whole-group `targets.unlock()`
        // fan-out would also unlock h1. Locked via the API (not a raw wire
        // fixture) so this session's own group actually took both locks
        // (#C: a plain `unlock` skips a lock it never took).
        let c1 = MockConnection::new("h1");
        let c2 = MockConnection::new("h2");
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![target("h1", c1.clone()), target("h2", c2.clone())],
        );
        session.targets_mut().lock("", None).await;
        let line1 = c1.file_contents(TARGET_LOCK_PATH);
        let args = matches(&HostsUnlock, &["-t", "h2"]);
        HostsUnlock.call(&mut session, &args).await.unwrap();
        assert!(
            buf.contents().contains("h2: unlocked"),
            "{}",
            buf.contents()
        );
        assert_eq!(
            c1.file_contents(TARGET_LOCK_PATH),
            line1,
            "unselected h1's lock must survive"
        );
        assert!(c2.file_contents(TARGET_LOCK_PATH).is_none());
    }

    #[tokio::test]
    async fn force_unlock_scoped_by_t_leaves_the_unselected_hosts_foreign_lock() {
        let (c1, c2) = (foreign_lock("h1"), foreign_lock("h2"));
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![target("h1", c1.clone()), target("h2", c2.clone())],
        );
        let args = matches(&HostsUnlock, &["-f", "-t", "h1"]);
        HostsUnlock.call(&mut session, &args).await.unwrap();
        assert!(
            buf.contents().contains("h1: unlocked"),
            "{}",
            buf.contents()
        );
        assert!(c1.file_contents(TARGET_LOCK_PATH).is_none());
        assert!(
            c2.file_contents(TARGET_LOCK_PATH).is_some(),
            "an unselected host's foreign lock must survive --force"
        );
    }

    /// A host with an operation lock and a pool claim of somebody else.
    fn both_locked(host: &str) -> MockConnection {
        foreign_lock(host).with_file(POOL_LOCK_PATH, foreign_pool_claim())
    }

    fn assert_untouched(conn: &MockConnection, argv: &[&str]) {
        assert_eq!(
            conn.file_contents(TARGET_LOCK_PATH),
            Some(b"1700000000:otheruser:99999".to_vec()),
            "{argv:?}"
        );
        assert_eq!(
            conn.file_contents(POOL_LOCK_PATH),
            Some(foreign_pool_claim()),
            "{argv:?}"
        );
    }

    #[tokio::test]
    async fn unlock_names_the_disabled_hosts_given_with_t_and_leaves_them() {
        let only = "skipped disabled: h2\n";
        for (argv, want) in [
            (&["-t", "h2"][..], only.to_owned()),
            (&["-f", "-t", "h2"], only.to_owned()),
            (&["-p", "-t", "h2"], only.to_owned()),
            (&["-p", "-f", "-t", "h2"], only.to_owned()),
            (
                &["-f", "-t", "h3", "-t", "h2", "-t", "h2"],
                "skipped disabled: h2, h3\n".to_owned(),
            ),
            (
                &["-f", "-t", "h1", "-t", "h2"],
                format!("{only}h1: unlocked\n"),
            ),
            (
                &["-p", "-f", "-t", "h1", "-t", "h2"],
                format!("{only}h1: pool claim removed\n"),
            ),
            // Not asked for by name, so not reported.
            (&["-f"], "h1: unlocked\n".to_owned()),
            (&["-f", "-t", "all"], "h1: unlocked\n".to_owned()),
        ] {
            let (c2, c3) = (both_locked("h2"), both_locked("h3"));
            let off = |host: &str, conn: &MockConnection| {
                Target::with_connection(host, TargetState::Disabled, Box::new(conn.clone()))
            };
            let (mut session, buf) = session_with_targets(
                "SUSE:Maintenance:1:1",
                vec![
                    target("h1", both_locked("h1")),
                    off("h2", &c2),
                    off("h3", &c3),
                ],
            );
            HostsUnlock
                .call(&mut session, &matches(&HostsUnlock, argv))
                .await
                .unwrap();
            assert_eq!(buf.contents(), want, "{argv:?}");
            assert_untouched(&c2, argv);
            assert_untouched(&c3, argv);
        }
    }

    #[tokio::test]
    async fn unlock_names_a_disabled_host_in_each_template_that_has_it() {
        let (rrid, other) = ("SUSE:Maintenance:1:1", "SUSE:Maintenance:2:2");
        let (mut session, buf) = session_with_hosts(rrid, &["h1"], "ok");
        session
            .templates
            .add(testkit::fake_report(other, &["h1", "h2"], "ok"));
        assert!(session.activate(other).is_active());
        for host in ["h1", "h2"] {
            session
                .targets_mut()
                .get_mut(host)
                .unwrap()
                .set_state(TargetState::Disabled);
        }
        let args = crate::engine::command_parser(&HostsUnlock)
            .try_get_matches_from(["-f", "--all-templates", "-t", "h1"])
            .unwrap();
        HostsUnlock.run(&mut session, &args).await.unwrap();
        let out = buf.contents();
        let (first, second) = out.split_once(other).expect("a banner per template");
        assert!(
            first.contains("h1: unlocked\n") && !first.contains("disabled"),
            "{out}"
        );
        assert!(second.ends_with("\nskipped disabled: h1\n"), "{out}");
    }

    #[tokio::test]
    async fn unlock_named_host_not_connected_errors() {
        let c1 = MockConnection::new("h1").with_file(TARGET_LOCK_PATH, own_op_lock());
        let (mut session, _buf) =
            session_with_targets("SUSE:Maintenance:1:1", vec![target("h1", c1.clone())]);
        let args = matches(&HostsUnlock, &["-t", "nosuchhost"]);
        let err = HostsUnlock.call(&mut session, &args).await.unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("nosuchhost") && m.contains("not connected")),
            "{err}"
        );
        assert!(c1.file_contents(TARGET_LOCK_PATH).is_some());
    }

    #[tokio::test]
    async fn unlock_reports_a_real_failure_without_timing_out() {
        // A removal that errors for real (not "already gone") must propagate as
        // `Failed`, not `Contended`. No wedge involved. This session must have
        // taken the lock itself first (#C: a plain `unlock` skips a lock it
        // never took), so lock via the API before the failing removal.
        let broken = MockConnection::new("broken").failing_sftp_remove();
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![target("broken", broken.clone())],
        );
        session.targets_mut().lock("", None).await;
        let args = matches(&HostsUnlock, &[]);
        let err = HostsUnlock.call(&mut session, &args).await.unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("unlock failed on: broken")),
            "{err}"
        );
        assert!(
            buf.contents().contains("broken: FAILED"),
            "{}",
            buf.contents()
        );
    }

    #[tokio::test]
    async fn force_unlock_clears_foreign_locks_on_all_hosts() {
        // Every host's foreign lock file is really removed, across the fan-out.
        let (c1, c2) = (foreign_lock("h1"), foreign_lock("h2"));
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![target("h1", c1.clone()), target("h2", c2.clone())],
        );

        let args = matches(&HostsUnlock, &["-f"]);
        HostsUnlock.call(&mut session, &args).await.unwrap();

        assert!(c1.file_contents(TARGET_LOCK_PATH).is_none());
        assert!(c2.file_contents(TARGET_LOCK_PATH).is_none());
        let out = buf.contents();
        assert!(
            out.contains("h1: unlocked") && out.contains("h2: unlocked"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn force_unlock_is_bounded_when_a_host_wedges() {
        // `dead` answers no SFTP (a peer gone without a FIN, so the link still
        // reports active locally). The budget must abandon it while `healthy`'s
        // foreign lock is really force-removed and reported as unlocked, not
        // swept into the timeout's host list.
        let healthy = foreign_lock("healthy");
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![
                target(
                    "dead",
                    MockConnection::new("dead").with_sftp_session_delay(Duration::from_secs(3600)),
                ),
                target("healthy", healthy.clone()),
            ],
        );

        let args = matches(&HostsUnlock, &["-f"]);
        let err = testkit::with_shrunk_budget(50, async {
            tokio::time::timeout(
                Duration::from_secs(5),
                HostsUnlock.call(&mut session, &args),
            )
            .await
            .expect("unlock --force must return despite the wedged host")
            .expect_err("a host that never answered must not report success")
        })
        .await;

        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("dead")),
            "{err}"
        );
        assert!(
            !matches!(&err, CommandError::Other(m) if m.contains("healthy")),
            "the host that did release must not be named as timed out: {err}"
        );
        let out = buf.contents();
        assert!(out.contains("dead: unlock not confirmed"), "{out}");
        assert!(out.contains("healthy: unlocked"), "{out}");
        assert!(!out.contains("healthy: unlock not confirmed"), "{out}");
        assert!(
            healthy.file_contents(TARGET_LOCK_PATH).is_none(),
            "the reachable host's foreign lock was still force-removed"
        );
    }

    #[tokio::test]
    async fn force_unlock_timeout_still_names_a_failed_host() {
        // `dead` wedges, `broken`'s remove genuinely fails, `healthy` releases:
        // the error must name the first two and never the third.
        let broken = MockConnection::new("broken")
            .with_file(TARGET_LOCK_PATH, b"1700000000:otheruser:99999".to_vec())
            .failing_sftp_remove();
        let healthy = foreign_lock("healthy");
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![
                target(
                    "dead",
                    MockConnection::new("dead").with_sftp_session_delay(Duration::from_secs(3600)),
                ),
                target("broken", broken.clone()),
                target("healthy", healthy.clone()),
            ],
        );

        let args = matches(&HostsUnlock, &["-f"]);
        let err = testkit::with_shrunk_budget(50, async {
            tokio::time::timeout(
                Duration::from_secs(5),
                HostsUnlock.call(&mut session, &args),
            )
            .await
            .expect("unlock --force must return despite the wedged host")
            .expect_err("a wedged and a genuinely failed host must not report success")
        })
        .await;

        let CommandError::Other(msg) = &err else {
            panic!("expected CommandError::Other, got {err}");
        };
        assert!(msg.contains("dead"), "{msg}");
        assert!(msg.contains("broken"), "{msg}");
        assert!(!msg.contains("healthy"), "{msg}");
        let out = buf.contents();
        assert!(out.contains("broken: FAILED"), "{out}");
        assert!(out.contains("healthy: unlocked"), "{out}");
    }

    #[tokio::test]
    async fn pool_unlock_routes_to_pool_branch() {
        // On an unclaimed host this is a clean no-op, but the release must
        // still be attributed per host, not as one whole-group line.
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(&HostsUnlock, &["-p"]);
        HostsUnlock.call(&mut session, &args).await.unwrap();
        assert!(
            buf.contents().contains("h1: pool claim removed"),
            "{}",
            buf.contents()
        );
    }

    #[tokio::test]
    async fn pool_unlock_with_force_succeeds() {
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let args = matches(&HostsUnlock, &["-p", "-f"]);
        HostsUnlock.call(&mut session, &args).await.unwrap();
    }

    /// `unlock --pool --force` frees the file on the host, not the in-process
    /// claim of the template it is still attached to; the reply says so, and
    /// `remove_host` there frees it.
    #[tokio::test]
    async fn pool_unlock_names_the_template_that_still_holds_the_host_in_process() {
        use mtui_hosts::{HostArbiter, Owner};

        use crate::commands::{AddHost, RemoveHost};

        let (rrid, other) = ("SUSE:Maintenance:1:1", "SUSE:Maintenance:2:2");
        let host = "held-in-process";
        let arbiter: &'static HostArbiter = Box::leak(Box::new(HostArbiter::new()));
        let wire = |session: &mut Session, rrid: &str| {
            let base = session.metadata_mut().base_mut();
            base.arbiter = Some(arbiter);
            base.owner = Some(("reg".to_owned(), rrid.to_owned()));
        };
        let refhosts = tempfile::tempdir().unwrap();
        let yml = refhosts.path().join("refhosts.yml");
        std::fs::write(&yml, mtui_types::fixtures::REFHOSTS_YML).unwrap();

        let conn = testkit::product_host(host, "SLES", "15", "6", false)
            .with_file(POOL_LOCK_PATH, own_pool_claim(rrid));
        let mut held = target(host, conn.clone());
        held.set_rrid(rrid);
        let (mut holder, holder_buf) = session_with_targets(rrid, vec![held]);
        wire(&mut holder, rrid);
        let owner: Owner = ("reg".to_owned(), rrid.to_owned());
        assert!(arbiter.try_acquire(host, &owner));

        let (mut sibling, _buf) = session_with_hosts(other, &["h2"], "ok");
        wire(&mut sibling, other);
        sibling.config.refhosts_resolvers = "path".to_owned();
        sibling.config.refhosts_path = yml;
        sibling.inject_mock_connection(host, conn.clone());

        HostsUnlock
            .call(&mut holder, &matches(&HostsUnlock, &["-p", "-f"]))
            .await
            .unwrap();
        assert!(conn.file_contents(POOL_LOCK_PATH).is_none());

        let add = matches(&AddHost, &["-t", host]);
        let err = AddHost.call(&mut sibling, &add).await.unwrap_err();
        assert!(err.to_string().contains(&format!("claimed by {rrid}")));
        assert_eq!(
            holder_buf.contents(),
            format!(
                "{host}: pool claim removed; {rrid} still holds the host in this mtui process; \
                 remove_host or unload there frees it for another template\n"
            )
        );

        RemoveHost
            .call(&mut holder, &matches(&RemoveHost, &["-t", host]))
            .await
            .unwrap();
        AddHost.call(&mut sibling, &add).await.unwrap();
        assert!(sibling.targets().contains(host));
    }

    /// Two sessions can load the same update, so the RRID alone would name the
    /// caller; a host nobody holds in-process gets no note.
    #[tokio::test]
    async fn pool_unlock_tells_another_sessions_hold_from_its_own() {
        use mtui_hosts::HostArbiter;

        let (rrid, sibling) = ("SUSE:Maintenance:1:1", "SUSE:Maintenance:2:2");
        let arbiter: &'static HostArbiter = Box::leak(Box::new(HostArbiter::new()));
        let (mut session, buf) = session_with_hosts(rrid, &["h1", "h2", "h3"], "ok");
        let base = session.metadata_mut().base_mut();
        base.arbiter = Some(arbiter);
        base.owner = Some(("mine".to_owned(), rrid.to_owned()));
        assert!(arbiter.try_acquire("h1", &("theirs".to_owned(), rrid.to_owned())));
        assert!(arbiter.try_acquire("h3", &("mine".to_owned(), sibling.to_owned())));

        HostsUnlock
            .call(&mut session, &matches(&HostsUnlock, &["-p", "-f"]))
            .await
            .unwrap();
        let out = buf.contents();
        assert!(
            out.contains(&format!(
                "h1: pool claim removed; another session's {rrid} still holds the host"
            )),
            "{out}"
        );
        assert!(out.contains("h2: pool claim removed\n"), "{out}");
        assert!(
            out.contains(&format!(
                "h3: pool claim removed; {sibling} still holds the host"
            )),
            "{out}"
        );
    }

    /// With nothing loaded the group has no owner of its own, so a hold on its
    /// host is always another session's.
    #[tokio::test]
    #[serial_test::serial(global_arbiter)]
    async fn pool_unlock_with_nothing_loaded_names_another_sessions_hold() {
        let rrid = "SUSE:Maintenance:1:1";
        let host = "held-while-nothing-loaded";
        let (mut session, buf) = testkit::session_host_no_template(&[host], "ok");
        let owner = ("theirs".to_owned(), rrid.to_owned());
        assert!(mtui_hosts::get_arbiter().try_acquire(host, &owner));

        let res = HostsUnlock
            .call(&mut session, &matches(&HostsUnlock, &["-p", "-f"]))
            .await;
        mtui_hosts::get_arbiter().release(host, &owner);

        res.unwrap();
        assert_eq!(
            buf.contents(),
            format!(
                "{host}: pool claim removed; another session's {rrid} still holds the host in \
                 this mtui process; remove_host or unload there frees it for another template\n"
            )
        );
    }

    /// The in-process claim says nothing about the operation lock.
    #[tokio::test]
    async fn force_unlock_does_not_mention_the_in_process_claim() {
        use mtui_hosts::{HostArbiter, Owner};

        let rrid = "SUSE:Maintenance:1:1";
        let arbiter: &'static HostArbiter = Box::leak(Box::new(HostArbiter::new()));
        let owner: Owner = ("mine".to_owned(), rrid.to_owned());
        assert!(arbiter.try_acquire("h1", &owner));
        let (mut session, buf) = session_with_hosts(rrid, &["h1"], "ok");
        let base = session.metadata_mut().base_mut();
        base.arbiter = Some(arbiter);
        base.owner = Some(owner);

        HostsUnlock
            .call(&mut session, &matches(&HostsUnlock, &["-f"]))
            .await
            .unwrap();
        assert_eq!(buf.contents(), "h1: unlocked\n");
    }

    /// A pool claim this session's identity owns, in the wire format
    /// `timestamp:user:pid:mtui pool <rrid> [<owner>]`. The built target still
    /// needs `Target::set_rrid` for `PoolLock::is_mine` to recognise it.
    fn own_pool_claim(rrid: &str) -> Vec<u8> {
        let me = mtui_config::Config::default().session_user;
        format!("1700000000:{me}:1:mtui pool {rrid} [{rrid}]").into_bytes()
    }

    /// A claim under a different template's RRID: `PoolLock::is_mine` is
    /// RRID-based, so this is foreign whoever stamped it.
    fn foreign_pool_claim() -> Vec<u8> {
        b"1700000000:alice:4242:mtui pool SUSE:Maintenance:9:9 [alice]".to_vec()
    }

    #[tokio::test]
    async fn pool_unlock_scoped_by_t_leaves_the_unselected_hosts_claim() {
        let rrid = "SUSE:Maintenance:1:1";
        let c1 = MockConnection::new("h1").with_file(POOL_LOCK_PATH, own_pool_claim(rrid));
        let c2 = MockConnection::new("h2").with_file(POOL_LOCK_PATH, own_pool_claim(rrid));
        let mut h1 = target("h1", c1.clone());
        h1.set_rrid(rrid);
        let mut h2 = target("h2", c2.clone());
        h2.set_rrid(rrid);
        let (mut session, buf) = session_with_targets(rrid, vec![h1, h2]);

        let args = matches(&HostsUnlock, &["-p", "-t", "h1"]);
        HostsUnlock.call(&mut session, &args).await.unwrap();

        assert!(
            buf.contents().contains("h1: pool claim removed"),
            "{}",
            buf.contents()
        );
        assert!(c1.file_contents(POOL_LOCK_PATH).is_none());
        assert!(
            c2.file_contents(POOL_LOCK_PATH).is_some(),
            "an unselected host's pool claim must survive"
        );
    }

    #[tokio::test]
    async fn pool_unlock_reports_a_foreign_claim_as_contended_without_force() {
        let rrid = "SUSE:Maintenance:1:1";
        let conn = MockConnection::new("h1").with_file(POOL_LOCK_PATH, foreign_pool_claim());
        let mut h1 = target("h1", conn.clone());
        h1.set_rrid(rrid);
        let (mut session, buf) = session_with_targets(rrid, vec![h1]);

        let args = matches(&HostsUnlock, &["-p"]);
        HostsUnlock.call(&mut session, &args).await.unwrap();

        assert!(
            buf.contents().contains(
                "h1: pool claim held by alice since Tuesday, 14.11.2023 22:13 UTC; check \
                 list_locks (unlock --pool --force clears every selected host)"
            ),
            "{}",
            buf.contents()
        );
        assert!(conn.file_contents(POOL_LOCK_PATH).is_some());
    }

    #[test]
    fn a_hostile_pool_claim_owner_is_named_as_one_clean_bounded_line() {
        use mtui_types::fixtures::{hostile_inline, hostile_inline_shown};
        let owner = LockOwner {
            by: hostile_inline(80),
            since: "then".to_owned(),
            ..Default::default()
        };
        assert_eq!(
            UnlockKind::Pool.contended_label(&owner, "bob"),
            format!(
                "pool claim held by {} since then; check list_locks \
                 (unlock --pool --force clears every selected host)",
                hostile_inline_shown(80)
            )
        );
    }

    /// The pool claim's unnamed-owner fallback (the claim line was never read).
    /// Uncovered before #521: with no owner to name it draws no inference to
    /// hedge, so all it owes is the `list_locks`-first steer and `--force`'s
    /// whole-group scope.
    #[test]
    fn pool_contended_label_without_an_owner_names_it_and_scopes_the_force_remedy() {
        let line = UnlockKind::Pool.contended_label(&LockOwner::default(), "bob");
        assert!(
            line.contains("pool claim held by an unknown owner"),
            "{line}"
        );
        assert!(line.contains("list_locks"), "{line}");
        assert!(
            line.contains("unlock --pool --force clears every selected host"),
            "{line}"
        );
    }

    #[tokio::test]
    async fn pool_unlock_reports_a_real_failure_without_timing_out() {
        // Exercises `verdict`'s `--pool` wording; no wedge involved.
        let rrid = "SUSE:Maintenance:1:1";
        let conn = MockConnection::new("broken")
            .with_file(POOL_LOCK_PATH, own_pool_claim(rrid))
            .failing_sftp_remove();
        let mut broken = target("broken", conn.clone());
        broken.set_rrid(rrid);
        let (mut session, buf) = session_with_targets(rrid, vec![broken]);

        let args = matches(&HostsUnlock, &["-p"]);
        let err = HostsUnlock.call(&mut session, &args).await.unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("pool unlock failed on: broken")),
            "{err}"
        );
        assert!(
            buf.contents().contains("broken: FAILED"),
            "{}",
            buf.contents()
        );
    }

    #[tokio::test]
    async fn pool_unlock_is_bounded_when_a_host_wedges() {
        // Mutation to catch: dropping `bounded_unlock`'s `timeout` wrapper must
        // hang this past its own 5s guard, not pass silently.
        let (mut session, buf) = session_with_targets(
            "SUSE:Maintenance:1:1",
            vec![target(
                "dead",
                MockConnection::new("dead").with_sftp_session_delay(Duration::from_secs(3600)),
            )],
        );

        let args = matches(&HostsUnlock, &["-p"]);
        let err = testkit::with_shrunk_budget(50, async {
            tokio::time::timeout(
                Duration::from_secs(5),
                HostsUnlock.call(&mut session, &args),
            )
            .await
            .expect("pool unlock must return despite the wedged host")
            .expect_err("a host that never answered must not report success")
        })
        .await;

        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("dead")),
            "{err}"
        );
        let out = buf.contents();
        assert!(!out.contains("pool claim removed on"), "{out}");
        assert!(
            out.contains("dead: pool claim release not confirmed"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn pool_unlock_timeout_names_only_the_wedged_host() {
        // `healthy` needs both the seeded `POOL_LOCK_PATH` and a matching RRID,
        // or `is_locked()` short-circuits to `Ok(false)` before any wedge and the
        // "really removed" half asserts nothing.
        let rrid = "SUSE:Maintenance:1:1";
        let healthy_conn =
            MockConnection::new("healthy").with_file(POOL_LOCK_PATH, own_pool_claim(rrid));
        let mut healthy = target("healthy", healthy_conn.clone());
        healthy.set_rrid(rrid);
        let dead = target(
            "dead",
            MockConnection::new("dead").with_sftp_session_delay(Duration::from_secs(3600)),
        );
        let (mut session, buf) = session_with_targets(rrid, vec![dead, healthy]);

        let args = matches(&HostsUnlock, &["-p"]);
        let err = testkit::with_shrunk_budget(50, async {
            tokio::time::timeout(
                Duration::from_secs(5),
                HostsUnlock.call(&mut session, &args),
            )
            .await
            .expect("pool unlock must return despite the wedged host")
            .expect_err("a wedged host must not report success")
        })
        .await;

        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("dead")),
            "{err}"
        );
        assert!(
            !matches!(&err, CommandError::Other(m) if m.contains("healthy")),
            "the host whose claim really released must not be named as timed out: {err}"
        );
        let out = buf.contents();
        assert!(
            out.contains("dead: pool claim release not confirmed"),
            "{out}"
        );
        assert!(out.contains("healthy: pool claim removed"), "{out}");
        assert!(
            healthy_conn.file_contents(POOL_LOCK_PATH).is_none(),
            "the reachable host's pool claim was still removed"
        );
    }

    #[test]
    fn complete_offers_host_names() {
        let (session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        assert_eq!(
            HostsUnlock.complete(&session, "h", "unlock h"),
            vec!["h1".to_owned()]
        );
    }
}
