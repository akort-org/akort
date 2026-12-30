//! Daemon-internal helpers for owner-only `ActionPrompt` requests (no MCP tools or agent RPCs).

use akort_daemon_mission::mission;
use akort_proto::v1;

use crate::clock::ts;
use crate::error::{Rejection, invalid};
use crate::state::agent_state;
use crate::storage::Tx;

#[derive(Debug, Clone)]
pub struct ActionPromptSpec {
    pub dedup_key: String,
    pub category: String,
    pub severity: v1::PromptSeverity,
    pub surface: v1::PromptSurface,
    pub title: String,
    pub body: String,
    pub details: Vec<v1::PromptDetail>,
    pub actions: Vec<v1::PromptAction>,
    pub blocking: bool,
    pub source_id: String,
    pub origin: v1::RequestOrigin,
}

pub fn find_open_by_dedup_key(tx: &Tx, dedup_key: &str) -> Option<v1::Ref> {
    tx.rows::<v1::OwnerRequest>().values().find_map(|request| {
        if request.resolution.is_some() {
            return None;
        }
        match request.body.as_ref() {
            Some(v1::owner_request::Body::ActionPrompt(prompt))
                if prompt.dedup_key == dedup_key =>
            {
                request.r#ref.clone()
            }
            _ => None,
        }
    })
}

pub fn is_denied_for_dedup_keys(tx: &Tx, dedup_keys: &[String], deny_action_id: &str) -> bool {
    if dedup_keys.is_empty() {
        return false;
    }
    tx.rows::<v1::OwnerRequest>().values().any(|request| {
        let Some(v1::owner_request::Body::ActionPrompt(prompt)) = request.body.as_ref() else {
            return false;
        };
        if !dedup_keys.iter().any(|key| key == &prompt.dedup_key) {
            return false;
        }
        matches!(
            request
                .resolution
                .as_ref()
                .and_then(|res| res.answer.as_ref())
                .and_then(|ans| ans.answer.as_ref()),
            Some(v1::request_answer::Answer::OptionKey(key)) if key == deny_action_id
        )
    })
}

fn park_if_blocking_and_live(
    tx: &mut Tx,
    source_id: &str,
    blocking: bool,
) -> Result<bool, Rejection> {
    if !blocking {
        return Ok(false);
    }
    let live = tx
        .get::<v1::Agent>(source_id)
        .and_then(agent_state)
        .is_some_and(|state| {
            !matches!(
                state,
                v1::AgentState::Done | v1::AgentState::Failed | v1::AgentState::Stopped
            )
        });
    if live {
        mission::set_agent_state(tx, source_id, v1::AgentState::NeedsYou)?;
        if let Some(mission_id) = mission::mission_of_agent(tx.state(), source_id) {
            mission::refresh_mission(tx, &mission_id);
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn emit_or_reuse_action_prompt(
    tx: &mut Tx,
    spec: ActionPromptSpec,
) -> Result<v1::Ref, Rejection> {
    let body = v1::ActionPromptBody {
        dedup_key: spec.dedup_key,
        category: spec.category,
        severity: Some(spec.severity as i32),
        surface: Some(spec.surface as i32),
        title: spec.title,
        body: spec.body,
        details: spec.details,
        actions: spec.actions,
    };
    if let Err(error) = akort_proto::validate_action_prompt_body(&body) {
        tracing::warn!(dedup_key = %body.dedup_key, %error, "rejecting invalid action prompt body");
        return Err(invalid());
    }
    if let Some(existing) = find_open_by_dedup_key(tx, &body.dedup_key) {
        // Answering wakes only the prompt's own source, so parking any other agent here would strand it.
        let owns_prompt = tx
            .get::<v1::OwnerRequest>(&existing.id)
            .is_some_and(|request| request.source_id == spec.source_id);
        if owns_prompt {
            park_if_blocking_and_live(tx, &spec.source_id, spec.blocking)?;
        }
        return Ok(existing);
    }

    let id = tx.next_id("action-prompt");
    let reference = tx.make_ref("requests", &id, 1);
    let (source_mission_id, source_mission_title, source_agent_title, source_agent_role) = tx
        .get::<v1::Agent>(&spec.source_id)
        .map_or((None, None, None, None), |agent| {
            let mission_id = mission::mission_of_agent(tx.state(), &spec.source_id);
            let mission_title = mission_id
                .as_deref()
                .and_then(|mid| tx.get::<v1::Mission>(mid))
                .map(|m| m.title.clone());
            (
                mission_id,
                mission_title,
                Some(agent.title.clone()),
                Some(agent.role_key.clone()),
            )
        });
    // Environment route_ref ensures CommandAction::AnswerRequest blocks agents from answering their own prompts.
    let request = v1::OwnerRequest {
        r#ref: Some(reference.clone()),
        source_id: spec.source_id.clone(),
        origin: Some(spec.origin as i32),
        route_ref: Some(tx.make_ref("environments", tx.env, 1)),
        blocking: spec.blocking,
        created_at: Some(ts(tx.now)),
        body: Some(v1::owner_request::Body::ActionPrompt(body)),
        resolution: None,
        source_mission_id: source_mission_id.clone(),
        source_mission_title,
        source_agent_title,
        source_agent_role,
    };
    if let Err(error) = akort_proto::validate_action_prompt_owner_request_budget(&request) {
        tracing::warn!(
            source_id = %request.source_id,
            %error,
            "rejecting oversized action prompt owner request"
        );
        return Err(invalid());
    }
    tx.put(request);
    let refreshed = park_if_blocking_and_live(tx, &spec.source_id, spec.blocking)?;
    if !refreshed && let Some(mission_id) = source_mission_id {
        mission::refresh_mission(tx, &mission_id);
    }
    Ok(reference)
}

#[cfg(test)]
mod tests {
    use akort_daemon_authz::authz::{CommandAction, authorize_command_with_sql};

    use super::*;
    use crate::Actor;
    use crate::daemon::test_support::{TempDir, open_seeded};
    use crate::fixture::ids;
    use crate::state::Entity;

    async fn host_tx<T: Send + 'static>(
        daemon: &crate::AkortDaemon,
        f: impl FnOnce(&mut Tx) -> Result<T, Rejection> + Send + 'static,
    ) -> Result<T, Rejection> {
        daemon.host(f).await.expect("host")
    }

    fn action(
        id: &str,
        label: &str,
        style: v1::PromptActionStyle,
        keeps_open: bool,
        behavior: v1::prompt_action::Behavior,
    ) -> v1::PromptAction {
        v1::PromptAction {
            action_id: id.to_owned(),
            label: label.to_owned(),
            style: Some(style as i32),
            keeps_open,
            behavior: Some(behavior),
        }
    }

    fn sample_spec(dedup_key: &str, source_id: &str, blocking: bool) -> ActionPromptSpec {
        use v1::{PromptActionStyle as S, prompt_action::Behavior as B};
        let detail = |label: &str, value: &str| v1::PromptDetail {
            label: label.to_owned(),
            value: value.to_owned(),
            monospace: false,
        };
        ActionPromptSpec {
            dedup_key: dedup_key.to_owned(),
            category: "browser.extension".to_owned(),
            severity: v1::PromptSeverity::ActionRequired,
            surface: v1::PromptSurface::NeedsYou,
            title: "Browser extension disconnected".to_owned(),
            body: "Reconnect the browser extension to continue.".to_owned(),
            details: vec![detail("Profile", "default")],
            actions: vec![
                action("retry", "Retry", S::Primary, false, B::Resolve(true)),
                action("deny", "Deny", S::Secondary, false, B::Resolve(true)),
                action(
                    "open_settings",
                    "Settings",
                    S::Ghost,
                    true,
                    B::NavigateRoute("settings:tools#browser".to_owned()),
                ),
                action(
                    "open_docs",
                    "Docs",
                    S::Ghost,
                    true,
                    B::OpenDocUrl("https://akort.dev/docs/browser".to_owned()),
                ),
            ],
            blocking,
            source_id: source_id.to_owned(),
            origin: v1::RequestOrigin::OwnerEscalation,
        }
    }

    fn answer_req(request_id: &str, answer: Option<v1::RequestAnswer>) -> v1::AnswerRequestRequest {
        v1::AnswerRequestRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: akort_proto::new_request_id(),
                expected_revision: 0,
                target: Some(v1::Target {
                    environment_id: ids::ENV_LOCAL.to_owned(),
                    mission_id: Some(ids::MISSION_LIVE.to_owned()),
                    ..Default::default()
                }),
                device_id: "desktop-local".to_owned(),
            }),
            request_id: request_id.to_owned(),
            answer,
        }
    }

    fn option_answer(key: &str) -> Option<v1::RequestAnswer> {
        Some(v1::RequestAnswer {
            answer: Some(v1::request_answer::Answer::OptionKey(key.to_owned())),
        })
    }

    fn state_of(daemon: &crate::AkortDaemon, agent_id: &str) -> Option<v1::AgentState> {
        daemon.read(|s| s.get::<v1::Agent>(agent_id).and_then(agent_state))
    }

    async fn prepare_agent(daemon: &crate::AkortDaemon) {
        host_tx(daemon, |tx| {
            let open: Vec<v1::OwnerRequest> = tx
                .rows::<v1::OwnerRequest>()
                .values()
                .filter(|r| r.source_id == ids::AGENT_LOCATION_STREAM && r.resolution.is_none())
                .cloned()
                .collect();
            for mut req in open {
                req.resolution = Some(v1::RequestResolution {
                    actor_id: "owner".to_owned(),
                    device_id: "desktop-local".to_owned(),
                    resolved_at: Some(ts(tx.now)),
                    answer: option_answer("ok"),
                });
                tx.put(req);
            }
            mission::set_agent_state(tx, ids::AGENT_LOCATION_STREAM, v1::AgentState::Running)?;
            mission::refresh_mission(tx, ids::MISSION_LIVE);
            Ok(())
        })
        .await
        .expect("prepare agent");
    }

    #[tokio::test]
    async fn emit_dedup_retry_and_deny_flow() {
        let dir = TempDir::new("action-prompt-flow");
        let daemon = open_seeded(&dir);
        prepare_agent(&daemon).await;

        let (m_title, a_title, a_role, base_count) = daemon.read(|state| {
            let m = state
                .get::<v1::Mission>(ids::MISSION_LIVE)
                .expect("mission");
            let a = state
                .get::<v1::Agent>(ids::AGENT_LOCATION_STREAM)
                .expect("agent");
            (
                m.title.clone(),
                a.title.clone(),
                a.role_key.clone(),
                m.request_count,
            )
        });

        let first = host_tx(&daemon, |tx| {
            emit_or_reuse_action_prompt(
                tx,
                sample_spec("ext:disc:1", ids::AGENT_LOCATION_STREAM, true),
            )
        })
        .await
        .expect("emit first");
        assert_eq!(first.kind, "requests");

        daemon.read(|state| {
            let stored = state.get::<v1::OwnerRequest>(&first.id).expect("stored");
            let route = stored.route_ref.as_ref().expect("route_ref");
            assert_eq!(
                (
                    route.kind.as_str(),
                    route.id.as_str(),
                    route.revision,
                    route.environment_id.as_str()
                ),
                ("environments", ids::ENV_LOCAL, 1, ids::ENV_LOCAL)
            );
            assert_eq!(stored.source_mission_id.as_deref(), Some(ids::MISSION_LIVE));
            assert_eq!(
                stored.source_mission_title.as_deref(),
                Some(m_title.as_str())
            );
            assert_eq!(stored.source_agent_title.as_deref(), Some(a_title.as_str()));
            assert_eq!(stored.source_agent_role.as_deref(), Some(a_role.as_str()));
            assert_eq!(
                state
                    .get::<v1::Mission>(ids::MISSION_LIVE)
                    .expect("mission")
                    .request_count,
                base_count + 1
            );
            let hits = mission::search(
                state,
                ids::ENV_LOCAL,
                "Browser extension",
                &[v1::SearchKind::Request],
            );
            assert!(
                hits.iter()
                    .any(|(_, h)| h.label == "Browser extension disconnected")
            );
        });
        assert_eq!(
            state_of(&daemon, ids::AGENT_LOCATION_STREAM),
            Some(v1::AgentState::NeedsYou)
        );

        let reused = host_tx(&daemon, |tx| {
            mission::set_agent_state(tx, ids::AGENT_LOCATION_STREAM, v1::AgentState::Running)?;
            emit_or_reuse_action_prompt(
                tx,
                sample_spec("ext:disc:1", ids::AGENT_LOCATION_STREAM, true),
            )
        })
        .await
        .expect("reuse open");
        assert_eq!(reused.id, first.id);
        assert_eq!(
            state_of(&daemon, ids::AGENT_LOCATION_STREAM),
            Some(v1::AgentState::NeedsYou)
        );

        let retry = answer_req(&first.id, option_answer("retry"));
        host_tx(&daemon, move |tx| {
            mission::answer_request(tx, &retry).map(|_| ())
        })
        .await
        .expect("answer retry");
        assert_eq!(
            state_of(&daemon, ids::AGENT_LOCATION_STREAM),
            Some(v1::AgentState::Running)
        );

        let second = host_tx(&daemon, |tx| {
            assert!(!is_denied_for_dedup_keys(
                tx,
                &["ext:disc:1".to_owned()],
                "deny"
            ));
            emit_or_reuse_action_prompt(
                tx,
                sample_spec("ext:disc:1", ids::AGENT_LOCATION_STREAM, true),
            )
        })
        .await
        .expect("emit fresh after retry");
        assert_ne!(second.id, first.id);

        let deny = answer_req(&second.id, option_answer("deny"));
        host_tx(&daemon, move |tx| {
            mission::answer_request(tx, &deny).map(|_| ())
        })
        .await
        .expect("answer deny");
        let denied = host_tx(&daemon, |tx| {
            Ok(is_denied_for_dedup_keys(
                tx,
                &["ext:disc:1".to_owned(), "other:key".to_owned()],
                "deny",
            ))
        })
        .await
        .expect("check denied");
        assert!(denied);
    }

    #[tokio::test]
    async fn cross_agent_reuse_never_strands_the_second_agent() {
        let dir = TempDir::new("action-prompt-cross-agent");
        let daemon = open_seeded(&dir);
        prepare_agent(&daemon).await;
        let (source, other) = (ids::AGENT_LOCATION_STREAM, ids::AGENT_MAP_VIEW);
        assert_eq!(state_of(&daemon, other), Some(v1::AgentState::Running));

        let first = host_tx(&daemon, move |tx| {
            emit_or_reuse_action_prompt(tx, sample_spec("ext:shared:1", source, true))
        })
        .await
        .expect("emit");
        let reused = host_tx(&daemon, move |tx| {
            emit_or_reuse_action_prompt(tx, sample_spec("ext:shared:1", other, true))
        })
        .await
        .expect("reuse from another agent");
        assert_eq!(reused.id, first.id);
        assert_eq!(state_of(&daemon, source), Some(v1::AgentState::NeedsYou));
        assert_eq!(state_of(&daemon, other), Some(v1::AgentState::Running));

        let retry = answer_req(&first.id, option_answer("retry"));
        host_tx(&daemon, move |tx| {
            mission::answer_request(tx, &retry).map(|_| ())
        })
        .await
        .expect("answer retry");
        assert_eq!(state_of(&daemon, source), Some(v1::AgentState::Running));
        assert_eq!(state_of(&daemon, other), Some(v1::AgentState::Running));
    }

    #[tokio::test]
    async fn answer_request_rejects_invalid_action_prompt_answers() {
        let dir = TempDir::new("action-prompt-answers");
        let daemon = open_seeded(&dir);
        prepare_agent(&daemon).await;

        let req_ref = host_tx(&daemon, |tx| {
            emit_or_reuse_action_prompt(
                tx,
                sample_spec("ext:disc:2", ids::AGENT_LOCATION_STREAM, true),
            )
        })
        .await
        .expect("emit");

        let bad_answers = [
            option_answer("missing"),
            option_answer("open_settings"),
            option_answer("open_docs"),
            Some(v1::RequestAnswer {
                answer: Some(v1::request_answer::Answer::Approval(
                    v1::ApprovalDecision::AllowOnce as i32,
                )),
            }),
            Some(v1::RequestAnswer {
                answer: Some(v1::request_answer::Answer::CustomRef(v1::Ref {
                    kind: "docs".to_owned(),
                    id: "d-1".to_owned(),
                    revision: 1,
                    environment_id: ids::ENV_LOCAL.to_owned(),
                })),
            }),
            Some(v1::RequestAnswer { answer: None }),
            None,
        ];
        for bad in bad_answers {
            let req = answer_req(&req_ref.id, bad);
            assert!(
                host_tx(&daemon, move |tx| mission::answer_request(tx, &req)
                    .map(|_| ()))
                .await
                .is_err()
            );
        }
    }

    #[tokio::test]
    async fn agents_cannot_answer_and_kernel_rejects_invalid_body() {
        let dir = TempDir::new("action-prompt-authz");
        let daemon = open_seeded(&dir);
        prepare_agent(&daemon).await;

        let req_ref = host_tx(&daemon, |tx| {
            emit_or_reuse_action_prompt(
                tx,
                sample_spec("ext:disc:3", ids::AGENT_LOCATION_STREAM, true),
            )
        })
        .await
        .expect("emit");

        daemon.read(|state| {
            let agent = state
                .get::<v1::Agent>(ids::AGENT_LOCATION_STREAM)
                .expect("agent");
            let pin_gen = state
                .get::<v1::Pin>(ids::AGENT_LOCATION_STREAM)
                .map(|p| p.generation)
                .unwrap_or(1);
            let owner_epoch = state
                .internal
                .missions
                .get(ids::MISSION_LIVE)
                .map(|m| m.owner_epoch)
                .unwrap_or(1);
            let actor = Actor::agent(
                "tok-1",
                ids::AGENT_LOCATION_STREAM,
                &agent.role_key,
                ids::MISSION_LIVE,
                owner_epoch,
                pin_gen,
            );
            let target = v1::Target {
                environment_id: ids::ENV_LOCAL.to_owned(),
                mission_id: Some(ids::MISSION_LIVE.to_owned()),
                ..Default::default()
            };
            let status = authorize_command_with_sql(
                None,
                state,
                &actor,
                &CommandAction::AnswerRequest {
                    request_id: req_ref.id.clone(),
                },
                &target,
            )
            .expect_err("agent must not answer action prompt");
            assert_eq!(status.code(), tonic::Code::PermissionDenied);
            assert!(status.message().contains("not addressed to this agent"));
        });

        let mut bad_row = v1::OwnerRequest {
            r#ref: Some(v1::Ref {
                kind: "requests".to_owned(),
                id: "bad-1".to_owned(),
                revision: 1,
                environment_id: ids::ENV_LOCAL.to_owned(),
            }),
            body: Some(v1::owner_request::Body::ActionPrompt(
                v1::ActionPromptBody::default(),
            )),
            ..Default::default()
        };
        assert!(bad_row.admit().is_err());

        let mut big = sample_spec("ext:oversize:1", ids::AGENT_LOCATION_STREAM, false);
        big.body = "x".repeat(akort_proto::MAX_ACTION_PROMPT_BODY_BYTES);
        big.details = (0..akort_proto::MAX_ACTION_PROMPT_DETAILS)
            .map(|i| v1::PromptDetail {
                label: format!("Detail {i}"),
                value: "v".repeat(akort_proto::MAX_ACTION_PROMPT_DETAIL_VALUE_BYTES),
                monospace: false,
            })
            .collect();
        bad_row.source_id = "s".repeat(3000);
        bad_row.body = Some(v1::owner_request::Body::ActionPrompt(
            v1::ActionPromptBody {
                dedup_key: big.dedup_key,
                category: big.category,
                severity: Some(big.severity as i32),
                surface: Some(big.surface as i32),
                title: big.title,
                body: big.body,
                details: big.details,
                actions: big.actions,
            },
        ));
        assert!(bad_row.admit().is_err());
    }

    #[tokio::test]
    async fn max_budget_prompt_stays_answerable_and_oversized_never_parks() {
        use v1::prompt_action::Behavior;
        const AGENT: &str = ids::AGENT_LOCATION_STREAM;
        const MAX: usize = akort_proto::MAX_ACTION_PROMPT_UNRESOLVED_ROW_BYTES;
        let dir = TempDir::new("action-prompt-budget");
        let daemon = open_seeded(&dir);
        prepare_agent(&daemon).await;

        let option_key = "k".repeat(akort_proto::MAX_ACTION_PROMPT_ACTION_ID_BYTES);
        let resolve_id = option_key.clone();
        let spec = move |key: &str, blocking: bool, pad: usize| {
            let mut spec = sample_spec(key, AGENT, blocking);
            spec.actions[0].action_id = resolve_id.clone();
            spec.details = (0..akort_proto::MAX_ACTION_PROMPT_DETAILS)
                .map(|i| v1::PromptDetail {
                    label: format!("l{i}"),
                    value: "v".repeat(akort_proto::MAX_ACTION_PROMPT_DETAIL_VALUE_BYTES),
                    monospace: false,
                })
                .collect();
            let in_body = pad.min(akort_proto::MAX_ACTION_PROMPT_BODY_BYTES - spec.body.len());
            spec.body.push_str(&"b".repeat(in_body));
            let Some(Behavior::OpenDocUrl(url)) = spec.actions[3].behavior.as_mut() else {
                panic!("fourth action opens a doc url");
            };
            url.push_str(&"u".repeat(pad - in_body));
            spec
        };
        let budget_of = |id: &str| {
            daemon.read(|state| {
                let row = state.get::<v1::OwnerRequest>(id).expect("stored prompt");
                akort_proto::action_prompt_request_budget_bytes(row)
            })
        };

        let probe_spec = spec("ext:budget:0", false, 0);
        let probe = host_tx(&daemon, move |tx| {
            emit_or_reuse_action_prompt(tx, probe_spec)
        })
        .await
        .expect("emit probe");
        let pad = MAX - budget_of(&probe.id);

        let over_spec = spec("ext:budget:1", true, pad + 1);
        host_tx(&daemon, move |tx| {
            assert!(emit_or_reuse_action_prompt(tx, over_spec).is_err());
            assert!(find_open_by_dedup_key(tx, "ext:budget:1").is_none());
            assert_eq!(
                tx.get::<v1::Agent>(AGENT).and_then(agent_state),
                Some(v1::AgentState::Running)
            );
            Ok(())
        })
        .await
        .expect("oversized prompt leaves the transaction untouched");

        let max_spec = spec("ext:budget:2", true, pad);
        let emitted = host_tx(&daemon, move |tx| emit_or_reuse_action_prompt(tx, max_spec))
            .await
            .expect("emit at the budget");
        assert_eq!(budget_of(&emitted.id), MAX);
        assert_eq!(state_of(&daemon, AGENT), Some(v1::AgentState::NeedsYou));

        let answer = answer_req(&emitted.id, option_answer(&option_key));
        host_tx(&daemon, move |tx| {
            static LONG_ACTOR: std::sync::OnceLock<String> = std::sync::OnceLock::new();
            static LONG_DEVICE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
            tx.actor = LONG_ACTOR.get_or_init(|| "a".repeat(512)).as_str();
            tx.device = LONG_DEVICE.get_or_init(|| "d".repeat(1_024)).as_str();
            mission::answer_request(tx, &answer).map(|_| ())
        })
        .await
        .expect("a prompt at the budget stays answerable");
        daemon.read(|state| {
            use prost::Message;
            let row = state
                .get::<v1::OwnerRequest>(&emitted.id)
                .expect("answered prompt");
            let res = row.resolution.as_ref().expect("resolution");
            assert_eq!(res.actor_id.len(), 512);
            assert_eq!(res.device_id.len(), 1_024);
            assert!(row.encoded_len() > akort_proto::MAX_ACTION_PROMPT_REQUEST_ROW_BYTES);
            assert_eq!(
                akort_proto::validate_action_prompt_owner_request_budget(row),
                Ok(())
            );
        });
        assert!(budget_of(&emitted.id) <= akort_proto::MAX_ACTION_PROMPT_REQUEST_ROW_BYTES);
        assert_eq!(state_of(&daemon, AGENT), Some(v1::AgentState::Running));
    }
}
