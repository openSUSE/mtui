//! An `update` dropped while its patch runs, or a `prepare` while it installs,
//! as a forced abort does, leaves a record that `unload` and `remove_host`
//! refuse on.

mod support;

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use mtui_config::Config;
use mtui_core::display::{ColorMode, CommandPromptDisplay};
use mtui_core::{Session, dispatch_line, register_all};
use mtui_hosts::{HostsGroup, MockConnection, Target};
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
    let mut target = Target::with_connection("h1", TargetState::Enabled, Box::new(conn));
    let product = SystemProduct::new("SLES", "15.5", "x86_64");
    target.set_system(System::new(product.clone(), BTreeSet::new(), false), false);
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
    base.targets = HostsGroup::new(vec![target], false);
    let display = CommandPromptDisplay::with_sink(Box::new(buf.clone()), ColorMode::Never);
    let mut session = Session::with_display(config, false, display);
    session.templates.add(Box::new(report));
    session
}

fn conn() -> MockConnection {
    MockConnection::new("h1").with_default(CommandLog::new("", "", "", 0, 0))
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
        refused_after_an_abort(line, "zypper -n in -y -l  pkg-a", said).await;
    }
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
