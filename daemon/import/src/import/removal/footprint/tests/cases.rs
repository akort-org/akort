//! One foreign row or state entry per way of naming the import.

use std::sync::Arc;

use akort_daemon_kernel::pipelining::{PipeliningState, Upstream};
use akort_proto::v1::owner_request::Body;

use super::*;

pub(super) type Case = (&'static str, fn(&mut Tx));

macro_rules! put {
    ($ty:ident { $($field:ident : $value:expr),* $(,)? }) => {
        |tx: &mut Tx| tx.put(v1::$ty { r#ref: row("foreign"), $($field: $value,)* ..Default::default() })
    };
}

pub(super) const KIND_CASES: &[Case] = &[
    (
        "agents",
        put!(Agent {
            parent_id: Some(AGENT.into())
        }),
    ),
    ("agents", |tx| {
        let meta = AgentMeta {
            mission_id: MISSION.into(),
            ..Default::default()
        };
        tx.internal().agents.insert("foreign".into(), meta);
        put!(Agent {})(tx);
    }),
    ("agents", |tx| {
        let review_binding = Some(ReviewBinding {
            lane_id: NODE.into(),
            ..Default::default()
        });
        let meta = AgentMeta {
            review_binding,
            ..Default::default()
        };
        tx.internal().agents.insert("foreign".into(), meta);
        put!(Agent {})(tx);
    }),
    (
        "artifacts",
        put!(Artifact {
            author_id: format!("mission:{MISSION}")
        }),
    ),
    (
        "contracts",
        put!(Contract {
            publisher_node_id: NODE.into()
        }),
    ),
    (
        "edges",
        put!(Edge {
            prerequisite_id: NODE.into()
        }),
    ),
    (
        "edges",
        put!(Edge {
            dependent_id: NODE.into()
        }),
    ),
    (
        "file_locks",
        put!(FileLock {
            repo_id: PROJECT.into()
        }),
    ),
    (
        "findings",
        put!(Finding {
            source_lane_id: NODE.into()
        }),
    ),
    (
        "findings",
        put!(Finding {
            prerequisite: row(NODE)
        }),
    ),
    (
        "guides",
        put!(GuideEntry {
            pr_id: format!("archived-pr/17/{PR}/{NODE}")
        }),
    ),
    (
        "handoffs",
        put!(Handoff {
            mission_id: MISSION.into()
        }),
    ),
    (
        "landing_stages",
        put!(LandingStage {
            lane_id: NODE.into()
        }),
    ),
    (
        "leases",
        put!(Lease {
            holder_id: AGENT.into()
        }),
    ),
    (
        "milestones",
        put!(MilestoneSummary {
            boundary_node_id: NODE.into()
        }),
    ),
    (
        "missions",
        put!(Mission {
            project_id: PROJECT.into()
        }),
    ),
    ("pins", |tx| {
        tx.remove::<v1::Pin>(AGENT);
        tx.put(v1::Pin {
            agent_id: THREAD.into(),
            ..Default::default()
        });
    }),
    ("plan_nodes", |tx| {
        tx.put(v1::PlanNode {
            id: "foreign".into(),
            owner: AGENT.into(),
            ..Default::default()
        });
    }),
    (
        "policies",
        put!(FallbackPolicy {
            scope: Some(v1::fallback_policy::Scope::MissionId(MISSION.into())),
        }),
    ),
    ("pr_checks", put!(PrCheck { pr_id: PR.into() })),
    (
        "processes",
        put!(OwnedProcess {
            agent_id: AGENT.into()
        }),
    ),
    (
        "prs",
        put!(PullRequest {
            repo_id: PROJECT.into()
        }),
    ),
    (
        "queue",
        put!(QueueItem {
            thread_id: THREAD.into()
        }),
    ),
    (
        "requests",
        put!(OwnerRequest {
            source_id: AGENT.into()
        }),
    ),
    (
        "requests",
        put!(OwnerRequest {
            body: Some(Body::FailedCi(v1::FailedCiBody {
                pr_id: PR.into(),
                ..Default::default()
            })),
        }),
    ),
    ("review_threads", put!(ReviewThread { pr_id: PR.into() })),
    (
        "route_events",
        put!(RouteEvent {
            agent_id: AGENT.into()
        }),
    ),
    ("scheduled_tasks", |tx| {
        tx.put(v1::ScheduledTask {
            id: "foreign".into(),
            project_id: PROJECT.into(),
            ..Default::default()
        });
    }),
    (
        "stages",
        put!(Stage {
            owner: row(MISSION)
        }),
    ),
    (
        "structural_changes",
        put!(StructuralChange { subject: row(NODE) }),
    ),
    (
        "todos",
        put!(Todo {
            agent_id: AGENT.into()
        }),
    ),
    (
        "tree_milestones",
        put!(Milestone {
            root_agent_id: AGENT.into()
        }),
    ),
    (
        "usage",
        put!(UsageSample {
            agent_id: AGENT.into()
        }),
    ),
    (
        "waiters",
        put!(Waiter {
            plan_node_id: NODE.into()
        }),
    ),
    (
        "watchers",
        put!(Watcher {
            root_id: AGENT.into()
        }),
    ),
    (
        "waves",
        put!(Wave {
            parent_id: AGENT.into()
        }),
    ),
];

pub(super) const STATE_CASES: &[Case] = &[
    ("agents", |tx| {
        let meta = AgentMeta {
            mission_id: MISSION.into(),
            ..Default::default()
        };
        tx.internal().agents.insert("orphan".into(), meta);
    }),
    ("inference_reservations", |tx| {
        let held = InferenceReservation {
            agent_id: AGENT.into(),
            ..Default::default()
        };
        tx.internal()
            .inference_reservations
            .insert("k".into(), held);
    }),
    ("lane_pr_order", |tx| {
        let order = vec![PR.to_owned()];
        tx.internal().lane_pr_order.insert("lane".into(), order);
    }),
    ("node_design_adoption", |tx| {
        let adopted = NodeDesignAdoption::default();
        tx.internal()
            .node_design_adoption
            .insert(NODE.into(), adopted);
    }),
    ("node_specs", |tx| {
        let spec = NodeSpecMeta::default();
        tx.internal().node_specs.insert(NODE.into(), spec);
    }),
    ("nodes", |tx| {
        let meta = NodeMeta {
            repo_id: PROJECT.into(),
            ..Default::default()
        };
        tx.internal().nodes.insert("orphan".into(), meta);
    }),
    ("pipelining", |tx| {
        let needs = BTreeMap::from([(NODE.to_owned(), Upstream::AfterDone)]);
        tx.internal().pipelining = Arc::new(PipeliningState {
            upstreams: BTreeMap::from([("lane".to_owned(), needs)]),
            ..Default::default()
        });
    }),
    ("pipelining", |tx| {
        tx.internal().pipelining = Arc::new(PipeliningState {
            edge_policies: BTreeMap::from([(EDGE.to_owned(), Default::default())]),
            ..Default::default()
        });
    }),
    ("queued_send_meta", |tx| {
        let quoted = QueuedCitation {
            source_item_id: ITEM.into(),
            ..Default::default()
        };
        let send = QueuedSendMeta {
            citations: vec![quoted],
            ..Default::default()
        };
        tx.internal().queued_send_meta.insert("q".into(), send);
    }),
    ("removed_watcher_missions", |tx| {
        let missions = &mut tx.internal().removed_watcher_missions;
        missions.insert("w".into(), MISSION.into());
    }),
    ("removed_watcher_targets", |tx| {
        let target = RemovedWatcherTarget {
            root_id: AGENT.into(),
            ..Default::default()
        };
        tx.internal()
            .removed_watcher_targets
            .insert("w".into(), target);
    }),
    ("staged_bindings", |tx| {
        let bound = StagedBinding {
            target_key: format!("project=p;mission={MISSION}"),
            ..Default::default()
        };
        tx.internal().staged_bindings.insert("b".into(), bound);
    }),
];
