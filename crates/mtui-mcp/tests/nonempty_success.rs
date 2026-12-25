//! #525: a successful workflow fan-out must reach the MCP client as text.
//!
//! The registry-wide guard in `mtui-core` proves the *display* is written; this
//! proves the MCP pipe carries it, on both the foreground and the background-job
//! path, driving the real report flows over `MockConnection` hosts rather than a
//! test double (the double is what hid the defect in the first place).

#![cfg(feature = "mcp")]

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use mtui_config::Config;
use mtui_core::{Registry, register_all};
use mtui_hosts::{HostsGroup, MockConnection, Target};
use mtui_mcp::{JobState, McpSession};
use mtui_testreport::{ObsReport, TestReport};
use mtui_types::RequestReviewID;
use mtui_types::enums::TargetState;
use mtui_types::hostlog::CommandLog;
use mtui_types::system::{System, SystemProduct};
use tempfile::TempDir;

const RRID: &str = "SUSE:Maintenance:42:7";
const HOSTS: [&str; 2] = ["h1", "h2"];

/// The removal guard's dry run of installing `pkg-a`.
const INSTALL_PROBE: &str = "LC_ALL=C zypper -x -n in --dry-run -y -l pkg-a";

/// An enabled SLES 15.5 host whose every command exits 0 printing the
/// downgrade probe's answer, so all five flows resolve a doer and pass their
/// checks — the clean-transaction case, which emits no diagnostics. Its
/// install dry run removes nothing.
fn sles_target(hostname: &str) -> Target {
    let clean =
        "<?xml version='1.0'?>\n<stream>\n<install-summary>\n</install-summary>\n</stream>\n";
    let conn = MockConnection::new(hostname)
        .with_default(CommandLog::new("", "pkg-a = 1.0-1\n", "", 0, 0))
        .with_response(
            INSTALL_PROBE,
            CommandLog::new(INSTALL_PROBE, clean, "", 0, 0),
        );
    let mut target = Target::with_connection(hostname, TargetState::Enabled, Box::new(conn));
    target.set_system(
        System::new(
            SystemProduct::new("SLES", "15.5", "x86_64"),
            BTreeSet::new(),
            false,
        ),
        false,
    );
    target
}

/// A session with one loaded, active report carrying [`HOSTS`] and a package,
/// over a throwaway `template_dir` the caller keeps alive.
async fn session_with_hosts() -> (Arc<McpSession>, TempDir) {
    session_with_targets(HOSTS.iter().map(|h| sles_target(h)).collect()).await
}

/// [`session_with_hosts`] over `targets`.
async fn session_with_targets(targets: Vec<Target>) -> (Arc<McpSession>, TempDir) {
    let tmp = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.template_dir = tmp.path().to_path_buf();

    let session = McpSession::new(config);
    {
        let mut guard = session.session().lock().await;
        let mut report = ObsReport::new(guard.config.clone());
        report.base_mut().rrid = Some(RequestReviewID::parse(RRID).unwrap());
        // Non-empty, or `update`'s #396 pre-flight refuses before dispatching.
        report.base_mut().packages.insert(
            "SLES:15".to_owned(),
            [("pkg-a".to_owned(), "2.0-1".to_owned())]
                .into_iter()
                .collect(),
        );
        // Matching the hosts' product, or the repository add reaches no host.
        report.base_mut().update_repos.insert(
            SystemProduct::new("SLES", "15.5", "x86_64"),
            "https://example/repo".to_owned(),
        );
        report.base_mut().targets = HostsGroup::new(targets, false);
        guard.templates.add(Box::new(report));
        guard.templates.set_active(RRID);
    }
    (session, tmp)
}

/// Awaits a job's terminal state, polling as the worker records it.
async fn await_terminal(session: &McpSession, job_id: &str) -> JobState {
    for _ in 0..1000 {
        let state = session
            .job_status_wait(job_id, Duration::ZERO)
            .await
            .expect("job exists")
            .state;
        if state != JobState::Running {
            return state;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("job {job_id} did not reach a terminal state");
}

/// The five workflow fan-outs and the argv that drives each to a clean success.
/// The mock hosts answer only the install dry run, which `update`'s prepare
/// runs; the other flows skip the removal guard. No OBS here, so the review
/// hold is overridden, which prints nothing.
fn cases() -> Vec<(&'static str, Vec<String>)> {
    let argv = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    vec![
        ("update", argv(&["--allow-unassigned"])),
        ("update", argv(&["--allow-removal", "--allow-unassigned"])),
        (
            "prepare",
            argv(&["-u", "--allow-removal", "--allow-unassigned"]),
        ),
        (
            "install",
            argv(&["--allow-removal", "--allow-unassigned", "pkg-a"]),
        ),
        ("uninstall", argv(&["--allow-removal", "pkg-a"])),
        (
            "downgrade",
            argv(&["--allow-removal", "--allow-unassigned"]),
        ),
    ]
}

/// A foreground tool call never returns an empty success block, and its text
/// names every host the op ran over.
#[tokio::test]
async fn foreground_success_returns_the_hosts_it_ran_over() {
    let registry: Registry = register_all();
    for (name, argv) in cases() {
        let (sess, _tmp) = session_with_hosts().await;
        let out = sess
            .run_command(&registry, name, &argv)
            .await
            .unwrap_or_else(|e| panic!("{name} should succeed: {e:?}"));
        assert!(
            !out.trim().is_empty(),
            "{name} returned an empty success block"
        );
        assert!(
            out.contains(&format!("{name} completed on")),
            "got: {out:?}"
        );
        for host in HOSTS {
            assert!(out.contains(host), "{name} did not name {host}: {out:?}");
        }
    }
}

/// A report with nothing to install fails each workflow tool that needs the
/// update's packages, and its host receives nothing.
#[tokio::test]
async fn a_minimal_report_fails_the_tool_and_sends_the_host_nothing() {
    const MINIMAL: &str = "SUSE:SLFO:1.2:7819";
    let registry: Registry = register_all();
    for name in ["prepare", "update", "downgrade"] {
        let conn = MockConnection::new("h1").with_default(CommandLog::new("", "", "", 0, 0));
        let target = Target::with_connection("h1", TargetState::Enabled, Box::new(conn.clone()));
        let session = McpSession::new(Config::default());
        {
            let mut guard = session.session().lock().await;
            let doc = mtui_types::fixtures::slfo_minimal().parse().unwrap();
            let mut report = mtui_testreport::SlReport::new(guard.config.clone());
            mtui_testreport::apply_document(report.base_mut(), &doc);
            report.base_mut().document = Some(doc);
            report.base_mut().targets = HostsGroup::new(vec![target], false);
            guard.templates.add(Box::new(report));
            guard.templates.set_active(MINIMAL);
        }

        let err = session
            .run_command(&registry, name, &["--allow-unassigned".to_owned()])
            .await
            .expect_err("nothing to install");

        assert_eq!(
            err.stderr.trim(),
            format!(
                "{MINIMAL} is a minimal report: no product composes this update, so there is \
                 nothing to install; {name} ran nothing on any host"
            )
        );
        assert!(conn.events().is_empty(), "{name}: {:?}", conn.events());
    }
}

/// The same for `background: true` — the worker goes through `run_command`, but
/// the text reaches the client via `job_result`.
#[tokio::test]
async fn backgrounded_success_returns_the_hosts_it_ran_over() {
    let registry = Arc::new(register_all());
    for (name, argv) in cases() {
        let (sess, _tmp) = session_with_hosts().await;
        let job_id = sess
            .start_job(Arc::clone(&registry), name, argv)
            .unwrap_or_else(|e| panic!("{name} should start: {e:?}"));
        assert_eq!(
            await_terminal(&sess, &job_id).await,
            JobState::Done,
            "{name}"
        );
        let out = sess
            .job_result_wait(&job_id, Duration::ZERO)
            .await
            .unwrap_or_else(|e| panic!("{name} job_result: {e:?}"));
        assert!(!out.trim().is_empty(), "{name} job yielded no text");
        assert!(
            out.contains(&format!("{name} completed on")),
            "got: {out:?}"
        );
        for host in HOSTS {
            assert!(out.contains(host), "{name} did not name {host}: {out:?}");
        }
    }
}

/// A host whose tracked `pkg-a` stays at `1.0-1` through a patch that ships
/// `2.0-1` reaches the tool result as a qualified confirmation and the finding.
#[tokio::test]
async fn an_update_finding_reaches_the_tool_result() {
    const QUERY: &str = "LC_ALL=C rpm -q --queryformat \"%{Name} %{Version}-%{Release}\n\" pkg-a";
    let conn = MockConnection::new("h1")
        .with_default(CommandLog::new("", "", "", 0, 0))
        .with_response(QUERY, CommandLog::new(QUERY, "pkg-a 1.0-1\n", "", 0, 0));
    let mut target = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
    target.set_system(
        System::new(
            SystemProduct::new("SLES", "15.5", "x86_64"),
            BTreeSet::new(),
            false,
        ),
        false,
    );
    let mut pkg = mtui_types::package::Package::new("pkg-a");
    pkg.set_required(Some("2.0-1")).unwrap();
    target.set_packages(vec![pkg]);
    let (sess, _tmp) = session_with_targets(vec![target]).await;

    let out = sess
        .run_command(
            &register_all(),
            "update",
            &["--noprepare".to_owned(), "--allow-unassigned".to_owned()],
        )
        .await
        .expect("the patch passed its checks");

    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(
        lines.first().copied(),
        Some(
            "update completed on h1: the patch passed its checks, with 1 degradation reported \
             below"
        ),
        "{out}"
    );
    assert!(
        lines.contains(
            &"h1: pkg-a was not updated by the patch (before the patch: 1.0-1; after it: 1.0-1; \
              the update's version: 2.0-1)"
        ),
        "{out}"
    );
}

/// Outside the unit-test seam the hold is read: with no oscrc to read it
/// with, `install` on a loaded Maintenance update is refused before any host.
#[tokio::test]
#[serial_test::serial(osc_config_env)]
async fn install_without_credentials_is_refused() {
    let probe = MockConnection::new("h1").with_default(CommandLog::new("", "", "", 0, 0));
    let target = Target::with_connection("h1", TargetState::Enabled, Box::new(probe.clone()));
    let (sess, _tmp) = session_with_targets(vec![target]).await;
    let _oscrc = mtui_core::test_support::NoOscrc::set();

    let out = sess
        .run_command(&register_all(), "install", &["pkg-a".to_owned()])
        .await;

    let err = format!("{:?}", out.expect_err("an unreadable hold must refuse"));
    assert!(
        err.contains("install refused: could not read who holds the review of"),
        "{err}"
    );
    assert!(probe.commands().is_empty(), "{:?}", probe.commands());
}
