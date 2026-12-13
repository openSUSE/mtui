//! Golden snapshot of the remote history format.
//!
//! Every `/var/log/mtui.log` row is a cross-process contract: other mtui
//! releases sharing a host read the same file, so the bytes of each row are
//! frozen here, and the readers of older releases are replayed against them.

use mtui_config::Config;
use mtui_hosts::history::{self, op_fields};
use mtui_hosts::{MockConnection, Target};
use mtui_types::enums::TargetState;

const LOG: &str = "/var/log/mtui.log";
const RRID: &str = "SUSE:Maintenance:1:2";

/// Every row mtui writes, as `alice`, with each timestamp masked to `<ts>`.
async fn written_rows() -> String {
    let conn = MockConnection::new("h1");
    let handle = conn.clone();
    let mut config = Config::default();
    config.session_user = "alice".to_owned();
    let mut t =
        Target::with_connection_and_config(&config, "h1", TargetState::Enabled, Box::new(conn));
    let two = ["pkg-a".to_owned(), "pkg-b".to_owned()];
    let one = ["pkg-a".to_owned()];
    for fields in [
        op_fields(history::PREPARE, Some(RRID), &two),
        op_fields(history::PREPARE, None, &two),
        op_fields(history::UPDATE, Some(RRID), &two),
        op_fields(history::DOWNGRADE_SENT, Some(RRID), &two),
        op_fields(history::DOWNGRADE_SENT, None, &two),
        op_fields(history::DOWNGRADE, Some(RRID), &two),
        op_fields(history::DOWNGRADE, None, &two),
        vec!["install".to_owned(), one.join(" ")],
        op_fields(history::UNINSTALL_SENT, None, &one),
        vec!["uninstall".to_owned(), one.join(" ")],
    ] {
        t.add_history(&fields).await;
    }
    let written = String::from_utf8(handle.file_contents(LOG).expect("rows written")).unwrap();
    written
        .split_inclusive('\n')
        .map(|row| {
            let (ts, rest) = row.split_once(':').expect("a timestamp");
            assert!(ts.parse::<u64>().is_ok(), "timestamp of {row:?}");
            format!("<ts>:{rest}")
        })
        .collect()
}

#[tokio::test]
async fn history_rows_are_stable() {
    let rows = written_rows().await;
    assert!(rows.ends_with('\n'), "{rows:?}");
    insta::assert_snapshot!("history_rows", rows);
}

/// The 26.4.1 `list_history`: `-e <event>` keeps a line holding `:<event>`,
/// then each line splits on its first two colons, with an `f64` timestamp.
fn released_list_history(log: &str, event: Option<&str>) -> Vec<(String, String)> {
    log.lines()
        .filter(|l| event.is_none_or(|e| l.contains(&format!(":{e}"))))
        .filter_map(|line| {
            let mut parts = line.splitn(3, ':');
            let (when, who, event) = (parts.next()?, parts.next()?, parts.next()?);
            when.parse::<f64>().ok()?;
            Some((who.to_owned(), event.to_owned()))
        })
        .collect()
}

#[tokio::test]
async fn older_releases_still_read_every_row() {
    let log = written_rows().await.replace("<ts>", "1765000000");

    let all = released_list_history(&log, None);
    assert_eq!(all.len(), log.lines().count(), "a row was dropped: {all:?}");
    assert!(all.iter().all(|(who, _)| who == "alice"), "{all:?}");

    let events: Vec<String> = released_list_history(&log, Some("downgrade"))
        .into_iter()
        .map(|(_, event)| event)
        .collect();
    assert_eq!(
        events,
        [
            format!("downgrade-sent:{RRID}:pkg-a pkg-b"),
            "downgrade-sent:pkg-a pkg-b".to_owned(),
            format!("downgrade:{RRID}:pkg-a pkg-b"),
            "downgrade:pkg-a pkg-b".to_owned(),
        ]
    );
    let installs: Vec<String> = released_list_history(&log, Some("install"))
        .into_iter()
        .map(|(_, event)| event)
        .collect();
    assert_eq!(installs, ["install:pkg-a"]);

    let events: Vec<String> = released_list_history(&log, Some("prepare"))
        .into_iter()
        .map(|(_, event)| event)
        .collect();
    assert_eq!(
        events,
        [
            format!("prepare:{RRID}:pkg-a pkg-b"),
            "prepare:pkg-a pkg-b".to_owned(),
        ]
    );
}

/// The connect-time reader that shipped without `downgrade-sent`: it acts
/// only on a row whose verb is exactly `update` or `downgrade`.
fn exact_match_reader_verb_is(row: &str, want: &str) -> bool {
    let mut parts = row.splitn(3, ':');
    let (Some(_), Some(_), Some(rest)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let verb = rest.split_once(':').map_or(rest, |(verb, _)| verb);
    verb == want
}

fn exact_match_reader_settles(row: &str) -> bool {
    exact_match_reader_verb_is(row, "downgrade")
}

#[tokio::test]
async fn the_exact_match_reader_opens_nothing_on_a_prepare() {
    let log = written_rows().await;
    let opening: Vec<&str> = log
        .lines()
        .filter(|row| exact_match_reader_verb_is(row, "update"))
        .collect();
    assert_eq!(opening, [format!("<ts>:alice:update:{RRID}:pkg-a pkg-b")]);
}

#[tokio::test]
async fn the_exact_match_reader_stays_open_on_downgrade_sent() {
    let log = written_rows().await;
    let settling: Vec<&str> = log
        .lines()
        .filter(|row| exact_match_reader_settles(row))
        .collect();
    assert_eq!(
        settling,
        [
            format!("<ts>:alice:downgrade:{RRID}:pkg-a pkg-b"),
            "<ts>:alice:downgrade:pkg-a pkg-b".to_owned(),
        ]
    );
}
