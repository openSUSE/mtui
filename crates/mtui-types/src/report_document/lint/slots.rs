//! The test-platform slots a report declares, and the gaps it states.

use super::{Field, LintPolicy};
use crate::report_document::check::{Finding, FindingCode};
use crate::report_document::testing::KERNEL_BLOCK_END;
use crate::report_document::{PlatformRef, ReportDocument, Verdict};
use std::collections::{BTreeMap, BTreeSet};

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
    pub(super) why: String,
    /// `cover: openQA <job id>…`: jobs claimed as test cover.
    pub(super) cover: Vec<i64>,
    /// `cover: install-only <job id>…`: openQA install jobs, named as no
    /// test cover.
    pub(super) install_only: Vec<i64>,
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
    let (cover, install_only) = match cover.trim() {
        "none" => (Vec::new(), Vec::new()),
        jobs => match jobs.strip_prefix("install-only ") {
            Some(ids) => (Vec::new(), job_ids(ids)?),
            None => (job_ids(jobs.strip_prefix("openQA ")?)?, Vec::new()),
        },
    };
    Some(NotOnHost {
        version: version.to_owned(),
        arch: arch.to_owned(),
        why: why.to_owned(),
        cover,
        install_only,
    })
}

/// A non-empty list of job ids, split at `,` and spaces.
fn job_ids(list: &str) -> Option<Vec<i64>> {
    let ids: Option<Vec<i64>> = list
        .split([',', ' '])
        .filter(|s| !s.is_empty())
        .map(|s| s.parse().ok())
        .collect();
    ids.filter(|v| !v.is_empty())
}

/// A `<distri>_<version>_<arch>[_<flavor>]` scenario's version and
/// `<arch>[_<flavor>]`, or `None` when it places its job on no slot.
pub(super) fn scenario_parts(scenario: &str) -> Option<(&str, &str)> {
    let mut parts = scenario.splitn(3, '_');
    let (Some(_), Some(version), Some(rest)) = (parts.next(), parts.next(), parts.next()) else {
        return None;
    };
    (!version_key(version).is_empty()).then_some((version, rest))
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

    /// Whether an openQA install job's `<distri>_<version>_<arch>[_<flavor>]`
    /// scenario, as `testing.openqa.install` records it, is on this slot.
    pub(super) fn has_scenario(&self, scenario: &str) -> bool {
        let Some((version, rest)) = scenario_parts(scenario) else {
            return false;
        };
        version_key(version) == self.version
            && rest
                .strip_prefix(self.arch.as_str())
                .is_some_and(|flavor| flavor.is_empty() || flavor.starts_with('_'))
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

/// An architecture the build log or a composed target names while no entry of
/// `install.test_platforms` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnlistedArch {
    /// As a test platform would list it: `i586` and `i686` are `x86_64`.
    pub arch: String,
    /// The first target on it, else its first build log row.
    pub pointer: String,
    /// Where it was seen, for a message.
    pub seen: String,
}

impl UnlistedArch {
    /// The one-line account `report_check` reports and `load_template` prints.
    #[must_use]
    pub fn message(&self) -> String {
        format!(
            "{}: {}, but no entry of install.test_platforms lists it; test it there or state a \
             `{}` line for it. Whether the template generator dropped the architecture is \
             TeReGen's to answer",
            self.arch,
            self.seen,
            NOT_ON_HOST.trim_end()
        )
    }
}

/// `arch` as a test platform lists it, or `None` for a package kind that is
/// no architecture.
fn platform_arch(arch: &str) -> Option<&str> {
    match arch {
        "noarch" | "src" | "nosrc" => None,
        "i586" | "i686" => Some("x86_64"),
        arch => Some(arch),
    }
}

/// Every architecture a target or build log row names that no test platform
/// lists, by architecture. None when the document has no test platform, or
/// every binary its targets carry is `noarch`.
fn unlisted_arches(doc: &ReportDocument) -> Vec<UnlistedArch> {
    let install = &doc.install;
    let mut binaries = install
        .targets
        .iter()
        .flat_map(|t| t.binaries.values())
        .peekable();
    let noarch = binaries.peek().is_some() && binaries.all(|b| b.ends_with(".noarch"));
    if install.test_platforms.is_empty() || noarch {
        return Vec::new();
    }
    let listed: BTreeSet<&str> = install
        .test_platforms
        .iter()
        .flat_map(|p| &p.archs)
        .filter_map(|a| platform_arch(a))
        .collect();
    let mut found: BTreeMap<&str, UnlistedArch> = BTreeMap::new();
    for (index, target) in install.targets.iter().enumerate() {
        let Some(arch) = platform_arch(&target.arch) else {
            continue;
        };
        if !listed.contains(arch) {
            found.entry(arch).or_insert_with(|| UnlistedArch {
                arch: arch.to_owned(),
                pointer: format!("/install/targets/{index}"),
                seen: format!(
                    "install.targets has {} {} {}",
                    target.product, target.version, target.arch
                ),
            });
        }
    }
    let rows = doc
        .review
        .iter()
        .flat_map(|r| r.build_log.results.iter().flatten());
    let mut built: BTreeMap<&str, (usize, Vec<String>)> = BTreeMap::new();
    for (index, row) in rows.enumerate() {
        let Some(arch) = platform_arch(&row.arch) else {
            continue;
        };
        if listed.contains(arch) || found.contains_key(arch) {
            continue;
        }
        let package = if row.arch == arch {
            row.package.clone()
        } else {
            format!("{} ({})", row.package, row.arch)
        };
        let (_, packages) = built.entry(arch).or_insert((index, Vec::new()));
        if !packages.contains(&package) {
            packages.push(package);
        }
    }
    for (arch, (index, packages)) in built {
        const SHOWN: usize = 3;
        let mut named = packages[..packages.len().min(SHOWN)].join(", ");
        if packages.len() > SHOWN {
            named.push_str(&format!(" and {} more", packages.len() - SHOWN));
        }
        found.insert(
            arch,
            UnlistedArch {
                arch: arch.to_owned(),
                pointer: format!("/review/build_log/results/{index}"),
                seen: format!("review.build_log has rows for {named}"),
            },
        );
    }
    found.into_values().collect()
}

/// Every architecture a target or build log row names that no test platform
/// lists, no install check row ran on and no `Not on host:` line states: what
/// `arch-not-in-template` reports, and what a note about the template prints.
#[must_use]
pub fn uncovered_arches(doc: &ReportDocument) -> Vec<UnlistedArch> {
    uncovered(doc, &super::fields(doc), &Slot::tested(doc))
}

fn uncovered(doc: &ReportDocument, fields: &[Field], tested: &BTreeSet<Slot>) -> Vec<UnlistedArch> {
    let covered: BTreeSet<String> = tested
        .iter()
        .map(|s| s.arch.clone())
        .chain(
            fields
                .iter()
                .flat_map(|f| f.text.lines().filter_map(not_on_host))
                .map(|g| g.arch),
        )
        .filter_map(|a| platform_arch(&a).map(str::to_owned))
        .collect();
    unlisted_arches(doc)
        .into_iter()
        .filter(|u| !covered.contains(&u.arch))
        .collect()
}

/// `arch-not-in-template`: each [`uncovered_arches`] architecture.
pub(super) fn arch_rules(
    doc: &ReportDocument,
    fields: &[Field],
    tested: &BTreeSet<Slot>,
    out: &mut Vec<Finding>,
) {
    for unlisted in uncovered(doc, fields, tested) {
        out.push(Finding::new(
            FindingCode::ArchNotInTemplate,
            unlisted.pointer.clone(),
            unlisted.message(),
        ));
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
                why: "no host".to_owned(),
                cover: vec![123, 456],
                install_only: Vec::new(),
            })
        );
        assert_eq!(
            not_on_host("Not on host: SLES 15-SP6 s390x — no host; cover: install-only 123"),
            Some(NotOnHost {
                version: "15-SP6".to_owned(),
                arch: "s390x".to_owned(),
                why: "no host".to_owned(),
                cover: Vec::new(),
                install_only: vec![123],
            })
        );
        for line in [
            "Not on host: SLES 15-SP6 s390x — no host; cover: openQA",
            "Not on host: SLES 15-SP6 s390x — no host; cover: install-only",
            "Not on host: SLES 15-SP6 s390x — no host; cover: install-only none",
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

    fn arch_findings(v: &Value) -> Vec<(String, String)> {
        let doc: ReportDocument = v.to_string().parse().unwrap();
        lint(&doc, &LintPolicy::default())
            .into_iter()
            .filter(|f| f.code == FindingCode::ArchNotInTemplate)
            .map(|f| (f.pointer, f.message))
            .collect()
    }

    fn with_build_row(mut v: Value, package: &str, arch: &str) -> Value {
        v["review"]["build_log"]["results"]
            .as_array_mut()
            .unwrap()
            .push(json!({"package": package, "arch": arch, "result": "passed"}));
        v
    }

    #[test]
    fn a_built_arch_no_platform_lists_is_one_warning() {
        let v: Value = serde_json::from_str(crate::fixtures::SLFO_GITEA).unwrap();
        assert_eq!(
            arch_findings(&v),
            [(
                "/review/build_log/results/1".to_owned(),
                "s390x: review.build_log has rows for mcp-server-trento, but no entry of \
                 install.test_platforms lists it; test it there or state a `Not on host:` line \
                 for it. Whether the template generator dropped the architecture is TeReGen's \
                 to answer"
                    .to_owned()
            )]
        );
    }

    #[test]
    fn the_rule_is_not_gated_on_the_verdict() {
        let mut v = with_build_row(clean(), "examplepkg", "s390x");
        v["verdict"] = json!("FAILED");
        v["testing"].as_object_mut().unwrap().remove("install");
        assert_eq!(arch_findings(&v).len(), 1);
    }

    #[test]
    fn a_build_row_names_at_most_three_packages() {
        let mut v = clean();
        for package in ["a", "b", "a", "c", "d", "e"] {
            v = with_build_row(v, package, "s390x");
        }
        let doc: ReportDocument = v.to_string().parse().unwrap();
        assert_eq!(
            unlisted_arches(&doc),
            [UnlistedArch {
                arch: "s390x".to_owned(),
                pointer: "/review/build_log/results/1".to_owned(),
                seen: "review.build_log has rows for a, b, c and 2 more".to_owned(),
            }]
        );
    }

    #[test]
    fn a_target_arch_outranks_the_build_row() {
        let mut v = with_build_row(clean(), "examplepkg", "s390x");
        let mut target = v["install"]["targets"][0].clone();
        target["arch"] = json!("s390x");
        v["install"]["targets"].as_array_mut().unwrap().push(target);
        let found = arch_findings(&v);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].0, "/install/targets/1");
        assert!(
            found[0]
                .1
                .starts_with("s390x: install.targets has SLE-Product-SLES 15-SP6 s390x, but"),
            "{}",
            found[0].1
        );
    }

    #[test]
    fn equal_arches_yield_none() {
        assert_eq!(arch_findings(&clean()), []);
        let v = with_build_row(clean(), "examplepkg", "aarch64");
        let doc: ReportDocument = v.to_string().parse().unwrap();
        assert_eq!(unlisted_arches(&doc), [], "a listed arch is no mismatch");
    }

    fn noarch_only(v: &mut Value) {
        v["install"]["targets"][0]["binaries"] = json!({
            "examplepkg": "1.2.3-1.1.noarch",
            "examplepkg-doc": "1.2.3-1.1.noarch",
        });
    }

    #[test]
    fn a_noarch_only_build_is_not_flagged() {
        let mut v = with_build_row(clean(), "examplepkg", "s390x");
        noarch_only(&mut v);
        assert_eq!(arch_findings(&v), []);
        let v = with_build_row(clean(), "examplepkg", "noarch");
        let v = with_build_row(v, "examplepkg", "src");
        let v = with_build_row(v, "examplepkg", "nosrc");
        assert_eq!(arch_findings(&v), [], "no architecture");
    }

    #[test]
    fn a_target_without_binaries_is_no_noarch_build() {
        let mut v = with_build_row(clean(), "examplepkg", "s390x");
        v["install"]["targets"][0]["binaries"] = json!({});
        let doc: ReportDocument = v.to_string().parse().unwrap();
        assert_eq!(unlisted_arches(&doc).len(), 1);
    }

    #[test]
    fn a_platform_arch_is_read_as_a_target_arch() {
        let mut v = clean();
        v["install"]["test_platforms"][0]["archs"] = json!(["i686", "aarch64"]);
        let doc: ReportDocument = v.to_string().parse().unwrap();
        assert_eq!(unlisted_arches(&doc), []);
    }

    #[test]
    fn a_mixed_build_is_still_flagged() {
        let mut v = with_build_row(clean(), "examplepkg", "s390x");
        noarch_only(&mut v);
        v["install"]["targets"][0]["binaries"]["examplepkg-libs"] = json!("1.2.3-1.1.x86_64");
        assert_eq!(arch_findings(&v).len(), 1);
    }

    #[test]
    fn i586_rows_ride_on_x86_64() {
        let v = with_build_row(clean(), "examplepkg", "i586");
        let v = with_build_row(v, "examplepkg", "i686");
        assert_eq!(arch_findings(&v), []);
        let mut v = v;
        v["install"]["test_platforms"][0]["archs"] = json!(["aarch64"]);
        v["install"]["targets"][0]["arch"] = json!("aarch64");
        let doc: ReportDocument = v.to_string().parse().unwrap();
        assert_eq!(
            unlisted_arches(&doc),
            [UnlistedArch {
                arch: "x86_64".to_owned(),
                pointer: "/review/build_log/results/0".to_owned(),
                seen: "review.build_log has rows for examplepkg, examplepkg (i586), \
                       examplepkg (i686)"
                    .to_owned(),
            }]
        );
    }

    #[test]
    fn a_check_row_or_gap_line_on_the_arch_clears_it() {
        let v = with_build_row(clean(), "examplepkg", "s390x");
        assert_eq!(
            arch_findings(&v).len(),
            1,
            "another arch's gap line clears nothing"
        );
        let mut ran = v.clone();
        let mut row = ran["testing"]["install"]["checks"][0].clone();
        row["target"]["arch"] = json!("s390x");
        ran["testing"]["install"]["checks"]
            .as_array_mut()
            .unwrap()
            .push(row);
        assert_eq!(arch_findings(&ran), []);
        let mut stated = v;
        stated["testing"]["install"]["comment"] =
            json!("host-x86-1: ok\n\nNot on host: SLES 15-SP7 s390x — no host; cover: none");
        assert_eq!(arch_findings(&stated), [], "any version clears it");
        stated["testing"]["install"]["comment"] =
            json!("host-x86-1: ok\n\nNot on host: SLES 15-SP7 s390x no host");
        assert_eq!(arch_findings(&stated).len(), 1, "a line not in the form");
    }

    #[test]
    fn no_test_platforms_is_not_judged() {
        let mut v = with_build_row(clean(), "examplepkg", "s390x");
        v["install"]["test_platforms"] = json!([]);
        assert_eq!(arch_findings(&v), []);
        let doc: ReportDocument = crate::fixtures::PI.parse().unwrap();
        assert_eq!(unlisted_arches(&doc), []);
    }
}
