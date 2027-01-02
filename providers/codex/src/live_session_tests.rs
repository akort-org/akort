//! Sessions driven through the adapter against a fake app-server.

use super::test_support::{
    StandInHost, accept_ws, server_frame, short_root, write_binding_record, write_host_record,
};
use super::tests::{codex_fixture, contained_instance, fallback_home, worktree_spec};
use super::tool_result_tests::{Recorder, Seen, attempt, result};
use super::*;

const LIMIT: Duration = Duration::from_secs(10);

/// Serves one connection: `thr-old` is loaded and runs `turn-old`, which finishes a command once it was listed.
async fn serve(listener: tokio::net::UnixListener, turns: mpsc::UnboundedSender<Value>) {
    let (mut reader, mut write) = accept_ws(&listener).await;
    while let Ok(ws::Message::Text(text)) = ws::read_message(&mut reader, MAX_FRAME_BYTES).await {
        let request: Value = serde_json::from_str(&text).unwrap();
        let params = &request["params"];
        let mut events = Vec::new();
        let answer = match request["method"].as_str().unwrap() {
            "thread/loaded/list" => json!({ "data": ["thr-old"] }),
            "config/read" => json!({ "layers": [{ "name": { "type": "sessionFlags" } }] }),
            "thread/start" => json!({ "thread": { "id": "thr-new" } }),
            "thread/resume" => json!({ "thread": { "id": params["threadId"] } }),
            "turn/start" => {
                turns.send(params.clone()).unwrap();
                json!({ "turn": { "id": format!("turn-{}", params["clientUserMessageId"]) } })
            }
            "thread/turns/list" => {
                let item = json!({ "type": "commandExecution", "id": "cmd", "command": "ls",
                    "cwd": "/", "status": "completed", "exitCode": 0, "aggregatedOutput": "out" });
                events.push(json!({ "method": "item/completed", "params": {
                    "threadId": "thr-old", "turnId": "turn-old", "item": item } }));
                events.push(json!({ "method": "turn/completed", "params": {
                    "threadId": "thr-old", "turn": { "id": "turn-old", "status": "completed" } } }));
                json!({ "data": [{ "id": "turn-old", "status": "inProgress" }] })
            }
            other => panic!("unexpected {other}"),
        };
        let answer = json!({ "id": request["id"], "result": answer });
        for message in std::iter::once(answer).chain(events) {
            let frame = server_frame(&message.to_string());
            write.write_all(&frame).await.unwrap();
        }
    }
}

struct Rig {
    app: CodexAppServer,
    uri: String,
    meta: PathBuf,
    turns: mpsc::UnboundedReceiver<Value>,
    seen: mpsc::UnboundedReceiver<(String, Seen)>,
    dir: akort_daemon_kernel::test_support::TempDir,
    _host: StandInHost,
}

impl Rig {
    fn new() -> Self {
        let dir = short_root();
        let (observed, seen) = mpsc::unbounded_channel();
        let (app, _config) = codex_fixture(&dir, []);
        let app = app.with_observer(Arc::new(Recorder(observed)));
        let launcher = app.supervisor.launcher();
        let (dirs, uri) = contained_instance(launcher, "a1", "inst");
        let home = fallback_home(launcher, &dirs);
        let host = StandInHost::spawn();
        write_host_record(&dirs, host.pid(), &home, "a1");
        let listener = tokio::net::UnixListener::bind(&dirs.address.socket).unwrap();
        let (sent, turns) = mpsc::unbounded_channel();
        tokio::spawn(serve(listener, sent));
        Self {
            app,
            uri,
            meta: dirs.meta,
            turns,
            seen,
            dir,
            _host: host,
        }
    }

    fn key() -> SessionKey {
        akort_daemon_kernel::test_support::key("a1", "codex", "acct")
    }

    fn binding(&self, token: &str) -> SessionBinding {
        SessionBinding {
            resume_attempt_id: "resume".into(),
            session_gen: 1,
            session_bind_token: token.into(),
            control_channel_uri: Some(self.uri.clone()),
        }
    }

    fn spec(&self, effort: Option<&str>) -> LaunchSpec {
        LaunchSpec {
            effort: effort.map(str::to_owned),
            ..worktree_spec(&self.dir.0, BTreeMap::new())
        }
    }

    /// Reattaches `thr-old`, as a daemon does after its restart, which also publishes the host for later launches.
    async fn reattached(&self) -> SessionLaunch {
        let binding = self.binding("tok-old");
        write_binding_record(&self.meta, &binding, "thr-old");
        let key = Self::key();
        let reattached = self.app.reattach(&key, &binding);
        let reattached = tokio::time::timeout(LIMIT, reattached).await.unwrap();
        reattached.unwrap().launch
    }

    /// The `turn/start` parameters the host received for a turn delivered to `launch`.
    async fn turn_start(&mut self, launch: &SessionLaunch, intent_key: &str) -> Value {
        let turn = TurnRequest {
            attempt: attempt(intent_key),
            thread_id: "thread".into(),
            text: "go".into(),
            replay: None,
        };
        let delivered = self.app.deliver_turn(launch, &turn);
        let delivered = tokio::time::timeout(LIMIT, delivered).await.unwrap();
        delivered.unwrap();
        let params = self.turns.try_recv().unwrap();
        assert_eq!(params["clientUserMessageId"], intent_key);
        assert_eq!(params["threadId"], launch.external_session_id.as_str());
        params
    }
}

#[tokio::test]
async fn every_turn_of_a_spawned_or_resumed_session_carries_its_effort() {
    let mut rig = Rig::new();
    rig.reattached().await;
    let key = Rig::key();

    let (binding, spec) = (rig.binding("tok-new"), rig.spec(Some("high")));
    let spawned = rig.app.spawn(&key, &spec, &binding);
    let spawned = tokio::time::timeout(LIMIT, spawned).await.unwrap().unwrap();
    for intent_key in ["first", "second"] {
        let params = rig.turn_start(&spawned, intent_key).await;
        assert_eq!(params["effort"], "high", "{params}");
    }

    let (binding, spec) = (rig.binding("tok-resumed"), rig.spec(Some("low")));
    let resumed = rig.app.resume(&key, &spec, "thr-resumed", &binding);
    let resumed = tokio::time::timeout(LIMIT, resumed).await.unwrap().unwrap();
    let params = rig.turn_start(&resumed, "third").await;
    assert_eq!(params["effort"], "low", "{params}");

    let (binding, spec) = (rig.binding("tok-plain"), rig.spec(None));
    let plain = rig.app.resume(&key, &spec, "thr-plain", &binding);
    let plain = tokio::time::timeout(LIMIT, plain).await.unwrap().unwrap();
    let params = rig.turn_start(&plain, "fourth").await;
    assert!(params.get("effort").is_none(), "{params}");
}

#[tokio::test]
async fn a_reattached_session_sends_the_effort_it_was_opened_with() {
    let mut rig = Rig::new();
    let binding = rig.binding("tok-old");
    write_binding_record(&rig.meta, &binding, "thr-old");
    Bindings(&rig.meta)
        .update(&binding, |record| record.effort = Some("high".into()))
        .unwrap();
    let launch = rig.reattached().await;
    let params = rig.turn_start(&launch, "after-restart").await;
    assert_eq!(params["effort"], "high", "{params}");
}

#[tokio::test]
async fn an_opened_session_records_its_effort_and_an_unreadable_record_refuses_its_reattach() {
    let rig = Rig::new();
    rig.reattached().await;
    let key = Rig::key();
    let (binding, spec) = (rig.binding("tok-new"), rig.spec(Some("low")));
    let spawned = rig.app.spawn(&key, &spec, &binding);
    tokio::time::timeout(LIMIT, spawned).await.unwrap().unwrap();
    let record = Bindings(&rig.meta).open_record(&binding).unwrap();
    assert_eq!(record.effort.as_deref(), Some("low"));
    assert_eq!(record.thread_id.as_deref(), Some("thr-new"));

    rig.app.sessions.lock().clear();
    let path = rig.meta.join(BINDINGS_DIR).join(binding_file("tok-new"));
    std::fs::write(&path, "{}").unwrap();
    let refused = rig.app.reattach(&key, &binding);
    let refused = tokio::time::timeout(LIMIT, refused).await.unwrap();
    assert_eq!(refused, Err(ReattachRefused::Mismatch));
    assert!(rig.app.sessions.lock().is_empty());
}

#[tokio::test]
async fn a_binding_unbound_by_another_handle_is_neither_opened_nor_reattached() {
    let rig = Rig::new();
    rig.reattached().await;
    let key = Rig::key();
    let binding = rig.binding("tok-gone");
    write_binding_record(&rig.meta, &binding, "thr-old");
    Bindings(&rig.meta)
        .unbind(&binding, Some("thr-old"))
        .unwrap();
    let spawned = rig.app.spawn(&key, &rig.spec(None), &binding).await;
    assert!(
        matches!(spawned, Err(PoolError::BindingMismatch(_))),
        "{spawned:?}"
    );
    assert_eq!(
        rig.app.reattach(&key, &binding).await,
        Err(ReattachRefused::Absent)
    );
}

#[tokio::test]
async fn a_turn_adopted_after_a_restart_passes_on_a_result_whose_call_it_never_saw() {
    let mut rig = Rig::new();
    let launch = rig.reattached().await;
    let adopted = attempt("adopted");
    let tracked = rig.app.resume_tracking(&launch, &adopted, Some("turn-old"));
    tokio::time::timeout(LIMIT, tracked).await.unwrap().unwrap();
    for expected in [
        result("cmd", true, "out"),
        Seen::Settled(TurnOutcome::Completed),
    ] {
        let seen = tokio::time::timeout(LIMIT, rig.seen.recv()).await.unwrap();
        assert_eq!(seen, Some(("adopted".to_owned(), expected)));
    }
}
