//! The host-system parser: probes a target over SFTP and builds a [`System`].
//!
//! Every SFTP
//! read is issued through a **single** batched [`SftpSession`] opened once via
//! [`Connection::sftp_session`] — a host with many product files pays the SFTP
//! channel+subsystem handshake once, not per probe. The
//! `sftp_session_count == 1` invariant
//! is pinned by the `parse_system_opens_single_sftp_session` oracle.
//!
//! The branch logic — SUSE detection via `/etc/products.d`, the non-SUSE
//! `/etc/os-release` → RHEL-6 fallback chain, baseproduct symlink
//! normalization, dangling/missing-base degradation, the addon loop, the
//! SLES_SAP 12/16 repo workarounds, and the two-location transactional probe.

use std::collections::BTreeSet;
use std::path::Path;

use futures::{StreamExt, stream};
use mtui_types::sanitize::{QUOTE_LIMIT, one_line};
use mtui_types::system::{System, SystemProduct};
use tracing::warn;

use super::product;
use crate::connection::{Connection, SftpSession};
use crate::error::{HostError, Result};

const PRODUCTS_DIR: &str = "/etc/products.d";
const BASEPRODUCT_LINK: &str = "/etc/products.d/baseproduct";
const OS_RELEASE: &str = "/etc/os-release";
const TRANSACTIONAL_CONFS: [&str; 2] = [
    "/usr/etc/transactional-update.conf",
    "/etc/transactional-update.conf",
];
/// The mount table of the SFTP server process. It shows the host's `/` when
/// the server runs in the host's mount namespace, as a stock `sftp-server`
/// does; under a `ChrootDirectory` or another namespace it may not, and the
/// parse then falls back as described in [`parse_system`].
const MOUNTS: &str = "/proc/self/mounts";
/// Product files read at once; a host carries a handful, so this only bounds a
/// pathological `/etc/products.d`.
const MAX_CONCURRENT_READS: usize = 16;

/// Whether a host is transactional (a read-only root managed by
/// `transactional-update`), as [`parse_system`] could establish it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Transactional {
    /// A read-write root, or no `transactional-update.conf`.
    #[default]
    No,
    /// `transactional-update.conf` and a read-only `/`.
    Yes,
    /// `transactional-update.conf`, but the mount table gave no answer for
    /// `/`, so the root mode is unknown.
    Assumed,
}

impl Transactional {
    /// `true` unless the host is known to be [`No`](Self::No).
    #[must_use]
    pub const fn is_transactional(self) -> bool {
        !matches!(self, Self::No)
    }
}

impl From<bool> for Transactional {
    fn from(transactional: bool) -> Self {
        if transactional { Self::Yes } else { Self::No }
    }
}

/// Parses the system information of a target host over SFTP.
///
/// Returns the [`System`] (base product + addons, with `dangling_base` set when
/// `baseproduct` is missing, dangling or not a symlink) and whether the host is
/// a transactional (read-only-root) system.
///
/// # Errors
/// Propagates an unexpected SFTP error (anything other than a `baseproduct`
/// that is not a symlink, or the "not found" status that drives the
/// SUSE/non-SUSE/dangling branches) or a product-file XML parse error.
pub async fn parse_system(conn: &mut dyn Connection) -> Result<(System, Transactional)> {
    // Read every probe through one batched SFTP session: the
    // channel+subsystem handshake is paid once for the
    // whole parse instead of per file. `hostname` is captured before the
    // borrow so error/warn context survives while `sftp` holds `&mut conn`.
    let hostname = conn.hostname().to_owned();
    let sftp = conn.sftp_session().await?;

    // Step 1: list /etc/products.d to decide SUSE vs non-SUSE.
    let (suse, files) = match sftp.listdir(Path::new(PRODUCTS_DIR)).await {
        Ok(entries) => {
            let prod_files: Vec<String> = entries
                .into_iter()
                .filter(|x| x != "qa.prod" && x.ends_with(".prod"))
                .collect();
            (true, prod_files)
        }
        Err(HostError::SftpNotFound { .. }) => (false, Vec::new()),
        Err(e) => return Err(at(&hostname, PRODUCTS_DIR, e)),
    };

    // Step 2: non-SUSE hosts fall back to /etc/os-release, then to RHEL 6.
    if !suse {
        return parse_non_suse(sftp.as_ref(), &hostname)
            .await
            .map(|(system, transactional)| (system, transactional.into()));
    }

    // Steps 3-4 (the baseproduct link, then the product files) and step 5 (the
    // transactional probes) do not depend on one another, so they run
    // together; a product error outranks a probe error.
    let (products, transactional) = futures::join!(
        read_products(sftp.as_ref(), &hostname, files),
        probe_transactional(sftp.as_ref(), &hostname),
    );
    let (base, mut addons, dangling_base) = products?;
    let transactional = transactional?;

    // SLES4SAP on sle12 also carries SLES + sle-ha repos.
    if base.name == "SLES_SAP" && base.version.starts_with("12") {
        addons.insert(SystemProduct::new("SLES", &base.version, &base.arch));
        addons.insert(SystemProduct::new("sle-ha", &base.version, &base.arch));
    }
    // SLES_SAP 16.0x product/repository mismatch workaround.
    if base.name == "SLES_SAP" && base.version.starts_with("16") {
        addons.insert(SystemProduct::new("sle-ha", &base.version, &base.arch));
    }

    Ok((System::new(base, addons, dangling_base), transactional))
}

/// Names the host and the file in an error that carries only a reason.
fn at(hostname: &str, path: &str, e: HostError) -> HostError {
    match e {
        HostError::Sftp { reason, .. } => HostError::Sftp {
            host: hostname.to_owned(),
            reason: format!("{}: {reason}", one_line(path, Some(QUOTE_LIMIT))),
        },
        e => e,
    }
}

/// Resolves the base product through the `baseproduct` symlink, then reads it
/// and every remaining product file at once.
///
/// Every read completes even when one fails: dropping an in-flight `open`
/// would leak a server-side handle on the long-lived SFTP subsystem. The
/// results are then folded in order — base first, then the addons in listing
/// order — so the reported error does not depend on which read finished first.
async fn read_products(
    sftp: &dyn SftpSession,
    hostname: &str,
    mut files: Vec<String>,
) -> Result<(SystemProduct, BTreeSet<SystemProduct>, bool)> {
    let basefile = resolve_basefile(sftp, hostname).await?;
    if let Some(name) = &basefile {
        files.retain(|f| f != name);
    }

    let paths: Vec<String> = basefile
        .iter()
        .chain(&files)
        .map(|f| format!("{PRODUCTS_DIR}/{f}"))
        .collect();
    let mut reads = stream::iter(paths)
        .map(|path| async move {
            let read = sftp.open(Path::new(&path)).await;
            read.and_then(|bytes| product::parse_product(&bytes))
                .map_err(|e| at(hostname, &path, e))
        })
        .buffered(MAX_CONCURRENT_READS)
        .collect::<Vec<_>>()
        .await
        .into_iter();

    let mut dangling_base = false;
    let base = match &basefile {
        None => {
            warn!(
                host = %hostname,
                "{PRODUCTS_DIR}/baseproduct is missing or not a symlink"
            );
            dangling_base = true;
            SystemProduct::new("unknown", "", "")
        }
        Some(basefile) => match reads.next().expect("one read per path") {
            Ok((name, version, arch)) => SystemProduct::new(name, version, arch),
            Err(HostError::SftpNotFound { .. }) => {
                // Dangling symlink: the target product file is gone. Warn
                // and fall back to a best-effort base from the link name.
                warn!(
                    host = %hostname,
                    "{BASEPRODUCT_LINK} -> {} is a dangling symlink \
                     (target product file missing)",
                    one_line(basefile, Some(QUOTE_LIMIT))
                );
                dangling_base = true;
                let stem = basefile.strip_suffix(".prod").unwrap_or(basefile);
                SystemProduct::new(stem, "", "")
            }
            Err(e) => return Err(e),
        },
    };

    let mut addons: BTreeSet<SystemProduct> = BTreeSet::new();
    for read in reads {
        let (name, version, arch) = read?;
        addons.insert(SystemProduct::new(name, version, arch));
    }
    Ok((base, addons, dangling_base))
}

/// Whether the host is transactional. `transactional-update.conf` may live in
/// `/usr/etc` (newer) or `/etc` (older); both are probed so the older layout is
/// not misdetected.
async fn probe_transactional(sftp: &dyn SftpSession, hostname: &str) -> Result<Transactional> {
    let mut has_conf = false;
    for conf in TRANSACTIONAL_CONFS {
        match sftp.open(Path::new(conf)).await {
            Ok(_) => {
                has_conf = true;
                break;
            }
            Err(HostError::SftpNotFound { .. }) => continue,
            Err(e) => return Err(at(hostname, conf, e)),
        }
    }

    // The config file alone is not enough: a read-write host can carry it too
    // (#686). Only a read-only `/` makes the host transactional.
    //
    // When the mount table gives no answer (the file is missing, or it has no
    // `/` entry), the host is `Assumed`: which commands that buys is the
    // workflow tables' call, made per product (`Target::workflow_key`).
    // Any other error reading it is propagated, like the config probes above,
    // so a transport or permission failure is not taken for either answer.
    let transactional = if !has_conf {
        Transactional::No
    } else {
        match sftp.open(Path::new(MOUNTS)).await {
            Ok(bytes) => match root_is_read_only(&bytes) {
                Some(read_only) => read_only.into(),
                None => {
                    warn!(host = %hostname, "no / entry in {MOUNTS}; root mode unknown");
                    Transactional::Assumed
                }
            },
            Err(HostError::SftpNotFound { .. }) => {
                warn!(host = %hostname, "{MOUNTS} not found; root mode unknown");
                Transactional::Assumed
            }
            Err(e) => return Err(at(hostname, MOUNTS, e)),
        }
    };
    match transactional {
        Transactional::Yes => tracing::info!(host = %hostname, "host is a transactional system"),
        Transactional::No if has_conf => tracing::info!(
            host = %hostname,
            "host has transactional-update.conf but a read-write root; not transactional"
        ),
        _ => {}
    }
    Ok(transactional)
}

/// Whether `/` is mounted read-only according to a mount table in the format
/// of `/proc/self/mounts`, or `None` when the table has no `/` entry.
///
/// The last `/` entry wins, as it is the one mounted on top. The options field
/// is matched by whole option, so `errors=remount-ro` does not count as `ro`.
fn root_is_read_only(mounts: &[u8]) -> Option<bool> {
    String::from_utf8_lossy(mounts)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let (_device, mountpoint, _fstype, options) = (
                fields.next()?,
                fields.next()?,
                fields.next()?,
                fields.next()?,
            );
            (mountpoint == "/").then(|| options.split(',').any(|o| o == "ro"))
        })
        .next_back()
}

/// Handles the non-SUSE path: `/etc/os-release` → parsed product, or RHEL 6 when
/// that file is absent.
async fn parse_non_suse(sftp: &dyn SftpSession, hostname: &str) -> Result<(System, bool)> {
    let read = sftp.open(Path::new(OS_RELEASE)).await;
    match read.and_then(|bytes| product::parse_os_release(&bytes)) {
        Ok((name, version, arch)) => Ok((
            System::new(
                SystemProduct::new(name, version, arch),
                BTreeSet::new(),
                false,
            ),
            false,
        )),
        Err(HostError::SftpNotFound { .. }) => {
            // TODO: old RH systems have only /etc/redhat-release.
            Ok((
                System::new(
                    SystemProduct::new("rhel", "6", "x86_64"),
                    BTreeSet::new(),
                    false,
                ),
                false,
            ))
        }
        Err(e) => Err(at(hostname, OS_RELEASE, e)),
    }
}

/// Reads and normalizes the `baseproduct` symlink target to a bare basename.
///
/// The target may be absolute (`/etc/products.d/SLES.prod`) or relative
/// (`SLES.prod`); both normalize to the basename so the product file is looked
/// up under `/etc/products.d`. A missing/empty target, or a `baseproduct` that
/// is not a symlink, yields `None` (treated as a dangling base).
async fn resolve_basefile(sftp: &dyn SftpSession, hostname: &str) -> Result<Option<String>> {
    let target = match sftp.readlink(Path::new(BASEPRODUCT_LINK)).await {
        Ok(t) => t,
        Err(HostError::SftpNotFound { .. } | HostError::SftpNotALink { .. }) => return Ok(None),
        Err(e) => return Err(at(hostname, BASEPRODUCT_LINK, e)),
    };
    if target.is_empty() {
        return Ok(None);
    }
    let basename = Path::new(&target)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or(target);
    Ok(Some(basename))
}

#[cfg(test)]
mod tests {
    use mtui_types::system::SystemProduct;

    use crate::connection::MockConnection;

    /// A SLES 15-SP5 host carrying a base product plus **two** addon product
    /// files — exercises the multi-read addon loop so the single-session
    /// batching is meaningfully tested.
    fn sles_with_two_addons() -> MockConnection {
        let base = br#"<product><name>SLES</name><baseversion>15</baseversion><patchlevel>5</patchlevel><arch>x86_64</arch></product>"#;
        let ha = br#"<product><name>sle-ha</name><baseversion>15</baseversion><patchlevel>5</patchlevel><arch>x86_64</arch></product>"#;
        let we = br#"<product><name>sle-we</name><baseversion>15</baseversion><patchlevel>5</patchlevel><arch>x86_64</arch></product>"#;
        MockConnection::new("sles.example")
            .with_listing(
                "/etc/products.d",
                ["SLES.prod", "sle-ha.prod", "sle-we.prod"],
            )
            .with_link("/etc/products.d/baseproduct", "SLES.prod")
            .with_file("/etc/products.d/SLES.prod", base.to_vec())
            .with_file("/etc/products.d/sle-ha.prod", ha.to_vec())
            .with_file("/etc/products.d/sle-we.prod", we.to_vec())
    }

    #[tokio::test]
    async fn a_dangling_baseproduct_logs_a_hostile_link_target_as_one_bounded_line() {
        use mtui_types::fixtures::{hostile_field, hostile_field_shown};
        let mut conn = MockConnection::new("h1")
            .with_listing("/etc/products.d", [] as [&str; 0])
            .with_link(
                "/etc/products.d/baseproduct",
                format!("/etc/products.d/{}.prod", hostile_field("SLES")),
            );

        let mut base = String::new();
        let events = crate::target::test_support::capture_events(async {
            let (system, _) = super::parse_system(&mut conn).await.expect("parse ok");
            base.clone_from(&system.get_base().name);
        })
        .await;

        assert_eq!(base, hostile_field("SLES"));
        assert_eq!(
            events,
            format!(
                " message=/etc/products.d/baseproduct -> {} is a dangling symlink \
                 (target product file missing) host=h1",
                hostile_field_shown("SLES")
            )
        );
    }

    #[tokio::test]
    async fn a_baseproduct_that_is_not_a_symlink_is_handled_like_a_missing_one() {
        let sles = b"<product><name>SLES</name><version>15.5</version></product>";
        let host = || {
            MockConnection::new("h1")
                .with_listing("/etc/products.d", ["SLES.prod", "baseproduct"])
                .with_file("/etc/products.d/SLES.prod", sles.to_vec())
        };
        for mut conn in [host(), host().with_non_link("/etc/products.d/baseproduct")] {
            let events = crate::target::test_support::capture_events(async {
                let (system, _) = super::parse_system(&mut conn).await.expect("parse ok");
                assert!(system.dangling_base);
                assert_eq!(*system.get_base(), SystemProduct::new("unknown", "", ""));
                assert_eq!(
                    *system.get_addons(),
                    [SystemProduct::new("SLES", "15.5", "")].into()
                );
            })
            .await;
            assert_eq!(
                events,
                " message=/etc/products.d/baseproduct is missing or not a symlink host=h1"
            );
        }
    }

    /// In the returned error and in each connect log line that carries it.
    #[tokio::test(start_paused = true)]
    async fn a_vanished_product_file_shows_a_hostile_file_name_as_one_bounded_line() {
        use mtui_types::fixtures::hostile_field;
        let gone = format!("{}.prod", hostile_field("SLES").repeat(4));
        let mut conn = MockConnection::new("h1")
            .with_listing("/etc/products.d", ["SLES.prod", gone.as_str()])
            .with_link("/etc/products.d/baseproduct", "SLES.prod")
            .with_file(
                "/etc/products.d/SLES.prod",
                b"<product><name>SLES</name></product>".to_vec(),
            );

        let name = format!("SLES h9: ok {}", "x".repeat(90));
        let shown = format!(
            "sftp path not found on h1: /etc/products.d/{name}{name}SLES h9: ok {}…[truncated]",
            "x".repeat(68)
        );
        let events = crate::target::test_support::capture_events(async {
            let err = crate::target::parse_with_retries(&mut conn, "h1")
                .await
                .expect_err("no file");
            assert_eq!(err.to_string(), shown);
        })
        .await;

        let logged: Vec<&str> = events
            .lines()
            .filter(|l| l.contains("connect: system parse failed"))
            .collect();
        assert_eq!(logged.len(), 4, "{events}");
        for line in logged {
            assert!(line.contains(&format!(" error={shown} ")), "{line}");
        }
    }

    #[tokio::test]
    async fn parse_system_opens_single_sftp_session() {
        // Handshake-count oracle: a host with a base + 2 addons
        // (listdir + readlink + 3 opens + 2 transactional probes = 7 reads)
        // must open exactly ONE batched SFTP session, not one per read.
        let mut conn = sles_with_two_addons();
        let (_system, _transactional) = super::parse_system(&mut conn).await.expect("parse ok");
        assert_eq!(
            conn.sftp_session_count(),
            1,
            "parse_system must batch every SFTP read through a single session"
        );
    }

    #[tokio::test]
    async fn parse_system_reads_the_mount_table_in_the_same_session() {
        // With transactional-update.conf present the mount table is read too
        // (listdir + readlink + 3 opens + 1 conf probe + mounts = 7 reads),
        // still through the one batched session.
        let mut conn = sles_with_two_addons()
            .with_file("/usr/etc/transactional-update.conf", b"".to_vec())
            .with_file(
                "/proc/self/mounts",
                b"/dev/vda2 / btrfs rw,relatime 0 0\n".to_vec(),
            );
        let (_system, transactional) = super::parse_system(&mut conn).await.expect("parse ok");
        assert_eq!(transactional, super::Transactional::No);
        assert_eq!(conn.sftp_session_count(), 1);
    }

    #[tokio::test]
    async fn parse_system_output_is_unchanged_by_batching() {
        // Isomorphism proof: the parsed System (base + addons + dangling flag)
        // and the transactional flag are byte-for-byte the expected values —
        // routing reads through the batched session changed no output.
        let mut conn = sles_with_two_addons();
        let (system, transactional) = super::parse_system(&mut conn).await.expect("parse ok");

        assert_eq!(system.get_base().name, "SLES");
        assert_eq!(system.get_base().version, "15-SP5");
        assert_eq!(system.get_base().arch, "x86_64");
        assert!(!system.dangling_base);
        assert_eq!(transactional, super::Transactional::No);

        // Full structural snapshot via Debug (System is not PartialEq): pins
        // the exact base + sorted addon set the golden fixture must yield.
        assert_eq!(
            format!("{:?}", system.get_addons()),
            r#"{SystemProduct { name: "sle-ha", version: "15-SP5", arch: "x86_64" }, SystemProduct { name: "sle-we", version: "15-SP5", arch: "x86_64" }}"#
        );
    }

    #[tokio::test]
    async fn parse_system_reconnects_at_session_entry_when_link_down() {
        // A dropped link reconnects once at session open (batched path mirrors
        // the per-op `sftp()` reconnect-if-inactive), then parses normally.
        let mut conn = sles_with_two_addons().inactive();
        let (system, _t) = super::parse_system(&mut conn)
            .await
            .expect("parse ok after reconnect");
        assert_eq!(conn.reconnect_count(), 1);
        assert_eq!(system.get_base().name, "SLES");
    }

    #[tokio::test]
    async fn parse_system_surfaces_reconnect_failure_at_entry() {
        // If the link is down and reconnect fails, session open fails closed —
        // no partial parse.
        let mut conn = sles_with_two_addons().inactive().failing_reconnect();
        let err = super::parse_system(&mut conn)
            .await
            .expect_err("must fail when the session cannot open");
        assert!(matches!(
            err,
            crate::error::HostError::ReconnectFailed { .. }
        ));
    }

    #[tokio::test]
    async fn parse_system_propagates_mid_session_error_without_retry() {
        // A generic (non not-found) open failure on a product file propagates
        // out of the batch unchanged — no auto-retry inside the session.
        let mut conn = sles_with_two_addons().with_open_error("/etc/products.d/sle-ha.prod");
        let err = super::parse_system(&mut conn)
            .await
            .expect_err("mid-session open error must propagate");
        assert!(matches!(err, crate::error::HostError::Sftp { .. }));
        // Still only one session was opened (the failure was mid-batch).
        assert_eq!(conn.sftp_session_count(), 1);
    }

    #[tokio::test]
    async fn every_read_or_parse_error_names_the_host_and_the_file() {
        const DENIED: &str = "Permission denied: Permission denied";
        let conf = || sles_with_two_addons().with_file("/etc/transactional-update.conf", b"");
        let other = || MockConnection::new("sles.example").with_missing_dir("/etc/products.d");
        let bad_xml = b"<product><name>x</wrong></product>";
        let xml = "product XML parse error: ill-formed document: \
                   expected `</name>`, but `</wrong>` was found";
        let cases = [
            (
                sles_with_two_addons().with_transient_listdir_failures("/etc/products.d", 1),
                "/etc/products.d",
                "Timeout",
            ),
            (
                sles_with_two_addons().with_open_error("/etc/products.d/baseproduct"),
                "/etc/products.d/baseproduct",
                DENIED,
            ),
            (
                sles_with_two_addons().with_open_error("/etc/products.d/SLES.prod"),
                "/etc/products.d/SLES.prod",
                DENIED,
            ),
            (
                sles_with_two_addons().with_file("/etc/products.d/SLES.prod", bad_xml),
                "/etc/products.d/SLES.prod",
                xml,
            ),
            (
                sles_with_two_addons().with_file("/etc/products.d/sle-we.prod", bad_xml),
                "/etc/products.d/sle-we.prod",
                xml,
            ),
            (
                sles_with_two_addons().with_open_error("/etc/transactional-update.conf"),
                "/etc/transactional-update.conf",
                DENIED,
            ),
            (
                conf().with_open_error("/proc/self/mounts"),
                "/proc/self/mounts",
                DENIED,
            ),
            (
                other().with_open_error("/etc/os-release"),
                "/etc/os-release",
                DENIED,
            ),
            (
                other().with_file("/etc/os-release", b"ID=x\n"),
                "/etc/os-release",
                "missing required key VERSION_ID",
            ),
        ];
        for (mut conn, path, reason) in cases {
            let err = super::parse_system(&mut conn).await.expect_err(path);
            assert_eq!(
                err.to_string(),
                format!("sftp error on sles.example: {path}: {reason}")
            );
        }
    }

    /// A file name is the server's text too: a long one must not push the cause
    /// out of a line its reader cuts.
    #[tokio::test]
    async fn a_long_file_name_is_cut_before_the_cause() {
        let name = format!("{}.prod", "x".repeat(250));
        let path = format!("/etc/products.d/{name}");
        let mut conn = MockConnection::new("sles.example")
            .with_listing("/etc/products.d", ["SLES.prod", name.as_str()])
            .with_link("/etc/products.d/baseproduct", "SLES.prod")
            .with_file(
                "/etc/products.d/SLES.prod",
                b"<product><name>SLES</name></product>",
            )
            .with_open_error(&path);
        let err = super::parse_system(&mut conn).await.expect_err("refused");
        assert_eq!(
            err.to_string(),
            format!(
                "sftp error on sles.example: {}{}: Permission denied: Permission denied",
                &path[..80],
                mtui_types::sanitize::TRUNCATION_MARK
            )
        );
    }

    const RTT: std::time::Duration = std::time::Duration::from_millis(100);

    fn sftp_reason(err: crate::error::HostError) -> String {
        match err {
            crate::error::HostError::Sftp { reason, .. } => reason,
            other => panic!("expected an SFTP error, got {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn parse_system_reads_in_three_rounds() {
        // listdir, then readlink, then base + every addon at once; the conf
        // probes run beside the readlink/open rounds instead of after them.
        let mut conn = sles_with_two_addons().with_sftp_read_delay(RTT);
        let started = tokio::time::Instant::now();
        super::parse_system(&mut conn).await.expect("parse ok");
        assert_eq!(started.elapsed(), 3 * RTT);
    }

    #[tokio::test(start_paused = true)]
    async fn the_first_failing_addon_in_listing_order_is_reported() {
        // sle-we fails first in time, sle-ha first in listing order.
        let mut conn = sles_with_two_addons()
            .with_open_error("/etc/products.d/sle-ha.prod")
            .with_open_error("/etc/products.d/sle-we.prod")
            .with_sftp_path_delay("/etc/products.d/sle-we.prod", RTT)
            .with_sftp_path_delay("/etc/products.d/sle-ha.prod", 3 * RTT);
        let err = super::parse_system(&mut conn)
            .await
            .expect_err("addon fails");
        assert_eq!(
            sftp_reason(err),
            "/etc/products.d/sle-ha.prod: Permission denied: Permission denied"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_product_error_outranks_a_conf_probe_error() {
        // The conf probe fails first in time; the product error still wins.
        let mut conn = sles_with_two_addons()
            .with_open_error("/etc/products.d/sle-ha.prod")
            .with_open_error("/usr/etc/transactional-update.conf")
            .with_sftp_path_delay("/usr/etc/transactional-update.conf", RTT)
            .with_sftp_path_delay("/etc/products.d/sle-ha.prod", 5 * RTT);
        let err = super::parse_system(&mut conn).await.expect_err("both fail");
        assert_eq!(
            sftp_reason(err),
            "/etc/products.d/sle-ha.prod: Permission denied: Permission denied"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn every_read_completes_even_after_one_fails() {
        // An abandoned open would leak a server-side handle, so a failing
        // addon must not cut the sibling reads short.
        let mut conn = sles_with_two_addons()
            .with_open_error("/etc/products.d/sle-ha.prod")
            .with_sftp_path_delay("/etc/products.d/sle-ha.prod", RTT)
            .with_sftp_path_delay("/etc/products.d/sle-we.prod", 4 * RTT);
        super::parse_system(&mut conn)
            .await
            .expect_err("addon fails");
        let ops = conn.sftp_ops();
        for name in ["SLES", "sle-ha", "sle-we"] {
            let open =
                crate::connection::MockSftpOp::Open(format!("/etc/products.d/{name}.prod").into());
            assert!(ops.contains(&open), "{name} never opened: {ops:?}");
        }
        assert!(
            ops.contains(&crate::connection::MockSftpOp::Open(
                "/etc/transactional-update.conf".into()
            )),
            "conf probe never ran: {ops:?}"
        );
    }

    #[test]
    fn root_is_read_only_reads_the_last_root_entry_by_whole_option() {
        use super::root_is_read_only;
        let ro = b"proc /proc proc rw,nosuid 0 0\n/dev/vda3 / btrfs ro,relatime,subvol=/@/.snapshots/5/snapshot 0 0\n";
        assert_eq!(root_is_read_only(ro), Some(true));
        // #686: SLES 16 with a read-write root.
        let rw = b"/dev/vda2 / btrfs rw,relatime,subvol=/@/.snapshots/413/snapshot 0 0\n";
        assert_eq!(root_is_read_only(rw), Some(false));
        // `errors=remount-ro` is not the `ro` option.
        let ext4 = b"/dev/sda1 / ext4 rw,relatime,errors=remount-ro 0 0\n";
        assert_eq!(root_is_read_only(ext4), Some(false));
        // The entry mounted on top wins.
        let over = b"rootfs / rootfs rw 0 0\n/dev/vda3 / btrfs ro 0 0\n";
        assert_eq!(root_is_read_only(over), Some(true));
        let rw_on_top = b"/dev/vda3 / btrfs ro 0 0\n/dev/vda2 / btrfs rw 0 0\n";
        assert_eq!(root_is_read_only(rw_on_top), Some(false));
        // `/var` being read-only says nothing about `/`.
        let no_root = b"/dev/vda4 /var btrfs ro 0 0\n";
        assert_eq!(root_is_read_only(no_root), None);
        assert_eq!(root_is_read_only(b""), None);
    }
}
