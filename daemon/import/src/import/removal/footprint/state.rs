// SPDX-License-Identifier: AGPL-3.0-only
//! The class of every entity kind and `InternalState` field; the tests refuse an unlisted one.

use akort_daemon_kernel::pipelining::PipeliningState;
use akort_proto::v1;
use akort_proto::v1::fallback_policy::Scope;
use akort_proto::v1::owner_request::Body;

use super::Footprint;
use super::tables::Class::{self, Blocks, History, Owned, Unrelated};
use crate::state::{DaemonState, Entity};

/// Counts what the import did not create in one table or field of the state.
pub(super) type Foreign = fn(&Footprint<'_>, &DaemonState) -> u64;

pub(super) const ENTITY_KINDS: &[(&str, Class<Foreign>)] = &[
    ("accounts", Unrelated),
    (
        "agents",
        Blocks(|f, s| {
            f.foreign(&s.tables.agents, |row| {
                let id = row.r#ref.as_ref().map_or("", |r| r.id.as_str());
                f.names_opt(row.parent_id.as_deref())
                    || s.internal.agents.get(id).is_some_and(|meta| {
                        f.names(&meta.mission_id)
                            || meta
                                .review_binding
                                .as_ref()
                                .is_some_and(|b| f.names(&b.lane_id) || f.names(&b.plan_id))
                    })
            })
        }),
    ),
    (
        "artifacts",
        Blocks(|f, s| f.foreign(&s.tables.artifacts, |row| f.names(&row.author_id))),
    ),
    ("capabilities", Unrelated),
    ("chunks", Unrelated),
    (
        "contracts",
        Blocks(|f, s| {
            f.foreign(&s.tables.contracts, |row| {
                f.names(&row.mission_id) || f.names(&row.publisher_node_id)
            })
        }),
    ),
    ("devices", Unrelated),
    (
        "edges",
        Blocks(|f, s| {
            f.foreign(&s.tables.edges, |row| {
                f.names(&row.prerequisite_id) || f.names(&row.dependent_id)
            })
        }),
    ),
    ("environments", Unrelated),
    ("fallback_entries", Unrelated),
    (
        "file_locks",
        Blocks(|f, s| {
            f.foreign(&s.tables.file_locks, |row| {
                f.names(&row.holder_lane_id) || f.names(&row.repo_id)
            })
        }),
    ),
    (
        "findings",
        Blocks(|f, s| {
            f.foreign(&s.tables.findings, |row| {
                f.names(&row.lane_id)
                    || f.names(&row.source_lane_id)
                    || f.names_ref(&row.prerequisite)
            })
        }),
    ),
    (
        "guides",
        Blocks(|f, s| f.foreign(&s.tables.guides, |row| f.names(&row.pr_id))),
    ),
    (
        "handoffs",
        Blocks(|f, s| f.foreign(&s.tables.handoffs, |row| f.names(&row.mission_id))),
    ),
    ("harnesses", Unrelated),
    ("host_receipts", History),
    (
        "landing_stages",
        Blocks(|f, s| {
            f.foreign(&s.tables.landing_stages, |row| {
                f.names(&row.lane_id) || f.names(&row.repo_id)
            })
        }),
    ),
    (
        "leases",
        Blocks(|f, s| {
            f.foreign(&s.tables.leases, |row| {
                f.names(&row.holder_id) || f.names(&row.plan_node_id)
            })
        }),
    ),
    ("log_chunks", Unrelated),
    ("mcp_servers", Owned),
    (
        "milestones",
        Blocks(|f, s| f.foreign(&s.tables.milestones, |row| f.names(&row.boundary_node_id))),
    ),
    (
        "missions",
        Blocks(|f, s| {
            f.foreign(&s.tables.missions, |row| {
                f.names(&row.project_id) || f.names(&row.root_id)
            })
        }),
    ),
    ("models", Unrelated),
    (
        "pins",
        Blocks(|f, s| f.foreign(&s.tables.pins, |row| f.names(&row.agent_id))),
    ),
    (
        "plan_nodes",
        Blocks(|f, s| {
            f.foreign(&s.tables.plan_nodes, |row| {
                f.names(&row.owner)
                    || s.internal
                        .nodes
                        .get(&row.id)
                        .is_some_and(|meta| f.names(&meta.mission_id) || f.names(&meta.repo_id))
            })
        }),
    ),
    (
        "policies",
        Blocks(|f, s| {
            f.foreign(
                &s.tables.policies,
                |row| matches!(&row.scope, Some(Scope::MissionId(id)) if f.names(id)),
            )
        }),
    ),
    ("pools", Unrelated),
    (
        "pr_checks",
        Blocks(|f, s| f.foreign(&s.tables.pr_checks, |row| f.names(&row.pr_id))),
    ),
    (
        "processes",
        Blocks(|f, s| f.foreign(&s.tables.processes, |row| f.names(&row.agent_id))),
    ),
    ("projects", Owned),
    (
        "prs",
        Blocks(|f, s| {
            f.foreign(&s.tables.prs, |row| {
                f.names(&row.lane_id) || f.names(&row.repo_id)
            })
        }),
    ),
    (
        "queue",
        Blocks(|f, s| f.foreign(&s.tables.queue_items, |row| f.names(&row.thread_id))),
    ),
    ("quotas", Unrelated),
    ("recovery_batches", History),
    // Recovery rows are never deleted, so only an unresolved one may block.
    (
        "recovery_leads",
        Blocks(|f, s| {
            f.foreign(&s.tables.recovery_leads, |row| {
                row.unresolved && f.names(&row.lead_id)
            })
        }),
    ),
    (
        "requests",
        Blocks(|f, s| {
            f.foreign(&s.tables.requests, |row| {
                f.names(&row.source_id)
                    || f.names_opt(row.source_mission_id.as_deref())
                    || match &row.body {
                        Some(Body::Escalation(body)) => f.names(&body.from_agent_id),
                        Some(Body::Grant(body)) => f.names(&body.repo_id),
                        Some(Body::FailedCi(body)) => f.names(&body.pr_id),
                        _ => false,
                    }
            })
        }),
    ),
    (
        "review_threads",
        Blocks(|f, s| f.foreign(&s.tables.review_threads, |row| f.names(&row.pr_id))),
    ),
    ("roles", Unrelated),
    (
        "route_events",
        Blocks(|f, s| f.foreign(&s.tables.route_events, |row| f.names(&row.agent_id))),
    ),
    ("routes", Unrelated),
    (
        "scheduled_tasks",
        Blocks(|f, s| {
            f.foreign(&s.tables.scheduled_tasks, |row| {
                f.names(&row.project_id)
                    || f.names_opt(row.bound_mission_id.as_deref())
                    || f.names_opt(row.last_run_mission_id.as_deref())
            })
        }),
    ),
    ("stage_checks", Unrelated),
    (
        "stages",
        Blocks(|f, s| f.foreign(&s.tables.stages, |row| f.names_ref(&row.owner))),
    ),
    (
        "structural_changes",
        Blocks(|f, s| {
            f.foreign(&s.tables.structural_changes, |row| {
                f.names_ref(&row.subject)
            })
        }),
    ),
    (
        "todos",
        Blocks(|f, s| f.foreign(&s.tables.todos, |row| f.names(&row.agent_id))),
    ),
    (
        "tree_milestones",
        Blocks(|f, s| f.foreign(&s.tables.tree_milestones, |row| f.names(&row.root_agent_id))),
    ),
    (
        "usage",
        Blocks(|f, s| f.foreign(&s.tables.usage, |row| f.names(&row.agent_id))),
    ),
    (
        "waiters",
        Blocks(|f, s| {
            f.foreign(&s.tables.waiters, |row| {
                f.names(&row.holder_id) || f.names(&row.plan_node_id)
            })
        }),
    ),
    ("watcher_runs", Unrelated),
    (
        "watchers",
        Blocks(|f, s| f.foreign(&s.tables.watchers, |row| f.names(&row.root_id))),
    ),
    (
        "waves",
        Blocks(|f, s| f.foreign(&s.tables.waves, |row| f.names(&row.parent_id))),
    ),
];

/// How many entries of a state map `named` matches.
fn entries<'m, K: 'm, V: 'm>(
    map: impl IntoIterator<Item = (&'m K, &'m V)>,
    named: impl Fn(&K, &V) -> bool,
) -> u64 {
    map.into_iter().filter(|(k, v)| named(k, v)).count() as u64
}

pub(super) const STATE_FIELDS: &[(&str, Class<Foreign>)] = &[
    ("accounts", Unrelated),
    ("agent_ordinal", History),
    // Metadata with a row is judged with the row, so only an orphan is counted here.
    (
        "agents",
        Blocks(|f, s| {
            entries(&s.internal.agents, |id, meta| {
                !f.is_created(v1::Agent::KIND, id)
                    && !s.tables.agents.contains_key(id)
                    && f.names(&meta.mission_id)
            })
        }),
    ),
    ("credential_verifier_version", Unrelated),
    ("device_credentials", Unrelated),
    ("devices_requiring_repair", Unrelated),
    (
        "inference_reservations",
        Blocks(|f, s| {
            entries(&s.internal.inference_reservations, |_, held| {
                f.names(&held.agent_id)
            })
        }),
    ),
    (
        "lane_pr_order",
        Blocks(|f, s| {
            entries(&s.internal.lane_pr_order, |lane, prs| {
                f.names(lane) || prs.iter().any(|pr| f.names(pr))
            })
        }),
    ),
    ("lease_scopes", Unrelated),
    ("missions", Owned),
    (
        "node_design_adoption",
        Blocks(|f, s| {
            entries(&s.internal.node_design_adoption, |node, adoption| {
                f.names(node) || f.names_opt(adoption.adopted_by.as_deref())
            })
        }),
    ),
    (
        "node_specs",
        Blocks(|f, s| {
            entries(&s.internal.node_specs, |node, spec| {
                f.names(node) || f.names(&spec.repo_id)
            })
        }),
    ),
    (
        "nodes",
        Blocks(|f, s| {
            entries(&s.internal.nodes, |id, meta| {
                !f.is_created(v1::PlanNode::KIND, id)
                    && !s.tables.plan_nodes.contains_key(id)
                    && (f.names(&meta.mission_id) || f.names(&meta.repo_id))
            })
        }),
    ),
    ("pairing_codes", Unrelated),
    (
        "pipelining",
        Blocks(|f, s| {
            let PipeliningState {
                edge_policies,
                nodes,
                upstreams,
                baselines,
                moves,
            } = &*s.internal.pipelining;
            entries(edge_policies, |edge, _| f.names(edge))
                + entries(nodes, |node, _| f.names(node))
                + entries(upstreams, |node, needs| {
                    f.names(node) || needs.keys().any(|need| f.names(need))
                })
                + entries(baselines, |node, _| f.names(node))
                + entries(moves, |node, _| f.names(node))
        }),
    ),
    ("policy_active_ordinal", Unrelated),
    // A send still queued on another thread may quote a created transcript row.
    (
        "queued_send_meta",
        Blocks(|f, s| {
            entries(&s.internal.queued_send_meta, |_, send| {
                send.citations.iter().any(|c| f.names(&c.source_item_id))
            })
        }),
    ),
    (
        "removed_watcher_missions",
        Blocks(|f, s| {
            entries(&s.internal.removed_watcher_missions, |_, mission| {
                f.names(mission)
            })
        }),
    ),
    (
        "removed_watcher_targets",
        Blocks(|f, s| {
            entries(&s.internal.removed_watcher_targets, |_, target| {
                f.names(&target.root_id) || f.names(&target.mission_id)
            })
        }),
    ),
    ("resources", Unrelated),
    ("review_slots", Unrelated),
    ("route_endpoints", Unrelated),
    ("seeded_atlas", History),
    ("sequence", History),
    (
        "staged_bindings",
        Blocks(|f, s| {
            entries(&s.internal.staged_bindings, |_, bound| {
                f.names(&bound.target_key)
            })
        }),
    ),
    ("transfer_acknowledgments", Unrelated),
    ("uncertain_outbox_intents", Unrelated),
    ("wave_meta", Unrelated),
];
