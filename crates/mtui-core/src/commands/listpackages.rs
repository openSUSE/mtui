//! The `list_packages` command.

use std::cmp::Ordering;

use async_trait::async_trait;
use clap::{Arg, ArgAction, ArgMatches};
use mtui_hosts::PackageQuerier;
use mtui_types::sanitize::{MESSAGE_LIMIT, QUOTE_LIMIT, one_line};

use super::support::{
    add_hosts_arg, host_completion, minimal_report, select_hosts, unanswered, with_minimal_report,
};
use crate::command::{Command, Scope};
use crate::error::{CommandError, CommandResult};
use crate::session::Session;

/// Lists packages and their installed versions on the reference hosts.
///
/// For each selected host it queries the installed version of every package (the
/// report's list plus any `-p/--package` extras) and prints a colored state
/// versus the required version: blue "not installed", yellow "update needed"
/// (older), green "updated" (at or above), red "too recent" (newer), yellow "not
/// checked" (the query gave no usable answer under that name). Hosts that did not
/// answer in full are also named.
/// `-w/--wanted` instead prints the versions the report wants, touching no host.
pub struct ListPackages;

/// The rendered state of a package on a host, distinguishing the outcomes a
/// bare `Option<Ordering>` cannot express: [`PkgState::Blank`] — installed but
/// nothing to compare against (no template loaded, the host never seeded with
/// this package, or an empty required), rendering an empty state column;
/// [`PkgState::NotInstalled`] — the querier found it absent;
/// [`PkgState::NotChecked`] — the query gave no answer for it; and
/// [`PkgState::Cmp`] — installed and comparable to a required version.
#[derive(Clone, Copy)]
enum PkgState {
    Blank,
    NotInstalled,
    NotChecked,
    Cmp(Ordering),
}

/// Maps a [`PkgState`] to its colored state label.
fn state_label(display: &crate::display::CommandPromptDisplay, state: PkgState) -> String {
    match state {
        PkgState::Blank => String::new(),
        PkgState::NotInstalled => display.blue("not installed"),
        PkgState::NotChecked => display.yellow("not checked"),
        PkgState::Cmp(Ordering::Less) => display.yellow("update needed"),
        PkgState::Cmp(Ordering::Equal) => display.green("updated"),
        PkgState::Cmp(Ordering::Greater) => display.red("too recent"),
    }
}

#[async_trait]
impl Command for ListPackages {
    fn name(&self) -> &'static str {
        "list_packages"
    }

    fn about(&self) -> Option<&'static str> {
        Some("Lists packages and their installed versions on the reference hosts.")
    }

    fn scope(&self) -> Scope {
        Scope::Fanout
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        add_hosts_arg(cmd)
            .arg(
                Arg::new("package")
                    .short('p')
                    .long("package")
                    .action(ArgAction::Append)
                    .value_name("PACKAGE")
                    .help("package name to list (repeatable)"),
            )
            .arg(
                Arg::new("wanted")
                    .short('w')
                    .long("wanted")
                    .action(ArgAction::SetTrue)
                    .help("print versions wanted by the testreport"),
            )
    }

    fn complete(&self, session: &Session, text: &str, _line: &str) -> Vec<String> {
        host_completion(session, text)
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        if args.get_flag("wanted") {
            return self.run_wanted(session);
        }

        let extra: Vec<String> = args
            .try_get_many::<String>("package")
            .ok()
            .flatten()
            .map(|it| it.cloned().collect())
            .unwrap_or_default();

        let mut pkgs = session.metadata().get_package_list();
        for name in extra {
            if !pkgs.contains(&name) {
                pkgs.push(name);
            }
        }
        if pkgs.is_empty() {
            return Err(match minimal_report(session) {
                Some(minimal) => CommandError::Other(format!(
                    "{}; name a package with -p to query it anyway",
                    minimal.why
                )),
                None => CommandError::MissingPackages,
            });
        }

        let targets = session.targets_mut();
        let hosts = select_hosts(targets, args, true)?;
        if hosts.is_empty() {
            return Err(CommandError::NoRefhostsDefined);
        }

        // Concurrent: a serial `.await` per host would turn an 11-host group
        // into 11 sequential SSH round-trips. `values_mut()` hands back disjoint
        // `&mut Target`, so each `rpm -q` is an independent future.
        let selected: std::collections::HashSet<&str> = hosts.iter().map(String::as_str).collect();
        let queries = targets
            .targets_mut()
            .filter(|t| selected.contains(t.hostname()))
            .map(|t| {
                let name = t.hostname().to_owned();
                let system = t.system().to_string();
                let pkgs = &pkgs;
                async move {
                    let versions = PackageQuerier::new(t).versions(pkgs).await;
                    let mut lines: Vec<(String, String, PkgState)> = Vec::new();
                    for pkg in pkgs {
                        let current = versions.get(pkg);
                        let wanted = t
                            .packages()
                            .iter()
                            .find(|p| &p.name == pkg)
                            .and_then(|p| p.required().cloned());
                        // An installed package with nothing to compare against
                        // renders BLANK, never "not installed".
                        let state = match (current, &wanted) {
                            (None, _) => PkgState::NotChecked,
                            (Some(None), _) => PkgState::NotInstalled,
                            (Some(Some(c)), Some(w)) => PkgState::Cmp(c.cmp(w)),
                            (Some(Some(_)), None) => PkgState::Blank,
                        };
                        let version = current
                            .and_then(Option::as_ref)
                            .map_or_else(String::new, |v| v.shown());
                        lines.push((pkg.clone(), version, state));
                    }
                    (name, system, lines)
                }
            })
            .collect::<Vec<_>>();
        let mut rendered: Vec<(String, String, Vec<(String, String, PkgState)>)> =
            futures::future::join_all(queries).await;
        // `values_mut()` yields hostname-sorted order; `-t a,b` must render in
        // the order given.
        rendered
            .sort_by_key(|(name, _, _)| hosts.iter().position(|h| h == name).unwrap_or(usize::MAX));
        let unanswered = unanswered(targets, &hosts);

        for (name, system, lines) in rendered {
            session
                .display
                .println(&format!("packages on {name} ({system}):"));
            for (pkg, version, state) in lines {
                let state = state_label(&session.display, state);
                session
                    .display
                    .println(&format!("{pkg:30}: {version:20} {state}"));
            }
            session.display.println("");
        }
        if !unanswered.is_empty() {
            session.display.println(&format!(
                "no complete answer from: {}",
                unanswered.join(", ")
            ));
        }
        Ok(())
    }
}

impl ListPackages {
    /// The `-w/--wanted` path: the versions the report wants, grouped by
    /// product, without touching any host.
    fn run_wanted(&self, session: &mut Session) -> CommandResult {
        let packages = session.metadata().base().packages.clone();
        if packages.is_empty() {
            let line =
                with_minimal_report(session, "No wanted package versions in the loaded report.");
            session.display.println(&line);
            return Ok(());
        }
        let mut products: Vec<&String> = packages.keys().collect();
        products.sort();
        for product in products {
            session.display.println(&format!(
                "Packages for version {}:",
                one_line(product, Some(QUOTE_LIMIT))
            ));
            let mut names: Vec<&String> = packages[product].keys().collect();
            names.sort();
            for name in names {
                let version = match one_line(&packages[product][name], Some(MESSAGE_LIMIT)) {
                    line if line.is_empty() => "(unprintable)".to_owned(),
                    line => line,
                };
                session
                    .display
                    .println(&format!("{name:30}: {version:20} "));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use mtui_hosts::MockConnection;
    use mtui_types::hostlog::CommandLog;

    use super::*;
    use crate::commands::testkit::{
        empty_session, host_with_own_system, matches, session_host_no_template, session_with_hosts,
        session_with_targets,
    };

    #[test]
    fn name_and_fanout_scope() {
        assert_eq!(ListPackages.name(), "list_packages");
        assert_eq!(ListPackages.scope(), Scope::Fanout);
    }

    #[tokio::test]
    async fn loaded_template_extra_installed_but_unseeded_is_blank() {
        // A template is loaded but `-p bash` is not seeded on the host, so there
        // is no required version: BLANK, neither "not installed" nor "updated".
        // The same path a host with an unparsed system takes.
        let (mut session, buf) =
            session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "bash 5.1-1\n");
        assert!(session.metadata().is_loaded());
        let args = matches(&ListPackages, &["-p", "bash", "-t", "h1"]);
        ListPackages.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("packages on h1"), "{out}");
        assert!(out.contains("bash"), "{out}");
        assert!(out.contains("5.1-1"), "{out}");
        assert!(!out.contains("not installed"), "{out}");
        assert!(!out.contains("updated"), "{out}");
        assert!(
            out.lines().any(|l| l.starts_with("bash")
                && l.contains("5.1-1")
                && l.trim_end() == format!("{:30}: {:20}", "bash", "5.1-1").trim_end()),
            "{out}"
        );
    }

    #[tokio::test]
    async fn no_template_installed_is_blank_state() {
        // No template loaded, so nothing to compare against: blank, never
        // "updated" and never "not installed".
        let (mut session, buf) = session_host_no_template(&["h1"], "bash 5.1-1\n");
        assert!(!session.metadata().is_loaded());
        let args = matches(&ListPackages, &["-p", "bash", "-t", "h1"]);
        ListPackages.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("bash"), "{out}");
        assert!(out.contains("5.1-1"), "{out}");
        assert!(!out.contains("updated"), "{out}");
        assert!(!out.contains("not installed"), "{out}");
        // The exact line: version, then trailing whitespace where the colored
        // state word would be.
        assert!(
            out.lines().any(|l| l.starts_with("bash")
                && l.contains("5.1-1")
                && l.trim_end() == format!("{:30}: {:20}", "bash", "5.1-1").trim_end()),
            "{out}"
        );
    }

    #[tokio::test]
    async fn no_template_absent_is_not_installed() {
        let (mut session, buf) =
            session_host_no_template(&["h1"], "package ghostpkg is not installed\n");
        let args = matches(&ListPackages, &["-p", "ghostpkg", "-t", "h1"]);
        ListPackages.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("not installed"), "{out}");
        assert!(!out.contains("updated"), "{out}");
    }

    #[tokio::test]
    async fn not_installed_is_blue_state() {
        let (mut session, buf) = session_with_hosts(
            "SUSE:Maintenance:1:1",
            &["h1"],
            "package ghostpkg is not installed\n",
        );
        let args = matches(&ListPackages, &["-p", "ghostpkg", "-t", "h1"]);
        ListPackages.call(&mut session, &args).await.unwrap();
        assert!(
            buf.contents().contains("not installed"),
            "{}",
            buf.contents()
        );
    }

    #[tokio::test]
    async fn a_hostile_version_is_one_clean_line_and_is_compared_as_read() {
        use mtui_types::package::Package;
        let (mut session, buf) = session_with_hosts(
            "SUSE:Maintenance:1:1",
            &["h1"],
            &format!(
                "bash 5.1\u{1b}[2J\u{1b}]52;c;AAAA\u{7}-1\u{9b}31m\u{202e}\n\
                 zsh {}\ncoreutils 8.32-2\n",
                "9".repeat(301)
            ),
        );
        let t = session.targets_mut().get_mut("h1").unwrap();
        let system = t.system().to_string();
        let required = |name: &str, version: &str| {
            let mut pkg = Package::new(name);
            pkg.set_required(Some(version)).unwrap();
            pkg
        };
        t.set_packages(vec![
            required("bash", "5.1-1"),
            required("coreutils", "8.32-2"),
        ]);
        let args = matches(
            &ListPackages,
            &["-p", "bash", "-p", "zsh", "-p", "coreutils", "-t", "h1"],
        );
        ListPackages.call(&mut session, &args).await.unwrap();
        assert_eq!(
            buf.contents(),
            format!(
                "packages on h1 ({system}):\n\
                 {:30}: {:20} too recent\n\
                 {:30}: {}…[truncated] \n\
                 {:30}: {:20} updated\n\n",
                "bash",
                "5.1-1",
                "zsh",
                "9".repeat(300),
                "coreutils",
                "8.32-2"
            )
        );
    }

    #[tokio::test]
    async fn no_packages_errors() {
        let (mut session, _buf) = empty_session();
        let args = matches(&ListPackages, &[]);
        let err = ListPackages.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::MissingPackages));
        assert_eq!(
            err.to_string(),
            "Missing packages: TestReport not loaded and no -p given."
        );
    }

    #[tokio::test]
    async fn update_needed_when_installed_older_than_required() {
        use mtui_types::package::Package;
        let (mut session, buf) =
            session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "bash 5.0-1\n");
        // The report requires a newer version than what is installed.
        {
            let t = session.targets_mut().get_mut("h1").unwrap();
            let mut pkg = Package::new("bash");
            pkg.set_required(Some("5.1-1")).unwrap();
            t.set_packages(vec![pkg]);
        }
        let args = matches(&ListPackages, &["-p", "bash", "-t", "h1"]);
        ListPackages.call(&mut session, &args).await.unwrap();
        assert!(
            buf.contents().contains("update needed"),
            "{}",
            buf.contents()
        );
    }

    #[tokio::test]
    async fn too_recent_when_installed_newer_than_required() {
        use mtui_types::package::Package;
        let (mut session, buf) =
            session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "bash 6.0-1\n");
        {
            let t = session.targets_mut().get_mut("h1").unwrap();
            let mut pkg = Package::new("bash");
            pkg.set_required(Some("5.1-1")).unwrap();
            t.set_packages(vec![pkg]);
        }
        let args = matches(&ListPackages, &["-p", "bash", "-t", "h1"]);
        ListPackages.call(&mut session, &args).await.unwrap();
        assert!(buf.contents().contains("too recent"), "{}", buf.contents());
    }

    #[tokio::test]
    async fn seeded_report_package_installed_is_not_labeled_not_installed() {
        // An installed package seeded with its required version must render a
        // comparison state, never "not installed" beside a shown version.
        // Unseeded, `wanted` is None and this hits `(Some, None) => NotInstalled`.
        use std::collections::HashMap;

        use mtui_types::package::Package;
        let (mut session, buf) = session_with_hosts(
            "SUSE:Maintenance:44759:413589",
            &["h1"],
            "hplip 3.26.4-150600.4.9.1\n",
        );
        {
            // As a loaded report and `connect_and_add_hosts` would: metadata so
            // `get_package_list()` surfaces hplip, plus the seeded required.
            let base = session.metadata_mut().base_mut();
            let mut per_product = HashMap::new();
            per_product.insert("hplip".to_owned(), "3.26.4-150600.4.12.1".to_owned());
            base.packages.insert("15-SP6".to_owned(), per_product);

            let t = session.targets_mut().get_mut("h1").unwrap();
            let mut pkg = Package::new("hplip");
            pkg.set_required(Some("3.26.4-150600.4.12.1")).unwrap();
            t.set_packages(vec![pkg]);
        }
        let args = matches(&ListPackages, &["-t", "h1"]);
        ListPackages.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("3.26.4-150600.4.9.1"), "version shown: {out}");
        assert!(out.contains("update needed"), "{out}");
        assert!(
            !out.lines()
                .any(|l| l.contains("3.26.4-150600.4.9.1") && l.contains("not installed")),
            "installed package must never be labeled 'not installed': {out}"
        );
    }

    #[tokio::test]
    async fn extra_naming_a_report_package_prints_one_row() {
        use std::collections::HashMap;

        use mtui_types::package::Package;
        let (mut session, buf) = session_with_hosts(
            "SUSE:Maintenance:44759:413589",
            &["h1"],
            "hplip 3.26.4-150600.4.9.1\n",
        );
        {
            let base = session.metadata_mut().base_mut();
            let mut per_product = HashMap::new();
            per_product.insert("hplip".to_owned(), "3.26.4-150600.4.12.1".to_owned());
            base.packages.insert("15-SP6".to_owned(), per_product);

            let t = session.targets_mut().get_mut("h1").unwrap();
            let mut pkg = Package::new("hplip");
            pkg.set_required(Some("3.26.4-150600.4.12.1")).unwrap();
            t.set_packages(vec![pkg]);
        }
        let args = matches(&ListPackages, &["-p", "hplip", "-t", "h1"]);
        ListPackages.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        let row = format!("{:30}:", "hplip");
        let rows = out.lines().filter(|l| l.starts_with(&row)).count();
        assert_eq!(rows, 1, "one hplip row per host: {out}");
    }

    #[tokio::test]
    async fn repeated_extra_prints_one_row() {
        let (mut session, buf) = session_host_no_template(&["h1"], "bash 5.1-1\n");
        let args = matches(&ListPackages, &["-p", "bash", "-p", "bash", "-t", "h1"]);
        ListPackages.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        let row = format!("{:30}:", "bash");
        let rows = out.lines().filter(|l| l.starts_with(&row)).count();
        assert_eq!(rows, 1, "one bash row per host: {out}");
    }

    #[tokio::test]
    async fn wanted_prints_report_versions_without_hosts() {
        use std::collections::HashMap;
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        {
            let base = session.metadata_mut().base_mut();
            let mut per_product = HashMap::new();
            per_product.insert("bash".to_owned(), "5.1-1".to_owned());
            base.packages.insert("SLES-15.5".to_owned(), per_product);
        }
        let args = matches(&ListPackages, &["-w"]);
        ListPackages.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("Packages for version SLES-15.5:"), "{out}");
        assert!(out.contains("bash"), "{out}");
        assert!(out.contains("5.1-1"), "{out}");
    }

    #[tokio::test]
    async fn a_hostile_wanted_version_is_one_clean_bounded_line() {
        use std::collections::HashMap;
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        session.metadata_mut().base_mut().packages.insert(
            "SLES-15.5".to_owned(),
            HashMap::from([
                (
                    "bash".to_owned(),
                    "5.1\u{1b}]52;c;AAAA\u{7}-1\nforged: line\u{202e}".to_owned(),
                ),
                ("vim".to_owned(), "\u{202e}".to_owned()),
                ("zsh".to_owned(), "9".repeat(301)),
            ]),
        );
        let args = matches(&ListPackages, &["-w"]);
        ListPackages.call(&mut session, &args).await.unwrap();
        assert_eq!(
            buf.contents(),
            format!(
                "Packages for version SLES-15.5:\n{:30}: {:20} \n{:30}: {:20} \n\
                 {:30}: {}…[truncated] \n",
                "bash",
                "5.1-1 forged: line",
                "vim",
                "(unprintable)",
                "zsh",
                "9".repeat(300)
            )
        );
    }

    #[tokio::test]
    async fn a_hostile_wanted_product_is_one_clean_bounded_line() {
        use std::collections::HashMap;
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        for product in ["15\u{1b}[2J\u{2028}forged".to_owned(), "x".repeat(81)] {
            session.metadata_mut().base_mut().packages.insert(
                product,
                HashMap::from([("bash".to_owned(), "5.1-1".to_owned())]),
            );
        }
        let args = matches(&ListPackages, &["-w"]);
        ListPackages.call(&mut session, &args).await.unwrap();
        assert_eq!(
            buf.contents(),
            format!(
                "Packages for version 15 forged:\n{:30}: {:20} \n\
                 Packages for version {}…[truncated]:\n{:30}: {:20} \n",
                "bash",
                "5.1-1",
                "x".repeat(80),
                "bash",
                "5.1-1"
            )
        );
    }

    #[tokio::test]
    async fn wanted_empty_report_prints_none_line() {
        let (mut session, buf) = empty_session();
        let args = matches(&ListPackages, &["-w"]);
        ListPackages.call(&mut session, &args).await.unwrap();
        assert!(
            buf.contents()
                .contains("No wanted package versions in the loaded report."),
            "{}",
            buf.contents()
        );
    }

    #[tokio::test]
    async fn multi_host_output_follows_requested_order_not_sorted() {
        // The query iterates hostname-sorted, so requesting z8 before a1 pins
        // that the render restores the caller's `-t` order.
        let (mut session, buf) =
            session_with_hosts("SUSE:Maintenance:1:1", &["a1", "z8"], "bash 5.1-1\n");
        let args = matches(&ListPackages, &["-p", "bash", "-t", "z8", "-t", "a1"]);
        ListPackages.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        let z_pos = out.find("packages on z8").expect("z8 block present");
        let a_pos = out.find("packages on a1").expect("a1 block present");
        assert!(
            z_pos < a_pos,
            "requested order z8 before a1 must be kept:\n{out}"
        );
    }

    #[tokio::test]
    async fn a_minimal_report_says_why_no_package_is_named() {
        let (mut session, buf, _conns) = crate::commands::testkit::no_targets_session(&["h1"]);
        let err = ListPackages
            .call(&mut session, &matches(&ListPackages, &[]))
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "SUSE:SLFO:1.2:7819 is a minimal report: no product composes this update, so there is nothing to install; name a package with -p to query it anyway"
        );

        ListPackages
            .call(&mut session, &matches(&ListPackages, &["-w"]))
            .await
            .unwrap();
        assert_eq!(
            buf.contents(),
            "No wanted package versions in the loaded report. (SUSE:SLFO:1.2:7819 is a minimal report: no product composes this update, so there is nothing to install)\n"
        );
    }

    #[tokio::test]
    async fn a_minimal_report_still_queries_a_package_named_with_p() {
        let (mut session, buf, conns) = crate::commands::testkit::no_targets_session(&["h1"]);
        ListPackages
            .call(&mut session, &matches(&ListPackages, &["-p", "foo"]))
            .await
            .unwrap();
        assert_eq!(conns[0].events().len(), 1, "{:?}", conns[0].events());
        assert_eq!(
            buf.contents(),
            format!(
                "packages on h1 (unknown--):\n{:30}: {:20} not checked\n\n",
                "foo", ""
            )
        );
    }

    #[tokio::test]
    async fn a_hostile_system_is_listed_as_one_bounded_line() {
        use crate::commands::testkit::{hostile_host, hostile_system_shown};
        let host = hostile_host("h1", "bash 5.1-1\n");
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", vec![host]);
        ListPackages
            .call(
                &mut session,
                &matches(&ListPackages, &["-p", "bash", "-t", "h1"]),
            )
            .await
            .unwrap();
        assert_eq!(
            buf.contents(),
            format!(
                "packages on h1 ({}):\n{:30}: {:20} \n\n",
                hostile_system_shown(),
                "bash",
                "5.1-1"
            )
        );
    }

    /// What `list_packages -p bash -p zsh` prints for `h1`, which ran `true` before.
    async fn listed_after_an_earlier_command(answer: CommandLog) -> String {
        let conn = MockConnection::new("h1")
            .with_response(
                "true",
                CommandLog::new("true", "bash 9-9\nzsh 9-9\n", "", 0, 0),
            )
            .with_default(answer);
        let host = host_with_own_system("h1", conn);
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", vec![host]);
        session.targets_mut().run("true").await;
        let args = matches(&ListPackages, &["-p", "bash", "-p", "zsh"]);
        ListPackages.call(&mut session, &args).await.unwrap();
        buf.contents()
            .strip_prefix("packages on h1 (sles-h1-x86_64):\n")
            .expect("the header")
            .to_owned()
    }

    fn row(package: &str, version: &str, state: &str) -> String {
        format!("{package:30}: {version:20} {state}\n")
    }

    #[tokio::test]
    async fn a_host_that_never_answered_has_its_packages_not_checked() {
        let out = listed_after_an_earlier_command(CommandLog::new("", "", "", -1, 0)).await;
        assert_eq!(
            out,
            format!(
                "{}{}\nno complete answer from: h1\n",
                row("bash", "", "not checked"),
                row("zsh", "", "not checked")
            )
        );
    }

    #[tokio::test]
    async fn a_failed_query_without_package_lines_is_not_checked() {
        let failed = CommandLog::new("", "", "rpm: command not found\n", 127, 0);
        let out = listed_after_an_earlier_command(failed).await;
        assert_eq!(
            out,
            format!(
                "{}{}\n",
                row("bash", "", "not checked"),
                row("zsh", "", "not checked")
            )
        );
    }

    #[tokio::test]
    async fn only_the_packages_without_an_answer_are_not_checked() {
        let cut = CommandLog::new("", "package bash is not installed\n", "", -1, 0);
        assert_eq!(
            listed_after_an_earlier_command(cut).await,
            format!(
                "{}{}\nno complete answer from: h1\n",
                row("bash", "", "not installed"),
                row("zsh", "", "not checked")
            )
        );
        let absent = CommandLog::new("", "bash 5.1-1\npackage zsh is not installed\n", "", 1, 0);
        assert_eq!(
            listed_after_an_earlier_command(absent).await,
            format!(
                "{}{}\n",
                row("bash", "5.1-1", ""),
                row("zsh", "", "not installed")
            )
        );
    }
}
