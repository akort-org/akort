use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Seen {
    Text(String),
    Call(String, String),
    Result(String, bool, String),
    Settled(TurnOutcome),
}

/// What an observer was told, each with the intent key of the attempt it was told about.
pub(super) struct Recorder(pub(super) mpsc::UnboundedSender<(String, Seen)>);

impl Recorder {
    fn push<'a>(&'a self, attempt: &'a TurnAttempt, seen: Seen) -> Io<'a, ()> {
        Box::pin(async move {
            let _ = self.0.send((attempt.intent_key.clone(), seen));
        })
    }
}

impl TurnObserver for Recorder {
    fn on_usage<'a>(&'a self, _: &'a str, _: UsageSample) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_file_edit<'a>(&'a self, _: &'a str, _: &'a str, _: u64) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_command<'a>(&'a self, _: &'a str, _: CommandSample) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_text<'a>(&'a self, _: &'a str, attempt: &'a TurnAttempt, delta: &'a str) -> Io<'a, ()> {
        self.push(attempt, Seen::Text(delta.to_owned()))
    }

    fn on_tool_call<'a>(
        &'a self,
        _: &'a str,
        attempt: &'a TurnAttempt,
        call: ToolCallEvent,
    ) -> Io<'a, ()> {
        self.push(attempt, Seen::Call(call.id, call.name))
    }

    fn on_tool_result<'a>(
        &'a self,
        _: &'a str,
        attempt: &'a TurnAttempt,
        result: ToolResultEvent,
    ) -> Io<'a, ()> {
        let seen = Seen::Result(result.id, result.succeeded, result.output);
        self.push(attempt, seen)
    }

    fn on_turn_settled<'a>(
        &'a self,
        _: &'a str,
        attempt: &'a TurnAttempt,
        outcome: TurnOutcome,
    ) -> Io<'a, ()> {
        self.push(attempt, Seen::Settled(outcome))
    }
}

pub(super) fn attempt(intent_key: &str) -> TurnAttempt {
    TurnAttempt {
        intent_key: intent_key.into(),
        turn_id: format!("turn-of-{intent_key}"),
        turn_generation: 1,
    }
}

pub(super) fn call(id: &str, name: &str) -> Seen {
    Seen::Call(id.into(), name.into())
}

pub(super) fn result(id: &str, succeeded: bool, output: &str) -> Seen {
    Seen::Result(id.into(), succeeded, output.into())
}

pub(super) fn item_event(method: &str, turn_id: &str, item: Value) -> Inbound {
    let params = json!({ "threadId": "thread", "turnId": turn_id, "item": item });
    Inbound::Event(json!({ "method": method, "params": params }), 1)
}

fn started(item: Value) -> Inbound {
    item_event("item/started", "t1", item)
}

fn finished(item: Value) -> Inbound {
    item_event("item/completed", "t1", item)
}

fn ended(turn_id: &str) -> Inbound {
    let turn = json!({ "id": turn_id, "status": "completed" });
    let params = json!({ "threadId": "thread", "turn": turn });
    Inbound::Event(json!({ "method": "turn/completed", "params": params }), 1)
}

pub(super) fn claimed(turn_id: &str, intent_key: &str, origin: ClaimOrigin) -> Inbound {
    Inbound::Claim(turn_id.into(), attempt(intent_key), origin)
}

/// Everything the production pump reports for `messages`, in order.
pub(super) async fn reported(messages: Vec<Inbound>) -> Vec<(String, Seen)> {
    let key = akort_daemon_kernel::test_support::key("agent", "codex", "acct");
    let core = Arc::new(Core {
        agent_id: key.agent_id.clone(),
        identity: key.sample_session(1),
        model: Mutex::new(String::new()),
        counted_total: Mutex::new(0),
        host: None,
        orphan_bytes_max: 1024,
        thread_id: "thread".into(),
        book: Mutex::new(Book::default()),
        own_turns: Arc::default(),
    });
    let inbox = Inbox::new(Arc::new(Notify::new()));
    for message in messages {
        assert!(inbox.control(message));
    }
    inbox.control(Inbound::Closed {
        reason: "done".into(),
        remote: false,
    });
    let (sender, mut seen) = mpsc::unbounded_channel();
    let pumped = pump(core, inbox, Some(Arc::new(Recorder(sender))));
    tokio::time::timeout(Duration::from_secs(10), pumped)
        .await
        .expect("the pump ends with its stream");
    std::iter::from_fn(|| seen.try_recv().ok()).collect()
}

/// What one turn `t1` reports when it is claimed first and completes after `events`.
async fn turn_reports(origin: ClaimOrigin, events: Vec<Inbound>) -> Vec<Seen> {
    let mut messages = vec![claimed("t1", "one", origin)];
    messages.extend(events);
    messages.push(ended("t1"));
    let mut seen: Vec<Seen> = reported(messages)
        .await
        .into_iter()
        .map(|(intent_key, seen)| {
            assert_eq!(intent_key, "one");
            seen
        })
        .collect();
    assert_eq!(
        seen.pop(),
        Some(Seen::Settled(TurnOutcome::Completed)),
        "the turn settles after its last tool result"
    );
    seen
}

fn command(id: &str, status: &str, exit_code: Value) -> Value {
    json!({ "type": "commandExecution", "id": id, "command": "ls", "cwd": "/",
        "status": status, "exitCode": exit_code, "aggregatedOutput": "out" })
}

fn mcp(id: &str, status: &str, outcome: (&str, Value)) -> Value {
    let mut item = json!({ "type": "mcpToolCall", "id": id, "server": "akort", "tool": "ask",
        "status": status, "arguments": {}, "result": null, "error": null });
    item[outcome.0] = outcome.1;
    item
}

fn dynamic(id: &str, status: &str, items: Value) -> Value {
    json!({ "type": "dynamicToolCall", "id": id, "tool": "look", "status": status,
        "arguments": {}, "contentItems": items })
}

fn patch(id: &str, status: &str) -> Value {
    json!({ "type": "fileChange", "id": id, "status": status, "changes": [] })
}

#[tokio::test]
async fn every_reported_tool_call_gets_one_result_for_success_and_failure() {
    let image = json!({ "type": "inputImage", "imageUrl": "data:x" });
    let seen_and_image = format!("seen\n{image}");
    let blocks =
        json!({ "content": [{ "type": "text", "text": "a" }, { "type": "text", "text": "b" }] });
    let cases = [
        (command("c", "completed", json!(0)), "shell", true, "out"),
        (command("c", "completed", json!(2)), "shell", false, "out"),
        (
            command("c", "completed", Value::Null),
            "shell",
            false,
            "out",
        ),
        (command("c", "failed", json!(0)), "shell", false, "out"),
        (command("c", "declined", Value::Null), "shell", false, "out"),
        (
            mcp("c", "completed", ("result", blocks)),
            "mcp__akort__ask",
            true,
            "a\nb",
        ),
        (
            mcp("c", "failed", ("error", json!({ "message": "refused" }))),
            "mcp__akort__ask",
            false,
            "refused",
        ),
        (
            dynamic(
                "c",
                "completed",
                json!([{ "type": "inputText", "text": "seen" }, image]),
            ),
            "look",
            true,
            seen_and_image.as_str(),
        ),
        (dynamic("c", "failed", Value::Null), "look", false, ""),
        (patch("c", "completed"), "apply_patch", true, ""),
        (patch("c", "declined"), "apply_patch", false, ""),
    ];
    for (item, name, succeeded, output) in cases {
        let mut running = item.clone();
        running["status"] = json!("inProgress");
        let events = vec![started(running), finished(item.clone())];
        assert_eq!(
            turn_reports(ClaimOrigin::Delivered, events).await,
            [call("c", name), result("c", succeeded, output)],
            "{item}"
        );
    }
}

#[tokio::test]
async fn a_call_first_seen_when_it_finishes_is_reported_before_its_result() {
    let events = vec![finished(command("late", "completed", json!(0)))];
    assert_eq!(
        turn_reports(ClaimOrigin::Delivered, events).await,
        [call("late", "shell"), result("late", true, "out")]
    );
}

#[tokio::test]
async fn repeated_items_and_items_without_an_id_add_nothing() {
    let running = || command("c", "inProgress", Value::Null);
    let mut nameless = command("c", "completed", json!(0));
    nameless.as_object_mut().unwrap().remove("id");
    let events = vec![
        finished(nameless),
        started(running()),
        started(running()),
        finished(command("c", "completed", json!(0))),
        finished(command("c", "failed", json!(1))),
        started(running()),
        finished(json!({ "type": "agentMessage", "id": "m", "text": "hi" })),
        finished(json!({ "type": "webSearch", "id": "w", "query": "q" })),
    ];
    assert_eq!(
        turn_reports(ClaimOrigin::Delivered, events).await,
        [call("c", "shell"), result("c", true, "out")]
    );
}

#[tokio::test]
async fn a_resumed_turn_passes_an_unknown_result_on_once_without_inventing_a_call() {
    let events = vec![
        finished(command("before", "completed", json!(0))),
        finished(command("before", "completed", json!(0))),
        started(patch("after", "inProgress")),
        finished(patch("after", "completed")),
    ];
    assert_eq!(
        turn_reports(ClaimOrigin::Resumed, events).await,
        [
            result("before", true, "out"),
            call("after", "apply_patch"),
            result("after", true, ""),
        ]
    );
}

#[tokio::test]
async fn a_result_reaches_only_the_attempt_that_owns_its_turn() {
    let done = || command("same-id", "completed", json!(0));
    let seen = reported(vec![
        claimed("t1", "one", ClaimOrigin::Delivered),
        finished(done()),
        item_event("item/completed", "t2", done()),
        item_event("item/completed", "unclaimed", done()),
        ended("t1"),
        finished(done()),
        claimed("t2", "two", ClaimOrigin::Delivered),
        ended("t2"),
    ])
    .await;
    let settled = || Seen::Settled(TurnOutcome::Completed);
    let expected: Vec<(String, Seen)> = ["one", "two"]
        .into_iter()
        .flat_map(|intent_key| {
            [
                call("same-id", "shell"),
                result("same-id", true, "out"),
                settled(),
            ]
            .map(|seen| (intent_key.to_owned(), seen))
        })
        .collect();
    assert_eq!(seen, expected);
}

#[tokio::test]
async fn a_message_sent_whole_is_shown_once_and_one_that_was_streamed_is_not_repeated() {
    let message = |id: &str, text: &str| json!({ "type": "agentMessage", "id": id, "text": text, "delivery": "async" });
    let delta = |id: &str, text: &str| {
        let params = json!({ "threadId": "thread", "turnId": "t1", "itemId": id, "delta": text });
        Inbound::Event(
            json!({ "method": "item/agentMessage/delta", "params": params }),
            1,
        )
    };
    let (ours, resumed) = (ClaimOrigin::Delivered, ClaimOrigin::Resumed);
    let whole = || vec![started(message("m", "")), finished(message("m", "words"))];
    let cases = [
        ("whole", ours, whole(), vec!["\n\nwords\n\n"]),
        (
            "whole, sent twice",
            ours,
            whole()
                .into_iter()
                .chain([finished(message("m", "words"))])
                .collect(),
            vec!["\n\nwords\n\n"],
        ),
        (
            "streamed",
            ours,
            vec![
                started(message("m", "")),
                delta("m", "wor"),
                delta("m", "ds"),
                finished(message("m", "words")),
            ],
            vec!["wor", "ds"],
        ),
        (
            "empty and damaged pieces, then whole",
            ours,
            vec![
                started(message("m", "")),
                delta("m", ""),
                item_event("item/agentMessage/delta", "t1", Value::Null),
                Inbound::Event(
                    json!({ "method": "item/agentMessage/delta",
                        "params": { "turnId": "t1", "itemId": "m", "delta": 7 } }),
                    1,
                ),
                finished(message("m", "words")),
            ],
            vec!["\n\nwords\n\n"],
        ),
        (
            "more messages than are remembered",
            ours,
            (0..2_500)
                .flat_map(|index| {
                    let item = message(&index.to_string(), "words");
                    [started(item.clone()), finished(item)]
                })
                .collect(),
            vec!["\n\nwords\n\n"; 2_500],
        ),
        (
            "as many begun as are remembered, then all whole",
            ours,
            (0..1024)
                .map(|index| started(message(&index.to_string(), "")))
                .chain((0..1024).map(|index| finished(message(&index.to_string(), "words"))))
                .collect(),
            vec!["\n\nwords\n\n"; 1024],
        ),
        // Judged by the message, not by comparing texts.
        (
            "streamed, with another end",
            ours,
            vec![
                started(message("m", "")),
                delta("m", "words "),
                finished(message("m", "words")),
                started(message("m", "")),
                finished(message("m", "words")),
            ],
            vec!["words "],
        ),
        (
            "whole, then streamed",
            ours,
            whole().into_iter().chain([delta("m", "words")]).collect(),
            vec!["\n\nwords\n\n"],
        ),
        (
            "streamed across a restart",
            resumed,
            vec![delta("m", "ds"), finished(message("m", "words"))],
            vec!["ds"],
        ),
        (
            "empty",
            ours,
            vec![started(message("m", "")), finished(message("m", ""))],
            vec![],
        ),
        // Its begin, and perhaps part of its text, went to the daemon before the restart.
        (
            "begun before a restart",
            resumed,
            vec![finished(message("m", "words"))],
            vec![],
        ),
        (
            "whole, in a turn that nobody claimed",
            ours,
            ["item/started", "item/completed"]
                .map(|method| item_event(method, "t2", message("m", "words")))
                .into(),
            vec![],
        ),
        (
            "whole, after a restart",
            resumed,
            whole(),
            vec!["\n\nwords\n\n"],
        ),
    ];
    for (name, origin, events, expected) in cases {
        let mut messages = vec![claimed("t1", "i1", origin)];
        messages.extend(events);
        messages.push(ended("t1"));
        let texts: Vec<String> = reported(messages)
            .await
            .into_iter()
            .filter_map(|(_, seen)| match seen {
                Seen::Text(text) => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(texts, expected, "{name}");
    }
    println!("variants: 13");
}
