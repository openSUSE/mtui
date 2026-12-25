//! Downgrade command templates (role `downgrader`).
//!
//! Downgrade carries a `list_command` (enumerate installed/available versions)
//! and a `command`. The list probes every package in a **single** zypper
//! invocation (the real `$packages`) and pipes it through awk; the command is
//! one transaction per host, interpolating the names (`$packages`) and their
//! `name=version` specs (`$specs`). Both use [`SubstMode::Safe`] so the
//! shell/awk `$`-tokens (`$2`, `$4`) survive, the `slmicro` entry is
//! transactional with a reboot, and `LIST_COMMAND`'s leading newline keeps the
//! first command off the prompt line in the transcript `show_log` prints.
//!
//! # The probe guard
//!
//! `LIST_COMMAND`'s output *is* the downgrade, so a silently failing probe
//! hands [`crate::reports::update_flow::perform_downgrade`] an empty version
//! map: zero commands run, success reported — in the rollback that runs after
//! an update has already failed. `dead_probes`' `lastexit != 0` gate cannot see
//! it, because as one pipeline the script's status was awk's, which exits `0`
//! over empty input.
//!
//! The technique is the update templates' (see
//! [`crate::update_workflow::actions::update`]): per-stage capture, a
//! **builtin** `printf` feeding the filter, and `mtui_probe_ok` printing a
//! start-of-line marker, split across `printf`'s format string and argument,
//! before exiting with the tool's own status. awk is guarded too.
//!
//! ## Why the accepted set is `0`, `104` and `106`
//!
//! `104` (`ZYPPER_EXIT_INF_CAP_NOT_FOUND`) is what `zypper search` sets on an
//! empty result table: the legitimate "this host carries none of these
//! packages", routine in a mixed group. Refusing it would fail the rollback on
//! every host the update never touched.
//!
//! `106` (`ZYPPER_EXIT_INF_REPO_SKIPPED`) is accepted because `init_repos()`
//! raises it for **any** skipped repository without saying which, and here the
//! run *is* the recovery from a failed update, so aborting hosts that would have
//! rolled back correctly is the more expensive mistake. The update templates
//! ask whether the update's own repo survived; that cannot be asked here, as
//! `downgrade_body` removes the issue repository before the probe runs.
//! **Residual:** if the skipped repository carries the released versions the
//! list is silently short. `downgrade_verdict` catches that against the update's
//! `required` version, but a standalone `downgrade` has none loaded; the
//! transcript note exists to prompt that comparison.
//!
//! ## The notes share a stream with the parser
//!
//! Both accepted-status notes print to **stdout**, which
//! [`crate::reports::update_flow::parse_downgrade_versions`] reads back as the
//! version list, taking *any* line containing a space-equals-space as a
//! `name`/`version` row. They are safe only because neither contains that
//! separator (a reword into "no package = no rollback" would inject a bogus
//! package the flow then downgrades), which
//! `rendered_script::the_probe_notes_never_parse_as_versions` pins.
//!
//! ## What is not guarded
//!
//! The middle of the filter chain: `grep`, `sed` or a missing binary among them
//! yields an empty list at awk's `0`. Closing it needs `pipefail` (not POSIX) or
//! `${PIPESTATUS[@]}` (bash-only), while these scripts run under whatever
//! `/bin/sh` a refhost provides.

use crate::update_workflow::actions::{ActionCommands, SubstMode};
use crate::update_workflow::{Family, family};

/// zypper/slmicro downgrade list command, shared by both.
///
/// One `zypper -n se -s` invocation for the whole package list: a per-package
/// `for` loop reloads the repo metadata each time and, piped through a
/// block-buffered awk with no PTY, emits nothing until the last iteration — so a
/// long list blows the SSH no-output timeout (`connection_timeout`, default
/// 300s). See the module docs for the probe guard.
///
/// Every `$` meant for the remote shell is written `$$`; the awk field refs
/// (`$2`, `$4`) stay bare. Shell variables are `mtui_`-prefixed *and*
/// `$$`-escaped, so no future `$name` template variable can expand one away.
///
/// `LC_ALL=C` because zypper translates the `(System Packages)` the filter drops.
const LIST_COMMAND: &str = r#"
mtui_probe_ok() {
  case "$$2" in
  0) return 0 ;;
  # Both notes print to stdout, which parse_downgrade_versions also reads. It
  # splits on space-equals-space, so no note may ever contain that separator.
  104)
    printf 'mtui: note: %s exited 104, no package matched; nothing to downgrade here\n' "$$1"
    return 0
    ;;
  106)
    printf 'mtui: note: %s exited 106, a repository was skipped; the version list may be short\n' "$$1"
    return 0
    ;;
  esac
  printf 'mtui: could not %s\n' "determine what to downgrade: $$1 exited $$2"
  exit "$$2"
}
mtui_rows=$$(LC_ALL=C zypper -n se -s --match-exact -t package $packages)
mtui_probe_ok "zypper -n se" $$?
mtui_versions=$$(printf '%s\n' "$$mtui_rows" | grep -v "(System" | grep '^[iv]' | sed "s, ,,g" | awk -F "|" '{ print $2,"=",$4 }')
mtui_probe_ok "awk" $$?
printf '%s\n' "$$mtui_versions"
"#;

/// The `--force-resolution` flag, only under `force`.
fn force_flag(force: bool) -> &'static str {
    if force { " --force-resolution" } else { "" }
}

/// zypper downgrade command: one transaction, sent only when `rpm -q` finds
/// every package installed. POSIX redirection, since `&>` backgrounds `rpm`
/// under dash.
fn zypper_cmd(force: bool) -> String {
    format!(
        "rpm -q $packages >/dev/null 2>&1 && LC_ALL=C zypper -n in -C{} --oldpackage -y $specs",
        force_flag(force)
    )
}

/// slmicro downgrade command: one transaction.
fn slm_cmd(force: bool) -> String {
    format!(
        "LC_ALL=C transactional-update --continue -n pkg in{} --oldpackage -y $specs",
        force_flag(force)
    )
}

/// Makes the booted snapshot the default again, dropping a staged one; needs
/// no repository. Exits `1` when the booted snapshot already is the default.
/// On success it also schedules a re-registration check for the next boot.
pub(crate) const TRANSACTIONAL_ROLLBACK: &str = "LC_ALL=C transactional-update -n rollback";

/// yum downgrade command, verbatim.
const YUM_CMD: &str = "LC_ALL=C yum -y downgrade $packages";

/// zypper downgrade.
fn zypper(force: bool) -> ActionCommands {
    ActionCommands::command_only(zypper_cmd(force))
        .with_list_command(LIST_COMMAND)
        .with_mode(SubstMode::Safe)
}

/// slmicro (transactional) downgrade.
fn slmicro(force: bool) -> ActionCommands {
    ActionCommands::with_reboot(slm_cmd(force))
        .with_list_command(LIST_COMMAND)
        .with_mode(SubstMode::Safe)
}

/// yum downgrade. It has no version probe, so the flow fails its hosts
/// instead of sending this.
fn yum() -> ActionCommands {
    ActionCommands::command_only(YUM_CMD).with_mode(SubstMode::Safe)
}

/// The downgrade command for `(release, transactional)`, or `None` for an
/// unknown key (provider maps `None` to `MissingDowngraderError`). `force`
/// adds `--force-resolution` to the zypper-family transaction.
#[must_use]
pub(crate) fn downgrader(
    release: &str,
    transactional: bool,
    force: bool,
) -> Option<ActionCommands> {
    family(release, transactional).map(|f| match f {
        Family::Zypper => zypper(force),
        Family::Yum => yum(),
        Family::Transactional => slmicro(force),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn every_family_renders_one_command_over_the_whole_set() {
        let vars: HashMap<&str, &str> = [
            ("packages", "pkg-a pkg-c"),
            ("specs", "'pkg-a=1.0-1' 'pkg-c=3.0-1'"),
        ]
        .into_iter()
        .collect();
        for force in [false, true] {
            let f = if force { " --force-resolution" } else { "" };
            let render = |release: &str, transactional: bool| {
                downgrader(release, transactional, force)
                    .unwrap()
                    .render_command(&vars)
                    .unwrap()
            };
            assert_eq!(
                render("15", false),
                format!(
                    "rpm -q pkg-a pkg-c >/dev/null 2>&1 && LC_ALL=C zypper -n in -C{f} --oldpackage -y \
                     'pkg-a=1.0-1' 'pkg-c=3.0-1'"
                )
            );
            assert_eq!(
                render("slmicro", true),
                format!(
                    "LC_ALL=C transactional-update --continue -n pkg in{f} --oldpackage -y \
                     'pkg-a=1.0-1' 'pkg-c=3.0-1'"
                )
            );
            assert_eq!(
                render("YUM", false),
                "LC_ALL=C yum -y downgrade pkg-a pkg-c"
            );
        }
    }

    #[test]
    fn list_command_probes_all_packages_in_one_call() {
        // A per-package `for` loop piped through a block-buffered awk produces
        // no output until the last iteration, blowing the SSH no-output timeout.
        let cmds = downgrader("15", false, false).unwrap();
        let vars: HashMap<&str, &str> = [("packages", "a b c")].into_iter().collect();
        let listed = cmds.render_list_command(&vars).unwrap().unwrap();
        assert!(!listed.contains("for p in"), "{listed}");
        // The whole invocation, not the bare token `zypper`, which the probe
        // guard's own label ("zypper -n se") also carries.
        assert_eq!(
            listed
                .matches("zypper -n se -s --match-exact -t package")
                .count(),
            1,
            "{listed}"
        );
        assert!(
            listed.contains("zypper -n se -s --match-exact -t package a b c"),
            "{listed}"
        );
        assert!(listed.contains("{ print $2,\"=\",$4 }"));
        // Discriminating: the doubled form contains the single-brace substring.
        assert!(!listed.contains("{{"), "{listed}");
        assert_the_probe_is_guarded("zypper", &listed, "a b c");
    }

    #[test]
    fn slmicro_list_command_probes_all_packages_in_one_call() {
        // The slmicro probe is the same single-invocation shape as zypper's.
        let cmds = downgrader("slmicro", true, false).unwrap();
        let vars: HashMap<&str, &str> = [("packages", "a b")].into_iter().collect();
        let listed = cmds.render_list_command(&vars).unwrap().unwrap();
        assert!(!listed.contains("for p in"), "{listed}");
        assert_eq!(
            listed
                .matches("zypper -n se -s --match-exact -t package")
                .count(),
            1,
            "{listed}"
        );
        assert!(
            listed.contains("zypper -n se -s --match-exact -t package a b"),
            "{listed}"
        );
        assert_the_probe_is_guarded("slmicro", &listed, "a b");
    }

    /// The `$$`-escaping and probe-guard contract, asserted on the **rendered**
    /// text: a bare `$` meant for the remote shell still looks right in the
    /// source, and a mangled escape renders a broken script no
    /// `MockConnection`-level test could notice.
    ///
    /// Pinned by shape rather than as one literal blob, so editing the guard's
    /// prose does not fail this while a semantic change slips through.
    fn assert_the_probe_is_guarded(name: &str, listed: &str, packages: &str) {
        // A `$$` surviving substitution is one the shell reads as its own PID.
        assert!(
            !listed.contains("$$"),
            "{name}: an unresolved `$$` reached the remote shell: {listed}"
        );
        // Undefined, `mtui_probe_ok …` is "command not found" on stderr and the
        // script carries on to emit an empty list at exit 0 — the bug it closes.
        let guard_at = listed
            .find("mtui_probe_ok() {")
            .unwrap_or_else(|| panic!("{name}: the probe guard is not defined at all: {listed}"));
        let first_call = listed
            .find("mtui_probe_ok \"")
            .unwrap_or_else(|| panic!("{name}: nothing ever calls the probe guard: {listed}"));
        assert!(
            guard_at < first_call,
            "{name}: the guard must be defined before any probe runs: {listed}"
        );
        // `0` is the only status accepted without a word in the transcript.
        assert!(
            listed.contains("  case \"$2\" in\n  0) return 0 ;;\n"),
            "{name}: the guard must accept `0` outright: {listed}"
        );
        // `104` — `zypper search`'s empty result table. Dropped, every host in
        // a mixed group carrying none of the packages becomes a failed rollback.
        assert!(
            listed.contains("  104)\n    printf 'mtui: note: %s exited 104,"),
            "{name}: `104` must stay the legitimate no-op: {listed}"
        );
        // `106` — any skipped repository, which `init_repos()` cannot name.
        // Dropped, the recovery aborts on refhosts carrying one stale repo.
        assert!(
            listed.contains("  106)\n    printf 'mtui: note: %s exited 106,"),
            "{name}: `106` must be noted, not refused: {listed}"
        );
        // The notes' separator constraint lives two modules away, so the script
        // names it where they are written.
        assert!(
            listed.contains("parse_downgrade_versions"),
            "{name}: the notes must name the parser whose stream they share: {listed}"
        );
        // Every other status marks and exits with the probe's own status, the
        // marker split across the format string and its argument so the
        // script's own text does not contain it.
        assert!(
            listed.contains(
                "  printf 'mtui: could not %s\\n' \"determine what to downgrade: $1 exited $2\"\n  exit \"$2\"\n}\n"
            ),
            "{name}: an unrecognised probe status must mark and exit: {listed}"
        );
        assert!(
            !listed.contains("mtui: could not determine what to downgrade"),
            "{name}: the script text must not contain the marker it prints, or a \
             transcript echoing the command would read as a probe failure: {listed}"
        );
        // One contiguous block, every step load-bearing: the probe runs **alone**
        // in a command substitution so the assignment takes zypper's own status
        // (POSIX XCU 2.9.1, versus a pipeline's last stage — awk, which exits 0
        // on empty input); the guard reads it on the very next line before
        // anything clobbers `$?`; the filters are fed by the builtin `printf`,
        // not `echo`/`xargs`, so no `ARG_MAX` sits between probe and filter; and
        // awk's own status is guarded in turn as that pipeline's last stage.
        assert!(
            listed.contains(&format!(
                "mtui_rows=$(LC_ALL=C zypper -n se -s --match-exact -t package {packages})\n\
                 mtui_probe_ok \"zypper -n se\" $?\n\
                 mtui_versions=$(printf '%s\\n' \"$mtui_rows\" | grep -v \"(System\" | \
                 grep '^[iv]' | sed \"s, ,,g\" | awk -F \"|\" '{{ print $2,\"=\",$4 }}')\n\
                 mtui_probe_ok \"awk\" $?\n"
            )),
            "{name}: the version list must be captured, guarded, filtered, guarded: {listed}"
        );
        // Discriminating: the block above proves the guarded form is present,
        // not that an unguarded second capture is gone — one carrying both
        // would satisfy it while the unguarded capture silently won.
        assert_eq!(
            listed.matches("awk -F \"|\"").count(),
            1,
            "{name}: exactly one awk may filter the rows: {listed}"
        );
        // Capturing the rows and forgetting to re-emit them would hand the flow
        // empty stdout at exit 0 — this fix reintroducing its own bug.
        assert!(
            listed.ends_with("printf '%s\\n' \"$mtui_versions\"\n"),
            "{name}: the script must end by emitting the version list: {listed}"
        );
    }

    #[test]
    fn yum_has_no_list_command() {
        let cmds = downgrader("YUM", false, false).unwrap();
        assert!(cmds.list_command.is_none());
    }

    #[test]
    fn slmicro_is_transactional_with_reboot() {
        let cmds = downgrader("slmicro", true, false).unwrap();
        assert_eq!(
            cmds.render_reboot().unwrap(),
            Some("systemctl reboot".into())
        );
    }

    #[test]
    fn unknown_key_is_none() {
        assert!(downgrader("99", false, false).is_none());
    }

    /// Executes the *rendered* `LIST_COMMAND` (and the zypper downgrade
    /// command) under a real `/bin/sh`, with stubs first on `PATH`.
    ///
    /// A shell, because the subject is shell semantics — *which command's
    /// status the script reports* — and `MockConnection` scripts one exit code
    /// per command string, so it cannot produce "the probe failed but the last
    /// pipeline stage succeeded", which is #451 in one sentence.
    ///
    /// The stub appends to a sentinel file on every invocation, so a case whose
    /// headline assertion is a *negative* can also show the script reached the
    /// stub at all — otherwise a `PATH` mistake makes it vacuous.
    #[cfg(unix)]
    mod rendered_script {
        use std::ffi::OsString;
        use std::fs;
        use std::process::Command;

        use super::*;
        use crate::reports::update_flow::parse_downgrade_versions;
        use crate::update_workflow::actions::sh_harness::{sh_output, write_exe};

        /// The start of the line a failed probe prints.
        ///
        /// Matched at the **start of a line** only: nothing stops a host
        /// echoing this sentence mid-line (a `set -x` trace, a log line quoting
        /// an earlier run), so only a line beginning with it is mtui's verdict.
        const PROBE_MARKER: &str = "mtui: could not determine what to downgrade";

        /// A `zypper -n se -s` row for an **installed** package, in the real
        /// table's shape: status, name, type, version, arch, repository. The
        /// filter chain turns it into the `pkg-a = 1.0-1` line
        /// `parse_downgrade_versions` splits on `" = "`.
        const INSTALLED_ROW: &str = "i | pkg-a | package | 1.0-1 | x86_64 | test-repo";

        /// A table every row of which the filter chain drops: one whose
        /// repository is `(System Packages)` — installed, but no repository
        /// offers it, so there is no released version to go back to — and one
        /// for a package that is not installed (blank status column).
        const FILTERED_ROWS: &str = "i | pkg-a | package | 1.0-1 | x86_64 | (System Packages)\n  \
                                     | pkg-a | package | 2.0-1 | x86_64 | test-repo";

        /// What `zypper se` prints on the run that exits `104`.
        const NO_MATCH_STDOUT: &str = "No matching items found.";

        /// The stub `zypper`. Every call the probe makes is `zypper -n se …`,
        /// so `$2` discriminates, and the `esac` fallthrough keeps a future
        /// subcommand from silently exiting non-zero. Every arm records its
        /// invocation, the liveness signal the negative assertions rest on.
        const ZYPPER_STUB: &str = r#"#!/bin/sh
# A failed append must not look like a healthy probe (no set -e in the stub).
printf '%s\n' "$2" >> "$MTUI_STUB_DIR/probe.ran" || exit 97
case "$2" in
se)
    if [ -n "$MTUI_STUB_SE_ROWS" ]; then printf '%s\n' "$MTUI_STUB_SE_ROWS"; fi
    exit "$MTUI_STUB_SE_EXIT"
    ;;
esac
exit 0
"#;

        /// A temp dir holding the stub executables plus the sentinel files they
        /// append to.
        struct Stubs {
            dir: tempfile::TempDir,
            path: OsString,
        }

        impl Stubs {
            fn new() -> Self {
                let dir = tempfile::tempdir().expect("tempdir");
                write_exe(dir.path(), "zypper", ZYPPER_STUB);
                // Keep the inherited PATH behind the stubs: the template also
                // calls the real `grep`, `sed` and `awk`.
                let mut path = dir.path().as_os_str().to_owned();
                if let Some(inherited) = std::env::var_os("PATH") {
                    path.push(":");
                    path.push(inherited);
                }
                Self { dir, path }
            }

            /// Every `zypper` subcommand the stub saw, in order.
            fn probe_invocations(&self) -> Vec<String> {
                fs::read_to_string(self.dir.path().join("probe.ran"))
                    .unwrap_or_default()
                    .lines()
                    .map(ToOwned::to_owned)
                    .collect()
            }
        }

        /// The two downgraders that share `LIST_COMMAND`. Both run through every
        /// case, so a future divergence that guards only one is noticed.
        fn downgraders() -> Vec<(&'static str, ActionCommands)> {
            vec![
                (
                    "zypper",
                    downgrader("15", false, false).expect("zypper downgrader"),
                ),
                (
                    "slmicro",
                    downgrader("slmicro", true, false).expect("slmicro downgrader"),
                ),
            ]
        }

        /// The knobs one scripted run is driven with. [`Default`] is the wholly
        /// healthy probe: one installed row, everything exits `0`.
        #[derive(Clone, Copy)]
        struct Knobs {
            /// `zypper -n se`'s status — the probe whose output *is* the version
            /// list.
            se_exit: i32,
            /// awk's status. Non-zero shadows `awk` on `PATH` with a stub that
            /// consumes stdin and exits with it — the other way the list comes
            /// back empty with nothing visibly wrong.
            awk_exit: i32,
            /// The `zypper -n se -s` table, one row per line.
            rows: &'static str,
        }

        impl Default for Knobs {
            fn default() -> Self {
                Self {
                    se_exit: 0,
                    awk_exit: 0,
                    rows: INSTALLED_ROW,
                }
            }
        }

        /// What one scripted run produced.
        struct Ran {
            /// The script's own exit status — what the flow records as
            /// `Target::lastexit` and `dead_probes` filters on.
            code: i32,
            /// The script's stdout — what the flow parses into the version map,
            /// and what `show_log` shows the operator.
            stdout: String,
            /// The script's stderr, captured for sentinel-miss diagnostics.
            stderr: String,
        }

        impl Ran {
            /// The probe-failure marker line, if the script printed one at the
            /// start of a line.
            fn marker(&self) -> Option<&str> {
                self.stdout
                    .lines()
                    .find(|l| l.starts_with(PROBE_MARKER))
                    .map(str::trim_end)
            }

            /// The `name = version` lines the flow would parse
            /// (`parse_downgrade_versions` splits on `" = "`).
            fn versions(&self) -> Vec<&str> {
                self.stdout.lines().filter(|l| l.contains(" = ")).collect()
            }
        }

        /// Renders `cmds`'s list command and runs it under `/bin/sh -c`.
        ///
        /// A non-zero `awk_exit` shadows the real `awk` for this run only —
        /// `Stubs` is per-case, so nothing leaks and no serialisation is needed.
        fn run_script(cmds: &ActionCommands, stubs: &Stubs, knobs: Knobs) -> Ran {
            if knobs.awk_exit != 0 {
                write_exe(
                    stubs.dir.path(),
                    "awk",
                    &format!("#!/bin/sh\ncat > /dev/null\nexit {}\n", knobs.awk_exit),
                );
            }
            let vars: HashMap<&str, &str> = [("packages", "pkg-a")].into_iter().collect();
            let rendered = cmds
                .render_list_command(&vars)
                .expect("safe substitute never fails")
                .expect("both downgraders carry a list command");
            let mut cmd = Command::new("/bin/sh");
            cmd.arg("-c")
                .arg(&rendered)
                .env("PATH", &stubs.path)
                .env_remove("LC_ALL")
                .env("MTUI_STUB_DIR", stubs.dir.path())
                .env("MTUI_STUB_SE_EXIT", knobs.se_exit.to_string())
                .env("MTUI_STUB_SE_ROWS", knobs.rows);
            let out = sh_output(&mut cmd);
            Ran {
                code: out
                    .status
                    .code()
                    .unwrap_or_else(|| panic!("script died on a signal: {:?}", out.status)),
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            }
        }

        #[track_caller]
        fn assert_reached_stub(name: &str, stubs: &Stubs, ran: &Ran, expected: &str) {
            let invocations = stubs.probe_invocations();
            assert!(
                invocations.iter().any(|c| c == expected),
                "{name}: the script never reached the stub zypper at all: {invocations:?}\n\
                 code: {}\nstdout: {}\nstderr: {}",
                ran.code,
                ran.stdout,
                ran.stderr,
            );
        }

        #[test]
        fn a_failed_se_probe_fails_the_script_and_emits_no_versions() {
            // Issue #451: a failing `zypper -n se -s` (locked ZYpp stack, no
            // repositories, unreadable rpmdb, zypper missing) returns an empty
            // list, and as a pipeline its status was awk's — `0` on empty input.
            // The flow recorded exit `0`, the host never entered `dead_probes`,
            // and the rollback reported success having reverted nothing.
            for (name, cmds) in downgraders() {
                let stubs = Stubs::new();
                let ran = run_script(
                    &cmds,
                    &stubs,
                    Knobs {
                        se_exit: 7,
                        ..Knobs::default()
                    },
                );
                // Liveness first: an empty `PATH` produces the negative below too.
                assert_reached_stub(name, &stubs, &ran, "se");
                assert_eq!(
                    ran.marker(),
                    Some(format!("{PROBE_MARKER}: zypper -n se exited 7").as_str()),
                    "{name}: the marker must start a line and name the probe and its \
                     status: {}",
                    ran.stdout
                );
                assert!(
                    ran.versions().is_empty(),
                    "{name}: a failed probe must emit no version line: {:?}",
                    ran.versions()
                );
                // Pass-through, not a sentinel: a POSIX `exit N` truncates to
                // `0..=255`, so an invented value would sit inside zypper's
                // space. The marker carries the meaning; non-zero is what
                // `dead_probes` filters on.
                assert_eq!(
                    ran.code, 7,
                    "{name}: the script must exit with the probe's own status"
                );
            }
        }

        #[test]
        fn only_zero_104_and_106_are_accepted_by_the_downgrade_probe() {
            // The whole vocabulary, not a sample: the informational band, its
            // boundaries (`99`, `108`), the package-not-found neighbours
            // (`4`, `5`, `8`) and plain errors — so any new acceptable code has
            // to be argued for here. `107` (`ZYPPER_EXIT_INF_RPM_SCRIPT_FAILED`)
            // is refused despite being a transaction success: that argument is
            // "the transaction committed", and `se` installs nothing.
            for code in [
                1, 2, 3, 4, 5, 6, 7, 8, 99, 100, 101, 102, 103, 105, 107, 108, 255,
            ] {
                for (name, cmds) in downgraders() {
                    let stubs = Stubs::new();
                    let ran = run_script(
                        &cmds,
                        &stubs,
                        Knobs {
                            se_exit: code,
                            ..Knobs::default()
                        },
                    );
                    assert_eq!(
                        ran.marker(),
                        Some(format!("{PROBE_MARKER}: zypper -n se exited {code}").as_str()),
                        "{name}: probe exit {code} must be refused: {}",
                        ran.stdout
                    );
                    assert!(
                        ran.versions().is_empty(),
                        "{name}: probe exit {code} must emit no version line: {:?}",
                        ran.versions()
                    );
                    assert_eq!(
                        ran.code, code,
                        "{name}: probe exit {code} must be reported verbatim"
                    );
                }
            }
            // And the three accepted codes, or the loop above proves only that
            // the script always fails. `104` (`ZYPPER_EXIT_INF_CAP_NOT_FOUND`)
            // is `se`'s empty result table: a host carrying none of these
            // packages, routine in a mixed group. `106`
            // (`ZYPPER_EXIT_INF_REPO_SKIPPED`) is raised by `init_repos()` for
            // *any* skipped repository without saying which, and refusing it
            // would abort the recovery on refhosts carrying one stale repo.
            for (name, cmds) in downgraders() {
                for code in [0, 104, 106] {
                    let stubs = Stubs::new();
                    let ran = run_script(
                        &cmds,
                        &stubs,
                        Knobs {
                            se_exit: code,
                            ..Knobs::default()
                        },
                    );
                    assert_eq!(
                        ran.marker(),
                        None,
                        "{name}: probe exit {code} must be accepted: {}",
                        ran.stdout
                    );
                    assert_eq!(
                        ran.code, 0,
                        "{name}: probe exit {code} must not fail the probe: {}",
                        ran.stdout
                    );
                }
            }
        }

        #[test]
        fn a_broken_awk_fails_the_downgrade_probe() {
            // awk *produces* the list, and guarding `zypper se` alone does not
            // cover it: an awk exiting `2`, or missing from `PATH`, yields an
            // empty list at status `0` — #451's verdict through a different
            // command. Free to read: `$?` after the pipeline is already awk's.
            for (name, cmds) in downgraders() {
                let stubs = Stubs::new();
                let ran = run_script(
                    &cmds,
                    &stubs,
                    Knobs {
                        awk_exit: 2,
                        ..Knobs::default()
                    },
                );
                assert_reached_stub(name, &stubs, &ran, "se");
                assert_eq!(
                    ran.marker(),
                    Some(format!("{PROBE_MARKER}: awk exited 2").as_str()),
                    "{name}: the marker must name awk: {}",
                    ran.stdout
                );
                assert_eq!(ran.code, 2, "{name}: awk's own status is reported");
            }
        }

        #[test]
        fn a_healthy_probe_emits_the_parsable_version_list() {
            // One `name = version` line per installed package, in the shape
            // `parse_downgrade_versions` splits on. Capturing the rows and
            // forgetting to re-emit them gives the flow empty stdout at exit
            // `0` — the restructure reintroducing the bug it fixes.
            for (name, cmds) in downgraders() {
                let stubs = Stubs::new();
                let ran = run_script(&cmds, &stubs, Knobs::default());
                assert_eq!(
                    ran.versions(),
                    vec!["pkg-a = 1.0-1"],
                    "{name}: the probe must emit the parsable version list: {}",
                    ran.stdout
                );
                assert_eq!(ran.marker(), None, "{name}: {}", ran.stdout);
                assert_eq!(ran.code, 0, "{name}: a healthy probe succeeds");
            }
        }

        #[test]
        fn a_host_with_none_of_the_packages_stays_a_noop() {
            // `104` on an empty result table is, in a mixed group, a host
            // carrying none of the update's packages — nothing to roll back.
            // Refusing it turns every such host into a failed rollback.
            for (name, cmds) in downgraders() {
                let stubs = Stubs::new();
                let ran = run_script(
                    &cmds,
                    &stubs,
                    Knobs {
                        se_exit: 104,
                        rows: NO_MATCH_STDOUT,
                        ..Knobs::default()
                    },
                );
                assert_reached_stub(name, &stubs, &ran, "se");
                assert_eq!(
                    ran.marker(),
                    None,
                    "{name}: a host carrying none of the packages is not a probe \
                     failure: {}",
                    ran.stdout
                );
                assert!(
                    ran.versions().is_empty(),
                    "{name}: no package matched, so no version line: {:?}",
                    ran.versions()
                );
                assert_eq!(ran.code, 0, "{name}: and the no-op must not fail");
            }
        }

        #[test]
        fn the_probe_notes_never_parse_as_versions() {
            // Everything this template prints goes to stdout, which
            // `parse_downgrade_versions` reads back as the version list, taking
            // any line carrying the separator as a `name`/`version` row. A
            // reword ("… exited 104, no package = no rollback") would quietly
            // add a package the flow then downgrades. Driven through the real
            // parser against the real script's real stdout, so a reword is
            // caught because it *parses*, not because a literal stopped
            // matching.
            for (name, cmds) in downgraders() {
                for (case, knobs, expected) in [
                    // A refused status: only the failure marker on stdout.
                    (
                        "a failed probe",
                        Knobs {
                            se_exit: 7,
                            rows: "",
                            ..Knobs::default()
                        },
                        Vec::new(),
                    ),
                    // `104`: the note, and nothing else.
                    (
                        "the 104 note",
                        Knobs {
                            se_exit: 104,
                            rows: NO_MATCH_STDOUT,
                            ..Knobs::default()
                        },
                        Vec::new(),
                    ),
                    // `106`: the note *alongside* a real version line — the
                    // realistic shape, and discriminating in a way the note-only
                    // cases are not, since a note that parsed shows up as a
                    // second entry rather than as empty-versus-non-empty.
                    (
                        "the 106 note beside a real row",
                        Knobs {
                            se_exit: 106,
                            ..Knobs::default()
                        },
                        vec![("pkg-a".to_owned(), "1.0-1".to_owned())],
                    ),
                ] {
                    let stubs = Stubs::new();
                    let ran = run_script(&cmds, &stubs, knobs);
                    // Anti-vacuity: without a note on stdout the assertion below
                    // holds for the wrong reason. Matched on the prefix, not on
                    // the wording the script is free to change.
                    assert!(
                        ran.stdout
                            .lines()
                            .any(|l| l.starts_with("mtui: note: ") || l.starts_with(PROBE_MARKER)),
                        "{name}/{case}: the script printed no note at all, so nothing is \
                         being tested: {}",
                        ran.stdout
                    );
                    let parsed = parse_downgrade_versions(&ran.stdout);
                    let mut got: Vec<(String, String)> = parsed.into_iter().collect();
                    got.sort();
                    assert_eq!(
                        got, expected,
                        "{name}/{case}: the notes must contribute no package to the version \
                         map: {}",
                        ran.stdout
                    );
                }
            }
        }

        #[test]
        fn rows_filtered_to_nothing_is_a_noop() {
            // The probe answers `0` with a good table whose every row the filter
            // chain drops. Pins the chain surviving the `printf`-fed command
            // substitution, and it is the case a probe guard is most likely to
            // get wrong: "the filter matched nothing" and "the filter could not
            // run" reach the same empty variable.
            for (name, cmds) in downgraders() {
                let stubs = Stubs::new();
                let ran = run_script(
                    &cmds,
                    &stubs,
                    Knobs {
                        rows: FILTERED_ROWS,
                        ..Knobs::default()
                    },
                );
                assert_reached_stub(name, &stubs, &ran, "se");
                assert_eq!(
                    ran.marker(),
                    None,
                    "{name}: rows filtered to nothing is not a probe failure: {}",
                    ran.stdout
                );
                assert!(
                    ran.versions().is_empty(),
                    "{name}: every row is filtered, so no version line: {:?}",
                    ran.versions()
                );
                assert_eq!(ran.code, 0, "{name}: and it must not fail");
            }
        }

        #[test]
        fn a_translated_host_still_offers_the_released_version() {
            // The update's own version is installed and no repository offers it
            // any more; zypper 1.14 on a Czech host words that row like this.
            const STUB: &str = r#"#!/bin/sh
printf '%s\n' "$2" >> "$MTUI_STUB_DIR/probe.ran" || exit 97
if [ "$LC_ALL" = C ]; then
    printf '%s\n' 'S  | Name  | Type    | Version | Arch   | Repository' \
        'i  | pkg-a | package | 2.0-1   | noarch | (System Packages)' \
        'v  | pkg-a | package | 1.0-1   | noarch | repo-oss (16.1)'
else
    printf '%s\n' 'S  | Name  | Type    | Version | Arch   | Repository' \
        'i  | pkg-a | balíček | 2.0-1   | noarch | (Systémové balíčky)' \
        'v  | pkg-a | balíček | 1.0-1   | noarch | repo-oss (16.1)'
fi
"#;
            for (name, cmds) in downgraders() {
                let stubs = Stubs::new();
                write_exe(stubs.dir.path(), "zypper", STUB);
                let ran = run_script(&cmds, &stubs, Knobs::default());
                assert_reached_stub(name, &stubs, &ran, "se");
                assert_eq!(ran.code, 0, "{name}: {}", ran.stdout);
                let got: Vec<(String, String)> =
                    parse_downgrade_versions(&ran.stdout).into_iter().collect();
                assert_eq!(
                    got,
                    [("pkg-a".to_owned(), "1.0-1".to_owned())],
                    "{name}: the installed update is not a version to go back to: {}",
                    ran.stdout
                );
            }
        }

        /// Runs the rendered zypper downgrade command for `pkg-a`/`pkg-c` with
        /// stub `rpm` (exiting `rpm_exit`) and `zypper`, each recording its argv.
        fn run_downgrade(rpm_exit: i32) -> (i32, Vec<String>, Vec<String>) {
            const RECORD: &str = "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$MTUI_STUB_DIR/$(basename \"$0\").ran\" || exit 97\n";
            let stubs = Stubs::new();
            write_exe(
                stubs.dir.path(),
                "rpm",
                &format!("{RECORD}exit \"$MTUI_STUB_RPM_EXIT\"\n"),
            );
            write_exe(stubs.dir.path(), "zypper", &format!("{RECORD}exit 0\n"));
            let vars: HashMap<&str, &str> = [
                ("packages", "pkg-a pkg-c"),
                ("specs", "'pkg-a=1.0-1' 'pkg-c=3.0-1'"),
            ]
            .into_iter()
            .collect();
            let rendered = downgrader("15", false, false)
                .expect("zypper downgrader")
                .render_command(&vars)
                .expect("safe substitute never fails");
            let mut cmd = Command::new("/bin/sh");
            cmd.arg("-c")
                .arg(&rendered)
                .env("PATH", &stubs.path)
                .env("MTUI_STUB_DIR", stubs.dir.path())
                .env("MTUI_STUB_RPM_EXIT", rpm_exit.to_string());
            let out = sh_output(&mut cmd);
            let ran = |name: &str| -> Vec<String> {
                fs::read_to_string(stubs.dir.path().join(format!("{name}.ran")))
                    .unwrap_or_default()
                    .lines()
                    .map(ToOwned::to_owned)
                    .collect()
            };
            (
                out.status.code().expect("exit status"),
                ran("rpm"),
                ran("zypper"),
            )
        }

        #[test]
        fn the_downgrade_runs_only_when_rpm_finds_the_whole_set() {
            let (code, rpm, zypper) = run_downgrade(1);
            assert_eq!(rpm, ["-q pkg-a pkg-c"], "one rpm call over both names");
            assert!(zypper.is_empty(), "{zypper:?}");
            assert_eq!(code, 1);

            let (code, rpm, zypper) = run_downgrade(0);
            assert_eq!(rpm, ["-q pkg-a pkg-c"]);
            assert_eq!(zypper, ["-n in -C --oldpackage -y pkg-a=1.0-1 pkg-c=3.0-1"]);
            assert_eq!(code, 0);
        }

        #[test]
        fn a_failed_sentinel_append_exits_97() {
            // The stub has no `set -e`; a failed `>> probe.ran` must not look
            // like a healthy probe.
            for (name, cmds) in downgraders() {
                let stubs = Stubs::new();
                fs::create_dir(stubs.dir.path().join("probe.ran"))
                    .expect("pre-create probe.ran as a directory so the append fails");
                let ran = run_script(&cmds, &stubs, Knobs::default());
                assert_eq!(
                    ran.code, 97,
                    "{name}: a failed sentinel append must exit 97, not look healthy: \
                     stdout: {}\nstderr: {}",
                    ran.stdout, ran.stderr,
                );
                // `probe.ran` is a directory here, so `probe_invocations()`
                // swallows EISDIR and stays empty even with the stub removed;
                // the marker naming the stub's 97 is the liveness signal.
                assert_eq!(
                    ran.marker(),
                    Some(format!("{PROBE_MARKER}: zypper -n se exited 97").as_str()),
                    "{name}: the marker must start a line and name the probe and its \
                     status: {}",
                    ran.stdout
                );
            }
        }
    }
}
