//! Rendering text mtui did not author safe to print on a terminal.

/// Appended where [`sanitize_external`] cut its input, so a bounded row cannot
/// be mistaken for the whole of what the server sent.
pub const TRUNCATION_MARK: &str = "…[truncated]";

/// Characters of an id, name, date, key, section or path a refusal echoes.
pub const QUOTE_LIMIT: usize = 80;

/// Characters of a JSON pointer a refusal echoes.
pub const POINTER_LIMIT: usize = 200;

/// Characters of a schema message or an OBS error summary an error echoes.
pub const MESSAGE_LIMIT: usize = 300;

/// Entries of a list a refusal names before counting the rest.
const LIST_LIMIT: usize = 10;

/// Renders externally-sourced `text` safe to print, optionally cut to `limit`
/// **kept** characters.
///
/// Text mtui did not author (a host command's stdout, a checker's output) could
/// otherwise repaint the screen, forge surrounding lines, or trigger a terminal
/// feature such as an OSC 52 clipboard write. Everything a terminal would *act*
/// on is dropped: `ESC`-introduced sequences (CSI, OSC/DCS/SOS/PM/APC and their
/// terminators, and the two-character forms), the 8-bit C1 introducers (U+009B
/// is CSI and U+009D is OSC, invisible to an `ESC`-only filter), every other
/// control character, and every [invisible format character](is_invisible_format).
///
/// `\n` and `\t` survive; `\r` does not, because alone it lets a line overwrite
/// the prefix already printed before it.
///
/// `limit` counts characters **after** filtering, so a body made of escapes
/// cannot spend the budget; the cut is on a `char` and is marked with
/// [`TRUNCATION_MARK`]. `None` is unbounded.
#[must_use]
pub fn sanitize_external(text: &str, limit: Option<usize>) -> String {
    let limit = limit.unwrap_or(usize::MAX);
    let mut out = String::with_capacity(text.len());
    for (kept, (_, ch)) in kept_chars(text).enumerate() {
        if kept == limit {
            out.push_str(TRUNCATION_MARK);
            break;
        }
        out.push(ch);
    }
    out
}

/// The characters [`sanitize_external`] keeps, each with its byte offset in
/// `text`.
pub(crate) fn kept_chars(text: &str) -> impl Iterator<Item = (usize, char)> + '_ {
    shown_chars(text).filter_map(|(at, ch, shown)| shown.then_some((at, ch)))
}

/// Every character of `text` with its byte offset and whether
/// [`sanitize_external`] keeps it. It never reads ahead, so a caller that stops
/// early pays only for what it took.
pub(crate) fn shown_chars(text: &str) -> impl Iterator<Item = (usize, char, bool)> + '_ {
    let mut within = Sequence::None;
    text.char_indices().map(move |(at, ch)| {
        #[cfg(test)]
        steps::add(1);
        let keep;
        (within, keep) = within.read(ch);
        (at, ch, keep)
    })
}

/// How many characters the scans of a text read, so that a test can bound them.
#[cfg(test)]
pub(crate) mod steps {
    use std::cell::Cell;

    thread_local!(static STEPS: Cell<usize> = const { Cell::new(0) });

    pub(crate) fn add(n: usize) {
        STEPS.set(STEPS.get() + n);
    }

    /// The result of `f` and the steps it took.
    pub(crate) fn of<T>(f: impl FnOnce() -> T) -> (T, usize) {
        let before = STEPS.get();
        let out = f();
        (out, STEPS.get() - before)
    }
}

/// The terminal sequence the next character is part of.
#[derive(Clone, Copy, Default)]
pub(crate) enum Sequence {
    #[default]
    None,
    /// Right after an `ESC`.
    Escape,
    /// `ESC <intermediates> <final>` (`ESC ( B`), up to the final.
    Intermediates,
    /// A CSI's parameter and intermediate bytes, up to its final byte. Without
    /// one the tail stays: it is inert without the introducer.
    Csi,
    /// An OSC/DCS/SOS/PM/APC payload, up to `BEL`, `ST` or end of input. An
    /// unterminated one takes the remainder, exactly as the terminal would:
    /// this is what keeps an OSC 52 clipboard write from reaching it.
    ControlString,
    /// Right after an `ESC` in such a payload, which ends it, as `ESC \` does.
    StringEscape,
}

impl Sequence {
    /// The sequence after `c`, and whether [`sanitize_external`] keeps `c`.
    pub(crate) fn read(self, c: char) -> (Self, bool) {
        let next = match (self, c) {
            (Self::Escape, '[') => Self::Csi,
            (Self::Escape, ']' | 'P' | 'X' | '^' | '_') => Self::ControlString,
            (Self::Escape | Self::Intermediates, '\u{20}'..='\u{2f}') => Self::Intermediates,
            (Self::Escape | Self::Intermediates, _) => Self::None,
            (Self::Csi, '\u{20}'..='\u{3f}') => Self::Csi,
            (Self::Csi, '\u{40}'..='\u{7e}') => Self::None,
            (Self::ControlString, '\u{7}' | '\u{9c}') => Self::None,
            (Self::ControlString, '\u{1b}') => Self::StringEscape,
            (Self::ControlString, _) => Self::ControlString,
            (Self::StringEscape, '\\') => Self::None,
            (_, '\u{1b}') => Self::Escape,
            (_, '\u{9b}') => Self::Csi,
            (_, '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}') => Self::ControlString,
            (_, '\n' | '\t') => return (Self::None, true),
            (_, c) => return (Self::None, !(c.is_control() || is_invisible_format(c))),
        };
        (next, false)
    }
}

/// Whether `c` is a format character that renders nothing yet changes what a
/// reader sees: bidi controls reorder the line, zero-width characters split a
/// word, and tag characters carry text only a program reads.
///
/// The format characters (General_Category=Cf, Unicode 16.0) that draw nothing,
/// so not the prepended concatenation marks, plus the unassigned rest of
/// U+2060–U+206F and of the tag block. Default-ignorables outside Cf
/// (variation selectors, Hangul fillers, CGJ) are out of scope.
#[must_use]
pub fn is_invisible_format(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{61c}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{13430}'..='\u{1343f}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0000}'..='\u{e007f}'
    )
}

/// [`sanitize_external`] for a log record, which must stay one line: a line
/// feed is written as `\n`, U+2028 and U+2029 as `\u{2028}` and `\u{2029}`,
/// so the same escape typed out in `text` reads the same (not reversible, but
/// it cannot start a record). `limit` counts each of them as one character: the
/// cut comes before the escaping.
#[must_use]
pub fn sanitize_log(text: &str, limit: Option<usize>) -> String {
    sanitize_external(text, limit)
        .replace('\n', "\\n")
        .replace('\u{2028}', "\\u{2028}")
        .replace('\u{2029}', "\\u{2029}")
}

/// [`sanitize_external`] for a table cell or status line: `\n`, `\t` and
/// the Unicode line and paragraph separators become a space, so the text can
/// neither start a row nor shift a column.
#[must_use]
pub fn sanitize_line(text: &str) -> String {
    one_line(text, None)
}

/// External text as one printable line, bounded to `limit` characters: a
/// newline, tab, U+2028 or U+2029 in it would forge a second line.
#[must_use]
pub fn one_line(text: &str, limit: Option<usize>) -> String {
    sanitize_external(text, limit).replace(['\n', '\t', '\u{2028}', '\u{2029}'], " ")
}

/// `text` escaped as `{:?}` escapes it, cut to `limit` characters before the
/// escape; [`TRUNCATION_MARK`] follows the closing quote.
#[must_use]
pub fn quoted(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((cut, _)) => format!("{:?}{TRUNCATION_MARK}", &text[..cut]),
        None => format!("{text:?}"),
    }
}

/// The first ten `items`, each through [`one_line`] at `limit`, and how many
/// more there were.
#[must_use]
pub fn one_line_items(items: &[String], limit: usize) -> (Vec<String>, usize) {
    let shown = items
        .iter()
        .take(LIST_LIMIT)
        .map(|item| one_line(item, Some(limit)))
        .collect();
    (shown, items.len().saturating_sub(LIST_LIMIT))
}

/// `items` as one comma-separated line, then how many were `omitted`, if any.
#[must_use]
pub fn join_omitted(items: &[String], omitted: usize) -> String {
    let line = items.join(", ");
    if omitted == 0 {
        line
    } else {
        format!("{line}, and {omitted} more")
    }
}

/// [`one_line_items`] as one comma-separated line.
#[must_use]
pub fn one_line_list(items: &[String], limit: usize) -> String {
    let (shown, omitted) = one_line_items(items, limit);
    join_omitted(&shown, omitted)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Shorthand for the unbounded filter.
    fn clean(text: &str) -> String {
        sanitize_external(text, None)
    }

    #[test]
    fn sanitize_line_keeps_one_line_and_one_column() {
        assert_eq!(
            sanitize_line("a\u{1b}[31m\nb\tc\u{9b}2J\u{202e}\r"),
            "a b c"
        );
    }

    #[test]
    fn sanitize_external_strips_color_and_control_sequences() {
        // A colored string round-trips to its bare text.
        assert_eq!(clean("\u{1b}[31merr\u{1b}[39m"), "err");
        assert_eq!(clean("a\u{1b}[2Ab"), "ab");
        assert_eq!(clean("a\u{1b}[Kb"), "ab");
        assert_eq!(clean("plain"), "plain");
        // `ESC b` is a two-character escape: the terminal would eat the `b` too,
        // so dropping only the `ESC` (what the regex filter did) left text the
        // user would never have seen.
        assert_eq!(clean("a\u{1b}b"), "a");
    }

    /// The sequences a filter keyed on `ESC` alone lets through: the 8-bit C1
    /// introducers, and every stray control character.
    #[test]
    fn sanitize_external_strips_c1_and_stray_controls() {
        assert_eq!(clean("a\u{9b}2Jb"), "ab");
        assert_eq!(clean("a\u{9d}52;c;cGF5bG9hZA==\u{9c}b"), "ab");
        assert_eq!(clean("a\u{1b}]52;c;cGF5bG9hZA==\u{7}b"), "ab");
        // CR/BEL/BS/VT/FF/DEL/NUL: overwrite, ring, or fake a new row.
        assert_eq!(clean("a\r\u{7}\u{8}\u{b}\u{c}\u{7f}\0b"), "ab");
        // Bidi override — reorders the rendered line without any control byte.
        assert_eq!(clean("a\u{202e}b\u{2069}"), "ab");
    }

    /// Every control string introducer with every terminator.
    #[test]
    fn sanitize_external_drops_each_control_string_to_its_end() {
        for start in [
            "\u{90}", "\u{98}", "\u{9d}", "\u{9e}", "\u{9f}", "\u{1b}]", "\u{1b}P", "\u{1b}X",
            "\u{1b}^", "\u{1b}_",
        ] {
            for end in ["\u{7}", "\u{9c}", "\u{1b}\\"] {
                assert_eq!(
                    clean(&format!("a{start}x{end}b")),
                    "ab",
                    "{start:?} {end:?}"
                );
            }
        }
    }

    /// The first and last byte of each range an escape sequence or a CSI may
    /// hold, and where it ends.
    #[test]
    fn sanitize_external_ends_a_sequence_at_its_final_byte() {
        for (text, want) in [
            ("a\u{1b}( /Bc", "ac"),
            ("a\u{1b}/ Bc", "ac"),
            // `0` is a final byte here.
            ("a\u{1b}(0c", "ac"),
            // The second `ESC` is the final byte of the first.
            ("a\u{1b}\u{1b}[mc", "a[mc"),
            ("a\u{1b}[ ?mc", "ac"),
            ("a\u{1b}[@c", "ac"),
            ("a\u{1b}[3~c", "ac"),
        ] {
            assert_eq!(clean(text), want, "{text:?}");
        }
    }

    /// Each range of [`is_invisible_format`] with the code points just outside
    /// it: the ends are dropped, the neighbours kept, so a range can neither
    /// shrink nor widen unnoticed.
    #[test]
    fn invisible_format_ranges_and_their_neighbours() {
        let ranges: &[(u32, u32)] = &[
            (0xad, 0xad),
            (0x61c, 0x61c),
            (0x180e, 0x180e),
            (0x200b, 0x200f),
            (0x202a, 0x202e),
            (0x2060, 0x206f),
            (0xfeff, 0xfeff),
            (0xfff9, 0xfffb),
            (0x13430, 0x1343f),
            (0x1bca0, 0x1bca3),
            (0x1d173, 0x1d17a),
            (0xe0000, 0xe007f),
        ];
        let ch = |cp: u32| char::from_u32(cp).unwrap();
        for &(first, last) in ranges {
            for cp in [first, last] {
                assert!(is_invisible_format(ch(cp)), "U+{cp:04X} must be dropped");
                assert_eq!(clean(&format!("a{}b", ch(cp))), "ab", "U+{cp:04X}");
            }
            for cp in [first - 1, last + 1] {
                assert!(!is_invisible_format(ch(cp)), "U+{cp:04X} must be kept");
            }
        }
        // The variation selector supplement, past the tag block.
        assert!(!is_invisible_format('\u{e0100}'));
    }

    /// The prepended concatenation marks are format characters that draw a
    /// sign, so they are kept.
    #[test]
    fn prepended_concatenation_marks_are_kept() {
        for c in [
            '\u{600}',
            '\u{601}',
            '\u{602}',
            '\u{603}',
            '\u{604}',
            '\u{605}',
            '\u{6dd}',
            '\u{70f}',
            '\u{890}',
            '\u{891}',
            '\u{8e2}',
            '\u{110bd}',
            '\u{110cd}',
        ] {
            assert!(!is_invisible_format(c), "U+{:04X}", u32::from(c));
        }
    }

    /// Dropped characters do not spend the budget either.
    #[test]
    fn invisible_format_characters_do_not_spend_the_budget() {
        assert_eq!(sanitize_external("\u{e0041}\u{e0042}ab", Some(2)), "ab");
    }

    /// The cost of dropping the joiners: an emoji ZWJ sequence falls apart
    /// into its emoji, and a Persian word loses its non-joiner.
    #[test]
    fn joiners_are_dropped_from_emoji_and_persian_text() {
        assert_eq!(
            clean("\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}"),
            "\u{1f468}\u{1f469}\u{1f467}"
        );
        assert_eq!(
            clean("\u{645}\u{6cc}\u{200c}\u{62e}\u{648}\u{627}\u{647}\u{645}"),
            "\u{645}\u{6cc}\u{62e}\u{648}\u{627}\u{647}\u{645}"
        );
    }

    /// Visible text survives: accents, CJK, an emoji with its presentation
    /// selector, and the Arabic number sign, a format character that draws.
    #[test]
    fn sanitize_external_keeps_ordinary_non_ascii_text() {
        for text in [
            "Příliš žluťoučký kůň",
            "漢字かな交じり文",
            "build ok \u{1f389} \u{2764}\u{fe0f}",
            "\u{600}\u{661}\u{662}",
        ] {
            assert_eq!(clean(text), text);
        }
    }

    #[test]
    fn sanitize_external_keeps_ordinary_whitespace() {
        assert_eq!(clean("a\tb  c\nd"), "a\tb  c\nd");
        assert_eq!(
            clean("  leading and trailing  "),
            "  leading and trailing  "
        );
    }

    #[test]
    fn sanitize_external_cuts_on_a_char_boundary_and_marks_it() {
        assert_eq!(clean("abcdef"), "abcdef");
        assert_eq!(
            sanitize_external("abcdef", Some(3)),
            format!("abc{TRUNCATION_MARK}")
        );
        // Exactly at the limit is not truncated.
        assert_eq!(sanitize_external("abc", Some(3)), "abc");
        // Multibyte: a byte-wise cut at 3 would slice mid-`é` and panic.
        assert_eq!(
            sanitize_external("ééééé", Some(3)),
            format!("ééé{TRUNCATION_MARK}")
        );
        // Filtered characters do not spend the budget, so an escape flood
        // cannot squeeze the visible text out of a bounded row.
        assert_eq!(sanitize_external("\u{1b}[31m\u{1b}[31mab", Some(2)), "ab");
    }

    #[test]
    fn sanitize_log_keeps_a_record_on_one_line() {
        assert_eq!(
            sanitize_log("a\u{1b}[31m\tb\nERROR forged", None),
            "a\tb\\nERROR forged"
        );
        // A lone CR is dropped, a CRLF keeps only its escaped LF, and a literal
        // backslash-n passes through as it was.
        assert_eq!(sanitize_log("a\rb\r\nc\\nd", None), "ab\\nc\\nd");
        assert_eq!(
            sanitize_log("abc\ndef", Some(4)),
            format!("abc\\n{TRUNCATION_MARK}")
        );
    }

    #[test]
    fn sanitize_log_escapes_the_unicode_line_separators() {
        assert_eq!(
            sanitize_log("a\nb\u{2028}c\u{2029}d\n\u{2028}\u{2029}", None),
            r"a\nb\u{2028}c\u{2029}d\n\u{2028}\u{2029}"
        );
        // Each counts as one character, and the cut never splits an escape.
        assert_eq!(
            sanitize_log("a\u{2028}\u{2029}bc", Some(3)),
            format!(r"a\u{{2028}}\u{{2029}}{TRUNCATION_MARK}")
        );
    }

    #[test]
    fn sanitize_log_keeps_ordinary_text() {
        for text in [
            "plain, C:\\new \"q\" {x}",
            "a\tb  c",
            "Příliš 漢字 \u{1f389}",
        ] {
            assert_eq!(sanitize_log(text, None), text);
        }
    }

    #[test]
    fn one_line_folds_line_breaks_and_tab_and_bounds() {
        assert_eq!(one_line("a\u{1b}[2J\nb\tc", None), "a b c");
        assert_eq!(one_line("a\u{2028}b\u{2029}c", None), "a b c");
        let long = one_line(&"x".repeat(5000), Some(QUOTE_LIMIT));
        assert_eq!(
            long,
            format!("{}{TRUNCATION_MARK}", "x".repeat(QUOTE_LIMIT))
        );
    }

    #[test]
    fn quoted_cuts_before_the_escape_and_marks_after_the_quote() {
        assert_eq!(quoted("", 3), "\"\"");
        assert_eq!(quoted("", 0), "\"\"");
        assert_eq!(quoted("a", 0), format!("\"\"{TRUNCATION_MARK}"));
        assert_eq!(quoted("ab", 3), "\"ab\"");
        assert_eq!(quoted("abc", 3), "\"abc\"");
        assert_eq!(quoted("abcd", 3), format!("\"abc\"{TRUNCATION_MARK}"));
        // Multibyte at the cut: a byte-wise cut at 3 would slice mid-`é`.
        assert_eq!(quoted("abé", 3), "\"abé\"");
        assert_eq!(quoted("abéd", 3), format!("\"abé\"{TRUNCATION_MARK}"));
        // One character can escape to several; the limit counts the character.
        assert_eq!(
            quoted("a\n\u{202e}d", 3),
            format!("\"a\\n\\u{{202e}}\"{TRUNCATION_MARK}")
        );
    }

    #[test]
    fn one_line_list_cleans_each_item_and_counts_the_rest() {
        let mut items: Vec<String> = (0..12).map(|i| format!("k{i}")).collect();
        items[0] = "a\u{1b}[2J\nb".to_owned();
        assert_eq!(
            one_line_list(&items, QUOTE_LIMIT),
            "a b, k1, k2, k3, k4, k5, k6, k7, k8, k9, and 2 more"
        );
        assert!(!one_line_list(&items[..10], QUOTE_LIMIT).contains("more"));
        assert_eq!(
            one_line_list(&items[1..3], 1),
            format!("k{TRUNCATION_MARK}, k{TRUNCATION_MARK}")
        );
    }
}
