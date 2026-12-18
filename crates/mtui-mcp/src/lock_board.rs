//! Who holds and who waits on a session's registry gate and per-template
//! locks, readable without taking either.
//!
//! Every lock request an [`McpSession`](crate::session::McpSession) serves
//! opens a [`Ticket`] on its [`LockBoard`] and moves it through the waits it
//! makes; dropping the ticket (with the lock it describes) removes it. The
//! board backs `session_info`'s `locks` view and the slow-wait WARN line.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use mtui_core::commands::support::one_line;
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::util::lock_unpoisoned;

/// How long a lock wait runs before it is logged at WARN with the holders.
pub(crate) const LOCK_WAIT_WARN: Duration = Duration::from_secs(30);

/// How long an exclusive call polls for the gate before it is refused.
pub(crate) const GATE_EXCLUSIVE_WAIT: Duration = Duration::from_secs(60);

/// First and longest pause between an exclusive call's polls of the gate.
pub(crate) const EXCLUSIVE_POLL_MIN: Duration = Duration::from_millis(50);
pub(crate) const EXCLUSIVE_POLL_MAX: Duration = Duration::from_millis(500);

/// Longest RRID or tool name a view or log line repeats.
const NAME_LIMIT: usize = 120;

/// Most holders a log line or refusal names before summarising the rest.
const HOLDERS_LISTED: usize = 5;

tokio::task_local! {
    static CALLER: Caller;
}

/// What a lock request is made for, as the lock view names it.
#[derive(Clone, Debug, Default)]
pub(crate) struct Caller {
    /// The tool or command name; empty when the request came from no tool.
    pub(crate) tool: String,
    /// The background job the request runs for.
    pub(crate) job: Option<String>,
    /// Milliseconds its requests waited to hold their locks, shared by clones.
    pub(crate) queued: Arc<AtomicU64>,
}

impl Caller {
    /// A foreground call of `tool`.
    pub(crate) fn tool(tool: &str) -> Self {
        Self {
            tool: tool.to_owned(),
            ..Self::default()
        }
    }

    /// Runs `fut` with `self` as the caller its lock requests are filed under.
    pub(crate) async fn scope<F: Future>(self, fut: F) -> F::Output {
        CALLER.scope(self, fut).await
    }

    /// The caller of the running task, or an unnamed one.
    pub(crate) fn current() -> Self {
        CALLER.try_with(Clone::clone).unwrap_or_default()
    }

    /// The current caller, naming `tool` unless the task already names one.
    pub(crate) fn current_or(tool: &str) -> Self {
        let mut caller = Self::current();
        if caller.tool.is_empty() {
            tool.clone_into(&mut caller.tool);
        }
        caller
    }
}

/// The mode a request holds (or wants) the registry gate in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GateMode {
    Shared,
    Exclusive,
}

impl GateMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::Exclusive => "exclusive",
        }
    }
}

/// How far a request got.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    /// Waiting for the canonical session mutex to resolve which locks it
    /// needs; holds nothing and has no gate mode or RRID yet.
    WaitingResolve,
    /// Waiting for its template's per-RRID lock.
    WaitingTemplate,
    /// Waiting for the registry gate.
    WaitingGate,
    /// Holding its locks, waiting for the canonical session mutex to check
    /// that its scope still stands.
    WaitingSession,
    /// Holds everything it asked for.
    Holding,
}

impl Phase {
    fn as_str(self) -> &'static str {
        match self {
            Self::WaitingResolve => "waiting_resolve",
            Self::WaitingTemplate => "waiting_template",
            Self::WaitingGate => "waiting_gate",
            Self::WaitingSession => "waiting_session",
            Self::Holding => "holding",
        }
    }
}

struct Claim {
    caller: Caller,
    /// The templates whose locks it waits for or holds.
    rrids: Vec<String>,
    /// The templates whose locks it holds while it waits for `rrids`.
    taken: Vec<String>,
    /// `None` until the request is resolved.
    gate: Option<GateMode>,
    phase: Phase,
    started: Instant,
    started_ms: u64,
    /// When it took the registry gate; `None` while it does not hold it.
    held: Option<Instant>,
    /// Its wait is already added to the caller's `queued`.
    counted: bool,
    /// Shared, it holds back for exclusive requests filed before it; a
    /// release is exempt, so it never strands a host lock behind them.
    yields: bool,
}

impl Claim {
    /// Adds the wait since the request was filed to its caller's `queued`, once.
    fn count_queued(&mut self) {
        if !self.counted {
            self.counted = true;
            let waited = self.started.elapsed().as_millis();
            self.caller
                .queued
                .fetch_add(u64::try_from(waited).unwrap_or(u64::MAX), Ordering::Relaxed);
        }
    }

    /// Holds its template's lock: taken before the gate, so from `WaitingGate` on.
    fn holds_template(&self) -> bool {
        self.gate == Some(GateMode::Shared) && self.phase != Phase::WaitingTemplate
    }

    /// Waits for the registry gate in exclusive mode.
    fn waits_exclusive(&self) -> bool {
        self.gate == Some(GateMode::Exclusive) && self.phase == Phase::WaitingGate
    }

    /// Holds the registry gate (shared or exclusive).
    fn holds_gate(&self) -> bool {
        self.gate.is_some() && matches!(self.phase, Phase::WaitingSession | Phase::Holding)
    }

    /// Waits for or holds `rrid`'s template lock.
    fn names(&self, rrid: Option<&str>) -> bool {
        self.rrids.iter().any(|r| Some(r.as_str()) == rrid)
    }

    /// Holds `rrid`'s template lock.
    fn holds_template_of(&self, rrid: Option<&str>) -> bool {
        (self.holds_template() && self.names(rrid))
            || self.taken.iter().any(|r| Some(r.as_str()) == rrid)
    }

    fn describe(&self, now: Instant) -> String {
        let mut out = if self.caller.tool.is_empty() {
            "an unnamed call".to_owned()
        } else {
            one_line(&self.caller.tool, Some(NAME_LIMIT))
        };
        let mut extra = Vec::new();
        if !self.taken.is_empty() || !self.rrids.is_empty() {
            let names = [self.taken.as_slice(), &self.rrids].concat().join(", ");
            extra.push(one_line(&names, Some(NAME_LIMIT)));
        }
        if let Some(job) = &self.caller.job {
            extra.push(format!("job {}", one_line(job, Some(NAME_LIMIT))));
        }
        extra.push(format!(
            "{} {}s",
            self.phase.as_str(),
            now.saturating_duration_since(self.held.unwrap_or(self.started))
                .as_secs()
        ));
        let _ = write!(out, " ({})", extra.join(", "));
        out
    }
}

/// A session's live lock requests.
#[derive(Clone, Default)]
pub(crate) struct LockBoard {
    claims: Arc<StdMutex<BTreeMap<u64, Claim>>>,
    next: Arc<AtomicU64>,
    /// Notified on every ticket drop, for [`yield_to_exclusive`](Self::yield_to_exclusive).
    changed: Arc<Notify>,
}

impl LockBoard {
    /// Files a request by `caller` for `gate`, plus `rrid`'s lock when given.
    pub(crate) fn open(&self, caller: Caller, rrid: Option<&str>, gate: GateMode) -> Ticket {
        let ticket = self.open_resolving(caller);
        ticket.retarget(rrid, gate);
        ticket
    }

    /// Files a request by `caller` that has yet to resolve which locks it needs.
    pub(crate) fn open_resolving(&self, caller: Caller) -> Ticket {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        lock_unpoisoned(&self.claims).insert(
            id,
            Claim {
                caller,
                rrids: Vec::new(),
                taken: Vec::new(),
                gate: None,
                phase: Phase::WaitingResolve,
                started: Instant::now(),
                started_ms: crate::audit::now_millis(),
                held: None,
                counted: false,
                yields: true,
            },
        );
        Ticket {
            board: self.clone(),
            id,
        }
    }

    /// Every live request, oldest first, as `session_info` reports it.
    pub(crate) fn view(&self) -> Value {
        let now = Instant::now();
        let claims = lock_unpoisoned(&self.claims);
        Value::Array(
            claims
                .values()
                .flat_map(|c| {
                    let taken = c.taken.iter().map(|r| (Some(r.as_str()), Phase::Holding));
                    let rrids: Vec<(Option<&str>, Phase)> = if c.rrids.is_empty() {
                        vec![(None, c.phase)]
                    } else {
                        c.rrids
                            .iter()
                            .map(|r| (Some(r.as_str()), c.phase))
                            .collect()
                    };
                    taken.chain(rrids).map(move |(rrid, phase)| {
                        json!({
                            "tool": one_line(&c.caller.tool, Some(NAME_LIMIT)),
                            "rrid": rrid.map(|r| one_line(r, Some(NAME_LIMIT))),
                            "job": c.caller.job,
                            "gate": c.gate.map(GateMode::as_str),
                            "state": phase.as_str(),
                            "started_ms": c.started_ms,
                            "elapsed_s": now.saturating_duration_since(c.started).as_secs(),
                        })
                    })
                })
                .collect(),
        )
    }

    /// The exclusive requests waiting for the gate, oldest first.
    pub(crate) fn waiting_exclusive(&self) -> Value {
        let now = Instant::now();
        let claims = lock_unpoisoned(&self.claims);
        Value::Array(
            claims
                .values()
                .filter(|c| c.waits_exclusive())
                .map(|c| {
                    json!({
                        "tool": one_line(&c.caller.tool, Some(NAME_LIMIT)),
                        "rrid": c.rrids.first().map(|r| one_line(r, Some(NAME_LIMIT))),
                        "job": c.caller.job.as_deref().map(|j| one_line(j, Some(NAME_LIMIT))),
                        "waited_s": now.saturating_duration_since(c.started).as_secs(),
                    })
                })
                .collect(),
        )
    }

    /// Waits while an exclusive request filed before claim `own` waits for
    /// the gate, for at most [`GATE_EXCLUSIVE_WAIT`].
    pub(crate) async fn yield_to_exclusive(&self, own: u64) {
        let yielded = async {
            loop {
                let changed = self.changed.notified();
                let ahead = exclusive_ahead(&lock_unpoisoned(&self.claims), own)
                    .next()
                    .is_some();
                if !ahead {
                    return;
                }
                changed.await;
            }
        };
        let _ = tokio::time::timeout(GATE_EXCLUSIVE_WAIT, yielded).await;
    }

    /// The holders a request in `phase` on `rrid` waits behind, described.
    fn holders(&self, own: u64, phase: Phase, rrid: Option<&str>) -> String {
        if phase == Phase::WaitingGate {
            let claims = lock_unpoisoned(&self.claims);
            if let Some(ahead) = describe(exclusive_ahead(&claims, own)) {
                return format!("the exclusive calls it lets go first: {ahead}");
            }
        }
        self.describe_holding(own, |c| {
            if phase == Phase::WaitingTemplate {
                c.holds_template_of(rrid)
            } else {
                c.holds_gate()
            }
        })
        .unwrap_or_else(|| "no tracked call".to_owned())
    }

    /// The background jobs holding the gate, other than claim `own`, or `None`.
    pub(crate) fn job_holders(&self, own: u64) -> Option<String> {
        self.describe_holding(own, |c| c.holds_gate() && c.caller.job.is_some())
    }

    /// The foreground calls on the board, holding or waiting, or `None`.
    pub(crate) fn foreground_holders(&self) -> Option<String> {
        self.describe_holding(u64::MAX, |c| c.caller.job.is_none())
    }

    /// Every request holding the gate, or `None`.
    pub(crate) fn gate_holders(&self) -> Option<String> {
        self.describe_holding(u64::MAX, Claim::holds_gate)
    }

    /// The calls other than claim `own` holding `rrid`'s template lock, or
    /// `None` when the board knows of none.
    pub(crate) fn template_holders(&self, rrid: &str, own: Option<u64>) -> Option<String> {
        self.describe_holding(own.unwrap_or(u64::MAX), |c| c.holds_template_of(Some(rrid)))
    }

    /// The claims other than `own` that `keep` selects, described and
    /// capped at [`HOLDERS_LISTED`], or `None` when there are none.
    fn describe_holding(&self, own: u64, keep: impl Fn(&Claim) -> bool) -> Option<String> {
        let claims = lock_unpoisoned(&self.claims);
        describe(
            claims
                .iter()
                .filter(|(id, c)| **id != own && keep(c))
                .map(|(_, c)| c),
        )
    }

    fn with<R>(&self, id: u64, f: impl FnOnce(&mut Claim) -> R) -> Option<R> {
        lock_unpoisoned(&self.claims).get_mut(&id).map(f)
    }
}

/// The exclusive requests filed before claim `own` and still waiting for
/// the gate, when `own` is a shared request that yields to them.
fn exclusive_ahead(claims: &BTreeMap<u64, Claim>, own: u64) -> impl Iterator<Item = &Claim> {
    let yields = claims
        .get(&own)
        .is_some_and(|c| c.yields && c.gate == Some(GateMode::Shared));
    claims
        .range(..own)
        .map(|(_, c)| c)
        .filter(move |c| yields && c.waits_exclusive())
}

/// `claims` described and capped at [`HOLDERS_LISTED`], or `None` when
/// there are none.
fn describe<'a>(claims: impl Iterator<Item = &'a Claim>) -> Option<String> {
    let now = Instant::now();
    let named: Vec<String> = claims.map(|c| c.describe(now)).collect();
    match named.len() {
        0 => None,
        n if n > HOLDERS_LISTED => Some(format!(
            "{} and {} more",
            named[..HOLDERS_LISTED].join("; "),
            n - HOLDERS_LISTED
        )),
        _ => Some(named.join("; ")),
    }
}

/// One filed request; dropping it removes the request from the board.
#[must_use = "dropping the ticket removes the request from the lock view"]
pub struct Ticket {
    board: LockBoard,
    id: u64,
}

impl Ticket {
    /// This request's id on its board.
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// Exempts the request from yielding to waiting exclusive requests.
    pub(crate) fn never_yield(&self) {
        self.board.with(self.id, |c| c.yields = false);
    }

    /// Records that the request moved on to `phase`; back to resolving drops
    /// its gate mode and RRID.
    pub(crate) fn advance(&self, phase: Phase) {
        self.board.with(self.id, |c| {
            c.phase = phase;
            if phase == Phase::Holding {
                c.count_queued();
            }
            if !c.holds_gate() {
                c.held = None;
            } else if c.held.is_none() {
                c.held = Some(Instant::now());
            }
            if phase == Phase::WaitingResolve {
                c.gate = None;
                c.rrids.clear();
                c.taken.clear();
            }
        });
    }

    /// Records the request as resolved to `gate`, plus `rrid`'s lock when
    /// given, waiting for the first of them and holding no template lock.
    pub(crate) fn retarget(&self, rrid: Option<&str>, gate: GateMode) {
        self.board.with(self.id, |c| {
            c.rrids = rrid.map(str::to_owned).into_iter().collect();
            c.taken.clear();
            c.gate = Some(gate);
            c.phase = if rrid.is_some() {
                Phase::WaitingTemplate
            } else {
                Phase::WaitingGate
            };
        });
    }

    /// Records the request as waiting for `rrid`'s template lock while it
    /// holds `taken`'s.
    pub(crate) fn wait_holding(&self, taken: &[String], rrid: &str) {
        self.retarget(Some(rrid), GateMode::Shared);
        self.board.with(self.id, |c| taken.clone_into(&mut c.taken));
    }

    /// Records the request as holding every one of `rrids`' template locks.
    pub(crate) fn hold_templates(&self, rrids: &[String]) {
        self.board.with(self.id, |c| {
            rrids.clone_into(&mut c.rrids);
            c.taken.clear();
        });
    }

    /// Awaits `fut` as this request's wait in `phase`, warning once if it runs
    /// past [`LOCK_WAIT_WARN`].
    pub(crate) async fn wait<F: Future>(&self, phase: Phase, fut: F) -> F::Output {
        self.advance(phase);
        let mut fut = std::pin::pin!(fut);
        tokio::select! {
            out = &mut fut => return out,
            () = tokio::time::sleep(LOCK_WAIT_WARN) => {}
        }
        let (waiter, rrid) = self
            .board
            .with(self.id, |c| {
                (c.describe(Instant::now()), c.rrids.first().cloned())
            })
            .unwrap_or_default();
        let what = match phase {
            Phase::WaitingTemplate => "its template's lock",
            Phase::WaitingResolve | Phase::WaitingSession => "the canonical session",
            _ => "the session's registry gate",
        };
        let holders = self.board.holders(self.id, phase, rrid.as_deref());
        tracing::warn!(
            "lock wait over {}s: {waiter} waits for {what}, held by: {holders}",
            LOCK_WAIT_WARN.as_secs()
        );
        fut.await
    }

    /// The holders this request waits behind, for a refusal.
    pub(crate) fn holders(&self, phase: Phase) -> String {
        let rrid = self
            .board
            .with(self.id, |c| c.rrids.first().cloned())
            .flatten();
        self.board.holders(self.id, phase, rrid.as_deref())
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if let Some(mut claim) = lock_unpoisoned(&self.board.claims).remove(&self.id) {
            claim.count_queued();
        }
        self.board.changed.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_poisoned_lock_board_is_still_usable() {
        let board = LockBoard::default();
        let poisoner = board.clone();
        std::thread::spawn(move || {
            let _held = poisoner.claims.lock().unwrap();
            panic!("poisoning the lock board");
        })
        .join()
        .expect_err("the thread panicked");
        assert!(board.claims.is_poisoned(), "fixture: poisoned");

        let ticket = Caller::tool("run")
            .scope(async { board.open(Caller::current(), Some("S:M:1:1"), GateMode::Shared) })
            .await;
        assert_eq!(board.view()[0]["tool"], "run");
        drop(ticket);
        assert_eq!(board.view(), json!([]));
    }

    /// While a shared request yields, its holders text names the exclusive
    /// request it lets go first, not the gate holders. Kills: the yield not
    /// named, a release or an exclusive request named as yielding, and a
    /// later exclusive request counted as ahead.
    #[test]
    fn a_yielding_request_names_the_exclusive_request_it_lets_go_first() {
        let board = LockBoard::default();
        let holder = board.open(Caller::tool("run"), Some("S:M:1:1"), GateMode::Shared);
        holder.advance(Phase::Holding);
        let unload = board.open(Caller::tool("unload"), None, GateMode::Exclusive);
        let shared = board.open(Caller::tool("list_hosts"), None, GateMode::Shared);
        let release = board.open(Caller::tool("job_cancel"), None, GateMode::Shared);
        release.never_yield();
        let setter = board.open(Caller::tool("set_timeout"), None, GateMode::Exclusive);

        let yielding = shared.holders(Phase::WaitingGate);
        assert!(
            yielding.starts_with("the exclusive calls it lets go first: unload ("),
            "{yielding}"
        );
        assert!(!yielding.contains("set_timeout"), "{yielding}");
        for ticket in [&release, &setter] {
            let text = ticket.holders(Phase::WaitingGate);
            assert!(text.starts_with("run ("), "{text}");
        }
        drop(unload);
        assert!(shared.holders(Phase::WaitingGate).starts_with("run ("));
    }

    /// Kills: `waiting_exclusive` leaving out the job a waiter runs for.
    #[test]
    fn waiting_exclusive_names_the_job() {
        let board = LockBoard::default();
        let job = Caller {
            tool: "unload".to_owned(),
            job: Some("7".to_owned()),
            ..Default::default()
        };
        let _t = board.open(job, None, GateMode::Exclusive);
        assert_eq!(board.waiting_exclusive()[0]["job"], "7");
    }

    #[test]
    fn waiting_exclusive_caps_an_over_long_tool_rrid_and_job() {
        let board = LockBoard::default();
        let long = "x".repeat(NAME_LIMIT * 3);
        let caller = Caller {
            tool: long.clone(),
            job: Some(long.clone()),
            ..Default::default()
        };
        let t = board.open(caller, Some(&long), GateMode::Exclusive);
        t.advance(Phase::WaitingGate);
        let view = board.waiting_exclusive();
        for key in ["tool", "rrid", "job"] {
            assert_eq!(view[0][key], one_line(&long, Some(NAME_LIMIT)), "{key}");
        }
    }

    #[tokio::test]
    async fn a_dropped_ticket_leaves_the_view() {
        let board = LockBoard::default();
        let t = Caller {
            tool: "run".to_owned(),
            job: Some("7".to_owned()),
            ..Default::default()
        }
        .scope(async { board.open(Caller::current(), Some("S:M:1:1"), GateMode::Shared) })
        .await;
        let view = board.view();
        assert_eq!(view[0]["tool"], "run");
        assert_eq!(view[0]["job"], "7");
        assert_eq!(view[0]["rrid"], "S:M:1:1");
        assert_eq!(view[0]["state"], "waiting_template");
        t.advance(Phase::Holding);
        assert_eq!(board.view()[0]["state"], "holding");
        drop(t);
        assert_eq!(board.view(), json!([]));
    }

    /// Kills: no count at all, a count on every move to `Holding`, a held
    /// request counted again when dropped, and a dropped wait never counted.
    #[tokio::test(start_paused = true)]
    async fn holding_counts_the_wait_once_and_a_dropped_wait_counts_too() {
        let board = LockBoard::default();
        let caller = Caller::tool("run");
        let queued = || caller.queued.load(Ordering::Relaxed);
        let t = board.open(caller.clone(), Some("S:M:1:1"), GateMode::Shared);
        tokio::time::advance(Duration::from_millis(250)).await;
        t.advance(Phase::Holding);
        assert_eq!(queued(), 250);
        tokio::time::advance(Duration::from_millis(1000)).await;
        t.advance(Phase::Holding);
        drop(t);
        assert_eq!(queued(), 250, "a held request counts only its wait");

        let refused = board.open(caller.clone(), None, GateMode::Exclusive);
        tokio::time::advance(Duration::from_millis(40)).await;
        drop(refused);
        assert_eq!(
            queued(),
            290,
            "a request dropped while waiting counts its wait"
        );
    }

    #[test]
    fn the_view_caps_an_over_long_tool_and_rrid() {
        let board = LockBoard::default();
        let long = "x".repeat(NAME_LIMIT * 3);
        let _t = board.open(Caller::tool(&long), Some(&long), GateMode::Exclusive);
        let view = board.view();
        for key in ["tool", "rrid"] {
            let shown = view[0][key].as_str().expect("a string");
            assert!(shown.len() < long.len(), "{key} uncapped: {shown}");
            assert_eq!(shown, one_line(&long, Some(NAME_LIMIT)), "{key}");
        }
    }

    /// A request resolving its locks again after a retry holds nothing and
    /// shows no stale gate or RRID.
    #[test]
    fn a_request_back_to_resolving_holds_nothing() {
        let board = LockBoard::default();
        let t = board.open_resolving(Caller::tool("run"));
        assert_eq!(board.view()[0]["state"], "waiting_resolve");
        t.retarget(Some("A"), GateMode::Shared);
        t.advance(Phase::WaitingSession);
        assert!(board.template_holders("A", None).is_some());
        t.advance(Phase::WaitingResolve);
        let view = board.view();
        assert_eq!(
            (&view[0]["gate"], &view[0]["rrid"]),
            (&Value::Null, &Value::Null),
            "{view}"
        );
        assert_eq!(board.template_holders("A", None), None);
    }

    /// Kills: a holder timed from its filing, from `Holding` only, and a
    /// hold time kept across a retry.
    #[tokio::test(start_paused = true)]
    async fn a_holder_is_timed_from_when_it_took_the_gate() {
        let board = LockBoard::default();
        let job = board.open(
            Caller {
                tool: "run".to_owned(),
                job: Some("7".to_owned()),
                ..Default::default()
            },
            Some("S:M:1:1"),
            GateMode::Shared,
        );
        tokio::time::advance(Duration::from_secs(300)).await;
        job.advance(Phase::WaitingSession);
        tokio::time::advance(Duration::from_secs(90)).await;
        job.advance(Phase::Holding);
        tokio::time::advance(Duration::from_secs(607)).await;
        assert_eq!(
            board.job_holders(u64::MAX).as_deref(),
            Some("run (S:M:1:1, job 7, holding 697s)")
        );

        job.advance(Phase::WaitingResolve);
        job.retarget(Some("S:M:1:1"), GateMode::Shared);
        tokio::time::advance(Duration::from_secs(50)).await;
        job.advance(Phase::Holding);
        tokio::time::advance(Duration::from_secs(5)).await;
        assert_eq!(
            board.job_holders(u64::MAX).as_deref(),
            Some("run (S:M:1:1, job 7, holding 5s)")
        );
    }

    #[test]
    fn a_caller_outside_any_scope_is_unnamed_and_takes_the_fallback_name() {
        assert!(Caller::current().tool.is_empty());
        assert_eq!(Caller::current_or("unload").tool, "unload");
    }

    #[tokio::test]
    async fn a_template_wait_names_only_that_templates_holders() {
        let board = LockBoard::default();
        let a = board.open(Caller::tool("run"), Some("A"), GateMode::Shared);
        a.advance(Phase::Holding);
        let b = board.open(Caller::tool("export"), Some("B"), GateMode::Shared);
        b.advance(Phase::Holding);
        let waiter = board.open(Caller::tool("report_check"), Some("A"), GateMode::Shared);
        let holders = waiter.holders(Phase::WaitingTemplate);
        assert!(holders.starts_with("run (A, holding"), "{holders}");
        assert!(!holders.contains("export"), "{holders}");
        let gate = waiter.holders(Phase::WaitingGate);
        assert!(
            gate.contains("run (A") && gate.contains("export (B"),
            "{gate}"
        );
    }

    #[test]
    fn a_call_is_named_for_the_locks_its_phase_already_holds() {
        let board = LockBoard::default();
        let on_gate = board.open(Caller::tool("run"), Some("A"), GateMode::Shared);
        on_gate.advance(Phase::WaitingGate);
        let rechecking = board.open(
            Caller {
                tool: "update".to_owned(),
                job: Some("3".to_owned()),
                ..Default::default()
            },
            Some("B"),
            GateMode::Shared,
        );
        rechecking.advance(Phase::WaitingSession);
        let excl = board.open(Caller::tool("unload"), Some("C"), GateMode::Exclusive);
        excl.advance(Phase::WaitingGate);
        let _queued = board.open(Caller::tool("export"), Some("A"), GateMode::Shared);

        let a = board
            .template_holders("A", None)
            .expect("run holds A's lock");
        assert!(a.starts_with("run (A, waiting_gate"), "{a}");
        assert!(!a.contains("export"), "a queued call holds nothing: {a}");
        let b = board
            .template_holders("B", None)
            .expect("update holds B's lock");
        assert!(b.starts_with("update (B, job 3"), "{b}");
        assert_eq!(
            board.template_holders("C", None),
            None,
            "an exclusive takes none"
        );

        let jobs = board.job_holders(u64::MAX).expect("the job holds the gate");
        assert!(jobs.starts_with("update (B"), "{jobs}");
        let waiter = board.open(Caller::tool("load_template"), None, GateMode::Exclusive);
        let gate = waiter.holders(Phase::WaitingGate);
        assert!(gate.contains("update (B"), "{gate}");
        assert!(
            !gate.contains("run (") && !gate.contains("unload ("),
            "{gate}"
        );
    }

    #[test]
    fn a_long_holder_list_is_capped() {
        let board = LockBoard::default();
        let held: Vec<Ticket> = (0..7)
            .map(|i| {
                let t = board.open(Caller::tool(&format!("run{i}")), None, GateMode::Shared);
                t.advance(Phase::Holding);
                t
            })
            .collect();
        let waiter = board.open(Caller::tool("unload"), None, GateMode::Exclusive);
        let named = waiter.holders(Phase::WaitingGate);
        assert!(named.ends_with(" and 2 more"), "{named}");
        assert!(
            named.contains("run4 (") && !named.contains("run5 ("),
            "{named}"
        );
        drop(held);
    }

    /// Kills capping at the limit itself (`and 0 more`) or one past it.
    #[test]
    fn exactly_five_holders_are_all_named() {
        for (count, tail) in [
            (HOLDERS_LISTED, None),
            (HOLDERS_LISTED + 1, Some(" and 1 more")),
        ] {
            let board = LockBoard::default();
            let held: Vec<Ticket> = (0..count)
                .map(|i| {
                    let t = board.open(Caller::tool(&format!("run{i}")), None, GateMode::Shared);
                    t.advance(Phase::Holding);
                    t
                })
                .collect();
            let waiter = board.open(Caller::tool("unload"), None, GateMode::Exclusive);
            let named = waiter.holders(Phase::WaitingGate);
            assert!(named.contains("run4 ("), "{named}");
            match tail {
                None => assert!(!named.contains(" more"), "{named}"),
                Some(tail) => assert!(named.ends_with(tail), "{named}"),
            }
            drop(held);
        }
    }

    /// A call holding several templates' locks is listed once per template
    /// and named as a holder of each; back to waiting on one, it holds none.
    /// Kills: the view or `template_holders` reading only the first RRID,
    /// and the held set kept while it waits again.
    #[test]
    fn a_hold_on_several_templates_is_listed_and_found_under_each() {
        let board = LockBoard::default();
        let t = board.open(Caller::tool("list_hosts"), Some("A"), GateMode::Shared);
        t.hold_templates(&["A".to_owned(), "B".to_owned()]);
        t.advance(Phase::Holding);
        let view = board.view();
        let rows: Vec<_> = view
            .as_array()
            .expect("rows")
            .iter()
            .map(|r| (r["tool"].clone(), r["rrid"].clone()))
            .collect();
        assert_eq!(
            rows,
            [
                (json!("list_hosts"), json!("A")),
                (json!("list_hosts"), json!("B"))
            ],
            "{view}"
        );
        let b = board.template_holders("B", None).expect("it holds B");
        assert!(b.starts_with("list_hosts (A, B, holding"), "{b}");

        t.retarget(Some("B"), GateMode::Shared);
        t.advance(Phase::WaitingTemplate);
        assert_eq!(board.template_holders("A", None), None);
        assert_eq!(board.template_holders("B", None), None);
    }

    /// A call that took no gate holds none, even once it is running. Kills:
    /// `holds_gate` reading the phase alone.
    #[test]
    fn an_ungated_holder_holds_no_gate() {
        let board = LockBoard::default();
        let t = board.open_resolving(Caller {
            tool: "run".to_owned(),
            job: Some("3".to_owned()),
            ..Default::default()
        });
        t.advance(Phase::Holding);
        assert_eq!(board.job_holders(u64::MAX), None);
        assert_eq!(board.gate_holders(), None);
    }

    #[test]
    fn only_jobs_count_as_job_holders_and_the_asker_is_left_out() {
        let board = LockBoard::default();
        let fg = board.open(Caller::tool("run"), Some("A"), GateMode::Shared);
        fg.advance(Phase::Holding);
        assert_eq!(board.job_holders(u64::MAX), None);
        let job = board.open(
            Caller {
                tool: "update".to_owned(),
                job: Some("3".to_owned()),
                ..Default::default()
            },
            Some("B"),
            GateMode::Shared,
        );
        assert_eq!(board.job_holders(u64::MAX), None, "not holding yet");
        job.advance(Phase::Holding);
        let named = board.job_holders(u64::MAX).expect("the job holds");
        assert!(named.starts_with("update (B, job 3"), "{named}");
        assert_eq!(board.job_holders(job.id()), None);
        assert!(board.template_holders("A", None).is_some());
        assert_eq!(board.template_holders("A", Some(fg.id())), None);
    }
}
