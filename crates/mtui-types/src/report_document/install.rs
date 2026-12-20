//! `install`, `target`, `test_platform`, `platform_ref` (`$defs/install` and
//! siblings of the TeReGen report-document schema, v1.0).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// How to get the update onto a machine (`install`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Install {
    /// Base repository for the whole update.
    pub repository: String,
    /// One self-contained row per product and architecture; empty only with
    /// `no_targets`.
    pub targets: Vec<Target>,
    /// Reference-host platforms to validate on.
    pub test_platforms: Vec<TestPlatform>,
    /// Present when the update has nothing to install.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_targets: Option<NoTargets>,
    /// Each built package that no product repository of the update lists, on
    /// any architecture, to every `version-release.arch` built. `None` is
    /// unknown; an empty map means there is no such package.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_composed: Option<BTreeMap<String, Vec<String>>>,
}

/// Why `install.targets` and `update.products` are empty (`install.no_targets`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoTargets {
    /// Stays a `String`: a reason this build does not know must still load
    /// and go back unchanged.
    pub reason: String,
    /// Product repositories that were searched.
    pub searched: Vec<String>,
}

impl Install {
    /// Binary name -> the products whose `targets` compose it, ordered by
    /// product and version.
    #[must_use]
    pub fn composition(&self) -> BTreeMap<String, Vec<ComposedOn>> {
        let mut by_binary: BTreeMap<&str, BTreeMap<(&str, &str), BTreeSet<&str>>> = BTreeMap::new();
        for t in &self.targets {
            for binary in t.binaries.keys() {
                by_binary
                    .entry(binary)
                    .or_default()
                    .entry((&t.product, &t.version))
                    .or_default()
                    .insert(&t.arch);
            }
        }
        by_binary
            .into_iter()
            .map(|(binary, products)| {
                let on = products
                    .into_iter()
                    .map(|((product, version), archs)| ComposedOn {
                        product: product.to_owned(),
                        version: version.to_owned(),
                        archs: archs.into_iter().map(str::to_owned).collect(),
                    })
                    .collect();
                (binary.to_owned(), on)
            })
            .collect()
    }
}

/// A product composing a binary, on the architectures it composes it for.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct ComposedOn {
    pub product: String,
    pub version: String,
    pub archs: Vec<String>,
}

/// One `install.targets[]` entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Target {
    pub product: String,
    pub version: String,
    pub arch: String,
    /// Absolute URL serving this target, under which an RPM is at
    /// `<arch>/<name>-<version-release>.<arch>.rpm`.
    pub repository: String,
    /// Package name to `version-release.arch`, one entry per RPM this target
    /// carries (schema `minProperties: 1`).
    pub binaries: BTreeMap<String, String>,
}

/// One `install.test_platforms[]` entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TestPlatform {
    pub base: PlatformRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addon: Option<PlatformRef>,
    /// Schema `minItems: 1`.
    pub archs: Vec<String>,
}

/// A base or addon platform reference (`$defs/platform_ref`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformRef {
    pub class: String,
    pub major: String,
    /// Stays a `String`: the numeric-or-`spN` refhosts convention
    /// (`crates/mtui-types` `Contracts` — `refhosts.yml`'s `version.minor`)
    /// depends on it.
    pub minor: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::SLFO_GITEA;
    use crate::report_document::ReportDocument;

    fn on(product: &str, version: &str, archs: &[&str]) -> ComposedOn {
        ComposedOn {
            product: product.to_owned(),
            version: version.to_owned(),
            archs: archs.iter().map(|a| (*a).to_owned()).collect(),
        }
    }

    fn target(product: &str, arch: &str, binaries: &[&str]) -> Target {
        target_at(product, "16.0", arch, binaries)
    }

    fn target_at(product: &str, version: &str, arch: &str, binaries: &[&str]) -> Target {
        Target {
            product: product.to_owned(),
            version: version.to_owned(),
            arch: arch.to_owned(),
            repository: "http://x/r".to_owned(),
            binaries: binaries
                .iter()
                .map(|b| ((*b).to_owned(), "1-1.noarch".to_owned()))
                .collect(),
        }
    }

    #[test]
    fn trento_is_composed_on_sles_sap_only() {
        let doc: ReportDocument = SLFO_GITEA.parse().unwrap();
        let composition = doc.install.composition();
        assert_eq!(composition.len(), 6, "{composition:?}");
        for (binary, products) in &composition {
            assert_eq!(
                products,
                &[on("SLES-SAP", "16.0", &["ppc64le", "x86_64"])],
                "{binary}"
            );
        }
    }

    #[test]
    fn each_binary_lists_only_the_products_and_archs_composing_it() {
        let install = Install {
            repository: "http://x/".to_owned(),
            targets: vec![
                target("SLES-SAP", "x86_64", &["a", "b"]),
                target("SLES", "x86_64", &["a"]),
                target("SLES", "aarch64", &["a"]),
            ],
            test_platforms: Vec::new(),
            no_targets: None,
            not_composed: None,
        };
        let composition = install.composition();
        assert_eq!(
            composition["a"],
            [
                on("SLES", "16.0", &["aarch64", "x86_64"]),
                on("SLES-SAP", "16.0", &["x86_64"]),
            ]
        );
        assert_eq!(composition["b"], [on("SLES-SAP", "16.0", &["x86_64"])]);
        assert_eq!(composition.len(), 2);
    }

    #[test]
    fn two_versions_of_one_product_stay_apart() {
        let install = Install {
            repository: "http://x/".to_owned(),
            targets: vec![
                target_at("SLE-Product-SLES", "15-SP6", "x86_64", &["a"]),
                target_at("SLE-Product-SLES", "16.0", "aarch64", &["a", "b"]),
            ],
            test_platforms: Vec::new(),
            no_targets: None,
            not_composed: None,
        };
        let composition = install.composition();
        assert_eq!(
            composition["a"],
            [
                on("SLE-Product-SLES", "15-SP6", &["x86_64"]),
                on("SLE-Product-SLES", "16.0", &["aarch64"]),
            ]
        );
        assert_eq!(
            composition["b"],
            [on("SLE-Product-SLES", "16.0", &["aarch64"])]
        );
    }
}
