//! The `review_state` command — renders [`crate::review`] for one or more
//! updates, without loading them.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use clap::{Arg, ArgAction, ArgMatches};
use futures::stream::{self, StreamExt};
use mtui_datasources::sanitize_url;
use mtui_types::sanitize::{QUOTE_LIMIT, one_line_list};
use serde::Serialize;

use crate::command::{Command, Scope};
use crate::commands::support::one_line;
use crate::error::{CommandError, CommandResult};
use crate::review::{
    COMPOSED_NOTE, Composition, Failure, Field, GroupReview, Owner, ReadContext, TEXT_LIMIT,
    Template, UpdateReview, parse_target, read_update,
};
use crate::route::{
    CALL_BINARIES, Route, RouteContext, render as render_route, route_of, within_call_budget,
};
use crate::session::Session;

use super::updates::{MineWording, resolve_mine};

/// The wall-clock budget of one source's read for one update; a read past it
/// is a failure of that source alone.
pub(crate) const SOURCE_BUDGET: Duration = Duration::from_secs(120);
/// Updates read at once.
const CONCURRENCY: usize = 4;
/// Head characters the table shows (`--json` carries the whole sha).
const HEAD_WIDTH: usize = 12;

const REVIEW_STATE_MINE: MineWording = MineWording {
    only: "only {login} counts as mine",
    remedy: "set [obs] user, fix the oscrc or the [gitea] token, or drop --mine",
    no_token: "set [obs] user, fix the oscrc or set a [gitea] token, or drop --mine",
};

/// Reads, for each update, who holds its QA review, whether that review's
/// verdict is still owed, and whether its template matches the update —
/// without loading it, assigning it or regenerating anything. Session-level,
/// hence [`Scope::Single`].
pub struct ReviewState;

#[async_trait]
impl Command for ReviewState {
    fn name(&self) -> &'static str {
        "review_state"
    }

    fn about(&self) -> Option<&'static str> {
        Some(
            "Shows who holds an update's QA review, whether its verdict is owed and whether \
             its template is current, without loading it. For an SLFO update it also names the \
             products composing its binaries and, with --route, where each binary ships.",
        )
    }

    fn scope(&self) -> Scope {
        Scope::Single
    }

    fn reads_resolved_report(&self) -> bool {
        false
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        cmd.after_help(
            "The SLFO gate is read from the pull request's reviews. approve, reject and assign \
             count a decision comment as \"already decided\" only while those reviews do not \
             show the group's review owed again, yet the two can still disagree: a pull request \
             approved with no decision comment is approved here but still open to approve, and \
             assign's review-requested guard reads the requested reviewers. BASE is the pull \
             request's base branch as Gitea names it; for an SLFO RRID it must be \
             slfo-<codestream> (slfo-1.2 for SUSE:SLFO:1.2:<n>), for an SLFO_Kernel RRID \
             slfo-kernel-<codestream> (slfo-kernel-1.0 for SUSE:SLFO_Kernel:1.0:<n>), or \
             the row fails. Under the table, each SLFO row has a line \
             \"composed: <update>: <products>\" naming the products whose install targets in \
             the published document list its binaries, \"none (minimal report with nothing \
             to install: <reason>)\", the reason followed by \"; TeReGen searched \
             <repositories>\" if the document names any, when that document is at the pull request \
             head and carries install.no_targets and no install target, or \
             \"unknown: <reason>\" when no \
             document at the pull request head could be read. A line \
             \"not composed: <update>: <binaries>\" follows it when that document lists, in \
             install.not_composed, the built binaries no product repository lists on any \
             architecture (\"none\" when it lists none; ten names, then a count); \
             without that list the report does not say which those are. A missing \
             template reads \"missing (<code>): <error>\" when TeReGen gave a code for the \
             failed generation job; for no_qa_rpms, none of the update's RPMs being in its QA \
             repositories, a line \"no_qa_rpms: <update>: ...\" follows that names the \
             repositories TeReGen searched and the binaries and source packages it reports as \
             built, each part only when TeReGen sends it, and no line when it sends none of them. \
             --route keeps the product-composer files of a product branch for the \
             session once it has read them: a later change to them is seen only by a \
             new session. A failed read is not kept: the next call reads again. A \
             medium is named when it composes the binary on at least one architecture, and \
             not found is not \"not shipped\", since a binary can be named differently from \
             its source. A pull request URL, or an update whose template is stale or missing, \
             names no binaries, so pass --binary; those names are not checked against the \
             update. A composer file that cannot be read fails the call. A route shows at \
             most 20 binaries, those no composer file composes first, and counts the rest by \
             class; the routes of one call show at most 40 between them, in the order the \
             updates are named, so route a large update in a call of its own.",
        )
        .arg(
            Arg::new("update")
                .num_args(1..)
                .required(true)
                .action(ArgAction::Append)
                .value_name("RRID|PR-URL")
                .help(
                    "an RRID (long or short form) or a Gitea pull request URL; repeatable. An \
                     SLFO or SLFO_Kernel RRID's pull request is the one its published document \
                     names; a pull request URL names no RRID, so its template column is n/a",
                ),
        )
        .arg(
            Arg::new("mine")
                .long("mine")
                .action(ArgAction::SetTrue)
                .help(
                    "add a mine column: whether the owner is your OBS login for [obs] \
                     api_url or, with a [gitea] token, its Gitea login",
                ),
        )
        .arg(
            Arg::new("route")
                .long("route")
                .action(ArgAction::SetTrue)
                .help(
                    "add where each binary of an SLFO update ships, by the product-composer \
                     files of its codestream's products ([composer] products): composed (on \
                     which media, on at least one architecture), listed in groups.yml but not \
                     composed, unsorted, PackageHub, \
                     or not found (binary names differ from source names: never read it as not \
                     shipped); n/a for other updates. The binaries are --binary's, else the \
                     published document's install targets and install.not_composed while the \
                     template is current. Files once \
                     read are kept for the session; a failed read is tried again by the \
                     next call",
                ),
        )
        .arg(
            Arg::new("binary")
                .long("binary")
                .value_name("NAME")
                .num_args(1)
                .action(ArgAction::Append)
                .help(
                    "a binary (RPM) name to route instead of the document's, for every SLFO \
                     update named, not checked against the update; repeatable; implies --route",
                ),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help(
                    "print {\"rows\": [...], \"failed\": [...], \"notes\": [...]} instead of the \
                     table; still fails when a lookup failed. Each row's composition groups \
                     an SLFO update's binaries by the products (product, version, archs) \
                     composing them, and its not_composed names the built binaries the \
                     document lists in install.not_composed: known with every name, known \
                     and empty when it lists none, unknown when it does not say. A row \
                     whose document at the pull request head carries \
                     install.no_targets and no install target also has nothing_to_install \
                     {reason, searched, searched_omitted?}. A missing template has code when \
                     TeReGen gave one and, for no_qa_rpms, searched (with searched_omitted?), \
                     and binaries and src_rpms when TeReGen names them: a list left out is \
                     unknown, not empty",
                ),
        )
    }

    fn complete(&self, _session: &Session, text: &str, line: &str) -> Vec<String> {
        super::support::complete_choices(
            &[&["--mine"], &["--route"], &["--binary"], &["--json"]],
            Vec::new(),
            line,
            text,
        )
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        self.call_with_budget(session, args, SOURCE_BUDGET).await
    }
}

/// Whether an update's owner is one of the `--mine` logins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Mine {
    Yes,
    No,
    Unknown,
}

impl std::fmt::Display for Mine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Yes => "yes",
            Self::No => "no",
            Self::Unknown => "?",
        })
    }
}

/// The review groups the table shows: testers, not automation.
fn testers(review: &UpdateReview) -> Option<Vec<&GroupReview>> {
    match &review.reviews {
        Field::Known(all) => Some(all.iter().filter(|g| !g.automated).collect()),
        _ => None,
    }
}

fn mine_of(review: &UpdateReview, logins: &[String]) -> Mine {
    let Some(groups) = testers(review) else {
        return Mine::Unknown;
    };
    if groups
        .iter()
        .any(|g| matches!(&g.owner, Owner::Known { login } if logins.contains(login)))
    {
        Mine::Yes
    } else if groups
        .iter()
        .any(|g| matches!(g.owner, Owner::Unknown | Owner::Disputed { .. }))
    {
        Mine::Unknown
    } else {
        Mine::No
    }
}

#[derive(Serialize)]
struct JsonRow<'a> {
    #[serde(flatten)]
    review: &'a UpdateReview,
    #[serde(skip_serializing_if = "Option::is_none")]
    mine: Option<Mine>,
    #[serde(skip_serializing_if = "Option::is_none")]
    route: Option<&'a Route>,
}

impl ReviewState {
    /// The [`Command::call`] body with the per-source budget injected, so a
    /// test can time a source out without waiting minutes.
    pub(crate) async fn call_with_budget(
        &self,
        session: &mut Session,
        args: &ArgMatches,
        budget: Duration,
    ) -> CommandResult {
        let raw: Vec<String> = args
            .get_many::<String>("update")
            .map(|v| v.cloned().collect())
            .unwrap_or_default();
        // Every argument is checked before any request.
        let targets = raw
            .iter()
            .map(|r| parse_target(r))
            .collect::<Result<Vec<_>, _>>()
            .map_err(CommandError::Other)?;
        let as_json = args.get_flag("json");
        let given: Vec<String> = args
            .get_many::<String>("binary")
            .map(|v| v.cloned().collect())
            .unwrap_or_default();
        if given.iter().any(|b| one_line(b, None).trim().is_empty()) {
            return Err(CommandError::Other(
                "--binary takes a binary name, not an empty one".to_owned(),
            ));
        }
        // No RPM name holds any of these, so such a value could only read as "not found".
        if given
            .iter()
            .any(|b| b.contains(char::is_whitespace) || one_line(b, None) != **b)
        {
            return Err(CommandError::Other(
                "--binary takes one binary name, without whitespace, control or invisible characters"
                    .to_owned(),
            ));
        }
        let routed = (args.get_flag("route") || !given.is_empty()).then(|| targets.clone());
        let mut notes = Vec::new();
        let logins = if args.get_flag("mine") {
            let mine = resolve_mine(session, &REVIEW_STATE_MINE).await?;
            notes.extend(mine.note);
            Some(mine.logins)
        } else {
            None
        };
        let http = session
            .http_client()
            .map_err(|e| CommandError::Other(format!("could not build an HTTP client: {e}")))?;
        let route_ctx = RouteContext {
            config: session.config.clone(),
            http: http.clone(),
            cache: session.composer_cache(),
            reads: crate::route::CallReads::default(),
            budget,
        };
        let ctx = ReadContext {
            config: session.config.clone(),
            http,
            budget,
            obs_realm: Arc::default(),
        };
        let total = targets.len();
        // Eager, with owned inputs: a lazy `map` trips a higher-ranked-lifetime limit.
        let reads: Vec<_> = raw
            .iter()
            .map(|raw| one_line(&sanitize_url(raw), Some(TEXT_LIMIT)))
            .zip(targets)
            .map(|(shown, target)| {
                let ctx = ctx.clone();
                async move { read_update(&ctx, shown, target, &[]).await }
            })
            .collect();
        let (done, mut cancelled) = until_cancelled(reads, &session.cancel_token()).await;
        let mut failed: Vec<Failure> = Vec::new();
        for review in &done {
            failed.extend(review.failures.iter().cloned());
            notes.extend(review.notes.iter().cloned());
        }
        // A cancelled read drops rows, so the targets no longer line up.
        let mut routes: Option<Vec<Option<Route>>> = match routed {
            Some(targets) if !cancelled => {
                let reads: Vec<_> = done
                    .iter()
                    .zip(&targets)
                    .enumerate()
                    .map(|(i, (review, target))| {
                        let read = route_of(&route_ctx, review, target, &given);
                        async move { (i, read.await) }
                    })
                    .collect();
                let (read, stopped) = until_cancelled(reads, &session.cancel_token()).await;
                cancelled = stopped;
                let mut routes: Vec<Option<Route>> = done.iter().map(|_| None).collect();
                for (i, (route, failures)) in read {
                    failed.extend(failures);
                    routes[i] = Some(route);
                }
                Some(routes)
            }
            _ => None,
        };
        let cut = routes
            .iter_mut()
            .map(|routes| within_call_budget(routes.iter_mut().flatten()))
            .sum::<usize>();
        if cut > 0 {
            notes.push(format!(
                "a call routes at most {CALL_BINARIES} binaries, so {cut} route(s) count \
                 binaries they do not show: route such an update in a call of its own"
            ));
        }
        let mines: Vec<Option<Mine>> = done
            .iter()
            .map(|r| logins.as_ref().map(|l| mine_of(r, l)))
            .collect();
        if as_json {
            let rows: Vec<JsonRow<'_>> = done
                .iter()
                .zip(&mines)
                .enumerate()
                .map(|(i, (review, mine))| JsonRow {
                    review,
                    mine: *mine,
                    route: routes.as_ref().and_then(|r| r[i].as_ref()),
                })
                .collect();
            let doc = serde_json::json!({"rows": rows, "failed": failed, "notes": notes});
            session.display.println(
                &serde_json::to_string_pretty(&doc).expect("serialising review rows is infallible"),
            );
        } else {
            let routed: Vec<String> = routes
                .iter()
                .flat_map(|routes| done.iter().zip(routes))
                .filter_map(|(review, route)| Some(render_route(review, route.as_ref()?)))
                .flatten()
                .collect();
            for line in render_table(&done, &mines, &routed, &failed, &notes) {
                session.display.println(&line);
            }
        }
        if cancelled {
            // Every update was read when the cancel came during the routes.
            let read = match &routes {
                Some(routes) => format!(
                    "the routes of {} of {total} updates",
                    routes.iter().flatten().count()
                ),
                None => format!("{} of {total} updates", done.len()),
            };
            let (alone, after) = (format!("read {read}"), format!("after reading {read}"));
            if failed.is_empty() {
                return Err(CommandError::Cancelled(alone));
            }
            // A failure collected before the cancel outranks it.
            return Err(CommandError::Other(format!(
                "{} lookup(s) failed, so the rows above are incomplete; cancelled {after}",
                failed.len()
            )));
        }
        if failed.is_empty() {
            Ok(())
        } else {
            Err(CommandError::Other(format!(
                "{} lookup(s) failed, so the rows above are incomplete",
                failed.len()
            )))
        }
    }
}

/// Run `reads` at most [`CONCURRENCY`] at a time until all finish or `cancel`
/// fires; returns the finished ones in input order and whether it was cancelled.
/// Unordered, so a cancel keeps every finished read, not only those ahead of
/// the slowest.
pub(crate) async fn until_cancelled<T, F: std::future::Future<Output = T>>(
    reads: Vec<F>,
    cancel: &tokio_util::sync::CancellationToken,
) -> (Vec<T>, bool) {
    let mut pending = stream::iter(
        reads
            .into_iter()
            .enumerate()
            .map(|(i, read)| async move { (i, read.await) }),
    )
    .buffer_unordered(CONCURRENCY);
    let mut done = Vec::new();
    let mut cancelled = false;
    loop {
        tokio::select! {
            biased;
            next = pending.next() => match next {
                Some(read) => done.push(read),
                None => break,
            },
            () = cancel.cancelled() => {
                cancelled = true;
                break;
            }
        }
    }
    done.sort_by_key(|(i, _)| *i);
    (done.into_iter().map(|(_, r)| r).collect(), cancelled)
}

/// One cell over the tester groups: `?` when the reviews could not be read,
/// `-` when there are none, the value for one, `group:value` for several.
fn per_group(review: &UpdateReview, cell: impl Fn(&GroupReview) -> String) -> String {
    match testers(review) {
        None => "?".to_owned(),
        Some(groups) if groups.is_empty() => "-".to_owned(),
        Some(groups) if groups.len() == 1 => cell(groups[0]),
        Some(groups) => groups
            .iter()
            .map(|g| format!("{}:{}", g.group, cell(g)))
            .collect::<Vec<_>>()
            .join(", "),
    }
}

fn since_cell(review: &UpdateReview) -> String {
    if !review.in_review() {
        return review.state_since.to_string();
    }
    match testers(review) {
        None => "?".to_owned(),
        Some(groups) if groups.is_empty() => "-".to_owned(),
        Some(groups) => {
            // RFC 3339-shaped times order as strings.
            let latest = groups
                .iter()
                .filter_map(|g| match &g.since {
                    Field::Known(t) => Some(t.as_str()),
                    _ => None,
                })
                .max();
            match latest {
                Some(t) => t.to_owned(),
                None if groups.iter().any(|g| g.since == Field::Unknown) => "?".to_owned(),
                None => "-".to_owned(),
            }
        }
    }
}

pub(crate) fn row_cells(review: &UpdateReview, mine: Option<Mine>) -> Vec<String> {
    let mut cols = vec![
        review.update.clone(),
        per_group(review, |g| g.owner.to_string()),
    ];
    if let Some(mine) = mine {
        cols.push(mine.to_string());
    }
    let gate = if review.in_review() {
        per_group(review, |g| g.gate.to_string())
    } else {
        review.state.to_string()
    };
    cols.extend([
        gate,
        since_cell(review),
        review.created.to_string(),
        review.head.to_string().chars().take(HEAD_WIDTH).collect(),
        review.base.to_string(),
        review.template.to_string(),
    ]);
    cols
}

/// The rows, the `composed:` lines and their note, the `no_qa_rpms:` lines,
/// `routed`, the failures, then the other notes.
fn render_table(
    reviews: &[UpdateReview],
    mines: &[Option<Mine>],
    routed: &[String],
    failed: &[Failure],
    notes: &[String],
) -> Vec<String> {
    let with_mine = mines.iter().any(Option::is_some);
    let mut header = vec!["UPDATE", "OWNER"];
    if with_mine {
        header.push("MINE");
    }
    header.extend(["GATE", "SINCE", "CREATED", "HEAD", "BASE", "TEMPLATE"]);
    let table: Vec<Vec<String>> = reviews
        .iter()
        .zip(mines)
        .map(|(r, m)| row_cells(r, *m))
        .collect();
    let widths: Vec<usize> = (0..header.len())
        .map(|i| {
            table
                .iter()
                .map(|cols| cols[i].chars().count())
                .chain([header[i].len()])
                .max()
                .unwrap_or(0)
        })
        .collect();
    let line = |cols: Vec<&str>| {
        cols.iter()
            .zip(&widths)
            .map(|(c, w)| format!("{c:<w$}"))
            .collect::<Vec<_>>()
            .join("  ")
            .trim_end()
            .to_owned()
    };
    let mut out = vec![line(header)];
    out.extend(
        table
            .iter()
            .map(|cols| line(cols.iter().map(String::as_str).collect())),
    );
    for review in reviews {
        match &review.composition {
            Composition::NotApplicable => {}
            Composition::Unknown { reason } => {
                out.push(format!("composed: {}: unknown: {reason}", review.update));
            }
            known => out.push(format!(
                "composed: {}: {}",
                review.update,
                review
                    .nothing_to_install
                    .as_ref()
                    .map_or_else(|| known.to_string(), |nothing| nothing.composed(true))
            )),
        }
        if let Some(names) = review.composition.not_composed() {
            let names = match names {
                [] => "none".to_owned(),
                names => one_line_list(names, QUOTE_LIMIT),
            };
            out.push(format!("not composed: {}: {names}", review.update));
        }
    }
    if reviews.iter().any(UpdateReview::may_hide_binaries) {
        out.push(format!("note: {COMPOSED_NOTE}"));
    }
    out.extend(reviews.iter().filter_map(|r| match &r.template {
        Template::Missing {
            no_qa_rpms: Some(found),
            ..
        } => Some(format!("no_qa_rpms: {}: {}", r.update, found.line()?)),
        _ => None,
    }));
    out.extend(routed.iter().cloned());
    if !failed.is_empty() {
        out.push("could not read:".to_owned());
        out.extend(
            failed
                .iter()
                .map(|f| format!("  {}: {}: {}", f.update, f.source, f.reason)),
        );
    }
    out.extend(notes.iter().map(|n| format!("note: {n}")));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testkit::teregen::document_json;
    use crate::commands::testkit::{Buffer, empty_session, matches, session_with_hosts};
    use crate::route::MAX_BINARIES;
    use serde_json::{Value, json};
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const SLFO: &str = "SUSE:SLFO:1.2:7";
    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
    const PR: &str = "/api/v1/repos/products/SLFO/pulls/7";
    /// Nothing listens on the discard port.
    const DEAD: &str = "http://127.0.0.1:9";

    fn ts(day: u32) -> String {
        format!("2026-01-{day:02}T00:00:00+00:00")
    }

    fn point_at(session: &mut Session, server: &MockServer) {
        session.config.teregen_api = server.uri();
        session.config.teregen_api_v2 = format!("{}/v2", server.uri());
        session.config.gitea_url = server.uri();
        session.config.gitea_token = "tok".to_owned();
        session.config.obs_api_url = server.uri();
    }

    /// A session with a loaded template and a host, its sources at `server`.
    fn session_for(server: &MockServer) -> (Session, Buffer) {
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:9:9", &["h1"], "ok");
        point_at(&mut session, server);
        (session, buf)
    }

    async fn get(server: &MockServer, at: &str, response: ResponseTemplate) {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(response)
            .mount(server)
            .await;
    }

    fn ok(body: Value) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(body)
    }

    async fn mount_status(server: &MockServer, rrid: &str, body: Value) {
        get(server, &format!("/reports/{rrid}/status"), ok(body)).await;
    }

    async fn mount_template(server: &MockServer, rrid: &str) {
        mount_status(
            server,
            rrid,
            json!({"template": true, "minion_state": "finished"}),
        )
        .await;
    }

    /// The published SLFO document, naming pull request `number` under
    /// `gitea` at `commit`.
    async fn mount_slfo_document_at(server: &MockServer, gitea: &str, number: u64, commit: &str) {
        let origin = format!(
            r#""origin": {{"api": "{gitea}/api/v1/repos/products/SLFO/pulls/{number}", "commit": "{commit}"}}"#
        );
        let doc = document_json(SLFO, "slfo").replace(r#""origin": {}"#, &origin);
        get(
            server,
            &format!("/v2/reports/{SLFO}"),
            ResponseTemplate::new(200).set_body_string(doc),
        )
        .await;
    }

    async fn mount_slfo_document(server: &MockServer, number: u64, commit: &str) {
        mount_slfo_document_at(server, &server.uri(), number, commit).await;
    }

    /// The pull request, its one page of `reviews` and its `comments`.
    async fn mount_pull(server: &MockServer, reviews: Value, comments: Value) {
        get(
            server,
            PR,
            ok(
                json!({"state": "open", "created_at": ts(1), "head": {"sha": HEAD},
                      "base": {"ref": "slfo-1.2"}}),
            ),
        )
        .await;
        for (page, body) in [("1", reviews), ("2", json!([]))] {
            Mock::given(method("GET"))
                .and(path(format!("{PR}/reviews")))
                .and(query_param("page", page))
                .respond_with(ok(body))
                .mount(server)
                .await;
        }
        get(
            server,
            "/api/v1/repos/products/SLFO/issues/7/comments",
            ok(comments),
        )
        .await;
    }

    fn owed_review() -> Value {
        json!([{"id": 3, "state": "REQUEST_REVIEW", "dismissed": false, "stale": false,
                "submitted_at": ts(3), "user": {"login": "qam-sle-review"}}])
    }

    fn assigned_to(user: &str) -> Value {
        json!([{"body": mtui_datasources::assign_marker(user, "qam-sle"), "updated_at": ts(2)}])
    }

    async fn run_for(session: &mut Session, argv: &[&str], budget: Duration) -> CommandResult {
        ReviewState
            .call_with_budget(session, &matches(&ReviewState, argv), budget)
            .await
    }

    async fn run(session: &mut Session, argv: &[&str]) -> CommandResult {
        run_for(session, argv, Duration::from_secs(10)).await
    }

    async fn requests(server: &MockServer) -> Vec<(String, String)> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| (r.method.to_string(), r.url.path().to_owned()))
            .collect()
    }

    fn json_out(buf: &Buffer) -> Value {
        serde_json::from_str(&buf.contents()).expect("--json prints one JSON document")
    }

    fn first_review(out: &Value) -> &Value {
        &out["rows"][0]["reviews"]["value"][0]
    }

    /// The criterion's case: nothing loaded, and nothing is after the read.
    #[tokio::test]
    async fn an_slfo_row_reads_on_an_empty_session() {
        let server = MockServer::start().await;
        mount_template(&server, SLFO).await;
        mount_slfo_document(&server, 7, HEAD).await;
        mount_pull(&server, owed_review(), assigned_to("alice")).await;
        let (mut session, buf) = empty_session();
        point_at(&mut session, &server);

        run(&mut session, &[SLFO]).await.unwrap();

        insta::assert_snapshot!(buf.contents());
        assert!(session.templates.rrids().is_empty());
        assert!(session.targets().names().is_empty());
        let seen = requests(&server).await;
        assert!(seen.iter().all(|(m, _)| m == "GET"), "{seen:?}");
        assert_eq!(seen.len(), 6, "{seen:?}");
    }

    /// A loaded template and its hosts stay as they were; the JSON shape is
    /// pinned here.
    #[tokio::test]
    async fn a_loaded_session_is_left_alone_and_the_json_is_typed() {
        let server = MockServer::start().await;
        mount_template(&server, SLFO).await;
        mount_slfo_document(&server, 7, HEAD).await;
        mount_pull(&server, owed_review(), assigned_to("alice")).await;
        let (mut session, buf) = session_for(&server);
        let loaded = session.templates.rrids();
        let active = session.templates.active_rrid().map(str::to_owned);
        let hosts = session.targets().names();

        run(&mut session, &[SLFO, "--json"]).await.unwrap();

        insta::assert_snapshot!(buf.contents());
        assert_eq!(session.templates.rrids(), loaded);
        assert_eq!(session.templates.active_rrid().map(str::to_owned), active);
        assert_eq!(session.targets().names(), hosts);
        let seen = requests(&server).await;
        assert!(seen.iter().all(|(m, _)| m == "GET"), "{seen:?}");
    }

    /// An SLFO document whose targets compose an architecture its test
    /// platforms omit adds a note, whichever workflow it names.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn an_slfo_arch_the_platforms_omit_is_a_note() {
        let _oscrc = crate::commands::testkit::NoOscrc::set();
        for workflow in ["gitea", "obs"] {
            let server = MockServer::start().await;
            mount_template(&server, SLFO).await;
            mount_pull(&server, owed_review(), json!([])).await;
            let origin = format!(
                r#""origin": {{"api": "{}{PR}", "commit": "{HEAD}"}}"#,
                server.uri()
            );
            let doc = document_json(SLFO, "slfo")
                .replace(r#""origin": {}"#, &origin)
                .replace(r#""workflow": "gitea""#, &format!(r#""workflow": "{workflow}""#))
                .replace(
                    r#""test_platforms": []"#,
                    r#""test_platforms": [{"base": {"class": "SLES", "major": "16", "minor": "0"}, "archs": ["aarch64"]}]"#,
                );
            get(
                &server,
                &format!("/v2/reports/{SLFO}"),
                ResponseTemplate::new(200).set_body_string(doc),
            )
            .await;
            let (mut session, buf) = empty_session();
            point_at(&mut session, &server);
            session.config.obs_api_url = DEAD.to_owned();
            let _ = run(&mut session, &[SLFO, "--json"]).await;
            let out = json_out(&buf);
            let applies = if workflow == "gitea" {
                "known"
            } else {
                "not_applicable"
            };
            assert_eq!(
                out["rows"][0]["composition"]["status"], applies,
                "{workflow}: {out}"
            );
            let notes = out["notes"].as_array().unwrap();
            assert_eq!(notes.len(), 1, "{workflow}: {notes:?}");
            assert!(
                notes[0].as_str().unwrap().starts_with(
                    "SUSE:SLFO:1.2:7: x86_64: install.targets has n v x86_64, but no entry of \
                     install.test_platforms lists it"
                ),
                "{workflow}: {notes:?}"
            );
        }
    }

    /// The trento document as `SLFO`'s, generated from `commit`.
    async fn mount_trento_document(server: &MockServer, commit: &str) {
        let doc = crate::commands::testkit::teregen::trento_document_json(
            SLFO,
            &format!("{}{PR}", server.uri()),
            commit,
        );
        get(
            server,
            &format!("/v2/reports/{SLFO}"),
            ResponseTemplate::new(200).set_body_string(doc),
        )
        .await;
    }

    #[tokio::test]
    async fn a_current_document_names_the_products_composing_each_binary() {
        let server = MockServer::start().await;
        mount_template(&server, SLFO).await;
        mount_trento_document(&server, HEAD).await;
        mount_pull(&server, owed_review(), json!([])).await;
        let (mut session, buf) = session_for(&server);
        run(&mut session, &[SLFO]).await.unwrap();
        let text = buf.contents();
        let at = text
            .lines()
            .position(|l| l == "composed: SUSE:SLFO:1.2:7: SLES-SAP 16.0 only");
        let at = at.unwrap_or_else(|| panic!("{text}"));
        assert_eq!(
            text.lines().nth(at + 1),
            Some(
                "note: composed names only the binaries some product composes; where the \
                 report has no install.not_composed it does not say which built binaries no \
                 product composes"
            ),
            "{text}"
        );

        let (mut session, buf) = session_for(&server);
        run(&mut session, &[SLFO, "--json"]).await.unwrap();
        let out = json_out(&buf);
        let composition = &out["rows"][0]["composition"];
        insta::assert_snapshot!(serde_json::to_string_pretty(composition).unwrap());
        assert_eq!(out["failed"], json!([]));
    }

    /// The document's product and version reach neither the text nor the
    /// JSON as sent.
    #[tokio::test]
    async fn hostile_product_text_reaches_neither_text_nor_json() {
        use crate::commands::testkit::teregen::{
            HOSTILE_SUMMARY, hostile_left, hostile_targets, trento_document_json,
        };
        let server = MockServer::start().await;
        mount_template(&server, SLFO).await;
        let doc = trento_document_json(SLFO, &format!("{}{PR}", server.uri()), HEAD);
        get(
            &server,
            &format!("/v2/reports/{SLFO}"),
            ResponseTemplate::new(200).set_body_string(hostile_targets(&doc)),
        )
        .await;
        mount_pull(&server, owed_review(), json!([])).await;

        let (mut session, buf) = session_for(&server);
        run(&mut session, &[SLFO]).await.unwrap();
        let text = buf.contents();
        assert_eq!(hostile_left(&text), [""; 0], "{text:?}");
        let want = format!("composed: {SLFO}: {HOSTILE_SUMMARY}");
        assert!(text.lines().any(|l| l == want), "{text:?}");

        let (mut session, buf) = session_for(&server);
        run(&mut session, &[SLFO, "--json"]).await.unwrap();
        let raw = buf.contents();
        assert_eq!(hostile_left(&raw), [""; 0], "{raw:?}");
        let on = &json_out(&buf)["rows"][0]["composition"]["groups"][0]["on"][0];
        assert_eq!(on["product"], "SLESX");
        assert_eq!(on["version"], "16.0 forged: line");
    }

    /// Without `update.origin.commit` the document cannot be matched to the
    /// pull request head.
    #[tokio::test]
    async fn a_document_naming_no_commit_leaves_the_composition_unknown() {
        let server = MockServer::start().await;
        mount_template(&server, SLFO).await;
        let doc = crate::commands::testkit::teregen::trento_document_json(
            SLFO,
            &format!("{}{PR}", server.uri()),
            HEAD,
        );
        let mut doc: Value = serde_json::from_str(&doc).unwrap();
        doc["update"]["origin"]
            .as_object_mut()
            .unwrap()
            .remove("commit");
        get(
            &server,
            &format!("/v2/reports/{SLFO}"),
            ResponseTemplate::new(200).set_body_string(doc.to_string()),
        )
        .await;
        mount_pull(&server, owed_review(), json!([])).await;
        let (mut session, buf) = session_for(&server);
        let _ = run(&mut session, &[SLFO, "--json"]).await;
        assert_eq!(
            json_out(&buf)["rows"][0]["composition"],
            json!({"status": "unknown",
                   "reason": "the published document names no update.origin.commit"})
        );
    }

    /// Classic maintenance has no composition and prints no line for it.
    #[tokio::test]
    async fn a_maintenance_update_has_no_composition() {
        let server = MockServer::start().await;
        let (mut session, buf) = session_for(&server);
        session.config.obs_api_url = DEAD.to_owned();
        session.config.teregen_api = DEAD.to_owned();
        let _ = run(&mut session, &["SUSE:Maintenance:9:9", "--json"]).await;
        let out = json_out(&buf);
        assert_eq!(
            out["rows"][0]["composition"],
            json!({"status": "not_applicable"})
        );

        let (mut session, buf) = session_for(&server);
        session.config.obs_api_url = DEAD.to_owned();
        session.config.teregen_api = DEAD.to_owned();
        let _ = run(&mut session, &["SUSE:Maintenance:9:9"]).await;
        assert!(!buf.contents().contains("composed:"), "{}", buf.contents());
    }

    #[tokio::test]
    async fn a_template_on_another_commit_is_stale() {
        let server = MockServer::start().await;
        mount_template(&server, SLFO).await;
        mount_slfo_document(&server, 7, "feedface").await;
        mount_pull(&server, owed_review(), json!([])).await;
        let (mut session, buf) = session_for(&server);
        run(&mut session, &[SLFO, "--json"]).await.unwrap();
        let out = json_out(&buf);
        assert_eq!(out["rows"][0]["template"], json!({"status": "stale"}));
        assert_eq!(
            out["rows"][0]["composition"],
            json!({"status": "unknown", "reason": "the published document was generated from \
                   another commit than the pull request head"})
        );
        assert_eq!(first_review(&out)["owner"], json!({"status": "none"}));
        assert_eq!(
            out["rows"][0]["head"],
            json!({"status": "known", "value": HEAD})
        );
        assert_eq!(out["failed"], json!([]));
    }

    const MINIMAL: &str = "SUSE:SLFO:1.2:8";
    const SEARCHED: &str =
        "https://download.suse.de/ibs/SUSE:/SLFO:/1.2:/PullRequest:/7819:/SLES/product/repo";

    /// Pull request 8 at `HEAD` with a current template, and `document` (given
    /// its API URL) as [`MINIMAL`]'s.
    async fn mount_minimal(server: &MockServer, document: impl Fn(&str) -> String) {
        let pr = "/api/v1/repos/products/SLFO/pulls/8";
        get(
            server,
            pr,
            ok(
                json!({"state": "open", "created_at": ts(1), "head": {"sha": HEAD},
                      "base": {"ref": "slfo-1.2"}}),
            ),
        )
        .await;
        get(server, &format!("{pr}/reviews"), ok(json!([]))).await;
        get(
            server,
            "/api/v1/repos/products/SLFO/issues/8/comments",
            ok(json!([])),
        )
        .await;
        mount_template(server, MINIMAL).await;
        get(
            server,
            &format!("/v2/reports/{MINIMAL}"),
            ResponseTemplate::new(200).set_body_string(document(&format!("{}{pr}", server.uri()))),
        )
        .await;
    }

    fn minimal_at(commit: &str) -> impl Fn(&str) -> String {
        move |api| crate::commands::testkit::teregen::minimal_document_json(MINIMAL, api, commit)
    }

    /// A full and a minimal report side by side: only the minimal row says
    /// so, and the document is read for it once.
    #[tokio::test]
    async fn a_minimal_report_reads_as_none_beside_a_full_one() {
        let server = MockServer::start().await;
        mount_template(&server, SLFO).await;
        mount_slfo_document(&server, 7, HEAD).await;
        mount_pull(&server, owed_review(), json!([])).await;
        mount_minimal(&server, minimal_at(HEAD)).await;

        let (mut session, buf) = session_for(&server);
        run(&mut session, &[SLFO, MINIMAL]).await.unwrap();
        let text = buf.contents();
        let tail: Vec<&str> = text.lines().skip(1).collect();
        assert_eq!(
            tail,
            [
                format!(
                    "SUSE:SLFO:1.2:7  -      owed  {}  {}  0123456789ab  slfo-1.2  current",
                    ts(3),
                    ts(1)
                ),
                format!(
                    "SUSE:SLFO:1.2:8  -      -     -                          {}  0123456789ab  \
                     slfo-1.2  current",
                    ts(1)
                ),
                "composed: SUSE:SLFO:1.2:7: n v only".to_owned(),
                format!(
                    "composed: SUSE:SLFO:1.2:8: none (minimal report with nothing to install: \
                     no product composes this update; TeReGen searched {SEARCHED})"
                ),
                format!("note: {COMPOSED_NOTE}"),
            ],
            "{text}"
        );
        let mut of_minimal: Vec<String> = requests(&server)
            .await
            .into_iter()
            .map(|(_, path)| path)
            .filter(|path| path.contains("1.2:8") || path.contains("/8"))
            .collect();
        of_minimal.sort();
        assert_eq!(
            of_minimal,
            [
                "/api/v1/repos/products/SLFO/issues/8/comments",
                "/api/v1/repos/products/SLFO/pulls/8",
                "/api/v1/repos/products/SLFO/pulls/8/reviews",
                "/reports/SUSE:SLFO:1.2:8/status",
                "/v2/reports/SUSE:SLFO:1.2:8",
            ]
        );

        let (mut session, buf) = session_for(&server);
        run(&mut session, &[SLFO, MINIMAL, "--json"]).await.unwrap();
        let out = json_out(&buf);
        assert_eq!(out["rows"][0].get("nothing_to_install"), None, "{out}");
        let row = &out["rows"][1];
        assert_eq!(
            row["nothing_to_install"],
            json!({"reason": "not_composed", "searched": [SEARCHED]})
        );
        assert_eq!(
            row["composition"],
            json!({"status": "known", "groups": [], "not_composed": {"status": "unknown"}})
        );
        assert_eq!(row["template"], json!({"status": "current"}));
        assert_eq!(out["failed"], json!([]));
    }

    #[tokio::test]
    async fn a_hostile_minimal_report_stays_one_bounded_line() {
        use crate::commands::testkit::teregen::{hostile_no_targets, hostile_no_targets_cleaned};
        let server = MockServer::start().await;
        mount_minimal(&server, |api| hostile_no_targets(&minimal_at(HEAD)(api))).await;
        let (reason, searched) = hostile_no_targets_cleaned();

        let (mut session, buf) = session_for(&server);
        run(&mut session, &[MINIMAL]).await.unwrap();
        let text = buf.contents();
        assert_eq!(
            text.lines().nth(2),
            Some(
                format!(
                    "composed: SUSE:SLFO:1.2:8: none (minimal report with nothing to install: \
                     TeReGen gave the reason \"{reason}\"; TeReGen searched {})",
                    searched.join(", ") + ", and 2 more"
                )
                .as_str()
            ),
            "{text:?}"
        );
        // No note either: a minimal report has no binary to hide.
        assert_eq!(text.lines().count(), 3, "{text:?}");

        let (mut session, buf) = session_for(&server);
        run(&mut session, &[MINIMAL, "--json"]).await.unwrap();
        assert_eq!(
            json_out(&buf)["rows"][0]["nothing_to_install"],
            json!({"reason": reason, "searched": searched, "searched_omitted": 2})
        );
    }

    /// A document with `no_targets` and a target is shown by its composition.
    #[tokio::test]
    async fn no_targets_beside_a_target_changes_nothing() {
        use crate::commands::testkit::teregen::{no_targets_beside_targets, trento_document_json};
        let server = MockServer::start().await;
        mount_minimal(&server, |api| {
            no_targets_beside_targets(&trento_document_json(MINIMAL, api, HEAD))
        })
        .await;

        let (mut session, buf) = session_for(&server);
        run(&mut session, &[MINIMAL]).await.unwrap();
        let text = buf.contents();
        assert_eq!(
            text.lines().skip(2).take(2).collect::<Vec<_>>(),
            [
                "composed: SUSE:SLFO:1.2:8: SLES-SAP 16.0 only".to_owned(),
                format!("note: {COMPOSED_NOTE}"),
            ],
            "{text}"
        );

        let (mut session, buf) = session_for(&server);
        run(&mut session, &[MINIMAL, "--json"]).await.unwrap();
        let out = json_out(&buf);
        assert_eq!(out["rows"][0].get("nothing_to_install"), None, "{out}");
        let groups = out["rows"][0]["composition"]["groups"].as_array().unwrap();
        assert_eq!(groups.len(), 1, "{out}");
    }

    /// A minimal document of another commit says nothing of the update.
    #[tokio::test]
    async fn a_minimal_report_on_another_commit_is_unknown() {
        let server = MockServer::start().await;
        mount_minimal(&server, minimal_at("feedface")).await;
        let (mut session, buf) = session_for(&server);
        run(&mut session, &[MINIMAL]).await.unwrap();
        assert_eq!(
            buf.contents().lines().nth(2),
            Some(
                "composed: SUSE:SLFO:1.2:8: unknown: the published document was generated from \
                 another commit than the pull request head"
            )
        );

        let (mut session, buf) = session_for(&server);
        run(&mut session, &[MINIMAL, "--json"]).await.unwrap();
        let out = json_out(&buf);
        assert_eq!(out["rows"][0]["template"], json!({"status": "stale"}));
        assert_eq!(out["rows"][0]["composition"]["status"], "unknown");
        assert_eq!(out["rows"][0].get("nothing_to_install"), None, "{out}");
    }

    #[tokio::test]
    async fn a_pull_request_url_reads_the_review_and_asks_no_template() {
        let server = MockServer::start().await;
        mount_pull(&server, owed_review(), assigned_to("alice")).await;
        let (mut session, buf) = session_for(&server);
        let url = format!("{}/products/SLFO/pulls/7", server.uri());
        run(&mut session, &[&url, "--json"]).await.unwrap();
        let out = json_out(&buf);
        assert_eq!(
            first_review(&out)["owner"],
            json!({"status": "known", "login": "alice"})
        );
        assert_eq!(first_review(&out)["gate"]["state"], "owed");
        assert_eq!(
            out["rows"][0]["template"],
            json!({"status": "not_applicable"})
        );
        let seen = requests(&server).await;
        assert!(
            seen.iter().all(|(_, p)| !p.starts_with("/reports")),
            "{seen:?}"
        );
        let reason = "a pull request URL names no RRID, so no published document is read";
        assert_eq!(
            out["rows"][0]["composition"],
            json!({"status": "unknown", "reason": reason})
        );

        let (mut session, buf) = session_for(&server);
        run(&mut session, &[&url]).await.unwrap();
        let text = buf.contents();
        let composed: Vec<&str> = text.lines().filter(|l| l.contains("composed")).collect();
        assert_eq!(composed.len(), 1, "{text}");
        assert!(composed[0].starts_with("composed: "), "{text}");
        assert!(
            composed[0].ends_with(&format!("/products/SLFO/pulls/7: unknown: {reason}")),
            "{text}"
        );
    }

    /// A pull request on another host is refused before anything is sent to
    /// it, so the token never travels there.
    #[tokio::test]
    async fn a_foreign_pull_request_is_refused_without_sending_the_token() {
        let trusted = MockServer::start().await;
        let foreign = MockServer::start().await;
        mount_pull(&foreign, owed_review(), json!([])).await;
        let (mut session, buf) = session_for(&trusted);
        let url = format!("{}/products/SLFO/pulls/7", foreign.uri());
        run(&mut session, &[&url, "--json"]).await.unwrap_err();
        let out = json_out(&buf);
        assert_eq!(out["failed"][0]["source"], "gitea");
        assert!(
            out["failed"][0]["reason"]
                .as_str()
                .unwrap()
                .contains("untrusted"),
            "{out}"
        );
        let received = foreign.received_requests().await.unwrap();
        assert!(
            received
                .iter()
                .all(|r| !r.headers.contains_key("authorization")),
            "{received:?}"
        );
        assert!(received.is_empty(), "{received:?}");
    }

    /// Every source fails differently; each failure is named, its cells are
    /// `?`, the rest still render, and the command fails.
    #[tokio::test]
    async fn each_failed_source_is_named_and_fails_the_command() {
        let server = MockServer::start().await;
        mount_template(&server, SLFO).await;
        mount_slfo_document(&server, 7, HEAD).await;
        get(&server, PR, ok(json!({"head": {"sha": HEAD}}))).await;
        get(
            &server,
            &format!("{PR}/reviews"),
            ResponseTemplate::new(503),
        )
        .await;
        get(
            &server,
            "/api/v1/repos/products/SLFO/issues/7/comments",
            ok(json!([])),
        )
        .await;
        mount_status(
            &server,
            "SUSE:SLFO:1.2:8",
            json!({"minion_state": "finished"}),
        )
        .await;
        get(
            &server,
            "/v2/reports/SUSE:SLFO:1.2:8",
            ResponseTemplate::new(404),
        )
        .await;
        let (mut session, buf) = session_for(&server);
        let err = run(&mut session, &[SLFO, "S:S:1.2:8"]).await.unwrap_err();
        insta::assert_snapshot!(buf.contents().replace(&server.uri(), "<server>"));
        assert!(
            matches!(&err, CommandError::Other(m) if m.starts_with("3 lookup(s) failed")),
            "{err:?}"
        );
    }

    const NO_DOCUMENT: &str = "TeReGen has no published document for it";

    /// `argv` run on [`SLFO`], which has no document, with `status` as its
    /// template status.
    async fn without_template(status: &Value, argv: &[&str]) -> String {
        let server = MockServer::start().await;
        mount_status(&server, SLFO, status.clone()).await;
        let (mut session, buf) = session_for(&server);
        run(&mut session, &[&[SLFO], argv].concat())
            .await
            .unwrap_err();
        buf.contents()
    }

    /// The whole text for a missing template shown as `cell`, with `found`
    /// under the rows.
    fn missing_text(cell: &str, found: Option<&str>) -> String {
        let found = found.map_or_else(String::new, |f| format!("no_qa_rpms: {SLFO}: {f}\n"));
        let header = "UPDATE           OWNER  GATE  SINCE  CREATED  HEAD  BASE  TEMPLATE";
        format!(
            "{header}\n{SLFO}  ?      ?     ?      ?        ?     ?     {cell}\n\
             composed: {SLFO}: unknown: {NO_DOCUMENT}\n{found}could not read:\n  \
             {SLFO}: document: {NO_DOCUMENT}; without the published document there is no pull \
             request to read: pass its URL\n"
        )
    }

    async fn template_json(status: &Value) -> Value {
        let out: Value =
            serde_json::from_str(&without_template(status, &["--json"]).await).unwrap();
        out["rows"][0]["template"].clone()
    }

    /// No code is made up from the text, and a field of the wrong type is none.
    #[tokio::test]
    async fn a_missing_template_without_a_code_reads_as_before() {
        let error = "No RPM packages were found in the QA repositories";
        let plain = json!({"template": false, "minion_state": "failed", "minion_error": error});
        let mut mistyped = plain.clone();
        mistyped["minion_error_code"] = json!(["no_qa_rpms"]);
        mistyped["minion_error_detail"] = json!("searched");
        let mut codeless = plain.clone();
        codeless["minion_error_code"] = Value::Null;
        codeless["minion_error_detail"] = json!({"searched": [], "binaries": ["a"]});
        for status in [plain, mistyped, codeless] {
            assert_eq!(
                without_template(&status, &[]).await,
                missing_text(&format!("missing: {error}"), None),
                "{status}"
            );
            assert_eq!(
                template_json(&status).await,
                json!({"status": "missing", "error": error}),
                "{status}"
            );
        }
    }

    fn no_qa_rpms(detail: &Value) -> Value {
        json!({"template": false, "minion_state": "failed", "minion_error": "nothing found\nat x",
               "minion_error_code": "no_qa_rpms", "minion_error_detail": detail})
    }

    /// A list that was not sent, or is not a list of names, is unknown and
    /// never an empty one.
    #[tokio::test]
    async fn a_missing_template_names_its_code_and_what_teregen_found() {
        let url = "https://download.example.com/repo";
        let cases = [
            (
                json!({"searched": [url], "binaries": ["crmsh", "crmsh-test"], "src_rpms": ["crmsh"]}),
                Some(format!(
                    "TeReGen searched {url}; binaries crmsh, crmsh-test; source packages crmsh"
                )),
                json!({"searched": [url], "binaries": ["crmsh", "crmsh-test"], "src_rpms": ["crmsh"]}),
            ),
            (
                json!({"searched": [url]}),
                Some(format!("TeReGen searched {url}")),
                json!({"searched": [url]}),
            ),
            (
                json!({"searched": [], "binaries": [], "src_rpms": ["crmsh", 1]}),
                Some("no binaries".to_owned()),
                json!({"searched": [], "binaries": []}),
            ),
            (
                json!({"binaries": ["crmsh"]}),
                Some("binaries crmsh".to_owned()),
                json!({"binaries": ["crmsh"]}),
            ),
            (
                json!({"src_rpms": []}),
                Some("no source packages".to_owned()),
                json!({"src_rpms": []}),
            ),
            (json!({"searched": []}), None, json!({"searched": []})),
            (json!({"searched": url, "binaries": null}), None, json!({})),
            (json!([url]), None, json!({})),
        ];
        for (detail, found, keys) in cases {
            let status = no_qa_rpms(&detail);
            assert_eq!(
                without_template(&status, &[]).await,
                missing_text("missing (no_qa_rpms): nothing found", found.as_deref()),
                "{detail}"
            );
            let mut want = json!({"status": "missing", "error": "nothing found",
                                  "code": "no_qa_rpms"});
            want.as_object_mut()
                .unwrap()
                .extend(keys.as_object().unwrap().clone());
            assert_eq!(template_json(&status).await, want, "{detail}");
        }
    }

    #[tokio::test]
    async fn what_teregen_found_stands_between_composed_and_route() {
        let status = no_qa_rpms(&json!({"searched": ["https://download.example.com/repo"]}));
        let text = without_template(&status, &["--route"]).await;
        let labels: Vec<&str> = text
            .lines()
            .skip(2)
            .take(3)
            .filter_map(|l| l.split(':').next())
            .collect();
        assert_eq!(labels, ["composed", "no_qa_rpms", "route"], "{text}");
    }

    #[tokio::test]
    async fn what_teregen_found_stands_under_the_composed_note() {
        let server = MockServer::start().await;
        mount_template(&server, SLFO).await;
        mount_slfo_document(&server, 7, HEAD).await;
        mount_pull(&server, json!([]), json!([])).await;
        let other = "SUSE:SLFO:1.2:8";
        let status = no_qa_rpms(&json!({"searched": ["https://download.example.com/repo"]}));
        mount_status(&server, other, status).await;
        let (mut session, buf) = session_for(&server);
        run(&mut session, &[SLFO, other]).await.unwrap_err();
        let text = buf.contents();
        let labels: Vec<&str> = text
            .lines()
            .skip(3)
            .take(4)
            .filter_map(|l| l.split(':').next())
            .collect();
        assert_eq!(
            labels,
            ["composed", "composed", "note", "no_qa_rpms"],
            "{text}"
        );
    }

    /// The detail belongs to one code: another's lists may mean another thing.
    #[tokio::test]
    async fn an_unknown_failure_code_passes_through() {
        let status = json!({"template": false, "minion_state": "failed",
                            "minion_error_code": "brand_new_code",
                            "minion_error_detail": {"searched": [], "binaries": ["a"]}});
        assert_eq!(
            without_template(&status, &[]).await,
            missing_text("missing (brand_new_code)", None)
        );
        assert_eq!(
            template_json(&status).await,
            json!({"status": "missing", "error": null, "code": "brand_new_code"})
        );
        let routed = without_template(&status, &["--route"]).await;
        assert!(
            routed.contains(&format!(
                "route: {SLFO}: unknown: the template is missing (brand_new_code), so "
            )),
            "{routed}"
        );
    }

    #[tokio::test]
    async fn hostile_failure_fields_stay_clean_bounded_lines() {
        let status = json!({"template": false, "minion_state": "failed",
                            "minion_error_code": format!("a\u{1b}[2J\nb\u{202e}{}", "c".repeat(90))});
        let code = format!("a b{}…[truncated]", "c".repeat(77));
        assert_eq!(
            without_template(&status, &[]).await,
            missing_text(&format!("missing ({code})"), None)
        );
        assert_eq!(template_json(&status).await["code"], code.as_str());
        let blank = json!({"template": false, "minion_error_code": "\u{1b}[2J\u{200b}"});
        assert_eq!(
            without_template(&blank, &[]).await,
            missing_text("missing", None)
        );

        let names: Vec<String> = (0..12).map(|n| format!("p{n:02}\u{1b}[2J\nx")).collect();
        let long = "n".repeat(301);
        let urls: Vec<String> = (0..11)
            .map(|n| {
                format!(
                    "https://user:s3cret@h.example.com/{n}\u{1b}[2J\n/{}",
                    "u".repeat(200)
                )
            })
            .collect();
        let status = no_qa_rpms(&json!({"searched": urls, "binaries": names, "src_rpms": [long]}));
        let shown = |n: usize| -> Vec<String> { (0..n).map(|n| format!("p{n:02} x")).collect() };
        let searched: Vec<String> = (0..10)
            .map(|n| {
                let url = format!("https://***@h.example.com/{n}/{}", "u".repeat(200));
                format!("{}…[truncated]", url.chars().take(200).collect::<String>())
            })
            .collect();
        assert_eq!(
            without_template(&status, &[]).await,
            missing_text(
                "missing (no_qa_rpms): nothing found",
                Some(&format!(
                    "TeReGen searched {}, and 1 more; binaries {}, and 2 more; source packages \
                     {}…[truncated]",
                    searched.join(", "),
                    shown(10).join(", "),
                    "n".repeat(80)
                ))
            )
        );
        assert_eq!(
            template_json(&status).await,
            json!({"status": "missing", "error": "nothing found", "code": "no_qa_rpms",
                   "searched": searched, "searched_omitted": 1, "binaries": shown(12),
                   "src_rpms": [format!("{}…[truncated]", "n".repeat(300))]})
        );
    }

    async fn template_failure(teregen: &str) -> Value {
        let server = MockServer::start().await;
        mount_slfo_document(&server, 7, HEAD).await;
        mount_pull(&server, owed_review(), json!([])).await;
        get(
            &server,
            &format!("/reports/{SLFO}/status"),
            ResponseTemplate::new(502),
        )
        .await;
        let (mut session, buf) = session_for(&server);
        if !teregen.is_empty() {
            session.config.teregen_api = teregen.to_owned();
        }
        run(&mut session, &[SLFO, "--json"]).await.unwrap_err();
        json_out(&buf)
    }

    #[tokio::test]
    async fn an_unreachable_or_failing_teregen_is_unknown_never_missing() {
        for (case, teregen) in [("unreachable", DEAD), ("5xx", "")] {
            let out = template_failure(teregen).await;
            assert_eq!(
                out["rows"][0]["template"],
                json!({"status": "unknown"}),
                "{case}"
            );
            assert_eq!(first_review(&out)["gate"]["state"], "owed", "{case}");
            assert_eq!(out["failed"][0]["source"], "teregen", "{case}");
        }
    }

    #[tokio::test]
    async fn an_unreachable_gitea_is_named() {
        let server = MockServer::start().await;
        mount_template(&server, SLFO).await;
        mount_slfo_document_at(&server, DEAD, 7, HEAD).await;
        let (mut session, buf) = session_for(&server);
        session.config.gitea_url = DEAD.to_owned();
        run(&mut session, &[SLFO, "--json"]).await.unwrap_err();
        let out = json_out(&buf);
        assert_eq!(out["failed"][0]["source"], "gitea");
        assert_eq!(out["rows"][0]["reviews"], json!({"status": "unknown"}));
        assert_eq!(out["rows"][0]["template"], json!({"status": "unknown"}));
    }

    #[tokio::test]
    async fn a_document_naming_another_pull_request_is_a_failure() {
        let server = MockServer::start().await;
        mount_template(&server, SLFO).await;
        mount_slfo_document(&server, 70, HEAD).await;
        let (mut session, buf) = session_for(&server);
        run(&mut session, &[SLFO, "--json"]).await.unwrap_err();
        let out = json_out(&buf);
        assert_eq!(
            out["failed"][0]["reason"],
            "the published document names pull request 70, not the RRID's 7"
        );
        assert_eq!(out["rows"][0]["reviews"], json!({"status": "unknown"}));
        let seen = requests(&server).await;
        assert!(
            seen.iter().all(|(_, p)| !p.starts_with("/api/v1")),
            "{seen:?}"
        );
    }

    /// Real `products/SLFO` pull request reads, trimmed (see
    /// [`mtui_types::fixtures::gitea`]), each with the RRID whose review id is
    /// its number.
    const CAPTURED: [(&str, &str); 3] = [
        (
            "SUSE:SLFO:1.2:7787",
            mtui_types::fixtures::gitea::PRODUCT_PULL_7787,
        ),
        (
            "SUSE:SLFO:1.1:11108",
            mtui_types::fixtures::gitea::PRODUCT_PULL_11108,
        ),
        (
            "SUSE:SLFO:1.3:11120",
            mtui_types::fixtures::gitea::PRODUCT_PULL_11120,
        ),
    ];
    const CAPTURED_RRID: &str = CAPTURED[0].0;

    /// The captured pull request `pull` with its `base.ref` replaced by `base`
    /// when given, no reviews and no comments, and a current template for
    /// `rrid` naming it.
    async fn mount_captured(server: &MockServer, rrid: &str, pull: &str, base: Option<&str>) {
        let mut pull: Value = serde_json::from_str(pull).unwrap();
        if let Some(base) = base {
            pull["base"]["ref"] = json!(base);
        }
        let head = pull["head"]["sha"].as_str().unwrap().to_owned();
        let number = pull["number"].as_u64().unwrap();
        let pr = format!("/api/v1/repos/products/SLFO/pulls/{number}");
        get(server, &pr, ok(pull)).await;
        get(server, &format!("{pr}/reviews"), ok(json!([]))).await;
        get(
            server,
            &format!("/api/v1/repos/products/SLFO/issues/{number}/comments"),
            ok(json!([])),
        )
        .await;
        mount_template(server, rrid).await;
        let origin = format!(
            r#""origin": {{"api": "{}{pr}", "commit": "{head}"}}"#,
            server.uri()
        );
        let doc = document_json(rrid, "slfo").replace(r#""origin": {}"#, &origin);
        get(
            server,
            &format!("/v2/reports/{rrid}"),
            ResponseTemplate::new(200).set_body_string(doc),
        )
        .await;
    }

    /// Captures of three codestreams, each on `slfo-<codestream>`.
    #[tokio::test]
    async fn a_pull_request_on_its_codestreams_branch_passes() {
        for (rrid, pull) in CAPTURED {
            let server = MockServer::start().await;
            mount_captured(&server, rrid, pull, None).await;
            let (mut session, buf) = session_for(&server);
            run(&mut session, &[rrid, "--json"]).await.unwrap();
            let out = json_out(&buf);
            assert_eq!(out["failed"], json!([]), "{rrid}");
            let codestream = rrid.split(':').nth(2).unwrap();
            assert_eq!(
                out["rows"][0]["base"],
                json!({"status": "known", "value": format!("slfo-{codestream}")}),
                "{rrid}"
            );
            assert_eq!(
                out["rows"][0]["template"],
                json!({"status": "current"}),
                "{rrid}"
            );
        }
    }

    /// The RRID's codestream is 1.2, so a pull request based on `slfo-main`
    /// is not its update: the row is `?` and the command fails.
    #[tokio::test]
    async fn a_base_branch_off_the_rrids_codestream_fails_the_row() {
        let server = MockServer::start().await;
        mount_captured(&server, CAPTURED_RRID, CAPTURED[0].1, Some("slfo-main")).await;
        let (mut session, buf) = session_for(&server);
        let err = run(&mut session, &[CAPTURED_RRID]).await.unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m) if m.starts_with("1 lookup(s) failed")),
            "{err:?}"
        );
        insta::assert_snapshot!(buf.contents());

        let (mut session, buf) = session_for(&server);
        run(&mut session, &[CAPTURED_RRID, "--json"])
            .await
            .unwrap_err();
        let out = json_out(&buf);
        assert_eq!(
            out["failed"],
            json!([{"update": CAPTURED_RRID, "source": "gitea",
                    "reason": "pull request 7787's base branch is slfo-main, not slfo-1.2"}])
        );
        for field in ["reviews", "created", "head", "base", "template"] {
            assert_eq!(
                out["rows"][0][field],
                json!({"status": "unknown"}),
                "{field}"
            );
        }
    }

    const KERNEL: &str = "SUSE:SLFO_Kernel:1.0:420";
    const KERNEL_PR: &str = "/api/v1/repos/products/SLFO_Kernel/pulls/420";

    /// The kernel pull request on `base`, its reviews and comments, and the
    /// derived kernel document naming it.
    async fn mount_kernel(server: &MockServer, base: &str) {
        let doc = mtui_types::fixtures::slfo_kernel_gitea()
            .replace(r"https:\/\/src.suse.de", &server.uri());
        let commit = serde_json::from_str::<Value>(&doc).unwrap()["update"]["origin"]["commit"]
            .as_str()
            .unwrap()
            .to_owned();
        get(
            server,
            KERNEL_PR,
            ok(
                json!({"state": "open", "created_at": ts(1), "head": {"sha": commit},
                      "base": {"ref": base}}),
            ),
        )
        .await;
        get(server, &format!("{KERNEL_PR}/reviews"), ok(json!([]))).await;
        get(
            server,
            "/api/v1/repos/products/SLFO_Kernel/issues/420/comments",
            ok(json!([])),
        )
        .await;
        mount_template(server, KERNEL).await;
        get(
            server,
            &format!("/v2/reports/{KERNEL}"),
            ResponseTemplate::new(200).set_body_string(doc),
        )
        .await;
    }

    /// No request of a kernel row may reach OBS, nor the SLFO repository.
    async fn assert_only_kernel_reads(server: &MockServer) {
        let seen = requests(server).await;
        assert!(
            seen.iter().all(|(_, p)| !p.starts_with("/request")
                && !p.starts_with("/api/v1/repos/products/SLFO/")),
            "{seen:?}"
        );
    }

    /// A kernel row reads the pull request its document names, on its
    /// `slfo-kernel-<x.y>` branch.
    #[tokio::test]
    async fn a_kernel_row_reads_its_kernel_pull_request() {
        let server = MockServer::start().await;
        mount_kernel(&server, "slfo-kernel-1.0").await;
        let (mut session, buf) = session_for(&server);
        run(&mut session, &["S:K:1.0:420", "--json"]).await.unwrap();
        let out = json_out(&buf);
        assert_eq!(out["failed"], json!([]));
        assert_eq!(out["rows"][0]["update"], json!("S:K:1.0:420"));
        assert_eq!(
            out["rows"][0]["workflow"],
            json!({"status": "known", "value": "gitea"})
        );
        assert_eq!(
            out["rows"][0]["base"],
            json!({"status": "known", "value": "slfo-kernel-1.0"})
        );
        assert_only_kernel_reads(&server).await;
    }

    /// The SLFO branch of the same codestream is another queue's.
    #[tokio::test]
    async fn a_kernel_row_on_the_slfo_branch_fails() {
        let server = MockServer::start().await;
        mount_kernel(&server, "slfo-1.0").await;
        let (mut session, buf) = session_for(&server);
        run(&mut session, &[KERNEL, "--json"]).await.unwrap_err();
        assert_eq!(
            json_out(&buf)["failed"],
            json!([{"update": KERNEL, "source": "gitea",
                    "reason": "pull request 420's base branch is slfo-1.0, not slfo-kernel-1.0"}])
        );
    }

    /// Until TeReGen serves the kernel id, the row asks for the pull request
    /// URL and reads nothing else.
    #[tokio::test]
    async fn a_kernel_id_teregen_rejects_asks_for_the_pull_request_url() {
        let server = MockServer::start().await;
        mount_status(&server, KERNEL, json!({"minion_state": "finished"})).await;
        get(
            &server,
            &format!("/v2/reports/{KERNEL}"),
            ResponseTemplate::new(400).set_body_json(json!({"error": "invalid update id"})),
        )
        .await;
        let (mut session, buf) = session_for(&server);
        run(&mut session, &[KERNEL, "--json"]).await.unwrap_err();
        let out = json_out(&buf);
        let failed = out["failed"].as_array().unwrap();
        assert!(
            failed.iter().any(|f| f["source"] == "document"
                && f["reason"].as_str().unwrap().ends_with(
                    "without the published document there is no pull request to read: pass its URL"
                )),
            "{out}"
        );
        assert_only_kernel_reads(&server).await;
    }

    #[tokio::test]
    async fn a_slow_source_times_out_alone() {
        let server = MockServer::start().await;
        get(
            &server,
            &format!("/reports/{SLFO}/status"),
            ok(json!({"template": true})).set_delay(Duration::from_secs(5)),
        )
        .await;
        mount_slfo_document(&server, 7, HEAD).await;
        mount_pull(&server, owed_review(), json!([])).await;
        let (mut session, buf) = session_for(&server);
        run_for(&mut session, &[SLFO, "--json"], Duration::from_millis(300))
            .await
            .unwrap_err();
        let out = json_out(&buf);
        assert_eq!(out["failed"][0]["reason"], "no answer within 300ms");
        assert_eq!(first_review(&out)["gate"]["state"], "owed");
    }

    /// Answers after `delay`, cancelling `token` as the request arrives: a
    /// cancel caused by the read, not by a timer.
    struct CancelOnRequest {
        token: tokio_util::sync::CancellationToken,
        response: ResponseTemplate,
    }

    impl wiremock::Respond for CancelOnRequest {
        fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
            self.token.cancel();
            self.response.clone()
        }
    }

    /// Mounts an SLFO status read that cancels the session when it arrives
    /// and never answers in time.
    async fn mount_cancelling_status(server: &MockServer, session: &mut Session) {
        let token = tokio_util::sync::CancellationToken::new();
        session.set_cancel_token(token.clone());
        Mock::given(method("GET"))
            .and(path(format!("/reports/{SLFO}/status")))
            .respond_with(CancelOnRequest {
                token,
                response: ok(json!({"template": true})).set_delay(Duration::from_secs(30)),
            })
            .mount(server)
            .await;
    }

    /// A cancel during a read fails `Cancelled`, counting what was read.
    #[tokio::test]
    async fn a_cancel_stops_the_reads_and_counts_them() {
        let server = MockServer::start().await;
        let (mut session, _buf) = session_for(&server);
        mount_cancelling_status(&server, &mut session).await;
        let started = std::time::Instant::now();
        let err = run(&mut session, &[SLFO]).await.unwrap_err();
        assert!(
            matches!(&err, CommandError::Cancelled(m) if m == "read 0 of 1 updates"),
            "{err:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    /// A read that finished behind a slower one is kept on a cancel, in its
    /// place: the slow read cancels as it starts, the fast one is ready.
    #[tokio::test]
    async fn a_cancel_keeps_every_finished_read_in_order() {
        let token = tokio_util::sync::CancellationToken::new();
        let slow = {
            let token = token.clone();
            async move {
                token.cancel();
                std::future::pending::<&str>().await
            }
        };
        // The second read waits for the third, so only the sort restores order.
        let (sent, received) = tokio::sync::oneshot::channel::<()>();
        let reads: Vec<std::pin::Pin<Box<dyn std::future::Future<Output = &str> + Send>>> = vec![
            Box::pin(slow),
            Box::pin(async move {
                received.await.unwrap();
                "fast"
            }),
            Box::pin(async move {
                sent.send(()).unwrap();
                "also"
            }),
        ];
        let (done, cancelled) = until_cancelled(reads, &token).await;
        assert!(cancelled);
        assert_eq!(done, ["fast", "also"]);
    }

    /// A lookup failure collected before a cancel outranks it: the error
    /// names both, so a client reading the error kind sees the failure.
    #[tokio::test]
    async fn a_failure_before_a_cancel_outranks_it() {
        let trusted = MockServer::start().await;
        let foreign = MockServer::start().await;
        let (mut session, buf) = session_for(&trusted);
        mount_cancelling_status(&trusted, &mut session).await;
        let url = format!("{}/products/SLFO/pulls/7", foreign.uri());
        let err = run(&mut session, &[SLFO, &url]).await.unwrap_err();
        let table = buf.contents();
        assert!(
            table.contains("\ncould not read:\n  http") && table.contains(": gitea: "),
            "the finished, failed row is printed: {table}"
        );
        assert!(
            matches!(&err, CommandError::Other(m) if m == "1 lookup(s) failed, so the rows \
                above are incomplete; cancelled after reading 1 of 2 updates"),
            "{err:?}"
        );
    }

    /// TeReGen flagging its document stale is a `document` failure naming no
    /// pull request, with the template `stale`, and the call fails.
    #[tokio::test]
    async fn a_stale_document_fails_the_row_and_reads_stale() {
        let server = MockServer::start().await;
        mount_template(&server, SLFO).await;
        get(
            &server,
            &format!("/v2/reports/{SLFO}"),
            ResponseTemplate::new(409),
        )
        .await;
        let (mut session, buf) = session_for(&server);
        let err = run(&mut session, &[SLFO, "--json"]).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(_)), "{err:?}");
        let out = json_out(&buf);
        assert_eq!(out["failed"][0]["source"], "document");
        assert_eq!(out["rows"][0]["template"], json!({"status": "stale"}));
        assert_eq!(
            out["rows"][0]["composition"],
            json!({"status": "unknown", "reason": "TeReGen flags the published document stale"})
        );
    }

    /// The composition status of a row whose document is at the pull request
    /// head, with TeReGen's template status answering `status`.
    async fn composition_at_head(status: ResponseTemplate) -> Value {
        let server = MockServer::start().await;
        get(&server, &format!("/reports/{SLFO}/status"), status).await;
        mount_trento_document(&server, HEAD).await;
        mount_pull(&server, owed_review(), json!([])).await;
        let (mut session, buf) = session_for(&server);
        let _ = run(&mut session, &[SLFO, "--json"]).await;
        json_out(&buf)["rows"][0]["composition"]["status"].clone()
    }

    /// A document at the pull request head is current whatever TeReGen's
    /// template status says.
    #[tokio::test]
    async fn a_document_at_head_is_composed_when_the_template_status_fails() {
        assert_eq!(
            composition_at_head(ResponseTemplate::new(503)).await,
            "known"
        );
    }

    #[tokio::test]
    async fn a_document_at_head_is_composed_when_teregen_reports_no_template() {
        let missing = ok(json!({"template": false, "minion_state": "finished"}));
        assert_eq!(composition_at_head(missing).await, "known");
    }

    /// The bounds the help states are the ones the route applies.
    #[test]
    fn the_help_states_the_route_bounds() {
        let help = ReviewState
            .configure(clap::Command::new("review_state"))
            .render_long_help()
            .to_string()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let bounds = format!(
            "A route shows at most {MAX_BINARIES} binaries, those no composer file composes first, \
             and counts the rest by class; the routes of one call show at most \
             {CALL_BINARIES} between them"
        );
        assert!(help.contains(&bounds), "{help}");
    }

    #[test]
    fn the_route_flags_are_completed() {
        let (session, _buf) = empty_session();
        for flag in ["--route", "--binary"] {
            let typed = &flag[..4];
            assert_eq!(
                ReviewState.complete(&session, typed, &format!("review_state {typed}")),
                [flag]
            );
        }
    }

    fn group_at(group: &str, since: &str) -> GroupReview {
        GroupReview {
            group: group.to_owned(),
            automated: false,
            owner: Owner::None,
            gate: crate::review::Gate::None,
            since: Field::Known(since.to_owned()),
        }
    }

    /// Several groups: SINCE is the latest of their known times.
    #[test]
    fn since_is_the_latest_group_time() {
        let review = UpdateReview {
            update: "U".to_owned(),
            workflow: Field::Unknown,
            state: Field::Known("review".to_owned()),
            state_since: Field::Unknown,
            reviews: Field::Known(vec![
                group_at("qam-a", "2026-09-02T07:25:47"),
                group_at("qam-b", "2026-09-01T00:33:57"),
            ]),
            created: Field::Unknown,
            head: Field::NotApplicable,
            base: Field::NotApplicable,
            template: crate::review::Template::Unknown,
            composition: Composition::NotApplicable,
            nothing_to_install: None,
            failures: Vec::new(),
            notes: Vec::new(),
        };
        assert_eq!(since_cell(&review), "2026-09-02T07:25:47");
    }

    fn known_with(update: &str, not_composed: Field<Vec<String>>) -> UpdateReview {
        let mut review = UpdateReview::new(update.to_owned());
        review.composition = Composition::Known {
            groups: Vec::new(),
            not_composed,
        };
        review
    }

    /// Each known `not_composed` follows its own `composed:` line, cut at ten
    /// names in the text only; the note stays for the row the report does
    /// not tell about.
    #[test]
    fn not_composed_follows_its_row_and_only_an_unknown_one_keeps_the_note() {
        let eleven: Vec<String> = (0..11).map(|i| format!("bin{i:02}")).collect();
        let rows = [
            known_with("A", Field::Known(eleven.clone())),
            known_with("B", Field::Known(Vec::new())),
            known_with("C", Field::Unknown),
        ];
        let lines = render_table(&rows, &[None; 3], &[], &[], &[]);
        let ten = eleven[..10].join(", ");
        assert_eq!(
            lines[4..],
            [
                "composed: A: no install targets in the document".to_owned(),
                format!("not composed: A: {ten}, and 1 more"),
                "composed: B: no install targets in the document".to_owned(),
                "not composed: B: none".to_owned(),
                "composed: C: no install targets in the document".to_owned(),
                format!("note: {COMPOSED_NOTE}"),
            ],
            "{lines:?}"
        );
        let json = serde_json::to_value(&rows[0]).unwrap();
        assert_eq!(
            json["composition"]["not_composed"],
            json!({"status": "known", "value": eleven})
        );

        let lines = render_table(&rows[..2], &[None; 2], &[], &[], &[]);
        assert!(!lines.iter().any(|l| l.starts_with("note:")), "{lines:?}");
    }

    /// A minimal report names what it built, under its own `composed:` line.
    #[test]
    fn a_minimal_reports_not_composed_line_is_printed_too() {
        let mut review = known_with("M", Field::Known(vec!["a".to_owned()]));
        review.nothing_to_install = Some(
            crate::commands::support::NothingToInstall::of(
                &mtui_types::fixtures::slfo_minimal().parse().unwrap(),
            )
            .unwrap(),
        );
        let lines = render_table(&[review], &[None], &[], &[], &[]);
        assert!(
            lines[2].starts_with("composed: M: none (minimal report"),
            "{lines:?}"
        );
        assert_eq!(lines[3..], ["not composed: M: a".to_owned()], "{lines:?}");
    }

    /// The names come from a document at the pull request head, cleaned; a
    /// document on another commit shows none of them.
    #[tokio::test]
    async fn the_documents_not_composed_names_are_shown_only_at_head() {
        use crate::commands::testkit::teregen::{trento_document_json, with_not_composed};
        const HOSTILE: &str = "evil\u{1b}[2J\u{2028}forged: x\u{202e}";
        for (commit, shown) in [(HEAD, true), ("feedface", false)] {
            let server = MockServer::start().await;
            mount_template(&server, SLFO).await;
            let doc = trento_document_json(SLFO, &format!("{}{PR}", server.uri()), commit);
            get(
                &server,
                &format!("/v2/reports/{SLFO}"),
                ResponseTemplate::new(200)
                    .set_body_string(with_not_composed(&doc, &["tree-sitter-ruby", HOSTILE])),
            )
            .await;
            mount_pull(&server, owed_review(), json!([])).await;

            let (mut session, buf) = session_for(&server);
            run(&mut session, &[SLFO]).await.unwrap();
            let text = buf.contents();
            let line = format!("not composed: {SLFO}: evil forged: x, tree-sitter-ruby");
            assert_eq!(text.lines().any(|l| l == line), shown, "{text}");
            assert!(!text.contains("tree-sitter-ruby") || shown, "{text}");
            assert!(!text.contains(COMPOSED_NOTE), "{text}");

            let (mut session, buf) = session_for(&server);
            run(&mut session, &[SLFO, "--json"]).await.unwrap();
            let raw = buf.contents();
            assert!(!raw.contains("tree-sitter-ruby") || shown, "{raw}");
            let composition = &json_out(&buf)["rows"][0]["composition"];
            if shown {
                assert_eq!(
                    composition["not_composed"],
                    json!({"status": "known", "value": ["evil forged: x", "tree-sitter-ruby"]})
                );
            } else {
                assert_eq!(composition["status"], "unknown", "{composition}");
            }
        }
    }

    /// One known row is enough for the note, whatever the other rows are.
    #[test]
    fn the_note_follows_one_known_row_among_others() {
        let mut known = UpdateReview::new(SLFO.to_owned());
        known.composition = Composition::Known {
            groups: Vec::new(),
            not_composed: Field::Unknown,
        };
        let mut other = UpdateReview::new("SUSE:Maintenance:9:9".to_owned());
        other.composition = Composition::NotApplicable;
        let lines = render_table(&[known, other], &[None, None], &[], &[], &[]);
        assert!(
            lines.contains(&format!("note: {COMPOSED_NOTE}")),
            "{lines:?}"
        );
    }

    #[tokio::test]
    async fn a_bad_argument_is_refused_before_any_request() {
        let server = MockServer::start().await;
        let (mut session, _buf) = session_for(&server);
        let err = run(&mut session, &[SLFO, "not-an-update"])
            .await
            .unwrap_err();
        assert!(
            matches!(&err, CommandError::Other(m) if m.starts_with("not-an-update: neither")),
            "{err:?}"
        );
        assert!(requests(&server).await.is_empty());
    }

    /// An oscrc for `api` whose key is never read: no 401 is served.
    fn oscrc_for(api: &str, user: &str, dir: &tempfile::TempDir) -> std::path::PathBuf {
        let key = dir.path().join("id_unused");
        std::fs::write(&key, "never read\n").unwrap();
        let oscrc = dir.path().join("oscrc");
        std::fs::write(
            &oscrc,
            format!("[{api}]\nuser = {user}\nsshkey = {}\n", key.display()),
        )
        .unwrap();
        oscrc
    }

    const T1: &str = "2026-09-01T00:33:57";
    const T2: &str = "2026-09-02T07:25:47";

    fn obs_request(id: u64, project: &str, state: &str, reviews: &str) -> String {
        format!(
            "<request id='{id}'><action type='maintenance_release'>\
             <source project='{project}' package='p'/></action>\
             <state name='{state}' when='{T2}' created='{T1}'/>{reviews}</request>"
        )
    }

    fn held_by_alice() -> String {
        format!(
            "<review state='accepted' by_group='qam-sle'><history who='alice' when='{T1}'>\
             <description>Review got accepted</description></history></review>\
             <review state='new' when='{T2}' who='alice' by_user='alice'>\
             <history who='alice' when='{T1}'><description>Review got assigned</description>\
             </history><comment>reassigned review for group qam-sle to user alice</comment></review>"
        )
    }

    async fn mount_obs(server: &MockServer, id: u64, response: ResponseTemplate) {
        get(server, &format!("/request/{id}"), response).await;
    }

    /// Runs `argv` with `$OSC_CONFIG` at an oscrc for `api` naming `user`.
    #[allow(unsafe_code)]
    async fn run_with_oscrc(
        session: &mut Session,
        api: &str,
        user: &str,
        argv: &[&str],
    ) -> CommandResult {
        let dir = tempfile::TempDir::new().unwrap();
        let oscrc = oscrc_for(api, user, &dir);
        // SAFETY: callers hold `#[serial(osc_config_env)]`.
        unsafe { std::env::set_var("OSC_CONFIG", &oscrc) };
        let result = run(session, argv).await;
        // SAFETY: as above.
        unsafe { std::env::remove_var("OSC_CONFIG") };
        result
    }

    /// Two qam groups (one open, one held after an assign) plus an
    /// automation group, a request that left review, and one whose source
    /// project is not the RRID's incident.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn obs_rows_read_each_qam_group_and_refuse_a_foreign_project() {
        let server = MockServer::start().await;
        let reviews = held_by_alice()
            + "<review state='new' by_group='qam-cloud'/>"
            + "<review state='new' by_group='qam-openqa'/>";
        for (id, body) in [
            (1, obs_request(1, "SUSE:Maintenance:10", "review", &reviews)),
            (2, obs_request(2, "SUSE:Maintenance:20", "accepted", "")),
            (3, obs_request(3, "SUSE:Maintenance:99", "review", "")),
        ] {
            mount_obs(
                &server,
                id,
                ResponseTemplate::new(200).set_body_string(body),
            )
            .await;
        }
        for rrid in [
            "SUSE:Maintenance:10:1",
            "SUSE:Maintenance:20:2",
            "SUSE:Maintenance:30:3",
        ] {
            mount_template(&server, rrid).await;
        }
        let (mut session, buf) = session_for(&server);
        run_with_oscrc(
            &mut session,
            &server.uri(),
            "qamuser",
            &["S:M:10:1", "SUSE:Maintenance:20:2", "SUSE:Maintenance:30:3"],
        )
        .await
        .unwrap_err();
        insta::assert_snapshot!(buf.contents());
        let seen = requests(&server).await;
        assert!(seen.iter().all(|(m, _)| m == "GET"), "{seen:?}");
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn an_unreachable_or_failing_obs_is_named() {
        for case in ["unreachable", "5xx"] {
            let server = MockServer::start().await;
            mount_template(&server, "SUSE:Maintenance:10:1").await;
            mount_obs(&server, 1, ResponseTemplate::new(503)).await;
            let (mut session, buf) = session_for(&server);
            let api = if case == "unreachable" {
                DEAD.to_owned()
            } else {
                server.uri()
            };
            session.config.obs_api_url = api.clone();
            run_with_oscrc(&mut session, &api, "qamuser", &["S:M:10:1", "--json"])
                .await
                .unwrap_err();
            let out = json_out(&buf);
            assert_eq!(out["failed"][0]["source"], "obs", "{case}");
            assert_eq!(
                out["rows"][0]["reviews"],
                json!({"status": "unknown"}),
                "{case}"
            );
            assert_eq!(
                out["rows"][0]["template"],
                json!({"status": "current"}),
                "{case}: TeReGen still answers"
            );
        }
    }

    /// An accepted event without a `when`: SINCE is `?` in the table and
    /// unknown in `--json`, never a known empty value.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn an_accepted_event_without_a_time_is_an_unknown_since() {
        let server = MockServer::start().await;
        let reviews = "<review state='accepted' by_group='qam-sle'><history who='alice'>\
                       <description>Review got accepted</description></history></review>";
        mount_obs(
            &server,
            1,
            ResponseTemplate::new(200).set_body_string(obs_request(
                1,
                "SUSE:Maintenance:10",
                "review",
                reviews,
            )),
        )
        .await;
        mount_template(&server, "SUSE:Maintenance:10:1").await;
        let (mut session, buf) = session_for(&server);
        run_with_oscrc(
            &mut session,
            &server.uri(),
            "qamuser",
            &["S:M:10:1", "--json"],
        )
        .await
        .unwrap();
        let out = json_out(&buf);
        assert_eq!(first_review(&out)["since"], json!({"status": "unknown"}));
        let (mut session, buf) = session_for(&server);
        run_with_oscrc(&mut session, &server.uri(), "qamuser", &["S:M:10:1"])
            .await
            .unwrap();
        let table = buf.contents();
        let row = table.lines().nth(1).expect("one row");
        let header = table.lines().next().unwrap();
        let since_at = header.find("SINCE").unwrap();
        assert_eq!(
            row[since_at..].split_whitespace().next(),
            Some("?"),
            "{table}"
        );
    }

    /// `--mine` names a held update `yes`, another's `no` and a disputed one
    /// `?`, never `no`.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn mine_reads_each_owner_against_the_logins() {
        let server = MockServer::start().await;
        get(&server, "/api/v1/user", ok(json!({"login": "alice"}))).await;
        mount_pull(&server, owed_review(), assigned_to("alice")).await;
        let disputed = format!(
            "<review state='accepted' by_group='qam-sle'><history who='bob' when='{T1}'>\
             <description>Review got accepted</description></history></review>"
        );
        let held = held_by_alice().replace("alice", "carol");
        for (id, project, reviews) in [
            (1, "SUSE:Maintenance:10", disputed),
            (2, "SUSE:Maintenance:20", held),
        ] {
            mount_obs(
                &server,
                id,
                ResponseTemplate::new(200)
                    .set_body_string(obs_request(id, project, "review", &reviews)),
            )
            .await;
        }
        for rrid in ["SUSE:Maintenance:10:1", "SUSE:Maintenance:20:2"] {
            mount_template(&server, rrid).await;
        }
        let (mut session, buf) = session_for(&server);
        let url = format!("{}/products/SLFO/pulls/7", server.uri());
        run_with_oscrc(
            &mut session,
            &server.uri(),
            "qamuser",
            &[&url, "S:M:10:1", "S:M:20:2", "--mine", "--json"],
        )
        .await
        .unwrap();
        let out = json_out(&buf);
        let mines: Vec<&Value> = out["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| &r["mine"])
            .collect();
        assert_eq!(mines, [&json!("yes"), &json!("unknown"), &json!("no")]);
    }

    #[test]
    fn mine_wording_is_this_commands() {
        use super::super::updates::mine_logins;
        let mine = mine_logins(
            "https://api.example",
            Err("gone".to_owned()),
            Some(Ok("alice".to_owned())),
            &REVIEW_STATE_MINE,
        )
        .unwrap();
        let note = mine.note.unwrap();
        assert!(note.ends_with("; only alice counts as mine"), "{note}");
        for (gitea, ending) in [
            (
                None,
                "; set [obs] user, fix the oscrc or set a [gitea] token, or drop --mine",
            ),
            (
                Some(Err(mtui_datasources::GiteaError::MissingToken)),
                "; set [obs] user, fix the oscrc or the [gitea] token, or drop --mine",
            ),
        ] {
            let Err(CommandError::Other(message)) = mine_logins(
                "https://api.example",
                Err("gone".to_owned()),
                gitea,
                &REVIEW_STATE_MINE,
            ) else {
                panic!("no login must refuse");
            };
            assert!(message.ends_with(ending), "{message}");
        }
    }
}
