use std::sync::Arc;

use akort_daemon_kernel::clock::SystemClock;
use akort_daemon_kernel::storage::{OpenOptions, Store};
use akort_daemon_kernel::test_support::TempDir;
use akort_proto::v1;
use tokio::sync::Notify;

use super::*;
use crate::state::{AgentMeta, MissionMeta};

fn open_store(dir: &TempDir) -> Store {
    let options = OpenOptions {
        state_dir: &dir.0,
        environment_id: Some("env"),
        clock: Arc::new(SystemClock),
        outbox_notify: Arc::new(Notify::new()),
        mesh: Default::default(),
    };
    Store::open(options, |_| Ok(())).expect("open store")
}

fn activity_rows(store: &Store) -> Vec<v1::ActivityEvent> {
    store
        .state
        .read()
        .tables
        .activity
        .values()
        .cloned()
        .collect()
}

fn seed_mission_with_lead(tx: &mut Tx, project_id: &str, mission_id: &str, lead_id: &str) {
    tx.put(v1::Project {
        r#ref: Some(tx.make_ref("projects", project_id, 1)),
        name: "Atlas".to_owned(),
        ..Default::default()
    });
    let env = tx.env.to_owned();
    tx.internal().missions.insert(
        mission_id.to_owned(),
        MissionMeta {
            owner_epoch: 1,
            owner_environment_id: env,
            ..Default::default()
        },
    );
    tx.put(v1::Mission {
        r#ref: Some(tx.make_ref("missions", mission_id, 1)),
        project_id: project_id.to_owned(),
        root_id: lead_id.to_owned(),
        title: "Wave mission".to_owned(),
        pause_phase: Some(v1::PausePhase::Live as i32),
        owner_epoch: 1,
        ..Default::default()
    });
    tx.internal().agents.insert(
        lead_id.to_owned(),
        AgentMeta {
            mission_id: mission_id.to_owned(),
            turn_id: "turn-init".to_owned(),
            turn_generation: 1,
            turn_settled: true,
            ..Default::default()
        },
    );
    tx.put(v1::Agent {
        r#ref: Some(tx.make_ref("agents", lead_id, 1)),
        parent_id: None,
        thread_id: format!("thread-{lead_id}"),
        title: "Lead".to_owned(),
        role_key: "coordinator".to_owned(),
        state: Some(AgentState::Waiting as i32),
        ..Default::default()
    });
    tx.put(v1::Pin {
        r#ref: Some(tx.make_ref("pins", lead_id, 1)),
        agent_id: lead_id.to_owned(),
        generation: 1,
        route: Some(v1::RouteTarget {
            harness_key: "codex".to_owned(),
            model_key: "gpt-5".to_owned(),
            ..Default::default()
        }),
        account_key: "acct-1".to_owned(),
        ..Default::default()
    });
}

fn spawn_wave_child(tx: &mut Tx, mission_id: &str, lead_id: &str, wave_id: &str, child_id: &str) {
    tx.internal().agents.insert(
        child_id.to_owned(),
        AgentMeta {
            mission_id: mission_id.to_owned(),
            turn_id: format!("turn-{child_id}"),
            turn_generation: 1,
            turn_settled: false,
            ..Default::default()
        },
    );
    tx.put(v1::Agent {
        r#ref: Some(tx.make_ref("agents", child_id, 1)),
        parent_id: Some(lead_id.to_owned()),
        wave_id: Some(wave_id.to_owned()),
        thread_id: format!("thread-{child_id}"),
        title: "Worker".to_owned(),
        role_key: "worker".to_owned(),
        state: Some(AgentState::Running as i32),
        ..Default::default()
    });
    on_member_spawned(tx, wave_id, child_id).expect("member spawned");
}

#[tokio::test]
async fn wave_finished_records_success_when_satisfied_and_warning_otherwise() {
    let dir = TempDir::new("wave-activity-severity");
    let store = open_store(&dir);

    let (ok_wave, fail_wave) = store
        .run(|writer| {
            writer.internal(|tx| {
                seed_mission_with_lead(tx, "proj-1", "m-1", "lead-1");
                let ok_wave = uuid::Uuid::now_v7().to_string();
                open_wave(
                    tx,
                    &v1::OpenWaveRequest {
                        wave_id: ok_wave.clone(),
                        parent_id: "lead-1".to_owned(),
                        expected_count: Some(1),
                        ..Default::default()
                    },
                )?;
                spawn_wave_child(tx, "m-1", "lead-1", &ok_wave, "child-ok");

                let fail_wave = uuid::Uuid::now_v7().to_string();
                open_wave(
                    tx,
                    &v1::OpenWaveRequest {
                        wave_id: fail_wave.clone(),
                        parent_id: "lead-1".to_owned(),
                        expected_count: Some(1),
                        failure_policy: Some(v1::WaveFailurePolicy::FailFast as i32),
                        ..Default::default()
                    },
                )?;
                spawn_wave_child(tx, "m-1", "lead-1", &fail_wave, "child-fail");
                Ok((ok_wave, fail_wave))
            })
        })
        .await
        .expect("run")
        .expect("storage")
        .expect("seed");

    store
        .run(|writer| {
            writer.internal(|tx| {
                crate::mission::completion::finish(tx, "child-ok", AgentState::Done, None)?;
                Ok(())
            })
        })
        .await
        .expect("run")
        .expect("storage")
        .expect("done");

    let rows = activity_rows(&store);
    let wave_rows: Vec<_> = rows
        .iter()
        .filter(|r| r.kind == Some(v1::ActivityKind::WaveFinished as i32))
        .collect();
    assert_eq!(wave_rows.len(), 1);
    assert_eq!(
        wave_rows[0].severity,
        Some(v1::ActivitySeverity::Success as i32)
    );
    assert_eq!(wave_rows[0].mission_id.as_deref(), Some("m-1"));
    assert_eq!(wave_rows[0].agent_id.as_deref(), Some("lead-1"));
    assert_eq!(wave_rows[0].detail, "satisfied");
    assert_eq!(
        wave_rows[0]
            .subject
            .as_ref()
            .map(|r| (r.kind.as_str(), r.id.as_str())),
        Some(("waves", ok_wave.as_str()))
    );

    store
        .run(|writer| {
            writer.internal(|tx| {
                crate::mission::completion::finish(tx, "child-fail", AgentState::Failed, None)?;
                Ok(())
            })
        })
        .await
        .expect("run")
        .expect("storage")
        .expect("fail");

    let rows = activity_rows(&store);
    let wave_rows: Vec<_> = rows
        .iter()
        .filter(|r| r.kind == Some(v1::ActivityKind::WaveFinished as i32))
        .collect();
    assert_eq!(wave_rows.len(), 2);
    assert_eq!(
        wave_rows[1].severity,
        Some(v1::ActivitySeverity::Warning as i32)
    );
    assert_eq!(wave_rows[1].detail, "failed_fast");
    assert_eq!(
        wave_rows[1]
            .subject
            .as_ref()
            .map(|r| (r.kind.as_str(), r.id.as_str())),
        Some(("waves", fail_wave.as_str()))
    );

    store.shutdown();
}

#[tokio::test]
async fn evaluating_a_finished_wave_twice_records_one_row() {
    let dir = TempDir::new("wave-activity-idempotent");
    let store = open_store(&dir);

    let wave_id = store
        .run(|writer| {
            writer.internal(|tx| {
                seed_mission_with_lead(tx, "proj-1", "m-1", "lead-1");
                let wave_id = uuid::Uuid::now_v7().to_string();
                open_wave(
                    tx,
                    &v1::OpenWaveRequest {
                        wave_id: wave_id.clone(),
                        parent_id: "lead-1".to_owned(),
                        expected_count: Some(1),
                        ..Default::default()
                    },
                )?;
                spawn_wave_child(tx, "m-1", "lead-1", &wave_id, "child-1");
                Ok(wave_id)
            })
        })
        .await
        .expect("run")
        .expect("storage")
        .expect("seed");

    store
        .run(|writer| {
            writer.internal(|tx| {
                crate::mission::completion::finish(tx, "child-1", AgentState::Done, None)?;
                Ok(())
            })
        })
        .await
        .expect("run")
        .expect("storage")
        .expect("child done");

    let wid = wave_id.clone();
    store
        .run(move |writer| {
            writer.internal(move |tx| {
                evaluate_barrier(tx, &wid)?;
                on_parent_resumed(tx, "lead-1")?;
                Ok(())
            })
        })
        .await
        .expect("run")
        .expect("storage")
        .expect("re-evaluate");

    let rows = activity_rows(&store);
    let wave_rows: Vec<_> = rows
        .iter()
        .filter(|r| r.kind == Some(v1::ActivityKind::WaveFinished as i32))
        .collect();
    assert_eq!(wave_rows.len(), 1);
    assert_eq!(
        wave_rows[0].severity,
        Some(v1::ActivitySeverity::Success as i32)
    );
    assert_eq!(wave_rows[0].detail, "satisfied");
    assert_eq!(
        wave_rows[0]
            .subject
            .as_ref()
            .map(|r| (r.kind.as_str(), r.id.as_str())),
        Some(("waves", wave_id.as_str()))
    );

    store.shutdown();
}
