//! RPM version comparison.
//!
//! The canonical comparison is the C `rpm` library's
//! `rpm.labelCompare(("1", ver, rel), …)`. To keep the single-static-binary /
//! no-runtime-deps contract this uses the pure-Rust [`sandogasa_rpmvercmp`]
//! crate, verified against golden `rpmvercmp` vectors (`tests/rpmver.rs`).
//!
//! ## Parsing rules
//! - An empty string is rejected with [`RpmVersionParseError::Empty`];
//!   construction is fallible rather than panicking.
//! - The seven SLE-12-era architecture suffixes (`.noarch`, `.x86_64`, …) are
//!   stripped wherever they appear, because refhost queriers occasionally append
//!   the arch to the version.
//! - The string is split into `(ver, rel)` on the **last** `-`; the release field
//!   never contains a dash, but the version field can (e.g. Debian-style
//!   `upstream-debrev`). With no dash, `rel` defaults to `"0"`.
//!
//! ## Comparison
//! Two versions are compared by `ver` first, then `rel`, each via `rpmvercmp`.
//! The epoch is fixed to `"1"` on both sides, exactly reproducing
//! `labelCompare(("1", ver, rel), ("1", ver, rel))`.

use std::cmp::Ordering;

use sandogasa_rpmvercmp::rpmvercmp;

use crate::error::RpmVersionParseError;
use crate::sanitize::{MESSAGE_LIMIT, one_line};

/// Architecture suffixes that may be appended to a version on SLE 12; each is
/// stripped (with its leading `.`) wherever it occurs in the raw string.
const ARCH_SUFFIXES: [&str; 7] = [
    "noarch", "x86_64", "s390x", "ppc64le", "aarch64", "ia64", "ppc64",
];

/// Holds an RPM version-release string for version arithmetic.
///
/// Construct via [`RPMVersion::parse`]. Ordering follows the RPM `rpmvercmp`
/// algorithm (version compared first, then release).
#[derive(Debug, Clone)]
pub struct RPMVersion {
    /// The version component (everything before the last `-`).
    ver: String,
    /// The release component (after the last `-`, or `"0"` when absent).
    rel: String,
}

impl RPMVersion {
    /// Parses an RPM `version[-release]` string, stripping architecture
    /// suffixes and splitting on the last `-`.
    ///
    /// # Errors
    /// Returns [`RpmVersionParseError::Empty`] when `ver` is empty.
    pub fn parse(ver: &str) -> Result<Self, RpmVersionParseError> {
        if ver.is_empty() {
            return Err(RpmVersionParseError::Empty);
        }

        let mut ver = ver.to_owned();
        for suffix in ARCH_SUFFIXES {
            ver = ver.replace(&format!(".{suffix}"), "");
        }

        let (ver, rel) = match ver.rsplit_once('-') {
            Some((v, r)) => (v.to_owned(), r.to_owned()),
            None => (ver, "0".to_owned()),
        };

        Ok(Self { ver, rel })
    }

    /// The version component.
    #[must_use]
    pub fn version(&self) -> &str {
        &self.ver
    }

    /// The release component (`"0"` when the source had no release).
    #[must_use]
    pub fn release(&self) -> &str {
        &self.rel
    }

    /// The version as one clean line of at most [`MESSAGE_LIMIT`] characters,
    /// then [`TRUNCATION_MARK`](crate::sanitize::TRUNCATION_MARK) when cut,
    /// for display, or `(unprintable)` when its version part is empty or
    /// nothing is left: different versions can read the same, so compare the
    /// values.
    #[must_use]
    pub fn shown(&self) -> String {
        match one_line(&self.to_string(), Some(MESSAGE_LIMIT)) {
            line if line.is_empty() || self.ver.is_empty() => "(unprintable)".to_owned(),
            line => line,
        }
    }

    /// Whether [`shown`](Self::shown) is the version as read: not when its
    /// version part is empty, with a control, invisible format or
    /// line-breaking character, or when longer than [`MESSAGE_LIMIT`]
    /// characters, even if it ends in
    /// [`TRUNCATION_MARK`](crate::sanitize::TRUNCATION_MARK).
    #[must_use]
    pub fn prints_as_read(&self) -> bool {
        let read = self.to_string();
        read.chars().count() <= MESSAGE_LIMIT && self.shown() == read
    }
}

impl std::fmt::Display for RPMVersion {
    /// Renders `ver`, appending `-rel` unless it is the sentinel `"0"`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.ver)?;
        if self.rel != "0" {
            write!(f, "-{}", self.rel)?;
        }
        Ok(())
    }
}

impl Ord for RPMVersion {
    /// Compares by `rpmvercmp(ver)`, falling back to `rpmvercmp(rel)` on a tie,
    /// as `labelCompare` would with a fixed, equal epoch.
    fn cmp(&self, other: &Self) -> Ordering {
        match rpmvercmp(&self.ver, &other.ver) {
            Ordering::Equal => rpmvercmp(&self.rel, &other.rel),
            non_eq => non_eq,
        }
    }
}

impl PartialOrd for RPMVersion {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for RPMVersion {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for RPMVersion {}

impl std::hash::Hash for RPMVersion {
    /// Hashes by `(ver, rel)`.
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.ver.hash(state);
        self.rel.hash(state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_string_is_rejected() {
        assert_eq!(RPMVersion::parse(""), Err(RpmVersionParseError::Empty));
    }

    #[test]
    fn no_dash_defaults_release_to_zero() {
        let v = RPMVersion::parse("2.3").unwrap();
        assert_eq!(v.version(), "2.3");
        assert_eq!(v.release(), "0");
    }

    #[test]
    fn splits_version_and_release_on_dash() {
        let v = RPMVersion::parse("1.2.3-7.3").unwrap();
        assert_eq!(v.version(), "1.2.3");
        assert_eq!(v.release(), "7.3");
    }

    #[test]
    fn splits_on_last_dash_when_version_contains_dashes() {
        let v = RPMVersion::parse("1.2-3-4").unwrap();
        assert_eq!(v.version(), "1.2-3");
        assert_eq!(v.release(), "4");
    }

    #[test]
    fn strips_arch_suffix() {
        let v = RPMVersion::parse("1.2.3.x86_64-7.1").unwrap();
        assert_eq!(v.version(), "1.2.3");
        assert_eq!(v.release(), "7.1");
    }

    #[test]
    fn strips_noarch_suffix() {
        let v = RPMVersion::parse("4.5.noarch").unwrap();
        assert_eq!(v.version(), "4.5");
        assert_eq!(v.release(), "0");
    }

    #[test]
    fn display_omits_zero_release() {
        assert_eq!(RPMVersion::parse("2.3").unwrap().to_string(), "2.3");
    }

    #[test]
    fn display_includes_nonzero_release() {
        assert_eq!(
            RPMVersion::parse("1.2.3-7.3").unwrap().to_string(),
            "1.2.3-7.3"
        );
    }

    #[test]
    fn display_round_trips_version_with_dash() {
        assert_eq!(RPMVersion::parse("1.2-3-4").unwrap().to_string(), "1.2-3-4");
    }

    #[test]
    fn ordering_compares_version_then_release() {
        let lo = RPMVersion::parse("1.2.0-7.20").unwrap();
        let hi = RPMVersion::parse("1.2.0-7.30").unwrap();
        assert!(lo < hi);
        assert!(hi > lo);
    }

    #[test]
    fn equal_versions_hash_equal() {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let a = RPMVersion::parse("1.2.0-8.1").unwrap();
        let b = RPMVersion::parse("1.2.0-8.1").unwrap();
        assert_eq!(a, b);

        let mut ha = DefaultHasher::new();
        let mut hb = DefaultHasher::new();
        a.hash(&mut ha);
        b.hash(&mut hb);
        assert_eq!(ha.finish(), hb.finish());
    }

    #[test]
    fn a_hostile_version_is_shown_as_one_clean_bounded_line() {
        use crate::fixtures::{hostile_inline, hostile_inline_shown};
        let v = RPMVersion::parse(&hostile_inline(300)).unwrap();
        assert_eq!(v.shown(), hostile_inline_shown(300));
        assert_eq!(v.to_string(), hostile_inline(300));
        assert!(!v.prints_as_read());
        for hidden in ["1.0\u{1b}[2J-1", "1.0-1\u{202e}", "1.0\u{9b}31m-1"] {
            let v = RPMVersion::parse(hidden).unwrap();
            assert_eq!((v.shown().as_str(), v.prints_as_read()), ("1.0-1", false));
        }
        let v = RPMVersion::parse("\u{202e}").unwrap();
        assert_eq!(
            (v.shown().as_str(), v.prints_as_read()),
            ("(unprintable)", false)
        );
    }

    #[test]
    fn a_version_that_ends_in_the_truncation_mark_is_not_read_as_printed() {
        let read = format!("{}{}", "9".repeat(300), crate::sanitize::TRUNCATION_MARK);
        let v = RPMVersion::parse(&read).unwrap();
        assert_eq!((v.shown(), v.prints_as_read()), (read, false));
    }

    #[test]
    fn a_line_break_or_a_character_past_the_limit_does_not_print_as_read() {
        for (read, shown) in [("1.0\u{2028}-1", "1.0 -1"), ("1.0\n-1", "1.0 -1")] {
            let v = RPMVersion::parse(read).unwrap();
            assert_eq!((v.shown().as_str(), v.prints_as_read()), (shown, false));
        }
        let v = RPMVersion::parse(&"\u{e9}".repeat(301)).unwrap();
        assert_eq!(
            (v.shown(), v.prints_as_read()),
            (
                format!(
                    "{}{}",
                    "\u{e9}".repeat(300),
                    crate::sanitize::TRUNCATION_MARK
                ),
                false
            )
        );
    }

    #[test]
    fn a_version_with_an_empty_version_part_does_not_print_as_read() {
        for (read, display) in [
            ("-0", ""),
            (".x86_64", ""),
            ("-1", "-1"),
            ("-", "-"),
            (".x86_64-1", "-1"),
        ] {
            let v = RPMVersion::parse(read).unwrap();
            assert_eq!(
                (
                    v.to_string().as_str(),
                    v.shown().as_str(),
                    v.prints_as_read()
                ),
                (display, "(unprintable)", false),
                "{read:?}"
            );
        }
    }

    #[test]
    fn an_ordinary_version_is_shown_as_read() {
        let longest = "9".repeat(300);
        let longest_multibyte = "\u{e9}".repeat(300);
        for plain in [
            "1.2~rc1^git+5_a-150600.4.9.1",
            "2:1.0-1",
            longest.as_str(),
            longest_multibyte.as_str(),
        ] {
            let v = RPMVersion::parse(plain).unwrap();
            assert_eq!((v.shown().as_str(), v.prints_as_read()), (plain, true));
        }
    }
}
