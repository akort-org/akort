use super::*;

#[test]
fn hold_evidence_round_trips() {
    let attempt = ActiveAttempt {
        intent_key: "send:a".into(),
        turn_id: "t".into(),
        turn_generation: 2,
        kind: AttemptKind::Seed,
        key: AttemptKey::default(),
        session_gen: 4,
        session_bind_token: "tok".into(),
        pin_generation: 7,
        phase: AttemptPhase::Accepted {
            provider_turn_id: Some("p1".into()),
        },
    };
    for reason in [
        HoldReason::Outage {
            account: "acct".into(),
            class: v1::ErrorClass::MacroQuotaExhausted as i32,
            retry_after_until_ms: Some(10),
            resets_at: Some(20),
        },
        HoldReason::SettleFailed {
            attempt,
            usage: vec![crate::usage::UsageSample {
                context_tokens: 3,
                ..Default::default()
            }],
            truncated_bytes: 9,
            truncated_rows: 2,
        },
        HoldReason::Credential {
            account: "acct".into(),
        },
    ] {
        let hold = AgentHold {
            reason,
            since_ms: 5,
        };
        let back: AgentHold = serde_json::from_slice(&serde_json::to_vec(&hold).unwrap()).unwrap();
        assert_eq!(back, hold);
    }
}

#[test]
fn node_meta_table_reindexes_mission_id_across_every_mutable_api() {
    let mut table = NodeMetaTable::default();
    table.insert(
        "n1".into(),
        NodeMeta {
            mission_id: "m1".into(),
            ..Default::default()
        },
    );
    fn ids<'a>(t: &'a NodeMetaTable, m: &str) -> Vec<&'a str> {
        t.node_ids_for_mission(m).collect()
    }
    assert_eq!(ids(&table, "m1"), vec!["n1"]);
    assert!(ids(&table, "m2").is_empty());

    // Scoped modify helper re-indexes immediately.
    table.modify("n1", |meta| meta.mission_id = "m2".into());
    assert!(ids(&table, "m1").is_empty());
    assert_eq!(ids(&table, "m2"), vec!["n1"]);

    // Direct get_mut RAII guard re-indexes on drop.
    table.get_mut("n1").expect("n1").mission_id = "m3".into();
    assert!(ids(&table, "m2").is_empty());
    assert_eq!(ids(&table, "m3"), vec!["n1"]);

    // entry().or_default() RAII guard re-indexes on drop.
    table.entry("n2".into()).or_default().mission_id = "m3".into();
    assert_eq!(ids(&table, "m3"), vec!["n1", "n2"]);

    // for_each_mut re-indexes every modified node.
    table.for_each_mut(|_, meta| meta.mission_id = "m4".into());
    assert!(ids(&table, "m3").is_empty());
    assert_eq!(ids(&table, "m4"), vec!["n1", "n2"]);

    // F490: unwinding during modify or while holding NodeMetaGuard still reconciles by_mission.
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        table.modify("n1", |meta| {
            meta.mission_id = "m5".into();
            panic!("boom inside modify");
        });
    }));
    assert!(panicked.is_err());
    assert_eq!(ids(&table, "m4"), vec!["n2"]);
    assert_eq!(ids(&table, "m5"), vec!["n1"]);

    let panicked_guard = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut guard = table.get_mut("n2").expect("n2");
        guard.mission_id = "m5".into();
        panic!("boom while holding guard");
    }));
    assert!(panicked_guard.is_err());
    assert!(ids(&table, "m4").is_empty());
    assert_eq!(ids(&table, "m5"), vec!["n1", "n2"]);

    table.remove("n1");
    assert_eq!(ids(&table, "m5"), vec!["n2"]);
}
