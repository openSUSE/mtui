//! Dry-run templates for the removal guard (`mtui_hosts::target::removal`).
//!
//! Each resolves the same transaction as its action's command with
//! `zypper -x … --dry-run`, whose `<to-remove>` list the guard reads, and
//! interpolates `$packages` (for `downgrade`, the `name=version` specs).
//!
//! On a transactional host (SL Micro, transactional SLES 16) only `uninstall`
//! has one, run on the booted root with `--no-refresh` as captured there, and
//! judged only on the btrfs default snapshot
//! ([`DryRun::on_default_snapshot`]): its `transactional-update pkg remove`
//! takes no `--continue`, and the captured booted-root removal dry runs read
//! the installed packages and no repository.
//! `install` also resolves against repositories and keys the snapshot may not
//! share, and `prepare`/`downgrade` run with `--continue` on the latest
//! snapshot, so they have none.
//!
//! `YUM` has none: `yum`/`dnf` report a transaction only as a human-readable
//! table, and no capture of it exists to pin a parser to; the captures it needs
//! are listed in `tests/fixtures/zypper_dry_run/PROVENANCE.md` (in
//! `mtui-hosts`). Neither is SLE 11: its zypper 1.6 predates the releases whose
//! XML summary the guard's parser is pinned against.

use mtui_hosts::target::removal::DryRun;

use crate::update_workflow::{Family, Role, family};

/// The commands every template starts with; see [`is_dry_run`].
const DRY_RUN_IN: &str = "zypper -x -n in --dry-run";
const DRY_RUN_RM: &str = "zypper -x -n rm --dry-run";
const DRY_RUN_RM_NO_REFRESH: &str = "zypper -x -n --no-refresh rm --dry-run";

/// Whether `command` is one of the removal guard's dry runs, which commit
/// nothing and so stay out of the exported install logs.
#[must_use]
pub fn is_dry_run(command: &str) -> bool {
    [DRY_RUN_IN, DRY_RUN_RM, DRY_RUN_RM_NO_REFRESH]
        .iter()
        .any(|prefix| {
            command
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with(' '))
        })
}

/// The dry run of `role`'s command for `(release, transactional)`, or `None`
/// where the guard does not apply (`update`, `YUM`, SLE 11, any role but
/// `uninstall` on a transactional host, an unknown key).
///
/// `force` mirrors `prepare --force`'s `--force-resolution`.
#[must_use]
pub(crate) fn dry_run(
    role: Role,
    release: &str,
    transactional: bool,
    force: bool,
) -> Option<DryRun> {
    match family(release, transactional)? {
        Family::Transactional => (role == Role::Uninstall)
            .then(|| DryRun::on_default_snapshot(format!("{DRY_RUN_RM_NO_REFRESH} $packages"))),
        Family::Zypper if release != "11" => {
            let command = match role {
                Role::Install => format!("{DRY_RUN_IN} -y -l $packages"),
                Role::Uninstall => format!("{DRY_RUN_RM} $packages"),
                Role::Prepare => {
                    let parameter = if force { " --force-resolution" } else { "" };
                    format!("{DRY_RUN_IN} -y -l{parameter} $packages")
                }
                Role::Downgrade => {
                    format!("{DRY_RUN_IN} -C --force-resolution --oldpackage -y $packages")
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
                Some(DryRun::new("zypper -x -n rm --dry-run $packages"))
            );
            assert_eq!(
                dry_run(Role::Install, release, false, false),
                Some(DryRun::new("zypper -x -n in --dry-run -y -l $packages"))
            );
        }
        assert_eq!(
            command(Role::Prepare, "15", false, true).as_deref(),
            Some("zypper -x -n in --dry-run -y -l --force-resolution $packages")
        );
        assert_eq!(
            command(Role::Prepare, "15", false, false).as_deref(),
            Some("zypper -x -n in --dry-run -y -l $packages")
        );
        assert!(
            command(Role::Downgrade, "15", false, false)
                .unwrap()
                .contains("-C --force-resolution --oldpackage")
        );
    }

    #[test]
    fn a_transactional_uninstall_is_judged_only_on_the_default_snapshot() {
        for release in ["slmicro", "16"] {
            assert_eq!(
                dry_run(Role::Uninstall, release, true, false),
                Some(DryRun::on_default_snapshot(
                    "zypper -x -n --no-refresh rm --dry-run $packages"
                ))
            );
        }
    }

    #[test]
    fn every_template_is_recognised_as_a_dry_run() {
        let mut templates = vec![
            dry_run(Role::Uninstall, "slmicro", true, false)
                .unwrap()
                .command()
                .to_owned(),
        ];
        for role in [
            Role::Install,
            Role::Uninstall,
            Role::Prepare,
            Role::Downgrade,
        ] {
            for force in [false, true] {
                templates.push(command(role, "15", false, force).unwrap());
            }
        }
        for template in templates {
            assert!(
                is_dry_run(&template.replace("$packages", "libfoo")),
                "{template}"
            );
        }
        for command in [
            "zypper -n in -y -l libfoo",
            "zypper -n rm libfoo",
            "zypper -x -n in --dry-runs libfoo",
            "zypper -x -n --no-refresh rm --dry-runs libfoo",
            "transactional-update -n pkg install libfoo",
        ] {
            assert!(!is_dry_run(command), "{command}");
        }
    }

    #[test]
    fn yum_sle11_update_unknown_keys_and_other_transactional_roles_have_none() {
        assert_eq!(dry_run(Role::Uninstall, "YUM", false, false), None);
        assert_eq!(dry_run(Role::Uninstall, "11", false, false), None);
        assert_eq!(dry_run(Role::Update, "15", false, false), None);
        assert_eq!(dry_run(Role::Install, "15", true, false), None);
        for role in [Role::Install, Role::Prepare, Role::Downgrade, Role::Update] {
            assert_eq!(dry_run(role, "slmicro", true, false), None);
            assert_eq!(dry_run(role, "16", true, false), None);
        }
        assert_eq!(dry_run(Role::Install, "99", false, false), None);
    }
}
