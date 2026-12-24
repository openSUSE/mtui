//! Per-target package-version querier.
//!
//! Turns a list of package names into a `name -> Option<RPMVersion>` map by
//! running `rpm -q` (or
//! `dpkg-query` on Ubuntu) on the target and parsing the output. `None` means
//! the package is not installed. Duplicate lines for one package collapse to the
//! highest version.

use std::collections::HashMap;

use mtui_types::rpmver::RPMVersion;
use mtui_types::shellquote::quote_args;
use tracing::warn;

use super::Target;

/// The `rpm -q` whose `name version-release` lines [`PackageQuerier`] reads,
/// with [`not_installed_name`] for an absent package; rpm translates that line.
pub(crate) const RPM_QUERY: &str =
    "LC_ALL=C rpm -q --queryformat \"%{Name} %{Version}-%{Release}\n\"";

/// Extracts the package name from the rpm-style `package X is not installed`
/// line, or `None` when the line is not that shape.
///
/// Matches the rpm `package (.*) is not installed` line exactly: the name
/// is everything between the fixed prefix and suffix.
pub(crate) fn not_installed_name(line: &str) -> Option<&str> {
    line.strip_prefix("package ")
        .and_then(|rest| rest.strip_suffix(" is not installed"))
}

/// Extracts the package name from dpkg-query's `no packages found matching X`
/// stderr line, or `None` when the line is not that shape. Matched loosely
/// (`contains`, not an exact prefix) since the `dpkg-query: ` lead-in is only
/// documented, not pinned against a real binary.
fn dpkg_not_found_name(line: &str) -> Option<&str> {
    line.split("no packages found matching ").nth(1)
}

/// Adapter that runs `rpm -q` / `dpkg-query` on a [`Target`] and parses the
/// output into a version map.
pub struct PackageQuerier<'a> {
    target: &'a mut Target,
}

impl<'a> PackageQuerier<'a> {
    /// Binds the querier to `target`, used both as the call sink (`run` /
    /// `lastout`) and as the source of the rpm-vs-dpkg system distinction.
    #[must_use]
    pub fn new(target: &'a mut Target) -> Self {
        Self { target }
    }

    /// Queries the installed versions of `packages`.
    ///
    /// Returns a map from package name to [`RPMVersion`], or to `None` when the
    /// package is not installed. Duplicate lines for the same package collapse
    /// to the highest version. A version string that fails to parse is logged
    /// and skipped (best-effort tolerance of odd output).
    pub async fn versions(&mut self, packages: &[String]) -> HashMap<String, Option<RPMVersion>> {
        // Package names reach this root command line; quote each so a name
        // carrying shell metacharacters can never break out of its argument.
        let joined = quote_args(packages);
        let is_ubuntu = self.target.system().get_base().name == "ubuntu";
        let cmd = if is_ubuntu {
            format!("LC_ALL=C dpkg-query -W -f='${{Status}} ${{package}} ${{version}}\n' {joined}")
        } else {
            format!("{RPM_QUERY} {joined}")
        };
        self.target.run(&cmd).await;

        let output = self.target.lastout().to_owned();
        let cut_short = self.target.lastexit() == Some(-1);
        let mut pkgs: HashMap<String, Option<RPMVersion>> = HashMap::new();
        for line in output.lines() {
            if let Some(name) = not_installed_name(line) {
                pkgs.insert(name.to_owned(), None);
                continue;
            }
            let mut parts = line.split_whitespace();
            // `${Status}` is three words; a removed but not purged package keeps its version.
            let removed = is_ubuntu && parts.nth(2) == Some("config-files");
            let (name, ver) = match (parts.next(), parts.next().filter(|_| !removed)) {
                (Some(name), Some(ver)) => (name, ver),
                // dpkg-query lists a known but absent package with an empty version.
                (Some(name), None) if is_ubuntu && !cut_short => {
                    pkgs.entry(name.to_owned()).or_insert(None);
                    continue;
                }
                _ => continue,
            };
            let new_ver = match RPMVersion::parse(ver) {
                Ok(v) => v,
                Err(e) => {
                    warn!(package = name, version = ver, error = %e, "unparseable rpm version");
                    continue;
                }
            };
            pkgs.entry(name.to_owned())
                .and_modify(|existing| {
                    *existing = Some(match existing.take() {
                        Some(cur) => cur.max(new_ver.clone()),
                        None => new_ver.clone(),
                    });
                })
                .or_insert(Some(new_ver));
        }
        if is_ubuntu {
            // dpkg-query reports an absent package on stderr, not stdout —
            // without this, a genuinely-absent .deb would look identical to
            // one the query never answered about.
            let errors = self.target.lasterr().to_owned();
            for line in errors.lines() {
                if let Some(name) = dpkg_not_found_name(line) {
                    pkgs.entry(name.trim().to_owned()).or_insert(None);
                }
            }
        }
        pkgs
    }
}

#[cfg(test)]
mod tests {
    use mtui_types::enums::TargetState;
    use mtui_types::hostlog::CommandLog;

    use super::*;
    use crate::connection::MockConnection;

    fn target_with_output(stdout: &str) -> Target {
        let (t, _mock) = target_and_mock(stdout);
        t
    }

    /// Builds a target and returns a shared `MockConnection` handle whose
    /// `commands()` observes what the target issued (the mock's `issued` log is
    /// an `Arc`, shared across clones even after the box is moved into the
    /// target).
    fn target_and_mock(stdout: &str) -> (Target, MockConnection) {
        let mock = MockConnection::new("h1").with_default(CommandLog::new("", stdout, "", 0, 0));
        let target = Target::with_connection("h1", TargetState::Enabled, Box::new(mock.clone()));
        (target, mock)
    }

    #[tokio::test]
    async fn parses_installed_versions() {
        let mut t = target_with_output("bash 5.1-1\ncoreutils 8.32-2\n");
        let mut q = PackageQuerier::new(&mut t);
        let map = q
            .versions(&["bash".to_owned(), "coreutils".to_owned()])
            .await;
        assert_eq!(map["bash"], Some(RPMVersion::parse("5.1-1").unwrap()));
        assert_eq!(map["coreutils"], Some(RPMVersion::parse("8.32-2").unwrap()));
    }

    #[tokio::test]
    async fn not_installed_maps_to_none() {
        let mut t = target_with_output("package foo is not installed\nbash 5.1-1\n");
        let mut q = PackageQuerier::new(&mut t);
        let map = q.versions(&["foo".to_owned(), "bash".to_owned()]).await;
        assert_eq!(map["foo"], None);
        assert_eq!(map["bash"], Some(RPMVersion::parse("5.1-1").unwrap()));
    }

    #[tokio::test]
    async fn duplicate_lines_collapse_to_highest() {
        let mut t = target_with_output("kernel 5.3.18-1\nkernel 5.3.18-3\nkernel 5.3.18-2\n");
        let mut q = PackageQuerier::new(&mut t);
        let map = q.versions(&["kernel".to_owned()]).await;
        assert_eq!(map["kernel"], Some(RPMVersion::parse("5.3.18-3").unwrap()));
    }

    #[tokio::test]
    async fn rpm_command_used_for_non_ubuntu() {
        let (mut t, mock) = target_and_mock("");
        let mut q = PackageQuerier::new(&mut t);
        let _ = q.versions(&["bash".to_owned()]).await;
        assert!(
            mock.commands()
                .iter()
                .any(|c| c.starts_with("LC_ALL=C rpm -q"))
        );
    }

    #[tokio::test]
    async fn malicious_package_name_is_shell_quoted() {
        // A package name carrying shell metacharacters must reach the host as a
        // single quoted argument, never as an injected command.
        let (mut t, mock) = target_and_mock("");
        let mut q = PackageQuerier::new(&mut t);
        let _ = q.versions(&["foo; rm -rf /".to_owned()]).await;
        let cmd = mock.commands().into_iter().next().expect("one command ran");
        assert!(
            cmd.starts_with("LC_ALL=C rpm -q"),
            "unexpected command: {cmd:?}"
        );
        // The `; rm` sequence must not appear as a bare shell separator.
        assert!(
            !cmd.contains("\" foo; rm") && !cmd.ends_with("foo; rm -rf /"),
            "metacharacters leaked unquoted: {cmd:?}"
        );
        // Re-splitting the queryformat tail must keep the value as one token.
        let tokens = shlex::split(&cmd).expect("command re-splits");
        assert!(
            tokens.iter().any(|tok| tok == "foo; rm -rf /"),
            "package name not a single literal token: {tokens:?}"
        );
    }

    #[tokio::test]
    async fn dpkg_command_used_for_ubuntu() {
        let (mut t, mock) = target_and_mock("");
        t.set_system(
            mtui_types::system::System::new(
                mtui_types::system::SystemProduct::new("ubuntu", "22.04", "x86_64"),
                Default::default(),
                false,
            ),
            false,
        );
        let mut q = PackageQuerier::new(&mut t);
        let _ = q.versions(&["bash".to_owned()]).await;
        assert_eq!(
            mock.commands(),
            ["LC_ALL=C dpkg-query -W -f='${Status} ${package} ${version}\n' bash"]
        );
    }

    #[tokio::test]
    async fn dpkg_not_found_on_stderr_maps_to_none() {
        let mock = MockConnection::new("h1").with_default(CommandLog::new(
            "",
            "",
            "dpkg-query: no packages found matching foo\n",
            0,
            0,
        ));
        let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(mock));
        t.set_system(
            mtui_types::system::System::new(
                mtui_types::system::SystemProduct::new("ubuntu", "22.04", "x86_64"),
                Default::default(),
                false,
            ),
            false,
        );
        let mut q = PackageQuerier::new(&mut t);
        let map = q.versions(&["foo".to_owned()]).await;
        assert_eq!(map["foo"], None);
    }

    #[tokio::test]
    async fn dpkg_removed_but_not_purged_is_not_installed() {
        let (mut t, _mock) = target_and_mock(
            "deinstall ok config-files foo 1.0-1\n\
             install ok installed bash 5.1-6\n\
             deinstall ok config-files bash 5.2-1\n\
             deinstall ok config-files libc6 2.35-1\n\
             hold ok installed libc6 2.34-1\n\
             install ok half-configured vim 9.0-1\n",
        );
        t.set_system(
            mtui_types::system::System::new(
                mtui_types::system::SystemProduct::new("ubuntu", "22.04", "x86_64"),
                Default::default(),
                false,
            ),
            false,
        );
        let map = PackageQuerier::new(&mut t)
            .versions(&["foo", "bash", "libc6", "vim"].map(str::to_owned))
            .await;
        let at = |v| Some(RPMVersion::parse(v).unwrap());
        assert_eq!(map["foo"], None);
        assert_eq!(map["bash"], at("5.1-6"));
        assert_eq!(map["libc6"], at("2.34-1"));
        assert_eq!(map["vim"], at("9.0-1"));
    }

    #[tokio::test]
    async fn dpkg_name_without_a_version_is_not_installed_unless_cut_short() {
        let dpkg = "install ok installed bash 5.1-6\n\
                    unknown ok not-installed bash \n\
                    unknown ok not-installed foo \n";
        for (base, stdout, exit, expected) in [
            ("ubuntu", dpkg, 0, Some(None)),
            ("ubuntu", dpkg, 1, Some(None)),
            ("ubuntu", dpkg, -1, None),
            ("SLES", "bash 5.1-6\nbash \nfoo \n", 0, None),
        ] {
            let mock =
                MockConnection::new("h1").with_default(CommandLog::new("", stdout, "", exit, 0));
            let mut t = Target::with_connection("h1", TargetState::Enabled, Box::new(mock));
            t.set_system(
                mtui_types::system::System::new(
                    mtui_types::system::SystemProduct::new(base, "22.04", "x86_64"),
                    Default::default(),
                    false,
                ),
                false,
            );
            let map = PackageQuerier::new(&mut t)
                .versions(&["bash".to_owned(), "foo".to_owned()])
                .await;
            assert_eq!(map.get("foo").cloned(), expected, "{base} exit {exit}");
            assert!(map["bash"].is_some(), "{base} exit {exit}");
        }
    }
}
