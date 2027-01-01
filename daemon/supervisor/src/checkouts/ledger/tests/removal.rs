//! What may be reserved, and who wins when an agent comes back at the same time.

use super::*;

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// An ended owner with a Ready worktree that nothing keeps.
fn removable(tx: &mut Tx) {
    owner_with(tx, Done, checkout(CheckoutState::Ready));
    meta(tx, OWNER).ended_at_ms = Some(tx_ms(tx) - DAY_MS);
}

fn tx_ms(tx: &Tx) -> i64 {
    tx.now.timestamp_millis()
}

fn session(tx: &Tx, agent_id: &str, state: &str) {
    let sql =
        "INSERT INTO session_handles (agent_id, harness_key, provider_key, account_key, state)
               VALUES (?1, 'claude', 'anthropic', 'acct', ?2)";
    tx.sql().execute(sql, [agent_id, state]).expect("session");
}

fn step(tx: &mut Tx) {
    tx.put(v1::PlanNode {
        id: "step".into(),
        structural_revision: 1,
        ..Default::default()
    });
    let node = NodeMeta {
        mission_id: MISSION.into(),
        ..Default::default()
    };
    tx.internal().nodes.insert("step".into(), node);
}

/// Attaches a design that was read from `root`.
fn design_in(tx: &mut Tx, root: &str) {
    step(tx);
    let source = DesignSource::Path("design/map.akd");
    let revision = attach_design(tx, "step", source, &"0f".repeat(32)).expect("attach");
    let binding = NativeBindingMeta {
        project_id: "p1".into(),
        root: root.into(),
        repo_root: None,
        witness: Default::default(),
    };
    let key = format!(
        "design.native_root.{}:{MISSION}:4:step:{revision}",
        MISSION.len()
    );
    let value = serde_json::to_string(&binding).expect("encoded");
    let sql = "INSERT INTO meta (key, value) VALUES (?1, ?2)";
    tx.sql().execute(sql, [key, value]).expect("binding");
}

fn archive(tx: &mut Tx) {
    let mut mission = tx.get::<v1::Mission>(MISSION).cloned().expect("mission");
    mission.archived = true;
    tx.put(mission);
}

fn is_candidate(tx: &Tx) -> bool {
    candidates(tx).iter().any(|job| job.owner == OWNER)
}

#[test]
fn a_day_after_the_ending_and_not_before_a_worktree_may_go() {
    for (ended_for, expected) in [(DAY_MS - 1, false), (DAY_MS, true)] {
        in_mission(|tx| {
            removable(tx);
            meta(tx, OWNER).ended_at_ms = Some(start().timestamp_millis() - ended_for);
            assert_eq!(is_candidate(tx), expected, "{ended_for}");
            let reserved = reserve(tx, OWNER, GENERATION)?;
            assert_eq!(reserved, expected.then_some(GENERATION + 1), "{ended_for}");
            Ok(())
        });
    }
}

#[test]
fn an_unknown_ending_time_keeps_it_until_the_mission_is_archived() {
    in_mission(|tx| {
        removable(tx);
        meta(tx, OWNER).ended_at_ms = None;
        assert!(!is_candidate(tx));
        assert_eq!(reserve(tx, OWNER, GENERATION)?, None);
        archive(tx);
        assert!(is_candidate(tx));
        assert_eq!(reserve(tx, OWNER, GENERATION)?, Some(GENERATION + 1));
        Ok(())
    });
}

#[test]
fn an_archived_mission_needs_no_waiting_but_its_live_agents_keep_theirs() {
    in_mission(|tx| {
        removable(tx);
        meta(tx, OWNER).ended_at_ms = Some(start().timestamp_millis());
        archive(tx);
        assert!(is_candidate(tx));
        sharer(tx, Waiting);
        assert!(!is_candidate(tx));
        assert_eq!(reserve(tx, OWNER, GENERATION)?, None);
        Ok(())
    });
}

#[test]
fn every_reason_to_stay_refuses_the_reservation() {
    type Spoil = fn(&mut Tx);
    let cases: [(&str, Spoil); 11] = [
        ("live owner", |tx| {
            let mut agent = tx.get::<v1::Agent>(OWNER).cloned().expect("agent");
            agent.state = Some(Waiting as i32);
            tx.put(agent);
        }),
        ("live sharer", |tx| sharer(tx, Running)),
        ("adopted", |tx| {
            let mut adopted = stored(tx);
            adopted.adopted = true;
            set(tx, OWNER, adopted);
        }),
        ("warm", |tx| session(tx, OWNER, "warm")),
        ("hibernating", |tx| session(tx, OWNER, "hibernating")),
        ("resuming", |tx| session(tx, OWNER, "resuming")),
        ("held", |tx| session(tx, OWNER, "recovery_hold")),
        ("warm session of an ended sharer", |tx| {
            sharer(tx, Done);
            session(tx, SHARER, "warm");
        }),
        ("design in the folder agents work in", |tx| {
            design_in(tx, CWD)
        }),
        ("design in the worktree root", |tx| design_in(tx, PATH)),
        ("design below the root", |tx| {
            design_in(tx, &format!("{PATH}/other"));
        }),
    ];
    for (name, spoil) in cases {
        in_mission(|tx| {
            removable(tx);
            spoil(tx);
            let before = stored(tx);
            assert_eq!(reserve(tx, OWNER, GENERATION)?, None, "{name}");
            assert_eq!(stored(tx), before, "{name}");
            Ok(())
        });
    }
}

#[test]
fn sessions_that_cannot_be_read_refuse_the_reservation() {
    in_mission(|tx| {
        removable(tx);
        tx.sql()
            .execute_batch("ALTER TABLE session_handles RENAME TO hidden_handles")
            .expect("hide");
        assert_eq!(reserve(tx, OWNER, GENERATION)?, None);
        Ok(())
    });
}

#[test]
fn a_design_whose_folder_is_unknown_fails_the_reservation() {
    in_mission(|tx| {
        removable(tx);
        design_in(tx, "/work/repo");
        tx.sql()
            .execute("DELETE FROM meta WHERE key LIKE 'design.native_root.%'", [])
            .expect("forget the folder");
        let before = stored(tx);
        assert!(reserve(tx, OWNER, GENERATION).is_err());
        assert_eq!(stored(tx), before);
        Ok(())
    });
}

#[test]
fn closed_sessions_and_designs_elsewhere_keep_nothing() {
    in_mission(|tx| {
        removable(tx);
        sharer(tx, Done);
        session(tx, OWNER, "hibernated");
        session(tx, SHARER, "closed");
        design_in(tx, "/work/trees/p1/owner-2");
        assert_eq!(reserve(tx, OWNER, GENERATION)?, Some(GENERATION + 1));
        assert_eq!(stored(tx).state, CheckoutState::Removing);
        Ok(())
    });
}

type Return = fn(&mut Tx);

/// Who needs the worktree again; each one is tried before and after the reservation.
const RETURNS: [(&str, Return); 2] = [
    ("message to the owner", |tx| {
        assert!(reopen(tx, OWNER, Cause::Message).expect("reopened"));
    }),
    ("a new agent shares it", |tx| sharer(tx, Running)),
];

#[test]
fn an_agent_that_comes_back_first_prevents_the_removal() {
    for (name, comes_back) in RETURNS {
        in_mission(|tx| {
            removable(tx);
            comes_back(tx);
            assert!(!is_candidate(tx), "{name}");
            assert_eq!(reserve(tx, OWNER, GENERATION)?, None, "{name}");
            assert_eq!(stored(tx).state, CheckoutState::Ready, "{name}");
            Ok(())
        });
    }
}

#[test]
fn an_agent_that_comes_back_during_the_removal_gets_its_commit_back() {
    for (name, comes_back) in RETURNS {
        for before_the_tip in [true, false] {
            in_mission(|tx| {
                removable(tx);
                let reserved = reserve(tx, OWNER, GENERATION)?.expect("reserved");
                if before_the_tip {
                    comes_back(tx);
                }
                assert!(store_tip(tx, OWNER, reserved, TIP)?);
                assert_eq!(stored(tx).generation, reserved, "a tip is no new state");
                assert_eq!(still_wanted(tx, OWNER), before_the_tip, "{name}");
                if !before_the_tip {
                    comes_back(tx);
                }
                assert!(removed(tx, OWNER, reserved)?);
                let now = stored(tx);
                assert_eq!(now.state, CheckoutState::Provisioning, "{name}");
                assert_eq!(now.generation, reserved + 1, "{name}");
                assert_eq!(now.tip_sha.as_deref(), Some(TIP), "{name}");
                Ok(())
            });
        }
    }
}

#[test]
fn an_agent_that_comes_back_a_day_later_keeps_base_and_branch() {
    in_mission(|tx| {
        removable(tx);
        let before = stored(tx);
        let reserved = reserve(tx, OWNER, GENERATION)?.expect("reserved");
        assert!(store_tip(tx, OWNER, reserved, TIP)?);
        assert!(removed(tx, OWNER, reserved)?);
        assert_eq!(stored(tx).state, CheckoutState::Removed);
        assert!(due(tx)?.is_empty(), "nobody needs it");

        assert!(reopen(tx, OWNER, Cause::Message)?);
        let jobs = due(tx)?;
        assert_eq!(jobs.len(), 1);
        let generation = jobs[0].checkout.generation;
        assert_eq!(jobs[0].checkout.tip_sha.as_deref(), Some(TIP));

        let later = plan(
            "3333333333333333333333333333333333333333",
            Some("main"),
            "x",
        );
        assert!(store_plan(tx, OWNER, generation, later)?);
        assert!(ready(tx, OWNER, generation, Created::default())?);
        let now = stored(tx);
        assert_eq!(now.state, CheckoutState::Ready);
        assert_eq!(now.base_sha, before.base_sha);
        assert_eq!(now.base_branch, before.base_branch);
        assert_eq!(now.branch, before.branch);
        assert_eq!(now.tip_sha, None);
        let told = inbox(tx, OWNER).join("\n");
        assert!(told.contains(TIP) && told.contains(BRANCH), "{told}");
        Ok(())
    });
}

#[test]
fn a_design_attached_after_the_reservation_does_not_stop_the_removal() {
    in_mission(|tx| {
        removable(tx);
        let reserved = reserve(tx, OWNER, GENERATION)?.expect("reserved");
        design_in(tx, CWD);
        assert!(store_tip(tx, OWNER, reserved, TIP)?);
        assert!(removed(tx, OWNER, reserved)?);
        assert_eq!(stored(tx).state, CheckoutState::Removed);
        Ok(())
    });
}

#[test]
fn a_removal_without_its_commit_is_not_recorded() {
    in_mission(|tx| {
        owner_with(tx, Done, checkout(CheckoutState::Removing));
        let before = stored(tx);
        assert!(!removed(tx, OWNER, GENERATION)?);
        assert_eq!(stored(tx), before);
        Ok(())
    });
}

fn lane(tx: &mut Tx, id: &str, owner: &str, worktree: &str) {
    tx.put(v1::PlanNode {
        id: id.into(),
        owner: owner.into(),
        kind: Some(v1::PlanNodeKind::Lane as i32),
        structural_revision: 3,
        worktree_ref: Some(tx.make_ref("worktree", worktree, 0)),
        ..Default::default()
    });
}

fn worktree_of(tx: &Tx, id: &str) -> Option<String> {
    let node = tx.get::<v1::PlanNode>(id).expect("lane");
    assert_eq!(node.structural_revision, 3, "{id}");
    node.worktree_ref
        .as_ref()
        .map(|worktree| worktree.id.clone())
}

fn three_lanes(tx: &mut Tx) {
    lane(tx, "own", OWNER, PATH);
    lane(tx, "handed-on", PARENT, PATH);
    lane(tx, "elsewhere", OWNER, "/work/trees/p1/owner-2");
}

#[test]
fn a_removed_folder_is_taken_off_its_lanes_and_named_again_when_it_returns() {
    in_mission(|tx| {
        removable(tx);
        three_lanes(tx);
        let elsewhere = Some("/work/trees/p1/owner-2".to_owned());
        let reserved = reserve(tx, OWNER, GENERATION)?.expect("reserved");
        assert!(store_tip(tx, OWNER, reserved, TIP)?);
        assert_eq!(worktree_of(tx, "own").as_deref(), Some(PATH));
        assert!(removed(tx, OWNER, reserved)?);
        assert_eq!(worktree_of(tx, "own"), None);
        assert_eq!(worktree_of(tx, "handed-on"), None);
        assert_eq!(worktree_of(tx, "elsewhere"), elsewhere);

        assert!(reopen(tx, OWNER, Cause::Message)?);
        let generation = due(tx)?[0].checkout.generation;
        assert!(ready(tx, OWNER, generation, Created::default())?);
        assert_eq!(worktree_of(tx, "own").as_deref(), Some(PATH));
        assert_eq!(worktree_of(tx, "handed-on"), None, "another agent's lane");
        assert_eq!(worktree_of(tx, "elsewhere"), elsewhere);
        Ok(())
    });
}

#[test]
fn a_folder_that_comes_straight_back_stays_on_its_lanes() {
    in_mission(|tx| {
        removable(tx);
        three_lanes(tx);
        let reserved = reserve(tx, OWNER, GENERATION)?.expect("reserved");
        assert!(store_tip(tx, OWNER, reserved, TIP)?);
        assert!(reopen(tx, OWNER, Cause::Message)?);
        assert!(removed(tx, OWNER, reserved)?);
        assert_eq!(stored(tx).state, CheckoutState::Provisioning);
        for id in ["own", "handed-on"] {
            assert_eq!(worktree_of(tx, id).as_deref(), Some(PATH), "{id}");
        }
        Ok(())
    });
}
