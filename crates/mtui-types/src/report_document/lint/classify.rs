//! The classes of quoted commands the host rules need.

/// What a quoted command does to the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Class {
    Rollback,
    Update,
    Cleanup,
    Health,
}

/// The simple commands of `line`: split on `;`, `&&`, `||` and `|`, each as
/// words, with `sudo`, `env` and leading assignments dropped.
pub(super) fn simple_commands(line: &str) -> Vec<Vec<String>> {
    line.split([';', '|', '&'])
        .map(|part| {
            let words = shlex::split(part)
                .unwrap_or_else(|| part.split_whitespace().map(str::to_owned).collect());
            words
                .into_iter()
                .skip_while(|w| w == "sudo" || w == "env" || is_assignment(w))
                .collect::<Vec<String>>()
        })
        .filter(|words| !words.is_empty())
        .collect()
}

pub(super) fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

pub(super) fn basename(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// The verb of a zypper-like command: its first word that is no option.
pub(super) fn verb(args: &[String]) -> &str {
    args.iter()
        .map(String::as_str)
        .find(|a| !a.starts_with('-'))
        .unwrap_or("")
}

pub(super) fn patch_type(args: &[String]) -> bool {
    args.windows(2)
        .any(|w| (w[0] == "-t" || w[0] == "--type") && w[1] == "patch")
        || args.iter().any(|a| a == "-tpatch" || a == "--type=patch")
}

/// What one simple command does, if it is one of the classes the rules need.
pub(super) fn classify_simple(words: &[String]) -> Option<Class> {
    let name = basename(&words[0]);
    let args = &words[1..];
    if args.iter().any(|a| a == "--oldpackage") {
        return Some(Class::Rollback);
    }
    let has = |word: &str| args.iter().any(|a| a == word);
    let dry = has("--dry-run") || has("-D");
    match name {
        "zypper" => match verb(args) {
            "patch" | "up" | "update" | "dup" | "dist-upgrade" => Some(Class::Update),
            "in" | "install" if patch_type(args) => Some(Class::Update),
            "rm" | "remove" | "rr" | "removerepo" if !dry => Some(Class::Cleanup),
            "ve" | "verify" => Some(Class::Health),
            _ => None,
        },
        "rpm" => {
            if args.iter().any(|a| a == "--erase" || short_flag(a, 'e')) {
                Some(Class::Cleanup)
            } else if args.iter().any(|a| a == "--verify" || short_flag(a, 'V')) {
                Some(Class::Health)
            } else {
                None
            }
        }
        "transactional-update" => {
            if has("rollback") {
                Some(Class::Rollback)
            } else if has("patch") || has("up") || has("dup") || patch_type(args) {
                Some(Class::Update)
            } else if args
                .windows(2)
                .any(|w| w[0] == "pkg" && (w[1] == "rm" || w[1] == "remove"))
            {
                Some(Class::Cleanup)
            } else {
                None
            }
        }
        "snapper" if has("rollback") => Some(Class::Rollback),
        "yum" | "dnf" => match verb(args) {
            "downgrade" => Some(Class::Rollback),
            "update" | "upgrade" => Some(Class::Update),
            "remove" | "erase" => Some(Class::Cleanup),
            _ => None,
        },
        "systemctl"
            if has("--failed") || has("--state=failed") || verb(args) == "is-system-running" =>
        {
            Some(Class::Health)
        }
        _ => {
            let script = match name {
                "sh" | "bash" => args
                    .iter()
                    .find(|a| !a.starts_with('-'))
                    .map(String::as_str),
                _ => Some(words[0].as_str()),
            };
            script
                .map(|s| basename(s).to_ascii_lowercase())
                .filter(|s| s.contains("health") || s.contains("baseline"))
                .map(|_| Class::Health)
        }
    }
}

/// Whether `arg` is a short-option cluster holding `flag`, such as `-evh`.
pub(super) fn short_flag(arg: &str, flag: char) -> bool {
    arg.strip_prefix('-')
        .is_some_and(|f| !f.starts_with('-') && f.contains(flag))
}

/// The class of a quoted command, the strongest of its simple commands:
/// rollback, then update, cleanup, health check.
pub(super) fn classify(lines: &[&str]) -> Option<Class> {
    let mut found: Vec<Class> = lines
        .iter()
        .flat_map(|l| simple_commands(l))
        .filter_map(|w| classify_simple(&w))
        .collect();
    found.sort_by_key(|c| *c as u8);
    found.first().copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_are_classed_by_what_they_do_to_the_host() {
        for (cmd, want) in [
            (
                "rpm -q a &>/dev/null  && zypper -n in -C --force-resolution --oldpackage -y a=1",
                Some(Class::Rollback),
            ),
            ("transactional-update -n rollback", Some(Class::Rollback)),
            ("snapper rollback 42", Some(Class::Rollback)),
            (
                "zypper -n in -l -y -t patch SUSE-2026-1",
                Some(Class::Update),
            ),
            ("zypper -n patch", Some(Class::Update)),
            ("zypper -n rm a b", Some(Class::Cleanup)),
            ("sudo zypper -n rr repo", Some(Class::Cleanup)),
            ("rpm -evh a", Some(Class::Cleanup)),
            ("transactional-update -n pkg rm a", Some(Class::Cleanup)),
            ("zypper -x -n rm --dry-run a", None),
            ("zypper -n ve", Some(Class::Health)),
            ("rpm -Va", Some(Class::Health)),
            ("systemctl --failed", Some(Class::Health)),
            ("sh /tmp/host_baseline_check.sh", Some(Class::Health)),
            ("/tmp/healthcheck", Some(Class::Health)),
            ("rpm -q a", None),
            ("uname -r", None),
            ("zypper -n se a", None),
        ] {
            assert_eq!(classify(&[cmd]), want, "{cmd}");
        }
        // The strongest class of a multi-command script wins.
        assert_eq!(
            classify(&["zypper -n rr r", "zypper -n in -l -y -t patch P"]),
            Some(Class::Update)
        );
    }
}
