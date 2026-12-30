//! Deterministic Atlas / Live courier tracking fixture: fixed IDs, a fixed clock and records seeded once.

use chrono::{DateTime, Duration, TimeZone, Utc};

use super::world::{AccountRec, AgentRec, FallbackState, MissionRec, NodeRec, World, rref, ts};
use crate::v1;

/// The one pasted code the demo host's sign-in page refuses; any other valid one signs in.
pub const REJECTED_SIGN_IN_CODE: &str = "4/wrong-code";
/// Where the demo host sends every sign-in that ends with a pasted code.
pub const SIGN_IN_URL: &str = "https://accounts.google.com/";

pub const ENV_LOCAL: &str = "env-local";
pub const ENV_STUDIO: &str = "env-studio";
pub const ENV_LAB: &str = "env-lab";
pub const ENV_HOME: &str = "env-home";
pub const ENV_BUILD: &str = "env-build";
pub const STREAM_EPOCH: &str = "epoch-atlas-1";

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
pub const COORDINATOR_DRAFT: &str = "Check the offline state too.";
pub const LIVE_COURIER_AGENT_COUNT: u64 = 126;
pub const VISIBLE_TREE_ROWS: u32 = 8;

pub const WAVE_01: &str = "wave-01";
pub const WAVE_02: &str = "wave-02";
pub const WAVE_03: &str = "wave-03";
pub const REQUEST_REFRESH: &str = "req-refresh-interval";
pub const REQUEST_SNAPSHOTS: &str = "req-map-snapshots";
pub const REQUEST_BEACON_CI: &str = "req-beacon-92-ci";

pub const NODE_POSITION_EVENT: &str = "node-position-event";
pub const NODE_MAP_VIEW: &str = "node-map-view";
pub const NODE_LOCATION_STREAM: &str = "node-location-stream";
pub const NODE_FALLBACK_MARKER: &str = "node-fallback-marker";
pub const NODE_MOBILE_BUNDLE: &str = "node-mobile-bundle";
pub const NODE_ROUTE_REPLAY: &str = "node-route-replay";
pub const NODE_REFRESH_INTERVAL: &str = "node-refresh-interval";
pub const MILESTONE_01: &str = "milestone-01";
pub const FINDING_STREAM_CONFLICT: &str = "finding-stream-conflict";
pub const FINDING_RETRY_MARKER: &str = "finding-retry-marker";
pub const FINDING_LABEL_PRECISION: &str = "finding-label-precision";
pub const FOLLOW_UP_RECONNECT_TIMER: &str = "finding-fu-reconnect-timer";
pub const FOLLOW_UP_REPLAY_TEST: &str = "finding-fu-replay-test";
pub const STREAM_RS: &str = "src/location/stream.rs";

pub const PR_248: &str = "pr-248";
pub const PR_193: &str = "pr-193";
pub const PR_251: &str = "pr-251";
pub const PR_92: &str = "pr-92";
pub const HEAD_248: &str = "b21a4dc";
pub const CHECK_REPLAY_KEEPS_MARKER: &str = "replay_keeps_marker";
pub const BEACON_FAILING_CHECK: &str = "export::tests::preserves_local_day";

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
pub const CAPABILITY_COLUMNS: [&str; 9] = [
    "tools",
    "mcp",
    "images",
    "plan",
    "resume",
    "subagents",
    "effort",
    "cost",
    "low_memory",
];

/// 10:47 on the demo day; all fixture times derive from this instant.
pub fn epoch_time() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 5, 10, 47, 0)
        .single()
        .expect("valid fixture time")
}

fn at(hour: u32, minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 5, hour, minute, 0)
        .single()
        .expect("valid fixture time")
}

pub(crate) fn route(
    environment_id: &str,
    harness: &str,
    model: &str,
    pool: &str,
    mode: v1::RouteExecutionMode,
) -> v1::RouteTarget {
    v1::RouteTarget {
        environment_id: environment_id.to_owned(),
        harness_key: harness.to_owned(),
        model_key: model.to_owned(),
        pool_key: pool.to_owned(),
        effort_key: None,
        execution_mode: Some(mode as i32),
    }
}

pub(crate) fn codex_route() -> v1::RouteTarget {
    route(
        ENV_LOCAL,
        HARNESS_CODEX,
        MODEL_GPT5,
        POOL_CODEX_ATLAS,
        v1::RouteExecutionMode::LocalExecution,
    )
}

pub(crate) fn claude_route() -> v1::RouteTarget {
    route(
        ENV_LOCAL,
        HARNESS_CLAUDE,
        MODEL_CLAUDE_OPUS,
        POOL_CLAUDE,
        v1::RouteExecutionMode::LocalExecution,
    )
}

struct AgentSeed<'a> {
    id: &'a str,
    parent: Option<&'a str>,
    title: &'a str,
    role: &'a str,
    state: v1::AgentState,
    mission: &'a str,
    ordinal: u64,
    environment: &'a str,
}

pub(crate) fn seed(world: &mut World) {
    world.env_id = ENV_LOCAL.to_owned();
    world.epoch = STREAM_EPOCH.to_owned();
    world.now = epoch_time();
    seed_environments(world);
    seed_projects_and_agents(world);
    seed_mission_records(world);
    seed_coordinator(world);
    seed_requests(world);
    seed_plan(world);
    super::pipelining::seed(world);
    seed_prs(world);
    seed_routing(world);
    seed_leases(world);
}

fn seed_environments(world: &mut World) {
    let envs = [
        (ENV_LOCAL, "This Mac", Some(0u32), None, 2u64),
        (ENV_STUDIO, "Studio", Some(4), None, 1),
        (ENV_LAB, "Lab box", Some(9), None, 0),
        (ENV_HOME, "Home server", Some(31), None, 0),
        (ENV_BUILD, "Build host", None, Some(at(9, 12)), 0),
    ];
    for (id, name, latency, stale, roots) in envs {
        world.environments.insert(
            id.to_owned(),
            v1::Environment {
                r#ref: Some(rref("environment", id, 1, id)),
                name: name.to_owned(),
                route_ref: Some(rref("route", &format!("route-{id}"), 1, id)),
                last_contact: ts(stale.unwrap_or(epoch_time())),
                latency_ms: latency,
                load_ref: Some(rref("load", &format!("load-{id}"), 1, id)),
                active_roots: roots,
                stale_since: stale.and_then(ts),
                ram_high_watermark_pct: None,
                idle_hibernate_secs: None,
            },
        );
    }
    let routes = [
        (
            ENV_LOCAL,
            v1::ConnectionRouteKind::Local,
            "unix:///run/akortd.sock",
            true,
        ),
        (
            ENV_STUDIO,
            v1::ConnectionRouteKind::Ssh,
            "ssh://studio.local",
            false,
        ),
        (
            ENV_STUDIO,
            v1::ConnectionRouteKind::Lan,
            "grpc://10.0.0.12:50051",
            true,
        ),
        (
            ENV_STUDIO,
            v1::ConnectionRouteKind::Tailscale,
            "grpc://studio.tail:50051",
            false,
        ),
        (
            ENV_STUDIO,
            v1::ConnectionRouteKind::SelfHostedRelay,
            "relay://relay.home/studio",
            false,
        ),
        (
            ENV_LAB,
            v1::ConnectionRouteKind::Lan,
            "grpc://10.0.0.40:50051",
            true,
        ),
        (
            ENV_HOME,
            v1::ConnectionRouteKind::Tailscale,
            "grpc://home.tail:50051",
            true,
        ),
        (
            ENV_BUILD,
            v1::ConnectionRouteKind::Ssh,
            "ssh://build.lan",
            true,
        ),
    ];
    for (index, (env, kind, address, preferred)) in routes.into_iter().enumerate() {
        let id = format!("route-{index:02}");
        world.routes.insert(
            id.clone(),
            v1::ConnectionRoute {
                r#ref: Some(rref("route", &id, 1, env)),
                environment_id: env.to_owned(),
                kind: Some(kind as i32),
                address: address.to_owned(),
                preferred,
                last_ok: ts(if env == ENV_BUILD {
                    at(9, 12)
                } else {
                    epoch_time()
                }),
                tls_spki_sha256: None,
                next_spki_sha256: None,
                public_risk_acknowledged: false,
                coordination_url: None,
            },
        );
    }
    for (id, label, platform) in [
        ("device-desktop", "MacBook Pro", "macos"),
        ("device-phone", "iPhone", "ios"),
        ("device-pixel", "Pixel", "android"),
    ] {
        world.devices.insert(
            id.to_owned(),
            v1::Device {
                r#ref: Some(rref("device", id, 1, ENV_LOCAL)),
                label: label.to_owned(),
                principal_id: "principal-owner".to_owned(),
                platform_key: platform.to_owned(),
                paired_at: ts(at(8, 0)),
                last_seen: ts(epoch_time()),
                revoked: false,
            },
        );
    }
}

fn seed_projects_and_agents(world: &mut World) {
    for (id, name, workspace) in [
        (PROJECT_ATLAS, "Atlas", "atlas-app+atlas-api"),
        (PROJECT_BEACON, "Beacon", "beacon"),
    ] {
        world.projects.insert(
            id.to_owned(),
            v1::Project {
                r#ref: Some(rref("projects", id, 1, ENV_LOCAL)),
                name: name.to_owned(),
                workspace_ref: Some(rref("workspace", workspace, 1, ENV_LOCAL)),
                created_at: ts(at(7, 30)),
                settings: None,
            },
        );
        world.labels.insert(id.to_owned(), name.to_owned());
    }

    use v1::AgentState::{Done, NeedsYou, Queued, Running, Waiting};
    let live = MISSION_LIVE;
    let named = [
        AgentSeed {
            id: AGENT_COORDINATOR,
            parent: None,
            title: "Coordinator",
            role: "coordinator",
            state: Waiting,
            mission: live,
            ordinal: 0,
            environment: ENV_LOCAL,
        },
        AgentSeed {
            id: AGENT_LOCATION_STREAM,
            parent: Some(AGENT_COORDINATOR),
            title: "Location stream",
            role: "lead",
            state: NeedsYou,
            mission: live,
            ordinal: 1,
            environment: ENV_LOCAL,
        },
        AgentSeed {
            id: AGENT_CLIENT,
            parent: Some(AGENT_COORDINATOR),
            title: "Client",
            role: "lead",
            state: Waiting,
            mission: live,
            ordinal: 2,
            environment: ENV_LOCAL,
        },
        AgentSeed {
            id: AGENT_PR_WATCH,
            parent: Some(AGENT_COORDINATOR),
            title: "PR watch",
            role: "watcher",
            state: Waiting,
            mission: live,
            ordinal: 3,
            environment: ENV_LOCAL,
        },
        AgentSeed {
            id: AGENT_EVENTS,
            parent: Some(AGENT_LOCATION_STREAM),
            title: "Events",
            role: "lead",
            state: Running,
            mission: live,
            ordinal: 1,
            environment: ENV_LOCAL,
        },
        AgentSeed {
            id: AGENT_MAP_VIEW,
            parent: Some(AGENT_CLIENT),
            title: "Map view",
            role: "lead",
            state: Running,
            mission: live,
            ordinal: 2,
            environment: ENV_LOCAL,
        },
        AgentSeed {
            id: AGENT_REPLAY_TESTS,
            parent: Some(AGENT_EVENTS),
            title: "Replay tests",
            role: "lead",
            state: Queued,
            mission: live,
            ordinal: 1,
            environment: ENV_STUDIO,
        },
        AgentSeed {
            id: AGENT_ROUTE_REPLAY,
            parent: Some(AGENT_MAP_VIEW),
            title: "Route replay",
            role: "reviewer",
            state: Done,
            mission: live,
            ordinal: 2,
            environment: ENV_LOCAL,
        },
        AgentSeed {
            id: AGENT_QUALITY,
            parent: Some(AGENT_COORDINATOR),
            title: "Quality",
            role: "lead",
            state: Running,
            mission: live,
            ordinal: 8,
            environment: ENV_LOCAL,
        },
        AgentSeed {
            id: "agent-geo-fence",
            parent: Some(AGENT_COORDINATOR),
            title: "Geo fence",
            role: "lead",
            state: Done,
            mission: live,
            ordinal: 9,
            environment: ENV_LOCAL,
        },
        AgentSeed {
            id: "agent-tile-cache",
            parent: Some(AGENT_COORDINATOR),
            title: "Tile cache",
            role: "lead",
            state: Done,
            mission: live,
            ordinal: 10,
            environment: ENV_STUDIO,
        },
        AgentSeed {
            id: "agent-ping-schema",
            parent: Some(AGENT_COORDINATOR),
            title: "Ping schema",
            role: "lead",
            state: Done,
            mission: live,
            ordinal: 11,
            environment: ENV_LOCAL,
        },
        AgentSeed {
            id: AGENT_OFFLINE_SUITE,
            parent: Some(AGENT_QUALITY),
            title: "Offline suite",
            role: "worker",
            state: Running,
            mission: live,
            ordinal: 3,
            environment: ENV_LOCAL,
        },
        AgentSeed {
            id: AGENT_ANDROID_TESTS,
            parent: Some(AGENT_OFFLINE_SUITE),
            title: "Android tests",
            role: "worker",
            state: Done,
            mission: live,
            ordinal: 3,
            environment: ENV_STUDIO,
        },
        AgentSeed {
            id: AGENT_IOS_TESTS,
            parent: Some(AGENT_OFFLINE_SUITE),
            title: "iOS tests",
            role: "worker",
            state: Running,
            mission: live,
            ordinal: 4,
            environment: ENV_LOCAL,
        },
        AgentSeed {
            id: "agent-sr-root",
            parent: None,
            title: "Search ranking",
            role: "coordinator",
            state: Waiting,
            mission: MISSION_SEARCH,
            ordinal: 0,
            environment: ENV_LOCAL,
        },
        AgentSeed {
            id: "agent-ai-root",
            parent: None,
            title: "Address import",
            role: "coordinator",
            state: Waiting,
            mission: MISSION_IMPORT,
            ordinal: 0,
            environment: ENV_LOCAL,
        },
        AgentSeed {
            id: "agent-ue-root",
            parent: None,
            title: "Usage export",
            role: "coordinator",
            state: Running,
            mission: MISSION_USAGE,
            ordinal: 0,
            environment: ENV_STUDIO,
        },
        AgentSeed {
            id: "agent-ue-csv",
            parent: Some("agent-ue-root"),
            title: "CSV writer",
            role: "lead",
            state: Running,
            mission: MISSION_USAGE,
            ordinal: 1,
            environment: ENV_STUDIO,
        },
        AgentSeed {
            id: "agent-ai-geocoder",
            parent: Some("agent-ai-root"),
            title: "Geocoder",
            role: "lead",
            state: Waiting,
            mission: MISSION_IMPORT,
            ordinal: 1,
            environment: ENV_LOCAL,
        },
        AgentSeed {
            id: "agent-ai-dedupe",
            parent: Some("agent-ai-root"),
            title: "Dedupe",
            role: "lead",
            state: Waiting,
            mission: MISSION_IMPORT,
            ordinal: 2,
            environment: ENV_LOCAL,
        },
    ];
    for seed in named {
        insert_agent(world, &seed);
    }
    for index in 1..=4u64 {
        let id = format!("agent-sr-{index}");
        insert_agent(
            world,
            &AgentSeed {
                id: &id,
                parent: Some("agent-sr-root"),
                title: &format!("Ranker {index}"),
                role: "lead",
                state: Running,
                mission: MISSION_SEARCH,
                ordinal: index,
                environment: ENV_LOCAL,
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
    for index in 1..=111u64 {
        let id = format!("agent-w{index:03}");
        let state = match index {
            1..=13 => Running,
            14..=16 => Waiting,
            _ => Done,
        };
        let parent = parents[(index as usize - 1) % parents.len()];
        insert_agent(
            world,
            &AgentSeed {
                id: &id,
                parent: Some(parent),
                title: &format!("Worker {index:03}"),
                role: "worker",
                state,
                mission: live,
                ordinal: 100 + index,
                environment: if index % 5 == 0 {
                    ENV_STUDIO
                } else {
                    ENV_LOCAL
                },
            },
        );
    }
    let child_counts: Vec<(String, u64)> = world
        .agents
        .keys()
        .map(|id| {
            let count = world
                .agents
                .values()
                .filter(|a| a.agent.parent_id.as_deref() == Some(id.as_str()))
                .count() as u64;
            (id.clone(), count)
        })
        .collect();
    for (id, count) in child_counts {
        if let Some(rec) = world.agents.get_mut(&id) {
            rec.agent.child_count = count;
        }
    }
}

/// Parents are seeded before children, so depth always follows the real `parent_id` chain.
fn insert_agent(world: &mut World, seed: &AgentSeed<'_>) {
    let depth = seed
        .parent
        .and_then(|parent| world.agents.get(parent))
        .map_or(0, |parent| parent.depth + 1);
    let thread_id = format!("thread-{}", seed.id.trim_start_matches("agent-"));
    let current_turn = format!("turn-{}-01", seed.id.trim_start_matches("agent-"));
    world.agents.insert(
        seed.id.to_owned(),
        AgentRec {
            agent: v1::Agent {
                r#ref: Some(rref("agent", seed.id, 1, ENV_LOCAL)),
                parent_id: seed.parent.map(str::to_owned),
                thread_id,
                title: seed.title.to_owned(),
                role_key: seed.role.to_owned(),
                state: Some(seed.state as i32),
                overlay: None,
                pin_ref: None,
                stage_ref: Some(rref(
                    "stage",
                    &format!("stage-{}-build", seed.mission),
                    1,
                    ENV_LOCAL,
                )),
                child_count: 0,
                wave_id: None,
                execution_environment_id: seed.environment.to_owned(),
            },
            mission_id: seed.mission.to_owned(),
            depth,
            ordinal: seed.ordinal,
            current_turn,
            recovery_paused: false,
            explicit_stop: false,
            turn_generation: 1,
            turn_settled: seed.state != v1::AgentState::Running,
            context_generation: 0,
        },
    );
}

fn seed_mission_records(world: &mut World) {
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
    for (id, project, root, title, env) in missions {
        world.missions.insert(
            id.to_owned(),
            MissionRec {
                mission: v1::Mission {
                    r#ref: Some(rref("mission", id, 1, ENV_LOCAL)),
                    project_id: project.to_owned(),
                    root_id: root.to_owned(),
                    title: title.to_owned(),
                    stage_ref: Some(rref("stage", &format!("stage-{id}-build"), 1, ENV_LOCAL)),
                    pause_phase: Some(v1::PausePhase::Live as i32),
                    counts: None,
                    request_count: 0,
                    stale_since: None,
                    archived: false,
                    title_locked_by_user: false,
                    last_title_regeneration_at_ms: 0,
                    target_folders: Vec::new(),
                },
                owner_epoch: 1,
                execution_environment_id: env.to_owned(),
                checkpoint: None,
            },
        );
        world.labels.insert(id.to_owned(), title.to_owned());
        world.recount_mission(id);
    }
    let names = ["Research", "Spec", "Build", "Review", "Verify", "Ship"];
    for (ordinal, name) in names.into_iter().enumerate() {
        let id = format!("stage-{MISSION_LIVE}-{}", name.to_lowercase());
        let (satisfied, required) = match name {
            "Research" | "Spec" => (3, 3),
            "Build" => (4, 6),
            _ => (0, 4),
        };
        world.stages.insert(
            id.clone(),
            v1::Stage {
                r#ref: Some(rref("stage", &id, 1, ENV_LOCAL)),
                parent_stage: None,
                owner: Some(rref("mission", MISSION_LIVE, 1, ENV_LOCAL)),
                ordinal: ordinal as u64,
                name: name.to_owned(),
                checks: Some(rref("stage_checks", &id, 1, ENV_LOCAL)),
                satisfied,
                required,
            },
        );
        world.labels.insert(id.clone(), format!("{name} stage"));
        for check in 0..required {
            let check_id = format!("{id}-check-{check}");
            world.checks.insert(
                check_id.clone(),
                v1::StageCheck {
                    r#ref: Some(rref("stage_check", &check_id, 1, ENV_LOCAL)),
                    stage_id: id.clone(),
                    ordinal: check,
                    name: format!("{name} check {}", check + 1),
                    satisfied: check < satisfied,
                    evidence_ref: None,
                    expected_kind: String::new(),
                    required: false,
                    verified_by: None,
                    waiver: None,
                },
            );
        }
    }
}

fn seed_coordinator(world: &mut World) {
    let waves = [
        (WAVE_01, 1u64, 3u64, 3u64, true),
        (WAVE_02, 2, 4, 4, true),
        (WAVE_03, 3, 4, 6, false),
    ];
    for (id, generation, finished, required, woke) in waves {
        world.waves.insert(
            id.to_owned(),
            v1::Wave {
                r#ref: Some(rref("wave", id, 1, ENV_LOCAL)),
                parent_id: AGENT_COORDINATOR.to_owned(),
                generation,
                rule: Some(v1::WaveRule::All as i32),
                members_ref: Some(rref("wave_members", id, 1, ENV_LOCAL)),
                finished_count: finished,
                required_count: required,
                wake_receipt: woke.then(|| v1::Receipt {
                    client_request_id: format!("wake-{id}"),
                    phase: Some(v1::ReceiptPhase::Completed as i32),
                    revision: 1,
                    ..Default::default()
                }),
                sealed: false,
                failure_policy: None,
            },
        );
    }
    let members = [
        (AGENT_ROUTE_REPLAY, true),
        ("agent-geo-fence", true),
        ("agent-tile-cache", true),
        ("agent-ping-schema", true),
        (AGENT_EVENTS, false),
        (AGENT_MAP_VIEW, false),
    ];
    for (agent_id, finished) in members {
        let id = format!("member-{WAVE_03}-{agent_id}");
        let state = world.agents.get(agent_id).and_then(|a| a.agent.state);
        world.wave_members.insert(
            id.clone(),
            v1::Member {
                r#ref: Some(rref("wave_member", &id, 1, ENV_LOCAL)),
                wave_id: WAVE_03.to_owned(),
                agent_id: agent_id.to_owned(),
                state,
                finished,
                result_ref: finished
                    .then(|| rref("result", &format!("result-{agent_id}"), 1, ENV_LOCAL)),
            },
        );
        if let Some(rec) = world.agents.get_mut(agent_id) {
            rec.agent.wave_id = Some(WAVE_03.to_owned());
        }
    }

    let mut ordinal = 0u64;
    let mut push = |world: &mut World, wave: &str, turn: u64, body: v1::transcript_item::Body| {
        ordinal += 1;
        let id = format!("ti-{ordinal:05}");
        let minutes = (ordinal as i64) / 2;
        world.transcript.insert(
            id.clone(),
            v1::TranscriptItem {
                r#ref: Some(rref("transcript_item", &id, 1, ENV_LOCAL)),
                thread_id: THREAD_COORDINATOR.to_owned(),
                turn_id: format!("turn-{turn:04}"),
                wave_id: wave.to_owned(),
                ordinal,
                occurred_at: ts(at(9, 0) + Duration::minutes(minutes)),
                body: Some(body),
                attachments: Vec::new(),
                citations: Vec::new(),
            },
        );
    };
    use v1::transcript_item::Body;
    let mut turn = 0u64;
    for (wave, turns, label) in [
        (WAVE_01, 38u64, "Location events"),
        (WAVE_02, 62, "Map prototype"),
    ] {
        for index in 1..=turns {
            turn += 1;
            push(
                world,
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
            );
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
        let rec = &world.agents[lead];
        let body = Body::Spawn(v1::SpawnNotice {
            child_agent_id: lead.to_owned(),
            role_key: rec.agent.role_key.clone(),
            title: rec.agent.title.clone(),
        });
        push(world, WAVE_03, turn, body);
    }
    push(
        world,
        WAVE_03,
        turn,
        Body::Text(v1::TextSegment {
            author_id: AGENT_COORDINATOR.to_owned(),
            text: "Wave 03 · Live updates · 4/6 leads done · Barrier armed".to_owned(),
            continuation_ref: None,
            author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerCoordinator as i32),
            author_label: Some("Coordinator".to_owned()),
        }),
    );
    if let Some(summary) = world.transcript.get_mut(&format!("ti-{ordinal:05}")) {
        summary.occurred_at = ts(at(10, 43));
    }
    if let Some(rec) = world.agents.get_mut(AGENT_COORDINATOR) {
        rec.current_turn = format!("turn-{turn:04}");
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
        world.transcript.insert(
            id.clone(),
            v1::TranscriptItem {
                r#ref: Some(rref("transcript_item", &id, 1, ENV_LOCAL)),
                thread_id: THREAD_MAP_VIEW.to_owned(),
                turn_id: turn_id.to_owned(),
                wave_id: WAVE_03.to_owned(),
                ordinal,
                occurred_at: ts(occurred_at),
                body: Some(body),
                attachments: Vec::new(),
                citations: Vec::new(),
            },
        );
    }
    for (id, label, turn_id, ord) in [
        (
            "marker-w01",
            "01 Location events · 38 turns",
            "turn-0001",
            1u64,
        ),
        ("marker-w02", "02 Map prototype · 62 turns", "turn-0039", 39),
        (
            "marker-w03",
            "Wave 03 · 4/6 leads done · Barrier armed",
            "turn-0101",
            101,
        ),
    ] {
        world.markers.insert(
            id.to_owned(),
            v1::Marker {
                r#ref: Some(rref("marker", id, 1, ENV_LOCAL)),
                thread_id: THREAD_COORDINATOR.to_owned(),
                turn_id: turn_id.to_owned(),
                ordinal: ord,
                label: label.to_owned(),
                occurred_at: ts(at(9, 0)),
            },
        );
    }
    for (id, order_key, text) in [
        ("queue-001", "a0", "Add a fallback marker test"),
        (
            "queue-002",
            "a1",
            "Summarize Wave 03 when the barrier wakes",
        ),
    ] {
        let body_id = format!("body-{id}");
        world
            .bodies
            .insert(body_id.clone(), text.as_bytes().to_vec());
        world.queue.insert(
            id.to_owned(),
            v1::QueueItem {
                r#ref: Some(rref("queue_item", id, 1, ENV_LOCAL)),
                thread_id: THREAD_COORDINATOR.to_owned(),
                order_key: order_key.to_owned(),
                message_ref: Some(rref("message", &body_id, 1, ENV_LOCAL)),
                origin_device: "device-desktop".to_owned(),
                held: false,
                claim_id: None,
                text_preview: text.to_owned(),
            },
        );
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
        world.todos.insert(
            id.clone(),
            v1::Todo {
                r#ref: Some(rref("todo", &id, 1, ENV_LOCAL)),
                agent_id: AGENT_COORDINATOR.to_owned(),
                ordinal: index as u64,
                title: title.to_owned(),
                state: Some(state as i32),
                reason: None,
                unblock_when: None,
            },
        );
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
        world.usage.insert(
            id.to_owned(),
            v1::UsageSample {
                r#ref: Some(rref("usage", id, 1, ENV_LOCAL)),
                event_id: event_id.to_owned(),
                account_key: account.to_owned(),
                agent_id: agent.to_owned(),
                model_key: model.to_owned(),
                input_tokens: input,
                output_tokens: output,
                cached_tokens: cached,
                cost_micros: Some(cost),
                occurred_at: ts(when),
                cache_write_5m_tokens: 0,
                cache_write_1h_tokens: 0,
                reasoning_tokens: 0,
                context_window_tokens: None,
                long_context_tier_hit: false,
                compaction_occurred: false,
                role_key: String::new(),
                is_coordinator: false,
                root_model_cost_micros: None,
            },
        );
    }
    for (id, media, size) in [
        ("artifact-replay-log", "text/plain", 48_211u64),
        ("artifact-map-capture", "image/png", 812_004),
    ] {
        world.artifacts.insert(
            id.to_owned(),
            v1::Artifact {
                r#ref: Some(rref("artifact", id, 1, ENV_LOCAL)),
                source_revision: HEAD_248.to_owned(),
                digest: format!("fnv1a64:{id}"),
                media_type: media.to_owned(),
                size_bytes: size,
                author_id: AGENT_MAP_VIEW.to_owned(),
            },
        );
    }
    world.tree_milestones.insert(
        "tree-milestone-01".to_owned(),
        v1::Milestone {
            r#ref: Some(rref("milestone", "tree-milestone-01", 1, ENV_LOCAL)),
            root_agent_id: AGENT_COORDINATOR.to_owned(),
            title: "01 Location events".to_owned(),
            folded_count: 38,
            evidence_ref: Some(rref("evidence", "evidence-w01", 1, ENV_LOCAL)),
            folded_at: ts(at(9, 40)),
        },
    );
    world.tree_milestones.insert(
        "tree-milestone-02".to_owned(),
        v1::Milestone {
            r#ref: Some(rref("milestone", "tree-milestone-02", 1, ENV_LOCAL)),
            root_agent_id: AGENT_COORDINATOR.to_owned(),
            title: "02 Map prototype".to_owned(),
            folded_count: 62,
            evidence_ref: Some(rref("evidence", "evidence-w02", 1, ENV_LOCAL)),
            folded_at: ts(at(10, 20)),
        },
    );
    world.watchers.insert(
        "watcher-prs".to_owned(),
        v1::Watcher {
            r#ref: Some(rref("watcher", "watcher-prs", 1, ENV_LOCAL)),
            rule_ref: Some(rref("watch_rule", "rule-3-prs-every-30m", 1, ENV_LOCAL)),
            root_id: AGENT_PR_WATCH.to_owned(),
            enabled: true,
            last_run_at: ts(at(10, 30)),
            generation: 0,
        },
    );
    world.labels.insert(
        "watcher-prs".to_owned(),
        "PR watch · 3 PRs · every 30m · next 11:00".to_owned(),
    );
    for (id, start) in [("watch-run-1", at(10, 0)), ("watch-run-2", at(10, 30))] {
        world.watcher_runs.insert(
            id.to_owned(),
            v1::WatcherRun {
                r#ref: Some(rref("watcher_run", id, 1, ENV_LOCAL)),
                watcher_id: "watcher-prs".to_owned(),
                started_at: ts(start),
                finished_at: ts(start + Duration::seconds(2)),
                outcome: Some(v1::WatcherRunOutcome::Quiet as i32),
                result_ref: None,
                watcher_generation: 0,
                trigger_key: String::new(),
            },
        );
    }
    for (id, agent, pid, label) in [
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
        world.processes.insert(
            id.to_owned(),
            v1::OwnedProcess {
                r#ref: Some(rref("process", id, 1, ENV_LOCAL)),
                environment_id: ENV_LOCAL.to_owned(),
                agent_id: agent.to_owned(),
                pid,
                start_identity: format!("{pid}@boot-1"),
                command_label: label.to_owned(),
                started_at: ts(at(10, 40)),
            },
        );
        world.logs.insert(
            format!("{id}-log-0"),
            v1::LogChunk {
                r#ref: Some(rref("log", &format!("{id}-log-0"), 1, ENV_LOCAL)),
                process_id: id.to_owned(),
                ordinal: 0,
                data: format!("$ {label}\n").into_bytes(),
                captured_at: ts(at(10, 40)),
                owner_epoch: 0,
                dispatch_fence: 0,
            },
        );
    }
}

fn seed_requests(world: &mut World) {
    world.requests.insert(
        REQUEST_REFRESH.to_owned(),
        v1::OwnerRequest {
            r#ref: Some(rref("owner_request", REQUEST_REFRESH, 1, ENV_LOCAL)),
            source_id: AGENT_LOCATION_STREAM.to_owned(),
            origin: Some(v1::RequestOrigin::OwnerEscalation as i32),
            route_ref: Some(rref("environment", ENV_LOCAL, 1, ENV_LOCAL)),
            blocking: true,
            created_at: ts(at(10, 44)),
            body: Some(v1::owner_request::Body::Decision(v1::DecisionBody {
                question: "How often should we refresh the map?".to_owned(),
                options: vec![
                    v1::DecisionOption {
                        option_key: "every-5s".to_owned(),
                        label: "Every 5s".to_owned(),
                        recommended: true,
                    },
                    v1::DecisionOption {
                        option_key: "every-15s".to_owned(),
                        label: "Every 15s".to_owned(),
                        recommended: false,
                    },
                ],
            })),
            resolution: None,
            source_mission_id: Some(MISSION_LIVE.to_owned()),
            source_mission_title: Some("Live courier tracking".to_owned()),
            source_agent_title: Some("Location stream".to_owned()),
            source_agent_role: Some("lead".to_owned()),
        },
    );
    world.requests.insert(
        REQUEST_SNAPSHOTS.to_owned(),
        v1::OwnerRequest {
            r#ref: Some(rref("owner_request", REQUEST_SNAPSHOTS, 1, ENV_LOCAL)),
            source_id: AGENT_REPLAY_TESTS.to_owned(),
            origin: Some(v1::RequestOrigin::DirectOwner as i32),
            route_ref: Some(rref("environment", ENV_STUDIO, 1, ENV_STUDIO)),
            blocking: false,
            created_at: ts(at(10, 46)),
            body: Some(v1::owner_request::Body::Approval(v1::ApprovalBody {
                kind: Some(v1::ApprovalKind::Tool as i32),
                summary: "Allow map snapshots?".to_owned(),
                detail_ref: Some(rref("tool_call", "tool-map-snapshot", 1, ENV_STUDIO)),
                command_preview: Some(
                    "akort-tool map.snapshot --viewport active --format png".to_owned(),
                ),
                payload_preview: Some(
                    "{\"lane\":\"node-map-view\",\"include_cluster_bounds\":true}".to_owned(),
                ),
            })),
            resolution: None,
            source_mission_id: Some(MISSION_LIVE.to_owned()),
            source_mission_title: Some("Live courier tracking".to_owned()),
            source_agent_title: Some("Replay tests".to_owned()),
            source_agent_role: Some("lead".to_owned()),
        },
    );
    world.labels.insert(
        REQUEST_REFRESH.to_owned(),
        "How often should we refresh the map?".to_owned(),
    );
    world.labels.insert(
        REQUEST_SNAPSHOTS.to_owned(),
        "Allow map snapshots?".to_owned(),
    );
    world.recount_mission(MISSION_LIVE);
}

/// The daemon fixture seeds every check via `observe_check_with` stamped at the epoch, running ones included.
fn seed_check(
    world: &mut World,
    pr_id: &str,
    name: &str,
    head: &str,
    status: v1::CheckStatus,
    log: &str,
) {
    world.observe_check_with(pr_id, name, head, status, log, ts(epoch_time()));
}

fn node(
    id: &str,
    kind: v1::PlanNodeKind,
    revision: u64,
    owner: &str,
    ordinal: u64,
    title: &str,
) -> NodeRec {
    NodeRec {
        node: v1::PlanNode {
            id: id.to_owned(),
            revision,
            kind: Some(kind as i32),
            structural_revision: 4,
            review_generation: 1,
            owner: owner.to_owned(),
            owned_files_ref: Some(rref("owned_files", id, 1, ENV_LOCAL)),
            worktree_ref: Some(rref("worktree", &format!("wt-{id}"), 1, ENV_LOCAL)),
            exclusive_resource: None,
            reviewed_sha: None,
            verdict: None,
            review_count: 0,
            review_slot_id: None,
            gate_ref: Some(rref("lane_gate", id, 1, ENV_LOCAL)),
            title: Some(title.to_owned()),
            evidence_revision: 0,
            ownership_version: if matches!(id, NODE_MAP_VIEW | NODE_LOCATION_STREAM) {
                3
            } else {
                0
            },
            requires_pr: None,
        },
        mission_id: MISSION_LIVE.to_owned(),
        repo_id: "atlas-app".to_owned(),
        ordinal,
        title: title.to_owned(),
        done: false,
        launched: false,
        lease_holder: false,
        unsettled_effect: false,
    }
}

type FindingSeed = (
    &'static str,
    &'static str,
    Option<v1::Severity>,
    Option<v1::FollowUpKind>,
    v1::FindingState,
    Option<v1::TriageDisposition>,
    &'static str,
);

fn seed_plan(world: &mut World) {
    use v1::PlanNodeKind::{Build, Decision, Hotfix, Lane, Review, Seam};
    let mut position = node(
        NODE_POSITION_EVENT,
        Seam,
        3,
        AGENT_EVENTS,
        1,
        "Position event",
    );
    position.node.verdict = Some(v1::Verdict::Approve as i32);
    position.node.reviewed_sha = Some("9f1c2e0".to_owned());
    position.node.review_count = 1;
    position.done = true;
    let mut map_view = node(NODE_MAP_VIEW, Lane, 7, AGENT_MAP_VIEW, 2, "Map view");
    map_view.node.verdict = Some(v1::Verdict::Approve as i32);
    map_view.node.reviewed_sha = Some(HEAD_248.to_owned());
    map_view.node.review_count = 2;
    map_view.node.review_generation = 2;
    map_view.node.review_slot_id = Some("slot-route-replay".to_owned());
    let location = node(
        NODE_LOCATION_STREAM,
        Lane,
        5,
        AGENT_LOCATION_STREAM,
        3,
        "Location stream",
    );
    let fallback = node(
        NODE_FALLBACK_MARKER,
        Hotfix,
        2,
        AGENT_CLIENT,
        4,
        "Fallback marker",
    );
    let mut bundle = node(
        NODE_MOBILE_BUNDLE,
        Build,
        4,
        AGENT_QUALITY,
        5,
        "Mobile bundle",
    );
    bundle.node.exclusive_resource = Some("ios-01".to_owned());
    bundle.lease_holder = true;
    let mut review = node(
        NODE_ROUTE_REPLAY,
        Review,
        6,
        AGENT_ROUTE_REPLAY,
        6,
        "Route replay",
    );
    review.node.verdict = Some(v1::Verdict::Approve as i32);
    review.node.reviewed_sha = Some(HEAD_248.to_owned());
    review.node.review_count = 2;
    review.node.review_slot_id = Some("slot-route-replay".to_owned());
    review.done = true;
    let decision = node(
        NODE_REFRESH_INTERVAL,
        Decision,
        1,
        AGENT_LOCATION_STREAM,
        7,
        "Refresh interval",
    );
    for rec in [
        position, map_view, location, fallback, bundle, review, decision,
    ] {
        world.labels.insert(rec.node.id.clone(), rec.title.clone());
        world.nodes.insert(rec.node.id.clone(), rec);
    }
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
        world.edges.insert(
            id.clone(),
            v1::Edge {
                r#ref: Some(rref("edge", &id, 1, ENV_LOCAL)),
                prerequisite_id: from.to_owned(),
                dependent_id: to.to_owned(),
                required_output: output.to_owned(),
            },
        );
    }
    world.deltas.insert(
        "delta-04".to_owned(),
        v1::StructuralChange {
            r#ref: Some(rref("structural_change", "delta-04", 1, ENV_LOCAL)),
            structural_revision: 4,
            kind: Some(v1::StructuralChangeKind::NodeAdded as i32),
            subject: Some(rref("plan_node", NODE_FALLBACK_MARKER, 1, ENV_LOCAL)),
            before_ref: None,
            after_ref: Some(rref("plan_node", NODE_FALLBACK_MARKER, 2, ENV_LOCAL)),
        },
    );
    world.plan_milestones.insert(
        MILESTONE_01.to_owned(),
        v1::MilestoneSummary {
            r#ref: Some(rref("milestone", MILESTONE_01, 1, ENV_LOCAL)),
            title: "Milestone 01".to_owned(),
            boundary_node_id: NODE_POSITION_EVENT.to_owned(),
            archived_count: 18,
            live_blocker_count: 0,
            evidence_ref: Some(rref("evidence", "evidence-milestone-01", 1, ENV_LOCAL)),
            compacted_at: ts(at(9, 50)),
        },
    );
    for index in 1..=18u64 {
        let id = format!("archived-01-{index:02}");
        world.archived.insert(
            id.clone(),
            v1::ArchivedNode {
                r#ref: Some(rref("archived_node", &id, 1, ENV_LOCAL)),
                milestone_id: MILESTONE_01.to_owned(),
                node_id: format!("node-m01-{index:02}"),
                range_ordinal: index,
                final_revision: 3,
                kind: Some(if index % 3 == 0 { Review } else { Lane } as i32),
                reviewed_sha: format!("{:07x}", 0x51_0000 + index),
                evidence_ref: Some(rref(
                    "evidence",
                    &format!("evidence-m01-{index:02}"),
                    1,
                    ENV_LOCAL,
                )),
            },
        );
    }
    for (id, path, holder) in [
        ("lock-stream", STREAM_RS, NODE_LOCATION_STREAM),
        ("lock-map", "src/delivery/map.rs", NODE_MAP_VIEW),
    ] {
        world.file_locks.insert(
            id.to_owned(),
            v1::FileLock {
                r#ref: Some(rref("file_lock", id, 1, ENV_LOCAL)),
                repo_id: "atlas-app".to_owned(),
                canonical_path: path.to_owned(),
                holder_lane_id: holder.to_owned(),
                ownership_version: 3,
                grant_ref: Some(rref("grant", &format!("grant-{id}"), 1, ENV_LOCAL)),
                acquired_at: ts(at(10, 5)),
            },
        );
    }
    for (index, (name, publisher)) in [
        ("PositionEvent", NODE_POSITION_EVENT),
        ("LocationStream", NODE_LOCATION_STREAM),
        ("MapMarker", NODE_MAP_VIEW),
        ("ReplayBatch", NODE_ROUTE_REPLAY),
        ("RefreshPolicy", NODE_REFRESH_INTERVAL),
        ("FallbackMarker", NODE_FALLBACK_MARKER),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("contract-c{}", index + 1);
        world.contracts.insert(
            id.clone(),
            v1::Contract {
                r#ref: Some(rref("contract", &id, 1, ENV_LOCAL)),
                name: format!("C{} {name}", index + 1),
                signature_ref: Some(rref("signature", &format!("sig-{name}"), 1, ENV_LOCAL)),
                publisher_node_id: publisher.to_owned(),
                version: 0,
                mission_id: String::new(),
            },
        );
    }
    use v1::{FindingState, Severity, TriageDisposition};
    let findings: [FindingSeed; 5] = [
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
            Some(v1::FollowUpKind::CorrectnessEdge),
            FindingState::Open,
            None,
            "Guard reconnect timer against double-schedule on rapid flap",
        ),
        (
            FOLLOW_UP_REPLAY_TEST,
            NODE_MAP_VIEW,
            None,
            Some(v1::FollowUpKind::TestGap),
            FindingState::Open,
            None,
            "Add replay test for out-of-order GPS batch after reconnect",
        ),
    ];
    for (id, lane, severity, kind, state, disposition, summary) in findings {
        world.findings.insert(
            id.to_owned(),
            v1::Finding {
                r#ref: Some(rref("finding", id, 1, ENV_LOCAL)),
                lane_id: lane.to_owned(),
                review_id: "review-248-2".to_owned(),
                reviewed_sha: HEAD_248.to_owned(),
                kind: kind.map(|k| k as i32),
                summary: summary.to_owned(),
                evidence_ref: Some(rref("evidence", &format!("evidence-{id}"), 1, ENV_LOCAL)),
                severity: severity.map(|s| s as i32),
                state: Some(state as i32),
                disposition: disposition.map(|d| d as i32),
                actor_id: disposition.map(|_| "principal-owner".to_owned()),
                reason: (disposition == Some(TriageDisposition::Deferred))
                    .then(|| "after launch".to_owned()),
                revisit_when: None,
                prerequisite: None,
                source_lane_id: String::new(),
                anchors: vec![],
                code_kind: None,
                silent_false_pass: false,
            },
        );
    }
}

fn seed_prs(world: &mut World) {
    let prs = [
        (
            PR_248,
            "atlas-app",
            248u64,
            NODE_MAP_VIEW,
            "feat/live-map",
            HEAD_248,
            0u64,
            "#248 Live courier tracking",
        ),
        (
            PR_193,
            "atlas-app",
            193,
            NODE_LOCATION_STREAM,
            "feat/map-tiles",
            "4e7a913",
            1,
            "#193 Map tiles",
        ),
        (
            PR_251,
            "atlas-app",
            251,
            NODE_FALLBACK_MARKER,
            "feat/offline-banner",
            "c0ffee1",
            0,
            "#251 Offline banner",
        ),
        (
            PR_92,
            "beacon",
            92,
            "",
            "fix/export-day",
            "7d3e5a2",
            0,
            "#92 Usage export day boundary",
        ),
    ];
    for (id, repo, number, lane, branch, head, unresolved, label) in prs {
        world.prs.insert(
            id.to_owned(),
            v1::PullRequest {
                r#ref: Some(rref("pull_request", id, 1, ENV_LOCAL)),
                forge_key: "github".to_owned(),
                repo_id: repo.to_owned(),
                number,
                lane_id: lane.to_owned(),
                base: "main".to_owned(),
                branch: branch.to_owned(),
                head_sha: head.to_owned(),
                checks_ref: Some(rref("pr_checks", id, 1, ENV_LOCAL)),
                unresolved_count: unresolved,
                queue_state: Some(v1::MergeQueueState::NotQueued as i32),
                gate_ref: (!lane.is_empty()).then(|| rref("lane_gate", lane, 1, ENV_LOCAL)),
                ..Default::default()
            },
        );
        world.labels.insert(id.to_owned(), label.to_owned());
    }
    let checks_248 = [
        "build",
        "clippy",
        "fmt",
        "unit",
        "integration",
        CHECK_REPLAY_KEEPS_MARKER,
        "android",
        "ios",
    ];
    for name in checks_248 {
        let failing = name == CHECK_REPLAY_KEEPS_MARKER;
        seed_check(
            world,
            PR_248,
            name,
            HEAD_248,
            if failing {
                v1::CheckStatus::Failure
            } else {
                v1::CheckStatus::Success
            },
            if failing { "tests/replay.rs:184" } else { "" },
        );
    }
    for name in ["build", "unit"] {
        seed_check(world, PR_193, name, "4e7a913", v1::CheckStatus::Success, "");
        seed_check(world, PR_251, name, "c0ffee1", v1::CheckStatus::Success, "");
    }
    seed_check(
        world,
        PR_92,
        "build",
        "7d3e5a2",
        v1::CheckStatus::Success,
        "",
    );
    seed_check(
        world,
        PR_92,
        BEACON_FAILING_CHECK,
        "7d3e5a2",
        v1::CheckStatus::Running,
        "",
    );

    for (id, path, change, additions, deletions, hunks) in [
        (
            "change-248-map",
            "src/delivery/map.rs",
            v1::FileChangeKind::Modified,
            14u64,
            3u64,
            1u64,
        ),
        (
            "change-248-replay",
            "tests/replay.rs",
            v1::FileChangeKind::Modified,
            41,
            0,
            1,
        ),
    ] {
        world.changes.insert(
            id.to_owned(),
            v1::ChangedFile {
                r#ref: Some(rref("changed_file", id, 1, ENV_LOCAL)),
                pr_id: PR_248.to_owned(),
                path: path.to_owned(),
                old_path: None,
                change: Some(change as i32),
                additions,
                deletions,
                hunk_count: hunks,
            },
        );
    }
    for (id, file, old_start, new_start, new_lines) in [
        ("hunk-248-map-1", "change-248-map", 84u32, 87u32, 3u32),
        ("hunk-248-replay-1", "change-248-replay", 170, 170, 41),
    ] {
        world.hunks.insert(
            id.to_owned(),
            v1::Hunk {
                r#ref: Some(rref("hunk", id, 1, ENV_LOCAL)),
                file_id: file.to_owned(),
                ordinal: 0,
                old_start,
                old_lines: 3,
                new_start,
                new_lines,
                body_ref: Some(rref("hunk_body", id, 1, ENV_LOCAL)),
            },
        );
    }
    let quote = |path: &str, start: u32, end: u32| v1::CodeQuote {
        repo_id: "atlas-app".to_owned(),
        sha: HEAD_248.to_owned(),
        path: path.to_owned(),
        start_line: start,
        end_line: end,
        excerpt_ref: Some(rref(
            "excerpt",
            &format!("{path}:{start}-{end}"),
            1,
            ENV_LOCAL,
        )),
    };
    for (index, (title, summary, q)) in [
        (
            "Marker smoothing",
            "Map view keeps the last marker across reconnects.",
            quote("src/delivery/map.rs", 87, 89),
        ),
        (
            "Replay coverage",
            "replay_keeps_marker exercises the reconnect path.",
            quote("tests/replay.rs", 184, 184),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("guide-248-{index}");
        world.guide.insert(
            id.clone(),
            v1::GuideEntry {
                r#ref: Some(rref("guide_entry", &id, 1, ENV_LOCAL)),
                pr_id: PR_248.to_owned(),
                ordinal: index as u64,
                title: title.to_owned(),
                summary: summary.to_owned(),
                quote: Some(q),
                red_before_green: None,
            },
        );
    }
    for (id, pr, resolved, q) in [
        (
            "thread-248-1",
            PR_248,
            true,
            quote("src/delivery/map.rs", 87, 89),
        ),
        (
            "thread-193-1",
            PR_193,
            false,
            quote("src/tiles/cache.rs", 12, 20),
        ),
    ] {
        world.threads.insert(
            id.to_owned(),
            v1::ReviewThread {
                r#ref: Some(rref("review_thread", id, 1, ENV_LOCAL)),
                pr_id: pr.to_owned(),
                quote: Some(q),
                resolved,
                comment_count: 2,
                comments_ref: Some(rref("comments", id, 1, ENV_LOCAL)),
            },
        );
    }
}

fn seed_routing(world: &mut World) {
    use v1::HarnessConnection::{Available, Connected, Disabled};
    let mut harnesses: Vec<(String, String, &str, v1::HarnessConnection, bool)> = vec![
        (
            HARNESS_CLAUDE.into(),
            "Claude".into(),
            "claude",
            Connected,
            true,
        ),
        (
            HARNESS_ANTIGRAVITY.into(),
            "Antigravity".into(),
            "antigravity",
            Connected,
            true,
        ),
        (
            HARNESS_OPENCODE.into(),
            "OpenCode".into(),
            "opencode",
            Connected,
            true,
        ),
        (
            HARNESS_CODEX.into(),
            "Codex".into(),
            "codex",
            Connected,
            true,
        ),
        (
            "lab-runner".into(),
            "Lab runner".into(),
            "acp",
            Connected,
            true,
        ),
        ("docs-bot".into(), "Docs bot".into(), "acp", Connected, true),
        (
            HARNESS_LOCAL_V1.into(),
            "Local /v1 (vLLM · Studio)".into(),
            "local-v1",
            Connected,
            true,
        ),
        ("cursor".into(), "Cursor".into(), "cursor", Available, false),
        ("grok".into(), "Grok".into(), "grok", Available, false),
        ("kiro".into(), "Kiro".into(), "kiro", Available, false),
        (
            "muse-code".into(),
            "Muse Code".into(),
            "muse-code",
            Available,
            false,
        ),
    ];
    for index in 1..=5 {
        harnesses.push((
            format!("sample-{index:02}"),
            format!("Sample adapter {index:02}"),
            "generic",
            Available,
            false,
        ));
    }
    harnesses.push(("pi".into(), "Pi".into(), "pi", Disabled, false));
    for (key, label, adapter, connection, verified) in harnesses {
        world.harnesses.insert(
            key.clone(),
            v1::Harness {
                r#ref: Some(rref("harness", &key, 1, ENV_LOCAL)),
                harness_key: key.clone(),
                label: label.clone(),
                adapter_key: adapter.to_owned(),
                connection: Some(connection as i32),
                handshake_verified: verified,
                permission_reviewed: verified,
                model_count: 0,
                account_count: 0,
            },
        );
        world.labels.insert(format!("harness:{key}"), label);
        use v1::CapabilitySupport::{Partial, Supported, Unavailable, Unknown};
        let matrix: [v1::CapabilitySupport; 9] = match (connection, adapter) {
            (Connected, "claude") => [
                Supported,
                Supported,
                Supported,
                Supported,
                Supported,
                Supported,
                Supported,
                Supported,
                Unavailable,
            ],
            (Connected, "antigravity") => [
                Supported, Supported, Supported, Supported, Partial, Supported, Supported, Partial,
                Supported,
            ],
            (Connected, "opencode") => [
                Supported, Supported, Partial, Supported, Supported, Partial, Partial, Partial,
                Supported,
            ],
            (Connected, "codex") => [
                Supported, Supported, Supported, Supported, Supported, Supported, Supported,
                Supported, Supported,
            ],
            (Connected, "local-v1") => [
                Supported,
                Supported,
                Partial,
                Partial,
                Partial,
                Supported,
                Unavailable,
                Partial,
                Supported,
            ],
            (Connected, "acp") => [
                Supported, Partial, Unknown, Partial, Partial, Unknown, Unknown, Unknown, Partial,
            ],
            (Connected, _) => [Unknown; 9],
            _ => [Unavailable; 9],
        };
        for (column, support) in CAPABILITY_COLUMNS.iter().zip(matrix) {
            let reason = if connection != Connected {
                "harness_not_connected".to_owned()
            } else if *column == "low_memory" {
                match adapter {
                    "claude" => {
                        "Spawns one Bun/Node CLI process per active agent (~350–800 MB each); cannot multiplex sessions in one process.".to_owned()
                    }
                    "codex" => {
                        "Single shared codex app-server multiplexes concurrent threads in one process.".to_owned()
                    }
                    "opencode" => {
                        "Single shared opencode serve daemon serves unlimited concurrent sessions.".to_owned()
                    }
                    "antigravity" => {
                        "Single shared ACP server per account multiplexes concurrent sessions.".to_owned()
                    }
                    "local-v1" => {
                        "Direct Rust HTTP streaming (~1 MB/agent in akortd; zero per-agent CLI subprocess).".to_owned()
                    }
                    "acp" => {
                        "Depends on whether the custom ACP binary multiplexes sessions.".to_owned()
                    }
                    _ => String::new(),
                }
            } else {
                String::new()
            };
            world.capabilities.insert(
                (key.clone(), (*column).to_owned()),
                v1::Capability {
                    key: (*column).to_owned(),
                    support: Some(support as i32),
                    reason,
                    effective_at: ts(at(8, 0)),
                    revision: 1,
                },
            );
        }
    }
    for (harness, model, label, host) in [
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
        let id = format!("{harness}/{model}");
        world.models.insert(
            id.clone(),
            v1::Model {
                r#ref: Some(rref("model", &id, 1, host)),
                harness_key: harness.to_owned(),
                model_key: model.to_owned(),
                label: label.to_owned(),
                host_environment_id: host.to_owned(),
                discovered_at: ts(at(8, 0)),
            },
        );
        world.labels.insert(format!("model:{id}"), label.to_owned());
        if let Some(h) = world.harnesses.get_mut(harness) {
            h.model_count += 1;
        }
    }
    for (pool, harness, label) in [
        (POOL_CLAUDE, HARNESS_CLAUDE, "Claude"),
        (POOL_CODEX_ATLAS, HARNESS_CODEX, "Codex Atlas"),
        (POOL_ANTIGRAVITY, HARNESS_ANTIGRAVITY, "Antigravity Main"),
        (POOL_STUDIO_GPU, HARNESS_LOCAL_V1, "Studio GPU"),
    ] {
        world.pools.insert(
            pool.to_owned(),
            v1::Pool {
                r#ref: Some(rref("pool", pool, 1, ENV_LOCAL)),
                pool_key: pool.to_owned(),
                harness_key: harness.to_owned(),
                label: label.to_owned(),
                account_count: 0,
            },
        );
        world
            .labels
            .insert(format!("pool:{pool}"), label.to_owned());
    }
    use v1::AccountLifecycleStatus::{AccountStatusActive, AccountStatusCooldown};
    let accounts = [
        (
            ACCOUNT_CLAUDE_TEAM,
            HARNESS_CLAUDE,
            POOL_CLAUDE,
            "Team",
            AccountStatusActive,
            None,
            None,
            None,
        ),
        (
            ACCOUNT_CLAUDE_MAX,
            HARNESS_CLAUDE,
            POOL_CLAUDE,
            "Max",
            AccountStatusActive,
            None,
            None,
            None,
        ),
        (
            ACCOUNT_NORTH,
            HARNESS_CODEX,
            POOL_CODEX_ATLAS,
            "North",
            AccountStatusActive,
            None,
            None,
            None,
        ),
        (
            ACCOUNT_CODEX_TEAM,
            HARNESS_CODEX,
            POOL_CODEX_ATLAS,
            "Team",
            AccountStatusActive,
            None,
            None,
            None,
        ),
        (
            ACCOUNT_CODEX_STUDIO,
            HARNESS_CODEX,
            POOL_CODEX_ATLAS,
            "Studio",
            AccountStatusCooldown,
            Some(at(13, 12)),
            None,
            None,
        ),
        (
            ACCOUNT_ANTIGRAVITY_MAIN,
            HARNESS_ANTIGRAVITY,
            POOL_ANTIGRAVITY,
            "Main",
            AccountStatusActive,
            None,
            None,
            None,
        ),
        (
            ACCOUNT_STUDIO_GPU,
            HARNESS_LOCAL_V1,
            POOL_STUDIO_GPU,
            "Studio GPU",
            AccountStatusActive,
            None,
            Some((3u64, 4u64)),
            Some(0.89),
        ),
    ];
    for (key, harness, pool, label, status, resets, slots, cache) in accounts {
        world.accounts.insert(
            key.to_owned(),
            AccountRec {
                account: v1::Account {
                    r#ref: Some(rref("account", key, 1, ENV_LOCAL)),
                    harness_key: harness.to_owned(),
                    label: label.to_owned(),
                    health: Some(v1::AccountHealth::Healthy as i32),
                    resets_at: resets.and_then(ts),
                    slots_used: slots.map(|s| s.0),
                    slots_total: slots.map(|s| s.1),
                    cache_rate: cache,
                    measured_at: ts(epoch_time()),
                    quotas_ref: Some(rref("quotas", key, 1, ENV_LOCAL)),
                    status: Some(status as i32),
                    pending_status: None,
                },
                pool_key: pool.to_owned(),
                outage_since: None,
                fatal: false,
            },
        );
        world
            .labels
            .insert(format!("account:{key}"), format!("{label} · {pool}"));
        if let Some(p) = world.pools.get_mut(pool) {
            p.account_count += 1;
        }
        if let Some(h) = world.harnesses.get_mut(harness) {
            h.account_count += 1;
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
        world.quotas.insert(
            id.clone(),
            v1::QuotaWindow {
                r#ref: Some(rref("quota", &id, 1, ENV_LOCAL)),
                account_key: key.to_owned(),
                window_key: "five_hour".to_owned(),
                used_fraction: used,
                resets_at: ts(resets),
                measured_at: ts(epoch_time()),
            },
        );
    }

    let north_agents = [
        AGENT_MAP_VIEW,
        AGENT_EVENTS,
        "agent-w001",
        "agent-w002",
        "agent-w003",
        "agent-w004",
        "agent-w005",
        "agent-w006",
    ];
    let team_agents = [
        AGENT_QUALITY,
        AGENT_OFFLINE_SUITE,
        AGENT_ANDROID_TESTS,
        "agent-w007",
        "agent-w008",
        "agent-w009",
    ];
    for agent in north_agents {
        let generation = if agent == AGENT_MAP_VIEW { 2 } else { 1 };
        world.seed_pin(agent, codex_route(), ACCOUNT_NORTH, generation);
        if agent == AGENT_MAP_VIEW
            && let Some(rec) = world.agents.get_mut(agent)
        {
            rec.turn_settled = true;
        }
    }
    for agent in team_agents {
        world.seed_pin(agent, codex_route(), ACCOUNT_CODEX_TEAM, 1);
    }
    for agent in [AGENT_COORDINATOR, AGENT_LOCATION_STREAM] {
        world.seed_pin(agent, claude_route(), ACCOUNT_CLAUDE_TEAM, 1);
    }
    world.fallback.insert(
        AGENT_MAP_VIEW.to_owned(),
        FallbackState {
            policy_id: POLICY_CODEX_POOL.to_owned(),
            primary_route: codex_route(),
            primary_account: ACCOUNT_CODEX_STUDIO.to_owned(),
            chain_index: None,
            failback_pending: false,
        },
    );
    for (id, generation, kind, from, to, cause, time) in [
        (
            "route-map-view-1",
            1u64,
            v1::RouteEventKind::Pinned,
            None,
            ACCOUNT_CODEX_STUDIO,
            None,
            at(9, 58),
        ),
        (
            "route-map-view-2",
            2,
            v1::RouteEventKind::Rollover,
            Some(ACCOUNT_CODEX_STUDIO),
            ACCOUNT_NORTH,
            Some(v1::ErrorClass::MacroQuotaExhausted),
            at(10, 42),
        ),
    ] {
        world.route_history.insert(
            id.to_owned(),
            v1::RouteEvent {
                r#ref: Some(rref("route_event", id, 1, ENV_LOCAL)),
                agent_id: AGENT_MAP_VIEW.to_owned(),
                pin_generation: generation,
                kind: Some(kind as i32),
                from_route: from.map(|_| codex_route()),
                to_route: Some(codex_route()),
                from_account_key: from.unwrap_or_default().to_owned(),
                to_account_key: to.to_owned(),
                cause: cause.map(|c| c as i32),
                reason_code: if cause.is_some() {
                    "five_hour_cap".into()
                } else {
                    "spawn".into()
                },
                occurred_at: ts(time),
            },
        );
    }
    world.policies.insert(
        POLICY_CODEX_POOL.to_owned(),
        v1::FallbackPolicy {
            r#ref: Some(rref("policy", POLICY_CODEX_POOL, 1, ENV_LOCAL)),
            scope: Some(v1::fallback_policy::Scope::PoolKey(
                POOL_CODEX_ATLAS.to_owned(),
            )),
            primary: Some(codex_route()),
            chain: Some(v1::FallbackChain {
                r#ref: Some(rref("fallback_chain", "chain-codex-pool", 1, ENV_LOCAL)),
                entry_count: 0,
            }),
            trigger: Some(v1::FallbackTrigger {
                on_macro_quota: true,
                on_provider_outage_after_secs: None,
                on_model_error: false,
                on_offline_use_local: false,
            }),
            failback: Some(v1::FailbackPolicy::FailbackNewAgentsImmediately as i32),
        },
    );
    for (key, label) in [
        ("coordinator", "Coordinator"),
        ("lead", "Lead"),
        ("worker", "Worker"),
        ("reviewer", "Reviewer"),
        ("watcher", "Watcher"),
        (ROLE_PROBE, "Probe"),
    ] {
        world.roles.insert(
            key.to_owned(),
            v1::Role {
                r#ref: Some(rref("role", key, 1, ENV_LOCAL)),
                role_key: key.to_owned(),
                label: label.to_owned(),
                config_ref: Some(rref("role_config", key, 1, ENV_LOCAL)),
            },
        );
    }
    for (key, label, transport, tools) in [
        ("github", "GitHub", "stdio", 41u64),
        ("linear", "Linear", "http", 18),
        ("filesystem", "Filesystem", "stdio", 9),
        ("browser", "Browser", "stdio", 22),
    ] {
        world.mcp_servers.insert(
            key.to_owned(),
            v1::McpServer {
                r#ref: Some(rref("mcp_server", key, 1, ENV_LOCAL)),
                server_key: key.to_owned(),
                label: label.to_owned(),
                transport_key: transport.to_owned(),
                state: Some(v1::McpServerState::Enabled as i32),
                tool_count: tools,
                config_ref: Some(rref("mcp_config", key, 1, ENV_LOCAL)),
            },
        );
    }
}

fn seed_leases(world: &mut World) {
    for (env, resource, capacity) in [
        (ENV_LOCAL, "compile", 2u32),
        (ENV_LOCAL, "cargo-build", 1),
        (ENV_LOCAL, "gpu", 1),
        (ENV_LOCAL, "ios-01", 1),
        (ENV_STUDIO, "gpu", 4),
        (ENV_STUDIO, "compile", 4),
    ] {
        world
            .capacities
            .insert((env.to_owned(), resource.to_owned()), capacity);
    }
    for (id, env, resource, holder) in [
        (
            "lease-compile-1",
            ENV_LOCAL,
            "compile",
            "proc-map-view-cargo",
        ),
        (
            "lease-compile-2",
            ENV_LOCAL,
            "compile",
            "proc-events-compile",
        ),
        (
            "lease-cargo-build-1",
            ENV_LOCAL,
            "cargo-build",
            AGENT_QUALITY,
        ),
        ("lease-ios-01", ENV_LOCAL, "ios-01", NODE_MOBILE_BUNDLE),
        ("lease-studio-gpu-1", ENV_STUDIO, "gpu", "vllm-session-1"),
        ("lease-studio-gpu-2", ENV_STUDIO, "gpu", "vllm-session-2"),
        ("lease-studio-gpu-3", ENV_STUDIO, "gpu", "vllm-session-3"),
    ] {
        world.leases.insert(
            id.to_owned(),
            v1::Lease {
                r#ref: Some(rref("lease", id, 1, env)),
                environment_id: env.to_owned(),
                resource_key: resource.to_owned(),
                slots: 1,
                holder_id: holder.to_owned(),
                fence: 1,
                acquired_at: ts(at(10, 30)),
                revoking: false,
                phase: None,
                plan_node_id: String::new(),
                state: None,
            },
        );
    }
}

struct SeedRepoSpec {
    path: &'static str,
    name: &'static str,
    threads: usize,
    age_minutes: i64,
}

pub const IMPORT_SHADOW_T3: &str = "imp-shadow-t3";
pub const IMPORT_SHADOW_CLAUDE: &str = "imp-shadow-claude";
pub const IMPORT_SHADOW_CODEX: &str = "imp-shadow-codex";

/// Seeds multi-source onboarding import previews on demand so `atlas()` stays empty for parity tests.
pub(crate) fn seed_onboarding_imports(world: &mut World) {
    const DAY_MIN: i64 = 24 * 60;
    let manifests: [(&str, &str, &str, &str, &[SeedRepoSpec]); 3] = [
        (
            IMPORT_SHADOW_T3,
            "t3_code",
            "/shadow/sources/t3-code",
            "fp-shadow-t3-v1",
            &[
                SeedRepoSpec {
                    path: "~/projects/akort",
                    name: "akort",
                    threads: 20,
                    age_minutes: 2,
                },
                SeedRepoSpec {
                    path: "~/projects/akort-design",
                    name: "akort-design",
                    threads: 16,
                    age_minutes: 14,
                },
                SeedRepoSpec {
                    path: "~/projects/sunrise",
                    name: "sunrise",
                    threads: 11,
                    age_minutes: 60,
                },
                SeedRepoSpec {
                    path: "~/projects/vortex-web",
                    name: "vortex-web",
                    threads: 14,
                    age_minutes: 180,
                },
                SeedRepoSpec {
                    path: "~/projects/openwa",
                    name: "openwa",
                    threads: 6,
                    age_minutes: 5 * DAY_MIN,
                },
                SeedRepoSpec {
                    path: "~/projects/trendruum-go",
                    name: "trendruum-go",
                    threads: 5,
                    age_minutes: 22 * DAY_MIN,
                },
                SeedRepoSpec {
                    path: "~/projects/billing-sync",
                    name: "billing-sync",
                    threads: 3,
                    age_minutes: 45 * DAY_MIN,
                },
                SeedRepoSpec {
                    path: "~/projects/docs-site",
                    name: "docs-site",
                    threads: 2,
                    age_minutes: 68 * DAY_MIN,
                },
                SeedRepoSpec {
                    path: "~/projects/legacy-cli",
                    name: "legacy-cli",
                    threads: 2,
                    age_minutes: 120 * DAY_MIN,
                },
                SeedRepoSpec {
                    path: "~/projects/proto-v0",
                    name: "proto-v0",
                    threads: 1,
                    age_minutes: 180 * DAY_MIN,
                },
            ],
        ),
        (
            IMPORT_SHADOW_CLAUDE,
            "claude_code",
            "/shadow/sources/claude-code",
            "fp-shadow-claude-v1",
            &[
                SeedRepoSpec {
                    path: "~/projects/akort",
                    name: "akort",
                    threads: 12,
                    age_minutes: 5,
                },
                SeedRepoSpec {
                    path: "~/projects/akort-design",
                    name: "akort-design",
                    threads: 12,
                    age_minutes: 20,
                },
                SeedRepoSpec {
                    path: "~/projects/kabinet-erp",
                    name: "kabinet-erp",
                    threads: 9,
                    age_minutes: 2 * DAY_MIN,
                },
            ],
        ),
        (
            IMPORT_SHADOW_CODEX,
            "codex",
            "/shadow/sources/codex",
            "fp-shadow-codex-v1",
            &[
                SeedRepoSpec {
                    path: "~/projects/akort",
                    name: "akort",
                    threads: 10,
                    age_minutes: 10,
                },
                SeedRepoSpec {
                    path: "~/projects/sunrise",
                    name: "sunrise",
                    threads: 8,
                    age_minutes: 90,
                },
            ],
        ),
    ];

    for (manifest_id, kind, root, fingerprint, repos) in manifests {
        let mut items = Vec::new();
        let mut entries = Vec::new();
        for repo in repos {
            let repo_updated_at = ts(world.now - Duration::minutes(repo.age_minutes));
            let proj_source_path = format!("{root}/projects/{}", repo.name);
            items.push(v1::ImportItem {
                r#ref: None,
                manifest_id: manifest_id.to_owned(),
                source_path: proj_source_path.clone(),
                disposition: Some(v1::ImportItemDisposition::New as i32),
                copy_ref: None,
                item_kind: Some("project".to_owned()),
                title: Some(repo.name.to_owned()),
                detail: Some(repo.path.to_owned()),
                project_key: Some(repo.name.to_owned()),
                message_count: None,
                selected: Some(true),
                workspace_root: Some(repo.path.to_owned()),
                updated_at: repo_updated_at,
                verified_existing_copy: None,
            });
            entries.push(
                serde_json::json!({
                    "source_path": proj_source_path,
                    "item_kind": "project",
                    "title": repo.name,
                    "detail": repo.path,
                    "workspace_root": repo.path,
                    "project_key": repo.name,
                })
                .to_string(),
            );
            for idx in 0..repo.threads {
                let thread_num = idx + 1;
                let thread_source_path =
                    format!("{root}/threads/{}/t-{thread_num:02}.jsonl", repo.name);
                let title = format!("{} session {thread_num}", repo.name);
                let msg_count = 4 + (idx as u32 % 9);
                let updated_at =
                    ts(world.now - Duration::minutes(repo.age_minutes + (idx as i64 * 7)));
                items.push(v1::ImportItem {
                    r#ref: None,
                    manifest_id: manifest_id.to_owned(),
                    source_path: thread_source_path.clone(),
                    disposition: Some(v1::ImportItemDisposition::New as i32),
                    copy_ref: None,
                    item_kind: Some("thread".to_owned()),
                    title: Some(title.clone()),
                    detail: Some(repo.path.to_owned()),
                    project_key: Some(repo.name.to_owned()),
                    message_count: Some(msg_count),
                    selected: Some(true),
                    workspace_root: Some(repo.path.to_owned()),
                    updated_at,
                    verified_existing_copy: None,
                });
                entries.push(
                    serde_json::json!({
                        "source_path": thread_source_path,
                        "item_kind": "thread",
                        "title": title,
                        "detail": repo.path,
                        "workspace_root": repo.path,
                        "project_key": repo.name,
                        "message_count": msg_count,
                        "turns": [
                            {"assistant": false, "text": format!("Work on {}", repo.name)},
                            {"assistant": true, "text": format!("Completed step {thread_num} in {}", repo.name)},
                        ],
                    })
                    .to_string(),
                );
            }
        }
        world.seed_previewed_import(manifest_id, kind, root, fingerprint, items, entries);
    }
}
