//! Who may call each command that once fell back to a default level, with peer daemons enabled.

use akort_daemon_kernel::identity::{Actor, PeerTransport};
use akort_daemon_kernel::mesh::{
    ChannelBinding, ConnCtx, DeviceGrant, Locality, PEER_DAEMONS_HELD_BACK, PeerDaemons, Scope,
    ScopeSet, Transport, insert_device_key,
};
use akort_daemon_runtime::daemon::Command;
use akort_daemon_runtime::server::AkortService;
use akort_rpc::v1::environment_service_server::EnvironmentService;
use akort_rpc::v1::mission_service_server::MissionService;
use akort_rpc::v1::plan_service_server::PlanService;
use akort_rpc::v1::pr_service_server::PrService;
use akort_rpc::v1::routing_service_server::RoutingService;
use akort_rpc::v1::tree_service_server::TreeService;
use tonic::service::Interceptor;
use tonic::{Request, Response, Status};

#[cfg(target_os = "linux")]
use super::access::ReadWatch;
use super::*;

const RECEIPTS: &str = "SELECT COUNT(*) FROM receipts";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Who {
    Owner,
    Phone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    OwnerOnly,
    OwnerOrDevice,
}

/// One command of the table after `who` called it.
struct Called {
    level: Level,
    method: &'static str,
    peer_only: bool,
    outcome: Outcome,
    receipts: i64,
}

/// A daemon with peers enabled, its Owner, and a phone of the Owner's principal that holds every scope.
struct Rig {
    live: Live,
    service: AkortService,
}

impl Rig {
    async fn start(dir: &TestDir) -> Self {
        let config = seeded_config(dir, clock()).with_peer_daemons(PeerDaemons::Enabled);
        let live = Live::start(AkortDaemon::open(config).expect("open daemon")).await;
        let key = ed25519_dalek::SigningKey::from_bytes(&[3; 32]);
        let grant = DeviceGrant {
            device_id: ids::DEVICE_PHONE.into(),
            principal_id: owner().principal,
            ed25519_pub: key.verifying_key().to_bytes(),
            x25519_pub: [9; 32],
            scopes: ScopeSet::of(&Scope::ALL),
            revoked: false,
        };
        live.daemon
            .host(move |tx| {
                let mut phone = tx
                    .get::<v1::Device>(ids::DEVICE_PHONE)
                    .cloned()
                    .expect("seeded phone");
                phone.principal_id = grant.principal_id.clone();
                tx.put(phone);
                assert!(insert_device_key(tx, &grant, b"cert", 0)?, "a new grant");
                Ok(())
            })
            .await
            .expect("host")
            .expect("pair the phone");
        let service = AkortService::new(live.daemon.clone());
        Self { live, service }
    }

    fn actor(who: Who) -> Actor {
        match who {
            Who::Owner => owner(),
            Who::Phone => Actor::device(owner().principal, ids::DEVICE_PHONE),
        }
    }

    fn ctx(who: Who) -> ConnCtx {
        match who {
            Who::Owner => ConnCtx::from_peer_transport(PeerTransport::LoopbackTcp),
            Who::Phone => ConnCtx {
                locality: Locality::Remote,
                transport: Transport::Tls,
                binding: ChannelBinding::TlsExporter([1; 32]),
                mesh_peer: None,
                device_static: None,
            },
        }
    }

    fn meta(who: Who, revision: u64) -> Option<v1::CommandMeta> {
        let mut meta = meta(local(), revision)?;
        meta.device_id = Self::actor(who).device;
        Some(meta)
    }

    /// `body` with the credentials and the connection of `who`.
    fn request<T>(&self, who: Who, body: T) -> Request<T> {
        let mut caller = match who {
            Who::Owner => self.live.owner(),
            Who::Phone => Caller::phone(),
        };
        let signed = caller.call(Request::new(())).expect("credentials");
        let (metadata, extensions, ()) = signed.into_parts();
        let mut request = Request::from_parts(metadata, extensions, body);
        request.extensions_mut().insert(Self::ctx(who));
        request
    }

    async fn submit<C: Command>(
        &self,
        who: Who,
        command: C,
    ) -> Result<Response<v1::Receipt>, Status> {
        self.live
            .daemon
            .submit_from(&Self::actor(who), &Self::ctx(who), command)
            .await
            .map(Response::new)
    }

    fn receipts(&self) -> i64 {
        count(&self.live.daemon, RECEIPTS)
    }
}

macro_rules! blank {
    (SetAccountStatusRequest, $who:ident) => {
        v1::SetAccountStatusRequest {
            idempotency_key: rid(),
            ..Default::default()
        }
    };
    ($ty:ident, $who:ident) => {{
        let mut request = v1::$ty::default();
        request.meta = Rig::meta($who, 0);
        request
    }};
}

macro_rules! send {
    ($rig:ident, $who:ident, $command:ident, rpc $method:ident) => {
        $rig.service.$method($rig.request($who, $command))
    };
    ($rig:ident, $who:ident, $command:ident, submit) => {
        $rig.submit($who, $command)
    };
}

macro_rules! access_table {
    ($($level:ident { $($ty:ident => $($route:ident)+;)* })*) => {
        /// Calls every command of the table once as `who`, in order.
        async fn call_all(rig: &Rig, who: Who) -> Vec<Called> {
            let mut called = Vec::new();
            $($({
                let before = rig.receipts();
                let command = blank!($ty, who);
                let call = send!(rig, who, command, $($route)+);
                let outcome = Box::pin(observe(stringify!($ty), call)).await;
                called.push(Called {
                    level: Level::$level,
                    method: <v1::$ty as Command>::METHOD,
                    peer_only: <v1::$ty as Command>::PEER_ONLY,
                    outcome,
                    receipts: rig.receipts() - before,
                });
            })*)*
            called
        }
    };
}

// `submit` rows are the two RPCs whose mesh policy admits only a peer, so only a direct submit reaches their level.
access_table! {
    OwnerOnly {
        PreviewImportRequest => rpc preview_import;
        StageImportRequest => rpc stage_import;
        CommitImportRequest => rpc commit_import;
        CancelImportRequest => rpc cancel_import;
        RemoveImportRequest => rpc remove_import;
        SetMcpServerRequest => rpc set_mcp_server;
        RegisterHarnessRequest => rpc register_harness;
        KillProcessRequest => rpc kill_process;
        LinkEnvironmentRequest => rpc link_environment;
        UnlinkEnvironmentRequest => rpc unlink_environment;
        DispatchBranchRequest => rpc dispatch_branch;
        RunRemoteCommandRequest => submit;
        HandoffMissionRequest => rpc handoff_mission;
        PrepareTransferRequest => rpc prepare_transfer;
        DeliverPeerMessageRequest => submit;
    }
    OwnerOrDevice {
        CreateMissionRequest => rpc create_mission;
        ArchiveMissionRequest => rpc archive_mission;
        RenameMissionRequest => rpc rename_mission;
        RegenerateMissionTitleRequest => rpc regenerate_mission_title;
        AttachDesignRequest => rpc attach_design;
        LinkPrRequest => rpc link_pr;
        WatchPrRequest => rpc watch_pr;
        ApprovePrRequest => rpc approve_pr;
        DiscoverModelsRequest => rpc discover_models;
        SetFallbackPolicyRequest => rpc set_fallback_policy;
        FailbackRequest => rpc failback;
        SetAgentRouteRequest => rpc set_agent_route;
        SetAccountStatusRequest => rpc set_account_status;
    }
}

fn assert_owner_only(outcome: &Outcome, method: &str) {
    let status = outcome.as_ref().expect_err(method);
    assert_eq!(status.code(), Code::PermissionDenied, "{method}: {status}");
    let level = format!("owner-only command {method}");
    assert!(status.message().contains(&level), "{method}: {status}");
}

/// Any answer about the request itself passes; one about the caller or the hold-back does not.
fn assert_not_refused_for_access(who: Who, called: &Called) {
    let method = called.method;
    match &called.outcome {
        Err(status) => {
            let about_caller = matches!(
                status.code(),
                Code::PermissionDenied | Code::Unauthenticated
            );
            assert!(!about_caller, "{who:?} {method}: {status}");
            assert_ne!(
                status.message(),
                PEER_DAEMONS_HELD_BACK,
                "{who:?} {method}: {status}"
            );
        }
        Ok(receipt) => {
            let receipt = receipt.as_ref().expect("a command answers a receipt");
            assert_ne!(
                issue(receipt),
                Some(v1::IssueCode::PermissionDenied),
                "{who:?} {method}: {receipt:?}"
            );
        }
    }
}

#[tokio::test]
async fn a_phone_with_every_scope_reaches_only_the_commands_open_to_devices() {
    let dir = TestDir::new("command-access-phone");
    let rig = Rig::start(&dir).await;
    let called = call_all(&rig, Who::Phone).await;
    let (closed, open): (Vec<_>, Vec<_>) = called
        .iter()
        .partition(|called| called.level == Level::OwnerOnly);
    assert_eq!((closed.len(), open.len()), (15, 13));
    for called in closed {
        assert_owner_only(&called.outcome, called.method);
        assert_eq!(called.receipts, 0, "{} left a receipt", called.method);
    }
    for called in open {
        assert_not_refused_for_access(Who::Phone, called);
    }
    rig.live.shutdown().await;
}

#[tokio::test]
async fn the_owner_is_refused_none_of_the_commands() {
    let dir = TestDir::new("command-access-owner");
    let rig = Rig::start(&dir).await;
    let called = call_all(&rig, Who::Owner).await;
    assert_eq!(called.len(), 28);
    for called in &called {
        assert_not_refused_for_access(Who::Owner, called);
    }
    let peer_only: Vec<_> = called
        .iter()
        .filter(|called| called.peer_only)
        .map(|called| called.method)
        .collect();
    assert_eq!(
        peer_only,
        [
            "LinkEnvironmentRequest",
            "DispatchBranchRequest",
            "RunRemoteCommandRequest",
            "HandoffMissionRequest",
            "PrepareTransferRequest",
            "DeliverPeerMessageRequest",
        ]
    );
    rig.live.shutdown().await;
}

/// The imports belong to the principal the phone shares, so only the level keeps it from their files.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_phone_import_command_reads_no_file() {
    let dir = TestDir::new("command-access-files");
    let source = TestDir::new("command-access-files-source");
    let folder = std::fs::canonicalize(source.path()).expect("canonical folder");
    let session = folder.join("session.jsonl");
    std::fs::write(&session, "{\"role\":\"user\",\"content\":\"note\"}\n").expect("session");
    let rig = Rig::start(&dir).await;

    let preview = |who| v1::PreviewImportRequest {
        meta: Rig::meta(who, 0),
        source_ref: Some(v1::Ref {
            kind: "session".into(),
            id: session.to_string_lossy().into_owned(),
            ..Default::default()
        }),
    };
    let stage = |who, manifest: &v1::Ref| v1::StageImportRequest {
        meta: Rig::meta(who, 1),
        manifest_ref: Some(manifest.clone()),
        ..Default::default()
    };
    let commit = |who, manifest: &v1::Ref| v1::CommitImportRequest {
        meta: Rig::meta(who, 2),
        manifest_ref: Some(manifest.clone()),
    };
    let accepted = |outcome: Outcome| {
        let receipt = outcome.expect("answered").expect("a receipt");
        assert_accepted(&receipt);
        receipt.result.expect("a result")
    };
    macro_rules! call {
        ($who:expr, $method:ident($command:expr)) => {
            observe(
                stringify!($method),
                rig.service.$method(rig.request($who, $command)),
            )
            .await
        };
    }

    let previewed = accepted(call!(Who::Owner, preview_import(preview(Who::Owner))));
    let staged = accepted(call!(Who::Owner, preview_import(preview(Who::Owner))));
    accepted(call!(Who::Owner, stage_import(stage(Who::Owner, &staged))));

    let watch = ReadWatch::on(&folder);
    let receipts = rig.receipts();
    let phone = Who::Phone;
    for (method, outcome) in [
        (
            "PreviewImportRequest",
            call!(phone, preview_import(preview(phone))),
        ),
        (
            "StageImportRequest",
            call!(phone, stage_import(stage(phone, &previewed))),
        ),
        (
            "CommitImportRequest",
            call!(phone, commit_import(commit(phone, &staged))),
        ),
    ] {
        assert_owner_only(&outcome, method);
    }
    assert_eq!(watch.reads(), 0, "refused before any read");
    assert_eq!(rig.receipts(), receipts, "no receipt");

    accepted(call!(Who::Owner, preview_import(preview(Who::Owner))));
    assert!(watch.reads() > 0, "the watch sees a preview");
    accepted(call!(
        Who::Owner,
        stage_import(stage(Who::Owner, &previewed))
    ));
    assert!(watch.reads() > 0, "the watch sees a stage");
    accepted(call!(
        Who::Owner,
        commit_import(commit(Who::Owner, &staged))
    ));
    assert!(watch.reads() > 0, "the watch sees a commit");
    rig.live.shutdown().await;
}
