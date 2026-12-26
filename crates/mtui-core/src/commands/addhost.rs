//! The `add_host` command.

use async_trait::async_trait;
use clap::{Arg, ArgAction, ArgMatches};
use mtui_types::Workflow;
use tracing::info;

use super::review_hold::{add_allow_unassigned_arg, allow_unassigned, require_hold};
use super::support::{complete_with_templates, minimal_report};
use crate::command::{Command, Scope};
use crate::error::{CommandError, CommandResult};
use crate::session::{Session, left_by_cancel};

/// Adds one or more reference hosts to the target host list.
///
/// A manual action, so an automatic workflow is moved to manual unless
/// `-k`/`--keep-mode`. With `-t`/`--target` each named host is connected and
/// added to the active report's group (`Session::add_named_hosts`); without it
/// the report's testplatforms are resolved through the refhosts factory and the
/// results connected (`Session::add_testplatform_hosts`). Only the workflow is
/// mutated — refreshing the prompt string is the REPL's concern.
pub struct AddHost;

#[async_trait]
impl Command for AddHost {
    fn name(&self) -> &'static str {
        "add_host"
    }

    fn about(&self) -> Option<&'static str> {
        Some("Adds one or more reference hosts to the target host list.")
    }

    fn scope(&self) -> Scope {
        Scope::Explicit
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        add_allow_unassigned_arg(cmd)
            .arg(
                Arg::new("target")
                    .short('t')
                    .long("target")
                    .value_name("HOST")
                    .action(ArgAction::Append)
                    .help("Address of the target host (FQDN). Can be repeated"),
            )
            .arg(
                Arg::new("keep_mode")
                    .short('k')
                    .long("keep-mode")
                    .action(ArgAction::SetTrue)
                    .help("Do not switch to the manual workflow when in automatic mode"),
            )
    }

    fn complete(&self, session: &Session, text: &str, line: &str) -> Vec<String> {
        complete_with_templates(
            session,
            &[
                &["-t", "--target"],
                &["-k", "--keep-mode"],
                &["--allow-unassigned"],
            ],
            Vec::new(),
            line,
            text,
        )
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        if args.get_many::<String>("target").is_none()
            && session.metadata().base().testplatforms.is_empty()
            && let Some(minimal) = minimal_report(session)
        {
            return Err(CommandError::Other(format!(
                "{} and no reference host to pick; name one with -t to attach it anyway",
                minimal.why
            )));
        }
        require_hold(session, "add_host", allow_unassigned(args)).await?;
        // An automatic workflow here almost certainly means the switch to manual
        // was forgotten. `set_workflow` is a no-op without an active guard, so it
        // gates the log: the message must describe a switch that landed.
        let keep_mode = args.get_flag("keep_mode");
        if session.metadata().workflow() == Workflow::Auto
            && !keep_mode
            && session.set_workflow(Workflow::Manual)
        {
            info!("add_host: switching from automatic to manual workflow");
        }

        let hosts: Vec<String> = args
            .get_many::<String>("target")
            .map(|it| it.cloned().collect())
            .unwrap_or_default();

        // So added hosts can be told apart from skipped/failed ones afterwards.
        let before: std::collections::HashSet<String> =
            session.targets().names().into_iter().collect();

        if hosts.is_empty() {
            let unserved = session.add_testplatform_hosts().await;
            let mut added: Vec<String> = session
                .targets()
                .names()
                .into_iter()
                .filter(|n| !before.contains(n))
                .collect();
            added.sort();
            let summary = if added.is_empty() {
                "no reference hosts resolved/connected".to_owned()
            } else {
                format!("added {}", added.join(", "))
            };
            let cancelled = left_by_cancel(&[], &unserved);
            if !cancelled {
                session.display.println(&summary);
            }
            for reason in &unserved {
                session
                    .display
                    .println(&session.display.yellow(&reason.render()));
            }
            if cancelled {
                return Err(CommandError::Cancelled(format!(
                    "{summary}; add_host again draws the slots still without a host"
                )));
            }
            Ok(())
        } else {
            let refused = session.add_named_hosts(hosts.clone()).await;
            let after: std::collections::HashSet<String> =
                session.targets().names().into_iter().collect();
            let mut added: Vec<String> = hosts
                .iter()
                .filter(|h| !before.contains(*h) && after.contains(*h))
                .cloned()
                .collect();
            let refused_names: std::collections::HashSet<&String> =
                refused.iter().map(|(h, _)| h).collect();
            let mut skipped: Vec<String> = hosts
                .iter()
                .filter(|h| !added.contains(h) && !refused_names.contains(h))
                .cloned()
                .collect();
            added.sort();
            skipped.sort();

            if left_by_cancel(&refused, []) {
                let mut left: Vec<String> = refused
                    .iter()
                    .map(|(h, failure)| format!("{h} ({})", failure.render()))
                    .collect();
                left.sort();
                let mut msg = format!("not attached: {}", left.join(", "));
                if !added.is_empty() {
                    msg = format!("added {}; {msg}", added.join(", "));
                }
                return Err(CommandError::Cancelled(msg));
            }

            // Zero added must be an error, or the caller (and via MCP the LLM)
            // is told a phantom success.
            if added.is_empty() {
                // The error names every requested host with its reason, so
                // no per-host display line here: with nothing added the
                // lines would duplicate the error (MCP carries both stdout
                // and stderr).
                let mut missing: Vec<String> = skipped;
                missing.extend(
                    refused
                        .iter()
                        .map(|(h, failure)| format!("{h} ({})", failure.render())),
                );
                missing.sort();
                return Err(CommandError::Other(format!(
                    "could not attach any requested host: {}",
                    missing.join(", ")
                )));
            }
            // Partial success: each refused host names its holder on its own
            // display line instead of vanishing into the skipped list.
            for (host, failure) in &refused {
                session.display.println(
                    &session
                        .display
                        .yellow(&format!("skipped {host}: {}", failure.render())),
                );
            }
            let mut msg = format!("added {}", added.join(", "));
            if !skipped.is_empty() {
                msg.push_str(&format!("; skipped {}", skipped.join(", ")));
            }
            session.display.println(&msg);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mtui_hosts::{MockConnection, Target};
    use mtui_types::enums::TargetState;
    use mtui_types::hostlog::CommandLog;

    use crate::commands::testkit::{matches, session_with_hosts, unreachable_refhosts};

    /// Points the session's config at a live copy of the
    /// `mtui_types::fixtures` inventory through the offline `path` refhosts
    /// resolver (no network). Returns the temp dir holding that copy, which
    /// must outlive the session under test.
    fn use_path_refhosts(session: &mut Session) -> tempfile::TempDir {
        use_refhosts_yml(session, mtui_types::fixtures::REFHOSTS_YML)
    }

    /// [`use_path_refhosts`] over hosts that fail DNS immediately; `tag` must be
    /// unique per test.
    fn use_unreachable_refhosts(session: &mut Session, tag: &str) -> tempfile::TempDir {
        use_refhosts_yml(session, &unreachable_refhosts(tag))
    }

    fn use_refhosts_yml(session: &mut Session, yml: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("refhosts.yml"), yml).unwrap();
        session.config.refhosts_resolvers = "path".to_owned();
        session.config.refhosts_path = dir.path().join("refhosts.yml");
        dir
    }

    /// Sets the active report's testplatforms (via the public template registry).
    fn set_testplatforms(session: &mut Session, tps: &[&str]) {
        session.metadata_mut().base_mut().testplatforms =
            tps.iter().map(|s| (*s).to_owned()).collect();
    }

    /// Pre-adds a connected mock target, so a later `add_host -t host` sees
    /// `connect` short-circuit.
    fn add_mock_host(session: &mut Session, host: &str) {
        let conn = MockConnection::new(host).with_default(CommandLog::new("", "ok", "", 0, 0));
        let target = Target::with_connection(host, TargetState::Enabled, Box::new(conn));
        session.targets_mut().add(target);
    }

    #[test]
    fn name_and_fanout_scope() {
        assert_eq!(AddHost.name(), "add_host");
        assert_eq!(AddHost.scope(), Scope::Explicit);
    }

    #[test]
    fn complete_offers_flags_and_templates_but_no_hosts() {
        let (session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "linux");
        let out = AddHost.complete(&session, "", "add_host ");
        assert!(out.contains(&"-t".to_owned()), "{out:?}");
        assert!(out.contains(&"-k".to_owned()), "{out:?}");
        assert!(out.contains(&"--keep-mode".to_owned()), "{out:?}");
        assert!(out.contains(&"SUSE:Maintenance:1:1".to_owned()), "{out:?}");
        // It connects *new* hosts, so already-loaded ones are not offered.
        assert!(!out.contains(&"h1".to_owned()), "{out:?}");
    }

    /// A requested `-t` host that cannot connect is a hard failure, not a silent
    /// skip: zero added means `Err`, so the MCP result is an error rather than a
    /// phantom success.
    #[tokio::test]
    async fn named_hosts_that_cannot_connect_are_error() {
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let _refhosts_dir = use_path_refhosts(&mut session);
        let args = matches(&AddHost, &["-t", "unreachable.invalid"]);
        let err = AddHost.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(m) if m.contains("unreachable.invalid")));
        assert_eq!(session.targets().len(), 1);
        assert!(
            !session
                .targets()
                .names()
                .contains(&"unreachable.invalid".to_owned())
        );
    }

    /// A host that answers but whose products cannot be read is told from one
    /// that does not answer and from one lost during the read.
    #[tokio::test]
    async fn a_named_host_with_unreadable_products_is_not_called_unreachable() {
        use crate::commands::testkit::{
            product_host, unreadable_products_host, unreadable_products_reason,
        };

        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let _refhosts_dir = use_path_refhosts(&mut session);
        let (down, odd) = ("down.invalid", "odd-products.invalid");
        session.inject_mock_connection(odd, unreadable_products_host(odd));
        let (denied, lost) = ("denied.invalid", "lost.invalid");
        let file = "/etc/products.d/SLES.prod";
        let refusing = |h| product_host(h, "SLES", "15", "6", false).with_open_error(file);
        session.inject_mock_connection(denied, refusing(denied));
        session.inject_mock_connection(lost, refusing(lost).with_link_lost_on_open(file, 4));

        let args = matches(&AddHost, &["-t", odd, "-t", down, "-t", lost, "-t", denied]);
        let err = AddHost.call(&mut session, &args).await.unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "could not attach any requested host: {denied} (products unreadable: \
                 sftp error on {denied}: {file}: Permission denied: Permission denied), \
                 {down} (unreachable), {lost} (unreachable), {odd} ({})",
                unreadable_products_reason(odd)
            )
        );
        assert_eq!(buf.contents(), "");
        assert_eq!(session.targets().names(), vec!["h1".to_owned()]);
    }

    const FULL_DISK: &str = "full-disk.invalid";

    /// An `add_host` under a loaded update that is refused over the empty claim
    /// file on the host, with the host's connection and the reply.
    async fn refused_over_an_empty_claim_file(
        script: impl Fn(mtui_hosts::MockConnection) -> mtui_hosts::MockConnection,
    ) -> (
        tempfile::TempDir,
        Session,
        mtui_hosts::MockConnection,
        String,
    ) {
        use crate::commands::testkit::product_host;

        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let refhosts_dir = use_path_refhosts(&mut session);
        {
            let base = session.metadata_mut().base_mut();
            base.arbiter = Some(Box::leak(Box::new(mtui_hosts::HostArbiter::new())));
            base.owner = Some(("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned()));
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        // Settled, but too young to be reaped as stale.
        let healthy = product_host(FULL_DISK, "SLES", "15", "6", false)
            .with_mtime(mtui_hosts::POOL_LOCK_PATH, now - 10);
        session.inject_mock_connection(FULL_DISK, script(healthy.clone()));

        let args = matches(&AddHost, &["-t", FULL_DISK]);
        let err = AddHost.call(&mut session, &args).await.unwrap_err();

        assert_eq!(
            healthy.file_contents(mtui_hosts::POOL_LOCK_PATH),
            Some(Vec::new())
        );
        assert!(!session.targets().contains(FULL_DISK));
        (refhosts_dir, session, healthy, err.to_string())
    }

    #[tokio::test]
    async fn the_next_add_host_removes_the_claim_file_a_refused_one_left() {
        let path = mtui_hosts::POOL_LOCK_PATH;
        let (_dir, mut session, healthy, err) = refused_over_an_empty_claim_file(|c| {
            c.with_exclusive_write_left_empty(path)
                .failing_sftp_remove()
        })
        .await;
        assert!(
            err.contains(&format!(
                "{FULL_DISK} (pool claim failed: sftp error on {FULL_DISK}: writing {path} failed: "
            )),
            "{err}"
        );
        assert!(
            err.contains(&format!(
                "this session's next `add_host` of the host tries again, or, where it is \
                 attached, `unlock -t {FULL_DISK} --pool`; "
            )),
            "{err}"
        );

        session.inject_mock_connection(FULL_DISK, healthy.clone());
        let args = matches(&AddHost, &["-t", FULL_DISK]);
        AddHost.call(&mut session, &args).await.unwrap();

        assert!(session.targets().contains(FULL_DISK));
        let line = healthy.file_contents(path).expect("claimed");
        assert!(String::from_utf8_lossy(&line).contains("mtui pool SUSE:Maintenance:1:1"));
    }

    /// The advice for a claim file nobody in this mtui knows of.
    #[tokio::test]
    async fn a_claim_file_is_removed_from_an_mtui_with_no_update_loaded() {
        use crate::commands::HostsUnlock;
        use crate::commands::testkit::empty_session;

        let path = mtui_hosts::POOL_LOCK_PATH;
        let (_dir, _session, healthy, err) =
            refused_over_an_empty_claim_file(|c| c.with_file(path, Vec::new())).await;
        assert!(
            err.contains(&format!(
                "`unlock -t {FULL_DISK} --pool --force` removes it once the host is attached, \
                 which `add_host` does while no update is loaded"
            )),
            "{err}"
        );

        let (mut other, _buf) = empty_session();
        let _refhosts_dir = use_path_refhosts(&mut other);
        other.inject_mock_connection(FULL_DISK, healthy.clone());
        let args = matches(&AddHost, &["-t", FULL_DISK]);
        AddHost.call(&mut other, &args).await.unwrap();
        let args = matches(&HostsUnlock, &["--pool", "--force", "-t", FULL_DISK]);
        HostsUnlock.call(&mut other, &args).await.unwrap();

        assert_eq!(healthy.file_contents(path), None);
    }

    /// The same beside a host that attaches, with no update loaded.
    #[tokio::test]
    async fn an_unreadable_host_is_named_beside_an_attached_one_with_nothing_loaded() {
        use crate::commands::testkit::{
            empty_session, product_host, unreadable_products_host, unreadable_products_reason,
        };

        let (mut session, buf) = empty_session();
        let _refhosts_dir = use_path_refhosts(&mut session);
        assert!(session.metadata().id().is_empty(), "nothing must be loaded");
        let (down, good, odd) = ("down.invalid", "good.invalid", "odd-unloaded.invalid");
        session.inject_mock_connection(good, product_host(good, "SLES", "15", "6", false));
        session.inject_mock_connection(odd, unreadable_products_host(odd));

        let args = matches(&AddHost, &["-t", good, "-t", odd, "-t", down]);
        AddHost.call(&mut session, &args).await.unwrap();

        assert_eq!(
            buf.contents(),
            format!(
                "skipped {down}: unreachable\nskipped {odd}: {}\nadded {good}\n",
                unreadable_products_reason(odd)
            )
        );
    }

    /// A `-t` host whose key has no command set is refused, naming the host
    /// and the key, and nothing attaches, claims or locks it.
    #[tokio::test]
    async fn named_host_without_command_set_is_refused_naming_its_key() {
        use mtui_hosts::{HostArbiter, Owner, POOL_LOCK_PATH, TARGET_LOCK_PATH};

        use crate::commands::testkit::product_host;

        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let _refhosts_dir = use_path_refhosts(&mut session);
        let arbiter: &'static HostArbiter = Box::leak(Box::new(HostArbiter::new()));
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        {
            let base = session.metadata_mut().base_mut();
            base.arbiter = Some(arbiter);
            base.owner = Some(owner);
            base.lock_comment = "mtui pi".to_owned();
        }
        let host = "ro-root.invalid";
        let conn = product_host(host, "SLES", "15", "6", true);
        session.inject_mock_connection(host, conn.clone());

        let args = matches(&AddHost, &["-t", host]);
        let err = AddHost.call(&mut session, &args).await.unwrap_err();

        assert!(
            matches!(&err, CommandError::Other(m) if m ==
                "could not attach any requested host: \
                 ro-root.invalid (no command set for SLES 15-SP6, transactional)"
            ),
            "{err:?}"
        );
        assert!(buf.contents().is_empty(), "{:?}", buf.contents());
        assert_eq!(session.targets().names(), vec!["h1".to_owned()]);
        assert!(!session.metadata().base().pool_claims.contains(host));
        assert_eq!(arbiter.owner_of(host), None);
        assert!(conn.file_contents(POOL_LOCK_PATH).is_none());
        assert!(conn.file_contents(TARGET_LOCK_PATH).is_none());
    }

    /// With no update loaded, `add_host -t` attaches a host that has no
    /// command set: a run-only session still needs it.
    #[tokio::test]
    async fn named_host_without_command_set_attaches_with_nothing_loaded() {
        use crate::commands::testkit::{Buffer, product_host};
        use crate::display::{ColorMode, CommandPromptDisplay};

        let buf = Buffer::new();
        let display = CommandPromptDisplay::with_sink(Box::new(buf.clone()), ColorMode::Never);
        let mut session =
            Session::with_display(mtui_config::options::Config::default(), false, display);
        let _refhosts_dir = use_path_refhosts(&mut session);
        assert!(session.metadata().id().is_empty(), "nothing must be loaded");
        let host = "ro-unloaded-add.invalid";
        session.inject_mock_connection(host, product_host(host, "SLES", "15", "6", true));

        let args = matches(&AddHost, &["-t", host]);
        AddHost.call(&mut session, &args).await.unwrap();

        assert_eq!(session.targets().names(), vec![host.to_owned()]);
        assert_eq!(buf.contents(), format!("added {host}\n"));
    }

    /// An attached host's package set is read once at connect, unlogged.
    #[tokio::test]
    async fn an_attached_host_has_its_package_baseline() {
        use mtui_hosts::target::package_set::{
            BOOTED_PACKAGES_PROBE, PACKAGE_SET_END, PackageBaseline,
        };
        use mtui_types::hostlog::CommandLog;

        use crate::commands::testkit::{Buffer, product_host};
        use crate::display::{ColorMode, CommandPromptDisplay};

        let display = CommandPromptDisplay::with_sink(Box::new(Buffer::new()), ColorMode::Never);
        let mut session =
            Session::with_display(mtui_config::options::Config::default(), false, display);
        let _refhosts_dir = use_path_refhosts(&mut session);
        let host = "pkg-baseline.invalid";
        let listing = format!("a 0:1-1 x86_64\n{PACKAGE_SET_END}\n");
        let conn = product_host(host, "SLES", "15", "6", false).with_response(
            BOOTED_PACKAGES_PROBE,
            CommandLog::new("", listing, "", 0, 0),
        );
        session.inject_mock_connection(host, conn.clone());

        AddHost
            .call(&mut session, &matches(&AddHost, &["-t", host]))
            .await
            .unwrap();

        let t = session.targets().get(host).unwrap();
        assert!(
            matches!(t.package_baseline(), Some(PackageBaseline::Recorded { .. })),
            "{:?}",
            t.package_baseline()
        );
        let reads = conn
            .commands()
            .iter()
            .filter(|c| *c == BOOTED_PACKAGES_PROBE)
            .count();
        assert_eq!(reads, 1);
        assert!(
            t.out().iter().all(|e| e.command != BOOTED_PACKAGES_PROBE),
            "the baseline read was logged"
        );
    }

    /// One bad host never disturbs the group: an `add_host` of a different,
    /// unreachable host errors but leaves the existing member untouched.
    ///
    /// Each connect-failure test below names its own unresolvable host:
    /// `templates.add` wires the process-global arbiter, so one shared
    /// hostname would arbitrate across parallel tests.
    #[tokio::test]
    async fn existing_mock_host_survives_a_failed_add() {
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let _refhosts_dir = use_path_refhosts(&mut session);
        add_mock_host(&mut session, "h2");
        let before = session.targets().len();
        let args = matches(&AddHost, &["-t", "unreachable-survivor.invalid"]);
        let err = AddHost.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(_)));
        assert_eq!(session.targets().len(), before);
        assert!(session.targets().names().contains(&"h2".to_owned()));
    }

    /// The mode switch happens before the connect, so it stands even when the
    /// unreachable `-t` host makes the command error.
    #[tokio::test]
    async fn switches_auto_workflow_to_manual() {
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let _refhosts_dir = use_path_refhosts(&mut session);
        session.set_workflow(Workflow::Auto);
        let args = matches(&AddHost, &["-t", "unreachable-switch.invalid"]);
        let _ = AddHost.call(&mut session, &args).await;
        assert_eq!(session.metadata().workflow(), Workflow::Manual);
    }

    /// `--keep-mode` preserves the automatic workflow.
    #[tokio::test]
    async fn keep_mode_preserves_auto_workflow() {
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let _refhosts_dir = use_path_refhosts(&mut session);
        session.set_workflow(Workflow::Auto);
        let args = matches(&AddHost, &["-t", "unreachable-keep.invalid", "-k"]);
        let _ = AddHost.call(&mut session, &args).await;
        assert_eq!(session.metadata().workflow(), Workflow::Auto);
    }

    /// A manual workflow is left untouched.
    #[tokio::test]
    async fn manual_workflow_is_left_untouched() {
        let (mut session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let _refhosts_dir = use_path_refhosts(&mut session);
        session.set_workflow(Workflow::Manual);
        let args = matches(&AddHost, &["-t", "unreachable-manual.invalid"]);
        let _ = AddHost.call(&mut session, &args).await;
        assert_eq!(session.metadata().workflow(), Workflow::Manual);
    }

    /// Drives the testplatform-resolution path end to end against the offline
    /// `path` resolver. The fixture hosts are not mock-backed, so they fail to
    /// connect and are skipped.
    #[tokio::test]
    async fn no_target_resolves_testplatforms() {
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let _refhosts_dir = use_unreachable_refhosts(&mut session, "addhost-resolves");
        set_testplatforms(&mut session, &["base=sles(major=15,minor=5);arch=[x86_64]"]);
        let args = matches(&AddHost, &[]);
        AddHost.call(&mut session, &args).await.unwrap();
        assert_eq!(session.targets().len(), 1);
        // The display still gets a line, so the MCP result is never empty.
        assert!(
            buf.contents()
                .contains("no reference hosts resolved/connected"),
            "{:?}",
            buf.contents()
        );
        // And says why: every candidate of the slot was dialled and refused.
        assert!(
            buf.contents()
                .contains("unserved slot sles 15-5 x86_64: no candidate connected ("),
            "{:?}",
            buf.contents()
        );
        assert!(
            buf.contents().contains(": unreachable"),
            "{:?}",
            buf.contents()
        );
    }

    /// An arch of a matched testplatform that the inventory has no host for is
    /// named. aarch64, not x86_64, keeps the process-global arbiter from
    /// arbitrating these hosts against `no_target_resolves_testplatforms`.
    #[tokio::test]
    async fn no_target_names_testplatform_arch_without_refhost() {
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let _refhosts_dir = use_unreachable_refhosts(&mut session, "addhost-arch");
        let tp = "base=sles(major=15,minor=5);arch=[aarch64,s390x]";
        set_testplatforms(&mut session, &[tp]);
        let args = matches(&AddHost, &[]);
        AddHost.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(
            out.contains(&format!("testplatform \"{tp}\": no refhost for arch s390x")),
            "{out:?}"
        );
        assert!(!out.contains("for arch aarch64"), "{out:?}");
    }

    /// A `-t` host held by another template names its holder instead of
    /// attaching silently; with nothing else attached the call still errors.
    #[tokio::test]
    async fn named_host_held_by_another_template_names_its_holder() {
        use mtui_hosts::{HostArbiter, Owner};

        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let _refhosts_dir = use_path_refhosts(&mut session);
        let arbiter: &'static HostArbiter = Box::leak(Box::new(HostArbiter::new()));
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        let other: Owner = ("reg".to_owned(), "SUSE:Maintenance:2:2".to_owned());
        {
            let base = session.metadata_mut().base_mut();
            base.arbiter = Some(arbiter);
            base.owner = Some(owner);
        }
        assert!(arbiter.try_acquire("h2", &other));
        // The same update in another session: unloading it here frees nothing.
        let elsewhere: Owner = ("theirs".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        assert!(arbiter.try_acquire("h3", &elsewhere));

        let args = matches(&AddHost, &["-t", "h2", "-t", "h3"]);
        let err = AddHost.call(&mut session, &args).await.unwrap_err();
        let msg = match &err {
            CommandError::Other(m) => m.clone(),
            other => panic!("expected refusal, got {other:?}"),
        };
        assert_eq!(
            msg,
            "could not attach any requested host: h2 (claimed by SUSE:Maintenance:2:2 in this \
             mtui process, freed by remove_host or unload there), h3 (claimed by another \
             session's SUSE:Maintenance:1:1 in this mtui process, freed by remove_host or \
             unload there)"
        );
        assert!(
            buf.contents().is_empty(),
            "with nothing added the error carries the refusal; no duplicate display line: {:?}",
            buf.contents()
        );
        assert_eq!(session.targets().len(), 1);
    }

    /// A `-t` host whose remote pool claim another template holds is refused
    /// with its holder named and nothing attaches: a fresh remote claim
    /// blocks `-t` with no override on that template. The holding template's
    /// `unlock --pool --force [host]` clears the claim and unblocks a retry.
    #[tokio::test]
    async fn named_host_with_remote_claim_is_blocked_naming_its_holder() {
        use mtui_hosts::{HostArbiter, Owner, POOL_LOCK_PATH};

        use crate::commands::HostsUnlock;
        use crate::commands::testkit::session_with_targets;

        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let _refhosts_dir = use_path_refhosts(&mut session);
        let arbiter: &'static HostArbiter = Box::leak(Box::new(HostArbiter::new()));
        let owner: Owner = ("reg".to_owned(), "SUSE:Maintenance:1:1".to_owned());
        {
            let base = session.metadata_mut().base_mut();
            base.arbiter = Some(arbiter);
            base.owner = Some(owner);
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let foreign =
            format!("{now}:otheruser:99:mtui pool SUSE:Maintenance:2:2 [bob]").into_bytes();
        // Kept by handle: the holding template below dials through a clone
        // sharing the same mock files, so its unlock is observable here.
        let holder_conn =
            crate::commands::testkit::product_host("remote-h2", "SLES", "15", "6", false)
                .with_file(POOL_LOCK_PATH, foreign.clone());
        session.inject_mock_connection("remote-h2", holder_conn.clone());

        let args = matches(&AddHost, &["-t", "remote-h2"]);
        let err = AddHost.call(&mut session, &args).await.unwrap_err();
        let msg = match &err {
            CommandError::Other(m) => m.clone(),
            other => panic!("expected refusal, got {other:?}"),
        };
        // The claim is on the host, so nothing in this process can free it.
        assert_eq!(
            msg,
            "could not attach any requested host: remote-h2 (claimed by SUSE:Maintenance:2:2)"
        );
        assert!(
            buf.contents().is_empty(),
            "with nothing added the error carries the refusal; no duplicate display line: {:?}",
            buf.contents()
        );
        assert_eq!(session.targets().len(), 1);

        // The refused template cannot clear the claim itself: `unlock`
        // resolves names against its own group, which the refused host never
        // joined.
        let unlock_args = matches(&HostsUnlock, &["-p", "-f", "-t", "remote-h2"]);
        let unlock_err = HostsUnlock
            .call(&mut session, &unlock_args)
            .await
            .unwrap_err();
        assert!(
            matches!(&unlock_err, CommandError::Other(m) if m.contains("remote-h2") && m.contains("not connected")),
            "{unlock_err:?}"
        );
        assert!(holder_conn.file_contents(POOL_LOCK_PATH).is_some());

        // The documented remedy runs where the host is attached: the holding
        // template force-removes the claim, and the retry attaches.
        let mut holder_target = Target::with_connection(
            "remote-h2",
            TargetState::Enabled,
            Box::new(holder_conn.clone()),
        );
        holder_target.set_rrid("SUSE:Maintenance:2:2");
        let (mut holder, holder_buf) =
            session_with_targets("SUSE:Maintenance:2:2", vec![holder_target]);
        let holder_args = matches(&HostsUnlock, &["-p", "-f", "-t", "remote-h2"]);
        HostsUnlock.call(&mut holder, &holder_args).await.unwrap();
        assert!(
            holder_buf
                .contents()
                .contains("remote-h2: pool claim removed"),
            "{:?}",
            holder_buf.contents()
        );
        assert!(holder_conn.file_contents(POOL_LOCK_PATH).is_none());

        let retry_args = matches(&AddHost, &["-t", "remote-h2"]);
        AddHost.call(&mut session, &retry_args).await.unwrap();
        assert!(
            session.targets().names().contains(&"remote-h2".to_owned()),
            "the retry attaches once the holder clears the claim"
        );
    }

    /// The refusal precedes the hold read and the workflow switch; `-t` is not
    /// refused.
    #[tokio::test]
    async fn a_minimal_report_picks_no_host_and_keeps_the_workflow() {
        let (mut session, buf, _conns) = crate::commands::testkit::no_targets_session(&[]);
        let _refhosts_dir = use_path_refhosts(&mut session);
        session.set_workflow(Workflow::Auto);
        session.hold_assumed = false;
        let err = AddHost
            .call(&mut session, &matches(&AddHost, &[]))
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "SUSE:SLFO:1.2:7819 is a minimal report: no product composes this update, so there is nothing to install and no reference host to pick; name one with -t to attach it anyway"
        );
        assert_eq!(session.metadata().workflow(), Workflow::Auto);
        assert_eq!(buf.contents(), "");

        session.hold_assumed = true;
        let args = matches(&AddHost, &["-t", "unreachable-minimal.invalid"]);
        let err = AddHost.call(&mut session, &args).await.unwrap_err();
        assert!(!err.to_string().contains("minimal report"), "{err}");
        assert_eq!(session.metadata().workflow(), Workflow::Manual);
    }

    /// A minimal document that still names a test platform is resolved as usual.
    #[tokio::test]
    async fn a_minimal_report_with_a_test_platform_is_not_refused() {
        let (mut session, buf, _conns) = crate::commands::testkit::no_targets_session(&[]);
        let _refhosts_dir = use_unreachable_refhosts(&mut session, "minimal-tp");
        let tp = "base=sles(major=15,minor=5);arch=[s390x]";
        set_testplatforms(&mut session, &[tp]);
        session.set_workflow(Workflow::Auto);
        AddHost
            .call(&mut session, &matches(&AddHost, &[]))
            .await
            .unwrap();
        assert_eq!(session.metadata().workflow(), Workflow::Manual);
        assert_eq!(
            buf.contents(),
            format!(
                "no reference hosts resolved/connected\ntestplatform \"{tp}\": no matching refhost\n"
            )
        );
    }
}
