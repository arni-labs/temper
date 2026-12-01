//! A tenant's write hold over HTTP (`state::write_holds`).
//!
//! - `PUT    /api/tenants/{tenant}/hold` `{"lease_ms": n, "reason": "..."}`: hold
//!   the tenant's writes for the lease, or renew the hold.
//! - `GET    /api/tenants/{tenant}/hold`: the hold, if any.
//! - `DELETE /api/tenants/{tenant}/hold`: end the hold now (also when none).
//!
//! Each answers 200 `{"held_until": <iso or null>, "reason": <text or null>,
//! "settling": n}`, where `settling` counts the kernel's follow-on work for the
//! tenant still in flight. Cedar decides who may: the `HoldWrites` action on
//! the `TenantHold` resource, which the platform holds (System, Admin or a
//! verified operator) and a tenant's own policy may grant.

use std::collections::BTreeMap;
use std::time::Duration;

use axum::extract::{FromRequestParts, Path, State};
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
use crate::state::ServerState;
use crate::state::write_holds::HoldStanding;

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
    lease_ms: u64,
    reason: String,
}

fn answer(standing: HoldStanding) -> Response {
    let (until, reason) = match standing.hold {
        Some(hold) => (
            serde_json::Value::String(hold.until.to_rfc3339()),
            serde_json::Value::String(hold.reason),
        ),
        None => (serde_json::Value::Null, serde_json::Value::Null),
    };
    (
        StatusCode::OK,
        axum::Json(serde_json::json!({
            "held_until": until,
            "reason": reason,
            "settling": standing.settling,
        })),
    )
        .into_response()
}

/// `PUT /api/tenants/{tenant}/hold`.
pub(super) async fn handle_put_hold(
    State(state): State<ServerState>,
    HoldAuthed(tenant): HoldAuthed,
    axum::Json(body): axum::Json<HoldBody>,
) -> Response {
    if body.lease_ms == 0 || body.reason.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            "A hold takes a lease_ms above 0 and a reason to tell refused writers",
        )
            .into_response();
    }
    answer(state.hold_writes(
        &tenant,
        Duration::from_millis(body.lease_ms),
        body.reason.trim(),
    ))
}

/// `GET /api/tenants/{tenant}/hold`.
pub(super) async fn handle_get_hold(
    State(state): State<ServerState>,
    HoldAuthed(tenant): HoldAuthed,
) -> Response {
    answer(state.write_hold(&tenant))
}

/// `DELETE /api/tenants/{tenant}/hold`.
pub(super) async fn handle_delete_hold(
    State(state): State<ServerState>,
    HoldAuthed(tenant): HoldAuthed,
) -> Response {
    state.release_writes(&tenant);
    answer(state.write_hold(&tenant))
}
