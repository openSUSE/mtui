//! The host-layer error hierarchy.
//!
//! Lives in `mtui-hosts` so the foundation crate stays I/O-free. Authentication is
//! public-key only, so **no** variant describes a password fallback. The enum is
//! `#[non_exhaustive]` and deliberately standalone, like `mtui-datasources`'s enums,
//! rather than folded into `mtui-types::Error` via `#[from]`.

use mtui_types::sanitize::{MESSAGE_LIMIT, QUOTE_LIMIT, one_line, quoted};
use thiserror::Error;

/// Convenience alias for `Result<T, `[`HostError`]`>`.
pub type Result<T> = std::result::Result<T, HostError>;

/// Errors produced by the host connection layer.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum HostError {
    /// The TCP connect / SSH handshake failed (unreachable host, banner/auth timeout, or
    /// a general SSH-level failure).
    #[error("no valid connection to {host}: {reason}")]
    Connect {
        /// The host that could not be reached.
        host: String,
        /// A human-readable reason (transport/OS message).
        reason: String,
    },

    /// Public-key authentication or host-key verification was rejected.
    ///
    /// MTUI is pubkey-only by design — there is no password fallback, so the
    /// only fix is working SSH key auth to the target.
    #[error(
        "authentication failed on {host}: SSH key authentication did not succeed \
         (set up working SSH key auth, verify with \"ssh root@{host}\")"
    )]
    Auth {
        /// The host that rejected authentication.
        host: String,
    },

    /// A remote command timed out with no output within the timeout window.
    #[error("command timed out: {command:?}")]
    Timeout {
        /// The command that timed out.
        command: String,
    },

    /// The reconnect loop exhausted its retries.
    #[error("failed to reconnect to {host}")]
    ReconnectFailed {
        /// The host that could not be reconnected.
        host: String,
    },

    /// A reboot command could not be handed to the host at all.
    ///
    /// Distinct from [`ReconnectFailed`](Self::ReconnectFailed): the host is still
    /// **reachable**, since `fire_and_forget` drops the local link only after channel
    /// open *and* `exec` succeed, so the follow-up reconnect would succeed trivially and
    /// a reboot that never left the client would read as successful.
    #[error("failed to dispatch the reboot to {host}: {reason}")]
    RebootNotDispatched {
        /// The host the reboot never reached.
        host: String,
        /// What went wrong, rendered from the underlying transport error.
        reason: String,
    },

    /// The host answered after its reboot with an unchanged boot id.
    ///
    /// `/proc/sys/kernel/random/boot_id` is regenerated on every boot, so an unchanged
    /// value means the reboot was silently ignored (a masked `rebootmgr`, a systemd
    /// inhibitor, a polkit denial), leaving a transactional host's new snapshot
    /// **un-activated**.
    #[error("{host} did not reboot: its boot id is unchanged")]
    RebootDidNotHappen {
        /// The host that never went down.
        host: String,
    },

    /// A channel/transport-level SSH error occurred while running a command
    /// (channel open/exec failure, unexpected EOF, protocol error).
    ///
    /// The message shows `reason` as [`Sftp`](Self::Sftp) does.
    #[error("transport error on {host}: {}", one_line(.reason, Some(MESSAGE_LIMIT)))]
    Transport {
        /// The host the error occurred on.
        host: String,
        /// A human-readable reason (transport/protocol message).
        reason: String,
    },

    /// An SFTP operation failed (open/put/get/listdir/remove).
    ///
    /// The message shows `reason` as one line cut at [`MESSAGE_LIMIT`]
    /// characters; the field keeps it whole.
    #[error("sftp error on {host}: {}", one_line(.reason, Some(MESSAGE_LIMIT)))]
    Sftp {
        /// The host the error occurred on.
        host: String,
        /// A human-readable reason (SFTP status / I/O message); a status
        /// carries the text the host's server sent.
        reason: String,
    },

    /// An SFTP request exceeded its per-request timeout (russh-sftp's `Error::Timeout`,
    /// derived from `connect_timeout`; see
    /// [`SshConnection`](crate::connection::SshConnection)).
    ///
    /// Distinct from [`Sftp`](Self::Sftp)/[`Transport`](Self::Transport) because a
    /// timed-out exclusive create may have landed server-side: the lock protocol matches
    /// on this variant to re-read and adopt the file.
    #[error("sftp request timed out on {host}: {}", one_line(.path, Some(MESSAGE_LIMIT)))]
    SftpTimeout {
        /// The host the request timed out against.
        host: String,
        /// The remote path the timed-out request targeted.
        path: String,
    },

    /// An SFTP operation referenced a path that does not exist
    /// (`SSH_FX_NO_SUCH_FILE`).
    ///
    /// Distinct from the catch-all [`Sftp`](Self::Sftp) because the host-system
    /// parser branches on "not found": no `/etc/products.d` means "not a SUSE
    /// host", no `/etc/os-release` means "fall back to RHEL", and a missing
    /// product file behind `baseproduct` means "dangling symlink".
    #[error("sftp path not found on {host}: {}", one_line(.path, Some(MESSAGE_LIMIT)))]
    SftpNotFound {
        /// The host the error occurred on.
        host: String,
        /// The remote path that did not exist.
        path: String,
    },

    /// The host accepted SSH, but its products or root mode could not be read,
    /// and the link was still open after the last try — raised by
    /// [`Target::connect`](crate::Target::connect) with that try's error.
    #[error(transparent)]
    ProductsUnreadable(Box<HostError>),

    /// An SFTP readlink was refused with `SSH_FX_BAD_MESSAGE`, as OpenSSH
    /// answers one on a path that exists but is not a symlink.
    ///
    /// Distinct from the catch-all [`Sftp`](Self::Sftp) because the host-system
    /// parser handles such a `baseproduct` like a missing one.
    #[error("sftp path is not a symlink on {host}: {}", one_line(.path, Some(MESSAGE_LIMIT)))]
    SftpNotALink {
        /// The host the error occurred on.
        host: String,
        /// The remote path that is not a symlink.
        path: String,
    },

    /// A host requested from a group is not a member of it — raised by
    /// `HostsGroup::select`.
    #[error("host {host} is not connected")]
    NotConnected {
        /// The host that is not a member of the group.
        host: String,
    },

    /// An exclusive SFTP create ([`Connection::sftp_write`] with
    /// `exclusive = true`) lost the race: the remote file already exists.
    ///
    /// The lock protocol matches on this variant to reconcile a concurrent
    /// claim rather than clobbering the winner.
    ///
    /// [`Connection::sftp_write`]: crate::Connection::sftp_write
    #[error("path already exists on {host}: {path}")]
    AlreadyExists {
        /// The host the error occurred on.
        host: String,
        /// The remote path that already existed.
        path: String,
    },

    /// An exclusive SFTP create ([`Connection::sftp_write`] with
    /// `exclusive = true`) made the file, but writing or closing it failed, so
    /// the file may be there empty, in part or whole.
    ///
    /// Only this variant proves that the failing call created the file.
    ///
    /// [`Connection::sftp_write`]: crate::Connection::sftp_write
    #[error("sftp error on {host}: writing {path} failed: {}{left}", one_line(.reason, Some(MESSAGE_LIMIT)))]
    CreatedNotWritten {
        /// The host the error occurred on.
        host: String,
        /// The remote path that was created.
        path: String,
        /// Why the write failed.
        reason: String,
        /// Ready to display after the reason: that the file may still be there
        /// and how to remove it, or empty.
        left: String,
    },

    /// A remote target is locked by another owner and the lock could not be
    /// acquired (or force-released). The message is `TargetLock::locked_by_msg`.
    #[error("{0}")]
    TargetLocked(String),

    /// A remote lock file exists but is empty or unparseable, so the host is
    /// neither free nor held by a known owner. Never treated as free.
    #[error("{host}: lock file {path} is invalid (empty or unparseable); {remedy}")]
    InvalidLockFile {
        /// The host the lock file is on.
        host: String,
        /// The remote path of the invalid lock file.
        path: String,
        /// How to clear it, ready to display.
        remedy: String,
    },

    /// The group operation lock could not be taken on one or more hosts:
    /// another owner holds it, its state was unreadable, or the lockfile could
    /// not be written.
    ///
    /// Raised by [`HostsGroup::update_lock`](crate::HostsGroup) *after* it has
    /// tried to release the locks it did take, so a workflow aborts before
    /// running against a fleet it does not fully own.
    #[error("Hosts locked: {}{}", join_lock_refusals(.refused), unreleased_clause(.unreleased))]
    HostsLocked {
        /// One [`LockRefusal`] per host, in the order of their rendered lines.
        refused: Vec<LockRefusal>,
        /// `(host, reason)` for each host left holding this call's lock because
        /// the release failed, in host order.
        unreleased: Vec<(String, String)>,
    },

    /// No installer "doer" is defined for the given product release.
    ///
    /// Raised by an install [`Operation`](crate::Operation), which logs and
    /// returns before touching any locks.
    #[error("Missing Installer for {}", one_line(.release, Some(QUOTE_LIMIT)))]
    MissingInstaller {
        /// The product release with no configured installer.
        release: String,
    },

    /// No uninstaller "doer" is defined for the given product release.
    ///
    /// Raised by an uninstall [`Operation`](crate::Operation) under the
    /// same early-return contract as [`MissingInstaller`](Self::MissingInstaller).
    #[error("Missing Uninstaller for {}", one_line(.release, Some(QUOTE_LIMIT)))]
    MissingUninstaller {
        /// The product release with no configured uninstaller.
        release: String,
    },

    /// No preparer "doer" is defined for the given product release.
    #[error("Missing Preparer for {}", one_line(.release, Some(QUOTE_LIMIT)))]
    MissingPreparer {
        /// The product release with no configured preparer.
        release: String,
    },

    /// No updater "doer" is defined for the given product release.
    #[error("Missing Updater for {}", one_line(.release, Some(QUOTE_LIMIT)))]
    MissingUpdater {
        /// The product release with no configured updater.
        release: String,
    },

    /// No downgrader "doer" is defined for the given product release.
    #[error("Missing Downgrader for {}", one_line(.release, Some(QUOTE_LIMIT)))]
    MissingDowngrader {
        /// The product release with no configured downgrader.
        release: String,
    },

    /// No update-workflow [`PlanProvider`](crate::PlanProvider) has been wired into the
    /// [`HostsGroup`](crate::HostsGroup) (it is injected by `mtui-testreport`'s
    /// `perform_install` / `perform_uninstall`).
    ///
    /// [`Operation::run`](crate::Operation::run) must *return* it, never log and carry
    /// on: swallowing it would make install/uninstall run nothing while reporting
    /// success.
    #[error("no update-workflow provider wired into the host group")]
    NoPlanProvider,

    /// An SFTP folder download returned an entry name that is not a single
    /// ordinary path component (contains a separator, is `.`/`..`, is absolute,
    /// or carries a control byte).
    ///
    /// The peer controls entry names, so concatenating one verbatim into a
    /// local path is a path-traversal hole. The first [`MESSAGE_LIMIT`]
    /// characters of the crafted name are shown, escaped as `{:?}` escapes
    /// them, and no local path is echoed, so the diagnostic cannot leak the
    /// attacker-chosen target.
    #[error("unsafe SFTP entry name from {host}: {}", quoted(.name, MESSAGE_LIMIT))]
    UnsafeSftpName {
        /// The host that supplied the entry name.
        host: String,
        /// The rejected (attacker-controlled) entry name.
        name: String,
    },

    /// An upload was refused before any byte was staged because the server or
    /// the destination's ancestry cannot guarantee a safe, atomic publication.
    ///
    /// There is deliberately no weaker fallback: the destination is left as it
    /// was.
    #[error("upload to {path} refused on {host}: {reason}")]
    UploadRefused {
        /// The host that refused.
        host: String,
        /// The destination the caller asked for.
        path: String,
        /// The specific policy that failed.
        reason: UploadRefusal,
    },

    /// An upload failed with a definite outcome: the destination was not
    /// replaced.
    ///
    /// `reason` is built as one clean line: each SFTP error in it is cut at
    /// [`QUOTE_LIMIT`] characters, the staging left behind is cleaned but not cut.
    #[error("upload to {path} failed on {host}: {reason}")]
    UploadFailed {
        /// The host the upload targeted.
        host: String,
        /// The destination the caller asked for.
        path: String,
        /// What failed, including degraded cleanup.
        reason: String,
    },

    /// The publishing rename was dispatched but its outcome is unknown (timeout
    /// or lost link), so the destination may or may not hold the new content.
    ///
    /// Never retried automatically: a second attempt cannot tell a lost reply
    /// from a lost request.
    #[error("upload to {path} on {host} may or may not have been published: {reason}")]
    UploadIndeterminate {
        /// The host the upload targeted.
        host: String,
        /// The destination the caller asked for.
        path: String,
        /// The transport failure that hid the outcome, as one clean line cut at
        /// [`QUOTE_LIMIT`] characters, and the staging that may remain.
        reason: String,
    },
}

/// One host the group operation lock could not be taken on (see
/// [`HostError::HostsLocked`]); renders as `host: reason`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{host}: {reason}")]
#[non_exhaustive]
pub struct LockRefusal {
    /// The host the lock was not taken on.
    pub host: String,
    /// Why: who holds it and since when, or the error that kept it unread or
    /// unwritten.
    pub reason: String,
}

fn join_lock_refusals(refusals: &[LockRefusal]) -> String {
    refusals
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

/// The clause naming the hosts whose lock did not release, empty for none.
pub(crate) fn unreleased_clause(unreleased: &[(String, String)]) -> String {
    if unreleased.is_empty() {
        return String::new();
    }
    let hosts: Vec<String> = unreleased
        .iter()
        .map(|(host, reason)| format!("{host}: {reason}"))
        .collect();
    format!(
        "; the operation lock did not release on {} (check with `list_locks` and retry \
         `unlock -t <host>` once the host is reachable)",
        hosts.join("; ")
    )
}

/// Why an upload was refused (see [`HostError::UploadRefused`]).
///
/// A `dir` is built cleaned but not cut, for display only.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum UploadRefusal {
    /// The SFTP server does not advertise `posix-rename@openssh.com` version 1,
    /// the only publication primitive that replaces a destination atomically.
    #[error("the SFTP server does not offer posix-rename@openssh.com")]
    PosixRenameUnavailable,

    /// The destination is not an absolute or relative path of plain components
    /// ending in a file name.
    #[error("unsupported destination path: {0}")]
    BadPath(String),

    /// The upload login's numeric user id could not be established.
    #[error("cannot determine the remote user id: {0}")]
    UnknownUser(String),

    /// A directory on the way to the destination is a symlink or not a
    /// directory.
    #[error("{dir} is not a plain directory")]
    NotDirectory {
        /// The offending ancestor.
        dir: String,
    },

    /// The server reported no owner or mode for an ancestor, so it cannot be
    /// judged.
    #[error("{dir} has no ownership or mode attributes")]
    MissingAttributes {
        /// The ancestor that could not be judged.
        dir: String,
    },

    /// An ancestor belongs to neither root nor the upload user.
    #[error("{dir} is owned by uid {owner}, not root or the upload user (uid {uid})")]
    ForeignOwner {
        /// The offending ancestor.
        dir: String,
        /// Its owner.
        owner: u32,
        /// The upload user.
        uid: u32,
    },

    /// An ancestor can be modified by other users and is not sticky.
    #[error("{dir} is group- or world-writable without the sticky bit (mode {mode:04o})")]
    WritableNotSticky {
        /// The offending ancestor.
        dir: String,
        /// Its permission bits.
        mode: u32,
    },
}

impl HostError {
    /// The "no doer for this release" error of `role`, one of the role strings
    /// the workflow tables are keyed by (`"installer"`, `"uninstaller"`,
    /// `"updater"`, `"preparer"`, `"downgrader"`). An unrecognised role reports
    /// the installer's, the role the install-family templates dispatch first.
    #[must_use]
    pub fn missing_for(role: &str, release: impl Into<String>) -> Self {
        let release = release.into();
        match role {
            "uninstaller" => Self::MissingUninstaller { release },
            "updater" => Self::MissingUpdater { release },
            "preparer" => Self::MissingPreparer { release },
            "downgrader" => Self::MissingDowngrader { release },
            _ => Self::MissingInstaller { release },
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn missing_for_maps_each_role_to_its_error() {
        for (role, shown) in [
            ("installer", "Missing Installer for r"),
            ("uninstaller", "Missing Uninstaller for r"),
            ("updater", "Missing Updater for r"),
            ("preparer", "Missing Preparer for r"),
            ("downgrader", "Missing Downgrader for r"),
            ("anything else", "Missing Installer for r"),
        ] {
            assert_eq!(super::HostError::missing_for(role, "r").to_string(), shown);
        }
    }

    use super::*;

    #[test]
    fn a_missing_doer_shows_a_hostile_release_as_one_bounded_line() {
        let release = mtui_types::fixtures::hostile_field("1");
        let shown = mtui_types::fixtures::hostile_field_shown("1");
        for (role, name) in [
            ("installer", "Installer"),
            ("uninstaller", "Uninstaller"),
            ("updater", "Updater"),
            ("preparer", "Preparer"),
            ("downgrader", "Downgrader"),
        ] {
            assert_eq!(
                HostError::missing_for(role, &release).to_string(),
                format!("Missing {name} for {shown}")
            );
        }
    }

    #[test]
    fn an_sftp_path_error_shows_a_hostile_path_as_one_bounded_line() {
        let (host, path) = (
            "h1".to_owned(),
            format!("/d/a\u{1b}[2J\nh9: ok{}", "x".repeat(400)),
        );
        let shown = format!("/d/a h9: ok{}…[truncated]", "x".repeat(289));
        assert_eq!(
            HostError::SftpNotFound {
                host: host.clone(),
                path: path.clone()
            }
            .to_string(),
            format!("sftp path not found on h1: {shown}")
        );
        assert_eq!(
            HostError::SftpNotALink {
                host: host.clone(),
                path: path.clone()
            }
            .to_string(),
            format!("sftp path is not a symlink on h1: {shown}")
        );
        assert_eq!(
            HostError::SftpTimeout { host, path }.to_string(),
            format!("sftp request timed out on h1: {shown}")
        );
    }

    #[test]
    fn an_sftp_or_transport_error_shows_a_hostile_reason_as_one_bounded_line() {
        // A line break, CSI, OSC, C1 CSI and a bidi override.
        let hostile = "a\nb\u{1b}[2Jc\u{1b}]52;c;AAAA\u{7}d\u{9b}31me\u{202e}f";
        for (reason, shown) in [
            (
                format!("{hostile}{}", "x".repeat(293)),
                format!("a bcdef{}", "x".repeat(293)),
            ),
            (
                format!("{hostile}{}", "x".repeat(294)),
                format!("a bcdef{}…[truncated]", "x".repeat(293)),
            ),
            (
                "Permission denied: Permission denied".to_owned(),
                "Permission denied: Permission denied".to_owned(),
            ),
        ] {
            let err = HostError::Sftp {
                host: "h1".to_owned(),
                reason: reason.clone(),
            };
            assert_eq!(err.to_string(), format!("sftp error on h1: {shown}"));
            let err = HostError::Transport {
                host: "h1".to_owned(),
                reason: reason.clone(),
            };
            assert_eq!(err.to_string(), format!("transport error on h1: {shown}"));
            let err = HostError::CreatedNotWritten {
                host: "h1".to_owned(),
                path: "/f".to_owned(),
                reason,
                left: "; left".to_owned(),
            };
            assert_eq!(
                err.to_string(),
                format!("sftp error on h1: writing /f failed: {shown}; left")
            );
        }
    }

    #[test]
    fn timeout_display_shows_quoted_command() {
        let err = HostError::Timeout {
            command: "zypper -n patch".to_owned(),
        };
        assert_eq!(err.to_string(), "command timed out: \"zypper -n patch\"");
    }

    #[test]
    fn reconnect_failed_display_names_host() {
        let err = HostError::ReconnectFailed {
            host: "host.example".to_owned(),
        };
        assert_eq!(err.to_string(), "failed to reconnect to host.example");
    }

    #[test]
    fn auth_display_is_pubkey_only_guidance() {
        let err = HostError::Auth {
            host: "h1".to_owned(),
        };
        let msg = err.to_string();
        assert!(msg.contains("authentication failed on h1"));
        assert!(msg.contains("ssh root@h1"));
    }

    #[test]
    fn connect_display_includes_host_and_reason() {
        let err = HostError::Connect {
            host: "h2".to_owned(),
            reason: "connection refused".to_owned(),
        };
        assert_eq!(
            err.to_string(),
            "no valid connection to h2: connection refused"
        );
    }

    #[test]
    fn missing_installer_display_format() {
        let err = HostError::MissingInstaller {
            release: "opensuse-15.4".to_owned(),
        };
        assert_eq!(err.to_string(), "Missing Installer for opensuse-15.4");
    }

    #[test]
    fn missing_uninstaller_display_format() {
        let err = HostError::MissingUninstaller {
            release: "opensuse-15.4".to_owned(),
        };
        assert_eq!(err.to_string(), "Missing Uninstaller for opensuse-15.4");
    }

    #[test]
    fn missing_preparer_display_format() {
        let err = HostError::MissingPreparer {
            release: "opensuse-15.4".to_owned(),
        };
        assert_eq!(err.to_string(), "Missing Preparer for opensuse-15.4");
    }

    #[test]
    fn missing_updater_display_format() {
        let err = HostError::MissingUpdater {
            release: "opensuse-15.4".to_owned(),
        };
        assert_eq!(err.to_string(), "Missing Updater for opensuse-15.4");
    }

    #[test]
    fn missing_downgrader_display_format() {
        let err = HostError::MissingDowngrader {
            release: "opensuse-15.4".to_owned(),
        };
        assert_eq!(err.to_string(), "Missing Downgrader for opensuse-15.4");
    }
}
