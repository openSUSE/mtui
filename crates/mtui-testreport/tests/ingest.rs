//! Golden projection of the document-based ingest path.
//!
//! For each pair in `tests/fixtures/pairs/` (on-disk directory: the RRID with
//! `:` as `_`; see `PROVENANCE.md` alongside them), builds a [`TestReportBase`] via [`apply_document`] over
//! `document.json` and `update_repos_parser`, and pins every field they set as
//! an `insta` snapshot. The values were agreed against the retired text
//! template reader before it was removed: reference `hostnames` are empty (the
//! document carries no `testing.install.checks[]` yet), bug/jira titles are the
//! document's real titles, and both OBS pairs yield a non-empty `update_repos`.

use std::path::{Path, PathBuf};

use mtui_config::Config;
use mtui_testreport::testreport::TestReportBase;
use mtui_testreport::{HostPackages, ObsReport, SlReport, TestReport, apply_document};
use mtui_types::enums::RequestKind;
use mtui_types::report_document::ReportDocument;

struct Pair {
    rrid: &'static str,
    kind: RequestKind,
}

const PAIRS: &[Pair] = &[
    Pair {
        rrid: "SUSE:Maintenance:46456:424163",
        kind: RequestKind::Maintenance,
    },
    Pair {
        rrid: "SUSE:Maintenance:46572:423943",
        kind: RequestKind::Maintenance,
    },
    Pair {
        rrid: "SUSE:SLFO:1.2:7787",
        kind: RequestKind::Slfo,
    },
    Pair {
        rrid: "SUSE:SLFO:1.2:7810",
        kind: RequestKind::Slfo,
    },
];

fn pair_dir(rrid: &str) -> PathBuf {
    // `:` is unpackageable (`cargo package` rejects it), so the on-disk
    // directory replaces it with `_`; the RRID itself is untouched.
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/pairs")
        .join(rrid.replace(':', "_"))
}

fn new_report(kind: RequestKind, config: Config) -> Box<dyn TestReport + Send + Sync> {
    match kind {
        RequestKind::Slfo | RequestKind::SlfoKernel => Box::new(SlReport::new(config)),
        RequestKind::Pi => panic!("no PI fixture in this pair set (see PROVENANCE.md)"),
        RequestKind::Maintenance => Box::new(ObsReport::new(config)),
    }
}

/// Builds a [`TestReportBase`] via the v2 document, mirroring
/// `lifecycle::load_via_document`'s tail (`apply_document`, then `path` +
/// `update_repos_parser()`) without the network/checkout machinery.
fn build_via_document(pair: &Pair) -> (Box<dyn TestReport + Send + Sync>, ReportDocument) {
    let mut report = new_report(pair.kind, Config::default());
    let raw = std::fs::read_to_string(pair_dir(pair.rrid).join("document.json"))
        .unwrap_or_else(|e| panic!("{}: reading document.json: {e}", pair.rrid));
    let document: ReportDocument = raw
        .parse()
        .unwrap_or_else(|e| panic!("{}: document.json did not parse: {e}", pair.rrid));
    apply_document(report.base_mut(), &document);
    report.base_mut().document = Some(document.clone());
    report.base_mut().path = Some(pair_dir(pair.rrid).join("log"));
    let repos = report.update_repos_parser();
    report.base_mut().update_repos = repos;
    (report, document)
}

/// Every field `apply_document` and `update_repos_parser` set, in a stable,
/// sorted text form (`TestReportBase` has no `Debug`).
fn projection(base: &TestReportBase) -> String {
    use std::fmt::Write as _;

    fn sorted<T: Ord>(items: impl IntoIterator<Item = T>) -> Vec<T> {
        let mut v: Vec<T> = items.into_iter().collect();
        v.sort();
        v
    }

    let mut out = String::new();
    let mut line = |name: &str, value: String| {
        writeln!(out, "{name}: {value}").unwrap();
    };
    line("rrid", format!("{:?}", base.rrid));
    line("realid", format!("{:?}", base.realid));
    line("packager", format!("{:?}", base.packager));
    line("rating", format!("{:?}", base.rating));
    line("category", format!("{:?}", base.category));
    line("repository", format!("{:?}", base.repository));
    line("products", format!("{:?}", base.products));
    line("testplatforms", format!("{:?}", base.testplatforms));
    line("giteapr", format!("{:?}", base.giteapr));
    line("giteaprapi", format!("{:?}", base.giteaprapi));
    line("giteacohash", format!("{:?}", base.giteacohash));
    line("update_source", format!("{:?}", base.update_source));
    line("slack_review", format!("{:?}", base.slack_review));
    line("reviewer", format!("{:?}", base.reviewer));
    line("repositories", format!("{:?}", sorted(&base.repositories)));
    line("hostnames", format!("{:?}", sorted(&base.hostnames)));
    line("bugs", format!("{:?}", sorted(&base.bugs)));
    line("jira", format!("{:?}", sorted(&base.jira)));
    let packages: Vec<_> = sorted(
        base.packages
            .iter()
            .map(|(k, v)| (k, sorted(v.iter().collect::<Vec<_>>()))),
    );
    line("packages", format!("{packages:?}"));
    let host_packages = match &*base.host_packages {
        HostPackages::Shared(set) => {
            format!("Shared({:?})", sorted(set.iter().collect::<Vec<_>>()))
        }
        HostPackages::PerProduct(by_product) => format!(
            "PerProduct({:?})",
            sorted(
                by_product
                    .iter()
                    .map(|(k, v)| (format!("{k:?}"), sorted(v.iter().collect::<Vec<_>>())))
            )
        ),
    };
    line("host_packages", host_packages);
    let composed: Vec<_> = sorted(
        base.composed
            .iter()
            .map(|(k, v)| (format!("{k:?}"), v.iter().collect::<Vec<_>>())),
    );
    line("composed", format!("{composed:?}"));
    let update_repos: Vec<_> = sorted(base.update_repos.iter().map(|(k, v)| (format!("{k:?}"), v)));
    line("update_repos", format!("{update_repos:?}"));
    out
}

#[test]
fn ingest_golden_per_pair() {
    for pair in PAIRS {
        let (report, _document) = build_via_document(pair);
        let name = format!("ingest_golden_{}", pair.rrid.replace(':', "_"));
        insta::assert_snapshot!(name, projection(report.base()));
    }
}

/// 389-ds composes every binary on SLE-BCI, SLES and SLES-SAP 16.0.
#[test]
fn every_389_ds_binary_is_composed_on_all_three_products() {
    let pair = PAIRS
        .iter()
        .find(|p| p.rrid == "SUSE:SLFO:1.2:7787")
        .unwrap();
    let (_report, document) = build_via_document(pair);
    let composition = document.install.composition();
    assert_eq!(composition.len(), 5, "{composition:?}");
    for (binary, products) in &composition {
        let named: Vec<(&str, &str, Vec<&str>)> = products
            .iter()
            .map(|p| {
                (
                    p.product.as_str(),
                    p.version.as_str(),
                    p.archs.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        assert_eq!(
            named,
            [
                (
                    "SLE-BCI",
                    "16.0",
                    vec!["aarch64", "ppc64le", "s390x", "x86_64"]
                ),
                (
                    "SLES",
                    "16.0",
                    vec!["aarch64", "ppc64le", "s390x", "x86_64"]
                ),
                ("SLES-SAP", "16.0", vec!["ppc64le", "x86_64"]),
            ],
            "{binary}"
        );
    }
}

#[test]
fn unparsable_id_is_sanitized_in_the_log() {
    let mut document: ReportDocument = mtui_types::fixtures::MAXIMAL.parse().unwrap();
    document.id = "bad \u{9b}2J\u{202e}id\nFORGED record".to_owned();
    let mut report = new_report(RequestKind::Maintenance, Config::default());
    let events =
        crate::log_capture::capture_events(|| apply_document(report.base_mut(), &document));
    assert!(events.contains("id=bad id\\nFORGED record"), "{events:?}");
    assert!(!events.contains(['\u{9b}', '\u{202e}']), "{events:?}");
    assert!(
        !events.lines().any(|l| l.starts_with("FORGED")),
        "{events:?}"
    );
}
