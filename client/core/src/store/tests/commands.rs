use std::sync::Arc;

use parking_lot::Mutex;

use super::helpers::{account_source, reference, seed, shadow_store};
use crate::client::Rpc;
use crate::client::idle::IdleClient;
use crate::command::Command;
use crate::outbox::{DeviceScope, DeviceStorage, LocalBatch, MemoryDeviceStorage, PendingIntent};
use crate::store::submit::ShownCommand;
use crate::store::{AkortStore, Inner, PendingCommand, PendingPhase, PendingPreview};
use crate::{ClientError, v1};

#[test]
fn guarded_commands_resolve_the_daemon_cas_revision() {
    let store = shadow_store();
    seed(&store, |view| {
        Arc::make_mut(&mut view.plan_nodes).insert(
            "n".into(),
            v1::PlanNode {
                id: "n".into(),
                revision: 9,
                structural_revision: 4,
                ..Default::default()
            },
        );
        view.apply_import_manifest(v1::ImportManifest {
            r#ref: reference("import_manifest", "im", 3),
            ..Default::default()
        })
        .unwrap();
    });
    let (target, revision) = store.design_target("n");
    assert_eq!(revision, 4, "design gates guard structural_revision");
    assert_eq!(target.node_id.as_deref(), Some("n"));
    assert_eq!(target.entity_id.as_deref(), Some("n"));
    let manifest = |revision| v1::Ref {
        kind: "imports".into(),
        id: "im".into(),
        revision,
        environment_id: String::new(),
    };
    assert_eq!(store.import_manifest_revision(&manifest(0)), Ok(3));
    assert_eq!(store.import_manifest_revision(&manifest(7)), Ok(7));
    assert!(
        store
            .import_manifest_revision(&v1::Ref {
                id: "unknown".into(),
                ..manifest(0)
            })
            .is_err()
    );
}

#[tokio::test]
async fn unresolvable_guarded_commands_fail_before_the_outbox() {
    let store = shadow_store();
    let unknown = v1::Ref {
        kind: "imports".into(),
        id: "unknown".into(),
        revision: 0,
        environment_id: String::new(),
    };
    for result in [
        store
            .stage_import(unknown.clone(), v1::DuplicatePolicy::default())
            .await,
        store.commit_import(unknown.clone()).await,
        store.cancel_import(unknown.clone()).await,
        store.remove_import(unknown, 0).await,
        store
            .update_scope("agent-unknown", "", 1, Default::default())
            .await,
    ] {
        assert!(
            matches!(result, Err(ClientError::InvalidArgument(_))),
            "{result:?}"
        );
    }
    assert!(
        store
            .fetch_artifact(store.target(), "a", &"a".repeat(64), 1)
            .await
            .is_err()
    );
    assert!(store.snapshot().pending.is_empty());
}

#[derive(Default)]
struct RecordingStorage {
    memory: MemoryDeviceStorage,
    intents: Mutex<Vec<PendingIntent>>,
}

impl DeviceStorage for RecordingStorage {
    fn load(&self, scope: DeviceScope) -> Rpc<crate::outbox::LocalState> {
        self.memory.load(scope)
    }
    fn commit(&self, batch: LocalBatch) -> Rpc<()> {
        self.intents
            .lock()
            .extend(batch.put_intents.iter().cloned());
        self.memory.commit(batch)
    }
}

fn recording_store() -> (AkortStore, Arc<RecordingStorage>) {
    let storage = Arc::new(RecordingStorage::default());
    let store = AkortStore::with_storage(
        Arc::new(IdleClient),
        DeviceScope {
            environment_id: "env-local".into(),
            principal_id: "owner".into(),
            device_id: "dev".into(),
        },
        storage.clone(),
    );
    (store, storage)
}

#[tokio::test]
async fn raw_secret_in_account_source_is_refused_before_show_or_outbox() {
    let (store, storage) = recording_store();
    let raw_secret = "sk-live-super-secret-value-12345";
    let overlong = format!("vault:{}", "k".repeat(akort_proto::MAX_SECRET_REF_BYTES));
    let bad_values = [
        raw_secret,
        "vault:",
        "keychain:",
        "vault:line1\nline2",
        "keychain:has\0nul",
        overlong.as_str(),
    ];
    for bad in bad_values {
        for field in ["secret_ref", "client_key_ref"] {
            let mut source = account_source("a1", 1, 0);
            match field {
                "secret_ref" => source.secret_ref = Some(bad.to_owned()),
                "client_key_ref" => source.client_key_ref = Some(bad.to_owned()),
                _ => unreachable!(),
            }
            let commands = [
                Command::AddAccountSource(v1::AddAccountSourceRequest {
                    meta: None,
                    source: Some(source.clone()),
                    import_source_path: None,
                    keyless: false,
                }),
                Command::UpdateAccountSource(v1::UpdateAccountSourceRequest {
                    meta: None,
                    source: Some(source),
                }),
            ];
            for command in commands {
                let rpc = store.submit(command);
                assert!(
                    store.snapshot().pending.is_empty(),
                    "refused command must not publish a pending row before polling"
                );
                let err = rpc.await.expect_err("raw secret must be refused");
                assert!(
                    matches!(err, ClientError::InvalidArgument(_)),
                    "expected InvalidArgument, got {err:?}"
                );
                let msg = err.to_string();
                assert!(msg.contains(field), "error must name {field}: {msg}");
                if !akort_proto::SECRET_REF_SCHEMES.contains(&bad) {
                    assert!(
                        !msg.contains(bad),
                        "error must never quote the secret value: {msg}"
                    );
                }
                assert!(store.snapshot().pending.is_empty());
                assert!(storage.intents.lock().is_empty());
            }
        }
    }
}

#[tokio::test]
async fn submit_shown_also_refuses_raw_secret_and_clears_pending_row() {
    let (store, storage) = recording_store();
    let raw_secret = "sk-direct-submit-shown-secret";
    let mut source = account_source("a2", 1, 0);
    source.client_key_ref = Some(raw_secret.to_owned());
    let mut command = Command::UpdateAccountSource(v1::UpdateAccountSourceRequest {
        meta: None,
        source: Some(source),
    });
    let id = command.bind("env-local", "dev");
    let shown = ShownCommand::publish(
        store.inner.clone(),
        PendingCommand {
            client_request_id: id,
            method: command.method(),
            target: None,
            phase: PendingPhase::Sending,
            preview: PendingPreview::None,
        },
    );
    let err = Inner::submit_shown(shown, command, None)
        .await
        .expect_err("submit_shown must refuse raw client_key_ref");
    let msg = err.to_string();
    assert!(msg.contains("client_key_ref"), "{msg}");
    assert!(!msg.contains(raw_secret), "{msg}");
    assert!(store.snapshot().pending.is_empty());
    assert!(storage.intents.lock().is_empty());
}

#[tokio::test]
async fn valid_secret_refs_survive_in_the_outbox_payload() {
    let (store, storage) = recording_store();
    let mut source = account_source("a3", 1, 0);
    source.secret_ref = Some("vault:akort/account/claude/a3/mgmt".into());
    source.client_key_ref = Some("keychain:akort/account/claude/a3/client".into());
    let command = Command::AddAccountSource(v1::AddAccountSourceRequest {
        meta: None,
        source: Some(source.clone()),
        import_source_path: None,
        keyless: false,
    });
    // IdleClient fails on transport, after the intent is recorded in the outbox.
    let _ = store.submit(command).await;
    let intents = storage.intents.lock();
    assert_eq!(intents.len(), 1);
    let decoded = Command::decode(&intents[0].method, &intents[0].payload)
        .expect("persisted command decodes");
    match decoded {
        Command::AddAccountSource(req) => {
            let stored = req.source.expect("source preserved");
            assert_eq!(stored.secret_ref, source.secret_ref);
            assert_eq!(stored.client_key_ref, source.client_key_ref);
        }
        other => panic!("expected AddAccountSource, got {other:?}"),
    }
}
