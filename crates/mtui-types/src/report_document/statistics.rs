//! The report document's optional `statistics` section: where a validation's
//! time and model tokens went.
//!
//! Not a field of [`ReportDocument`](super::ReportDocument): a malformed server
//! copy must never fail a load.
//!
//! Deserialising refuses the whole section when a round's `n` is not a
//! non-negative integer, a token count is not one, `attribution` is not
//! `exact` or `inferred`, a number is not finite, `model` is neither a string
//! nor a list of strings, or any object carries a key the model lacks:
//! unknown keys under `statistics` are refused today, not kept. Any string
//! parses as a name, timestamp, host key or text, and any finite number as
//! seconds. [`Statistics::fit`] only sees a section that parsed, and removes
//! from it whatever the schema would refuse, a round with `n` of 0 included.

use std::collections::BTreeMap;

use chrono::Timelike;
use serde::{Deserialize, Serialize};

use super::escape_token;

/// The `$defs` the `statistics` section brings beside `/properties/statistics`.
pub const STATISTICS_DEFS: [&str; 6] = [
    "statistics",
    "round_kind",
    "seconds",
    "seconds_by_name",
    "token_counts",
    "token_counts_by_name",
];

/// The schema's cap on list entries, map entries and string characters.
pub const CAP: usize = 256;

/// The `statistics` section.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Statistics {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<Time>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<Tokens>,
}

/// Where the time went.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Time {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeline: Option<Timeline>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall: Option<Wall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by_phase: Option<BTreeMap<Name, Seconds>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by_activity: Option<BTreeMap<Name, Seconds>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rounds: Option<Vec<TimeRound>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waits: Option<BTreeMap<Name, Seconds>>,
    /// Seconds by operation, keyed by host name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_time: Option<BTreeMap<String, BTreeMap<Name, Seconds>>>,
}

/// When the validation reached each milestone.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Timeline {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picked_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation_started_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation_finished_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_at: Option<Timestamp>,
}

/// Pick to decision, split into busy and waiting.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Wall {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<Seconds>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<Seconds>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<Seconds>,
}

/// One refute or remediation round's time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimeRound {
    pub kind: Name,
    pub n: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seconds: Option<Seconds>,
}

/// Model token use.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tokens {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<Model>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution: Option<Attribution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by_phase: Option<BTreeMap<Name, TokenCounts>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by_activity: Option<BTreeMap<Name, TokenCounts>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rounds: Option<Vec<TokenRound>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by_tool: Option<Vec<ToolUse>>,
}

/// The model used, or every model when several were.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Model {
    One(String),
    Many(Vec<String>),
}

/// Whether every token was recorded against this update or attributed later.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Attribution {
    Exact,
    Inferred,
}

/// One refute or remediation round's tokens.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenRound {
    pub kind: Name,
    pub n: u64,
    pub counts: TokenCounts,
}

/// Token counts, without prices.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenCounts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<u64>,
}

/// One tool's calls and result size.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolUse {
    pub tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calls: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub est_tokens: Option<u64>,
}

/// A phase, activity, wait, operation or round kind: `^[a-z][a-z0-9_-]*$`, at
/// most [`CAP`] characters.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Name(pub String);

impl Name {
    /// Whether the schema accepts this name.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        let mut chars = self.0.chars();
        self.0.len() <= CAP
            && chars.next().is_some_and(|c| c.is_ascii_lowercase())
            && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
    }
}

/// A duration in seconds; fractions allowed.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Seconds(pub f64);

impl Seconds {
    /// Whether the schema accepts this duration: finite and not negative.
    #[must_use]
    pub fn is_valid(self) -> bool {
        self.0.is_finite() && self.0 >= 0.0
    }
}

/// An RFC 3339 date-time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Timestamp(pub String);

impl Timestamp {
    /// Whether the schema's `date-time` format accepts this timestamp.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        // RFC 3339 also lets a space separate date and time; the format does not.
        matches!(self.0.as_bytes().get(10), Some(b'T' | b't'))
            && chrono::DateTime::parse_from_rfc3339(&self.0).is_ok_and(|t| {
                // chrono keeps a leap second as a nanosecond past 1e9; the format allows it only at 23:59 UTC.
                let utc = t.naive_utc();
                utc.nanosecond() < 1_000_000_000 || (utc.hour() == 23 && utc.minute() == 59)
            })
    }
}

/// Whether the schema accepts `host` as a `host_time` key.
#[must_use]
pub fn is_valid_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= CAP
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// A part [`Statistics::fit`] removed, by its document pointer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dropped {
    pub pointer: String,
    pub reason: String,
}

impl Statistics {
    /// The section with every part the schema would refuse removed, and each
    /// removal named. A value is never shortened: an over-long string goes
    /// whole, an over-full list or map loses its entries past the cap.
    #[must_use]
    pub fn fit(self) -> (Self, Vec<Dropped>) {
        let mut fit = Fitter::default();
        let fitted = Self {
            time: self.time.map(|t| fit.time(t, "/statistics/time")),
            tokens: self.tokens.map(|t| fit.tokens(t, "/statistics/tokens")),
        };
        (fitted, fit.dropped)
    }
}

#[derive(Default)]
struct Fitter {
    dropped: Vec<Dropped>,
}

impl Fitter {
    fn drop(&mut self, pointer: String, reason: &str) {
        self.dropped.push(Dropped {
            pointer,
            reason: reason.to_owned(),
        });
    }

    fn time(&mut self, time: Time, at: &str) -> Time {
        Time {
            timeline: time.timeline.map(|t| Timeline {
                picked_at: self.timestamp(t.picked_at, &format!("{at}/timeline/picked_at")),
                validation_started_at: self.timestamp(
                    t.validation_started_at,
                    &format!("{at}/timeline/validation_started_at"),
                ),
                validation_finished_at: self.timestamp(
                    t.validation_finished_at,
                    &format!("{at}/timeline/validation_finished_at"),
                ),
                ready_at: self.timestamp(t.ready_at, &format!("{at}/timeline/ready_at")),
                decided_at: self.timestamp(t.decided_at, &format!("{at}/timeline/decided_at")),
            }),
            wall: time.wall.map(|w| Wall {
                total: self.seconds(w.total, &format!("{at}/wall/total")),
                active: self.seconds(w.active, &format!("{at}/wall/active")),
                waiting: self.seconds(w.waiting, &format!("{at}/wall/waiting")),
            }),
            by_phase: time
                .by_phase
                .map(|m| self.seconds_by_name(m, &format!("{at}/by_phase"))),
            by_activity: time
                .by_activity
                .map(|m| self.seconds_by_name(m, &format!("{at}/by_activity"))),
            rounds: time.rounds.map(|rounds| {
                self.list(rounds, &format!("{at}/rounds"), |fit, round, at| {
                    fit.round(&round.kind, round.n, &at)?;
                    Some(TimeRound {
                        started_at: fit.timestamp(round.started_at, &format!("{at}/started_at")),
                        seconds: fit.seconds(round.seconds, &format!("{at}/seconds")),
                        ..round
                    })
                })
            }),
            waits: time
                .waits
                .map(|m| self.seconds_by_name(m, &format!("{at}/waits"))),
            host_time: time.host_time.map(|hosts| {
                self.map(
                    hosts,
                    &format!("{at}/host_time"),
                    |host| is_valid_host(host),
                    "not a host name",
                    |fit, ops, at| Some(fit.seconds_by_name(ops, &at)),
                )
            }),
        }
    }

    fn tokens(&mut self, tokens: Tokens, at: &str) -> Tokens {
        Tokens {
            model: tokens
                .model
                .and_then(|m| self.model(m, &format!("{at}/model"))),
            harness: self.text(tokens.harness, format!("{at}/harness")),
            attribution: tokens.attribution,
            by_phase: tokens
                .by_phase
                .map(|m| self.counts_by_name(m, &format!("{at}/by_phase"))),
            by_activity: tokens
                .by_activity
                .map(|m| self.counts_by_name(m, &format!("{at}/by_activity"))),
            rounds: tokens.rounds.map(|rounds| {
                self.list(rounds, &format!("{at}/rounds"), |fit, round, at| {
                    fit.round(&round.kind, round.n, &at)?;
                    Some(round)
                })
            }),
            by_tool: tokens.by_tool.map(|tools| {
                self.list(tools, &format!("{at}/by_tool"), |fit, tool, at| {
                    fit.text(Some(tool.tool.clone()), at)?;
                    Some(tool)
                })
            }),
        }
    }

    fn model(&mut self, model: Model, at: &str) -> Option<Model> {
        match model {
            Model::One(name) => self.text(Some(name), at.to_owned()).map(Model::One),
            Model::Many(names) => {
                let names = self.list(names, at, |fit, name, at| fit.text(Some(name), at));
                if names.is_empty() {
                    self.drop(at.to_owned(), "an empty model list");
                    None
                } else {
                    Some(Model::Many(names))
                }
            }
        }
    }

    /// `Some(())` when a round's required `kind` and `n` are acceptable;
    /// otherwise the whole round at `at` is dropped.
    fn round(&mut self, kind: &Name, n: u64, at: &str) -> Option<()> {
        if !kind.is_valid() {
            self.drop(at.to_owned(), "the round kind is not a name");
            return None;
        }
        if n == 0 {
            self.drop(at.to_owned(), "rounds count from 1");
            return None;
        }
        Some(())
    }

    fn seconds_by_name(
        &mut self,
        map: BTreeMap<Name, Seconds>,
        at: &str,
    ) -> BTreeMap<Name, Seconds> {
        self.map(
            map,
            at,
            |name| name.is_valid(),
            "not a name",
            |fit, s, at| fit.seconds(Some(s), &at),
        )
    }

    fn counts_by_name(
        &mut self,
        map: BTreeMap<Name, TokenCounts>,
        at: &str,
    ) -> BTreeMap<Name, TokenCounts> {
        self.map(
            map,
            at,
            |name| name.is_valid(),
            "not a name",
            |_, c, _| Some(c),
        )
    }

    fn seconds(&mut self, seconds: Option<Seconds>, at: &str) -> Option<Seconds> {
        let seconds = seconds?;
        if seconds.is_valid() {
            Some(seconds)
        } else {
            self.drop(
                at.to_owned(),
                "not a finite, non-negative number of seconds",
            );
            None
        }
    }

    fn timestamp(&mut self, timestamp: Option<Timestamp>, at: &str) -> Option<Timestamp> {
        let timestamp = timestamp?;
        if timestamp.is_valid() {
            Some(timestamp)
        } else {
            self.drop(at.to_owned(), "not an RFC 3339 date-time");
            None
        }
    }

    fn text(&mut self, text: Option<String>, at: String) -> Option<String> {
        let text = text?;
        if text.chars().count() <= CAP {
            Some(text)
        } else {
            self.drop(at, "longer than 256 characters");
            None
        }
    }

    /// The items `keep` accepts, up to [`CAP`]; `keep` gets each item's pointer.
    fn list<T>(
        &mut self,
        items: Vec<T>,
        at: &str,
        mut keep: impl FnMut(&mut Self, T, String) -> Option<T>,
    ) -> Vec<T> {
        let mut out = Vec::new();
        for (i, item) in items.into_iter().enumerate() {
            let at = format!("{at}/{i}");
            if out.len() == CAP {
                self.drop(at, "past the 256-entry cap");
            } else if let Some(item) = keep(self, item, at) {
                out.push(item);
            }
        }
        out
    }

    /// The entries whose key passes `key_ok` and whose value `keep` accepts,
    /// up to [`CAP`].
    fn map<K: Ord + AsRef<str>, V>(
        &mut self,
        map: BTreeMap<K, V>,
        at: &str,
        key_ok: impl Fn(&K) -> bool,
        bad_key: &str,
        mut keep: impl FnMut(&mut Self, V, String) -> Option<V>,
    ) -> BTreeMap<K, V> {
        let mut out = BTreeMap::new();
        for (key, value) in map {
            let at = format!("{at}/{}", escape_token(key.as_ref()));
            if !key_ok(&key) {
                self.drop(at, bad_key);
            } else if out.len() == CAP {
                self.drop(at, "past the 256-entry cap");
            } else if let Some(value) = keep(self, value, at) {
                out.insert(key, value);
            }
        }
        out
    }
}

impl AsRef<str> for Name {
    fn as_ref(&self) -> &str {
        &self.0
    }
}
