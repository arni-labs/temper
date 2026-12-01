//! The answer to a write from outside the kernel while its tenant is held
//! (`state::write_holds`): 503 `TenantHeld`, with the hold's reason and a
//! Retry-After of the time left on its lease.
//!
//! Every way in for an outside write passes here: `/tdata` (every verb but
//! GET, HEAD and OPTIONS), inbound webhooks (any verb), and HttpEndpoint
//! routes (every verb but GET and HEAD). A WASM module's own request back
//! into the API is the kernel finishing work it started, so it is let
//! through (`WriteCaller::of_request`). A write let in is admitted
//! (`WriteHolds::admit`) until it is answered, so a hold taken meanwhile
//! counts it in `settling`.

use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use temper_authz::AuthenticatedRequestContext;
use temper_runtime::scheduler::sim_now;
use temper_runtime::tenant::TenantId;

use super::common::extract_tenant;
use crate::response::odata_error;
use crate::state::ServerState;
use crate::state::write_holds::WriteHold;
use crate::state::write_record::WriteCaller;

/// The longest Retry-After a refused writer is told. Why 5 s: a hold ends by
/// a release more often than by its lease, at no time a writer can know, so
/// it is told to try again soon, not at the lease's end (minutes away); a
/// writer trying every 5 s lands within 5 s of the release.
const RETRY_AFTER_MAX_SECS: i64 = 5;

/// 503 `TenantHeld` for a write refused by `hold`.
pub(crate) fn held_response(hold: &WriteHold) -> Response {
    let seconds = (hold.until - sim_now())
        .num_seconds()
        .clamp(1, RETRY_AFTER_MAX_SECS);
    let mut response =
        odata_error(StatusCode::SERVICE_UNAVAILABLE, "TenantHeld", &hold.reason).into_response();
    if let Ok(value) = HeaderValue::from_str(&seconds.to_string()) {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}

/// Refuse a `/tdata` write from outside the kernel to a held tenant. The
/// tenant is the one each handler would act for: the credential's, otherwise
/// the `X-Tenant-Id` header.
pub(crate) async fn refuse_held_writes(
    State(state): State<ServerState>,
    request: Request,
    next: Next,
) -> Response {
    if matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    ) {
        return next.run(request).await;
    }
    let tenant = match request.extensions().get::<AuthenticatedRequestContext>() {
        Some(context)
            if WriteCaller::of_request(context.security_context()) == WriteCaller::Kernel =>
        {
            return next.run(request).await;
        }
        Some(context) => Some(context.tenant().clone()),
        None => extract_tenant(request.headers(), &state).ok(),
    };
    let _admitted = match tenant.map(|tenant| state.write_holds.admit(&tenant)) {
        Some(Err(hold)) => return held_response(&hold),
        admitted => admitted,
    };
    next.run(request).await
}

/// Refuse an inbound webhook to a held tenant: `/webhooks/{tenant}/...`.
pub(crate) async fn refuse_held_webhooks(
    State(state): State<ServerState>,
    request: Request,
    next: Next,
) -> Response {
    let tenant = request
        .uri()
        .path()
        .strip_prefix("/webhooks/")
        .and_then(|rest| rest.split('/').next())
        .map(TenantId::new);
    let _admitted = match tenant.map(|tenant| state.write_holds.admit(&tenant)) {
        Some(Err(hold)) => return held_response(&hold),
        admitted => admitted,
    };
    next.run(request).await
}
