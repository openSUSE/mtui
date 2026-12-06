//! Following a product pull request to the package pull requests it bumps.
//!
//! A product pull request moves one submodule per package, written
//! `+Subproject commit <sha>` in its diff, and names the package pull
//! requests in its body, one `PR: <owner>/<repo>!<n>` line each. A package
//! pull request is the change bumped when the new submodule commit is its
//! `head.sha` (open) or its `merge_commit_sha` (merged). The `_patchinfo`
//! comment naming the request is not read: recent updates do not carry it.

use std::fmt;
use std::sync::LazyLock;

use regex::Regex;

use super::{Gitea, head_sha, is_commit_id};
use crate::error::GiteaError;
use crate::http::sanitize_url;

/// A `PR: <owner>/<repo>!<n>` line of a product pull request's body. The
/// names are limited to characters that cannot leave the API path.
static PR_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\s*PR:\s*([A-Za-z0-9][A-Za-z0-9._+-]*)/([A-Za-z0-9][A-Za-z0-9._+-]*)!(\d{1,9})\s*$",
    )
    .expect("static PR line regex is valid")
});

/// A package pull request a product pull request names.
#[derive(Debug, Clone, PartialEq, Eq)]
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

/// The package pull requests a product pull request's `body` names.
#[must_use]
pub fn package_prs(body: &str) -> Vec<PackagePr> {
    body.lines()
        .filter_map(|line| PR_LINE.captures(line))
        .filter_map(|c| {
            Some(PackagePr {
                owner: c[1].to_owned(),
                repo: c[2].to_owned(),
                number: c[3].parse().ok()?,
            })
        })
        .collect()
}

/// A submodule a product diff moves to a new commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmoduleBump {
    /// The submodule's path, the package's name.
    pub path: String,
    /// The commit it moves to.
    pub commit: String,
}

/// The submodules `diff`, a product pull request's diff, moves or adds.
#[must_use]
pub fn submodule_bumps(diff: &str) -> Vec<SubmoduleBump> {
    let mut bumps = Vec::new();
    let mut path: Option<&str> = None;
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            path = None;
        } else if let Some(p) = line.strip_prefix("+++ b/") {
            path = Some(p);
        } else if let (Some(p), Some(sha)) = (path, line.strip_prefix("+Subproject commit "))
            && is_commit_id(sha.trim_end())
        {
            bumps.push(SubmoduleBump {
                path: p.to_owned(),
                commit: sha.trim_end().to_owned(),
            });
        }
    }
    bumps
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

impl Gitea {
    /// The package pull requests this client's product pull request names in
    /// its body.
    ///
    /// # Errors
    ///
    /// [`GiteaError::FailedCall`] when the product pull request cannot be read.
    pub async fn named_package_prs(&self) -> Result<Vec<PackagePr>, GiteaError> {
        Ok(package_prs(&self.pr_body().await?))
    }

    /// The diff of the pull request `named` holds for `bump`'s package: the
    /// first in [`PACKAGE_OWNER`] whose repository is the submodule, read only
    /// when its head or merge commit is the commit `bump` moves to.
    ///
    /// # Errors
    ///
    /// [`Unread`], saying why the package's diff was not read.
    pub async fn package_diff(
        &self,
        bump: &SubmoduleBump,
        named: &[PackagePr],
    ) -> Result<(PackagePr, String), Box<Unread>> {
        self.read_package_diff(bump, named).await.map_err(Box::new)
    }

    // Boxed once, by `package_diff`.
    #[allow(clippy::result_large_err)]
    async fn read_package_diff(
        &self,
        bump: &SubmoduleBump,
        named: &[PackagePr],
    ) -> Result<(PackagePr, String), Unread> {
        let mut candidates = named.iter().filter(|r| r.repo == bump.path);
        let pr = match candidates.clone().find(|r| r.owner == PACKAGE_OWNER) {
            Some(pr) => pr.clone(),
            None => {
                return Err(candidates
                    .next()
                    .map_or(Unread::NoReference, |r| Unread::NotPool(r.clone())));
            }
        };
        let url = self.repo_pull_url(&pr.owner, &pr.repo, pr.number);
        let read = async |url: &str, accept: &str| match self.get_found(url, accept).await {
            Ok(Some(bytes)) => Ok(bytes),
            Ok(None) => Err(Unread::NotFound(pr.clone())),
            Err(source) => Err(Unread::Failed {
                pr: pr.clone(),
                source,
            }),
        };
        let bytes = read(&url, "application/json").await?;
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
        let merge = json
            .get("merge_commit_sha")
            .and_then(serde_json::Value::as_str)
            .filter(|s| is_commit_id(s) && *s != head)
            .map(str::to_owned);
        if head != bump.commit && merge.as_deref() != Some(bump.commit.as_str()) {
            return Err(Unread::NotBumped {
                bumped: bump.commit.clone(),
                head,
                merge,
                pr,
            });
        }
        let diff = read(&format!("{url}.diff"), "text/plain").await?;
        Ok((pr, String::from_utf8_lossy(&diff).into_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_prs_reads_only_well_formed_lines() {
        let body = "PR: pool/curl!28\r\n  PR: pool/libstdc++.x_y-z!7  \nPR: pool/../x!1\n\
                    PR: pool/a!\nsee PR: pool/b!2\nPR: pool/c!1234567890\nPR: pool/d!3 extra";
        let refs: Vec<String> = package_prs(body).iter().map(ToString::to_string).collect();
        assert_eq!(refs, ["pool/curl!28", "pool/libstdc++.x_y-z!7"]);
    }

    #[test]
    fn submodule_bumps_takes_the_new_commit_of_each_moved_submodule() {
        let old = "a".repeat(64);
        let new = "b".repeat(40);
        let diff = format!(
            "diff --git a/x b/x\n--- a/x\n+++ b/x\n-Subproject commit {old}\n+Subproject commit {new}\n\
             diff --git a/gone b/gone\n--- a/gone\n+++ /dev/null\n-Subproject commit {old}\n\
             diff --git a/bad b/bad\n+++ b/bad\n+Subproject commit NOTASHA\n\
             diff --git a/new b/new\nnew file mode 160000\n--- /dev/null\n+++ b/new\n+Subproject commit {old}\n"
        );
        assert_eq!(
            submodule_bumps(&diff),
            [
                SubmoduleBump {
                    path: "x".to_owned(),
                    commit: new
                },
                SubmoduleBump {
                    path: "new".to_owned(),
                    commit: old
                },
            ]
        );
    }
}
