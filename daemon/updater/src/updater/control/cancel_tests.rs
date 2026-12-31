//! Every state a cancel can meet, and exactly what it leaves.

use std::fmt::Write;
use std::sync::Arc;

use akort_daemon_kernel::storage::Store;
use akort_proto::v1::UpdatePhase;
use parking_lot::Mutex;

use super::claim::InPlace;
use super::runtime::PostCommitArm;
use super::test_support::{TempDir, candidate, draining_state, handoff_record, open_store};
use super::*;
use crate::updater::stage::{
    ARTIFACT_FILE_NAME, METADATA_FILE_NAME, StagedUpdate, UPDATES_DIR_NAME,
};

const A: &str = "9.0.0";
const B: &str = "9.1.0";

/// What the phase says, and of which version.
#[derive(Clone, Copy)]
enum Says {
    Idle,
    Of(UpdatePhase, &'static str),
    /// `A` was rolled back, and later the phase moved on to `B`.
    RolledBackThen(UpdatePhase),
}

fn put_files(dir: &TempDir) {
    let folder = dir.0.join(UPDATES_DIR_NAME).join(A);
    std::fs::create_dir_all(&folder).expect("folder");
    let a = candidate(A);
    let staged = StagedUpdate {
        version: a.version,
        source_sha: a.source_sha,
        min_schema_version: a.min_schema_version,
        target: a.target,
        sha256: a.sha256,
        size_bytes: a.size_bytes,
        url: a.url,
        changelog: a.changelog,
        artifact_path: folder.join(ARTIFACT_FILE_NAME),
        metadata_path: folder.join(METADATA_FILE_NAME),
        staged_at_ms: 1,
    };
    let metadata = serde_json::to_vec(&staged).expect("json");
    std::fs::write(folder.join(METADATA_FILE_NAME), metadata).expect("metadata");
    std::fs::write(folder.join(ARTIFACT_FILE_NAME), [0]).expect("artifact");
}

fn claim(state: &mut PersistedUpdateState, dir: &TempDir, phase: UpdatePhase, version: &str) {
    let half = PersistedProgress {
        downloaded_bytes: 0,
        total_bytes: 1,
    };
    let error = |text: &str| Some(format!("{text} {version}"));
    match phase {
        UpdatePhase::Staged => {
            let in_place = InPlace::of(&dir.0, &candidate(version)).expect("in place");
            state.claim_staged(in_place);
        }
        UpdatePhase::Failed => state.claim(phase, Some(version), None, error("failed")),
        UpdatePhase::RolledBack => state.claim(phase, Some(version), None, error("rolled back")),
        UpdatePhase::Staging => state.claim(phase, Some(version), Some(half), None),
        _ => state.claim(phase, Some(version), None, None),
    }
    if phase == UpdatePhase::Applying {
        state.active_update_id = Some("upd-1".into());
        state.pending_desktop_handoff = Some(handoff_record("upd-1"));
    } else if phase == UpdatePhase::Draining {
        let pending = draining_state("upd-1");
        state.active_update_id = pending.active_update_id;
        state.pending_daemon_activation = pending.pending_daemon_activation;
    }
}

fn describe(state: &PersistedUpdateState) -> String {
    let phase = UpdatePhase::try_from(state.phase).expect("known phase");
    let name = phase.as_str_name().trim_start_matches("UPDATE_PHASE_");
    let version = state
        .claim
        .as_ref()
        .and_then(|claim| claim.version.as_deref());
    let version = version.map_or("-", |version| if version == A { "A" } else { "B" });
    let progress = state.progress.map_or(String::new(), |progress| {
        format!(" {}/{}", progress.downloaded_bytes, progress.total_bytes)
    });
    let error = state.last_error.as_deref().unwrap_or_default();
    let error = error.replace(A, "A").replace(B, "B");
    let error = if error.is_empty() {
        error
    } else {
        format!(" \"{error}\"")
    };
    format!("{name}({version}){progress}{error}")
}

/// Runs one cancel in a transaction of its own and tells what it leaves; `None` when it finds nothing to cancel.
async fn after_cancel(
    store: &Store,
    dir: &TempDir,
    state: PersistedUpdateState,
    version: Option<&str>,
) -> Option<PersistedUpdateState> {
    let (state_dir, version) = (dir.0.clone(), version.map(str::to_owned));
    let left = Arc::new(Mutex::new(None));
    let seen = Arc::clone(&left);
    let run = store.run(move |writer| {
        writer.internal(move |tx| {
            write_persisted_state(tx.sql, &state)?;
            if state.phase == UpdatePhase::Staging as i32 {
                let b = candidate(B);
                arm_for_test(tx, &state_dir, state, &b)?;
            }
            let (job, _) = tokio::sync::oneshot::channel();
            let admitted = AdmittedUpdateOp(AdmittedUpdateOpKind::CancelReady {
                state_dir: state_dir.clone(),
                cancelled_version: version.clone(),
                post_commit: PostCommitArm { state_dir, tx: job },
            });
            let request = v1::CancelUpdateRequest {
                meta: None,
                version,
            };
            cancel_update(tx, &request, admitted)?;
            *seen.lock() = Some(read_persisted_state(tx.sql).expect("state"));
            Ok(())
        })
    });
    let _ = run.await.expect("run").expect("no storage error");
    left.lock().take()
}

fn arm_for_test(
    tx: &mut crate::storage::Tx,
    state_dir: &Path,
    mut state: PersistedUpdateState,
    candidate: &PersistedCandidate,
) -> Result<(), Rejection> {
    attempt::arm_stage_attempt(tx, state_dir, &mut state, candidate).map(drop)
}

#[tokio::test]
async fn a_cancel_leaves_exactly_what_the_table_says() {
    use UpdatePhase::{Applying, Available, Draining, Failed, RolledBack, Staged, Staging};
    let of_a = [Staged, Failed, RolledBack, Applying, Draining].map(|phase| Says::Of(phase, A));
    let of_b = [Available, Failed, Staging].map(|phase| Says::Of(phase, B));
    let then = [Available, Failed, Staging].map(Says::RolledBackThen);
    let mut table = String::new();
    for (has_a, has_b) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut says = vec![Says::Idle];
        says.extend(of_a.iter().filter(|_| has_a));
        says.extend(of_b.iter().filter(|_| has_b));
        says.extend(then.iter().filter(|_| has_a && has_b));
        for says in says {
            for cancelled in [Some(A), Some(B), None] {
                let mut cells = Vec::new();
                let mut before = String::new();
                for has_files in [true, false] {
                    let dir = TempDir::new("cancel-table");
                    let store = open_store(&dir);
                    put_files(&dir);
                    let mut state = PersistedUpdateState {
                        staged: has_a.then(|| candidate(A)),
                        available: has_b.then(|| candidate(B)),
                        ..Default::default()
                    };
                    let mut earlier = "";
                    match says {
                        Says::Idle => {}
                        Says::Of(phase, version) => claim(&mut state, &dir, phase, version),
                        Says::RolledBackThen(phase) => {
                            claim(&mut state, &dir, RolledBack, A);
                            claim(&mut state, &dir, phase, B);
                            earlier = ", A was rolled back";
                        }
                    }
                    if !has_files {
                        std::fs::remove_dir_all(dir.0.join(UPDATES_DIR_NAME)).expect("remove");
                    }
                    before = format!("{}{earlier}", describe(&state));
                    let left = after_cancel(&store, &dir, state, cancelled).await;
                    if let Some(left) = &left {
                        let kept = [&left.staged, &left.available].into_iter().flatten();
                        assert!(
                            kept.into_iter()
                                .all(|c| Some(c.version.as_str()) != cancelled)
                        );
                        assert!(cancelled.is_some() || left.staged.is_none());
                    }
                    cells.push(left.map_or("not found".to_owned(), |left| describe(&left)));
                    store.shutdown();
                }
                let candidates = match (has_a, has_b) {
                    (true, true) => "A+B",
                    (true, false) => "A",
                    (false, true) => "B",
                    (false, false) => "-",
                };
                let cancelled = cancelled.map_or("all", |v| if v == A { "A" } else { "B" });
                let (there, missing) = (&cells[0], &cells[1]);
                let files = if there == missing {
                    there.clone()
                } else {
                    format!("{there} | without files: {missing}")
                };
                writeln!(
                    table,
                    "{candidates} | {before} | cancel {cancelled} | {files}"
                )
                .expect("text");
            }
        }
    }
    let expected = include_str!("cancel_table.txt");
    assert_eq!(table, expected, "\n{table}");
}
