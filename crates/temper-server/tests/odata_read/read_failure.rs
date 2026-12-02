//! A record read whose store read fails answers 503, never 404: a caller that
//! takes 404 to mean "there is none" must not act on a read that failed.

use super::*;

const ID: &str = "ord-unreadable";
const PERSISTENCE_ID: &str = "default:Order:ord-unreadable";

/// A record written through one server, and a second server over the same
/// store that holds no actor for it, so its read goes to the store.
async fn cold_reader(seed: u64, name: &str) -> (ServerState, SimEventStore) {
    let (writer, sim) = build_default_state(seed, &format!("{name}-writer"));
    dispatch(
        &writer,
        &TenantId::default(),
        "Order",
        ID,
        "AddItem",
        serde_json::json!({ "ProductId": "p1" }),
    )
    .await
    .expect("the record is written");
    let reader = common::build_default_state_with_store(sim.clone(), &format!("{name}-reader"));
    install_order_crud_test_policy(&reader);
    (reader, sim)
}

#[tokio::test]
async fn a_failed_store_read_answers_unavailable_not_not_found() {
    let (reader, sim) = cold_reader(4721, "odata-read-fails").await;

    sim.fail_next_reads(PERSISTENCE_ID, 8);
    let (status, body) = get_json(&reader, &format!("/tdata/Orders('{ID}')")).await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "a failed read is not a missing record: {body:?}"
    );
    assert_ne!(body["error"]["code"], "ResourceNotFound", "{body:?}");

    sim.fail_next_reads(PERSISTENCE_ID, 0);
    let (status, body) = get_json(&reader, &format!("/tdata/Orders('{ID}')")).await;
    assert_eq!(status, StatusCode::OK, "the store answers again: {body:?}");
}

#[tokio::test]
async fn a_missing_record_still_answers_not_found() {
    let (reader, _sim) = cold_reader(4722, "odata-read-missing").await;

    let (status, body) = get_json(&reader, "/tdata/Orders('ord-never-written')").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body:?}");
    assert_eq!(body["error"]["code"], "ResourceNotFound", "{body:?}");
}
