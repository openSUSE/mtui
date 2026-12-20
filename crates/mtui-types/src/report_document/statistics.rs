//! The report document's optional `statistics` section: where a validation's
//! time and model tokens went.
//!
//! Not a field of [`ReportDocument`](super::ReportDocument): a malformed server
//! copy must never fail a load.
//!
//! [`Statistics::read`] first sets aside every key the model lacks, at any
//! depth, naming each as unmodelled, then drops and names every `null` and
//! every value that is no object where one belongs, then reads each part of
//! `time` and `tokens` on its own, so one that fails to deserialise is dropped
//! alone.
//! Deserialising refuses a part when a round's `n` is not a non-negative
//! integer, a token count is not one, `attribution` is not `exact` or
//! `inferred`, a number is not finite, or `model` is neither a string nor a
//! list of strings. A count that is no `u64` (`2.0`, `1e30`) is refused
//! though the schema's `integer` accepts it. Any string parses as a name,
//! timestamp, host key or text, and any finite number as seconds.
//! [`Statistics::fit`] only sees a section that parsed, and removes from it
//! whatever the schema or mtui's text rule refuses, a round with `n` of 0
//! included.
//!
//! What the typed model refuses is only left out of mtui's own reading: an
//! upload writes mtui's parts into the server's section with
//! [`Statistics::onto`], which sends every other part back as it came.

use std::collections::BTreeMap;

use chrono::Timelike;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};

use super::escape_token;
use crate::sanitize::is_invisible_format;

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

/// Whether `c` is a control character other than tab, newline and carriage
/// return, an invisible format character ([`is_invisible_format`]) or
/// U+2028/U+2029.
fn is_refused_in_text(c: char) -> bool {
    !matches!(c, '\t' | '\n' | '\r')
        && (c.is_control() || is_invisible_format(c) || matches!(c, '\u{2028}' | '\u{2029}'))
}

/// The `statistics` member an upload writes.
#[derive(Debug, Clone)]
pub enum Section {
    /// No `statistics` member.
    Omitted,
    /// This section, as JSON.
    Json(Box<RawValue>),
}

/// Sets in `section` each part of `sent` that differs from `server`; an
/// object `section` already holds is written key by key.
fn write_changed(section: &mut Value, sent: Value, server: &Value) {
    let (Value::Object(sent), Value::Object(target)) = (sent, &mut *section) else {
        return;
    };
    for (key, value) in sent {
        let before = server.get(&key);
        if before.is_some_and(|before| same(before, &value)) {
            continue;
        }
        match (target.get_mut(&key), &value) {
            (Some(here @ Value::Object(_)), Value::Object(_)) => {
                let unread = Value::Object(Map::new());
                write_changed(
                    here,
                    value,
                    before.filter(|b| b.is_object()).unwrap_or(&unread),
                );
            }
            _ => {
                target.insert(key, value);
            }
        }
    }
}

/// JSON equality, except that numbers compare by value: `3` and `3.0` match.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len() && a.iter().all(|(k, a)| b.get(k).is_some_and(|b| same(a, b)))
        }
        (a, b) => a == b,
    }
}

/// The keys the typed model gives each object of the section.
enum Shape {
    /// A value the model gives no keys to.
    Leaf,
    Fields(&'static [(&'static str, Shape)]),
    /// A map whose every value has this shape.
    Map(&'static Shape),
    /// A list whose every item has this shape.
    List(&'static Shape),
}

const LEAF: Shape = Shape::Leaf;
const SECONDS_BY_NAME: Shape = Shape::Map(&LEAF);
const COUNTS: Shape = Shape::Fields(&[
    ("input", LEAF),
    ("output", LEAF),
    ("reasoning", LEAF),
    ("cache_read", LEAF),
    ("cache_write", LEAF),
]);
const COUNTS_BY_NAME: Shape = Shape::Map(&COUNTS);
const SECTION: Shape = Shape::Fields(&[
    (
        "time",
        Shape::Fields(&[
            (
                "timeline",
                Shape::Fields(&[
                    ("picked_at", LEAF),
                    ("validation_started_at", LEAF),
                    ("validation_finished_at", LEAF),
                    ("ready_at", LEAF),
                    ("decided_at", LEAF),
                ]),
            ),
            (
                "wall",
                Shape::Fields(&[("total", LEAF), ("active", LEAF), ("waiting", LEAF)]),
            ),
            ("by_phase", SECONDS_BY_NAME),
            ("by_activity", SECONDS_BY_NAME),
            (
                "rounds",
                Shape::List(&Shape::Fields(&[
                    ("kind", LEAF),
                    ("n", LEAF),
                    ("started_at", LEAF),
                    ("seconds", LEAF),
                ])),
            ),
            ("waits", SECONDS_BY_NAME),
            ("host_time", Shape::Map(&SECONDS_BY_NAME)),
        ]),
    ),
    (
        "tokens",
        Shape::Fields(&[
            ("model", LEAF),
            ("harness", LEAF),
            ("attribution", LEAF),
            ("by_phase", COUNTS_BY_NAME),
            ("by_activity", COUNTS_BY_NAME),
            (
                "rounds",
                Shape::List(&Shape::Fields(&[
                    ("kind", LEAF),
                    ("n", LEAF),
                    ("counts", COUNTS),
                ])),
            ),
            (
                "by_tool",
                Shape::List(&Shape::Fields(&[
                    ("tool", LEAF),
                    ("calls", LEAF),
                    ("result_bytes", LEAF),
                    ("est_tokens", LEAF),
                ])),
            ),
        ]),
    ),
]);

/// Removes every member under `value` whose key `shape` lacks, naming each. A
/// value of another type than `shape` expects is left as it is.
fn strip_unmodelled(value: &mut Value, shape: &Shape, at: &mut String, dropped: &mut Vec<Dropped>) {
    match (shape, value) {
        (Shape::Fields(_) | Shape::Map(_), Value::Object(members)) => {
            members.retain(|key, member| {
                let inner = match shape {
                    Shape::Fields(fields) => {
                        fields.iter().find(|(name, _)| name == key).map(|f| &f.1)
                    }
                    Shape::Map(each) => Some(*each),
                    _ => None,
                };
                let mark = at.len();
                at.push('/');
                at.push_str(&escape_token(key));
                let keep = if let Some(inner) = inner {
                    strip_unmodelled(member, inner, at, dropped);
                    true
                } else {
                    dropped.push(Dropped {
                        pointer: at.clone(),
                        kind: DroppedKind::Unmodelled,
                        reason: "not a part this model reads".to_owned(),
                    });
                    false
                };
                at.truncate(mark);
                keep
            });
        }
        (Shape::List(each), Value::Array(items)) => {
            for (i, item) in items.iter_mut().enumerate() {
                let mark = at.len();
                at.push_str(&format!("/{i}"));
                strip_unmodelled(item, each, at, dropped);
                at.truncate(mark);
            }
        }
        _ => {}
    }
}

/// The reason for a value the typed model cannot take.
const UNREADABLE: &str = "not a value this model reads";

/// The places its kept items were sent in, by the pointer of each list.
type Places = BTreeMap<String, Vec<usize>>;

/// Removes every `null` under `value` and every value that is no object where
/// `shape` has one, naming each: serde would fill a struct from a list by
/// position. `false` when `value` itself is to go: it was refused, or all it
/// held was dropped and an empty one would be misread. A struct in a struct's
/// field is emptied instead.
fn drop_misplaced(
    value: &mut Value,
    shape: &Shape,
    at: &mut String,
    dropped: &mut Vec<Dropped>,
    places: &mut Places,
) -> bool {
    let object = matches!(shape, Shape::Fields(_) | Shape::Map(_));
    if value.is_null() || (object && !value.is_object()) {
        let reason = if value.is_null() {
            "null is not a value"
        } else {
            UNREADABLE
        };
        dropped.push(Dropped {
            pointer: at.clone(),
            kind: DroppedKind::Refused,
            reason: reason.to_owned(),
        });
        return false;
    }
    match value {
        Value::Object(members) => {
            let given_empty = members.is_empty();
            members.retain(|key, member| {
                let inner = match shape {
                    Shape::Fields(fields) => {
                        fields.iter().find(|(name, _)| name == key).map(|f| &f.1)
                    }
                    Shape::Map(each) => Some(*each),
                    _ => None,
                };
                let inner = inner.unwrap_or(&LEAF);
                let mark = at.len();
                at.push('/');
                at.push_str(&escape_token(key));
                let mut keep = drop_misplaced(member, inner, at, dropped, places);
                at.truncate(mark);
                if !keep && matches!((shape, inner), (Shape::Fields(_), Shape::Fields(_))) {
                    // A round without its `counts` would cost the whole list.
                    *member = json!({});
                    keep = true;
                }
                keep
            });
            object || given_empty || !members.is_empty()
        }
        Value::Array(items) => {
            let given_empty = items.is_empty();
            let each = match shape {
                Shape::List(each) => *each,
                _ => &LEAF,
            };
            let mut place = 0;
            let mut kept = Vec::new();
            items.retain_mut(|item| {
                let mark = at.len();
                at.push_str(&format!("/{place}"));
                let keep = drop_misplaced(item, each, at, dropped, places);
                at.truncate(mark);
                if keep {
                    kept.push(place);
                }
                place += 1;
                keep
            });
            places.insert(at.clone(), kept);
            given_empty || !items.is_empty()
        }
        _ => true,
    }
}

/// Why a part was left out of a reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DroppedKind {
    /// Its key is one the model lacks; the value was not judged.
    Unmodelled,
    /// Its value was judged and left out.
    Refused,
}

/// A part [`Statistics::read`] or [`Statistics::fit`] left out, by its
/// document pointer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dropped {
    pub pointer: String,
    pub kind: DroppedKind,
    pub reason: String,
}

impl Statistics {
    /// The section with every part the schema or mtui's text rule refuses
    /// removed, and each removal named. A value is never shortened: an
    /// over-long string goes whole, an over-full list or map loses its
    /// entries past the cap. A list whose every item was refused is left out
    /// whole, one given empty is kept (a `model` list aside); an object
    /// outside a list that holds nothing is left out, unnamed.
    #[must_use]
    pub fn fit(self) -> (Self, Vec<Dropped>) {
        self.fit_sent(Places::new())
    }

    /// [`fit`](Self::fit), naming an item of a list in `places` by the place
    /// it was sent in.
    fn fit_sent(self, places: Places) -> (Self, Vec<Dropped>) {
        let mut fit = Fitter {
            places,
            ..Fitter::default()
        };
        let fitted = Self {
            time: self
                .time
                .and_then(|t| held(fit.time(t, "/statistics/time"))),
            tokens: self
                .tokens
                .and_then(|t| held(fit.tokens(t, "/statistics/tokens"))),
        };
        (fitted, fit.dropped)
    }

    /// `self` laid over `under`: per part, a value `self` sets wins and one
    /// only `under` sets is kept. Objects merge key by key; a list or a
    /// `model` is one part.
    #[must_use]
    pub fn over(self, under: Self) -> Self {
        fn lay(over: Value, under: Value) -> Value {
            match (over, under) {
                (Value::Object(over), Value::Object(mut under)) => {
                    for (key, value) in over {
                        let merged = match under.remove(&key) {
                            Some(below) => lay(value, below),
                            None => value,
                        };
                        under.insert(key, merged);
                    }
                    Value::Object(under)
                }
                (over, _) => over,
            }
        }
        let to_value = |s: Self| serde_json::to_value(s).expect("Statistics always serializes");
        serde_json::from_value(lay(to_value(self), to_value(under)))
            .expect("two sections merged object by object read back as one")
    }

    /// The `statistics` member of the document body `raw`, read as by
    /// [`read`](Self::read), or `None` when it has none. Read on its own, so a
    /// body that cannot be read whole still yields its section.
    ///
    /// # Errors
    ///
    /// When `raw`, or its `statistics`, is not JSON.
    pub fn of_document(raw: &str) -> Result<Option<(Self, Vec<Dropped>)>, serde_json::Error> {
        #[derive(Deserialize)]
        struct Body {
            #[serde(default)]
            statistics: Option<Value>,
        }
        Ok(serde_json::from_str::<Body>(raw)?
            .statistics
            .map(Self::read))
    }

    /// The `statistics` member of the document body `raw` as it came, or
    /// `None` when it has none or `raw` is not JSON at all.
    #[must_use]
    pub fn raw_of_document(raw: &str) -> Option<Box<RawValue>> {
        #[derive(Deserialize)]
        struct Body {
            #[serde(default)]
            statistics: Option<Box<RawValue>>,
        }
        serde_json::from_str::<Body>(raw).ok()?.statistics
    }

    /// `self` written into the server's section `raw`, which mtui read as
    /// `server`: each part `self` sets differently from `server` is set, and
    /// every other part of `raw`, keys this model lacks included, goes back
    /// as it came. A list or a `model` is one part. When `raw` is not a JSON
    /// object mtui can read, it goes back unchanged and the flag is `false`:
    /// none of `self` was written.
    #[must_use]
    pub fn onto(&self, server: &Self, raw: Option<&RawValue>) -> (Section, bool) {
        let mut section = match raw {
            None => Value::Object(Map::new()),
            Some(raw) => match serde_json::from_str::<Value>(raw.get()) {
                Ok(section @ Value::Object(_)) => section,
                _ => return (Section::Json(raw.to_owned()), false),
            },
        };
        let to_value = |s: &Self| serde_json::to_value(s).expect("Statistics always serializes");
        write_changed(&mut section, to_value(self), &to_value(server));
        let section = match section {
            Value::Object(parts) if parts.is_empty() => return (Section::Omitted, true),
            section => section,
        };
        let json = serde_json::value::to_raw_value(&section).expect("a Value always serializes");
        (Section::Json(json), true)
    }

    /// The parts of `section` this model reads, less what the schema or
    /// mtui's text rule refuses ([`fit`](Self::fit)). A key the model lacks
    /// is set aside at its own pointer, whatever its depth, without losing
    /// the keys beside it. A `null` and a value that is no object where one
    /// belongs are then dropped and named. Each part of `time` and `tokens`
    /// is then read on its own, so one that cannot be read is dropped and
    /// named without losing the rest.
    #[must_use]
    pub fn read(mut section: Value) -> (Self, Vec<Dropped>) {
        let mut out = Self::default();
        let mut dropped = Vec::new();
        let mut at = String::from("/statistics");
        strip_unmodelled(&mut section, &SECTION, &mut at, &mut dropped);
        let mut places = Places::new();
        drop_misplaced(&mut section, &SECTION, &mut at, &mut dropped, &mut places);
        // A value that is no object was named above.
        let members = |value| match value {
            Value::Object(members) => members,
            _ => Map::new(),
        };
        for (key, parts) in members(section) {
            let at = format!("/statistics/{}", escape_token(&key));
            for (part, value) in members(parts) {
                let one = json!({ key.clone(): { part.clone(): value } });
                match serde_json::from_value::<Self>(one) {
                    Ok(read) => out = read.over(out),
                    Err(_) => dropped.push(Dropped {
                        pointer: format!("{at}/{}", escape_token(&part)),
                        kind: DroppedKind::Refused,
                        reason: UNREADABLE.to_owned(),
                    }),
                }
            }
        }
        let (fit, mut refused) = out.fit_sent(places);
        dropped.append(&mut refused);
        (fit, dropped)
    }
}

/// `part`, unless it holds nothing.
fn held<T: Default + PartialEq>(part: T) -> Option<T> {
    (part != T::default()).then_some(part)
}

#[derive(Default)]
struct Fitter {
    dropped: Vec<Dropped>,
    places: Places,
}

impl Fitter {
    fn drop(&mut self, pointer: String, reason: &str) {
        self.dropped.push(Dropped {
            pointer,
            kind: DroppedKind::Refused,
            reason: reason.to_owned(),
        });
    }

    fn time(&mut self, time: Time, at: &str) -> Time {
        Time {
            timeline: time.timeline.and_then(|t| {
                held(Timeline {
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
                })
            }),
            wall: time.wall.and_then(|w| {
                held(Wall {
                    total: self.seconds(w.total, &format!("{at}/wall/total")),
                    active: self.seconds(w.active, &format!("{at}/wall/active")),
                    waiting: self.seconds(w.waiting, &format!("{at}/wall/waiting")),
                })
            }),
            by_phase: time
                .by_phase
                .and_then(|m| self.seconds_by_name(m, &format!("{at}/by_phase"))),
            by_activity: time
                .by_activity
                .and_then(|m| self.seconds_by_name(m, &format!("{at}/by_activity"))),
            rounds: time.rounds.and_then(|rounds| {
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
                .and_then(|m| self.seconds_by_name(m, &format!("{at}/waits"))),
            host_time: time.host_time.and_then(|hosts| {
                self.map(
                    hosts,
                    &format!("{at}/host_time"),
                    |host| is_valid_host(host),
                    "not a host name",
                    |fit, ops, at| fit.seconds_by_name(ops, &at),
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
                .and_then(|m| self.counts_by_name(m, &format!("{at}/by_phase"))),
            by_activity: tokens
                .by_activity
                .and_then(|m| self.counts_by_name(m, &format!("{at}/by_activity"))),
            rounds: tokens.rounds.and_then(|rounds| {
                self.list(rounds, &format!("{at}/rounds"), |fit, round, at| {
                    fit.round(&round.kind, round.n, &at)?;
                    Some(round)
                })
            }),
            by_tool: tokens.by_tool.and_then(|tools| {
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
                let names = self
                    .list(names, at, |fit, name, at| fit.text(Some(name), at))
                    .filter(|names| !names.is_empty());
                if names.is_none() {
                    self.drop(at.to_owned(), "an empty model list");
                }
                names.map(Model::Many)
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
    ) -> Option<BTreeMap<Name, Seconds>> {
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
    ) -> Option<BTreeMap<Name, TokenCounts>> {
        self.map(
            map,
            at,
            |name| name.is_valid(),
            "not a name",
            |_, c, _| held(c),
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
        if text.chars().count() > CAP {
            self.drop(at, "longer than 256 characters");
            None
        } else if text.chars().any(is_refused_in_text) {
            self.drop(
                at,
                "holds a control character other than tab, newline and carriage return, an \
                 invisible format character, or a line or paragraph separator",
            );
            None
        } else {
            Some(text)
        }
    }

    /// The items `keep` accepts, up to [`CAP`]; `keep` gets each item's pointer.
    /// `None` when there were items and none was accepted.
    fn list<T>(
        &mut self,
        items: Vec<T>,
        at: &str,
        mut keep: impl FnMut(&mut Self, T, String) -> Option<T>,
    ) -> Option<Vec<T>> {
        let given_empty = items.is_empty();
        let places = self.places.remove(at);
        let mut out = Vec::new();
        for (i, item) in items.into_iter().enumerate() {
            let place = places.as_ref().map_or(i, |sent| sent[i]);
            let at = format!("{at}/{place}");
            if out.len() == CAP {
                self.drop(at, "past the 256-entry cap");
            } else if let Some(item) = keep(self, item, at) {
                out.push(item);
            }
        }
        (given_empty || !out.is_empty()).then_some(out)
    }

    /// The entries whose key passes `key_ok` and whose value `keep` accepts,
    /// up to [`CAP`]; `None` when that leaves none.
    fn map<K: Ord + AsRef<str>, V>(
        &mut self,
        map: BTreeMap<K, V>,
        at: &str,
        key_ok: impl Fn(&K) -> bool,
        bad_key: &str,
        mut keep: impl FnMut(&mut Self, V, String) -> Option<V>,
    ) -> Option<BTreeMap<K, V>> {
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
        (!out.is_empty()).then_some(out)
    }
}

impl AsRef<str> for Name {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// The key paths `shape` models, a map's or a list's members as `*`.
    fn shape_paths(shape: &Shape, at: &str, paths: &mut BTreeSet<String>) {
        match shape {
            Shape::Leaf => {}
            Shape::Fields(fields) => {
                for (name, inner) in *fields {
                    let path = format!("{at}/{name}");
                    shape_paths(inner, &path, paths);
                    paths.insert(path);
                }
            }
            Shape::Map(each) => {
                let path = format!("{at}/*");
                shape_paths(each, &path, paths);
                paths.insert(path);
            }
            Shape::List(each) => shape_paths(each, &format!("{at}/*"), paths),
        }
    }

    /// The key paths `value` holds; `any`, the fixture's one map key, as `*`.
    fn value_paths(value: &Value, at: &str, paths: &mut BTreeSet<String>) {
        match value {
            Value::Object(members) => {
                for (key, member) in members {
                    let key = if key == "any" { "*" } else { key };
                    let path = format!("{at}/{key}");
                    value_paths(member, &path, paths);
                    paths.insert(path);
                }
            }
            Value::Array(items) => {
                for item in items {
                    value_paths(item, &format!("{at}/*"), paths);
                }
            }
            _ => {}
        }
    }

    /// Mutations caught: a key `SECTION` holds and the model lacks, a field
    /// `SECTION` lacks, a leaf or a map where the model has fields.
    #[test]
    fn section_names_the_keys_of_the_typed_model() {
        let any = || Name("any".to_owned());
        let at = || Some(Timestamp("2026-12-14T08:00:00Z".to_owned()));
        let seconds = || Some(BTreeMap::from([(any(), Seconds(1.0))]));
        let counts = || TokenCounts {
            input: Some(1),
            output: Some(1),
            reasoning: Some(1),
            cache_read: Some(1),
            cache_write: Some(1),
        };
        let full = Statistics {
            time: Some(Time {
                timeline: Some(Timeline {
                    picked_at: at(),
                    validation_started_at: at(),
                    validation_finished_at: at(),
                    ready_at: at(),
                    decided_at: at(),
                }),
                wall: Some(Wall {
                    total: Some(Seconds(1.0)),
                    active: Some(Seconds(1.0)),
                    waiting: Some(Seconds(1.0)),
                }),
                by_phase: seconds(),
                by_activity: seconds(),
                rounds: Some(vec![TimeRound {
                    kind: any(),
                    n: 1,
                    started_at: at(),
                    seconds: Some(Seconds(1.0)),
                }]),
                waits: seconds(),
                host_time: Some(BTreeMap::from([("any".to_owned(), seconds().unwrap())])),
            }),
            tokens: Some(Tokens {
                model: Some(Model::Many(vec!["m".to_owned()])),
                harness: Some("h".to_owned()),
                attribution: Some(Attribution::Exact),
                by_phase: Some(BTreeMap::from([(any(), counts())])),
                by_activity: Some(BTreeMap::from([(any(), counts())])),
                rounds: Some(vec![TokenRound {
                    kind: any(),
                    n: 1,
                    counts: counts(),
                }]),
                by_tool: Some(vec![ToolUse {
                    tool: "t".to_owned(),
                    calls: Some(1),
                    result_bytes: Some(1),
                    est_tokens: Some(1),
                }]),
            }),
        };
        let (mut section, mut model) = (BTreeSet::new(), BTreeSet::new());
        shape_paths(&SECTION, "", &mut section);
        value_paths(&serde_json::to_value(&full).unwrap(), "", &mut model);
        assert_eq!(section, model);
    }
}
