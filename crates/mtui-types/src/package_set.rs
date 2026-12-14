//! A host's installed package set, and what changed between two of them.

use std::collections::{BTreeMap, BTreeSet};

/// Lines a [`PackageDiff::render`] section lists before it summarises the rest.
pub const SECTION_CAP: usize = 100;

/// Installed packages keyed by `(name, arch)`, each with its sorted EVRs: a
/// multiversion package such as the kernel holds several under one key.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackageSet(BTreeMap<(String, String), BTreeSet<String>>);

impl PackageSet {
    /// Reads `name epoch:version-release arch` lines, leaving out blank lines
    /// and `gpg-pubkey` entries, which key imports add; a `0:` epoch is dropped.
    ///
    /// # Errors
    ///
    /// The first line that is not exactly three words.
    pub fn parse(listing: &str) -> Result<Self, String> {
        let mut set = BTreeMap::<_, BTreeSet<String>>::new();
        for line in listing.lines().filter(|l| !l.trim().is_empty()) {
            let mut words = line.split_whitespace();
            let (Some(name), Some(evr), Some(arch), None) =
                (words.next(), words.next(), words.next(), words.next())
            else {
                return Err(format!("unreadable line {line:?}"));
            };
            if name == "gpg-pubkey" {
                continue;
            }
            let evr = evr.strip_prefix("0:").unwrap_or(evr);
            set.entry((name.to_owned(), arch.to_owned()))
                .or_default()
                .insert(evr.to_owned());
        }
        Ok(Self(set))
    }

    /// Whether the set holds no package.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// What changed from `self` to `now`.
    #[must_use]
    pub fn diff(&self, now: &Self) -> PackageDiff {
        let mut diff = PackageDiff::default();
        for (key, evrs) in &self.0 {
            match now.0.get(key) {
                None => diff.removed.push(entry(key, &join(evrs))),
                Some(new) if new != evrs => diff
                    .changed
                    .push(entry(key, &format!("{} -> {}", join(evrs), join(new)))),
                Some(_) => {}
            }
        }
        for (key, evrs) in &now.0 {
            if !self.0.contains_key(key) {
                diff.added.push(entry(key, &join(evrs)));
            }
        }
        diff
    }
}

fn join(evrs: &BTreeSet<String>) -> String {
    evrs.iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ")
}

fn entry((name, arch): &(String, String), evrs: &str) -> String {
    format!("{name}.{arch} {evrs}")
}

/// The packages added, removed and changed between two [`PackageSet`]s, one
/// `name.arch evr` line each (`name.arch old -> new` when changed), sorted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackageDiff {
    /// Packages only the later set holds.
    pub added: Vec<String>,
    /// Packages only the earlier set holds.
    pub removed: Vec<String>,
    /// Packages both hold at different EVRs.
    pub changed: Vec<String>,
}

impl PackageDiff {
    /// Whether nothing changed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
    }

    /// The diff as text: a first line of counts (`no package changes` when
    /// empty), then `note` if given, then each non-empty section, capped at
    /// [`SECTION_CAP`] lines.
    #[must_use]
    pub fn render(&self, note: Option<&str>) -> String {
        let mut out = if self.is_empty() {
            "no package changes\n".to_owned()
        } else {
            format!(
                "added {}, removed {}, changed {}\n",
                self.added.len(),
                self.removed.len(),
                self.changed.len()
            )
        };
        if let Some(note) = note {
            out.push_str(note);
            out.push('\n');
        }
        for (title, lines) in [
            ("added", &self.added),
            ("removed", &self.removed),
            ("changed", &self.changed),
        ] {
            if lines.is_empty() {
                continue;
            }
            out.push_str(title);
            out.push_str(":\n");
            for line in lines.iter().take(SECTION_CAP) {
                out.push_str("  ");
                out.push_str(line);
                out.push('\n');
            }
            if lines.len() > SECTION_CAP {
                out.push_str(&format!("  ... and {} more\n", lines.len() - SECTION_CAP));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(listing: &str) -> PackageSet {
        PackageSet::parse(listing).unwrap()
    }

    #[test]
    fn a_package_gone_since_the_baseline_is_removed_not_added() {
        let diff = set("a 0:1-1 x86_64\nb 0:2-1 noarch\n").diff(&set("a 0:1-1 x86_64\n"));
        assert_eq!(diff.removed, ["b.noarch 2-1"]);
        assert!(diff.added.is_empty(), "{diff:?}");
        assert_eq!(
            diff.render(None),
            "added 0, removed 1, changed 0\nremoved:\n  b.noarch 2-1\n"
        );
    }

    #[test]
    fn a_new_evr_is_a_change_from_old_to_new() {
        let diff = set("a 0:1-1 x86_64\n").diff(&set("a 1:1-2 x86_64\n"));
        assert_eq!(diff.changed, ["a.x86_64 1-1 -> 1:1-2"]);
        assert!(diff.added.is_empty() && diff.removed.is_empty(), "{diff:?}");
    }

    #[test]
    fn one_name_on_two_arches_is_two_packages() {
        let diff = set("a 0:1-1 x86_64\n").diff(&set("a 0:1-1 x86_64\na 0:1-1 i586\n"));
        assert_eq!(diff.added, ["a.i586 1-1"]);
        assert!(diff.changed.is_empty(), "{diff:?}");
    }

    #[test]
    fn a_second_kernel_changes_the_key_not_replaces_it() {
        let diff = set("kernel-default 0:6.4-1 x86_64\n").diff(&set(
            "kernel-default 0:6.4-1 x86_64\nkernel-default 0:6.4-2 x86_64\n",
        ));
        assert_eq!(
            diff.changed,
            ["kernel-default.x86_64 6.4-1 -> 6.4-1, 6.4-2"]
        );
    }

    #[test]
    fn gpg_pubkey_entries_are_left_out() {
        let diff = set("a 0:1-1 x86_64\n").diff(&set(
            "a 0:1-1 x86_64\ngpg-pubkey 0:39db7c82-5f68629b (none)\n",
        ));
        assert!(diff.is_empty(), "{diff:?}");
        assert_eq!(diff.render(None), "no package changes\n");
    }

    #[test]
    fn a_line_that_is_not_three_words_is_refused() {
        assert!(PackageSet::parse("a 0:1-1\n").is_err());
        assert!(PackageSet::parse("a 0:1-1 x86_64 extra\n").is_err());
    }

    #[test]
    fn a_long_section_is_capped_with_an_exact_count() {
        let now: String = (0..500)
            .map(|i| format!("p{i:03} 0:1-1 noarch\n"))
            .collect();
        let diff = PackageSet::default().diff(&set(&now));
        let text = diff.render(Some("note"));
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "added 500, removed 0, changed 0");
        assert_eq!(lines[1], "note");
        assert_eq!(lines[2], "added:");
        assert_eq!(lines[3], "  p000.noarch 1-1");
        assert_eq!(lines[102], "  p099.noarch 1-1");
        assert_eq!(lines[103], "  ... and 400 more");
        assert_eq!(lines.len(), 104);
    }
}
