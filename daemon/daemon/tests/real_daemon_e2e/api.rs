// SPDX-License-Identifier: AGPL-3.0-only
//! The public gRPC API over the daemon's Unix socket, as the desktop app reaches it.

use std::path::{Path, PathBuf};

use akort_proto::v1;
use akort_rpc::v1::mission_service_client::MissionServiceClient;
use akort_rpc::v1::project_service_client::ProjectServiceClient;
use akort_rpc::v1::routing_service_client::RoutingServiceClient;
use akort_rpc::v1::tree_service_client::TreeServiceClient;
use hyper_util::rt::TokioIo;
use tonic::metadata::{Ascii, MetadataValue};
use tonic::service::interceptor::InterceptedService;
use tonic::transport::{Channel, Endpoint, Uri};

use super::harness::{Akortd, LIMIT, Sandbox, until};

const DEVICE: &str = "desktop-local";

#[derive(Clone)]
pub struct Auth(MetadataValue<Ascii>);

impl tonic::service::Interceptor for Auth {
    fn call(&mut self, mut req: tonic::Request<()>) -> Result<tonic::Request<()>, tonic::Status> {
        use akort_daemon_runtime::server::{ACTOR_HEADER, CREDENTIAL_HEADER, DEVICE_HEADER};
        let metadata = req.metadata_mut();
        metadata.insert(ACTOR_HEADER, MetadataValue::from_static("owner"));
        metadata.insert(DEVICE_HEADER, MetadataValue::from_static(DEVICE));
        metadata.insert(CREDENTIAL_HEADER, self.0.clone());
        req.set_timeout(LIMIT);
        Ok(req)
    }
}

type Service = InterceptedService<Channel, Auth>;

#[derive(Clone)]
pub struct Api {
    pub env: String,
    pub missions: MissionServiceClient<Service>,
    pub projects: ProjectServiceClient<Service>,
    pub routing: RoutingServiceClient<Service>,
    pub tree: TreeServiceClient<Service>,
}

pub struct Thread {
    pub mission: String,
    pub agent: String,
    pub thread: String,
}

impl Api {
    pub async fn connect(sandbox: &Sandbox, daemon: &Akortd) -> Self {
        let socket: PathBuf = sandbox
            .state()
            .join(akort_daemon_kernel::ipc::UNIX_SOCKET_FILE);
        let token = std::fs::read_to_string(token_file(&sandbox.state())).expect("session token");
        let auth = Auth(token.trim().parse().expect("token header"));
        let channel = Endpoint::try_from("http://[::1]:50051")
            .unwrap()
            .connect_timeout(LIMIT)
            .connect_with_connector(tower::service_fn(move |_: Uri| {
                let path = socket.clone();
                async move {
                    let stream = tokio::net::UnixStream::connect(path).await?;
                    Ok::<_, std::io::Error>(TokioIo::new(stream))
                }
            }))
            .await
            .expect("connect to akortd");
        Self {
            env: daemon.environment_id.clone(),
            missions: MissionServiceClient::with_interceptor(channel.clone(), auth.clone()),
            projects: ProjectServiceClient::with_interceptor(channel.clone(), auth.clone()),
            routing: RoutingServiceClient::with_interceptor(channel.clone(), auth.clone()),
            tree: TreeServiceClient::with_interceptor(channel, auth),
        }
    }

    pub fn target(&self) -> v1::Target {
        v1::Target {
            environment_id: self.env.clone(),
            ..Default::default()
        }
    }

    pub fn meta(&self, target: v1::Target, revision: u64) -> Option<v1::CommandMeta> {
        Some(v1::CommandMeta {
            client_request_id: akort_proto::new_request_id(),
            target: Some(target),
            expected_revision: revision,
            device_id: DEVICE.into(),
        })
    }

    pub fn window(&self, thread: Option<&str>) -> Option<v1::Window> {
        Some(v1::Window {
            target: Some(v1::Target {
                thread_id: thread.map(str::to_owned),
                ..self.target()
            }),
            page: Some(v1::PageRequest {
                page_size: 200,
                page_token: String::new(),
            }),
            ..Default::default()
        })
    }

    pub async fn harnesses(&mut self) -> Vec<v1::Harness> {
        let request = v1::ListHarnessesRequest {
            window: self.window(None),
        };
        let response = self.routing.list_harnesses(request).await;
        response.expect("ListHarnesses").into_inner().rows
    }

    pub async fn harness(&mut self, key: &str) -> Option<v1::Harness> {
        let rows = self.harnesses().await;
        rows.into_iter().find(|h| h.harness_key == key)
    }

    pub async fn models(&mut self, harness: &str) -> Vec<v1::Model> {
        let request = v1::ListModelsRequest {
            window: self.window(None),
            harness_key: Some(harness.into()),
        };
        let response = self.routing.list_models(request).await;
        response.expect("ListModels").into_inner().rows
    }

    pub async fn model_keys(&mut self, harness: &str) -> Vec<String> {
        let mut keys: Vec<String> = self
            .models(harness)
            .await
            .into_iter()
            .map(|m| m.model_key)
            .collect();
        keys.sort();
        keys
    }

    pub async fn pin(&mut self, agent: &str) -> Option<v1::Pin> {
        let request = v1::ListPinsRequest {
            window: self.window(None),
            account_key: None,
            agent_id: Some(agent.into()),
        };
        let response = self.routing.list_pins(request).await;
        let rows = response.expect("ListPins").into_inner().rows;
        rows.into_iter().find(|p| p.agent_id == agent)
    }

    /// Waits until the harness is Connected on one account and lists `model`.
    pub async fn connected(&mut self, harness: &str, model: &str) {
        let what = format!("{harness} to be Connected and list {model}");
        until(&what, async || {
            let row = self.harness(harness).await?;
            let connected = row.connection == Some(v1::HarnessConnection::Connected as i32);
            let listed = self.model_keys(harness).await.iter().any(|k| k == model);
            (connected && row.account_count == 1 && listed).then_some(())
        })
        .await;
    }

    pub async fn add_account(&mut self, source: v1::AccountSource, import: Option<&Path>) {
        let request = v1::AddAccountSourceRequest {
            meta: self.meta(self.target(), 0),
            source: Some(source),
            import_source_path: import.map(|p| p.to_str().expect("utf8 path").to_owned()),
            ..Default::default()
        };
        let receipt = self.routing.add_account_source(request).await;
        accepted(&receipt.expect("AddAccountSource").into_inner());
    }

    pub async fn add_endpoint(&mut self, url: &str) {
        let source = v1::AccountSource {
            r#ref: Some(reference("account_sources", "mock-local")),
            kind: Some(v1::AccountSourceKind::Custom as i32),
            harness_key: "local_v1".into(),
            enabled: true,
            base_url: Some(url.into()),
            upstream_identity: "mock-local".into(),
            refresh_owner: Some(v1::AccountRefreshOwner::None as i32),
            generation: 1,
            ..Default::default()
        };
        self.add_account(source, None).await;
    }

    pub async fn preview_stage_commit(&mut self, kind: &str, path: &Path) {
        let source = reference(kind, path.to_str().expect("utf8 path"));
        let preview = v1::PreviewImportRequest {
            meta: self.meta(self.target(), 0),
            source_ref: Some(source),
        };
        let preview = self.missions.preview_import(preview).await;
        let preview = preview.expect("PreviewImport").into_inner();
        accepted(&preview);
        let manifest = preview.result;
        let stage = v1::StageImportRequest {
            meta: self.meta(self.target(), 1),
            manifest_ref: manifest.clone(),
            duplicate_policy: None,
            selected_item_ids: Vec::new(),
        };
        let stage = self.missions.stage_import(stage).await;
        accepted(&stage.expect("StageImport").into_inner());
        let commit = v1::CommitImportRequest {
            meta: self.meta(self.target(), 2),
            manifest_ref: manifest,
        };
        let commit = self.missions.commit_import(commit).await;
        accepted(&commit.expect("CommitImport").into_inner());
    }

    /// A project on a temp folder, made the way the app adds a folder.
    pub async fn folder_project(&mut self, sandbox: &Sandbox) -> String {
        let folder = sandbox.home().join("work");
        std::fs::create_dir_all(&folder).expect("work folder");
        std::fs::write(folder.join("README.md"), "work\n").expect("readme");
        self.preview_stage_commit("dir", &folder).await;
        let request = v1::ListProjectRecordsRequest {
            window: self.window(None),
            archive_filter: None,
        };
        let rows = self.projects.list_projects(request).await;
        let rows = rows.expect("ListProjects").into_inner().rows;
        rows.first()
            .expect("a project")
            .r#ref
            .clone()
            .expect("ref")
            .id
    }

    pub async fn missions_list(&mut self) -> Vec<v1::Mission> {
        let request = v1::ListMissionsRequest {
            window: self.window(None),
        };
        let response = self.missions.list_missions(request).await;
        response.expect("ListMissions").into_inner().rows
    }

    pub async fn thread_of(&mut self, mission: &str) -> Thread {
        let rows = self.missions_list().await;
        let found = rows
            .iter()
            .find(|m| m.r#ref.as_ref().is_some_and(|r| r.id == mission));
        let root = found.expect("the mission").root_id.clone();
        let request = v1::ListSubtreeRequest {
            window: self.window(None),
            root_id: root.clone(),
            min_depth: 0,
            max_depth: 0,
        };
        let response = self.tree.list_subtree(request).await;
        let agents = response.expect("ListSubtree").into_inner().rows;
        let agent = agents
            .iter()
            .find(|a| a.r#ref.as_ref().is_some_and(|r| r.id == root));
        Thread {
            mission: mission.into(),
            thread: agent.expect("root agent").thread_id.clone(),
            agent: root,
        }
    }

    pub async fn create(&mut self, project: &str, title: &str, goal: &str) -> v1::Receipt {
        let target = v1::Target {
            project_id: Some(project.into()),
            ..self.target()
        };
        let request = v1::CreateMissionRequest {
            meta: self.meta(target, 0),
            goal: goal.into(),
            title: Some(title.into()),
            runtime_mode: Some(v1::RuntimeMode::ApprovalRequired as i32),
            interaction_mode: Some(v1::InteractionMode::Default as i32),
            worktree_policy: Some(v1::WorktreePolicy::IsolatedPerLane as i32),
            ..Default::default()
        };
        let receipt = self.missions.create_mission(request).await;
        receipt.expect("CreateMission").into_inner()
    }

    pub async fn empty_thread(&mut self, project: &str, title: &str) -> Thread {
        let receipt = self.create(project, title, "").await;
        accepted(&receipt);
        let mission = receipt.result.expect("mission ref").id;
        self.thread_of(&mission).await
    }

    /// Stages the body and sends it, as the composer does.
    pub async fn send(&mut self, thread: &Thread, text: &str) -> v1::Receipt {
        let target = v1::Target {
            mission_id: Some(thread.mission.clone()),
            thread_id: Some(thread.thread.clone()),
            entity_id: Some(thread.agent.clone()),
            ..self.target()
        };
        let stage = v1::StageBatchRequest {
            meta: self.meta(target.clone(), 0),
            batch_id: format!("batch-{}", uuid::Uuid::now_v7()),
            purpose: Some(v1::StagePurpose::MessageBody as i32),
            ordinal: 0,
            digest: akort_daemon_kernel::staging::digest(text.as_bytes()),
            chunk: text.as_bytes().to_vec(),
            final_chunk: true,
        };
        let stage = self.missions.stage_batch(stage).await;
        let stage = stage.expect("StageBatch").into_inner();
        accepted(&stage);
        let request = v1::SendRequest {
            meta: self.meta(target, 0),
            message_ref: stage.result,
            ..Default::default()
        };
        self.missions
            .send(request)
            .await
            .expect("Send")
            .into_inner()
    }

    /// Transcript texts of one thread, oldest first.
    pub async fn transcript(&mut self, thread: &str) -> Vec<String> {
        let request = v1::ListTranscriptRequest {
            window: self.window(Some(thread)),
            bounds: None,
        };
        let response = self.missions.list_transcript(request).await;
        let rows = response.expect("ListTranscript").into_inner().rows;
        rows.into_iter()
            .filter_map(|row| match row.body {
                Some(v1::transcript_item::Body::Text(text)) => Some(text.text),
                Some(v1::transcript_item::Body::Marker(marker)) => Some(marker.label),
                _ => None,
            })
            .collect()
    }

    pub async fn wait_for_text(&mut self, thread: &str, text: &str) {
        let what = format!("{text:?} in the transcript");
        until(&what, async || {
            let rows = self.transcript(thread).await;
            rows.iter().any(|row| row.contains(text)).then_some(())
        })
        .await;
    }

    pub async fn agent(&mut self, thread: &Thread) -> v1::Agent {
        let request = v1::ListSubtreeRequest {
            window: self.window(None),
            root_id: thread.agent.clone(),
            min_depth: 0,
            max_depth: 0,
        };
        let response = self.tree.list_subtree(request).await;
        let agents = response.expect("ListSubtree").into_inner().rows;
        agents.into_iter().next().expect("the agent")
    }

    /// Waits until the agent's turn is over, so the next Send is a new turn.
    pub async fn settled(&mut self, thread: &Thread) {
        until("the turn to settle", async || {
            let agent = self.agent(thread).await;
            (agent.state != Some(v1::AgentState::Running as i32)).then_some(())
        })
        .await;
    }

    pub async fn discover(&mut self, harness: &str) -> v1::Receipt {
        let target = v1::Target {
            entity_id: Some(harness.into()),
            ..self.target()
        };
        let request = v1::DiscoverModelsRequest {
            meta: self.meta(target, 0),
        };
        let receipt = self.routing.discover_models(request).await;
        let receipt = receipt.expect("DiscoverModels").into_inner();
        accepted(&receipt);
        let query = v1::ReceiptQuery {
            environment_id: self.env.clone(),
            device_id: DEVICE.into(),
            client_request_id: receipt.client_request_id,
        };
        until("the discovery receipt to close", async || {
            let lookup = self.missions.get_receipt(query.clone()).await;
            match lookup.expect("GetReceipt").into_inner().lookup? {
                v1::receipt_lookup::Lookup::Receipt(receipt) => {
                    let open = receipt.phase == Some(v1::ReceiptPhase::Accepted as i32);
                    (!open).then_some(receipt)
                }
                v1::receipt_lookup::Lookup::Absent(_) => None,
            }
        })
        .await
    }
}

fn token_file(state: &Path) -> PathBuf {
    state.join(akort_daemon_kernel::ipc::SESSION_TOKEN_FILE)
}

pub fn reference(kind: &str, id: &str) -> v1::Ref {
    v1::Ref {
        kind: kind.into(),
        id: id.into(),
        ..Default::default()
    }
}

pub fn accepted(receipt: &v1::Receipt) {
    let ok = [
        v1::ReceiptPhase::Accepted as i32,
        v1::ReceiptPhase::Completed as i32,
    ];
    assert!(
        receipt.phase.is_some_and(|p| ok.contains(&p)),
        "{receipt:?}"
    );
}

/// Asserts a `GateBlocked` rejection and returns its text for the owner.
pub fn blocked_reason(receipt: &v1::Receipt) -> String {
    assert_eq!(
        receipt.phase,
        Some(v1::ReceiptPhase::Rejected as i32),
        "{receipt:?}"
    );
    let issue = receipt.issue.as_ref().expect("an issue");
    assert_eq!(
        issue.code,
        Some(v1::IssueCode::GateBlocked as i32),
        "{receipt:?}"
    );
    let provider = issue.provider.as_ref().expect("a reason");
    provider.reason_code.clone()
}
