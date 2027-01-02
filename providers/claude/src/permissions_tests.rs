//! Claude's asks while one daemon runs.

use akort_providers::permission::{ToolEffect, Verdict};
use akort_shim::ClientFrame;

use super::permissions::{effect_of, paths_of};
use super::permissions_test_support::*;
use super::*;

const ALLOW: &str = include_str!("fixtures/permission/manual_allow.jsonl");
const DENY: &str = include_str!("fixtures/permission/manual_deny.jsonl");
const INTERRUPT: &str = include_str!("fixtures/permission/interrupt_open_ask.jsonl");

fn first_ask(fixture: &str) -> Value {
    frames(fixture, "out", "control_request").remove(0)
}

fn text(text: &str) -> Value {
    json!({"type": "assistant", "message": {"content": [{"type": "text", "text": text}]}})
}

#[tokio::test]
async fn every_captured_ask_gets_the_captured_answer_and_output_streams_meanwhile() {
    for (fixture, verdict) in [
        (ALLOW, Verdict::Allow),
        (DENY, deny("The owner denied this call.")),
    ] {
        let broker = ScriptedBroker::new();
        let mut rig = Rig::resumed(Some(broker.clone()), Told::running(0)).await;
        let asks = frames(fixture, "out", "control_request");
        let answers = frames(fixture, "in", "control_response");
        assert!(!asks.is_empty() && asks.len() == answers.len());
        let mut seq = 0;
        for (nth, (ask, answer)) in asks.iter().zip(&answers).enumerate() {
            let words = format!("still talking {nth}");
            rig.shim.says(seq + 1, ask).await;
            rig.shim.says(seq + 2, &text(&words)).await;
            seq += 2;
            rig.log
                .until(|seen| *seen == Seen::Text(words.clone()))
                .await;
            rig.assert_no_input_yet().await;

            broker.answer(ask, verdict.clone());
            let (tag, sent) = rig.shim.next_stdin().await;
            assert_eq!((&tag, &sent), (&reply_tag(ask), answer));
            assert_eq!(rig.log.delivered(), nth, "delivered before the write");
            rig.shim.wrote(&tag).await;
            rig.log
                .until(|seen| *seen == Seen::Delivered(ask_ref(ask)))
                .await;
        }
        rig.assert_nothing_was_sent().await;
    }
}

#[tokio::test]
async fn an_ask_carries_its_turn_position_tool_and_input() {
    let broker = ScriptedBroker::new();
    let mut rig = Rig::resumed(Some(broker.clone()), Told::running(6)).await;
    let ask = first_ask(INTERRUPT);
    rig.shim.says(7, &ask).await;
    rig.log.until(|seen| matches!(seen, Seen::Asked(_))).await;
    let asks = broker.asks();
    assert_eq!(asks.len(), 1);
    let recorded = &asks[0];
    assert_eq!(recorded.key.agent_id, "a1");
    assert_eq!(recorded.key.session_gen, 1);
    assert_eq!(recorded.key.attempt, attempt());
    assert_eq!(recorded.key.provider_request_ref, ask_ref(&ask));
    assert_eq!(recorded.stream_seq, Some(7));
    assert_eq!(recorded.tool, "Bash");
    assert_eq!(recorded.effect, ToolEffect::Execute);
    assert_eq!(recorded.paths, [PathBuf::from("/work/b.txt")]);
    let input: Value = serde_json::from_str(&recorded.input_json).unwrap();
    assert_eq!(input, ask["request"]["input"]);
}

#[tokio::test]
async fn the_line_of_an_ask_is_acknowledged_only_once_it_is_recorded() {
    let broker = ScriptedBroker::new();
    broker.let_commit(false);
    let mut rig = Rig::resumed(Some(broker.clone()), Told::running(0)).await;
    rig.shim.says(1, &first_ask(ALLOW)).await;
    rig.log.until(|seen| matches!(seen, Seen::Asked(_))).await;
    rig.assert_no_input_yet().await;
    assert_eq!(rig.shim.acked, 0);
    broker.let_commit(true);
    rig.shim.acknowledged(1).await;
}

#[tokio::test]
async fn a_cancel_right_after_the_ask_closes_the_card_and_sends_nothing() {
    let broker = ScriptedBroker::new();
    let mut rig = Rig::resumed(Some(broker.clone()), Told::running(0)).await;
    let ask = first_ask(INTERRUPT);
    let cancel = frames(INTERRUPT, "out", "control_cancel_request").remove(0);
    rig.shim.says(1, &ask).await;
    rig.shim.says(2, &cancel).await;
    rig.log
        .until(|seen| *seen == Seen::Cancelled(ask_ref(&ask)))
        .await;
    broker.answer(&ask, Verdict::Allow);
    rig.assert_nothing_was_sent().await;
    assert_eq!(rig.log.delivered(), 0);
}

#[tokio::test]
async fn an_answer_after_the_turn_is_not_sent() {
    let broker = ScriptedBroker::new();
    let mut rig = Rig::resumed(Some(broker.clone()), Told::running(0)).await;
    let ask = first_ask(ALLOW);
    rig.shim.says(1, &ask).await;
    let ids = [rig.session().message_id(TURN)];
    let result = json!({"type": "result", "subtype": "success", "user_message_uuids": ids});
    rig.shim.says(2, &result).await;
    rig.log
        .until(|seen| *seen == Seen::Settled(TurnOutcome::Completed))
        .await;
    broker.answer(&ask, Verdict::Allow);
    rig.assert_nothing_was_sent().await;
    assert_eq!(rig.log.delivered(), 0);
}

#[tokio::test]
async fn an_ask_is_denied_when_nobody_can_decide_it() {
    let broker = ScriptedBroker::new();
    let idle = Rig::attach(Some(broker.clone()), Told::default()).await;
    let session = idle.session();
    let SessionTransport::Shim(shim) = &session.transport else {
        panic!("expected shim transport");
    };
    shim.arm();
    let unwired = Rig::resumed(None, Told::running(0)).await;
    for (case, mut rig) in [("no turn", idle), ("no broker", unwired)] {
        let ask = first_ask(ALLOW);
        rig.shim.says(1, &ask).await;
        let (tag, sent) = rig.shim.next_stdin().await;
        assert_eq!(tag, reply_tag(&ask), "{case}");
        assert_eq!(sent["response"]["request_id"], ask["request_id"], "{case}");
        let response = &sent["response"]["response"];
        assert_eq!(response["behavior"], "deny", "{case}");
        assert!(!response["message"].as_str().unwrap().is_empty(), "{case}");
    }
    assert!(broker.asks().is_empty());
}

#[tokio::test]
async fn an_unknown_control_request_gets_an_error() {
    let mut rig = Rig::resumed(Some(ScriptedBroker::new()), Told::running(0)).await;
    let request = json!({
        "type": "control_request",
        "request_id": "hook-1",
        "request": {"subtype": "hook_callback"},
    });
    rig.shim.says(1, &request).await;
    let (_, sent) = rig.shim.next_stdin().await;
    assert_eq!(sent["type"], "control_response");
    assert_eq!(sent["response"]["subtype"], "error");
    assert_eq!(sent["response"]["request_id"], "hook-1");
    assert!(
        sent["response"]["error"]
            .as_str()
            .unwrap()
            .contains("hook_callback")
    );
}

#[tokio::test]
async fn a_reply_that_cannot_be_written_fails_the_turn() {
    let broker = ScriptedBroker::new();
    let mut rig = Rig::resumed(Some(broker.clone()), Told::running(0)).await;
    let ask = first_ask(ALLOW);
    rig.shim.says(1, &ask).await;
    rig.shim.acknowledged(1).await;
    broker.answer(&ask, Verdict::Allow);
    let (tag, _) = rig.shim.next_stdin().await;
    rig.shim.failed(&tag, "Broken pipe (os error 32)").await;
    let lost = Ended::PermissionRequestLost("Claude Code");
    ended(&mut rig, lost).await;
    assert_eq!(rig.log.delivered(), 0);
}

/// The turn ended with Akort's own sentence, and the program is told to stop.
async fn ended(rig: &mut Rig, why: Ended) {
    let end = Seen::Settled(TurnOutcome::Ended(why));
    rig.log.until(|seen| *seen == end).await;
    assert_eq!(rig.shim.next().await, ClientFrame::AdminShutdown);
}

#[tokio::test]
async fn a_claude_below_the_lowest_version_is_ended_by_name_and_any_later_one_works() {
    let init = |version: Option<&str>| json!({"type": "system", "subtype": "init", "session_id": "sess", "claude_code_version": version});
    let mut variants = 0;
    for old in [
        Some("2.1.263"),
        Some("2.0.999"),
        Some("1.9"),
        Some("new"),
        None,
    ] {
        let mut rig = Rig::resumed(None, Told::running(0)).await;
        rig.shim.says(1, &init(old)).await;
        let (program, needed) = ("Claude Code", "2.1.265");
        ended(&mut rig, Ended::TooOld { program, needed }).await;
        assert_eq!(rig.log.all().len(), 1, "{old:?}");
        variants += 1;
    }
    for new in ["2.1.265", "2.1.358", "2.1.1000", "2.2.0", "3.0.0-beta.1"] {
        let mut rig = Rig::resumed(None, Told::running(0)).await;
        rig.shim.says(1, &init(Some(new))).await;
        rig.shim.says(2, &text("hello")).await;
        let hello = Seen::Text("hello".into());
        rig.log.until(|seen| *seen == hello).await;
        assert_eq!(rig.log.all(), [hello], "{new}");
        variants += 1;
    }
    assert_eq!(variants, 10);
    println!("variants: {variants}");
}

/// Nothing else would ever end the message. What claude had written stays.
#[tokio::test]
async fn an_answer_that_names_no_message_ends_claude_and_the_turn_says_why() {
    let mut variants = 0;
    let unnamed = json!({"type": "result", "subtype": "success", "is_error": false});
    let mut empty = unnamed.clone();
    empty["user_message_uuids"] = json!([]);
    for result in [unnamed, empty] {
        let mut rig = Rig::resumed(None, Told::running(0)).await;
        rig.shim.says(1, &text("half of the work")).await;
        rig.shim.says(2, &result).await;
        let why = Ended::AnswerToNoMessage("Claude Code");
        ended(&mut rig, why.clone()).await;
        let half = Seen::Text("half of the work".into());
        let end = Seen::Settled(TurnOutcome::Ended(why));
        assert_eq!(rig.log.all(), [half, end], "{result}");
        variants += 1;
    }
    assert_eq!(variants, 2);
    println!("variants: {variants}");
}

#[test]
fn only_provable_effects_are_named() {
    for (tool, effect) in [
        ("Read", ToolEffect::Read),
        ("Grep", ToolEffect::Read),
        ("NotebookEdit", ToolEffect::Write),
        ("Bash", ToolEffect::Execute),
        ("mcp__akort__send_message", ToolEffect::AkortTool),
        ("mcp__akortx__send_message", ToolEffect::Other),
        ("mcp__probe__ping", ToolEffect::Other),
        ("read", ToolEffect::Other),
        ("Skill", ToolEffect::Other),
    ] {
        assert_eq!(effect_of(tool), effect, "{tool}");
    }
}

#[test]
fn a_relative_path_hides_the_others() {
    let read = json!({"input": {"file_path": "/a"}});
    assert_eq!(paths_of(&read), [PathBuf::from("/a")]);
    let both = json!({"input": {"path": "/a"}, "blocked_path": "/b"});
    assert_eq!(paths_of(&both), [PathBuf::from("/a"), PathBuf::from("/b")]);
    let relative = json!({"input": {"path": "../b"}, "blocked_path": "/a"});
    assert!(paths_of(&relative).is_empty());
    assert!(paths_of(&json!({"input": {"command": "ls"}})).is_empty());
}
