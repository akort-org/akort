use super::queued_work::{open_round, owner_meta, park_on_card, queue, reason, turn_end_hook};
use super::*;
use crate::daemon::Actor;

pub(super) const ASK: &str = "second-blocker";

/// Opens a second blocker of `agent`, beside its model card.
async fn open_blocker(daemon: &AkortDaemon, agent: &str, body: v1::owner_request::Body) {
    let agent = agent.to_owned();
    daemon
        .host(move |tx| {
            tx.put(v1::OwnerRequest {
                r#ref: Some(tx.make_ref("requests", ASK, 1)),
                source_id: agent.clone(),
                blocking: true,
                body: Some(body),
                ..Default::default()
            });
            akort_daemon_mission::mission::set_agent_state(tx, &agent, AgentState::NeedsYou)
                .map(drop)
        })
        .await
        .expect("host")
        .expect("open blocker");
}

pub(super) async fn open_question(daemon: &AkortDaemon, agent: &str) {
    let body = v1::owner_request::Body::Escalation(v1::EscalationBody::default());
    open_blocker(daemon, agent, body).await;
}

pub(super) fn env_target() -> v1::Target {
    v1::Target {
        environment_id: ids::ENV_LOCAL.into(),
        ..Default::default()
    }
}

pub(super) async fn answer_card(daemon: &AkortDaemon, request_id: &str) -> v1::Receipt {
    let request = v1::AnswerRequestRequest {
        meta: owner_meta(env_target(), 0),
        request_id: request_id.into(),
        answer: Some(v1::RequestAnswer {
            answer: Some(v1::request_answer::Answer::OptionKey("go".into())),
        }),
    };
    daemon
        .submit(&Actor::owner(), request)
        .await
        .expect("answer")
}

pub(super) async fn answer(daemon: &AkortDaemon) {
    let receipt = answer_card(daemon, ASK).await;
    assert_eq!(rejected_with(&receipt), None, "{receipt:?}");
}

/// A spawn, or a pinned reviewer's second round, whose only task waits on a model card.
pub(super) async fn parked(daemon: &AkortDaemon, reviewer: bool) -> String {
    if !reviewer {
        put_implementer_primary(daemon, SCARCE_MODEL).await;
        return spawn_implementer(daemon, Some("parked task")).await;
    }
    let agent = open_round(daemon).await;
    let first = queue(daemon, &agent)[0].0.id.clone();
    let idle = agent.clone();
    daemon
        .host(move |tx| {
            tx.internal().queued_send_meta.remove(&first);
            tx.remove::<v1::QueueItem>(&first);
            tx.internal()
                .agents
                .get_mut(&idle)
                .expect("meta")
                .turn_settled = true;
            Ok(())
        })
        .await
        .expect("host")
        .expect("finish round one");
    park_on_card(daemon, &agent).await;
    agent
}

pub(super) fn is_parked(daemon: &AkortDaemon, agent: &str) -> bool {
    daemon.read(|s| s.internal.agents[agent].pending_route.is_some())
}

/// Nothing of `agent`'s queue has started, whatever turn-end hook runs.
async fn assert_waiting(daemon: &AkortDaemon, agent: &str) {
    turn_end_hook(daemon, agent).await;
    assert!(is_parked(daemon, agent));
    assert_eq!(send_outbox_count(daemon, agent).await, 0);
    let (_, held, claimed) = queue(daemon, agent)[0].clone();
    assert_eq!((held, claimed), (false, false));
}

/// The one task of `agent` is started, and later hooks do not start it again.
pub(super) async fn assert_ran_once(daemon: &AkortDaemon, agent: &str) {
    for _ in 0..2 {
        assert!(!is_parked(daemon, agent));
        assert!(daemon.read(|s| s.get::<v1::Pin>(agent).is_some()));
        assert_eq!(send_outbox_count(daemon, agent).await, 1);
        let items = queue(daemon, agent);
        assert_eq!(items.len(), 1);
        assert_eq!((items[0].1, items[0].2), (false, true), "claimed, not held");
        turn_end_hook(daemon, agent).await;
    }
}

pub(super) fn inbox(daemon: &AkortDaemon, agent: &str) -> Vec<String> {
    daemon.read(|s| {
        let wakes = &s.internal.agents[agent].system_inbox;
        wakes.iter().map(|wake| wake.key.clone()).collect()
    })
}

fn restart(daemon: Arc<AkortDaemon>, dir: &std::path::Path) -> Arc<AkortDaemon> {
    daemon.shutdown();
    drop(daemon);
    crate::domain_tests::open(
        DaemonConfig::new(dir).with_clock(Arc::new(ManualClock::new(at(10, 50)))),
    )
    .expect("reopen daemon")
}

pub(super) fn close(daemon: Arc<AkortDaemon>, dir: &std::path::Path) {
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

/// Binds a tab to `agent` and blocks it on an origin approval of that tab.
pub(super) async fn open_browser_card(daemon: &AkortDaemon, agent: &str) {
    let owner_of_tab = agent.to_owned();
    daemon
        .host(move |tx| {
            let sql = "INSERT INTO browser_tab_policies (binding_id, actor, mission_id, profile_id, tab_id,
                frame_id, document_id, origin, attachment, external_origin_approval, created_at_ms)
                VALUES ('btb-1', ?1, ?2, 'default', '7', '0', 'doc', 'https://a.test', 'akort_tab_group', 'pending', 1)";
            tx.sql
                .execute(sql, rusqlite::params![owner_of_tab, ids::MISSION_LIVE])
                .map(drop)
                .map_err(|_| issue(IssueCode::Unsupported))
        })
        .await
        .expect("host")
        .expect("bind tab");
    let binding = v1::BrowserTabBinding {
        r#ref: Some(v1::Ref {
            kind: "tab_binding".into(),
            id: "btb-1".into(),
            revision: 1,
            environment_id: ids::ENV_LOCAL.into(),
        }),
        ..Default::default()
    };
    let body = v1::BrowserOriginApprovalBody {
        binding: Some(binding),
        target_origin: "https://b.test".into(),
        ..Default::default()
    };
    open_blocker(daemon, agent, v1::owner_request::Body::BrowserOrigin(body)).await;
}

pub(super) async fn revoke(daemon: &AkortDaemon) -> v1::Receipt {
    let request = v1::UnbindTabRequest {
        meta: owner_meta(env_target(), 0),
        binding_id: "btb-1".into(),
    };
    daemon
        .submit(&Actor::owner(), request)
        .await
        .expect("unbind")
}

#[tokio::test]
async fn the_last_blocker_starts_an_approved_task_once_in_either_order() {
    for reviewer in [false, true] {
        for approve_first in [true, false] {
            let (daemon, dir) = seeded_daemon("two-blockers");
            let agent = parked(&daemon, reviewer).await;
            open_question(&daemon, &agent).await;
            if approve_first {
                let decided = decide(&daemon, &agent, true).await;
                assert_eq!(rejected_with(&decided), None, "{decided:?}");
                assert!(is_parked(&daemon, &agent));
                assert_eq!(send_outbox_count(&daemon, &agent).await, 0);
                answer(&daemon).await;
                assert_eq!(inbox(&daemon, &agent), [format!("request_answer:{ASK}")]);
            } else {
                answer(&daemon).await;
                assert_waiting(&daemon, &agent).await;
                let decided = decide(&daemon, &agent, true).await;
                assert_eq!(rejected_with(&decided), None, "{decided:?}");
            }
            assert_ran_once(&daemon, &agent).await;
            close(daemon, &dir);
        }
    }
}

#[tokio::test]
async fn a_restart_between_two_blockers_neither_loses_nor_starts_the_task() {
    for approve_first in [true, false] {
        let (mut daemon, dir) = seeded_daemon("two-blockers-restart");
        let agent = parked(&daemon, false).await;
        open_question(&daemon, &agent).await;
        daemon = restart(daemon, &dir);
        for approve in [approve_first, !approve_first] {
            assert!(is_parked(&daemon, &agent));
            assert_eq!(send_outbox_count(&daemon, &agent).await, 0);
            if approve {
                let decided = decide(&daemon, &agent, true).await;
                assert_eq!(rejected_with(&decided), None, "{decided:?}");
            } else {
                answer(&daemon).await;
            }
            daemon = restart(daemon, &dir);
        }
        assert_ran_once(&daemon, &agent).await;
        close(daemon, &dir);
    }
}

#[tokio::test]
async fn a_denied_task_never_runs_on_that_model_when_the_other_blocker_closes() {
    for deny_first in [true, false] {
        let (daemon, dir) = seeded_daemon("two-blockers-deny");
        let agent = parked(&daemon, false).await;
        open_question(&daemon, &agent).await;
        for deny in [deny_first, !deny_first] {
            if deny {
                decide(&daemon, &agent, false).await;
            } else {
                answer(&daemon).await;
            }
            assert_eq!(send_outbox_count(&daemon, &agent).await, 0);
        }
        assert!(!is_parked(&daemon, &agent));
        assert!(daemon.read(|s| s.get::<v1::Pin>(&agent).is_none()));
        assert!(!queue(&daemon, &agent)[0].2, "never claimed");
        turn_end_hook(&daemon, &agent).await;
        let model = daemon.read(|s| {
            let route = s.get::<v1::Pin>(&agent).and_then(|pin| pin.route.clone());
            route.map(|route| route.model_key)
        });
        assert_ne!(
            model.as_deref(),
            Some(SCARCE_MODEL),
            "a later route is another one"
        );
        close(daemon, &dir);
    }
}

#[tokio::test]
async fn a_model_card_refuses_a_plain_answer_and_still_takes_the_approval() {
    let (daemon, dir) = seeded_daemon("answer-model-card");
    let agent = parked(&daemon, false).await;
    let (card, _) = model_card(&daemon, &agent).await;
    let refused = answer_card(&daemon, &card).await;
    assert_eq!(rejected_with(&refused), Some(IssueCode::GateBlocked));
    assert!(reason(&refused).contains("Approve or deny"), "{refused:?}");
    assert_eq!(model_card(&daemon, &agent).await.0, card, "still open");
    assert_waiting(&daemon, &agent).await;
    decide(&daemon, &agent, true).await;
    assert_ran_once(&daemon, &agent).await;
    close(daemon, &dir);
}

#[tokio::test]
async fn an_approval_lost_while_another_blocker_was_open_is_asked_again() {
    for spent in [true, false] {
        let (daemon, dir) = seeded_daemon("two-blockers-stale");
        let agent = parked(&daemon, false).await;
        open_question(&daemon, &agent).await;
        let (first, _) = model_card(&daemon, &agent).await;
        decide(&daemon, &agent, true).await;
        daemon
            .host({
                let first = first.clone();
                move |tx| {
                    let now = tx.now.timestamp_millis();
                    let refused = |_| issue(IssueCode::Unsupported);
                    if spent {
                        let sql = "UPDATE model_approval_bindings SET state = 'used', used_at_ms = ?2 WHERE approval_id = ?1";
                        let changed = tx.sql.execute(sql, rusqlite::params![first, now]);
                        assert_eq!(changed.map_err(refused)?, 1);
                        return Ok(());
                    }
                    governance::put_policy(tx.sql, "implementer", SCARCE_MODEL, true, Some(1), now)
                        .map(drop)
                        .map_err(|_| issue(IssueCode::Unsupported))
                }
            })
            .await
            .expect("host")
            .expect("lose the approval");
        answer(&daemon).await;
        let (second, _) = model_card(&daemon, &agent).await;
        assert_ne!(second, first, "spent={spent}");
        assert_waiting(&daemon, &agent).await;
        let decided = decide(&daemon, &agent, true).await;
        assert_eq!(rejected_with(&decided), None, "{decided:?}");
        assert_ran_once(&daemon, &agent).await;
        close(daemon, &dir);
    }
}

async fn stop(daemon: &AkortDaemon, agent: &str) {
    let target = v1::Target {
        entity_id: Some(agent.to_owned()),
        ..env_target()
    };
    let stop = v1::StopAgentRequest {
        meta: owner_meta(target, 0),
        ..Default::default()
    };
    let stopped = daemon.submit(&Actor::owner(), stop).await.expect("stop");
    assert_eq!(rejected_with(&stopped), None, "{stopped:?}");
}

#[tokio::test]
async fn a_stop_withdraws_the_question_and_keeps_the_approved_route_parked() {
    let (daemon, dir) = seeded_daemon("two-blockers-stopped");
    let agent = parked(&daemon, false).await;
    open_question(&daemon, &agent).await;
    decide(&daemon, &agent, true).await;
    stop(&daemon, &agent).await;
    let withdrawn = daemon.read(|s| {
        let question = s.get::<v1::OwnerRequest>(ASK).expect("question");
        question.resolution.is_some()
    });
    assert!(withdrawn);
    assert_eq!(
        inbox(&daemon, &agent),
        [format!("requests_withdrawn:{ASK}")]
    );
    let late = answer_card(&daemon, ASK).await;
    assert_eq!(rejected_with(&late), Some(IssueCode::RevisionConflict));
    assert!(is_parked(&daemon, &agent), "a resume goes on with it");
    assert_eq!(send_outbox_count(&daemon, &agent).await, 0);
    close(daemon, &dir);
}

#[tokio::test]
async fn a_model_card_outlives_a_stop_and_its_decision_only_retires_the_parked_route() {
    let (daemon, dir) = seeded_daemon("card-stopped");
    let agent = parked(&daemon, false).await;
    stop(&daemon, &agent).await;
    assert!(is_parked(&daemon, &agent));
    let decided = decide(&daemon, &agent, true).await;
    assert_eq!(rejected_with(&decided), None, "{decided:?}");
    assert!(!is_parked(&daemon, &agent), "a resume finds nothing parked");
    assert_eq!(send_outbox_count(&daemon, &agent).await, 0);
    close(daemon, &dir);
}

#[tokio::test]
async fn an_answer_starts_the_queue_of_an_agent_with_no_parked_route() {
    let (daemon, dir) = seeded_daemon("answer-starts-queue");
    let agent = open_round(&daemon).await;
    open_question(&daemon, &agent).await;
    let idle = agent.clone();
    daemon
        .host(move |tx| {
            let agents = &mut tx.internal().agents;
            agents.get_mut(&idle).expect("meta").turn_settled = true;
            Ok(())
        })
        .await
        .expect("host")
        .expect("settle");
    answer(&daemon).await;
    assert_ran_once(&daemon, &agent).await;
    close(daemon, &dir);
}

#[tokio::test]
async fn revoking_a_browser_binding_starts_an_approved_parked_task_once() {
    let (daemon, dir) = seeded_daemon("two-blockers-browser");
    let agent = parked(&daemon, false).await;
    open_browser_card(&daemon, &agent).await;
    decide(&daemon, &agent, true).await;
    assert!(is_parked(&daemon, &agent));
    let revoked = revoke(&daemon).await;
    assert_eq!(rejected_with(&revoked), None, "{revoked:?}");
    let wake = format!("browser_binding_revoked:{ASK}");
    assert_eq!(inbox(&daemon, &agent), [wake]);
    assert_ran_once(&daemon, &agent).await;
    close(daemon, &dir);
}
