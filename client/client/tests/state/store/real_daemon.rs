
use std::path::{Path, PathBuf};
use std::sync::Arc;

use akort_client::identity::DeviceKeys;
use akort_client::mesh::MeshPins;
use akort_client::shadow::atlas::{ENV_LOCAL, NODE_MAP_VIEW, NODE_POSITION_EVENT};
use akort_client::{
    AkortClient, AkortStore, BackendMode, ClientError, ConnectionState, DeviceScope, DeviceSigner,
    GrpcAuth, GrpcTransport, InterestPhase, PairingInput, StoreSnapshot, connect_with_auth, v1,
};
use akort_daemon_kernel::error::DaemonError;
use akort_daemon_kernel::identity::{Actor, PeerTransport};
use akort_daemon_kernel::mesh::ConnCtx;
use akort_daemon_mesh::pairing;
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_daemon_runtime::mesh_rpc;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::common::{DEVICE, issue_code, phase, scope, target, until, within};

const ROLE: &str = "implementer";
const MODEL: &str = "gpt-6.3-astra";

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!("akort-{label}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&path).expect("temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Live {
    daemon: Arc<AkortDaemon>,
    endpoint: String,
    stop: Option<oneshot::Sender<()>>,
    server: Option<JoinHandle<Result<(), DaemonError>>>,
    _dir: TempDir,
}

impl Live {
    async fn start() -> Self {
        let dir = TempDir::new("store-live");
        let daemon = AkortDaemon::open(
            DaemonConfig::new(&dir.0)
                .with_account_providers(akort_daemon_harness::test_support::account_port())
                .with_atlas_seed()
                .with_trusted_local_device(Some(DEVICE.to_owned())),
        )
        .expect("open seeded daemon");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let endpoint = format!("grpc://{}", listener.local_addr().expect("local addr"));
        let (stop, stopped) = oneshot::channel::<()>();
        let server = tokio::spawn(akort_daemon_runtime::server::serve_with_shutdown(
            listener,
            daemon.clone(),
            async {
                let _ = stopped.await;
            },
        ));
        Self {
            daemon,
            endpoint,
            stop: Some(stop),
            server: Some(server),
            _dir: dir,
        }
    }

    async fn client(&self, auth: GrpcAuth) -> Arc<dyn AkortClient> {
        let connected = connect_with_auth(
            BackendMode::parse(&self.endpoint).expect("grpc endpoint"),
            Some(auth),
        )
        .await
        .expect("connect");
        assert!(connected.shadow.is_none(), "gRPC never carries Shadow");
        connected.client
    }

    /// Pairs a phone over pinned TLS the way the mobile app does; its client proves every subscribe.
    async fn paired_phone(&self) -> (Arc<dyn AkortClient>, DeviceScope) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind tls");
        let authority = listener.local_addr().expect("tls addr").to_string();
        tokio::spawn(mesh_rpc::serve::serve_tls_listener_with_shutdown(
            self.daemon.clone(),
            listener,
            std::future::pending(),
        ));
        let offer = pairing::create_offer(
            &self.daemon,
            &Actor::owner(),
            &ConnCtx::from_peer_transport(PeerTransport::UnixSocket),
            v1::CreatePairingOfferRequest {
                joiner_kind: Some(v1::PairingJoinerKind::Device as i32),
                requested_scopes: vec!["read".to_owned(), "write".to_owned()],
                ..Default::default()
            },
        )
        .await
        .expect("pairing offer");
        let scope = DeviceScope {
            environment_id: ENV_LOCAL.to_owned(),
            principal_id: "owner".to_owned(),
            device_id: "phone-paired".to_owned(),
        };
        let signer = DeviceSigner::new(
            Arc::new(DeviceKeys::generate().expect("device keys")),
            scope.device_id.clone(),
            scope.principal_id.clone(),
            scope.environment_id.clone(),
        );
        let input = PairingInput::Qr(offer.qr.expect("qr"));
        let mut pending = within(GrpcTransport::pair_start_at(
            &authority,
            input,
            signer.clone(),
        ))
        .await
        .expect("PairStart");
        let paired = within(pending.finish()).await.expect("PairFinish");
        let bearer = paired.bearer.clone().expect("a direct pairing's bearer");
        let mode = BackendMode::GrpcTls {
            authority,
            pins: Some(MeshPins::from_pairing(&paired).expect("host pins")),
            device: Some(signer),
        };
        let auth = GrpcAuth::new(&scope.principal_id, &scope.device_id, bearer);
        let connected = within(connect_with_auth(mode, Some(auth)))
            .await
            .expect("connect over TLS");
        (connected.client, scope)
    }

    fn node(&self, node_id: &str) -> v1::PlanNode {
        self.daemon
            .read(|s| s.get::<v1::PlanNode>(node_id).cloned())
            .expect("plan node")
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(server) = self.server.take() {
            server.abort();
        }
        self.daemon.shutdown();
    }
}

fn live(snapshot: &StoreSnapshot, interest: &str) -> bool {
    snapshot
        .interest(interest)
        .is_some_and(|i| i.phase == InterestPhase::Live && i.applied_cursor.is_some())
}

async fn environment_store(client: Arc<dyn AkortClient>, scope: DeviceScope) -> AkortStore {
    let store = AkortStore::new(client, scope);
    store.open_environment_interest();
    store.start();
    until(&store, |s| live(s, "environment")).await;
    store
}

fn completed(result: Result<v1::Receipt, ClientError>, what: &str) -> v1::Receipt {
    let receipt = result.unwrap_or_else(|error| panic!("{what}: {error:?}"));
    assert_eq!(
        phase(&receipt),
        v1::ReceiptPhase::Completed,
        "{what}: {receipt:?}"
    );
    receipt
}

fn revision_conflict(result: Result<v1::Receipt, ClientError>, what: &str) {
    match result {
        Ok(receipt) => {
            assert_ne!(
                phase(&receipt),
                v1::ReceiptPhase::Completed,
                "{what}: {receipt:?}"
            );
            assert_eq!(
                issue_code(&receipt),
                Some(v1::IssueCode::RevisionConflict),
                "{what}: {receipt:?}"
            );
        }
        Err(ClientError::Conflict(_)) => {}
        Err(other) => panic!("{what}: expected a revision conflict, got {other:?}"),
    }
}

fn make_repo(root: &Path) -> String {
    std::fs::create_dir_all(root.join(".git")).expect("git dir");
    std::fs::create_dir_all(root.join("src")).expect("src dir");
    std::fs::write(root.join("src/main.rs"), "fn main() {}\n").expect("source file");
    std::fs::canonicalize(root)
        .expect("canonical repo")
        .to_string_lossy()
        .into_owned()
}

fn manifest_revision(store: &AkortStore, manifest_id: &str) -> u64 {
    store
        .snapshot()
        .import_manifests
        .get(manifest_id)
        .and_then(|m| m.r#ref.as_ref())
        .map_or(0, |r| r.revision)
}

async fn preview(store: &AkortStore, repo: &str) -> v1::Ref {
    let receipt = completed(
        store
            .preview_import(v1::Ref {
                kind: "repo".into(),
                id: repo.into(),
                ..Default::default()
            })
            .await,
        "preview_import",
    );
    let manifest = receipt.result.expect("manifest ref");
    assert_eq!(manifest.kind, "imports");
    manifest
}

#[tokio::test]
async fn f707_paired_non_owner_device_reaches_live_against_a_real_daemon() {
    let live_daemon = Live::start().await;
    let (client, phone) = live_daemon.paired_phone().await;
    let window = || {
        Some(v1::Window {
            target: Some(target()),
            ..Default::default()
        })
    };
    let denied = client
        .list_account_sources(v1::ListAccountSourcesRequest {
            window: window(),
            ..Default::default()
        })
        .await;
    assert!(
        matches!(denied, Err(ClientError::Unauthorized(_))),
        "the daemon keeps account sources owner-only: {denied:?}"
    );
    let denied = client
        .get_update_status(v1::GetUpdateStatusRequest {
            target: Some(target()),
        })
        .await;
    assert!(
        matches!(denied, Err(ClientError::Unauthorized(_))),
        "the daemon keeps update status owner-only: {denied:?}"
    );

    let store = environment_store(client, phone).await;
    let s = store.snapshot();
    assert_eq!(s.connection, ConnectionState::Live);
    assert!(!s.missions.is_empty(), "core collections hydrate");
    assert!(s.account_sources.is_empty());
    assert!(s.update_status.is_none());
    let paired_generation = s.interest("environment").unwrap().generation;

    let owner = GrpcAuth::owner(DEVICE, live_daemon.daemon.owner_session_token());
    let control = environment_store(live_daemon.client(owner).await, scope()).await;
    assert_eq!(
        paired_generation,
        control
            .snapshot()
            .interest("environment")
            .unwrap()
            .generation,
        "the paired device went live in the owner's first generation: no PermissionDenied rebase"
    );
    control.close();
    store.close();
}

#[tokio::test]
async fn f708_f709_f710_owner_cas_transitions_succeed_against_a_real_daemon() {
    let live_daemon = Live::start().await;
    let owner = GrpcAuth::owner(DEVICE, live_daemon.daemon.owner_session_token());
    let client = live_daemon.client(owner).await;
    let store = environment_store(client.clone(), scope()).await;

    // F710: the store guards `policy.policy_revision` as `meta.expected_revision`.
    let initial = store.model_approval_policy(ROLE, MODEL).await.unwrap();
    assert_eq!(initial.policy_revision, 1);
    completed(
        store
            .set_model_approval_policy(v1::ModelApprovalPolicy {
                require_owner_approval: false,
                min_remaining_quota_pct: Some(20),
                ..initial.clone()
            })
            .await,
        "set policy at revision 1",
    );
    let second = store.model_approval_policy(ROLE, MODEL).await.unwrap();
    assert_eq!(second.policy_revision, 2);
    assert!(!second.require_owner_approval);
    revision_conflict(
        store
            .set_model_approval_policy(v1::ModelApprovalPolicy {
                require_owner_approval: true,
                ..initial
            })
            .await,
        "stale policy revision 1",
    );
    let unchanged = store.model_approval_policy(ROLE, MODEL).await.unwrap();
    assert_eq!(unchanged, second, "the stale write changed nothing");
    completed(
        store
            .set_model_approval_policy(v1::ModelApprovalPolicy {
                require_owner_approval: true,
                min_remaining_quota_pct: None,
                ..second
            })
            .await,
        "set policy at revision 2",
    );
    assert_eq!(
        store
            .model_approval_policy(ROLE, MODEL)
            .await
            .unwrap()
            .policy_revision,
        3
    );

    // F709: design decisions guard `structural_revision`, never the node's `revision`.
    let seeded = live_daemon.node(NODE_MAP_VIEW);
    assert_ne!(
        seeded.revision, seeded.structural_revision,
        "the seed separates the node's revisions"
    );
    let digest = "c".repeat(64);
    completed(
        store
            .attach_design_external(NODE_MAP_VIEW, "figma:map-view", &digest)
            .await,
        "attach design",
    );
    let gate = store.design_gate(NODE_MAP_VIEW).await.unwrap();
    assert_eq!(gate.state, Some(v1::DesignGateState::Pending as i32));
    let artifact_revision = gate.artifact.as_ref().expect("artifact").revision;
    let node = live_daemon.node(NODE_MAP_VIEW);
    assert_ne!(node.revision, node.structural_revision);
    let structural = node.structural_revision;
    until(&store, move |s| {
        s.plan_nodes
            .get(NODE_MAP_VIEW)
            .is_some_and(|n| n.structural_revision == structural)
    })
    .await;

    let wrong_guard = client
        .approve_design(v1::ApproveDesignRequest {
            meta: crate::common::meta(
                v1::Target {
                    node_id: Some(NODE_MAP_VIEW.into()),
                    entity_id: Some(NODE_MAP_VIEW.into()),
                    ..target()
                },
                node.revision,
            ),
            artifact_revision,
            content_digest: digest.clone(),
        })
        .await;
    revision_conflict(wrong_guard, "approve guarded by node.revision");
    completed(
        store
            .approve_design(NODE_MAP_VIEW, structural, artifact_revision, &digest)
            .await,
        "approve design",
    );
    let gate = store.design_gate(NODE_MAP_VIEW).await.unwrap();
    assert_eq!(gate.state, Some(v1::DesignGateState::Approved as i32));

    let revised_digest = "d".repeat(64);
    completed(
        store
            .attach_design_external(NODE_MAP_VIEW, "figma:map-view-2", &revised_digest)
            .await,
        "attach second design",
    );
    let gate = store.design_gate(NODE_MAP_VIEW).await.unwrap();
    let revised_revision = gate.artifact.as_ref().expect("artifact").revision;
    assert!(revised_revision > artifact_revision);
    let structural = live_daemon.node(NODE_MAP_VIEW).structural_revision;
    until(&store, move |s| {
        s.plan_nodes
            .get(NODE_MAP_VIEW)
            .is_some_and(|n| n.structural_revision == structural)
    })
    .await;
    completed(
        store
            .revise_design(
                NODE_MAP_VIEW,
                structural,
                revised_revision,
                "tighten spacing",
            )
            .await,
        "revise design",
    );
    completed(
        store
            .waive_design_gate(NODE_MAP_VIEW, structural, "owner accepts the current map")
            .await,
        "waive design gate",
    );

    // F708: import transitions carry the manifest revision, explicit or cached.
    let source = TempDir::new("store-import-src");
    let repo = make_repo(&source.0.join("repo-a"));
    let manifest = preview(&store, &repo).await;
    store.refresh_imports().await.unwrap();
    assert_eq!(manifest_revision(&store, &manifest.id), 1);
    let cached = v1::Ref {
        revision: 0,
        environment_id: String::new(),
        ..manifest.clone()
    };
    completed(
        store
            .stage_import(cached.clone(), v1::DuplicatePolicy::Skip)
            .await,
        "stage import (cached revision)",
    );
    store.refresh_imports().await.unwrap();
    assert_eq!(manifest_revision(&store, &manifest.id), 2);
    revision_conflict(
        store
            .commit_import(v1::Ref {
                revision: 1,
                ..cached.clone()
            })
            .await,
        "commit with a stale explicit revision",
    );
    let committed = completed(
        store.commit_import(cached.clone()).await,
        "commit import (cached revision)",
    );
    let copy = committed.result.expect("copy ref");
    assert!(
        ["projects", "threads"].contains(&copy.kind.as_str()),
        "{copy:?}"
    );
    store.refresh_imports().await.unwrap();
    let revision = manifest_revision(&store, &manifest.id);
    assert_eq!(revision, 3);
    completed(
        store.remove_import(copy, revision).await,
        "remove import (explicit revision)",
    );

    let repo_b = make_repo(&source.0.join("repo-b"));
    let second = preview(&store, &repo_b).await;
    completed(
        store
            .stage_import(
                v1::Ref {
                    revision: 1,
                    ..second.clone()
                },
                v1::DuplicatePolicy::Skip,
            )
            .await,
        "stage import (explicit revision)",
    );
    store.refresh_imports().await.unwrap();
    completed(
        store
            .cancel_import(v1::Ref {
                revision: 0,
                ..second
            })
            .await,
        "cancel import (cached revision)",
    );
    assert!(store.snapshot().pending.is_empty());
    store.close();
}

#[tokio::test]
async fn f727_f709_pre_attach_waiver_reads_back_and_stale_reviews_conflict_against_a_real_daemon() {
    let live_daemon = Live::start().await;
    let owner = GrpcAuth::owner(DEVICE, live_daemon.daemon.owner_session_token());
    let client = live_daemon.client(owner).await;
    let store = environment_store(client.clone(), scope()).await;
    let node_id = NODE_POSITION_EVENT;
    let waived_state = Some(v1::DesignGateState::Waived as i32);
    let reviewed = live_daemon.node(node_id).structural_revision;

    // F727: a waiver recorded before any artifact reads back as a sourceless gate.
    let waived = completed(
        store
            .waive_design_gate(node_id, reviewed, "pre-attach waiver")
            .await,
        "pre-attach waiver",
    );
    let gate = store
        .design_gate(node_id)
        .await
        .expect("a sourceless waived gate reads back");
    assert_eq!(gate.state, waived_state);
    let artifact = gate.artifact.as_ref().expect("the gate revision carrier");
    assert!(artifact.source.is_none());
    assert_eq!(artifact.revision, waived.revision);
    let s = store.snapshot();
    assert_eq!(s.design_gate(node_id), Some(&gate));
    assert!(
        s.design_artifacts.values().all(|a| a.source.is_some()),
        "no sourceless artifact is cached"
    );
    assert!(s.design_artifacts_for_node(node_id).is_empty());
    completed(
        store
            .revise_design(node_id, reviewed, artifact.revision, "revoke waiver")
            .await,
        "revoke the pre-attach waiver",
    );
    assert_ne!(
        store.design_gate(node_id).await.unwrap().state,
        waived_state
    );

    // F709: once the node's structure moves, the old reviewed revision conflicts instead of waiving the newer node.
    let node = live_daemon.node(node_id);
    completed(
        client
            .edit_node(v1::EditNodeRequest {
                meta: crate::common::meta(
                    v1::Target {
                        node_id: Some(node_id.into()),
                        entity_id: Some(node_id.into()),
                        ..target()
                    },
                    node.revision,
                ),
                patch_ref: Some(v1::Ref {
                    kind: "exclusive_resource".into(),
                    id: "gpu-f709".into(),
                    ..Default::default()
                }),
            })
            .await,
        "move the node's structure",
    );
    let moved = live_daemon.node(node_id).structural_revision;
    assert!(moved > reviewed);
    until(&store, move |s| {
        s.plan_nodes
            .get(node_id)
            .is_some_and(|n| n.structural_revision == moved)
    })
    .await;
    revision_conflict(
        store
            .waive_design_gate(node_id, reviewed, "stale review")
            .await,
        "waive at the stale reviewed revision",
    );
    assert_ne!(
        store.design_gate(node_id).await.unwrap().state,
        waived_state,
        "the stale waiver changed nothing"
    );
    completed(
        store
            .waive_design_gate(node_id, moved, "fresh review")
            .await,
        "waive at the current structural revision",
    );
    assert_eq!(
        store.design_gate(node_id).await.unwrap().state,
        waived_state
    );
    assert!(store.snapshot().pending.is_empty());
    store.close();
}
