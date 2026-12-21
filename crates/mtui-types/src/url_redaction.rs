//! Masking of URL userinfo for logs and diagnostics.
//!
//! Repository and datasource URLs may legitimately embed credentials
//! (`scheme://user:pass@host/…`). The real URL is still what gets executed or
//! requested; only the copy that reaches a log line, error message, prompt or
//! stored command log goes through these helpers.
//!
//! [`sanitize_url`] also drops control and invisible format characters, for a
//! URL that is shown, and [`sanitize_text`] does so for free text that is
//! shown. [`mask_userinfo`] and [`sanitize_urls_in_text`] mask userinfo only,
//! for a single URL that was sent and for text that is stored or parsed.
//! [`mask_urls_in_record`] finds URLs as [`sanitize_text`] does, marks how much
//! the mask took and filters nothing, for a record of what ran.
//!
//! This is not secret detection: only the userinfo of a `scheme://` authority
//! (and, for [`sanitize_url`], a bare `…@…` string) is masked. A password
//! printed without a URL, or carried in a path or query, is not recognised.

use crate::sanitize::{kept_chars, sanitize_external};

/// Return `url` with any userinfo (`user[:password]@`) replaced by `***`, for
/// safe logging/diagnostics.
///
/// Configured datasource URLs may legitimately embed credentials
/// (`scheme://user:pass@host/…`); those must never reach the log stream. With
/// nothing to drop and an authority a URL parser reads the same way, only the
/// authority's userinfo is touched, so scheme, host, port, path and query keep
/// a log line useful. On any unexpected shape it fails
/// closed, stripping an entire `…@` authority prefix rather than risk echoing a
/// credential.
///
/// The URL can come from a document or a server, so the result holds no control
/// or invisible format character, `\n` and `\t` included: it stays one line.
///
/// Where something is dropped, or a URL parser reads another authority than
/// [`mask_userinfo`], userinfo ends at the last `@` before the first `/`, `?`
/// or `#` after a plain scheme at the very start, if the text between them is
/// not empty and all printable ASCII but `\`. Otherwise (a parser may
/// skip or strip what stands there, and an escape sequence may hide that
/// character) it ends at the last `@` of the input. Without an `@` there, the
/// input is returned filtered. Otherwise nothing before that `@` is returned
/// but the scheme, and what follows it is filtered on its own, unless a `/`,
/// `?`, `#` or `\` of the input, shown or dropped, stands before that `@` and
/// after the plain scheme, if any: the text after the `@` may then be no host
/// the URL points at, and only the scheme and `***` are returned.
///
/// Only the scheme and `***` are also returned where the text as shown may
/// name another host than a URL parser reads. The scheme and authority are
/// found as a WHATWG parser finds them on the input: past leading C0 controls
/// and spaces, with tabs and newlines removed, the scheme runs to the first
/// `:`. For a special scheme (`http`, `https`, `ws`, `wss`, `ftp`) the
/// authority starts past every `/` and `\` after it, and for `file` only
/// after exactly two of them (`file:///p` has an empty one); either ends at
/// the next `/`, `?`, `#` or `\`. For another scheme it starts only after
/// `//` and ends at the next `/`, `?` or `#`. That is so where a character
/// of the scheme, its `:` or the slashes after it is dropped, where a `/`,
/// `?`, `#` or `\` is dropped up to the end of the authority, or where the
/// shown text, read the same way, has another authority. Where the input has
/// no authority so found, that of the shown text is checked, and where that
/// has none either, the authority runs from the first shown `://` (or the
/// start) to the next shown `/`, `?`, `#` or `\`.
#[must_use]
pub fn sanitize_url(url: &str) -> String {
    let shown = |text: &str| sanitize_external(text, None).replace(['\n', '\t'], "");
    let out = shown(url);
    if out == url && !misreads_authority(url) {
        return mask_userinfo(url);
    }
    let scheme = url
        .find("://")
        .filter(|&sep| sep > 0 && url[..sep].chars().all(is_scheme_char))
        .map_or(0, |sep| sep + "://".len());
    if drops_a_delimiter_in_the_authority(url) {
        return format!("{}***", &url[..scheme]);
    }
    let authority_end = url[scheme..]
        .find(['/', '?', '#'])
        .map(|end| scheme + end)
        .filter(|&end| scheme > 0 && end > scheme && url[scheme..end].bytes().all(is_plain))
        .unwrap_or(url.len());
    let Some(at) = url[..authority_end].rfind('@') else {
        return out;
    };
    if url[scheme..at].contains(['/', '?', '#', '\\']) {
        return format!("{}***", &url[..scheme]);
    }
    format!("{}***@{}", &url[..scheme], shown(&url[at + 1..]))
}

/// The userinfo masking of a URL on the bytes as given, leaving
/// every other byte as is: for a record of what ran or was sent, which must
/// not be filtered.
#[must_use]
pub fn mask_userinfo(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        // No scheme separator: fail closed on any `@`.
        return match rest_after_at(url) {
            Some(after) => format!("***@{after}"),
            None => url.to_owned(),
        };
    };
    // The authority ends at the first path/query/fragment delimiter.
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    match authority.rsplit_once('@') {
        Some((_userinfo, hostport)) => format!("{scheme}://***@{hostport}{tail}"),
        None => url.to_owned(),
    }
}

/// The host (authority without userinfo or port) of a `scheme://…` URL, for a
/// TLS-failure hint. `None` if the shape is unexpected.
///
/// Userinfo is dropped first: otherwise a credentialed URL makes the hint name
/// the *username* as the host (#431).
#[must_use]
pub fn host_of(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let host = authority.split(':').next()?;
    (!host.is_empty()).then(|| host.to_string())
}

/// Whether `host` is a loopback address, for which a plaintext `http` origin is
/// acceptable (a test/mock server, never a real exfiltration target).
#[must_use]
pub fn is_loopback(host: &str) -> bool {
    host == "localhost"
        || host == "127.0.0.1"
        || host == "::1"
        || host == "[::1]"
        || host.starts_with("127.")
}

/// If `s` contains an `@`, return the slice after the last one; else `None`.
fn rest_after_at(s: &str) -> Option<&str> {
    s.rsplit_once('@').map(|(_, after)| after)
}

/// Return `text` with the userinfo of every embedded `scheme://` URL masked, as
/// [`mask_userinfo`] does for a single URL.
///
/// For free-form text — a shell command line, command output, an error message
/// — that may carry any number of URLs. Everything outside the masked
/// userinfo, quoting and punctuation included, is returned byte for byte. It
/// filters nothing, so use [`sanitize_text`] for text to show on a terminal.
///
/// The authority ends at whitespace, control characters, `/ ? #`, a `"`
/// closing a JSON string (followed by `, : } ]`), or the scheme of the next
/// URL. Shell metacharacters do not end it, because userinfo may hold them,
/// so an `@` later in the same word is read as userinfo and masked
/// fail-closed: `https://host;echo@x` becomes `https://***@x`.
#[must_use]
pub fn sanitize_urls_in_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(sep) = rest.find("://") {
        let scheme_start = scheme_start_of(rest, sep);
        let authority_start = sep + "://".len();
        let authority = &rest[authority_start..];
        let mut len = authority.find(ends_authority).unwrap_or(authority.len());
        if let Some(i) = authority[..len]
            .match_indices('"')
            .map(|(i, _)| i)
            .find(|&i| authority[i + 1..len].starts_with([',', ':', '}', ']']))
        {
            len = i;
        }
        if let Some(next) = authority.find("://").filter(|&i| i < len) {
            len = scheme_start_of(authority, next);
        }
        let end = authority_start + len;
        out.push_str(&rest[..scheme_start]);
        out.push_str(&mask_userinfo(&rest[scheme_start..end]));
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// Free `text` for display: what [`sanitize_external`] drops is dropped and
/// URL userinfo is masked, in one step.
///
/// With nothing to drop this is [`sanitize_urls_in_text`]. Otherwise a span
/// starts after every `://` outside an open span, whether its three characters
/// are shown or dropped, as long as nothing shown stands between them. It runs to the
/// first character that is shown and ends an authority (whitespace or
/// `/ ? #`). Where a span holds an `@`, shown or dropped, `***@` stands for
/// the span up to its last `@`.
#[must_use]
pub fn sanitize_text(text: &str) -> String {
    if kept_chars(text).map(|(_, c)| c.len_utf8()).sum::<usize>() == text.len() {
        return sanitize_urls_in_text(text);
    }
    mask_spans(text, false, |_| "***".to_owned())
}

/// [`sanitize_text`] for a stored record of what ran: the same spans are
/// masked, and what that function drops is kept outside them.
///
/// A span can hold commands, so `<words redacted: N>@` stands for it, with the
/// number of words removed. Only a `***` that was there before stays as it is:
/// mask plain URLs first where those are to read `***@`.
///
/// As in [`sanitize_urls_in_text`], a `"` closing a JSON string ends a span,
/// but not where a dropped character breaks the `://`, or whitespace or
/// `/ ? #` that is not shown stands before the last `@`: there it can be part of
/// the password.
#[must_use]
pub fn mask_urls_in_record(text: &str) -> String {
    mask_spans(text, true, |removed| {
        if removed == "***" {
            return removed.to_owned();
        }
        format!("<words redacted: {}>", removed.split_whitespace().count())
    })
}

/// An open span of [`mask_spans`]. Each place is an index into the text and one
/// into the result.
struct Span {
    start: (usize, usize),
    last_at: Option<(usize, usize)>,
    /// `last_at` as it was where a JSON string closed.
    json_at: Option<Option<(usize, usize)>>,
    /// Whether the last shown character is a `"`.
    quote: bool,
}

impl Span {
    /// Writes `stand_in` once, for all up to the last `@` that counts.
    fn close(self, text: &str, out: &mut String, stand_in: &impl Fn(&str) -> String) {
        let (from, start) = self.start;
        let hidden = |at: usize| {
            !text[..from].ends_with("://")
                || text[from..at].contains(|c: char| c.is_whitespace() || "/?#".contains(c))
        };
        let mut last = self.last_at;
        if let (Some((at, _)), Some(json_at)) = (last, self.json_at)
            && !hidden(at)
        {
            last = json_at;
        }
        if let Some((at, end)) = last {
            out.replace_range(start..end, &stand_in(&text[from..at]));
        }
    }
}

/// The spans of [`sanitize_text`] masked, or with `keep_dropped` those of
/// [`mask_urls_in_record`].
fn mask_spans(text: &str, keep_dropped: bool, stand_in: impl Fn(&str) -> String) -> String {
    let mut out = String::with_capacity(text.len());
    let mut kept = kept_chars(text).peekable();
    let mut span: Option<Span> = None;
    // Whether a `:`, and a `:/`, was just read, dropped characters aside.
    let (mut colon, mut slash) = (false, false);
    for (at, c) in text.char_indices() {
        let shown = kept.next_if(|&(k, _)| k == at).is_some();
        if let Some(open) = span.take_if(|_| shown && ends_authority(c)) {
            open.close(text, &mut out, &stand_in);
        }
        if let Some(open) = &mut span {
            if c == '@' {
                open.last_at = Some((at, out.len()));
            }
            if shown {
                if keep_dropped && open.quote && matches!(c, ',' | ':' | '}' | ']') {
                    open.json_at.get_or_insert(open.last_at);
                }
                open.quote = c == '"';
            }
        }
        // The `@` of a span stays, also where it is dropped.
        if shown || keep_dropped || (c == '@' && span.is_some()) {
            out.push(c);
        }
        let starts = slash && c == '/';
        (colon, slash) = (
            c == ':' || (!shown && colon),
            (colon && c == '/') || (!shown && slash),
        );
        if starts && span.is_none() {
            span = Some(Span {
                start: (at + c.len_utf8(), out.len()),
                last_at: None,
                json_at: None,
                quote: false,
            });
        }
    }
    if let Some(open) = span {
        open.close(text, &mut out, &stand_in);
    }
    out
}

/// Where the scheme ending at `sep` (the index of its `://`) starts in `text`.
fn scheme_start_of(text: &str, sep: usize) -> usize {
    text[..sep]
        .char_indices()
        .rev()
        .take_while(|&(_, c)| is_scheme_char(c))
        .last()
        .map_or(sep, |(i, _)| i)
}

/// Whether a URL parser (WHATWG, as reqwest's) reads another authority than
/// [`mask_userinfo`]: a special scheme needs no `//` and ends its authority
/// at `\` too, one but `file` skips any `/` and `\` after its `:`, and any
/// scheme ends at its first `:`.
fn misreads_authority(url: &str) -> bool {
    let start = url.len() - url.trim_start_matches(|c: char| c <= ' ').len();
    let Some(colon) = url[start..].find(':').map(|i| start + i) else {
        return false;
    };
    let scheme = &url[start..colon];
    let special = is_special(scheme);
    let Some(sep) = url.find("://") else {
        return special;
    };
    let rest = &url[sep + "://".len()..];
    let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    let file = scheme.eq_ignore_ascii_case("file");
    sep != colon || (special && ((!file && rest.starts_with('/')) || authority.contains('\\')))
}

/// Whether the authority shown may not be the one a parser reads, as
/// [`sanitize_url`] describes.
fn drops_a_delimiter_in_the_authority(url: &str) -> bool {
    let is_delimiter = |c: char| matches!(c, '/' | '?' | '#' | '\\');
    // A parser removes every tab and newline before it reads the input.
    let read: Vec<_> = url
        .char_indices()
        .filter(|&(_, c)| !matches!(c, '\t' | '\n' | '\r'))
        .collect();
    let kept: Vec<_> = kept_chars(url)
        .filter(|&(_, c)| !matches!(c, '\n' | '\t'))
        .collect();
    let shown = |at: usize| kept.binary_search_by_key(&at, |&(k, _)| k).is_ok();
    let as_shown = |span: Option<(usize, usize)>| {
        span.map(|(start, end)| {
            let next = |at: usize| kept.partition_point(|&(k, _)| k < at);
            (next(start), next(end))
        })
    };
    let input = authority(&read, url.len());
    let output = authority(&kept, url.len());
    if let (Some((_, a)), Some((_, b))) = (input, output)
        && as_shown(a) != as_shown(b)
    {
        return true;
    }
    if let Some((from, Some((start, _)))) = input
        && read
            .iter()
            .any(|&(at, _)| (from..start).contains(&at) && !shown(at))
    {
        return true;
    }
    let window = |parsed: Option<(usize, Option<(usize, usize)>)>| {
        parsed.and_then(|(from, span)| span.map(|(_, end)| (from, end)))
    };
    let (from, end) = window(input).or(window(output)).unwrap_or_else(|| {
        let from = kept
            .windows(3)
            .position(|w| [w[0].1, w[1].1, w[2].1] == [':', '/', '/'])
            .map_or(0, |i| kept[i + 2].0 + 1);
        let end = kept
            .iter()
            .find(|&&(at, c)| at >= from && is_delimiter(c))
            .map_or(url.len(), |&(at, _)| at);
        (from, end)
    });
    url.char_indices()
        .any(|(at, c)| (from..=end).contains(&at) && is_delimiter(c) && !shown(at))
}

/// Where a URL parser reads the scheme of `chars` (characters with their
/// offsets in a text of `len` bytes) to start, and its authority's span, if
/// any; `None` where it reads no scheme.
fn authority(chars: &[(usize, char)], len: usize) -> Option<(usize, Option<(usize, usize)>)> {
    let chars = &chars[chars.iter().take_while(|&&(_, c)| c <= ' ').count()..];
    let colon = chars.iter().position(|&(_, c)| !is_scheme_char(c))?;
    if chars[colon].1 != ':' || !chars.first()?.1.is_ascii_alphabetic() {
        return None;
    }
    let scheme: String = chars[..colon].iter().map(|&(_, c)| c).collect();
    let special = is_special(&scheme);
    let rest = &chars[colon + 1..];
    let file = scheme.eq_ignore_ascii_case("file");
    let start = if file {
        // A `file` host follows exactly two `/` or `\`; the path, anything else.
        let [(_, '/' | '\\'), (_, '/' | '\\'), ..] = rest else {
            return Some((chars[0].0, None));
        };
        2
    } else if special {
        rest.iter()
            .take_while(|&&(_, c)| matches!(c, '/' | '\\'))
            .count()
    } else if rest.iter().take(2).filter(|&&(_, c)| c == '/').count() == 2 {
        2
    } else {
        return Some((chars[0].0, None));
    };
    let end = rest[start..]
        .iter()
        .position(|&(_, c)| matches!(c, '/' | '?' | '#') || (special && c == '\\'))
        .map_or(rest.len(), |n| start + n);
    let at = |i: usize| rest.get(i).map_or(len, |&(at, _)| at);
    Some((chars[0].0, Some((at(start), at(end)))))
}

/// Whether a URL parser reads `scheme` as special.
fn is_special(scheme: &str) -> bool {
    ["http", "https", "ws", "wss", "ftp", "file"]
        .iter()
        .any(|s| scheme.eq_ignore_ascii_case(s))
}

/// Whether `b` is printable ASCII a URL parser neither skips nor reads as `/`.
fn is_plain(b: u8) -> bool {
    b.is_ascii_graphic() && b != b'\\'
}

fn is_scheme_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')
}

/// Whether `c` ends a URL authority embedded in text: the URL's own
/// path/query/fragment delimiters, whitespace and control characters.
///
/// Not quotes or shell metacharacters: userinfo may hold `$ ( ) ; '`, and a
/// span without an `@` is returned unchanged wherever it stops.
fn ends_authority(c: char) -> bool {
    c.is_whitespace() || c.is_control() || matches!(c, '/' | '?' | '#')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_of_extracts_authority_without_port() {
        assert_eq!(
            host_of("https://api.suse.de:443/request/1").as_deref(),
            Some("api.suse.de")
        );
        assert_eq!(host_of("not a url"), None);
    }

    /// Without the userinfo strip `host_of` returns the *username*, which the
    /// TLS hint would then name as the server that failed verification (#431).
    #[test]
    fn host_of_ignores_userinfo() {
        assert_eq!(
            host_of("https://user:pass@h.example/x").as_deref(),
            Some("h.example")
        );
        assert_eq!(
            host_of("https://token@h.example:443/x").as_deref(),
            Some("h.example")
        );
    }

    #[test]
    fn loopback_hosts_are_recognised() {
        for h in ["localhost", "127.0.0.1", "127.9.9.9", "::1", "[::1]"] {
            assert!(is_loopback(h), "{h}");
        }
        assert!(!is_loopback("example.com"));
        assert!(!is_loopback("10.0.0.1"));
    }

    #[test]
    fn sanitize_url_redacts_password() {
        let out = sanitize_url("https://alice:s3cret@host.example/api/v1?q=1");
        assert_eq!(out, "https://***@host.example/api/v1?q=1");
        assert!(!out.contains("s3cret"));
        assert!(!out.contains("alice"));
    }

    #[test]
    fn sanitize_url_redacts_username_only() {
        let out = sanitize_url("https://token@host.example:443/path");
        assert_eq!(out, "https://***@host.example:443/path");
        assert!(!out.contains("token"));
    }

    #[test]
    fn sanitize_url_without_userinfo_is_unchanged() {
        let url = "https://host.example:8080/a/b?c=d#e";
        assert_eq!(sanitize_url(url), url);
    }

    #[test]
    fn sanitize_url_at_in_path_is_not_userinfo() {
        let url = "https://host.example/users/me@example.com";
        assert_eq!(sanitize_url(url), url);
    }

    /// A URL from a document or a server reaches log lines through this, so
    /// what a terminal would act on goes, while the host stays readable and the
    /// userinfo is still masked.
    #[test]
    fn sanitize_url_drops_control_and_invisible_characters() {
        assert_eq!(
            sanitize_url(
                "https://us\u{9b}2Jer:p\u{202e}w@host.example/a\u{1b}[31mb?q=\u{202e}1\n2#f\u{7}"
            ),
            "https://***@host.example/ab?q=12#f"
        );
        assert_eq!(
            sanitize_url("https://host.example/pulls/1\u{9b}2J\u{202e}\nFORGED\tx"),
            "https://host.example/pulls/1FORGEDx"
        );
        assert_eq!(
            sanitize_url("alice:s3cret@host\u{202e}.example/x"),
            "***@host.example/x"
        );
        // Invisible format characters go too.
        assert_eq!(
            sanitize_url("https://u\u{200b}:p@host\u{200d}.example/a\u{e0041}b"),
            "https://***@host.example/ab"
        );
    }

    /// A `/`, `?` or `#` inside a dropped sequence does not hide the userinfo,
    /// and no host after it is shown.
    #[test]
    fn sanitize_url_masks_userinfo_a_dropped_sequence_hid() {
        for hidden in [
            "\u{1b}]x/\u{7}",
            "\u{9d}?\u{9c}",
            "\u{90}#\u{1b}\\",
            "\u{1b}[/m",
        ] {
            assert_eq!(
                sanitize_url(&format!("https://alice:s3cret{hidden}@host.example/p?q#f")),
                "https://***",
                "{hidden:?}"
            );
        }
    }

    /// Once something is dropped, nothing before the last `@` of the authority
    /// is returned, or of the input where an escape sequence stands in the
    /// authority.
    #[test]
    fn sanitize_url_returns_nothing_before_the_last_at_sign_once_it_drops() {
        // An `@` and a `/` inside a dropped sequence, in front of the userinfo.
        assert_eq!(
            sanitize_url("https://\u{1b}]@/\u{7}alice:s3cret@host.example/p"),
            "https://***"
        );
        // The `@` that ends the userinfo is itself dropped.
        assert_eq!(
            sanitize_url("https://alice:s3cret\u{1b}]/@\u{7}host.example/p"),
            "https://***"
        );
        // Text of several bytes a character on both sides.
        assert_eq!(
            sanitize_url("https://ålice:påss\u{7}@høst.example/ü"),
            "https://***@høst.example/ü"
        );
    }

    /// Once something is dropped, an `@` after the first shown `/`, `?` or `#`
    /// still ends no userinfo: the host shown is the one the URL points at.
    #[test]
    fn sanitize_url_reads_no_userinfo_past_the_authority_once_it_drops() {
        for (url, want) in [
            (
                "https://attacker.example/x\u{200b}@updates.example.com/repo",
                "https://attacker.example/x@updates.example.com/repo",
            ),
            (
                "https://attacker.example?q=\u{1b}[0m@updates.example.com",
                "https://attacker.example?q=@updates.example.com",
            ),
            (
                "https://host.example/users/me@example.com\n",
                "https://host.example/users/me@example.com",
            ),
            // An `@` in the authority, and something dropped after it.
            (
                "https://alice:s3cret@host.example/a\u{7}b@evil.example",
                "https://***@host.example/ab@evil.example",
            ),
            // A terminal reads the second `ESC ]` as a new sequence, up to `BEL`.
            (
                "https://\u{1b}]\u{1b}]@/\u{7}alice:s3cret@host.example/p",
                "https://***",
            ),
        ] {
            assert_eq!(sanitize_url(url), want, "{url:?}");
        }
    }

    /// Where a `/`, `?`, `#` or `\` stands before the `@` read as the end of
    /// userinfo, shown or dropped, no host is shown: the one after it may not
    /// be the URL's.
    #[test]
    fn sanitize_url_shows_no_host_past_a_delimiter_once_it_drops() {
        for (url, want) in [
            (
                "https://attacker\u{1b}[0m.example/x@good.example",
                "https://***",
            ),
            (
                "https://attacker\u{9b}0m.example/x@good.example",
                "https://***",
            ),
            // A parser strips a leading control or space and a tab or newline.
            ("\u{7}https://attacker.example/x@good.example", "***"),
            ("ht\ttps://attacker.example/x@good.example", "***"),
            ("https:/\t/attacker.example/x\u{200b}@good.example", "***"),
            (" https://attacker.example/x\u{200b}@good.example", "***"),
            // A special scheme needs no `//`: the host is still `attacker.example`.
            ("https:attacker.example/x\u{200b}@good.example", "***"),
            // An escape sequence hides the `/` that ends the authority.
            (
                "https://u\u{1b}]:p@attacker.example/x\u{7}@good.example",
                "https://***",
            ),
            // Something dropped in the userinfo, and an `@` in the path.
            (
                "https://a@b:s3\u{200b}cret@host.example/u/me@evil.example",
                "https://***",
            ),
            // A parser reads `\` as `/` in a special scheme.
            (
                "https://attacker.example\\x\u{200b}@good.example",
                "https://***",
            ),
        ] {
            assert_eq!(sanitize_url(url), want, "{url:?}");
        }
    }

    /// A `/`, `?`, `#` or `\` that a dropped sequence holds ends the authority
    /// a parser reads, so the text joined across it is no host to show.
    #[test]
    fn sanitize_url_shows_no_host_joined_across_a_dropped_delimiter() {
        for (url, want) in [
            ("https://go\u{1b}]/\u{7}od.example/p", "https://***"),
            ("https://u@go\u{1b}]/\u{7}od.example", "https://***"),
            ("foo://UUU@\u{9d}/\u{9c}host.example", "foo://***"),
            ("https://go\u{9d}?\u{9c}od.example/p", "https://***"),
            ("https://go\u{90}#\u{9c}od.example", "https://***"),
            ("https://go\u{9b}\\od.example", "https://***"),
            // A parser strips the leading control: the host is still `go`.
            ("\u{7}https://go\u{1b}]/\u{7}od.example/p", "***"),
            ("https:/\t/go\u{1b}]/\u{7}od.example/p", "***"),
            // A parser skips every `/` and `\` after a special scheme's `:`.
            ("https:/go\u{1b}]/\u{7}od.example/p", "***"),
            ("https:///go\u{1b}]/\u{7}od.example/p", "https://***"),
            ("https:\\go\u{1b}]/\u{7}od.example", "***"),
            ("https://\\go\u{1b}]/\u{7}od.example", "https://***"),
            ("HTTPS:/go\u{1b}]/\u{7}od.example", "***"),
            ("http:/go\u{1b}]/\u{7}od.example", "***"),
            ("ws:/go\u{1b}]/\u{7}od.example", "***"),
            ("wss:/go\u{1b}]/\u{7}od.example", "***"),
            // A parser strips a leading space too.
            (" https:/go\u{1b}]/\u{7}od.example/p", "***"),
            (" https:///go\u{1b}]/\u{7}od.example/p", "***"),
            (" https:\\go\u{1b}]/\u{7}od.example", "***"),
            ("  \u{7} HTTPS:/go\u{1b}]/\u{7}od.example", "***"),
            ("ftp:///go\u{9d}?\u{9c}od.example", "ftp://***"),
            ("file:\\\\go\u{1b}]/\u{7}od.example", "***"),
            ("https:/\u{1b}]/\u{7}/good.example/p", "***"),
            // A parser strips a leading `ESC`, which as shown takes a letter.
            ("\u{1b}https:/go\u{1b}]/\u{7}od.example/p", "***"),
            ("\u{1b} https:/go\u{1b}]/\u{7}od.example/p", "***"),
            ("\u{1b}https:\\go\u{1b}]/\u{7}od.example", "***"),
            ("\u{1b}wss:/go\u{1b}]/\u{7}od.example", "***"),
            ("\u{1b}xhttps:/go\u{1b}]/\u{7}od.example", "***"),
            ("\u{1b}hfoo://host.example/p", "***"),
            // A parser ends the host at the dropped `?`.
            ("https://good.example\u{9d}?\u{9c}/p", "https://***"),
            // A parser reads no scheme here; the shown text is read instead.
            ("ht\u{7}tps:/go\u{1b}]/\u{7}od.example", "***"),
            // The host a parser reads is the dropped control.
            ("https:/\u{7}/good.example/p", "***"),
            ("foo:/\u{7}/good.example/p", "***"),
            // A parser ends a special scheme's host at `\`, and no other's.
            (
                "https://host.example\\a\u{1b}]/\u{7}b",
                "https://host.example\\ab",
            ),
            ("foo://host.example\\a\u{1b}]/\u{7}b", "foo://***"),
            // A scheme starts with a letter and ends at `:`: a parser reads
            // none here.
            ("\u{1b}1foo://host.example/p", "foo://host.example/p"),
            ("ht\u{7}tps://host.example/p", "https://host.example/p"),
            // The authority ends at `?` and `#` too.
            (
                "https://host.example?a\u{1b}]/\u{7}b",
                "https://host.example?ab",
            ),
            (
                "https://host.example#a\u{1b}]/\u{7}b",
                "https://host.example#ab",
            ),
            // A parser removes a tab or newline, as the filter does.
            ("https:/\t/host.example/p\u{7}", "https://host.example/p"),
            ("https:/\n/host.example/p\u{7}", "https://host.example/p"),
            ("https:/\r/host.example/p", "https://host.example/p"),
            // Only `//` right after a non-special scheme's `:` opens an
            // authority, so the joined text here is in the path.
            ("foo:///go\u{1b}]/\u{7}od.example", "foo:///good.example"),
            ("foo:/go\u{1b}]/\u{7}od.example", "foo:/good.example"),
            // Past the first shown `/`, or with no delimiter in it, a dropped
            // sequence joins no host.
            (
                "https://host.example/a\u{1b}]/\u{7}b",
                "https://host.example/ab",
            ),
            (
                "https://\u{1b}[1mhost\u{1b}[0m.example/p",
                "https://host.example/p",
            ),
            // With no scheme read in either text, the authority is taken from
            // the first shown `://` to the first shown delimiter.
            ("1foo://go\u{1b}]/\u{7}od.example/p", "1foo://***"),
            (
                "1foo\u{1b}]/\u{7}://host.example/p",
                "1foo://host.example/p",
            ),
            (
                "1foo://host.example/a\u{1b}]/\u{7}b",
                "1foo://host.example/ab",
            ),
        ] {
            assert_eq!(sanitize_url(url), want, "{url:?}");
        }
    }

    /// A parser skips `/`, `\`, tab and newlines after a special scheme's
    /// `:`, so an authority that is empty or not printable ASCII ends no
    /// userinfo at its first `/`.
    #[test]
    fn sanitize_url_masks_userinfo_past_an_unplain_authority_once_it_drops() {
        for url in [
            "https:///alice:s3cret@host.example/p\u{7}",
            "https://\n/alice:s3cret@host.example/p",
            "http://\r\t//alice:s3cret@host.example/p",
            "https://\\/alice:s3cret@host.example/p\u{7}",
            "https://\u{200b}/alice:s3cret@host.example/p",
        ] {
            let scheme = &url[..url.find("://").unwrap() + 3];
            assert_eq!(sanitize_url(url), format!("{scheme}***"), "{url:?}");
        }
    }

    /// The scheme is kept then only if it is plain and starts the input.
    #[test]
    fn sanitize_url_keeps_only_a_plain_leading_scheme_once_it_drops() {
        for url in [
            "://alice:s3cret@host.example\u{7}",
            "https:\u{1b}]://x/\u{7}//alice:s3cret@host.example/p",
            "alice:s3cret\u{7}://x@host.example/p",
            "a:b://x@host.example/p\n",
        ] {
            assert_eq!(sanitize_url(url), "***", "{url:?}");
        }
    }

    /// Any two of these at any two places up to just past the `@`: no
    /// character of the userinfo is returned, no control or invisible one.
    #[test]
    fn sanitize_url_returns_no_userinfo_whatever_is_dropped() {
        const PIECES: [&str; 17] = [
            "\u{7}",
            "\u{9c}",
            "\r",
            "\n",
            "\t",
            "\u{200b}",
            "\u{202e}",
            "\u{1b}]",
            "\u{9d}",
            "\u{1b}[",
            "\u{9b}",
            "\u{1b}[31m",
            "\u{9d}/\u{9c}",
            "\u{9d}?\u{7}",
            "\u{90}#\u{9c}",
            "\u{9b}/m",
            "\u{1b}]@/\u{7}",
        ];
        for base in [
            "https://UUU:WWW@host.example/p",
            "https:///UUU:WWW@host.example/p",
            "UUU:WWW@host.example/p",
        ] {
            let last = base.find('@').unwrap() + 2;
            for (i, j) in (0..=last).flat_map(|i| (i..=last).map(move |j| (i, j))) {
                for (a, b) in PIECES
                    .iter()
                    .flat_map(|a| PIECES.iter().map(move |b| (a, b)))
                {
                    let url = format!("{}{a}{}{b}{}", &base[..i], &base[i..j], &base[j..]);
                    let out = sanitize_url(&url);
                    assert!(
                        !out.contains(|c: char| {
                            matches!(c, 'U' | 'W')
                                || c.is_control()
                                || crate::sanitize::is_invisible_format(c)
                        }),
                        "{url:?} -> {out:?}"
                    );
                }
            }
        }
    }

    /// With nothing to drop and an authority a URL parser reads the same way,
    /// the result is the mask alone.
    #[test]
    fn sanitize_url_of_plain_text_is_the_mask_alone() {
        for url in [
            "https://alice:s3cret@host.example:8080/a/b?c=d#e",
            "https://token@host.example",
            "https://a@b@host.example/x@y",
            "https://host.example:8080/a/b?c=d#e",
            "https://host.example/users/me@example.com",
            "https://host.example?to=me@example.com",
            "ssh://git@host.example/repo.git",
            "alice:s3cret@host.example/x",
            "a@b://host.example/x",
            "a@b://alice:s3cret@host.example/x",
            "x://a://b@c/d",
            " https://alice:s3cret@host.example/x",
            "https://høst.example/a\\b@evil.example",
            "foo://alice\\x@host.example/p",
            "żółw://ålice:påss@høst.example/ü",
            "https://@host.example",
            "https://alice@",
            "://alice@host.example",
            "host.example/x",
            "@",
            "",
        ] {
            assert_eq!(sanitize_url(url), mask_userinfo(url), "{url:?}");
        }
    }

    /// With nothing to drop, where a URL parser reads another authority than
    /// the mask, no host is shown: a special scheme needs no `//`, skips any
    /// `/` and `\` after it and ends its authority at `\` too.
    #[test]
    fn sanitize_url_shows_no_host_a_parser_reads_elsewhere() {
        for (url, want) in [
            ("https:attacker.example/x@good.example", "***"),
            ("https://attacker.example\\x@good.example", "https://***"),
            ("HTTPS:attacker.example?x@good.example", "***"),
            (" wss:/attacker.example#x@good.example", "***"),
            ("https:\\\\attacker.example/x@good.example", "***"),
            ("https:///alice:s3cret@host.example/p", "https://***"),
            ("http://\\/alice:s3cret@host.example/p", "http://***"),
            ("foo:bar://x@good.example", "***"),
            ("https:alice:s3cret@host.example/x", "***@host.example/x"),
            ("ftp:attacker.example/x@good.example", "***"),
            ("ws://attacker.example\\x@good.example", "ws://***"),
        ] {
            assert_eq!(sanitize_url(url), want, "{url:?}");
        }
    }

    /// `file` is a special scheme too: a parser ends its host at `\`, but
    /// reads one only after exactly two `/` or `\`, so `file:///` is no
    /// misread.
    #[test]
    fn sanitize_url_reads_file_as_a_special_scheme() {
        for (url, want) in [
            ("file://attacker.example\\x@good.example", "file://***"),
            ("FILE:attacker.example/x@good.example", "***"),
            ("file:///p", "file:///p"),
            ("file:///home/u/a@b.txt", "file:///home/u/a@b.txt"),
            ("file://host/p", "file://host/p"),
            ("file://localhost/etc/x", "file://localhost/etc/x"),
            ("file:///go\u{1b}]/\u{7}od.example", "file:///good.example"),
            ("file:/go\u{1b}]/\u{7}od.example", "file:/good.example"),
            ("file://go\u{1b}]/\u{7}od.example", "file://***"),
        ] {
            assert_eq!(sanitize_url(url), want, "{url:?}");
        }
    }

    #[test]
    fn sanitize_url_unparseable_with_at_fails_closed() {
        let out = sanitize_url("alice:s3cret@host.example/x");
        assert_eq!(out, "***@host.example/x");
        assert!(!out.contains("s3cret"));
    }

    #[test]
    fn text_masks_each_shape_of_userinfo() {
        for (input, want) in [
            ("https://u:p@h:443/r?q=1", "https://***@h:443/r?q=1"),
            ("ftp://token@h/r", "ftp://***@h/r"),
            ("https://u:p@[2001:db8::1]/r", "https://***@[2001:db8::1]/r"),
            ("https://u%40x:p%3Ay@h/r", "https://***@h/r"),
            ("nfs://u:p@server/export", "nfs://***@server/export"),
            ("https://u:p@h", "https://***@h"),
            ("https://h/a@b", "https://h/a@b"),
            ("https://h:8080/a/b?c=d#e", "https://h:8080/a/b?c=d#e"),
            ("no urls here, only u@host", "no urls here, only u@host"),
            ("", ""),
        ] {
            assert_eq!(sanitize_urls_in_text(input), want, "input {input:?}");
        }
    }

    #[test]
    fn text_masks_every_url_in_a_command_line() {
        let got = sanitize_urls_in_text("zypper ar 'https://u:p@h/r' x; echo https://a:b@j/q");
        assert_eq!(got, "zypper ar 'https://***@h/r' x; echo https://***@j/q");
    }

    #[test]
    fn text_masks_a_url_nested_in_another_urls_query() {
        let got = sanitize_urls_in_text("https://u:p@h/r?mirror=https://a:b@j/q");
        assert_eq!(got, "https://***@h/r?mirror=https://***@j/q");
    }

    #[test]
    fn text_keeps_surrounding_quotes_and_punctuation() {
        for (input, want) in [
            (
                "Repository 'https://u:p@h/r' is invalid.",
                "Repository 'https://***@h/r' is invalid.",
            ),
            ("(https://u:p@h/r)", "(https://***@h/r)"),
            ("\"https://u:p@h\"", "\"https://***@h\""),
            ("failed https://u:p@h/r.", "failed https://***@h/r."),
            ("url=https://u:p@h/r,x", "url=https://***@h/r,x"),
            ("a\nhttps://u:p@h/r\nb", "a\nhttps://***@h/r\nb"),
            ("ünï https://u:p@h/ü", "ünï https://***@h/ü"),
        ] {
            assert_eq!(sanitize_urls_in_text(input), want, "input {input:?}");
        }
    }

    /// RFC 3986 allows these sub-delims in userinfo; a scan that stops at them
    /// never reaches the `@`.
    #[test]
    fn text_masks_a_password_with_shell_metacharacters() {
        let got: Vec<_> = ["se$cret", "se(cret", "se)cret", "se;cret", "se'cret"]
            .map(|pw| sanitize_urls_in_text(&format!("zypper ar https://user:{pw}@host/repo x")))
            .into();
        assert_eq!(got, vec!["zypper ar https://***@host/repo x"; 5]);
        assert_eq!(
            sanitize_urls_in_text("'https://u:it'\\''s@h/r'"),
            "'https://***@h/r'"
        );
    }

    #[test]
    fn text_without_userinfo_next_to_metacharacters_is_untouched() {
        for t in [
            "curl https://host; echo done",
            "curl https://host;echo done",
            "(see https://host)",
            "(https://host/x)",
            "echo \"$URL\" https://h\"$X\"",
            "a https://h$(b) c",
            "curl https://host/a; echo user@example",
            "curl https://host; echo user@example",
            "curl https://host?to=user@example",
            "curl https://host#user@example",
            "https://host user@example https://h2",
            "https://host.example\u{a0}admin@example.com",
            "https://host.example\u{2028}admin@example.com",
        ] {
            assert_eq!(sanitize_urls_in_text(t), t);
        }
    }

    /// No real userinfo, but an `@` inside the authority span is masked
    /// fail-closed; nothing past the span changes.
    #[test]
    fn text_false_positive_mask_stays_inside_the_authority() {
        assert_eq!(
            sanitize_urls_in_text("\"https://host\"@foo/x y@z"),
            "\"https://***@foo/x y@z"
        );
        assert_eq!(
            sanitize_urls_in_text("https://host;echo@x rest"),
            "https://***@x rest"
        );
    }

    #[test]
    fn text_masks_a_url_that_follows_another_without_whitespace() {
        for (input, want) in [
            (
                r#"{"a":"https://host","b":"https://u:p@h2/x"}"#,
                r#"{"a":"https://host","b":"https://***@h2/x"}"#,
            ),
            (
                "https://host;https://u:p@h2/x",
                "https://host;https://***@h2/x",
            ),
            (
                "'https://host''https://u:p@h2/x'",
                "'https://host''https://***@h2/x'",
            ),
            (
                "(https://host)(https://u:p@h2/x)",
                "(https://host)(https://***@h2/x)",
            ),
            (
                "https://host|https://u:p@h2/x",
                "https://host|https://***@h2/x",
            ),
            (
                "https://host https://u:p@h2/x",
                "https://host https://***@h2/x",
            ),
            (
                r#"{"a":"https://u:p@h1","b":"https://u:q@h2/x"}"#,
                r#"{"a":"https://***@h1","b":"https://***@h2/x"}"#,
            ),
            (
                "https://u:p@h1;https://u:q@h2/x",
                "https://***@h1;https://***@h2/x",
            ),
        ] {
            assert_eq!(sanitize_urls_in_text(input), want, "input {input:?}");
        }
    }

    /// Whatever sits between two URLs, neither password survives.
    #[test]
    fn text_leaks_no_password_between_adjacent_urls() {
        let seps = [
            "",
            " ",
            ";",
            "|",
            ",",
            "'",
            "''",
            ")(",
            "\",\"b\":\"",
            "\"",
            "$(",
        ];
        for first in [
            "https://host",
            "https://u:s3cret@h1",
            "https://u:s3cret@h1/p",
        ] {
            for sep in seps {
                let input = format!("{first}{sep}https://u:s3cret@h2/x");
                let got = sanitize_urls_in_text(&input);
                assert!(!got.contains("s3cret"), "{input:?} -> {got:?}");
            }
        }
    }

    /// `"` cannot occur unencoded in userinfo, so a `"` closing a JSON string
    /// ends the authority and a later `@` in the record is left alone.
    #[test]
    fn text_keeps_a_json_record_after_a_bare_host_url() {
        for t in [
            r#"{"a":"https://host","email":"a@b.c"}"#,
            r#"["https://host","a@b.c"]"#,
            r#"{"https://host":"a@b.c"}"#,
            r#"{"a":"https://host"}@x"#,
            r#"["https://host"]a@b.c"#,
        ] {
            assert_eq!(sanitize_urls_in_text(t), t);
        }
    }

    #[test]
    fn text_masking_is_idempotent() {
        let once = sanitize_urls_in_text("echo https://u:p@h/r https://a@j");
        assert_eq!(sanitize_urls_in_text(&once), once);
    }

    #[test]
    fn text_without_a_scheme_separator_is_untouched() {
        let t = "plain u:p@h/r text";
        assert_eq!(sanitize_urls_in_text(t), t);
    }

    /// The `cases` that [`sanitize_text`] does not turn into their second
    /// half, each with what it gave.
    fn text_misses<'a>(cases: &[(&'a str, &str)]) -> Vec<(&'a str, String)> {
        cases
            .iter()
            .map(|&(text, want)| (text, want, sanitize_text(text)))
            .filter(|(_, want, got)| got != want)
            .map(|(text, _, got)| (text, got))
            .collect()
    }

    /// A dropped sequence before the `@`, or one that takes the `@` with it,
    /// does not show the userinfo.
    #[test]
    fn sanitize_text_masks_userinfo_whatever_becomes_of_its_at_sign() {
        let want = "GET https://***@host.example/p failed";
        let misses = text_misses(&[
            (
                "GET https://alice:s3cret\u{1b}]0;title\u{7}@host.example/p failed",
                want,
            ),
            (
                "GET https://alice:s3cret\u{1b}]x/\u{7}@host.example/p failed",
                want,
            ),
            ("GET https://alice:s3cret\u{9b}@host.example/p failed", want),
            (
                "GET https://alice:s3cret\u{1b}[/@host.example/p failed",
                want,
            ),
            (
                "GET https://alice:s3cret\u{9b}/@host.example/p failed",
                want,
            ),
            ("GET https://alice:s3cret\u{1b}@host.example/p failed", want),
            (
                "GET https://alice:s3cret\u{1b}]@\u{7}host.example/p failed",
                want,
            ),
            (
                "GET https://alice:s3cret\u{1b}]/@\u{7}host.example/p failed",
                want,
            ),
            // An unterminated sequence takes the `@` and the rest of the text.
            (
                "GET https://alice:s3\u{1b}]cret@host.example/p failed",
                "GET https://***@",
            ),
        ]);
        assert!(misses.is_empty(), "{misses:#?}");
    }

    /// A separator that the dropping makes, or takes in part or whole, still
    /// starts a span.
    #[test]
    fn sanitize_text_finds_a_separator_through_dropped_characters() {
        let misses = text_misses(&[
            (
                "see https:\u{200b}//alice:s3cret@host.example/p",
                "see https://***@host.example/p",
            ),
            (
                "see https:/\u{1b}[m/alice:s3cret@host.example/p",
                "see https://***@host.example/p",
            ),
            (
                "GET https\u{9b}://alice:s3cret@host.example/p",
                "GET https***@host.example/p",
            ),
            (
                "GET https:\u{9b}//alice:s3cret@host.example/p",
                "GET https:***@host.example/p",
            ),
            (
                "GET https:/\u{9b}/alice:s3cret@host.example/p",
                "GET https:/***@host.example/p",
            ),
            (
                "\u{1b}]0;https://\u{7}alice:s3cret@host.example/p",
                "***@host.example/p",
            ),
        ]);
        assert!(misses.is_empty(), "{misses:#?}");
    }

    /// Nothing of a span is shown before its last `@`; a `/` that is dropped
    /// does not end the span and a separator inside it does not restart it.
    #[test]
    fn sanitize_text_shows_nothing_of_a_span_before_its_last_at_sign() {
        let want = "https://***@host.example/p";
        let misses = text_misses(&[
            ("https://\u{1b}]@\u{7}alice:s3cret@host.example/p", want),
            ("https://\u{1b}]@/\u{7}alice:s3cret@host.example/p", want),
            ("https://alice:s3\u{1b}]://\u{7}cret@host.example/p", want),
            ("https://alice\u{7}:s3cret@b@host.example/p", want),
            // The price: a `"` that closes a JSON string does not end a span.
            (
                "{\"a\":\"https://host\",\"email\":\"a@b.c\"}\u{7}",
                r#"{"a":"https://***@b.c"}"#,
            ),
        ]);
        assert!(misses.is_empty(), "{misses:#?}");
    }

    /// An `@` past the end of a span stays: after the URL or in its path.
    #[test]
    fn sanitize_text_keeps_an_at_sign_outside_a_span() {
        let misses = text_misses(&[
            (
                "see https://host.example/p\u{7} or mail admin@example.com",
                "see https://host.example/p or mail admin@example.com",
            ),
            (
                "https://host.example\u{1b}[0m admin@example.com",
                "https://host.example admin@example.com",
            ),
            (
                "a\nhttps://host.example\nadmin@example.com\r",
                "a\nhttps://host.example\nadmin@example.com",
            ),
            (
                "https://host.example\tadmin@example.com\r",
                "https://host.example\tadmin@example.com",
            ),
            (
                "https://host.example\u{a0}admin@example.com\u{7}",
                "https://host.example\u{a0}admin@example.com",
            ),
            (
                "https://host.example\u{2028}admin@example.com\u{7}",
                "https://host.example\u{2028}admin@example.com",
            ),
            (
                "https://host.example/users/me@example.com\u{7}",
                "https://host.example/users/me@example.com",
            ),
            (
                "https://host.example?to=me@example.com\u{7}",
                "https://host.example?to=me@example.com",
            ),
            (
                "https://host.example#me@example.com\u{7}",
                "https://host.example#me@example.com",
            ),
        ]);
        assert!(misses.is_empty(), "{misses:#?}");
    }

    /// Text with no `://`, as given or as shown, is only filtered.
    #[test]
    fn sanitize_text_keeps_an_at_sign_in_text_without_a_url() {
        let misses = text_misses(&[
            (
                "\u{1b}[31merror\u{1b}[0m: mail admin@example.com",
                "error: mail admin@example.com",
            ),
            (
                "alice:s3cret\u{7}@host.example/p",
                "alice:s3cret@host.example/p",
            ),
            // A `]` is shown inside the separator.
            (
                "\u{9d}x https:\u{1b}]//alice:s3cret@host.example/p",
                "]//alice:s3cret@host.example/p",
            ),
        ]);
        assert!(misses.is_empty(), "{misses:#?}");
    }

    #[test]
    fn sanitize_text_masks_each_url_of_a_line() {
        let misses = text_misses(&[
            (
                "a https://alice:s3cret\u{7}@h1.example/x b https://host.example/y \
                 c https://alice:s3cret@h2.example/q admin@example.com",
                "a https://***@h1.example/x b https://host.example/y \
                 c https://***@h2.example/q admin@example.com",
            ),
            (
                "https://alice:s3cret@h1.example;https://alice:s3cret\u{9b}@h2.example/x",
                "https://***@h1.example;https://***@h2.example/x",
            ),
        ]);
        assert!(misses.is_empty(), "{misses:#?}");
    }

    /// Text of several bytes a character, kept and dropped.
    #[test]
    fn sanitize_text_masks_in_multi_byte_text() {
        let misses = text_misses(&[
            (
                "żółw https://ålice:påss\u{200b}@høst.example/ü — ok",
                "żółw https://***@høst.example/ü — ok",
            ),
            (
                "żółw\u{9b}m https://ålice:påss\u{9b}@høst.example/ü",
                "żółw https://***@høst.example/ü",
            ),
        ]);
        assert!(misses.is_empty(), "{misses:#?}");
    }

    /// With nothing to drop the result is that of [`sanitize_urls_in_text`].
    #[test]
    fn sanitize_text_of_plain_text_is_the_mask_alone() {
        let record = r#"{"a":"https://host","email":"a@b.c"}"#;
        assert_eq!(sanitize_text(record), record);
        let texts = [
            "zypper ar 'https://alice:s3cret@host.example/r' x; echo https://a:b@j/q",
            "GET https://alice:s3cret@host.example/p failed",
            "GET https://***@host.example/p failed",
            r#"{"a":"https://høst","ü":"a@b.c"}"#,
            r#"{"a":"https://alice:s3cret@h1","b":"https://alice:s3cret@h2/x"}"#,
            "https://host;echo@x rest",
            "https://host user@example https://h2",
            "a\nhttps://alice:s3cret@host.example/r\n\tb",
            "no urls here, only alice@host",
            "alice:s3cret@host.example/p",
            "",
        ];
        assert_eq!(texts.map(sanitize_text), texts.map(sanitize_urls_in_text),);
    }

    /// The record loses the span up to the `@`, marks that, and keeps every
    /// other character that is dropped for display.
    #[test]
    fn mask_urls_in_record_keeps_what_is_dropped_outside_a_span() {
        for (text, want) in [
            (
                "\u{1b}[1mGET\u{1b}[0m https://alice:s3cret\u{1b}]x/\u{7}@host.example/p\u{7} \u{9d}t\u{9c}failed\r",
                "\u{1b}[1mGET\u{1b}[0m https://<words redacted: 1>@host.example/p\u{7} \u{9d}t\u{9c}failed\r",
            ),
            (
                "https:\u{200b}//alice:s3cret@host\u{202e}.example/p",
                "https:\u{200b}//<words redacted: 1>@host\u{202e}.example/p",
            ),
            (
                "\u{1b}]8;;https://alice:s3cret@host.example/\u{7}link\u{1b}]8;;\u{7} end",
                "\u{1b}]8;;https://<words redacted: 1>@host.example/\u{7}link\u{1b}]8;;\u{7} end",
            ),
            // Nothing dropped; userinfo that is masked already is not marked.
            (
                r#"{"a":"https://h1","b":"c@d"} https://u:p@h/ https://***@h"#,
                r#"{"a":"https://h1","b":"c@d"} https://<words redacted: 1>@h/ https://***@h"#,
            ),
            (
                "https://***@h\u{7} https://u:\u{1b}] p\nq@h",
                "https://***@h\u{7} https://<words redacted: 3>@h",
            ),
            // An unterminated sequence hides the rest from a terminal only.
            (
                "curl https://alice:s3cret@host.example/p; printf \u{1b}]0; reboot",
                "curl https://<words redacted: 1>@host.example/p; printf \u{1b}]0; reboot",
            ),
            (
                "\u{1b}[31merror\u{1b}[0m: https://host.example/p mail admin@example.com\u{7}",
                "\u{1b}[31merror\u{1b}[0m: https://host.example/p mail admin@example.com\u{7}",
            ),
        ] {
            assert_eq!(mask_urls_in_record(text), want, "{text:?}");
        }
    }

    /// A line ending or a colour code in compact JSON does not make the mask take
    /// more of it: the `@` of another string stays.
    #[test]
    fn mask_urls_in_record_keeps_compact_json() {
        for text in [
            r#"{"a":"https://h/x","b":"https://h2","c":"a@b"}"#,
            "{\"a\":\"https://h/x\",\"b\":\"https://h2\",\"c\":\"a@b\"}\n",
            "{\"a\":\"https://h/x\",\"b\":\"https://h2\",\"c\":\"a@b\"}\r\n",
            "\u{1b}[1m{\"a\":[\"https://h2\"],\"c\":\"a@b\"}\u{1b}[0m",
            "{\"a\":\"https://h2\"}\u{1b}[0m@x",
            // The colours of each token.
            "{\u{1b}[0m\"https://h2\"\u{1b}[0m\u{1b}[1;39m:\u{1b}[0m\u{1b}[0;32m\"a@b\"\u{1b}[0m}",
        ] {
            assert_eq!(mask_urls_in_record(text), text);
        }
        for end in ["\n", "\r\n", "\u{1b}[0m"] {
            assert_eq!(
                mask_urls_in_record(&format!(
                    r#"{{"a":"https://u:p@h1","b":"c@d","e":"https://u:p@h2"}}{end}"#
                )),
                format!(
                    r#"{{"a":"https://<words redacted: 1>@h1","b":"c@d","e":"https://<words redacted: 1>@h2"}}{end}"#
                )
            );
        }
    }

    /// A `",` in the password of a hidden URL does not end its span.
    #[test]
    fn mask_urls_in_record_takes_a_json_quote_in_a_hidden_password() {
        for (text, want) in [
            (
                "https:\u{200b}//alice:s3\",cret@h/p",
                "https:\u{200b}//<words redacted: 1>@h/p",
            ),
            (
                "https://alice:s3\",cret\u{1b}]/\u{7}@h/p",
                "https://<words redacted: 1>@h/p",
            ),
            (
                "https://alice:s3\",cret\u{9d}?\u{7}@h/p",
                "https://<words redacted: 1>@h/p",
            ),
            (
                "https://alice:s3\",cret\u{1b}[#m@h/p",
                "https://<words redacted: 1>@h/p",
            ),
            (
                "https://alice:s3\",cret\u{1b}]0; t\u{7}@h/p",
                "https://<words redacted: 2>@h/p",
            ),
            (
                "https://alice:s3\",cret\r@h/p",
                "https://<words redacted: 1>@h/p",
            ),
            // Not hidden: only a `"` that is the last shown character before the
            // `,` ends it.
            (
                "x=https://h/?m=https://alice:s3\"cr,et@h2/p",
                "x=https://h/?m=https://<words redacted: 1>@h2/p",
            ),
        ] {
            assert_eq!(mask_urls_in_record(text), want, "{text:?}");
        }
    }

    /// A span is read for its stand-in once, however many `@` it holds: the
    /// text comes from a client, and may be megabytes long.
    #[test]
    fn mask_spans_reads_a_span_once() {
        let ats = "a@b ".repeat(1000);
        for (text, want) in [
            (
                format!("https:\u{200b}//{}h", ats.replace(' ', "")),
                "https:\u{200b}//X@bh",
            ),
            (format!("https://h\u{1b}]{ats}"), "https://X@b "),
            (format!("https://{}/", ats.replace(' ', "")), "https://X@b/"),
        ] {
            let read = std::cell::RefCell::new(Vec::new());
            let out = mask_spans(&text, true, |removed| {
                read.borrow_mut().push(removed.len());
                "X".to_owned()
            });
            assert_eq!(out, want);
            let read = read.into_inner();
            assert_eq!(read.len(), 1, "{} bytes read", read.iter().sum::<usize>());
        }
    }

    /// Any two of these at any two places up to just past the `@` and not
    /// inside the `://`: no character of the userinfo is shown, no control or
    /// invisible one, also for text that was masked as given before. No piece
    /// can show a `/`, `?`, `#` or whitespace, which would end the URL as shown.
    #[test]
    fn sanitize_text_shows_no_userinfo_whatever_is_dropped() {
        const PIECES: [&str; 15] = [
            "\u{7}",
            "\u{9c}",
            "\r",
            "\u{200b}",
            "\u{202e}",
            "\u{1b}]",
            "\u{9d}",
            "\u{1b}[",
            "\u{9b}",
            "\u{1b}[31m",
            "\u{9d}/\u{9c}",
            "\u{9d}?\u{7}",
            "\u{90}#\u{9c}",
            "\u{9b}/m",
            "\u{1b}]@\u{7}",
        ];
        let base = "GET https://UUU:WWW@host.example/p failed";
        let sep = base.find("://").unwrap();
        let places =
            || (0..=base.find('@').unwrap() + 2).filter(|p| !(sep + 1..sep + 3).contains(p));
        for (i, j) in places().flat_map(|i| places().filter(move |&j| j >= i).map(move |j| (i, j)))
        {
            for (a, b) in PIECES
                .iter()
                .flat_map(|a| PIECES.iter().map(move |b| (a, b)))
            {
                let text = format!("{}{a}{}{b}{}", &base[..i], &base[i..j], &base[j..]);
                let record = mask_urls_in_record(&text);
                assert!(!record.contains(['U', 'W']), "{text:?} -> {record:?}");
                assert!(
                    record.ends_with("ost.example/p failed"),
                    "{text:?} -> {record:?}"
                );
                for out in [
                    sanitize_text(&text),
                    sanitize_text(&sanitize_urls_in_text(&text)),
                ] {
                    assert!(
                        !out.contains(|c: char| {
                            matches!(c, 'U' | 'W')
                                || (c.is_control() && c != '\n')
                                || crate::sanitize::is_invisible_format(c)
                        }),
                        "{text:?} -> {out:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn sanitize_urls_in_text_keeps_every_byte_but_the_userinfo() {
        assert_eq!(
            sanitize_urls_in_text("zypper ar https://u:p@h\u{202e}.example/a\u{1b}[31m x"),
            "zypper ar https://***@h\u{202e}.example/a\u{1b}[31m x"
        );
    }
}
