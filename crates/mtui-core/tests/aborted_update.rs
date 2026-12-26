//! An `update` dropped while its patch runs, or a `prepare` while it installs,
//! as a forced abort does, leaves a record that `unload` and `remove_host`
//! refuse on; one of an `install` they warn about.

mod support;

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use mtui_config::Config;
use mtui_core::display::{ColorMode, CommandPromptDisplay};
use mtui_core::{Session, dispatch_line, register_all};
use mtui_hosts::{Connection, HostsGroup, MockConnection, Target};
use mtui_testreport::{SlReport, TestReport};
use mtui_types::RequestReviewID;
use mtui_types::enums::TargetState;
use mtui_types::hostlog::CommandLog;
use mtui_types::system::{System, SystemProduct};
use support::Buffer;

const RRID: &str = "SUSE:Maintenance:42:7";
const UPDATE: &str = "update --noprepare --allow-unassigned";

/// A session with a loaded SL report shipping `pkg-a`, over one SLES host.
fn session(buf: &Buffer, conn: MockConnection) -> Session {
    session_over(buf, vec![conn])
}

/// [`session`] over one SLES host per connection, which run one at a time.
fn session_over(buf: &Buffer, conns: Vec<MockConnection>) -> Session {
    let product = SystemProduct::new("SLES", "15.5", "x86_64");
    let targets = conns
        .into_iter()
        .map(|conn| {
            let host = conn.hostname().to_owned();
            let mut t = Target::with_connection(host, TargetState::Enabled, Box::new(conn));
            t.set_system(System::new(product.clone(), BTreeSet::new(), false), false);
            t
        })
        .collect();
    let config = Config::default();
    let mut report = SlReport::new(config.clone());
    let base = report.base_mut();
    base.rrid = Some(RequestReviewID::parse(RRID).unwrap());
    base.packages.insert(
        "SLES:15".to_owned(),
        HashMap::from([("pkg-a".to_owned(), "2.0-1".to_owned())]),
    );
    base.update_repos
        .insert(product, "https://example/repo".to_owned());
    base.targets = HostsGroup::new(targets, false);
    base.targets.set_max_parallel(1);
    let display = CommandPromptDisplay::with_sink(Box::new(buf.clone()), ColorMode::Never);
    let mut session = Session::with_display(config, false, display);
    session.templates.add(Box::new(report));
    session
}

fn conn() -> MockConnection {
    conn_to("h1")
}

fn conn_to(host: &str) -> MockConnection {
    MockConnection::new(host).with_default(CommandLog::new("", "", "", 0, 0))
}

/// The patch script an uninterrupted `update` sends.
async fn patch_script() -> String {
    let conn = conn();
    let mut session = session(&Buffer::default(), conn.clone());
    dispatch_line(&register_all(), &mut session, UPDATE)
        .await
        .expect("the patch passed its checks");
    conn.commands()
        .into_iter()
        .find(|c| c.contains("zypper -n patches"))
        .expect("the patch was sent")
}

#[tokio::test(start_paused = true)]
async fn unload_and_remove_host_refuse_after_an_update_aborted_during_the_patch() {
    let patch = patch_script().await;
    refused_after_an_abort(
        UPDATE,
        &patch,
        &format!("h1: {RRID} may be partly applied (pkg-a) and not rolled back"),
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn unload_and_remove_host_refuse_after_a_prepare_aborted_during_its_install() {
    let said = "h1: `prepare` ran for pkg-a and neither a `downgrade` nor an `uninstall` followed \
                (it may have been installed before)";
    // `update` runs the same prepare first.
    for line in [
        "prepare --allow-removal --allow-unassigned",
        "prepare --update --allow-removal --allow-unassigned",
        "update --allow-removal --allow-unassigned",
    ] {
        refused_after_an_abort(line, "LC_ALL=C zypper -n in -y -l  pkg-a", said).await;
    }
}

#[tokio::test(start_paused = true)]
async fn unload_and_remove_host_name_an_install_that_was_aborted_or_failed_half_way() {
    const INSTALL: &str = "LC_ALL=C zypper -n in -y -l pkg-x";
    let answering = |exit| conn().with_response(INSTALL, CommandLog::new(INSTALL, "", "", exit, 0));
    let blocked = || conn().with_blocking_command(INSTALL, Arc::new(tokio::sync::Notify::new()));
    for teardown in [format!("unload {RRID}"), "remove_host -t h1".to_owned()] {
        for (what, conn, named) in [
            ("aborted", blocked(), true),
            ("lost session", answering(-1), true),
            ("failed commit", answering(8), true),
            ("package not found", answering(104), false),
        ] {
            let buf = Buffer::default();
            let mut session = session(&buf, conn.clone());
            let registry = register_all();
            let install = dispatch_line(
                &registry,
                &mut session,
                "install pkg-x --allow-removal --allow-unassigned",
            );
            let ended = tokio::time::timeout(Duration::from_secs(60), install).await;
            assert_eq!(ended.is_err(), what == "aborted", "{what}: {ended:?}");
            assert!(conn.commands().contains(&INSTALL.to_owned()), "{what}");

            let said = buf.contents().len();
            dispatch_line(&registry, &mut session, &teardown)
                .await
                .expect("an install never blocks a teardown");
            let said = buf.contents()[said..].to_owned();
            assert_eq!(
                said.contains(
                    "warning: h1: `install` ran for pkg-x and no later `uninstall` removed it \
                     (it may have been installed before)"
                ),
                named,
                "{teardown}, {what}: {said}"
            );
        }
    }
}

/// A host whose turn never came before the abort, or whose redial failed, was
/// not sent the command, so no teardown may say that it ran there.
#[tokio::test(start_paused = true)]
async fn a_host_the_command_was_never_sent_to_is_not_named_as_carrying_it() {
    let patch = patch_script().await;
    let mut wrong = Vec::new();
    for (line, sent, says) in [
        (
            "install pkg-x --allow-removal --allow-unassigned",
            "LC_ALL=C zypper -n in -y -l pkg-x",
            "`install` ran for pkg-x",
        ),
        (
            "prepare --allow-removal --allow-unassigned",
            "LC_ALL=C zypper -n in -y -l  pkg-a",
            "`prepare` ran for pkg-a",
        ),
        (UPDATE, patch.as_str(), RRID),
    ] {
        for queued in [true, false] {
            let (h1, h2) = if queued {
                let gate = Arc::new(tokio::sync::Notify::new());
                (conn().with_blocking_command(sent, gate), conn_to("h2"))
            } else {
                (conn(), conn_to("h2").with_unsent(sent))
            };
            let buf = Buffer::default();
            let mut session = session_over(&buf, vec![h1.clone(), h2.clone()]);
            let registry = register_all();
            let command = dispatch_line(&registry, &mut session, line);
            let ended = tokio::time::timeout(Duration::from_secs(60), command).await;
            assert_eq!(ended.is_err(), queued, "{line}: {ended:?}");
            assert!(h1.commands().iter().any(|c| c == sent), "{line}");
            assert!(!h2.commands().iter().any(|c| c == sent), "{line}");

            let said = buf.contents().len();
            let _ = dispatch_line(&registry, &mut session, &format!("unload {RRID}")).await;
            let said = buf.contents()[said..].to_owned();
            assert!(said.contains(&format!("h1: {says}")), "{line}: {said}");
            if said.contains(&format!("h2: {says}")) {
                wrong.push(format!("{line}, queued: {queued}: {said}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The workflow rows in `conn`'s remote history, without timestamp and user.
fn history(conn: &MockConnection) -> Vec<String> {
    String::from_utf8(conn.file_contents("/var/log/mtui.log").unwrap_or_default())
        .unwrap()
        .lines()
        .filter_map(|l| l.splitn(3, ':').nth(2))
        .filter(|row| !row.starts_with("connect"))
        .map(str::to_owned)
        .collect()
}

/// h2 answers again by the time the rows are written, so only what mtui knows
/// about the run can keep a false one off it.
#[tokio::test(start_paused = true)]
async fn only_a_host_the_command_was_never_sent_to_gets_no_history_row() {
    let mut wrong = Vec::new();
    for (line, marks, answer, row) in [
        (
            "install pkg-x --allow-removal --allow-unassigned",
            "zypper -n in ",
            "",
            "install:pkg-x".to_owned(),
        ),
        (
            "uninstall pkg-x --allow-removal",
            "zypper -n rm ",
            "",
            "uninstall-sent:pkg-x".to_owned(),
        ),
        (
            "prepare --allow-removal --allow-unassigned",
            "zypper -n in ",
            "",
            format!("prepare:{RRID}:pkg-a"),
        ),
        (
            "prepare --installed --allow-removal --allow-unassigned",
            "zypper -n in ",
            "pkg-a\n",
            "prepare:pkg-a".to_owned(),
        ),
        (
            UPDATE,
            "zypper -n patches",
            "",
            format!("update:{RRID}:pkg-a"),
        ),
        (
            "downgrade --allow-removal --allow-unassigned",
            "--oldpackage",
            "pkg-a = 1.0-1\n",
            format!("downgrade-sent:{RRID}:pkg-a"),
        ),
    ] {
        let host = |name| conn_to(name).with_default(CommandLog::new("", answer, "", 0, 0));
        let registry = register_all();
        let plain = host("h1");
        let mut on_one = session(&Buffer::default(), plain.clone());
        let ended = dispatch_line(&registry, &mut on_one, line).await;
        let commands = plain.commands();
        let sent = commands
            .iter()
            .find(|c| c.contains(marks))
            .unwrap_or_else(|| panic!("{line}: {ended:?} {commands:?}"));

        let lost = CommandLog::new(sent, "", "", -1, 0);
        for (what, h2, rows) in [
            ("never sent", host("h2").with_unsent(sent), vec![]),
            (
                "lost session",
                host("h2").with_response(sent, lost),
                vec![row.clone()],
            ),
        ] {
            let h1 = host("h1");
            let buf = Buffer::default();
            let mut both = session_over(&buf, vec![h1.clone(), h2.clone()]);
            let ended = dispatch_line(&registry, &mut both, line).await;
            assert!(ended.is_err(), "{line}, {what}: {}", buf.contents());
            assert!(history(&h1).contains(&row), "{line}: {:?}", history(&h1));
            if history(&h2) != rows {
                wrong.push(format!("{line}, {what}: {:?}", history(&h2)));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Drops `line` while `sent` runs on the host, then expects both teardowns to
/// refuse, each printing `says`.
async fn refused_after_an_abort(line: &str, sent: &str, says: &str) {
    let conn = conn().with_blocking_command(sent, Arc::new(tokio::sync::Notify::new()));
    let buf = Buffer::default();
    let mut session = session(&buf, conn.clone());
    let registry = register_all();

    let command = dispatch_line(&registry, &mut session, line);
    assert!(
        tokio::time::timeout(Duration::from_secs(60), command)
            .await
            .is_err(),
        "{line}: the host's command must still run when it is dropped"
    );
    assert_eq!(conn.commands().last().map(String::as_str), Some(sent));

    for (line, refused) in [
        (format!("unload {RRID}"), "unload refused"),
        (
            "remove_host -t h1".to_owned(),
            "remove_host refused, nothing was removed",
        ),
    ] {
        let said = buf.contents().len();
        let err = dispatch_line(&registry, &mut session, &line)
            .await
            .expect_err("the host may still carry packages")
            .to_string();
        assert!(err.contains(refused), "{line}: {err}");
        assert_eq!(buf.contents()[said..].trim_end(), says, "{line}");
    }
}
