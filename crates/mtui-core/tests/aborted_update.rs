//! An `update` dropped while its patch runs, as a forced abort does, leaves a
//! record that `unload` and `remove_host` refuse on.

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
    let conn = conn().with_blocking_command(patch.clone(), Arc::new(tokio::sync::Notify::new()));
    let buf = Buffer::default();
    let mut session = session(&buf, conn.clone());
    let registry = register_all();

    let update = dispatch_line(&registry, &mut session, UPDATE);
    assert!(
        tokio::time::timeout(Duration::from_secs(60), update)
            .await
            .is_err(),
        "the patch must still run when the update is dropped"
    );
    assert_eq!(conn.commands().last(), Some(&patch));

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
            .expect_err("the update may still be on the host")
            .to_string();
        assert!(err.contains(refused), "{line}: {err}");
        assert_eq!(
            buf.contents()[said..].trim_end(),
            format!("h1: {RRID} may be partly applied (pkg-a) and not rolled back"),
            "{line}"
        );
    }
}
