//! Literal secrets in the tester's text, and their masks.

use super::{Field, quote};
use crate::report_document::check::{Finding, FindingCode};

pub(super) const SECRET_KEYS: [&str; 7] = [
    "password", "passwd", "secret", "token", "api_key", "apikey", "api-key",
];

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

/// The first `"` in `value` not escaped by an odd run of backslashes.
fn closing_double_quote(value: &str) -> Option<usize> {
    value.match_indices('"').map(|(at, _)| at).find(|&at| {
        let escapes = value[..at]
            .bytes()
            .rev()
            .take_while(|b| *b == b'\\')
            .count();
        escapes % 2 == 0
    })
}

/// Whether an upper-case variable name is `SECRET` followed only by `ACCESS`
/// and `KEY` parts, as `AWS_SECRET_ACCESS_KEY`; a name ending in the secret
/// word itself is a key the key form already reads, and `TOKEN_FILE` is a path.
fn secret_name(name: &str) -> bool {
    let parts: Vec<&str> = name.split('_').collect();
    parts
        .iter()
        .rposition(|p| *p == "SECRET")
        .is_some_and(|at| {
            parts[at + 1..]
                .iter()
                .all(|p| matches!(*p, "ACCESS" | "KEY"))
        })
}

/// `line` with the first literal secret it holds replaced by `***`, if any:
/// a `<key>: <value>` or `<key>=<value>` for a password-like key, a
/// `--<key> <value>` flag, an upper-case `<NAME>=<value>` for a
/// [`secret_name`], an `Authorization:
/// Bearer|Basic <value>` header, or a URL's password. An unquoted value runs
/// to the next whitespace.
pub(super) fn masked_secret(line: &str) -> Option<String> {
    let lower = line.to_ascii_lowercase();
    let mask = |start: usize, len: usize| format!("{}***{}", &line[..start], &line[start + len..]);
    let value_at = |from: usize| -> (usize, usize) {
        let rest = &line[from..];
        let skip = rest.len() - rest.trim_start_matches([' ', '"', '\'']).len();
        let value = &rest[skip..];
        let len = match rest[..skip].chars().next_back().filter(|c| *c != ' ') {
            Some('"') => closing_double_quote(value),
            Some(quote) => value.find(quote),
            None => value.find(char::is_whitespace),
        }
        .unwrap_or(value.len());
        (from + skip, len)
    };
    let judged = |from: usize| {
        let (start, len) = value_at(from);
        plausible_secret(&line[start..start + len]).then(|| mask(start, len))
    };
    for key in SECRET_KEYS {
        for (at, _) in lower.match_indices(key) {
            let after = at + key.len();
            let rest = &line[after..];
            if lower[..at].ends_with("--") && rest.starts_with(' ') {
                if rest.trim_start().starts_with('-') {
                    continue;
                }
                if let Some(masked) = judged(after) {
                    return Some(masked);
                }
                continue;
            }
            let sep = rest.len() - rest.trim_start_matches(['"', '\'', ' ']).len();
            let Some(next) = line[after + sep..].chars().next() else {
                continue;
            };
            if next != ':' && next != '=' {
                continue;
            }
            if let Some(masked) = judged(after + sep + 1) {
                return Some(masked);
            }
        }
    }
    for (eq, _) in line.match_indices('=') {
        let name_start = line[..eq]
            .char_indices()
            .rev()
            .find(|&(_, c)| !(c.is_ascii_alphanumeric() || c == '_'))
            .map_or(0, |(i, c)| i + c.len_utf8());
        let name = &line[name_start..eq];
        if !name.is_empty()
            && !name.chars().any(|c| c.is_ascii_lowercase())
            && secret_name(name)
            && let Some(masked) = judged(eq + 1)
        {
            return Some(masked);
        }
    }
    if let Some(at) = lower.find("authorization:") {
        let rest = lower[at + "authorization:".len()..].trim_start();
        for scheme in ["bearer ", "basic "] {
            if rest.starts_with(scheme)
                && let Some(masked) = judged(line.len() - rest.len() + scheme.len())
            {
                return Some(masked);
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

/// Whether `line` opens a PEM private key, whose body follows it.
fn opens_private_key(line: &str) -> bool {
    line.find("-----BEGIN ")
        .is_some_and(|at| line[at..].contains("PRIVATE KEY-----"))
}

/// `line` with every literal secret masked, or `None` when it holds none.
/// Terminates: a mask is never itself a plausible secret.
/// A private key's opening line is flagged as it is: the key is on the
/// lines after it.
pub(super) fn masked_secrets(line: &str) -> Option<String> {
    let Some(mut masked) = masked_secret(line) else {
        return opens_private_key(line).then(|| line.to_owned());
    };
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
    fn a_multibyte_character_before_an_equals_sign_is_read_whole() {
        assert_eq!(masked_secrets("\u{FFFD}=x"), None);
        assert_eq!(masked_secrets("ä=x é=y"), None);
        assert_eq!(
            masked_secrets("\u{FFFD}AWS_SECRET_ACCESS_KEY=abcd1234"),
            Some("\u{FFFD}AWS_SECRET_ACCESS_KEY=***".to_owned())
        );
    }

    #[test]
    fn no_multibyte_character_anywhere_breaks_the_masking() {
        let lines = [
            "db password: hunter2x",
            "--token \"ab\\\"cd1234\" next",
            "export AWS_SECRET_ACCESS_KEY=abcd1234",
            "Authorization: Bearer abcd1234",
            "curl https://user:s3cretpw@host/x",
            "-----BEGIN RSA PRIVATE KEY-----",
        ];
        for line in lines {
            for (at, _) in line.char_indices().chain([(line.len(), ' ')]) {
                for wide in ['é', '\u{FFFD}', '日', '🙂'] {
                    let probe = format!("{}{wide}{}", &line[..at], &line[at..]);
                    let _ = masked_secrets(&probe);
                }
            }
        }
    }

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

    /// Mutations caught: ending an unquoted value at punctuation, or judging
    /// only the part before it.
    #[test]
    fn an_unquoted_secret_is_masked_whole_up_to_whitespace() {
        for c in [',', ';', ')', '}', ']', '\'', '"'] {
            for value in [format!("abcd{c}efgh1234"), format!("ab{c}cd1234efg")] {
                let line = format!("$ db --password={value} -e x");
                let messages = messages(&with_regression_line(&line));
                assert_eq!(messages.len(), 1, "{line}: {messages:?}");
                assert!(
                    messages[0].ends_with(": $ db --password=*** -e x"),
                    "{line}: {messages:?}"
                );
            }
        }
    }

    /// Mutations caught: ending a double-quoted value at an escaped quote, or
    /// reading a backslash as an escape inside single quotes.
    #[test]
    fn a_quoted_secret_with_an_escaped_quote_is_masked_whole() {
        for (line, shown) in [
            (
                r#"$ db --password="ab\"cd1234ef" -e x"#,
                r#"$ db --password="***" -e x"#,
            ),
            (
                r#"$ db --password="abcd\"efgh1234" -e x"#,
                r#"$ db --password="***" -e x"#,
            ),
            (
                r#"$ db --password="abcd\\"efgh1234 -e x"#,
                r#"$ db --password="***"efgh1234 -e x"#,
            ),
            (
                r#"$ db --password='abcd\'efgh1234 -e x"#,
                r#"$ db --password='***'efgh1234 -e x"#,
            ),
        ] {
            let messages = messages(&with_regression_line(line));
            assert_eq!(messages.len(), 1, "{line}: {messages:?}");
            assert!(messages[0].ends_with(&format!(": {shown}")), "{messages:?}");
        }
    }

    /// Mutations caught: dropping the CLI flag, env-style or private-key form.
    #[test]
    fn cli_flag_env_style_and_private_key_secrets_are_masked() {
        for (line, shown) in [
            ("$ tool --token abcdef123456 -v", "$ tool --token *** -v"),
            ("$ mysql --password  hunter2x", "$ mysql --password  ***"),
            (
                "export AWS_SECRET_ACCESS_KEY=abcdef123456",
                "export AWS_SECRET_ACCESS_KEY=***",
            ),
            (
                "GITEA_TOKEN=abcdef123456 tea login",
                "GITEA_TOKEN=*** tea login",
            ),
            ("DB_PASSWD=hunter2x,x ./run", "DB_PASSWD=*** ./run"),
            ("SECRET_KEY=abcdef123456 ./run", "SECRET_KEY=*** ./run"),
            ("X-Api-Key: abcdef123456", "X-Api-Key: ***"),
            ("$ tool api-key=abcdef123456", "$ tool api-key=***"),
            (
                "-----BEGIN OPENSSH PRIVATE KEY-----",
                "-----BEGIN OPENSSH PRIVATE KEY-----",
            ),
        ] {
            let messages = messages(&with_regression_line(line));
            assert_eq!(messages.len(), 1, "{line}: {messages:?}");
            assert!(messages[0].ends_with(&format!(": {shown}")), "{messages:?}");
        }
        for line in [
            "$ tool --token-file /root/tok",
            "$ mysql --password",
            "$ mysql --password --skip-ssl",
            "TOKEN_COUNT=5",
            "MY_TOKEN_FILE=/etc/tok/file run",
            "PASSWORD_FILE=/etc/pw run",
            "TOKEN_PATH=/root/tok run",
            "SECRET_DIR=/srv/secrets run",
            "SECRET_NAME=db-admin run",
            "TOKEN_URL=https://idp.example/token run",
            "TOKEN_COUNT=1000 run",
            "TOKEN_TYPE=bearer run",
            "-----BEGIN PUBLIC KEY-----",
            "the_token_type=bearer is not secret",
        ] {
            assert_eq!(codes(&with_regression_line(line)), [], "{line}");
        }
    }

    #[test]
    fn every_secret_on_a_line_is_masked() {
        let v = with_regression_line("user=a1 password=hunter2x token=tok3n123");
        let message = &messages(&v)[0];
        assert!(
            message.ends_with(": user=a1 password=*** token=***"),
            "{message}"
        );
        let v = with_regression_line("password=ab,cd1234 token=tok;en123");
        let message = &messages(&v)[0];
        assert!(message.ends_with(": password=*** token=***"), "{message}");
        let v = with_regression_line("Authorization: Bearer abcdef123 password: hunter2x");
        assert!(
            messages(&v)[0].ends_with(": Authorization: Bearer *** password: ***"),
            "{:?}",
            messages(&v)
        );
    }
}
