//! The `check_hosts` command.

use async_trait::async_trait;
use clap::{Arg, ArgAction, ArgMatches};
use mtui_hosts::target::health::{CheckName, HealthOptions, HealthReport, HostHealth, Status};
use serde_json::{Value, json};

use super::support::{JSON_PIN, add_hosts_arg, one_line, select_hosts};
use crate::command::{Command, OneTemplate, Scope};
use crate::error::{CommandError, CommandResult};
use crate::session::Session;

/// Characters of a check's detail printed.
const DETAIL_LIMIT: usize = 200;

/// Checks the selected hosts read-only and gives each a verdict.
///
/// Every host is reported, a disabled or unreachable one too. The command
/// takes neither the operation lock nor a pool claim, writes no history row,
/// records nothing in the host log and changes no package or repository; its
/// zypper probes take the ZYpp lock while they run, and are not sent to a host
/// whose operation lock another session holds. It fails when any host's
/// verdict is `fail` or `unknown`, after
/// printing every host. A check that does not apply to a host is listed, not
/// failed.
pub struct CheckHosts;

#[async_trait]
impl Command for CheckHosts {
    fn name(&self) -> &'static str {
        "check_hosts"
    }

    fn about(&self) -> Option<&'static str> {
        Some(
            "Checks the connected hosts read-only (packages, root space, failed units, leftover \
             test repositories, dependencies, needed patches, a pending reboot) and gives each a \
             verdict: ok, warn, fail or unknown. Fails when any host is fail or unknown. Takes \
             no operation lock or pool claim and changes nothing on the hosts; its zypper \
             probes hold the ZYpp lock while they run and are skipped on a host whose \
             operation lock another session holds.",
        )
    }

    fn scope(&self) -> Scope {
        Scope::Fanout
    }

    fn one_template(&self, args: &ArgMatches) -> Option<OneTemplate> {
        json_flag(args).then_some(JSON_PIN)
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        add_hosts_arg(cmd).arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help(
                    "print one JSON document instead of the text blocks; it covers one \
                     template: the one -T names, else the only one loaded (in the REPL, the \
                     active one); refuses --all-templates",
                ),
        )
    }

    fn complete(&self, session: &Session, text: &str, _line: &str) -> Vec<String> {
        std::iter::once("--json".to_owned())
            .chain(session.targets().names())
            .filter(|s| s.starts_with(text))
            .collect()
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        let as_json = json_flag(args);
        let required = session.config.target_required_packages.clone();
        let loaded = session.metadata().base().rrid.clone();
        let options = HealthOptions {
            required_packages: &required,
            min_root_free_mib: session.config.target_min_root_free,
            loaded: loaded.as_ref(),
        };
        let cancel = session.cancel_token();
        let template = session.templates.active_rrid().map(str::to_owned);
        let targets = session.targets_mut();
        // Disabled hosts too: each is reported as not checked rather than left out.
        let hosts = select_hosts(targets, args, false)?;
        if hosts.is_empty() {
            return Err(CommandError::NoRefhostsDefined);
        }
        let report = targets.check_health(&hosts, &options, &cancel).await;

        if as_json {
            let doc = render_json(&report, template.as_deref());
            session.display.println(
                &serde_json::to_string_pretty(&doc)
                    .expect("serialising a serde_json::Value is infallible"),
            );
        } else {
            for line in render_text(&report) {
                session.display.println(&line);
            }
        }

        // A real result collected before the cancel outranks the cancel.
        let real: Vec<String> = report
            .hosts
            .iter()
            .filter(|h| {
                h.skipped.is_some()
                    || h.checks.iter().any(|c| {
                        !c.stopped_by_cancel && matches!(c.status, Status::Fail | Status::Unknown)
                    })
            })
            .map(|h| format!("{} ({})", one_line(&h.host, None), h.verdict()))
            .collect();
        if report.cancelled && !real.is_empty() {
            return Err(CommandError::Other(format!(
                "check_hosts: not healthy: {}; stopped between checks, so the other checks did \
                 not run",
                real.join(", ")
            )));
        }
        if report.cancelled {
            return Err(CommandError::Cancelled(
                "check_hosts stopped between checks; the checks it did not run are unknown"
                    .to_owned(),
            ));
        }
        let unhealthy = unhealthy(&report);
        if unhealthy.is_empty() {
            Ok(())
        } else {
            Err(CommandError::Other(format!(
                "check_hosts: {} of {} hosts not healthy: {}",
                unhealthy.len(),
                report.hosts.len(),
                unhealthy.join(", ")
            )))
        }
    }
}

/// Whether `--json` was given; tolerates a parser that never declared it.
fn json_flag(args: &ArgMatches) -> bool {
    args.try_get_one::<bool>("json")
        .ok()
        .flatten()
        .copied()
        .unwrap_or(false)
}

/// `host (verdict)` for every host whose verdict fails the command.
fn unhealthy(report: &HealthReport) -> Vec<String> {
    report
        .hosts
        .iter()
        .filter(|h| matches!(h.verdict(), Status::Fail | Status::Unknown))
        .map(|h| format!("{} ({})", one_line(&h.host, None), h.verdict()))
        .collect()
}

/// The verdict of the whole run: the worst host verdict.
fn overall(report: &HealthReport) -> Status {
    report
        .hosts
        .iter()
        .map(HostHealth::verdict)
        .max()
        .unwrap_or(Status::Unknown)
}

/// How many hosts got each verdict, best first.
fn counts(report: &HealthReport) -> [(Status, usize); 4] {
    [Status::Ok, Status::Warn, Status::Fail, Status::Unknown].map(|status| {
        (
            status,
            report
                .hosts
                .iter()
                .filter(|h| h.verdict() == status)
                .count(),
        )
    })
}

/// Hosts with at least one check that does not apply to them.
fn partly_checked(report: &HealthReport) -> usize {
    report
        .hosts
        .iter()
        .filter(|h| !h.not_checked.is_empty())
        .count()
}

/// One summary line, printed first so a cut-off text output still carries it.
fn summary(report: &HealthReport) -> String {
    let tally: Vec<String> = counts(report)
        .iter()
        .map(|(status, n)| format!("{n} {status}"))
        .collect();
    let partly = match partly_checked(report) {
        0 => String::new(),
        n => format!("; {n} with checks that do not apply to them"),
    };
    let stop = if report.cancelled { "; cancelled" } else { "" };
    format!(
        "check_hosts: {} — {} of {} hosts{partly}{stop}",
        overall(report),
        tally.join(", "),
        report.hosts.len()
    )
}

/// The text form: the summary, then one block per host, verdict first.
fn render_text(report: &HealthReport) -> Vec<String> {
    let mut lines = vec![summary(report)];
    for health in &report.hosts {
        let host = one_line(&health.host, None);
        match &health.skipped {
            Some(reason) => lines.push(format!(
                "{host}: {} — {}",
                health.verdict(),
                one_line(&reason.to_string(), Some(DETAIL_LIMIT))
            )),
            None => {
                lines.push(format!("{host}: {}", health.verdict()));
                for check in &health.checks {
                    lines.push(format!(
                        "  {:<17} {:<7} {}",
                        check.name.as_str(),
                        check.status.as_str(),
                        one_line(&check.detail, Some(DETAIL_LIMIT))
                    ));
                }
                for skip in &health.not_checked {
                    lines.push(format!(
                        "  {:<17} {:<7} not checked: {}",
                        skip.name.as_str(),
                        "-",
                        skip.reason
                    ));
                }
            }
        }
    }
    lines
}

/// The `--json` form: one self-describing document.
fn render_json(report: &HealthReport, template: Option<&str>) -> Value {
    let summary: serde_json::Map<String, Value> = counts(report)
        .iter()
        .map(|(status, n)| (status.as_str().to_owned(), json!(n)))
        .chain([
            ("hosts".to_owned(), json!(report.hosts.len())),
            ("partly_checked".to_owned(), json!(partly_checked(report))),
        ])
        .collect();
    let hosts: Vec<Value> = report
        .hosts
        .iter()
        .map(|h| {
            json!({
                "host": one_line(&h.host, None),
                "verdict": h.verdict().as_str(),
                "reason": h
                    .skipped
                    .as_ref()
                    .map(|r| one_line(&r.to_string(), Some(DETAIL_LIMIT))),
                "checks": h.checks.iter().map(|c| json!({
                    "name": c.name.as_str(),
                    "status": c.status.as_str(),
                    "detail": one_line(&c.detail, Some(DETAIL_LIMIT)),
                })).collect::<Vec<_>>(),
                "not_checked": h.not_checked.iter().map(|n| json!({
                    "name": n.name.as_str(),
                    "reason": n.reason,
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    json!({
        "command": "check_hosts",
        "verdict": overall(report).as_str(),
        "summary": summary,
        "cancelled": report.cancelled,
        "template": template,
        "checks": CheckName::ALL.map(CheckName::as_str),
        "unchecked": [],
        "hosts": hosts,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use mtui_hosts::{
        HostsGroup, MockConnection, MockSftpOp, POOL_LOCK_PATH, TARGET_LOCK_PATH, Target,
        Transactional,
    };
    use mtui_types::enums::TargetState;
    use mtui_types::hostlog::CommandLog;
    use mtui_types::system::{System, SystemProduct};

    use super::*;
    use crate::commands::testkit::{empty_session, matches, session_with_targets};

    // The probe commands, pinned as literals: a change to what reaches a
    // host must show up here. Outputs are hand-written, not captures.
    const RPM_PREFIX: &str =
        "LC_ALL=C rpm -q --queryformat \"%{Name} %{Version}-%{Release}\n\" -- ";
    const KERNELS: &str = "kernel-64kb kernel-azure kernel-default kernel-default-base \
                           kernel-kvmsmall kernel-preempt kernel-rt kernel-zfcpdump kernel-pae kernel-ppc64 \
                           kernel-xen kernel-bigsmp kernel-trace kernel-ec2";
    const DF: &str = "LC_ALL=C df -Pk /";
    const SYSTEMCTL: &str = "LC_ALL=C systemctl --failed --no-legend --plain --no-pager";
    const REPOS: &str = "LC_ALL=C sh -c 'd=/etc/zypp/repos.d; if [ ! -d \"$d\" ]; then echo \
                         \"mtui: no repository directory\"; exit 0; fi; set -- \"$d\"/*.repo; if [ \
                         ! -e \"$1\" ] && [ ! -L \"$1\" ]; then echo \"mtui: no repository file\"; \
                         exit 0; fi; exec grep \
                         -h -e \"^\\[\" -- \"$@\"'";

    const VERIFY: &str = "LC_ALL=C sh -c 't=; if command -v timeout >/dev/null 2>&1; then \
                          t=\"timeout --kill-after=5 50\"; fi; $t zypper -n --no-refresh verify --dry-run; exit $?'";
    const LP: &str = "LC_ALL=C sh -c 't=; if command -v timeout >/dev/null 2>&1; then \
                      t=\"timeout --kill-after=5 50\"; fi; $t zypper -n --no-refresh lp; exit $?'";
    const NEEDS_REBOOTING: &str = "LC_ALL=C sh -c 't=; if command -v timeout >/dev/null 2>&1; \
                                   then t=\"timeout --kill-after=5 50\"; fi; $t zypper -n needs-rebooting; exit $?'";
    const SNAPSHOT: &str = "LC_ALL=C sh -c 't=; if command -v timeout >/dev/null 2>&1; then \
                            t=\"timeout --kill-after=5 50\"; fi; $t zypper -n needs-rebooting 2>&1; echo \
                            \"mtui: exit $?\"; grep -E \" / \" /proc/self/mounts 2>&1; echo \
                            \"mtui: exit $?\"; btrfs subvolume get-default / 2>&1; echo \"mtui: \
                            exit $?\"'";
    const VERIFY_OK: &str = "Loading repository data...\nReading installed packages...\n\
                             Dependencies of all installed packages are satisfied.\n";
    const LP_NONE: &str =
        "Loading repository data...\nReading installed packages...\nNo updates found.\n";
    const REBOOT_OK: &str = "No core libraries or services have been updated since the last \
                             system boot.\nReboot is probably not necessary.\n";
    const LOCKED: &str = "System management is locked by the application with pid 31715 \
                          (zypper).\nClose this application before trying again.\n";

    /// `conn` answering the zypper probes as the captured healthy hosts did.
    fn with_zypper(conn: MockConnection) -> MockConnection {
        conn.with_response(VERIFY, log(VERIFY_OK, "", 0))
            .with_response(LP, log(LP_NONE, "", 0))
            .with_response(NEEDS_REBOOTING, log(REBOOT_OK, "", 0))
    }

    const RRID: &str = "SUSE:Maintenance:1:1";
    const DF_OK: &str = "Filesystem     1024-blocks    Used Available Capacity Mounted on\n\
                         /dev/vda3         41922560 9452292  31929116      23% /\n";
    const REPOS_OK: &str = "[repo-oss]\n";

    fn rpm(core: &str) -> String {
        format!("{RPM_PREFIX}{core} {KERNELS}")
    }

    fn sles_rpm() -> String {
        rpm("rpm zypper glibc systemd bash")
    }

    fn log(stdout: &str, stderr: &str, exit: i16) -> CommandLog {
        CommandLog::new("", stdout, stderr, exit, 0)
    }

    fn system(product: &str, version: &str) -> System {
        System::new(
            SystemProduct::new(product, version, "x86_64"),
            BTreeSet::new(),
            false,
        )
    }

    /// A mock whose every unscripted command fails, so no test passes by
    /// leaving a probe unscripted.
    fn mock(name: &str) -> MockConnection {
        MockConnection::new(name).with_default(log("", "unscripted command", 127))
    }

    /// `rpm -q` answers for `command`: `kernel-default` and every other
    /// queried name but `absent` installed, the other kernels not.
    fn rpm_answer(command: &str, absent: &[&str]) -> String {
        let names = command.strip_prefix(RPM_PREFIX).expect("rpm probe");
        names
            .split_whitespace()
            .map(|n| {
                if absent.contains(&n) || (n.starts_with("kernel-") && n != "kernel-default") {
                    format!("package {n} is not installed\n")
                } else {
                    format!("{n} 1.0-1\n")
                }
            })
            .collect()
    }

    /// A SLES 15 mock answering every probe; `units` is the `systemctl`
    /// answer.
    fn sles_mock(name: &str, rpm_absent: &[&str], units: &str) -> MockConnection {
        let rpm = sles_rpm();
        with_zypper(
            mock(name)
                .with_response(rpm.clone(), log(&rpm_answer(&rpm, rpm_absent), "", 1))
                .with_response(DF, log(DF_OK, "", 0))
                .with_response(SYSTEMCTL, log(units, "", 0))
                .with_response(REPOS, log(REPOS_OK, "", 0)),
        )
    }

    fn target(name: &str, conn: MockConnection, sys: System, root: Transactional) -> Target {
        let mut t = Target::with_connection(name, TargetState::Enabled, Box::new(conn));
        t.set_system(sys, root);
        t
    }

    /// A SLES 15 host whose probes answer as given.
    fn host(name: &str, rpm_absent: &[&str], units: &str) -> (Target, MockConnection) {
        let conn = sles_mock(name, rpm_absent, units);
        let handle = conn.clone();
        (
            target(name, conn, system("SLES", "15-SP5"), Transactional::No),
            handle,
        )
    }

    fn sles_probes() -> Vec<String> {
        vec![
            sles_rpm(),
            DF.to_owned(),
            SYSTEMCTL.to_owned(),
            REPOS.to_owned(),
            VERIFY.to_owned(),
            LP.to_owned(),
            NEEDS_REBOOTING.to_owned(),
        ]
    }

    /// [`sles_probes`] without the zypper ones.
    fn sles_non_zypper_probes() -> Vec<String> {
        sles_probes()
            .into_iter()
            .filter(|p| ![VERIFY, LP, NEEDS_REBOOTING].contains(&p.as_str()))
            .collect()
    }

    /// A healthy SLE 11 host: no `systemctl`.
    fn sle11(name: &str) -> Target {
        let old_rpm = rpm("rpm zypper glibc bash");
        let conn = with_zypper(
            mock(name)
                .with_response(old_rpm.clone(), log(&rpm_answer(&old_rpm, &[]), "", 1))
                .with_response(DF, log(DF_OK, "", 0))
                .with_response(REPOS, log(REPOS_OK, "", 0)),
        );
        target(name, conn, system("SLES", "11-SP3"), Transactional::No)
    }

    #[test]
    fn name_scope_and_flags() {
        assert_eq!(CheckHosts.name(), "check_hosts");
        assert_eq!(CheckHosts.scope(), Scope::Fanout);
        let args = matches(&CheckHosts, &["--json", "-t", "h1"]);
        assert!(args.get_flag("json"));
    }

    #[test]
    fn complete_offers_json_and_hosts() {
        let (h1, _) = host("h1", &[], "");
        let (session, _buf) = session_with_targets(RRID, vec![h1]);
        assert_eq!(
            CheckHosts.complete(&session, "--", "check_hosts --"),
            ["--json"]
        );
        assert_eq!(CheckHosts.complete(&session, "h", "check_hosts h"), ["h1"]);
    }

    #[tokio::test]
    async fn healthy_hosts_with_no_report_loaded_succeed() {
        let (h1, _) = host("h1", &[], "");
        let (mut session, buf) = empty_session();
        session.metadata_mut().base_mut().targets = HostsGroup::new(vec![h1], false);

        CheckHosts
            .call(&mut session, &matches(&CheckHosts, &[]))
            .await
            .expect("a healthy host passes");

        insta::assert_snapshot!(buf.contents());
    }

    /// SL Micro is probed like any host; SLE 11 is not failed for the
    /// systemd check it cannot run.
    #[tokio::test]
    async fn healthy_read_only_root_and_sle11_hosts_pass() {
        let micro_conn = mock("micro")
            .with_response(sles_rpm(), log(&rpm_answer(&sles_rpm(), &[]), "", 1))
            .with_response(DF, log(DF_OK, "", 0))
            .with_response(SYSTEMCTL, log("", "", 0))
            .with_response(REPOS, log(REPOS_OK, "", 0))
            .with_response(VERIFY, log(VERIFY_OK, "", 0))
            .with_response(LP, log(LP_NONE, "", 0))
            .with_response(
                SNAPSHOT,
                log(
                    &format!(
                        "{REBOOT_OK}mtui: exit 0\n/dev/vda3 / btrfs \
                         ro,relatime,subvolid=3840,subvol=/@/.snapshots/189/snapshot 0 0\n\
                         mtui: exit 0\nID 3840 gen 328046 top level 257 path \
                         @/.snapshots/189/snapshot\nmtui: exit 0\n"
                    ),
                    "",
                    0,
                ),
            );
        let (mut session, buf) = session_with_targets(
            RRID,
            vec![
                target(
                    "micro",
                    micro_conn,
                    system("SL-Micro", "6.1"),
                    Transactional::Yes,
                ),
                sle11("old"),
            ],
        );

        CheckHosts
            .call(&mut session, &matches(&CheckHosts, &[]))
            .await
            .expect("both hosts are healthy");

        insta::assert_snapshot!(buf.contents());
    }

    #[tokio::test]
    async fn target_narrows_the_hosts_with_a_report_loaded() {
        let (h1, _) = host("h1", &[], "");
        let (h2, h2_handle) = host("h2", &["glibc"], "");
        let (mut session, buf) = session_with_targets(RRID, vec![h1, h2]);

        CheckHosts
            .call(&mut session, &matches(&CheckHosts, &["-t", "h1"]))
            .await
            .expect("h1 alone is healthy");

        let out = buf.contents();
        assert!(
            out.starts_with("check_hosts: ok — 1 ok, 0 warn, 0 fail, 0 unknown of 1 hosts\n"),
            "{out}"
        );
        assert!(out.contains("\nh1: ok\n"), "{out}");
        assert!(!out.contains("h2"), "{out}");
        assert!(h2_handle.commands().is_empty());
    }

    #[tokio::test]
    async fn every_host_is_reported_and_any_fail_or_unknown_fails_the_command() {
        let (good, _) = host("good", &[], "");
        let (broken, _) = host("broken", &["glibc"], "");
        let (warned, _) = host(
            "warned",
            &[],
            "kdump.service loaded failed failed Load kdump\n",
        );
        let rh = target("rh", mock("rh"), system("rhel", "9"), Transactional::No);
        let mut gone = Target::new(
            &mtui_config::Config::default(),
            "gone",
            TargetState::Enabled,
        );
        gone.set_system(system("SLES", "15-SP5"), Transactional::No);
        let (mut off, _) = host("off", &[], "");
        off.set_state(TargetState::Disabled);
        let (mut session, buf) =
            session_with_targets(RRID, vec![good, broken, warned, rh, gone, off]);

        let err = CheckHosts
            .call(&mut session, &matches(&CheckHosts, &[]))
            .await
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            "check_hosts: 4 of 6 hosts not healthy: broken (fail), gone (unknown), off (unknown), \
             rh (unknown)"
        );
        insta::assert_snapshot!(buf.contents());
    }

    #[tokio::test]
    async fn warn_alone_does_not_fail_the_command() {
        let (warned, _) = host("w1", &[], "kdump.service loaded failed failed Load kdump\n");
        let (mut session, buf) = session_with_targets(RRID, vec![warned]);
        CheckHosts
            .call(&mut session, &matches(&CheckHosts, &[]))
            .await
            .expect("warn passes");
        assert!(
            buf.contents()
                .starts_with("check_hosts: warn — 0 ok, 1 warn"),
            "{}",
            buf.contents()
        );
    }

    /// Another process holding the ZYpp lock answers no zypper question, so
    /// the host is unknown and the command fails.
    #[tokio::test]
    async fn a_held_zypp_lock_is_unknown_and_fails_the_command() {
        let conn = sles_mock("h1", &[], "")
            .with_response(VERIFY, log(LOCKED, "", 7))
            .with_response(LP, log(LOCKED, "", 7))
            .with_response(NEEDS_REBOOTING, log(LOCKED, "", 7));
        let t = target("h1", conn, system("SLES", "15-SP5"), Transactional::No);
        let (mut session, buf) = session_with_targets(RRID, vec![t]);

        let err = CheckHosts
            .call(&mut session, &matches(&CheckHosts, &[]))
            .await
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            "check_hosts: 1 of 1 hosts not healthy: h1 (unknown)"
        );
        let out = buf.contents();
        for row in [
            "  dependencies      unknown zypper verify exited 7, the ZYpp lock is held: System \
             management is locked by the application with pid 31715 (zypper).",
            "  patches           unknown zypper lp exited 7, the ZYpp lock is held: System \
             management is locked by the application with pid 31715 (zypper).",
            "  reboot            unknown zypper needs-rebooting exited 7, the ZYpp lock is held: \
             System management is locked by the application with pid 31715 (zypper).",
        ] {
            assert!(out.lines().any(|l| l == row), "{row:?} not in {out}");
        }
    }

    /// Needed patches and a reboot zypper asks for are worth a look, not a
    /// failure.
    #[tokio::test]
    async fn needed_patches_and_a_needed_reboot_warn_without_failing() {
        let table = "Loading repository data...\nReading installed packages...\n\n\
                     Repository | Name | Category | Severity | Interactive | Status | Since | \
                     Summary\n---+---+---+---+---+---+---+---\n\
                     SLES:15-SP5::update | SUSE-2026-1 | security | important | reboot | needed \
                     | - | Security update\n\nFound 1 applicable patch:\n";
        let conn = sles_mock("h1", &[], "")
            .with_response(LP, log(table, "", 0))
            .with_response(NEEDS_REBOOTING, log("", "", 102));
        let t = target("h1", conn, system("SLES", "15-SP5"), Transactional::No);
        let (mut session, buf) = session_with_targets(RRID, vec![t]);

        CheckHosts
            .call(&mut session, &matches(&CheckHosts, &[]))
            .await
            .expect("warn passes");

        let out = buf.contents();
        assert!(out.starts_with("check_hosts: warn — 0 ok, 1 warn"), "{out}");
        assert!(
            out.lines()
                .any(|l| l == "  patches           warn    1 needed patch"),
            "{out}"
        );
        assert!(
            out.lines().any(|l| l
                == "  reboot            warn    a reboot is needed: zypper needs-rebooting \
                    exited 102"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn json_is_one_self_describing_document() {
        let (good, _) = host("good", &[], "");
        let (broken, _) = host("broken", &["glibc"], "");
        let (mut off, _) = host("off", &[], "");
        off.set_state(TargetState::Disabled);
        let (mut session, buf) = session_with_targets(RRID, vec![good, broken, off, sle11("old")]);

        let _ = CheckHosts
            .call(&mut session, &matches(&CheckHosts, &["--json"]))
            .await
            .unwrap_err();

        let doc: Value = serde_json::from_str(&buf.contents()).expect("one JSON document");
        insta::assert_snapshot!(serde_json::to_string_pretty(&doc).unwrap());
    }

    #[tokio::test]
    async fn takes_no_lock_and_leaves_another_owners_lock_and_pool_claim_alone() {
        let lock = b"1700000000:alice:4242:their update\n".to_vec();
        let pool = b"1700000000:alice:4242:mtui pool SUSE:Maintenance:9:9\n".to_vec();
        let conn = sles_mock("h1", &[], "")
            .with_file(TARGET_LOCK_PATH, lock.clone())
            .with_file(POOL_LOCK_PATH, pool.clone());
        let handle = conn.clone();
        let t = target("h1", conn, system("SLES", "15-SP5"), Transactional::No);
        let (free, free_handle) = host("h2", &[], "");
        let (mut session, buf) = session_with_targets(RRID, vec![t, free]);

        let err = CheckHosts
            .call(&mut session, &matches(&CheckHosts, &[]))
            .await
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            "check_hosts: 1 of 2 hosts not healthy: h1 (unknown)"
        );
        let open = vec![MockSftpOp::Open(TARGET_LOCK_PATH.into()); 3];
        assert_eq!(handle.sftp_ops(), open);
        assert_eq!(handle.file_contents(TARGET_LOCK_PATH), Some(lock));
        assert_eq!(handle.file_contents(POOL_LOCK_PATH), Some(pool));
        assert_eq!(handle.commands(), sles_non_zypper_probes());
        assert_eq!(free_handle.sftp_ops(), open);
        assert_eq!(free_handle.commands(), sles_probes());
        assert!(!session.targets().get("h1").unwrap().holds_operation_lock());
        assert!(
            buf.contents().lines().any(|l| l
                == "  dependencies      unknown not run: the operation lock is held by alice \
                    since Tuesday, 14.11.2023 22:13 UTC; if no other mtui is claiming it, \
                    `unlock -t <host> --force` removes it, or `[lock] stale_age` reaps it; \
                    meanwhile a zy…[truncated]"),
            "{}",
            buf.contents()
        );
    }

    #[tokio::test]
    async fn the_unlock_a_skipped_probe_asks_for_keeps_the_lock_of_another_host() {
        use crate::commands::HostsUnlock;

        let line = b"1700000000:alice:4242:their update\n".to_vec();
        let locked = |name: &str| {
            let conn = sles_mock(name, &[], "").with_file(TARGET_LOCK_PATH, line.clone());
            let t = target(
                name,
                conn.clone(),
                system("SLES", "15-SP5"),
                Transactional::No,
            );
            (t, conn)
        };
        let ((h1, h1_conn), (h2, h2_conn)) = (locked("h1"), locked("h2"));
        let (mut session, buf) = session_with_targets(RRID, vec![h1, h2]);

        CheckHosts
            .call(&mut session, &matches(&CheckHosts, &["-t", "h1"]))
            .await
            .unwrap_err();
        let out = buf.contents();
        let advised = out
            .split_once("`unlock ")
            .and_then(|(_, rest)| rest.split_once('`'))
            .unwrap_or_else(|| panic!("no advice in {out}"))
            .0
            .replace("<host>", "h1");
        let args: Vec<&str> = advised.split(' ').collect();
        HostsUnlock
            .call(&mut session, &matches(&HostsUnlock, &args))
            .await
            .unwrap();

        assert_eq!(h1_conn.file_contents(TARGET_LOCK_PATH), None);
        assert_eq!(h2_conn.file_contents(TARGET_LOCK_PATH), Some(line));
    }

    /// The detail is cut to a length, wherever in the advice that falls.
    #[tokio::test]
    async fn no_holder_name_cuts_the_advised_unlock_down_to_one_for_every_host() {
        const ADVICE: &str = "-t <host> --force";
        let (mut whole, mut cut) = (0, 0);
        for len in 1..=200 {
            let line = format!("1700000000:{}:4242", "u".repeat(len)).into_bytes();
            let conn = sles_mock("h1", &[], "").with_file(TARGET_LOCK_PATH, line);
            let t = target("h1", conn, system("SLES", "15-SP5"), Transactional::No);
            let (mut session, buf) = session_with_targets(RRID, vec![t]);
            for args in [&[][..], &["--json"]] {
                CheckHosts
                    .call(&mut session, &matches(&CheckHosts, args))
                    .await
                    .unwrap_err();
            }

            let out = buf.contents();
            for (at, _) in out.match_indices("unlock ") {
                let shown = &out[at + "unlock ".len()..];
                if shown.starts_with(ADVICE) {
                    whole += 1;
                    continue;
                }
                let (shown, _) = shown.split_once('…').expect("a cut is marked");
                assert!(ADVICE.starts_with(shown), "{len}: unlock {shown}");
                cut += 1;
            }
            assert_eq!(
                out.matches("--force").count(),
                out.matches(&format!("unlock {ADVICE}")).count(),
                "{len}: {out}"
            );
        }
        assert!(whole > 0 && cut > 0, "{whole} whole, {cut} cut");
    }

    /// The probes stay out of the host log, which `show_log` prints and
    /// `export` copies into the install logs.
    #[tokio::test]
    async fn the_probes_leave_nothing_for_show_log_or_export() {
        let (h1, _) = host("h1", &[], "");
        let (mut session, buf) = session_with_targets(RRID, vec![h1]);

        CheckHosts
            .call(&mut session, &matches(&CheckHosts, &[]))
            .await
            .expect("healthy");
        assert!(session.targets().get("h1").unwrap().out().is_empty());

        let before = buf.contents().len();
        crate::commands::ShowLog
            .call(&mut session, &matches(&crate::commands::ShowLog, &[]))
            .await
            .expect("show_log");
        let shown = buf.contents()[before..].to_owned();
        assert!(
            shown.contains("log from h1"),
            "show_log printed nothing: {shown}"
        );
        for probe in sles_probes() {
            let head = probe.lines().next().unwrap().to_owned();
            assert!(!shown.contains(&head), "{head:?} in show_log: {shown}");
        }
    }

    #[tokio::test]
    async fn a_cancel_prints_what_it_has_and_reports_cancelled() {
        let (h1, handle) = host("h1", &[], "");
        let (mut session, buf) = session_with_targets(RRID, vec![h1]);
        session.cancel_token().cancel();

        let err = CheckHosts
            .call(&mut session, &matches(&CheckHosts, &[]))
            .await
            .unwrap_err();

        assert!(matches!(err, CommandError::Cancelled(_)), "{err:?}");
        let out = buf.contents();
        assert!(
            out.starts_with(
                "check_hosts: unknown — 0 ok, 0 warn, 0 fail, 1 unknown of 1 hosts; cancelled"
            ),
            "{out}"
        );
        assert_eq!(out.matches("not run: cancelled").count(), 7, "{out}");
        assert!(handle.commands().is_empty());
    }

    /// The hostile bytes sit on the first stderr line, which the probe quotes,
    /// so only `one_line` can take them out.
    #[tokio::test]
    async fn host_output_is_printed_on_one_sanitised_line() {
        let conn = mock("h1").with_response(
            sles_rpm(),
            log(
                "",
                "error: \u{1b}[31mrpmdb\u{7} broken\u{1b}[0m\tbadly\n",
                1,
            ),
        );
        let t = target("h1", conn, system("SLES", "15-SP5"), Transactional::No);
        let (mut session, buf) = session_with_targets(RRID, vec![t]);

        let _ = CheckHosts
            .call(&mut session, &matches(&CheckHosts, &[]))
            .await
            .unwrap_err();

        let out = buf.contents();
        let row = out
            .lines()
            .find(|l| l.trim_start().starts_with("packages"))
            .expect("packages row");
        assert_eq!(
            row,
            "  packages          unknown rpm exited 1 without an answer for rpm, zypper, glibc, \
             systemd, bash and 14 more: error: rpmdb broken badly"
        );
    }

    /// A failure collected before the cancel is the verdict, not the cancel.
    #[tokio::test]
    async fn a_cancel_does_not_hide_a_host_that_already_failed() {
        let token = tokio_util::sync::CancellationToken::new();
        let conn = sles_mock("h1", &["glibc"], "").with_cancel_on_command(DF, token.clone());
        let t = target("h1", conn, system("SLES", "15-SP5"), Transactional::No);
        let (mut session, buf) = session_with_targets(RRID, vec![t]);
        session.set_cancel_token(token);

        let err = CheckHosts
            .call(&mut session, &matches(&CheckHosts, &[]))
            .await
            .unwrap_err();

        assert!(matches!(err, CommandError::Other(_)), "{err:?}");
        assert_eq!(
            err.to_string(),
            "check_hosts: not healthy: h1 (fail); stopped between checks, so the other checks \
             did not run"
        );
        assert!(
            buf.contents()
                .contains("packages          fail    missing glibc")
        );
    }

    /// An `unknown` from a check that ran is a real result, not the cancel's.
    #[tokio::test]
    async fn a_cancel_does_not_hide_a_real_unknown() {
        let token = tokio_util::sync::CancellationToken::new();
        let conn = sles_mock("h1", &[], "")
            .with_response(sles_rpm(), log("", "error: rpmdb broken\n", 1))
            .with_cancel_on_command(DF, token.clone());
        let t = target("h1", conn, system("SLES", "15-SP5"), Transactional::No);
        let (mut session, _buf) = session_with_targets(RRID, vec![t]);
        session.set_cancel_token(token);

        let err = CheckHosts
            .call(&mut session, &matches(&CheckHosts, &[]))
            .await
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            "check_hosts: not healthy: h1 (unknown); stopped between checks, so the other \
             checks did not run"
        );
    }

    /// A host that could not be checked at all is no cancel either.
    #[tokio::test]
    async fn a_cancel_does_not_hide_an_unchecked_host() {
        let token = tokio_util::sync::CancellationToken::new();
        let conn = sles_mock("h1", &[], "").with_cancel_on_command(DF, token.clone());
        let t = target("h1", conn, system("SLES", "15-SP5"), Transactional::No);
        let rh = target("rh", mock("rh"), system("rhel", "9"), Transactional::No);
        let (mut session, _buf) = session_with_targets(RRID, vec![t, rh]);
        session.set_cancel_token(token);

        let err = CheckHosts
            .call(&mut session, &matches(&CheckHosts, &[]))
            .await
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            "check_hosts: not healthy: rh (unknown); stopped between checks, so the other \
             checks did not run"
        );
    }

    #[tokio::test]
    async fn an_unknown_hostile_product_is_named_as_one_bounded_line() {
        use mtui_types::fixtures::{hostile_field, hostile_field_shown};
        let reason = format!(
            "not checked: base product \"{}\" maps to no known release",
            hostile_field_shown("SLES")
        );
        for json in [false, true] {
            let sys = system(&hostile_field("SLES"), "1");
            let t = target("h1", mock("h1"), sys, Transactional::No);
            let (mut session, buf) = session_with_targets(RRID, vec![t]);
            let argv: &[&str] = if json { &["--json"] } else { &[] };
            let _ = CheckHosts
                .call(&mut session, &matches(&CheckHosts, argv))
                .await
                .unwrap_err();
            if json {
                let doc: Value = serde_json::from_str(&buf.contents()).expect("one JSON document");
                assert_eq!(doc["hosts"][0]["reason"], reason.as_str());
            } else {
                assert_eq!(
                    buf.contents(),
                    format!(
                        "check_hosts: unknown — 0 ok, 0 warn, 0 fail, 1 unknown of 1 hosts\n\
                         h1: unknown — {reason}\n"
                    )
                );
            }
        }
    }

    #[tokio::test]
    async fn min_root_free_from_the_config_reaches_the_check() {
        let (h1, _) = host("h1", &[], "");
        let (mut session, buf) = session_with_targets(RRID, vec![h1]);
        session.config.target_min_root_free = 40_000;

        let _ = CheckHosts
            .call(&mut session, &matches(&CheckHosts, &[]))
            .await
            .unwrap_err();

        assert!(
            buf.contents().contains(
                "root_space        fail    31180 MiB free on /, below min_root_free 40000 MiB"
            ),
            "{}",
            buf.contents()
        );
    }

    #[tokio::test]
    async fn required_packages_from_the_config_reach_the_check() {
        let required = "ca-certificates-site";
        let rpm = rpm(&format!("rpm zypper glibc systemd bash {required}"));
        let conn = with_zypper(
            mock("h1")
                .with_response(rpm.clone(), log(&rpm_answer(&rpm, &[required]), "", 1))
                .with_response(DF, log(DF_OK, "", 0))
                .with_response(SYSTEMCTL, log("", "", 0))
                .with_response(REPOS, log(REPOS_OK, "", 0)),
        );
        let t = target("h1", conn, system("SLES", "15-SP5"), Transactional::No);
        let (mut session, buf) = session_with_targets(RRID, vec![t]);
        session.config.target_required_packages = vec![required.to_owned()];

        let _ = CheckHosts
            .call(&mut session, &matches(&CheckHosts, &[]))
            .await
            .unwrap_err();

        assert!(
            buf.contents()
                .contains("packages          fail    missing ca-certificates-site"),
            "{}",
            buf.contents()
        );
    }

    /// The loaded report's RRID reaches the check, so its own test repository
    /// is not reported as left over.
    #[tokio::test]
    async fn the_loaded_updates_own_repository_does_not_warn() {
        let conn = sles_mock("h1", &[], "")
            .with_response(REPOS, log("[repo-oss]\n[issue-SLES:15-SP5:p=1:1]\n", "", 0));
        let t = target("h1", conn, system("SLES", "15-SP5"), Transactional::No);
        let (mut session, buf) = session_with_targets(RRID, vec![t]);

        CheckHosts
            .call(&mut session, &matches(&CheckHosts, &[]))
            .await
            .expect("the loaded update's repository is not left over");

        assert!(
            buf.contents().contains(
                "test_repositories ok      no test repository of an earlier session (2 listed, 1 \
                 of them the loaded update's)"
            ),
            "{}",
            buf.contents()
        );
    }

    /// serde_json escapes only C0 controls, so the detail must be cleaned of
    /// C1 controls and bidi overrides before it reaches the JSON.
    #[tokio::test]
    async fn json_details_carry_no_c1_control_or_bidi_override() {
        let conn = mock("h1").with_response(
            sles_rpm(),
            log("", "error: \u{9b}31mrpmdb\u{202e} broken\n", 1),
        );
        let t = target("h1", conn, system("SLES", "15-SP5"), Transactional::No);
        let (mut session, buf) = session_with_targets(RRID, vec![t]);

        let _ = CheckHosts
            .call(&mut session, &matches(&CheckHosts, &["--json"]))
            .await
            .unwrap_err();

        let doc: Value = serde_json::from_str(&buf.contents()).expect("one JSON document");
        let detail = doc["hosts"][0]["checks"][0]["detail"].as_str().unwrap();
        assert_eq!(
            detail,
            "rpm exited 1 without an answer for rpm, zypper, glibc, systemd, bash and 14 more: \
             error: rpmdb broken"
        );
    }

    const RRID_B: &str = "SUSE:Maintenance:2:2";

    /// Two loaded templates, `h1` under the active one and `h2` under the other.
    fn two_templates() -> (crate::session::Session, crate::commands::testkit::Buffer) {
        two_templates_with(&[])
    }

    /// As [`two_templates`], with `h2` missing `h2_absent`.
    fn two_templates_with(
        h2_absent: &[&str],
    ) -> (crate::session::Session, crate::commands::testkit::Buffer) {
        let (h1, _) = host("h1", &[], "");
        let (h2, _) = host("h2", h2_absent, "");
        let (mut session, buf) = session_with_targets(RRID, vec![h1]);
        let mut base = mtui_testreport::TestReportBase::new(mtui_config::Config::default());
        base.targets = HostsGroup::new(vec![h2], false);
        base.rrid = RRID_B.parse().ok();
        session
            .templates
            .add(crate::commands::testkit::fake_report_from_base(base));
        (session, buf)
    }

    fn parse(argv: &[&str]) -> ArgMatches {
        crate::command_parser(&CheckHosts)
            .try_get_matches_from(argv)
            .expect("argv parses")
    }

    /// Headless, `--json` never picks the active template on its own: a
    /// client cannot see or switch it, and the other template's host may be
    /// failing.
    #[tokio::test]
    async fn json_with_two_templates_headless_needs_a_template() {
        let (mut session, buf) = two_templates_with(&["glibc"]);
        assert!(!session.is_repl);

        let err = CheckHosts
            .run(&mut session, &parse(&["--json"]))
            .await
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            format!("more than one template is loaded ({RRID}, {RRID_B}); pass template=<RRID>")
        );
        assert_eq!(buf.contents(), "");
    }

    /// Kills a pin that withdraws `all_templates` from the plain call too.
    #[tokio::test]
    async fn text_narrowed_to_one_of_two_templates_is_still_offered_all_templates() {
        let (mut session, buf) = two_templates();

        let err = CheckHosts
            .run(&mut session, &parse(&["--all-templates=false"]))
            .await
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "more than one template is loaded ({RRID}, {RRID_B}); pass template=<RRID>, \
                 or all_templates=true to run it on all 2"
            )
        );
        assert_eq!(buf.contents(), "");
    }

    #[tokio::test]
    async fn json_with_two_templates_reports_the_one_named() {
        let (mut session, buf) = two_templates_with(&["glibc"]);

        let _ = CheckHosts
            .run(&mut session, &parse(&["--json", "-T", RRID_B]))
            .await
            .unwrap_err();

        let doc: Value = serde_json::from_str(&buf.contents()).expect("exactly one JSON document");
        assert_eq!(doc["template"], RRID_B);
        assert_eq!(doc["verdict"], "fail");
        assert_eq!(doc["hosts"].as_array().map(Vec::len), Some(1));
        assert_eq!(doc["hosts"][0]["host"], "h2");
    }

    /// In the REPL the active template is the one the tester sees.
    #[tokio::test]
    async fn json_with_two_templates_in_the_repl_reports_the_active_one() {
        let (mut session, buf) = two_templates_with(&["glibc"]);
        session.is_repl = true;

        CheckHosts
            .run(&mut session, &parse(&["--json"]))
            .await
            .expect("the active template's host is healthy");

        let doc: Value = serde_json::from_str(&buf.contents()).expect("exactly one JSON document");
        assert_eq!(doc["template"], RRID);
        assert_eq!(doc["hosts"].as_array().map(Vec::len), Some(1));
        assert_eq!(doc["hosts"][0]["host"], "h1");
    }

    /// The MCP lock gate resolves templates through the per-call scope, the
    /// same as the driver.
    #[test]
    fn mcp_template_resolution_follows_the_json_rule() {
        use crate::command::{ResolvedTemplates, resolve_command_templates};
        let (session, _buf) = two_templates();
        let argv = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            resolve_command_templates(&CheckHosts, &session, &argv(&["--json"])),
            ResolvedTemplates::Unresolved
        );
        assert_eq!(
            resolve_command_templates(&CheckHosts, &session, &argv(&["--json", "-T", RRID_B])),
            ResolvedTemplates::Loaded(vec![RRID_B.to_owned()])
        );
        assert_eq!(
            resolve_command_templates(&CheckHosts, &session, &argv(&["--json", "--all-templates"])),
            ResolvedTemplates::Unresolved
        );
        let ResolvedTemplates::Loaded(all) =
            resolve_command_templates(&CheckHosts, &session, &argv(&[]))
        else {
            panic!("text output resolves every template");
        };
        assert_eq!(all.len(), 2);
    }

    #[tokio::test]
    async fn json_with_all_templates_is_refused() {
        let (mut session, buf) = two_templates();

        let err = CheckHosts
            .run(&mut session, &parse(&["--json", "--all-templates"]))
            .await
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            "json reports one template; drop all_templates and pick one with template=<RRID>"
        );
        assert_eq!(buf.contents(), "");

        session.is_repl = true;
        let err = CheckHosts
            .run(&mut session, &parse(&["--json", "--all-templates"]))
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "--json reports one template; drop --all-templates and pick one with -T"
        );
        assert_eq!(buf.contents(), "");
    }

    #[tokio::test]
    async fn text_with_two_templates_still_fans_out() {
        let (mut session, buf) = two_templates();

        CheckHosts
            .run(&mut session, &parse(&[]))
            .await
            .expect("both templates' hosts are healthy");

        let out = buf.contents();
        assert_eq!(out.matches("check_hosts: ok").count(), 2, "{out}");
        assert!(out.contains(&format!("=== {RRID} ===")), "{out}");
        assert!(out.contains(&format!("=== {RRID_B} ===")), "{out}");
        assert!(
            out.contains("\nh1: ok\n") && out.contains("\nh2: ok\n"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn no_hosts_is_an_error_not_a_silent_success() {
        let (mut session, _buf) = empty_session();
        let args = crate::command_parser(&CheckHosts)
            .try_get_matches_from(Vec::<String>::new())
            .expect("argv parses");
        let err = CheckHosts.run(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::NoRefhostsDefined), "{err:?}");
    }
}
