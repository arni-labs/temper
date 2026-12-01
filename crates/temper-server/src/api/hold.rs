//! A tenant's write hold over HTTP (`state::write_holds`).
//!
//! - `PUT    /api/tenants/{tenant}/hold` `{"key": "...", "lease_ms": n, "reason": "..."}`:
//!   hold the tenant's writes under `key` for the lease, or renew `key`'s hold.
//! - `GET    /api/tenants/{tenant}/hold`: the hold, if any.
//! - `DELETE /api/tenants/{tenant}/hold?key=...`: end `key`'s hold now (also
//!   when there is none).
//!
//! Each answers 200 `{"held": bool, "key": "...", "since": "...", "until": "<iso>", "reason":
//! "...", "settling": n}` (empty strings when not held), where `settling`
//! counts the kernel's follow-on work for the tenant still in flight. `since`
//! names one unbroken hold: renewals keep it, and a hold begun after a
//! release or a lapse has another. The hold is kept with the tenant's data,
//! so a restart inside the lease keeps it and its `since`; one that could not
//! be written (or a release whose removal could not be) answers 503
//! `HoldNotSaved` and leaves the hold as it was (a hold takes effect while
//! its row is written, so a renewal never lapses in between). A hold
//! or release while another key holds the tenant answers 409
//! `HeldByAnother` and changes nothing. Cedar decides who may: the
//! `HoldWrites` action on the `TenantHold` resource, which the platform holds
//! (System, Admin or a verified operator) and a tenant's own policy may grant.

use std::collections::BTreeMap;
use std::time::Duration;

use axum::extract::{FromRequestParts, Path, Query, State};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use temper_authz::AuthenticatedRequestContext;
use temper_runtime::tenant::TenantId;

use crate::authz::{
    ResourceAuthorization, require_authenticated_context, require_resource_authorization,
    require_tenant_match,
};
use crate::response::odata_error;
use crate::state::ServerState;
use crate::state::write_holds::{HoldRefused, HoldStanding};

/// The longest key a hold takes: a caller's id for its own hold.
const MAX_KEY_CHARS: usize = 200;

/// A caller Cedar lets hold the tenant in the path.
pub(super) struct HoldAuthed(TenantId);

impl FromRequestParts<ServerState> for HoldAuthed {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &ServerState,
    ) -> Result<Self, Self::Rejection> {
        let Path(tenant) = Path::<String>::from_request_parts(parts, state)
            .await
            .map_err(IntoResponse::into_response)?;
        let authenticated =
            require_authenticated_context(parts.extensions.get::<AuthenticatedRequestContext>())
                .map_err(IntoResponse::into_response)?;
        require_tenant_match(authenticated, &tenant).map_err(IntoResponse::into_response)?;
        require_resource_authorization(
            state,
            authenticated,
            ResourceAuthorization {
                action: "HoldWrites",
                resource_type: "TenantHold",
                resource_id: &tenant,
                resource_attrs: BTreeMap::from([(
                    "tenant".to_string(),
                    serde_json::Value::String(tenant.clone()),
                )]),
            },
        )
        .map_err(IntoResponse::into_response)?;
        Ok(Self(authenticated.tenant().clone()))
    }
}

/// A hold's body.
#[derive(Deserialize)]
pub(super) struct HoldBody {
    key: String,
    lease_ms: u64,
    reason: String,
}

/// A release's query.
#[derive(Deserialize)]
pub(super) struct ReleaseQuery {
    key: String,
}

fn bad_key(key: &str) -> Option<Response> {
    let key = key.trim();
    (key.is_empty() || key.chars().count() > MAX_KEY_CHARS).then(|| {
        (
            StatusCode::BAD_REQUEST,
            format!("A hold takes a key of 1 to {MAX_KEY_CHARS} characters"),
        )
            .into_response()
    })
}

fn answer(standing: HoldStanding) -> Response {
    let body = match standing.hold {
        Some(hold) => serde_json::json!({
            "held": true,
            "key": hold.key,
            "since": hold.since,
            "until": hold.until.to_rfc3339(),
            "reason": hold.reason,
            "settling": standing.settling,
        }),
        None => serde_json::json!({
            "held": false,
            "key": "",
            "since": "",
            "until": "",
            "reason": "",
            "settling": standing.settling,
        }),
    };
    (StatusCode::OK, axum::Json(body)).into_response()
}

fn refused(refusal: HoldRefused) -> Response {
    match refusal {
        HoldRefused::HeldByAnother(standing) => {
            let until = standing
                .hold
                .map(|hold| hold.until.to_rfc3339())
                .unwrap_or_default();
            odata_error(
                StatusCode::CONFLICT,
                "HeldByAnother",
                &format!("Another key holds this tenant's writes until {until}"),
            )
            .into_response()
        }
        HoldRefused::NotSaved(_) => odata_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "HoldNotSaved",
            "The hold could not be kept with the tenant's data; nothing changed. Try again.",
        )
        .into_response(),
    }
}

/// `PUT /api/tenants/{tenant}/hold`.
pub(super) async fn handle_put_hold(
    State(state): State<ServerState>,
    HoldAuthed(tenant): HoldAuthed,
    axum::Json(body): axum::Json<HoldBody>,
) -> Response {
    if let Some(refusal) = bad_key(&body.key) {
        return refusal;
    }
    if body.lease_ms == 0 || body.reason.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            "A hold takes a lease_ms above 0 and a reason to tell refused writers",
        )
            .into_response();
    }
    match state
        .hold_writes(
            &tenant,
            body.key.trim(),
            Duration::from_millis(body.lease_ms),
            body.reason.trim(),
        )
        .await
    {
        Ok(standing) => answer(standing),
        Err(refusal) => refused(refusal),
    }
}

/// `GET /api/tenants/{tenant}/hold`.
pub(super) async fn handle_get_hold(
    State(state): State<ServerState>,
    HoldAuthed(tenant): HoldAuthed,
) -> Response {
    answer(state.write_hold(&tenant))
}

/// `DELETE /api/tenants/{tenant}/hold?key=...`.
pub(super) async fn handle_delete_hold(
    State(state): State<ServerState>,
    HoldAuthed(tenant): HoldAuthed,
    Query(query): Query<ReleaseQuery>,
) -> Response {
    if let Some(refusal) = bad_key(&query.key) {
        return refusal;
    }
    match state.release_writes(&tenant, query.key.trim()).await {
        Ok(()) => answer(state.write_hold(&tenant)),
        Err(refusal) => refused(refusal),
    }
}
