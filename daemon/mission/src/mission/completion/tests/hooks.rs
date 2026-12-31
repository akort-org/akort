//! What ends an agent, what keeps it open and what brings it back.

use super::rig::{self, A, B, C, LEAD, MISSION, ROOT, Rig, begin, end_turn, message, refuse};
use super::*;
use crate::mission::{OUTBOX_KIND_RESTART_AGENT, start_gate};
use crate::state::ref_id;

fn seq(tx: &Tx, agent_id: &str) -> u64 {
    tx.internal_ref().agents[agent_id].terminal_seq
}

#[tokio::test]
async fn t9_a_lead_finishes_only_after_its_children_and_its_own_next_turn() {
    let rig = Rig::open("hooks-t9").await;
    rig.children(&[A, B], None).await;
    for id in [LEAD, A, B] {
        rig.start(id).await;
    }
    rig.end(LEAD, "spawned").await;
    assert_eq!(rig.state(LEAD).await, AgentState::Waiting);
    rig.end(A, "a is done").await;
    assert_eq!(rig.state(A).await, AgentState::Done);
    let carried = rig.deliver(LEAD).await.expect("a wake");
    assert!(carried.contains("a is done"), "{carried}");
    rig.end(B, "b is done").await;
    rig.end(LEAD, "still waiting").await;
    assert_eq!(rig.state(LEAD).await, AgentState::Waiting);
    let carried = rig.deliver(LEAD).await.expect("a second wake");
    assert!(carried.contains("b is done"), "{carried}");
    rig.end(LEAD, "all merged").await;
    assert_eq!(rig.state(LEAD).await, AgentState::Done);
    assert_eq!(rig.keys(ROOT).await, ["child_result:lead:1"]);
    rig.close();
}

#[tokio::test]
async fn t11_a_message_reopens_an_ended_agent_and_a_notice_only_a_done_one() {
    let rig = Rig::open("hooks-t11").await;
    rig.children(&[A, B], None).await;
    rig.turn(A, "done").await;
    rig.start(B).await;
    rig.end_failed(B, "broke").await;
    rig.step(|tx| {
        assert!(!reopen(tx, B, Cause::System)?);
        waves::enqueue_system_wake(tx, B, "news", "news".into(), None)?;
        waves::enqueue_system_wake(tx, A, "news", "news".into(), None)
    })
    .await;
    assert_eq!(rig.state(B).await, AgentState::Failed);
    assert_eq!(rig.keys(B).await, ["news"]);
    assert_eq!(rig.deliver(B).await, None);
    assert_eq!(rig.state(A).await, AgentState::Waiting);
    assert_eq!(rig.deliver(A).await.as_deref(), Some("news"));
    assert!(rig.step(|tx| message(tx, B)).await);
    let carried = rig.deliver(B).await.expect("the message");
    assert!(carried.contains("message") && carried.contains("news"));
    assert_eq!(rig.state(B).await, AgentState::Running);
    rig.close();
}

#[tokio::test]
async fn reopening_leaves_a_stopped_agent_stopped() {
    let rig = Rig::open("hooks-stopped").await;
    rig.children(&[A], None).await;
    rig.step(|tx| rig::stop_as(tx, "owner", A)).await;
    let answers = rig
        .step(|tx| {
            Ok([
                reopen(tx, A, Cause::Message)?,
                reopen(tx, A, Cause::System)?,
            ])
        })
        .await;
    assert_eq!(answers, [true, true]);
    assert_eq!(rig.state(A).await, AgentState::Stopped);
    rig.close();
}

#[tokio::test]
async fn t12_a_turn_end_seals_the_waves_that_have_members() {
    let rig = Rig::open("hooks-t12").await;
    rig.children(&[A, B], Some("w1")).await;
    rig.step(|tx| {
        let policy = v1::WaveFailurePolicy::FailFast;
        rig::put_wave(tx, "w1", 2, false, policy);
        rig::put_wave(tx, "empty", 0, false, policy);
        Ok(())
    })
    .await;
    for id in [LEAD, A, B] {
        rig.start(id).await;
    }
    rig.end(LEAD, "waiting for both").await;
    rig.step(|tx| {
        let wave = tx.get::<v1::Wave>("w1").expect("wave");
        assert_eq!((wave.sealed, wave.required_count), (true, 2));
        assert!(!tx.get::<v1::Wave>("empty").expect("wave").sealed);
        Ok(())
    })
    .await;
    rig.end(A, "one").await;
    assert!(rig.keys(LEAD).await.is_empty());
    rig.end(B, "two").await;
    assert_eq!(rig.keys(LEAD).await, ["wave_wake:w1:2"]);
    rig.step(|tx| {
        assert!(
            !start_gate::waits_for_wave(tx, LEAD),
            "an empty wave blocks nobody"
        );
        Ok(())
    })
    .await;
    rig.close();
}

#[tokio::test]
async fn t31_endings_of_one_turn_generation_are_three_results() {
    let rig = Rig::open("hooks-t31").await;
    rig.children(&[A], None).await;
    for _ in 0..2 {
        rig.step(|tx| message(tx, A)).await;
        assert!(rig.step(|tx| refuse(tx, A, "no login")).await);
        assert_eq!(rig.state(A).await, AgentState::Failed);
    }
    rig.step(|tx| message(tx, A)).await;
    rig.step(|tx| rig::stop_as(tx, "owner", A)).await;
    let inbox = rig.inbox(LEAD).await;
    let keys: Vec<&str> = inbox.iter().map(|(key, _)| key.as_str()).collect();
    assert_eq!(
        keys,
        ["child_result:a:1", "child_result:a:2", "child_result:a:3"]
    );
    assert!(inbox[1].1.contains("Failed") && inbox[1].1.contains("no login"));
    assert!(inbox[2].1.contains("Stopped"));
    rig.close();
}

#[tokio::test]
async fn t32_a_refused_wake_never_fails_the_agent_and_is_reported_once() {
    let rig = Rig::open("hooks-t32").await;
    rig.step(|tx| waves::enqueue_system_wake(tx, LEAD, "news", "the news".into(), None))
        .await;
    for attempt in 1..=3 {
        assert!(rig.step(|tx| refuse(tx, LEAD, "no quota")).await);
        assert_eq!(rig.state(LEAD).await, AgentState::Waiting, "{attempt}");
        assert_eq!(rig.keys(LEAD).await, ["news"], "{attempt}");
        let told = rig.inbox(ROOT).await;
        assert_eq!(told.len(), usize::from(attempt == 3), "{told:?}");
        rig.step(|tx| waves::wake_if_idle(tx, LEAD)).await;
    }
    let told = rig.inbox(ROOT).await;
    assert!(
        told[0]
            .1
            .contains("could not be started: no quota; retrying")
    );
    assert_eq!(rig.deliver(LEAD).await.as_deref(), Some("the news"));
    assert!(rig.keys(LEAD).await.is_empty());
    assert_eq!(rig.inbox(ROOT).await.len(), 1);
    rig.close();
}

#[tokio::test]
async fn t33_an_open_restart_keeps_the_agent_and_a_pause_does_not() {
    let rig = Rig::open("hooks-t33").await;
    rig.children(&[A, B, C], None).await;
    for id in [A, B, C] {
        rig.start(id).await;
    }
    rig.step(|tx| {
        for id in [A, B] {
            let key = format!("restart:{id}");
            tx.enqueue(key, OUTBOX_KIND_RESTART_AGENT, ("agents", id), Vec::new());
        }
        end_turn(tx, A, None)?;
        end_turn(tx, B, Some("cut off"))
    })
    .await;
    assert_eq!(rig.state(A).await, AgentState::Waiting);
    assert_eq!(rig.state(B).await, AgentState::Waiting);
    rig.step(|tx| {
        for id in [A, B] {
            rig::close_row(tx, &format!("restart:{id}"));
        }
        rig::set_phase(tx, v1::PausePhase::Paused);
        begin(tx, A)?;
        begin(tx, B)
    })
    .await;
    rig.end(A, "done while paused").await;
    rig.end_failed(B, "failed while paused").await;
    assert_eq!(rig.state(A).await, AgentState::Done);
    assert_eq!(rig.state(B).await, AgentState::Failed);
    rig.step(|tx| {
        rig::set_phase(tx, v1::PausePhase::Live);
        waves::on_parent_resumed(tx, LEAD)
    })
    .await;
    let carried = rig.deliver(LEAD).await.expect("both results");
    assert!(carried.contains("done while paused") && carried.contains("failed while paused"));
    rig.close();
}

#[tokio::test]
async fn t49_ended_children_with_retained_work_do_not_hold_their_lead() {
    let rig = Rig::open("hooks-t49").await;
    rig.children(&[A, B, C], None).await;
    rig.step(|tx| {
        rig::put_agent(tx, "grandchild", Some(C), "implementer");
        begin(tx, "grandchild")?;
        for item in ["i1", "i2"] {
            tx.put(v1::QueueItem {
                r#ref: Some(tx.make_ref("queue", item, 1)),
                thread_id: format!("thread-{A}"),
                ..Default::default()
            });
        }
        rig::stop_as(tx, "owner", A)?;
        rig::stop_as(tx, "owner", C)?;
        begin(tx, B)?;
        end_turn(tx, B, Some("broke"))?;
        waves::enqueue_system_wake(tx, B, "kept", "kept".into(), None)
    })
    .await;
    let inbox = rig.inbox(LEAD).await;
    let of_c = inbox.iter().find(|(key, _)| key == "child_result:c:1");
    assert!(of_c.expect("c").1.contains("grandchild"), "{inbox:?}");
    rig.deliver(LEAD).await.expect("the endings");
    rig.end(LEAD, "wrapped up").await;
    assert_eq!(rig.state(LEAD).await, AgentState::Done);
    rig.step(|tx| {
        assert_eq!(tx.rows::<v1::QueueItem>().len(), 2);
        assert!(waves::inbox_holds(tx, B, "kept"));
        assert!(!busy(tx, C)? && busy(tx, "grandchild")?);
        Ok(())
    })
    .await;
    rig.close();
}

#[tokio::test]
async fn a_held_item_does_not_keep_an_agent_open_and_a_waiting_one_does() {
    for held in [true, false] {
        let rig = Rig::open("hooks-held").await;
        rig.children(&[A], None).await;
        rig.start(A).await;
        rig.step(move |tx| {
            tx.put(v1::QueueItem {
                r#ref: Some(tx.make_ref("queue", "i1", 1)),
                thread_id: format!("thread-{A}"),
                held,
                ..Default::default()
            });
            assert_eq!(has_continuation(tx, A)?, !held);
            Ok(())
        })
        .await;
        rig.close();
    }
}

#[tokio::test]
async fn f11_an_end_of_another_generation_completes_nothing() {
    let rig = Rig::open("hooks-f11").await;
    rig.children(&[A], None).await;
    rig.step(|tx| {
        let meta = tx.internal().agents.get_mut(A).expect("meta");
        (meta.turn_id, meta.turn_generation) = ("turn-1".to_owned(), 2);
        meta.last_turn_end = Some(TurnEnd {
            turn_id: "turn-1".to_owned(),
            turn_generation: 1,
            completed: true,
            reason: None,
        });
        on_delivery_ended(tx, A, "send:x", DeliveryEnd::Stale)?;
        assert_eq!(rig::state_of(tx, A), AgentState::Waiting);
        let meta = tx.internal().agents.get_mut(A).expect("meta");
        meta.last_turn_end.as_mut().expect("end").turn_generation = 2;
        on_delivery_ended(tx, A, "send:x", DeliveryEnd::Stale)
    })
    .await;
    assert_eq!(rig.state(A).await, AgentState::Done);
    rig.close();
}

#[tokio::test]
async fn f25_a_repeated_ending_only_clears_its_overlay() {
    let rig = Rig::open("hooks-f25").await;
    rig.children(&[A], None).await;
    rig.step(|tx| {
        finish(tx, A, AgentState::Failed, Some("first".into()))?;
        let mut agent = tx.get::<v1::Agent>(A).cloned().expect("agent");
        agent.overlay = Some(v1::ReconnectingOverlay::default());
        tx.put(agent);
        finish(tx, A, AgentState::Failed, Some("second".into()))?;
        assert!(tx.get::<v1::Agent>(A).expect("agent").overlay.is_none());
        assert_eq!(seq(tx, A), 1);
        Ok(())
    })
    .await;
    assert_eq!(rig.keys(LEAD).await, ["child_result:a:1"]);
    rig.close();
}

#[tokio::test]
async fn a_failed_watcher_turn_or_delivery_leaves_it_waiting() {
    let rig = Rig::open("hooks-watcher").await;
    rig.step(|tx| {
        rig::put_agent(tx, "watcher", Some(LEAD), "watcher");
        begin(tx, "watcher")?;
        end_turn(tx, "watcher", Some("broke"))?;
        message(tx, "watcher").map(drop)
    })
    .await;
    assert!(rig.step(|tx| refuse(tx, "watcher", "refused")).await);
    assert_eq!(rig.state("watcher").await, AgentState::Waiting);
    rig.step(|tx| finish(tx, "watcher", AgentState::Stopped, None))
        .await;
    assert!(rig.keys(LEAD).await.is_empty());
    rig.close();
}

#[tokio::test]
async fn unmet_checks_keep_the_agent_and_tell_its_parent_once() {
    let rig = Rig::open("hooks-checks").await;
    rig.children(&[A], None).await;
    rig.step(|tx| {
        tx.put(v1::Stage {
            r#ref: Some(tx.make_ref("stages", "s1", 1)),
            owner: Some(tx.make_ref("agents", A, 1)),
            ..Default::default()
        });
        tx.put(v1::StageCheck {
            r#ref: Some(tx.make_ref("stage_checks", "k1", 1)),
            stage_id: "s1".to_owned(),
            required: true,
            ..Default::default()
        });
        Ok(())
    })
    .await;
    rig.turn(A, "first try").await;
    assert!(rig.keys(LEAD).await.is_empty(), "the nudge comes first");
    rig.deliver(A).await.expect("the nudge");
    rig.end(A, "second try").await;
    assert_eq!(rig.state(A).await, AgentState::Waiting);
    let told = rig.keys(LEAD).await;
    assert!(
        told.len() == 1 && told[0].starts_with("checks_unmet:a:"),
        "{told:?}"
    );
    rig.step(|tx| message(tx, A)).await;
    rig.deliver(A).await.expect("the message");
    rig.end(A, "third try").await;
    assert_eq!(rig.keys(LEAD).await.len(), 1);
    rig.close();
}

#[tokio::test]
async fn the_backstop_completes_only_what_the_rule_allows() {
    let rig = Rig::open("hooks-backstop").await;
    rig.children(&[A, B], None).await;
    rig.step(|tx| {
        for id in [A, B] {
            let meta = tx.internal().agents.get_mut(id).expect("meta");
            (meta.turn_id, meta.turn_generation) = (format!("turn-{id}"), 1);
            meta.last_turn_end = Some(TurnEnd {
                turn_id: meta.turn_id.clone(),
                turn_generation: 1,
                completed: id == A,
                reason: None,
            });
        }
        assert_eq!((backstop(tx)?, backstop(tx)?), (1, 0));
        Ok(())
    })
    .await;
    assert_eq!(rig.state(A).await, AgentState::Done);
    assert_eq!(rig.state(B).await, AgentState::Waiting);
    rig.close();
}

#[tokio::test]
async fn an_open_request_keeps_every_notice_in_the_inbox() {
    let rig = Rig::open("hooks-request").await;
    rig.children(&[A], None).await;
    rig.step(|tx| {
        tx.put(v1::OwnerRequest {
            r#ref: Some(tx.make_ref("requests", "r1", 1)),
            source_id: A.to_owned(),
            blocking: true,
            ..Default::default()
        });
        refresh_mission(tx, MISSION);
        waves::enqueue_system_wake(tx, A, "answer", "one".into(), None)
    })
    .await;
    assert_eq!(rig.deliver(A).await, None);
    rig.step(|tx| {
        let mut request = tx.get::<v1::OwnerRequest>("r1").cloned().expect("request");
        assert_eq!(ref_id(&request.r#ref), "r1");
        request.resolution = Some(v1::RequestResolution::default());
        tx.put(request);
        refresh_mission(tx, MISSION);
        waves::wake_if_idle(tx, A)
    })
    .await;
    assert_eq!(rig.deliver(A).await.as_deref(), Some("one"));
    rig.close();
}

#[tokio::test]
async fn a_root_is_never_ended_by_its_turn_and_a_stop_marks_its_thread() {
    let rig = Rig::open("hooks-root").await;
    rig.turn(ROOT, "hello").await;
    rig.start(ROOT).await;
    rig.end_failed(ROOT, "broke").await;
    assert_eq!(rig.state(ROOT).await, AgentState::Waiting);
    rig.step(|tx| {
        rig::stop_as(tx, "owner", ROOT)?;
        assert!(rig::open_results(tx, ROOT).is_empty());
        let rows = tx.transcripts().thread_range("thread-root", 0..=u64::MAX);
        let last = rows.expect("rows").pop().expect("a row").body;
        let Some(v1::transcript_item::Body::Marker(marker)) = &last else {
            panic!("no marker: {last:?}");
        };
        assert_eq!(marker.label, "The agent was stopped.");
        Ok(())
    })
    .await;
    rig.close();
}
