use std::os::unix::fs::PermissionsExt;

use akort_daemon_kernel::outbox::OUTBOX_KIND_STEER;
use akort_daemon_workspace::artifacts::write_artifact_blob;

use super::super::tests::{Rig, TurnAdapter, no_spec, rig, send};
use super::*;
use crate::pool::{
    LaunchSpec, Prepared, Reattached, SessionBinding, TerminateOutcome, TurnAccepted,
};

const REFUSAL: &str = "restart this agent to open attachments";

/// The runner tests' adapter with a scripted answer on attachments, and a record of what was steered.
struct Reader {
    inner: Arc<TurnAdapter>,
    readable: Mutex<Result<(), String>>,
    steered: Mutex<Vec<String>>,
    cancelled: Mutex<usize>,
}

impl RuntimeAdapter for Reader {
    fn adapter_key(&self) -> &'static str {
        self.inner.adapter_key()
    }

    fn runtime_class(&self) -> RuntimeClass {
        self.inner.runtime_class()
    }

    fn prepare<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
    ) -> Io<'a, Result<Prepared, PoolError>> {
        self.inner.prepare(key, spec)
    }

    fn spawn<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        self.inner.spawn(key, spec, binding)
    }

    fn resume<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        external_session_id: &'a str,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        self.inner.resume(key, spec, external_session_id, binding)
    }

    fn reattach<'a>(
        &'a self,
        key: &'a SessionKey,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<Reattached, ReattachRefused>> {
        self.inner.reattach(key, binding)
    }

    fn terminate<'a>(
        &'a self,
        launch: &'a SessionLaunch,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
        self.inner.terminate(launch)
    }

    fn deliver_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        turn: &'a TurnRequest,
    ) -> Io<'a, Result<TurnAccepted, PoolError>> {
        self.inner.deliver_turn(launch, turn)
    }

    fn reconcile_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        intent_key: &'a str,
    ) -> Io<'a, TurnReconcile> {
        self.inner.reconcile_turn(launch, intent_key)
    }

    fn cancel_turn<'a>(
        &'a self,
        _launch: &'a SessionLaunch,
        _attempt: &'a TurnAttempt,
    ) -> Io<'a, Result<(), PoolError>> {
        *self.cancelled.lock() += 1;
        Box::pin(async { Ok(()) })
    }

    fn steer_turn<'a>(
        &'a self,
        _launch: &'a SessionLaunch,
        _attempt: &'a TurnAttempt,
        text: &'a str,
    ) -> Io<'a, Result<(), PoolError>> {
        self.steered.lock().push(text.to_owned());
        Box::pin(async { Ok(()) })
    }

    fn attachments_readable(&self, _launch: &SessionLaunch) -> Result<(), String> {
        self.readable.lock().clone()
    }
}

struct Setup {
    rig: Rig,
    reader: Arc<Reader>,
    runner: PoolRunner,
}

async fn setup(label: &str) -> Setup {
    let rig = rig(label, no_spec()).await;
    rig.warm().await;
    let reader = Arc::new(Reader {
        inner: rig.adapter.clone(),
        readable: Mutex::new(Ok(())),
        steered: Mutex::new(Vec::new()),
        cancelled: Mutex::new(0),
    });
    let runner = PoolRunner::new(
        rig.daemon.clone(),
        &RuntimeTable::empty().with(reader.clone()),
        rig.hibernator.clone(),
        rig.ledger.clone(),
    );
    Setup {
        rig,
        reader,
        runner,
    }
}

impl Setup {
    fn stored(&self, name: &str, bytes: &[u8]) -> v1::Attachment {
        v1::Attachment {
            id: "artifact-1".into(),
            media_type: "image/png".into(),
            byte_size: bytes.len() as u64,
            sha256: write_artifact_blob(self.rig.daemon.state_dir(), bytes).unwrap(),
            name: name.into(),
            ..Default::default()
        }
    }

    async fn send(
        &self,
        text: &str,
        attachments: Vec<v1::Attachment>,
    ) -> Result<DispatchAck, DispatchError> {
        let mut intent = self.rig.dispatch(send(text)).await;
        intent.attachments = attachments;
        self.runner.dispatch(intent).await
    }

    /// A steer claimed against the turn that is open now.
    async fn steer(
        &self,
        method: v1::SteerMethod,
        attachments: Vec<v1::Attachment>,
    ) -> Result<DispatchAck, DispatchError> {
        let fence = store::write(&self.rig.daemon, |tx| {
            tx.sql.execute(
                "INSERT INTO outbox (intent_key, kind, payload, state, claim_generation, created_cursor, target_kind, target_id)
                 VALUES ('steer-1', ?1, x'7b7d', 'claimed', 1, 0, 'agents', 'a1')",
                params![OUTBOX_KIND_STEER],
            )?;
            Ok(store::turn_fence(tx, "a1"))
        })
        .await
        .unwrap();
        let intent = AgentDispatch {
            intent_key: "steer-1".into(),
            claim_generation: 1,
            agent_id: "a1".into(),
            thread_id: "thread-a1".into(),
            turn_id: "turn-a1-1".into(),
            turn_generation: fence.turn_gen,
            command_id: "cmd-steer".into(),
            action: AgentDispatchAction::Steer {
                method,
                payload_text: "look".into(),
                promoted_item_id: None,
            },
            attachments,
            origin: fence,
            authorization: Some(DispatchAuthorization {
                agent_id: "a1".into(),
                key: Some(self.rig.key.clone()),
                turn_gen: fence.turn_gen,
                pin_gen: fence.pin_gen,
                session_gen: 1,
            }),
        };
        self.runner.dispatch(intent).await
    }

    async fn start_turn(&self) {
        self.rig.enqueue_send("hello").await;
        let report = self
            .rig
            .daemon
            .drain_agent_outbox_gated(&self.runner, self.rig.hibernator.clone())
            .await
            .unwrap();
        assert_eq!((report.settled, report.failed), (1, 0), "{report:?}");
        assert!(!self.rig.open_attempt_cleared(), "the turn is open");
    }

    fn agent_folder(&self) -> std::path::PathBuf {
        self.rig.daemon.state_dir().join("agent-sockets/a1")
    }
}

/// The paths a turn text names, each checked to be there and private.
fn named_files(text: &str) -> Vec<Vec<u8>> {
    let (_, block) = text
        .split_once("[Attachments: open these files]\n")
        .expect("the block");
    block
        .lines()
        .map(|line| {
            let line = line.strip_prefix("- ").expect("one file per line");
            let (path, _) = line.rsplit_once(" (image/png, ").expect("type and size");
            let mode = std::fs::metadata(path).unwrap().permissions().mode();
            assert_eq!(mode & 0o7777, 0o600);
            std::fs::read(path).unwrap()
        })
        .collect()
}

#[tokio::test]
async fn a_send_names_its_files_after_its_text() {
    let setup = setup("attach-send").await;
    let files = vec![
        setup.stored("one.png", b"first"),
        setup.stored("two.png", b"second"),
    ];
    setup.send("look\n", files).await.expect("delivered");
    let turns = setup.rig.adapter.turns();
    assert_eq!(turns.len(), 1);
    let text = &turns[0].1.text;
    assert!(
        text.starts_with("look\n\n[Attachments: open these files]\n- /"),
        "{text}"
    );
    assert_eq!(named_files(text), [b"first".to_vec(), b"second".to_vec()]);
}

#[tokio::test]
async fn a_send_without_text_is_its_files_alone() {
    let setup = setup("attach-only").await;
    let files = vec![setup.stored("one.png", b"first")];
    setup.send("", files).await.expect("delivered");
    let text = setup.rig.adapter.turns()[0].1.text.clone();
    assert!(
        text.starts_with("[Attachments: open these files]\n- /"),
        "{text}"
    );
    assert_eq!(named_files(&text), [b"first".to_vec()]);
}

/// T56: a session whose record does not show the mount gets no turn, and nothing is written for it.
#[tokio::test]
async fn an_unreadable_folder_refuses_the_send_with_the_reason() {
    let setup = setup("attach-unreadable").await;
    *setup.reader.readable.lock() = Err(REFUSAL.into());
    let files = vec![setup.stored("one.png", b"first")];
    let refused = setup.send("look", files).await;
    assert_eq!(refused, Err(DispatchError::NotExecuted(REFUSAL.into())));
    assert!(setup.rig.adapter.turns().is_empty());
    assert!(setup.rig.open_attempt_cleared());
    assert!(!setup.agent_folder().join("attachments").exists());

    setup
        .send("plain", Vec::new())
        .await
        .expect("text needs no folder");
    assert_eq!(setup.rig.adapter.turns()[0].1.text, "plain");
}

/// T33: the turn never starts without its file.
#[tokio::test]
async fn a_missing_file_refuses_the_send() {
    let setup = setup("attach-gone").await;
    let file = setup.stored("one.png", b"first");
    let blob = setup.rig.daemon.state_dir().join("artifacts/sha256");
    std::fs::remove_file(blob.join(&file.sha256)).unwrap();
    let refused = setup.send("look", vec![file]).await;
    assert!(
        matches!(&refused, Err(DispatchError::NotExecuted(reason)) if reason.contains("missing")),
        "{refused:?}"
    );
    assert!(setup.rig.adapter.turns().is_empty());
    assert!(setup.rig.open_attempt_cleared());
}

#[tokio::test]
async fn a_steer_carries_its_files_into_the_open_turn() {
    let setup = setup("attach-steer").await;
    setup.start_turn().await;
    let files = vec![setup.stored("one.png", b"first")];
    setup
        .steer(v1::SteerMethod::SendNow, files)
        .await
        .expect("steered");
    let steered = setup.reader.steered.lock().clone();
    assert_eq!(steered.len(), 1);
    assert!(
        steered[0].starts_with("look\n\n[Attachments"),
        "{steered:?}"
    );
    assert_eq!(named_files(&steered[0]), [b"first".to_vec()]);
}

#[tokio::test]
async fn an_unreadable_folder_refuses_a_steer_with_the_reason() {
    let setup = setup("attach-steer-unreadable").await;
    setup.start_turn().await;
    *setup.reader.readable.lock() = Err(REFUSAL.into());
    let files = vec![setup.stored("one.png", b"first")];
    let refused = setup.steer(v1::SteerMethod::SendNow, files).await;
    assert_eq!(refused, Err(DispatchError::Permanent(REFUSAL.into())));
    assert!(setup.reader.steered.lock().is_empty());
}

#[tokio::test]
async fn a_restarting_steer_with_unreadable_files_leaves_the_open_turn_running() {
    let setup = setup("attach-steer-restart").await;
    setup.start_turn().await;
    *setup.reader.readable.lock() = Err(REFUSAL.into());
    let files = vec![setup.stored("one.png", b"first")];
    let refused = setup.steer(v1::SteerMethod::SafeRestart, files).await;
    assert_eq!(refused, Err(DispatchError::NotExecuted(REFUSAL.into())));
    assert_eq!(*setup.reader.cancelled.lock(), 0, "nothing was cancelled");
    assert!(!setup.rig.open_attempt_cleared());
}
