//! The read-only host health check behind `check_hosts`.
//!
//! Every probe is a query: the check takes neither the operation lock nor a
//! pool claim, writes no history row, records nothing in the host log, and
//! changes no package or repository. The zypper probes run last and hold the
//! ZYpp lock, which mtui's update script does not wait for, so each is sent
//! only after a fresh read of the host's operation lock finds no other
//! session's, and runs under the host's `timeout` where it has one; a
//! transaction starting within one probe's window can still collide.
//!
//! A check that does not apply to a host (no systemd on SLE 11) is not sent
//! and is listed as not checked; it does not make the host unknown.
//!
//! A probe is read only where the repository holds evidence for its result: a
//! parser already relied on elsewhere, a documented format, or a capture in
//! `tests/fixtures/check_hosts/PROVENANCE.md`. Anything else, and any probe
//! that failed, timed out or gave output that is not one of the shapes below,
//! is [`Status::Unknown`], never [`Status::Ok`].

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::Duration;

use mtui_types::enums::TargetState;
use mtui_types::hostlog::CommandLog;
use mtui_types::rrid::RequestReviewID;
use mtui_types::sanitize::{self, one_line};
use mtui_types::shellquote::quote_args;
use mtui_types::zypper::{ZYPPER_EXIT_INF_REBOOT_NEEDED, ZYPPER_EXIT_ZYPP_LOCKED};
use tokio_util::sync::CancellationToken;

use super::actions::boxed;
use super::hostgroup::HostsGroup;
use super::locks::{LockOwner, LockRow, lock_holder_phrase};
use super::package_querier::{RPM_QUERY, not_installed_name};
use super::repo_manager::is_issue_alias;
use super::{Target, removal};
use crate::connection::NO_EXIT_CODE;

/// Wall-clock bound on one probe, or one operation lock read, on one host. A
/// host that hits it is sent no further probe, so the worst case per host is
/// seven probes and three lock reads each just under the bound (about ten
/// minutes). A probe cut off at the bound may still be running on the host,
/// unless it is a zypper probe on a host with `timeout`, which kills it first.
pub const PROBE_LIMIT: Duration = Duration::from_secs(60);

/// When `timeout` sends a zypper probe SIGTERM on a host that has it. It
/// sends SIGKILL [`REMOTE_KILL_AFTER`] later, both short of [`PROBE_LIMIT`],
/// so zypper does not outlive mtui's wait; that the ZYpp lock is then free is
/// not verified on a host.
const REMOTE_LIMIT: Duration = Duration::from_secs(50);

/// The grace between `timeout`'s SIGTERM and its SIGKILL. The long
/// `--kill-after` form is the one coreutils' NEWS documents (since 8.5; SLE
/// 11-SP4 has 8.12).
const REMOTE_KILL_AFTER: Duration = Duration::from_secs(5);

/// GNU `timeout`'s exit code when it stopped the command.
const TIMEOUT_EXIT: i32 = 124;

/// The packages every zypper host needs, all of them protected by the
/// removal guard.
const CORE_PACKAGES: &[&str] = &["rpm", "zypper", "glibc", "systemd", "bash"];

/// SLE 11's kernel flavours, which the removal guard's list lacks; the
/// health check accepts them as well.
const SLE11_KERNEL_FLAVOURS: &[&str] = &[
    "kernel-pae",
    "kernel-ppc64",
    "kernel-xen",
    "kernel-bigsmp",
    "kernel-trace",
    "kernel-ec2",
];

/// The directory libzypp keeps its `.repo` files in.
const REPOS_DIR: &str = "/etc/zypp/repos.d";

/// The `dependencies` probe's zypper arguments.
const VERIFY: &str = "-n --no-refresh verify --dry-run";

/// The `patches` probe's zypper arguments.
const LIST_PATCHES: &str = "-n --no-refresh lp";

/// The `reboot` probe's zypper arguments.
const NEEDS_REBOOTING: &str = "-n needs-rebooting";

/// Sets `$t` so that `$t zypper …` runs under [`REMOTE_LIMIT`] where the host
/// has `timeout`, and as plain zypper where it has not.
fn remote_bound() -> String {
    format!(
        "t=; if command -v timeout >/dev/null 2>&1; then t=\"timeout --kill-after={} {}\"; fi",
        REMOTE_KILL_AFTER.as_secs(),
        REMOTE_LIMIT.as_secs()
    )
}

/// A zypper probe, bounded on the host by [`remote_bound`].
fn zypper_probe(args: &str) -> String {
    // zypper is not the last command, so no shell execs it: the shell outlives
    // a SIGKILLed `timeout` and reports 137.
    format!(
        "LC_ALL=C sh -c '{}; $t zypper {args}; exit $?'",
        remote_bound()
    )
}

/// The `reboot` probe on a read-only root, in three [`SECTION_END`]-closed parts.
fn needs_rebooting_snapshot() -> String {
    format!(
        "LC_ALL=C sh -c '{}; $t zypper {NEEDS_REBOOTING} 2>&1; echo \"mtui: exit $?\"; \
         grep -E \" / \" /proc/self/mounts 2>&1; echo \"mtui: exit $?\"; \
         btrfs subvolume get-default / 2>&1; echo \"mtui: exit $?\"'",
        remote_bound()
    )
}

/// Closes each part of [`needs_rebooting_snapshot`]'s output, before its exit code.
const SECTION_END: &str = "mtui: exit ";

/// The progress lines zypper prints before its answer.
const ZYPPER_PROGRESS: &[&str] = &[
    "Loading repository data...",
    "Reading installed packages...",
];

/// The marker lines the `test_repositories` probe prints instead of a
/// listing; a section header starts with `[`, so neither can be forged by one.
const NO_REPO_DIR: &str = "mtui: no repository directory";
const NO_REPO_FILE: &str = "mtui: no repository file";

/// The unit types systemd names a unit with.
const UNIT_TYPES: &[&str] = &[
    "service",
    "socket",
    "device",
    "mount",
    "automount",
    "swap",
    "target",
    "path",
    "timer",
    "slice",
    "scope",
];

/// How many names a detail lists before it says how many more there are.
const NAMES_SHOWN: usize = 5;

/// Characters of host output a detail quotes.
const QUOTE_LIMIT: usize = 120;

/// One check's result, ordered from best to worst so a host's verdict is the
/// maximum of its checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Status {
    /// The check passed.
    Ok,
    /// Worth a look, but the host can be tested.
    Warn,
    /// The probe gave no readable answer.
    Unknown,
    /// The host is not fit for testing.
    Fail,
}

impl Status {
    /// The lower-case name printed and serialised.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Unknown => "unknown",
            Self::Fail => "fail",
        }
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The checks, in the order they run and print.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CheckName {
    /// The core, configured and kernel packages are installed.
    Packages,
    /// `/` has room for a transaction.
    RootSpace,
    /// No systemd unit failed.
    FailedUnits,
    /// No test repository is left configured.
    TestRepositories,
    /// zypper finds the installed packages' dependencies satisfied.
    Dependencies,
    /// No released patch is needed.
    Patches,
    /// No reboot, and on a read-only root no snapshot, is pending.
    Reboot,
}

impl CheckName {
    /// Every check, in run order.
    pub const ALL: [Self; 7] = [
        Self::Packages,
        Self::RootSpace,
        Self::FailedUnits,
        Self::TestRepositories,
        Self::Dependencies,
        Self::Patches,
        Self::Reboot,
    ];

    /// The snake-case name printed and serialised.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Packages => "packages",
            Self::RootSpace => "root_space",
            Self::FailedUnits => "failed_units",
            Self::TestRepositories => "test_repositories",
            Self::Dependencies => "dependencies",
            Self::Patches => "patches",
            Self::Reboot => "reboot",
        }
    }

    /// The checks whose probe runs zypper; they run last.
    const fn is_zypper(self) -> bool {
        matches!(self, Self::Dependencies | Self::Patches | Self::Reboot)
    }
}

impl fmt::Display for CheckName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One check's outcome on one host. `detail` quotes host output and must be
/// sanitised before it is printed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckResult {
    /// Which check.
    pub name: CheckName,
    /// Its result.
    pub status: Status,
    /// One line saying why.
    pub detail: String,
    /// The check never ran because of a cancel; its `unknown` is the
    /// cancel's, not the host's.
    pub stopped_by_cancel: bool,
}

/// Why a host ran no probe at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotChecked {
    /// The host is disabled.
    Disabled,
    /// The host has no connection.
    NotConnected,
    /// The host's base product maps to no known release.
    UnknownSystem(String),
    /// A YUM-family host; the checks are zypper's.
    Yum,
}

impl fmt::Display for NotChecked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disabled => f.write_str("not checked: the host is disabled"),
            Self::NotConnected => f.write_str("not checked: the host is not connected"),
            Self::UnknownSystem(name) => write!(
                f,
                "not checked: base product {:?} maps to no known release",
                one_line(name, Some(sanitize::QUOTE_LIMIT))
            ),
            Self::Yum => f.write_str("not checked: a YUM-family host, and the checks are zypper's"),
        }
    }
}

/// A check that does not apply to a host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotApplicable {
    /// Which check.
    pub name: CheckName,
    /// Why it does not apply.
    pub reason: &'static str,
}

/// One host's result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostHealth {
    /// The host.
    pub host: String,
    /// Set when the host ran no probe at all; `checks` is then empty.
    pub skipped: Option<NotChecked>,
    /// The checks that apply to the host, in run order.
    pub checks: Vec<CheckResult>,
    /// The checks that do not apply to the host.
    pub not_checked: Vec<NotApplicable>,
}

impl HostHealth {
    /// The worst status of the host's checks; [`Status::Unknown`] for a host
    /// that ran none. A check that does not apply does not count.
    #[must_use]
    pub fn verdict(&self) -> Status {
        if self.skipped.is_some() {
            return Status::Unknown;
        }
        self.checks
            .iter()
            .map(|c| c.status)
            .max()
            .unwrap_or(Status::Unknown)
    }
}

/// Every selected host's result, in the order the hosts were given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthReport {
    /// One entry per selected host.
    pub hosts: Vec<HostHealth>,
    /// The check stopped on a cancel; the checks it never ran are
    /// [`Status::Unknown`].
    pub cancelled: bool,
}

/// The site's part of the check, from `[target]`.
#[derive(Debug, Clone, Copy)]
pub struct HealthOptions<'a> {
    /// Packages required on top of the core set.
    pub required_packages: &'a [String],
    /// Free MiB on `/` below which `root_space` fails.
    pub min_root_free_mib: u64,
    /// The loaded update, whose own test repositories are not left over.
    pub loaded: Option<&'a RequestReviewID>,
}

/// Why `reboot` does not apply on a zypper without `needs-rebooting` (SLE 11's 1.6).
const NO_NEEDS_REBOOTING: &str = "zypper on this host has no needs-rebooting command";

/// What decides a host's probes and how their results read.
#[derive(Debug, Clone, Copy)]
struct ProbePlan {
    /// SLE 11, which has no systemd.
    sle11: bool,
    /// A read-only root, whose pending snapshot `reboot` also reads.
    transactional: bool,
}

impl ProbePlan {
    /// Why `check` does not apply to the host, if it does not.
    fn not_applicable(self, check: CheckName) -> Option<&'static str> {
        match check {
            CheckName::FailedUnits if self.sle11 => Some("SLE 11 has no systemd"),
            CheckName::Reboot if self.sle11 => Some(NO_NEEDS_REBOOTING),
            _ => None,
        }
    }
}

/// A probe's raw result on one host.
enum Probe {
    /// The command finished (possibly with mtui's `-1` sentinel).
    Ran(CommandLog),
    /// No answer within [`PROBE_LIMIT`].
    NoAnswer,
}

impl HostsGroup {
    /// Runs every check on `hosts`, each probe in parallel across them.
    ///
    /// `cancel` is consulted only between probes, never inside a fan-out;
    /// every check a cancel left unrun reads as not run.
    pub async fn check_health(
        &mut self,
        hosts: &[String],
        options: &HealthOptions<'_>,
        cancel: &CancellationToken,
    ) -> HealthReport {
        let mut results: Vec<HostHealth> = Vec::with_capacity(hosts.len());
        let mut plans: BTreeMap<String, ProbePlan> = BTreeMap::new();
        let mut seen = BTreeSet::new();
        for name in hosts.iter().filter(|n| seen.insert(n.as_str())) {
            let classified = match self.get(name) {
                Some(target) => classify(target),
                None => Err(NotChecked::NotConnected),
            };
            if let Ok(plan) = classified {
                plans.insert(name.clone(), plan);
            }
            let not_checked = classified
                .as_ref()
                .map(|plan| {
                    CheckName::ALL
                        .into_iter()
                        .filter_map(|name| {
                            plan.not_applicable(name)
                                .map(|reason| NotApplicable { name, reason })
                        })
                        .collect()
                })
                .unwrap_or_default();
            results.push(HostHealth {
                host: name.clone(),
                skipped: classified.err(),
                checks: Vec::new(),
                not_checked,
            });
        }

        let mut stopped: BTreeSet<String> = BTreeSet::new();
        let mut cancelled = false;
        for check in CheckName::ALL {
            cancelled = cancelled || cancel.is_cancelled();
            let due: BTreeMap<&String, ProbePlan> = if cancelled {
                BTreeMap::new()
            } else {
                plans
                    .iter()
                    .filter(|(name, plan)| {
                        !stopped.contains(*name) && plan.not_applicable(check).is_none()
                    })
                    .map(|(name, plan)| (name, *plan))
                    .collect()
            };
            // Re-read before each zypper probe, so a transaction that started
            // since the last one is seen.
            let gates = if check.is_zypper() {
                self.operation_lock_gates(&due.keys().map(|n| (*n).clone()).collect())
                    .await
            } else {
                BTreeMap::new()
            };
            let commands: BTreeMap<String, String> = due
                .iter()
                .filter(|(name, _)| !gates.contains_key(**name))
                .map(|(name, plan)| ((*name).clone(), command(check, *plan, options)))
                .collect();
            let mut probes = self.probe(&commands).await;
            for health in &mut results {
                let Some(plan) = plans.get(&health.host) else {
                    continue;
                };
                if plan.not_applicable(check).is_some() {
                    continue;
                }
                if let Some(gate) = gates.get(&health.host) {
                    if *gate == LockGate::NoAnswer {
                        stopped.insert(health.host.clone());
                    }
                    health.checks.push(CheckResult {
                        name: check,
                        status: Status::Unknown,
                        detail: gate.detail(),
                        stopped_by_cancel: false,
                    });
                    continue;
                }
                let probe = probes.remove(&health.host);
                let stopped_by_cancel = probe.is_none() && cancelled;
                let (status, detail) = match probe {
                    Some(Probe::Ran(log)) if log.exitcode == NO_EXIT_CODE => {
                        stopped.insert(health.host.clone());
                        (Status::Unknown, not_run_detail(&log))
                    }
                    Some(Probe::Ran(log)) if log.truncated => (
                        Status::Unknown,
                        "the output was cut off, so it is not read".to_owned(),
                    ),
                    Some(Probe::Ran(log)) => match judge(check, &log, *plan, options) {
                        Judged::Checked(status, detail) => (status, detail),
                        Judged::NotApplicable(reason) => {
                            health.not_checked.push(NotApplicable {
                                name: check,
                                reason,
                            });
                            continue;
                        }
                    },
                    Some(Probe::NoAnswer) => {
                        stopped.insert(health.host.clone());
                        (
                            Status::Unknown,
                            format!("no answer within {} s", PROBE_LIMIT.as_secs()),
                        )
                    }
                    None if cancelled => (Status::Unknown, "not run: cancelled".to_owned()),
                    None => (
                        Status::Unknown,
                        "not run: an earlier probe on this host gave no answer".to_owned(),
                    ),
                };
                health.checks.push(CheckResult {
                    name: check,
                    status,
                    detail,
                    stopped_by_cancel,
                });
            }
        }
        HealthReport {
            hosts: results,
            cancelled,
        }
    }

    /// Why each of `hosts` must not get a zypper probe, for the hosts where its
    /// operation lock says so; the lock file is only read, bounded by
    /// [`PROBE_LIMIT`].
    async fn operation_lock_gates(
        &mut self,
        hosts: &BTreeSet<String>,
    ) -> BTreeMap<String, LockGate> {
        if hosts.is_empty() {
            return BTreeMap::new();
        }
        let read = self
            .collect_fanout(
                "check_hosts",
                |t| hosts.contains(t.hostname()),
                |t| {
                    boxed(async move {
                        let user = t.lock_user();
                        Some(
                            match tokio::time::timeout(PROBE_LIMIT, t.try_lock_status(false)).await
                            {
                                Ok(Ok(row)) => lock_holder(&row, &user),
                                Ok(Err(e)) => Some(LockGate::Unread(e.to_string())),
                                Err(_) => Some(LockGate::NoAnswer),
                            },
                        )
                    })
                },
            )
            .await;
        gates_for(hosts, read)
    }

    /// Runs each host's command, bounded by [`PROBE_LIMIT`]; a host absent
    /// from `commands` is not touched.
    async fn probe(&mut self, commands: &BTreeMap<String, String>) -> BTreeMap<String, Probe> {
        if commands.is_empty() {
            return BTreeMap::new();
        }
        self.collect_fanout(
            "check_hosts",
            |t| commands.contains_key(t.hostname()),
            |t| {
                let cmd = commands.get(t.hostname()).cloned().unwrap_or_default();
                boxed(async move {
                    Some(
                        t.run_unlogged(&cmd, PROBE_LIMIT)
                            .await
                            .map_or(Probe::NoAnswer, Probe::Ran),
                    )
                })
            },
        )
        .await
    }
}

/// Each of `hosts`' gate from `read`, its lock read per host (`None` inside
/// for a lock that lets the probe through); a host with no read is gated too.
fn gates_for(
    hosts: &BTreeSet<String>,
    mut read: BTreeMap<String, Option<LockGate>>,
) -> BTreeMap<String, LockGate> {
    hosts
        .iter()
        .filter_map(|host| match read.remove(host) {
            Some(None) => None,
            Some(Some(gate)) => Some((host.clone(), gate)),
            None => Some((host.clone(), LockGate::NotRead)),
        })
        .collect()
}

/// Why a host's operation lock keeps the zypper probes off it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LockGate {
    /// Held by someone other than this session, or present but unparseable.
    Held {
        /// Who holds it, as a sentence's subject.
        holder: String,
        /// Whether it may be a stale lock that `unlock --force` removes; a template
        /// of this very process holds a live one.
        may_be_stale: bool,
    },
    /// The lock file could not be read.
    Unread(String),
    /// The lock file gave no answer within [`PROBE_LIMIT`].
    NoAnswer,
    /// The lock read left no result for the host.
    NotRead,
}

impl LockGate {
    /// The skipped check's detail.
    fn detail(&self) -> String {
        let why = match self {
            Self::Held { holder, .. } => holder.clone(),
            Self::Unread(e) => format!("the operation lock could not be read ({e})"),
            Self::NoAnswer => format!(
                "the operation lock could not be read within {} s",
                PROBE_LIMIT.as_secs()
            ),
            Self::NotRead => "the operation lock was not read".to_owned(),
        };
        // For the detail cap: remedy before rationale, `-t` before `--force`.
        let (hint, joint) = match self {
            Self::Held {
                may_be_stale: true, ..
            } => (
                "; if no other mtui is claiming it, `unlock -t <host> --force` removes it, \
                 or `[lock] stale_age` reaps it",
                "; meanwhile",
            ),
            _ => ("", ", and"),
        };
        format!(
            "not run: {why}{hint}{joint} a zypper probe could make its transaction exit \
             {ZYPPER_EXIT_ZYPP_LOCKED}"
        )
    }
}

/// Why the operation lock keeps the zypper probes off, unless it is free or
/// this session's own.
fn lock_holder(row: &LockRow, session_user: &str) -> Option<LockGate> {
    if !row.is_locked {
        return None;
    }
    if row.invalid {
        return Some(LockGate::Held {
            holder: "the operation lock file is present but unreadable".to_owned(),
            may_be_stale: true,
        });
    }
    if row.is_mine && row.sibling.is_none() {
        return None;
    }
    let owner = LockOwner {
        by: row.locked_by.clone(),
        since: row.time.clone(),
        sibling: row.sibling.clone(),
        lease_expired: row.lease == Some(super::locks::LeaseState::Expired),
    };
    Some(LockGate::Held {
        holder: format!(
            "the operation lock is {}",
            lock_holder_phrase(&owner, session_user)
        ),
        may_be_stale: row.sibling.is_none(),
    })
}

/// Whether `target` can be probed, and how.
fn classify(target: &Target) -> Result<ProbePlan, NotChecked> {
    if target.state() == TargetState::Disabled {
        return Err(NotChecked::Disabled);
    }
    if target.connection.is_none() {
        return Err(NotChecked::NotConnected);
    }
    let release = target
        .system()
        .get_release()
        .map_err(|_| NotChecked::UnknownSystem(target.system().get_base().name.clone()))?;
    if release == "YUM" {
        return Err(NotChecked::Yum);
    }
    Ok(ProbePlan {
        sle11: release == "11",
        transactional: target.transactional(),
    })
}

/// The kernel flavours of which a bootable host has at least one.
fn kernel_flavours() -> impl Iterator<Item = &'static str> {
    removal::kernel_flavours().chain(SLE11_KERNEL_FLAVOURS.iter().copied())
}

/// The core packages for a host; SLE 11 boots without systemd.
fn core_packages(plan: ProbePlan) -> impl Iterator<Item = &'static str> {
    CORE_PACKAGES
        .iter()
        .copied()
        .filter(move |name| !(plan.sle11 && *name == "systemd"))
}

/// Every name the `packages` probe queries, each once, in query order.
fn queried_packages(plan: ProbePlan, options: &HealthOptions<'_>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    core_packages(plan)
        .map(str::to_owned)
        .chain(options.required_packages.iter().cloned())
        .chain(kernel_flavours().map(str::to_owned))
        .filter(|name| seen.insert(name.clone()))
        .collect()
}

/// The command line a check sends to a host. Each one only reads.
fn command(check: CheckName, plan: ProbePlan, options: &HealthOptions<'_>) -> String {
    match check {
        CheckName::Packages => format!(
            "{RPM_QUERY} -- {}",
            quote_args(&queried_packages(plan, options))
        ),
        CheckName::RootSpace => "LC_ALL=C df -Pk /".to_owned(),
        CheckName::FailedUnits => {
            "LC_ALL=C systemctl --failed --no-legend --plain --no-pager".to_owned()
        }
        CheckName::TestRepositories => format!(
            "LC_ALL=C sh -c 'd={REPOS_DIR}; if [ ! -d \"$d\" ]; then echo \"{NO_REPO_DIR}\"; \
             exit 0; fi; set -- \"$d\"/*.repo; if [ ! -e \"$1\" ] && [ ! -L \"$1\" ]; then echo \"{NO_REPO_FILE}\"; \
             exit 0; fi; exec grep -h -e \"^\\[\" -- \"$@\"'"
        ),
        CheckName::Dependencies => zypper_probe(VERIFY),
        CheckName::Patches => zypper_probe(LIST_PATCHES),
        CheckName::Reboot if plan.transactional => needs_rebooting_snapshot(),
        CheckName::Reboot => zypper_probe(NEEDS_REBOOTING),
    }
}

/// A probe's reading: a result, or that the check does not apply to the host.
enum Judged {
    Checked(Status, String),
    NotApplicable(&'static str),
}

impl From<(Status, String)> for Judged {
    fn from((status, detail): (Status, String)) -> Self {
        Self::Checked(status, detail)
    }
}

/// Reads one probe's finished log.
fn judge(
    check: CheckName,
    log: &CommandLog,
    plan: ProbePlan,
    options: &HealthOptions<'_>,
) -> Judged {
    match check {
        CheckName::Packages => judge_packages(log, plan, options).into(),
        CheckName::RootSpace => judge_root_space(log, options.min_root_free_mib).into(),
        CheckName::FailedUnits => judge_failed_units(log).into(),
        CheckName::TestRepositories => judge_test_repositories(log, options.loaded).into(),
        CheckName::Dependencies => judge_dependencies(log).into(),
        CheckName::Patches => judge_patches(log).into(),
        CheckName::Reboot => judge_reboot(log, plan),
    }
}

/// `packages`: every queried name must be answered, installed or not.
fn judge_packages(
    log: &CommandLog,
    plan: ProbePlan,
    options: &HealthOptions<'_>,
) -> (Status, String) {
    let queried = queried_packages(plan, options);
    let mut installed: BTreeSet<&str> = BTreeSet::new();
    let mut missing: BTreeSet<&str> = BTreeSet::new();
    for line in log.stdout.lines().filter(|l| !l.trim().is_empty()) {
        let answered = match not_installed_name(line) {
            Some(name) => queried.iter().find(|q| *q == name).map(|q| (q, false)),
            None => {
                let mut parts = line.split_whitespace();
                match (parts.next(), parts.next(), parts.next()) {
                    (Some(name), Some(_version), None) => {
                        queried.iter().find(|q| *q == name).map(|q| (q, true))
                    }
                    _ => None,
                }
            }
        };
        match answered {
            Some((name, true)) => {
                installed.insert(name);
            }
            Some((name, false)) => {
                missing.insert(name);
            }
            None => {
                return (
                    Status::Unknown,
                    format!("unrecognised rpm output: {}", quote(line)),
                );
            }
        }
    }
    let unanswered: Vec<&str> = queried
        .iter()
        .map(String::as_str)
        .filter(|n| !installed.contains(n) && !missing.contains(n))
        .collect();
    if !unanswered.is_empty() {
        return (
            Status::Unknown,
            format!(
                "rpm exited {} without an answer for {}{}",
                log.exitcode,
                names(&unanswered),
                first_line_suffix(log)
            ),
        );
    }
    let mut needed: BTreeSet<&str> = core_packages(plan)
        .filter(|n| missing.contains(n))
        .collect();
    needed.extend(
        options
            .required_packages
            .iter()
            .map(String::as_str)
            .filter(|n| missing.contains(n)),
    );
    let needed: Vec<&str> = needed.into_iter().collect();
    let kernels: Vec<&str> = kernel_flavours()
        .filter(|k| installed.contains(k))
        .collect();
    let mut problems = Vec::new();
    if !needed.is_empty() {
        problems.push(format!("missing {}", names(&needed)));
    }
    if kernels.is_empty() {
        problems.push("no kernel flavour installed".to_owned());
    }
    if problems.is_empty() {
        (
            Status::Ok,
            format!(
                "{} packages installed, kernel {}",
                installed.len(),
                kernels.join(", ")
            ),
        )
    } else {
        (Status::Fail, problems.join("; "))
    }
}

/// `root_space`: the POSIX `df -P` layout (XCU `df`, "STDOUT"): a header and
/// one line per file system, `name total used available capacity% mount`,
/// in 1024-byte units with `-k`.
fn judge_root_space(log: &CommandLog, min_free_mib: u64) -> (Status, String) {
    if log.exitcode != 0 {
        return unknown_exit("df", log);
    }
    let lines: Vec<&str> = log
        .stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .collect();
    let unrecognised = || {
        (
            Status::Unknown,
            format!(
                "unrecognised df output: {}",
                quote(log.stdout.trim().lines().next().unwrap_or("(none)"))
            ),
        )
    };
    let [header, row] = lines.as_slice() else {
        return unrecognised();
    };
    if !(header.starts_with("Filesystem") && header.contains("1024-blocks")) {
        return unrecognised();
    }
    let fields: Vec<&str> = row.split_whitespace().collect();
    let [.., total, used, available, capacity, mount] = fields.as_slice() else {
        return unrecognised();
    };
    let numeric = |s: &str| s.parse::<u64>().ok();
    let (Some(_), Some(_), Some(available_kib), Some(_)) = (
        numeric(total),
        numeric(used),
        numeric(available),
        capacity.strip_suffix('%').and_then(numeric),
    ) else {
        return unrecognised();
    };
    if fields.len() < 6 || *mount != "/" {
        return unrecognised();
    }
    let free_mib = available_kib / 1024;
    if free_mib < min_free_mib {
        (
            Status::Fail,
            format!("{free_mib} MiB free on /, below min_root_free {min_free_mib} MiB"),
        )
    } else {
        (Status::Ok, format!("{free_mib} MiB free on /"))
    }
}

/// `failed_units`: one unit per line, its name first, as captured on SLES
/// 15-SP6, 12-SP5 and 16.0 (nothing failed: exit 0 and no output). A line
/// whose first word is not a unit name is unknown.
fn judge_failed_units(log: &CommandLog) -> (Status, String) {
    if log.exitcode != 0 || !log.stderr.trim().is_empty() {
        return unknown_exit("systemctl", log);
    }
    let mut units = Vec::new();
    for line in log.stdout.lines().filter(|l| !l.trim().is_empty()) {
        let mut words = line.split_whitespace();
        let first = words.next().unwrap_or_default();
        let unit = if first == "●" || first == "*" {
            words.next().unwrap_or_default()
        } else {
            first
        };
        let is_unit = unit
            .rsplit_once('.')
            .is_some_and(|(stem, kind)| !stem.is_empty() && UNIT_TYPES.contains(&kind));
        if !is_unit {
            return (
                Status::Unknown,
                format!("unrecognised systemctl output: {}", quote(line)),
            );
        }
        units.push(unit);
    }
    if units.is_empty() {
        (Status::Ok, "no failed units".to_owned())
    } else {
        (Status::Warn, format!("failed: {}", names(&units)))
    }
}

/// `test_repositories`: the `[alias]` section headers of libzypp's `.repo`
/// files, read without zypper. No header in any `.repo` file, an unreadable
/// or dangling one, or a missing directory is unknown; no `.repo` file at all
/// is "no repositories".
fn judge_test_repositories(log: &CommandLog, loaded: Option<&RequestReviewID>) -> (Status, String) {
    if log.exitcode != 0 {
        return unknown_exit(&format!("reading {REPOS_DIR}"), log);
    }
    match log.stdout.trim() {
        NO_REPO_FILE => return (Status::Ok, format!("no .repo file in {REPOS_DIR}")),
        NO_REPO_DIR => return (Status::Unknown, format!("{REPOS_DIR} does not exist")),
        _ => {}
    }
    let own = loaded.map(|r| format!(":p={}:{}", r.maintenance_id, r.review_id));
    let mut aliases: Vec<&str> = Vec::new();
    for line in log.stdout.lines().filter(|l| !l.trim().is_empty()) {
        let alias = line
            .trim_end()
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
            .filter(|alias| !alias.is_empty());
        let Some(alias) = alias else {
            return (
                Status::Unknown,
                format!("unrecognised repository section: {}", quote(line)),
            );
        };
        aliases.push(alias);
    }
    if aliases.is_empty() {
        return (
            Status::Unknown,
            format!("no repository section read from {REPOS_DIR}"),
        );
    }
    let (mine, earlier): (Vec<&str>, Vec<&str>) = aliases
        .iter()
        .copied()
        .filter(|a| is_issue_alias(a))
        .partition(|a| own.as_deref().is_some_and(|tail| a.ends_with(tail)));
    if !earlier.is_empty() {
        return (
            Status::Warn,
            format!(
                "test repositories of an earlier session still configured: {}",
                names(&earlier)
            ),
        );
    }
    // An issue alias carries no request kind.
    let shared = if loaded.is_some_and(|r| r.kind.is_gitea_pull()) {
        " by number, which an SLFO and an SLFO_Kernel update can share"
    } else {
        ""
    };
    let mine = match mine.len() {
        0 => String::new(),
        n => format!(", {n} of them the loaded update's{shared}"),
    };
    (
        Status::Ok,
        format!(
            "no test repository of an earlier session ({} listed{mine})",
            aliases.len()
        ),
    )
}

/// `dependencies`: exit `0` and zypper's closing "satisfied" line, as
/// captured on read-write and read-only roots. No broken-dependency answer has
/// been captured, so any other output is unknown rather than `fail`.
fn judge_dependencies(log: &CommandLog) -> (Status, String) {
    if log.exitcode != 0 {
        return zypper_unknown("zypper verify", log.exitcode, &log.stdout, &log.stderr);
    }
    let last = log.stdout.lines().map(str::trim).rfind(|l| !l.is_empty());
    if last == Some("Dependencies of all installed packages are satisfied.") {
        (
            Status::Ok,
            "dependencies of all installed packages are satisfied".to_owned(),
        )
    } else {
        (
            Status::Unknown,
            format!(
                "unrecognised zypper verify output: {}",
                zypper_answer(&log.stdout).map_or_else(|| "(none)".to_owned(), quote)
            ),
        )
    }
}

/// `patches`: `No updates found.`, or a table of `needed` rows; exit `0` either
/// way, as captured. Any other exit (`106` too) is unknown.
fn judge_patches(log: &CommandLog) -> (Status, String) {
    if log.exitcode != 0 {
        return zypper_unknown("zypper lp", log.exitcode, &log.stdout, &log.stderr);
    }
    fn cells(line: &str) -> Vec<&str> {
        line.split('|').map(str::trim).collect()
    }
    let lines: Vec<&str> = log.stdout.lines().collect();
    let none_found = lines.iter().any(|l| l.trim() == "No updates found.");
    let header = lines.iter().position(|l| {
        let head = cells(l);
        head.len() > 1 && head.contains(&"Status")
    });
    let unrecognised = || {
        (
            Status::Unknown,
            format!(
                "unrecognised zypper lp output: {}",
                zypper_answer(&log.stdout).map_or_else(|| "(none)".to_owned(), quote)
            ),
        )
    };
    let at = match (none_found, header) {
        (true, None) => return (Status::Ok, "no needed patches".to_owned()),
        (false, Some(at)) => at,
        _ => return unrecognised(),
    };
    let head = cells(lines[at]);
    let Some(status_column) = head.iter().position(|c| *c == "Status") else {
        return unrecognised();
    };
    let ruled = lines
        .get(at + 1)
        .is_some_and(|l| !l.trim().is_empty() && l.trim().chars().all(|c| c == '-' || c == '+'));
    if !ruled {
        return unrecognised();
    }
    let rows: Vec<&str> = lines[at + 2..]
        .iter()
        .copied()
        .take_while(|l| !l.trim().is_empty())
        .collect();
    if rows.is_empty() {
        return (
            Status::Unknown,
            "unrecognised zypper lp output: a table with no row".to_owned(),
        );
    }
    if let Some(row) = rows.iter().find(|row| {
        let row = cells(row);
        row.len() != head.len() || row[status_column] != "needed"
    }) {
        return (
            Status::Unknown,
            format!("unrecognised zypper lp row: {}", quote(row)),
        );
    }
    let plural = if rows.len() == 1 { "" } else { "es" };
    (Status::Warn, format!("{} needed patch{plural}", rows.len()))
}

/// `reboot`: zypper's `needs-rebooting` and, on a read-only root, whether the
/// default snapshot is the booted one. The worse part's detail comes first.
fn judge_reboot(log: &CommandLog, plan: ProbePlan) -> Judged {
    if !plan.transactional {
        if lacks_needs_rebooting(log) {
            return Judged::NotApplicable(NO_NEEDS_REBOOTING);
        }
        return judge_needs_rebooting(log.exitcode, &log.stdout, &log.stderr).into();
    }
    if log.exitcode != 0 {
        return unknown_exit("the reboot probe", log).into();
    }
    let Some([needs, mounts, default]) = sections(&log.stdout) else {
        return (
            Status::Unknown,
            "unrecognised reboot probe output".to_owned(),
        )
            .into();
    };
    let zypper = judge_needs_rebooting(needs.1, &needs.0, "");
    let snapshot = judge_pending_snapshot(&mounts, &default);
    let (worse, better) = if snapshot.0 > zypper.0 {
        (snapshot, zypper)
    } else {
        (zypper, snapshot)
    };
    (worse.0, format!("{}; {}", worse.1, better.1)).into()
}

/// `zypper -n needs-rebooting`: exit `0` with the captured closing line, or
/// `102`, whose text is not captured.
fn judge_needs_rebooting(exit: i16, stdout: &str, stderr: &str) -> (Status, String) {
    let last = stdout.lines().map(str::trim).rfind(|l| !l.is_empty());
    match i32::from(exit) {
        0 if last == Some("Reboot is probably not necessary.") => (
            Status::Ok,
            "zypper needs-rebooting: reboot is probably not necessary".to_owned(),
        ),
        0 => (
            Status::Unknown,
            format!(
                "unrecognised zypper needs-rebooting output: {}",
                zypper_answer(stdout).map_or_else(|| "(none)".to_owned(), quote)
            ),
        ),
        ZYPPER_EXIT_INF_REBOOT_NEEDED => (
            Status::Warn,
            format!(
                "a reboot is needed: zypper needs-rebooting exited {exit}{}",
                answer_suffix(stdout, stderr)
            ),
        ),
        _ => zypper_unknown("zypper needs-rebooting", exit, stdout, stderr),
    }
}

/// Whether `/`'s mounted subvolume (`subvolid=` in `/proc/self/mounts`, the
/// last `/` entry winning) is `btrfs subvolume get-default /`'s `ID`.
fn judge_pending_snapshot(mounts: &(String, i16), default: &(String, i16)) -> (Status, String) {
    if mounts.1 != 0 {
        return (
            Status::Unknown,
            format!(
                "grep of /proc/self/mounts exited {}{}",
                mounts.1,
                answer_suffix(&mounts.0, "")
            ),
        );
    }
    let booted = mounts
        .0
        .lines()
        .rfind(|l| l.split_whitespace().nth(1) == Some("/"))
        .and_then(|l| l.split_whitespace().nth(3))
        .and_then(|options| options.split(',').find_map(|o| o.strip_prefix("subvolid=")))
        .and_then(|id| id.parse::<u64>().ok());
    let Some(booted) = booted else {
        return (
            Status::Unknown,
            "no subvolid for / in /proc/self/mounts".to_owned(),
        );
    };
    if default.1 != 0 {
        return (
            Status::Unknown,
            format!(
                "btrfs subvolume get-default exited {}{}",
                default.1,
                answer_suffix(&default.0, "")
            ),
        );
    }
    let lines: Vec<&str> = default.0.lines().filter(|l| !l.trim().is_empty()).collect();
    let id = match lines.as_slice() {
        [line] => match line.split_whitespace().collect::<Vec<_>>().as_slice() {
            ["ID", id, "gen", ..] => id.parse::<u64>().ok(),
            _ => None,
        },
        _ => None,
    };
    match id {
        None => (
            Status::Unknown,
            format!(
                "unrecognised btrfs subvolume get-default output: {}",
                lines
                    .first()
                    .map_or_else(|| "(none)".to_owned(), |l| quote(l))
            ),
        ),
        Some(id) if id == booted => (
            Status::Ok,
            format!("the booted snapshot is the default (subvolume {id})"),
        ),
        Some(id) => (
            Status::Warn,
            format!("a snapshot is pending: the default subvolume {id} is not the booted {booted}"),
        ),
    }
}

/// [`needs_rebooting_snapshot`]'s three parts, each its text and exit code;
/// `None` unless the output is exactly three closed parts.
fn sections(stdout: &str) -> Option<[(String, i16); 3]> {
    let mut parts = Vec::new();
    let mut text = String::new();
    for line in stdout.lines() {
        match line.strip_prefix(SECTION_END).map(str::parse::<i16>) {
            Some(Ok(exit)) => parts.push((std::mem::take(&mut text), exit)),
            _ => {
                text.push_str(line);
                text.push('\n');
            }
        }
    }
    if !text.trim().is_empty() {
        return None;
    }
    parts.try_into().ok()
}

/// Whether zypper answered `needs-rebooting` with exactly the "unknown
/// command" exit and text captured from zypper 1.6 on SLE 11 SP4.
fn lacks_needs_rebooting(log: &CommandLog) -> bool {
    let lines: Vec<&str> = log
        .stdout
        .lines()
        .chain(log.stderr.lines())
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    log.exitcode == 2
        && lines
            == [
                "Unknown command 'needs-rebooting'",
                "Type 'zypper help' to get a list of global options and commands.",
            ]
}

/// An unknown for a zypper probe that exited with a status it gives no
/// verdict on; `7` is named as the held lock.
fn zypper_unknown(what: &str, exit: i16, stdout: &str, stderr: &str) -> (Status, String) {
    let lock = match i32::from(exit) {
        ZYPPER_EXIT_ZYPP_LOCKED => ", the ZYpp lock is held".to_owned(),
        TIMEOUT_EXIT => format!(", stopped by timeout after {} s", REMOTE_LIMIT.as_secs()),
        _ => String::new(),
    };
    (
        Status::Unknown,
        format!(
            "{what} exited {exit}{lock}{}",
            answer_suffix(stdout, stderr)
        ),
    )
}

/// `": <line>"` of stderr's first line, else of [`zypper_answer`], or nothing.
fn answer_suffix(stdout: &str, stderr: &str) -> String {
    stderr
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .or_else(|| zypper_answer(stdout))
        .map(|line| format!(": {}", quote(line)))
        .unwrap_or_default()
}

/// The first line of zypper's answer, past its progress lines.
fn zypper_answer(stdout: &str) -> Option<&str> {
    stdout
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !ZYPPER_PROGRESS.contains(l))
}

/// The detail for a probe that ended on mtui's [`NO_EXIT_CODE`] sentinel.
fn not_run_detail(log: &CommandLog) -> String {
    if log.timed_out {
        "no output before the command timeout".to_owned()
    } else {
        "the command could not run on the host".to_owned()
    }
}

/// An unknown for a probe that exited with a status it gives no verdict on.
fn unknown_exit(what: &str, log: &CommandLog) -> (Status, String) {
    (
        Status::Unknown,
        format!("{what} exited {}{}", log.exitcode, first_line_suffix(log)),
    )
}

/// `": <first line>"` of stderr, else stdout, or nothing when both are empty.
fn first_line_suffix(log: &CommandLog) -> String {
    [log.stderr.as_str(), log.stdout.as_str()]
        .into_iter()
        .find_map(|text| text.lines().map(str::trim).find(|l| !l.is_empty()))
        .map(|line| format!(": {}", quote(line)))
        .unwrap_or_default()
}

/// Host text cut to [`QUOTE_LIMIT`] characters.
fn quote(text: &str) -> String {
    let text = text.trim();
    match text.char_indices().nth(QUOTE_LIMIT) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text.to_owned(),
    }
}

/// Up to [`NAMES_SHOWN`] names, then how many more.
fn names(list: &[&str]) -> String {
    let shown: Vec<String> = list.iter().take(NAMES_SHOWN).map(|n| quote(n)).collect();
    match list.len().saturating_sub(NAMES_SHOWN) {
        0 => shown.join(", "),
        more => format!("{} and {more} more", shown.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::num::NonZeroU64;
    use std::path::Path;

    use mtui_types::system::{System, SystemProduct};

    use super::*;
    use crate::connection::{Connection, MockConnection, MockSftpOp};
    use crate::target::{POOL_LOCK_PATH, TARGET_LOCK_PATH, Transactional};

    // Outputs up to the "captures from reference hosts" section are
    // hand-written to the shape PROVENANCE.md names for their probe.

    const SLES: ProbePlan = ProbePlan {
        sle11: false,
        transactional: false,
    };
    const SLE11: ProbePlan = ProbePlan {
        sle11: true,
        transactional: false,
    };
    const MICRO: ProbePlan = ProbePlan {
        sle11: false,
        transactional: true,
    };

    fn opts(required: &[String]) -> HealthOptions<'_> {
        HealthOptions {
            required_packages: required,
            min_root_free_mib: 1024,
            loaded: None,
        }
    }

    fn log(stdout: &str, stderr: &str, exit: i16) -> CommandLog {
        CommandLog::new("probe", stdout, stderr, exit, 0)
    }

    /// [`judge_reboot`]'s result where the check applies.
    fn reboot(log: &CommandLog, plan: ProbePlan) -> (Status, String) {
        match judge_reboot(log, plan) {
            Judged::Checked(status, detail) => (status, detail),
            Judged::NotApplicable(reason) => panic!("not applicable: {reason}"),
        }
    }

    /// The lazily read operation lock covers the zypper checks only because
    /// they come last.
    #[test]
    fn the_zypper_checks_run_last() {
        let first = CheckName::ALL
            .iter()
            .position(|c| c.is_zypper())
            .expect("a zypper check");
        assert!(CheckName::ALL[first..].iter().all(|c| c.is_zypper()));
        assert!(CheckName::ALL[..first].iter().all(|c| !c.is_zypper()));
    }

    #[test]
    fn a_hostile_lock_holder_is_named_as_one_clean_bounded_line() {
        use mtui_types::fixtures::{hostile_inline, hostile_inline_shown};
        let row = LockRow {
            is_locked: true,
            locked_by: hostile_inline(80),
            time: "then".to_owned(),
            ..LockRow::default()
        };
        assert_eq!(
            lock_holder(&row, "bob").map(|g| g.detail()),
            Some(format!(
                "not run: the operation lock is held by {} since then; if no other mtui is \
                 claiming it, `unlock -t <host> --force` removes it, or `[lock] stale_age` reaps it; \
                 meanwhile a zypper probe could make its transaction exit 7",
                hostile_inline_shown(80)
            ))
        );
    }

    #[test]
    fn the_lock_holder_is_named_unless_the_lock_is_this_sessions_own() {
        let row = |is_mine: bool, sibling: Option<&str>| LockRow {
            is_locked: true,
            is_mine,
            locked_by: "alice".to_owned(),
            time: "Tuesday, 14.11.2023 22:13 UTC".to_owned(),
            sibling: sibling.map(str::to_owned),
            ..LockRow::default()
        };
        let detail = |row: &LockRow, user: &str| lock_holder(row, user).map(|g| g.detail());
        assert_eq!(lock_holder(&row(true, None), "alice"), None);
        assert_eq!(lock_holder(&LockRow::default(), "alice"), None);
        assert_eq!(
            detail(&row(true, Some("SUSE:Maintenance:1:1")), "alice").as_deref(),
            Some(
                "not run: the operation lock is held by this mtui process \
                 (SUSE:Maintenance:1:1), another template or session, and a zypper probe \
                 could make its transaction exit 7"
            )
        );
        assert_eq!(
            detail(&row(false, None), "alice").as_deref(),
            Some(
                "not run: the operation lock is held by alice (you) since Tuesday, \
                 14.11.2023 22:13 UTC; if no other mtui is claiming it, `unlock -t <host> --force` \
                 removes it, or `[lock] stale_age` reaps it; meanwhile a zypper probe could \
                 make its transaction exit 7"
            )
        );
        assert_eq!(
            detail(&row(false, None), "bob").as_deref(),
            Some(
                "not run: the operation lock is held by alice since Tuesday, 14.11.2023 \
                 22:13 UTC; if no other mtui is claiming it, `unlock -t <host> --force` removes it, or \
                 `[lock] stale_age` reaps it; meanwhile a zypper probe could make its \
                 transaction exit 7"
            )
        );
    }

    /// A due host the lock read left no result for is gated, not let through.
    #[test]
    fn a_host_without_a_lock_read_result_is_not_probed() {
        let hosts: BTreeSet<String> = ["free", "held", "lost"].map(str::to_owned).into();
        let read = BTreeMap::from([
            ("free".to_owned(), None),
            ("held".to_owned(), Some(LockGate::NoAnswer)),
        ]);
        let gates = gates_for(&hosts, read);
        assert_eq!(
            gates,
            BTreeMap::from([
                ("held".to_owned(), LockGate::NoAnswer),
                ("lost".to_owned(), LockGate::NotRead),
            ])
        );
        assert_eq!(
            gates["lost"].detail(),
            "not run: the operation lock was not read, and a zypper probe could make its \
             transaction exit 7"
        );
    }

    #[test]
    fn a_zypper_probe_stopped_by_the_remote_timeout_says_so() {
        assert_eq!(
            judge_dependencies(&log("", "", 124)),
            (
                Status::Unknown,
                "zypper verify exited 124, stopped by timeout after 50 s".to_owned()
            )
        );
    }

    /// Runs `cmd` as the ssh server's shell would, with only `tools` on
    /// `PATH` and a `zypper` that answers `answer` with `exit`.
    #[cfg(unix)]
    fn run_locally(cmd: &str, tools: &[(&str, &str)], answer: &str, exit: i16) -> (String, i32) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/bin/sh", dir.path().join("sh")).unwrap();
        std::fs::write(dir.path().join("answer"), answer).unwrap();
        // Only builtins: `PATH` holds nothing but these tools.
        let zypper = format!(
            "#!/bin/sh\nwhile IFS= read -r l; do printf '%s\\n' \"$l\"; done <\"${{0%/*}}/answer\"\n\
             exit {exit}\n"
        );
        for (name, body) in [("zypper", zypper.as_str())]
            .into_iter()
            .chain(tools.iter().copied())
        {
            let path = dir.path().join(name);
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(cmd)
            .env_clear()
            .env("PATH", dir.path())
            .output()
            .unwrap();
        let calls = std::fs::read_to_string(dir.path().join("calls")).unwrap_or_default();
        (
            format!("{}{calls}", String::from_utf8(out.stdout).unwrap()),
            // A shell killed by a signal has no exit code; ssh reports none either.
            out.status.code().unwrap_or(NO_EXIT_CODE.into()),
        )
    }

    /// A `timeout` that records its arguments and runs the rest.
    #[cfg(unix)]
    const RECORDING_TIMEOUT: &str =
        "#!/bin/sh\necho \"timeout $*\" >\"${0%/*}/calls\"\nshift 2\nexec \"$@\"\n";

    /// Without `timeout` zypper runs as before; with it, zypper runs under it.
    /// Either way the answer and exit code are zypper's.
    #[cfg(unix)]
    #[test]
    fn the_zypper_probes_run_bounded_where_the_host_has_timeout_and_plain_where_not() {
        let verify = include_str!("../../tests/fixtures/check_hosts/sles15sp6_verify.txt");
        let cmd = command(CheckName::Dependencies, SLES, &opts(&[]));
        let (out, exit) = run_locally(&cmd, &[], verify, 0);
        assert_eq!((out.as_str(), exit), (verify, 0));
        assert_eq!(
            judge_dependencies(&log(&out, "", 0)).0,
            Status::Ok,
            "read without timeout"
        );
        let (out, exit) = run_locally(&cmd, &[("timeout", RECORDING_TIMEOUT)], verify, 7);
        assert_eq!(
            (out.as_str(), exit),
            (
                format!(
                    "{verify}timeout --kill-after=5 50 zypper -n --no-refresh verify --dry-run\n"
                )
                .as_str(),
                7
            )
        );

        let needs = include_str!("../../tests/fixtures/check_hosts/slmicro61_needs_rebooting.txt");
        let snapshot = command(CheckName::Reboot, MICRO, &opts(&[]));
        for tools in [&[][..], &[("timeout", RECORDING_TIMEOUT)][..]] {
            let (out, exit) = run_locally(&snapshot, tools, needs, 0);
            assert_eq!(exit, 0);
            let zypper_part = out
                .split_once("mtui: exit ")
                .map(|(z, rest)| (z, &rest[..1]));
            assert_eq!(zypper_part, Some((needs, "0")), "{tools:?}: {out}");
            assert_eq!(
                out.ends_with("timeout --kill-after=5 50 zypper -n needs-rebooting\n"),
                !tools.is_empty(),
                "{out}"
            );
        }
    }

    /// A `timeout` killed by SIGKILL itself, as coreutils 8.12's
    /// `--kill-after` signals its whole process group.
    #[cfg(unix)]
    const KILLED_TIMEOUT: &str = "#!/bin/sh\nkill -9 $$\n";

    /// The shell outlives a killed `timeout` and reports 137, which reads as
    /// unknown with the code rather than as a probe that could not run.
    #[cfg(unix)]
    #[test]
    fn a_zypper_probe_whose_timeout_is_killed_exits_137() {
        for check in [
            CheckName::Dependencies,
            CheckName::Patches,
            CheckName::Reboot,
        ] {
            let cmd = command(check, SLES, &opts(&[]));
            let (out, exit) = run_locally(&cmd, &[("timeout", KILLED_TIMEOUT)], "", 0);
            assert_eq!((out.as_str(), exit), ("", 137), "{check:?}");
        }
        assert_eq!(
            judge_dependencies(&log("", "", 137)),
            (Status::Unknown, "zypper verify exited 137".to_owned())
        );
    }

    #[test]
    fn the_reboot_judge_says_reboot_does_not_apply_without_needs_rebooting() {
        let captured =
            include_str!("../../tests/fixtures/check_hosts/sles11sp4_needs_rebooting.txt");
        assert!(matches!(
            judge_reboot(&log(captured, "", 2), SLE11),
            Judged::NotApplicable(NO_NEEDS_REBOOTING)
        ));
        assert!(matches!(
            judge_reboot(&log(captured, "", 1), SLE11),
            Judged::Checked(Status::Unknown, _)
        ));
    }

    /// Exit codes other than the ones a probe reads, to show any of them is
    /// unknown rather than one chosen value.
    const OTHER_EXITS: &[i16] = &[
        1, 2, 4, 5, 7, 8, 100, 101, 103, 104, 106, 107, 127, 137, 255,
    ];

    /// `rpm -q` stdout for `plan`'s query with `absent` not installed.
    fn rpm_out(plan: ProbePlan, required: &[String], absent: &[&str]) -> String {
        queried_packages(plan, &opts(required))
            .iter()
            .map(|name| {
                if absent.contains(&name.as_str()) {
                    format!("package {name} is not installed\n")
                } else {
                    format!("{name} 1.0-1\n")
                }
            })
            .collect()
    }

    /// Every kernel flavour but `kernel-default`.
    fn other_kernels() -> Vec<&'static str> {
        kernel_flavours()
            .filter(|k| *k != "kernel-default")
            .collect()
    }

    // --- packages ---------------------------------------------------------

    #[test]
    fn the_core_set_is_protected_by_the_removal_guard() {
        for name in CORE_PACKAGES {
            assert!(removal::is_protected(name), "{name}");
        }
        assert!(removal::kernel_flavours().any(|k| k == "kernel-default"));
        assert!(removal::kernel_flavours().all(|k| k.starts_with("kernel-")));
    }

    #[test]
    fn packages_ok_when_core_configured_and_a_kernel_are_installed() {
        let required = vec!["ca-certificates".to_owned()];
        let out = rpm_out(SLES, &required, &other_kernels());
        let (status, detail) = judge_packages(&log(&out, "", 8), SLES, &opts(&required));
        assert_eq!(status, Status::Ok, "{detail}");
        assert_eq!(detail, "7 packages installed, kernel kernel-default");
    }

    #[test]
    fn a_missing_core_package_fails() {
        let out = rpm_out(SLES, &[], &[&["systemd"][..], &other_kernels()].concat());
        assert_eq!(
            judge_packages(&log(&out, "", 9), SLES, &opts(&[])),
            (Status::Fail, "missing systemd".to_owned())
        );
    }

    #[test]
    fn a_missing_configured_package_fails() {
        let required = vec!["ca-certificates".to_owned()];
        let out = rpm_out(
            SLES,
            &required,
            &[&["ca-certificates"][..], &other_kernels()].concat(),
        );
        assert_eq!(
            judge_packages(&log(&out, "", 9), SLES, &opts(&required)),
            (Status::Fail, "missing ca-certificates".to_owned())
        );
    }

    #[test]
    fn no_kernel_flavour_at_all_fails() {
        let kernels: Vec<&str> = kernel_flavours().collect();
        let out = rpm_out(SLES, &[], &kernels);
        assert_eq!(
            judge_packages(&log(&out, "", 8), SLES, &opts(&[])),
            (Status::Fail, "no kernel flavour installed".to_owned())
        );
    }

    /// SLE 11's flavours are accepted although the removal guard does not
    /// protect them.
    #[test]
    fn an_sle11_host_with_only_kernel_ppc64_passes() {
        let absent: Vec<&str> = kernel_flavours().filter(|k| *k != "kernel-ppc64").collect();
        let out = rpm_out(SLE11, &[], &absent);
        assert_eq!(
            judge_packages(&log(&out, "", 13), SLE11, &opts(&[])),
            (
                Status::Ok,
                "5 packages installed, kernel kernel-ppc64".to_owned()
            )
        );
        assert!(!removal::is_protected("kernel-ppc64"));
        assert!(removal::kernel_flavours().all(|k| kernel_flavours().any(|h| h == k)));
    }

    #[test]
    fn rpm_failing_outright_is_unknown() {
        let (status, detail) = judge_packages(
            &log(
                "",
                "error: cannot open Packages database in /var/lib/rpm\n",
                1,
            ),
            SLES,
            &opts(&[]),
        );
        assert_eq!(status, Status::Unknown);
        assert!(
            detail.starts_with(
                "rpm exited 1 without an answer for rpm, zypper, glibc, systemd, bash and "
            ) && detail.ends_with(": error: cannot open Packages database in /var/lib/rpm"),
            "{detail}"
        );
    }

    /// The trap: exit 0 and no output reads as "nothing missing" to a parser
    /// that only looks for not-installed lines.
    #[test]
    fn rpm_answering_nothing_with_exit_zero_is_unknown() {
        assert_eq!(
            judge_packages(&log("", "", 0), SLES, &opts(&[])).0,
            Status::Unknown
        );
    }

    #[test]
    fn an_unrecognised_rpm_line_is_unknown() {
        let out = format!(
            "{}warning: something odd\n",
            rpm_out(SLES, &[], &other_kernels())
        );
        assert_eq!(
            judge_packages(&log(&out, "", 7), SLES, &opts(&[])),
            (
                Status::Unknown,
                "unrecognised rpm output: warning: something odd".to_owned()
            )
        );
    }

    // --- root_space ---------------------------------------------------------

    fn df(row: &str) -> CommandLog {
        log(
            &format!("Filesystem     1024-blocks    Used Available Capacity Mounted on\n{row}\n"),
            "",
            0,
        )
    }

    #[test]
    fn root_space_ok_above_the_threshold_and_fail_below() {
        let row = "/dev/vda3         41922560 9452292  31929116      23% /";
        assert_eq!(
            judge_root_space(&df(row), 1024),
            (Status::Ok, "31180 MiB free on /".to_owned())
        );
        assert_eq!(
            judge_root_space(&df(row), 31181),
            (
                Status::Fail,
                "31180 MiB free on /, below min_root_free 31181 MiB".to_owned()
            )
        );
        assert_eq!(judge_root_space(&df(row), 31180).0, Status::Ok);
    }

    /// A valid table is not read when df did not exit 0.
    #[test]
    fn root_space_with_a_valid_table_but_a_failed_exit_is_unknown() {
        let mut bad = df("/dev/vda3 41922560 9452292 31929116 23% /");
        bad.exitcode = 1;
        assert_eq!(
            judge_root_space(&bad, 0),
            (
                Status::Unknown,
                "df exited 1: Filesystem     1024-blocks    Used Available Capacity Mounted on"
                    .to_owned()
            )
        );
    }

    #[test]
    fn root_space_unreadable_output_is_unknown() {
        for bad in [
            log("", "", 0),
            log("", "df: /: No such file or directory\n", 1),
            log(
                "Filesystem 512-blocks Used Available Capacity Mounted on\n/dev/vda3 2 1 1 50% /\n",
                "",
                0,
            ),
            df("/dev/vda3 41922560 9452292 31929116 23% /home"),
            df("/dev/vda3 41922560 9452292 lots 23% /"),
            df("/dev/vda3 41922560 9452292 31929116 23 /"),
            df("41922560 9452292 31929116 23% /"),
        ] {
            assert_eq!(judge_root_space(&bad, 0).0, Status::Unknown, "{bad:?}");
        }
    }

    // --- failed_units -------------------------------------------------------

    #[test]
    fn failed_units_ok_warn_and_unknown() {
        assert_eq!(
            judge_failed_units(&log("", "", 0)),
            (Status::Ok, "no failed units".to_owned())
        );
        assert_eq!(
            judge_failed_units(&log(
                "kdump.service loaded failed failed Load kdump kernel\n\
                 ● snapper-boot.timer loaded failed failed Take snapper snapshot\n",
                "",
                0
            )),
            (
                Status::Warn,
                "failed: kdump.service, snapper-boot.timer".to_owned()
            )
        );
        assert_eq!(
            judge_failed_units(&log("0 loaded units listed.\n", "", 0)).0,
            Status::Unknown
        );
    }

    /// Empty stdout is "no failed unit" only when nothing went to stderr.
    #[test]
    fn failed_units_with_stderr_or_another_exit_is_unknown() {
        assert_eq!(
            judge_failed_units(&log("", "Failed to list units: Access denied\n", 0)),
            (
                Status::Unknown,
                "systemctl exited 0: Failed to list units: Access denied".to_owned()
            )
        );
        for exit in OTHER_EXITS {
            assert_eq!(
                judge_failed_units(&log("", "", *exit)),
                (Status::Unknown, format!("systemctl exited {exit}")),
            );
        }
    }

    #[test]
    fn checks_that_do_not_apply_are_named_per_host() {
        let applicable = |plan: ProbePlan| -> Vec<CheckName> {
            CheckName::ALL
                .into_iter()
                .filter(|c| plan.not_applicable(*c).is_some())
                .collect()
        };
        assert_eq!(applicable(SLES), vec![]);
        assert_eq!(
            applicable(SLE11),
            vec![CheckName::FailedUnits, CheckName::Reboot]
        );
    }

    // --- test_repositories ----------------------------------------------------

    const REPO_HEADERS: &str = "[repo-oss]\n[repo-update]\n";

    #[test]
    fn test_repositories_ok_warn_and_unknown() {
        assert_eq!(
            judge_test_repositories(&log(REPO_HEADERS, "", 0), None),
            (
                Status::Ok,
                "no test repository of an earlier session (2 listed)".to_owned()
            )
        );
        let left = format!("{REPO_HEADERS}[issue-SLES:15-SP5:p=1:2]\n");
        assert_eq!(
            judge_test_repositories(&log(&left, "", 0), None),
            (
                Status::Warn,
                "test repositories of an earlier session still configured: \
                 issue-SLES:15-SP5:p=1:2"
                    .to_owned()
            )
        );
        assert_eq!(
            judge_test_repositories(&log("mtui: no repository file\n", "", 0), None),
            (Status::Ok, "no .repo file in /etc/zypp/repos.d".to_owned())
        );
        assert_eq!(
            judge_test_repositories(&log("mtui: no repository directory\n", "", 0), None),
            (
                Status::Unknown,
                "/etc/zypp/repos.d does not exist".to_owned()
            )
        );
        assert_eq!(
            judge_test_repositories(&log("[repo-oss]\nbaseurl=x\n", "", 0), None).0,
            Status::Unknown
        );
        assert_eq!(
            judge_test_repositories(&log("[]\n", "", 0), None).0,
            Status::Unknown
        );
        for exit in OTHER_EXITS {
            assert_eq!(
                judge_test_repositories(
                    &log(REPO_HEADERS, "grep: x.repo: Permission denied\n", *exit),
                    None
                ),
                (
                    Status::Unknown,
                    format!(
                        "reading /etc/zypp/repos.d exited {exit}: grep: x.repo: Permission denied"
                    )
                ),
            );
        }
        // The trap: nothing read is not "no test repository".
        assert_eq!(
            judge_test_repositories(&log("", "", 0), None).0,
            Status::Unknown
        );
    }

    /// A dangling `.repo` link makes the script run `grep`, whose exit 2 on
    /// it is unknown, never "no repositories". The script itself is not run
    /// by a test; its text is pinned in the driver tests.
    #[test]
    fn a_dangling_repo_file_reads_unknown() {
        assert!(
            command(CheckName::TestRepositories, SLES, &opts(&[]))
                .contains(r#"[ ! -e "$1" ] && [ ! -L "$1" ]"#)
        );
        assert_eq!(
            judge_test_repositories(
                &log(
                    "[issue-SLES:15-SP5:p=1:2]\n",
                    "grep: /etc/zypp/repos.d/a.repo: No such file or directory\n",
                    2
                ),
                None
            ),
            (
                Status::Unknown,
                "reading /etc/zypp/repos.d exited 2: grep: /etc/zypp/repos.d/a.repo: No such \
                 file or directory"
                    .to_owned()
            )
        );
    }

    /// The loaded update's own repositories are not left over from an
    /// earlier session.
    #[test]
    fn the_loaded_updates_own_test_repositories_do_not_warn() {
        let loaded: RequestReviewID = "SUSE:Maintenance:1:2".parse().unwrap();
        let own = format!("{REPO_HEADERS}[issue-SLES:15-SP5:p=1:2]\n");
        assert_eq!(
            judge_test_repositories(&log(&own, "", 0), Some(&loaded)),
            (
                Status::Ok,
                "no test repository of an earlier session (3 listed, 1 of them the loaded \
                 update's)"
                    .to_owned()
            )
        );
        let both = format!("{own}[issue-SLES:15-SP5:p=1:22]\n");
        assert_eq!(
            judge_test_repositories(&log(&both, "", 0), Some(&loaded)),
            (
                Status::Warn,
                "test repositories of an earlier session still configured: \
                 issue-SLES:15-SP5:p=1:22"
                    .to_owned()
            )
        );
    }

    /// An SLFO and an SLFO_Kernel update of one number share their aliases, so
    /// the line must not claim a matched repository is the loaded kind's.
    #[test]
    fn a_pull_requests_own_repositories_are_matched_by_number_only() {
        let own = format!("{REPO_HEADERS}[issue-SLES:16.0:p=1.0:420]\n");
        for rrid in ["SUSE:SLFO:1.0:420", "SUSE:SLFO_Kernel:1.0:420"] {
            let loaded: RequestReviewID = rrid.parse().unwrap();
            assert_eq!(
                judge_test_repositories(&log(&own, "", 0), Some(&loaded)),
                (
                    Status::Ok,
                    "no test repository of an earlier session (3 listed, 1 of them the loaded \
                     update's by number, which an SLFO and an SLFO_Kernel update can share)"
                        .to_owned()
                ),
                "{rrid}"
            );
        }
    }

    // --- captures from reference hosts ----------------------------------------
    // Probe stdout captured on a SLES 15-SP6, 12-SP5 and 16.0 x86_64
    // reference host (see PROVENANCE.md).

    /// Captured with the query `zypper rpm no-such-package-xyz` (exit 1).
    const RPM_CAPTURES: [&str; 3] = [
        include_str!("../../tests/fixtures/check_hosts/sles15sp6_rpm.txt"),
        include_str!("../../tests/fixtures/check_hosts/sles12sp5_rpm.txt"),
        include_str!("../../tests/fixtures/check_hosts/sles160_rpm.txt"),
    ];

    #[test]
    fn captured_rpm_lines_read_as_installed_and_not_installed() {
        let required = vec!["no-such-package-xyz".to_owned()];
        for captured in RPM_CAPTURES {
            // The capture answers three names; the rest of the query is
            // answered in the captured not-installed form.
            let rest: String = queried_packages(SLES, &opts(&required))
                .iter()
                .filter(|n| !["zypper", "rpm", "no-such-package-xyz"].contains(&n.as_str()))
                .map(|n| format!("package {n} is not installed\n"))
                .collect();
            let out = format!("{captured}{rest}");
            assert_eq!(
                judge_packages(&log(&out, "", 1), SLES, &opts(&required)),
                (
                    Status::Fail,
                    "missing bash, glibc, no-such-package-xyz, systemd; no kernel flavour \
                     installed"
                        .to_owned()
                ),
                "{captured}"
            );
        }
    }

    #[test]
    fn captured_df_tables_are_read() {
        for (captured, free) in [
            (
                include_str!("../../tests/fixtures/check_hosts/sles15sp6_df.txt"),
                23863,
            ),
            (
                include_str!("../../tests/fixtures/check_hosts/sles12sp5_df.txt"),
                95345,
            ),
            (
                include_str!("../../tests/fixtures/check_hosts/sles160_df.txt"),
                53253,
            ),
        ] {
            assert_eq!(
                judge_root_space(&log(captured, "", 0), 1024),
                (Status::Ok, format!("{free} MiB free on /")),
                "{captured}"
            );
        }
    }

    #[test]
    fn captured_systemctl_answers_are_read() {
        for captured in [
            include_str!("../../tests/fixtures/check_hosts/sles15sp6_systemctl.txt"),
            include_str!("../../tests/fixtures/check_hosts/sles12sp5_systemctl.txt"),
        ] {
            assert_eq!(captured, "");
            assert_eq!(
                judge_failed_units(&log(captured, "", 0)),
                (Status::Ok, "no failed units".to_owned())
            );
        }
        assert_eq!(
            judge_failed_units(&log(
                include_str!("../../tests/fixtures/check_hosts/sles160_systemctl.txt"),
                "",
                0
            )),
            (Status::Warn, "failed: cc-banner.service".to_owned())
        );
    }

    /// The permanent aliases (`…::pool`, `…::update`, a third-party
    /// `zabbix-official`) are counted as listed and never reported; only an
    /// `issue-…:p=…:…` alias is.
    #[test]
    fn captured_repository_headers_list_no_test_repository() {
        for (captured, count) in [
            (
                include_str!("../../tests/fixtures/check_hosts/sles15sp6_repos.txt"),
                23,
            ),
            (
                include_str!("../../tests/fixtures/check_hosts/sles12sp5_repos.txt"),
                8,
            ),
            (
                include_str!("../../tests/fixtures/check_hosts/sles160_repos.txt"),
                2,
            ),
        ] {
            assert_eq!(
                judge_test_repositories(&log(captured, "", 0), None),
                (
                    Status::Ok,
                    format!("no test repository of an earlier session ({count} listed)")
                ),
                "{captured}"
            );
            let left = format!("{captured}[issue-SLES:15-SP6:p=1:2]\n");
            assert_eq!(
                judge_test_repositories(&log(&left, "", 0), None),
                (
                    Status::Warn,
                    "test repositories of an earlier session still configured: \
                     issue-SLES:15-SP6:p=1:2"
                        .to_owned()
                )
            );
        }
        assert!(
            include_str!("../../tests/fixtures/check_hosts/sles12sp5_repos.txt")
                .contains("[zabbix-official]\n")
        );
        assert!(!is_issue_alias("zabbix-official"));
        assert!(!is_issue_alias("SLES:15-SP6::update"));
    }

    #[test]
    fn host_text_is_cut_and_lists_are_capped() {
        assert_eq!(quote(&"x".repeat(200)).chars().count(), QUOTE_LIMIT + 1);
        assert_eq!(
            names(&["a", "b", "c", "d", "e", "f", "g"]),
            "a, b, c, d, e and 2 more"
        );
    }

    // --- dependencies, patches, reboot (captures) ------------------------------

    const LOCKED: &str = include_str!("../../tests/fixtures/check_hosts/sles15sp6_lp_locked.txt");

    #[test]
    fn captured_satisfied_dependencies_are_ok() {
        for captured in [
            include_str!("../../tests/fixtures/check_hosts/sles15sp6_verify.txt"),
            include_str!("../../tests/fixtures/check_hosts/slmicro61_verify.txt"),
        ] {
            assert_eq!(
                judge_dependencies(&log(captured, "", 0)),
                (
                    Status::Ok,
                    "dependencies of all installed packages are satisfied".to_owned()
                )
            );
        }
    }

    /// The satisfied text is no verdict without exit 0, and a held lock is
    /// named.
    #[test]
    fn dependencies_on_a_held_lock_or_any_other_exit_are_unknown() {
        assert_eq!(
            judge_dependencies(&log(LOCKED, "", 7)),
            (
                Status::Unknown,
                "zypper verify exited 7, the ZYpp lock is held: System management is locked by \
                 the application with pid 31715 (zypper)."
                    .to_owned()
            )
        );
        let satisfied = include_str!("../../tests/fixtures/check_hosts/sles15sp6_verify.txt");
        for &exit in OTHER_EXITS.iter().filter(|&&e| e != 7) {
            assert_eq!(
                judge_dependencies(&log(satisfied, "", exit)),
                (
                    Status::Unknown,
                    format!(
                        "zypper verify exited {exit}: Dependencies of all installed packages are \
                         satisfied."
                    )
                )
            );
        }
    }

    /// No broken-dependency output has been captured, so exit 0 without the
    /// satisfied line is no answer either way.
    #[test]
    fn dependencies_without_the_satisfied_line_are_unknown() {
        for (out, first) in [
            ("", "(none)"),
            (
                "Loading repository data...\nReading installed packages...\n",
                "(none)",
            ),
            (
                "Loading repository data...\nReading installed packages...\n1 Problem:\n",
                "1 Problem:",
            ),
        ] {
            assert_eq!(
                judge_dependencies(&log(out, "", 0)),
                (
                    Status::Unknown,
                    format!("unrecognised zypper verify output: {first}")
                ),
                "{out:?}"
            );
        }
    }

    #[test]
    fn captured_patch_lists_read_as_none_or_a_count() {
        assert_eq!(
            judge_patches(&log(
                include_str!("../../tests/fixtures/check_hosts/slmicro61_lp.txt"),
                "",
                0
            )),
            (Status::Ok, "no needed patches".to_owned())
        );
        assert_eq!(
            judge_patches(&log(
                include_str!("../../tests/fixtures/check_hosts/sles15sp6_lp.txt"),
                "",
                0
            )),
            (Status::Warn, "3 needed patches".to_owned())
        );
    }

    /// SLE 11's five-column table, which runs to the end of the output with
    /// no summary line.
    #[test]
    fn the_captured_sle11_patch_table_is_counted() {
        assert_eq!(
            judge_patches(&log(
                include_str!("../../tests/fixtures/check_hosts/sles11sp4_lp.txt"),
                "",
                0
            )),
            (Status::Warn, "5 needed patches".to_owned())
        );
    }

    /// SLE 12's (and SLE 11's) answer has an empty line before the verdict.
    #[test]
    fn captured_sle12_satisfied_dependencies_are_ok() {
        assert_eq!(
            judge_dependencies(&log(
                include_str!("../../tests/fixtures/check_hosts/sles12sp5_verify.txt"),
                "",
                0
            ))
            .0,
            Status::Ok
        );
    }

    #[test]
    fn only_the_captured_unknown_command_answer_means_no_needs_rebooting() {
        let captured =
            include_str!("../../tests/fixtures/check_hosts/sles11sp4_needs_rebooting.txt");
        assert!(lacks_needs_rebooting(&log(captured, "", 2)));
        assert!(lacks_needs_rebooting(&log("", captured, 2)));
        assert!(!lacks_needs_rebooting(&log(captured, "", 1)));
        assert!(!lacks_needs_rebooting(&log(
            "Unknown command 'needs-rebooting'\n",
            "",
            2
        )));
        assert!(!lacks_needs_rebooting(&log(
            &format!("{captured}Something else\n"),
            "",
            2
        )));
    }

    /// One row of the captured table, the others dropped.
    #[test]
    fn one_needed_patch_is_counted_in_the_singular() {
        let captured = include_str!("../../tests/fixtures/check_hosts/sles15sp6_lp.txt");
        let one: String = captured
            .lines()
            .filter(|l| !l.contains("-5369 ") && !l.contains("-5382 "))
            .map(|l| format!("{l}\n"))
            .collect();
        assert_eq!(
            judge_patches(&log(&one, "", 0)),
            (Status::Warn, "1 needed patch".to_owned())
        );
    }

    #[test]
    fn patches_on_a_held_lock_or_any_other_exit_are_unknown() {
        assert_eq!(
            judge_patches(&log(LOCKED, "", 7)),
            (
                Status::Unknown,
                "zypper lp exited 7, the ZYpp lock is held: System management is locked by the \
                 application with pid 31715 (zypper)."
                    .to_owned()
            )
        );
        let none = include_str!("../../tests/fixtures/check_hosts/slmicro61_lp.txt");
        for &exit in OTHER_EXITS.iter().filter(|&&e| e != 7) {
            assert_eq!(
                judge_patches(&log(none, "", exit)),
                (
                    Status::Unknown,
                    format!("zypper lp exited {exit}: No updates found.")
                )
            );
        }
    }

    /// Shapes beside the captured two: a row whose status is not `needed`, a
    /// row with a cell too few, a table with no row, both answers at once,
    /// and neither.
    #[test]
    fn unrecognised_patch_lists_are_unknown() {
        let captured = include_str!("../../tests/fixtures/check_hosts/sles15sp6_lp.txt");
        let no_rows: String = captured
            .lines()
            .filter(|l| !l.starts_with("SLES-LTSS"))
            .map(|l| format!("{l}\n"))
            .collect();
        for (out, want) in [
            (
                captured.replacen("| needed |", "| applied |", 1),
                "unrecognised zypper lp row: SLES-LTSS:15-SP6::update | \
                 SUSE-SLE-Product-SLES-15-SP6-LTSS-2026-5327 | security | important | reboot      \
                 | applied |",
            ),
            (
                captured.replacen("| -     | Security update for xen", "", 1),
                "unrecognised zypper lp row: SLES-LTSS:15-SP6::update | \
                 SUSE-SLE-Product-SLES-15-SP6-LTSS-2026-5327 | security | important | reboot      \
                 | needed",
            ),
            (
                no_rows,
                "unrecognised zypper lp output: a table with no row",
            ),
            (
                format!("{captured}No updates found.\n"),
                "unrecognised zypper lp output: Repository               | Name",
            ),
            (
                "Loading repository data...\nReading installed packages...\n".to_owned(),
                "unrecognised zypper lp output: (none)",
            ),
        ] {
            let (status, detail) = judge_patches(&log(&out, "", 0));
            assert_eq!(status, Status::Unknown, "{out}");
            assert!(detail.starts_with(want), "{detail:?} / {want:?}");
        }
    }

    #[test]
    fn captured_needs_rebooting_is_ok_on_a_read_write_root() {
        assert_eq!(
            reboot(
                &log(
                    include_str!("../../tests/fixtures/check_hosts/sles15sp6_needs_rebooting.txt"),
                    "",
                    0
                ),
                SLES
            ),
            (
                Status::Ok,
                "zypper needs-rebooting: reboot is probably not necessary".to_owned()
            )
        );
    }

    /// `102` is zypper's documented "reboot needed"; its text is not
    /// captured, so only the exit code is read.
    #[test]
    fn needs_rebooting_exit_102_warns_and_others_are_unknown() {
        assert_eq!(
            reboot(&log("Reboot is suggested.\n", "", 102), SLES),
            (
                Status::Warn,
                "a reboot is needed: zypper needs-rebooting exited 102: Reboot is suggested."
                    .to_owned()
            )
        );
        assert_eq!(reboot(&log(LOCKED, "", 7), SLES).0, Status::Unknown);
        let fine = include_str!("../../tests/fixtures/check_hosts/sles15sp6_needs_rebooting.txt");
        for &exit in OTHER_EXITS {
            assert_eq!(
                reboot(&log(fine, "", exit), SLES).0,
                Status::Unknown,
                "{exit}"
            );
        }
        assert_eq!(
            reboot(&log("", "", 0), SLES),
            (
                Status::Unknown,
                "unrecognised zypper needs-rebooting output: (none)".to_owned()
            )
        );
    }

    /// The read-only root probe's stdout, built from captured parts.
    fn snapshot_out(needs: &str, needs_exit: i16, mount: &str, default: &str) -> String {
        format!("{needs}mtui: exit {needs_exit}\n{mount}mtui: exit 0\n{default}mtui: exit 0\n")
    }

    const MICRO_NEEDS: &str =
        include_str!("../../tests/fixtures/check_hosts/slmicro61_needs_rebooting.txt");

    #[test]
    fn captured_read_only_roots_boot_their_default_snapshot() {
        for (mount, default, id) in [
            (
                include_str!("../../tests/fixtures/check_hosts/slmicro61_root_mount.txt"),
                include_str!("../../tests/fixtures/check_hosts/slmicro61_get_default.txt"),
                3840,
            ),
            (
                include_str!("../../tests/fixtures/check_hosts/sles161_root_mount.txt"),
                include_str!("../../tests/fixtures/check_hosts/sles161_get_default.txt"),
                2494,
            ),
        ] {
            let want = (
                Status::Ok,
                format!(
                    "zypper needs-rebooting: reboot is probably not necessary; the booted \
                     snapshot is the default (subvolume {id})"
                ),
            );
            assert_eq!(
                reboot(
                    &log(&snapshot_out(MICRO_NEEDS, 0, mount, default), "", 0),
                    MICRO
                ),
                want
            );
            // The last `/` entry is the one mounted on top.
            let stacked = format!("rootfs / rootfs rw,subvolid=5 0 0\n{mount}");
            assert_eq!(
                reboot(
                    &log(&snapshot_out(MICRO_NEEDS, 0, &stacked, default), "", 0),
                    MICRO
                ),
                want
            );
        }
    }

    /// Constructed from the captured lines: no pending snapshot was found on
    /// any host, so the default ID is changed by hand.
    #[test]
    fn a_default_snapshot_other_than_the_booted_one_warns_first() {
        let mount = include_str!("../../tests/fixtures/check_hosts/slmicro61_root_mount.txt");
        let default = include_str!("../../tests/fixtures/check_hosts/slmicro61_get_default.txt")
            .replace("ID 3840 ", "ID 3841 ")
            .replace("/189/", "/190/");
        assert_eq!(
            reboot(
                &log(&snapshot_out(MICRO_NEEDS, 0, mount, &default), "", 0),
                MICRO
            ),
            (
                Status::Warn,
                "a snapshot is pending: the default subvolume 3841 is not the booted 3840; \
                 zypper needs-rebooting: reboot is probably not necessary"
                    .to_owned()
            )
        );
    }

    #[test]
    fn an_unreadable_snapshot_part_is_unknown() {
        let mount = include_str!("../../tests/fixtures/check_hosts/slmicro61_root_mount.txt");
        let default = include_str!("../../tests/fixtures/check_hosts/slmicro61_get_default.txt");
        let no_subvolid = mount.replace("subvolid=3840,", "");
        let other_mount = mount.replace(" / ", " /home ");
        for (out, want) in [
            (
                snapshot_out(MICRO_NEEDS, 0, &no_subvolid, default),
                "no subvolid for / in /proc/self/mounts",
            ),
            (
                snapshot_out(MICRO_NEEDS, 0, &other_mount, default),
                "no subvolid for / in /proc/self/mounts",
            ),
            (
                snapshot_out(MICRO_NEEDS, 0, mount, "ERROR: not a btrfs filesystem\n"),
                "unrecognised btrfs subvolume get-default output: ERROR: not a btrfs filesystem",
            ),
            (
                format!(
                    "{MICRO_NEEDS}mtui: exit 0\n{mount}mtui: exit 0\n\
                     sh: btrfs: command not found\nmtui: exit 127\n"
                ),
                "btrfs subvolume get-default exited 127: sh: btrfs: command not found",
            ),
            (
                format!("{MICRO_NEEDS}mtui: exit 0\n{mount}mtui: exit 1\n{default}mtui: exit 0\n"),
                "grep of /proc/self/mounts exited 1",
            ),
        ] {
            let (status, detail) = reboot(&log(&out, "", 0), MICRO);
            assert_eq!(status, Status::Unknown, "{out}");
            assert!(detail.starts_with(want), "{detail:?} / {want:?}");
            assert!(
                detail.ends_with("; zypper needs-rebooting: reboot is probably not necessary"),
                "{detail}"
            );
        }
    }

    /// A pending snapshot is not hidden by a lock that makes zypper's part
    /// unknown, and the probe's output must be exactly its three parts.
    #[test]
    fn the_read_only_root_probe_reads_each_part_and_nothing_else() {
        let mount = include_str!("../../tests/fixtures/check_hosts/slmicro61_root_mount.txt");
        let default = include_str!("../../tests/fixtures/check_hosts/slmicro61_get_default.txt")
            .replace("ID 3840 ", "ID 3841 ");
        let (status, detail) = reboot(
            &log(&snapshot_out(LOCKED, 7, mount, &default), "", 0),
            MICRO,
        );
        assert_eq!(status, Status::Unknown);
        assert_eq!(
            detail,
            "zypper needs-rebooting exited 7, the ZYpp lock is held: System management is \
             locked by the application with pid 31715 (zypper).; a snapshot is pending: the \
             default subvolume 3841 is not the booted 3840"
        );
        let whole = snapshot_out(MICRO_NEEDS, 0, mount, &default);
        for bad in [
            format!("{whole}trailing\n"),
            whole.replacen("mtui: exit 0\n", "", 1),
            format!("{whole}mtui: exit 0\n"),
        ] {
            assert_eq!(
                reboot(&log(&bad, "", 0), MICRO),
                (
                    Status::Unknown,
                    "unrecognised reboot probe output".to_owned()
                ),
                "{bad}"
            );
        }
        assert_eq!(
            reboot(&log(&whole, "sh: fork failed\n", 2), MICRO),
            (
                Status::Unknown,
                "the reboot probe exited 2: sh: fork failed".to_owned()
            )
        );
    }

    #[test]
    fn the_reboot_probe_depends_on_the_root_mode() {
        assert_eq!(command(CheckName::Reboot, SLES, &opts(&[])), REBOOT_PROBE);
        assert_eq!(
            command(CheckName::Reboot, MICRO, &opts(&[])),
            "LC_ALL=C sh -c 't=; if command -v timeout >/dev/null 2>&1; then t=\"timeout --kill-after=5 50\"; \
             fi; $t zypper -n needs-rebooting 2>&1; echo \"mtui: exit $?\"; grep -E \" / \" \
             /proc/self/mounts 2>&1; echo \"mtui: exit $?\"; btrfs subvolume get-default / \
             2>&1; echo \"mtui: exit $?\"'"
        );
    }

    // --- the group driver ------------------------------------------------------

    const DF: &str = "LC_ALL=C df -Pk /";
    const SYSTEMCTL: &str = "LC_ALL=C systemctl --failed --no-legend --plain --no-pager";
    const REPOS: &str = "LC_ALL=C sh -c 'd=/etc/zypp/repos.d; if [ ! -d \"$d\" ]; then echo \
                         \"mtui: no repository directory\"; exit 0; fi; set -- \"$d\"/*.repo; if [ \
                         ! -e \"$1\" ] && [ ! -L \"$1\" ]; then echo \"mtui: no repository file\"; \
                         exit 0; fi; exec grep \
                         -h -e \"^\\[\" -- \"$@\"'";
    const KERNELS: &str = "kernel-64kb kernel-azure kernel-default kernel-default-base \
                           kernel-kvmsmall kernel-preempt kernel-rt kernel-zfcpdump kernel-pae kernel-ppc64 \
                           kernel-xen kernel-bigsmp kernel-trace kernel-ec2";

    const VERIFY_PROBE: &str = "LC_ALL=C sh -c 't=; if command -v timeout >/dev/null 2>&1; \
                                then t=\"timeout --kill-after=5 50\"; fi; $t zypper -n --no-refresh verify \
                                --dry-run; exit $?'";
    const LP_PROBE: &str = "LC_ALL=C sh -c 't=; if command -v timeout >/dev/null 2>&1; then \
                            t=\"timeout --kill-after=5 50\"; fi; $t zypper -n --no-refresh lp; exit $?'";
    const REBOOT_PROBE: &str = "LC_ALL=C sh -c 't=; if command -v timeout >/dev/null 2>&1; then \
                                t=\"timeout --kill-after=5 50\"; fi; $t zypper -n needs-rebooting; exit $?'";

    /// The zypper probes' commands on a read-write root.
    fn zypper_probes() -> [String; 3] {
        [VERIFY_PROBE, LP_PROBE, REBOOT_PROBE].map(str::to_owned)
    }

    /// The zypper probes' captured healthy answers (SLES 15-SP6).
    fn with_healthy_zypper(conn: MockConnection) -> MockConnection {
        conn.with_response(
            VERIFY_PROBE,
            log(
                include_str!("../../tests/fixtures/check_hosts/sles15sp6_verify.txt"),
                "",
                0,
            ),
        )
        .with_response(
            LP_PROBE,
            log(
                include_str!("../../tests/fixtures/check_hosts/slmicro61_lp.txt"),
                "",
                0,
            ),
        )
        .with_response(
            REBOOT_PROBE,
            log(
                include_str!("../../tests/fixtures/check_hosts/sles15sp6_needs_rebooting.txt"),
                "",
                0,
            ),
        )
    }

    fn rpm_command(core: &str) -> String {
        format!(
            "LC_ALL=C rpm -q --queryformat \"%{{Name}} %{{Version}}-%{{Release}}\n\" -- {core} \
             {KERNELS}"
        )
    }

    fn sles_rpm() -> String {
        rpm_command("rpm zypper glibc systemd bash")
    }

    /// A mock whose every unscripted command fails, so no test passes by
    /// leaving a probe unscripted.
    fn mock(name: &str) -> MockConnection {
        MockConnection::new(name).with_default(log("", "unscripted command", 127))
    }

    fn healthy_df() -> CommandLog {
        df("/dev/vda3 41922560 9452292 31929116 23% /")
    }

    /// A SLES 15 host answering every probe healthily.
    fn healthy(name: &str) -> MockConnection {
        with_healthy_zypper(
            mock(name)
                .with_response(
                    sles_rpm(),
                    log(&rpm_out(SLES, &[], &other_kernels()), "", 7),
                )
                .with_response(DF, healthy_df())
                .with_response(SYSTEMCTL, log("", "", 0))
                .with_response(REPOS, log(REPO_HEADERS, "", 0)),
        )
    }

    fn target(name: &str, conn: MockConnection, product: &str, version: &str) -> Target {
        let mut t = Target::with_connection(name, TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new(product, version, "x86_64"),
                BTreeSet::new(),
                false,
            ),
            Transactional::No,
        );
        t
    }

    fn sles(name: &str, conn: MockConnection) -> Target {
        target(name, conn, "SLES", "15-SP5")
    }

    fn names_of(hosts: &[&str]) -> Vec<String> {
        hosts.iter().map(|h| (*h).to_owned()).collect()
    }

    async fn check(group: &mut HostsGroup, hosts: &[&str]) -> HealthReport {
        group
            .check_health(&names_of(hosts), &opts(&[]), &CancellationToken::new())
            .await
    }

    fn statuses(health: &HostHealth) -> Vec<(CheckName, Status)> {
        health.checks.iter().map(|c| (c.name, c.status)).collect()
    }

    fn not_checked(health: &HostHealth) -> Vec<CheckName> {
        health.not_checked.iter().map(|n| n.name).collect()
    }

    #[tokio::test]
    async fn a_healthy_host_sends_exactly_the_read_only_probes_and_leaves_no_trace() {
        let pool = b"1:alice:42:mtui pool SUSE:Maintenance:9:9\n".to_vec();
        let conn = healthy("h1").with_file(POOL_LOCK_PATH, pool.clone());
        let handle = conn.clone();
        let mut group = HostsGroup::new(vec![sles("h1", conn)], false);

        let report = check(&mut group, &["h1"]).await;

        assert!(!report.cancelled);
        let health = &report.hosts[0];
        assert_eq!(health.verdict(), Status::Ok, "{health:?}");
        assert_eq!(
            statuses(health),
            CheckName::ALL.map(|c| (c, Status::Ok)).to_vec()
        );
        assert!(health.not_checked.is_empty());
        let mut probes = vec![
            sles_rpm(),
            DF.to_owned(),
            SYSTEMCTL.to_owned(),
            REPOS.to_owned(),
        ];
        probes.extend(zypper_probes());
        assert_eq!(handle.commands(), probes);
        assert_eq!(
            handle.sftp_ops(),
            vec![MockSftpOp::Open(TARGET_LOCK_PATH.into()); 3]
        );
        assert_eq!(handle.file_contents(TARGET_LOCK_PATH), None);
        assert_eq!(handle.file_contents(POOL_LOCK_PATH), Some(pool));
        assert!(
            group.get("h1").unwrap().out().is_empty(),
            "probes reached the host log"
        );
    }

    const FOREIGN_LOCK: &[u8] = b"1700000000:alice:4242:their update\n";

    #[tokio::test]
    async fn another_sessions_operation_lock_keeps_the_zypper_probes_off_the_host() {
        let conn = healthy("h1").with_file(TARGET_LOCK_PATH, FOREIGN_LOCK.to_vec());
        let handle = conn.clone();
        let mut group = HostsGroup::new(vec![sles("h1", conn)], false);

        let report = check(&mut group, &["h1"]).await;

        let h = &report.hosts[0];
        assert_eq!(
            handle.commands(),
            vec![
                sles_rpm(),
                DF.to_owned(),
                SYSTEMCTL.to_owned(),
                REPOS.to_owned()
            ]
        );
        assert!(
            h.checks[..4].iter().all(|c| c.status == Status::Ok),
            "{h:?}"
        );
        let held = "not run: the operation lock is held by alice since Tuesday, 14.11.2023 \
                    22:13 UTC; if no other mtui is claiming it, `unlock -t <host> --force` removes it, or \
                    `[lock] stale_age` reaps it; meanwhile a zypper probe could make its \
                    transaction exit 7";
        assert_eq!(
            h.checks[4..]
                .iter()
                .map(|c| (c.name, c.status, c.detail.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (CheckName::Dependencies, Status::Unknown, held),
                (CheckName::Patches, Status::Unknown, held),
                (CheckName::Reboot, Status::Unknown, held),
            ]
        );
        assert_eq!(
            handle.sftp_ops(),
            vec![MockSftpOp::Open(TARGET_LOCK_PATH.into()); 3]
        );
        assert_eq!(
            handle.file_contents(TARGET_LOCK_PATH),
            Some(FOREIGN_LOCK.to_vec())
        );
    }

    /// A lock file that cannot be parsed may be a claim being written.
    #[tokio::test]
    async fn an_unreadable_operation_lock_also_keeps_the_zypper_probes_off() {
        let conn = healthy("h1").with_file(TARGET_LOCK_PATH, b"garbage".to_vec());
        let handle = conn.clone();
        let mut group = HostsGroup::new(vec![sles("h1", conn)], false);

        let report = check(&mut group, &["h1"]).await;

        assert_eq!(handle.commands().len(), 4);
        assert_eq!(
            report.hosts[0].checks[4].detail,
            "not run: the operation lock file is present but unreadable; if no other mtui is \
             claiming it, `unlock -t <host> --force` removes it, or `[lock] stale_age` reaps it; \
             meanwhile a zypper probe could make its transaction exit 7"
        );
        assert_eq!(
            handle.file_contents(TARGET_LOCK_PATH),
            Some(b"garbage".to_vec())
        );
    }

    /// zypper 1.6 has no `needs-rebooting`: listed as not checked, not
    /// unknown, and not sent, so a held lock cannot make it unknown either.
    #[tokio::test]
    async fn an_sle11_host_lists_reboot_as_not_checked() {
        let rpm = rpm_command("rpm zypper glibc bash");
        for lock in [None, Some(FOREIGN_LOCK)] {
            let mut conn = with_healthy_zypper(
                mock("old")
                    .with_response(
                        rpm.clone(),
                        log(&rpm_out(SLE11, &[], &other_kernels()), "", 7),
                    )
                    .with_response(DF, healthy_df())
                    .with_response(REPOS, log(REPO_HEADERS, "", 0)),
            );
            if let Some(lock) = lock {
                conn = conn.with_file(TARGET_LOCK_PATH, lock.to_vec());
            }
            let handle = conn.clone();
            let mut group = HostsGroup::new(vec![target("old", conn, "SLES", "11-SP4")], false);

            let report = check(&mut group, &["old"]).await;

            let h = &report.hosts[0];
            let want = if lock.is_some() {
                Status::Unknown
            } else {
                Status::Ok
            };
            assert_eq!(h.verdict(), want, "{h:?}");
            assert_eq!(
                h.checks.iter().map(|c| c.name).collect::<Vec<_>>(),
                vec![
                    CheckName::Packages,
                    CheckName::RootSpace,
                    CheckName::TestRepositories,
                    CheckName::Dependencies,
                    CheckName::Patches
                ]
            );
            assert_eq!(
                h.not_checked,
                vec![
                    NotApplicable {
                        name: CheckName::FailedUnits,
                        reason: "SLE 11 has no systemd"
                    },
                    NotApplicable {
                        name: CheckName::Reboot,
                        reason: "zypper on this host has no needs-rebooting command"
                    }
                ]
            );
            assert!(!handle.commands().contains(&REBOOT_PROBE.to_owned()));
        }
    }

    /// The operation lock is re-read before each zypper probe, so one taken
    /// after `dependencies` ran keeps `patches` and `reboot` off the host.
    #[tokio::test(start_paused = true)]
    async fn a_lock_taken_between_zypper_probes_keeps_the_later_ones_off() {
        let conn = healthy("h1").with_run_delay(Duration::from_secs(1));
        let mut writer = conn.clone();
        let handle = conn.clone();
        let mut group = HostsGroup::new(vec![sles("h1", conn)], false);

        let (report, ()) = tokio::join!(check(&mut group, &["h1"]), async {
            // The four other probes take a second each; `dependencies` is in flight.
            tokio::time::sleep(Duration::from_millis(4500)).await;
            assert_eq!(
                handle.commands().last().map(String::as_str),
                Some(VERIFY_PROBE)
            );
            writer
                .sftp_write(Path::new(TARGET_LOCK_PATH), FOREIGN_LOCK, false)
                .await
                .unwrap();
        });

        let h = &report.hosts[0];
        assert_eq!(
            statuses(h)[4..],
            [
                (CheckName::Dependencies, Status::Ok),
                (CheckName::Patches, Status::Unknown),
                (CheckName::Reboot, Status::Unknown),
            ]
        );
        assert_eq!(
            handle.commands().last().map(String::as_str),
            Some(VERIFY_PROBE)
        );
    }

    /// A lock file the SFTP server refuses to open is not a free lock.
    #[tokio::test]
    async fn an_operation_lock_that_cannot_be_opened_keeps_the_zypper_probes_off() {
        let conn = healthy("h1").with_open_error(TARGET_LOCK_PATH);
        let handle = conn.clone();
        let mut group = HostsGroup::new(vec![sles("h1", conn)], false);

        let report = check(&mut group, &["h1"]).await;

        assert_eq!(handle.commands().len(), 4, "{:?}", handle.commands());
        let h = &report.hosts[0];
        for c in &h.checks[4..] {
            assert_eq!(c.status, Status::Unknown);
            assert!(
                c.detail
                    .starts_with("not run: the operation lock could not be read ("),
                "{}",
                c.detail
            );
            assert!(
                c.detail
                    .ends_with("), and a zypper probe could make its transaction exit 7"),
                "{}",
                c.detail
            );
        }
        assert_eq!(h.checks.len(), 7);
    }

    /// The session's own operation lock (same user and PID) does not keep its
    /// own zypper probes off the host.
    #[tokio::test]
    async fn this_sessions_own_operation_lock_still_sends_the_zypper_probes() {
        let user = sles("probe", mock("probe")).lock_user();
        let own = format!("1700000000:{user}:{}:testing\n", std::process::id());
        let conn = healthy("h1").with_file(TARGET_LOCK_PATH, own.into_bytes());
        let handle = conn.clone();
        let mut group = HostsGroup::new(vec![sles("h1", conn)], false);

        let report = check(&mut group, &["h1"]).await;

        let h = &report.hosts[0];
        assert_eq!(h.verdict(), Status::Ok, "{h:?}");
        assert!(handle.commands().ends_with(&zypper_probes()));
    }

    /// A lock read that gives no answer stops the host like a probe that
    /// gives none.
    #[tokio::test(start_paused = true)]
    async fn an_operation_lock_read_without_an_answer_stops_the_host() {
        let conn = healthy("h1").with_sftp_session_delay(PROBE_LIMIT + Duration::from_secs(1));
        let handle = conn.clone();
        let mut group = HostsGroup::new(vec![sles("h1", conn)], false);

        let report = check(&mut group, &["h1"]).await;

        assert_eq!(handle.commands().len(), 4);
        let h = &report.hosts[0];
        assert_eq!(
            h.checks[4..]
                .iter()
                .map(|c| (c.status, c.detail.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (
                    Status::Unknown,
                    "not run: the operation lock could not be read within 60 s, and a zypper \
                     probe could make its transaction exit 7"
                ),
                (
                    Status::Unknown,
                    "not run: an earlier probe on this host gave no answer"
                ),
                (
                    Status::Unknown,
                    "not run: an earlier probe on this host gave no answer"
                ),
            ]
        );
    }

    /// One lock read fans out over every due host and gates each on its own
    /// answer: a free host is probed, a held one and one without an answer are not.
    #[tokio::test(start_paused = true)]
    async fn the_lock_read_gates_each_host_on_its_own_answer() {
        let free = healthy("free");
        let held = healthy("held").with_file(TARGET_LOCK_PATH, FOREIGN_LOCK.to_vec());
        let hung = healthy("hung").with_sftp_session_delay(PROBE_LIMIT + Duration::from_secs(1));
        let handles = [free.clone(), held.clone(), hung.clone()];
        let mut group = HostsGroup::new(
            vec![sles("free", free), sles("held", held), sles("hung", hung)],
            false,
        );

        let report = check(&mut group, &["free", "held", "hung"]).await;

        let base = vec![
            sles_rpm(),
            DF.to_owned(),
            SYSTEMCTL.to_owned(),
            REPOS.to_owned(),
        ];
        let mut probed = base.clone();
        probed.extend(zypper_probes());
        assert_eq!(handles[0].commands(), probed);
        assert_eq!(handles[1].commands(), base);
        assert_eq!(handles[2].commands(), base);
        let zypper_details = |h: &HostHealth| {
            h.checks[4..]
                .iter()
                .map(|c| (c.status, c.detail.clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            report.hosts[0].verdict(),
            Status::Ok,
            "{:?}",
            report.hosts[0]
        );
        let held_detail = LockGate::Held {
            holder: "the operation lock is held by alice since Tuesday, 14.11.2023 22:13 UTC"
                .to_owned(),
            may_be_stale: true,
        }
        .detail();
        assert_eq!(
            zypper_details(&report.hosts[1]),
            vec![(Status::Unknown, held_detail); 3]
        );
        let earlier = "not run: an earlier probe on this host gave no answer".to_owned();
        assert_eq!(
            zypper_details(&report.hosts[2]),
            vec![
                (Status::Unknown, LockGate::NoAnswer.detail()),
                (Status::Unknown, earlier.clone()),
                (Status::Unknown, earlier),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_no_output_timeout_is_raised_for_a_probe_and_restored_after() {
        let conn = healthy("h1").with_run_delay(Duration::from_secs(1));
        let handle = conn.clone();
        let mut t = sles("h1", conn);
        t.set_timeout(NonZeroU64::new(10).unwrap());
        let mut group = HostsGroup::new(vec![t], false);

        let (report, during) = tokio::join!(check(&mut group, &["h1"]), async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            handle.command_timeout()
        });

        assert_eq!(report.hosts[0].verdict(), Status::Ok);
        assert!(during > PROBE_LIMIT, "{during:?}");
        assert_eq!(handle.command_timeout(), Duration::from_secs(10));
    }

    #[tokio::test]
    async fn a_healthy_read_only_root_host_also_reads_its_default_snapshot() {
        let snapshot_probe = command(CheckName::Reboot, MICRO, &opts(&[]));
        let answer = snapshot_out(
            MICRO_NEEDS,
            0,
            include_str!("../../tests/fixtures/check_hosts/slmicro61_root_mount.txt"),
            include_str!("../../tests/fixtures/check_hosts/slmicro61_get_default.txt"),
        );
        let conn = healthy("m1").with_response(snapshot_probe.clone(), log(&answer, "", 0));
        let handle = conn.clone();
        let mut micro = target("m1", conn, "SL-Micro", "6.1");
        micro.set_system(micro.system().clone(), Transactional::Yes);
        let mut group = HostsGroup::new(vec![micro], false);

        let report = check(&mut group, &["m1"]).await;

        let h = &report.hosts[0];
        assert_eq!(h.verdict(), Status::Ok, "{h:?}");
        assert!(h.not_checked.is_empty());
        assert_eq!(handle.commands().len(), 7);
        assert_eq!(handle.commands()[6], snapshot_probe);
        assert_eq!(
            h.checks[6].detail,
            "zypper needs-rebooting: reboot is probably not necessary; the booted snapshot is \
             the default (subvolume 3840)"
        );
    }

    #[tokio::test]
    async fn a_healthy_sle11_host_is_ok_without_systemd() {
        let rpm = rpm_command("rpm zypper glibc bash");
        // The zypper answers are 15-SP6's: none is captured on SLE 11.
        let conn = with_healthy_zypper(
            mock("old")
                .with_response(
                    rpm.clone(),
                    log(&rpm_out(SLE11, &[], &other_kernels()), "", 7),
                )
                .with_response(DF, healthy_df())
                .with_response(REPOS, log(REPO_HEADERS, "", 0)),
        );
        let handle = conn.clone();
        let mut group = HostsGroup::new(vec![target("old", conn, "SLES", "11-SP3")], false);

        let report = check(&mut group, &["old"]).await;

        let h = &report.hosts[0];
        assert_eq!(h.verdict(), Status::Ok, "{h:?}");
        assert_eq!(
            not_checked(h),
            vec![CheckName::FailedUnits, CheckName::Reboot]
        );
        let mut probes = vec![rpm, DF.to_owned(), REPOS.to_owned()];
        probes.extend(zypper_probes().into_iter().take(2));
        assert_eq!(handle.commands(), probes);
    }

    #[tokio::test]
    async fn truncated_output_is_unknown() {
        let conn = healthy("h1").with_response(DF, healthy_df().with_flags(true, false));
        let mut group = HostsGroup::new(vec![sles("h1", conn)], false);
        let report = check(&mut group, &["h1"]).await;
        let root = &report.hosts[0].checks[1];
        assert_eq!(
            (root.name, root.status, root.detail.as_str()),
            (
                CheckName::RootSpace,
                Status::Unknown,
                "the output was cut off, so it is not read"
            )
        );
    }

    /// The fixture guard itself: a host left unscripted reads unknown on
    /// every check, so a test cannot pass by omitting a probe.
    #[tokio::test]
    async fn an_unscripted_host_is_unknown_on_every_check() {
        let mut group = HostsGroup::new(vec![sles("h1", mock("h1"))], false);
        let report = check(&mut group, &["h1"]).await;
        assert_eq!(
            statuses(&report.hosts[0]),
            CheckName::ALL.map(|c| (c, Status::Unknown)).to_vec()
        );
    }

    #[tokio::test]
    async fn hosts_that_cannot_be_checked_are_named_unknown_and_sent_nothing() {
        let disabled = healthy("off");
        let disabled_handle = disabled.clone();
        let mut off = sles("off", disabled);
        off.set_state(TargetState::Disabled);
        let yum = mock("rh");
        let yum_handle = yum.clone();
        let mut unconnected = Target::new(
            &mtui_config::Config::default(),
            "gone",
            TargetState::Enabled,
        );
        unconnected.set_system(
            System::new(
                SystemProduct::new("SLES", "15-SP5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            Transactional::No,
        );
        let mut group = HostsGroup::new(
            vec![
                off,
                target("rh", yum, "rhel", "9"),
                unconnected,
                target("odd", mock("odd"), "unknown", ""),
                sles("h1", healthy("h1")),
            ],
            false,
        );

        let report = check(
            &mut group,
            &["off", "rh", "gone", "odd", "h1", "ghost", "h1"],
        )
        .await;

        let got: Vec<(&str, Status, Option<NotChecked>, usize)> = report
            .hosts
            .iter()
            .map(|h| {
                (
                    h.host.as_str(),
                    h.verdict(),
                    h.skipped.clone(),
                    h.checks.len(),
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                ("off", Status::Unknown, Some(NotChecked::Disabled), 0),
                ("rh", Status::Unknown, Some(NotChecked::Yum), 0),
                ("gone", Status::Unknown, Some(NotChecked::NotConnected), 0),
                (
                    "odd",
                    Status::Unknown,
                    Some(NotChecked::UnknownSystem("unknown".to_owned())),
                    0
                ),
                ("h1", Status::Ok, None, 7),
                ("ghost", Status::Unknown, Some(NotChecked::NotConnected), 0),
            ]
        );
        assert!(disabled_handle.commands().is_empty());
        assert!(yum_handle.commands().is_empty());
    }

    #[test]
    fn an_unknown_system_is_named_as_one_bounded_line() {
        assert_eq!(
            NotChecked::UnknownSystem("gentoo".to_owned()).to_string(),
            "not checked: base product \"gentoo\" maps to no known release"
        );
        assert_eq!(
            NotChecked::UnknownSystem(mtui_types::fixtures::hostile_field("gentoo")).to_string(),
            format!(
                "not checked: base product \"{}\" maps to no known release",
                mtui_types::fixtures::hostile_field_shown("gentoo")
            )
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_host_that_hangs_is_bounded_and_does_not_hold_the_others() {
        let stuck = healthy("slow").with_run_delay(PROBE_LIMIT * 10);
        let stuck_handle = stuck.clone();
        let mut group =
            HostsGroup::new(vec![sles("slow", stuck), sles("h1", healthy("h1"))], false);

        let start = tokio::time::Instant::now();
        let report = check(&mut group, &["slow", "h1"]).await;

        assert!(start.elapsed() < PROBE_LIMIT * 2, "{:?}", start.elapsed());
        let slow = &report.hosts[0];
        assert_eq!(slow.checks[0].detail, "no answer within 60 s");
        assert!(
            slow.checks[1..].iter().all(|c| c.status == Status::Unknown
                && c.detail == "not run: an earlier probe on this host gave no answer"),
            "{slow:?}"
        );
        assert_eq!(stuck_handle.commands(), vec![sles_rpm()]);
        assert_eq!(report.hosts[1].verdict(), Status::Ok);
    }

    #[tokio::test]
    async fn a_probe_that_could_not_run_stops_that_host() {
        let conn = healthy("h1").with_timeout(DF);
        let handle = conn.clone();
        let mut group = HostsGroup::new(vec![sles("h1", conn)], false);
        let report = check(&mut group, &["h1"]).await;
        let h = &report.hosts[0];
        assert_eq!(h.checks[0].status, Status::Ok);
        assert_eq!(
            (h.checks[1].status, h.checks[1].detail.as_str()),
            (Status::Unknown, "no output before the command timeout")
        );
        assert_eq!(handle.commands(), vec![sles_rpm(), DF.to_owned()]);
    }

    #[tokio::test]
    async fn a_cancel_between_probes_keeps_what_ran_and_marks_the_rest() {
        let token = CancellationToken::new();
        let conn = healthy("h1").with_cancel_on_command(DF, token.clone());
        let handle = conn.clone();
        let mut group = HostsGroup::new(vec![sles("h1", conn)], false);

        let report = group
            .check_health(&names_of(&["h1"]), &opts(&[]), &token)
            .await;

        assert!(report.cancelled);
        let h = &report.hosts[0];
        assert_eq!(
            statuses(h)[..2],
            [
                (CheckName::Packages, Status::Ok),
                (CheckName::RootSpace, Status::Ok)
            ]
        );
        assert!(
            h.checks[2..].iter().all(|c| c.status == Status::Unknown
                && c.detail == "not run: cancelled"
                && c.stopped_by_cancel),
            "{h:?}"
        );
        assert!(h.checks[..2].iter().all(|c| !c.stopped_by_cancel), "{h:?}");
        assert_eq!(handle.commands(), vec![sles_rpm(), DF.to_owned()]);
        assert_eq!(h.verdict(), Status::Unknown);
    }

    #[test]
    fn verdict_is_the_worst_check_ignores_not_applicable_and_is_unknown_without_checks() {
        let mut h = HostHealth {
            host: "h".to_owned(),
            skipped: None,
            checks: Vec::new(),
            not_checked: vec![NotApplicable {
                name: CheckName::FailedUnits,
                reason: "n/a",
            }],
        };
        assert_eq!(h.verdict(), Status::Unknown);
        for (status, want) in [
            (Status::Ok, Status::Ok),
            (Status::Warn, Status::Warn),
            (Status::Unknown, Status::Unknown),
            (Status::Fail, Status::Fail),
            (Status::Ok, Status::Fail),
        ] {
            h.checks.push(CheckResult {
                name: CheckName::Packages,
                status,
                detail: String::new(),
                stopped_by_cancel: false,
            });
            assert_eq!(h.verdict(), want);
        }
        h.skipped = Some(NotChecked::Disabled);
        h.checks.truncate(1);
        assert_eq!(h.verdict(), Status::Unknown);
    }
}
