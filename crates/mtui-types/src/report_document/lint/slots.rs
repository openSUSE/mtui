//! The test-platform slots a report declares, and the gaps it states.

use super::{Field, LintPolicy};
use crate::report_document::check::{Finding, FindingCode};
use crate::report_document::testing::KERNEL_BLOCK_END;
use crate::report_document::{PlatformRef, ReportDocument, Verdict};
use std::collections::BTreeSet;

/// A slot's version as its digits, so `15-SP6` and `15.6` are one version.
pub(super) fn version_key(version: &str) -> Vec<String> {
    version
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

pub(super) fn platform_version(base: &PlatformRef) -> String {
    if base.minor.to_ascii_uppercase().starts_with("SP") {
        format!("{}-{}", base.major, base.minor)
    } else if base.minor.is_empty() {
        base.major.clone()
    } else {
        format!("{}.{}", base.major, base.minor)
    }
}

/// A `Not on host: <product> <version> <arch> — <why>; cover: <cover>` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct NotOnHost {
    pub(super) version: String,
    pub(super) arch: String,
    pub(super) cover: Vec<i64>,
}

pub(super) const NOT_ON_HOST: &str = "Not on host: ";

/// The fixed-form gap line, or `None` when `line` is not one.
pub(super) fn not_on_host(line: &str) -> Option<NotOnHost> {
    let rest = line.trim().strip_prefix(NOT_ON_HOST)?;
    let (head, tail) = rest.split_once(" — ")?;
    let [_, version, arch] = head.split_whitespace().collect::<Vec<_>>()[..] else {
        return None;
    };
    let (why, cover) = tail.rsplit_once("; cover: ")?;
    if why.trim().is_empty() {
        return None;
    }
    let cover = match cover.trim() {
        "none" => Vec::new(),
        jobs => {
            let ids: Vec<&str> = jobs
                .strip_prefix("openQA ")?
                .split([',', ' '])
                .filter(|s| !s.is_empty())
                .collect();
            let ids: Option<Vec<i64>> = ids.iter().map(|s| s.parse().ok()).collect();
            ids.filter(|v| !v.is_empty())?
        }
    };
    Some(NotOnHost {
        version: version.to_owned(),
        arch: arch.to_owned(),
        cover,
    })
}

/// A test-platform slot: a version as its digits, so `15-SP6` and `15.6` are
/// one version, and an architecture.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Slot {
    pub(super) version: Vec<String>,
    pub(super) arch: String,
}

impl Slot {
    pub(super) fn new(version: &str, arch: &str) -> Self {
        Self {
            version: version_key(version),
            arch: arch.to_owned(),
        }
    }

    /// The slots an install check row ran on.
    pub(super) fn tested(doc: &ReportDocument) -> BTreeSet<Self> {
        doc.testing
            .install
            .iter()
            .flat_map(|i| &i.checks)
            .map(|c| Self::new(&c.target.version, &c.target.arch))
            .collect()
    }
}

/// `slot-owed` and `slot-gap-accepted`: on a `PASSED` report that records
/// host testing, a declared slot needs an install check row or a stated gap.
pub(super) fn slot_rules(
    doc: &ReportDocument,
    fields: &[Field],
    tested: &BTreeSet<Slot>,
    policy: &LintPolicy,
    out: &mut Vec<Finding>,
) {
    let Some(install) = &doc.testing.install else {
        return;
    };
    if doc.verdict.0 != Some(Verdict::Passed) {
        return;
    }
    let checks = &install.checks;
    let kernel = doc
        .testing
        .regression
        .as_ref()
        .and_then(|r| r.comment.as_deref())
        .is_some_and(|c| c.contains(KERNEL_BLOCK_END));
    if checks.is_empty() && kernel {
        return;
    }
    let hosted: BTreeSet<&str> = checks.iter().map(|c| c.target.arch.as_str()).collect();
    let gaps: BTreeSet<Slot> = fields
        .iter()
        .flat_map(|f| f.text.lines().filter_map(not_on_host))
        .map(|g| Slot::new(&g.version, &g.arch))
        .collect();
    let mut seen = BTreeSet::new();
    for (index, platform) in doc.install.test_platforms.iter().enumerate() {
        let version = platform_version(&platform.base);
        for arch in &platform.archs {
            let slot = Slot::new(&version, arch);
            if slot.version.is_empty()
                || tested.contains(&slot)
                || gaps.contains(&slot)
                || !seen.insert(slot)
            {
                continue;
            }
            let listed = policy
                .accepted_gap_arches
                .iter()
                .any(|a| a.eq_ignore_ascii_case(arch));
            let accepted = listed && !hosted.contains(arch.as_str());
            let code = if accepted {
                FindingCode::SlotGapAccepted
            } else {
                FindingCode::SlotOwed
            };
            let tail = if accepted {
                "; [lint] accepted_gap_arches accepts the architecture"
            } else if listed {
                "; [lint] accepted_gap_arches lists the architecture, but the report names a \
                 reference host on it"
            } else {
                ""
            };
            out.push(Finding::new(
                code,
                format!("/install/test_platforms/{index}"),
                format!(
                    "{} {version} {arch}: no install check row and no `{}` line{tail}",
                    platform.base.class,
                    NOT_ON_HOST.trim_end()
                ),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report_document::lint::testkit::*;

    #[test]
    fn a_passed_report_owes_every_declared_slot() {
        let pointer = "/install/test_platforms/0".to_owned();
        let mut v = clean();
        v["testing"]["install"]["comment"] = json!("host-x86-1: ok");
        assert_eq!(codes(&v), [(FindingCode::SlotOwed, pointer.clone())]);
        assert_eq!(
            messages(&v),
            ["SLES 15-SP6 aarch64: no install check row and no `Not on host:` line"]
        );
        let accepted = LintPolicy {
            accepted_gap_arches: vec!["aarch64".to_owned()],
            ..LintPolicy::default()
        };
        assert_eq!(
            run(&v, &accepted),
            [(FindingCode::SlotGapAccepted, pointer.clone())]
        );
        let upper = LintPolicy {
            accepted_gap_arches: vec!["AARCH64".to_owned()],
            ..LintPolicy::default()
        };
        assert_eq!(
            run(&v, &upper),
            [(FindingCode::SlotGapAccepted, pointer.clone())],
            "the architecture is compared ignoring case"
        );
        let other = LintPolicy {
            accepted_gap_arches: vec!["s390x".to_owned()],
            ..LintPolicy::default()
        };
        assert_eq!(run(&v, &other), [(FindingCode::SlotOwed, pointer)]);
        v["verdict"] = json!("FAILED");
        assert_eq!(codes(&v), [], "a rejected report owes no slot");
        v["verdict"] = json!("PASSED");
        v["testing"].as_object_mut().unwrap().remove("install");
        assert!(
            !codes(&v).iter().any(|(c, _)| *c == FindingCode::SlotOwed),
            "openQA covers the slots of a report without host testing"
        );
    }

    #[test]
    fn a_gap_line_names_its_slot_in_the_fixed_form() {
        assert_eq!(
            not_on_host("Not on host: SLES 15-SP6 s390x — no host; cover: openQA 123, 456"),
            Some(NotOnHost {
                version: "15-SP6".to_owned(),
                arch: "s390x".to_owned(),
                cover: vec![123, 456],
            })
        );
        for line in [
            "Not on host: SLES 15-SP6 s390x — no host; cover: openQA",
            "Not on host: SLES 15-SP6 s390x — ; cover: none",
            "Not on host: SLES s390x — no host; cover: none",
            "Not on host: SLES 15-SP6 s390x - no host; cover: none",
            "not on host: SLES 15-SP6 s390x — no host; cover: none",
        ] {
            assert_eq!(not_on_host(line), None, "{line}");
        }
    }

    /// Mutation caught: accepting the gap while the report names a reference
    /// host on the architecture.
    #[test]
    fn an_accepted_arch_with_a_reference_host_still_owes_the_slot() {
        let mut v = clean();
        v["testing"]["install"]["comment"] = json!("host-x86-1: ok");
        let mut row = v["testing"]["install"]["checks"][0].clone();
        row["target"]["version"] = json!("15-SP5");
        row["target"]["arch"] = json!("aarch64");
        row["refhost"] = json!("host-aarch64-1.suse.de");
        v["testing"]["install"]["checks"]
            .as_array_mut()
            .unwrap()
            .push(row);
        let accepted = LintPolicy {
            accepted_gap_arches: vec!["aarch64".to_owned()],
            ..LintPolicy::default()
        };
        let slots: Vec<_> = run(&v, &accepted)
            .into_iter()
            .filter(|(_, p)| p.starts_with("/install/"))
            .collect();
        assert_eq!(
            slots,
            [(
                FindingCode::SlotOwed,
                "/install/test_platforms/0".to_owned()
            )]
        );
    }

    /// Mutations caught: dropping the kernel exemption, or granting it to a
    /// kernel report that has install check rows.
    #[test]
    fn a_kernel_report_without_install_rows_owes_no_slot() {
        let owed = |v: &Value| {
            codes(v)
                .into_iter()
                .filter(|(c, _)| *c == FindingCode::SlotOwed)
                .count()
        };
        let kernel = format!("{KERNEL_BLOCK_BEGIN}\nltp: ok\n{KERNEL_BLOCK_END}");
        let mut v = clean();
        v["testing"]["install"]["comment"] = json!("host-x86-1: ok");
        v["testing"]["regression"]["comment"] = json!(kernel);
        assert_eq!(owed(&v), 1, "a row keeps the slots owed");
        v["testing"]["install"]["checks"] = json!([]);
        assert_eq!(owed(&v), 0);
        v["testing"]["regression"]["comment"] = json!("Exercised examplepkg.");
        assert_eq!(owed(&v), 2);
    }
}
