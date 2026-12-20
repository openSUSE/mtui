//! `updates --live`: each shown row checked against the live review gate with
//! the read `review_state` makes.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use mtui_datasources::obs::models::{is_qam_automation_group, is_qam_group};
use mtui_datasources::qem_dashboard::{Embargo, EmbargoUnknown};
use mtui_types::RequestReviewID;
use serde::Serialize;
use serde_json::Value;

use super::{
    FieldSpec, embargo_text, enrich_shown_with_obs, inject_embargo, mark_obs_unavailable,
    obs_unavailable, partition_obs_rows, render_fields, render_row,
};
use crate::commands::review_state::{SOURCE_BUDGET, row_cells, until_cancelled};
use crate::commands::support::{one_line, one_line_or_mark};
use crate::error::{CommandError, CommandResult};
use crate::review::{
    COMPOSED_NOTE, Failure, Field, Gate, GateState, GroupReview, Owner, ReadContext, Source,
    TEXT_LIMIT, Target, UpdateReview, Workflow, read_update,
};
use crate::session::Session;

/// Row names an error lists before counting the rest.
const NAMED_ROWS: usize = 10;

mod untracked;

use untracked::Queue;

/// The assignment view the rows were listed for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum View {
    /// The unassigned pickup queue.
    Unassigned,
    /// `--mine`, with the logins it asked for.
    Mine(Vec<String>),
    /// `--assignee`, `--all-assignees` or a status other than testing.
    Every,
}

impl View {
    fn drops(&self) -> bool {
        !matches!(self, Self::Every)
    }
}

/// Why a row's verdict is no longer owed, in precedence order: a verdict
/// given outranks a closed request or pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Given {
    Approved,
    ChangesRequested,
    /// OBS: the group review is accepted and no user review is open.
    Accepted,
    /// The pull request was closed with the verdict owed.
    PullClosed,
    /// The OBS request left review.
    RequestClosed,
}

impl fmt::Display for Given {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Approved => "approved",
            Self::ChangesRequested => "changes requested",
            Self::Accepted => "accepted",
            Self::PullClosed => "pull request closed",
            Self::RequestClosed => "request left review",
        })
    }
}

/// Why a row that was read is neither owed nor given.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Unsettled {
    /// A wanted group has no review: absence is not a verdict.
    NoReview,
    /// Some wanted groups owe a verdict and others gave one.
    GroupsDisagree,
}

/// Where one shown row stands after its live read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "status", content = "reason", rename_all = "snake_case")]
enum Standing {
    /// Every wanted group owes the verdict and nobody holds it.
    Owed,
    /// Every wanted group owes the verdict and someone holds one.
    Held,
    /// Every wanted group gave its verdict, or the request left review.
    Given(Given),
    /// Read, but not concluded.
    Unsettled(Unsettled),
    /// The read failed; nothing is concluded.
    Failed,
}

/// Where a row is printed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    Queue,
    /// Held by someone the view does not admit.
    Apart,
    Unsettled,
    Failed,
    Dropped,
    /// An open pull request of a queue TeReGen has no row for.
    Untracked(Queue),
}

/// `group` without the `-review` login suffix, as `-G` accepts either form.
fn bare(group: &str) -> &str {
    group.strip_suffix("-review").unwrap_or(group)
}

/// Whether the `-G` list names an automation group, which `--live` refuses:
/// a row listed only for one would have no group to be judged on.
pub(super) fn names_automation(filter: &[String]) -> bool {
    filter
        .iter()
        .any(|g| is_qam_automation_group(&group_name(g)))
}

/// A group as Gitea and OBS name it: lower case (Gitea logins ignore case),
/// without the `-review` suffix.
fn group_name(group: &str) -> String {
    bare(&group.to_ascii_lowercase()).to_owned()
}

/// `groups` named as [`group_name`] does, repeats dropped.
pub(super) fn judged_filter(groups: &[String]) -> Vec<String> {
    let mut judged: Vec<String> = Vec::new();
    for g in groups.iter().map(|g| group_name(g)) {
        if !judged.contains(&g) {
            judged.push(g);
        }
    }
    judged
}

/// The groups a row is judged on. `-G` is a union, so with `-G` the row is
/// judged on the `-G` groups its own review groups also name, or on all of
/// them when the row names none; without `-G`, on the row's own qam groups,
/// which leave out the automation groups (`--live` refuses a `-G` naming
/// one). `None`: neither names a group, so every tester group the read
/// returns counts.
fn wanted_groups(row: &Value, filter: &[String]) -> Option<Vec<String>> {
    let own: Vec<String> = row
        .get("review_groups")
        .and_then(Value::as_array)
        .map(|groups| {
            groups
                .iter()
                .filter_map(Value::as_str)
                .map(group_name)
                .collect()
        })
        .unwrap_or_default();
    if !filter.is_empty() {
        let judged = judged_filter(filter);
        if own.is_empty() {
            return Some(judged);
        }
        return Some(judged.into_iter().filter(|g| own.contains(g)).collect());
    }
    let own: Vec<String> = judged_filter(
        &own.into_iter()
            .filter(|g| is_qam_group(g))
            .collect::<Vec<_>>(),
    );
    (!own.is_empty()).then_some(own)
}

/// One group's gate as a verdict: `Ok(None)` when the group has no review.
fn group_verdict(gate: &Gate) -> Result<Option<Result<(), Given>>, ()> {
    match gate {
        Gate::None => Ok(None),
        Gate::Unknown => Err(()),
        Gate::Known { closed: true, .. } => Ok(Some(Err(Given::PullClosed))),
        Gate::Known { state, .. } => Ok(Some(match state {
            GateState::Owed | GateState::New | GateState::Assigned => Ok(()),
            GateState::Approved => Err(Given::Approved),
            GateState::ChangesRequested => Err(Given::ChangesRequested),
            GateState::Accepted => Err(Given::Accepted),
        })),
    }
}

/// A row judged, with the owners of the groups that still owe a verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Judged {
    standing: Standing,
    owners: Vec<Owner>,
}

impl Judged {
    fn of(standing: Standing) -> Self {
        Self {
            standing,
            owners: Vec::new(),
        }
    }
}

/// Judge one row's read groups. `Err` names what could not be read, so the
/// caller records it as a failure. A row is concluded only when every wanted
/// group was read; a closed request is concluded on its own state.
fn judge(
    groups: &[GroupReview],
    wanted: Option<&[String]>,
    in_review: bool,
) -> Result<Judged, String> {
    let tester = |g: &&GroupReview| !g.automated;
    if !in_review {
        let given = groups
            .iter()
            .filter(tester)
            .filter(|g| wanted.is_none_or(|w| w.contains(&g.group)))
            .filter_map(|g| match group_verdict(&g.gate) {
                Ok(Some(Err(given))) if given != Given::PullClosed => Some(given),
                _ => None,
            })
            .min();
        return Ok(Judged::of(Standing::Given(
            given.unwrap_or(Given::RequestClosed),
        )));
    }
    let selected: Vec<&GroupReview> = match wanted {
        Some(names) => {
            if names.is_empty() {
                return Err("no tester review group to judge it on".to_owned());
            }
            let mut picked = Vec::new();
            for name in names {
                let Some(g) = groups.iter().filter(tester).find(|g| &g.group == name) else {
                    return Err(format!("the live read has no review of {name}"));
                };
                picked.push(g);
            }
            picked
        }
        None => groups.iter().filter(tester).collect(),
    };
    if selected.is_empty() {
        return Err("the live read names no tester review group".to_owned());
    }
    let mut owing = Vec::new();
    let mut given = Vec::new();
    let mut absent = false;
    for g in &selected {
        match group_verdict(&g.gate) {
            Err(()) => return Err(format!("the gate of {} could not be read", g.group)),
            Ok(None) => absent = true,
            Ok(Some(Ok(()))) => owing.push(*g),
            Ok(Some(Err(reason))) => given.push(reason),
        }
    }
    let standing = if absent {
        Standing::Unsettled(Unsettled::NoReview)
    } else if owing.is_empty() {
        Standing::Given(given.into_iter().min().unwrap_or(Given::RequestClosed))
    } else if !given.is_empty() {
        Standing::Unsettled(Unsettled::GroupsDisagree)
    } else if owing.iter().any(|g| g.owner != Owner::None) {
        Standing::Held
    } else {
        Standing::Owed
    };
    Ok(Judged {
        standing,
        owners: owing.iter().map(|g| g.owner.clone()).collect(),
    })
}

/// Judge a read row; a failed read is never concluded on.
fn classify(review: &UpdateReview, wanted: Option<&[String]>) -> Result<Judged, String> {
    if !review.failures.is_empty() {
        return Ok(Judged::of(Standing::Failed));
    }
    match &review.reviews {
        Field::Known(groups) => judge(groups, wanted, review.in_review()),
        _ if !review.in_review() => Ok(Judged::of(Standing::Given(Given::RequestClosed))),
        _ => Err("its review groups could not be read".to_owned()),
    }
}

fn place(view: &View, judged: &Judged) -> Section {
    match judged.standing {
        Standing::Failed => Section::Failed,
        Standing::Given(_) if view.drops() => Section::Dropped,
        Standing::Unsettled(_) if view.drops() => Section::Unsettled,
        Standing::Given(_) | Standing::Unsettled(_) => Section::Queue,
        Standing::Owed | Standing::Held => match view {
            View::Unassigned if judged.standing == Standing::Held => Section::Apart,
            View::Mine(logins)
                if !judged
                    .owners
                    .iter()
                    .any(|o| matches!(o, Owner::Known { login } if logins.contains(login))) =>
            {
                Section::Apart
            }
            _ => Section::Queue,
        },
    }
}

type Planned = (
    Vec<Option<UpdateReview>>,
    Vec<(usize, String, RequestReviewID, Vec<String>)>,
);

/// The rows to read, and a failed review for each row naming no RRID.
fn plan_reads(shown: &[Value], wanted: &[Option<Vec<String>>]) -> Planned {
    let mut out: Vec<Option<UpdateReview>> = vec![None; shown.len()];
    let mut targets = Vec::new();
    for (i, row) in shown.iter().enumerate() {
        let id = row.get("id").and_then(Value::as_str);
        let name = one_line_or_mark(id.unwrap_or("?"), TEXT_LIMIT);
        match id.and_then(|id| RequestReviewID::parse(id).ok()) {
            Some(rrid) => targets.push((i, name, rrid, wanted[i].clone().unwrap_or_default())),
            None => {
                let mut review = UpdateReview::new(name);
                review.fail(Source::Teregen, "the queue row names no RRID to read");
                out[i] = Some(review);
            }
        }
    }
    (out, targets)
}

/// Read each shown row; `None` where a cancel left it unread.
async fn read_rows(
    session: &mut Session,
    shown: &[Value],
    wanted: &[Option<Vec<String>>],
) -> Result<(Vec<Option<UpdateReview>>, bool), CommandError> {
    let (out, targets) = plan_reads(shown, wanted);
    if targets.is_empty() {
        return Ok((out, false));
    }
    let http = session
        .http_client()
        .map_err(|e| CommandError::Other(format!("could not build an HTTP client: {e}")))?;
    let ctx = ReadContext {
        config: session.config.clone(),
        http,
        budget: SOURCE_BUDGET,
        obs_realm: Arc::default(),
    };
    Ok(run_reads(ctx, out, targets, session.cancel_token()).await)
}

/// Owned inputs only: `Session` is `!Sync`, so it cannot be held across the reads.
async fn run_reads(
    ctx: ReadContext,
    mut out: Vec<Option<UpdateReview>>,
    targets: Vec<(usize, String, RequestReviewID, Vec<String>)>,
    cancel: tokio_util::sync::CancellationToken,
) -> (Vec<Option<UpdateReview>>, bool) {
    let reads: Vec<_> = targets
        .into_iter()
        .map(|(i, name, rrid, groups)| {
            let ctx = ctx.clone();
            async move {
                (
                    i,
                    read_update(&ctx, name, Target::Rrid(rrid), &groups).await,
                )
            }
        })
        .collect();
    let (done, cancelled) = until_cancelled(reads, &cancel).await;
    for (i, review) in done {
        out[i] = Some(review);
    }
    (out, cancelled)
}

/// What [`finish`] needs from the listing.
pub(super) struct Listing<'a> {
    pub(super) shown: Vec<Value>,
    pub(super) view: View,
    pub(super) groups: &'a [String],
    pub(super) is_testing: bool,
    pub(super) specs: &'a [&'static FieldSpec],
    pub(super) needs_obs: bool,
    pub(super) as_json: bool,
    pub(super) notice: Option<String>,
    pub(super) meta: Option<Value>,
    pub(super) total: usize,
    pub(super) truncated: usize,
    /// The embargo state was asked for: the default layout shows it.
    pub(super) wants_embargo: bool,
    /// The dashboard read failed: the call fails with this after the listing.
    pub(super) embargo_failure: Option<String>,
    /// What to print for an empty TeReGen answer instead of the queue header.
    pub(super) empty_message: Option<String>,
    /// What `--embargoed` makes of the untracked pull requests.
    pub(super) untracked_embargo: UntrackedEmbargo,
}

/// An untracked pull request has no queue row to pair with a dashboard
/// incident, so its embargo state is unknown, and the filter decides on that.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum UntrackedEmbargo {
    /// No embargo state was asked for.
    NotAsked,
    /// The filter keeps an unknown state: the rows show it.
    Unknown,
    /// The filter (named) drops an unknown state: the list is not read.
    Excluded(String),
}

struct Entry {
    row: Value,
    judged: Judged,
    section: Section,
    review: UpdateReview,
}

#[derive(Serialize)]
struct Dropped {
    id: String,
    reason: Given,
}

/// One queue's untracked list, without its rows.
struct UntrackedList {
    summary: untracked::Untracked,
    /// Dropped because their verdict was given.
    dropped: Vec<Dropped>,
}

impl UntrackedList {
    fn of(summary: untracked::Untracked) -> Self {
        Self {
            summary,
            dropped: Vec::new(),
        }
    }
}

/// The untracked list in `--json`: what was read, its rows, and the ones
/// dropped because their verdict was given.
#[derive(Serialize)]
struct UntrackedJson {
    #[serde(flatten)]
    summary: untracked::Untracked,
    rows: Vec<Value>,
    dropped: Vec<Dropped>,
}

#[derive(Serialize, Default)]
struct Summary {
    shown: usize,
    read: usize,
    cancelled: bool,
    owed: usize,
    held: usize,
    given: usize,
    unsettled: usize,
    failed: usize,
    dropped: usize,
    dropped_by_reason: BTreeMap<Given, usize>,
}

#[derive(Serialize)]
struct Doc {
    summary: Summary,
    rows: Vec<Value>,
    held: Vec<Value>,
    unsettled: Vec<Value>,
    live_failed: Vec<Value>,
    dropped: Vec<Dropped>,
    untracked: UntrackedJson,
    untracked_kernel: UntrackedJson,
    notes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    truncation: Option<Value>,
}

/// The live cells as the row shows them, in `LIVE_KEYS` order.
const LIVE_KEYS: [&str; 6] = ["owner", "gate", "since", "created", "template", "composed"];

fn live_cells(review: &UpdateReview) -> [String; 6] {
    // `row_cells` without `mine`: update, owner, gate, since, created, head, base, template.
    let mut cells = row_cells(review, None);
    [
        std::mem::take(&mut cells[1]),
        std::mem::take(&mut cells[2]),
        std::mem::take(&mut cells[3]),
        std::mem::take(&mut cells[4]),
        std::mem::take(&mut cells[7]),
        not_composed_count(
            review,
            review.nothing_to_install.as_ref().map_or_else(
                || review.composition.to_string(),
                |nothing| nothing.composed(false),
            ),
        ),
    ]
}

/// `composed`, then how many built binaries no product composes, when the
/// report says.
fn not_composed_count(review: &UpdateReview, composed: String) -> String {
    match review.composition.not_composed().map(<[String]>::len) {
        None => composed,
        Some(0) => format!("{composed} (every built binary composed)"),
        Some(1) => format!("{composed} (1 built binary not composed)"),
        Some(n) => format!("{composed} ({n} built binaries not composed)"),
    }
}

/// A cell for `--json`: unknown is null and nothing is `none`, never `?`/`-`.
fn json_cell(cell: &str) -> Value {
    match cell {
        "?" => Value::Null,
        "-" => Value::String("none".to_owned()),
        other => Value::String(other.to_owned()),
    }
}

#[derive(Serialize)]
struct LiveJson<'a> {
    standing: Standing,
    #[serde(flatten)]
    cells: serde_json::Map<String, Value>,
    review: &'a UpdateReview,
    failures: &'a [Failure],
}

fn with_live(entry: Entry) -> Value {
    let cells = LIVE_KEYS
        .iter()
        .zip(live_cells(&entry.review))
        .map(|(k, v)| ((*k).to_owned(), json_cell(&v)))
        .collect();
    let mut live = serde_json::to_value(LiveJson {
        standing: entry.judged.standing,
        cells,
        review: &entry.review,
        failures: &entry.review.failures,
    })
    .expect("serialising a live read is infallible");
    if let Some(not_composed) = live
        .pointer_mut("/review/composition/not_composed")
        .and_then(Value::as_object_mut)
        && let Some(Value::Array(names)) = not_composed.remove("value")
    {
        not_composed.insert("count".to_owned(), names.len().into());
    }
    // Left to `review_state`: every row's lists would fill the output cap.
    for (object, list) in [
        ("composition", "groups"),
        ("nothing_to_install", "searched"),
        ("nothing_to_install", "searched_omitted"),
        ("template", "searched"),
        ("template", "searched_omitted"),
        ("template", "binaries"),
        ("template", "src_rpms"),
    ] {
        if let Some(object) = live
            .pointer_mut(&format!("/review/{object}"))
            .and_then(Value::as_object_mut)
        {
            object.remove(list);
        }
    }
    let mut row = entry.row;
    match row.as_object_mut() {
        Some(obj) => {
            obj.insert("live".to_owned(), live);
            row
        }
        None => serde_json::json!({"row": row, "live": live}),
    }
}

fn print_json(session: &mut Session, doc: &Doc) {
    session.display.println(
        &serde_json::to_string_pretty(doc).expect("serialising the live listing is infallible"),
    );
}

fn noun(n: usize) -> &'static str {
    if n == 1 { "row" } else { "rows" }
}

/// `names` comma-joined, the first [`NAMED_ROWS`] of them.
fn name_rows(names: &[String]) -> String {
    let mut out = names
        .iter()
        .take(NAMED_ROWS)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if names.len() > NAMED_ROWS {
        out.push_str(&format!(" and {} more", names.len() - NAMED_ROWS));
    }
    out
}

fn render_entry(entry: &Entry, listing: &TextListing) -> String {
    let (is_testing, specs) = (listing.is_testing, listing.specs);
    let cells = live_cells(&entry.review);
    let live = || {
        let line = LIVE_KEYS
            .iter()
            .zip(&cells)
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(" ");
        one_line(&line, Some(TEXT_LIMIT))
    };
    if matches!(entry.section, Section::Untracked(_)) {
        let mut name = format!("  {}", entry.review.update);
        if listing.wants_embargo {
            name.push_str(" embargoed=");
            name.push_str(&embargo_text(&entry.row));
        }
        return format!("{name} {}", live());
    }
    if specs.is_empty() {
        let mut row = render_row(&entry.row, is_testing);
        if listing.wants_embargo {
            row.push_str(" embargoed=");
            row.push_str(&embargo_text(&entry.row));
        }
        format!("{row} {}", live())
    } else {
        let mut block = render_fields(&entry.row, specs);
        for (k, v) in LIVE_KEYS.iter().zip(&cells) {
            let mut name = (*k).to_owned();
            name[..1].make_ascii_uppercase();
            block.push_str(&format!("\n  {name}: {}", one_line(v, Some(TEXT_LIMIT))));
        }
        block
    }
}

/// The rows judged and placed; dropped rows leave only their id and reason.
struct Classified {
    entries: Vec<Entry>,
    dropped: Vec<Dropped>,
    summary: Summary,
    untracked: UntrackedList,
    untracked_kernel: UntrackedList,
}

impl Classified {
    fn list(&self, queue: Queue) -> &UntrackedList {
        match queue {
            Queue::Slfo => &self.untracked,
            Queue::Kernel => &self.untracked_kernel,
        }
    }

    fn list_mut(&mut self, queue: Queue) -> &mut UntrackedList {
        match queue {
            Queue::Slfo => &mut self.untracked,
            Queue::Kernel => &mut self.untracked_kernel,
        }
    }
}

fn classify_rows(
    shown: Vec<Value>,
    reviews: Vec<Option<UpdateReview>>,
    wanted: &[Option<Vec<String>>],
    view: &View,
    cancelled: bool,
) -> Classified {
    let mut summary = Summary {
        shown: shown.len(),
        cancelled,
        ..Summary::default()
    };
    let mut entries = Vec::new();
    let mut dropped = Vec::new();
    for ((row, review), wanted) in shown.into_iter().zip(reviews).zip(wanted) {
        let Some(mut review) = review else { continue };
        summary.read += 1;
        let judged = match classify(&review, wanted.as_deref()) {
            Ok(judged) => judged,
            Err(reason) => {
                let source = if review.workflow == Field::Known(Workflow::Gitea) {
                    Source::Gitea
                } else {
                    Source::Obs
                };
                review.fail(source, &reason);
                Judged::of(Standing::Failed)
            }
        };
        match judged.standing {
            Standing::Owed => summary.owed += 1,
            Standing::Held => summary.held += 1,
            Standing::Given(_) => summary.given += 1,
            Standing::Unsettled(_) => summary.unsettled += 1,
            Standing::Failed => summary.failed += 1,
        }
        let section = place(view, &judged);
        if let (Section::Dropped, Standing::Given(reason)) = (section, judged.standing) {
            *summary.dropped_by_reason.entry(reason).or_default() += 1;
            dropped.push(Dropped {
                id: review.update,
                reason,
            });
            continue;
        }
        entries.push(Entry {
            row,
            judged,
            section,
            review,
        });
    }
    summary.dropped = dropped.len();
    Classified {
        entries,
        dropped,
        summary,
        untracked: UntrackedList::of(untracked::Untracked::cancelled(Queue::Slfo)),
        untracked_kernel: UntrackedList::of(untracked::Untracked::cancelled(Queue::Kernel)),
    }
}

/// Judge the untracked candidates on `groups` and add them: a given verdict
/// is dropped in the views that drop, everything else is listed apart.
fn classify_untracked(
    classified: &mut Classified,
    found: untracked::Found,
    view: &View,
    embargo: &UntrackedEmbargo,
) {
    let groups = found.summary.groups.clone();
    let queue = found.summary.queue;
    for untracked::Candidate {
        number,
        url,
        mut review,
    } in found.reads
    {
        let judged = match classify(&review, Some(&groups)) {
            Ok(judged) => judged,
            Err(reason) => {
                review.fail(Source::Gitea, &reason);
                Judged::of(Standing::Failed)
            }
        };
        if let Standing::Given(reason) = judged.standing
            && view.drops()
        {
            classified
                .list_mut(queue)
                .dropped
                .push(Dropped { id: url, reason });
            continue;
        }
        let mut row = serde_json::json!({"number": number, "url": url});
        if *embargo == UntrackedEmbargo::Unknown {
            inject_embargo(&mut row, &Embargo::Unknown(EmbargoUnknown::Unpairable));
        }
        classified.entries.push(Entry {
            row,
            judged,
            section: Section::Untracked(queue),
            review,
        });
    }
    classified.list_mut(queue).summary = found.summary;
}

/// The rows whose OBS `-F` read failed, and why when OBS refused them all.
#[derive(Default)]
struct FieldFailures {
    rows: Vec<String>,
    reason: Option<String>,
}

/// Fill the OBS-backed `-F` fields of the listed rows; returns the rows whose
/// `-F` read failed. After a cancel nothing is read and the fields read
/// `unavailable`.
async fn enrich_fields(
    session: &mut Session,
    entries: &mut [Entry],
    cancelled: bool,
) -> Result<FieldFailures, CommandError> {
    let mut reason = None;
    let mut entries: Vec<&mut Entry> = entries
        .iter_mut()
        .filter(|e| !matches!(e.section, Section::Untracked(_)))
        .collect();
    let mut rows: Vec<Value> = entries
        .iter_mut()
        .map(|e| std::mem::take(&mut e.row))
        .collect();
    let (targets, _non_obs) = partition_obs_rows(&mut rows);
    let indices: Vec<usize> = targets.iter().map(|(i, _)| *i).collect();
    if cancelled {
        for &i in &indices {
            mark_obs_unavailable(&mut rows[i]);
        }
    } else if !targets.is_empty() {
        let http = session
            .http_client()
            .map_err(|e| CommandError::Other(format!("could not build OBS client: {e}")))?;
        // Every refused row is already marked; the listing still prints.
        if let Err(e) =
            enrich_shown_with_obs(session.config.clone(), http, &mut rows, targets).await
        {
            reason = Some(e.to_string());
            for &i in &indices {
                if rows[i].get("obs_issues").is_none() {
                    mark_obs_unavailable(&mut rows[i]);
                }
            }
        }
    }
    for (entry, row) in entries.iter_mut().zip(rows) {
        entry.row = row;
    }
    if cancelled {
        return Ok(FieldFailures::default());
    }
    let rows = indices
        .into_iter()
        .filter(|&i| {
            let row = entries[i].row.as_object();
            ["obs_package_streams", "obs_issues", "obs_comments"]
                .iter()
                .any(|k| row.is_some_and(|o| obs_unavailable(o, k)))
        })
        .map(|i| entries[i].review.update.clone())
        .collect();
    Ok(FieldFailures { rows, reason })
}

/// The text listing: the summary lines first, so a capped reply keeps them.
fn print_text(
    session: &mut Session,
    listing: &TextListing<'_>,
    classified: &Classified,
    failures: &[Failure],
    notes: &[String],
) {
    let s = &classified.summary;
    let read = if s.cancelled {
        format!(
            "live: cancelled after reading {} of {} shown {}; the unread rows are not listed",
            s.read,
            s.shown,
            noun(s.shown)
        )
    } else {
        format!(
            "live: read {} of {} shown {}",
            s.read,
            s.shown,
            noun(s.shown)
        )
    };
    session.display.println(&format!(
        "{read}: {} owed, {} held, {} given, {} not concluded, {} failed",
        s.owed, s.held, s.given, s.unsettled, s.failed
    ));
    if let Some(see) = listing.see_dropped {
        let mut line = format!(
            "dropped {} {} whose verdict is no longer owed",
            s.dropped,
            noun(s.dropped)
        );
        if !s.dropped_by_reason.is_empty() {
            let why = s
                .dropped_by_reason
                .iter()
                .map(|(reason, n)| format!("{n} {reason}"))
                .collect::<Vec<_>>()
                .join(", ");
            line.push_str(&format!(": {why}; list them with {see}"));
        }
        session.display.println(&line);
    }
    for queue in Queue::ALL {
        // An unset kernel queue is not mentioned: the listing is as without it.
        if queue == Queue::Kernel && !listing.kernel_listed {
            continue;
        }
        let list = classified.list(queue);
        let mut line = list.summary.line();
        if !list.dropped.is_empty() {
            line.push_str(&format!(
                "; {} dropped whose verdict is no longer owed",
                list.dropped.len()
            ));
        }
        session.display.println(&line);
    }
    let section = |which: Section| -> Vec<&Entry> {
        classified
            .entries
            .iter()
            .filter(|e| e.section == which)
            .collect()
    };
    let queue = section(Section::Queue);
    let header = if let Some(message) = listing.empty_message {
        message.to_owned()
    } else if listing.truncated > 0 {
        format!("Update queue ({} of {}):", queue.len(), listing.total)
    } else {
        format!("Update queue ({}):", queue.len())
    };
    print_section(session, &header, &queue, listing);
    let untracked_title = |queue: Queue| {
        let summary = &classified.list(queue).summary;
        format!(
            "Untracked{}{}: open pull requests requesting the review of {} that are not in \
             TeReGen's testing list",
            if queue == Queue::Kernel {
                " (kernel)"
            } else {
                ""
            },
            if summary.status == untracked::Status::Partial {
                " (partial list)"
            } else {
                ""
            },
            summary.groups.join(", ")
        )
    };
    let (slfo_title, kernel_title) = (untracked_title(Queue::Slfo), untracked_title(Queue::Kernel));
    for (which, title) in [
        (Section::Apart, listing.apart_title),
        (Section::Unsettled, "Not concluded, see each gate"),
        (Section::Untracked(Queue::Slfo), slfo_title.as_str()),
        (Section::Untracked(Queue::Kernel), kernel_title.as_str()),
        (Section::Failed, "Live read failed"),
    ] {
        let rows = section(which);
        if !rows.is_empty() {
            print_section(
                session,
                &format!("{title} ({}):", rows.len()),
                &rows,
                listing,
            );
        }
    }
    if !failures.is_empty() {
        session.display.println("could not read:");
        for f in failures {
            session
                .display
                .println(&format!("  {}: {}: {}", f.update, f.source, f.reason));
        }
    }
    for note in notes {
        session.display.println(&format!("note: {note}"));
    }
    if let Some(notice) = listing.notice {
        session.display.println(notice);
    }
}

/// What the text listing needs besides the rows.
struct TextListing<'a> {
    is_testing: bool,
    specs: &'a [&'static FieldSpec],
    notice: Option<&'a str>,
    total: usize,
    truncated: usize,
    apart_title: &'static str,
    see_dropped: Option<&'static str>,
    wants_embargo: bool,
    /// Printed instead of the queue header when TeReGen listed nothing.
    empty_message: Option<&'a str>,
    /// `[gitea] kernel_pulls_repo` is set: its list's line is printed.
    kernel_listed: bool,
}

fn print_section(session: &mut Session, header: &str, entries: &[&Entry], listing: &TextListing) {
    session.display.println(header);
    for (i, entry) in entries.iter().enumerate() {
        if i > 0 && !listing.specs.is_empty() {
            session.display.println("");
        }
        session.display.println(&render_entry(entry, listing));
    }
}

/// The call's result: the dashboard failure (read first), a failed live read
/// and a failed `-F` read fail it after the listing, and outrank a cancel.
fn outcome(
    classified: &Classified,
    fields: &FieldFailures,
    embargo_failure: Option<String>,
) -> CommandResult {
    let field_failed = &fields.rows;
    let s = &classified.summary;
    let failed = |untracked: bool| -> Vec<String> {
        classified
            .entries
            .iter()
            .filter(|e| e.judged.standing == Standing::Failed)
            .filter(|e| matches!(e.section, Section::Untracked(_)) == untracked)
            .map(|e| e.review.update.clone())
            .collect()
    };
    let shown_failed = failed(false);
    let untracked_failed = failed(true);
    let mut problems: Vec<String> = embargo_failure.into_iter().collect();
    for (names, what) in [
        (&shown_failed, format!("shown {}", noun(shown_failed.len()))),
        (
            &untracked_failed,
            if untracked_failed.len() == 1 {
                "untracked pull request".to_owned()
            } else {
                "untracked pull requests".to_owned()
            },
        ),
    ] {
        if !names.is_empty() {
            problems.push(format!(
                "the live read failed for {} {what}: {}; listed with ?, neither dropped nor \
                 counted as free",
                names.len(),
                name_rows(names)
            ));
        }
    }
    if !field_failed.is_empty() {
        let mut problem = format!(
            "the -F fields read from OBS are unavailable for {} shown {}: {}",
            field_failed.len(),
            noun(field_failed.len()),
            name_rows(field_failed)
        );
        if let Some(reason) = &fields.reason {
            problem.push_str(&format!(" ({reason})"));
        }
        problems.push(problem);
    }
    for queue in Queue::ALL {
        let u = &classified.list(queue).summary;
        if u.status == untracked::Status::Failed {
            problems.push(format!(
                "the {} could not be read: {}",
                queue.label(),
                u.reason.as_deref().unwrap_or("?")
            ));
        }
    }
    let cancelled_list = Queue::ALL
        .into_iter()
        .map(|queue| &classified.list(queue).summary)
        .find(|u| u.status == untracked::Status::Cancelled);
    let cancel = if s.cancelled {
        let read = format!("{} of {} shown {}", s.read, s.shown, noun(s.shown));
        Some((
            format!("live read cancelled after reading {read}"),
            format!("cancelled after reading {read}"),
        ))
    } else if let Some(u) = cancelled_list {
        let what = format!(
            "{} cancelled after listing {} open pull requests and reading {} of {} candidates",
            u.queue.label(),
            u.open_read,
            u.read,
            u.candidates
        );
        Some((what.clone(), what))
    } else {
        None
    };
    if let Some((alone, among)) = cancel {
        if problems.is_empty() {
            return Err(CommandError::Cancelled(alone));
        }
        problems.push(among);
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(CommandError::Other(problems.join("; ")))
    }
}

/// Read, judge, print and fail as `--live` requires.
pub(super) async fn finish(session: &mut Session, listing: Listing<'_>) -> CommandResult {
    let Listing {
        shown,
        view,
        groups,
        is_testing,
        specs,
        needs_obs,
        as_json,
        notice,
        meta,
        total,
        truncated,
        wants_embargo,
        embargo_failure,
        empty_message,
        untracked_embargo,
    } = listing;
    let wanted: Vec<Option<Vec<String>>> =
        shown.iter().map(|row| wanted_groups(row, groups)).collect();
    let (reviews, cancelled) = read_rows(session, &shown, &wanted).await?;
    let mut to_read = Vec::new();
    let mut unread_lists = Vec::new();
    for queue in Queue::ALL {
        let unset = queue.repo(&session.config).is_empty();
        // The kernel list is mentioned only when set, so unset it is never cancelled.
        let unread = if unset && queue == Queue::Kernel {
            Some(untracked::Untracked::not_read(queue, &queue.unset()))
        } else if cancelled {
            Some(untracked::Untracked::cancelled(queue))
        } else if unset {
            Some(untracked::Untracked::not_read(queue, &queue.unset()))
        } else if let UntrackedEmbargo::Excluded(filter) = &untracked_embargo {
            Some(untracked::Untracked::not_read(
                queue,
                &format!(
                    "--embargoed {filter} keeps no untracked pull request: with no queue row its \
                     embargo state is unknown"
                ),
            ))
        } else {
            None
        };
        match unread {
            Some(summary) => unread_lists.push(summary),
            None => to_read.push((queue, untracked::tracked_numbers(&shown, queue))),
        }
    }
    let mut classified = classify_rows(shown, reviews, &wanted, &view, cancelled);
    for summary in unread_lists {
        let queue = summary.queue;
        classified.list_mut(queue).summary = summary;
    }
    for found in untracked::find(session, to_read, groups, untracked::LIMITS).await {
        classify_untracked(&mut classified, found, &view, &untracked_embargo);
    }
    let any_cancel = cancelled
        || Queue::ALL
            .into_iter()
            .any(|q| classified.list(q).summary.status == untracked::Status::Cancelled);
    // `--json` refuses `-F`, so only the text listing reads OBS fields.
    let field_failed = if !as_json && !specs.is_empty() && needs_obs {
        enrich_fields(session, &mut classified.entries, any_cancel).await?
    } else {
        FieldFailures::default()
    };
    let failures: Vec<Failure> = classified
        .entries
        .iter()
        .flat_map(|e| e.review.failures.iter().cloned())
        .collect();
    let mut notes: Vec<String> = classified
        .entries
        .iter()
        .flat_map(|e| e.review.notes.iter().cloned())
        .collect();
    if classified
        .entries
        .iter()
        .any(|e| e.review.may_hide_binaries())
    {
        notes.push(COMPOSED_NOTE.to_owned());
    }
    let result = outcome(&classified, &field_failed, embargo_failure);
    let kernel_listed = !session.config.gitea_kernel_pulls_repo.is_empty();
    if as_json {
        let Classified {
            entries,
            dropped,
            summary,
            untracked,
            untracked_kernel,
        } = classified;
        let json = |list: UntrackedList| UntrackedJson {
            summary: list.summary,
            rows: Vec::new(),
            dropped: list.dropped,
        };
        let mut doc = Doc {
            summary,
            rows: Vec::new(),
            held: Vec::new(),
            unsettled: Vec::new(),
            live_failed: Vec::new(),
            dropped,
            untracked: json(untracked),
            untracked_kernel: json(untracked_kernel),
            notes,
            truncation: meta,
        };
        for entry in entries {
            let section = entry.section;
            let value = with_live(entry);
            match section {
                Section::Untracked(Queue::Slfo) => doc.untracked.rows.push(value),
                Section::Untracked(Queue::Kernel) => doc.untracked_kernel.rows.push(value),
                Section::Failed => doc.live_failed.push(value),
                Section::Apart => doc.held.push(value),
                Section::Unsettled => doc.unsettled.push(value),
                Section::Queue | Section::Dropped => doc.rows.push(value),
            }
        }
        print_json(session, &doc);
    } else {
        let (apart_title, see_dropped) = match &view {
            View::Unassigned => (
                "Held, though TeReGen lists them unassigned",
                Some("--all-assignees --live"),
            ),
            View::Mine(_) => (
                "Not held by you by the live read",
                Some("--assignee <login> --live"),
            ),
            View::Every => ("Held", None),
        };
        let text = TextListing {
            is_testing,
            specs,
            notice: notice.as_deref(),
            total,
            truncated,
            apart_title,
            see_dropped,
            wants_embargo,
            empty_message: empty_message.as_deref(),
            kernel_listed,
        };
        print_text(session, &text, &classified, &failures, &notes);
    }
    result
}

#[cfg(test)]
mod tests;
