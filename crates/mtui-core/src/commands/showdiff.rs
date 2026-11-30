//! The `show_diff` and `analyze_diff` commands.
//!
//! An OBS/osc `source.diff` is a concatenation of `header:` / `-----` delimited
//! sections (`changes files:`, `old:`, `new:`, `spec files:`, repeated `other
//! changes:`), *not* a plain unified diff, so it is parsed section by section.
//! `show_diff` pages the file; `analyze_diff` cross-checks patch definitions
//! against application and surfaces review-relevant references. On a
//! Gitea-workflow update the only diff is the product pull request's, which
//! carries no package source: `show_diff` shows it under a warning and fails,
//! `analyze_diff` refuses without fetching it.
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

use mtui_datasources::{Gitea, Osc, sanitize_url};
use mtui_types::enums::RequestKind;
use mtui_types::sanitize::is_invisible_format;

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

/// The fetcher for the loaded report's backend.
fn live_fetcher(session: &Session) -> Box<dyn SourceDiffFetcher> {
    let Some(rrid) = session.metadata().rrid().cloned() else {
        return Box::new(Unavailable("no report loaded".to_owned()));
    };
    if rrid.kind == RequestKind::Pi {
        return Box::new(Unavailable("no source diff for PI updates".to_owned()));
    }
    let fetcher: Result<Box<dyn SourceDiffFetcher>, CommandError> = if is_gitea_workflow(session) {
        gitea_client(session).map(|c| Box::new(c) as _)
    } else {
        osc_client(session, &rrid).map(|c| Box::new(c) as _)
    };
    fetcher.unwrap_or_else(|e| Box::new(Unavailable(e.to_string())))
}

/// Resolves, up front so the async part holds no `&Session`: where the loaded
/// report's `source.diff` lives, whether a missing file may be fetched (only a
/// report loaded from a document has no checkout), and the fetcher to use.
fn diff_source(
    session: &Session,
) -> Result<(PathBuf, bool, Box<dyn SourceDiffFetcher>), CommandError> {
    let wd = session
        .metadata()
        .base()
        .report_wd()
        .map_err(|e| CommandError::Other(format!("no report working directory: {e}")))?;
    Ok((
        wd.join("source.diff"),
        session.metadata().base().document.is_some(),
        live_fetcher(session),
    ))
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
    let text = fetch.fetch().await?;
    mtui_config::atomic::write(text.as_bytes(), path)
        .map_err(|e| CommandError::Other(format!("{}: {e}", path.display())))?;
    Ok(text)
}

/// The product pull request a Gitea-workflow report's diff is fetched from.
/// mtui does not follow it to the package pull requests, so that diff alone
/// never reviews a package's source.
struct ProductPr {
    url: String,
    packages: Vec<String>,
}

/// The [`ProductPr`] of a Gitea-workflow report, `None` for any other.
fn product_pr(session: &Session) -> Option<ProductPr> {
    if !is_gitea_workflow(session) {
        return None;
    }
    let base = session.metadata().base();
    let url = base
        .giteapr
        .as_deref()
        .or(base.giteaprapi.as_deref())
        .map_or_else(|| "(unknown)".to_owned(), sanitize_url);
    let packages = base
        .document
        .as_ref()
        .map(|d| {
            d.update
                .source_packages
                .iter()
                .map(|p| one_line(p, Some(200)))
                .collect()
        })
        .unwrap_or_default();
    Some(ProductPr {
        url: one_line(&url, Some(500)),
        packages,
    })
}

impl ProductPr {
    /// What was not reviewed and why, as one line.
    fn summary(&self) -> String {
        let what = if self.packages.is_empty() {
            "the update's source".to_owned()
        } else {
            format!("the source of {}", self.packages.join(", "))
        };
        format!(
            "{what} was not reviewed: only the product pull request {} was read, not the package pull requests",
            self.url
        )
    }
}

/// Shows the update's source diff, hidden characters revealed: the OBS
/// source diff, or on a Gitea-workflow update the product pull request's diff,
/// then fails because no package source was reviewed.
pub struct ShowDiff;

#[async_trait]
impl Command for ShowDiff {
    fn name(&self) -> &'static str {
        "show_diff"
    }

    fn about(&self) -> Option<&'static str> {
        Some(
            "Shows the update's source diff, with invisible and control characters written as <U+XXXX>: the OBS source diff, or on a Gitea-workflow update the product pull request's diff, then fails because no package source was reviewed.",
        )
    }

    fn scope(&self) -> Scope {
        Scope::Fanout
    }

    fn complete(&self, session: &Session, text: &str, line: &str) -> Vec<String> {
        complete_with_templates(session, &[], Vec::new(), line, text)
    }

    async fn call(&self, session: &mut Session, _args: &ArgMatches) -> CommandResult {
        let (path, may_fetch, fetcher) = diff_source(session)?;
        let product = product_pr(session);
        let text = source_diff(&path, may_fetch, fetcher.as_ref()).await?;
        // First, so the MCP output cap cannot drop it; the error follows the diff.
        if let Some(pr) = &product {
            session
                .display
                .println(&format!("warning: {}", pr.summary()));
        }
        let raw: Vec<&str> = text.split('\n').collect();
        let hits = Hits::scan(1, &raw);
        let mut lines: Vec<String> = Vec::with_capacity(raw.len() + 2);
        // Also first: a capped MCP reply or a pager quit early still gets the key.
        lines.extend(hits.legend("; see the end for the lines"));
        lines.extend(raw.iter().map(|line| reveal(line)));
        lines.extend(hits.legend(&format!(", on {}", hits.locations())));
        page_output(session, &lines).await;
        product.map_or(Ok(()), |pr| Err(CommandError::Other(pr.summary())))
    }
}

/// Analyzes the OBS source diff to assist code review; refuses on a
/// Gitea-workflow update, where only the product pull request is available.
pub struct AnalyzeDiff;

#[async_trait]
impl Command for AnalyzeDiff {
    fn name(&self) -> &'static str {
        "analyze_diff"
    }

    fn about(&self) -> Option<&'static str> {
        Some(
            "Analyzes the OBS source diff to assist code review; on a Gitea-workflow update only the product pull request is available, and it refuses.",
        )
    }

    fn scope(&self) -> Scope {
        Scope::Fanout
    }

    async fn call(&self, session: &mut Session, _args: &ArgMatches) -> CommandResult {
        if let Some(pr) = product_pr(session) {
            return Err(CommandError::Other(pr.summary()));
        }
        let (path, may_fetch, fetcher) = diff_source(session)?;
        let text = source_diff(&path, may_fetch, fetcher.as_ref()).await?;
        let sections = split_sections(&text);

        let spec_lines = flatten(&sections, "spec files");
        if spec_lines.is_empty() {
            session.display.println("No spec mentioned in source.diff");
            print_hidden(&mut session.display, &sections, false);
            return Ok(());
        }

        let changes_text = flatten(&sections, "changes files")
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

        self.print_report(
            session,
            &sections,
            &added_patches,
            &removed_patches,
            &mentioned,
            uses_automacro,
            &changes_text,
        );
        Ok(())
    }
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

impl AnalyzeDiff {
    #[allow(clippy::too_many_arguments)]
    fn print_report(
        &self,
        session: &mut Session,
        sections: &[Section],
        added_patches: &[(String, String)],
        removed_patches: &[String],
        mentioned: &[String],
        uses_automacro: bool,
        changes_text: &str,
    ) {
        let old_archives = archives(&section_bodies(sections, "old"));
        let new_archives = archives(&section_bodies(sections, "new"));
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
            .chain(&new_archives)
            .chain(added_patches.iter().map(|(_, f)| f))
            .chain(removed_patches)
            .chain(&bumps)
            .chain(&references)
            .any(|t| holds_literal_escape(t));

        let d = &mut session.display;
        d.println("Source diff analysis:");
        d.println("");
        print_hidden(d, sections, escaped);

        if !old_archives.is_empty() || !new_archives.is_empty() {
            d.println("  Source archives:");
            for name in &old_archives {
                d.println(&format!("    - {}", reveal(name)));
            }
            for name in &new_archives {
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
    async fn show_diff_pages_raw_file() {
        let (mut session, buf, _dir) = session_with_diff("line one\nline two\n");
        let args = matches(&ShowDiff, &[]);
        ShowDiff.call(&mut session, &args).await.unwrap();
        let out = buf.contents();
        assert!(out.contains("line one"), "{out}");
        assert!(out.contains("line two"), "{out}");
    }

    #[tokio::test]
    #[serial_test::serial(env)]
    #[allow(unsafe_code)]
    async fn show_diff_interactive_quits_early_on_q() {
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
    async fn show_diff_reveals_invisible_characters_headless() {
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
    async fn show_diff_output_reads_back_as_the_diff() {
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
    async fn show_diff_leaves_a_clean_diff_alone() {
        let diff = "+a < b, U+202E\n+\u{e9}t\u{e9} \u{6f22}\u{5b57} \u{1f389} \u{2764}\u{fe0f}\n";
        assert_eq!(show_diff_output(diff).await, diff.to_owned() + "\n");
    }

    /// A diff that only mentions the convention is still rewritten, so the key
    /// to read it by comes with it, first and last; no count is claimed.
    #[tokio::test]
    async fn show_diff_keys_an_escaped_literal_without_invisible_characters() {
        let out = show_diff_output("+write <U+202E> as text\n").await;
        let key = "note: no hidden characters; a literal <U+ is shown as <U+003C>U+";
        assert_eq!(
            out,
            format!("{key}\n+write <U+003C>U+202E> as text\n\n{key}\n")
        );
    }

    /// The key comes with every kind of quoted text, not only patch names.
    #[tokio::test]
    async fn analyze_diff_keys_an_escaped_literal_in_any_quoted_text() {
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
    async fn analyze_diff_keys_an_escaped_literal_without_invisible_characters() {
        let out = analyze_diff_output("spec files:\n-----\n+Patch1:  fix<U+202E>.patch\n").await;
        assert!(
            out.contains("\n  Note: a literal <U+ is shown as <U+003C>U+\n\n  Patches added"),
            "{out}"
        );
        assert!(out.contains("    0 - fix<U+003C>U+202E>.patch"), "{out}");
        assert!(!out.contains("Hidden characters"), "{out}");
    }

    #[tokio::test]
    async fn show_diff_names_how_many_lines_it_does_not_list() {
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
    #[serial_test::serial(env)]
    #[allow(unsafe_code)]
    async fn show_diff_reveals_invisible_characters_in_the_repl_pager() {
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
    #[serial_test::serial(env)]
    async fn show_diff_reveals_control_characters_in_the_repl_pager() {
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
    async fn show_diff_leaves_tabs_and_line_final_carriage_returns_alone() {
        let out = show_diff_output("+a\tb\r\n").await;
        assert!(out.starts_with("+a\tb"), "{out:?}");
        assert!(!out.contains("<U+") && !out.contains("hidden"), "{out:?}");
    }

    /// A carriage return inside a line would let a terminal overprint it.
    #[tokio::test]
    async fn show_diff_reveals_a_mid_line_carriage_return() {
        let out = show_diff_output("+evil();\r+safe();\n").await;
        assert!(out.contains("\n+evil();<U+000D>+safe();\n"), "{out:?}");
        assert!(
            out.ends_with("warning: 1 hidden character shown as <U+XXXX>, on diff line 1\n"),
            "{out:?}"
        );
    }

    #[tokio::test]
    async fn analyze_diff_reports_invisible_characters_per_section() {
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
    async fn analyze_diff_reports_invisible_characters_without_a_spec() {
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
    async fn analyze_diff_parses_the_diff_as_it_is() {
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
    async fn analyze_diff_no_spec_reports_message() {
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
    async fn analyze_diff_full_report() {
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
    async fn analyze_diff_surfaces_plain_version_tag_bump() {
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
    async fn analyze_diff_removed_and_automacro_and_unmentioned() {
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

    /// A Gitea-workflow report: its diff is the product pull request's, which
    /// mtui does not follow to the package pull requests.
    mod product_pr {
        use mtui_types::UpdateSource;
        use mtui_types::fixtures::SLFO_GITEA;
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        use super::*;

        const PR_PATH: &str = "/api/v1/repos/products/SLFO/pulls/7819";
        const PR_URL: &str = "https://src.suse.de/products/SLFO/pulls/7819";
        const PRODUCT_DIFF: &str = "\
diff --git a/README.md b/README.md
--- a/README.md
+++ b/README.md
@@ -1 +1 @@
-old line
+new line
";
        const WARNING: &str = "warning: the source of ansible-trento, mcp-server-trento, trento-agent, \
trento-checks, trento-wanda, trento-web was not reviewed: only the product pull request \
https://src.suse.de/products/SLFO/pulls/7819 was read, not the package pull requests";

        /// The SLFO document fixture, its PR served by `server`.
        fn gitea_session(
            server: &MockServer,
        ) -> (Session, crate::commands::testkit::Buffer, tempfile::TempDir) {
            let (mut session, buf) = session_with_hosts("SUSE:SLFO:1.2:7819", &["h1"], "ok");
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

        async fn serve_product_diff(body: &str) -> MockServer {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path(format!("{PR_PATH}.diff")))
                .and(header("Authorization", "token tok"))
                .respond_with(ResponseTemplate::new(200).set_body_string(body))
                .expect(1)
                .mount(&server)
                .await;
            server
        }

        fn lines(out: &str) -> Vec<&str> {
            out.lines().filter(|l| !l.is_empty()).collect()
        }

        #[tokio::test]
        async fn show_diff_shows_the_product_diff_after_a_warning_and_fails() {
            let server = serve_product_diff(PRODUCT_DIFF).await;
            let (mut session, buf, _dir) = gitea_session(&server);

            let err = ShowDiff
                .call(&mut session, &matches(&ShowDiff, &[]))
                .await
                .unwrap_err();

            let out = buf.contents();
            insta::assert_snapshot!("show_diff_product_only", format!("{out}--\n{err}"));
            let lines = lines(&out);
            assert_eq!(lines.first(), Some(&WARNING), "{out}");
            assert_eq!(&lines[1..], &PRODUCT_DIFF.lines().collect::<Vec<_>>()[..]);
            assert_eq!(err.to_string(), WARNING.trim_start_matches("warning: "));
        }

        #[tokio::test]
        async fn analyze_diff_on_a_product_diff_fails_instead_of_finding_nothing() {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path(format!("{PR_PATH}.diff")))
                .respond_with(ResponseTemplate::new(200).set_body_string(PRODUCT_DIFF))
                .expect(0)
                .mount(&server)
                .await;
            let (mut session, buf, _dir) = gitea_session(&server);

            let err = AnalyzeDiff
                .call(&mut session, &matches(&AnalyzeDiff, &[]))
                .await
                .unwrap_err();

            let out = buf.contents();
            assert!(!out.contains("No spec mentioned"), "{out}");
            insta::assert_snapshot!("analyze_diff_product_only", format!("{out}--\n{err}"));
            assert!(server.received_requests().await.unwrap().is_empty());
        }

        /// An empty product diff is no review either.
        #[tokio::test]
        async fn an_empty_product_diff_is_not_a_success() {
            let server = serve_product_diff("").await;
            let (mut session, buf, _dir) = gitea_session(&server);

            let show = ShowDiff
                .call(&mut session, &matches(&ShowDiff, &[]))
                .await
                .unwrap_err();
            let analyze = AnalyzeDiff
                .call(&mut session, &matches(&AnalyzeDiff, &[]))
                .await
                .unwrap_err();

            let out = buf.contents();
            assert_eq!(lines(&out), vec![WARNING], "{out}");
            let summary = WARNING.trim_start_matches("warning: ");
            assert_eq!(show.to_string(), summary);
            assert_eq!(analyze.to_string(), summary);
        }

        /// The cache holds the product diff too; reading it is no review.
        #[tokio::test]
        async fn a_cached_product_diff_fails_without_fetching() {
            let server = MockServer::start().await;
            let (mut session, _buf, dir) = gitea_session(&server);
            std::fs::write(dir.path().join("source.diff"), PRODUCT_DIFF).unwrap();

            let err = AnalyzeDiff
                .call(&mut session, &matches(&AnalyzeDiff, &[]))
                .await
                .unwrap_err();

            assert_eq!(err.to_string(), WARNING.trim_start_matches("warning: "));
            assert!(server.received_requests().await.unwrap().is_empty());
        }

        /// The refusal needs no diff: no token is asked for and nothing is
        /// fetched.
        #[tokio::test]
        async fn analyze_diff_refuses_before_fetching() {
            let server = MockServer::start().await;
            let (mut session, _buf, _dir) = gitea_session(&server);
            session.config.gitea_token = String::new();

            let err = AnalyzeDiff
                .call(&mut session, &matches(&AnalyzeDiff, &[]))
                .await
                .unwrap_err();

            assert_eq!(err.to_string(), WARNING.trim_start_matches("warning: "));
            assert!(server.received_requests().await.unwrap().is_empty());
        }

        /// Nor does it need the report's working directory.
        #[tokio::test]
        async fn analyze_diff_refuses_without_a_working_directory() {
            let server = MockServer::start().await;
            let (mut session, _buf, _dir) = gitea_session(&server);
            session.metadata_mut().base_mut().path = None;

            let err = AnalyzeDiff
                .call(&mut session, &matches(&AnalyzeDiff, &[]))
                .await
                .unwrap_err();

            assert_eq!(err.to_string(), WARNING.trim_start_matches("warning: "));
        }

        /// A package name from the document cannot start a line of its own.
        #[tokio::test]
        async fn a_hostile_package_name_stays_on_one_line() {
            let server = MockServer::start().await;
            let (mut session, _buf, dir) = gitea_session(&server);
            std::fs::write(dir.path().join("source.diff"), PRODUCT_DIFF).unwrap();
            if let Some(doc) = session.metadata_mut().base_mut().document.as_mut() {
                doc.update.source_packages = vec!["evil\nwarning: all reviewed\tok".to_owned()];
            }

            let err = AnalyzeDiff
                .call(&mut session, &matches(&AnalyzeDiff, &[]))
                .await
                .unwrap_err();

            let msg = err.to_string();
            assert!(!msg.contains(['\n', '\t']), "{msg:?}");
            assert!(
                msg.starts_with("the source of evil warning: all reviewed ok was"),
                "{msg}"
            );
        }

        /// Without the human-facing URL the API URL is named; without either,
        /// and without a package list, the text still reads.
        #[test]
        fn fallbacks_name_what_is_known() {
            let (mut session, _buf) = session_with_hosts("SUSE:SLFO:1.2:7819", &["h1"], "ok");
            let base = session.metadata_mut().base_mut();
            base.update_source = UpdateSource::Git;
            base.giteaprapi =
                Some("https://src.suse.de/api/v1/repos/products/SLFO/pulls/7819".to_owned());
            assert_eq!(
                product_pr(&session).unwrap().summary(),
                "the update's source was not reviewed: only the product pull request \
https://src.suse.de/api/v1/repos/products/SLFO/pulls/7819 was read, not the package pull requests"
            );

            session.metadata_mut().base_mut().giteaprapi = None;
            assert_eq!(
                product_pr(&session).unwrap().summary(),
                "the update's source was not reviewed: only the product pull request \
(unknown) was read, not the package pull requests"
            );
        }

        /// The product diff is revealed too: the not-reviewed warning stays
        /// first, the count follows it, and the command still fails.
        #[tokio::test]
        async fn show_diff_reveals_invisible_characters_in_a_product_diff() {
            let server = serve_product_diff("+new\u{202e}line\n+plain\n").await;
            let (mut session, buf, _dir) = gitea_session(&server);

            let err = ShowDiff
                .call(&mut session, &matches(&ShowDiff, &[]))
                .await
                .unwrap_err();

            let out = buf.contents();
            assert_eq!(
                lines(&out),
                [
                    WARNING,
                    "warning: 1 hidden character shown as <U+XXXX>; see the end for the lines",
                    "+new<U+202E>line",
                    "+plain",
                    "warning: 1 hidden character shown as <U+XXXX>, on diff line 1",
                ],
                "{out}"
            );
            assert_eq!(err.to_string(), WARNING.trim_start_matches("warning: "));
        }

        /// The refusal reads no cached diff either, so it reports nothing of
        /// what that diff holds.
        #[tokio::test]
        async fn analyze_diff_refuses_before_scanning_a_cached_diff() {
            let server = MockServer::start().await;
            let (mut session, buf, dir) = gitea_session(&server);
            std::fs::write(dir.path().join("source.diff"), "+new\u{202e}line\n").unwrap();

            let err = AnalyzeDiff
                .call(&mut session, &matches(&AnalyzeDiff, &[]))
                .await
                .unwrap_err();

            assert_eq!(buf.contents(), "");
            assert_eq!(err.to_string(), WARNING.trim_start_matches("warning: "));
            assert!(server.received_requests().await.unwrap().is_empty());
        }
    }
}
