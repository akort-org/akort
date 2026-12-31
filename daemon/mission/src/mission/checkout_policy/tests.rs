//! Which folder every kind of new agent gets, from stored state alone.

use std::sync::Arc;

use chrono::{TimeZone, Utc};
use rusqlite::params;

use super::*;
use crate::pipelining::CodeReady;
use crate::role_config::ROLE_CONFIG_META_PREFIX;
use crate::state::{AgentMeta, CheckoutState, MissionMeta, NodeMeta};
use crate::storage::{run_detached, set_meta};

mod paths;

const MISSION: &str = "m1";
const OTHER: &str = "m2";
const PROJECT: &str = "p1";
const ROOT: &str = "root";
const LEAD: &str = "lead";
/// Shares the root's folder.
const SHARER: &str = "sharer";
const OWNER: &str = "owner";
const LANE: &str = "lane";
/// The project's own folder.
const TARGET: &str = "/work/repo/app";
const TREE: &str = "/work/trees/p1/owner";
const CWD: &str = "/work/trees/p1/owner/app";

/// Two missions of one project under `policy`: a root, a lead and a lane owner with worktrees, and a sharer.
fn world(policy: Option<v1::WorktreePolicy>, body: impl FnOnce(&mut Tx)) {
    let now = Utc.timestamp_opt(0, 0).unwrap();
    run_detached(&mut DaemonState::default(), "env", now, |tx| {
        for id in [MISSION, OTHER] {
            tx.put(v1::Mission {
                r#ref: Some(tx.make_ref("missions", id, 1)),
                project_id: PROJECT.into(),
                target_folders: vec![TARGET.into()],
                ..Default::default()
            });
            let meta = MissionMeta {
                worktree_policy: policy.map(|policy| policy as i32),
                ..Default::default()
            };
            tx.internal().missions.insert(id.into(), meta);
        }
        for id in [ROOT, LEAD, OWNER] {
            put_agent(tx, id, MISSION);
            let (path, cwd) = match id {
                OWNER => (TREE.to_owned(), CWD.to_owned()),
                _ => (format!("/work/trees/p1/{id}"), String::new()),
            };
            set_checkout(
                tx,
                id,
                AgentCheckout {
                    state: CheckoutState::Ready,
                    path,
                    cwd,
                    ..Default::default()
                },
            );
        }
        put_agent(tx, SHARER, MISSION);
        meta(tx, SHARER).checkout_from = Some(ROOT.into());
        body(tx);
        Ok(())
    })
    .expect("ledger")
    .expect("accepted");
}

fn isolated(body: impl FnOnce(&mut Tx)) {
    world(Some(v1::WorktreePolicy::IsolatedPerLane), body);
}

fn put_agent(tx: &mut Tx, id: &str, mission_id: &str) {
    let meta = AgentMeta {
        mission_id: mission_id.into(),
        ..Default::default()
    };
    tx.internal().agents.insert(id.into(), meta);
}

fn meta<'t>(tx: &'t mut Tx, id: &str) -> &'t mut AgentMeta {
    tx.internal().agents.get_mut(id).expect("agent")
}

fn set_checkout(tx: &mut Tx, id: &str, checkout: AgentCheckout) {
    meta(tx, id).checkout = Some(checkout);
}

fn put_lane(tx: &mut Tx, mission_id: &str, owner: &str, worktree: Option<&str>) {
    tx.put(v1::PlanNode {
        id: LANE.into(),
        owner: owner.into(),
        kind: Some(v1::PlanNodeKind::Lane as i32),
        worktree_ref: worktree.map(|path| tx.make_ref("worktree", path, 0)),
        ..Default::default()
    });
    let node = NodeMeta {
        mission_id: mission_id.into(),
        ..Default::default()
    };
    tx.internal().nodes.insert(LANE.into(), node);
}

fn child<'a>(role_key: &'a str, parent_id: &'a str) -> NewAgent<'a> {
    NewAgent {
        mission_id: MISSION,
        parent_id: Some(parent_id),
        role_key,
        lane_id: None,
        worktree_path: None,
    }
}

fn on_lane(role_key: &str) -> NewAgent<'_> {
    NewAgent {
        lane_id: Some(LANE),
        ..child(role_key, LEAD)
    }
}

fn assigned(tx: &Tx, agent: &NewAgent<'_>) -> Assignment {
    assign(tx, agent).expect("assigned")
}

fn own(agent_id: &str) -> Assignment {
    Assignment::Own {
        origin: CheckoutOrigin::Agent(agent_id.into()),
    }
}

fn shared(owner_id: &str) -> Assignment {
    Assignment::Shared {
        owner_id: owner_id.into(),
    }
}

const FROM_PROJECT: Assignment = Assignment::Own {
    origin: CheckoutOrigin::ProjectHead,
};

/// Every key of the table in 5.3, for a child of the lead.
const OWN_KEYS: [&str; 6] = [
    "lead",
    "implementer",
    "worker",
    "high_reasoning_implementer",
    "fanout",
    "mechanical",
];
const SHARING_KEYS: [&str; 7] = [
    "sub_coordinator",
    "researcher",
    "speccer",
    "spec_reviewer",
    "watcher",
    "reviewer",
    "tester",
];

#[test]
fn every_role_of_an_isolated_mission_gets_the_folder_of_the_table() {
    isolated(|tx| {
        let root = NewAgent {
            parent_id: None,
            ..child("coordinator", "")
        };
        assert_eq!(assigned(tx, &root), FROM_PROJECT);
        for key in ["root", "coordinator"] {
            assert_eq!(assigned(tx, &child(key, LEAD)), FROM_PROJECT, "{key}");
        }
        for key in OWN_KEYS {
            assert_eq!(assigned(tx, &child(key, LEAD)), own(LEAD), "{key}");
        }
        for key in SHARING_KEYS {
            assert_eq!(assigned(tx, &child(key, LEAD)), shared(LEAD), "{key}");
        }
    });
}

/// A canonical role the table does not know would be missed by the test above.
#[test]
fn the_table_names_every_canonical_role() {
    for role in CanonicalRole::ALL {
        let key = role.as_str();
        let known = key == "root" || OWN_KEYS.contains(&key) || SHARING_KEYS.contains(&key);
        assert!(known, "{key}");
    }
}

#[test]
fn a_custom_role_follows_its_base_class_and_an_unknown_one_shares() {
    isolated(|tx| {
        for (base, expected) in [
            (Some("lead"), own(LEAD)),
            (Some("fanout"), own(LEAD)),
            (Some("implementer"), own(LEAD)),
            (Some("high_reasoning_implementer"), own(LEAD)),
            (Some("researcher"), shared(LEAD)),
            (Some("tester"), shared(LEAD)),
            (None, shared(LEAD)),
        ] {
            let key = format!("custom_{}", base.unwrap_or("plain"));
            set_meta(tx.sql, &format!("{ROLE_CONFIG_META_PREFIX}{key}"), "{}").expect("config");
            if let Some(base) = base {
                tx.sql
                    .execute(
                        "INSERT INTO custom_role_bases (role_key, base_role, updated_at) VALUES (?1, ?2, '')",
                        params![key, base],
                    )
                    .expect("base");
            }
            assert_eq!(assigned(tx, &child(&key, LEAD)), expected, "{key}");
        }
        assert_eq!(assigned(tx, &child("nobody", LEAD)), shared(LEAD));
    });
}

#[test]
fn a_mission_that_is_not_isolated_gives_no_checkout() {
    for policy in [None, Some(v1::WorktreePolicy::SharedCheckout)] {
        world(policy, |tx| {
            put_lane(tx, MISSION, OWNER, None);
            let root = NewAgent {
                parent_id: None,
                ..child("coordinator", "")
            };
            assert_eq!(assigned(tx, &root), Assignment::ProjectFolder);
            for key in OWN_KEYS.into_iter().chain(SHARING_KEYS) {
                let given = assigned(tx, &on_lane(key));
                assert_eq!(given, Assignment::ProjectFolder, "{policy:?} {key}");
                assert_eq!(given.stored(), (None, None));
            }
        });
    }
}

#[test]
fn a_child_of_a_sharer_starts_from_or_shares_the_real_owners_folder() {
    isolated(|tx| {
        assert_eq!(assigned(tx, &child("implementer", SHARER)), own(ROOT));
        assert_eq!(assigned(tx, &child("researcher", SHARER)), shared(ROOT));
    });
}

#[test]
fn a_parent_in_the_projects_folder_passes_that_folder_on() {
    isolated(|tx| {
        meta(tx, LEAD).checkout = None;
        assert_eq!(assigned(tx, &child("implementer", LEAD)), FROM_PROJECT);
        let given = assigned(tx, &child("researcher", LEAD));
        assert_eq!(given, Assignment::ProjectFolder);
    });
}

#[test]
fn a_reviewer_and_a_tester_work_where_the_lanes_owner_works() {
    isolated(|tx| {
        put_lane(tx, MISSION, OWNER, None);
        for key in ["reviewer", "tester"] {
            assert_eq!(assigned(tx, &on_lane(key)), shared(OWNER), "{key}");
        }
        assert_eq!(assigned(tx, &on_lane("researcher")), shared(LEAD));

        put_lane(tx, MISSION, SHARER, None);
        assert_eq!(assigned(tx, &on_lane("reviewer")), shared(ROOT));

        put_agent(tx, "bare", MISSION);
        put_lane(tx, MISSION, "bare", None);
        let given = assigned(tx, &on_lane("tester"));
        assert_eq!(given, Assignment::ProjectFolder, "its owner works there");

        put_agent(tx, "stranger", OTHER);
        for owner in ["", "gone", "stranger"] {
            put_lane(tx, MISSION, owner, None);
            assert_eq!(assigned(tx, &on_lane("reviewer")), shared(LEAD), "{owner}");
        }
    });
}

#[test]
fn a_lane_that_is_not_in_the_mission_is_refused() {
    isolated(|tx| {
        for exists in [false, true] {
            if exists {
                put_lane(tx, OTHER, OWNER, None);
            }
            let refused = assign(tx, &on_lane("tester")).expect_err("refused");
            assert_eq!(refused.code(), Some(IssueCode::NotFound), "{exists}");
        }
    });
}

#[test]
fn an_assignment_is_stored_as_a_new_checkout_or_as_its_owner() {
    let (checkout, from) = own(LEAD).stored();
    let checkout = checkout.expect("checkout");
    assert_eq!(checkout.state, CheckoutState::Provisioning);
    assert_eq!(checkout.origin, CheckoutOrigin::Agent(LEAD.into()));
    assert!(!checkout.adopted && checkout.path.is_empty() && from.is_none());
    assert_eq!(shared(LEAD).stored(), (None, Some(LEAD.to_owned())));
}

#[test]
fn a_failed_folder_that_a_new_worktree_starts_from_is_tried_again() {
    isolated(|tx| {
        let failed = AgentCheckout {
            state: CheckoutState::Failed,
            generation: 4,
            error: Some("no space".into()),
            ..Default::default()
        };
        set_checkout(tx, LEAD, failed);
        own(LEAD).request(tx);
        let checkout = meta(tx, LEAD).checkout.clone().expect("checkout");
        assert_eq!(checkout.state, CheckoutState::Provisioning);
        assert_eq!((checkout.generation, checkout.error), (5, None));
    });
}

fn mark(tx: &mut Tx, branch: &str) {
    let ready = CodeReady {
        code_ready: true,
        sha: "sha".into(),
        branch: Some(branch.into()),
        final_sha: None,
    };
    let pipelining = Arc::make_mut(&mut tx.internal().pipelining);
    pipelining.nodes.insert(LANE.into(), ready);
}
