//! Dry-run templates for the removal guard (`mtui_hosts::target::removal`).
//!
//! Each resolves the same transaction as its action's command with
//! `zypper -x … --dry-run`, whose `<to-remove>` list the guard reads, and
//! interpolates `$packages` (for `downgrade`, the `name=version` specs).
//! `LC_ALL=C` because zypper translates the "Problem:" the guard looks for.
//!
//! On a transactional host (SL Micro, transactional SLES 16) each runs on the
//! booted root with `--no-refresh` as captured there, since the root is
//! read-only and the transaction resolves in a new snapshot:
//!
//! - `install` and `uninstall` (`transactional-update -n pkg install|remove`)
//!   branch off the booted snapshot, so they are judged only while it is the
//!   btrfs default one ([`DryRun::on_default_snapshot`]);
//! - `prepare` and `downgrade` (`transactional-update --continue … pkg in`)
//!   build on the default snapshot, which their repository refresh has just
//!   made in its own snapshot, so they are judged only while the default one
//!   holds the booted one's packages ([`DryRun::on_chain_base`]).
//!
//! A real transaction on SL Micro 6.1 and SLES 16.1 changed exactly the
//! packages its dry run listed (`tests/fixtures/zypper_dry_run/PROVENANCE.md`
//! in `mtui-hosts`). `update`'s patch has none.
//!
//! `YUM` has none: `yum`/`dnf` report a transaction only as a human-readable
//! table, and no capture of it exists to pin a parser to; the captures it needs
//! are listed in `tests/fixtures/zypper_dry_run/PROVENANCE.md` (in
//! `mtui-hosts`). Neither is SLE 11: its zypper 1.6 predates the releases whose
//! XML summary the guard's parser is pinned against.

use mtui_hosts::target::removal::DryRun;

use crate::update_workflow::{Family, Role, family};

/// The commands every template starts with; see [`is_dry_run`].
const DRY_RUN_IN: &str = "LC_ALL=C zypper -x -n in --dry-run";
const DRY_RUN_RM: &str = "LC_ALL=C zypper -x -n rm --dry-run";
const DRY_RUN_RM_NO_REFRESH: &str = "LC_ALL=C zypper -x -n --no-refresh rm --dry-run";
const DRY_RUN_IN_NO_REFRESH: &str = "LC_ALL=C zypper -x -n --no-refresh in --dry-run";

fn without_locale(command: &str) -> &str {
    command.strip_prefix("LC_ALL=C ").unwrap_or(command)
}

/// Whether `command` is one of the removal guard's dry runs, which commit
/// nothing and so stay out of the exported install logs. A `run` command counts
/// only without the `LC_ALL=C`: `run` quotes that word, so the host takes it for
/// a command and runs no zypper.
#[must_use]
pub fn is_dry_run(command: &str) -> bool {
    let command = without_locale(command);
    [
        DRY_RUN_IN,
        DRY_RUN_RM,
        DRY_RUN_RM_NO_REFRESH,
        DRY_RUN_IN_NO_REFRESH,
    ]
    .iter()
    .any(|prefix| {
        command
            .strip_prefix(without_locale(prefix))
            .is_some_and(|rest| rest.starts_with(' '))
    })
}

/// The dry run of `role`'s command for `(release, transactional)`, or `None`
/// where the guard does not apply (`update`, `YUM`, SLE 11, an unknown key).
///
/// `force` mirrors `prepare --force`'s `--force-resolution`. `downgrade`'s dry
/// run never carries it: its only forced form, under `--allow-removal`, runs none.
#[must_use]
pub(crate) fn dry_run(
    role: Role,
    release: &str,
    transactional: bool,
    force: bool,
) -> Option<DryRun> {
    let force = if force { " --force-resolution" } else { "" };
    match family(release, transactional)? {
        Family::Transactional => match role {
            // The one guarded role whose dry run no repository refresh precedes.
            Role::Install => Some(
                DryRun::on_default_snapshot(format!("{DRY_RUN_IN_NO_REFRESH} -y -l $packages"))
                    .against_cached_metadata(),
            ),
            Role::Uninstall => Some(DryRun::on_default_snapshot(format!(
                "{DRY_RUN_RM_NO_REFRESH} $packages"
            ))),
            Role::Prepare => Some(DryRun::on_chain_base(format!(
                "{DRY_RUN_IN_NO_REFRESH} -y -l{force} $packages"
            ))),
            Role::Downgrade => Some(
                DryRun::on_chain_base(format!("{DRY_RUN_IN_NO_REFRESH} --oldpackage -y $packages"))
                    .refusing_unrequested(),
            ),
            Role::Update => None,
        },
        Family::Zypper if release != "11" => {
            let command = match role {
                Role::Install => format!("{DRY_RUN_IN} -y -l $packages"),
                Role::Uninstall => format!("{DRY_RUN_RM} $packages"),
                Role::Prepare => format!("{DRY_RUN_IN} -y -l{force} $packages"),
                Role::Downgrade => {
                    return Some(
                        DryRun::new(format!("{DRY_RUN_IN} -C --oldpackage -y $packages"))
                            .refusing_unrequested(),
                    );
                }
                Role::Update => return None,
            };
            Some(DryRun::new(command))
        }
        Family::Zypper | Family::Yum => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(role: Role, release: &str, transactional: bool, force: bool) -> Option<String> {
        dry_run(role, release, transactional, force).map(|d| d.command().to_owned())
    }

    #[test]
    fn every_zypper_key_resolves_its_commands_transaction() {
        for release in ["12", "15", "16"] {
            assert_eq!(
                dry_run(Role::Uninstall, release, false, false),
                Some(DryRun::new("LC_ALL=C zypper -x -n rm --dry-run $packages"))
            );
            assert_eq!(
                dry_run(Role::Install, release, false, false),
                Some(DryRun::new(
                    "LC_ALL=C zypper -x -n in --dry-run -y -l $packages"
                ))
            );
        }
        assert_eq!(
            command(Role::Prepare, "15", false, true).as_deref(),
            Some("LC_ALL=C zypper -x -n in --dry-run -y -l --force-resolution $packages")
        );
        assert_eq!(
            command(Role::Prepare, "15", false, false).as_deref(),
            Some("LC_ALL=C zypper -x -n in --dry-run -y -l $packages")
        );
        for force in [false, true] {
            assert_eq!(
                dry_run(Role::Downgrade, "15", false, force),
                Some(
                    DryRun::new("LC_ALL=C zypper -x -n in --dry-run -C --oldpackage -y $packages")
                        .refusing_unrequested()
                )
            );
        }
    }

    #[test]
    fn a_transactional_branch_off_the_booted_snapshot_is_judged_only_on_the_default_one() {
        for release in ["slmicro", "16"] {
            assert_eq!(
                dry_run(Role::Uninstall, release, true, false),
                Some(DryRun::on_default_snapshot(
                    "LC_ALL=C zypper -x -n --no-refresh rm --dry-run $packages"
                ))
            );
            assert_eq!(
                dry_run(Role::Install, release, true, false),
                Some(
                    DryRun::on_default_snapshot(
                        "LC_ALL=C zypper -x -n --no-refresh in --dry-run -y -l $packages"
                    )
                    .against_cached_metadata()
                )
            );
        }
    }

    #[test]
    fn a_transactional_chain_is_judged_only_on_a_default_holding_the_booted_packages() {
        for release in ["slmicro", "16"] {
            assert_eq!(
                dry_run(Role::Prepare, release, true, false),
                Some(DryRun::on_chain_base(
                    "LC_ALL=C zypper -x -n --no-refresh in --dry-run -y -l $packages"
                ))
            );
            assert_eq!(
                dry_run(Role::Prepare, release, true, true),
                Some(DryRun::on_chain_base(
                    "LC_ALL=C zypper -x -n --no-refresh in --dry-run -y -l --force-resolution $packages"
                ))
            );
            for force in [false, true] {
                assert_eq!(
                    dry_run(Role::Downgrade, release, true, force),
                    Some(
                        DryRun::on_chain_base(
                            "LC_ALL=C zypper -x -n --no-refresh in --dry-run --oldpackage -y $packages"
                        )
                        .refusing_unrequested()
                    )
                );
            }
        }
    }

    #[test]
    fn every_template_is_recognised_as_a_dry_run() {
        let mut templates = Vec::new();
        for role in [
            Role::Install,
            Role::Uninstall,
            Role::Prepare,
            Role::Downgrade,
        ] {
            for force in [false, true] {
                templates.push(command(role, "15", false, force).unwrap());
                templates.push(command(role, "slmicro", true, force).unwrap());
            }
        }
        for template in templates {
            assert!(
                is_dry_run(&template.replace("$packages", "libfoo")),
                "{template}"
            );
        }
        for command in [
            "LC_ALL=C zypper -n in -y -l libfoo",
            "LC_ALL=C zypper -n rm libfoo",
            "LC_ALL=C zypper -x -n in --dry-runs libfoo",
            "LC_ALL=C zypper -x -n --no-refresh rm --dry-runs libfoo",
            "LC_ALL=C zypper -x -n --no-refresh in --dry-runs libfoo",
            "LC_ALL=C transactional-update -n pkg install libfoo",
        ] {
            assert!(!is_dry_run(command), "{command}");
        }
    }

    #[test]
    fn yum_sle11_update_and_unknown_keys_have_none() {
        assert_eq!(dry_run(Role::Uninstall, "YUM", false, false), None);
        assert_eq!(dry_run(Role::Uninstall, "11", false, false), None);
        assert_eq!(dry_run(Role::Update, "15", false, false), None);
        assert_eq!(dry_run(Role::Install, "15", true, false), None);
        assert_eq!(dry_run(Role::Update, "slmicro", true, false), None);
        assert_eq!(dry_run(Role::Update, "16", true, false), None);
        assert_eq!(dry_run(Role::Install, "99", false, false), None);
    }
}
