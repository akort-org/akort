use akort_rpc::v1::activity_service_client::ActivityServiceClient;

use super::*;

pub(super) const NOT_SERVED: &str = "is not served yet";
pub(super) const CALL_DEADLINE: Duration = Duration::from_secs(20);
pub(super) const SR_ROOT: &str = "agent-sr-root";
pub(super) const AI_ROOT: &str = "agent-ai-root";

/// Caller credentials sent on every call, exactly as `akort-client`'s `GrpcAuth` attaches them.
#[derive(Clone)]
pub(super) struct Caller {
    actor: Option<String>,
    device: String,
    credential: String,
}

impl tonic::service::Interceptor for Caller {
    fn call(
        &mut self,
        mut request: tonic::Request<()>,
    ) -> Result<tonic::Request<()>, tonic::Status> {
        let metadata = request.metadata_mut();
        if let Some(actor) = &self.actor {
            metadata.insert(
                akort_daemon_runtime::server::ACTOR_HEADER,
                actor.parse().expect("actor header"),
            );
        }
        metadata.insert(
            akort_daemon_runtime::server::DEVICE_HEADER,
            self.device.parse().expect("device header"),
        );
        metadata.insert(
            akort_daemon_runtime::server::CREDENTIAL_HEADER,
            self.credential.parse().expect("credential header"),
        );
        Ok(request)
    }
}

impl Caller {
    fn owner(daemon: &AkortDaemon) -> Self {
        Self {
            actor: Some("owner".into()),
            device: "desktop-local".into(),
            credential: daemon.owner_session_token().to_string(),
        }
    }

    pub(super) fn phone() -> Self {
        Self {
            actor: None,
            device: ids::DEVICE_PHONE.into(),
            credential: ids::DEVICE_PHONE_CREDENTIAL.into(),
        }
    }

    pub(super) fn grpc_auth(&self) -> GrpcAuth {
        GrpcAuth::new(
            self.actor.clone().unwrap_or_default(),
            self.device.clone(),
            self.credential.clone(),
        )
    }
}

/// A local agent bearer minted through the production token authority.
pub(super) struct Agent {
    pub(super) caller: Caller,
}

impl Agent {
    pub(super) async fn mint(daemon: &AkortDaemon, agent_id: &str, role: &str) -> Self {
        let mission = daemon
            .read(|s| {
                s.internal
                    .agents
                    .get(agent_id)
                    .map(|m| m.mission_id.clone())
            })
            .expect("seeded agent");
        let pin = match daemon.read(|s| s.get::<v1::Pin>(agent_id).map(|p| p.generation)) {
            Some(generation) => generation,
            None => {
                let pinned = agent_id.to_owned();
                daemon
                    .host(move |tx| {
                        tx.put(v1::Pin {
                            agent_id: pinned,
                            generation: 1,
                            ..Default::default()
                        });
                        Ok(())
                    })
                    .await
                    .expect("host")
                    .expect("pin");
                1
            }
        };
        let owner_epoch = daemon.read(|s| {
            s.internal
                .missions
                .get(&mission)
                .map_or(1, |m| m.owner_epoch)
        });
        let minted = McpTokenAuthority::new()
            .expect("authority")
            .mint_agent_token(
                daemon,
                MintTokenSpec {
                    agent_id: agent_id.into(),
                    role_key: role.into(),
                    mission_id: mission,
                    owner_epoch,
                    pin_generation: pin,
                },
            )
            .await
            .expect("mint agent token");
        Self {
            caller: Caller {
                actor: Some(agent_id.into()),
                device: akort_daemon_kernel::identity::agent_device_id(agent_id),
                credential: minted.bearer.to_string(),
            },
        }
    }

    pub(super) fn meta(&self, target: v1::Target) -> Option<v1::CommandMeta> {
        let mut meta = meta(target, 0);
        if let Some(meta) = meta.as_mut() {
            meta.device_id = self.caller.device.clone();
        }
        meta
    }
}

/// A live loopback tonic server over one daemon.
pub(super) struct Live {
    pub(super) daemon: Arc<AkortDaemon>,
    pub(super) channel: Channel,
    pub(super) endpoint: String,
    stop: tokio::sync::oneshot::Sender<()>,
    server: tokio::task::JoinHandle<Result<(), akort_daemon_kernel::error::DaemonError>>,
}

impl Live {
    pub(super) async fn start(daemon: Arc<AkortDaemon>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let endpoint = format!("http://{}", listener.local_addr().expect("addr"));
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(akort_daemon_runtime::server::serve_with_shutdown(
            listener,
            daemon.clone(),
            async {
                let _ = stopped.await;
            },
        ));
        let channel = tonic::transport::Endpoint::from_shared(endpoint.clone())
            .expect("endpoint")
            .connect()
            .await
            .expect("connect");
        Self {
            daemon,
            channel,
            endpoint,
            stop,
            server,
        }
    }

    pub(super) fn owner(&self) -> Caller {
        Caller::owner(&self.daemon)
    }

    pub(super) fn missions(
        &self,
        caller: &Caller,
    ) -> MissionServiceClient<InterceptedService<Channel, Caller>> {
        MissionServiceClient::with_interceptor(self.channel.clone(), caller.clone())
    }

    pub(super) fn projects(
        &self,
        caller: &Caller,
    ) -> ProjectServiceClient<InterceptedService<Channel, Caller>> {
        ProjectServiceClient::with_interceptor(self.channel.clone(), caller.clone())
    }

    pub(super) fn plan(
        &self,
        caller: &Caller,
    ) -> PlanServiceClient<InterceptedService<Channel, Caller>> {
        PlanServiceClient::with_interceptor(self.channel.clone(), caller.clone())
    }

    pub(super) fn routing(
        &self,
        caller: &Caller,
    ) -> RoutingServiceClient<InterceptedService<Channel, Caller>> {
        RoutingServiceClient::with_interceptor(self.channel.clone(), caller.clone())
    }

    pub(super) fn browser(
        &self,
        caller: &Caller,
    ) -> BrowserServiceClient<InterceptedService<Channel, Caller>> {
        BrowserServiceClient::with_interceptor(self.channel.clone(), caller.clone())
    }

    pub(super) fn activity(
        &self,
        caller: &Caller,
    ) -> ActivityServiceClient<InterceptedService<Channel, Caller>> {
        ActivityServiceClient::with_interceptor(self.channel.clone(), caller.clone())
    }

    pub(super) fn update(
        &self,
        caller: &Caller,
    ) -> UpdateServiceClient<InterceptedService<Channel, Caller>> {
        UpdateServiceClient::with_interceptor(self.channel.clone(), caller.clone())
    }

    pub(super) async fn shutdown(self) {
        let _ = self.stop.send(());
        self.server.await.expect("join").expect("serve");
        shutdown(self.daemon);
    }
}

pub(super) fn pascal_case(snake: &str) -> String {
    snake
        .split('_')
        .map(|word| {
            let mut chars = word.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_ascii_uppercase().to_string() + chars.as_str()
            })
        })
        .collect()
}

/// Every `rpc` of the public `akort.v1` services, keyed `Service/Rpc`; `PeerMeshService` is host-to-host only.
pub(super) fn public_proto_rpcs() -> BTreeSet<String> {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../proto/akort/v1");
    let mut rpcs = BTreeSet::new();
    for entry in std::fs::read_dir(&dir).expect("proto dir") {
        let path = entry.expect("proto entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("proto") {
            continue;
        }
        let source = std::fs::read_to_string(&path).expect("read proto");
        let mut service = None::<String>;
        for line in source.lines().map(str::trim) {
            if let Some(rest) = line.strip_prefix("service ") {
                service = rest.split_whitespace().next().map(str::to_owned);
            } else if line == "}" {
                service = None;
            } else if let Some(rest) = line.strip_prefix("rpc ") {
                let service = service.as_deref().expect("rpc outside a service");
                let name = rest.split('(').next().expect("rpc name").trim();
                if service != "PeerMeshService" {
                    assert!(
                        rpcs.insert(format!("{service}/{name}")),
                        "duplicate {service}/{name}"
                    );
                }
            }
        }
    }
    rpcs
}
