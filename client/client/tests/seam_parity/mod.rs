//! Shadow ↔ loopback gRPC seam parity: each scenario runs the same `AkortStore` code on both `BackendMode`s and compares observations.

mod account_owner;
use crate::common;
#[cfg(unix)]
mod pasted_code;
mod providers;

use std::fmt::Debug;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use akort_client::shadow::atlas::*;
use akort_client::{
    AkortClient, AkortStore, BackendMode, ClientError, Collection, Command, ConnectionState,
    DelegationEfficiency, GrpcAuth, InterestPhase, InterestSpec, QueueEdit, ScenarioInput,
    ShadowControls, StoreSnapshot, connect, connect_with_auth, v1,
};
use akort_daemon::clock::{Clock, ManualClock};
use akort_daemon::{AkortDaemon, DaemonConfig, DaemonError};
use common::{issue_code, phase, scope, until, within};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Shadow,
    Grpc,
}

/// Test-only execution adapter simulating runtime acknowledgment for parity tests.
#[derive(Default)]
struct TestExecutionAdapter {
    delivered: std::sync::Mutex<std::collections::BTreeMap<String, akort_daemon::DispatchAck>>,
}

impl akort_daemon::AgentRunner for TestExecutionAdapter {
    fn dispatch(
        &self,
        intent: akort_daemon::mission::AgentDispatch,
    ) -> akort_daemon::Io<'_, Result<akort_daemon::DispatchAck, akort_daemon::mission::DispatchError>>
    {
        Box::pin(async move {
            let mut guard = self.delivered.lock().expect("lock");
            if let Some(existing) = guard.get(&intent.intent_key) {
                return Ok(existing.clone());
            }
            let ack = akort_daemon::DispatchAck::new(format!("test-exec:{}", intent.intent_key));
            guard.insert(intent.intent_key, ack.clone());
            Ok(ack)
        })
    }

    fn reconcile(
        &self,
        intent_key: &str,
    ) -> akort_daemon::Io<
        '_,
        Result<akort_daemon::ReconcileOutcome, akort_daemon::mission::DispatchError>,
    > {
        let key = intent_key.to_owned();
        Box::pin(async move {
            let guard = self.delivered.lock().expect("lock");
            Ok(match guard.get(&key) {
                Some(ack) => akort_daemon::ReconcileOutcome::Confirmed(ack.clone()),
                None => akort_daemon::ReconcileOutcome::NotExecuted,
            })
        })
    }
}

/// A live `akortd` on a loopback listener, seeded with the Atlas scene in its own state directory.
struct Live {
    daemon: Arc<AkortDaemon>,
    clock: Arc<ManualClock>,
    endpoint: String,
    stop: Option<oneshot::Sender<()>>,
    server: Option<JoinHandle<Result<(), DaemonError>>>,
    dir: PathBuf,
}

impl Live {
    /// `workspace` backs the Atlas project's workspace, which `AdoptAgent` needs to collect worktree evidence.
    async fn start_with(workspace: Option<&std::path::Path>) -> Self {
        let dir = std::env::temp_dir().join(format!("akort-seam-{}", uuid::Uuid::now_v7()));
        let clock = Arc::new(ManualClock::new(epoch_time()));
        // The loopback client authenticates as the same device its store stamps on every command.
        let mut config = DaemonConfig::new(&dir)
            .with_account_providers(akort_daemon::harness::providers::account_port())
            .with_clock(clock.clone())
            .with_atlas_seed()
            .with_trusted_local_device(Some(common::DEVICE.to_owned()))
            .with_agent_runner(Arc::new(TestExecutionAdapter::default()));
        if let Some(root) = workspace {
            let resolver = akort_daemon::harness::workspace::WorkspaceResolver::new([(
                ATLAS_WORKSPACE.to_owned(),
                root.to_path_buf(),
            )])
            .expect("workspace resolver");
            config = config.with_workspaces(Arc::new(resolver));
        }
        let daemon = AkortDaemon::open(config).expect("open seeded daemon");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let endpoint = format!("grpc://{}", listener.local_addr().expect("local addr"));
        let (stop, stopped) = oneshot::channel::<()>();
        let server = tokio::spawn(akort_daemon::serve_with_shutdown(
            listener,
            daemon.clone(),
            async {
                let _ = stopped.await;
            },
        ));
        Self {
            daemon,
            clock,
            endpoint,
            stop: Some(stop),
            server: Some(server),
            dir,
        }
    }

    /// Signals shutdown and awaits the drained server; committed state stays in the writer.
    async fn shutdown(&mut self) -> Result<(), DaemonError> {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        match self.server.take() {
            Some(server) => within(server).await.expect("server task"),
            None => Ok(()),
        }
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        self.daemon.shutdown();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Test-only fault and fixture injection; production code paths stay identical across backends.
enum Driver {
    Shadow(ShadowControls),
    Live(Live),
}

struct Backend {
    kind: Kind,
    client: Arc<dyn AkortClient>,
    store: AkortStore,
    driver: Driver,
}

fn live(snapshot: &StoreSnapshot, interest: &str) -> bool {
    snapshot
        .interest(interest)
        .is_some_and(|i| i.phase == InterestPhase::Live && i.applied_cursor.is_some())
}

fn queue_interest() -> InterestSpec {
    InterestSpec {
        interest_id: "queue-coordinator".into(),
        collection: Collection::Queue,
        target: v1::Target {
            thread_id: Some(THREAD_COORDINATOR.into()),
            ..Default::default()
        },
        filter: String::new(),
        page_size: 0,
    }
}

/// The only difference between the two harnesses is the `BackendMode` handed to `connect`.
async fn backend(kind: Kind) -> Backend {
    backend_with(kind, None).await
}

async fn backend_with(kind: Kind, workspace: Option<&std::path::Path>) -> Backend {
    let live_daemon = match kind {
        Kind::Shadow => None,
        Kind::Grpc => Some(Live::start_with(workspace).await),
    };
    let mode = match &live_daemon {
        None => BackendMode::Shadow,
        Some(live) => BackendMode::parse(&live.endpoint).expect("grpc flag"),
    };
    let auth = match &live_daemon {
        None => Some(GrpcAuth::owner(common::DEVICE, "")),
        Some(live) => Some(GrpcAuth::owner(
            common::DEVICE,
            live.daemon.owner_session_token(),
        )),
    };
    let connected = connect_with_auth(mode, auth).await.expect("connect");
    let driver = match live_daemon {
        None => Driver::Shadow(connected.shadow.clone().expect("shadow controls")),
        Some(live) => {
            assert!(
                connected.shadow.is_none(),
                "gRPC mode never carries Shadow controls"
            );
            Driver::Live(live)
        }
    };
    let store = AkortStore::new(connected.client.clone(), scope());
    store.open_environment_interest();
    store.open_interest(queue_interest());
    store.open_interest(InterestSpec {
        interest_id: "tree-live".into(),
        collection: Collection::Agents,
        target: v1::Target {
            mission_id: Some(MISSION_LIVE.into()),
            entity_id: Some(AGENT_COORDINATOR.into()),
            ..Default::default()
        },
        filter: String::new(),
        page_size: 200,
    });
    store.start();
    until(&store, |s| {
        live(s, "environment") && live(s, "queue-coordinator") && live(s, "tree-live")
    })
    .await;
    Backend {
        kind,
        client: connected.client,
        store,
        driver,
    }
}

impl Backend {
    async fn check_green(&self, pr_id: &str, check: &str) {
        match &self.driver {
            Driver::Shadow(controls) => controls
                .inject(ScenarioInput::CiCheck {
                    pr_id: pr_id.into(),
                    check_name: check.into(),
                    status: v1::CheckStatus::Success,
                })
                .await
                .expect("inject check"),
            Driver::Live(live) => live
                .daemon
                .observe_check(pr_id, check, HEAD_248, v1::CheckStatus::Success)
                .await
                .expect("observe check"),
        }
    }

    async fn recovery_pause(&self, leads: &[&str]) {
        let leads: Vec<String> = leads.iter().map(|l| (*l).to_owned()).collect();
        match &self.driver {
            Driver::Shadow(controls) => controls
                .inject(ScenarioInput::LinkUp {
                    recovery_paused: leads,
                })
                .await
                .expect("inject link-up"),
            Driver::Live(live) => {
                live.daemon
                    .recovery_pause("recovery-seam-parity", leads)
                    .await
                    .expect("recovery pause");
            }
        }
    }

    fn mission_checkpoint(&self, mission_id: &str) -> Option<v1::Ref> {
        match &self.driver {
            Driver::Shadow(controls) => controls.mission_checkpoint(mission_id),
            Driver::Live(live) => live
                .daemon
                .read(|s| akort_daemon::remote::mission_checkpoint(s, mission_id)),
        }
    }

    async fn confirm_transfer_to_studio(&self, handoff_id: &str) {
        match &self.driver {
            Driver::Shadow(controls) => {
                controls
                    .confirm_transfer(handoff_id)
                    .expect("confirm transfer");
            }
            Driver::Live(live) => {
                let studio_dir = live.dir.join("studio");
                let studio = AkortDaemon::open(
                    DaemonConfig::new(&studio_dir)
                        .with_clock(Arc::new(ManualClock::new(epoch_time())))
                        .with_environment(ENV_STUDIO, "Studio"),
                )
                .expect("open studio peer");
                let linked = studio
                    .submit(
                        &akort_daemon::Actor::owner(),
                        v1::LinkEnvironmentRequest {
                            meta: Some(v1::CommandMeta {
                                client_request_id: akort_proto::new_request_id(),
                                target: Some(v1::Target {
                                    environment_id: ENV_STUDIO.into(),
                                    ..Default::default()
                                }),
                                expected_revision: 0,
                                device_id: "desktop-local".into(),
                            }),
                            route_ref: Some(v1::Ref {
                                kind: "tailscale".into(),
                                id: "local.tailnet.ts.net".into(),
                                revision: 0,
                                environment_id: ENV_LOCAL.into(),
                            }),
                        },
                    )
                    .await
                    .expect("link origin on studio");
                assert_ne!(phase(&linked), v1::ReceiptPhase::Rejected);
                let peer = akort_daemon::remote::LoopbackPeer::new(studio.clone());
                live.daemon
                    .confirm_transfer(handoff_id, &peer)
                    .await
                    .expect("confirm transfer");
                studio.shutdown();
            }
        }
    }

    async fn turn_boundary(&self, agent_id: &str) {
        match &self.driver {
            Driver::Shadow(controls) => controls
                .inject(ScenarioInput::TurnBoundary {
                    agent_id: agent_id.into(),
                })
                .await
                .expect("inject turn boundary"),
            Driver::Live(live) => {
                let (turn_id, pin_generation) = live
                    .daemon
                    .active_turn(agent_id)
                    .expect("active turn for boundary");
                let turn_generation = live
                    .daemon
                    .active_turn_generation(agent_id)
                    .expect("turn generation");
                live.daemon
                    .turn_boundary(agent_id, &turn_id, turn_generation, pin_generation)
                    .await
                    .expect("daemon turn boundary");
            }
        }
    }

    async fn recover_quota(&self, account_key: &str) {
        match &self.driver {
            Driver::Shadow(controls) => controls
                .inject(ScenarioInput::QuotaReset {
                    account_key: account_key.into(),
                })
                .await
                .expect("reset quota"),
            Driver::Live(live) => {
                live.clock.advance(chrono::Duration::hours(4));
                live.daemon
                    .report_green(account_key)
                    .await
                    .expect("account green");
            }
        }
    }

    async fn heal_account(&self, account_key: &str) {
        match &self.driver {
            Driver::Shadow(controls) => controls
                .inject(ScenarioInput::ProviderRecovered {
                    account_key: account_key.into(),
                })
                .await
                .expect("recover provider"),
            Driver::Live(live) => {
                live.clock.advance(chrono::Duration::hours(1));
                live.daemon
                    .report_green(account_key)
                    .await
                    .expect("account green");
            }
        }
    }

    async fn recover_studio_quota(&self) {
        self.recover_quota(ACCOUNT_CODEX_STUDIO).await;
    }

    async fn macro_quota_exhausted(&self, agent_id: &str, account_key: &str) {
        match &self.driver {
            Driver::Shadow(controls) => controls
                .inject(ScenarioInput::MacroQuotaExhausted {
                    account_key: account_key.into(),
                })
                .await
                .expect("inject macro quota"),
            Driver::Live(live) => {
                let (_, pin_gen) = live.daemon.active_turn(agent_id).expect("active turn");
                let resets_at = prost_types::Timestamp {
                    seconds: (live.clock.now() + chrono::Duration::hours(1)).timestamp(),
                    nanos: 0,
                };
                live.daemon
                    .report_provider_error(
                        agent_id,
                        pin_gen,
                        v1::ProviderError {
                            class: Some(v1::ErrorClass::MacroQuotaExhausted as i32),
                            resets_at: Some(resets_at),
                            reason_code: "five_hour_cap".into(),
                            ..Default::default()
                        },
                    )
                    .await
                    .expect("daemon macro quota");
            }
        }
    }

    async fn micro_rate_limit(&self, agent_id: &str, account_key: &str, retry_after_ms: u64) {
        match &self.driver {
            Driver::Shadow(controls) => controls
                .inject(ScenarioInput::MicroRateLimit {
                    account_key: account_key.into(),
                    retry_after_ms,
                })
                .await
                .expect("inject micro rate limit"),
            Driver::Live(live) => {
                let (_, pin_gen) = live.daemon.active_turn(agent_id).expect("active turn");
                live.daemon
                    .report_provider_error(
                        agent_id,
                        pin_gen,
                        v1::ProviderError {
                            class: Some(v1::ErrorClass::MicroRateLimit as i32),
                            retry_after_ms: Some(retry_after_ms),
                            reason_code: "burst_429".into(),
                            ..Default::default()
                        },
                    )
                    .await
                    .expect("daemon micro rate limit");
            }
        }
    }

    async fn add_plan_node(&self, mission_id: &str, node: v1::PlanNode) {
        match &self.driver {
            Driver::Shadow(controls) => controls
                .inject(ScenarioInput::AddPlanNode {
                    mission_id: mission_id.into(),
                    node: Box::new(node),
                })
                .await
                .expect("shadow add plan node"),
            Driver::Live(live) => {
                live.daemon
                    .plan_add_node(mission_id, "atlas-app", node)
                    .await
                    .expect("daemon add plan node");
            }
        }
    }

    async fn set_host_unreachable(&self, environment_id: &str) {
        match &self.driver {
            Driver::Shadow(controls) => controls
                .inject(ScenarioInput::HostUnreachable {
                    environment_id: environment_id.into(),
                })
                .await
                .expect("shadow host unreachable"),
            Driver::Live(live) => {
                live.daemon
                    .report_host_unreachable(environment_id)
                    .await
                    .expect("daemon host unreachable");
            }
        }
    }

    async fn set_host_reachable(&self, environment_id: &str) {
        match &self.driver {
            Driver::Shadow(controls) => controls
                .inject(ScenarioInput::HostReachable {
                    environment_id: environment_id.into(),
                })
                .await
                .expect("shadow host reachable"),
            Driver::Live(live) => {
                live.daemon
                    .report_host_reachable(environment_id)
                    .await
                    .expect("daemon host reachable");
            }
        }
    }

    /// Binds `project_id` to `root`: `SetProjectRepo` on the daemon, the simulated binding in Shadow.
    async fn bind_project_root(&self, project_id: &str, root: &std::path::Path) {
        let root = root.to_str().expect("utf8 root").to_owned();
        match &self.driver {
            Driver::Shadow(controls) => controls
                .inject(ScenarioInput::SetProjectRoot {
                    project_id: project_id.into(),
                    root_path: root,
                })
                .await
                .expect("shadow project root"),
            Driver::Live(live) => {
                let bound = live
                    .daemon
                    .submit(
                        &akort_daemon::Actor::owner(),
                        v1::SetProjectRepoRequest {
                            meta: Some(v1::CommandMeta {
                                client_request_id: akort_proto::new_request_id(),
                                target: Some(common::target()),
                                expected_revision: 0,
                                device_id: "desktop-local".into(),
                            }),
                            project_id: project_id.into(),
                            repo_root: root,
                        },
                    )
                    .await
                    .expect("set project repo");
                assert_eq!(phase(&bound), v1::ReceiptPhase::Completed, "{bound:?}");
            }
        }
    }

    /// Writes a design file under `root`; Shadow, which has no disk, records its bundle digest instead.
    async fn put_design_file(&self, root: &std::path::Path, rel: &str, bytes: &[u8]) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("design dir");
        std::fs::write(&path, bytes).expect("design file");
        if let Driver::Shadow(controls) = &self.driver {
            controls
                .inject(ScenarioInput::SeedDesignFile {
                    path: path.to_str().expect("utf8 design path").into(),
                    content_digest: design_digest(rel, bytes),
                    valid_json: true,
                })
                .await
                .expect("shadow design file");
        }
    }

    /// Makes `repo` an import source as the admission scan would see it; `generation` stands for its fingerprint.
    async fn seed_import_repo(&self, repo: &std::path::Path, generation: u32) {
        match &self.driver {
            Driver::Shadow(controls) => controls
                .inject(ScenarioInput::SeedImportSource {
                    kind: "repo".into(),
                    path: repo.to_str().expect("utf8 repo").into(),
                    fingerprint: format!("fingerprint-{generation}"),
                    title: "seam".into(),
                    item_ids: Vec::new(),
                })
                .await
                .expect("shadow import source"),
            Driver::Live(_) if generation > 1 => {
                let git_dir = repo.join(".git");
                let moved = repo.join(format!(".git-replaced-{generation}"));
                std::fs::rename(&git_dir, &moved).expect("move repo .git");
                std::fs::create_dir(&git_dir).expect("replace repo .git");
            }
            Driver::Live(_) => {}
        }
    }

    /// Makes `path` a session import source: the JSONL file on the daemon, its parsed turns in Shadow.
    async fn seed_import_session(&self, path: &std::path::Path, lines: &[String]) {
        std::fs::write(path, lines.join("\n")).expect("session file");
        if let Driver::Shadow(controls) = &self.driver {
            controls
                .inject(ScenarioInput::SeedImportSource {
                    kind: "session".into(),
                    path: path.to_str().expect("utf8 session").into(),
                    fingerprint: "fingerprint-session".into(),
                    title: "session".into(),
                    item_ids: lines.to_vec(),
                })
                .await
                .expect("shadow session source");
        }
    }

    /// `$STATE_DIR` as Local account homes see it: the daemon's real state dir, a fixed root in Shadow.
    fn state_dir(&self) -> PathBuf {
        match &self.driver {
            Driver::Shadow(_) => PathBuf::from("/state"),
            Driver::Live(live) => std::fs::canonicalize(&live.dir).expect("state dir"),
        }
    }

    fn close(self) {
        self.store.close();
    }
}

const ATLAS_WORKSPACE: &str = "atlas-app+atlas-api";

/// A canonical, single-commit git work tree outside every daemon state dir; removed on drop.
struct TempRepo(PathBuf);

impl TempRepo {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("akort-seam-{tag}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("repo dir");
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.email=seam@akort.test",
                    "-c",
                    "user.name=seam",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .current_dir(&dir)
                .output()
                .expect("run git");
            assert!(out.status.success(), "git {args:?}: {out:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("README.md"), "seam\n").expect("readme");
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "init"]);
        Self(common::strip_windows_verbatim(
            &std::fs::canonicalize(&dir).expect("canonical repo"),
        ))
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

macro_rules! each_backend {
    ($scenario:expr) => {
        parity($scenario).await
    };
}

/// Runs `scenario` on both backends and requires identical observations.
async fn parity<O, F, Fut>(scenario: F) -> O
where
    O: PartialEq + Debug,
    F: Fn(Backend) -> Fut,
    Fut: Future<Output = O>,
{
    let scenario = &scenario;
    parity_by_kind(move |kind| async move { scenario(backend(kind).await).await }).await
}

/// Like [`parity`] for scenarios that build their own backend, e.g. around a fixture both sides must share.
async fn parity_by_kind<O, F, Fut>(scenario: F) -> O
where
    O: PartialEq + Debug,
    F: Fn(Kind) -> Fut,
    Fut: Future<Output = O>,
{
    let shadow = scenario(Kind::Shadow).await;
    let grpc = scenario(Kind::Grpc).await;
    if shadow != grpc {
        let (a, b) = (format!("{shadow:#?}"), format!("{grpc:#?}"));
        let diverged: Vec<String> = a
            .lines()
            .zip(b.lines())
            .filter(|(x, y)| x != y)
            .map(|(x, y)| format!("shadow: {x}\n  grpc: {y}"))
            .collect();
        panic!(
            "Shadow and live gRPC observations diverged:\n{}",
            diverged.join("\n")
        );
    }
    grpc
}

fn rid(r: &Option<v1::Ref>) -> String {
    r.as_ref().map(|r| r.id.clone()).unwrap_or_default()
}

fn window(page_size: u32, token: &str) -> Option<v1::Window> {
    common::window(page_size, token)
}

async fn subtree_pages(client: &Arc<dyn AkortClient>, page_size: u32) -> Vec<Vec<String>> {
    let mut pages = Vec::new();
    let mut token = String::new();
    loop {
        let page = client
            .list_subtree(v1::ListSubtreeRequest {
                window: window(page_size, &token),
                root_id: AGENT_COORDINATOR.into(),
                min_depth: 0,
                max_depth: 0,
            })
            .await
            .expect("subtree page");
        assert!(
            page.rows.len() <= page_size as usize,
            "no unbounded payload"
        );
        pages.push(page.rows.iter().map(|a| rid(&a.r#ref)).collect());
        assert!(pages.len() <= 126, "cursor never cycles: {:?}", &pages[..3]);
        let info = page.page.expect("page info");
        if !info.has_more {
            return pages;
        }
        token = info.next_page_token;
    }
}

async fn harness_pages(client: &Arc<dyn AkortClient>, page_size: u32) -> Vec<v1::Harness> {
    let mut rows = Vec::new();
    let mut token = String::new();
    loop {
        let page = client
            .list_harnesses(v1::ListHarnessesRequest {
                window: window(page_size, &token),
            })
            .await
            .expect("harness page");
        assert!(page.rows.len() <= page_size as usize);
        rows.extend(page.rows);
        assert!(rows.len() <= 17 * 2, "cursor never cycles");
        let info = page.page.expect("page info");
        if !info.has_more {
            return rows;
        }
        token = info.next_page_token;
    }
}

type MissionRow = (
    String,
    String,
    String,
    String,
    Option<(u64, u64, u64, u64, u64)>,
);

#[derive(Debug, PartialEq)]
struct Bootstrap {
    connection: ConnectionState,
    missions: Vec<MissionRow>,
    agent_count: usize,
    subtree_pages: Vec<Vec<String>>,
    leads: Vec<String>,
    harnesses: Vec<(String, String, Option<i32>)>,
    connected: Vec<String>,
    pools: Vec<(String, String, String, u64)>,
    codex_atlas_accounts: Vec<(String, String, Option<i32>)>,
    pins: (usize, usize, usize),
    open_requests: Vec<(String, bool)>,
    queue: Vec<String>,
    untriaged_map_view: Vec<String>,
    prs: Vec<String>,
    plan_nodes: Vec<String>,
    waves: Vec<(String, u64, u64)>,
    environments: Vec<(String, String)>,
    coordinator_spawns: Vec<(String, String, String)>,
    banner: bool,
}

async fn bootstrap(b: Backend) -> Bootstrap {
    let s = b.store.snapshot();
    let mut missions: Vec<_> = s
        .missions
        .values()
        .map(|m| {
            (
                rid(&m.r#ref),
                m.project_id.clone(),
                m.root_id.clone(),
                m.title.clone(),
                m.counts
                    .map(|c| (c.running, c.waiting, c.needs_you, c.queued, c.done)),
            )
        })
        .collect();
    missions.sort();

    let pages = subtree_pages(&b.client, 7).await;
    let flat: Vec<&String> = pages.iter().flatten().collect();
    let unique: std::collections::BTreeSet<&&String> = flat.iter().collect();
    assert_eq!(flat.len() as u64, LIVE_COURIER_AGENT_COUNT);
    assert_eq!(unique.len(), flat.len(), "cursor pages never repeat a row");
    assert_eq!(flat[0], AGENT_COORDINATOR);
    let leads = b
        .client
        .list_subtree(v1::ListSubtreeRequest {
            window: window(50, ""),
            root_id: AGENT_COORDINATOR.into(),
            min_depth: 1,
            max_depth: 1,
        })
        .await
        .expect("leads")
        .rows
        .iter()
        .map(|a| rid(&a.r#ref))
        .collect();

    let harness_rows = harness_pages(&b.client, 5).await;
    assert_eq!(harness_rows.len(), 17, "17 string-keyed harnesses");
    let connected: Vec<String> = harness_rows
        .iter()
        .filter(|h| h.connection == Some(v1::HarnessConnection::Connected as i32))
        .map(|h| h.harness_key.clone())
        .collect();
    assert_eq!(connected.len(), 7);
    for key in [
        HARNESS_CLAUDE,
        HARNESS_CODEX,
        HARNESS_ANTIGRAVITY,
        HARNESS_OPENCODE,
        "lab-runner",
        "docs-bot",
        HARNESS_LOCAL_V1,
    ] {
        assert!(connected.iter().any(|c| c == key), "{key} connected");
    }
    let harnesses = harness_rows
        .iter()
        .map(|h| (h.harness_key.clone(), h.adapter_key.clone(), h.connection))
        .collect();

    let pools = b
        .client
        .list_pools(v1::ListPoolsRequest {
            window: window(20, ""),
            ..Default::default()
        })
        .await
        .expect("pools")
        .rows
        .into_iter()
        .map(|p| (p.pool_key, p.harness_key, p.label, p.account_count))
        .collect();
    let mut codex_atlas_accounts: Vec<_> = b
        .client
        .list_accounts(v1::ListAccountsRequest {
            window: window(20, ""),
            harness_key: None,
            pool_key: Some(POOL_CODEX_ATLAS.into()),
        })
        .await
        .expect("codex atlas accounts")
        .rows
        .into_iter()
        .map(|a| (rid(&a.r#ref), a.label, a.status))
        .collect();
    codex_atlas_accounts.sort();
    let labels: Vec<&str> = codex_atlas_accounts.iter().map(|a| a.1.as_str()).collect();
    assert_eq!(labels, ["North", "Studio", "Team"]);

    let mut transcript_rows = Vec::new();
    let mut transcript_token = String::new();
    loop {
        let page = b
            .client
            .list_transcript(v1::ListTranscriptRequest {
                window: Some(v1::Window {
                    target: Some(v1::Target {
                        environment_id: ENV_LOCAL.into(),
                        thread_id: Some(THREAD_COORDINATOR.into()),
                        ..Default::default()
                    }),
                    page: Some(v1::PageRequest {
                        page_size: 50,
                        page_token: transcript_token.clone(),
                    }),
                    ..Default::default()
                }),
                bounds: None,
            })
            .await
            .expect("coordinator transcript");
        transcript_rows.extend(page.rows);
        let info = page.page.expect("transcript page info");
        if !info.has_more {
            break;
        }
        transcript_token = info.next_page_token;
    }
    let coordinator_spawns: Vec<(String, String, String)> = transcript_rows
        .iter()
        .filter_map(|item| match item.body.as_ref() {
            Some(v1::transcript_item::Body::Spawn(spawn)) => Some((
                spawn.child_agent_id.clone(),
                spawn.role_key.clone(),
                spawn.title.clone(),
            )),
            _ => None,
        })
        .collect();

    let snapshot = b.store.snapshot();
    assert_eq!(snapshot.agents.len() as u64, LIVE_COURIER_AGENT_COUNT);
    assert!(snapshot.agents.contains_key(AGENT_COORDINATOR));
    let out = Bootstrap {
        connection: snapshot.connection,
        missions,
        agent_count: snapshot.agents.len(),
        subtree_pages: pages,
        leads,
        harnesses,
        connected,
        pools,
        codex_atlas_accounts,
        pins: (
            snapshot.pins_on(ACCOUNT_NORTH),
            snapshot.pins_on(ACCOUNT_CODEX_TEAM),
            snapshot.pins_on(ACCOUNT_CLAUDE_TEAM),
        ),
        open_requests: snapshot
            .open_requests()
            .iter()
            .map(|r| (rid(&r.r#ref), r.blocking))
            .collect(),
        queue: snapshot
            .queue_view(THREAD_COORDINATOR)
            .into_iter()
            .map(|q| q.item_id)
            .collect(),
        untriaged_map_view: snapshot
            .untriaged(NODE_MAP_VIEW)
            .iter()
            .map(|f| rid(&f.r#ref))
            .collect(),
        prs: snapshot.prs.keys().cloned().collect(),
        plan_nodes: snapshot.plan_nodes.keys().cloned().collect(),
        waves: snapshot
            .waves
            .iter()
            .map(|(id, w)| (id.clone(), w.finished_count, w.required_count))
            .collect(),
        environments: snapshot
            .environments
            .iter()
            .map(|(id, e)| (id.clone(), e.name.clone()))
            .collect(),
        coordinator_spawns,
        banner: snapshot.recovery_banner().is_some(),
    };
    b.close();
    out
}

#[tokio::test]
async fn bootstrap_tree_harnesses_and_pools_match() {
    let seen = parity(bootstrap).await;
    assert_eq!(seen.connection, ConnectionState::Live);
    assert_eq!(seen.missions.len(), 4);
    assert_eq!(seen.leads.len(), 7);
    assert_eq!(seen.pins, (8, 6, 2));
    assert_eq!(seen.untriaged_map_view.len(), 2);
    assert_eq!(seen.queue, ["queue-001", "queue-002"]);
    let spawn_ids: Vec<&str> = seen
        .coordinator_spawns
        .iter()
        .map(|(id, _, _)| id.as_str())
        .collect();
    assert_eq!(
        spawn_ids,
        [
            AGENT_EVENTS,
            AGENT_MAP_VIEW,
            AGENT_ROUTE_REPLAY,
            "agent-geo-fence",
            "agent-tile-cache",
            "agent-ping-schema",
        ]
    );
    assert!(!seen.banner);
}

fn frame_kind(frame: &v1::ServerFrame) -> String {
    use v1::server_frame::Frame;
    match frame.frame.as_ref() {
        Some(Frame::Ready(_)) => "ready".into(),
        Some(Frame::CaughtUp(_)) => "caught_up".into(),
        Some(Frame::Gap(_)) => "gap".into(),
        Some(Frame::Delta(delta)) => {
            use v1::event::Change;
            match delta.event.as_ref().and_then(|e| e.change.as_ref()) {
                Some(Change::QueueItem(item)) => format!("delta:queue_item:{}", item.thread_id),
                Some(Change::Receipt(_)) => "delta:receipt".into(),
                other => format!("delta:{}", other.map_or("none", |_| "other")),
            }
        }
        None => "empty".into(),
    }
}

/// Reads frames until `until` matches; returns the observed kinds and the last frame.
async fn read_until(
    inbound: &mut akort_client::Inbound,
    until: impl Fn(&v1::ServerFrame) -> bool,
) -> (Vec<String>, v1::ServerFrame) {
    let mut kinds = Vec::new();
    loop {
        let frame = within(inbound.next())
            .await
            .expect("stream open")
            .expect("frame");
        kinds.push(frame_kind(&frame));
        if until(&frame) {
            return (kinds, frame);
        }
    }
}

#[derive(Debug, PartialEq)]
struct QueueReplay {
    sync: Vec<String>,
    acked: bool,
    first_phase: v1::ReceiptPhase,
    confirmed: usize,
    replay_phases: (v1::ReceiptPhase, v1::ReceiptPhase),
    replay_identical: bool,
    after_replay: usize,
    lookup_found: bool,
}

async fn queue_and_replay(b: Backend) -> QueueReplay {
    use v1::client_frame::Frame as Out;
    use v1::server_frame::Frame as In;
    let (outbound, rx) = mpsc::channel::<v1::ClientFrame>(8);
    outbound
        .send(v1::ClientFrame {
            frame: Some(Out::Subscribe(v1::SubscribeRequest {
                interest_id: "raw-queue".into(),
                generation: 1,
                target: Some(v1::Target {
                    environment_id: ENV_LOCAL.into(),
                    thread_id: Some(THREAD_COORDINATOR.into()),
                    ..Default::default()
                }),
                collection: Collection::Queue.wire().into(),
                filter: String::new(),
                after_cursor: None,
                stream_epoch: None,
                read_proof: None,
                gateway_read_proof: None,
            })),
        })
        .await
        .expect("subscribe");
    let mut inbound = within(b.client.sync_events(ReceiverStream::new(rx)))
        .await
        .expect("sync events");
    let (mut sync, _) =
        read_until(&mut inbound, |f| matches!(f.frame, Some(In::CaughtUp(_)))).await;

    let receipt = b
        .store
        .queue_message(THREAD_COORDINATOR, "Re-run the replay suite")
        .await
        .expect("queue");
    let first_phase = phase(&receipt);
    let (kinds, delta) = read_until(&mut inbound, |f| {
        matches!(&f.frame, Some(In::Delta(d)) if matches!(
            d.event.as_ref().and_then(|e| e.change.as_ref()),
            Some(v1::event::Change::QueueItem(_))
        ))
    })
    .await;
    sync.push(kinds.last().cloned().unwrap_or_default());
    let Some(In::Delta(delta)) = delta.frame else {
        unreachable!("read_until stops on a queue delta")
    };
    let acked = outbound
        .send(v1::ClientFrame {
            frame: Some(Out::Ack(v1::AckFrame {
                cursor: delta.cursor,
                interest_id: delta.interest_id,
                generation: delta.generation,
            })),
        })
        .await
        .is_ok();
    let s = until(&b.store, |s| {
        s.queue_view(THREAD_COORDINATOR)
            .iter()
            .filter(|q| !q.tentative)
            .count()
            == 3
            && s.pending.is_empty()
    })
    .await;
    let confirmed = s.queue_view(THREAD_COORDINATOR).len();

    let message_ref = b
        .store
        .stage(
            v1::StagePurpose::MessageBody,
            b"Summarize the reconnect fix".to_vec(),
        )
        .await
        .expect("stage body");
    let request = common::queued_send(
        Some(v1::CommandMeta {
            client_request_id: akort_proto::new_request_id(),
            target: Some(v1::Target {
                environment_id: ENV_LOCAL.into(),
                thread_id: Some(THREAD_COORDINATOR.into()),
                entity_id: Some(AGENT_COORDINATOR.into()),
                ..Default::default()
            }),
            expected_revision: 0,
            device_id: common::DEVICE.into(),
        }),
        message_ref,
    );
    let once = b.client.send(request.clone()).await.expect("queue once");
    let twice = b.client.send(request.clone()).await.expect("queue replay");
    let lookup = b
        .store
        .receipt(v1::ReceiptQuery {
            environment_id: ENV_LOCAL.into(),
            device_id: common::DEVICE.into(),
            client_request_id: once.client_request_id.clone(),
        })
        .await
        .expect("receipt lookup");
    let s = until(&b.store, |s| {
        s.queue_view(THREAD_COORDINATOR)
            .iter()
            .filter(|q| !q.tentative)
            .count()
            >= 4
    })
    .await;
    let listed = b
        .client
        .list_queue(v1::ListQueueRequest {
            window: Some(v1::Window {
                target: Some(v1::Target {
                    environment_id: ENV_LOCAL.into(),
                    thread_id: Some(THREAD_COORDINATOR.into()),
                    ..Default::default()
                }),
                page: Some(v1::PageRequest {
                    page_size: 50,
                    page_token: String::new(),
                }),
                ..Default::default()
            }),
        })
        .await
        .expect("list queue")
        .rows
        .len();
    assert_eq!(
        listed,
        s.queue_view(THREAD_COORDINATOR).len(),
        "store and server agree after the replay"
    );
    drop(outbound);
    let out = QueueReplay {
        sync,
        acked,
        first_phase,
        confirmed,
        replay_phases: (phase(&once), phase(&twice)),
        replay_identical: once == twice,
        after_replay: listed,
        lookup_found: lookup.lookup == Some(v1::receipt_lookup::Lookup::Receipt(once.clone())),
    };
    b.close();
    out
}

#[tokio::test]
async fn queue_message_commits_and_replays_one_receipt() {
    let seen = parity(queue_and_replay).await;
    assert_eq!(
        seen.sync,
        ["ready", "caught_up", "delta:queue_item:thread-coordinator"]
    );
    assert!(seen.acked);
    assert_eq!(seen.first_phase, v1::ReceiptPhase::Completed);
    assert_eq!(seen.confirmed, 3);
    assert!(
        seen.replay_identical,
        "a replayed client_request_id returns the same receipt"
    );
    assert_eq!(
        seen.after_replay, 4,
        "the replay never duplicates the queue entry"
    );
    assert!(seen.lookup_found);
}

#[derive(Debug, PartialEq)]
struct QueueFences {
    owner_epochs: Vec<(String, u64)>,
    other_epoch: (v1::ReceiptPhase, Option<v1::IssueCode>),
    other_epoch_reports_current: bool,
    other_revision: (v1::ReceiptPhase, Option<v1::IssueCode>),
    other_revision_reports_current: bool,
    queued_after_refusals: usize,
    current_epoch: (v1::ReceiptPhase, Option<v1::IssueCode>),
    queued_after_accept: usize,
}

async fn queued_send_fences(b: Backend) -> QueueFences {
    let missions = b
        .client
        .list_missions(v1::ListMissionsRequest {
            window: window(50, ""),
        })
        .await
        .expect("list missions")
        .rows;
    let owner_epochs: Vec<_> = missions
        .iter()
        .map(|mission| (rid(&mission.r#ref), mission.owner_epoch))
        .collect();
    if let Driver::Live(live) = &b.driver {
        for (id, epoch) in &owner_epochs {
            let current = live
                .daemon
                .read(|s| s.internal.missions.get(id).map(|meta| meta.owner_epoch));
            assert_eq!(Some(*epoch), current, "{id}");
        }
    }
    let epoch = owner_epochs
        .iter()
        .find(|(id, _)| id == MISSION_LIVE)
        .expect("live mission")
        .1;
    let agent = common::agent(&b.client, AGENT_COORDINATOR).await;
    let revision = agent.r#ref.expect("agent ref").revision;
    let message = b
        .store
        .stage(v1::StagePurpose::MessageBody, b"Fenced note".to_vec())
        .await
        .expect("stage body");
    let send = |owner_epoch: u64, expected_revision: u64| {
        let target = v1::Target {
            mission_id: Some(MISSION_LIVE.into()),
            thread_id: Some(THREAD_COORDINATOR.into()),
            entity_id: Some(AGENT_COORDINATOR.into()),
            owner_epoch,
            ..common::target()
        };
        let meta = common::meta(target, expected_revision);
        let sending = b.client.send(common::queued_send(meta, message.clone()));
        async move { sending.await.expect("queued send") }
    };
    let queued = || async {
        b.client
            .list_queue(v1::ListQueueRequest {
                window: window(50, ""),
            })
            .await
            .expect("list queue")
            .rows
            .len()
    };
    let reported = |receipt: &v1::Receipt| receipt.issue.as_ref().and_then(|i| i.current_revision);
    let outcome = |receipt: &v1::Receipt| (phase(receipt), issue_code(receipt));

    let other_epoch = send(epoch + 1, 0).await;
    let other_revision = send(epoch, revision + 1).await;
    let queued_after_refusals = queued().await;
    let current_epoch = send(epoch, 0).await;
    let out = QueueFences {
        other_epoch: outcome(&other_epoch),
        other_epoch_reports_current: reported(&other_epoch) == Some(epoch),
        other_revision: outcome(&other_revision),
        other_revision_reports_current: reported(&other_revision) == Some(revision),
        queued_after_refusals,
        current_epoch: outcome(&current_epoch),
        queued_after_accept: queued().await,
        owner_epochs,
    };
    b.close();
    out
}

#[tokio::test]
async fn queued_sends_are_fenced_by_owner_epoch_and_revision() {
    let seen = parity(queued_send_fences).await;
    assert_eq!(seen.owner_epochs.len(), 4);
    assert!(seen.owner_epochs.iter().all(|(_, epoch)| *epoch >= 1));
    let conflict = (
        v1::ReceiptPhase::Rejected,
        Some(v1::IssueCode::RevisionConflict),
    );
    assert_eq!(seen.other_epoch, conflict);
    assert!(seen.other_epoch_reports_current);
    assert_eq!(seen.other_revision, conflict);
    assert!(seen.other_revision_reports_current);
    assert_eq!(
        seen.queued_after_refusals, 2,
        "a refused send queues nothing"
    );
    assert_eq!(seen.current_epoch, (v1::ReceiptPhase::Completed, None));
    assert_eq!(seen.queued_after_accept, 3);
}

async fn gate_reasons(b: &Backend) -> (bool, Vec<String>) {
    let gate = b.store.lane_gate(NODE_MAP_VIEW).await.expect("lane gate");
    let mut reasons: Vec<String> = b
        .client
        .list_blockers(v1::ListBlockersRequest {
            window: window(50, ""),
            blockers: gate.blockers_ref.clone(),
        })
        .await
        .expect("blockers")
        .rows
        .into_iter()
        .map(|blocker| blocker.reason_code)
        .collect();
    reasons.sort();
    assert_eq!(gate.blocker_count, reasons.len() as u64);
    (gate.eligible, reasons)
}

async fn defer(b: &Backend, finding_id: &str) -> v1::Receipt {
    let s = b.store.snapshot();
    let finding = &s.findings[finding_id];
    b.store
        .submit(Command::TriageFinding(v1::TriageFindingRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: String::new(),
                target: Some(v1::Target {
                    environment_id: ENV_LOCAL.into(),
                    node_id: Some(finding.lane_id.clone()),
                    entity_id: Some(finding_id.into()),
                    ..Default::default()
                }),
                expected_revision: finding.r#ref.as_ref().map_or(0, |r| r.revision),
                device_id: common::DEVICE.into(),
            }),
            disposition: Some(v1::TriageDisposition::Deferred as i32),
            reason: Some("ships with the reconnect rewrite".into()),
            revisit_when: Some("reconnect rewrite lands".into()),
            assignee: None,
            prerequisite: None,
        }))
        .await
        .expect("triage")
}

type Step = (
    usize,
    (bool, Vec<String>),
    v1::ReceiptPhase,
    Option<v1::IssueCode>,
);

#[derive(Debug, PartialEq)]
struct TriageGate {
    steps: Vec<Step>,
    triage: Vec<v1::ReceiptPhase>,
    green: (bool, Vec<String>),
    landed: bool,
}

async fn triage_gate(b: Backend) -> TriageGate {
    let mut steps = Vec::new();
    let mut triage = Vec::new();
    let step = async |b: &Backend| -> Step {
        let untriaged = b.store.snapshot().untriaged(NODE_MAP_VIEW).len();
        let gate = gate_reasons(b).await;
        let land = b
            .store
            .land_lane(NODE_MAP_VIEW, HEAD_248)
            .await
            .expect("land");
        (untriaged, gate, phase(&land), issue_code(&land))
    };
    steps.push(step(&b).await);
    for (index, finding) in [FOLLOW_UP_RECONNECT_TIMER, FOLLOW_UP_REPLAY_TEST]
        .into_iter()
        .enumerate()
    {
        triage.push(phase(&defer(&b, finding).await));
        until(&b.store, move |s| {
            s.untriaged(NODE_MAP_VIEW).len() == 1 - index
        })
        .await;
        steps.push(step(&b).await);
    }
    b.check_green(PR_248, CHECK_REPLAY_KEEPS_MARKER).await;
    let green = gate_reasons(&b).await;
    let landed = b
        .store
        .land_lane(NODE_MAP_VIEW, HEAD_248)
        .await
        .expect("land green");
    let out = TriageGate {
        steps,
        triage,
        green,
        landed: phase(&landed) != v1::ReceiptPhase::Rejected,
    };
    b.close();
    out
}

#[tokio::test]
async fn review_follow_ups_gate_land_lane_until_triaged_and_green() {
    let seen = parity(triage_gate).await;
    let untriaged: Vec<usize> = seen.steps.iter().map(|s| s.0).collect();
    assert_eq!(untriaged, [2, 1, 0]);
    let triage_blockers: Vec<usize> = seen
        .steps
        .iter()
        .map(|s| s.1.1.iter().filter(|r| *r == "untriaged_follow_up").count())
        .collect();
    assert_eq!(triage_blockers, [2, 1, 0]);
    for (_, (eligible, reasons), land, issue) in &seen.steps {
        assert!(!eligible);
        assert!(
            reasons.iter().any(|r| r == "check_failed"),
            "failing check still gates"
        );
        assert_eq!(
            (*land, *issue),
            (v1::ReceiptPhase::Rejected, Some(v1::IssueCode::GateBlocked))
        );
    }
    assert_eq!(seen.triage, [v1::ReceiptPhase::Completed; 2]);
    assert_eq!(seen.green, (true, vec![]));
    assert!(seen.landed);
}

type AccountView = (Option<i32>, Option<i32>);

#[derive(Debug, PartialEq)]
struct Drain {
    draining: (v1::ReceiptPhase, AccountView, usize, Vec<(String, u64)>),
    reactivated: (v1::ReceiptPhase, AccountView, usize),
}

fn north_pins(s: &StoreSnapshot) -> Vec<(String, u64)> {
    s.pins
        .values()
        .filter(|p| p.account_key == ACCOUNT_NORTH)
        .map(|p| (p.agent_id.clone(), p.generation))
        .collect()
}

async fn drain_and_reactivate(b: Backend) -> Drain {
    use v1::AccountLifecycleStatus::{AccountStatusActive, AccountStatusDraining};
    let pins_before = north_pins(&b.store.snapshot());
    let view = |s: &StoreSnapshot| {
        let account = &s.accounts[ACCOUNT_NORTH];
        (account.status, account.pending_status)
    };
    let drained = b
        .store
        .set_account_status(
            HARNESS_CODEX,
            ACCOUNT_NORTH,
            AccountStatusDraining,
            v1::AccountDrainPolicy::AccountDrainKeepPins,
        )
        .await
        .expect("drain");
    let s = until(&b.store, |s| {
        s.accounts[ACCOUNT_NORTH].status == Some(AccountStatusDraining as i32)
            && s.pending.is_empty()
    })
    .await;
    let pins = north_pins(&s);
    assert_eq!(
        pins, pins_before,
        "keep-pins drain preserves prompt-cache affinity"
    );
    let draining = (phase(&drained), view(&s), s.pins_on(ACCOUNT_NORTH), pins);

    let active = b
        .store
        .set_account_status(
            HARNESS_CODEX,
            ACCOUNT_NORTH,
            AccountStatusActive,
            v1::AccountDrainPolicy::AccountDrainKeepPins,
        )
        .await
        .expect("reactivate");
    let s = until(&b.store, |s| {
        s.accounts[ACCOUNT_NORTH].status == Some(AccountStatusActive as i32) && s.pending.is_empty()
    })
    .await;
    let out = Drain {
        draining,
        reactivated: (phase(&active), view(&s), s.pins_on(ACCOUNT_NORTH)),
    };
    b.close();
    out
}

#[tokio::test]
async fn keep_pins_drain_preserves_pins_and_reactivation_restores_eligibility() {
    use v1::AccountLifecycleStatus::{AccountStatusActive, AccountStatusDraining};
    let seen = parity(drain_and_reactivate).await;
    assert_eq!(seen.draining.0, v1::ReceiptPhase::Completed);
    assert_eq!(seen.draining.1, (Some(AccountStatusDraining as i32), None));
    assert_eq!(seen.draining.2, 8);
    assert_eq!(seen.reactivated.0, v1::ReceiptPhase::Completed);
    assert_eq!(seen.reactivated.1, (Some(AccountStatusActive as i32), None));
    assert_eq!(seen.reactivated.2, 8);
}

#[derive(Debug, PartialEq)]
struct Recovery {
    opened: (u64, u64),
    delayed_remaining: u64,
    final_remaining: u64,
    cleared: bool,
    reopened_after_delayed_page: bool,
    reopened_after_refresh: bool,
    monotonic: bool,
    client_outcome: Option<i32>,
}

async fn recovery_banner(b: Backend) -> Recovery {
    b.recovery_pause(&[AGENT_CLIENT, AGENT_QUALITY]).await;
    let s = until(&b.store, |s| s.recovery_banner().is_some()).await;
    let banner = s.recovery_banner().expect("banner");
    let id = banner.recovery_id.clone();
    let opened_revision = s.recovery_batches[&id].revision;

    let delayed = b
        .client
        .resume_all(v1::ResumeAllRequest {
            recovery_id: id.clone(),
            lead_ids: vec![AGENT_CLIENT.into()],
            idempotency_key: akort_proto::new_request_id(),
        })
        .await
        .expect("delayed attempt");
    let last = b
        .store
        .resume_all(&id, vec![AGENT_QUALITY.into()])
        .await
        .expect("resume");
    let batch_id = id.clone();
    let s = until(&b.store, move |s| {
        s.recovery_batches
            .get(&batch_id)
            .is_some_and(|batch| batch.unresolved_count == 0)
    })
    .await;
    let cleared_revision = s.recovery_batches[&id].revision;
    let cleared = s.recovery_banner().is_none();

    b.store.merge_resume_outcomes(&delayed);
    let after_delayed = b.store.snapshot();
    b.store.refresh_recovery().await.expect("refresh");
    let after_refresh = b.store.snapshot();
    let out = Recovery {
        opened: (banner.unresolved_count, banner.total_leads),
        delayed_remaining: delayed.remaining_unresolved,
        final_remaining: last.remaining_unresolved,
        cleared,
        reopened_after_delayed_page: after_delayed.recovery_banner().is_some(),
        reopened_after_refresh: after_refresh.recovery_banner().is_some(),
        monotonic: opened_revision < cleared_revision
            && after_refresh.recovery_batches[&id].revision >= cleared_revision,
        client_outcome: after_delayed
            .recovery_outcomes
            .get(&(id.clone(), AGENT_CLIENT.to_owned()))
            .and_then(|o| o.status),
    };
    b.close();
    out
}

#[tokio::test]
async fn cleared_recovery_banner_never_reopens_from_a_delayed_attempt_page() {
    let seen = parity(recovery_banner).await;
    assert_eq!(seen.opened, (2, 2));
    assert_eq!(
        seen.delayed_remaining, 1,
        "the delayed page still reports one unresolved lead"
    );
    assert_eq!(seen.final_remaining, 0);
    assert!(seen.cleared);
    assert!(!seen.reopened_after_delayed_page);
    assert!(!seen.reopened_after_refresh);
    assert!(seen.monotonic, "RecoveryBatch.revision only moves forward");
    assert_eq!(
        seen.client_outcome,
        Some(v1::RecoveryOutcomeStatus::RecoveryOutcomeResumed as i32)
    );
}

#[tokio::test]
async fn unreachable_grpc_is_a_transport_error_never_a_shadow_fallback() {
    let port = {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        listener.local_addr().expect("addr").port()
    };
    let mode = BackendMode::parse(&format!("grpc://127.0.0.1:{port}")).expect("flag");
    assert!(matches!(mode, BackendMode::Grpc { .. }));
    let connected = connect(mode).await.expect("lazy connect");
    assert!(
        connected.shadow.is_none(),
        "no Shadow controls in gRPC mode"
    );
    let error = connected
        .client
        .list_missions(v1::ListMissionsRequest {
            window: window(10, ""),
        })
        .await
        .expect_err("down daemon must fail");
    assert!(error.is_transport(), "{error:?}");

    let store = AkortStore::new(connected.client.clone(), scope());
    store.open_environment_interest();
    store.start();
    let receipt = store.queue_message(THREAD_COORDINATOR, "never lands").await;
    assert!(
        matches!(receipt, Err(ref e) if e.is_transport()),
        "{receipt:?}"
    );
    let s = store.snapshot();
    assert_ne!(s.connection, ConnectionState::Live);
    assert!(
        s.missions.is_empty() && s.agents.is_empty(),
        "no Atlas data appears"
    );
    store.close();
}

#[tokio::test]
async fn shutdown_drains_cleanly_and_later_calls_fail_without_fallback() {
    let b = backend(Kind::Grpc).await;
    assert_eq!(b.kind, Kind::Grpc);
    let missions = b.store.snapshot().missions.len();
    assert_eq!(missions, 4);
    let Backend {
        client,
        store,
        driver,
        ..
    } = b;
    store.close();
    let Driver::Live(mut live) = driver else {
        unreachable!("gRPC backend carries a live daemon")
    };
    live.shutdown().await.expect("clean shutdown");
    let error: ClientError = client
        .list_missions(v1::ListMissionsRequest {
            window: window(10, ""),
        })
        .await
        .expect_err("stopped daemon must fail");
    assert!(error.is_transport(), "{error:?}");
}

#[derive(Debug, PartialEq)]
struct StagedCommands {
    policy_phase: v1::ReceiptPhase,
    chain_entry_count: u64,
    entry_routes: Vec<Option<v1::RouteTarget>>,
    send_accepted: bool,
    transcript_texts: Vec<String>,
}

async fn staged_fallback_and_send(b: Backend) -> StagedCommands {
    use v1::RouteExecutionMode::{LocalExecution, RemoteInferenceLocalExecution};
    let policy_id = "policy-seam-staged";
    let primary = v1::RouteTarget {
        environment_id: ENV_LOCAL.into(),
        harness_key: HARNESS_CLAUDE.into(),
        model_key: MODEL_CLAUDE_OPUS.into(),
        pool_key: POOL_CLAUDE.into(),
        effort_key: None,
        execution_mode: Some(LocalExecution as i32),
    };
    let entries = vec![
        v1::FallbackEntry {
            r#ref: None,
            ordinal: 1,
            route: Some(v1::RouteTarget {
                environment_id: ENV_LOCAL.into(),
                harness_key: HARNESS_CODEX.into(),
                model_key: MODEL_GPT5.into(),
                pool_key: POOL_CODEX_ATLAS.into(),
                effort_key: None,
                execution_mode: Some(LocalExecution as i32),
            }),
            trigger_override: None,
        },
        v1::FallbackEntry {
            r#ref: None,
            ordinal: 2,
            route: Some(v1::RouteTarget {
                environment_id: ENV_STUDIO.into(),
                harness_key: HARNESS_LOCAL_V1.into(),
                model_key: MODEL_QWEN.into(),
                pool_key: POOL_STUDIO_GPU.into(),
                effort_key: None,
                execution_mode: Some(RemoteInferenceLocalExecution as i32),
            }),
            trigger_override: None,
        },
    ];
    let policy = v1::FallbackPolicy {
        r#ref: Some(v1::Ref {
            kind: "policies".into(),
            id: policy_id.into(),
            revision: 0,
            environment_id: ENV_LOCAL.into(),
        }),
        scope: Some(v1::fallback_policy::Scope::RoleKey(ROLE_PROBE.into())),
        primary: Some(primary),
        chain: None,
        trigger: Some(v1::FallbackTrigger {
            on_macro_quota: true,
            on_provider_outage_after_secs: Some(300),
            on_model_error: true,
            on_offline_use_local: true,
        }),
        failback: Some(v1::FailbackPolicy::FailbackNextTurn as i32),
    };
    let policy_receipt = b
        .store
        .set_fallback_policy(policy, entries)
        .await
        .expect("set fallback policy with staged entries");
    let policies = b
        .client
        .list_policies(v1::ListPoliciesRequest {
            window: window(50, ""),
        })
        .await
        .expect("list policies");
    let stored = policies
        .rows
        .iter()
        .find(|p| rid(&p.r#ref) == policy_id)
        .expect("stored policy");
    let chain = stored.chain.as_ref().expect("fallback chain");
    let chain_id = rid(&chain.r#ref);
    let listed_entries = b
        .client
        .list_fallback_entries(v1::ListFallbackEntriesRequest {
            window: window(50, ""),
            chain_id,
        })
        .await
        .expect("list fallback entries");
    let entry_routes: Vec<Option<v1::RouteTarget>> = listed_entries
        .rows
        .into_iter()
        .map(|entry| entry.route)
        .collect();

    let thread_id = "thread-route-replay";
    let body = "Verify staged transcript body text";
    let send_receipt = b
        .store
        .send_message(thread_id, body)
        .await
        .expect("send staged message");
    let transcript = b
        .client
        .list_transcript(v1::ListTranscriptRequest {
            window: Some(v1::Window {
                target: Some(v1::Target {
                    environment_id: ENV_LOCAL.into(),
                    thread_id: Some(thread_id.into()),
                    ..Default::default()
                }),
                page: Some(v1::PageRequest {
                    page_size: 50,
                    page_token: String::new(),
                }),
                ..Default::default()
            }),
            bounds: None,
        })
        .await
        .expect("list transcript after send");
    let transcript_texts: Vec<String> = transcript
        .rows
        .into_iter()
        .filter_map(|item| match item.body {
            Some(v1::transcript_item::Body::Text(seg)) => Some(seg.text),
            _ => None,
        })
        .collect();

    let out = StagedCommands {
        policy_phase: phase(&policy_receipt),
        chain_entry_count: chain.entry_count,
        entry_routes,
        send_accepted: phase(&send_receipt) != v1::ReceiptPhase::Rejected,
        transcript_texts,
    };
    b.close();
    out
}

#[tokio::test]
async fn staged_fallback_policy_and_send_body_match() {
    let seen = parity(staged_fallback_and_send).await;
    assert_eq!(seen.policy_phase, v1::ReceiptPhase::Completed);
    assert_eq!(seen.chain_entry_count, 2);
    assert_eq!(seen.entry_routes.len(), 2);
    assert!(seen.send_accepted);
    assert_eq!(
        seen.transcript_texts,
        ["Verify staged transcript body text"]
    );
}

#[tokio::test]
async fn store_compact_plan_stages_selections_over_the_inline_limit() {
    let b = backend(Kind::Grpc).await;
    let Driver::Live(live) = &b.driver else {
        unreachable!("gRPC backend")
    };
    let daemon = live.daemon.clone();
    let total = akort_client::INLINE_COMPACT_SELECTION + 88;
    let lanes: Vec<String> = (0..total).map(|i| format!("bulk-{i:05}")).collect();
    let seeded = lanes.clone();
    daemon
        .host(move |tx| {
            for id in seeded {
                tx.internal().nodes.insert(
                    id.clone(),
                    akort_daemon::state::NodeMeta {
                        mission_id: MISSION_LIVE.into(),
                        done: true,
                        running: false,
                        repo_id: "atlas-app".into(),
                        attestation: None,
                        ownership_version: 0,
                        ..Default::default()
                    },
                );
                tx.put(v1::PlanNode {
                    id,
                    kind: Some(v1::PlanNodeKind::Lane as i32),
                    revision: 1,
                    ..Default::default()
                });
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed lanes");
    let staged_selections = || {
        let daemon = daemon.clone();
        async move {
            daemon
                .query_ledger(|conn| {
                    Ok(conn.query_row(
                        "SELECT COUNT(*) FROM staged_batches WHERE purpose = ?1",
                        [v1::StagePurpose::PlanCompactSelection as i32],
                        |row| row.get::<_, i64>(0),
                    )?)
                })
                .await
                .expect("count staged selections")
        }
    };
    let precondition = |id: &String| v1::NodeRevisionPrecondition {
        node_id: id.clone(),
        expected_revision: 1,
    };

    let small = within(b.store.compact_plan(
        "milestone-small",
        lanes[..2].iter().map(precondition).collect(),
    ))
    .await
    .expect("inline compact");
    assert_ne!(phase(&small), v1::ReceiptPhase::Rejected);
    assert_eq!(staged_selections().await, 0, "small selections stay inline");

    let large = within(b.store.compact_plan(
        "milestone-large",
        lanes[2..].iter().map(precondition).collect(),
    ))
    .await
    .expect("staged compact");
    assert_ne!(phase(&large), v1::ReceiptPhase::Rejected, "{large:?}");
    assert_eq!(staged_selections().await, 1, "large selections are staged");
    let archived = daemon
        .query_ledger(|conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM archived_plan_nodes WHERE milestone_id = 'milestone-large'",
                [],
                |row| row.get::<_, i64>(0),
            )?)
        })
        .await
        .expect("archived");
    assert_eq!(archived as usize, total - 2);
    b.close();
}

#[derive(Debug, PartialEq)]
struct ScopeRejections {
    send_mismatched_target: Option<v1::IssueCode>,
    send_mismatched_mission: Option<v1::IssueCode>,
    send_cross_mission_batch: Option<v1::IssueCode>,
    send_spoofed_target: Option<v1::IssueCode>,
    send_cross_target: Option<v1::IssueCode>,
    send_wrong_purpose: Option<v1::IssueCode>,
    queue_mismatched_target: Option<v1::IssueCode>,
    queue_mismatched_mission: Option<v1::IssueCode>,
    queue_cross_mission_batch: Option<v1::IssueCode>,
    queue_spoofed_target: Option<v1::IssueCode>,
    queue_cross_target: Option<v1::IssueCode>,
    queue_wrong_purpose: Option<v1::IssueCode>,
    edit_mismatched_entity: Option<v1::IssueCode>,
    edit_mismatched_thread: Option<v1::IssueCode>,
    edit_mismatched_mission: Option<v1::IssueCode>,
    edit_cross_target: Option<v1::IssueCode>,
    edit_spoofed_target: Option<v1::IssueCode>,
    edit_wrong_purpose: Option<v1::IssueCode>,
    edit_canonical_accepted: bool,
    edit_env_wide_accepted: bool,
}

async fn queue_and_edit_queue_scope_rejections(b: Backend) -> ScopeRejections {
    let snapshot = b.store.snapshot();
    let client_thread = snapshot
        .agents
        .get(AGENT_CLIENT)
        .expect("client agent")
        .thread_id
        .clone();
    let idle_thread = snapshot
        .agents
        .get(AGENT_ROUTE_REPLAY)
        .expect("idle agent")
        .thread_id
        .clone();
    let base_target = || v1::Target {
        environment_id: ENV_LOCAL.into(),
        ..Default::default()
    };
    let thread_target = |agent: &str, thread: &str| v1::Target {
        entity_id: Some(agent.into()),
        thread_id: Some(thread.into()),
        ..base_target()
    };
    let canonical_thread_target = |mission_id: &str, agent: &str, thread: &str| v1::Target {
        mission_id: Some(mission_id.into()),
        ..thread_target(agent, thread)
    };
    let coordinator = thread_target(AGENT_COORDINATOR, THREAD_COORDINATOR);
    let canonical_coordinator =
        canonical_thread_target(MISSION_LIVE, AGENT_COORDINATOR, THREAD_COORDINATOR);
    let client = thread_target(AGENT_CLIENT, &client_thread);
    let canonical_client = canonical_thread_target(MISSION_LIVE, AGENT_CLIENT, &client_thread);
    let idle = thread_target(AGENT_ROUTE_REPLAY, &idle_thread);
    let canonical_idle = canonical_thread_target(MISSION_LIVE, AGENT_ROUTE_REPLAY, &idle_thread);
    let wrong_mission_idle =
        canonical_thread_target(MISSION_SEARCH, AGENT_ROUTE_REPLAY, &idle_thread);
    let wrong_mission_coord =
        canonical_thread_target(MISSION_SEARCH, AGENT_COORDINATOR, THREAD_COORDINATOR);
    let spoofed_idle = v1::Target {
        node_id: Some("node-spoof".into()),
        ..idle.clone()
    };
    let spoofed_coord = v1::Target {
        node_id: Some("node-spoof".into()),
        ..coordinator.clone()
    };

    let stage = |purpose: v1::StagePurpose, target: v1::Target, text: &str| {
        let store = b.store.clone();
        let bytes = text.as_bytes().to_vec();
        async move {
            store
                .stage_for(purpose, target, bytes)
                .await
                .expect("stage batch")
        }
    };

    let for_coordinator = stage(
        v1::StagePurpose::MessageBody,
        canonical_coordinator.clone(),
        "for coordinator",
    )
    .await;
    let for_client = stage(
        v1::StagePurpose::MessageBody,
        canonical_client,
        "for client",
    )
    .await;
    let for_wrong_mission_idle = stage(
        v1::StagePurpose::MessageBody,
        wrong_mission_idle.clone(),
        "for search mission idle",
    )
    .await;
    let for_wrong_mission_coord = stage(
        v1::StagePurpose::MessageBody,
        wrong_mission_coord.clone(),
        "for search mission coord",
    )
    .await;
    let for_spoofed_idle = stage(
        v1::StagePurpose::MessageBody,
        spoofed_idle.clone(),
        "spoofed idle",
    )
    .await;
    let for_spoofed_coord = stage(
        v1::StagePurpose::MessageBody,
        spoofed_coord.clone(),
        "spoofed coord",
    )
    .await;
    let wrong_purpose_coord = stage(
        v1::StagePurpose::Config,
        canonical_coordinator,
        "wrong purpose",
    )
    .await;
    let wrong_purpose_idle = stage(
        v1::StagePurpose::Config,
        canonical_idle,
        "wrong purpose idle",
    )
    .await;

    let send_mismatched = b
        .client
        .send(v1::SendRequest {
            meta: common::meta(thread_target(AGENT_ROUTE_REPLAY, &client_thread), 0),
            message_ref: Some(for_client.clone()),
            citations: Vec::new(),
            delivery_mode: None,
            fresh_context: false,
            expected_turn_id: None,
            attachment_refs: Vec::new(),
        })
        .await
        .expect("send mismatched");
    let send_mismatched_mission = b
        .client
        .send(v1::SendRequest {
            meta: common::meta(wrong_mission_idle, 0),
            message_ref: Some(for_wrong_mission_idle.clone()),
            citations: Vec::new(),
            delivery_mode: None,
            fresh_context: false,
            expected_turn_id: None,
            attachment_refs: Vec::new(),
        })
        .await
        .expect("send mismatched mission");
    let send_cross_mission_batch = b
        .client
        .send(v1::SendRequest {
            meta: common::meta(idle.clone(), 0),
            message_ref: Some(for_wrong_mission_idle),
            citations: Vec::new(),
            delivery_mode: None,
            fresh_context: false,
            expected_turn_id: None,
            attachment_refs: Vec::new(),
        })
        .await
        .expect("send cross mission batch");
    let send_spoofed = b
        .client
        .send(v1::SendRequest {
            meta: common::meta(spoofed_idle, 0),
            message_ref: Some(for_spoofed_idle),
            citations: Vec::new(),
            delivery_mode: None,
            fresh_context: false,
            expected_turn_id: None,
            attachment_refs: Vec::new(),
        })
        .await
        .expect("send spoofed target");
    let send_cross = b
        .client
        .send(v1::SendRequest {
            meta: common::meta(idle.clone(), 0),
            message_ref: Some(for_coordinator.clone()),
            citations: Vec::new(),
            delivery_mode: None,
            fresh_context: false,
            expected_turn_id: None,
            attachment_refs: Vec::new(),
        })
        .await
        .expect("send cross target");
    let send_wrong = b
        .client
        .send(v1::SendRequest {
            meta: common::meta(idle, 0),
            message_ref: Some(wrong_purpose_idle),
            citations: Vec::new(),
            delivery_mode: None,
            fresh_context: false,
            expected_turn_id: None,
            attachment_refs: Vec::new(),
        })
        .await
        .expect("send wrong purpose");

    let queue_mismatched = b
        .client
        .send(common::queued_send(
            common::meta(thread_target(AGENT_COORDINATOR, &client_thread), 0),
            for_coordinator.clone(),
        ))
        .await
        .expect("queue mismatched");
    let queue_mismatched_mission = b
        .client
        .send(common::queued_send(
            common::meta(wrong_mission_coord, 0),
            for_wrong_mission_coord.clone(),
        ))
        .await
        .expect("queue mismatched mission");
    let queue_cross_mission_batch = b
        .client
        .send(common::queued_send(
            common::meta(coordinator.clone(), 0),
            for_wrong_mission_coord,
        ))
        .await
        .expect("queue cross mission batch");
    let queue_spoofed = b
        .client
        .send(common::queued_send(
            common::meta(spoofed_coord, 0),
            for_spoofed_coord,
        ))
        .await
        .expect("queue spoofed target");
    let queue_cross = b
        .client
        .send(common::queued_send(
            common::meta(client, 0),
            for_coordinator.clone(),
        ))
        .await
        .expect("queue cross target");
    let queue_wrong = b
        .client
        .send(common::queued_send(
            common::meta(coordinator.clone(), 0),
            wrong_purpose_coord,
        ))
        .await
        .expect("queue wrong purpose");

    let queued = b
        .client
        .send(common::queued_send(
            common::meta(coordinator, 0),
            for_coordinator,
        ))
        .await
        .expect("queue valid");
    assert_ne!(phase(&queued), v1::ReceiptPhase::Rejected);
    let item_ref = queued.result.expect("queued ref");
    let item_id = item_ref.id.clone();
    let mut rev = item_ref.revision;

    let edit_req = |target: v1::Target, expected_rev: u64, message: v1::Ref| v1::EditQueueRequest {
        meta: common::meta(target, expected_rev),
        item_id: item_id.clone(),
        edit: Some(v1::edit_queue_request::Edit::ReplaceMessageRef(message)),
        before_id: None,
    };
    let item_target = v1::Target {
        entity_id: Some(item_id.clone()),
        thread_id: Some(THREAD_COORDINATOR.into()),
        ..base_target()
    };
    let canonical_item_target = v1::Target {
        mission_id: Some(MISSION_LIVE.into()),
        thread_id: Some(THREAD_COORDINATOR.into()),
        entity_id: Some(item_id.clone()),
        ..base_target()
    };
    let env_wide = stage(v1::StagePurpose::MessageBody, base_target(), "env wide").await;
    let for_item = stage(
        v1::StagePurpose::MessageBody,
        canonical_item_target.clone(),
        "for item",
    )
    .await;
    let wrong_purpose_item = stage(
        v1::StagePurpose::Config,
        canonical_item_target,
        "wrong item",
    )
    .await;
    let spoofed_scope = v1::Target {
        node_id: Some("node-spoof".into()),
        ..base_target()
    };
    let for_spoof = stage(
        v1::StagePurpose::MessageBody,
        spoofed_scope.clone(),
        "smuggled",
    )
    .await;

    let edit_mismatched_entity = b
        .client
        .edit_queue(edit_req(
            v1::Target {
                entity_id: Some("queue-other".into()),
                thread_id: Some(THREAD_COORDINATOR.into()),
                ..base_target()
            },
            rev,
            env_wide.clone(),
        ))
        .await
        .expect("edit mismatched entity");
    let edit_mismatched_thread = b
        .client
        .edit_queue(edit_req(
            v1::Target {
                entity_id: Some(item_id.clone()),
                thread_id: Some(client_thread),
                ..base_target()
            },
            rev,
            env_wide.clone(),
        ))
        .await
        .expect("edit mismatched thread");
    let edit_mismatched_mission = b
        .client
        .edit_queue(edit_req(
            v1::Target {
                mission_id: Some(MISSION_SEARCH.into()),
                entity_id: Some(item_id.clone()),
                thread_id: Some(THREAD_COORDINATOR.into()),
                ..base_target()
            },
            rev,
            env_wide.clone(),
        ))
        .await
        .expect("edit mismatched mission");
    let edit_cross = b
        .client
        .edit_queue(edit_req(item_target.clone(), rev, for_client))
        .await
        .expect("edit cross target");
    let edit_spoofed = b
        .client
        .edit_queue(edit_req(spoofed_scope, rev, for_spoof))
        .await
        .expect("edit spoofed target");
    let edit_wrong = b
        .client
        .edit_queue(edit_req(item_target.clone(), rev, wrong_purpose_item))
        .await
        .expect("edit wrong purpose");

    let edit_canonical = b
        .client
        .edit_queue(edit_req(item_target.clone(), rev, for_item))
        .await
        .expect("edit canonical");
    if let Some(r) = edit_canonical.result.as_ref() {
        rev = r.revision;
    }
    let edit_env_wide = b
        .client
        .edit_queue(edit_req(item_target, rev, env_wide))
        .await
        .expect("edit env wide");

    let out = ScopeRejections {
        send_mismatched_target: issue_code(&send_mismatched),
        send_mismatched_mission: issue_code(&send_mismatched_mission),
        send_cross_mission_batch: issue_code(&send_cross_mission_batch),
        send_spoofed_target: issue_code(&send_spoofed),
        send_cross_target: issue_code(&send_cross),
        send_wrong_purpose: issue_code(&send_wrong),
        queue_mismatched_target: issue_code(&queue_mismatched),
        queue_mismatched_mission: issue_code(&queue_mismatched_mission),
        queue_cross_mission_batch: issue_code(&queue_cross_mission_batch),
        queue_spoofed_target: issue_code(&queue_spoofed),
        queue_cross_target: issue_code(&queue_cross),
        queue_wrong_purpose: issue_code(&queue_wrong),
        edit_mismatched_entity: issue_code(&edit_mismatched_entity),
        edit_mismatched_thread: issue_code(&edit_mismatched_thread),
        edit_mismatched_mission: issue_code(&edit_mismatched_mission),
        edit_cross_target: issue_code(&edit_cross),
        edit_spoofed_target: issue_code(&edit_spoofed),
        edit_wrong_purpose: issue_code(&edit_wrong),
        edit_canonical_accepted: phase(&edit_canonical) != v1::ReceiptPhase::Rejected,
        edit_env_wide_accepted: phase(&edit_env_wide) != v1::ReceiptPhase::Rejected,
    };
    b.close();
    out
}

#[tokio::test]
async fn queue_and_edit_queue_scope_rejections_match() {
    let seen = parity(queue_and_edit_queue_scope_rejections).await;
    assert_eq!(
        seen.send_mismatched_target,
        Some(v1::IssueCode::InvalidArgument)
    );
    assert_eq!(
        seen.send_mismatched_mission,
        Some(v1::IssueCode::InvalidArgument)
    );
    assert_eq!(
        seen.send_cross_mission_batch,
        Some(v1::IssueCode::PermissionDenied)
    );
    assert_eq!(
        seen.send_spoofed_target,
        Some(v1::IssueCode::PermissionDenied)
    );
    assert_eq!(
        seen.send_cross_target,
        Some(v1::IssueCode::PermissionDenied)
    );
    assert_eq!(
        seen.send_wrong_purpose,
        Some(v1::IssueCode::InvalidArgument)
    );
    assert_eq!(
        seen.queue_mismatched_target,
        Some(v1::IssueCode::InvalidArgument)
    );
    assert_eq!(
        seen.queue_mismatched_mission,
        Some(v1::IssueCode::InvalidArgument)
    );
    assert_eq!(
        seen.queue_cross_mission_batch,
        Some(v1::IssueCode::PermissionDenied)
    );
    assert_eq!(
        seen.queue_spoofed_target,
        Some(v1::IssueCode::PermissionDenied)
    );
    assert_eq!(
        seen.queue_cross_target,
        Some(v1::IssueCode::PermissionDenied)
    );
    assert_eq!(
        seen.queue_wrong_purpose,
        Some(v1::IssueCode::InvalidArgument)
    );
    assert_eq!(
        seen.edit_mismatched_entity,
        Some(v1::IssueCode::InvalidArgument)
    );
    assert_eq!(
        seen.edit_mismatched_thread,
        Some(v1::IssueCode::InvalidArgument)
    );
    assert_eq!(
        seen.edit_mismatched_mission,
        Some(v1::IssueCode::InvalidArgument)
    );
    assert_eq!(
        seen.edit_cross_target,
        Some(v1::IssueCode::PermissionDenied)
    );
    assert_eq!(
        seen.edit_spoofed_target,
        Some(v1::IssueCode::PermissionDenied)
    );
    assert_eq!(
        seen.edit_wrong_purpose,
        Some(v1::IssueCode::InvalidArgument)
    );
    assert!(seen.edit_canonical_accepted);
    assert!(seen.edit_env_wide_accepted);
}

#[derive(Debug, PartialEq)]
struct HandoffReceipts {
    first_prepare: (v1::ReceiptPhase, u64, Option<v1::Ref>),
    second_prepare: (v1::ReceiptPhase, u64, Option<v1::Ref>),
    unacked_after_reprepare: (v1::ReceiptPhase, Option<v1::IssueCode>, Option<v1::Ref>),
    committed_handoff: (v1::ReceiptPhase, u64, Option<v1::Ref>),
}

async fn handoff_prepare_and_commit_receipt_revisions(b: Backend) -> HandoffReceipts {
    let mission_target = || v1::Target {
        environment_id: ENV_LOCAL.into(),
        mission_id: Some(MISSION_LIVE.into()),
        ..Default::default()
    };
    let prepare_target = || v1::Target {
        entity_id: Some(ENV_STUDIO.into()),
        ..mission_target()
    };
    let mut rev = b
        .store
        .snapshot()
        .missions
        .get(MISSION_LIVE)
        .and_then(|m| m.r#ref.as_ref())
        .map_or(0, |r| r.revision);

    let pause1 = b
        .client
        .pause_tree(v1::PauseTreeRequest {
            meta: common::meta(mission_target(), rev),
        })
        .await
        .expect("pause 1");
    assert_eq!(phase(&pause1), v1::ReceiptPhase::Completed);
    rev = pause1.result.as_ref().expect("pause 1 ref").revision;
    let ckpt1 = b.mission_checkpoint(MISSION_LIVE).expect("checkpoint 1");

    let prep1 = b
        .client
        .prepare_transfer(v1::PrepareTransferRequest {
            meta: common::meta(prepare_target(), 1),
            transfer_ref: Some(ckpt1),
        })
        .await
        .expect("prepare 1");
    let handoff_id = prep1.result.as_ref().expect("prep 1 ref").id.clone();
    b.confirm_transfer_to_studio(&handoff_id).await;

    let resumed = b
        .client
        .resume_tree(v1::ResumeTreeRequest {
            meta: common::meta(mission_target(), rev),
        })
        .await
        .expect("resume");
    assert_eq!(phase(&resumed), v1::ReceiptPhase::Completed);
    rev = resumed.result.as_ref().expect("resume ref").revision;
    assert!(b.mission_checkpoint(MISSION_LIVE).is_none());

    let pause2 = b
        .client
        .pause_tree(v1::PauseTreeRequest {
            meta: common::meta(mission_target(), rev),
        })
        .await
        .expect("pause 2");
    assert_eq!(phase(&pause2), v1::ReceiptPhase::Completed);
    let ckpt2 = b.mission_checkpoint(MISSION_LIVE).expect("checkpoint 2");

    let prep2 = b
        .client
        .prepare_transfer(v1::PrepareTransferRequest {
            meta: common::meta(prepare_target(), 1),
            transfer_ref: Some(ckpt2.clone()),
        })
        .await
        .expect("prepare 2");
    let unacked = b
        .client
        .handoff_mission(v1::HandoffMissionRequest {
            meta: common::meta(mission_target(), 0),
            destination_id: ENV_STUDIO.into(),
            checkpoint_ref: Some(ckpt2.clone()),
            handoff_fence: 2,
        })
        .await
        .expect("unacked handoff");
    b.confirm_transfer_to_studio(&handoff_id).await;

    let handed = b
        .client
        .handoff_mission(v1::HandoffMissionRequest {
            meta: common::meta(mission_target(), 0),
            destination_id: ENV_STUDIO.into(),
            checkpoint_ref: Some(ckpt2),
            handoff_fence: 2,
        })
        .await
        .expect("committed handoff");

    let out = HandoffReceipts {
        first_prepare: (phase(&prep1), prep1.revision, prep1.result),
        second_prepare: (phase(&prep2), prep2.revision, prep2.result),
        unacked_after_reprepare: (
            phase(&unacked),
            issue_code(&unacked),
            unacked.issue.and_then(|i| i.blockers),
        ),
        committed_handoff: (phase(&handed), handed.revision, handed.result),
    };
    b.close();
    out
}

#[tokio::test]
async fn handoff_prepare_and_commit_receipt_revisions_match() {
    let seen = parity(handoff_prepare_and_commit_receipt_revisions).await;
    let handoff_id = format!("handoff-{MISSION_LIVE}-2");
    let handoff_ref = |revision: u64| {
        Some(v1::Ref {
            kind: "handoffs".into(),
            id: handoff_id.clone(),
            revision,
            environment_id: ENV_LOCAL.into(),
        })
    };
    assert_eq!(
        seen.first_prepare,
        (v1::ReceiptPhase::Accepted, 1, handoff_ref(1))
    );
    assert_eq!(
        seen.second_prepare,
        (v1::ReceiptPhase::Accepted, 2, handoff_ref(2))
    );
    assert_eq!(
        seen.unacked_after_reprepare,
        (
            v1::ReceiptPhase::Rejected,
            Some(v1::IssueCode::GateBlocked),
            Some(v1::Ref {
                kind: "transfer_acknowledgment".into(),
                id: handoff_id.clone(),
                revision: 2,
                environment_id: ENV_LOCAL.into(),
            })
        )
    );
    assert_eq!(
        seen.committed_handoff,
        (v1::ReceiptPhase::Accepted, 3, handoff_ref(3))
    );
}

#[derive(Debug, PartialEq)]
struct TranscriptRow {
    id: String,
    thread_id: String,
    turn_id: String,
    wave_id: String,
    ordinal: u64,
    occurred_at: Option<prost_types::Timestamp>,
    body: Option<v1::transcript_item::Body>,
}

async fn map_view_transcript(b: Backend) -> Vec<TranscriptRow> {
    let page = b
        .client
        .list_transcript(v1::ListTranscriptRequest {
            window: Some(v1::Window {
                target: Some(v1::Target {
                    environment_id: ENV_LOCAL.into(),
                    thread_id: Some(THREAD_MAP_VIEW.into()),
                    ..Default::default()
                }),
                page: Some(v1::PageRequest {
                    page_size: 50,
                    page_token: String::new(),
                }),
                ..Default::default()
            }),
            bounds: None,
        })
        .await
        .expect("list map view transcript");
    let rows = page
        .rows
        .into_iter()
        .map(|item| TranscriptRow {
            id: rid(&item.r#ref),
            thread_id: item.thread_id,
            turn_id: item.turn_id,
            wave_id: item.wave_id,
            ordinal: item.ordinal,
            occurred_at: item.occurred_at,
            body: item.body,
        })
        .collect();
    b.close();
    rows
}

#[tokio::test]
async fn map_view_transcript_matches_across_shadow_and_grpc() {
    let rows = parity(map_view_transcript).await;
    assert_eq!(rows.len(), 8);
    let ordinals: Vec<u64> = rows.iter().map(|r| r.ordinal).collect();
    assert_eq!(ordinals, vec![1, 2, 3, 4, 5, 6, 7, 8]);
    assert!(rows.iter().all(|r| r.thread_id == THREAD_MAP_VIEW));
    assert!(rows.iter().all(|r| r.wave_id == WAVE_03));
    assert_eq!(
        rows.last().map(|r| r.turn_id.as_str()),
        Some("turn-map-view-01")
    );
    let text_count = rows
        .iter()
        .filter(|r| matches!(r.body, Some(v1::transcript_item::Body::Text(_))))
        .count();
    let tool_count = rows
        .iter()
        .filter(|r| matches!(r.body, Some(v1::transcript_item::Body::Tool(_))))
        .count();
    let handoff_count = rows
        .iter()
        .filter(|r| matches!(r.body, Some(v1::transcript_item::Body::Handoff(_))))
        .count();
    assert_eq!(text_count, 4);
    assert_eq!(tool_count, 3);
    assert_eq!(handoff_count, 1);
}

fn transcript_interest(id: &str, thread_id: &str) -> InterestSpec {
    InterestSpec {
        interest_id: id.into(),
        collection: Collection::Transcript,
        target: v1::Target {
            thread_id: Some(thread_id.into()),
            ..Default::default()
        },
        filter: String::new(),
        page_size: 50,
    }
}

fn local_route(harness: &str, model: &str, pool: &str) -> v1::RouteTarget {
    v1::RouteTarget {
        environment_id: ENV_LOCAL.into(),
        harness_key: harness.into(),
        model_key: model.into(),
        pool_key: pool.into(),
        effort_key: None,
        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
    }
}

#[derive(Debug, PartialEq)]
struct SetAgentRouteObs {
    stale: (v1::ReceiptPhase, Option<v1::IssueCode>, Option<u64>),
    wrong_pool: (v1::ReceiptPhase, Option<v1::IssueCode>),
    immediate_phase: v1::ReceiptPhase,
    immediate_gen: u64,
    immediate_account: String,
    immediate_event: (Option<i32>, u64, String),
    immediate_handoff: (Option<i32>, Option<i32>, Option<i32>, String, String, u64),
    warm_phase: v1::ReceiptPhase,
    warm_revision: u64,
    warm_pin_gen: u64,
    deferred_phase: v1::ReceiptPhase,
    deferred_pin_gen_before: u64,
    after_boundary_gen: u64,
    after_boundary_account: String,
    after_boundary_event: (Option<i32>, u64, String),
    after_boundary_handoff: (Option<i32>, Option<i32>, u64),
}

async fn set_agent_route_scenario(b: Backend) -> SetAgentRouteObs {
    b.store
        .open_interest(transcript_interest("tx-map-view", THREAD_MAP_VIEW));
    b.store
        .open_interest(transcript_interest("tx-events", "thread-events"));
    until(&b.store, |s| live(s, "tx-map-view") && live(s, "tx-events")).await;

    let claude = local_route(HARNESS_CLAUDE, MODEL_CLAUDE_OPUS, POOL_CLAUDE);
    let codex = local_route(HARNESS_CODEX, MODEL_GPT5, POOL_CODEX_ATLAS);

    let stale = b
        .client
        .set_agent_route(v1::SetAgentRouteRequest {
            meta: common::meta(
                v1::Target {
                    environment_id: ENV_LOCAL.into(),
                    entity_id: Some(AGENT_MAP_VIEW.into()),
                    ..Default::default()
                },
                0,
            ),
            agent_id: AGENT_MAP_VIEW.into(),
            target_route: Some(claude.clone()),
            context_policy: Some(v1::ContextPolicy::Compact as i32),
            apply_timing: Some(v1::RouteApplyTiming::Immediate as i32),
            expected_generation: 1,
            target_account_key: Some(ACCOUNT_CLAUDE_MAX.into()),
        })
        .await
        .expect("stale set_agent_route");
    let wrong_pool = b
        .store
        .set_agent_route(
            AGENT_MAP_VIEW,
            codex,
            v1::ContextPolicy::Keep,
            v1::RouteApplyTiming::Immediate,
            Some(ACCOUNT_CLAUDE_MAX.into()),
        )
        .await
        .expect("wrong pool set_agent_route");

    let immediate = b
        .store
        .set_agent_route(
            AGENT_MAP_VIEW,
            claude.clone(),
            v1::ContextPolicy::Compact,
            v1::RouteApplyTiming::Immediate,
            Some(ACCOUNT_CLAUDE_MAX.into()),
        )
        .await
        .expect("immediate set_agent_route");
    let s = until(&b.store, |s| {
        s.pins
            .get(AGENT_MAP_VIEW)
            .is_some_and(|p| p.generation == 3)
            && s.latest_handoff(THREAD_MAP_VIEW)
                .is_some_and(|h| h.pin_generation == 3)
            && s.agent_route_state(AGENT_MAP_VIEW)
                .latest_event
                .is_some_and(|e| e.pin_generation == 3)
    })
    .await;
    let rs = s.agent_route_state(AGENT_MAP_VIEW);
    let pin = rs.pin.expect("map-view pin");
    let ev = rs.latest_event.expect("map-view route event");
    let ho = s.latest_handoff(THREAD_MAP_VIEW).expect("map-view handoff");
    let immediate_gen = pin.generation;
    let immediate_account = pin.account_key.clone();
    let immediate_event = (ev.kind, ev.pin_generation, ev.reason_code.clone());
    let immediate_handoff = (
        ho.reason,
        ho.cache_impact,
        ho.context_policy,
        ho.from_account_key.clone(),
        ho.to_account_key.clone(),
        ho.pin_generation,
    );

    let warm = b
        .store
        .set_agent_route(
            AGENT_MAP_VIEW,
            claude.clone(),
            v1::ContextPolicy::Keep,
            v1::RouteApplyTiming::Immediate,
            Some(ACCOUNT_CLAUDE_MAX.into()),
        )
        .await
        .expect("warm immediate switch");
    // A same-route switch is a no-op at the current generation (daemon `keeps_pin`); the receipt revision is the synchronous proof.
    let warm_revision = warm.revision;

    // NextTurn on running unsettled AGENT_EVENTS defers until turn boundary.
    let deferred = b
        .store
        .set_agent_route(
            AGENT_EVENTS,
            claude,
            v1::ContextPolicy::Compact,
            v1::RouteApplyTiming::NextTurn,
            Some(ACCOUNT_CLAUDE_TEAM.into()),
        )
        .await
        .expect("deferred set_agent_route");
    let deferred_pin_gen_before = b.store.snapshot().pins[AGENT_EVENTS].generation;

    b.turn_boundary(AGENT_EVENTS).await;
    let s_ev = until(&b.store, |s| {
        s.pins.get(AGENT_EVENTS).is_some_and(|p| p.generation == 2)
            && s.latest_handoff("thread-events")
                .is_some_and(|h| h.pin_generation == 2)
            && s.agent_route_state(AGENT_EVENTS)
                .latest_event
                .is_some_and(|e| e.pin_generation == 2)
    })
    .await;
    // The events pin lands after the warm switch on the same pin stream, so a stray gen-4 pin would already be applied here.
    let warm_pin_gen = s_ev.pins[AGENT_MAP_VIEW].generation;
    let rs_ev = s_ev.agent_route_state(AGENT_EVENTS);
    let ev_pin = rs_ev.pin.expect("events pin");
    let ev_evt = rs_ev.latest_event.expect("events route event");
    let ev_ho = s_ev
        .latest_handoff("thread-events")
        .expect("events handoff");

    let out = SetAgentRouteObs {
        stale: (
            phase(&stale),
            issue_code(&stale),
            stale.issue.and_then(|i| i.current_revision),
        ),
        wrong_pool: (phase(&wrong_pool), issue_code(&wrong_pool)),
        immediate_phase: phase(&immediate),
        immediate_gen,
        immediate_account,
        immediate_event,
        immediate_handoff,
        warm_phase: phase(&warm),
        warm_revision,
        warm_pin_gen,
        deferred_phase: phase(&deferred),
        deferred_pin_gen_before,
        after_boundary_gen: ev_pin.generation,
        after_boundary_account: ev_pin.account_key.clone(),
        after_boundary_event: (
            ev_evt.kind,
            ev_evt.pin_generation,
            ev_evt.reason_code.clone(),
        ),
        after_boundary_handoff: (ev_ho.reason, ev_ho.cache_impact, ev_ho.pin_generation),
    };
    b.close();
    out
}

#[tokio::test]
async fn set_agent_route_immediate_and_next_turn_parity() {
    let seen = each_backend!(set_agent_route_scenario);
    assert_eq!(
        seen.stale,
        (
            v1::ReceiptPhase::Rejected,
            Some(v1::IssueCode::RevisionConflict),
            Some(2),
        )
    );
    assert_eq!(
        seen.wrong_pool,
        (
            v1::ReceiptPhase::Rejected,
            Some(v1::IssueCode::InvalidArgument),
        )
    );
    assert_eq!(seen.immediate_phase, v1::ReceiptPhase::Completed);
    assert_eq!(seen.immediate_gen, 3);
    assert_eq!(seen.immediate_account, ACCOUNT_CLAUDE_MAX);
    assert_eq!(
        seen.immediate_event,
        (
            Some(v1::RouteEventKind::ManualSwitch as i32),
            3,
            "manual_switch".into(),
        )
    );
    assert_eq!(
        seen.immediate_handoff,
        (
            Some(v1::HandoffReason::Manual as i32),
            Some(v1::CacheImpact::Cold as i32),
            Some(v1::ContextPolicy::Compact as i32),
            ACCOUNT_NORTH.into(),
            ACCOUNT_CLAUDE_MAX.into(),
            3,
        )
    );
    assert_eq!(seen.warm_phase, v1::ReceiptPhase::Completed);
    assert_eq!(seen.warm_revision, 3);
    assert_eq!(seen.warm_pin_gen, 3);
    assert_eq!(seen.deferred_phase, v1::ReceiptPhase::Accepted);
    assert_eq!(seen.deferred_pin_gen_before, 1);
    assert_eq!(seen.after_boundary_gen, 2);
    assert_eq!(seen.after_boundary_account, ACCOUNT_CLAUDE_TEAM);
    assert_eq!(
        seen.after_boundary_event,
        (
            Some(v1::RouteEventKind::ManualSwitch as i32),
            2,
            "manual_switch_next_turn".into(),
        )
    );
    assert_eq!(
        seen.after_boundary_handoff,
        (
            Some(v1::HandoffReason::Manual as i32),
            Some(v1::CacheImpact::Cold as i32),
            2,
        )
    );
}

#[derive(Debug, PartialEq)]
struct SignInOrderObs {
    added: Vec<W4>,
    first: (v1::ReceiptPhase, String, u64),
    reordered: W4,
    after_reorder: (v1::ReceiptPhase, String, u64),
    repeated: (v1::ReceiptPhase, String, u64),
}

/// Routes the map-view agent to the Codex pool without naming an account; returns the account and generation it got.
async fn pick_from_codex_pool(b: &Backend) -> (v1::ReceiptPhase, String, u64) {
    let receipt = b
        .store
        .set_agent_route(
            AGENT_MAP_VIEW,
            local_route(HARNESS_CODEX, MODEL_GPT5, POOL_CODEX_ATLAS),
            v1::ContextPolicy::Compact,
            v1::RouteApplyTiming::Immediate,
            None,
        )
        .await
        .expect("route through the pool");
    let generation = receipt.revision;
    let s = until(&b.store, move |s| {
        s.pins
            .get(AGENT_MAP_VIEW)
            .is_some_and(|p| p.generation == generation)
    })
    .await;
    let account = s.pins[AGENT_MAP_VIEW].account_key.clone();
    (phase(&receipt), account, generation)
}

async fn sign_in_order_scenario(b: Backend) -> SignInOrderObs {
    let homes = b.state_dir().join("accounts").join("codex");
    let mut added = Vec::new();
    // The ids sort against the order, and both are unverified while the seeded accounts are healthy.
    for (priority, id) in [(0, "acct-order-z"), (1, "acct-order-a")] {
        let source = v1::AccountSource {
            priority,
            ..local_source(id, &homes.join(id))
        };
        added.push(add_source(&b, source).await);
    }
    let first = pick_from_codex_pool(&b).await;
    let order = [
        "acct-order-a",
        "acct-order-z",
        ACCOUNT_NORTH,
        ACCOUNT_CODEX_TEAM,
        ACCOUNT_CODEX_STUDIO,
    ];
    let reordered = reorder_sources(&b, "codex", &order).await;
    let after_reorder = pick_from_codex_pool(&b).await;
    let repeated = pick_from_codex_pool(&b).await;
    b.close();
    SignInOrderObs {
        added,
        first,
        reordered,
        after_reorder,
        repeated,
    }
}

#[tokio::test]
async fn sign_in_order_decides_the_pick_and_reordering_changes_it_parity() {
    let seen = each_backend!(sign_in_order_scenario);
    let completed = v1::ReceiptPhase::Completed;
    for receipt in seen.added.iter().chain([&seen.reordered]) {
        assert!(
            receipt.as_ref().is_ok_and(|r| r.phase == completed),
            "{receipt:?}"
        );
    }
    assert_eq!(seen.first, (completed, "acct-order-z".into(), 3));
    assert_eq!(seen.after_reorder, (completed, "acct-order-a".into(), 4));
    assert_eq!(
        seen.repeated, seen.after_reorder,
        "the first account keeps the agent although the next one has fewer pins"
    );
}

#[derive(Debug, PartialEq)]
struct PendingKeepsPinObs {
    rollover_pin: (String, u64),
    deferred_phase: v1::ReceiptPhase,
    settled_phase: v1::ReceiptPhase,
    settled_revision: u64,
    pin_after_boundary: (String, u64),
}

async fn pending_keeps_pin_skips_failback_scenario(b: Backend) -> PendingKeepsPinObs {
    let claude = local_route(HARNESS_CLAUDE, MODEL_CLAUDE_OPUS, POOL_CLAUDE);
    let mut policy = b.store.snapshot().policies[POLICY_CODEX_POOL].clone();
    policy.failback = Some(v1::FailbackPolicy::FailbackNextTurn as i32);
    let entry = v1::FallbackEntry {
        r#ref: None,
        ordinal: 1,
        route: Some(claude.clone()),
        trigger_override: None,
    };
    let set = b
        .store
        .set_fallback_policy(policy, vec![entry])
        .await
        .expect("failback next turn policy");
    assert_eq!(phase(&set), v1::ReceiptPhase::Completed);

    // The pool's other account absorbs the first rollover; the chain entry takes the second.
    b.macro_quota_exhausted(AGENT_EVENTS, ACCOUNT_NORTH).await;
    until(&b.store, |s| {
        s.pins
            .get(AGENT_EVENTS)
            .is_some_and(|p| p.generation == 2 && p.account_key == ACCOUNT_CODEX_TEAM)
    })
    .await;
    b.macro_quota_exhausted(AGENT_EVENTS, ACCOUNT_CODEX_TEAM)
        .await;
    let s_roll = until(&b.store, |s| {
        s.pins.get(AGENT_EVENTS).is_some_and(|p| p.generation == 3)
    })
    .await;
    let rolled = &s_roll.pins[AGENT_EVENTS];
    let rollover_pin = (rolled.account_key.clone(), rolled.generation);
    b.recover_quota(ACCOUNT_NORTH).await;

    let on = rolled.account_key.clone();
    // A throttled fallback account ranks below its pool-mate, so the ranked switch defers instead of keeping the pin.
    b.micro_rate_limit(AGENT_EVENTS, &on, 30_000).await;
    let deferred = b
        .store
        .set_agent_route(
            AGENT_EVENTS,
            claude,
            v1::ContextPolicy::Compact,
            v1::RouteApplyTiming::NextTurn,
            None,
        )
        .await
        .expect("defer a ranked switch");
    let cid = deferred.client_request_id.clone();
    b.heal_account(&on).await;
    b.turn_boundary(AGENT_EVENTS).await;
    let wait = cid.clone();
    let s_done = until(&b.store, move |s| {
        s.receipts
            .get(&wait)
            .is_some_and(|r| phase(r) != v1::ReceiptPhase::Accepted)
    })
    .await;
    let settled = s_done.receipts[&cid].clone();
    // A later account row on the same stream orders any stray failback pin before the read below.
    let barrier = b
        .store
        .connect_account(HARNESS_CLAUDE, "acct-boundary-barrier", Some(POOL_CLAUDE))
        .await
        .expect("barrier account");
    assert_eq!(phase(&barrier), v1::ReceiptPhase::Completed);
    let s_end = until(&b.store, |s| {
        s.accounts.contains_key("acct-boundary-barrier")
    })
    .await;
    // A pending switch that resolves to the current pin still consumes the boundary, so failback waits for the next one.
    let pin_after_boundary = {
        let pin = &s_end.pins[AGENT_EVENTS];
        (pin.account_key.clone(), pin.generation)
    };
    let out = PendingKeepsPinObs {
        rollover_pin,
        deferred_phase: phase(&deferred),
        settled_phase: phase(&settled),
        settled_revision: settled.revision,
        pin_after_boundary,
    };
    b.close();
    out
}

#[tokio::test]
async fn pending_switch_resolving_to_the_current_pin_skips_failback_parity() {
    let seen = each_backend!(pending_keeps_pin_skips_failback_scenario);
    assert_eq!(seen.deferred_phase, v1::ReceiptPhase::Accepted);
    assert_eq!(seen.settled_phase, v1::ReceiptPhase::Completed);
    assert_eq!(seen.settled_revision, seen.rollover_pin.1);
    assert_eq!(seen.pin_after_boundary, seen.rollover_pin);
}

#[derive(Debug, PartialEq)]
struct MinOutageDelayObs {
    policy_44: (v1::ReceiptPhase, Option<v1::IssueCode>),
    policy_0: (v1::ReceiptPhase, Option<v1::IssueCode>),
    entry_44: (v1::ReceiptPhase, Option<v1::IssueCode>),
    accepted_45: v1::ReceiptPhase,
    stored_policy_secs: Option<u64>,
    stored_entry_secs: Option<u64>,
}

async fn min_outage_delay_scenario(b: Backend) -> MinOutageDelayObs {
    let policy_id = "policy-outage-floor-parity";
    let mk_policy = |secs: Option<u64>| v1::FallbackPolicy {
        r#ref: Some(v1::Ref {
            kind: "policies".into(),
            id: policy_id.into(),
            revision: 0,
            environment_id: ENV_LOCAL.into(),
        }),
        scope: Some(v1::fallback_policy::Scope::RoleKey(ROLE_PROBE.into())),
        primary: Some(local_route(HARNESS_CLAUDE, MODEL_CLAUDE_OPUS, POOL_CLAUDE)),
        chain: None,
        trigger: Some(v1::FallbackTrigger {
            on_macro_quota: true,
            on_provider_outage_after_secs: secs,
            on_model_error: false,
            on_offline_use_local: false,
        }),
        failback: Some(v1::FailbackPolicy::FailbackNextTurn as i32),
    };
    let mk_entry = |secs: Option<u64>| v1::FallbackEntry {
        r#ref: None,
        ordinal: 1,
        route: Some(local_route(HARNESS_CODEX, MODEL_GPT5, POOL_CODEX_ATLAS)),
        trigger_override: Some(v1::FallbackTrigger {
            on_macro_quota: true,
            on_provider_outage_after_secs: secs,
            on_model_error: false,
            on_offline_use_local: false,
        }),
    };

    let p44 = b
        .store
        .set_fallback_policy(mk_policy(Some(44)), vec![])
        .await
        .expect("policy 44");
    let p0 = b
        .store
        .set_fallback_policy(mk_policy(Some(0)), vec![])
        .await
        .expect("policy 0");
    let e44 = b
        .store
        .set_fallback_policy(mk_policy(Some(45)), vec![mk_entry(Some(44))])
        .await
        .expect("entry 44");
    let ok45 = b
        .store
        .set_fallback_policy(mk_policy(Some(45)), vec![mk_entry(Some(45))])
        .await
        .expect("policy + entry 45");

    let policies = b
        .client
        .list_policies(v1::ListPoliciesRequest {
            window: window(50, ""),
        })
        .await
        .expect("list policies");
    let stored = policies
        .rows
        .iter()
        .find(|p| rid(&p.r#ref) == policy_id)
        .expect("stored policy");
    let chain_id = rid(&stored.chain.as_ref().expect("chain").r#ref);
    let entries = b
        .client
        .list_fallback_entries(v1::ListFallbackEntriesRequest {
            window: window(50, ""),
            chain_id,
        })
        .await
        .expect("list entries");

    let out = MinOutageDelayObs {
        policy_44: (phase(&p44), issue_code(&p44)),
        policy_0: (phase(&p0), issue_code(&p0)),
        entry_44: (phase(&e44), issue_code(&e44)),
        accepted_45: phase(&ok45),
        stored_policy_secs: stored.trigger.and_then(|t| t.on_provider_outage_after_secs),
        stored_entry_secs: entries
            .rows
            .first()
            .and_then(|e| e.trigger_override)
            .and_then(|t| t.on_provider_outage_after_secs),
    };
    b.close();
    out
}

#[tokio::test]
async fn min_outage_failover_delay_enforced_parity() {
    let seen = each_backend!(min_outage_delay_scenario);
    let invalid = (
        v1::ReceiptPhase::Rejected,
        Some(v1::IssueCode::InvalidArgument),
    );
    assert_eq!(seen.policy_44, invalid);
    assert_eq!(seen.policy_0, invalid);
    assert_eq!(seen.entry_44, invalid);
    assert_eq!(seen.accepted_45, v1::ReceiptPhase::Completed);
    assert_eq!(seen.stored_policy_secs, Some(45));
    assert_eq!(seen.stored_entry_secs, Some(45));
}

#[derive(Debug, PartialEq)]
struct CreateMissionThreadObs {
    unknown_project: (v1::ReceiptPhase, Option<v1::IssueCode>),
    empty_goal: (v1::ReceiptPhase, Option<v1::IssueCode>),
    created_phase: v1::ReceiptPhase,
    mission_title: String,
    mission_project: String,
    mission_running: u64,
    root_role: String,
    root_state: Option<i32>,
    initial_pin_route: Option<v1::RouteTarget>,
    goal_transcript: (String, Option<i32>, Option<String>),
    child_accepted: bool,
    child_role: String,
    child_state: Option<i32>,
    child_pool: String,
    child2_accepted: bool,
    child2_pool: String,
    root_child_count: u64,
}

async fn create_mission_and_thread_scenario(b: Backend) -> CreateMissionThreadObs {
    let unknown = b
        .store
        .create_mission(
            "proj-does-not-exist",
            "Goal on missing project",
            None,
            v1::RuntimeMode::ApprovalRequired,
            v1::InteractionMode::Default,
            v1::WorktreePolicy::IsolatedPerLane,
            None,
        )
        .await
        .expect("unknown project");
    let empty_goal = b
        .store
        .create_mission(
            PROJECT_ATLAS,
            "   ",
            None,
            v1::RuntimeMode::ApprovalRequired,
            v1::InteractionMode::Default,
            v1::WorktreePolicy::IsolatedPerLane,
            None,
        )
        .await
        .expect("empty goal");

    let route = local_route(HARNESS_CODEX, MODEL_GPT5, POOL_CODEX_ATLAS);
    let created = b
        .store
        .create_mission(
            PROJECT_ATLAS,
            "Ship Wave 2 parity suite",
            Some("Wave 2 Parity".into()),
            v1::RuntimeMode::FullAccess,
            v1::InteractionMode::Default,
            v1::WorktreePolicy::IsolatedPerLane,
            Some(route.clone()),
        )
        .await
        .expect("create mission");
    let mission_id = rid(&created.result);
    let m_key = mission_id.clone();
    let s = until(&b.store, move |s| {
        s.missions
            .get(&m_key)
            .filter(|m| m.counts.is_some_and(|counts| counts.running == 1))
            .and_then(|m| s.agents.get(&m.root_id))
            .is_some_and(|root| {
                root.state == Some(v1::AgentState::Running as i32)
                    && s.pins.contains_key(&rid(&root.r#ref))
            })
    })
    .await;
    let mission = s.missions[&mission_id].clone();
    let root_id = mission.root_id.clone();
    let root = s.agents[&root_id].clone();
    let initial_pin = s.pins[&root_id].clone();

    let goal_items = b
        .client
        .list_transcript(v1::ListTranscriptRequest {
            window: Some(v1::Window {
                target: Some(v1::Target {
                    environment_id: ENV_LOCAL.into(),
                    thread_id: Some(root.thread_id.clone()),
                    ..Default::default()
                }),
                page: Some(v1::PageRequest {
                    page_size: 10,
                    page_token: String::new(),
                }),
                ..Default::default()
            }),
            bounds: None,
        })
        .await
        .expect("goal transcript")
        .rows;
    let goal_transcript = match goal_items.first().and_then(|i| i.body.as_ref()) {
        Some(v1::transcript_item::Body::Text(seg)) => {
            (seg.text.clone(), seg.author_role, seg.author_label.clone())
        }
        other => panic!("expected owner goal text, got {other:?}"),
    };

    let child1_receipt = b
        .store
        .create_thread(&root_id, "worker", None)
        .await
        .expect("create_thread inheriting parent pin");
    let child1_id = rid(&child1_receipt.result);
    let c1 = child1_id.clone();
    let s1 = until(&b.store, move |s| {
        s.agents.contains_key(&c1) && s.pins.contains_key(&c1)
    })
    .await;
    let child1 = s1.agents[&child1_id].clone();
    let child1_pin = s1.pins[&child1_id].clone();
    assert_eq!(child1.parent_id.as_deref(), Some(root_id.as_str()));

    let child2_receipt = b
        .store
        .create_thread(
            &root_id,
            "lead",
            Some(v1::Ref {
                kind: "pool".into(),
                id: POOL_CLAUDE.into(),
                revision: 0,
                environment_id: ENV_LOCAL.into(),
            }),
        )
        .await
        .expect("create_thread explicit pool");
    let child2_id = rid(&child2_receipt.result);
    let c2 = child2_id.clone();
    let r_id = root_id.clone();
    let s2 = until(&b.store, move |s| {
        s.agents.contains_key(&c2)
            && s.pins.contains_key(&c2)
            && s.agents.get(&r_id).is_some_and(|a| a.child_count == 2)
    })
    .await;
    let child2_pin = s2.pins[&child2_id].clone();
    let root_child_count = s2.agents[&root_id].child_count;

    let out = CreateMissionThreadObs {
        unknown_project: (phase(&unknown), issue_code(&unknown)),
        empty_goal: (phase(&empty_goal), issue_code(&empty_goal)),
        created_phase: phase(&created),
        mission_title: mission.title,
        mission_project: mission.project_id,
        mission_running: mission.counts.map_or(0, |c| c.running),
        root_role: root.role_key,
        root_state: root.state,
        initial_pin_route: initial_pin.route,
        goal_transcript,
        child_accepted: phase(&child1_receipt) != v1::ReceiptPhase::Rejected,
        child_role: child1.role_key,
        child_state: child1.state,
        child_pool: child1_pin.route.map(|r| r.pool_key).unwrap_or_default(),
        child2_accepted: phase(&child2_receipt) != v1::ReceiptPhase::Rejected,
        child2_pool: child2_pin.route.map(|r| r.pool_key).unwrap_or_default(),
        root_child_count,
    };
    b.close();
    out
}

#[tokio::test]
async fn create_mission_and_create_thread_parity() {
    let seen = each_backend!(create_mission_and_thread_scenario);
    assert_eq!(
        seen.unknown_project,
        (v1::ReceiptPhase::Rejected, Some(v1::IssueCode::NotFound))
    );
    assert_eq!(
        seen.empty_goal,
        (
            v1::ReceiptPhase::Rejected,
            Some(v1::IssueCode::InvalidArgument),
        )
    );
    assert_eq!(seen.created_phase, v1::ReceiptPhase::Completed);
    assert_eq!(seen.mission_title, "Wave 2 Parity");
    assert_eq!(seen.mission_project, PROJECT_ATLAS);
    assert_eq!(seen.mission_running, 1);
    assert_eq!(seen.root_role, "coordinator");
    assert_eq!(seen.root_state, Some(v1::AgentState::Running as i32));
    assert_eq!(
        seen.initial_pin_route,
        Some(local_route(HARNESS_CODEX, MODEL_GPT5, POOL_CODEX_ATLAS))
    );
    assert_eq!(
        seen.goal_transcript,
        (
            "Ship Wave 2 parity suite".into(),
            Some(v1::TranscriptSpeakerRole::TranscriptSpeakerOwner as i32),
            Some("Owner".into()),
        )
    );
    assert!(seen.child_accepted);
    assert_eq!(seen.child_role, "worker");
    assert_eq!(seen.child_state, Some(v1::AgentState::Running as i32));
    assert_eq!(seen.child_pool, POOL_CODEX_ATLAS);
    assert!(seen.child2_accepted);
    assert_eq!(seen.child2_pool, POOL_CLAUDE);
    assert_eq!(seen.root_child_count, 2);
}

#[derive(Debug, PartialEq)]
struct SteerObs {
    stale: (v1::ReceiptPhase, Option<v1::IssueCode>),
    inline_phase: v1::ReceiptPhase,
    promote_seeded_phase: v1::ReceiptPhase,
    queue_ids_after_seeded_promote: Vec<String>,
    promote_staged_phase: v1::ReceiptPhase,
    queue_ids_after_staged_promote: Vec<String>,
    steered_owner_texts: Vec<String>,
}

async fn steer_promote_scenario(b: Backend) -> SteerObs {
    b.store
        .open_interest(transcript_interest("tx-coord", THREAD_COORDINATOR));
    until(&b.store, |s| live(s, "tx-coord")).await;

    let stale = b
        .store
        .steer_agent(
            AGENT_COORDINATOR,
            "turn-stale-999",
            v1::SteerMethod::SendNow,
            Some("Should not land".into()),
            None,
        )
        .await
        .expect("stale steer");

    let inline = b
        .store
        .steer_agent(
            AGENT_COORDINATOR,
            "turn-0101",
            v1::SteerMethod::SendNow,
            Some("Focus on offline retry".into()),
            None,
        )
        .await
        .expect("inline steer");

    let promote_seeded = b
        .store
        .steer_agent(
            AGENT_COORDINATOR,
            "turn-0101",
            v1::SteerMethod::SafeRestart,
            None,
            Some("queue-001".into()),
        )
        .await
        .expect("promote queue-001");
    let s1 = until(&b.store, |s| {
        !s.queue.contains_key("queue-001")
            && s.pending.is_empty()
            && s.thread_transcript(THREAD_COORDINATOR).iter().any(|item| {
                matches!(
                    &item.body,
                    Some(v1::transcript_item::Body::Text(seg))
                        if seg.text == "Add a fallback marker test"
                )
            })
    })
    .await;
    let queue_ids_after_seeded_promote: Vec<String> = s1
        .queue_view(THREAD_COORDINATOR)
        .into_iter()
        .map(|q| q.item_id)
        .collect();

    let queued = b
        .store
        .queue_message(THREAD_COORDINATOR, "Promoted staged note")
        .await
        .expect("queue staged note");
    let staged_id = rid(&queued.result);
    let sid = staged_id.clone();
    until(&b.store, move |s| {
        s.queue.contains_key(&sid) && s.pending.is_empty()
    })
    .await;

    let promote_staged = b
        .store
        .steer_agent(
            AGENT_COORDINATOR,
            "turn-0101",
            v1::SteerMethod::SendNow,
            None,
            Some(staged_id.clone()),
        )
        .await
        .expect("promote staged queue item");
    let sid2 = staged_id.clone();
    let s2 = until(&b.store, move |s| {
        !s.queue.contains_key(&sid2)
            && s.pending.is_empty()
            && s.thread_transcript(THREAD_COORDINATOR).iter().any(|item| {
                matches!(
                    &item.body,
                    Some(v1::transcript_item::Body::Text(seg))
                        if seg.text == "Promoted staged note"
                )
            })
    })
    .await;
    let queue_ids_after_staged_promote: Vec<String> = s2
        .queue_view(THREAD_COORDINATOR)
        .into_iter()
        .map(|q| q.item_id)
        .collect();
    let steered_owner_texts: Vec<String> = s2
        .thread_transcript(THREAD_COORDINATOR)
        .into_iter()
        .filter_map(|item| match &item.body {
            Some(v1::transcript_item::Body::Text(seg))
                if seg.author_role
                    == Some(v1::TranscriptSpeakerRole::TranscriptSpeakerOwner as i32) =>
            {
                Some(seg.text.clone())
            }
            _ => None,
        })
        .collect();

    let out = SteerObs {
        stale: (phase(&stale), issue_code(&stale)),
        inline_phase: phase(&inline),
        promote_seeded_phase: phase(&promote_seeded),
        queue_ids_after_seeded_promote,
        promote_staged_phase: phase(&promote_staged),
        queue_ids_after_staged_promote,
        steered_owner_texts,
    };
    b.close();
    out
}

#[tokio::test]
async fn steer_including_promote_item_id_parity() {
    let seen = each_backend!(steer_promote_scenario);
    assert_eq!(
        seen.stale,
        (v1::ReceiptPhase::Rejected, Some(v1::IssueCode::StaleTurn))
    );
    assert_eq!(seen.inline_phase, v1::ReceiptPhase::Accepted);
    assert_eq!(seen.promote_seeded_phase, v1::ReceiptPhase::Accepted);
    assert_eq!(seen.queue_ids_after_seeded_promote, vec!["queue-002"]);
    assert_eq!(seen.promote_staged_phase, v1::ReceiptPhase::Accepted);
    assert_eq!(seen.queue_ids_after_staged_promote, vec!["queue-002"]);
    assert_eq!(
        seen.steered_owner_texts,
        vec![
            "Focus on offline retry",
            "Add a fallback marker test",
            "Promoted staged note",
        ]
    );
}

#[derive(Debug, PartialEq)]
struct QueueEditObs {
    initial_texts: Vec<Option<String>>,
    after_append_texts: Vec<Option<String>>,
    replace_phase: v1::ReceiptPhase,
    after_replace_texts: Vec<Option<String>>,
    move_front_phase: v1::ReceiptPhase,
    after_move_front_texts: Vec<Option<String>>,
    move_end_phase: v1::ReceiptPhase,
    after_move_end_texts: Vec<Option<String>>,
    remove_phase: v1::ReceiptPhase,
    after_remove_texts: Vec<Option<String>>,
}

async fn queue_edit_scenario(b: Backend) -> QueueEditObs {
    let texts = |s: &StoreSnapshot| -> Vec<Option<String>> {
        s.queue_view(THREAD_COORDINATOR)
            .into_iter()
            .map(|e| e.text)
            .collect()
    };
    let initial_texts = texts(&b.store.snapshot());

    let appended = b
        .store
        .queue_message(THREAD_COORDINATOR, "Third queued prompt")
        .await
        .expect("append queue item");
    let third_id = rid(&appended.result);
    let s1 = until(&b.store, |s| {
        s.queue_view(THREAD_COORDINATOR).len() == 3 && s.pending.is_empty()
    })
    .await;
    let after_append_texts = texts(&s1);

    let replace = b
        .store
        .edit_queue(
            "queue-001",
            QueueEdit::Replace("Updated fallback marker test".into()),
        )
        .await
        .expect("replace queue item");
    let s2 = until(&b.store, |s| {
        s.pending.is_empty()
            && s.queue_view(THREAD_COORDINATOR)
                .first()
                .and_then(|e| e.text.as_deref())
                == Some("Updated fallback marker test")
    })
    .await;
    let after_replace_texts = texts(&s2);

    let move_front = b
        .store
        .edit_queue(&third_id, QueueEdit::MoveBefore(Some("queue-001".into())))
        .await
        .expect("move before queue-001");
    let tid = third_id.clone();
    let s3 = until(&b.store, move |s| {
        s.pending.is_empty()
            && s.queue_view(THREAD_COORDINATOR)
                .first()
                .is_some_and(|e| e.item_id == tid)
    })
    .await;
    let after_move_front_texts = texts(&s3);

    let move_end = b
        .store
        .edit_queue(&third_id, QueueEdit::MoveBefore(None))
        .await
        .expect("move to end");
    let tid2 = third_id.clone();
    let s4 = until(&b.store, move |s| {
        s.pending.is_empty()
            && s.queue_view(THREAD_COORDINATOR)
                .last()
                .is_some_and(|e| e.item_id == tid2)
    })
    .await;
    let after_move_end_texts = texts(&s4);

    let remove = b
        .store
        .edit_queue("queue-002", QueueEdit::Remove)
        .await
        .expect("remove queue-002");
    let s5 = until(&b.store, |s| {
        s.pending.is_empty() && !s.queue.contains_key("queue-002")
    })
    .await;
    let after_remove_texts = texts(&s5);

    let out = QueueEditObs {
        initial_texts,
        after_append_texts,
        replace_phase: phase(&replace),
        after_replace_texts,
        move_front_phase: phase(&move_front),
        after_move_front_texts,
        move_end_phase: phase(&move_end),
        after_move_end_texts,
        remove_phase: phase(&remove),
        after_remove_texts,
    };
    b.close();
    out
}

#[tokio::test]
async fn queue_edit_preserves_text_and_moves_parity() {
    let seen = each_backend!(queue_edit_scenario);
    assert_eq!(
        seen.initial_texts,
        vec![
            Some("Add a fallback marker test".into()),
            Some("Summarize Wave 03 when the barrier wakes".into()),
        ]
    );
    assert_eq!(
        seen.after_append_texts,
        vec![
            Some("Add a fallback marker test".into()),
            Some("Summarize Wave 03 when the barrier wakes".into()),
            Some("Third queued prompt".into()),
        ]
    );
    assert_eq!(seen.replace_phase, v1::ReceiptPhase::Completed);
    assert_eq!(
        seen.after_replace_texts,
        vec![
            Some("Updated fallback marker test".into()),
            Some("Summarize Wave 03 when the barrier wakes".into()),
            Some("Third queued prompt".into()),
        ]
    );
    assert_eq!(seen.move_front_phase, v1::ReceiptPhase::Completed);
    assert_eq!(
        seen.after_move_front_texts,
        vec![
            Some("Third queued prompt".into()),
            Some("Updated fallback marker test".into()),
            Some("Summarize Wave 03 when the barrier wakes".into()),
        ]
    );
    assert_eq!(seen.move_end_phase, v1::ReceiptPhase::Completed);
    assert_eq!(
        seen.after_move_end_texts,
        vec![
            Some("Updated fallback marker test".into()),
            Some("Summarize Wave 03 when the barrier wakes".into()),
            Some("Third queued prompt".into()),
        ]
    );
    assert_eq!(seen.remove_phase, v1::ReceiptPhase::Completed);
    assert_eq!(
        seen.after_remove_texts,
        vec![
            Some("Updated fallback marker test".into()),
            Some("Third queued prompt".into()),
        ]
    );
}

#[derive(Debug, PartialEq)]
struct LiveUiCommandsObs {
    restart_phase: v1::ReceiptPhase,
    restart_state: Option<i32>,
    restart_marker_label: Option<String>,
    watcher_disabled_state: Option<i32>,
    watcher_enabled_state: Option<i32>,
    pause_phase_and_rev_bump: (v1::ReceiptPhase, Option<i32>, bool),
    resume_tree_phase_and_rev_bump: (v1::ReceiptPhase, Option<i32>, bool),
    stop_all: (v1::ReceiptPhase, u64, usize),
    resume_agent: (v1::ReceiptPhase, Option<i32>),
    resume_running_blocked: (v1::ReceiptPhase, Option<v1::IssueCode>),
    watch_pr_true: (v1::ReceiptPhase, bool),
    watch_pr_false: (v1::ReceiptPhase, bool, Option<i32>),
    approve_pr_wrong_sha: (v1::ReceiptPhase, Option<v1::IssueCode>),
    approve_pr_ok: (v1::ReceiptPhase, Option<String>),
    run_ready_first: (v1::ReceiptPhase, u64, u64),
    run_ready_repeat: (v1::ReceiptPhase, u64),
    reactivate_disconnected: (v1::ReceiptPhase, Option<v1::IssueCode>),
    connect_account: (v1::ReceiptPhase, Option<i32>, Option<i32>, bool),
    failback_phase: v1::ReceiptPhase,
    failback_pin: (u64, String),
    failback_handoff: (Option<i32>, Option<i32>, String, String, u64),
}

async fn zero_stub_live_ui_commands_scenario(b: Backend) -> LiveUiCommandsObs {
    b.store
        .open_interest(transcript_interest("tx-client", "thread-client"));
    b.store
        .open_interest(transcript_interest("tx-map", THREAD_MAP_VIEW));
    until(&b.store, |s| live(s, "tx-client") && live(s, "tx-map")).await;

    // 1. restart_agent
    let restart = b
        .store
        .restart_agent(AGENT_CLIENT, v1::ContextPolicy::Compact)
        .await
        .expect("restart_agent");
    let s_restart = until(&b.store, |s| {
        s.agents
            .get(AGENT_CLIENT)
            .is_some_and(|a| a.state == Some(v1::AgentState::Running as i32))
            && s.thread_transcript("thread-client").iter().any(|item| {
                matches!(
                    &item.body,
                    Some(v1::transcript_item::Body::Marker(m)) if m.label == "restarted:compact"
                )
            })
    })
    .await;
    let restart_marker_label = s_restart
        .thread_transcript("thread-client")
        .into_iter()
        .find_map(|item| match &item.body {
            Some(v1::transcript_item::Body::Marker(m)) => Some(m.label.clone()),
            _ => None,
        });

    // 2. set_watcher disable + enable flipping linked agent state
    let w_dis = b
        .store
        .set_watcher(AGENT_PR_WATCH, v1::WatcherAction::Disable)
        .await
        .expect("disable watcher");
    assert_eq!(phase(&w_dis), v1::ReceiptPhase::Completed);
    let s_wdis = until(&b.store, |s| {
        s.agents
            .get(AGENT_PR_WATCH)
            .is_some_and(|a| a.state == Some(v1::AgentState::Stopped as i32))
    })
    .await;
    let watcher_disabled_state = s_wdis.agents[AGENT_PR_WATCH].state;

    let w_en = b
        .store
        .set_watcher("watcher-prs", v1::WatcherAction::Enable)
        .await
        .expect("enable watcher");
    assert_eq!(phase(&w_en), v1::ReceiptPhase::Completed);
    let s_wen = until(&b.store, |s| {
        s.agents
            .get(AGENT_PR_WATCH)
            .is_some_and(|a| a.state == Some(v1::AgentState::Waiting as i32))
    })
    .await;
    let watcher_enabled_state = s_wen.agents[AGENT_PR_WATCH].state;

    // 3. pause_tree + resume_tree with real mission revision
    let rev_before = b.store.snapshot().missions[MISSION_SEARCH]
        .r#ref
        .as_ref()
        .expect("mission ref")
        .revision;
    let paused = b
        .store
        .pause_tree(MISSION_SEARCH)
        .await
        .expect("pause_tree");
    let s_paused = until(&b.store, move |s| {
        s.missions.get(MISSION_SEARCH).is_some_and(|m| {
            m.pause_phase == Some(v1::PausePhase::Paused as i32)
                && m.r#ref.as_ref().is_some_and(|r| r.revision > rev_before)
        })
    })
    .await;
    let rev_paused = s_paused.missions[MISSION_SEARCH]
        .r#ref
        .as_ref()
        .expect("paused ref")
        .revision;
    let resumed_tree = b
        .store
        .resume_tree(MISSION_SEARCH)
        .await
        .expect("resume_tree");
    let s_resumed_tree = until(&b.store, move |s| {
        s.missions.get(MISSION_SEARCH).is_some_and(|m| {
            m.pause_phase == Some(v1::PausePhase::Live as i32)
                && m.r#ref.as_ref().is_some_and(|r| r.revision > rev_paused)
        })
    })
    .await;
    let rev_resumed = s_resumed_tree.missions[MISSION_SEARCH]
        .r#ref
        .as_ref()
        .expect("resumed ref")
        .revision;

    // 4. stop_all + 5. resume_agent
    let stopped_all = b.store.stop_all(MISSION_SEARCH).await.expect("stop_all");
    let sr_rows = b
        .client
        .list_subtree(v1::ListSubtreeRequest {
            window: window(20, ""),
            root_id: "agent-sr-root".into(),
            min_depth: 0,
            max_depth: 0,
        })
        .await
        .expect("sr subtree")
        .rows;
    let sr_stopped_count = sr_rows
        .iter()
        .filter(|a| a.state == Some(v1::AgentState::Stopped as i32))
        .count();

    let resumed_agent = b
        .store
        .resume_agent("agent-sr-1")
        .await
        .expect("resume_agent");
    let sr1_state = b
        .client
        .list_subtree(v1::ListSubtreeRequest {
            window: window(20, ""),
            root_id: "agent-sr-root".into(),
            min_depth: 0,
            max_depth: 0,
        })
        .await
        .expect("sr subtree after resume")
        .rows
        .into_iter()
        .find(|a| rid(&a.r#ref) == "agent-sr-1")
        .and_then(|a| a.state);
    let resume_running_blocked = b
        .store
        .resume_agent("agent-sr-1")
        .await
        .expect("resume running agent");

    // 6. watch_pr true/false + 7. approve_pr
    let wp_true = b.store.watch_pr(PR_248, true).await.expect("watch_pr true");
    let s_wpt = until(&b.store, |s| s.prs.get(PR_248).is_some_and(|p| p.watched)).await;
    let pr_watched_true = s_wpt.prs[PR_248].watched;

    let wp_false = b
        .store
        .watch_pr(PR_248, false)
        .await
        .expect("watch_pr false");
    let s_wpf = until(&b.store, |s| {
        s.prs.get(PR_248).is_some_and(|p| !p.watched)
            && s.agents
                .get(AGENT_PR_WATCH)
                .is_some_and(|a| a.state == Some(v1::AgentState::Stopped as i32))
    })
    .await;
    let pr_watched_false = s_wpf.prs[PR_248].watched;
    let pr_watch_after_unwatch = s_wpf.agents[AGENT_PR_WATCH].state;

    let bad_approve = b
        .store
        .approve_pr(PR_248, "deadbeef")
        .await
        .expect("approve wrong sha");
    let ok_approve = b
        .store
        .approve_pr(PR_248, HEAD_248)
        .await
        .expect("approve head sha");
    let s_app = until(&b.store, |s| {
        s.prs
            .get(PR_248)
            .and_then(|p| p.approved_head_sha.as_deref())
            == Some(HEAD_248)
    })
    .await;
    let approved_sha = s_app.prs[PR_248].approved_head_sha.clone();

    // 8. run_ready with staged NodeRevisionPrecondition selection
    let node_rev_before = b.store.snapshot().plan_nodes[NODE_REFRESH_INTERVAL].revision;
    let rr1 = b
        .store
        .run_ready(MISSION_LIVE, vec![NODE_REFRESH_INTERVAL.into()])
        .await
        .expect("run_ready first");
    let s_rr = until(&b.store, move |s| {
        s.plan_nodes
            .get(NODE_REFRESH_INTERVAL)
            .is_some_and(|n| n.revision > node_rev_before)
    })
    .await;
    let node_rev_after = s_rr.plan_nodes[NODE_REFRESH_INTERVAL].revision;
    let rr2 = b
        .store
        .run_ready(MISSION_LIVE, vec![NODE_REFRESH_INTERVAL.into()])
        .await
        .expect("run_ready repeat");

    // 9. connect_account vs set_account_status(Active) on Disconnected account
    let disc = b
        .store
        .set_account_status(
            HARNESS_CLAUDE,
            ACCOUNT_CLAUDE_MAX,
            v1::AccountLifecycleStatus::AccountStatusDisconnected,
            v1::AccountDrainPolicy::AccountDrainKeepPins,
        )
        .await
        .expect("disconnect claude-max");
    assert_eq!(phase(&disc), v1::ReceiptPhase::Completed);
    until(&b.store, |s| {
        s.accounts.get(ACCOUNT_CLAUDE_MAX).is_some_and(|a| {
            a.status == Some(v1::AccountLifecycleStatus::AccountStatusDisconnected as i32)
        })
    })
    .await;
    let reactivate_blocked = b
        .store
        .set_account_status(
            HARNESS_CLAUDE,
            ACCOUNT_CLAUDE_MAX,
            v1::AccountLifecycleStatus::AccountStatusActive,
            v1::AccountDrainPolicy::AccountDrainKeepPins,
        )
        .await
        .expect("reactivate disconnected must be GateBlocked");
    let reconnected = b
        .store
        .connect_account(HARNESS_CLAUDE, ACCOUNT_CLAUDE_MAX, Some(POOL_CLAUDE))
        .await
        .expect("connect_account");
    let s_reconn = until(&b.store, |s| {
        s.accounts.get(ACCOUNT_CLAUDE_MAX).is_some_and(|a| {
            a.status == Some(v1::AccountLifecycleStatus::AccountStatusActive as i32)
        })
    })
    .await;
    let reconnected_acct = &s_reconn.accounts[ACCOUNT_CLAUDE_MAX];
    let reconnected_status = reconnected_acct.status;
    let reconnected_health = reconnected_acct.health;
    let reconnected_measured_absent = reconnected_acct.measured_at.is_none();

    // 10. failback emitting Handoff(Failback); it takes the first account in sign-in order, so Studio goes first.
    b.recover_studio_quota().await;
    let order = ["codex-studio", "codex-north", "codex-team"];
    let reordered = reorder_sources(&b, HARNESS_CODEX, &order).await;
    let reordered = reordered.expect("reorder").phase;
    assert_eq!(reordered, v1::ReceiptPhase::Completed);
    let fb = b.store.failback(AGENT_MAP_VIEW, 2).await.expect("failback");
    let s_fb = until(&b.store, |s| {
        s.pins
            .get(AGENT_MAP_VIEW)
            .is_some_and(|p| p.generation == 3)
            && s.latest_handoff(THREAD_MAP_VIEW)
                .is_some_and(|h| h.pin_generation == 3)
    })
    .await;
    let fb_pin = &s_fb.pins[AGENT_MAP_VIEW];
    let fb_ho = s_fb
        .latest_handoff(THREAD_MAP_VIEW)
        .expect("failback handoff");

    let out = LiveUiCommandsObs {
        restart_phase: phase(&restart),
        restart_state: s_restart.agents[AGENT_CLIENT].state,
        restart_marker_label,
        watcher_disabled_state,
        watcher_enabled_state,
        pause_phase_and_rev_bump: (
            phase(&paused),
            s_paused.missions[MISSION_SEARCH].pause_phase,
            rev_paused > rev_before,
        ),
        resume_tree_phase_and_rev_bump: (
            phase(&resumed_tree),
            s_resumed_tree.missions[MISSION_SEARCH].pause_phase,
            rev_resumed > rev_paused,
        ),
        stop_all: (phase(&stopped_all), stopped_all.revision, sr_stopped_count),
        resume_agent: (phase(&resumed_agent), sr1_state),
        resume_running_blocked: (
            phase(&resume_running_blocked),
            issue_code(&resume_running_blocked),
        ),
        watch_pr_true: (phase(&wp_true), pr_watched_true),
        watch_pr_false: (phase(&wp_false), pr_watched_false, pr_watch_after_unwatch),
        approve_pr_wrong_sha: (phase(&bad_approve), issue_code(&bad_approve)),
        approve_pr_ok: (phase(&ok_approve), approved_sha),
        run_ready_first: (phase(&rr1), rr1.revision, node_rev_after - node_rev_before),
        run_ready_repeat: (phase(&rr2), rr2.revision),
        reactivate_disconnected: (phase(&reactivate_blocked), issue_code(&reactivate_blocked)),
        connect_account: (
            phase(&reconnected),
            reconnected_status,
            reconnected_health,
            reconnected_measured_absent,
        ),
        failback_phase: phase(&fb),
        failback_pin: (fb_pin.generation, fb_pin.account_key.clone()),
        failback_handoff: (
            fb_ho.reason,
            fb_ho.cache_impact,
            fb_ho.from_account_key.clone(),
            fb_ho.to_account_key.clone(),
            fb_ho.pin_generation,
        ),
    };
    b.close();
    out
}

#[tokio::test]
async fn zero_stub_live_ui_commands_parity() {
    let seen = each_backend!(zero_stub_live_ui_commands_scenario);
    assert_eq!(seen.restart_phase, v1::ReceiptPhase::Accepted);
    assert_eq!(seen.restart_state, Some(v1::AgentState::Running as i32));
    assert_eq!(
        seen.restart_marker_label.as_deref(),
        Some("restarted:compact")
    );
    assert_eq!(
        seen.watcher_disabled_state,
        Some(v1::AgentState::Stopped as i32)
    );
    assert_eq!(
        seen.watcher_enabled_state,
        Some(v1::AgentState::Waiting as i32)
    );
    assert_eq!(
        seen.pause_phase_and_rev_bump,
        (
            v1::ReceiptPhase::Completed,
            Some(v1::PausePhase::Paused as i32),
            true,
        )
    );
    assert_eq!(
        seen.resume_tree_phase_and_rev_bump,
        (
            v1::ReceiptPhase::Completed,
            Some(v1::PausePhase::Live as i32),
            true,
        )
    );
    assert_eq!(seen.stop_all, (v1::ReceiptPhase::Completed, 5, 5));
    assert_eq!(
        seen.resume_agent,
        (
            v1::ReceiptPhase::Accepted,
            Some(v1::AgentState::Running as i32),
        )
    );
    assert_eq!(
        seen.resume_running_blocked,
        (v1::ReceiptPhase::Rejected, Some(v1::IssueCode::GateBlocked))
    );
    assert_eq!(seen.watch_pr_true, (v1::ReceiptPhase::Completed, true));
    assert_eq!(
        seen.watch_pr_false,
        (
            v1::ReceiptPhase::Completed,
            false,
            Some(v1::AgentState::Stopped as i32),
        )
    );
    assert_eq!(
        seen.approve_pr_wrong_sha,
        (
            v1::ReceiptPhase::Rejected,
            Some(v1::IssueCode::RevisionConflict),
        )
    );
    assert_eq!(
        seen.approve_pr_ok,
        (v1::ReceiptPhase::Completed, Some(HEAD_248.into()))
    );
    assert_eq!(seen.run_ready_first, (v1::ReceiptPhase::Accepted, 1, 1));
    assert_eq!(seen.run_ready_repeat, (v1::ReceiptPhase::Accepted, 0));
    assert_eq!(
        seen.reactivate_disconnected,
        (v1::ReceiptPhase::Rejected, Some(v1::IssueCode::GateBlocked))
    );
    assert_eq!(
        seen.connect_account,
        (
            v1::ReceiptPhase::Completed,
            Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
            Some(v1::AccountHealth::Unknown as i32),
            true,
        )
    );
    assert_eq!(seen.failback_phase, v1::ReceiptPhase::Completed);
    assert_eq!(seen.failback_pin, (3, ACCOUNT_CODEX_STUDIO.into()));
    assert_eq!(
        seen.failback_handoff,
        (
            Some(v1::HandoffReason::Failback as i32),
            Some(v1::CacheImpact::Partial as i32),
            ACCOUNT_NORTH.into(),
            ACCOUNT_CODEX_STUDIO.into(),
            3,
        )
    );
}

type RouteStateObs = (
    Option<(String, u64)>,
    Option<i32>,
    Option<String>,
    usize,
    Option<String>,
    bool,
);
type RequestSourceObs = (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);
type CapabilityRowObs = (String, Option<i32>, String);
type HarnessCapabilitiesObs = (String, Vec<CapabilityRowObs>);
type UsageSampleObs = (String, String, u64, u64, u64, Option<u64>);

#[derive(Debug, PartialEq)]
struct SnapshotProjectionObs {
    plan_edges: Vec<(String, String, String)>,
    plan_node_titles: Vec<(String, Option<String>)>,
    quotas: Vec<(String, String, u32)>,
    route_events: Vec<(String, u64, Option<i32>, String)>,
    map_view_route_state: RouteStateObs,
    studio_routes: Vec<(Option<i32>, String, bool)>,
    studio_preferred: Option<String>,
    approval_previews: (Option<String>, Option<String>),
    request_sources: Vec<RequestSourceObs>,
    map_view_speaker_roles: Vec<(Option<i32>, Option<String>)>,
    capabilities: Vec<HarnessCapabilitiesObs>,
    usage_samples: Vec<UsageSampleObs>,
    delegation_efficiency: DelegationEfficiency,
}

async fn snapshot_projection_scenario(b: Backend) -> SnapshotProjectionObs {
    b.store
        .open_interest(transcript_interest("tx-proj-map", THREAD_MAP_VIEW));
    let s = until(&b.store, |s| live(s, "tx-proj-map")).await;

    let mut plan_edges: Vec<(String, String, String)> = s
        .plan_edges
        .values()
        .map(|e| {
            (
                e.prerequisite_id.clone(),
                e.dependent_id.clone(),
                e.required_output.clone(),
            )
        })
        .collect();
    plan_edges.sort();

    let plan_node_titles: Vec<(String, Option<String>)> = s
        .plan_nodes
        .iter()
        .map(|(id, n)| (id.clone(), n.title.clone()))
        .collect();

    let mut quotas: Vec<(String, String, u32)> = s
        .quotas
        .values()
        .map(|q| {
            (
                q.account_key.clone(),
                q.window_key.clone(),
                (q.used_fraction * 100.0).round() as u32,
            )
        })
        .collect();
    quotas.sort();

    let mut route_events: Vec<(String, u64, Option<i32>, String)> = s
        .route_events
        .values()
        .map(|e| {
            (
                e.agent_id.clone(),
                e.pin_generation,
                e.kind,
                e.to_account_key.clone(),
            )
        })
        .collect();
    route_events.sort();

    let rs = s.agent_route_state(AGENT_MAP_VIEW);
    let map_view_route_state = (
        rs.pin.map(|p| (p.account_key.clone(), p.generation)),
        rs.latest_event.and_then(|e| e.kind),
        rs.account.map(|a| a.label.clone()),
        rs.quotas.len(),
        rs.effective_policy.map(|p| rid(&p.r#ref)),
        rs.can_failback,
    );

    let studio_routes: Vec<(Option<i32>, String, bool)> = s
        .environment_routes(ENV_STUDIO)
        .into_iter()
        .map(|r| (r.kind, r.address.clone(), r.preferred))
        .collect();
    let studio_preferred = s.preferred_route(ENV_STUDIO).map(|r| r.address.clone());

    let approval_req = &s.requests[REQUEST_SNAPSHOTS];
    let approval_previews = match approval_req.body.as_ref() {
        Some(v1::owner_request::Body::Approval(body)) => {
            (body.command_preview.clone(), body.payload_preview.clone())
        }
        other => panic!("expected approval body, got {other:?}"),
    };

    let request_sources: Vec<_> = s
        .open_requests()
        .into_iter()
        .map(|req| {
            let src = s.needs_you_source(req);
            (
                rid(&req.r#ref),
                src.mission_id.map(str::to_owned),
                src.mission_title.map(str::to_owned),
                src.agent_title.map(str::to_owned),
                src.agent_role.map(str::to_owned),
            )
        })
        .collect();

    let map_view_speaker_roles: Vec<(Option<i32>, Option<String>)> = s
        .thread_transcript(THREAD_MAP_VIEW)
        .into_iter()
        .filter_map(|item| match &item.body {
            Some(v1::transcript_item::Body::Text(seg)) => {
                Some((seg.author_role, seg.author_label.clone()))
            }
            _ => None,
        })
        .collect();

    let mut capabilities = Vec::new();
    for harness_key in [
        HARNESS_CLAUDE,
        HARNESS_CODEX,
        HARNESS_OPENCODE,
        HARNESS_ANTIGRAVITY,
        HARNESS_LOCAL_V1,
        "lab-runner",
        "cursor",
        "pi",
    ] {
        let mut caps: Vec<(String, Option<i32>, String)> = b
            .client
            .list_capabilities(v1::ListCapabilitiesRequest {
                window: window(20, ""),
                harness_key: harness_key.into(),
                ..Default::default()
            })
            .await
            .expect("list capabilities")
            .rows
            .into_iter()
            .map(|c| (c.key, c.support, c.reason))
            .collect();
        caps.sort_by(|a, b| a.0.cmp(&b.0));
        capabilities.push((harness_key.to_owned(), caps));
    }

    let usage_samples: Vec<(String, String, u64, u64, u64, Option<u64>)> = s
        .usage_samples
        .iter()
        .map(|(id, u)| {
            (
                id.clone(),
                u.agent_id.clone(),
                u.input_tokens,
                u.output_tokens,
                u.cached_tokens,
                u.cost_micros,
            )
        })
        .collect();
    let delegation_efficiency = s.delegation_efficiency();

    let out = SnapshotProjectionObs {
        plan_edges,
        plan_node_titles,
        quotas,
        route_events,
        map_view_route_state,
        studio_routes,
        studio_preferred,
        approval_previews,
        request_sources,
        map_view_speaker_roles,
        capabilities,
        usage_samples,
        delegation_efficiency,
    };
    b.close();
    out
}

#[tokio::test]
async fn snapshot_projection_no_fabrication_and_low_memory_parity() {
    assert_eq!(
        StoreSnapshot::default().delegation_efficiency(),
        DelegationEfficiency::default(),
        "empty snapshot must fabricate zero efficiency metrics"
    );
    let seen = each_backend!(snapshot_projection_scenario);
    assert_eq!(seen.plan_edges.len(), 6);
    assert_eq!(seen.plan_node_titles.len(), 7);
    assert!(
        seen.plan_node_titles
            .iter()
            .all(|(_, title)| title.as_deref().is_some_and(|t| !t.is_empty()))
    );
    assert_eq!(seen.quotas.len(), 5);
    assert_eq!(seen.route_events.len(), 2);
    assert_eq!(
        seen.map_view_route_state,
        (
            Some((ACCOUNT_NORTH.into(), 2)),
            Some(v1::RouteEventKind::Rollover as i32),
            Some("North".into()),
            1,
            Some(POLICY_CODEX_POOL.into()),
            true,
        )
    );
    assert_eq!(seen.studio_routes.len(), 4);
    assert_eq!(
        seen.studio_preferred.as_deref(),
        Some("grpc://10.0.0.12:50051")
    );
    assert_eq!(
        seen.approval_previews,
        (
            Some("akort-tool map.snapshot --viewport active --format png".into()),
            Some("{\"lane\":\"node-map-view\",\"include_cluster_bounds\":true}".into()),
        )
    );
    assert_eq!(seen.request_sources.len(), 2);
    assert_eq!(
        seen.request_sources[0],
        (
            REQUEST_REFRESH.into(),
            Some(MISSION_LIVE.into()),
            Some("Live courier tracking".into()),
            Some("Location stream".into()),
            Some("lead".into()),
        )
    );
    assert_eq!(seen.map_view_speaker_roles.len(), 4);
    assert_eq!(
        seen.map_view_speaker_roles[0],
        (
            Some(v1::TranscriptSpeakerRole::TranscriptSpeakerCoordinator as i32),
            Some("Coordinator".into()),
        )
    );
    assert_eq!(
        seen.map_view_speaker_roles[1],
        (
            Some(v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32),
            Some("Map view".into()),
        )
    );
    for (harness, caps) in &seen.capabilities {
        assert_eq!(caps.len(), 9, "{harness} must expose 9 capabilities");
        let low_mem = caps
            .iter()
            .find(|(k, _, _)| k == "low_memory")
            .expect("low_memory column");
        assert!(
            !low_mem.2.is_empty(),
            "{harness} low_memory must explain support reason"
        );
    }
    assert_eq!(seen.usage_samples.len(), 6);
    let eff = seen.delegation_efficiency;
    assert_eq!(eff.actual_total_tokens, 1_240_000);
    assert_eq!(eff.actual_input_tokens, 60_000);
    assert_eq!(eff.actual_cached_tokens, 1_070_000);
    assert_eq!(eff.actual_cost_micros, 8_420_000);
    assert_eq!(eff.active_agent_count, 6);
    assert!(eff.input_token_savings_pct > 0);
    assert!(eff.estimated_single_thread_tokens > eff.actual_total_tokens);
    assert!(eff.estimated_single_thread_cost_micros > eff.actual_cost_micros);
    assert_eq!(eff.planned_lane_count, 5);
    assert_eq!(eff.planned_reviewed_count, 3);
    assert_eq!(eff.planned_first_pass_count, 1);
    assert_eq!(eff.adhoc_lane_count, 1);
    assert_eq!(eff.adhoc_reviewed_count, 0);
    assert_eq!(eff.adhoc_first_pass_count, 0);
    assert_eq!(eff.adhoc_first_pass_pct, 0);
    assert!(eff.has_cost_data);
    assert_eq!(eff.priced_sample_count, 6);
    assert_eq!(eff.total_sample_count, 6);
    assert!(eff.all_samples_priced);
    assert!(eff.usage_pages_complete);
    assert_eq!(eff.resolved_spec_decisions, 0);
    assert_eq!(eff.open_spec_decisions, 1);
    assert_eq!(eff.precode_spec_catches, 0);
    assert_eq!(eff.delta_review_saves, 0);
    assert_eq!(eff.file_lock_collisions, 0);
}

#[derive(Debug, PartialEq)]
struct NextTurnFenceObs {
    rollover_deferred_phase: v1::ReceiptPhase,
    rollover_after_boundary_pin: (String, u64),
    rollover_settled_store: (v1::ReceiptPhase, Option<v1::IssueCode>),
    rollover_settled_lookup: (v1::ReceiptPhase, Option<v1::IssueCode>),
    lost_target_deferred_phase: v1::ReceiptPhase,
    lost_target_after_boundary_pin: (String, u64),
    lost_target_settled_store: (v1::ReceiptPhase, Option<v1::IssueCode>),
    lost_target_settled_lookup: (v1::ReceiptPhase, Option<v1::IssueCode>),
    lost_target_follow_up_phase: v1::ReceiptPhase,
    lost_target_follow_up_pin: (String, u64),
    apply_deferred_phase: v1::ReceiptPhase,
    apply_settled_store: (v1::ReceiptPhase, u64, bool),
    apply_settled_lookup: (v1::ReceiptPhase, u64, bool),
    apply_after_boundary_pin: (String, u64),
}

async fn lookup_receipt_by_id(b: &Backend, id: &str) -> v1::Receipt {
    match b
        .client
        .get_receipt(v1::ReceiptQuery {
            environment_id: ENV_LOCAL.into(),
            device_id: common::DEVICE.into(),
            client_request_id: id.into(),
        })
        .await
        .expect("get_receipt")
        .lookup
    {
        Some(v1::receipt_lookup::Lookup::Receipt(r)) => r,
        other => panic!("expected receipt for {id}, got {other:?}"),
    }
}

async fn next_turn_fence_scenario(b: Backend) -> NextTurnFenceObs {
    let claude = local_route(HARNESS_CLAUDE, MODEL_CLAUDE_OPUS, POOL_CLAUDE);

    // (a) Quota rollover between NextTurn acceptance and turn_boundary discards stale pending_route and resolves receipt.
    let rollover_deferred = b
        .store
        .set_agent_route(
            AGENT_EVENTS,
            claude.clone(),
            v1::ContextPolicy::Compact,
            v1::RouteApplyTiming::NextTurn,
            Some(ACCOUNT_CLAUDE_TEAM.into()),
        )
        .await
        .expect("queue next-turn on events");
    let rollover_cid = rollover_deferred.client_request_id.clone();
    b.macro_quota_exhausted(AGENT_EVENTS, ACCOUNT_NORTH).await;
    until(&b.store, |s| {
        s.pins
            .get(AGENT_EVENTS)
            .is_some_and(|p| p.generation == 2 && p.account_key == ACCOUNT_CODEX_TEAM)
    })
    .await;
    b.turn_boundary(AGENT_EVENTS).await;
    let cid_wait = rollover_cid.clone();
    let s_after_rollover = until(&b.store, move |s| {
        s.receipts
            .get(&cid_wait)
            .is_some_and(|r| phase(r) == v1::ReceiptPhase::Rejected)
    })
    .await;
    let rollover_pin = &s_after_rollover.pins[AGENT_EVENTS];
    let rollover_after_boundary_pin = (rollover_pin.account_key.clone(), rollover_pin.generation);
    let rollover_store_r = &s_after_rollover.receipts[&rollover_cid];
    let rollover_lookup_r = lookup_receipt_by_id(&b, &rollover_cid).await;

    // (b) Target account disconnected before turn_boundary discards pending_route and resolves receipt with GateBlocked.
    let lost_target_deferred = b
        .store
        .set_agent_route(
            "agent-w007",
            claude.clone(),
            v1::ContextPolicy::Compact,
            v1::RouteApplyTiming::NextTurn,
            Some(ACCOUNT_CLAUDE_MAX.into()),
        )
        .await
        .expect("queue next-turn on agent-w007");
    let lost_cid = lost_target_deferred.client_request_id.clone();
    let disc = b
        .store
        .set_account_status(
            HARNESS_CLAUDE,
            ACCOUNT_CLAUDE_MAX,
            v1::AccountLifecycleStatus::AccountStatusDisconnected,
            v1::AccountDrainPolicy::AccountDrainKeepPins,
        )
        .await
        .expect("disconnect target account");
    assert_eq!(phase(&disc), v1::ReceiptPhase::Completed);
    until(&b.store, |s| {
        s.accounts.get(ACCOUNT_CLAUDE_MAX).is_some_and(|a| {
            a.status == Some(v1::AccountLifecycleStatus::AccountStatusDisconnected as i32)
        })
    })
    .await;
    b.turn_boundary("agent-w007").await;
    let lost_wait = lost_cid.clone();
    let s_after_lost = until(&b.store, move |s| {
        s.receipts
            .get(&lost_wait)
            .is_some_and(|r| phase(r) == v1::ReceiptPhase::Rejected)
    })
    .await;
    let lost_pin = &s_after_lost.pins["agent-w007"];
    let lost_target_after_boundary_pin = (lost_pin.account_key.clone(), lost_pin.generation);
    let lost_store_r = &s_after_lost.receipts[&lost_cid];
    let lost_lookup_r = lookup_receipt_by_id(&b, &lost_cid).await;

    // Follow-up immediate switch still succeeds at the original generation, confirming no stuck pending state.
    let follow_up = b
        .store
        .set_agent_route(
            "agent-w007",
            claude.clone(),
            v1::ContextPolicy::Keep,
            v1::RouteApplyTiming::Immediate,
            Some(ACCOUNT_CLAUDE_TEAM.into()),
        )
        .await
        .expect("follow-up immediate switch");
    let s_follow = until(&b.store, |s| {
        s.pins
            .get("agent-w007")
            .is_some_and(|p| p.generation == 2 && p.account_key == ACCOUNT_CLAUDE_TEAM)
    })
    .await;
    let fp = &s_follow.pins["agent-w007"];

    // (c) Clean NextTurn application at turn_boundary resolves original command_id receipt to Completed.
    let apply_deferred = b
        .store
        .set_agent_route(
            "agent-w008",
            claude,
            v1::ContextPolicy::Compact,
            v1::RouteApplyTiming::NextTurn,
            Some(ACCOUNT_CLAUDE_TEAM.into()),
        )
        .await
        .expect("queue next-turn apply on agent-w008");
    let apply_cid = apply_deferred.client_request_id.clone();
    b.turn_boundary("agent-w008").await;
    let apply_wait = apply_cid.clone();
    let s_after_apply = until(&b.store, move |s| {
        s.pins
            .get("agent-w008")
            .is_some_and(|p| p.generation == 2 && p.account_key == ACCOUNT_CLAUDE_TEAM)
            && s.receipts
                .get(&apply_wait)
                .is_some_and(|r| phase(r) == v1::ReceiptPhase::Completed)
    })
    .await;
    let apply_pin = &s_after_apply.pins["agent-w008"];
    let apply_store_r = &s_after_apply.receipts[&apply_cid];
    let apply_lookup_r = lookup_receipt_by_id(&b, &apply_cid).await;

    let out = NextTurnFenceObs {
        rollover_deferred_phase: phase(&rollover_deferred),
        rollover_after_boundary_pin,
        rollover_settled_store: (phase(rollover_store_r), issue_code(rollover_store_r)),
        rollover_settled_lookup: (phase(&rollover_lookup_r), issue_code(&rollover_lookup_r)),
        lost_target_deferred_phase: phase(&lost_target_deferred),
        lost_target_after_boundary_pin,
        lost_target_settled_store: (phase(lost_store_r), issue_code(lost_store_r)),
        lost_target_settled_lookup: (phase(&lost_lookup_r), issue_code(&lost_lookup_r)),
        lost_target_follow_up_phase: phase(&follow_up),
        lost_target_follow_up_pin: (fp.account_key.clone(), fp.generation),
        apply_deferred_phase: phase(&apply_deferred),
        apply_settled_store: (
            phase(apply_store_r),
            apply_store_r.revision,
            apply_store_r.result.is_some(),
        ),
        apply_settled_lookup: (
            phase(&apply_lookup_r),
            apply_lookup_r.revision,
            apply_lookup_r.result.is_some(),
        ),
        apply_after_boundary_pin: (apply_pin.account_key.clone(), apply_pin.generation),
    };
    b.close();
    out
}

#[tokio::test]
async fn next_turn_route_switch_generation_fence_and_lost_target_parity() {
    let seen = each_backend!(next_turn_fence_scenario);
    assert_eq!(seen.rollover_deferred_phase, v1::ReceiptPhase::Accepted);
    assert_eq!(
        seen.rollover_after_boundary_pin,
        (ACCOUNT_CODEX_TEAM.into(), 2)
    );
    assert_eq!(
        seen.rollover_settled_store,
        (
            v1::ReceiptPhase::Rejected,
            Some(v1::IssueCode::RevisionConflict),
        )
    );
    assert_eq!(seen.rollover_settled_lookup, seen.rollover_settled_store);
    assert_eq!(seen.lost_target_deferred_phase, v1::ReceiptPhase::Accepted);
    assert_eq!(
        seen.lost_target_after_boundary_pin,
        (ACCOUNT_CODEX_TEAM.into(), 1)
    );
    assert_eq!(
        seen.lost_target_settled_store,
        (v1::ReceiptPhase::Rejected, Some(v1::IssueCode::GateBlocked))
    );
    assert_eq!(
        seen.lost_target_settled_lookup,
        seen.lost_target_settled_store
    );
    assert_eq!(
        seen.lost_target_follow_up_phase,
        v1::ReceiptPhase::Completed
    );
    assert_eq!(
        seen.lost_target_follow_up_pin,
        (ACCOUNT_CLAUDE_TEAM.into(), 2)
    );
    assert_eq!(seen.apply_deferred_phase, v1::ReceiptPhase::Accepted);
    assert_eq!(
        seen.apply_settled_store,
        (v1::ReceiptPhase::Completed, 2, true)
    );
    assert_eq!(seen.apply_settled_lookup, seen.apply_settled_store);
    assert_eq!(
        seen.apply_after_boundary_pin,
        (ACCOUNT_CLAUDE_TEAM.into(), 2)
    );
}

#[derive(Debug, PartialEq)]
struct DrainForceMigrateObs {
    unsettled_reject: (v1::ReceiptPhase, Option<v1::IssueCode>, Option<u64>),
    north_still_active: Option<i32>,
    migrate_phase: v1::ReceiptPhase,
    claude_team_status: (Option<i32>, Option<i32>, usize),
    coordinator_pin: (String, u64),
    location_pin: (String, u64),
    coordinator_handoff: (Option<i32>, u64, bool),
    coordinator_route_event_kind: Option<i32>,
}

async fn draining_force_migrate_scenario(b: Backend) -> DrainForceMigrateObs {
    b.store
        .open_interest(transcript_interest("tx-coord", THREAD_COORDINATOR));
    until(&b.store, |s| live(s, "tx-coord")).await;

    let unsettled = b
        .store
        .set_account_status(
            HARNESS_CODEX,
            ACCOUNT_NORTH,
            v1::AccountLifecycleStatus::AccountStatusDraining,
            v1::AccountDrainPolicy::AccountDrainForceMigratePins,
        )
        .await
        .expect("unsettled force drain");
    let north_still_active = b.store.snapshot().accounts[ACCOUNT_NORTH].status;

    let migrated = b
        .store
        .set_account_status(
            HARNESS_CLAUDE,
            ACCOUNT_CLAUDE_TEAM,
            v1::AccountLifecycleStatus::AccountStatusDraining,
            v1::AccountDrainPolicy::AccountDrainForceMigratePins,
        )
        .await
        .expect("settled force drain");
    let s = until(&b.store, |s| {
        s.accounts.get(ACCOUNT_CLAUDE_TEAM).is_some_and(|a| {
            a.status == Some(v1::AccountLifecycleStatus::AccountStatusDraining as i32)
        }) && s
            .pins
            .get(AGENT_COORDINATOR)
            .is_some_and(|p| p.account_key == ACCOUNT_CLAUDE_MAX && p.generation == 2)
            && s.pins
                .get(AGENT_LOCATION_STREAM)
                .is_some_and(|p| p.account_key == ACCOUNT_CLAUDE_MAX && p.generation == 2)
            && s.latest_handoff(THREAD_COORDINATOR)
                .is_some_and(|h| h.pin_generation == 2)
            && s.agent_route_state(AGENT_COORDINATOR)
                .latest_event
                .is_some_and(|e| e.pin_generation == 2)
    })
    .await;
    let acct = &s.accounts[ACCOUNT_CLAUDE_TEAM];
    let coord_pin = &s.pins[AGENT_COORDINATOR];
    let loc_pin = &s.pins[AGENT_LOCATION_STREAM];
    let ho = s
        .latest_handoff(THREAD_COORDINATOR)
        .expect("coordinator handoff");
    let ev = s
        .agent_route_state(AGENT_COORDINATOR)
        .latest_event
        .expect("coordinator route event");

    let out = DrainForceMigrateObs {
        unsettled_reject: (
            phase(&unsettled),
            issue_code(&unsettled),
            unsettled.issue.and_then(|i| i.blocker_count),
        ),
        north_still_active,
        migrate_phase: phase(&migrated),
        claude_team_status: (
            acct.status,
            acct.pending_status,
            s.pins_on(ACCOUNT_CLAUDE_TEAM),
        ),
        coordinator_pin: (coord_pin.account_key.clone(), coord_pin.generation),
        location_pin: (loc_pin.account_key.clone(), loc_pin.generation),
        coordinator_handoff: (ho.reason, ho.pin_generation, ho.summary_stats.is_none()),
        coordinator_route_event_kind: ev.kind,
    };
    b.close();
    out
}

#[tokio::test]
async fn draining_force_migrate_pins_reconciliation_and_migration_parity() {
    let seen = each_backend!(draining_force_migrate_scenario);
    assert_eq!(
        seen.unsettled_reject,
        (
            v1::ReceiptPhase::Rejected,
            Some(v1::IssueCode::OwnershipUncertain),
            Some(7),
        )
    );
    assert_eq!(
        seen.north_still_active,
        Some(v1::AccountLifecycleStatus::AccountStatusActive as i32)
    );
    assert_eq!(seen.migrate_phase, v1::ReceiptPhase::Completed);
    assert_eq!(
        seen.claude_team_status,
        (
            Some(v1::AccountLifecycleStatus::AccountStatusDraining as i32),
            None,
            0,
        )
    );
    assert_eq!(seen.coordinator_pin, (ACCOUNT_CLAUDE_MAX.into(), 2));
    assert_eq!(seen.location_pin, (ACCOUNT_CLAUDE_MAX.into(), 2));
    assert_eq!(
        seen.coordinator_handoff,
        (Some(v1::HandoffReason::Quota as i32), 2, true)
    );
    assert_eq!(
        seen.coordinator_route_event_kind,
        Some(v1::RouteEventKind::Rollover as i32)
    );
}

#[derive(Debug, PartialEq)]
struct EmptyMissionAndHostValidationObs {
    both_blank: (v1::ReceiptPhase, Option<v1::IssueCode>),
    empty_goal_phase: v1::ReceiptPhase,
    empty_goal_title: String,
    empty_goal_root_state: Option<i32>,
    empty_goal_counts: (u64, u64),
    empty_goal_transcript_len: usize,
    first_prompt_accepted: bool,
    after_first_prompt_state: Option<i32>,
    after_first_prompt_counts: (u64, u64),
    after_first_prompt_queue_len: usize,
    after_first_prompt_transcript: Vec<String>,
    bad_local_on_remote_create: (v1::ReceiptPhase, Option<v1::IssueCode>),
    bad_remote_on_local_create: (v1::ReceiptPhase, Option<v1::IssueCode>),
    bad_local_on_remote_route: (v1::ReceiptPhase, Option<v1::IssueCode>),
    bad_remote_on_local_route: (v1::ReceiptPhase, Option<v1::IssueCode>),
    seeded_map_handoff_stats: (u64, u64, u64, u64),
    coord_summary_ts_secs: i64,
}

async fn empty_mission_and_host_validation_scenario(
    b: Backend,
) -> EmptyMissionAndHostValidationObs {
    let both_blank = b
        .store
        .create_mission(
            PROJECT_ATLAS,
            "   ",
            Some("  ".into()),
            v1::RuntimeMode::ApprovalRequired,
            v1::InteractionMode::Default,
            v1::WorktreePolicy::IsolatedPerLane,
            None,
        )
        .await
        .expect("both blank");

    let created = b
        .store
        .create_mission(
            PROJECT_ATLAS,
            "   ",
            Some("Empty scratchpad".into()),
            v1::RuntimeMode::ApprovalRequired,
            v1::InteractionMode::Default,
            v1::WorktreePolicy::IsolatedPerLane,
            None,
        )
        .await
        .expect("empty goal with title");
    let mission_id = rid(&created.result);
    let m_key = mission_id.clone();
    let s = until(&b.store, move |s| {
        s.missions
            .get(&m_key)
            .is_some_and(|m| s.agents.contains_key(&m.root_id))
    })
    .await;
    let mission = &s.missions[&mission_id];
    let root = &s.agents[&mission.root_id];
    let empty_goal_root_state = root.state;
    let empty_goal_counts = mission
        .counts
        .as_ref()
        .map(|c| (c.running, c.waiting))
        .unwrap_or_default();
    let empty_thread_id = root.thread_id.clone();
    let empty_root_id = mission.root_id.clone();
    let empty_goal_transcript_len = b
        .client
        .list_transcript(v1::ListTranscriptRequest {
            window: Some(v1::Window {
                target: Some(v1::Target {
                    environment_id: ENV_LOCAL.into(),
                    thread_id: Some(empty_thread_id.clone()),
                    ..Default::default()
                }),
                page: Some(v1::PageRequest {
                    page_size: 10,
                    page_token: String::new(),
                }),
                ..Default::default()
            }),
            bounds: None,
        })
        .await
        .expect("empty thread transcript")
        .rows
        .len();

    let first_prompt = b
        .store
        .enter_message(&empty_thread_id, "Start turn 1 directly")
        .await
        .expect("first prompt on empty waiting mission");
    let first_prompt_accepted = phase(&first_prompt) != v1::ReceiptPhase::Rejected;
    let mid_wait = mission_id.clone();
    let rid_wait = empty_root_id.clone();
    let s_started = until(&b.store, move |s| {
        s.agents
            .get(&rid_wait)
            .is_some_and(|a| a.state == Some(v1::AgentState::Running as i32))
            && s.missions
                .get(&mid_wait)
                .and_then(|m| m.counts.as_ref())
                .is_some_and(|c| c.running == 1 && c.waiting == 0)
    })
    .await;
    let after_first_prompt_state = s_started.agents[&empty_root_id].state;
    let after_first_prompt_counts = s_started.missions[&mission_id]
        .counts
        .as_ref()
        .map(|c| (c.running, c.waiting))
        .unwrap_or_default();
    let after_first_prompt_queue_len = b
        .client
        .list_queue(v1::ListQueueRequest {
            window: Some(v1::Window {
                target: Some(v1::Target {
                    environment_id: ENV_LOCAL.into(),
                    thread_id: Some(empty_thread_id.clone()),
                    ..Default::default()
                }),
                page: Some(v1::PageRequest {
                    page_size: 10,
                    page_token: String::new(),
                }),
                ..Default::default()
            }),
        })
        .await
        .expect("queue after first prompt")
        .rows
        .len();
    let after_first_prompt_transcript: Vec<String> = b
        .client
        .list_transcript(v1::ListTranscriptRequest {
            window: Some(v1::Window {
                target: Some(v1::Target {
                    environment_id: ENV_LOCAL.into(),
                    thread_id: Some(empty_thread_id),
                    ..Default::default()
                }),
                page: Some(v1::PageRequest {
                    page_size: 10,
                    page_token: String::new(),
                }),
                ..Default::default()
            }),
            bounds: None,
        })
        .await
        .expect("transcript after first prompt")
        .rows
        .into_iter()
        .filter_map(|item| match item.body {
            Some(v1::transcript_item::Body::Text(seg)) => Some(seg.text),
            _ => None,
        })
        .collect();

    let bad_local_on_remote = v1::RouteTarget {
        environment_id: ENV_STUDIO.into(),
        harness_key: HARNESS_CODEX.into(),
        model_key: MODEL_GPT5.into(),
        pool_key: POOL_CODEX_ATLAS.into(),
        effort_key: None,
        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
    };
    let bad_remote_on_local = v1::RouteTarget {
        environment_id: ENV_LOCAL.into(),
        harness_key: HARNESS_CODEX.into(),
        model_key: MODEL_GPT5.into(),
        pool_key: POOL_CODEX_ATLAS.into(),
        effort_key: None,
        execution_mode: Some(v1::RouteExecutionMode::RemoteInferenceLocalExecution as i32),
    };

    let bad_c1 = b
        .store
        .create_mission(
            PROJECT_ATLAS,
            "Mismatch route",
            None,
            v1::RuntimeMode::ApprovalRequired,
            v1::InteractionMode::Default,
            v1::WorktreePolicy::IsolatedPerLane,
            Some(bad_local_on_remote.clone()),
        )
        .await
        .expect("bad create 1");
    let bad_c2 = b
        .store
        .create_mission(
            PROJECT_ATLAS,
            "Mismatch route 2",
            None,
            v1::RuntimeMode::ApprovalRequired,
            v1::InteractionMode::Default,
            v1::WorktreePolicy::IsolatedPerLane,
            Some(bad_remote_on_local.clone()),
        )
        .await
        .expect("bad create 2");
    let bad_r1 = b
        .store
        .set_agent_route(
            AGENT_MAP_VIEW,
            bad_local_on_remote,
            v1::ContextPolicy::Keep,
            v1::RouteApplyTiming::Immediate,
            None,
        )
        .await
        .expect("bad route 1");
    let bad_r2 = b
        .store
        .set_agent_route(
            AGENT_MAP_VIEW,
            bad_remote_on_local,
            v1::ContextPolicy::Keep,
            v1::RouteApplyTiming::Immediate,
            None,
        )
        .await
        .expect("bad route 2");

    let map_rows = b
        .client
        .list_transcript(v1::ListTranscriptRequest {
            window: Some(v1::Window {
                target: Some(v1::Target {
                    environment_id: ENV_LOCAL.into(),
                    thread_id: Some(THREAD_MAP_VIEW.into()),
                    ..Default::default()
                }),
                page: Some(v1::PageRequest {
                    page_size: 20,
                    page_token: String::new(),
                }),
                ..Default::default()
            }),
            bounds: None,
        })
        .await
        .expect("map transcript")
        .rows;
    let seeded_stats = map_rows
        .iter()
        .find_map(|item| match &item.body {
            Some(v1::transcript_item::Body::Handoff(h)) => h.summary_stats,
            _ => None,
        })
        .expect("seeded map handoff");
    let coord_rows = b
        .client
        .list_transcript(v1::ListTranscriptRequest {
            window: Some(v1::Window {
                target: Some(v1::Target {
                    environment_id: ENV_LOCAL.into(),
                    thread_id: Some(THREAD_COORDINATOR.into()),
                    ..Default::default()
                }),
                page: Some(v1::PageRequest {
                    page_size: 10,
                    page_token: String::new(),
                }),
                direction: Some(v1::Direction::Backward as i32),
                ..Default::default()
            }),
            bounds: None,
        })
        .await
        .expect("coord transcript")
        .rows;
    let coord_summary_ts_secs = coord_rows
        .iter()
        .find(|item| match &item.body {
            Some(v1::transcript_item::Body::Text(seg)) => {
                seg.text.contains("Wave 03 · Live updates")
            }
            _ => false,
        })
        .and_then(|item| item.occurred_at.as_ref())
        .map(|ts| ts.seconds)
        .expect("coordinator summary timestamp");

    let out = EmptyMissionAndHostValidationObs {
        both_blank: (phase(&both_blank), issue_code(&both_blank)),
        empty_goal_phase: phase(&created),
        empty_goal_title: mission.title.clone(),
        empty_goal_root_state,
        empty_goal_counts,
        empty_goal_transcript_len,
        first_prompt_accepted,
        after_first_prompt_state,
        after_first_prompt_counts,
        after_first_prompt_queue_len,
        after_first_prompt_transcript,
        bad_local_on_remote_create: (phase(&bad_c1), issue_code(&bad_c1)),
        bad_remote_on_local_create: (phase(&bad_c2), issue_code(&bad_c2)),
        bad_local_on_remote_route: (phase(&bad_r1), issue_code(&bad_r1)),
        bad_remote_on_local_route: (phase(&bad_r2), issue_code(&bad_r2)),
        seeded_map_handoff_stats: (
            seeded_stats.turns_compacted,
            seeded_stats.tokens_before,
            seeded_stats.tokens_after,
            seeded_stats.files_touched,
        ),
        coord_summary_ts_secs,
    };
    b.close();
    out
}

#[tokio::test]
async fn empty_create_mission_and_execution_host_validation_parity() {
    let seen = each_backend!(empty_mission_and_host_validation_scenario);
    let invalid = (
        v1::ReceiptPhase::Rejected,
        Some(v1::IssueCode::InvalidArgument),
    );
    assert_eq!(seen.both_blank, invalid);
    assert_eq!(seen.empty_goal_phase, v1::ReceiptPhase::Completed);
    assert_eq!(seen.empty_goal_title, "Empty scratchpad");
    assert_eq!(
        seen.empty_goal_root_state,
        Some(v1::AgentState::Waiting as i32)
    );
    assert_eq!(seen.empty_goal_counts, (0, 1));
    assert_eq!(seen.empty_goal_transcript_len, 0);
    assert!(seen.first_prompt_accepted);
    assert_eq!(
        seen.after_first_prompt_state,
        Some(v1::AgentState::Running as i32)
    );
    assert_eq!(seen.after_first_prompt_counts, (1, 0));
    assert_eq!(seen.after_first_prompt_queue_len, 0);
    assert_eq!(
        seen.after_first_prompt_transcript,
        vec!["Start turn 1 directly".to_owned()]
    );
    assert_eq!(seen.bad_local_on_remote_create, invalid);
    assert_eq!(seen.bad_remote_on_local_create, invalid);
    assert_eq!(seen.bad_local_on_remote_route, invalid);
    assert_eq!(seen.bad_remote_on_local_route, invalid);
    assert_eq!(seen.seeded_map_handoff_stats, (0, 1800, 1800, 1));
    assert_eq!(
        seen.coord_summary_ts_secs,
        akort_daemon::fixture::at(10, 43).timestamp()
    );
}

#[derive(Debug, PartialEq)]
struct RunReadyScopeObs {
    search_run_ready: (v1::ReceiptPhase, u64),
    live_node_rev_unchanged: bool,
    live_run_ready: (v1::ReceiptPhase, u64),
    archived_run_ready: (v1::ReceiptPhase, Option<v1::IssueCode>),
}

async fn run_ready_scope_scenario(b: Backend) -> RunReadyScopeObs {
    b.add_plan_node(
        MISSION_SEARCH,
        v1::PlanNode {
            id: "node-search-ready".into(),
            revision: 1,
            kind: Some(v1::PlanNodeKind::Lane as i32),
            title: Some("Search ready lane".into()),
            ..Default::default()
        },
    )
    .await;
    until(&b.store, |s| s.plan_nodes.contains_key("node-search-ready")).await;
    let live_rev_before = b.store.snapshot().plan_nodes[NODE_REFRESH_INTERVAL].revision;

    let rr_search = b
        .store
        .run_ready(MISSION_SEARCH, vec![])
        .await
        .expect("run_ready search");
    until(&b.store, |s| s.plan_nodes["node-search-ready"].revision > 1).await;
    let live_rev_after_search = b.store.snapshot().plan_nodes[NODE_REFRESH_INTERVAL].revision;

    let rr_live = b
        .store
        .run_ready(MISSION_LIVE, vec![])
        .await
        .expect("run_ready live");
    until(&b.store, move |s| {
        s.plan_nodes[NODE_REFRESH_INTERVAL].revision > live_rev_before
    })
    .await;

    let search_rev = b.store.snapshot().missions[MISSION_SEARCH]
        .r#ref
        .as_ref()
        .unwrap()
        .revision;
    let archived = b
        .client
        .archive_mission(v1::ArchiveMissionRequest {
            meta: common::meta(
                v1::Target {
                    environment_id: ENV_LOCAL.into(),
                    mission_id: Some(MISSION_SEARCH.into()),
                    ..Default::default()
                },
                search_rev,
            ),
            archived: true,
        })
        .await
        .expect("archive search");
    assert_eq!(phase(&archived), v1::ReceiptPhase::Completed);
    let rr_archived = b
        .store
        .run_ready(MISSION_SEARCH, vec![])
        .await
        .expect("run_ready archived");

    let out = RunReadyScopeObs {
        search_run_ready: (phase(&rr_search), rr_search.revision),
        live_node_rev_unchanged: live_rev_after_search == live_rev_before,
        live_run_ready: (phase(&rr_live), rr_live.revision),
        archived_run_ready: (phase(&rr_archived), issue_code(&rr_archived)),
    };
    b.close();
    out
}

#[tokio::test]
async fn run_ready_mission_scoping_and_archived_rejection_parity() {
    let seen = each_backend!(run_ready_scope_scenario);
    assert_eq!(seen.search_run_ready, (v1::ReceiptPhase::Accepted, 1));
    assert!(seen.live_node_rev_unchanged);
    assert_eq!(seen.live_run_ready, (v1::ReceiptPhase::Accepted, 1));
    assert_eq!(
        seen.archived_run_ready,
        (v1::ReceiptPhase::Rejected, Some(v1::IssueCode::GateBlocked))
    );
}

#[derive(Debug, PartialEq)]
struct LargeQueuePromoteObs {
    preview_len_capped: bool,
    promote_phase: v1::ReceiptPhase,
    promoted_text_len: usize,
    promoted_text_matches_full: bool,
    queue_item_removed: bool,
}

async fn large_queue_promote_scenario(b: Backend) -> LargeQueuePromoteObs {
    b.store
        .open_interest(transcript_interest("tx-coord-big", THREAD_COORDINATOR));
    until(&b.store, |s| live(s, "tx-coord-big")).await;

    let queued = b
        .store
        .queue_message(THREAD_COORDINATOR, "short initial body")
        .await
        .expect("queue initial");
    let item_id = rid(&queued.result);
    let id_wait = item_id.clone();
    until(&b.store, move |s| s.queue.contains_key(&id_wait)).await;

    let large_body = format!("HEAD-{}TAIL", "x".repeat(5200));
    let edited = b
        .store
        .edit_queue(&item_id, QueueEdit::Replace(large_body.clone()))
        .await
        .expect("edit queue with >4096 body");
    assert_eq!(phase(&edited), v1::ReceiptPhase::Completed);
    let id_wait2 = item_id.clone();
    let s_edited = until(&b.store, move |s| {
        s.queue
            .get(&id_wait2)
            .is_some_and(|q| q.text_preview.starts_with("HEAD-"))
    })
    .await;
    let preview_len_capped = s_edited.queue[&item_id].text_preview.len() <= 4096;

    let promoted = b
        .store
        .steer_agent(
            AGENT_COORDINATOR,
            "turn-0101",
            v1::SteerMethod::SendNow,
            None,
            Some(item_id.clone()),
        )
        .await
        .expect("promote large edited queue item");
    let id_wait3 = item_id.clone();
    let expected_body = large_body.clone();
    let s_done = until(&b.store, move |s| {
        !s.queue.contains_key(&id_wait3)
            && s.thread_transcript(THREAD_COORDINATOR).iter().any(|item| {
                matches!(
                    &item.body,
                    Some(v1::transcript_item::Body::Text(seg)) if seg.text == expected_body
                )
            })
    })
    .await;
    let promoted_text = s_done
        .thread_transcript(THREAD_COORDINATOR)
        .into_iter()
        .rev()
        .find_map(|item| match &item.body {
            Some(v1::transcript_item::Body::Text(seg)) if seg.text.starts_with("HEAD-") => {
                Some(seg.text.clone())
            }
            _ => None,
        })
        .expect("promoted text in transcript");

    let out = LargeQueuePromoteObs {
        preview_len_capped,
        promote_phase: phase(&promoted),
        promoted_text_len: promoted_text.len(),
        promoted_text_matches_full: promoted_text == large_body,
        queue_item_removed: !s_done.queue.contains_key(&item_id),
    };
    b.close();
    out
}

#[tokio::test]
async fn queue_edit_and_promote_over_4096_bytes_parity() {
    let seen = each_backend!(large_queue_promote_scenario);
    assert!(seen.preview_len_capped);
    assert_eq!(seen.promote_phase, v1::ReceiptPhase::Accepted);
    assert_eq!(seen.promoted_text_len, 5209);
    assert!(seen.promoted_text_matches_full);
    assert!(seen.queue_item_removed);
}

#[derive(Debug, PartialEq)]
struct PauseAdmissionBoundsObs {
    repeat_resume_live: (v1::ReceiptPhase, Option<v1::IssueCode>),
    pause_pending_phase: v1::ReceiptPhase,
    pause_pending_mission_phase: Option<i32>,
    repeat_pause_blocked: (v1::ReceiptPhase, Option<v1::IssueCode>),
    connect_wrong_pool_harness: (v1::ReceiptPhase, Option<v1::IssueCode>),
    connect_wrong_account_harness: (v1::ReceiptPhase, Option<v1::IssueCode>),
    codex_count_unchanged: bool,
    outage_explicit_account_blocked: (v1::ReceiptPhase, Option<v1::IssueCode>),
    outage_above_max_rejected: (v1::ReceiptPhase, Option<v1::IssueCode>),
}

async fn pause_admission_bounds_scenario(b: Backend) -> PauseAdmissionBoundsObs {
    let repeat_resume_live = b
        .store
        .resume_tree(MISSION_SEARCH)
        .await
        .expect("resume already live");

    b.set_host_unreachable(ENV_STUDIO).await;
    let pause_pending = b
        .store
        .pause_tree(MISSION_LIVE)
        .await
        .expect("pause with unreachable studio");
    let s_pp = until(&b.store, |s| {
        s.missions[MISSION_LIVE].pause_phase == Some(v1::PausePhase::PausePending as i32)
    })
    .await;
    let pause_pending_mission_phase = s_pp.missions[MISSION_LIVE].pause_phase;
    let repeat_pause_blocked = b
        .store
        .pause_tree(MISSION_LIVE)
        .await
        .expect("repeat pause while pending");

    let codex_count_before = b.store.snapshot().harnesses[HARNESS_CODEX].account_count;
    let connect_wrong_pool = b
        .store
        .connect_account(HARNESS_CODEX, "acct-new-bad-pool", Some(POOL_CLAUDE))
        .await
        .expect("connect into wrong harness pool");
    let connect_wrong_account = b
        .store
        .connect_account(HARNESS_CODEX, ACCOUNT_CLAUDE_MAX, Some(POOL_CODEX_ATLAS))
        .await
        .expect("connect existing account under wrong harness");
    let codex_count_after = b.store.snapshot().harnesses[HARNESS_CODEX].account_count;

    b.micro_rate_limit(AGENT_EVENTS, ACCOUNT_NORTH, 30_000)
        .await;
    let outage_explicit = b
        .store
        .set_agent_route(
            AGENT_COORDINATOR,
            local_route(HARNESS_CODEX, MODEL_GPT5, POOL_CODEX_ATLAS),
            v1::ContextPolicy::Keep,
            v1::RouteApplyTiming::Immediate,
            Some(ACCOUNT_NORTH.into()),
        )
        .await
        .expect("route to degraded/throttled account");

    let mut policy = b.store.snapshot().policies[POLICY_CODEX_POOL].clone();
    policy.trigger = Some(v1::FallbackTrigger {
        on_macro_quota: true,
        on_provider_outage_after_secs: Some(akort_proto::MAX_OUTAGE_FAILOVER_SECS + 1),
        on_model_error: false,
        on_offline_use_local: false,
    });
    let above_max = b
        .store
        .set_fallback_policy(policy, vec![])
        .await
        .expect("outage above max");

    let out = PauseAdmissionBoundsObs {
        repeat_resume_live: (phase(&repeat_resume_live), issue_code(&repeat_resume_live)),
        pause_pending_phase: phase(&pause_pending),
        pause_pending_mission_phase,
        repeat_pause_blocked: (
            phase(&repeat_pause_blocked),
            issue_code(&repeat_pause_blocked),
        ),
        connect_wrong_pool_harness: (phase(&connect_wrong_pool), issue_code(&connect_wrong_pool)),
        connect_wrong_account_harness: (
            phase(&connect_wrong_account),
            issue_code(&connect_wrong_account),
        ),
        codex_count_unchanged: codex_count_after == codex_count_before,
        outage_explicit_account_blocked: (phase(&outage_explicit), issue_code(&outage_explicit)),
        outage_above_max_rejected: (phase(&above_max), issue_code(&above_max)),
    };
    b.close();
    out
}

#[tokio::test]
async fn pause_resume_and_admission_and_outage_bounds_parity() {
    let seen = each_backend!(pause_admission_bounds_scenario);
    let gate_blocked = (v1::ReceiptPhase::Rejected, Some(v1::IssueCode::GateBlocked));
    let invalid = (
        v1::ReceiptPhase::Rejected,
        Some(v1::IssueCode::InvalidArgument),
    );
    assert_eq!(seen.repeat_resume_live, gate_blocked);
    assert_eq!(seen.pause_pending_phase, v1::ReceiptPhase::Accepted);
    assert_eq!(
        seen.pause_pending_mission_phase,
        Some(v1::PausePhase::PausePending as i32)
    );
    assert_eq!(seen.repeat_pause_blocked, gate_blocked);
    assert_eq!(seen.connect_wrong_pool_harness, invalid);
    assert_eq!(seen.connect_wrong_account_harness, invalid);
    assert!(seen.codex_count_unchanged);
    assert_eq!(seen.outage_explicit_account_blocked, gate_blocked);
    assert_eq!(seen.outage_above_max_rejected, invalid);
}

#[derive(Debug, PartialEq)]
struct UsagePaginationAndScopeObs {
    paged_usage_count: usize,
    paged_usage_complete: bool,
    codex_tokens: u64,
    claude_tokens: u64,
    north_tokens: u64,
    coord_tokens: u64,
    live_tokens: u64,
    search_tokens: u64,
}

async fn usage_pagination_and_scope_scenario(b: Backend) -> UsagePaginationAndScopeObs {
    let paged_store = AkortStore::new(b.client.clone(), scope());
    paged_store.open_interest(InterestSpec {
        interest_id: "routing-paged".into(),
        collection: Collection::Routing,
        target: v1::Target {
            environment_id: ENV_LOCAL.into(),
            ..Default::default()
        },
        filter: String::new(),
        page_size: 2,
    });
    paged_store.start();
    let s_paged = until(&paged_store, |s| live(s, "routing-paged")).await;
    let paged_usage_count = s_paged.usage_samples.len();
    let paged_usage_complete = s_paged.delegation_efficiency().usage_pages_complete;
    paged_store.close();

    let s = b.store.snapshot();
    let codex = s.delegation_efficiency_scoped(None, None, None, Some(HARNESS_CODEX));
    let claude = s.delegation_efficiency_scoped(None, None, None, Some(HARNESS_CLAUDE));
    let north = s.delegation_efficiency_scoped(None, None, Some(ACCOUNT_NORTH), None);
    let coord = s.delegation_efficiency_scoped(None, Some(AGENT_COORDINATOR), None, None);
    let live_eff = s.delegation_efficiency_scoped(Some(MISSION_LIVE), None, None, None);
    let search_eff = s.delegation_efficiency_scoped(Some(MISSION_SEARCH), None, None, None);
    b.close();
    UsagePaginationAndScopeObs {
        paged_usage_count,
        paged_usage_complete,
        codex_tokens: codex.actual_total_tokens,
        claude_tokens: claude.actual_total_tokens,
        north_tokens: north.actual_total_tokens,
        coord_tokens: coord.actual_total_tokens,
        live_tokens: live_eff.actual_total_tokens,
        search_tokens: search_eff.actual_total_tokens,
    }
}

#[tokio::test]
async fn routing_usage_paginates_all_pages_and_scopes_delegation_efficiency_parity() {
    let seen = each_backend!(usage_pagination_and_scope_scenario);
    assert_eq!(seen.paged_usage_count, 6);
    assert!(seen.paged_usage_complete);
    assert!(seen.codex_tokens > 0);
    assert!(seen.claude_tokens > 0);
    assert_eq!(seen.codex_tokens + seen.claude_tokens, 1_240_000);
    assert!(seen.north_tokens > 0 && seen.north_tokens < seen.codex_tokens);
    assert_eq!(seen.coord_tokens, 300_000);
    assert_eq!(seen.live_tokens, 1_240_000);
    assert_eq!(seen.search_tokens, 0);
}

#[derive(Debug, PartialEq)]
struct PauseHostRecoveryObs {
    pause_receipt_phase: v1::ReceiptPhase,
    pending_phase: Option<i32>,
    pending_has_checkpoint: bool,
    after_first_host_phase: Option<i32>,
    after_first_host_has_checkpoint: bool,
    settled_phase: Option<i32>,
    settled_checkpoint_matches_mission_rev: bool,
    settled_checkpoint_kind: Option<String>,
}

async fn pause_host_recovery_scenario(b: Backend) -> PauseHostRecoveryObs {
    b.set_host_unreachable(ENV_LOCAL).await;
    b.set_host_unreachable(ENV_STUDIO).await;

    let pause = b.store.pause_tree(MISSION_LIVE).await.expect("pause live");
    let s_pp = until(&b.store, |s| {
        s.missions[MISSION_LIVE].pause_phase == Some(v1::PausePhase::PausePending as i32)
    })
    .await;
    let pending_phase = s_pp.missions[MISSION_LIVE].pause_phase;
    let pending_has_checkpoint = b.mission_checkpoint(MISSION_LIVE).is_some();

    b.set_host_reachable(ENV_LOCAL).await;
    let after_first = b
        .client
        .list_missions(v1::ListMissionsRequest {
            window: Some(v1::Window {
                target: Some(v1::Target {
                    environment_id: ENV_LOCAL.into(),
                    ..Default::default()
                }),
                page: Some(v1::PageRequest {
                    page_size: 10,
                    page_token: String::new(),
                }),
                ..Default::default()
            }),
        })
        .await
        .expect("missions after first host")
        .rows
        .into_iter()
        .find(|m| rid(&m.r#ref) == MISSION_LIVE)
        .expect("mission live");
    let after_first_host_phase = after_first.pause_phase;
    let after_first_host_has_checkpoint = b.mission_checkpoint(MISSION_LIVE).is_some();

    b.set_host_reachable(ENV_STUDIO).await;
    let s_paused = until(&b.store, |s| {
        s.missions[MISSION_LIVE].pause_phase == Some(v1::PausePhase::Paused as i32)
    })
    .await;
    let settled_mission = &s_paused.missions[MISSION_LIVE];
    let settled_rev = settled_mission.r#ref.as_ref().map_or(0, |r| r.revision);
    let ckpt = b.mission_checkpoint(MISSION_LIVE);
    let settled_checkpoint_matches_mission_rev = ckpt.as_ref().is_some_and(|c| {
        c.revision == settled_rev && c.id == format!("ckpt-{MISSION_LIVE}-{settled_rev}")
    });
    let settled_checkpoint_kind = ckpt.map(|c| c.kind);

    let out = PauseHostRecoveryObs {
        pause_receipt_phase: phase(&pause),
        pending_phase,
        pending_has_checkpoint,
        after_first_host_phase,
        after_first_host_has_checkpoint,
        settled_phase: settled_mission.pause_phase,
        settled_checkpoint_matches_mission_rev,
        settled_checkpoint_kind,
    };
    b.close();
    out
}

#[tokio::test]
async fn pause_pending_settles_and_creates_checkpoint_after_all_hosts_recover_parity() {
    let seen = each_backend!(pause_host_recovery_scenario);
    assert_eq!(seen.pause_receipt_phase, v1::ReceiptPhase::Accepted);
    assert_eq!(
        seen.pending_phase,
        Some(v1::PausePhase::PausePending as i32)
    );
    assert!(!seen.pending_has_checkpoint);
    assert_eq!(
        seen.after_first_host_phase,
        Some(v1::PausePhase::PausePending as i32),
        "mission must remain PausePending while ENV_STUDIO is still unreachable"
    );
    assert!(!seen.after_first_host_has_checkpoint);
    assert_eq!(seen.settled_phase, Some(v1::PausePhase::Paused as i32));
    assert!(seen.settled_checkpoint_matches_mission_rev);
    assert_eq!(seen.settled_checkpoint_kind.as_deref(), Some("checkpoints"));
}

#[derive(Debug, PartialEq)]
struct AddedUnverifiedObs {
    new_account: (v1::ReceiptPhase, Option<i32>, Option<i32>, bool),
    drain_and_reactivate: (v1::ReceiptPhase, v1::ReceiptPhase),
    explicit_route: (v1::ReceiptPhase, String),
}

async fn added_unverified_health_scenario(b: Backend) -> AddedUnverifiedObs {
    let home = b.state_dir().join("accounts/codex/codex-unverified");
    let added = b
        .store
        .add_account_source(local_source("codex-unverified", &home))
        .await
        .expect("add unverified account");
    let s1 = until(&b.store, |s| s.accounts.contains_key("codex-unverified")).await;
    let acct = &s1.accounts["codex-unverified"];
    let new_account = (
        phase(&added),
        acct.status,
        acct.health,
        acct.measured_at.is_none(),
    );

    let drained = b
        .store
        .set_account_status(
            HARNESS_CODEX,
            "codex-unverified",
            v1::AccountLifecycleStatus::AccountStatusDraining,
            v1::AccountDrainPolicy::AccountDrainKeepPins,
        )
        .await
        .expect("drain unverified");
    until(&b.store, |s| {
        s.accounts["codex-unverified"].status
            == Some(v1::AccountLifecycleStatus::AccountStatusDraining as i32)
    })
    .await;
    let reactivated = b
        .store
        .set_account_status(
            HARNESS_CODEX,
            "codex-unverified",
            v1::AccountLifecycleStatus::AccountStatusActive,
            v1::AccountDrainPolicy::AccountDrainKeepPins,
        )
        .await
        .expect("reactivate unverified");
    until(&b.store, |s| {
        s.accounts["codex-unverified"].status
            == Some(v1::AccountLifecycleStatus::AccountStatusActive as i32)
    })
    .await;

    let routed = b
        .store
        .set_agent_route(
            AGENT_COORDINATOR,
            local_route(HARNESS_CODEX, MODEL_GPT5, POOL_CODEX_ATLAS),
            v1::ContextPolicy::Keep,
            v1::RouteApplyTiming::Immediate,
            Some("codex-unverified".into()),
        )
        .await
        .expect("route to unverified account");
    let s2 = until(&b.store, |s| {
        s.pins
            .get(AGENT_COORDINATOR)
            .is_some_and(|p| p.account_key == "codex-unverified")
    })
    .await;

    let out = AddedUnverifiedObs {
        new_account,
        drain_and_reactivate: (phase(&drained), phase(&reactivated)),
        explicit_route: (
            phase(&routed),
            s2.pins[AGENT_COORDINATOR].account_key.clone(),
        ),
    };
    b.close();
    out
}

#[tokio::test]
async fn added_account_unverified_health_and_admission_parity() {
    let seen = each_backend!(added_unverified_health_scenario);
    assert_eq!(
        seen.new_account,
        (
            v1::ReceiptPhase::Completed,
            Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
            Some(v1::AccountHealth::Unknown as i32),
            true,
        )
    );
    assert_eq!(
        seen.drain_and_reactivate,
        (v1::ReceiptPhase::Completed, v1::ReceiptPhase::Completed)
    );
    assert_eq!(
        seen.explicit_route,
        (v1::ReceiptPhase::Completed, "codex-unverified".to_owned())
    );
}

#[cfg(unix)]
#[tokio::test]
async fn grpc_transport_and_store_reload_rotated_session_token_after_daemon_restart() {
    let short_id = &uuid::Uuid::now_v7().simple().to_string()[..12];
    let dir = std::path::PathBuf::from("/tmp").join(format!("akort-tr-{short_id}"));
    std::fs::create_dir_all(&dir).expect("create state dir");
    let socket_path = dir.join("akortd.sock");
    let clock = Arc::new(ManualClock::new(epoch_time()));

    // Boot #1: run daemon + UDS server on its own runtime so dropping it simulates an actual
    // akortd process exit (closing all accepted UDS HTTP/2 connections cleanly).
    let rt1 = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("build rt1");
    let daemon1 = AkortDaemon::open(
        DaemonConfig::new(&dir)
            .with_clock(clock.clone())
            .with_account_providers(akort_daemon::harness::providers::account_port())
            .with_atlas_seed()
            .with_trusted_local_device(Some("desktop-local".to_owned()))
            .with_agent_runner(Arc::new(TestExecutionAdapter::default())),
    )
    .expect("open daemon 1");
    let token1 = daemon1.owner_session_token().to_owned();
    let (ready1_tx, ready1_rx) = oneshot::channel::<()>();
    let (stop1, stopped1) = oneshot::channel::<()>();
    let sock1 = socket_path.clone();
    let d1 = daemon1.clone();
    let _server1 = rt1.spawn(async move {
        let listener1 = akort_daemon::server::bind_uds(&sock1)
            .await
            .expect("bind uds 1");
        let _ = ready1_tx.send(());
        let _ = akort_daemon::server::serve_unix_listener_with_shutdown(listener1, d1, async {
            let _ = stopped1.await;
        })
        .await;
    });
    within(ready1_rx).await.expect("boot 1 ready");

    let connected = connect(BackendMode::local_unix(&dir))
        .await
        .expect("connect over UDS with sibling session.token");
    let envs1 = connected
        .client
        .list_environments(v1::ListEnvironmentsRequest::default())
        .await
        .expect("initial unary RPC succeeds");
    assert!(!envs1.rows.is_empty());

    let store = AkortStore::new(
        connected.client.clone(),
        akort_client::DeviceScope {
            environment_id: ENV_LOCAL.to_owned(),
            principal_id: "owner".to_owned(),
            device_id: "desktop-local".to_owned(),
        },
    );
    store.open_environment_interest();
    store.start();
    until(&store, |s| {
        s.connection == ConnectionState::Live && live(s, "environment")
    })
    .await;

    // Stop boot #1 (shut down its runtime on a blocking thread to close all UDS sockets immediately).
    let _ = stop1.send(());
    tokio::task::spawn_blocking(move || {
        rt1.shutdown_timeout(std::time::Duration::from_millis(50));
        daemon1.shutdown();
    })
    .await
    .expect("shutdown boot 1");
    let _ = std::fs::remove_file(&socket_path);
    until(&store, |s| s.connection != ConnectionState::Live).await;

    // Boot #2 on the SAME $STATE_DIR: rotates $STATE_DIR/session.token.
    let daemon2 = AkortDaemon::open(
        DaemonConfig::new(&dir)
            .with_clock(clock)
            .with_account_providers(akort_daemon::harness::providers::account_port())
            .with_atlas_seed()
            .with_trusted_local_device(Some("desktop-local".to_owned()))
            .with_agent_runner(Arc::new(TestExecutionAdapter::default())),
    )
    .expect("open daemon 2");
    let token2 = daemon2.owner_session_token().to_owned();
    assert_ne!(token1, token2, "restart must rotate session.token");

    let listener2 = akort_daemon::server::bind_uds(&socket_path)
        .await
        .expect("bind uds 2");
    let (stop2, stopped2) = oneshot::channel::<()>();
    let d2 = daemon2.clone();
    let server2 = tokio::spawn(akort_daemon::server::serve_unix_listener_with_shutdown(
        listener2,
        d2,
        async {
            let _ = stopped2.await;
        },
    ));

    // 1. Unary RPC on the existing GrpcTransport reloads the rotated token on Unauthenticated and succeeds.
    let envs2 = connected
        .client
        .list_environments(v1::ListEnvironmentsRequest::default())
        .await
        .expect("unary RPC after daemon restart reloads rotated session.token");
    assert!(!envs2.rows.is_empty());

    // 2. AkortStore reconnects its SyncEvents stream with the rotated token and returns to Live.
    store.reconnect_now();
    until(&store, |s| {
        s.connection == ConnectionState::Live && live(s, "environment")
    })
    .await;

    store.close();
    let _ = stop2.send(());
    daemon2.shutdown();
    within(server2)
        .await
        .expect("server 2 join")
        .expect("server 2 clean shutdown");
    let _ = std::fs::remove_dir_all(&dir);
}

#[derive(Debug, PartialEq)]
struct PendingSend {
    state_before: Option<i32>,
    send_phase: v1::ReceiptPhase,
    state_after: Option<i32>,
    second_send_phase: v1::ReceiptPhase,
    second_send_issue: Option<v1::IssueCode>,
    transcript_texts: Vec<String>,
}

/// A paused tree never authorizes dispatch, so the daemon's Send stays before its runtime ack.
async fn send_before_runtime_ack(b: Backend) -> PendingSend {
    let thread = "thread-route-replay";
    b.store
        .open_interest(transcript_interest("tx-pending", thread));
    until(&b.store, |s| live(s, "tx-pending")).await;
    let paused = b.store.pause_tree(MISSION_LIVE).await.expect("pause tree");
    assert_ne!(phase(&paused), v1::ReceiptPhase::Rejected, "{paused:?}");
    let state_before = b
        .store
        .snapshot()
        .agents
        .get(AGENT_ROUTE_REPLAY)
        .and_then(|a| a.state);
    let send = b
        .store
        .send_message(thread, "pending hello")
        .await
        .expect("send");
    let s = until(&b.store, move |s| {
        s.thread_transcript(thread).iter().any(|item| {
            matches!(&item.body, Some(v1::transcript_item::Body::Text(seg)) if seg.text == "pending hello")
        })
    })
    .await;
    let state_after = s.agents.get(AGENT_ROUTE_REPLAY).and_then(|a| a.state);
    let second = b
        .store
        .send_message(thread, "second before ack")
        .await
        .expect("second send");
    let transcript_texts = b
        .store
        .snapshot()
        .thread_transcript(thread)
        .iter()
        .filter_map(|item| match &item.body {
            Some(v1::transcript_item::Body::Text(seg)) => Some(seg.text.clone()),
            _ => None,
        })
        .collect();
    let out = PendingSend {
        state_before,
        send_phase: phase(&send),
        state_after,
        second_send_phase: phase(&second),
        second_send_issue: issue_code(&second),
        transcript_texts,
    };
    b.close();
    out
}

#[tokio::test]
async fn send_before_runtime_ack_is_accepted_pending_in_shadow_and_daemon() {
    let seen = parity(send_before_runtime_ack).await;
    assert_eq!(seen.send_phase, v1::ReceiptPhase::Accepted);
    assert_eq!(
        seen.state_after, seen.state_before,
        "no Running before the ack"
    );
    assert_eq!(seen.second_send_phase, v1::ReceiptPhase::Rejected);
    assert_eq!(seen.second_send_issue, Some(v1::IssueCode::GateBlocked));
    assert_eq!(seen.transcript_texts, ["pending hello"]);
}

#[derive(Debug, PartialEq)]
struct CancelledSend {
    stop_phase: v1::ReceiptPhase,
    held_send_phase: v1::ReceiptPhase,
    restart_phase: v1::ReceiptPhase,
    send_phase: v1::ReceiptPhase,
    send_issue: Option<v1::IssueCode>,
    send_revision: u64,
    send_has_result: bool,
}

/// A Send to a stopped agent is held undispatched; Restart voids it, failing its receipt with `StaleTurn`.
async fn restart_cancels_unacked_send(b: Backend) -> CancelledSend {
    let thread = "thread-route-replay";
    let revived = b
        .store
        .restart_agent(AGENT_ROUTE_REPLAY, v1::ContextPolicy::Keep)
        .await
        .expect("revive the seeded terminal agent");
    assert_ne!(phase(&revived), v1::ReceiptPhase::Rejected, "{revived:?}");
    let target = v1::Target {
        environment_id: ENV_LOCAL.into(),
        mission_id: Some(MISSION_LIVE.into()),
        thread_id: Some(thread.into()),
        entity_id: Some(AGENT_ROUTE_REPLAY.into()),
        ..Default::default()
    };
    let stop = b
        .client
        .stop_subtree(v1::StopSubtreeRequest {
            meta: common::meta(target, 0),
            scope_ref: Some(v1::Ref {
                kind: "agents".into(),
                id: AGENT_ROUTE_REPLAY.into(),
                ..Default::default()
            }),
        })
        .await
        .expect("stop subtree");
    let send = b
        .store
        .send_message(thread, "held by stop")
        .await
        .expect("send");
    let restart = b
        .store
        .restart_agent(AGENT_ROUTE_REPLAY, v1::ContextPolicy::Keep)
        .await
        .expect("restart");
    let settled = lookup_receipt_by_id(&b, &send.client_request_id).await;
    let out = CancelledSend {
        stop_phase: phase(&stop),
        held_send_phase: phase(&send),
        restart_phase: phase(&restart),
        send_phase: phase(&settled),
        send_issue: issue_code(&settled),
        send_revision: settled.revision,
        send_has_result: settled.result.is_some(),
    };
    b.close();
    out
}

#[tokio::test]
async fn restart_fails_an_unacked_send_receipt_in_shadow_and_daemon() {
    let seen = parity(restart_cancels_unacked_send).await;
    assert_eq!(seen.stop_phase, v1::ReceiptPhase::Completed);
    assert_eq!(seen.held_send_phase, v1::ReceiptPhase::Accepted);
    assert_ne!(seen.restart_phase, v1::ReceiptPhase::Rejected);
    assert_eq!(seen.send_phase, v1::ReceiptPhase::Failed);
    assert_eq!(seen.send_issue, Some(v1::IssueCode::StaleTurn));
    assert!(!seen.send_has_result);
}

#[derive(Debug, PartialEq)]
struct McpServerCommands {
    disabled_by_entity: (Option<i32>, Option<i32>),
    add_without_config: String,
    config_on_disable: String,
}

async fn typed_set_mcp_server(b: Backend) -> McpServerCommands {
    use v1::McpServerAction as A;
    let github = v1::Target {
        entity_id: Some("github".into()),
        ..common::target()
    };
    let request = |action: A| v1::SetMcpServerRequest {
        meta: common::meta(github.clone(), 0),
        action: Some(action as i32),
        config: None,
    };
    let disabled = b
        .client
        .set_mcp_server(request(A::Disable))
        .await
        .expect("disable addressed by meta.target.entity_id");
    let state = b
        .client
        .list_mcp_servers(v1::ListMcpServersRequest {
            window: window(20, ""),
        })
        .await
        .expect("list mcp servers")
        .rows
        .into_iter()
        .find(|row| row.server_key == "github")
        .and_then(|row| row.state);
    let refused = |result: Result<v1::Receipt, ClientError>| match result {
        Err(ClientError::InvalidArgument(message)) => {
            message.split(':').next().unwrap_or_default().to_owned()
        }
        other => panic!("expected INVALID_ARGUMENT, got {other:?}"),
    };
    let config_on_disable = v1::SetMcpServerRequest {
        config: Some(v1::McpServerConfig::default()),
        ..request(A::Disable)
    };
    McpServerCommands {
        disabled_by_entity: (disabled.phase, state),
        add_without_config: refused(b.client.set_mcp_server(request(A::Add)).await),
        config_on_disable: refused(b.client.set_mcp_server(config_on_disable).await),
    }
}

#[tokio::test]
async fn typed_set_mcp_server_addresses_by_entity_and_checks_its_config() {
    let seen = parity(typed_set_mcp_server).await;
    assert_eq!(
        seen.disabled_by_entity,
        (
            Some(v1::ReceiptPhase::Completed as i32),
            Some(v1::McpServerState::Disabled as i32)
        )
    );
    assert_eq!(seen.add_without_config, "config");
    assert_eq!(seen.config_on_disable, "config");
}

#[derive(Debug, PartialEq)]
struct AckedSend {
    reply_phase: v1::ReceiptPhase,
    settled_phase: v1::ReceiptPhase,
    settled_revision: u64,
    settled_has_result: bool,
    settled_issue: Option<v1::IssueCode>,
}

/// An authorized Send is acked by the runtime; its stored receipt then reads Completed.
async fn send_receipt_after_ack(b: Backend) -> AckedSend {
    let send = b
        .store
        .send_message("thread-route-replay", "acked hello")
        .await
        .expect("send");
    until(&b.store, |s| {
        s.agents
            .get(AGENT_ROUTE_REPLAY)
            .is_some_and(|a| a.state == Some(v1::AgentState::Running as i32))
    })
    .await;
    let settled = lookup_receipt_by_id(&b, &send.client_request_id).await;
    let out = AckedSend {
        reply_phase: phase(&send),
        settled_phase: phase(&settled),
        settled_revision: settled.revision,
        settled_has_result: settled.result.is_some(),
        settled_issue: issue_code(&settled),
    };
    b.close();
    out
}

#[tokio::test]
async fn send_receipt_completes_after_ack_in_shadow_and_daemon() {
    let seen = parity(send_receipt_after_ack).await;
    assert_eq!(seen.reply_phase, v1::ReceiptPhase::Accepted);
    assert_eq!(seen.settled_phase, v1::ReceiptPhase::Completed);
    assert!(seen.settled_has_result);
    assert_eq!(seen.settled_issue, None);
}

fn roi_target(mission: Option<&str>) -> v1::Target {
    v1::Target {
        environment_id: ENV_LOCAL.into(),
        mission_id: mission.map(str::to_owned),
        ..Default::default()
    }
}

/// Mirrors the Atlas usage rows into the daemon's `usage_calls`, which its fixture leaves empty.
async fn seed_usage_calls(live: &Live, samples: &[v1::UsageSample], mission: &str) {
    let mut sql = String::new();
    for (ordinal, sample) in samples.iter().enumerate() {
        let cost = sample
            .cost_micros
            .map_or("NULL".to_owned(), |c| c.to_string());
        let root = sample
            .root_model_cost_micros
            .map_or("NULL".to_owned(), |c| c.to_string());
        sql.push_str(&format!(
            "INSERT INTO usage_calls (event_id, mission_id, agent_id, role_key, is_coordinator, account_key, harness_key, model_key, call_ordinal, uncached_in_tokens, cached_read_tokens, output_tokens, context_window_tokens, compaction_occurred, cost_micros, root_model_cost_micros, occurred_at) VALUES ('{}', '{mission}', '{}', '{}', {}, '{}', 'harness', '{}', {ordinal}, {}, {}, {}, 0, {}, {cost}, {root}, '2026-01-01T00:00:00Z');",
            sample.event_id,
            sample.agent_id,
            sample.role_key,
            u8::from(sample.is_coordinator),
            sample.account_key,
            sample.model_key,
            sample.input_tokens,
            sample.cached_tokens,
            sample.output_tokens,
            u8::from(sample.compaction_occurred),
        ));
    }
    let failure = live
        .daemon
        .host(move |tx| Ok(tx.sql.execute_batch(&sql).err().map(|e| e.to_string())))
        .await
        .expect("host")
        .expect("decide");
    assert_eq!(failure, None, "usage_calls seed");
}

#[derive(Debug, PartialEq)]
struct RoiObservation {
    live: v1::MissionRoiSummary,
    empty: v1::MissionRoiSummary,
    missing_mission_is_invalid: bool,
}

async fn roi_observation(b: Backend) -> RoiObservation {
    if let Driver::Live(live) = &b.driver {
        let (shadow, _) = common::shadow();
        let samples = shadow
            .list_usage(v1::ListUsageRequest {
                window: window(100, ""),
                account_key: None,
            })
            .await
            .expect("atlas usage")
            .rows;
        assert_eq!(samples.len(), 6);
        seed_usage_calls(live, &samples, MISSION_LIVE).await;
    }
    let out = RoiObservation {
        live: b
            .client
            .get_mission_roi_summary(roi_target(Some(MISSION_LIVE)))
            .await
            .expect("live roi"),
        empty: b
            .client
            .get_mission_roi_summary(roi_target(Some(MISSION_SEARCH)))
            .await
            .expect("empty roi"),
        missing_mission_is_invalid: matches!(
            b.client.get_mission_roi_summary(roi_target(None)).await,
            Err(ClientError::InvalidArgument(_))
        ),
    };
    b.close();
    out
}

#[tokio::test]
async fn roi_summary_matches_between_shadow_and_daemon() {
    let seen = parity(roi_observation).await;
    assert_eq!(seen.live.observed_cost_micros, 8_420_000);
    assert_eq!(seen.live.target, Some(roi_target(Some(MISSION_LIVE))));
    assert_eq!(seen.empty.observed_cost_micros, 0);
    assert_eq!(seen.empty.coordinator_cost_micros, 0);
    assert_eq!(seen.empty.routing_savings_micros, 0);
    assert_eq!(seen.empty.context_counterfactual_mid_micros, 0);
    assert_eq!(seen.empty.repo_median_fix_round_micros, None);
    assert_eq!(seen.empty.paired_delta_review_savings_pct, None);
    assert!(seen.empty.stratified_first_pass_approve.is_empty());
    assert!(seen.missing_mission_is_invalid);
}

#[derive(Debug, PartialEq)]
struct VerifyLaneObservation {
    phase: v1::ReceiptPhase,
    result_kind: String,
    missing_head_issue: Option<v1::IssueCode>,
    missing_baseline_issue: Option<v1::IssueCode>,
}

const VERIFY_HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
const VERIFY_BASELINE: &str = "89abcdef0123456789abcdef0123456789abcdef";

fn verify_request(head_sha: &str, baseline: Option<&str>) -> v1::PlanVerifyLaneRequest {
    let mut target = roi_target(Some(MISSION_LIVE));
    target.node_id = Some(NODE_POSITION_EVENT.into());
    v1::PlanVerifyLaneRequest {
        meta: common::meta(target, 0),
        head_sha: head_sha.into(),
        baseline_ref: baseline.map(|id| v1::Ref {
            kind: "baselines".into(),
            id: id.into(),
            ..Default::default()
        }),
    }
}

async fn verify_lane_observation(b: Backend) -> VerifyLaneObservation {
    let receipt = b
        .client
        .plan_verify_lane(verify_request(VERIFY_HEAD, Some(VERIFY_BASELINE)))
        .await
        .expect("verify lane");
    let missing_head = b
        .client
        .plan_verify_lane(verify_request("", Some(VERIFY_BASELINE)))
        .await
        .expect("verify lane without head");
    let missing_baseline = b
        .client
        .plan_verify_lane(verify_request(VERIFY_HEAD, None))
        .await
        .expect("verify lane without baseline");
    let out = VerifyLaneObservation {
        phase: phase(&receipt),
        result_kind: receipt.result.expect("attestation ref").kind,
        missing_head_issue: issue_code(&missing_head),
        missing_baseline_issue: issue_code(&missing_baseline),
    };
    b.close();
    out
}

async fn non_full_sha_issues(kind: Kind) -> Vec<Option<v1::IssueCode>> {
    let b = backend(kind).await;
    let upper_head = VERIFY_HEAD.to_uppercase();
    let sha256_head = VERIFY_HEAD.repeat(2)[..64].to_owned();
    let cases = [
        (VERIFY_HEAD, "main"),
        ("b21a4dc", VERIFY_BASELINE),
        (upper_head.as_str(), VERIFY_BASELINE),
        (sha256_head.as_str(), VERIFY_BASELINE),
    ];
    let mut issues = Vec::new();
    for (head, baseline) in cases {
        let receipt = b
            .client
            .plan_verify_lane(verify_request(head, Some(baseline)))
            .await
            .expect("verify lane");
        issues.push(issue_code(&receipt));
    }
    b.close();
    issues
}

async fn uuid_v7_attempts(kind: Kind) {
    let b = backend(kind).await;
    let mut attempts = Vec::new();
    for _ in 0..2 {
        let receipt = b
            .client
            .plan_verify_lane(verify_request(VERIFY_HEAD, Some(VERIFY_BASELINE)))
            .await
            .expect("verify lane");
        let id = receipt.result.expect("attempt ref").id;
        let parsed = uuid::Uuid::parse_str(&id).expect("attempt_id is a uuid");
        assert_eq!(parsed.get_version_num(), 7);
        attempts.push(id);
    }
    assert_ne!(attempts[0], attempts[1]);
    b.close();
}

#[tokio::test]
async fn plan_verify_lane_is_an_intent_receipt_in_shadow_and_daemon() {
    let seen = parity(verify_lane_observation).await;
    assert_eq!(seen.phase, v1::ReceiptPhase::Accepted);
    assert_eq!(seen.result_kind, "attestations");
    assert_eq!(
        seen.missing_head_issue,
        Some(v1::IssueCode::InvalidArgument)
    );
    assert_eq!(
        seen.missing_baseline_issue,
        Some(v1::IssueCode::InvalidArgument)
    );
}

#[tokio::test]
async fn shadow_plan_verify_lane_result_id_is_a_fresh_uuid_v7_attempt() {
    uuid_v7_attempts(Kind::Shadow).await;
}

#[tokio::test]
async fn daemon_plan_verify_lane_result_id_is_a_fresh_uuid_v7_attempt() {
    uuid_v7_attempts(Kind::Grpc).await;
}

#[tokio::test]
async fn shadow_plan_verify_lane_rejects_non_full_lowercase_sha_pairs() {
    assert_eq!(
        non_full_sha_issues(Kind::Shadow).await,
        [Some(v1::IssueCode::InvalidArgument); 4]
    );
}

#[tokio::test]
async fn daemon_plan_verify_lane_rejects_non_full_lowercase_sha_pairs() {
    assert_eq!(
        non_full_sha_issues(Kind::Grpc).await,
        [Some(v1::IssueCode::InvalidArgument); 4]
    );
}

/// Shadow semantics of the mesh methods. The daemon side of each case lands with T5/T6/T8; until then
/// these pin the observable contract (offer lifecycle, signed forwards, read challenges) the daemon must match.
mod shadow_mesh {
    use akort_client::mesh::{DeviceKeys, ForwardOptions, sign_forwarded_command, sign_read_proof};
    use akort_client::shadow::atlas::{ENV_LOCAL, MISSION_LIVE};
    use akort_client::{
        AkortClient, ClientError, Command, DeviceSigner, PairingFailure, PairingInput, RemoteRoute,
        RouteHop, RouteKind, ScenarioInput, ShadowBackend, ShadowControls, v1,
    };
    use akort_mesh::canon::{self, DestinationBinding, DeviceReadProofFields};
    use prost::Message;

    use super::common::{DEVICE, issue_code, phase};

    fn host() -> (ShadowBackend, ShadowControls) {
        let (backend, controls) = ShadowBackend::atlas();
        (backend.with_device_id(DEVICE), controls)
    }

    fn now_ms(controls: &ShadowControls) -> u64 {
        controls.now().timestamp_millis() as u64
    }

    async fn offer(client: &ShadowBackend, scopes: &[&str]) -> v1::CreatePairingOfferResponse {
        client
            .create_pairing_offer(v1::CreatePairingOfferRequest {
                requested_scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
                ..Default::default()
            })
            .await
            .expect("create offer")
    }

    async fn pair(client: &ShadowBackend) -> v1::PairingResult {
        let created = offer(client, &["read", "write", "forward"]).await;
        client
            .pair_with_offer(PairingInput::Qr(created.qr.expect("qr")))
            .await
            .expect("pair")
    }

    fn pause_payload(request_id: &str, expected_revision: u64) -> Vec<u8> {
        v1::PauseTreeRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: request_id.to_owned(),
                target: Some(v1::Target {
                    environment_id: ENV_LOCAL.to_owned(),
                    mission_id: Some(MISSION_LIVE.to_owned()),
                    owner_epoch: 1,
                    ..Default::default()
                }),
                expected_revision,
                device_id: DEVICE.to_owned(),
            }),
        }
        .encode_to_vec()
    }

    fn envelope(
        keys: &DeviceKeys,
        payload: &[u8],
        request_id: &str,
        now: u64,
    ) -> v1::ForwardedCommandEnvelope {
        let command = Command::PauseTree(v1::PauseTreeRequest::decode(payload).expect("pause"));
        assert_eq!(command.client_request_id(), request_id);
        let keys = std::sync::Arc::new(DeviceKeys::from_bytes(&keys.to_bytes()[..]).expect("keys"));
        let signer = DeviceSigner::new(keys, DEVICE, "principal-owner", ENV_LOCAL);
        let options = ForwardOptions {
            operation_scope: "write",
            dispatch_fence: 0,
            expires_at_ms: now + 60_000,
        };
        sign_forwarded_command(&signer, &command, options, now).expect("sign forward")
    }

    #[tokio::test]
    async fn qr_pairing_issues_a_cert_and_verifiable_pins_and_the_offer_is_single_use() {
        let (client, _) = host();
        let created = offer(&client, &["read", "write", "forward"]).await;
        let qr = created.qr.expect("qr");
        let result = client
            .pair_with_offer(PairingInput::Qr(qr.clone()))
            .await
            .expect("pair by qr");
        let cert = result.cert.expect("cert");
        assert_eq!(cert.device_id, DEVICE);
        assert_eq!(cert.scopes, ["forward", "read", "write"]);
        assert_eq!(cert.ed25519_pub, client.device_keys().ed25519_public());
        let pins = result.host_pins.expect("pins");
        assert_eq!(pins.ed25519_pub, qr.origin_ed25519_pub);

        let replay = client.pair_with_offer(PairingInput::Qr(qr)).await;
        assert!(
            matches!(replay, Err(ClientError::Pairing(PairingFailure::NotFound))),
            "{replay:?}"
        );
    }

    #[tokio::test]
    async fn typed_code_pairing_runs_spake2_from_address_and_code_alone() {
        let (client, _) = host();
        let created = offer(&client, &[]).await;
        assert_eq!(created.typed_code.len(), 19, "LLLLLLLL-SSSSSSSSSS");
        let result = client
            .pair_with_offer(PairingInput::TypedCode {
                address: "shadow.local:7443".into(),
                code: created.typed_code.to_lowercase(),
            })
            .await
            .expect("pair by typed code");
        assert_eq!(
            result.cert.expect("cert").scopes,
            ["answer", "read", "write"]
        );
        let replay = client
            .pair_with_offer(PairingInput::TypedCode {
                address: "shadow.local:7443".into(),
                code: created.typed_code,
            })
            .await;
        assert!(
            matches!(replay, Err(ClientError::Pairing(PairingFailure::NotFound))),
            "{replay:?}"
        );
    }

    #[tokio::test]
    async fn a_wrong_code_fails_confirmation_and_burns_the_offer() {
        let (client, _) = host();
        let created = offer(&client, &[]).await;
        let (locator, secret) = created.typed_code.split_once('-').expect("dash");
        let flipped = if secret.ends_with('0') { '1' } else { '0' };
        let wrong = format!("{locator}-{}{flipped}", &secret[..secret.len() - 1]);
        let first = client
            .pair_with_offer(PairingInput::TypedCode {
                address: "shadow.local:7443".into(),
                code: wrong,
            })
            .await;
        assert!(
            matches!(first, Err(ClientError::Pairing(PairingFailure::WrongCode))),
            "{first:?}"
        );

        let right = client
            .pair_with_offer(PairingInput::TypedCode {
                address: "shadow.local:7443".into(),
                code: created.typed_code,
            })
            .await;
        assert!(
            matches!(right, Err(ClientError::Pairing(PairingFailure::NotFound))),
            "{right:?}"
        );
        let qr = client
            .pair_with_offer(PairingInput::Qr(created.qr.expect("qr")))
            .await;
        assert!(
            matches!(qr, Err(ClientError::Pairing(PairingFailure::NotFound))),
            "{qr:?}"
        );
    }

    #[tokio::test]
    async fn a_forged_qr_secret_burns_the_offer_and_expired_or_unknown_offers_are_not_found() {
        let (client, controls) = host();
        let created = offer(&client, &[]).await;
        let mut forged = created.qr.clone().expect("qr");
        forged.secret[0] ^= 0xff;
        let first = client.pair_with_offer(PairingInput::Qr(forged)).await;
        assert!(
            matches!(first, Err(ClientError::Pairing(PairingFailure::WrongCode))),
            "{first:?}"
        );
        let honest = client
            .pair_with_offer(PairingInput::Qr(created.qr.expect("qr")))
            .await;
        assert!(
            matches!(honest, Err(ClientError::Pairing(PairingFailure::NotFound))),
            "{honest:?}"
        );

        let short_lived = client
            .create_pairing_offer(v1::CreatePairingOfferRequest {
                ttl_secs: Some(1),
                ..Default::default()
            })
            .await
            .expect("short offer");
        controls
            .inject(ScenarioInput::AdvanceClock { seconds: 2 })
            .await
            .expect("advance");
        let expired = client
            .pair_with_offer(PairingInput::Qr(short_lived.qr.expect("qr")))
            .await;
        assert!(
            matches!(expired, Err(ClientError::Pairing(PairingFailure::NotFound))),
            "{expired:?}"
        );
    }

    #[tokio::test]
    async fn host_pins_are_signed_by_the_origin_key_the_pairing_pinned() {
        let (client, _) = host();
        let result = pair(&client).await;
        let pinned = result.host_pins.expect("pairing pins");
        let fresh = client
            .get_host_pins(v1::GetHostPinsRequest {})
            .await
            .expect("pins")
            .pins
            .expect("pins");
        assert_eq!(fresh.ed25519_pub, pinned.ed25519_pub);
        assert_eq!(fresh.spki_rotation.expect("rotation").rotation_seq, 1);
        assert_eq!(fresh.origin_ed25519_sig.len(), 64);
        assert_ne!(fresh.origin_ed25519_sig, vec![0; 64]);
    }

    #[tokio::test]
    async fn forwarded_commands_apply_once_and_retries_return_the_same_receipt() {
        let (client, controls) = host();
        pair(&client).await;
        let keys = client.device_keys();
        let request_id = akort_proto::new_request_id();
        let signed = envelope(
            &keys,
            &pause_payload(&request_id, 1),
            &request_id,
            now_ms(&controls),
        );

        let first = client
            .forward_signed_command(signed.clone())
            .await
            .expect("forward");
        assert_ne!(
            phase(&first),
            v1::ReceiptPhase::Rejected,
            "{:?}",
            issue_code(&first)
        );
        let retry = client.forward_signed_command(signed).await.expect("retry");
        assert_eq!(retry, first);
        assert_eq!(controls.dispatch_count("pause_tree"), 1);
    }

    #[tokio::test]
    async fn forwards_with_a_bad_signature_digest_expiry_or_scope_are_refused() {
        let (client, controls) = host();
        pair(&client).await;
        let keys = client.device_keys();
        let now = now_ms(&controls);
        let request_id = akort_proto::new_request_id();
        let good = envelope(&keys, &pause_payload(&request_id, 1), &request_id, now);

        let mut bad_sig = good.clone();
        bad_sig.device_ed25519_sig[0] ^= 1;
        let mut bad_digest = good.clone();
        bad_digest.canonical_command_sha256[0] ^= 1;
        let mut swapped = good.clone();
        swapped.command_payload = pause_payload(&request_id, 2);
        let mut other_method = good.clone();
        other_method.method = "/akort.v1.TreeService/ResumeTree".into();
        let stranger = envelope(
            &DeviceKeys::generate().expect("keys"),
            &pause_payload(&request_id, 1),
            &request_id,
            now,
        );
        for (name, bad) in [
            ("signature", bad_sig),
            ("digest", bad_digest),
            ("payload", swapped),
            ("method", other_method),
            ("signer", stranger),
        ] {
            let result = client.forward_signed_command(bad).await;
            assert!(
                matches!(result, Err(ClientError::Unauthorized(_))),
                "{name}: {result:?}"
            );
        }
        assert_eq!(controls.dispatch_count("pause_tree"), 0, "nothing applied");

        controls
            .inject(ScenarioInput::AdvanceClock { seconds: 120 })
            .await
            .expect("advance");
        let expired = client.forward_signed_command(good).await;
        assert!(
            matches!(expired, Err(ClientError::Unauthorized(_))),
            "{expired:?}"
        );
    }

    #[tokio::test]
    async fn forwards_need_a_paired_device_holding_the_forward_scope() {
        let (client, controls) = host();
        let keys = client.device_keys();
        let request_id = akort_proto::new_request_id();
        let signed = envelope(
            &keys,
            &pause_payload(&request_id, 1),
            &request_id,
            now_ms(&controls),
        );
        let unpaired = client.forward_signed_command(signed.clone()).await;
        assert!(
            matches!(unpaired, Err(ClientError::Unauthorized(_))),
            "{unpaired:?}"
        );

        let created = offer(&client, &["read", "write"]).await;
        client
            .pair_with_offer(PairingInput::Qr(created.qr.expect("qr")))
            .await
            .expect("pair without forward");
        let unscoped = client.forward_signed_command(signed).await;
        assert!(
            matches!(unscoped, Err(ClientError::Unauthorized(_))),
            "{unscoped:?}"
        );
    }

    #[tokio::test]
    async fn a_read_challenge_is_single_use_and_bound_to_its_device() {
        let (client, controls) = host();
        pair(&client).await;
        let keys = client.device_keys();
        let challenge = client
            .issue_read_challenge(v1::IssueReadChallengeRequest {
                device_id: DEVICE.into(),
                destination_env_id: ENV_LOCAL.into(),
            })
            .await
            .expect("challenge")
            .challenge
            .expect("challenge");
        assert_eq!(challenge.nonce.len(), 32);

        let now = now_ms(&controls);
        let request = canon::sha256(b"subscribe");
        let scope = akort_client::subscribe_scope_digest(&v1::SubscribeRequest {
            collection: "threads".into(),
            ..Default::default()
        });
        let binding = canon::h_cd(DestinationBinding::DestChallenge(&challenge.nonce));
        let proof = sign_read_proof(
            &keys,
            &DeviceReadProofFields {
                device_id: DEVICE,
                principal_id: "principal-owner",
                destination_env_id: ENV_LOCAL,
                method: canon::SYNC_EVENTS_METHOD,
                request_sha256: &request,
                subscription_id: Some("sub-1"),
                interest_scope_digest: &scope,
                channel_binding_hash: &binding,
                read_nonce: &challenge.nonce,
                issued_at_ms: now,
                expires_at_ms: now + 60_000,
            },
            now,
        )
        .expect("proof");
        client.consume_read_proof(&proof).expect("first use");
        let reuse = client.consume_read_proof(&proof);
        assert!(
            matches!(reuse, Err(ClientError::Unauthorized(_))),
            "{reuse:?}"
        );

        let other_device = client
            .issue_read_challenge(v1::IssueReadChallengeRequest {
                device_id: "someone-else".into(),
                destination_env_id: ENV_LOCAL.into(),
            })
            .await;
        assert!(
            matches!(other_device, Err(ClientError::Unauthorized(_))),
            "{other_device:?}"
        );
        let other_env = client
            .issue_read_challenge(v1::IssueReadChallengeRequest {
                device_id: DEVICE.into(),
                destination_env_id: "env-elsewhere".into(),
            })
            .await;
        assert!(
            matches!(other_env, Err(ClientError::NotFound(_))),
            "{other_env:?}"
        );
    }

    #[tokio::test]
    async fn remote_routes_keep_the_operators_order() {
        let (client, _) = host();
        let route = RemoteRoute {
            env_id: "env-studio".into(),
            hops: vec![
                RouteHop {
                    kind: RouteKind::Coord,
                    endpoint: "wss://relay.example/tunnel".into(),
                },
                RouteHop {
                    kind: RouteKind::DirectTls,
                    endpoint: "studio.lan:7443".into(),
                },
                RouteHop {
                    kind: RouteKind::MeshNoise,
                    endpoint: "studio.tailnet:7444".into(),
                },
            ],
        };
        client
            .set_remote_route(route.clone())
            .await
            .expect("set route");
        assert_eq!(client.remote_route("env-studio"), Some(route));
        let empty = client
            .set_remote_route(RemoteRoute {
                env_id: ENV_LOCAL.into(),
                hops: Vec::new(),
            })
            .await;
        assert!(
            matches!(empty, Err(ClientError::InvalidArgument(_))),
            "{empty:?}"
        );
    }
}

// Wave 4 parity: every receipt is compared by phase, revision, result ref and issue code, and every refused
// call by its `ClientError` variant, so a shadow that drifts from the daemon on either path fails here.

const OTHER_DIGEST: &str = "1111111111111111111111111111111111111111111111111111111111111111";

#[derive(Debug, Clone, PartialEq)]
struct Rc {
    phase: v1::ReceiptPhase,
    revision: u64,
    result: Option<(String, String, u64)>,
    issue: Option<v1::IssueCode>,
}

type W4 = Result<Rc, String>;

/// The `ClientError` variant alone; messages are free text that need not match across backends.
fn variant(error: &ClientError) -> String {
    format!("{error:?}")
        .split(['(', ' '])
        .next()
        .unwrap_or_default()
        .to_owned()
}

fn rc(receipt: &v1::Receipt, anonymous: bool) -> Rc {
    Rc {
        phase: phase(receipt),
        revision: receipt.revision,
        result: receipt.result.as_ref().map(|r| {
            let id = if anonymous {
                String::new()
            } else {
                r.id.clone()
            };
            (r.kind.clone(), id, r.revision)
        }),
        issue: issue_code(receipt),
    }
}

/// A receipt whose result id is deterministic on both backends.
fn w4(result: Result<v1::Receipt, ClientError>) -> W4 {
    result.map(|r| rc(&r, false)).map_err(|e| variant(&e))
}

/// A receipt whose result id is minted per backend (UUIDs, counters); identity is compared by relation instead.
fn w4_anon(result: &Result<v1::Receipt, ClientError>) -> W4 {
    result.as_ref().map(|r| rc(r, true)).map_err(variant)
}

fn read<T>(result: Result<T, ClientError>) -> Result<T, String> {
    result.map_err(|e| variant(&e))
}

fn result_ref(result: &Result<v1::Receipt, ClientError>) -> v1::Ref {
    result
        .as_ref()
        .expect("receipt")
        .result
        .clone()
        .expect("result ref")
}

fn m(target: v1::Target, expected_revision: u64) -> Option<v1::CommandMeta> {
    common::meta(target, expected_revision)
}

fn env() -> v1::Target {
    common::target()
}

fn foreign_env() -> v1::Target {
    v1::Target {
        environment_id: "env-nowhere".into(),
        ..Default::default()
    }
}

fn node_target(node_id: &str) -> v1::Target {
    v1::Target {
        mission_id: Some(MISSION_LIVE.into()),
        node_id: Some(node_id.into()),
        ..env()
    }
}

fn gate_target(node_id: &str) -> v1::Target {
    v1::Target {
        entity_id: Some(node_id.into()),
        ..env()
    }
}

async fn plan_node(b: &Backend, node_id: &str) -> v1::PlanNode {
    let id = node_id.to_owned();
    until(&b.store, move |s| s.plan_nodes.contains_key(&id))
        .await
        .plan_nodes[node_id]
        .clone()
}

async fn add_lane(b: &Backend, node_id: &str) {
    b.add_plan_node(
        MISSION_LIVE,
        v1::PlanNode {
            id: node_id.into(),
            kind: Some(v1::PlanNodeKind::Lane as i32),
            requires_pr: Some(false),
            ..Default::default()
        },
    )
    .await;
    plan_node(b, node_id).await;
}

/// Grants `paths` to `node_id` and waits for the store to see the bumped node.
async fn grant(b: &Backend, node_id: &str, paths: &[&str]) -> W4 {
    let node = plan_node(b, node_id).await;
    let granted = b
        .client
        .grant_files(v1::GrantFilesRequest {
            meta: m(node_target(node_id), node.revision),
            repo_id: "atlas-app".into(),
            ownership_version: node.ownership_version,
            paths: paths.iter().map(|p| (*p).to_owned()).collect(),
            batch_ref: None,
        })
        .await;
    if granted
        .as_ref()
        .is_ok_and(|r| phase(r) != v1::ReceiptPhase::Rejected)
    {
        let (id, before) = (node_id.to_owned(), node.revision);
        until(&b.store, move |s| {
            s.plan_nodes.get(&id).is_some_and(|n| n.revision > before)
        })
        .await;
    }
    // GrantFiles is a fixture step here; its result ref kind differs across backends (Shadow `grant`, daemon `grants`).
    w4_anon(&granted).map(|rc| Rc { result: None, ..rc })
}

// --- 1. Model approvals ---

type PolicyView = Result<(bool, Option<u32>, u64), String>;

async fn policy(b: &Backend, target: v1::Target, role: &str, model: &str) -> PolicyView {
    read(
        b.client
            .get_model_approval_policy(v1::GetModelApprovalPolicyRequest {
                target: Some(target),
                role_key: role.into(),
                model_key: model.into(),
            })
            .await,
    )
    .map(|p| {
        (
            p.require_owner_approval,
            p.min_remaining_quota_pct,
            p.policy_revision,
        )
    })
}

async fn set_policy(
    b: &Backend,
    expected_revision: u64,
    require: bool,
    pct: Option<u32>,
    policy_revision: u64,
) -> W4 {
    w4(b.client
        .set_model_approval_policy(v1::SetModelApprovalPolicyRequest {
            meta: m(env(), expected_revision),
            policy: Some(v1::ModelApprovalPolicy {
                role_key: "lead".into(),
                model_key: MODEL_GPT5.into(),
                require_owner_approval: require,
                min_remaining_quota_pct: pct,
                policy_revision,
            }),
        })
        .await)
}

fn binding() -> v1::ModelApprovalBinding {
    v1::ModelApprovalBinding {
        route_spec: r#"["codex","","unspecified","codex","default"]"#.into(),
        selected_model: "gpt-6.3-astra".into(),
        reasoning_effort: "medium".into(),
        account_id: ACCOUNT_NORTH.into(),
        account_generation: 1,
        policy_revision: 1,
        role_key: "lead".into(),
    }
}

async fn approve_model(
    b: &Backend,
    request_id: &str,
    binding: Option<v1::ModelApprovalBinding>,
) -> W4 {
    w4(b.client
        .approve_model(v1::ApproveModelRequest {
            meta: m(env(), 0),
            request_id: request_id.into(),
            binding,
        })
        .await)
}

async fn deny_model(b: &Backend, request_id: &str) -> W4 {
    w4(b.client
        .deny_model(v1::DenyModelRequest {
            meta: m(env(), 0),
            request_id: request_id.into(),
        })
        .await)
}

#[derive(Debug, PartialEq)]
struct ModelApprovalsObs {
    scarce_default: PolicyView,
    plain_default: PolicyView,
    empty_key: PolicyView,
    padded_key: PolicyView,
    foreign_env: PolicyView,
    created: W4,
    after_create: PolicyView,
    updated: W4,
    after_update: PolicyView,
    unchanged: W4,
    stale: W4,
    zero_policy_revision: W4,
    over_quota_pct: W4,
    approve_empty_id: W4,
    approve_no_binding: W4,
    approve_zero_generation: W4,
    approve_unknown: W4,
    deny_empty_id: W4,
    deny_unknown: W4,
}

async fn model_approvals_scenario(b: Backend) -> ModelApprovalsObs {
    let scarce_default = policy(&b, env(), "lead", "gpt-6.3-astra").await;
    let plain_default = policy(&b, env(), "lead", MODEL_GPT5).await;
    let empty_key = policy(&b, env(), "", MODEL_GPT5).await;
    let padded_key = policy(&b, env(), " lead", MODEL_GPT5).await;
    let foreign_env = policy(&b, foreign_env(), "lead", MODEL_GPT5).await;
    let created = set_policy(&b, 0, true, Some(20), 1).await;
    let after_create = policy(&b, env(), "lead", MODEL_GPT5).await;
    let current = after_create.as_ref().map_or(0, |p| p.2);
    let updated = set_policy(&b, current, false, None, current).await;
    let after_update = policy(&b, env(), "lead", MODEL_GPT5).await;
    let current = after_update.as_ref().map_or(0, |p| p.2);
    let unchanged = set_policy(&b, current, false, None, current).await;
    let stale = set_policy(&b, 1, true, None, 1).await;
    let zero_policy_revision = set_policy(&b, 0, true, None, 0).await;
    let over_quota_pct = set_policy(&b, 0, true, Some(101), 1).await;
    let approve_empty_id = approve_model(&b, "", Some(binding())).await;
    let approve_no_binding = approve_model(&b, "req-model-nope", None).await;
    let approve_zero_generation = approve_model(
        &b,
        "req-model-nope",
        Some(v1::ModelApprovalBinding {
            account_generation: 0,
            ..binding()
        }),
    )
    .await;
    let approve_unknown = approve_model(&b, "req-model-nope", Some(binding())).await;
    let deny_empty_id = deny_model(&b, "").await;
    let deny_unknown = deny_model(&b, "req-model-nope").await;
    b.close();
    ModelApprovalsObs {
        scarce_default,
        plain_default,
        empty_key,
        padded_key,
        foreign_env,
        created,
        after_create,
        updated,
        after_update,
        unchanged,
        stale,
        zero_policy_revision,
        over_quota_pct,
        approve_empty_id,
        approve_no_binding,
        approve_zero_generation,
        approve_unknown,
        deny_empty_id,
        deny_unknown,
    }
}

/// `(role_key, selected_model, account_id, account_generation, policy_revision)` of a card's binding.
type CardBinding = (String, String, String, u64, u64);

/// `(request_id, binding)` of `agent_id`'s unresolved model-approval card.
async fn pending_model_card(b: &Backend, agent_id: &str) -> (String, v1::ModelApprovalBinding) {
    b.client
        .list_requests(v1::ListRequestsRequest {
            window: common::window(200, ""),
        })
        .await
        .expect("list requests")
        .rows
        .into_iter()
        .filter(|r| r.source_id == agent_id && r.resolution.is_none())
        .find_map(|r| match r.body {
            Some(v1::owner_request::Body::ModelApproval(body)) => {
                body.binding.map(|binding| (rid(&r.r#ref), binding))
            }
            _ => None,
        })
        .expect("pending model approval card")
}

async fn model_card_decision(b: &Backend, request_id: &str) -> Option<i32> {
    b.client
        .list_requests(v1::ListRequestsRequest {
            window: common::window(200, ""),
        })
        .await
        .expect("list requests")
        .rows
        .into_iter()
        .find(|r| rid(&r.r#ref) == request_id)
        .and_then(|r| r.resolution)
        .and_then(|r| r.answer)
        .and_then(|a| match a.answer {
            Some(v1::request_answer::Answer::Approval(decision)) => Some(decision),
            _ => None,
        })
}

/// Raises a real pending approval: `SetAgentRoute` onto a gated model on the daemon, the matching seed in Shadow.
async fn raise_model_approval(b: &Backend, agent_id: &str, account: &str, policy_revision: u64) {
    match &b.driver {
        Driver::Shadow(controls) => controls
            .inject(ScenarioInput::SeedModelApprovalPending {
                request_id: format!("appr-{agent_id}"),
                agent_id: agent_id.into(),
                mission_id: MISSION_LIVE.into(),
                role_key: "lead".into(),
                model_key: MODEL_CLAUDE_OPUS.into(),
                account_id: account.into(),
                account_generation: 1,
                policy_revision,
            })
            .await
            .expect("seed pending approval"),
        Driver::Live(_) => {
            let switched = b
                .store
                .set_agent_route(
                    agent_id,
                    local_route(HARNESS_CLAUDE, MODEL_CLAUDE_OPUS, POOL_CLAUDE),
                    v1::ContextPolicy::Compact,
                    v1::RouteApplyTiming::Immediate,
                    Some(account.into()),
                )
                .await
                .expect("gated set_agent_route");
            assert_ne!(phase(&switched), v1::ReceiptPhase::Rejected, "{switched:?}");
        }
    }
}

#[derive(Debug, PartialEq)]
struct LiveModelApprovalObs {
    gated_policy: W4,
    approve_card: CardBinding,
    approved: W4,
    approved_is_card: bool,
    approve_resolution: Option<i32>,
    approve_again: W4,
    deny_card: CardBinding,
    denied: W4,
    denied_is_card: bool,
    deny_resolution: Option<i32>,
    approve_after_deny: W4,
    deny_again: W4,
}

fn card_binding(binding: &v1::ModelApprovalBinding) -> CardBinding {
    (
        binding.role_key.clone(),
        binding.selected_model.clone(),
        binding.account_id.clone(),
        binding.account_generation,
        binding.policy_revision,
    )
}

async fn live_model_approvals_scenario(b: Backend) -> LiveModelApprovalObs {
    let gated_policy = w4_anon(
        &b.client
            .set_model_approval_policy(v1::SetModelApprovalPolicyRequest {
                meta: m(env(), 0),
                policy: Some(v1::ModelApprovalPolicy {
                    role_key: "lead".into(),
                    model_key: MODEL_CLAUDE_OPUS.into(),
                    require_owner_approval: true,
                    min_remaining_quota_pct: None,
                    policy_revision: 1,
                }),
            })
            .await,
    );
    let policy_revision = policy(&b, env(), "lead", MODEL_CLAUDE_OPUS)
        .await
        .map_or(0, |p| p.2);

    raise_model_approval(&b, AGENT_MAP_VIEW, ACCOUNT_CLAUDE_MAX, policy_revision).await;
    let (approve_id, approve_binding) = pending_model_card(&b, AGENT_MAP_VIEW).await;
    let approved_raw = b
        .client
        .approve_model(v1::ApproveModelRequest {
            meta: m(env(), 0),
            request_id: approve_id.clone(),
            binding: Some(approve_binding.clone()),
        })
        .await;
    let approved_is_card = result_ref(&approved_raw).id == approve_id;
    let approve_resolution = model_card_decision(&b, &approve_id).await;
    let approve_again = w4_anon(
        &b.client
            .approve_model(v1::ApproveModelRequest {
                meta: m(env(), 0),
                request_id: approve_id,
                binding: Some(approve_binding.clone()),
            })
            .await,
    );

    raise_model_approval(&b, AGENT_EVENTS, ACCOUNT_CLAUDE_TEAM, policy_revision).await;
    let (deny_id, deny_binding) = pending_model_card(&b, AGENT_EVENTS).await;
    let denied_raw = b
        .client
        .deny_model(v1::DenyModelRequest {
            meta: m(env(), 0),
            request_id: deny_id.clone(),
        })
        .await;
    let denied_is_card = result_ref(&denied_raw).id == deny_id;
    let deny_resolution = model_card_decision(&b, &deny_id).await;
    let approve_after_deny = w4_anon(
        &b.client
            .approve_model(v1::ApproveModelRequest {
                meta: m(env(), 0),
                request_id: deny_id.clone(),
                binding: Some(deny_binding.clone()),
            })
            .await,
    );
    let deny_again = w4_anon(
        &b.client
            .deny_model(v1::DenyModelRequest {
                meta: m(env(), 0),
                request_id: deny_id,
            })
            .await,
    );
    b.close();
    LiveModelApprovalObs {
        gated_policy,
        approve_card: card_binding(&approve_binding),
        approved: w4_anon(&approved_raw),
        approved_is_card,
        approve_resolution,
        approve_again,
        deny_card: card_binding(&deny_binding),
        denied: w4_anon(&denied_raw),
        denied_is_card,
        deny_resolution,
        approve_after_deny,
        deny_again,
    }
}

#[tokio::test]
async fn wave4_live_model_approvals_parity() {
    let seen = parity(live_model_approvals_scenario).await;
    let completed = Ok(Rc {
        phase: v1::ReceiptPhase::Completed,
        revision: 1,
        result: Some(("model_approvals".into(), String::new(), 1)),
        issue: None,
    });
    let conflict = |rc: &W4| {
        rc.as_ref()
            .is_ok_and(|r| r.issue == Some(v1::IssueCode::RevisionConflict))
    };
    assert_eq!(seen.approve_card.0, "lead");
    assert_eq!(seen.approved, completed);
    assert!(seen.approved_is_card);
    assert_eq!(
        seen.approve_resolution,
        Some(v1::ApprovalDecision::AllowOnce as i32)
    );
    assert!(conflict(&seen.approve_again), "{:?}", seen.approve_again);
    assert_eq!(seen.denied, completed);
    assert!(seen.denied_is_card);
    assert_eq!(
        seen.deny_resolution,
        Some(v1::ApprovalDecision::Deny as i32)
    );
    assert!(
        conflict(&seen.approve_after_deny),
        "{:?}",
        seen.approve_after_deny
    );
    assert!(conflict(&seen.deny_again), "{:?}", seen.deny_again);
}

#[tokio::test]
async fn wave4_model_approvals_parity() {
    let seen = parity(model_approvals_scenario).await;
    assert_eq!(seen.scarce_default, Ok((true, None, 1)));
    assert_eq!(seen.plain_default, Ok((false, None, 1)));
    assert_eq!(seen.empty_key, Err("InvalidArgument".into()));
    assert_eq!(seen.padded_key, Err("InvalidArgument".into()));
    assert_eq!(seen.foreign_env, Err("NotFound".into()));
    assert_eq!(seen.after_create, Ok((true, Some(20), 2)));
    assert_eq!(seen.after_update, Ok((false, None, 3)));
    let completed = |rc: &W4| {
        rc.as_ref()
            .is_ok_and(|r| r.phase == v1::ReceiptPhase::Completed)
    };
    assert!(completed(&seen.created) && completed(&seen.updated) && completed(&seen.unchanged));
    let rejected = |rc: &W4, code| rc.as_ref().is_ok_and(|r| r.issue == Some(code));
    assert!(
        rejected(&seen.stale, v1::IssueCode::RevisionConflict),
        "{:?}",
        seen.stale
    );
    assert_eq!(seen.zero_policy_revision, Err("InvalidArgument".into()));
    assert_eq!(seen.over_quota_pct, Err("InvalidArgument".into()));
    assert_eq!(seen.approve_empty_id, Err("InvalidArgument".into()));
    assert_eq!(seen.approve_no_binding, Err("InvalidArgument".into()));
    assert_eq!(seen.approve_zero_generation, Err("InvalidArgument".into()));
    assert!(rejected(
        &seen.approve_unknown,
        v1::IssueCode::RevisionConflict
    ));
    assert!(rejected(
        &seen.deny_empty_id,
        v1::IssueCode::InvalidArgument
    ));
    assert!(rejected(&seen.deny_unknown, v1::IssueCode::NotFound));
}

// --- 2. Account sources ---

fn custom_source(id: &str, harness: &str, upstream: &str, enabled: bool) -> v1::AccountSource {
    v1::AccountSource {
        r#ref: Some(v1::Ref {
            kind: "account_sources".into(),
            id: id.into(),
            ..Default::default()
        }),
        kind: Some(v1::AccountSourceKind::Custom as i32),
        harness_key: harness.into(),
        label: id.into(),
        priority: 0,
        enabled,
        base_url: Some("http://127.0.0.1:9999".into()),
        secret_ref: None,
        upstream_identity: upstream.into(),
        refresh_owner: Some(v1::AccountRefreshOwner::None as i32),
        home_path: None,
        generation: 1,
    }
}

fn local_source(id: &str, home: &std::path::Path) -> v1::AccountSource {
    v1::AccountSource {
        kind: Some(v1::AccountSourceKind::Local as i32),
        base_url: None,
        refresh_owner: Some(v1::AccountRefreshOwner::LocalHarness as i32),
        home_path: Some(home.to_str().expect("utf8 home").into()),
        ..custom_source(id, "codex", &format!("up-{id}"), true)
    }
}

async fn add_source(b: &Backend, source: v1::AccountSource) -> W4 {
    w4(b.client
        .add_account_source(v1::AddAccountSourceRequest {
            meta: m(env(), 0),
            source: Some(source),
            import_source_path: None,
        })
        .await)
}

async fn update_source(b: &Backend, source: v1::AccountSource) -> W4 {
    w4(b.client
        .update_account_source(v1::UpdateAccountSourceRequest {
            meta: m(env(), 0),
            source: Some(source),
        })
        .await)
}

async fn reorder_sources(b: &Backend, harness: &str, ids: &[&str]) -> W4 {
    w4(b.client
        .reorder_account_sources(v1::ReorderAccountSourcesRequest {
            meta: m(env(), 0),
            harness_key: harness.into(),
            source_ids: ids.iter().map(|id| (*id).to_owned()).collect(),
        })
        .await)
}

type SourceRow = (String, String, u32, bool, u64);

async fn list_sources(
    b: &Backend,
    filter: &str,
    page_size: u32,
    token: &str,
) -> Result<(Vec<SourceRow>, bool, String), String> {
    read(
        b.client
            .list_account_sources(v1::ListAccountSourcesRequest {
                window: Some(v1::Window {
                    filter: filter.into(),
                    ..common::window(page_size, token).expect("window")
                }),
                ..Default::default()
            })
            .await,
    )
    .map(|page| {
        let info = page.page.unwrap_or_default();
        let rows = page
            .rows
            .into_iter()
            .map(|s| {
                (
                    rid(&s.r#ref),
                    s.harness_key,
                    s.priority,
                    s.enabled,
                    s.generation,
                )
            })
            .collect();
        (rows, info.has_more, info.next_page_token)
    })
}

#[derive(Debug, PartialEq)]
struct AccountSourcesObs {
    added: Vec<W4>,
    duplicate_id: W4,
    second_enabled_alias: W4,
    disabled_alias: W4,
    unknown_provider: W4,
    mismatched_refresh_owner: W4,
    zero_generation: W4,
    missing_base_url: W4,
    unfiltered: Result<Vec<SourceRow>, String>,
    filtered: Result<Vec<SourceRow>, String>,
    pages: Vec<Vec<SourceRow>>,
    invalid_cursor: Result<Vec<SourceRow>, String>,
    rebound: W4,
    stale_generation: W4,
    upstream_change: W4,
    provider_change: W4,
    unknown_update: W4,
    disabled: W4,
    reenabled: W4,
    reordered: W4,
    after_reorder: Result<Vec<SourceRow>, String>,
    reorder_missing: W4,
    reorder_extra: W4,
    reorder_duplicate: W4,
    removed: W4,
    after_remove: Result<Vec<SourceRow>, String>,
    remove_unknown: W4,
    local_added: W4,
    local_foreign_home: W4,
    local_escaping_home: W4,
}

async fn account_sources_scenario(b: Backend) -> AccountSourcesObs {
    let accounts = b.state_dir().join("accounts").join("codex");
    let mut added = Vec::new();
    for source in [
        custom_source("src-a", "local_v1", "up-a", true),
        custom_source("src-b", "local_v1", "up-b", true),
        local_source("src-c", &accounts.join("src-c")),
    ] {
        added.push(add_source(&b, source).await);
    }
    let duplicate_id = add_source(&b, custom_source("src-a", "local_v1", "up-z", true)).await;
    let second_enabled_alias =
        add_source(&b, custom_source("src-d", "local_v1", "up-a", true)).await;
    let disabled_alias = add_source(&b, custom_source("src-e", "local_v1", "up-a", false)).await;
    let unknown_provider = add_source(&b, custom_source("src-x", "nope", "up-x", true)).await;
    let mismatched_refresh_owner = add_source(
        &b,
        v1::AccountSource {
            refresh_owner: Some(v1::AccountRefreshOwner::Cliproxy as i32),
            ..custom_source("src-x", "local_v1", "up-x", true)
        },
    )
    .await;
    let zero_generation = add_source(
        &b,
        v1::AccountSource {
            generation: 0,
            ..custom_source("src-x", "local_v1", "up-x", true)
        },
    )
    .await;
    let missing_base_url = add_source(
        &b,
        v1::AccountSource {
            base_url: None,
            ..custom_source("src-x", "local_v1", "up-x", true)
        },
    )
    .await;
    let unfiltered = list_sources(&b, "", 50, "").await.map(|p| p.0);
    let filtered = list_sources(&b, "harness_key=local_v1", 50, "")
        .await
        .map(|p| p.0);
    let mut pages = Vec::new();
    let mut token = String::new();
    loop {
        let (rows, has_more, next) = list_sources(&b, "", 1, &token).await.expect("source page");
        pages.push(rows);
        assert!(pages.len() <= 20, "source cursor never cycles");
        if !has_more {
            break;
        }
        token = next;
    }
    let invalid_cursor = list_sources(&b, "", 1, "garbage").await.map(|p| p.0);

    let rebound = update_source(
        &b,
        v1::AccountSource {
            base_url: Some("http://127.0.0.1:9998".into()),
            ..custom_source("src-b", "local_v1", "up-b", true)
        },
    )
    .await;
    let stale_generation =
        update_source(&b, custom_source("src-b", "local_v1", "up-b", true)).await;
    let current = |enabled| v1::AccountSource {
        base_url: Some("http://127.0.0.1:9998".into()),
        generation: 2,
        ..custom_source("src-b", "local_v1", "up-b", enabled)
    };
    let upstream_change = update_source(
        &b,
        v1::AccountSource {
            upstream_identity: "up-moved".into(),
            ..current(true)
        },
    )
    .await;
    let provider_change = update_source(
        &b,
        v1::AccountSource {
            harness_key: "codex".into(),
            ..current(true)
        },
    )
    .await;
    let unknown_update =
        update_source(&b, custom_source("src-nope", "local_v1", "up-n", true)).await;
    let disabled = update_source(&b, current(false)).await;
    let reenabled = update_source(&b, current(true)).await;

    let reordered = reorder_sources(
        &b,
        "local_v1",
        &["src-e", "src-b", "src-a", ACCOUNT_STUDIO_GPU],
    )
    .await;
    let after_reorder = list_sources(&b, "harness_key=local_v1", 50, "")
        .await
        .map(|p| p.0);
    let reorder_missing =
        reorder_sources(&b, "local_v1", &["src-b", "src-a", ACCOUNT_STUDIO_GPU]).await;
    let reorder_extra = reorder_sources(
        &b,
        "local_v1",
        &["src-e", "src-b", "src-a", ACCOUNT_STUDIO_GPU, "src-x"],
    )
    .await;
    let reorder_duplicate = reorder_sources(
        &b,
        "local_v1",
        &["src-e", "src-b", "src-b", "src-a", ACCOUNT_STUDIO_GPU],
    )
    .await;

    let removed = w4(b
        .client
        .remove_account_source(v1::RemoveAccountSourceRequest {
            meta: m(env(), 0),
            source_id: "src-a".into(),
        })
        .await);
    let after_remove = list_sources(&b, "harness_key=local_v1", 50, "")
        .await
        .map(|p| p.0);
    let remove_unknown = w4(b
        .client
        .remove_account_source(v1::RemoveAccountSourceRequest {
            meta: m(env(), 0),
            source_id: "src-nope".into(),
        })
        .await);
    let local_added = add_source(&b, local_source("src-local", &accounts.join("src-local"))).await;
    let local_foreign_home =
        add_source(&b, local_source("src-local-b", &accounts.join("src-local"))).await;
    let local_escaping_home = add_source(
        &b,
        local_source(
            "src-local-c",
            &accounts.join("..").join("codex").join("src-local-c"),
        ),
    )
    .await;
    b.close();
    AccountSourcesObs {
        added,
        duplicate_id,
        second_enabled_alias,
        disabled_alias,
        unknown_provider,
        mismatched_refresh_owner,
        zero_generation,
        missing_base_url,
        unfiltered,
        filtered,
        pages,
        invalid_cursor,
        rebound,
        stale_generation,
        upstream_change,
        provider_change,
        unknown_update,
        disabled,
        reenabled,
        reordered,
        after_reorder,
        reorder_missing,
        reorder_extra,
        reorder_duplicate,
        removed,
        after_remove,
        remove_unknown,
        local_added,
        local_foreign_home,
        local_escaping_home,
    }
}

#[tokio::test]
async fn wave4_account_sources_parity() {
    let seen = parity(account_sources_scenario).await;
    let issue = |rc: &W4| rc.as_ref().ok().and_then(|r| r.issue);
    assert!(seen.added.iter().all(|a| {
        a.as_ref()
            .is_ok_and(|r| r.phase == v1::ReceiptPhase::Completed)
    }));
    assert_eq!(
        issue(&seen.duplicate_id),
        Some(v1::IssueCode::RevisionConflict)
    );
    assert_eq!(
        issue(&seen.second_enabled_alias),
        Some(v1::IssueCode::GateBlocked)
    );
    assert_eq!(issue(&seen.disabled_alias), None);
    for denied in [
        &seen.unknown_provider,
        &seen.mismatched_refresh_owner,
        &seen.zero_generation,
        &seen.missing_base_url,
    ] {
        assert_eq!(denied, &Err("InvalidArgument".into()));
    }
    let seeded: Vec<SourceRow> = [
        (ACCOUNT_ANTIGRAVITY_MAIN, "antigravity", 100),
        (ACCOUNT_CLAUDE_MAX, "claude", 100),
        (ACCOUNT_CLAUDE_TEAM, "claude", 101),
        (ACCOUNT_NORTH, "codex", 100),
        (ACCOUNT_CODEX_TEAM, "codex", 101),
        (ACCOUNT_CODEX_STUDIO, "codex", 102),
        (ACCOUNT_STUDIO_GPU, "local_v1", 100),
    ]
    .map(|(id, harness, priority)| (id.to_owned(), harness.to_owned(), priority, true, 1))
    .to_vec();
    let (listed_seeds, added): (Vec<SourceRow>, Vec<SourceRow>) = seen
        .unfiltered
        .clone()
        .expect("sources")
        .into_iter()
        .partition(|row| seeded.iter().any(|seed| seed.0 == row.0));
    assert_eq!(listed_seeds, seeded);
    assert_eq!(added.len(), 4);
    assert_eq!(seen.filtered.as_ref().map(Vec::len), Ok(4));
    assert_eq!(Ok(seen.pages.concat()), seen.unfiltered);
    assert_eq!(seen.invalid_cursor, Err("InvalidArgument".into()));
    assert_eq!(
        seen.rebound
            .as_ref()
            .ok()
            .and_then(|r| r.result.as_ref())
            .map(|r| r.2),
        Some(2)
    );
    assert_eq!(
        issue(&seen.stale_generation),
        Some(v1::IssueCode::RevisionConflict)
    );
    assert_eq!(
        issue(&seen.upstream_change),
        Some(v1::IssueCode::InvalidArgument)
    );
    assert_eq!(
        issue(&seen.provider_change),
        Some(v1::IssueCode::InvalidArgument)
    );
    assert_eq!(issue(&seen.unknown_update), Some(v1::IssueCode::NotFound));
    assert_eq!(issue(&seen.disabled), None);
    assert_eq!(issue(&seen.reenabled), None);
    assert_eq!(
        seen.reordered,
        Ok(Rc {
            phase: v1::ReceiptPhase::Completed,
            revision: 1,
            result: None,
            issue: None
        })
    );
    let order = |rows: &Result<Vec<SourceRow>, String>| -> Vec<String> {
        rows.as_ref()
            .map(|r| r.iter().map(|s| s.0.clone()).collect())
            .unwrap_or_default()
    };
    assert_eq!(
        order(&seen.after_reorder),
        ["src-e", "src-b", "src-a", ACCOUNT_STUDIO_GPU]
    );
    for denied in [
        &seen.reorder_missing,
        &seen.reorder_extra,
        &seen.reorder_duplicate,
    ] {
        assert_eq!(issue(denied), Some(v1::IssueCode::InvalidArgument));
    }
    assert_eq!(issue(&seen.removed), None);
    let src_a = seen
        .after_remove
        .as_ref()
        .ok()
        .and_then(|rows| rows.iter().find(|s| s.0 == "src-a").cloned());
    assert_eq!(
        src_a.map(|s| s.3),
        Some(false),
        "a removed source stays listed, disabled"
    );
    assert_eq!(issue(&seen.remove_unknown), Some(v1::IssueCode::NotFound));
    assert_eq!(
        seen.local_added,
        Ok(Rc {
            phase: v1::ReceiptPhase::Completed,
            revision: 1,
            result: Some(("account_sources".into(), "src-local".into(), 1)),
            issue: None,
        })
    );
    assert!(
        seen.local_foreign_home.is_err() || issue(&seen.local_foreign_home).is_some(),
        "a Local home is only its own $STATE_DIR/accounts/<provider>/<account_id>: {:?}",
        seen.local_foreign_home
    );
    assert!(
        seen.local_escaping_home.is_err() || issue(&seen.local_escaping_home).is_some(),
        "{:?}",
        seen.local_escaping_home
    );
}

// --- 3. Thread read grants ---

/// A fixed client request id per call keeps the derived `trg-…` grant ids identical on both backends.
fn grant_request_id(n: u32) -> String {
    format!("0190f000-0000-7000-8000-{n:012}")
}

async fn create_grant(
    b: &Backend,
    n: u32,
    thread: &str,
    grantee: &str,
    kind: Option<v1::ThreadReadGranteeKind>,
) -> Result<v1::Receipt, ClientError> {
    b.client
        .create_thread_read_grant(v1::CreateThreadReadGrantRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: grant_request_id(n),
                ..common::meta(env(), 0).expect("meta")
            }),
            thread_id: thread.into(),
            grantee_id: grantee.into(),
            grantee_kind: kind.map(|k| k as i32),
        })
        .await
}

async fn revoke_grant(b: &Backend, grant_id: &str) -> W4 {
    w4_anon(
        &b.client
            .revoke_thread_read_grant(v1::RevokeThreadReadGrantRequest {
                meta: m(env(), 0),
                grant_id: grant_id.into(),
            })
            .await,
    )
}

type GrantRow = (String, String, String, Option<i32>, String, bool, bool);

/// One page of grants in wire order, plus its continuation token.
async fn grant_page(
    b: &Backend,
    target: v1::Target,
    direction: Option<i32>,
    page_size: u32,
    token: &str,
) -> Result<(Vec<GrantRow>, String), String> {
    read(
        b.client
            .list_thread_read_grants(v1::ListThreadReadGrantsRequest {
                window: Some(v1::Window {
                    target: Some(target),
                    direction,
                    ..common::window(page_size, token).expect("window")
                }),
            })
            .await,
    )
    .map(|page| {
        let rows = page
            .rows
            .into_iter()
            .map(|g| {
                (
                    rid(&g.r#ref),
                    g.thread_id,
                    g.grantee_id,
                    g.grantee_kind,
                    g.mission_id,
                    g.created_at.is_some(),
                    g.revoked_at.is_some(),
                )
            })
            .collect();
        let info = page.page.unwrap_or_default();
        let next = if info.has_more {
            info.next_page_token
        } else {
            String::new()
        };
        (rows, next)
    })
}

async fn list_grants(
    b: &Backend,
    target: v1::Target,
    direction: Option<i32>,
) -> Result<Vec<GrantRow>, String> {
    grant_page(b, target, direction, 50, "").await.map(|p| p.0)
}

/// Every page of size one walked to the end in `direction`, as grant ids per page.
async fn walk_grants(b: &Backend, direction: v1::Direction) -> Result<Vec<Vec<String>>, String> {
    let mut pages = Vec::new();
    let mut token = String::new();
    loop {
        let (rows, next) = grant_page(
            b,
            thread_target(THREAD_MAP_VIEW, None),
            Some(direction as i32),
            1,
            &token,
        )
        .await?;
        pages.push(rows.into_iter().map(|r| r.0).collect());
        assert!(pages.len() <= 10, "grant cursor never cycles");
        if next.is_empty() {
            return Ok(pages);
        }
        token = next;
    }
}

/// A `Window.direction` no protocol version defines.
const UNKNOWN_DIRECTION: i32 = 99;

fn thread_target(thread: &str, entity: Option<&str>) -> v1::Target {
    v1::Target {
        thread_id: Some(thread.into()),
        entity_id: entity.map(str::to_owned),
        ..env()
    }
}

#[derive(Debug, PartialEq)]
struct ThreadReadGrantsObs {
    created: W4,
    reused: W4,
    reuse_keeps_id: bool,
    principal: W4,
    empty_thread: W4,
    missing_kind: W4,
    unknown_thread: W4,
    unknown_agent: W4,
    listed: Result<Vec<GrantRow>, String>,
    forward_pages: Result<Vec<Vec<String>>, String>,
    backward_pages: Result<Vec<Vec<String>>, String>,
    disagreeing_target: Result<Vec<GrantRow>, String>,
    unknown_direction: Result<Vec<GrantRow>, String>,
    revoked: W4,
    revoked_again: W4,
    after_revoke: Result<Vec<GrantRow>, String>,
    recreated_is_new: bool,
    revoke_unknown: W4,
    revoke_empty: W4,
    third: W4,
}

async fn thread_read_grants_scenario(b: Backend) -> ThreadReadGrantsObs {
    let agent = Some(v1::ThreadReadGranteeKind::Agent);
    let created_raw = create_grant(&b, 1, THREAD_MAP_VIEW, AGENT_CLIENT, agent).await;
    let reused_raw = create_grant(&b, 2, THREAD_MAP_VIEW, AGENT_CLIENT, agent).await;
    let grant_id = result_ref(&created_raw).id;
    let reuse_keeps_id = result_ref(&reused_raw).id == grant_id;
    let principal = w4_anon(
        &create_grant(
            &b,
            3,
            THREAD_MAP_VIEW,
            "principal-guest",
            Some(v1::ThreadReadGranteeKind::Principal),
        )
        .await,
    );
    let third = w4(create_grant(
        &b,
        4,
        THREAD_MAP_VIEW,
        "principal-auditor",
        Some(v1::ThreadReadGranteeKind::Principal),
    )
    .await);
    let empty_thread = w4_anon(&create_grant(&b, 5, "", AGENT_CLIENT, agent).await);
    let missing_kind = w4_anon(&create_grant(&b, 6, THREAD_MAP_VIEW, AGENT_CLIENT, None).await);
    let unknown_thread = w4_anon(&create_grant(&b, 7, "thread-nope", AGENT_CLIENT, agent).await);
    let unknown_agent = w4_anon(&create_grant(&b, 8, THREAD_MAP_VIEW, "agent-nope", agent).await);
    let listed = list_grants(&b, thread_target(THREAD_MAP_VIEW, None), None).await;
    let forward_pages = walk_grants(&b, v1::Direction::Forward).await;
    let backward_pages = walk_grants(&b, v1::Direction::Backward).await;
    let disagreeing_target = list_grants(
        &b,
        thread_target(THREAD_MAP_VIEW, Some(THREAD_COORDINATOR)),
        None,
    )
    .await;
    let unknown_direction = list_grants(
        &b,
        thread_target(THREAD_MAP_VIEW, None),
        Some(UNKNOWN_DIRECTION),
    )
    .await;
    let revoked = revoke_grant(&b, &grant_id).await;
    let revoked_again = revoke_grant(&b, &grant_id).await;
    let after_revoke = list_grants(&b, thread_target(THREAD_MAP_VIEW, None), None).await;
    let recreated = create_grant(&b, 9, THREAD_MAP_VIEW, AGENT_CLIENT, agent).await;
    let recreated_is_new = result_ref(&recreated).id != grant_id;
    let revoke_unknown = revoke_grant(&b, "trg-nope").await;
    let revoke_empty = revoke_grant(&b, "").await;
    b.close();
    ThreadReadGrantsObs {
        created: w4_anon(&created_raw),
        reused: w4_anon(&reused_raw),
        reuse_keeps_id,
        principal,
        empty_thread,
        missing_kind,
        unknown_thread,
        unknown_agent,
        listed,
        forward_pages,
        backward_pages,
        disagreeing_target,
        unknown_direction,
        third,
        revoked,
        revoked_again,
        after_revoke,
        recreated_is_new,
        revoke_unknown,
        revoke_empty,
    }
}

#[tokio::test]
async fn wave4_thread_read_grants_parity() {
    let seen = parity(thread_read_grants_scenario).await;
    let issue = |rc: &W4| rc.as_ref().ok().and_then(|r| r.issue);
    let rev = |rc: &W4| {
        rc.as_ref()
            .ok()
            .and_then(|r| r.result.as_ref())
            .map(|r| r.2)
    };
    assert_eq!(rev(&seen.created), Some(1));
    assert_eq!(seen.created, seen.reused);
    assert!(seen.reuse_keeps_id, "an active grant is reused");
    assert_eq!(issue(&seen.principal), None);
    assert_eq!(seen.empty_thread, Err("InvalidArgument".into()));
    assert_eq!(seen.missing_kind, Err("InvalidArgument".into()));
    assert_eq!(issue(&seen.unknown_thread), Some(v1::IssueCode::NotFound));
    assert_eq!(issue(&seen.unknown_agent), Some(v1::IssueCode::NotFound));
    let ids: Vec<String> = seen
        .listed
        .as_ref()
        .map(|rows| rows.iter().map(|g| g.0.clone()).collect())
        .unwrap_or_default();
    assert_eq!(ids.len(), 3);
    assert!(
        ids.windows(2).all(|w| w[0] < w[1]),
        "wire order is by grant id: {ids:?}"
    );
    assert!(ids.iter().all(|id| id.starts_with("trg-")));
    assert_eq!(
        seen.forward_pages,
        Ok(ids.iter().map(|id| vec![id.clone()]).collect())
    );
    assert_eq!(
        seen.backward_pages,
        Ok(ids.iter().rev().map(|id| vec![id.clone()]).collect())
    );
    assert_eq!(issue(&seen.third), None);
    assert_eq!(seen.disagreeing_target, Err("InvalidArgument".into()));
    assert_eq!(seen.unknown_direction, Err("InvalidArgument".into()));
    assert_eq!(rev(&seen.revoked), Some(2));
    assert_eq!(seen.revoked, seen.revoked_again);
    assert!(
        seen.after_revoke
            .as_ref()
            .is_ok_and(|rows| rows.iter().any(|g| g.2 == AGENT_CLIENT && g.6))
    );
    assert!(seen.recreated_is_new, "a revoked grant is never revived");
    assert_eq!(issue(&seen.revoke_unknown), Some(v1::IssueCode::NotFound));
    assert_eq!(issue(&seen.revoke_empty), Some(v1::IssueCode::NotFound));
}

// --- 4. AdoptAgent ---

async fn adopt(b: &Backend, target: v1::Target, agent_id: &str) -> W4 {
    w4(b.client
        .adopt_agent(v1::AdoptAgentRequest {
            meta: m(target, 0),
            agent_id: agent_id.into(),
        })
        .await)
}

#[derive(Debug, PartialEq)]
struct AdoptObs {
    unknown_node: W4,
    wrong_mission: W4,
    done_node: W4,
    watcher: W4,
    nested_lead: W4,
    waiting_lead: W4,
    ui_grant: W4,
    ui_scope_blocked: W4,
    adopted: W4,
    owner: String,
    replayed: W4,
    second_agent: W4,
    running_ui_grant: W4,
    running_plain_grant: W4,
    owned_ui_spawned: bool,
    owned_ui_blocked: W4,
}

async fn adopt_scenario(kind: Kind) -> AdoptObs {
    let repo = TempRepo::new("adopt");
    let b = backend_with(kind, Some(&repo.0)).await;
    add_lane(&b, "w4-adopt").await;
    add_lane(&b, "w4-adopt-ui").await;
    let unknown_node = adopt(&b, node_target("node-nope"), AGENT_QUALITY).await;
    let wrong_mission = adopt(
        &b,
        v1::Target {
            mission_id: Some(MISSION_SEARCH.into()),
            ..node_target("w4-adopt")
        },
        AGENT_QUALITY,
    )
    .await;
    let done_node = adopt(&b, node_target(NODE_POSITION_EVENT), AGENT_QUALITY).await;
    let watcher = adopt(&b, node_target("w4-adopt"), AGENT_PR_WATCH).await;
    let nested_lead = adopt(&b, node_target("w4-adopt"), AGENT_EVENTS).await;
    let waiting_lead = adopt(&b, node_target("w4-adopt"), AGENT_CLIENT).await;
    let ui_grant = grant(&b, "w4-adopt-ui", &["web/src/w4/Map.tsx"]).await;
    let ui_scope_blocked = adopt(&b, node_target("w4-adopt-ui"), AGENT_QUALITY).await;
    let adopted = adopt(&b, node_target("w4-adopt"), AGENT_QUALITY).await;
    let owner = until(&b.store, |s| {
        s.plan_nodes
            .get("w4-adopt")
            .is_some_and(|n| n.owner == AGENT_QUALITY)
    })
    .await
    .plan_nodes["w4-adopt"]
        .owner
        .clone();
    let replayed = adopt(&b, node_target("w4-adopt"), AGENT_QUALITY).await;
    let second_agent = adopt(&b, node_target("w4-adopt"), AGENT_MAP_VIEW).await;
    let running_ui_grant = grant(&b, "w4-adopt", &["web/src/w4/Running.tsx"]).await;
    let running_plain_grant = grant(&b, "w4-adopt", &["server/src/w4_running.rs"]).await;
    add_lane(&b, "w4-adopt-owned").await;
    let spawned = b
        .client
        .spawn(v1::SpawnRequest {
            meta: m(env(), 0),
            parent_id: AGENT_COORDINATOR.into(),
            role_key: "worker".into(),
            owned_files: vec!["web/src/w4/Owned.tsx".into()],
            ..Default::default()
        })
        .await;
    let owned_ui_spawned = spawned
        .as_ref()
        .is_ok_and(|r| phase(r) != v1::ReceiptPhase::Rejected);
    let owned_ui_blocked = match spawned.as_ref().ok().and_then(|r| r.result.clone()) {
        Some(agent) => adopt(&b, node_target("w4-adopt-owned"), &agent.id).await,
        None => Err("no spawned agent".into()),
    };
    b.close();
    AdoptObs {
        unknown_node,
        wrong_mission,
        done_node,
        watcher,
        nested_lead,
        waiting_lead,
        ui_grant,
        ui_scope_blocked,
        adopted,
        owner,
        replayed,
        second_agent,
        running_ui_grant,
        running_plain_grant,
        owned_ui_spawned,
        owned_ui_blocked,
    }
}

#[tokio::test]
async fn wave4_adopt_agent_parity() {
    let seen = parity_by_kind(adopt_scenario).await;
    let issue = |rc: &W4| rc.as_ref().ok().and_then(|r| r.issue);
    assert_eq!(issue(&seen.unknown_node), Some(v1::IssueCode::NotFound));
    assert_eq!(issue(&seen.wrong_mission), Some(v1::IssueCode::NotFound));
    assert_eq!(issue(&seen.done_node), Some(v1::IssueCode::GateBlocked));
    assert_eq!(issue(&seen.watcher), Some(v1::IssueCode::PermissionDenied));
    assert_eq!(
        issue(&seen.nested_lead),
        Some(v1::IssueCode::PermissionDenied)
    );
    assert_eq!(issue(&seen.waiting_lead), Some(v1::IssueCode::GateBlocked));
    assert_eq!(issue(&seen.ui_grant), None);
    assert_eq!(
        issue(&seen.ui_scope_blocked),
        Some(v1::IssueCode::GateBlocked)
    );
    let adopted = seen.adopted.as_ref().expect("adopt receipt");
    assert_eq!(adopted.phase, v1::ReceiptPhase::Completed);
    assert_eq!(
        adopted
            .result
            .as_ref()
            .map(|r| (r.0.as_str(), r.1.as_str())),
        Some(("plan_adoptions", "w4-adopt"))
    );
    assert_eq!(seen.owner, AGENT_QUALITY);
    assert_eq!(seen.replayed, seen.adopted, "a retried adoption replays");
    assert_eq!(
        issue(&seen.second_agent),
        Some(v1::IssueCode::RevisionConflict)
    );
    assert_eq!(
        issue(&seen.running_ui_grant),
        Some(v1::IssueCode::GateBlocked),
        "a running lane's UI grant needs the DesignGate"
    );
    assert_eq!(issue(&seen.running_plain_grant), None);
    assert!(seen.owned_ui_spawned);
    assert_eq!(
        issue(&seen.owned_ui_blocked),
        Some(v1::IssueCode::GateBlocked),
        "an adopter's declared UI files count as UI scope"
    );
}

// --- 5. DesignGate ---

type GateView = Result<
    (
        Option<i32>,
        Option<(String, u64, String)>,
        bool,
        Option<String>,
    ),
    String,
>;

async fn gate(b: &Backend, target: v1::Target) -> GateView {
    read(b.client.get_design_gate(target).await).map(|g| {
        (
            g.state,
            g.artifact.map(|a| {
                (
                    a.r#ref.map(|r| r.kind).unwrap_or_default(),
                    a.revision,
                    a.content_digest,
                )
            }),
            g.decided_by.is_some(),
            g.reason,
        )
    })
}

async fn attach(b: &Backend, node_id: &str, path: &str, digest: &str) -> W4 {
    w4(b.client
        .attach_design(v1::AttachDesignRequest {
            meta: m(node_target(node_id), 0),
            source: Some(v1::attach_design_request::Source::Path(path.into())),
            content_digest: digest.into(),
        })
        .await)
}

async fn approve_design(
    b: &Backend,
    node_id: &str,
    reviewed: u64,
    revision: u64,
    digest: &str,
) -> W4 {
    w4(b.client
        .approve_design(v1::ApproveDesignRequest {
            meta: m(node_target(node_id), reviewed),
            artifact_revision: revision,
            content_digest: digest.into(),
        })
        .await)
}

async fn revise_design(b: &Backend, node_id: &str, reviewed: u64, revision: u64) -> W4 {
    w4(b.client
        .revise_design(v1::ReviseDesignRequest {
            meta: m(node_target(node_id), reviewed),
            artifact_revision: revision,
            feedback: "tighten spacing".into(),
        })
        .await)
}

async fn waive(b: &Backend, node_id: &str, reviewed: u64, reason: &str) -> W4 {
    w4(b.client
        .waive_design_gate(v1::WaiveDesignGateRequest {
            meta: m(node_target(node_id), reviewed),
            reason: reason.into(),
        })
        .await)
}

/// Digest of the bundle that holds only `path`.
fn design_digest(path: &str, source: &[u8]) -> String {
    let files = std::collections::BTreeMap::from([(path.to_owned(), source.to_vec())]);
    akort_design_host::DesignBundle::new(path, files)
        .expect("bundle")
        .digest()
}

const DESIGN: &[u8] = b"frame \"Map\" id=\"home\" w=400 h=800 {\n}\n";
const DESIGN_PATH: &str = "design/map.akd";
const WAIVER_REASON: &str = "backend-only lane, no visual change";

#[derive(Debug, PartialEq)]
struct DesignGateObs {
    initial: GateView,
    unknown_node: GateView,
    missing_entity: GateView,
    conflicting_ids: GateView,
    attach_without_root: W4,
    attach_bad_suffix: W4,
    attach_bad_digest_format: W4,
    attach_missing_file: W4,
    attach_digest_mismatch: W4,
    attached: W4,
    pending: GateView,
    approve_wrong_reviewed: W4,
    approve_wrong_artifact: W4,
    approve_wrong_digest: W4,
    approved: W4,
    after_approve: GateView,
    approve_again: W4,
    revised: W4,
    after_revise: GateView,
    revise_again: W4,
    waive_empty: W4,
    waived: W4,
    after_waive: GateView,
    revised_from_waiver: W4,
    after_waiver_revise: GateView,
    rewaived: W4,
    structural_bump: W4,
    after_bump: GateView,
}

async fn design_gate_scenario(b: Backend) -> DesignGateObs {
    let repo = TempRepo::new("design");
    let digest = design_digest(DESIGN_PATH, DESIGN);
    let node = "w4-design";
    add_lane(&b, node).await;
    let initial = gate(&b, gate_target(node)).await;
    let unknown_node = gate(&b, gate_target("node-nope")).await;
    let missing_entity = gate(&b, env()).await;
    let conflicting_ids = gate(
        &b,
        v1::Target {
            node_id: Some(NODE_MAP_VIEW.into()),
            ..gate_target(node)
        },
    )
    .await;
    let attach_without_root = attach(&b, node, DESIGN_PATH, &digest).await;
    b.put_design_file(&repo.0, DESIGN_PATH, DESIGN).await;
    b.bind_project_root(PROJECT_ATLAS, &repo.0).await;
    let attach_bad_suffix = attach(&b, node, "design/map.json", &digest).await;
    let attach_bad_digest_format = attach(&b, node, DESIGN_PATH, "ABC").await;
    let attach_missing_file = attach(&b, node, "design/none.akd", &digest).await;
    let attach_digest_mismatch = attach(&b, node, DESIGN_PATH, OTHER_DIGEST).await;
    let attached = attach(&b, node, DESIGN_PATH, &digest).await;
    let pending = gate(&b, gate_target(node)).await;

    let reviewed = plan_node(&b, node).await.structural_revision;
    let approve_wrong_reviewed = approve_design(&b, node, reviewed + 1, 1, &digest).await;
    let approve_wrong_artifact = approve_design(&b, node, reviewed, 9, &digest).await;
    let approve_wrong_digest = approve_design(&b, node, reviewed, 1, OTHER_DIGEST).await;
    let approved = approve_design(&b, node, reviewed, 1, &digest).await;
    let after_approve = gate(&b, gate_target(node)).await;
    let approve_again = approve_design(&b, node, reviewed, 1, &digest).await;
    let revised = revise_design(&b, node, reviewed, 1).await;
    let after_revise = gate(&b, gate_target(node)).await;
    let revise_again = revise_design(&b, node, reviewed, 2).await;
    let waive_empty = waive(&b, node, reviewed, "   ").await;
    let waived = waive(&b, node, reviewed, WAIVER_REASON).await;
    let after_waive = gate(&b, gate_target(node)).await;
    let waived_rev = waived.as_ref().map_or(0, |r| r.revision);
    let revised_from_waiver = revise_design(&b, node, reviewed, waived_rev).await;
    let after_waiver_revise = gate(&b, gate_target(node)).await;
    let rewaived = waive(&b, node, reviewed, WAIVER_REASON).await;
    let structural_bump = grant(&b, node, &["server/src/w4_design.rs"]).await;
    let after_bump = gate(&b, gate_target(node)).await;
    b.close();
    DesignGateObs {
        initial,
        unknown_node,
        missing_entity,
        conflicting_ids,
        attach_without_root,
        attach_bad_suffix,
        attach_bad_digest_format,
        attach_missing_file,
        attach_digest_mismatch,
        attached,
        pending,
        approve_wrong_reviewed,
        approve_wrong_artifact,
        approve_wrong_digest,
        approved,
        after_approve,
        approve_again,
        revised,
        after_revise,
        revise_again,
        waive_empty,
        waived,
        after_waive,
        revised_from_waiver,
        after_waiver_revise,
        rewaived,
        structural_bump,
        after_bump,
    }
}

async fn grant_at(
    b: &Backend,
    node_id: &str,
    ownership_version: u64,
    path: &str,
) -> Result<v1::Receipt, ClientError> {
    let node = plan_node(b, node_id).await;
    b.client
        .grant_files(v1::GrantFilesRequest {
            meta: m(node_target(node_id), node.revision),
            repo_id: "atlas-app".into(),
            ownership_version,
            paths: vec![path.into()],
            batch_ref: None,
        })
        .await
}

async fn ownership_after(b: &Backend, node_id: &str, before: u64) -> u64 {
    let id = node_id.to_owned();
    until(&b.store, move |s| {
        s.plan_nodes
            .get(&id)
            .is_some_and(|n| n.ownership_version > before)
    })
    .await
    .plan_nodes[node_id]
        .ownership_version
}

/// A rejected grant's issue code plus the ownership version it reports as current.
type StaleGrant = Result<(Option<v1::IssueCode>, Option<u64>), String>;

fn stale_grant(result: &Result<v1::Receipt, ClientError>) -> StaleGrant {
    result
        .as_ref()
        .map(|r| {
            (
                issue_code(r),
                r.issue.as_ref().and_then(|i| i.current_revision),
            )
        })
        .map_err(variant)
}

#[derive(Debug, PartialEq)]
struct OwnershipObs {
    seeded: u64,
    granted: W4,
    after_grant: u64,
    lock_versions: Vec<(String, u64)>,
    stale_before_release: StaleGrant,
    released: W4,
    after_release: u64,
    stale_after_release: StaleGrant,
}

async fn ownership_scenario(b: Backend) -> OwnershipObs {
    let node = "w4-ownership";
    add_lane(&b, node).await;
    let seeded = plan_node(&b, node).await.ownership_version;
    let granted_raw = grant_at(&b, node, seeded, "server/src/w4_owned.rs").await;
    let granted = w4_anon(&granted_raw).map(|rc| Rc { result: None, ..rc });
    let after_grant = ownership_after(&b, node, seeded).await;
    let mut lock_versions: Vec<(String, u64)> = read(
        b.client
            .list_file_locks(v1::ListFileLocksRequest {
                window: window(50, ""),
                repo_id: "atlas-app".into(),
            })
            .await,
    )
    .expect("file locks")
    .rows
    .into_iter()
    .filter(|l| l.holder_lane_id == node)
    .map(|l| (l.canonical_path, l.ownership_version))
    .collect();
    lock_versions.sort();
    let stale_before_release =
        stale_grant(&grant_at(&b, node, seeded, "server/src/w4_stale.rs").await);
    let released = w4_anon(
        &b.client
            .release_files(v1::ReleaseFilesRequest {
                meta: m(node_target(node), 0),
                grant_ref: Some(result_ref(&granted_raw)),
                repo_id: "atlas-app".into(),
                ownership_version: after_grant,
            })
            .await,
    )
    .map(|rc| Rc { result: None, ..rc });
    let after_release = ownership_after(&b, node, after_grant).await;
    let stale_after_release =
        stale_grant(&grant_at(&b, node, after_grant, "server/src/w4_stale.rs").await);
    b.close();
    OwnershipObs {
        seeded,
        granted,
        after_grant,
        lock_versions,
        stale_before_release,
        released,
        after_release,
        stale_after_release,
    }
}

#[tokio::test]
async fn wave4_grant_ownership_version_parity() {
    let seen = parity(ownership_scenario).await;
    assert_eq!(seen.after_grant, seen.seeded + 1);
    assert_eq!(
        seen.lock_versions,
        vec![("server/src/w4_owned.rs".to_owned(), seen.after_grant)]
    );
    assert_eq!(
        seen.stale_before_release,
        Ok((
            Some(v1::IssueCode::RevisionConflict),
            Some(seen.after_grant)
        ))
    );
    assert_eq!(seen.after_release, seen.after_grant + 1);
    assert_eq!(
        seen.stale_after_release,
        Ok((
            Some(v1::IssueCode::RevisionConflict),
            Some(seen.after_release)
        ))
    );
}

#[tokio::test]
async fn wave4_design_gate_parity() {
    let seen = parity(design_gate_scenario).await;
    let state = |g: &GateView| {
        g.as_ref()
            .ok()
            .and_then(|g| g.0)
            .and_then(|s| v1::DesignGateState::try_from(s).ok())
    };
    let issue = |rc: &W4| rc.as_ref().ok().and_then(|r| r.issue);
    assert_eq!(state(&seen.initial), Some(v1::DesignGateState::Pending));
    assert_eq!(seen.unknown_node, Err("InvalidPageCut".into()));
    assert_eq!(seen.missing_entity, Err("InvalidArgument".into()));
    assert_eq!(seen.conflicting_ids, Err("InvalidArgument".into()));
    assert_eq!(
        issue(&seen.attach_without_root),
        Some(v1::IssueCode::Unsupported)
    );
    assert_eq!(seen.attach_bad_suffix, Err("InvalidArgument".into()));
    assert_eq!(seen.attach_bad_digest_format, Err("InvalidArgument".into()));
    assert_eq!(
        issue(&seen.attach_missing_file),
        Some(v1::IssueCode::NotFound)
    );
    assert_eq!(
        issue(&seen.attach_digest_mismatch),
        Some(v1::IssueCode::RevisionConflict)
    );
    assert_eq!(seen.attached.as_ref().map(|r| r.revision), Ok(1));
    assert_eq!(state(&seen.pending), Some(v1::DesignGateState::Pending));
    for stale in [
        &seen.approve_wrong_reviewed,
        &seen.approve_wrong_artifact,
        &seen.approve_wrong_digest,
    ] {
        assert_eq!(issue(stale), Some(v1::IssueCode::RevisionConflict));
    }
    assert_eq!(issue(&seen.approved), None);
    assert_eq!(
        state(&seen.after_approve),
        Some(v1::DesignGateState::Approved)
    );
    assert_eq!(
        issue(&seen.approve_again),
        Some(v1::IssueCode::RevisionConflict)
    );
    assert_eq!(issue(&seen.revised), None);
    assert_eq!(state(&seen.after_revise), Some(v1::DesignGateState::Revise));
    assert_eq!(
        issue(&seen.revise_again),
        Some(v1::IssueCode::RevisionConflict)
    );
    assert!(
        issue(&seen.waive_empty) == Some(v1::IssueCode::InvalidArgument)
            || seen.waive_empty == Err("InvalidArgument".into())
    );
    assert_eq!(issue(&seen.waived), None);
    assert_eq!(state(&seen.after_waive), Some(v1::DesignGateState::Waived));
    let reason = seen
        .after_waive
        .as_ref()
        .ok()
        .and_then(|g| g.3.clone())
        .unwrap_or_default();
    assert!(
        reason.starts_with("sha256:") && !reason.contains(WAIVER_REASON),
        "{reason}"
    );
    assert_eq!(issue(&seen.revised_from_waiver), None);
    assert_eq!(
        state(&seen.after_waiver_revise),
        Some(v1::DesignGateState::Revise)
    );
    assert_eq!(issue(&seen.rewaived), None);
    assert_eq!(issue(&seen.structural_bump), None);
    assert_eq!(
        state(&seen.after_bump),
        Some(v1::DesignGateState::Pending),
        "a structural change reopens a waiver"
    );
}

#[derive(Debug, PartialEq)]
struct DesignAdmissionObs {
    wrong_env: GateView,
    ui_grant_idle: W4,
    run_blocked: (v1::ReceiptPhase, u64),
    waived: W4,
    run_open: (v1::ReceiptPhase, u64),
    running_ui_grant: W4,
    running_plain_grant: W4,
}

async fn run_lane(b: &Backend, node_id: &str) -> (v1::ReceiptPhase, u64) {
    let receipt = b
        .store
        .run_ready(MISSION_LIVE, vec![node_id.into()])
        .await
        .expect("run_ready");
    (phase(&receipt), receipt.revision)
}

async fn design_admission_scenario(b: Backend) -> DesignAdmissionObs {
    let node = "w4-run-ui";
    add_lane(&b, node).await;
    let wrong_env = gate(
        &b,
        v1::Target {
            environment_id: "env-nowhere".into(),
            ..gate_target(node)
        },
    )
    .await;
    let ui_grant_idle = grant(&b, node, &["web/src/w4/Ready.tsx"]).await;
    let run_blocked = run_lane(&b, node).await;
    let reviewed = plan_node(&b, node).await.structural_revision;
    let waived = waive(&b, node, reviewed, WAIVER_REASON).await;
    let run_open = run_lane(&b, node).await;
    let running_ui_grant = grant(&b, node, &["web/src/w4/More.tsx"]).await;
    let running_plain_grant = grant(&b, node, &["server/src/w4_more.rs"]).await;
    b.close();
    DesignAdmissionObs {
        wrong_env,
        ui_grant_idle,
        run_blocked,
        waived,
        run_open,
        running_ui_grant,
        running_plain_grant,
    }
}

#[tokio::test]
async fn wave4_design_gate_admission_parity() {
    let seen = parity(design_admission_scenario).await;
    let issue = |rc: &W4| rc.as_ref().ok().and_then(|r| r.issue);
    assert_eq!(seen.wrong_env, Err("NotFound".into()));
    assert_eq!(issue(&seen.ui_grant_idle), None);
    assert_eq!(
        seen.run_blocked,
        (v1::ReceiptPhase::Accepted, 0),
        "RunReady launches no UI lane without a DesignGate"
    );
    assert_eq!(issue(&seen.waived), None);
    assert_eq!(seen.run_open, (v1::ReceiptPhase::Accepted, 1));
    assert_eq!(
        issue(&seen.running_ui_grant),
        Some(v1::IssueCode::GateBlocked),
        "a running lane's UI-expanding grant needs a binding at the resulting revision"
    );
    assert_eq!(issue(&seen.running_plain_grant), None);
}

// --- 6. Import pipeline ---

fn import_meta(mission: Option<&str>, expected_revision: u64) -> Option<v1::CommandMeta> {
    m(
        v1::Target {
            mission_id: mission.map(str::to_owned),
            ..env()
        },
        expected_revision,
    )
}

async fn preview(
    b: &Backend,
    kind: &str,
    path: &str,
    mission: Option<&str>,
) -> Result<v1::Receipt, ClientError> {
    b.client
        .preview_import(v1::PreviewImportRequest {
            meta: import_meta(mission, 0),
            source_ref: Some(v1::Ref {
                kind: kind.into(),
                id: path.into(),
                ..Default::default()
            }),
        })
        .await
}

fn manifest(r: &Result<v1::Receipt, ClientError>) -> Option<v1::Ref> {
    r.as_ref().ok().and_then(|r| r.result.clone())
}

async fn stage(
    b: &Backend,
    manifest: Option<v1::Ref>,
    expected: u64,
    policy: Option<v1::DuplicatePolicy>,
) -> W4 {
    w4_anon(
        &b.client
            .stage_import(v1::StageImportRequest {
                meta: import_meta(None, expected),
                manifest_ref: manifest,
                duplicate_policy: policy.map(|p| p as i32),
                selected_item_ids: Vec::new(),
            })
            .await,
    )
}

async fn commit(
    b: &Backend,
    manifest: Option<v1::Ref>,
    expected: u64,
) -> Result<v1::Receipt, ClientError> {
    b.client
        .commit_import(v1::CommitImportRequest {
            meta: import_meta(None, expected),
            manifest_ref: manifest,
        })
        .await
}

async fn cancel(b: &Backend, manifest: Option<v1::Ref>, expected: u64) -> W4 {
    w4_anon(
        &b.client
            .cancel_import(v1::CancelImportRequest {
                meta: import_meta(None, expected),
                manifest_ref: manifest,
            })
            .await,
    )
}

async fn remove_import(b: &Backend, copy: v1::Ref, expected: u64) -> W4 {
    w4_anon(
        &b.client
            .remove_import(v1::RemoveImportRequest {
                meta: import_meta(None, expected),
                copy_ref: Some(copy),
            })
            .await,
    )
}

type ImportRows = Result<Vec<(bool, Option<i32>, u64, u64)>, String>;
type ItemRows = Result<Vec<(bool, Option<i32>, Option<String>)>, String>;

/// `(is_ours, status, item_count, duplicate_count)` per manifest row.
async fn imports(b: &Backend, ours: &str) -> ImportRows {
    read(
        b.client
            .list_imports(v1::ListImportsRequest {
                window: common::window(50, ""),
            })
            .await,
    )
    .map(|page| {
        page.rows
            .into_iter()
            .map(|r| {
                (
                    rid(&r.r#ref) == ours,
                    r.status,
                    r.item_count,
                    r.duplicate_count,
                )
            })
            .collect()
    })
}

/// `(source_path_is_repo, disposition, copy_ref kind)` per item.
async fn import_items(b: &Backend, manifest: Option<v1::Ref>, repo: &str) -> ItemRows {
    read(
        b.client
            .list_import_items(v1::ListImportItemsRequest {
                window: common::window(50, ""),
                manifest_ref: manifest,
            })
            .await,
    )
    .map(|page| {
        page.rows
            .into_iter()
            .map(|i| {
                (
                    i.source_path == repo,
                    i.disposition,
                    i.copy_ref.map(|c| c.kind),
                )
            })
            .collect()
    })
}

#[derive(Debug, PartialEq)]
struct ImportObs {
    bad_kind: W4,
    missing_source: W4,
    unknown_mission: W4,
    previewed: W4,
    listed: ImportRows,
    items: ItemRows,
    stage_wrong_revision: W4,
    stage_replace: W4,
    commit_unstaged: W4,
    staged: W4,
    committed: W4,
    cancel_committed: W4,
    committed_items: ItemRows,
    remove_bad_kind: W4,
    remove_unknown_copy: W4,
    removed: W4,
    cancel_previewed: W4,
    cancelled_listed: ImportRows,
    mutated_stage: W4,
    relative_path: W4,
    parent_path: W4,
    items_missing_manifest: ItemRows,
    items_wrong_kind: ItemRows,
    imports_unknown_direction: Result<usize, String>,
    items_unknown_direction: Result<usize, String>,
    session: SessionImportObs,
}

/// `(ordinal, role, label, text)` per imported turn, plus the parsed `import:v1:` scope.
type SessionTurns = Result<Vec<(u64, Option<i32>, Option<String>, String)>, String>;

#[derive(Debug, PartialEq)]
struct SessionImportObs {
    previewed: W4,
    staged: W4,
    committed: W4,
    turns: SessionTurns,
    scope_matches_manifest: bool,
    scope: Option<(String, Option<String>, bool)>,
    removed: W4,
    after_remove: SessionTurns,
}

async fn session_turns(b: &Backend, thread_id: &str) -> (SessionTurns, Vec<String>) {
    let page = read(
        b.client
            .list_transcript(v1::ListTranscriptRequest {
                window: Some(v1::Window {
                    target: Some(v1::Target {
                        thread_id: Some(thread_id.into()),
                        ..env()
                    }),
                    ..common::window(50, "").expect("window")
                }),
                ..Default::default()
            })
            .await,
    );
    let mut authors = Vec::new();
    let turns = page.map(|page| {
        page.rows
            .into_iter()
            .filter_map(|item| match item.body {
                Some(v1::transcript_item::Body::Text(text)) => {
                    authors.push(text.author_id);
                    Some((item.ordinal, text.author_role, text.author_label, text.text))
                }
                _ => None,
            })
            .collect()
    });
    (turns, authors)
}

async fn session_import_scenario(b: &Backend, dir: &std::path::Path) -> SessionImportObs {
    let path = dir.join("session.jsonl");
    let lines = vec![
        r#"{"role":"user","content":"Plan the map view"}"#.to_owned(),
        r#"{"type":"system","content":"ignored"}"#.to_owned(),
        r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Start with tiles"}]}}"#.to_owned(),
    ];
    b.seed_import_session(&path, &lines).await;
    let session_path = path.to_str().expect("utf8 session").to_owned();
    let previewed_raw = preview(b, "session", &session_path, Some(MISSION_LIVE)).await;
    let manifest_ref = manifest(&previewed_raw);
    let staged = stage(b, manifest_ref.clone(), 1, None).await;
    let committed_raw = commit(b, manifest_ref.clone(), 2).await;
    let copy = manifest(&committed_raw).unwrap_or_default();
    let (turns, authors) = session_turns(b, &copy.id).await;
    let scope = authors.first().and_then(|author| {
        let json: serde_json::Value =
            serde_json::from_str(author.strip_prefix("import:v1:")?).ok()?;
        Some(json)
    });
    let scope_matches_manifest = authors.iter().all(|a| Some(a) == authors.first())
        && scope.as_ref().and_then(|s| s["import_id"].as_str())
            == manifest_ref.as_ref().map(|m| m.id.as_str());
    let scope = scope.map(|s| {
        (
            s["creator"].as_str().unwrap_or_default().to_owned(),
            s["mission_id"].as_str().map(str::to_owned),
            s["scrubbed"].as_bool().unwrap_or_default(),
        )
    });
    let removed = remove_import(b, copy.clone(), 3).await;
    let (after_remove, _) = session_turns(b, &copy.id).await;
    SessionImportObs {
        previewed: w4_anon(&previewed_raw),
        staged,
        committed: w4_anon(&committed_raw).map(|rc| Rc {
            result: rc.result.map(|(kind, _, rev)| (kind, String::new(), rev)),
            ..rc
        }),
        turns,
        scope_matches_manifest,
        scope,
        removed,
        after_remove,
    }
}

fn unknown_direction_window() -> Option<v1::Window> {
    Some(v1::Window {
        direction: Some(UNKNOWN_DIRECTION),
        ..common::window(50, "").expect("window")
    })
}

async fn import_scenario(b: Backend) -> ImportObs {
    let repo = TempRepo::new("import");
    let path = repo.0.to_str().expect("utf8 repo").to_owned();
    b.seed_import_repo(&repo.0, 1).await;
    let bad_kind = w4_anon(&preview(&b, "zip", &path, None).await);
    let missing_source = w4_anon(&preview(&b, "repo", &format!("{path}-missing"), None).await);
    let unknown_mission = w4_anon(&preview(&b, "repo", &path, Some("mission-nope")).await);

    let previewed_raw = preview(&b, "repo", &path, Some(MISSION_LIVE)).await;
    let first = manifest(&previewed_raw);
    let ours = first.as_ref().map(|r| r.id.clone()).unwrap_or_default();
    let listed = imports(&b, &ours).await;
    let items = import_items(&b, first.clone(), &path).await;
    let stage_wrong_revision = stage(&b, first.clone(), 0, None).await;
    let stage_replace = stage(&b, first.clone(), 1, Some(v1::DuplicatePolicy::Replace)).await;
    let commit_unstaged = w4_anon(&commit(&b, first.clone(), 1).await);
    let staged = stage(&b, first.clone(), 1, Some(v1::DuplicatePolicy::Skip)).await;
    let committed_raw = commit(&b, first.clone(), 2).await;
    let cancel_committed = cancel(&b, first.clone(), 3).await;
    let committed_items = import_items(&b, first.clone(), &path).await;
    let copy = manifest(&committed_raw).unwrap_or_default();
    let remove_bad_kind = remove_import(
        &b,
        v1::Ref {
            kind: "zip".into(),
            ..copy.clone()
        },
        3,
    )
    .await;
    let remove_unknown_copy = remove_import(
        &b,
        v1::Ref {
            id: "project-nope".into(),
            ..copy.clone()
        },
        3,
    )
    .await;
    let removed = remove_import(&b, copy, 3).await;

    let second = manifest(&preview(&b, "repo", &path, None).await);
    let cancel_previewed = cancel(&b, second.clone(), 1).await;
    let cancelled_listed = imports(&b, &second.map(|r| r.id).unwrap_or_default()).await;

    let third = manifest(&preview(&b, "repo", &path, None).await);
    b.seed_import_repo(&repo.0, 2).await;
    let mutated_stage = stage(&b, third, 1, None).await;
    let relative_path = w4_anon(&preview(&b, "repo", "relative/repo", None).await);
    let parent_path = w4_anon(&preview(&b, "session", &format!("{path}/../x.jsonl"), None).await);
    let items_missing_manifest = import_items(&b, None, &path).await;
    let items_wrong_kind = import_items(
        &b,
        Some(v1::Ref {
            kind: "projects".into(),
            ..first.clone().unwrap_or_default()
        }),
        &path,
    )
    .await;
    let imports_unknown_direction = read(
        b.client
            .list_imports(v1::ListImportsRequest {
                window: unknown_direction_window(),
            })
            .await,
    )
    .map(|p| p.rows.len());
    let items_unknown_direction = read(
        b.client
            .list_import_items(v1::ListImportItemsRequest {
                window: unknown_direction_window(),
                manifest_ref: first.clone(),
            })
            .await,
    )
    .map(|p| p.rows.len());
    let session_dir = TempRepo::new("import-session");
    let session = session_import_scenario(&b, &session_dir.0).await;
    b.close();
    ImportObs {
        bad_kind,
        missing_source,
        unknown_mission,
        previewed: w4_anon(&previewed_raw),
        listed,
        items,
        stage_wrong_revision,
        stage_replace,
        commit_unstaged,
        staged,
        committed: w4_anon(&committed_raw),
        cancel_committed,
        committed_items,
        remove_bad_kind,
        remove_unknown_copy,
        removed,
        cancel_previewed,
        cancelled_listed,
        mutated_stage,
        relative_path,
        parent_path,
        items_missing_manifest,
        items_wrong_kind,
        imports_unknown_direction,
        items_unknown_direction,
        session,
    }
}

#[tokio::test]
async fn wave4_import_pipeline_parity() {
    let seen = parity(import_scenario).await;
    let issue = |rc: &W4| rc.as_ref().ok().and_then(|r| r.issue);
    let rev = |rc: &W4| rc.as_ref().map_or(0, |r| r.revision);
    assert_eq!(issue(&seen.bad_kind), Some(v1::IssueCode::InvalidArgument));
    assert_eq!(issue(&seen.missing_source), Some(v1::IssueCode::NotFound));
    assert_eq!(issue(&seen.unknown_mission), Some(v1::IssueCode::NotFound));
    assert_eq!((issue(&seen.previewed), rev(&seen.previewed)), (None, 1));
    assert!(seen.listed.as_ref().is_ok_and(|rows| {
        rows.iter()
            .any(|r| r.0 && r.1 == Some(v1::ImportStatus::Previewed as i32))
    }));
    assert_eq!(
        seen.items,
        Ok(vec![(
            true,
            Some(v1::ImportItemDisposition::New as i32),
            None
        )])
    );
    assert_eq!(
        issue(&seen.stage_wrong_revision),
        Some(v1::IssueCode::RevisionConflict)
    );
    assert_eq!(issue(&seen.stage_replace), Some(v1::IssueCode::Unsupported));
    assert_eq!(
        issue(&seen.commit_unstaged),
        Some(v1::IssueCode::RevisionConflict)
    );
    assert_eq!((issue(&seen.staged), rev(&seen.staged)), (None, 2));
    assert_eq!((issue(&seen.committed), rev(&seen.committed)), (None, 3));
    assert_eq!(
        seen.committed
            .as_ref()
            .ok()
            .and_then(|r| r.result.as_ref())
            .map(|r| r.0.as_str()),
        Some("projects")
    );
    assert_eq!(
        issue(&seen.cancel_committed),
        Some(v1::IssueCode::RevisionConflict)
    );
    assert_eq!(
        seen.committed_items,
        Ok(vec![(
            true,
            Some(v1::ImportItemDisposition::Imported as i32),
            Some("projects".into())
        )])
    );
    assert_eq!(
        issue(&seen.remove_bad_kind),
        Some(v1::IssueCode::InvalidArgument)
    );
    assert_eq!(
        issue(&seen.remove_unknown_copy),
        Some(v1::IssueCode::NotFound)
    );
    assert_eq!((issue(&seen.removed), rev(&seen.removed)), (None, 4));
    assert_eq!(
        (issue(&seen.cancel_previewed), rev(&seen.cancel_previewed)),
        (None, 2)
    );
    assert!(seen.cancelled_listed.as_ref().is_ok_and(|rows| {
        rows.iter()
            .any(|r| r.0 && r.1 == Some(v1::ImportStatus::Cancelled as i32))
    }));
    assert_eq!(
        issue(&seen.mutated_stage),
        Some(v1::IssueCode::RevisionConflict)
    );
    assert_eq!(
        issue(&seen.relative_path),
        Some(v1::IssueCode::InvalidArgument)
    );
    assert_eq!(
        issue(&seen.parent_path),
        Some(v1::IssueCode::InvalidArgument)
    );
    assert_eq!(seen.items_missing_manifest, Err("InvalidArgument".into()));
    assert_eq!(seen.items_wrong_kind, Err("InvalidArgument".into()));
    assert_eq!(
        seen.imports_unknown_direction,
        Err("InvalidArgument".into())
    );
    assert_eq!(seen.items_unknown_direction, Err("InvalidArgument".into()));
    let session = &seen.session;
    assert_eq!(rev(&session.previewed), 1);
    assert_eq!(rev(&session.staged), 2);
    assert_eq!(
        session
            .committed
            .as_ref()
            .ok()
            .and_then(|r| r.result.clone()),
        Some(("threads".into(), String::new(), 0))
    );
    assert_eq!(
        session.turns,
        Ok(vec![
            (
                1,
                Some(v1::TranscriptSpeakerRole::TranscriptSpeakerOwner as i32),
                Some("Imported user".into()),
                "Plan the map view".into()
            ),
            (
                2,
                Some(v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32),
                Some("Imported assistant".into()),
                "Start with tiles".into()
            ),
        ])
    );
    assert!(session.scope_matches_manifest);
    assert_eq!(
        session.scope,
        Some(("owner".into(), Some(MISSION_LIVE.into()), true))
    );
    assert_eq!((issue(&session.removed), rev(&session.removed)), (None, 4));
    assert_eq!(session.after_remove, Ok(Vec::new()));
}

// --- 6b. Snapshot migrators: t3_code, claude_code, codex ---

/// A canonical scratch directory outside every daemon state dir; removed on drop.
struct SnapDir {
    base: PathBuf,
    source: PathBuf,
}

impl SnapDir {
    fn new(tag: &str) -> Self {
        let base = std::env::temp_dir().join(format!("akort-snap-{tag}-{}", uuid::Uuid::now_v7()));
        let source = base.join("source");
        std::fs::create_dir_all(&source).expect("snapshot dir");
        let base = std::fs::canonicalize(&base).expect("canonical snapshot base");
        let source = std::fs::canonicalize(&source).expect("canonical snapshot dir");
        Self { base, source }
    }

    fn root(&self) -> String {
        self.source.to_str().expect("utf8 snapshot").to_owned()
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.source.join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("snapshot subdir");
        std::fs::write(path, text).expect("snapshot file");
    }

    fn replace_root(&self) {
        std::fs::rename(&self.source, self.base.join("replaced")).expect("move snapshot root");
        std::fs::create_dir_all(&self.source).expect("recreate snapshot root");
    }
}

impl Drop for SnapDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

/// One item the daemon's scan lists for real-entity migration.
struct SnapItem {
    path: String,
    kind: &'static str,
    title: String,
    turns: Vec<(bool, String)>,
}

impl SnapItem {
    fn thread(path: impl Into<String>, title: impl Into<String>, turns: &[(bool, &str)]) -> Self {
        Self {
            path: path.into(),
            kind: "thread",
            title: title.into(),
            turns: turns.iter().map(|(a, t)| (*a, (*t).to_owned())).collect(),
        }
    }

    fn mcp(path: impl Into<String>, key: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            kind: "mcp_server",
            title: key.into(),
            turns: Vec::new(),
        }
    }

    fn entry(&self) -> String {
        serde_json::json!({
            "source_path": self.path,
            "item_kind": self.kind,
            "title": self.title,
            "skipped": false,
            "turns": self.turns.iter()
                .map(|(assistant, text)| serde_json::json!({"assistant": assistant, "text": text}))
                .collect::<Vec<_>>(),
        })
        .to_string()
    }
}

/// Shadow has no disk: it records the entries the daemon's scan of the snapshot would produce.
async fn seed_snapshot(b: &Backend, kind: &str, path: &str, generation: u32, entries: Vec<String>) {
    if let Driver::Shadow(controls) = &b.driver {
        controls
            .inject(ScenarioInput::SeedImportSource {
                kind: kind.into(),
                path: path.into(),
                fingerprint: format!("fingerprint-{kind}-{generation}"),
                title: "snapshot".into(),
                item_ids: entries,
            })
            .await
            .expect("shadow snapshot source");
    }
}

type SnapItems = Result<Vec<(String, Option<i32>, Option<String>, bool)>, String>;
type MissionTurns = Result<Vec<(u64, Option<i32>, String)>, String>;

/// `(ordinal, author_role, text)` for a migrated mission's root thread, or empty if removed.
async fn mission_turns(b: &Backend, mission_id: &str) -> MissionTurns {
    let missions = read(
        b.client
            .list_missions(v1::ListMissionsRequest {
                window: common::window(50, ""),
            })
            .await,
    )?;
    let Some(mission) = missions
        .rows
        .into_iter()
        .find(|m| rid(&m.r#ref) == mission_id)
    else {
        return Ok(Vec::new());
    };
    let thread_id = format!("thread-{}", mission.root_id);
    let (turns, _) = session_turns(b, &thread_id).await;
    turns.map(|rows| {
        rows.into_iter()
            .map(|(ord, role, _label, text)| (ord, role, text))
            .collect()
    })
}

/// `(path under <root>, disposition, copy_ref kind, copy_ref is `copy`)` per item.
async fn snap_items(
    b: &Backend,
    manifest: Option<v1::Ref>,
    root: &str,
    copy: Option<&str>,
) -> SnapItems {
    read(
        b.client
            .list_import_items(v1::ListImportItemsRequest {
                window: common::window(50, ""),
                manifest_ref: manifest,
            })
            .await,
    )
    .map(|page| {
        page.rows
            .into_iter()
            .map(|i| {
                let is_copy = i
                    .copy_ref
                    .as_ref()
                    .is_some_and(|c| Some(c.id.as_str()) == copy);
                (
                    i.source_path.replace(root, "<root>"),
                    i.disposition,
                    i.copy_ref.map(|c| c.kind),
                    is_copy,
                )
            })
            .collect()
    })
}

/// The manifest's `source_ref` as `(kind, id under <root>)`.
async fn snap_source(b: &Backend, ours: &str, root: &str) -> Option<(String, String)> {
    let page = read(
        b.client
            .list_imports(v1::ListImportsRequest {
                window: common::window(50, ""),
            })
            .await,
    )
    .ok()?;
    page.rows
        .into_iter()
        .find(|m| rid(&m.r#ref) == ours)
        .and_then(|m| m.source_ref)
        .map(|s| (s.kind, s.id.replace(root, "<root>")))
}

#[derive(Debug, PartialEq)]
struct SnapObs {
    previewed: W4,
    source: Option<(String, String)>,
    listed: ImportRows,
    items: SnapItems,
    staged: W4,
    committed: W4,
    committed_items: SnapItems,
    turns: MissionTurns,
    again_listed: ImportRows,
    again_items: SnapItems,
    skip_staged: W4,
    skip_committed: W4,
    skip_items: SnapItems,
    keep_staged: W4,
    keep_committed: W4,
    keep_items: SnapItems,
    keep_turns: MissionTurns,
    keep_is_separate_copy: bool,
    removed_keep: W4,
    removed: W4,
    after_remove: MissionTurns,
    keep_after_remove: MissionTurns,
    mutated_stage: W4,
}

/// Preview -> stage -> commit -> real missions + MCP servers, duplicate policies, removal and root-replace fencing.
async fn snapshot_flow(
    b: &Backend,
    kind: &str,
    root: &str,
    entries: Vec<String>,
    mutate: &dyn Fn(),
) -> SnapObs {
    use v1::DuplicatePolicy::{KeepBoth, Skip};
    let previewed_raw = preview(b, kind, root, Some(MISSION_LIVE)).await;
    let first = manifest(&previewed_raw);
    let ours = rid(&first);
    let source = snap_source(b, &ours, root).await;
    let listed = imports(b, &ours).await;
    let items = snap_items(b, first.clone(), root, None).await;
    let staged = stage(b, first.clone(), 1, None).await;
    let committed_raw = commit(b, first.clone(), 2).await;
    let copy = manifest(&committed_raw).unwrap_or_default();
    let committed_items = snap_items(b, first.clone(), root, Some(&copy.id)).await;
    let turns = mission_turns(b, &copy.id).await;

    let again = manifest(&preview(b, kind, root, None).await);
    let again_listed = imports(b, &rid(&again)).await;
    let again_items = snap_items(b, again.clone(), root, None).await;
    let skip_staged = stage(b, again.clone(), 1, Some(Skip)).await;
    let skip_committed = w4_anon(&commit(b, again.clone(), 2).await);
    let skip_items = snap_items(b, again, root, None).await;

    let keep = manifest(&preview(b, kind, root, None).await);
    let keep_staged = stage(b, keep.clone(), 1, Some(KeepBoth)).await;
    let keep_raw = commit(b, keep.clone(), 2).await;
    let keep_copy = manifest(&keep_raw).unwrap_or_default();
    let keep_items = snap_items(b, keep, root, Some(&keep_copy.id)).await;
    let keep_turns = mission_turns(b, &keep_copy.id).await;

    let removed_keep = remove_import(b, keep_copy.clone(), 3).await;
    let removed = remove_import(b, copy.clone(), 3).await;
    let after_remove = mission_turns(b, &copy.id).await;
    let keep_after_remove = mission_turns(b, &keep_copy.id).await;

    let pending = manifest(&preview(b, kind, root, None).await);
    mutate();
    seed_snapshot(b, kind, root, 2, entries).await;
    let mutated_stage = stage(b, pending, 1, None).await;
    SnapObs {
        previewed: w4_anon(&previewed_raw),
        source,
        listed,
        items,
        staged,
        committed: w4_anon(&committed_raw),
        committed_items,
        turns,
        again_listed,
        again_items,
        skip_staged,
        skip_committed,
        skip_items,
        keep_staged,
        keep_committed: w4_anon(&keep_raw),
        keep_items,
        keep_turns,
        keep_is_separate_copy: keep_copy.id != copy.id,
        removed_keep,
        removed,
        after_remove,
        keep_after_remove,
        mutated_stage,
    }
}

/// `rows` are `(source_path, copy_kind, is_primary_copy)`; `turns` are the primary migrated mission's turns.
fn assert_snapshot_flow(
    seen: &SnapObs,
    kind: &str,
    rows: &[(&str, &str, bool)],
    turns: &[(bool, &str)],
) {
    use v1::ImportItemDisposition as D;
    let issue = |rc: &W4| rc.as_ref().ok().and_then(|r| r.issue);
    let rev = |rc: &W4| rc.as_ref().map_or(0, |r| r.revision);
    let expect_pre = |on: D| -> SnapItems {
        Ok(rows
            .iter()
            .map(|(path, _, _)| ((*path).to_owned(), Some(on as i32), None, false))
            .collect())
    };
    let expect_committed = || -> SnapItems {
        Ok(rows
            .iter()
            .map(|(path, copy_kind, is_primary)| {
                (
                    (*path).to_owned(),
                    Some(D::Imported as i32),
                    Some((*copy_kind).to_owned()),
                    *is_primary,
                )
            })
            .collect())
    };
    let transcript = || -> MissionTurns {
        Ok(turns
            .iter()
            .enumerate()
            .map(|(i, (assistant, text))| {
                let role = if *assistant {
                    v1::TranscriptSpeakerRole::TranscriptSpeakerAgent
                } else {
                    v1::TranscriptSpeakerRole::TranscriptSpeakerOwner
                };
                (i as u64 + 1, Some(role as i32), (*text).to_owned())
            })
            .collect())
    };
    assert_eq!((issue(&seen.previewed), rev(&seen.previewed)), (None, 1));
    assert_eq!(
        seen.source
            .as_ref()
            .map(|(k, id)| (k.as_str(), id.as_str())),
        Some((kind, "<root>"))
    );
    assert!(
        seen.listed
            .as_ref()
            .is_ok_and(|rows_| rows_.iter().any(|r| {
                r.0 && r.1 == Some(v1::ImportStatus::Previewed as i32)
                    && (r.2, r.3) == (rows.len() as u64, 0)
            }))
    );
    assert_eq!(seen.items, expect_pre(D::New));
    assert_eq!((issue(&seen.staged), rev(&seen.staged)), (None, 2));
    assert_eq!((issue(&seen.committed), rev(&seen.committed)), (None, 3));
    assert_eq!(
        seen.committed.as_ref().ok().and_then(|r| r.result.clone()),
        Some(("missions".into(), String::new(), 1))
    );
    assert_eq!(seen.committed_items, expect_committed());
    assert_eq!(seen.turns, transcript());

    assert!(seen.again_listed.as_ref().is_ok_and(|rows_| {
        rows_
            .iter()
            .any(|r| r.0 && (r.2, r.3) == (rows.len() as u64, rows.len() as u64))
    }));
    assert_eq!(seen.again_items, expect_pre(D::Duplicate));
    assert_eq!(
        (issue(&seen.skip_staged), rev(&seen.skip_staged)),
        (None, 2)
    );
    assert_eq!(
        (issue(&seen.skip_committed), rev(&seen.skip_committed)),
        (None, 3)
    );
    assert!(
        seen.skip_committed
            .as_ref()
            .ok()
            .and_then(|r| r.result.as_ref())
            .is_some_and(|r| r.0 == "imports")
    );
    assert_eq!(seen.skip_items, expect_pre(D::Skipped));

    assert_eq!(
        (issue(&seen.keep_staged), rev(&seen.keep_staged)),
        (None, 2)
    );
    assert_eq!(
        seen.keep_committed
            .as_ref()
            .ok()
            .and_then(|r| r.result.clone()),
        Some(("missions".into(), String::new(), 1))
    );
    assert_eq!(seen.keep_items, expect_committed());
    assert_eq!(seen.keep_turns, transcript());
    assert!(seen.keep_is_separate_copy);
    assert_eq!(
        (issue(&seen.removed_keep), rev(&seen.removed_keep)),
        (None, 4)
    );
    assert_eq!((issue(&seen.removed), rev(&seen.removed)), (None, 4));
    assert_eq!(seen.after_remove, Ok(Vec::new()));
    assert_eq!(seen.keep_after_remove, Ok(Vec::new()));
    assert_eq!(
        issue(&seen.mutated_stage),
        Some(v1::IssueCode::RevisionConflict)
    );
}

const T3_SQL: &str = "
CREATE TABLE projection_threads (thread_id TEXT PRIMARY KEY, title TEXT, deleted_at TEXT);
CREATE TABLE projection_thread_messages (message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT, text TEXT, is_streaming INTEGER, created_at TEXT);
CREATE TABLE projection_thread_sessions (thread_id TEXT PRIMARY KEY, status TEXT, active_turn_id TEXT);
INSERT INTO projection_threads VALUES ('t-ok', 'done', NULL), ('t-live', 'busy', NULL);
INSERT INTO projection_thread_messages VALUES
  ('m1', 't-ok', 'user', 'What is parity?', 0, '2026-01-01T00:00:01Z'),
  ('m2', 't-ok', 'assistant', 'Identical observations.', 0, '2026-01-01T00:00:02Z'),
  ('m3', 't-live', 'user', 'still typing', 0, '2026-01-01T00:00:03Z');
INSERT INTO projection_thread_sessions VALUES ('t-ok', 'stopped', NULL), ('t-live', 'running', 'turn-1');
";

const T3_MCP: &str =
    r#"{"mcpServers":{"docs":{"command":"npx","args":["-y","docs-mcp"],"env":{"TOKEN":"x"}}}}"#;

/// `base` joined with each `/`-separated segment of `rel`, so expected paths use the platform separator.
fn under(base: &str, rel: &str) -> String {
    rel.split('/')
        .fold(std::path::PathBuf::from(base), |path, segment| {
            path.join(segment)
        })
        .to_string_lossy()
        .into_owned()
}

fn t3_snapshot_items() -> Vec<SnapItem> {
    vec![
        SnapItem::thread("thread:t-live", "busy", &[(false, "still typing")]),
        SnapItem::thread(
            "thread:t-ok",
            "done",
            &[
                (false, "What is parity?"),
                (true, "Identical observations."),
            ],
        ),
        SnapItem::mcp("mcp:docs", "docs"),
    ]
}

async fn t3_snapshot_scenario(b: Backend) -> SnapObs {
    let dir = SnapDir::new("t3");
    let root = dir.root();
    dir.write("mcp.json", T3_MCP);
    akort_daemon::import::seed_t3_snapshot_db(&dir.source.join("statev2.sqlite"), T3_SQL)
        .expect("t3 db");
    let entries: Vec<String> = t3_snapshot_items().iter().map(SnapItem::entry).collect();
    seed_snapshot(&b, "t3_code", &root, 1, entries.clone()).await;
    let mutate = || dir.replace_root();
    let obs = snapshot_flow(&b, "t3_code", &root, entries, &mutate).await;
    b.close();
    obs
}

#[tokio::test]
async fn wave4_import_t3_code_snapshot_migrator_parity() {
    let seen = parity(t3_snapshot_scenario).await;
    assert_snapshot_flow(
        &seen,
        "t3_code",
        &[
            ("thread:t-live", "missions", true),
            ("thread:t-ok", "missions", false),
            ("mcp:docs", "mcp_servers", false),
        ],
        &[(false, "still typing")],
    );
}

fn claude_snapshot_items() -> Vec<SnapItem> {
    vec![
        SnapItem::thread(
            "thread:projects/demo/live.jsonl",
            "typing",
            &[(false, "typing"), (true, "working")],
        ),
        SnapItem::thread(
            "thread:projects/demo/s1.jsonl",
            "Plan the map view",
            &[(false, "Plan the map view"), (true, "Start with tiles")],
        ),
        SnapItem::mcp("mcp:fs", "fs"),
    ]
}

const CLAUDE_SESSION: &str = concat!(
    r#"{"type":"user","message":{"role":"user","content":"Plan the map view"}}"#,
    "\n",
    r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Start with tiles"}]}}"#,
    "\n",
);

async fn claude_snapshot_scenario(b: Backend) -> SnapObs {
    let dir = SnapDir::new("claude");
    let root = dir.root();
    dir.write(
        ".claude.json",
        r#"{"mcpServers":{"fs":{"command":"mcp-fs","args":["--root","/srv"],"env":{"K":"v"}}}}"#,
    );
    dir.write("projects/demo/s1.jsonl", CLAUDE_SESSION);
    dir.write(
        "projects/demo/live.jsonl",
        concat!(
            r#"{"type":"user","message":{"role":"user","content":"typing"}}"#,
            "\n",
            r#"{"type":"assistant","status":"running","message":{"role":"assistant","content":"working"}}"#,
            "\n",
        ),
    );
    let entries: Vec<String> = claude_snapshot_items()
        .iter()
        .map(SnapItem::entry)
        .collect();
    seed_snapshot(&b, "claude_code", &root, 1, entries.clone()).await;
    let mutate = || dir.replace_root();
    let obs = snapshot_flow(&b, "claude_code", &root, entries, &mutate).await;
    b.close();
    obs
}

#[tokio::test]
async fn wave4_import_claude_code_snapshot_migrator_parity() {
    let seen = parity(claude_snapshot_scenario).await;
    assert_snapshot_flow(
        &seen,
        "claude_code",
        &[
            ("thread:projects/demo/live.jsonl", "missions", true),
            ("thread:projects/demo/s1.jsonl", "missions", false),
            ("mcp:fs", "mcp_servers", false),
        ],
        &[(false, "typing"), (true, "working")],
    );
}

fn codex_snapshot_items() -> Vec<SnapItem> {
    vec![
        SnapItem::thread(
            "thread:sessions/2026/live.jsonl",
            "pending",
            &[(false, "pending")],
        ),
        SnapItem::thread(
            "thread:sessions/2026/rollout-1.jsonl",
            "Codex question",
            &[(false, "Codex question"), (true, "Codex answer")],
        ),
        SnapItem::mcp("mcp:docs", "docs"),
    ]
}

const CODEX_TOML: &str = "[mcp_servers.docs]\ncommand = \"docs-mcp\"\nargs = [\"--stdio\"]\n";

/// The same session file under every flavor that can parse it, a denylisted path, and the flavor each commit belongs to.
#[derive(Debug, PartialEq)]
struct FlavorObs {
    codex_committed: W4,
    claude_preview_items: SnapItems,
    codex_again_items: SnapItems,
    claude_committed: W4,
    claude_turns: MissionTurns,
    claude_again_items: SnapItems,
    denied: Vec<W4>,
}

async fn flavor_scenario(b: &Backend, root: &str) -> FlavorObs {
    let dir = SnapDir::new("flavor");
    let file = under(&dir.root(), "shared.jsonl");
    let lines = [
        r#"{"role":"user","content":"Shared question"}"#.to_owned(),
        r#"{"role":"assistant","content":"Shared answer"}"#.to_owned(),
    ];
    dir.write("shared.jsonl", &lines.join("\n"));
    let shared_entry = vec![
        SnapItem::thread(
            "thread:shared.jsonl",
            "Shared question",
            &[(false, "Shared question"), (true, "Shared answer")],
        )
        .entry(),
    ];
    for kind in ["codex", "claude_code"] {
        seed_snapshot(b, kind, &file, 1, shared_entry.clone()).await;
    }
    let first = manifest(&preview(b, "codex", &file, None).await);
    stage(b, first.clone(), 1, None).await.expect("stage");
    let codex_committed = w4_anon(&commit(b, first, 2).await);
    let claude = manifest(&preview(b, "claude_code", &file, None).await);
    let claude_preview_items = snap_items(b, claude.clone(), &dir.root(), None).await;
    let codex_again = manifest(&preview(b, "codex", &file, None).await);
    let codex_again_items = snap_items(b, codex_again, &dir.root(), None).await;
    stage(b, claude.clone(), 1, None).await.expect("stage");
    let claude_raw = commit(b, claude.clone(), 2).await;
    let claude_copy = manifest(&claude_raw).unwrap_or_default();
    let claude_turns = mission_turns(b, &claude_copy.id).await;
    let claude_again = manifest(&preview(b, "claude_code", &file, None).await);
    let claude_again_items = snap_items(b, claude_again, &dir.root(), None).await;
    let mut denied = Vec::new();
    for rel in [
        "auth.json",
        "secrets/rollout-1.jsonl",
        "server.pem",
        ".env.local",
        ".credentials.json",
    ] {
        denied.push(w4_anon(&preview(b, "codex", &under(root, rel), None).await));
    }
    FlavorObs {
        codex_committed,
        claude_preview_items,
        codex_again_items,
        claude_committed: w4_anon(&claude_raw),
        claude_turns,
        claude_again_items,
        denied,
    }
}

#[derive(Debug, PartialEq)]
struct CodexObs {
    flow: SnapObs,
    flavors: FlavorObs,
}

async fn codex_snapshot_scenario(b: Backend) -> CodexObs {
    let dir = SnapDir::new("codex");
    let root = dir.root();
    dir.write("config.toml", CODEX_TOML);
    dir.write(
        "sessions/2026/rollout-1.jsonl",
        concat!(
            r#"{"type":"session_meta","payload":{"status":"completed"}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Codex question"}]}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Codex answer"}]}}"#,
            "\n",
        ),
    );
    dir.write(
        "sessions/2026/live.jsonl",
        concat!(
            r#"{"type":"event_msg","payload":{"type":"task_started"}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"pending"}]}}"#,
            "\n",
        ),
    );
    let entries: Vec<String> = codex_snapshot_items().iter().map(SnapItem::entry).collect();
    seed_snapshot(&b, "codex", &root, 1, entries.clone()).await;
    let mutate = || dir.replace_root();
    let flow = snapshot_flow(&b, "codex", &root, entries, &mutate).await;
    let flavors = flavor_scenario(&b, &root).await;
    b.close();
    CodexObs { flow, flavors }
}

#[tokio::test]
async fn wave4_import_codex_snapshot_migrator_parity() {
    let seen = parity(codex_snapshot_scenario).await;
    assert_snapshot_flow(
        &seen.flow,
        "codex",
        &[
            ("thread:sessions/2026/live.jsonl", "missions", true),
            ("thread:sessions/2026/rollout-1.jsonl", "missions", false),
            ("mcp:docs", "mcp_servers", false),
        ],
        &[(false, "pending")],
    );
    use v1::ImportItemDisposition as D;
    let flavors = &seen.flavors;
    assert_eq!(flavors.codex_committed.as_ref().map(|r| r.revision), Ok(3));
    let shared = |items: &SnapItems| -> Result<Vec<Option<i32>>, String> {
        items
            .as_ref()
            .map(|rows| rows.iter().map(|r| r.1).collect())
            .map_err(Clone::clone)
    };
    assert_eq!(
        shared(&flavors.claude_preview_items),
        Ok(vec![Some(D::New as i32)])
    );
    assert_eq!(
        shared(&flavors.codex_again_items),
        Ok(vec![Some(D::Duplicate as i32)])
    );
    assert_eq!(
        shared(&flavors.claude_again_items),
        Ok(vec![Some(D::Duplicate as i32)])
    );
    assert_eq!(flavors.claude_committed.as_ref().map(|r| r.revision), Ok(3));
    assert_eq!(
        flavors
            .claude_turns
            .as_ref()
            .map(|t| t.iter().map(|t| t.2.clone()).collect::<Vec<_>>()),
        Ok(vec![
            "Shared question".to_owned(),
            "Shared answer".to_owned()
        ])
    );
    for denied in &flavors.denied {
        assert_eq!(
            denied.as_ref().ok().and_then(|r| r.issue),
            Some(v1::IssueCode::InvalidArgument)
        );
    }
    assert_eq!(flavors.denied.len(), 5);
}

// --- 7. UpdateService ---

fn empty_env() -> v1::Target {
    v1::Target {
        environment_id: String::new(),
        ..Default::default()
    }
}

async fn update_mutations_with_env(c: &Arc<dyn AkortClient>, target: v1::Target) -> Vec<W4> {
    let meta = || m(target.clone(), 0);
    vec![
        w4(c.check_for_update(v1::CheckForUpdateRequest {
            meta: meta(),
            manifest_url: None,
        })
        .await),
        w4(c.stage_update(v1::StageUpdateRequest {
            meta: meta(),
            version: "1.2.3".into(),
        })
        .await),
        w4(c.apply_update(v1::ApplyUpdateRequest {
            meta: meta(),
            version: "1.2.3".into(),
            ..Default::default()
        })
        .await),
        w4(c.cancel_update(v1::CancelUpdateRequest {
            meta: meta(),
            version: None,
        })
        .await),
        w4(c.set_update_policy(v1::SetUpdatePolicyRequest {
            meta: meta(),
            policy: Some(v1::UpdatePolicy::default()),
        })
        .await),
    ]
}

async fn update_commands(b: &Backend, meta: impl Fn() -> Option<v1::CommandMeta>) -> Vec<W4> {
    let c = &b.client;
    vec![
        w4(c.check_for_update(v1::CheckForUpdateRequest {
            meta: meta(),
            manifest_url: None,
        })
        .await),
        w4(c.stage_update(v1::StageUpdateRequest {
            meta: meta(),
            version: "1.2.3".into(),
        })
        .await),
        w4(c.apply_update(v1::ApplyUpdateRequest {
            meta: meta(),
            version: "1.2.3".into(),
            ..Default::default()
        })
        .await),
        w4(c.cancel_update(v1::CancelUpdateRequest {
            meta: meta(),
            version: None,
        })
        .await),
        w4(c.set_update_policy(v1::SetUpdatePolicyRequest {
            meta: meta(),
            policy: Some(v1::UpdatePolicy::default()),
        })
        .await),
    ]
}

#[derive(Debug, PartialEq)]
struct UpdateObs {
    initial: Result<v1::UpdateStatus, String>,
    empty_status: Result<(), String>,
    foreign: Result<(), String>,
    check: W4,
    after_check: Result<v1::UpdateStatus, String>,
    stage_bad_version: W4,
    stage_missing: W4,
    apply_bad_grace: W4,
    apply_bad_target: W4,
    apply_bad_drain: W4,
    apply_missing: W4,
    cancel_missing: W4,
    cancel_none: W4,
    bad_check_url: W4,
    stale: W4,
    stale_invalid: Vec<W4>,
    stale_valid: Vec<W4>,
    empty_env_mutations: Vec<W4>,
    foreign_env_mutations: Vec<W4>,
    after_cancel: Result<v1::UpdateStatus, String>,
    missing_policy: W4,
    bad_url: W4,
    policy: W4,
    after_policy: Result<v1::UpdateStatus, String>,
    missing_meta: Vec<W4>,
}

async fn update_service_scenario(b: Backend) -> UpdateObs {
    let c = &b.client;
    let status = |target: Option<v1::Target>| {
        let c = c.clone();
        async move {
            read(
                c.get_update_status(v1::GetUpdateStatusRequest { target })
                    .await,
            )
        }
    };
    let initial = status(Some(env())).await;
    let empty_status = status(Some(empty_env())).await.map(|_| ());
    let foreign = status(Some(foreign_env())).await.map(|_| ());
    let check = w4(c
        .check_for_update(v1::CheckForUpdateRequest {
            meta: m(env(), 0),
            manifest_url: None,
        })
        .await);
    let after_check = status(Some(env())).await;
    let bad_check_url = w4(c
        .check_for_update(v1::CheckForUpdateRequest {
            meta: m(env(), 0),
            manifest_url: Some("http://insecure.example/release.json".into()),
        })
        .await);
    let stage_bad_version = w4(c
        .stage_update(v1::StageUpdateRequest {
            meta: m(env(), 0),
            version: "../1.2.3".into(),
        })
        .await);
    let stage_missing = w4(c
        .stage_update(v1::StageUpdateRequest {
            meta: m(env(), 0),
            version: "1.2.3".into(),
        })
        .await);
    let apply_bad_grace = w4(c
        .apply_update(v1::ApplyUpdateRequest {
            meta: m(env(), 0),
            version: "1.2.3".into(),
            grace_secs: Some(3601),
            ..Default::default()
        })
        .await);
    let apply_bad_target = w4(c
        .apply_update(v1::ApplyUpdateRequest {
            meta: m(env(), 0),
            version: "1.2.3".into(),
            apply_target: Some(99),
            ..Default::default()
        })
        .await);
    let apply_bad_drain = w4(c
        .apply_update(v1::ApplyUpdateRequest {
            meta: m(env(), 0),
            version: "1.2.3".into(),
            drain_mode: Some(99),
            ..Default::default()
        })
        .await);
    let apply_missing = w4(c
        .apply_update(v1::ApplyUpdateRequest {
            meta: m(env(), 0),
            version: "1.2.3".into(),
            grace_secs: Some(3600),
            ..Default::default()
        })
        .await);
    let cancel_missing = w4(c
        .cancel_update(v1::CancelUpdateRequest {
            meta: m(env(), 0),
            version: Some("1.2.3".into()),
        })
        .await);
    let cancel_none = w4(c
        .cancel_update(v1::CancelUpdateRequest {
            meta: m(env(), 0),
            version: None,
        })
        .await);
    let stale = w4(c
        .check_for_update(v1::CheckForUpdateRequest {
            meta: m(env(), 99),
            manifest_url: None,
        })
        .await);
    let stale_invalid_url = w4(c
        .check_for_update(v1::CheckForUpdateRequest {
            meta: m(env(), 99),
            manifest_url: Some("http://insecure.example/release.json".into()),
        })
        .await);
    let stale_invalid = vec![
        stale_invalid_url,
        w4(c.stage_update(v1::StageUpdateRequest {
            meta: m(env(), 99),
            version: "../1.2.3".into(),
        })
        .await),
        w4(c.apply_update(v1::ApplyUpdateRequest {
            meta: m(env(), 99),
            version: "../1.2.3".into(),
            ..Default::default()
        })
        .await),
        w4(c.apply_update(v1::ApplyUpdateRequest {
            meta: m(env(), 99),
            version: "1.2.3".into(),
            grace_secs: Some(3601),
            ..Default::default()
        })
        .await),
        w4(c.apply_update(v1::ApplyUpdateRequest {
            meta: m(env(), 99),
            version: "1.2.3".into(),
            apply_target: Some(99),
            ..Default::default()
        })
        .await),
        w4(c.apply_update(v1::ApplyUpdateRequest {
            meta: m(env(), 99),
            version: "1.2.3".into(),
            drain_mode: Some(99),
            ..Default::default()
        })
        .await),
        w4(c.cancel_update(v1::CancelUpdateRequest {
            meta: m(env(), 99),
            version: Some("../1.2.3".into()),
        })
        .await),
        w4(c.set_update_policy(v1::SetUpdatePolicyRequest {
            meta: m(env(), 99),
            policy: None,
        })
        .await),
        w4(c.set_update_policy(v1::SetUpdatePolicyRequest {
            meta: m(env(), 99),
            policy: Some(v1::UpdatePolicy {
                channel: Some(99),
                ..Default::default()
            }),
        })
        .await),
        w4(c.set_update_policy(v1::SetUpdatePolicyRequest {
            meta: m(env(), 99),
            policy: Some(v1::UpdatePolicy {
                drain_grace_secs: 3601,
                ..Default::default()
            }),
        })
        .await),
        w4(c.set_update_policy(v1::SetUpdatePolicyRequest {
            meta: m(env(), 99),
            policy: Some(v1::UpdatePolicy {
                manifest_url: Some("http://insecure.example/release.json".into()),
                ..Default::default()
            }),
        })
        .await),
    ];
    let stale_valid = vec![
        w4(c.stage_update(v1::StageUpdateRequest {
            meta: m(env(), 99),
            version: "1.2.3".into(),
        })
        .await),
        w4(c.apply_update(v1::ApplyUpdateRequest {
            meta: m(env(), 99),
            version: "1.2.3".into(),
            ..Default::default()
        })
        .await),
        w4(c.cancel_update(v1::CancelUpdateRequest {
            meta: m(env(), 99),
            version: None,
        })
        .await),
        w4(c.set_update_policy(v1::SetUpdatePolicyRequest {
            meta: m(env(), 99),
            policy: Some(v1::UpdatePolicy::default()),
        })
        .await),
    ];
    let empty_env_mutations = update_mutations_with_env(c, empty_env()).await;
    let foreign_env_mutations = update_mutations_with_env(c, foreign_env()).await;
    let after_cancel = status(Some(env())).await;
    let missing_policy = w4(c
        .set_update_policy(v1::SetUpdatePolicyRequest {
            meta: m(env(), 0),
            policy: None,
        })
        .await);
    let bad_url = w4(c
        .set_update_policy(v1::SetUpdatePolicyRequest {
            meta: m(env(), 0),
            policy: Some(v1::UpdatePolicy {
                manifest_url: Some("http://insecure.example/release.json".into()),
                ..Default::default()
            }),
        })
        .await);
    let policy = w4(c
        .set_update_policy(v1::SetUpdatePolicyRequest {
            meta: m(env(), 1),
            policy: Some(v1::UpdatePolicy {
                auto_check: true,
                auto_stage: false,
                channel: Some(v1::UpdateChannel::Beta as i32),
                drain_grace_secs: 45,
                manifest_url: Some("https://releases.akort.dev/beta/release-manifest.json".into()),
            }),
        })
        .await);
    let after_policy = status(Some(env())).await;
    let missing_meta = update_commands(&b, || None).await;
    b.close();
    UpdateObs {
        initial,
        empty_status,
        foreign,
        check,
        after_check,
        stage_bad_version,
        stage_missing,
        apply_bad_grace,
        apply_bad_target,
        apply_bad_drain,
        apply_missing,
        cancel_missing,
        cancel_none,
        bad_check_url,
        stale,
        stale_invalid,
        stale_valid,
        empty_env_mutations,
        foreign_env_mutations,
        after_cancel,
        missing_policy,
        bad_url,
        policy,
        after_policy,
        missing_meta,
    }
}

#[tokio::test]
async fn wave4_update_service_parity() {
    let seen = parity(update_service_scenario).await;
    let status = seen.initial.expect("initial status");
    assert_eq!(status.current_version, env!("CARGO_PKG_VERSION"));
    assert_eq!(
        status.current_source_sha,
        option_env!("AKORT_SOURCE_SHA").unwrap_or("")
    );
    assert_eq!(status.phase, Some(v1::UpdatePhase::Idle as i32));
    assert_eq!(
        status.policy,
        Some(v1::UpdatePolicy {
            auto_check: true,
            auto_stage: true,
            channel: Some(v1::UpdateChannel::Stable as i32),
            drain_grace_secs: 60,
            manifest_url: None,
        })
    );
    assert!(status.last_error.is_none());
    assert_eq!(seen.empty_status, Ok(()));
    assert_eq!(seen.foreign, Err("InvalidArgument".into()));
    let rejected = |code, revision| {
        Ok(Rc {
            phase: v1::ReceiptPhase::Rejected,
            revision,
            result: None,
            issue: Some(code),
        })
    };
    assert_eq!(seen.check, rejected(v1::IssueCode::GateBlocked, 0));
    let last_error = |status: &Result<v1::UpdateStatus, String>| {
        status
            .as_ref()
            .ok()
            .and_then(|s| s.last_error.as_deref())
            .map(str::to_owned)
    };
    assert_eq!(
        last_error(&seen.after_check).as_deref(),
        Some("bundle quarantine rejected: release signing public key is not provisioned")
    );
    assert_eq!(
        seen.stage_bad_version,
        rejected(v1::IssueCode::InvalidArgument, 0)
    );
    assert_eq!(seen.stage_missing, rejected(v1::IssueCode::NotFound, 0));
    assert_eq!(
        seen.apply_bad_grace,
        rejected(v1::IssueCode::InvalidArgument, 0)
    );
    assert_eq!(
        seen.apply_bad_target,
        rejected(v1::IssueCode::InvalidArgument, 0)
    );
    assert_eq!(
        seen.apply_bad_drain,
        rejected(v1::IssueCode::InvalidArgument, 0)
    );
    assert_eq!(seen.apply_missing, rejected(v1::IssueCode::NotFound, 0));
    assert_eq!(seen.cancel_missing, rejected(v1::IssueCode::NotFound, 0));
    assert_eq!(
        seen.cancel_none,
        Ok(Rc {
            phase: v1::ReceiptPhase::Completed,
            revision: 1,
            result: Some(("update".into(), "active".into(), 1)),
            issue: None,
        })
    );
    assert_eq!(seen.stale, rejected(v1::IssueCode::RevisionConflict, 1));
    assert_eq!(seen.bad_check_url, rejected(v1::IssueCode::GateBlocked, 0));
    for refusal in &seen.stale_invalid {
        assert_eq!(*refusal, rejected(v1::IssueCode::RevisionConflict, 1));
    }
    for refusal in &seen.stale_valid {
        assert_eq!(*refusal, rejected(v1::IssueCode::RevisionConflict, 1));
    }
    // Empty environment_id means this host; a foreign one is rejected as NotFound before validate.
    for mutation in seen
        .empty_env_mutations
        .iter()
        .chain(seen.foreign_env_mutations.iter())
    {
        assert_eq!(*mutation, Err::<Rc, String>("NotFound".into()));
    }
    assert_eq!(last_error(&seen.after_cancel), None);
    assert_eq!(
        seen.missing_policy,
        rejected(v1::IssueCode::InvalidArgument, 0)
    );
    assert_eq!(seen.bad_url, rejected(v1::IssueCode::InvalidArgument, 0));
    assert_eq!(
        seen.policy,
        Ok(Rc {
            phase: v1::ReceiptPhase::Completed,
            revision: 2,
            result: Some(("update".into(), "policy".into(), 2)),
            issue: None,
        })
    );
    assert_eq!(
        seen.after_policy
            .as_ref()
            .ok()
            .and_then(|s| s.policy.clone()),
        Some(v1::UpdatePolicy {
            auto_check: true,
            auto_stage: false,
            channel: Some(v1::UpdateChannel::Beta as i32),
            drain_grace_secs: 45,
            manifest_url: Some("https://releases.akort.dev/beta/release-manifest.json".into()),
        })
    );
    assert_eq!(
        seen.missing_meta,
        vec![Err::<Rc, String>("InvalidArgument".into()); 5]
    );
}

// --- 8. R5 Full ShadowBackend 1.0 Service & Command Parity ---

fn assert_no_unsupported_rc(label: &str, result: &W4) {
    assert_ne!(
        result.as_ref().ok().and_then(|r| r.issue),
        Some(v1::IssueCode::Unsupported),
        "{label} returned IssueCode::Unsupported: {result:?}"
    );
    assert_ne!(
        result.as_ref().err().map(String::as_str),
        Some("IncompatibleProtocol"),
        "{label} returned IncompatibleProtocol: {result:?}"
    );
}

fn assert_no_unsupported_read<T: Debug>(label: &str, result: &Result<T, String>) {
    assert_ne!(
        result.as_ref().err().map(String::as_str),
        Some("IncompatibleProtocol"),
        "{label} returned IncompatibleProtocol: {result:?}"
    );
}

fn doc_markdown(id: &str, kind: &str, title: &str, owns_paths: &str, body: &str) -> Vec<u8> {
    format!(
        "---\nid: {id}\nkind: {kind}\ntitle: {title}\nsummary: Summary for {title}\nowns_paths: [{owns_paths}]\ntags: [r5]\nlast_verified_commit:\n---\n{body}"
    )
    .into_bytes()
}

#[derive(Debug, PartialEq)]
struct DocsParityObs {
    set_repo_bad_rel: W4,
    set_repo_missing_proj: W4,
    set_repo_ok: W4,
    upsert_bad_path: W4,
    upsert_inv: W4,
    upsert_domain: W4,
    upsert_stale: W4,
    upsert_noop: W4,
    upsert_id_clash: W4,
    index_all: Result<Vec<(String, String, Option<i32>)>, String>,
    index_domain: Result<Vec<String>, String>,
    for_files_match: Result<(Vec<String>, bool), String>,
    for_files_empty: Result<(Vec<String>, bool), String>,
    search_hits: Result<Vec<(String, String)>, String>,
    read_full: Result<(String, Option<String>), String>,
    read_toc: Result<Vec<String>, String>,
    read_section: Result<Option<String>, String>,
    read_missing: Result<(), String>,
    mark_verified_bad_commit: W4,
    mark_verified_ok: W4,
    after_verify_commit: Result<Option<String>, String>,
    list_stale: Result<Vec<String>, String>,
    rebuild_index: W4,
}

async fn docs_service_parity_scenario(kind: Kind, repo_root: PathBuf) -> DocsParityObs {
    let b = backend(kind).await;
    let c = &b.client;
    let proj_target = v1::Target {
        project_id: Some(PROJECT_ATLAS.into()),
        ..env()
    };
    let proj_window = |size: u32| {
        Some(v1::Window {
            target: Some(proj_target.clone()),
            page: Some(v1::PageRequest {
                page_size: size,
                page_token: String::new(),
            }),
            ..Default::default()
        })
    };

    let set_repo_bad_rel = w4(c
        .set_project_repo(v1::SetProjectRepoRequest {
            meta: m(env(), 0),
            project_id: PROJECT_ATLAS.into(),
            repo_root: "relative/path".into(),
        })
        .await);
    let set_repo_missing_proj = w4(c
        .set_project_repo(v1::SetProjectRepoRequest {
            meta: m(env(), 0),
            project_id: "proj-missing".into(),
            repo_root: repo_root.to_str().unwrap().into(),
        })
        .await);
    let set_repo_ok = w4(c
        .set_project_repo(v1::SetProjectRepoRequest {
            meta: m(env(), 0),
            project_id: PROJECT_ATLAS.into(),
            repo_root: repo_root.to_str().unwrap().into(),
        })
        .await);

    let inv_body = doc_markdown(
        "inv-routing",
        "invariant",
        "Routing Invariant",
        "src/location",
        "# Routing Invariant\n\nNever bypass the route fence.\n\n## Recovery\n\nAlways reconcile pins.\n",
    );
    let domain_body = doc_markdown(
        "dom-stream",
        "domain",
        "Stream Domain",
        "src/location/stream.rs",
        "# Stream Domain\n\nStreams deliver ordered cursor deltas.\n\n## Backpressure\n\nOverflow emits a gap frame.\n",
    );

    let upsert_bad_path = w4(c
        .docs_upsert(v1::DocsUpsertRequest {
            meta: m(proj_target.clone(), 0),
            rel_path: "../escape.md".into(),
            body: inv_body.clone(),
            expected_revision: 0,
        })
        .await);
    let upsert_inv = w4(c
        .docs_upsert(v1::DocsUpsertRequest {
            meta: m(proj_target.clone(), 0),
            rel_path: "invariants/routing.md".into(),
            body: inv_body.clone(),
            expected_revision: 0,
        })
        .await);
    let upsert_domain = w4(c
        .docs_upsert(v1::DocsUpsertRequest {
            meta: m(proj_target.clone(), 0),
            rel_path: "domain/stream.md".into(),
            body: domain_body.clone(),
            expected_revision: 0,
        })
        .await);
    let upsert_stale = w4(c
        .docs_upsert(v1::DocsUpsertRequest {
            meta: m(proj_target.clone(), 0),
            rel_path: "domain/stream.md".into(),
            body: domain_body.clone(),
            expected_revision: 0,
        })
        .await);
    let upsert_noop = w4(c
        .docs_upsert(v1::DocsUpsertRequest {
            meta: m(proj_target.clone(), 0),
            rel_path: "domain/stream.md".into(),
            body: domain_body.clone(),
            expected_revision: 1,
        })
        .await);
    let upsert_id_clash = w4(c
        .docs_upsert(v1::DocsUpsertRequest {
            meta: m(proj_target.clone(), 0),
            rel_path: "domain/stream-dup.md".into(),
            body: domain_body,
            expected_revision: 0,
        })
        .await);

    let index_all = read(
        c.docs_index(v1::DocsIndexRequest {
            window: proj_window(20),
            kind: None,
        })
        .await,
    )
    .map(|r| {
        r.rows
            .into_iter()
            .map(|d| (d.id, d.rel_path, d.kind))
            .collect()
    });
    let index_domain = read(
        c.docs_index(v1::DocsIndexRequest {
            window: proj_window(20),
            kind: Some(v1::DocKind::Domain as i32),
        })
        .await,
    )
    .map(|r| r.rows.into_iter().map(|d| d.id).collect());
    let for_files_match = read(
        c.docs_for_files(v1::DocsForFilesRequest {
            target: Some(proj_target.clone()),
            paths: vec!["src/location/stream.rs".into()],
        })
        .await,
    )
    .map(|r| (r.rows.into_iter().map(|d| d.id).collect(), r.truncated));
    let for_files_empty = read(
        c.docs_for_files(v1::DocsForFilesRequest {
            target: Some(proj_target.clone()),
            paths: Vec::new(),
        })
        .await,
    )
    .map(|r| (r.rows.into_iter().map(|d| d.id).collect(), r.truncated));
    let search_hits = read(
        c.docs_search(v1::DocsSearchRequest {
            window: proj_window(10),
            query: "cursor deltas".into(),
            kind: None,
        })
        .await,
    )
    .map(|r| r.rows.into_iter().map(|h| (h.doc_id, h.rel_path)).collect());
    let read_full = read(
        c.docs_read(v1::DocsReadRequest {
            target: Some(proj_target.clone()),
            doc_id: "dom-stream".into(),
            toc_only: false,
            section: None,
        })
        .await,
    )
    .map(|r| {
        let id = r.meta.map(|m| m.id).unwrap_or_default();
        let body = match r.content {
            Some(v1::docs_read_response::Content::Body(text)) => Some(text),
            _ => None,
        };
        (id, body)
    });
    let read_toc = read(
        c.docs_read(v1::DocsReadRequest {
            target: Some(proj_target.clone()),
            doc_id: "dom-stream".into(),
            toc_only: true,
            section: None,
        })
        .await,
    )
    .map(|r| match r.content {
        Some(v1::docs_read_response::Content::Toc(toc)) => {
            toc.entries.into_iter().map(|e| e.heading).collect()
        }
        _ => Vec::new(),
    });
    let read_section = read(
        c.docs_read(v1::DocsReadRequest {
            target: Some(proj_target.clone()),
            doc_id: "dom-stream".into(),
            toc_only: false,
            section: Some("backpressure".into()),
        })
        .await,
    )
    .map(|r| match r.content {
        Some(v1::docs_read_response::Content::Body(text)) => Some(text),
        _ => None,
    });
    let read_missing = read(
        c.docs_read(v1::DocsReadRequest {
            target: Some(proj_target.clone()),
            doc_id: "does-not-exist".into(),
            toc_only: false,
            section: None,
        })
        .await,
    )
    .map(|_| ());
    let mark_verified_bad_commit = w4(c
        .docs_mark_verified(v1::DocsMarkVerifiedRequest {
            meta: m(proj_target.clone(), 0),
            doc_id: "dom-stream".into(),
            commit: "not-hex!".into(),
        })
        .await);
    let mark_verified_ok = w4(c
        .docs_mark_verified(v1::DocsMarkVerifiedRequest {
            meta: m(proj_target.clone(), 0),
            doc_id: "dom-stream".into(),
            commit: "ABCDEF12".into(),
        })
        .await);
    let after_verify_commit = read(
        c.docs_read(v1::DocsReadRequest {
            target: Some(proj_target.clone()),
            doc_id: "dom-stream".into(),
            toc_only: true,
            section: None,
        })
        .await,
    )
    .map(|r| r.meta.map(|m| m.last_verified_commit));
    let list_stale = read(
        c.docs_list_stale(v1::DocsListStaleRequest {
            window: proj_window(20),
        })
        .await,
    )
    .map(|r| r.rows.into_iter().map(|d| d.id).collect());
    let rebuild_index = w4(c
        .docs_rebuild_index(v1::DocsRebuildIndexRequest {
            meta: m(proj_target, 0),
        })
        .await);

    b.close();
    DocsParityObs {
        set_repo_bad_rel,
        set_repo_missing_proj,
        set_repo_ok,
        upsert_bad_path,
        upsert_inv,
        upsert_domain,
        upsert_stale,
        upsert_noop,
        upsert_id_clash,
        index_all,
        index_domain,
        for_files_match,
        for_files_empty,
        search_hits,
        read_full,
        read_toc,
        read_section,
        read_missing,
        mark_verified_bad_commit,
        mark_verified_ok,
        after_verify_commit,
        list_stale,
        rebuild_index,
    }
}

#[tokio::test]
async fn r5_docs_service_parity() {
    let repo = TempRepo::new("r5-docs");
    let root = repo.0.clone();
    let seen = parity_by_kind(move |kind| {
        let root = root.clone();
        async move { docs_service_parity_scenario(kind, root).await }
    })
    .await;
    assert_no_unsupported_rc("set_repo_ok", &seen.set_repo_ok);
    assert_no_unsupported_rc("upsert_inv", &seen.upsert_inv);
    assert_no_unsupported_rc("upsert_domain", &seen.upsert_domain);
    assert_no_unsupported_rc("mark_verified_ok", &seen.mark_verified_ok);
    assert_no_unsupported_rc("rebuild_index", &seen.rebuild_index);
    assert_no_unsupported_read("index_all", &seen.index_all);
    assert_no_unsupported_read("for_files_match", &seen.for_files_match);
    assert_no_unsupported_read("search_hits", &seen.search_hits);
    assert_no_unsupported_read("read_full", &seen.read_full);
    assert_no_unsupported_read("list_stale", &seen.list_stale);
    assert_eq!(
        seen.set_repo_ok.as_ref().unwrap().phase,
        v1::ReceiptPhase::Completed
    );
    assert_eq!(
        seen.upsert_inv.as_ref().unwrap().phase,
        v1::ReceiptPhase::Completed
    );
    assert_eq!(
        seen.upsert_domain.as_ref().unwrap().phase,
        v1::ReceiptPhase::Completed
    );
    assert_eq!(
        seen.upsert_stale.as_ref().unwrap().issue,
        Some(v1::IssueCode::RevisionConflict)
    );
    assert_eq!(seen.upsert_noop.as_ref().unwrap().revision, 1);
    assert_eq!(
        seen.upsert_id_clash.as_ref().unwrap().issue,
        Some(v1::IssueCode::InvalidArgument)
    );
    assert_eq!(seen.index_domain, Ok(vec!["dom-stream".to_owned()]));
    assert_eq!(
        seen.for_files_match,
        Ok((
            vec!["inv-routing".to_owned(), "dom-stream".to_owned()],
            false
        ))
    );
    assert_eq!(
        seen.for_files_empty,
        Ok((vec!["inv-routing".to_owned()], false))
    );
    assert_eq!(
        seen.search_hits,
        Ok(vec![(
            "dom-stream".to_owned(),
            "domain/stream.md".to_owned()
        )])
    );
    assert_eq!(
        seen.read_toc,
        Ok(vec!["Stream Domain".into(), "Backpressure".into()])
    );
    assert!(
        seen.read_section
            .as_ref()
            .unwrap()
            .as_deref()
            .unwrap()
            .contains("Overflow emits a gap frame")
    );
    assert_eq!(seen.read_missing, Err("InvalidPageCut".into()));
    assert_eq!(seen.after_verify_commit, Ok(Some("abcdef12".to_owned())));
    assert_eq!(seen.list_stale, Ok(Vec::new()));
    assert_eq!(seen.rebuild_index.as_ref().unwrap().revision, 2);
}

#[derive(Debug, PartialEq)]
struct ArtifactParityObs {
    bad_media: Result<(), String>,
    bad_filename: Result<(), String>,
    upload_ok: Result<(String, u64, String), String>,
    fetch_ok: Result<(Vec<u8>, u64, String), String>,
    fetch_wrong_sha: Result<(), String>,
    fetch_missing: Result<(), String>,
    send_missing_attach: W4,
    send_with_attach: W4,
    attached_item: Option<Vec<(String, u64, String, String)>>,
}

async fn artifacts_parity_scenario(b: Backend) -> ArtifactParityObs {
    let c = &b.client;
    let payload = b"hello artifact parity payload".to_vec();
    let bad_media = read(
        c.upload_artifact(v1::UploadArtifactRequest {
            target: Some(env()),
            media_type: "invalid".into(),
            filename: "a.txt".into(),
            data: payload.clone(),
            thread_id: None,
            mission_id: None,
        })
        .await,
    )
    .map(|_| ());
    let bad_filename = read(
        c.upload_artifact(v1::UploadArtifactRequest {
            target: Some(env()),
            media_type: "text/plain".into(),
            filename: "../a.txt".into(),
            data: payload.clone(),
            thread_id: None,
            mission_id: None,
        })
        .await,
    )
    .map(|_| ());

    let uploaded = c
        .upload_artifact(v1::UploadArtifactRequest {
            target: Some(v1::Target {
                mission_id: Some(MISSION_LIVE.into()),
                ..env()
            }),
            media_type: "text/plain".into(),
            filename: "note.txt".into(),
            data: payload.clone(),
            thread_id: Some(THREAD_MAP_VIEW.into()),
            mission_id: Some(MISSION_LIVE.into()),
        })
        .await;
    let (artifact_ref, upload_ok) = match uploaded {
        Ok(resp) => {
            let r = resp.artifact_ref.clone().expect("artifact_ref");
            let summary = (r.kind.clone(), resp.size_bytes, resp.sha256.clone());
            (Some((r, resp.sha256)), Ok(summary))
        }
        Err(err) => (None, Err(variant(&err))),
    };

    let (fetch_ok, fetch_wrong_sha) = if let Some((ref art_ref, ref sha)) = artifact_ref {
        let fetched = match c
            .fetch_artifact(v1::FetchArtifactRequest {
                target: Some(env()),
                artifact_id: art_ref.id.clone(),
                expected_sha256: sha.clone(),
                offset: 0,
            })
            .await
        {
            Ok(mut stream) => {
                let mut bytes = Vec::new();
                let mut total = 0u64;
                let mut got_sha = String::new();
                let mut err = None;
                while let Some(chunk) = stream.next().await {
                    match chunk {
                        Ok(ch) => {
                            bytes.extend_from_slice(&ch.data);
                            total = ch.total_bytes;
                            got_sha = ch.sha256;
                        }
                        Err(e) => {
                            err = Some(variant(&e));
                            break;
                        }
                    }
                }
                match err {
                    Some(e) => Err(e),
                    None => Ok((bytes, total, got_sha)),
                }
            }
            Err(e) => Err(variant(&e)),
        };
        let wrong_sha = read(
            c.fetch_artifact(v1::FetchArtifactRequest {
                target: Some(env()),
                artifact_id: art_ref.id.clone(),
                expected_sha256: "0".repeat(64),
                offset: 0,
            })
            .await,
        )
        .map(|_| ());
        (fetched, wrong_sha)
    } else {
        (Err("NoUpload".into()), Err("NoUpload".into()))
    };

    let fetch_missing = read(
        c.fetch_artifact(v1::FetchArtifactRequest {
            target: Some(env()),
            artifact_id: "artifact-missing".into(),
            expected_sha256: String::new(),
            offset: 0,
        })
        .await,
    )
    .map(|_| ());

    // Use an idle agent (`AGENT_OFFLINE_SUITE` is done/idle or stop `AGENT_MAP_VIEW` first).
    let agent_target = v1::Target {
        mission_id: Some(MISSION_LIVE.into()),
        thread_id: Some(THREAD_MAP_VIEW.into()),
        entity_id: Some(AGENT_MAP_VIEW.into()),
        ..env()
    };
    let batch_id = format!("msg-attach-{}", uuid::Uuid::now_v7());
    let msg_bytes = b"please review attached note".to_vec();
    let staged = c
        .stage_batch(v1::StageBatchRequest {
            meta: m(agent_target.clone(), 0),
            batch_id: batch_id.clone(),
            purpose: Some(v1::StagePurpose::MessageBody as i32),
            ordinal: 0,
            chunk: msg_bytes.clone(),
            final_chunk: true,
            digest: akort_client::staging::digest(&msg_bytes),
        })
        .await
        .expect("stage message");
    let msg_ref = staged.result.expect("staged ref");

    let send_missing_attach = w4_anon(
        &c.send(v1::SendRequest {
            meta: m(agent_target.clone(), 0),
            message_ref: Some(msg_ref.clone()),
            attachment_refs: vec![v1::Ref {
                kind: "artifacts".into(),
                id: "artifact-missing".into(),
                revision: 1,
                environment_id: ENV_LOCAL.into(),
            }],
            ..Default::default()
        })
        .await,
    );

    // Stop AGENT_MAP_VIEW so it is idle and ready for the send.
    let _ = c
        .stop_subtree(v1::StopSubtreeRequest {
            meta: m(env(), 0),
            scope_ref: Some(v1::Ref {
                kind: "agent".into(),
                id: AGENT_MAP_VIEW.into(),
                revision: 0,
                environment_id: ENV_LOCAL.into(),
            }),
        })
        .await;
    let send_res = c
        .send(v1::SendRequest {
            meta: m(agent_target.clone(), 0),
            message_ref: Some(msg_ref),
            attachment_refs: artifact_ref
                .as_ref()
                .map(|(r, _)| vec![r.clone()])
                .unwrap_or_default(),
            ..Default::default()
        })
        .await;
    let send_with_attach = w4_anon(&send_res);
    let attached_item = c
        .list_transcript(v1::ListTranscriptRequest {
            window: Some(v1::Window {
                target: Some(v1::Target {
                    thread_id: Some(THREAD_MAP_VIEW.into()),
                    ..env()
                }),
                page: Some(v1::PageRequest {
                    page_size: 50,
                    page_token: String::new(),
                }),
                ..Default::default()
            }),
            bounds: None,
        })
        .await
        .ok()
        .and_then(|resp| {
            resp.rows
                .into_iter()
                .rev()
                .find(|item| !item.attachments.is_empty())
                .map(|item| {
                    item.attachments
                        .into_iter()
                        .map(|a| (a.media_type, a.byte_size, a.sha256, a.name))
                        .collect()
                })
        });

    b.close();
    ArtifactParityObs {
        bad_media,
        bad_filename,
        upload_ok,
        fetch_ok,
        fetch_wrong_sha,
        fetch_missing,
        send_missing_attach,
        send_with_attach,
        attached_item,
    }
}

#[tokio::test]
async fn r5_artifacts_and_send_with_attachments_parity() {
    let seen = parity(artifacts_parity_scenario).await;
    assert_no_unsupported_read("upload_ok", &seen.upload_ok);
    assert_no_unsupported_read("fetch_ok", &seen.fetch_ok);
    assert_no_unsupported_rc("send_with_attach", &seen.send_with_attach);
    assert_eq!(seen.bad_media, Err("InvalidArgument".into()));
    assert_eq!(seen.bad_filename, Err("InvalidArgument".into()));
    let (kind, size, sha) = seen.upload_ok.expect("upload");
    assert_eq!(kind, "artifacts");
    assert_eq!(size, b"hello artifact parity payload".len() as u64);
    assert_eq!(
        seen.fetch_ok,
        Ok((b"hello artifact parity payload".to_vec(), size, sha.clone()))
    );
    assert_eq!(seen.fetch_missing, Err("NotFound".into()));
    assert_eq!(
        seen.send_missing_attach.as_ref().unwrap().issue,
        Some(v1::IssueCode::NotFound)
    );
    assert_eq!(
        seen.attached_item,
        Some(vec![("text/plain".into(), size, sha, "note.txt".into())])
    );
}

#[derive(Debug, PartialEq)]
struct BrowserParityObs {
    mint_ok: Result<(bool, bool, W4), String>,
    revoke_ok: W4,
    revoke_again: W4,
    revoke_missing: W4,
    bind_ok: W4,
    bind_dup: W4,
    list_after_bind: Result<Vec<(String, String)>, String>,
    invoke_unbound: Result<String, String>,
    invoke_read_bound: Result<String, String>,
    invoke_external_needs_approval: Result<bool, String>,
    approve_origin: W4,
    invoke_external_after_approve: Result<String, String>,
    unbind_ok: W4,
    list_after_unbind: Result<Vec<String>, String>,
}

async fn browser_service_parity_scenario(b: Backend) -> BrowserParityObs {
    let c = &b.client;
    let minted = c
        .mint_bridge_token(v1::MintBridgeTokenRequest {
            meta: m(env(), 0),
            profile_id: "profile-main".into(),
            ttl_secs: Some(120),
        })
        .await;
    let (token_id, mint_ok) = match minted {
        Ok(resp) => {
            let rc = w4_anon(&Ok(resp.receipt.clone().expect("receipt")));
            let id = resp.token_id.clone();
            (
                Some(id),
                Ok((!resp.token_id.is_empty(), resp.expires_at.is_some(), rc)),
            )
        }
        Err(e) => (None, Err(variant(&e))),
    };
    let revoke_ok = match &token_id {
        Some(id) => w4_anon(
            &c.revoke_bridge_token(v1::RevokeBridgeTokenRequest {
                meta: m(env(), 0),
                token_id: id.clone(),
            })
            .await,
        ),
        None => Err("NoToken".into()),
    };
    let revoke_again = match &token_id {
        Some(id) => w4_anon(
            &c.revoke_bridge_token(v1::RevokeBridgeTokenRequest {
                meta: m(env(), 0),
                token_id: id.clone(),
            })
            .await,
        ),
        None => Err("NoToken".into()),
    };
    let revoke_missing = w4(c
        .revoke_bridge_token(v1::RevokeBridgeTokenRequest {
            meta: m(env(), 0),
            token_id: "btok-missing".into(),
        })
        .await);

    let binding = v1::BrowserTabBinding {
        r#ref: Some(v1::Ref {
            kind: "tab_binding".into(),
            id: "btb-parity-1".into(),
            revision: 1,
            environment_id: ENV_LOCAL.into(),
        }),
        actor_id: AGENT_MAP_VIEW.into(),
        mission_id: MISSION_LIVE.into(),
        profile_id: "profile-main".into(),
        tab_id: "tab-7".into(),
        frame_id: "frame-0".into(),
        document_id: "doc-1".into(),
        origin: "HTTPS://App.Test:443".into(),
        attachment: Some(v1::BrowserTabAttachment::AkortTabGroup as i32),
        external_origin_approval: Some(v1::ExternalOriginApproval::NotRequired as i32),
    };
    let bind_ok = w4(c
        .bind_tab(v1::BindTabRequest {
            meta: m(env(), 0),
            binding: Some(binding.clone()),
        })
        .await);
    let bind_dup = w4(c
        .bind_tab(v1::BindTabRequest {
            meta: m(env(), 0),
            binding: Some(binding.clone()),
        })
        .await);
    let list_after_bind = read(
        c.list_tab_bindings(v1::ListTabBindingsRequest {
            window: Some(v1::Window {
                target: Some(v1::Target {
                    mission_id: Some(MISSION_LIVE.into()),
                    ..env()
                }),
                page: Some(v1::PageRequest {
                    page_size: 20,
                    page_token: String::new(),
                }),
                ..Default::default()
            }),
        })
        .await,
    )
    .map(|r| {
        r.rows
            .into_iter()
            .map(|row| (rid(&row.r#ref), row.origin))
            .collect()
    });

    let outcome_code =
        |res: Result<v1::BrowserToolResponse, ClientError>| -> Result<String, String> {
            read(res).map(|resp| match resp.outcome {
                Some(v1::browser_tool_response::Outcome::Error(err)) => err.code,
                Some(v1::browser_tool_response::Outcome::ApprovalRequest(_)) => {
                    "approval_request".into()
                }
                Some(v1::browser_tool_response::Outcome::ResultJson(_)) => "result_json".into(),
                None => "none".into(),
            })
        };

    let mut missing_binding = binding.clone();
    missing_binding.r#ref.as_mut().unwrap().id = "btb-absent".into();
    let invoke_unbound = outcome_code(
        c.invoke_browser_tool(v1::BrowserToolRequest {
            target: Some(env()),
            call_id: "call-unbound".into(),
            tool: Some(v1::BrowserTool::ReadPage as i32),
            binding: Some(missing_binding),
            arguments_json: "{}".into(),
        })
        .await,
    );
    let invoke_read_bound = outcome_code(
        c.invoke_browser_tool(v1::BrowserToolRequest {
            target: Some(env()),
            call_id: "call-read".into(),
            tool: Some(v1::BrowserTool::ReadPage as i32),
            binding: Some(binding.clone()),
            arguments_json: "{}".into(),
        })
        .await,
    );
    let ext_res = c
        .invoke_browser_tool(v1::BrowserToolRequest {
            target: Some(env()),
            call_id: "call-nav-ext".into(),
            tool: Some(v1::BrowserTool::Navigate as i32),
            binding: Some(binding.clone()),
            arguments_json: r#"{"url":"https://other.test/page"}"#.into(),
        })
        .await;
    let (approval_req_id, invoke_external_needs_approval) = match ext_res {
        Ok(v1::BrowserToolResponse {
            outcome: Some(v1::browser_tool_response::Outcome::ApprovalRequest(r)),
            ..
        }) => (Some(r.id), Ok(true)),
        Ok(_) => (None, Ok(false)),
        Err(e) => (None, Err(variant(&e))),
    };
    let approve_origin = match approval_req_id {
        Some(req_id) => w4_anon(
            &c.answer_request(v1::AnswerRequestRequest {
                meta: m(env(), 1),
                request_id: req_id,
                answer: Some(v1::RequestAnswer {
                    answer: Some(v1::request_answer::Answer::Approval(
                        v1::ApprovalDecision::AllowScope as i32,
                    )),
                }),
            })
            .await,
        ),
        None => Err("NoApprovalReq".into()),
    };
    let invoke_external_after_approve = outcome_code(
        c.invoke_browser_tool(v1::BrowserToolRequest {
            target: Some(env()),
            call_id: "call-nav-ext-2".into(),
            tool: Some(v1::BrowserTool::Navigate as i32),
            binding: Some(binding),
            arguments_json: r#"{"url":"https://other.test/page"}"#.into(),
        })
        .await,
    );
    let unbind_ok = w4(c
        .unbind_tab(v1::UnbindTabRequest {
            meta: m(env(), 0),
            binding_id: "btb-parity-1".into(),
        })
        .await);
    let list_after_unbind = read(
        c.list_tab_bindings(v1::ListTabBindingsRequest {
            window: Some(v1::Window {
                target: Some(v1::Target {
                    mission_id: Some(MISSION_LIVE.into()),
                    ..env()
                }),
                page: Some(v1::PageRequest {
                    page_size: 20,
                    page_token: String::new(),
                }),
                ..Default::default()
            }),
        })
        .await,
    )
    .map(|r| r.rows.into_iter().map(|row| rid(&row.r#ref)).collect());

    b.close();
    BrowserParityObs {
        mint_ok,
        revoke_ok,
        revoke_again,
        revoke_missing,
        bind_ok,
        bind_dup,
        list_after_bind,
        invoke_unbound,
        invoke_read_bound,
        invoke_external_needs_approval,
        approve_origin,
        invoke_external_after_approve,
        unbind_ok,
        list_after_unbind,
    }
}

#[tokio::test]
async fn r5_browser_service_parity() {
    let seen = parity(browser_service_parity_scenario).await;
    assert_no_unsupported_read("mint_ok", &seen.mint_ok);
    assert_no_unsupported_rc("revoke_ok", &seen.revoke_ok);
    assert_no_unsupported_rc("bind_ok", &seen.bind_ok);
    assert_no_unsupported_read("list_after_bind", &seen.list_after_bind);
    assert_no_unsupported_read("invoke_read_bound", &seen.invoke_read_bound);
    assert_no_unsupported_rc("unbind_ok", &seen.unbind_ok);
    assert_eq!(
        seen.bind_ok.as_ref().unwrap().phase,
        v1::ReceiptPhase::Completed
    );
    assert_eq!(
        seen.bind_dup.as_ref().unwrap().issue,
        Some(v1::IssueCode::RevisionConflict)
    );
    assert_eq!(
        seen.list_after_bind,
        Ok(vec![("btb-parity-1".into(), "https://app.test".into())])
    );
    assert_eq!(seen.invoke_unbound, Ok("not_bound".into()));
    assert_eq!(seen.invoke_read_bound, Ok("tool_unavailable".into()));
    assert_eq!(seen.invoke_external_needs_approval, Ok(true));
    assert_eq!(
        seen.approve_origin.as_ref().unwrap().phase,
        v1::ReceiptPhase::Completed
    );
    assert_eq!(
        seen.invoke_external_after_approve,
        Ok("tool_unavailable".into())
    );
    assert_eq!(
        seen.unbind_ok.as_ref().unwrap().phase,
        v1::ReceiptPhase::Completed
    );
    assert_eq!(seen.list_after_unbind, Ok(Vec::new()));
}

#[derive(Debug, PartialEq)]
struct WaveScopeRemediationObs {
    open_wave_ok: W4,
    open_wave_dup: W4,
    seal_wave_empty: W4,
    seal_wave_bad_gen: W4,
    notify_watcher_missing: W4,
    scope_missing: Result<(), String>,
    update_scope_1: W4,
    update_scope_stale: W4,
    get_scope_1: Result<(String, usize), String>,
    criteria_open: Result<(bool, usize, usize, usize), String>,
    update_scope_2: W4,
    criteria_done: Result<(bool, usize, usize, usize), String>,
    lane_inspect_ok: Result<(bool, Option<i32>, Option<String>), String>,
    lane_inspect_missing: Result<(), String>,
    declare_res_ok: W4,
    declare_res_zero: W4,
    acquire_declared: Result<(v1::ReceiptPhase, Option<v1::IssueCode>), String>,
    push_register: W4,
    push_bad_platform: W4,
    push_unregister: W4,
    login_by_provider: W4,
    login_bad_callback: W4,
    login_empty: W4,
    unscoped_pr_checks: usize,
    unscoped_pr_threads: usize,
    unscoped_pr_changes_ok: bool,
    unscoped_pr_hunks_ok: bool,
    unscoped_markers_ok: bool,
}

async fn wave_scope_remediation_scenario(b: Backend) -> WaveScopeRemediationObs {
    let c = &b.client;
    let wave_id = uuid::Uuid::now_v7().to_string();
    let open_wave_ok = w4_anon(
        &c.open_wave(v1::OpenWaveRequest {
            meta: m(env(), 0),
            wave_id: wave_id.clone(),
            parent_id: AGENT_COORDINATOR.into(),
            rule: Some(v1::WaveRule::All as i32),
            expected_count: None,
            failure_policy: Some(v1::WaveFailurePolicy::FailFast as i32),
        })
        .await,
    );
    let open_wave_dup = w4_anon(
        &c.open_wave(v1::OpenWaveRequest {
            meta: m(env(), 0),
            wave_id: wave_id.clone(),
            parent_id: AGENT_COORDINATOR.into(),
            rule: None,
            expected_count: None,
            failure_policy: None,
        })
        .await,
    );
    let seal_wave_empty = w4(c
        .seal_wave(v1::SealWaveRequest {
            meta: m(env(), 0),
            wave_id: wave_id.clone(),
            expected_generation: 1,
        })
        .await);
    let seal_wave_bad_gen = w4(c
        .seal_wave(v1::SealWaveRequest {
            meta: m(env(), 0),
            wave_id,
            expected_generation: 9,
        })
        .await);
    let notify_watcher_missing = w4(c
        .notify_watcher_parent(v1::NotifyWatcherParentRequest {
            meta: m(env(), 0),
            watcher_id: "watcher-missing".into(),
            watcher_generation: 1,
            trigger_key: "trig-1".into(),
            notification_idempotency_key: "nk-1".into(),
            result_ref: None,
        })
        .await);

    let scope_target = v1::Target {
        mission_id: Some(MISSION_LIVE.into()),
        entity_id: Some(AGENT_LOCATION_STREAM.into()),
        ..env()
    };
    let scope_missing = read(c.get_scope(scope_target.clone()).await).map(|_| ());
    let update_scope_1 = w4(c
        .update_scope(v1::UpdateScopeRequest {
            meta: m(scope_target.clone(), 0),
            expected_revision: 0,
            patch: Some(v1::LeadScopePatch {
                objective: Some("Ship stream parity".into()),
                criteria: vec![v1::ScopeCriterion {
                    id: "c1".into(),
                    description: "All RPCs work".into(),
                    state: Some(v1::ScopeCriterionState::Open as i32),
                    evidence_ref: None,
                    waived_by: None,
                    reason: None,
                }],
                ..Default::default()
            }),
        })
        .await);
    let update_scope_stale = w4(c
        .update_scope(v1::UpdateScopeRequest {
            meta: m(scope_target.clone(), 0),
            expected_revision: 0,
            patch: Some(v1::LeadScopePatch {
                objective: Some("Stale".into()),
                ..Default::default()
            }),
        })
        .await);
    let get_scope_1 =
        read(c.get_scope(scope_target.clone()).await).map(|s| (s.objective, s.criteria.len()));
    let criteria_open = read(c.check_scope_criteria(scope_target.clone()).await)
        .map(|r| (r.complete, r.open.len(), r.verified.len(), r.waived.len()));
    let update_scope_2 = w4(c
        .update_scope(v1::UpdateScopeRequest {
            meta: m(scope_target.clone(), 1),
            expected_revision: 1,
            patch: Some(v1::LeadScopePatch {
                criteria: vec![v1::ScopeCriterion {
                    id: "c1".into(),
                    description: "All RPCs work".into(),
                    state: Some(v1::ScopeCriterionState::Verified as i32),
                    evidence_ref: Some(v1::Ref {
                        kind: "attestations".into(),
                        id: "att-1".into(),
                        revision: 1,
                        environment_id: ENV_LOCAL.into(),
                    }),
                    waived_by: None,
                    reason: None,
                }],
                ..Default::default()
            }),
        })
        .await);
    let criteria_done = read(c.check_scope_criteria(scope_target).await)
        .map(|r| (r.complete, r.open.len(), r.verified.len(), r.waived.len()));

    let lane_inspect_ok = read(c.lane_inspect(node_target(NODE_MAP_VIEW)).await)
        .map(|i| (i.gate.is_some(), i.verdict, i.reviewed_sha));
    let lane_inspect_missing = read(c.lane_inspect(node_target("node-missing")).await).map(|_| ());

    let declare_res_ok = w4(c
        .declare_resource(v1::DeclareResourceRequest {
            meta: m(env(), 0),
            resource_key: "r5-bench".into(),
            capacity: 2,
        })
        .await);
    let declare_res_zero = w4(c
        .declare_resource(v1::DeclareResourceRequest {
            meta: m(env(), 0),
            resource_key: "r5-bench".into(),
            capacity: 0,
        })
        .await);
    let acquire_declared = read(
        c.acquire_lease(v1::AcquireLeaseRequest {
            meta: m(env(), 0),
            resource_key: "r5-bench".into(),
            slots: 1,
            holder_id: AGENT_MAP_VIEW.into(),
            ..Default::default()
        })
        .await,
    )
    .map(|r| (phase(&r), issue_code(&r)));

    let push_register = w4(c
        .register_push_token(v1::RegisterPushTokenRequest {
            meta: m(env(), 0),
            device_id: "phone-r5".into(),
            platform: "ios".into(),
            token: "apns-token-1".into(),
            endpoint: None,
            topic: Some("dev.akort.app".into()),
            unregister: false,
        })
        .await);
    let push_bad_platform = w4(c
        .register_push_token(v1::RegisterPushTokenRequest {
            meta: m(env(), 0),
            device_id: "phone-r5".into(),
            platform: "windows".into(),
            token: "tok".into(),
            endpoint: None,
            topic: None,
            unregister: false,
        })
        .await);
    let push_unregister = w4(c
        .register_push_token(v1::RegisterPushTokenRequest {
            meta: m(env(), 0),
            device_id: "phone-r5".into(),
            platform: String::new(),
            token: String::new(),
            endpoint: None,
            topic: None,
            unregister: true,
        })
        .await);

    let login_by_provider = w4_anon(
        &c.launch_local_account_login(v1::LaunchLocalAccountLoginRequest {
            meta: m(env(), 0),
            source_id: String::new(),
            provider_key: "codex".into(),
            login_profile: Some("default".into()),
            callback_uri: Some("http://127.0.0.1:4321/cb".into()),
            account_name: None,
        })
        .await,
    );
    let login_bad_callback = w4(c
        .launch_local_account_login(v1::LaunchLocalAccountLoginRequest {
            meta: m(env(), 0),
            source_id: String::new(),
            provider_key: "codex".into(),
            login_profile: None,
            callback_uri: Some("https://evil.example/cb".into()),
            account_name: None,
        })
        .await);
    let login_empty = w4(c
        .launch_local_account_login(v1::LaunchLocalAccountLoginRequest {
            meta: m(env(), 0),
            source_id: String::new(),
            provider_key: String::new(),
            login_profile: None,
            callback_uri: None,
            account_name: None,
        })
        .await);

    let unscoped_pr_checks = c
        .list_pr_checks(v1::ListPrChecksRequest {
            window: window(100, ""),
            pr_id: String::new(),
        })
        .await
        .expect("list_pr_checks")
        .rows
        .len();
    let unscoped_pr_threads = c
        .list_threads(v1::ListThreadsRequest {
            window: window(100, ""),
            pr_id: String::new(),
        })
        .await
        .expect("list_threads")
        .rows
        .len();
    let unscoped_pr_changes = c
        .list_changes(v1::ListChangesRequest {
            window: window(100, ""),
            pr_id: String::new(),
        })
        .await
        .expect("list_changes")
        .rows
        .len();
    let unscoped_pr_hunks = c
        .list_hunks(v1::ListHunksRequest {
            window: window(100, ""),
            file_id: String::new(),
        })
        .await
        .expect("list_hunks")
        .rows
        .len();
    let unscoped_markers = c
        .list_markers(v1::ListMarkersRequest {
            window: window(100, ""),
        })
        .await
        .expect("list_markers")
        .rows
        .len();
    if b.kind == Kind::Shadow {
        assert!(unscoped_pr_changes > 0);
        assert!(unscoped_pr_hunks > 0);
        assert!(unscoped_markers > 0);
    }

    b.close();
    WaveScopeRemediationObs {
        open_wave_ok,
        open_wave_dup,
        seal_wave_empty,
        seal_wave_bad_gen,
        notify_watcher_missing,
        scope_missing,
        update_scope_1,
        update_scope_stale,
        get_scope_1,
        criteria_open,
        update_scope_2,
        criteria_done,
        lane_inspect_ok,
        lane_inspect_missing,
        declare_res_ok,
        declare_res_zero,
        acquire_declared,
        push_register,
        push_bad_platform,
        push_unregister,
        login_by_provider,
        login_bad_callback,
        login_empty,
        unscoped_pr_checks,
        unscoped_pr_threads,
        unscoped_pr_changes_ok: true,
        unscoped_pr_hunks_ok: true,
        unscoped_markers_ok: true,
    }
}

#[tokio::test]
async fn r5_wave_lane_scope_remediation_parity() {
    let seen = parity(wave_scope_remediation_scenario).await;
    assert_no_unsupported_rc("open_wave_ok", &seen.open_wave_ok);
    assert_no_unsupported_rc("seal_wave_empty", &seen.seal_wave_empty);
    assert_no_unsupported_rc("notify_watcher_missing", &seen.notify_watcher_missing);
    assert_no_unsupported_rc("update_scope_1", &seen.update_scope_1);
    assert_no_unsupported_read("get_scope_1", &seen.get_scope_1);
    assert_no_unsupported_read("lane_inspect_ok", &seen.lane_inspect_ok);
    assert_no_unsupported_rc("declare_res_ok", &seen.declare_res_ok);
    assert_no_unsupported_rc("push_register", &seen.push_register);
    assert_no_unsupported_rc("login_by_provider", &seen.login_by_provider);
    assert_eq!(
        seen.open_wave_ok.as_ref().unwrap().phase,
        v1::ReceiptPhase::Completed
    );
    assert_eq!(
        seen.open_wave_dup.as_ref().unwrap().issue,
        Some(v1::IssueCode::RevisionConflict)
    );
    assert_eq!(
        seen.seal_wave_empty.as_ref().unwrap().issue,
        Some(v1::IssueCode::InvalidArgument)
    );
    assert_eq!(
        seen.seal_wave_bad_gen.as_ref().unwrap().issue,
        Some(v1::IssueCode::RevisionConflict)
    );
    assert_eq!(seen.scope_missing, Err("InvalidPageCut".into()));
    assert_eq!(seen.get_scope_1, Ok(("Ship stream parity".into(), 1)));
    assert_eq!(seen.criteria_open, Ok((false, 1, 0, 0)));
    assert_eq!(seen.criteria_done, Ok((true, 0, 1, 0)));
    assert!(seen.lane_inspect_ok.as_ref().unwrap().0);
    assert_eq!(seen.lane_inspect_missing, Err("NotFound".into()));
    assert_eq!(
        seen.declare_res_ok.as_ref().unwrap().phase,
        v1::ReceiptPhase::Completed
    );
    assert_eq!(
        seen.acquire_declared,
        Ok((v1::ReceiptPhase::Completed, None))
    );
    assert_eq!(
        seen.push_register.as_ref().unwrap().phase,
        v1::ReceiptPhase::Completed
    );
    assert_eq!(
        seen.push_unregister.as_ref().unwrap().phase,
        v1::ReceiptPhase::Completed
    );
    assert_eq!(
        seen.login_by_provider.as_ref().unwrap().phase,
        v1::ReceiptPhase::Accepted
    );
    assert!(seen.unscoped_pr_checks > 0);
    assert!(seen.unscoped_pr_threads > 0);
    assert!(seen.unscoped_pr_changes_ok);
    assert!(seen.unscoped_pr_hunks_ok);
    assert!(seen.unscoped_markers_ok);
}

type ReceiptRefObs = Result<
    (
        v1::ReceiptPhase,
        Option<(String, String)>,
        Option<v1::IssueCode>,
    ),
    String,
>;
type ReceiptDeltaObs = Result<
    (
        v1::ReceiptPhase,
        Option<(String, String)>,
        bool,
        Option<v1::IssueCode>,
    ),
    String,
>;
type ReceiptKindObs = Result<
    (
        v1::ReceiptPhase,
        Option<String>,
        bool,
        Option<v1::IssueCode>,
    ),
    String,
>;

#[derive(Debug, PartialEq)]
struct R5CommandsObs {
    upsert_project: W4,
    update_stage_missing: W4,
    ask_parent: W4,
    escalate: W4,
    set_permissions: ReceiptRefObs,
    review_delta: ReceiptDeltaObs,
    publish_contract: W4,
    publish_contract_stale: W4,
    link_pr: W4,
    generate_guide: W4,
    withdraw_merge_missing: W4,
    unlink_pr: W4,
    discover_models: ReceiptRefObs,
    update_role: W4,
    link_environment: W4,
    unlink_environment: W4,
    dispatch_branch: W4,
    deliver_peer_message: W4,
    force_release: ReceiptKindObs,
}

async fn r5_commands_parity_scenario(b: Backend) -> R5CommandsObs {
    let c = &b.client;

    let upsert_project = w4_anon(
        &c.upsert_project(v1::UpsertProjectRequest {
            meta: m(env(), 0),
            name: "R5 demo".into(),
            workspace_ref: Some(v1::Ref {
                kind: "workspace".into(),
                id: "ws-r5-demo".into(),
                revision: 1,
                environment_id: ENV_LOCAL.into(),
            }),
            settings: None,
        })
        .await,
    );

    if b.kind == Kind::Shadow {
        let checks = c
            .list_checks(v1::ListChecksRequest {
                window: window(50, ""),
                stage_id: String::new(),
            })
            .await
            .expect("list_checks");
        let check_id = rid(&checks.rows.first().expect("shadow seeded check").r#ref);
        let ok = c
            .update_stage(v1::UpdateStageRequest {
                meta: m(env(), 0),
                check_id,
                evidence_ref: None,
                waive_reason: Some("owner verified".into()),
            })
            .await
            .expect("shadow update_stage");
        assert_eq!(phase(&ok), v1::ReceiptPhase::Completed);
    }
    let update_stage_missing = w4(c
        .update_stage(v1::UpdateStageRequest {
            meta: m(env(), 0),
            check_id: "check-missing".into(),
            evidence_ref: None,
            waive_reason: Some("owner verified".into()),
        })
        .await);

    // Owner cannot call AskParent (agents only) -> PermissionDenied on both backends, never Unsupported.
    let ask_parent = w4(c
        .ask_parent(v1::AskParentRequest {
            meta: m(env(), 0),
            context_ref: None,
        })
        .await);

    // Escalate an existing Owner-addressed request -> GateBlocked on both backends, never Unsupported.
    let escalate = w4(c
        .escalate(v1::EscalateRequest {
            meta: m(env(), 0),
            request_id: REQUEST_REFRESH.into(),
        })
        .await);

    let set_permissions = read(
        c.set_permissions(v1::SetPermissionsRequest {
            meta: m(
                v1::Target {
                    mission_id: Some(MISSION_LIVE.into()),
                    ..env()
                },
                0,
            ),
            scope: Some(v1::PermissionScope::Mission as i32),
            mode: Some(v1::RuntimeMode::FullAccess as i32),
        })
        .await,
    )
    .map(|r| {
        (
            phase(&r),
            r.result.as_ref().map(|x| (x.kind.clone(), x.id.clone())),
            issue_code(&r),
        )
    });

    let nodes = c
        .list_nodes(v1::ListNodesRequest {
            window: window(100, ""),
        })
        .await
        .expect("list_nodes");
    let map_node = nodes
        .rows
        .iter()
        .find(|n| n.id == NODE_MAP_VIEW)
        .expect("NODE_MAP_VIEW");
    let map_rev = map_node.revision;
    let review_delta = read(
        c.review_delta(v1::ReviewDeltaRequest {
            meta: m(node_target(NODE_MAP_VIEW), 0),
            structural_revision: map_node.structural_revision,
            review_generation: map_node.review_generation,
            decision: Some(v1::DeltaDecision::Approve as i32),
        })
        .await,
    )
    .map(|r| {
        (
            phase(&r),
            r.result.as_ref().map(|x| (x.kind.clone(), x.id.clone())),
            r.revision == map_rev + 1,
            issue_code(&r),
        )
    });

    let publish_contract = w4(c
        .publish_contract(v1::PublishContractRequest {
            meta: m(node_target(NODE_MAP_VIEW), 0),
            name: "r5.api".into(),
            signature_ref: Some(v1::Ref {
                kind: "artifacts".into(),
                id: "sig-r5".into(),
                revision: 1,
                environment_id: ENV_LOCAL.into(),
            }),
            expected_version: 0,
        })
        .await);
    let publish_contract_stale = w4(c
        .publish_contract(v1::PublishContractRequest {
            meta: m(node_target(NODE_MAP_VIEW), 0),
            name: "r5.api".into(),
            signature_ref: Some(v1::Ref {
                kind: "artifacts".into(),
                id: "sig-r5".into(),
                revision: 1,
                environment_id: ENV_LOCAL.into(),
            }),
            expected_version: 0,
        })
        .await);

    let link_pr = w4(c
        .link_pr(v1::LinkPrRequest {
            meta: m(node_target(NODE_FALLBACK_MARKER), 0),
            repo_id: "atlas-app".into(),
            number: 999,
        })
        .await);
    let generate_guide = w4(c
        .generate_guide(v1::GenerateGuideRequest {
            meta: m(
                v1::Target {
                    entity_id: Some(PR_248.into()),
                    ..env()
                },
                0,
            ),
            head_sha: HEAD_248.into(),
        })
        .await);
    let withdraw_merge_missing = w4(c
        .withdraw_merge(v1::WithdrawMergeRequest {
            meta: m(
                v1::Target {
                    entity_id: Some(PR_248.into()),
                    ..env()
                },
                1,
            ),
            head_sha: HEAD_248.into(),
        })
        .await);
    let unlink_pr = w4(c
        .unlink_pr(v1::UnlinkPrRequest {
            meta: m(
                v1::Target {
                    entity_id: Some("pr-atlas-app-999".into()),
                    ..env()
                },
                1,
            ),
        })
        .await);

    let discover_models = read(
        c.discover_models(v1::DiscoverModelsRequest {
            meta: m(
                v1::Target {
                    entity_id: Some(HARNESS_CODEX.into()),
                    ..env()
                },
                0,
            ),
        })
        .await,
    )
    .map(|r| {
        (
            phase(&r),
            r.result.as_ref().map(|x| (x.kind.clone(), x.id.clone())),
            issue_code(&r),
        )
    });

    let update_role = w4(c
        .update_role(v1::UpdateRoleRequest {
            meta: m(
                v1::Target {
                    entity_id: Some("lead".into()),
                    ..env()
                },
                0,
            ),
            config_ref: Some(v1::Ref {
                kind: "role_config".into(),
                id: "lead-cfg-1".into(),
                revision: 1,
                environment_id: ENV_LOCAL.into(),
            }),
        })
        .await);

    let link_environment = w4(c
        .link_environment(v1::LinkEnvironmentRequest {
            meta: m(env(), 0),
            route_ref: Some(v1::Ref {
                kind: "tailscale".into(),
                id: "peer-r5.ts.net".into(),
                revision: 0,
                environment_id: "env-peer-r5".into(),
            }),
        })
        .await);
    let unlink_environment = w4(c
        .unlink_environment(v1::UnlinkEnvironmentRequest {
            meta: m(
                v1::Target {
                    entity_id: Some("env-peer-r5".into()),
                    ..env()
                },
                0,
            ),
        })
        .await);

    let dispatch_branch = w4_anon(
        &c.dispatch_branch(v1::DispatchBranchRequest {
            meta: m(node_target(NODE_MAP_VIEW), 0),
            peer_env_id: ENV_STUDIO.into(),
            repo_id: "atlas-app".into(),
            worktree_path: String::new(),
            trust_profile: "default".into(),
            include_untracked: false,
        })
        .await,
    );

    let deliver_peer_message = w4(c
        .deliver_peer_message(v1::DeliverPeerMessageRequest {
            meta: m(env(), 0),
            origin_id: ENV_STUDIO.into(),
            message_id: "msg-r5-1".into(),
            payload_ref: Some(v1::Ref {
                kind: "payload".into(),
                id: "p1".into(),
                revision: 1,
                environment_id: ENV_STUDIO.into(),
            }),
            envelope: None,
        })
        .await);

    let _ = c
        .declare_resource(v1::DeclareResourceRequest {
            meta: m(env(), 0),
            resource_key: "r5-lock".into(),
            capacity: 1,
        })
        .await;
    let acq = c
        .acquire_lease(v1::AcquireLeaseRequest {
            meta: m(env(), 0),
            resource_key: "r5-lock".into(),
            slots: 1,
            holder_id: AGENT_MAP_VIEW.into(),
            ..Default::default()
        })
        .await
        .expect("acquire_lease");
    let lease_id = acq
        .result
        .as_ref()
        .map(|r| r.id.clone())
        .unwrap_or_default();
    let leases = c
        .list_leases(v1::ListLeasesRequest {
            window: window(100, ""),
            resource_key: Some("r5-lock".into()),
        })
        .await
        .expect("list_leases");
    let lease_fence = leases
        .rows
        .iter()
        .find(|l| rid(&l.r#ref) == lease_id)
        .map(|l| l.fence)
        .unwrap_or(0);
    let force_release = read(
        c.force_release(v1::ForceReleaseRequest {
            meta: m(env(), 0),
            lease_id,
            fence: lease_fence,
            confirmation_ref: Some(v1::Ref {
                kind: "owner_confirm".into(),
                id: "confirm-1".into(),
                revision: 1,
                environment_id: ENV_LOCAL.into(),
            }),
            confirm_quiesced: false,
        })
        .await,
    )
    .map(|r| {
        (
            phase(&r),
            r.result.as_ref().map(|x| x.kind.clone()),
            r.revision == lease_fence + 1,
            issue_code(&r),
        )
    });

    b.close();
    R5CommandsObs {
        upsert_project,
        update_stage_missing,
        ask_parent,
        escalate,
        set_permissions,
        review_delta,
        publish_contract,
        publish_contract_stale,
        link_pr,
        generate_guide,
        withdraw_merge_missing,
        unlink_pr,
        discover_models,
        update_role,
        link_environment,
        unlink_environment,
        dispatch_branch,
        deliver_peer_message,
        force_release,
    }
}

#[tokio::test]
async fn r5_commands_full_parity() {
    let seen = parity(r5_commands_parity_scenario).await;
    for (name, res) in [
        ("upsert_project", &seen.upsert_project),
        ("update_stage_missing", &seen.update_stage_missing),
        ("ask_parent", &seen.ask_parent),
        ("escalate", &seen.escalate),
        ("publish_contract", &seen.publish_contract),
        ("publish_contract_stale", &seen.publish_contract_stale),
        ("link_pr", &seen.link_pr),
        ("generate_guide", &seen.generate_guide),
        ("withdraw_merge_missing", &seen.withdraw_merge_missing),
        ("unlink_pr", &seen.unlink_pr),
        ("update_role", &seen.update_role),
        ("link_environment", &seen.link_environment),
        ("unlink_environment", &seen.unlink_environment),
        ("dispatch_branch", &seen.dispatch_branch),
        ("deliver_peer_message", &seen.deliver_peer_message),
    ] {
        assert_no_unsupported_rc(name, res);
    }
    assert_eq!(
        seen.upsert_project.as_ref().unwrap().phase,
        v1::ReceiptPhase::Completed
    );
    assert_eq!(
        seen.set_permissions,
        Ok((
            v1::ReceiptPhase::Completed,
            Some(("missions".into(), MISSION_LIVE.into())),
            None
        ))
    );
    assert_eq!(
        seen.review_delta,
        Ok((
            v1::ReceiptPhase::Completed,
            Some(("plan_nodes".into(), NODE_MAP_VIEW.into())),
            true,
            None
        ))
    );
    assert_eq!(
        seen.publish_contract.as_ref().unwrap().phase,
        v1::ReceiptPhase::Completed
    );
    assert_eq!(
        seen.publish_contract_stale.as_ref().unwrap().issue,
        Some(v1::IssueCode::RevisionConflict)
    );
    assert_eq!(
        seen.link_pr.as_ref().unwrap().phase,
        v1::ReceiptPhase::Completed
    );
    assert_eq!(
        seen.generate_guide.as_ref().unwrap().phase,
        v1::ReceiptPhase::Completed
    );
    assert_eq!(
        seen.unlink_pr.as_ref().unwrap().phase,
        v1::ReceiptPhase::Completed
    );
    assert_eq!(
        seen.discover_models,
        Ok((
            v1::ReceiptPhase::Accepted,
            Some(("harnesses".into(), HARNESS_CODEX.into())),
            None
        ))
    );
    assert_eq!(
        seen.update_role.as_ref().unwrap().phase,
        v1::ReceiptPhase::Completed
    );
    assert_eq!(
        seen.link_environment.as_ref().unwrap().phase,
        v1::ReceiptPhase::Completed
    );
    assert_eq!(
        seen.unlink_environment.as_ref().unwrap().phase,
        v1::ReceiptPhase::Completed
    );
    assert_eq!(
        seen.force_release,
        Ok((
            v1::ReceiptPhase::Accepted,
            Some("leases".into()),
            true,
            None
        ))
    );
}

#[derive(Debug, PartialEq)]
struct F922ParityObs {
    default_ttl_is_30d: bool,
    bad_profile_err: Result<(), String>,
    zero_ttl_err: Result<(), String>,
    over_max_ttl_err: Result<(), String>,
    invalid_bind_err: Result<(), String>,
}

async fn f922_parity_scenario(b: Backend) -> F922ParityObs {
    let c = &b.client;
    let default_mint = c
        .mint_bridge_token(v1::MintBridgeTokenRequest {
            meta: m(env(), 0),
            profile_id: "f922-profile".into(),
            ttl_secs: None,
        })
        .await
        .expect("default mint");
    let explicit_30d_mint = c
        .mint_bridge_token(v1::MintBridgeTokenRequest {
            meta: m(env(), 0),
            profile_id: "f922-profile".into(),
            ttl_secs: Some(30 * 24 * 60 * 60),
        })
        .await
        .expect("explicit 30d mint");
    let default_exp = default_mint
        .expires_at
        .as_ref()
        .map(|t| t.seconds)
        .unwrap_or(0);
    let explicit_exp = explicit_30d_mint
        .expires_at
        .as_ref()
        .map(|t| t.seconds)
        .unwrap_or(0);
    let default_ttl_is_30d = default_exp > 0 && (explicit_exp - default_exp).abs() <= 10;

    let bad_profile_err = read(
        c.mint_bridge_token(v1::MintBridgeTokenRequest {
            meta: m(env(), 0),
            profile_id: "bad:profile".into(),
            ttl_secs: None,
        })
        .await
        .map(|_| ()),
    );
    let zero_ttl_err = read(
        c.mint_bridge_token(v1::MintBridgeTokenRequest {
            meta: m(env(), 0),
            profile_id: "f922-profile".into(),
            ttl_secs: Some(0),
        })
        .await
        .map(|_| ()),
    );
    let over_max_ttl_err = read(
        c.mint_bridge_token(v1::MintBridgeTokenRequest {
            meta: m(env(), 0),
            profile_id: "f922-profile".into(),
            ttl_secs: Some(365 * 24 * 60 * 60 + 1),
        })
        .await
        .map(|_| ()),
    );
    let invalid_bind_err = read(
        c.bind_tab(v1::BindTabRequest {
            meta: m(env(), 0),
            binding: None,
        })
        .await
        .map(|_| ()),
    );

    b.close();
    F922ParityObs {
        default_ttl_is_30d,
        bad_profile_err,
        zero_ttl_err,
        over_max_ttl_err,
        invalid_bind_err,
    }
}

#[tokio::test]
async fn r5_f922_validation_and_ttl_parity() {
    let seen = parity(f922_parity_scenario).await;
    assert!(seen.default_ttl_is_30d);
    assert_eq!(seen.bad_profile_err, Err("InvalidArgument".into()));
    assert_eq!(seen.zero_ttl_err, Err("InvalidArgument".into()));
    assert_eq!(seen.over_max_ttl_err, Err("InvalidArgument".into()));
    assert_eq!(seen.invalid_bind_err, Err("InvalidArgument".into()));
}

/// The sign-in call is direct on both backends: the same refusals, and never a receipt to look up.
#[tokio::test]
async fn continue_account_login_parity() {
    let seen = parity(|b| async move {
        let request = |environment_id: &str, code: Option<&str>| v1::ContinueAccountLoginRequest {
            target: Some(v1::Target {
                environment_id: environment_id.into(),
                ..env()
            }),
            client_request_id: akort_proto::new_request_id(),
            code: code.map(str::to_owned),
        };
        let here = env().environment_id;
        let mut seen = Vec::new();
        for request in [
            request(&here, None),
            request(&here, Some("4/code")),
            request(&here, Some("two\nlines")),
            request("env-elsewhere", Some("4/code")),
        ] {
            let answer = b.client.continue_account_login(request).await;
            seen.push(
                answer
                    .map(drop)
                    .map_err(|error| (variant(&error), error.to_string())),
            );
        }
        b.close();
        seen
    })
    .await;
    let kinds: Vec<_> = seen
        .iter()
        .map(|r| r.as_ref().unwrap_err().0.as_str())
        .collect();
    assert_eq!(
        kinds,
        ["NotFound", "NotFound", "InvalidArgument", "NotFound"]
    );
}
