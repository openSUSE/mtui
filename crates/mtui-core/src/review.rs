//! Where an update's review stands, read without loading it: who holds the QA
//! review, the state of the group's review, and whether the template matches
//! the update. Typed data for `review_state` and any other reader; nothing
//! here assigns, locks, regenerates or loads.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use mtui_config::Config;
use mtui_datasources::obs::gate::{GroupOwner, GroupVerdict, RequestGate};
use mtui_datasources::{
    DocumentFetch, Gitea, GiteaError, HttpClient, MinionErrorDetail, ObsRealmCache, Osc,
    PullReviewGate, PullState, PullVerdict, TeReGen, TemplateStatus, TeregenV2, TeregenV2Error,
    sanitize_url,
};
use mtui_types::report_document::{ComposedOn, DocWorkflow, ReportDocument};
use mtui_types::sanitize::{
    POINTER_LIMIT, QUOTE_LIMIT, join_omitted, one_line_items, one_line_list,
};
use mtui_types::{RequestKind, RequestReviewID};
use serde::Serialize;

use crate::commands::support::{NothingToInstall, arch_notes, one_line};

/// Cap on a reason or value taken from a server.
pub(crate) const TEXT_LIMIT: usize = 300;

/// A value that is known, unknown (it could not be read), absent (nothing to
/// show) or does not apply to this kind of update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", content = "value", rename_all = "snake_case")]
pub enum Field<T> {
    /// Read.
    Known(T),
    /// Could not be read.
    Unknown,
    /// Read, and there is nothing.
    None,
    /// Has no meaning for this update.
    NotApplicable,
}

impl<T: fmt::Display> fmt::Display for Field<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Known(v) => v.fmt(f),
            Self::Unknown => f.write_str("?"),
            Self::None => f.write_str("-"),
            Self::NotApplicable => f.write_str("n/a"),
        }
    }
}

impl<T> Field<T> {
    fn known_or_unknown(value: Option<T>) -> Self {
        value.map_or(Self::Unknown, Self::Known)
    }
}

/// The review backend an update is served by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Workflow {
    /// A Gitea pull request.
    Gitea,
    /// An OBS/IBS request.
    Obs,
}

/// Who holds one group's review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Owner {
    /// Nobody.
    None,
    /// This login.
    Known {
        /// The holder's login.
        login: String,
    },
    /// Someone holds it, but the source names them with a blank login.
    Unknown,
    /// The open reviews and the review history disagree.
    Disputed {
        /// The holder by the open user review, if any.
        hold: Option<String>,
        /// The users the review history leaves assigned.
        history: Vec<String>,
    },
}

impl fmt::Display for Owner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => f.write_str("-"),
            Self::Known { login } => f.write_str(login),
            Self::Unknown | Self::Disputed { .. } => f.write_str("?"),
        }
    }
}

/// The state of a group's review.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GateState {
    /// Gitea `REQUEST_REVIEW`: the group's verdict is owed.
    Owed,
    /// Gitea `APPROVED`.
    Approved,
    /// Gitea `REQUEST_CHANGES`.
    ChangesRequested,
    /// OBS: the group review is open and nobody took it.
    New,
    /// OBS: an assign accepted the group review and its user review is open.
    Assigned,
    /// OBS: the group review is accepted and no user review it opened is open.
    Accepted,
}

impl fmt::Display for GateState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Owed => "owed",
            Self::Approved => "approved",
            Self::ChangesRequested => "changes-requested",
            Self::New => "new",
            Self::Assigned => "new (assigned)",
            Self::Accepted => "accepted",
        })
    }
}

/// A group's review gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Gate {
    /// The group has no review.
    None,
    /// Read.
    Known {
        /// The review's state.
        state: GateState,
        /// A push followed the verdict.
        stale: bool,
        /// The pull request was closed with the verdict still owed.
        closed: bool,
    },
    /// The reviews could not be read as a gate.
    Unknown,
}

impl fmt::Display for Gate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => f.write_str("-"),
            Self::Unknown => f.write_str("?"),
            Self::Known { closed: true, .. } => f.write_str("closed"),
            Self::Known {
                state, stale: true, ..
            } => write!(f, "{state}, stale"),
            Self::Known { state, .. } => state.fmt(f),
        }
    }
}

/// One group's review of an update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GroupReview {
    /// The review group.
    pub group: String,
    /// An automation group (`qam-auto`, `qam-openqa`) rather than testers.
    pub automated: bool,
    /// Who holds it.
    pub owner: Owner,
    /// Where it stands.
    pub gate: Gate,
    /// When it got there.
    pub since: Field<String>,
}

/// The template's state against the update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Template {
    /// It exists and, for a pull request, was generated from its head; for an
    /// OBS request only its existence is checked.
    Current,
    /// It exists but was generated from another commit, or TeReGen flags it.
    Stale,
    /// There is none.
    Missing {
        /// The first line of the generation job's error.
        error: Option<String>,
        /// TeReGen's code for that error; an open set.
        #[serde(skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        /// For the code `no_qa_rpms`, what TeReGen says of it.
        #[serde(flatten)]
        no_qa_rpms: Option<NoQaRpms>,
    },
    /// A generation job is running.
    Generating,
    /// Could not be read.
    Unknown,
    /// A pull request URL names no RRID, so there is no template to ask for.
    NotApplicable,
}

/// The failure code of an update with none of its RPMs in the QA repositories.
const NO_QA_RPMS: &str = "no_qa_rpms";

/// What TeReGen says of a `no_qa_rpms` failure. A `None` list is unknown,
/// not empty.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NoQaRpms {
    /// The repositories TeReGen searched: the first ten.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub searched: Option<Vec<String>>,
    /// How many more there were.
    #[serde(skip_serializing_if = "crate::route::is_zero")]
    pub searched_omitted: usize,
    /// The binaries built.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binaries: Option<Vec<String>>,
    /// The source packages built.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub src_rpms: Option<Vec<String>>,
}

impl NoQaRpms {
    /// `None` when TeReGen sent no readable list.
    fn of(detail: &MinionErrorDetail) -> Option<Self> {
        if *detail == MinionErrorDetail::default() {
            return None;
        }
        let names = |list: &Option<Vec<String>>| -> Option<Vec<String>> {
            Some(list.as_ref()?.iter().map(|n| text(n)).collect())
        };
        let (searched, searched_omitted) = detail
            .searched
            .as_ref()
            .map(|urls| {
                let urls: Vec<String> = urls.iter().map(|u| sanitize_url(u)).collect();
                one_line_items(&urls, POINTER_LIMIT)
            })
            .unzip();
        Some(Self {
            searched,
            searched_omitted: searched_omitted.unwrap_or_default(),
            binaries: names(&detail.binaries),
            src_rpms: names(&detail.src_rpms),
        })
    }

    /// What there is to show as text: a list that was not sent is left out,
    /// an empty name list reads `no binaries`.
    pub(crate) fn line(&self) -> Option<String> {
        let names = |what: &str, list: &Option<Vec<String>>| {
            list.as_deref().map(|names| match names {
                [] => format!("no {what}"),
                names => format!("{what} {}", one_line_list(names, QUOTE_LIMIT)),
            })
        };
        let searched = self
            .searched
            .as_deref()
            .filter(|urls| !urls.is_empty())
            .map(|urls| {
                format!(
                    "TeReGen searched {}",
                    join_omitted(urls, self.searched_omitted)
                )
            });
        let parts: Vec<String> = [
            searched,
            names("binaries", &self.binaries),
            names("source packages", &self.src_rpms),
        ]
        .into_iter()
        .flatten()
        .collect();
        (!parts.is_empty()).then(|| parts.join("; "))
    }
}

impl fmt::Display for Template {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Current => f.write_str("current"),
            Self::Stale => f.write_str("stale"),
            Self::Missing { error, code, .. } => {
                f.write_str("missing")?;
                if let Some(code) = code {
                    write!(f, " ({code})")?;
                }
                error.as_ref().map_or(Ok(()), |e| write!(f, ": {e}"))
            }
            Self::Generating => f.write_str("generating"),
            Self::Unknown => f.write_str("?"),
            Self::NotApplicable => f.write_str("n/a"),
        }
    }
}

/// Said beside a known composition shown as text.
pub(crate) const COMPOSED_NOTE: &str = "composed names only the binaries some product composes; \
     where the report has no install.not_composed it does not say which built binaries no product \
     composes";

/// The binaries composed by one same list of products.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ComposedGroup {
    /// The binary names.
    pub binaries: Vec<String>,
    /// The products composing each of them.
    pub on: Vec<ComposedOn>,
}

/// Which products compose each binary of an SLFO update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Composition {
    /// Read from a document that matches the update.
    Known {
        /// The binaries, grouped by the products composing them.
        groups: Vec<ComposedGroup>,
        /// The built binaries no product composes, by name, as the
        /// document's `install.not_composed` lists them; unknown when it does
        /// not say, and `groups` may then not hold all of them.
        not_composed: Field<Vec<String>>,
    },
    /// Could not be read.
    Unknown {
        /// Why, as one line.
        reason: String,
    },
    /// Not served as a Gitea pull request.
    NotApplicable,
}

impl Composition {
    /// The composition `doc` declares, or not applicable unless it is a Gitea
    /// pull request.
    #[must_use]
    pub fn of(doc: &ReportDocument) -> Self {
        if doc.workflow != DocWorkflow::Gitea {
            return Self::NotApplicable;
        }
        // Grouped: one entry per binary outgrows the MCP output cap.
        let mut groups: BTreeMap<Vec<ComposedOn>, BTreeSet<String>> = BTreeMap::new();
        for (binary, on) in doc.install.composition() {
            let on = on
                .iter()
                .map(|p| ComposedOn {
                    product: text(&p.product),
                    version: text(&p.version),
                    archs: p.archs.iter().map(|a| text(a)).collect(),
                })
                .collect();
            groups.entry(on).or_default().insert(text(&binary));
        }
        Self::Known {
            groups: groups
                .into_iter()
                .map(|(on, binaries)| ComposedGroup {
                    binaries: binaries.into_iter().collect(),
                    on,
                })
                .collect(),
            not_composed: doc
                .install
                .not_composed
                .as_ref()
                .map_or(Field::Unknown, |names| {
                    Field::Known(names.keys().map(|n| text(n)).collect())
                }),
        }
    }

    /// The names `install.not_composed` lists, when the document says.
    pub(crate) fn not_composed(&self) -> Option<&[String]> {
        match self {
            Self::Known {
                not_composed: Field::Known(names),
                ..
            } => Some(names),
            _ => None,
        }
    }

    pub(crate) fn unknown(reason: &str) -> Self {
        Self::Unknown {
            reason: one_line(reason, Some(TEXT_LIMIT)),
        }
    }
}

/// `SLES 16.0, SLES-SAP 16.0`, `SLES-SAP 16.0 only`; `?` when unknown.
impl fmt::Display for Composition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let groups = match self {
            Self::Known { groups, .. } => groups,
            Self::Unknown { .. } => return f.write_str("?"),
            Self::NotApplicable => return f.write_str("n/a"),
        };
        let sets: BTreeSet<BTreeSet<(&str, &str)>> = groups
            .iter()
            .map(|g| {
                g.on.iter()
                    .map(|p| (p.product.as_str(), p.version.as_str()))
                    .collect()
            })
            .collect();
        let products: BTreeSet<(&str, &str)> = sets.iter().flatten().copied().collect();
        let named: Vec<String> = products.iter().map(|(p, v)| format!("{p} {v}")).collect();
        match named.as_slice() {
            [] => f.write_str("no install targets in the document"),
            [one] => write!(f, "{one} only"),
            many if sets.len() > 1 => {
                write!(f, "{} (not every binary on each)", many.join(", "))
            }
            many => f.write_str(&many.join(", ")),
        }
    }
}

/// The source a failure came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// The Gitea pull request.
    Gitea,
    /// The OBS request.
    Obs,
    /// TeReGen's template status.
    Teregen,
    /// The published report document.
    Document,
    /// A product's composer files.
    Composer,
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Gitea => "gitea",
            Self::Obs => "obs",
            Self::Teregen => "teregen",
            Self::Document => "document",
            Self::Composer => "composer",
        })
    }
}

/// A source that could not be read for one update, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Failure {
    /// The update, as named.
    pub update: String,
    /// Which source.
    pub source: Source,
    /// Why, as one sanitised line.
    pub reason: String,
}

/// Where one update's review stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UpdateReview {
    /// The update as the caller named it, credentials stripped.
    pub update: String,
    /// The backend serving it.
    pub workflow: Field<Workflow>,
    /// OBS: the request's own state; Gitea: not applicable.
    pub state: Field<String>,
    /// When the request entered `state`.
    pub state_since: Field<String>,
    /// One entry per review group.
    pub reviews: Field<Vec<GroupReview>>,
    /// When the pull request or request was created.
    pub created: Field<String>,
    /// The pull request head.
    pub head: Field<String>,
    /// The pull request's base branch, as Gitea names it. For an SLFO RRID it
    /// must be `slfo-<codestream>`, for an SLFO_Kernel one
    /// `slfo-kernel-<codestream>`, or the row fails.
    pub base: Field<String>,
    /// The template.
    pub template: Template,
    /// Which products compose each binary.
    pub composition: Composition,
    /// The `install.no_targets` of a document that matches the update.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nothing_to_install: Option<NothingToInstall>,
    /// The sources that could not be read (not serialised with the row: a
    /// listing carries them once, beside its rows).
    #[serde(skip)]
    pub failures: Vec<Failure>,
    /// Things read that need a caveat (not serialised, as `failures`).
    #[serde(skip)]
    pub notes: Vec<String>,
}

impl UpdateReview {
    pub(crate) fn new(update: String) -> Self {
        Self {
            update,
            workflow: Field::Unknown,
            state: Field::Unknown,
            state_since: Field::Unknown,
            reviews: Field::Unknown,
            created: Field::Unknown,
            head: Field::Unknown,
            base: Field::Unknown,
            template: Template::Unknown,
            composition: Composition::unknown("not read"),
            nothing_to_install: None,
            failures: Vec::new(),
            notes: Vec::new(),
        }
    }

    /// Whether [`COMPOSED_NOTE`] applies: a minimal report has no binary to
    /// hide, and a known `not_composed` hides none.
    pub(crate) fn may_hide_binaries(&self) -> bool {
        matches!(self.composition, Composition::Known { .. })
            && self.composition.not_composed().is_none()
            && self.nothing_to_install.is_none()
    }

    pub(crate) fn fail(&mut self, source: Source, reason: &str) {
        self.failures.push(Failure {
            update: self.update.clone(),
            source,
            reason: one_line(reason, Some(TEXT_LIMIT)),
        });
    }

    /// Whether the request is still in review (always, for a pull request).
    #[must_use]
    pub fn in_review(&self) -> bool {
        match &self.state {
            Field::Known(state) => matches!(state.as_str(), "new" | "review"),
            _ => true,
        }
    }
}

/// An update as a caller named it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// By RRID.
    Rrid(RequestReviewID),
    /// By pull request, as its API URL.
    Pull {
        /// `<origin>/api/v1/repos/<owner>/<repo>/pulls/<n>`.
        api: String,
    },
}

/// Parse an RRID or a pull request URL.
///
/// # Errors
///
/// A one-line reason naming the argument with any credentials stripped.
pub fn parse_target(raw: &str) -> Result<Target, String> {
    if let Ok(rrid) = RequestReviewID::parse(raw) {
        return Ok(Target::Rrid(rrid));
    }
    pull_api(raw)
        .map(|(api, _)| Target::Pull { api })
        .ok_or_else(|| {
            format!(
                "{}: neither an RRID nor a pull request URL (https://<host>/<owner>/<repo>/pulls/<n>)",
                one_line(&sanitize_url(raw), Some(TEXT_LIMIT))
            )
        })
}

/// A pull request's API URL and number, from its web or its API URL. Userinfo
/// is dropped, so a credential in the argument never travels.
fn pull_api(url: &str) -> Option<(String, u64)> {
    let parsed = reqwest::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let segments: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
    let pulls = segments.iter().rposition(|s| *s == "pulls")?;
    if segments.len() != pulls + 2 {
        return None;
    }
    let number: u64 = segments[pulls + 1].parse().ok()?;
    let [owner, repo] = segments.get(pulls.checked_sub(2)?..pulls)? else {
        return None;
    };
    let host = parsed.host_str()?;
    let origin = match parsed.port() {
        Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
        None => format!("{}://{host}", parsed.scheme()),
    };
    Some((
        format!("{origin}/api/v1/repos/{owner}/{repo}/pulls/{number}"),
        number,
    ))
}

/// What a read needs, owned so it can run off a `!Sync` session.
#[derive(Clone)]
pub struct ReadContext {
    /// The configuration naming every source.
    pub config: Config,
    /// The shared transport.
    pub http: HttpClient,
    /// The wall-clock budget of one source's read for one update.
    pub budget: Duration,
    /// The OBS realm learned by one read, shared so the others sign up front.
    pub obs_realm: Arc<ObsRealmCache>,
}

/// `fut`, bounded by `budget`; its error or the timeout as one line.
async fn bounded<T, E: fmt::Display>(
    budget: Duration,
    fut: impl Future<Output = Result<T, E>>,
) -> Result<T, String> {
    match tokio::time::timeout(budget, fut).await {
        Ok(result) => result.map_err(|e| e.to_string()),
        Err(_) => Err(format!("no answer within {budget:?}")),
    }
}

/// The published document, as far as a review read needs it.
enum DocRead {
    Doc(Box<ReportDocument>),
    /// TeReGen holds a document but flags it stale.
    Stale,
    Failed(String),
}

async fn read_document(ctx: &ReadContext, rrid: &str) -> DocRead {
    let v2 = TeregenV2::with_client(ctx.http.clone(), &ctx.config.teregen_api_v2);
    match tokio::time::timeout(ctx.budget, v2.fetch_document(rrid, None)).await {
        Ok(Ok(DocumentFetch::Fresh { document, .. })) => DocRead::Doc(document),
        Ok(Ok(DocumentFetch::NotModified)) => {
            DocRead::Failed("TeReGen answered 304 to an unconditional read".to_owned())
        }
        Ok(Err(TeregenV2Error::Stale)) => DocRead::Stale,
        Ok(Err(TeregenV2Error::NotFound)) => {
            DocRead::Failed("TeReGen has no published document for it".to_owned())
        }
        Ok(Err(e)) => DocRead::Failed(e.to_string()),
        Err(_) => DocRead::Failed(format!("no answer within {:?}", ctx.budget)),
    }
}

async fn read_status(ctx: &ReadContext, rrid: &str) -> Result<TemplateStatus, String> {
    let teregen = TeReGen::with_client(ctx.http.clone(), &ctx.config.teregen_api);
    bounded(ctx.budget, teregen.template_status(rrid)).await
}

async fn read_pull(ctx: &ReadContext, api: &str, group: Option<&str>) -> Result<PullState, String> {
    if ctx.config.gitea_token.is_empty() {
        return Err(GiteaError::MissingToken.to_string());
    }
    let gitea = Gitea::with_client(
        ctx.http.clone(),
        ctx.config.gitea_token.clone(),
        ctx.config.session_user.clone(),
        api,
        &ctx.config.gitea_url,
        group,
    )
    .map_err(|e| e.to_string())?;
    bounded(ctx.budget, gitea.pull_state()).await
}

/// The pull request read once per group in `groups`, or once for the client's
/// default group when `groups` is empty.
async fn read_pulls(
    ctx: &ReadContext,
    api: &str,
    groups: &[String],
) -> Vec<Result<PullState, String>> {
    if groups.is_empty() {
        return vec![read_pull(ctx, api, None).await];
    }
    futures::future::join_all(groups.iter().map(|g| read_pull(ctx, api, Some(g)))).await
}

async fn read_obs(ctx: &ReadContext, rrid: &RequestReviewID) -> Result<RequestGate, String> {
    let osc = Osc::new(ctx.config.clone(), rrid.clone(), ctx.http.clone())
        .with_realm_cache(ctx.obs_realm.clone());
    bounded(ctx.budget, osc.request_gate()).await
}

/// How the template is checked against the update once it exists.
enum Commit {
    /// No head to compare with (an OBS request).
    NotNeeded,
    /// TeReGen flags its document stale.
    ServerStale,
    /// The document's origin commit against the pull request head.
    Compare {
        commit: Option<String>,
        head: Option<String>,
    },
    /// Could not be checked; the reason is already listed.
    Unknown,
}

/// Read where one update's review stands. `update` is how it is shown; a
/// pull request is read for each of `groups`, or for the default group when
/// it is empty.
pub async fn read_update(
    ctx: &ReadContext,
    update: String,
    target: Target,
    groups: &[String],
) -> UpdateReview {
    let mut out = UpdateReview::new(update);
    match target {
        Target::Pull { api } => {
            out.workflow = Field::Known(Workflow::Gitea);
            fill_pull(&mut out, read_pulls(ctx, &api, groups).await);
            out.template = Template::NotApplicable;
            out.composition = Composition::unknown(
                "a pull request URL names no RRID, so no published document is read",
            );
        }
        Target::Rrid(rrid) => {
            let id = rrid.to_string();
            if rrid.kind.is_gitea_pull() {
                let (status, doc) = tokio::join!(read_status(ctx, &id), read_document(ctx, &id));
                let commit = match doc {
                    DocRead::Doc(doc) if matches!(doc.workflow, DocWorkflow::Gitea) => {
                        out.workflow = Field::Known(Workflow::Gitea);
                        note_arches(&mut out, &doc);
                        out.composition = Composition::of(&doc);
                        out.nothing_to_install = NothingToInstall::beside(&doc);
                        match pull_of(&doc, &rrid) {
                            Ok(api) => {
                                let pulls = read_pulls(ctx, &api, groups).await;
                                let head = pulls
                                    .iter()
                                    .find_map(|p| p.as_ref().ok().map(|p| p.head.clone()));
                                match off_codestream(&rrid, &pulls) {
                                    Some(reason) => {
                                        out.fail(Source::Gitea, &reason);
                                        for err in pulls.iter().filter_map(|p| p.as_ref().err()) {
                                            out.fail(Source::Gitea, err);
                                        }
                                        Commit::Unknown
                                    }
                                    None => {
                                        fill_pull(&mut out, pulls);
                                        Commit::Compare {
                                            commit: doc.update.origin.commit.clone(),
                                            head,
                                        }
                                    }
                                }
                            }
                            Err(reason) => {
                                out.fail(Source::Document, &reason);
                                Commit::Unknown
                            }
                        }
                    }
                    DocRead::Doc(doc) => {
                        out.workflow = Field::Known(Workflow::Obs);
                        note_arches(&mut out, &doc);
                        out.composition = Composition::NotApplicable;
                        fill_obs(&mut out, &rrid, read_obs(ctx, &rrid).await);
                        Commit::NotNeeded
                    }
                    DocRead::Stale => {
                        out.composition =
                            Composition::unknown("TeReGen flags the published document stale");
                        out.fail(
                            Source::Document,
                            "TeReGen flags the published document stale, so it names no pull \
                             request to read; pass the pull request URL",
                        );
                        Commit::ServerStale
                    }
                    DocRead::Failed(reason) => {
                        out.composition = Composition::unknown(&reason);
                        out.fail(
                            Source::Document,
                            &format!(
                                "{reason}; without the published document there is no pull \
                                 request to read: pass its URL"
                            ),
                        );
                        Commit::Unknown
                    }
                };
                if matches!(out.composition, Composition::Known { .. })
                    && let Some(reason) = unmatched(&commit)
                {
                    out.composition = Composition::unknown(reason);
                    out.nothing_to_install = None;
                }
                out.template = template_of(&mut out, status, commit);
            } else {
                out.workflow = Field::Known(Workflow::Obs);
                out.composition = Composition::NotApplicable;
                let (status, gate) = tokio::join!(read_status(ctx, &id), read_obs(ctx, &rrid));
                fill_obs(&mut out, &rrid, gate);
                out.template = template_of(&mut out, status, Commit::NotNeeded);
            }
        }
    }
    out
}

/// Why a document's composition cannot be taken as the update's, judged by
/// its origin commit against the pull request head; `None` when they match.
fn unmatched(commit: &Commit) -> Option<&'static str> {
    match commit {
        Commit::Compare {
            commit: Some(commit),
            head: Some(head),
        } if commit == head => None,
        Commit::Compare {
            commit: Some(_),
            head: Some(_),
        } => Some(
            "the published document was generated from another commit than the pull request head",
        ),
        Commit::Compare { commit: None, .. } => {
            Some("the published document names no update.origin.commit")
        }
        Commit::Compare { head: None, .. } => Some("the pull request could not be read"),
        Commit::NotNeeded | Commit::ServerStale | Commit::Unknown => {
            Some("the published document's pull request could not be confirmed as the update's")
        }
    }
}

fn note_arches(out: &mut UpdateReview, doc: &ReportDocument) {
    for line in arch_notes(doc) {
        out.notes.push(format!("{}: {line}", out.update));
    }
}

/// The document's pull request API URL, refused unless it is the RRID's.
fn pull_of(doc: &ReportDocument, rrid: &RequestReviewID) -> Result<String, String> {
    let api = doc
        .update
        .origin
        .api
        .as_deref()
        .ok_or("the published document names no pull request API URL")?;
    match pull_api(api) {
        Some((api, number)) if number == rrid.review_id => Ok(api),
        Some((_, number)) => Err(format!(
            "the published document names pull request {number}, not the RRID's {}",
            rrid.review_id
        )),
        None => Err("the published document's update.origin.api is not a pull request URL".into()),
    }
}

/// Why the pull request is not on the RRID's codestream branch
/// ([`RequestKind::codestream_branch`]), when it is not; `None` when nothing
/// was read or the kind has no such branch.
fn off_codestream(rrid: &RequestReviewID, pulls: &[Result<PullState, String>]) -> Option<String> {
    // Every entry is one read of the same pull request URL, once per group.
    let pull = pulls.iter().find_map(|p| p.as_ref().ok())?;
    let expected = rrid.kind.codestream_branch(&rrid.maintenance_id)?;
    match pull.base.as_deref() {
        Some(base) if base == expected => None,
        actual => Some(format!(
            "pull request {}'s base branch is {}, not {expected}",
            rrid.review_id,
            actual.map_or_else(|| "absent".to_owned(), text)
        )),
    }
}

fn text(value: &str) -> String {
    one_line(value, Some(TEXT_LIMIT))
}

fn fill_pull(out: &mut UpdateReview, pulls: Vec<Result<PullState, String>>) {
    out.state = Field::NotApplicable;
    out.state_since = Field::NotApplicable;
    let mut reviews = Vec::new();
    for pull in pulls {
        match pull {
            Ok(pull) => {
                if reviews.is_empty() {
                    out.created = Field::known_or_unknown(pull.created.as_deref().map(text));
                    out.base = Field::known_or_unknown(pull.base.as_deref().map(text));
                    out.head = Field::Known(text(&pull.head));
                }
                reviews.push(pull_review(out, pull));
            }
            Err(reason) => out.fail(Source::Gitea, &reason),
        }
    }
    if !reviews.is_empty() {
        out.reviews = Field::Known(reviews);
    }
}

/// One group's review from its pull request read; an unreadable gate is a
/// failure as well as `?`.
fn pull_review(out: &mut UpdateReview, pull: PullState) -> GroupReview {
    let (gate, since) = match pull.gate {
        PullReviewGate::None => (Gate::None, Field::None),
        PullReviewGate::Known(g) => (
            Gate::Known {
                state: match g.verdict {
                    PullVerdict::Owed => GateState::Owed,
                    PullVerdict::Approved => GateState::Approved,
                    PullVerdict::ChangesRequested => GateState::ChangesRequested,
                },
                stale: g.stale,
                closed: g.closed,
            },
            Field::known_or_unknown(g.since.as_deref().map(text)),
        ),
        PullReviewGate::Unknown(reason) => {
            out.fail(Source::Gitea, &reason);
            (Gate::Unknown, Field::Unknown)
        }
    };
    GroupReview {
        group: text(&pull.group),
        automated: false,
        owner: match pull.owner.as_deref() {
            None => Owner::None,
            Some("") => Owner::Unknown,
            Some(login) => Owner::Known { login: text(login) },
        },
        gate,
        since,
    }
}

fn fill_obs(out: &mut UpdateReview, rrid: &RequestReviewID, gate: Result<RequestGate, String>) {
    out.head = Field::NotApplicable;
    out.base = Field::NotApplicable;
    let gate = match gate {
        Ok(gate) => gate,
        Err(reason) => {
            out.fail(Source::Obs, &reason);
            return;
        }
    };
    if rrid.kind == RequestKind::Maintenance {
        let expected = format!("SUSE:Maintenance:{}", rrid.maintenance_id);
        if gate.source_project.as_deref() != Some(expected.as_str()) {
            let actual = gate.source_project.as_deref().unwrap_or("absent");
            out.fail(
                Source::Obs,
                &format!(
                    "request {}'s source project is {actual}, not {expected}",
                    rrid.review_id
                ),
            );
            return;
        }
    }
    out.state = Field::known_or_unknown((!gate.state.is_empty()).then(|| text(&gate.state)));
    out.state_since = Field::known_or_unknown(gate.state_since.as_deref().map(text));
    out.created = Field::known_or_unknown(gate.created.as_deref().map(text));
    let mut reviews = Vec::new();
    for g in &gate.groups {
        let owner = match &g.owner {
            GroupOwner::Nobody => Owner::None,
            GroupOwner::User(user) => Owner::Known { login: text(user) },
            GroupOwner::Unnamed => Owner::Unknown,
            GroupOwner::Disputed { hold, history } => {
                let named = if history.is_empty() {
                    "nobody".to_owned()
                } else {
                    text(&history.join(", "))
                };
                out.notes.push(format!(
                    "{}: who holds {} is unclear: its open user review names {}, its review \
                     history {named}",
                    out.update,
                    text(&g.group),
                    hold.as_deref().map_or_else(|| "nobody".to_owned(), text),
                ));
                Owner::Disputed {
                    hold: hold.as_deref().map(text),
                    history: history.iter().map(|h| text(h)).collect(),
                }
            }
        };
        reviews.push(GroupReview {
            group: text(&g.group),
            automated: g.automated,
            owner,
            gate: Gate::Known {
                state: match g.verdict {
                    GroupVerdict::Open => GateState::New,
                    GroupVerdict::Assigned => GateState::Assigned,
                    GroupVerdict::Accepted => GateState::Accepted,
                },
                stale: false,
                closed: false,
            },
            since: Field::known_or_unknown(g.since.as_deref().map(text)),
        });
    }
    out.reviews = Field::Known(reviews);
}

fn template_of(
    out: &mut UpdateReview,
    status: Result<TemplateStatus, String>,
    commit: Commit,
) -> Template {
    let status = match status {
        Ok(status) => status,
        Err(reason) => {
            out.fail(Source::Teregen, &reason);
            return Template::Unknown;
        }
    };
    if status.generating() {
        return Template::Generating;
    }
    if !status.template {
        return Template::Missing {
            error: status
                .minion_error
                .as_deref()
                .and_then(|e| e.lines().map(str::trim).find(|l| !l.is_empty()))
                .map(text),
            code: status
                .minion_error_code
                .as_deref()
                .map(|c| one_line(c, Some(QUOTE_LIMIT)))
                .filter(|c| !c.trim().is_empty()),
            no_qa_rpms: (status.minion_error_code.as_deref() == Some(NO_QA_RPMS))
                .then(|| NoQaRpms::of(&status.minion_error_detail))
                .flatten(),
        };
    }
    match commit {
        Commit::NotNeeded => Template::Current,
        Commit::ServerStale => Template::Stale,
        Commit::Unknown => Template::Unknown,
        Commit::Compare { commit: None, .. } => {
            out.fail(
                Source::Document,
                "the published document names no update.origin.commit",
            );
            Template::Unknown
        }
        Commit::Compare { head: None, .. } => Template::Unknown,
        Commit::Compare {
            commit: Some(commit),
            head: Some(head),
        } => {
            if commit == head {
                Template::Current
            } else {
                Template::Stale
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn composed(binaries: &[(&str, &[&str])]) -> Composition {
        Composition::Known {
            groups: binaries
                .iter()
                .map(|(b, products)| {
                    let on = products
                        .iter()
                        .map(|p| ComposedOn {
                            product: (*p).to_owned(),
                            version: "16.0".to_owned(),
                            archs: vec!["x86_64".to_owned()],
                        })
                        .collect();
                    ComposedGroup {
                        binaries: vec![(*b).to_owned()],
                        on,
                    }
                })
                .collect(),
            not_composed: Field::Unknown,
        }
    }

    #[test]
    fn composition_summaries() {
        let cases = [
            (composed(&[("a", &["SLES-SAP"])]), "SLES-SAP 16.0 only"),
            (
                composed(&[("a", &["SLES", "SLES-SAP"]), ("b", &["SLES", "SLES-SAP"])]),
                "SLES 16.0, SLES-SAP 16.0",
            ),
            (
                composed(&[("a", &["SLES", "SLES-SAP"]), ("b", &["SLES-SAP"])]),
                "SLES 16.0, SLES-SAP 16.0 (not every binary on each)",
            ),
            (composed(&[]), "no install targets in the document"),
            (Composition::unknown("x"), "?"),
            (Composition::NotApplicable, "n/a"),
        ];
        for (composition, want) in cases {
            assert_eq!(composition.to_string(), want);
        }
    }

    fn trento() -> ReportDocument {
        mtui_types::fixtures::SLFO_GITEA.parse().unwrap()
    }

    fn one_target(product: &str, version: &str, arch: &str, binaries: &[String]) -> ReportDocument {
        let mut doc = trento();
        let mut target = doc.install.targets[0].clone();
        target.product = product.to_owned();
        target.version = version.to_owned();
        target.arch = arch.to_owned();
        target.binaries = binaries
            .iter()
            .map(|b| (b.clone(), "1-1.noarch".to_owned()))
            .collect();
        doc.install.targets = vec![target];
        doc
    }

    /// Product, version, arch and binary name are the document's text, each
    /// sanitised where the composition is built.
    #[test]
    fn a_composition_is_sanitised_where_it_is_built() {
        use crate::commands::testkit::teregen::{HOSTILE_PRODUCT, HOSTILE_VERSION};
        let doc = one_target(
            HOSTILE_PRODUCT,
            HOSTILE_VERSION,
            "x86_64\u{1b}[2J\u{2028}a",
            &["trento\u{202e}\u{9b}2J\nb".to_owned()],
        );
        assert_eq!(
            Composition::of(&doc),
            Composition::Known {
                groups: vec![ComposedGroup {
                    binaries: vec!["trento b".to_owned()],
                    on: vec![ComposedOn {
                        product: "SLESX".to_owned(),
                        version: "16.0 forged: line".to_owned(),
                        archs: vec!["x86_64 a".to_owned()],
                    }],
                }],
                not_composed: Field::Unknown,
            }
        );
    }

    #[test]
    fn an_unknown_compositions_reason_is_one_clean_line() {
        assert_eq!(
            Composition::unknown("a\u{1b}[2J\nb\u{2028}c\u{202e}"),
            Composition::Unknown {
                reason: "a b c".to_owned()
            }
        );
    }

    /// 200 binaries on the same products serialise as one group: each name
    /// once and the product list once, not once per binary.
    #[test]
    fn a_200_binary_update_serialises_as_one_group_under_8_kib() {
        let binaries: Vec<String> = (0..200).map(|i| format!("binary-number-{i:03}")).collect();
        let mut doc = one_target("SLES", "16.0", "x86_64", &binaries);
        for arch in ["aarch64", "ppc64le", "s390x"] {
            let mut target = doc.install.targets[0].clone();
            target.arch = arch.to_owned();
            doc.install.targets.push(target);
        }
        let composition = Composition::of(&doc);
        let Composition::Known { groups, .. } = &composition else {
            panic!("{composition:?}");
        };
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].binaries.len(), 200);
        let size = serde_json::to_string_pretty(&composition).unwrap().len();
        assert!(size < 8 * 1024, "{size} bytes");
    }

    /// Binaries on different products form one group per product list.
    #[test]
    fn binaries_are_grouped_by_the_products_composing_them() {
        let mut doc = one_target("SLES", "16.0", "x86_64", &["a".to_owned(), "b".to_owned()]);
        let mut sap = doc.install.targets[0].clone();
        sap.product = "SLES-SAP".to_owned();
        sap.binaries.remove("b");
        doc.install.targets.push(sap);
        let json = serde_json::to_value(Composition::of(&doc)).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "status": "known",
                "groups": [
                    {"binaries": ["b"], "on": [
                        {"product": "SLES", "version": "16.0", "archs": ["x86_64"]},
                    ]},
                    {"binaries": ["a"], "on": [
                        {"product": "SLES", "version": "16.0", "archs": ["x86_64"]},
                        {"product": "SLES-SAP", "version": "16.0", "archs": ["x86_64"]},
                    ]},
                ],
                "not_composed": {"status": "unknown"},
            })
        );
    }

    /// Architectures split the groups; the text summary names products only.
    #[test]
    fn architectures_split_the_groups_but_not_the_text() {
        let both = ["a".to_owned(), "b".to_owned()];
        let mut doc = one_target("SLES", "16.0", "x86_64", &both);
        let mut aarch64 = doc.install.targets[0].clone();
        aarch64.arch = "aarch64".to_owned();
        aarch64.binaries.remove("b");
        doc.install.targets.push(aarch64);
        let composition = Composition::of(&doc);
        let Composition::Known { groups, .. } = &composition else {
            panic!("{composition:?}");
        };
        let archs: Vec<(&[String], &[String])> = groups
            .iter()
            .map(|g| (g.binaries.as_slice(), g.on[0].archs.as_slice()))
            .collect();
        assert_eq!(
            archs,
            [
                (
                    &["a".to_owned()][..],
                    &["aarch64".to_owned(), "x86_64".to_owned()][..]
                ),
                (&["b".to_owned()][..], &["x86_64".to_owned()][..]),
            ]
        );
        assert_eq!(composition.to_string(), "SLES 16.0 only");

        let mut sap = doc.install.targets[0].clone();
        sap.product = "SLES-SAP".to_owned();
        doc.install.targets.push(sap);
        assert_eq!(
            Composition::of(&doc).to_string(),
            "SLES 16.0, SLES-SAP 16.0"
        );
    }

    /// Absent is unknown, never empty; names are cleaned like the others.
    #[test]
    fn not_composed_is_the_documents_names() {
        let names = |of: Option<&[&str]>| {
            let mut doc = trento();
            doc.install.not_composed = of.map(|names| {
                names
                    .iter()
                    .map(|n| ((*n).to_owned(), vec!["1-1.1.x86_64".to_owned()]))
                    .collect()
            });
            match Composition::of(&doc) {
                Composition::Known { not_composed, .. } => not_composed,
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(names(None), Field::Unknown);
        assert_eq!(names(Some(&[])), Field::Known(Vec::new()));
        assert_eq!(
            names(Some(&["b", "a\u{1b}[2J\u{2028}x\u{202e}"])),
            Field::Known(vec!["a x".to_owned(), "b".to_owned()])
        );
        let eleven: Vec<String> = (0..11).map(|i| format!("bin{i:02}")).collect();
        let refs: Vec<&str> = eleven.iter().map(String::as_str).collect();
        assert_eq!(names(Some(&refs)), Field::Known(eleven));
    }

    fn status(
        template: bool,
        state: Option<&str>,
        error: Option<&str>,
    ) -> Result<TemplateStatus, String> {
        Ok(TemplateStatus {
            template,
            minion_state: state.map(str::to_owned),
            minion_error: error.map(str::to_owned),
            minion_error_code: None,
            minion_error_detail: MinionErrorDetail::default(),
        })
    }

    #[test]
    fn template_states_and_labels() {
        let compare = |commit: &str, head: &str| Commit::Compare {
            commit: Some(commit.to_owned()),
            head: Some(head.to_owned()),
        };
        let mut out = UpdateReview::new("U".to_owned());
        let cases = [
            (status(true, None, None), compare("a", "a"), "current"),
            (status(true, None, None), compare("a", "b"), "stale"),
            (
                status(true, Some("active"), None),
                compare("a", "a"),
                "generating",
            ),
            (
                status(false, Some("failed"), Some("\n no build\nmore")),
                Commit::NotNeeded,
                "missing: no build",
            ),
            (status(false, None, None), Commit::NotNeeded, "missing"),
            (status(true, None, None), Commit::ServerStale, "stale"),
            (status(true, None, None), Commit::NotNeeded, "current"),
        ];
        for (status, commit, want) in cases {
            assert_eq!(template_of(&mut out, status, commit).to_string(), want);
        }
        assert!(out.failures.is_empty());
        assert_eq!(
            template_of(&mut out, Err("down".into()), Commit::NotNeeded),
            Template::Unknown
        );
        assert_eq!(out.failures[0].source, Source::Teregen);
        let no_commit = Commit::Compare {
            commit: None,
            head: Some("a".into()),
        };
        assert_eq!(
            template_of(&mut out, status(true, None, None), no_commit),
            Template::Unknown
        );
        assert_eq!(out.failures[1].source, Source::Document);
        assert_eq!(Template::NotApplicable.to_string(), "n/a");
        assert_eq!(Template::Unknown.to_string(), "?");
    }

    /// A failed regeneration leaves the template it did not replace.
    #[test]
    fn an_existing_template_keeps_its_state_beside_a_failure_code() {
        let mut out = UpdateReview::new("U".to_owned());
        let mut failed = status(true, Some("failed"), Some("x")).unwrap();
        failed.minion_error_code = Some(NO_QA_RPMS.to_owned());
        assert_eq!(
            template_of(&mut out, Ok(failed), Commit::NotNeeded),
            Template::Current
        );
    }

    #[test]
    fn gate_labels() {
        let known = |state, stale, closed| Gate::Known {
            state,
            stale,
            closed,
        };
        let cases = [
            (known(GateState::Owed, false, false), "owed"),
            (known(GateState::Owed, false, true), "closed"),
            (known(GateState::Approved, false, false), "approved"),
            (known(GateState::Approved, true, false), "approved, stale"),
            (
                known(GateState::ChangesRequested, false, false),
                "changes-requested",
            ),
            (
                known(GateState::ChangesRequested, true, false),
                "changes-requested, stale",
            ),
            (known(GateState::New, false, false), "new"),
            (known(GateState::Assigned, false, false), "new (assigned)"),
            (known(GateState::Accepted, false, false), "accepted"),
            (Gate::None, "-"),
            (Gate::Unknown, "?"),
        ];
        for (gate, want) in cases {
            assert_eq!(gate.to_string(), want);
        }
    }

    #[test]
    fn field_and_owner_labels() {
        assert_eq!(Field::Known("x").to_string(), "x");
        assert_eq!(Field::<&str>::Unknown.to_string(), "?");
        assert_eq!(Field::<&str>::None.to_string(), "-");
        assert_eq!(Field::<&str>::NotApplicable.to_string(), "n/a");
        assert_eq!(Owner::None.to_string(), "-");
        assert_eq!(
            Owner::Disputed {
                hold: None,
                history: vec![]
            }
            .to_string(),
            "?"
        );
    }

    #[test]
    fn json_shape_is_tagged() {
        let gate = serde_json::to_value(Gate::Known {
            state: GateState::ChangesRequested,
            stale: true,
            closed: false,
        })
        .unwrap();
        assert_eq!(
            gate,
            serde_json::json!({"status": "known", "state": "changes_requested", "stale": true, "closed": false})
        );
        assert_eq!(
            serde_json::to_value(Field::Known("main")).unwrap(),
            serde_json::json!({"status": "known", "value": "main"})
        );
        assert_eq!(
            serde_json::to_value(Field::<String>::Unknown).unwrap(),
            serde_json::json!({"status": "unknown"})
        );
        assert_eq!(
            serde_json::to_value(Template::Missing {
                error: None,
                code: None,
                no_qa_rpms: None
            })
            .unwrap(),
            serde_json::json!({"status": "missing", "error": null})
        );
    }

    #[test]
    fn pull_api_accepts_web_and_api_urls_only() {
        let api = "https://src.suse.de/api/v1/repos/products/SLFO/pulls/7".to_owned();
        assert_eq!(
            pull_api("https://src.suse.de/products/SLFO/pulls/7"),
            Some((api.clone(), 7))
        );
        assert_eq!(pull_api(&api), Some((api, 7)));
        assert_eq!(
            pull_api("https://u:p@h:8443/o/r/pulls/2"),
            Some(("https://h:8443/api/v1/repos/o/r/pulls/2".to_owned(), 2))
        );
        for bad in [
            "https://src.suse.de/products/SLFO/pulls/7/files",
            "https://src.suse.de/products/SLFO/issues/7",
            "https://src.suse.de/SLFO/pulls/7",
            "https://src.suse.de/products/SLFO/pulls/x",
            "ftp://src.suse.de/products/SLFO/pulls/7",
            "SUSE:Bogus:1:2",
        ] {
            assert_eq!(pull_api(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_refused_url_does_not_echo_its_credentials() {
        let message = parse_target("https://user:s3cret@h/o/r/issues/1").unwrap_err();
        assert!(message.starts_with("https://"), "{message}");
        assert!(!message.contains("s3cret"), "{message}");
    }

    fn obs_review(gate: RequestGate) -> UpdateReview {
        let mut out = UpdateReview::new("U".to_owned());
        let rrid = RequestReviewID::parse("SUSE:PI:1.1:5").unwrap();
        fill_obs(&mut out, &rrid, Ok(gate));
        out
    }

    fn request_gate(created: Option<&str>, when: Option<&str>) -> RequestGate {
        RequestGate {
            state: "review".to_owned(),
            state_since: when.map(str::to_owned),
            created: created.map(str::to_owned),
            source_project: None,
            groups: vec![],
        }
    }

    /// A blank assignee from the marker replay is unknown, never a login.
    #[test]
    fn a_blank_gitea_owner_is_unknown() {
        let mut out = UpdateReview::new("U".to_owned());
        fill_pull(
            &mut out,
            vec![Ok(PullState {
                group: "qam-sle".to_owned(),
                owner: Some(String::new()),
                gate: PullReviewGate::None,
                created: None,
                base: None,
                head: "abc".to_owned(),
            })],
        );
        let Field::Known(reviews) = &out.reviews else {
            panic!("{:?}", out.reviews);
        };
        assert_eq!(reviews[0].owner, Owner::Unknown);
        assert_eq!(reviews[0].owner.to_string(), "?");
        assert_eq!(
            serde_json::to_value(&reviews[0].owner).unwrap(),
            serde_json::json!({"status": "unknown"})
        );
    }

    /// A pull request with no base branch, or one that only starts with the
    /// codestream's, is off the codestream; one that could not be read is not
    /// judged.
    #[test]
    fn an_absent_base_is_off_the_codestream() {
        let rrid = RequestReviewID::parse("SUSE:SLFO:1.1:5").unwrap();
        let pull = |base: Option<&str>| PullState {
            group: "qam-sle".to_owned(),
            owner: None,
            gate: PullReviewGate::None,
            created: None,
            base: base.map(str::to_owned),
            head: "abc".to_owned(),
        };
        assert_eq!(
            off_codestream(&rrid, &[Ok(pull(None))]).as_deref(),
            Some("pull request 5's base branch is absent, not slfo-1.1")
        );
        assert_eq!(off_codestream(&rrid, &[Ok(pull(Some("slfo-1.1")))]), None);
        assert_eq!(off_codestream(&rrid, &[Err("down".to_owned())]), None);
        let rrid = RequestReviewID::parse("SUSE:SLFO:1.2:5").unwrap();
        for base in ["slfo-1.20", "slfo-1.2-x"] {
            assert_eq!(
                off_codestream(&rrid, &[Ok(pull(Some(base)))]),
                Some(format!(
                    "pull request 5's base branch is {base}, not slfo-1.2"
                )),
                "{base}"
            );
        }
    }

    /// A kernel pull request must be on its own `slfo-kernel-<x.y>` branch:
    /// the SLFO branch of the same codestream is another queue.
    #[test]
    fn a_kernel_pull_request_is_on_its_kernel_branch() {
        let rrid = RequestReviewID::parse("SUSE:SLFO_Kernel:1.0:420").unwrap();
        let pull = |base: &str| PullState {
            group: "qam-sle".to_owned(),
            owner: None,
            gate: PullReviewGate::None,
            created: None,
            base: Some(base.to_owned()),
            head: "abc".to_owned(),
        };
        assert_eq!(off_codestream(&rrid, &[Ok(pull("slfo-kernel-1.0"))]), None);
        assert_eq!(
            off_codestream(&rrid, &[Ok(pull("slfo-1.0"))]).as_deref(),
            Some("pull request 420's base branch is slfo-1.0, not slfo-kernel-1.0")
        );
    }

    /// A blank OBS holder is unknown, with no dispute note.
    #[test]
    fn an_unnamed_obs_holder_is_unknown_without_a_note() {
        let mut gate = request_gate(Some("C"), Some("W"));
        gate.groups = vec![mtui_datasources::obs::gate::GroupGate {
            group: "qam-sle".to_owned(),
            automated: false,
            owner: GroupOwner::Unnamed,
            verdict: GroupVerdict::Assigned,
            since: None,
        }];
        let out = obs_review(gate);
        let Field::Known(reviews) = &out.reviews else {
            panic!("{:?}", out.reviews);
        };
        assert_eq!(reviews[0].owner, Owner::Unknown);
        assert!(out.notes.is_empty(), "{:?}", out.notes);
    }

    /// A request without a state name is unknown, and its groups still show.
    #[test]
    fn a_blank_obs_state_is_unknown() {
        let mut gate = request_gate(Some("C"), Some("W"));
        gate.state = String::new();
        let out = obs_review(gate);
        assert_eq!(out.state, Field::Unknown);
        assert!(out.in_review());
    }

    /// An absent OBS time is unknown, never "nothing".
    #[test]
    fn absent_obs_times_are_unknown() {
        let out = obs_review(request_gate(None, None));
        assert_eq!(out.created, Field::Unknown);
        assert_eq!(out.state_since, Field::Unknown);
        let out = obs_review(request_gate(Some("C"), Some("W")));
        assert_eq!(out.created, Field::Known("C".to_owned()));
        assert_eq!(out.state_since, Field::Known("W".to_owned()));
    }

    /// One read's challenge answer signs the next read's first OBS request.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn reads_on_one_context_share_the_obs_realm() {
        use crate::commands::testkit::{NoOscrc, teregen::write_oscrc};
        use mtui_datasources::VerifyPolicy;
        use wiremock::matchers::{header_exists, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let obs = MockServer::start().await;
        let request = "<request id='70000'><state name='review'/>\
             <action type='maintenance_release'>\
             <source project='SUSE:PI:1.1' package='p'/></action>\
             <review state='accepted' by_group='qam-sle'/></request>";
        Mock::given(method("GET"))
            .and(path("/request/70000"))
            .and(header_exists("authorization"))
            .respond_with(ResponseTemplate::new(200).set_body_string(request))
            .with_priority(1)
            .mount(&obs)
            .await;
        Mock::given(method("GET"))
            .and(path("/request/70000"))
            .respond_with(
                ResponseTemplate::new(401)
                    .insert_header("WWW-Authenticate", "Signature realm=\"OBS\""),
            )
            .mount(&obs)
            .await;
        let dir = tempfile::TempDir::new().unwrap();
        let _oscrc = NoOscrc::set_to(&write_oscrc(dir.path(), &obs));
        let mut config = Config::default();
        config.obs_api_url = obs.uri();
        let ctx = ReadContext {
            config,
            http: HttpClient::new(VerifyPolicy::Default(true)).unwrap(),
            budget: Duration::from_secs(30),
            obs_realm: Arc::default(),
        };
        let rrid = RequestReviewID::parse("SUSE:PI:1.1:70000").unwrap();

        read_obs(&ctx, &rrid).await.unwrap();
        read_obs(&ctx, &rrid).await.unwrap();

        let unsigned = obs
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.headers.get("Authorization").is_none())
            .count();
        assert_eq!(unsigned, 1, "only the first read is challenged");
    }
}
