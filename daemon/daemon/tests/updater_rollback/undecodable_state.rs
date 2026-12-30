//! A rollback whose predecessor database holds an updater state nobody can decode.

use super::*;

const UNDECODABLE: &str = r#"{"revision":"not a number"}"#;

/// A predecessor with an undecodable updater state and one open resume intent of `update_id`.
fn seed_undecodable(db: &Path, update_id: &str) -> Vec<Rows> {
    let before = seed_predecessor(db, update_id);
    put_meta(db, UPDATER_STATE_KEY, UNDECODABLE);
    raw(db)
        .execute(
            "INSERT INTO outbox (intent_key, kind, payload, state, created_cursor, target_kind, target_id)
             VALUES (?1, ?2, x'7b7d', 'pending', 1, 'agents', ?3)",
            params![
                storage::update_resume_intent_key(update_id, AGENT_1),
                UPDATE_RESUME_OUTBOX_KIND,
                AGENT_1
            ],
        )
        .expect("resume intent");
    before
}

fn assert_rolled_back_with_the_state_kept(fx: &Fixture, before: &[Rows], update_id: &str) {
    assert_predecessor_restored(fx, before);
    assert_eq!(
        meta(&fx.db(), UPDATER_STATE_KEY).as_deref(),
        Some(UNDECODABLE),
        "the stored bytes are kept"
    );
    assert_eq!(
        resume_outbox(&fx.db(), update_id),
        [(AGENT_1.to_owned(), "done".to_owned())],
        "its resume intents are retired"
    );
    assert_eq!(
        std::fs::read(&fx.binary).expect("binary"),
        PREDECESSOR_BINARY
    );
    assert!(!fx.prev().exists());
    assert!(!fx.state_dir.join(PRE_UPDATE_DB_FILE).exists());
    assert!(!fx.state_dir.join(UPDATE_LOCK_FILE).exists());
    assert!(!is_activation_locked(&fx.state_dir));
    assert_eq!(
        recover_interrupted_update_on_boot(&fx.state_dir, "1.0.0").expect("boot"),
        BootRecovery::NormalBoot
    );
}

#[tokio::test]
async fn a_rollback_over_an_undecodable_state_restores_everything_and_clears_the_lock() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("undecodable", "upd-undecodable");
    let before = seed_undecodable(&fx.db(), "upd-undecodable");
    let hooks = LiveHooks::new(&fx, None, Preflight::RefuseAfterMigration);

    let error = run_activation(&fx.plan, &hooks)
        .await
        .expect_err("the preflight refuses the state");
    let error = error.to_string();
    assert!(error.contains("exit status: 1"), "{error}");
    assert!(!error.contains("rollback failed"), "{error}");
    assert_eq!(
        hooks.calls().last().map(String::as_str),
        Some("resume_after_rollback:true")
    );
    assert_rolled_back_with_the_state_kept(&fx, &before, "upd-undecodable");
}

#[tokio::test]
async fn boot_recovery_over_an_undecodable_state_restores_everything_and_clears_the_lock() {
    let _serial = SERIAL.lock().await;
    let fx = Fixture::new("undecodable-boot", "upd-undecodable-boot");
    let before = seed_undecodable(&fx.db(), "upd-undecodable-boot");
    let hooks = LiveHooks::new(&fx, None, Preflight::Pass)
        .with_fault(ActivationFaultPoint::AfterSwap, FaultAction::Crash);
    run_activation(&fx.plan, &hooks).await.expect_err("crashed");
    leave_candidate_wal(&fx.state_dir).expect("the candidate migrated before it died");
    assert_eq!(schema_of(&fx.db()), LATER_SCHEMA_VERSION);

    assert!(matches!(
        recover_interrupted_update_on_boot(&fx.state_dir, "2.0.0").expect("recover"),
        BootRecovery::RolledBack {
            relaunch_required: true,
            ..
        }
    ));
    assert_rolled_back_with_the_state_kept(&fx, &before, "upd-undecodable-boot");
}
