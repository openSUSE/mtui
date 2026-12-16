//! Hand-written `published_*` MCP tools: TeReGen's published copy of a report,
//! read by RRID with nothing loaded.
//!
//! Every read is an anonymous `GET` against `teregen_api_v2`; nothing here
//! touches the template registry, the active template or a host.

use std::future::Future;
use std::path::Path;

use mtui_config::Config;
use mtui_core::commands::support::{one_line, unloaded_rrid};
use mtui_datasources::teregen::{
    ArtifactEntry, DocumentFetch, MirrorStatus, TeregenV2, TeregenV2Error, same_etag,
};
use mtui_types::report_document::{ReportDocument, Section};
use mtui_types::sanitize::{MESSAGE_LIMIT, QUOTE_LIMIT};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::document_tools::{blocking, section_arg, uint_arg};
use crate::report_files::{
    ListedDir, listed_dir, plain_file_name, read_bytes, readable_report_path, server_read_path,
    with_encoding,
};
use crate::session::{CallScope, McpCommandError, McpSession, ScopeSlot, record_scope};
use crate::slim::cap_output;
use crate::tool_args::{opt_str, refuse, schema};
use crate::tools::ToolDescriptor;

/// Characters of TeReGen's own text an error may quote.
const DETAIL_LIMIT: usize = 300;
/// Characters of a short server string (an id, a file name) a result shows.
const FIELD_LIMIT: usize = 200;

const RRID_NOTE: &str = "Reads TeReGen's published copy by `rrid`; needs nothing loaded and \
     changes nothing, locally or on the server. Every result carries `rrid` and `\"source\": \
     \"published\"`, and a `note` when this session holds unsaved report-document edits to the same \
     update that the published copy does not include.";

/// The `published_*` tool names.
const NAMES: [&str; 4] = [
    "published_report",
    "published_files",
    "published_file_read",
    "published_status",
];

/// The `published_*` tool descriptors.
#[must_use]
pub(crate) fn published_tool_descriptors() -> Vec<ToolDescriptor> {
    let rrid_prop = || {
        json!({
            "type": "string",
            "description": "RRID of the update, such as `SUSE:Maintenance:1234:567890` or `SUSE:SLFO:1.2:123`.",
        })
    };
    let report = ToolDescriptor {
        name: "published_report".to_owned(),
        description: format!(
            "Without `section`, list the published report document's sections (`name`, byte \
             `size`, `has_unanswered`) and its completeness (`complete`, `unfilled`); with it, \
             return that section as JSON (`data`), as stored: its strings may hold control \
             characters. `published` is false, with a `message`, when TeReGen holds no report for \
             the RRID; any other failure (still generating, stale, unreadable, a schema this mtui \
             does not read) is an error. {RRID_NOTE}"
        ),
        input_schema: schema(
            vec![
                ("rrid", rrid_prop()),
                (
                    "section",
                    json!({
                        "type": "string",
                        "enum": Section::ALL.into_iter().map(Section::as_str).collect::<Vec<_>>(),
                        "description": "Section to read; omit for the section list.",
                    }),
                ),
            ],
            &["rrid"],
        ),
        read_only: true,
    };
    let files = ToolDescriptor {
        name: "published_files".to_owned(),
        description: format!(
            "List the files TeReGen holds for the report (`name`, `dir`, `origin`, `size`, `at`), \
             each with the `path` published_file_read reads it from: null when a same-named copy \
             in a preferred directory answers every such path, the `dir` is missing or not one of \
             `build_checks`, `install_logs` and `uploads`, or the name is not a plain, printable \
             file name. A gzip-packed `.gz` file carries `\"encoding\": \"gzip\"`. A failed \
             listing, a 404 included, is an error. {RRID_NOTE}"
        ),
        input_schema: schema(vec![("rrid", rrid_prop())], &["rrid"]),
        read_only: true,
    };
    let file_read = ToolDescriptor {
        name: "published_file_read".to_owned(),
        description: format!(
            "Read one of the report's server files as text: `content` and `total_lines`. `path` \
             is a `path` published_files lists (`checkers.log`, or a file directly in \
             `build_checks/`, the install-log directory or `results/`); a name the listing does \
             not hold is refused. `offset`/`limit` page a 1-indexed line window, and the read is \
             capped and decoded like report_file_read's: a gzip file is read decompressed, and a \
             `.log` path also finds its packed `.log.gz`, the newer one when a directory lists \
             both. `content` is returned as stored: it may \
             hold control characters. An empty file has `empty: true`. {RRID_NOTE}"
        ),
        input_schema: schema(
            vec![
                ("rrid", rrid_prop()),
                (
                    "path",
                    json!({ "type": "string", "description": "A `path` from published_files, e.g. `install_logs/<host>.log`." }),
                ),
                (
                    "offset",
                    json!({ "type": "integer", "minimum": 1, "default": 1, "description": "1-based first line to return." }),
                ),
                (
                    "limit",
                    json!({ "type": "integer", "minimum": 0, "description": "Max lines to return (default: to end of file)." }),
                ),
            ],
            &["rrid", "path"],
        ),
        read_only: true,
    };
    let status = ToolDescriptor {
        name: "published_status".to_owned(),
        description: format!(
            "Read TeReGen's SVN mirror state of the report: `state` (`published`, `pending`, \
             `failed`, `disabled` or `unknown`), the `document_etag` it describes, the current \
             `job`, `last_failure`, `last_success` and `queue_degraded`. `published` counts for \
             an upload only when `document_etag` is that upload's ETag; with the update loaded, \
             `loaded_etag_matches` says whether it is the loaded document's. `available` is \
             false, with a `message`, when TeReGen answers 404 (no report on disk, or a TeReGen \
             without the mirror endpoint) or is busy with the report; any other failure is an \
             error. Poll this after `commit` to follow the mirror; `commit` does not wait for it \
             here. `rrid` defaults to the active template's. {RRID_NOTE}"
        ),
        input_schema: schema(
            vec![(
                "rrid",
                json!({
                    "type": "string",
                    "description": "RRID of the update, such as `SUSE:Maintenance:1234:567890`; \
                        defaults to the active template's.",
                }),
            )],
            &[],
        ),
        read_only: true,
    };
    vec![report, files, file_read, status]
}

/// Runs the `published_*` tool `name`; `None` when `name` is not one. Each
/// request is raced against `cancel`, and none starts once it has fired.
pub(crate) async fn dispatch_published_tool(
    session: &McpSession,
    name: &str,
    kwargs: &Map<String, Value>,
    cancel: Option<&CancellationToken>,
    ran_under: Option<&ScopeSlot>,
) -> Option<Result<Value, McpCommandError>> {
    if !NAMES.contains(&name) {
        return None;
    }
    let run = async {
        let active;
        let raw = match opt_str(kwargs, "rrid")? {
            Some(raw) => raw,
            None if name == "published_status" => {
                active = session
                    .session()
                    .lock()
                    .await
                    .templates
                    .active_rrid()
                    .map(str::to_owned);
                active.as_deref().ok_or_else(|| {
                    refuse("`rrid` is required: no template is loaded to default to")
                })?
            }
            None => return Err(refuse("`rrid` is required")),
        };
        let rrid = unloaded_rrid(raw)
            .map_err(|why| {
                refuse(format!(
                    "invalid rrid {:?}: {}",
                    one_line(raw, Some(80)),
                    one_line(&why, Some(MESSAGE_LIMIT))
                ))
            })?
            .to_string();
        record_scope(ran_under, || CallScope::Unloaded(rrid.clone()));
        let (config, note, http, loaded_etag) = {
            let guard = session.session().lock().await;
            let dirty = guard.with_report(&rrid, |r| r.base().document_dirty);
            (
                guard.config.clone(),
                local_note(&rrid, dirty),
                guard.http_client(),
                guard
                    .with_report(&rrid, |r| r.base().document_etag.clone())
                    .ok()
                    .flatten(),
            )
        };
        let http = http.map_err(|e| refuse(format!("could not build the TeReGen client: {e}")))?;
        let client = TeregenV2::with_client(http, &config.teregen_api_v2);
        let reads = Reads {
            client: &client,
            rrid: &rrid,
            cancel,
        };
        let mut out = match name {
            "published_report" => {
                let section = match opt_str(kwargs, "section")? {
                    Some(_) => Some(section_arg(kwargs)?),
                    None => None,
                };
                published_report(&reads, section).await
            }
            "published_files" => published_files(&reads, &config).await,
            "published_status" => published_status(&reads, loaded_etag.as_deref()).await,
            _ => {
                let path = opt_str(kwargs, "path")?.ok_or_else(|| refuse("`path` is required"))?;
                let offset = uint_arg(kwargs, "offset")?.unwrap_or(1);
                if offset < 1 {
                    return Err(refuse(format!("offset must be >= 1 (got {offset})")));
                }
                let limit = uint_arg(kwargs, "limit")?;
                published_file_read(
                    session,
                    &reads,
                    &config,
                    path,
                    offset,
                    limit,
                    note.is_some(),
                )
                .await
            }
        }?;
        out["rrid"] = json!(rrid);
        out["source"] = json!("published");
        if let Some(note) = note {
            out["note"] = json!(note);
        }
        Ok(out)
    };
    Some(run.await)
}

/// The note for an RRID this session has loaded with uncommitted changes.
fn local_note(rrid: &str, dirty: Result<bool, mtui_core::ReportAccess>) -> Option<String> {
    match dirty {
        Ok(true) => Some(format!(
            "this session holds unsaved report-document edits to {rrid}; this published copy \
             does not include them"
        )),
        Ok(false) | Err(mtui_core::ReportAccess::NotLoaded) => None,
        Err(mtui_core::ReportAccess::Busy) => Some(format!(
            "{rrid} is loaded in this session and busy, so whether it holds unsaved \
             report-document edits this published copy lacks is unknown"
        )),
    }
}

/// One tool call's TeReGen reads: the client, the canonical RRID, and the
/// token every request is raced against.
struct Reads<'a> {
    client: &'a TeregenV2,
    rrid: &'a str,
    cancel: Option<&'a CancellationToken>,
}

impl Reads<'_> {
    /// `request`, unless `cancel` fired first; `what` names the read.
    async fn guarded<T>(
        &self,
        what: &str,
        request: impl Future<Output = T>,
    ) -> Result<T, McpCommandError> {
        let cancelled = || refuse(format!("cancelled before reading {what} of {}", self.rrid));
        let Some(cancel) = self.cancel else {
            return Ok(request.await);
        };
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(cancelled()),
            out = request => Ok(out),
        }
    }
}

/// The answer for an RRID TeReGen holds no report for: not an error.
fn not_published(rrid: &str) -> Value {
    json!({
        "published": false,
        "message": format!("No report is published for {rrid}"),
    })
}

/// A failed read of `what` (the document, the file listing, a file) as an
/// error naming the cause. TeReGen's own text is sanitised to one line here.
fn read_failure(rrid: &str, what: &str, e: TeregenV2Error) -> McpCommandError {
    let detail = |text: &str| one_line(text, Some(DETAIL_LIMIT));
    refuse(match e {
        TeregenV2Error::NotFound => format!("TeReGen answered not found for {what} of {rrid}"),
        TeregenV2Error::Generating => {
            format!("TeReGen is still generating the report for {rrid}; retry shortly")
        }
        TeregenV2Error::Busy => format!(
            "TeReGen is committing an earlier upload to the report for {rrid}; retry shortly"
        ),
        TeregenV2Error::Stale => format!(
            "TeReGen answered 409: it flags the report for {rrid} as stale (the update \
             changed since it was generated)"
        ),
        TeregenV2Error::RejectedId { detail: text } => {
            format!("TeReGen rejects the id {rrid}: {}", detail(&text))
        }
        TeregenV2Error::Invalid(err) => format!(
            "{what} of {rrid} is not a report document this mtui reads: {}",
            detail(&err.to_string())
        ),
        other => format!(
            "failed to read {what} of {rrid}: {}",
            detail(&other.to_string())
        ),
    })
}

/// A short server string as one bounded printable line.
fn field(text: &str) -> String {
    one_line(text, Some(FIELD_LIMIT))
}

/// A serialised enum's wire spelling, as one bounded printable line.
fn wire(value: serde_json::Result<Value>) -> Value {
    match value {
        Ok(Value::String(s)) => json!(field(&s)),
        Ok(other) => other,
        Err(_) => Value::Null,
    }
}

async fn published_report(
    reads: &Reads<'_>,
    section: Option<Section>,
) -> Result<Value, McpCommandError> {
    let rrid = reads.rrid;
    let fetched = reads
        .guarded("the report", reads.client.fetch_document(rrid, None))
        .await?;
    let doc = match fetched {
        Ok(DocumentFetch::Fresh { document, .. }) => document,
        // Sent without an `If-None-Match`, so a 304 is not an answer to this read.
        Ok(DocumentFetch::NotModified) => {
            return Err(refuse(format!(
                "TeReGen answered 304 Not Modified to an unconditional read of the report for {rrid}"
            )));
        }
        Err(TeregenV2Error::NotFound) => return Ok(not_published(rrid)),
        Err(e) => return Err(read_failure(rrid, "the report", e)),
    };
    check_id(rrid, &doc)?;
    let Some(section) = section else {
        let completeness = doc.completeness();
        return Ok(json!({
            "published": true,
            "id": field(&doc.id),
            "kind": wire(serde_json::to_value(&doc.kind)),
            "workflow": wire(serde_json::to_value(&doc.workflow)),
            "generated_at": field(&doc.generated_at),
            "sections": doc.section_summaries(),
            "complete": completeness.complete,
            "unfilled": completeness.unfilled,
        }));
    };
    let data = doc
        .section(section)
        .ok_or_else(|| refuse(format!("section {section} is not present in this report")))?;
    Ok(json!({
        "published": true,
        "id": field(&doc.id),
        "section": section.as_str(),
        "data": data,
    }))
}

/// Refuses a document filed under another id than the one asked for.
fn check_id(rrid: &str, doc: &ReportDocument) -> Result<(), McpCommandError> {
    if doc.id == rrid {
        return Ok(());
    }
    Err(refuse(format!(
        "TeReGen answered the read of {rrid} with the report of {}",
        one_line(&doc.id, Some(80))
    )))
}

async fn published_status(
    reads: &Reads<'_>,
    loaded_etag: Option<&str>,
) -> Result<Value, McpCommandError> {
    let rrid = reads.rrid;
    let status = match reads
        .guarded("the mirror state", reads.client.mirror_status(rrid))
        .await?
    {
        Ok(status) => status,
        Err(TeregenV2Error::NotFound) => {
            return Ok(json!({
                "available": false,
                "message": format!(
                    "TeReGen holds no mirror state for {rrid} (no report on disk, or a TeReGen \
                     without the mirror endpoint)"
                ),
            }));
        }
        Err(TeregenV2Error::Generating | TeregenV2Error::Busy) => {
            return Ok(json!({
                "available": false,
                "message": format!(
                    "the mirror state of {rrid} is not available yet: TeReGen is busy with the \
                     report; retry shortly"
                ),
            }));
        }
        Err(e) => return Err(read_failure(rrid, "the mirror state", e)),
    };
    Ok(mirror_json(&status, loaded_etag))
}

/// A mirror state as the tool's result, server text bounded to one line.
fn mirror_json(status: &MirrorStatus, loaded_etag: Option<&str>) -> Value {
    let opt = |text: &Option<String>| text.as_deref().map(field);
    let detail = |text: &Option<String>| text.as_deref().map(|t| one_line(t, Some(DETAIL_LIMIT)));
    let mut out = json!({
        "available": true,
        "state": status.state.as_str(),
        "document_etag": opt(&status.document_etag),
        "job": status.job.as_ref().map(|j| json!({
            "id": j.id,
            "state": opt(&j.state),
            "created": opt(&j.created),
            "finished": opt(&j.finished),
            "retries": j.retries,
            "attempts": j.attempts,
            "result": detail(&j.result),
        })),
        "last_failure": status.last_failure.as_ref().map(|f| json!({
            "job": f.job,
            "error": detail(&f.error),
            "finished": opt(&f.finished),
        })),
        "last_success": status.last_success.as_ref().map(|s| json!({
            "job": s.job,
            "finished": opt(&s.finished),
        })),
        "queue_degraded": status.queue_degraded,
    });
    if let Some(loaded) = loaded_etag {
        out["loaded_etag_matches"] = json!(
            status
                .document_etag
                .as_deref()
                .is_some_and(|theirs| same_etag(theirs, loaded))
        );
    }
    out
}

async fn listing(reads: &Reads<'_>) -> Result<Vec<ArtifactEntry>, McpCommandError> {
    reads
        .guarded("the file listing", reads.client.list_artifacts(reads.rrid))
        .await?
        .map_err(|e| read_failure(reads.rrid, "the file listing", e))
}

async fn published_files(reads: &Reads<'_>, config: &Config) -> Result<Value, McpCommandError> {
    let entries = listing(reads).await?;
    let listed: Vec<(&str, Option<&str>)> = entries
        .iter()
        .map(|e| (e.name.as_str(), e.dir.as_deref()))
        .collect();
    let files: Vec<Value> = entries
        .iter()
        .map(|e| {
            let name = field(&e.name);
            // A name sanitising changes could not be asked for by its path.
            let path = (name == e.name && plain_file_name(&e.name))
                .then(|| server_read_path(&e.name, e.dir.as_deref(), &listed, &config.install_logs))
                .flatten();
            with_encoding(
                json!({
                    "name": name,
                    "dir": e.dir.as_deref().map(field),
                    "path": path,
                    "origin": e.origin.as_str(),
                    "size": e.size,
                    "at": e.at,
                }),
                &e.name,
            )
        })
        .collect();
    Ok(json!({ "count": files.len(), "files": files }))
}

async fn published_file_read(
    session: &McpSession,
    reads: &Reads<'_>,
    config: &Config,
    path: &str,
    offset: usize,
    limit: Option<usize>,
    with_note: bool,
) -> Result<Value, McpCommandError> {
    let rrid = reads.rrid;
    let install_logs: &Path = &config.install_logs;
    let rel = readable_report_path(path, install_logs)?;
    let entries = listing(reads).await?;
    let (dir, name) = match listed_dir(&rel, &entries, install_logs) {
        ListedDir::Dir(dir, name) => (dir, name),
        ListedDir::Missing => {
            return Err(refuse(format!(
                "TeReGen lists no file {} for {rrid}",
                one_line(&rel, Some(QUOTE_LIMIT))
            )));
        }
        ListedDir::NoDir => {
            return Err(refuse(format!(
                "{} is listed without a directory; this TeReGen has no endpoint for a single file",
                one_line(rel.rsplit('/').next().unwrap_or(&rel), Some(QUOTE_LIMIT))
            )));
        }
    };

    let max_input = session.max_input_bytes();
    let bytes = reads
        .guarded(
            &rel,
            reads.client.read_artifact(rrid, dir, &name, max_input),
        )
        .await?
        .map_err(|e| read_failure(rrid, &rel, e))?;

    let empty = bytes.is_empty();
    let window = (offset != 1 || limit.is_some()).then_some((offset, limit));
    let read = blocking(move || read_bytes(&bytes, max_input, window)).await??;
    let mut out = json!({ "path": rel, "dir": dir, "total_lines": read.line_count });
    if empty {
        out["empty"] = json!(true);
        out["message"] = json!(format!("{rel} is empty"));
    }
    if let Some(returned) = read.returned_lines {
        out["offset"] = json!(offset);
        out["returned_lines"] = json!(returned);
    }
    out["content"] = json!(fit_content(
        &out,
        read.content,
        session.max_output_bytes(),
        with_note
    ));
    Ok(out)
}

/// Bytes kept free for what [`dispatch_published_tool`] adds after the read
/// (`rrid`, `source`, `note`).
const ENVELOPE_RESERVE: usize = 128;
const NOTE_RESERVE: usize = 256;

/// `content` capped so the whole result fits `max_output` (`0`: no cap) as
/// JSON, keeping every other field rather than letting the outer wrap
/// flatten the result into one truncated string.
fn fit_content(out: &Value, content: String, max_output: usize, with_note: bool) -> String {
    if max_output == 0 {
        return content;
    }
    let reserve = ENVELOPE_RESERVE + if with_note { NOTE_RESERVE } else { 0 };
    let budget = max_output.saturating_sub(out.to_string().len() + reserve);
    let mut cap = budget;
    loop {
        let capped = cap_output(content.clone(), cap.max(1));
        // JSON escaping can grow the text; shrink until the escaped form fits.
        let escaped = Value::String(capped.clone()).to_string().len();
        if escaped <= budget || cap <= 1 {
            return capped;
        }
        cap = cap.saturating_sub((escaped - budget).max(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document_tools::dispatch_document_tool_scoped;

    /// Each tool records the canonical RRID it read as its audit scope, before
    /// any request, so an unreachable TeReGen still leaves it recorded.
    #[tokio::test]
    async fn each_tool_records_the_canonical_rrid_as_its_scope() {
        let mut config = Config::default();
        config.teregen_api_v2 = "http://127.0.0.1:1".to_owned();
        let session = McpSession::new(config);
        for name in NAMES {
            let mut kwargs = Map::new();
            kwargs.insert("rrid".to_owned(), json!("S:M:46455:423390"));
            if name == "published_file_read" {
                kwargs.insert("path".to_owned(), json!("checkers.log"));
            }
            let slot = ScopeSlot::new();
            let _ = dispatch_document_tool_scoped(&session, name, &kwargs, None, Some(&slot), None)
                .await;
            assert_eq!(
                slot.get(),
                Some(&CallScope::Unloaded(
                    "SUSE:Maintenance:46455:423390".to_owned()
                )),
                "{name}"
            );
        }
    }
}
