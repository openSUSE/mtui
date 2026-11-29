//! `mtui-config` — TOML config parsing and XDG path resolution for mtui.
//!
//! Loads the `mtui.toml` file, resolved highest-precedence first from the
//! `--config` flag, `$MTUI_CONF`, the XDG per-user file
//! (`$XDG_CONFIG_HOME/mtui/mtui.toml`), the home dotfile (`~/.mtui.toml`), then
//! `/etc/mtui.toml`. The behavioural contract is: sectioned options, documented
//! defaults for missing keys, and **lenient loading** — a bad or missing file is
//! logged and skipped, never fatal.
//!
//! Every option section mtui understands is modelled here (see [`options`]);
//! CLI-argument merging lives with the `clap` args structs that own it,
//! `mtui_core::args` for the REPL and `mtui_mcp::args` for the MCP server.

pub mod atomic;
pub mod error;
pub mod options;
pub mod paths;

use std::path::{Path, PathBuf};

pub(crate) use error::{ConfigError, Position};
pub use options::{Config, SslVerify};
pub(crate) use paths::config_search_paths;
pub use paths::data_dir;

use options::RawConfig;
use serde::Deserialize as _;

impl Config {
    /// Load configuration from the resolved search paths.
    ///
    /// `explicit` is the optional `--config` path. Files are merged
    /// **lowest-precedence first** (see `config_search_paths`): `/etc` →
    /// `~/.mtui.toml` → the XDG file, so a per-user file overrides `/etc` on
    /// shared keys. An absent file is skipped silently, an unreadable or
    /// unparseable one is logged at ERROR and skipped — loading never
    /// hard-fails, and absent options take their documented defaults.
    #[must_use]
    pub fn load(explicit: Option<PathBuf>) -> Self {
        let mut merged = RawConfig::default();
        for path in config_search_paths(explicit) {
            match read_file(&path) {
                Ok(Some(raw)) => merged.merge(raw),
                Ok(None) => { /* absent file: not an error */ }
                Err(err) => {
                    tracing::error!(
                        path = %path.display(),
                        error = %err,
                        "ignoring config file that failed to load; using defaults for its options"
                    );
                }
            }
        }
        Config::from_raw(merged)
    }
}

/// Read and parse a single config file.
///
/// * `Ok(Some(raw))` — the file existed and parsed cleanly.
/// * `Ok(None)` — the file does not exist (a normal, non-error condition).
/// * `Err(_)` — the file existed but could not be read or was invalid TOML.
fn read_file(path: &Path) -> Result<Option<RawConfig>, ConfigError> {
    let contents = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(ConfigError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    // The grammar's reasons are fixed text; serde's quote the value.
    let syntax_err = |err: toml::de::Error| {
        let reason = err.message().to_owned();
        parse_error(path, &contents, &err, reason)
    };
    let type_err = |err: toml::de::Error| {
        parse_error(path, &contents, &err, reason_without_value(err.message()))
    };
    let raw = RawConfig::deserialize(toml::Deserializer::parse(&contents).map_err(syntax_err)?)
        .map_err(type_err)?;
    Ok(Some(raw))
}

/// A parse error by position and reason only: `toml::de::Error`'s `Display`
/// quotes the source line.
fn parse_error(path: &Path, contents: &str, err: &toml::de::Error, reason: String) -> ConfigError {
    ConfigError::TomlAt {
        path: path.to_path_buf(),
        position: err.span().and_then(|span| position(contents, span.start)),
        reason,
    }
}

/// serde's reason without the value it quotes from the file; a shape not
/// recognised here is not shown at all.
fn reason_without_value(message: &str) -> String {
    const NOT_SHOWN: &str = "reason not shown";
    // These end without an expectation, so a name quoted before them could fake one.
    if message.ends_with(", there are no variants") || message.ends_with(", there are no fields") {
        return NOT_SHOWN.to_owned();
    }
    // Otherwise serde appends its expectation last, so the last match is its own.
    let Some((head, expected)) = message.rsplit_once(", expected ") else {
        let fixed = [
            "integer number overflowed",
            "floating-point number overflowed",
        ];
        let names_own_field = |prefix: &str| {
            message
                .strip_prefix(prefix)
                .and_then(|field| field.strip_prefix('`')?.strip_suffix('`'))
                .is_some_and(|field| {
                    !field.is_empty()
                        && field
                            .bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                })
        };
        return if fixed.contains(&message)
            || names_own_field("missing field ")
            || names_own_field("duplicate field ")
        {
            message.to_owned()
        } else {
            NOT_SHOWN.to_owned()
        };
    };
    let head = if let Some(unexpected) = head.strip_prefix("invalid type: ") {
        unexpected_kind(unexpected).map(|kind| format!("invalid type: {kind}"))
    } else if let Some(unexpected) = head.strip_prefix("invalid value: ") {
        unexpected_kind(unexpected).map(|kind| format!("invalid value: {kind}"))
    } else if head
        .strip_prefix("invalid length ")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    {
        Some(head.to_owned())
    } else if head.starts_with("unknown variant ") {
        Some("unknown variant".to_owned())
    } else if head.starts_with("unknown field ") {
        Some("unknown field".to_owned())
    } else {
        None
    };
    head.map_or_else(
        || NOT_SHOWN.to_owned(),
        |head| format!("{head}, expected {expected}"),
    )
}

/// The kind of serde's `Unexpected`, without the value its `Display` quotes.
fn unexpected_kind(unexpected: &str) -> Option<&'static str> {
    const QUOTING: &[(&str, &str)] = &[
        ("boolean `", "boolean"),
        ("integer `", "integer"),
        ("floating point `", "floating point"),
        ("character `", "character"),
        ("string \"", "string"),
    ];
    const BARE: &[&str] = &[
        "byte array",
        "unit value",
        "Option value",
        "newtype struct",
        "sequence",
        "map",
        "enum",
        "unit variant",
        "newtype variant",
        "tuple variant",
        "struct variant",
    ];
    QUOTING
        .iter()
        .find(|(prefix, _)| unexpected.starts_with(prefix))
        .map(|(_, kind)| *kind)
        .or_else(|| BARE.iter().find(|kind| **kind == unexpected).copied())
}

/// The position of byte `offset`, skipping a leading byte order mark.
fn position(contents: &str, offset: usize) -> Option<Position> {
    let before = contents.get(..offset)?;
    let before = before.strip_prefix('\u{feff}').unwrap_or(before);
    let line_start = before.rfind('\n').map_or(0, |nl| nl + 1);
    Some(Position {
        line: before.matches('\n').count() + 1,
        column: before[line_start..].chars().count() + 1,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_tmp(name: &str, body: &str) -> PathBuf {
        let mut dir = std::env::temp_dir();
        dir.push(format!("mtui-config-test-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(body.as_bytes()).unwrap();
        path
    }

    #[test]
    fn load_missing_file_yields_defaults() {
        let path = std::env::temp_dir().join("mtui-config-does-not-exist.toml");
        let cfg = Config::load(Some(path));
        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn load_reads_values_from_explicit_file() {
        let path = write_tmp(
            "explicit.toml",
            "[connection]\nconnection_timeout = 600\n\n[url]\nbugzilla = \"https://bz.example\"\n",
        );
        let cfg = Config::load(Some(path));
        assert_eq!(cfg.connection_timeout, 600);
        assert_eq!(cfg.bugzilla_url, "https://bz.example");
        assert_eq!(cfg.reports_url, "https://qam.suse.de/testreports");
    }

    #[test]
    fn reboot_backoff_options_have_expected_defaults() {
        let d = Config::default();
        assert_eq!(d.reboot_timeout, 10);
        assert_eq!(d.reboot_retries, 10);
    }

    #[test]
    fn load_reads_reboot_backoff_options() {
        let path = write_tmp(
            "reboot.toml",
            "[connection]\nreboot_timeout = 20\nreboot_retries = 5\n",
        );
        let cfg = Config::load(Some(path));
        assert_eq!(cfg.reboot_timeout, 20);
        assert_eq!(cfg.reboot_retries, 5);
    }

    #[test]
    fn mcp_max_output_bytes_defaults_to_100k() {
        assert_eq!(Config::default().mcp_max_output_bytes, 100_000);
    }

    #[test]
    fn load_reads_mcp_max_output_bytes() {
        let path = write_tmp("mcp.toml", "[mcp]\nmax_output_bytes = 4096\n");
        let cfg = Config::load(Some(path));
        assert_eq!(cfg.mcp_max_output_bytes, 4096);
    }

    #[test]
    fn mcp_max_input_bytes_defaults_to_10m() {
        assert_eq!(Config::default().mcp_max_input_bytes, 10_000_000);
    }

    #[test]
    fn load_reads_mcp_max_input_bytes() {
        let path = write_tmp("mcp_in.toml", "[mcp]\nmax_input_bytes = 8192\n");
        let cfg = Config::load(Some(path));
        assert_eq!(cfg.mcp_max_input_bytes, 8192);
    }

    #[test]
    fn mcp_max_request_bytes_defaults_to_10m() {
        assert_eq!(Config::default().mcp_max_request_bytes, 10_000_000);
    }

    #[test]
    fn load_reads_mcp_max_request_bytes() {
        let path = write_tmp("mcp_req.toml", "[mcp]\nmax_request_bytes = 8192\n");
        let cfg = Config::load(Some(path));
        assert_eq!(cfg.mcp_max_request_bytes, 8192);
    }

    #[test]
    fn mcp_session_bounds_have_expected_defaults() {
        let d = Config::default();
        assert_eq!(d.mcp_session_cap, 32);
        assert_eq!(d.mcp_session_idle_timeout, 14_400);
        assert_eq!(d.mcp_sweep_parallel, 4);
    }

    #[test]
    fn load_reads_mcp_session_bounds() {
        let path = write_tmp(
            "mcp-session.toml",
            "[mcp]\nsession_cap = 8\nsession_idle_timeout = 120\nsweep_parallel = 2\n",
        );
        let cfg = Config::load(Some(path));
        assert_eq!(cfg.mcp_session_cap, 8);
        assert_eq!(cfg.mcp_session_idle_timeout, 120);
        assert_eq!(cfg.mcp_sweep_parallel, 2);
    }

    #[test]
    fn mcp_job_limits_default_to_conservative_values() {
        let d = Config::default();
        assert_eq!(d.mcp_max_active_jobs, 16);
        assert_eq!(d.mcp_max_completed_jobs, 128);
    }

    #[test]
    fn load_reads_mcp_job_limits() {
        let path = write_tmp(
            "mcp-jobs.toml",
            "[mcp]\nmax_active_jobs = 4\nmax_completed_jobs = 10\n",
        );
        let cfg = Config::load(Some(path));
        assert_eq!(cfg.mcp_max_active_jobs, 4);
        assert_eq!(cfg.mcp_max_completed_jobs, 10);
    }

    #[test]
    fn mcp_job_limits_zero_disables() {
        // `0` is a valid "disabled" sentinel (not clamped like session_cap).
        let path = write_tmp(
            "mcp-jobs-zero.toml",
            "[mcp]\nmax_active_jobs = 0\nmax_completed_jobs = 0\n",
        );
        let cfg = Config::load(Some(path));
        assert_eq!(cfg.mcp_max_active_jobs, 0);
        assert_eq!(cfg.mcp_max_completed_jobs, 0);
    }

    #[test]
    fn mcp_profile_defaults_to_full_with_empty_overrides() {
        let d = Config::default();
        assert_eq!(d.mcp_profile, "full");
        assert!(d.mcp_tools_allow.is_empty());
        assert!(d.mcp_tools_deny.is_empty());
    }

    #[test]
    fn load_reads_mcp_profile_and_tool_overrides() {
        let path = write_tmp(
            "mcp-profile.toml",
            "[mcp]\nprofile = \"core\"\ntools_allow = [\"whoami\"]\ntools_deny = [\"run\", \"update\"]\n",
        );
        let cfg = Config::load(Some(path));
        assert_eq!(cfg.mcp_profile, "core");
        assert_eq!(cfg.mcp_tools_allow, vec!["whoami".to_owned()]);
        assert_eq!(
            cfg.mcp_tools_deny,
            vec!["run".to_owned(), "update".to_owned()]
        );
    }

    #[test]
    fn load_malformed_file_logs_and_falls_back_to_defaults() {
        let path = write_tmp("broken.toml", "connection_timeout = = 42\n");
        let cfg = Config::load(Some(path));
        assert_eq!(cfg.connection_timeout, 300);
    }

    #[test]
    fn load_wrong_type_logs_and_falls_back() {
        // A serde type error is logged and skipped, not a crash.
        let path = write_tmp("typed.toml", "[connection]\nconnection_timeout = \"abc\"\n");
        let cfg = Config::load(Some(path));
        assert_eq!(cfg.connection_timeout, 300);
    }

    #[test]
    fn read_file_reports_none_for_absent() {
        let path = std::env::temp_dir().join("mtui-config-absent-xyz.toml");
        assert!(matches!(read_file(&path), Ok(None)));
    }

    #[test]
    fn read_file_parses_ssl_verify_path() {
        let path = write_tmp("ssl.toml", "[mtui]\nssl_verify = \"/etc/ca.pem\"\n");
        let cfg = Config::load(Some(path));
        assert_eq!(
            cfg.ssl_verify,
            SslVerify::CaBundle(PathBuf::from("/etc/ca.pem"))
        );
    }

    #[test]
    fn load_ssl_verify_native_bool_false_disables() {
        // A native TOML boolean, not just the string spellings, must disable it.
        let path = write_tmp("ssl_bool.toml", "[mtui]\nssl_verify = false\n");
        assert_eq!(Config::load(Some(path)).ssl_verify, SslVerify::Disabled);
    }

    #[test]
    fn load_ssl_verify_native_bool_true_enables() {
        let path = write_tmp("ssl_bool_t.toml", "[mtui]\nssl_verify = true\n");
        assert_eq!(Config::load(Some(path)).ssl_verify, SslVerify::Enabled);
    }

    #[test]
    fn empty_file_is_all_defaults() {
        let path = write_tmp("empty.toml", "");
        assert_eq!(Config::load(Some(path)), Config::default());
    }

    /// The rendered parse error and the fields logged for it, for one file
    /// holding `body`.
    fn parse_failure(body: &str) -> (String, String, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mtui.toml");
        std::fs::write(&path, body).unwrap();
        let rendered = match read_file(&path) {
            Err(err) => err.to_string(),
            Ok(_) => panic!("{body:?} parsed"),
        };
        let logs = crate::options::tests::capture_fields(|| {
            let _ = Config::load(Some(path.clone()));
        });
        (path.display().to_string(), rendered, logs)
    }

    /// Asserts `body` fails at `position` for `reason`, naming the file there
    /// and in the log, without any of `fragments`.
    fn assert_parse_failure(body: &str, position: &str, reason: &str, fragments: &[&str]) {
        let (file, rendered, logs) = parse_failure(body);
        let expected = format!("failed to parse config file {file} at {position}: {reason}");
        assert_eq!(rendered, expected, "{body:?}");
        assert!(logs.contains(&expected), "{body:?}: {logs}");
        for fragment in fragments {
            assert!(!rendered.contains(fragment), "{body:?} leaked: {rendered}");
            assert!(!logs.contains(fragment), "{body:?} leaked: {logs}");
        }
    }

    const TOKEN_FRAGMENTS: &[&str] = &["SENTINEL", "4711"];

    #[test]
    fn a_parse_error_on_a_token_names_its_position_but_never_its_value() {
        let unquoted = "string values must be quoted, expected literal string";
        let unterminated = "invalid basic string, expected `\"`";
        for table in ["gitea", "slack"] {
            for (body, position, reason) in [
                (
                    "token = SENTINEL-TOKEN-4711\n",
                    "line 2, column 9",
                    unquoted,
                ),
                (
                    "token = \"SENTINEL-TOKEN-4711\n",
                    "line 2, column 29",
                    unterminated,
                ),
                (
                    "token = [\"SENTINEL-TOKEN-4711\"]\n",
                    "line 2, column 9",
                    "invalid type: sequence, expected a string",
                ),
                (
                    "token = 4711471147\n",
                    "line 2, column 9",
                    "invalid type: integer, expected a string",
                ),
                (
                    "token = { value = \"SENTINEL-TOKEN-4711\" }\n",
                    "line 2, column 9",
                    "invalid type: map, expected a string",
                ),
            ] {
                assert_parse_failure(
                    &format!("[{table}]\n{body}"),
                    position,
                    reason,
                    TOKEN_FRAGMENTS,
                );
            }
        }
    }

    #[test]
    fn an_unterminated_multi_line_token_is_never_quoted() {
        assert_parse_failure(
            "[gitea]\ntoken = \"\"\"\nSENTINEL-TOKEN-4711\n",
            "line 4, column 1",
            "invalid multi-line basic string, expected `\"`",
            TOKEN_FRAGMENTS,
        );
    }

    #[test]
    fn a_token_in_the_wrong_place_is_never_quoted() {
        for (body, position, reason) in [
            (
                "gitea = \"SENTINEL-TOKEN-4711\"\n",
                "line 1, column 9",
                "invalid type: string, expected struct GiteaSection",
            ),
            (
                "slack = \"SENTINEL-TOKEN-4711\"\n",
                "line 1, column 9",
                "invalid type: string, expected struct SlackSection",
            ),
            (
                "[slack]\nenabled = \"SENTINEL-TOKEN-4711\"\n",
                "line 2, column 11",
                "invalid type: string, expected a boolean",
            ),
            (
                "[slack]\npoll_interval = \"SENTINEL-TOKEN-4711\"\n",
                "line 2, column 17",
                "invalid type: string, expected u64",
            ),
            (
                "[slack]\npoll_interval = -4711\n",
                "line 2, column 17",
                "invalid value: integer, expected u64",
            ),
            (
                "[slack]\nenabled = 47.11\n",
                "line 2, column 11",
                "invalid type: floating point, expected a boolean",
            ),
            (
                "[slack]\nchannel = true\n",
                "line 2, column 11",
                "invalid type: boolean, expected a string",
            ),
        ] {
            assert_parse_failure(body, position, reason, TOKEN_FRAGMENTS);
        }
    }

    #[test]
    fn a_token_in_an_inline_table_is_never_quoted() {
        assert_parse_failure(
            "gitea = { url = \"https://src.example\", token = SENTINEL-TOKEN-4711 }\n",
            "line 1, column 48",
            "string values must be quoted, expected literal string",
            TOKEN_FRAGMENTS,
        );
        assert_parse_failure(
            "gitea = { token = \"SENTINEL-TOKEN-4711\", url = 42 }\n",
            "line 1, column 48",
            "invalid type: integer, expected a string",
            TOKEN_FRAGMENTS,
        );
    }

    #[test]
    fn a_mistake_after_a_multi_line_token_names_its_own_line() {
        assert_parse_failure(
            "[slack]\ntoken = \"\"\"\nSENTINEL-TOKEN-4711\n\"\"\"\nenabled = \"yes\"\n",
            "line 5, column 11",
            "invalid type: string, expected a boolean",
            TOKEN_FRAGMENTS,
        );
    }

    #[test]
    fn a_mistake_on_an_ordinary_line_names_its_line_and_column() {
        assert_parse_failure(
            "[connection]\nconnection_timeout = \"abc\"\n",
            "line 2, column 22",
            "invalid type: string, expected u64",
            &["abc"],
        );
        assert_parse_failure(
            "[mtui]\nuser = = 1\n",
            "line 2, column 8",
            "extra `=`, expected nothing",
            &["user ="],
        );
    }

    #[test]
    fn a_column_counts_characters_and_skips_a_byte_order_mark() {
        assert_parse_failure(
            "[mtui]\nuser = \"\u{e4}\u{f6}\u{fc}\" = 1\n",
            "line 2, column 14",
            "unexpected key or value, expected newline, `#`",
            &[],
        );
        assert_parse_failure(
            "\u{feff}user = = 1\n",
            "line 1, column 8",
            "extra `=`, expected nothing",
            &[],
        );
    }

    #[test]
    fn every_serde_reason_shape_drops_the_value_it_quotes() {
        use serde::de::{Error as _, Unexpected, value::Error};
        for (err, reason) in [
            (
                Error::invalid_type(Unexpected::Str("SENTINEL, expected x"), &"u64"),
                "invalid type: string, expected u64",
            ),
            (
                Error::invalid_type(Unexpected::Char('S'), &"a string"),
                "invalid type: character, expected a string",
            ),
            (
                Error::invalid_type(Unexpected::Other("SENTINEL"), &"a string"),
                "reason not shown",
            ),
            (
                Error::invalid_value(Unexpected::Unsigned(4711), &"a port"),
                "invalid value: integer, expected a port",
            ),
            (
                Error::invalid_length(3, &"two names"),
                "invalid length 3, expected two names",
            ),
            (
                Error::unknown_variant("SENTINEL", &["full", "core"]),
                "unknown variant, expected `full` or `core`",
            ),
            (Error::unknown_variant("SENTINEL", &[]), "reason not shown"),
            (
                Error::unknown_field("SENTINEL", &["url"]),
                "unknown field, expected `url`",
            ),
            (Error::unknown_field("SENTINEL", &[]), "reason not shown"),
            (
                Error::unknown_variant("x, expected SENTINEL", &[]),
                "reason not shown",
            ),
            (
                Error::unknown_field("x, expected SENTINEL", &[]),
                "reason not shown",
            ),
            (
                Error::custom("invalid length SENTINEL, expected x"),
                "reason not shown",
            ),
            (Error::missing_field("token"), "missing field `token`"),
            (Error::duplicate_field("token"), "duplicate field `token`"),
            (
                Error::custom("duplicate field `SENTINEL-4711`"),
                "reason not shown",
            ),
            (Error::custom("SENTINEL"), "reason not shown"),
            (
                Error::custom("integer number overflowed"),
                "integer number overflowed",
            ),
        ] {
            assert_eq!(reason_without_value(&err.to_string()), reason, "{err}");
        }
    }

    /// The grammar's reasons are fixed text in this toml release; one that
    /// starts quoting the input must fail here.
    #[test]
    fn a_syntax_error_reason_never_quotes_the_input() {
        for body in [
            "user = SENTINEL\n",
            "user = \"SENTINEL\\q\"\n",
            "user = 12SENTINEL\n",
            "user = 0xSENTINEL\n",
            "SENTINEL = 1\nSENTINEL = 2\n",
            "[SENTINEL x]\n",
            "[mtui]\nSENTINEL = 1\nSENTINEL.x = 2\n",
            "SENTINEL = { a = 1 }\nSENTINEL.b = 2\n",
        ] {
            let (file, rendered, logs) = parse_failure(body);
            assert!(
                rendered.starts_with(&format!("failed to parse config file {file} at line ")),
                "{body:?}: {rendered}"
            );
            assert!(
                !rendered.contains("SENTINEL"),
                "{body:?} leaked: {rendered}"
            );
            assert!(
                logs.contains(&rendered) && !logs.contains("SENTINEL"),
                "{body:?}: {logs}"
            );
        }
    }
}
