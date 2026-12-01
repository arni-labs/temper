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

use chrono::{DateTime, SecondsFormat, Utc};
use temper_runtime::scheduler::{sim_now, sim_uuid};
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
    /// Whose hold it is: only the same key renews or releases it, so a caller
    /// whose hold lapsed cannot end another's that came after.
    pub key: String,
    /// This unbroken hold's name: `<id>:<when it began>`, the id new for
    /// each hold begun. Renewals keep it; a hold begun after a release, a
    /// lapse or a restart has another, so a caller that compares it knows
    /// whether the tenant was held without a gap since it last looked.
    pub since: String,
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

/// The lease's end from now, at most [`MAX_HOLD_LEASE`] away.
fn lease_end(lease: Duration) -> DateTime<Utc> {
    let lease = lease.min(MAX_HOLD_LEASE);
    sim_now() + chrono::Duration::from_std(lease).unwrap_or_else(|_| chrono::Duration::zero())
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

    /// Hold `tenant` under `key` for `lease` from now, or renew the hold
    /// `key` has; the reason is replaced. A hold under another key is
    /// left as it is and answered as the error.
    pub fn hold(
        &self,
        tenant: &TenantId,
        key: &str,
        lease: Duration,
        reason: &str,
    ) -> Result<WriteHold, WriteHold> {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let now = sim_now();
        let unbroken = match held.get(tenant) {
            Some(other) if other.until > now && other.key != key => return Err(other.clone()),
            Some(own) if own.until > now => Some(own.since.clone()),
            _ => None,
        };
        let hold = WriteHold {
            key: key.to_string(),
            since: unbroken.unwrap_or_else(|| {
                format!(
                    "{}:{}",
                    sim_uuid(),
                    now.to_rfc3339_opts(SecondsFormat::Millis, true)
                )
            }),
            until: lease_end(lease),
            reason: reason.chars().take(MAX_HOLD_REASON_CHARS).collect(),
        };
        held.insert(tenant.clone(), hold.clone());
        Ok(hold)
    }

    /// End `tenant`'s hold under `key` now, and wake whatever waits on it.
    /// Ending a hold that is not there does nothing; a hold under another
    /// key is left as it is and answered as the error.
    pub fn release(&self, tenant: &TenantId, key: &str) -> Result<(), WriteHold> {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        match held.get(tenant) {
            Some(other) if other.until > sim_now() && other.key != key => Err(other.clone()),
            Some(_) => {
                held.remove(tenant);
                drop(held);
                self.released.notify_waiters();
                Ok(())
            }
            None => Ok(()),
        }
    }

    /// Wait until `tenant` is not held: released, or its lease ended.
    pub(crate) async fn wait_released(&self, tenant: &TenantId) {
        loop {
            // Listen before reading the hold, so a release in between is not
            // missed.
            let released = self.released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            let Some(hold) = self.get(tenant) else {
                return;
            };
            let left = (hold.until - sim_now()).to_std().unwrap_or_default();
            tokio::select! {
                _ = tokio::time::sleep(left) => {} // determinism-ok: a lease's end on the timer clock
                _ = released => {}
            }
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
    /// Hold `tenant`'s writes under `key` for `lease`, or renew `key`'s
    /// hold. Err: another key holds it, as that hold stands.
    pub fn hold_writes(
        &self,
        tenant: &TenantId,
        key: &str,
        lease: Duration,
        reason: &str,
    ) -> Result<HoldStanding, HoldStanding> {
        let standing = |hold| HoldStanding {
            hold: Some(hold),
            settling: self.follow_ons_settling(tenant),
        };
        let hold = self
            .write_holds
            .hold(tenant, key, lease, reason)
            .map_err(standing)?;
        tracing::info!(tenant = %tenant, until = %hold.until, "tenant writes held");
        Ok(standing(hold))
    }

    /// End `key`'s hold on `tenant`: its writes are taken again, and the
    /// timers that fell due meanwhile fire. Err: another key holds it, as
    /// that hold stands.
    pub fn release_writes(&self, tenant: &TenantId, key: &str) -> Result<(), HoldStanding> {
        self.write_holds
            .release(tenant, key)
            .map_err(|hold| HoldStanding {
                hold: Some(hold),
                settling: self.follow_ons_settling(tenant),
            })?;
        tracing::info!(tenant = %tenant, "tenant writes released");
        Ok(())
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
