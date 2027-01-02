//! What claude's tool results and failed turns are reported as.

use akort_daemon_containment::process::ProcfsHost;
use akort_daemon_kernel::test_support::{self as ts, TempDir};
use akort_daemon_kernel::usage::CommandSample;
use akort_proto::v1::ErrorClass;
use akort_providers::descriptor::{classify, rejects_credential};
use akort_shim::ShimFrame;
use akort_shim::proto::{read_client_frame, write_shim_frame};

use super::*;

mod own_turns;

const TOKEN: &str = "bind:settle";
const LIMIT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq)]
enum Seen {
    Call(String, String),
    Result(String, ToolResultEvent),
    Signal(ProviderSignal),
    Settled(String, TurnOutcome),
    /// The tokens of a turn that no message of ours began, and the session's total.
    Own(CallUsage, u64),
}

#[derive(Default)]
struct Recorder(Mutex<Vec<Seen>>);

impl Recorder {
    fn push(&self, seen: Seen) -> Io<'_, ()> {
        self.0.lock().push(seen);
        Box::pin(async {})
    }

    fn take(&self) -> Vec<Seen> {
        std::mem::take(&mut *self.0.lock())
    }
}

impl TurnObserver for Recorder {
    fn on_usage<'a>(&'a self, _: &'a str, sample: UsageSample) -> Io<'a, ()> {
        let call = sample.call.expect("tokens");
        self.push(Seen::Own(call, sample.cumulative_input_tokens))
    }

    fn on_attempt_usage<'a>(
        &'a self,
        _: &'a str,
        _: &'a TurnAttempt,
        _: UsageSample,
    ) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_file_edit<'a>(&'a self, _: &'a str, _: &'a str, _: u64) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_command<'a>(&'a self, _: &'a str, _: CommandSample) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_provider_error<'a>(
        &'a self,
        _: &'a str,
        _: &'a TurnAttempt,
        signal: ProviderSignal,
    ) -> Io<'a, ()> {
        self.push(Seen::Signal(signal))
    }

    fn on_tool_call<'a>(
        &'a self,
        _: &'a str,
        attempt: &'a TurnAttempt,
        call: ToolCallEvent,
    ) -> Io<'a, ()> {
        self.push(Seen::Call(attempt.intent_key.clone(), call.id))
    }

    fn on_tool_result<'a>(
        &'a self,
        _: &'a str,
        attempt: &'a TurnAttempt,
        result: ToolResultEvent,
    ) -> Io<'a, ()> {
        self.push(Seen::Result(attempt.intent_key.clone(), result))
    }

    fn on_turn_settled<'a>(
        &'a self,
        _: &'a str,
        attempt: &'a TurnAttempt,
        outcome: TurnOutcome,
    ) -> Io<'a, ()> {
        self.push(Seen::Settled(attempt.intent_key.clone(), outcome))
    }
}

fn attempt(intent: &str) -> TurnAttempt {
    TurnAttempt {
        intent_key: intent.into(),
        turn_id: format!("turn-{intent}"),
        turn_generation: 1,
    }
}

/// A session on a silent shim, fed by hand through the production event handler.
struct Rig {
    cli: ClaudeCli,
    session: Arc<Session>,
    seen: Recorder,
    _dir: TempDir,
}

impl Rig {
    async fn new(delivered: &[&str]) -> Self {
        Self::launched(1, delivered).await
    }

    async fn launched(session_gen: i64, delivered: &[&str]) -> Self {
        let id = uuid::Uuid::now_v7().simple().to_string();
        let dir = TempDir(PathBuf::from(format!("/tmp/akst-{}", &id[id.len() - 8..])));
        std::fs::create_dir_all(&dir.0).unwrap();
        let sock = dir.0.join("s.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_client_frame(&mut stream).await.unwrap();
            let welcome = ShimFrame::Welcome {
                version: akort_shim::PROTOCOL_VERSION,
                mode: akort_shim::StdioMode::Pipe,
                shim_pid: std::process::id(),
                child_pid: Some(99999),
                bind_token: TOKEN.into(),
                label: "sess".into(),
                acked_seq: 0,
                next_seq: 1,
                stdin_tags: Vec::new(),
                stdin_queued: Vec::new(),
                stdin_failed: Vec::new(),
                exited: None,
            };
            write_shim_frame(&mut stream, &welcome).await.unwrap();
            while let Ok(Some(_)) = read_client_frame(&mut stream).await {}
        });
        let connect = akort_shim::client::ShimClient::connect(&sock, TOKEN);
        let (client, _) = tokio::time::timeout(LIMIT, connect)
            .await
            .expect("connected in time")
            .unwrap();
        let delivered = delivered
            .iter()
            .map(|intent| {
                let runtime_ack_id = runtime_ack_id("sess", intent);
                ((*intent).to_owned(), TurnAccepted { runtime_ack_id })
            })
            .collect();
        let session = build_shim_session(
            &ts::key("a1", "claude", "acct"),
            session_gen,
            "sess".into(),
            "/x/claude".into(),
            client,
            None,
            None,
            ReaderGate::Parked,
            EarlierInput {
                delivered,
                ..EarlierInput::default()
            },
            Wiring::default(),
        );
        let cli = ClaudeCli::new(Arc::new(ProcfsHost), ClaudeConfig::default());
        cli.sessions.lock().insert(TOKEN.into(), session.clone());
        Self {
            cli,
            session,
            seen: Recorder::default(),
            _dir: dir,
        }
    }

    async fn running(intent: &str) -> Self {
        let rig = Self::new(&[]).await;
        rig.enqueue(intent);
        rig
    }

    /// The state of a daemon that restarted while `intent` ran.
    async fn resumed(intent: &str) -> Self {
        let rig = Self::new(&[intent]).await;
        let launch = SessionLaunch {
            pid: None,
            start_identity: None,
            external_session_id: "sess".into(),
            control_channel_uri: None,
            session_bind_token: TOKEN.into(),
            process_group_token: None,
        };
        rig.cli
            .resume_tracking(&launch, &attempt(intent), None)
            .await
            .unwrap();
        rig
    }

    fn enqueue(&self, intent: &str) {
        assert!(matches!(
            self.session.enqueue(&attempt(intent)),
            Enqueued::Queued
        ));
    }

    async fn feed(&self, event: &Value) {
        let handled = handle_event(&self.session, event, Some(&self.seen));
        tokio::time::timeout(LIMIT, handled)
            .await
            .expect("handled in time");
    }

    /// `result` as claude gives it for the message of `intent`.
    fn naming(&self, intent: &str, mut result: Value) -> Value {
        result["user_message_uuids"] = json!([self.session.message_id(intent)]);
        result
    }

    /// The turn "i1", recorded without an id of its message.
    async fn replay(&self, fixture: &str) -> Vec<Seen> {
        for line in fixture.lines() {
            let mut line: Value = serde_json::from_str(line).unwrap();
            if line["dir"] == "out" {
                let mut frame = line["frame"].take();
                if frame["type"] == "result" {
                    frame = self.naming("i1", frame);
                }
                self.feed(&frame).await;
            }
        }
        self.seen.take()
    }
}

fn call(id: &str) -> Value {
    json!({"type": "assistant", "message": {"content": [
        {"type": "tool_use", "id": id, "name": "Bash", "input": {}},
    ]}})
}

fn result(id: &str, content: Value) -> Value {
    json!({"type": "user", "message": {"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": id, "content": content},
    ]}})
}

fn done() -> Value {
    json!({"type": "result", "subtype": "success", "is_error": false, "result": "ok"})
}

fn called(id: &str) -> Seen {
    Seen::Call("i1".into(), id.into())
}

fn ended(id: &str, succeeded: bool, output: &str) -> Seen {
    Seen::Result(
        "i1".into(),
        ToolResultEvent {
            id: id.into(),
            succeeded,
            output: output.into(),
        },
    )
}

fn settled(outcome: TurnOutcome) -> Seen {
    Seen::Settled("i1".into(), outcome)
}

#[tokio::test]
async fn captured_calls_each_get_one_result_before_the_turn_settles() {
    let rig = Rig::running("i1").await;
    let seen = rig
        .replay(include_str!("fixtures/permission/manual_allow.jsonl"))
        .await;
    let silent = "(Bash completed with no output)";
    assert_eq!(
        seen,
        vec![
            called("toolu_mock00"),
            ended(
                "toolu_mock00",
                true,
                "File created successfully at: /work/a.txt (file state is current in your context — no need to Read it back)"
            ),
            called("toolu_mock10"),
            ended("toolu_mock10", true, silent),
            called("toolu_mock20"),
            ended(
                "toolu_mock20",
                false,
                "Exit code 1\nrm: cannot remove 'missing.txt': No such file or directory"
            ),
            called("toolu_mock30"),
            ended("toolu_mock30", true, "1\thost\n2\t"),
            called("toolu_mock40"),
            ended("toolu_mock40", true, silent),
            settled(TurnOutcome::Completed),
        ]
    );
}

#[tokio::test]
async fn a_denied_call_fails_with_the_words_of_the_denial() {
    let rig = Rig::running("i1").await;
    let seen = rig
        .replay(include_str!("fixtures/permission/manual_deny.jsonl"))
        .await;
    let denial = "The owner denied this call.";
    assert_eq!(
        seen,
        vec![
            called("toolu_mock00"),
            ended("toolu_mock00", false, denial),
            called("toolu_mock10"),
            ended("toolu_mock10", false, denial),
            settled(TurnOutcome::Completed),
        ]
    );
}

#[tokio::test]
async fn an_interrupted_call_fails_before_its_turn_settles_cancelled() {
    let rig = Rig::running("i1").await;
    rig.session.book.lock().queue[0].cancel_requested = true;
    let seen = rig
        .replay(include_str!("fixtures/permission/interrupt_open_ask.jsonl"))
        .await;
    let [call, Seen::Result(intent, result), end] = seen.as_slice() else {
        panic!("a call, its result, the end: {seen:?}");
    };
    assert_eq!(call, &called("toolu_mock00"));
    assert_eq!(intent, "i1");
    assert!(
        !result.succeeded
            && result
                .output
                .starts_with("The user doesn't want to proceed")
    );
    assert_eq!(end, &settled(TurnOutcome::Cancelled));
}

#[tokio::test]
async fn array_content_is_reported_as_its_text() {
    let rig = Rig::running("i1").await;
    let seen = rig
        .replay(include_str!("fixtures/permission/mcp_allowed.jsonl"))
        .await;
    assert_eq!(
        seen,
        vec![
            called("toolu_mock00"),
            ended("toolu_mock00", true, "pong hi"),
            settled(TurnOutcome::Completed),
        ]
    );

    let rig = Rig::running("i1").await;
    rig.feed(&call("t1")).await;
    let parts = json!([
        {"type": "text", "text": "one"},
        {"type": "image", "source": {}},
        {"type": "text", "text": "two"},
    ]);
    rig.feed(&result("t1", parts)).await;
    assert_eq!(
        rig.seen.take(),
        vec![called("t1"), ended("t1", true, "one\ntwo")]
    );
}

#[tokio::test]
async fn a_subagents_results_are_reported_like_its_calls() {
    let rig = Rig::running("i1").await;
    for mut event in [call("sub"), result("sub", json!("found"))] {
        event["parent_tool_use_id"] = json!("task");
        rig.feed(&event).await;
    }
    assert_eq!(
        rig.seen.take(),
        vec![called("sub"), ended("sub", true, "found")]
    );
}

#[tokio::test]
async fn unknown_repeated_and_foreign_results_are_not_reported() {
    let rig = Rig::running("i1").await;
    rig.enqueue("i2");
    rig.feed(&result("never-called", json!("x"))).await;
    rig.feed(&call("t1")).await;
    rig.feed(&result("t1", json!("first"))).await;
    rig.feed(&result("t1", json!("second"))).await;
    rig.feed(&call("late")).await;
    rig.feed(&rig.naming("i1", done())).await;
    rig.feed(&result("late", json!("of the turn before"))).await;
    assert_eq!(
        rig.seen.take(),
        vec![
            called("t1"),
            ended("t1", true, "first"),
            called("late"),
            settled(TurnOutcome::Completed),
        ]
    );

    let idle = Rig::new(&[]).await;
    idle.feed(&result("t1", json!("x"))).await;
    assert_eq!(idle.seen.take(), Vec::new());
}

#[tokio::test]
async fn a_resumed_turn_reports_the_result_of_a_call_from_before_the_restart_once() {
    let rig = Rig::resumed("i1").await;
    rig.feed(&result("before", json!("x"))).await;
    rig.feed(&result("before", json!("again"))).await;
    rig.feed(&call("replayed")).await;
    rig.feed(&result("replayed", json!("y"))).await;
    rig.feed(&rig.naming("i1", done())).await;
    assert_eq!(
        rig.seen.take(),
        vec![
            ended("before", true, "x"),
            called("replayed"),
            ended("replayed", true, "y"),
            settled(TurnOutcome::Completed),
        ]
    );
}

/// The one signal of a turn that failed with this status and SDK error code.
async fn failed_with(status: Option<u16>, code: Option<&str>) -> ProviderSignal {
    let rig = Rig::running("i1").await;
    if let Some(code) = code {
        rig.feed(&json!({"type": "assistant", "error": code, "message": {"content": []}}))
            .await;
    }
    let refused = json!({
        "type": "result", "subtype": "success", "is_error": true,
        "api_error_status": status, "result": "refused",
    });
    rig.feed(&rig.naming("i1", refused)).await;
    let seen = rig.seen.take();
    let [Seen::Signal(signal), end] = seen.as_slice() else {
        panic!("one signal, then the end: {seen:?}");
    };
    assert_eq!(end, &settled(TurnOutcome::Failed("refused".into())));
    signal.clone()
}

#[tokio::test]
async fn a_403_fails_the_turn_and_leaves_the_account_usable() {
    let signal = failed_with(Some(403), None).await;
    assert_eq!(signal.http_status, Some(403));
    assert!(!signal.credential_rejected && !rejects_credential(&signal));
    assert_eq!(classify(&signal), ErrorClass::FatalConfig);
}

#[tokio::test]
async fn a_401_or_a_named_refusal_rejects_the_login() {
    for (status, code) in [
        (Some(401), None),
        (None, Some("authentication_failed")),
        (None, Some("oauth_org_not_allowed")),
        (Some(403), Some("oauth_org_not_allowed")),
        (None, Some("account_on_hold")),
        (Some(403), Some("account_on_hold")),
        (None, Some("billing_error")),
    ] {
        let signal = failed_with(status, code).await;
        assert!(signal.credential_rejected, "{status:?} {code:?}");
        assert_eq!(classify(&signal), ErrorClass::FatalConfig);
    }
}

#[tokio::test]
async fn an_unknown_model_is_named_and_leaves_the_account_usable() {
    for status in [None, Some(403), Some(404)] {
        let signal = failed_with(status, Some("model_not_found")).await;
        assert!(signal.unknown_model, "{status:?}");
        assert!(!rejects_credential(&signal), "{status:?}");
        assert_eq!(classify(&signal), ErrorClass::FatalConfig);
    }
}
