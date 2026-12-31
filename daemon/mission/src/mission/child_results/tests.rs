//! Which ending reaches the parent, how, and how often.

use akort_daemon_kernel::identity::AGENT_TOKEN_PREFIX;
use akort_proto::v1;
use akort_proto::v1::{AgentState, WaveFailurePolicy};

use super::*;
use crate::mission::completion::finish;
use crate::mission::completion::tests::rig::{
    self, A, B, C, LEAD, ROOT, Rig, begin, end_turn, message, open_results, put_wave, say,
};

mod waves_fire;

#[tokio::test]
async fn t6_a_child_outside_a_wave_wakes_its_parent_once() {
    let rig = Rig::open("results-t6").await;
    rig.children(&[A, B], None).await;
    rig.turn(A, "final words of a").await;
    let carried = rig.deliver(LEAD).await.expect("an idle parent wakes");
    assert_eq!(carried.matches("final words of a").count(), 1);
    assert!(
        carried.contains("Title a (implementer, agent a): Done"),
        "{carried}"
    );
    rig.turn(B, "final words of b").await;
    assert_eq!(rig.deliver(LEAD).await, None, "the parent is mid-turn");
    rig.end(LEAD, "first").await;
    let carried = rig.deliver(LEAD).await.expect("the second wake");
    assert!(carried.contains("final words of b") && !carried.contains("words of a"));
    rig.end(LEAD, "second").await;
    assert_eq!(rig.deliver(LEAD).await, None);
    rig.close();
}

#[tokio::test]
async fn only_text_after_the_last_tool_call_of_the_last_turn_is_told() {
    let rig = Rig::open("results-last-words").await;
    rig.children(&[A], None).await;
    rig.step(|tx| {
        begin(tx, A)?;
        say(tx, A, "an old turn");
        begin(tx, A)?;
        say(tx, A, "before the tool");
        let id = tx.next_id("row");
        let ordinal = crate::mission::citations::next_ordinal(tx, "thread-a")?;
        tx.put(v1::TranscriptItem {
            r#ref: Some(tx.make_ref("transcript", &id, 1)),
            thread_id: "thread-a".to_owned(),
            turn_id: tx.internal_ref().agents[A].turn_id.clone(),
            ordinal,
            body: Some(v1::transcript_item::Body::Tool(v1::ToolSummary::default())),
            ..Default::default()
        });
        for part in ["first ", "second ", "third"] {
            say(tx, A, part);
        }
        end_turn(tx, A, None)
    })
    .await;
    let inbox = rig.inbox(LEAD).await;
    assert!(inbox[0].1.contains("first second third"), "{inbox:?}");
    assert!(!inbox[0].1.contains("old turn") && !inbox[0].1.contains("before the tool"));
    rig.close();
}

/// Everything another agent or the owner can read about the child's ending.
async fn told(rig: &Rig) -> String {
    rig.step(|tx| {
        let mut all = String::new();
        for wake in &tx.internal_ref().agents[LEAD].system_inbox {
            all.push_str(&wake.text);
        }
        for chunk in tx.rows::<v1::Chunk>().values() {
            all.push_str(&String::from_utf8_lossy(&chunk.data));
        }
        let rows = tx.transcripts().thread_range("thread-lead", 0..=u64::MAX);
        for row in rows.expect("rows") {
            if let Some(v1::transcript_item::Body::Text(segment)) = row.body {
                all.push_str(&segment.text);
            }
        }
        Ok(all)
    })
    .await
}

#[tokio::test]
async fn t47_no_part_of_a_bearer_reaches_the_parent() {
    let bearer = format!("{AGENT_TOKEN_PREFIX}SECRET1-SECRET2-SECRET3");
    let split = |cuts: &[usize]| {
        let mut rows = Vec::new();
        let mut from = 0;
        for cut in cuts.iter().copied().chain([bearer.len()]) {
            rows.push(bearer[from..cut].to_owned());
            from = cut;
        }
        rows[0].insert_str(0, "before ");
        rows.last_mut().expect("a row").push_str(" after");
        rows
    };
    let near_cut = vec![format!("{} {bearer} after", "y".repeat(4_085))];
    let cases = [
        split(&[]),
        split(&[4]),
        split(&[bearer.len() - 4]),
        split(&[6, 20]),
        split(&[20, 26]),
        near_cut,
    ];
    for (case, rows) in cases.into_iter().enumerate() {
        let rig = Rig::open("results-t47").await;
        rig.children(&[A], None).await;
        rig.step(move |tx| {
            begin(tx, A)?;
            for row in rows {
                say(tx, A, &row);
            }
            end_turn(tx, A, None)
        })
        .await;
        let told = told(&rig).await;
        assert!(told.contains("[redacted] after"), "case {case}");
        assert!(!told.contains("SECRET"), "case {case}: {told}");
        rig.close();
    }
}

#[tokio::test]
async fn t47_a_bearer_whose_prefix_was_not_read_is_dropped() {
    let rig = Rig::open("results-t47-limit").await;
    rig.children(&[A], None).await;
    rig.step(|tx| {
        begin(tx, A)?;
        // 257 rows: the walk ends one short of the row with the prefix.
        say(tx, A, AGENT_TOKEN_PREFIX);
        say(tx, A, "SECRET1 kept");
        for _ in 0..255 {
            say(tx, A, " w");
        }
        end_turn(tx, A, None)
    })
    .await;
    let told = told(&rig).await;
    assert!(told.contains(" kept w w") && !told.contains("SECRET"));
    rig.close();
}

#[tokio::test]
async fn t47_a_reason_is_redacted_before_it_is_cut_or_stored() {
    let rig = Rig::open("results-t47-reason").await;
    rig.children(&[A], None).await;
    rig.step(|tx| {
        begin(tx, A)?;
        let reason = format!("{} {AGENT_TOKEN_PREFIX}SECRET1", "ü".repeat(248));
        end_turn(tx, A, Some(&reason))?;
        let end = tx.internal_ref().agents[A].last_turn_end.as_ref();
        let stored = end.and_then(|end| end.reason.as_deref()).expect("reason");
        assert!(
            stored.len() <= 512 && stored.contains("[redacted]"),
            "{stored}"
        );
        Ok(())
    })
    .await;
    assert!(!told(&rig).await.contains("SECRET"));
    rig.close();
}

#[tokio::test]
async fn a_cut_text_names_the_way_to_the_rest() {
    let rig = Rig::open("results-cut").await;
    rig.children(&[A], None).await;
    rig.step(|tx| {
        begin(tx, A)?;
        say(tx, A, &"word ".repeat(1_000));
        end_turn(tx, A, None)
    })
    .await;
    let inbox = rig.inbox(LEAD).await;
    assert!(
        inbox[0]
            .1
            .contains("akort.subtree_read(action=\"read_transcript\", agent_id=\"a\"")
    );
    assert!(inbox[0].1.len() < 5 * 1024);
    rig.close();
}

#[tokio::test]
async fn a_full_list_sends_its_oldest_result_directly() {
    let rig = Rig::open("results-full").await;
    rig.children(&[A], Some("w1")).await;
    rig.step(|tx| {
        put_wave(tx, "w1", 1, false, WaveFailurePolicy::WaitAllTerminal);
        for _ in 0..MAX_OPEN_RESULTS {
            finish(tx, A, AgentState::Failed, None)?;
            crate::mission::completion::reopen(tx, A, crate::mission::completion::Cause::Message)?;
        }
        assert_eq!(open_results(tx, A).len(), MAX_OPEN_RESULTS - 1);
        Ok(())
    })
    .await;
    assert_eq!(rig.keys(LEAD).await, ["child_result:a:1"]);
    rig.close();
}

#[tokio::test]
async fn a_stopped_parent_gets_done_and_failed_results_once_after_its_resume() {
    let rig = Rig::open("results-stopped-parent").await;
    rig.children(&[A, B, C], None).await;
    for id in [A, B, C] {
        rig.start(id).await;
    }
    rig.step(|tx| rig::stop_as(tx, "owner", LEAD)).await;
    rig.end(A, "a is done").await;
    rig.end_failed(B, "b broke").await;
    rig.step(|tx| rig::stop_as(tx, "owner", C)).await;
    assert_eq!(
        rig.keys(LEAD).await,
        ["child_result:a:1", "child_result:b:1"]
    );
    assert_eq!(rig.deliver(LEAD).await, None, "held while stopped");
    rig.step(|tx| rig::resume(tx, LEAD)).await;
    let carried = rig.deliver(LEAD).await.expect("one turn for both");
    assert_eq!(carried.matches("a is done").count(), 1);
    assert_eq!(carried.matches("b broke").count(), 1);
    rig.end(LEAD, "read them").await;
    assert_eq!(rig.deliver(LEAD).await, None, "never sent again");
    rig.close();
}

#[tokio::test]
async fn a_child_stopped_after_its_parent_finished_does_not_reopen_it() {
    let rig = Rig::open("results-finished-parent").await;
    rig.children(&[A], None).await;
    rig.turn(LEAD, "nothing to wait for").await;
    assert_eq!(rig.state(LEAD).await, AgentState::Done);
    rig.step(|tx| rig::stop_as(tx, "owner", A)).await;
    assert_eq!(rig.state(LEAD).await, AgentState::Done);
    assert_eq!(rig.keys(ROOT).await, ["child_result:lead:1"]);
    rig.close();
}
