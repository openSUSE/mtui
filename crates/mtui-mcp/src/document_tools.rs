//! Hand-written `report_*` MCP tools over the report **document**.
//!
//! These read and write the report as data: one named section, or one issue,
//! at a time. A write is
//! validated locally (a typed parse of the whole candidate document, plus a
//! check that no key is silently dropped) and changes local state only;
//! `commit` uploads it.
//!
//! With no document loaded every `report_*` tool refuses; the `published_*`
//! tools read TeReGen's copy by RRID instead.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mtui_core::ReportAccess;
use mtui_datasources::teregen::{ArtifactEntry, TeregenV2, TeregenV2Error};
use mtui_testreport::{
    PendingEdits, RestoreError, RevisionError, SaveError, SaveJob, SavedEdits, TestReportBase,
};
use mtui_types::report_document::patch::{self, Seams, Selector};
use mtui_types::report_document::statistics::Statistics;
use mtui_types::report_document::{Section, SectionWriteError, policy};
use mtui_types::sanitize::{MESSAGE_LIMIT, POINTER_LIMIT, QUOTE_LIMIT, one_line};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::report_files::{
    ListedDir, LocalLookup, list_local, listed_dir, read_bytes, resolve_local, server_dirs,
    server_read_path, stream_read, with_encoding,
};
use crate::session::{
    CallScope, DEFAULT_PROGRESS_INTERVAL, McpCommandError, McpSession, ProgressSink, ScopeSlot,
    record_scope, run_with_heartbeat, suspects,
};
use crate::slim::{cap_output, cap_saved_output};
use crate::tool_args::{TEMPLATE_NOTE, opt_str, refuse, reject_unknown_for, schema, template_prop};
use crate::tools::ToolDescriptor;
use crate::transfer_tools::resolve_rrid;
use crate::writers::{Claim, tag_schema};

const DOCUMENT_NOTE: &str =
    "Needs a loaded report document; without one it refuses (run load_template or regenerate).";

const UNCOMMITTED_NOTE: &str = "`source: \"uncommitted\"` reads the edits an earlier run saved instead \
     (see load_template's notice), with `differs` against the loaded document, so they can be \
     re-applied after `discard_authored`; it refuses when none is waiting. That reply carries \
     no `revision`, as the token names the loaded document.";

const WRITE_NOTE: &str = "Validated against the report schema locally, refused with the offending pointers, \
     applied to the loaded report, and saved to disk beside it so it survives a restart; `commit` \
     uploads it. A reply carrying `unsaved` was applied but not saved (the reason follows), so \
     commit soon. Refused while uncommitted edits an earlier run saved are waiting: run \
     load_template with restore_uncommitted or discard_authored first.";

const REVISION_NOTE: &str = "The reply carries `revision`, a token naming the loaded document's \
     content; pass it as a write's `if_revision`.";

const IF_REVISION_NOTE: &str = "With `if_revision`, the write is refused and nothing is written when the \
     document is no longer the one that `revision` names; the refusal names the current revision, \
     so read again before retrying. A write that lands replies with the new `revision` for the next \
     write. Leave it out to write whatever the document now holds.";

const LOG_REF_NOTE: &str = "In a `comment` field, `{{log:<host>:<n>}}` is replaced by entry <n> of <host>'s \
     command log as show_log numbers it (`log:<host>:<n>`): a fenced block with the command, its \
     output, exit code, runtime, start time and a seal that shows any later edit. `:lines=<a>-<b>`, \
     `:head=<n>` or `:tail=<n>` after <n> trims stdout. `{{file:<host>:<path>}}` is replaced by \
     the content `put` sent to <path> on <host> in this session, with its sha256 and a seal; \
     `:upload=<k>` picks the k-th upload of <path> (default: the last). In an issue or testing \
     comment, a fenced block with a command line and no reference is a report_check error \
     unless its first line is `[not from the mtui log: <why>]`.";

const LOG_REF_KEPT: &str = "Text sent back as stored is kept as it is; a reference newly written in any \
     other field, or one that does not resolve, refuses the whole write.";

const LOG_REF_FIELD: &str = "`value` is read even when it equals the stored text; a reference in any \
     other field, or one that does not resolve, refuses the write.";

const LOG_REF_NEW_ISSUE: &str = "`title` and `comment` are read even when they equal the stored text; \
     a reference in `title`, or one that does not resolve, refuses the write.";

fn no_document() -> McpCommandError {
    refuse("no report document loaded — run load_template or regenerate")
}

fn if_revision_prop() -> Value {
    json!({
        "type": "string",
        "description": "The `revision` the read this write is based on returned; refused when the document has changed since.",
    })
}

fn writer_prop() -> Value {
    tag_schema(
        "Tag naming this client as the template's writer, 1 to 64 ASCII letters, digits or `._:@-`: from then on a write with another tag, or none, is refused.",
    )
}

fn takeover_prop() -> Value {
    tag_schema(
        "With `writer`: the holder's tag to replace; refused when a third writer holds the template, ignored when nobody does.",
    )
}

fn access_refusal(access: ReportAccess, rrid: &str) -> McpCommandError {
    match access {
        ReportAccess::NotLoaded => refuse(format!("template not loaded: {rrid}")),
        ReportAccess::Busy => refuse(format!("template busy: {rrid}")),
    }
}

/// The document tool descriptors (transport-free).
#[must_use]
pub fn document_tool_descriptors() -> Vec<ToolDescriptor> {
    let section_prop = |sections: Vec<Section>, what: &str| {
        json!({
            "type": "string",
            "enum": sections.into_iter().map(Section::as_str).collect::<Vec<_>>(),
            "description": what,
        })
    };
    let issue_id_prop = |what: &str| json!({ "type": "string", "description": what });
    let source_prop = || {
        json!({
            "type": "string",
            "enum": ["local", "uncommitted"],
            "default": "local",
            "description": "`local`: the loaded document. `uncommitted`: the copy an earlier run saved, while load_template reports one waiting; read-only.",
        })
    };
    let value_prop = |what: &str, types: Value| {
        let mut prop = types;
        prop["description"] = json!(what);
        prop
    };

    let sections = ToolDescriptor {
        name: "report_sections".to_owned(),
        description: format!(
            "List the report document's sections (`name`, byte `size` — advisory, \
             `has_unanswered`) and its completeness: `complete`, and `unfilled`, the \
             RFC 6901 pointer of every null leaf. `dirty` is true while edits are not \
             yet uploaded by `commit`. {REVISION_NOTE} {DOCUMENT_NOTE} {TEMPLATE_NOTE}"
        ),
        input_schema: schema(vec![("template", template_prop())], &[]),
        read_only: true,
    };

    let section_read = ToolDescriptor {
        name: "report_section_read".to_owned(),
        description: format!(
            "Read one section of the report document as JSON (`data`). {REVISION_NOTE} \
             {UNCOMMITTED_NOTE} \
             {DOCUMENT_NOTE} {TEMPLATE_NOTE}"
        ),
        input_schema: schema(
            vec![
                (
                    "section",
                    section_prop(Section::ALL.to_vec(), "Section to read."),
                ),
                ("source", source_prop()),
                ("template", template_prop()),
            ],
            &["section"],
        ),
        read_only: true,
    };

    let writable: Vec<Section> = Section::ALL
        .into_iter()
        .filter(|s| s.is_tester_writable())
        .collect();
    let section_write = ToolDescriptor {
        name: "report_section_write".to_owned(),
        description: format!(
            "Replace one tester section of the report document with `value`. `update` and \
             `install` are pipeline-owned and refused; a section the report lacks (`review` \
             on a PI report) is refused; an `issues` write must keep exactly the same issue \
             keys (use report_issue_write for one entry); `new_issues` is the list of tester-filed \
             bugs and a write replaces it (report_new_issue_write changes one). {WRITE_NOTE} A later `export` \
             overwrites testing.install, testing.openqa and people.testers. {LOG_REF_NOTE} \
             {LOG_REF_KEPT} {IF_REVISION_NOTE} {DOCUMENT_NOTE} {TEMPLATE_NOTE}"
        ),
        input_schema: schema(
            vec![
                (
                    "section",
                    section_prop(writable, "Tester section to replace."),
                ),
                (
                    "value",
                    value_prop(
                        "The section's new JSON value, shaped as report_section_read returns it.",
                        json!({ "anyOf": [
                            { "type": "object" },
                            { "type": "array" },
                            { "type": "string" },
                        ] }),
                    ),
                ),
                ("if_revision", if_revision_prop()),
                ("writer", writer_prop()),
                ("takeover", takeover_prop()),
                ("template", template_prop()),
            ],
            &["section", "value"],
        ),
        read_only: false,
    };

    let nullable: Vec<Section> = Section::ALL
        .into_iter()
        .filter(|s| s.is_nullable())
        .collect();
    let section_clear = ToolDescriptor {
        name: "report_section_clear".to_owned(),
        description: format!(
            "Set `verdict` or `comment` back to unanswered (null), so report_sections lists it \
             as unfilled again; any other section is refused. Applied to local state only; \
             `commit` uploads it. {IF_REVISION_NOTE} {DOCUMENT_NOTE} {TEMPLATE_NOTE}"
        ),
        input_schema: schema(
            vec![
                (
                    "section",
                    section_prop(nullable, "Section to set back to unanswered."),
                ),
                ("if_revision", if_revision_prop()),
                ("writer", writer_prop()),
                ("takeover", takeover_prop()),
                ("template", template_prop()),
            ],
            &["section"],
        ),
        read_only: false,
    };

    let field_write = ToolDescriptor {
        name: "report_field_write".to_owned(),
        description: format!(
            "Set one tester field of the report document, addressed by its RFC 6901 `pointer` \
             as report_sections lists it under `unfilled` (e.g. `/testing/regression/comment`, \
             `/testing/install/verdict`, `/testing/install/checks/0/verdict`), without sending \
             the rest of its section back. `value` replaces that field and is taken as given: a \
             string is stored literally; a yes/no field (`/issues/<key>/reproducer`, \
             `/review/build_log/test_suite_passed`) takes `true` or `false`; a JSON `null` \
             clears the field back to unanswered, but the declared schema has no null arm, so a \
             client that builds its call from the schema cannot send one and clears a nested \
             field with report_section_write instead (`/verdict` and `/comment` with \
             report_section_clear). Only \
             the fields the report editor lets a tester edit are accepted; `export`'s check rows \
             (`refhost`, `before`, `after`) and testing.openqa are refused. The next `export` \
             rewrites every covered host's check row, its `verdict` included. An absent \
             testing.regression is created with its keys null first. {WRITE_NOTE} \
             {LOG_REF_NOTE} {LOG_REF_FIELD} {IF_REVISION_NOTE} {DOCUMENT_NOTE} {TEMPLATE_NOTE}"
        ),
        input_schema: schema(
            vec![
                (
                    "pointer",
                    json!({
                        "type": "string",
                        "description": "RFC 6901 pointer of the field, such as `/testing/regression/comment`.",
                    }),
                ),
                (
                    "value",
                    value_prop(
                        "The field's new value. `null` clears it but is not in this schema: from the schema, \
                         clear a nested field with report_section_write, `/verdict` or \
                         `/comment` with report_section_clear.",
                        json!({ "anyOf": [
                            { "type": "string" },
                            { "type": "boolean" },
                        ] }),
                    ),
                ),
                ("if_revision", if_revision_prop()),
                ("writer", writer_prop()),
                ("takeover", takeover_prop()),
                ("template", template_prop()),
            ],
            &["pointer", "value"],
        ),
        read_only: false,
    };

    let field_read = ToolDescriptor {
        name: "report_field_read".to_owned(),
        description: format!(
            "Read one field of the report document by its RFC 6901 `pointer`, such as one an \
             over-budget report_section_read or report_issue_read reply lists under `elided`. A \
             text field returns `size` (bytes), `total_lines`, `offset`, `returned_lines` and \
             `content`, its stored text exactly; `offset`/`limit` page a 1-indexed line window, \
             and a reply that stops early, at `limit` or at the `[mcp] max_output_bytes` budget, \
             carries `next_offset`, so concatenated pages are the whole field. A line over the \
             budget is cut and flagged with `cut_line` and `truncated`; its reply's \
             `next_offset` names the same line and `next_byte` the byte to resume it at, passed \
             back as `byte`. Any other field returns `value`; over the budget its largest text \
             fields come back as `elided` stubs, each read here by its pointer and `source`, \
             if any. Every page carries `revision`; pass it as a write's `if_revision`. \
             {UNCOMMITTED_NOTE} {DOCUMENT_NOTE} {TEMPLATE_NOTE}"
        ),
        input_schema: schema(
            vec![
                (
                    "pointer",
                    json!({
                        "type": "string",
                        "description": "RFC 6901 pointer of the field, such as `/testing/regression/comment`.",
                    }),
                ),
                (
                    "offset",
                    json!({ "type": "integer", "minimum": 1, "default": 1, "description": "1-based first line to return." }),
                ),
                (
                    "byte",
                    json!({ "type": "integer", "minimum": 0, "default": 0, "description": "Byte inside line `offset` to start at: a cut reply's `next_byte`." }),
                ),
                (
                    "limit",
                    json!({ "type": "integer", "minimum": 1, "description": "Max lines to return (default: to the end, within the output budget)." }),
                ),
                ("source", source_prop()),
                ("template", template_prop()),
            ],
            &["pointer"],
        ),
        read_only: true,
    };

    let field_patch = ToolDescriptor {
        name: "report_field_patch".to_owned(),
        description: format!(
            "Change part of one text field of the report document, addressed by its RFC 6901 \
             `pointer` as report_field_write takes it, without sending the rest of the field. \
             Give exactly one of `old_text`, matched byte for byte, spaces and line ends \
             included (report_field_read shows them), and `old_block`, `<host>:<n>`, a block a \
             log reference quoted, by its header `<host> (log:<host>:<n>)`, fences included. \
             Each of the `expected_occurrences` (default 1) occurrences is replaced by \
             `new_text`; an `old_block` replaced by an empty `new_text` takes its line break \
             with it. A text that does not occur, or occurs another number of times, refuses \
             naming the lines it is at, and nothing changes; so does a result over `[mcp] \
             max_input_bytes` that is larger than the stored field. The call is not \
             idempotent: retried after a lost reply, it applies again wherever `old_text` still \
             occurs, as when `new_text` contains it, so anchor `old_text` with text the \
             replacement removes. The reply carries the field's new \
             `size` and `total_lines`, `replaced`, `at_lines` (where each replacement starts \
             in the new text, the first 100, with `at_lines_truncated` when there are more), \
             and `blocks_removed`/`blocks_added`, the `<host>:<n>` of the \
             quoted blocks a replacement touched before and after it (a block edited in place \
             is in both). Only `new_text` is read for log references; `old_text` and the rest \
             of the field are taken literally, and a reference opening or closing `new_text` \
             gets a line of its own. {WRITE_NOTE} {LOG_REF_NOTE} A reference in any other \
             field, or one that does not resolve, refuses the patch. {IF_REVISION_NOTE} \
             {DOCUMENT_NOTE} {TEMPLATE_NOTE}"
        ),
        input_schema: schema(
            vec![
                (
                    "pointer",
                    json!({
                        "type": "string",
                        "description": "RFC 6901 pointer of a text field, such as `/testing/regression/comment`.",
                    }),
                ),
                (
                    "old_text",
                    json!({
                        "type": "string",
                        "description": "The stored text to replace, byte for byte; not with `old_block`.",
                    }),
                ),
                (
                    "old_block",
                    json!({
                        "type": "string",
                        "description": "`<host>:<n>`: the quoted log block to replace; not with `old_text`.",
                    }),
                ),
                (
                    "new_text",
                    json!({
                        "type": "string",
                        "description": "The replacement; empty deletes.",
                    }),
                ),
                (
                    "expected_occurrences",
                    json!({ "type": "integer", "minimum": 1, "default": 1, "description": "How many times the old text or block must occur; each is replaced." }),
                ),
                ("if_revision", if_revision_prop()),
                ("writer", writer_prop()),
                ("takeover", takeover_prop()),
                ("template", template_prop()),
            ],
            &["pointer", "new_text"],
        ),
        read_only: false,
    };

    let issue_read = ToolDescriptor {
        name: "report_issue_read".to_owned(),
        description: format!(
            "Without `issue_id`, list the report's issues (`id`, `title`, `status`, \
             `severity`, `new` — true for a tester-filed bug); with it, read that issue in full. \
             {REVISION_NOTE} {UNCOMMITTED_NOTE} {DOCUMENT_NOTE} {TEMPLATE_NOTE}"
        ),
        input_schema: schema(
            vec![
                (
                    "issue_id",
                    issue_id_prop("Issue key such as `bsc#1234567`; omit to list all."),
                ),
                ("source", source_prop()),
                ("template", template_prop()),
            ],
            &[],
        ),
        read_only: true,
    };

    let issue_write = ToolDescriptor {
        name: "report_issue_write".to_owned(),
        description: format!(
            "Replace one existing issue of the report document with `value`; the issue set \
             cannot grow or shrink (use report_new_issue_write / report_new_issue_delete for \
             tester-filed bugs). {WRITE_NOTE} {LOG_REF_NOTE} {LOG_REF_KEPT} {IF_REVISION_NOTE} \
             {DOCUMENT_NOTE} {TEMPLATE_NOTE}"
        ),
        input_schema: schema(
            vec![
                (
                    "issue_id",
                    issue_id_prop("Key of an existing issue, such as `bsc#1234567`."),
                ),
                (
                    "value",
                    value_prop(
                        "The issue's new JSON value, shaped as report_issue_read returns it.",
                        json!({ "type": "object" }),
                    ),
                ),
                ("if_revision", if_revision_prop()),
                ("writer", writer_prop()),
                ("takeover", takeover_prop()),
                ("template", template_prop()),
            ],
            &["issue_id", "value"],
        ),
        read_only: false,
    };

    let new_issue_write = ToolDescriptor {
        name: "report_new_issue_write".to_owned(),
        description: format!(
            "File a bug the tester found during validation, or update the `title`/`comment` \
             of one already filed (`new: true` in report_issue_read). An existing entry keeps \
             its reproducer, status and severity; an empty `comment` clears it. A pipeline \
             issue is refused: use report_issue_write for those. {WRITE_NOTE} {LOG_REF_NOTE} \
             {LOG_REF_NEW_ISSUE} {IF_REVISION_NOTE} {DOCUMENT_NOTE} {TEMPLATE_NOTE}"
        ),
        input_schema: schema(
            vec![
                (
                    "issue_id",
                    issue_id_prop("Bug key such as `bsc#1234567` (bsc, bnc, boo, jsc or ijsc)."),
                ),
                (
                    "title",
                    json!({ "type": "string", "description": "Bug summary." }),
                ),
                (
                    "comment",
                    json!({ "type": "string", "description": "Optional free text about the bug." }),
                ),
                ("if_revision", if_revision_prop()),
                ("writer", writer_prop()),
                ("takeover", takeover_prop()),
                ("template", template_prop()),
            ],
            &["issue_id", "title"],
        ),
        read_only: false,
    };

    let new_issue_delete = ToolDescriptor {
        name: "report_new_issue_delete".to_owned(),
        description: format!(
            "Remove a bug the tester filed with report_new_issue_write. Pipeline issues cannot \
             be removed and are refused. {WRITE_NOTE} {IF_REVISION_NOTE} {DOCUMENT_NOTE} \
             {TEMPLATE_NOTE}"
        ),
        input_schema: schema(
            vec![
                (
                    "issue_id",
                    issue_id_prop("Key of a tester-filed bug, such as `bsc#1234567`."),
                ),
                ("if_revision", if_revision_prop()),
                ("writer", writer_prop()),
                ("takeover", takeover_prop()),
                ("template", template_prop()),
            ],
            &["issue_id"],
        ),
        read_only: false,
    };

    let files = ToolDescriptor {
        name: "report_files".to_owned(),
        description: format!(
            "List the report directory's files — `build_checks/`, the install-log directory, \
             `results/` and `checkers.log` — each with its report-relative `path`, `name` and \
             `size`. `server` is the matching teregen artifact (`dir`, `origin`, `size`, `at`), or \
             null when the server has none; sizes differ until `commit` uploads. `server_only` \
             lists server files with no local copy, each with its `dir` and the `path` \
             report_file_read reads it from: null when a same-named copy in a preferred directory \
             answers every such path, the `dir` is missing or not one of `build_checks`, \
             `install_logs` and `uploads`, or the name is not a plain file name. A gzip-packed \
             `.gz` file, local or server, carries `\"encoding\": \"gzip\"`. A failed server \
             listing leaves the local list and sets `server_error`. {DOCUMENT_NOTE} {TEMPLATE_NOTE}"
        ),
        input_schema: schema(vec![("template", template_prop())], &[]),
        read_only: true,
    };

    let file_read = ToolDescriptor {
        name: "report_file_read".to_owned(),
        description: format!(
            "Read one report file as text: `content` and `total_lines`. `path` is relative to \
             the report directory and must be `checkers.log` or sit directly in `build_checks/`, \
             the install-log directory or `results/` (see report_files). `offset`/`limit` page a \
             1-indexed line window; a window also returns `offset` and `returned_lines`. A file with \
             no local copy falls back to the server's, and the result then carries \
             `\"source\": \"server\"`. A gzip file is read decompressed, and a `.log` path with \
             no plain file reads its packed `.log.gz`. {DOCUMENT_NOTE} {TEMPLATE_NOTE}"
        ),
        input_schema: schema(
            vec![
                (
                    "path",
                    json!({ "type": "string", "description": "Report-directory-relative file, e.g. `install_logs/<host>.log` or `checkers.log`." }),
                ),
                (
                    "offset",
                    json!({ "type": "integer", "minimum": 1, "default": 1, "description": "1-based first line to return." }),
                ),
                (
                    "limit",
                    json!({ "type": "integer", "minimum": 0, "description": "Max lines to return (default: to end of file)." }),
                ),
                ("template", template_prop()),
            ],
            &["path"],
        ),
        read_only: true,
    };

    let statistics_write = ToolDescriptor {
        name: "report_statistics_write".to_owned(),
        description: format!(
            "Merge `statistics`, parts of the report's `statistics` section (`time`: \
             `timeline`, `wall`, `by_phase`, `by_activity`, `rounds`, `waits`, `host_time`; \
             `tokens`: `model`, `harness`, `attribution`, `by_phase`, `by_activity`, `rounds`, \
             `by_tool`), into this session's copy for the template: a value written here wins \
             over an earlier one and over TeReGen's, part by part, and a part only TeReGen holds \
             is kept. A list (`rounds`, `by_tool`, a `model` list) is one part: one written here that differs \
             from what mtui read of TeReGen's replaces that list on upload, so a key mtui does \
             not model inside TeReGen's items, or an item or model name mtui left out of the \
             list, is not sent back. A part the report schema would refuse, one that cannot be read, a key mtui does not model, or a text \
             holding a control character (DEL and C1 included) other than tab, newline and carriage return, an \
             invisible format character (a bidi control, a zero-width character or a soft hyphen, say) or a \
             line or paragraph separator (U+2028, U+2029) is dropped and named in `dropped` (with a `by_tool` name goes its item; a `rounds` or `by_tool` list whose items were all dropped is not written, one sent empty is). An object the schema accepts, outside a list, counts as nothing when it holds nothing, and the call is refused only when nothing fits. mtui \
             adds the `waits.session_busy` and per-host `host_time` it measured; `tokens.by_tool` \
             is the client's to fill. Kept in memory while the template is loaded; `commit` \
             sends it and report_statistics_sync back-fills it. Refused, storing nothing, while \
             TeReGen's schema is not confirmed to serve the section. {DOCUMENT_NOTE} \
             {TEMPLATE_NOTE}"
        ),
        input_schema: schema(
            vec![
                (
                    "statistics",
                    json!({ "type": "object", "description": "Parts of the `statistics` section, e.g. `{\"tokens\": {\"harness\": \"opencode\"}}`." }),
                ),
                ("template", template_prop()),
            ],
            &["statistics"],
        ),
        read_only: false,
    };

    let statistics_read = ToolDescriptor {
        name: "report_statistics_read".to_owned(),
        description: format!(
            "Read the parts mtui reads of the report's `statistics` section as `commit` would \
             send it now: report_statistics_write's parts laid over what mtui measured, laid \
             over TeReGen's copy. `statistics` is null when mtui has nothing to add and read \
             nothing. Parts of TeReGen's section mtui does not model or cannot read, and a `harness`, a `model` name or a `by_tool` item (its counts too) holding a \
             character report_statistics_write drops a text for, and, outside a list, an empty object, are sent \
             back but not shown, and `waits.session_busy` is as last measured by report_statistics_write, \
             report_statistics_sync or `commit`. The reply is not input for \
             report_statistics_write: write only the parts the client owns, because a \
             written-back `waits` or `host_time` replaces what mtui measures later. A list \
             (`rounds`, `by_tool`, a `model` list) written back with a change replaces TeReGen's list on \
             upload, so the keys mtui does not model inside TeReGen's items, and the items and \
             model names mtui left out of the list, none of which this reply shows, are not sent back. `served` \
             is whether TeReGen's schema was confirmed to serve the section; when false, \
             `statistics` is what mtui read of TeReGen's copy alone and `not_served` says so. \
             {DOCUMENT_NOTE} {TEMPLATE_NOTE}"
        ),
        input_schema: schema(vec![("template", template_prop())], &[]),
        read_only: true,
    };

    let statistics_sync = ToolDescriptor {
        name: "report_statistics_sync".to_owned(),
        description: "Write each loaded template's statistics (report_statistics_write's, laid \
             over what mtui measured) to TeReGen: every loaded template whose section TeReGen \
             serves is written on each call when there is something to send, decided reports \
             included. Each is written onto \
             TeReGen's current copy, so uncommitted document edits are not sent, and parts of \
             the section mtui does not model go back as TeReGen holds them. `results` names \
             each template: `stored`, `nothing to send` (also when TeReGen's copy already \
             holds it, which is not written again), or why it was refused; a refused \
             template keeps its copy. A minimal report (`install.no_targets`) whose TeReGen \
             copy holds no tester content is `skipped: ...`: the write would stop TeReGen \
             replacing it with the full report. Its statistics go with the report's next `commit`; do not \
             `commit` for them alone. `not_served` names the templates whose schema was not \
             confirmed to serve the section; nothing is uploaded for them. A cancel stops the \
             call before the next template; one already being written is finished. Refused when no report is \
             loaded."
            .to_owned(),
        input_schema: schema(vec![], &[]),
        read_only: false,
    };

    vec![
        sections,
        section_read,
        section_write,
        section_clear,
        field_write,
        field_read,
        field_patch,
        issue_read,
        issue_write,
        new_issue_write,
        new_issue_delete,
        files,
        file_read,
        statistics_write,
        statistics_read,
        statistics_sync,
    ]
    .into_iter()
    .chain(crate::published_tools::published_tool_descriptors())
    .collect()
}

/// Dispatch a document tool by name, heartbeat-wrapped when a sink is given.
///
/// # Errors
/// [`McpCommandError`] for an unknown tool, a bad argument, no loaded
/// document, a busy template, or a refused write.
pub async fn dispatch_document_tool(
    session: &McpSession,
    name: &str,
    kwargs: &Map<String, Value>,
    sink: Option<&dyn ProgressSink>,
) -> Result<Value, McpCommandError> {
    dispatch_document_tool_scoped(session, name, kwargs, sink, None, None).await
}

/// [`dispatch_document_tool`] whose network reads stop once `cancel` fires.
///
/// # Errors
/// As [`dispatch_document_tool`], plus a refusal naming the read a cancel
/// stopped.
pub async fn dispatch_document_tool_cancellable(
    session: &McpSession,
    name: &str,
    kwargs: &Map<String, Value>,
    sink: Option<&dyn ProgressSink>,
    cancel: &CancellationToken,
) -> Result<Value, McpCommandError> {
    dispatch_document_tool_scoped(session, name, kwargs, sink, None, Some(cancel)).await
}

/// [`dispatch_document_tool`], filling `ran_under`, when given, with the
/// template the tool resolved under its lock, and racing the `published_*`
/// reads against `cancel`.
pub(crate) async fn dispatch_document_tool_scoped(
    session: &McpSession,
    name: &str,
    kwargs: &Map<String, Value>,
    sink: Option<&dyn ProgressSink>,
    ran_under: Option<&ScopeSlot>,
    cancel: Option<&CancellationToken>,
) -> Result<Value, McpCommandError> {
    let body = dispatch_document_tool_inner(session, name, kwargs, ran_under, cancel);
    run_with_heartbeat(body, sink, name, DEFAULT_PROGRESS_INTERVAL).await
}

async fn dispatch_document_tool_inner(
    session: &McpSession,
    name: &str,
    kwargs: &Map<String, Value>,
    ran_under: Option<&ScopeSlot>,
    cancel: Option<&CancellationToken>,
) -> Result<Value, McpCommandError> {
    reject_unknown_for(kwargs, document_tool_descriptors(), name)?;
    if let Some(out) =
        crate::published_tools::dispatch_published_tool(session, name, kwargs, cancel, ran_under)
            .await
    {
        return Ok(capped(session, out?));
    }

    let template = opt_str(kwargs, "template")?;
    let terms = Terms {
        if_revision: opt_str(kwargs, "if_revision")?,
        claim: Claim::from_kwargs(kwargs)?,
    };
    let out = match name {
        "report_sections" => report_sections(session, template, ran_under).await?,
        "report_section_read" => {
            let section = section_arg(kwargs)?;
            let source = source_arg(kwargs)?;
            let out = report_section_read(session, section, source, template, ran_under).await?;
            elide_to_fit(
                out,
                "data",
                &format!("/{section}"),
                source,
                session.max_output_bytes(),
            )
        }
        "report_section_write" => {
            let section = section_arg(kwargs)?;
            // A pipeline-owned section takes its value as given, so the write
            // refuses it as read-only rather than for its shape.
            let value = value_arg(
                kwargs,
                section.is_tester_writable()
                    && !matches!(section, Section::Verdict | Section::Comment),
            )?;
            report_section_write(session, section, value, template, terms, ran_under).await?
        }
        "report_section_clear" => {
            let section = section_arg(kwargs)?;
            if !section.is_nullable() {
                return Err(refuse(format!(
                    "section {section} cannot be cleared: only verdict and comment can be unanswered"
                )));
            }
            report_section_write(session, section, Value::Null, template, terms, ran_under).await?
        }
        "report_field_write" => {
            let pointer =
                opt_str(kwargs, "pointer")?.ok_or_else(|| refuse("`pointer` is required"))?;
            let value = value_arg(kwargs, false)?;
            report_field_write(session, pointer, value, template, terms, ran_under).await?
        }
        "report_field_read" => {
            let pointer =
                opt_str(kwargs, "pointer")?.ok_or_else(|| refuse("`pointer` is required"))?;
            let offset = uint_arg(kwargs, "offset")?.unwrap_or(1);
            if offset < 1 {
                return Err(refuse(format!("offset must be >= 1 (got {offset})")));
            }
            let byte = uint_arg(kwargs, "byte")?.unwrap_or(0);
            let limit = uint_arg(kwargs, "limit")?;
            if limit == Some(0) {
                return Err(refuse("limit must be >= 1 (got 0)"));
            }
            let source = source_arg(kwargs)?;
            let window = (offset, byte, limit);
            report_field_read(session, pointer, source, window, template, ran_under).await?
        }
        "report_field_patch" => {
            let pointer =
                opt_str(kwargs, "pointer")?.ok_or_else(|| refuse("`pointer` is required"))?;
            let new_text =
                opt_str(kwargs, "new_text")?.ok_or_else(|| refuse("`new_text` is required"))?;
            let selector = match (opt_str(kwargs, "old_text")?, opt_str(kwargs, "old_block")?) {
                (Some(old), None) => Selector::Text(old),
                (None, Some(block)) => Selector::block(block).map_err(|e| refuse(e.to_string()))?,
                _ => return Err(refuse("give exactly one of old_text and old_block")),
            };
            let expected = uint_arg(kwargs, "expected_occurrences")?.unwrap_or(1);
            if expected < 1 {
                return Err(refuse(format!(
                    "expected_occurrences must be >= 1 (got {expected})"
                )));
            }
            report_field_patch(
                session, pointer, selector, new_text, expected, template, terms, ran_under,
            )
            .await?
        }
        "report_issue_read" => {
            let issue_id = opt_str(kwargs, "issue_id")?;
            let source = source_arg(kwargs)?;
            let out = report_issue_read(session, issue_id, source, template, ran_under).await?;
            match issue_id {
                Some(id) => elide_to_fit(
                    out,
                    "issue",
                    &issue_pointer(id),
                    source,
                    session.max_output_bytes(),
                ),
                None => out,
            }
        }
        "report_issue_write" => {
            let issue_id =
                opt_str(kwargs, "issue_id")?.ok_or_else(|| refuse("`issue_id` is required"))?;
            let value = value_arg(kwargs, true)?;
            report_issue_write(session, issue_id, value, template, terms, ran_under).await?
        }
        "report_new_issue_write" => {
            let issue_id =
                opt_str(kwargs, "issue_id")?.ok_or_else(|| refuse("`issue_id` is required"))?;
            let title = opt_str(kwargs, "title")?.ok_or_else(|| refuse("`title` is required"))?;
            let comment = opt_str(kwargs, "comment")?;
            report_new_issue_write(
                session, issue_id, title, comment, template, terms, ran_under,
            )
            .await?
        }
        "report_new_issue_delete" => {
            let issue_id =
                opt_str(kwargs, "issue_id")?.ok_or_else(|| refuse("`issue_id` is required"))?;
            report_new_issue_delete(session, issue_id, template, terms, ran_under).await?
        }
        "report_statistics_write" => {
            let value = kwargs
                .get("statistics")
                .filter(|v| v.is_object())
                .cloned()
                .ok_or_else(|| refuse("`statistics` must be an object"))?;
            report_statistics_write(session, value, template, ran_under).await?
        }
        "report_statistics_read" => report_statistics_read(session, template, ran_under).await?,
        "report_statistics_sync" => report_statistics_sync(session, cancel, ran_under).await?,
        "report_files" => report_files(session, template, ran_under).await?,
        "report_file_read" => {
            let path = opt_str(kwargs, "path")?.ok_or_else(|| refuse("`path` is required"))?;
            let offset = uint_arg(kwargs, "offset")?.unwrap_or(1);
            if offset < 1 {
                return Err(refuse(format!("offset must be >= 1 (got {offset})")));
            }
            let limit = uint_arg(kwargs, "limit")?;
            report_file_read(session, path, offset, limit, template, ran_under).await?
        }
        other => return Err(refuse(format!("unknown document tool: {other}"))),
    };
    Ok(capped(session, out))
}

/// A non-negative integer argument; absent or `null` is `None`.
pub(crate) fn uint_arg(
    kwargs: &Map<String, Value>,
    key: &str,
) -> Result<Option<usize>, McpCommandError> {
    match kwargs.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => match n.as_i64() {
            Some(v) if v >= 0 => Ok(Some(v as usize)),
            Some(v) => Err(refuse(format!("{key} must be >= 0 (got {v})"))),
            None => Err(refuse(format!("{key} must be an integer"))),
        },
        Some(other) => Err(refuse(format!(
            "{key} must be an integer, got {}",
            one_line(&other.to_string(), Some(QUOTE_LIMIT))
        ))),
    }
}

/// Which copy of the document a read serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    /// The loaded document.
    Local,
    /// The copy an earlier run saved, still waiting.
    Uncommitted,
}

fn source_arg(kwargs: &Map<String, Value>) -> Result<Source, McpCommandError> {
    match opt_str(kwargs, "source")? {
        None | Some("local") => Ok(Source::Local),
        Some("uncommitted") => Ok(Source::Uncommitted),
        Some(other) => Err(refuse(format!(
            "`source` must be `local` or `uncommitted` (got {:?})",
            one_line(other, Some(64))
        ))),
    }
}

/// The waiting saved copy of `id`'s report, as load_template checked it.
fn saved_for_read<'a>(
    base: &'a TestReportBase,
    id: &str,
) -> Result<(&'a PendingEdits, &'a SavedEdits), McpCommandError> {
    base.pending_saved().map_err(|e| match e {
        RestoreError::NothingSaved => refuse(format!(
            "no uncommitted edits from an earlier run are waiting for {id}; the loaded \
             document (source \"local\") is the only copy"
        )),
        RestoreError::Held(path) => refuse(format!(
            "the uncommitted edits in {} belong to another running mtui; read them from that mtui",
            path.display()
        )),
        RestoreError::Unreadable { path, reason } => refuse(format!(
            "the saved edits in {} cannot be read: {}; load_template with discard_authored \
             deletes them",
            path.display(),
            one_line(&reason, Some(200))
        )),
        e @ (RestoreError::BaseChanged | RestoreError::Refused(_)) => refuse(e.to_string()),
    })
}

pub(crate) fn section_arg(kwargs: &Map<String, Value>) -> Result<Section, McpCommandError> {
    opt_str(kwargs, "section")?
        .ok_or_else(|| refuse("`section` is required"))?
        .parse()
        .map_err(|e: mtui_types::report_document::UnknownSectionError| refuse(e.to_string()))
}

/// `value` is any JSON, `null` included (an unanswered `verdict`), so only its
/// absence is refused. For a `container` target a string holding a JSON object
/// or array is decoded, as some clients send nested values stringified; any
/// other string is refused, as no container target takes one.
fn value_arg(kwargs: &Map<String, Value>, container: bool) -> Result<Value, McpCommandError> {
    let value = kwargs
        .get("value")
        .ok_or_else(|| refuse("`value` is required"))?;
    let text = match value {
        Value::String(text) if container => text,
        _ => return Ok(value.clone()),
    };
    // Neither refusal quotes `text`: it can run to kilobytes.
    let kind = match serde_json::from_str(text) {
        Ok(decoded @ (Value::Object(_) | Value::Array(_))) => return Ok(decoded),
        Err(e) => {
            return Err(refuse(format!(
                "`value` is a string that is not valid JSON: {e}"
            )));
        }
        Ok(Value::String(_)) => "string",
        Ok(Value::Number(_)) => "number",
        Ok(Value::Bool(_)) => "boolean",
        Ok(Value::Null) => "null",
    };
    Err(refuse(format!(
        "`value` is a string holding a JSON {kind}, not an object or array"
    )))
}

/// Bounds an over-budget result without breaking its JSON: the capped text
/// travels in `content`, flagged, with the full byte count.
fn capped(session: &McpSession, value: Value) -> Value {
    let text = value.to_string();
    let cap = session.max_output_bytes();
    if cap == 0 || text.len() <= cap {
        return value;
    }
    let saved = value.get("source").and_then(Value::as_str) == Some("uncommitted");
    let size = text.len();
    let content = if saved {
        cap_saved_output(text, cap)
    } else {
        cap_output(text, cap)
    };
    let mut out = json!({ "truncated": true, "size": size, "content": content });
    // A cut reply still names its document and revision, so the next write can carry
    // `if_revision`, and which copy it read.
    for key in ["id", "revision", "source", "differs"] {
        if let Some(v) = value.get(key) {
            out[key] = v.clone();
        }
    }
    out
}

/// Runs `f` on the target report's base state under the template's scoped
/// lock, with the session mutex held only for the closure.
async fn read_base<R>(
    session: &McpSession,
    template: Option<&str>,
    ran_under: Option<&ScopeSlot>,
    f: impl FnOnce(&TestReportBase) -> Result<R, McpCommandError>,
) -> Result<R, McpCommandError> {
    let _scope = session.target_lock(template).await?;
    let guard = session.session().lock().await;
    let rrid = resolve_rrid(&guard, template)?;
    record_scope(ran_under, || CallScope::Templates(vec![rrid.clone()]));
    guard
        .with_report(&rrid, |report| f(report.base()))
        .map_err(|access| access_refusal(access, &rrid))?
}

/// The mutable counterpart of [`read_base`].
async fn write_base(
    session: &McpSession,
    template: Option<&str>,
    terms: Terms<'_>,
    ran_under: Option<&ScopeSlot>,
    f: impl FnOnce(&mut TestReportBase) -> Result<Written, McpCommandError>,
) -> Result<Value, McpCommandError> {
    write_expanded(
        session,
        template,
        terms,
        ran_under,
        "",
        Value::Null,
        true,
        |base, _| f(base),
    )
    .await
}

/// What a write must meet before it is applied.
#[derive(Clone, Copy)]
struct Terms<'a> {
    if_revision: Option<&'a str>,
    claim: Claim<'a>,
}

/// A write's reply, and the save of the document it changed.
type Written = (Value, Result<Option<SaveJob>, SaveError>);

/// [`write_base`] handing `f` the client's `value`, written at the document
/// pointer `at`, with its log references expanded from the target template's
/// protocol, under the same locks, so a reference that does not resolve or
/// stands outside a comment field leaves the document untouched. With
/// `keep_stored`, a string equal to the stored one is kept as it is. With
/// `if_revision`, a document whose revision differs refuses before anything
/// is written; the reply carries the revision `f` left. A template another
/// writer tag holds refuses before that, and only a write that was applied
/// takes or moves the hold.
///
/// The save of the changed document runs on a blocking thread after the
/// session mutex is released; the template's scoped lock stays held, so it
/// stays ordered against that template's commit. The reply is built only once
/// the save finished, so a reply without `unsaved` means the edit is on disk.
#[allow(clippy::too_many_arguments)]
async fn write_expanded(
    session: &McpSession,
    template: Option<&str>,
    terms: Terms<'_>,
    ran_under: Option<&ScopeSlot>,
    at: &str,
    value: Value,
    keep_stored: bool,
    f: impl FnOnce(&mut TestReportBase, Value) -> Result<Written, McpCommandError>,
) -> Result<Value, McpCommandError> {
    let _scope = session.target_lock(template).await?;
    let mut guard = session.session().lock().await;
    let rrid = resolve_rrid(&guard, template)?;
    record_scope(ran_under, || CallScope::Templates(vec![rrid.clone()]));
    if let Some(refusal) = session.quarantined(&guard, std::slice::from_ref(&rrid)) {
        return Err(refusal);
    }
    let entry = guard.templates.handle(&rrid).map(|e| Arc::downgrade(&e));
    if let Some(entry) = &entry {
        session.writers().admit(&rrid, entry, terms.claim)?;
    }
    if let Some(given) = terms.if_revision {
        guard
            .with_report(&rrid, |report| report.base().check_revision(given))
            .map_err(|access| access_refusal(access, &rrid))?
            .map_err(stale_refusal)?;
    }
    let suspected = suspects(&guard, &CallScope::Templates(vec![rrid.clone()]));
    session
        .quarantining(suspected, async move {
            let max = session.max_input_bytes();
            let value = if keep_stored {
                guard.expand_log_refs(&rrid, at, value, max)
            } else {
                guard.expand_written_log_refs(&rrid, at, value, max)
            }
            .map_err(|e| refuse(e.to_string()))?;
            let (reply, save) = guard
                .with_report_mut(&rrid, |report| {
                    let base = report.base_mut();
                    if let Some(refusal) = base.pending_refusal() {
                        return Err(refuse(refusal.to_string()));
                    }
                    let (mut reply, save) = f(base, value)?;
                    if let Some(revision) = revision_of(base) {
                        reply["revision"] = json!(revision);
                    }
                    Ok((reply, save))
                })
                .map_err(|access| access_refusal(access, &rrid))??;
            if let Some(entry) = entry {
                session.writers().hold(entry, terms.claim);
            }
            drop(guard);
            let saved = match save {
                Ok(Some(job)) => match crate::panic_guard::join_blocking({
                    let armed = crate::panic_guard::trip_armed();
                    move || {
                        crate::panic_guard::trip(armed);
                        job.run()
                    }
                })
                .await
                {
                    Ok(done) => done.map(drop).map_err(|e| e.to_string()),
                    Err(e) => Err(format!("the save did not finish: {e}")),
                },
                Ok(None) => Ok(()),
                Err(e) => Err(e.to_string()),
            };
            Ok(noting_unsaved(reply, saved))
        })
        .await
}

fn stale_refusal(err: RevisionError) -> McpCommandError {
    match err {
        RevisionError::Mismatch(m) => refuse(format!(
            "{m}; nothing was written. Read the current content again and retry with its revision"
        )),
        RevisionError::Unhashable(_) => refuse(format!("{err}; nothing was written")),
    }
}

/// The loaded document's revision; `None` without a document, or when it
/// cannot be computed, which never fails the read or the applied write.
fn revision_of(base: &TestReportBase) -> Option<String> {
    match base.document_revision()? {
        Ok(revision) => Some(revision),
        Err(e) => {
            tracing::warn!("the report's revision could not be computed: {e}");
            None
        }
    }
}

/// `out` with the loaded document's `revision`.
fn with_revision(mut out: Value, base: &TestReportBase) -> Value {
    if let Some(revision) = revision_of(base) {
        out["revision"] = json!(revision);
    }
    out
}

/// `out` with an `unsaved` note when the write that produced it was not
/// saved to disk.
fn noting_unsaved(mut out: Value, saved: Result<(), String>) -> Value {
    if let Err(e) = saved {
        out["unsaved"] = json!(format!("{e}; the edit is held in memory only until commit"));
    }
    out
}

/// What the file tools need from a report, copied out so the session mutex is
/// released before any file or network I/O.
struct FileScope {
    id: String,
    dir: PathBuf,
    install_logs: PathBuf,
    client: Result<TeregenV2, String>,
}

/// Snapshots the target report's [`FileScope`]. The caller holds the
/// template's scoped lock for the whole call.
async fn file_scope(
    session: &McpSession,
    template: Option<&str>,
    ran_under: Option<&ScopeSlot>,
) -> Result<FileScope, McpCommandError> {
    let guard = session.session().lock().await;
    let rrid = resolve_rrid(&guard, template)?;
    record_scope(ran_under, || CallScope::Templates(vec![rrid.clone()]));
    let (id, dir) = guard
        .with_report(&rrid, |report| {
            let base = report.base();
            let doc = base.document.as_ref().ok_or_else(no_document)?;
            let dir = base
                .path
                .as_deref()
                .and_then(Path::parent)
                .ok_or_else(|| refuse("the report has no working directory"))?;
            Ok::<_, McpCommandError>((doc.id.clone(), dir.to_path_buf()))
        })
        .map_err(|access| access_refusal(access, &rrid))??;
    Ok(FileScope {
        id,
        dir,
        install_logs: guard.config.install_logs.clone(),
        client: guard
            .http_client()
            .map(|http| TeregenV2::with_client(http, &guard.config.teregen_api_v2))
            .map_err(|e| e.to_string()),
    })
}

async fn server_listing(
    client: &Result<TeregenV2, String>,
    id: &str,
) -> Result<Vec<ArtifactEntry>, String> {
    let client = client.as_ref().map_err(Clone::clone)?;
    client.list_artifacts(id).await.map_err(|e| e.to_string())
}

/// Fetches the server's copy of the report file `rel` that has no local one,
/// found through the listing in the first server directory that holds it.
async fn read_from_server(
    client: &Result<TeregenV2, String>,
    id: &str,
    rel: &str,
    install_logs: &Path,
    max_bytes: usize,
) -> Result<Vec<u8>, McpCommandError> {
    let missing = || {
        refuse(format!(
            "no such file in the report directory: {}",
            one_line(rel, Some(QUOTE_LIMIT))
        ))
    };
    let name = rel.rsplit('/').next().unwrap_or(rel);
    let entries = server_listing(client, id)
        .await
        .map_err(|e| refuse(format!("{} (server listing failed: {e})", missing())))?;
    let (dir, name) = match listed_dir(rel, &entries, install_logs) {
        ListedDir::Dir(dir, name) => (dir, name),
        ListedDir::Missing => return Err(missing()),
        ListedDir::NoDir => {
            return Err(refuse(format!(
                "{} exists only on the server; TeReGen has no endpoint for a single server-only file",
                one_line(name, Some(QUOTE_LIMIT))
            )));
        }
    };

    let client = client.as_ref().map_err(|e| refuse(e.clone()))?;
    client
        .read_artifact(id, dir, &name, max_bytes)
        .await
        .map_err(|e| match e {
            TeregenV2Error::NotFound => missing(),
            TeregenV2Error::Generating => refuse("the report is generating; retry shortly"),
            TeregenV2Error::Busy => {
                refuse("the server is committing an earlier upload; retry shortly")
            }
            other => refuse(format!(
                "failed to read {} from the server: {}",
                one_line(rel, Some(QUOTE_LIMIT)),
                one_line(&other.to_string(), Some(MESSAGE_LIMIT))
            )),
        })
}

pub(crate) async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, McpCommandError> {
    let armed = crate::panic_guard::trip_armed();
    crate::panic_guard::join_blocking(move || {
        crate::panic_guard::trip(armed);
        f()
    })
    .await
    .map_err(|e| refuse(format!("file task failed: {e}")))
}

async fn report_files(
    session: &McpSession,
    template: Option<&str>,
    ran_under: Option<&ScopeSlot>,
) -> Result<Value, McpCommandError> {
    let _scope = session.target_lock(template).await?;
    let FileScope {
        id,
        dir,
        install_logs,
        client,
    } = file_scope(session, template, ran_under).await?;

    let logs = install_logs.clone();
    let local = blocking(move || list_local(&dir, &logs)).await?;
    let (server, server_error) = match server_listing(&client, &id).await {
        Ok(entries) => (entries, None),
        Err(e) => (Vec::new(), Some(e)),
    };
    let artifact = |e: &ArtifactEntry| {
        with_encoding(
            json!({ "dir": e.dir, "origin": e.origin.as_str(), "size": e.size, "at": e.at }),
            &e.name,
        )
    };
    // `report_file_read` reads a local file's path from these server
    // directories, preferred first; a server that predates `dir` is matched by
    // name alone, behind any entry that names its directory.
    let preference = |e: &ArtifactEntry, path: &str| -> Option<usize> {
        let dirs = server_dirs(path, &install_logs);
        match e.dir.as_deref() {
            Some(d) => dirs.iter().position(|x| *x == d),
            None => Some(dirs.len()),
        }
    };

    let files: Vec<Value> = local
        .iter()
        .map(|f| {
            let matched = server
                .iter()
                .filter(|e| e.name == f.name)
                .filter_map(|e| preference(e, &f.path).map(|rank| (rank, e)))
                .min_by_key(|(rank, _)| *rank)
                .map(|(_, e)| artifact(e));
            with_encoding(
                json!({
                    "path": f.path,
                    "name": f.name,
                    "size": f.size,
                    "server": matched,
                }),
                &f.name,
            )
        })
        .collect();
    // A server copy that a local file of the same name would be read in place
    // of stays unlisted.
    let shadowed = |e: &ArtifactEntry| {
        local
            .iter()
            .any(|f| f.name == e.name && preference(e, &f.path).is_some())
    };
    let by_key: BTreeMap<(&str, Option<&str>), &ArtifactEntry> = server
        .iter()
        .filter(|e| !shadowed(e))
        .map(|e| ((e.name.as_str(), e.dir.as_deref()), e))
        .collect();
    let listed: Vec<(&str, Option<&str>)> = server
        .iter()
        .map(|e| (e.name.as_str(), e.dir.as_deref()))
        .collect();
    let server_only: Vec<Value> = by_key
        .iter()
        .map(|((name, dir), e)| {
            with_encoding(
                json!({
                    "name": name,
                    "dir": e.dir,
                    "path": server_read_path(name, *dir, &listed, &install_logs),
                    "origin": e.origin.as_str(),
                    "size": e.size,
                    "at": e.at,
                }),
                name,
            )
        })
        .collect();

    let mut out = json!({ "id": id, "files": files, "server_only": server_only });
    if let Some(err) = server_error {
        out["server_error"] = Value::String(err);
    }
    Ok(out)
}

async fn report_file_read(
    session: &McpSession,
    path: &str,
    offset: usize,
    limit: Option<usize>,
    template: Option<&str>,
    ran_under: Option<&ScopeSlot>,
) -> Result<Value, McpCommandError> {
    let _scope = session.target_lock(template).await?;
    let FileScope {
        id,
        dir,
        install_logs,
        client,
    } = file_scope(session, template, ran_under).await?;

    let rel = path.to_owned();
    let logs = install_logs.clone();
    let (lookup, rel) = blocking(move || resolve_local(&dir, &logs, &rel)).await??;

    let window = (offset != 1 || limit.is_some()).then_some((offset, limit));
    let max_input = session.max_input_bytes();
    let (read, source) = match lookup {
        LocalLookup::Found(file) => {
            let (read, _) = blocking(move || stream_read(&file, max_input, window)).await??;
            (read, None)
        }
        LocalLookup::Missing => {
            let bytes = read_from_server(&client, &id, &rel, &install_logs, max_input).await?;
            let read = blocking(move || read_bytes(&bytes, max_input, window)).await??;
            (read, Some("server"))
        }
    };
    let content = cap_output(read.content, session.max_output_bytes());

    let mut out = json!({
        "id": id,
        "path": rel,
        "total_lines": read.line_count,
        "content": content,
    });
    if let Some(source) = source {
        out["source"] = json!(source);
    }
    if let Some(returned) = read.returned_lines {
        out["offset"] = json!(offset);
        out["returned_lines"] = json!(returned);
    }
    Ok(out)
}

async fn report_sections(
    session: &McpSession,
    template: Option<&str>,
    ran_under: Option<&ScopeSlot>,
) -> Result<Value, McpCommandError> {
    read_base(session, template, ran_under, |base| {
        let doc = base.document.as_ref().ok_or_else(no_document)?;
        let completeness = doc.completeness();
        let out = json!({
            "id": doc.id,
            "dirty": base.document_dirty,
            "sections": doc.section_summaries(),
            "complete": completeness.complete,
            "unfilled": completeness.unfilled,
        });
        Ok(with_revision(out, base))
    })
    .await
}

async fn report_section_read(
    session: &McpSession,
    section: Section,
    source: Source,
    template: Option<&str>,
    ran_under: Option<&ScopeSlot>,
) -> Result<Value, McpCommandError> {
    read_base(session, template, ran_under, |base| {
        let doc = base.document.as_ref().ok_or_else(no_document)?;
        if source == Source::Local {
            let data = doc.section(section).ok_or_else(|| {
                refuse(format!("section {section} is not present in this report"))
            })?;
            let out = json!({ "id": doc.id, "section": section.as_str(), "data": data });
            return Ok(with_revision(out, base));
        }
        let (pending, saved) = saved_for_read(base, &doc.id)?;
        let data = saved.document.section(section).ok_or_else(|| {
            refuse(format!(
                "section {section} is not present in the saved copy"
            ))
        })?;
        Ok(json!({
            "id": doc.id,
            "section": section.as_str(),
            "source": "uncommitted",
            "differs": doc.section(section).as_ref() != Some(&data),
            "data": data,
            "differing": pending.sections_differing(doc),
            "saved_at": one_line(&saved.saved_at, Some(64)),
            "restorable": pending.base_matches(base.document_etag.as_deref()),
        }))
    })
    .await
}

/// The `report_issue_read` listing entry of each issue in `issues`.
fn issue_index(issues: &Value) -> impl Iterator<Item = (&String, Value)> {
    issues.as_object().into_iter().flatten().map(|(id, issue)| {
        let entry = json!({
            "id": id,
            "title": issue.get("title").unwrap_or(&Value::Null),
            "status": issue.get("status").unwrap_or(&Value::Null),
            "severity": issue.get("severity").unwrap_or(&Value::Null),
            "new": issue.get("new").unwrap_or(&Value::Null),
        });
        (id, entry)
    })
}

async fn report_issue_read(
    session: &McpSession,
    issue_id: Option<&str>,
    source: Source,
    template: Option<&str>,
    ran_under: Option<&ScopeSlot>,
) -> Result<Value, McpCommandError> {
    read_base(session, template, ran_under, |base| {
        let doc = base.document.as_ref().ok_or_else(no_document)?;
        let issues = doc.section(Section::Issues).unwrap_or(Value::Null);
        if source == Source::Local {
            let Some(issue_id) = issue_id else {
                let index: Vec<Value> = issue_index(&issues).map(|(_, entry)| entry).collect();
                return Ok(with_revision(
                    json!({ "id": doc.id, "issues": index }),
                    base,
                ));
            };
            let issue = issues.get(issue_id).ok_or_else(|| {
                refuse(format!(
                    "no issue {:?} in this report",
                    one_line(issue_id, Some(QUOTE_LIMIT))
                ))
            })?;
            let out = json!({ "id": doc.id, "issue_id": issue_id, "issue": issue });
            return Ok(with_revision(out, base));
        }
        let (_, saved) = saved_for_read(base, &doc.id)?;
        let saved_issues = saved
            .document
            .section(Section::Issues)
            .unwrap_or(Value::Null);
        let saved_at = one_line(&saved.saved_at, Some(64));
        let Some(issue_id) = issue_id else {
            let index: Vec<Value> = issue_index(&saved_issues)
                .map(|(id, mut entry)| {
                    entry["differs"] = json!(issues.get(id) != saved_issues.get(id));
                    entry
                })
                .collect();
            return Ok(json!({
                "id": doc.id,
                "source": "uncommitted",
                "saved_at": saved_at,
                "issues": index,
            }));
        };
        let issue = saved_issues.get(issue_id).ok_or_else(|| {
            refuse(format!(
                "no issue {:?} in the saved copy",
                one_line(issue_id, Some(QUOTE_LIMIT))
            ))
        })?;
        Ok(json!({
            "id": doc.id,
            "issue_id": issue_id,
            "source": "uncommitted",
            "issue": issue,
            "differs": issues.get(issue_id) != Some(issue),
            "saved_at": saved_at,
        }))
    })
    .await
}

/// The most bytes one escaped char takes (`\u001f`), so a page can always advance.
const MAX_ESCAPED_CHAR: usize = 6;

/// The JSON-escaped length of `text`, without its quotes.
fn escaped_len(text: &str) -> usize {
    serde_json::to_string(text).map_or(text.len(), |s| s.len() - 2)
}

async fn report_field_read(
    session: &McpSession,
    pointer: &str,
    source: Source,
    (offset, byte, limit): (usize, usize, Option<usize>),
    template: Option<&str>,
    ran_under: Option<&ScopeSlot>,
) -> Result<Value, McpCommandError> {
    if !pointer.starts_with('/') {
        return Err(refuse(format!(
            "pointer {:?} is not a field pointer: give an RFC 6901 pointer starting with \
             /, such as /testing/regression/comment",
            one_line(pointer, Some(POINTER_LIMIT))
        )));
    }
    let cap = session.max_output_bytes();
    read_base(session, template, ran_under, |base| {
        let doc = base.document.as_ref().ok_or_else(no_document)?;
        let loaded = serde_json::to_value(doc).map_err(|e| refuse(e.to_string()))?;
        let saved = match source {
            Source::Local => None,
            Source::Uncommitted => {
                let (_, saved) = saved_for_read(base, &doc.id)?;
                Some(serde_json::to_value(&saved.document).map_err(|e| refuse(e.to_string()))?)
            }
        };
        let (whole, place) = match &saved {
            Some(saved) => (saved, "the saved copy"),
            None => (&loaded, "this report"),
        };
        let value = whole.pointer(pointer).ok_or_else(|| {
            refuse(format!(
                "no value at {} in {place}",
                one_line(pointer, Some(POINTER_LIMIT))
            ))
        })?;
        let mut extra = Map::new();
        let revision = match source {
            Source::Local => revision_of(base),
            Source::Uncommitted => {
                extra.insert("source".to_owned(), json!("uncommitted"));
                extra.insert(
                    "differs".to_owned(),
                    json!(loaded.pointer(pointer) != Some(value)),
                );
                None
            }
        };
        let Value::String(text) = value else {
            let mut out = json!({ "id": doc.id, "pointer": pointer, "value": value });
            if let Some(revision) = revision {
                out["revision"] = json!(revision);
            }
            out.as_object_mut().unwrap().extend(extra);
            return Ok(elide_to_fit(out, "value", pointer, source, cap));
        };
        field_page(
            &doc.id,
            revision.as_deref(),
            &extra,
            pointer,
            text,
            offset,
            byte,
            limit,
            cap,
        )
    })
    .await
}

/// The window of `text`'s lines from 1-based `offset`, starting `byte` bytes
/// into that line, at most `limit` lines whose reply fits `cap`; a first line
/// over it is cut and resumes at `next_byte`. `extra` keys join every page.
#[allow(clippy::too_many_arguments)]
fn field_page(
    id: &str,
    revision: Option<&str>,
    extra: &Map<String, Value>,
    pointer: &str,
    text: &str,
    offset: usize,
    byte: usize,
    limit: Option<usize>,
    cap: usize,
) -> Result<Value, McpCommandError> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let start = (offset - 1).min(lines.len());
    // The reply without content, every paging key at its widest.
    let mut skeleton = json!({
        "id": id,
        "revision": revision,
        "pointer": pointer,
        "size": text.len(),
        "total_lines": lines.len(),
        "offset": offset,
        "returned_lines": lines.len(),
        "content": "",
        "cut_line": offset,
        "truncated": true,
        "next_offset": offset.max(lines.len()),
        "next_byte": text.len(),
    });
    skeleton
        .as_object_mut()
        .unwrap()
        .extend(extra.iter().map(|(k, v)| (k.clone(), v.clone())));
    let skeleton = skeleton.to_string().len();
    let budget = match cap {
        0 => usize::MAX,
        cap => cap
            .checked_sub(skeleton)
            .filter(|room| *room >= MAX_ESCAPED_CHAR)
            .ok_or_else(|| {
                refuse(format!(
                    "max_output_bytes={cap} cannot hold a page of {}; raise [mcp] \
                     max_output_bytes",
                    one_line(pointer, Some(POINTER_LIMIT))
                ))
            })?,
    };
    if byte > 0 {
        let line = lines.get(offset - 1).copied().unwrap_or_default();
        if byte >= line.len() {
            return Err(refuse(format!(
                "byte {byte} is at or past the end of line {offset} ({} bytes)",
                line.len()
            )));
        }
        if !line.is_char_boundary(byte) {
            return Err(refuse(format!(
                "byte {byte} is not on a character boundary of line {offset}"
            )));
        }
    }
    let end = limit.map_or(lines.len(), |l| start.saturating_add(l).min(lines.len()));
    let mut content = String::new();
    let mut used = 0;
    let mut taken = 0;
    let mut next_byte = None;
    for (i, line) in lines[start..end].iter().enumerate() {
        let from = if i == 0 { byte } else { 0 };
        let rest = &line[from..];
        let size = escaped_len(rest);
        if used + size > budget {
            if i == 0 {
                let mut room = budget;
                let mut cut = 0;
                for c in rest.chars() {
                    let n = escaped_len(c.encode_utf8(&mut [0; 4]));
                    // At least one char, so paging always advances.
                    if n > room && cut > 0 {
                        break;
                    }
                    room = room.saturating_sub(n);
                    cut += c.len_utf8();
                }
                content.push_str(&rest[..cut]);
                next_byte = Some(from + cut);
            }
            break;
        }
        used += size;
        content.push_str(rest);
        taken += 1;
    }
    let mut out = json!({
        "id": id,
        "pointer": pointer,
        "size": text.len(),
        "total_lines": lines.len(),
        "offset": offset,
        "returned_lines": taken,
        "content": content,
    });
    if let Some(revision) = revision {
        out["revision"] = json!(revision);
    }
    out.as_object_mut()
        .unwrap()
        .extend(extra.iter().map(|(k, v)| (k.clone(), v.clone())));
    if let Some(next) = next_byte {
        out["cut_line"] = json!(offset);
        out["truncated"] = json!(true);
        out["next_offset"] = json!(offset);
        out["next_byte"] = json!(next);
    } else if start + taken < lines.len() {
        out["next_offset"] = json!(offset + taken);
    }
    Ok(out)
}

/// Fits an over-cap read under `cap` by replacing the string leaves of
/// `reply[key]`, largest first, with stubs naming their document pointer under
/// `base` in the `source` copy; returns `reply` as it is when that cannot fit it.
fn elide_to_fit(reply: Value, key: &str, base: &str, source: Source, cap: usize) -> Value {
    let size = reply.to_string().len();
    if cap == 0 || size <= cap {
        return reply;
    }
    let mut leaves = Vec::new();
    if let Some(value) = reply.get(key) {
        string_leaves(value, &mut base.to_owned(), &mut leaves);
    }
    leaves.sort_by_key(|leaf| std::cmp::Reverse(leaf.1));
    let mut out = reply.clone();
    let mut elided = Vec::new();
    let mut estimate = size;
    for (pointer, escaped, bytes, lines) in leaves {
        let mut stub =
            json!({ "elided": true, "pointer": pointer, "bytes": bytes, "lines": lines });
        if source == Source::Uncommitted {
            stub["source"] = json!("uncommitted");
        }
        let stub_len = stub.to_string().len();
        if stub_len >= escaped + 2 {
            continue;
        }
        let rel = &pointer[base.len()..];
        if let Some(slot) = out.get_mut(key).and_then(|v| v.pointer_mut(rel)) {
            *slot = stub;
        }
        estimate = estimate - (escaped + 2) + stub_len + escaped_len(&pointer) + 3;
        elided.push(pointer);
        if estimate + elision_overhead(elided.len(), size, source, cap) <= cap {
            let fitted = with_elision(out.clone(), &elided, size, source, cap);
            if fitted.to_string().len() <= cap {
                return fitted;
            }
        }
    }
    reply
}

fn elision_note(count: usize, source: Source, cap: usize) -> String {
    let head = format!(
        "{count} field(s) over the [mcp] max_output_bytes={cap} budget are replaced by stubs"
    );
    match source {
        Source::Local => format!(
            "{head}; read each with report_field_read (offset/limit page by line). A stub \
             written back is refused. Change part of one with report_field_patch."
        ),
        Source::Uncommitted => format!(
            "{head}; read each with report_field_read and source \"uncommitted\" (offset/limit \
             page by line). A stub written back is refused."
        ),
    }
}

/// Bytes the elision keys add to a reply, `elided`'s entries aside.
fn elision_overhead(count: usize, size: usize, source: Source, cap: usize) -> usize {
    r#","truncated":true,"size":,"elided":[],"note":"#.len()
        + size.to_string().len()
        + escaped_len(&elision_note(count, source, cap))
        + 2
}

fn with_elision(
    mut out: Value,
    elided: &[String],
    size: usize,
    source: Source,
    cap: usize,
) -> Value {
    out["truncated"] = json!(true);
    out["size"] = json!(size);
    out["note"] = json!(elision_note(elided.len(), source, cap));
    out["elided"] = json!(elided);
    out
}

/// `(pointer, escaped length, bytes, lines)` of every string leaf under `value`.
fn string_leaves(value: &Value, path: &mut String, out: &mut Vec<(String, usize, usize, usize)>) {
    match value {
        Value::String(text) => out.push((
            path.clone(),
            escaped_len(text),
            text.len(),
            text.split_inclusive('\n').count(),
        )),
        Value::Object(map) => {
            for (key, item) in map {
                let mark = path.len();
                path.push('/');
                path.push_str(&key.replace('~', "~0").replace('/', "~1"));
                string_leaves(item, path, out);
                path.truncate(mark);
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                let mark = path.len();
                path.push('/');
                path.push_str(&index.to_string());
                string_leaves(item, path, out);
                path.truncate(mark);
            }
        }
        _ => {}
    }
}

/// The document pointer of the first elided-field stub inside `value`.
fn stub_in(value: &Value, path: &mut String) -> Option<String> {
    match value {
        Value::Object(map) if map.get("elided") == Some(&Value::Bool(true)) => Some(path.clone()),
        Value::Object(map) => map.iter().find_map(|(key, item)| {
            let mark = path.len();
            path.push('/');
            path.push_str(&key.replace('~', "~0").replace('/', "~1"));
            let found = stub_in(item, path);
            path.truncate(mark);
            found
        }),
        Value::Array(items) => items.iter().enumerate().find_map(|(index, item)| {
            let mark = path.len();
            path.push('/');
            path.push_str(&index.to_string());
            let found = stub_in(item, path);
            path.truncate(mark);
            found
        }),
        _ => None,
    }
}

fn refuse_stub(value: &Value, at: &str) -> Result<(), McpCommandError> {
    match stub_in(value, &mut at.to_owned()) {
        Some(pointer) => Err(refuse(format!(
            "value holds the stub of an elided field at {} from a truncated read; send \
             the field's text, or change that one field with report_field_write",
            one_line(&pointer, Some(POINTER_LIMIT))
        ))),
        None => Ok(()),
    }
}

async fn report_section_write(
    session: &McpSession,
    section: Section,
    value: Value,
    template: Option<&str>,
    terms: Terms<'_>,
    ran_under: Option<&ScopeSlot>,
) -> Result<Value, McpCommandError> {
    let at = format!("/{}", section.as_str());
    refuse_stub(&value, &at)?;
    write_expanded(
        session,
        template,
        terms,
        ran_under,
        &at,
        value,
        true,
        |base, value| {
            let doc = base.document.as_ref().ok_or_else(no_document)?;
            let updated = doc.with_section(section, value).map_err(write_refusal)?;
            let size = updated
                .section(section)
                .map_or(0, |data| data.to_string().len());
            let id = updated.id.clone();
            base.document = Some(updated);
            let saved = base.mark_document_authored_deferred(&[&format!("/{}", section.as_str())]);
            Ok((
                json!({ "id": id, "section": section.as_str(), "dirty": true, "size": size }),
                saved,
            ))
        },
    )
    .await
}

async fn report_field_write(
    session: &McpSession,
    pointer: &str,
    value: Value,
    template: Option<&str>,
    terms: Terms<'_>,
    ran_under: Option<&ScopeSlot>,
) -> Result<Value, McpCommandError> {
    write_expanded(
        session,
        template,
        terms,
        ran_under,
        pointer,
        value,
        false,
        |base, value| {
            let doc = base.document.as_ref().ok_or_else(no_document)?;
            let updated = doc.with_field(pointer, value).map_err(write_refusal)?;
            let id = updated.id.clone();
            base.document = Some(updated);
            let section = pointer.split('/').nth(1).unwrap_or_default();
            let saved = base.mark_document_authored_deferred(&[&format!("/{section}")]);
            Ok((
                json!({ "id": id, "pointer": pointer, "section": section, "dirty": true }),
                saved,
            ))
        },
    )
    .await
}

/// Whether `text` opens and closes with a log or file reference, each
/// expanding to a fenced block.
fn reference_seams(text: &str) -> Seams {
    let opens = [policy::LOG_REF_OPEN, policy::FILE_REF_OPEN];
    let closes = opens
        .iter()
        .filter_map(|open| text.rfind(open))
        .max()
        .is_some_and(|at| {
            text[at..]
                .find("}}")
                .is_some_and(|close| at + close + 2 == text.len())
        });
    Seams {
        start: opens.iter().any(|open| text.starts_with(open)),
        end: closes,
    }
}

#[allow(clippy::too_many_arguments)]
async fn report_field_patch(
    session: &McpSession,
    pointer: &str,
    selector: Selector<'_>,
    new_text: &str,
    expected: usize,
    template: Option<&str>,
    terms: Terms<'_>,
    ran_under: Option<&ScopeSlot>,
) -> Result<Value, McpCommandError> {
    let seams = reference_seams(new_text);
    let max_bytes = session.max_input_bytes();
    write_expanded(
        session,
        template,
        terms,
        ran_under,
        pointer,
        json!(new_text),
        false,
        |base, value| {
            let new = value.as_str().unwrap_or_default();
            let doc = base.document.as_ref().ok_or_else(no_document)?;
            let (updated, patched) = doc
                .with_field_patched(pointer, |stored| {
                    let patched =
                        patch::apply(pointer, stored, selector, new, expected, seams, max_bytes)?;
                    Ok((patched.text.clone(), patched))
                })
                .map_err(|e| refuse(e.to_string()))?;
            let id = updated.id.clone();
            base.document = Some(updated);
            let section = pointer.split('/').nth(1).unwrap_or_default();
            let saved = base.mark_document_authored_deferred(&[&format!("/{section}")]);
            let mut reply = json!({
                "id": id,
                "pointer": pointer,
                "section": section,
                "dirty": true,
                "replaced": patched.replaced,
                    "at_lines": patched.at_lines,
                    "size": patched.text.len(),
                    "total_lines": patched.text.split_inclusive('\n').count(),
                    "blocks_removed": patched.blocks_removed,
                    "blocks_added": patched.blocks_added,
            });
            if patched.replaced > patched.at_lines.len() {
                reply["at_lines_truncated"] = json!(true);
            }
            Ok((reply, saved))
        },
    )
    .await
}

async fn report_statistics_write(
    session: &McpSession,
    value: Value,
    template: Option<&str>,
    ran_under: Option<&ScopeSlot>,
) -> Result<Value, McpCommandError> {
    let (written, dropped) = Statistics::read(value);
    let dropped: Vec<Value> = dropped
        .iter()
        .map(
            |d| json!({ "pointer": one_line(&d.pointer, Some(POINTER_LIMIT)), "reason": d.reason }),
        )
        .collect();
    if written == Statistics::default() {
        if dropped.is_empty() {
            return Err(refuse("`statistics` is empty: nothing in it holds a value"));
        }
        return Err(refuse(format!(
            "nothing in `statistics` fits: {}",
            one_line(&Value::from(dropped).to_string(), Some(MESSAGE_LIMIT))
        )));
    }
    let _scope = session.target_lock(template).await?;
    let mut guard = session.session().lock().await;
    let rrid = resolve_rrid(&guard, template)?;
    record_scope(ran_under, || CallScope::Templates(vec![rrid.clone()]));
    let waits = session.measured_waits(&rrid);
    guard
        .with_report_mut(&rrid, |report| {
            let base = report.base_mut();
            let id = base.document.as_ref().ok_or_else(no_document)?.id.clone();
            if !base.statistics_served {
                return Err(refuse(
                    "TeReGen's schema was not confirmed to serve the `statistics` section, so \
                     nothing was stored",
                ));
            }
            let earlier = base.statistics_local.take().unwrap_or_default();
            base.statistics_local = Some(written.over(earlier));
            base.statistics_waits = waits;
            Ok(json!({ "id": id, "dropped": dropped }))
        })
        .map_err(|access| access_refusal(access, &rrid))?
}

async fn report_statistics_read(
    session: &McpSession,
    template: Option<&str>,
    ran_under: Option<&ScopeSlot>,
) -> Result<Value, McpCommandError> {
    read_base(session, template, ran_under, |base| {
        let id = &base.document.as_ref().ok_or_else(no_document)?.id;
        if base.statistics_served {
            let statistics = base.statistics_to_send();
            return Ok(json!({ "id": id, "served": true, "statistics": statistics }));
        }
        Ok(json!({
            "id": id,
            "served": false,
            "statistics": base.statistics,
            "not_served": "TeReGen's schema was not confirmed to serve the statistics section; \
                           `commit` sends none of mtui's parts",
        }))
    })
    .await
}

/// Back-fills every loaded template's statistics; see the tool's description.
///
/// The session mutex is held only to read and adopt: each template's round
/// trip runs under its own per-RRID lock, so other calls are not held up.
async fn report_statistics_sync(
    session: &McpSession,
    cancel: Option<&CancellationToken>,
    ran_under: Option<&ScopeSlot>,
) -> Result<Value, McpCommandError> {
    let rrids = session.session().lock().await.templates.rrids();
    if rrids.is_empty() {
        return Err(refuse("no report loaded, please use load_template first"));
    }
    record_scope(ran_under, || CallScope::Templates(rrids.clone()));
    let mut results = Map::new();
    let mut not_served = Vec::new();
    let mut client = None;
    let mut cancelled = false;
    for rrid in rrids {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            cancelled = true;
            break;
        }
        let scope = session.scoped_lock(Some(&rrid)).await;
        let waits = session.measured_waits(&rrid);
        let (ready, built) = {
            let mut guard = session.session().lock().await;
            let ready = guard.with_report_mut(&rrid, |report| {
                let base = report.base_mut();
                base.statistics_waits = waits;
                if let Some(drift) = &base.schema_drift {
                    return Err(format!(
                        "teregen's report schema differs from this mtui's ({})",
                        one_line(drift, Some(POINTER_LIMIT))
                    ));
                }
                Ok((base.statistics_served, base.statistics_over(None)))
            });
            let needs_client = client.is_none() && matches!(ready, Ok(Ok((true, Some(_)))));
            let built = needs_client.then(|| session.teregen_writer(&guard));
            (ready, built)
        };
        if let Some(built) = built {
            client = Some(std::sync::Arc::new(built.map_err(refuse)?));
        }
        let outcome = match ready {
            Err(access) => access_refusal(access, &rrid).stderr,
            Ok(Err(drift)) => drift,
            Ok(Ok((false, _))) => {
                not_served.push(rrid);
                continue;
            }
            Ok(Ok((true, None))) => "nothing to send".to_owned(),
            Ok(Ok((true, Some(local)))) => {
                let client = std::sync::Arc::clone(client.as_ref().expect("built above"));
                let shared = std::sync::Arc::clone(session.session());
                let target = rrid.clone();
                // A spawned task, so a dropped call cannot land between the
                // PUT and its adoption, which would leave a stale ETag.
                let write = tokio::spawn(async move {
                    let _scope = scope;
                    let Some(synced) =
                        mtui_testreport::sync_statistics(&client, &target, local).await?
                    else {
                        return Ok(false);
                    };
                    let adopted = shared
                        .lock()
                        .await
                        .with_report_mut(&target, |report| report.base_mut().adopt_synced(&synced));
                    if let Ok(Some(Some(job))) = adopted
                        && let Err(e) = tokio::task::spawn_blocking(move || job.run())
                            .await
                            .map_err(|e| e.to_string())
                            .and_then(|saved| saved.map_err(|e| e.to_string()))
                    {
                        tracing::warn!(error = %e, "uncommitted document edits not saved");
                    }
                    Ok::<_, mtui_testreport::SyncError>(true)
                });
                match write.await {
                    Ok(Ok(true)) => "stored".to_owned(),
                    Ok(Ok(false)) => "nothing to send".to_owned(),
                    Ok(Err(e)) => one_line(&e.to_string(), Some(MESSAGE_LIMIT)),
                    Err(e) => one_line(&format!("the write failed: {e}"), Some(MESSAGE_LIMIT)),
                }
            }
        };
        results.insert(rrid, Value::String(outcome));
    }
    let mut out = json!({ "results": results });
    if !not_served.is_empty() {
        out["not_served"] = json!(format!(
            "TeReGen's schema was not confirmed to serve the statistics section; nothing was \
             uploaded for {}",
            not_served.join(", ")
        ));
    }
    if cancelled {
        out["cancelled"] = json!(true);
    }
    Ok(out)
}

async fn report_issue_write(
    session: &McpSession,
    issue_id: &str,
    value: Value,
    template: Option<&str>,
    terms: Terms<'_>,
    ran_under: Option<&ScopeSlot>,
) -> Result<Value, McpCommandError> {
    let at = issue_pointer(issue_id);
    refuse_stub(&value, &at)?;
    write_expanded(
        session,
        template,
        terms,
        ran_under,
        &at,
        value,
        true,
        |base, value| {
            let doc = base.document.as_ref().ok_or_else(no_document)?;
            let updated = doc.with_issue(issue_id, value).map_err(write_refusal)?;
            let id = updated.id.clone();
            base.document = Some(updated);
            let saved = base.mark_document_authored_deferred(&[&format!("/issues/{issue_id}")]);
            Ok((
                json!({ "id": id, "issue_id": issue_id, "dirty": true }),
                saved,
            ))
        },
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn report_new_issue_write(
    session: &McpSession,
    issue_id: &str,
    title: &str,
    comment: Option<&str>,
    template: Option<&str>,
    terms: Terms<'_>,
    ran_under: Option<&ScopeSlot>,
) -> Result<Value, McpCommandError> {
    // A filed bug is stored under `issues`, so its fields share their pointers.
    let at = issue_pointer(issue_id);
    let value = json!({ "title": title, "comment": comment });
    write_expanded(
        session,
        template,
        terms,
        ran_under,
        &at,
        value,
        false,
        |base, value| {
            let (title, comment) = (value["title"].as_str(), value["comment"].as_str());
            let doc = base.document.as_ref().ok_or_else(no_document)?;
            let updated = doc
                .with_new_issue(issue_id, title.unwrap_or_default(), comment)
                .map_err(write_refusal)?;
            let id = updated.id.clone();
            base.document = Some(updated);
            let saved = base
                .mark_document_authored_deferred(&["/new_issues", &format!("/issues/{issue_id}")]);
            Ok((
                json!({ "id": id, "issue_id": issue_id, "dirty": true }),
                saved,
            ))
        },
    )
    .await
}

/// The document pointer of issue `issue_id`.
fn issue_pointer(issue_id: &str) -> String {
    format!("/issues/{}", issue_id.replace('~', "~0").replace('/', "~1"))
}

async fn report_new_issue_delete(
    session: &McpSession,
    issue_id: &str,
    template: Option<&str>,
    terms: Terms<'_>,
    ran_under: Option<&ScopeSlot>,
) -> Result<Value, McpCommandError> {
    write_base(session, template, terms, ran_under, |base| {
        let doc = base.document.as_ref().ok_or_else(no_document)?;
        let updated = doc.without_new_issue(issue_id).map_err(write_refusal)?;
        let id = updated.id.clone();
        base.document = Some(updated);
        let saved =
            base.mark_document_authored_deferred(&["/new_issues", &format!("/issues/{issue_id}")]);
        Ok((
            json!({ "id": id, "issue_id": issue_id, "dirty": true }),
            saved,
        ))
    })
    .await
}

fn write_refusal(err: SectionWriteError) -> McpCommandError {
    refuse(err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mutations caught: either seam never set, or `end` set by a reference
    /// that is not last.
    #[test]
    fn reference_seams_read_the_ends_of_new_text() {
        let seams = |text| {
            let s = reference_seams(text);
            (s.start, s.end)
        };
        assert_eq!(seams("{{log:h1:1}}"), (true, true));
        assert_eq!(seams("{{log:h1:1}} and {{log:h2:1}}"), (true, true));
        assert_eq!(seams("see {{log:h1:1}}"), (false, true));
        assert_eq!(seams("{{log:h1:1}} then"), (true, false));
        assert_eq!(seams("{{log:h1:1}} and {{log:h2:1}} then"), (true, false));
        assert_eq!(seams("plain }}"), (false, false));
        assert_eq!(seams("{{file:h1:/t.sh}}"), (true, true));
        assert_eq!(
            seams("{{file:h1:/t.sh}} and {{log:h1:1}} then"),
            (true, false)
        );
        assert_eq!(seams("{{log:h1:1}} then {{file:h1:/t.sh}}"), (true, true));
    }

    /// The document-tool `template busy` refusal is a busy refusal; the
    /// not-loaded one is not.
    #[test]
    fn access_refusal_busy_is_a_busy_refusal() {
        assert!(access_refusal(ReportAccess::Busy, "SUSE:Maintenance:1:1").is_busy_refusal());
        assert!(!access_refusal(ReportAccess::NotLoaded, "SUSE:Maintenance:1:1").is_busy_refusal());
    }

    #[test]
    fn a_leaf_whose_stub_is_no_smaller_does_not_stop_the_elision() {
        let long_key = "k".repeat(300);
        let mut data = Map::new();
        data.insert(long_key, json!("a".repeat(200)));
        for i in 0..10 {
            data.insert(format!("b{i}"), json!("b".repeat(150)));
        }
        let reply = json!({ "id": "x", "data": data });
        let cap = reply.to_string().len() - 200;

        let out = elide_to_fit(reply, "data", "/s", Source::Local, cap);
        assert!(out.to_string().len() <= cap, "{out}");
        let elided = out["elided"]
            .as_array()
            .expect("elided, not returned as is");
        assert!(
            elided
                .iter()
                .all(|p| p.as_str().unwrap().starts_with("/s/b")),
            "{elided:?}"
        );
    }
}
