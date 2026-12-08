//! zypper's documented exit codes, by their `zypper(8)` names.

pub const ZYPPER_EXIT_ERR_ZYPP: i32 = 4;
pub const ZYPPER_EXIT_ERR_PRIVILEGES: i32 = 5;
/// Another process holds the ZYpp lock.
pub const ZYPPER_EXIT_ZYPP_LOCKED: i32 = 7;
pub const ZYPPER_EXIT_ERR_COMMIT: i32 = 8;
pub const ZYPPER_EXIT_INF_UPDATE_NEEDED: i32 = 100;
pub const ZYPPER_EXIT_INF_SEC_UPDATE_NEEDED: i32 = 101;
pub const ZYPPER_EXIT_INF_REBOOT_NEEDED: i32 = 102;
pub const ZYPPER_EXIT_INF_RESTART_NEEDED: i32 = 103;
pub const ZYPPER_EXIT_INF_CAP_NOT_FOUND: i32 = 104;
pub const ZYPPER_EXIT_INF_REPO_SKIPPED: i32 = 106;
pub const ZYPPER_EXIT_INF_RPM_SCRIPT_FAILED: i32 = 107;
