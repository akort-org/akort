use std::sync::Arc;
use std::time::Duration;

use akort_daemon_kernel::clock::SystemClock;
use akort_daemon_kernel::storage::{OpenOptions, Store};
use akort_daemon_kernel::test_support::TempDir;
use akort_daemon_mission::mission::completion::{Cause, finish, reopen};
use akort_daemon_workspace::design::gate::{DesignSource, NativeBindingMeta, attach_design};
use akort_proto::v1::AgentState::{self, Done, Failed, Running, Stopped, Waiting};
use chrono::{DateTime, TimeZone, Utc};
use tokio::sync::Notify;

use super::*;
use crate::state::{DaemonState, NodeMeta, TurnEnd};
use crate::storage::run_detached;

mod removal;

const MISSION: &str = "m1";
const PARENT: &str = "lead";
const OWNER: &str = "owner";
const SHARER: &str = "sharer";
const PATH: &str = "/work/trees/p1/owner";
const CWD: &str = "/work/trees/p1/owner/app";
const BRANCH: &str = "akort/m1/owner";
const BASE: &str = "1111111111111111111111111111111111111111";
const TIP: &str = "2222222222222222222222222222222222222222";
const GENERATION: u64 = 5;
const STALE: u64 = GENERATION - 1;

fn start() -> DateTime<Utc> {
    Utc.timestamp_opt(1_800_000_000, 0).unwrap()
}

/// Runs `body` in one transaction over a mission with a running lead.
fn in_mission(body: impl FnOnce(&mut Tx) -> Result<(), Rejection>) {
    run_detached(&mut DaemonState::default(), "env", start(), |tx| {
        tx.put(v1::Mission {
            r#ref: Some(tx.make_ref("missions", MISSION, 1)),
            project_id: "p1".into(),
            ..Default::default()
        });
        agent(tx, PARENT, None, Running);
        body(tx)
    })
    .expect("ledger")
    .expect("accepted");
}

/// An agent that has run a turn; `Running` leaves that turn open.
fn agent(tx: &mut Tx, id: &str, parent: Option<&str>, state: AgentState) {
    let meta = AgentMeta {
        mission_id: MISSION.into(),
        turn_settled: state != Running,
        last_turn_end: Some(TurnEnd::default()),
        ..Default::default()
    };
    tx.internal().agents.insert(id.into(), meta);
    tx.put(v1::Agent {
        r#ref: Some(tx.make_ref("agents", id, 1)),
        parent_id: parent.map(str::to_owned),
        thread_id: format!("thread-{id}"),
        title: format!("Title {id}"),
        state: Some(state as i32),
        ..Default::default()
    });
}

fn checkout(state: CheckoutState) -> AgentCheckout {
    AgentCheckout {
        state,
        generation: GENERATION,
        path: PATH.into(),
        cwd: CWD.into(),
        bound_root: "/work/repo".into(),
        branch: BRANCH.into(),
        base_branch: Some("feature".into()),
        base_sha: Some(BASE.into()),
        was_ready: state != CheckoutState::Provisioning,
        ..Default::default()
    }
}

fn owner_with(tx: &mut Tx, agent_state: AgentState, checkout: AgentCheckout) {
    agent(tx, OWNER, Some(PARENT), agent_state);
    set(tx, OWNER, checkout);
}

fn set(tx: &mut Tx, id: &str, checkout: AgentCheckout) {
    meta(tx, id).checkout = Some(checkout);
}

fn meta<'t>(tx: &'t mut Tx<'_>, id: &str) -> &'t mut AgentMeta {
    tx.internal().agents.get_mut(id).expect("agent")
}

fn sharer(tx: &mut Tx, state: AgentState) {
    agent(tx, SHARER, Some(PARENT), state);
    meta(tx, SHARER).checkout_from = Some(OWNER.into());
}

fn stored(tx: &Tx) -> AgentCheckout {
    checkout_of(tx, OWNER).cloned().expect("checkout")
}

fn state_of(tx: &Tx, id: &str) -> Option<AgentState> {
    tx.get::<v1::Agent>(id).and_then(agent_state)
}

fn inbox(tx: &Tx, id: &str) -> Vec<String> {
    let wakes = tx.internal_ref().agents[id].system_inbox.iter();
    wakes.map(|wake| wake.text.clone()).collect()
}

fn markers(tx: &Tx, id: &str) -> Vec<String> {
    let rows = tx.transcripts();
    let ids = rows.thread_item_ids(&format!("thread-{id}")).expect("ids");
    ids.iter()
        .filter_map(|id| match rows.get(id).expect("readable")?.body {
            Some(v1::transcript_item::Body::Marker(marker)) => Some(marker.label),
            _ => None,
        })
        .collect()
}

fn plan(base: &str, base_branch: Option<&str>, branch: &str) -> Plan {
    Plan {
        path: PATH.into(),
        cwd: CWD.into(),
        bound_root: "/work/repo".into(),
        branch: branch.into(),
        base_sha: base.into(),
        base_branch: base_branch.map(str::to_owned),
    }
}

#[test]
fn a_result_for_an_older_generation_or_another_state_writes_nothing() {
    use CheckoutState::{Failed, Provisioning, Ready, Removed, Removing};
    type Step = fn(&mut Tx, u64) -> Result<bool, Rejection>;
    let steps: [(&str, &[CheckoutState], Step); 7] = [
        ("store_plan", &[Provisioning], |tx, generation| {
            store_plan(tx, OWNER, generation, plan("other", None, "other"))
        }),
        ("ready", &[Provisioning], |tx, generation| {
            ready(tx, OWNER, generation, Created::default())
        }),
        ("failed", &[Provisioning], |tx, generation| {
            failed(tx, OWNER, generation, "no")
        }),
        ("keep", &[Ready, Removing], |tx, generation| {
            keep(tx, OWNER, generation, "dirty")
        }),
        ("reserve", &[Ready], |tx, generation| {
            reserve(tx, OWNER, generation).map(|reserved| reserved.is_some())
        }),
        ("store_tip", &[Removing], |tx, generation| {
            store_tip(tx, OWNER, generation, TIP)
        }),
        ("removed", &[Removing], |tx, generation| {
            removed(tx, OWNER, generation)
        }),
    ];
    for (name, expected, step) in steps {
        for state in [Provisioning, Ready, Removing, Removed, Failed] {
            in_mission(|tx| {
                let before = AgentCheckout {
                    tip_sha: Some(TIP.into()),
                    ..checkout(state)
                };
                owner_with(tx, Done, before.clone());
                meta(tx, OWNER).ended_at_ms = Some(0);
                assert!(!step(tx, STALE)?, "{name} {state:?}");
                assert_eq!(stored(tx), before, "{name} {state:?}");
                assert!(markers(tx, OWNER).is_empty(), "{name} {state:?}");
                let fits = expected.contains(&state);
                assert_eq!(step(tx, GENERATION)?, fits, "{name} {state:?}");
                if !fits {
                    assert_eq!(stored(tx), before, "{name} {state:?}");
                }
                Ok(())
            });
        }
    }
}

#[test]
fn a_plan_is_stored_without_a_new_generation_and_its_base_only_once() {
    in_mission(|tx| {
        let origin = AgentCheckout {
            generation: GENERATION,
            ..Default::default()
        };
        owner_with(tx, Running, origin);
        let first = plan(BASE, Some("feature"), BRANCH);
        assert!(store_plan(tx, OWNER, GENERATION, first)?);
        let planned = stored(tx);
        assert_eq!(planned.generation, GENERATION);
        assert_eq!((planned.path.as_str(), planned.cwd.as_str()), (PATH, CWD));
        assert!(store_plan(
            tx,
            OWNER,
            GENERATION,
            plan(TIP, Some("main"), "x")
        )?);
        assert_eq!(stored(tx), planned);
        Ok(())
    });
}

#[test]
fn a_detached_base_stays_detached() {
    in_mission(|tx| {
        let origin = AgentCheckout {
            generation: GENERATION,
            ..Default::default()
        };
        owner_with(tx, Running, origin);
        assert!(store_plan(tx, OWNER, GENERATION, plan(BASE, None, BRANCH))?);
        assert!(store_plan(
            tx,
            OWNER,
            GENERATION,
            plan(BASE, Some("main"), BRANCH)
        )?);
        assert_eq!(stored(tx).base_branch, None);
        Ok(())
    });
}

#[test]
fn a_new_worktree_is_named_on_lanes_and_told_to_its_agent_and_parent() {
    in_mission(|tx| {
        owner_with(tx, Running, checkout(CheckoutState::Provisioning));
        for (id, owner, kind, worktree) in [
            ("bare", OWNER, v1::PlanNodeKind::Lane, None),
            ("named", OWNER, v1::PlanNodeKind::Lane, Some("/elsewhere")),
            ("foreign", PARENT, v1::PlanNodeKind::Lane, None),
            ("seam", OWNER, v1::PlanNodeKind::Seam, None),
        ] {
            tx.put(v1::PlanNode {
                id: id.into(),
                owner: owner.into(),
                kind: Some(kind as i32),
                structural_revision: 3,
                worktree_ref: worktree.map(|path| tx.make_ref("worktree", path, 0)),
                ..Default::default()
            });
        }
        let created = Created {
            uncommitted: 2,
            submodules: true,
            filters: true,
            head: None,
        };
        assert!(ready(tx, OWNER, GENERATION, created)?);

        let now = stored(tx);
        assert_eq!(now.state, CheckoutState::Ready);
        assert_eq!(now.generation, GENERATION + 1);
        assert!(now.was_ready);
        let worktree = |id: &str| {
            let node = tx.get::<v1::PlanNode>(id).expect("node");
            assert_eq!(node.structural_revision, 3, "{id}");
            node.worktree_ref
                .as_ref()
                .map(|worktree| (worktree.kind.clone(), worktree.id.clone()))
        };
        let named = |path: &str| Some(("worktree".to_owned(), path.to_owned()));
        assert_eq!(worktree("bare"), named(PATH));
        assert_eq!(worktree("named"), named("/elsewhere"));
        assert_eq!(worktree("foreign"), None);
        assert_eq!(worktree("seam"), None);

        let told = inbox(tx, OWNER);
        assert_eq!(told.len(), 1);
        assert!(
            told[0].contains(BRANCH) && told[0].contains(BASE),
            "{told:?}"
        );
        let parent = inbox(tx, PARENT);
        assert_eq!(parent.len(), 1);
        for text in [&told[0], &parent[0]] {
            for part in ["2 uncommitted files", "submodules", "Git LFS"] {
                assert!(text.contains(part), "{part}: {text}");
            }
        }
        Ok(())
    });
}

#[test]
fn a_parent_hears_nothing_when_nothing_was_left_out() {
    in_mission(|tx| {
        owner_with(tx, Running, checkout(CheckoutState::Provisioning));
        assert!(ready(tx, OWNER, GENERATION, Created::default())?);
        assert!(inbox(tx, PARENT).is_empty());
        Ok(())
    });
}

#[test]
fn a_folder_that_was_deleted_is_reported_with_its_commit_and_what_was_lost() {
    for (head, named) in [
        (Some(TIP), format!("at commit {TIP}")),
        (None, "its commit could not be read".to_owned()),
    ] {
        in_mission(|tx| {
            let gone = AgentCheckout {
                was_ready: true,
                ..checkout(CheckoutState::Provisioning)
            };
            owner_with(tx, Running, gone);
            let created = Created {
                head: head.map(str::to_owned),
                ..Default::default()
            };
            assert!(ready(tx, OWNER, GENERATION, created)?);
            for id in [OWNER, PARENT] {
                let told = inbox(tx, id).join("\n");
                for part in [
                    "was deleted",
                    BRANCH,
                    &named,
                    "uncommitted changes are lost",
                ] {
                    assert!(told.contains(part), "{part}: {told}");
                }
                assert!(!told.contains(BASE), "the base is not the commit it is at");
            }
            Ok(())
        });
    }
}

#[test]
fn a_worktree_without_a_plan_cannot_become_ready() {
    in_mission(|tx| {
        let unplanned = AgentCheckout {
            generation: GENERATION,
            ..Default::default()
        };
        owner_with(tx, Running, unplanned.clone());
        assert!(ready(tx, OWNER, GENERATION, Created::default()).is_err());
        assert_eq!(stored(tx), unplanned);
        Ok(())
    });
}

#[test]
fn a_notice_neither_reopens_an_ended_agent_nor_starts_one_that_never_ran() {
    in_mission(|tx| {
        for state in [Done, Failed, Stopped] {
            owner_with(tx, state, checkout(CheckoutState::Provisioning));
            assert!(ready(tx, OWNER, GENERATION, Created::default())?);
            assert_eq!(state_of(tx, OWNER), Some(state));
            assert!(inbox(tx, OWNER).is_empty(), "{state:?}");
        }
        assert!(markers(tx, OWNER).is_empty());

        owner_with(tx, Waiting, checkout(CheckoutState::Provisioning));
        meta(tx, OWNER).last_turn_end = None;
        assert!(ready(tx, OWNER, GENERATION, Created::default())?);
        assert!(inbox(tx, OWNER).is_empty());
        assert_eq!(meta(tx, OWNER).wake_retry_at_ms, None);
        assert_eq!(markers(tx, OWNER).len(), 1);

        owner_with(tx, Waiting, checkout(CheckoutState::Provisioning));
        assert!(ready(tx, OWNER, GENERATION, Created::default())?);
        assert_eq!(inbox(tx, OWNER).len(), 1);
        assert!(meta(tx, OWNER).wake_retry_at_ms.is_some());
        assert_eq!(meta(tx, OWNER).wake_send, None, "no turn starts here");
        Ok(())
    });
}

#[test]
fn a_failure_is_stored_and_marked_and_does_not_end_the_agent() {
    in_mission(|tx| {
        owner_with(tx, Running, checkout(CheckoutState::Provisioning));
        assert!(failed(tx, OWNER, GENERATION, "branch akort/x is not ours")?);
        let now = stored(tx);
        assert_eq!(now.state, CheckoutState::Failed);
        assert_eq!(now.generation, GENERATION + 1);
        assert_eq!(now.error.as_deref(), Some("branch akort/x is not ours"));
        assert_eq!(state_of(tx, OWNER), Some(Running));
        let marked = markers(tx, OWNER);
        assert!(marked.len() == 1 && marked[0].contains("akort/x"));
        Ok(())
    });
}

#[test]
fn ten_checks_with_one_reason_leave_one_marker() {
    in_mission(|tx| {
        owner_with(tx, Done, checkout(CheckoutState::Ready));
        for _ in 0..10 {
            assert!(keep(tx, OWNER, GENERATION, "2 modified files")?);
        }
        assert_eq!(markers(tx, OWNER).len(), 1);
        assert!(keep(tx, OWNER, GENERATION, "not merged")?);
        assert_eq!(markers(tx, OWNER).len(), 2);
        assert_eq!(stored(tx).generation, GENERATION);
        assert_eq!(stored(tx).kept.as_deref(), Some("not merged"));
        assert_eq!(state_of(tx, OWNER), Some(Done));
        assert!(inbox(tx, OWNER).is_empty());
        Ok(())
    });
}

#[test]
fn a_refused_removal_returns_to_ready_without_its_old_tip() {
    in_mission(|tx| {
        let removing = AgentCheckout {
            tip_sha: Some(TIP.into()),
            kept: Some("not merged".into()),
            ..checkout(CheckoutState::Removing)
        };
        owner_with(tx, Done, removing);
        assert!(keep(tx, OWNER, GENERATION, "not merged")?);
        let now = stored(tx);
        assert_eq!(now.state, CheckoutState::Ready);
        assert_eq!(now.generation, GENERATION + 1);
        assert_eq!(now.tip_sha, None);
        assert!(markers(tx, OWNER).is_empty(), "the reason is not new");
        Ok(())
    });
}

#[test]
fn due_lists_open_work_in_owner_order_and_brings_wanted_ones_back() {
    use CheckoutState::{Failed, Provisioning, Ready, Removed, Removing};
    in_mission(|tx| {
        for (id, agent_state, state) in [
            ("a", Waiting, Removed),
            ("b", Done, Removed),
            ("c", Running, Ready),
            ("d", Done, Removing),
            ("e", Running, Provisioning),
            ("f", Running, Failed),
        ] {
            agent(tx, id, Some(PARENT), agent_state);
            set(tx, id, checkout(state));
        }
        let jobs = due(tx)?;
        let listed: Vec<_> = jobs
            .iter()
            .map(|job| {
                (
                    job.owner.as_str(),
                    job.checkout.state,
                    job.checkout.generation,
                )
            })
            .collect();
        assert_eq!(
            listed,
            [
                ("a", Provisioning, GENERATION + 1),
                ("d", Removing, GENERATION),
                ("e", Provisioning, GENERATION),
            ]
        );
        assert!(
            jobs.iter()
                .all(|job| job.project_id == "p1" && job.mission_id == MISSION)
        );
        Ok(())
    });
}

#[test]
fn the_source_is_the_effective_folder_of_the_agent_it_names() {
    use CheckoutState::{Failed, Provisioning, Ready, Removed, Removing};
    in_mission(|tx| {
        owner_with(tx, Running, checkout(Ready));
        sharer(tx, Running);
        agent(tx, "child", Some(OWNER), Running);
        let job = |origin: CheckoutOrigin| Job {
            owner: "child".into(),
            mission_id: MISSION.into(),
            project_id: "p1".into(),
            checkout: AgentCheckout {
                origin,
                ..Default::default()
            },
        };
        let from = |id: &str| job(CheckoutOrigin::Agent(id.into()));
        assert_eq!(
            source(tx, &job(CheckoutOrigin::ProjectHead)),
            Source::ProjectHead
        );
        assert_eq!(source(tx, &from(PARENT)), Source::ProjectHead);
        for id in [OWNER, SHARER] {
            assert_eq!(source(tx, &from(id)), Source::Folder { path: CWD.into() });
        }
        for state in [Provisioning, Removing] {
            set(tx, OWNER, checkout(state));
            assert_eq!(source(tx, &from(SHARER)), Source::Wait, "{state:?}");
        }
        let mut gone = checkout(Removed);
        gone.tip_sha = Some(TIP.into());
        set(tx, OWNER, gone);
        let commit = Source::Commit {
            sha: TIP.into(),
            branch: BRANCH.into(),
        };
        assert_eq!(source(tx, &from(OWNER)), commit);
        set(tx, OWNER, checkout(Failed));
        for (id, named) in [(OWNER, OWNER), ("nobody", "nobody"), ("child", "child")] {
            if id == "child" {
                set(tx, "child", checkout(Provisioning));
            }
            match source(tx, &from(id)) {
                Source::Refused { reason } => assert!(reason.contains(named), "{reason}"),
                other => panic!("{id}: {other:?}"),
            }
        }
        Ok(())
    });
}

#[test]
fn one_pass_over_the_agents_answers_like_wanted() {
    for (owner, shared) in [
        (Running, Done),
        (Done, Waiting),
        (Done, Done),
        (Failed, Stopped),
        (Stopped, Running),
    ] {
        in_mission(|tx| {
            owner_with(tx, owner, checkout(CheckoutState::Ready));
            sharer(tx, shared);
            let listed = wanted_owners(tx).contains(OWNER);
            assert_eq!(listed, still_wanted(tx, OWNER), "{owner:?} {shared:?}");
            Ok(())
        });
    }
}

#[test]
fn an_ending_records_its_time_and_a_reopening_clears_it() {
    in_mission(|tx| {
        agent(tx, OWNER, Some(PARENT), Waiting);
        let ended_at = tx.now.timestamp_millis();
        finish(tx, OWNER, Done, None)?;
        assert_eq!(meta(tx, OWNER).ended_at_ms, Some(ended_at));

        tx.now += chrono::Duration::hours(1);
        let mut agent = tx.get::<v1::Agent>(OWNER).cloned().expect("agent");
        agent.overlay = Some(v1::ReconnectingOverlay::default());
        tx.put(agent);
        finish(tx, OWNER, Done, None)?;
        assert_eq!(meta(tx, OWNER).ended_at_ms, Some(ended_at), "overlay only");

        assert!(reopen(tx, OWNER, Cause::Message)?);
        assert_eq!(meta(tx, OWNER).ended_at_ms, None);
        Ok(())
    });
}

#[tokio::test]
async fn every_change_a_waiting_send_can_see_wakes_the_outbox() {
    type Step = fn(&mut Tx) -> Result<bool, Rejection>;
    let steps: [(CheckoutState, Step); 3] = [
        (CheckoutState::Provisioning, |tx| {
            ready(tx, OWNER, GENERATION, Created::default())
        }),
        (CheckoutState::Provisioning, |tx| {
            failed(tx, OWNER, GENERATION, "no")
        }),
        (CheckoutState::Removing, |tx| {
            keep(tx, OWNER, GENERATION, "not merged")
        }),
    ];
    for (state, step) in steps {
        let dir = TempDir::new("checkout-ledger-wake");
        let woken = Arc::new(Notify::new());
        let options = OpenOptions {
            state_dir: &dir.0,
            environment_id: Some("env"),
            clock: Arc::new(SystemClock),
            outbox_notify: woken.clone(),
            mesh: Default::default(),
        };
        let store = Store::open(options, |_| Ok(())).expect("open store");
        let ran = store.run(move |writer| {
            writer.internal(move |tx| {
                agent(tx, PARENT, None, Running);
                owner_with(tx, Done, checkout(state));
                step(tx)
            })
        });
        let changed = ran.await.expect("run").expect("storage").expect("accepted");
        assert!(changed, "{state:?}");
        let wake = tokio::time::timeout(Duration::from_secs(10), woken.notified());
        wake.await.expect("the outbox is woken");
        store.shutdown();
    }
}
