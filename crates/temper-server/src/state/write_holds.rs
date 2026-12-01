//! A hold on a tenant's writes: a lease its caller renews, with the reason
//! every refused writer is told.
//!
//! While a tenant is held, a write from outside the kernel is refused with
//! 503 `TenantHeld`, the hold's reason and a Retry-After (`odata::held_tenant`),
//! and its state timers and scheduled actions that fall due wait for the
//! release instead of firing; each then fires once, late. Reads go on. Work
//! the kernel started before the hold (a move's reactions, children and
//! module calls, and their answers) is let finish, so nothing is stranded in
//! a store about to be left; [`ServerState::write_hold`] counts what is still
//! in flight, so a caller that copies the tenant's records starts once that
//! is none.
//!
//! The hold is a lease: it is held while the clock is before its end, so it
//! lapses by itself when its caller stops renewing, and no caller that dies
//! leaves a tenant held. It lives in this process only: a restart ends it.
//! That fails open, which is safe for a caller that checks after copying that
//! nothing moved since it began.

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use temper_runtime::scheduler::sim_now;
use temper_runtime::tenant::TenantId;
use tokio::sync::Notify;

use super::ServerState;

/// The longest lease one call takes. Why 10 minutes: a caller renews before
/// each step of its work (a batch of a copy takes up to a minute), and a
/// tenant whose caller died stays held at most this long; a longer hold is
/// renewed.
pub const MAX_HOLD_LEASE: Duration = Duration::from_secs(600);

/// The longest reason a hold keeps: it is said to every refused writer.
pub const MAX_HOLD_REASON_CHARS: usize = 500;

/// One tenant's hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteHold {
    /// When the lease ends unless it is renewed.
    pub until: DateTime<Utc>,
    /// What a refused writer is told.
    pub reason: String,
}

/// The tenants held now, and a signal for whoever waits on a release.
#[derive(Debug, Default)]
pub struct WriteHolds {
    held: Mutex<BTreeMap<TenantId, WriteHold>>,
    released: Notify,
}

impl WriteHolds {
    /// `tenant`'s hold, if its lease has not ended. An ended one is dropped.
    pub fn get(&self, tenant: &TenantId) -> Option<WriteHold> {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let hold = held.get(tenant)?;
        if hold.until > sim_now() {
            return Some(hold.clone());
        }
        held.remove(tenant);
        None
    }

    /// Hold `tenant` for `lease` (at most [`MAX_HOLD_LEASE`]) from now, or
    /// renew its hold; the reason is replaced.
    pub fn hold(&self, tenant: &TenantId, lease: Duration, reason: &str) -> WriteHold {
        let lease = lease.min(MAX_HOLD_LEASE);
        let hold = WriteHold {
            until: sim_now()
                + chrono::Duration::from_std(lease).unwrap_or_else(|_| chrono::Duration::zero()),
            reason: reason.chars().take(MAX_HOLD_REASON_CHARS).collect(),
        };
        self.held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(tenant.clone(), hold.clone());
        hold
    }

    /// End `tenant`'s hold now, and wake whatever waits on it. Ending a hold
    /// that is not there does nothing.
    pub fn release(&self, tenant: &TenantId) {
        let removed = self
            .held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(tenant)
            .is_some();
        if removed {
            self.released.notify_waiters();
        }
    }
}

/// A tenant's hold as its caller sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoldStanding {
    /// The hold, if the tenant is held.
    pub hold: Option<WriteHold>,
    /// The kernel's follow-on work for the tenant still in flight in this
    /// process: moves committed before the hold whose reactions, children
    /// or module calls (and their answers) have not settled.
    pub settling: usize,
}

impl ServerState {
    /// Hold `tenant`'s writes for `lease`, or renew the hold.
    pub fn hold_writes(&self, tenant: &TenantId, lease: Duration, reason: &str) -> HoldStanding {
        let hold = self.write_holds.hold(tenant, lease, reason);
        tracing::info!(tenant = %tenant, until = %hold.until, "tenant writes held");
        HoldStanding {
            hold: Some(hold),
            settling: self.follow_ons_settling(tenant),
        }
    }

    /// End `tenant`'s hold: its writes are taken again, and the timers that
    /// fell due meanwhile fire.
    pub fn release_writes(&self, tenant: &TenantId) {
        self.write_holds.release(tenant);
        tracing::info!(tenant = %tenant, "tenant writes released");
    }

    /// `tenant`'s hold, and what is still settling.
    pub fn write_hold(&self, tenant: &TenantId) -> HoldStanding {
        HoldStanding {
            hold: self.write_holds.get(tenant),
            settling: self.follow_ons_settling(tenant),
        }
    }

    /// How many follow-on rows of `tenant`'s moves this process holds.
    fn follow_ons_settling(&self, tenant: &TenantId) -> usize {
        self.follow_ons_held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .filter(|row| row.tenant == tenant.as_str())
            .count()
    }
}
