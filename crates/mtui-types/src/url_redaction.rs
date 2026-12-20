//! Masking of URL userinfo for logs and diagnostics.
//!
//! Repository and datasource URLs may legitimately embed credentials
//! (`scheme://user:pass@host/…`). The real URL is still what gets executed or
//! requested; only the copy that reaches a log line, error message, prompt or
//! stored command log goes through these helpers.
//!
//! [`sanitize_url`] also drops control and invisible format characters, for
//! text that is shown. [`mask_userinfo`] and [`sanitize_urls_in_text`] mask
//! userinfo only, for a record of what ran and for text that is stored and
//! parsed.
//!
//! This is not secret detection: only the userinfo of a `scheme://` authority
//! (and, for [`sanitize_url`], a bare `…@…` string) is masked. A password
//! printed without a URL, or carried in a path or query, is not recognised.

use crate::sanitize::sanitize_external;

/// Return `url` with any userinfo (`user[:password]@`) replaced by `***`, for
/// safe logging/diagnostics.
///
/// Configured datasource URLs may legitimately embed credentials
/// (`scheme://user:pass@host/…`); those must never reach the log stream. With
/// nothing to drop, only the authority's userinfo is touched, so scheme, host,
/// port, path and query keep a log line useful. On any unexpected shape it fails
/// closed, stripping an entire `…@` authority prefix rather than risk echoing a
/// credential.
///
/// The URL can come from a document or a server, so the result holds no control
/// or invisible format character, `\n` and `\t` included: it stays one line.
///
/// Where something is dropped and the input holds an `@`, nothing that stands
/// before the last `@` is returned but a plain scheme at the very start, and
/// what follows it is filtered on its own.
#[must_use]
pub fn sanitize_url(url: &str) -> String {
    let shown = |text: &str| sanitize_external(text, None).replace(['\n', '\t'], "");
    let out = shown(url);
    if out == url {
        return mask_userinfo(url);
    }
    let Some((_, after)) = url.rsplit_once('@') else {
        return out;
    };
    let scheme = url
        .find("://")
        .filter(|&sep| url[..sep].chars().all(is_scheme_char))
        .map_or(0, |sep| sep + "://".len());
    format!("{}***@{}", &url[..scheme], shown(after))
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
/// userinfo, quoting and punctuation included, is returned byte for byte.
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

/// Where the scheme ending at `sep` (the index of its `://`) starts in `text`.
fn scheme_start_of(text: &str, sep: usize) -> usize {
    text[..sep]
        .char_indices()
        .rev()
        .take_while(|&(_, c)| is_scheme_char(c))
        .last()
        .map_or(sep, |(i, _)| i)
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

    /// A `/`, `?` or `#` inside a dropped sequence does not hide the userinfo.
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
                "https://***@host.example/p?q#f",
                "{hidden:?}"
            );
        }
    }

    /// Once something is dropped, nothing before the last `@` is returned.
    #[test]
    fn sanitize_url_returns_nothing_before_the_last_at_sign_once_it_drops() {
        // An `@` and a `/` inside a dropped sequence, in front of the userinfo.
        assert_eq!(
            sanitize_url("https://\u{1b}]@/\u{7}alice:s3cret@host.example/p"),
            "https://***@host.example/p"
        );
        // The `@` that ends the userinfo is itself dropped.
        assert_eq!(
            sanitize_url("https://alice:s3cret\u{1b}]/@\u{7}host.example/p"),
            "https://***@host.example/p"
        );
        // Text of several bytes a character on both sides.
        assert_eq!(
            sanitize_url("https://ålice:påss\u{7}@høst.example/ü"),
            "https://***@høst.example/ü"
        );
        // The price: an `@` in the path counts as well.
        assert_eq!(
            sanitize_url("https://host.example/users/me@example.com\n"),
            "https://***@example.com"
        );
    }

    /// The scheme is kept then only if it is plain and starts the input.
    #[test]
    fn sanitize_url_keeps_only_a_plain_leading_scheme_once_it_drops() {
        for url in [
            "https:\u{1b}]://x/\u{7}//alice:s3cret@host.example/p",
            "alice:s3cret\u{7}://x@host.example/p",
            "a:b://x@host.example/p\n",
        ] {
            assert_eq!(sanitize_url(url), "***@host.example/p", "{url:?}");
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
        for base in ["https://UUU:WWW@host.example/p", "UUU:WWW@host.example/p"] {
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

    /// With nothing to drop the result is the mask alone.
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

    #[test]
    fn sanitize_urls_in_text_keeps_every_byte_but_the_userinfo() {
        assert_eq!(
            sanitize_urls_in_text("zypper ar https://u:p@h\u{202e}.example/a\u{1b}[31m x"),
            "zypper ar https://***@h\u{202e}.example/a\u{1b}[31m x"
        );
    }
}
