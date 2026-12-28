//! The `config` command (`show` / `set`).

use async_trait::async_trait;
use clap::{Arg, ArgMatches, Command as ClapCommand};
use mtui_config::{Config, SslVerify};
use mtui_datasources::sanitize_url;

use crate::command::{Command, Scope};
use crate::display::sanitize_external;
use crate::engine::command_parser;
use crate::error::{CommandError, CommandResult};
use crate::session::Session;

/// The configuration attributes exposed to `show`, each with a value renderer.
///
/// [`Config`] is a typed struct with no reflection, so this mapping is spelled
/// out — the one place `show`/`set` and completion agree on the surface.
fn attr_value(config: &Config, attr: &str) -> Option<String> {
    if !ATTRS.contains(&attr) {
        return None;
    }
    let v = match attr {
        "template_dir" => config.template_dir.display().to_string(),
        "session_user" => config.session_user.clone(),
        "install_logs" => config.install_logs.display().to_string(),
        "ssl_verify" => ssl_verify_to_string(&config.ssl_verify),
        "connection_timeout" => config.connection_timeout.to_string(),
        "connect_timeout" => config.connect_timeout.to_string(),
        "reboot_timeout" => config.reboot_timeout.to_string(),
        "reboot_retries" => config.reboot_retries.to_string(),
        "reboot_poll_interval" => config.reboot_poll_interval.to_string(),
        "max_parallel" => config.max_parallel.to_string(),
        "ssh_strict_host_key_checking" => config.ssh_strict_host_key_checking.clone(),
        "refhosts_resolvers" => config.refhosts_resolvers.clone(),
        "refhosts_https_uri" => config.refhosts_https_uri.clone(),
        "refhosts_https_expiration" => config.refhosts_https_expiration.to_string(),
        "refhosts_path" => config.refhosts_path.display().to_string(),
        "bugzilla_url" => config.bugzilla_url.clone(),
        "reports_url" => config.reports_url.clone(),
        "fancy_reports_url" => config.fancy_reports_url.clone(),
        "qem_dashboard_api" => config.qem_dashboard_api.clone(),
        "teregen_api" => config.teregen_api.clone(),
        "teregen_api_v2" => config.teregen_api_v2.clone(),
        "openqa_instance" => config.openqa_instance.clone(),
        "openqa_instance_baremetal" => config.openqa_instance_baremetal.clone(),
        // Never verbatim: it would land in scrollback and logs.
        "gitea_token" => {
            if config.gitea_token.is_empty() {
                String::new()
            } else {
                SECRET_MASK.to_owned()
            }
        }
        "obs_user" => config.obs_user.clone().unwrap_or_default(),
        "obs_sshkey" => config.obs_sshkey.clone().unwrap_or_default(),
        "gitea_url" => config.gitea_url.clone(),
        "gitea_pulls_repo" => config.gitea_pulls_repo.clone(),
        "gitea_kernel_pulls_repo" => config.gitea_kernel_pulls_repo.clone(),
        // Also a secret.
        "slack_token" => {
            if config.slack_token.is_empty() {
                String::new()
            } else {
                SECRET_MASK.to_owned()
            }
        }
        "slack_enabled" => config.slack_enabled.to_string(),
        "slack_channel" => config.slack_channel.clone(),
        "slack_api_url" => config.slack_api_url.clone(),
        "slack_poll_interval" => config.slack_poll_interval.to_string(),
        "slack_watch_timeout" => config.slack_watch_timeout.to_string(),
        "report_approve_check" => config.report_approve_check.to_string(),
        "report_approve_override_mcp" => config.report_approve_override_mcp.to_string(),
        "report_artifact_put_host_mcp" => config.report_artifact_put_host_mcp.to_string(),
        "lint_accepted_gap_arches" => config.lint_accepted_gap_arches.join(", "),
        "target_tempdir" => config.target_tempdir.display().to_string(),
        "target_protected_packages" => config.target_protected_packages.join(", "),
        "target_required_packages" => config.target_required_packages.join(", "),
        "target_min_root_free" => config.target_min_root_free.to_string(),
        "lock_reap_stale" => config.lock_reap_stale.to_string(),
        "lock_stale_age" => config.lock_stale_age.to_string(),
        "pool_reap_stale" => config.pool_reap_stale.to_string(),
        "pool_stale_age" => config.pool_stale_age.to_string(),
        "lock_pi_autolock" => config.lock_pi_autolock.to_string(),
        "lock_wait" => config.lock_wait.to_string(),
        "lock_wait_poll" => config.lock_wait_poll.to_string(),
        "lock_lease_age" => config.lock_lease_age.to_string(),
        _ => return None,
    };
    Some(v)
}

/// Stands in for a set secret, so a credential never reaches the display buffer
/// (terminal scrollback or MCP output) via `show` or `set`.
const SECRET_MASK: &str = "<set>";

/// Whether `attr` names a secret whose value must never be echoed. The single
/// source of truth for `show`'s mask, `set`'s redacted acknowledgement, and the
/// MCP audit record's argument redaction.
pub fn is_secret_attr(attr: &str) -> bool {
    matches!(attr, "gitea_token" | "slack_token")
}

/// Renders an [`SslVerify`] back to the form `config set` and the config file
/// accept, so `show` round-trips into `set`.
fn ssl_verify_to_string(v: &SslVerify) -> String {
    match v {
        SslVerify::Enabled => "true".to_owned(),
        SslVerify::Disabled => "false".to_owned(),
        SslVerify::CaBundle(path) => path.display().to_string(),
    }
}

/// MCP surface criterion: a headless client (`!is_repl`) gets only what it needs
/// to operate the session — endpoint URLs (userinfo-stripped) and operational
/// tunables. Operator-local values stay on the REPL. Secrets stay `<set>` on
/// both surfaces.
///
/// Single-change unit with `attr_value`, `MCP_URL_ATTRS` and `ATTRS`: adding an
/// attribute updates all applicable lists, or the subset assertions fail.
const MCP_HIDDEN_ATTRS: &[&str] = &[
    "template_dir",
    "session_user",
    "refhosts_path",
    "obs_user",
    "obs_sshkey",
];

/// Endpoint-valued attributes, shown userinfo-stripped on the MCP surface (a
/// no-op when no userinfo is present, so clean defaults render identically).
/// Part of the `attr_value`/`MCP_HIDDEN_ATTRS`/`ATTRS` single-change unit.
const MCP_URL_ATTRS: &[&str] = &[
    "refhosts_https_uri",
    "bugzilla_url",
    "reports_url",
    "fancy_reports_url",
    "qem_dashboard_api",
    "teregen_api",
    "teregen_api_v2",
    "openqa_instance",
    "openqa_instance_baremetal",
    "gitea_url",
    "slack_api_url",
];

/// Whether `show` refuses `attr` headlessly: the operator-local paths/login,
/// plus an `ssl_verify` CA-bundle path (`true`/`false` is session posture the
/// client acts on, so it stays).
fn is_mcp_hidden(attr: &str, config: &Config) -> bool {
    if MCP_HIDDEN_ATTRS.contains(&attr) {
        return true;
    }
    attr == "ssl_verify" && matches!(config.ssl_verify, SslVerify::CaBundle(_))
}

/// The MCP-visible rendering of a shown value: userinfo-stripped for endpoint
/// attributes, verbatim otherwise.
fn mcp_shown_value(attr: &str, value: &str) -> String {
    if MCP_URL_ATTRS.contains(&attr) {
        sanitize_url(value)
    } else {
        value.to_owned()
    }
}

/// The headless (`!is_repl`) half of `show`: the no-argument bulk dump is
/// refused (name attributes explicitly), operator-local values are refused,
/// endpoints print userinfo-stripped. Unknown names fail as they do on REPL.
fn show_headless(session: &mut Session, requested: &[String]) -> CommandResult {
    if requested.is_empty() {
        return Err(CommandError::Other(
            "config show with no attribute is refused on this surface; \
             name the attribute(s) explicitly"
                .to_owned(),
        ));
    }
    let width = requested.iter().map(String::len).max().unwrap_or(0);
    let mut rows: Vec<String> = Vec::new();
    for attr in requested {
        if !ATTRS.contains(&attr.as_str()) {
            return Err(CommandError::Other(format!("unknown attribute: {attr}")));
        }
        let Some(value) = attr_value(&session.config, attr) else {
            return Err(CommandError::Other(format!("unknown attribute: {attr}")));
        };
        if is_mcp_hidden(attr, &session.config) {
            return Err(CommandError::Other(format!(
                "config show: '{attr}' is not exposed on this surface"
            )));
        }
        rows.push(format!(
            "{attr:<width$} = {:?}",
            mcp_shown_value(attr, &value)
        ));
    }
    print_notices(session);
    for row in rows {
        session.display.println(&row);
    }
    Ok(())
}

/// Characters of one notice `config show` prints.
const NOTICE_LIMIT: usize = 500;

/// What loading the config files ignored, ahead of the values it explains.
/// Headless output shows paths under the home directory as `~/…`.
fn print_notices(session: &mut Session) {
    let home = if session.is_repl {
        None
    } else {
        session.config.source.home.as_deref()
    };
    for notice in &session.config.notices {
        let line = sanitize_external(&notice.render(home), Some(NOTICE_LIMIT));
        session.display.println(&format!("note: {line}"));
    }
}

/// The attribute names `show` lists when given none, in a stable order.
/// Part of the `attr_value`/`MCP_HIDDEN_ATTRS`/`MCP_URL_ATTRS` single-change unit.
const ATTRS: [&str; 51] = [
    "template_dir",
    "session_user",
    "install_logs",
    "ssl_verify",
    "connection_timeout",
    "connect_timeout",
    "reboot_timeout",
    "reboot_retries",
    "reboot_poll_interval",
    "max_parallel",
    "ssh_strict_host_key_checking",
    "refhosts_resolvers",
    "refhosts_https_uri",
    "refhosts_https_expiration",
    "refhosts_path",
    "bugzilla_url",
    "reports_url",
    "fancy_reports_url",
    "qem_dashboard_api",
    "teregen_api",
    "teregen_api_v2",
    "openqa_instance",
    "openqa_instance_baremetal",
    "obs_user",
    "obs_sshkey",
    "gitea_token",
    "gitea_url",
    "gitea_pulls_repo",
    "gitea_kernel_pulls_repo",
    "slack_enabled",
    "slack_token",
    "slack_channel",
    "slack_api_url",
    "slack_poll_interval",
    "slack_watch_timeout",
    "report_approve_check",
    "report_approve_override_mcp",
    "report_artifact_put_host_mcp",
    "lint_accepted_gap_arches",
    "target_tempdir",
    "target_protected_packages",
    "target_required_packages",
    "target_min_root_free",
    "lock_reap_stale",
    "lock_stale_age",
    "pool_reap_stale",
    "pool_stale_age",
    "lock_pi_autolock",
    "lock_wait",
    "lock_wait_poll",
    "lock_lease_age",
];

const fn str_eq(a: &str, b: &str) -> bool {
    let a = a.as_bytes();
    let b = b.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

const fn attrs_contains<const N: usize>(haystack: &[&str; N], needle: &str) -> bool {
    let mut i = 0;
    while i < N {
        if str_eq(haystack[i], needle) {
            return true;
        }
        i += 1;
    }
    false
}

const _: () = {
    let mut i = 0;
    while i < MCP_URL_ATTRS.len() {
        assert!(
            attrs_contains(&ATTRS, MCP_URL_ATTRS[i]),
            "MCP_URL_ATTRS must stay a subset of ATTRS"
        );
        i += 1;
    }
    let mut j = 0;
    while j < MCP_HIDDEN_ATTRS.len() {
        assert!(
            attrs_contains(&ATTRS, MCP_HIDDEN_ATTRS[j]),
            "MCP_HIDDEN_ATTRS must stay a subset of ATTRS"
        );
        j += 1;
    }
};

/// `raw` when it is empty or an `owner/repo`.
fn repo_path(raw: &str) -> Result<String, String> {
    if !raw.is_empty() && !mtui_config::is_repo_path(raw) {
        return Err(format!("invalid owner/repo: {raw}"));
    }
    Ok(raw.to_owned())
}

/// Parses `raw` for `attr` and stores it. An invalid value leaves the
/// attribute unchanged.
fn set_attr(config: &mut Config, attr: &str, raw: &str) -> Result<(), String> {
    let parse_bool = |s: &str| match s {
        "1" | "yes" | "true" | "on" => Ok(true),
        "0" | "no" | "false" | "off" => Ok(false),
        other => Err(format!("invalid boolean: {other}")),
    };
    let parse_u64 = |s: &str| {
        s.parse::<u64>()
            .map_err(|e| format!("invalid integer: {e}"))
    };
    // For the keys the loader guards with `validated_positive!`: runtime `set`
    // must reject 0 too, or it could store a value the file would refuse.
    let parse_positive_u64 = |s: &str| match s.parse::<u64>() {
        Ok(0) => Err("expected a positive integer greater than 0".to_owned()),
        Ok(value) => Ok(value),
        Err(e) => Err(format!("invalid integer: {e}")),
    };

    match attr {
        "session_user" => config.session_user = raw.to_owned(),
        "ssh_strict_host_key_checking" => config.ssh_strict_host_key_checking = raw.to_owned(),
        "refhosts_resolvers" => config.refhosts_resolvers = raw.to_owned(),
        "refhosts_https_uri" => config.refhosts_https_uri = raw.to_owned(),
        "bugzilla_url" => config.bugzilla_url = raw.to_owned(),
        "reports_url" => config.reports_url = raw.to_owned(),
        "fancy_reports_url" => config.fancy_reports_url = raw.to_owned(),
        "qem_dashboard_api" => config.qem_dashboard_api = raw.to_owned(),
        "teregen_api" => config.teregen_api = raw.to_owned(),
        "teregen_api_v2" => config.teregen_api_v2 = raw.to_owned(),
        "openqa_instance" => config.openqa_instance = raw.to_owned(),
        "openqa_instance_baremetal" => config.openqa_instance_baremetal = raw.to_owned(),
        "gitea_token" => config.gitea_token = raw.to_owned(),
        "gitea_url" => config.gitea_url = raw.to_owned(),
        "gitea_pulls_repo" => config.gitea_pulls_repo = repo_path(raw)?,
        "gitea_kernel_pulls_repo" => config.gitea_kernel_pulls_repo = repo_path(raw)?,
        "slack_token" => config.slack_token = raw.to_owned(),
        "slack_channel" => config.slack_channel = raw.to_owned(),
        "slack_api_url" => config.slack_api_url = raw.to_owned(),
        "slack_enabled" => config.slack_enabled = parse_bool(raw)?,
        "report_approve_check" => config.report_approve_check = parse_bool(raw)?,
        "report_approve_override_mcp" => config.report_approve_override_mcp = parse_bool(raw)?,
        "report_artifact_put_host_mcp" => config.report_artifact_put_host_mcp = parse_bool(raw)?,
        "slack_poll_interval" => config.slack_poll_interval = parse_positive_u64(raw)?,
        "slack_watch_timeout" => config.slack_watch_timeout = parse_positive_u64(raw)?,
        // The same coercion as config-file loading, so a runtime `set` cannot
        // store a value the file would reject.
        "ssl_verify" => config.ssl_verify = SslVerify::parse(raw),
        "lock_reap_stale" => config.lock_reap_stale = parse_bool(raw)?,
        "pool_reap_stale" => config.pool_reap_stale = parse_bool(raw)?,
        "lock_pi_autolock" => config.lock_pi_autolock = parse_bool(raw)?,
        "connection_timeout" => config.connection_timeout = parse_positive_u64(raw)?,
        "connect_timeout" => config.connect_timeout = parse_positive_u64(raw)?,
        "reboot_timeout" => config.reboot_timeout = parse_positive_u64(raw)?,
        "reboot_retries" => config.reboot_retries = parse_positive_u64(raw)?,
        "reboot_poll_interval" => config.reboot_poll_interval = parse_u64(raw)?,
        "max_parallel" => config.max_parallel = parse_positive_u64(raw)?,
        "refhosts_https_expiration" => config.refhosts_https_expiration = parse_positive_u64(raw)?,
        "lock_stale_age" => config.lock_stale_age = parse_u64(raw)?,
        "pool_stale_age" => config.pool_stale_age = parse_u64(raw)?,
        "lock_wait" => config.lock_wait = parse_u64(raw)?,
        "lock_wait_poll" => config.lock_wait_poll = parse_positive_u64(raw)?,
        other => return Err(format!("unknown or read-only attribute: {other}")),
    }
    Ok(())
}

/// Shows or sets runtime configuration values.
///
/// `config show [attr ...]` prints the current values (all when none named).
/// `config set <attr> <value>` parses booleans and numbers (a number the loader
/// requires to be positive must be) but stores URLs, tokens and other strings,
/// `ssh_strict_host_key_checking` included, as given. Self-describing, so it
/// runs once ([`Scope::Single`]).
pub struct ConfigCmd;

#[async_trait]
impl Command for ConfigCmd {
    fn name(&self) -> &'static str {
        "config"
    }

    fn about(&self) -> Option<&'static str> {
        Some("Shows or sets runtime configuration values.")
    }

    fn scope(&self) -> Scope {
        Scope::Single
    }

    fn reads_resolved_report(&self) -> bool {
        // Reads and writes `session.config`; no report involved.
        false
    }

    /// `set` writes `session.config`, which a fork clones by value.
    ///
    /// Only a positively-identified `show` is scoped: an unknown subcommand, an
    /// empty argv and a parse failure fall through to the canonical session —
    /// safe by default, but that gate is exclusive and writer-preference, so add
    /// a read-only subcommand here or it silently queues behind background jobs.
    fn requires_canonical_session(&self, argv: &[String]) -> bool {
        !matches!(
            command_parser(self).try_get_matches_from(argv),
            Ok(m) if m.subcommand_name() == Some("show")
        )
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        cmd.subcommand_required(true)
            .subcommand(
                ClapCommand::new("show")
                    .about("Shows runtime configuration values (all when none named).")
                    .arg(
                        Arg::new("attributes")
                            .num_args(0..)
                            .value_name("ATTR")
                            .help("Attribute(s) to show; all when omitted"),
                    ),
            )
            .subcommand(
                ClapCommand::new("set")
                    .about("Sets one runtime configuration value for the running session.")
                    .arg(
                        Arg::new("attribute")
                            .required(true)
                            .value_name("ATTR")
                            .help("Attribute to set, one of the names `config show` lists (some are read-only)"),
                    )
                    .arg(
                        Arg::new("value")
                            .required(true)
                            .value_name("VALUE")
                            .help("New value; booleans accept true/false, yes/no, on/off, 1/0"),
                    ),
            )
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        match args.subcommand() {
            Some(("show", sub)) => {
                let requested: Vec<String> = sub
                    .get_many::<String>("attributes")
                    .map(|it| it.cloned().collect())
                    .unwrap_or_default();
                // The MCP surface filters (bulk refused, operator-local hidden);
                // the REPL below prints everything verbatim, as before.
                if !session.is_repl {
                    return show_headless(session, &requested);
                }
                let attrs: Vec<String> = if requested.is_empty() {
                    ATTRS.iter().map(|s| (*s).to_owned()).collect()
                } else {
                    requested
                };
                let width = attrs.iter().map(String::len).max().unwrap_or(0);
                let mut rows: Vec<String> = Vec::new();
                for attr in &attrs {
                    match attr_value(&session.config, attr) {
                        Some(v) => rows.push(format!("{attr:<width$} = {v:?}")),
                        None => {
                            return Err(CommandError::Other(format!("unknown attribute: {attr}")));
                        }
                    }
                }
                print_notices(session);
                for row in rows {
                    session.display.println(&row);
                }
                Ok(())
            }
            Some(("set", sub)) => {
                let attr = sub.get_one::<String>("attribute").expect("required");
                let value = sub.get_one::<String>("value").expect("required");
                set_attr(&mut session.config, attr, value).map_err(CommandError::Other)?;
                // Never echo a secret back to the display buffer.
                let shown = if is_secret_attr(attr) {
                    SECRET_MASK.to_owned()
                } else if MCP_URL_ATTRS.contains(&attr.as_str()) {
                    sanitize_url(value)
                } else {
                    value.clone()
                };
                session
                    .display
                    .println(&format!("option: {attr} set to value : {shown}"));
                Ok(())
            }
            _ => Err(CommandError::Other(
                "config: expected `show` or `set`".to_owned(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testkit::{empty_session, matches};
    use mtui_config::ConfigNotice;

    #[test]
    fn set_refuses_a_pulls_repo_that_is_not_owner_repo() {
        let mut config = Config::default();
        set_attr(&mut config, "gitea_pulls_repo", "products/SLFO").unwrap();
        assert_eq!(config.gitea_pulls_repo, "products/SLFO");
        let err = set_attr(&mut config, "gitea_pulls_repo", "../SLFO").unwrap_err();
        assert_eq!(err, "invalid owner/repo: ../SLFO");
        assert_eq!(config.gitea_pulls_repo, "products/SLFO");
        set_attr(&mut config, "gitea_pulls_repo", "").unwrap();
        assert_eq!(config.gitea_pulls_repo, "");
    }

    #[test]
    fn kernel_pulls_repo_is_shown_set_and_refused_as_pulls_repo_is() {
        let mut config = Config::default();
        assert!(ATTRS.contains(&"gitea_kernel_pulls_repo"));
        set_attr(
            &mut config,
            "gitea_kernel_pulls_repo",
            "products/SLFO_Kernel",
        )
        .unwrap();
        assert_eq!(config.gitea_kernel_pulls_repo, "products/SLFO_Kernel");
        assert_eq!(config.gitea_pulls_repo, "");
        assert_eq!(
            attr_value(&config, "gitea_kernel_pulls_repo").as_deref(),
            Some("products/SLFO_Kernel")
        );
        let err = set_attr(&mut config, "gitea_kernel_pulls_repo", "../x").unwrap_err();
        assert_eq!(err, "invalid owner/repo: ../x");
        assert_eq!(config.gitea_kernel_pulls_repo, "products/SLFO_Kernel");
        set_attr(&mut config, "gitea_kernel_pulls_repo", "").unwrap();
        assert_eq!(config.gitea_kernel_pulls_repo, "");
    }

    #[test]
    fn name_and_single_scope() {
        assert_eq!(ConfigCmd.name(), "config");
        assert_eq!(ConfigCmd.scope(), Scope::Single);
    }

    #[tokio::test]
    async fn show_one_attribute() {
        let (mut session, buf) = empty_session();
        session.is_repl = true;
        session.config.session_user = "alice".to_owned();
        let args = matches(&ConfigCmd, &["show", "session_user"]);
        ConfigCmd.call(&mut session, &args).await.unwrap();
        assert!(buf.contents().contains("session_user"));
        assert!(buf.contents().contains("\"alice\""));
    }

    #[tokio::test]
    async fn show_all_lists_every_attr() {
        let (mut session, buf) = empty_session();
        session.is_repl = true;
        let args = matches(&ConfigCmd, &["show"]);
        ConfigCmd.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("template_dir"));
        assert!(out.contains("lock_wait_poll"));
        // These load and are honored, so they must appear in the table too.
        assert!(out.contains("ssl_verify"));
        assert!(out.contains("qem_dashboard_api"));
        assert!(out.contains("teregen_api"));
        assert!(out.contains("teregen_api_v2"));
        assert!(out.contains("openqa_instance"));
        assert!(out.contains("openqa_instance_baremetal"));
        assert!(out.contains("gitea_token"));
    }

    #[tokio::test]
    async fn show_prints_the_load_notices_at_its_top_on_both_surfaces() {
        let notices = vec![
            ConfigNotice::LegacyRc {
                path: "/home/tester/.mtuirc".into(),
                user_file: Some("/home/tester/.config/mtui/mtui.toml".into()),
            },
            ConfigNotice::UnknownKey {
                file: "/etc/mtui.toml".into(),
                table: Some("mtui".into()),
                key: "temp\u{1b}[2Jdir".into(),
            },
        ];
        let rc_note = |dir: &str| {
            format!(
                "note: {dir}/.mtuirc is not read: mtui reads only TOML config files; put \
                 its settings in {dir}/.config/mtui/mtui.toml; see \
                 https://opensuse.github.io/mtui/configuration.html"
            )
        };
        for (is_repl, argv, home_shown) in [
            (true, &["show"][..], "/home/tester"),
            (true, &["show", "max_parallel"][..], "/home/tester"),
            (false, &["show", "max_parallel"][..], "~"),
        ] {
            let (mut session, buf) = empty_session();
            session.is_repl = is_repl;
            session.config.max_parallel = 7;
            session.config.source.home = Some("/home/tester".into());
            session.config.notices = notices.clone();
            ConfigCmd
                .call(&mut session, &matches(&ConfigCmd, argv))
                .await
                .unwrap();
            let out = buf.contents();
            let mut lines = out.lines();
            assert_eq!(
                lines.next(),
                Some(rc_note(home_shown).as_str()),
                "{argv:?}: {out}"
            );
            assert_eq!(
                lines.next(),
                Some("note: unknown key [mtui] tempdir in /etc/mtui.toml; ignored"),
                "{argv:?}: {out}"
            );
            assert!(out.contains("max_parallel"), "{argv:?}: {out}");
            if !is_repl {
                assert!(!out.contains("/home/tester"), "home leaked to MCP: {out}");
            }
        }
    }

    #[tokio::test]
    async fn show_target_protected_packages_on_both_surfaces() {
        for is_repl in [true, false] {
            let (mut session, buf) = empty_session();
            session.is_repl = is_repl;
            session.config.target_protected_packages = vec!["kernel-foo".into(), "netsvc".into()];
            ConfigCmd
                .call(
                    &mut session,
                    &matches(&ConfigCmd, &["show", "target_protected_packages"]),
                )
                .await
                .unwrap();
            assert_eq!(
                buf.contents().trim_end(),
                "target_protected_packages = \"kernel-foo, netsvc\"",
                "is_repl={is_repl}"
            );
        }
    }

    #[tokio::test]
    async fn target_protected_packages_is_read_only() {
        let (mut session, _buf) = empty_session();
        session.config.target_protected_packages = vec!["netsvc".into()];
        let err = ConfigCmd
            .call(
                &mut session,
                &matches(&ConfigCmd, &["set", "target_protected_packages", "x"]),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("read-only"), "{err}");
        assert_eq!(session.config.target_protected_packages, ["netsvc"]);
    }

    #[tokio::test]
    async fn show_check_hosts_options_and_refuse_setting_them() {
        for is_repl in [true, false] {
            let (mut session, buf) = empty_session();
            session.is_repl = is_repl;
            session.config.target_required_packages = vec!["ca-certificates".into(), "x".into()];
            session.config.target_min_root_free = 2048;
            for attr in ["target_required_packages", "target_min_root_free"] {
                ConfigCmd
                    .call(&mut session, &matches(&ConfigCmd, &["show", attr]))
                    .await
                    .unwrap();
            }
            assert_eq!(
                buf.contents().trim_end(),
                "target_required_packages = \"ca-certificates, x\"\n\
                 target_min_root_free = \"2048\"",
                "is_repl={is_repl}"
            );
        }
        let (mut session, _buf) = empty_session();
        for attr in ["target_required_packages", "target_min_root_free"] {
            let err = ConfigCmd
                .call(&mut session, &matches(&ConfigCmd, &["set", attr, "1"]))
                .await
                .unwrap_err();
            assert!(err.to_string().contains("read-only"), "{attr}: {err}");
        }
        assert_eq!(session.config.target_min_root_free, 1024);
    }

    /// The keeper is built once per process, so a live change could not reach it.
    #[tokio::test]
    async fn lock_lease_age_is_shown_and_read_only() {
        let (mut session, buf) = empty_session();
        ConfigCmd
            .call(
                &mut session,
                &matches(&ConfigCmd, &["show", "lock_lease_age"]),
            )
            .await
            .unwrap();
        assert_eq!(buf.contents().trim_end(), "lock_lease_age = \"900\"");
        let err = ConfigCmd
            .call(
                &mut session,
                &matches(&ConfigCmd, &["set", "lock_lease_age", "60"]),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unknown or read-only"), "{err}");
        assert_eq!(session.config.lock_lease_age, 900);
    }

    #[tokio::test]
    async fn accepted_gap_arches_are_shown_on_both_surfaces_and_read_only() {
        for is_repl in [true, false] {
            let (mut session, buf) = empty_session();
            session.is_repl = is_repl;
            session.config.lint_accepted_gap_arches = vec!["ppc64le".into(), "s390x".into()];
            ConfigCmd
                .call(
                    &mut session,
                    &matches(&ConfigCmd, &["show", "lint_accepted_gap_arches"]),
                )
                .await
                .unwrap();
            assert_eq!(
                buf.contents().trim_end(),
                "lint_accepted_gap_arches = \"ppc64le, s390x\"",
                "is_repl={is_repl}"
            );
        }
        let (mut session, _buf) = empty_session();
        let err = ConfigCmd
            .call(
                &mut session,
                &matches(&ConfigCmd, &["set", "lint_accepted_gap_arches", "x86_64"]),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("read-only"), "{err}");
        assert!(session.config.lint_accepted_gap_arches.is_empty());
    }

    #[tokio::test]
    async fn show_ssl_verify_renders_enum_forms() {
        let (mut session, buf) = empty_session();
        session.is_repl = true;
        session.config.ssl_verify = SslVerify::Enabled;
        ConfigCmd
            .call(&mut session, &matches(&ConfigCmd, &["show", "ssl_verify"]))
            .await
            .unwrap();
        assert!(buf.contents().contains("ssl_verify"));
        assert!(buf.contents().contains("\"true\""));

        let (mut session, buf) = empty_session();
        session.is_repl = true;
        session.config.ssl_verify = SslVerify::Disabled;
        ConfigCmd
            .call(&mut session, &matches(&ConfigCmd, &["show", "ssl_verify"]))
            .await
            .unwrap();
        assert!(buf.contents().contains("\"false\""));

        let (mut session, buf) = empty_session();
        session.is_repl = true;
        session.config.ssl_verify = SslVerify::CaBundle(std::path::PathBuf::from("/etc/ca.pem"));
        ConfigCmd
            .call(&mut session, &matches(&ConfigCmd, &["show", "ssl_verify"]))
            .await
            .unwrap();
        assert!(buf.contents().contains("/etc/ca.pem"));
    }

    #[tokio::test]
    async fn set_ssl_verify_bool_and_path() {
        let (mut session, _buf) = empty_session();
        ConfigCmd
            .call(
                &mut session,
                &matches(&ConfigCmd, &["set", "ssl_verify", "false"]),
            )
            .await
            .unwrap();
        assert_eq!(session.config.ssl_verify, SslVerify::Disabled);

        // A non-boolean value becomes a CA-bundle path.
        ConfigCmd
            .call(
                &mut session,
                &matches(&ConfigCmd, &["set", "ssl_verify", "/x/ca.pem"]),
            )
            .await
            .unwrap();
        assert_eq!(
            session.config.ssl_verify,
            SslVerify::CaBundle(std::path::PathBuf::from("/x/ca.pem"))
        );
    }

    #[tokio::test]
    async fn set_datasource_url_and_token() {
        let (mut session, _buf) = empty_session();
        ConfigCmd
            .call(
                &mut session,
                &matches(&ConfigCmd, &["set", "openqa_instance", "http://oqa.local"]),
            )
            .await
            .unwrap();
        assert_eq!(session.config.openqa_instance, "http://oqa.local");

        ConfigCmd
            .call(
                &mut session,
                &matches(&ConfigCmd, &["set", "gitea_token", "secret123"]),
            )
            .await
            .unwrap();
        assert_eq!(session.config.gitea_token, "secret123");
    }

    #[tokio::test]
    async fn show_gitea_token_is_masked() {
        let (mut session, buf) = empty_session();
        session.config.gitea_token = "secret123".to_owned();
        ConfigCmd
            .call(&mut session, &matches(&ConfigCmd, &["show", "gitea_token"]))
            .await
            .unwrap();
        let out = buf.contents();
        assert!(!out.contains("secret123"));
        assert!(out.contains("<set>"));
    }

    #[tokio::test]
    async fn set_secret_attr_does_not_echo_value() {
        let (mut session, buf) = empty_session();
        ConfigCmd
            .call(
                &mut session,
                &matches(&ConfigCmd, &["set", "gitea_token", "secret123"]),
            )
            .await
            .unwrap();
        // Stored, but never echoed.
        assert_eq!(session.config.gitea_token, "secret123");
        let out = buf.contents();
        assert!(out.contains("gitea_token"));
        assert!(!out.contains("secret123"));
        assert!(out.contains("<set>"));
    }

    #[tokio::test]
    async fn set_url_attr_ack_is_sanitized() {
        let (mut session, buf) = empty_session();
        ConfigCmd
            .call(
                &mut session,
                &matches(
                    &ConfigCmd,
                    &["set", "openqa_instance", "https://user:pass@openqa.local/x"],
                ),
            )
            .await
            .unwrap();
        // Stored verbatim, acknowledged stripped.
        assert_eq!(
            session.config.openqa_instance,
            "https://user:pass@openqa.local/x"
        );
        let out = buf.contents();
        assert!(out.contains("https://***@openqa.local/x"), "{out:?}");
        assert!(!out.contains("user:pass"), "{out:?}");
    }

    #[tokio::test]
    async fn set_non_url_attr_ack_is_verbatim() {
        // An `@` in a non-URL value must survive: only `MCP_URL_ATTRS` members
        // are stripped, so over-sanitizing (or masking) turns this red.
        let (mut session, buf) = empty_session();
        ConfigCmd
            .call(
                &mut session,
                &matches(&ConfigCmd, &["set", "session_user", "bob@example.com"]),
            )
            .await
            .unwrap();
        let out = buf.contents();
        assert!(
            out.contains("session_user set to value : bob@example.com"),
            "{out:?}"
        );
        assert!(!out.contains("***"), "{out:?}");
    }

    #[tokio::test]
    async fn headless_bulk_show_is_refused() {
        // `empty_session` is headless (`is_repl = false`), the MCP posture.
        let (mut session, _buf) = empty_session();
        let err = ConfigCmd
            .call(&mut session, &matches(&ConfigCmd, &["show"]))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m) if m.contains("name the attribute(s) explicitly")),
            "bulk dump refused headlessly, got {err:?}"
        );
    }

    /// Each operator-local value is refused headlessly but shown on the REPL;
    /// the refusal never echoes the value it hides.
    #[tokio::test]
    async fn headless_hidden_attrs_refused_repl_shown() {
        for (attr, planted) in [
            ("session_user", "alice"),
            ("template_dir", "/home/alice/templates"),
            ("refhosts_path", "/home/alice/refhosts.yml"),
            ("obs_user", "alice"),
            ("obs_sshkey", "/home/alice/keys/id_obs"),
        ] {
            let (mut session, _buf) = empty_session();
            match attr {
                "obs_user" => session.config.obs_user = Some(planted.to_owned()),
                "obs_sshkey" => session.config.obs_sshkey = Some(planted.to_owned()),
                "session_user" => session.config.session_user = planted.to_owned(),
                "template_dir" => {
                    session.config.template_dir = std::path::PathBuf::from(planted);
                }
                "refhosts_path" => {
                    session.config.refhosts_path = std::path::PathBuf::from(planted);
                }
                _ => unreachable!(),
            }
            let err = ConfigCmd
                .call(&mut session, &matches(&ConfigCmd, &["show", attr]))
                .await
                .unwrap_err();
            assert!(
                matches!(&err, CommandError::Other(m)
                    if m.contains("not exposed on this surface") && !m.contains(planted)),
                "{attr}: refused without echoing the value, got {err:?}"
            );

            let (mut session, buf) = empty_session();
            session.is_repl = true;
            match attr {
                "obs_user" => session.config.obs_user = Some(planted.to_owned()),
                "obs_sshkey" => session.config.obs_sshkey = Some(planted.to_owned()),
                "session_user" => session.config.session_user = planted.to_owned(),
                "template_dir" => {
                    session.config.template_dir = std::path::PathBuf::from(planted);
                }
                "refhosts_path" => {
                    session.config.refhosts_path = std::path::PathBuf::from(planted);
                }
                _ => unreachable!(),
            }
            ConfigCmd
                .call(&mut session, &matches(&ConfigCmd, &["show", attr]))
                .await
                .unwrap();
            assert!(
                buf.contents().contains(planted),
                "{attr}: REPL still shows the value: {:?}",
                buf.contents()
            );
        }
    }

    /// A CA-bundle path is operator-local layout; the boolean posture stays.
    #[tokio::test]
    async fn headless_ssl_verify_hides_bundle_path_keeps_bool() {
        let (mut session, _buf) = empty_session();
        session.config.ssl_verify = SslVerify::CaBundle(std::path::PathBuf::from("/etc/ca.pem"));
        let err = ConfigCmd
            .call(&mut session, &matches(&ConfigCmd, &["show", "ssl_verify"]))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m)
                if m.contains("not exposed on this surface") && !m.contains("/etc/ca.pem")),
            "bundle path refused without echo, got {err:?}"
        );

        let (mut session, buf) = empty_session();
        session.config.ssl_verify = SslVerify::Enabled;
        ConfigCmd
            .call(&mut session, &matches(&ConfigCmd, &["show", "ssl_verify"]))
            .await
            .unwrap();
        assert!(buf.contents().contains("\"true\""), "{:?}", buf.contents());
    }

    /// Endpoints print userinfo-stripped headlessly; clean values render exactly
    /// as on the REPL, and tunables/secrets behave as before.
    #[tokio::test]
    async fn headless_kept_attrs_shown_and_sanitized() {
        let (mut session, buf) = empty_session();
        session.config.openqa_instance = "https://user:pass@openqa.local/x".to_owned();
        session.config.max_parallel = 7;
        session.config.gitea_token = "secret123".to_owned();
        ConfigCmd
            .call(
                &mut session,
                &matches(
                    &ConfigCmd,
                    &["show", "openqa_instance", "max_parallel", "gitea_token"],
                ),
            )
            .await
            .unwrap();
        let out = buf.contents();
        assert!(out.contains("https://***@openqa.local/x"), "{out:?}");
        assert!(!out.contains("user:pass"), "{out:?}");
        assert!(out.contains("\"7\""), "{out:?}");
        assert!(
            out.contains("<set>") && !out.contains("secret123"),
            "{out:?}"
        );

        // No userinfo: byte-identical to the REPL rendering.
        for is_repl in [false, true] {
            let (mut session, buf) = empty_session();
            session.is_repl = is_repl;
            ConfigCmd
                .call(
                    &mut session,
                    &matches(&ConfigCmd, &["show", "openqa_instance"]),
                )
                .await
                .unwrap();
            assert!(
                buf.contents().contains(&format!(
                    "openqa_instance = {:?}",
                    session.config.openqa_instance
                )),
                "is_repl={is_repl}: {:?}",
                buf.contents()
            );
        }
    }

    #[tokio::test]
    async fn headless_unknown_attr_still_unknown() {
        let (mut session, _buf) = empty_session();
        let err = ConfigCmd
            .call(&mut session, &matches(&ConfigCmd, &["show", "nope"]))
            .await
            .unwrap_err();
        assert!(matches!(err, CommandError::Other(m) if m.contains("unknown attribute")));
    }

    /// Names outside the `ATTRS` registry fail as unknown, even plausible
    /// near-misses of real attributes: without the registry check an arm added
    /// to `attr_value` but omitted from `ATTRS` would bypass both MCP tables.
    #[tokio::test]
    async fn headless_non_registry_attrs_are_unknown() {
        for attr in ["nope", "template_dir_bak", "OPENQA_INSTANCE", ""] {
            let (mut session, _buf) = empty_session();
            let err = ConfigCmd
                .call(&mut session, &matches(&ConfigCmd, &["show", attr]))
                .await
                .unwrap_err();
            assert!(
                matches!(&err, CommandError::Other(m) if m.contains("unknown attribute")),
                "{attr:?}: expected unknown-attribute, got {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn show_unknown_attr_errors() {
        let (mut session, _buf) = empty_session();
        let args = matches(&ConfigCmd, &["show", "nope"]);
        let err = ConfigCmd.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(m) if m.contains("unknown attribute")));
    }

    #[tokio::test]
    async fn set_string_updates_value() {
        let (mut session, _buf) = empty_session();
        let args = matches(&ConfigCmd, &["set", "session_user", "bob"]);
        ConfigCmd.call(&mut session, &args).await.unwrap();
        assert_eq!(session.config.session_user, "bob");
    }

    #[tokio::test]
    async fn set_and_show_max_parallel_roundtrips() {
        let (mut session, _buf) = empty_session();
        let args = matches(&ConfigCmd, &["set", "max_parallel", "8"]);
        ConfigCmd.call(&mut session, &args).await.unwrap();
        assert_eq!(session.config.max_parallel, 8);
        assert_eq!(
            attr_value(&session.config, "max_parallel").as_deref(),
            Some("8")
        );
    }

    #[tokio::test]
    async fn set_and_show_reboot_backoff_roundtrips() {
        let (mut session, _buf) = empty_session();
        ConfigCmd
            .call(
                &mut session,
                &matches(&ConfigCmd, &["set", "reboot_timeout", "20"]),
            )
            .await
            .unwrap();
        assert_eq!(session.config.reboot_timeout, 20);
        assert_eq!(
            attr_value(&session.config, "reboot_timeout").as_deref(),
            Some("20")
        );

        ConfigCmd
            .call(
                &mut session,
                &matches(&ConfigCmd, &["set", "reboot_retries", "5"]),
            )
            .await
            .unwrap();
        assert_eq!(session.config.reboot_retries, 5);
        assert_eq!(
            attr_value(&session.config, "reboot_retries").as_deref(),
            Some("5")
        );

        ConfigCmd
            .call(
                &mut session,
                &matches(&ConfigCmd, &["set", "reboot_poll_interval", "5"]),
            )
            .await
            .unwrap();
        assert_eq!(session.config.reboot_poll_interval, 5);
        assert_eq!(
            attr_value(&session.config, "reboot_poll_interval").as_deref(),
            Some("5")
        );
    }

    #[tokio::test]
    async fn set_bool_parses_config_spellings() {
        for (raw, want) in [
            ("1", true),
            ("yes", true),
            ("true", true),
            ("on", true),
            ("0", false),
            ("no", false),
            ("false", false),
            ("off", false),
        ] {
            let (mut session, _buf) = empty_session();
            let args = matches(&ConfigCmd, &["set", "lock_reap_stale", raw]);
            ConfigCmd.call(&mut session, &args).await.unwrap();
            assert_eq!(session.config.lock_reap_stale, want, "spelling {raw}");
        }
    }

    #[tokio::test]
    async fn set_invalid_bool_rejected_and_unchanged() {
        let (mut session, _buf) = empty_session();
        let before = session.config.lock_reap_stale;
        let args = matches(&ConfigCmd, &["set", "lock_reap_stale", "maybe"]);
        let err = ConfigCmd.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(m) if m.contains("invalid boolean")));
        assert_eq!(session.config.lock_reap_stale, before);
    }

    #[tokio::test]
    async fn set_unknown_attr_errors() {
        let (mut session, _buf) = empty_session();
        let args = matches(&ConfigCmd, &["set", "nope", "x"]);
        let err = ConfigCmd.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(m) if m.contains("unknown or read-only")));
    }

    #[tokio::test]
    async fn set_zero_rejected_for_positive_only_keys() {
        // `validated_positive!` in the loader guards these, so runtime `set`
        // must reject 0 too.
        for attr in [
            "connection_timeout",
            "connect_timeout",
            "reboot_timeout",
            "reboot_retries",
            "max_parallel",
            "refhosts_https_expiration",
            "slack_poll_interval",
            "slack_watch_timeout",
            "lock_wait_poll",
        ] {
            let (mut session, _buf) = empty_session();
            let before = attr_value(&session.config, attr);
            let args = matches(&ConfigCmd, &["set", attr, "0"]);
            let err = ConfigCmd.call(&mut session, &args).await.unwrap_err();
            assert!(
                matches!(&err, CommandError::Other(m) if m.contains("positive integer greater than 0")),
                "{attr}: expected a positive-integer rejection, got {err:?}"
            );
            assert_eq!(
                attr_value(&session.config, attr),
                before,
                "{attr}: value must be unchanged after a rejected set"
            );
        }
    }

    #[tokio::test]
    async fn set_zero_allowed_for_keys_the_loader_also_accepts() {
        // The loader takes these via `unwrap_or`, so 0 is valid and the
        // positive-only guard must not over-reach. A non-zero value is set first
        // so `lock_wait`'s already-0 default cannot mask a no-op.
        for attr in ["lock_stale_age", "lock_wait", "reboot_poll_interval"] {
            let (mut session, _buf) = empty_session();
            ConfigCmd
                .call(&mut session, &matches(&ConfigCmd, &["set", attr, "9"]))
                .await
                .unwrap();
            ConfigCmd
                .call(&mut session, &matches(&ConfigCmd, &["set", attr, "0"]))
                .await
                .unwrap();
            assert_eq!(attr_value(&session.config, attr).as_deref(), Some("0"));
        }
    }

    #[tokio::test]
    async fn set_positive_expiration_roundtrips() {
        let (mut session, _buf) = empty_session();
        let args = matches(&ConfigCmd, &["set", "refhosts_https_expiration", "3600"]);
        ConfigCmd.call(&mut session, &args).await.unwrap();
        assert_eq!(
            attr_value(&session.config, "refhosts_https_expiration").as_deref(),
            Some("3600")
        );
    }

    #[tokio::test]
    async fn set_pool_reap_keys_roundtrip() {
        let (mut session, _buf) = empty_session();
        ConfigCmd
            .call(
                &mut session,
                &matches(&ConfigCmd, &["set", "pool_reap_stale", "false"]),
            )
            .await
            .unwrap();
        assert_eq!(
            attr_value(&session.config, "pool_reap_stale").as_deref(),
            Some("false")
        );
        ConfigCmd
            .call(
                &mut session,
                &matches(&ConfigCmd, &["set", "pool_stale_age", "3600"]),
            )
            .await
            .unwrap();
        assert_eq!(
            attr_value(&session.config, "pool_stale_age").as_deref(),
            Some("3600")
        );
        // 0 disables reaping and must be accepted.
        ConfigCmd
            .call(
                &mut session,
                &matches(&ConfigCmd, &["set", "pool_stale_age", "0"]),
            )
            .await
            .unwrap();
        assert_eq!(
            attr_value(&session.config, "pool_stale_age").as_deref(),
            Some("0")
        );
    }

    #[tokio::test]
    async fn set_non_numeric_on_positive_key_is_invalid_integer_not_range_error() {
        // The two failure modes stay distinct.
        let (mut session, _buf) = empty_session();
        let args = matches(&ConfigCmd, &["set", "max_parallel", "abc"]);
        let err = ConfigCmd.call(&mut session, &args).await.unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m)
                if m.contains("invalid integer") && !m.contains("positive integer")),
            "expected an invalid-integer error, got {err:?}"
        );
    }

    #[test]
    fn attrs_all_resolve_and_mcp_lists_are_subsets() {
        let config = Config::default();
        for attr in ATTRS {
            assert!(
                attr_value(&config, attr).is_some(),
                "{attr}: ATTRS entry must resolve via attr_value"
            );
        }
        for attr in MCP_URL_ATTRS {
            assert!(
                attrs_contains(&ATTRS, attr),
                "{attr}: MCP_URL_ATTRS must stay a subset of ATTRS"
            );
        }
        for attr in MCP_HIDDEN_ATTRS {
            assert!(
                attrs_contains(&ATTRS, attr),
                "{attr}: MCP_HIDDEN_ATTRS must stay a subset of ATTRS"
            );
        }
    }

    /// Every `attr_value` match arm stays inside the `ATTRS` registry: a new arm
    /// added without `ATTRS` membership is dead by construction (the registry
    /// gate above returns `None`), and this test fails the run that adds it.
    #[test]
    fn attr_value_arms_stay_within_attrs() {
        const SRC: &str = include_str!("config.rs");
        let start = SRC.find("fn attr_value").expect("attr_value present");
        let body = &SRC[start..];
        let end = body.find("\n}\n").expect("attr_value end");
        let mut arms = 0;
        for line in body[..end].lines() {
            let line = line.trim();
            let Some((lhs, _)) = line.split_once("=>") else {
                continue;
            };
            let lhs = lhs.trim();
            if !(lhs.starts_with('"') && lhs.ends_with('"')) {
                continue;
            }
            let name = &lhs[1..lhs.len() - 1];
            assert!(
                ATTRS.contains(&name),
                "{name}: attr_value arm outside the ATTRS registry"
            );
            arms += 1;
        }
        assert_eq!(
            arms,
            ATTRS.len(),
            "attr_value arms ({arms}) drifted from ATTRS ({})",
            ATTRS.len()
        );
    }

    #[test]
    fn url_defaults_require_mcp_coverage() {
        let config = Config::default();
        for attr in ATTRS {
            let Some(value) = attr_value(&config, attr) else {
                continue;
            };
            if is_url_like_attr(attr, &value) {
                assert!(
                    MCP_URL_ATTRS.contains(&attr),
                    "{attr}: URL-valued default must be covered by MCP_URL_ATTRS"
                );
            }
        }
    }

    /// A default counts as URL-valued by content (`scheme://`) or by name: a
    /// future endpoint added with an empty default must still land in
    /// `MCP_URL_ATTRS`, or its userinfo prints verbatim on the MCP surface.
    fn is_url_like_attr(attr: &str, value: &str) -> bool {
        value.contains("://") || attr.ends_with("_url") || attr.ends_with("_uri")
    }

    #[test]
    fn url_like_predicate_covers_empty_url_defaults() {
        assert!(is_url_like_attr("some_webhook_url", ""));
        assert!(is_url_like_attr("some_endpoint_uri", ""));
        assert!(!is_url_like_attr("slack_channel", ""));
        assert!(!is_url_like_attr("max_parallel", "8"));
        assert!(is_url_like_attr(
            "openqa_instance",
            "https://openqa.suse.de"
        ));
    }

    #[tokio::test]
    async fn headless_sanitize_edge_cases_parity() {
        let (mut session, buf) = empty_session();
        session.config.openqa_instance = "https://token@host.example:443/path".to_owned();
        ConfigCmd
            .call(
                &mut session,
                &matches(&ConfigCmd, &["show", "openqa_instance"]),
            )
            .await
            .unwrap();
        let out = buf.contents();
        assert!(out.contains("https://***@host.example:443/path"), "{out:?}");
        assert!(!out.contains("token"), "{out:?}");

        let (mut session, buf) = empty_session();
        session.config.openqa_instance = "https://host.example/users/me@example.com".to_owned();
        ConfigCmd
            .call(
                &mut session,
                &matches(&ConfigCmd, &["show", "openqa_instance"]),
            )
            .await
            .unwrap();
        let out = buf.contents();
        assert!(
            out.contains("https://host.example/users/me@example.com"),
            "{out:?}"
        );
        assert!(!out.contains("***"), "{out:?}");

        let (mut session, buf) = empty_session();
        session.config.openqa_instance = "alice:s3cret@host.example/x".to_owned();
        ConfigCmd
            .call(
                &mut session,
                &matches(&ConfigCmd, &["show", "openqa_instance"]),
            )
            .await
            .unwrap();
        let out = buf.contents();
        assert!(out.contains("***@host.example/x"), "{out:?}");
        assert!(!out.contains("s3cret"), "{out:?}");
    }
}
