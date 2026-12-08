//! The `report_artifact_put` command: attach a reproducer to the report on
//! TeReGen.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use clap::{Arg, ArgMatches};
use mtui_datasources::teregen::{ArtifactStored, TeregenV2, UPLOADS_DIR};
use mtui_datasources::{MAX_API_BODY, sanitize_url};
use mtui_testreport::RESULTS_DIR;
use thiserror::Error;

use super::apicall::teregen_v2_writer;
use super::support::{complete_with_templates, one_line, require_update};
use crate::command::{Command, Scope};
use crate::error::{CommandError, CommandResult};
use crate::session::Session;

/// TeReGen's uploads are one flat directory, so `reproducers/<a>/<b>` is stored as `reproducers__<a>__<b>`.
pub(crate) const REPRODUCER_PREFIX: &str = "reproducers__";

/// What joins the components of a stored reproducer name.
const SEPARATOR: &str = "__";

/// Why a name cannot be a reproducer's. Each `Display` is one line.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ReproducerNameError {
    #[error("the name is empty")]
    Empty,
    #[error("the name is absolute; give it relative to reproducers/")]
    Absolute,
    #[error("the name has an empty, `.` or `..` component")]
    Traversal,
    #[error(
        "the component {0:?} may hold only letters, digits, `.`, `_` and `-`, and may neither \
         begin nor end with `_` nor hold `__`"
    )]
    Component(String),
}

/// The artifact name of the reproducer `name`, a path under `reproducers/`
/// (which it may begin with). Each component is kept whole and none can hold
/// [`SEPARATOR`] or end next to one, so two names share a stored name only
/// through the optional prefix.
///
/// # Errors
///
/// [`ReproducerNameError`] for a name that is empty, absolute, climbs out, or
/// has a component the stored name could not keep apart.
pub fn reproducer_artifact_name(name: &str) -> Result<String, ReproducerNameError> {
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
    for part in &parts {
        if matches!(*part, "" | "." | "..") {
            return Err(ReproducerNameError::Traversal);
        }
        let plain = part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
        if !plain || part.starts_with('_') || part.ends_with('_') || part.contains(SEPARATOR) {
            return Err(ReproducerNameError::Component((*part).to_owned()));
        }
    }
    Ok(format!("{REPRODUCER_PREFIX}{}", parts.join(SEPARATOR)))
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

/// The basenames of the reproducers attached in `<report_wd>/results/`, where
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
        if let Some(base) = entry.file_name().to_str().and_then(reproducer_basename) {
            out.insert(base.to_owned());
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

    fn invocation_scope(&self, args: &ArgMatches) -> Result<Scope, CommandError> {
        if args.try_get_one::<bool>("all_templates").ok().flatten() == Some(&true) {
            return Err(CommandError::Other(
                "report_artifact_put attaches to one report: drop --all-templates and pick the \
                 template with -T"
                    .to_owned(),
            ));
        }
        Ok(self.scope())
    }

    fn configure(&self, cmd: clap::Command) -> clap::Command {
        cmd.arg(Arg::new("name").required(true).value_name("NAME").help(
            "path under reproducers/, such as bsc1234567/probe.c (a leading \
                     reproducers/ is optional); stored as reproducers__bsc1234567__probe.c, \
                     since TeReGen's uploads are one flat directory. Components: letters, \
                     digits, `.`, `_` and `-`; none empty, `.` or `..`, none beginning or \
                     ending with `_` or holding `__`",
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
        let stored = reproducer_artifact_name(name).map_err(|e| {
            CommandError::Other(format!("cannot attach {}: {e}", one_line(name, None)))
        })?;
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
    const STORED: &str = "reproducers__bsc1234567__probe.c";

    /// Mutations caught: dropping the optional prefix, the separator, or any
    /// one refusal.
    #[test]
    fn a_name_is_stored_flat_under_the_reproducers_prefix() {
        for (name, want) in [
            ("bsc1234567/probe.c", STORED),
            ("reproducers/bsc1234567/probe.c", STORED),
            ("probe.c", "reproducers__probe.c"),
            ("a-b/c.d/e_f.py", "reproducers__a-b__c.d__e_f.py"),
        ] {
            assert_eq!(
                reproducer_artifact_name(name).as_deref(),
                Ok(want),
                "{name}"
            );
        }
        use ReproducerNameError as E;
        let component = |c: &str| E::Component(c.to_owned());
        for (name, want) in [
            ("", E::Empty),
            ("/tmp/probe.c", E::Absolute),
            ("a/../b", E::Traversal),
            ("../b", E::Traversal),
            ("a//b", E::Traversal),
            ("./a", E::Traversal),
            ("a/", E::Traversal),
            ("reproducers/", E::Traversal),
            ("a b", component("a b")),
            ("a\\b", component("a\\b")),
            ("a__b", component("a__b")),
            ("_a/b", component("_a")),
            ("a_/b", component("a_")),
        ] {
            assert_eq!(reproducer_artifact_name(name), Err(want), "{name}");
        }
    }

    /// The stored name gives back the file's own basename, and only for a
    /// reproducer. Mutation caught: taking the first component, or any name.
    #[test]
    fn a_stored_name_gives_back_its_basename() {
        for name in [
            "probe.c",
            "bsc1/probe.c",
            "a/b/c/probe.c",
            "x/probe-1.2_3.tar",
        ] {
            let stored = reproducer_artifact_name(name).unwrap();
            let base = name.rsplit('/').next().unwrap();
            assert_eq!(reproducer_basename(&stored), Some(base), "{stored}");
        }
        for other in ["probe.c", "h1.log", "reproducers__", "reproducers_x"] {
            assert_eq!(reproducer_basename(other), None, "{other}");
        }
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
            BTreeSet::from(["probe.c".to_owned()])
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
        let mut full = vec!["bsc1234567/probe.c"];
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

            let name = "bsc1234567/probe.c";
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

    /// The whole command, the host's bytes reaching TeReGen through the
    /// session's own writer. Mutation caught: refusing a valid call, or
    /// sending something other than the host's file.
    #[tokio::test]
    #[serial_test::serial(osc_config_env)]
    async fn the_command_uploads_the_hosts_file() {
        let server = MockServer::start().await;
        mount_auth_success(&server).await;
        mount_artifact(&server, 201).await;
        let conn = MockConnection::new("h1").with_file("/tmp/probe.c", b"int x;\n".to_vec());
        let (mut s, buf) = host_session(conn, TargetState::Enabled);
        s.config.obs_api_url = server.uri();
        s.config.teregen_api_v2 = server.uri();
        let wd = set_bare_report_wd(&mut s);
        let dir = tempfile::tempdir().unwrap();
        let _osc = NoOscrc::set_to(&write_oscrc(dir.path(), &server));

        let args = matches(
            &ReportArtifactPut,
            &[
                "reproducers/bsc1234567/probe.c",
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

    /// An attachment belongs to one report. Mutation caught: letting
    /// `--all-templates` fan the upload out.
    #[tokio::test]
    async fn all_templates_is_refused() {
        let (mut s, _buf) = host_session(MockConnection::new("h1"), TargetState::Enabled);
        let args = crate::engine::command_parser(&ReportArtifactPut)
            .try_get_matches_from(["probe.c", "--content", "x", "--all-templates"])
            .unwrap();
        let err = ReportArtifactPut.run(&mut s, &args).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "report_artifact_put attaches to one report: drop --all-templates and pick the \
             template with -T"
        );
    }

    /// A bad name is refused before the host is read. Mutation caught:
    /// validating the name after the read.
    #[tokio::test]
    async fn a_bad_name_reads_nothing() {
        let conn = MockConnection::new("h1").with_file("/tmp/probe.c", b"x".to_vec());
        let ops = conn.clone();
        let (mut s, _buf) = host_session(conn, TargetState::Enabled);
        set_bare_report_wd(&mut s);
        let args = matches(
            &ReportArtifactPut,
            &["../probe.c", "--host", "h1", "--path", "/tmp/probe.c"],
        );
        let err = ReportArtifactPut.call(&mut s, &args).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "cannot attach ../probe.c: the name has an empty, `.` or `..` component"
        );
        assert!(ops.sftp_ops().is_empty(), "{:?}", ops.sftp_ops());
    }
}
