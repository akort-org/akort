use super::*;
use crate::daemon::{AkortDaemon, DaemonConfig};
use crate::error::{DaemonError, Rejection, issue};
use crate::state::DaemonState;
use crate::storage::{Tx, run_detached};
use crate::transcript::test_support::{Rng, row};

const THREADS: [&str; 5] = ["", "a", "a ", "b", "c"];

fn agent(id: &str, thread_id: &str) -> v1::Agent {
    v1::Agent {
        r#ref: Some(v1::Ref {
            kind: "agents".into(),
            id: id.into(),
            ..Default::default()
        }),
        thread_id: thread_id.into(),
        ..Default::default()
    }
}

/// The index holds exactly what the rows say, and both lookups answer as the scan they replaced.
fn assert_exact(state: &DaemonState) {
    let table = &state.tables.agents;
    let mut recount = Secondary::new();
    for (id, agent) in table {
        let keys = recount.entry(agent.thread_id.clone()).or_default();
        keys.insert(id.clone());
    }
    assert_eq!(table.by_thread, recount);
    for thread_id in THREADS.into_iter().chain(["missing"]) {
        let scanned = table
            .iter()
            .find(|(_, agent)| agent.thread_id == thread_id)
            .map(|(id, _)| id.as_str());
        let canonical = crate::authz::canonical_thread_agent(state, thread_id);
        assert_eq!(canonical, scanned, "{thread_id:?}");
        let event = v1::event::Change::TranscriptItem(row("r", thread_id, 1));
        let entities = crate::stream::event_scope(state, &event).entities;
        let owner = entities.get(1).map(String::as_str);
        assert_eq!(owner, scanned, "{thread_id:?}");
    }
}

fn churn(tx: &mut Tx, rng: &mut Rng, depth: u32) {
    for _ in 0..10 {
        let id = format!("agent-{}", rng.below(8));
        match rng.below(6) {
            0 | 1 => {
                tx.remove::<v1::Agent>(&id);
            }
            2 if depth < 3 => {
                let before = tx.state().tables.agents.clone();
                let undo = rng.below(2) == 0;
                let outcome = tx.savepoint(|tx| {
                    churn(tx, rng, depth + 1);
                    if undo {
                        return Err(DaemonError::Invalid("undo".into()));
                    }
                    Ok(())
                });
                assert_eq!(outcome.expect("usable").is_err(), undo);
                if undo {
                    let table = &tx.state().tables.agents;
                    assert_eq!(table.rows, before.rows);
                    assert_eq!(table.by_thread, before.by_thread);
                }
            }
            _ => {
                let thread_id = THREADS[rng.below(THREADS.len() as u64) as usize];
                tx.put(agent(&id, thread_id));
            }
        }
        assert_exact(tx.state());
    }
}

#[test]
fn the_index_follows_every_edit_and_rollback_like_a_scan() {
    let mut state = DaemonState::default();
    let mut run = |decide: &mut dyn FnMut(&mut Tx) -> Result<(), Rejection>| {
        let before = state.tables.agents.clone();
        let decided = run_detached(&mut state, "env", chrono::Utc::now(), |tx| decide(tx));
        assert_exact(&state);
        if decided.expect("run").is_err() {
            assert_eq!(state.tables.agents.rows, before.rows);
            assert_eq!(state.tables.agents.by_thread, before.by_thread);
        }
    };
    for seed in 1..=10 {
        let mut rng = Rng(seed * 0x9e37_79b9);
        run(&mut |tx| {
            churn(tx, &mut rng, 0);
            Ok(())
        });
        run(&mut |tx| {
            churn(tx, &mut rng, 0);
            Err(issue(v1::IssueCode::Unsupported))
        });
    }
}

#[test]
fn the_lowest_agent_wins_a_shared_thread_and_its_successor_follows() {
    let mut table = IndexedAgentTable::default();
    for id in ["m", "z", "a"] {
        table.insert(id.into(), agent(id, "shared"));
    }
    assert_eq!(table.on_thread("shared"), Some("a"));
    table.insert("a".into(), agent("a", ""));
    assert_eq!(table.on_thread("shared"), Some("m"));
    assert_eq!(table.on_thread(""), Some("a"));
    table.remove("m");
    assert_eq!(table.on_thread("shared"), Some("z"));
    table.remove("z");
    assert_eq!(table.on_thread("shared"), None);
    assert_eq!(table.by_thread.len(), 1, "no empty bucket stays");
}

/// Agents reached while one row is appended and committed on the last agent's thread.
async fn visited_by_append(agents: usize) -> usize {
    let dir = std::env::temp_dir().join(format!("akort-agents-{}", uuid::Uuid::now_v7()));
    let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).expect("open daemon");
    let last = format!("agent-{agents:06}");
    let appended = daemon.store.run(move |writer| {
        let seeded = writer.internal(|tx| {
            for n in 1..=agents {
                let id = format!("agent-{n:06}");
                tx.put(agent(&id, &format!("thread-{id}")));
            }
            Ok(())
        });
        seeded.expect("seed").expect("accepted");
        VISITED.set(0);
        let thread_id = format!("thread-{last}");
        let appended = writer.internal(|tx| {
            let newest = tx.transcripts().max_ordinal(&thread_id).expect("newest");
            tx.put(row("appended", &thread_id, newest + 1));
            Ok(())
        });
        appended.expect("append").expect("accepted");
        VISITED.get()
    });
    let visited = appended.await.expect("writer job");
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
    visited
}

#[tokio::test]
async fn an_append_reaches_the_same_agents_however_many_exist() {
    assert_eq!(visited_by_append(10).await, 1);
    assert_eq!(visited_by_append(2_000).await, 1);
}
