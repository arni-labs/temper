//! A tenant's write hold, kept with its data so a restarted server comes back
//! still held until the lease ends.

use chrono::{DateTime, SecondsFormat, Utc};
use temper_runtime::persistence::{PersistenceError, TenantHoldRecord, storage_error};

use crate::PostgresEventStore;

impl PostgresEventStore {
    /// Write `hold` as its tenant's one hold row, replacing the one there.
    pub(crate) async fn put_tenant_hold_row(
        &self,
        hold: &TenantHoldRecord,
    ) -> Result<(), PersistenceError> {
        crate::dbm::postgres_query!(
            &self.schema,
            "INSERT INTO {schema}tenant_holds (tenant, hold_key, since, until, reason) \
             VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT (tenant) DO UPDATE SET \
                 hold_key = EXCLUDED.hold_key, since = EXCLUDED.since, \
                 until = EXCLUDED.until, reason = EXCLUDED.reason",
        )
        .bind(&hold.tenant)
        .bind(&hold.key)
        .bind(&hold.since)
        .bind(hold.until.to_rfc3339_opts(SecondsFormat::Millis, true))
        .bind(&hold.reason)
        .execute(self.pool())
        .await
        .map_err(storage_error)?;
        Ok(())
    }

    /// Remove `tenant`'s hold row, if it has one.
    pub(crate) async fn delete_tenant_hold_row(
        &self,
        tenant: &str,
    ) -> Result<(), PersistenceError> {
        crate::dbm::postgres_query!(
            &self.schema,
            "DELETE FROM {schema}tenant_holds WHERE tenant = $1",
        )
        .bind(tenant)
        .execute(self.pool())
        .await
        .map_err(storage_error)?;
        Ok(())
    }

    /// `tenant`'s hold row, lapsed or not.
    pub(crate) async fn tenant_hold_row(
        &self,
        tenant: &str,
    ) -> Result<Option<TenantHoldRecord>, PersistenceError> {
        let row: Option<(String, String, String, String)> = crate::dbm::postgres_query_as!(
            &self.schema,
            "SELECT hold_key, since, until, reason FROM {schema}tenant_holds WHERE tenant = $1",
        )
        .bind(tenant)
        .fetch_optional(self.pool())
        .await
        .map_err(storage_error)?;
        row.map(|(key, since, until, reason)| {
            Ok(TenantHoldRecord {
                tenant: tenant.to_string(),
                key,
                since,
                until: DateTime::parse_from_rfc3339(&until)
                    .map_err(storage_error)?
                    .with_timezone(&Utc),
                reason,
            })
        })
        .transpose()
    }
}
