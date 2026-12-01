//! Adapt each typed event store to the object-safe journal interface.
use super::*;

impl<T> DynEventStore for T
where
    T: EventStore,
{
    fn append<'a>(
        &'a self,
        persistence_id: &'a str,
        expected_sequence: u64,
        events: &'a [PersistenceEnvelope],
    ) -> EventStoreFuture<'a, Result<u64, PersistenceError>> {
        Box::pin(EventStore::append(
            self,
            persistence_id,
            expected_sequence,
            events,
        ))
    }

    fn append_batch<'a>(
        &'a self,
        appends: &'a [PersistenceAppend],
    ) -> EventStoreFuture<'a, Result<Vec<PersistenceAppendResult>, PersistenceError>> {
        Box::pin(EventStore::append_batch(self, appends))
    }

    fn read_events<'a>(
        &'a self,
        persistence_id: &'a str,
        from_sequence: u64,
    ) -> EventStoreFuture<'a, Result<Vec<PersistenceEnvelope>, PersistenceError>> {
        Box::pin(EventStore::read_events(self, persistence_id, from_sequence))
    }

    fn read_events_page<'a>(
        &'a self,
        persistence_id: &'a str,
        before_sequence: Option<u64>,
        limit: usize,
    ) -> EventStoreFuture<'a, Result<Vec<PersistenceEnvelope>, PersistenceError>> {
        Box::pin(EventStore::read_events_page(
            self,
            persistence_id,
            before_sequence,
            limit,
        ))
    }

    fn first_event_at<'a>(
        &'a self,
        persistence_id: &'a str,
    ) -> EventStoreFuture<'a, Result<Option<chrono::DateTime<chrono::Utc>>, PersistenceError>> {
        Box::pin(EventStore::first_event_at(self, persistence_id))
    }

    fn append_with_keys<'a>(
        &'a self,
        persistence_id: &'a str,
        expected_sequence: u64,
        events: &'a [PersistenceEnvelope],
        key_rows: &'a [temper_runtime::persistence::EntityKeyRow],
    ) -> EventStoreFuture<'a, Result<u64, PersistenceError>> {
        Box::pin(EventStore::append_with_keys(
            self,
            persistence_id,
            expected_sequence,
            events,
            key_rows,
        ))
    }

    fn append_with_rows<'a>(
        &'a self,
        persistence_id: &'a str,
        expected_sequence: u64,
        events: &'a [PersistenceEnvelope],
        rows: temper_runtime::persistence::CommitRows<'a>,
    ) -> EventStoreFuture<'a, Result<u64, PersistenceError>> {
        Box::pin(EventStore::append_with_rows(
            self,
            persistence_id,
            expected_sequence,
            events,
            rows,
        ))
    }

    fn commits_entity_rows(&self) -> bool {
        EventStore::commits_entity_rows(self)
    }

    fn list_scheduled_actions<'a>(
        &'a self,
        tenant: &'a str,
    ) -> EventStoreFuture<
        'a,
        Result<Vec<temper_runtime::persistence::ScheduledActionRecord>, PersistenceError>,
    > {
        Box::pin(EventStore::list_scheduled_actions(self, tenant))
    }

    fn list_entity_scheduled_actions<'a>(
        &'a self,
        tenant: &'a str,
        entity_type: &'a str,
        entity_id: &'a str,
    ) -> EventStoreFuture<
        'a,
        Result<Vec<temper_runtime::persistence::ScheduledActionRecord>, PersistenceError>,
    > {
        Box::pin(EventStore::list_entity_scheduled_actions(
            self,
            tenant,
            entity_type,
            entity_id,
        ))
    }

    fn cancel_scheduled_action<'a>(
        &'a self,
        tenant: &'a str,
        entity_type: &'a str,
        entity_id: &'a str,
        arm_id: &'a str,
    ) -> EventStoreFuture<'a, Result<(), PersistenceError>> {
        Box::pin(EventStore::cancel_scheduled_action(
            self,
            tenant,
            entity_type,
            entity_id,
            arm_id,
        ))
    }

    fn delete_scheduled_action<'a>(
        &'a self,
        tenant: &'a str,
        entity_type: &'a str,
        entity_id: &'a str,
        arm_id: &'a str,
    ) -> EventStoreFuture<'a, Result<(), PersistenceError>> {
        Box::pin(EventStore::delete_scheduled_action(
            self,
            tenant,
            entity_type,
            entity_id,
            arm_id,
        ))
    }

    fn put_tenant_hold<'a>(
        &'a self,
        hold: &'a temper_runtime::persistence::TenantHoldRecord,
    ) -> EventStoreFuture<'a, Result<(), PersistenceError>> {
        Box::pin(EventStore::put_tenant_hold(self, hold))
    }

    fn delete_tenant_hold<'a>(
        &'a self,
        tenant: &'a str,
    ) -> EventStoreFuture<'a, Result<(), PersistenceError>> {
        Box::pin(EventStore::delete_tenant_hold(self, tenant))
    }

    fn load_tenant_hold<'a>(
        &'a self,
        tenant: &'a str,
    ) -> EventStoreFuture<
        'a,
        Result<Option<temper_runtime::persistence::TenantHoldRecord>, PersistenceError>,
    > {
        Box::pin(EventStore::load_tenant_hold(self, tenant))
    }

    fn write_meaning<'a>(
        &'a self,
        tenant: &'a str,
        entity_type: &'a str,
        entity_id: &'a str,
        text: Option<&'a str>,
    ) -> EventStoreFuture<'a, Result<(), PersistenceError>> {
        Box::pin(EventStore::write_meaning(
            self,
            tenant,
            entity_type,
            entity_id,
            text,
        ))
    }

    fn meaning_rows<'a>(
        &'a self,
        tenant: &'a str,
        entity_type: &'a str,
        after: Option<&'a str>,
        limit: usize,
    ) -> EventStoreFuture<'a, Result<Vec<temper_runtime::persistence::MeaningRow>, PersistenceError>>
    {
        Box::pin(EventStore::meaning_rows(
            self,
            tenant,
            entity_type,
            after,
            limit,
        ))
    }

    fn meaning_row<'a>(
        &'a self,
        tenant: &'a str,
        entity_type: &'a str,
        entity_id: &'a str,
    ) -> EventStoreFuture<
        'a,
        Result<Option<temper_runtime::persistence::MeaningRow>, PersistenceError>,
    > {
        Box::pin(EventStore::meaning_row(
            self,
            tenant,
            entity_type,
            entity_id,
        ))
    }

    fn meaning_pending<'a>(
        &'a self,
        tenant: &'a str,
        model_tag: &'a str,
        limit: usize,
    ) -> EventStoreFuture<
        'a,
        Result<Vec<temper_runtime::persistence::MeaningPending>, PersistenceError>,
    > {
        Box::pin(EventStore::meaning_pending(self, tenant, model_tag, limit))
    }

    fn set_meaning_vector<'a>(
        &'a self,
        tenant: &'a str,
        entity_type: &'a str,
        entity_id: &'a str,
        text_hash: &'a str,
        model_tag: &'a str,
        vector: &'a [f32],
    ) -> EventStoreFuture<'a, Result<bool, PersistenceError>> {
        Box::pin(EventStore::set_meaning_vector(
            self,
            tenant,
            entity_type,
            entity_id,
            text_hash,
            model_tag,
            vector,
        ))
    }

    fn mark_meaning_backfilled<'a>(
        &'a self,
        tenant: &'a str,
        entity_type: &'a str,
        rule: &'a str,
    ) -> EventStoreFuture<'a, Result<(), PersistenceError>> {
        Box::pin(EventStore::mark_meaning_backfilled(
            self,
            tenant,
            entity_type,
            rule,
        ))
    }

    fn meaning_backfilled_types<'a>(
        &'a self,
        tenant: &'a str,
    ) -> EventStoreFuture<'a, Result<Vec<(String, String)>, PersistenceError>> {
        Box::pin(EventStore::meaning_backfilled_types(self, tenant))
    }

    fn lookup_by_key<'a>(
        &'a self,
        tenant: &'a str,
        entity_type: &'a str,
        key_name: &'a str,
        key_hash: &'a str,
    ) -> EventStoreFuture<'a, Result<Option<String>, PersistenceError>> {
        Box::pin(EventStore::lookup_by_key(
            self,
            tenant,
            entity_type,
            key_name,
            key_hash,
        ))
    }

    fn backfill_entity_keys<'a>(
        &'a self,
        tenant: &'a str,
        entity_type: &'a str,
        entity_id: &'a str,
        key_rows: &'a [temper_runtime::persistence::EntityKeyRow],
    ) -> EventStoreFuture<'a, Result<(), PersistenceError>> {
        Box::pin(EventStore::backfill_entity_keys(
            self,
            tenant,
            entity_type,
            entity_id,
            key_rows,
        ))
    }

    fn mark_key_index_backfilled<'a>(
        &'a self,
        tenant: &'a str,
        entity_type: &'a str,
        key_set: &'a str,
    ) -> EventStoreFuture<'a, Result<(), PersistenceError>> {
        Box::pin(EventStore::mark_key_index_backfilled(
            self,
            tenant,
            entity_type,
            key_set,
        ))
    }

    fn key_index_backfilled_types<'a>(
        &'a self,
        tenant: &'a str,
    ) -> EventStoreFuture<'a, Result<Vec<(String, String)>, PersistenceError>> {
        Box::pin(EventStore::key_index_backfilled_types(self, tenant))
    }

    fn keyed_entity_ids_for_type<'a>(
        &'a self,
        tenant: &'a str,
        entity_type: &'a str,
    ) -> EventStoreFuture<'a, Result<Vec<String>, PersistenceError>> {
        Box::pin(EventStore::keyed_entity_ids_for_type(
            self,
            tenant,
            entity_type,
        ))
    }

    fn save_snapshot<'a>(
        &'a self,
        persistence_id: &'a str,
        sequence_nr: u64,
        snapshot: &'a [u8],
    ) -> EventStoreFuture<'a, Result<(), PersistenceError>> {
        Box::pin(EventStore::save_snapshot(
            self,
            persistence_id,
            sequence_nr,
            snapshot,
        ))
    }

    fn load_snapshot<'a>(
        &'a self,
        persistence_id: &'a str,
    ) -> EventStoreFuture<'a, Result<Option<(u64, Vec<u8>)>, PersistenceError>> {
        Box::pin(EventStore::load_snapshot(self, persistence_id))
    }

    fn latest_sequence_nr<'a>(
        &'a self,
        persistence_id: &'a str,
    ) -> EventStoreFuture<'a, Result<u64, PersistenceError>> {
        Box::pin(EventStore::latest_sequence_nr(self, persistence_id))
    }

    fn journal_heads<'a>(
        &'a self,
        tenant: &'a str,
    ) -> EventStoreFuture<'a, Result<Vec<temper_runtime::persistence::JournalHead>, PersistenceError>>
    {
        Box::pin(EventStore::journal_heads(self, tenant))
    }

    fn list_entity_ids<'a>(
        &'a self,
        tenant: &'a str,
    ) -> EventStoreFuture<'a, Result<Vec<(String, String)>, PersistenceError>> {
        Box::pin(EventStore::list_entity_ids(self, tenant))
    }

    fn list_entity_ids_by_type<'a>(
        &'a self,
        tenant: &'a str,
        entity_type: &'a str,
    ) -> EventStoreFuture<'a, Result<Vec<String>, PersistenceError>> {
        Box::pin(EventStore::list_entity_ids_by_type(
            self,
            tenant,
            entity_type,
        ))
    }

    fn list_entity_ids_limited<'a>(
        &'a self,
        tenant: &'a str,
        entity_type: Option<&'a str>,
        limit: usize,
    ) -> EventStoreFuture<'a, Result<Vec<(String, String)>, PersistenceError>> {
        Box::pin(EventStore::list_entity_ids_limited(
            self,
            tenant,
            entity_type,
            limit,
        ))
    }
}
