//! Golden snapshot of the remote-lock wire format.
//!
//! The `/var/lock/mtui.lock` (and `/var/lock/mtui-pool.lock`) line layout is a
//! **cross-process contract**: other tools on the fleet parse the same layout,
//! including older mtui releases, so the exact bytes must not change. This test
//! freezes the
//! serialized form for both the operation lock (`TargetLock`) and the pool
//! claim lock (`PoolLock`), including the pool comment that carries the RRID.

use mtui_hosts::RemoteLock;
use mtui_hosts::target::locks::leased_comment;

#[test]
fn lockfile_wire_format_is_stable() {
    // Operation lock (/var/lock/mtui.lock): timestamp:user:pid, no comment.
    let op = RemoteLock {
        timestamp: "1700000000".into(),
        user: "alice".into(),
        pid: 4242,
        comment: String::new(),
    };

    // Exclusive operation lock: the same layout with a trailing comment.
    let op_exclusive = RemoteLock {
        timestamp: "1700000000".into(),
        user: "alice".into(),
        pid: 4242,
        comment: "update in progress".into(),
    };

    // Pool claim lock (/var/lock/mtui-pool.lock): the comment carries the RRID
    // as `mtui pool <RRID> [<owner>]`.
    let pool = RemoteLock {
        timestamp: "1700000000".into(),
        user: "alice".into(),
        pid: 4242,
        comment: "mtui pool SUSE:Maintenance:1:2 [alice]".into(),
    };

    // The same three lines leased: the lease rides as the comment's last token.
    let leased = |lock: &RemoteLock| RemoteLock {
        comment: leased_comment(&lock.comment, "k7f2ab"),
        ..lock.clone()
    };

    let rendered = format!(
        "operation:          {}\noperation exclusive: {}\npool claim:          {}\n\
         leased operation:          {}\nleased operation exclusive: {}\nleased pool claim:          {}\n",
        op.to_lockfile(),
        op_exclusive.to_lockfile(),
        pool.to_lockfile(),
        leased(&op).to_lockfile(),
        leased(&op_exclusive).to_lockfile(),
        leased(&pool).to_lockfile(),
    );

    insta::assert_snapshot!("lockfile_wire_format", rendered);
}

#[test]
fn lockfile_roundtrip_is_lossless() {
    // A pool line (comment with embedded colons) round-trips byte-for-byte,
    // proving the parser is the exact inverse of the serializer — the property
    // the shared-fleet contract depends on.
    let line = "1700000000:alice:4242:mtui pool SUSE:Maintenance:1:2 [alice]";
    let parsed = RemoteLock::from_lockfile(line).expect("parse");
    assert_eq!(parsed.comment, "mtui pool SUSE:Maintenance:1:2 [alice]");
    assert_eq!(parsed.to_lockfile(), line);
}

#[test]
fn leased_lines_roundtrip_and_strip_to_their_text() {
    for (line, text) in [
        ("1700000000:alice:4242:lease=k7f2ab", ""),
        (
            "1700000000:alice:4242:update in progress lease=k7f2ab",
            "update in progress",
        ),
        (
            "1700000000:alice:4242:mtui pool SUSE:Maintenance:1:2 [alice] lease=k7f2ab",
            "mtui pool SUSE:Maintenance:1:2 [alice]",
        ),
    ] {
        let parsed = RemoteLock::from_lockfile(line).expect("parse");
        assert_eq!(parsed.to_lockfile(), line);
        assert_eq!(parsed.lease_instance(), Some("k7f2ab"), "{line}");
        assert_eq!(parsed.comment_text(), text, "{line}");
    }
    let unleased = RemoteLock::from_lockfile("1700000000:alice:4242:lease=NOT-AN-ID").unwrap();
    assert_eq!(unleased.lease_instance(), None);
    assert_eq!(unleased.comment_text(), "lease=NOT-AN-ID");
}

/// What an older release reads from a leased line: its 3-way split keeps the
/// token inside the comment, and its pool RRID is still the third word.
#[test]
fn an_older_parser_reads_leased_lines_unchanged() {
    fn old_parse(line: &str) -> (String, String, u32, String) {
        let parts: Vec<&str> = line.trim().splitn(4, ':').collect();
        (
            parts[0].to_owned(),
            parts[1].to_owned(),
            parts[2].parse().unwrap(),
            parts.get(3).map_or(String::new(), |c| (*c).to_owned()),
        )
    }
    fn old_pool_rrid_of(comment: &str) -> String {
        let parts: Vec<&str> = comment.split_whitespace().collect();
        if parts.len() >= 3 && parts[0] == "mtui" && parts[1] == "pool" {
            parts[2].to_owned()
        } else {
            String::new()
        }
    }
    let op = old_parse("1700000000:alice:4242:lease=k7f2ab");
    assert_eq!(
        op,
        (
            "1700000000".to_owned(),
            "alice".to_owned(),
            4242,
            "lease=k7f2ab".to_owned()
        )
    );
    let pool = old_parse(&format!(
        "1700000000:alice:4242:{}",
        leased_comment("mtui pool SUSE:Maintenance:1:2 [alice]", "k7f2ab")
    ));
    assert_eq!(pool.1, "alice");
    assert_eq!(old_pool_rrid_of(&pool.3), "SUSE:Maintenance:1:2");
}
