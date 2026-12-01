//! A tenant's saved pending work over HTTP (`state::dispatch::pending_work`).
//!
//! `GET /api/tenants/{tenant}/pending-work` answers 200 `{"total": n,
//! "counts": [...], "rows": [...]}`: every state timer, schedule, module
//! call's deadline and owed follow-on the tenant's rows hold, of every type
//! and setter. `counts` groups them by kind of work, type, action, kind of
//! setter and which credential ids are kept. `?rows=false` leaves `rows`
//! out, and with them every record, arm and setter id. It only reads.
//!
//! A row says who set the work and what it fires or may send, never what it
//! stores: no parameters, fields, trigger arguments, target ids or saved
//! caller. Each run of 40 or more hex digits in an id is cut to its first 12
//! and `…`, since a record's id can be a key's hash. A follow-on's arm id is
//! `follow:` and the start of its move's key's SHA-256, since a caller may
//! have chosen the key.
//!
//! What it can't show:
//! - work held only in memory: a module call's retries, an owed write tried
//!   again, or a timer whose row is missing;
//! - one moment: it makes two reads, so work that moves between them can be
//!   missed or counted twice;
//! - schedules, deadlines and follow-ons on an event store that keeps no rows
//!   for them: that store answers with none, as one with nothing pending does
//!   (Turso, Postgres and the simulated store keep them);
//! - which credential a row was set with: only whether it keeps an id;
//! - the values a follow-on sends, or what a custom effect's module or
//!   adapter writes.
//!
//! There are no pages: the store reads load the whole tenant, as a boot's do,
//! so paging would shrink only the answer. `?rows=false` shrinks it too.
//!
//! No store, or a read that failed, answers 503 `PendingWorkNotReadable`,
//! never a partial list. Cedar decides who may read it: the
//! `ListPendingWork` action on the `PendingWork` resource, which the platform
//! holds (System, Admin or a verified operator) and a tenant's own policy may
//! grant.

use std::collections::BTreeMap;

use axum::extract::{FromRequestParts, Query, State};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use temper_runtime::tenant::TenantId;

use super::permitted_tenant;
use crate::response::odata_error;
use crate::state::ServerState;
use crate::state::pending_work::{KeptIds, PendingWork, SetterKind, Work};

/// A caller Cedar lets list the pending work of the tenant in the path.
pub(super) struct PendingWorkAuthed(TenantId);

impl FromRequestParts<ServerState> for PendingWorkAuthed {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &ServerState,
    ) -> Result<Self, Self::Rejection> {
        permitted_tenant(parts, state, "ListPendingWork", "PendingWork")
            .await
            .map(Self)
    }
}

/// The list's query.
#[derive(Deserialize)]
pub(super) struct PendingWorkQuery {
    rows: Option<bool>,
}

/// What one count counts: rows alike in all of these.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
struct Alike {
    work: Work,
    entity_type: String,
    action: Option<String>,
    setter: Option<SetterKind>,
    credential: Option<KeptIds>,
}

#[derive(Serialize)]
struct Count {
    #[serde(flatten)]
    of: Alike,
    count: usize,
}

#[derive(Serialize)]
struct PendingWorkAnswer {
    total: usize,
    counts: Vec<Count>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rows: Option<Vec<PendingWork>>,
}

fn counts(rows: &[PendingWork]) -> Vec<Count> {
    let mut counts: BTreeMap<Alike, usize> = BTreeMap::new();
    for row in rows {
        let of = Alike {
            work: row.work,
            entity_type: row.entity_type.clone(),
            action: row.action.clone(),
            setter: row.setter.as_ref().map(|setter| setter.kind.clone()),
            credential: row.credential,
        };
        *counts.entry(of).or_default() += 1;
    }
    counts
        .into_iter()
        .map(|(of, count)| Count { of, count })
        .collect()
}

/// `GET /api/tenants/{tenant}/pending-work`.
pub(super) async fn handle_get_pending_work(
    State(state): State<ServerState>,
    PendingWorkAuthed(tenant): PendingWorkAuthed,
    Query(query): Query<PendingWorkQuery>,
) -> Response {
    match state.pending_work(&tenant).await {
        Ok(rows) => axum::Json(PendingWorkAnswer {
            total: rows.len(),
            counts: counts(&rows),
            rows: query.rows.unwrap_or(true).then_some(rows),
        })
        .into_response(),
        Err(error) => {
            tracing::error!(%tenant, %error, "pending work not readable");
            odata_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "PendingWorkNotReadable",
                "The tenant's pending work could not be read whole. Try again.",
            )
            .into_response()
        }
    }
}
