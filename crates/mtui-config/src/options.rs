//! Typed configuration options and their defaults.
//!
//! The on-disk format is **sectioned TOML** (`[mtui]`, `[connection]`,
//! `[refhosts]`, `[url]`, `[qem_dashboard]`, `[teregen]`, `[openqa]`,
//! `[target]`, `[gitea]`, `[composer]`, `[slack]`, `[report]`, `[lock]`, `[mcp]`, `[obs]`); `RawConfig`
//! mirrors it for serde, [`Config`] is the flattened, fully-typed view the rest
//! of the workspace consumes. Every serde field defaults, so an empty or
//! partial document deserialises into all-defaults. Scalar defaults are values
//! operators rely on, pinned by the tests below; the rationale for the ones
//! that need one is on the [`Config`] field.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use serde::Deserialize;
use serde::de::{self, Deserializer};

use crate::notice::{ConfigNotice, ConfigSource};
use crate::paths::expanduser;

/// TLS certificate-verification policy for outbound HTTP.
///
/// `[mtui] ssl_verify` accepts three shapes: a native boolean; a boolean
/// *spelling* string (`"yes"`, `"no"`, `"on"`, `"off"`, `"1"`, `"0"`, `"true"`,
/// `"false"`, case-insensitive); or any other string, a path to a custom CA
/// bundle/certificate (`ssl_verify = "/my/own/cert.pem"`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SslVerify {
    /// Verify certificates against the system trust store (the default).
    #[default]
    Enabled,
    /// Skip certificate verification entirely.
    Disabled,
    /// Verify against the CA bundle / certificate at this path.
    CaBundle(PathBuf),
}

impl SslVerify {
    /// Coerce a raw string value: a recognised boolean spelling maps to
    /// [`Enabled`](Self::Enabled) / [`Disabled`](Self::Disabled), anything else
    /// is a CA bundle path.
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        let token = raw.trim();
        match token.to_ascii_lowercase().as_str() {
            "1" | "yes" | "true" | "on" => Self::Enabled,
            "0" | "no" | "false" | "off" => Self::Disabled,
            _ => Self::CaBundle(PathBuf::from(token)),
        }
    }

    /// Map a native boolean to the enabled/disabled variants.
    #[must_use]
    fn from_bool(verify: bool) -> Self {
        if verify {
            Self::Enabled
        } else {
            Self::Disabled
        }
    }
}

impl<'de> Deserialize<'de> for SslVerify {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct SslVerifyVisitor;

        impl de::Visitor<'_> for SslVerifyVisitor {
            type Value = SslVerify;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a boolean, or a string (boolean spelling or a path to a CA bundle)")
            }

            fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(SslVerify::from_bool(v))
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(SslVerify::parse(v))
            }
        }

        deserializer.deserialize_any(SslVerifyVisitor)
    }
}

// -- Parse-time validators. ---------------------------------------------------
//
// A failing value is logged at ERROR and falls back to that option's default in
// `Config::from_raw` (per-option, never hard-failing). The typed `u64`/`usize`
// fields already reject non-numeric and negative literals at TOML deserialise
// time, so the positive-int guard reduces to rejecting `0`.

/// Whether `v` is an `owner/repo` path: two non-empty segments of ASCII
/// letters, digits, `-`, `_` and `.`, neither of them `.` or `..`.
#[must_use]
pub fn is_repo_path(v: &str) -> bool {
    let segment = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    matches!(v.split_once('/'), Some((owner, repo)) if segment(owner) && segment(repo))
}

/// A product repository branch on the Gitea server whose product-composer
/// files route an SLFO codestream's binaries, written `owner/repo#branch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposerProduct {
    /// `owner/repo`.
    pub repo: String,
    /// The branch.
    pub branch: String,
}

impl ComposerProduct {
    /// Parse `owner/repo#branch`; `None` unless the repository is an
    /// `owner/repo` and the branch a non-empty run of `[A-Za-z0-9._-]` that
    /// does not start with `.`.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let (repo, branch) = raw.split_once('#')?;
        (is_repo_path(repo) && is_ref_word(branch)).then(|| Self {
            repo: repo.to_owned(),
            branch: branch.to_owned(),
        })
    }
}

impl fmt::Display for ComposerProduct {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}#{}", self.repo, self.branch)
    }
}

fn is_ref_word(v: &str) -> bool {
    !v.is_empty()
        && !v.starts_with('.')
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// The codestream -> product repositories table mtui ships with.
fn default_composer_products() -> BTreeMap<String, Vec<ComposerProduct>> {
    [
        ("1.1", &["products/SL-Micro#6.1"][..]),
        ("1.2", &["products/SLES#16.0", "products/SL-Micro#6.2"][..]),
        ("1.3", &["products/SLES#16.1"][..]),
    ]
    .into_iter()
    .map(|(codestream, products)| {
        let products = products
            .iter()
            .map(|p| ComposerProduct::parse(p).expect("default composer product is valid"))
            .collect();
        (codestream.to_owned(), products)
    })
    .collect()
}

/// `value` parsed when every codestream and product in it is valid, else
/// `default`, logged. A codestream follows the rule of a branch.
fn validated_composer_products(
    value: Option<BTreeMap<String, Vec<String>>>,
    default: BTreeMap<String, Vec<ComposerProduct>>,
) -> BTreeMap<String, Vec<ComposerProduct>> {
    let Some(raw) = value else {
        return default;
    };
    let parsed: Option<BTreeMap<_, _>> = raw
        .iter()
        .map(|(codestream, products)| {
            let products: Option<Vec<_>> =
                products.iter().map(|p| ComposerProduct::parse(p)).collect();
            is_ref_word(codestream).then_some((codestream.clone(), products?))
        })
        .collect();
    parsed.unwrap_or_else(|| {
        tracing::error!(
            option = "composer_products",
            "expected codestream = [\"owner/repo#branch\", ...]; using default"
        );
        default
    })
}

/// `value` when it is empty or an `owner/repo`, else `default`, logged.
fn validated_repo(value: Option<String>, option: &str, default: String) -> String {
    match value {
        Some(v) if v.is_empty() || is_repo_path(&v) => v,
        Some(v) => {
            tracing::error!(
                option,
                value = %v.escape_debug(),
                "expected owner/repo; using default"
            );
            default
        }
        None => default,
    }
}

/// Validate an `http(s)` endpoint URL: an `http`/`https` scheme, a non-empty
/// host, and a numeric port if one is present.
///
/// Deliberately lenient (a split-based check, not full RFC 3986) — it rejects a
/// bad value like `https://openqa.suse.de:44e3` while accepting
/// exotic-yet-usable forms.
fn validate_base_url(raw: &str) -> bool {
    let token = raw.trim();
    let Some((scheme, rest)) = token.split_once("://") else {
        return false;
    };
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") {
        return false;
    }
    // Authority is everything up to the first `/`, `?`, or `#`.
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    // Strip optional `user[:pass]@` userinfo.
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    if host_port.is_empty() {
        return false;
    }
    // IPv6 literal: `[..]` optionally followed by `:port`.
    if let Some(after_bracket) = host_port.strip_prefix('[') {
        let Some((host, tail)) = after_bracket.split_once(']') else {
            return false; // unclosed IPv6 bracket
        };
        if host.is_empty() {
            return false;
        }
        return match tail.strip_prefix(':') {
            None if tail.is_empty() => true,
            None => false, // junk after `]` that is not a `:port`
            Some(port) => is_numeric_port(port),
        };
    }
    // Regular host: split off a trailing `:port`, if any.
    match host_port.rsplit_once(':') {
        Some((host, port)) => !host.is_empty() && is_numeric_port(port),
        None => true,
    }
}

/// A port is valid when non-empty, all ASCII digits, and parses as `u16`.
fn is_numeric_port(port: &str) -> bool {
    !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok()
}

/// Validate `[mtui] install_logs` as a single relative directory name: it is
/// joined per update as `template_dir / <rrid> / install_logs`, so an empty,
/// absolute, separator-containing or `.`/`..` value would crash or silently
/// escape the base path.
fn is_relative_dir_name(raw: &str) -> bool {
    let token = raw.trim();
    !token.is_empty()
        && !token.contains('/')
        && !std::path::Path::new(token).is_absolute()
        && token != "."
        && token != ".."
}

/// Reads `[target] protected_packages` leniently; see [`lenient_package_list`].
fn lenient_protected_packages<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    lenient_package_list(deserializer, "protected_packages")
}

/// Reads `[target] required_packages` leniently; see [`lenient_package_list`].
fn lenient_required_packages<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    lenient_package_list(deserializer, "required_packages")
}

/// Reads a `[target]` package-name list leniently, at parse time so the file
/// merge only ever sees a usable list: `None` (keep the earlier file's list)
/// for a non-array value or an array with no valid name, while `[]` clears it.
fn lenient_package_list<'de, D>(
    deserializer: D,
    option: &'static str,
) -> Result<Option<Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    let toml::Value::Array(entries) = toml::Value::deserialize(deserializer)? else {
        tracing::error!(
            option,
            "expected an array of package names; ignoring the option"
        );
        return Ok(None);
    };
    let had_entries = !entries.is_empty();
    let names: Vec<String> = entries
        .into_iter()
        .filter_map(|entry| {
            let Some(name) = entry.as_str().map(str::trim) else {
                tracing::error!(
                    option,
                    entry = %entry,
                    "expected a package name string; dropping the entry"
                );
                return None;
            };
            if name.is_empty() {
                tracing::error!(option, "empty package name; dropping the entry");
                return None;
            }
            // rpm's ALLOWED_CHARS_NAME: a version constraint, capability or glob never matches.
            if !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || ".-_+%{}".contains(c))
            {
                tracing::error!(
                    option,
                    entry = name,
                    "expected one exact package name; dropping the entry"
                );
                return None;
            }
            Some(name.to_owned())
        })
        .collect();
    if had_entries && names.is_empty() {
        tracing::error!(option, "no valid package name; keeping the earlier list");
        return Ok(None);
    }
    Ok(Some(names))
}

/// Reads `[lint] accepted_gap_arches` leniently, at parse time like the package
/// lists: `None` for a non-array value or an array with no valid arch, while
/// `[]` clears it.
fn lenient_arch_list<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    const OPTION: &str = "accepted_gap_arches";
    let toml::Value::Array(entries) = toml::Value::deserialize(deserializer)? else {
        tracing::error!(
            option = OPTION,
            "expected an array of architectures; ignoring the option"
        );
        return Ok(None);
    };
    let had_entries = !entries.is_empty();
    let arches: Vec<String> = entries
        .into_iter()
        .filter_map(|entry| {
            let arch = entry.as_str().map(str::trim).unwrap_or_default();
            if arch.is_empty() || !arch.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                tracing::error!(option = OPTION, entry = %entry, "expected an architecture name; dropping the entry");
                return None;
            }
            Some(arch.to_ascii_lowercase())
        })
        .collect();
    if had_entries && arches.is_empty() {
        tracing::error!(
            option = OPTION,
            "no valid architecture; keeping the earlier list"
        );
        return Ok(None);
    }
    Ok(Some(arches))
}

/// Floor under a non-zero `[mcp] audit_log_max_bytes`.
///
/// Below about one record the sink rotates on every append and the audit trail
/// is gone. `0` ("unbounded") is not floored.
const MIN_MCP_AUDIT_LOG_MAX_BYTES: u64 = 4096;

/// The default `[lock] lease_age`, in seconds; also the lease length a process
/// with leasing off assumes when it judges another process's lease.
pub const DEFAULT_LOCK_LEASE_AGE: u64 = 900;

/// Floor under a non-zero `[lock] lease_age`, so the renewal cadence (a fifth
/// of it) stays above a few seconds.
const MIN_LEASE_AGE: u64 = 60;

/// Ceiling on `[mcp] shutdown_timeout`: the host-close budget every other
/// teardown gets.
const MAX_MCP_SHUTDOWN_TIMEOUT: u64 = 45;

// -- Serde section structs (mirror the TOML tables) --------------------------

/// `[mtui]` table.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct MtuiSection {
    pub template_dir: Option<PathBuf>,
    pub user: Option<String>,
    pub install_logs: Option<PathBuf>,
    pub ssl_verify: Option<SslVerify>,
    pub keep_command_logs: Option<bool>,
}

/// `[connection]` table.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct ConnectionSection {
    pub connection_timeout: Option<u64>,
    pub connect_timeout: Option<u64>,
    pub reboot_timeout: Option<u64>,
    pub reboot_retries: Option<u64>,
    pub reboot_poll_interval: Option<u64>,
    pub max_parallel: Option<u64>,
    pub max_oqa_parallel: Option<u64>,
    pub probe_timeout: Option<u64>,
    pub ssh_strict_host_key_checking: Option<String>,
}

/// `[refhosts]` table.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct RefhostsSection {
    pub resolvers: Option<String>,
    pub https_uri: Option<String>,
    pub https_expiration: Option<u64>,
    pub path: Option<PathBuf>,
}

/// `[url]` table.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct UrlSection {
    pub bugzilla: Option<String>,
    pub testreports: Option<String>,
    pub fancy_reports: Option<String>,
}

/// `[qem_dashboard]` table — the QEM Dashboard API base URL.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct QemDashboardSection {
    pub api: Option<String>,
}

/// `[teregen]` table — the TeReGen report/queue API base URL.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct TeregenSection {
    pub api: Option<String>,
    pub api_v2: Option<String>,
}

/// `[openqa]` table — openQA instance URLs.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct OpenqaSection {
    pub openqa: Option<String>,
    pub baremetal: Option<String>,
}

/// `[target]` table.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct TargetSection {
    pub tempdir: Option<PathBuf>,
    #[serde(deserialize_with = "lenient_protected_packages")]
    pub protected_packages: Option<Vec<String>>,
    #[serde(deserialize_with = "lenient_required_packages")]
    pub required_packages: Option<Vec<String>>,
    pub min_root_free: Option<u64>,
}

/// `[gitea]` table — credentials for the Gitea PR review workflow.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct GiteaSection {
    pub token: Option<String>,
    pub url: Option<String>,
    pub pulls_repo: Option<String>,
    pub kernel_pulls_repo: Option<String>,
}

/// `[composer]` table — where SLFO binaries ship, by product-composer files.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct ComposerSection {
    #[serde(deserialize_with = "lenient_composer_products")]
    pub products: Option<BTreeMap<String, Vec<String>>>,
}

/// Reads `[composer] products` leniently, so a wrongly typed table drops this
/// key alone: `None` unless it is a table of string lists.
fn lenient_composer_products<'de, D>(
    deserializer: D,
) -> Result<Option<BTreeMap<String, Vec<String>>>, D::Error>
where
    D: Deserializer<'de>,
{
    let products = match toml::Value::deserialize(deserializer)? {
        toml::Value::Table(table) => table
            .into_iter()
            .map(|(codestream, products)| {
                let toml::Value::Array(products) = products else {
                    return None;
                };
                let products = products
                    .into_iter()
                    .map(|p| p.as_str().map(str::to_owned))
                    .collect::<Option<_>>()?;
                Some((codestream, products))
            })
            .collect::<Option<BTreeMap<_, _>>>(),
        _ => None,
    };
    if products.is_none() {
        tracing::error!(
            option = "composer_products",
            "expected a table of codestream = [\"owner/repo#branch\", ...]; ignoring the option"
        );
    }
    Ok(products)
}

/// `[slack]` table — the Slack review-request integration.
///
/// Gated twice over: `enabled` must be `true` *and* `token`/`channel` both set.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct SlackSection {
    pub enabled: Option<bool>,
    pub token: Option<String>,
    pub channel: Option<String>,
    pub api_url: Option<String>,
    pub poll_interval: Option<u64>,
    pub watch_timeout: Option<u64>,
}

/// `[report]` table — what the report document must hold before `approve`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct ReportSection {
    pub approve_check: Option<bool>,
    pub approve_override_mcp: Option<bool>,
    pub artifact_put_host_mcp: Option<bool>,
}

/// `[lint]` table — what `report_check` accepts as a stated gap.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct LintSection {
    #[serde(deserialize_with = "lenient_arch_list")]
    pub accepted_gap_arches: Option<Vec<String>>,
}

/// `[lock]` table — remote-lock behaviour on target hosts: stale-lock reaping
/// on connect and the host-arbitration pool-claim wait queue.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct LockSection {
    pub reap_stale: Option<bool>,
    pub stale_age: Option<u64>,
    pub pool_reap_stale: Option<bool>,
    pub pool_stale_age: Option<u64>,
    pub pi_autolock: Option<bool>,
    pub wait: Option<u64>,
    pub wait_poll: Option<u64>,
    pub lease_age: Option<u64>,
}

/// `[mcp]` table — `mtui-mcp` server behaviour.
///
/// `session_cap` / `session_idle_timeout` budget the http transport's
/// sessions, connection and handle alike; `profile` / `tools_allow` / `tools_deny` select the
/// exposed tool surface (the two list keys are TOML string arrays).
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct McpSection {
    pub max_output_bytes: Option<usize>,
    pub max_input_bytes: Option<usize>,
    pub max_request_bytes: Option<usize>,
    pub max_active_jobs: Option<usize>,
    pub max_completed_jobs: Option<usize>,
    pub session_cap: Option<usize>,
    pub session_idle_timeout: Option<u64>,
    pub sweep_parallel: Option<usize>,
    pub shutdown_timeout: Option<u64>,
    pub profile: Option<String>,
    pub tools_allow: Option<Vec<String>>,
    pub tools_deny: Option<Vec<String>>,
    pub audit_log: Option<PathBuf>,
    pub audit_log_max_bytes: Option<u64>,
    pub put_dirs: Option<Vec<PathBuf>>,
}

/// `[obs]` table — the native OBS/IBS QAM review backend.
///
/// No secret lives here: `sshkey` names a key, it never holds one.
///
/// * `user` and `sshkey` win over the user's oscrc, which supplies the ones
///   left unset (see `mtui_datasources::obs::oscrc`) and is not read when both
///   are set.
/// * `api_url` must equal a section header in the oscrc when that is read. It
///   is located like `osc` itself (`$OSC_CONFIG` →
///   `$XDG_CONFIG_HOME/osc/oscrc` → `~/.oscrc`); there is no mtui-side path
///   option.
/// * `request_timeout` is a **coarse** budget checked *between* a native
///   operation's HTTP calls, not a mid-call hard kill.
/// * `write_timeout` is the read timeout of a single state-changing call.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct ObsSection {
    pub api_url: Option<String>,
    pub user: Option<String>,
    pub sshkey: Option<String>,
    pub request_timeout: Option<u64>,
    pub write_timeout: Option<u64>,
}

/// Raw, deserialised view of a single TOML document. Every field is optional, so
/// a partial file leaves absent options untouched during the merge and the
/// flattening into [`Config`] applies defaults last.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct RawConfig {
    pub mtui: MtuiSection,
    pub connection: ConnectionSection,
    pub refhosts: RefhostsSection,
    pub url: UrlSection,
    pub qem_dashboard: QemDashboardSection,
    pub teregen: TeregenSection,
    pub openqa: OpenqaSection,
    pub target: TargetSection,
    pub gitea: GiteaSection,
    pub composer: ComposerSection,
    pub slack: SlackSection,
    pub report: ReportSection,
    pub lint: LintSection,
    pub lock: LockSection,
    pub mcp: McpSection,
    pub obs: ObsSection,
}

impl RawConfig {
    /// Merge `other` on top of `self`: any option **set** in `other` wins.
    pub(crate) fn merge(&mut self, other: RawConfig) {
        macro_rules! take {
            ($sec:ident, $field:ident) => {
                if other.$sec.$field.is_some() {
                    self.$sec.$field = other.$sec.$field;
                }
            };
        }
        take!(mtui, template_dir);
        take!(mtui, user);
        take!(mtui, install_logs);
        take!(mtui, ssl_verify);
        take!(mtui, keep_command_logs);
        take!(connection, connection_timeout);
        take!(connection, connect_timeout);
        take!(connection, reboot_timeout);
        take!(connection, reboot_retries);
        take!(connection, reboot_poll_interval);
        take!(connection, max_parallel);
        take!(connection, max_oqa_parallel);
        take!(connection, probe_timeout);
        take!(connection, ssh_strict_host_key_checking);
        take!(refhosts, resolvers);
        take!(refhosts, https_uri);
        take!(refhosts, https_expiration);
        take!(refhosts, path);
        take!(url, bugzilla);
        take!(url, testreports);
        take!(url, fancy_reports);
        take!(qem_dashboard, api);
        take!(teregen, api);
        take!(teregen, api_v2);
        take!(openqa, openqa);
        take!(openqa, baremetal);
        take!(target, tempdir);
        take!(target, protected_packages);
        take!(target, required_packages);
        take!(target, min_root_free);
        take!(gitea, token);
        take!(gitea, url);
        take!(gitea, pulls_repo);
        take!(gitea, kernel_pulls_repo);
        take!(composer, products);
        take!(slack, enabled);
        take!(slack, token);
        take!(slack, channel);
        take!(slack, api_url);
        take!(slack, poll_interval);
        take!(slack, watch_timeout);
        take!(report, approve_check);
        take!(report, approve_override_mcp);
        take!(report, artifact_put_host_mcp);
        take!(lint, accepted_gap_arches);
        take!(lock, reap_stale);
        take!(lock, stale_age);
        take!(lock, pool_reap_stale);
        take!(lock, pool_stale_age);
        take!(lock, pi_autolock);
        take!(lock, wait);
        take!(lock, wait_poll);
        take!(lock, lease_age);
        take!(mcp, max_output_bytes);
        take!(mcp, max_input_bytes);
        take!(mcp, max_request_bytes);
        take!(mcp, max_active_jobs);
        take!(mcp, max_completed_jobs);
        take!(mcp, session_cap);
        take!(mcp, session_idle_timeout);
        take!(mcp, sweep_parallel);
        take!(mcp, shutdown_timeout);
        take!(mcp, profile);
        take!(mcp, tools_allow);
        take!(mcp, tools_deny);
        take!(mcp, audit_log);
        take!(mcp, audit_log_max_bytes);
        take!(mcp, put_dirs);
        take!(obs, api_url);
        take!(obs, user);
        take!(obs, sshkey);
        take!(obs, request_timeout);
        take!(obs, write_timeout);
    }
}

/// Fully-typed configuration consumed by the rest of the workspace.
///
/// Construct via [`Config::load`](crate::Config::load) (file/env/defaults) or
/// [`Config::default`]. Path-typed options have `~` expanded via `expanduser`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Config {
    // [mtui]
    /// Directory holding checked-out test-report templates.
    pub template_dir: PathBuf,
    /// User name attributed to this session (locks, logs).
    pub session_user: String,
    /// Directory where install logs are written.
    pub install_logs: PathBuf,
    /// TLS verification policy for outbound HTTP.
    pub ssl_verify: SslVerify,
    /// Whether the binaries set [`command_log_dir`](Self::command_log_dir).
    pub keep_command_logs: bool,

    // [connection]
    /// SSH per-command no-output timeout, in seconds; the connect handshake is
    /// bounded by [`connect_timeout`](Self::connect_timeout) instead.
    pub connection_timeout: u64,
    /// SSH connect handshake budget (TCP connect, banner, auth), in seconds.
    /// Tighter than [`connection_timeout`](Self::connection_timeout) so a dead
    /// host leaves a batch quickly; also bounds each SFTP per-op timeout.
    pub connect_timeout: u64,
    /// Backoff base (seconds) for post-reboot reconnect retries; sleeps grow as
    /// `2*(reboot_timeout + 5*count)` after the first probe.
    pub reboot_timeout: u64,
    /// Number of post-reboot reconnect attempts beyond the first probe.
    pub reboot_retries: u64,
    /// Seconds between post-reboot redials once `reboot_timeout` has elapsed;
    /// `0` keeps the growing `reboot_timeout` backoff. Bounded by the same total
    /// wait as that backoff.
    pub reboot_poll_interval: u64,
    /// Maximum number of hosts to fan out to concurrently (SSH command, SFTP,
    /// lock-probe and connect batches), capping peak sockets/tasks/RSS and remote
    /// load; serial-host semantics are unaffected. `0` falls back to the default.
    pub max_parallel: u64,
    /// Maximum concurrent openQA/QAM HTTP requests in the oqa-search overview
    /// (per-version, group×version and per-log fan-out). Kept below
    /// [`Self::max_parallel`] to stay polite toward the shared hosts.
    pub max_oqa_parallel: u64,
    /// Wall-clock budget, in seconds, for a whole `list_refhosts --free`
    /// probe; hosts not read by then are reported `unknown`.
    pub probe_timeout: u64,
    /// SSH host-key checking policy (`auto_add`, `warn`, `reject`).
    pub ssh_strict_host_key_checking: String,

    // [refhosts]
    /// Comma-separated ordered list of refhosts resolvers.
    pub refhosts_resolvers: String,
    /// HTTPS URI of the refhosts database.
    pub refhosts_https_uri: String,
    /// Seconds before a cached refhosts HTTPS fetch is considered stale.
    pub refhosts_https_expiration: u64,
    /// Local filesystem path to a refhosts database. Per-user by design: the
    /// default is under `~/.local/share`, with no system-wide location.
    pub refhosts_path: PathBuf,

    // [url]
    /// Bugzilla base URL.
    pub bugzilla_url: String,
    /// Test-reports base URL.
    pub reports_url: String,
    /// "Fancy" reports base URL.
    pub fancy_reports_url: String,

    // [qem_dashboard]
    /// QEM Dashboard API base URL.
    pub qem_dashboard_api: String,

    // [teregen]
    /// TeReGen report/queue API base URL.
    pub teregen_api: String,
    /// TeReGen v2 report/queue API base URL (the JSON-document read path).
    pub teregen_api_v2: String,

    // [openqa]
    /// openQA instance URL.
    pub openqa_instance: String,
    /// Baremetal openQA instance URL.
    pub openqa_instance_baremetal: String,

    // [gitea]
    /// API token for the Gitea PR review workflow. Empty by default; the Gitea
    /// connector refuses to build without it.
    pub gitea_token: String,
    /// Trusted Gitea origin (scheme/host/port) the
    /// [`gitea_token`](Self::gitea_token) may be sent to; a metadata-supplied PR
    /// URL pointing anywhere else is refused. Defaults to the internal SUSE
    /// Gitea (`https://src.suse.de`) serving SLFO; point it elsewhere (e.g.
    /// `https://src.opensuse.org`) for other instances.
    pub gitea_url: String,
    /// The `owner/repo` on [`gitea_url`](Self::gitea_url) whose open pull
    /// requests `updates --live` lists to find the ones TeReGen has not
    /// ingested. Empty by default: the list is not read.
    pub gitea_pulls_repo: String,
    /// The `owner/repo` on [`gitea_url`](Self::gitea_url) whose open pull
    /// requests `updates --live` lists as its second untracked list, the
    /// kernel queue (`products/SLFO_Kernel`). Empty by default: not read.
    pub gitea_kernel_pulls_repo: String,

    // [composer]
    /// SLFO codestream (`1.2`) -> the product repository branches on
    /// [`gitea_url`](Self::gitea_url) whose product-composer files say where
    /// its binaries ship (`review_state --route`). A codestream absent or
    /// mapped to none has no data. Changes with product releases, hence
    /// configuration.
    pub composer_products: BTreeMap<String, Vec<ComposerProduct>>,

    // [slack]
    /// Whether the Slack review-request integration is available at all. Opt-in,
    /// so an unconfigured mtui never posts: `request_review` refuses and says why.
    pub slack_enabled: bool,
    /// Bot token for the Slack Web API (scopes: `chat:write`, `reactions:read`,
    /// `channels:history`). Empty by default; `request_review` refuses without it.
    pub slack_token: String,
    /// Channel the review request is posted to (an ID such as `C01234567` or a
    /// `#name`). Empty by default; `request_review` refuses without it.
    pub slack_channel: String,
    /// Trusted Slack API origin the [`slack_token`](Self::slack_token) may be
    /// sent to: aiming it elsewhere is an explicit, auditable act, not something
    /// a checked-out template can influence. Defaults to `https://slack.com/api`;
    /// overridable mainly for a mock server.
    pub slack_api_url: String,
    /// Seconds between reaction polls while watching a review request; the
    /// default stays well inside Slack's ~50 requests/minute tier-3 limit.
    pub slack_poll_interval: u64,
    /// Seconds a `request_review` watch runs before giving up.
    pub slack_watch_timeout: u64,

    // [target]
    /// Remote scratch directory on target hosts.
    pub target_tempdir: PathBuf,
    /// Package names the removal guard protects on top of its built-in list,
    /// matched exactly.
    pub target_protected_packages: Vec<String>,
    /// Package names `check_hosts` requires on every host on top of its core
    /// set, matched exactly.
    pub target_required_packages: Vec<String>,
    /// Free space (MiB) on `/` below which `check_hosts` fails the host;
    /// `0` never fails it.
    pub target_min_root_free: u64,

    // [report]
    /// Whether `approve` refuses while TeReGen's copy of the report document
    /// has a `report_check` error. Opt-in.
    pub report_approve_check: bool,
    /// Whether an MCP session may pass `approve --override`. Opt-in.
    pub report_approve_override_mcp: bool,
    /// Whether an MCP session may attach a reference host's file with
    /// `report_artifact_put`. Opt-in.
    pub report_artifact_put_host_mcp: bool,

    // [lint]
    /// Architectures whose test-platform slots `report_check` reports as a
    /// note, not a warning, when no install check or stated gap covers them.
    pub lint_accepted_gap_arches: Vec<String>,

    // [lock]
    /// On connect, and while [`lock_wait`](Self::lock_wait) queues for a busy lock,
    /// force-remove a pre-existing remote lock older than
    /// [`lock_stale_age`](Self::lock_stale_age) seconds regardless of owner, unless
    /// its lease is live. Unless [`lock_lease_age`](Self::lock_lease_age) is `0`, an
    /// expired lease of another process of the same user is removed whatever its age.
    pub lock_reap_stale: bool,
    /// Age (seconds) beyond which a remote lock is considered stale and reapable.
    /// A value of `0` disables reaping by age.
    pub lock_stale_age: u64,
    /// On a pool claim attempt, force-remove a pre-existing pool-claim lock older
    /// than [`pool_stale_age`](Self::pool_stale_age) seconds regardless of owner,
    /// unless its lease is live. Unless [`lock_lease_age`](Self::lock_lease_age) is
    /// `0`, an expired lease of another process of the same user is removed whatever
    /// its age. When off, this process reaps no claim: one orphaned by an uncatchable
    /// exit (SIGKILL / panic / power loss) stays held until its user claims for the
    /// same RRID again, an `unlock` or a reboot removes it, or another process reaps it.
    pub pool_reap_stale: bool,
    /// Age (seconds) beyond which a pool-claim lock is considered stale and
    /// reapable. A value of `0` disables pool-claim reaping by age.
    pub pool_stale_age: u64,
    /// When testing a Product Increment (PI), lock each reference host as it
    /// connects while the report is loaded, released on unload/quit.
    pub lock_pi_autolock: bool,
    /// Host-arbitration pool-claim queueing budget, in seconds. `0` (the
    /// default) fails fast on a busy host.
    pub lock_wait: u64,
    /// Poll interval (seconds) while waiting for a busy pool lock to free.
    pub lock_wait_poll: u64,
    /// Lease length (seconds) of the remote locks this process holds: renewed
    /// every fifth of it, and expired once the lockfile has not been renewed
    /// for longer, by the host's clock. `0` disables leasing; `1`–`59` read as
    /// `60`.
    pub lock_lease_age: u64,

    // [mcp]
    /// Upper bound (bytes) on a single `mtui-mcp` tool result, truncated at the
    /// tail with a notice so one large result (a fan-out `run`) cannot dwarf the
    /// client's context. `0` disables the cap. Default 100_000.
    pub mcp_max_output_bytes: usize,
    /// Upper bound (bytes) on input the MCP server reads into memory: a
    /// `report_file_read` call, a `get` read (per host), and a `put` payload.
    /// Unlike `mcp_max_output_bytes` this bounds the *source* read, so a huge
    /// file cannot exhaust memory while a caller pages through it via
    /// `offset`/`limit`; reads past it truncate with a notice, while a `put`
    /// payload over it is refused. `0` disables the cap. Default 10_000_000.
    pub mcp_max_input_bytes: usize,
    /// Upper bound (bytes) on an inbound HTTP request body the `--transport http`
    /// MCP server buffers before rejecting it (413), so an unauthenticated
    /// pre-session request cannot be buffered until memory exhaustion. `0`
    /// disables mtui's limit entirely (`DefaultBodyLimit::disable()`), removing
    /// even axum's implicit 2 MB floor. Default 10_000_000.
    pub mcp_max_request_bytes: usize,
    /// Ceiling on concurrent (running) background jobs one `mtui-mcp` session
    /// may hold (DoS guard); an exceeding `start`/`start_jobs` is rejected
    /// *before* any worker is spawned. `0` disables the cap. Default 16.
    pub mcp_max_active_jobs: usize,
    /// Ceiling on retained *terminal* (done/failed/cancelled) background-job
    /// records per session, evicted oldest-finished-first; running jobs never.
    /// `0` disables the cap. Default 128.
    pub mcp_max_completed_jobs: usize,
    /// Ceiling on concurrent sessions under `--transport http`, legacy
    /// connections and `session_open` handle sessions together (DoS guard),
    /// enforced by `mtui_mcp::provider::SessionRegistry::track`. Default 32.
    pub mcp_session_cap: usize,
    /// Seconds of inactivity after which an idle http session is swept; a `0`
    /// in the file is rejected for the default. Also pins the rmcp streamable-HTTP session
    /// keep-alive (`serve_http`), whose own 300s default would otherwise drop
    /// idle sessions mid-conversation. Default 14400 (4h).
    pub mcp_session_idle_timeout: u64,
    /// Max stale sessions the idle sweeper tears down concurrently per cycle
    /// (each bounded by the per-session disconnect timeout): avoids a
    /// host-teardown thundering herd on mass eviction while keeping sweep latency
    /// ~independent of stale-session count. Default 4.
    pub mcp_sweep_parallel: usize,
    /// Seconds a server shutdown (stdin EOF, `SIGINT`, `SIGTERM`, `SIGHUP`)
    /// may spend stopping running jobs and calls and tearing down every
    /// session's hosts, in `1..=45`. Default 8, below the 10 s stop grace of
    /// podman and docker.
    pub mcp_shutdown_timeout: u64,
    /// Tool-surface profile the `mtui-mcp` server exposes: `"full"` (default,
    /// every synthesised tool) or `"core"` (the curated everyday subset — see
    /// `mtui_mcp::profiles`). An unknown name falls back to `full` with a warning.
    pub mcp_profile: String,
    /// Extra tool names to keep on top of the profile (only those actually
    /// registered are added). Layered before `mcp_tools_deny`.
    pub mcp_tools_allow: Vec<String>,
    /// Tool names to remove regardless of profile/allow (deny wins last).
    pub mcp_tools_deny: Vec<String>,
    /// Durable JSONL audit sink for `mtui-mcp` tool calls (an `intent` plus an
    /// outcome record for a tool without `readOnlyHint`, an outcome alone for a
    /// read-only one, plus a terminal record per background job). Unset (the
    /// default) disables auditing.
    pub mcp_audit_log: Option<PathBuf>,
    /// Size (bytes) at which `mcp_audit_log` rotates to `<path>.1`, keeping
    /// five generations; the oldest is discarded. `0` disables rotation, which
    /// makes bounding the sink the operator's job; any other value below 4096
    /// is raised to it with a warning. Rotation never blocks the dispatch worker
    /// or refuses a call. Default 268435456 (256 MiB).
    pub mcp_audit_log_max_bytes: u64,
    /// Opt-in allowlist for the MCP `put` tool's `source` argument: directories
    /// on the `mtui-mcp` server host whose files `put` may upload without the
    /// bytes passing through the call. Entries are absolute (a leading `~` is
    /// expanded); an empty or relative entry is dropped with an error. Empty
    /// (the default) disables `source`. List only directories that nobody but
    /// the operator can write to.
    pub mcp_put_dirs: Vec<PathBuf>,

    // [obs]
    /// The OBS/IBS API URL the native QAM review backend acts against; must
    /// equal a section header in the user's oscrc when that is read. Default
    /// `https://api.suse.de`.
    pub obs_api_url: String,
    /// The OBS login, trimmed. `None` (the default, and a blank value) takes it
    /// from the oscrc.
    pub obs_user: Option<String>,
    /// The key that signs for the OBS login, trimmed: a file name under
    /// `~/.ssh`, a path, or an ssh-agent key's `SHA256:…` fingerprint, as in the
    /// oscrc. `None` (the default, and a blank value) takes it from the oscrc.
    pub obs_sshkey: Option<String>,
    /// Coarse wall-clock budget (seconds) for a whole native OBS operation,
    /// checked *between* its HTTP calls; it also bounds the retries of a
    /// timed-out review accept/decline. Default 600.
    pub obs_request_timeout: u64,
    /// Read timeout (seconds) of one state-changing OBS call (review
    /// accept/decline, assign, comment); reads keep the shared 30 s. Default 120.
    pub obs_write_timeout: u64,

    /// Directory the command logs are kept in, one `<RRID>.jsonl` per update.
    /// Not a config key: the binaries set it to `command_logs` in the data directory,
    /// and `None` (the default) keeps logs in memory only.
    pub command_log_dir: Option<PathBuf>,

    /// What loading the files ignored: an unknown key or table (named, never
    /// its value) and an unread legacy `~/.mtuirc`. `config show` prints them.
    pub notices: Vec<ConfigNotice>,

    /// Which file is in use, for hints naming where to set an option.
    pub source: ConfigSource,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            template_dir: std::env::var_os("TEMPLATE_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(".")),
            session_user: std::env::var("USER")
                .or_else(|_| std::env::var("LOGNAME"))
                .unwrap_or_else(|_| "unknown".to_owned()),
            install_logs: PathBuf::from("install_logs"),
            ssl_verify: SslVerify::Enabled,
            keep_command_logs: true,
            connection_timeout: 300,
            connect_timeout: 60,
            reboot_timeout: 10,
            reboot_retries: 10,
            reboot_poll_interval: 0,
            max_parallel: 50,
            max_oqa_parallel: 8,
            probe_timeout: 30,
            ssh_strict_host_key_checking: "auto_add".to_owned(),
            refhosts_resolvers: "https,path".to_owned(),
            refhosts_https_uri: "https://qam.suse.de/refhosts/refhosts.yml".to_owned(),
            refhosts_https_expiration: 3600 * 12,
            refhosts_path: expanduser(&PathBuf::from("~/.local/share/refdb/refhosts.yml")),
            bugzilla_url: "https://bugzilla.suse.com".to_owned(),
            reports_url: "https://qam.suse.de/testreports".to_owned(),
            fancy_reports_url: "https://qam.suse.de/reports".to_owned(),
            qem_dashboard_api: "https://dashboard.qam.suse.de/api".to_owned(),
            teregen_api: "https://qam.suse.de/api/v1".to_owned(),
            teregen_api_v2: "https://qam.suse.de/api/v2".to_owned(),
            openqa_instance: "https://openqa.suse.de".to_owned(),
            openqa_instance_baremetal: "http://openqa.qam.suse.cz".to_owned(),
            gitea_token: String::new(),
            gitea_url: "https://src.suse.de".to_owned(),
            gitea_pulls_repo: String::new(),
            gitea_kernel_pulls_repo: String::new(),
            composer_products: default_composer_products(),
            slack_enabled: false,
            slack_token: String::new(),
            slack_channel: String::new(),
            slack_api_url: "https://slack.com/api".to_owned(),
            slack_poll_interval: 120,
            slack_watch_timeout: 3600,
            report_approve_check: false,
            report_approve_override_mcp: false,
            report_artifact_put_host_mcp: false,
            lint_accepted_gap_arches: Vec::new(),
            target_tempdir: PathBuf::from("/tmp"),
            target_protected_packages: Vec::new(),
            target_required_packages: Vec::new(),
            target_min_root_free: 1024,
            lock_reap_stale: true,
            lock_stale_age: 86400,
            pool_reap_stale: true,
            pool_stale_age: 86400,
            lock_pi_autolock: true,
            lock_wait: 0,
            lock_wait_poll: 15,
            lock_lease_age: DEFAULT_LOCK_LEASE_AGE,
            mcp_max_output_bytes: 100_000,
            mcp_max_input_bytes: 10_000_000,
            mcp_max_request_bytes: 10_000_000,
            mcp_max_active_jobs: 16,
            mcp_max_completed_jobs: 128,
            mcp_session_cap: 32,
            mcp_session_idle_timeout: 14_400,
            mcp_sweep_parallel: 4,
            mcp_shutdown_timeout: 8,
            mcp_profile: "full".to_owned(),
            mcp_tools_allow: Vec::new(),
            mcp_tools_deny: Vec::new(),
            mcp_audit_log: None,
            mcp_audit_log_max_bytes: 256 * 1024 * 1024,
            mcp_put_dirs: Vec::new(),
            obs_api_url: "https://api.suse.de".to_owned(),
            obs_user: None,
            obs_sshkey: None,
            obs_request_timeout: 600,
            obs_write_timeout: 120,
            command_log_dir: None,
            notices: Vec::new(),
            source: ConfigSource::default(),
        }
    }
}

impl Config {
    /// Flatten a merged [`RawConfig`], applying defaults for absent options and
    /// expanding `~` in path options.
    pub(crate) fn from_raw(raw: RawConfig) -> Self {
        let d = Config::default();
        let non_blank = |value: String| {
            let value = value.trim();
            (!value.is_empty()).then(|| value.to_owned())
        };

        // Per-field validation falling back to the default (logged at ERROR):
        // one invalid value never invalidates the rest of the file.
        macro_rules! validated_url {
            ($opt:expr, $field:literal, $default:expr) => {
                match $opt {
                    Some(v) if validate_base_url(&v) => v,
                    Some(v) => {
                        tracing::error!(
                            option = $field,
                            value = %mtui_types::url_redaction::sanitize_url(&v),
                            "invalid endpoint URL (need http(s):// with a host and, if given, a numeric port); using default"
                        );
                        $default
                    }
                    None => $default,
                }
            };
        }
        macro_rules! validated_positive {
            ($opt:expr, $field:literal, $default:expr) => {
                match $opt {
                    Some(0) => {
                        tracing::error!(
                            option = $field,
                            value = 0,
                            "expected a positive integer greater than 0; using default"
                        );
                        $default
                    }
                    Some(v) => v,
                    None => $default,
                }
            };
        }

        Self {
            template_dir: raw
                .mtui
                .template_dir
                .map_or(d.template_dir, |p| expanduser(&p)),
            session_user: raw.mtui.user.unwrap_or(d.session_user),
            install_logs: match raw.mtui.install_logs {
                Some(p) if is_relative_dir_name(&p.to_string_lossy()) => p,
                Some(p) => {
                    tracing::error!(
                        option = "install_logs",
                        value = %p.display(),
                        "expected a single relative directory name without a path separator (e.g. install_logs); using default"
                    );
                    d.install_logs
                }
                None => d.install_logs,
            },
            ssl_verify: raw.mtui.ssl_verify.unwrap_or(d.ssl_verify),
            keep_command_logs: raw.mtui.keep_command_logs.unwrap_or(d.keep_command_logs),
            connection_timeout: validated_positive!(
                raw.connection.connection_timeout,
                "connection_timeout",
                d.connection_timeout
            ),
            connect_timeout: validated_positive!(
                raw.connection.connect_timeout,
                "connect_timeout",
                d.connect_timeout
            ),
            reboot_timeout: validated_positive!(
                raw.connection.reboot_timeout,
                "reboot_timeout",
                d.reboot_timeout
            ),
            reboot_retries: validated_positive!(
                raw.connection.reboot_retries,
                "reboot_retries",
                d.reboot_retries
            ),
            reboot_poll_interval: raw
                .connection
                .reboot_poll_interval
                .unwrap_or(d.reboot_poll_interval),
            max_parallel: validated_positive!(
                raw.connection.max_parallel,
                "max_parallel",
                d.max_parallel
            ),
            max_oqa_parallel: validated_positive!(
                raw.connection.max_oqa_parallel,
                "max_oqa_parallel",
                d.max_oqa_parallel
            ),
            probe_timeout: validated_positive!(
                raw.connection.probe_timeout,
                "probe_timeout",
                d.probe_timeout
            ),
            ssh_strict_host_key_checking: raw
                .connection
                .ssh_strict_host_key_checking
                .unwrap_or(d.ssh_strict_host_key_checking),
            refhosts_resolvers: raw.refhosts.resolvers.unwrap_or(d.refhosts_resolvers),
            refhosts_https_uri: validated_url!(
                raw.refhosts.https_uri,
                "refhosts_https_uri",
                d.refhosts_https_uri
            ),
            refhosts_https_expiration: validated_positive!(
                raw.refhosts.https_expiration,
                "refhosts_https_expiration",
                d.refhosts_https_expiration
            ),
            refhosts_path: raw
                .refhosts
                .path
                .map_or(d.refhosts_path, |p| expanduser(&p)),
            bugzilla_url: raw.url.bugzilla.unwrap_or(d.bugzilla_url),
            reports_url: raw.url.testreports.unwrap_or(d.reports_url),
            fancy_reports_url: raw.url.fancy_reports.unwrap_or(d.fancy_reports_url),
            qem_dashboard_api: validated_url!(
                raw.qem_dashboard.api,
                "qem_dashboard_api",
                d.qem_dashboard_api
            ),
            teregen_api: validated_url!(raw.teregen.api, "teregen_api", d.teregen_api),
            teregen_api_v2: validated_url!(raw.teregen.api_v2, "teregen_api_v2", d.teregen_api_v2),
            openqa_instance: validated_url!(
                raw.openqa.openqa,
                "openqa_instance",
                d.openqa_instance
            ),
            openqa_instance_baremetal: validated_url!(
                raw.openqa.baremetal,
                "openqa_instance_baremetal",
                d.openqa_instance_baremetal
            ),
            gitea_token: raw.gitea.token.unwrap_or(d.gitea_token),
            gitea_url: validated_url!(raw.gitea.url, "gitea_url", d.gitea_url),
            gitea_pulls_repo: validated_repo(
                raw.gitea.pulls_repo,
                "gitea_pulls_repo",
                d.gitea_pulls_repo,
            ),
            gitea_kernel_pulls_repo: validated_repo(
                raw.gitea.kernel_pulls_repo,
                "gitea_kernel_pulls_repo",
                d.gitea_kernel_pulls_repo,
            ),
            composer_products: validated_composer_products(
                raw.composer.products,
                d.composer_products,
            ),

            slack_enabled: raw.slack.enabled.unwrap_or(d.slack_enabled),
            slack_token: raw.slack.token.unwrap_or(d.slack_token),
            slack_channel: raw.slack.channel.unwrap_or(d.slack_channel),
            slack_api_url: validated_url!(raw.slack.api_url, "slack_api_url", d.slack_api_url),
            slack_poll_interval: validated_positive!(
                raw.slack.poll_interval,
                "slack_poll_interval",
                d.slack_poll_interval
            ),
            slack_watch_timeout: validated_positive!(
                raw.slack.watch_timeout,
                "slack_watch_timeout",
                d.slack_watch_timeout
            ),
            report_approve_check: raw.report.approve_check.unwrap_or(d.report_approve_check),
            report_approve_override_mcp: raw
                .report
                .approve_override_mcp
                .unwrap_or(d.report_approve_override_mcp),
            report_artifact_put_host_mcp: raw
                .report
                .artifact_put_host_mcp
                .unwrap_or(d.report_artifact_put_host_mcp),
            lint_accepted_gap_arches: raw
                .lint
                .accepted_gap_arches
                .unwrap_or(d.lint_accepted_gap_arches),
            target_tempdir: raw
                .target
                .tempdir
                .map_or(d.target_tempdir, |p| expanduser(&p)),
            target_protected_packages: raw
                .target
                .protected_packages
                .unwrap_or(d.target_protected_packages),
            target_required_packages: raw
                .target
                .required_packages
                .unwrap_or(d.target_required_packages),
            target_min_root_free: raw.target.min_root_free.unwrap_or(d.target_min_root_free),
            lock_reap_stale: raw.lock.reap_stale.unwrap_or(d.lock_reap_stale),
            lock_stale_age: raw.lock.stale_age.unwrap_or(d.lock_stale_age),
            pool_reap_stale: raw.lock.pool_reap_stale.unwrap_or(d.pool_reap_stale),
            pool_stale_age: raw.lock.pool_stale_age.unwrap_or(d.pool_stale_age),
            lock_pi_autolock: raw.lock.pi_autolock.unwrap_or(d.lock_pi_autolock),
            lock_wait: raw.lock.wait.unwrap_or(d.lock_wait),
            lock_wait_poll: validated_positive!(
                raw.lock.wait_poll,
                "lock_wait_poll",
                d.lock_wait_poll
            ),
            lock_lease_age: match raw.lock.lease_age.unwrap_or(d.lock_lease_age) {
                0 => 0,
                secs => secs.max(MIN_LEASE_AGE),
            },
            mcp_max_output_bytes: raw.mcp.max_output_bytes.unwrap_or(d.mcp_max_output_bytes),
            mcp_max_input_bytes: raw.mcp.max_input_bytes.unwrap_or(d.mcp_max_input_bytes),
            mcp_max_request_bytes: raw.mcp.max_request_bytes.unwrap_or(d.mcp_max_request_bytes),
            mcp_max_active_jobs: raw.mcp.max_active_jobs.unwrap_or(d.mcp_max_active_jobs),
            mcp_max_completed_jobs: raw
                .mcp
                .max_completed_jobs
                .unwrap_or(d.mcp_max_completed_jobs),
            mcp_session_cap: validated_positive!(
                raw.mcp.session_cap,
                "mcp_session_cap",
                d.mcp_session_cap
            ),
            mcp_session_idle_timeout: validated_positive!(
                raw.mcp.session_idle_timeout,
                "mcp_session_idle_timeout",
                d.mcp_session_idle_timeout
            ),
            mcp_sweep_parallel: validated_positive!(
                raw.mcp.sweep_parallel,
                "mcp_sweep_parallel",
                d.mcp_sweep_parallel
            ),
            mcp_shutdown_timeout: match validated_positive!(
                raw.mcp.shutdown_timeout,
                "mcp_shutdown_timeout",
                d.mcp_shutdown_timeout
            ) {
                secs if secs > MAX_MCP_SHUTDOWN_TIMEOUT => {
                    tracing::warn!(
                        option = "shutdown_timeout",
                        value = secs,
                        ceiling = MAX_MCP_SHUTDOWN_TIMEOUT,
                        "shutdown budget is above the ceiling; lowering it"
                    );
                    MAX_MCP_SHUTDOWN_TIMEOUT
                }
                secs => secs,
            },
            mcp_profile: raw.mcp.profile.unwrap_or(d.mcp_profile),
            mcp_tools_allow: raw.mcp.tools_allow.unwrap_or(d.mcp_tools_allow),
            mcp_tools_deny: raw.mcp.tools_deny.unwrap_or(d.mcp_tools_deny),
            mcp_audit_log: match raw.mcp.audit_log {
                Some(p) if p.as_os_str().is_empty() => {
                    tracing::error!(
                        option = "audit_log",
                        "expected a file path for the MCP audit sink; using default (auditing off)"
                    );
                    None
                }
                Some(p) => Some(expanduser(&p)),
                None => None,
            },
            // Not `validated_positive!`: `0` is the documented "unbounded"
            // setting here, exactly as it is for the sibling `max_*` caps. Any
            // other too-small value is raised rather than rejected — the intent
            // ("keep it small") is clear, and honouring it literally would
            // rotate the trail away.
            mcp_audit_log_max_bytes: match raw.mcp.audit_log_max_bytes {
                Some(bytes) if bytes > 0 && bytes < MIN_MCP_AUDIT_LOG_MAX_BYTES => {
                    tracing::warn!(
                        option = "audit_log_max_bytes",
                        value = bytes,
                        floor = MIN_MCP_AUDIT_LOG_MAX_BYTES,
                        "audit sink cap is below the floor; raising it"
                    );
                    MIN_MCP_AUDIT_LOG_MAX_BYTES
                }
                Some(bytes) => bytes,
                None => d.mcp_audit_log_max_bytes,
            },
            mcp_put_dirs: raw
                .mcp
                .put_dirs
                .map(|dirs| {
                    dirs.iter()
                        .map(|p| expanduser(p))
                        .filter(|p| {
                            let ok = p.is_absolute();
                            if !ok {
                                tracing::error!(
                                    option = "put_dirs",
                                    "expected an absolute directory path; dropping the entry"
                                );
                            }
                            ok
                        })
                        .collect()
                })
                .unwrap_or(d.mcp_put_dirs),
            obs_api_url: validated_url!(raw.obs.api_url, "obs_api_url", d.obs_api_url),
            obs_user: raw.obs.user.and_then(non_blank),
            obs_sshkey: raw.obs.sshkey.and_then(non_blank),
            obs_request_timeout: validated_positive!(
                raw.obs.request_timeout,
                "obs_request_timeout",
                d.obs_request_timeout
            ),
            obs_write_timeout: validated_positive!(
                raw.obs.write_timeout,
                "obs_write_timeout",
                d.obs_write_timeout
            ),
            command_log_dir: d.command_log_dir,
            notices: d.notices,
            source: d.source,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn default_scalars_are_pinned() {
        let c = Config::default();
        assert_eq!(c.connection_timeout, 300);
        assert_eq!(c.connect_timeout, 60);
        assert_eq!(c.reboot_timeout, 10);
        assert_eq!(c.reboot_retries, 10);
        assert_eq!(c.reboot_poll_interval, 0);
        assert_eq!(c.max_parallel, 50);
        assert_eq!(c.max_oqa_parallel, 8);
        assert_eq!(c.refhosts_https_expiration, 3600 * 12);
        assert_eq!(c.ssl_verify, SslVerify::Enabled);
        assert_eq!(c.ssh_strict_host_key_checking, "auto_add");
        assert_eq!(c.refhosts_resolvers, "https,path");
        assert_eq!(c.bugzilla_url, "https://bugzilla.suse.com");
        assert_eq!(c.reports_url, "https://qam.suse.de/testreports");
        assert_eq!(c.fancy_reports_url, "https://qam.suse.de/reports");
        assert_eq!(
            c.refhosts_https_uri,
            "https://qam.suse.de/refhosts/refhosts.yml"
        );
        if let Some(base) = directories::BaseDirs::new() {
            assert_eq!(
                c.refhosts_path,
                base.home_dir().join(".local/share/refdb/refhosts.yml")
            );
        }
        assert_eq!(c.install_logs, PathBuf::from("install_logs"));
        assert_eq!(c.target_tempdir, PathBuf::from("/tmp"));
        assert!(c.lock_reap_stale);
        assert_eq!(c.lock_stale_age, 86400);
        // Pool-claim reaping defaults match the operation lock's.
        assert!(c.pool_reap_stale);
        assert_eq!(c.pool_stale_age, 86400);
        assert!(c.lock_pi_autolock);
        assert_eq!(c.lock_wait, 0);
        assert_eq!(c.lock_wait_poll, 15);
        assert_eq!(c.qem_dashboard_api, "https://dashboard.qam.suse.de/api");
        assert_eq!(c.teregen_api, "https://qam.suse.de/api/v1");
        assert_eq!(c.teregen_api_v2, "https://qam.suse.de/api/v2");
        assert_eq!(c.openqa_instance, "https://openqa.suse.de");
        assert_eq!(c.openqa_instance_baremetal, "http://openqa.qam.suse.cz");
        assert_eq!(c.obs_api_url, "https://api.suse.de");
        assert_eq!(c.obs_request_timeout, 600);
        assert_eq!(c.obs_write_timeout, 120);
    }

    #[test]
    fn obs_section_parses_and_overrides() {
        let raw: RawConfig = toml::from_str(
            r#"
            [obs]
            api_url = "https://api.opensuse.org"
            request_timeout = 90
            write_timeout = 300
            "#,
        )
        .unwrap();
        let c = Config::from_raw(raw);
        assert_eq!(c.obs_api_url, "https://api.opensuse.org");
        assert_eq!(c.obs_request_timeout, 90);
        assert_eq!(c.obs_write_timeout, 300);
    }

    #[test]
    fn obs_section_partial_keeps_defaults() {
        let raw: RawConfig = toml::from_str("[obs]\nrequest_timeout = 90\n").unwrap();
        let c = Config::from_raw(raw);
        assert_eq!(c.obs_request_timeout, 90);
        assert_eq!(c.obs_api_url, "https://api.suse.de");
    }

    #[test]
    fn obs_login_keys_are_trimmed_and_blank_is_unset() {
        let login = |toml: &str| {
            let c = Config::from_raw(toml::from_str(toml).unwrap());
            (c.obs_user, c.obs_sshkey)
        };
        assert_eq!(login("[obs]\nrequest_timeout = 90\n"), (None, None));
        assert_eq!(
            login("[obs]\nuser = \"\"\nsshkey = \" \\t\"\n"),
            (None, None)
        );
        assert_eq!(
            login("[obs]\nuser = \" bob \"\nsshkey = \" id_ed25519 \"\n"),
            (Some("bob".to_owned()), Some("id_ed25519".to_owned()))
        );
    }

    #[test]
    fn obs_invalid_url_and_zero_timeout_fall_back() {
        let raw: RawConfig = toml::from_str(
            r#"
            [obs]
            api_url = "not-a-url"
            request_timeout = 0
            write_timeout = 0
            "#,
        )
        .unwrap();
        let c = Config::from_raw(raw);
        let d = Config::default();
        assert_eq!(c.obs_api_url, d.obs_api_url);
        assert_eq!(c.obs_request_timeout, d.obs_request_timeout);
        assert_eq!(c.obs_write_timeout, d.obs_write_timeout);
    }

    #[test]
    fn explicit_http_dashboard_api_is_kept() {
        let raw: RawConfig = toml::from_str(
            r#"
            [qem_dashboard]
            api = "http://dashboard.qam.suse.de/api"
            "#,
        )
        .unwrap();
        let c = Config::from_raw(raw);
        assert_eq!(c.qem_dashboard_api, "http://dashboard.qam.suse.de/api");
    }

    #[test]
    fn openqa_teregen_dashboard_sections_override_defaults() {
        let raw: RawConfig = toml::from_str(
            r#"
            [qem_dashboard]
            api = "http://dash.local/api"
            [teregen]
            api = "http://tere.local/api/v1"
            api_v2 = "http://tere.local/api/v2"
            [openqa]
            openqa = "http://oqa.local"
            baremetal = "http://oqa-bm.local"
            "#,
        )
        .unwrap();
        let c = Config::from_raw(raw);
        assert_eq!(c.qem_dashboard_api, "http://dash.local/api");
        assert_eq!(c.teregen_api, "http://tere.local/api/v1");
        assert_eq!(c.teregen_api_v2, "http://tere.local/api/v2");
        assert_eq!(c.openqa_instance, "http://oqa.local");
        assert_eq!(c.openqa_instance_baremetal, "http://oqa-bm.local");
    }

    #[test]
    fn teregen_api_v2_invalid_url_falls_back_to_default() {
        let raw: RawConfig = toml::from_str("[teregen]\napi_v2 = \"not-a-url\"\n").unwrap();
        assert_eq!(
            Config::from_raw(raw).teregen_api_v2,
            "https://qam.suse.de/api/v2"
        );
    }

    /// The level and every field of every event emitted by `f` on this thread.
    /// Installed globally: see `mtui-datasources/tests/log_capture.rs` for why.
    pub(crate) fn capture_fields(f: impl FnOnce()) -> String {
        use std::cell::RefCell;
        use std::fmt::Write as _;
        use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

        thread_local! {
            static SINK: RefCell<Option<String>> = const { RefCell::new(None) };
        }
        struct Fields<'a>(&'a mut String);
        impl tracing::field::Visit for Fields<'_> {
            fn record_debug(&mut self, f: &tracing::field::Field, v: &dyn std::fmt::Debug) {
                let _ = write!(self.0, "{}={v:?} ", f.name());
            }
        }
        struct Capture;
        impl<S: tracing::Subscriber> Layer<S> for Capture {
            fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
                SINK.with(|s| {
                    if let Some(buf) = s.borrow_mut().as_mut() {
                        let _ = write!(buf, "level={} ", event.metadata().level());
                        event.record(&mut Fields(buf));
                    }
                });
            }
        }
        static ONCE: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        ONCE.get_or_init(|| {
            let _ = tracing::subscriber::set_global_default(
                tracing_subscriber::registry::Registry::default().with(Capture),
            );
        });
        SINK.with(|s| *s.borrow_mut() = Some(String::new()));
        f();
        SINK.with(|s| s.borrow_mut().take()).unwrap_or_default()
    }

    #[test]
    fn rejected_url_is_logged_without_its_userinfo() {
        let raw: RawConfig =
            toml::from_str("[gitea]\nurl = \"https://bot:s3cret@src.example:44e3\"\n").unwrap();
        let logs = capture_fields(|| {
            Config::from_raw(raw);
        });
        assert!(
            logs.contains("src.example:44e3"),
            "nothing captured: {logs}"
        );
        assert!(!logs.contains("s3cret") && !logs.contains("bot:"), "{logs}");
    }

    #[test]
    fn gitea_pulls_repo_defaults_empty_and_refuses_a_non_repo() {
        assert_eq!(Config::default().gitea_pulls_repo, "");
        let raw: RawConfig = toml::from_str("[gitea]\npulls_repo = \"products/SLFO\"\n").unwrap();
        assert_eq!(Config::from_raw(raw).gitea_pulls_repo, "products/SLFO");
        for bad in ["SLFO", "a/b/c", "../x", "a/", "o/r?x=1", "o/r s"] {
            let raw: RawConfig =
                toml::from_str(&format!("[gitea]\npulls_repo = \"{bad}\"\n")).unwrap();
            assert_eq!(Config::from_raw(raw).gitea_pulls_repo, "", "{bad}");
        }
    }

    #[test]
    fn composer_products_parse_and_refuse_a_bad_table_whole() {
        let products = |toml: &str| {
            let raw: RawConfig = toml::from_str(&format!("[composer.products]\n{toml}\n")).unwrap();
            Config::from_raw(raw).composer_products
        };
        let ok = products(r#""1.2" = ["products/SLES#16.0"]"#);
        assert_eq!(ok.len(), 1);
        assert_eq!(ok["1.2"][0].to_string(), "products/SLES#16.0");
        for bad in [
            r#""1.2" = ["products/SLES"]"#,
            r#""1.2" = ["products/SLES#"]"#,
            r#""1.2" = ["products/SLES#../x"]"#,
            r#""1.2" = ["products/SLES#.x"]"#,
            r#""1.2" = ["SLES#16.0"]"#,
            r#""../1.2" = ["products/SLES#16.0"]"#,
            r#"".2" = ["products/SLES#16.0"]"#,
            "\"1.2\" = [\"products/SLES#16.0\"]\n\"1.3\" = [\"x\"]",
        ] {
            assert_eq!(products(bad), default_composer_products(), "{bad}");
        }
    }

    /// A wrongly typed table drops that key alone, never the file.
    #[test]
    fn a_wrongly_typed_composer_table_keeps_the_rest_of_the_file() {
        for bad in [
            "products = []",
            "products = \"products/SLES#16.0\"",
            "products = { \"1.2\" = \"products/SLES#16.0\" }",
            "products = { \"1.2\" = [1] }",
        ] {
            let raw: RawConfig = toml::from_str(&format!(
                "[gitea]\npulls_repo = \"products/SLFO\"\n[composer]\n{bad}\n"
            ))
            .unwrap_or_else(|e| panic!("{bad}: {e}"));
            let config = Config::from_raw(raw);
            assert_eq!(config.gitea_pulls_repo, "products/SLFO", "{bad}");
            assert_eq!(
                config.composer_products,
                default_composer_products(),
                "{bad}"
            );
        }
    }

    #[test]
    fn gitea_kernel_pulls_repo_defaults_empty_and_refuses_a_non_repo() {
        assert_eq!(Config::default().gitea_kernel_pulls_repo, "");
        let raw: RawConfig =
            toml::from_str("[gitea]\nkernel_pulls_repo = \"products/SLFO_Kernel\"\n").unwrap();
        let config = Config::from_raw(raw);
        assert_eq!(config.gitea_kernel_pulls_repo, "products/SLFO_Kernel");
        assert_eq!(config.gitea_pulls_repo, "");
        for bad in ["SLFO_Kernel", "a/b/c", "../x", "a/", "o/r?x=1", "o/r s"] {
            let raw: RawConfig =
                toml::from_str(&format!("[gitea]\nkernel_pulls_repo = \"{bad}\"\n")).unwrap();
            assert_eq!(Config::from_raw(raw).gitea_kernel_pulls_repo, "", "{bad}");
        }
    }

    #[test]
    fn gitea_token_defaults_empty_and_parses() {
        assert_eq!(Config::default().gitea_token, "");
        let raw: RawConfig = toml::from_str("[gitea]\ntoken = \"abc123\"\n").unwrap();
        assert_eq!(Config::from_raw(raw).gitea_token, "abc123");
    }

    #[test]
    fn gitea_url_defaults_to_src_suse_de_and_parses() {
        assert_eq!(Config::default().gitea_url, "https://src.suse.de");
        let raw: RawConfig =
            toml::from_str("[gitea]\nurl = \"https://src.opensuse.org\"\n").unwrap();
        assert_eq!(Config::from_raw(raw).gitea_url, "https://src.opensuse.org");
        // A malformed value falls back to the default (lenient loading).
        let bad: RawConfig = toml::from_str("[gitea]\nurl = \"not a url\"\n").unwrap();
        assert_eq!(Config::from_raw(bad).gitea_url, "https://src.suse.de");
    }

    #[test]
    fn the_approve_check_is_off_until_explicitly_enabled() {
        assert!(!Config::default().report_approve_check);
        let raw: RawConfig = toml::from_str("[report]\napprove_check = true\n").unwrap();
        let mut merged = RawConfig::default();
        merged.merge(raw);
        assert!(Config::from_raw(merged).report_approve_check);
    }

    #[test]
    fn the_mcp_override_is_off_until_explicitly_enabled() {
        assert!(!Config::default().report_approve_override_mcp);
        let raw: RawConfig = toml::from_str("[report]\napprove_override_mcp = true\n").unwrap();
        let mut merged = RawConfig::default();
        merged.merge(raw);
        assert!(Config::from_raw(merged).report_approve_override_mcp);
    }

    #[test]
    fn the_mcp_host_attachment_is_off_until_explicitly_enabled() {
        assert!(!Config::default().report_artifact_put_host_mcp);
        let raw: RawConfig = toml::from_str("[report]\nartifact_put_host_mcp = true\n").unwrap();
        let mut merged = RawConfig::default();
        merged.merge(raw);
        assert!(Config::from_raw(merged).report_artifact_put_host_mcp);
    }

    #[test]
    fn slack_is_off_until_explicitly_enabled() {
        let d = Config::default();
        assert!(!d.slack_enabled);
        assert_eq!(d.slack_token, "");
        assert_eq!(d.slack_channel, "");
        assert_eq!(d.slack_api_url, "https://slack.com/api");
        assert_eq!(d.slack_poll_interval, 120);
        assert_eq!(d.slack_watch_timeout, 3600);
    }

    #[test]
    fn slack_section_parses_and_overrides() {
        let raw: RawConfig = toml::from_str(
            "[slack]\nenabled = true\ntoken = \"xoxb-abc\"\nchannel = \"#qam\"\n\
             api_url = \"https://slack.example.com/api\"\npoll_interval = 45\n\
             watch_timeout = 600\n",
        )
        .unwrap();
        let c = Config::from_raw(raw);
        assert!(c.slack_enabled);
        assert_eq!(c.slack_token, "xoxb-abc");
        assert_eq!(c.slack_channel, "#qam");
        assert_eq!(c.slack_api_url, "https://slack.example.com/api");
        assert_eq!(c.slack_poll_interval, 45);
        assert_eq!(c.slack_watch_timeout, 600);
    }

    #[test]
    fn slack_partial_keeps_defaults() {
        // Switching the integration on must not disturb the other options.
        let raw: RawConfig = toml::from_str("[slack]\nenabled = true\n").unwrap();
        let c = Config::from_raw(raw);
        assert!(c.slack_enabled);
        assert_eq!(c.slack_api_url, "https://slack.com/api");
        assert_eq!(c.slack_poll_interval, 120);
    }

    #[test]
    fn slack_invalid_values_fall_back_to_defaults() {
        // Lenient loading: a bad value is logged and defaulted, never fatal.
        let bad_url: RawConfig = toml::from_str("[slack]\napi_url = \"not a url\"\n").unwrap();
        assert_eq!(
            Config::from_raw(bad_url).slack_api_url,
            "https://slack.com/api"
        );

        // A zero poll interval would busy-loop against a rate-limited API.
        let zero_poll: RawConfig = toml::from_str("[slack]\npoll_interval = 0\n").unwrap();
        assert_eq!(Config::from_raw(zero_poll).slack_poll_interval, 120);

        // A zero timeout would mean a watch that ends before it begins.
        let zero_timeout: RawConfig = toml::from_str("[slack]\nwatch_timeout = 0\n").unwrap();
        assert_eq!(Config::from_raw(zero_timeout).slack_watch_timeout, 3600);
    }

    #[test]
    fn slack_options_survive_the_file_merge() {
        // Every field needs its own `take!` line; a forgotten one silently
        // drops that option when a per-user file overrides /etc.
        let mut base: RawConfig = toml::from_str(
            "[slack]\nenabled = true\ntoken = \"etc\"\nchannel = \"#etc\"\n\
             api_url = \"https://etc.example.com\"\npoll_interval = 10\nwatch_timeout = 20\n",
        )
        .unwrap();
        let user: RawConfig = toml::from_str(
            "[slack]\nenabled = false\ntoken = \"user\"\nchannel = \"#user\"\n\
             api_url = \"https://user.example.com\"\npoll_interval = 30\nwatch_timeout = 40\n",
        )
        .unwrap();
        base.merge(user);
        let c = Config::from_raw(base);
        assert!(!c.slack_enabled);
        assert_eq!(c.slack_token, "user");
        assert_eq!(c.slack_channel, "#user");
        assert_eq!(c.slack_api_url, "https://user.example.com");
        assert_eq!(c.slack_poll_interval, 30);
        assert_eq!(c.slack_watch_timeout, 40);
    }

    #[test]
    fn lock_section_parses_and_overrides() {
        let raw: RawConfig = toml::from_str(
            "[lock]\nreap_stale = false\nstale_age = 3600\npool_reap_stale = false\npool_stale_age = 7200\npi_autolock = false\nwait = 30\nwait_poll = 5\n",
        )
        .unwrap();
        let c = Config::from_raw(raw);
        assert!(!c.lock_reap_stale);
        assert_eq!(c.lock_stale_age, 3600);
        assert!(!c.pool_reap_stale);
        assert_eq!(c.pool_stale_age, 7200);
        assert!(!c.lock_pi_autolock);
        assert_eq!(c.lock_wait, 30);
        assert_eq!(c.lock_wait_poll, 5);
    }

    #[test]
    fn lock_lease_age_defaults_disables_and_floors() {
        assert_eq!(Config::default().lock_lease_age, 900);
        let read = |toml_text: &str| {
            Config::from_raw(toml::from_str::<RawConfig>(toml_text).unwrap()).lock_lease_age
        };
        assert_eq!(read(""), 900);
        assert_eq!(read("[lock]\nlease_age = 0\n"), 0);
        assert_eq!(read("[lock]\nlease_age = 1\n"), 60);
        assert_eq!(read("[lock]\nlease_age = 59\n"), 60);
        assert_eq!(read("[lock]\nlease_age = 60\n"), 60);
        assert_eq!(read("[lock]\nlease_age = 1200\n"), 1200);
    }

    #[test]
    fn lock_section_partial_keeps_defaults() {
        let raw: RawConfig = toml::from_str("[lock]\nwait = 45\n").unwrap();
        let c = Config::from_raw(raw);
        assert_eq!(c.lock_wait, 45);
        assert!(c.lock_reap_stale);
        assert_eq!(c.lock_stale_age, 86400);
        assert!(c.pool_reap_stale);
        assert_eq!(c.pool_stale_age, 86400);
        assert_eq!(c.lock_wait_poll, 15);
    }

    #[test]
    fn mcp_audit_log_defaults_to_unset() {
        assert_eq!(Config::default().mcp_audit_log, None);
    }

    #[test]
    fn mcp_audit_log_parses_and_survives_the_file_merge() {
        let raw: RawConfig =
            toml::from_str("[mcp]\naudit_log = \"/etc/mtui-audit.jsonl\"\n").unwrap();
        assert_eq!(
            Config::from_raw(raw).mcp_audit_log,
            Some(PathBuf::from("/etc/mtui-audit.jsonl"))
        );
        // A per-user file overrides /etc (the `take!` line in `merge`).
        let mut base: RawConfig =
            toml::from_str("[mcp]\naudit_log = \"/etc/mtui-audit.jsonl\"\n").unwrap();
        let user: RawConfig =
            toml::from_str("[mcp]\naudit_log = \"~/mtui-audit.jsonl\"\n").unwrap();
        base.merge(user);
        let c = Config::from_raw(base);
        if let Some(dirs) = directories::BaseDirs::new() {
            assert_eq!(
                c.mcp_audit_log,
                Some(dirs.home_dir().join("mtui-audit.jsonl"))
            );
        }
    }

    #[test]
    fn mcp_audit_log_max_bytes_defaults_to_256_mib() {
        assert_eq!(Config::default().mcp_audit_log_max_bytes, 268_435_456);
    }

    #[test]
    fn mcp_audit_log_max_bytes_parses_and_zero_stays_zero() {
        let raw: RawConfig = toml::from_str("[mcp]\naudit_log_max_bytes = 1048576\n").unwrap();
        assert_eq!(Config::from_raw(raw).mcp_audit_log_max_bytes, 1_048_576);
        // `0` is "unbounded", not "invalid": it must survive rather than fall
        // back to the default the way a `validated_positive!` key would.
        let raw: RawConfig = toml::from_str("[mcp]\naudit_log_max_bytes = 0\n").unwrap();
        assert_eq!(Config::from_raw(raw).mcp_audit_log_max_bytes, 0);
    }

    #[test]
    fn mcp_shutdown_timeout_falls_back_on_zero_and_clamps_at_45() {
        let budget = |toml_text: &str| {
            let raw: RawConfig = toml::from_str(toml_text).unwrap();
            Config::from_raw(raw).mcp_shutdown_timeout
        };
        assert_eq!(Config::default().mcp_shutdown_timeout, 8);
        assert_eq!(budget("[mcp]\nshutdown_timeout = 0\n"), 8);
        assert_eq!(budget("[mcp]\nshutdown_timeout = 1\n"), 1);
        assert_eq!(budget("[mcp]\nshutdown_timeout = 45\n"), 45);
        assert_eq!(budget("[mcp]\nshutdown_timeout = 46\n"), 45);
        assert_eq!(budget("[mcp]\nshutdown_timeout = 600\n"), 45);
    }

    #[test]
    fn mcp_audit_log_max_bytes_below_the_floor_is_raised() {
        // A cap under one record's worth rotates on every append, so the five
        // kept generations would hold five lines: honour the intent, not the
        // number.
        for tiny in [1_u64, 4095] {
            let raw: RawConfig =
                toml::from_str(&format!("[mcp]\naudit_log_max_bytes = {tiny}\n")).unwrap();
            assert_eq!(
                Config::from_raw(raw).mcp_audit_log_max_bytes,
                4096,
                "cap {tiny} is raised to the floor"
            );
        }
        let raw: RawConfig = toml::from_str("[mcp]\naudit_log_max_bytes = 4096\n").unwrap();
        assert_eq!(
            Config::from_raw(raw).mcp_audit_log_max_bytes,
            4096,
            "the floor itself is kept verbatim"
        );
    }

    #[test]
    fn mcp_audit_log_empty_string_falls_back_to_unset() {
        let raw: RawConfig = toml::from_str("[mcp]\naudit_log = \"\"\n").unwrap();
        assert_eq!(Config::from_raw(raw).mcp_audit_log, None);
    }

    #[test]
    fn mcp_put_dirs_defaults_to_empty() {
        assert!(Config::default().mcp_put_dirs.is_empty());
    }

    #[test]
    fn mcp_put_dirs_parses_and_survives_the_file_merge() {
        let raw: RawConfig =
            toml::from_str("[mcp]\nput_dirs = [\"/srv/a\", \"/srv/b\"]\n").unwrap();
        assert_eq!(
            Config::from_raw(raw).mcp_put_dirs,
            vec![PathBuf::from("/srv/a"), PathBuf::from("/srv/b")]
        );
        // A per-user file replaces the /etc list wholesale (the `take!` line in `merge`).
        let mut base: RawConfig = toml::from_str("[mcp]\nput_dirs = [\"/srv/a\"]\n").unwrap();
        let user: RawConfig = toml::from_str("[mcp]\nput_dirs = [\"~/uploads\"]\n").unwrap();
        base.merge(user);
        let c = Config::from_raw(base);
        if let Some(dirs) = directories::BaseDirs::new() {
            assert_eq!(c.mcp_put_dirs, vec![dirs.home_dir().join("uploads")]);
        }
    }

    #[test]
    fn mcp_put_dirs_drops_relative_and_empty_entries_keeping_siblings() {
        let raw: RawConfig =
            toml::from_str("[mcp]\nput_dirs = [\"rel/dir\", \"\", \"/srv/ok\"]\n").unwrap();
        assert_eq!(
            Config::from_raw(raw).mcp_put_dirs,
            vec![PathBuf::from("/srv/ok")]
        );
    }

    #[test]
    fn protected_packages_default_to_none_and_are_trimmed() {
        assert!(Config::default().target_protected_packages.is_empty());
        let raw: RawConfig = toml::from_str(
            "[target]\nprotected_packages = [\"  kernel-foo \", \"\", \"   \", \"netsvc\"]\n",
        )
        .unwrap();
        assert_eq!(
            Config::from_raw(raw).target_protected_packages,
            vec!["kernel-foo".to_owned(), "netsvc".to_owned()]
        );
    }

    #[test]
    fn a_malformed_protected_package_entry_drops_alone() {
        let raw: RawConfig = toml::from_str(
            "[target]\nprotected_packages = [\"ok-pkg\", 3, \"two words\", \"kernel-*\", \"x[1]\", \
             \"kernel-rt>=6.4\", \"perl(DBI)\", \"kernel-rt,kernel-64kb\"]\n\
             [connection]\nconnection_timeout = 42\n",
        )
        .unwrap();
        let c = Config::from_raw(raw);
        assert_eq!(c.target_protected_packages, vec!["ok-pkg".to_owned()]);
        assert_eq!(c.connection_timeout, 42);
    }

    #[test]
    fn a_non_array_protected_packages_is_ignored_without_dropping_the_file() {
        let raw: RawConfig = toml::from_str(
            "[target]\nprotected_packages = \"kernel-foo\"\n[connection]\nconnection_timeout = 42\n",
        )
        .unwrap();
        let c = Config::from_raw(raw);
        assert!(c.target_protected_packages.is_empty());
        assert_eq!(c.connection_timeout, 42);
    }

    /// A later file's unusable value must not cost the earlier file's names.
    #[test]
    fn a_later_bad_protected_packages_keeps_the_earlier_list() {
        for bad in ["\"kernel-foo\"", "[\"\", 3, \"a b\"]", "7"] {
            let mut merged = parse("[target]\nprotected_packages = [\"netsvc\"]\n");
            merged.merge(parse(&format!("[target]\nprotected_packages = {bad}\n")));
            assert_eq!(
                Config::from_raw(merged).target_protected_packages,
                vec!["netsvc".to_owned()],
                "{bad}"
            );
        }
        let mut cleared = parse("[target]\nprotected_packages = [\"netsvc\"]\n");
        cleared.merge(parse("[target]\nprotected_packages = []\n"));
        assert!(
            Config::from_raw(cleared)
                .target_protected_packages
                .is_empty()
        );
    }

    #[test]
    fn required_packages_are_read_like_protected_packages_and_logged_under_their_own_name() {
        assert!(Config::default().target_required_packages.is_empty());
        let logs = capture_fields(|| {
            let c = Config::from_raw(parse(
                "[target]\nrequired_packages = [\" ca-certificates \", 3, \"x*\"]\n",
            ));
            assert_eq!(
                c.target_required_packages,
                vec!["ca-certificates".to_owned()]
            );
            assert!(c.target_protected_packages.is_empty());
        });
        assert!(logs.contains("option=\"required_packages\""), "{logs}");
        assert!(!logs.contains("option=\"protected_packages\""), "{logs}");

        let mut merged = parse("[target]\nrequired_packages = [\"netsvc\"]\n");
        merged.merge(parse("[target]\nrequired_packages = \"netsvc\"\n"));
        assert_eq!(
            Config::from_raw(merged).target_required_packages,
            vec!["netsvc".to_owned()]
        );
    }

    #[test]
    fn accepted_gap_arches_default_empty_and_drop_invalid_entries() {
        assert!(Config::default().lint_accepted_gap_arches.is_empty());
        let c = Config::from_raw(parse(
            "[lint]\naccepted_gap_arches = [\" PPC64LE \", 3, \"s390x\", \"x 86\", \"\"]\n",
        ));
        assert_eq!(c.lint_accepted_gap_arches, ["ppc64le", "s390x"]);

        let mut merged = parse("[lint]\naccepted_gap_arches = [\"s390x\"]\n");
        merged.merge(parse("[lint]\naccepted_gap_arches = \"s390x\"\n"));
        assert_eq!(Config::from_raw(merged).lint_accepted_gap_arches, ["s390x"]);
        let mut merged = parse("[lint]\naccepted_gap_arches = [\"s390x\"]\n");
        merged.merge(parse("[lint]\naccepted_gap_arches = [\"?\"]\n"));
        assert_eq!(Config::from_raw(merged).lint_accepted_gap_arches, ["s390x"]);
        let mut cleared = parse("[lint]\naccepted_gap_arches = [\"s390x\"]\n");
        cleared.merge(parse("[lint]\naccepted_gap_arches = []\n"));
        assert!(
            Config::from_raw(cleared)
                .lint_accepted_gap_arches
                .is_empty()
        );
    }

    #[test]
    fn min_root_free_defaults_to_one_gib_and_accepts_zero() {
        assert_eq!(Config::default().target_min_root_free, 1024);
        let c = Config::from_raw(parse("[target]\nmin_root_free = 4096\n"));
        assert_eq!(c.target_min_root_free, 4096);
        let c = Config::from_raw(parse("[target]\nmin_root_free = 0\n"));
        assert_eq!(c.target_min_root_free, 0);
    }

    #[test]
    fn every_dropped_protected_package_is_logged() {
        let logs = capture_fields(|| {
            for value in ["[\"ok\", 3, \"\", \"a b\"]", "\"kernel-foo\"", "[\"x*\"]"] {
                Config::from_raw(parse(&format!("[target]\nprotected_packages = {value}\n")));
            }
        });
        for message in [
            "expected a package name string; dropping the entry",
            "empty package name; dropping the entry",
            "expected one exact package name; dropping the entry",
            "expected an array of package names; ignoring the option",
            "no valid package name; keeping the earlier list",
        ] {
            assert!(logs.contains(message), "{message}: {logs}");
        }
    }

    #[test]
    fn ssl_verify_boolean_spellings() {
        for t in ["1", "yes", "true", "on", "TRUE", "On", " yes "] {
            assert_eq!(SslVerify::parse(t), SslVerify::Enabled, "{t:?}");
        }
        for f in ["0", "no", "false", "off", "FALSE", "Off"] {
            assert_eq!(SslVerify::parse(f), SslVerify::Disabled, "{f:?}");
        }
    }

    #[test]
    fn ssl_verify_path_bundle() {
        assert_eq!(
            SslVerify::parse("/etc/ssl/ca.pem"),
            SslVerify::CaBundle(PathBuf::from("/etc/ssl/ca.pem"))
        );
    }

    #[test]
    fn ssl_verify_from_bool() {
        assert_eq!(SslVerify::from_bool(true), SslVerify::Enabled);
        assert_eq!(SslVerify::from_bool(false), SslVerify::Disabled);
    }

    #[test]
    fn ssl_verify_deserializes_native_bool() {
        // A native TOML boolean must disable verification, not fall back.
        let raw: RawConfig = toml::from_str("[mtui]\nssl_verify = false\n").unwrap();
        assert_eq!(raw.mtui.ssl_verify, Some(SslVerify::Disabled));

        let raw: RawConfig = toml::from_str("[mtui]\nssl_verify = true\n").unwrap();
        assert_eq!(raw.mtui.ssl_verify, Some(SslVerify::Enabled));
    }

    #[test]
    fn ssl_verify_deserializes_string_forms() {
        let raw: RawConfig = toml::from_str("[mtui]\nssl_verify = \"off\"\n").unwrap();
        assert_eq!(raw.mtui.ssl_verify, Some(SslVerify::Disabled));

        let raw: RawConfig = toml::from_str("[mtui]\nssl_verify = \"/my/own/cert.pem\"\n").unwrap();
        assert_eq!(
            raw.mtui.ssl_verify,
            Some(SslVerify::CaBundle(PathBuf::from("/my/own/cert.pem")))
        );
    }

    #[test]
    fn from_raw_applies_values_and_defaults() {
        let mut raw = RawConfig::default();
        raw.connection.connection_timeout = Some(450);
        raw.connection.connect_timeout = Some(90);
        raw.connection.reboot_timeout = Some(20);
        raw.connection.reboot_retries = Some(5);
        raw.connection.reboot_poll_interval = Some(7);
        raw.connection.max_parallel = Some(8);
        raw.connection.max_oqa_parallel = Some(3);
        raw.url.bugzilla = Some("https://bugzilla.example.com".to_owned());
        let c = Config::from_raw(raw);
        assert_eq!(c.connection_timeout, 450);
        assert_eq!(c.connect_timeout, 90);
        assert_eq!(c.reboot_timeout, 20);
        assert_eq!(c.reboot_retries, 5);
        assert_eq!(c.reboot_poll_interval, 7);
        assert_eq!(c.max_parallel, 8);
        assert_eq!(c.max_oqa_parallel, 3);
        assert_eq!(c.bugzilla_url, "https://bugzilla.example.com");
        assert_eq!(c.reports_url, "https://qam.suse.de/testreports");
    }

    #[test]
    fn merge_later_wins_on_shared_keys() {
        let mut base = RawConfig::default();
        base.connection.connection_timeout = Some(100);
        base.connection.reboot_timeout = Some(10);
        base.connection.reboot_poll_interval = Some(2);
        base.url.bugzilla = Some("base".to_owned());
        let mut over = RawConfig::default();
        over.connection.connection_timeout = Some(999);
        over.connection.reboot_timeout = Some(30);
        over.connection.reboot_poll_interval = Some(6);
        base.merge(over);
        assert_eq!(base.connection.connection_timeout, Some(999));
        assert_eq!(base.connection.reboot_timeout, Some(30));
        assert_eq!(base.connection.reboot_poll_interval, Some(6));
        assert_eq!(base.url.bugzilla.as_deref(), Some("base"));
    }

    #[test]
    fn validate_base_url_accepts_usable_forms() {
        for ok in [
            "https://openqa.suse.de",
            "http://dashboard.qam.suse.de/api",
            "https://qam.suse.de/refhosts/refhosts.yml",
            "https://openqa.suse.de:8080",
            "http://user:pass@host.example:443/path",
            "http://[::1]:9000/x",
            "https://[2001:db8::1]",
            " https://openqa.suse.de ", // trimmed
        ] {
            assert!(validate_base_url(ok), "expected valid: {ok:?}");
        }
    }

    #[test]
    fn validate_base_url_rejects_bad_forms() {
        for bad in [
            "https://openqa.suse.de:44e3", // non-numeric port (the upstream typo)
            "ftp://host.example",          // wrong scheme
            "openqa.suse.de",              // no scheme
            "https://",                    // no host
            "https:///path",               // empty authority
            "http://:8080",                // empty host with port
            "http://[::1",                 // unclosed IPv6 bracket
            "https://host:99999",          // port out of u16 range
            "",
        ] {
            assert!(!validate_base_url(bad), "expected invalid: {bad:?}");
        }
    }

    #[test]
    fn is_relative_dir_name_behaves_as_specified() {
        assert!(is_relative_dir_name("install_logs"));
        assert!(is_relative_dir_name("logs"));
        for bad in ["", "a/b", "/abs", ".", "..", "sub/dir/"] {
            assert!(!is_relative_dir_name(bad), "expected invalid: {bad:?}");
        }
    }

    #[test]
    fn invalid_url_falls_back_to_default_and_keeps_rest_of_file() {
        let raw: RawConfig = toml::from_str(
            r#"
            [openqa]
            openqa = "https://openqa.suse.de:44e3"
            baremetal = "http://oqa-bm.local"
            "#,
        )
        .unwrap();
        let c = Config::from_raw(raw);
        assert_eq!(c.openqa_instance, "https://openqa.suse.de");
        // A sibling valid option in the same file still applies.
        assert_eq!(c.openqa_instance_baremetal, "http://oqa-bm.local");
    }

    #[test]
    fn all_url_options_validate() {
        let raw: RawConfig = toml::from_str(
            r#"
            [refhosts]
            https_uri = "nope"
            [qem_dashboard]
            api = "ftp://x"
            [teregen]
            api = "://x"
            [openqa]
            openqa = "http://:1"
            baremetal = "http://host:x"
            "#,
        )
        .unwrap();
        let c = Config::from_raw(raw);
        let d = Config::default();
        assert_eq!(c.refhosts_https_uri, d.refhosts_https_uri);
        assert_eq!(c.qem_dashboard_api, d.qem_dashboard_api);
        assert_eq!(c.teregen_api, d.teregen_api);
        assert_eq!(c.openqa_instance, d.openqa_instance);
        assert_eq!(c.openqa_instance_baremetal, d.openqa_instance_baremetal);
    }

    #[test]
    fn zero_positive_int_falls_back_to_default() {
        let raw: RawConfig = toml::from_str(
            r#"
            [connection]
            connection_timeout = 0
            connect_timeout = 0
            reboot_timeout = 0
            reboot_retries = 0
            max_parallel = 0
            max_oqa_parallel = 0
            [refhosts]
            https_expiration = 0
            [lock]
            wait_poll = 0
            [mcp]
            session_cap = 0
            session_idle_timeout = 0
            sweep_parallel = 0
            "#,
        )
        .unwrap();
        let c = Config::from_raw(raw);
        let d = Config::default();
        assert_eq!(c.connection_timeout, d.connection_timeout);
        assert_eq!(c.connect_timeout, d.connect_timeout);
        assert_eq!(c.reboot_timeout, d.reboot_timeout);
        assert_eq!(c.reboot_retries, d.reboot_retries);
        assert_eq!(c.max_parallel, d.max_parallel);
        assert_eq!(c.max_oqa_parallel, d.max_oqa_parallel);
        assert_eq!(c.refhosts_https_expiration, d.refhosts_https_expiration);
        assert_eq!(c.lock_wait_poll, d.lock_wait_poll);
        assert_eq!(c.mcp_session_cap, d.mcp_session_cap);
        assert_eq!(c.mcp_session_idle_timeout, d.mcp_session_idle_timeout);
        assert_eq!(c.mcp_sweep_parallel, d.mcp_sweep_parallel);
    }

    #[test]
    fn zero_legal_int_options_accept_zero() {
        // 0 is meaningful for these and must not be rejected: it disables
        // reaping, fails fast, and disables the output cap respectively.
        let raw: RawConfig = toml::from_str(
            r#"
            [lock]
            stale_age = 0
            wait = 0
            [mcp]
            max_output_bytes = 0
            "#,
        )
        .unwrap();
        let c = Config::from_raw(raw);
        assert_eq!(c.lock_stale_age, 0);
        assert_eq!(c.lock_wait, 0);
        assert_eq!(c.mcp_max_output_bytes, 0);
    }

    #[test]
    fn bad_install_logs_falls_back_and_valid_name_accepted() {
        let bad: RawConfig = toml::from_str("[mtui]\ninstall_logs = \"a/b\"\n").unwrap();
        assert_eq!(
            Config::from_raw(bad).install_logs,
            Config::default().install_logs
        );

        let ok: RawConfig = toml::from_str("[mtui]\ninstall_logs = \"my_logs\"\n").unwrap();
        assert_eq!(Config::from_raw(ok).install_logs, PathBuf::from("my_logs"));
    }

    #[test]
    fn tilde_expansion_in_path_options() {
        if let Some(base) = directories::BaseDirs::new() {
            let home = base.home_dir().to_path_buf();
            let mut raw = RawConfig::default();
            raw.refhosts.path = Some(PathBuf::from("~/qam/refhosts.yml"));
            let c = Config::from_raw(raw);
            assert_eq!(c.refhosts_path, home.join("qam/refhosts.yml"));
        }
    }

    /// Renders a [`Config`] with its environment-derived fields (`$TEMPLATE_DIR`,
    /// `$USER`, `$HOME`) pinned, so the output is machine-independent.
    fn render(mut c: Config) -> String {
        c.template_dir = PathBuf::from("<template_dir>");
        c.session_user = "<session_user>".to_owned();
        c.refhosts_path = PathBuf::from("<refhosts_path>");
        format!("{c:#?}\n")
    }

    fn parse(toml: &str) -> RawConfig {
        toml::from_str(toml).unwrap()
    }

    const FULL_A: &str = include_str!("../tests/fixtures/golden/full_a.toml");
    const FULL_B: &str = include_str!("../tests/fixtures/golden/full_b.toml");
    const INVALID: &str = include_str!("../tests/fixtures/golden/invalid.toml");
    const DEFAULT_GOLDEN: &str = include_str!("../tests/fixtures/golden/default.txt");
    const FULL_A_GOLDEN: &str = include_str!("../tests/fixtures/golden/full_a.txt");
    const FULL_B_GOLDEN: &str = include_str!("../tests/fixtures/golden/full_b.txt");
    const INVALID_GOLDEN: &str = include_str!("../tests/fixtures/golden/invalid.txt");

    #[test]
    fn config_default_is_pinned_in_full() {
        assert_eq!(render(Config::default()), DEFAULT_GOLDEN);
    }

    #[test]
    fn from_raw_of_a_fully_populated_file_is_pinned_in_full() {
        assert_eq!(render(Config::from_raw(parse(FULL_A))), FULL_A_GOLDEN);
        assert_eq!(render(Config::from_raw(parse(FULL_B))), FULL_B_GOLDEN);
    }

    #[test]
    fn from_raw_of_invalid_values_is_pinned_in_full() {
        assert_eq!(render(Config::from_raw(parse(INVALID))), INVALID_GOLDEN);
    }

    /// Every option of the later document wins over the earlier one, in either
    /// order, and an empty document changes nothing.
    #[test]
    fn merge_overrides_every_option() {
        let mut a_then_b = parse(FULL_A);
        a_then_b.merge(parse(FULL_B));
        assert_eq!(render(Config::from_raw(a_then_b)), FULL_B_GOLDEN);

        let mut b_then_a = parse(FULL_B);
        b_then_a.merge(parse(FULL_A));
        assert_eq!(render(Config::from_raw(b_then_a)), FULL_A_GOLDEN);

        let mut a = parse(FULL_A);
        a.merge(RawConfig::default());
        assert_eq!(render(Config::from_raw(a)), FULL_A_GOLDEN);
    }
}
