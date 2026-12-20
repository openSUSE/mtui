//! The `report_artifact_put` command: attach a reproducer to the report on
//! TeReGen.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use clap::{Arg, ArgMatches};
use mtui_datasources::teregen::{ArtifactStored, TeregenV2, UPLOADS_DIR};
use mtui_datasources::{MAX_API_BODY, sanitize_url};
use mtui_testreport::RESULTS_DIR;
use mtui_types::report_document::{IssueKey, ReportDocument};
use thiserror::Error;

use super::apicall::teregen_v2_writer;
use super::support::{complete_with_templates, note_minimal_upload, one_line, require_update};
use crate::command::{Command, OneTemplate, Scope};
use crate::error::{CommandError, CommandResult};
use crate::session::Session;

/// TeReGen's uploads are one flat directory, so `reproducers/<a>/<b>` is stored as `reproducers__<a>__<b>`.
pub(crate) const REPRODUCER_PREFIX: &str = "reproducers__";

/// What joins the components of a stored reproducer name.
const SEPARATOR: &str = "__";

/// The name standard, as refusals and findings quote it.
pub(crate) const STANDARD: &str = "reproducers/<bug>/<bug>-<kind>-<slug>[-<build>][-<arch>].<ext>";

const KINDS: [&str; 5] = ["repro", "input", "config", "capture", "patch"];
const BUILDS: [&str; 2] = ["released", "update"];
const ARCHES: [&str; 4] = ["x86_64", "aarch64", "ppc64le", "s390x"];

/// Why a name breaks the reproducer name standard. Each `Display` is one line.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ReproducerNameError {
    #[error("the name is empty")]
    Empty,
    #[error("the name is absolute; give it relative to reproducers/")]
    Absolute,
    #[error("the name has an empty, `.` or `..` component")]
    Traversal,
    #[error("the name contains `__`")]
    DoubleUnderscore,
    #[error(
        "the basename names no bug (bsc, boo or bnc and digits, or jsc or ijsc, the Jira key, \
         `_` and its number, such as jscPED_1234)"
    )]
    NoBug,
    #[error("no kind after the bug (repro, input, config, capture or patch)")]
    NoKind,
    #[error("the slug {0:?} may hold only a-z, 0-9 and `_`")]
    Slug(String),
    #[error(
        "{0:?} is neither a build (released, update) nor an arch (x86_64, aarch64, ppc64le, \
         s390x), or is out of order"
    )]
    Field(String),
    #[error("the extension is missing or is not dot-separated runs of letters and digits")]
    Extension,
    #[error("a capture names no build (released or update)")]
    CaptureWithoutBuild,
    #[error("only a capture names a build")]
    BuildNotCapture,
    #[error("the directory differs from the bug; use {bug}/{file}")]
    Directory { bug: String, file: String },
}

/// A name that follows the standard: the artifact it is `stored` as and the
/// `bug` it names.
#[derive(Debug, PartialEq, Eq)]
pub struct ReproducerName {
    pub stored: String,
    pub bug: String,
}

/// The fields of a name that follows the standard.
struct Parsed<'a> {
    bug: &'a str,
    kind: &'a str,
    slug: &'a str,
    ext: &'a str,
    file: &'a str,
}

/// Whether `field` is a bug as a file name spells it.
fn is_bug(field: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if let Some(n) = ["bsc", "boo", "bnc"]
        .iter()
        .find_map(|p| field.strip_prefix(p))
    {
        return digits(n);
    }
    let Some(jira) = field
        .strip_prefix("ijsc")
        .or_else(|| field.strip_prefix("jsc"))
    else {
        return false;
    };
    jira.split_once('_').is_some_and(|(key, n)| {
        key.starts_with(|c: char| c.is_ascii_uppercase())
            && key
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            && digits(n)
    })
}

/// The fields of the basename `file`; the first rule it breaks otherwise.
fn parse_basename(file: &str) -> Result<Parsed<'_>, ReproducerNameError> {
    use ReproducerNameError as E;
    let (stem, ext) = match file.split_once('.') {
        Some((stem, ext)) => (stem, Some(ext)),
        None => (file, None),
    };
    let mut fields = stem.split('-');
    let bug = fields.next().filter(|f| is_bug(f)).ok_or(E::NoBug)?;
    let kind = fields
        .next()
        .filter(|f| KINDS.contains(f))
        .ok_or(E::NoKind)?;
    let slug = fields.next().unwrap_or_default();
    if slug.is_empty()
        || !slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err(E::Slug(slug.to_owned()));
    }
    let (mut build, mut arch) = (None, None);
    for field in fields {
        if build.is_none() && arch.is_none() && BUILDS.contains(&field) {
            build = Some(field);
        } else if arch.is_none() && ARCHES.contains(&field) {
            arch = Some(field);
        } else {
            return Err(E::Field(field.to_owned()));
        }
    }
    let ext = ext
        .filter(|ext| {
            ext.split('.')
                .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric()))
        })
        .ok_or(E::Extension)?;
    match (kind == "capture", build.is_some()) {
        (true, false) => return Err(E::CaptureWithoutBuild),
        (false, true) => return Err(E::BuildNotCapture),
        _ => {}
    }
    Ok(Parsed {
        bug,
        kind,
        slug,
        ext,
        file,
    })
}

/// The fields of `name`, a path under `reproducers/` (which it may begin
/// with), checked rule by rule in the order the refusals name them.
fn parse(name: &str) -> Result<Parsed<'_>, ReproducerNameError> {
    if name.is_empty() {
        return Err(ReproducerNameError::Empty);
    }
    if name.starts_with('/') {
        return Err(ReproducerNameError::Absolute);
    }
    let parts: Vec<&str> = name
        .strip_prefix("reproducers/")
        .unwrap_or(name)
        .split('/')
        .collect();
    if parts.iter().any(|p| matches!(*p, "" | "." | "..")) {
        return Err(ReproducerNameError::Traversal);
    }
    if name.contains(SEPARATOR) {
        return Err(ReproducerNameError::DoubleUnderscore);
    }
    let file = parts.last().expect("split yields one part");
    let parsed = parse_basename(file)?;
    if parts.as_slice() != [parsed.bug, *file] {
        return Err(ReproducerNameError::Directory {
            bug: parsed.bug.to_owned(),
            file: (*file).to_owned(),
        });
    }
    Ok(parsed)
}

/// The artifact name and bug of the reproducer `name`, a path under
/// `reproducers/` (which it may begin with) that follows [`STANDARD`]. No
/// component can hold [`SEPARATOR`], so a stored name gives back its path.
///
/// # Errors
///
/// [`ReproducerNameError`]: the first rule of the standard `name` breaks.
pub fn reproducer_artifact_name(name: &str) -> Result<ReproducerName, ReproducerNameError> {
    let parsed = parse(name)?;
    Ok(ReproducerName {
        stored: format!(
            "{REPRODUCER_PREFIX}{}{SEPARATOR}{}",
            parsed.bug, parsed.file
        ),
        bug: parsed.bug.to_owned(),
    })
}

/// How a report's issue `key` is spelled in a file name: `bsc#1` is `bsc1`,
/// `jsc#PED-1234` is `jscPED_1234`.
pub(crate) fn file_id(key: &IssueKey) -> String {
    key.as_str().replace('#', "").replace('-', "_")
}

/// The [`file_id`] of every issue of `doc`, filed ones included.
pub(crate) fn report_bug_ids(doc: &ReportDocument) -> BTreeSet<String> {
    doc.issues
        .keys()
        .chain(doc.new_issues.iter().flatten().map(|n| &n.id))
        .map(file_id)
        .collect()
}

/// Why `bug` cannot carry a reproducer of the report whose ids are `ids`.
pub(crate) fn not_an_issue(bug: &str, ids: &BTreeSet<String>) -> String {
    const LISTED: usize = 8;
    let first: Vec<&str> = ids.iter().take(LISTED).map(String::as_str).collect();
    let list = match ids.len() {
        0 => "it has none".to_owned(),
        n if n > LISTED => format!("{} and {} more", first.join(", "), n - LISTED),
        _ => first.join(", "),
    };
    format!("{bug} is not an issue of this report ({list})")
}

/// What is wrong with a stored reproducer's name.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NameFault {
    /// It breaks a rule of the standard.
    Name(ReproducerNameError),
    /// It follows the standard, but its bug is not one of the report's.
    NotAnIssue(String),
}

/// What is wrong with the stored reproducer `stored` of the report whose
/// ids are `ids`, if anything.
pub(crate) fn stored_name_fault(stored: &str, ids: &BTreeSet<String>) -> Option<NameFault> {
    let name = stored
        .strip_prefix(REPRODUCER_PREFIX)?
        .replace(SEPARATOR, "/");
    match parse(&name) {
        Err(e) => Some(NameFault::Name(e)),
        Ok(p) if !ids.contains(p.bug) => Some(NameFault::NotAnIssue(p.bug.to_owned())),
        Ok(_) => None,
    }
}

/// The names a scratch run of a reproducer is shown by when `stored` are
/// attached: each basename, and `<slug>.<ext>` of each one but a capture
/// that follows the standard.
pub(crate) fn attached_names<'a>(stored: impl IntoIterator<Item = &'a str>) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for name in stored {
        if let Some(base) = reproducer_basename(name) {
            out.insert(base.to_owned());
        }
        let Some(path) = name.strip_prefix(REPRODUCER_PREFIX) else {
            continue;
        };
        if let Ok(p) = parse(&path.replace(SEPARATOR, "/"))
            && p.kind != "capture"
        {
            out.insert(format!("{}.{}", p.slug, p.ext));
        }
    }
    out
}

/// The basename of the file the artifact `stored` holds, if it is a
/// reproducer's.
#[must_use]
pub fn reproducer_basename(stored: &str) -> Option<&str> {
    stored
        .strip_prefix(REPRODUCER_PREFIX)
        .and_then(|rest| rest.rsplit(SEPARATOR).next())
        .filter(|base| !base.is_empty())
}

/// The stored names of the reproducers attached in `<report_wd>/results/`, where
/// this command keeps its local copy and from where `commit` uploads them.
///
/// # Errors
///
/// The [`std::io::Error`] of a directory that exists but cannot be read.
pub(crate) fn local_reproducers(report_wd: &Path) -> std::io::Result<BTreeSet<String>> {
    let entries = match std::fs::read_dir(report_wd.join(RESULTS_DIR)) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(e) => return Err(e),
    };
    let mut out = BTreeSet::new();
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        if let Some(name) = entry.file_name().to_str()
            && reproducer_basename(name).is_some()
        {
            out.insert(name.to_owned());
        }
    }
    Ok(out)
}

/// Uploads a file to the loaded report on TeReGen as a reproducer, under
/// `reproducers/`, and keeps a copy in the report's `results/` for `commit`.
pub struct ReportArtifactPut;

/// Where the uploaded bytes come from.
enum Source {
    Content(String),
    Host { host: String, path: String },
}

impl Source {
    fn of(args: &ArgMatches) -> Result<Self, CommandError> {
        let get = |id: &str| args.get_one::<String>(id).cloned();
        match (get("content"), get("host"), get("path")) {
            (Some(text), None, None) => Ok(Self::Content(text)),
            (None, Some(host), Some(path)) => Ok(Self::Host { host, path }),
            (None, None, None) => Err(CommandError::Other(
                "pass --content, or --host with --path".to_owned(),
            )),
            (Some(_), _, _) => Err(CommandError::Other(
                "pass either --content or --host with --path, not both".to_owned(),
            )),
            _ => Err(CommandError::Other(
                "--host and --path go together".to_owned(),
            )),
        }
    }
}

/// TeReGen's per-artifact cap, as the refusals name it.
fn artifact_cap() -> String {
    let mib = MAX_API_BODY / (1024 * 1024);
    format!("TeReGen's {MAX_API_BODY}-byte ({mib} MiB) artifact cap")
}

/// The refusal of `what` above `limit`; `size` is `None` when the file's
/// reported size cannot be trusted, as for `/dev/zero` or a `/proc` file.
fn too_large(what: &str, size: Option<u64>, limit: &str) -> CommandError {
    CommandError::Other(match size {
        Some(size) => format!("{what} is {size} bytes, above {limit}; nothing was uploaded"),
        None => format!("{what} is larger than {limit}; nothing was uploaded"),
    })
}

/// The cap on the bytes to upload and how a refusal names it: TeReGen's, or
/// from an MCP session `[mcp] max_input_bytes` when that is smaller.
fn read_cap(session: &Session) -> (usize, String) {
    let mcp = session.config.mcp_max_input_bytes;
    if !session.is_repl && mcp != 0 && mcp < MAX_API_BODY {
        (
            mcp,
            format!("the {mcp}-byte read cap ([mcp] max_input_bytes)"),
        )
    } else {
        (MAX_API_BODY, artifact_cap())
    }
}

/// The bytes of `path` on `host`, read as the MCP `get` tool reads them and
/// refused above [`read_cap`]. An MCP session needs the operator's opt-in.
async fn host_bytes(
    session: &mut Session,
    host: &str,
    path: &str,
) -> Result<Vec<u8>, CommandError> {
    if !session.is_repl && !session.config.report_artifact_put_host_mcp {
        return Err(CommandError::Other(
            "--host/--path from an MCP session needs [report] artifact_put_host_mcp = true in \
             the operator's configuration; pass --content instead; nothing was read"
                .to_owned(),
        ));
    }
    if !path.starts_with('/') {
        return Err(CommandError::Other(format!(
            "--path must be absolute: {}",
            one_line(path, None)
        )));
    }
    let (cap, limit) = read_cap(session);
    let targets = session.targets_mut();
    if !targets.contains(host) {
        return Err(CommandError::HostNotConnected(host.to_owned()));
    }
    let only = BTreeSet::from([host.to_owned()]);
    let mut read = targets
        .sftp_read_capped(Path::new(path), cap, Some(&only))
        .await;
    match read.remove(host) {
        None => Err(CommandError::Other(format!(
            "{host} is disabled; enable it or pass --content"
        ))),
        Some(Err(e)) => Err(CommandError::Other(format!(
            "cannot read {} on {host}: {}",
            one_line(path, None),
            one_line(&e, None)
        ))),
        Some(Ok(r)) if r.truncated => {
            let size = Some(r.size).filter(|size| *size > cap as u64);
            Err(too_large(&one_line(path, None), size, &limit))
        }
        Some(Ok(r)) => Ok(r.bytes),
    }
}

/// The bytes the arguments name: `--content`, or `--path` on `--host`.
async fn source_bytes(session: &mut Session, args: &ArgMatches) -> Result<Vec<u8>, CommandError> {
    match Source::of(args)? {
        Source::Content(text) => {
            let (cap, limit) = read_cap(session);
            if text.len() > cap {
                return Err(too_large("--content", Some(text.len() as u64), &limit));
            }
            Ok(text.into_bytes())
        }
        Source::Host { host, path } => host_bytes(session, &host, &path).await,
    }
}

#[async_trait]
impl Command for ReportArtifactPut {
    fn name(&self) -> &'static str {
        "report_artifact_put"
    }

    fn about(&self) -> Option<&'static str> {
        Some(
            "Attaches a reproducer file to the report on TeReGen, under reproducers/, at a URL \
             anyone can read without credentials.",
        )
    }

    fn scope(&self) -> Scope {
        Scope::Explicit
    }

    fn one_template(&self, _args: &ArgMatches) -> Option<OneTemplate> {
        Some(OneTemplate::Command("attaches to one report"))
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        cmd.arg(Arg::new("name").required(true).value_name("NAME").help(
            "<bug>/<bug>-<kind>-<slug>[-<build>][-<arch>].<ext> under reproducers/ (a leading \
             reproducers/ is optional), such as bsc1234567/bsc1234567-repro-probe.c, stored as \
             reproducers__bsc1234567__bsc1234567-repro-probe.c since TeReGen's uploads are one \
             flat directory. bug: one of the report's issues, as bsc, boo or bnc and digits, or \
             jsc or ijsc, the Jira key, `_` and its number (jscPED_1234); kind: repro, input, \
             config, capture or patch; slug: a-z, 0-9 and `_`; build: released or update, \
             required on a capture and refused on any other kind; arch: x86_64, aarch64, \
             ppc64le or s390x; ext: dot-separated letters and digits; no `__` anywhere. A \
             scratch run of /tmp/<slug>.<ext> counts as shown by any kind but a capture; one of \
             a script with `-` or upper case before its first dot, or with no dot, does not",
        ))
        .arg(Arg::new("host").long("host").value_name("HOST").help(
            "reference host to read the file from, with --path, over SFTP as `get` reads; \
                 from an MCP session only with [report] artifact_put_host_mcp = true",
        ))
        .arg(
            Arg::new("path")
                .long("path")
                .value_name("PATH")
                .help("absolute path of the file on --host"),
        )
        .arg(
            Arg::new("content")
                .long("content")
                .value_name("TEXT")
                .help("the file's text, instead of --host and --path"),
        )
    }

    fn complete(&self, session: &Session, text: &str, line: &str) -> Vec<String> {
        complete_with_templates(
            session,
            &[&["--host"], &["--path"], &["--content"]],
            session.targets().names(),
            line,
            text,
        )
    }

    async fn call(&self, session: &mut Session, args: &ArgMatches) -> CommandResult {
        let rrid = require_update(session)?;
        let name = args.get_one::<String>("name").expect("name is required");
        let ReproducerName { stored, bug } = reproducer_artifact_name(name).map_err(|e| {
            CommandError::Other(format!(
                "cannot attach {}: {e}; expected {STANDARD}",
                one_line(name, None)
            ))
        })?;
        let doc = session
            .metadata()
            .base()
            .document
            .as_ref()
            .ok_or(CommandError::NoDocument)?;
        let ids = report_bug_ids(doc);
        if !ids.contains(&bug) {
            return Err(CommandError::Other(format!(
                "cannot attach {}: {}; file the bug and add it under /new_issues first (`edit`, or report_new_issue_write)",
                one_line(name, None),
                not_an_issue(&bug, &ids)
            )));
        }
        let wd = session
            .metadata()
            .base()
            .report_wd()
            .map_err(|e| CommandError::Other(format!("no report working directory: {e}")))?;
        let bytes = source_bytes(session, args).await?;
        let client = teregen_v2_writer(session)?;
        let rrid = rrid.to_string();
        let attach = Attach {
            rrid: &rrid,
            name,
            stored: &stored,
            wd: &wd,
        };
        put(session, &client, &attach, bytes).await
    }
}

/// One reproducer to store: the caller's `name`, its `stored` artifact name,
/// the report it belongs to and that report's working directory.
struct Attach<'a> {
    rrid: &'a str,
    name: &'a str,
    stored: &'a str,
    wd: &'a Path,
}

/// A staged local copy, removed unless kept, also when the upload is dropped
/// by an abort: it may hold a file only root could read on the host.
struct Staged {
    path: PathBuf,
    armed: bool,
}

impl Staged {
    /// Removes it now, saying where it is left when it cannot be.
    fn discard(mut self) -> String {
        self.armed = false;
        match std::fs::remove_file(&self.path) {
            Ok(()) => String::new(),
            Err(e) => format!("; {} is left: {e}", self.path.display()),
        }
    }

    /// It was moved where it is kept.
    fn kept(mut self) {
        self.armed = false;
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Uploads `bytes`, moves the local copy `commit` uploads again into
/// `results/`, then prints the URL first. The copy is staged beside
/// `results/` and renamed only after the upload, so a refused re-upload
/// leaves an earlier copy as it was. Tests inject `client`.
async fn put(
    session: &mut Session,
    client: &TeregenV2,
    attach: &Attach<'_>,
    bytes: Vec<u8>,
) -> CommandResult {
    let Attach {
        rrid,
        name,
        stored,
        wd,
    } = *attach;
    if session.cancel_requested() {
        return Err(CommandError::Cancelled(
            "report_artifact_put stopped before the upload; nothing was sent".to_owned(),
        ));
    }
    let size = bytes.len();
    // Outside `results/`, so `commit` never collects a leftover.
    let staged = Staged {
        path: wd.join(format!("{stored}.part")),
        armed: true,
    };
    // A failed write may leave part of the file, which the guard removes.
    std::fs::write(&staged.path, &bytes).map_err(|e| {
        CommandError::Other(format!(
            "cannot keep the local copy {}: {e}; nothing was uploaded",
            staged.path.display()
        ))
    })?;
    let state = match client.upload_artifact(rrid, stored, bytes).await {
        Ok(state) => state,
        Err(e) => {
            return Err(CommandError::Other(format!(
                "cannot upload {stored}: {}{}",
                one_line(&e.to_string(), None),
                staged.discard()
            )));
        }
    };
    let url = sanitize_url(&client.artifact_url(rrid, UPLOADS_DIR, stored));
    let local: PathBuf = wd.join(RESULTS_DIR).join(stored);
    if let Err(e) = std::fs::create_dir_all(wd.join(RESULTS_DIR))
        .and_then(|()| std::fs::rename(&staged.path, &local))
    {
        note_minimal_upload(session);
        return Err(CommandError::Other(format!(
            "stored on TeReGen at {url}, but the local copy {} was not kept: {e}{}",
            local.display(),
            staged.discard()
        )));
    }
    staged.kept();
    session.display.println(&url);
    let state = match state {
        ArtifactStored::Created => "new",
        ArtifactStored::Replaced => "replaced",
    };
    session.display.println(&format!(
        "{}: stored as {stored} ({size} bytes, {state})",
        one_line(name, None)
    ));
    note_minimal_upload(session);
    Ok(())
}

#[cfg(test)]
mod tests {
    use mtui_hosts::{MockConnection, Target};
    use mtui_types::enums::TargetState;
    use wiremock::matchers::{method, path as wpath};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::commands::testkit::teregen::{
        mount_auth_success, set_bare_report_wd, store_path, teregen_v2_client, write_oscrc,
    };
    use crate::commands::testkit::{Buffer, NoOscrc, matches, session_with_targets};

    const RRID: &str = "SUSE:Maintenance:1:1";
    const NAME: &str = "bsc1234567/bsc1234567-repro-probe.c";
    const STORED: &str = "reproducers__bsc1234567__bsc1234567-repro-probe.c";

    use ReproducerNameError as E;

    /// What `reproducer_artifact_name` makes of `name` under `reproducers/`.
    fn under(name: &str) -> Result<String, ReproducerNameError> {
        reproducer_artifact_name(&format!("reproducers/{name}")).map(|n| n.stored)
    }

    /// The issue's nine examples. Mutations caught: each rule dropped.
    #[test]
    fn the_nine_names_of_the_standard() {
        assert_eq!(
            reproducer_artifact_name("reproducers/bsc1294213/bsc1294213-repro-libass_render.c"),
            Ok(ReproducerName {
                stored: "reproducers__bsc1294213__bsc1294213-repro-libass_render.c".to_owned(),
                bug: "bsc1294213".to_owned(),
            })
        );
        for name in [
            "bsc1294213/bsc1294213-config-fonts.conf",
            "bsc1294213/bsc1294213-capture-render_valgrind-update-x86_64.txt",
            "bsc1294213/bsc1294213-capture-render_valgrind-released-x86_64.txt",
        ] {
            assert_eq!(
                under(name),
                Ok(format!("reproducers__{}", name.replace('/', "__"))),
                "{name}"
            );
        }
        for (name, want) in [
            ("bsc1294213/render.c", E::NoBug),
            ("bsc1294213/bsc1294213-render.c", E::NoKind),
            (
                "bsc1294213/bsc1294213-capture-render-x86_64.txt",
                E::CaptureWithoutBuild,
            ),
            (
                "bsc1294214/bsc1294213-repro-x.c",
                E::Directory {
                    bug: "bsc1294213".to_owned(),
                    file: "bsc1294213-repro-x.c".to_owned(),
                },
            ),
            ("bsc1294213/bsc1294213-repro-x__y.c", E::DoubleUnderscore),
        ] {
            assert_eq!(under(name), Err(want), "{name}");
        }
    }

    /// The edges of each rule, and the path checks before them. Mutations
    /// caught: a build on any kind, an arch before a build, a field the
    /// grammar lacks, an upper-case slug, an empty extension segment, a
    /// directory beside the bug's, a Jira key without its `_`.
    #[test]
    fn the_edges_of_the_standard() {
        let b = "bsc1/bsc1";
        let dir = |file: &str| E::Directory {
            bug: "bsc1".to_owned(),
            file: file.to_owned(),
        };
        for name in [
            "jscPED_1234/jscPED_1234-patch-fix.diff",
            "ijscABC2_7/ijscABC2_7-input-crafted.bin",
            "boo2/boo2-repro-update.c",
            "bnc3/bnc3-repro-x.tar.gz",
            "bsc1/bsc1-repro-start.S",
            "bsc1/bsc1-repro-main.C",
            "bsc1/bsc1-repro-x-s390x.c",
            "bsc1/bsc1-capture-x-update.txt",
        ] {
            assert!(under(name).is_ok(), "{name}: {:?}", under(name));
        }
        assert_eq!(
            reproducer_artifact_name(NAME).map(|n| n.stored).as_deref(),
            Ok(STORED),
            "the prefix is optional"
        );
        let field = |f: &str| E::Field(f.to_owned());
        for (name, want) in [
            ("".to_owned(), E::Empty),
            ("/tmp/probe.c".to_owned(), E::Absolute),
            ("a/../b".to_owned(), E::Traversal),
            ("bsc1//bsc1-repro-x.c".to_owned(), E::Traversal),
            ("./a".to_owned(), E::Traversal),
            ("a/".to_owned(), E::Traversal),
            (format!("{b}-repro-x-update.c"), E::BuildNotCapture),
            (format!("{b}-capture-x-x86_64-update.txt"), field("update")),
            (format!("{b}-capture-x-update-update.txt"), field("update")),
            (format!("{b}-repro-x-y.c"), field("y")),
            (format!("{b}-repro-X.c"), E::Slug("X".to_owned())),
            (format!("{b}-repro.c"), E::Slug(String::new())),
            (format!("{b}-repro-x"), E::Extension),
            (format!("{b}-repro-x..c"), E::Extension),
            (format!("{b}-repro-x.c."), E::Extension),
            (format!("{b}-repro-x.c d"), E::Extension),
            ("bsc1-repro-x.c".to_owned(), dir("bsc1-repro-x.c")),
            ("a/bsc1/bsc1-repro-x.c".to_owned(), dir("bsc1-repro-x.c")),
            ("bsc#1/bsc1-repro-x.c".to_owned(), dir("bsc1-repro-x.c")),
            ("jscPED1234/jscPED1234-patch-fix.diff".to_owned(), E::NoBug),
            ("ijscPED1/ijscPED1-repro-x.c".to_owned(), E::NoBug),
            ("BSC1/BSC1-repro-x.c".to_owned(), E::NoBug),
            ("bsc0x/bsc0x-repro-x.c".to_owned(), E::NoBug),
            ("jscped_1/jscped_1-repro-x.c".to_owned(), E::NoBug),
            ("jsc1A_1/jsc1A_1-repro-x.c".to_owned(), E::NoBug),
            ("jscA_/jscA_-repro-x.c".to_owned(), E::NoBug),
            ("bsc1/bsc1-Repro-x.c".to_owned(), E::NoKind),
        ] {
            assert_eq!(
                reproducer_artifact_name(&name).map(|n| n.stored),
                Err(want),
                "{name}"
            );
        }
        assert_eq!(reproducer_artifact_name("reproducers/"), Err(E::Traversal));
    }

    /// The parser accepts exactly what the published regex matches, holding
    /// no `__`, with a build exactly on a capture. Mutation caught: the
    /// parser and the grammar drifting apart.
    #[test]
    fn the_parser_agrees_with_the_published_grammar() {
        let grammar = regex::Regex::new(
            r"^((bsc|boo|bnc)\d+|i?jsc[A-Z][A-Z0-9]*_\d+)-(repro|input|config|capture|patch)-([a-z0-9_]+)(-(released|update))?(-(x86_64|aarch64|ppc64le|s390x))?\.[A-Za-z0-9]+(\.[A-Za-z0-9]+)*$",
        )
        .unwrap();
        let mut corpus: Vec<String> = [
            "libass_render.c",
            "render.c",
            "bsc1294213-render.c",
            "bsc1294213-repro-x__y.c",
            "jscPED_1234-patch-fix.diff",
            "jscPED1234-patch-fix.diff",
            "ijscABC2_7-repro-x.c",
            "ijscPED1-repro-x.c",
            "BSC1-repro-x.c",
            "bsc1-repro-X.c",
            "bsc1-repro-x",
            "bsc1-repro-x.C",
            "bsc1-repro-x.S",
            "bsc1-repro-x..c",
            "bsc1-repro-x.c.",
            "bsc1-repro-x.tar.gz",
            "bsc1-repro-update.c",
            "bsc1-repro-x-y.c",
            "bsc1-repro.c",
        ]
        .map(str::to_owned)
        .to_vec();
        for kind in KINDS.iter().chain(&["bogus"]) {
            for build in ["", "-released", "-update", "-other"] {
                for arch in ["", "-x86_64", "-s390x", "-i586"] {
                    for (b, a) in [(build, arch), (arch, build)] {
                        corpus.push(format!("bsc1294213-{kind}-x_1{b}{a}.txt"));
                    }
                }
            }
        }
        for file in &corpus {
            let bug = file.split('-').next().unwrap();
            let p = reproducer_artifact_name(&format!("{bug}/{file}"));
            let want = grammar.captures(file).is_some_and(|c| {
                !file.contains("__") && (&c[3] == "capture") == c.get(6).is_some()
            });
            assert_eq!(p.is_ok(), want, "{file}: {:?}", p.err());
        }
    }

    /// The stored name gives back the file's own basename, and only for a
    /// reproducer. Mutation caught: taking the first component, or any name.
    #[test]
    fn a_stored_name_gives_back_its_basename() {
        for name in [NAME, "jscPED_1/jscPED_1-repro-x_1.tar.gz"] {
            let stored = reproducer_artifact_name(name).unwrap().stored;
            let base = name.rsplit('/').next().unwrap();
            assert_eq!(reproducer_basename(&stored), Some(base), "{stored}");
        }
        for other in ["probe.c", "h1.log", "reproducers__", "reproducers_x"] {
            assert_eq!(reproducer_basename(other), None, "{other}");
        }
    }

    /// A run of `<slug>.<ext>` is shown by an attachment of any kind but a
    /// capture. Mutations caught: aliasing captures, or no alias at all.
    #[test]
    fn a_scratch_run_is_shown_by_its_slug_and_extension() {
        let names = |stored: &[&str]| attached_names(stored.iter().copied());
        assert_eq!(
            names(&["reproducers__bsc1234567__bsc1234567-repro-chain.c"]),
            BTreeSet::from(["bsc1234567-repro-chain.c".to_owned(), "chain.c".to_owned()])
        );
        assert_eq!(
            names(&["reproducers__bsc1234567__bsc1234567-capture-chain-update.c"]),
            BTreeSet::from(["bsc1234567-capture-chain-update.c".to_owned()])
        );
        assert_eq!(
            names(&["reproducers__probe.c", "reproducers__a__x-y.c"]),
            BTreeSet::from(["probe.c".to_owned(), "x-y.c".to_owned()])
        );
    }

    /// A report's ids as file names spell them. Mutation caught: keeping the
    /// Jira key's `-`, or dropping the filed issues.
    #[test]
    fn the_ids_are_the_report_issues_as_file_names_spell_them() {
        let mut doc: ReportDocument = mtui_types::fixtures::MAXIMAL.parse().unwrap();
        doc.new_issues = Some(vec![mtui_types::report_document::NewIssue {
            id: "ijsc#ABC2-7".parse().unwrap(),
            title: "t".to_owned(),
            comment: None,
        }]);
        assert_eq!(
            report_bug_ids(&doc),
            BTreeSet::from(["bsc1234567".to_owned(), "ijscABC2_7".to_owned()])
        );
        let key: IssueKey = "jsc#PED-1234".parse().unwrap();
        assert_eq!(file_id(&key), "jscPED_1234");
        let many: BTreeSet<String> = (1..=10).map(|n| format!("bsc{n}")).collect();
        assert_eq!(
            not_an_issue("bsc99", &many),
            "bsc99 is not an issue of this report (bsc1, bsc10, bsc2, bsc3, bsc4, bsc5, bsc6, \
             bsc7 and 2 more)"
        );
        assert_eq!(
            not_an_issue("bsc99", &BTreeSet::new()),
            "bsc99 is not an issue of this report (it has none)"
        );
    }

    /// Only regular `reproducers__` files in `results/` count; a missing
    /// directory is none. Mutation caught: counting a directory or another
    /// file.
    #[test]
    fn local_reproducers_are_the_prefixed_files_in_results() {
        let wd = tempfile::tempdir().unwrap();
        assert_eq!(local_reproducers(wd.path()).unwrap(), BTreeSet::new());
        let results = wd.path().join("results");
        std::fs::create_dir_all(results.join("reproducers__dir")).unwrap();
        std::fs::write(results.join(STORED), "x").unwrap();
        std::fs::write(results.join("h1.log"), "x").unwrap();
        assert_eq!(
            local_reproducers(wd.path()).unwrap(),
            BTreeSet::from([STORED.to_owned()])
        );
    }

    /// A REPL session whose one host is `h1`; tests of an MCP session clear
    /// `is_repl`.
    fn host_session(conn: MockConnection, state: TargetState) -> (Session, Buffer) {
        let target = Target::with_connection("h1", state, Box::new(conn));
        let (mut s, buf) = session_with_targets(RRID, vec![target]);
        s.is_repl = true;
        (s, buf)
    }

    /// From an MCP session a host's file needs the operator's opt-in, refused
    /// before any read; `--content` and the REPL need none. Mutation caught:
    /// dropping the check, or reading before it.
    #[tokio::test]
    async fn an_mcp_session_needs_the_opt_in_for_a_host_file() {
        let host = ["--host", "h1", "--path", "/tmp/probe.c"];
        for (repl, key, allowed) in [
            (false, false, false),
            (false, true, true),
            (true, false, true),
        ] {
            let conn = MockConnection::new("h1").with_file("/tmp/probe.c", b"x".to_vec());
            let ops = conn.clone();
            let (mut s, _buf) = host_session(conn, TargetState::Enabled);
            s.is_repl = repl;
            s.config.report_artifact_put_host_mcp = key;
            let got = bytes_of(&mut s, &host).await;
            if allowed {
                assert_eq!(got.unwrap(), b"x", "repl {repl}, key {key}");
            } else {
                assert_eq!(
                    got.unwrap_err().to_string(),
                    "--host/--path from an MCP session needs [report] artifact_put_host_mcp = \
                     true in the operator's configuration; pass --content instead; nothing was \
                     read"
                );
                assert!(ops.sftp_ops().is_empty(), "{:?}", ops.sftp_ops());
                assert_eq!(bytes_of(&mut s, &["--content", "x"]).await.unwrap(), b"x");
            }
        }
    }

    /// From an MCP session the host read and `--content` are also capped by
    /// `[mcp] max_input_bytes`; a size the server cannot report is not printed
    /// as one. Mutations caught: ignoring the MCP cap on either source,
    /// applying it in the REPL, or printing the reported 0 bytes.
    #[tokio::test]
    async fn an_mcp_host_read_is_capped_by_max_input_bytes() {
        let conn = MockConnection::new("h1")
            .with_file("/tmp/big", b"abcdef".to_vec())
            .with_file("/proc/zero", b"abcdef".to_vec())
            .with_size_attr("/proc/zero", Some(0));
        let (mut s, _buf) = host_session(conn, TargetState::Enabled);
        s.config.mcp_max_input_bytes = 4;
        assert_eq!(
            bytes_of(&mut s, &["--host", "h1", "--path", "/tmp/big"])
                .await
                .unwrap(),
            b"abcdef",
            "the REPL reads up to TeReGen's cap"
        );
        s.is_repl = false;
        s.config.report_artifact_put_host_mcp = true;
        let err = bytes_of(&mut s, &["--host", "h1", "--path", "/tmp/big"])
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "/tmp/big is 6 bytes, above the 4-byte read cap ([mcp] max_input_bytes); nothing \
             was uploaded"
        );
        let err = bytes_of(&mut s, &["--host", "h1", "--path", "/proc/zero"])
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "/proc/zero is larger than the 4-byte read cap ([mcp] max_input_bytes); nothing \
             was uploaded"
        );
        let err = bytes_of(&mut s, &["--content", "abcdef"])
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "--content is 6 bytes, above the 4-byte read cap ([mcp] max_input_bytes); nothing \
             was uploaded"
        );
        assert_eq!(
            bytes_of(&mut s, &["--content", "abcd"]).await.unwrap(),
            b"abcd"
        );
    }

    async fn bytes_of(session: &mut Session, argv: &[&str]) -> Result<Vec<u8>, CommandError> {
        let mut full = vec![NAME];
        full.extend_from_slice(argv);
        source_bytes(session, &matches(&ReportArtifactPut, &full)).await
    }

    #[tokio::test]
    async fn the_source_is_the_content_or_the_hosts_file() {
        let conn = MockConnection::new("h1").with_file("/tmp/probe.c", b"\x00crafted".to_vec());
        let (mut s, _buf) = host_session(conn, TargetState::Enabled);
        assert_eq!(
            bytes_of(&mut s, &["--content", "int main(void){}\n"])
                .await
                .unwrap(),
            b"int main(void){}\n"
        );
        assert_eq!(
            bytes_of(&mut s, &["--host", "h1", "--path", "/tmp/probe.c"])
                .await
                .unwrap(),
            b"\x00crafted"
        );
    }

    /// Each refusal before any read or upload. Mutation caught: accepting
    /// both sources, a host without a path, or a relative path.
    #[tokio::test]
    async fn a_source_must_be_one_and_whole() {
        let conn = MockConnection::new("h1").with_file("/tmp/probe.c", b"x".to_vec());
        let (mut s, _buf) = host_session(conn, TargetState::Enabled);
        let both = ["--content", "x", "--host", "h1", "--path", "/tmp/probe.c"];
        let cases: [(&[&str], &str); 5] = [
            (&[], "pass --content, or --host with --path"),
            (
                &both,
                "pass either --content or --host with --path, not both",
            ),
            (&["--host", "h1"], "--host and --path go together"),
            (&["--path", "/tmp/probe.c"], "--host and --path go together"),
            (
                &["--host", "h1", "--path", "tmp/probe.c"],
                "--path must be absolute: tmp/probe.c",
            ),
        ];
        for (argv, want) in cases {
            let err = bytes_of(&mut s, argv).await.unwrap_err();
            assert_eq!(err.to_string(), want, "{argv:?}");
        }
    }

    /// Mutation caught: reading from an unknown or disabled host, or
    /// swallowing a failed read.
    #[tokio::test]
    async fn an_unreadable_host_file_is_an_error() {
        let conn = MockConnection::new("h1").with_file("/tmp/probe.c", b"x".to_vec());
        let (mut s, _buf) = host_session(conn, TargetState::Enabled);
        let err = bytes_of(&mut s, &["--host", "h2", "--path", "/tmp/probe.c"])
            .await
            .unwrap_err();
        assert!(
            matches!(&err, CommandError::HostNotConnected(h) if h == "h2"),
            "{err:?}"
        );
        let err = bytes_of(&mut s, &["--host", "h1", "--path", "/tmp/missing.c"])
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("cannot read /tmp/missing.c on h1: "),
            "{err}"
        );
        let conn = MockConnection::new("h1").with_file("/tmp/probe.c", b"x".to_vec());
        let (mut s, _buf) = host_session(conn, TargetState::Disabled);
        let err = bytes_of(&mut s, &["--host", "h1", "--path", "/tmp/probe.c"])
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "h1 is disabled; enable it or pass --content"
        );
    }

    /// The cap is TeReGen's 16 MiB, refused before anything is uploaded; a
    /// file of exactly the cap passes. Mutation caught: an off-by-one, or
    /// reading the host without the cap.
    #[tokio::test]
    async fn a_file_above_the_artifact_cap_is_refused() {
        let at_cap = vec![b'a'; MAX_API_BODY];
        let mut above = at_cap.clone();
        above.push(b'a');
        let conn = MockConnection::new("h1")
            .with_file("/tmp/at", at_cap)
            .with_file("/tmp/above", above.clone());
        let (mut s, _buf) = host_session(conn, TargetState::Enabled);
        let got = bytes_of(&mut s, &["--host", "h1", "--path", "/tmp/at"])
            .await
            .unwrap();
        assert_eq!(got.len(), MAX_API_BODY);
        let err = bytes_of(&mut s, &["--host", "h1", "--path", "/tmp/above"])
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "/tmp/above is 16777217 bytes, above TeReGen's 16777216-byte (16 MiB) artifact \
             cap; nothing was uploaded"
        );
        let text = String::from_utf8(above).unwrap();
        let err = bytes_of(&mut s, &["--content", &text]).await.unwrap_err();
        assert!(
            err.to_string()
                .starts_with("--content is 16777217 bytes, above"),
            "{err}"
        );
        let at = bytes_of(&mut s, &["--content", &text[1..]]).await.unwrap();
        assert_eq!(at.len(), MAX_API_BODY);
    }

    async fn mount_artifact(server: &MockServer, status: u16) {
        Mock::given(method("PUT"))
            .and(wpath(format!("/reports/{RRID}/artifacts/{STORED}")))
            .respond_with(ResponseTemplate::new(status))
            .mount(server)
            .await;
    }

    fn artifact_puts(requests: &[wiremock::Request]) -> Vec<Vec<u8>> {
        requests
            .iter()
            .filter(|r| r.method == wiremock::http::Method::PUT)
            .map(|r| r.body.clone())
            .collect()
    }

    /// The URL comes first, then what was stored; the local copy is what
    /// `commit` uploads again. Mutation caught: a wrong URL, a dropped local
    /// copy, or the upload state misread.
    #[tokio::test]
    async fn an_upload_prints_its_url_first_and_keeps_a_local_copy() {
        for (status, state) in [(201, "new"), (200, "replaced")] {
            let server = MockServer::start().await;
            let (_dir, store_file) = store_path();
            mount_auth_success(&server).await;
            mount_artifact(&server, status).await;
            let (mut s, buf) = host_session(MockConnection::new("h1"), TargetState::Enabled);
            let wd = set_bare_report_wd(&mut s);
            let client = teregen_v2_client(&server, store_file);

            let name = NAME;
            put(
                &mut s,
                &client,
                &Attach {
                    rrid: RRID,
                    name,
                    stored: STORED,
                    wd: wd.path(),
                },
                b"src".to_vec(),
            )
            .await
            .unwrap();

            let url = format!("{}/reports/{RRID}/artifacts/uploads/{STORED}", server.uri());
            let stored = format!("{name}: stored as {STORED} (3 bytes, {state})");
            let out = buf.contents();
            assert_eq!(out.lines().collect::<Vec<_>>(), [url, stored]);
            let requests = server.received_requests().await.unwrap();
            assert_eq!(artifact_puts(&requests), [b"src".to_vec()]);
            assert_eq!(
                std::fs::read(wd.path().join("results").join(STORED)).unwrap(),
                b"src"
            );
        }
    }

    /// An artifact stored on a minimal report stops TeReGen replacing it, so
    /// one note follows the usual two lines and says how `regenerate` can
    /// still ask for the full report; it also follows an upload whose local
    /// copy could not be kept. Mutations caught: the note dropped, printed
    /// before the URL, its endings swapped, or left out when the copy is lost;
    /// an issue the update lists taken for a tester-filed one.
    #[tokio::test]
    async fn an_upload_to_a_minimal_report_notes_that_it_stays_minimal() {
        use crate::commands::testkit::no_targets_session;
        const ASK: &str = "`regenerate --force` asks for the full report";
        const DISCARD: &str = "`regenerate --force --discard-authored` asks for the full \
                               report and discards what this one holds";
        const EDITED: &str = "TeReGen refuses `regenerate` once its copy holds a verdict, a \
                              tester or a tester-filed issue";
        const EITHER: &str = "`regenerate --force --discard-authored` asks for the full \
                              report and discards what this one holds, but TeReGen refuses it \
                              if its copy already holds a verdict, a tester or a tester-filed \
                              issue";
        for (case, ending) in [
            ("untouched", ASK),
            ("tester", EDITED),
            ("filed issue", EDITED),
            ("listed issue", ASK),
            ("comment", DISCARD),
            ("dirty", EITHER),
            ("dirty verdict", EITHER),
            ("pending", DISCARD),
            ("pending verdict", EDITED),
            ("copy lost", ASK),
        ] {
            let server = MockServer::start().await;
            let (_dir, store_file) = store_path();
            mount_auth_success(&server).await;
            let (mut s, buf, _conns) = no_targets_session(&[]);
            let id = s.metadata().id();
            let base = s.metadata_mut().base_mut();
            let doc = base.document.as_mut().unwrap();
            match case {
                "tester" => {
                    doc.people.testers = serde_json::from_str(r#"[{"name": "alice"}]"#).unwrap();
                }
                "filed issue" | "listed issue" => {
                    let issue = r#"{"title": "t", "reproducer": null, "status": null,
                                    "comment": null}"#;
                    let mut issue: mtui_types::report_document::Issue =
                        serde_json::from_str(issue).unwrap();
                    issue.new = (case == "filed issue").then_some(true);
                    doc.issues.insert("bsc#1".parse().unwrap(), issue);
                }
                "comment" => {
                    doc.comment = mtui_types::report_document::Req(Some("fine".to_owned()));
                }
                _ => {}
            }
            if case.ends_with("verdict") {
                doc.verdict = mtui_types::report_document::Req(Some(
                    mtui_types::report_document::Verdict::Passed,
                ));
            }
            base.document_dirty = case.starts_with("dirty") || case.starts_with("pending");
            if case.starts_with("pending") {
                base.pending_uncommitted = Some(mtui_testreport::PendingEdits {
                    path: "/nowhere/document.uncommitted.json".into(),
                    saved: Err("unread".to_owned()),
                });
            }
            Mock::given(method("PUT"))
                .and(wpath(format!("/reports/{id}/artifacts/{STORED}")))
                .respond_with(ResponseTemplate::new(201))
                .expect(1)
                .mount(&server)
                .await;
            let wd = set_bare_report_wd(&mut s);
            if case == "copy lost" {
                std::fs::write(wd.path().join("results"), b"in the way").unwrap();
            }
            let client = teregen_v2_client(&server, store_file);

            let res = put(
                &mut s,
                &client,
                &Attach {
                    rrid: &id,
                    name: NAME,
                    stored: STORED,
                    wd: wd.path(),
                },
                b"src".to_vec(),
            )
            .await;

            assert_eq!(res.is_err(), case == "copy lost", "{case}: {res:?}");
            let note = format!(
                "note: {id} is a minimal report that was written to, so TeReGen keeps it and \
                 will not replace it with the full report when a product composes the update; \
                 {ending}"
            );
            let wanted = if case == "copy lost" {
                vec![note]
            } else {
                vec![
                    format!("{}/reports/{id}/artifacts/uploads/{STORED}", server.uri()),
                    format!("{NAME}: stored as {STORED} (3 bytes, new)"),
                    note,
                ]
            };
            let out = buf.contents();
            assert_eq!(out.lines().collect::<Vec<_>>(), wanted, "{case}");
            server.verify().await;
        }
    }

    /// A refused upload prints no URL and keeps no copy, so `commit` cannot
    /// resend what the server refused. Mutation caught: keeping the copy.
    #[tokio::test]
    async fn a_refused_upload_keeps_nothing() {
        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        mount_auth_success(&server).await;
        mount_artifact(&server, 413).await;
        let (mut s, buf) = host_session(MockConnection::new("h1"), TargetState::Enabled);
        let wd = set_bare_report_wd(&mut s);
        let client = teregen_v2_client(&server, store_file);

        let err = put(
            &mut s,
            &client,
            &Attach {
                rrid: RRID,
                name: "p",
                stored: STORED,
                wd: wd.path(),
            },
            b"src".to_vec(),
        )
        .await
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            format!("cannot upload {STORED}: artifact {STORED} exceeds the 16777216-byte limit")
        );
        assert_eq!(buf.contents(), "");
        assert!(!wd.path().join("results").join(STORED).exists());
        assert!(!wd.path().join(format!("{STORED}.part")).exists());
    }

    /// A refused re-upload leaves the earlier local copy as it was. Mutation
    /// caught: writing the copy in place before the upload.
    #[tokio::test]
    async fn a_refused_reupload_keeps_the_earlier_copy() {
        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        mount_auth_success(&server).await;
        mount_artifact(&server, 503).await;
        let (mut s, _buf) = host_session(MockConnection::new("h1"), TargetState::Enabled);
        let wd = set_bare_report_wd(&mut s);
        let kept = wd.path().join("results").join(STORED);
        std::fs::create_dir_all(kept.parent().unwrap()).unwrap();
        std::fs::write(&kept, "earlier").unwrap();
        let client = teregen_v2_client(&server, store_file);
        let attach = Attach {
            rrid: RRID,
            name: "p",
            stored: STORED,
            wd: wd.path(),
        };

        put(&mut s, &client, &attach, b"new".to_vec())
            .await
            .unwrap_err();

        assert_eq!(std::fs::read(&kept).unwrap(), b"earlier");
    }

    /// A copy that cannot be staged sends nothing; one that cannot be kept
    /// after the upload says where the upload is. Mutations caught: uploading
    /// without a staged copy, or dropping the URL from the second refusal.
    #[tokio::test]
    async fn a_local_copy_that_cannot_be_kept_is_an_error() {
        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        mount_auth_success(&server).await;
        mount_artifact(&server, 201).await;
        let (mut s, buf) = host_session(MockConnection::new("h1"), TargetState::Enabled);
        let wd = set_bare_report_wd(&mut s);
        let client = teregen_v2_client(&server, store_file);
        let attach = Attach {
            rrid: RRID,
            name: "p",
            stored: STORED,
            wd: wd.path(),
        };
        let staged = wd.path().join(format!("{STORED}.part"));
        std::fs::create_dir(&staged).unwrap();
        let err = put(&mut s, &client, &attach, b"x".to_vec())
            .await
            .unwrap_err();
        assert!(
            err.to_string().starts_with(&format!(
                "cannot keep the local copy {}: ",
                staged.display()
            )),
            "{err}"
        );
        assert!(err.to_string().ends_with("; nothing was uploaded"), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());

        std::fs::remove_dir(&staged).unwrap();
        std::fs::write(wd.path().join("results"), "not a directory").unwrap();
        let err = put(&mut s, &client, &attach, b"x".to_vec())
            .await
            .unwrap_err();
        let url = format!("{}/reports/{RRID}/artifacts/uploads/{STORED}", server.uri());
        assert!(
            err.to_string()
                .starts_with(&format!("stored on TeReGen at {url}, but the local copy ")),
            "{err}"
        );
        assert!(!staged.exists(), "the staged copy is removed");
        assert_eq!(buf.contents(), "", "nothing is printed as kept");
    }

    /// An abort during the upload, as `job_cancel` does, removes the staged
    /// copy. Mutation caught: removing it only on a returned error.
    #[tokio::test]
    async fn an_aborted_upload_leaves_no_staged_copy() {
        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        mount_auth_success(&server).await;
        Mock::given(method("PUT"))
            .and(wpath(format!("/reports/{RRID}/artifacts/{STORED}")))
            .respond_with(
                ResponseTemplate::new(201).set_delay(std::time::Duration::from_secs(3600)),
            )
            .mount(&server)
            .await;
        let (mut s, _buf) = host_session(MockConnection::new("h1"), TargetState::Enabled);
        let wd = set_bare_report_wd(&mut s);
        let client = teregen_v2_client(&server, store_file);
        let attach = Attach {
            rrid: RRID,
            name: "p",
            stored: STORED,
            wd: wd.path(),
        };
        let staged = wd.path().join(format!("{STORED}.part"));
        let mut upload = Box::pin(put(&mut s, &client, &attach, b"x".to_vec()));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        // Nothing awaits before the copy is staged; the upload never answers.
        assert!(upload.as_mut().poll(&mut cx).is_pending());
        assert!(staged.exists());

        drop(upload);

        assert!(!staged.exists());
    }

    /// Mutation caught: uploading after a cancel.
    #[tokio::test]
    async fn a_cancel_before_the_upload_sends_nothing() {
        let server = MockServer::start().await;
        let (_dir, store_file) = store_path();
        mount_auth_success(&server).await;
        mount_artifact(&server, 201).await;
        let (mut s, _buf) = host_session(MockConnection::new("h1"), TargetState::Enabled);
        let wd = set_bare_report_wd(&mut s);
        s.cancel_token().cancel();
        let client = teregen_v2_client(&server, store_file);

        let err = put(
            &mut s,
            &client,
            &Attach {
                rrid: RRID,
                name: "p",
                stored: STORED,
                wd: wd.path(),
            },
            b"src".to_vec(),
        )
        .await
        .unwrap_err();

        assert!(matches!(err, CommandError::Cancelled(_)), "{err:?}");
        assert!(server.received_requests().await.unwrap().is_empty());
        assert!(!wd.path().join("results").exists());
    }

    /// [`host_session`] with a document loaded whose one issue is
    /// `bsc#1234567`.
    fn doc_session(conn: MockConnection) -> (Session, Buffer) {
        let (mut s, buf) = host_session(conn, TargetState::Enabled);
        s.metadata_mut().base_mut().document = Some(mtui_types::fixtures::MAXIMAL.parse().unwrap());
        (s, buf)
    }

    /// Points `s`'s writer at `server`, which takes any artifact; keep the
    /// returned guards for the call.
    async fn writer(server: &MockServer, s: &mut Session) -> (tempfile::TempDir, NoOscrc) {
        mount_auth_success(server).await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(201))
            .mount(server)
            .await;
        s.config.obs_api_url = server.uri();
        s.config.teregen_api_v2 = server.uri();
        let dir = tempfile::tempdir().unwrap();
        let osc = NoOscrc::set_to(&write_oscrc(dir.path(), server));
        (dir, osc)
    }

    /// The whole command, the host's bytes reaching TeReGen through the
    /// session's own writer. Mutation caught: refusing a valid call, or
    /// sending something other than the host's file.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn the_command_uploads_the_hosts_file() {
        let server = MockServer::start().await;
        let conn = MockConnection::new("h1").with_file("/tmp/probe.c", b"int x;\n".to_vec());
        let (mut s, buf) = doc_session(conn);
        let _osc = writer(&server, &mut s).await;
        let wd = set_bare_report_wd(&mut s);

        let args = matches(
            &ReportArtifactPut,
            &[
                "reproducers/bsc1234567/bsc1234567-repro-probe.c",
                "--host",
                "h1",
                "--path",
                "/tmp/probe.c",
            ],
        );
        ReportArtifactPut.call(&mut s, &args).await.unwrap();

        let requests = server.received_requests().await.unwrap();
        assert_eq!(artifact_puts(&requests), [b"int x;\n".to_vec()]);
        let url = format!("{}/reports/{RRID}/artifacts/uploads/{STORED}", server.uri());
        assert_eq!(buf.contents().lines().next(), Some(url.as_str()));
        assert!(wd.path().join("results").join(STORED).is_file());
    }

    /// A bug the report does not name is refused, listing the ones it does,
    /// before the host is read or anything is sent. Mutation caught:
    /// skipping the membership check.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_bug_outside_the_report_is_refused_before_any_read() {
        let server = MockServer::start().await;
        let conn = MockConnection::new("h1").with_file("/tmp/probe.c", b"x".to_vec());
        let ops = conn.clone();
        let (mut s, _buf) = doc_session(conn);
        let _osc = writer(&server, &mut s).await;
        set_bare_report_wd(&mut s);
        let name = "bsc7654321/bsc7654321-repro-probe.c";
        let args = matches(
            &ReportArtifactPut,
            &[name, "--host", "h1", "--path", "/tmp/probe.c"],
        );
        let err = ReportArtifactPut.call(&mut s, &args).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "cannot attach {name}: bsc7654321 is not an issue of this report (bsc1234567); \
                 file the bug and add it under /new_issues first (`edit`, or report_new_issue_write)"
            )
        );
        assert!(ops.sftp_ops().is_empty(), "{:?}", ops.sftp_ops());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// A Jira issue is attached to as `jsc<KEY>_<number>`, and a filed one
    /// counts. Mutations caught: keeping the key's `-`, or ignoring
    /// `new_issues`.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn a_jira_or_filed_issue_admits_its_file_name() {
        for (name, stored) in [
            (
                "jscPED_1234/jscPED_1234-patch-fix.diff",
                "reproducers__jscPED_1234__jscPED_1234-patch-fix.diff",
            ),
            (
                "ijscABC2_7/ijscABC2_7-input-crafted.bin",
                "reproducers__ijscABC2_7__ijscABC2_7-input-crafted.bin",
            ),
        ] {
            let server = MockServer::start().await;
            let (mut s, _buf) = doc_session(MockConnection::new("h1"));
            let doc = s.metadata_mut().base_mut().document.as_mut().unwrap();
            let issue = doc.issues.values().next().unwrap().clone();
            doc.issues.insert("jsc#PED-1234".parse().unwrap(), issue);
            doc.new_issues = Some(vec![mtui_types::report_document::NewIssue {
                id: "ijsc#ABC2-7".parse().unwrap(),
                title: "t".to_owned(),
                comment: None,
            }]);
            let _osc = writer(&server, &mut s).await;
            set_bare_report_wd(&mut s);
            let args = matches(&ReportArtifactPut, &[name, "--content", "x"]);
            ReportArtifactPut.call(&mut s, &args).await.unwrap();
            let requests = server.received_requests().await.unwrap();
            let put: Vec<&str> = requests
                .iter()
                .filter(|r| r.method == wiremock::http::Method::PUT)
                .map(|r| r.url.path())
                .collect();
            assert_eq!(
                put,
                [format!("/reports/{RRID}/artifacts/{stored}")],
                "{name}"
            );
        }
    }

    /// Without a document there is no issue to check the bug against.
    /// Mutation caught: skipping the check when no document is loaded.
    #[tokio::test]
    async fn without_a_document_nothing_is_attached() {
        let conn = MockConnection::new("h1").with_file("/tmp/probe.c", b"x".to_vec());
        let ops = conn.clone();
        let (mut s, _buf) = host_session(conn, TargetState::Enabled);
        set_bare_report_wd(&mut s);
        let args = matches(
            &ReportArtifactPut,
            &[NAME, "--host", "h1", "--path", "/tmp/probe.c"],
        );
        let err = ReportArtifactPut.call(&mut s, &args).await.unwrap_err();
        assert!(matches!(err, CommandError::NoDocument), "{err:?}");
        assert!(ops.sftp_ops().is_empty(), "{:?}", ops.sftp_ops());
    }

    /// An attachment belongs to one report. Mutation caught: letting
    /// `--all-templates` fan the upload out.
    #[tokio::test]
    async fn all_templates_is_refused() {
        let (mut s, _buf) = host_session(MockConnection::new("h1"), TargetState::Enabled);
        let args = crate::engine::command_parser(&ReportArtifactPut)
            .try_get_matches_from(["probe.c", "--content", "x", "--all-templates"])
            .unwrap();
        assert!(s.is_repl);
        let err = ReportArtifactPut.run(&mut s, &args).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "report_artifact_put attaches to one report; drop --all-templates and pick one \
             with -T"
        );
        s.is_repl = false;
        let err = ReportArtifactPut.run(&mut s, &args).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "report_artifact_put attaches to one report; drop all_templates and pick one with \
             template=<RRID>"
        );
    }

    /// Kills offering `all_templates`, which the command always refuses.
    #[tokio::test]
    async fn several_templates_headless_offer_only_a_template() {
        const RRID_B: &str = "SUSE:Maintenance:2:2";
        let (mut s, _buf) = host_session(MockConnection::new("h1"), TargetState::Enabled);
        s.is_repl = false;
        s.templates
            .add(crate::commands::testkit::fake_report(RRID_B, &[], "ok"));
        let loaded = s.templates.rrids().join(", ");
        let args = crate::engine::command_parser(&ReportArtifactPut)
            .try_get_matches_from(["probe.c", "--content", "x"])
            .unwrap();
        let err = ReportArtifactPut.run(&mut s, &args).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("more than one template is loaded ({loaded}); pass template=<RRID>")
        );
    }

    /// A bad name is refused, naming its rule and the standard, before the
    /// host is read. Mutation caught: validating the name after the read.
    #[tokio::test]
    async fn a_bad_name_reads_nothing() {
        let expected = "; expected reproducers/<bug>/<bug>-<kind>-<slug>[-<build>][-<arch>].<ext>";
        for (name, rule) in [
            ("../probe.c", "the name has an empty, `.` or `..` component"),
            (
                "bsc1234567/bsc1234567-capture-render-x86_64.txt",
                "a capture names no build (released or update)",
            ),
        ] {
            let conn = MockConnection::new("h1").with_file("/tmp/probe.c", b"x".to_vec());
            let ops = conn.clone();
            let (mut s, _buf) = doc_session(conn);
            set_bare_report_wd(&mut s);
            let args = matches(
                &ReportArtifactPut,
                &[name, "--host", "h1", "--path", "/tmp/probe.c"],
            );
            let err = ReportArtifactPut.call(&mut s, &args).await.unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("cannot attach {name}: {rule}{expected}")
            );
            assert!(ops.sftp_ops().is_empty(), "{:?}", ops.sftp_ops());
        }
    }
}
