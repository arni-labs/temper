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
//! leaves a tenant held. It is kept with the tenant's data (one row per
//! tenant, written before the hold or release takes effect here), so a
//! restarted server is still held, under the same `since`, until the lease
//! ends: the boot reads the row before it serves the tenant
//! ([`ServerState::restore_write_hold`]). A lease that ended while the server
//! was down is over, and the next hold is a new one.

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use temper_runtime::persistence::TenantHoldRecord;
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
    /// One hold or release at a time, so the stored row and `held` change in
    /// the same order.
    turn: tokio::sync::Mutex<()>,
}

/// Why a hold or release changed nothing.
#[derive(Debug)]
pub enum HoldRefused {
    /// Another key holds the tenant, as that hold stands.
    HeldByAnother(HoldStanding),
    /// The hold's row could not be written, so the hold was not taken (or
    /// not ended): a hold this server could forget on a restart is no hold.
    NotSaved(String),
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

    /// The hold `key` takes on `tenant` for `lease` from now: a new one, or
    /// a renewal of the hold `key` has, which keeps its `since`; the reason
    /// is replaced. A hold under another key is answered as the error.
    /// Nothing changes until [`Self::set`].
    fn next_hold(
        &self,
        tenant: &TenantId,
        key: &str,
        lease: Duration,
        reason: &str,
    ) -> Result<WriteHold, WriteHold> {
        let held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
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
        Ok(hold)
    }

    /// Make `hold` `tenant`'s hold here.
    fn set(&self, tenant: &TenantId, hold: WriteHold) {
        self.held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(tenant.clone(), hold);
    }

    /// Err when another key holds `tenant` now, as that hold stands.
    fn releasable(&self, tenant: &TenantId, key: &str) -> Result<(), WriteHold> {
        match self.get(tenant) {
            Some(other) if other.key != key => Err(other),
            _ => Ok(()),
        }
    }

    /// End `tenant`'s hold here, and wake whatever waits on it.
    fn remove(&self, tenant: &TenantId) {
        self.held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(tenant);
        self.released.notify_waiters();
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

/// The longest wait between boot reads of a hold row that would not read.
const LAST_RESTORE_WAIT: Duration = Duration::from_secs(30);

impl ServerState {
    /// Hold `tenant`'s writes under `key` for `lease`, or renew `key`'s
    /// hold. The row is written first: a hold that could not be kept is not
    /// taken.
    pub async fn hold_writes(
        &self,
        tenant: &TenantId,
        key: &str,
        lease: Duration,
        reason: &str,
    ) -> Result<HoldStanding, HoldRefused> {
        let _turn = self.write_holds.turn.lock().await;
        let hold = self
            .write_holds
            .next_hold(tenant, key, lease, reason)
            .map_err(|other| HoldRefused::HeldByAnother(self.standing(tenant, Some(other))))?;
        if let Some((store, _)) = self.event_journal() {
            let row = TenantHoldRecord {
                tenant: tenant.as_str().to_string(),
                key: hold.key.clone(),
                since: hold.since.clone(),
                until: hold.until,
                reason: hold.reason.clone(),
            };
            store.put_tenant_hold(&row).await.map_err(|error| {
                tracing::error!(tenant = %tenant, %error, "tenant hold row not written; not held");
                HoldRefused::NotSaved(error.to_string())
            })?;
        }
        tracing::info!(tenant = %tenant, until = %hold.until, since = %hold.since, "tenant writes held");
        self.write_holds.set(tenant, hold.clone());
        Ok(self.standing(tenant, Some(hold)))
    }

    /// End `key`'s hold on `tenant`: its writes are taken again, and the
    /// timers that fell due meanwhile fire. The row is removed first: a
    /// release that could not remove it changes nothing.
    pub async fn release_writes(&self, tenant: &TenantId, key: &str) -> Result<(), HoldRefused> {
        let _turn = self.write_holds.turn.lock().await;
        self.write_holds
            .releasable(tenant, key)
            .map_err(|other| HoldRefused::HeldByAnother(self.standing(tenant, Some(other))))?;
        if let Some((store, _)) = self.event_journal() {
            store
                .delete_tenant_hold(tenant.as_str())
                .await
                .map_err(|error| {
                    tracing::error!(tenant = %tenant, %error, "tenant hold row not removed; still held");
                    HoldRefused::NotSaved(error.to_string())
                })?;
        }
        self.write_holds.remove(tenant);
        tracing::info!(tenant = %tenant, "tenant writes released");
        Ok(())
    }

    /// Take up again the hold `tenant`'s row keeps, if its lease has not
    /// ended; a row whose lease ended is removed, so the next hold is a new
    /// one. Called at boot before the tenant is served. Err: the row could
    /// not be read.
    pub(crate) async fn restore_write_hold(&self, tenant: &TenantId) -> Result<(), String> {
        let Some((store, _)) = self.event_journal() else {
            return Ok(());
        };
        let Some(row) = store
            .load_tenant_hold(tenant.as_str())
            .await
            .map_err(|error| error.to_string())?
        else {
            return Ok(());
        };
        if row.until <= sim_now() {
            tracing::info!(tenant = %tenant, until = %row.until, "tenant hold lapsed while down; not held");
            if let Err(error) = store.delete_tenant_hold(tenant.as_str()).await {
                tracing::warn!(tenant = %tenant, %error, "lapsed tenant hold row not removed");
            }
            return Ok(());
        }
        tracing::info!(tenant = %tenant, until = %row.until, since = %row.since, "tenant writes still held after restart");
        self.write_holds.set(
            tenant,
            WriteHold {
                key: row.key,
                since: row.since,
                until: row.until,
                reason: row.reason,
            },
        );
        Ok(())
    }

    /// [`Self::restore_write_hold`] for every tenant this server serves at
    /// boot, each tried until its row reads: a tenant served before its hold
    /// is known could take a write the hold refuses.
    pub(crate) async fn restore_write_holds(&self) {
        let tenants: Vec<TenantId> = self
            .registry
            .read()
            .expect("registry lock poisoned")
            .tenant_ids()
            .into_iter()
            .cloned()
            .collect();
        for tenant in tenants {
            let mut wait = Duration::from_millis(250);
            while let Err(error) = self.restore_write_hold(&tenant).await {
                tracing::error!(tenant = %tenant, %error, retry_in_ms = wait.as_millis() as u64,
                    "tenant hold row not readable at boot; retrying before serving");
                tokio::time::sleep(wait).await; // determinism-ok: retry backoff
                wait = (wait * 2).min(LAST_RESTORE_WAIT);
            }
        }
    }

    fn standing(&self, tenant: &TenantId, hold: Option<WriteHold>) -> HoldStanding {
        HoldStanding {
            hold,
            settling: self.follow_ons_settling(tenant),
        }
    }

    /// `tenant`'s hold, and what is still settling.
    pub fn write_hold(&self, tenant: &TenantId) -> HoldStanding {
        self.standing(tenant, self.write_holds.get(tenant))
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
