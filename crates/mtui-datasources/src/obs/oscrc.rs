//! Native reader for OBS/IBS credentials from oscrc (no `osc` subprocess).
//!
//! Parses the user's existing oscrc (genuine INI) and resolves the credentials
//! for one apiurl into a small [`ObsCredentials`]. The file is located exactly
//! like `osc` itself (`$OSC_CONFIG` → `$XDG_CONFIG_HOME/osc/oscrc` →
//! `~/.oscrc`), so mtui reads the same one without importing it.
//!
//! mtui authenticates by SSH signature, so this reader deliberately does **not**
//! read `pass`/`passx` for that Signature-only target: pulling a plaintext
//! password into memory for a code path that never fires would be pure exposure.
//! Every failure is a typed, fail-closed [`ObsError::NoCredentials`] (nothing
//! configured) or [`ObsError::Config`] (a broken setup) naming the real oscrc
//! file/section, and there is no interactive prompt.

use std::path::{Path, PathBuf};

use ini::Ini;
use thiserror::Error;
use tracing::warn;

use super::errors::ObsError;

/// An `sshkey` like `SHA256:abc…` names an ssh-agent key by fingerprint rather
/// than a file, resolved through the agent at signing time (`^[A-Z0-9]+:`).
fn is_fingerprint(value: &str) -> bool {
    match value.find(':') {
        // At least one leading char, all of them ASCII-uppercase or digit.
        Some(idx) if idx > 0 => value[..idx]
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()),
        _ => false,
    }
}

/// `credentials_mgr_class` values whose secret lives outside the oscrc (a system
/// keyring, or a transient prompt), so the native backend can never read it and
/// will not prompt. Only consulted when no usable `sshkey` is configured: a
/// working key authenticates by signature regardless of the manager.
const UNSUPPORTED_MGR: [&str; 2] = ["keyring", "transient"];

/// Resolved OBS Signature-auth credentials for one apiurl.
///
/// Exactly one of `sshkey_path` (a private-key file) or `sshkey_fingerprint`
/// (an ssh-agent key's `SHA256:…` fingerprint) identifies the signing key.
/// Carries **no password by construction** — `pass`/`passx` are never read for
/// this Signature-only target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObsCredentials {
    /// The OBS API URL these credentials authenticate against.
    pub apiurl: String,
    /// The oscrc `user` for this apiurl (does not inherit from `[general]`).
    pub user: String,
    /// The path of the oscrc file these credentials were read from.
    pub source: String,
    /// A private-key file on disk, when `sshkey` named a path.
    pub sshkey_path: Option<PathBuf>,
    /// An ssh-agent key's `SHA256:…` fingerprint, when `sshkey` named one.
    pub sshkey_fingerprint: Option<String>,
}

/// Expand a leading `~` / `~/` in a path against `$HOME` (best effort).
///
/// A path without a leading `~` is returned unchanged; a missing `$HOME` leaves
/// the `~` in place.
fn expanduser(raw: &str) -> PathBuf {
    if raw == "~" {
        if let Some(home) = home_dir() {
            return home;
        }
    } else if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

/// The user's home directory, from `$HOME` (Unix) / `%USERPROFILE%` fallback.
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// The XDG config base directory, resolved like `osc`/`xdg.BaseDirectory`.
///
/// `$XDG_CONFIG_HOME` if set and non-empty, else `$HOME/.config`. Read straight
/// from the environment rather than via `directories`, which diverges on macOS
/// (`~/Library/Application Support`) and would make mtui read a different oscrc
/// than `osc` itself.
fn xdg_config_home() -> PathBuf {
    if let Some(v) = std::env::var_os("XDG_CONFIG_HOME")
        && !v.is_empty()
    {
        return PathBuf::from(v);
    }
    expanduser("~/.config")
}

/// Locate the oscrc exactly like `osc` (its `identify_conf`).
///
/// Precedence, matching `osc`:
///
/// 1. `$OSC_CONFIG` (verbatim, `~`-expanded, if set) — the explicit override.
/// 2. `$XDG_CONFIG_HOME/osc/oscrc` (default `~/.config/osc/oscrc`) if it exists.
/// 3. `~/.oscrc` if it exists.
/// 4. otherwise the XDG path, as the fallback default.
///
/// If both the XDG file and `~/.oscrc` exist, the XDG one wins and a warning is
/// logged (a dangling `~/.oscrc` symlink counts as present).
pub fn default_conffile() -> PathBuf {
    if let Some(override_path) = std::env::var_os("OSC_CONFIG") {
        return expanduser(&override_path.to_string_lossy());
    }

    let xdg_path = xdg_config_home().join("osc").join("oscrc");
    let home_path = expanduser("~/.oscrc");

    if xdg_path.exists() {
        if home_path.exists() || home_path.is_symlink() {
            warn!(
                "multiple oscrc files detected; ignoring {}, using {}",
                home_path.display(),
                xdg_path.display(),
            );
        }
        return xdg_path;
    }
    if home_path.exists() {
        return home_path;
    }
    xdg_path
}

/// Resolve an oscrc `sshkey` value to `(path, fingerprint)`.
///
/// A `SHA256:…` (or other `ALG:…`) value names an ssh-agent key by fingerprint
/// and yields `(None, Some(fingerprint))`. Otherwise it is a private-key file: a
/// bare name (`id_ed25519`) resolves under `~/.ssh/`; a value containing `/` is
/// a literal (`~`-expanded) path, yielding `(Some(path), None)`.
///
/// Errors with [`ObsError::Config`] when the value is empty.
pub fn resolve_sshkey(raw: &str) -> Result<(Option<PathBuf>, Option<String>), ObsError> {
    let value = raw.trim();
    if value.is_empty() {
        return Err(ObsError::Config("oscrc 'sshkey' is empty".to_owned()));
    }
    if is_fingerprint(value) {
        return Ok((None, Some(value.to_owned())));
    }
    if value.contains('/') {
        return Ok((Some(expanduser(value)), None));
    }
    Ok((Some(expanduser("~/.ssh").join(value)), None))
}

/// A key is usable if its private file or its `.pub` (agent) counterpart exists.
///
/// A `.pub`-only key on disk is signed via an ssh-agent that holds the private
/// half (matched by public blob at auth time).
fn key_available(key_path: &Path) -> bool {
    if key_path.is_file() {
        return true;
    }
    let mut pubkey = key_path.as_os_str().to_owned();
    pubkey.push(".pub");
    Path::new(&pubkey).is_file()
}

/// Warn (Unix only) when the oscrc file is group/world-accessible.
///
/// Checks `st_mode & (S_IRWXG | S_IRWXO)`. On non-Unix targets there are no
/// such permission bits, so this is a no-op.
#[cfg(unix)]
fn warn_loose_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = std::fs::metadata(path) {
        // S_IRWXG (0o070) | S_IRWXO (0o007).
        if meta.permissions().mode() & 0o077 != 0 {
            warn!(
                "oscrc {} is group/world-accessible; tighten it to 0600",
                path.display()
            );
        }
    }
}

#[cfg(not(unix))]
fn warn_loose_permissions(_path: &Path) {}

/// Why the oscrc yields no `user` for an apiurl. The messages name the oscrc
/// file; [`OscrcError::fault`] says which step failed without naming it.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum OscrcError {
    /// No oscrc where `osc` would look.
    #[error(
        "osc config file not found: {}; create an oscrc with a [{apiurl}] \
         section (e.g. run 'osc -A {apiurl} whoami' once)",
        path.display()
    )]
    NotFound {
        /// Where the oscrc was looked for.
        path: PathBuf,
        /// The apiurl whose section was wanted.
        apiurl: String,
    },
    /// The oscrc is not valid INI.
    #[error("could not parse oscrc {}", path.display())]
    Unparseable {
        /// The oscrc that failed to parse.
        path: PathBuf,
    },
    /// No section header equals the apiurl.
    #[error(
        "oscrc {} has no [{apiurl}] section; the native OBS backend reads \
         credentials from the section whose header equals the apiurl",
        path.display()
    )]
    NoSection {
        /// The oscrc that was read.
        path: PathBuf,
        /// The apiurl whose section was wanted.
        apiurl: String,
    },
    /// The section has no `user`.
    #[error("oscrc [{apiurl}] has no 'user'")]
    NoUser {
        /// The apiurl whose section lacks a `user`.
        apiurl: String,
    },
}

impl OscrcError {
    /// Which step failed, naming no local file, for output that must not
    /// carry a path.
    #[must_use]
    pub fn fault(&self) -> &'static str {
        match self {
            Self::NotFound { .. } => "no oscrc file",
            Self::Unparseable { .. } => "the oscrc does not parse",
            Self::NoSection { .. } => "no oscrc section for it",
            Self::NoUser { .. } => "no user in its oscrc section",
        }
    }
}

impl From<OscrcError> for ObsError {
    fn from(e: OscrcError) -> Self {
        match e {
            OscrcError::Unparseable { .. } => Self::Config(e.to_string()),
            _ => Self::NoCredentials(e.to_string()),
        }
    }
}

/// The parsed oscrc, the section matching an apiurl, and that section's
/// `user`: what both [`read_user`] and [`read_credentials`] need.
struct UserSection {
    path: PathBuf,
    ini: Ini,
    section: String,
    user: String,
}

fn user_section(apiurl: &str) -> Result<UserSection, OscrcError> {
    let path = default_conffile();

    if !path.is_file() {
        return Err(OscrcError::NotFound {
            path,
            apiurl: apiurl.to_owned(),
        });
    }

    warn_loose_permissions(&path);

    // Never interpolate the parser error: rust-ini's message carries no source
    // content today, but a fixed message keeps the secret-leak guarantee
    // independent of the parser.
    let Ok(ini) = Ini::load_from_file(&path) else {
        return Err(OscrcError::Unparseable { path });
    };

    // osc normalises trailing path slashes when matching apiurl sections
    // (sanitize_apiurl), so [https://api.suse.de/] matches api.suse.de too.
    let wanted = apiurl.trim_end_matches('/');
    let section = ini
        .sections()
        .flatten()
        .find(|name| name.trim_end_matches('/') == wanted)
        .map(str::to_owned);
    let Some(section) = section else {
        return Err(OscrcError::NoSection {
            path,
            apiurl: apiurl.to_owned(),
        });
    };

    let user = ini
        .get_from(Some(section.as_str()), "user")
        .unwrap_or("")
        .trim()
        .to_owned();
    if user.is_empty() {
        return Err(OscrcError::NoUser {
            apiurl: apiurl.to_owned(),
        });
    }
    Ok(UserSection {
        path,
        ini,
        section,
        user,
    })
}

/// The oscrc `user` for `apiurl`, which is the login OBS records this
/// account's review actions under. Unlike [`read_credentials`] it needs no
/// signing key, so a password, keyring or key-less oscrc still answers.
///
/// # Errors
///
/// [`OscrcError`] when there is no oscrc, it does not parse, or it has no
/// section or `user` for `apiurl`.
pub fn read_user(apiurl: &str) -> Result<String, OscrcError> {
    user_section(apiurl).map(|found| found.user)
}

/// Read SSH-signature credentials for `apiurl` from oscrc.
///
/// `apiurl` is the OBS API URL whose oscrc section to read (its section header
/// must equal this value). The oscrc is located like `osc` (see
/// [`default_conffile`]): `$OSC_CONFIG` → `$XDG_CONFIG_HOME/osc/oscrc` →
/// `~/.oscrc`.
///
/// Errors with [`ObsError::NoCredentials`] when nothing is configured (no
/// oscrc, no section, `user` or `sshkey`, including a credentials manager
/// mtui cannot read) and [`ObsError::Config`] for a broken setup (an
/// unparseable oscrc, a missing key file), naming the real failing
/// file/section. Never prompts, never leaks the offending source line.
pub fn read_credentials(apiurl: &str) -> Result<ObsCredentials, ObsError> {
    let UserSection {
        path,
        ini,
        section: section_name,
        user,
    } = user_section(apiurl)?;

    // `sshkey` inherits from [general] when the host section omits it, matching
    // osc's FromParent resolution; `user` and `credentials_mgr_class` do not
    // inherit (osc requires `user` per host and gives the manager no parent).
    let inherited = |key: &str| -> String {
        let from_section = ini
            .get_from(Some(section_name.as_str()), key)
            .unwrap_or("")
            .trim();
        if !from_section.is_empty() {
            return from_section.to_owned();
        }
        ini.get_from(Some("general"), key)
            .unwrap_or("")
            .trim()
            .to_owned()
    };

    // Resolve the ssh key FIRST and ignore `credentials_mgr_class` when one is
    // configured: osc disables its password path for the transient manager and
    // orders Signature ahead of Basic, so an oscrc carrying both authenticates
    // by signature there too. Rejecting it up front breaks a working config.
    let sshkey = inherited("sshkey");
    if sshkey.is_empty() {
        // Unlike `sshkey`, osc does not inherit `credentials_mgr_class` from
        // [general], so read it from the host section only.
        let mgr = ini
            .get_from(Some(section_name.as_str()), "credentials_mgr_class")
            .unwrap_or("")
            .trim();
        if !mgr.is_empty() {
            let lower = mgr.to_lowercase();
            if UNSUPPORTED_MGR.iter().any(|bad| lower.contains(bad)) {
                return Err(ObsError::NoCredentials(format!(
                    "oscrc [{apiurl}] has no 'sshkey' and uses \
                     credentials_mgr_class={mgr:?}, whose secret is not stored in \
                     the file; the native OBS backend cannot read it and never \
                     prompts. Add an 'sshkey' entry to authenticate by SSH signature"
                )));
            }
        }
        return Err(ObsError::NoCredentials(format!(
            "oscrc [{apiurl}] has no 'sshkey' (in the section or [general]); the \
             native OBS backend requires SSH-signature auth (plaintext-password \
             auth is not supported)"
        )));
    }
    // `pass`/`passx` are never read here — see the module doc.

    let (key_path, fingerprint) = resolve_sshkey(&sshkey)?;
    if let Some(ref kp) = key_path
        && !key_available(kp)
    {
        return Err(ObsError::Config(format!(
            "ssh key {} (from oscrc sshkey={sshkey:?}) does not exist",
            kp.display()
        )));
    }

    Ok(ObsCredentials {
        apiurl: apiurl.to_owned(),
        user,
        source: path.display().to_string(),
        sshkey_path: key_path,
        sshkey_fingerprint: fingerprint,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_matches_sha256_prefix() {
        assert!(is_fingerprint("SHA256:abc123"));
        assert!(is_fingerprint("MD5:aa:bb"));
        assert!(!is_fingerprint("/etc/keys/obs"));
        assert!(!is_fingerprint("id_ed25519"));
        // lowercase alg is not an osc fingerprint locator
        assert!(!is_fingerprint("sha256:abc"));
        // leading ':' is not a fingerprint
        assert!(!is_fingerprint(":abc"));
    }

    #[test]
    fn resolve_sshkey_bare_name_goes_under_ssh_dir() {
        let (path, fp) = resolve_sshkey("id_ed25519").unwrap();
        assert_eq!(path, Some(expanduser("~/.ssh").join("id_ed25519")));
        assert_eq!(fp, None);
    }

    #[test]
    fn resolve_sshkey_absolute_path_is_literal() {
        let (path, fp) = resolve_sshkey("/etc/keys/obs").unwrap();
        assert_eq!(path, Some(PathBuf::from("/etc/keys/obs")));
        assert_eq!(fp, None);
    }

    #[test]
    fn resolve_sshkey_fingerprint() {
        let (path, fp) = resolve_sshkey("SHA256:abc123").unwrap();
        assert_eq!(path, None);
        assert_eq!(fp, Some("SHA256:abc123".to_owned()));
    }

    #[test]
    fn resolve_sshkey_empty_raises() {
        let err = resolve_sshkey("   ").unwrap_err();
        assert!(err.to_string().contains("empty"), "{err}");
    }

    // oscrc discovery (`default_conffile`) and `read_credentials` are covered by
    // the env-serialised integration tests in `tests/obs_oscrc.rs` (they must
    // mutate `$OSC_CONFIG`/`$HOME`/`$XDG_CONFIG_HOME`, which the process-global
    // `#[serial]` guard there isolates).
}
