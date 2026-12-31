//! What a barrier delivers.

use super::*;
use crate::mission::waves::seal_wave;

/// Three running members of the sealed wave `w1`.
async fn wave_of_three(name: &str, policy: WaveFailurePolicy) -> Rig {
    let rig = Rig::open(name).await;
    rig.children(&[A, B, C], Some("w1")).await;
    rig.step(move |tx| {
        put_wave(tx, "w1", 3, true, policy);
        for id in [A, B, C] {
            begin(tx, id)?;
        }
        Ok(())
    })
    .await;
    rig
}

#[tokio::test]
async fn t7_t29_a_wave_that_succeeds_sends_one_notice_with_every_text_once() {
    let rig = wave_of_three("fire-t7", WaveFailurePolicy::FailFast).await;
    rig.end(A, "text of a").await;
    rig.end(B, "text of b").await;
    assert!(rig.keys(LEAD).await.is_empty());
    rig.end(C, "text of c").await;
    let inbox = rig.inbox(LEAD).await;
    assert_eq!(inbox.len(), 1, "{inbox:?}");
    assert_eq!(inbox[0].0, "wave_wake:w1:1");
    for text in ["text of a", "text of b", "text of c"] {
        assert_eq!(inbox[0].1.matches(text).count(), 1, "{text}");
    }
    rig.step(|tx| {
        let consumed = &tx.internal_ref().wave_meta["w1"].consumed_results;
        let all = [(A, 1), (B, 1), (C, 1)].map(|(id, seq)| (id.to_owned(), seq));
        assert_eq!(consumed[..], all);
        Ok(())
    })
    .await;
    rig.close();
}

#[tokio::test]
async fn t7_fail_fast_fires_at_once_and_later_members_report_directly() {
    let rig = wave_of_three("fire-fast", WaveFailurePolicy::FailFast).await;
    rig.end_failed(A, "a broke").await;
    rig.end(B, "text of b").await;
    rig.end(C, "text of c").await;
    let inbox = rig.inbox(LEAD).await;
    let keys: Vec<&str> = inbox.iter().map(|(key, _)| key.as_str()).collect();
    assert_eq!(
        keys,
        ["wave_wake:w1:1", "child_result:b:1", "child_result:c:1"]
    );
    assert!(inbox[0].1.contains("failed_fast") && inbox[0].1.contains("a broke"));
    rig.close();
}

#[tokio::test]
async fn t7_the_other_policies_wait_for_every_member() {
    for (policy, outcome) in [
        (WaveFailurePolicy::WaitAllTerminal, "unsatisfied"),
        (WaveFailurePolicy::RequireExcuse, "excuse_required"),
    ] {
        let rig = wave_of_three("fire-wait", policy).await;
        rig.end_failed(A, "a broke").await;
        rig.end(B, "text of b").await;
        assert!(rig.keys(LEAD).await.is_empty(), "{outcome}");
        rig.end(C, "text of c").await;
        let inbox = rig.inbox(LEAD).await;
        assert_eq!(inbox.len(), 1, "{outcome}");
        for text in [outcome, "a broke", "text of b", "text of c"] {
            assert!(inbox[0].1.contains(text), "{outcome}: {text}");
        }
        rig.close();
    }
}

#[tokio::test]
async fn t30_a_reopened_member_keeps_its_first_result_for_the_barrier() {
    for rule in [v1::WaveRule::Any, v1::WaveRule::All] {
        let rig = Rig::open("fire-t30").await;
        rig.children(&[A, B], Some("w1")).await;
        rig.step(move |tx| {
            put_wave(tx, "w1", 2, false, WaveFailurePolicy::FailFast);
            let mut wave = tx.get::<v1::Wave>("w1").cloned().expect("wave");
            wave.rule = Some(rule as i32);
            tx.put(wave);
            begin(tx, A)?;
            begin(tx, B)
        })
        .await;
        rig.end(A, "first of a").await;
        rig.step(|tx| {
            message(tx, A)?;
            assert_eq!(tx.get::<v1::Wave>("w1").expect("wave").finished_count, 0);
            Ok(())
        })
        .await;
        rig.deliver(A).await.expect("the message");
        rig.step(|tx| {
            let request = v1::SealWaveRequest {
                wave_id: "w1".to_owned(),
                expected_generation: 1,
                ..Default::default()
            };
            seal_wave(tx, &request).map(drop)
        })
        .await;
        if rule == v1::WaveRule::All {
            rig.end(A, "second of a").await;
        }
        assert!(rig.keys(LEAD).await.is_empty(), "{rule:?}");
        rig.end(B, "text of b").await;
        let wave = rig.inbox(LEAD).await.remove(0).1;
        assert!(wave.contains("first of a") && wave.contains("text of b"));
        if rule == v1::WaveRule::All {
            assert!(wave.contains("second of a"));
            assert_eq!(rig.keys(LEAD).await, ["wave_wake:w1:2"]);
        } else {
            assert!(wave.contains("earlier result, working again"), "{wave}");
            rig.end(A, "second of a").await;
            assert_eq!(rig.keys(LEAD).await, ["wave_wake:w1:2", "child_result:a:2"]);
        }
        rig.close();
    }
}

#[tokio::test]
async fn t53_a_member_its_parent_stopped_is_in_no_notice() {
    for stopped_first in [true, false] {
        let rig = wave_of_three("fire-t53", WaveFailurePolicy::WaitAllTerminal).await;
        if stopped_first {
            rig.step(|tx| rig::stop_as(tx, LEAD, C)).await;
        }
        rig.end(A, "text of a").await;
        rig.end(B, "text of b").await;
        if !stopped_first {
            rig.step(|tx| rig::stop_as(tx, LEAD, C)).await;
        }
        let inbox = rig.inbox(LEAD).await;
        assert_eq!(inbox.len(), 1, "{inbox:?}");
        assert!(inbox[0].1.contains("text of a") && inbox[0].1.contains("text of b"));
        assert!(!inbox[0].1.contains("agent c"), "{inbox:?}");
        rig.close();
    }
}

#[tokio::test]
async fn t53_a_wave_its_parent_stopped_whole_closes_silently() {
    let rig = wave_of_three("fire-t53-all", WaveFailurePolicy::FailFast).await;
    rig.step(|tx| {
        for id in [A, B, C] {
            rig::stop_as(tx, LEAD, id)?;
        }
        let wave = tx.get::<v1::Wave>("w1").expect("wave");
        assert!(wave.wake_receipt.is_some());
        assert!(!crate::mission::start_gate::waits_for_wave(tx, LEAD));
        Ok(())
    })
    .await;
    assert!(rig.keys(LEAD).await.is_empty());
    assert_eq!(rig.deliver(LEAD).await, None);
    rig.close();
}

#[tokio::test]
async fn two_waves_and_a_nudge_arrive_in_one_turn_after_a_resume() {
    let rig = Rig::open("fire-two").await;
    rig.children(&[A], Some("w1")).await;
    rig.children(&[B], Some("w2")).await;
    rig.step(|tx| {
        for wave in ["w1", "w2"] {
            put_wave(tx, wave, 1, true, WaveFailurePolicy::FailFast);
        }
        begin(tx, A)?;
        begin(tx, B)?;
        rig::stop_as(tx, "owner", LEAD)
    })
    .await;
    rig.end(A, "text of a").await;
    rig.end(B, "text of b").await;
    rig.step(|tx| {
        let nudge = "checks are still unmet".to_owned();
        waves::enqueue_system_wake(tx, LEAD, "stage_nudge:test", nudge, None)
    })
    .await;
    assert_eq!(rig.keys(LEAD).await.len(), 3);
    assert_eq!(rig.deliver(LEAD).await, None);
    rig.step(|tx| rig::resume(tx, LEAD)).await;
    let carried = rig.deliver(LEAD).await.expect("one turn");
    for text in [
        "Wave w1 finished",
        "Wave w2 finished",
        "checks are still unmet",
    ] {
        assert_eq!(carried.matches(text).count(), 1, "{text}");
    }
    assert!(rig.keys(LEAD).await.is_empty());
    rig.end(LEAD, "read them").await;
    assert_eq!(rig.deliver(LEAD).await, None);
    rig.close();
}
