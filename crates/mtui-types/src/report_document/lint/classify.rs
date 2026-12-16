//! The classes of quoted commands the host rules need.

/// What a quoted command does to the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Class {
    Rollback,
    Update,
    Cleanup,
    Health,
}

/// The simple commands of `line`: split on unquoted `;`, `&`, `&&`, `||`,
/// `|` and `|&`, each as words, with redirections, `sudo`, `env` and leading
/// assignments dropped, and the script of `sh -c`/`bash -c` read as commands
/// of its own.
pub(super) fn simple_commands(line: &str) -> Vec<Vec<String>> {
    parse_commands(line).into_iter().map(|c| c.words).collect()
}

/// One simple command of a line.
pub(super) struct Simple {
    pub(super) words: Vec<String>,
    /// Whether its stdout is piped to the next command.
    pub(super) piped: bool,
    /// Its redirections, each operator (such as `>`, `2>&` or `<<`) with
    /// its target unquoted.
    pub(super) redirections: Vec<(String, String)>,
    /// Whether a `sudo` or `env` before it was dropped.
    pub(super) prefixed: bool,
    /// How many `sh -c` scripts begin with it.
    pub(super) opens: usize,
    /// How many `sh -c` scripts end with it.
    pub(super) closes: usize,
}

impl Simple {
    /// Whether it sends its stdout elsewhere, as `>`, `1>>`, `&>`, `>|` or
    /// `>&2` do.
    pub(super) fn redirects_stdout(&self) -> bool {
        self.redirections.iter().any(|(op, _)| sends_stdout(op))
    }
}

/// Whether the redirection operator `op` sends stdout elsewhere.
pub(super) fn sends_stdout(op: &str) -> bool {
    let at = op.find(['>', '<']).unwrap_or(0);
    op[at..].starts_with('>') && matches!(&op[..at], "" | "1" | "&")
}

/// [`simple_commands`] with what each pipes and redirects.
pub(super) fn parse_commands(line: &str) -> Vec<Simple> {
    unquoted_parts(line)
        .into_iter()
        .flat_map(|(part, piped)| {
            let (words, redirections) = words_and_redirections(part);
            let mut prefixed = false;
            let words: Vec<String> = words
                .into_iter()
                .skip_while(|w| {
                    let wrapper = w == "sudo" || w == "env";
                    prefixed |= wrapper;
                    wrapper || is_assignment(w)
                })
                .collect();
            match shell_script(&words) {
                Some(script) => {
                    let mut inner = parse_commands(script);
                    if let Some(first) = inner.first_mut() {
                        first.opens += 1;
                    }
                    if let Some(last) = inner.last_mut() {
                        last.piped = piped;
                        last.closes += 1;
                    }
                    inner
                }
                None => vec![Simple {
                    words,
                    piped,
                    redirections,
                    prefixed,
                    opens: 0,
                    closes: 0,
                }],
            }
        })
        .filter(|c| !c.words.is_empty())
        .collect()
}

/// The unquoted words of `part` and its redirections, such as `2>&1`,
/// `&>/dev/null`, `> log`, `hi>file` or `<<EOF`; a redirection is told apart
/// before unquoting, so a quoted `>` stays a word.
fn words_and_redirections(part: &str) -> (Vec<String>, Vec<(String, String)>) {
    let unquote = |raw: &str| shlex::split(raw).map_or_else(|| raw.to_owned(), |w| w.concat());
    let (mut words, mut redirections) = (Vec::new(), Vec::new());
    let mut raw = raw_words(part).into_iter();
    while let Some(word) = raw.next() {
        // Each glued operator in turn: the text after one is its target, up
        // to the next (`>/tmp/x<<EOF`, `2>&1>/dev/null`).
        let (mut rest, mut pending) = (word, None::<String>);
        loop {
            let at = redirection_at(rest);
            let (piece, after) = rest.split_at(at.unwrap_or(rest.len()));
            let fd = match pending.take() {
                Some(op) if piece.is_empty() && at.is_none() => {
                    // A spaced target is the next word, operators and all.
                    if let Some(next) = raw.next() {
                        (rest, pending) = (next, Some(op));
                        continue;
                    }
                    redirections.push((op, String::new()));
                    ""
                }
                Some(op) => {
                    redirections.push((op, unquote(piece)));
                    ""
                }
                None if at.is_none() => {
                    if !piece.is_empty() {
                        words.push(unquote(piece));
                    }
                    ""
                }
                // As in bash, digits alone before the operator name a
                // descriptor (`2>x`), and are a word otherwise (`a2>x`).
                None => {
                    let (glued, fd) =
                        if !piece.is_empty() && piece.bytes().all(|b| b.is_ascii_digit()) {
                            ("", piece)
                        } else if let Some(glued) = piece.strip_suffix('&') {
                            (glued, "&")
                        } else {
                            (piece, "")
                        };
                    if !glued.is_empty() {
                        words.push(unquote(glued));
                    }
                    fd
                }
            };
            if at.is_none() {
                break;
            }
            let (op, tail) = after.split_at(operator_len(after));
            if op.ends_with("&-") {
                redirections.push((format!("{fd}{op}"), String::new()));
            } else {
                pending = Some(format!("{fd}{op}"));
            }
            rest = tail;
        }
    }
    (words, redirections)
}

/// The byte offset of the first `>` or `<` of `word` outside quotes.
fn redirection_at(word: &str) -> Option<usize> {
    let (mut quote, mut escaped) = (None, false);
    for (at, c) in word.char_indices() {
        match (quote, c) {
            _ if escaped => escaped = false,
            (Some('\''), '\'') => quote = None,
            (Some('\''), _) => {}
            (_, '\\') => escaped = true,
            (Some('"'), '"') => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(c),
            (None, '>' | '<') => return Some(at),
            _ => {}
        }
    }
    None
}

/// The length of the redirection operator `rest` starts with: `>`, `>>`,
/// `>|`, `>&`, `>&-`, `<`, `<<`, `<<-`, `<<<`, `<>`, `<&` or `<&-`.
fn operator_len(rest: &str) -> usize {
    let b = rest.as_bytes();
    match (b[0], b.get(1), b.get(2)) {
        (b'<', Some(b'<'), Some(b'<' | b'-')) | (_, Some(b'&'), Some(b'-')) => 3,
        (b'>', Some(b'>' | b'|' | b'&'), _) | (b'<', Some(b'<' | b'>' | b'&'), _) => 2,
        _ => 1,
    }
}

/// `part` split at whitespace outside quotes, its words still quoted, up to
/// a `#` that starts a word.
fn raw_words(part: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut start, mut quote, mut escaped) = (None, None, false);
    for (at, c) in part.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, c) {
            (Some('\''), '\'') => quote = None,
            (Some('\''), _) => {}
            (_, '\\') => {
                escaped = true;
                start.get_or_insert(at);
            }
            (Some('"'), '"') => quote = None,
            (Some(_), _) => {}
            (None, c) if c.is_whitespace() => {
                if let Some(from) = start.take() {
                    out.push(&part[from..at]);
                }
            }
            (None, '#') if start.is_none() => return out,
            (None, c) => {
                if c == '\'' || c == '"' {
                    quote = Some(c);
                }
                start.get_or_insert(at);
            }
        }
    }
    if let Some(from) = start {
        out.push(&part[from..]);
    }
    out
}

/// `line` cut at every `;`, `|` and `&` outside quotes, so an operator
/// inside a quoted word stays in it, each part with whether it is piped to
/// the next (a `|` not part of `||`); the `&` of `&>`, `>&` and `<&`
/// and the `|` of `>|` redirect.
fn unquoted_parts(line: &str) -> Vec<(&str, bool)> {
    let mut parts = Vec::new();
    let (mut start, mut quote, mut escaped, mut prev) = (0, None, false, None);
    let mut chars = line.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        let next = chars.peek().map(|&(_, n)| n);
        match (quote, c) {
            _ if escaped => escaped = false,
            (Some('\''), '\'') => quote = None,
            (Some('\''), _) => {}
            (_, '\\') => escaped = true,
            (Some('"'), '"') => quote = None,
            (None, '\'' | '"') => quote = Some(c),
            (None, '&') if matches!(prev, Some('>' | '<')) || next == Some('>') => {}
            (None, '|') if prev == Some('>') => {}
            (None, ';' | '|' | '&') => {
                parts.push((&line[start..at], c == '|' && next != Some('|')));
                start = at + 1;
            }
            _ => {}
        }
        prev = Some(c);
    }
    parts.push((&line[start..], false));
    parts
}

/// The script string of `sh -c <script>` or `bash -c <script>`, the `c` perhaps
/// in a cluster such as `-lc`; `-o <name>` and `+o <name>` before it are skipped.
fn shell_script(words: &[String]) -> Option<&str> {
    if !matches!(basename(words.first()?), "sh" | "bash") {
        return None;
    }
    let mut args = words[1..].iter();
    while let Some(arg) = args.next() {
        if arg == "-o" || arg == "+o" {
            args.next();
        } else if short_flag(arg, 'c') {
            return args.next().map(String::as_str);
        } else if !arg.starts_with(['-', '+']) {
            return None;
        }
    }
    None
}

pub(super) fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

pub(super) fn basename(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// The verb of a zypper-like command: its first word that is no option,
/// nor the directory of a `--root`/`-R` before it.
pub(super) fn verb(args: &[String]) -> &str {
    let mut at = 0;
    while let Some(arg) = args.get(at) {
        if arg == "--root" || arg == "-R" {
            at += 2;
        } else if arg.starts_with('-') {
            at += 1;
        } else {
            return arg;
        }
    }
    ""
}

/// Whether a simple command removes packages: a cleanup other than a
/// repository removal.
pub(super) fn removes_packages(words: &[String]) -> bool {
    classify_simple(words) == Some(Class::Cleanup)
        && !(basename(&words[0]) == "zypper" && matches!(verb(&words[1..]), "rr" | "removerepo"))
}

/// The architectures a package name or file can end in.
pub(super) const ARCHES: [&str; 10] = [
    "x86_64", "aarch64", "ppc64le", "s390x", "noarch", "i586", "i686", "armv7l", "armv6l",
    "riscv64",
];

pub(super) fn patch_type(args: &[String]) -> bool {
    args.windows(2)
        .any(|w| (w[0] == "-t" || w[0] == "--type") && w[1] == "patch")
        || args.iter().any(|a| a == "-tpatch" || a == "--type=patch")
}

/// What one simple command does, if it is one of the classes the rules need.
pub(super) fn classify_simple(words: &[String]) -> Option<Class> {
    let name = basename(&words[0]);
    let args = &words[1..];
    if args.iter().any(|a| a == "--oldpackage") {
        return Some(Class::Rollback);
    }
    let has = |word: &str| args.iter().any(|a| a == word);
    let dry = has("--dry-run") || has("-D");
    match name {
        "zypper" => match verb(args) {
            "patch" | "up" | "update" | "dup" | "dist-upgrade" => Some(Class::Update),
            "in" | "install" if patch_type(args) => Some(Class::Update),
            "rm" | "remove" | "rr" | "removerepo" if !dry => Some(Class::Cleanup),
            "ve" | "verify" => Some(Class::Health),
            _ => None,
        },
        "rpm" => {
            if args.iter().any(|a| a == "--erase" || short_flag(a, 'e')) {
                Some(Class::Cleanup)
            } else if args.iter().any(|a| a == "--verify" || short_flag(a, 'V')) {
                Some(Class::Health)
            } else {
                None
            }
        }
        "transactional-update" => {
            if has("rollback") {
                Some(Class::Rollback)
            } else if has("patch") || has("up") || has("dup") || patch_type(args) {
                Some(Class::Update)
            } else if args
                .windows(2)
                .any(|w| w[0] == "pkg" && (w[1] == "rm" || w[1] == "remove"))
            {
                Some(Class::Cleanup)
            } else {
                None
            }
        }
        "snapper" if has("rollback") => Some(Class::Rollback),
        "yum" | "dnf" => match verb(args) {
            "downgrade" => Some(Class::Rollback),
            "update" | "upgrade" => Some(Class::Update),
            "remove" | "erase" => Some(Class::Cleanup),
            _ => None,
        },
        "systemctl"
            if has("--failed") || has("--state=failed") || verb(args) == "is-system-running" =>
        {
            Some(Class::Health)
        }
        _ => {
            let script = match name {
                "sh" | "bash" => args
                    .iter()
                    .find(|a| !a.starts_with('-'))
                    .map(String::as_str),
                _ => Some(words[0].as_str()),
            };
            script
                .map(|s| basename(s).to_ascii_lowercase())
                .filter(|s| s.contains("health") || s.contains("baseline"))
                .map(|_| Class::Health)
        }
    }
}

/// Whether `arg` is a short-option cluster holding `flag`, such as `-evh`.
pub(super) fn short_flag(arg: &str, flag: char) -> bool {
    arg.strip_prefix('-')
        .is_some_and(|f| !f.starts_with('-') && f.contains(flag))
}

/// The class of a quoted command, the strongest of its simple commands:
/// rollback, then update, cleanup, health check.
pub(super) fn classify(lines: &[&str]) -> Option<Class> {
    let mut found: Vec<Class> = lines
        .iter()
        .flat_map(|l| simple_commands(l))
        .filter_map(|w| classify_simple(&w))
        .collect();
    found.sort_by_key(|c| *c as u8);
    found.first().copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_are_classed_by_what_they_do_to_the_host() {
        for (cmd, want) in [
            (
                "rpm -q a &>/dev/null  && zypper -n in -C --force-resolution --oldpackage -y a=1",
                Some(Class::Rollback),
            ),
            ("transactional-update -n rollback", Some(Class::Rollback)),
            ("snapper rollback 42", Some(Class::Rollback)),
            (
                "zypper -n in -l -y -t patch SUSE-2026-1",
                Some(Class::Update),
            ),
            ("zypper -n patch", Some(Class::Update)),
            ("zypper -n rm a b", Some(Class::Cleanup)),
            ("sudo zypper -n rr repo", Some(Class::Cleanup)),
            ("rpm -evh a", Some(Class::Cleanup)),
            ("transactional-update -n pkg rm a", Some(Class::Cleanup)),
            ("zypper -x -n rm --dry-run a", None),
            ("zypper -n ve", Some(Class::Health)),
            ("rpm -Va", Some(Class::Health)),
            ("systemctl --failed", Some(Class::Health)),
            ("sh /tmp/host_baseline_check.sh", Some(Class::Health)),
            ("/tmp/healthcheck", Some(Class::Health)),
            ("rpm -q a", None),
            ("uname -r", None),
            ("zypper -n se a", None),
            ("zypper -R /mnt -n rm a", Some(Class::Cleanup)),
            ("zypper --root /mnt patch", Some(Class::Update)),
        ] {
            assert_eq!(classify(&[cmd]), want, "{cmd}");
        }
        // The strongest class of a multi-command script wins.
        assert_eq!(
            classify(&["zypper -n rr r", "zypper -n in -l -y -t patch P"]),
            Some(Class::Update)
        );
    }

    /// Mutations caught: splitting before tokenizing or inside a redirection,
    /// keeping a redirection as a word or a command, not reading the script
    /// `sh -c` runs, and taking an `-o`/`+o` option's name for the script.
    #[test]
    fn a_quoted_operator_stays_in_its_word_and_sh_c_is_read() {
        assert_eq!(
            simple_commands(r#"grep -E "a|b" f; echo 'x && y'|wc -l"#),
            [
                vec!["grep", "-E", "a|b", "f"],
                vec!["echo", "x && y"],
                vec!["wc", "-l"]
            ]
        );
        assert_eq!(
            simple_commands("rpm -q a &>/dev/null && rpm -qa 2>&1 | grep a || echo none 2> err"),
            [
                vec!["rpm", "-q", "a"],
                vec!["rpm", "-qa"],
                vec!["grep", "a"],
                vec!["echo", "none"]
            ]
        );
        assert_eq!(simple_commands("grep '>' f"), [vec!["grep", ">", "f"]]);
        assert_eq!(
            simple_commands(r#"echo ">" file <"in put" # a comment"#),
            [vec!["echo", ">", "file"]]
        );
        for (cmd, want) in [
            (r#"bash -c "zypper -n rm x""#, Some(Class::Cleanup)),
            (
                "sudo sh -c 'uname -r; zypper -n rr r'",
                Some(Class::Cleanup),
            ),
            (r#"bash -lc "zypper -n patch""#, Some(Class::Update)),
            (
                r#"bash -o pipefail -c "zypper -n rm x""#,
                Some(Class::Cleanup),
            ),
            (
                r#"sh +o errexit -e -c "zypper -n rr r""#,
                Some(Class::Cleanup),
            ),
            (r#"echo "zypper -n rm x""#, None),
            (r#"bash ./t.sh -c "zypper -n rm x""#, None),
        ] {
            assert_eq!(classify(&[cmd]), want, "{cmd}");
        }
    }

    /// Mutations caught: taking an input redirection, or one of another
    /// descriptor, for stdout's.
    #[test]
    fn only_a_stdout_redirection_redirects_stdout() {
        let redirects = |line: &str| parse_commands(line)[0].redirects_stdout();
        for line in ["cmd >f", "cmd 1>>f", "cmd &>f", "cmd >|f", "cmd >&2"] {
            assert!(redirects(line), "{line}");
        }
        for line in ["cmd <f", "cmd 2>f", "cmd 1<f", "cmd <<EOF", "cmd"] {
            assert!(!redirects(line), "{line}");
        }
    }

    /// Mutations caught: not splitting a word at a glued `>`/`<`, taking a
    /// word's trailing digits for a descriptor, trimming `-` from a target
    /// or reading `>&-` as taking one, cutting the line at `>|`, and not
    /// rescanning a target for the next glued operator.
    #[test]
    fn a_redirection_glued_to_a_word_is_split_off() {
        type Parsed = Vec<(Vec<String>, Vec<(String, String)>)>;
        let parsed = |line: &str| -> Parsed {
            parse_commands(line)
                .into_iter()
                .map(|c| (c.words, c.redirections))
                .collect()
        };
        let one = |words: &[&str], redirections: &[(&str, &str)]| {
            vec![(
                words.iter().map(|w| w.to_string()).collect::<Vec<_>>(),
                redirections
                    .iter()
                    .map(|(o, t)| (o.to_string(), t.to_string()))
                    .collect::<Vec<_>>(),
            )]
        };
        for (line, words, redirections) in [
            ("echo hi>file", &["echo", "hi"][..], &[(">", "file")][..]),
            ("echo hi>>file", &["echo", "hi"], &[(">>", "file")]),
            ("echo hi >> file", &["echo", "hi"], &[(">>", "file")]),
            (
                "gcc /tmp/probe.c>/tmp/build.log",
                &["gcc", "/tmp/probe.c"],
                &[(">", "/tmp/build.log")],
            ),
            (
                "gcc /tmp/probe.c>>/tmp/build.log 2>&1",
                &["gcc", "/tmp/probe.c"],
                &[(">>", "/tmp/build.log"), ("2>&", "1")],
            ),
            ("cmd 2>x", &["cmd"], &[("2>", "x")]),
            ("cmd a2>x", &["cmd", "a2"], &[(">", "x")]),
            ("echo hi&>x", &["echo", "hi"], &[("&>", "x")]),
            ("cmd >&- arg", &["cmd", "arg"], &[(">&-", "")]),
            ("cmd 2>&- arg", &["cmd", "arg"], &[("2>&-", "")]),
            ("cmd >| f", &["cmd"], &[(">|", "f")]),
            ("cmd >|f arg", &["cmd", "arg"], &[(">|", "f")]),
            ("cmd > -f", &["cmd"], &[(">", "-f")]),
            ("cat <<-EOF", &["cat"], &[("<<-", "EOF")]),
            ("cat<in", &["cat"], &[("<", "in")]),
            (
                "cat >/tmp/repro.sh<<'EOF'",
                &["cat"],
                &[(">", "/tmp/repro.sh"), ("<<", "EOF")],
            ),
            (
                "cat <<EOF>/tmp/repro.sh",
                &["cat"],
                &[("<<", "EOF"), (">", "/tmp/repro.sh")],
            ),
            (
                "cat > /tmp/repro.sh<<EOF",
                &["cat"],
                &[(">", "/tmp/repro.sh"), ("<<", "EOF")],
            ),
            (
                "grep x 2>&1>/dev/null",
                &["grep", "x"],
                &[("2>&", "1"), (">", "/dev/null")],
            ),
            (
                r#"echo "a>b" 'c<d' e\>f"#,
                &["echo", "a>b", "c<d", "e>f"],
                &[],
            ),
        ] {
            assert_eq!(parsed(line), one(words, redirections), "{line}");
        }
    }

    /// A compile's redirection target reaches no compiler as a source, given
    /// apart or joined. Mutation caught: keeping any target as a word.
    #[test]
    fn a_compiles_redirection_target_is_no_source() {
        for cmd in [
            "gcc /tmp/probe.c -o /tmp/probe > /tmp/build.log 2>&1",
            "gcc -E /tmp/probe.c > /tmp/probe.i",
            "gcc /tmp/probe.c 2> /tmp/err",
            "gcc /tmp/probe.c >> /tmp/build.log",
            "gcc /tmp/probe.c 2>> /tmp/err",
            "gcc /tmp/probe.c &> /tmp/all",
            "gcc - < /tmp/in.c /tmp/probe.c",
            "gcc /tmp/probe.c >/tmp/build.log",
            "gcc /tmp/probe.c 2>/tmp/err",
            "gcc /tmp/probe.c &>/tmp/all",
            "gcc /tmp/probe.c </tmp/in.c",
            "gcc /tmp/probe.c>/tmp/build.log",
            "gcc /tmp/probe.c>>/tmp/build.log",
            "gcc /tmp/probe.c>&2",
            "gcc /tmp/probe.c</tmp/in.c",
            "gcc /tmp/probe.c> /tmp/build.log",
        ] {
            let commands = parse_commands(cmd);
            assert_eq!(commands.len(), 1, "{cmd}");
            let runs = super::super::policy::scratch_runs(&commands[0].words, None);
            assert_eq!(runs.paths, ["/tmp/probe.c"], "{cmd}");
        }
    }
}
