//! Integration test for `impl OperationGroup for HostsGroup` — the binding that
//! drives the install/uninstall
//! [`Operation`](mtui_hosts::Operation) template against a real
//! [`HostsGroup`](mtui_hosts::HostsGroup) via an injected
//! [`PlanProvider`](mtui_hosts::PlanProvider).
//!
//! This drives the template against the real group so the binding itself
//! (plans → run → check → reboot → last_output) is exercised, with hosts backed
//! by [`MockConnection`] so it stays offline and fast.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use mtui_hosts::history::{self, EarlierKind};
use mtui_hosts::target::removal::{
    CHAIN_BASE_PROBE, DryRun, DryRuns, ROOT_SNAPSHOT_PROBE, Unchecked, probe_removals,
};
use mtui_hosts::{
    Check, CheckArgs, CheckFailure, Doer, HostError, HostsGroup, Operation, OperationGroup,
    PlanProvider, RebootFailure, RebootFailureCause, Target,
};
use mtui_types::enums::TargetState;
use mtui_types::hostlog::CommandLog;
use mtui_types::system::{System, SystemProduct};

/// A [`PlanProvider`] that returns a fixed doer and records every
/// `(role, release, transactional)` lookup, so tests can assert the key
/// derivation. A configured `missing` release surfaces the role's error.
struct RecordingProvider {
    lookups: Lookups,
    checked: Checked,
}

/// Shared log of `(role, release, transactional)` provider lookups.
type Lookups = Arc<Mutex<Vec<(String, String, bool)>>>;
/// Shared log of hostnames whose check fired.
type Checked = Arc<Mutex<Vec<String>>>;

impl RecordingProvider {
    fn new() -> (Self, Lookups, Checked) {
        let lookups: Lookups = Arc::new(Mutex::new(Vec::new()));
        let checked: Checked = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                lookups: lookups.clone(),
                checked: checked.clone(),
            },
            lookups,
            checked,
        )
    }
}

impl PlanProvider for RecordingProvider {
    fn doer(&self, role: &str, release: &str, transactional: bool) -> Result<Doer, HostError> {
        self.lookups
            .lock()
            .unwrap()
            .push((role.to_owned(), release.to_owned(), transactional));
        Ok(Doer::new(
            "zypper -n in -y -l $packages",
            "systemctl reboot",
        ))
    }

    fn check(&self, _role: &str, _release: &str, _transactional: bool) -> Check {
        let checked = self.checked.clone();
        Box::new(move |a: CheckArgs<'_>| {
            checked.lock().unwrap().push(a.hostname.to_owned());
            Ok(())
        })
    }
}

/// A [`MockConnection`]-backed target with a parsed base product so
/// `get_release()` resolves, and a settable transactional flag. Returns the
/// target alongside a handle to the mock so callers can assert issued commands.
fn target(
    hostname: &str,
    base_name: &str,
    version: &str,
    transactional: bool,
) -> (Target, mtui_hosts::MockConnection) {
    // A *fresh* boot id on every read models a host that really rebooted. A
    // fixture built with `with_default` alone answers both probes identically,
    // which the reboot lifecycle now correctly reads as "this host never went
    // down" — right for a test about that, wrong for every other test here.
    let conn = mtui_hosts::MockConnection::new(hostname)
        .with_default(CommandLog::new("", "done", "", 0, 1))
        .with_changing_boot_id();
    let handle = conn.clone();
    let mut t = Target::with_connection(hostname, TargetState::Enabled, Box::new(conn));
    let system = System::new(
        SystemProduct::new(base_name, version, "x86_64"),
        BTreeSet::new(),
        false,
    );
    t.set_system(system, transactional);
    (t, handle)
}

/// Splits a host's issued commands into the operation's own and the reboot
/// lifecycle's boot-id probes.
///
/// The probes are returned rather than discarded so a caller can pin how many
/// there were: filtering them away silently would make "two probes" (the
/// snapshot plus the verification) indistinguishable from one, or from none at
/// all — i.e. it would hide the deletion of either boot-id phase.
fn split_commands(conn: &mtui_hosts::MockConnection) -> (Vec<String>, Vec<String>) {
    conn.commands()
        .into_iter()
        .partition(|c| c != "cat /proc/sys/kernel/random/boot_id")
}

/// Just the operation's own commands.
fn package_commands(conn: &mtui_hosts::MockConnection) -> Vec<String> {
    split_commands(conn).0
}

/// How many boot-id probes a host saw.
fn probe_count(conn: &mtui_hosts::MockConnection) -> usize {
    split_commands(conn).1.len()
}

#[tokio::test]
async fn install_drives_doer_and_reboots_only_transactional() {
    let (provider, lookups, checked) = RecordingProvider::new();
    // h1: ordinary SLES 15 host. h2: transactional SL-Micro host.
    let (h1, m1) = target("h1", "SLES", "15.5", false);
    let (h2, m2) = target("h2", "SL-Micro", "6.0", true);
    let mut group = HostsGroup::new(vec![h1, h2], false).with_plan_provider(Arc::new(provider));

    let report = Operation::install(vec!["pkg-a".to_owned(), "pkg-b".to_owned()])
        .run(&mut group)
        .await
        .expect("a wired group installs");
    // Asserted, not discarded: this is the end-to-end healthy-reboot case, and
    // it is what makes the fixture's changing boot id load-bearing.
    assert!(report.reboot_failures.is_empty(), "{report:?}");
    assert!(report.check_failures.is_empty(), "{report:?}");

    // The provider was consulted for each host with the release derived from
    // its parsed system: SLES 15.5 -> "15", SL-Micro -> "slmicro".
    let mut looked = lookups.lock().unwrap().clone();
    looked.sort();
    assert_eq!(
        looked,
        vec![
            ("installer".to_owned(), "15".to_owned(), false),
            ("installer".to_owned(), "slmicro".to_owned(), true),
        ]
    );

    // The install command ran on both hosts with $packages substituted.
    assert_eq!(
        package_commands(&m1),
        vec!["zypper -n in -y -l pkg-a pkg-b".to_owned()]
    );
    // The non-transactional host was never rebooted — and never probed, which
    // the old exact-command-list assertion used to enforce.
    assert!(m1.fired_commands().is_empty());
    assert_eq!(m1.reconnect_count(), 0);
    assert_eq!(
        probe_count(&m1),
        0,
        "a non-transactional host is not probed"
    );

    // The transactional host ran only the install as a normal command; the
    // reboot is dispatched fire-and-forget (the reboot drops the connection),
    // then the host is reconnected — the `_reboot` lifecycle.
    assert_eq!(
        package_commands(&m2),
        vec!["zypper -n in -y -l pkg-a pkg-b".to_owned()]
    );
    assert_eq!(m2.fired_commands(), vec!["systemctl reboot".to_owned()]);
    assert_eq!(m2.reconnect_count(), 1);
    // Exactly two: the pre-reboot snapshot and the post-reboot verification.
    // Deleting either phase drops this to one.
    assert_eq!(probe_count(&m2), 2, "snapshot + verify");

    // The check fired once per host.
    let mut who = checked.lock().unwrap().clone();
    who.sort();
    assert_eq!(who, vec!["h1".to_owned(), "h2".to_owned()]);
}

/// One host's output as seen by [`OutputRecordingProvider`]'s check.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SeenOutput {
    hostname: String,
    stdout: String,
    exitcode: i32,
}

/// A [`PlanProvider`] whose check records the [`CheckArgs`] it is called with,
/// so a test can assert the check actually sees the host's post-run output
/// rather than a hostname-only stub.
struct OutputRecordingProvider {
    seen: Arc<Mutex<Vec<SeenOutput>>>,
}

impl PlanProvider for OutputRecordingProvider {
    fn doer(&self, _role: &str, _release: &str, _transactional: bool) -> Result<Doer, HostError> {
        Ok(Doer::new(
            "zypper -n in -y -l $packages",
            "systemctl reboot",
        ))
    }

    fn check(&self, _role: &str, _release: &str, _transactional: bool) -> Check {
        let seen = self.seen.clone();
        Box::new(move |a: CheckArgs<'_>| {
            seen.lock().unwrap().push(SeenOutput {
                hostname: a.hostname.to_owned(),
                stdout: a.stdout.to_owned(),
                exitcode: a.exitcode,
            });
            Ok(())
        })
    }
}

#[tokio::test]
async fn install_check_sees_the_hosts_post_run_output() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let provider = OutputRecordingProvider { seen: seen.clone() };
    let (h1, _m1) = target("h1", "SLES", "15.5", false);
    let mut group = HostsGroup::new(vec![h1], false).with_plan_provider(Arc::new(provider));

    let _ = Operation::install(vec!["pkg-a".to_owned()])
        .run(&mut group)
        .await
        .expect("a wired group installs");

    // `target()`'s mock answers every command with a fixed "done"/exit-0
    // `CommandLog`; the check must see exactly that snapshot, not a
    // hostname-only stub.
    assert_eq!(
        seen.lock().unwrap().clone(),
        vec![SeenOutput {
            hostname: "h1".to_owned(),
            stdout: "done".to_owned(),
            exitcode: 0,
        }]
    );
}

#[tokio::test]
async fn install_reports_a_transactional_host_that_never_reconnects() {
    // A transactional host reboots into an unreachable state: the run still
    // started (unlike a missing doer or a foreign lock), so it must not
    // return `Err`, but the lost host must be named in the report rather
    // than silently dropped.
    let (provider, _lookups, _checked) = RecordingProvider::new();
    let conn = mtui_hosts::MockConnection::new("h1")
        .with_default(CommandLog::new("", "done", "", 0, 1))
        .failing_reconnect();
    let handle = conn.clone();
    let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
    let system = System::new(
        SystemProduct::new("SL-Micro", "6.0", "x86_64"),
        BTreeSet::new(),
        false,
    );
    t.set_system(system, true);
    let mut group = HostsGroup::new(vec![t], false).with_plan_provider(Arc::new(provider));

    let report = Operation::install(vec!["pkg-a".to_owned()])
        .run(&mut group)
        .await
        .expect("the run started even though the reboot failed");

    assert_eq!(
        report.reboot_failures,
        vec![RebootFailure {
            host: "h1".to_owned(),
            cause: RebootFailureCause::Unreachable,
            reason: "failed to reconnect to h1".to_owned(),
        }]
    );
    assert_eq!(handle.reconnect_count(), 1);
}

/// A [`PlanProvider`] whose check always fails with a cancelled
/// [`CheckFailure`], so the report round-trip can be asserted end to end.
struct CancellingProvider;

impl PlanProvider for CancellingProvider {
    fn doer(&self, _role: &str, _release: &str, _transactional: bool) -> Result<Doer, HostError> {
        Ok(Doer::new(
            "zypper -n in -y -l $packages",
            "systemctl reboot",
        ))
    }

    fn check(&self, _role: &str, _release: &str, _transactional: bool) -> Check {
        Box::new(|_a: CheckArgs<'_>| Err(CheckFailure::cancelled("stopped at a checkpoint")))
    }
}

#[tokio::test]
async fn a_cancelled_check_failure_arrives_in_the_report_with_the_flag_intact() {
    let (h1, _m1) = target("h1", "SLES", "15.5", false);
    let mut group =
        HostsGroup::new(vec![h1], false).with_plan_provider(Arc::new(CancellingProvider));

    let report = Operation::install(vec!["pkg-a".to_owned()])
        .run(&mut group)
        .await
        .expect("the run started even though the check failed");

    assert_eq!(
        report.check_failures,
        vec![(
            "h1".to_owned(),
            CheckFailure::cancelled("stopped at a checkpoint")
        )]
    );
}

#[tokio::test]
async fn install_shell_quotes_malicious_package_name_end_to_end() {
    // Trust-boundary regression: a package name carrying shell metacharacters,
    // driven through the real HostsGroup install path, must reach the host as a
    // single quoted argument — never as an injected root command.
    let (provider, _lookups, _checked) = RecordingProvider::new();
    let (h1, m1) = target("h1", "SLES", "15.5", false);
    let mut group = HostsGroup::new(vec![h1], false).with_plan_provider(Arc::new(provider));

    let _ = Operation::install(vec!["foo; rm -rf /".to_owned()])
        .run(&mut group)
        .await
        .expect("a wired group installs");

    let cmd = package_commands(&m1)
        .into_iter()
        .next()
        .expect("one command ran");
    assert!(
        !cmd.ends_with("foo; rm -rf /"),
        "metacharacters leaked unquoted: {cmd:?}"
    );
    // The command re-splits to the template words plus the literal package name.
    let tokens = shlex::split(&cmd).expect("command re-splits");
    assert_eq!(
        tokens,
        vec![
            "zypper".to_owned(),
            "-n".to_owned(),
            "in".to_owned(),
            "-y".to_owned(),
            "-l".to_owned(),
            "foo; rm -rf /".to_owned(),
        ],
        "package name not a single literal token: {cmd:?}"
    );
}

/// A [`PlanProvider`] whose doer carries a dry run, so the removal guard runs.
struct ProbingProvider;

impl PlanProvider for ProbingProvider {
    fn doer(&self, _role: &str, _release: &str, _transactional: bool) -> Result<Doer, HostError> {
        Ok(
            Doer::new("zypper -n in -y -l $packages", "systemctl reboot").with_probe(Some(
                DryRun::new("zypper -x -n in --dry-run -y -l $packages"),
            )),
        )
    }

    fn check(&self, _role: &str, _release: &str, _transactional: bool) -> Check {
        Box::new(|_a: CheckArgs<'_>| Ok(()))
    }
}

/// Runs `op` with a hostile package name and returns the dry run's re-split words.
async fn dry_run_words(op: fn(Vec<String>) -> Operation) -> Vec<String> {
    let (h1, m1) = target("h1", "SLES", "15.5", false);
    let mut group = HostsGroup::new(vec![h1], false).with_plan_provider(Arc::new(ProbingProvider));

    let _ = op(vec!["foo; rm -rf /".to_owned()])
        .run(&mut group)
        .await
        .expect("a wired group runs");

    let probe = package_commands(&m1)
        .into_iter()
        .find(|c| c.starts_with("zypper -x "))
        .expect("the dry run ran");
    shlex::split(&probe).expect("the dry run re-splits")
}

fn hostile_dry_run_words() -> Vec<String> {
    [
        "zypper",
        "-x",
        "-n",
        "in",
        "--dry-run",
        "-y",
        "-l",
        "foo; rm -rf /",
    ]
    .map(str::to_owned)
    .to_vec()
}

#[tokio::test]
async fn install_shell_quotes_a_malicious_package_name_in_the_dry_run() {
    assert_eq!(
        dry_run_words(Operation::install).await,
        hostile_dry_run_words()
    );
}

#[tokio::test]
async fn uninstall_shell_quotes_a_malicious_package_name_in_the_dry_run() {
    assert_eq!(
        dry_run_words(Operation::uninstall).await,
        hostile_dry_run_words()
    );
}

/// A [`PlanProvider`] that judges what an install left by its whole output.
struct JudgingProvider;

impl PlanProvider for JudgingProvider {
    fn doer(&self, _role: &str, _release: &str, _transactional: bool) -> Result<Doer, HostError> {
        Ok(Doer::new("zypper -n in $packages", "systemctl reboot"))
    }

    fn check(&self, _role: &str, _release: &str, _transactional: bool) -> Check {
        Box::new(|_a: CheckArgs<'_>| Ok(()))
    }

    fn may_have_installed(&self, release: &str, transactional: bool, a: CheckArgs<'_>) -> bool {
        assert_eq!((release, transactional), ("15", false));
        assert_eq!(
            (a.stdin, a.stdout, a.stderr),
            ("zypper -n in pkg-a", "out", "err")
        );
        (a.hostname, a.exitcode) != ("h1", 104)
    }
}

/// The packages recorded as installed on `h1` and `h2` after `op` over `pkg-a`
/// ended in `104` on both, with `pkg-z` recorded before.
async fn recorded_after(
    provider: Arc<dyn PlanProvider>,
    op: fn(Vec<String>) -> Operation,
) -> [Vec<String>; 2] {
    let targets = ["h1", "h2"].map(|name| {
        let conn = mtui_hosts::MockConnection::new(name).with_default(CommandLog::new(
            "zypper -n in pkg-a",
            "out",
            "err",
            104,
            0,
        ));
        let mut t = Target::with_connection(name, TargetState::Enabled, Box::new(conn));
        let system = System::new(
            SystemProduct::new("SLES", "15.5", "x86_64"),
            BTreeSet::new(),
            false,
        );
        t.set_system(system, false);
        t.note_installed(&["pkg-z".to_owned()]);
        t
    });
    let mut group = HostsGroup::new(targets.into(), false).with_plan_provider(provider);
    let _ = op(vec!["pkg-a".to_owned()])
        .with_allow_removal(true)
        .run(&mut group)
        .await
        .expect("a wired group runs");
    ["h1", "h2"].map(|h| group.get(h).unwrap().leftovers().installed)
}

#[tokio::test]
async fn an_install_is_recorded_unless_the_provider_says_it_left_nothing() {
    assert_eq!(
        recorded_after(Arc::new(JudgingProvider), Operation::install).await,
        [vec!["pkg-z"], vec!["pkg-a", "pkg-z"]]
    );
    // A provider without a judgement keeps the record.
    assert_eq!(
        recorded_after(
            Arc::new(FailingOnProvider { failing: "h1" }),
            Operation::install
        )
        .await,
        [vec!["pkg-a", "pkg-z"], vec!["pkg-a", "pkg-z"]]
    );
}

#[tokio::test]
async fn an_uninstall_records_nothing_as_installed() {
    assert_eq!(
        recorded_after(
            Arc::new(FailingOnProvider { failing: "h1" }),
            Operation::uninstall
        )
        .await,
        [vec!["pkg-z"], vec!["pkg-z"]]
    );
}

/// A [`PlanProvider`] whose check fails on the host named `failing`.
struct FailingOnProvider {
    failing: &'static str,
}

impl PlanProvider for FailingOnProvider {
    fn doer(&self, _role: &str, _release: &str, _transactional: bool) -> Result<Doer, HostError> {
        Ok(Doer::new("zypper -n rm $packages", "systemctl reboot"))
    }

    fn check(&self, _role: &str, _release: &str, _transactional: bool) -> Check {
        let failing = self.failing;
        Box::new(move |a: CheckArgs<'_>| {
            if a.hostname == failing {
                Err(CheckFailure::new("still installed"))
            } else {
                Ok(())
            }
        })
    }
}

/// The verbs of the rows in `conn`'s `/var/log/mtui.log`, in file order.
fn history_verbs(conn: &mtui_hosts::MockConnection) -> Vec<String> {
    let log = conn
        .file_contents("/var/log/mtui.log")
        .map(|b| String::from_utf8(b).unwrap())
        .unwrap_or_default();
    log.lines()
        .map(|row| row.split(':').nth(2).unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn a_failed_uninstall_is_recorded_as_sent_only() {
    let (h1, m1) = target("h1", "SLES", "15.5", false);
    let (h2, m2) = target("h2", "SLES", "15.5", false);
    let mut group = HostsGroup::new(vec![h1, h2], false)
        .with_plan_provider(Arc::new(FailingOnProvider { failing: "h1" }));

    let report = Operation::uninstall(vec!["pkg-a".to_owned()])
        .run(&mut group)
        .await
        .expect("the run started");

    assert_eq!(
        report.check_failures.len(),
        1,
        "{:?}",
        report.check_failures
    );
    assert_eq!(history_verbs(&m1), ["uninstall-sent"]);
    assert_eq!(history_verbs(&m2), ["uninstall-sent", "uninstall"]);
}

#[tokio::test]
async fn only_a_completed_uninstall_settles_a_prepare() {
    const RRID: &str = "SUSE:Maintenance:1:2";
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let prepared = |hostname: &str| {
        let conn = mtui_hosts::MockConnection::new(hostname)
            .with_default(CommandLog::new("", "done", "", 0, 1))
            .with_file(
                "/var/log/mtui.log",
                format!("{now}:alice:prepare:{RRID}:pkg-a\n"),
            );
        let handle = conn.clone();
        let mut t = Target::with_connection(hostname, TargetState::Enabled, Box::new(conn));
        t.set_system(
            System::new(
                SystemProduct::new("SLES", "15.5", "x86_64"),
                BTreeSet::new(),
                false,
            ),
            false,
        );
        (t, handle)
    };
    let (h1, m1) = prepared("h1");
    let (h2, m2) = prepared("h2");
    let mut group = HostsGroup::new(vec![h1, h2], false)
        .with_plan_provider(Arc::new(FailingOnProvider { failing: "h1" }));

    let _ = Operation::uninstall(vec!["pkg-a".to_owned()])
        .run(&mut group)
        .await
        .expect("the run started");

    let open = |conn: &mtui_hosts::MockConnection| -> Vec<(EarlierKind, String)> {
        let log = String::from_utf8(conn.file_contents("/var/log/mtui.log").unwrap()).unwrap();
        history::open_updates(&log, now)
            .into_iter()
            .map(|e| (e.kind, e.rrid))
            .collect()
    };
    assert_eq!(open(&m1), [(EarlierKind::Prepare, RRID.to_owned())]);
    assert_eq!(open(&m2), []);
}

#[tokio::test]
async fn uninstall_uses_uninstaller_role() {
    let (provider, lookups, _checked) = RecordingProvider::new();
    let (h1, _m1) = target("h1", "SLES", "15.5", false);
    let mut group = HostsGroup::new(vec![h1], false).with_plan_provider(Arc::new(provider));

    let _ = Operation::uninstall(vec!["pkg".to_owned()])
        .run(&mut group)
        .await
        .expect("a wired group uninstalls");

    let looked = lookups.lock().unwrap().clone();
    assert_eq!(
        looked,
        vec![("uninstaller".to_owned(), "15".to_owned(), false)]
    );
}

#[tokio::test]
async fn plans_without_provider_is_no_plan_provider_error() {
    let (h1, _m1) = target("h1", "SLES", "15.5", false);
    let mut group = HostsGroup::new(vec![h1], false);
    match group.plans("installer") {
        Err(HostError::NoPlanProvider) => {}
        Err(other) => panic!("expected NoPlanProvider, got {other}"),
        Ok(_) => panic!("expected NoPlanProvider error, got plans"),
    }
}

#[tokio::test]
async fn plans_with_unknown_system_surfaces_missing_doer() {
    let (provider, _lookups, _checked) = RecordingProvider::new();
    // "mystery" maps to no known release -> get_release() errors -> the role's
    // Missing*Error with an empty release (no doer for empty key).
    let (h1, _m1) = target("h1", "mystery", "1.0", false);
    let mut group = HostsGroup::new(vec![h1], false).with_plan_provider(Arc::new(provider));

    match group.plans("installer") {
        Err(HostError::MissingInstaller { release }) => assert_eq!(release, ""),
        Err(other) => panic!("expected MissingInstaller, got {other}"),
        Ok(_) => panic!("expected MissingInstaller error, got plans"),
    }
}

#[tokio::test]
async fn select_preserves_injected_provider() {
    let (provider, lookups, _checked) = RecordingProvider::new();
    let (h1, _m1) = target("h1", "SLES", "15.5", false);
    let (h2, _m2) = target("h2", "SLES", "15.5", false);
    let group = HostsGroup::new(vec![h1, h2], false).with_plan_provider(Arc::new(provider));

    // Selecting a subset must carry the provider through so the sub-group can
    // still drive an operation.
    let mut sub = group.select(Some(&["h1".to_owned()]), false).unwrap();
    let _ = Operation::install(vec!["pkg".to_owned()])
        .run(&mut sub)
        .await
        .expect("a wired group installs");

    assert_eq!(
        lookups.lock().unwrap().clone(),
        vec![("installer".to_owned(), "15".to_owned(), false)]
    );
}

/// A host answering each `(command, stdout)` with exit 0 and anything else
/// with an empty success.
fn answering(hostname: &str, answers: &[(&str, &str)]) -> (Target, mtui_hosts::MockConnection) {
    let mut conn =
        mtui_hosts::MockConnection::new(hostname).with_default(CommandLog::new("", "", "", 0, 0));
    for (command, stdout) in answers {
        conn = conn.with_response(*command, CommandLog::new(*command, *stdout, "", 0, 0));
    }
    let handle = conn.clone();
    (
        Target::with_connection(hostname, TargetState::Enabled, Box::new(conn)),
        handle,
    )
}

#[tokio::test]
async fn probe_removals_gates_only_the_snapshot_hosts_and_judges_each_on_its_own() {
    const T_RM: &str = "zypper -x -n --no-refresh rm --dry-run curl";
    const RM: &str = "zypper -x -n rm --dry-run curl";
    // SL Micro 6.1 capture: booted from the default subvolume.
    let default_snapshot = "/dev/vda3 / btrfs ro,seclabel,relatime,discard=async,\
        space_cache=v2,subvolid=3840,subvol=/@/.snapshots/189/snapshot 0 0\n\
        ID 3840 gen 328046 top level 257 path @/.snapshots/189/snapshot\n";
    // Constructed: the SLES 16.1 capture with another snapshot made default.
    let pending_snapshot = "/dev/vda2 / btrfs ro,relatime,discard=async,space_cache=v2,\
        subvolid=2494,subvol=/@/.snapshots/596/snapshot 0 0\n\
        ID 2600 gen 16597 top level 265 path @/.snapshots/597/snapshot\n";
    let slmicro_rm = include_str!("fixtures/zypper_dry_run/slmicro61_rm_curl.xml");
    let leap_rm = include_str!("fixtures/zypper_dry_run/leap156_rm_curl.xml");
    let (t1, m1) = answering(
        "h1",
        &[(ROOT_SNAPSHOT_PROBE, default_snapshot), (T_RM, slmicro_rm)],
    );
    let (t2, m2) = answering("h2", &[(RM, leap_rm)]);
    let (t3, m3) = answering(
        "h3",
        &[(ROOT_SNAPSHOT_PROBE, pending_snapshot), (T_RM, slmicro_rm)],
    );
    // SLES 16.1 capture after a refresh: another default, the same packages.
    let same_packages = include_str!("fixtures/zypper_dry_run/sles161_chain_base_pending.txt");
    let other_packages = same_packages.replace("default 2f06", "default 0f06");
    let sles_rm = include_str!("fixtures/zypper_dry_run/sles161_rm_curl.xml");
    let (t4, m4) = answering("h4", &[(CHAIN_BASE_PROBE, same_packages), (T_RM, sles_rm)]);
    let (t5, m5) = answering(
        "h5",
        &[(CHAIN_BASE_PROBE, &other_packages), (T_RM, sles_rm)],
    );
    let mut group = HostsGroup::new(vec![t1, t2, t3, t4, t5], false);

    let found = probe_removals(
        &mut group,
        vec![
            ("h1".to_owned(), Some(DryRun::on_default_snapshot(T_RM))),
            ("h2".to_owned(), Some(DryRun::new(RM))),
            ("h3".to_owned(), Some(DryRun::on_default_snapshot(T_RM))),
            ("h4".to_owned(), Some(DryRun::on_chain_base(T_RM))),
            ("h5".to_owned(), Some(DryRun::on_chain_base(T_RM))),
        ],
        &["curl".to_owned()],
    )
    .await;

    assert_eq!(m1.commands(), [ROOT_SNAPSHOT_PROBE, T_RM]);
    assert_eq!(m2.commands(), [RM]);
    assert_eq!(m3.commands(), [ROOT_SNAPSHOT_PROBE]);
    assert_eq!(m4.commands(), [CHAIN_BASE_PROBE, T_RM]);
    assert_eq!(m5.commands(), [CHAIN_BASE_PROBE]);
    let slmicro_removes: Vec<String> = [
        "curl",
        "dracut-kiwi-lib",
        "dracut-kiwi-oem-dump",
        "dracut-kiwi-oem-repart",
        "guestfs-tools",
        "patterns-base-base",
        "patterns-base-kvm_host",
        "patterns-base-transactional",
        "patterns-micro-defaults",
        "qam-refhost-setup",
    ]
    .map(str::to_owned)
    .into();
    assert_eq!(
        found,
        DryRuns {
            verdicts: [
                ("h1".to_owned(), Ok(slmicro_removes)),
                ("h2".to_owned(), Ok(vec!["curl".to_owned()])),
                (
                    "h4".to_owned(),
                    Ok(vec!["curl".to_owned(), "qam-refhost-setup".to_owned()]),
                ),
            ]
            .into(),
            unchecked: [
                (
                    "h3".to_owned(),
                    Unchecked::NotDefaultSnapshot {
                        mounted: 2494,
                        default: 2600,
                    },
                ),
                (
                    "h5".to_owned(),
                    Unchecked::DefaultSnapshotDiffers {
                        mounted: 2667,
                        default: 2682,
                    },
                ),
            ]
            .into(),
        }
    );
}

#[tokio::test]
async fn a_refusing_dry_run_stopped_at_a_solver_problem_names_force_resolution() {
    const RM: &str = "zypper -x -n rm --dry-run glibc";
    let problem = include_str!("fixtures/zypper_dry_run/leap156_rm_glibc_problem.xml");
    let at_problem = |hostname: &str| {
        let conn = mtui_hosts::MockConnection::new(hostname)
            .with_response(RM, CommandLog::new(RM, problem, "", 4, 0));
        Target::with_connection(hostname, TargetState::Enabled, Box::new(conn))
    };
    let mut group = HostsGroup::new(vec![at_problem("h1"), at_problem("h2")], false);

    let found = probe_removals(
        &mut group,
        vec![
            (
                "h1".to_owned(),
                Some(DryRun::new(RM).refusing_unrequested()),
            ),
            ("h2".to_owned(), Some(DryRun::new(RM))),
        ],
        &["glibc".to_owned()],
    )
    .await;

    assert_eq!(
        found.verdicts["h1"],
        Err(
            "the rollback's dry run stops at a dependency problem that only \
             --force-resolution resolves (show_log keeps zypper's problem)"
                .to_owned()
        )
    );
    let plain = found.verdicts["h2"].clone().unwrap_err();
    assert!(plain.starts_with("the dry run failed (exit 4)"), "{plain}");
}
