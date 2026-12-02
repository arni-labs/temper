//! An adapter call is made with every secret its settings name, or it fails
//! by the names of those that are not set.
//!
//! `Send` calls a service through the `http` adapter. The service keeps each
//! request it gets, so a call that was not made leaves none.

use std::sync::Arc;
use std::time::Duration;

use temper_runtime::ActorSystem;
use temper_runtime::tenant::TenantId;
use temper_server::ServerState;
use temper_server::registry::SpecRegistry;
use temper_server::request_context::AgentContext;
use temper_server::secrets::SecretsVault;
use temper_server::state::DispatchExtOptions;
use temper_spec::csdl::parse_csdl;
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers};

const TENANT: &str = "notices";

/// The value of a secret that is set: no error may repeat it.
const SET_VALUE: &str = "value-of-a-set-secret";

const CSDL_XML: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<edmx:Edmx Version="4.0" xmlns:edmx="http://docs.oasis-open.org/odata/ns/edmx">
  <edmx:DataServices>
    <Schema Namespace="Temper.Notices" xmlns="http://docs.oasis-open.org/odata/ns/edm">
      <EntityType Name="Notice">
        <Key><PropertyRef Name="Id"/></Key>
        <Property Name="Id" Type="Edm.String" Nullable="false"/>
        <Property Name="error" Type="Edm.String"/>
      </EntityType>
      <EntityContainer Name="Container">
        <EntitySet Name="Notices" EntityType="Temper.Notices.Notice"/>
      </EntityContainer>
    </Schema>
  </edmx:DataServices>
</edmx:Edmx>"#;

const NOTICE_IOA: &str = r#"
[automaton]
name = "Notice"
states = ["Draft", "Sending", "Sent", "NotSent", "Failed"]
initial = "Draft"

[[state]]
name = "error"
type = "string"
initial = ""

[[action]]
name = "Send"
kind = "input"
from = ["Draft"]
to = "Sending"

[[action.triggers]]
name = "send"
kind = "adapter"
adapter = "http"
on_success = "Answered"
@ON_FAILURE@
config = { @SETTINGS@ }

[[action]]
name = "Answered"
kind = "input"
from = ["Sending"]
to = "Sent"

[[action]]
name = "Refused"
kind = "input"
from = ["Sending"]
to = "NotSent"
params = ["error", "error_message", "integration"]

[[action]]
name = "Fail"
kind = "internal"
from = ["Sending"]
to = "Failed"
params = ["error", "error_message", "trigger_action"]
"#;

/// What one `Send` left: its record's status and error, the trigger failures
/// its caller was told of, and the requests the service got.
struct Sent {
    status: String,
    error: String,
    told: Vec<String>,
    requests: Vec<Request>,
}

/// Make one `Send` whose trigger has `settings` (`@URL@` is the service) and,
/// if `on_failure`, names `Refused` as its failure action.
async fn send(settings: &str, on_failure: bool, vault: Option<SecretsVault>) -> Sent {
    let service = MockServer::start().await;
    Mock::given(matchers::any())
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(&service)
        .await;
    let ioa = NOTICE_IOA
        .replace(
            "@ON_FAILURE@",
            if on_failure {
                "on_failure = \"Refused\""
            } else {
                ""
            },
        )
        .replace("@SETTINGS@", settings)
        .replace("@URL@", &service.uri());
    let mut registry = SpecRegistry::new();
    registry
        .try_register_tenant(
            TENANT,
            parse_csdl(CSDL_XML).expect("CSDL parses"),
            CSDL_XML.to_string(),
            &[("Notice", &ioa)],
        )
        .expect("the spec registers");
    let mut state = ServerState::from_registry(ActorSystem::new("adapter-settings"), registry);
    state
        .authz
        .reload_tenant_policies(TENANT, "permit(principal, action, resource);")
        .expect("the policy loads");
    state.secrets_vault = vault.map(Arc::new);

    let tenant = TenantId::new(TENANT);
    let answer = state
        .dispatch_tenant_action_ext(
            &tenant,
            "Notice",
            "n1",
            "Send",
            serde_json::json!({}),
            DispatchExtOptions {
                agent_ctx: &AgentContext::for_service("adapter-settings-test"),
                await_integration: true,
                await_reactions: true,
            },
        )
        .await
        .expect("Send dispatches");
    assert!(answer.success, "Send commits: {:?}", answer.error);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let record = loop {
        let record = state
            .get_tenant_entity_state(&tenant, "Notice", "n1")
            .await
            .expect("the notice")
            .state;
        if record.status != "Sending" {
            break record;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the call never ended"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    Sent {
        status: record.status,
        error: record.fields["error"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        told: answer.trigger_failures,
        requests: service.received_requests().await.expect("requests kept"),
    }
}

fn vault(secrets: &[(&str, &str)]) -> SecretsVault {
    let vault = SecretsVault::new(&[7; 32]);
    for (name, value) in secrets {
        vault.cache_secret(TENANT, name, value.to_string());
    }
    vault
}

/// Wherever the name is in the settings, the call is not made, and the
/// record's failure action is told the name.
#[tokio::test(flavor = "multi_thread")]
async fn an_adapter_call_needs_every_secret_its_settings_name() {
    for settings in [
        r#"url = "@URL@/send", bearer_token = "{secret:send_token}""#,
        r#"url = "@URL@/send", authorization = "Key {secret:send_token}""#,
        r#"url = "@URL@/send?key={secret:send_token}""#,
        r#"url = "@URL@/send", bearer_token = "{secret:set_token}{secret:send_token}""#,
    ] {
        for (on_failure, ends) in [(true, "NotSent"), (false, "Failed")] {
            let sent = send(
                settings,
                on_failure,
                Some(vault(&[("set_token", SET_VALUE)])),
            )
            .await;
            let case = format!("{settings}, on_failure {on_failure}: {}", sent.error);
            assert_eq!(sent.requests.len(), 0, "{case}");
            assert_eq!(sent.status, ends, "{case}");
            assert_eq!(sent.told.is_empty(), on_failure, "{case}: {:?}", sent.told);
            for error in sent.told.iter().chain([&sent.error]) {
                assert!(error.contains("send_token"), "{case}: {error}");
                assert!(!error.contains("set_token"), "{case}: {error}");
                assert!(!error.contains(SET_VALUE), "{case}: {error}");
            }
        }
    }
}

/// Every name is told, once each, and a server with no vault has none set.
#[tokio::test(flavor = "multi_thread")]
async fn an_adapter_call_is_told_each_name_once() {
    let settings = r#"url = "@URL@/send", bearer_token = "{secret:b_token}{secret:a_token}", note = "{secret:b_token}""#;
    for vault in [Some(vault(&[])), None] {
        let has_vault = vault.is_some();
        let sent = send(settings, true, vault).await;
        assert_eq!(sent.requests.len(), 0, "vault {has_vault}: {}", sent.error);
        assert!(
            sent.error.ends_with("a_token, b_token"),
            "vault {has_vault}: {}",
            sent.error
        );
    }
}

/// A call whose secrets are all set is made with their values, whatever text
/// a value holds, and one that names no secret needs no vault.
#[tokio::test(flavor = "multi_thread")]
async fn an_adapter_call_is_made_with_its_secrets() {
    for value in [SET_VALUE, "{secret:not_a_name}"] {
        let sent = send(
            r#"url = "@URL@/send", bearer_token = "{secret:send_token}""#,
            true,
            Some(vault(&[("send_token", value)])),
        )
        .await;
        assert_eq!(sent.status, "Sent", "{}", sent.error);
        assert_eq!(sent.requests.len(), 1);
        assert_eq!(
            sent.requests[0].headers["authorization"],
            format!("Bearer {value}")
        );
    }

    let sent = send(r#"url = "@URL@/send""#, true, None).await;
    assert_eq!(sent.status, "Sent", "{}", sent.error);
    assert_eq!(sent.requests.len(), 1);
}
