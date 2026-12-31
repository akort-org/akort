use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use akort_proto::v1;
use bytes::Bytes;
use http::Method;
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::daemon::{Actor, AkortDaemon};
use crate::mcp::McpError;
use crate::mcp::pool::MCP_SESSION_HEADER;
use crate::mcp::pool::config::ExternalPoolConfig;
use crate::mcp::pool::registry::ExternalMcpPool;
use crate::mcp::pool::transport::{
    ExternalHttpClient, ExternalHttpFuture, ExternalHttpRequest, ExternalHttpResponse,
};
use crate::mcp::tools::ToolCallResult;
use crate::mcp_config::{
    DEFAULT_EXTERNAL_TOOL_CAP, ExternalMcpServerSpec, ExternalMcpTransport,
    MCP_SERVER_CONFIG_META_PREFIX,
};

#[derive(Default)]
pub(super) struct ToolHttp {
    initializes: AtomicUsize,
    gate_list: AtomicBool,
    pub(super) calls: AtomicUsize,
    gated: AtomicBool,
    pub(super) large: AtomicBool,
    pub(super) stall_delete: AtomicBool,
    pub(super) entered: Notify,
    pub(super) release: Notify,
}

impl ExternalHttpClient for ToolHttp {
    fn send<'a>(&'a self, request: ExternalHttpRequest) -> ExternalHttpFuture<'a> {
        Box::pin(async move {
            let mut headers = BTreeMap::new();
            let mut body = Bytes::new();
            if let Some(sent) = request.body.as_deref() {
                let sent: Value = serde_json::from_slice(sent)?;
                let result = match sent["method"].as_str() {
                    Some("initialize") => {
                        self.initializes.fetch_add(1, Ordering::AcqRel);
                        headers.insert(MCP_SESSION_HEADER.to_owned(), "session-1".to_owned());
                        Some(json!({}))
                    }
                    Some("tools/list") => {
                        if self.gate_list.swap(false, Ordering::AcqRel) {
                            self.entered.notify_one();
                            self.release.notified().await;
                        }
                        Some(json!({ "tools": [
                            { "name": "lookup", "description": "d", "inputSchema": { "type": "object" } }
                        ] }))
                    }
                    Some("tools/call") => {
                        self.calls.fetch_add(1, Ordering::AcqRel);
                        if self.gated.load(Ordering::Acquire) {
                            self.entered.notify_one();
                            self.release.notified().await;
                        }
                        let text = if self.large.load(Ordering::Acquire) {
                            "x".repeat(crate::mcp::tools::SPILL_THRESHOLD_BYTES * 2)
                        } else {
                            "ok".to_owned()
                        };
                        Some(
                            json!({ "content": [{ "type": "text", "text": text }], "isError": false }),
                        )
                    }
                    _ => None,
                };
                if let Some(result) = result {
                    body = Bytes::from(serde_json::to_vec(
                        &json!({ "jsonrpc": "2.0", "id": sent["id"], "result": result }),
                    )?);
                }
            } else if request.method == Method::DELETE
                && self.stall_delete.swap(false, Ordering::AcqRel)
            {
                self.entered.notify_one();
                self.release.notified().await;
            }
            Ok(ExternalHttpResponse {
                status: http::StatusCode::OK,
                headers,
                body,
            })
        })
    }
}

pub(super) async fn effect_ledger_rows(daemon: &AkortDaemon) -> i64 {
    daemon
        .query_ledger(|sql| {
            Ok(sql.query_row("SELECT COUNT(*) FROM effect_ledger", [], |row| row.get(0))?)
        })
        .await
        .expect("count effect_ledger")
}

pub(super) async fn ledger_outcomes(daemon: &AkortDaemon) -> Vec<(String, Option<String>)> {
    daemon
        .query_ledger(|sql| {
            let mut stmt =
                sql.prepare("SELECT state, outcome FROM effect_ledger ORDER BY effect_key")?;
            let rows = stmt
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
        .expect("read effect_ledger")
}

pub(super) async fn tool_result_rows(daemon: &AkortDaemon) -> i64 {
    daemon
        .query_ledger(|sql| {
            Ok(sql.query_row("SELECT COUNT(*) FROM tool_results", [], |row| row.get(0))?)
        })
        .await
        .expect("count tool_results")
}

pub(super) fn settled(outcome: &str) -> Vec<(String, Option<String>)> {
    vec![("settled".to_owned(), Some(outcome.to_owned()))]
}

pub(super) const TOOL: &str = "ext__docs__lookup";
pub(super) const RIG_SERVER_GENERATION: u64 = 1;
pub(super) const WAIT: Duration = Duration::from_secs(10);

pub(super) struct ClaimRig {
    _dir: akort_daemon_mission::harness::session_store::test_support::TempDir,
    pub(super) daemon: Arc<AkortDaemon>,
    pub(super) actor: Actor,
    pub(super) token_id: String,
    session: akort_daemon_kernel::session::SessionKey,
    pub(super) pool: Arc<ExternalMcpPool>,
    pub(super) fake: Arc<ToolHttp>,
}

impl ClaimRig {
    pub(super) async fn open(label: &str) -> Self {
        use crate::daemon::test_support::{TempDir, clock, key};
        use crate::fixture::ids;

        let dir = TempDir::new(label);
        let daemon = crate::daemon::AkortDaemon::open(
            crate::daemon::DaemonConfig::new(&dir.0)
                .with_clock(clock())
                .with_atlas_seed(),
        )
        .expect("open seeded daemon");
        let agent_id = ids::AGENT_CLIENT;
        daemon
            .host(move |tx| {
                if tx.get::<v1::Pin>(agent_id).is_none() {
                    tx.put(v1::Pin {
                        r#ref: Some(tx.make_ref("pins", agent_id, 1)),
                        agent_id: agent_id.to_owned(),
                        generation: 1,
                        ..Default::default()
                    });
                }
                Ok(())
            })
            .await
            .expect("host")
            .expect("install live pin");
        let (owner_epoch, pin_generation) = daemon.read(|s| {
            (
                s.internal
                    .missions
                    .get(ids::MISSION_LIVE)
                    .expect("mission")
                    .owner_epoch,
                s.get::<v1::Pin>(agent_id).map_or(0, |pin| pin.generation),
            )
        });
        let minted = crate::mcp::McpTokenAuthority::new()
            .expect("authority")
            .mint_agent_token(
                &daemon,
                crate::mcp::MintTokenSpec {
                    agent_id: agent_id.into(),
                    role_key: "lead".into(),
                    mission_id: ids::MISSION_LIVE.into(),
                    owner_epoch,
                    pin_generation,
                },
            )
            .await
            .expect("mint token");
        let actor = Actor::agent(
            minted.token_id.clone(),
            agent_id,
            "lead",
            ids::MISSION_LIVE,
            owner_epoch,
            pin_generation,
        );
        let fake = Arc::new(ToolHttp::default());
        let pool = Arc::new(ExternalMcpPool::with_config(
            ExternalPoolConfig::new().with_http_client(fake.clone()),
        ));
        let rig = Self {
            _dir: dir,
            daemon,
            actor,
            token_id: minted.token_id,
            session: key(agent_id, "claude", "acct"),
            pool,
            fake,
        };
        rig.commit_server(true, RIG_SERVER_GENERATION).await;
        rig.pool.register_server(rig.spec()).expect("register");
        rig.pool
            .bind_agent_scope(agent_id, "cred", "ws")
            .expect("bind");
        rig
    }

    pub(super) fn spec(&self) -> ExternalMcpServerSpec {
        Self::spec_named("docs")
    }

    fn spec_named(key: &str) -> ExternalMcpServerSpec {
        ExternalMcpServerSpec::new(
            key,
            ExternalMcpTransport::StreamableHttp {
                url: format!("http://127.0.0.1:1/{key}"),
                headers: BTreeMap::new(),
            },
            "cred",
            "ws",
        )
        .with_allowed_roles(["lead"])
        .with_generation(RIG_SERVER_GENERATION)
    }

    /// Commits the `docs` server row and its config as `SetMcpServer` would.
    pub(super) async fn commit_server(&self, enabled: bool, revision: u64) {
        self.commit_named("docs", enabled, revision).await;
    }

    async fn commit_named(&self, key: &'static str, enabled: bool, revision: u64) {
        self.daemon
            .host(move |tx| {
                let state = if enabled {
                    v1::McpServerState::Enabled
                } else {
                    v1::McpServerState::Disabled
                };
                tx.put(v1::McpServer {
                    r#ref: Some(tx.make_ref("mcp_servers", key, revision)),
                    server_key: key.into(),
                    label: key.into(),
                    transport_key: "streamable_http".into(),
                    state: Some(state as i32),
                    ..Default::default()
                });
                let config = format!(
                    r#"{{"transport":{{"kind":"streamable_http","url":"http://127.0.0.1:1/{key}"}},"allowed_roles":["lead"]}}"#
                );
                crate::storage::set_meta(
                    tx.sql,
                    &format!("{MCP_SERVER_CONFIG_META_PREFIX}{key}"),
                    &config,
                )
                .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))
            })
            .await
            .expect("host")
            .expect("commit server");
    }

    /// Commits an `UpdateRole` override narrowing `lead` to `servers`, leaving the server generation alone.
    pub(super) async fn commit_lead_grant(&self, servers: &[&str]) {
        self.commit_lead_override(servers, None).await;
    }

    async fn commit_lead_override(&self, servers: &[&str], max_external_tools: Option<usize>) {
        let grant = akort_daemon_mission::harness::RoleConfigOverride {
            allowed_external_mcp_servers: Some(servers.iter().map(|s| (*s).to_owned()).collect()),
            max_external_tools,
            ..Default::default()
        };
        let raw = serde_json::to_string(&grant).expect("json");
        self.daemon
            .host(move |tx| {
                let key = format!(
                    "{}lead",
                    akort_daemon_mission::harness::ROLE_CONFIG_META_PREFIX
                );
                crate::storage::set_meta(tx.sql, &key, &raw)
                    .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))
            })
            .await
            .expect("host")
            .expect("commit grant");
    }

    /// Adds a second committed, registered server `alpha`, which sorts before `docs`.
    async fn add_alpha(&self) {
        self.commit_named("alpha", true, RIG_SERVER_GENERATION)
            .await;
        self.pool
            .register_server(Self::spec_named("alpha"))
            .expect("register alpha");
    }

    pub(super) async fn seed(
        &self,
        state: akort_daemon_mission::harness::session_store::HandleState,
    ) {
        use crate::daemon::test_support::{handle, seed};
        seed(&self.daemon, handle(&self.session, state)).await;
    }

    /// Starts a call whose `tools/call` RPC parks until `fake.release`; returns once it is in flight.
    pub(super) async fn call_parked_mid_rpc(
        &self,
    ) -> tokio::task::JoinHandle<Result<ToolCallResult, McpError>> {
        self.seed(akort_daemon_mission::harness::session_store::HandleState::Warm)
            .await;
        self.fake.gated.store(true, Ordering::Release);
        let (pool, daemon, actor) = (self.pool.clone(), self.daemon.clone(), self.actor.clone());
        let call =
            tokio::spawn(async move { pool.call_tool(&daemon, &actor, TOOL, json!({})).await });
        tokio::time::timeout(WAIT, self.fake.entered.notified())
            .await
            .expect("tools/call RPC in flight");
        call
    }

    pub(super) async fn finish(
        &self,
        call: tokio::task::JoinHandle<Result<ToolCallResult, McpError>>,
    ) -> Result<ToolCallResult, McpError> {
        self.fake.release.notify_one();
        tokio::time::timeout(WAIT, call)
            .await
            .expect("call finishes")
            .expect("call task")
    }
}

async fn assert_fenced(rig: &ClaimRig, expected: &str) {
    let (pool, daemon, actor) = (&rig.pool, &rig.daemon, &rig.actor);
    assert!(
        pool.list_tools_for_actor(daemon, actor).await.is_empty(),
        "{expected}"
    );
    let named = pool
        .list_tools_for_server(daemon, actor, "docs")
        .await
        .expect_err(expected);
    assert_eq!(named.code(), expected);
    let call = pool
        .call_tool(daemon, actor, TOOL, json!({}))
        .await
        .expect_err(expected);
    assert_eq!(call.code(), expected);
}

#[tokio::test]
async fn agent_discovery_is_fenced_by_committed_server_state_before_any_initialize() {
    let rig = ClaimRig::open("mcp-discovery-fence").await;
    rig.commit_server(false, RIG_SERVER_GENERATION).await;
    assert_fenced(&rig, "GATE_BLOCKED").await;
    rig.commit_server(true, RIG_SERVER_GENERATION + 1).await;
    assert_fenced(&rig, "REVISION_CONFLICT").await;
    rig.commit_server(true, RIG_SERVER_GENERATION).await;
    rig.commit_lead_grant(&["other"]).await;
    assert_fenced(&rig, "PERMISSION_DENIED").await;
    assert_eq!(
        rig.fake.initializes.load(Ordering::Acquire),
        0,
        "no fenced server was initialized"
    );
    assert!(rig.pool.active_pool_keys().is_empty());

    rig.commit_lead_grant(&["docs"]).await;
    let tools = rig.pool.list_tools_for_actor(&rig.daemon, &rig.actor).await;
    assert_eq!(
        tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
        [TOOL]
    );
    assert_eq!(rig.fake.initializes.load(Ordering::Acquire), 1);
    rig.daemon.shutdown();
}

async fn list_while_stalled(rig: &ClaimRig, during_stall: &[&str]) -> Vec<String> {
    rig.fake.gate_list.store(true, Ordering::Release);
    let (pool, daemon, actor) = (rig.pool.clone(), rig.daemon.clone(), rig.actor.clone());
    let listing = tokio::spawn(async move { pool.list_tools_for_actor(&daemon, &actor).await });
    tokio::time::timeout(WAIT, rig.fake.entered.notified())
        .await
        .expect("a tools/list RPC stalls");
    rig.commit_lead_grant(during_stall).await;
    rig.fake.release.notify_one();
    let tools = tokio::time::timeout(WAIT, listing)
        .await
        .expect("listing finishes")
        .expect("listing task");
    tools.into_iter().map(|tool| tool.name).collect()
}

#[tokio::test]
async fn discovery_rechecks_each_server_before_initialize_and_before_returning_its_schema() {
    let rig = ClaimRig::open("mcp-discovery-race").await;
    rig.add_alpha().await;
    rig.commit_lead_grant(&["alpha", "docs"]).await;

    let listed = list_while_stalled(&rig, &["alpha"]).await;
    assert_eq!(listed, ["ext__alpha__lookup"]);
    assert_eq!(
        rig.fake.initializes.load(Ordering::Acquire),
        1,
        "docs, withdrawn while alpha stalled, never initializes"
    );

    rig.commit_lead_grant(&["alpha", "docs"]).await;
    let listed = list_while_stalled(&rig, &["alpha"]).await;
    assert_eq!(
        listed,
        ["ext__alpha__lookup"],
        "docs, withdrawn during its own listing, returns no schema"
    );
    assert_eq!(rig.fake.initializes.load(Ordering::Acquire), 2);
    rig.daemon.shutdown();
}

#[tokio::test]
async fn discovery_enforces_the_role_external_tool_budget_by_server_then_tool() {
    let rig = ClaimRig::open("mcp-discovery-budget").await;
    rig.add_alpha().await;
    let names = |rig: &ClaimRig| {
        let (pool, daemon, actor) = (rig.pool.clone(), rig.daemon.clone(), rig.actor.clone());
        async move {
            pool.list_tools_for_actor(&daemon, &actor)
                .await
                .into_iter()
                .map(|tool| tool.name)
                .collect::<Vec<_>>()
        }
    };
    rig.commit_lead_override(&["alpha", "docs"], None).await;
    assert_eq!(
        names(&rig).await,
        ["ext__alpha__lookup", "ext__docs__lookup"],
        "the default cap of {DEFAULT_EXTERNAL_TOOL_CAP} admits both"
    );
    rig.commit_lead_override(&["alpha", "docs"], Some(1)).await;
    assert_eq!(names(&rig).await, ["ext__alpha__lookup"]);
    rig.commit_lead_override(&["alpha", "docs"], Some(0)).await;
    assert!(names(&rig).await.is_empty());
    rig.daemon.shutdown();
}

#[tokio::test]
async fn external_tool_claim_is_admission_gated_inside_the_claim_transaction() {
    use akort_daemon_mission::harness::session_store::HandleState;

    let rig = ClaimRig::open("mcp-claim-admission").await;
    rig.seed(HandleState::Hibernating).await;
    let held = rig
        .pool
        .call_tool(&rig.daemon, &rig.actor, TOOL, json!({}))
        .await
        .expect_err("a hibernating agent cannot take a new MCP claim");
    assert_eq!(
        held.code(),
        "UNAVAILABLE",
        "same retryable refusal as built-ins"
    );
    assert!(held.retryable(), "{held}");
    assert_eq!(effect_ledger_rows(&rig.daemon).await, 0);
    assert_eq!(rig.fake.calls.load(Ordering::Acquire), 0);

    rig.seed(HandleState::Warm).await;
    rig.pool
        .call_tool(&rig.daemon, &rig.actor, TOOL, json!({}))
        .await
        .expect("a warm agent is admitted");
    assert_eq!(ledger_outcomes(&rig.daemon).await, settled("ok:inline"));
    assert_eq!(tool_result_rows(&rig.daemon).await, 1);
    assert_eq!(rig.fake.calls.load(Ordering::Acquire), 1);
    rig.daemon.shutdown();
}
