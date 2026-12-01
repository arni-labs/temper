//! DST: a held tenant takes no write and fires no timer until its hold ends,
//! then fires each timer that fell due once.
//!
//! Workload, per seed: two tenants serve `Job`. In each, one record enters
//! `Waiting`, whose state timer fires `Expire` after 60 s, and one is
//! `Planned`, which schedules `Run` 90 s on. One tenant is held over HTTP
//! (`PUT /api/tenants/{t}/hold`) before either falls due, with a seeded
//! lease, and renewed once. The hold then ends one of two ways, drawn per
//! seed: it is released (`DELETE`) at a seeded time, or its caller stops
//! renewing and it lapses. At a seeded time while it is held, a caller tries
//! a move and a read over OData.
//!
//! Invariants:
//! - while held, the held tenant's timer and scheduled action do not fire,
//!   and the other tenant's fire on time: a hold is the tenant's alone;
//! - while held, a move from outside is refused 503 `TenantHeld` with the
//!   hold's reason and a Retry-After, and a read is served;
//! - a renewed hold does not lapse at its first lease's end;
//! - once the hold ends, released or lapsed, each timer that fell due fires
//!   within a step, and exactly once; and moves are taken again.
//!
//! The process runs in a single-threaded, paused-clock runtime; the
//! simulation clock is that runtime's clock.

#[path = "dst_state_timers_follow_state/process_clock.rs"]
mod process_clock;

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use process_clock::ProcessClock;
use serde_json::{Value, json};
use temper_authz::{AuthenticatedRequestContext, SecurityContext};
use temper_runtime::ActorSystem;
use temper_runtime::scheduler::{DeterministicIdGen, DeterministicRng, install_sim_context};
use temper_runtime::tenant::TenantId;
use temper_server::registry::{
    EntityLevelSummary, EntityVerificationResult, SpecRegistry, VerificationStatus,
};
use temper_server::request_context::AgentContext;
use temper_server::{ServerState, StorageStack, build_router};
use temper_spec::csdl::parse_csdl;
use temper_store_sim::SimEventStore;
use tower::ServiceExt;

const SEEDS: u64 = 32;
const STEP: Duration = Duration::from_secs(2);
const REASON: &str = "moving to V2, try again in a moment";

/// `Poke` counts itself, so it is written: a move that changes nothing
/// writes no event.
const JOB: &str = r#"
[automaton]
name = "Job"
states = ["Idle", "Waiting", "Planned", "Done", "Ran"]
initial = "Idle"
allow_indefinite_states = ["Idle", "Done", "Ran", "Planned"]

[[state]]
name = "pokes"
type = "counter"
initial = 0

[[action]]
name = "Start"
from = ["Idle"]
to = "Waiting"

[[action]]
name = "Plan"
from = ["Idle"]
to = "Planned"
effect = ["schedule('Run', 90)"]

[[action]]
name = "Poke"
from = ["Waiting", "Planned", "Done", "Ran"]
effect = ["pokes += 1"]

[[action]]
name = "Expire"
from = ["Waiting"]
to = "Done"

[[action]]
name = "Run"
from = ["Planned"]
to = "Ran"

[[state_timeout]]
state = "Waiting"
after_seconds = 60
on_timeout = "Expire"
"#;

const CSDL: &str = r#"<?xml version="1.0"?>
<edmx:Edmx Version="4.0" xmlns:edmx="http://docs.oasis-open.org/odata/ns/edmx">
<edmx:DataServices><Schema Namespace="Jobs" xmlns="http://docs.oasis-open.org/odata/ns/edm">
<EntityType Name="Job"><Key><PropertyRef Name="Id"/></Key>
<Property Name="Id" Type="Edm.String" Nullable="false"/>
</EntityType>
<Action Name="Start" IsBound="true"><Parameter Name="bindingParameter" Type="Jobs.Job"/></Action>
<Action Name="Plan" IsBound="true"><Parameter Name="bindingParameter" Type="Jobs.Job"/></Action>
<Action Name="Poke" IsBound="true"><Parameter Name="bindingParameter" Type="Jobs.Job"/></Action>
<Action Name="Expire" IsBound="true"><Parameter Name="bindingParameter" Type="Jobs.Job"/></Action>
<Action Name="Run" IsBound="true"><Parameter Name="bindingParameter" Type="Jobs.Job"/></Action>
<EntityContainer Name="Container"><EntitySet Name="Jobs" EntityType="Jobs.Job"/></EntityContainer>
</Schema></edmx:DataServices></edmx:Edmx>"#;

/// Test-only blanket permit: this file checks the hold, not authorization.
const PERMIT_ALL: &str = "permit(principal, action, resource);";

fn server(store: &SimEventStore, tenants: &[&TenantId], name: &str) -> ServerState {
    let mut registry = SpecRegistry::new();
    for tenant in tenants {
        let csdl = parse_csdl(CSDL).expect("CSDL parses");
        registry.register_tenant((*tenant).clone(), csdl, CSDL.to_string(), &[("Job", JOB)]);
        // OData writes pass the verification gate; this test is about the hold.
        registry.set_verification_status(
            tenant,
            "Job",
            VerificationStatus::Completed(EntityVerificationResult {
                all_passed: true,
                levels: vec![EntityLevelSummary {
                    level: "L0 SMT".to_string(),
                    passed: true,
                    summary: "OK".to_string(),
                    details: None,
                }],
                verified_at: "2026-01-01T00:00:00Z".to_string(),
            }),
        );
    }
    let mut state = ServerState::from_registry(ActorSystem::new(name), registry);
    state.set_storage_stack(StorageStack::from_sim(store.clone(), None));
    for tenant in tenants {
        state
            .authz
            .reload_tenant_policies(tenant.as_str(), PERMIT_ALL)
            .expect("the tenant policy parses");
    }
    state
}

fn process_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .expect("runtime builds")
}

async fn settle() {
    for _ in 0..600 {
        tokio::task::yield_now().await;
    }
}

async fn advance_to(at: tokio::time::Instant) {
    tokio::time::advance(at.saturating_duration_since(tokio::time::Instant::now())).await;
    settle().await;
}

/// One HTTP request as an authenticated caller of `tenant`: its status, the
/// Retry-After it carries, and its body.
async fn request(
    state: &ServerState,
    tenant: &TenantId,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Option<String>, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("Content-Type", "application/json")
        .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
        .expect("the request builds");
    request
        .extensions_mut()
        .insert(AuthenticatedRequestContext::new(
            tenant.clone(),
            SecurityContext::from_resolved_identity("holder", "test-agent", None),
        ));
    let response = build_router(state.clone())
        .oneshot(request)
        .await
        .expect("the router answers");
    let status = response.status();
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body reads");
    (
        status,
        retry_after,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// The key the copy's caller holds the tenant under.
const KEY: &str = "switch-1";

async fn hold(
    state: &ServerState,
    tenant: &TenantId,
    key: &str,
    lease: Duration,
) -> (StatusCode, Value) {
    let (status, _, body) = request(
        state,
        tenant,
        Method::PUT,
        &format!("/api/tenants/{tenant}/hold"),
        Some(json!({ "key": key, "lease_ms": lease.as_millis() as u64, "reason": REASON })),
    )
    .await;
    (status, body)
}

async fn release(state: &ServerState, tenant: &TenantId, key: &str) -> (StatusCode, Value) {
    let (status, _, body) = request(
        state,
        tenant,
        Method::DELETE,
        &format!("/api/tenants/{tenant}/hold?key={key}"),
        None,
    )
    .await;
    (status, body)
}

async fn act(state: &ServerState, tenant: &TenantId, id: &str, action: &str) {
    let answer = state
        .dispatch_tenant_action(
            tenant,
            "Job",
            id,
            action,
            json!({}),
            &AgentContext::default(),
        )
        .await
        .unwrap_or_else(|error| panic!("{tenant} {id}: {action}: {error}"));
    assert!(answer.success, "{tenant} {id}: {action}: {answer:?}");
    settle().await;
}

async fn status(state: &ServerState, tenant: &TenantId, id: &str) -> String {
    state
        .get_tenant_entity_state(tenant, "Job", id)
        .await
        .map(|response| response.state.status)
        .unwrap_or_else(|error| format!("<unreadable: {error}>"))
}

/// How many times `action` was written on the record.
fn written(store: &SimEventStore, tenant: &TenantId, id: &str, action: &str) -> usize {
    store
        .dump_journal(&format!("{tenant}:Job:{id}"))
        .iter()
        .filter(|envelope| envelope.event_type == action)
        .count()
}

/// What a held tenant's records read while held, and how its other
/// tenant's read.
async fn check_held(state: &ServerState, held: &TenantId, free: &TenantId, trace: &str) {
    assert_eq!(
        status(state, held, "wait").await,
        "Waiting",
        "{trace}: a held tenant's timer fired"
    );
    assert_eq!(
        status(state, held, "plan").await,
        "Planned",
        "{trace}: a held tenant's scheduled action fired"
    );
    assert_eq!(
        status(state, free, "wait").await,
        "Done",
        "{trace}: the other tenant's timer waited on another's hold"
    );
    assert_eq!(
        status(state, free, "plan").await,
        "Ran",
        "{trace}: the other tenant's scheduled action waited on another's hold"
    );
}

#[test]
fn dst_a_held_tenant_writes_nothing_and_fires_each_due_timer_once_after() {
    for seed in 0..SEEDS {
        let clock = Arc::new(ProcessClock::new());
        let _sim = install_sim_context(clock.clone(), Arc::new(DeterministicIdGen::new(seed)));
        let mut rng = DeterministicRng::new(seed ^ 0x401d_5eed);
        let store = SimEventStore::no_faults(seed);
        let held = TenantId::new(format!("held-{seed}"));
        let free = TenantId::new(format!("free-{seed}"));
        // A lease of 120 s to 6 min, renewed at 50 s.
        let lease = Duration::from_secs(120 + rng.next_bound(240) as u64);
        let renewed_at = Duration::from_secs(50);
        let lapses_at = renewed_at + lease;
        let released = rng.next_bound(2) == 0;
        // Released after both fall due (90 s) and before it would lapse.
        let ends_at = if released {
            Duration::from_secs(100 + rng.next_bound((lapses_at.as_secs() - 110) as usize) as u64)
        } else {
            lapses_at
        };
        let probe_at =
            Duration::from_secs(92 + rng.next_bound((ends_at.as_secs() - 96) as usize) as u64);
        let trace = format!(
            "seed {seed}: lease {lease:?}, {} at {ends_at:?}, probed at {probe_at:?}",
            if released { "released" } else { "lapses" }
        );

        process_runtime().block_on(async {
            clock.begin();
            let state = server(&store, &[&held, &free], &format!("hold-{seed}"));
            let t0 = tokio::time::Instant::now();
            for tenant in [&held, &free] {
                for id in ["wait", "plan"] {
                    state
                        .get_or_create_tenant_entity(tenant, "Job", id, json!({}))
                        .await
                        .unwrap_or_else(|error| panic!("{trace}: {tenant} create {id}: {error}"));
                }
                act(&state, tenant, "wait", "Start").await;
                act(&state, tenant, "plan", "Plan").await;
            }
            let (code, first) = hold(&state, &held, KEY, lease).await;
            assert_eq!(code, StatusCode::OK, "{trace}: hold: {first}");
            assert!(
                first["held"] == json!(true) && first["key"] == json!(KEY),
                "{trace}: the hold answers whose it is: {first}"
            );
            assert_eq!(
                first["settling"],
                json!(0),
                "{trace}: nothing was in flight: {first}"
            );

            advance_to(t0 + renewed_at).await;
            let (code, body) = hold(&state, &held, KEY, lease).await;
            assert_eq!(code, StatusCode::OK, "{trace}: renew: {body}");
            // Another key neither takes nor ends the hold.
            let (code, body) = hold(&state, &held, "switch-2", lease).await;
            assert_eq!(
                code,
                StatusCode::CONFLICT,
                "{trace}: another key held: {body}"
            );
            assert_eq!(
                body["error"]["code"],
                json!("HeldByAnother"),
                "{trace}: {body}"
            );
            let (code, body) = release(&state, &held, "switch-2").await;
            assert_eq!(
                code,
                StatusCode::CONFLICT,
                "{trace}: another key released: {body}"
            );

            advance_to(t0 + probe_at).await;
            check_held(&state, &held, &free, &trace).await;
            let path = "/tdata/Jobs('wait')/Jobs.Poke";
            let (code, retry_after, body) =
                request(&state, &held, Method::POST, path, Some(json!({}))).await;
            assert_eq!(
                code,
                StatusCode::SERVICE_UNAVAILABLE,
                "{trace}: a held tenant took a move: {body}"
            );
            assert_eq!(
                body["error"]["code"],
                json!("TenantHeld"),
                "{trace}: {body}"
            );
            assert!(
                body["error"]["message"]
                    .as_str()
                    .unwrap_or_default()
                    .contains(REASON),
                "{trace}: the refusal says the hold's reason: {body}"
            );
            assert!(
                retry_after.is_some(),
                "{trace}: the refusal says when to try again"
            );
            let (code, _, body) =
                request(&state, &held, Method::GET, "/tdata/Jobs('wait')", None).await;
            assert_eq!(
                code,
                StatusCode::OK,
                "{trace}: a held tenant serves reads: {body}"
            );
            assert_eq!(
                written(&store, &held, "wait", "Poke"),
                0,
                "{trace}: a refused move was written"
            );

            if !released {
                // Past the first lease, the renewal still holds.
                advance_to(t0 + lease + STEP).await;
                if lease + STEP < lapses_at {
                    check_held(&state, &held, &free, &trace).await;
                }
            }
            if released {
                advance_to(t0 + ends_at).await;
                let (code, body) = release(&state, &held, KEY).await;
                assert_eq!(code, StatusCode::OK, "{trace}: release: {body}");
                assert_eq!(body["held"], json!(false), "{trace}: released: {body}");
            }
            advance_to(t0 + ends_at + STEP).await;
            assert_eq!(
                status(&state, &held, "wait").await,
                "Done",
                "{trace}: the timer fires once the hold ends"
            );
            assert_eq!(
                status(&state, &held, "plan").await,
                "Ran",
                "{trace}: the scheduled action fires once the hold ends"
            );
            let (code, _, body) = request(&state, &held, Method::POST, path, Some(json!({}))).await;
            assert_eq!(
                code,
                StatusCode::OK,
                "{trace}: moves are taken once the hold ends: {body}"
            );

            // Long after, each fired exactly once.
            advance_to(t0 + ends_at + Duration::from_secs(600)).await;
            for tenant in [&held, &free] {
                assert_eq!(
                    written(&store, tenant, "wait", "Expire"),
                    1,
                    "{trace}: {tenant}: Expire"
                );
                assert_eq!(
                    written(&store, tenant, "plan", "Run"),
                    1,
                    "{trace}: {tenant}: Run"
                );
            }
            clock.end(Duration::ZERO);
        });
    }
}

/// The `since` a hold answer carries, which must be there and not empty.
fn since_of((code, body): (StatusCode, Value), trace: &str) -> String {
    assert_eq!(code, StatusCode::OK, "{trace}: {body}");
    assert_eq!(body["held"], json!(true), "{trace}: {body}");
    let since = body["since"].as_str().unwrap_or_default().to_string();
    assert!(
        !since.is_empty(),
        "{trace}: a held answer names its hold: {body}"
    );
    since
}

/// `GET` the hold: its status and body.
async fn read_hold(state: &ServerState, tenant: &TenantId) -> (StatusCode, Value) {
    let (status, _, body) = request(
        state,
        tenant,
        Method::GET,
        &format!("/api/tenants/{tenant}/hold"),
        None,
    )
    .await;
    (status, body)
}

/// DST: a hold's `since` names one unbroken hold. A caller that counted
/// records under a hold checks, before it moves on, that the hold it holds
/// now is that one: a gap between them is a time writes were taken.
///
/// The hold is kept with the tenant's data, so a restart inside its lease
/// does not end it: a write that commits on a server whose hold a restart
/// forgot would be lost to the copy.
///
/// Workload, per seed: a tenant is held and renewed a seeded number of
/// times inside its seeded lease; released and held again; left to lapse and
/// held again, as a record enters `Waiting` (its timer due 60 s on); then
/// the process restarts after a seeded downtime inside the lease and boots
/// (`start_runtime`). The timer falls due while held; the hold is renewed
/// and released (as control releases a V1 an operator restarted after a way
/// back), and the process restarts again inside what was the lease. The
/// tenant is held once more, and the process restarts after a downtime past
/// that lease.
///
/// Invariants:
/// - every held answer (PUT, GET) carries a non-empty `since`, and a not-held
///   answer an empty one;
/// - renewals of an unbroken hold keep its `since`;
/// - a restart inside the lease comes back held under the same `since`,
///   refuses a move from outside before it takes one, and keeps the timer
///   that fell due waiting until the release, which fires it once;
/// - a release after a restart ends the kept hold too: the next restart
///   comes back not held and takes a move;
/// - a hold whose lease ended while the server was down is over after the
///   restart;
/// - a hold begun after a release or a lapse (while up or down) never has a
///   `since` any earlier hold had, though it is held under the same key.
#[test]
fn dst_a_hold_since_names_one_unbroken_hold() {
    for seed in 0..SEEDS {
        let clock = Arc::new(ProcessClock::new());
        let _sim = install_sim_context(clock.clone(), Arc::new(DeterministicIdGen::new(seed)));
        let mut rng = DeterministicRng::new(seed ^ 0x5157_ce00);
        let store = SimEventStore::no_faults(seed);
        let tenant = TenantId::new(format!("since-{seed}"));
        // A lease of 2 to 5 min; down long enough for the timer to fall due
        // after the restart or before it, and back 80 s before the lease ends.
        let lease = Duration::from_secs(120 + rng.next_bound(180) as u64);
        let renewals = 1 + rng.next_bound(3);
        let downtime =
            Duration::from_secs(1 + rng.next_bound(lease.as_secs() as usize - 80) as u64);
        let trace = format!("seed {seed}: lease {lease:?}, {renewals} renewals, down {downtime:?}");
        let mut seen: Vec<String> = Vec::new();
        let fresh = |since: String, why: &str, seen: &mut Vec<String>| {
            assert!(
                !seen.contains(&since),
                "{trace}: a hold begun after {why} looks like an earlier one: {since} in {seen:?}"
            );
            seen.push(since);
        };

        process_runtime().block_on(async {
            clock.begin();
            let state = server(&store, &[&tenant], &format!("since-{seed}-a"));
            let (_, idle) = read_hold(&state, &tenant).await;
            assert_eq!(idle["since"], json!(""), "{trace}: not held: {idle}");

            let first = since_of(hold(&state, &tenant, KEY, lease).await, &trace);
            for _ in 0..renewals {
                advance_to(tokio::time::Instant::now() + lease / 2).await;
                let renewed = since_of(hold(&state, &tenant, KEY, lease).await, &trace);
                assert_eq!(renewed, first, "{trace}: a renewal keeps the hold's since");
                let read = since_of(read_hold(&state, &tenant).await, &trace);
                assert_eq!(read, first, "{trace}: a read names the same hold");
            }
            fresh(first, "nothing", &mut seen);

            let (code, body) = release(&state, &tenant, KEY).await;
            assert_eq!(code, StatusCode::OK, "{trace}: release: {body}");
            assert_eq!(body["since"], json!(""), "{trace}: released: {body}");
            let after_release = since_of(hold(&state, &tenant, KEY, lease).await, &trace);
            fresh(after_release, "a release", &mut seen);

            advance_to(tokio::time::Instant::now() + lease + STEP).await;
            let (_, lapsed) = read_hold(&state, &tenant).await;
            assert_eq!(lapsed["since"], json!(""), "{trace}: lapsed: {lapsed}");
            state
                .get_or_create_tenant_entity(&tenant, "Job", "wait", json!({}))
                .await
                .unwrap_or_else(|error| panic!("{trace}: create wait: {error}"));
            act(&state, &tenant, "wait", "Start").await;
            let after_lapse = since_of(hold(&state, &tenant, KEY, lease).await, &trace);
            fresh(after_lapse, "a lapse", &mut seen);
            clock.end(downtime);
        });
        let held_since = seen.last().cloned().expect("a hold was taken");

        // Restarted inside the lease.
        process_runtime().block_on(async {
            clock.begin();
            let state = server(&store, &[&tenant], &format!("since-{seed}-b"));
            let _boot = state.start_runtime().await;
            settle().await;
            let restarted = since_of(read_hold(&state, &tenant).await, &trace);
            assert_eq!(
                restarted, held_since,
                "{trace}: a restart inside the lease keeps the hold it was under"
            );
            let path = "/tdata/Jobs('wait')/Jobs.Poke";
            let (code, _, body) =
                request(&state, &tenant, Method::POST, path, Some(json!({}))).await;
            assert_eq!(
                code,
                StatusCode::SERVICE_UNAVAILABLE,
                "{trace}: a restarted held tenant took a move: {body}"
            );
            assert_eq!(
                body["error"]["code"],
                json!("TenantHeld"),
                "{trace}: {body}"
            );
            assert_eq!(
                written(&store, &tenant, "wait", "Poke"),
                0,
                "{trace}: a refused move was written"
            );
            // Past the timer's due time, still inside the lease.
            advance_to(
                tokio::time::Instant::now()
                    + Duration::from_secs(60).saturating_sub(downtime)
                    + STEP,
            )
            .await;
            assert_eq!(
                status(&state, &tenant, "wait").await,
                "Waiting",
                "{trace}: a restarted held tenant's timer fired"
            );
            let renewed = since_of(hold(&state, &tenant, KEY, lease).await, &trace);
            assert_eq!(
                renewed, held_since,
                "{trace}: a renewal after the restart keeps the hold's since"
            );
            let (code, body) = release(&state, &tenant, KEY).await;
            assert_eq!(code, StatusCode::OK, "{trace}: release: {body}");
            advance_to(tokio::time::Instant::now() + STEP).await;
            assert_eq!(
                status(&state, &tenant, "wait").await,
                "Done",
                "{trace}: the timer fires once the hold ends"
            );
            assert_eq!(
                written(&store, &tenant, "wait", "Expire"),
                1,
                "{trace}: the timer fired once"
            );
            clock.end(downtime);
        });

        // Restarted after that release, inside what was the lease.
        process_runtime().block_on(async {
            clock.begin();
            let state = server(&store, &[&tenant], &format!("since-{seed}-c"));
            let _boot = state.start_runtime().await;
            settle().await;
            let (_, restarted) = read_hold(&state, &tenant).await;
            assert_eq!(
                restarted["held"],
                json!(false),
                "{trace}: a hold released after a restart came back: {restarted}"
            );
            let path = "/tdata/Jobs('wait')/Jobs.Poke";
            let (code, _, body) =
                request(&state, &tenant, Method::POST, path, Some(json!({}))).await;
            assert_eq!(
                code,
                StatusCode::OK,
                "{trace}: a released tenant refused a move after a restart: {body}"
            );
            let last = since_of(hold(&state, &tenant, KEY, lease).await, &trace);
            fresh(last, "a release after a restart", &mut seen);
            clock.end(lease + downtime);
        });

        // Restarted after the lease ran out while down.
        process_runtime().block_on(async {
            clock.begin();
            let state = server(&store, &[&tenant], &format!("since-{seed}-d"));
            let _boot = state.start_runtime().await;
            settle().await;
            let (_, restarted) = read_hold(&state, &tenant).await;
            assert_eq!(
                restarted["held"],
                json!(false),
                "{trace}: a hold that lapsed while down is over: {restarted}"
            );
            let after_restart = since_of(hold(&state, &tenant, KEY, lease).await, &trace);
            fresh(after_restart, "a lapse while down", &mut seen);
            clock.end(Duration::ZERO);
        });
    }
}

/// The hold's `settling` in a held answer.
fn settling_of(body: &Value, trace: &str) -> usize {
    assert_eq!(body["held"], json!(true), "{trace}: not held: {body}");
    body["settling"]
        .as_u64()
        .unwrap_or_else(|| panic!("{trace}: no settling: {body}")) as usize
}

/// Every write of `action` on the records `ids`.
fn written_all(store: &SimEventStore, tenant: &TenantId, ids: &[String], action: &str) -> usize {
    ids.iter()
        .map(|id| written(store, tenant, id, action))
        .sum()
}

/// DST: a write admitted just before the hold never commits under it
/// uncounted.
///
/// Workload, per seed: a tenant serves a seeded number of `Waiting` records,
/// and the store is slow (a seeded delay) to take the next write of a seeded
/// part of them. A move from outside (`Poke` over OData) is sent to each at
/// once; the slow ones are admitted and handed to their records, but not yet
/// committed, when the tenant is held over HTTP. Then the clock runs past
/// the delays.
///
/// Invariants:
/// - a move that commits after the hold answered was counted in that
///   answer's `settling`: a caller that waits for `settling` 0 has seen
///   every write the tenant will take while held;
/// - a move the hold stopped is refused 503 `TenantHeld`, and nothing of it
///   is written;
/// - each move answered 200 is written once.
#[test]
fn dst_a_write_admitted_before_the_hold_never_commits_under_it_uncounted() {
    for seed in 0..SEEDS {
        let clock = Arc::new(ProcessClock::new());
        let _sim = install_sim_context(clock.clone(), Arc::new(DeterministicIdGen::new(seed)));
        let mut rng = DeterministicRng::new(seed ^ 0xad01_7ed0);
        let store = SimEventStore::no_faults(seed);
        let tenant = TenantId::new(format!("admitted-{seed}"));
        let moves = 2 + rng.next_bound(10);
        let slow = 1 + rng.next_bound(moves);
        let delay = Duration::from_secs(1 + rng.next_bound(30) as u64);
        let trace = format!("seed {seed}: {moves} moves, {slow} slow by {delay:?}");
        let ids: Vec<String> = (0..moves).map(|n| format!("w{n}")).collect();

        process_runtime().block_on(async {
            clock.begin();
            let state = server(&store, &[&tenant], &format!("admitted-{seed}"));
            for id in &ids {
                state
                    .get_or_create_tenant_entity(&tenant, "Job", id, json!({}))
                    .await
                    .unwrap_or_else(|error| panic!("{trace}: create {id}: {error}"));
                act(&state, &tenant, id, "Start").await;
            }
            for id in &ids[..slow] {
                store.inject_append_delay(&format!("{tenant}:Job:{id}"), delay);
            }
            let sent: Vec<_> = ids
                .iter()
                .map(|id| {
                    let (state, tenant) = (state.clone(), tenant.clone());
                    let path = format!("/tdata/Jobs('{id}')/Jobs.Poke");
                    tokio::spawn(async move {
                        let (code, _, body) =
                            request(&state, &tenant, Method::POST, &path, Some(json!({}))).await;
                        (code, body)
                    })
                })
                .collect();
            settle().await;
            let (code, held) = hold(&state, &tenant, KEY, Duration::from_secs(300)).await;
            assert_eq!(code, StatusCode::OK, "{trace}: hold: {held}");
            // Read at the answer, before anything else runs.
            let before = written_all(&store, &tenant, &ids, "Poke");
            let settling = settling_of(&held, &trace);
            advance_to(tokio::time::Instant::now() + delay + STEP).await;
            let mut taken = 0;
            for answer in sent {
                let (code, body) = answer.await.expect("the move's task ends");
                match code {
                    StatusCode::OK => taken += 1,
                    StatusCode::SERVICE_UNAVAILABLE => assert_eq!(
                        body["error"]["code"],
                        json!("TenantHeld"),
                        "{trace}: a refused move: {body}"
                    ),
                    other => panic!("{trace}: a move answered {other}: {body}"),
                }
            }
            settle().await;
            let after = written_all(&store, &tenant, &ids, "Poke");
            assert_eq!(after, taken, "{trace}: each move answered 200 is written once");
            assert!(
                after - before <= settling,
                "{trace}: {} moves committed under the hold, its answer counted {settling} settling",
                after - before
            );
            clock.end(Duration::ZERO);
        });
    }
}

/// DST: a state timer that got past the hold's wait just before the hold
/// fires under it only if the hold's answer counted it.
///
/// Workload, per seed: a tenant leaves more records `Waiting` (each timer due
/// 60 s on) than the boot's fire gate takes at once, and its server restarts
/// after they fell due, with the store slow (a seeded delay) to take each
/// record's next write. The boot re-arms them: the gate's first timers fire
/// and wait on the store, the rest wait for the gate, and the tenant is held
/// over HTTP. Then the clock runs past the delays, and the hold is released.
///
/// Invariants:
/// - a timer that fires after the hold answered was counted in that answer's
///   `settling`: one that gets the gate under the hold waits for the release;
/// - once released, every timer has fired exactly once.
#[test]
fn dst_a_timer_that_gets_the_gate_under_the_hold_waits_for_the_release() {
    for seed in 0..SEEDS {
        let clock = Arc::new(ProcessClock::new());
        let _sim = install_sim_context(clock.clone(), Arc::new(DeterministicIdGen::new(seed)));
        let mut rng = DeterministicRng::new(seed ^ 0x7177_e125);
        let store = SimEventStore::no_faults(seed);
        let tenant = TenantId::new(format!("gated-{seed}"));
        let timers = 10 + rng.next_bound(14);
        let delay = Duration::from_secs(1 + rng.next_bound(30) as u64);
        let trace = format!("seed {seed}: {timers} timers, slow by {delay:?}");
        let ids: Vec<String> = (0..timers).map(|n| format!("t{n}")).collect();

        process_runtime().block_on(async {
            clock.begin();
            let state = server(&store, &[&tenant], &format!("gated-{seed}-a"));
            for id in &ids {
                state
                    .get_or_create_tenant_entity(&tenant, "Job", id, json!({}))
                    .await
                    .unwrap_or_else(|error| panic!("{trace}: create {id}: {error}"));
                act(&state, &tenant, id, "Start").await;
            }
            clock.end(Duration::from_secs(120));
        });

        process_runtime().block_on(async {
            clock.begin();
            for id in &ids {
                store.inject_append_delay(&format!("{tenant}:Job:{id}"), delay);
            }
            let state = server(&store, &[&tenant], &format!("gated-{seed}-b"));
            let _boot = state.start_runtime().await;
            settle().await;
            let (code, held) = hold(&state, &tenant, KEY, Duration::from_secs(300)).await;
            assert_eq!(code, StatusCode::OK, "{trace}: hold: {held}");
            let before = written_all(&store, &tenant, &ids, "Expire");
            let settling = settling_of(&held, &trace);
            // Past every delay, while still held.
            for _ in 0..4 {
                advance_to(tokio::time::Instant::now() + delay + STEP).await;
            }
            let under = written_all(&store, &tenant, &ids, "Expire");
            assert!(
                under - before <= settling,
                "{trace}: {} timers fired under the hold, its answer counted {settling} settling",
                under - before
            );
            let (code, body) = release(&state, &tenant, KEY).await;
            assert_eq!(code, StatusCode::OK, "{trace}: release: {body}");
            for _ in 0..4 {
                advance_to(tokio::time::Instant::now() + delay + STEP).await;
            }
            for id in &ids {
                assert_eq!(
                    written(&store, &tenant, id, "Expire"),
                    1,
                    "{trace}: {id} fired once"
                );
            }
            clock.end(Duration::ZERO);
        });
    }
}

/// DST: a renewal whose row is slow to write never answers the `since` of a
/// hold the tenant fell out of meanwhile.
///
/// Workload, per seed: a tenant is held for a seeded lease and renewed under
/// the same key a seeded time before that lease ends, while the store is
/// slow (a seeded delay, longer than what is left of the lease) to write the
/// renewal's row. A move from outside is sent after the first lease's end and
/// before the row is written; then the clock runs past the delay.
///
/// Invariants:
/// - a renewal that answers the first hold's `since` kept the tenant held
///   without a gap: the move sent meanwhile was refused 503 `TenantHeld`, and
///   nothing of it is written;
/// - a move answered 200 is written once, and only a hold with another
///   `since` may follow it.
#[test]
fn dst_a_slow_renewal_never_keeps_a_since_across_a_gap() {
    for seed in 0..SEEDS {
        let clock = Arc::new(ProcessClock::new());
        let _sim = install_sim_context(clock.clone(), Arc::new(DeterministicIdGen::new(seed)));
        let mut rng = DeterministicRng::new(seed ^ 0x9e7e_3a11);
        let store = SimEventStore::no_faults(seed);
        let tenant = TenantId::new(format!("renewed-{seed}"));
        let lease = Duration::from_secs(10 + rng.next_bound(110) as u64);
        let left = Duration::from_secs(1 + rng.next_bound(lease.as_secs() as usize / 2) as u64);
        let delay = left + STEP * 2 + Duration::from_secs(rng.next_bound(30) as u64);
        let trace = format!(
            "seed {seed}: lease {lease:?}, renewed {left:?} before its end, row slow by {delay:?}"
        );

        process_runtime().block_on(async {
            clock.begin();
            let state = server(&store, &[&tenant], &format!("renewed-{seed}"));
            state
                .get_or_create_tenant_entity(&tenant, "Job", "w", json!({}))
                .await
                .unwrap_or_else(|error| panic!("{trace}: create w: {error}"));
            act(&state, &tenant, "w", "Start").await;
            let t0 = tokio::time::Instant::now();
            let first = since_of(hold(&state, &tenant, KEY, lease).await, &trace);

            advance_to(t0 + lease - left).await;
            store.inject_hold_row_delay(tenant.as_str(), delay);
            let renewal = {
                let (state, tenant) = (state.clone(), tenant.clone());
                tokio::spawn(async move { hold(&state, &tenant, KEY, lease).await })
            };
            settle().await;
            // The first lease has ended; the renewal's row is not written yet.
            advance_to(t0 + lease + STEP).await;
            let path = "/tdata/Jobs('w')/Jobs.Poke";
            let (code, _, body) =
                request(&state, &tenant, Method::POST, path, Some(json!({}))).await;
            advance_to(t0 + lease - left + delay + STEP).await;
            let renewed = since_of(renewal.await.expect("the renewal's task ends"), &trace);
            let taken = written(&store, &tenant, "w", "Poke");

            match code {
                StatusCode::OK => assert_eq!(taken, 1, "{trace}: a move answered 200 is written"),
                StatusCode::SERVICE_UNAVAILABLE => {
                    assert_eq!(
                        body["error"]["code"],
                        json!("TenantHeld"),
                        "{trace}: {body}"
                    );
                    assert_eq!(taken, 0, "{trace}: a refused move was written");
                }
                other => panic!("{trace}: the move answered {other}: {body}"),
            }
            assert!(
                taken == 0 || renewed != first,
                "{trace}: the renewal answered the first hold's since {first}, \
                 but a move was taken between the leases ({code}: {body})"
            );
            clock.end(Duration::ZERO);
        });
    }
}
