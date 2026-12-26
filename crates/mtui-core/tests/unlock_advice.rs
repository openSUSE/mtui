//! The forced `unlock` a reply about one host asks for leaves the lock another
//! tester holds on a second host alone.

mod support;

use std::time::{SystemTime, UNIX_EPOCH};

use mtui_core::display::{ColorMode, CommandPromptDisplay};
use mtui_core::{Session, dispatch_line, register_all};
use mtui_hosts::{MockConnection, POOL_LOCK_PATH, TARGET_LOCK_PATH};
use support::{Buffer, FakeReport};

const RRID: &str = "SUSE:Maintenance:1:1";

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("after the epoch")
        .as_secs()
}

fn session_over(conns: &[MockConnection]) -> (Session, Buffer) {
    let out = Buffer::default();
    let display = CommandPromptDisplay::with_sink(Box::new(out.clone()), ColorMode::Never);
    let mut session = Session::with_display(mtui_config::Config::default(), false, display);
    session
        .templates
        .add(FakeReport::with_connections(RRID, conns).boxed());
    (session, out)
}

/// The forced unlock `reply` names, as a user would type it for `h1`.
fn advised_unlock(reply: &str) -> String {
    reply
        .match_indices("unlock -")
        .filter_map(|(at, _)| reply[at..].split(['`', '\n']).next())
        .find(|command| command.contains("--force"))
        .unwrap_or_else(|| panic!("no advice in {reply}"))
        .replace("<host>", "h1")
}

/// Runs `line`, then the unlock its reply asks for, which must clear `path` on
/// `h1` and keep the line of another tester on `h2`.
async fn the_advice_clears_only_h1(line: &str, h1: MockConnection, path: &str) {
    let registry = register_all();
    let theirs = format!("{}:alice:4242:mtui pool SUSE:Maintenance:9:9", now()).into_bytes();
    let h2 = MockConnection::new("h2").with_file(path, theirs.clone());
    let (mut session, out) = session_over(&[h1.clone(), h2.clone()]);

    let refused = dispatch_line(&registry, &mut session, line).await;
    let reply = match refused {
        Ok(_) => out.contents(),
        Err(e) => format!("{}{e}", out.contents()),
    };
    assert!(h1.file_contents(path).is_some(), "{line}: {reply}");
    let advised = advised_unlock(&reply);
    dispatch_line(&registry, &mut session, &advised)
        .await
        .unwrap_or_else(|e| panic!("`{advised}`: {e}"));

    assert_eq!(h1.file_contents(path), None, "`{advised}` left h1 locked");
    assert_eq!(
        h2.file_contents(path),
        Some(theirs),
        "`{advised}`, the advice of `{line}`, removed another tester's lock on h2"
    );
}

fn damaged(path: &str) -> MockConnection {
    MockConnection::new("h1")
        .with_file(path, Vec::new())
        .with_mtime(path, now() - 60)
}

#[tokio::test]
async fn the_unlock_asked_for_over_an_empty_lock_file_keeps_the_lock_of_another_host() {
    the_advice_clears_only_h1("lock -t h1", damaged(TARGET_LOCK_PATH), TARGET_LOCK_PATH).await;
}

#[tokio::test]
async fn the_unlock_asked_for_over_an_empty_claim_file_keeps_the_claim_of_another_host() {
    the_advice_clears_only_h1(
        "unlock --pool -t h1",
        damaged(POOL_LOCK_PATH),
        POOL_LOCK_PATH,
    )
    .await;
}

#[tokio::test]
async fn the_unlock_a_skipped_host_asks_for_keeps_the_lock_of_another_host() {
    the_advice_clears_only_h1("unlock -t h1", damaged(TARGET_LOCK_PATH), TARGET_LOCK_PATH).await;
}

#[tokio::test]
async fn the_unlock_asked_for_over_an_unwritten_lock_file_keeps_the_lock_of_another_host() {
    let h1 = MockConnection::new("h1")
        .with_exclusive_write_left_empty(TARGET_LOCK_PATH)
        .failing_first_sftp_removes(1);
    the_advice_clears_only_h1("lock -t h1", h1, TARGET_LOCK_PATH).await;
}
