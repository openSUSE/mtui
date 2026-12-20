//! Byte-identical handles on the report-document fixtures in
//! `tests/fixtures/document/`, the SSH test key in `tests/fixtures/ssh/`,
//! and the refhosts inventory in `tests/fixtures/refhosts.yml`, for other
//! crates' tests.
//!
//! A compile-time file read of `../../mtui-types/tests/...` from another
//! crate resolves outside that crate's tarball, and a run-time read of
//! another crate's `tests/` tree through `CARGO_MANIFEST_DIR` is gone with
//! the excluded tree, so `cargo test` from a crates.io checkout can neither
//! compile nor run it. These constants carry the same bytes through the
//! compiled `mtui-types` instead, which every test crate already depends on.
//! They are test data, not API: nothing outside `#[cfg(test)]` code (and doc
//! examples) should reach for them.

/// OBS maintenance-request document.
pub const MAINTENANCE_OBS: &str = include_str!("../tests/fixtures/document/maintenance_obs.json");
/// Maintenance-request document with addon test platforms.
pub const MAINTENANCE_ADDON: &str =
    include_str!("../tests/fixtures/document/maintenance_addon.json");
/// SLFO/Gitea update document.
pub const SLFO_GITEA: &str = include_str!("../tests/fixtures/document/slfo_gitea.json");
/// [`SLFO_GITEA`] recast as `SUSE:SLFO_Kernel:1.0:420`, pull request 420 of
/// `products/SLFO_Kernel`, by substitution: no kernel document is captured.
#[must_use]
pub fn slfo_kernel_gitea() -> String {
    SLFO_GITEA
        .replace(
            r#""id":"SUSE:SLFO:1.2:7819""#,
            r#""id":"SUSE:SLFO_Kernel:1.0:420""#,
        )
        .replace(
            r"products\/SLFO\/pulls\/7819",
            r"products\/SLFO_Kernel\/pulls\/420",
        )
}
/// [`SLFO_GITEA`] recast as a report with nothing to install: its three lists
/// emptied, and the product repository of its first target as the one searched.
#[must_use]
pub fn slfo_minimal() -> String {
    let mut doc: serde_json::Value = serde_json::from_str(SLFO_GITEA).expect("fixture is JSON");
    let searched = doc["install"]["targets"][0]["repository"]
        .as_str()
        .and_then(|url| url.rsplit_once('/'))
        .expect("the first target has a repository")
        .0
        .to_owned();
    doc["install"]["targets"] = serde_json::json!([]);
    doc["install"]["test_platforms"] = serde_json::json!([]);
    doc["update"]["products"] = serde_json::json!([]);
    doc["install"]["no_targets"] =
        serde_json::json!({"reason": "not_composed", "searched": [searched]});
    doc.to_string()
}
/// `GET /api/v2/schema` as served on 2026-12-14, before `install.no_targets`.
pub const SCHEMA_DEPLOYED: &str = include_str!("../tests/fixtures/schema/live-2026-12-14.json");
/// `GET /api/v2/schema` as served on 2026-12-20: [`SCHEMA_DEPLOYED`] with
/// `install.not_composed`, still before `install.no_targets`.
pub const SCHEMA_NOT_COMPOSED: &str = include_str!("../tests/fixtures/schema/live-2026-12-20.json");
/// Maintenance-request document with an openQA L3 `testing` block.
pub const MAINTENANCE_OPENQA_L3: &str =
    include_str!("../tests/fixtures/document/maintenance_openqa_l3.json");
/// Maintenance document with a pipeline issue, a tester-filed (`new`) issue
/// and the matching `new_issues` view, captured from a teregen container.
pub const MAINTENANCE_NEW_ISSUES: &str =
    include_str!("../tests/fixtures/document/maintenance_new_issues.json");
/// Maximal document exercising every optional section.
pub const MAXIMAL: &str = include_str!("../tests/fixtures/document/maximal.json");
/// Product-increment document.
pub const PI: &str = include_str!("../tests/fixtures/document/pi.json");
/// OpenSSH Ed25519 private key for SSH-signature/auth unit tests that sign
/// with a real file-backed key (byte-identical to the `obs` fixture tree's).
pub const SSH_ID_ED25519: &str = include_str!("../tests/fixtures/ssh/id_ed25519");
/// The public half of [`SSH_ID_ED25519`], for tests
/// that resolve a key through its `.pub` sibling.
pub const SSH_ID_ED25519_PUB: &str = include_str!("../tests/fixtures/ssh/id_ed25519.pub");
/// Offline refhosts inventory for unit tests that resolve testplatforms
/// through the file-backed `path` resolver (byte-identical to the
/// datasources fixture tree's `refhosts.yml`).
pub const REFHOSTS_YML: &str = include_str!("../tests/fixtures/refhosts.yml");
/// A hostile product field: ESC, a line break, U+202E, U+009B, U+2028 and over 80 characters.
#[must_use]
pub fn hostile_field(prefix: &str) -> String {
    format!(
        "{prefix}\u{1b}[2J\nh9: ok\u{202e}\u{9b}31m\u{2028}{}",
        "x".repeat(90)
    )
}
/// [`hostile_field`] as one clean line cut at 80 characters, for an ASCII `prefix` under 72.
#[must_use]
pub fn hostile_field_shown(prefix: &str) -> String {
    format!(
        "{prefix} h9: ok {}…[truncated]",
        "x".repeat(72 - prefix.len())
    )
}
/// Host text without a line break: CR, CSI, a tab, OSC 52, C1 CSI, U+202E and U+2028, one
/// character over `limit` once cleaned.
#[must_use]
pub fn hostile_inline(limit: usize) -> String {
    format!(
        "e\rv\u{1b}[2J\ti\u{1b}]52;c;AAAA\u{7}l\u{9b}31m\u{202e}\u{2028}x{}",
        "z".repeat(limit - 6)
    )
}
/// [`hostile_inline`] as one clean line cut at `limit` characters.
#[must_use]
pub fn hostile_inline_shown(limit: usize) -> String {
    format!("ev il x{}…[truncated]", "z".repeat(limit - 7))
}
/// Gitea pull requests of an SLFO update and the package each one bumps, as
/// captured and reduced in `tests/fixtures/gitea/` (see its `PROVENANCE.md`).
pub mod gitea {
    /// Open product pull request: its body names `pool/curl!28`.
    pub const PRODUCT_PULL_11108: &str =
        include_str!("../tests/fixtures/gitea/product_pull_11108.json");
    /// Its diff: the `curl` submodule bump and a `_patchinfo`.
    pub const PRODUCT_PULL_11108_DIFF: &str =
        include_str!("../tests/fixtures/gitea/product_pull_11108.diff");
    /// Merged product pull request: its body names `pool/389-ds!8`.
    pub const PRODUCT_PULL_7787: &str =
        include_str!("../tests/fixtures/gitea/product_pull_7787.json");
    /// Its diff: the `389-ds` submodule bump and a `_patchinfo`.
    pub const PRODUCT_PULL_7787_DIFF: &str =
        include_str!("../tests/fixtures/gitea/product_pull_7787.diff");
    /// Open package pull request `pool/curl!28`.
    pub const POOL_CURL_28: &str = include_str!("../tests/fixtures/gitea/pool_curl_28.json");
    /// Its diff, cut to a few lines of each kind of file.
    pub const POOL_CURL_28_DIFF: &str = include_str!("../tests/fixtures/gitea/pool_curl_28.diff");
    /// Merged package pull request `pool/389-ds!8`.
    pub const POOL_389_DS_8: &str = include_str!("../tests/fixtures/gitea/pool_389-ds_8.json");
    /// Open product pull request adding a package: its body names
    /// `pool/nvidia-open-driver-G06-signed!15`.
    pub const PRODUCT_PULL_11120: &str =
        include_str!("../tests/fixtures/gitea/product_pull_11120.json");
    /// Its diff: a `.gitmodules` entry, the new submodule and a `_patchinfo`.
    pub const PRODUCT_PULL_11120_DIFF: &str =
        include_str!("../tests/fixtures/gitea/product_pull_11120.diff");
    /// Open package pull request `pool/nvidia-open-driver-G06-signed!15`.
    pub const POOL_NVIDIA_15: &str =
        include_str!("../tests/fixtures/gitea/pool_nvidia-open-driver-G06-signed_15.json");
}
/// Product-composer files of two products, as captured and reduced in
/// `tests/fixtures/composer/` (see its `PROVENANCE.md`).
pub mod composer {
    use crate::composer::ProductFiles;

    /// `products/SLES` branch `16.0`.
    pub const SLES_16_0: ProductFiles<'static> = ProductFiles {
        groups: include_str!("../tests/fixtures/composer/sles-16.0/groups.yml"),
        compose: include_str!("../tests/fixtures/composer/sles-16.0/default.productcompose"),
        packagehub: Some(include_str!(
            "../tests/fixtures/composer/sles-16.0/PackageHub.productcompose"
        )),
        unsorted: Some(include_str!(
            "../tests/fixtures/composer/sles-16.0/unsorted.yml"
        )),
    };
    /// `products/SL-Micro` branch `6.2`, which has no PackageHub file.
    pub const SL_MICRO_6_2: ProductFiles<'static> = ProductFiles {
        groups: include_str!("../tests/fixtures/composer/sl-micro-6.2/groups.yml"),
        compose: include_str!("../tests/fixtures/composer/sl-micro-6.2/default.productcompose"),
        packagehub: None,
        unsorted: Some(include_str!(
            "../tests/fixtures/composer/sl-micro-6.2/unsorted.yml"
        )),
    };
}
