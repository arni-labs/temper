//! A tenant's write hold, kept with its data so a restarted server comes back
//! still held until the lease ends.

use crate::driver::params;
use crate::metrics::TursoQueryTimer;
use chrono::{DateTime, SecondsFormat, Utc};
use temper_runtime::persistence::{PersistenceError, TenantHoldRecord, storage_error};
use tracing::instrument;

use super::TursoEventStore;
use super::write_gate::WritePriority;

impl TursoEventStore {
    /// Write `hold` as its tenant's one hold row, replacing the one there.
    #[instrument(skip_all, fields(otel.name = "turso.put_tenant_hold"))]
    pub(crate) async fn put_tenant_hold_row(
        &self,
        hold: &TenantHoldRecord,
    ) -> Result<(), PersistenceError> {
        let _query_timer = TursoQueryTimer::start("turso.put_tenant_hold");
        let conn = self
            .write_connection("turso.put_tenant_hold", WritePriority::High)
            .await?;
        conn.execute(
            "INSERT INTO tenant_holds (tenant, hold_key, since, until, reason) \
             VALUES (?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT (tenant) DO UPDATE SET \
                 hold_key = excluded.hold_key, since = excluded.since, \
                 until = excluded.until, reason = excluded.reason",
            params![
                hold.tenant.as_str(),
                hold.key.as_str(),
                hold.since.as_str(),
                hold.until.to_rfc3339_opts(SecondsFormat::Millis, true),
                hold.reason.as_str()
            ],
        )
        .await
        .map_err(storage_error)?;
        Ok(())
    }

    /// Remove `tenant`'s hold row, if it has one.
    #[instrument(skip_all, fields(otel.name = "turso.delete_tenant_hold"))]
    pub(crate) async fn delete_tenant_hold_row(
        &self,
        tenant: &str,
    ) -> Result<(), PersistenceError> {
        let _query_timer = TursoQueryTimer::start("turso.delete_tenant_hold");
        let conn = self
            .write_connection("turso.delete_tenant_hold", WritePriority::High)
            .await?;
        conn.execute(
            "DELETE FROM tenant_holds WHERE tenant = ?1",
            params![tenant],
        )
        .await
        .map_err(storage_error)?;
        Ok(())
    }

    /// `tenant`'s hold row, lapsed or not.
    #[instrument(skip_all, fields(otel.name = "turso.load_tenant_hold"))]
    pub(crate) async fn tenant_hold_row(
        &self,
        tenant: &str,
    ) -> Result<Option<TenantHoldRecord>, PersistenceError> {
        let _query_timer = TursoQueryTimer::start("turso.load_tenant_hold");
        let conn = self.configured_connection().await?;
        let mut rows = conn
            .query(
                "SELECT hold_key, since, until, reason FROM tenant_holds WHERE tenant = ?1",
                params![tenant],
            )
            .await
            .map_err(storage_error)?;
        let Some(row) = rows.next().await.map_err(storage_error)? else {
            return Ok(None);
        };
        let until: String = row.get(2).map_err(storage_error)?;
        Ok(Some(TenantHoldRecord {
            tenant: tenant.to_string(),
            key: row.get(0).map_err(storage_error)?,
            since: row.get(1).map_err(storage_error)?,
            until: DateTime::parse_from_rfc3339(&until)
                .map_err(storage_error)?
                .with_timezone(&Utc),
            reason: row.get(3).map_err(storage_error)?,
        }))
    }
}
