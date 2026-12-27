//! What `unlock --force` without `-t` acts on over MCP, which the reply to a
//! forced `job_cancel` states.

#![cfg(feature = "mcp")]

use mtui_config::Config;
use mtui_core::register_all;
use mtui_hosts::{HostsGroup, MockConnection, TARGET_LOCK_PATH, Target};
use mtui_mcp::McpSession;
use mtui_testreport::{ObsReport, TestReport};
use mtui_types::RequestReviewID;
use mtui_types::enums::TargetState;

const RRID_A: &str = "SUSE:Maintenance:1:1";
const RRID_B: &str = "SUSE:Maintenance:2:2";

/// Runs `unlock --force <args>` with the first `loaded` templates loaded, each
/// host locked by another user, and returns the result with the hosts released.
async fn force_unlock(loaded: usize, args: &[&str]) -> (Result<String, String>, Vec<&'static str>) {
    let session = McpSession::new(Config::default());
    let mut hosts = Vec::new();
    let templates = [
        (
            RRID_A,
            &[
                ("a-on", TargetState::Enabled),
                ("a-off", TargetState::Disabled),
            ][..],
        ),
        (RRID_B, &[("b-on", TargetState::Enabled)][..]),
    ];
    for (rrid, group) in &templates[..loaded] {
        let mut targets = Vec::new();
        for (name, state) in *group {
            let conn = MockConnection::new(*name)
                .with_file(TARGET_LOCK_PATH, b"1700000000:someone-else:4242".to_vec());
            hosts.push((*name, conn.clone()));
            targets.push(Target::with_connection(*name, *state, Box::new(conn)));
        }
        let mut guard = session.session().lock().await;
        let mut report = ObsReport::new(guard.config.clone());
        report.base_mut().rrid = Some(RequestReviewID::parse(rrid).unwrap());
        report.base_mut().targets = HostsGroup::new(targets, false);
        guard.templates.add(Box::new(report));
    }

    let argv: Vec<String> = ["--force"]
        .iter()
        .chain(args)
        .map(|a| (*a).to_owned())
        .collect();
    let reply = session
        .run_command(&register_all(), "unlock", &argv)
        .await
        .map_err(|e| e.stderr);
    let released = hosts
        .into_iter()
        .filter(|(_, conn)| conn.file_contents(TARGET_LOCK_PATH).is_none())
        .map(|(name, _)| name)
        .collect();
    (reply, released)
}

#[tokio::test]
async fn it_releases_every_enabled_host_of_the_addressed_template() {
    for (loaded, args, expected) in [
        (1, &[][..], &["a-on"][..]),
        (2, &["-T", RRID_A], &["a-on"]),
        (2, &["-T", RRID_B], &["b-on"]),
        (2, &["--all-templates"], &["a-on", "b-on"]),
    ] {
        let (reply, released) = force_unlock(loaded, args).await;
        assert!(reply.is_ok(), "{loaded} {args:?}: {reply:?}");
        assert_eq!(released, expected, "{loaded} {args:?}");
    }
}

#[tokio::test]
async fn it_is_refused_with_several_templates_and_none_named() {
    let (reply, released) = force_unlock(2, &[]).await;

    let refusal = reply.expect_err("ambiguous");
    assert!(
        refusal.contains("more than one template is loaded"),
        "{refusal}"
    );
    assert!(released.is_empty(), "{released:?}");
}
