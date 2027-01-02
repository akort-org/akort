//! Claude begins a turn itself when a command in the background has ended. Its results among ours, in every order.
//!
//! `own_turns.jsonl` was recorded on 2027-01-02 with Claude Code 2.1.358, without a login, against a made-up model, and is cut to
//! the fields that Akort reads. The ids of the messages are those of session "sess", launch 1.

use super::*;

const RECORDED: &str = include_str!("../fixtures/own_turns.jsonl");

/// What each `result` of one order ended. Messages are queued, and a Stop is asked for, where they were sent.
async fn ends(rig: &Rig, order: &str) -> Vec<Vec<Seen>> {
    let (mut sent, mut ends) = (0, Vec::new());
    for line in RECORDED.lines() {
        let line: Value = serde_json::from_str(line).unwrap();
        if line["order"] != order {
            continue;
        }
        let frame = &line["frame"];
        if line["dir"] == "out" {
            rig.feed(frame).await;
            if frame["type"] == "result" {
                let mut seen = rig.seen.take();
                seen.retain(|seen| matches!(seen, Seen::Settled(..)));
                ends.push(seen);
            }
        } else if frame["type"] == "user" {
            sent += 1;
            let intent = format!("i{sent}");
            rig.enqueue(&intent);
            assert_eq!(frame["uuid"], rig.session.message_id(&intent).as_str());
        } else if let Some(running) = rig.session.book.lock().queue.front_mut() {
            running.cancel_requested = true;
        }
    }
    ends
}

fn end(intent: &str, outcome: TurnOutcome) -> Vec<Seen> {
    vec![Seen::Settled(intent.into(), outcome)]
}

#[tokio::test]
async fn in_every_recorded_order_a_result_ends_only_the_message_it_names() {
    use TurnOutcome::{Cancelled, Completed};
    let first = || end("i1", Completed);
    let mut variants = 0;
    for (order, expected) in [
        ("ours_first", vec![first(), end("i2", Completed), vec![]]),
        ("own_first", vec![first(), vec![], end("i2", Completed)]),
        (
            "two_own",
            vec![first(), end("i2", Completed), vec![], vec![]],
        ),
        // One result for both, and its `origin` says that the turn is claude's own.
        ("taken_in", vec![first(), end("i2", Completed)]),
        ("stopped", vec![first(), vec![], end("i2", Cancelled)]),
        ("stopped_taken_in", vec![first(), end("i2", Cancelled)]),
    ] {
        let rig = Rig::new(&[]).await;
        assert_eq!(ends(&rig, order).await, expected, "{order}");
        assert!(rig.session.book.lock().queue.is_empty(), "{order}");
        variants += 1;
    }
    assert_eq!(variants, 6);
    println!("variants: {variants}");
}

fn own_turn(subtype: &str) -> Value {
    json!({
        "type": "result", "subtype": subtype, "is_error": subtype != "success",
        "origin": {"kind": "task-notification"},
    })
}

#[tokio::test]
async fn a_message_from_before_a_restart_ends_by_its_name_and_not_by_an_own_turn() {
    let rig = Rig::resumed("i1").await;
    let mut variants = 0;
    for other in [
        own_turn("success"),
        own_turn("error_during_execution"),
        json!({"type": "result", "subtype": "success", "origin": {"kind": "a kind of tomorrow"}}),
        rig.naming("somebody else's", done()),
    ] {
        rig.feed(&other).await;
        assert!(rig.seen.take().is_empty(), "{other}");
        variants += 1;
    }
    assert_eq!(variants, 4);
    println!("variants: {variants}");
    rig.feed(&rig.naming("i1", done())).await;
    assert_eq!(rig.seen.take(), end("i1", TurnOutcome::Completed));
}

/// The Stop ended claude's own turn and is not sent again.
#[tokio::test]
async fn a_message_stopped_during_an_own_turn_runs_to_its_end_and_counts_as_stopped() {
    let rig = Rig::running("i1").await;
    rig.session.book.lock().queue[0].cancel_requested = true;
    rig.feed(&own_turn("error_during_execution")).await;
    assert!(rig.seen.take().is_empty());
    rig.feed(&rig.naming("i1", done())).await;
    assert_eq!(rig.seen.take(), end("i1", TurnOutcome::Cancelled));
}

#[tokio::test]
async fn what_failed_in_an_own_turn_is_not_held_against_the_message_that_waits() {
    let rig = Rig::running("i1").await;
    let limit = json!({"type": "system", "subtype": "api_retry", "error_status": 429, "retry_delay_ms": 9000});
    rig.feed(&limit).await;
    rig.feed(&own_turn("error_during_execution")).await;
    let failed = json!({"type": "result", "subtype": "error_during_execution", "is_error": true, "errors": ["boom"]});
    rig.feed(&rig.naming("i1", failed)).await;
    let failed = TurnOutcome::Failed("boom".into());
    assert_eq!(rig.seen.take(), end("i1", failed), "no signal of a limit");
}

#[tokio::test]
async fn the_tokens_of_an_own_turn_count_for_the_agent_under_the_id_of_its_result() {
    let rig = Rig::running("i1").await;
    let init = json!({"type": "system", "subtype": "init", "claude_code_version": "2.1.358", "session_id": "sess", "model": "served"});
    rig.feed(&init).await;
    let mut own = own_turn("success");
    own["uuid"] = json!("r1");
    own["usage"] = json!({"input_tokens": 10, "cache_read_input_tokens": 5, "output_tokens": 3});
    rig.feed(&own).await;
    let call = CallUsage {
        call_key: "own:r1".into(),
        model_key: "served".into(),
        uncached_input_tokens: 10,
        cached_read_tokens: 5,
        output_tokens: 3,
        ..CallUsage::default()
    };
    assert_eq!(rig.seen.take(), [Seen::Own(call, 15)]);
}

async fn own_keys(rig: &Rig, results: &[&Value]) -> Vec<String> {
    for result in results {
        rig.feed(result).await;
    }
    let seen = rig.seen.take().into_iter();
    seen.filter_map(|seen| match seen {
        Seen::Own(call, _) => Some(call.call_key),
        _ => None,
    })
    .collect()
}

#[tokio::test]
async fn a_result_without_an_id_has_a_key_of_its_own_that_a_restart_does_not_change() {
    let mut own = own_turn("success");
    own["usage"] = json!({"input_tokens": 10});
    let mut other = own.clone();
    other["duration_ms"] = json!(7);
    let keys = own_keys(&Rig::new(&[]).await, &[&own, &own, &own, &other]).await;
    assert_eq!(keys.iter().collect::<BTreeSet<_>>().len(), 4, "{keys:?}");
    let again = own_keys(&Rig::new(&[]).await, &[&own, &own, &own, &other]).await;
    assert_eq!(again, keys);
}

/// The ledger wrote its tokens under the message, so the same key adds no row.
#[tokio::test]
async fn a_result_of_ours_read_again_after_its_end_keeps_the_key_of_the_message() {
    let rig = Rig::new(&["i1"]).await;
    let mut ours = rig.naming("i1", done());
    ours["usage"] = json!({"input_tokens": 10});
    assert_eq!(own_keys(&rig, &[&ours]).await, ["i1"]);
}

#[tokio::test]
async fn a_result_without_a_name_ends_nothing_while_no_message_waits() {
    let rig = Rig::new(&[]).await;
    rig.feed(&done()).await;
    assert!(rig.seen.take().is_empty());
    assert!(rig.session.book.lock().closed.is_none());
}

/// Claude drops a message whose id it has seen, also in an earlier run of the same session.
#[tokio::test]
async fn a_message_keeps_its_id_over_a_restart_and_gets_another_one_after_a_relaunch() {
    let (running, resumed) = (Rig::running("i1").await, Rig::resumed("i1").await);
    let id = running.session.message_id("i1");
    assert_eq!(id, resumed.session.message_id("i1"));
    assert_eq!(uuid::Uuid::parse_str(&id).unwrap().to_string(), id);
    let relaunched = Rig::launched(2, &[]).await;
    assert_ne!(id, relaunched.session.message_id("i1"));
    assert_ne!(id, running.session.message_id("i2"));
    relaunched.enqueue("i1");
    relaunched.feed(&running.naming("i1", done())).await;
    assert!(relaunched.seen.take().is_empty(), "of the earlier program");
}

/// Claude may take two messages into one turn. Its tokens are counted once.
#[tokio::test]
async fn one_result_ends_every_message_it_names() {
    let rig = Rig::running("i1").await;
    rig.enqueue("i2");
    let mut both = done();
    both["user_message_uuids"] = json!(["i2", "i1"].map(|intent| rig.session.message_id(intent)));
    both["usage"] = json!({"input_tokens": 10});
    rig.feed(&both).await;
    let ended = ["i1", "i2"].map(|intent| end(intent, TurnOutcome::Completed));
    assert_eq!(rig.seen.take(), ended.concat());
    assert_eq!(rig.session.book.lock().cumulative_input_tokens, 10);
}
