//! Commands in their project's slice: the gate, what is left after a command, and recovery.

use std::io::{BufRead, BufReader, Write};
use std::process::Stdio;
use std::sync::atomic::Ordering;

use akort_daemon_containment::resources::LaunchPrefix;

use super::super::super::run_command::CommandLine;
use super::*;

mod rig;
use rig::{PROJECT, Rig, recovery_events, within};

#[tokio::test]
async fn a_leftover_of_a_successful_command_is_ended_before_anything_else_happens() {
    let rig = Rig::supported("leftover").await;
    let leftover = format!(
        "(sleep 1; touch late.txt) & echo $! >> {}",
        rig.path("pids").display()
    );
    let claim = rig.claim(&[&leftover, "sleep 2; test ! -e late.txt"]).await;
    let outcome = rig.run(&claim).await.expect("verdict");
    assert!(outcome.passed, "{outcome:?}");
    let ended = rig.folders.ended.lock().expect("ended").clone();
    assert_eq!(ended.len(), 2, "one scope per command: {ended:?}");
    assert_ne!(ended[0].unit, ended[1].unit);
    assert!(ended.iter().all(|end| end.snapshot_exists), "{ended:?}");
    assert!(rig.folders.scopes().is_empty());
    assert_eq!(rig.open_rows().await, 0);
    assert!(!rig.snapshot(&claim).exists());
    rig.daemon.shutdown();
}

#[tokio::test]
async fn a_scope_that_cannot_be_ended_keeps_snapshot_and_claim_until_recovery_ends_it() {
    let rig = Rig::supported("stuck").await;
    let claim = rig.claim(&["true", "touch ../second"]).await;
    let attempt = claim.spec.attempt_id.clone();
    rig.folders.stuck.store(true, Ordering::Release);
    let error = rig.run(&claim).await.expect_err("no verdict");
    assert!(error.message().contains("may still run"), "{error}");
    assert!(!rig.path("verify/wt/second").exists());
    assert!(!in_flight().contains(&attempt), "recovery may take it over");
    for pass in 0..2 {
        assert!(rig.snapshot(&claim).exists(), "pass {pass}");
        assert_eq!(outbox_state(&rig.daemon, &attempt).await, "claimed");
        assert_eq!(rig.open_rows().await, 1, "pass {pass}");
        rig.recover().await;
    }
    assert!(recovery_events(&attempt).is_empty());

    rig.folders.stuck.store(false, Ordering::Release);
    rig.recover().await;
    assert_eq!(recovery_events(&attempt), ["clean", "requeue"]);
    assert_eq!(outbox_state(&rig.daemon, &attempt).await, "pending");
    assert!(!rig.snapshot(&claim).exists());
    assert_eq!(rig.open_rows().await, 0);
    rig.daemon.shutdown();
}

#[tokio::test]
async fn recovery_ends_the_scopes_of_every_generation_first() {
    let rig = Rig::supported("generations").await;
    let claim = rig.claim(&[]).await;
    let attempt = claim.spec.attempt_id.clone();
    in_flight().remove(&attempt);
    let id = uuid::Uuid::parse_str(&attempt).expect("uuid");
    let (with_row, without_row) = (rig.names.verify(id, 1, 0), rig.names.verify(id, 2, 0));
    rig.folders.add(&with_row);
    rig.folders.add(&without_row);
    fs::create_dir_all(rig.snapshot(&claim)).expect("snapshot");
    rig.sql(format!(
        "INSERT INTO resource_scopes (launch_id, kind, project_id, attempt_id, generation, command_index, unit, started_at)
         VALUES ('planted', 'verify', '{PROJECT}', '{attempt}', 1, 0, '{with_row}', '2027-01-01T00:00:00.000000000Z');
         UPDATE outbox SET claim_generation = 3 WHERE intent_key = '{}';",
        intent_key(&attempt)
    ))
    .await;

    rig.recover().await;
    let ended = rig.folders.ended.lock().expect("ended").clone();
    let units: BTreeSet<&str> = ended.iter().map(|end| end.unit.as_str()).collect();
    assert_eq!(units, BTreeSet::from([&*with_row, &*without_row]));
    for end in &ended {
        assert!(end.snapshot_exists && end.events.is_empty(), "{end:?}");
    }
    assert_eq!(recovery_events(&attempt), ["clean", "requeue"]);
    assert_eq!(outbox_state(&rig.daemon, &attempt).await, "pending");
    assert_eq!(rig.open_rows().await, 0);
    rig.daemon.shutdown();
}

#[tokio::test]
async fn a_journaled_outcome_is_not_settled_while_a_scope_of_the_attempt_lives() {
    let rig = Rig::supported("journaled").await;
    let claim = rig.claim(&["true"]).await;
    let attempt = claim.spec.attempt_id.clone();
    assert!(rig.run(&claim).await.expect("verdict").passed);
    let id = uuid::Uuid::parse_str(&attempt).expect("uuid");
    rig.folders.add(&rig.names.verify(id, 1, 7));
    rig.folders.stuck.store(true, Ordering::Release);
    rig.recover().await;
    assert_eq!(attestation(&rig.daemon).passed, None);
    assert_eq!(outbox_state(&rig.daemon, &attempt).await, "claimed");
    rig.folders.stuck.store(false, Ordering::Release);
    rig.recover().await;
    assert_eq!(attestation(&rig.daemon).passed, Some(true));
    assert!(
        recovery_events(&attempt).is_empty(),
        "settled without a rerun"
    );
    rig.daemon.shutdown();
}

#[tokio::test]
async fn the_sweep_keeps_the_snapshot_of_a_retired_attempt_until_its_scope_is_gone() {
    let rig = Rig::supported("retired").await;
    let claim = rig.claim(&["true"]).await;
    rig.folders.stuck.store(true, Ordering::Release);
    rig.run(&claim).await.expect_err("no verdict");
    rig.sql(format!(
        "UPDATE outbox SET state = 'done' WHERE intent_key = '{}'",
        intent_key(&claim.spec.attempt_id)
    ))
    .await;
    rig.recover().await;
    assert!(rig.snapshot(&claim).exists());
    rig.folders.stuck.store(false, Ordering::Release);
    rig.recover().await;
    assert!(!rig.snapshot(&claim).exists());
    assert_eq!(rig.open_rows().await, 0);
    rig.daemon.shutdown();
}

#[tokio::test]
async fn the_gate_stays_closed_when_the_claim_moved_on() {
    let rig = Rig::supported("moved-on").await;
    let marker = rig.path("ran");
    let claim = rig.claim(&[&format!("touch {}", marker.display())]).await;
    rig.sql(format!(
        "UPDATE outbox SET claim_generation = claim_generation + 1 WHERE intent_key = '{}'",
        intent_key(&claim.spec.attempt_id)
    ))
    .await;
    let error = rig.run(&claim).await.expect_err("no verdict");
    assert!(error.message().contains("the claim moved on"), "{error}");
    assert!(!marker.exists());
    assert_eq!(rig.open_rows().await, 0);
    rig.daemon.shutdown();
}

#[test]
fn the_launcher_runs_nothing_when_its_starter_dies_at_the_gate() {
    let root = TempDir::new("gate");
    let marker = root.0.join("ran");
    let command = shell(&format!("touch {}", marker.display()));
    let line = CommandLine {
        command: &command,
        dir: &root.0,
        target_dir: &root.0,
    };
    let prefix = LaunchPrefix {
        argv: vec!["/usr/bin/env".into()],
        env: Vec::new(),
    };
    for (word, code, ran) in [("", 95, false), ("no\n", 95, false), ("go\n", 0, true)] {
        let mut process = line
            .process(Some((&prefix, Path::new("/bin/sh"))))
            .expect("process");
        let mut child = process.stderr(Stdio::null()).spawn().expect("launcher");
        let mut report = BufReader::new(child.stdout.take().expect("report"));
        let mut ready = String::new();
        report.read_line(&mut ready).expect("ready");
        assert_eq!(ready, "ready\n");
        let mut gate = child.stdin.take().expect("gate");
        gate.write_all(word.as_bytes()).expect("word");
        drop(gate);
        let status = child.wait().expect("exit");
        assert_eq!(
            (status.code(), marker.exists()),
            (Some(code), ran),
            "{word:?}"
        );
    }
}

#[tokio::test]
async fn a_failed_launcher_is_an_error_and_a_failed_command_is_a_verdict() {
    let rig = Rig::supported("verdicts").await;
    for script in ["exit 1", "exit 95", "kill -9 $$"] {
        let claim = rig.claim(&[script]).await;
        let outcome = rig.run(&claim).await.expect("verdict");
        assert_eq!(
            outcome.reason.as_deref(),
            Some("COMMAND_FAILED:0"),
            "{script}"
        );
    }
    fs::write(rig.path("broken"), "").expect("break the launcher");
    let claim = rig.claim(&["true"]).await;
    let error = rig.run(&claim).await.expect_err("no verdict");
    assert!(
        error.message().contains("Failed to connect to bus"),
        "{error}"
    );
    assert_eq!(
        outbox_state(&rig.daemon, &claim.spec.attempt_id).await,
        "claimed"
    );
    assert_eq!(attestation(&rig.daemon).passed, None);
    rig.daemon.shutdown();
}

#[tokio::test]
async fn a_shutdown_ends_a_running_command_without_a_verdict() {
    let rig = Rig::supported("stop").await;
    let marker = rig.path("ran");
    let claim = rig
        .claim(&[&format!("touch {}; exec sleep 50", marker.display())])
        .await;
    let stop = async {
        while !marker.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        rig.daemon.signal_shutdown();
    };
    let limit = Duration::from_secs(20);
    let (ran, ()) = tokio::time::timeout(limit, async { tokio::join!(rig.run(&claim), stop) })
        .await
        .expect("stops long before the command would end");
    let error = ran.expect_err("no verdict");
    assert!(error.message().contains("akortd is stopping"), "{error}");
    assert!(rig.folders.scopes().is_empty());
    rig.daemon.shutdown();
}

#[tokio::test]
async fn without_memory_groups_commands_run_unless_the_project_has_a_limit() {
    let free = Rig::unsupported("unplaced", 0).await;
    let marker = free.path("ran");
    let claim = free.claim(&[&format!("touch {}", marker.display())]).await;
    assert!(free.run(&claim).await.expect("verdict").passed);
    assert!(marker.exists());
    assert_eq!(free.open_rows().await, 0);
    free.daemon.shutdown();

    let limited = Rig::unsupported("limited", 2048).await;
    let marker = limited.path("ran");
    let claim = limited
        .claim(&[&format!("touch {}", marker.display())])
        .await;
    let outcome = limited.run(&claim).await.expect("settles");
    let reason = outcome.reason.expect("reason");
    assert!(reason.starts_with(MEMORY_LIMIT_UNAVAILABLE), "{reason}");
    assert!(!outcome.passed && !marker.exists());
    assert!(!limited.snapshot(&claim).exists());
    limited.daemon.shutdown();
}

#[tokio::test]
async fn a_lane_without_a_project_fails_without_running() {
    let rig = Rig::supported("no-project").await;
    rig.daemon
        .host(|tx| {
            let mut mission = tx
                .get::<v1::Mission>("mission-verify")
                .cloned()
                .expect("mission");
            mission.project_id.clear();
            tx.put(mission);
            Ok(())
        })
        .await
        .expect("host")
        .expect("mission");
    verify(&rig.daemon, &rig.base, &rig.head).await;
    let outcome = within(run_one(&rig.daemon, &rig.config, StopAt::Settled))
        .await
        .expect("run")
        .expect("claimed");
    assert_eq!(outcome.reason.as_deref(), Some(PROJECT_UNKNOWN));
    assert_eq!(attestation(&rig.daemon).passed, Some(false));
    assert!(rig.folders.ended.lock().expect("ended").is_empty());
    rig.daemon.shutdown();
}
