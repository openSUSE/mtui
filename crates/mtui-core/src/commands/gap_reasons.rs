//! `report_check`'s live step: whether each `Not on host:` line's reason
//! still holds against the refhost inventory and the hosts' locks.

use std::collections::BTreeSet;

use mtui_datasources::Refhosts;
use mtui_types::report_document::ReportDocument;
use mtui_types::report_document::check::Finding;
use mtui_types::report_document::lint::{GapReason, StatedGap, same_host, stated_gaps};
use serde::Serialize;
use tokio_util::sync::CancellationToken;

use super::list_refhosts::{HostState, ProbeStop, Record, apply_process_claims, probe_locks};
use super::support::{
    Connector, ProbeConfig, arbiter_of, one_line, read_platform, resolve_inventory,
};
use crate::error::CommandError;
use crate::session::Session;

/// What the live step reads through, taken from the session before any
/// await: a `Session` is not `Sync`.
pub(super) struct Probe {
    config: mtui_config::Config,
    http: Option<mtui_datasources::HttpClient>,
    cancel: CancellationToken,
    connect: Connector,
    arbiter: &'static mtui_hosts::HostArbiter,
    owner: Option<mtui_hosts::Owner>,
}

impl Probe {
    pub(super) fn of(session: &Session, connect: Connector) -> Self {
        Self {
            config: session.config.clone(),
            http: session.http_client().ok(),
            cancel: session.cancel_token(),
            connect,
            arbiter: arbiter_of(session),
            owner: session.metadata().base().owner.clone(),
        }
    }
}

/// What the live step judged: the `--json` `gap_reasons` object.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(super) struct GapReasons {
    /// `Not on host:` lines in the fixed form.
    pub(super) stated: usize,
    /// Lines whose reason was judged, warned about or not.
    pub(super) checked: usize,
    /// Lines whose reason was not judged, and why.
    pub(super) not_checked: Vec<NotChecked>,
}

/// A stated gap whose reason was not judged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct NotChecked {
    /// `<product> <version> <arch>`, as the line writes it.
    pub(super) slot: String,
    pub(super) why: String,
}

impl GapReasons {
    fn skip(&mut self, gap: &StatedGap, why: impl Into<String>) {
        self.not_checked.push(NotChecked {
            slot: one_line(&gap.slot, None),
            why: one_line(&why.into(), None),
        });
    }

    /// The one `note:` line naming every reason not checked.
    pub(super) fn note(&self) -> Option<String> {
        if self.not_checked.is_empty() {
            return None;
        }
        let each: Vec<String> = self
            .not_checked
            .iter()
            .map(|n| format!("{}: {}", n.slot, n.why))
            .collect();
        Some(format!(
            "note: {} of {} Not on host reasons not checked: {}",
            self.not_checked.len(),
            self.stated,
            each.join("; ")
        ))
    }
}

const FREE_TEXT: &str =
    "not one of `no host`, `busy: <host> (<holder>)`, `locked: <host>`, `down: <host>`";

/// Judges every stated gap of `doc`: `no host` against the inventory, a named
/// host by probing the slot's inventory hosts without reaping. The inventory
/// is read only for a recognised reason, and no host is dialled for `no host`.
pub(super) async fn check_gaps(
    probe: &Probe,
    doc: &ReportDocument,
) -> Result<(Vec<Finding>, GapReasons), CommandError> {
    let (gaps, other): (Vec<StatedGap>, Vec<StatedGap>) = stated_gaps(doc)
        .into_iter()
        .partition(|g| g.reason != GapReason::Other);
    let mut reasons = GapReasons {
        stated: gaps.len() + other.len(),
        ..GapReasons::default()
    };
    let mut findings = Vec::new();
    for gap in &other {
        reasons.skip(gap, FREE_TEXT);
    }
    if gaps.is_empty() {
        return Ok((findings, reasons));
    }
    // An empty store would confirm every `no host`.
    let store = match resolve_inventory(&probe.config, probe.http.clone()).await {
        Ok(store) if store.hosts().is_empty() => Err("it holds no hosts".to_owned()),
        Ok(store) => Ok(store),
        Err(e) => Err(e.to_string()),
    };
    let store = match store {
        Ok(store) => store,
        Err(why) => {
            for gap in &gaps {
                reasons.skip(gap, format!("refhosts inventory unavailable: {why}"));
            }
            return Ok((findings, reasons));
        }
    };
    let mut probing = Vec::new();
    for gap in gaps {
        let hosts = match slot_hosts(doc, &store, &gap) {
            Ok(hosts) => hosts,
            Err(why) => {
                reasons.skip(&gap, why);
                continue;
            }
        };
        match gap.reason.host() {
            None => {
                reasons.checked += 1;
                if !hosts.is_empty() {
                    let now = format!("{} {} {}", hosts.join(", "), serve(&hosts), gap.slot);
                    findings.push(gap.finding(&now));
                }
            }
            Some(host) if !hosts.iter().any(|h| same_host(h, host)) => reasons.skip(
                &gap,
                format!("{host} is not an inventory host of the slot, so it was not probed"),
            ),
            Some(_) => probing.push((gap, hosts)),
        }
    }
    if probing.is_empty() {
        return Ok((findings, reasons));
    }
    let names: BTreeSet<&String> = probing.iter().flat_map(|(_, hosts)| hosts).collect();
    let mut rows: Vec<Record> = names.into_iter().map(|name| row(name)).collect();
    let config = ProbeConfig::new(&probe.config);
    if let Some(cut) = probe_locks(&config, &mut rows, probe.connect, &probe.cancel).await
        && cut.stop == ProbeStop::Cancelled
    {
        return Err(CommandError::Cancelled(format!(
            "report_check stopped probing {} of {} hosts named by Not on host lines; nothing \
             was reported",
            cut.unresolved, cut.probed
        )));
    }
    // This report's own in-process claim does not make a host busy; a claim file on
    // the host still does.
    let own = probe.owner.as_ref();
    apply_process_claims(
        &mut rows,
        probe.arbiter,
        own,
        own,
        &probe.config.session_user,
    );
    // Only another host answering tells an unreachable host from a failure on this side.
    let answered = rows.iter().any(|r| {
        matches!(
            r.state(),
            HostState::Free | HostState::Pool | HostState::Locked | HostState::LockedPool
        )
    });
    let state = |name: &str| {
        rows.iter()
            .find(|r| same_host(&r.name, name))
            .map_or(HostState::Unknown, Record::state)
    };
    for (gap, hosts) in probing {
        let host = gap.reason.host().expect("only a named host is probed");
        let free: Vec<String> = hosts
            .into_iter()
            .filter(|h| !same_host(h, host) && state(h) == HostState::Free)
            .collect();
        let sibling = (!free.is_empty()).then(|| {
            let is = if free.len() == 1 { "is" } else { "are" };
            format!(
                "{} {} {} and {is} free",
                free.join(", "),
                serve(&free),
                gap.slot
            )
        });
        match (
            named(
                &gap.reason,
                host,
                state(host),
                answered,
                probe.config.probe_timeout,
            ),
            sibling,
        ) {
            (Named::Fails(why), sibling) => {
                reasons.checked += 1;
                let now = sibling.map_or_else(|| why.clone(), |s| format!("{why}; {s}"));
                findings.push(gap.finding(&now));
            }
            (_, Some(sibling)) => {
                reasons.checked += 1;
                findings.push(gap.finding(&sibling));
            }
            (Named::Holds, None) => reasons.checked += 1,
            (Named::Unknown(why), None) => reasons.skip(&gap, why),
        }
    }
    Ok((findings, reasons))
}

/// What the probe says of the host a reason names.
enum Named {
    Holds,
    Fails(String),
    Unknown(String),
}

/// `locked` holds only on an operation lock, `busy` on a lock or a pool
/// claim, `down` while the host does not answer and another probed host
/// (`answered`) does.
fn named(reason: &GapReason, host: &str, state: HostState, answered: bool, timeout: u64) -> Named {
    let down = matches!(reason, GapReason::Down { .. });
    match state {
        HostState::Unreachable if down && answered => Named::Holds,
        HostState::Unreachable if down => Named::Unknown(format!(
            "{host} did not answer the probe, and no other probed host did either"
        )),
        HostState::Unreachable => Named::Unknown(format!("{host} did not answer the probe")),
        HostState::Unknown | HostState::Unprobed => Named::Unknown(format!(
            "{host} did not answer within [connection] probe_timeout ({timeout}s)"
        )),
        _ if down => Named::Fails(format!("{host} answers")),
        HostState::Free => Named::Fails(format!("{host} is free")),
        HostState::Pool if matches!(reason, GapReason::Locked { .. }) => {
            Named::Fails(format!("{host} holds a pool claim but no operation lock"))
        }
        HostState::Pool | HostState::Locked | HostState::LockedPool => Named::Holds,
    }
}

fn serve(hosts: &[String]) -> &'static str {
    if hosts.len() == 1 { "serves" } else { "serve" }
}

/// The inventory hosts of `gap`'s slot, through the query its
/// `install.test_platforms` entry reads as, the one `add_host` runs.
fn slot_hosts(
    doc: &ReportDocument,
    store: &Refhosts,
    gap: &StatedGap,
) -> Result<Vec<String>, String> {
    let platforms = &doc.install.test_platforms;
    let lines = mtui_testreport::testplatform_lines(platforms);
    let declaring: Vec<_> = platforms
        .iter()
        .zip(&lines)
        .filter(|(p, _)| gap.on_platform(p))
        .collect();
    let [(platform, line)] = declaring[..] else {
        return Err(if declaring.is_empty() {
            "no entry of install.test_platforms declares the slot".to_owned()
        } else {
            format!(
                "{} entries of install.test_platforms declare the slot",
                declaring.len()
            )
        });
    };
    let attr = read_platform(platform, line)
        .and_then(|attrs| attrs.into_iter().find(|a| a.arch() == gap.arch()))
        .ok_or_else(|| {
            "its install.test_platforms entry does not read as an inventory query".to_owned()
        })?;
    let mut hosts = store.search(std::slice::from_ref(&attr));
    hosts.sort();
    hosts.dedup();
    Ok(hosts)
}

/// A row for [`probe_locks`] to fill.
fn row(name: &str) -> Record {
    Record {
        name: name.to_owned(),
        arch: String::new(),
        product: String::new(),
        version: String::new(),
        addons: Vec::new(),
        slot: None,
        lock: None,
        pool: None,
        lock_holder: None,
        pool_holder: None,
    }
}

#[cfg(test)]
mod tests {
    use mtui_hosts::{MockConnection, POOL_LOCK_PATH, TARGET_LOCK_PATH, Target};
    use mtui_types::enums::TargetState;
    use mtui_types::report_document::check::FindingCode;
    use mtui_types::report_document::{PlatformRef, TestPlatform};

    use super::*;
    use crate::commands::testkit::session_with_hosts;

    const RRID: &str = "SUSE:Maintenance:99999:999999";

    /// The fixture's `sles` 15.5 slots, on the three architectures the
    /// shared `refhosts.yml` serves.
    fn doc(lines: &[&str]) -> ReportDocument {
        let mut d: ReportDocument = mtui_types::fixtures::MAINTENANCE_OBS.parse().unwrap();
        d.install.test_platforms = vec![TestPlatform {
            base: PlatformRef {
                class: "sles".to_owned(),
                major: "15".to_owned(),
                minor: "5".to_owned(),
            },
            addon: None,
            archs: ["x86_64", "aarch64", "ppc64le"].map(str::to_owned).to_vec(),
        }];
        d.comment = mtui_types::report_document::Req(Some(lines.join("\n")));
        d
    }

    fn gap(arch: &str, why: &str) -> String {
        format!("Not on host: SLES 15-SP5 {arch} — {why}; cover: none")
    }

    /// A session reading `yaml` as its inventory; `None` leaves the file absent.
    fn session(yaml: Option<&str>) -> (Session, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let (mut s, _buf) = session_with_hosts(RRID, &[], "ok");
        let path = dir.path().join("refhosts.yml");
        if let Some(yaml) = yaml {
            std::fs::write(&path, yaml).unwrap();
        }
        s.config.refhosts_resolvers = "path".to_owned();
        s.config.refhosts_path = path;
        (s, dir)
    }

    async fn judge(
        yaml: Option<&str>,
        lines: &[&str],
        connect: Connector,
    ) -> (Vec<Finding>, GapReasons) {
        let (s, _dir) = session(yaml);
        check_gaps(&Probe::of(&s, connect), &doc(lines))
            .await
            .unwrap()
    }

    const FLEET: &str = mtui_types::fixtures::REFHOSTS_YML;

    fn target(config: &mtui_config::Config, name: &str, conn: MockConnection) -> Target {
        Target::with_connection_and_config(config, name, TargetState::Enabled, Box::new(conn))
    }

    /// Every host [`never`] was asked to dial, by any test.
    static DIALLED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

    /// Records the dial: a panic in a probe task is swallowed with the task.
    fn never(config: &mtui_config::Config, name: &str) -> Target {
        DIALLED.lock().unwrap().push(name.to_owned());
        free(config, name)
    }

    /// [`judge`] where nothing may be dialled.
    async fn judge_offline(yaml: Option<&str>, lines: &[&str]) -> (Vec<Finding>, GapReasons) {
        let judged = judge(yaml, lines, never).await;
        assert_eq!(*DIALLED.lock().unwrap(), Vec::<String>::new());
        judged
    }

    fn free(config: &mtui_config::Config, name: &str) -> Target {
        target(config, name, MockConnection::new(name))
    }

    fn op_locked(config: &mtui_config::Config, name: &str) -> Target {
        let conn = MockConnection::new(name)
            .with_file(TARGET_LOCK_PATH, b"1700000000:alice:42:x".to_vec());
        target(config, name, conn)
    }

    fn claimed(config: &mtui_config::Config, name: &str) -> Target {
        let conn = MockConnection::new(name).with_file(
            POOL_LOCK_PATH,
            b"1700000000:bob:99:mtui pool SUSE:Maintenance:9:9 [bob]".to_vec(),
        );
        target(config, name, conn)
    }

    fn unreadable(config: &mtui_config::Config, name: &str) -> Target {
        target(
            config,
            name,
            MockConnection::new(name).with_open_error(TARGET_LOCK_PATH),
        )
    }

    /// `host-nbg-x86` locked, every other host free.
    fn nbg_locked(config: &mtui_config::Config, name: &str) -> Target {
        if name == "host-nbg-x86" {
            op_locked(config, name)
        } else {
            free(config, name)
        }
    }

    /// `host-nbg-x86` unreadable, every other host locked.
    fn nbg_unreadable(config: &mtui_config::Config, name: &str) -> Target {
        if name == "host-nbg-x86" {
            unreadable(config, name)
        } else {
            op_locked(config, name)
        }
    }

    /// `with_sftp_read_delay` delays batched reads only, not the lock read,
    /// so the hang is on opening the SFTP session.
    fn hanging(config: &mtui_config::Config, name: &str) -> Target {
        let conn = MockConnection::new(name)
            .with_sftp_session_delay(std::time::Duration::from_secs(86_400));
        target(config, name, conn)
    }

    fn messages(found: &[Finding]) -> Vec<&str> {
        assert!(
            found.iter().all(|f| f.code == FindingCode::NotOnHostReason),
            "{found:?}"
        );
        found.iter().map(|f| f.message.as_str()).collect()
    }

    fn not_checked(slot: &str, why: &str) -> NotChecked {
        NotChecked {
            slot: slot.to_owned(),
            why: why.to_owned(),
        }
    }

    fn tally(stated: usize, checked: usize, not_checked: Vec<NotChecked>) -> GapReasons {
        GapReasons {
            stated,
            checked,
            not_checked,
        }
    }

    /// Mutations caught: no finding for a served slot, or dialling a host to
    /// judge `no host`.
    #[tokio::test]
    async fn no_host_warns_naming_the_host_the_inventory_has() {
        let line = gap("aarch64", "no host");
        let (found, reasons) = judge_offline(Some(FLEET), &[&line]).await;
        assert_eq!(
            messages(&found),
            [format!(
                "`no host` does not hold now: host-default-aarch64 serves SLES 15-SP5 aarch64: \
                 {line}"
            )]
        );
        assert_eq!(found[0].pointer, "/comment");
        assert_eq!(reasons, tally(1, 1, Vec::new()));
    }

    /// Mutation caught: matching the slot's hosts on the version alone.
    #[tokio::test]
    async fn no_host_holds_when_only_another_arch_is_served() {
        let x86_only: String = FLEET
            .split("  - name: ")
            .filter(|row| !row.contains("aarch64") && !row.contains("ppc64le"))
            .collect::<Vec<_>>()
            .join("  - name: ");
        assert!(x86_only.contains("host-nbg-x86"), "{x86_only}");
        let (found, reasons) = judge_offline(Some(&x86_only), &[&gap("aarch64", "no host")]).await;
        assert_eq!(messages(&found), Vec::<&str>::new());
        assert_eq!(reasons, tally(1, 1, Vec::new()));
    }

    /// Mutations caught: `busy` judged on the operation lock alone, or not
    /// judged at all.
    #[tokio::test]
    async fn busy_holds_on_a_lock_or_a_claim() {
        let line = gap("aarch64", "busy: host-default-aarch64 (alice)");
        let (found, reasons) = judge(Some(FLEET), &[&line], free).await;
        assert_eq!(
            messages(&found),
            [format!(
                "`busy: host-default-aarch64 (alice)` does not hold now: host-default-aarch64 \
                 is free: {line}"
            )]
        );
        assert_eq!(reasons, tally(1, 1, Vec::new()));
        for connect in [op_locked as Connector, claimed] {
            let (found, reasons) = judge(Some(FLEET), &[&line], connect).await;
            assert_eq!(messages(&found), Vec::<&str>::new());
            assert_eq!(reasons, tally(1, 1, Vec::new()));
        }
    }

    /// `add_host` would refuse the host, so its lock files do not make it free;
    /// one that this report holds itself is no reason not to test on it.
    #[tokio::test]
    async fn busy_holds_on_a_host_another_template_of_this_process_holds() {
        let line = gap("aarch64", "busy: host-default-aarch64 (alice)");
        let own = ("reg".to_owned(), RRID.to_owned());
        let here = ("reg".to_owned(), "SUSE:Maintenance:2:2".to_owned());
        let elsewhere = ("theirs".to_owned(), RRID.to_owned());
        for (holder, holds) in [(&here, true), (&elsewhere, true), (&own, false)] {
            let (mut s, _dir) = session(Some(FLEET));
            let arbiter: &'static mtui_hosts::HostArbiter =
                Box::leak(Box::new(mtui_hosts::HostArbiter::new()));
            let base = s.metadata_mut().base_mut();
            base.arbiter = Some(arbiter);
            base.owner = Some(own.clone());
            assert!(arbiter.try_acquire("host-default-aarch64", holder));

            let (found, reasons) = check_gaps(&Probe::of(&s, free), &doc(&[&line]))
                .await
                .unwrap();
            assert_eq!(messages(&found).is_empty(), holds, "{holder:?}: {found:?}");
            assert_eq!(reasons, tally(1, 1, Vec::new()));
        }
    }

    /// Mutation caught: a pool claim counted as an operation lock.
    #[tokio::test]
    async fn locked_holds_on_an_operation_lock_only() {
        let line = gap("aarch64", "locked: host-default-aarch64");
        let (found, _) = judge(Some(FLEET), &[&line], op_locked).await;
        assert_eq!(messages(&found), Vec::<&str>::new());
        let (found, _) = judge(Some(FLEET), &[&line], claimed).await;
        assert_eq!(
            messages(&found),
            [format!(
                "`locked: host-default-aarch64` does not hold now: host-default-aarch64 holds \
                 a pool claim but no operation lock: {line}"
            )]
        );
        let (found, _) = judge(Some(FLEET), &[&line], free).await;
        assert_eq!(found.len(), 1);
    }

    /// Mutation caught: a held named host clearing the slot while another of
    /// its hosts is free.
    #[tokio::test]
    async fn a_free_sibling_contradicts_a_held_host() {
        let line = gap("x86_64", "locked: host-nbg-x86");
        let (found, reasons) = judge(Some(FLEET), &[&line], nbg_locked).await;
        assert_eq!(
            messages(&found),
            [format!(
                "`locked: host-nbg-x86` does not hold now: host-default-x86 serves SLES 15-SP5 \
                 x86_64 and is free: {line}"
            )]
        );
        assert_eq!(reasons, tally(1, 1, Vec::new()));
        let (found, _) = judge(Some(FLEET), &[&line], op_locked).await;
        assert_eq!(messages(&found), Vec::<&str>::new());
    }

    /// Mutation caught: `down` judged like `busy`.
    #[tokio::test]
    async fn down_holds_while_the_host_does_not_answer_and_another_does() {
        let line = gap("x86_64", "down: host-nbg-x86");
        let (found, reasons) = judge(Some(FLEET), &[&line], nbg_unreadable).await;
        assert_eq!(messages(&found), Vec::<&str>::new());
        assert_eq!(reasons, tally(1, 1, Vec::new()));
        let (found, _) = judge(Some(FLEET), &[&line], op_locked).await;
        assert_eq!(
            messages(&found),
            [format!(
                "`down: host-nbg-x86` does not hold now: host-nbg-x86 answers: {line}"
            )]
        );
    }

    /// No host answering may be this side's failure, such as no VPN.
    /// Mutation caught: `down` holding on the named host's failure alone.
    #[tokio::test]
    async fn down_is_not_checked_when_no_probed_host_answers() {
        let lines = [
            gap("aarch64", "down: host-default-aarch64"),
            gap("x86_64", "down: host-nbg-x86"),
        ];
        let (found, reasons) = judge(Some(FLEET), &[&lines[0], &lines[1]], unreadable).await;
        assert_eq!(messages(&found), Vec::<&str>::new());
        assert_eq!(
            reasons,
            tally(
                2,
                0,
                vec![
                    not_checked(
                        "SLES 15-SP5 aarch64",
                        "host-default-aarch64 did not answer the probe, and no other probed \
                         host did either"
                    ),
                    not_checked(
                        "SLES 15-SP5 x86_64",
                        "host-nbg-x86 did not answer the probe, and no other probed host did \
                         either"
                    ),
                ]
            )
        );
    }

    /// The inventory may list a host by its FQDN while the line names it
    /// short. Mutations caught: comparing names exactly when matching the
    /// named host to the slot, reading its probe row, or excluding it from
    /// the free siblings.
    #[tokio::test]
    async fn a_short_name_is_the_inventory_hosts_fqdn() {
        let fqdn = FLEET.replace("host-default-aarch64", "host-default-aarch64.suse.de");
        let line = gap("aarch64", "busy: host-default-aarch64 (alice)");
        let (found, reasons) = judge(Some(&fqdn), &[&line], free).await;
        assert_eq!(
            messages(&found),
            [format!(
                "`busy: host-default-aarch64 (alice)` does not hold now: host-default-aarch64 \
                 is free: {line}"
            )]
        );
        assert_eq!(reasons, tally(1, 1, Vec::new()));
    }

    /// Mutations caught: comparing names case-sensitively at any of the
    /// three places [`a_short_name_is_the_inventory_hosts_fqdn`] names.
    #[tokio::test]
    async fn a_host_name_is_compared_ignoring_case() {
        let line = gap("aarch64", "busy: HOST-default-aarch64 (alice)");
        let (found, reasons) = judge(Some(FLEET), &[&line], free).await;
        assert_eq!(
            messages(&found),
            [format!(
                "`busy: HOST-default-aarch64 (alice)` does not hold now: HOST-default-aarch64 \
                 is free: {line}"
            )]
        );
        assert_eq!(reasons, tally(1, 1, Vec::new()));
    }

    /// Mutation caught: matching the slot on version and arch alone, which
    /// names the `sles` hosts as serving SLED.
    #[tokio::test]
    async fn a_slot_of_another_product_is_not_checked() {
        let line = "Not on host: SLED 15-SP5 aarch64 — no host; cover: none";
        let (found, reasons) = judge_offline(Some(FLEET), &[line]).await;
        assert_eq!(found, []);
        assert_eq!(
            reasons,
            tally(
                1,
                0,
                vec![not_checked(
                    "SLED 15-SP5 aarch64",
                    "no entry of install.test_platforms declares the slot"
                )]
            )
        );
    }

    /// Mutation caught: judging the slot against the first of two entries.
    #[tokio::test]
    async fn a_slot_two_entries_declare_is_not_checked() {
        let (s, _dir) = session(Some(FLEET));
        let mut d = doc(&[&gap("aarch64", "no host")]);
        let mut second = d.install.test_platforms[0].clone();
        second.base.class = "SLES".to_owned();
        second.archs = vec!["aarch64".to_owned()];
        d.install.test_platforms.push(second);
        let (found, reasons) = check_gaps(&Probe::of(&s, never), &d).await.unwrap();
        assert_eq!(found, []);
        assert_eq!(
            reasons,
            tally(
                1,
                0,
                vec![not_checked(
                    "SLES 15-SP5 aarch64",
                    "2 entries of install.test_platforms declare the slot"
                )]
            )
        );
    }

    /// An unreachable named host is not a free one. Mutation caught: judging
    /// it as holding, or as free.
    #[tokio::test]
    async fn an_unreachable_busy_host_is_not_checked() {
        let line = gap("x86_64", "busy: host-nbg-x86 (alice)");
        let (found, reasons) = judge(Some(FLEET), &[&line], nbg_unreadable).await;
        assert_eq!(messages(&found), Vec::<&str>::new());
        assert_eq!(
            reasons,
            tally(
                1,
                0,
                vec![not_checked(
                    "SLES 15-SP5 x86_64",
                    "host-nbg-x86 did not answer the probe"
                )]
            )
        );
    }

    /// Mutation caught: probing a host the report names but the inventory
    /// does not list for the slot.
    #[tokio::test]
    async fn a_host_outside_the_slot_is_never_dialled() {
        let (found, reasons) = judge_offline(
            Some(FLEET),
            &[&gap("aarch64", "busy: host-nbg-x86 (alice)")],
        )
        .await;
        assert_eq!(messages(&found), Vec::<&str>::new());
        assert_eq!(
            reasons,
            tally(
                1,
                0,
                vec![not_checked(
                    "SLES 15-SP5 aarch64",
                    "host-nbg-x86 is not an inventory host of the slot, so it was not probed"
                )]
            )
        );
    }

    /// Mutations caught: free text read as fine, an unreadable or empty
    /// inventory confirming `no host`, or reading the inventory with nothing
    /// to judge.
    #[tokio::test]
    async fn what_cannot_be_judged_is_listed_not_checked() {
        let free_text = gap("ppc64le", "free but no slot is waited for");
        let why = "not one of `no host`, `busy: <host> (<holder>)`, `locked: <host>`, \
                   `down: <host>`";
        // No inventory file: only a recognised reason reads it.
        let (found, reasons) = judge_offline(None, &[&free_text]).await;
        assert_eq!(found, []);
        assert_eq!(
            reasons,
            tally(1, 0, vec![not_checked("SLES 15-SP5 ppc64le", why)])
        );

        let no_host = gap("aarch64", "no host");
        let (found, reasons) = judge_offline(None, &[&no_host]).await;
        assert_eq!(found, []);
        assert_eq!(reasons.checked, 0);
        assert_eq!(reasons.not_checked.len(), 1, "{reasons:?}");
        assert!(
            reasons.not_checked[0]
                .why
                .starts_with("refhosts inventory unavailable: "),
            "{reasons:?}"
        );

        let (found, reasons) = judge_offline(Some(""), &[&no_host]).await;
        assert_eq!(found, []);
        assert_eq!(
            reasons,
            tally(
                1,
                0,
                vec![not_checked(
                    "SLES 15-SP5 aarch64",
                    "refhosts inventory unavailable: it holds no hosts"
                )]
            )
        );
    }

    /// Mutation caught: judging a slot no test platform declares.
    #[tokio::test]
    async fn a_slot_outside_the_test_platforms_is_not_checked() {
        let (found, reasons) = judge_offline(Some(FLEET), &[&gap("s390x", "no host")]).await;
        assert_eq!(found, []);
        assert_eq!(
            reasons,
            tally(
                1,
                0,
                vec![not_checked(
                    "SLES 15-SP5 s390x",
                    "no entry of install.test_platforms declares the slot"
                )]
            )
        );
    }

    /// A host still unread at `[connection] probe_timeout` is not checked.
    #[tokio::test(start_paused = true)]
    async fn a_host_unread_at_the_deadline_is_not_checked() {
        let (mut s, _dir) = session(Some(FLEET));
        s.config.probe_timeout = 5;
        let start = tokio::time::Instant::now();
        let (found, reasons) = check_gaps(
            &Probe::of(&s, hanging),
            &doc(&[&gap("aarch64", "down: host-default-aarch64")]),
        )
        .await
        .unwrap();
        assert_eq!(start.elapsed(), std::time::Duration::from_secs(5));
        assert_eq!(found, []);
        assert_eq!(
            reasons,
            tally(
                1,
                0,
                vec![not_checked(
                    "SLES 15-SP5 aarch64",
                    "host-default-aarch64 did not answer within [connection] probe_timeout (5s)"
                )]
            )
        );
    }

    /// Mutation caught: a cancelled probe reported as a deadline cut.
    #[tokio::test(start_paused = true)]
    async fn a_cancel_mid_probe_is_cancelled() {
        let (s, _dir) = session(Some(FLEET));
        let cancel = s.cancel_token();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            cancel.cancel();
        });
        let err = check_gaps(
            &Probe::of(&s, hanging),
            &doc(&[&gap("aarch64", "down: host-default-aarch64")]),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&err, CommandError::Cancelled(m)
                if m == "report_check stopped probing 1 of 1 hosts named by Not on host \
                         lines; nothing was reported"),
            "{err:?}"
        );
    }

    /// The slot is the tester's text. Mutation caught: listing it raw.
    #[tokio::test]
    async fn a_slot_not_checked_is_listed_without_controls() {
        let line = "Not on host: SL\u{1b}[31mES 15-SP5 aarch64 — later; cover: none";
        let (_, reasons) = judge_offline(None, &[line]).await;
        assert_eq!(reasons.not_checked.len(), 1, "{reasons:?}");
        assert!(
            !reasons.not_checked[0].slot.contains('\u{1b}'),
            "{reasons:?}"
        );
    }

    #[test]
    fn the_note_names_each_reason_not_checked() {
        assert_eq!(tally(2, 2, Vec::new()).note(), None);
        let reasons = tally(
            3,
            1,
            vec![
                not_checked("SLES 15-SP5 aarch64", "a"),
                not_checked("SLES 15-SP5 s390x", "b"),
            ],
        );
        assert_eq!(
            reasons.note().as_deref(),
            Some(
                "note: 2 of 3 Not on host reasons not checked: SLES 15-SP5 aarch64: a; \
                 SLES 15-SP5 s390x: b"
            )
        );
    }
}
