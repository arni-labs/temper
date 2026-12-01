//! `GET /api/tenants/{tenant}/pending-work` through the real router, over the
//! tables a Turso store keeps: state timers, scheduled actions and follow-ons.

use super::*;

use temper_runtime::persistence::{
    CommitRows, EventMetadata, EventStore, PersistenceEnvelope, PersistenceError,
    ScheduledActionRecord, StateTimerRecord,
};
use temper_server::registry::{EntityLevelSummary, EntityVerificationResult, VerificationStatus};
use temper_server::storage::StateTimerStore;
use temper_spec::csdl::parse_csdl;

const TENANT: &str = "default";
const KEY_A: &str = "tmpr_operator-pending-work-a";
const KEY_B: &str = "tmpr_operator-pending-work-b";

/// Text each stored row holds somewhere no answer may repeat.
const PRIVATE: &str = "private-value";

const JOB: &str = r#"
[automaton]
name = "Job"
states = ["Idle", "Waiting", "Planned", "Done"]
initial = "Idle"
allow_indefinite_states = ["Idle", "Planned", "Done"]

[[state]]
name = "note"
type = "string"
initial = ""

[[action]]
name = "Wait"
kind = "input"
from = ["Idle"]
to = "Waiting"

[[action]]
name = "Plan"
kind = "input"
from = ["Idle"]
to = "Planned"
effect = ["schedule('Run', 3600)"]

[[action]]
name = "Expire"
kind = "input"
from = ["Waiting"]
to = "Done"
params = ["note"]

[[action]]
name = "Run"
kind = "input"
from = ["Planned"]
to = "Done"

[[state_timeout]]
state = "Waiting"
after_seconds = 3600
on_timeout = "Expire"
args = { note = "'private-value'" }
"#;

const CSDL: &str = r#"<?xml version="1.0"?>
<edmx:Edmx Version="4.0" xmlns:edmx="http://docs.oasis-open.org/odata/ns/edmx">
<edmx:DataServices><Schema Namespace="Jobs" xmlns="http://docs.oasis-open.org/odata/ns/edm">
<EntityType Name="Job"><Key><PropertyRef Name="Id"/></Key>
<Property Name="Id" Type="Edm.String" Nullable="false"/>
<Property Name="note" Type="Edm.String"/>
</EntityType>
<Action Name="Wait" IsBound="true"><Parameter Name="bindingParameter" Type="Jobs.Job"/></Action>
<Action Name="Plan" IsBound="true"><Parameter Name="bindingParameter" Type="Jobs.Job"/></Action>
<EntityContainer Name="Container"><EntitySet Name="Jobs" EntityType="Jobs.Job"/></EntityContainer>
</Schema></edmx:DataServices></edmx:Edmx>"#;

/// A server on a Turso store with the `Job` app and operator keys A and B.
async fn job_server() -> (PlatformState, TursoEventStore, tempfile::TempDir) {
    let temp = tempfile::tempdir().expect("temp db");
    let db_url = format!("file:{}", temp.path().join("pending.db").display());
    let store = TursoEventStore::new(&db_url, None).await.expect("store");
    let mut state = virgin_state(TENANT);
    state
        .server
        .set_storage_stack(StorageStack::from_turso(store.clone()));
    {
        let mut registry = state.registry.write().expect("registry lock");
        registry
            .try_register_tenant_with_constraints(
                TenantId::new(TENANT),
                parse_csdl(CSDL).expect("CSDL parses"),
                CSDL.to_string(),
                &[("Job", JOB)],
                None,
                true,
            )
            .expect("the app's spec merges into the tenant");
        registry.set_verification_status(
            &TenantId::new(TENANT),
            "Job",
            VerificationStatus::Completed(EntityVerificationResult {
                all_passed: true,
                levels: vec![EntityLevelSummary {
                    level: "fixture".to_string(),
                    passed: true,
                    summary: "pre-verified".to_string(),
                    details: None,
                }],
                verified_at: "2026-12-01T00:00:00Z".to_string(),
            }),
        );
    }
    for key in [KEY_A, KEY_B] {
        bootstrap_operator_credential(&state, key, TENANT)
            .await
            .expect("operator credential");
    }
    issue_developer_credential(&state, TENANT, DEVELOPER_KEY).await;
    state
        .server
        .authz
        .reload_tenant_policies(TENANT, "permit(principal, action, resource is Job);")
        .expect("the app's Cedar parses");
    (state, store, temp)
}

/// A server with no store, whose tenant has a policy loaded.
fn storeless() -> PlatformState {
    let state = virgin_state(TENANT);
    state
        .server
        .authz
        .reload_tenant_policies(TENANT, "permit(principal, action, resource is Job);")
        .expect("the app's Cedar parses");
    state
}

/// Send a request with `key`, if any, through the platform's router.
async fn send(
    state: &PlatformState,
    request: axum::http::request::Builder,
    key: Option<&str>,
    body: Body,
) -> (StatusCode, String) {
    let request = match key {
        Some(key) => request.header("Authorization", format!("Bearer {key}")),
        None => request,
    };
    let response = build_platform_router(state.clone())
        .oneshot(request.body(body).expect("the request builds"))
        .await
        .expect("the router answers");
    let status = response.status();
    (status, common::http::body_string(response).await)
}

/// Make `action` on a new `Job` with `key`, through the router.
async fn act(state: &PlatformState, id: &str, action: &str, key: &str) {
    state
        .server
        .get_or_create_tenant_entity(&TenantId::new(TENANT), "Job", id, json!({}))
        .await
        .expect("the record is created");
    let request = Request::post(format!("/tdata/Jobs('{id}')/Jobs.{action}"))
        .header("Content-Type", "application/json");
    let (status, body) = send(state, request, Some(key), Body::from("{}")).await;
    assert!(status.is_success(), "{action} on {id}: {status}: {body}");
}

/// The tenant's list, as `key`'s caller reads it; `query` follows the path.
async fn list(state: &PlatformState, key: Option<&str>, query: &str) -> (StatusCode, String) {
    let uri = format!("/api/tenants/{TENANT}/pending-work{query}");
    send(state, Request::get(uri), key, Body::empty()).await
}

/// Every row the store keeps for the tenant.
async fn stored(store: &TursoEventStore) -> (Vec<StateTimerRecord>, Vec<ScheduledActionRecord>) {
    (
        store.list_state_timers(TENANT).await.expect("state timers"),
        store
            .list_scheduled_actions(TENANT)
            .await
            .expect("scheduled actions and follow-ons"),
    )
}

/// Commit `rows` with an event on a record of their own.
async fn commit(store: &TursoEventStore, id: &str, rows: &[ScheduledActionRecord]) {
    let event = PersistenceEnvelope {
        sequence_nr: 0,
        event_type: "Plan".to_string(),
        payload: json!({}),
        metadata: EventMetadata {
            event_id: uuid::Uuid::now_v7(),
            causation_id: uuid::Uuid::now_v7(),
            correlation_id: uuid::Uuid::now_v7(),
            timestamp: chrono::Utc::now(),
            actor_id: "pending-work".to_string(),
        },
    };
    store
        .append_with_rows(
            &format!("{TENANT}:Job:{id}"),
            0,
            &[event],
            CommitRows {
                scheduled_actions: rows,
                ..CommitRows::default()
            },
        )
        .await
        .expect("the rows commit");
}

fn row(id: &str, arm_id: &str, action: &str, armed_by: String) -> ScheduledActionRecord {
    ScheduledActionRecord {
        tenant: TENANT.to_string(),
        entity_type: "Job".to_string(),
        entity_id: id.to_string(),
        arm_id: arm_id.to_string(),
        action: action.to_string(),
        due_at: "2026-12-01T00:10:00+00:00".to_string(),
        armed_by,
    }
}

/// What a move `caller` made still owes, as its row keeps it: a reaction, a
/// child and a custom effect.
fn owed(caller: &str) -> String {
    json!({
        "caller": caller,
        "sequence": 1,
        "status": "Done",
        "fields": { "note": PRIVATE },
        "params": { "note": PRIVATE },
        "reactions": [{
            "name": "count_on_ledger",
            "when": { "entity_type": "Job", "action": "Run" },
            "then": {
                "entity_type": "Ledger",
                "action": "Count",
                "args": { "note": format!("'{PRIVATE}'") },
            },
            "resolve_target": { "type": "Static", "entity_id": PRIVATE },
            "principal": "bookkeeper",
        }],
        "spawn_requests": [{
            "reservation_id": PRIVATE,
            "entity_type": "Child",
            "entity_id": PRIVATE,
            "initial_action": "Init",
            "store_id_in": null,
            "copied_fields": { "note": PRIVATE },
        }],
        "custom_effects": ["notify"],
    })
    .to_string()
}

#[tokio::test]
async fn an_operator_lists_and_counts_every_kind_of_saved_work() {
    let (state, store, _temp) = job_server().await;
    act(&state, "waiting", "Wait", KEY_A).await;
    act(&state, "waiting-too", "Wait", KEY_A).await;
    act(&state, "planned", "Plan", KEY_A).await;

    // Follow-ons owed by a move A made, on a record whose id is a hash. Their
    // caller is the one the server saved for A, with a credential's id added.
    let (mut timers, schedules) = stored(&store).await;
    assert_eq!((timers.len(), schedules.len()), (2, 1), "A's rows");
    timers.sort_by(|a, b| a.entity_id.cmp(&b.entity_id));
    assert!(
        timers.iter().all(|timer| timer.params.contains(PRIVATE)),
        "the rows keep their params"
    );
    let hash = hash_token(KEY_A);
    let mut caller: serde_json::Value =
        serde_json::from_str(&schedules[0].armed_by).expect("a saved caller");
    caller["security_ctx"]["credential"] = json!({
        "subject": null, "auth_generation": 0, "grant_id": null, "agent_credential_id": hash,
    });
    commit(
        &store,
        &hash,
        &[row(
            &hash,
            &format!("follow:{PRIVATE}"),
            "Run",
            owed(&caller.to_string()),
        )],
    )
    .await;
    // A module call's deadline, under a caller that keeps a grant's id.
    caller["security_ctx"]["credential"] = json!({
        "subject": PRIVATE, "auth_generation": 0, "grant_id": PRIVATE,
    });
    commit(
        &store,
        "called",
        &[row("called", "1.call:lookup", "Run", caller.to_string())],
    )
    .await;
    // A row nobody can read is still listed; a cancelled one is not pending.
    commit(
        &store,
        "unreadable",
        &[
            row("unreadable", "1.0", "Run", format!("{{{PRIVATE}")),
            row("unreadable", "1.1", "", "{}".to_string()),
        ],
    )
    .await;

    let before = stored(&store).await;
    let (status, text) = list(&state, Some(KEY_B), "").await;
    assert_eq!(status, StatusCode::OK, "{text}");
    for private in [PRIVATE, hash.as_str()] {
        assert!(!text.contains(private), "{private} is in {text}");
    }
    let body: serde_json::Value = serde_json::from_str(&text).expect("JSON");
    assert_eq!(body["total"], 6, "{body}");
    assert_eq!(body["rows"].as_array().map(Vec::len), Some(6), "{body}");

    let operator = json!({
        "kind": "Agent", "id": "operator", "agent_type": "operator",
        "agent_type_verified": true, "role": null, "acting_for": null,
    });
    let no_id = json!({ "agent_credential_id": false, "grant_id": false });
    let rows = body["rows"].as_array().expect("rows");
    let on = |id: &str| {
        rows.iter()
            .find(|row| row["entity_id"] == id)
            .unwrap_or_else(|| panic!("no row on {id}: {body}"))
    };
    assert_eq!(
        *on("waiting"),
        json!({
            "work": "state_timer", "entity_type": "Job", "entity_id": "waiting",
            "arm_id": timers[0].arm_id, "action": "Expire", "due_at": timers[0].due_at,
            "setter": operator, "credential": no_id,
        })
    );
    assert_eq!(
        *on("planned"),
        json!({
            "work": "schedule", "entity_type": "Job", "entity_id": "planned",
            "arm_id": schedules[0].arm_id, "action": "Run", "due_at": schedules[0].due_at,
            "setter": operator, "credential": no_id,
        })
    );
    let short = format!("{}…", &hash[..12]);
    let arm = format!("follow:{}…", &hash_token(PRIVATE)[..12]);
    assert_eq!(
        *on(&short),
        json!({
            "work": "follow_on", "entity_type": "Job", "entity_id": short,
            "arm_id": arm, "action": "Run", "due_at": "2026-12-01T00:10:00+00:00",
            "setter": operator,
            "credential": { "agent_credential_id": true, "grant_id": false },
            "sends": [
                { "what": "reaction", "entity_type": "Ledger", "action": "Count",
                  "runs_as": "bookkeeper" },
                { "what": "child", "entity_type": "Child", "action": "Init" },
                { "what": "effect", "name": "notify" },
            ],
        })
    );
    assert_eq!(
        *on("called"),
        json!({
            "work": "call_deadline", "entity_type": "Job", "entity_id": "called",
            "arm_id": "1.call:lookup", "action": "Run",
            "due_at": "2026-12-01T00:10:00+00:00", "setter": operator,
            "credential": { "agent_credential_id": false, "grant_id": true },
        })
    );
    assert_eq!(
        *on("unreadable"),
        json!({
            "work": "schedule", "entity_type": "Job", "entity_id": "unreadable",
            "arm_id": "1.0", "action": "Run", "due_at": "2026-12-01T00:10:00+00:00",
            "setter": null, "credential": null,
        })
    );

    // The counts alone: the same totals, and no record, arm or setter id.
    let (status, text) = list(&state, Some(KEY_B), "?rows=false").await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let counted: serde_json::Value = serde_json::from_str(&text).expect("JSON");
    assert_eq!(counted["counts"], body["counts"]);
    assert_eq!(counted["total"], 6);
    assert!(counted.get("rows").is_none(), "{counted}");
    let counts = counted["counts"].as_array().expect("counts");
    let sum: u64 = counts.iter().filter_map(|c| c["count"].as_u64()).sum();
    assert_eq!(sum, 6, "{counted}");
    assert!(
        counts.contains(&json!({
            "work": "state_timer", "entity_type": "Job", "action": "Expire",
            "setter": {
                "kind": "Agent", "agent_type": "operator",
                "agent_type_verified": true, "role": null,
            },
            "credential": no_id, "count": 2,
        })),
        "{counted}"
    );

    assert_eq!(stored(&store).await, before, "a read changes no row");
}

#[tokio::test]
async fn only_a_caller_cedar_permits_lists_a_tenants_saved_work() {
    let (state, _store, _temp) = job_server().await;
    assert_eq!(list(&state, Some(KEY_A), "").await.0, StatusCode::OK);
    assert_eq!(
        list(&state, Some(DEVELOPER_KEY), "").await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(list(&state, None, "").await.0, StatusCode::UNAUTHORIZED);
    // Another tenant's list: refused before the route, and by the route.
    let other = Request::get("/api/tenants/other/pending-work");
    assert_eq!(
        send(&state, other, Some(KEY_A), Body::empty()).await.0,
        StatusCode::FORBIDDEN,
        "the platform lets a key name its own tenant only"
    );
    assert_eq!(
        list_as_operator(&state, "other").await.0,
        StatusCode::UNAUTHORIZED,
        "the route lists the caller's own tenant only"
    );
    assert_eq!(
        list_as_operator(&state, TENANT).await.0,
        StatusCode::OK,
        "the same caller lists its own tenant"
    );

    // A tenant's own policy may grant it.
    state
        .server
        .authz
        .reload_tenant_policies(
            TENANT,
            r#"permit(principal, action == Action::"ListPendingWork", resource is PendingWork);"#,
        )
        .expect("the policy parses");
    assert_eq!(
        list(&state, Some(DEVELOPER_KEY), "").await.0,
        StatusCode::OK
    );
}

/// A store that cannot be read is an error, never an empty or partial list.
#[tokio::test]
async fn a_list_that_cannot_be_read_whole_is_refused() {
    let store = temper_store_sim::SimEventStore::no_faults(7);
    let mut state = storeless();
    let nowhere = list_as_operator(&state, TENANT).await;
    assert_eq!(nowhere.0, StatusCode::SERVICE_UNAVAILABLE, "{}", nowhere.1);

    state
        .server
        .set_storage_stack(StorageStack::from_sim(store.clone(), None));
    let no_timer_rows = list_as_operator(&state, TENANT).await;
    assert_eq!(
        no_timer_rows.0,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        no_timer_rows.1
    );

    state.server.state_timer_rows = Some(std::sync::Arc::new(UnreadTimerRows));
    let timers_unread = list_as_operator(&state, TENANT).await;
    assert_eq!(
        timers_unread.0,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        timers_unread.1
    );

    let (_turso_server, turso, _temp) = job_server().await;
    let timer_rows = std::sync::Arc::new(turso);
    let mut no_events = storeless();
    no_events.server.state_timer_rows = Some(timer_rows.clone());
    let no_events = list_as_operator(&no_events, TENANT).await;
    assert_eq!(
        no_events.0,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        no_events.1
    );

    state.server.state_timer_rows = Some(timer_rows);
    store.fail_next_scheduled_lists(TENANT, 1);
    let failed = list_as_operator(&state, TENANT).await;
    assert_eq!(failed.0, StatusCode::SERVICE_UNAVAILABLE, "{}", failed.1);
    assert!(
        failed.1.contains("PendingWorkNotReadable"),
        "the answer names the refusal: {}",
        failed.1
    );
    let read = list_as_operator(&state, TENANT).await;
    assert_eq!(read.0, StatusCode::OK, "{}", read.1);
}

/// A store of timer rows that can't be read.
struct UnreadTimerRows;

#[async_trait::async_trait]
impl StateTimerStore for UnreadTimerRows {
    async fn upsert_state_timer(&self, _: &StateTimerRecord) -> Result<(), PersistenceError> {
        Ok(())
    }

    async fn delete_state_timer(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<(), PersistenceError> {
        Ok(())
    }

    async fn list_state_timers(&self, _: &str) -> Result<Vec<StateTimerRecord>, PersistenceError> {
        Err(PersistenceError::Storage("unread".to_string()))
    }
}

/// `tenant`'s list as [`TENANT`]'s verified operator, from the server's own
/// router: past the platform's checks, one of which reads the store that some
/// tests fail.
async fn list_as_operator(state: &PlatformState, tenant: &str) -> (StatusCode, String) {
    let mut request = Request::get(format!("/api/tenants/{tenant}/pending-work"))
        .body(Body::empty())
        .expect("the request builds");
    request
        .extensions_mut()
        .insert(temper_authz::AuthenticatedRequestContext::new(
            TenantId::new(TENANT),
            SecurityContext::from_resolved_identity("operator", "operator", None),
        ));
    let response = temper_server::build_router(state.server.clone())
        .oneshot(request)
        .await
        .expect("the router answers");
    let status = response.status();
    (status, common::http::body_string(response).await)
}
