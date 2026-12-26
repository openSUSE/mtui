//! Leases on the remote locks this process holds.
//!
//! A leased lockfile carries `lease=<instance>` as its comment's last word (see
//! [`leased_comment`](super::locks::leased_comment)) and stays live while its
//! modification time is renewed. One [`LeaseKeeper`] per process renews every
//! leased lock and claim it holds: every [`cadence`](LeaseKeeper::cadence) it
//! re-reads each registered file, keeps the ones still ours, and runs one
//! `touch -c -m` per host, so the host stamps its own clock and no byte of the
//! line is ever rewritten.
//!
//! The keeper owns its own connection per host, outside every session,
//! template and update lock, so a long operation keeps renewing; it closes it
//! once the host holds nothing of this process's.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::time::Duration;

use futures::StreamExt;
use mtui_config::{Config, DEFAULT_LOCK_LEASE_AGE};
use tokio::time::Instant;

use super::locks::{LockKind, RemoteLock, pool_rrid_of};
use crate::connection::{CommandTimeout, Connection};
use crate::error::{HostError, Result};

static PROCESS_KEEPER: OnceLock<LeaseKeeper> = OnceLock::new();

/// Consecutive renewals that find a registered lockfile missing before it is
/// reported: one is a reboot's wipe of `/var/lock` being re-taken.
const MISSING_TICKS_WARN: u32 = 2;

/// Starts leasing for this process as `instance`, unless `[lock] lease_age`
/// is `0`. Later calls change nothing.
pub fn init(instance: &str, config: &Config) {
    if let Some(keeper) = LeaseKeeper::new(instance, config) {
        let _ = PROCESS_KEEPER.set(keeper);
    }
}

/// This process's keeper, when [`init`] enabled leasing.
#[must_use]
pub fn current() -> Option<LeaseKeeper> {
    PROCESS_KEEPER.get().cloned()
}

/// The lease length a lock judges leased lines by, and the bound on its
/// host-clock read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReaderTiming {
    pub(crate) lease_age: u64,
    pub(crate) budget: Duration,
}

impl ReaderTiming {
    fn of(lease_age: u64, config: &Config) -> Self {
        let cadence = (lease_age / 5).max(1);
        Self {
            lease_age,
            budget: Duration::from_secs(cadence.min(config.connect_timeout.max(1))),
        }
    }

    /// A command timeout well past [`budget`](Self::budget), so the outer
    /// timeout always fires first and no keep-waiting prompt is ever raised.
    pub(crate) fn command_timeout(self) -> CommandTimeout {
        CommandTimeout::from_secs(self.budget.as_secs().max(1) * 4)
    }
}

/// The timing a lock without a keeper judges leased lines by: `[lock]
/// lease_age`, or [`DEFAULT_LOCK_LEASE_AGE`] when leasing is off here.
pub(crate) fn reader_timing(config: &Config) -> ReaderTiming {
    let lease_age = match config.lock_lease_age {
        0 => DEFAULT_LOCK_LEASE_AGE,
        secs => secs,
    };
    ReaderTiming::of(lease_age, config)
}

/// Whose a registered lockfile must still be for the keeper to renew it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LeaseOwner {
    /// An operation lock: this user, leased by this instance.
    Instance(String),
    /// A pool claim: this user, claimed for this RRID (any RRID when empty).
    Rrid(String),
}

/// One lockfile a lock asked the keeper to renew.
#[derive(Debug, Clone)]
pub(crate) struct Registration {
    pub(crate) path: PathBuf,
    pub(crate) kind: LockKind,
    pub(crate) user: String,
    pub(crate) owner: LeaseOwner,
}

impl Registration {
    fn owns(&self, line: &RemoteLock) -> bool {
        line.user == self.user
            && match &self.owner {
                LeaseOwner::Instance(instance) => line.lease_instance() == Some(instance.as_str()),
                LeaseOwner::Rrid(rrid) => rrid.is_empty() || pool_rrid_of(&line.comment) == *rrid,
            }
    }
}

/// A registration with the renewals in a row that found its file missing.
struct Entry {
    reg: Registration,
    missing_ticks: u32,
}

/// Whether a host's `touch` can renew a lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Leasable {
    /// Not yet probed, or the probe got no answer.
    Unprobed,
    /// `touch` renewed the first lockfile registered on the host.
    Yes,
    /// `touch` exited non-zero: locks on this host are written unleased.
    No,
}

struct Health {
    leasable: Leasable,
    last_renewed: Instant,
    warned: bool,
    alarmed: bool,
}

struct HostSlot {
    host: String,
    conn: tokio::sync::Mutex<Box<dyn Connection>>,
    regs: Mutex<HashMap<u64, Entry>>,
    health: Mutex<Health>,
}

impl HostSlot {
    fn regs(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Entry>> {
        self.regs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn health(&self) -> std::sync::MutexGuard<'_, Health> {
        self.health.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct Inner {
    instance: String,
    timing: ReaderTiming,
    max_parallel: usize,
    /// Lock order: `hosts` before any slot's `regs`.
    hosts: Mutex<HashMap<String, Arc<HostSlot>>>,
    /// Hosts whose `touch` cannot renew; kept apart so the verdict outlives
    /// their slot.
    unleasable: Mutex<HashSet<String>>,
    supervisor: Mutex<Option<tokio::task::AbortHandle>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(task) = self
            .supervisor
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            task.abort();
        }
    }
}

/// Renews the leases of the remote locks this process holds.
///
/// Cloning shares one registry.
#[derive(Clone)]
pub struct LeaseKeeper(Arc<Inner>);

impl std::fmt::Debug for LeaseKeeper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LeaseKeeper")
            .field("instance", &self.0.instance)
            .field("lease_age", &self.0.timing.lease_age)
            .finish_non_exhaustive()
    }
}

impl LeaseKeeper {
    /// A keeper leasing as `instance` per `config`, or `None` when
    /// `[lock] lease_age` is `0`.
    #[must_use]
    pub fn new(instance: impl Into<String>, config: &Config) -> Option<Self> {
        if config.lock_lease_age == 0 {
            return None;
        }
        Some(Self(Arc::new(Inner {
            instance: instance.into(),
            timing: ReaderTiming::of(config.lock_lease_age, config),
            max_parallel: usize::try_from(config.max_parallel)
                .unwrap_or(usize::MAX)
                .max(1),
            hosts: Mutex::new(HashMap::new()),
            unleasable: Mutex::new(HashSet::new()),
            supervisor: Mutex::new(None),
        })))
    }

    /// The instance id written into this process's lease tokens.
    #[must_use]
    pub fn instance(&self) -> &str {
        &self.0.instance
    }

    /// How long a lease lives without renewal, in seconds.
    #[must_use]
    pub fn lease_age(&self) -> u64 {
        self.0.timing.lease_age
    }

    /// The interval between renewals: a fifth of the lease.
    #[must_use]
    pub fn cadence(&self) -> Duration {
        Duration::from_secs((self.0.timing.lease_age / 5).max(1))
    }

    /// The bound on one host's renewal, and on a lock's host-clock read.
    #[must_use]
    pub fn budget(&self) -> Duration {
        self.0.timing.budget
    }

    pub(crate) fn reader_timing(&self) -> ReaderTiming {
        self.0.timing
    }

    fn hosts(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<HostSlot>>> {
        self.0.hosts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn unleasable_set(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.0
            .unleasable
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether `host` was found unable to renew a lease.
    pub(crate) fn unleasable(&self, host: &str) -> bool {
        self.unleasable_set().contains(host)
    }

    /// Registers lock `id`'s lockfile on `conn`'s host for renewal.
    ///
    /// The first registration on a host renews it at once: a host whose `touch`
    /// fails is then [`Leasable::No`] and nothing is registered; a transport
    /// failure keeps the registration for the ticks to retry.
    pub(crate) async fn register(
        &self,
        conn: &dyn Connection,
        id: u64,
        reg: Registration,
    ) -> Leasable {
        let host = conn.hostname().to_owned();
        if self.unleasable(&host) {
            return Leasable::No;
        }
        let path = reg.path.clone();
        let slot = {
            let mut hosts = self.hosts();
            let slot = Arc::clone(hosts.entry(host.clone()).or_insert_with(|| {
                let mut own = conn.clone_detached();
                own.set_command_timeout(self.0.timing.command_timeout());
                Arc::new(HostSlot {
                    host: host.clone(),
                    conn: tokio::sync::Mutex::new(own),
                    regs: Mutex::new(HashMap::new()),
                    health: Mutex::new(Health {
                        leasable: Leasable::Unprobed,
                        last_renewed: Instant::now(),
                        warned: false,
                        alarmed: false,
                    }),
                })
            }));
            slot.regs().insert(
                id,
                Entry {
                    reg,
                    missing_ticks: 0,
                },
            );
            slot
        };
        if slot.health().leasable == Leasable::Unprobed {
            let touched = tokio::time::timeout(self.budget(), async {
                slot.conn.lock().await.run(&touch_command([&path])).await
            })
            .await;
            match touched {
                Ok(Ok(log)) if log.exitcode == 0 => {
                    let mut health = slot.health();
                    health.leasable = Leasable::Yes;
                    health.last_renewed = Instant::now();
                }
                Ok(Ok(log)) => {
                    tracing::warn!(
                        host = %slot.host, exit = log.exitcode,
                        "touch cannot renew a lease here; its locks are written unleased"
                    );
                    self.unleasable_set().insert(host.clone());
                    self.deregister(&host, id);
                    return Leasable::No;
                }
                _ => {}
            }
        }
        self.spawn_supervisor();
        slot.health().leasable
    }

    /// Stops renewing lock `id`'s lockfile on `host`, and lets go of the host
    /// once nothing of this process's is left on it.
    pub(crate) fn deregister(&self, host: &str, id: u64) {
        let dropped = {
            let mut hosts = self.hosts();
            let Some(slot) = hosts.get(host) else {
                return;
            };
            let mut regs = slot.regs();
            regs.remove(&id);
            let empty = regs.is_empty();
            drop(regs);
            if empty { hosts.remove(host) } else { None }
        };
        if let Some(slot) = dropped {
            self.close(slot);
        }
    }

    /// Closes a dropped host's connection in the background, within the budget;
    /// without a runtime the connection is just dropped.
    fn close(&self, slot: Arc<HostSlot>) {
        let budget = self.budget();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ =
                    tokio::time::timeout(budget, async { slot.conn.lock().await.close().await })
                        .await;
            });
        }
    }

    /// Whether `line`, read from `path` on `host`, is one this keeper renews.
    pub(crate) fn renews(&self, host: &str, path: &Path, line: &RemoteLock) -> bool {
        self.hosts().get(host).is_some_and(|slot| {
            slot.regs()
                .values()
                .any(|entry| entry.reg.path == path && entry.reg.owns(line))
        })
    }

    /// Whether lock `id` is registered on `host`.
    #[cfg(test)]
    pub(crate) fn is_registered(&self, host: &str, id: u64) -> bool {
        self.hosts()
            .get(host)
            .is_some_and(|slot| slot.regs().contains_key(&id))
    }

    /// How many hosts the keeper holds a connection to.
    #[cfg(test)]
    pub(crate) fn host_count(&self) -> usize {
        self.hosts().len()
    }

    /// Starts the renewal loop unless one is running; a loop whose runtime
    /// ended is replaced.
    fn spawn_supervisor(&self) {
        let mut supervisor = self
            .0
            .supervisor
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if supervisor.as_ref().is_some_and(|task| !task.is_finished()) {
            return;
        }
        let weak: Weak<Inner> = Arc::downgrade(&self.0);
        let cadence = self.cadence();
        let task = tokio::spawn(async move {
            loop {
                tokio::time::sleep(cadence).await;
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let keeper = LeaseKeeper(inner);
                // Its own task, so a panicking renewal costs one tick, not the loop.
                if let Err(e) = tokio::spawn(async move { keeper.renew_all().await }).await {
                    tracing::error!(error = %e, "lease renewal failed; retrying next tick");
                }
            }
        });
        *supervisor = Some(task.abort_handle());
    }

    /// Renews every host once, each under its own budget and at most
    /// `max_parallel` at a time, so a hung host delays no other; then lets go
    /// of hosts left holding nothing.
    pub(crate) async fn renew_all(&self) {
        let slots: Vec<Arc<HostSlot>> = self.hosts().values().cloned().collect();
        let budget = self.budget();
        let lease_age = self.lease_age();
        futures::stream::iter(slots)
            .map(|slot| async move {
                let outcome = tokio::time::timeout(budget, renew_host(&slot)).await;
                record(&slot, outcome, lease_age);
            })
            .buffer_unordered(self.0.max_parallel)
            .collect::<()>()
            .await;
        let dropped: Vec<Arc<HostSlot>> = {
            let mut hosts = self.hosts();
            let empty: Vec<String> = hosts
                .iter()
                .filter(|(_, slot)| slot.regs().is_empty())
                .map(|(host, _)| host.clone())
                .collect();
            empty.iter().filter_map(|h| hosts.remove(h)).collect()
        };
        for slot in dropped {
            self.close(slot);
        }
    }
}

/// `touch -c -m -- <paths>`: stamps the host's clock on files that exist,
/// creating none. Each path is shell-quoted.
fn touch_command<'a>(paths: impl IntoIterator<Item = &'a PathBuf>) -> String {
    let mut words = vec![
        "touch".to_owned(),
        "-c".to_owned(),
        "-m".to_owned(),
        "--".to_owned(),
    ];
    words.extend(paths.into_iter().map(|p| p.to_string_lossy().into_owned()));
    mtui_types::shellquote::quote_args(&words)
}

/// One host's renewal: drops the registrations whose line is no longer ours,
/// then touches the rest.
async fn renew_host(slot: &HostSlot) -> Result<()> {
    let regs: Vec<(u64, Registration)> = slot
        .regs()
        .iter()
        .map(|(id, entry)| (*id, entry.reg.clone()))
        .collect();
    if regs.is_empty() {
        return Ok(());
    }
    let mut conn = slot.conn.lock().await;
    let mut ours = BTreeSet::new();
    for (id, reg) in regs {
        match conn.sftp_open(&reg.path).await {
            Ok(bytes) => {
                if let Some(entry) = slot.regs().get_mut(&id) {
                    entry.missing_ticks = 0;
                }
                let line = std::str::from_utf8(&bytes)
                    .ok()
                    .and_then(|text| RemoteLock::from_lockfile(text.lines().next()?).ok());
                if line.as_ref().is_some_and(|line| reg.owns(line)) {
                    ours.insert(reg.path);
                } else {
                    tracing::error!(
                        host = %slot.host, path = %reg.path.display(),
                        "hold lost: the {} is no longer ours; no longer renewing it",
                        reg.kind.label()
                    );
                    slot.regs().remove(&id);
                }
            }
            // A reboot wiped /var/lock and the lock re-takes it; a reap or an
            // `unlock --force` elsewhere looks the same, so a lasting gap is reported.
            Err(HostError::SftpNotFound { .. }) => {
                let ticks = slot.regs().get_mut(&id).map(|entry| {
                    entry.missing_ticks += 1;
                    entry.missing_ticks
                });
                if ticks == Some(MISSING_TICKS_WARN) {
                    tracing::warn!(
                        host = %slot.host, path = %reg.path.display(),
                        "the {} has been missing for {MISSING_TICKS_WARN} renewals: \
                         removed by someone else, or not re-taken since a reboot",
                        reg.kind.label()
                    );
                }
            }
            Err(e) => return Err(e),
        }
    }
    if ours.is_empty() {
        return Ok(());
    }
    let log = conn.run(&touch_command(&ours)).await?;
    if log.exitcode == 0 {
        Ok(())
    } else {
        Err(HostError::Transport {
            host: slot.host.clone(),
            reason: format!("touch exited {}", log.exitcode),
        })
    }
}

/// Folds one renewal's outcome into the host's health: the first failure
/// warns, and a gap past half the lease is an error, once each.
fn record(
    slot: &HostSlot,
    outcome: std::result::Result<Result<()>, tokio::time::error::Elapsed>,
    lease_age: u64,
) {
    let mut health = slot.health();
    let error = match outcome {
        Ok(Ok(())) => {
            health.last_renewed = Instant::now();
            health.warned = false;
            health.alarmed = false;
            return;
        }
        Ok(Err(e)) => e.to_string(),
        Err(_) => "timed out".to_owned(),
    };
    if !health.warned {
        health.warned = true;
        tracing::warn!(host = %slot.host, %error, "lease renewal failed; retrying every tick");
    }
    let gap = health.last_renewed.elapsed().as_secs();
    if gap > lease_age / 2 && !health.alarmed {
        health.alarmed = true;
        tracing::error!(
            host = %slot.host, %error, gap,
            "leases not renewed for {gap}s; they expire after {lease_age}s"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::connection::MockConnection;
    use crate::target::locks::{POOL_LOCK_PATH, TARGET_LOCK_PATH};
    use crate::target::test_support::{capture_events, cfg};

    const NOW: u64 = 1_700_000_000;
    const ME: &str = "inst01";

    fn keeper() -> LeaseKeeper {
        LeaseKeeper::new(ME, &cfg()).unwrap()
    }

    #[test]
    fn a_process_with_leasing_off_still_judges_leases_at_the_default_length() {
        let mut off = cfg();
        off.lock_lease_age = 0;
        let timing = reader_timing(&off);
        assert_eq!(timing.lease_age, DEFAULT_LOCK_LEASE_AGE);
        let mut on = off.clone();
        on.lock_lease_age = DEFAULT_LOCK_LEASE_AGE;
        assert_eq!(timing, reader_timing(&on));
    }

    fn op_reg() -> Registration {
        Registration {
            path: PathBuf::from(TARGET_LOCK_PATH),
            kind: LockKind::Op,
            user: "testuser".to_owned(),
            owner: LeaseOwner::Instance(ME.to_owned()),
        }
    }

    fn pool_reg() -> Registration {
        Registration {
            path: PathBuf::from(POOL_LOCK_PATH),
            kind: LockKind::Pool,
            user: "testuser".to_owned(),
            owner: LeaseOwner::Rrid("SUSE:Maintenance:1:2".to_owned()),
        }
    }

    fn held(name: &str) -> MockConnection {
        MockConnection::new(name)
            .with_host_time(NOW)
            .with_file(TARGET_LOCK_PATH, format!("1:testuser:1:lease={ME}"))
            .with_mtime(TARGET_LOCK_PATH, NOW - 100)
            .with_file(
                POOL_LOCK_PATH,
                format!("1:testuser:1:mtui pool SUSE:Maintenance:1:2 [x] lease={ME}"),
            )
            .with_mtime(POOL_LOCK_PATH, NOW - 100)
    }

    fn touches(conn: &MockConnection) -> Vec<String> {
        conn.commands()
            .into_iter()
            .filter(|c| c.starts_with("touch "))
            .collect()
    }

    #[test]
    fn a_zero_lease_age_disables_leasing() {
        let mut config = cfg();
        config.lock_lease_age = 0;
        assert!(LeaseKeeper::new(ME, &config).is_none());
        assert_eq!(keeper().cadence(), Duration::from_secs(180));
    }

    #[tokio::test]
    async fn a_tick_touches_only_the_lines_still_ours_and_drops_a_lost_hold() {
        let conn = held("h1");
        let k = keeper();
        assert_eq!(k.register(&conn, 1, op_reg()).await, Leasable::Yes);
        assert_eq!(k.register(&conn, 2, pool_reg()).await, Leasable::Yes);
        conn.clone()
            .sftp_write(
                Path::new(POOL_LOCK_PATH),
                b"1:alice:1:mtui pool SUSE:Maintenance:1:2 [x] lease=other1",
                false,
            )
            .await
            .unwrap();
        conn.set_host_time(NOW + 180);

        let events = capture_events(k.renew_all()).await;

        assert_eq!(
            touches(&conn).last().unwrap(),
            &format!("touch -c -m -- {TARGET_LOCK_PATH}")
        );
        assert_eq!(conn.mtime_of(TARGET_LOCK_PATH), Some(NOW + 180));
        assert_eq!(
            conn.mtime_of(POOL_LOCK_PATH),
            Some(NOW - 100),
            "not renewed"
        );
        assert!(events.contains("hold lost"), "{events}");
        assert!(k.is_registered("h1", 1));
        assert!(
            !k.is_registered("h1", 2),
            "a lost hold is no longer renewed"
        );
    }

    #[tokio::test]
    async fn a_line_whose_user_reads_as_ours_only_once_cleaned_is_not_renewed() {
        let conn = held("h1");
        let k = keeper();
        assert_eq!(k.register(&conn, 1, op_reg()).await, Leasable::Yes);
        conn.clone()
            .sftp_write(
                Path::new(TARGET_LOCK_PATH),
                format!("1:test\u{200b}user:1:lease={ME}").as_bytes(),
                false,
            )
            .await
            .unwrap();
        conn.set_host_time(NOW + 180);

        let events = capture_events(k.renew_all()).await;

        assert!(events.contains("hold lost"), "{events}");
        assert!(!k.is_registered("h1", 1));
        assert_ne!(conn.mtime_of(TARGET_LOCK_PATH), Some(NOW + 180), "renewed");
    }

    #[tokio::test]
    async fn a_missing_lockfile_keeps_its_registration() {
        let conn = held("h1");
        let k = keeper();
        k.register(&conn, 1, op_reg()).await;
        conn.clone()
            .sftp_remove(Path::new(TARGET_LOCK_PATH))
            .await
            .unwrap();
        let before = touches(&conn).len();

        k.renew_all().await;

        assert!(k.is_registered("h1", 1));
        assert_eq!(touches(&conn).len(), before, "nothing left to touch");
    }

    #[tokio::test(start_paused = true)]
    async fn a_hung_host_delays_no_other() {
        let hung = held("hung").with_run_delay(Duration::from_secs(3600));
        let fine = held("fine");
        let k = keeper();
        k.register(&hung, 1, op_reg()).await;
        k.register(&fine, 2, op_reg()).await;
        fine.set_host_time(NOW + 180);

        let started = Instant::now();
        k.renew_all().await;

        assert!(started.elapsed() <= k.budget(), "{:?}", started.elapsed());
        assert_eq!(fine.mtime_of(TARGET_LOCK_PATH), Some(NOW + 180));
    }

    #[tokio::test(start_paused = true)]
    async fn renewal_continues_while_a_long_command_runs() {
        let gate = Arc::new(tokio::sync::Notify::new());
        let conn = held("h1").with_blocking_command("sleep 7200", Arc::clone(&gate));
        let k = keeper();
        k.register(&conn, 1, op_reg()).await;
        let mut session = conn.clone();
        let long = tokio::spawn(async move { session.run("sleep 7200").await });

        conn.set_host_time(NOW + 400);
        tokio::time::sleep(k.cadence() * 2 + Duration::from_secs(1)).await;

        assert!(!long.is_finished());
        assert!(touches(&conn).len() >= 3, "{:?}", touches(&conn));
        assert_eq!(conn.mtime_of(TARGET_LOCK_PATH), Some(NOW + 400));
        let on_session = conn.commands_on(conn.conn_id());
        assert_eq!(
            on_session,
            vec!["sleep 7200".to_owned()],
            "the keeper has its own connection"
        );
        gate.notify_one();
        long.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn the_keeper_dials_a_transport_of_its_own() {
        let conn = held("h1");
        let k = keeper();
        k.register(&conn, 1, op_reg()).await;
        assert_eq!(
            conn.detached_clones(),
            1,
            "not a clone sharing the target's session"
        );
    }

    /// Lets the connection close the keeper spawned run.
    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn the_last_deregistration_drops_the_host_and_closes_its_connection() {
        let conn = held("h1");
        let k = keeper();
        k.register(&conn, 1, op_reg()).await;
        k.register(&conn, 2, pool_reg()).await;
        k.deregister("h1", 1);
        assert_eq!(k.host_count(), 1);
        settle().await;
        assert!(!conn.is_closed());
        k.deregister("h1", 2);
        assert_eq!(k.host_count(), 0);
        settle().await;
        assert!(conn.is_closed(), "its connection is closed");
    }

    #[tokio::test]
    async fn a_lost_hold_that_empties_a_host_drops_it() {
        let conn = held("h1");
        let k = keeper();
        k.register(&conn, 2, pool_reg()).await;
        conn.clone()
            .sftp_write(
                Path::new(POOL_LOCK_PATH),
                b"1:alice:1:mtui pool SUSE:Maintenance:1:2 [x]",
                false,
            )
            .await
            .unwrap();
        k.renew_all().await;
        assert_eq!(k.host_count(), 0);
        settle().await;
        assert!(conn.is_closed());
    }

    #[tokio::test]
    async fn an_unleasable_host_is_remembered_without_a_slot() {
        let conn = held("h1").with_failing_touch();
        let k = keeper();
        assert_eq!(k.register(&conn, 1, op_reg()).await, Leasable::No);
        assert_eq!(k.host_count(), 0);
        assert!(k.unleasable("h1"));
        assert_eq!(k.register(&conn, 2, pool_reg()).await, Leasable::No);
        assert_eq!(touches(&conn).len(), 1, "probed once");
    }

    #[test]
    fn a_dead_supervisor_is_respawned_by_the_next_registration() {
        let conn = held("h1");
        let k = keeper();
        let first = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        first.block_on(k.register(&conn, 1, op_reg()));
        drop(first);
        let probed = touches(&conn).len();
        let second = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        second.block_on(async {
            k.register(&conn, 2, pool_reg()).await;
            tokio::time::sleep(k.cadence() + Duration::from_secs(1)).await;
        });
        assert!(touches(&conn).len() > probed, "{:?}", touches(&conn));
    }

    #[tokio::test(start_paused = true)]
    async fn a_panicking_renewal_does_not_stop_later_ticks() {
        let touch = format!("touch -c -m -- {TARGET_LOCK_PATH}");
        let conn = held("h1").with_panic_on_run(touch.clone(), 2);
        let k = keeper();
        k.register(&conn, 1, op_reg()).await;
        conn.set_host_time(NOW + 400);
        tokio::time::sleep(k.cadence() * 2 + Duration::from_secs(1)).await;
        assert!(touches(&conn).len() >= 3, "{:?}", touches(&conn));
        assert_eq!(conn.mtime_of(TARGET_LOCK_PATH), Some(NOW + 400));
    }

    #[tokio::test]
    async fn a_lockfile_missing_for_two_ticks_is_warned_once_and_kept() {
        let conn = held("h1");
        let k = keeper();
        k.register(&conn, 1, op_reg()).await;
        conn.clone()
            .sftp_remove(Path::new(TARGET_LOCK_PATH))
            .await
            .unwrap();
        let events = capture_events(async {
            for _ in 0..3 {
                k.renew_all().await;
            }
        })
        .await;
        assert_eq!(
            events.matches("missing for 2 renewals").count(),
            1,
            "{events}"
        );
        assert!(k.is_registered("h1", 1));
    }

    #[tokio::test]
    async fn a_lockfile_back_between_misses_is_not_reported() {
        let conn = held("h1");
        let line = conn.file_contents(TARGET_LOCK_PATH).unwrap();
        let k = keeper();
        k.register(&conn, 1, op_reg()).await;
        let mut handle = conn.clone();
        let events = capture_events(async {
            handle
                .sftp_remove(Path::new(TARGET_LOCK_PATH))
                .await
                .unwrap();
            k.renew_all().await;
            handle
                .sftp_write(Path::new(TARGET_LOCK_PATH), &line, false)
                .await
                .unwrap();
            k.renew_all().await;
            handle
                .sftp_remove(Path::new(TARGET_LOCK_PATH))
                .await
                .unwrap();
            k.renew_all().await;
        })
        .await;
        assert!(!events.contains("missing for"), "{events}");
    }

    #[test]
    fn touch_paths_are_shell_quoted() {
        let odd = PathBuf::from("/tmp/a b;c");
        let words = shlex::split(&touch_command([&odd])).unwrap();
        assert_eq!(words, ["touch", "-c", "-m", "--", "/tmp/a b;c"]);
        assert_eq!(
            touch_command([&PathBuf::from(TARGET_LOCK_PATH)]),
            format!("touch -c -m -- {TARGET_LOCK_PATH}")
        );
    }
}
