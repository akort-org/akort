//! Atlas seed (`akortd --seed-atlas`): the Shadow `shadow::atlas` scene's IDs, records and counts, written once.

use akort_daemon_mission::harness::{self, DiscoveredModel};
use akort_daemon_mission::mission::refresh_mission;
use akort_daemon_mission::remote::INFERENCE_SLOT_RESOURCE;
use akort_proto::v1;
use akort_proto::v1::{
    AccountHealth, AccountLifecycleStatus, AgentState, CheckStatus, ErrorClass, HarnessConnection,
    PlanNodeKind, RouteEventKind, RouteExecutionMode,
};
use chrono::{DateTime, Duration, TimeZone, Utc};
use prost::Message;
use rusqlite::params;

use crate::clock::ts;
use crate::routing::accounts::{self, SourceBinding, register_source};
use crate::scheduler::DEFAULT_ACCOUNT_CAPACITY;
use crate::state::{
    AccountMeta, Attestation, MissionMeta, NodeMeta, QueuedSendMeta, ResourceMeta, agents,
};
use crate::storage::Tx;

pub mod ids {
    pub const DEVICE_PHONE: &str = "device-phone";
    /// Credential of `device-phone`, `atlas-credential-<device id>` for each; seeded devices hold no grant, so they cannot stream.
    pub const DEVICE_PHONE_CREDENTIAL: &str = "atlas-credential-device-phone";
    pub const ENV_LOCAL: &str = "env-local";
    pub const ENV_STUDIO: &str = "env-studio";
    pub const ENV_LAB: &str = "env-lab";
    pub const ENV_HOME: &str = "env-home";
    pub const ENV_BUILD: &str = "env-build";
    pub const PROJECT_ATLAS: &str = "proj-atlas";
    pub const PROJECT_BEACON: &str = "proj-beacon";
    pub const MISSION_LIVE: &str = "mission-live-courier";
    pub const MISSION_SEARCH: &str = "mission-search-ranking";
    pub const MISSION_IMPORT: &str = "mission-address-import";
    pub const MISSION_USAGE: &str = "mission-usage-export";
    pub const AGENT_COORDINATOR: &str = "agent-coordinator";
    pub const AGENT_LOCATION_STREAM: &str = "agent-location-stream";
    pub const AGENT_CLIENT: &str = "agent-client";
    pub const AGENT_PR_WATCH: &str = "agent-pr-watch";
    pub const AGENT_EVENTS: &str = "agent-events";
    pub const AGENT_MAP_VIEW: &str = "agent-map-view";
    pub const AGENT_REPLAY_TESTS: &str = "agent-replay-tests";
    pub const AGENT_ROUTE_REPLAY: &str = "agent-route-replay";
    pub const AGENT_QUALITY: &str = "agent-quality";
    pub const AGENT_OFFLINE_SUITE: &str = "agent-offline-suite";
    pub const AGENT_ANDROID_TESTS: &str = "agent-android-tests";
    pub const AGENT_IOS_TESTS: &str = "agent-ios-tests";
    pub const THREAD_COORDINATOR: &str = "thread-coordinator";
    pub const THREAD_MAP_VIEW: &str = "thread-map-view";
    pub const WAVE_01: &str = "wave-01";
    pub const WAVE_02: &str = "wave-02";
    pub const WAVE_03: &str = "wave-03";
    pub const NODE_POSITION_EVENT: &str = "node-position-event";
    pub const NODE_MAP_VIEW: &str = "node-map-view";
    pub const NODE_LOCATION_STREAM: &str = "node-location-stream";
    pub const NODE_FALLBACK_MARKER: &str = "node-fallback-marker";
    pub const NODE_MOBILE_BUNDLE: &str = "node-mobile-bundle";
    pub const NODE_ROUTE_REPLAY: &str = "node-route-replay";
    pub const NODE_REFRESH_INTERVAL: &str = "node-refresh-interval";
    pub const MILESTONE_01: &str = "milestone-01";
    pub const PR_248: &str = "pr-248";
    pub const PR_193: &str = "pr-193";
    pub const PR_251: &str = "pr-251";
    pub const PR_92: &str = "pr-92";
    pub const HEAD_248: &str = "b21a4dc";
    pub const FINDING_STREAM_CONFLICT: &str = "finding-stream-conflict";
    pub const FINDING_RETRY_MARKER: &str = "finding-retry-marker";
    pub const FINDING_LABEL_PRECISION: &str = "finding-label-precision";
    pub const FOLLOW_UP_RECONNECT_TIMER: &str = "finding-fu-reconnect-timer";
    pub const FOLLOW_UP_REPLAY_TEST: &str = "finding-fu-replay-test";
    pub const REQUEST_REFRESH: &str = "req-refresh-interval";
    pub const REQUEST_SNAPSHOTS: &str = "req-map-snapshots";
    pub const HARNESS_CLAUDE: &str = "claude";
    pub const HARNESS_CODEX: &str = "codex";
    pub const HARNESS_ANTIGRAVITY: &str = "antigravity";
    pub const HARNESS_OPENCODE: &str = "opencode";
    pub const HARNESS_LOCAL_V1: &str = "local-v1";
    pub const POOL_CLAUDE: &str = "claude-pool";
    pub const POOL_CODEX_ATLAS: &str = "codex-atlas";
    pub const POOL_ANTIGRAVITY: &str = "antigravity-main";
    pub const POOL_STUDIO_GPU: &str = "local-studio-gpu";
    pub const ACCOUNT_CLAUDE_TEAM: &str = "claude-team";
    pub const ACCOUNT_CLAUDE_MAX: &str = "claude-max";
    pub const ACCOUNT_NORTH: &str = "codex-north";
    pub const ACCOUNT_CODEX_TEAM: &str = "codex-team";
    pub const ACCOUNT_CODEX_STUDIO: &str = "codex-studio";
    pub const ACCOUNT_ANTIGRAVITY_MAIN: &str = "antigravity-main";
    pub const ACCOUNT_STUDIO_GPU: &str = "local-v1-studio";
    pub const MODEL_CLAUDE_OPUS: &str = "claude-opus";
    pub const MODEL_GPT5: &str = "gpt-5";
    pub const MODEL_NEON: &str = "neon";
    pub const MODEL_QWEN: &str = "qwen4-35b-a3b";
    pub const ROLE_PROBE: &str = "probe";
    pub const POLICY_CODEX_POOL: &str = "policy-codex-pool";
    pub const WATCHER_PRS: &str = "watcher-prs";
}

use ids::*;

pub const ATLAS_AGENT_COUNT: usize = 126;
const WORKERS: u64 = 111;

pub fn at(hour: u32, minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 5, hour, minute, 0)
        .single()
        .unwrap_or_default()
}

/// 10:47 on the demo day; seeded measurements and contacts share this instant.
pub fn epoch_time() -> DateTime<Utc> {
    at(10, 47)
}

fn r(tx: &Tx, kind: &str, id: &str) -> Option<v1::Ref> {
    Some(tx.make_ref(kind, id, 1))
}

/// Mirrors the Shadow fixture's thread and turn naming: `agent-foo` owns `thread-foo`.
fn short(agent_id: &str) -> &str {
    agent_id.trim_start_matches("agent-")
}

struct AgentSeed<'a> {
    id: &'a str,
    parent: Option<&'a str>,
    title: &'a str,
    role: &'a str,
    state: AgentState,
    mission: &'a str,
    ordinal: u64,
    env: &'a str,
}

fn agent(tx: &mut Tx, seed: &AgentSeed<'_>) {
    let record = v1::Agent {
        r#ref: r(tx, "agents", seed.id),
        parent_id: seed.parent.map(str::to_owned),
        thread_id: format!("thread-{}", short(seed.id)),
        title: seed.title.to_owned(),
        role_key: seed.role.to_owned(),
        state: Some(seed.state as i32),
        overlay: None,
        pin_ref: None,
        stage_ref: r(tx, "stages", &format!("stage-{}-build", seed.mission)),
        child_count: 0,
        wave_id: None,
        execution_environment_id: seed.env.to_owned(),
    };
    agents::create(
        tx,
        record,
        agents::NewAgentRun {
            mission_id: seed.mission.to_owned(),
            turn_id: format!("turn-{}-01", short(seed.id)),
            settled: seed.state != AgentState::Running,
            ordinal: seed.ordinal,
            ..Default::default()
        },
    );
}

fn route(
    env: &str,
    harness_key: &str,
    model: &str,
    pool: &str,
    mode: RouteExecutionMode,
) -> v1::RouteTarget {
    v1::RouteTarget {
        environment_id: env.to_owned(),
        harness_key: harness_key.to_owned(),
        model_key: model.to_owned(),
        pool_key: pool.to_owned(),
        effort_key: None,
        execution_mode: Some(mode as i32),
    }
}

fn codex_route() -> v1::RouteTarget {
    route(
        ENV_LOCAL,
        HARNESS_CODEX,
        MODEL_GPT5,
        POOL_CODEX_ATLAS,
        RouteExecutionMode::LocalExecution,
    )
}

fn claude_route() -> v1::RouteTarget {
    route(
        ENV_LOCAL,
        HARNESS_CLAUDE,
        MODEL_CLAUDE_OPUS,
        POOL_CLAUDE,
        RouteExecutionMode::LocalExecution,
    )
}

fn pin(tx: &mut Tx, agent_id: &str, route: v1::RouteTarget, account_key: &str, generation: u64) {
    let record = v1::Pin {
        r#ref: Some(tx.make_ref("pins", agent_id, generation)),
        agent_id: agent_id.to_owned(),
        route: Some(route),
        account_key: account_key.to_owned(),
        generation,
        checkpoint_ref: None,
        inference_slot_lease_id: None,
    };
    let pin_ref = record.r#ref.clone();
    akort_daemon_authz::agent_tokens::record_issued_pin(tx, agent_id, generation)
        .expect("a seeded pin records its issued generation");
    tx.put(record);
    if let Some(mut agent) = tx.get::<v1::Agent>(agent_id).cloned() {
        agent.pin_ref = pin_ref;
        tx.put(agent);
    }
}

/// The `meta` key of a test template: its records are seeded, and the first open of a copy registers the account sources.
const ACCOUNT_SOURCES_PENDING: &str = "atlas.account_sources_pending";

/// Seeds the Atlas fixture once; a later open changes nothing and refuses a store that lost a seeded account source.
pub fn seed(tx: &mut Tx) -> Result<(), crate::error::Rejection> {
    if !tx.internal_ref().seeded_atlas {
        seed_records(tx)?;
        return register_account_sources(tx);
    }
    let pending = tx
        .sql
        .execute("DELETE FROM meta WHERE key = ?1", [ACCOUNT_SOURCES_PENDING])
        .map_err(|error| sources_refused(error.into()))?;
    match pending {
        0 => check_account_sources(tx),
        _ => register_account_sources(tx),
    }
}

/// Seeds a test template: account homes belong to one state dir, so it holds a marker in place of the sources.
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn seed_template(tx: &mut Tx) -> Result<(), crate::error::Rejection> {
    seed_records(tx)?;
    crate::storage::set_meta(tx.sql, ACCOUNT_SOURCES_PENDING, "1")
        .map_err(|error| sources_refused(error.into()))
}

/// Everything but the account sources.
fn seed_records(tx: &mut Tx) -> Result<(), crate::error::Rejection> {
    seed_environments(tx);
    seed_projects_and_agents(tx);
    seed_missions(tx);
    seed_coordinator(tx)?;
    seed_requests(tx);
    seed_plan(tx)?;
    seed_prs(tx)?;
    seed_routing(tx);
    for mission_id in [MISSION_LIVE, MISSION_SEARCH, MISSION_IMPORT, MISSION_USAGE] {
        refresh_mission(tx, mission_id);
    }
    tx.internal().seeded_atlas = true;
    Ok(())
}

/// `(provider, account, label, priority, binding)` of every seeded account.
const ACCOUNT_SOURCES: [(&str, &str, &str, u32, SourceBinding<'static>); 7] = [
    (
        "claude",
        ACCOUNT_CLAUDE_MAX,
        "Max",
        100,
        SourceBinding::OwnHome,
    ),
    (
        "claude",
        ACCOUNT_CLAUDE_TEAM,
        "Team",
        101,
        SourceBinding::OwnHome,
    ),
    ("codex", ACCOUNT_NORTH, "North", 100, SourceBinding::OwnHome),
    (
        "codex",
        ACCOUNT_CODEX_TEAM,
        "Team",
        101,
        SourceBinding::OwnHome,
    ),
    (
        "codex",
        ACCOUNT_CODEX_STUDIO,
        "Studio",
        102,
        SourceBinding::OwnHome,
    ),
    (
        "antigravity",
        ACCOUNT_ANTIGRAVITY_MAIN,
        "Main",
        100,
        SourceBinding::OwnHome,
    ),
    (
        "local_v1",
        ACCOUNT_STUDIO_GPU,
        "Studio GPU",
        100,
        SourceBinding::KeyedEndpoint("https://studio-gpu.example/v1"),
    ),
];

fn sources_refused(error: accounts::AccountError) -> crate::error::Rejection {
    tracing::error!(code = "atlas_account_sources_refused", %error, "the Atlas account sources could not be seeded or checked");
    accounts::rejection(error)
}

/// Registers the seeded sources on this daemon's state dir.
fn register_account_sources(tx: &mut Tx) -> Result<(), crate::error::Rejection> {
    for (provider, account_id, label, priority, binding) in ACCOUNT_SOURCES {
        register_source(tx, provider, account_id, label, priority, binding)
            .map_err(sources_refused)?;
    }
    Ok(())
}

/// Sources are never deleted, so a seeded store without each one under its own provider is damaged.
fn check_account_sources(tx: &Tx) -> Result<(), crate::error::Rejection> {
    let mut damaged = Vec::new();
    for (provider, account_id, ..) in ACCOUNT_SOURCES {
        let row = accounts::get(tx.sql, account_id).map_err(sources_refused)?;
        if row.is_none_or(|row| row.provider != provider) {
            damaged.push(account_id);
        }
    }
    if damaged.is_empty() {
        return Ok(());
    }
    tracing::error!(
        code = "atlas_account_sources_damaged",
        ?damaged,
        "seeded account sources are missing or under another provider; reset the state dir"
    );
    Err(crate::error::invalid())
}

/// Seals the owner's body of a queued coordinator message, as a real Send stages it.
fn seal_queued_body(
    tx: &mut Tx,
    item_id: &str,
    text: &str,
) -> Result<Option<v1::Ref>, crate::error::Rejection> {
    let request = v1::StageBatchRequest {
        meta: Some(v1::CommandMeta {
            target: Some(v1::Target {
                environment_id: tx.env.to_owned(),
                mission_id: Some(MISSION_LIVE.to_owned()),
                thread_id: Some(THREAD_COORDINATOR.to_owned()),
                entity_id: Some(AGENT_COORDINATOR.to_owned()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        batch_id: format!("body-{item_id}"),
        purpose: Some(v1::StagePurpose::MessageBody as i32),
        ordinal: 0,
        chunk: text.as_bytes().to_vec(),
        final_chunk: true,
        digest: crate::staging::digest(text.as_bytes()),
    };
    let host = std::mem::replace(&mut tx.actor, "owner");
    let sealed = crate::staging::stage_batch(tx, &request);
    tx.actor = host;
    Ok(sealed?.result)
}

fn seed_environments(tx: &mut Tx) {
    let self_routes: Vec<String> = tx.rows::<v1::ConnectionRoute>().keys().cloned().collect();
    for id in self_routes {
        tx.remove::<v1::ConnectionRoute>(&id);
    }
    let envs = [
        (ENV_LOCAL, "This Mac", Some(0u32), None, 2u64),
        (ENV_STUDIO, "Studio", Some(4), None, 1),
        (ENV_LAB, "Lab box", Some(9), None, 0),
        (ENV_HOME, "Home server", Some(31), None, 0),
        (ENV_BUILD, "Build host", None, Some(at(9, 12)), 0),
    ];
    for (id, name, latency, stale, roots) in envs {
        tx.put(v1::Environment {
            r#ref: r(tx, "environments", id),
            name: name.to_owned(),
            route_ref: r(tx, "routes", &format!("route-{id}")),
            last_contact: Some(ts(stale.unwrap_or(epoch_time()))),
            latency_ms: latency,
            active_roots: roots,
            stale_since: stale.map(ts),
        });
    }
    use v1::ConnectionRouteKind::{Lan, Local, SelfHostedRelay, Ssh, Tailscale};
    let routes = [
        (ENV_LOCAL, Local, "unix:///run/akortd.sock", true),
        (ENV_STUDIO, Ssh, "ssh://studio.local", false),
        (ENV_STUDIO, Lan, "grpc://10.0.0.12:50051", true),
        (ENV_STUDIO, Tailscale, "grpc://studio.tail:50051", false),
        (
            ENV_STUDIO,
            SelfHostedRelay,
            "relay://relay.home/studio",
            false,
        ),
        (ENV_LAB, Lan, "grpc://10.0.0.40:50051", true),
        (ENV_HOME, Tailscale, "grpc://home.tail:50051", true),
        (ENV_BUILD, Ssh, "ssh://build.lan", true),
    ];
    for (index, (env, kind, address, preferred)) in routes.into_iter().enumerate() {
        let id = format!("route-{index:02}");
        tx.put(v1::ConnectionRoute {
            r#ref: r(tx, "routes", &id),
            environment_id: env.to_owned(),
            kind: Some(kind as i32),
            address: address.to_owned(),
            preferred,
            last_ok: Some(ts(if env == ENV_BUILD {
                at(9, 12)
            } else {
                epoch_time()
            })),
            tls_spki_sha256: None,
            next_spki_sha256: None,
            public_risk_acknowledged: false,
            coordination_url: None,
        });
    }
    for (id, label, platform) in [
        ("device-desktop", "MacBook Pro", "macos"),
        ("device-phone", "iPhone", "ios"),
        ("device-pixel", "Pixel", "android"),
    ] {
        tx.put(v1::Device {
            r#ref: r(tx, "devices", id),
            label: label.to_owned(),
            principal_id: "principal-owner".to_owned(),
            platform_key: platform.to_owned(),
            paired_at: Some(ts(at(8, 0))),
            last_seen: Some(ts(epoch_time())),
            revoked: false,
        });
        let credential = crate::daemon::credential_digest(id, &format!("atlas-credential-{id}"));
        tx.internal()
            .device_credentials
            .insert(id.to_owned(), credential);
    }
    tx.internal().resources.insert(
        INFERENCE_SLOT_RESOURCE.to_owned(),
        ResourceMeta {
            capacity: 4,
            ..Default::default()
        },
    );
}

fn seed_projects_and_agents(tx: &mut Tx) {
    for (id, name, workspace) in [
        (PROJECT_ATLAS, "Atlas", "atlas-app+atlas-api"),
        (PROJECT_BEACON, "Beacon", "beacon"),
    ] {
        tx.put(v1::Project {
            r#ref: r(tx, "projects", id),
            name: name.to_owned(),
            workspace_ref: r(tx, "workspaces", workspace),
            created_at: Some(ts(at(7, 30))),
            settings: None,
        });
    }

    use AgentState::{Done, NeedsYou, Queued, Running, Waiting};
    let live = MISSION_LIVE;
    let lead = |id, title, role, state, ordinal, env| AgentSeed {
        id,
        parent: Some(AGENT_COORDINATOR),
        title,
        role,
        state,
        mission: live,
        ordinal,
        env,
    };
    let named = [
        AgentSeed {
            id: AGENT_COORDINATOR,
            parent: None,
            title: "Coordinator",
            role: "coordinator",
            state: Waiting,
            mission: live,
            ordinal: 0,
            env: ENV_LOCAL,
        },
        lead(
            AGENT_LOCATION_STREAM,
            "Location stream",
            "lead",
            NeedsYou,
            1,
            ENV_LOCAL,
        ),
        lead(AGENT_CLIENT, "Client", "lead", Waiting, 2, ENV_LOCAL),
        lead(AGENT_PR_WATCH, "PR watch", "watcher", Waiting, 3, ENV_LOCAL),
        AgentSeed {
            id: AGENT_EVENTS,
            parent: Some(AGENT_LOCATION_STREAM),
            title: "Events",
            role: "lead",
            state: Running,
            mission: live,
            ordinal: 1,
            env: ENV_LOCAL,
        },
        AgentSeed {
            id: AGENT_MAP_VIEW,
            parent: Some(AGENT_CLIENT),
            title: "Map view",
            role: "lead",
            state: Running,
            mission: live,
            ordinal: 2,
            env: ENV_LOCAL,
        },
        AgentSeed {
            id: AGENT_REPLAY_TESTS,
            parent: Some(AGENT_EVENTS),
            title: "Replay tests",
            role: "lead",
            state: Queued,
            mission: live,
            ordinal: 1,
            env: ENV_STUDIO,
        },
        AgentSeed {
            id: AGENT_ROUTE_REPLAY,
            parent: Some(AGENT_MAP_VIEW),
            title: "Route replay",
            role: "reviewer",
            state: Done,
            mission: live,
            ordinal: 2,
            env: ENV_LOCAL,
        },
        lead(AGENT_QUALITY, "Quality", "lead", Running, 8, ENV_LOCAL),
        lead("agent-geo-fence", "Geo fence", "lead", Done, 9, ENV_LOCAL),
        lead(
            "agent-tile-cache",
            "Tile cache",
            "lead",
            Done,
            10,
            ENV_STUDIO,
        ),
        lead(
            "agent-ping-schema",
            "Ping schema",
            "lead",
            Done,
            11,
            ENV_LOCAL,
        ),
        AgentSeed {
            id: AGENT_OFFLINE_SUITE,
            parent: Some(AGENT_QUALITY),
            title: "Offline suite",
            role: "worker",
            state: Running,
            mission: live,
            ordinal: 3,
            env: ENV_LOCAL,
        },
        AgentSeed {
            id: AGENT_ANDROID_TESTS,
            parent: Some(AGENT_OFFLINE_SUITE),
            title: "Android tests",
            role: "worker",
            state: Done,
            mission: live,
            ordinal: 3,
            env: ENV_STUDIO,
        },
        AgentSeed {
            id: AGENT_IOS_TESTS,
            parent: Some(AGENT_OFFLINE_SUITE),
            title: "iOS tests",
            role: "worker",
            state: Running,
            mission: live,
            ordinal: 4,
            env: ENV_LOCAL,
        },
        AgentSeed {
            id: "agent-sr-root",
            parent: None,
            title: "Search ranking",
            role: "coordinator",
            state: Waiting,
            mission: MISSION_SEARCH,
            ordinal: 0,
            env: ENV_LOCAL,
        },
        AgentSeed {
            id: "agent-ai-root",
            parent: None,
            title: "Address import",
            role: "coordinator",
            state: Waiting,
            mission: MISSION_IMPORT,
            ordinal: 0,
            env: ENV_LOCAL,
        },
        AgentSeed {
            id: "agent-ue-root",
            parent: None,
            title: "Usage export",
            role: "coordinator",
            state: Running,
            mission: MISSION_USAGE,
            ordinal: 0,
            env: ENV_STUDIO,
        },
        AgentSeed {
            id: "agent-ue-csv",
            parent: Some("agent-ue-root"),
            title: "CSV writer",
            role: "lead",
            state: Running,
            mission: MISSION_USAGE,
            ordinal: 1,
            env: ENV_STUDIO,
        },
        AgentSeed {
            id: "agent-ai-geocoder",
            parent: Some("agent-ai-root"),
            title: "Geocoder",
            role: "lead",
            state: Waiting,
            mission: MISSION_IMPORT,
            ordinal: 1,
            env: ENV_LOCAL,
        },
        AgentSeed {
            id: "agent-ai-dedupe",
            parent: Some("agent-ai-root"),
            title: "Dedupe",
            role: "lead",
            state: Waiting,
            mission: MISSION_IMPORT,
            ordinal: 2,
            env: ENV_LOCAL,
        },
    ];
    for seed in &named {
        agent(tx, seed);
    }
    for index in 1..=4u64 {
        let id = format!("agent-sr-{index}");
        agent(
            tx,
            &AgentSeed {
                id: &id,
                parent: Some("agent-sr-root"),
                title: &format!("Ranker {index}"),
                role: "lead",
                state: Running,
                mission: MISSION_SEARCH,
                ordinal: index,
                env: ENV_LOCAL,
            },
        );
    }
    let parents = [
        AGENT_EVENTS,
        AGENT_MAP_VIEW,
        AGENT_CLIENT,
        AGENT_LOCATION_STREAM,
        AGENT_QUALITY,
        AGENT_ROUTE_REPLAY,
        "agent-geo-fence",
        "agent-tile-cache",
        "agent-ping-schema",
    ];
    for index in 1..=WORKERS {
        let id = format!("agent-w{index:03}");
        let state = match index {
            1..=13 => Running,
            14..=16 => Waiting,
            _ => Done,
        };
        agent(
            tx,
            &AgentSeed {
                id: &id,
                parent: Some(parents[(index as usize - 1) % parents.len()]),
                title: &format!("Worker {index:03}"),
                role: "worker",
                state,
                mission: live,
                ordinal: 100 + index,
                env: if index % 5 == 0 {
                    ENV_STUDIO
                } else {
                    ENV_LOCAL
                },
            },
        );
    }
    tx.internal().agent_ordinal = 100 + WORKERS;
    let counts: Vec<(String, u64)> = {
        let mut counts = std::collections::BTreeMap::<String, u64>::new();
        for a in tx.rows::<v1::Agent>().values() {
            if let Some(parent) = &a.parent_id {
                *counts.entry(parent.clone()).or_default() += 1;
            }
        }
        counts.into_iter().collect()
    };
    for (parent, count) in counts {
        if let Some(mut record) = tx.get::<v1::Agent>(&parent).cloned() {
            record.child_count = count;
            tx.put(record);
        }
    }
}

fn seed_missions(tx: &mut Tx) {
    let missions = [
        (
            MISSION_LIVE,
            PROJECT_ATLAS,
            AGENT_COORDINATOR,
            "Live courier tracking",
            ENV_LOCAL,
        ),
        (
            MISSION_SEARCH,
            PROJECT_ATLAS,
            "agent-sr-root",
            "Search ranking",
            ENV_LOCAL,
        ),
        (
            MISSION_IMPORT,
            PROJECT_ATLAS,
            "agent-ai-root",
            "Address import",
            ENV_LOCAL,
        ),
        (
            MISSION_USAGE,
            PROJECT_BEACON,
            "agent-ue-root",
            "Usage export",
            ENV_STUDIO,
        ),
    ];
    for (id, project, root, title, owner_env) in missions {
        tx.put(v1::Mission {
            r#ref: r(tx, "missions", id),
            project_id: project.to_owned(),
            root_id: root.to_owned(),
            title: title.to_owned(),
            stage_ref: r(tx, "stages", &format!("stage-{id}-build")),
            pause_phase: Some(v1::PausePhase::Live as i32),
            owner_epoch: 1,
            ..Default::default()
        });
        tx.internal().missions.insert(
            id.to_owned(),
            MissionMeta {
                owner_epoch: 1,
                owner_environment_id: owner_env.to_owned(),
                checkpoint: None,
                runtime_mode: None,
                target_folders: Vec::new(),
                ..Default::default()
            },
        );
    }
}

fn seed_coordinator(tx: &mut Tx) -> Result<(), crate::error::Rejection> {
    let waves = [
        (WAVE_01, 1u64, 3u64, 3u64, true),
        (WAVE_02, 2, 4, 4, true),
        (WAVE_03, 3, 4, 6, false),
    ];
    for (id, generation, finished, required, woke) in waves {
        tx.put(v1::Wave {
            r#ref: r(tx, "waves", id),
            parent_id: AGENT_COORDINATOR.to_owned(),
            generation,
            rule: Some(v1::WaveRule::All as i32),
            members_ref: r(tx, "wave_members", id),
            finished_count: finished,
            required_count: required,
            wake_receipt: woke.then(|| v1::Receipt {
                client_request_id: format!("wake-{id}"),
                phase: Some(v1::ReceiptPhase::Completed as i32),
                revision: 1,
                ..Default::default()
            }),
            sealed: true,
            failure_policy: Some(v1::WaveFailurePolicy::WaitAllTerminal as i32),
        });
    }
    let members = [
        AGENT_ROUTE_REPLAY,
        "agent-geo-fence",
        "agent-tile-cache",
        "agent-ping-schema",
        AGENT_EVENTS,
        AGENT_MAP_VIEW,
    ];
    for agent_id in members {
        if let Some(mut record) = tx.get::<v1::Agent>(agent_id).cloned() {
            record.wave_id = Some(WAVE_03.to_owned());
            tx.put(record);
        }
    }

    use v1::transcript_item::Body;
    let mut items: Vec<(&str, u64, Body)> = Vec::new();
    let mut turn = 0u64;
    for (wave, turns, label) in [
        (WAVE_01, 38u64, "Location events"),
        (WAVE_02, 62, "Map prototype"),
    ] {
        for index in 1..=turns {
            turn += 1;
            items.push((
                wave,
                turn,
                Body::Text(v1::TextSegment {
                    author_id: AGENT_COORDINATOR.to_owned(),
                    text: format!("{label}: turn {index} of {turns}"),
                    continuation_ref: None,
                    author_role: Some(
                        v1::TranscriptSpeakerRole::TranscriptSpeakerCoordinator as i32,
                    ),
                    author_label: Some("Coordinator".to_owned()),
                }),
            ));
        }
    }
    turn += 1;
    for lead in [
        AGENT_EVENTS,
        AGENT_MAP_VIEW,
        AGENT_ROUTE_REPLAY,
        "agent-geo-fence",
        "agent-tile-cache",
        "agent-ping-schema",
    ] {
        let Some(record) = tx.get::<v1::Agent>(lead) else {
            continue;
        };
        items.push((
            WAVE_03,
            turn,
            Body::Spawn(v1::SpawnNotice {
                child_agent_id: lead.to_owned(),
                role_key: record.role_key.clone(),
                title: record.title.clone(),
            }),
        ));
    }
    items.push((
        WAVE_03,
        turn,
        Body::Text(v1::TextSegment {
            author_id: AGENT_COORDINATOR.to_owned(),
            text: "Wave 03 · Live updates · 4/6 leads done · Barrier armed".to_owned(),
            continuation_ref: None,
            author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerCoordinator as i32),
            author_label: Some("Coordinator".to_owned()),
        }),
    ));
    let total_items = items.len();
    for (index, (wave, turn, body)) in items.into_iter().enumerate() {
        let ordinal = index as u64 + 1;
        let id = format!("ti-{ordinal:05}");
        let occurred_at = if index + 1 == total_items {
            at(10, 43)
        } else {
            at(9, 0) + Duration::minutes(ordinal as i64 / 2)
        };
        tx.put(v1::TranscriptItem {
            r#ref: r(tx, "transcript", &id),
            thread_id: THREAD_COORDINATOR.to_owned(),
            turn_id: format!("turn-{turn:04}"),
            wave_id: wave.to_owned(),
            ordinal,
            occurred_at: Some(ts(occurred_at)),
            body: Some(body),
            attachments: Vec::new(),
            citations: Vec::new(),
        });
    }
    if let Some(meta) = tx.internal().agents.get_mut(AGENT_COORDINATOR) {
        meta.turn_id = format!("turn-{turn:04}");
    }
    let map_view_items = [
        (
            "turn-map-view-00",
            at(10, 34),
            Body::Text(v1::TextSegment {
                author_id: AGENT_COORDINATOR.to_owned(),
                text: "Hold the last known courier marker when the live stream drops, keep cluster labels readable, and verify replay_keeps_marker passes.".to_owned(),
                continuation_ref: None,
                author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerCoordinator as i32),
                author_label: Some("Coordinator".to_owned()),
            }),
        ),
        (
            "turn-map-view-00",
            at(10, 35),
            Body::Text(v1::TextSegment {
                author_id: AGENT_MAP_VIEW.to_owned(),
                text: "Inspecting the courier map renderer and stale-stream fallback path before patching marker retention.".to_owned(),
                continuation_ref: None,
                author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32),
                author_label: Some("Map view".to_owned()),
            }),
        ),
        (
            "turn-map-view-00",
            at(10, 36),
            Body::Tool(v1::ToolSummary {
                tool_key: "read_file".to_owned(),
                summary: "Read src/map/renderer.rs (lines 1-180)".to_owned(),
                outcome: Some(v1::ToolOutcome::Succeeded as i32),
                detail_ref: None,
            }),
        ),
        (
            "turn-map-view-01",
            at(10, 38),
            Body::Text(v1::TextSegment {
                author_id: AGENT_MAP_VIEW.to_owned(),
                text: "Found it: stale ticks clear the active pin buffer on disconnect. Caching the last known point and clamping cluster label anchors.".to_owned(),
                continuation_ref: None,
                author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32),
                author_label: Some("Map view".to_owned()),
            }),
        ),
        (
            "turn-map-view-01",
            at(10, 39),
            Body::Tool(v1::ToolSummary {
                tool_key: "edit_file".to_owned(),
                summary: "Updated src/map/renderer.rs to hold last known point and preserve cluster bounds".to_owned(),
                outcome: Some(v1::ToolOutcome::Succeeded as i32),
                detail_ref: None,
            }),
        ),
        (
            "turn-map-view-01",
            at(10, 40),
            Body::Tool(v1::ToolSummary {
                tool_key: "run_command".to_owned(),
                summary: "cargo test -p delivery replay_keeps_marker".to_owned(),
                outcome: Some(v1::ToolOutcome::Pending as i32),
                detail_ref: None,
            }),
        ),
        (
            "turn-map-view-01",
            at(10, 41),
            Body::Text(v1::TextSegment {
                author_id: AGENT_MAP_VIEW.to_owned(),
                text: "Holding last known point during reconnect; waiting on cargo test -p delivery to finish.".to_owned(),
                continuation_ref: None,
                author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32),
                author_label: Some("Map view".to_owned()),
            }),
        ),
        (
            "turn-map-view-01",
            at(10, 42),
            Body::Handoff(v1::HandoffNotice {
                from_route: Some(codex_route()),
                to_route: Some(codex_route()),
                reason: Some(v1::HandoffReason::Quota as i32),
                summary_stats: Some(v1::HandoffSummaryStats {
                    turns_compacted: 0,
                    tokens_before: 1800,
                    tokens_after: 1800,
                    files_touched: 1,
                }),
                cache_impact: Some(v1::CacheImpact::Partial as i32),
                from_account_key: ACCOUNT_CODEX_STUDIO.to_owned(),
                to_account_key: ACCOUNT_NORTH.to_owned(),
                context_policy: Some(v1::ContextPolicy::Keep as i32),
                pin_generation: 2,
                artifact_ref: None,
            }),
        ),
    ];
    for (index, (turn_id, occurred_at, body)) in map_view_items.into_iter().enumerate() {
        let ordinal = index as u64 + 1;
        let id = format!("ti-map-view-{ordinal:02}");
        tx.put(v1::TranscriptItem {
            r#ref: r(tx, "transcript", &id),
            thread_id: THREAD_MAP_VIEW.to_owned(),
            turn_id: turn_id.to_owned(),
            wave_id: WAVE_03.to_owned(),
            ordinal,
            occurred_at: Some(ts(occurred_at)),
            body: Some(body),
            attachments: Vec::new(),
            citations: Vec::new(),
        });
    }

    for (id, order_key, text) in [
        ("queue-001", "a0", "Add a fallback marker test"),
        (
            "queue-002",
            "a1",
            "Summarize Wave 03 when the barrier wakes",
        ),
    ] {
        let message_ref = seal_queued_body(tx, id, text)?;
        tx.internal()
            .queued_send_meta
            .insert(id.to_owned(), QueuedSendMeta::default());
        tx.put(v1::QueueItem {
            r#ref: r(tx, "queue", id),
            thread_id: THREAD_COORDINATOR.to_owned(),
            order_key: order_key.to_owned(),
            message_ref,
            origin_device: "device-desktop".to_owned(),
            held: false,
            claim_id: None,
            text_preview: text.to_owned(),
        });
    }
    for (index, (title, state)) in [
        ("Merge Wave 03 results", v1::TodoState::InProgress),
        ("Confirm refresh interval", v1::TodoState::Blocked),
        ("Ship mobile bundle", v1::TodoState::Pending),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("todo-{:02}", index + 1);
        tx.put(v1::Todo {
            r#ref: r(tx, "todos", &id),
            agent_id: AGENT_COORDINATOR.to_owned(),
            ordinal: index as u64,
            title: title.to_owned(),
            state: Some(state as i32),
            reason: None,
            unblock_when: None,
        });
    }
    for (id, event_id, account, agent, model, input, output, cached, cost, when) in [
        (
            "usage-coordinator",
            "usage-evt-coordinator",
            ACCOUNT_CLAUDE_TEAM,
            AGENT_COORDINATOR,
            MODEL_CLAUDE_OPUS,
            14_000u64,
            24_000u64,
            262_000u64,
            2_460_000u64,
            epoch_time(),
        ),
        (
            "usage-location-stream",
            "usage-evt-location-stream",
            ACCOUNT_CLAUDE_TEAM,
            AGENT_LOCATION_STREAM,
            MODEL_CLAUDE_OPUS,
            10_000,
            18_000,
            172_000,
            1_640_000,
            at(10, 46),
        ),
        (
            "usage-map-view",
            "usage-evt-map-view",
            ACCOUNT_NORTH,
            AGENT_MAP_VIEW,
            MODEL_GPT5,
            12_000,
            22_000,
            206_000,
            1_520_000,
            at(10, 45),
        ),
        (
            "usage-events",
            "usage-evt-events",
            ACCOUNT_NORTH,
            AGENT_EVENTS,
            MODEL_GPT5,
            10_000,
            20_000,
            180_000,
            1_280_000,
            at(10, 44),
        ),
        (
            "usage-quality",
            "usage-evt-quality",
            ACCOUNT_CODEX_TEAM,
            AGENT_QUALITY,
            MODEL_GPT5,
            8_000,
            14_000,
            138_000,
            860_000,
            at(10, 43),
        ),
        (
            "usage-route-replay",
            "usage-evt-route-replay",
            ACCOUNT_CODEX_TEAM,
            AGENT_ROUTE_REPLAY,
            MODEL_GPT5,
            6_000,
            12_000,
            112_000,
            660_000,
            at(10, 42),
        ),
    ] {
        let role_key = tx
            .get::<v1::Agent>(agent)
            .map(|record| record.role_key.clone())
            .unwrap_or_default();
        tx.put(v1::UsageSample {
            r#ref: r(tx, "usage", id),
            event_id: event_id.to_owned(),
            account_key: account.to_owned(),
            agent_id: agent.to_owned(),
            model_key: model.to_owned(),
            input_tokens: input,
            output_tokens: output,
            cached_tokens: cached,
            cost_micros: Some(cost),
            occurred_at: Some(ts(when)),
            cache_write_5m_tokens: 0,
            cache_write_1h_tokens: 0,
            reasoning_tokens: 0,
            context_window_tokens: None,
            long_context_tier_hit: false,
            compaction_occurred: false,
            role_key,
            is_coordinator: agent == AGENT_COORDINATOR,
            root_model_cost_micros: None,
        });
    }
    let rule_id = "rule-3-prs-every-30m";
    akort_daemon_mission::mission::watchers::insert_cursor(tx, WATCHER_PRS, rule_id, 1)?;
    tx.put(v1::Watcher {
        r#ref: r(tx, "watchers", WATCHER_PRS),
        rule_ref: r(tx, "watch_rules", rule_id),
        root_id: AGENT_PR_WATCH.to_owned(),
        enabled: true,
        last_run_at: Some(ts(at(10, 30))),
        generation: 1,
    });
    for (id, agent_id, pid, label) in [
        (
            "proc-map-view-cargo",
            AGENT_MAP_VIEW,
            4411u32,
            "cargo test -p delivery",
        ),
        (
            "proc-events-compile",
            AGENT_EVENTS,
            4420,
            "cargo build -p events",
        ),
    ] {
        tx.put(v1::OwnedProcess {
            r#ref: r(tx, "processes", id),
            environment_id: ENV_LOCAL.to_owned(),
            agent_id: agent_id.to_owned(),
            pid,
            start_identity: format!("{pid}@boot-1"),
            command_label: label.to_owned(),
            started_at: Some(ts(at(10, 40))),
        });
    }
    Ok(())
}

fn seed_requests(tx: &mut Tx) {
    tx.put(v1::OwnerRequest {
        r#ref: r(tx, "requests", REQUEST_REFRESH),
        source_id: AGENT_LOCATION_STREAM.to_owned(),
        origin: Some(v1::RequestOrigin::OwnerEscalation as i32),
        route_ref: r(tx, "environments", ENV_LOCAL),
        blocking: true,
        created_at: Some(ts(at(10, 44))),
        body: Some(v1::owner_request::Body::Decision(v1::DecisionBody {
            question: "How often should we refresh the map?".to_owned(),
            options: vec![
                v1::DecisionOption {
                    option_key: "every-5s".into(),
                    label: "Every 5s".into(),
                    recommended: true,
                },
                v1::DecisionOption {
                    option_key: "every-15s".into(),
                    label: "Every 15s".into(),
                    recommended: false,
                },
            ],
        })),
        resolution: None,
        source_mission_id: Some(MISSION_LIVE.to_owned()),
        source_mission_title: Some("Live courier tracking".to_owned()),
        source_agent_title: Some("Location stream".to_owned()),
        source_agent_role: Some("lead".to_owned()),
    });
    tx.put(v1::OwnerRequest {
        r#ref: r(tx, "requests", REQUEST_SNAPSHOTS),
        source_id: AGENT_REPLAY_TESTS.to_owned(),
        origin: Some(v1::RequestOrigin::DirectOwner as i32),
        route_ref: r(tx, "environments", ENV_STUDIO),
        blocking: false,
        created_at: Some(ts(at(10, 46))),
        body: Some(v1::owner_request::Body::Approval(v1::ApprovalBody {
            kind: Some(v1::ApprovalKind::Tool as i32),
            summary: "Allow map snapshots?".to_owned(),
            detail_ref: r(tx, "tool_calls", "tool-map-snapshot"),
            command_preview: Some(
                "akort-tool map.snapshot --viewport active --format png".to_owned(),
            ),
            payload_preview: Some(
                "{\"lane\":\"node-map-view\",\"include_cluster_bounds\":true}".to_owned(),
            ),
            ..Default::default()
        })),
        resolution: None,
        source_mission_id: Some(MISSION_LIVE.to_owned()),
        source_mission_title: Some("Live courier tracking".to_owned()),
        source_agent_title: Some("Replay tests".to_owned()),
        source_agent_role: Some("lead".to_owned()),
    });
}

struct NodeSeed<'a> {
    id: &'a str,
    title: &'a str,
    kind: PlanNodeKind,
    revision: u64,
    owner: &'a str,
    reviewed_sha: Option<&'a str>,
    review_count: u64,
    review_slot: Option<&'a str>,
    exclusive_resource: Option<&'a str>,
    done: bool,
}

fn plan_node(tx: &mut Tx, seed: &NodeSeed<'_>, attestation: Option<Attestation>) {
    let approved = seed.reviewed_sha.is_some();
    let ownership_version = if matches!(seed.id, NODE_MAP_VIEW | NODE_LOCATION_STREAM) {
        3
    } else {
        0
    };
    tx.put(v1::PlanNode {
        id: seed.id.to_owned(),
        revision: seed.revision,
        kind: Some(seed.kind as i32),
        structural_revision: 4,
        review_generation: if seed.id == NODE_MAP_VIEW { 2 } else { 1 },
        owner: seed.owner.to_owned(),
        worktree_ref: r(tx, "worktrees", &format!("wt-{}", seed.id)),
        exclusive_resource: seed.exclusive_resource.map(str::to_owned),
        reviewed_sha: seed.reviewed_sha.map(str::to_owned),
        verdict: approved.then_some(v1::Verdict::Approve as i32),
        review_count: seed.review_count,
        review_slot_id: seed.review_slot.map(str::to_owned),
        gate_ref: Some(tx.make_ref("lane_blockers", seed.id, 0)),
        title: Some(seed.title.to_owned()),
        evidence_revision: 1,
        ownership_version,
        requires_pr: Some(matches!(
            seed.kind,
            PlanNodeKind::Lane | PlanNodeKind::Hotfix
        )),
        ..Default::default()
    });
    tx.internal().nodes.insert(
        seed.id.to_owned(),
        NodeMeta {
            mission_id: MISSION_LIVE.to_owned(),
            done: seed.done,
            running: false,
            repo_id: "atlas-app".to_owned(),
            ownership_version,
            attestation,
            review_rounds: 0,
            review_round_override: None,
            rereview_after_generation: None,
            last_approve_generation: None,
            approved_ownership_version: None,
        },
    );
}

fn seed_plan(tx: &mut Tx) -> Result<(), crate::error::Rejection> {
    use PlanNodeKind::{Build, Decision, Hotfix, Lane, Review, Seam};
    let node = |id, title, kind, revision, owner| NodeSeed {
        id,
        title,
        kind,
        revision,
        owner,
        reviewed_sha: None,
        review_count: 0,
        review_slot: None,
        exclusive_resource: None,
        done: false,
    };
    let nodes = [
        NodeSeed {
            reviewed_sha: Some("9f1c2e0"),
            review_count: 1,
            done: true,
            ..node(NODE_POSITION_EVENT, "Position event", Seam, 3, AGENT_EVENTS)
        },
        NodeSeed {
            reviewed_sha: Some(HEAD_248),
            review_count: 2,
            review_slot: Some("slot-route-replay"),
            ..node(NODE_MAP_VIEW, "Map view", Lane, 7, AGENT_MAP_VIEW)
        },
        node(
            NODE_LOCATION_STREAM,
            "Location stream",
            Lane,
            5,
            AGENT_LOCATION_STREAM,
        ),
        node(
            NODE_FALLBACK_MARKER,
            "Fallback marker",
            Hotfix,
            2,
            AGENT_CLIENT,
        ),
        NodeSeed {
            exclusive_resource: Some("ios-01"),
            ..node(NODE_MOBILE_BUNDLE, "Mobile bundle", Build, 4, AGENT_QUALITY)
        },
        NodeSeed {
            reviewed_sha: Some(HEAD_248),
            review_count: 2,
            review_slot: Some("slot-route-replay"),
            done: true,
            ..node(
                NODE_ROUTE_REPLAY,
                "Route replay",
                Review,
                6,
                AGENT_ROUTE_REPLAY,
            )
        },
        node(
            NODE_REFRESH_INTERVAL,
            "Refresh interval",
            Decision,
            1,
            AGENT_LOCATION_STREAM,
        ),
    ];
    for seed in &nodes {
        let attestation = (seed.id == NODE_MAP_VIEW).then(|| Attestation {
            head_sha: HEAD_248.to_owned(),
            baseline_id: "baseline-main".to_owned(),
            passed: Some(true),
            attempt_id: "attempt-map-view-01".to_owned(),
            repo_id: "atlas-app".to_owned(),
            evidence_revision: 1,
            scope_grant_version: 3,
            owner_epoch: 1,
            claim_generation: 1,
            ..Default::default()
        });
        plan_node(tx, seed, attestation);
    }
    tx.internal()
        .review_slots
        .insert("slot-route-replay".to_owned(), 2);
    for (index, (from, to, output)) in [
        (NODE_POSITION_EVENT, NODE_MAP_VIEW, "PositionEvent"),
        (NODE_POSITION_EVENT, NODE_LOCATION_STREAM, "PositionEvent"),
        (NODE_REFRESH_INTERVAL, NODE_LOCATION_STREAM, "RefreshPolicy"),
        (NODE_LOCATION_STREAM, NODE_FALLBACK_MARKER, "LocationStream"),
        (NODE_MAP_VIEW, NODE_ROUTE_REPLAY, "MapView"),
        (NODE_MAP_VIEW, NODE_MOBILE_BUNDLE, "MapView"),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("edge-{:02}", index + 1);
        tx.put(v1::Edge {
            r#ref: r(tx, "edges", &id),
            prerequisite_id: from.to_owned(),
            dependent_id: to.to_owned(),
            required_output: output.to_owned(),
        });
    }
    for (grant, path, holder) in [
        (
            "lock-stream",
            "src/location/stream.rs",
            NODE_LOCATION_STREAM,
        ),
        ("lock-map", "src/delivery/map.rs", NODE_MAP_VIEW),
    ] {
        tx.put(v1::FileLock {
            r#ref: r(tx, "file_locks", &format!("atlas-app:{path}")),
            repo_id: "atlas-app".to_owned(),
            canonical_path: path.to_owned(),
            holder_lane_id: holder.to_owned(),
            ownership_version: 3,
            grant_ref: r(tx, "grants", &format!("grant-{grant}")),
            acquired_at: Some(ts(at(10, 5))),
        });
    }

    use v1::{FindingState, FollowUpKind, Severity, TriageDisposition};
    let findings = [
        (
            FINDING_STREAM_CONFLICT,
            NODE_LOCATION_STREAM,
            Some(Severity::P0),
            None,
            FindingState::Open,
            Some(TriageDisposition::FixNow),
            "Stream file conflict",
        ),
        (
            FINDING_RETRY_MARKER,
            NODE_FALLBACK_MARKER,
            Some(Severity::P1),
            None,
            FindingState::Assigned,
            Some(TriageDisposition::HotfixSpawned),
            "Retry loses last marker",
        ),
        (
            FINDING_LABEL_PRECISION,
            NODE_MAP_VIEW,
            Some(Severity::P2),
            None,
            FindingState::Deferred,
            Some(TriageDisposition::Deferred),
            "Map label precision",
        ),
        (
            FOLLOW_UP_RECONNECT_TIMER,
            NODE_MAP_VIEW,
            None,
            Some(FollowUpKind::CorrectnessEdge),
            FindingState::Open,
            None,
            "Guard reconnect timer against double-schedule on rapid flap",
        ),
        (
            FOLLOW_UP_REPLAY_TEST,
            NODE_MAP_VIEW,
            None,
            Some(FollowUpKind::TestGap),
            FindingState::Open,
            None,
            "Add replay test for out-of-order GPS batch after reconnect",
        ),
    ];
    for (id, lane, severity, kind, state, disposition, summary) in findings {
        tx.put(v1::Finding {
            r#ref: r(tx, "findings", id),
            lane_id: lane.to_owned(),
            review_id: "review-248-2".to_owned(),
            reviewed_sha: HEAD_248.to_owned(),
            kind: kind.map(|k| k as i32),
            summary: summary.to_owned(),
            evidence_ref: r(tx, "evidence", &format!("evidence-{id}")),
            severity: severity.map(|s| s as i32),
            state: Some(state as i32),
            disposition: disposition.map(|d| d as i32),
            actor_id: disposition.map(|_| "principal-owner".to_owned()),
            reason: (disposition == Some(TriageDisposition::Deferred))
                .then(|| "after launch".to_owned()),
            revisit_when: None,
            prerequisite: None,
            source_lane_id: lane.to_owned(),
            anchors: vec![],
            code_kind: None,
            silent_false_pass: false,
        });
    }

    tx.put(v1::MilestoneSummary {
        r#ref: r(tx, "milestones", MILESTONE_01),
        title: "Milestone 01".to_owned(),
        boundary_node_id: NODE_POSITION_EVENT.to_owned(),
        archived_count: 18,
        live_blocker_count: 0,
        evidence_ref: r(tx, "evidence", "evidence-milestone-01"),
        compacted_at: Some(ts(at(9, 50))),
    });
    for index in 1..=18u64 {
        let id = format!("archived-01-{index:02}");
        let node_id = format!("node-m01-{index:02}");
        let archived = v1::ArchivedNode {
            r#ref: r(tx, "archived_plan_nodes", &id),
            milestone_id: MILESTONE_01.to_owned(),
            node_id: node_id.clone(),
            range_ordinal: index,
            final_revision: 3,
            kind: Some(if index % 3 == 0 { Review } else { Lane } as i32),
            reviewed_sha: format!("{:07x}", 0x51_0000 + index),
            evidence_ref: r(tx, "evidence", &format!("evidence-m01-{index:02}")),
        };
        tx.sql
            .execute(
                "INSERT OR IGNORE INTO archived_plan_nodes (mission_id, node_id, milestone_id, range_ordinal, final_revision, body, archived_cursor)
                 VALUES (?1, ?2, ?3, ?4, 3, ?5, ?6)",
                params![MISSION_LIVE, node_id, MILESTONE_01, index as i64, archived.encode_to_vec(), tx.next_cursor as i64],
            )
            .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
    }
    Ok(())
}

fn seed_prs(tx: &mut Tx) -> Result<(), crate::error::Rejection> {
    let prs = [
        (
            PR_248,
            "atlas-app",
            248u64,
            NODE_MAP_VIEW,
            "feat/live-map",
            HEAD_248,
            0u64,
        ),
        (
            PR_193,
            "atlas-app",
            193,
            NODE_LOCATION_STREAM,
            "feat/map-tiles",
            "4e7a913",
            1,
        ),
        (
            PR_251,
            "atlas-app",
            251,
            NODE_FALLBACK_MARKER,
            "feat/offline-banner",
            "c0ffee1",
            0,
        ),
        (PR_92, "beacon", 92, "", "fix/export-day", "7d3e5a2", 0),
    ];
    for (id, repo, number, lane, branch, head, unresolved) in prs {
        tx.put(v1::PullRequest {
            r#ref: r(tx, "prs", id),
            forge_key: "github".to_owned(),
            repo_id: repo.to_owned(),
            number,
            lane_id: lane.to_owned(),
            base: "main".to_owned(),
            branch: branch.to_owned(),
            head_sha: head.to_owned(),
            unresolved_count: unresolved,
            queue_state: Some(v1::MergeQueueState::NotQueued as i32),
            gate_ref: (!lane.is_empty()).then(|| tx.make_ref("lane_blockers", lane, 0)),
            ..Default::default()
        });
    }
    let check = |tx: &mut Tx, pr: &str, name: &str, head: &str, status: CheckStatus, log: &str| {
        let log_ref = (!log.is_empty()).then(|| tx.make_ref("logs", log, 1));
        akort_daemon_plan_engine::pr_sync::observe_check_with(
            tx,
            pr,
            name,
            head,
            status,
            log_ref,
            Some(ts(epoch_time())),
        )
    };
    for name in [
        "build",
        "clippy",
        "fmt",
        "unit",
        "integration",
        "replay_keeps_marker",
        "android",
        "ios",
    ] {
        if name == "replay_keeps_marker" {
            check(
                tx,
                PR_248,
                name,
                HEAD_248,
                CheckStatus::Failure,
                "tests/replay.rs:184",
            )?;
        } else {
            check(tx, PR_248, name, HEAD_248, CheckStatus::Success, "")?;
        }
    }
    for name in ["build", "unit"] {
        check(tx, PR_193, name, "4e7a913", CheckStatus::Success, "")?;
        check(tx, PR_251, name, "c0ffee1", CheckStatus::Success, "")?;
    }
    check(tx, PR_92, "build", "7d3e5a2", CheckStatus::Success, "")?;
    check(
        tx,
        PR_92,
        "export::tests::preserves_local_day",
        "7d3e5a2",
        CheckStatus::Running,
        "",
    )?;
    let quote = |tx: &Tx, path: &str, start: u32, end: u32| v1::CodeQuote {
        repo_id: "atlas-app".to_owned(),
        sha: HEAD_248.to_owned(),
        path: path.to_owned(),
        start_line: start,
        end_line: end,
        excerpt_ref: r(tx, "excerpt", &format!("{path}:{start}-{end}")),
    };
    for (id, pr, resolved, path, start, end) in [
        (
            "thread-248-1",
            PR_248,
            true,
            "src/delivery/map.rs",
            87u32,
            89u32,
        ),
        ("thread-193-1", PR_193, false, "src/tiles/cache.rs", 12, 20),
    ] {
        let q = quote(tx, path, start, end);
        tx.put(v1::ReviewThread {
            r#ref: r(tx, "review_threads", id),
            pr_id: pr.to_owned(),
            quote: Some(q),
            resolved,
            comment_count: 2,
            comments_ref: r(tx, "comments", id),
        });
    }
    Ok(())
}

fn seed_routing(tx: &mut Tx) {
    use HarnessConnection::{Available, Connected, Disabled};
    let mut harnesses: Vec<(String, String, &str, HarnessConnection)> = vec![
        (HARNESS_CLAUDE.into(), "Claude".into(), "claude", Connected),
        (
            HARNESS_ANTIGRAVITY.into(),
            "Antigravity".into(),
            "antigravity",
            Connected,
        ),
        (
            HARNESS_OPENCODE.into(),
            "OpenCode".into(),
            "opencode",
            Connected,
        ),
        (HARNESS_CODEX.into(), "Codex".into(), "codex", Connected),
        ("lab-runner".into(), "Lab runner".into(), "acp", Connected),
        ("docs-bot".into(), "Docs bot".into(), "acp", Connected),
        (
            HARNESS_LOCAL_V1.into(),
            "Local /v1 (vLLM · Studio)".into(),
            "local-v1",
            Connected,
        ),
        ("cursor".into(), "Cursor".into(), "cursor", Available),
        ("grok".into(), "Grok".into(), "grok", Available),
        ("kiro".into(), "Kiro".into(), "kiro", Available),
        (
            "muse-code".into(),
            "Muse Code".into(),
            "muse-code",
            Available,
        ),
    ];
    for index in 1..=5 {
        harnesses.push((
            format!("sample-{index:02}"),
            format!("Sample adapter {index:02}"),
            "generic",
            Available,
        ));
    }
    harnesses.push(("pi".into(), "Pi".into(), "pi", Disabled));
    let harness_keys: Vec<String> = harnesses.iter().map(|(key, _, _, _)| key.clone()).collect();
    for (key, label, adapter, connection) in harnesses {
        let mut record = harness::new_harness(tx, &key, &label, adapter, connection);
        if connection == Connected {
            record.handshake_verified = true;
            record.permission_reviewed = true;
        }
        tx.put(record);
    }

    for (harness_key, model_key, label, host) in [
        (HARNESS_CLAUDE, MODEL_CLAUDE_OPUS, "Claude Opus", ENV_LOCAL),
        (HARNESS_CLAUDE, "claude-sonnet", "Claude Sonnet", ENV_LOCAL),
        (HARNESS_CODEX, MODEL_GPT5, "GPT-5", ENV_LOCAL),
        (HARNESS_ANTIGRAVITY, MODEL_NEON, "Neon", ENV_LOCAL),
        (
            HARNESS_OPENCODE,
            "opencode-default",
            "OpenCode default",
            ENV_LOCAL,
        ),
        (HARNESS_LOCAL_V1, MODEL_QWEN, "Qwen4-35B-A3B", ENV_STUDIO),
    ] {
        let _ = harness::install_models(
            tx,
            harness_key,
            host,
            &[DiscoveredModel {
                model_key: model_key.to_owned(),
                label: label.to_owned(),
                efforts: Vec::new(),
            }],
        );
    }
    for key in &harness_keys {
        harness::project_capabilities(tx, key);
    }

    let pools = [
        (POOL_CLAUDE, HARNESS_CLAUDE, "Claude", 2),
        (POOL_CODEX_ATLAS, HARNESS_CODEX, "Codex Atlas", 3),
        (POOL_ANTIGRAVITY, HARNESS_ANTIGRAVITY, "Antigravity Main", 1),
        (POOL_STUDIO_GPU, HARNESS_LOCAL_V1, "Studio GPU", 1),
    ];
    for (key, harness_key, label, accounts) in pools {
        tx.put(v1::Pool {
            r#ref: r(tx, "pools", key),
            pool_key: key.to_owned(),
            harness_key: harness_key.to_owned(),
            label: label.to_owned(),
            account_count: accounts,
        });
    }

    use AccountLifecycleStatus::{
        AccountStatusActive as Active, AccountStatusCooldown as Cooldown,
    };
    let accounts = [
        (
            ACCOUNT_CLAUDE_TEAM,
            HARNESS_CLAUDE,
            POOL_CLAUDE,
            "Team",
            Active,
            None,
            None,
            None,
        ),
        (
            ACCOUNT_CLAUDE_MAX,
            HARNESS_CLAUDE,
            POOL_CLAUDE,
            "Max",
            Active,
            None,
            None,
            None,
        ),
        (
            ACCOUNT_NORTH,
            HARNESS_CODEX,
            POOL_CODEX_ATLAS,
            "North",
            Active,
            None,
            None,
            None,
        ),
        (
            ACCOUNT_CODEX_TEAM,
            HARNESS_CODEX,
            POOL_CODEX_ATLAS,
            "Team",
            Active,
            None,
            None,
            None,
        ),
        (
            ACCOUNT_CODEX_STUDIO,
            HARNESS_CODEX,
            POOL_CODEX_ATLAS,
            "Studio",
            Cooldown,
            Some(at(13, 12)),
            None,
            None,
        ),
        (
            ACCOUNT_ANTIGRAVITY_MAIN,
            HARNESS_ANTIGRAVITY,
            POOL_ANTIGRAVITY,
            "Main",
            Active,
            None,
            None,
            None,
        ),
        (
            ACCOUNT_STUDIO_GPU,
            HARNESS_LOCAL_V1,
            POOL_STUDIO_GPU,
            "Studio GPU",
            Active,
            None,
            Some((3u64, 4u64)),
            Some(0.89),
        ),
    ];
    for (key, harness_key, pool, label, status, resets, slots, cache) in accounts {
        tx.put(v1::Account {
            r#ref: r(tx, "accounts", key),
            harness_key: harness_key.to_owned(),
            label: label.to_owned(),
            health: Some(AccountHealth::Healthy as i32),
            resets_at: resets.map(ts),
            slots_used: slots.map(|s| s.0),
            slots_total: slots.map(|s| s.1),
            cache_rate: cache,
            measured_at: Some(ts(epoch_time())),
            quotas_ref: r(tx, "quotas", key),
            status: Some(status as i32),
            pending_status: None,
            ..Default::default()
        });
        tx.internal().accounts.insert(
            key.to_owned(),
            AccountMeta {
                pool_key: pool.to_owned(),
                aimd_window: DEFAULT_ACCOUNT_CAPACITY,
                aimd_capacity: DEFAULT_ACCOUNT_CAPACITY,
                ..Default::default()
            },
        );
    }
    for (harness_key, count) in [
        (HARNESS_CLAUDE, 2),
        (HARNESS_CODEX, 3),
        (HARNESS_ANTIGRAVITY, 1),
        (HARNESS_LOCAL_V1, 1),
    ] {
        if let Some(mut record) = tx.get::<v1::Harness>(harness_key).cloned() {
            record.account_count = count;
            tx.put(record);
        }
    }
    for (key, used, resets) in [
        (ACCOUNT_NORTH, 0.38, at(14, 0)),
        (ACCOUNT_CODEX_TEAM, 0.62, at(13, 30)),
        (ACCOUNT_CODEX_STUDIO, 1.0, at(13, 12)),
        (ACCOUNT_CLAUDE_TEAM, 0.41, at(15, 0)),
        (ACCOUNT_CLAUDE_MAX, 0.12, at(15, 0)),
    ] {
        let id = format!("quota-{key}-5h");
        tx.put(v1::QuotaWindow {
            r#ref: r(tx, "quotas", &id),
            account_key: key.to_owned(),
            window_key: "five_hour".to_owned(),
            used_fraction: used,
            resets_at: Some(ts(resets)),
            measured_at: Some(ts(epoch_time())),
        });
    }

    let north = [
        AGENT_MAP_VIEW,
        AGENT_EVENTS,
        "agent-w001",
        "agent-w002",
        "agent-w003",
        "agent-w004",
        "agent-w005",
        "agent-w006",
    ];
    let team = [
        AGENT_QUALITY,
        AGENT_OFFLINE_SUITE,
        AGENT_ANDROID_TESTS,
        "agent-w007",
        "agent-w008",
        "agent-w009",
    ];
    for agent_id in north {
        let generation = if agent_id == AGENT_MAP_VIEW { 2 } else { 1 };
        pin(tx, agent_id, codex_route(), ACCOUNT_NORTH, generation);
        if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
            meta.policy_id = Some(POLICY_CODEX_POOL.to_owned());
            if agent_id == AGENT_MAP_VIEW {
                meta.turn_settled = true;
            }
        }
    }
    for agent_id in team {
        pin(tx, agent_id, codex_route(), ACCOUNT_CODEX_TEAM, 1);
        if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
            meta.policy_id = Some(POLICY_CODEX_POOL.to_owned());
        }
    }
    for agent_id in [AGENT_COORDINATOR, AGENT_LOCATION_STREAM] {
        pin(tx, agent_id, claude_route(), ACCOUNT_CLAUDE_TEAM, 1);
    }
    for (id, generation, kind, from, to, cause, when) in [
        (
            "route-map-view-1",
            1u64,
            RouteEventKind::Pinned,
            None,
            ACCOUNT_CODEX_STUDIO,
            None,
            at(9, 58),
        ),
        (
            "route-map-view-2",
            2,
            RouteEventKind::Rollover,
            Some(ACCOUNT_CODEX_STUDIO),
            ACCOUNT_NORTH,
            Some(ErrorClass::MacroQuotaExhausted),
            at(10, 42),
        ),
    ] {
        tx.put(v1::RouteEvent {
            r#ref: r(tx, "route_events", id),
            agent_id: AGENT_MAP_VIEW.to_owned(),
            pin_generation: generation,
            kind: Some(kind as i32),
            from_route: from.map(|_| codex_route()),
            to_route: Some(codex_route()),
            from_account_key: from.unwrap_or_default().to_owned(),
            to_account_key: to.to_owned(),
            cause: cause.map(|c| c as i32),
            reason_code: if cause.is_some() {
                "five_hour_cap".to_owned()
            } else {
                "spawn".to_owned()
            },
            occurred_at: Some(ts(when)),
        });
    }

    tx.put(v1::FallbackPolicy {
        r#ref: r(tx, "policies", POLICY_CODEX_POOL),
        scope: Some(v1::fallback_policy::Scope::PoolKey(
            POOL_CODEX_ATLAS.to_owned(),
        )),
        primary: Some(codex_route()),
        chain: Some(v1::FallbackChain {
            r#ref: r(tx, "fallback_chains", "chain-codex-pool"),
            entry_count: 0,
        }),
        trigger: Some(v1::FallbackTrigger {
            on_macro_quota: true,
            on_provider_outage_after_secs: None,
            on_model_error: false,
            on_offline_use_local: false,
        }),
        failback: Some(v1::FailbackPolicy::FailbackNewAgentsImmediately as i32),
    });
    for (key, label) in [
        ("coordinator", "Coordinator"),
        ("lead", "Lead"),
        ("worker", "Worker"),
        ("reviewer", "Reviewer"),
        ("watcher", "Watcher"),
        (ROLE_PROBE, "Probe"),
    ] {
        tx.put(v1::Role {
            r#ref: r(tx, "roles", key),
            role_key: key.to_owned(),
            label: label.to_owned(),
            config_ref: r(tx, "role_configs", key),
        });
    }
    for (key, label, transport, tools) in [
        ("github", "GitHub", "stdio", 41u64),
        ("linear", "Linear", "http", 18),
        ("filesystem", "Filesystem", "stdio", 9),
        ("browser", "Browser", "stdio", 22),
    ] {
        tx.put(v1::McpServer {
            r#ref: r(tx, "mcp_servers", key),
            server_key: key.to_owned(),
            label: label.to_owned(),
            transport_key: transport.to_owned(),
            state: Some(v1::McpServerState::Enabled as i32),
            tool_count: tools,
            config_ref: r(tx, "mcp_config", key),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{AgentMeta, DaemonState};
    use crate::storage::run_detached;

    #[test]
    fn each_caller_stores_the_same_meta_as_before() {
        run_detached(&mut DaemonState::default(), "env", epoch_time(), |tx| {
            agent(
                tx,
                &AgentSeed {
                    id: "agent-events",
                    parent: Some("agent-coordinator"),
                    title: "Events",
                    role: "lead",
                    state: AgentState::Running,
                    mission: MISSION_LIVE,
                    ordinal: 1,
                    env: ENV_LOCAL,
                },
            );
            agent(
                tx,
                &AgentSeed {
                    id: "agent-client",
                    parent: Some("agent-coordinator"),
                    title: "Client",
                    role: "lead",
                    state: AgentState::Waiting,
                    mission: MISSION_LIVE,
                    ordinal: 2,
                    env: ENV_LOCAL,
                },
            );
            assert_eq!(
                tx.internal_ref().agents.get("agent-events"),
                Some(&AgentMeta {
                    mission_id: MISSION_LIVE.into(),
                    turn_id: "turn-events-01".into(),
                    turn_settled: false,
                    ordinal: 1,
                    ..Default::default()
                })
            );
            assert_eq!(
                tx.internal_ref().agents.get("agent-client"),
                Some(&AgentMeta {
                    mission_id: MISSION_LIVE.into(),
                    turn_id: "turn-client-01".into(),
                    turn_settled: true,
                    ordinal: 2,
                    ..Default::default()
                })
            );
            Ok(())
        })
        .expect("ledger")
        .expect("accepted");
    }
}
