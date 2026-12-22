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

use std::cell::Cell;

#[cfg(test)]
use crate::sanitize::steps;
use crate::sanitize::{Sequence, kept_chars, sanitize_external, shown_chars};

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
    if out == url && !misreads_authority(url, url.find("://")) {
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
///
/// Where a URL parser reads another authority, it fails closed: all after a
/// plain scheme's `:` or `://` up to the last `@` before the `/ ? #` that ends
/// the authority that parser reads is masked. That parser removes tab and
/// newlines first, and the scheme is read as shown, without what
/// [`sanitize_external`] drops.
///
/// A `/`, `?` or `#` that [`sanitize_external`] drops ends no authority, as a
/// terminal shows the userinfo around it: `https://user:pa<ESC>[?mss@host/`
/// becomes `https://***@host/`.
///
/// A parser ends a special scheme's authority at a `\` too, but a shell may
/// unquote that. So where one stands before the `@`, past those right after the
/// `://` of a scheme other than `file`, all up to the `@` is masked and the
/// host after it as well, without the `@`: `https://a\b@host/p` becomes
/// `https://***/p`. The host ends at a quote, a `,`, `*` or `@`, whitespace or
/// a shell metacharacter, so one in quotes, as in `https://a\b@"host"/p`, is
/// still shown, and so is what follows a `$(` in it. One in an escape sequence
/// other than a colour code ends it too, as a shell still splits there. A name
/// such as `https` stays where a `://` follows, as another URL may start there,
/// and that URL keeps its host unless it has such a `\` too. What an escape
/// sequence drops is no part of the host: `host` stays in
/// `https://a\b@<ESC>]0;t<BEL>host/p`.
///
/// A special scheme needs no `//`, and an `@` past its authority is not masked:
/// `https:host/a@b`. Where that authority is no plain host with at most a
/// numeric port, as in `https:user:pass/a@host/p`, all up to the last `@` and
/// the host after it is. A parser rejects some plain ones too, such as
/// `user.1`, but `https:user.1/a@host/p` is left as it is.
#[must_use]
pub fn mask_userinfo(url: &str) -> String {
    mask_userinfo_by(url, "", shown_delimiter)
}

/// [`mask_userinfo`], but where `url` holds a `://` an authority ends at the
/// first `/`, `?` or `#` of the bytes, also one in an escape sequence: for a
/// caller that masks the userinfo such a sequence hides on its own, and marks
/// it as hidden, as [`mask_urls_in_record`] does. That caller's text goes on
/// with `next`.
#[must_use]
pub fn mask_userinfo_as_given(url: &str, next: &str) -> String {
    mask_userinfo_by(url, next, given_delimiter)
}

/// [`mask_userinfo`] of a `url` before `next`, with `delimiter` finding the
/// end of an authority.
///
/// What is masked does not depend on which hosts are hidden: the text is read
/// on from the `@`, and a host is only left out of the result.
fn mask_userinfo_by(url: &str, next: &str, delimiter: fn(&str) -> usize) -> String {
    let Some(mut sep) = separator(url) else {
        // A parser reads an authority after a special scheme without a `//`.
        if let Some((_, true, rest)) = parsed_authority(url) {
            let userinfo = mask_to_last_at(url, shown_delimiter);
            if let Some((keep, at, hide)) = userinfo
                && let after = &url[at + 1..]
                && (!after.contains('@') || is_host_and_port(after))
            {
                return url[..keep].to_owned() + &marked(hide, after, next);
            }
            let mut lead = url[..url.len() - rest.len()].chars();
            if userinfo.is_none() && lead.all(|c| c.is_ascii_graphic()) && is_host_and_port(rest) {
                return url.to_owned();
            }
        }
        // No scheme separator: fail closed on any `@`.
        return match rest_after_at(url) {
            Some(after) => marked(misreads_authority(url, None), after, next),
            None => url.to_owned(),
        };
    };
    let mut out = String::with_capacity(url.len());
    let mut url = url;
    // Whether the text at the start of `url` is a host to hide, once masked.
    let mut hidden = None;
    let mut push = |hidden: Option<bool>, text: &str, next: &str| match hidden {
        Some(hide) => out.push_str(&marked(hide, text, next)),
        None => out.push_str(text),
    };
    // A loop: a client's URL may hold any number of userinfo in turn.
    while misreads_authority(url, Some(sep))
        && let Some((keep, at, hide)) = mask_to_last_at(url, delimiter)
    {
        push(hidden, &url[..keep], "");
        hidden = Some(hide);
        url = &url[at + 1..];
        match sep.checked_sub(at + 1) {
            Some(at) => sep = at,
            None => match separator(url) {
                Some(at) => sep = at,
                None => {
                    push(hidden, url, next);
                    return out;
                }
            },
        }
    }
    let (scheme, rest) = (&url[..sep], &url[sep + "://".len()..]);
    // A parser found no userinfo past `/` or `\`: only bytes up to the first
    // `/`, `?` or `#` as given can be one, as in a hyperlink right after `://`.
    let end = match scheme_colon(url) {
        Some((colon, scheme))
            if colon == sep && is_special_scheme(&scheme) && misreads_authority(url, Some(sep)) =>
        {
            given_delimiter(rest)
        }
        _ => delimiter(rest),
    };
    match rest[..end].rfind('@') {
        Some(at) => {
            let scheme_end = SchemeEnd::of(&url[..sep]);
            // A parser skips the leading ones, and a `/` ends the text before.
            let userinfo = match scheme_end.start(is_special_scheme) {
                Some(_) => rest[..at].trim_start_matches('\\'),
                None => &rest[..at],
            };
            let hide = userinfo.contains('\\') && scheme_end.start(is_special).is_some();
            let masked = marked(hide, &rest[at + 1..], next);
            push(hidden, &format!("{scheme}://{masked}"), next);
        }
        None => push(hidden, url, next),
    }
    out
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

/// For [`mask_userinfo`] of a URL whose authority a parser reads elsewhere,
/// how much of it to keep before the mark, the index of the `@` and whether to
/// hide the host after it, or `None` where that parser reads no userinfo.
///
/// Only a plain scheme is kept before the mark: one holding any other
/// character, tab and newlines included, is masked with the rest.
fn mask_to_last_at(url: &str, delimiter: fn(&str) -> usize) -> Option<(usize, usize, bool)> {
    let start = url.len() - url.trim_start_matches(|c: char| c <= ' ').len();
    let (colon, special, rest) = parsed_authority(url)?;
    let authority = &rest[..delimiter(rest)];
    let at = authority.rfind('@')?;
    let keep = if colon > start && url[start..colon].chars().all(is_scheme_char) {
        colon
            + if url[colon..].starts_with("://") {
                3
            } else {
                1
            }
    } else {
        0
    };
    // A parser's authority also ends at `\`, but a shell may unquote that: mask
    // up to the `@` for the one, and the host after it for the other.
    let hide = special && authority[..at].contains('\\');
    Some((keep, url.len() - rest.len() + at, hide))
}

/// The `:` of the scheme a parser reads `url` to start with, whether that
/// scheme is special, and the text from its authority on: past any `/` and
/// `\` after a special scheme, only after a `//` for another, tab and
/// newlines removed. `None` where there is none, as for `file`.
fn parsed_authority(url: &str) -> Option<(usize, bool, &str)> {
    let (colon, scheme) = scheme_colon(url)?;
    let rest = &url[colon + 1..];
    if is_special_scheme(&scheme) {
        let rest = skip_shown(rest, &['/', '\\', '\t', '\n']);
        return Some((colon, true, rest));
    }
    if scheme.eq_ignore_ascii_case("file") {
        return None;
    }
    let rest = skip_shown(rest, &['\t', '\n']).strip_prefix('/')?;
    let rest = skip_shown(rest, &['\t', '\n']).strip_prefix('/')?;
    Some((colon, false, rest))
}

/// The mark for a masked userinfo, then `text` from after its `@`, without
/// the host there if `hide` is set. `next` is the text after `text`.
fn marked(hide: bool, text: &str, next: &str) -> String {
    match hide {
        true => format!("***{}", without_host(text, next)),
        false => format!("***@{text}"),
    }
}

/// `text`, from after a userinfo's `@`, without its host and port. A quote,
/// whitespace or what splits a word in a shell ends them, as a command may
/// follow. That is so in an escape sequence too, but for a colour code, as many
/// a host has one.
///
/// Another mask may read the result, so all that one reads of what stands
/// before a URL's userinfo stays: every dropped character, each `://`,
/// whichever of its characters are dropped, and a special scheme before one,
/// also one that ends in `next`, the text after `text`: without its `https`, the
/// `/` in `https:///user:pass@host` would end the authority. To take linear
/// time, `next` is read up to its second `://` only, so with two dropped ones
/// right after it such a name stays: a `:///user:pass@host` may still follow.
/// So it does before a dropped `:///` or `://\`, and with a dropped `://`, an `@`
/// and another `://` after it: a mask up to an `@` can take the start or the end
/// of the escape sequence, and join the name to what is masked by it.
fn without_host(text: &str, next: &str) -> String {
    // Up to where a second `://` ends, whatever stands between its characters.
    let read = "://://".chars().fold(0, |at, c| {
        at + next[at..].find(c).map_or(next.len() - at, |i| i + 1)
    });
    #[cfg(test)]
    steps::add(read);
    let s = &format!("{text}{}", &next[..read]);
    let mut host: Vec<usize> = Vec::new();
    // Each `:` and `\` shown after it, of the host only if more of it follows.
    let mut open = Vec::new();
    // How much of a `://` was just read.
    let mut separator = 0;
    // The scheme before the `:` shown last, and the one before what is dropped,
    // while nothing else is shown past them: a later `//` or `://` may belong
    // to it.
    let (mut before_colon, mut before_dropped) = (None, None);
    // The latter at the last `://`, and at the last one with an `@` after it: the
    // mask up to that may take what ends the sequence.
    let (mut joined, mut masked) = (None, None);
    let mut scheme = SchemeEnd::default();
    let (mut end, mut sequence, mut colour_end) = (text.len(), Sequence::None, 0);
    for (at, c, shown) in shown_chars(s) {
        // A character that breaks off a sequence is shown, and still ends it. One
        // past an `ESC` starts one, where that is read in another sequence.
        let of_sequence = !matches!(sequence, Sequence::None) || s[..at].ends_with('\u{1b}');
        (sequence, _) = sequence.read(c);
        separator = match c {
            ':' if shown || separator != 2 => 1,
            '/' if separator > 0 => separator + 1,
            _ if shown => 0,
            _ => separator,
        };
        if c == '\u{1b}' {
            colour_end = at + colour_code_len(&s[at..]);
        }
        let splits = c.is_whitespace() || "\0\"'`;&|<>()".contains(c);
        if (splits && (shown || at >= colour_end)) || (shown && "/?#@,*".contains(c)) {
            end = at;
        }
        let ends = |any| scheme.start_of(is_special, any).map(|start| (start, at));
        if c == '@' {
            masked = joined;
        } else if matches!(c, '/' | '\\') && s[..at].ends_with("://") {
            // The lead of a userinfo that only the scheme shown before gives it.
            keep(&mut host, before_dropped);
        }
        match c {
            ':' if shown => {
                // Also within a word, which a later mask may read otherwise.
                let any = s[at..].starts_with("://");
                before_colon = ends(any).or(before_dropped);
            }
            // One right after what is dropped belongs to the scheme before that.
            ':' if scheme.readings[0].is_empty() => before_colon = before_colon.or(before_dropped),
            '/' | '\\' | '\t' | '\n' if shown => before_dropped = None,
            _ if shown => (before_colon, before_dropped) = (None, None),
            _ => before_dropped = before_dropped.or_else(|| ends(false)),
        }
        scheme.read(at, c, shown);
        if separator == 3 && c == '/' {
            keep(&mut host, before_colon);
            keep(&mut host, masked);
            open.clear();
            joined = before_dropped;
        } else if shown && at < end {
            if matches!(c, ':' | '\\') {
                open.extend((!of_sequence).then_some(at));
            } else {
                host.append(&mut open);
                host.extend((!of_sequence).then_some(at));
            }
        }
    }
    if read < next.len() {
        keep(&mut host, before_dropped);
        keep(&mut host, masked);
    }
    let (mut out, mut from) = (String::with_capacity(text.len()), 0);
    for at in host {
        out.push_str(&text[from..at]);
        from = at + text[at..].chars().next().map_or(0, char::len_utf8);
    }
    out + &text[from..]
}

/// Takes the indices of the scheme that stands at `scheme` out of the sorted
/// `host`.
fn keep(host: &mut Vec<usize>, scheme: Option<(usize, usize)>) {
    if let Some((start, end)) = scheme {
        let [start, end] = [start, end].map(|to| host.partition_point(|&at| at < to));
        host.drain(start..end);
    }
}

/// Where the `m` of the colour code at the start of `s` is, or 0. One with no
/// number last is none: a shell runs what the `m` starts, as in `<ESC>[;mkfs`.
fn colour_code_len(s: &str) -> usize {
    let is_parameter = |c: char| c.is_ascii_digit() || matches!(c, ';' | ':');
    let end = s.strip_prefix("\u{1b}[").map_or(0, |rest| {
        s.len() - rest.trim_start_matches(is_parameter).len()
    });
    #[cfg(test)]
    steps::add(end);
    let is_colour = s[..end].ends_with(|c: char| c.is_ascii_digit()) && s[end..].starts_with('m');
    if is_colour { end } else { 0 }
}

/// Whether `rest`, the text a parser reads an authority from, starts with a
/// plain host and at most a numeric port.
fn is_host_and_port(rest: &str) -> bool {
    let authority = rest.split(['/', '\\', '?', '#']).next().unwrap_or(rest);
    let (host, port) = authority.split_once(':').unwrap_or((authority, ""));
    let is_plain = |c: char| c.is_alphanumeric() || matches!(c, '-' | '.' | '_');
    let is_port = port.is_empty() || (port.parse::<u16>().is_ok() && !port.starts_with('+'));
    !host.is_empty() && host.chars().all(is_plain) && is_port
}

/// `s` from its first character [`sanitize_external`] keeps that is not in
/// `skipped`.
fn skip_shown<'a>(s: &'a str, skipped: &[char]) -> &'a str {
    kept_chars(s)
        .find(|(_, c)| !skipped.contains(c))
        .map_or("", |(at, _)| &s[at..])
}

/// Where the first `://` of `s` stands.
fn separator(s: &str) -> Option<usize> {
    let at = s.find("://");
    #[cfg(test)]
    steps::add(at.unwrap_or(s.len()));
    at
}

/// Where the first `/`, `?` or `#` of `s` stands, or `s.len()`.
fn given_delimiter(s: &str) -> usize {
    let at = s.find(['/', '?', '#']).unwrap_or(s.len());
    #[cfg(test)]
    steps::add(at);
    at
}

/// Where the first `/`, `?` or `#` of `s` that [`sanitize_external`] keeps
/// stands, or `s.len()`: one in an escape sequence ends no authority.
fn shown_delimiter(s: &str) -> usize {
    kept_chars(s)
        .find(|&(_, c)| matches!(c, '/' | '?' | '#'))
        .map_or(s.len(), |(at, _)| at)
}

/// What follows the `://` of a URL in text, for one kind of scan: the one for
/// its lead or the one for its end.
///
/// This keeps a text of many URLs from being read again for each. A scan that
/// starts past all of its kind before it reads as far as it needs, and `read`
/// tells the next ones how far. One that starts before that is `bounded`: it
/// ends at the next `://`, where the scan for the next URL starts.
struct Ahead<'a> {
    text: &'a str,
    bounded: bool,
    read: Cell<usize>,
}

impl<'a> Ahead<'a> {
    fn new(text: &'a str, bounded: bool) -> Self {
        let read = Cell::new(0);
        Self {
            text,
            bounded,
            read,
        }
    }

    /// The [`shown_chars`] of the text, each counted as read.
    fn chars(&self) -> impl Iterator<Item = (usize, char, bool)> + '_ {
        shown_chars(self.text)
            .inspect(|&(at, c, _)| self.read.set(self.read.get().max(at + c.len_utf8())))
    }

    fn has_separator(&self, at: usize) -> bool {
        self.text[at..].starts_with("://")
    }
}

/// Where the URL authority at the start of `ahead` ends in text, its first
/// `lead` bytes skipped: at whitespace or a NUL, shown or not, as no word goes
/// on past one, at another shown character that [`ends_authority`], at a `"`
/// closing a JSON string or at the scheme of the next URL.
///
/// Such a `"` or a `://` that is dropped only may end it: the first one is
/// returned as a cut, with whether an `@` is shown after it. Without one, the
/// scheme of the next URL may be joined to what is shown before the cut.
fn text_authority_end(ahead: &Ahead, lead: usize) -> (usize, Option<(usize, bool)>) {
    let text = ahead.text;
    let mut dropped_from = lead;
    let mut cut = None;
    // The `"` shown last, and whether a control character follows it, as in
    // coloured JSON. Only invisible ones after it may be of a password.
    let mut quote = None;
    for (at, c, shown) in ahead.chars().skip_while(|&(at, ..)| at < lead) {
        if shown {
            dropped_from = at + c.len_utf8();
            if let Some((quote_at, control)) = quote.take()
                && matches!(c, ',' | ':' | '}' | ']')
                && (control || quote_at + 1 == at)
            {
                return (quote_at, cut);
            }
            if c == '"' {
                quote = Some((at, false));
            }
        } else if let Some((_, control)) = &mut quote {
            *control |= c.is_control();
        }
        if c.is_whitespace() || c == '\0' || (shown && ends_authority(c)) {
            return (at, cut);
        }
        let separator = ahead.has_separator(at);
        let end = if separator && shown {
            scheme_start_of(text, at)
        } else if separator {
            dropped_from
        } else if c == '"' && !shown && text[at + 1..].starts_with([',', ':', '}', ']']) {
            at
        } else {
            if let (true, '@', Some((_, at_shown))) = (shown, c, &mut cut) {
                *at_shown = true;
            }
            continue;
        };
        let end = end.max(lead);
        if shown || (separator && ahead.bounded) {
            return (end, cut);
        }
        cut.get_or_insert((end, false));
    }
    (text.len(), cut)
}

/// How many bytes of `ahead` a URL parser may skip, up to the last `/` or `\`.
/// Past whitespace in a dropped sequence only a shown one counts, which a
/// terminal joins to the `://`, or a dropped one if the first word shown holds
/// an `@`. If `ahead` is bounded, only a shown one counts at all.
fn text_lead(ahead: &Ahead) -> usize {
    let (mut lead, mut blank, mut dropped_slash) = (0, false, false);
    for (at, c, shown) in ahead.chars() {
        let slash = matches!(c, '/' | '\\');
        if shown && !slash {
            let word_has_at = || {
                let (end, _) = text_authority_end(ahead, at);
                ahead.text[at..end].contains('@')
            };
            return if dropped_slash && word_has_at() {
                at
            } else {
                lead
            };
        }
        if c == '\0' || (ahead.bounded && ahead.has_separator(at)) {
            return lead;
        }
        blank |= c.is_whitespace();
        if slash && (shown || !(blank || ahead.bounded)) {
            lead = at + 1;
        }
        dropped_slash |= slash && !shown && blank;
    }
    lead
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
/// userinfo, and the host that [`mask_userinfo`] hides with it, is returned
/// byte for byte, quoting and punctuation included. It filters nothing, so use
/// [`sanitize_text`] for text to show on a terminal.
///
/// Past the `/` and `\` a URL parser may skip after `://`, the authority ends
/// at whitespace or a NUL, whether [`sanitize_external`] drops it or not, at
/// `/ ? #` that it keeps, a `"` closing a JSON string (followed by `, : } ]`,
/// control characters and escape sequences between them aside), or the scheme
/// of the next URL, but for a dropped one of these two with an `@` shown after
/// it (in a URL that is dropped itself, one may still end it).
/// Dropped whitespace right after the `://` does not end it where a `/` or `\`
/// is shown next, or where a dropped one follows it and the word shown next
/// holds an `@`.
/// Shell metacharacters do not end it, because userinfo may hold them, so an
/// `@` later in the same word is read as userinfo and masked fail-closed:
/// `https://host;echo@x` becomes `https://***@x`. A URL among the dropped
/// characters before that authority is masked as well.
#[must_use]
pub fn sanitize_urls_in_text(text: &str) -> String {
    mask_urls_in_text(text, 0)
}

/// [`sanitize_urls_in_text`] of a text whose first `lead_to` bytes were read
/// for the lead of a URL before.
fn mask_urls_in_text(text: &str, mut lead_to: usize) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut end_to = 0;
    // Where in `out` a host to hide starts that `rest` may go on.
    let mut hidden = None;
    let (mut chars, mut scheme) = (shown_chars(text).peekable(), SchemeEnd::default());
    while let Some(sep) = separator(rest) {
        let word_start = scheme_start_of(rest, sep);
        let authority_start = sep + "://".len();
        let authority = &rest[authority_start..];
        let start = text.len() - authority.len();
        let ahead = Ahead::new(authority, start < lead_to);
        let lead = text_lead(&ahead);
        lead_to = lead_to.max(start + ahead.read.get());
        let ahead = Ahead::new(authority, start < end_to);
        let (len, cut) = text_authority_end(&ahead, lead);
        end_to = end_to.max(start + ahead.read.get());
        let mut end = authority_start + len;
        let sep_at = start - "://".len();
        while let Some((at, c, shown)) = chars.next_if(|&(at, ..)| at < sep_at) {
            scheme.read(at, c, shown);
        }
        let mask_to = |end: usize| {
            let (word, next) = (&rest[word_start..end], &rest[end..]);
            // A dropped character may end the word before the scheme, or be of it.
            let mut masked = mask_userinfo_by(word, next, shown_delimiter);
            let mut start = word_start;
            if masked == word && scheme.start(is_special_scheme).is_some() {
                let url = format!("https{}", &rest[sep..end]);
                masked = mask_userinfo_by(&url, next, shown_delimiter);
                masked.drain(.."https".len());
                start = sep;
            }
            (start, masked)
        };
        let (mut scheme_start, mut masked) = mask_to(end);
        if let Some((cut, at_shown)) = cut
            && (!at_shown || masked.ends_with(&authority[cut..len]))
        {
            end = authority_start + cut;
            (scheme_start, masked) = mask_to(end);
        }
        // The next URL may start within the host, its scheme part of that.
        let hides_next = rest[..end].contains('@')
            && masked
                .split_once("***")
                .is_some_and(|(_, after)| !after.starts_with('@') && !after.contains("***"));
        if authority[..lead].contains("://") {
            masked = mask_urls_in_text(&masked, masked.len());
        }
        out.push_str(&rest[..scheme_start]);
        out.push_str(&masked);
        if hides_next {
            hide_host(&mut out, hidden, &rest[end..]);
            hidden = Some(out.rfind("***").map_or(out.len(), |mark| mark + 3));
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    hide_host(&mut out, hidden, "");
    out
}

/// Takes the host that starts at `from`, if any, out of `out`, the text before
/// `next`.
fn hide_host(out: &mut String, from: Option<usize>, next: &str) {
    if let Some(from) = from {
        let text = out.split_off(from);
        out.push_str(&without_host(&text, next));
    }
}

/// Free `text` for display: what [`sanitize_external`] drops is dropped and
/// URL userinfo is masked, in one step.
///
/// With nothing to drop this is [`sanitize_urls_in_text`]. Otherwise a span
/// starts after every `://` outside an open span, whether its three characters
/// are shown or dropped, as long as nothing shown stands between them. It runs
/// to the first character that is shown and ends an authority (whitespace or
/// `/ ? #`), but for a `/` while all it shows after a special scheme's `://` is
/// `/` and `\`; the scheme is the one shown, or its end after a dropped
/// character. Where a span holds an `@`, shown or dropped, `***@` stands for
/// the span up to its last `@`, or `***` for the host after it too where
/// [`mask_userinfo`] hides that. A `***` such a mask left counts as an `@`, and
/// one that starts a span and has no `@` right after it as a `\` too, if
/// whitespace or `/ ? #` that is not shown stands before the last `@`. The host
/// is read as shown, so a command joined to it past a dropped separator goes
/// with it.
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
/// number of words removed, without the `@` where the host after it goes too.
/// Only a `***` that was there before stays as it is: mask plain URLs first
/// where those are to read `***@`.
///
/// Such a mask can take the `://` too, so a span also starts at a `***` outside
/// one, up to the next `://` at most. It is masked, `***` included, only where
/// whitespace or `/ ? #` that is not shown stands before its last `@`.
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
    /// Whether it starts at a `***`, not after a `://`.
    mark: bool,
    last_at: Option<(usize, usize)>,
    /// `last_at` as it was where a JSON string closed.
    json_at: Option<Option<(usize, usize)>>,
    /// Whether the last shown character is a `"`.
    quote: bool,
    /// Whether all shown so far is the `/` and `\` a parser skips.
    lead: bool,
    /// Where the first dropped whitespace or `/ ? #` is.
    dropped_delimiter: Option<usize>,
    /// Whether a parser ends the authority at a `\`, and where the first is.
    special: bool,
    backslash: Option<usize>,
}

impl Span {
    /// Writes `stand_in` once, for all up to the last `@` that counts, and for
    /// the host after it where a parser ends the authority at a `\` before it.
    /// The span ends at index `to` of `text`.
    fn close(self, text: &str, to: usize, out: &mut String, stand_in: &impl Fn(&str) -> String) {
        let (from, start) = self.start;
        let past_delimiter = |at: usize| self.dropped_delimiter.is_some_and(|i| i < at);
        let hidden = |at: usize| !text[..from].ends_with("://") || past_delimiter(at);
        let mut last = self.last_at;
        if let (Some((at, _)), Some(json_at)) = (last, self.json_at)
            && !hidden(at)
        {
            last = json_at;
        }
        if let Some((at, end)) = last.filter(|&(at, _)| !self.mark || past_delimiter(at)) {
            let mut tail = out.split_off(end);
            // A mask that hid the host there took the `\` too. It wrote no `@`,
            // and read up to a `/`, `?`, `#` or whitespace.
            let hid = past_delimiter(at)
                && matches!(text[from..].strip_prefix("***"), Some(rest) if !rest.starts_with('@'));
            if self.special
                && (hid || self.backslash.is_some_and(|i| i < at))
                && let Some(host) = tail.strip_prefix('@')
            {
                // No text past the next mark is read for each one before it.
                let next = match self.mark {
                    true => text[to..].split("***").next().unwrap_or(""),
                    false => &text[to..],
                };
                tail = without_host(host, next);
            }
            out.truncate(start);
            out.push_str(&stand_in(&text[from..at]));
            out.push_str(&tail);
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
    // Whether a special scheme's `:` is shown last but for `/`, `\`, tab and
    // newlines, and the same with `file` as one.
    let (mut scheme, mut special, mut or_file) = (SchemeEnd::default(), false, false);
    for (at, c) in text.char_indices() {
        let shown = kept.next_if(|&(k, _)| k == at).is_some();
        if let Some(open) =
            span.take_if(|open| shown && ends_authority(c) && !(open.lead && c == '/'))
        {
            open.close(text, at, &mut out, &stand_in);
        }
        if let Some(open) = &mut span {
            if c == '@' {
                open.last_at = Some((at, out.len()));
            }
            if !shown && (c.is_whitespace() || "/?#".contains(c)) {
                open.dropped_delimiter.get_or_insert(at);
            }
            if shown {
                open.lead &= matches!(c, '/' | '\\');
                if keep_dropped && open.quote && matches!(c, ',' | ':' | '}' | ']') {
                    open.json_at.get_or_insert(open.last_at);
                }
                open.quote = c == '"';
            }
            if c == '\\' && !open.lead {
                open.backslash.get_or_insert(at);
            }
        }
        // The `@` of a span stays, also where it is dropped.
        if shown || keep_dropped || (c == '@' && span.is_some()) {
            out.push(c);
        }
        // Another mask may have taken the `@` after it, with a hidden host.
        if c == '*' && text[..=at].ends_with("***") {
            match &mut span {
                Some(open) => open.last_at = Some((at + 1, out.len())),
                // It may have taken the `://` too.
                None if keep_dropped => {
                    span = Some(Span {
                        start: (at - 2, out.len() - 3),
                        mark: true,
                        last_at: None,
                        json_at: None,
                        quote: false,
                        lead: false,
                        dropped_delimiter: None,
                        special: true,
                        backslash: None,
                    });
                }
                None => {}
            }
        }
        let starts = slash && c == '/';
        if shown {
            (special, or_file) = match c {
                ':' => (
                    scheme.start(is_special_scheme).is_some(),
                    scheme.start(is_special).is_some(),
                ),
                '/' | '\\' | '\t' | '\n' => (special, or_file),
                _ => (false, false),
            };
        }
        scheme.read(at, c, shown);
        (colon, slash) = (
            c == ':' || (!shown && colon),
            (colon && c == '/') || (!shown && slash),
        );
        if starts && let Some(open) = span.take_if(|open| open.mark) {
            open.close(text, at + 1, &mut out, &stand_in);
        }
        if starts && span.is_none() {
            span = Some(Span {
                start: (at + c.len_utf8(), out.len()),
                mark: false,
                last_at: None,
                json_at: None,
                quote: false,
                lead: special,
                dropped_delimiter: None,
                // Read past dropped characters, or where its `:` is dropped
                // too, from the bytes.
                special: or_file
                    || text[..=at].strip_suffix("://").is_some_and(|s| {
                        is_special(&s[s.trim_end_matches(is_scheme_char).len()..])
                    }),
                backslash: None,
            });
        }
    }
    if let Some(open) = span {
        open.close(text, text.len(), &mut out, &stand_in);
    }
    out
}

/// Where the scheme ending at `sep` (the index of its `://`) starts in `text`,
/// what [`sanitize_external`] drops skipped, or else where its bytes start: an
/// escape sequence cut at `sep`, as a hyperlink's, drops all of it.
fn scheme_start_of(text: &str, sep: usize) -> usize {
    let start = kept_chars(&text[..sep]).fold(sep, |start, (i, c)| match is_scheme_char(c) {
        false => sep,
        true if start == sep => i,
        true => start,
    });
    match start {
        start if start < sep => start,
        _ => text[..sep].trim_end_matches(is_scheme_char).len(),
    }
}

/// The end of the scheme before a `:`, read as given and as shown: a terminal
/// joins the word before a dropped character to it, and a sequence may take its
/// first letter.
#[derive(Default)]
struct SchemeEnd {
    /// The last five characters at most, as no special scheme is longer, each
    /// with its index and whether a scheme may start there: at the start of the
    /// word or after a dropped character.
    readings: [Vec<(usize, char, bool)>; 2],
    /// Read anew from each `ESC`: [`sanitize_external`] keeps what follows one
    /// that ends a control string, which can be a sequence of its own.
    sequence: Sequence,
    after_dropped: bool,
}

impl SchemeEnd {
    /// The end of `text`.
    fn of(text: &str) -> Self {
        let mut end = Self::default();
        shown_chars(text).for_each(|(at, c, shown)| end.read(at, c, shown));
        end
    }

    fn read(&mut self, at: usize, c: char, shown: bool) {
        if c == '\u{1b}' {
            self.sequence = Sequence::None;
        }
        let kept;
        (self.sequence, kept) = self.sequence.read(c);
        let dropped = !(shown && kept);
        for (end, reads) in self.readings.iter_mut().zip([true, shown]) {
            if reads && is_scheme_char(c) {
                let starts = end.is_empty() || self.after_dropped;
                if end.len() == 5 {
                    end.remove(0);
                }
                end.push((at, c, starts));
            } else if reads {
                end.clear();
            }
        }
        self.after_dropped = dropped;
    }

    /// Where the scheme that ends here and for which `special` holds starts.
    fn start(&self, special: fn(&str) -> bool) -> Option<usize> {
        self.start_of(special, false)
    }

    /// [`SchemeEnd::start`], or with `any` also within a word. The one as given
    /// goes first: it starts no earlier than the one as shown.
    fn start_of(&self, special: fn(&str) -> bool, any: bool) -> Option<usize> {
        self.readings.iter().find_map(|end| {
            (0..end.len()).find_map(|i| {
                let scheme = || end[i..].iter().map(|&(_, c, _)| c).collect::<String>();
                ((any || end[i].2) && special(&scheme())).then_some(end[i].0)
            })
        })
    }
}

/// Whether a URL parser (WHATWG, as reqwest's) reads another authority than
/// [`mask_userinfo`]: a special scheme needs no `//` and ends its authority
/// at `\` too, one but `file` skips any `/` and `\` after its `:`, any
/// scheme ends at its first `:`, and tab and newlines are removed first.
/// `sep` is the first `://` of `url`.
fn misreads_authority(url: &str, sep: Option<usize>) -> bool {
    let Some((colon, scheme)) = scheme_colon(url) else {
        return false;
    };
    let special = is_special(&scheme);
    let Some(sep) = sep else {
        return special;
    };
    if sep != colon {
        return true;
    }
    let rest = &url[sep + "://".len()..];
    let authority = &rest[..given_delimiter(rest)];
    let file = scheme.eq_ignore_ascii_case("file");
    let rest_start = skip_shown(rest, &['\t', '\n']);
    special && ((!file && rest_start.starts_with(['/', '\\'])) || authority.contains('\\'))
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

/// The `:` that ends the scheme `url` starts with, as shown: the first one
/// [`sanitize_external`] keeps, with that scheme, tab and newlines removed.
fn scheme_colon(url: &str) -> Option<(usize, String)> {
    let mut scheme = String::new();
    for (at, c) in kept_chars(url).skip_while(|&(_, c)| c <= ' ') {
        match c {
            ':' => return Some((at, scheme)),
            '\t' | '\n' => {}
            c => scheme.push(c),
        }
    }
    None
}

/// Whether a URL parser reads the authority of `scheme` past any `/` and `\`.
fn is_special_scheme(scheme: &str) -> bool {
    is_special(scheme) && !scheme.eq_ignore_ascii_case("file")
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

    /// Checks what each masker of text makes of `url` in a command line:
    /// `want`, and `<words redacted: 1>` for `***` in a record.
    fn assert_text_maskers(url: &str, want: &str) {
        let (text, want) = (format!("curl {url} -o f"), format!("curl {want} -o f"));
        assert_eq!(sanitize_urls_in_text(&text), want, "{text:?}");
        assert_eq!(sanitize_text(&text), want, "{text:?}");
        assert_eq!(sanitize_text(&format!("\u{7}{text}")), want, "{text:?}");
        assert_eq!(
            mask_urls_in_record(&text),
            want.replace("***", "<words redacted: 1>"),
            "{text:?}"
        );
    }

    /// A parser ends a special scheme's authority at a `\` and a shell may
    /// unquote it, so neither the text before the `@` nor the host after it
    /// is shown. A `\` that a parser skips or reads as userinfo hides no host.
    #[test]
    fn maskers_show_no_host_past_a_backslash() {
        for (url, want) in [
            ("https://attacker.example\\x@good.example", "https://***"),
            (
                "https://attacker.example\\x@good.example/p?q",
                "https://***/p?q",
            ),
            ("https:///attacker.example\\x@good.example", "https://***"),
            ("FILE://attacker.example\\x@good.example/p", "FILE://***/p"),
            (
                "URL=wss://attacker.example\\x@good.example",
                "URL=wss://***",
            ),
            ("https://\\/user:password@host/p", "https://***@host/p"),
            ("https://user:password@host\\p", "https://***@host\\p"),
            (
                "ssh://domain\\user@host.example/p",
                "ssh://***@host.example/p",
            ),
        ] {
            assert_eq!(mask_userinfo(url), want, "{url:?}");
            assert_text_maskers(url, want);
        }
        assert_eq!(
            mask_userinfo("https:a\\b@good.example/?r=x://user:password@host"),
            "https:***/?r=x://***@host"
        );
        assert_eq!(
            mask_userinfo("foo:/\t/domain\\user@host/?r=x://y"),
            "foo:***@host/?r=x://y"
        );
        // The target of a hyperlink, all of it dropped.
        for scheme in ["https", "file"] {
            assert_eq!(
                mask_urls_in_record(&format!(
                    "\x1b]8;;{scheme}://attacker.example\\x@good.example\u{7} t"
                )),
                format!("\x1b]8;;{scheme}://<words redacted: 1>\u{7} t")
            );
        }
    }

    /// Only the host goes with the userinfo: a quote or a command after it in
    /// the same word stays in the record.
    #[test]
    fn maskers_keep_what_follows_a_hidden_host() {
        for (url, want) in [
            ("'https://a\\b@good.example:80'", "'https://***'"),
            ("https://a\\b@good.example;reboot", "https://***;reboot"),
            ("https://a\\b@good.example?q", "https://***?q"),
            ("https://a\\b@good.example#f", "https://***#f"),
            ("https://a\\b@good.example,x", "https://***,x"),
            ("https://a\\b@[::1]\u{200b}", "https://***\u{200b}"),
        ] {
            assert_eq!(mask_userinfo(url), want, "{url:?}");
            assert_eq!(sanitize_urls_in_text(url), want, "{url:?}");
            assert_eq!(
                mask_urls_in_record(url),
                want.replace("***", "<words redacted: 1>"),
                "{url:?}"
            );
        }
        assert_eq!(
            mask_userinfo("https:a\\b@good.example;reboot"),
            "https:***;reboot"
        );
        assert_eq!(mask_userinfo("file:a\\b@good.example;reboot"), "***;reboot");
    }

    /// Hiding the host stops at a JSON string's close, also in JSON that is a
    /// string itself.
    #[test]
    fn maskers_keep_a_json_record_past_a_hidden_host() {
        for (text, want) in [
            (
                "{\"u\":\"https://attacker.example\\x@good.example\",\"e\":\"a@b\"}",
                "{\"u\":\"https://***\",\"e\":\"a@b\"}",
            ),
            (
                "{\\\"u\\\":\\\"https://a\\\\b@good.example\\\",\\\"e\\\":1}",
                "{\\\"u\\\":\\\"https://***\\\",\\\"e\\\":1}",
            ),
        ] {
            assert_eq!(sanitize_urls_in_text(text), want, "{text:?}");
            assert_eq!(
                mask_urls_in_record(text),
                want.replace("***", "<words redacted: 1>"),
                "{text:?}"
            );
        }
    }

    /// The host goes whole, whatever a shell or a parser takes in one, and what
    /// a terminal hides in it stays.
    #[test]
    fn maskers_hide_all_of_a_host() {
        for host in [
            "$HOST.example",
            "${HOST}.example",
            "go_o-d%41+x.example:80",
            "good\u{3002}example",
            "\u{939}\u{93f}\u{928}\u{94d}\u{926}\u{940}.example",
            "good\\.example",
            "good.ws",
            "ftp",
        ] {
            assert_text_maskers(&format!("https://a\\b@{host}/p"), "https://***/p");
            assert_eq!(
                mask_userinfo(&format!("https:a\\b@{host}/p")),
                "https:***/p"
            );
        }
        for (url, want) in [
            (
                "https://a\\b@\u{1b}[31mgood.example\u{1b}[0m/p",
                "https://***\u{1b}[31m\u{1b}[0m/p",
            ),
            (
                "https://a\\b@go\u{1b}]8:x://y\u{7}od.example/p",
                "https://***\u{1b}]8:x://y\u{7}/p",
            ),
            // A `://` stays with a special scheme before it, however broken.
            (
                "https://a\\b@go:\u{1b}]//t\u{7}od.example/p",
                "https://***:\u{1b}]//t\u{7}/p",
            ),
            (
                "https://a\\b@https:\u{1b}]//t\u{7}od.example/p",
                "https://***https:\u{1b}]//t\u{7}/p",
            ),
            // The `]` ends the sequence before it.
            (
                "https://a\\b@go\u{1b}]t\u{1b}]od.example/p",
                "https://***\u{1b}]t\u{1b}]/p",
            ),
            // The `é` breaks off the one before it.
            (
                "https://a\\b@go\u{1b}[\u{e9}od.example/p",
                "https://***\u{1b}[\u{e9}/p",
            ),
            // A `$(` may hold a command.
            ("https://a\\b@$(reboot)", "https://***(reboot)"),
        ] {
            assert_eq!(mask_userinfo(url), want, "{url:?}");
            assert_eq!(sanitize_urls_in_text(url), want, "{url:?}");
            assert_eq!(
                mask_urls_in_record(url),
                want.replace("***", "<words redacted: 1>"),
                "{url:?}"
            );
        }
    }

    /// A shell splits inside an escape sequence too, so what may be a command
    /// there or after it stays. A colour code ends no host.
    #[test]
    fn a_hidden_host_ends_where_a_shell_splits_an_escape_sequence() {
        let mut kept: Vec<String> = ";&|<>()`'\" "
            .chars()
            .map(|c| format!("\u{1b}]{c}x\u{7}reboot"))
            .collect();
        kept.extend(
            [
                "\u{1b};reboot",
                "\u{1b}[;\\reboot now",
                "\u{1b}&systemctl${IFS}stop${IFS}sshd",
                // A shell reads `mkfs` here, or a sequence is open before it.
                "\u{1b}[;mkfs.ext4 /dev/vdb",
                "\u{1b}[0;mkfs.ext4 /dev/vdb",
                "\u{1b}]x\u{1b}[;31mreboot",
                "\u{1b}[1;31 mreboot",
                "\u{1b}[1;31Kreboot",
                "\u{1b}]8;;x://y\u{7}od.example/p",
            ]
            .map(str::to_owned),
        );
        for (host, kept) in kept.iter().map(|kept| ("h", kept.as_str())).chain([
            ("\u{1b}[1;31mgood.example", "/p"),
            ("\u{1b}[;4:3;31mgood.example", ";reboot"),
        ]) {
            let url = format!("curl https://a\\b@{host}{kept}");
            let hidden = host.replace("good.example", "").replace('h', "");
            let want = format!("curl https://***{hidden}{kept}");
            assert_eq!(mask_userinfo(&url), want);
            assert_eq!(sanitize_urls_in_text(&url), want);
            assert_eq!(
                mask_urls_in_record(&url),
                want.replace("***", "<words redacted: 1>")
            );
        }
        assert_eq!(
            mask_urls_in_record(
                "curl https:\u{200b}//a\\b@h\u{1b}]; systemctl stop sshd; \u{1b}\\reboot"
            ),
            "curl https:\u{200b}//<words redacted: 1>\u{1b}]; systemctl stop sshd; \u{1b}\\reboot"
        );
    }

    /// The character that ends a span and the one after it stay, also where an
    /// `ESC` before them would take them with it.
    #[test]
    fn a_record_keeps_what_ends_a_span_past_a_hidden_host() {
        for kept in ["\u{200b}\u{1b}?\u{e9}", "\u{1b}?\u{e9}", "\u{1b}?q"] {
            assert_eq!(
                mask_urls_in_record(&format!("https:\u{200b}//a\\b\u{1b}]@h{kept}")),
                format!("https:\u{200b}//<words redacted: 1>{kept}")
            );
        }
    }

    /// A line and an entry of a NUL-separated list end at a character that is
    /// dropped too.
    #[test]
    fn a_hidden_host_ends_at_a_nul_and_a_dropped_line_break() {
        for end in ["\0", "\r", "\u{b}", "\u{85}"] {
            let url = format!("https://a\\b@good.example{end}reboot");
            let want = format!("https://***{end}reboot");
            assert_eq!(mask_userinfo(&url), want);
            assert_eq!(sanitize_urls_in_text(&url), want);
            assert_eq!(
                mask_urls_in_record(&url),
                want.replace("***", "<words redacted: 1>")
            );
        }
    }

    /// Where the hidden host runs into the next URL, that one's `://` and a
    /// special scheme stay, so its password is masked by the same mask or a
    /// later one.
    #[test]
    fn maskers_mask_a_url_glued_to_a_hidden_host() {
        for (url, want) in [
            ("https://a\\b@h://u:PW@x", "https://***://***@x"),
            ("https:///a\\b@h://u:PW@x", "https://***://***@x"),
            (
                "https://a\\b@https:///u:PW@x/p",
                "https://***https://***@x/p",
            ),
        ] {
            assert_eq!(mask_userinfo(url), want, "{url:?}");
            assert_eq!(mask_userinfo_as_given(url, ""), want, "{url:?}");
            assert_eq!(sanitize_urls_in_text(url), want, "{url:?}");
            assert_eq!(
                mask_urls_in_record(url),
                want.replace("***", "<words redacted: 1>"),
                "{url:?}"
            );
        }
        let url = "https://D\\u:pw@mirror:https://u:PW@x/p";
        for mask in [mask_userinfo, sanitize_urls_in_text] {
            assert_eq!(mask(url), "https://***https://***@x/p");
        }
        assert_text_maskers(
            "https://a\\b@good.examplehttps://u:PW@x/p",
            "https://***https://***@x/p",
        );
        for (text, want) in [
            (
                "https://a\\b@good.example\u{7}https:///u:PW@x/p",
                "https://***\u{7}https://***@x/p",
            ),
            (
                "file://a\\b@good.example://c\\d@h://u:PW@x/p",
                "file://***://***@h://***@x/p",
            ),
        ] {
            assert_eq!(sanitize_urls_in_text(text), want, "{text:?}");
        }
        for (url, want) in [
            ("https:a\\b@h://u:PW@x", "https:***://***@x"),
            (
                "https:a\\b@h:/\t/u:PW@x/?r=x://y",
                "https:***:***@x/?r=x://y",
            ),
        ] {
            assert_eq!(mask_userinfo(url), want, "{url:?}");
        }
        // A password only the second mask finds.
        for url in [
            "https:https://\u{1b}]@@\\wsBADu:PW@https://u:PW@",
            "https://a\\b@https:\u{200b}///u:PW@x",
            "https://a\\b@x\u{1b}[https:///u:PW@x",
            "https://a\\b@https\u{1b}]/\u{7}:///u:PW@x",
            "https:a\\b@h\u{1b}]https://\u{1b}]/\u{7}ost;u:PW@x",
            "https://a\\b@h:\u{1b}]//u:PW@x\u{7}ost",
            "https://a\\b@https:\u{1b}]//\u{7}/u:PW@x",
            "https://a\\b@\u{1b}['https:////\0httpsu:PW@x",
            "\u{1b}]https://a\\b@h\u{1b}\u{1b}]\u{200b}?u:PW@x",
            "\u{1b}]https://a\\b@h\u{1b}\u{1b}\\\u{1b}\u{1b}]\u{1b}]/u:PW@x",
        ] {
            for first in [
                |url: &str| mask_userinfo_as_given(url, ""),
                sanitize_urls_in_text,
            ] {
                for second in [sanitize_urls_in_text, sanitize_text, mask_urls_in_record] {
                    let (before, masked) = (second(url), second(&first(url)));
                    assert!(
                        !masked.contains("PW") || before.contains("PW"),
                        "{url:?} {masked:?}"
                    );
                }
            }
        }
    }

    /// A host named like a special scheme goes as any other where no `://`
    /// follows it, whatever is dropped after it or stands before it.
    #[test]
    fn maskers_hide_a_host_named_like_a_scheme() {
        for name in ["http", "https", "ws", "wss", "ftp", "file", "FTP"] {
            for (host, left) in [
                ("", ""),
                ("\u{7}", "\u{7}"),
                (":", ":"),
                (":/p", ":/p"),
                (":x/://y", "/://y"),
                ("/://y", "/://y"),
                ("\u{7}/://y", "\u{7}/://y"),
                ("\u{7}\\://y", "\u{7}\\://y"),
                (" x://y", " x://y"),
                (":/\u{200b}x://y", ":/\u{200b}x://y"),
                // A `://` of another scheme, which nothing joins to the name.
                ("\u{1b}]ws://x", "\u{1b}]ws://x"),
                ("\u{1b}]x://y", "\u{1b}]x://y"),
                ("\u{1b}]8;;https://t\u{7}", "\u{1b}]8;;https://t\u{7}"),
                (
                    "\u{1b}]8;;https://t\u{7} https://ok",
                    "\u{1b}]8;;https://t\u{7} https://ok",
                ),
                (
                    "\u{1b}]8:https://t/p\u{7}.example/p",
                    "\u{1b}]8:https://t/p\u{7}/p",
                ),
                (":x\u{1b}]://", "\u{1b}]://"),
                (":x//y", "//y"),
                (":/:/p", ":/:/p"),
                ("::///p", "::///p"),
                (":\\//x", ":\\//x"),
                (":\\///x", ":\\///x"),
            ] {
                for before in ["", "good\u{200b}", "good\u{1b}]x\u{7}"] {
                    let url = format!("https://a\\b@{before}{name}{host}");
                    let want = format!("https://***{}{left}", before.replace("good", ""));
                    assert_eq!(mask_userinfo(&url), want, "{url:?}");
                    assert_eq!(mask_userinfo_as_given(&url, ""), want, "{url:?}");
                    assert_eq!(sanitize_urls_in_text(&url), want, "{url:?}");
                    assert_eq!(
                        mask_urls_in_record(&url),
                        want.replace("***", "<words redacted: 1>"),
                        "{url:?}"
                    );
                    assert_eq!(
                        sanitize_text(&url),
                        sanitize_external(&want, None),
                        "{url:?}"
                    );
                }
            }
            assert_eq!(mask_userinfo(&format!("https:a\\b@{name}")), "https:***");
        }
        for (host, left) in [
            // Read as given, the second `w` starts the scheme.
            ("w\u{1b}ws://x", "\u{1b}ws://x"),
            // The end of a word is a scheme before a whole `://` only.
            ("evilws:\u{200b}//x", ":\u{200b}//x"),
            ("evilws\u{1b}]://x", "\u{1b}]://x"),
            ("ws\u{1b}]x://y://z", "\u{1b}]x://y://z"),
        ] {
            assert_eq!(
                mask_userinfo(&format!("https://a\\b@{host}")),
                format!("https://***{left}")
            );
        }
    }

    /// Such a name goes before a userinfo that is masked already.
    #[test]
    fn mask_userinfo_hides_a_host_named_like_a_scheme_before_a_mask() {
        for url in [
            "https:a\\b@https:/\t/u:PW@x/?r=x://y",
            "https:a\\b@https:/\u{200b}/u:PW@x/?r=x://y",
        ] {
            assert_eq!(mask_userinfo(url), "https:***:***@x/?r=x://y");
        }
        // The text that follows is past the second mark, not the first.
        assert_eq!(
            mask_userinfo_as_given("ws:a\\@http:/@://", "\u{1b}]://"),
            "ws:***:***@://"
        );
    }

    /// A mask before this one took the `\` with a hidden host, so its `***`
    /// stands for one, but not where another URL's `***` may have been sent.
    #[test]
    fn maskers_hide_a_host_past_a_mask_that_hid_one() {
        for (text, want) in [
            (
                "https://***\u{1b}]//u:PW@good\u{7}/p",
                "https://<words redacted: 1>\u{7}/p",
            ),
            (
                "https://***\u{1b}]0;t u:PW@good\u{7};reboot",
                "https://<words redacted: 2>\u{7};reboot",
            ),
            (
                "https://***@h\u{1b}]//u:PW@good\u{7}/p",
                "https://<words redacted: 1>@good\u{7}/p",
            ),
            (
                "https://***:***@good\u{1b}]0;a b\u{7}/p",
                "https://<words redacted: 1>@good\u{1b}]0;a b\u{7}/p",
            ),
            (
                "https://u:***\u{1b}]0;a b\u{7}@good/p",
                "https://<words redacted: 2>@good/p",
            ),
            (
                "ssh://***\u{1b}]//u:PW@good\u{7}/p",
                "ssh://<words redacted: 1>@good\u{7}/p",
            ),
            ("https://***@good/p", "https://***@good/p"),
        ] {
            assert_eq!(mask_urls_in_record(text), want, "{text:?}");
        }
    }

    /// Such a name stays before a `://`, also a broken one and one past what is
    /// dropped: without it, a second mask ends the authority at the `/` before
    /// the password.
    #[test]
    fn maskers_keep_the_scheme_a_second_mask_needs() {
        let one: fn(&str) -> String = str::to_owned;
        for (first, second, url, want) in [
            (
                sanitize_urls_in_text as fn(&str) -> String,
                sanitize_text as fn(&str) -> String,
                "https://a\\b@https:/\u{200b}//u:PW@x",
                "https://***https://***@x",
            ),
            (
                sanitize_urls_in_text,
                sanitize_text,
                "https://a\\b@https:/\u{1b}]:\u{7}/u:PW@x",
                "https://***https://***@x",
            ),
            (
                sanitize_urls_in_text,
                sanitize_text,
                "x\u{7}https:///a\\b@https:\u{200b}///u:PW@x",
                "xhttps://***https://***@x",
            ),
            // The `://` may start with a dropped `:` past the one shown.
            (
                sanitize_urls_in_text,
                sanitize_text,
                "https://a\\b@https:\u{1b}:///u:PW@x",
                "https://***https://***@x",
            ),
            (
                |url| mask_userinfo_as_given(url, ""),
                mask_urls_in_record,
                "https://a\\b@h\u{200b}wss\u{1b}[:/x:///u:PW@x",
                "https://***\u{200b}wss\u{1b}[:/x://<words redacted: 1>@x",
            ),
            (
                one,
                mask_urls_in_record,
                "https://a\\b@https:\t\u{1b}:///u:PW@x",
                "https://<words redacted: 1>https:\t\u{1b}://<words redacted: 1>@x",
            ),
            (
                one,
                mask_urls_in_record,
                "https://a\\b@https:\n\u{1b}:///u:PW@x",
                "https://<words redacted: 1>https:\n\u{1b}://<words redacted: 1>@x",
            ),
            (
                sanitize_urls_in_text,
                sanitize_text,
                "https://a\\b@https:\\\u{1b}:///u:PW@x",
                "https://***https:\\//***@x",
            ),
            // The name goes on past the end of the host.
            (
                sanitize_urls_in_text,
                sanitize_text,
                "https://a\\b@ws\rs:////u:PW@x",
                "https://***wss://***@x",
            ),
            // What is dropped after the name holds URLs of its own.
            (
                mask_urls_in_record,
                mask_urls_in_record,
                "https://a\\b@https:\u{1b}]8;;https://t\u{7}\\/u:PW@x",
                "https://<words redacted: 1>https:\u{1b}]8;;https://<words redacted: 1>@x",
            ),
            (
                sanitize_urls_in_text,
                sanitize_text,
                "https://a\\b@https\u{1b}]8;;https://t\u{7}:///u:PW@x",
                "https://***https://***@x",
            ),
            (
                sanitize_urls_in_text,
                sanitize_text,
                "https://a\\b@https\u{1b}]x://y://\u{7}:///u:PW@x",
                "https://***https://***@x",
            ),
            // The first mask takes the end of the sequence with a userinfo.
            (
                sanitize_urls_in_text,
                sanitize_urls_in_text,
                "https://a\\b@ftp\0\u{1b}]8;;https://t\u{7}a\\b@:////u:PW@x",
                "https://***ftp\0\u{1b}]8;;https://***://***@x",
            ),
            // The first mask takes the start of the sequence around the name.
            (
                sanitize_urls_in_text,
                sanitize_urls_in_text,
                "https://a\\b@\u{9d}a\\b@ftp\u{1b}] h:///u:PW@x",
                "https://***ftp\u{1b}] h://***@x",
            ),
            (
                sanitize_urls_in_text,
                sanitize_urls_in_text,
                "https://a\\b@\u{9d}a\\b@ftp\u{1b}] h://\\/u:PW@x",
                "https://***ftp\u{1b}] h://***@x",
            ),
            // The `h` is of a sequence only where none is open before the URL.
            (
                sanitize_urls_in_text,
                sanitize_urls_in_text,
                "\u{1b}]8;;https://a\\b@\u{1b}a\\b@\u{1b}[https\u{1b}:///u:PW@x",
                "\u{1b}]8;;https://***\u{1b}[https\u{1b}://***@x",
            ),
            (
                sanitize_urls_in_text,
                mask_urls_in_record,
                "\u{1b}]https://a\\b@https\u{1b}https:a\\b@\u{1b}https\u{1b}\\:///u:PW@x",
                "\u{1b}]https://***\u{1b}https\u{1b}\\://<words redacted: 1>@x",
            ),
            (
                sanitize_urls_in_text,
                sanitize_urls_in_text,
                "\u{1b}]8;;https://a\\b@\u{7}@shttpsftp:///u:PW@x",
                "\u{1b}]8;;https://***ftp://***@x",
            ),
        ] {
            assert_eq!(second(&first(url)), want, "{url:?}");
        }
        for (url, next, want) in [
            // Each way to the end of `url`.
            ("https:a\\b@https", ":///u:PW@x", "https:***https"),
            ("file:a\\b@https", ":///u:PW@x", "***https"),
            ("https://a\\b@https", ":///u:PW@x", "https://***https"),
            (
                "x\u{7}https://a\\b@https",
                ":///u:PW@x",
                "x\u{7}https://***https",
            ),
            (
                "https://a\\b@https\u{1b}]x://y",
                " \u{7}:///u:PW@x",
                "https://***https\u{1b}]x://y",
            ),
            (
                "https://a\\b@https\u{1b}]https://c\\d@z",
                " \u{7}:///u:PW@x",
                "https://***https\u{1b}]https://***",
            ),
            // `next` is read up to its second `://` only.
            (
                "https://a\\b@https\u{1b}]x",
                " y://z:// \u{7};",
                "https://***https\u{1b}]x",
            ),
            (
                "https://a\\b@https\u{1b}]x",
                " y://z \u{7};w://",
                "https://***\u{1b}]x",
            ),
            (
                "https://a\\b@https:\u{1b}]x",
                " y:z:/\u{7}/u:PW@x",
                "https://***https:\u{1b}]x",
            ),
            (
                "https://a\\b@https\u{1b}]x",
                " y://z:/w \u{7};",
                "https://***\u{1b}]x",
            ),
            // What is dropped after the name may hold a scheme of its own.
            (
                "https://a\\b@https\u{1b}]ws;",
                "://y",
                "https://***https\u{1b}]ws;",
            ),
            (
                "https://a\\b@https:\u{1b}]ws\u{7}",
                "\u{1b}://y",
                "https://***https:\u{1b}]ws\u{7}",
            ),
            (
                "https://a\\b@evilhttps\u{1b}]ws\u{7}",
                "://y",
                "https://***https\u{1b}]ws\u{7}",
            ),
            (
                "https://a\\b@https\u{1b}]x://y",
                ";://z",
                "https://***https\u{1b}]x://y",
            ),
            // An `@` stays: another mask reads up to that.
            (
                "https://a\\b@h\u{1b}]x://y/\u{7}z@w",
                "",
                "https://***\u{1b}]x://y/\u{7}@w",
            ),
            // Only the name stays, not what is shown past the `://`.
            (
                "https://a\\b@ftp\u{1b}]x://\u{7}evil",
                "@y://z",
                "https://***ftp\u{1b}]x://\u{7}",
            ),
            (
                "https://a\\b@ftp\u{1b}]x://\u{7}evil",
                "\u{1b}]@\u{7}y://z",
                "https://***ftp\u{1b}]x://\u{7}",
            ),
            (
                "https://a\\b@ftp\u{1b}]x://\u{7}evil",
                "@y://z://;",
                "https://***ftp\u{1b}]x://\u{7}",
            ),
            (
                "https://a\\b@ftp\u{1b}]x://\u{7}evil",
                "@y:1/p/q:2/r/s",
                "https://***ftp\u{1b}]x://\u{7}",
            ),
            (
                "https://a\\b@ftp\u{1b}]x://\u{7}evil",
                "@y",
                "https://***\u{1b}]x://\u{7}",
            ),
            (
                "https://a\\b@ftp\u{1b}]x://\u{7}]ws\u{1b}]y://\u{7}",
                "@z://",
                "https://***\u{1b}]x://\u{7}ws\u{1b}]y://\u{7}",
            ),
            (
                "https://a\\b@ftp\u{1b}]x://\u{7}evil",
                ";y://z",
                "https://***\u{1b}]x://\u{7}",
            ),
        ] {
            assert_eq!(mask_userinfo_as_given(url, next), want, "{url:?} {next:?}");
        }
    }

    /// A host that goes on past a URL in an escape sequence goes whole.
    #[test]
    fn text_hides_a_host_on_both_sides_of_a_hidden_url() {
        for (host, left) in [
            ("go\u{1b}]8:x://y/p\u{7}od/p", "\u{1b}]8:x://y/p\u{7}/p"),
            ("ws\u{1b}]8:x://y/p\u{7}.evil", "\u{1b}]8:x://y/p\u{7}"),
            ("h\\\u{1b}]8:x://y\u{7}ost;x", "\\\u{1b}]8:x://y\u{7};x"),
            ("h:\u{1b}]8:x://y\u{7}80/p", ":\u{1b}]8:x://y\u{7}/p"),
        ] {
            let url = format!("https://a\\b@{host}");
            assert_eq!(sanitize_urls_in_text(&url), format!("https://***{left}"));
        }
        for (text, want) in [
            (
                "https://a\\b@h:evil\u{7}https://c\\d@x",
                "https://***\u{7}https://***",
            ),
            (
                "https://a\\b@go\u{1b}]8:x://u:PW@y/z\u{7}od/p",
                "https://***\u{1b}]8:x://***@y/z\u{7}/p",
            ),
            (
                "https://a\\b@ftp\u{1b}]8:https://PW@y/z\u{7}/p",
                "https://***\u{1b}]8:https://***@y/z\u{7}/p",
            ),
            // A mark of the input hides no host.
            ("https://***good.example://x", "https://***good.example://x"),
            ("https://u:PW@h***good://x", "https://***@h***good://x"),
            ("https://a\\b@h***good://x", "https://******good://x"),
        ] {
            assert_eq!(sanitize_urls_in_text(text), want, "{text:?}");
        }
    }

    /// The mark of a hidden host has no `@`, and still counts as one where an
    /// earlier URL's span runs over it.
    #[test]
    fn mask_spans_read_a_mark_without_an_at_sign() {
        for (text, shown, record) in [
            (
                "ssh://u:PW\u{1b}] https://a\\b@h",
                "ssh://***",
                "ssh://<words redacted: 2>",
            ),
            (
                "ssh://u:PW\u{1b}]https://a\\b@h/p",
                "ssh://***",
                "ssh://<words redacted: 1>/p",
            ),
        ] {
            let masked = sanitize_urls_in_text(text);
            assert_eq!(sanitize_text(&masked), shown, "{text:?}");
            assert_eq!(mask_urls_in_record(&masked), record, "{text:?}");
        }
        for text in ["https://***;reboot", "https:\u{200b}//a**b/p"] {
            assert_eq!(mask_urls_in_record(text), text);
        }
    }

    /// `file` ends its authority at a `\` as well, whatever is dropped in its
    /// scheme or after it.
    #[test]
    fn maskers_show_no_host_past_a_backslash_in_a_broken_scheme() {
        for (text, want) in [
            ("file\u{200b}://a\\b@good.example/p", "file://***/p"),
            ("fi\u{200b}le://a\\b@good.example/p", "file://***/p"),
            ("file:\u{200b}//a\\b@good.example/p", "file://***/p"),
            ("https\u{200b}://a\\b@good.example/p", "https://***/p"),
            ("x\u{7}https://a\\b@good.example/p", "xhttps://***/p"),
            (
                "s\u{200b}sh://a\\b@good.example/p",
                "ssh://***@good.example/p",
            ),
        ] {
            assert_eq!(sanitize_text(text), want, "{text:?}");
            let record = mask_urls_in_record(text);
            assert_eq!(
                sanitize_external(&record, None),
                want.replace("***", "<words redacted: 1>"),
                "{text:?}"
            );
        }
        for (text, want) in [
            ("x\u{7}https://a\\b@good.example/p", "x\u{7}https://***/p"),
            ("x\u{7}file://\\a@good.example/p", "x\u{7}file://***/p"),
            (
                "x\u{7}https://\\a@good.example/p",
                "x\u{7}https://***@good.example/p",
            ),
        ] {
            assert_eq!(sanitize_urls_in_text(text), want, "{text:?}");
            assert_eq!(mask_userinfo_as_given(text, ""), want, "{text:?}");
        }
    }

    /// Without a `//`, a special scheme's authority is the one a parser
    /// reads: its userinfo is masked, and an `@` past it is none.
    #[test]
    fn mask_userinfo_reads_a_special_scheme_without_slashes() {
        for (url, want) in [
            (
                "https:attacker.example/x@good.example",
                "https:attacker.example/x@good.example",
            ),
            (
                "HTTP:/attacker.example?x@good.example",
                "HTTP:/attacker.example?x@good.example",
            ),
            ("https:user:password@host/p", "https:***@host/p"),
            ("https:user:password@host/p@q", "https:***@host/p@q"),
            ("ftp:/token@host#f", "ftp:***@host#f"),
            ("https:user:pa\u{1b}[?mss@host/p", "https:***@host/p"),
            ("https:attacker.example\\x@good.example/p", "https:***/p"),
            (
                "https:attacker.example:80/x@good.example",
                "https:attacker.example:80/x@good.example",
            ),
            // A parser rejects the authority: fail closed.
            ("https:user:PW/x@host/p", "***/p"),
            ("https:user:PW\\y/x@host/p", "***/p"),
            ("https:user:123456/x@host/p", "***/p"),
            ("https:user:+80/x@host/p", "***/p"),
            ("https:us|er/x@host/p", "***/p"),
            ("https:\0PW/x@host/p", "***/p"),
            ("https::PW/x@host/p", "***/p"),
            ("https:user:pw@/PW@host/p", "***/p"),
            ("https:user:pw@ho|st/PW@host/p", "***/p"),
            ("https:evil\\user:PW@[::1]/p@q", "***"),
            ("https:evil:80\\user:PW@$HOST?p@q/r", "***/r"),
            // The authority ends at the `\`: what follows is a path.
            (
                "https:user:password@host\\path/x@y",
                "https:***@host\\path/x@y",
            ),
            ("https:host\\path/x@y", "https:host\\path/x@y"),
            ("https:a-b_c.example#x@y", "https:a-b_c.example#x@y"),
            ("https:høst.example/x@y", "https:høst.example/x@y"),
            ("https:evil:PW:80/x@y", "***"),
            ("foo:/\t/user:password@host/p", "***@host/p"),
            // An `@` before the authority, or no special scheme: fail closed.
            ("https:/\u{1b}]u:p@h\u{7}/a", "***\u{7}/a"),
            ("file:\\\\attacker.example\\x@good.example/p", "***/p"),
            ("foo:user:password@host/p", "***@host/p"),
            ("user:password@host/p", "***@host/p"),
            ("foo:/\t/host/p@q", "***@q"),
        ] {
            assert_eq!(mask_userinfo(url), want, "{url:?}");
        }
        assert_text_maskers(
            "https:attacker.example/x@good.example",
            "https:attacker.example/x@good.example",
        );
    }

    /// A parser skips `/`, `\`, tab and newlines after a special scheme's `:`
    /// and reads the userinfo behind them, so the mask takes all up to the
    /// last `@`.
    #[test]
    fn mask_userinfo_masks_userinfo_a_parser_reads_past_leading_slashes() {
        for (url, want) in [
            ("https:///user:password@host/p", "https://***@host/p"),
            ("https://\\/user:password@host/p", "https://***@host/p"),
            ("HTTP://\t/user:password@host/p", "HTTP://***@host/p"),
            ("HTTP://\n/user:password@host/p", "HTTP://***@host/p"),
            ("w\nss:///user:password@host/p", "***@host/p"),
            (
                "https:user:password@host/p?r=x://y",
                "https:***@host/p?r=x://y",
            ),
            ("https\u{7}:///user:password@host/p", "***@host/p"),
            ("ht\u{200B}tps:///user:password@host/p", "***@host/p"),
            ("https://\u{7}/user:password@host/p", "https://***@host/p"),
            ("\x1b[:mhttps:///user:password@host/p", "***@host/p"),
        ] {
            assert_eq!(mask_userinfo(url), want, "{url:?}");
        }
    }

    /// A parser removes tab and newlines before it reads the `//` that gives
    /// any scheme an authority.
    #[test]
    fn mask_userinfo_masks_a_plain_schemes_authority_split_by_a_tab() {
        for (url, want) in [
            (
                "foo:/\t/user:password@host/?u=x://y",
                "foo:***@host/?u=x://y",
            ),
            (
                "foo:\t//user:password@host/?u=x://y",
                "foo:***@host/?u=x://y",
            ),
            (
                "foo:\n/\n/user:password@host/?u=x://y",
                "foo:***@host/?u=x://y",
            ),
            (
                "foo:/\t//user:password@host/?u=x://y",
                "foo:/\t//user:password@host/?u=x://y",
            ),
        ] {
            assert_eq!(mask_userinfo(url), want, "{url:?}");
        }
    }

    /// The mask stops at the last `@` of the authority a parser reads, not at
    /// the input's last.
    #[test]
    fn mask_userinfo_masks_only_the_authority_a_parser_reads() {
        for (url, want) in [
            ("https:///host/p@x", "https:///host/p@x"),
            ("https:///user:password@host/p@x", "https://***@host/p@x"),
            (
                "https://\\\t/user:password@host?q@x",
                "https://***@host?q@x",
            ),
            (
                "https:user:password@host/p?r=x://y@z",
                "https:***@host/p?r=x://***@z",
            ),
        ] {
            assert_eq!(mask_userinfo(url), want, "{url:?}");
        }
    }

    /// Where the authority a parser reads holds no `@`, a later URL's userinfo
    /// is still masked.
    #[test]
    fn mask_userinfo_masks_a_later_url_past_an_authority_without_userinfo() {
        for (url, want) in [
            (
                "https:/\t/host/?u=x://user:password@y",
                "https:/\t/host/?u=x://***@y",
            ),
            (
                "foo:/\t/host/?u=x://user:password@y",
                "foo:/\t/host/?u=x://***@y",
            ),
        ] {
            assert_eq!(mask_userinfo(url), want, "{url:?}");
        }
    }

    /// The userinfo of a URL nested past the masked one stays masked.
    #[test]
    fn mask_userinfo_masks_a_url_nested_past_the_masked_userinfo() {
        for (url, want) in [
            (
                "https:user:pw@host/p?next=https://a:b@j/q",
                "https:***@host/p?next=https://***@j/q",
            ),
            ("foo:/\t/u:p@h/?x=a://b:c@y", "foo:***@h/?x=a://***@y"),
        ] {
            assert_eq!(mask_userinfo(url), want, "{url:?}");
        }
    }

    /// A client sends the text, so userinfo masked one after another, or escape
    /// sequences each holding a `",` and a `://`, take no stack in proportion
    /// to their count.
    #[test]
    fn maskers_take_a_long_chain_of_userinfo_on_a_small_stack() {
        let n = 4_000;
        std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || {
                let chain = format!("{}y://z", "a:/\u{7}/@".repeat(n));
                let record = format!("curl {chain}");
                assert_eq!(
                    mask_userinfo(&chain),
                    format!("{}y://z", "a:***@".repeat(n))
                );
                assert_eq!(sanitize_url(&chain), "***");
                assert_eq!(sanitize_urls_in_text(&record), record);
                assert_eq!(
                    sanitize_text(&record),
                    format!("curl {}y://z", "a://***@".repeat(n))
                );
                assert_eq!(
                    mask_urls_in_record(&record),
                    format!("curl {}y://z", "a:/\u{7}/<words redacted: 0>@".repeat(n))
                );
                let escapes = format!("h://{}z", "\x1b]\",a://\u{7}".repeat(n));
                assert_eq!(MASKERS.map(|mask| mask(&escapes)), {
                    let e = escapes.as_str();
                    [e, "h://***", e, "h://z", e]
                });
            })
            .unwrap()
            .join()
            .unwrap();
    }

    const MASKERS: [fn(&str) -> String; 5] = [
        mask_userinfo,
        sanitize_url,
        sanitize_urls_in_text,
        sanitize_text,
        mask_urls_in_record,
    ];

    /// No part of a text is read again for each URL in it, whatever it leaves
    /// open: the text comes from a host or a client. The steps are counted, so
    /// a slow machine does not matter.
    #[test]
    fn maskers_read_a_text_a_fixed_number_of_times() {
        let mut shapes: Vec<(&str, String, &str)> = [
            ("", "a:/\u{7}/@", "y://z"),
            ("h://", "\x1b]\",a://\u{7}", "z"),
            ("h://", "x\x1b]a://\u{7}", ""),
            // A shown `://` past the hidden ones, joined to the `h` before them.
            ("a://", "h\u{9d}b://", "h\u{7}x://z"),
            ("a://", "h\u{9d}b://", "h\u{7} @"),
            ("a://", "h\u{9b}://", "h@z"),
            // One scheme in another.
            ("", "a://", ""),
            ("", "https://", "u:p@h"),
            ("a://\u{9d}", "b://", "\u{7}/u:p@h"),
            ("a://\u{9d} ", "b://", "\u{7}/u:p@h"),
            ("", "https://\u{9d}\\", ""),
            ("a://", "https://\u{9d}x?\",", "h\u{7}x://z"),
            // A word shown past a dropped blank and `/`.
            ("", "a://\u{9d} /\u{7}", "x"),
            ("", "a://\u{9d} /\u{7}\u{9d}", "x"),
            ("a://\u{9d}", "b://\u{9d} /", "\u{7}x"),
            // A word joined to the scheme after it, and a `"` to a `:`.
            ("", "word\x1b[0mhttps://", "/u:p@h"),
            ("", "x\x1b[0mhttps:///", ""),
            ("word", "\x1b[0m", "https:///u:p@h"),
            ("https://h\"", "\x1b[0m", ":\"a@b\""),
            ("https://", "h\"\x1b[0m", ":\"a@b\""),
            ("", "\"https://h\"\x1b[0m:", "\"a@b\""),
            // Hidden hosts, glued to the next URL or before an open sequence.
            ("", "https://a\\b@h", "://u:p@h"),
            ("", "a\\b@h://", "u:p@h"),
            ("https:", "a\\b@https:///", "u:p@h"),
            ("", "https://a\\b@h\x1b]/", ""),
            ("", "https:a\\b@h\x1b[/", "x://y"),
            ("https://a\\b@", "h:\u{200b}", "//u:p@h"),
            ("https://a\\b@", "https\u{9d}://\u{7}", "u:p@h"),
            ("ssh://h\u{9d}", "https://***", ""),
            ("https://a\\b@h", "\x1b[1", ";mx"),
        ]
        .map(|(head, repeated, tail)| (head, repeated.to_owned(), tail))
        .into();
        for start in [
            "\u{90}", "\u{98}", "\u{9d}", "\u{9e}", "\u{9f}", "\x1b]", "\x1bP", "\x1bX", "\x1b^",
            "\x1b_",
        ] {
            for repeated in [
                format!("a://x{start} "),
                format!("a://{start} "),
                format!("x{start}a://"),
            ] {
                let text = repeated.repeat(100);
                assert_eq!(sanitize_urls_in_text(&text), text);
                shapes.push(("", repeated, ""));
            }
        }
        // Patterns of these pieces came to 30 steps a byte at most.
        const LIMIT: usize = 40;
        shapes.push(("", "***\r@h ".to_owned(), ""));
        shapes.push(("", "***\r@h\u{9d}/".to_owned(), ""));
        for (head, repeated, tail) in shapes {
            for len in [2_000, 8_000] {
                let text = format!("{head}{}{tail}", repeated.repeat(len / repeated.len()));
                for (i, mask) in MASKERS.iter().enumerate() {
                    let (_, steps) = steps::of(|| mask(&text));
                    assert!(
                        steps <= LIMIT * text.len(),
                        "{steps} steps for {} bytes: {head:?} {repeated:?} {tail:?}, masker {i}",
                        text.len()
                    );
                }
            }
        }
    }

    /// A hyperlink target with a `/` right after its `://` is masked as well.
    #[test]
    fn text_masks_a_hyperlink_target_past_leading_slashes() {
        for (text, want) in [
            ("\x1b]8;;ftp:///u:p@x\u{7}", "\x1b]8;;ftp://***@x\u{7}"),
            (
                "curl https://\x1b]8;;ftp:///u:p@x\u{7}/a",
                "curl https://\x1b]8;;ftp://***@x\u{7}/a",
            ),
            ("foo://\x1b]ftp://\u{7}\r/u:p@h/", "foo://\x1b]ftp://***@h/"),
        ] {
            assert_eq!(sanitize_urls_in_text(text), want, "{text:?}");
        }
    }

    /// A scheme a parser does not read an authority of past a `/` keeps its
    /// bytes.
    #[test]
    fn mask_userinfo_keeps_a_path_a_parser_reads_as_one() {
        for url in [
            "foo:///user:password@host/p",
            "file:///usr/lib/systemd/system/user@.service",
            r#"{"a":"https://h/x","c":"a@b"}"#,
            "foo:x@y/z?u=a://b",
            "file:\t//host\\@/?u=x://y",
        ] {
            assert_eq!(mask_userinfo(url), url, "{url:?}");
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

    /// The `/` and `\` a parser skips after `://` do not end the authority.
    #[test]
    fn text_masks_userinfo_past_leading_slashes() {
        for (input, want) in [
            (
                "curl https:///user:password@host/p -o f",
                "curl https://***@host/p -o f",
            ),
            (
                "zypper ar 'https://\\/user:password@host/p' x",
                "zypper ar 'https://***@host/p' x",
            ),
            (
                "{\"u\":\"https:///user:password@host\",\"x\":1}",
                "{\"u\":\"https://***@host\",\"x\":1}",
            ),
            (
                "cat file:///usr/lib/systemd/system/user@.service",
                "cat file:///usr/lib/systemd/system/user@.service",
            ),
            ("curl https\u{7}:///user:password@host/p", "curl ***@host/p"),
            (
                "curl https://\u{7}/user:password@host/p",
                "curl https://***@host/p",
            ),
        ] {
            assert_eq!(sanitize_urls_in_text(input), want, "{input:?}");
        }
    }

    /// A `://` among the dropped characters before the authority does not
    /// end it.
    #[test]
    fn text_masks_past_a_scheme_inside_dropped_leading_characters() {
        assert_eq!(
            sanitize_urls_in_text("curl https://\x1b]8;;ftp://x\u{7}/u:p@h"),
            "curl https://***@h"
        );
    }

    /// A URL among the dropped characters before the authority is masked as
    /// any other in the text.
    #[test]
    fn text_masks_a_url_inside_dropped_leading_characters() {
        for (text, want) in [
            (
                "curl https://\x1b]8;;ftp://u:p@x\u{7}/a",
                "curl https://\x1b]8;;ftp://***@x\u{7}/a",
            ),
            (
                "curl https://\x1b]8;;a@b/ftp://u:p@x\u{7}/a",
                "curl https://***@b/ftp://***@x\u{7}/a",
            ),
            (
                "curl https://\x1b]8;;ftp://u:p@x\u{7}/v:w@h/a",
                "curl https://***@h/a",
            ),
        ] {
            assert_eq!(sanitize_urls_in_text(text), want, "{text:?}");
        }
    }

    /// A `/` among the dropped characters before a `\` does not hide the
    /// authority that `\` starts.
    #[test]
    fn mask_userinfo_masks_past_a_backslash_behind_dropped_characters() {
        let url = "https://\x1b]8;;ftp://x\u{7}\\u:p@h/p";
        assert_eq!(mask_userinfo(url), "https://***@h/p");
        assert_eq!(
            sanitize_urls_in_text(&format!("curl {url}")),
            "curl https://***@h/p"
        );
    }

    /// A `/`, `?` or `#` inside an escape sequence is not shown, so it does
    /// not end the authority whose userinfo a terminal shows around it.
    #[test]
    fn maskers_read_past_a_delimiter_an_escape_sequence_hides() {
        for (url, want) in [
            (
                "https://user:\u{1b}]8;;/x\u{7}password@host/",
                "https://***@host/",
            ),
            ("https://user:pa\u{1b}[?mss@host/", "https://***@host/"),
            (
                "https://\u{1b}[?25luser:password@host/",
                "https://***@host/",
            ),
            ("https://u:p\u{9d}#\u{9c}w@host/", "https://***@host/"),
            ("https:///user:pa\u{1b}[?mss@host/", "https://***@host/"),
            // The hidden `\` hides the host too.
            ("file://user:pa\u{1b}\\\u{1b}[?mss@host/", "file://***/"),
            (
                "jar:https://user:pa\u{1b}[?mss@host/",
                "jar:https://***@host/",
            ),
            (
                "https://user:pa\u{1b}]8;;a://b\u{7}ss@host/",
                "https://***@host/",
            ),
            (
                "https://user:pa\u{1b}]\",\u{7}ss@host/",
                "https://***@host/",
            ),
            (
                "https://\u{1b}]8;;a://b/c?d\u{7}user:password@host/",
                "https://***@host/",
            ),
            ("https://host\u{1b}[?25l/p@x", "https://host\u{1b}[?25l/p@x"),
        ] {
            assert_eq!(mask_userinfo(url), want, "{url:?}");
            let text = format!("curl {url} -o f");
            assert_eq!(
                sanitize_urls_in_text(&text),
                format!("curl {want} -o f"),
                "{text:?}"
            );
        }
        // A tab ends a URL in text, so this one is masked as a single URL only.
        assert_eq!(
            mask_userinfo("foo:/\t/user:pa\u{1b}[?mss@host/?u=x://y"),
            "foo:***@host/?u=x://y"
        );
    }

    /// A hyperlink in an authority starts a URL of its own, masked as one.
    #[test]
    fn text_masks_a_hyperlink_target_inside_an_authority() {
        for (text, want) in [
            (
                "curl file://x\x1b]8;;https:///u:p@x\u{7}/a",
                "curl file://x\x1b]8;;https://***@x\u{7}/a",
            ),
            (
                "curl https://x\x1b]8;;ftp://u:p@y\u{7}/a",
                "curl https://x\x1b]8;;ftp://***@y\u{7}/a",
            ),
            (
                "curl https://u:p@h\x1b]8;;ftp://v:q@y\u{7}/a",
                "curl https://***@h\x1b]8;;ftp://***@y\u{7}/a",
            ),
            // The outer URL has no authority to mask, so its path hides none.
            (
                "curl foo:///x\x1b]8;;ftp://u:p@y\u{7}z@h/a",
                "curl foo:///x\x1b]8;;ftp://***@h/a",
            ),
            (
                "{\"a\":\"https://h\x1b]x\",\"b\":\"c@d\"}",
                "{\"a\":\"https://h\x1b]x\",\"b\":\"c@d\"}",
            ),
        ] {
            assert_eq!(sanitize_urls_in_text(text), want, "{text:?}");
        }
    }

    /// The bytes as given end the authority, also at a delimiter that a
    /// caller masking hidden userinfo on its own will mark.
    #[test]
    fn mask_userinfo_as_given_ends_at_a_hidden_delimiter() {
        for (url, want) in [
            (
                "https://user:pa\u{1b}[?mss@host/",
                "https://user:pa\u{1b}[?mss@host/",
            ),
            ("https:///user:password@host/p", "https://***@host/p"),
            ("https://u:p\u{1b}[m@host/", "https://***@host/"),
            // Without a `://`, no other mask would find the hidden part.
            ("https:user:pa\u{1b}[?mss@host/", "https:***@host/"),
        ] {
            assert_eq!(mask_userinfo_as_given(url, ""), want, "{url:?}");
        }
    }

    /// A dropped character after `://` does not end the authority, but
    /// whitespace does, shown or not, as a shell splits the word there.
    #[test]
    fn text_ends_a_url_at_whitespace_an_escape_sequence_holds() {
        for (text, want) in [
            ("curl https://\x1b[1m@host/p", "curl https://***@host/p"),
            ("curl foo://\x1b[:m@\th", "curl foo://***@\th"),
            (
                "curl https://x\x1b]0;a b\u{7}@host/p",
                "curl https://x\x1b]0;a b\u{7}@host/p",
            ),
        ] {
            assert_eq!(sanitize_urls_in_text(text), want, "{text:?}");
        }
    }

    /// Whitespace a sequence right after `://` holds ends the URL there too,
    /// so the lines after it stay, unless a `/` is shown after the sequence: a
    /// terminal joins that to the `://`.
    #[test]
    fn text_ends_a_url_at_whitespace_a_leading_sequence_holds() {
        for text in [
            "https://\x1b]x\nline one\n/usr/bin\nroot@h done\n/end\n",
            "https://\x1b]x\nline one\n/usr/bin\nroot@h done\n/end\n\u{7}z",
            "https://\u{9d}x\n/usr/bin\nroot@h done\n/end\n",
        ] {
            assert_eq!(sanitize_urls_in_text(text), text, "{text:?}");
        }
        for (text, want) in [
            ("https://\x1b]0;a b\u{7}/u:p@h/x", "https://***@h/x"),
            ("https://\x1b]0;a: /b\u{7}u:p@h/x", "https://***@h/x"),
            // The last dropped character, which ends the sequence, is a `\`.
            ("https://\x1b]0;a b\x1b\\u:p@h/x", "https://***@h/x"),
            (
                "https://\x1b]x\ny@z\n/b\u{7}h/x",
                "https://\x1b]x\ny@z\n/b\u{7}h/x",
            ),
            // A URL further on in the open string is masked as one.
            (
                "https://\x1b]x ftp://\u{200b}/u:p@h/x",
                "https://\x1b]x ftp://***@h/x",
            ),
            (
                "https://\x1b]x ftp:///u:p@h\ty@z",
                "https://\x1b]x ftp://***@h\ty@z",
            ),
        ] {
            assert_eq!(sanitize_urls_in_text(text), want, "{text:?}");
        }
    }

    /// A special scheme right after a dropped character is read on its own, not
    /// joined to the word before.
    #[test]
    fn text_masks_a_special_scheme_after_a_dropped_character() {
        for (text, want) in [
            (
                "https://x\u{9c}ftp:///u:p@h/",
                "https://x\u{9c}ftp://***@h/",
            ),
            ("curl\0https:///u:p@h/\0-v", "curl\0https://***@h/\0-v"),
            // The letters a sequence ends with are not of the scheme.
            (
                "https://host\x1b[0mhttps:///u:p@h2/p",
                "https://host\x1b[0mhttps://***@h2/p",
            ),
            (
                "word\x1b[0m\x1b(Bftp://\\u:p@h/",
                "word\x1b[0m\x1b(Bftp://***@h/",
            ),
            (
                "\x1b]8;;a://b/c\u{7}\x1b[31mhttps:///u:p@h/p",
                "\x1b]8;;a://b/c\u{7}\x1b[31mhttps://***@h/p",
            ),
            (
                "word\x1b[0mhtt\x1b[1mps:///u:p@h/",
                "word\x1b[0mhtt\x1b[1mps://***@h/",
            ),
            (
                "ht\x1b]8;;a://b/c\u{7}tps:///u:p@h/",
                "ht\x1b]8;;a://b/c\u{7}tps://***@h/",
            ),
            // An `ESC` ends an open string and starts a colour code.
            (
                "https://x\x1b]0;t\x1b[0mhttps:///u:p@h/",
                "https://x\x1b]0;t\x1b[0mhttps://***@h/",
            ),
            (
                "https://x\x1b]0;t\x1b(Bhttps:///u:p@h/",
                "https://x\x1b]0;t\x1b(Bhttps://***@h/",
            ),
            // What may end the authority is hidden in the userinfo.
            (
                "word\x1b[0mhttps:///u:p\x1b]\",\u{7}w@h/",
                "word\x1b[0mhttps://***@h/",
            ),
            (
                "word\x1b[0mhttps:///u:p\x1b]8;;a://b\u{7}w@h/",
                "word\x1b[0mhttps://***@h/",
            ),
            // As given, where a sequence takes the first letter or all of it.
            ("a\x1b[https:///u:p@h/", "a\x1b[https://***@h/"),
            ("http\x1bPws:///u:p@h/", "http\x1bPws://***@h/"),
            // A parser reads these as given: no special scheme, or a path.
            ("wordhttps:///u:p@h/", "wordhttps:///u:p@h/"),
            ("a\x1b[0mxhttps:///u:p@h/", "a\x1b[0mxhttps:///u:p@h/"),
            ("a\x1b[0mfile:///u:p@h/", "a\x1b[0mfile:///u:p@h/"),
        ] {
            assert_eq!(sanitize_urls_in_text(text), want, "{text:?}");
        }
    }

    /// A colour code between a `"` and the `,` or `:` after it does not keep
    /// that `"` from closing a JSON string. An invisible character alone does:
    /// it can be of a password.
    #[test]
    fn text_keeps_coloured_compact_json() {
        for text in [
            "{\"a\":\"https://h2\"\x1b[0m\x1b[1;39m:\x1b[0;32m\"a@b\"\x1b[0m}",
            "[\"https://h2\"\x1b[0m\x1b[1;39m,\x1b[0;32m\"a@b\"\x1b[0m]",
            "{\"a\":\"https://h2\"\x1b[1;39m}\x1b[0m@x",
            "[\"https://h2\"\x1b[1;39m]\x1b[0m@x",
        ] {
            assert_eq!(sanitize_urls_in_text(text), text);
        }
        for (text, want) in [
            (
                "{\"https://u:p@h\"\x1b[0m:\x1b[0;32m\"a@b\"}",
                "{\"https://***@h\"\x1b[0m:\x1b[0;32m\"a@b\"}",
            ),
            ("https://u:p\"\u{200b},w@h/", "https://***@h/"),
            ("https://u:p\"\x1b[0mx,w@h/", "https://***@h/"),
        ] {
            assert_eq!(sanitize_urls_in_text(text), want, "{text:?}");
        }
    }

    /// No argument or environment entry holds a NUL, so what follows one is
    /// not part of the URL.
    #[test]
    fn text_ends_a_url_at_a_nul() {
        for (text, want) in [
            (
                "P=http://proxy:3128\0USER=root\0MAIL=root@x\0",
                "P=http://proxy:3128\0USER=root\0MAIL=root@x\0",
            ),
            (
                "P=http://u:p@proxy:3128\0MAIL=root@x\0",
                "P=http://***@proxy:3128\0MAIL=root@x\0",
            ),
            (
                "P=http://\0/bin\0MAIL=root@x",
                "P=http://\0/bin\0MAIL=root@x",
            ),
            ("P=http://\0/root@x", "P=http://\0/root@x"),
            ("P=http://x\x1b]a\0b\u{7}@h", "P=http://x\x1b]a\0b\u{7}@h"),
        ] {
            assert_eq!(sanitize_urls_in_text(text), want, "{text:?}");
        }
    }

    /// A `#` ends the authority, also one that only the given bytes hold.
    #[test]
    fn mask_userinfo_ends_an_authority_at_a_fragment() {
        let url = "https://h.example#a@b";
        assert_eq!(mask_userinfo(url), url);
        for url in [url, "https:///u:p\u{1b}[?m@h/", "https://u:p\u{1b}[#m@h/"] {
            assert_eq!(mask_userinfo_as_given(url, ""), url, "{url:?}");
        }
    }

    /// Which `/` a sequence right after `://` holds or joins to it starts the
    /// authority.
    #[test]
    fn text_finds_the_authority_past_a_leading_sequence() {
        for (text, want) in [
            // Hidden slashes before any whitespace do.
            ("https://\u{1b}[://@h/", "https://***@h/"),
            // Whitespace ends the URL without a hidden `/` after it.
            (
                "https://\u{1b}]0;/a b\u{7}@h/",
                "https://\u{1b}]0;/a b\u{7}@h/",
            ),
            (
                "https://\u{1b}]0;a b\u{7}@h/",
                "https://\u{1b}]0;a b\u{7}@h/",
            ),
            (
                "https://\u{1b}]0;a b\u{7}/\u{1b}]0;a b\u{7}@h/",
                "https://\u{1b}]0;a b\u{7}/\u{1b}]0;a b\u{7}@h/",
            ),
            // The first word shown ends at its own `/`, or is another scheme.
            (
                "https://\u{1b}]x\ny@z\n/b\u{7}h/x a@b",
                "https://\u{1b}]x\ny@z\n/b\u{7}h/x a@b",
            ),
            (
                "https://\u{1b}] /@\u{7}\u{1b}[m://x",
                "https://\u{1b}] /@\u{7}\u{1b}[m://x",
            ),
            // The second reading, of a hidden URL, skips no hidden slash.
            (
                "https://\u{1b}]/@\u{200b}/://\u{7}/x",
                "https://\u{1b}]/@\u{200b}/://\u{7}/x",
            ),
        ] {
            assert_eq!(sanitize_urls_in_text(text), want, "{text:?}");
        }
    }

    /// The part before a hidden URL ends after the last character shown.
    #[test]
    fn text_cuts_an_authority_before_a_hidden_url() {
        for (text, want) in [
            (
                "https://é\u{1b}]8;;ftp://x\u{7}/",
                "https://é\u{1b}]8;;ftp://x\u{7}/",
            ),
            (
                "https://\u{1b}]0;a @b\u{7}/\u{1b}]8;;ftp://x\u{7}h/p",
                "https://***@b\u{7}/\u{1b}]8;;ftp://x\u{7}h/p",
            ),
            // An `@` in the path is not one of the authority.
            (
                "https://u:p@h\u{1b}]8;;a://b@c\u{7}/x@y",
                "https://***@h\u{1b}]8;;a://***@c\u{7}/x@y",
            ),
        ] {
            assert_eq!(sanitize_urls_in_text(text), want, "{text:?}");
        }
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
            "'https://***/r'",
            "the `\\` hides the host too"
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

    /// A mask before this one can take the `://` with what it masks, so a `***`
    /// starts a span too, masked only where a dropped delimiter stands before its
    /// last `@`.
    #[test]
    fn mask_urls_in_record_reads_on_from_a_mark() {
        for (text, want) in [
            // With the host, as a mark without an `@` hid one.
            ("***\x1b]//u:pw@good\u{7}/p", "<words redacted: 1>\u{7}/p"),
            ("https:***\ru:pw@good/p", "https:<words redacted: 2>/p"),
            (
                "***@\x1b]//u:pw@good\u{7}/p",
                "<words redacted: 1>@good\u{7}/p",
            ),
            ("***@\ra\\b@good/p", "<words redacted: 2>/p"),
            // Up to the next `://`, which starts a span of its own.
            (
                "***\ra@h\x1b]https://\u{7}u:pw@x",
                "<words redacted: 2>\x1b]https://<words redacted: 1>@x",
            ),
            (
                "***@https:\x1b]//\u{7}\\/u:pw@x/p",
                "***@https:\x1b]//<words redacted: 1>@x/p",
            ),
            // The name before a `://` past the host is no host.
            (
                "***\r@https:///u:pw@x",
                "<words redacted: 1>https://<words redacted: 1>@x",
            ),
            ("***note***;a@b", "***note***;a@b"),
            ("***note@h\r;reboot", "***note@h\r;reboot"),
            ("***note***\r;reboot", "***note***\r;reboot"),
            ("***/a\rnote@h", "***/a\rnote@h"),
            ("**\rnote@h", "**\rnote@h"),
        ] {
            assert_eq!(mask_urls_in_record(text), want, "{text:?}");
        }
        // It is free text as well.
        assert_eq!(sanitize_text("***\rnote@h"), "***note@h");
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

    /// A span does not end at the `/` and `\` a parser skips after `://`.
    #[test]
    fn mask_spans_mask_userinfo_past_leading_slashes() {
        for (text, shown, record) in [
            (
                "curl https:///user:password@host/p\u{7}",
                "curl https://***@host/p",
                "curl https://<words redacted: 1>@host/p\u{7}",
            ),
            (
                "curl https://\\/user:password@host/p\u{7}",
                "curl https://***@host/p",
                "curl https://<words redacted: 1>@host/p\u{7}",
            ),
            (
                "curl https\u{7}:///user:password@host/p",
                "curl https://***@host/p",
                "curl https\u{7}://<words redacted: 1>@host/p",
            ),
            (
                "ht\u{200B}tps:///user:password@host/p",
                "https://***@host/p",
                "ht\u{200B}tps://<words redacted: 1>@host/p",
            ),
            (
                "https:\x1b[:m///user:password@host/p",
                "https://***@host/p",
                "https:\x1b[:m//<words redacted: 1>@host/p",
            ),
            (
                "word\x1b[0mftp:///user:password@host/p",
                "wordftp://***@host/p",
                "word\x1b[0mftp://<words redacted: 1>@host/p",
            ),
        ] {
            assert_eq!(sanitize_text(text), shown, "{text:?}");
            assert_eq!(mask_urls_in_record(text), record, "{text:?}");
        }
    }

    /// Only a special scheme's span runs past the `/` after `://`: a parser
    /// reads the rest of another scheme as a path.
    #[test]
    fn mask_spans_keep_a_path_after_a_plain_schemes_slashes() {
        let text = "ls file:///tmp@x/y";
        assert_eq!(mask_urls_in_record(text), text);
        assert_eq!(sanitize_text("ls file:///tmp@x/y\u{7}"), text);
        let text = "ls httpsx:///tmp@x/y";
        assert_eq!(mask_urls_in_record(text), text);
    }

    /// A `:` that is dropped does not end the special scheme shown before it.
    #[test]
    fn mask_spans_keep_a_path_after_a_dropped_colon() {
        let text = "ls https:x\x1b[:m///tmp@x/y";
        assert_eq!(mask_urls_in_record(text), text);
        assert_eq!(sanitize_text(text), "ls https:x///tmp@x/y");
    }

    /// The `/` a parser skips after `://` does not keep a JSON string's close
    /// from ending the span.
    #[test]
    fn mask_spans_cut_at_a_json_close_past_leading_slashes() {
        assert_eq!(
            mask_urls_in_record(r#"{"u":"https:///user:password@host","x":"a@b"}"#),
            r#"{"u":"https://<words redacted: 1>@host","x":"a@b"}"#
        );
        for dropped in ["\u{200b}", "\x1b[31m"] {
            assert_eq!(
                mask_urls_in_record(&format!(
                    r#"{{"u":"https://{dropped}/user:password@host","x":"a@b"}}"#
                )),
                r#"{"u":"https://<words redacted: 1>@host","x":"a@b"}"#,
                "{dropped:?}"
            );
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
