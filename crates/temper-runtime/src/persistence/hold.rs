//! A tenant's write hold as a store keeps it, so a restarted server comes back
//! still held until the hold's lease ends (temper-server `state::write_holds`).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// One tenant's hold row. One per tenant: a renewal replaces it, a release
/// removes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TenantHoldRecord {
    /// The held tenant.
    pub tenant: String,
    /// Whose hold it is.
    pub key: String,
    /// The unbroken hold's name, kept by renewals.
    pub since: String,
    /// When the lease ends unless it is renewed.
    pub until: DateTime<Utc>,
    /// What a refused writer is told.
    pub reason: String,
}
