//! Golden tests for the native oscrc credential reader
//! (`mtui_datasources::obs::oscrc`).
//!
//! The reader locates oscrc exactly like `osc` (`$OSC_CONFIG` →
//! `$XDG_CONFIG_HOME/osc/oscrc` → `~/.oscrc`), so each case writes a throwaway
//! oscrc under a `TempDir`, points `$OSC_CONFIG` at it, and asserts the resolved
//! [`ObsCredentials`] or the fail-closed `ObsError` text. No
//! network, no real `~/.oscrc`, no interactive prompt.
//!
//! `$OSC_CONFIG`/`$HOME`/`$XDG_CONFIG_HOME` are process-global, so every test
//! that mutates them is `#[serial(osc_config_env)]` and installs an [`EnvGuard`]
//! that isolates all three under a temp dir and restores them on drop.

use std::fs;
use std::path::{Path, PathBuf};

use mtui_config::Config;
use mtui_datasources::obs::ObsError;
use mtui_datasources::obs::oscrc::{self, ObsCredentials};
use serial_test::serial;
use tempfile::TempDir;

#[cfg(unix)]
use crate::log_capture::capture_logs_sync;

const API: &str = "https://api.suse.de";

/// Scoped isolation of the oscrc-discovery environment.
///
/// Clears `$OSC_CONFIG` and redirects `$HOME` / `$XDG_CONFIG_HOME` under a fresh
/// temp dir so the reader never touches the developer's real files, restoring
/// all three on drop. Only usable inside `#[serial(osc_config_env)]` tests:
/// `std::env` mutation is process-global.
struct EnvGuard {
    _dir: TempDir,
    xdg: PathBuf,
    home: PathBuf,
    prev_osc_config: Option<std::ffi::OsString>,
    prev_home: Option<std::ffi::OsString>,
    prev_xdg: Option<std::ffi::OsString>,
}

impl EnvGuard {
    #[allow(unsafe_code)]
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let xdg = dir.path().join("xdg");
        let home = dir.path().join("home");
        let prev_osc_config = std::env::var_os("OSC_CONFIG");
        let prev_home = std::env::var_os("HOME");
        let prev_xdg = std::env::var_os("XDG_CONFIG_HOME");
        // SAFETY: guarded by `#[serial(osc_config_env)]`, so no other test
        // reads/writes these vars concurrently.
        unsafe {
            std::env::remove_var("OSC_CONFIG");
            std::env::set_var("HOME", &home);
            std::env::set_var("XDG_CONFIG_HOME", &xdg);
        }
        Self {
            _dir: dir,
            xdg,
            home,
            prev_osc_config,
            prev_home,
            prev_xdg,
        }
    }

    /// The XDG oscrc path under the isolated `$XDG_CONFIG_HOME`.
    fn xdg_oscrc(&self) -> PathBuf {
        self.xdg.join("osc").join("oscrc")
    }

    /// The `~/.oscrc` path under the isolated `$HOME`.
    fn home_oscrc(&self) -> PathBuf {
        self.home.join(".oscrc")
    }

    /// Point `$OSC_CONFIG` at `path` so discovery selects it.
    #[allow(unsafe_code)]
    fn set_osc_config(&self, path: &Path) {
        // SAFETY: guarded by `#[serial(osc_config_env)]`.
        unsafe { std::env::set_var("OSC_CONFIG", path) };
    }
}

impl Drop for EnvGuard {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: guarded by `#[serial(osc_config_env)]`.
        unsafe {
            restore("OSC_CONFIG", self.prev_osc_config.take());
            restore("HOME", self.prev_home.take());
            restore("XDG_CONFIG_HOME", self.prev_xdg.take());
        }
    }
}

#[allow(unsafe_code)]
unsafe fn restore(key: &str, prev: Option<std::ffi::OsString>) {
    // SAFETY: only ever called from `EnvGuard::drop`, itself gated behind
    // `#[serial(osc_config_env)]`.
    unsafe {
        match prev {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
    }
}

/// Write an oscrc file (and, when given, a dummy key file it references) into
/// `dir` and point `$OSC_CONFIG` at it via `guard`.
fn write_oscrc(guard: &EnvGuard, dir: &Path, body: &str, keyfile: Option<&Path>) -> PathBuf {
    if let Some(kf) = keyfile {
        fs::write(kf, "dummy-key").unwrap();
    }
    let path = dir.join("oscrc");
    fs::write(&path, body).unwrap();
    guard.set_osc_config(&path);
    path
}

fn read() -> Result<ObsCredentials, ObsError> {
    oscrc::read_credentials(&Config::default())
}

/// A config for [`API`] with `[obs] user` and `[obs] sshkey` as given.
fn own(user: Option<&str>, sshkey: Option<&str>) -> Config {
    let mut config = Config::default();
    config.obs_user = user.map(str::to_owned);
    config.obs_sshkey = sshkey.map(str::to_owned);
    config
}

#[test]
#[serial(osc_config_env)]
fn reads_user_and_sshkey() {
    let guard = EnvGuard::new();
    let dir = TempDir::new().unwrap();
    let key = dir.path().join("id_ed25519");
    let conf = write_oscrc(
        &guard,
        dir.path(),
        &format!(
            "[general]\napiurl = {API}\n\n[{API}]\nuser = bob\nsshkey = {}\n",
            key.display()
        ),
        Some(&key),
    );
    let creds = read().unwrap();
    assert_eq!(creds.user, "bob");
    assert_eq!(creds.sshkey_path, Some(key));
    assert_eq!(creds.apiurl, API);
    assert_eq!(creds.source, Some(conf.display().to_string()));
}

#[test]
#[serial(osc_config_env)]
fn password_is_never_read_for_signature_target() {
    let guard = EnvGuard::new();
    let dir = TempDir::new().unwrap();
    let key = dir.path().join("id_ed25519");
    write_oscrc(
        &guard,
        dir.path(),
        &format!(
            "[{API}]\nuser = bob\npass = s3cret\npassx = AAAA==\nsshkey = {}\n",
            key.display()
        ),
        Some(&key),
    );
    let creds = read().unwrap();
    assert_eq!(creds.user, "bob");
    // The struct structurally cannot carry a password, and its Debug never
    // surfaces one.
    assert!(!format!("{creds:?}").contains("s3cret"));
}

#[test]
#[serial(osc_config_env)]
fn missing_conffile_raises() {
    let guard = EnvGuard::new();
    let dir = TempDir::new().unwrap();
    guard.set_osc_config(&dir.path().join("nope"));
    let err = read().unwrap_err();
    assert!(err.to_string().contains("not found"), "{err}");
}

#[test]
#[serial(osc_config_env)]
fn missing_section_raises() {
    let guard = EnvGuard::new();
    let dir = TempDir::new().unwrap();
    write_oscrc(
        &guard,
        dir.path(),
        "[https://api.opensuse.org]\nuser = bob\n",
        None,
    );
    let err = read().unwrap_err();
    assert!(
        err.to_string().contains("no [https://api.suse.de] section"),
        "{err}"
    );
}

#[test]
#[serial(osc_config_env)]
fn missing_user_raises() {
    let guard = EnvGuard::new();
    let dir = TempDir::new().unwrap();
    let key = dir.path().join("k");
    write_oscrc(
        &guard,
        dir.path(),
        &format!("[{API}]\nsshkey = {}\n", key.display()),
        Some(&key),
    );
    let err = read().unwrap_err();
    assert!(err.to_string().contains("no 'user'"), "{err}");
}

#[test]
#[serial(osc_config_env)]
fn missing_sshkey_raises() {
    let guard = EnvGuard::new();
    let dir = TempDir::new().unwrap();
    write_oscrc(&guard, dir.path(), &format!("[{API}]\nuser = bob\n"), None);
    let err = read().unwrap_err();
    assert!(err.to_string().contains("no 'sshkey'"), "{err}");
}

#[test]
#[serial(osc_config_env)]
fn credentials_manager_ignored_when_sshkey_usable() {
    // A usable `sshkey` wins and `credentials_mgr_class` is not consulted: osc
    // orders Signature ahead of Basic and disables the password path for the
    // transient manager, so an oscrc carrying both authenticates by signature
    // there too. Rejecting it breaks a working configuration.
    let guard = EnvGuard::new();
    let dir = TempDir::new().unwrap();
    let key = dir.path().join("k");
    write_oscrc(
        &guard,
        dir.path(),
        &format!(
            "[{API}]\nuser = bob\nsshkey = {}\n\
             credentials_mgr_class = osc.credentials.KeyringCredentialsManager\n",
            key.display()
        ),
        Some(&key),
    );
    let creds = read().unwrap();
    assert_eq!(creds.sshkey_path, Some(key));
    assert_eq!(creds.user, "bob");
}

#[test]
#[serial(osc_config_env)]
fn reported_transient_manager_with_sshkey_and_pass() {
    // sshkey + transient mgr + pass: this exact shape made `approve` fail with
    // "supports only SSH-signature auth" despite a usable sshkey. The password
    // must never be read, nor leak into the credentials' Debug.
    let guard = EnvGuard::new();
    let dir = TempDir::new().unwrap();
    let key = dir.path().join("id_rsa");
    write_oscrc(
        &guard,
        dir.path(),
        &format!(
            "[{API}]\nuser = simonlm\nsshkey = {}\n\
             credentials_mgr_class = osc.credentials.TransientCredentialsManager\n\
             pass = s3cret-not-read\n",
            key.display()
        ),
        Some(&key),
    );
    let creds = read().unwrap();
    assert_eq!(creds.sshkey_path, Some(key));
    assert_eq!(creds.user, "simonlm");
    assert!(!format!("{creds:?}").contains("s3cret-not-read"));
}

#[test]
#[serial(osc_config_env)]
fn unsupported_credentials_manager_without_sshkey_raises() {
    // With no usable key, a keyring/transient manager still fails closed: its
    // secret is not in the file and mtui never prompts.
    let guard = EnvGuard::new();
    let dir = TempDir::new().unwrap();
    write_oscrc(
        &guard,
        dir.path(),
        &format!(
            "[{API}]\nuser = bob\n\
             credentials_mgr_class = osc.credentials.KeyringCredentialsManager\n"
        ),
        None,
    );
    let err = read().unwrap_err();
    assert!(err.to_string().contains("credentials_mgr_class"), "{err}");
}

#[test]
#[serial(osc_config_env)]
fn agent_fingerprint_sshkey_is_accepted() {
    let guard = EnvGuard::new();
    let dir = TempDir::new().unwrap();
    write_oscrc(
        &guard,
        dir.path(),
        &format!("[{API}]\nuser = bob\nsshkey = SHA256:abc123\n"),
        None,
    );
    let creds = read().unwrap();
    assert_eq!(creds.sshkey_fingerprint, Some("SHA256:abc123".to_owned()));
    assert_eq!(creds.sshkey_path, None);
    assert_eq!(creds.user, "bob");
}

#[test]
#[serial(osc_config_env)]
fn pub_only_key_on_disk_is_accepted() {
    let guard = EnvGuard::new();
    let dir = TempDir::new().unwrap();
    let priv_key = dir.path().join("id_ed25519");
    fs::write(
        dir.path().join("id_ed25519.pub"),
        "ssh-ed25519 AAAA comment\n",
    )
    .unwrap();
    write_oscrc(
        &guard,
        dir.path(),
        &format!("[{API}]\nuser = bob\nsshkey = {}\n", priv_key.display()),
        None,
    );
    let creds = read().unwrap();
    assert_eq!(creds.sshkey_path, Some(priv_key));
    assert_eq!(creds.sshkey_fingerprint, None);
}

#[test]
#[serial(osc_config_env)]
fn missing_key_file_raises() {
    let guard = EnvGuard::new();
    let dir = TempDir::new().unwrap();
    let absent = dir.path().join("absent");
    write_oscrc(
        &guard,
        dir.path(),
        &format!("[{API}]\nuser = bob\nsshkey = {}\n", absent.display()),
        None,
    );
    let err = read().unwrap_err();
    assert!(err.to_string().contains("does not exist"), "{err}");
}

/// The section's `user` answers without a signing key: no `sshkey`, a keyring
/// manager and a missing key file each still yield it, while
/// `read_credentials` keeps refusing all three.
#[test]
#[serial(osc_config_env)]
fn read_user_needs_no_signing_key() {
    let guard = EnvGuard::new();
    let dir = TempDir::new().unwrap();
    let absent = dir.path().join("absent");
    for body in [
        format!("[{API}]\nuser = bob\n"),
        format!(
            "[{API}]\nuser = bob\n\
             credentials_mgr_class = osc.credentials.KeyringCredentialsManager\n"
        ),
        format!("[{API}]\nuser = bob\nsshkey = {}\n", absent.display()),
    ] {
        write_oscrc(&guard, dir.path(), &body, None);
        assert_eq!(
            oscrc::read_user(&Config::default()).unwrap(),
            "bob",
            "{body}"
        );
        assert!(read().is_err(), "signing still needs a usable key: {body}");
    }
}

/// Each fault has its own path-free `fault()` text.
#[test]
#[serial(osc_config_env)]
fn read_user_faults_are_told_apart() {
    let guard = EnvGuard::new();
    let dir = TempDir::new().unwrap();
    guard.set_osc_config(&dir.path().join("nope"));
    let mut faults = Vec::new();
    for body in [
        None,
        Some("not = ini = at = all\n[unclosed\n".to_owned()),
        Some("[https://api.opensuse.org]\nuser = bob\n".to_owned()),
        Some(format!("[{API}]\nsshkey = SHA256:abc\n")),
    ] {
        if let Some(body) = &body {
            write_oscrc(&guard, dir.path(), body, None);
        }
        faults.push(oscrc::read_user(&Config::default()).unwrap_err().fault());
    }
    assert_eq!(
        faults,
        [
            "no oscrc file",
            "the oscrc does not parse",
            "no oscrc section for it",
            "no user in its oscrc section",
        ]
    );
}

/// Nothing configured is `NoCredentials`; a broken oscrc or key is `Config`.
/// Mutation caught: any fault mapped to the other variant.
#[test]
#[serial(osc_config_env)]
fn missing_and_broken_credentials_are_distinct_variants() {
    let guard = EnvGuard::new();
    let dir = TempDir::new().unwrap();
    guard.set_osc_config(&dir.path().join("nope"));
    let mut kinds = Vec::new();
    for body in [
        None,
        Some("not = ini = at = all\n[unclosed\n".to_owned()),
        Some("[https://api.opensuse.org]\nuser = bob\n".to_owned()),
        Some(format!("[{API}]\nsshkey = SHA256:abc\n")),
        Some(format!("[{API}]\nuser = bob\n")),
        Some(format!(
            "[{API}]\nuser = bob\nsshkey = {}\n",
            dir.path().join("id_missing").display()
        )),
    ] {
        if let Some(body) = &body {
            write_oscrc(&guard, dir.path(), body, None);
        }
        kinds.push(match read().unwrap_err() {
            ObsError::NoCredentials(_) => "none",
            ObsError::Config(_) => "broken",
            other => panic!("{other:?}"),
        });
    }
    assert_eq!(
        kinds,
        ["none", "broken", "none", "none", "none", "broken"],
        "file, parse, section, user, sshkey, key file"
    );
}

#[test]
#[serial(osc_config_env)]
fn unparsable_oscrc_raises() {
    let guard = EnvGuard::new();
    let dir = TempDir::new().unwrap();
    write_oscrc(
        &guard,
        dir.path(),
        "not = ini = at = all\n[unclosed\n",
        None,
    );
    let err = read().unwrap_err();
    assert!(err.to_string().contains("could not parse"), "{err}");
}

#[test]
#[serial(osc_config_env)]
fn parse_error_does_not_leak_secret() {
    let guard = EnvGuard::new();
    let dir = TempDir::new().unwrap();
    // A value before any section is a parse error under a strict reader; its
    // source line (here a password) must not surface in the error message.
    write_oscrc(&guard, dir.path(), "pass = SUPERSECRET\n[general\n", None);
    let err = read().unwrap_err();
    assert!(!err.to_string().contains("SUPERSECRET"), "{err}");
}

#[test]
#[serial(osc_config_env)]
fn sshkey_inherited_from_general() {
    let guard = EnvGuard::new();
    let dir = TempDir::new().unwrap();
    let key = dir.path().join("id_ed25519");
    fs::write(&key, "dummy-key").unwrap();
    write_oscrc(
        &guard,
        dir.path(),
        &format!(
            "[general]\nsshkey = {}\n\n[{API}]\nuser = bob\n",
            key.display()
        ),
        None,
    );
    let creds = read().unwrap();
    assert_eq!(creds.sshkey_path, Some(key));
    assert_eq!(creds.user, "bob");
}

#[test]
#[serial(osc_config_env)]
fn general_credentials_manager_does_not_veto_host_sshkey() {
    // A [general] manager must not veto a per-host key.
    let guard = EnvGuard::new();
    let dir = TempDir::new().unwrap();
    let key = dir.path().join("k");
    write_oscrc(
        &guard,
        dir.path(),
        &format!(
            "[general]\ncredentials_mgr_class = osc.credentials.KeyringCredentialsManager\n\n\
             [{API}]\nuser = bob\nsshkey = {}\n",
            key.display()
        ),
        Some(&key),
    );
    let creds = read().unwrap();
    assert_eq!(creds.sshkey_path, Some(key));
    assert_eq!(creds.user, "bob");
}

#[test]
#[serial(osc_config_env)]
fn credentials_manager_not_inherited_from_general() {
    // `credentials_mgr_class` is host-section only (osc gives it no parent), so
    // with no sshkey anywhere the failure must be the plain "no 'sshkey'" one,
    // never the manager-specific message.
    let guard = EnvGuard::new();
    let dir = TempDir::new().unwrap();
    write_oscrc(
        &guard,
        dir.path(),
        &format!(
            "[general]\ncredentials_mgr_class = osc.credentials.KeyringCredentialsManager\n\n\
             [{API}]\nuser = bob\n"
        ),
        None,
    );
    let err = read().unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("no 'sshkey'"), "{msg}");
    assert!(!msg.contains("credentials_mgr_class"), "{msg}");
}

#[test]
#[serial(osc_config_env)]
fn trailing_slash_section_header_matches() {
    let guard = EnvGuard::new();
    let dir = TempDir::new().unwrap();
    let key = dir.path().join("k");
    write_oscrc(
        &guard,
        dir.path(),
        &format!("[{API}/]\nuser = bob\nsshkey = {}\n", key.display()),
        Some(&key),
    );
    let creds = read().unwrap();
    assert_eq!(creds.user, "bob");
}

// --- `[obs] user` / `[obs] sshkey` ---------------------------------------- //

/// With both keys set no oscrc is needed; `sshkey` takes a file name, a path
/// or a fingerprint. Mutation caught: a second reading of the value.
#[test]
#[serial(osc_config_env)]
fn own_login_needs_no_oscrc() {
    let guard = EnvGuard::new();
    let named = guard.home.join(".ssh").join("id_own");
    fs::create_dir_all(named.parent().unwrap()).unwrap();
    fs::write(&named, "dummy-key").unwrap();
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("elsewhere");
    fs::write(&path, "dummy-key").unwrap();

    for (sshkey, sshkey_path, sshkey_fingerprint) in [
        ("id_own", Some(named), None),
        (path.to_str().unwrap(), Some(path.clone()), None),
        ("SHA256:abc123", None, Some("SHA256:abc123".to_owned())),
    ] {
        assert_eq!(
            oscrc::read_credentials(&own(Some("carol"), Some(sshkey))).unwrap(),
            ObsCredentials {
                apiurl: API.to_owned(),
                user: "carol".to_owned(),
                source: None,
                sshkey_path,
                sshkey_fingerprint,
            }
        );
    }
}

/// With both keys set a broken, world-readable, doubled oscrc is neither read
/// nor warned about. Mutation caught: reading the oscrc before the own keys.
#[cfg(unix)]
#[test]
#[serial(osc_config_env)]
fn own_login_ignores_a_broken_oscrc() {
    use std::os::unix::fs::PermissionsExt;
    let guard = EnvGuard::new();
    for path in [guard.xdg_oscrc(), guard.home_oscrc()] {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "not = ini = at = all\n[unclosed\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    }
    let probe = capture_logs_sync(|| assert!(read().is_err()));
    assert!(probe.contains("multiple oscrc files"), "fixture: {probe}");
    assert!(probe.contains("group/world"), "fixture: {probe}");

    let config = own(Some("carol"), Some("SHA256:abc123"));
    let logs = capture_logs_sync(|| {
        assert_eq!(oscrc::read_credentials(&config).unwrap().user, "carol");
        // The user alone settles who the login is.
        assert_eq!(
            oscrc::read_user(&own(Some("carol"), None)).unwrap(),
            "carol"
        );
    });
    assert_eq!(logs, "");
}

/// The key left unset comes from the oscrc, `[general]` inheritance included,
/// and the one that is set wins over the oscrc's.
#[test]
#[serial(osc_config_env)]
fn one_own_key_is_completed_from_the_oscrc() {
    let guard = EnvGuard::new();
    let dir = TempDir::new().unwrap();
    let conf = write_oscrc(
        &guard,
        dir.path(),
        &format!("[general]\nsshkey = SHA256:osc\n\n[{API}]\nuser = bob\n"),
        None,
    );
    for (config, user, fingerprint) in [
        (own(Some("carol"), None), "carol", "SHA256:osc"),
        (own(None, Some("SHA256:own")), "bob", "SHA256:own"),
        (own(None, None), "bob", "SHA256:osc"),
    ] {
        let creds = oscrc::read_credentials(&config).unwrap();
        assert_eq!(creds.user, user);
        assert_eq!(creds.sshkey_fingerprint.as_deref(), Some(fingerprint));
        assert_eq!(creds.source, Some(conf.display().to_string()));
    }

    // `[obs] user` also stands in for a section that has none.
    write_oscrc(
        &guard,
        dir.path(),
        &format!("[{API}]\nsshkey = SHA256:osc\n"),
        None,
    );
    let creds = oscrc::read_credentials(&own(Some("carol"), None)).unwrap();
    assert_eq!(creds.user, "carol");
}

/// Every missing login names the mtui key to set first, then the oscrc's fault.
/// Mutation caught: a hint dropped or naming a key that is already set.
#[test]
#[serial(osc_config_env)]
fn a_missing_login_names_the_mtui_key_first() {
    let no_user = format!("[{API}]\nsshkey = SHA256:abc\n");
    let no_key = format!("[{API}]\nuser = bob\n");
    let keyring = format!("{no_key}credentials_mgr_class = KeyringCredentialsManager\n");
    let user = own(Some("carol"), None);
    let key = own(None, Some("SHA256:own"));
    let neither = own(None, None);
    for (config, body, unset, fault) in [
        (&neither, None, "[obs] user and sshkey", "not found"),
        (&user, None, "[obs] sshkey", "not found"),
        (&key, None, "[obs] user", "not found"),
        (&neither, Some(&no_user), "[obs] user", "no 'user'"),
        (&key, Some(&no_user), "[obs] user", "no 'user'"),
        (&neither, Some(&no_key), "[obs] sshkey", "no 'sshkey'"),
        (&user, Some(&no_key), "[obs] sshkey", "no 'sshkey'"),
        (&user, Some(&keyring), "[obs] sshkey", "credentials_mgr"),
    ] {
        let guard = EnvGuard::new();
        let dir = TempDir::new().unwrap();
        guard.set_osc_config(&dir.path().join("nope"));
        if let Some(body) = body {
            write_oscrc(&guard, dir.path(), body, None);
        }
        let err = oscrc::read_credentials(config).unwrap_err();
        let ObsError::NoCredentials(msg) = &err else {
            panic!("{err:?}");
        };
        let hint = format!("set {unset} in mtui's config, or use osc's config: ");
        assert!(msg.starts_with(&hint), "{hint}: {msg}");
        assert!(msg.contains(fault), "{fault}: {msg}");
    }
}

/// A key file `[obs] sshkey` names but that is not there is a broken setup,
/// reported without the operator-local value: the error reaches MCP replies.
#[test]
#[serial(osc_config_env)]
fn own_missing_key_file_is_reported_without_its_path() {
    let guard = EnvGuard::new();
    let dir = TempDir::new().unwrap();
    write_oscrc(&guard, dir.path(), &format!("[{API}]\nuser = bob\n"), None);
    let absent = dir.path().join("id_absent");
    for user in [Some("carol"), None] {
        for sshkey in [absent.to_str().unwrap(), "id_absent"] {
            let err = oscrc::read_credentials(&own(user, Some(sshkey))).unwrap_err();
            assert!(matches!(err, ObsError::Config(_)), "{err:?}");
            let msg = err.to_string();
            assert!(msg.contains("[obs] sshkey"), "{msg}");
            assert!(msg.contains("does not exist"), "{msg}");
            assert!(!msg.contains("id_absent"), "{msg}");
        }
    }
}

/// Read `read_credentials` under a scoped tracing subscriber, returning the
/// captured warning output so a permission warning can be asserted.
#[cfg(unix)]
fn read_capturing_logs() -> String {
    capture_logs_sync(|| {
        let _ = read();
    })
}

#[cfg(unix)]
#[test]
#[serial(osc_config_env)]
fn loose_permissions_warn() {
    use std::os::unix::fs::PermissionsExt;
    let guard = EnvGuard::new();
    let dir = TempDir::new().unwrap();
    let key = dir.path().join("k");
    let conf = write_oscrc(
        &guard,
        dir.path(),
        &format!("[{API}]\nuser = bob\nsshkey = {}\n", key.display()),
        Some(&key),
    );
    fs::set_permissions(&conf, fs::Permissions::from_mode(0o644)).unwrap();
    let logs = read_capturing_logs();
    assert!(logs.contains("group/world-accessible"), "logs: {logs}");
}

#[cfg(unix)]
#[test]
#[serial(osc_config_env)]
fn tight_permissions_do_not_warn() {
    use std::os::unix::fs::PermissionsExt;
    let guard = EnvGuard::new();
    let dir = TempDir::new().unwrap();
    let key = dir.path().join("k");
    let conf = write_oscrc(
        &guard,
        dir.path(),
        &format!("[{API}]\nuser = bob\nsshkey = {}\n", key.display()),
        Some(&key),
    );
    fs::set_permissions(&conf, fs::Permissions::from_mode(0o600)).unwrap();
    let logs = read_capturing_logs();
    assert!(!logs.contains("group/world-accessible"), "logs: {logs}");
}

#[test]
fn resolve_sshkey_absolute_path() {
    let (path, fp) = oscrc::resolve_sshkey("/etc/keys/obs").unwrap();
    assert_eq!(path, Some(PathBuf::from("/etc/keys/obs")));
    assert_eq!(fp, None);
}

#[test]
fn resolve_sshkey_fingerprint() {
    let (path, fp) = oscrc::resolve_sshkey("SHA256:abc123").unwrap();
    assert_eq!(path, None);
    assert_eq!(fp, Some("SHA256:abc123".to_owned()));
}

#[test]
fn resolve_sshkey_empty_raises() {
    let err = oscrc::resolve_sshkey("   ").unwrap_err();
    assert!(err.to_string().contains("empty"), "{err}");
}

// --- oscrc discovery (osc identify_conf parity) --------------------------- //

#[test]
#[serial(osc_config_env)]
fn discovery_prefers_osc_config_env() {
    // $OSC_CONFIG wins over both XDG and ~/.oscrc, even when they exist.
    let guard = EnvGuard::new();
    let override_dir = TempDir::new().unwrap();
    let override_path = override_dir.path().join("custom-oscrc");
    fs::write(&override_path, "").unwrap();

    let xdg = guard.xdg_oscrc();
    fs::create_dir_all(xdg.parent().unwrap()).unwrap();
    fs::write(&xdg, "").unwrap();
    let home = guard.home_oscrc();
    fs::create_dir_all(home.parent().unwrap()).unwrap();
    fs::write(&home, "").unwrap();

    guard.set_osc_config(&override_path);
    assert_eq!(oscrc::default_conffile(), override_path);
}

#[test]
#[serial(osc_config_env)]
fn discovery_prefers_xdg_when_it_exists() {
    // The XDG oscrc is used when present (with no ~/.oscrc).
    let guard = EnvGuard::new();
    let xdg = guard.xdg_oscrc();
    fs::create_dir_all(xdg.parent().unwrap()).unwrap();
    fs::write(&xdg, "").unwrap();
    assert_eq!(oscrc::default_conffile(), xdg);
}

#[test]
#[serial(osc_config_env)]
fn discovery_falls_back_to_home_oscrc() {
    // ~/.oscrc is used when only it exists (no XDG file).
    let guard = EnvGuard::new();
    let home = guard.home_oscrc();
    fs::create_dir_all(home.parent().unwrap()).unwrap();
    fs::write(&home, "").unwrap();
    assert_eq!(oscrc::default_conffile(), home);
}

#[test]
#[serial(osc_config_env)]
fn discovery_default_is_xdg_when_nothing_exists() {
    // With neither file present, the XDG path is returned as the default.
    let guard = EnvGuard::new();
    assert_eq!(oscrc::default_conffile(), guard.xdg_oscrc());
}

#[cfg(unix)]
#[test]
#[serial(osc_config_env)]
fn discovery_warns_when_both_locations_exist() {
    // Both XDG and ~/.oscrc present: XDG wins and a warning is logged.
    let guard = EnvGuard::new();
    let xdg = guard.xdg_oscrc();
    fs::create_dir_all(xdg.parent().unwrap()).unwrap();
    fs::write(&xdg, "").unwrap();
    let home = guard.home_oscrc();
    fs::create_dir_all(home.parent().unwrap()).unwrap();
    fs::write(&home, "").unwrap();

    let mut result = None;
    let logs = capture_logs_sync(|| result = Some(oscrc::default_conffile()));

    assert_eq!(result.unwrap(), xdg);
    assert!(
        logs.contains("multiple oscrc files detected"),
        "logs: {logs}"
    );
}
