//! The fenced blocks and command lines of the tester's text.

use std::ops::Range;

use super::fields;
use crate::digest::sha256_hex;
use crate::report_document::ReportDocument;

/// One fenced block a log reference expanded to, as the document holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotedBlock {
    /// The field holding it.
    pub pointer: String,
    /// The host its header names.
    pub host: String,
    /// The 1-based protocol entry its header names.
    pub entry: usize,
    /// The text between the fences, each line ended by `\n`.
    pub body: String,
    /// How the block's seal stands against its text.
    pub seal: Seal,
}

/// Whether a quoted block still holds the text mtui wrote: its footer's
/// `seal <hex>` clause is a checksum of the rest of the block. It catches an
/// edit, not a forgery: anyone can compute it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seal {
    /// No seal clause, as an older mtui wrote it.
    Absent,
    /// The seal matches the block.
    Valid,
    /// The block changed after the seal was made.
    Broken,
}

const SEAL_CLAUSE: &str = ", seal ";

fn seal_of(unsealed_body: &str) -> String {
    sha256_hex(unsealed_body.as_bytes())[..16].to_owned()
}

/// `unsealed_body`, a block body ending in its `[...]` footer line, with the
/// footer's seal clause added.
#[must_use]
pub fn sealed(unsealed_body: &str) -> String {
    match unsealed_body.strip_suffix("]\n") {
        Some(head) => format!("{head}{SEAL_CLAUSE}{}]\n", seal_of(unsealed_body)),
        None => unsealed_body.to_owned(),
    }
}

/// The footer before its seal clause, when `line` is a sealed footer.
fn sealed_footer(line: &str) -> Option<(&str, &str)> {
    if !(line.starts_with("[exit code ") || line.starts_with("[no exit code recorded")) {
        return None;
    }
    let (head, seal) = line.strip_suffix(']')?.rsplit_once(SEAL_CLAUSE)?;
    (seal.len() == 16 && seal.bytes().all(|b| b.is_ascii_hexdigit())).then_some((head, seal))
}

/// Whether any of `lines` is a sealed footer, indented or not.
pub(super) fn holds_sealed_footer<'l>(mut lines: impl Iterator<Item = &'l str>) -> bool {
    lines.any(|l| sealed_footer(l.trim()).is_some())
}

/// `body` without its footer's seal clause, and how that seal stands. A
/// sealed footer anywhere but as the whole last line is an edit.
#[must_use]
pub fn split_seal(body: &str) -> (String, Seal) {
    let lines = body.strip_suffix('\n').unwrap_or(body);
    let footer_at = lines.rfind('\n').map_or(0, |i| i + 1);
    let Some((head, seal)) = sealed_footer(&lines[footer_at..]) else {
        let state = if holds_sealed_footer(lines.lines()) {
            Seal::Broken
        } else {
            Seal::Absent
        };
        return (body.to_owned(), state);
    };
    let unsealed = format!("{}{head}]\n", &lines[..footer_at]);
    let state = if seal == seal_of(&unsealed) {
        Seal::Valid
    } else {
        Seal::Broken
    };
    (unsealed, state)
}

/// How a block that is no run on a reference host opens: the tester's reason
/// follows, then `]`.
pub const OFF_LOG_PREFIX: &str = "[not from the mtui log: ";

/// Whether a block's first line declares it off the log, with a reason.
pub(super) fn declared_off_log(body: &[&str]) -> bool {
    body.first()
        .and_then(|l| l.trim().strip_prefix(OFF_LOG_PREFIX))
        .and_then(|l| l.strip_suffix(']'))
        .is_some_and(|why| !why.trim().is_empty())
}

impl QuotedBlock {
    /// The command its `$` line shows.
    pub(super) fn command(&self) -> &str {
        let line = self.body.lines().nth(1).unwrap_or_default();
        line.strip_prefix("$ ").unwrap_or(line)
    }
}

/// One line of prose, or one fenced block's lines.
pub(super) enum Piece<'t> {
    Line(&'t str),
    Block(Vec<&'t str>),
}

/// The fence character and length opening a block, if `line` opens one.
pub(super) fn fence_open(line: &str) -> Option<(char, usize)> {
    let t = line.trim_start_matches(' ');
    if line.len() - t.len() > 3 {
        return None;
    }
    let ch = t.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let n = t.chars().take_while(|c| *c == ch).count();
    (n >= 3 && !(ch == '`' && t[n..].contains('`'))).then_some((ch, n))
}

pub(super) fn fence_close(line: &str, ch: char, n: usize) -> bool {
    let t = line.trim();
    t.chars().count() >= n && t.chars().all(|c| c == ch)
}

/// `text` as prose lines and fenced blocks; an unclosed fence runs to the end.
pub(super) fn pieces(text: &str) -> Vec<Piece<'_>> {
    pieces_at(text)
        .into_iter()
        .map(|(_, piece)| piece)
        .collect()
}

/// [`pieces`], each with its byte range in `text`: a block's spans its
/// fences, without the line break after the closing one.
fn pieces_at(text: &str) -> Vec<(Range<usize>, Piece<'_>)> {
    let mut lines = Vec::new();
    let mut at = 0;
    for line in text.split('\n') {
        lines.push((at, line));
        at += line.len() + 1;
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let (start, line) = lines[i];
        if let Some((ch, n)) = fence_open(line) {
            let body: Vec<&str> = lines[i + 1..]
                .iter()
                .map(|(_, l)| *l)
                .take_while(|l| !fence_close(l, ch, n))
                .collect();
            let close = i + 1 + body.len();
            let end = lines.get(close).map_or(text.len(), |(s, l)| s + l.len());
            i = close + 1;
            out.push((start..end, Piece::Block(body)));
        } else {
            out.push((start..start + line.len(), Piece::Line(line)));
            i += 1;
        }
    }
    out
}

/// The byte range, host and entry of every block a log reference wrote in
/// `text`, fences included.
pub(crate) fn block_spans(text: &str) -> Vec<(Range<usize>, String, usize)> {
    pieces_at(text)
        .into_iter()
        .filter_map(|(span, piece)| match piece {
            Piece::Block(body) => {
                block_header(&body).map(|(host, entry)| (span, host.to_owned(), entry))
            }
            Piece::Line(_) => None,
        })
        .collect()
}

/// The host and entry of a `<host> (log:<host>:<n>)` header line.
pub(super) fn log_header(line: &str) -> Option<(&str, usize)> {
    let inner = line.strip_suffix(')')?;
    let at = inner.rfind(" (log:")?;
    let host = &inner[..at];
    let (named, entry) = inner[at + " (log:".len()..].rsplit_once(':')?;
    let positive = !entry.is_empty() && entry.bytes().all(|b| b.is_ascii_digit());
    let entry: usize = entry.parse().ok().filter(|n| positive && *n > 0)?;
    (!host.is_empty() && named == host).then_some((host, entry))
}

/// Whether `line` reads as a command someone ran: `$ cmd`, a shell prompt
/// such as `host:~ # cmd`, or the command line `run` and `show_log` print
/// (`host:-> cmd [0]`, `host:~> cmd [0]`).
pub(super) fn is_command_line(line: &str) -> bool {
    let t = line.trim();
    if let Some(rest) = t.strip_prefix("$ ") {
        return !rest.trim().is_empty();
    }
    let Some((who, rest)) = t.split_once(':') else {
        return false;
    };
    if (rest.starts_with("-> ") || rest.starts_with("~> ")) && t.ends_with(']') {
        return !who.is_empty();
    }
    let host_like = |w: &str| {
        !w.is_empty()
            && w.chars()
                .all(|c| c.is_ascii_alphanumeric() || ".@-_".contains(c))
    };
    if !host_like(who) {
        return false;
    }
    // `\S*\s?[#$] +\S`: a path, at most one space, the prompt, the command.
    let path = rest.split(char::is_whitespace).next().unwrap_or_default();
    let after = match path.strip_suffix(['#', '$']) {
        Some(_) => &rest[path.len()..],
        None => match rest[path.len()..].strip_prefix(' ') {
            Some(a) => match a.strip_prefix(['#', '$']) {
                Some(a) => a,
                None => return false,
            },
            None => return false,
        },
    };
    after.starts_with(' ') && !after.trim().is_empty()
}

/// A block's header, when a log reference wrote it.
pub(super) fn block_header<'t>(body: &[&'t str]) -> Option<(&'t str, usize)> {
    let header = log_header(body.first()?)?;
    body.get(1)?.starts_with("$ ").then_some(header)
}

/// Every block a log reference wrote, in document order.
#[must_use]
pub fn quoted_blocks(doc: &ReportDocument) -> Vec<QuotedBlock> {
    let mut out = Vec::new();
    for field in fields(doc) {
        for piece in pieces(&field.text) {
            if let Piece::Block(body) = piece
                && let Some((host, entry)) = block_header(&body)
            {
                let mut text = body.join("\n");
                text.push('\n');
                let seal = split_seal(&text).1;
                out.push(QuotedBlock {
                    pointer: field.pointer.clone(),
                    host: host.to_owned(),
                    entry,
                    body: text,
                    seal,
                });
            }
        }
    }
    out
}

/// The command a hand-typed command line shows, its `$ ` dropped.
pub(super) fn typed_command(line: &str) -> &str {
    let t = line.trim();
    t.strip_prefix("$ ").unwrap_or(t).trim()
}

/// The commands a field quotes: each block's `$` line, and each hand-typed
/// command line.
pub(super) fn commands(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for piece in pieces(text) {
        if let Piece::Block(body) = piece {
            if block_header(&body).is_some() {
                out.push(typed_command(body[1]).to_owned());
            } else {
                out.extend(
                    body.iter()
                        .filter(|l| is_command_line(l))
                        .map(|l| typed_command(l).to_owned()),
                );
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report_document::lint::testkit::*;

    #[test]
    fn quoted_blocks_are_read_back_as_written() {
        let doc: ReportDocument = clean().to_string().parse().unwrap();
        let blocks = quoted_blocks(&doc);
        assert_eq!(
            blocks
                .iter()
                .map(|b| (b.pointer.as_str(), b.host.as_str(), b.entry))
                .collect::<Vec<_>>(),
            [
                (REGRESSION, HOST, 3),
                (REGRESSION, HOST, 4),
                (REGRESSION, HOST, 5),
                (REGRESSION, HOST, 6)
            ]
        );
        assert_eq!(
            blocks[3].body,
            format!(
                "{HOST} (log:{HOST}:6)\n$ systemctl --failed\n0 loaded units listed.\n\
                     [exit code 0, runtime 1 s]\n"
            )
        );
    }

    /// Mutations caught: hashing another span than the unsealed block,
    /// calling an unsealed block broken, or reading a block with text after
    /// its sealed footer as unsealed.
    #[test]
    fn a_seal_survives_only_the_block_it_was_made_for() {
        let unsealed = "h1 (log:h1:1)\n$ uname -r\n6.4.0\n[exit code 0, runtime 1 s]\n";
        let body = sealed(unsealed);
        assert_eq!(
            body,
            format!(
                "h1 (log:h1:1)\n$ uname -r\n6.4.0\n[exit code 0, runtime 1 s, seal {}]\n",
                &crate::digest::sha256_hex(unsealed.as_bytes())[..16]
            )
        );
        assert_eq!(split_seal(&body), (unsealed.to_owned(), Seal::Valid));
        let edited = body.replace("6.4.0", "6.4.1");
        assert_eq!(split_seal(&edited).1, Seal::Broken);
        let restamped = body.replace("runtime 1 s", "runtime 2 s");
        assert_eq!(split_seal(&restamped).1, Seal::Broken);
        assert_eq!(split_seal(unsealed), (unsealed.to_owned(), Seal::Absent));
        for appended in [
            format!("{body}more\n"),
            body.replace("]\n", "] \n"),
            format!("{body}[exit code 0, runtime 1 s]\n"),
            body.replace("[exit code", "  [exit code"),
        ] {
            assert_eq!(split_seal(&appended).1, Seal::Broken, "{appended}");
        }
        let quoted_seal =
            "h1 (log:h1:1)\n$ cat f\n[x, seal 0123456789abcdef]\n[exit code 0, runtime 1 s]\n";
        assert_eq!(split_seal(quoted_seal).1, Seal::Absent, "{quoted_seal}");
        let doc: ReportDocument = {
            let mut v = clean();
            v["comment"] = serde_json::json!(format!("```text\n{body}```"));
            v.to_string().parse().unwrap()
        };
        let blocks = quoted_blocks(&doc);
        assert_eq!(blocks[0].pointer, "/comment");
        assert_eq!(blocks[0].seal, Seal::Valid);
        assert!(blocks[1..].iter().all(|b| b.seal == Seal::Absent));
    }

    /// Mutations caught: sealing or reading a footer without its start
    /// time, or refusing a footer that carries one.
    #[test]
    fn the_start_time_is_inside_the_seal() {
        let unsealed = "h1 (log:h1:1)\n$ uname -r\n6.4.0\n\
            [no exit code recorded, runtime 9 s, started 2026-12-12T10:31:07.412Z, timed out]\n";
        let body = sealed(unsealed);
        assert!(
            body.ends_with(&format!(
                "started 2026-12-12T10:31:07.412Z, timed out, seal {}]\n",
                &crate::digest::sha256_hex(unsealed.as_bytes())[..16]
            )),
            "{body}"
        );
        assert_eq!(split_seal(&body), (unsealed.to_owned(), Seal::Valid));
        for edited in [
            body.replace("07.412Z", "08.000Z"),
            body.replace(", started 2026-12-12T10:31:07.412Z", ""),
        ] {
            assert_eq!(split_seal(&edited).1, Seal::Broken, "{edited}");
        }
    }

    #[test]
    fn a_header_names_one_host_twice_and_a_positive_entry() {
        assert_eq!(log_header("h1 (log:h1:2)"), Some(("h1", 2)));
        assert_eq!(
            log_header("fe80::1 (log:fe80::1:12)"),
            Some(("fe80::1", 12))
        );
        for line in [
            "h1 (log:h2:2)",
            "h1 (log:h1:0)",
            "h1 (log:h1:+1)",
            "(log::1)",
            "h1",
        ] {
            assert_eq!(log_header(line), None, "{line}");
        }
    }

    #[test]
    fn command_lines_are_prompts_not_prose() {
        for line in [
            "$ uname -r",
            "host-x86-1:~ # zypper lr",
            "host:~# ls",
            "h1:/tmp $ ./t.sh",
            "h1:-> uname -r [0]",
            "h1, h2:~> ls [-1]",
        ] {
            assert!(is_command_line(line), "{line}");
        }
        for line in [
            "Result: passed",
            "$",
            "int main() {",
            "a b:~ # ls",
            "see: #12",
        ] {
            assert!(!is_command_line(line), "{line}");
        }
    }
}
