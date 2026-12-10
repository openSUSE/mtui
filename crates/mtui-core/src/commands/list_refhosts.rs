//! The `list_refhosts` command: query/search the refhost inventory offline.
//!
//! Reads the refhost inventory — the same source `add_host` resolves through
//! [`RefhostsFactory`] — and prints matching hosts **without connecting**: no
//! SSH, no lock, no loaded template, so refhosts can be found through mtui
//! instead of by parsing `refhosts.yml`. Results are de-duplicated by name.
//! `--free` additionally connects to report live operation-lock and pool-claim
//! state — the only part that goes on the wire — without reaping: it is a
//! survey, not a session connect, so a matched host's stale operation lock is
//! left alone.
//!
//! # Testability seam
//! [`gather`], [`render_table`] and [`render_json`] are pure over an in-memory
//! [`Refhosts`] store; only [`call`](ListRefhosts::call) touches the network,
//! and its `--free` probe builds real [`Target`]s, so that half is exercised by
//! the gated sshd integration path.

use async_trait::async_trait;
use clap::{Arg, ArgAction, ArgMatches};
use mtui_datasources::Refhosts;
use mtui_datasources::http::VerifyPolicy;
use mtui_datasources::refhost::{Attributes, RefhostsFactory, ResolveConfig};
use mtui_hosts::Target;
use mtui_hosts::target::LockRow;
use mtui_types::Host;
use mtui_types::enums::TargetState;
use serde_json::{Value, json};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::command::{Command, Scope};
use crate::error::{CommandError, CommandResult};
use crate::session::Session;

use super::row_budget::{
    crush, json_envelope, probe_meta, probe_notice, row_notice, truncation_meta,
};

/// Narrowing flags named in the row-budget notice.
const REFHOSTS_HINT: &str = "--limit/--offset/--name/--arch/--product/--version/--addon";

/// Non-`free` or pool-claimed rows survive the crush: the actionable lock signal.
/// Severity: `locked` or pool-claimed (2) outrank other states (1).
fn anomaly_severity(r: &Record) -> u8 {
    if matches!(r.lock.as_deref(), Some("locked")) || r.pool.is_some() {
        2
    } else if !matches!(r.lock.as_deref(), None | Some("free")) {
        1
    } else {
        0
    }
}

/// One matched refhost, rendered as a table row or a JSON object.
#[derive(Debug, Clone)]
pub struct Record {
    /// Host name.
    pub name: String,
    /// Architecture.
    pub arch: String,
    /// Base product name.
    pub product: String,
    /// Product version string (`15-SP6` / `15` / empty).
    pub version: String,
    /// Installed addon names.
    pub addons: Vec<String>,
    /// The test-target slot key when `--pool` grouped the result, else `None`.
    pub slot: Option<String>,
    /// Live operation-lock state from `--free` (`locked` / `free` /
    /// `unreachable`), else `None`. Omitted from JSON when absent. Keeps its
    /// original vocabulary regardless of the pool claim — see [`Self::pool`].
    pub lock: Option<String>,
    /// The RRID claiming the pool lock from `--free`, or `None` when unclaimed
    /// (or unset — same "only under `--free`" gate as [`Self::lock`]).
    pub pool: Option<String>,
    /// The operation lock's holder from `--free`, when it is held.
    pub lock_holder: Option<LockRow>,
    /// The pool claim's holder from `--free`, when it is claimed.
    pub pool_holder: Option<LockRow>,
}

impl Record {
    /// Omits the `--free` fields when unset (only set under `--free`).
    fn to_json(&self) -> Value {
        let mut obj = json!({
            "name": self.name,
            "arch": self.arch,
            "product": self.product,
            "version": self.version,
            "addons": self.addons,
            "slot": self.slot,
        });
        if let Some(lock) = &self.lock {
            obj["lock"] = json!(lock);
            obj["pool"] = json!(self.pool);
            obj["lock_holder"] = holder_json(self.lock_holder.as_ref(), true);
            obj["pool_holder"] = holder_json(self.pool_holder.as_ref(), false);
        }
        obj
    }
}

/// A held lock's owner and start time, or `null` when free or unparseable.
fn holder_json(row: Option<&LockRow>, with_comment: bool) -> Value {
    match row {
        Some(row) if !row.invalid => {
            let mut obj = json!({"user": row.locked_by, "since": row.time});
            if with_comment {
                obj["comment"] = json!(row.comment);
            }
            obj
        }
        _ => Value::Null,
    }
}

/// Lists reference hosts from `refhosts.yml` (offline search, no connect).
pub struct ListRefhosts;

/// Renders a [`Host`]'s version string.
fn ver_str(host: &Host) -> String {
    match &host.product.version {
        None => String::new(),
        Some(v) => match &v.minor {
            None => v.major.to_string(),
            Some(m) if m.to_string().is_empty() => v.major.to_string(),
            Some(m) => format!("{}-{m}", v.major),
        },
    }
}

/// Build a [`Record`] from a matched host, tagging its `--pool` slot.
fn record(host: &Host, with_slot: bool) -> Record {
    let slot = with_slot.then(|| {
        let (name, ver, arch, _addons) = Refhosts::slot_of(host);
        format!("{name}-{ver} {arch}")
    });
    Record {
        name: host.name.clone(),
        arch: host.arch.clone(),
        product: host.product.name.clone(),
        version: ver_str(host),
        addons: host.addons.iter().map(|a| a.name.clone()).collect(),
        slot,
        lock: None,
        pool: None,
        lock_holder: None,
        pool_holder: None,
    }
}

/// Resolve refhosts against the parsed filters, offline. `testplatform` (parsed
/// to [`Attributes`]) takes precedence over the ad-hoc field filters.
#[must_use]
pub fn gather(store: &Refhosts, args: &Filters<'_>) -> Vec<Record> {
    let hits = if let Some(tp) = args.testplatform {
        let attrs = Attributes::from_testplatform(tp);
        store.query(Some(&attrs), None, &[], None, None, &[])
    } else {
        store.query(
            None,
            args.name,
            args.arch,
            args.product,
            args.version,
            args.addon,
        )
    };
    hits.iter().map(|h| record(h, args.pool)).collect()
}

/// The offline filters `gather` consumes, decoupled from `clap` so it can be
/// unit-tested directly.
#[derive(Debug, Default)]
pub struct Filters<'a> {
    /// A full SMELT `testplatform` query (mutually exclusive with the fields).
    pub testplatform: Option<&'a str>,
    /// Hostname glob.
    pub name: Option<&'a str>,
    /// Arch filter (repeatable).
    pub arch: &'a [String],
    /// Base-product substring.
    pub product: Option<&'a str>,
    /// Loose product version.
    pub version: Option<&'a str>,
    /// Addon-name substrings (repeatable).
    pub addon: &'a [String],
    /// Group by test-target slot.
    pub pool: bool,
}

/// Combines a record's operation-lock and pool-claim states into one table
/// label: `free`/`locked` widen to `pool`/`locked+pool` when a pool claim
/// exists; `unreachable`/`unknown` (and an unset `lock`) pass straight
/// through, since the probe never resolved a trustworthy state to combine.
#[must_use]
fn lock_label(lock: Option<&str>, pool: Option<&str>) -> String {
    match lock {
        Some("free") if pool.is_some() => "pool".to_owned(),
        Some("locked") if pool.is_some() => "locked+pool".to_owned(),
        Some(other) => other.to_owned(),
        None => String::new(),
    }
}

/// Who holds a row's operation lock and pool claim, in `list_locks`'s
/// `since <time> by <owner> : <comment>` shape; empty when neither is held.
fn holder_label(r: &Record) -> String {
    let by = |row: &LockRow| match &row.sibling {
        Some(label) => mtui_hosts::sibling_holder_name(label),
        None if row.is_mine => "me".to_owned(),
        None => row.locked_by.clone(),
    };
    let mut parts = Vec::new();
    if let Some(op) = &r.lock_holder {
        parts.push(if op.invalid {
            "invalid lock file".to_owned()
        } else if op.comment.is_empty() {
            format!("since {} by {}", op.time, by(op))
        } else {
            format!("since {} by {} : {}", op.time, by(op), op.comment)
        });
    }
    // A claim belongs to an RRID, which the probe does not have: never "me".
    if let Some(claim) = &r.pool_holder {
        parts.push(if claim.invalid {
            "invalid pool claim file".to_owned()
        } else if claim.comment.is_empty() {
            format!("pool since {} by {}", claim.time, claim.locked_by)
        } else {
            format!(
                "pool {} since {} by {}",
                claim.comment, claim.time, claim.locked_by
            )
        });
    }
    parts.join("; ")
}

/// Render `records` as one aligned multi-line table, grouped by slot when
/// `pool`. `total` is the pre-window matched count; the footer shows
/// `kept of total` when windowing/crush dropped rows.
#[must_use]
pub fn render_table(
    records: &[Record],
    pool: bool,
    free: bool,
    verbose: bool,
    total: usize,
) -> String {
    let fmt = |r: &Record| -> String {
        let prod = format!("{} {}", r.product, r.version);
        let prod = prod.trim();
        let mut cols = vec![
            format!("{:<34}", r.name),
            format!("{prod:<22}"),
            format!("{:<8}", r.arch),
        ];
        if free {
            cols.push(format!(
                "{:<22}",
                lock_label(r.lock.as_deref(), r.pool.as_deref())
            ));
        }
        if verbose {
            cols.push(r.addons.join(","));
        }
        if free {
            cols.push(holder_label(r));
        }
        cols.join(" ").trim_end().to_owned()
    };

    let mut out = String::new();
    if pool {
        let mut slots: Vec<&str> = records
            .iter()
            .map(|r| r.slot.as_deref().unwrap_or("?"))
            .collect();
        slots.sort_unstable();
        slots.dedup();
        for slot in slots {
            out.push_str(&format!("== {slot} ==\n"));
            for r in records
                .iter()
                .filter(|r| r.slot.as_deref().unwrap_or("?") == slot)
            {
                out.push_str(&format!("  {}\n", fmt(r)));
            }
        }
    } else {
        for r in records {
            out.push_str(&fmt(r));
            out.push('\n');
        }
    }
    if records.len() == total {
        out.push_str(&format!("\n{} refhost(s)", records.len()));
    } else {
        out.push_str(&format!("\n{} of {total} refhost(s)", records.len()));
    }
    out
}

/// Serialize `records` as pretty JSON.
///
/// # Panics
/// Never in practice: the value is a plain array of objects.
#[must_use]
pub fn render_json(records: &[Record]) -> String {
    let arr = Value::Array(records.iter().map(Record::to_json).collect());
    serde_json::to_string_pretty(&arr).expect("records serialize")
}

#[async_trait]
impl Command for ListRefhosts {
    fn name(&self) -> &'static str {
        "list_refhosts"
    }

    fn about(&self) -> Option<&'static str> {
        Some("Lists reference hosts from `refhosts.yml` (offline search, no connect).")
    }

    fn scope(&self) -> Scope {
        // Inventory query — independent of any loaded template; never fan out.
        Scope::Single
    }

    fn reads_resolved_report(&self) -> bool {
        // Inventory query, as above.
        false
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        cmd.arg(
            Arg::new("testplatform")
                .long("testplatform")
                .value_name("QUERY")
                .help("match a SMELT testplatform query"),
        )
        .arg(
            Arg::new("name")
                .short('n')
                .long("name")
                .value_name("GLOB")
                .help("hostname glob, e.g. 'whale-*' or '*.qam.suse.cz'"),
        )
        .arg(
            Arg::new("arch")
                .short('a')
                .long("arch")
                .value_name("ARCH")
                .action(ArgAction::Append)
                .help("arch filter (repeatable): x86_64 / aarch64 / ppc64le / s390x"),
        )
        .arg(
            Arg::new("product")
                .short('p')
                .long("product")
                .value_name("SUBSTR")
                .help("base-product substring, e.g. sles / sled / SLE_HPC"),
        )
        .arg(
            Arg::new("version")
                .long("version")
                .value_name("VERSION")
                .help("product version: 15-SP6 / 15.6 / 15 (SP optional)"),
        )
        .arg(
            Arg::new("addon")
                .long("addon")
                .value_name("SUBSTR")
                .action(ArgAction::Append)
                .help("addon-name substring (repeatable)"),
        )
        .arg(
            Arg::new("pool")
                .long("pool")
                .action(ArgAction::SetTrue)
                .help("group by test-target slot (product+version+arch+addons)"),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help(
                    "emit a JSON array of kept rows; over-cap stdout is a JSON envelope \
                     {\"rows\": [...], \"truncation\": {...}} so stdout stays valid JSON \
                     (--free windowing adds a \"probe\" object)",
                ),
        )
        .arg(
            Arg::new("limit")
                .long("limit")
                .value_name("N")
                .value_parser(clap::value_parser!(usize))
                .default_value("0")
                .help("cap the number of rows after --offset (0 = all)"),
        )
        .arg(
            Arg::new("offset")
                .long("offset")
                .value_name("N")
                .value_parser(clap::value_parser!(usize))
                .default_value("0")
                .help("skip the first N rows (0 = from the start); with --limit, page any middle slice"),
        )
        .arg(
          Arg::new("free")
              .long("free")
              .action(ArgAction::SetTrue)
              .help(
                  "also probe live operation-lock and pool-claim state \
                   (connects to each shown host; --offset/--limit window first)",
              ),
        )
        .arg(
            Arg::new("verbose")
                .short('v')
                .long("verbose")
                .action(ArgAction::SetTrue)
                .help("include addons in the output"),
        )
    }

    fn complete(&self, _session: &Session, text: &str, line: &str) -> Vec<String> {
        super::support::complete_choices(
            &[
                &["--testplatform"],
                &["-n", "--name"],
                &["-a", "--arch"],
                &["-p", "--product"],
                &["--version"],
                &["--addon"],
                &["--pool"],
                &["--json"],
                &["--limit"],
                &["--offset"],
                &["--free"],
                &["-v", "--verbose"],
            ],
            Vec::new(),
            line,
            text,
        )
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        self.call_with(session, args, ssh_target).await
    }
}

impl ListRefhosts {
    /// [`Command::call`] with the probe's [`Connector`] injected.
    async fn call_with(
        &self,
        session: &mut Session,
        args: &ArgMatches,
        connect: Connector,
    ) -> CommandResult {
        let config = session.config.clone();

        let factory = RefhostsFactory::production(
            config.refhosts_path.clone(),
            VerifyPolicy::from_config(&config.ssl_verify),
        )
        .map_err(|e| CommandError::Other(format!("refhosts resolver init failed: {e}")))?;
        let store = factory
            .resolve(ResolveConfig {
                refhosts_resolvers: &config.refhosts_resolvers,
                refhosts_path: &config.refhosts_path,
                refhosts_https_uri: &config.refhosts_https_uri,
                refhosts_https_expiration: config.refhosts_https_expiration,
                ssl_verify: &config.ssl_verify,
            })
            .await
            .map_err(|e| CommandError::Other(format!("refhosts resolve failed: {e}")))?;

        let arch: Vec<String> = args
            .get_many::<String>("arch")
            .map(|it| it.cloned().collect())
            .unwrap_or_default();
        let addon: Vec<String> = args
            .get_many::<String>("addon")
            .map(|it| it.cloned().collect())
            .unwrap_or_default();
        let pool = args.get_flag("pool");
        let free = args.get_flag("free");
        let verbose = args.get_flag("verbose");
        let as_json = args.get_flag("json");
        let limit = args.get_one::<usize>("limit").copied().unwrap_or(0);
        let offset = args.get_one::<usize>("offset").copied().unwrap_or(0);

        let filters = Filters {
            testplatform: args.get_one::<String>("testplatform").map(String::as_str),
            name: args.get_one::<String>("name").map(String::as_str),
            arch: &arch,
            product: args.get_one::<String>("product").map(String::as_str),
            version: args.get_one::<String>("version").map(String::as_str),
            addon: &addon,
            pool,
        };

        let records = gather(&store, &filters);
        let matched_total = records.len();

        // Windowing BEFORE the --free probes so paging reduces SSH cost: only
        // the windowed subset is probed. Order is the deterministic matched
        // inventory order (refhosts.yml file order after filters); the
        // notice/footer below still report pre-window totals.
        let mut windowed: Vec<Record> = {
            let skipped = offset.min(records.len());
            let mut v: Vec<Record> = records.into_iter().skip(skipped).collect();
            if limit > 0 && limit < v.len() {
                v.truncate(limit);
            }
            v
        };
        let window_dropped = matched_total.saturating_sub(windowed.len());

        let mut cutoff = None;
        if free && !windowed.is_empty() {
            cutoff = probe_locks(
                &ProbeConfig::new(&config),
                &mut windowed,
                connect,
                &session.cancel_token(),
            )
            .await;
        }

        // Row budget backstops the whole-inventory dump: head+tail+anomalies, exact-deduped.
        // Row-cap is not byte-cap: MCP max_output_bytes can still cut mid-array on huge rows.
        let probed_len = windowed.len();
        let crushed = crush(
            windowed,
            |r| {
                (
                    r.name.clone(),
                    r.arch.clone(),
                    r.product.clone(),
                    r.version.clone(),
                    r.addons.clone(),
                    r.slot.clone(),
                    r.lock.clone(),
                    r.pool.clone(),
                    r.lock_holder.clone(),
                    r.pool_holder.clone(),
                )
            },
            anomaly_severity,
        );
        // Truncation notices only a real row-budget cut; --free windowing gets
        // its own probe note so anomaly counts never cover unprobed hosts.
        let trunc_notice = (crushed.truncated > 0).then(|| {
            row_notice(
                crushed.truncated,
                crushed.total,
                crushed.anomaly_kept,
                crushed.anomaly_total,
                REFHOSTS_HINT,
            )
        });
        let probe_needed = free && window_dropped > 0;
        let probe_note = probe_needed.then(|| probe_notice(probed_len, matched_total));
        if as_json {
            let trunc_meta = (crushed.truncated > 0).then(|| {
                truncation_meta(
                    crushed.truncated,
                    crushed.total,
                    crushed.anomaly_kept,
                    crushed.anomaly_total,
                    REFHOSTS_HINT,
                )
            });
            let probe_meta_opt = probe_json(probe_needed, cutoff, probed_len, matched_total);
            if trunc_meta.is_some() || probe_meta_opt.is_some() {
                let rows: Vec<Value> = crushed.kept.iter().map(Record::to_json).collect();
                session
                    .display
                    .println(&json_envelope(rows, trunc_meta, probe_meta_opt));
            } else {
                session.display.println(&render_json(&crushed.kept));
            }
            return outcome(cutoff);
        }
        if crushed.kept.is_empty() {
            session.display.println("no refhosts match");
            return outcome(cutoff);
        }
        if let Some(c) = cutoff {
            session.display.println(&c.notice());
        }
        session.display.println(&render_table(
            &crushed.kept,
            pool,
            free,
            verbose,
            matched_total,
        ));
        if let Some(notice) = trunc_notice {
            session.display.println(&notice);
        }
        if let Some(note) = probe_note {
            session.display.println(&note);
        }
        outcome(cutoff)
    }
}

/// The `--json` `probe` object: the window's `probed`/`total` when it cut the
/// probe, plus the cutoff's keys when the probe stopped early.
fn probe_json(
    window_cut: bool,
    cutoff: Option<Cutoff>,
    probed: usize,
    total: usize,
) -> Option<Value> {
    if !window_cut && cutoff.is_none() {
        return None;
    }
    let mut probe = probe_meta(probed, total);
    if let Some(c) = cutoff {
        c.add_meta(&mut probe);
    }
    Some(probe)
}

/// A cancelled probe fails the call, after its rows were printed; a deadline
/// cut still lists.
fn outcome(cutoff: Option<Cutoff>) -> CommandResult {
    match cutoff {
        Some(c) if c.stop == ProbeStop::Cancelled => Err(CommandError::Cancelled(format!(
            "list_refhosts --free stopped with {} of {} hosts unresolved",
            c.unresolved, c.probed
        ))),
        _ => Ok(()),
    }
}

/// A `Config` that provably cannot reap: the only constructor clears both
/// reap flags, so a `--free` survey cannot force-remove another tester's
/// operation lock or pool claim just for listing the host (#573). It also caps
/// the connect budget at [`PROBE_CONNECT_SECS`].
mod probe_config {
    pub(super) struct ProbeConfig(mtui_config::Config);

    impl ProbeConfig {
        pub(super) fn new(config: &mtui_config::Config) -> Self {
            let mut config = config.clone();
            config.lock_reap_stale = false;
            config.pool_reap_stale = false;
            config.connect_timeout = config.connect_timeout.min(super::PROBE_CONNECT_SECS);
            Self(config)
        }

        pub(super) fn get(&self) -> &mtui_config::Config {
            &self.0
        }

        /// The whole probe's budget, `[connection] probe_timeout`.
        pub(super) fn deadline(&self) -> std::time::Duration {
            std::time::Duration::from_secs(self.0.probe_timeout)
        }
    }
}
use probe_config::ProbeConfig;

/// A `--free` probe's per-host connect budget, in seconds, when below
/// `[connection] connect_timeout`: a survey reports a slow host, it does not wait on it.
const PROBE_CONNECT_SECS: u64 = 10;

/// Why a `--free` probe stopped before every host answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeStop {
    /// `[connection] probe_timeout` (seconds) ran out.
    Deadline(u64),
    /// The session's cancel token fired.
    Cancelled,
}

/// A `--free` probe that stopped early: why, and how many of its `probed`
/// hosts it left `unknown`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Cutoff {
    stop: ProbeStop,
    unresolved: usize,
    probed: usize,
}

impl Cutoff {
    /// The warning printed above the table.
    fn notice(self) -> String {
        let why = match self.stop {
            ProbeStop::Deadline(secs) => {
                format!("hit its {secs}s deadline ([connection] probe_timeout)")
            }
            ProbeStop::Cancelled => "was cancelled".to_owned(),
        };
        format!(
            "warning: the --free probe {why}: {} of {} hosts unresolved, shown as unknown",
            self.unresolved, self.probed
        )
    }

    /// Adds `stopped`, `unresolved` and, for a deadline, `deadline_secs` to
    /// the `--json` `probe` object.
    fn add_meta(self, probe: &mut Value) {
        let stopped = match self.stop {
            ProbeStop::Deadline(secs) => {
                probe["deadline_secs"] = json!(secs);
                "deadline"
            }
            ProbeStop::Cancelled => "cancelled",
        };
        probe["stopped"] = json!(stopped);
        probe["unresolved"] = json!(self.unresolved);
    }
}

/// Builds the not-yet-connected [`Target`] a `--free` probe reads one host
/// through; a seam so tests probe mock connections.
type Connector = fn(&mtui_config::Config, &str) -> Target;

/// The production [`Connector`]: a real SSH target.
fn ssh_target(config: &mtui_config::Config, name: &str) -> Target {
    Target::new(config, name.to_owned(), TargetState::Enabled)
}

/// What a `--free` probe learned about one host: the lock label and the held
/// operation lock and pool claim, if any.
type Probe = (String, Option<LockRow>, Option<LockRow>);

/// Probes one connected target's operation-lock and pool-claim state.
///
/// The operation-lock read decides reachability; a pool-claim read that fails
/// (a permission-denied read) degrades to "no claim" with a warning rather than
/// mislabelling a host that answered as `unreachable`. An empty or unparseable
/// `/var/lock/mtui-pool.lock` reads as a claim naming no RRID, and an invalid
/// operation lock reads as `locked`; neither is ever reported as free.
async fn probe_state(target: &mut Target, host: &str) -> Probe {
    let Ok(op) = target.try_lock_status(false).await else {
        return ("unreachable".to_owned(), None, None);
    };
    let state = if op.is_locked { "locked" } else { "free" }.to_owned();
    let op = op.is_locked.then_some(op);
    match target.try_lock_status(true).await {
        Ok(claim) => (state, op, claim.is_locked.then_some(claim)),
        Err(e) => {
            tracing::warn!(host, error = %e, "pool claim unreadable; reporting no claim");
            (state, op, None)
        }
    }
}

/// Connect to each matched host in parallel and record its live operation-lock
/// and pool-claim state under [`Record::lock`] / [`Record::pool`].
/// Connects without reaping ([`ProbeConfig`]): a survey must not force-remove
/// another tester's lock just for being listed.
///
/// The only on-wire part of the command; failures are swallowed per host so one
/// dead host never aborts the listing. Each host gets one connect attempt
/// ([`Target::dial`]), and the whole fan-out stops at [`ProbeConfig::deadline`]
/// or on `cancel`: hosts not read by then are `unknown`, and the returned
/// [`Cutoff`] says so.
async fn probe_locks(
    config: &ProbeConfig,
    records: &mut [Record],
    connect: Connector,
    cancel: &CancellationToken,
) -> Option<Cutoff> {
    // Caps peak concurrent connections on large inventories: one task per
    // record, but at most `[connection] max_parallel` connecting at once.
    let bound = (config.get().max_parallel as usize).max(1);
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(bound));
    let mut set: JoinSet<(String, Probe)> = JoinSet::new();
    for r in records.iter() {
        let config = config.get().clone();
        let name = r.name.clone();
        let sem = std::sync::Arc::clone(&sem);
        set.spawn(async move {
            // Held for the task's lifetime, so at most `bound` probes run.
            let _permit = sem.acquire_owned().await.expect("semaphore is not closed");
            let mut target = connect(&config, &name);
            let probe = match target.dial().await {
                Ok(()) => probe_state(&mut target, &name).await,
                Err(_) => ("unreachable".to_owned(), None, None),
            };
            (name, probe)
        });
    }
    let deadline = tokio::time::sleep(config.deadline());
    tokio::pin!(deadline);
    let mut states = std::collections::HashMap::new();
    let stop = loop {
        tokio::select! {
            biased;
            res = set.join_next() => match res {
                Some(Ok((name, probe))) => {
                    states.insert(name, probe);
                }
                Some(Err(_)) => {}
                None => break None,
            },
            () = &mut deadline => break Some(ProbeStop::Deadline(config.get().probe_timeout)),
            () = cancel.cancelled() => break Some(ProbeStop::Cancelled),
        }
    };
    // Aborting a straggler drops its target and with it the connection; a
    // probe takes no lock, so there is nothing to release.
    set.abort_all();
    let mut unresolved = 0;
    for r in records.iter_mut() {
        match states.get(&r.name).cloned() {
            Some(probe) => apply_probe(r, probe),
            None => {
                r.lock = Some("unknown".to_owned());
                unresolved += 1;
            }
        }
    }
    stop.filter(|_| unresolved > 0).map(|stop| Cutoff {
        stop,
        unresolved,
        probed: records.len(),
    })
}

/// Records a [`probe_state`] result on its row; the pool RRID is the claim's
/// parsed stamp, `""` for a claim that names none.
fn apply_probe(r: &mut Record, (state, op, claim): Probe) {
    r.lock = Some(state);
    r.pool = claim.as_ref().map(|c| c.comment.clone());
    r.lock_holder = op;
    r.pool_holder = claim;
}

#[cfg(test)]
mod tests {
    use super::*;
    use mtui_types::version::VersionField;
    use mtui_types::{Addon, Product, Version};

    fn ver(major: u64, minor: Option<VersionField>) -> Version {
        Version {
            major: VersionField::Num(major),
            minor,
        }
    }

    fn host(name: &str, arch: &str, minor: Option<VersionField>, addons: Vec<&str>) -> Host {
        Host {
            name: name.to_owned(),
            arch: arch.to_owned(),
            product: Product {
                name: "sles".to_owned(),
                version: Some(ver(15, minor)),
            },
            addons: addons
                .into_iter()
                .map(|a| Addon {
                    name: a.to_owned(),
                    version: None,
                })
                .collect(),
        }
    }

    fn store() -> Refhosts {
        Refhosts::from_hosts(vec![
            host(
                "whale-01",
                "x86_64",
                Some(VersionField::Num(6)),
                vec!["sdk"],
            ),
            host("whale-02", "aarch64", Some(VersionField::Num(6)), vec![]),
            host("shark-01", "x86_64", Some(VersionField::Num(5)), vec![]),
        ])
    }

    #[test]
    fn name_and_single_scope() {
        assert_eq!(ListRefhosts.name(), "list_refhosts");
        assert_eq!(ListRefhosts.scope(), Scope::Single);
    }

    #[test]
    fn gather_no_filters_returns_all() {
        let recs = gather(&store(), &Filters::default());
        assert_eq!(recs.len(), 3);
        assert_eq!(recs[0].name, "whale-01");
        assert_eq!(recs[0].version, "15-6");
        assert_eq!(recs[0].addons, vec!["sdk".to_owned()]);
        assert!(recs[0].slot.is_none());
    }

    #[test]
    fn gather_name_glob_filters() {
        let f = Filters {
            name: Some("whale-*"),
            ..Default::default()
        };
        let recs = gather(&store(), &f);
        let names: Vec<_> = recs.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["whale-01", "whale-02"]);
    }

    #[test]
    fn gather_arch_and_version_filters() {
        let arch = ["x86_64".to_owned()];
        let f = Filters {
            arch: &arch,
            version: Some("15-SP6"),
            ..Default::default()
        };
        let recs = gather(&store(), &f);
        let names: Vec<_> = recs.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["whale-01"]);
    }

    #[test]
    fn gather_testplatform_takes_precedence() {
        let arch = ["ppc64le".to_owned()]; // would exclude all, but ignored
        let f = Filters {
            testplatform: Some("base=sles(major=15,minor=6);arch=[x86_64]"),
            arch: &arch,
            ..Default::default()
        };
        let recs = gather(&store(), &f);
        let names: Vec<_> = recs.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["whale-01"]);
    }

    #[test]
    fn gather_pool_tags_slot() {
        let f = Filters {
            pool: true,
            ..Default::default()
        };
        let recs = gather(&store(), &f);
        assert_eq!(recs[0].slot.as_deref(), Some("sles-15-6 x86_64"));
        assert_eq!(recs[2].slot.as_deref(), Some("sles-15-5 x86_64"));
    }

    #[test]
    fn render_table_plain_lists_and_counts() {
        let recs = gather(&store(), &Filters::default());
        let total = recs.len();
        let out = render_table(&recs, false, false, false, total);
        assert!(out.contains("whale-01"));
        assert!(out.contains("sles 15-6"));
        assert!(out.ends_with("3 refhost(s)"));
        // addons hidden without -v
        assert!(!out.contains("sdk"));
    }

    #[test]
    fn render_table_verbose_shows_addons() {
        let recs = gather(&store(), &Filters::default());
        let total = recs.len();
        let out = render_table(&recs, false, false, true, total);
        assert!(out.contains("sdk"));
    }

    #[test]
    fn render_table_free_column_present() {
        let mut recs = gather(&store(), &Filters::default());
        recs[0].lock = Some("locked".to_owned());
        let total = recs.len();
        let out = render_table(&recs, false, true, false, total);
        assert!(out.contains("locked"));
    }

    #[test]
    fn lock_label_combines_op_and_pool_state() {
        let cases: &[(Option<&str>, Option<&str>, &str)] = &[
            (Some("free"), None, "free"),
            (Some("free"), Some("SUSE:Maintenance:9:9"), "pool"),
            (Some("free"), Some(""), "pool"),
            (Some("locked"), None, "locked"),
            (Some("locked"), Some("SUSE:Maintenance:9:9"), "locked+pool"),
            (
                Some("unreachable"),
                Some("SUSE:Maintenance:9:9"),
                "unreachable",
            ),
            (Some("unknown"), Some("SUSE:Maintenance:9:9"), "unknown"),
        ];
        for (lock, pool, expected) in cases {
            assert_eq!(
                lock_label(*lock, *pool),
                *expected,
                "lock={lock:?} pool={pool:?}"
            );
        }
    }

    #[test]
    fn render_table_pool_groups_by_slot() {
        let f = Filters {
            pool: true,
            ..Default::default()
        };
        let recs = gather(&store(), &f);
        let total = recs.len();
        let out = render_table(&recs, true, false, false, total);
        assert!(out.contains("== sles-15-5 x86_64 =="));
        assert!(out.contains("== sles-15-6 x86_64 =="));
        assert!(out.contains("  whale-01"));
    }

    #[test]
    fn probe_config_disables_both_reap_flags() {
        let config = mtui_config::Config::default();
        assert!(config.lock_reap_stale);
        assert!(config.pool_reap_stale);
        let probe = ProbeConfig::new(&config);
        assert!(!probe.get().lock_reap_stale);
        assert!(!probe.get().pool_reap_stale);
    }

    #[tokio::test]
    async fn probe_does_not_reap_a_stale_foreign_lock() {
        use mtui_hosts::{MockConnection, MockSftpOp, TARGET_LOCK_PATH, Target};
        use std::path::PathBuf;

        // Years-old, so `connect()`'s normal stale-reap would remove it if the
        // probe didn't disable reaping first.
        let conn = MockConnection::new("whale-01")
            .with_file(TARGET_LOCK_PATH, b"1700000000:alice:4242:busy".to_vec());
        let handle = conn.clone();
        let mut target = Target::with_connection_and_config(
            ProbeConfig::new(&mtui_config::Config::default()).get(),
            "whale-01",
            mtui_types::enums::TargetState::Enabled,
            Box::new(conn),
        );

        target.connect().await.expect("connect");

        assert!(
            !handle
                .sftp_ops()
                .contains(&MockSftpOp::Remove(PathBuf::from(TARGET_LOCK_PATH))),
            "a --free probe must not reap a foreign lock"
        );
        assert!(
            target.is_locked().await.expect("is_locked ok"),
            "the foreign lock must still be reported as held"
        );
    }

    #[test]
    fn render_json_shape() {
        let recs = gather(&store(), &Filters::default());
        let json = render_json(&recs);
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed[0]["name"], "whale-01");
        assert_eq!(parsed[0]["version"], "15-6");
        // lock/pool absent → keys omitted
        assert!(parsed[0].get("lock").is_none());
        assert!(parsed[0].get("pool").is_none());
    }

    #[test]
    fn render_json_includes_lock_when_probed() {
        let mut recs = gather(&store(), &Filters::default());
        recs[0].lock = Some("free".to_owned());
        let json = render_json(&recs);
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed[0]["lock"], "free");
        assert!(parsed[0]["pool"].is_null());
    }

    #[test]
    fn render_json_includes_pool_rrid_when_claimed() {
        let mut recs = gather(&store(), &Filters::default());
        recs[0].lock = Some("free".to_owned());
        recs[0].pool = Some("SUSE:Maintenance:9:9".to_owned());
        let json = render_json(&recs);
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed[0]["lock"], "free");
        assert_eq!(parsed[0]["pool"], "SUSE:Maintenance:9:9");
    }

    #[test]
    fn render_json_includes_empty_pool_string_for_unparseable_claim() {
        // `pool_claim_rrid` returns `Some("")` for a claim whose comment is not
        // a `mtui pool <RRID>` stamp — still claimed, just unparseable. `""` is
        // JS-falsy, so this pins the shape as a decision rather than an
        // accident.
        let mut recs = gather(&store(), &Filters::default());
        recs[0].lock = Some("free".to_owned());
        recs[0].pool = Some(String::new());
        let json = render_json(&recs);
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed[0]["pool"], "");
    }

    #[tokio::test]
    async fn probe_state_reports_pool_claim() {
        use mtui_hosts::{MockConnection, POOL_LOCK_PATH, Target};

        // Only the pool lock is seeded — the op lock is deliberately absent, so
        // the pool claim is the only thing that can make the label non-`free`.
        let conn = MockConnection::new("whale-01").with_file(
            POOL_LOCK_PATH,
            b"1700000000:bob:99:mtui pool SUSE:Maintenance:9:9 [bob]".to_vec(),
        );
        let mut target = Target::with_connection(
            "whale-01",
            mtui_types::enums::TargetState::Enabled,
            Box::new(conn),
        );

        let (state, _, claim) = probe_state(&mut target, "whale-01").await;
        let pool = claim.map(|c| c.comment);

        assert_eq!(state, "free");
        assert_eq!(pool.as_deref(), Some("SUSE:Maintenance:9:9"));
        assert_eq!(lock_label(Some(&state), pool.as_deref()), "pool");
    }

    #[tokio::test]
    async fn probe_state_reports_a_garbled_pool_lock_as_a_claim_not_as_free() {
        use mtui_hosts::{MockConnection, POOL_LOCK_PATH, TARGET_LOCK_PATH, Target};

        // "not-a-lock" has <3 colon fields, so `RemoteLock::from_lockfile`
        // rejects it — a valid line here would disarm this test.
        let conn = MockConnection::new("whale-01")
            .with_file(TARGET_LOCK_PATH, b"1700000000:alice:4242:busy".to_vec())
            .with_file(POOL_LOCK_PATH, b"not-a-lock".to_vec());
        let mut target = Target::with_connection(
            "whale-01",
            mtui_types::enums::TargetState::Enabled,
            Box::new(conn),
        );

        let (state, _, claim) = probe_state(&mut target, "whale-01").await;
        let pool = claim.map(|c| c.comment);

        assert_eq!(state, "locked");
        assert_eq!(pool.as_deref(), Some(""));
        assert_eq!(lock_label(Some(&state), pool.as_deref()), "locked+pool");
    }

    #[tokio::test]
    async fn probe_state_reports_an_invalid_op_lock_as_locked_not_as_free() {
        use mtui_hosts::{MockConnection, TARGET_LOCK_PATH, Target};

        let conn = MockConnection::new("whale-01").with_file(TARGET_LOCK_PATH, Vec::new());
        let mut target = Target::with_connection(
            "whale-01",
            mtui_types::enums::TargetState::Enabled,
            Box::new(conn),
        );

        let (state, _, claim) = probe_state(&mut target, "whale-01").await;
        let pool = claim.map(|c| c.comment);

        assert_eq!(state, "locked");
        assert_eq!(pool, None);
    }

    #[tokio::test]
    async fn probe_state_unreachable_when_op_lock_read_fails() {
        use mtui_hosts::{MockConnection, MockSftpOp, POOL_LOCK_PATH, TARGET_LOCK_PATH, Target};
        use std::path::PathBuf;

        let conn = MockConnection::new("whale-01").with_open_error(TARGET_LOCK_PATH);
        let handle = conn.clone();
        let mut target = Target::with_connection(
            "whale-01",
            mtui_types::enums::TargetState::Enabled,
            Box::new(conn),
        );

        let (state, _, claim) = probe_state(&mut target, "whale-01").await;
        let pool = claim.map(|c| c.comment);

        assert_eq!(state, "unreachable");
        assert_eq!(pool, None);
        assert!(
            !handle
                .sftp_ops()
                .contains(&MockSftpOp::Open(PathBuf::from(POOL_LOCK_PATH))),
            "an unreachable op-lock read must not pay a second round-trip for the pool lock"
        );
    }

    /// A pool claim is owned by its RRID, not by the user, and the probe has no
    /// RRID: a claim under this user's name is another template's all the same.
    #[tokio::test]
    async fn free_probe_never_calls_a_pool_claim_mine() {
        use mtui_hosts::{MockConnection, POOL_LOCK_PATH, Target};

        let base = mtui_config::Config::default();
        let user = base.session_user.clone();
        let probe_config = ProbeConfig::new(&base);
        let line = format!("1600000000:{user}:99:mtui pool SUSE:Maintenance:9:9 [{user}]");
        let conn = MockConnection::new("whale-01").with_file(POOL_LOCK_PATH, line.into_bytes());
        let mut target = Target::with_connection_and_config(
            probe_config.get(),
            "whale-01",
            mtui_types::enums::TargetState::Enabled,
            Box::new(conn),
        );
        target.connect().await.expect("connect");

        let probe = probe_state(&mut target, "whale-01").await;
        let mut recs = gather(&store(), &Filters::default());
        recs.truncate(1);
        apply_probe(&mut recs[0], probe);

        let table = render_table(&recs, false, true, false, 1);
        assert!(
            table.contains(&format!(
                "pool SUSE:Maintenance:9:9 since Sunday, 13.09.2020 12:26 UTC by {user}"
            )),
            "{table}"
        );
        assert!(!table.contains("by me"), "{table}");
    }

    #[tokio::test]
    async fn free_probe_reports_holder_time_comment_and_claim_without_writing() {
        use mtui_hosts::{MockConnection, MockSftpOp, POOL_LOCK_PATH, TARGET_LOCK_PATH, Target};

        let conn = MockConnection::new("whale-01")
            .with_file(
                TARGET_LOCK_PATH,
                b"1700000000:alice:4242:kernel bisect, < 2h".to_vec(),
            )
            .with_file(
                POOL_LOCK_PATH,
                b"1600000000:bob:99:mtui pool SUSE:Maintenance:9:9 [bob]".to_vec(),
            );
        let handle = conn.clone();
        let mut target = Target::with_connection_and_config(
            ProbeConfig::new(&mtui_config::Config::default()).get(),
            "whale-01",
            mtui_types::enums::TargetState::Enabled,
            Box::new(conn),
        );
        target.connect().await.expect("connect");

        let probe = probe_state(&mut target, "whale-01").await;
        let mut recs = gather(&store(), &Filters::default());
        recs.truncate(1);
        apply_probe(&mut recs[0], probe);

        let table = render_table(&recs, false, true, false, 1);
        assert!(
            table.contains(
                "locked+pool            since Tuesday, 14.11.2023 22:13 UTC by alice : \
                 kernel bisect, < 2h; pool SUSE:Maintenance:9:9 since Sunday, 13.09.2020 \
                 12:26 UTC by bob"
            ),
            "{table}"
        );
        let json: Value = serde_json::from_str(&render_json(&recs)).unwrap();
        assert_eq!(json[0]["lock"], "locked");
        assert_eq!(json[0]["pool"], "SUSE:Maintenance:9:9");
        assert_eq!(
            json[0]["lock_holder"],
            json!({"user": "alice", "since": "Tuesday, 14.11.2023 22:13 UTC",
                   "comment": "kernel bisect, < 2h"})
        );
        assert_eq!(
            json[0]["pool_holder"],
            json!({"user": "bob", "since": "Sunday, 13.09.2020 12:26 UTC"})
        );

        let writes: Vec<_> = handle
            .sftp_ops()
            .into_iter()
            .filter(|op| {
                matches!(
                    op,
                    MockSftpOp::Put { .. }
                        | MockSftpOp::PutBytes { .. }
                        | MockSftpOp::Write { .. }
                        | MockSftpOp::Append(_)
                        | MockSftpOp::Remove(_)
                        | MockSftpOp::Rmdir(_)
                )
            })
            .collect();
        assert!(
            writes.is_empty(),
            "a --free probe must only read: {writes:?}"
        );
    }

    #[test]
    fn free_json_holders_are_null_when_free_or_unparseable() {
        let mut recs = gather(&store(), &Filters::default());
        recs.truncate(1);
        apply_probe(
            &mut recs[0],
            (
                "locked".to_owned(),
                Some(LockRow {
                    is_locked: true,
                    invalid: true,
                    ..LockRow::default()
                }),
                None,
            ),
        );
        let json: Value = serde_json::from_str(&render_json(&recs)).unwrap();
        assert!(json[0]["lock_holder"].is_null(), "{json}");
        assert!(json[0]["pool_holder"].is_null(), "{json}");
        let table = render_table(&recs, false, true, false, 1);
        assert!(
            table.contains("locked                 invalid lock file"),
            "{table}"
        );
    }

    #[test]
    fn ver_str_handles_missing_version_and_minor() {
        // No version at all → empty.
        let mut h = host("h", "x86_64", None, vec![]);
        h.product.version = None;
        assert_eq!(ver_str(&h), "");
        // Version with no minor → bare major.
        let h = host("h", "x86_64", None, vec![]);
        assert_eq!(ver_str(&h), "15");
    }

    #[test]
    fn complete_offers_all_search_flags() {
        use crate::commands::testkit::empty_session;
        let (session, _buf) = empty_session();
        let all = ListRefhosts.complete(&session, "", "list_refhosts ");
        for f in [
            "--testplatform",
            "-n",
            "--name",
            "-a",
            "--arch",
            "-p",
            "--product",
            "--version",
            "--addon",
            "--pool",
            "--json",
            "--limit",
            "--offset",
            "--free",
            "-v",
            "--verbose",
        ] {
            assert!(all.contains(&f.to_owned()), "missing {f}: {all:?}");
        }
        assert_eq!(
            ListRefhosts.complete(&session, "--ver", "list_refhosts --ver"),
            vec!["--version", "--verbose"]
        );
    }

    #[test]
    fn configure_parses_all_flags() {
        use crate::commands::testkit::matches;
        let args = matches(
            &ListRefhosts,
            &[
                "--testplatform",
                "base=sles(major=15,minor=6);arch=[x86_64]",
                "-n",
                "whale-*",
                "-a",
                "x86_64",
                "-a",
                "aarch64",
                "-p",
                "sles",
                "--version",
                "15-SP6",
                "--addon",
                "sdk",
                "--pool",
                "--json",
                "--limit",
                "10",
                "--offset",
                "5",
                "--free",
                "-v",
            ],
        );
        assert_eq!(
            args.get_one::<String>("testplatform").map(String::as_str),
            Some("base=sles(major=15,minor=6);arch=[x86_64]")
        );
        assert_eq!(
            args.get_one::<String>("name").map(String::as_str),
            Some("whale-*")
        );
        let arch: Vec<_> = args
            .get_many::<String>("arch")
            .unwrap()
            .map(String::as_str)
            .collect();
        assert_eq!(arch, ["x86_64", "aarch64"]);
        assert!(args.get_flag("pool"));
        assert!(args.get_flag("json"));
        assert!(args.get_flag("free"));
        assert!(args.get_flag("verbose"));
        assert_eq!(args.get_one::<usize>("limit").copied(), Some(10));
        assert_eq!(args.get_one::<usize>("offset").copied(), Some(5));
    }

    /// A session resolving refhosts from a local `path` file, plus the temp dir
    /// keeping that file alive.
    fn session_with_refhosts_file(
        yaml: &str,
    ) -> (Session, crate::commands::testkit::Buffer, tempfile::TempDir) {
        use crate::commands::testkit::Buffer;
        use crate::display::{ColorMode, CommandPromptDisplay};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("refhosts.yml");
        std::fs::write(&path, yaml).unwrap();

        let mut config = mtui_config::Config::default();
        config.refhosts_resolvers = "path".to_owned();
        config.refhosts_path = path;

        let buf = Buffer::new();
        let display = CommandPromptDisplay::with_sink(Box::new(buf.clone()), ColorMode::Never);
        let session = Session::with_display(config, false, display);
        (session, buf, dir)
    }

    const YAML: &str = "\
default:
  - name: whale-01
    arch: x86_64
    product:
      name: sles
      version:
        major: 15
        minor: 6
  - name: shark-01
    arch: aarch64
    product:
      name: sles
      version:
        major: 15
        minor: 5
";

    #[tokio::test]
    async fn call_offline_renders_table() {
        use crate::commands::testkit::matches;
        let (mut session, buf, _dir) = session_with_refhosts_file(YAML);
        let args = matches(&ListRefhosts, &[]);
        ListRefhosts.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("whale-01"), "{out}");
        assert!(out.contains("shark-01"), "{out}");
        assert!(out.contains("2 refhost(s)"), "{out}");
    }

    #[tokio::test]
    async fn call_offline_json_and_filter() {
        use crate::commands::testkit::matches;
        let (mut session, buf, _dir) = session_with_refhosts_file(YAML);
        let args = matches(&ListRefhosts, &["-n", "whale-*", "--json"]);
        ListRefhosts.call(&mut session, &args).await.unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&buf.contents()).unwrap();
        assert_eq!(parsed.as_array().unwrap().len(), 1);
        assert_eq!(parsed[0]["name"], "whale-01");
    }

    #[tokio::test]
    async fn call_offline_no_match_message() {
        use crate::commands::testkit::matches;
        let (mut session, buf, _dir) = session_with_refhosts_file(YAML);
        let args = matches(&ListRefhosts, &["-n", "nope-*"]);
        ListRefhosts.call(&mut session, &args).await.unwrap();
        assert!(buf.contents().contains("no refhosts match"));
    }

    // ------------------------------------------------------------ row budget

    /// 150-record inventory with one mid-list `locked` anomaly and exact duplicates.
    fn crush_records() -> Vec<Record> {
        let mut recs: Vec<Record> = (0..150)
            .map(|i| Record {
                name: format!("host-{i:03}"),
                arch: "x86_64".to_owned(),
                product: "sles".to_owned(),
                version: "15-6".to_owned(),
                addons: vec![],
                slot: None,
                lock: Some("free".to_owned()),
                pool: None,
                lock_holder: None,
                pool_holder: None,
            })
            .collect();
        recs[100].name = "host-anomaly".to_owned();
        recs[100].lock = Some("locked".to_owned());
        recs.push(recs[0].clone());
        recs.push(recs[1].clone());
        recs
    }

    #[test]
    fn row_budget_crushes_inventory_and_keeps_locked_anomaly() {
        use super::super::row_budget::{ROW_CAP, crush};
        let out = crush(
            crush_records(),
            |r| {
                (
                    r.name.clone(),
                    r.arch.clone(),
                    r.product.clone(),
                    r.version.clone(),
                    r.addons.clone(),
                    r.slot.clone(),
                    r.lock.clone(),
                    r.pool.clone(),
                )
            },
            anomaly_severity,
        );
        assert_eq!(out.total, 150, "deduped total");
        assert!(out.kept.len() <= ROW_CAP, "{}", out.kept.len());
        assert!(out.kept.iter().any(|r| r.name == "host-anomaly"));
        assert!(!out.kept.iter().any(|r| r.name == "host-060"));
        assert!(out.truncated > 0);
        assert_eq!((out.anomaly_kept, out.anomaly_total), (1, 1));
    }

    #[test]
    fn locked_outranks_unreachable_when_overflowing() {
        use super::super::row_budget::crush;
        // 300 probed rows: mild `unreachable` everywhere middle except one
        // severe `locked` at 250 — only 50 middle anomalies fit.
        let recs: Vec<Record> = (0..300)
            .map(|i| Record {
                name: format!("host-{i:03}"),
                arch: "x86_64".to_owned(),
                product: "sles".to_owned(),
                version: "15-6".to_owned(),
                addons: vec![],
                slot: None,
                lock: Some(if i == 250 {
                    "locked".to_owned()
                } else if (super::super::row_budget::ROW_HEAD
                    ..300 - super::super::row_budget::ROW_TAIL)
                    .contains(&i)
                {
                    "unreachable".to_owned()
                } else {
                    "free".to_owned()
                }),
                pool: None,
                lock_holder: None,
                pool_holder: None,
            })
            .collect();
        assert_eq!(anomaly_severity(&recs[250]), 2);
        assert_eq!(anomaly_severity(&recs[41]), 1);
        assert_eq!(anomaly_severity(&recs[0]), 0);
        let out = crush(
            recs,
            |r| {
                (
                    r.name.clone(),
                    r.arch.clone(),
                    r.product.clone(),
                    r.version.clone(),
                    r.addons.clone(),
                    r.slot.clone(),
                    r.lock.clone(),
                    r.pool.clone(),
                )
            },
            anomaly_severity,
        );
        let names: Vec<_> = out.kept.iter().map(|r| r.name.as_str()).collect();
        assert!(names.contains(&"host-250"), "severe locked survives");
        assert!(!names.contains(&"host-200"), "mild unreachable drops");
        assert_eq!((out.anomaly_kept, out.anomaly_total), (50, 250));
    }

    #[test]
    fn footer_shows_pre_window_total_when_paged() {
        let recs = crush_records();
        let total = recs.len();
        let windowed = recs[50..100].to_vec();
        let out = render_table(&windowed, false, false, false, total);
        assert!(out.ends_with("50 of 152 refhost(s)"), "{out}");
    }

    #[tokio::test]
    async fn row_budget_json_emits_envelope() {
        use crate::commands::testkit::matches;
        let mut yaml = String::from("default:\n");
        for i in 0..150 {
            yaml.push_str(&format!(
                "  - name: host-{i:03}\n    arch: x86_64\n    product:\n      name: sles\n      version:\n        major: 15\n        minor: 6\n"
            ));
        }
        let (mut session, buf, _dir) = session_with_refhosts_file(&yaml);
        let args = matches(&ListRefhosts, &["--json"]);
        ListRefhosts.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        let parsed: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        let obj = parsed.as_object().unwrap();
        assert!(obj.contains_key("rows"), "{out}");
        assert!(obj.contains_key("truncation"), "{out}");
        let rows = obj["rows"].as_array().unwrap();
        assert!(
            rows.len() <= super::super::row_budget::ROW_CAP,
            "{}",
            rows.len()
        );
        assert!(rows.iter().any(|r| r["name"] == "host-000"), "{out}");
        assert!(rows.iter().any(|r| r["name"] == "host-149"), "{out}");
        assert!(!rows.iter().any(|r| r["name"] == "host-060"), "{out}");
        assert!(!out.contains("…[truncated"), "no trailing plaintext: {out}");
    }

    #[tokio::test]
    async fn call_crushes_large_inventory_with_notice() {
        use crate::commands::testkit::matches;
        let mut yaml = String::from("default:\n");
        for i in 0..150 {
            yaml.push_str(&format!(
                "  - name: host-{i:03}\n    arch: x86_64\n    product:\n      name: sles\n      version:\n        major: 15\n        minor: 6\n"
            ));
        }
        let (mut session, buf, _dir) = session_with_refhosts_file(&yaml);
        let args = matches(&ListRefhosts, &[]);
        ListRefhosts.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(
            out.lines()
                .last()
                .is_some_and(|l| l.starts_with("…[truncated")),
            "{out}"
        );
        assert!(
            out.contains("--limit/--offset/--name/--arch/--product/--version/--addon"),
            "{out}"
        );
        assert!(
            out.contains("host-000") && out.contains("host-149"),
            "{out}"
        );
        assert!(!out.contains("host-060"), "middle row dropped: {out}");
    }

    #[test]
    fn json_help_mentions_truncation() {
        let base = clap::Command::new("list_refhosts").no_binary_name(true);
        let mut cmd = ListRefhosts.configure(base);
        let help = cmd.render_help().to_string();
        assert!(help.contains("truncation"), "{help}");
        assert!(help.contains("envelope"), "{help}");
        assert!(help.contains("valid JSON"), "{help}");
    }

    #[tokio::test]
    async fn middle_row_recoverable_via_offset_limit() {
        use crate::commands::testkit::matches;
        let mut yaml = String::from("default:\n");
        for i in 0..150 {
            yaml.push_str(&format!(
                "  - name: host-{i:03}\n    arch: x86_64\n    product:\n      name: sles\n      version:\n        major: 15\n        minor: 6\n"
            ));
        }
        let (mut session, buf, _dir) = session_with_refhosts_file(&yaml);
        let args = matches(&ListRefhosts, &["--offset", "50", "--limit", "50"]);
        ListRefhosts.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(
            out.contains("host-060"),
            "paged middle row must appear: {out}"
        );
        assert!(
            !out.contains("…[truncated"),
            "50-row window fits budget: {out}"
        );
        assert!(out.contains("50 of 150 refhost(s)"), "{out}");
    }

    #[tokio::test]
    async fn free_window_reports_pre_window_totals() {
        use crate::commands::testkit::matches;
        // Tiny inventory so the --free probes fail fast (unresolvable names);
        // windowing must happen before probing and the footer must still name
        // the pre-window matched total. A pure window emits only the probe
        // note, never a truncation notice with fabricated anomaly counts.
        let mut yaml = String::from("default:\n");
        for i in 0..5 {
            yaml.push_str(&format!(
                "  - name: host-{i:03}\n    arch: x86_64\n    product:\n      name: sles\n      version:\n        major: 15\n        minor: 6\n"
            ));
        }
        let (mut session, buf, _dir) = session_with_refhosts_file(&yaml);
        let args = matches(&ListRefhosts, &["--free", "--offset", "1", "--limit", "2"]);
        ListRefhosts.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(
            out.contains("host-001") && out.contains("host-002"),
            "{out}"
        );
        assert!(
            !out.contains("host-000") && !out.contains("host-004"),
            "{out}"
        );
        assert!(out.contains("2 of 5 refhost(s)"), "{out}");
        assert!(
            out.lines()
                .last()
                .is_some_and(|l| l.starts_with("…[probed")),
            "probed window notices the unprobed remainder: {out}"
        );
        assert!(out.contains("probed 2 of 5 hosts"), "{out}");
        assert!(
            !out.contains("…[truncated"),
            "user windowing alone never truncates: {out}"
        );
        assert!(
            !out.contains("anomalies kept"),
            "probe note carries no fabricated anomaly counts: {out}"
        );
    }

    #[tokio::test]
    async fn free_limit_json_emits_probe_envelope_without_truncation() {
        use crate::commands::testkit::matches;
        // `--free --limit 10 --json` over 150 hosts: windowed 10 fits the row
        // budget, so no truncation envelope — only a probe object, and stdout
        // stays one valid JSON document.
        let mut yaml = String::from("default:\n");
        for i in 0..150 {
            yaml.push_str(&format!(
                "  - name: host-{i:03}\n    arch: x86_64\n    product:\n      name: sles\n      version:\n        major: 15\n        minor: 6\n"
            ));
        }
        let (mut session, buf, _dir) = session_with_refhosts_file(&yaml);
        let args = matches(&ListRefhosts, &["--free", "--limit", "10", "--json"]);
        ListRefhosts.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        let parsed: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        let obj = parsed.as_object().unwrap();
        assert!(obj.contains_key("rows"), "{out}");
        assert!(!obj.contains_key("truncation"), "{out}");
        assert!(obj.contains_key("probe"), "{out}");
        assert_eq!(obj["probe"]["probed"], 10, "{out}");
        assert_eq!(obj["probe"]["total"], 150, "{out}");
        assert_eq!(obj["rows"].as_array().unwrap().len(), 10, "{out}");
        assert!(!out.contains("…[truncated"), "{out}");
        assert!(!out.contains("…[probed"), "{out}");
    }

    /// Every mock connection [`mock_target`] built for a host named `seen-*`,
    /// with the connect budget its config carried.
    static SEEN_HANDLES: std::sync::Mutex<Vec<(String, u64, mtui_hosts::MockConnection)>> =
        std::sync::Mutex::new(Vec::new());

    /// A [`Connector`] over mock connections, by host-name marker: `locked`
    /// holds an operation lock, `hang` never answers, `badprod` has a product
    /// file no system parse can read, anything else is free.
    fn mock_target(config: &mtui_config::Config, name: &str) -> Target {
        use mtui_hosts::{MockConnection, TARGET_LOCK_PATH};
        let mut conn = MockConnection::new(name);
        if name.contains("hang") {
            conn = conn.with_sftp_session_delay(std::time::Duration::from_secs(86_400));
        }
        if name.contains("badprod") {
            conn = conn
                .with_listing("/etc/products.d", ["SLES.prod"])
                .with_link("/etc/products.d/baseproduct", "SLES.prod")
                .with_file(
                    "/etc/products.d/SLES.prod",
                    b"<product><name>x</product>".to_vec(),
                );
        }
        if name.starts_with("seen-") {
            SEEN_HANDLES.lock().unwrap().push((
                name.to_owned(),
                config.connect_timeout,
                conn.clone(),
            ));
        }
        if name.contains("locked") {
            conn = conn.with_file(TARGET_LOCK_PATH, b"1700000000:alice:4242:busy".to_vec());
        }
        Target::with_connection_and_config(config, name, TargetState::Enabled, Box::new(conn))
    }

    fn records(names: &[&str]) -> Vec<Record> {
        names
            .iter()
            .map(|name| Record {
                name: (*name).to_owned(),
                arch: "x86_64".to_owned(),
                product: "sles".to_owned(),
                version: "15-6".to_owned(),
                addons: vec![],
                slot: None,
                lock: None,
                pool: None,
                lock_holder: None,
                pool_holder: None,
            })
            .collect()
    }

    fn locks(records: &[Record]) -> Vec<(&str, Option<&str>)> {
        records
            .iter()
            .map(|r| (r.name.as_str(), r.lock.as_deref()))
            .collect()
    }

    fn fleet_yaml(names: &[&str]) -> String {
        let mut yaml = String::from("default:\n");
        for name in names {
            yaml.push_str(&format!(
                "  - name: {name}\n    arch: x86_64\n    product:\n      name: sles\n      version:\n        major: 15\n        minor: 6\n"
            ));
        }
        yaml
    }

    #[tokio::test(start_paused = true)]
    async fn a_hanging_host_is_unknown_once_the_deadline_passes() {
        let mut config = mtui_config::Config::default();
        config.probe_timeout = 5;
        let mut recs = records(&["free-a", "hang-b", "locked-c"]);
        let start = tokio::time::Instant::now();
        let cutoff = probe_locks(
            &ProbeConfig::new(&config),
            &mut recs,
            mock_target,
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(start.elapsed(), std::time::Duration::from_secs(5));
        assert_eq!(
            locks(&recs),
            vec![
                ("free-a", Some("free")),
                ("hang-b", Some("unknown")),
                ("locked-c", Some("locked")),
            ]
        );
        assert_eq!(
            cutoff,
            Some(Cutoff {
                stop: ProbeStop::Deadline(5),
                unresolved: 1,
                probed: 3,
            })
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancel_stops_the_probe_before_its_deadline() {
        let config = mtui_config::Config::default();
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            stop.cancel();
        });
        let mut recs = records(&["free-a", "hang-b"]);
        let start = tokio::time::Instant::now();
        let cutoff = probe_locks(&ProbeConfig::new(&config), &mut recs, mock_target, &cancel).await;
        assert_eq!(start.elapsed(), std::time::Duration::from_secs(1));
        assert_eq!(
            locks(&recs),
            vec![("free-a", Some("free")), ("hang-b", Some("unknown"))]
        );
        let cutoff = cutoff.expect("cancelled with a host unresolved");
        assert_eq!(cutoff.stop, ProbeStop::Cancelled);
        let err = outcome(Some(cutoff)).expect_err("a cancel is not a success");
        assert_eq!(
            err.to_string(),
            "cancelled: list_refhosts --free stopped with 1 of 2 hosts unresolved"
        );
        let deadline = Cutoff {
            stop: ProbeStop::Deadline(30),
            ..cutoff
        };
        assert!(outcome(Some(deadline)).is_ok(), "a deadline still lists");
        assert!(outcome(None).is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn host_listing_names_a_deadline_cut_first_and_in_json() {
        use crate::commands::testkit::matches;
        let (mut session, buf, _dir) =
            session_with_refhosts_file(&fleet_yaml(&["free-a", "hang-b"]));
        for argv in [&["--free"][..], &["--free", "--json"][..]] {
            let args = matches(&ListRefhosts, argv);
            ListRefhosts
                .call_with(&mut session, &args, mock_target)
                .await
                .expect("a deadline cut still lists");
        }
        let out = buf.contents();
        assert!(
            out.starts_with(
                "warning: the --free probe hit its 30s deadline ([connection] probe_timeout): \
                 1 of 2 hosts unresolved, shown as unknown\n"
            ),
            "{out}"
        );
        let json = &out[out.find("\n{").expect("a JSON envelope follows the table") + 1..];
        let env: Value = serde_json::from_str(json.trim()).unwrap();
        assert_eq!(
            env["probe"],
            json!({"probed": 2, "total": 2, "stopped": "deadline", "deadline_secs": 30,
                   "unresolved": 1})
        );
        assert_eq!(env["rows"][1]["lock"], "unknown", "{json}");
    }

    #[tokio::test(start_paused = true)]
    async fn probe_dials_once_and_skips_the_session_setup_parse() {
        use mtui_hosts::MockSftpOp;
        let config = mtui_config::Config::default();
        let mut recs = records(&["seen-badprod-1"]);
        probe_locks(
            &ProbeConfig::new(&config),
            &mut recs,
            mock_target,
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(locks(&recs), vec![("seen-badprod-1", Some("free"))]);
        let seen: Vec<_> = SEEN_HANDLES
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, ..)| name == "seen-badprod-1")
            .cloned()
            .collect();
        assert_eq!(seen.len(), 1, "one target per host");
        let parses = seen[0]
            .2
            .sftp_ops()
            .into_iter()
            .filter(|op| *op == MockSftpOp::Listdir("/etc/products.d".into()))
            .count();
        assert_eq!(
            parses, 0,
            "a survey runs no system parse, so no parse retry"
        );
    }

    #[tokio::test]
    async fn probe_caps_the_connect_budget_below_the_session_one() {
        let mut config = mtui_config::Config::default();
        config.connect_timeout = 60;
        let mut recs = records(&["seen-budget-1"]);
        probe_locks(
            &ProbeConfig::new(&config),
            &mut recs,
            mock_target,
            &CancellationToken::new(),
        )
        .await;
        let budgets: Vec<u64> = SEEN_HANDLES
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, ..)| name == "seen-budget-1")
            .map(|(_, secs, _)| *secs)
            .collect();
        assert_eq!(budgets, vec![PROBE_CONNECT_SECS]);
        config.connect_timeout = 3;
        assert_eq!(ProbeConfig::new(&config).get().connect_timeout, 3);
        assert_eq!(
            config.connect_timeout, 3,
            "the session's config is untouched"
        );
    }
}
