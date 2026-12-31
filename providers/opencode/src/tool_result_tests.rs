//! One result per tool call an OpenCode turn reported.

use super::permissions_test_support::*;
use super::*;

fn call(host: &FakeHost, id: &str) {
    host.emit(
        "session.tool.input.started",
        json!({ "id": id, "name": "read" }),
    );
    host.emit("session.tool.called", json!({ "id": id, "input": {} }));
}

fn succeeds(host: &FakeHost, id: &str) {
    let content = json!([{ "type": "text", "text": "one" }, { "type": "text", "text": "two" }]);
    host.emit(
        "session.tool.success",
        json!({ "id": id, "content": content }),
    );
}

fn result(id: &str, succeeded: bool, output: &str) -> Seen {
    Seen::Result(ToolResultEvent {
        id: id.into(),
        succeeded,
        output: output.into(),
    })
}

#[tokio::test]
async fn each_call_gets_one_result_after_it_and_before_the_turn_settles() {
    let rig = Rig::running(None, "t").await;
    let host = &rig.host;
    call(host, "ok");
    succeeds(host, "ok");
    succeeds(host, "ok");
    call(host, "bad");
    let error = json!({ "type": "x", "message": "no such file" });
    host.emit(
        "session.tool.failed",
        json!({ "id": "bad", "error": error }),
    );
    call(host, "said");
    let content = json!([{ "type": "text", "text": "partial" }]);
    host.emit(
        "session.tool.failed",
        json!({ "id": "said", "error": error, "content": content }),
    );
    succeeds(host, "never called");
    host.emit("session.execution.succeeded", json!({}));
    succeeds(host, "late");
    rig.log.until(|seen| matches!(seen, Seen::Settled(_))).await;
    assert_eq!(
        rig.log.all(),
        [
            Seen::Call("ok".into()),
            result("ok", true, "one\ntwo"),
            Seen::Call("bad".into()),
            result("bad", false, "no such file"),
            Seen::Call("said".into()),
            result("said", false, "partial"),
            Seen::Settled(TurnOutcome::Completed),
        ]
    );
}

#[tokio::test]
async fn a_resumed_turn_passes_on_the_result_of_a_call_it_did_not_see_once() {
    let mut rig = Rig::running(None, "t").await;
    call(&rig.host, "before");
    rig.log.until(|seen| matches!(seen, Seen::Call(_))).await;
    rig.stop_daemon();
    rig.reattach().await.unwrap();
    rig.adopt("t").await;
    succeeds(&rig.host, "before");
    succeeds(&rig.host, "before");
    rig.heard("end").await;
    assert_eq!(
        rig.log.all(),
        [
            Seen::Call("before".into()),
            result("before", true, "one\ntwo"),
            Seen::Text("end".into()),
        ]
    );
}
