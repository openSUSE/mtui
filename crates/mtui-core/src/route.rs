//! Where an SLFO update's binaries ship, by the product-composer files of the
//! products its codestream feeds (`[composer] products`): `review_state
//! --route`. Read-only; the files are fetched once per product branch per
//! session.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mtui_config::{ComposerProduct, Config};
use mtui_datasources::gitea::repo_file;
use mtui_datasources::{DocumentFetch, HttpClient, TeregenV2};
use mtui_types::composer::{
    COMPOSE_PATH, GROUPS_PATH, PACKAGEHUB_PATH, ProductFiles, ProductIndex, RouteClass,
    UNSORTED_PATH, strongest,
};
use mtui_types::{RequestKind, RequestReviewID};
use serde::Serialize;
use tokio::sync::OnceCell;

use crate::commands::support::one_line;
use crate::review::{Failure, Field, Source, TEXT_LIMIT, Target, Template, UpdateReview};

/// One shared cell per `<gitea_url> <owner/repo#branch>`.
pub(crate) struct Cells<T>(Arc<Mutex<HashMap<String, Arc<OnceCell<T>>>>>);

impl<T> Clone for Cells<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T> Default for Cells<T> {
    fn default() -> Self {
        Self(Arc::default())
    }
}

impl<T> Cells<T> {
    fn cell(&self, key: String) -> Arc<OnceCell<T>> {
        let mut map = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(map.entry(key).or_default())
    }
}

/// Indexed composer files, shared across
/// [`fork_for_call`](crate::session::Session::fork_for_call). A failed read
/// is not kept, so the next call tries again.
pub(crate) type ComposerCache = Cells<Arc<ProductIndex>>;

/// One call's reads, failures included: every update of the call shares one
/// read of a product, so a failing one costs one budget, not one per update.
pub(crate) type CallReads = Cells<Result<Arc<ProductIndex>, String>>;

/// Where the binary names came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Binaries {
    /// `--binary`.
    Given,
    /// The published document's `install.targets` and
    /// `install.not_composed`.
    Document,
}

impl fmt::Display for Binaries {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Given => "given, not checked against the update",
            Self::Document => "from the published document",
        })
    }
}

/// Binaries one update's route shows.
pub(crate) const MAX_BINARIES: usize = 20;

/// Binaries the routes of one call show between them, however many updates
/// it names.
pub(crate) const CALL_BINARIES: usize = 40;

/// Groups, and media, one answer lists.
const MAX_LISTED: usize = 10;

pub(crate) fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// `names` as printable text, cut to the first [`MAX_LISTED`], and how many
/// were cut.
fn listed(names: &[String]) -> (Vec<String>, usize) {
    let shown = names
        .iter()
        .take(MAX_LISTED)
        .map(|n| one_line(n, Some(TEXT_LIMIT)))
        .collect();
    (shown, names.len().saturating_sub(MAX_LISTED))
}

/// A cut list, worded as [`mtui_types::sanitize::one_line_list`] words one.
fn and_more(shown: &[String], omitted: usize) -> String {
    let mut out = shown.join(", ");
    if omitted > 0 {
        out.push_str(&format!(", and {omitted} more"));
    }
    out
}

/// One product's answer for a binary its files hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProductAnswer {
    /// `owner/repo#branch`.
    pub product: String,
    /// What its files say.
    pub class: RouteClass,
    /// The first [`MAX_LISTED`] top-level groups of `groups.yml` listing it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<String>,
    /// The groups past those.
    #[serde(skip_serializing_if = "is_zero")]
    pub groups_omitted: usize,
    /// The first [`MAX_LISTED`] media composing it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub media: Vec<String>,
    /// The media past those.
    #[serde(skip_serializing_if = "is_zero")]
    pub media_omitted: usize,
}

/// Where one binary ships.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BinaryRoute {
    /// The binary (RPM) name.
    pub binary: String,
    /// The strongest class over the products.
    pub class: RouteClass,
    /// The answer of each product holding it.
    pub products: Vec<ProductAnswer>,
}

/// Where an update's binaries ship.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Route {
    /// Read, or not needed: no binary is named for an update with nothing to
    /// install.
    Known {
        /// The SLFO codestream.
        codestream: String,
        /// Its products, `owner/repo#branch`: the files of each were read.
        /// Empty only when none was needed.
        products_read: Vec<String>,
        /// Where the binary names came from.
        from: Binaries,
        /// At most [`MAX_BINARIES`] binaries, the weakest class first, by
        /// name within a class.
        binaries: Vec<BinaryRoute>,
        /// The binaries not shown, counted by class.
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        binaries_omitted: BTreeMap<RouteClass, usize>,
    },
    /// Could not be read.
    Unknown {
        /// Why, as one line.
        reason: String,
    },
    /// Not an SLFO update, or its codestream has no composer data.
    NotApplicable,
}

impl Route {
    fn unknown(reason: &str) -> Self {
        Self::Unknown {
            reason: one_line(reason, Some(TEXT_LIMIT)),
        }
    }
}

/// Moves the binaries past the first `keep` into the counts by class.
fn omit(binaries: &mut Vec<BinaryRoute>, keep: usize, omitted: &mut BTreeMap<RouteClass, usize>) {
    for cut in binaries.drain(keep.min(binaries.len())..) {
        *omitted.entry(cut.class).or_default() += 1;
    }
}

/// Cuts `routes`, in order, to [`CALL_BINARIES`] shown between them; the
/// number of routes cut.
pub(crate) fn within_call_budget<'a>(routes: impl IntoIterator<Item = &'a mut Route>) -> usize {
    let mut left = CALL_BINARIES;
    let mut cut = 0;
    for route in routes {
        if let Route::Known {
            binaries,
            binaries_omitted,
            ..
        } = route
        {
            if binaries.len() > left {
                omit(binaries, left, binaries_omitted);
                cut += 1;
            }
            left -= binaries.len();
        }
    }
    cut
}

/// What a route read needs, owned so it can run off a `!Sync` session.
#[derive(Clone)]
pub(crate) struct RouteContext {
    pub config: Config,
    pub http: HttpClient,
    pub cache: ComposerCache,
    pub reads: CallReads,
    pub budget: Duration,
}

/// The SLFO codestream `target` belongs to; `Err` with the route when it has
/// none to look up.
fn codestream(review: &UpdateReview, target: &Target) -> Result<String, Route> {
    match target {
        Target::Rrid(rrid) if rrid.kind == RequestKind::Slfo => Ok(rrid.maintenance_id.clone()),
        Target::Rrid(_) => Err(Route::NotApplicable),
        Target::Pull { .. } => match &review.base {
            Field::Known(base) => base
                .strip_prefix("slfo-")
                .filter(|cs| !cs.starts_with("kernel-"))
                .map(str::to_owned)
                .ok_or(Route::NotApplicable),
            _ => Err(Route::unknown(
                "the pull request's base branch could not be read, so its codestream is unknown",
            )),
        },
    }
}

/// Where `review`'s binaries ship, and the sources that could not be read.
/// The names are `given`, or else the published document's when the
/// template is current; a current document with nothing to install and no
/// `install.not_composed` name names none, and without `given` no request is
/// sent for it.
pub(crate) async fn route_of(
    ctx: &RouteContext,
    review: &UpdateReview,
    target: &Target,
    given: &[String],
) -> (Route, Vec<Failure>) {
    let mut failures = Vec::new();
    let mut fail = |source, reason: &str| {
        failures.push(Failure {
            update: review.update.clone(),
            source,
            reason: one_line(reason, Some(TEXT_LIMIT)),
        });
    };
    let codestream = match codestream(review, target) {
        Ok(cs) => cs,
        Err(route) => return (route, failures),
    };
    let products = match ctx.config.composer_products.get(&codestream) {
        Some(p) if !p.is_empty() => p,
        _ => return (Route::NotApplicable, failures),
    };
    if given.is_empty()
        && review.nothing_to_install.is_some()
        && review
            .composition
            .not_composed()
            .is_none_or(<[String]>::is_empty)
        && matches!(review.template, Template::Current)
    {
        return (
            Route::Known {
                codestream,
                products_read: Vec::new(),
                from: Binaries::Document,
                binaries: Vec::new(),
                binaries_omitted: BTreeMap::new(),
            },
            failures,
        );
    }
    let (from, names): (Binaries, BTreeSet<String>) = if given.is_empty() {
        match (target, &review.template) {
            (Target::Rrid(rrid), Template::Current) => match document_binaries(ctx, rrid).await {
                Ok(names) => (Binaries::Document, names),
                Err(reason) => {
                    fail(Source::Document, &reason);
                    return (Route::unknown(&reason), failures);
                }
            },
            (Target::Rrid(_), template) => {
                let reason = format!(
                    "the template is {template}, so no current document names the update's \
                     binaries: pass --binary"
                );
                return (Route::unknown(&reason), failures);
            }
            (Target::Pull { .. }, _) => {
                return (
                    Route::unknown(
                        "a pull request URL names no RRID, so no document names its binaries: \
                         pass --binary",
                    ),
                    failures,
                );
            }
        }
    } else {
        (Binaries::Given, given.iter().cloned().collect())
    };
    let indexes = futures::future::join_all(products.iter().map(|p| index_of(ctx, p))).await;
    let mut read = Vec::new();
    let mut first_error = None;
    for (product, index) in products.iter().zip(indexes) {
        match index {
            Ok(index) => read.push((product.to_string(), index)),
            Err(reason) => {
                let reason = format!("{product}: {reason}");
                fail(Source::Composer, &reason);
                first_error.get_or_insert(reason);
            }
        }
    }
    if let Some(reason) = first_error {
        return (Route::unknown(&reason), failures);
    }
    let mut binaries: Vec<BinaryRoute> = names
        .iter()
        .map(|binary| {
            // Looked up by the name as it came; only the shown copy is cleaned.
            let routes: Vec<_> = read
                .iter()
                .map(|(p, index)| (p, index.route(binary)))
                .collect();
            let products = routes
                .iter()
                .filter(|(_, route)| route.class != RouteClass::NotFound)
                .map(|(product, route)| {
                    let (groups, groups_omitted) = listed(&route.groups);
                    let (media, media_omitted) = listed(&route.media);
                    ProductAnswer {
                        product: (*product).clone(),
                        class: route.class,
                        groups,
                        groups_omitted,
                        media,
                        media_omitted,
                    }
                })
                .collect();
            BinaryRoute {
                class: strongest(routes.iter().map(|(_, route)| route)),
                binary: one_line(binary, Some(TEXT_LIMIT)),
                products,
            }
        })
        .collect();
    // Stable, so by name within a class: the binaries nothing composes are
    // the ones a cut must not hide.
    binaries.sort_by_key(|b| b.class);
    let mut binaries_omitted = BTreeMap::new();
    omit(&mut binaries, MAX_BINARIES, &mut binaries_omitted);
    (
        Route::Known {
            codestream,
            products_read: read.into_iter().map(|(product, _)| product).collect(),
            from,
            binaries,
            binaries_omitted,
        },
        failures,
    )
}

/// The binary names of the published document's `install.targets` and
/// `install.not_composed`.
async fn document_binaries(
    ctx: &RouteContext,
    rrid: &RequestReviewID,
) -> Result<BTreeSet<String>, String> {
    let v2 = TeregenV2::with_client(ctx.http.clone(), &ctx.config.teregen_api_v2);
    match tokio::time::timeout(ctx.budget, v2.fetch_document(&rrid.to_string(), None)).await {
        Ok(Ok(DocumentFetch::Fresh { document, .. })) => Ok(document
            .install
            .targets
            .iter()
            .flat_map(|t| t.binaries.keys().cloned())
            .chain(
                document
                    .install
                    .not_composed
                    .into_iter()
                    .flat_map(BTreeMap::into_keys),
            )
            .collect()),
        Ok(Ok(DocumentFetch::NotModified)) => {
            Err("TeReGen answered 304 to an unconditional read".to_owned())
        }
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err(format!("no answer within {:?}", ctx.budget)),
    }
}

/// `product`'s indexed files, from the cache or read and indexed now, once
/// per call.
async fn index_of(
    ctx: &RouteContext,
    product: &ComposerProduct,
) -> Result<Arc<ProductIndex>, String> {
    let key = format!("{} {product}", ctx.config.gitea_url);
    let read = ctx.reads.cell(key.clone());
    read.get_or_init(|| async {
        let cell = ctx.cache.cell(key);
        cell.get_or_try_init(|| async {
            match tokio::time::timeout(ctx.budget, fetch_index(ctx, product)).await {
                Ok(result) => result.map(Arc::new),
                Err(_) => Err(format!("no answer within {:?}", ctx.budget)),
            }
        })
        .await
        .cloned()
    })
    .await
    .clone()
}

async fn fetch_index(
    ctx: &RouteContext,
    product: &ComposerProduct,
) -> Result<ProductIndex, String> {
    // A 404 means absent only for the files a product may lack.
    let read = |path: &'static str, optional: bool| async move {
        let found = repo_file(
            ctx.http.clone(),
            &ctx.config.gitea_token,
            &ctx.config.gitea_url,
            &product.repo,
            &product.branch,
            path,
        )
        .await
        .map_err(|e| format!("{path}: {e}"))?;
        match found {
            Some(bytes) => String::from_utf8(bytes)
                .map(Some)
                .map_err(|_| format!("{path}: not UTF-8")),
            None if optional => Ok(None),
            None => Err(format!("{path}: not found")),
        }
    };
    let (groups, compose, packagehub, unsorted) = tokio::try_join!(
        read(GROUPS_PATH, false),
        read(COMPOSE_PATH, false),
        read(PACKAGEHUB_PATH, true),
        read(UNSORTED_PATH, true),
    )?;
    let (groups, compose) = (groups.unwrap_or_default(), compose.unwrap_or_default());
    // Indexing a product's full files is CPU-bound for a moment.
    tokio::task::spawn_blocking(move || {
        ProductIndex::parse(&ProductFiles {
            groups: &groups,
            compose: &compose,
            packagehub: packagehub.as_deref(),
            unsorted: unsorted.as_deref(),
        })
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("indexing failed: {e}"))?
}

/// `products/SLES#16.0` -> `SLES 16.0`.
fn label(product: &str) -> String {
    let (repo, branch) = product.split_once('#').unwrap_or((product, ""));
    let name = repo.rsplit('/').next().unwrap_or(repo);
    format!("{name} {branch}").trim_end().to_owned()
}

/// The text form of `route` for `review`'s update.
pub(crate) fn render(review: &UpdateReview, route: &Route) -> Vec<String> {
    let update = &review.update;
    // Only a route nothing was read for; names given with --binary are read.
    if let (Some(nothing), Route::Known { products_read, .. }) = (&review.nothing_to_install, route)
        && products_read.is_empty()
    {
        return vec![format!("route: {update}: {}", nothing.composed(false))];
    }
    let (codestream, products, from, binaries, omitted) = match route {
        Route::NotApplicable => return vec![format!("route: {update}: n/a")],
        Route::Unknown { reason } => return vec![format!("route: {update}: unknown: {reason}")],
        Route::Known {
            codestream,
            products_read,
            from,
            binaries,
            binaries_omitted,
        } => (codestream, products_read, from, binaries, binaries_omitted),
    };
    let read: Vec<String> = products.iter().map(|p| label(p)).collect();
    let head = format!(
        "route: {update} (codestream {codestream}: {}; binaries {from}):",
        read.join(", ")
    );
    if binaries.is_empty() && omitted.is_empty() {
        return vec![format!("{head} none named")];
    }
    let mut out = vec![head];
    for b in binaries {
        let detail = if b.class == RouteClass::NotFound {
            " (in no composer file read; binary names differ from source names: check the name)"
                .to_owned()
        } else {
            let parts: Vec<String> = b
                .products
                .iter()
                .map(|p| {
                    let mut part = format!("{} {}", label(&p.product), p.class);
                    if !p.media.is_empty() {
                        let media = and_more(&p.media, p.media_omitted);
                        part.push_str(&format!(" on {media}"));
                    }
                    if !p.groups.is_empty() {
                        let groups = and_more(&p.groups, p.groups_omitted);
                        part.push_str(&format!(" (group {groups})"));
                    }
                    part
                })
                .collect();
            format!(": {}", parts.join("; "))
        };
        out.push(format!("  {}: {}{detail}", b.binary, b.class));
    }
    if !omitted.is_empty() {
        let more: usize = omitted.values().sum();
        let by_class: Vec<String> = omitted.iter().map(|(c, n)| format!("{n} {c}")).collect();
        // Fewer than a route's own limit shown: the call's was spent.
        let hint = match from {
            _ if binaries.len() < MAX_BINARIES => format!(
                "a call shows at most {CALL_BINARIES} binaries: route this update in a call \
                 of its own"
            ),
            Binaries::Given => format!("pass at most {MAX_BINARIES} names a call"),
            Binaries::Document => "name them with --binary".to_owned(),
        };
        out.push(format!(
            "  and {more} more ({}): {hint}",
            by_class.join(", ")
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use mtui_types::composer::ProductFiles;
    use mtui_types::fixtures::composer::{SL_MICRO_6_2, SLES_16_0};
    use serde_json::{Value, json};
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::commands::ReviewState;
    use crate::commands::support::NothingToInstall;
    use crate::commands::testkit::teregen::document_json;
    use crate::commands::testkit::{Buffer, empty_session, matches};
    use crate::error::CommandResult;
    use crate::review::UpdateReview;
    use crate::session::Session;

    const SLFO: &str = "SUSE:SLFO:1.2:7";
    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
    const PR: &str = "/api/v1/repos/products/SLFO/pulls/7";
    const SL_MICRO: &str = "products/SL-Micro";

    fn ok(body: Value) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(body)
    }

    async fn get(server: &MockServer, at: &str, response: ResponseTemplate) {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(response)
            .mount(server)
            .await;
    }

    /// Pull request 7 on `base`, owed to the default group.
    async fn mount_pull(server: &MockServer, base: &str) {
        mount_pull_at(server, 7, base).await;
    }

    async fn mount_pull_at(server: &MockServer, number: u32, base: &str) {
        let pull = PR.replace("/7", &format!("/{number}"));
        get(
            server,
            &pull,
            ok(
                json!({"state": "open", "created_at": "2026-01-01T00:00:00+00:00",
                      "head": {"sha": HEAD}, "base": {"ref": base}}),
            ),
        )
        .await;
        for (page, body) in [("1", json!([])), ("2", json!([]))] {
            Mock::given(method("GET"))
                .and(path(format!("{pull}/reviews")))
                .and(query_param("page", page))
                .respond_with(ok(body))
                .mount(server)
                .await;
        }
        get(
            server,
            &format!("/api/v1/repos/products/SLFO/issues/{number}/comments"),
            ok(json!([])),
        )
        .await;
    }

    /// The template, and the published document generated from `commit`,
    /// naming `binaries`.
    async fn mount_document(server: &MockServer, commit: &str, binaries: &[&str]) {
        mount_status(server).await;
        get(
            server,
            &format!("/v2/reports/{SLFO}"),
            ResponseTemplate::new(200).set_body_string(document(server, commit, binaries)),
        )
        .await;
    }

    async fn mount_status(server: &MockServer) {
        get(
            server,
            &format!("/reports/{SLFO}/status"),
            ok(json!({"template": true, "minion_state": "finished"})),
        )
        .await;
    }

    fn document(server: &MockServer, commit: &str, binaries: &[&str]) -> String {
        let origin = format!(
            r#""origin": {{"api": "{}{PR}", "commit": "{commit}"}}"#,
            server.uri()
        );
        let named: Vec<String> = binaries
            .iter()
            .map(|b| format!(r#""{b}": "1-1.x86_64""#))
            .collect();
        document_json(SLFO, "slfo")
            .replace(r#""origin": {}"#, &origin)
            .replace(
                r#""binaries": {"a": "1-1.x86_64"}"#,
                &format!(r#""binaries": {{{}}}"#, named.join(", ")),
            )
    }

    fn raw(repo: &str, file: &str) -> wiremock::MockBuilder {
        Mock::given(method("GET")).and(path(format!("/api/v1/repos/{repo}/raw/{file}")))
    }

    async fn mount_file(server: &MockServer, repo: &str, branch: &str, file: &str, body: &str) {
        raw(repo, file)
            .and(query_param("ref", branch))
            .respond_with(ResponseTemplate::new(200).set_body_string(body.to_owned()))
            .expect(1)
            .mount(server)
            .await;
    }

    /// `files`' required files as `repo`, read any number of times: a read
    /// failing beside them may drop theirs unsent.
    async fn serve_required(server: &MockServer, repo: &str, files: &ProductFiles<'_>) {
        use mtui_types::composer::{COMPOSE_PATH, GROUPS_PATH};
        for (file, body) in [(GROUPS_PATH, files.groups), (COMPOSE_PATH, files.compose)] {
            raw(repo, file)
                .respond_with(ResponseTemplate::new(200).set_body_string(body.to_owned()))
                .mount(server)
                .await;
        }
    }

    /// `files` as `repo` at `branch`; a file it lacks answers 404.
    async fn mount_product(
        server: &MockServer,
        repo: &str,
        branch: &str,
        files: &ProductFiles<'_>,
    ) {
        use mtui_types::composer::{COMPOSE_PATH, GROUPS_PATH, PACKAGEHUB_PATH, UNSORTED_PATH};
        mount_file(server, repo, branch, GROUPS_PATH, files.groups).await;
        mount_file(server, repo, branch, COMPOSE_PATH, files.compose).await;
        for (file, body) in [
            (PACKAGEHUB_PATH, files.packagehub),
            (UNSORTED_PATH, files.unsorted),
        ] {
            if let Some(body) = body {
                mount_file(server, repo, branch, file, body).await;
            }
        }
    }

    async fn mount_products(server: &MockServer) {
        mount_product(server, "products/SLES", "16.0", &SLES_16_0).await;
        mount_product(server, "products/SL-Micro", "6.2", &SL_MICRO_6_2).await;
    }

    fn session_for(server: &MockServer) -> (Session, Buffer) {
        let (mut session, buf) = empty_session();
        session.config.teregen_api = server.uri();
        session.config.teregen_api_v2 = format!("{}/v2", server.uri());
        session.config.gitea_url = server.uri();
        session.config.gitea_token = "tok".to_owned();
        session.config.obs_api_url = "http://127.0.0.1:9".to_owned();
        (session, buf)
    }

    async fn run(session: &mut Session, argv: &[&str]) -> CommandResult {
        ReviewState
            .call_with_budget(
                session,
                &matches(&ReviewState, argv),
                Duration::from_secs(10),
            )
            .await
    }

    fn json_out(buf: &Buffer) -> Value {
        serde_json::from_str(&buf.contents()).expect("--json prints one JSON document")
    }

    fn pull_url(server: &MockServer) -> String {
        format!("{}/products/SLFO/pulls/7", server.uri())
    }

    const REFERENCE: [&str; 8] = [
        "openssl-3",
        "crmsh",
        "SAPHanaSR-angi",
        "rsyslog-devel",
        "python-falcon-doc",
        "tree-sitter-ruby",
        "PackageHub-release",
        "python-falcon",
    ];

    fn binary_args(names: &[&'static str]) -> Vec<&'static str> {
        names.iter().flat_map(|b| ["--binary", b]).collect()
    }

    /// A template-less pull request on slfo-1.2 with its binaries given: each
    /// reference binary routes over SLES 16.0 and SL-Micro 6.2 as captured.
    #[tokio::test]
    async fn given_binaries_route_by_both_products_of_the_codestream() {
        let server = MockServer::start().await;
        mount_pull(&server, "slfo-1.2").await;
        mount_products(&server).await;
        let url = pull_url(&server);
        let mut argv = vec![url.as_str()];
        argv.extend(binary_args(&REFERENCE));

        let (mut session, buf) = session_for(&server);
        run(&mut session, &argv).await.unwrap();
        let text = buf.contents();
        insta::assert_snapshot!(text.replace(&server.uri(), "<gitea>"));

        argv.push("--json");
        run(&mut session, &argv).await.unwrap();
        let out: Value = serde_json::from_str(&buf.contents()[text.len()..]).unwrap();
        assert_eq!(out["failed"], json!([]));
        insta::assert_snapshot!(serde_json::to_string_pretty(&out["rows"][0]["route"]).unwrap());
    }

    /// Without --binary the names are the current document's targets.
    #[tokio::test]
    async fn a_current_document_names_the_binaries() {
        let server = MockServer::start().await;
        mount_pull(&server, "slfo-1.2").await;
        mount_document(&server, HEAD, &["crmsh", "SAPHanaSR-angi"]).await;
        mount_products(&server).await;
        let (mut session, buf) = session_for(&server);
        run(&mut session, &[SLFO, "--route", "--json"])
            .await
            .unwrap();
        let route = &json_out(&buf)["rows"][0]["route"];
        assert_eq!(route["status"], "known");
        assert_eq!(route["from"], "document");
        assert_eq!(
            route["products_read"],
            json!(["products/SLES#16.0", "products/SL-Micro#6.2"])
        );
        let classes: Vec<(&str, &str)> = route["binaries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| (b["binary"].as_str().unwrap(), b["class"].as_str().unwrap()))
            .collect();
        assert_eq!(
            classes,
            [("SAPHanaSR-angi", "composed"), ("crmsh", "composed")]
        );
        assert_eq!(
            route["binaries"][1]["products"][0]["media"],
            json!(["SLES-16.0-Full", "SLES-HA-16.0", "SLES-SAP-16.0"])
        );
    }

    /// --binary names the binaries whatever the template: a current
    /// document's names are not routed beside or instead of them.
    #[tokio::test]
    async fn given_binaries_outrank_the_documents() {
        for (commit, template) in [(HEAD, "current"), ("feedface", "stale")] {
            let server = MockServer::start().await;
            mount_pull(&server, "slfo-1.2").await;
            mount_not_composed(&server, commit, &["crmsh"], &["python-falcon-doc"]).await;
            mount_products(&server).await;
            let (mut session, buf) = session_for(&server);
            run(&mut session, &[SLFO, "--binary", "openssl-3", "--json"])
                .await
                .unwrap();
            let out = json_out(&buf);
            assert_eq!(out["rows"][0]["template"]["status"], template, "{out}");
            let route = &out["rows"][0]["route"];
            assert_eq!(route["from"], "given", "{template}: {route}");
            let named: Vec<&str> = route["binaries"]
                .as_array()
                .unwrap()
                .iter()
                .map(|b| b["binary"].as_str().unwrap())
                .collect();
            assert_eq!(named, ["openssl-3"], "{template}");
        }
    }

    /// The template, and the published document generated from `commit`,
    /// naming `targets` and listing `not_composed` in `install.not_composed`.
    async fn mount_not_composed(
        server: &MockServer,
        commit: &str,
        targets: &[&str],
        not_composed: &[&str],
    ) {
        use crate::commands::testkit::teregen::with_not_composed;
        mount_status(server).await;
        get(
            server,
            &format!("/v2/reports/{SLFO}"),
            ResponseTemplate::new(200).set_body_string(with_not_composed(
                &document(server, commit, targets),
                not_composed,
            )),
        )
        .await;
    }

    /// The binaries the document lists as composed by no product are routed
    /// beside its targets', the weakest class first.
    #[tokio::test]
    async fn the_documents_not_composed_binaries_are_routed() {
        let server = MockServer::start().await;
        mount_pull(&server, "slfo-1.2").await;
        mount_not_composed(
            &server,
            HEAD,
            &["crmsh"],
            &["python-falcon-doc", "tree-sitter-ruby"],
        )
        .await;
        mount_products(&server).await;
        let (mut session, buf) = session_for(&server);
        run(&mut session, &[SLFO, "--route", "--json"])
            .await
            .unwrap();
        let route = &json_out(&buf)["rows"][0]["route"];
        assert_eq!(route["from"], "document");
        let classes: Vec<(&str, &str)> = route["binaries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| (b["binary"].as_str().unwrap(), b["class"].as_str().unwrap()))
            .collect();
        assert_eq!(
            classes,
            [
                ("tree-sitter-ruby", "unsorted"),
                ("python-falcon-doc", "listed_not_composed"),
                ("crmsh", "composed"),
            ]
        );
    }

    /// A binary no product composes is shown when composed ones fill the
    /// route, whatever its name.
    #[tokio::test]
    async fn a_not_composed_binary_survives_the_cut() {
        let composed: Vec<String> = (0..25).map(|n| format!("lib-{n:02}")).collect();
        let (mut groups, compose) = on_four_media(&composed);
        groups += "sles_extra: [zz-listed]\n";
        let server = MockServer::start().await;
        mount_pull(&server, "slfo-1.2").await;
        let targets: Vec<&str> = composed.iter().map(String::as_str).collect();
        mount_not_composed(&server, HEAD, &targets, &["zz-listed"]).await;
        mount_product(
            &server,
            "products/SLES",
            "16.0",
            &compose_only(&groups, &compose),
        )
        .await;
        let (mut session, buf) = session_for(&server);
        session
            .config
            .composer_products
            .insert("1.2".to_owned(), products(&["products/SLES#16.0"]));
        run(&mut session, &[SLFO, "--route", "--json"])
            .await
            .unwrap();
        let route = &json_out(&buf)["rows"][0]["route"];
        assert_eq!(route["binaries"][0]["binary"], "zz-listed", "{route}");
        assert_eq!(route["binaries_omitted"], json!({"composed": 6}));
    }

    /// A stale document's binaries may not be the head's: unknown, and no
    /// composer file is read.
    #[tokio::test]
    async fn a_stale_template_gives_no_names() {
        let server = MockServer::start().await;
        mount_pull(&server, "slfo-1.2").await;
        mount_document(&server, "feedface", &["crmsh"]).await;
        let (mut session, buf) = session_for(&server);
        run(&mut session, &[SLFO, "--route", "--json"])
            .await
            .unwrap();
        let out = json_out(&buf);
        assert_eq!(
            out["rows"][0]["route"],
            json!({"status": "unknown", "reason": "the template is stale, so no current \
                   document names the update's binaries: pass --binary"})
        );
        let raw = server.received_requests().await.unwrap();
        assert!(
            raw.iter().all(|r| !r.url.path().contains("/raw/")),
            "{raw:?}"
        );
    }

    /// A required file's 404 is a failure, never "absent"; SL-Micro's missing
    /// PackageHub file is absent and fails nothing.
    #[tokio::test]
    async fn a_missing_required_file_fails_the_call() {
        use mtui_types::composer::{COMPOSE_PATH, UNSORTED_PATH};
        let server = MockServer::start().await;
        mount_pull(&server, "slfo-1.2").await;
        mount_product(&server, "products/SLES", "16.0", &SLES_16_0).await;
        for (file, body) in [
            (COMPOSE_PATH, SL_MICRO_6_2.compose),
            (UNSORTED_PATH, SL_MICRO_6_2.unsorted.unwrap()),
        ] {
            raw(SL_MICRO, file)
                .respond_with(ResponseTemplate::new(200).set_body_string(body.to_owned()))
                .mount(&server)
                .await;
        }
        let url = pull_url(&server);
        let (mut session, buf) = session_for(&server);
        let err = run(&mut session, &[url.as_str(), "--binary", "crmsh", "--json"])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("lookup(s) failed"), "{err}");
        let out = json_out(&buf);
        let reason = "products/SL-Micro#6.2: 000package-groups/groups.yml: not found";
        assert_eq!(
            out["rows"][0]["route"],
            json!({"status": "unknown", "reason": reason})
        );
        assert_eq!(out["failed"][0]["source"], "composer");
        assert_eq!(out["failed"][0]["reason"], reason);
    }

    /// A product without `unsorted.yml` is read without it.
    #[tokio::test]
    async fn an_absent_unsorted_file_is_read_as_absent() {
        let server = MockServer::start().await;
        mount_pull(&server, "slfo-1.2").await;
        let sles = ProductFiles {
            unsorted: None,
            ..SLES_16_0
        };
        mount_product(&server, "products/SLES", "16.0", &sles).await;
        mount_product(&server, "products/SL-Micro", "6.2", &SL_MICRO_6_2).await;
        let url = pull_url(&server);
        let (mut session, buf) = session_for(&server);
        run(
            &mut session,
            &[url.as_str(), "--binary", "tree-sitter-ruby", "--json"],
        )
        .await
        .unwrap();
        let binary = &json_out(&buf)["rows"][0]["route"]["binaries"][0];
        assert_eq!(
            binary["products"],
            json!([{"product": "products/SL-Micro#6.2", "class": "unsorted"}])
        );
    }

    /// A failed read is not kept: the next call reads the files again.
    #[tokio::test]
    async fn a_failure_is_not_cached() {
        use mtui_types::composer::UNSORTED_PATH;
        let server = MockServer::start().await;
        mount_pull(&server, "slfo-1.2").await;
        mount_product(&server, "products/SLES", "16.0", &SLES_16_0).await;
        raw(SL_MICRO, UNSORTED_PATH)
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        serve_required(&server, SL_MICRO, &SL_MICRO_6_2).await;
        raw(SL_MICRO, UNSORTED_PATH)
            .respond_with(
                ResponseTemplate::new(200).set_body_string(SL_MICRO_6_2.unsorted.unwrap()),
            )
            .mount(&server)
            .await;
        let url = pull_url(&server);
        let (mut session, buf) = session_for(&server);
        let argv = [url.as_str(), "--binary", "crmsh", "--json"];
        run(&mut session, &argv).await.unwrap_err();
        let first = buf.contents();
        run(&mut session, &argv).await.unwrap();
        let out: Value = serde_json::from_str(&buf.contents()[first.len()..]).unwrap();
        assert_eq!(out["rows"][0]["route"]["status"], "known");
        server.verify().await;
    }

    /// An empty name is refused before any request.
    #[tokio::test]
    async fn an_empty_binary_name_is_refused() {
        let server = MockServer::start().await;
        let url = pull_url(&server);
        let (mut session, _buf) = session_for(&server);
        let err = run(&mut session, &[url.as_str(), "--binary", " "])
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "--binary takes a binary name, not an empty one"
        );
        assert_eq!(
            server.received_requests().await.unwrap_or_default().len(),
            0
        );
    }

    /// A value no RPM name can be is refused before any request; the
    /// punctuation RPM names do hold is not.
    #[tokio::test]
    async fn a_binary_name_with_whitespace_or_a_control_character_is_refused() {
        let server = MockServer::start().await;
        mount_pull(&server, "slfo-1.0").await;
        let url = pull_url(&server);
        let (mut session, _buf) = session_for(&server);
        for name in [
            "crmsh\n",
            "crmsh openssl-3",
            "crm\tsh",
            "crmsh\u{1b}",
            "crmsh\u{200b}",
            "crm\u{202e}sh",
        ] {
            let err = run(&mut session, &[url.as_str(), "--binary", name])
                .await
                .unwrap_err();
            assert_eq!(
                err.to_string(),
                "--binary takes one binary name, without whitespace, control or invisible characters",
                "{name:?}"
            );
        }
        assert_eq!(
            server.received_requests().await.unwrap_or_default().len(),
            0
        );
        let rpm = "libstdc++6-devel_gcc.13~rc1";
        run(&mut session, &[url.as_str(), "--binary", rpm])
            .await
            .unwrap();
    }

    fn products(specs: &[&str]) -> Vec<mtui_config::ComposerProduct> {
        specs
            .iter()
            .map(|p| mtui_config::ComposerProduct::parse(p).unwrap())
            .collect()
    }

    fn compose_only<'a>(groups: &'a str, compose: &'a str) -> ProductFiles<'a> {
        ProductFiles {
            groups,
            compose,
            packagehub: None,
            unsorted: None,
        }
    }

    /// A group, a medium and a document's binary name are printed as one
    /// clean line each, and the binary is still looked up as it came.
    #[tokio::test]
    async fn names_from_the_server_and_the_document_are_cleaned() {
        // An OSC 52 clipboard write, U+009B, U+202E, U+2028 and a forged route
        // line, as YAML and as JSON escapes.
        let yaml = r"\e]52;c;x\a\u009B\u202E\u2028\nroute: forged";
        let json_escaped = r"\u001b]52;c;x\u0007\u009b\u202e\u2028\nroute: forged";
        let groups = format!("OUTPUT: []\n\"g{yaml}\": [plain]\n");
        let compose = format!(
            "flavors:\n  f:\n    architectures: [x86_64]\n    \
             product_directory_name: \"M{yaml}\"\npackagesets:\n- name: main\n  \
             packages: [plain, \"b{yaml}\"]\n"
        );
        let server = MockServer::start().await;
        mount_pull(&server, "slfo-1.2").await;
        mount_document(&server, HEAD, &["plain", &format!("b{json_escaped}")]).await;
        mount_product(
            &server,
            "products/SLES",
            "16.0",
            &compose_only(&groups, &compose),
        )
        .await;
        let (mut session, buf) = session_for(&server);
        session
            .config
            .composer_products
            .insert("1.2".to_owned(), products(&["products/SLES#16.0"]));

        run(&mut session, &[SLFO, "--route"]).await.unwrap();
        let text = buf.contents();
        let routed: Vec<&str> = text
            .lines()
            .filter(|l| l.starts_with("route:") || l.contains("forged"))
            .collect();
        assert_eq!(
            routed,
            [
                "route: SUSE:SLFO:1.2:7 (codestream 1.2: SLES 16.0; binaries from the published \
                 document):",
                "  b  route: forged: composed: SLES 16.0 composed on M  route: forged",
                "  plain: composed: SLES 16.0 composed on M  route: forged (group g  route: forged)",
            ],
            "{text}"
        );
        let unsafe_chars = ['\u{1b}', '\u{7}', '\u{9b}', '\u{202e}', '\u{2028}'];
        assert!(!text.contains(unsafe_chars), "{text:?}");

        run(&mut session, &[SLFO, "--route", "--json"])
            .await
            .unwrap();
        let raw = &buf.contents()[text.len()..];
        assert!(!raw.contains(unsafe_chars), "{raw:?}");
        for escaped in ["\\u001b", "\\u0007", "\\nroute"] {
            assert!(!raw.contains(escaped), "{escaped}: {raw}");
        }
        let medium = json!(["M  route: forged"]);
        assert_eq!(
            serde_json::from_str::<Value>(raw).unwrap()["rows"][0]["route"]["binaries"],
            json!([
                {"binary": "b  route: forged", "class": "composed", "products": [
                    {"product": "products/SLES#16.0", "class": "composed", "media": medium}]},
                {"binary": "plain", "class": "composed", "products": [
                    {"product": "products/SLES#16.0", "class": "composed",
                     "groups": ["g  route: forged"], "media": medium}]},
            ])
        );

        // A package set's name reaches the failure and the route's reason.
        let broken =
            format!("architectures: [x86_64]\npackagesets:\n- name: main\n  add: [\"s{yaml}\"]\n");
        serve_required(&server, SL_MICRO, &compose_only("{}", &broken)).await;
        session
            .config
            .composer_products
            .insert("1.2".to_owned(), products(&["products/SL-Micro#6.2"]));
        let reason = "products/SL-Micro#6.2: 000productcompose/default.productcompose: package \
                      set s  route: forged does not exist";
        let done = buf.contents().len();
        run(&mut session, &[SLFO, "--route"]).await.unwrap_err();
        let text = buf.contents()[done..].to_owned();
        let named: Vec<&str> = text.lines().filter(|l| l.contains("forged")).collect();
        assert_eq!(
            named,
            [
                format!("route: {SLFO}: unknown: {reason}"),
                format!("  {SLFO}: composer: {reason}"),
            ],
            "{text}"
        );
        assert!(!text.contains(unsafe_chars), "{text:?}");

        let done = buf.contents().len();
        run(&mut session, &[SLFO, "--route", "--json"])
            .await
            .unwrap_err();
        let raw = &buf.contents()[done..];
        assert!(!raw.contains(unsafe_chars), "{raw:?}");
        for escaped in ["\\u001b", "\\u0007", "\\nroute"] {
            assert!(!raw.contains(escaped), "{escaped}: {raw}");
        }
        let out: Value = serde_json::from_str(raw).unwrap();
        assert_eq!(
            out["rows"][0]["route"],
            json!({"status": "unknown", "reason": reason})
        );
        assert_eq!(
            out["failed"],
            json!([{"update": SLFO, "source": "composer", "reason": reason}])
        );
    }

    /// A name past the limit is looked up whole and shown cut and marked, as
    /// is a failure's and an unknown route's reason.
    #[tokio::test]
    async fn a_long_name_is_cut_at_the_limit() {
        use mtui_types::sanitize::TRUNCATION_MARK;
        let cut = |text: &str| {
            let kept: String = text.chars().take(super::TEXT_LIMIT).collect();
            format!("{kept}{TRUNCATION_MARK}")
        };
        let [g, m, b, s] = ["g", "M", "b", "s"].map(|c| c.repeat(400));
        let groups = format!("OUTPUT: []\n{g}: [{b}]\n");
        let compose = format!(
            "flavors:\n  f:\n    architectures: [x86_64]\n    \
             product_directory_name: {m}\npackagesets:\n- name: main\n  packages: [{b}]\n"
        );
        let server = MockServer::start().await;
        mount_pull(&server, "slfo-1.2").await;
        mount_document(&server, HEAD, &[&b]).await;
        mount_product(
            &server,
            "products/SLES",
            "16.0",
            &compose_only(&groups, &compose),
        )
        .await;
        let (mut session, buf) = session_for(&server);
        session
            .config
            .composer_products
            .insert("1.2".to_owned(), products(&["products/SLES#16.0"]));

        run(&mut session, &[SLFO, "--route", "--json"])
            .await
            .unwrap();
        assert_eq!(
            json_out(&buf)["rows"][0]["route"]["binaries"],
            json!([{"binary": cut(&b), "class": "composed", "products": [
                {"product": "products/SLES#16.0", "class": "composed",
                 "groups": [cut(&g)], "media": [cut(&m)]}]}])
        );
        let done = buf.contents().len();
        run(&mut session, &[SLFO, "--route"]).await.unwrap();
        let text = buf.contents()[done..].to_owned();
        let routed = format!(
            "  {}: composed: SLES 16.0 composed on {} (group {})",
            cut(&b),
            cut(&m),
            cut(&g)
        );
        assert!(text.lines().any(|l| l == routed), "{text}");

        let broken = format!("architectures: [x86_64]\npackagesets:\n- name: main\n  add: [{s}]\n");
        serve_required(&server, SL_MICRO, &compose_only("{}", &broken)).await;
        session
            .config
            .composer_products
            .insert("1.2".to_owned(), products(&["products/SL-Micro#6.2"]));
        let reason = cut(&format!(
            "products/SL-Micro#6.2: 000productcompose/default.productcompose: package set {s} \
             does not exist"
        ));
        let done = buf.contents().len();
        run(&mut session, &[SLFO, "--route", "--json"])
            .await
            .unwrap_err();
        let out: Value = serde_json::from_str(&buf.contents()[done..]).unwrap();
        assert_eq!(
            out["rows"][0]["route"],
            json!({"status": "unknown", "reason": reason})
        );
        assert_eq!(
            out["failed"],
            json!([{"update": SLFO, "source": "composer", "reason": reason}])
        );
        let done = buf.contents().len();
        run(&mut session, &[SLFO, "--route"]).await.unwrap_err();
        let text = buf.contents()[done..].to_owned();
        let named: Vec<&str> = text.lines().filter(|l| l.contains("package set")).collect();
        assert_eq!(
            named,
            [
                format!("route: {SLFO}: unknown: {reason}"),
                format!("  {SLFO}: composer: {reason}"),
            ],
            "{text}"
        );
    }

    /// Past ten, the groups and the media of an answer are counted, not
    /// listed.
    #[tokio::test]
    async fn a_long_list_of_groups_or_media_is_cut_and_counted() {
        let mut groups = String::from("OUTPUT: []\n");
        let mut compose = String::from("flavors:\n");
        for n in 1..=12 {
            groups += &format!("g{n:02}: [plain]\n");
            compose += &format!(
                "  f{n:02}: {{architectures: [x86_64], product_directory_name: M{n:02}}}\n"
            );
        }
        compose += "packagesets:\n- {name: main, packages: [plain]}\n";
        let server = MockServer::start().await;
        mount_pull(&server, "slfo-1.2").await;
        mount_product(
            &server,
            "products/SLES",
            "16.0",
            &compose_only(&groups, &compose),
        )
        .await;
        let (mut session, buf) = session_for(&server);
        session
            .config
            .composer_products
            .insert("1.2".to_owned(), products(&["products/SLES#16.0"]));
        let url = pull_url(&server);
        run(&mut session, &[url.as_str(), "--binary", "plain"])
            .await
            .unwrap();
        let text = buf.contents();
        assert!(
            text.contains(
                "  plain: composed: SLES 16.0 composed on M01, M02, M03, M04, M05, M06, M07, \
                 M08, M09, M10, and 2 more (group g01, g02, g03, g04, g05, g06, g07, g08, g09, \
                 g10, and 2 more)\n"
            ),
            "{text}"
        );
        run(&mut session, &[url.as_str(), "--binary", "plain", "--json"])
            .await
            .unwrap();
        let out: Value = serde_json::from_str(&buf.contents()[text.len()..]).unwrap();
        let answer = &out["rows"][0]["route"]["binaries"][0]["products"][0];
        for list in ["groups", "media"] {
            assert_eq!(answer[list].as_array().unwrap().len(), 10, "{answer}");
            assert_eq!(answer[format!("{list}_omitted")], 2, "{answer}");
        }
    }

    /// `groups.yml` and `default.productcompose` composing every one of
    /// `names` on four media.
    fn on_four_media(names: &[String]) -> (String, String) {
        let listed = names.join(", ");
        let groups = format!("OUTPUT: []\nsles_common: [{listed}]\n");
        let mut compose = String::from("flavors:\n");
        for (n, medium) in [
            "SLE-BCI-16.0",
            "SLES-16.0",
            "SLES-16.0-Full",
            "SLES-SAP-16.0",
        ]
        .iter()
        .enumerate()
        {
            compose +=
                &format!("  f{n}: {{architectures: [x86_64], product_directory_name: {medium}}}\n");
        }
        compose += &format!("packagesets:\n- {{name: main, packages: [{listed}]}}\n");
        (groups, compose)
    }

    /// A document naming 500 binaries, each on four media of both products:
    /// the reply names [`super::MAX_BINARIES`], counts the rest and stays a
    /// JSON document under the MCP output cap.
    #[tokio::test]
    async fn a_route_shows_a_bounded_number_of_binaries() {
        let names: Vec<String> = (0..500).map(|n| format!("bin-{n:03}")).collect();
        let (groups, compose) = on_four_media(&names);
        let files = compose_only(&groups, &compose);
        let server = MockServer::start().await;
        mount_pull(&server, "slfo-1.2").await;
        let named: Vec<&str> = names.iter().map(String::as_str).collect();
        mount_document(&server, HEAD, &named).await;
        mount_product(&server, "products/SLES", "16.0", &files).await;
        mount_product(&server, "products/SL-Micro", "6.2", &files).await;
        let (mut session, buf) = session_for(&server);
        let omitted = names.len() - super::MAX_BINARIES;

        run(&mut session, &[SLFO, "--route", "--json"])
            .await
            .unwrap();
        let reply = buf.contents();
        assert!(
            reply.len() < session.config.mcp_max_output_bytes,
            "{} bytes",
            reply.len()
        );
        let route = &serde_json::from_str::<Value>(&reply).unwrap()["rows"][0]["route"];
        let shown = route["binaries"].as_array().unwrap();
        assert_eq!(shown.len(), super::MAX_BINARIES);
        assert_eq!(shown[0]["binary"], "bin-000");
        assert_eq!(route["binaries_omitted"], json!({"composed": omitted}));

        run(&mut session, &[SLFO, "--route"]).await.unwrap();
        let text = &buf.contents()[reply.len()..];
        let routed: Vec<&str> = text
            .lines()
            .skip_while(|l| !l.starts_with("route:"))
            .collect();
        assert_eq!(routed.len(), 1 + super::MAX_BINARIES + 1, "{text}");
        assert_eq!(
            routed.last().unwrap(),
            &format!("  and {omitted} more ({omitted} composed): name them with --binary")
        );
    }

    /// Of 60 binaries the ones no composer file composes are shown first, though
    /// they sort last by name, and the rest are counted by class.
    #[tokio::test]
    async fn the_binaries_nothing_composes_are_shown_first() {
        let composed: Vec<String> = (0..38).map(|n| format!("lib-{n:02}")).collect();
        let only_listed: Vec<String> = (0..11).map(|n| format!("zz-listed-{n:02}")).collect();
        let missing: Vec<String> = (0..11).map(|n| format!("zz-missing-{n:02}")).collect();
        let (mut groups, compose) = on_four_media(&composed);
        groups += &format!("sles_extra: [{}]\n", only_listed.join(", "));
        let server = MockServer::start().await;
        mount_pull(&server, "slfo-1.2").await;
        let named: Vec<&str> = [&composed, &only_listed, &missing]
            .into_iter()
            .flatten()
            .map(String::as_str)
            .collect();
        mount_document(&server, HEAD, &named).await;
        mount_product(
            &server,
            "products/SLES",
            "16.0",
            &compose_only(&groups, &compose),
        )
        .await;
        let (mut session, buf) = session_for(&server);
        session
            .config
            .composer_products
            .insert("1.2".to_owned(), products(&["products/SLES#16.0"]));

        run(&mut session, &[SLFO, "--route", "--json"])
            .await
            .unwrap();
        let reply = buf.contents();
        let route = &serde_json::from_str::<Value>(&reply).unwrap()["rows"][0]["route"];
        let shown: Vec<&str> = route["binaries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["binary"].as_str().unwrap())
            .collect();
        let expected: Vec<&str> = missing
            .iter()
            .chain(&only_listed[..9])
            .map(String::as_str)
            .collect();
        assert_eq!(shown, expected);
        assert_eq!(
            route["binaries_omitted"],
            json!({"listed_not_composed": 2, "composed": 38})
        );

        run(&mut session, &[SLFO, "--route"]).await.unwrap();
        let text = &buf.contents()[reply.len()..];
        assert_eq!(
            text.lines().last().unwrap(),
            "  and 40 more (2 listed, not composed, 38 composed): name them with --binary"
        );
    }

    /// Exactly [`super::MAX_BINARIES`] names are all shown; one more is
    /// counted, and names that were given are not asked for again.
    #[tokio::test]
    async fn one_binary_past_the_bound_is_counted() {
        let names: Vec<String> = (0..=super::MAX_BINARIES)
            .map(|n| format!("given-{n:02}"))
            .collect();
        let server = MockServer::start().await;
        mount_pull(&server, "slfo-1.2").await;
        mount_products(&server).await;
        let url = pull_url(&server);
        let (mut session, buf) = session_for(&server);
        let mut done = 0;
        for (given, omitted, last) in [
            (
                super::MAX_BINARIES,
                Value::Null,
                "  given-19: not found (in no composer file read; binary names differ from \
                 source names: check the name)",
            ),
            (
                super::MAX_BINARIES + 1,
                json!({"not_found": 1}),
                "  and 1 more (1 not found): pass at most 20 names a call",
            ),
        ] {
            let mut argv = vec![url.as_str(), "--json"];
            argv.extend(names[..given].iter().flat_map(|n| ["--binary", n.as_str()]));
            run(&mut session, &argv).await.unwrap();
            let out: Value = serde_json::from_str(&buf.contents()[done..]).unwrap();
            done = buf.contents().len();
            let route = &out["rows"][0]["route"];
            assert_eq!(
                route["binaries"].as_array().unwrap().len(),
                super::MAX_BINARIES
            );
            assert_eq!(route["binaries_omitted"], omitted, "{given}");

            argv.remove(1);
            run(&mut session, &argv).await.unwrap();
            assert_eq!(buf.contents()[done..].lines().last().unwrap(), last);
            done = buf.contents().len();
        }
    }

    /// A route that meets the call's bound half way shows what still fits,
    /// counts the rest, and says to route it alone.
    #[test]
    fn a_route_past_the_call_bound_keeps_what_still_fits() {
        let mut routes: Vec<super::Route> = (0..3)
            .map(|_| super::Route::Known {
                codestream: "1.2".to_owned(),
                products_read: Vec::new(),
                from: super::Binaries::Document,
                binaries: (0..15)
                    .map(|n| super::BinaryRoute {
                        binary: format!("rsyslog-module-{n:02}"),
                        class: super::RouteClass::Composed,
                        products: Vec::new(),
                    })
                    .collect(),
                binaries_omitted: super::BTreeMap::new(),
            })
            .collect();
        assert_eq!(super::within_call_budget(&mut routes), 1);
        let shown: Vec<(usize, usize)> = routes
            .iter()
            .map(|route| match route {
                super::Route::Known {
                    binaries,
                    binaries_omitted,
                    ..
                } => (binaries.len(), binaries_omitted.values().sum()),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(shown, [(15, 0), (15, 0), (10, 5)]);
        assert_eq!(
            super::render(&UpdateReview::new(SLFO.to_owned()), &routes[2])
                .last()
                .unwrap(),
            "  and 5 more (5 composed): a call shows at most 40 binaries: route this update in \
             a call of its own"
        );
    }

    /// 30 updates of 20 binaries, each on four media of both products: the
    /// call shows [`super::CALL_BINARIES`] of them in the order the updates
    /// were named, counts the rest by class and says so, and the reply stays
    /// a JSON document under the MCP output cap.
    #[tokio::test]
    async fn a_call_over_many_updates_shows_a_bounded_number_of_binaries() {
        let names: Vec<String> = (0..super::MAX_BINARIES)
            .map(|n| format!("rsyslog-module-{n:02}"))
            .collect();
        let (groups, compose) = on_four_media(&names);
        let files = compose_only(&groups, &compose);
        let server = MockServer::start().await;
        let urls: Vec<String> = (1..=30)
            .map(|n| pull_url(&server).replace("/7", &format!("/{n}")))
            .collect();
        for number in 1..=30 {
            mount_pull_at(&server, number, "slfo-1.2").await;
        }
        mount_product(&server, "products/SLES", "16.0", &files).await;
        mount_product(&server, "products/SL-Micro", "6.2", &files).await;
        let mut argv: Vec<&str> = urls.iter().map(String::as_str).collect();
        argv.extend(names.iter().flat_map(|n| ["--binary", n.as_str()]));
        let (mut session, buf) = session_for(&server);

        argv.push("--json");
        run(&mut session, &argv).await.unwrap();
        let reply = buf.contents();
        assert!(
            reply.len() < session.config.mcp_max_output_bytes,
            "{} bytes",
            reply.len()
        );
        let out: Value = serde_json::from_str(&reply).unwrap();
        let shown: Vec<usize> = out["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["route"]["binaries"].as_array().unwrap().len())
            .collect();
        let full = super::CALL_BINARIES / super::MAX_BINARIES;
        let mut expected = vec![0; 30];
        expected[..full].fill(super::MAX_BINARIES);
        assert_eq!(shown, expected);
        assert_eq!(out["rows"][full - 1]["route"].get("binaries_omitted"), None);
        assert_eq!(
            out["rows"][29]["route"]["binaries_omitted"],
            json!({"composed": super::MAX_BINARIES})
        );
        let note = "a call routes at most 40 binaries, so 28 route(s) count binaries they do \
                    not show: route such an update in a call of its own";
        assert_eq!(out["notes"], json!([note]));

        argv.pop();
        run(&mut session, &argv).await.unwrap();
        let text = &buf.contents()[reply.len()..];
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[lines.len() - 2],
            "  and 20 more (20 composed): a call shows at most 40 binaries: route this update \
             in a call of its own"
        );
        assert_eq!(lines[lines.len() - 1], format!("note: {note}"));
    }

    /// A document naming no binary says so.
    #[tokio::test]
    async fn a_document_naming_no_binary_says_so() {
        let server = MockServer::start().await;
        mount_pull(&server, "slfo-1.2").await;
        mount_document(&server, HEAD, &[]).await;
        mount_products(&server).await;
        let (mut session, buf) = session_for(&server);
        run(&mut session, &[SLFO, "--route"]).await.unwrap();
        assert!(
            buf.contents().contains(&format!(
                "route: {SLFO} (codestream 1.2: SLES 16.0, SL-Micro 6.2; binaries from the \
                 published document): none named\n"
            )),
            "{}",
            buf.contents()
        );
    }

    const NOTHING: &str = "none (minimal report with nothing to install: no product composes \
                           this update)";

    /// A change to a report document's JSON.
    type Edit = fn(&str) -> String;

    /// Update 7 with `edit` applied to a minimal document at the head, and
    /// the composer files, readable but not required to be read.
    async fn mount_minimal(server: &MockServer, edit: Edit) {
        use crate::commands::testkit::teregen::minimal_document_json;
        mount_pull(server, "slfo-1.2").await;
        mount_status(server).await;
        let api = format!("{}{PR}", server.uri());
        get(
            server,
            &format!("/v2/reports/{SLFO}"),
            ResponseTemplate::new(200)
                .set_body_string(edit(&minimal_document_json(SLFO, &api, HEAD))),
        )
        .await;
        serve_required(server, "products/SLES", &SLES_16_0).await;
        serve_required(server, SL_MICRO, &SL_MICRO_6_2).await;
    }

    /// The paths requested, sorted.
    async fn requested(server: &MockServer) -> Vec<String> {
        let mut paths: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.url.path().to_owned())
            .collect();
        paths.sort();
        paths
    }

    fn route_lines(text: &str) -> Vec<&str> {
        text.lines().filter(|l| l.starts_with("route: ")).collect()
    }

    /// The route of a minimal report listing no binary as not composed, or
    /// not saying, costs no request over the plain row.
    #[tokio::test]
    async fn a_minimal_reports_route_sends_no_request() {
        let none_listed: Edit =
            |doc| crate::commands::testkit::teregen::with_not_composed(doc, &[]);
        for edit in [str::to_owned as Edit, none_listed] {
            let mut paths = Vec::new();
            for asked in [&[SLFO][..], &[SLFO, "--route"]] {
                let server = MockServer::start().await;
                mount_minimal(&server, edit).await;
                let (mut session, _buf) = session_for(&server);
                run(&mut session, asked).await.unwrap();
                paths.push(requested(&server).await);
            }
            assert_eq!(paths[1], paths[0]);
        }
    }

    /// A minimal report's not composed binaries are routed, by the composer
    /// files.
    #[tokio::test]
    async fn a_minimal_reports_not_composed_binaries_are_routed() {
        let server = MockServer::start().await;
        mount_minimal(&server, |doc| {
            crate::commands::testkit::teregen::with_not_composed(doc, &["python-falcon-doc"])
        })
        .await;
        let (mut session, buf) = session_for(&server);
        run(&mut session, &[SLFO, "--route"]).await.unwrap();
        let text = buf.contents();
        assert!(
            text.contains(&format!(
                "route: {SLFO} (codestream 1.2: SLES 16.0, SL-Micro 6.2; binaries from the \
                 published document):\n  python-falcon-doc: listed, not composed: SLES 16.0 \
                 listed, not composed (group sles_common)\n"
            )),
            "{text}"
        );
    }

    /// The line gives the row's reason without the repositories searched,
    /// which the `composed:` line names.
    #[tokio::test]
    async fn a_minimal_reports_route_line_gives_the_reason() {
        use crate::commands::testkit::teregen::{hostile_no_targets, hostile_no_targets_cleaned};
        let (hostile, _) = hostile_no_targets_cleaned();
        let hostile = NOTHING.replace(
            "no product composes this update",
            &format!("TeReGen gave the reason \"{hostile}\""),
        );
        let none_searched: Edit = |doc| {
            let mut doc: Value = serde_json::from_str(doc).unwrap();
            doc["install"]["no_targets"]["searched"] = json!([]);
            doc.to_string()
        };
        let edits: [(Edit, &str); 3] = [
            (str::to_owned, NOTHING),
            (hostile_no_targets, &hostile),
            (none_searched, NOTHING),
        ];
        for (edit, expected) in edits {
            let server = MockServer::start().await;
            mount_minimal(&server, edit).await;
            let (mut session, buf) = session_for(&server);
            run(&mut session, &[SLFO, "--route"]).await.unwrap();
            let text = buf.contents();
            assert_eq!(
                route_lines(&text),
                [format!("route: {SLFO}: {expected}")],
                "{text:?}"
            );
        }
    }

    /// The JSON keeps the keys of a route that names no binary.
    #[tokio::test]
    async fn a_minimal_reports_json_route_keeps_its_keys() {
        let server = MockServer::start().await;
        mount_minimal(&server, str::to_owned).await;
        let (mut session, buf) = session_for(&server);
        run(&mut session, &[SLFO, "--route", "--json"])
            .await
            .unwrap();
        assert_eq!(
            json_out(&buf)["rows"][0]["route"],
            json!({"status": "known", "codestream": "1.2", "products_read": [],
                   "from": "document", "binaries": []})
        );
    }

    /// A minimal document whose template is being generated, is missing or
    /// has an unreadable status may not be what the update has now.
    #[tokio::test]
    async fn a_minimal_report_without_a_current_template_has_an_unknown_route() {
        for (status, shown) in [
            (
                ok(json!({"template": true, "minion_state": "active"})),
                "generating",
            ),
            (ok(json!({"template": false})), "missing"),
            (ResponseTemplate::new(500), "?"),
        ] {
            let server = MockServer::start().await;
            get(&server, &format!("/reports/{SLFO}/status"), status).await;
            mount_minimal(&server, str::to_owned).await;
            let (mut session, buf) = session_for(&server);
            let result = run(&mut session, &[SLFO, "--route"]).await;
            assert_eq!(result.is_err(), shown == "?", "{shown}: {result:?}");
            let text = buf.contents();
            assert_eq!(
                route_lines(&text),
                [format!(
                    "route: {SLFO}: unknown: the template is {shown}, so no current document \
                     names the update's binaries: pass --binary"
                )],
                "{text}"
            );
        }
    }

    /// Asked directly: the command reads no `nothing_to_install` from a stale
    /// document, so it cannot show that the template decides for that one.
    #[tokio::test]
    async fn only_a_current_template_takes_the_route_of_a_minimal_report() {
        use super::{CallReads, Route, RouteContext, route_of};
        use crate::commands::testkit::teregen::minimal_document_json;
        use crate::review::{Target, Template};
        let server = MockServer::start().await;
        let (session, _buf) = session_for(&server);
        let ctx = RouteContext {
            config: session.config.clone(),
            http: session.http_client().unwrap(),
            cache: session.composer_cache(),
            reads: CallReads::default(),
            budget: Duration::from_secs(5),
        };
        let doc = serde_json::from_str(&minimal_document_json(SLFO, "", HEAD)).unwrap();
        let target = Target::Rrid(SLFO.parse().unwrap());
        for (template, skipped) in [
            (Template::Current, true),
            (Template::Stale, false),
            (Template::Generating, false),
            (
                Template::Missing {
                    error: None,
                    code: None,
                    no_qa_rpms: None,
                },
                false,
            ),
            (Template::Unknown, false),
            (Template::NotApplicable, false),
        ] {
            let mut review = UpdateReview::new(SLFO.to_owned());
            review.nothing_to_install = NothingToInstall::beside(&doc);
            assert!(review.nothing_to_install.is_some());
            review.template = template;
            let (route, _) = route_of(&ctx, &review, &target, &[]).await;
            let known = matches!(route, Route::Known { .. });
            assert_eq!(known, skipped, "{}", review.template);
        }
        assert_eq!(requested(&server).await, Vec::<String>::new());
    }

    /// Names given with --binary are routed for a minimal report too.
    #[tokio::test]
    async fn a_minimal_report_routes_the_names_given() {
        let edit: Edit = |doc| doc.replace("download.suse.de", "download.example.com");
        let mut shown = Vec::new();
        for json in [&[][..], &["--json"]] {
            let server = MockServer::start().await;
            mount_minimal(&server, edit).await;
            let (mut session, buf) = session_for(&server);
            run(
                &mut session,
                &[&[SLFO, "--binary", "crmsh", "--binary", "nope"], json].concat(),
            )
            .await
            .unwrap();
            shown.push(buf.contents().replace(&server.uri(), "<server>"));
            shown.push(requested(&server).await.join("\n"));
        }
        insta::assert_snapshot!("a_minimal_report_with_names_given", shown.join("\n"));
    }

    /// A codestream without composer data is n/a in the text and the JSON.
    #[tokio::test]
    async fn a_minimal_report_of_an_unmapped_codestream_is_not_applicable() {
        let server = MockServer::start().await;
        mount_minimal(&server, str::to_owned).await;
        let (mut session, buf) = session_for(&server);
        session.config.composer_products.remove("1.2");
        run(&mut session, &[SLFO, "--route"]).await.unwrap();
        let text = buf.contents();
        assert_eq!(
            route_lines(&text),
            [format!("route: {SLFO}: n/a")],
            "{text}"
        );
        run(&mut session, &[SLFO, "--route", "--json"])
            .await
            .unwrap();
        let out: Value = serde_json::from_str(&buf.contents()[text.len()..]).unwrap();
        assert_eq!(out["rows"][0]["route"], json!({"status": "not_applicable"}));
    }

    /// A full report, `install.no_targets` beside its targets included, is
    /// routed with these requests and this text.
    #[tokio::test]
    async fn a_full_reports_route_reads_the_composer_files() {
        use crate::commands::testkit::teregen::no_targets_beside_targets;
        let edits: [Edit; 2] = [str::to_owned, no_targets_beside_targets];
        for edit in edits {
            let server = MockServer::start().await;
            mount_pull(&server, "slfo-1.2").await;
            mount_status(&server).await;
            get(
                &server,
                &format!("/v2/reports/{SLFO}"),
                ResponseTemplate::new(200).set_body_string(edit(&document(
                    &server,
                    HEAD,
                    &["crmsh"],
                ))),
            )
            .await;
            mount_products(&server).await;
            let (mut session, buf) = session_for(&server);
            run(&mut session, &[SLFO, "--route"]).await.unwrap();
            let text = buf.contents();
            insta::assert_snapshot!(
                "a_full_reports_route",
                format!(
                    "{}\n{}",
                    &text[text.find("route: ").unwrap()..],
                    requested(&server).await.join("\n")
                )
            );
        }
    }

    /// The current document named the pull request, then cannot be read for
    /// its binaries: a `document` failure and a failing call, never "none
    /// named".
    #[tokio::test]
    async fn a_failing_document_read_fails_the_call() {
        let server = MockServer::start().await;
        mount_pull(&server, "slfo-1.2").await;
        mount_status(&server).await;
        let v2 = format!("/v2/reports/{SLFO}");
        Mock::given(method("GET"))
            .and(path(v2.as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_string(document(
                &server,
                HEAD,
                &["crmsh"],
            )))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        get(&server, &v2, ResponseTemplate::new(500)).await;
        serve_required(&server, "products/SLES", &SLES_16_0).await;
        serve_required(&server, SL_MICRO, &SL_MICRO_6_2).await;
        let (mut session, buf) = session_for(&server);
        let err = run(&mut session, &[SLFO, "--route", "--json"])
            .await
            .unwrap_err();
        assert!(err.to_string().starts_with("1 lookup(s) failed"), "{err}");
        let out = json_out(&buf);
        assert_eq!(out["rows"][0]["template"]["status"], "current", "{out}");
        assert_eq!(out["failed"].as_array().unwrap().len(), 1, "{out}");
        assert_eq!(out["failed"][0]["source"], "document");
        assert_eq!(
            out["rows"][0]["route"],
            json!({"status": "unknown", "reason": out["failed"][0]["reason"]})
        );
    }

    /// A composer file that is not text names itself.
    #[tokio::test]
    async fn a_file_that_is_not_utf8_fails_the_call() {
        use mtui_types::composer::{COMPOSE_PATH, GROUPS_PATH};
        let server = MockServer::start().await;
        mount_pull(&server, "slfo-1.2").await;
        serve_required(&server, "products/SLES", &SLES_16_0).await;
        raw(SL_MICRO, GROUPS_PATH)
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![0xff, 0xfe]))
            .mount(&server)
            .await;
        raw(SL_MICRO, COMPOSE_PATH)
            .respond_with(ResponseTemplate::new(200).set_body_string(SL_MICRO_6_2.compose))
            .mount(&server)
            .await;
        let url = pull_url(&server);
        let (mut session, buf) = session_for(&server);
        run(&mut session, &[url.as_str(), "--binary", "crmsh", "--json"])
            .await
            .unwrap_err();
        assert_eq!(
            json_out(&buf)["failed"][0]["reason"],
            "products/SL-Micro#6.2: 000package-groups/groups.yml: not UTF-8"
        );
    }

    /// A product that does not answer within the budget is a failure naming
    /// the budget.
    #[tokio::test]
    async fn a_product_that_does_not_answer_times_out() {
        let server = MockServer::start().await;
        mount_pull(&server, "slfo-1.2").await;
        serve_required(&server, "products/SLES", &SLES_16_0).await;
        Mock::given(method("GET"))
            .and(wiremock::matchers::path_regex(format!("{SL_MICRO}/raw/")))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
            .mount(&server)
            .await;
        let url = pull_url(&server);
        let (mut session, buf) = session_for(&server);
        let argv = [url.as_str(), "--binary", "crmsh", "--json"];
        ReviewState
            .call_with_budget(
                &mut session,
                &matches(&ReviewState, &argv),
                Duration::from_secs(1),
            )
            .await
            .unwrap_err();
        assert_eq!(
            json_out(&buf)["failed"][0]["reason"],
            "products/SL-Micro#6.2: no answer within 1s"
        );
    }

    /// The files are kept per Gitea server: another one is read afresh.
    #[tokio::test]
    async fn another_gitea_is_read_afresh() {
        let (first, second) = (MockServer::start().await, MockServer::start().await);
        for server in [&first, &second] {
            mount_pull(server, "slfo-1.2").await;
            mount_products(server).await;
        }
        let (mut session, _buf) = session_for(&first);
        for server in [&first, &second] {
            session.config.gitea_url = server.uri();
            let url = pull_url(server);
            run(&mut session, &[url.as_str(), "--binary", "crmsh"])
                .await
                .unwrap();
        }
        second.verify().await;
    }

    /// A 5xx is a failure even for a file a product may lack.
    #[tokio::test]
    async fn a_server_error_fails_the_call() {
        let server = MockServer::start().await;
        mount_pull(&server, "slfo-1.2").await;
        mount_product(&server, "products/SLES", "16.0", &SLES_16_0).await;
        serve_required(&server, SL_MICRO, &SL_MICRO_6_2).await;
        raw(SL_MICRO, mtui_types::composer::UNSORTED_PATH)
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let url = pull_url(&server);
        let (mut session, buf) = session_for(&server);
        run(&mut session, &[url.as_str(), "--binary", "crmsh", "--json"])
            .await
            .unwrap_err();
        let out = json_out(&buf);
        assert_eq!(out["rows"][0]["route"]["status"], "unknown");
        let reason = out["failed"][0]["reason"].as_str().unwrap();
        assert!(
            reason.starts_with("products/SL-Micro#6.2: 000productcompose/unsorted.yml: ")
                && reason.contains("503"),
            "{reason}"
        );
    }

    /// A failing product is read once for all the updates of a call, and
    /// fails each of them.
    #[tokio::test]
    async fn a_failing_product_is_read_once_per_call() {
        use mtui_types::composer::UNSORTED_PATH;
        let server = MockServer::start().await;
        let pulls = [7, 8, 9];
        for number in pulls {
            mount_pull_at(&server, number, "slfo-1.2").await;
        }
        mount_product(&server, "products/SLES", "16.0", &SLES_16_0).await;
        serve_required(&server, SL_MICRO, &SL_MICRO_6_2).await;
        raw(SL_MICRO, UNSORTED_PATH)
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let urls = pulls.map(|n| pull_url(&server).replace("/7", &format!("/{n}")));
        let mut argv: Vec<&str> = urls.iter().map(String::as_str).collect();
        argv.extend(["--binary", "crmsh", "--json"]);
        let (mut session, buf) = session_for(&server);
        run(&mut session, &argv).await.unwrap_err();
        let out = json_out(&buf);
        let failed = out["failed"].as_array().unwrap();
        assert_eq!(failed.len(), pulls.len(), "{failed:?}");
        for (row, failure) in out["rows"].as_array().unwrap().iter().zip(failed) {
            assert_eq!(row["route"]["status"], "unknown");
            assert_eq!(row["route"]["reason"], failure["reason"]);
        }
        let requests = server.received_requests().await.unwrap();
        let reads = requests
            .iter()
            .filter(|r| {
                r.url
                    .path()
                    .ends_with(&format!("{SL_MICRO}/raw/{UNSORTED_PATH}"))
            })
            .count();
        assert_eq!(reads, 1);
    }

    /// The files are read once per product branch for the whole session,
    /// forks included (`mount_file` expects one read each).
    #[tokio::test]
    async fn the_files_are_read_once_per_session() {
        let server = MockServer::start().await;
        mount_pull(&server, "slfo-1.2").await;
        mount_products(&server).await;
        let url = pull_url(&server);
        let (mut session, _buf) = session_for(&server);
        for _ in 0..2 {
            run(&mut session, &[url.as_str(), "--binary", "crmsh"])
                .await
                .unwrap();
        }
        let mut fork = session.fork_for_call(crate::display::CommandPromptDisplay::with_sink(
            Box::new(std::io::sink()),
            crate::display::ColorMode::Never,
        ));
        run(&mut fork, &[url.as_str(), "--binary", "crmsh"])
            .await
            .unwrap();
        server.verify().await;
    }

    /// Another session of the same process reads the files again.
    #[tokio::test]
    async fn a_new_session_reads_the_files_again() {
        let server = MockServer::start().await;
        mount_pull(&server, "slfo-1.2").await;
        serve_required(&server, "products/SLES", &SLES_16_0).await;
        serve_required(&server, SL_MICRO, &SL_MICRO_6_2).await;
        let url = pull_url(&server);
        for _ in 0..2 {
            let (mut session, _buf) = session_for(&server);
            run(&mut session, &[url.as_str(), "--binary", "crmsh"])
                .await
                .unwrap();
        }
        let requests = server.received_requests().await.unwrap();
        let reads = requests
            .iter()
            .filter(|r| {
                r.url
                    .path()
                    .ends_with(&format!("{SL_MICRO}/raw/{}", super::GROUPS_PATH))
            })
            .count();
        assert_eq!(reads, 2);
    }

    /// Classic maintenance, a kernel or 1.0 pull request and a pull request
    /// without names read no composer file.
    #[tokio::test]
    async fn other_updates_are_not_applicable_and_a_bare_pull_is_unknown() {
        let server = MockServer::start().await;
        let (mut session, buf) = session_for(&server);
        session.config.teregen_api = "http://127.0.0.1:9".to_owned();
        let _ = run(&mut session, &["SUSE:Maintenance:9:9", "--route", "--json"]).await;
        assert_eq!(
            json_out(&buf)["rows"][0]["route"],
            json!({"status": "not_applicable"})
        );

        for base in ["slfo-1.0", "slfo-kernel-1.2"] {
            let server = MockServer::start().await;
            mount_pull(&server, base).await;
            let url = pull_url(&server);
            let (mut session, buf) = session_for(&server);
            run(&mut session, &[url.as_str(), "--binary", "crmsh"])
                .await
                .unwrap();
            assert!(
                buf.contents()
                    .lines()
                    .any(|l| l.starts_with("route: ") && l.ends_with(": n/a")),
                "{base}: {}",
                buf.contents()
            );
        }

        let server = MockServer::start().await;
        mount_pull(&server, "slfo-1.2").await;
        let url = pull_url(&server);
        let (mut session, buf) = session_for(&server);
        run(&mut session, &[url.as_str(), "--route", "--json"])
            .await
            .unwrap();
        assert_eq!(
            json_out(&buf)["rows"][0]["route"]["reason"],
            "a pull request URL names no RRID, so no document names its binaries: pass --binary"
        );
        let raw = server.received_requests().await.unwrap();
        assert!(
            raw.iter().all(|r| !r.url.path().contains("/raw/")),
            "{raw:?}"
        );
    }

    /// An SLFO_Kernel RRID, a kernel base branch and a codestream mapped to
    /// no product are n/a even when the table could answer, and read no
    /// composer file.
    #[tokio::test]
    async fn a_kernel_update_and_an_unmapped_codestream_are_not_applicable() {
        let sles = products(&["products/SLES#16.0"]);
        let server = MockServer::start().await;
        let (mut session, buf) = session_for(&server);
        session.config.teregen_api = "http://127.0.0.1:9".to_owned();
        session
            .config
            .composer_products
            .insert("1.0".to_owned(), sles.clone());
        let kernel = ["SUSE:SLFO_Kernel:1.0:420", "--binary", "crmsh", "--json"];
        let _ = run(&mut session, &kernel).await;
        assert_eq!(
            json_out(&buf)["rows"][0]["route"],
            json!({"status": "not_applicable"})
        );
        let read = server.received_requests().await.unwrap();
        assert!(
            read.iter().all(|r| !r.url.path().contains("/raw/")),
            "{read:?}"
        );

        for (base, codestream, mapped) in [
            ("slfo-kernel-1.2", "kernel-1.2", sles),
            ("slfo-1.0", "1.0", Vec::new()),
        ] {
            let server = MockServer::start().await;
            mount_pull(&server, base).await;
            let url = pull_url(&server);
            let (mut session, buf) = session_for(&server);
            session
                .config
                .composer_products
                .insert(codestream.to_owned(), mapped);
            run(&mut session, &[url.as_str(), "--binary", "crmsh", "--json"])
                .await
                .unwrap();
            assert_eq!(
                json_out(&buf)["rows"][0]["route"],
                json!({"status": "not_applicable"}),
                "{base}"
            );
            let read = server.received_requests().await.unwrap();
            assert!(
                read.iter().all(|r| !r.url.path().contains("/raw/")),
                "{base}: {read:?}"
            );
        }
    }

    /// A pull request whose base branch Gitea does not name has no
    /// codestream to look up: unknown, not n/a.
    #[tokio::test]
    async fn an_unreadable_base_is_unknown() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(PR))
            .respond_with(ok(json!({"state": "open", "head": {"sha": HEAD},
                                    "created_at": "2026-01-01T00:00:00+00:00"})))
            .with_priority(1)
            .mount(&server)
            .await;
        mount_pull(&server, "slfo-1.2").await;
        let url = pull_url(&server);
        let (mut session, buf) = session_for(&server);
        run(&mut session, &[url.as_str(), "--binary", "crmsh", "--json"])
            .await
            .unwrap();
        let out = json_out(&buf);
        assert_eq!(out["rows"][0]["base"]["status"], "unknown", "{out}");
        assert_eq!(
            out["rows"][0]["route"],
            json!({"status": "unknown", "reason": "the pull request's base branch could not \
                   be read, so its codestream is unknown"})
        );
    }

    /// Pull request 7 routed and pull request 8 unreadable, in one call.
    fn one_read_one_failed(server: &MockServer) -> [String; 2] {
        [7, 8].map(|n| pull_url(server).replace("/7", &format!("/{n}")))
    }

    /// The route lines follow the `composed:` lines, ahead of the failures.
    #[tokio::test]
    async fn the_route_lines_follow_the_composed_lines() {
        let server = MockServer::start().await;
        mount_pull(&server, "slfo-1.2").await;
        mount_products(&server).await;
        let urls = one_read_one_failed(&server);
        let (mut session, buf) = session_for(&server);
        run(&mut session, &[&urls[0], &urls[1], "--binary", "crmsh"])
            .await
            .unwrap_err();
        let text = buf.contents();
        let lines: Vec<&str> = text.lines().collect();
        let at = |prefix: &str| -> Vec<usize> {
            (0..lines.len())
                .filter(|i| lines[*i].starts_with(prefix))
                .collect()
        };
        assert_eq!(at("composed: "), [3, 4], "{text}");
        assert_eq!(at("route: "), [5, 7], "{text}");
        assert_eq!(lines[8], "could not read:", "{text}");
    }

    /// The whole text when a composition and a route are both printed: the
    /// rows, the `composed:` lines and their note, the routes, the failures,
    /// then the other notes.
    #[tokio::test]
    async fn the_text_is_rows_then_composed_then_routes_then_failures_then_notes() {
        let names: Vec<String> = (0..super::MAX_BINARIES)
            .map(|n| format!("given-{n:02}"))
            .collect();
        let server = MockServer::start().await;
        mount_pull(&server, "slfo-1.2").await;
        for number in [8, 9] {
            mount_pull_at(&server, number, "slfo-1.2").await;
        }
        mount_document(&server, HEAD, &["crmsh"]).await;
        mount_products(&server).await;
        let urls = [8, 9, 10].map(|n| pull_url(&server).replace("/7", &format!("/{n}")));
        let mut argv = vec![SLFO, &urls[0], &urls[1], &urls[2]];
        argv.extend(names.iter().flat_map(|n| ["--binary", n.as_str()]));
        let (mut session, buf) = session_for(&server);
        run(&mut session, &argv).await.unwrap_err();
        let text = buf.contents().replace(&server.uri(), "<gitea>");
        let lines: Vec<&str> = text.lines().collect();

        let pull = |n: u32| format!("<gitea>/products/SLFO/pulls/{n}");
        let updates = [SLFO.to_owned(), pull(8), pull(9), pull(10)];
        let (table, under) = lines.split_at(1 + updates.len());
        assert!(table[0].starts_with("UPDATE "), "{text}");
        for (row, update) in table[1..].iter().zip(&updates) {
            assert!(row.starts_with(&format!("{update} ")), "{text}");
        }

        let read = "(codestream 1.2: SLES 16.0, SL-Micro 6.2; binaries given, not checked \
                    against the update):";
        let mut expected = vec![format!("composed: {SLFO}: n v only")];
        expected.extend(updates[1..].iter().map(|update| {
            format!(
                "composed: {update}: unknown: a pull request URL names no RRID, so no \
                 published document is read"
            )
        }));
        expected.push(format!("note: {}", crate::review::COMPOSED_NOTE));
        for update in &updates[..2] {
            expected.push(format!("route: {update} {read}"));
            expected.extend(names.iter().map(|n| {
                format!(
                    "  {n}: not found (in no composer file read; binary names differ from \
                     source names: check the name)"
                )
            }));
        }
        expected.push(format!("route: {} {read}", updates[2]));
        expected.push(
            "  and 20 more (20 not found): a call shows at most 40 binaries: route this update \
             in a call of its own"
                .to_owned(),
        );
        expected.push(format!(
            "route: {}: unknown: the pull request's base branch could not be read, so its \
             codestream is unknown",
            updates[3]
        ));
        expected.push("could not read:".to_owned());
        let (ahead, last) = under.split_at(expected.len());
        assert_eq!(ahead, expected, "{text}");
        assert_eq!(last.len(), 2, "{text}");
        assert!(
            last[0].starts_with(&format!("  {}: gitea: ", updates[3])),
            "{text}"
        );
        assert_eq!(
            last[1],
            "note: a call routes at most 40 binaries, so 1 route(s) count binaries they do not \
             show: route such an update in a call of its own"
        );
    }

    /// A lookup that failed before a cancel during the route read outranks
    /// the cancel.
    #[tokio::test]
    async fn a_failure_before_a_cancel_during_the_route_read_outranks_it() {
        let server = MockServer::start().await;
        mount_pull(&server, "slfo-1.2").await;
        Mock::given(method("GET"))
            .and(wiremock::matchers::path_regex("/raw/"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(5)))
            .mount(&server)
            .await;
        let urls = one_read_one_failed(&server);
        let (mut session, _buf) = session_for(&server);
        let token = session.cancel_token();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            token.cancel();
        });
        let err = run(&mut session, &[&urls[0], &urls[1], "--binary", "crmsh"])
            .await
            .unwrap_err();
        assert!(
            matches!(&err, crate::error::CommandError::Other(m) if m == "1 lookup(s) failed, \
                so the rows above are incomplete; cancelled after reading the routes of 1 of 2 updates"),
            "{err:?}"
        );
    }

    /// A cancel while the composer files are read stops the call as
    /// cancelled, without waiting for them.
    #[tokio::test]
    async fn a_cancel_during_the_route_read_stops_it() {
        let server = MockServer::start().await;
        mount_pull(&server, "slfo-1.2").await;
        Mock::given(method("GET"))
            .and(wiremock::matchers::path_regex("/raw/"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(5)))
            .mount(&server)
            .await;
        let url = pull_url(&server);
        let (mut session, buf) = session_for(&server);
        let token = session.cancel_token();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            token.cancel();
        });
        let started = std::time::Instant::now();
        let err = run(&mut session, &[url.as_str(), "--binary", "crmsh"])
            .await
            .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
        assert!(
            matches!(err, crate::error::CommandError::Cancelled(_)),
            "{err}"
        );
        assert_eq!(
            err.to_string(),
            "cancelled: read the routes of 0 of 1 updates"
        );
        assert!(!buf.contents().contains("route:"), "{}", buf.contents());
    }

    /// Cancels `token` as the request arrives and never answers in time.
    struct CancelOnRequest(tokio_util::sync::CancellationToken);

    impl wiremock::Respond for CancelOnRequest {
        fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
            self.0.cancel();
            ResponseTemplate::new(200).set_delay(Duration::from_secs(60))
        }
    }

    /// Five pull requests whose route read is cancelled once the third one's
    /// route is in hand: #7 (slfo-1.2) is left to the caller's product mocks,
    /// #8 to #10 (slfo-1.3) fill the other read slots and never answer, so
    /// #11 (slfo-1.1) starts only when #7's route is done, and its read cancels.
    async fn cancel_after_the_third_route(server: &MockServer, session: &Session) -> [String; 5] {
        let hung = ResponseTemplate::new(200).set_delay(Duration::from_secs(60));
        for (number, base) in [(7, "1.2"), (8, "1.3"), (9, "1.3"), (10, "1.3"), (11, "1.1")] {
            mount_pull_at(server, number, &format!("slfo-{base}")).await;
        }
        Mock::given(method("GET"))
            .and(wiremock::matchers::path_regex("/raw/"))
            .and(query_param("ref", "16.1"))
            .respond_with(hung)
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(wiremock::matchers::path_regex("/raw/"))
            .and(query_param("ref", "6.1"))
            .respond_with(CancelOnRequest(session.cancel_token()))
            .with_priority(1)
            .mount(server)
            .await;
        [8, 9, 7, 10, 11].map(|n| pull_url(server).replace("/7", &format!("/{n}")))
    }

    /// A composer failure in hand before a cancel during the route read is
    /// kept and outranks the cancel; only the finished route is shown.
    #[tokio::test]
    async fn a_composer_failure_before_a_cancel_during_the_route_read_outranks_it() {
        for json in [false, true] {
            let server = MockServer::start().await;
            mount_product(&server, "products/SLES", "16.0", &SLES_16_0).await;
            serve_required(&server, SL_MICRO, &SL_MICRO_6_2).await;
            raw(SL_MICRO, mtui_types::composer::UNSORTED_PATH)
                .respond_with(ResponseTemplate::new(503))
                .mount(&server)
                .await;
            let (mut session, buf) = session_for(&server);
            let urls = cancel_after_the_third_route(&server, &session).await;
            let mut argv: Vec<&str> = urls.iter().map(String::as_str).collect();
            argv.extend(["--binary", "crmsh"]);
            if json {
                argv.push("--json");
            }
            let err = run(&mut session, &argv).await.unwrap_err();
            assert!(
                matches!(&err, crate::error::CommandError::Other(m) if m == "1 lookup(s) failed, \
                    so the rows above are incomplete; cancelled after reading the routes of 1 \
                    of 5 updates"),
                "{err:?}"
            );
            let failed = "products/SL-Micro#6.2: 000productcompose/unsorted.yml: ";
            if json {
                let out = json_out(&buf);
                let rows = out["rows"].as_array().unwrap();
                assert_eq!(rows.len(), 5, "{out}");
                assert_eq!(rows[2]["route"]["status"], "unknown", "{out}");
                for i in [0, 1, 3, 4] {
                    assert!(rows[i].get("route").is_none(), "{out}");
                }
                let failures = out["failed"].as_array().unwrap();
                assert_eq!(failures.len(), 1, "{out}");
                assert_eq!(failures[0]["update"], urls[2], "{out}");
                assert_eq!(failures[0]["source"], "composer", "{out}");
                let reason = failures[0]["reason"].as_str().unwrap();
                assert!(
                    reason.starts_with(failed) && reason.contains("503"),
                    "{out}"
                );
            } else {
                let text = buf.contents();
                let under: Vec<&str> = text
                    .lines()
                    .filter(|l| !l.starts_with("composed: ") && !l.starts_with("note: "))
                    .skip(1 + urls.len())
                    .collect();
                assert_eq!(under.len(), 3, "{text}");
                let route = format!("route: {}: unknown: {failed}", urls[2]);
                assert!(
                    under[0].starts_with(&route) && under[0].contains("503"),
                    "{text}"
                );
                assert_eq!(under[1], "could not read:", "{text}");
                let line = format!("  {}: composer: {failed}", urls[2]);
                assert!(
                    under[2].starts_with(&line) && under[2].contains("503"),
                    "{text}"
                );
            }
        }
    }

    /// A cancel during the route read with no failure reports the cancel,
    /// and keeps the route that was read.
    #[tokio::test]
    async fn a_cancel_during_the_route_read_keeps_the_routes_read() {
        let server = MockServer::start().await;
        mount_products(&server).await;
        let (mut session, buf) = session_for(&server);
        let urls = cancel_after_the_third_route(&server, &session).await;
        let mut argv: Vec<&str> = urls.iter().map(String::as_str).collect();
        argv.extend(["--binary", "crmsh", "--json"]);
        let err = run(&mut session, &argv).await.unwrap_err();
        assert!(
            matches!(err, crate::error::CommandError::Cancelled(_)),
            "{err}"
        );
        assert_eq!(
            err.to_string(),
            "cancelled: read the routes of 1 of 5 updates"
        );
        let out = json_out(&buf);
        let rows = out["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 5, "{out}");
        assert_eq!(rows[2]["route"]["status"], "known", "{out}");
        assert_eq!(rows[2]["route"]["binaries"][0]["binary"], "crmsh", "{out}");
        for i in [0, 1, 3, 4] {
            assert!(rows[i].get("route").is_none(), "{out}");
        }
        assert_eq!(out["failed"], json!([]), "{out}");
    }

    /// Without --route nor --binary the row carries no route.
    #[tokio::test]
    async fn no_route_is_read_unasked() {
        let server = MockServer::start().await;
        mount_pull(&server, "slfo-1.2").await;
        let url = pull_url(&server);
        let (mut session, buf) = session_for(&server);
        run(&mut session, &[url.as_str(), "--json"]).await.unwrap();
        assert!(json_out(&buf)["rows"][0].get("route").is_none());
    }
}
