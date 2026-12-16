//! Reports and blocks the rule tests share.

pub(super) use serde_json::{Value, json};

pub(super) use super::{LintPolicy, lint};
pub(super) use crate::fixtures::MAXIMAL;
pub(super) use crate::report_document::ReportDocument;
pub(super) use crate::report_document::check::FindingCode;
pub(super) use crate::report_document::testing::{KERNEL_BLOCK_BEGIN, KERNEL_BLOCK_END};

pub(super) const HOST: &str = "host-x86-1.suse.de";

/// A block as a log reference of an older mtui, with no seal, expands it.
pub(super) fn block(host: &str, n: usize, cmd: &str, out: &str, code: i16) -> String {
    format!("```text\n{host} (log:{host}:{n})\n$ {cmd}\n{out}[exit code {code}, runtime 1 s]\n```")
}

/// A block as a log reference expands it, sealed.
pub(super) fn sealed_block(host: &str, n: usize, cmd: &str, out: &str, code: i16) -> String {
    let body = format!("{host} (log:{host}:{n})\n$ {cmd}\n{out}[exit code {code}, runtime 1 s]\n");
    format!("```text\n{}```", super::sealed(&body))
}

/// A block as a file reference expands it, sealed.
pub(super) fn file_block(host: &str, path: &str, upload: usize, content: &str) -> String {
    let sha = crate::digest::sha256_hex(content.as_bytes());
    let body = super::file_body(host, path, upload, content, &sha);
    format!("```text\n{body}```")
}

pub(super) fn rollback(n: usize) -> String {
    block(
        HOST,
        n,
        "rpm -q examplepkg &>/dev/null  && zypper -n in -C --force-resolution --oldpackage \
         -y examplepkg=1.2.2-1.1",
        "done\n",
        0,
    )
}

pub(super) fn cleanup(n: usize) -> String {
    block(HOST, n, "zypper -n rm examplepkg-devel", "", 0)
}

/// `rpm -q` of the fixture's package, showing the version it was at before.
pub(super) fn released(n: usize) -> String {
    block(
        HOST,
        n,
        "rpm -q examplepkg",
        "examplepkg-1.2.2-1.1.x86_64\n",
        0,
    )
}

pub(super) fn health(n: usize) -> String {
    block(HOST, n, "systemctl --failed", "0 loaded units listed.\n", 0)
}

pub(super) fn regression(blocks: &[String]) -> String {
    format!("Exercised examplepkg.\n\n{}\n", blocks.join("\n\n"))
}

/// The maximal fixture finished, its one updated host's rollback, cleanup,
/// the version it left and final health check quoted, its other slot a
/// stated gap.
pub(super) fn clean() -> Value {
    let mut v: Value = serde_json::from_str(MAXIMAL).unwrap();
    v["testing"]["install"]["checks"]
        .as_array_mut()
        .unwrap()
        .truncate(1);
    v["testing"]["install"]["comment"] = json!(
        "host-x86-1: ok\n\nNot on host: SLES 15-SP6 aarch64 — no reference host; cover: none"
    );
    v["testing"]["regression"] = json!({
        "verdict": "PASSED",
        "comment": regression(&[rollback(3), cleanup(4), released(5), health(6)]),
    });
    v
}

pub(super) fn run(v: &Value, policy: &LintPolicy) -> Vec<(FindingCode, String)> {
    let doc: ReportDocument = v.to_string().parse().unwrap();
    lint(&doc, policy)
        .into_iter()
        .map(|f| (f.code, f.pointer))
        .collect()
}

pub(super) fn codes(v: &Value) -> Vec<(FindingCode, String)> {
    run(v, &LintPolicy::default())
}

pub(super) fn messages(v: &Value) -> Vec<String> {
    let doc: ReportDocument = v.to_string().parse().unwrap();
    lint(&doc, &LintPolicy::default())
        .into_iter()
        .map(|f| f.message)
        .collect()
}

pub(super) const REGRESSION: &str = "/testing/regression/comment";

pub(super) fn with_regression_line(line: &str) -> Value {
    let mut v = clean();
    let text = v["testing"]["regression"]["comment"]
        .as_str()
        .unwrap()
        .to_owned();
    v["testing"]["regression"]["comment"] = json!(format!("{text}\n{line}\n"));
    v
}

/// The fixture's issue, filed by the pipeline rather than the tester.
pub(super) fn pipeline_issue(comment: &str) -> Value {
    let mut v = clean();
    let issue = &mut v["issues"]["bsc#1234567"];
    issue.as_object_mut().unwrap().remove("new");
    issue["comment"] = json!(comment);
    v
}

pub(super) fn with_gap(line: &str) -> Value {
    let mut v = clean();
    v["testing"]["install"]["comment"] = json!(format!("host-x86-1: ok\n\n{line}"));
    v
}

pub(super) const INSTALL: &str = "/testing/install/comment";
