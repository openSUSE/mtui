//! This process's instance identity: a short random id and its start time.
//!
//! Anything a process hands out that a client may present again after a
//! restart (an MCP job id, a session handle) carries the id, so a value from an
//! earlier process is recognised as such instead of being read as this
//! process's own.

use std::sync::LazyLock;
use std::time::SystemTime;

use chrono::{DateTime, Utc};

/// The length of an [`Instance`] id.
pub const INSTANCE_ID_LEN: usize = 6;

/// Lower-case RFC 4648 base32: URL-safe and free of the `-`, `_` and `.` that
/// separate an id from what it is embedded in. 32 symbols, so `byte % 32` is
/// uniform.
const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";

static CURRENT: LazyLock<Instance> = LazyLock::new(Instance::mint);

/// One process lifetime's identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Instance {
    id: String,
    started: SystemTime,
}

impl Instance {
    /// This process's instance, minted on first use.
    ///
    /// Entrypoints touch it at startup so [`started_utc`](Self::started_utc) is the
    /// process start, not the first call that asked.
    #[must_use]
    pub fn current() -> &'static Self {
        &CURRENT
    }

    /// A fresh instance with a random id, started now. Production uses
    /// [`current`](Self::current); this is the seam for a second "process".
    #[must_use]
    pub fn mint() -> Self {
        let bytes: [u8; INSTANCE_ID_LEN] = rand::random();
        let id = bytes
            .iter()
            .map(|b| char::from(ALPHABET[usize::from(*b) % ALPHABET.len()]))
            .collect();
        Self {
            id,
            started: SystemTime::now(),
        }
    }

    /// The short random id, [`INSTANCE_ID_LEN`] characters of `[a-z2-7]`.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// When this instance was minted, as RFC 3339 UTC to the second, e.g.
    /// `2026-12-09T13:19:02Z`.
    #[must_use]
    pub fn started_utc(&self) -> String {
        DateTime::<Utc>::from(self.started)
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string()
    }

    /// Whether `s` has the shape of an instance id (not whether one ran).
    #[must_use]
    pub fn is_id(s: &str) -> bool {
        s.len() == INSTANCE_ID_LEN && s.bytes().all(|b| ALPHABET.contains(&b))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minted_ids_have_the_documented_shape() {
        for _ in 0..64 {
            let instance = Instance::mint();
            assert!(Instance::is_id(instance.id()), "{instance:?}");
        }
    }

    #[test]
    fn is_id_rejects_other_shapes() {
        for bad in [
            "", "abc", "abcdefg", "ABCDEF", "abc-ef", "abc.ef", "abc1ef", "abc_ef",
        ] {
            assert!(!Instance::is_id(bad), "{bad:?}");
        }
        assert!(Instance::is_id("k7f2ab"));
    }

    #[test]
    fn current_is_stable_and_two_mints_differ() {
        assert_eq!(Instance::current().id(), Instance::current().id());
        // 2^-30 per pair: a collision here is not a flake worth a retry.
        assert_ne!(Instance::mint().id(), Instance::mint().id());
    }

    #[test]
    fn started_utc_is_rfc3339_to_the_second() {
        let instance = Instance {
            id: "k7f2ab".to_owned(),
            started: SystemTime::UNIX_EPOCH + std::time::Duration::from_millis(1_765_286_342_900),
        };
        assert_eq!(instance.started_utc(), "2025-12-09T13:19:02Z");
    }
}
