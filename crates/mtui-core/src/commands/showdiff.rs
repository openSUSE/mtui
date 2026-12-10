//! The `show_diff` and `analyze_diff` commands.
//!
//! An OBS/osc `source.diff` is a concatenation of `header:` / `-----` delimited
//! sections (`changes files:`, `old:`, `new:`, `spec files:`, repeated `other
//! changes:`), *not* a plain unified diff, so it is parsed section by section.
//! `show_diff` pages the file; `analyze_diff` cross-checks patch definitions
//! against application and surfaces review-relevant references. On a
//! Gitea-workflow update the product pull request's diff carries no package
//! source, only a submodule bump per package: both commands follow each bump
//! to its package pull request, whose unified git diff `analyze_diff` reads
//! into the same sections, and fail when no package diff could be read.
//!
//! Both write each [hidden character](is_hidden) (an invisible format
//! character or a control character) as `<U+XXXX>` and say where they found one: in a diff under review it is
//! evidence, not noise to pass on or drop. The parsers read the diff as it is;
//! only what is printed is revealed.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use clap::ArgMatches;
use regex::Regex;
use std::sync::LazyLock;

use mtui_datasources::{
    Gitea, Gitlink, Osc, PackagePr, SubmoduleBump, Unread, gitlinks, sanitize_url,
};
use mtui_types::enums::RequestKind;
use mtui_types::sanitize::is_invisible_format;
use tokio_util::sync::CancellationToken;

use super::apicall::{gitea_client, is_gitea_workflow, osc_client};
use super::support::{complete_with_templates, one_line, page_output};
use crate::command::{Command, Scope};
use crate::error::{CommandError, CommandResult};
use crate::session::Session;

// Section framing.
static SECTION_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([a-z][a-z0-9 ._-]*):\s*$").unwrap());
static SECTION_UNDERLINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^-{3,}\s*$").unwrap());
// `+Patch13:        some-fix.patch` style definitions in a spec file.
static PATCH_DEF: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([+-])Patch(\d*):\s+(.*\.patch)\s*$").unwrap());
// `+%patch13 -p1` style application in a spec file.
static PATCH_APPLY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[+-]%patch(\d*)\b").unwrap());
// `%autosetup` / `%autopatch` apply patches implicitly.
static AUTOMACRO: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[+-]?\s*%auto(?:setup|patch)\b").unwrap());
// Source tarball / archive names in `old:` / `new:` sections.
static ARCHIVE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\.(?:tar(?:\.\w+)?|tgz|tbz2?|txz|zip|obscpio)\s*$").unwrap());
// Reviewer-relevant references from changelog text.
static REFERENCE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:CVE-\d{4}-\d+|b(?:sc|oo|nc)#\d+|jsc#\w+-\d+)\b").unwrap());
// `Version:` spec tags and `%define`/`%global …ver…` macros on +/- lines. The
// `\b` belongs to the macro alternative only: after `Version:` it would demand a
// word character next, matching `Version:1.2.3` but not `Version:` + space.
static VERSION_BUMP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^[+-]\s*(?:Version:|%(?:define|global)\s+\S*ver\w*\b)").unwrap()
});

/// A parsed section of a `source.diff`.
struct Section {
    header: String,
    /// The 1-based number, in the whole diff, of the first body line.
    first_line: usize,
    body: Vec<String>,
}

/// Splits a `source.diff` into `(header, body)` sections, each starting with a
/// `header:` line immediately followed by a `-----` underline. Preamble before
/// the first header comes back under an empty header.
fn split_sections(text: &str) -> Vec<Section> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut sections: Vec<Section> = Vec::new();
    let mut current = Section {
        header: String::new(),
        first_line: 1,
        body: Vec::new(),
    };
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if let Some(cap) = SECTION_HEADER.captures(line)
            && i + 1 < lines.len()
            && SECTION_UNDERLINE.is_match(lines[i + 1])
        {
            let next = Section {
                header: cap[1].to_owned(),
                first_line: i + 3,
                body: Vec::new(),
            };
            sections.push(std::mem::replace(&mut current, next));
            i += 2;
            continue;
        }
        current.body.push(line.to_owned());
        i += 1;
    }
    sections.push(current);
    sections
}

/// Every body whose header matches `name` (sections may repeat).
fn section_bodies<'a>(sections: &'a [Section], name: &str) -> Vec<&'a [String]> {
    sections
        .iter()
        .filter(|s| s.header == name)
        .map(|s| s.body.as_slice())
        .collect()
}

/// The flattened lines of every `spec files` body.
fn flatten<'a>(sections: &'a [Section], name: &str) -> Vec<&'a String> {
    section_bodies(sections, name)
        .into_iter()
        .flat_map(<[String]>::iter)
        .collect()
}

/// Parses `(added, removed)` patch definitions from spec lines. `added` is
/// `(number, filename)`; `removed` is filenames.
fn defined_patches(spec_lines: &[&String]) -> (Vec<(String, String)>, Vec<String>) {
    let mut added = Vec::new();
    let mut removed = Vec::new();
    for line in spec_lines {
        if let Some(cap) = PATCH_DEF.captures(line) {
            let sign = &cap[1];
            let number = cap[2].to_owned();
            let filename = cap[3].trim().to_owned();
            if sign == "+" {
                added.push((number, filename));
            } else {
                removed.push(filename);
            }
        }
    }
    (added, removed)
}

/// Inspects how patches are applied: returns
/// `(applied_numbers, uses_automacro)`. `uses_automacro` is true when
/// `%autosetup`/`%autopatch` is present or no `%patch` lines exist at all.
fn apply_info(spec_lines: &[&String]) -> (BTreeSet<String>, bool) {
    let mut applied = BTreeSet::new();
    let mut uses_automacro = false;
    let mut saw_patch_line = false;
    for line in spec_lines {
        if AUTOMACRO.is_match(line) {
            uses_automacro = true;
        }
        if let Some(cap) = PATCH_APPLY.captures(line) {
            saw_patch_line = true;
            applied.insert(cap[1].to_owned());
        }
    }
    if !saw_patch_line {
        uses_automacro = true;
    }
    (applied, uses_automacro)
}

/// Unique archive filenames from `old:`/`new:` bodies.
fn archives(bodies: &[&[String]]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for body in bodies {
        for line in body.iter() {
            let candidate = line.trim().trim_start_matches(['+', '-']).trim().to_owned();
            if !candidate.is_empty() && ARCHIVE.is_match(&candidate) && !names.contains(&candidate)
            {
                names.push(candidate);
            }
        }
    }
    names
}

/// Line numbers named before the rest are only counted.
const FIRST_LINES: usize = 5;

/// `word`, or its plural when `n` is not 1.
fn plural(n: usize, word: &str) -> String {
    if n == 1 {
        word.to_owned()
    } else {
        format!("{word}s")
    }
}

/// How [`reveal`] writes a literal `<U+`, for the reader to decode it by.
const ESCAPE_KEY: &str = "a literal <U+ is shown as <U+003C>U+";

/// Whether [`reveal`] escapes a literal `<U+` in `text`.
fn holds_literal_escape(text: &str) -> bool {
    text.contains("<U+")
}

/// Whether `c`, at byte `i` of `text`, is hidden from a reader: an invisible
/// format character, or a control character other than a tab and a line-final
/// carriage return. A terminal or the REPL pager would act on a control
/// character, swallowing the text after it.
fn is_hidden(text: &str, i: usize, c: char) -> bool {
    is_invisible_format(c) || (c.is_control() && c != '\t' && !(c == '\r' && i + 1 == text.len()))
}

/// `text` with each [hidden](is_hidden) character written as `<U+XXXX>`.
///
/// A `<` that starts a literal `<U+` is written the same way, as `<U+003C>`,
/// so every `<U+XXXX>` in the result stands for one character of `text`.
fn reveal(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (i, c) in text.char_indices() {
        if is_hidden(text, i, c) || (c == '<' && text[i + 1..].starts_with("U+")) {
            out.push_str(&format!("<U+{:04X}>", u32::from(c)));
        } else {
            out.push(c);
        }
    }
    out
}

/// Where hidden characters were found: their count and the 1-based numbers of
/// the lines holding them.
struct Hits {
    count: usize,
    lines: Vec<usize>,
    /// Whether a line holds a literal `<U+` that [`reveal`] escapes.
    escapes: bool,
}

impl Hits {
    /// The hits in `lines`, the first of which is line `first_line`.
    fn scan(first_line: usize, lines: &[impl AsRef<str>]) -> Self {
        let mut hits = Self {
            count: 0,
            lines: Vec::new(),
            escapes: false,
        };
        for (i, line) in lines.iter().enumerate() {
            hits.escapes |= holds_literal_escape(line.as_ref());
            let line = line.as_ref();
            let found = line
                .char_indices()
                .filter(|&(i, c)| is_hidden(line, i, c))
                .count();
            if found > 0 {
                hits.count += found;
                hits.lines.push(first_line + i);
            }
        }
        hits
    }

    /// The line keying what [`reveal`] rewrote: `place` says where the
    /// characters are; `None` when nothing was rewritten.
    fn legend(&self, place: &str) -> Option<String> {
        let mut out = if self.count > 0 {
            format!("warning: {} shown as <U+XXXX>{place}", self.counted())
        } else if self.escapes {
            "note: no hidden characters".to_owned()
        } else {
            return None;
        };
        if self.escapes {
            out.push_str("; ");
            out.push_str(ESCAPE_KEY);
        }
        Some(out)
    }

    /// `10 hidden characters`.
    fn counted(&self) -> String {
        format!("{} {}", self.count, plural(self.count, "hidden character"))
    }

    /// `diff line 3`, or `diff lines 3, 4, 5, 6, 7 and 2 more lines`: numbered
    /// in the diff, not in the output, which has lines of its own before it.
    fn locations(&self) -> String {
        let shown: Vec<String> = self
            .lines
            .iter()
            .take(FIRST_LINES)
            .map(ToString::to_string)
            .collect();
        let mut out = format!(
            "diff {} {}",
            plural(self.lines.len(), "line"),
            shown.join(", ")
        );
        let rest = self.lines.len().saturating_sub(FIRST_LINES);
        if rest > 0 {
            out.push_str(&format!(" and {rest} more {}", plural(rest, "line")));
        }
        out
    }
}

/// Fetches a request's source diff from its review backend.
#[async_trait]
trait SourceDiffFetcher: Send + Sync {
    async fn fetch(&self) -> Result<String, CommandError>;
}

#[async_trait]
impl SourceDiffFetcher for Osc {
    async fn fetch(&self) -> Result<String, CommandError> {
        self.request_diff()
            .await
            .map_err(|e| CommandError::Other(format!("could not fetch the source diff: {e}")))
    }
}

#[async_trait]
impl SourceDiffFetcher for Gitea {
    async fn fetch(&self) -> Result<String, CommandError> {
        self.pr_diff()
            .await
            .map_err(|e| CommandError::Other(format!("could not fetch the source diff: {e}")))
    }
}

/// Reads the package pull requests behind a product pull request.
#[async_trait]
trait PackageSource: Send + Sync {
    /// The product pull request's body, which names its package pull requests.
    async fn body(&self) -> Result<String, CommandError>;

    /// The diff of the pull request `body` names behind `bump`, refused over
    /// `limit` bytes.
    async fn diff(
        &self,
        bump: &SubmoduleBump,
        body: &str,
        limit: usize,
        cancel: &CancellationToken,
    ) -> Result<(PackagePr, String), Box<Unread>>;
}

#[async_trait]
impl PackageSource for Gitea {
    async fn body(&self) -> Result<String, CommandError> {
        self.product_body().await.map_err(|e| {
            CommandError::Other(format!("could not read the product pull request: {e}"))
        })
    }

    async fn diff(
        &self,
        bump: &SubmoduleBump,
        body: &str,
        limit: usize,
        cancel: &CancellationToken,
    ) -> Result<(PackagePr, String), Box<Unread>> {
        self.package_diff(bump, body, limit, cancel).await
    }
}

/// A fetcher that cannot fetch: the report has no diff source, or its client
/// could not be built. Deferred to fetch time so a cached `source.diff` never
/// needs a working client.
struct Unavailable(String);

#[async_trait]
impl SourceDiffFetcher for Unavailable {
    async fn fetch(&self) -> Result<String, CommandError> {
        Err(CommandError::Other(self.0.clone()))
    }
}

/// Where the package pull requests are read, or why they cannot be.
type Packages = Result<Box<dyn PackageSource>, String>;

/// The fetcher for the loaded report's backend, and on a Gitea-workflow
/// report where its package pull requests are read.
fn live_fetcher(session: &Session) -> (Box<dyn SourceDiffFetcher>, Packages) {
    let unavailable = |why: &str| -> (Box<dyn SourceDiffFetcher>, Packages) {
        (Box::new(Unavailable(why.to_owned())), Err(why.to_owned()))
    };
    let Some(rrid) = session.metadata().rrid().cloned() else {
        return unavailable("no report loaded");
    };
    if rrid.kind == RequestKind::Pi {
        return unavailable("no source diff for PI updates");
    }
    if is_gitea_workflow(session) {
        return match gitea_client(session) {
            Ok(c) => (Box::new(c.clone()), Ok(Box::new(c))),
            Err(e) => unavailable(&e.to_string()),
        };
    }
    match osc_client(session, &rrid) {
        Ok(c) => (
            Box::new(c),
            Err("an OBS request has no package pull requests".to_owned()),
        ),
        Err(e) => unavailable(&e.to_string()),
    }
}

/// What the loaded report's source diff is read from, without the `&Session`.
struct DiffSource {
    /// Where the report's `source.diff` lives.
    path: PathBuf,
    /// Whether the backend may be asked: only a document-loaded report may.
    may_fetch: bool,
    fetcher: Box<dyn SourceDiffFetcher>,
    /// On a Gitea-workflow report: the product pull request's URL, as shown.
    product_url: Option<String>,
    packages: Packages,
    cancel: CancellationToken,
}

fn diff_source(session: &Session) -> Result<DiffSource, CommandError> {
    let wd = session
        .metadata()
        .base()
        .report_wd()
        .map_err(|e| CommandError::Other(format!("no report working directory: {e}")))?;
    let (fetcher, packages) = live_fetcher(session);
    Ok(DiffSource {
        path: wd.join("source.diff"),
        may_fetch: session.metadata().base().document.is_some(),
        fetcher,
        product_url: product_url(session),
        packages,
        cancel: session.cancel_token(),
    })
}

/// A source diff as read: an OBS `source.diff`, or a product pull request's.
enum Source {
    Obs(String),
    Product(String, ProductSource),
}

impl DiffSource {
    async fn read(self) -> Result<Source, CommandError> {
        let Some(url) = self.product_url else {
            let text = source_diff(&self.path, self.may_fetch, self.fetcher.as_ref()).await?;
            return Ok(Source::Obs(text));
        };
        // Live when it can be: a cached diff can name commits the package pull requests left.
        let (text, cached, note) = if self.may_fetch {
            match self.fetcher.fetch().await {
                Ok(text) => {
                    let unsaved = mtui_config::atomic::write(text.as_bytes(), &self.path)
                        .err()
                        .map(|e| CacheNote::Unsaved(format!("{}: {e}", self.path.display())));
                    (text, None, unsaved)
                }
                Err(e) => match std::fs::read_to_string(&self.path) {
                    Ok(text) => (text, Some(self.path), Some(CacheNote::Stale(e.to_string()))),
                    Err(_) => return Err(e),
                },
            }
        } else {
            let text = source_diff(&self.path, false, self.fetcher.as_ref()).await?;
            (text, Some(self.path), None)
        };
        let mut product =
            ProductSource::follow(url, &text, &self.packages, cached, &self.cancel).await;
        product.note = note;
        Ok(Source::Product(text, product))
    }
}

/// The `source.diff` at `path`, or a clear error if unavailable.
///
/// A file there wins: it is an earlier fetch's cache. Only when `may_fetch` does a missing file fall back to `fetch`, whose
/// result is then cached there.
async fn source_diff(
    path: &Path,
    may_fetch: bool,
    fetch: &dyn SourceDiffFetcher,
) -> Result<String, CommandError> {
    let read_err = match std::fs::read_to_string(path) {
        Ok(text) => return Ok(text),
        Err(e) => e,
    };
    if !may_fetch || read_err.kind() != std::io::ErrorKind::NotFound {
        return Err(CommandError::Other(format!(
            "{}: {read_err}",
            path.display()
        )));
    }
    fetch_into(path, fetch).await
}

/// The diff `fetch` reads, cached at `path`.
async fn fetch_into(path: &Path, fetch: &dyn SourceDiffFetcher) -> Result<String, CommandError> {
    let text = fetch.fetch().await?;
    mtui_config::atomic::write(text.as_bytes(), path)
        .map_err(|e| CommandError::Other(format!("{}: {e}", path.display())))?;
    Ok(text)
}

/// The URL of a Gitea-workflow report's product pull request, as shown; `None`
/// for any other report.
fn product_url(session: &Session) -> Option<String> {
    if !is_gitea_workflow(session) {
        return None;
    }
    let base = session.metadata().base();
    let url = base
        .giteapr
        .as_deref()
        .or(base.giteaprapi.as_deref())
        .map_or_else(|| "(unknown)".to_owned(), sanitize_url);
    Some(one_line(&url, Some(500)))
}

/// Why a bumped package's source was not reviewed.
#[derive(Debug)]
enum NotReviewed {
    /// Its pull request's diff was not read.
    Package(Unread),
    /// The package pull requests could not be looked up at all.
    Lookup(String),
    /// Not tried: the bound on package reads was reached.
    Capped(Cap),
    /// The product diff changes the submodule other than by moving or adding it.
    Unreadable,
}

/// What became of the live read of a product diff, when it says something.
#[derive(Debug)]
enum CacheNote {
    /// The live read failed, so the cache stood in.
    Stale(String),
    /// The live read was used, but could not be cached.
    Unsaved(String),
}

/// Which bound on package reads stopped them.
#[derive(Debug, Clone, Copy)]
enum Cap {
    Packages,
    Bytes,
}

// Every captured product pull request bumps one package; this leaves room for a large update.
const MAX_PACKAGES: usize = 32;
// The diffs read, all held while shown; what is shown is built from them and can be larger.
const MAX_PACKAGE_BYTES: usize = 64 * 1024 * 1024;

impl std::fmt::Display for NotReviewed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Package(why) => why.fmt(f),
            Self::Lookup(why) => f.write_str(why),
            Self::Unreadable => {
                f.write_str("the product diff changes this submodule in a way mtui does not read")
            }
            Self::Capped(Cap::Packages) => write!(
                f,
                "not read: mtui follows at most {MAX_PACKAGES} packages of one product pull request"
            ),
            Self::Capped(Cap::Bytes) => write!(
                f,
                "not read: the package diffs read already hold {} MiB, the most mtui reads for one product pull request",
                MAX_PACKAGE_BYTES / 1024 / 1024
            ),
        }
    }
}

/// A Gitea-workflow update's source: its product diff and the package diffs it bumps.
struct ProductSource {
    url: String,
    /// How many packages the product diff bumps.
    bumped: usize,
    /// The package pull requests read, in the product diff's order.
    read: Vec<(PackagePr, String)>,
    /// Each bumped package not reviewed, and why.
    unread: Vec<(String, NotReviewed)>,
    /// Where the product diff was read from when it was not read live.
    cached: Option<PathBuf>,
    /// How many packages were not tried because of a cancel.
    cancelled: Option<usize>,
    /// What became of the live read of the product diff.
    note: Option<CacheNote>,
}

impl ProductSource {
    /// Follows `product` one package at a time, stopping at a cancel.
    async fn follow(
        url: String,
        product: &str,
        packages: &Packages,
        cached: Option<PathBuf>,
        cancel: &CancellationToken,
    ) -> Self {
        let mut bumps = Vec::new();
        let mut unreadable = Vec::new();
        for link in gitlinks(product) {
            match link {
                Gitlink::Bump(b) => bumps.push(b),
                Gitlink::Unreadable(path) => unreadable.push((path, NotReviewed::Unreadable)),
            }
        }
        let mut source = Self {
            url,
            bumped: bumps.len() + unreadable.len(),
            read: Vec::new(),
            unread: unreadable,
            cached,
            cancelled: None,
            note: None,
        };
        if bumps.is_empty() {
            return source;
        }
        let looked_up = match packages {
            Ok(p) => p
                .body()
                .await
                .map(|body| (p, body))
                .map_err(|e| e.to_string()),
            Err(why) => Err(why.clone()),
        };
        let (packages, body) = match looked_up {
            Ok(found) => found,
            Err(why) => {
                source.unread.extend(
                    bumps
                        .into_iter()
                        .map(|b| (b.path, NotReviewed::Lookup(why.clone()))),
                );
                return source;
            }
        };
        for (i, bump) in bumps.iter().enumerate() {
            if cancel.is_cancelled() {
                source.cancelled = Some(bumps.len() - i);
                break;
            }
            let held: usize = source.read.iter().map(|(_, d)| d.len()).sum();
            let left = MAX_PACKAGE_BYTES.saturating_sub(held);
            let cap = if i >= MAX_PACKAGES {
                Some(Cap::Packages)
            } else {
                (left == 0).then_some(Cap::Bytes)
            };
            if let Some(cap) = cap {
                source.unread.extend(
                    bumps[i..]
                        .iter()
                        .map(|b| (b.path.clone(), NotReviewed::Capped(cap))),
                );
                break;
            }
            match packages.diff(bump, &body, left, cancel).await {
                Ok(read) => source.read.push(read),
                Err(why) if matches!(*why, Unread::Cancelled) => {
                    source.cancelled = Some(bumps.len() - i);
                    break;
                }
                Err(why) => source
                    .unread
                    .push((bump.path.clone(), NotReviewed::Package(*why))),
            }
        }
        source
    }

    /// `the source of <package> was not reviewed: <why>`, on one line.
    fn not_reviewed((package, why): &(String, NotReviewed)) -> String {
        one_line(
            &format!("the source of {package} was not reviewed: {why}"),
            Some(2000),
        )
    }

    /// Why the command fails: no package source was read.
    fn failure(&self) -> Option<String> {
        if !self.read.is_empty() || (self.cancelled.is_some() && self.unread.is_empty()) {
            return None;
        }
        Some(if self.bumped == 0 {
            format!(
                "no package source was reviewed: the product pull request {} bumps no package",
                self.url
            )
        } else {
            let why: Vec<String> = self.unread.iter().map(Self::not_reviewed).collect();
            format!("no package source was reviewed: {}", why.join("; "))
        })
    }

    /// The command's result: a failure collected before a cancel outranks it.
    fn verdict(&self) -> CommandResult {
        if let Some(failure) = self.failure() {
            return Err(CommandError::Other(failure));
        }
        if let Some(left) = self.cancelled {
            let read: Vec<String> = self.read.iter().map(|(pr, _)| pr.to_string()).collect();
            let read = if read.is_empty() {
                "none".to_owned()
            } else {
                read.join(", ")
            };
            return Err(CommandError::Cancelled(format!(
                "{left} of {} bumped packages not read; package diffs read: {read}",
                self.bumped
            )));
        }
        Ok(())
    }

    /// The `warning:` lines that go first.
    fn warnings(&self) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        match (&self.note, &self.cached) {
            (Some(CacheNote::Stale(why)), Some(path)) => lines.push(one_line(
                &format!(
                    "warning: the product diff was read from {}, which may be stale: reading it live failed: {why}",
                    path.display()
                ),
                Some(2000),
            )),
            (Some(CacheNote::Unsaved(why)), _) => lines.push(one_line(
                &format!("warning: the product diff was read live but could not be cached: {why}"),
                Some(2000),
            )),
            _ => {}
        }
        lines.extend(
            self.unread
                .iter()
                .map(|u| format!("warning: {}", Self::not_reviewed(u))),
        );
        let moved = self
            .unread
            .iter()
            .any(|(_, why)| matches!(why, NotReviewed::Package(Unread::NotBumped { .. })));
        if let Some(path) = self
            .cached
            .as_ref()
            .filter(|_| moved && self.note.is_none())
        {
            lines.push(format!(
                "warning: the product diff was read from {}, which can be older than the product pull request",
                path.display()
            ));
        }
        if self.bumped == 0 {
            lines.extend(self.failure().map(|f| format!("warning: {f}")));
        }
        lines
    }

    /// The warnings again, for the end of a run that succeeds with some unread.
    fn closing_warnings(&self) -> Vec<String> {
        if self.read.is_empty() {
            Vec::new()
        } else {
            self.warnings()
        }
    }
}

/// `diffs`, each a name and its text, as shown, hidden characters revealed: a
/// key first and, at the end, where they are. With `headed`, each diff is
/// under a `==== <name> ====` line and the end names the diff too.
fn shown_diffs(diffs: &[(String, &str)], headed: bool) -> Vec<String> {
    let split: Vec<(&String, Vec<&str>)> = diffs
        .iter()
        .map(|(name, text)| (name, text.split('\n').collect()))
        .collect();
    let hits: Vec<Hits> = split.iter().map(|(_, raw)| Hits::scan(1, raw)).collect();
    let total = Hits {
        count: hits.iter().map(|h| h.count).sum(),
        lines: Vec::new(),
        escapes: hits.iter().any(|h| h.escapes),
    };
    let mut lines: Vec<String> = Vec::new();
    // First: a capped MCP reply or a pager quit early still gets the key.
    lines.extend(total.legend("; see the end for the lines"));
    for (name, raw) in &split {
        if headed {
            lines.push(format!("==== {name} ===="));
        }
        lines.extend(raw.iter().map(|line| reveal(line)));
    }
    for ((name, _), hits) in split.iter().zip(&hits) {
        let place = if headed {
            format!(", in {name} on {}", hits.locations())
        } else {
            format!(", on {}", hits.locations())
        };
        lines.extend(hits.legend(&place));
    }
    lines
}

/// Shows the update's source diff, hidden characters revealed: the OBS
/// source diff, or on a Gitea-workflow update the product pull request's diff
/// followed by each package pull request's.
pub struct ShowDiff;

#[async_trait]
impl Command for ShowDiff {
    fn name(&self) -> &'static str {
        "show_diff"
    }

    fn about(&self) -> Option<&'static str> {
        Some(
            "Shows the update's source diff, with invisible and control characters written as <U+XXXX>: the OBS source diff, or on a Gitea-workflow update the product pull request's diff and then each package pull request's diff it bumps; fails when no package diff could be read.",
        )
    }

    fn scope(&self) -> Scope {
        Scope::Fanout
    }

    fn complete(&self, session: &Session, text: &str, line: &str) -> Vec<String> {
        complete_with_templates(session, &[], Vec::new(), line, text)
    }

    async fn call(&self, session: &mut Session, _args: &ArgMatches) -> CommandResult {
        let (text, product) = match diff_source(session)?.read().await? {
            Source::Obs(text) => {
                let lines = shown_diffs(&[(String::new(), &text)], false);
                page_output(session, &lines).await;
                return Ok(());
            }
            Source::Product(text, product) => (text, product),
        };
        let mut diffs = vec![(
            format!("product pull request {}", product.url),
            text.as_str(),
        )];
        diffs.extend(
            product
                .read
                .iter()
                .map(|(pr, diff)| (pr.to_string(), diff.as_str())),
        );
        // First, so the MCP output cap cannot drop them.
        let mut lines = product.warnings();
        lines.extend(shown_diffs(&diffs, true));
        lines.extend(product.closing_warnings());
        page_output(session, &lines).await;
        product.verdict()
    }
}

/// Analyzes the update's source diff to assist code review: the OBS source
/// diff, or on a Gitea-workflow update each package pull request's diff.
pub struct AnalyzeDiff;

#[async_trait]
impl Command for AnalyzeDiff {
    fn name(&self) -> &'static str {
        "analyze_diff"
    }

    fn about(&self) -> Option<&'static str> {
        Some(
            "Analyzes the update's source diff to assist code review: the OBS source diff, or on a Gitea-workflow update each package pull request's diff the product pull request bumps; fails when no package diff could be read.",
        )
    }

    fn scope(&self) -> Scope {
        Scope::Fanout
    }

    async fn call(&self, session: &mut Session, _args: &ArgMatches) -> CommandResult {
        let product = match diff_source(session)?.read().await? {
            Source::Obs(text) => {
                analyze(
                    &mut session.display,
                    &Parsed::obs(&text),
                    "Source diff analysis:",
                    "No spec mentioned in source.diff",
                );
                return Ok(());
            }
            Source::Product(_, product) => product,
        };
        let d = &mut session.display;
        for line in product.warnings() {
            d.println(&line);
        }
        for (pr, diff) in &product.read {
            analyze(
                d,
                &Parsed::git(diff),
                &format!("Source diff analysis of {pr}:"),
                &format!("No spec file changed in {pr}"),
            );
        }
        for line in product.closing_warnings() {
            d.println(&line);
        }
        product.verdict()
    }
}

/// A source diff read into sections, with the archives it removes and adds.
struct Parsed {
    sections: Vec<Section>,
    old_archives: Vec<String>,
    new_archives: Vec<String>,
}

impl Parsed {
    /// An OBS `source.diff`.
    fn obs(text: &str) -> Self {
        let sections = split_sections(text);
        let old_archives = archives(&section_bodies(&sections, "old"));
        let new_archives = archives(&section_bodies(&sections, "new"));
        Self {
            sections,
            old_archives,
            new_archives,
        }
    }

    /// A unified git diff, one section per file named the way a `source.diff`
    /// names its sections: `spec files`, `changes files` or `other changes`.
    /// An archive is removed or added when the diff deletes or creates it.
    fn git(text: &str) -> Self {
        let mut parsed = Self {
            sections: vec![Section {
                header: String::new(),
                first_line: 1,
                body: Vec::new(),
            }],
            old_archives: Vec::new(),
            new_archives: Vec::new(),
        };
        let mut path = String::new();
        for (i, line) in text.split('\n').enumerate() {
            let header = line.strip_prefix("diff --git ");
            if let Some(names) = header.filter(|n| n.starts_with("a/") || n.starts_with("\"a/")) {
                path = match names.rsplit_once(" \"b/") {
                    Some((_, b)) => {
                        mtui_datasources::diff_new_path(&format!("\"b/{b}")).unwrap_or_default()
                    }
                    None => names
                        .rsplit_once(" b/")
                        .map_or(&names[2..], |(_, b)| b)
                        .to_owned(),
                };
                let header = if path.ends_with(".spec") {
                    "spec files"
                } else if path.ends_with(".changes") {
                    "changes files"
                } else {
                    "other changes"
                };
                parsed.sections.push(Section {
                    header: header.to_owned(),
                    first_line: i + 1,
                    body: Vec::new(),
                });
            } else if ARCHIVE.is_match(&path) {
                if line.starts_with("deleted file mode") {
                    parsed.old_archives.push(path.clone());
                } else if line.starts_with("new file mode") {
                    parsed.new_archives.push(path.clone());
                }
            }
            if let Some(section) = parsed.sections.last_mut() {
                section.body.push(line.to_owned());
            }
        }
        parsed
    }
}

/// The analysis of one source diff under `title`, or `no_spec` when it
/// changes no spec file.
fn analyze(
    d: &mut crate::display::CommandPromptDisplay,
    parsed: &Parsed,
    title: &str,
    no_spec: &str,
) {
    let sections = &parsed.sections;
    let spec_lines = flatten(sections, "spec files");
    if spec_lines.is_empty() {
        d.println(no_spec);
        print_hidden(d, sections, false);
        return;
    }

    let changes_text = flatten(sections, "changes files")
        .iter()
        .map(|s| s.as_str())
        .collect::<Vec<_>>()
        .join("\n");

    let (added_patches, removed_patches) = defined_patches(&spec_lines);
    let (applied, uses_automacro) = apply_info(&spec_lines);

    if !uses_automacro {
        let defined: BTreeSet<String> = added_patches.iter().map(|(n, _)| n.clone()).collect();
        if defined != applied {
            tracing::warn!(
                defined = ?defined, applied = ?applied,
                "patch numbers defined in the spec file do not match applied patches"
            );
        }
    }

    // Which added patches are referenced in the changelog?
    let mut mentioned: Vec<String> = Vec::new();
    for (_, filename) in &added_patches {
        if changes_text.contains(filename.as_str()) {
            mentioned.push(filename.clone());
        } else {
            tracing::warn!(patch = %reveal(filename), "patch isn't mentioned in any changelog");
        }
    }

    print_report(
        d,
        parsed,
        title,
        &added_patches,
        &removed_patches,
        &mentioned,
        uses_automacro,
        &changes_text,
    );
}

/// The hidden-character finding, one row per section holding any, and the
/// key to a literal `<U+` when `escaped` says quoted text holds one; nothing
/// for a clean diff.
fn print_hidden(d: &mut crate::display::CommandPromptDisplay, sections: &[Section], escaped: bool) {
    let mut header_printed = false;
    for section in sections {
        let hits = Hits::scan(section.first_line, &section.body);
        if hits.count == 0 {
            continue;
        }
        if !header_printed {
            d.println("  Hidden characters, shown as <U+XXXX>:");
            header_printed = true;
        }
        let name = if section.header.is_empty() {
            "(before the first section)"
        } else {
            &section.header
        };
        d.println(&format!(
            "    {name}: {} ({})",
            hits.count,
            hits.locations()
        ));
    }
    if escaped {
        d.println(&format!("  Note: {ESCAPE_KEY}"));
    }
    if header_printed || escaped {
        d.println("");
    }
}

#[allow(clippy::too_many_arguments)]
fn print_report(
    d: &mut crate::display::CommandPromptDisplay,
    parsed: &Parsed,
    title: &str,
    added_patches: &[(String, String)],
    removed_patches: &[String],
    mentioned: &[String],
    uses_automacro: bool,
    changes_text: &str,
) {
    let sections = &parsed.sections;
    let old_archives = &parsed.old_archives;
    let new_archives = &parsed.new_archives;
    let bumps: BTreeSet<String> = flatten(sections, "spec files")
        .iter()
        .filter(|l| VERSION_BUMP.is_match(l))
        .map(|l| l.trim().to_owned())
        .collect();
    let references: BTreeSet<String> = REFERENCE
        .find_iter(changes_text)
        .map(|m| m.as_str().to_owned())
        .collect();
    let escaped = old_archives
        .iter()
        .chain(new_archives)
        .chain(added_patches.iter().map(|(_, f)| f))
        .chain(removed_patches)
        .chain(&bumps)
        .chain(&references)
        .any(|t| holds_literal_escape(t));

    d.println(title);
    d.println("");
    print_hidden(d, sections, escaped);

    if !old_archives.is_empty() || !new_archives.is_empty() {
        d.println("  Source archives:");
        for name in old_archives {
            d.println(&format!("    - {}", reveal(name)));
        }
        for name in new_archives {
            d.println(&format!("    + {}", reveal(name)));
        }
        d.println("");
    }

    d.println("  Patches added in spec file:");
    if added_patches.is_empty() {
        d.println("    (none)");
    } else {
        for (i, (_, filename)) in added_patches.iter().enumerate() {
            let marker = if mentioned.contains(filename) {
                ""
            } else {
                "  (not in changelog)"
            };
            d.println(&format!("    {i} - {}{marker}", reveal(filename)));
        }
    }
    d.println("");

    if !removed_patches.is_empty() {
        d.println("  Patches removed from spec file:");
        for (i, filename) in removed_patches.iter().enumerate() {
            d.println(&format!("    {i} - {}", reveal(filename)));
        }
        d.println("");
    }

    if uses_automacro {
        d.println("  Patch application: %autosetup/%autopatch (apply check skipped)");
        d.println("");
    }

    if !bumps.is_empty() {
        d.println("  Version / macro changes:");
        for line in &bumps {
            d.println(&format!("    {}", reveal(line)));
        }
        d.println("");
    }

    if !references.is_empty() {
        d.println("  References in changelog:");
        d.println(&format!(
            "    {}",
            reveal(&references.into_iter().collect::<Vec<_>>().join(", "))
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testkit::{empty_session, matches, session_with_hosts};
    use mtui_types::fixtures::PI;

    #[test]
    fn names_and_scopes() {
        assert_eq!(ShowDiff.name(), "show_diff");
        assert_eq!(ShowDiff.scope(), Scope::Fanout);
        assert_eq!(AnalyzeDiff.name(), "analyze_diff");
        assert_eq!(AnalyzeDiff.scope(), Scope::Fanout);
    }

    #[test]
    fn show_diff_complete_offers_templates_no_hosts() {
        let (session, _buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let out = ShowDiff.complete(&session, "", "show_diff ");
        assert!(out.contains(&"-T".to_owned()), "{out:?}");
        assert!(out.contains(&"SUSE:Maintenance:1:1".to_owned()), "{out:?}");
        assert!(!out.contains(&"h1".to_owned()), "{out:?}");
    }

    #[test]
    fn split_sections_frames_headers() {
        let text = "preamble\nspec files:\n-----\n+Patch1: fix.patch\nchanges files:\n-----\n- bsc#1 fixed\n";
        let s = split_sections(text);
        assert_eq!(section_bodies(&s, "spec files").len(), 1);
        assert_eq!(section_bodies(&s, "changes files").len(), 1);
        let firsts: Vec<(&str, usize)> = s
            .iter()
            .map(|s| (s.header.as_str(), s.first_line))
            .collect();
        assert_eq!(firsts, [("", 1), ("spec files", 4), ("changes files", 7)]);
    }

    #[test]
    fn defined_and_applied_patches() {
        let lines = [
            "+Patch1:  fix.patch".to_owned(),
            "-Patch2:  old.patch".to_owned(),
            "+%patch1 -p1".to_owned(),
        ];
        let refs: Vec<&String> = lines.iter().collect();
        let (added, removed) = defined_patches(&refs);
        assert_eq!(added, vec![("1".to_owned(), "fix.patch".to_owned())]);
        assert_eq!(removed, vec!["old.patch".to_owned()]);
        let (applied, automacro) = apply_info(&refs);
        assert!(applied.contains("1"));
        assert!(!automacro);
    }

    #[test]
    fn automacro_detected_and_no_patch_lines() {
        let lines = ["+%autosetup -p1".to_owned()];
        let refs: Vec<&String> = lines.iter().collect();
        assert!(apply_info(&refs).1);
        // No %patch and no automacro → still automacro, implicitly.
        let empty: Vec<&String> = Vec::new();
        assert!(apply_info(&empty).1);
    }

    /// Git quotes a path holding a non-ASCII byte. Mutation caught: reading
    /// only the unquoted `diff --git a/` header.
    #[test]
    fn a_quoted_git_path_opens_its_own_section() {
        let diff = "diff --git a/old.tar.gz b/old.tar.gz\ndeleted file mode 100644\n\
                    diff --git \"a/caf\\303\\251.tar.gz\" \"b/caf\\303\\251.tar.gz\"\n\
                    deleted file mode 100644\n\
                    diff --git \"a/n\\303\\251w.tar.xz\" \"b/n\\303\\251w.tar.xz\"\n\
                    new file mode 100644\n\
                    diff --git a/x.changes b/x.changes\n+- fix\n\
                    diff --git \"a/caf\\303\\251.spec\" \"b/caf\\303\\251.spec\"\n+Version: 2";
        let parsed = Parsed::git(diff);
        let headers: Vec<_> = parsed.sections.iter().map(|s| s.header.as_str()).collect();
        assert_eq!(
            headers,
            [
                "",
                "other changes",
                "other changes",
                "other changes",
                "changes files",
                "spec files"
            ]
        );
        assert_eq!(
            parsed.sections[4].body,
            ["diff --git a/x.changes b/x.changes", "+- fix"]
        );
        assert_eq!(parsed.old_archives, ["old.tar.gz", "café.tar.gz"]);
        assert_eq!(parsed.new_archives, ["n\u{e9}w.tar.xz"]);
    }

    #[test]
    fn archives_extracts_tarballs() {
        let body = vec![
            "  + foo-1.2.tar.gz".to_owned(),
            "  not-an-archive".to_owned(),
        ];
        let slices: Vec<&[String]> = vec![body.as_slice()];
        assert_eq!(archives(&slices), vec!["foo-1.2.tar.gz".to_owned()]);
    }

    #[test]
    fn version_bump_matches_plain_version_tag_lines() {
        // The RPM spec convention: `Version:`, whitespace, value.
        assert!(VERSION_BUMP.is_match("+Version:        1.2.3"));
        assert!(VERSION_BUMP.is_match("-Version:        1.2.2"));
        assert!(VERSION_BUMP.is_match("+Version:\t1.2.3"));
        assert!(VERSION_BUMP.is_match("+Version: 1.2.3"));
        // Value glued to the colon.
        assert!(VERSION_BUMP.is_match("+Version:1.2.3"));
        assert!(VERSION_BUMP.is_match("+version:        1.2.3"));
        assert!(VERSION_BUMP.is_match("+ Version:   1.2.3"));
    }

    #[test]
    fn version_bump_keeps_macro_branch_and_ignores_other_lines() {
        assert!(VERSION_BUMP.is_match("+%global libver 1.1"));
        assert!(VERSION_BUMP.is_match("-%define srcver 2.0"));
        assert!(VERSION_BUMP.is_match("+%define ver 1.0"));
        assert!(!VERSION_BUMP.is_match("+%global nothing here"));
        assert!(!VERSION_BUMP.is_match("+Release:        1"));
        assert!(!VERSION_BUMP.is_match("+BuildRequires:  pkgconfig"));
        assert!(!VERSION_BUMP.is_match("+Requires:       foo = %{version}"));
        assert!(!VERSION_BUMP.is_match("+#Version:       1.0"));
        // Unchanged context lines carry no +/- marker and are not bumps.
        assert!(!VERSION_BUMP.is_match(" Version:        1.2.3"));
    }

    #[tokio::test]
    async fn show_diff_no_report_errors() {
        let (mut session, _buf) = empty_session();
        let args = matches(&ShowDiff, &[]);
        let err = ShowDiff.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(_)));
    }

    #[tokio::test]
    async fn analyze_diff_no_report_errors() {
        let (mut session, _buf) = empty_session();
        let args = matches(&AnalyzeDiff, &[]);
        let err = AnalyzeDiff.call(&mut session, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::Other(_)));
    }

    /// Writes `source.diff` into the active report's working directory, so the
    /// diff commands read a real file.
    fn session_with_diff(
        diff: &str,
    ) -> (Session, crate::commands::testkit::Buffer, tempfile::TempDir) {
        use crate::commands::testkit::session_with_hosts;
        let (mut session, buf) = session_with_hosts("SUSE:Maintenance:1:1", &["h1"], "ok");
        let dir = tempfile::tempdir().unwrap();
        // `report_wd()` is the parent of `path`.
        std::fs::write(dir.path().join("source.diff"), diff).unwrap();
        session.metadata_mut().base_mut().path = Some(dir.path().join("log"));
        (session, buf, dir)
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn show_diff_pages_raw_file() {
        let _oscrc = crate::commands::testkit::NoOscrc::set();
        let (mut session, buf, _dir) = session_with_diff("line one\nline two\n");
        let args = matches(&ShowDiff, &[]);
        ShowDiff.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("line one"), "{out}");
        assert!(out.contains("line two"), "{out}");
    }

    #[tokio::test]
    #[serial_test::serial(env, osc_config_env)]
    #[allow(unsafe_code)]
    async fn show_diff_interactive_quits_early_on_q() {
        let _oscrc = crate::commands::testkit::NoOscrc::set();
        use mtui_hosts::Prompter;

        // A tiny screen plus a `q`-answering prompter stops paging after the
        // first screen. `ACCTEST_*` is process-global, hence `#[serial(env)]`.
        unsafe {
            std::env::set_var("ACCTEST_COLS", "80");
            std::env::set_var("ACCTEST_ROWS", "3");
        }
        let (mut session, buf, _dir) = session_with_diff("first\nsecond\nthird\nfourth\nfifth\n");
        session.is_repl = true;
        session.set_prompter(Prompter::new(std::sync::Arc::new(|_t: String| {
            Box::pin(async move { Ok("q".to_owned()) })
                as std::pin::Pin<
                    Box<dyn std::future::Future<Output = std::io::Result<String>> + Send>,
                >
        })));
        let args = matches(&ShowDiff, &[]);
        ShowDiff.call(&mut session, &args).await.unwrap();
        unsafe {
            std::env::remove_var("ACCTEST_COLS");
            std::env::remove_var("ACCTEST_ROWS");
        }
        let out = buf.contents();
        assert!(out.contains("first") && out.contains("second"), "{out}");
        assert!(!out.contains("fourth"), "should have quit early: {out}");
    }

    /// One invisible character of each class, on diff lines 3–8: a bidi override,
    /// an isolate, two directional marks, three zero-width characters, a BOM
    /// and two tag characters.
    const INVISIBLE_DIFF: &str = "spec files:\n-----\n+a\u{202e}b\n+c\u{2066}d\n+e\u{200e}f\u{61c}\n+g\u{200b}h\u{200d}i\u{2060}\n+\u{feff}j\n+k\u{e0041}\u{e0042}\n";

    /// The diff with each `<U+XXXX>` read back as its character.
    fn decode(shown: &str) -> String {
        let re = Regex::new(r"<U\+([0-9A-F]{4,6})>").unwrap();
        re.replace_all(shown, |c: &regex::Captures| {
            char::from_u32(u32::from_str_radix(&c[1], 16).unwrap())
                .unwrap()
                .to_string()
        })
        .into_owned()
    }

    async fn show_diff_output(diff: &str) -> String {
        let (mut session, buf, _dir) = session_with_diff(diff);
        ShowDiff
            .call(&mut session, &matches(&ShowDiff, &[]))
            .await
            .unwrap();
        buf.contents()
    }

    async fn analyze_diff_output(diff: &str) -> String {
        let (mut session, buf, _dir) = session_with_diff(diff);
        AnalyzeDiff
            .call(&mut session, &matches(&AnalyzeDiff, &[]))
            .await
            .unwrap();
        buf.contents()
    }

    /// A diff under review shows each invisible character, and says how many
    /// there were before and after it, and where.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn show_diff_reveals_invisible_characters_headless() {
        let _oscrc = crate::commands::testkit::NoOscrc::set();
        let out = show_diff_output(INVISIBLE_DIFF).await;
        assert!(
            !out.chars().any(mtui_types::sanitize::is_invisible_format),
            "{out:?}"
        );
        assert!(out.contains("\n+a<U+202E>b\n"), "{out}");
        assert!(out.contains("\n+k<U+E0041><U+E0042>\n"), "{out}");
        insta::assert_snapshot!(out);
    }

    /// Every `<U+XXXX>` in the output stands for one character of the diff: a
    /// literal `<U+` is escaped too, on a line of its own or beside a real one.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn show_diff_output_reads_back_as_the_diff() {
        let _oscrc = crate::commands::testkit::NoOscrc::set();
        let diff = "+literal <U+202E> text\n+x\u{202e} <U+202E> <U+ <\n";
        let out = show_diff_output(diff).await;
        let body: Vec<&str> = out.lines().collect();
        assert_eq!(
            body[1..3],
            [
                "+literal <U+003C>U+202E> text",
                "+x<U+202E> <U+003C>U+202E> <U+003C>U+ <"
            ],
            "{out}"
        );
        assert_eq!(
            decode(&body[1..4].join("\n")),
            diff.trim_end_matches('\n').to_owned() + "\n"
        );
        assert_eq!(
            body[0],
            "warning: 1 hidden character shown as <U+XXXX>; see the end for the lines; \
a literal <U+ is shown as <U+003C>U+"
        );
        assert_eq!(
            body[4],
            "warning: 1 hidden character shown as <U+XXXX>, on diff line 2; \
a literal <U+ is shown as <U+003C>U+"
        );
    }

    /// Ordinary text, `<` and `U+` included, passes as it is, with no warning.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn show_diff_leaves_a_clean_diff_alone() {
        let _oscrc = crate::commands::testkit::NoOscrc::set();
        let diff = "+a < b, U+202E\n+\u{e9}t\u{e9} \u{6f22}\u{5b57} \u{1f389} \u{2764}\u{fe0f}\n";
        assert_eq!(show_diff_output(diff).await, diff.to_owned() + "\n");
    }

    /// A diff that only mentions the convention is still rewritten, so the key
    /// to read it by comes with it, first and last; no count is claimed.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn show_diff_keys_an_escaped_literal_without_invisible_characters() {
        let _oscrc = crate::commands::testkit::NoOscrc::set();
        let out = show_diff_output("+write <U+202E> as text\n").await;
        let key = "note: no hidden characters; a literal <U+ is shown as <U+003C>U+";
        assert_eq!(
            out,
            format!("{key}\n+write <U+003C>U+202E> as text\n\n{key}\n")
        );
    }

    /// The key comes with every kind of quoted text, not only patch names.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn analyze_diff_keys_an_escaped_literal_in_any_quoted_text() {
        let _oscrc = crate::commands::testkit::NoOscrc::set();
        let spec = "spec files:\n-----\n";
        for (diff, shown) in [
            (
                format!("old:\n-----\n  a<U+1>.tar.gz\n{spec}+x\n"),
                "    - a<U+003C>U+1>.tar.gz\n",
            ),
            (
                format!("new:\n-----\n  a<U+1>.tar.gz\n{spec}+x\n"),
                "    + a<U+003C>U+1>.tar.gz\n",
            ),
            (
                format!("{spec}-Patch2:  b<U+1>.patch\n"),
                "    0 - b<U+003C>U+1>.patch\n",
            ),
            (
                format!("{spec}+Version:  <U+1>\n"),
                "    +Version:  <U+003C>U+1>\n",
            ),
        ] {
            let out = analyze_diff_output(&diff).await;
            assert!(out.contains(shown), "{out}");
            assert!(
                out.contains("\n  Note: a literal <U+ is shown as <U+003C>U+\n"),
                "{out}"
            );
        }
    }

    /// `analyze_diff` names the same key when text it quotes was rewritten.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn analyze_diff_keys_an_escaped_literal_without_invisible_characters() {
        let _oscrc = crate::commands::testkit::NoOscrc::set();
        let out = analyze_diff_output("spec files:\n-----\n+Patch1:  fix<U+202E>.patch\n").await;
        assert!(
            out.contains("\n  Note: a literal <U+ is shown as <U+003C>U+\n\n  Patches added"),
            "{out}"
        );
        assert!(out.contains("    0 - fix<U+003C>U+202E>.patch"), "{out}");
        assert!(!out.contains("Hidden characters"), "{out}");
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn show_diff_names_how_many_lines_it_does_not_list() {
        let _oscrc = crate::commands::testkit::NoOscrc::set();
        let diff = "+\u{200b}\n".repeat(7);
        let out = show_diff_output(&diff).await;
        assert!(
            out.ends_with(
                "warning: 7 hidden characters shown as <U+XXXX>, on diff lines 1, 2, 3, 4, 5 and 2 more lines\n"
            ),
            "{out}"
        );
    }

    /// The REPL pager drops invisible characters from what it prints, so the
    /// diff is revealed before it is paged; and the count comes first, so a
    /// reader who quits on the first screen still has it.
    #[tokio::test]
    #[serial_test::serial(env, osc_config_env)]
    #[allow(unsafe_code)]
    async fn show_diff_reveals_invisible_characters_in_the_repl_pager() {
        let _oscrc = crate::commands::testkit::NoOscrc::set();
        use mtui_hosts::Prompter;

        // SAFETY: `ACCTEST_*` is process-global, hence `#[serial(env)]`.
        unsafe {
            std::env::set_var("ACCTEST_COLS", "200");
            std::env::set_var("ACCTEST_ROWS", "4");
        }
        let (mut session, buf, _dir) = session_with_diff(INVISIBLE_DIFF);
        session.is_repl = true;
        session.set_prompter(Prompter::new(std::sync::Arc::new(|_t: String| {
            Box::pin(async move { Ok("q".to_owned()) })
                as std::pin::Pin<
                    Box<dyn std::future::Future<Output = std::io::Result<String>> + Send>,
                >
        })));
        let res = ShowDiff.call(&mut session, &matches(&ShowDiff, &[])).await;
        // SAFETY: still inside the `#[serial(env)]` critical section.
        unsafe {
            std::env::remove_var("ACCTEST_COLS");
            std::env::remove_var("ACCTEST_ROWS");
        }
        res.unwrap();
        let out = buf.contents();
        assert_eq!(
            out,
            "warning: 10 hidden characters shown as <U+XXXX>; see the end for the lines\n\
             spec files:\n-----\n"
        );

        let (mut session, buf, _dir) = session_with_diff(INVISIBLE_DIFF);
        session.is_repl = true;
        // SAFETY: as above.
        unsafe {
            std::env::set_var("ACCTEST_COLS", "200");
            std::env::set_var("ACCTEST_ROWS", "100");
        }
        let res = ShowDiff.call(&mut session, &matches(&ShowDiff, &[])).await;
        // SAFETY: as above.
        unsafe {
            std::env::remove_var("ACCTEST_COLS");
            std::env::remove_var("ACCTEST_ROWS");
        }
        res.unwrap();
        let out = buf.contents();
        assert!(out.contains("\n+g<U+200B>h<U+200D>i<U+2060>\n"), "{out}");
        assert!(
            out.contains("\nwarning: 10 hidden characters shown as <U+XXXX>, on diff lines"),
            "{out}"
        );
    }

    /// `show_diff` in the REPL pager, on a screen tall enough for `diff`.
    async fn repl_show_diff_output(diff: &str) -> String {
        // SAFETY: `ACCTEST_*` is process-global; callers are `#[serial(env)]`.
        #[allow(unsafe_code)]
        unsafe {
            std::env::set_var("ACCTEST_COLS", "200");
            std::env::set_var("ACCTEST_ROWS", "100");
        }
        let (mut session, buf, _dir) = session_with_diff(diff);
        session.is_repl = true;
        let res = ShowDiff.call(&mut session, &matches(&ShowDiff, &[])).await;
        // SAFETY: as above.
        #[allow(unsafe_code)]
        unsafe {
            std::env::remove_var("ACCTEST_COLS");
            std::env::remove_var("ACCTEST_ROWS");
        }
        res.unwrap();
        buf.contents()
    }

    /// A control character is revealed too, so the pager's own cleaning finds
    /// nothing to act on: neither the marker after it nor the code after that
    /// can disappear.
    #[tokio::test]
    #[serial_test::serial(env, osc_config_env)]
    async fn show_diff_reveals_control_characters_in_the_repl_pager() {
        let _oscrc = crate::commands::testkit::NoOscrc::set();
        for (diff, shown) in [
            (
                "+safe\u{9d}\u{202e}evil();\n",
                "\n+safe<U+009D><U+202E>evil();\n",
            ),
            ("+a\x1b[\u{202e}b\n", "\n+a<U+001B>[<U+202E>b\n"),
            ("+safe\u{9d}evil();\n", "\n+safe<U+009D>evil();\n"),
        ] {
            let out = repl_show_diff_output(diff).await;
            assert!(out.contains(shown), "{out:?}");
            assert!(out.ends_with(" on diff line 1\n"), "{out:?}");
        }
    }

    /// A tab and a line-final carriage return are layout, not hidden text.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn show_diff_leaves_tabs_and_line_final_carriage_returns_alone() {
        let _oscrc = crate::commands::testkit::NoOscrc::set();
        let out = show_diff_output("+a\tb\r\n").await;
        assert!(out.starts_with("+a\tb"), "{out:?}");
        assert!(!out.contains("<U+") && !out.contains("hidden"), "{out:?}");
    }

    /// A carriage return inside a line would let a terminal overprint it.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn show_diff_reveals_a_mid_line_carriage_return() {
        let _oscrc = crate::commands::testkit::NoOscrc::set();
        let out = show_diff_output("+evil();\r+safe();\n").await;
        assert!(out.contains("\n+evil();<U+000D>+safe();\n"), "{out:?}");
        assert!(
            out.ends_with("warning: 1 hidden character shown as <U+XXXX>, on diff line 1\n"),
            "{out:?}"
        );
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn analyze_diff_reports_invisible_characters_per_section() {
        let _oscrc = crate::commands::testkit::NoOscrc::set();
        let diff = format!(
            "old:\n-----\n  foo-1.0\u{200b}.tar.gz\n{INVISIBLE_DIFF}+Patch1:  fix\u{202e}.patch\n-Patch2:  old\u{2066}.patch\n+Version:  1.1\u{200e}\nchanges files:\n-----\n+- fix\u{200b}\n+- ok\n+- also\u{202e}\n"
        );
        let out = analyze_diff_output(&diff).await;
        assert!(
            !out.chars().any(mtui_types::sanitize::is_invisible_format),
            "{out:?}"
        );
        assert!(
            out.contains("    0 - fix<U+202E>.patch  (not in changelog)\n"),
            "{out}"
        );
        insta::assert_snapshot!(out);
    }

    /// The finding does not depend on there being a spec file to analyse, nor
    /// on the diff having sections at all, as a Gitea pull request's does not.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn analyze_diff_reports_invisible_characters_without_a_spec() {
        let _oscrc = crate::commands::testkit::NoOscrc::set();
        let out = analyze_diff_output("changes files:\n-----\n+- a\u{e0041}\n").await;
        assert!(out.contains("No spec mentioned in source.diff"), "{out}");
        assert!(
            out.contains("    changes files: 1 (diff line 3)\n"),
            "{out}"
        );

        let gitea = "diff --git a/x.c b/x.c\n--- a/x.c\n+++ b/x.c\n@@ -1 +1 @@\n-a\n+a\u{200b}\n";
        let out = analyze_diff_output(gitea).await;
        assert_eq!(
            out,
            "No spec mentioned in source.diff\n  Hidden characters, shown as <U+XXXX>:\n    (before the first section): 1 (diff line 6)\n\n"
        );
    }

    /// The parsers read the diff as it is, so revealing a character neither
    /// adds nor removes a finding; only what is printed shows `<U+200D>`.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn analyze_diff_parses_the_diff_as_it_is() {
        let _oscrc = crate::commands::testkit::NoOscrc::set();
        let spec = "spec files:\n-----\n+Patch2:  b.patch\n";
        // `\w` takes the joiner, so these still match...
        let out = analyze_diff_output(&format!(
            "new:\n-----\n foo.tar.gz\u{200d}\n{spec}changes files:\n-----\n+- jsc#PED\u{200d}-1\n"
        ))
        .await;
        assert!(out.contains("    + foo.tar.gz<U+200D>\n"), "{out}");
        assert!(out.contains("    jsc#PED<U+200D>-1\n"), "{out}");
        // ...and these still do not: no word boundary before the joiner.
        let out =
            analyze_diff_output(&format!("{spec}changes files:\n-----\n+- bsc#1\u{200d}\n")).await;
        assert!(!out.contains("References in changelog"), "{out}");
        let out = analyze_diff_output(&format!("{spec}+%patch2\u{200d} -p1\n")).await;
        assert!(out.contains("(apply check skipped)"), "{out}");
        let out =
            analyze_diff_output(&format!("{spec}+%patch2 -p1\n+%autosetup\u{200d} -p1\n")).await;
        assert!(!out.contains("(apply check skipped)"), "{out}");
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn analyze_diff_no_spec_reports_message() {
        let _oscrc = crate::commands::testkit::NoOscrc::set();
        let (mut session, buf, _dir) = session_with_diff("preamble only\n");
        let args = matches(&AnalyzeDiff, &[]);
        AnalyzeDiff.call(&mut session, &args).await.unwrap();
        assert!(
            buf.contents().contains("No spec mentioned in source.diff"),
            "{}",
            buf.contents()
        );
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn analyze_diff_full_report() {
        let _oscrc = crate::commands::testkit::NoOscrc::set();
        let diff = "\
old:
-----
 foo-1.0.tar.gz
new:
-----
 foo-1.1.tar.gz
spec files:
-----
+Patch1:  fix-cve.patch
+%patch1 -p1
+%global libver 1.1
changes files:
-----
+ - fix-cve.patch resolves CVE-2024-1234 (bsc#1200000)
";
        let (mut session, buf, _dir) = session_with_diff(diff);
        let args = matches(&AnalyzeDiff, &[]);
        AnalyzeDiff.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("Source diff analysis:"), "{out}");
        assert!(out.contains("Source archives:"), "{out}");
        assert!(out.contains("- foo-1.0.tar.gz"), "{out}");
        assert!(out.contains("+ foo-1.1.tar.gz"), "{out}");
        assert!(out.contains("Patches added in spec file:"), "{out}");
        assert!(out.contains("fix-cve.patch"), "{out}");
        assert!(out.contains("Version / macro changes:"), "{out}");
        assert!(out.contains("References in changelog:"), "{out}");
        assert!(out.contains("CVE-2024-1234"), "{out}");
        assert!(out.contains("bsc#1200000"), "{out}");
        assert!(!out.contains("Hidden characters"), "{out}");
        assert!(!out.contains("Note:"), "{out}");
    }

    /// A `Version:`-only bump, with no `%define`/`%global`, must still produce
    /// the "Version / macro changes:" block.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn analyze_diff_surfaces_plain_version_tag_bump() {
        let _oscrc = crate::commands::testkit::NoOscrc::set();
        let diff = "\
spec files:
-----
-Version:        1.2.2
+Version:        1.2.3
+Patch1:  fix.patch
+%autosetup -p1
";
        let (mut session, buf, _dir) = session_with_diff(diff);
        let args = matches(&AnalyzeDiff, &[]);
        AnalyzeDiff.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("Version / macro changes:"), "{out}");
        assert!(out.contains("+Version:        1.2.3"), "{out}");
        assert!(out.contains("-Version:        1.2.2"), "{out}");
    }

    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn analyze_diff_removed_and_automacro_and_unmentioned() {
        let _oscrc = crate::commands::testkit::NoOscrc::set();
        let diff = "\
spec files:
-----
+Patch2:  new.patch
-Patch3:  gone.patch
+%autosetup -p1
";
        let (mut session, buf, _dir) = session_with_diff(diff);
        let args = matches(&AnalyzeDiff, &[]);
        AnalyzeDiff.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("Patches removed from spec file:"), "{out}");
        assert!(out.contains("gone.patch"), "{out}");
        assert!(out.contains("%autosetup/%autopatch"), "{out}");
        // new.patch is not in any changelog section.
        assert!(out.contains("(not in changelog)"), "{out}");
        // Over-match guard: nothing here is a version bump.
        assert!(!out.contains("Version / macro changes:"), "{out}");
    }

    mod fetch {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use mtui_types::UpdateSource;

        use super::*;

        /// A fetcher that counts its calls, standing in for the review backend.
        struct Counting {
            calls: AtomicUsize,
        }

        impl Counting {
            fn new() -> Self {
                Self {
                    calls: AtomicUsize::new(0),
                }
            }

            fn calls(&self) -> usize {
                self.calls.load(Ordering::SeqCst)
            }
        }

        #[async_trait]
        impl SourceDiffFetcher for Counting {
            async fn fetch(&self) -> Result<String, CommandError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok("spec files:\n-----\n+Patch1: fix.patch\n".to_owned())
            }
        }

        const DIFF: &str = "spec files:\n-----\n+Patch1: fix.patch\n";

        #[tokio::test]
        async fn a_missing_file_is_fetched_once_and_cached() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("source.diff");
            let stub = Counting::new();

            let first = source_diff(&path, true, &stub).await.unwrap();
            let second = source_diff(&path, true, &stub).await.unwrap();

            assert_eq!((first.as_str(), second.as_str()), (DIFF, DIFF));
            assert_eq!(stub.calls(), 1);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), DIFF);
        }

        #[tokio::test]
        async fn an_existing_file_is_read_without_fetching() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("source.diff");
            std::fs::write(&path, "from the checkout\n").unwrap();
            let stub = Counting::new();

            assert_eq!(
                source_diff(&path, true, &stub).await.unwrap(),
                "from the checkout\n"
            );
            assert_eq!(
                source_diff(&path, false, &stub).await.unwrap(),
                "from the checkout\n"
            );
            assert_eq!(stub.calls(), 0);
        }

        /// Without a document there is no backend to ask: today's error stays.
        #[tokio::test]
        async fn a_missing_file_without_a_document_is_an_error_and_never_fetched() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("source.diff");
            let stub = Counting::new();

            let err = source_diff(&path, false, &stub).await.unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m) if m.contains("source.diff")),
                "{err:?}"
            );
            assert_eq!(stub.calls(), 0);
            assert!(!path.exists());
        }

        fn document_session(id: &str) -> (Session, tempfile::TempDir) {
            let (mut session, _buf) = session_with_hosts(id, &["h1"], "ok");
            let dir = tempfile::tempdir().unwrap();
            let base = session.metadata_mut().base_mut();
            base.path = Some(dir.path().join("log"));
            base.document = Some(PI.parse().unwrap());
            (session, dir)
        }

        #[tokio::test]
        async fn a_product_increment_has_no_source_diff() {
            let (mut session, dir) = document_session("SUSE:PI:16.0:1");

            let err = ShowDiff
                .call(&mut session, &matches(&ShowDiff, &[]))
                .await
                .unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m) if m.contains("no source diff for PI updates")),
                "{err:?}"
            );
            assert!(!dir.path().join("source.diff").exists());
        }

        #[tokio::test]
        async fn a_gitea_report_without_a_pr_url_names_the_missing_client() {
            let (mut session, _dir) = document_session("SUSE:SLFO:1.2:7787");
            session.metadata_mut().base_mut().update_source = UpdateSource::Git;

            let err = ShowDiff
                .call(&mut session, &matches(&ShowDiff, &[]))
                .await
                .unwrap_err();

            assert!(
                matches!(&err, CommandError::Other(m) if m.contains("Gitea")),
                "{err:?}"
            );
        }

        /// A classic OBS document report goes to the OBS backend, which fails
        /// here on the missing oscrc without touching the network.
        #[tokio::test]
        #[serial_test::serial(osc_config_env)]
        // `set_var`/`remove_var` are `unsafe` in edition 2024; `#[serial]` makes
        // the mutation of the process-global `$OSC_CONFIG` exclusive.
        #[allow(unsafe_code)]
        async fn an_obs_report_asks_the_obs_backend() {
            let (mut session, dir) = document_session("SUSE:Maintenance:1:1");

            // SAFETY: inside the `#[serial(osc_config_env)]` critical section.
            unsafe { std::env::set_var("OSC_CONFIG", "/nonexistent/oscrc-for-tests") };
            let res = ShowDiff.call(&mut session, &matches(&ShowDiff, &[])).await;
            // SAFETY: still inside that critical section.
            unsafe { std::env::remove_var("OSC_CONFIG") };

            let err = res.unwrap_err();
            assert!(
                matches!(&err, CommandError::Other(m) if m.contains("could not fetch the source diff")),
                "{err:?}"
            );
            assert!(!dir.path().join("source.diff").exists());
        }
    }

    /// A Gitea-workflow report: the product pull request's diff, followed to
    /// the package pull requests it bumps, served from the reduced captures in
    /// [`mtui_types::fixtures::gitea`].
    mod product_pr {
        use mtui_datasources::{package_prs, submodule_bumps};
        use mtui_types::UpdateSource;
        use mtui_types::fixtures::SLFO_GITEA;
        use serde_json::Value;
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        use super::*;

        const PR_PATH: &str = "/api/v1/repos/products/SLFO/pulls/11108";
        const PR_URL: &str = "https://src.suse.de/products/SLFO/pulls/11108";
        const CURL_PATH: &str = "/api/v1/repos/pool/curl/pulls/28";
        const PRODUCT_DIFF: &str = mtui_types::fixtures::gitea::PRODUCT_PULL_11108_DIFF;
        const PRODUCT_PR: &str = mtui_types::fixtures::gitea::PRODUCT_PULL_11108;
        const CURL_DIFF: &str = mtui_types::fixtures::gitea::POOL_CURL_28_DIFF;
        const CURL_PR: &str = mtui_types::fixtures::gitea::POOL_CURL_28;
        const PRODUCT_HEADING: &str =
            "==== product pull request https://src.suse.de/products/SLFO/pulls/11108 ====";
        const NOT_FOUND: &str = "the source of curl was not reviewed: pool/curl!28 was not found";

        /// The SLFO document fixture, its product pull request served by `server`.
        fn gitea_session(
            server: &MockServer,
        ) -> (Session, crate::commands::testkit::Buffer, tempfile::TempDir) {
            let (mut session, buf) = session_with_hosts("SUSE:SLFO:1.1:11108", &["h1"], "ok");
            let dir = tempfile::tempdir().unwrap();
            let base = session.metadata_mut().base_mut();
            base.path = Some(dir.path().join("log"));
            base.document = Some(SLFO_GITEA.parse().unwrap());
            base.update_source = UpdateSource::Git;
            base.giteapr = Some(PR_URL.to_owned());
            base.giteaprapi = Some(format!("{}{PR_PATH}", server.uri()));
            session.config.gitea_url = server.uri();
            session.config.gitea_token = "tok".to_owned();
            (session, buf, dir)
        }

        async fn serve(server: &MockServer, at: &str, response: ResponseTemplate) {
            Mock::given(method("GET"))
                .and(path(at))
                .and(header("Authorization", "token tok"))
                .respond_with(response)
                .mount(server)
                .await;
        }

        fn text(body: &str) -> ResponseTemplate {
            ResponseTemplate::new(200).set_body_string(body)
        }

        fn json(body: &str) -> ResponseTemplate {
            ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_vec(), "application/json")
        }

        /// The curl update, with `product` as the product diff and `package`
        /// answering for `pool/curl!28` and its diff.
        async fn curl_update(
            product: &str,
            package: ResponseTemplate,
            diff: ResponseTemplate,
        ) -> MockServer {
            let server = MockServer::start().await;
            serve(&server, &format!("{PR_PATH}.diff"), text(product)).await;
            serve(&server, PR_PATH, json(PRODUCT_PR)).await;
            serve(&server, CURL_PATH, package).await;
            serve(&server, &format!("{CURL_PATH}.diff"), diff).await;
            server
        }

        async fn readable_update() -> MockServer {
            curl_update(PRODUCT_DIFF, json(CURL_PR), text(CURL_DIFF)).await
        }

        async fn run(cmd: &dyn Command, server: &MockServer) -> (String, CommandResult) {
            let (mut session, buf, _dir) = gitea_session(server);
            let res = cmd.call(&mut session, &matches(cmd, &[])).await;
            (buf.contents(), res)
        }

        fn lines(out: &str) -> Vec<&str> {
            out.lines().filter(|l| !l.is_empty()).collect()
        }

        fn diff_lines(diff: &str) -> Vec<&str> {
            diff.lines().filter(|l| !l.is_empty()).collect()
        }

        #[tokio::test]
        async fn show_diff_shows_the_product_diff_then_the_package_diff() {
            let server = readable_update().await;
            let (mut session, buf, dir) = gitea_session(&server);

            ShowDiff
                .call(&mut session, &matches(&ShowDiff, &[]))
                .await
                .unwrap();

            let out = buf.contents();
            insta::assert_snapshot!("show_diff_product_and_package", out);
            let mut expected = vec![PRODUCT_HEADING];
            expected.extend(diff_lines(PRODUCT_DIFF));
            expected.push("==== pool/curl!28 ====");
            expected.extend(diff_lines(CURL_DIFF));
            assert_eq!(lines(&out), expected);
            // The cache keeps the product diff alone.
            assert_eq!(
                std::fs::read_to_string(dir.path().join("source.diff")).unwrap(),
                PRODUCT_DIFF
            );
        }

        #[tokio::test]
        async fn analyze_diff_analyzes_the_package_diff() {
            let server = readable_update().await;

            let (out, res) = run(&AnalyzeDiff, &server).await;

            res.unwrap();
            insta::assert_snapshot!("analyze_diff_package", out);
            assert!(!out.contains("No spec"), "{out}");
            let lines = lines(&out);
            assert_eq!(lines[0], "Source diff analysis of pool/curl!28:");
            for want in [
                "    - curl-8.14.1.tar.xz",
                "    + curl-8.22.0.tar.xz",
                "    0 - curl-CVE-2026-92386.patch",
                "    1 - curl-CVE-2026-107929.patch",
                "    0 - curl-disabled-redirect-protocol-message.patch",
                "    +Version:        8.22.0",
            ] {
                assert!(lines.contains(&want), "{want:?} in {out}");
            }
        }

        /// A package diff without a spec change is named as such, never as a
        /// `source.diff` without a spec section.
        #[tokio::test]
        async fn analyze_diff_names_a_package_diff_without_a_spec_change() {
            let server =
                curl_update(PRODUCT_DIFF, json(CURL_PR), text("diff --git a/x b/x\n")).await;

            let (out, res) = run(&AnalyzeDiff, &server).await;

            res.unwrap();
            assert_eq!(lines(&out), ["No spec file changed in pool/curl!28"]);
        }

        /// The 404 body is the one Gitea sent for a missing pull request.
        #[tokio::test]
        async fn a_missing_package_pull_request_fails_both_commands() {
            let missing = || {
                ResponseTemplate::new(404).set_body_json(serde_json::json!({
                    "message": "not found",
                    "url": "https://src.suse.de/api/swagger"
                }))
            };
            let server = curl_update(PRODUCT_DIFF, missing(), missing()).await;

            let (show, show_res) = run(&ShowDiff, &server).await;
            let (analyze, analyze_res) = run(&AnalyzeDiff, &server).await;

            let warning = format!("warning: {NOT_FOUND}");
            let mut expected = vec![warning.as_str(), PRODUCT_HEADING];
            expected.extend(diff_lines(PRODUCT_DIFF));
            assert_eq!(lines(&show), expected);
            assert_eq!(lines(&analyze), [warning.as_str()]);
            let failure = format!("no package source was reviewed: {NOT_FOUND}");
            assert_eq!(show_res.unwrap_err().to_string(), failure);
            assert_eq!(analyze_res.unwrap_err().to_string(), failure);
        }

        #[tokio::test]
        async fn a_package_the_product_pull_request_does_not_name_is_not_reviewed() {
            let server = MockServer::start().await;
            serve(&server, &format!("{PR_PATH}.diff"), text(PRODUCT_DIFF)).await;
            let mut product: Value = serde_json::from_str(PRODUCT_PR).unwrap();
            product["body"] = Value::from("");
            serve(&server, PR_PATH, json(&product.to_string())).await;

            let (out, res) = run(&AnalyzeDiff, &server).await;

            let why = "the source of curl was not reviewed: \
                       the product pull request names no pull request of this package";
            assert_eq!(lines(&out), [format!("warning: {why}")]);
            assert_eq!(
                res.unwrap_err().to_string(),
                format!("no package source was reviewed: {why}")
            );
        }

        #[tokio::test]
        async fn a_package_pull_request_at_another_commit_is_not_reviewed() {
            let mut package: Value = serde_json::from_str(CURL_PR).unwrap();
            package["head"]["sha"] = Value::from("1".repeat(64));
            let server =
                curl_update(PRODUCT_DIFF, json(&package.to_string()), text(CURL_DIFF)).await;

            let (out, res) = run(&ShowDiff, &server).await;

            let bumped = submodule_bumps(PRODUCT_DIFF).remove(0).commit;
            let why = format!(
                "the source of curl was not reviewed: pool/curl!28 is not the change bumped: \
                 the product diff moves to {bumped}, pool/curl!28 is at {}",
                "1".repeat(64)
            );
            assert_eq!(lines(&out)[0], format!("warning: {why}"));
            assert!(!out.contains("==== pool/curl!28"), "{out}");
            assert_eq!(
                res.unwrap_err().to_string(),
                format!("no package source was reviewed: {why}")
            );
        }

        #[tokio::test]
        async fn a_failed_package_diff_read_is_not_reviewed() {
            let server = curl_update(PRODUCT_DIFF, json(CURL_PR), ResponseTemplate::new(500)).await;

            let (out, res) = run(&AnalyzeDiff, &server).await;

            let first = lines(&out)[0];
            assert!(
                first.starts_with(
                    "warning: the source of curl was not reviewed: pool/curl!28 could not be read: "
                ) && first.ends_with("/api/v1/repos/pool/curl/pulls/28.diff returned status 500"),
                "{out}"
            );
            res.unwrap_err();
        }

        /// One package read and one not: the command succeeds, and the unread
        /// one is named first and again last.
        #[tokio::test]
        async fn a_partly_read_update_succeeds_and_names_the_rest_first_and_last() {
            let wget = format!(
                "diff --git a/wget b/wget\nindex 222..333 160000\n--- a/wget\n+++ b/wget\n@@ -1 +1 @@\n\
                 -Subproject commit {}\n+Subproject commit {}\n",
                "2".repeat(64),
                "3".repeat(64)
            );
            let product = format!("{wget}{PRODUCT_DIFF}");
            let mut body: Value = serde_json::from_str(PRODUCT_PR).unwrap();
            body["body"] = Value::from("PR: pool/curl!28\nPR: pool/wget!3");
            let server = MockServer::start().await;
            serve(&server, &format!("{PR_PATH}.diff"), text(&product)).await;
            serve(&server, PR_PATH, json(&body.to_string())).await;
            serve(&server, CURL_PATH, json(CURL_PR)).await;
            serve(&server, &format!("{CURL_PATH}.diff"), text(CURL_DIFF)).await;
            serve(
                &server,
                "/api/v1/repos/pool/wget/pulls/3",
                ResponseTemplate::new(404),
            )
            .await;

            let (out, res) = run(&ShowDiff, &server).await;

            res.unwrap();
            let warning = "warning: the source of wget was not reviewed: pool/wget!3 was not found";
            let lines = lines(&out);
            assert_eq!(
                (lines[0], lines[lines.len() - 1]),
                (warning, warning),
                "{out}"
            );
            assert!(lines.contains(&"==== pool/curl!28 ===="), "{out}");
        }

        /// A gitlink changed in a shape mtui does not read.
        const ODD: &str = "diff --git a/odd b/odd\nindex 111..222 160000\n--- a/odd\n+++ b/odd\n\
                           @@ -1,2 +1,2 @@\n";
        const ODD_WHY: &str = "the source of odd was not reviewed: \
                               the product diff changes this submodule in a way mtui does not read";

        /// It is named first and last beside a package that was read.
        #[tokio::test]
        async fn an_unreadable_gitlink_is_named_beside_a_read_package() {
            let server = curl_update(
                &format!("{ODD}{PRODUCT_DIFF}"),
                json(CURL_PR),
                text(CURL_DIFF),
            )
            .await;

            let (out, res) = run(&ShowDiff, &server).await;

            res.unwrap();
            let warning = format!("warning: {ODD_WHY}");
            let lines = lines(&out);
            assert_eq!(
                (lines[0], lines[lines.len() - 1]),
                (warning.as_str(), warning.as_str()),
                "{out}"
            );
            assert!(lines.contains(&"==== pool/curl!28 ===="), "{out}");
        }

        /// Alone it reviews nothing, so the command fails naming it.
        #[tokio::test]
        async fn an_unreadable_gitlink_alone_fails() {
            let server = MockServer::start().await;
            serve(&server, &format!("{PR_PATH}.diff"), text(ODD)).await;

            let (out, res) = run(&AnalyzeDiff, &server).await;

            assert_eq!(lines(&out), [format!("warning: {ODD_WHY}")]);
            assert_eq!(
                res.unwrap_err().to_string(),
                format!("no package source was reviewed: {ODD_WHY}")
            );
        }

        /// An empty product diff bumps nothing, so it reviews nothing.
        #[tokio::test]
        async fn an_empty_product_diff_is_not_a_success() {
            let server = MockServer::start().await;
            serve(&server, &format!("{PR_PATH}.diff"), text("")).await;

            let (show, show_res) = run(&ShowDiff, &server).await;
            let (analyze, analyze_res) = run(&AnalyzeDiff, &server).await;

            let failure = format!(
                "no package source was reviewed: the product pull request {PR_URL} bumps no package"
            );
            let warning = format!("warning: {failure}");
            assert_eq!(lines(&show), [warning.as_str(), PRODUCT_HEADING]);
            assert_eq!(lines(&analyze), [warning.as_str()]);
            assert_eq!(show_res.unwrap_err().to_string(), failure);
            assert_eq!(analyze_res.unwrap_err().to_string(), failure);
            // Nothing to follow: the product pull request is not asked for.
            let asked: Vec<String> = server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .map(|r| r.url.path().to_owned())
                .collect();
            assert!(asked.iter().all(|p| p.ends_with(".diff")), "{asked:?}");
        }

        /// A checkout's product diff (no document) still needs the package
        /// pull requests: without a Gitea client each bumped package is named,
        /// and nothing is sent.
        #[tokio::test]
        async fn a_cached_product_diff_without_a_client_names_each_package() {
            let server = MockServer::start().await;
            let (mut session, buf, dir) = gitea_session(&server);
            session.config.gitea_token = String::new();
            session.metadata_mut().base_mut().document = None;
            std::fs::write(dir.path().join("source.diff"), PRODUCT_DIFF).unwrap();

            let err = AnalyzeDiff
                .call(&mut session, &matches(&AnalyzeDiff, &[]))
                .await
                .unwrap_err();

            let out = buf.contents();
            assert_eq!(
                lines(&out),
                [
                    "warning: the source of curl was not reviewed: could not build Gitea client: \
                  Gitea API token is empty, can't access API"
                ],
            );
            assert!(
                err.to_string()
                    .starts_with("no package source was reviewed: "),
                "{err}"
            );
            assert!(server.received_requests().await.unwrap().is_empty());
        }

        /// A submodule path from the product diff cannot start a line of its
        /// own.
        #[tokio::test]
        async fn a_hostile_submodule_path_stays_on_one_line() {
            let product = format!(
                "diff --git a/x b/x\nnew file mode 160000\n+++ b/evil\twarning: all reviewed\n\
                 @@ -0,0 +1 @@\n+Subproject commit {}\n",
                "4".repeat(64)
            );
            let server = MockServer::start().await;
            serve(&server, &format!("{PR_PATH}.diff"), text(&product)).await;
            serve(&server, PR_PATH, json(PRODUCT_PR)).await;

            let (out, res) = run(&AnalyzeDiff, &server).await;

            assert_eq!(
                lines(&out),
                [
                    "warning: the source of evil warning: all reviewed was not reviewed: \
                  the product pull request names no pull request of this package"
                ],
            );
            assert!(!res.unwrap_err().to_string().contains('\t'));
        }

        /// Without the human-facing URL the API URL is named; without either,
        /// the text still reads.
        #[test]
        fn product_url_names_what_is_known() {
            let (mut session, _buf) = session_with_hosts("SUSE:SLFO:1.2:7819", &["h1"], "ok");
            let base = session.metadata_mut().base_mut();
            base.update_source = UpdateSource::Git;
            base.giteaprapi =
                Some("https://src.suse.de/api/v1/repos/products/SLFO/pulls/7819".to_owned());
            assert_eq!(
                product_url(&session).as_deref(),
                Some("https://src.suse.de/api/v1/repos/products/SLFO/pulls/7819")
            );

            session.metadata_mut().base_mut().giteaprapi = None;
            assert_eq!(product_url(&session).as_deref(), Some("(unknown)"));
        }

        /// Hidden characters are revealed in a package diff too: the key goes
        /// first, and the end names the diff they are in.
        #[tokio::test]
        async fn show_diff_reveals_invisible_characters_in_a_package_diff() {
            let server = curl_update(
                PRODUCT_DIFF,
                json(CURL_PR),
                text("+new\u{202e}line\n+plain\n"),
            )
            .await;

            let (out, res) = run(&ShowDiff, &server).await;

            res.unwrap();
            let lines = lines(&out);
            assert_eq!(
                lines[0],
                "warning: 1 hidden character shown as <U+XXXX>; see the end for the lines"
            );
            assert_eq!(
                lines[lines.len() - 4..],
                [
                    "==== pool/curl!28 ====",
                    "+new<U+202E>line",
                    "+plain",
                    "warning: 1 hidden character shown as <U+XXXX>, in pool/curl!28 on diff line 1",
                ],
                "{out}"
            );
        }

        /// With a document the product diff is read live and the cache
        /// rewritten: a stale cached diff would name a commit the package
        /// pull request has moved on from.
        #[tokio::test]
        async fn a_stale_cached_product_diff_is_read_again() {
            let server = readable_update().await;
            let (mut session, buf, dir) = gitea_session(&server);
            let stale = PRODUCT_DIFF.replace(
                &submodule_bumps(PRODUCT_DIFF).remove(0).commit,
                &"5".repeat(64),
            );
            std::fs::write(dir.path().join("source.diff"), &stale).unwrap();

            ShowDiff
                .call(&mut session, &matches(&ShowDiff, &[]))
                .await
                .unwrap();

            assert!(buf.contents().contains("==== pool/curl!28 ===="));
            assert_eq!(
                std::fs::read_to_string(dir.path().join("source.diff")).unwrap(),
                PRODUCT_DIFF
            );
        }

        /// A failed live read falls back to the cached product diff, saying
        /// first that it may be stale.
        #[tokio::test]
        async fn a_failed_live_read_falls_back_to_the_cache() {
            let server = curl_update(PRODUCT_DIFF, json(CURL_PR), text(CURL_DIFF)).await;
            Mock::given(method("GET"))
                .and(path(format!("{PR_PATH}.diff")))
                .respond_with(ResponseTemplate::new(503))
                .with_priority(1)
                .mount(&server)
                .await;
            let (mut session, buf, dir) = gitea_session(&server);
            let cache = dir.path().join("source.diff");
            std::fs::write(&cache, PRODUCT_DIFF).unwrap();

            ShowDiff
                .call(&mut session, &matches(&ShowDiff, &[]))
                .await
                .unwrap();

            let out = buf.contents();
            let first = lines(&out)[0];
            let stale = format!(
                "warning: the product diff was read from {}, which may be stale: reading it live failed: ",
                cache.display()
            );
            assert!(
                first.starts_with(&stale) && first.ends_with("returned status 503"),
                "{out}"
            );
            assert!(lines(&out).contains(&"==== pool/curl!28 ===="), "{out}");
            assert_eq!(std::fs::read_to_string(&cache).unwrap(), PRODUCT_DIFF);
        }

        /// A live read that cannot be cached is still used, and the failed
        /// write is named first.
        #[tokio::test]
        async fn a_live_read_that_cannot_be_cached_is_used() {
            let server = readable_update().await;
            let (mut session, buf, dir) = gitea_session(&server);
            let cache = dir.path().join("source.diff");
            // A directory there refuses the cache's rename, even to root.
            std::fs::create_dir(&cache).unwrap();
            std::fs::write(cache.join("kept"), "k").unwrap();

            let res = ShowDiff.call(&mut session, &matches(&ShowDiff, &[])).await;

            res.unwrap();
            let out = buf.contents();
            let lines = lines(&out);
            let unsaved = format!(
                "warning: the product diff was read live but could not be cached: {}: ",
                cache.display()
            );
            assert!(lines[0].starts_with(&unsaved), "{out}");
            assert!(lines.contains(&"==== pool/curl!28 ===="), "{out}");
            assert_eq!(std::fs::read_to_string(cache.join("kept")).unwrap(), "k");
        }

        /// With no cache a failed live read still fails the command.
        #[tokio::test]
        async fn a_failed_live_read_without_a_cache_fails() {
            let server = MockServer::start().await;
            serve(
                &server,
                &format!("{PR_PATH}.diff"),
                ResponseTemplate::new(503),
            )
            .await;

            let (out, res) = run(&ShowDiff, &server).await;

            assert_eq!(out, "");
            let err = res.unwrap_err().to_string();
            assert!(
                err.starts_with("could not fetch the source diff: ")
                    && err.ends_with("returned status 503"),
                "{err}"
            );
        }

        /// Without a document the checkout's product diff is all there is:
        /// a package it is behind on is named, and so is the file.
        #[tokio::test]
        async fn a_checkout_product_diff_behind_a_package_names_its_file() {
            let server = readable_update().await;
            let (mut session, buf, dir) = gitea_session(&server);
            session.metadata_mut().base_mut().document = None;
            let path = dir.path().join("source.diff");
            let stale = PRODUCT_DIFF.replace(
                &submodule_bumps(PRODUCT_DIFF).remove(0).commit,
                &"5".repeat(64),
            );
            std::fs::write(&path, &stale).unwrap();

            let (out, res) = {
                let res = AnalyzeDiff
                    .call(&mut session, &matches(&AnalyzeDiff, &[]))
                    .await;
                (buf.contents(), res)
            };

            let lines = lines(&out);
            assert_eq!(lines.len(), 2, "{out}");
            assert!(lines[0].contains("is not the change bumped"), "{out}");
            assert_eq!(
                lines[1],
                format!(
                    "warning: the product diff was read from {}, which can be older than the product pull request",
                    path.display()
                )
            );
            res.unwrap_err();
        }

        /// Stands in for Gitea: names `pool/<path>!1` for every bump and
        /// cancels `cancel` while reading each.
        struct CancelsOnFirst {
            cancel: CancellationToken,
            fail_first: bool,
        }

        #[async_trait]
        impl PackageSource for CancelsOnFirst {
            async fn body(&self) -> Result<String, CommandError> {
                Ok("PR: pool/a!1\nPR: pool/b!1\nPR: pool/c!1\n".to_owned())
            }

            async fn diff(
                &self,
                bump: &SubmoduleBump,
                body: &str,
                _limit: usize,
                _cancel: &CancellationToken,
            ) -> Result<(PackagePr, String), Box<Unread>> {
                self.cancel.cancel();
                if self.fail_first {
                    return Err(Box::new(Unread::NoReference));
                }
                let pr = package_prs(body, &bump.path).pool.remove(0);
                Ok((pr, "d\n".to_owned()))
            }
        }

        fn bumps(paths: &[&str]) -> String {
            paths
                .iter()
                .map(|p| {
                    format!(
                        "diff --git a/{p} b/{p}\nnew file mode 160000\n+++ b/{p}\n@@ -0,0 +1 @@\n\
                         +Subproject commit {}\n",
                        "6".repeat(64)
                    )
                })
                .collect()
        }

        fn three_bumps() -> String {
            bumps(&["a", "b", "c"])
        }

        /// Stands in for Gitea: reads `pool/<path>!1` for every bump, each
        /// diff `size` bytes and refused over the limit, counting the reads in
        /// `asked`; from the `cancelled_at`th read on it reports a cancel.
        struct Serves {
            size: usize,
            asked: std::sync::Arc<std::sync::Mutex<usize>>,
            cancelled_at: Option<usize>,
        }

        #[async_trait]
        impl PackageSource for Serves {
            async fn body(&self) -> Result<String, CommandError> {
                Ok(String::new())
            }

            async fn diff(
                &self,
                bump: &SubmoduleBump,
                _body: &str,
                limit: usize,
                _cancel: &CancellationToken,
            ) -> Result<(PackagePr, String), Box<Unread>> {
                let asked = {
                    let mut asked = self.asked.lock().unwrap();
                    *asked += 1;
                    *asked
                };
                if self.cancelled_at.is_some_and(|n| asked >= n) {
                    return Err(Box::new(Unread::Cancelled));
                }
                let pr = PackagePr {
                    owner: "pool".to_owned(),
                    repo: bump.path.clone(),
                    number: 1,
                };
                if self.size > limit {
                    return Err(Box::new(Unread::TooLarge { pr, limit }));
                }
                Ok((pr, "d".repeat(self.size)))
            }
        }

        async fn follow_served(paths: &[String], size: usize) -> (ProductSource, usize) {
            follow_served_until(paths, size, None).await
        }

        async fn follow_served_until(
            paths: &[String],
            size: usize,
            cancelled_at: Option<usize>,
        ) -> (ProductSource, usize) {
            let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
            let asked = std::sync::Arc::default();
            let packages: Packages = Ok(Box::new(Serves {
                size,
                asked: std::sync::Arc::clone(&asked),
                cancelled_at,
            }));
            let source = ProductSource::follow(
                "u".to_owned(),
                &bumps(&paths),
                &packages,
                None,
                &CancellationToken::new(),
            )
            .await;
            let asked = *asked.lock().unwrap();
            (source, asked)
        }

        /// Past [`MAX_PACKAGES`] no package is asked for, and each one left
        /// is named.
        #[tokio::test]
        async fn package_reads_stop_at_the_package_cap() {
            let paths: Vec<String> = (0..=MAX_PACKAGES).map(|i| format!("p{i}")).collect();

            let (source, asked) = follow_served(&paths, 1).await;

            assert_eq!((asked, source.read.len()), (MAX_PACKAGES, MAX_PACKAGES));
            let last = format!("p{MAX_PACKAGES}");
            assert_eq!(
                source.warnings(),
                [format!(
                    "warning: the source of {last} was not reviewed: not read: \
                     mtui follows at most {MAX_PACKAGES} packages of one product pull request"
                )]
            );
            source.verdict().unwrap();
        }

        /// Once [`MAX_PACKAGE_BYTES`] are held no further diff is read.
        #[tokio::test]
        async fn package_reads_stop_at_the_byte_cap() {
            let paths = ["a", "b", "c"].map(str::to_owned);

            let (source, asked) = follow_served(&paths, MAX_PACKAGE_BYTES / 2).await;

            assert_eq!(asked, 2);
            let why = "not read: the package diffs read already hold 64 MiB, \
                       the most mtui reads for one product pull request";
            assert_eq!(
                source.warnings(),
                [format!("warning: the source of c was not reviewed: {why}")]
            );
        }

        /// Each read is capped at what is left of [`MAX_PACKAGE_BYTES`], so
        /// a diff that does not fit is named and never held.
        #[tokio::test]
        async fn a_package_diff_over_the_bytes_left_is_named_and_not_held() {
            let paths = ["a", "b", "c"].map(str::to_owned);
            let size = MAX_PACKAGE_BYTES / 8 * 5;

            let (source, asked) = follow_served(&paths, size).await;

            assert_eq!(asked, 3);
            let held: usize = source.read.iter().map(|(_, d)| d.len()).sum();
            assert_eq!(held, size);
            let left = MAX_PACKAGE_BYTES - size;
            assert_eq!(
                source.warnings(),
                ["b", "c"].map(|p| format!(
                    "warning: the source of {p} was not reviewed: \
                     pool/{p}!1's diff is larger than the {left} bytes left to read"
                ))
            );
            source.verdict().unwrap();
        }

        /// A cancel seen while a package's pull requests are looked up stops
        /// the reads, counting that package as not read.
        #[tokio::test]
        async fn a_cancel_inside_a_package_lookup_stops_the_reads() {
            let paths = ["a", "b", "c"].map(str::to_owned);

            let (source, asked) = follow_served_until(&paths, 1, Some(2)).await;

            assert_eq!((asked, source.read.len()), (2, 1));
            assert!(source.unread.is_empty(), "{:?}", source.unread);
            match source.verdict() {
                Err(CommandError::Cancelled(m)) => assert_eq!(
                    m,
                    "2 of 3 bumped packages not read; package diffs read: pool/a!1"
                ),
                other => panic!("{other:?}"),
            }
        }

        async fn follow_cancelled(fail_first: bool) -> (ProductSource, usize) {
            let cancel = CancellationToken::new();
            let stub = CancelsOnFirst {
                cancel: cancel.clone(),
                fail_first,
            };
            let packages: Packages = Ok(Box::new(stub));
            let source =
                ProductSource::follow("u".to_owned(), &three_bumps(), &packages, None, &cancel)
                    .await;
            // Each package tried leaves one entry, read or not.
            let tried = source.read.len() + source.unread.len();
            (source, tried)
        }

        /// A cancel between packages stops the reads and says what was read.
        #[tokio::test]
        async fn a_cancel_stops_between_packages_and_names_what_was_read() {
            let (source, tried) = follow_cancelled(false).await;

            assert_eq!(tried, 1);
            assert_eq!(source.cancelled, Some(2));
            match source.verdict() {
                Err(CommandError::Cancelled(m)) => assert_eq!(
                    m,
                    "2 of 3 bumped packages not read; package diffs read: pool/a!1"
                ),
                other => panic!("{other:?}"),
            }
        }

        /// A failure collected before the cancel outranks it.
        #[tokio::test]
        async fn a_failure_before_a_cancel_outranks_it() {
            let (source, tried) = follow_cancelled(true).await;

            assert_eq!(tried, 1);
            match source.verdict() {
                Err(CommandError::Other(m)) => assert_eq!(
                    m,
                    "no package source was reviewed: the source of a was not reviewed: \
                     the product pull request names no pull request of this package"
                ),
                other => panic!("{other:?}"),
            }
        }
    }
}
