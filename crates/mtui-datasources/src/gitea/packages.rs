//! Following a product pull request to the package pull requests it bumps.
//!
//! A product pull request moves one submodule per package, written
//! `+Subproject commit <sha>` in its diff, and names the package pull
//! requests in its body, one `PR: <owner>/<repo>!<n>` line each. A package
//! pull request is the change bumped when the new submodule commit is its
//! `head.sha` (open) or its `merge_commit_sha` (merged), and its diff is the
//! whole move when its `merge_base` is the `-Subproject commit`. The `_patchinfo`
//! comment naming the request is not read: recent updates do not carry it.

use std::fmt;
use std::sync::LazyLock;

use regex::Regex;
use tokio_util::sync::CancellationToken;

use super::{Gitea, head_sha, is_commit_id};
use crate::error::GiteaError;
use crate::http::{MAX_API_BODY, sanitize_url};

/// A `PR: <owner>/<repo>!<n>` line of a product pull request's body. The
/// names are limited to characters that cannot leave the API path.
static PR_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\s*PR:\s*([A-Za-z0-9][A-Za-z0-9._+-]*)/([A-Za-z0-9][A-Za-z0-9._+-]*)!(\d{1,9})\s*$",
    )
    .expect("static PR line regex is valid")
});

/// A package pull request a product pull request names.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PackagePr {
    /// The repository owner.
    pub owner: String,
    /// The repository, named like the package's submodule.
    pub repo: String,
    /// The pull request number.
    pub number: u64,
}

impl fmt::Display for PackagePr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}!{}", self.owner, self.repo, self.number)
    }
}

/// How many named pull requests of one package are asked for; the body is
/// written by whoever opens the product pull request.
pub const MAX_CANDIDATES: usize = 4;

/// How many named pull requests past [`MAX_CANDIDATES`] are kept to name.
pub const MAX_UNTRIED: usize = 10;

/// The pull requests a product pull request's body names for one package.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Named {
    /// Those in [`PACKAGE_OWNER`], each once, in the order first named: at
    /// most [`MAX_CANDIDATES`] + [`MAX_UNTRIED`].
    pub pool: Vec<PackagePr>,
    /// The `PR:` lines naming yet more of them in [`PACKAGE_OWNER`], not kept;
    /// a repeat of one of these counts again.
    pub more: usize,
    /// The first named outside [`PACKAGE_OWNER`].
    pub elsewhere: Option<PackagePr>,
}

/// The pull requests of `repo` a product pull request's `body` names. Lines
/// naming another repository are not kept, nor are those past [`Named::pool`]'s
/// bound, so the result stays small however large the body is.
#[must_use]
pub fn package_prs(body: &str, repo: &str) -> Named {
    let needle = format!("/{repo}!");
    let mut named = Named::default();
    for c in body
        .lines()
        // Spares the regex the other packages' lines.
        .filter(|line| line.contains(&needle))
        .filter_map(|line| PR_LINE.captures(line))
        .filter(|c| &c[2] == repo)
    {
        let Ok(number) = c[3].parse() else { continue };
        let pr = PackagePr {
            owner: c[1].to_owned(),
            repo: repo.to_owned(),
            number,
        };
        if pr.owner != PACKAGE_OWNER {
            named.elsewhere.get_or_insert(pr);
        } else if !named.pool.contains(&pr) {
            if named.pool.len() < MAX_CANDIDATES + MAX_UNTRIED {
                named.pool.push(pr);
            } else {
                named.more += 1;
            }
        }
    }
    named
}

/// A submodule a product diff moves to a new commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmoduleBump {
    /// The submodule's path, the package's name.
    pub path: String,
    /// The commit it moves from, `None` when the diff adds it.
    pub old: Option<String>,
    /// The commit it moves to.
    pub commit: String,
}

/// The hunk of a gitlink: a moved or an added submodule commit.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Hunk {
    Moved,
    Added,
}

/// A submodule a product diff changes: a bump mtui reads, or the path of a
/// change of another shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gitlink {
    /// A moved or added submodule.
    Bump(SubmoduleBump),
    /// A gitlink whose change is not one moved or added `Subproject commit`.
    Unreadable(String),
}

/// The submodules `diff`, a product pull request's diff, moves or adds: a
/// file of mode `160000` whose one-line hunk is a `Subproject commit`.
#[must_use]
pub fn submodule_bumps(diff: &str) -> Vec<SubmoduleBump> {
    gitlinks(diff)
        .into_iter()
        .filter_map(|g| match g {
            Gitlink::Bump(b) => Some(b),
            Gitlink::Unreadable(_) => None,
        })
        .collect()
}

/// Each submodule `diff` changes, other than by deleting it.
#[must_use]
pub fn gitlinks(diff: &str) -> Vec<Gitlink> {
    let mut links = Vec::new();
    let mut path: Option<String> = None;
    let mut gitlink = false;
    let mut hunk = None;
    let mut old: Option<&str> = None;
    let mut bumped = false;
    let flush =
        |links: &mut Vec<Gitlink>, path: &mut Option<String>, gitlink: bool, bumped: bool| {
            if let Some(p) = path.take().filter(|_| gitlink && !bumped) {
                links.push(Gitlink::Unreadable(p));
            }
        };
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            flush(&mut links, &mut path, gitlink, bumped);
            (gitlink, hunk, old, bumped) = (false, None, None, false);
        } else if line == "new file mode 160000"
            || (line.starts_with("index ") && line.ends_with(" 160000"))
        {
            gitlink = true;
        } else if let Some(p) = line.strip_prefix("+++ ") {
            path = new_path(p);
        } else if line.starts_with("@@") {
            hunk = match line {
                "@@ -1 +1 @@" => Some(Hunk::Moved),
                "@@ -0,0 +1 @@" => Some(Hunk::Added),
                _ => None,
            };
        } else if let Some(sha) = line.strip_prefix("-Subproject commit ") {
            old = Some(sha.trim_end()).filter(|s| hunk == Some(Hunk::Moved) && is_commit_id(s));
        } else if let (Some(p), Some(sha)) = (&path, line.strip_prefix("+Subproject commit "))
            && let sha = sha.trim_end()
            && gitlink
            && !bumped
            && is_commit_id(sha)
            && (hunk == Some(Hunk::Added) || old.is_some())
        {
            bumped = true;
            links.push(Gitlink::Bump(SubmoduleBump {
                path: p.clone(),
                old: old.map(str::to_owned),
                commit: sha.to_owned(),
            }));
        }
    }
    flush(&mut links, &mut path, gitlink, bumped);
    links
}

/// The path of a `+++` line, unquoted the way git quotes an unusual one.
pub fn new_path(field: &str) -> Option<String> {
    if let Some(p) = field.strip_prefix("b/") {
        return Some(p.to_owned());
    }
    let quoted = field.strip_prefix("\"b/")?.strip_suffix('"')?;
    let mut bytes = Vec::new();
    let mut chars = quoted.bytes();
    while let Some(b) = chars.next() {
        if b != b'\\' {
            bytes.push(b);
            continue;
        }
        bytes.push(match chars.next()? {
            b'n' => b'\n',
            b't' => b'\t',
            b'a' => 0x07,
            b'b' => 0x08,
            b'f' => 0x0c,
            b'r' => b'\r',
            b'v' => 0x0b,
            d @ b'0'..=b'3' => {
                let (e, f) = (chars.next()?, chars.next()?);
                let digit = |c: u8| (b'0'..=b'7').contains(&c).then(|| c - b'0');
                (d - b'0') << 6 | digit(e)? << 3 | digit(f)?
            }
            other => other,
        });
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The owner every package repository of a product pull request lives under,
/// as its `.gitmodules` (`url = ../../pool/<pkg>`) and `PR:` lines name it.
pub const PACKAGE_OWNER: &str = "pool";

/// Why a bumped package's diff was not read.
#[derive(Debug, thiserror::Error)]
pub enum Unread {
    /// The product pull request's body names no pull request of the package.
    #[error("the product pull request names no pull request of this package")]
    NoReference,
    /// The body names the package's pull request outside [`PACKAGE_OWNER`].
    #[error("the product pull request names {0}, outside {PACKAGE_OWNER}/, which is not followed")]
    NotPool(PackagePr),
    /// The named pull request is not at the commit the product diff moves to.
    #[error(
        "{pr} is not the change bumped: the product diff moves to {bumped}, {pr} is at {head}{}",
        merge.as_ref().map_or_else(String::new, |m| format!(" (merged as {m})"))
    )]
    NotBumped {
        /// The pull request named.
        pr: PackagePr,
        /// The commit the product diff moves the submodule to.
        bumped: String,
        /// The pull request's head.
        head: String,
        /// Its merge commit, when merged as another commit than its head.
        merge: Option<String>,
    },
    /// The pull request is at the bumped commit but does not start at the
    /// commit the product diff moves from, so its diff is not the whole move.
    #[error(
        "{pr} does not start where the product diff moves from: the product diff moves from {old}, {pr} starts at {}",
        base.as_deref().unwrap_or("an unknown commit (no merge_base)")
    )]
    NotBased {
        /// The pull request named.
        pr: PackagePr,
        /// The commit the product diff moves the submodule from.
        old: String,
        /// The pull request's `merge_base`, when Gitea gives one.
        base: Option<String>,
    },
    /// Several pull requests of the package are named and none asked for is
    /// the change bumped.
    #[error(
        "{}{}",
        misses.iter().map(ToString::to_string).collect::<Vec<_>>().join("; "),
        none_tried(untried, *more)
    )]
    NoneBumped {
        /// Why each pull request asked for is not the one read.
        misses: Vec<Unread>,
        /// Those named past the first [`MAX_CANDIDATES`], not asked for.
        untried: Vec<PackagePr>,
        /// The lines naming more, past [`MAX_UNTRIED`] of those.
        more: usize,
    },
    /// The pull request's diff is larger than the bytes the caller had left.
    #[error("{pr}'s diff is larger than the {limit} bytes left to read")]
    TooLarge {
        /// The pull request named.
        pr: PackagePr,
        /// The bytes the caller had left.
        limit: usize,
    },
    /// The read was cancelled before this package's diff was read.
    #[error("cancelled before the package's diff was read")]
    Cancelled,
    /// Gitea has no such pull request.
    #[error("{0} was not found")]
    NotFound(PackagePr),
    /// The pull request or its diff could not be read.
    #[error("{pr} could not be read: {source}")]
    Failed {
        /// The pull request named.
        pr: PackagePr,
        /// What failed.
        source: GiteaError,
    },
}

/// `; not asked for, past the first <MAX_CANDIDATES>: <prs>[ and <more>
/// more]`, or nothing.
fn none_tried(untried: &[PackagePr], more: usize) -> String {
    if untried.is_empty() {
        return String::new();
    }
    let names: Vec<String> = untried.iter().map(ToString::to_string).collect();
    let more = if more == 0 {
        String::new()
    } else {
        format!(" and {more} more")
    };
    format!(
        "; not asked for, past the first {MAX_CANDIDATES}: {}{more}",
        names.join(", ")
    )
}

impl Gitea {
    /// The body of this client's product pull request, which names its
    /// package pull requests.
    ///
    /// # Errors
    ///
    /// [`GiteaError::FailedCall`] when the product pull request cannot be read.
    pub async fn product_body(&self) -> Result<String, GiteaError> {
        self.pr_body().await
    }

    /// The diff of the pull request `body` names for `bump`'s package: the
    /// first in [`PACKAGE_OWNER`] whose repository is the submodule and whose
    /// head or merge commit is the commit `bump` moves to, read only when its
    /// `merge_base` is the commit `bump` moves from. At most
    /// [`MAX_CANDIDATES`] are asked for, none once `cancel` is cancelled, and
    /// a diff over `limit` bytes is not kept.
    ///
    /// # Errors
    ///
    /// [`Unread`], saying why the package's diff was not read.
    pub async fn package_diff(
        &self,
        bump: &SubmoduleBump,
        body: &str,
        limit: usize,
        cancel: &CancellationToken,
    ) -> Result<(PackagePr, String), Box<Unread>> {
        self.read_package_diff(bump, body, limit, cancel)
            .await
            .map_err(Box::new)
    }

    // Boxed once, by `package_diff`.
    #[allow(clippy::result_large_err)]
    async fn read_package_diff(
        &self,
        bump: &SubmoduleBump,
        body: &str,
        limit: usize,
        cancel: &CancellationToken,
    ) -> Result<(PackagePr, String), Unread> {
        let named = package_prs(body, &bump.path);
        let mut pool = named.pool.iter();
        let mut misses = Vec::new();
        let mut cancelled = false;
        for pr in pool.by_ref().take(MAX_CANDIDATES) {
            if cancel.is_cancelled() {
                cancelled = true;
                break;
            }
            match self.bumped_pull(bump, pr).await {
                Ok(url) => {
                    return self
                        .read_diff(pr, &url, limit)
                        .await
                        .map(|d| (pr.clone(), d));
                }
                Err(why) => misses.push(why),
            }
        }
        if cancelled {
            return Err(Unread::Cancelled);
        }
        let untried: Vec<PackagePr> = pool.cloned().collect();
        match (misses.len(), untried.is_empty()) {
            (0, _) => Err(named.elsewhere.map_or(Unread::NoReference, Unread::NotPool)),
            (1, true) => Err(misses.remove(0)),
            _ => Err(Unread::NoneBumped {
                misses,
                untried,
                more: named.more,
            }),
        }
    }

    /// The API URL of `pr` when it is the change `bump` makes: its head or
    /// merge commit is the new commit and its merge base the old one.
    #[allow(clippy::result_large_err)]
    async fn bumped_pull(&self, bump: &SubmoduleBump, pr: &PackagePr) -> Result<String, Unread> {
        let url = self.repo_pull_url(&pr.owner, &pr.repo, pr.number);
        let bytes = self
            .read_found(pr, &url, "application/json", MAX_API_BODY)
            .await?;
        let failed = |source| Unread::Failed {
            pr: pr.clone(),
            source,
        };
        let json: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| {
            failed(GiteaError::FailedCall(format!(
                "GET - {}: {e}",
                sanitize_url(&url)
            )))
        })?;
        let head = head_sha(&json, &url).map_err(failed)?;
        let commit = |key: &str| {
            json.get(key)
                .and_then(serde_json::Value::as_str)
                .filter(|s| is_commit_id(s))
                .map(str::to_owned)
        };
        let merge = commit("merge_commit_sha").filter(|m| *m != head);
        if head != bump.commit && merge.as_deref() != Some(bump.commit.as_str()) {
            return Err(Unread::NotBumped {
                pr: pr.clone(),
                bumped: bump.commit.clone(),
                head,
                merge,
            });
        }
        if let Some(old) = &bump.old {
            let base = commit("merge_base");
            if base.as_ref() != Some(old) {
                return Err(Unread::NotBased {
                    pr: pr.clone(),
                    old: old.clone(),
                    base,
                });
            }
        }
        Ok(url)
    }

    #[allow(clippy::result_large_err)]
    async fn read_diff(&self, pr: &PackagePr, url: &str, limit: usize) -> Result<String, Unread> {
        let too_large = || Unread::TooLarge {
            pr: pr.clone(),
            limit,
        };
        let diff = match self
            .read_found(
                pr,
                &format!("{url}.diff"),
                "text/plain",
                limit.min(MAX_API_BODY),
            )
            .await
        {
            Err(Unread::Failed {
                source: GiteaError::TooLarge(_),
                ..
            }) if limit < MAX_API_BODY => return Err(too_large()),
            read => read?,
        };
        // Replacing invalid UTF-8 can make the text longer than the bytes read.
        let text = String::from_utf8_lossy(&diff).into_owned();
        if text.len() > limit {
            return Err(too_large());
        }
        Ok(text)
    }

    #[allow(clippy::result_large_err)]
    async fn read_found(
        &self,
        pr: &PackagePr,
        url: &str,
        accept: &str,
        max: usize,
    ) -> Result<Vec<u8>, Unread> {
        match self.get_found(url, accept, max).await {
            Ok(Some(bytes)) => Ok(bytes),
            Ok(None) => Err(Unread::NotFound(pr.clone())),
            Err(source) => Err(Unread::Failed {
                pr: pr.clone(),
                source,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_prs_reads_only_well_formed_lines() {
        let body = "PR: pool/curl!28\r\n  PR: pool/libstdc++.x_y-z!7  \nPR: pool/../x!1\n\
                    PR: pool/a!\nsee PR: pool/b!2\nPR: pool/c!1234567890\nPR: pool/d!3 extra";
        let refs = |repo| -> Vec<String> {
            package_prs(body, repo)
                .pool
                .iter()
                .map(ToString::to_string)
                .collect()
        };
        assert_eq!(refs("curl"), ["pool/curl!28"]);
        assert_eq!(refs("libstdc++.x_y-z"), ["pool/libstdc++.x_y-z!7"]);
        for repo in ["a", "b", "c", "d"] {
            assert_eq!(package_prs(body, repo), Named::default(), "{repo}");
        }
    }

    /// However many lines the body has, one package keeps at most
    /// `MAX_CANDIDATES + MAX_UNTRIED` and counts the rest; other packages'
    /// lines are not kept.
    #[test]
    fn package_prs_keeps_a_bounded_list_of_the_package_asked_for() {
        let mut body = String::new();
        for n in 1..=5000 {
            body.push_str(&format!(
                "PR: pool/curl!{n}\nPR: pool/curl-x!{n}\nPR: pool/xcurl!{n}\n"
            ));
        }
        body.push_str("PR: pool/curl!1\nPR: other/curl!9\nPR: other/curl!8\n");

        let named = package_prs(&body, "curl");

        let kept: Vec<u64> = named.pool.iter().map(|p| p.number).collect();
        assert_eq!(kept, (1..=14).collect::<Vec<_>>());
        assert!(named.pool.iter().all(|p| p.repo == "curl"));
        assert_eq!(named.more, 5000 - 14);
        assert_eq!(
            named.elsewhere.map(|p| p.to_string()).as_deref(),
            Some("other/curl!9")
        );
    }

    #[test]
    fn submodule_bumps_takes_the_old_and_new_commit_of_each_moved_submodule() {
        let old = "a".repeat(64);
        let new = "b".repeat(40);
        let diff = format!(
            "diff --git a/x b/x\nindex aaa..bbb 160000\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n\
             -Subproject commit {old}\n+Subproject commit {new}\n\
             diff --git a/gone b/gone\ndeleted file mode 160000\n--- a/gone\n+++ /dev/null\n\
             @@ -1 +0,0 @@\n-Subproject commit {old}\n\
             diff --git a/bad b/bad\nindex aaa..bbb 160000\n+++ b/bad\n@@ -0,0 +1 @@\n+Subproject commit NOTASHA\n\
             diff --git a/new b/new\nnew file mode 160000\n--- /dev/null\n+++ b/new\n@@ -0,0 +1 @@\n\
             +Subproject commit {old}\n"
        );
        assert_eq!(
            submodule_bumps(&diff),
            [
                SubmoduleBump {
                    path: "x".to_owned(),
                    old: Some(old.clone()),
                    commit: new
                },
                SubmoduleBump {
                    path: "new".to_owned(),
                    old: None,
                    commit: old
                },
            ]
        );
    }

    /// A `Subproject commit` line is a bump only in a mode `160000` file
    /// whose one hunk moves or adds one line.
    #[test]
    fn submodule_bumps_needs_a_gitlink_and_its_hunk_shape() {
        let (old, new) = ("a".repeat(64), "b".repeat(64));
        let moved = |index: &str, hunk: &str| {
            format!(
                "diff --git a/x b/x\nindex aaa..bbb {index}\n--- a/x\n+++ b/x\n{hunk}\n\
                 -Subproject commit {old}\n+Subproject commit {new}\n"
            )
        };
        assert_eq!(submodule_bumps(&moved("160000", "@@ -1 +1 @@")).len(), 1);
        assert_eq!(submodule_bumps(&moved("100644", "@@ -1 +1 @@")), []);
        assert_eq!(submodule_bumps(&moved("160000", "@@ -1,2 +1,2 @@")), []);
        let added = |mode: &str, hunk: &str| {
            format!(
                "diff --git a/n b/n\nnew file mode {mode}\n--- /dev/null\n+++ b/n\n{hunk}\n\
                 +Subproject commit {new}\n"
            )
        };
        assert_eq!(submodule_bumps(&added("160000", "@@ -0,0 +1 @@")).len(), 1);
        assert_eq!(submodule_bumps(&added("100644", "@@ -0,0 +1 @@")), []);
        assert_eq!(submodule_bumps(&added("160000", "@@ -0,0 +1,2 @@")), []);
    }

    /// A gitlink changed in a shape mtui does not read is named, never
    /// dropped; a deleted submodule and a regular file are not gitlinks.
    #[test]
    fn gitlinks_names_a_gitlink_it_cannot_read() {
        let (old, new) = ("a".repeat(64), "b".repeat(64));
        let diff = format!(
            "diff --git a/x b/x\nindex aaa..bbb 160000\n--- a/x\n+++ b/x\n@@ -1,2 +1,2 @@\n\
             -Subproject commit {old}\n+Subproject commit {new}\n\
             diff --git a/bad b/bad\nnew file mode 160000\n+++ b/bad\n@@ -0,0 +1 @@\n\
             +Subproject commit NOTASHA\n\
             diff --git a/f b/f\nindex aaa..bbb 100644\n--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\n+b\n\
             diff --git a/gone b/gone\ndeleted file mode 160000\nindex aaa..000\n--- a/gone\n\
             +++ /dev/null\n@@ -1 +0,0 @@\n-Subproject commit {old}\n\
             diff --git a/y b/y\nindex aaa..bbb 160000\n--- a/y\n+++ b/y\n@@ -1 +1 @@\n\
             -Subproject commit {old}\n+Subproject commit {new}\n"
        );
        let links = gitlinks(&diff);
        assert_eq!(
            links[..2],
            [
                Gitlink::Unreadable("x".to_owned()),
                Gitlink::Unreadable("bad".to_owned())
            ]
        );
        assert!(
            matches!(&links[2..], [Gitlink::Bump(b)] if b.path == "y"),
            "{links:?}"
        );
    }

    #[test]
    fn submodule_bumps_unquotes_a_quoted_path() {
        let diff = format!(
            "diff --git \"a/q\\tx\" \"b/q\\tx\"\nnew file mode 160000\n--- /dev/null\n\
             +++ \"b/q\\tx\\303\\251\\\"\"\n@@ -0,0 +1 @@\n+Subproject commit {}\n",
            "c".repeat(64)
        );
        let bumps = submodule_bumps(&diff);
        assert_eq!(
            bumps.iter().map(|b| b.path.as_str()).collect::<Vec<_>>(),
            ["q\txé\""]
        );
    }
}
