//! Literal secrets in the tester's text, and their masks.

use super::{Field, quote};
use crate::report_document::check::{Finding, FindingCode};

pub(super) const SECRET_KEYS: [&str; 6] =
    ["password", "passwd", "secret", "token", "api_key", "apikey"];

/// A value that reads as a real secret rather than a placeholder.
pub(super) fn plausible_secret(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    value.chars().count() >= 4
        && !value.starts_with(['<', '$', '*', '{', '%', '['])
        && !value.chars().all(|c| c == 'x' || c == 'X' || c == '*')
        && ![
            "none", "null", "redacted", "masked", "<set>", "true", "false",
        ]
        .contains(&lower.as_str())
}

/// `line` with the first literal secret it holds replaced by `***`, if any:
/// a `<key>: <value>` or `<key>=<value>` for a password-like key, an
/// `Authorization: Bearer|Basic <value>` header, or a URL's password.
pub(super) fn masked_secret(line: &str) -> Option<String> {
    let lower = line.to_ascii_lowercase();
    let mask = |start: usize, len: usize| format!("{}***{}", &line[..start], &line[start + len..]);
    let value_at = |from: usize| -> (usize, usize) {
        let rest = &line[from..];
        let skip = rest.len() - rest.trim_start_matches([' ', '"', '\'']).len();
        let value = &rest[skip..];
        let len = match rest[..skip].chars().next_back().filter(|c| *c != ' ') {
            Some(quote) => value.find(quote),
            None => value.find(|c: char| c.is_whitespace() || "\"',;)}]".contains(c)),
        }
        .unwrap_or(value.len());
        (from + skip, len)
    };
    for key in SECRET_KEYS {
        for (at, _) in lower.match_indices(key) {
            let after = at + key.len();
            let rest = &line[after..];
            let sep = rest.len() - rest.trim_start_matches(['"', '\'', ' ']).len();
            let Some(next) = line[after + sep..].chars().next() else {
                continue;
            };
            if next != ':' && next != '=' {
                continue;
            }
            let (start, len) = value_at(after + sep + 1);
            if plausible_secret(&line[start..start + len]) {
                return Some(mask(start, len));
            }
        }
    }
    if let Some(at) = lower.find("authorization:") {
        let rest = lower[at + "authorization:".len()..].trim_start();
        for scheme in ["bearer ", "basic "] {
            if rest.starts_with(scheme) {
                let from = line.len() - rest.len() + scheme.len();
                let (start, len) = value_at(from);
                if plausible_secret(&line[start..start + len]) {
                    return Some(mask(start, len));
                }
            }
        }
    }
    for (at, _) in line.match_indices("://") {
        let authority = &line[at + 3..];
        let end = authority
            .find(|c: char| c == '/' || c.is_whitespace())
            .unwrap_or(authority.len());
        let Some((userinfo, _)) = authority[..end].rsplit_once('@') else {
            continue;
        };
        if let Some((_, password)) = userinfo.split_once(':')
            && plausible_secret(password)
        {
            let start = at + 3 + userinfo.len() - password.len();
            return Some(mask(start, password.len()));
        }
    }
    None
}

/// `line` with every literal secret masked, or `None` when it holds none.
/// Terminates: a mask is never itself a plausible secret.
pub(super) fn masked_secrets(line: &str) -> Option<String> {
    let mut masked = masked_secret(line)?;
    while let Some(more) = masked_secret(&masked) {
        masked = more;
    }
    Some(masked)
}

/// `secret-in-text`: one finding per field, every value masked.
pub(super) fn secret_rules(fields: &[Field], out: &mut Vec<Finding>) {
    for field in fields {
        let found: Vec<String> = field.text.lines().filter_map(masked_secrets).collect();
        if let Some(first) = found.first() {
            out.push(Finding::new(
                FindingCode::SecretInText,
                field.pointer.clone(),
                format!(
                    "{} line(s) hold a literal password, token or key; remove it and rotate \
                     it: {}",
                    found.len(),
                    quote(first)
                ),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report_document::lint::testkit::*;

    #[test]
    fn a_literal_secret_is_a_warning_with_the_value_masked() {
        for (line, shown) in [
            ("db password: hunter2x", "db password: ***"),
            ("export API_KEY=abcd1234", "export API_KEY=***"),
            (
                "curl https://user:s3cretpw@host/x",
                "curl https://user:***@host/x",
            ),
            (
                "Authorization: Bearer abcdef123",
                "Authorization: Bearer ***",
            ),
        ] {
            let v = with_regression_line(line);
            assert_eq!(
                codes(&v),
                [(FindingCode::SecretInText, REGRESSION.to_owned())],
                "{line}"
            );
            let message = &messages(&v)[0];
            assert!(message.ends_with(&format!(": {shown}")), "{message}");
        }
        for line in [
            "password: <set>",
            "token: none",
            "https://user:***@host/x",
            "tokens: 5",
            "the password is rotated",
            "password: abc",
            "password: <your password>",
        ] {
            assert_eq!(codes(&with_regression_line(line)), [], "{line}");
        }
    }

    /// Mutation caught: ending the mask at the first space of a quoted value.
    #[test]
    fn a_quoted_secret_is_masked_to_its_closing_quote() {
        for (line, shown) in [
            (
                r#"password = "correct horse battery""#,
                r#"password = "***""#,
            ),
            ("token: 'a b c d' and more", "token: '***' and more"),
            (
                r#"$ mysql --user=root --password="correct horse battery" -e 'select 1'"#,
                r#"$ mysql --user=root --password="***" -e 'select 1'"#,
            ),
            (
                "$ mysql --password=hunter2x -e 'select 1'",
                "$ mysql --password=*** -e 'select 1'",
            ),
        ] {
            let messages = messages(&with_regression_line(line));
            assert!(messages[0].ends_with(&format!(": {shown}")), "{messages:?}");
        }
    }

    /// Mutation caught: masking in the secret rule only.
    #[test]
    fn no_finding_quotes_a_secret() {
        let mut v = with_regression_line(
            "Same as on x86_64, password: hunter2x\n\nopenQA passed, token=hunter2x\n\n```\n$ \
             curl --password=hunter2x\n```",
        );
        v["issues"]["bsc#1234567"]["reproducer"] = json!(false);
        v["issues"]["bsc#1234567"]["l3"]["reproducer"] = json!("mysql -p password=hunter2x");
        let doc: ReportDocument = v.to_string().parse().unwrap();
        let found = lint(&doc, &LintPolicy::default());
        let quoting: Vec<FindingCode> = found
            .iter()
            .filter(|f| f.message.contains("***"))
            .map(|f| f.code)
            .collect();
        for code in [
            FindingCode::BorrowedEvidence,
            FindingCode::OpenqaClaimWithoutJob,
            FindingCode::UnreferencedEvidence,
            FindingCode::ReproducerUnclaimed,
            FindingCode::SecretInText,
        ] {
            assert!(quoting.contains(&code), "{code}: {found:?}");
        }
        assert!(
            found.iter().all(|f| !f.message.contains("hunter2x")),
            "{found:?}"
        );
    }

    #[test]
    fn every_secret_on_a_line_is_masked() {
        let v = with_regression_line("user=a1 password=hunter2x token=tok3n123");
        let message = &messages(&v)[0];
        assert!(
            message.ends_with(": user=a1 password=*** token=***"),
            "{message}"
        );
        let v = with_regression_line("Authorization: Bearer abcdef123 password: hunter2x");
        assert!(
            messages(&v)[0].ends_with(": Authorization: Bearer *** password: ***"),
            "{:?}",
            messages(&v)
        );
    }
}
