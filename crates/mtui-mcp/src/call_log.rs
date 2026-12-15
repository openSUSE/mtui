//! Per-template in-memory log of this session's tool calls.
//!
//! The durable record is the audit log; this is the in-band view of it, kept
//! per session since the session opened so it survives `unload`, and read
//! through the `call_log` session tool. Bounded (the last 2048 calls per
//! template, 64 templates), oldest dropped first and counted.

use std::collections::{HashMap, VecDeque};

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Map, Value, json};

use mtui_types::RequestReviewID;

use crate::session::CallScope;

/// Calls kept per template ring (and in the unscoped ring).
pub(crate) const PER_TEMPLATE: usize = 2048;
/// Template rings kept; a new key past this evicts the least recently appended.
pub(crate) const MAX_TEMPLATES: usize = 64;
/// Every ring key is canonicalised and capped here, so no spelling or length
/// splits rings or grows the log.
const MAX_KEY_LEN: usize = 128;
/// Tool names are reporter-controlled input; cap them so no call grows an entry.
pub(crate) const MAX_TOOL_NAME_LEN: usize = 64;

/// One recorded tool call.
#[derive(Debug, Clone)]
pub(crate) struct CallEntry {
    /// Capped tool name, or `"<unknown>"` for an unrecognised tool.
    pub tool: String,
    /// Wall-clock arrival, [`audit::now_millis`](crate::audit::now_millis).
    pub started_ms: u64,
    pub duration_ms: u64,
    /// Time spent waiting to hold its locks, refused or not.
    pub queued_ms: u64,
    /// Sized reply bytes; `None` for a protocol error (cancel, unknown tool).
    pub result_bytes: Option<usize>,
    /// The call was refused as `session busy`/`template busy` and never ran.
    pub refused: bool,
    /// [`AuditOutcome::as_str`](crate::audit::AuditOutcome::as_str).
    pub outcome: &'static str,
    /// Dispatch and terminal entries of a background job share this.
    pub job_id: Option<String>,
    /// A background job's finish: counted under the summary's `jobs`, not
    /// `calls`, and rendered with `"terminal": true`.
    pub terminal: bool,
}

/// Foreground sums for one tool: what `calls` and friends report.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct ToolLive {
    calls: u64,
    refused: u64,
    errors: u64,
    duration_ms: u64,
    queued_ms: u64,
    result_bytes: u64,
    fanout: u64,
}

/// Background sums for one tool: terminal entries counted separately so they
/// never double `calls`/`duration_ms`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct ToolJobs {
    calls: u64,
    duration_ms: u64,
    queued_ms: u64,
}

/// One template's calls, oldest first.
#[derive(Default)]
struct Ring {
    /// Each entry with whether it addressed several templates at once.
    entries: VecDeque<(CallEntry, bool)>,
    dropped: u64,
    /// [`CallLog::counter`] at the last append, for eviction order.
    last: u64,
    live: HashMap<String, ToolLive>,
    jobs: HashMap<String, ToolJobs>,
}

impl Ring {
    fn push(&mut self, entry: CallEntry, fanout: bool) {
        if self.entries.len() >= PER_TEMPLATE {
            let (old, old_fanout) = self.entries.pop_front().expect("len checked");
            self.dropped += 1;
            if old.terminal {
                dec_jobs(&mut self.jobs, &old.tool, &old);
                if old_fanout && let Some(live) = self.live.get_mut(&old.tool) {
                    live.fanout = live.fanout.saturating_sub(1);
                    if *live == ToolLive::default() {
                        self.live.remove(&old.tool);
                    }
                }
            } else {
                dec_live(&mut self.live, &old.tool, &old, old_fanout);
            }
        }
        if entry.terminal {
            let jobs = self.jobs.entry(entry.tool.clone()).or_default();
            jobs.calls = jobs.calls.saturating_add(1);
            jobs.duration_ms = jobs.duration_ms.saturating_add(entry.duration_ms);
            jobs.queued_ms = jobs.queued_ms.saturating_add(entry.queued_ms);
            // A terminal copy still copies: count the flag with the
            // foreground bucket so a client summing `jobs` can skip it.
            if fanout {
                let live = self.live.entry(entry.tool.clone()).or_default();
                live.fanout = live.fanout.saturating_add(1);
            }
        } else {
            let live = self.live.entry(entry.tool.clone()).or_default();
            live.calls = live.calls.saturating_add(1);
            live.refused = live.refused.saturating_add(u64::from(entry.refused));
            live.errors = live.errors.saturating_add(u64::from(entry.outcome != "ok"));
            live.duration_ms = live.duration_ms.saturating_add(entry.duration_ms);
            live.queued_ms = live.queued_ms.saturating_add(entry.queued_ms);
            live.result_bytes = live
                .result_bytes
                .saturating_add(entry.result_bytes.unwrap_or(0) as u64);
            live.fanout = live.fanout.saturating_add(u64::from(fanout));
        }
        self.entries.push_back((entry, fanout));
    }
}

fn dec_live(map: &mut HashMap<String, ToolLive>, tool: &str, entry: &CallEntry, fanout: bool) {
    if let Some(live) = map.get_mut(tool) {
        live.calls = live.calls.saturating_sub(1);
        live.refused = live.refused.saturating_sub(u64::from(entry.refused));
        live.errors = live.errors.saturating_sub(u64::from(entry.outcome != "ok"));
        live.duration_ms = live.duration_ms.saturating_sub(entry.duration_ms);
        live.queued_ms = live.queued_ms.saturating_sub(entry.queued_ms);
        live.result_bytes = live
            .result_bytes
            .saturating_sub(entry.result_bytes.unwrap_or(0) as u64);
        live.fanout = live.fanout.saturating_sub(u64::from(fanout));
        if *live == ToolLive::default() {
            map.remove(tool);
        }
    }
}

fn dec_jobs(map: &mut HashMap<String, ToolJobs>, tool: &str, entry: &CallEntry) {
    if let Some(jobs) = map.get_mut(tool) {
        jobs.calls = jobs.calls.saturating_sub(1);
        jobs.duration_ms = jobs.duration_ms.saturating_sub(entry.duration_ms);
        jobs.queued_ms = jobs.queued_ms.saturating_sub(entry.queued_ms);
        if *jobs == ToolJobs::default() {
            map.remove(tool);
        }
    }
}

/// The session's rings: one per template RRID plus the unscoped ring for calls
/// that resolved no template.
#[derive(Default)]
pub(crate) struct CallLog {
    rings: HashMap<String, Ring>,
    unscoped: Ring,
    evicted: u64,
    counter: u64,
}

impl CallLog {
    /// File `entry` under every key, or unscoped when there are none.
    /// `fanout` marks each copy: set when the one call addressed several
    /// templates, so a client summing durations skips the copies. Keys are
    /// canonicalised and capped; eviction skips the batch's own keys, so a
    /// call never evicts a ring it is about to write. When no non-batch ring
    /// can be evicted, that key's entry is filed unscoped instead of growing
    /// past the cap.
    pub(crate) fn record(&mut self, keys: &[String], entry: CallEntry, fanout: bool) {
        self.record_stamped(keys, entry, fanout, &[]);
    }

    /// [`record`](Self::record), stamping the copy under `keys[i]` with
    /// `job_ids[i]` when given, so a fan-out is one batch for eviction.
    pub(crate) fn record_stamped(
        &mut self,
        keys: &[String],
        entry: CallEntry,
        fanout: bool,
        job_ids: &[String],
    ) {
        self.counter += 1;
        let last = self.counter;
        if keys.is_empty() {
            self.unscoped.last = last;
            self.unscoped.push(entry, false);
            return;
        }
        let keys: Vec<String> = keys.iter().map(|key| canon_key(key)).collect();
        for (i, key) in keys.iter().enumerate() {
            let mut entry = entry.clone();
            if let Some(id) = job_ids.get(i) {
                entry.job_id = Some(crate::audit::cap_str(id));
            }
            if !self.rings.contains_key(key) && self.rings.len() >= MAX_TEMPLATES {
                if let Some(oldest) = oldest_key_excluding(&self.rings, &keys) {
                    self.rings.remove(&oldest);
                    self.evicted += 1;
                } else {
                    // Every ring is in this batch: file this key's entry
                    // unscoped rather than growing past the cap.
                    self.unscoped.last = last;
                    self.unscoped.push(entry, false);
                    continue;
                }
            }
            let ring = self.rings.entry(key.clone()).or_default();
            ring.last = last;
            ring.push(entry, fanout);
        }
    }

    /// Which rings a call is filed under. A resolved [`Templates`](CallScope::Templates)
    /// scope names loaded templates and may open rings — but only for a ring
    /// that exists or a template that is still loaded. `loaded` is read
    /// without waiting; when the mutex was held (`None`) a refused call keeps
    /// only its existing rings, while a call that ran keeps its keys. An
    /// [`Unloaded`](CallScope::Unloaded) key must also parse as an RRID. Else
    /// — for a refusal only — the `template` kwarg when it names a ring that
    /// already exists. Anything else is unscoped, so junk spellings create
    /// nothing and evict nothing: a non-refused call whose resolved template
    /// is no longer loaded and never had a ring (a successful unload of an
    /// untouched template) is filed unscoped.
    pub(crate) fn keys_for(
        &self,
        scope: &CallScope,
        kwargs: &Map<String, Value>,
        refused: bool,
        loaded: Option<&[String]>,
    ) -> Vec<String> {
        if let CallScope::Templates(rrids) = scope
            && !rrids.is_empty()
        {
            let keys: Vec<String> = rrids.iter().map(|key| canon_key(key)).collect();
            return match (loaded, refused) {
                (None, false) => keys,
                (None, true) => keys
                    .into_iter()
                    .filter(|key| self.rings.contains_key(key))
                    .collect(),
                (Some(set), _) => keys
                    .into_iter()
                    .filter(|key| set.contains(key) || self.rings.contains_key(key))
                    .collect(),
            };
        }
        if let CallScope::Unloaded(rrid) = scope {
            let key = canon_key(rrid);
            if RequestReviewID::parse(&key).is_ok()
                && (self.rings.contains_key(&key) || loaded.is_some_and(|set| set.contains(&key)))
            {
                return vec![key];
            }
        }
        if !refused {
            return Vec::new();
        }
        match kwargs.get("template") {
            Some(Value::String(name)) if !name.is_empty() => {
                let key = canon_key(name);
                if self.rings.contains_key(&key) {
                    vec![key]
                } else {
                    Vec::new()
                }
            }
            _ => Vec::new(),
        }
    }

    /// Milliseconds `rrid`'s kept calls and jobs waited for their locks, run
    /// or refused.
    pub(crate) fn queued_ms(&self, rrid: &str) -> u64 {
        self.rings.get(&canon_key(rrid)).map_or(0, |ring| {
            let live = ring.live.values().map(|tool| tool.queued_ms);
            let jobs = ring.jobs.values().map(|tool| tool.queued_ms);
            live.chain(jobs).fold(0, u64::saturating_add)
        })
    }

    /// Clone the viewed rings under the call-log lock for [`render_log`].
    pub(crate) fn extract(
        &self,
        template: Option<&str>,
        summary: bool,
        offset: u64,
        limit: usize,
    ) -> Extracted {
        match template {
            None => {
                let mut names: Vec<&String> = self.rings.keys().collect();
                names.sort();
                let mut out: Vec<ExtractedRing> = names
                    .into_iter()
                    .map(|name| {
                        self.extract_ring(Some(name.clone()), &self.rings[name], true, 0, 0)
                    })
                    .collect();
                if !self.unscoped.entries.is_empty() || self.unscoped.dropped > 0 {
                    out.push(self.extract_ring(None, &self.unscoped, true, 0, 0));
                }
                Extracted {
                    rings: out,
                    evicted: self.evicted,
                }
            }
            Some(name) => {
                if name.is_empty() {
                    Extracted {
                        rings: vec![self.extract_ring(
                            None,
                            &self.unscoped,
                            summary,
                            offset,
                            limit,
                        )],
                        evicted: self.evicted,
                    }
                } else {
                    // Echo the canonical capped key, never the raw input.
                    let key = canon_key(name);
                    let empty = Ring::default();
                    let ring = self.rings.get(&key).unwrap_or(&empty);
                    Extracted {
                        rings: vec![self.extract_ring(Some(key), ring, summary, offset, limit)],
                        evicted: self.evicted,
                    }
                }
            }
        }
    }

    /// Render `template`'s ring (or the unscoped one for `None`) as an owned
    /// copy: per-tool totals for a summary, or the absolute
    /// `[offset, offset + limit)` page of its calls.
    fn extract_ring(
        &self,
        template: Option<String>,
        ring: &Ring,
        summary: bool,
        offset: u64,
        limit: usize,
    ) -> ExtractedRing {
        let body = if summary {
            ExtractedBody::Summary(extract_summary(ring))
        } else {
            let total = ring.entries.len() as u64;
            let start = offset.saturating_sub(ring.dropped).min(total) as usize;
            let entries: Vec<(CallEntry, bool)> = ring
                .entries
                .iter()
                .skip(start)
                .take(limit)
                .cloned()
                .collect();
            let end = start + entries.len();
            ExtractedBody::Calls {
                entries,
                next_offset: ((end as u64) < total).then(|| ring.dropped + end as u64),
                // The client asked past what the ring still holds.
                gap: offset < ring.dropped,
            }
        };
        ExtractedRing {
            template,
            dropped: ring.dropped,
            body,
        }
    }

    /// Render rings as the `call_log` tool answers them: every ring's summary
    /// without `template`, one ring's calls (or summary) with it. An unknown
    /// template is an empty ring, not an error: it may simply not have been
    /// called yet. Test seam over [`extract`](Self::extract) plus
    /// [`render_log`], which is what the session serves with.
    #[cfg(test)]
    pub(crate) fn view(
        &self,
        template: Option<&str>,
        summary: bool,
        offset: u64,
        limit: usize,
    ) -> Value {
        render_log(&self.extract(template, summary, offset, limit))
    }
}

/// The key with the oldest last append outside `exclude`, for eviction past
/// [`MAX_TEMPLATES`]. Excluding the batch being recorded is what keeps a call
/// from evicting a ring it is about to write.
fn oldest_key_excluding(rings: &HashMap<String, Ring>, exclude: &[String]) -> Option<String> {
    rings
        .iter()
        .filter(|(key, _)| !exclude.contains(key))
        .min_by_key(|(_, ring)| ring.last)
        .map(|(key, _)| key.clone())
}

/// Canonicalise an RRID spelling and cap its length, so spellings never split
/// rings and no string grows the log.
fn canon_key(raw: &str) -> String {
    let capped: String = raw.chars().take(MAX_KEY_LEN).collect();
    let canon = mtui_core::template_scope::canonical_template_name(&capped);
    canon.chars().take(MAX_KEY_LEN).collect()
}

/// `ms` since the epoch as RFC 3339 UTC with milliseconds, the shape
/// `started_utc()` uses.
pub(crate) fn utc_millis(ms: u64) -> String {
    use std::time::{Duration, UNIX_EPOCH};

    DateTime::<Utc>::from(UNIX_EPOCH + Duration::from_millis(ms))
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// One ring's owned copy: per-tool totals for a summary, or an absolute page
/// of its calls.
pub(crate) struct ExtractedRing {
    template: Option<String>,
    dropped: u64,
    body: ExtractedBody,
}

pub(crate) enum ExtractedBody {
    Calls {
        entries: Vec<(CallEntry, bool)>,
        next_offset: Option<u64>,
        /// The requested offset was already dropped: the page starts at the
        /// oldest kept call instead.
        gap: bool,
    },
    Summary(Vec<SummaryRow>),
}

/// One tool's incremental totals, copied out for rendering.
pub(crate) struct SummaryRow {
    tool: String,
    live: ToolLive,
    jobs: ToolJobs,
}

pub(crate) struct Extracted {
    rings: Vec<ExtractedRing>,
    evicted: u64,
}

/// The ring's per-tool incremental totals, copied out for rendering.
fn extract_summary(ring: &Ring) -> Vec<SummaryRow> {
    let mut names: Vec<&String> = ring.live.keys().chain(ring.jobs.keys()).collect();
    names.sort();
    names.dedup();
    names
        .into_iter()
        .map(|name| SummaryRow {
            tool: name.clone(),
            live: ring.live.get(name).copied().unwrap_or_default(),
            jobs: ring.jobs.get(name).copied().unwrap_or_default(),
        })
        .collect()
}

/// Per-tool sums: foreground `calls` and friends, the `fanout` copy count,
/// and background terminal entries under `jobs` (count and duration only, so
/// they never double the foreground sums).
fn render_summary(rows: &[SummaryRow]) -> Value {
    let mut obj = Map::new();
    for row in rows {
        let (live, jobs) = (row.live, row.jobs);
        obj.insert(
            row.tool.clone(),
            json!({
                "calls": live.calls,
                "refused": live.refused,
                "errors": live.errors,
                "duration_ms": live.duration_ms,
                "queued_ms": live.queued_ms,
                "result_bytes": live.result_bytes,
                "fanout": live.fanout,
                "jobs": {
                    "calls": jobs.calls,
                    "duration_ms": jobs.duration_ms,
                    "queued_ms": jobs.queued_ms,
                },
            }),
        );
    }
    Value::Object(obj)
}

pub(crate) fn render_log(extracted: &Extracted) -> Value {
    let rings: Vec<Value> = extracted
        .rings
        .iter()
        .map(|ring| {
            let mut obj = Map::new();
            obj.insert(
                "template".to_owned(),
                ring.template.clone().map_or(Value::Null, Value::String),
            );
            obj.insert("dropped".to_owned(), json!(ring.dropped));
            match &ring.body {
                ExtractedBody::Calls {
                    entries,
                    next_offset,
                    gap,
                } => {
                    obj.insert(
                        "calls".to_owned(),
                        Value::Array(
                            entries
                                .iter()
                                .map(|(entry, fanout)| entry_view(entry, *fanout))
                                .collect(),
                        ),
                    );
                    if let Some(next) = next_offset {
                        obj.insert("next_offset".to_owned(), json!(next));
                    }
                    if *gap {
                        obj.insert("gap".to_owned(), Value::Bool(true));
                    }
                }
                ExtractedBody::Summary(rows) => {
                    obj.insert("by_tool".to_owned(), render_summary(rows));
                }
            }
            Value::Object(obj)
        })
        .collect();
    json!({"templates": rings, "evicted_templates": extracted.evicted})
}

fn entry_view(entry: &CallEntry, fanout: bool) -> Value {
    let mut obj = Map::new();
    obj.insert("tool".to_owned(), Value::String(entry.tool.clone()));
    obj.insert(
        "started".to_owned(),
        Value::String(utc_millis(entry.started_ms)),
    );
    obj.insert("duration_ms".to_owned(), json!(entry.duration_ms));
    obj.insert("queued_ms".to_owned(), json!(entry.queued_ms));
    obj.insert(
        "result_bytes".to_owned(),
        entry.result_bytes.map_or(Value::Null, |n| json!(n)),
    );
    obj.insert("refused".to_owned(), Value::Bool(entry.refused));
    obj.insert(
        "outcome".to_owned(),
        Value::String(entry.outcome.to_owned()),
    );
    if fanout {
        obj.insert("fanout".to_owned(), Value::Bool(true));
    }
    if entry.terminal {
        obj.insert("terminal".to_owned(), Value::Bool(true));
    }
    if let Some(job_id) = &entry.job_id {
        obj.insert("job_id".to_owned(), Value::String(job_id.clone()));
    }
    Value::Object(obj)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(tool: &str) -> CallEntry {
        CallEntry {
            tool: tool.to_owned(),
            started_ms: 1_797_071_467_412,
            duration_ms: 10,
            queued_ms: 0,
            result_bytes: Some(100),
            refused: false,
            outcome: "ok",
            job_id: None,
            terminal: false,
        }
    }

    fn kwargs(template: Option<&str>) -> Map<String, Value> {
        let mut map = Map::new();
        if let Some(t) = template {
            map.insert("template".to_owned(), Value::String(t.to_owned()));
        }
        map
    }

    fn log() -> CallLog {
        CallLog::default()
    }

    /// Kills: no cap, `dropped` not counted, or the newest dropped.
    #[test]
    fn ring_drops_oldest_and_counts() {
        let mut log = log();
        for n in 0..=PER_TEMPLATE {
            let mut e = entry("run");
            e.duration_ms = n as u64;
            log.record(&["A".to_owned()], e, false);
        }
        let ring = &log.rings["A"];
        assert_eq!(ring.entries.len(), PER_TEMPLATE);
        assert_eq!(ring.dropped, 1);
        assert_eq!(
            ring.entries[0].0.duration_ms, 1,
            "the oldest goes, not the newest"
        );
        assert_eq!(
            ring.entries[PER_TEMPLATE - 1].0.duration_ms,
            PER_TEMPLATE as u64
        );
        // The totals follow the drop: the summary counts the kept calls.
        let out = log.view(Some("A"), true, 0, 10);
        assert_eq!(out["templates"][0]["by_tool"]["run"]["calls"], PER_TEMPLATE);
    }

    /// Kills: a background job's queue time left out of a template's total.
    #[test]
    fn a_templates_queue_time_counts_calls_and_jobs() {
        let mut log = log();
        let mut call = entry("run");
        call.queued_ms = 5000;
        log.record(&["A".to_owned()], call, false);
        let mut job = entry("run");
        job.terminal = true;
        job.job_id = Some("run-1".to_owned());
        job.queued_ms = 700;
        log.record(&["A".to_owned()], job, false);

        assert_eq!(log.queued_ms("A"), 5700);
        assert_eq!(log.queued_ms("B"), 0);
    }

    /// Kills: `queued_ms` missing from a sum, from an entry, or kept in the
    /// sums after its entry is dropped.
    #[test]
    fn queued_ms_is_summed_and_leaves_with_its_entry() {
        let mut log = log();
        let mut first = entry("run");
        first.queued_ms = 5000;
        log.record(&["A".to_owned()], first, false);
        let mut terminal = entry("run");
        terminal.terminal = true;
        terminal.job_id = Some("run-1".to_owned());
        terminal.queued_ms = 700;
        log.record(&["A".to_owned()], terminal, false);

        let calls = log.view(Some("A"), false, 0, 10);
        assert_eq!(calls["templates"][0]["calls"][0]["queued_ms"], 5000);
        assert_eq!(calls["templates"][0]["calls"][1]["queued_ms"], 700);
        let by_tool = log.view(Some("A"), true, 0, 10)["templates"][0]["by_tool"]["run"].clone();
        assert_eq!(by_tool["queued_ms"], 5000, "{by_tool}");
        assert_eq!(by_tool["jobs"]["queued_ms"], 700, "{by_tool}");

        for _ in 0..PER_TEMPLATE {
            let mut e = entry("run");
            e.queued_ms = 1;
            log.record(&["A".to_owned()], e, false);
        }
        let by_tool = log.view(Some("A"), true, 0, 10)["templates"][0]["by_tool"]["run"].clone();
        assert_eq!(by_tool["queued_ms"], PER_TEMPLATE, "{by_tool}");
        assert_eq!(by_tool["jobs"]["queued_ms"], 0, "{by_tool}");
    }

    /// Kills: evicting by insertion order, or no cap at all.
    #[test]
    fn evicts_least_recently_appended_template() {
        let mut log = log();
        for n in 0..MAX_TEMPLATES {
            log.record(&[format!("t{n:02}")], entry("run"), false);
        }
        log.record(&["t00".to_owned()], entry("run"), false);
        log.record(&["new".to_owned()], entry("run"), false);
        assert!(!log.rings.contains_key("t01"), "t01 went quiet first");
        assert!(log.rings.contains_key("t00"), "re-appended t00 stays");
        assert!(log.rings.contains_key("new"));
        assert_eq!(log.evicted, 1);
    }

    /// Kills: a batch evicting a ring it is about to write. The batch's keys
    /// are touched first, so `[new, lru]` at the cap evicts the oldest
    /// non-batch ring and `lru` survives.
    #[test]
    fn batch_keys_survive_eviction() {
        let mut log = log();
        for n in 0..MAX_TEMPLATES {
            log.record(&[format!("t{n:02}")], entry("run"), false);
        }
        log.record(&["new".to_owned(), "t00".to_owned()], entry("run"), true);
        assert!(log.rings.contains_key("t00"), "the batch's lru survives");
        assert!(log.rings.contains_key("new"));
        assert!(
            !log.rings.contains_key("t01"),
            "a non-batch ring goes instead"
        );
        assert_eq!(log.evicted, 1);
        // The touch refreshes the batch's rings: a later eviction takes the
        // oldest non-batch ring, not the batch's lru.
        log.record(&["new2".to_owned()], entry("run"), false);
        assert!(
            log.rings.contains_key("t00"),
            "the touched lru survives again"
        );
        assert!(!log.rings.contains_key("t02"));
        assert_eq!(log.evicted, 2);
        let out = log.view(Some("t00"), false, 0, 10);
        let t00 = out["templates"][0]["calls"].as_array().expect("calls");
        assert_eq!(t00.len(), 2, "the batch appends its copy: {t00:?}");
        assert!(t00[1]["fanout"] == true);
    }

    /// Kills: the flag set on single-key entries, or missing on copies.
    #[test]
    fn fanout_copies_are_marked() {
        let mut log = log();
        log.record(&["A".to_owned(), "B".to_owned()], entry("run"), true);
        log.record(&["A".to_owned()], entry("whoami"), false);
        let out = log.view(Some("A"), false, 0, 10);
        let calls = out["templates"][0]["calls"].as_array().expect("calls");
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0]["fanout"], Value::Bool(true));
        assert!(
            calls[1].get("fanout").is_none(),
            "single-key entries carry no flag"
        );
        let other = log.view(Some("B"), false, 0, 10);
        assert_eq!(
            other["templates"][0]["calls"][0]["fanout"],
            Value::Bool(true)
        );
    }

    /// Kills: the kwarg overriding a resolved scope, an unrefused call filed
    /// by kwarg, or unscoped calls dropped. The kwarg fallback serves refused
    /// calls only, and only onto a ring that already exists. Scope keys need
    /// a ring or a loaded template, else they stay unscoped.
    #[test]
    fn keys_for_prefers_scope_then_refused_kwarg() {
        let mut log = log();
        let empty: &[String] = &[];
        log.record(&["A".to_owned()], entry("run"), false);
        assert_eq!(
            log.keys_for(&CallScope::None, &kwargs(Some("X")), true, Some(empty)),
            Vec::<String>::new(),
            "an unknown ring is never opened by kwarg"
        );
        assert_eq!(
            log.keys_for(&CallScope::None, &kwargs(Some("A")), false, Some(empty)),
            Vec::<String>::new(),
            "a call that ran never files by kwarg"
        );
        assert_eq!(
            log.keys_for(&CallScope::None, &kwargs(Some("A")), true, Some(empty)),
            vec!["A".to_owned()],
            "a refused call rejoins its ring"
        );
        assert_eq!(
            log.keys_for(
                &CallScope::Templates(vec!["A".to_owned()]),
                &kwargs(Some("X")),
                false,
                Some(empty),
            ),
            vec!["A".to_owned()],
            "a resolved scope wins over the kwarg"
        );
        assert!(
            log.keys_for(&CallScope::None, &kwargs(None), true, Some(empty))
                .is_empty()
        );
        // Short spellings canonicalise onto the same ring.
        assert_eq!(
            log.keys_for(
                &CallScope::None,
                &kwargs(Some("S:M:1:1")),
                true,
                Some(empty)
            ),
            Vec::<String>::new(),
            "no S:M:1:1 ring exists yet"
        );
        log.record(&["SUSE:Maintenance:1:1".to_owned()], entry("run"), false);
        assert_eq!(
            log.keys_for(
                &CallScope::None,
                &kwargs(Some("S:M:1:1")),
                true,
                Some(empty)
            ),
            vec!["SUSE:Maintenance:1:1".to_owned()]
        );
        assert_eq!(
            log.keys_for(
                &CallScope::Templates(vec!["S:M:1:1".to_owned()]),
                &kwargs(None),
                false,
                Some(empty),
            ),
            vec!["SUSE:Maintenance:1:1".to_owned()]
        );
        // An Unloaded key needs a parseable RRID and a ring or a loaded
        // template; anything else stays unscoped.
        assert!(
            log.keys_for(
                &CallScope::Unloaded("junk".to_owned()),
                &kwargs(None),
                false,
                Some(empty),
            )
            .is_empty()
        );
        assert_eq!(
            log.keys_for(
                &CallScope::Unloaded("SUSE:Maintenance:1:1".to_owned()),
                &kwargs(None),
                false,
                Some(empty),
            ),
            vec!["SUSE:Maintenance:1:1".to_owned()],
            "a ring that exists is filed"
        );
        let loaded = ["SUSE:Maintenance:9:9".to_owned()];
        assert_eq!(
            log.keys_for(
                &CallScope::Unloaded("S:M:9:9".to_owned()),
                &kwargs(None),
                false,
                Some(&loaded),
            ),
            vec!["SUSE:Maintenance:9:9".to_owned()],
            "a loaded template is filed without a ring yet"
        );
        assert!(
            log.keys_for(
                &CallScope::Unloaded("S:M:9:9".to_owned()),
                &kwargs(None),
                false,
                Some(empty),
            )
            .is_empty(),
            "neither ring nor loaded template stays unscoped"
        );
        // A scope key that is neither a ring nor loaded opens nothing.
        assert!(
            log.keys_for(
                &CallScope::Templates(vec!["SUSE:Maintenance:9:9".to_owned()]),
                &kwargs(None),
                true,
                Some(empty),
            )
            .is_empty()
        );
        // 64 junk names evict nothing and ring nothing.
        let rings_before = log.rings.len();
        for n in 0..64 {
            let keys = log.keys_for(
                &CallScope::None,
                &kwargs(Some(&format!("junk{n}"))),
                true,
                Some(empty),
            );
            assert!(keys.is_empty(), "junk opens no ring");
            log.record(&keys, entry("run"), false);
        }
        assert_eq!(log.evicted, 0);
        assert_eq!(log.rings.len(), rings_before);
        assert_eq!(log.unscoped.entries.len(), 64);
    }

    /// Kills: a long key splitting rings. Keys are capped, so a 10 KB
    /// spelling lands on one capped key.
    #[test]
    fn keys_are_capped() {
        let long = "A".repeat(10_000);
        assert!(canon_key(&long).chars().count() <= MAX_KEY_LEN);
        let mut log = log();
        log.record(std::slice::from_ref(&long), entry("run"), false);
        assert_eq!(log.rings.len(), 1);
        let out = log.view(Some(&long), false, 0, 10);
        assert_eq!(
            out["templates"][0]["calls"]
                .as_array()
                .expect("calls")
                .len(),
            1
        );
        assert!(
            out["templates"][0]["template"]
                .as_str()
                .expect("key")
                .chars()
                .count()
                <= MAX_KEY_LEN
        );
    }

    /// Kills: counting refused as ok, or averaging instead of summing. The
    /// `jobs` bucket counts terminal entries separately, and `fanout` counts
    /// the marked copies.
    #[test]
    fn summary_sums_per_tool() {
        let mut log = log();
        let mut ok = entry("report_check");
        ok.duration_ms = 10;
        ok.result_bytes = Some(100);
        let mut slow = entry("report_check");
        slow.duration_ms = 20;
        slow.result_bytes = Some(200);
        let mut refused = entry("report_check");
        refused.refused = true;
        refused.outcome = "error";
        refused.duration_ms = 5;
        refused.result_bytes = None;
        let mut terminal = entry("report_check");
        terminal.terminal = true;
        terminal.duration_ms = 50;
        terminal.result_bytes = None;
        terminal.job_id = Some("run-1.x".to_owned());
        for e in [ok, slow, refused] {
            log.record(&["A".to_owned()], e, false);
        }
        log.record(&["A".to_owned(), "B".to_owned()], terminal, true);
        let out = log.view(Some("A"), true, 0, 10);
        let sum = &out["templates"][0]["by_tool"]["report_check"];
        assert_eq!(sum["calls"], 3, "terminal entries are not calls: {sum}");
        assert_eq!(sum["refused"], 1);
        assert_eq!(sum["errors"], 1);
        assert_eq!(
            sum["duration_ms"], 35,
            "terminal durations are not summed: {sum}"
        );
        assert_eq!(sum["result_bytes"], 300);
        assert_eq!(sum["fanout"], 1);
        assert_eq!(sum["jobs"]["calls"], 1);
        assert_eq!(sum["jobs"]["duration_ms"], 50);
    }

    /// Kills: an off-by-one window, or `next_offset` always (or never)
    /// present. Offsets are absolute (`dropped + index`), so paging a wrapped
    /// ring continues where it left off.
    #[test]
    fn paging_is_absolute() {
        let mut log = log();
        for n in 0..(PER_TEMPLATE + 5) {
            let mut e = entry("run");
            e.duration_ms = n as u64;
            log.record(&["A".to_owned()], e, false);
        }
        assert_eq!(log.rings["A"].dropped, 5);
        let page = log.view(Some("A"), false, (PER_TEMPLATE + 2) as u64, 2);
        let calls = page["templates"][0]["calls"].as_array().expect("calls");
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0]["duration_ms"], PER_TEMPLATE as u64 + 2);
        assert_eq!(calls[1]["duration_ms"], PER_TEMPLATE as u64 + 3);
        assert_eq!(
            page["templates"][0]["next_offset"],
            (PER_TEMPLATE + 4) as u64
        );
        let last = log.view(Some("A"), false, (PER_TEMPLATE + 4) as u64, 10);
        assert_eq!(
            last["templates"][0]["calls"]
                .as_array()
                .expect("calls")
                .len(),
            1
        );
        assert!(last["templates"][0].get("next_offset").is_none());
        let stale = log.view(Some("A"), false, 0, 2);
        assert_eq!(
            stale["templates"][0]["calls"][0]["duration_ms"], 5,
            "a stale offset clamps to the oldest kept entry"
        );
        assert_eq!(stale["templates"][0]["next_offset"], 7);
        assert_eq!(stale["templates"][0]["gap"], true);
        assert!(page["templates"][0].get("gap").is_none());
        let unknown = log.view(Some("ZZZ"), false, 0, 10);
        assert_eq!(unknown["templates"][0]["template"], "ZZZ");
        assert!(
            unknown["templates"][0]["calls"]
                .as_array()
                .expect("calls")
                .is_empty()
        );
    }

    /// Kills a dropped tool's totals surviving in the summary, and a dropped
    /// terminal entry surviving in `jobs`. The totals decrement on eviction
    /// and zeroed tools are removed.
    #[test]
    fn evicted_entries_leave_no_totals() {
        let mut ring = Ring::default();
        for _ in 0..PER_TEMPLATE {
            ring.push(entry("aaa"), false);
        }
        for _ in 0..PER_TEMPLATE {
            ring.push(entry("bbb"), false);
        }
        assert_eq!(ring.dropped, PER_TEMPLATE as u64);
        assert!(!ring.live.contains_key("aaa"), "dropped tools are removed");
        assert_eq!(ring.live["bbb"].calls as usize, PER_TEMPLATE);

        let mut ring = Ring::default();
        let mut terminal = entry("run");
        terminal.terminal = true;
        terminal.duration_ms = 50;
        ring.push(terminal, true);
        assert_eq!(ring.live["run"].fanout, 1);
        assert_eq!(ring.jobs["run"].calls, 1);
        for _ in 0..PER_TEMPLATE {
            ring.push(entry("run"), false);
        }
        assert_eq!(ring.dropped, 1);
        assert!(
            !ring.jobs.contains_key("run"),
            "the evicted terminal leaves no jobs bucket"
        );
        assert_eq!(ring.live["run"].fanout, 0);
    }

    /// Kills the unscoped ring missing from the untemplated view, or rings out
    /// of order.
    #[test]
    fn untemplated_view_lists_every_ring() {
        let mut log = log();
        log.record(&["B".to_owned()], entry("run"), false);
        log.record(&["A".to_owned()], entry("whoami"), false);
        log.record(&[], entry("whoami"), false);
        let out = log.view(None, false, 0, 10);
        let rings = out["templates"].as_array().expect("rings");
        assert_eq!(rings.len(), 3, "{rings:?}");
        assert_eq!(rings[0]["template"], "A");
        assert_eq!(rings[1]["template"], "B");
        assert!(rings[2]["template"].is_null());
        assert_eq!(rings[0]["by_tool"]["whoami"]["calls"], 1);
        assert_eq!(rings[2]["by_tool"]["whoami"]["calls"], 1);
    }

    /// Kills growing past the cap: when every ring is in the batch, so no
    /// non-batch ring can be evicted, the new keys' entries are filed
    /// unscoped instead.
    #[test]
    fn full_cap_files_an_oversized_batch_unscoped() {
        let mut log = log();
        for n in 0..MAX_TEMPLATES {
            log.record(&[format!("t{n:02}")], entry("run"), false);
        }
        let mut batch: Vec<String> = (0..MAX_TEMPLATES).map(|n| format!("t{n:02}")).collect();
        batch.extend((0..6).map(|n| format!("new{n}")));
        log.record(&batch, entry("run"), true);
        assert_eq!(log.rings.len(), MAX_TEMPLATES);
        assert_eq!(log.evicted, 0);
        assert_eq!(log.unscoped.entries.len(), 6);
    }

    /// Kills: `Secs` formatting, or a `+00:00` offset.
    #[test]
    fn utc_millis_is_rfc3339_z_millis() {
        assert_eq!(utc_millis(1_797_071_467_412), "2026-12-12T10:31:07.412Z");
    }
}
