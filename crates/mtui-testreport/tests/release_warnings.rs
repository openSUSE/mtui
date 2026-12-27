//! What a teardown logs for each host whose locks it could not release.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use mtui_config::options::Config;
use mtui_hosts::{CloseRelease, HostArbiter, MockConnection, Target};
use mtui_testreport::{ObsReport, TestReport, Unattached};
use mtui_types::enums::TargetState;

use crate::log_capture::capture_events_async;

const RRID: &str = "SUSE:Maintenance:1:1";

fn failing(host: &str) -> MockConnection {
    MockConnection::new(host).failing_sftp_remove()
}

fn hung(host: &str) -> MockConnection {
    MockConnection::new(host).with_blocking_sftp_remove(Arc::default())
}

/// A host an attach left with its operation lock written.
async fn unattached(conn: MockConnection) -> Unattached {
    let host = mtui_hosts::Connection::hostname(&conn).to_owned();
    let mut target = Target::with_connection(host, TargetState::Enabled, Box::new(conn));
    target.lock("testing of x").await.expect("locked");
    Unattached {
        target,
        pool: false,
    }
}

/// The hosts `report`'s release names, and the lines it logs for them.
async fn release(report: &mut ObsReport) -> (BTreeMap<String, CloseRelease>, Vec<String>) {
    let mut left = BTreeMap::new();
    let logs = capture_events_async(async {
        left = report.release_pool_claims(Duration::from_secs(5)).await;
    })
    .await;
    let lines = logs
        .lines()
        .filter_map(|l| l.strip_prefix(" message="))
        .filter(|l| l.starts_with("remote lock release"))
        .map(str::to_owned)
        .collect();
    (left, lines)
}

/// Only a release that ran out of its budget is said to have.
#[tokio::test(start_paused = true)]
async fn a_failed_release_is_not_called_a_timeout() {
    // Another session holding the hosts sends them down the other release path.
    for contested in [false, true] {
        let mut report = ObsReport::new(Config::default());
        if contested {
            let arbiter: &'static HostArbiter = Box::leak(Box::default());
            for host in ["h1", "h2"] {
                assert!(arbiter.try_acquire(host, &("reg-2".to_owned(), RRID.to_owned())));
            }
            report.base_mut().arbiter = Some(arbiter);
            report.base_mut().owner = Some(("reg-1".to_owned(), RRID.to_owned()));
        }
        for conn in [failing("h1"), hung("h2"), MockConnection::new("h3")] {
            let host = unattached(conn).await;
            report.base_mut().unattached.push(host);
        }

        let (left, lines) = release(&mut report).await;

        let expected = [
            ("h1".to_owned(), CloseRelease::Attempted),
            ("h2".to_owned(), CloseRelease::Unfinished),
        ];
        assert_eq!(left, expected.into(), "contested: {contested}");
        assert_eq!(
            lines,
            [
                "remote lock release on h1 failed",
                "remote lock release on h2 did not succeed within 5 seconds",
            ],
            "contested: {contested}"
        );
    }
}

/// `add_host -t X -t X` cut off leaves two entries of one host.
#[tokio::test(start_paused = true)]
async fn a_host_with_a_failed_and_a_hung_release_is_named_once_as_out_of_time() {
    for hung_first in [false, true] {
        let mut conns = [failing("h1"), hung("h1")];
        if hung_first {
            conns.reverse();
        }
        let mut report = ObsReport::new(Config::default());
        for conn in conns {
            let host = unattached(conn).await;
            report.base_mut().unattached.push(host);
        }

        let (left, lines) = release(&mut report).await;

        let expected = [("h1".to_owned(), CloseRelease::Unfinished)];
        assert_eq!(left, expected.into(), "hung first: {hung_first}");
        assert_eq!(
            lines,
            ["remote lock release on h1 did not succeed within 5 seconds"],
            "hung first: {hung_first}"
        );
    }
}
