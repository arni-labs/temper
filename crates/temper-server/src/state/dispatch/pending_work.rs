//! The work a tenant's saved rows hold: its state timers, its scheduled
//! actions and calls' deadlines, and the follow-ons its moves still owe.
//!
//! [`ServerState::pending_work`] reads the rows a boot reads and describes
//! each without what it stores: no parameters, fields, trigger arguments or
//! saved caller. What the rows can't show is listed with the route
//! (`api::pending_work`).

use serde::Serialize;
use temper_authz::{PrincipalKind, SecurityContext};
use temper_runtime::persistence::{
    FOLLOW_ON_ARM_PREFIX, PersistenceError, ScheduledActionRecord, StateTimerRecord,
};
use temper_runtime::tenant::TenantId;

use crate::identity::hash_token;
use crate::request_context::armed_by::decode_armed_by;
use crate::request_context::calls::called_integration;
use crate::request_context::follow_ons::OwedFollowOns;
use crate::state::ServerState;

/// How many characters of a hash an id shows: enough to tell ids apart.
const HASH_SHOWN: usize = 12;

/// The shortest run of hex digits taken for a hash: a SHA-1. A UUID's 32 are
/// shown whole.
const HASH_CHARS: usize = 40;

/// What kind of row holds the work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Work {
    /// An armed `[[state_timeout]]`.
    StateTimer,
    /// A `schedule(...)` or `schedule_at(...)` action.
    Schedule,
    /// The deadline of a module call that names an `on_failure`.
    CallDeadline,
    /// What a committed move still owes.
    FollowOn,
}

/// What kind of caller set the work: nothing that names one of them.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub(crate) struct SetterKind {
    kind: PrincipalKind,
    agent_type: Option<String>,
    agent_type_verified: bool,
    role: Option<String>,
}

/// Who set the work, and whom it acts for.
#[derive(Debug, Serialize)]
pub(crate) struct Setter {
    #[serde(flatten)]
    pub(crate) kind: SetterKind,
    id: String,
    acting_for: Option<String>,
}

/// Which ids the setter's saved credential keeps, never the ids.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub(crate) struct KeptIds {
    agent_credential_id: bool,
    grant_id: bool,
}

/// One thing a follow-on row may send. A reaction runs only if its `when`
/// still holds.
#[derive(Debug, Serialize)]
#[serde(tag = "what", rename_all = "snake_case")]
pub(crate) enum Sends {
    /// A reaction's move, and the principal it declares, if any.
    Reaction {
        entity_type: String,
        action: String,
        runs_as: Option<String>,
    },
    /// A spawned child, and its first action, if any.
    Child {
        entity_type: String,
        action: Option<String>,
    },
    /// A custom effect an integration runs on.
    Effect { name: String },
}

/// One saved row, without what it stores.
#[derive(Debug, Serialize)]
pub(crate) struct PendingWork {
    pub(crate) work: Work,
    pub(crate) entity_type: String,
    entity_id: String,
    arm_id: String,
    /// The action it fires: for a state timer, the one its state declares
    /// now (None when it declares no timeout); for a follow-on, the move
    /// that owes it.
    pub(crate) action: Option<String>,
    /// When it is due; for a follow-on, when its move was made.
    due_at: Option<String>,
    /// None when the row names no one, or its saved caller can't be read.
    pub(crate) setter: Option<Setter>,
    /// None when `setter` is.
    pub(crate) credential: Option<KeptIds>,
    /// What a follow-on row may send; None for other work, and for a
    /// follow-on row that can't be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    sends: Option<Vec<Sends>>,
}

impl ServerState {
    /// The work `tenant`'s saved rows hold, by record. A cancelled schedule
    /// never fires, so it is left out; a row whose caller can't be read is
    /// not. This changes no row.
    ///
    /// # Errors
    ///
    /// A store the server doesn't have, or a read that failed: the list is
    /// whole or it is an error.
    pub(crate) async fn pending_work(
        &self,
        tenant: &TenantId,
    ) -> Result<Vec<PendingWork>, PersistenceError> {
        let timer_rows = self
            .timer_rows_for_tenant(tenant.as_str())
            .await
            .ok_or_else(|| PersistenceError::Storage("no store of state timer rows".into()))?;
        let (events, _backend) = self
            .event_journal()
            .ok_or_else(|| PersistenceError::Storage("no event store".into()))?;
        let timers = timer_rows.list_state_timers(tenant.as_str()).await?;
        let scheduled = events.list_scheduled_actions(tenant.as_str()).await?;

        let timeouts = self
            .declared_state_timeouts(std::slice::from_ref(tenant))
            .pop()
            .map(|(_, timeouts)| timeouts)
            .unwrap_or_default();
        let mut work: Vec<PendingWork> = timers
            .into_iter()
            .map(|row| {
                let action = timeouts
                    .get(&(row.entity_type.clone(), row.state.clone()))
                    .map(|timeout| timeout.on_timeout.clone());
                state_timer(row, action)
            })
            .chain(
                scheduled
                    .into_iter()
                    .filter(|row| !row.action.is_empty())
                    .map(scheduled_action),
            )
            .collect();
        work.sort_by(|a, b| {
            (&a.entity_type, &a.entity_id, a.work, &a.arm_id).cmp(&(
                &b.entity_type,
                &b.entity_id,
                b.work,
                &b.arm_id,
            ))
        });
        Ok(work)
    }
}

fn state_timer(row: StateTimerRecord, action: Option<String>) -> PendingWork {
    let (setter, credential) = set_by(&row.armed_by);
    PendingWork {
        work: Work::StateTimer,
        entity_type: row.entity_type,
        entity_id: short_id(&row.entity_id),
        arm_id: short_id(&row.arm_id),
        action,
        due_at: row.due_at,
        setter,
        credential,
        sends: None,
    }
}

fn scheduled_action(row: ScheduledActionRecord) -> PendingWork {
    let (work, arm_id, (setter, credential), sends) =
        if let Some(key) = row.arm_id.strip_prefix(FOLLOW_ON_ARM_PREFIX) {
            // The rest of the id is the move's key, which its caller may have
            // chosen, so it shows as a hash.
            let key = &hash_token(key)[..HASH_SHOWN];
            let owed = serde_json::from_str::<OwedFollowOns>(&row.armed_by).ok();
            (
                Work::FollowOn,
                format!("{FOLLOW_ON_ARM_PREFIX}{key}…"),
                owed.as_ref()
                    .map_or((None, None), |owed| set_by(&owed.caller)),
                owed.map(sends),
            )
        } else {
            let work = match called_integration(&row.arm_id) {
                Some(_) => Work::CallDeadline,
                None => Work::Schedule,
            };
            (work, short_id(&row.arm_id), set_by(&row.armed_by), None)
        };
    PendingWork {
        work,
        entity_type: row.entity_type,
        entity_id: short_id(&row.entity_id),
        arm_id,
        action: Some(row.action),
        due_at: Some(row.due_at),
        setter,
        credential,
        sends,
    }
}

/// Who a saved caller is and which ids its credential keeps.
fn set_by(armed_by: &str) -> (Option<Setter>, Option<KeptIds>) {
    let Some(SecurityContext {
        principal,
        credential,
        ..
    }) = decode_armed_by(armed_by)
        .ok()
        .and_then(|caller| caller.security_ctx)
    else {
        return (None, None);
    };
    // As Cedar reads it: the principal's attribute, and only `true`.
    let agent_type_verified =
        principal.attributes.get("agentTypeVerified") == Some(&serde_json::Value::Bool(true));
    let setter = Setter {
        kind: SetterKind {
            kind: principal.kind,
            agent_type: principal.agent_type,
            agent_type_verified,
            role: principal.role,
        },
        id: short_id(&principal.id),
        acting_for: principal.acting_for.as_deref().map(short_id),
    };
    let kept = KeptIds {
        agent_credential_id: credential
            .as_ref()
            .is_some_and(|credential| credential.agent_credential_id.is_some()),
        grant_id: credential.is_some_and(|credential| credential.grant_id.is_some()),
    };
    (Some(setter), Some(kept))
}

/// What a follow-on row may send: types, actions and names its specs declare.
fn sends(owed: OwedFollowOns) -> Vec<Sends> {
    let reactions = owed.reactions.into_iter().map(|rule| Sends::Reaction {
        entity_type: rule.then.entity_type,
        action: rule.then.action,
        runs_as: rule.principal,
    });
    let children = owed.spawn_requests.into_iter().map(|child| Sends::Child {
        entity_type: child.entity_type,
        action: child.initial_action,
    });
    let effects = owed
        .custom_effects
        .into_iter()
        .map(|name| Sends::Effect { name });
    reactions.chain(children).chain(effects).collect()
}

/// `id` with each hash in it cut to its first [`HASH_SHOWN`] characters: a
/// record's or a principal's id can be one.
fn short_id(id: &str) -> String {
    let mut short = String::with_capacity(id.len());
    let mut rest = id;
    while !rest.is_empty() {
        let hex = rest
            .find(|c: char| !c.is_ascii_hexdigit())
            .unwrap_or(rest.len());
        let (run, after) = rest.split_at(hex);
        if hex >= HASH_CHARS {
            short.push_str(&run[..HASH_SHOWN]);
            short.push('…');
        } else {
            short.push_str(run);
        }
        let next = after
            .find(|c: char| c.is_ascii_hexdigit())
            .unwrap_or(after.len());
        short.push_str(&after[..next]);
        rest = &after[next..];
    }
    short
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_id_shows_the_start_of_each_hash_and_the_rest_whole() {
        let hash = hash_token("a key");
        let start = &hash[..HASH_SHOWN];
        assert_eq!(short_id(&hash), format!("{start}…"));
        assert_eq!(
            short_id(&format!("{hash}:{hash}-é")),
            format!("{start}…:{start}…-é")
        );
        assert_eq!(
            short_id(&hash[..HASH_CHARS].to_uppercase()).chars().count(),
            13
        );
        for whole in [
            "",
            "job-1",
            "Waiting-3",
            "é",
            &hash[..HASH_CHARS - 1],
            "0192f0c1-7d3e-7a52-9b1c-0f6a2b3c4d5e",
        ] {
            assert_eq!(short_id(whole), whole);
        }
    }

    #[test]
    fn a_calls_deadline_is_told_from_a_schedule() {
        let row = |arm_id: &str| ScheduledActionRecord {
            tenant: "default".into(),
            entity_type: "Job".into(),
            entity_id: "job-1".into(),
            arm_id: arm_id.into(),
            action: "Run".into(),
            due_at: "2026-12-01T00:10:00+00:00".into(),
            armed_by: "{}".into(),
        };
        assert_eq!(scheduled_action(row("12.0")).work, Work::Schedule);
        assert_eq!(
            scheduled_action(row("12.call:lookup")).work,
            Work::CallDeadline
        );
        // A follow-on stays in the list when what it owes can't be read.
        let follow = scheduled_action(row("follow:key"));
        assert_eq!(follow.work, Work::FollowOn);
        assert!(follow.setter.is_none() && follow.sends.is_none());
    }
}
