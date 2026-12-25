use super::savepoints::{agent, savepoint_store, savepoint_store_with};
use super::*;

const LOCK_LANE: &str = "lane-a";

fn held_lock() -> v1::FileLock {
    v1::FileLock {
        r#ref: Some(v1::Ref {
            kind: "file_locks".into(),
            id: "repo:src/a.rs".into(),
            revision: 1,
            environment_id: "env-savepoint".into(),
        }),
        repo_id: "repo".into(),
        canonical_path: "src/a.rs".into(),
        holder_lane_id: LOCK_LANE.into(),
        ownership_version: 1,
        ..Default::default()
    }
}

fn insert_active_dispatch(tx: &Tx) {
    tx.sql
        .execute(
            "INSERT INTO remote_dispatches (dispatch_id, mission_id, lane_id, agent_id, peer_env_id,
               owner_epoch, dispatch_fence, base_sha, dispatched_sha, lease_expires_at, state,
               promotion_state, updated_cursor)
             VALUES ('d1', 'mission-1', ?1, 'agent', 'peer', 1, 1, 'b', 'd', 0, ?2, ?3, 0)",
            params![
                LOCK_LANE,
                crate::mesh::DispatchState::ACTIVE[0].as_str(),
                crate::mesh::PromotionState::None.as_str()
            ],
        )
        .expect("insert dispatch");
}

fn device_grant(device_id: &str) -> crate::mesh::DeviceGrant {
    crate::mesh::DeviceGrant {
        device_id: device_id.into(),
        principal_id: "owner".into(),
        ed25519_pub: [1; 32],
        x25519_pub: [2; 32],
        scopes: crate::mesh::ScopeSet::default(),
        revoked: false,
    }
}

#[test]
fn a_poisoned_tx_refuses_file_lock_writes_and_never_meets_the_interlock() {
    let mut state = DaemonState::default();
    let outcome = run_detached(&mut state, "env-savepoint", Utc::now(), |tx| {
        insert_active_dispatch(tx);
        let fatal = tx.savepoint(|tx| {
            tx.sql.execute_batch("RELEASE tx_segment")?;
            Err::<(), _>(DaemonError::Invalid("then fails".into()))
        });
        assert!(fatal.is_err(), "ROLLBACK TO a released savepoint fails");
        tx.put(held_lock());
        assert_eq!(
            tx.file_lock_puts().count(),
            0,
            "no lock staged after poison"
        );
        assert!(tx.rows::<v1::FileLock>().is_empty(), "memory untouched");
        assert!(tx.remove::<v1::FileLock>("repo:src/a.rs").is_none());
        assert!(crate::mesh::interlock::check_writes(tx).is_ok());
        Ok(())
    });
    assert!(outcome.is_err(), "the poisoned tx still aborts");
    assert!(state.tables.file_locks.is_empty());
}

#[tokio::test]
async fn the_writer_aborts_a_poisoned_tx_without_consulting_the_interlock() {
    const ENV: &str = "env-poison-probe";
    let consulted = || {
        INTERLOCK_CONSULTED
            .lock()
            .iter()
            .filter(|env| *env == ENV)
            .count()
    };
    let (dir, store) = savepoint_store_with("savepoint-poison-lock", ENV, Default::default());
    store
        .run(|w| {
            w.internal(|tx| {
                tx.put(agent("healthy"));
                Ok(())
            })
        })
        .await
        .expect("run")
        .expect("commit")
        .expect("decided");
    assert_eq!(consulted(), 1, "a healthy tx reaches the interlock");

    let head_before = store.head();
    let aborted = store
        .run(|w| {
            w.internal(|tx| {
                insert_active_dispatch(tx);
                let fatal = tx.savepoint(|tx| {
                    tx.put(agent("rollback-all"));
                    Ok::<_, DaemonError>(())
                });
                assert!(fatal.is_err());
                tx.put(held_lock());
                Ok(())
            })
        })
        .await
        .expect("run");
    assert!(
        matches!(aborted, Err(DaemonError::Invalid(_))),
        "{aborted:?}"
    );
    assert_eq!(consulted(), 1, "a poisoned tx never reaches the interlock");
    assert_eq!(store.head(), head_before);
    assert!(store.state.read().tables.file_locks.is_empty());
    store.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn rolled_back_savepoints_never_apply_their_mesh_effects() {
    let mesh = crate::mesh::MeshRuntime::default();
    let (dir, store) = savepoint_store_with("savepoint-mesh", "env-savepoint", mesh.clone());
    store
        .run(|w| {
            w.internal(|tx| {
                tx.after_commit(crate::mesh::MeshEffect::Grant(device_grant("outer")));
                let failed = tx
                    .savepoint(|tx| {
                        tx.after_commit(crate::mesh::MeshEffect::Grant(device_grant("rolled")));
                        tx.savepoint(|tx| {
                            tx.after_commit(crate::mesh::MeshEffect::Grant(device_grant(
                                "released-child",
                            )));
                            Ok::<_, DaemonError>(())
                        })?
                        .expect("child released");
                        Err::<(), _>(DaemonError::Invalid("parent fails".into()))
                    })
                    .expect("savepoint usable");
                assert!(failed.is_err());
                tx.savepoint(|tx| {
                    tx.after_commit(crate::mesh::MeshEffect::Grant(device_grant("kept")));
                    Ok::<_, DaemonError>(())
                })
                .expect("savepoint usable")
                .expect("kept");
                Ok(())
            })
        })
        .await
        .expect("run")
        .expect("commit")
        .expect("decided");
    assert!(mesh.device_grant("outer").is_some());
    assert!(mesh.device_grant("kept").is_some());
    assert!(mesh.device_grant("rolled").is_none());
    assert!(mesh.device_grant("released-child").is_none());
    store.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn boot_reconcile_replaces_the_registry_only_when_its_tx_commits() {
    let mesh = crate::mesh::MeshRuntime::default();
    let (dir, store) = savepoint_store_with("boot-reconcile", "env-savepoint", mesh.clone());
    mesh.apply_for_test(crate::mesh::MeshEffect::Grant(device_grant("stale")));
    let reconcile = |tx: &mut Tx| {
        crate::mesh::insert_device_key(tx, &device_grant("phone"), b"cert", 0)?;
        crate::mesh::boot_reconcile(tx)
    };
    let untouched = || mesh.device_grant("stale").is_some() && mesh.device_grant("phone").is_none();

    let rejected = store
        .run(move |w| {
            w.internal(|tx| {
                reconcile(tx)?;
                Err::<(), _>(crate::error::issue(v1::IssueCode::Unsupported))
            })
        })
        .await
        .expect("run")
        .expect("no storage error");
    assert!(rejected.is_err());
    assert!(untouched(), "a rejected boot tx leaves the registry alone");

    let failed = store
        .run(move |w| {
            w.internal(|tx| {
                tx.put(agent("bad-row"));
                reconcile(tx)
            })
        })
        .await
        .expect("run");
    assert!(failed.is_err(), "SQLite refuses the row: {failed:?}");
    assert!(untouched(), "a failed flush leaves the registry alone");

    let seen_inside = mesh.clone();
    let report = store
        .run(move |w| {
            w.internal(|tx| {
                let report = reconcile(tx)?;
                assert!(seen_inside.device_grant("phone").is_none(), "not committed");
                Ok(report)
            })
        })
        .await
        .expect("run")
        .expect("commit")
        .expect("decided");
    assert_eq!(report.device_grants, 1);
    assert_eq!(
        *mesh.device_grant("phone").expect("phone"),
        device_grant("phone")
    );
    assert!(mesh.device_grant("stale").is_none(), "no row backs it");
    store.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_file_lock_flushed_by_a_savepoint_still_meets_the_interlock() {
    let (dir, store) = savepoint_store("savepoint-interlock");
    let head_before = store.head();
    let decided = store
        .run(|w| {
            w.internal(|tx| {
                insert_active_dispatch(tx);
                tx.savepoint(|tx| {
                    tx.put(held_lock());
                    Ok::<_, DaemonError>(())
                })
                .expect("savepoint usable")
                .expect("kept");
                Ok(())
            })
        })
        .await
        .expect("run")
        .expect("commit");
    let rejection = decided.expect_err("the active dispatch refuses the acquisition");
    assert_eq!(
        rejection.code(),
        Some(akort_proto::v1::IssueCode::OwnershipUncertain)
    );
    assert_eq!(store.head(), head_before);
    assert!(store.state.read().tables.file_locks.is_empty());
    let committed: i64 = store
        .read_sql(|conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM entities WHERE kind = 'file_locks'",
                [],
                |row| row.get(0),
            )?)
        })
        .await
        .expect("count");
    assert_eq!(committed, 0, "the flushed lock rolled back with the tx");
    store.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
