use super::*;
use crate::session_test_support::{Rig, Seen};

fn call(id: &str) -> Value {
    json!({ "sessionUpdate": "tool_call", "toolCallId": id, "title": "run make", "status": "pending" })
}

fn updated(id: &str, fields: Value) -> Value {
    let mut update = fields;
    update["sessionUpdate"] = json!("tool_call_update");
    update["toolCallId"] = json!(id);
    update
}

fn text(text: &str) -> Value {
    json!({ "type": "content", "content": { "type": "text", "text": text } })
}

fn called(id: &str) -> Seen {
    Seen::Call(id.into(), "run make".into())
}

fn result(id: &str, succeeded: bool, output: &str) -> Seen {
    Seen::Result(ToolResultEvent {
        id: id.into(),
        succeeded,
        output: output.into(),
    })
}

/// Everything one completed turn reports for `updates`; its settle must come last.
async fn reported(updates: Vec<Value>) -> Vec<Seen> {
    let mut rig = Rig::running(None).await;
    for update in updates {
        let params = json!({ "sessionId": "s", "update": update });
        rig.agent_says(json!({ "method": "session/update", "params": params }))
            .await;
    }
    rig.agent_ends("one", "end_turn").await;
    let mut seen = Vec::new();
    loop {
        match rig.next_seen().await {
            Seen::Settled(outcome) => {
                assert_eq!(outcome, TurnOutcome::Completed);
                assert!(rig.seen.try_recv().is_err(), "nothing follows the settle");
                return seen;
            }
            other => seen.push(other),
        }
    }
}

#[tokio::test]
async fn each_call_gets_one_result_for_success_and_for_failure() {
    let seen = reported(vec![
        call("c1"),
        updated("c1", json!({ "status": "in_progress" })),
        updated(
            "c1",
            json!({ "status": "completed", "content": [text("one"), text("two")], "rawOutput": "raw" }),
        ),
        call("c2"),
        updated("c2", json!({ "status": "failed", "content": [text("boom")] })),
    ])
    .await;
    assert_eq!(
        seen,
        [
            called("c1"),
            result("c1", true, "one\ntwo"),
            called("c2"),
            result("c2", false, "boom"),
        ]
    );
}

#[tokio::test]
async fn without_text_the_raw_output_counts() {
    let diff = json!({ "type": "diff", "path": "/a", "newText": "x" });
    let seen = reported(vec![
        call("c1"),
        updated(
            "c1",
            json!({ "status": "completed", "content": [diff], "rawOutput": { "exit": 0 } }),
        ),
        call("c2"),
        updated("c2", json!({ "status": "completed", "rawOutput": "plain" })),
        call("c3"),
        updated("c3", json!({ "status": "completed" })),
    ])
    .await;
    assert_eq!(
        seen,
        [
            called("c1"),
            result("c1", true, r#"{"exit":0}"#),
            called("c2"),
            result("c2", true, "plain"),
            called("c3"),
            result("c3", true, ""),
        ]
    );
}

#[tokio::test]
async fn a_final_update_keeps_the_content_sent_before_it() {
    let seen = reported(vec![
        call("c1"),
        updated("c1", json!({ "content": [text("half")] })),
        updated("c1", json!({ "content": [text("whole")] })),
        updated("c1", json!({ "status": "completed" })),
    ])
    .await;
    assert_eq!(seen, [called("c1"), result("c1", true, "whole")]);
}

#[tokio::test]
async fn a_call_that_arrives_finished_has_its_result() {
    let mut finished = call("c1");
    finished["status"] = json!("completed");
    finished["content"] = json!([text("done")]);
    assert_eq!(
        reported(vec![finished]).await,
        [called("c1"), result("c1", true, "done")]
    );
}

#[tokio::test]
async fn repeated_unknown_and_missing_results_are_not_reported() {
    let done = || {
        updated(
            "c1",
            json!({ "status": "completed", "content": [text("x")] }),
        )
    };
    let seen = reported(vec![
        updated("ghost", json!({ "status": "completed" })),
        call("c1"),
        done(),
        done(),
        updated("c1", json!({ "status": "failed" })),
        call("open"),
    ])
    .await;
    assert_eq!(
        seen,
        [called("c1"), result("c1", true, "x"), called("open")]
    );
}
