//! The `list_versions` command.

use std::collections::BTreeMap;

use async_trait::async_trait;
use clap::{Arg, ArgAction, ArgMatches};
use mtui_types::rpmver::RPMVersion;
use mtui_types::system::System;

use super::support::{
    add_hosts_arg, host_completion, per_host, select_hosts, unanswered, with_minimal_report,
};
use crate::command::{Command, Scope};
use crate::display::VersionGroup;
use crate::error::{CommandError, CommandResult};
use crate::session::Session;

/// Builds the zypper-search query for `packages`. The exact `awk` formatting
/// keeps remote output in the shape [`parse_version_line`] expects.
fn versions_query(packages: &[String]) -> String {
    format!(
        "for p in {}; do zypper -n search -s --match-exact -t package $p; done \
         | grep -e ^[iv] | awk -F '|' '{{ print $2 $4 }}' | sort -u",
        packages.join(" ")
    )
}

/// Parses one `name version` output line into `(package, version)`.
fn parse_version_line(line: &str) -> Option<(String, String)> {
    let mut parts = line.split_whitespace();
    match (parts.next(), parts.next()) {
        (Some(pkg), Some(ver)) => Some((pkg.to_owned(), ver.to_owned())),
        _ => None,
    }
}

/// Lists the available versions of packages in the enabled repositories.
///
/// Runs `zypper search -s` per host and parses the `name version` lines, then
/// groups hosts sharing a package's version set so each version ladder renders
/// once per host-group. Packages default to the report's list absent
/// `-p/--package`. Hosts that did not answer in full are named.
pub struct ListVersions;

#[async_trait]
impl Command for ListVersions {
    fn name(&self) -> &'static str {
        "list_versions"
    }

    fn about(&self) -> Option<&'static str> {
        Some("Lists the available versions of packages in the enabled repositories.")
    }

    fn scope(&self) -> Scope {
        Scope::Fanout
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        add_hosts_arg(cmd).arg(
            Arg::new("package")
                .short('p')
                .long("package")
                .action(ArgAction::Append)
                .value_name("PACKAGE")
                .help("package name to show versions for (repeatable)"),
        )
    }

    fn complete(&self, session: &Session, text: &str, _line: &str) -> Vec<String> {
        host_completion(session, text)
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        let mut packages: Vec<String> = args
            .try_get_many::<String>("package")
            .ok()
            .flatten()
            .map(|it| it.cloned().collect())
            .unwrap_or_default();
        if packages.is_empty() {
            packages = session.metadata().get_package_list();
        }
        if packages.is_empty() {
            return Err(CommandError::Other(with_minimal_report(
                session,
                "no packages to query",
            )));
        }

        let targets = session.targets_mut();
        let hosts = select_hosts(targets, args, true)?;
        if hosts.is_empty() {
            return Err(CommandError::NoRefhostsDefined);
        }
        targets
            .run(per_host(&versions_query(&packages), &hosts))
            .await;

        // by_host_pkg[host][pkg] = [version strings] (preserving output order).
        let mut by_host_pkg: BTreeMap<String, BTreeMap<String, Vec<String>>> = BTreeMap::new();
        let mut systems: BTreeMap<String, System> = BTreeMap::new();
        for name in &hosts {
            let Some(t) = targets.get(name) else { continue };
            systems.insert(name.clone(), t.system().clone());
            let entry = by_host_pkg.entry(name.clone()).or_default();
            for line in t.lastout().split('\n') {
                if let Some((pkg, ver)) = parse_version_line(line) {
                    entry.entry(pkg).or_default().push(ver);
                }
            }
        }

        let unanswered = unanswered(targets, &hosts);

        // by_pkg_vers[pkg][version-tuple] = [hosts]; then group by host-set.
        let mut by_pkg_vers: BTreeMap<String, BTreeMap<Vec<String>, Vec<String>>> = BTreeMap::new();
        for (host, pvs) in &by_host_pkg {
            for (pkg, vs) in pvs {
                by_pkg_vers
                    .entry(pkg.clone())
                    .or_default()
                    .entry(vs.clone())
                    .or_default()
                    .push(host.clone());
            }
        }

        // by_hosts_pkg[host-set] = [(pkg, versions)].
        let mut by_hosts_pkg: BTreeMap<Vec<String>, Vec<(String, Vec<String>)>> = BTreeMap::new();
        for (pkg, vshs) in &by_pkg_vers {
            for (vs, hs) in vshs {
                by_hosts_pkg
                    .entry(hs.clone())
                    .or_default()
                    .push((pkg.clone(), vs.clone()));
            }
        }

        let groups: Vec<VersionGroup> = by_hosts_pkg
            .into_iter()
            .map(|(hs, pvs)| {
                let host_systems = hs
                    .iter()
                    .filter_map(|h| systems.get(h).map(|s| (h.clone(), s.clone())))
                    .collect();
                let pkg_versions = pvs
                    .into_iter()
                    .map(|(pkg, vers)| {
                        let parsed = vers
                            .iter()
                            .filter_map(|v| RPMVersion::parse(v).ok())
                            .collect();
                        (pkg, parsed)
                    })
                    .collect();
                (host_systems, pkg_versions)
            })
            .collect();

        if !groups.is_empty() {
            session.display.list_versions(&groups);
        } else if unanswered.len() < hosts.len() {
            session
                .display
                .println("No matching package versions found.");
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

#[cfg(test)]
mod tests {
    use mtui_hosts::MockConnection;
    use mtui_types::hostlog::CommandLog;

    use super::*;
    use crate::commands::testkit::{
        empty_session, host_with_own_system, matches, session_with_hosts, session_with_targets,
    };

    #[test]
    fn name_and_fanout_scope() {
        assert_eq!(ListVersions.name(), "list_versions");
        assert_eq!(ListVersions.scope(), Scope::Fanout);
    }

    #[test]
    fn parse_version_line_extracts_pair() {
        assert_eq!(
            parse_version_line("bash 5.1-1"),
            Some(("bash".to_owned(), "5.1-1".to_owned()))
        );
        assert_eq!(parse_version_line(""), None);
    }

    #[tokio::test]
    async fn renders_version_ladder() {
        let (mut session, buf) =
            session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "bash 5.1-1\n");
        let args = matches(&ListVersions, &["-p", "bash", "-t", "h1"]);
        ListVersions.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("bash:"), "{out}");
        assert!(out.contains("5.1-1"), "{out}");
    }

    #[tokio::test]
    async fn hostile_names_and_versions_are_listed_as_clean_lines_grouped_and_sorted_as_read() {
        let (mut session, buf) = session_with_hosts(
            "SUSE:Maintenance:1:1",
            &["h1"],
            "bash 5.1\u{1b}[2J\u{1b}]52;c;AAAA\u{7}-1\u{9b}31m\u{202e}\nba\u{202e}sh 5.2-1\n\
             zsh 1.5-1\nzsh 1\u{1b}[9m.0-1\n",
        );
        let args = matches(&ListVersions, &["-p", "bash", "-t", "h1"]);
        ListVersions.call(&mut session, &args).await.unwrap();
        assert_eq!(
            buf.contents(),
            "bash:\n-> 5.1-1\n\nbash:\n-> 5.2-1\n\nzsh:\n-> 1.0-1\n  -> 1.5-1\n\n"
        );
    }

    #[tokio::test]
    async fn empty_groups_prints_none_line() {
        // Queried, but no parseable `name version` line, so no groups are built.
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok\n");
        let args = matches(&ListVersions, &["-p", "bash", "-t", "h1"]);
        ListVersions.call(&mut session, &args).await.unwrap();
        assert!(
            buf.contents()
                .contains("No matching package versions found."),
            "{}",
            buf.contents()
        );
    }

    #[tokio::test]
    async fn no_packages_errors() {
        let (mut session, _buf) = empty_session();
        let args = matches(&ListVersions, &[]);
        let err = ListVersions.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(_)));
    }

    #[tokio::test]
    async fn a_minimal_report_says_why_there_is_no_package_to_query() {
        let (mut session, _buf, _conns) = crate::commands::testkit::no_targets_session(&["h1"]);
        let err = ListVersions
            .call(&mut session, &matches(&ListVersions, &[]))
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "no packages to query (SUSE:SLFO:1.2:7819 is a minimal report: no product composes this update, so there is nothing to install)"
        );
    }

    #[tokio::test]
    async fn hostile_systems_are_listed_as_one_bounded_line_each() {
        use crate::commands::testkit::{hostile_host, hostile_system_shown};
        let hosts = vec![
            hostile_host("h1", "bash 5.1-1\n"),
            hostile_host("h2", "bash 5.2-1\n"),
        ];
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", hosts);
        ListVersions
            .call(&mut session, &matches(&ListVersions, &["-p", "bash"]))
            .await
            .unwrap();
        let system = hostile_system_shown();
        assert_eq!(
            buf.contents(),
            format!(
                "version history from:\n  h1 ({system})\n\nbash:\n-> 5.1-1\n\n\
                 version history from:\n  h2 ({system})\n\nbash:\n-> 5.2-1\n\n"
            )
        );
    }

    /// What `list_versions -p bash` prints for `h1` and `h2` giving `answers`.
    async fn listed(answers: [(&str, i16); 2]) -> String {
        let hosts = ["h1", "h2"]
            .into_iter()
            .zip(answers)
            .map(|(h, (stdout, exit))| {
                let answer = CommandLog::new("", stdout, "", exit, 0);
                host_with_own_system(h, MockConnection::new(h).with_default(answer))
            })
            .collect();
        let (mut session, buf) = session_with_targets("SUSE:Maintenance:1:1", hosts);
        ListVersions
            .call(&mut session, &matches(&ListVersions, &["-p", "bash"]))
            .await
            .unwrap();
        buf.contents()
    }

    #[tokio::test]
    async fn a_host_that_never_answered_is_named() {
        assert_eq!(
            listed([("bash 5.1-1\n", 0), ("", -1)]).await,
            "bash:\n-> 5.1-1\n\nno complete answer from: h2\n"
        );
    }

    #[tokio::test]
    async fn no_version_is_reported_missing_when_no_host_answered() {
        assert_eq!(
            listed([("", -1), ("", -1)]).await,
            "no complete answer from: h1, h2\n"
        );
        assert_eq!(
            listed([("", 0), ("", -1)]).await,
            "No matching package versions found.\nno complete answer from: h2\n"
        );
        assert_eq!(
            listed([("", 0), ("", 1)]).await,
            "No matching package versions found.\n"
        );
    }
}
