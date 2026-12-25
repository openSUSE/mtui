//! Install command templates (role `installer`).
//!
//! Interpolates `$packages` (the space-joined package list). The `slmicro`
//! entry is transactional and carries a `reboot`.

use crate::update_workflow::actions::ActionCommands;
use crate::update_workflow::{Family, family};

/// zypper install.
fn zypper() -> ActionCommands {
    ActionCommands::command_only("LC_ALL=C zypper -n in -y -l $packages")
}

/// yum install.
fn yum() -> ActionCommands {
    ActionCommands::command_only("LC_ALL=C yum -y install $packages")
}

/// slmicro (transactional) install.
fn slmicro() -> ActionCommands {
    ActionCommands::with_reboot("LC_ALL=C transactional-update -n pkg install $packages")
}

/// The install command for `(release, transactional)`, or `None` for an
/// unknown key; the provider maps `None` to a "missing installer" error.
#[must_use]
pub(crate) fn installer(release: &str, transactional: bool) -> Option<ActionCommands> {
    family(release, transactional).map(|f| match f {
        Family::Zypper => zypper(),
        Family::Yum => yum(),
        Family::Transactional => slmicro(),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn pkgs(v: &str) -> HashMap<&str, &str> {
        [("packages", v)].into_iter().collect()
    }

    #[test]
    fn zypper_keys_resolve_and_render() {
        for rel in ["11", "12", "15", "16"] {
            let cmds = installer(rel, false).expect("zypper installer");
            assert_eq!(
                cmds.render_command(&pkgs("pkg-a pkg-b")).unwrap(),
                "LC_ALL=C zypper -n in -y -l pkg-a pkg-b"
            );
            assert!(cmds.reboot.is_none());
        }
    }

    #[test]
    fn yum_key_resolves() {
        let cmds = installer("YUM", false).expect("yum installer");
        assert_eq!(
            cmds.render_command(&pkgs("p")).unwrap(),
            "LC_ALL=C yum -y install p"
        );
    }

    #[test]
    fn slmicro_is_transactional_with_reboot() {
        let cmds = installer("slmicro", true).expect("slmicro installer");
        assert_eq!(
            cmds.render_command(&pkgs("p")).unwrap(),
            "LC_ALL=C transactional-update -n pkg install p"
        );
        assert_eq!(
            cmds.render_reboot().unwrap(),
            Some("systemctl reboot".into())
        );
    }

    #[test]
    fn unknown_key_is_none() {
        assert!(installer("99", false).is_none());
        assert!(installer("15", true).is_none());
        assert!(installer("slmicro", false).is_none());
    }
}
