//! What an attach that is cancelled or dropped leaves consistent: the remote
//! locks of a host not attached yet, and the in-process claims of the call.

use std::collections::HashSet;

use mtui_hosts::Target;
use mtui_testreport::{Unattached, UnattachedHosts};

use crate::session::Session;

/// A host being attached. Once [`armed`](Self::arm), dropping it hands the
/// target to the report, whose teardown releases what was written.
pub(crate) struct Attaching {
    host: Option<Unattached>,
    kept: UnattachedHosts,
    armed: bool,
}

impl Attaching {
    /// `pool` tells whether the attach takes the remote pool claim.
    pub(crate) fn new(target: Target, pool: bool, kept: &UnattachedHosts) -> Self {
        Self {
            host: Some(Unattached { target, pool }),
            kept: kept.clone(),
            armed: false,
        }
    }

    /// Takes back a host an earlier attach left.
    pub(crate) fn resume(host: Unattached, kept: &UnattachedHosts) -> Self {
        Self {
            host: Some(host),
            kept: kept.clone(),
            armed: true,
        }
    }

    pub(crate) fn target(&mut self) -> &mut Target {
        &mut self.host.as_mut().expect("held until attached").target
    }

    /// Takes over what an earlier attach left on the host, or answers `false`.
    /// The earlier target goes first: while it is on record, the operation
    /// lock is refused as another template's.
    pub(crate) fn take_over(&mut self) -> bool {
        let host = self.host.as_mut().expect("held until attached");
        let Some(mut earlier) = self.kept.remove(host.target.hostname()) else {
            return false;
        };
        host.target.inherit_unwritten(&mut earlier.target);
        host.pool |= earlier.pool;
        self.armed = true;
        true
    }

    /// Call before the first remote lock is written.
    pub(crate) fn arm(&mut self) {
        self.armed = true;
    }

    /// Call when no remote lock was taken after all.
    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }

    /// Releases the remote locks and disconnects; a host that kept one stays
    /// with the report. Returns whether none was kept.
    pub(crate) async fn release(&mut self) -> bool {
        let host = self.host.as_mut().expect("held until attached");
        self.armed = !host.release().await;
        !self.armed
    }

    /// The finished target, for the group to take over.
    pub(crate) fn attached(mut self) -> Target {
        self.host.take().expect("held until attached").target
    }
}

impl Drop for Attaching {
    fn drop(&mut self) {
        if self.armed
            && let Some(host) = self.host.take()
        {
            self.kept.push(host);
        }
    }
}

/// The span of one attaching call. However it ends, the hosts it claimed
/// in-process and did not attach are free again, so no later draw takes such
/// a slot for served.
pub(crate) struct ClaimScope<'a> {
    pub(crate) session: &'a mut Session,
    held_before: HashSet<String>,
}

impl<'a> ClaimScope<'a> {
    pub(crate) fn new(session: &'a mut Session) -> Self {
        let held_before = held(session).into_iter().collect();
        Self {
            session,
            held_before,
        }
    }
}

impl Drop for ClaimScope<'_> {
    fn drop(&mut self) {
        let claimed = held(self.session);
        let base = self.session.metadata_mut().base_mut();
        let (Some(arbiter), Some(owner)) = (base.arbiter, base.owner.as_ref()) else {
            return;
        };
        for host in claimed {
            if !self.held_before.contains(&host) && !base.targets.contains(&host) {
                base.pool_claims.remove(&host);
                base.pool_slots.remove(&host);
                arbiter.release(&host, owner);
            }
        }
    }
}

/// The hosts the active report holds in-process.
fn held(session: &Session) -> Vec<String> {
    let base = session.metadata().base();
    match (base.arbiter, base.owner.as_ref()) {
        (Some(arbiter), Some(owner)) => arbiter.held_by(owner),
        _ => Vec::new(),
    }
}
