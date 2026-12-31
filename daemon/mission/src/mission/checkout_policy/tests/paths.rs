//! Worktrees that a spawn or its lane names.

use super::*;

const PERSONS: &str = "/home/person/tree";

fn at(path: &str) -> NewAgent<'_> {
    NewAgent {
        worktree_path: Some(path),
        ..child("implementer", LEAD)
    }
}

fn adopted(path: &str, branch: Option<&str>) -> Assignment {
    Assignment::Adopted {
        path: path.into(),
        branch: branch.map(str::to_owned),
    }
}

fn refusal(tx: &Tx, agent: &NewAgent<'_>) -> Option<IssueCode> {
    assign(tx, agent).expect_err("refused").code()
}

const POLICIES: [Option<v1::WorktreePolicy>; 3] = [
    None,
    Some(v1::WorktreePolicy::SharedCheckout),
    Some(v1::WorktreePolicy::IsolatedPerLane),
];

#[test]
fn a_known_worktree_is_shared_by_its_root_or_its_cwd_in_every_mode() {
    for policy in POLICIES {
        world(policy, |tx| {
            for path in [TREE, CWD, "/work/trees/p1/owner/", "/work/./trees/p1/owner"] {
                assert_eq!(assigned(tx, &at(path)), shared(OWNER), "{policy:?} {path}");
                put_lane(tx, MISSION, LEAD, Some(path));
                for key in ["reviewer", "implementer"] {
                    let given = assigned(tx, &on_lane(key));
                    assert_eq!(given, shared(OWNER), "{policy:?} {key} {path}");
                }
            }
        });
    }
}

#[test]
fn a_worktree_of_another_mission_is_refused() {
    isolated(|tx| {
        meta(tx, OWNER).mission_id = OTHER.into();
        for path in [TREE, CWD] {
            assert_eq!(refusal(tx, &at(path)), Some(IssueCode::GateBlocked));
            put_lane(tx, MISSION, LEAD, Some(path));
            let refused = refusal(tx, &on_lane("reviewer"));
            assert_eq!(refused, Some(IssueCode::GateBlocked), "{path}");
        }
    });
}

#[test]
fn a_persons_worktree_is_free_again_once_another_mission_no_longer_uses_it() {
    isolated(|tx| {
        let checkout = AgentCheckout {
            path: PERSONS.into(),
            adopted: true,
            ..Default::default()
        };
        set_checkout(tx, OWNER, checkout);
        meta(tx, OWNER).mission_id = OTHER.into();
        for (state, free) in [
            (v1::AgentState::Waiting, false),
            (v1::AgentState::Done, true),
        ] {
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", OWNER, 1)),
                state: Some(state as i32),
                ..Default::default()
            });
            match free {
                true => assert_eq!(assigned(tx, &at(PERSONS)), adopted(PERSONS, None)),
                false => assert_eq!(refusal(tx, &at(PERSONS)), Some(IssueCode::GateBlocked)),
            }
        }
    });
}

#[test]
fn any_other_worktree_is_adopted_in_every_mode() {
    for policy in POLICIES {
        world(policy, |tx| {
            let given = assigned(tx, &at("/home/person/tree/"));
            assert_eq!(given, adopted(PERSONS, None), "{policy:?}");
            let (checkout, from) = given.stored();
            let checkout = checkout.expect("checkout");
            assert!(checkout.adopted && checkout.branch.is_empty() && from.is_none());
            assert_eq!(checkout.path, PERSONS);

            put_lane(tx, MISSION, OWNER, Some(PERSONS));
            let given = assigned(tx, &on_lane("reviewer"));
            assert_eq!(given, adopted(PERSONS, None), "{policy:?}");
            let both = NewAgent {
                worktree_path: Some(TREE),
                ..on_lane("reviewer")
            };
            assert_eq!(assigned(tx, &both), shared(OWNER), "the spawn's path wins");
        });
    }
}

#[test]
fn the_marked_branch_of_the_lane_is_the_one_the_worktree_must_be_on() {
    isolated(|tx| {
        put_lane(tx, MISSION, OWNER, Some(PERSONS));
        for (marked, expected) in [("refs/heads/feature/x", "feature/x"), ("topic", "topic")] {
            mark(tx, marked);
            let given = assigned(tx, &on_lane("reviewer"));
            assert_eq!(given, adopted(PERSONS, Some(expected)));
            let checkout = given.stored().0.expect("checkout");
            assert_eq!(checkout.branch, expected);
        }
    });
}

#[test]
fn a_relative_or_climbing_path_is_refused() {
    isolated(|tx| {
        for path in ["trees/a", "./a", "/work/trees/../repo", "/work/.."] {
            let refused = refusal(tx, &at(path));
            assert_eq!(refused, Some(IssueCode::InvalidArgument), "{path}");
        }
        put_lane(tx, MISSION, OWNER, Some("/work/trees/../repo"));
        let refused = refusal(tx, &on_lane("reviewer"));
        assert_eq!(refused, Some(IssueCode::InvalidArgument));
        put_lane(tx, MISSION, OWNER, Some("wt-1"));
        let given = assigned(tx, &on_lane("reviewer"));
        assert_eq!(given, shared(OWNER), "a relative reference names no folder");
    });
}

#[test]
fn the_projects_own_folder_is_never_adopted() {
    const BOUND: &str = "/work/repo";
    for policy in POLICIES {
        world(policy, |tx| {
            tx.sql
                .execute(
                    "INSERT INTO project_repo_bindings (project_id, repo_root, updated_at) VALUES (?1, ?2, '')",
                    params![PROJECT, BOUND],
                )
                .expect("binding");
            for path in [TARGET, BOUND] {
                match policy {
                    Some(v1::WorktreePolicy::IsolatedPerLane) => {
                        let refused = refusal(tx, &at(path));
                        assert_eq!(refused, Some(IssueCode::InvalidArgument), "{path}");
                    }
                    _ => assert_eq!(assigned(tx, &at(path)), Assignment::ProjectFolder, "{path}"),
                }
            }
        });
    }
}
