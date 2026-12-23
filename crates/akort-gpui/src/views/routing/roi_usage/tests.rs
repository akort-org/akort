use std::sync::Arc;

use super::*;

pub(in crate::views::routing) fn populated_usage() -> UsageBreakdown {
    UsageBreakdown {
        cache_read: 145_000_000,
        cache_write_5m: 2_000_000,
        cache_write_1h: 1_000_000,
        uncached: 3_100_000,
        output: 1_900_000,
    }
}

fn roi_snapshot() -> StoreSnapshot {
    let mut snap = StoreSnapshot::default();
    Arc::make_mut(&mut snap.missions).insert(
        "m1".to_owned(),
        v1::Mission {
            root_id: "a1".to_owned(),
            ..Default::default()
        },
    );
    Arc::make_mut(&mut snap.agents).insert("a1".to_owned(), v1::Agent::default());
    Arc::make_mut(&mut snap.plan_nodes).insert("n1".to_owned(), v1::PlanNode::default());
    Arc::make_mut(&mut snap.prs).insert("p1".to_owned(), v1::PullRequest::default());
    snap
}

#[test]
fn roi_fingerprint_moves_with_usage_review_and_guardrail_inputs_only() {
    let base = roi_snapshot();
    let before = roi_fingerprint(&base, "m1");
    assert_eq!(before, roi_fingerprint(&base.clone(), "m1"));
    let moved = |mutate: &dyn Fn(&mut StoreSnapshot)| {
        let mut next = base.clone();
        mutate(&mut next);
        roi_fingerprint(&next, "m1") != before
    };
    assert!(moved(&|s| {
        Arc::make_mut(&mut s.usage_samples).insert("u1".to_owned(), v1::UsageSample::default());
    }));
    assert!(moved(&|s| {
        Arc::make_mut(&mut s.plan_nodes)
            .get_mut("n1")
            .unwrap()
            .review_count += 1;
    }));
    assert!(moved(&|s| {
        Arc::make_mut(&mut s.findings).insert("f1".to_owned(), v1::Finding::default());
    }));
    assert!(moved(&|s| {
        Arc::make_mut(&mut s.receipts).insert("r1".to_owned(), v1::Receipt::default());
    }));
    assert!(moved(&|s| {
        Arc::make_mut(&mut s.prs).get_mut("p1").unwrap().r#ref = Some(v1::Ref {
            revision: 7,
            ..Default::default()
        });
    }));
    assert!(moved(&|s| {
        Arc::make_mut(&mut s.missions).get_mut("m1").unwrap().r#ref = Some(v1::Ref {
            revision: 2,
            ..Default::default()
        });
    }));
    assert!(moved(&|s| s.usage_pages_complete = true));
    let usage_at = |revision| v1::UsageSample {
        r#ref: Some(v1::Ref {
            revision,
            ..Default::default()
        }),
        agent_id: "a1".to_owned(),
        ..Default::default()
    };
    let mut with_usage = base.clone();
    Arc::make_mut(&mut with_usage.usage_samples).insert("u0".to_owned(), usage_at(1));
    let mut edited = with_usage.clone();
    Arc::make_mut(&mut edited.usage_samples).insert("u0".to_owned(), usage_at(2));
    assert_ne!(
        roi_fingerprint(&with_usage, "m1"),
        roi_fingerprint(&edited, "m1"),
        "a same-count usage edit must move the fingerprint"
    );
    assert!(!moved(&|s| {
        s.revision += 5;
        Arc::make_mut(&mut s.transcript).insert("t1".to_owned(), v1::TranscriptItem::default());
    }));
}

#[test]
fn usage_breakdown_is_memoized_on_the_fingerprint_not_the_store_revision() {
    let mission = "m1";
    let sample = |output| v1::UsageSample {
        agent_id: "a1".to_owned(),
        output_tokens: output,
        ..Default::default()
    };
    let mut snap = roi_snapshot();
    snap.revision = 1;
    Arc::make_mut(&mut snap.usage_samples).insert("u1".to_owned(), sample(5));
    let (fingerprint, first) = cached_roi_inputs(&snap, mission);
    assert_eq!(first.output, 5);

    let mut unrelated = snap.clone();
    unrelated.revision = 2;
    Arc::make_mut(&mut unrelated.usage_samples)
        .get_mut("u1")
        .unwrap()
        .output_tokens = 999;
    assert_eq!(
        cached_roi_inputs(&unrelated, mission),
        (fingerprint, first),
        "an unrelated revision must reuse the memo instead of rescanning usage"
    );

    let mut changed = unrelated.clone();
    changed.revision = 3;
    Arc::make_mut(&mut changed.usage_samples).insert("u2".to_owned(), sample(1));
    let (next_fingerprint, rescanned) = cached_roi_inputs(&changed, mission);
    assert_ne!(next_fingerprint, fingerprint);
    assert_eq!(rescanned.output, 1_000);
}

#[test]
fn roi_fetch_retries_a_failure_on_backoff_not_per_frame() {
    let t0 = Instant::now();
    let fp = RoiFingerprint(1);
    let secs = Duration::from_secs;
    assert_eq!(roi_fetch_due(None, "m1", fp, t0), Some(0));
    let mut slot = Some(RoiFetch {
        mission_id: "m1".to_owned(),
        fingerprint: fp,
        phase: RoiFetchPhase::InFlight,
    });
    assert_eq!(roi_fetch_due(slot.as_ref(), "m1", fp, t0 + secs(600)), None);

    assert_eq!(
        roi_fetch_settled(&mut slot, "m1", fp, Some(0), t0),
        Some(secs(2))
    );
    for frame in [0, 1, 1999] {
        assert_eq!(
            roi_fetch_due(slot.as_ref(), "m1", fp, t0 + Duration::from_millis(frame)),
            None,
            "frame at +{frame}ms must not refetch"
        );
    }
    assert_eq!(
        roi_fetch_due(slot.as_ref(), "m1", fp, t0 + secs(2)),
        Some(1)
    );

    let delays: Vec<u64> = (1..=8).map(|n| roi_retry_delay(n).as_secs()).collect();
    assert_eq!(delays, [2, 4, 8, 16, 32, 60, 60, 60]);

    assert_eq!(
        roi_fetch_due(slot.as_ref(), "m1", RoiFingerprint(2), t0),
        Some(0)
    );
    assert_eq!(roi_fetch_due(slot.as_ref(), "m2", fp, t0), Some(0));

    slot = Some(RoiFetch {
        mission_id: "m1".to_owned(),
        fingerprint: RoiFingerprint(2),
        phase: RoiFetchPhase::InFlight,
    });
    assert_eq!(
        roi_fetch_settled(&mut slot, "m1", fp, Some(3), t0),
        None,
        "stale completion"
    );
    assert_eq!(
        slot.as_ref().map(|f| f.phase),
        Some(RoiFetchPhase::InFlight)
    );
    assert_eq!(
        roi_fetch_settled(&mut slot, "m1", RoiFingerprint(2), None, t0),
        None
    );
    assert_eq!(slot.as_ref().map(|f| f.phase), Some(RoiFetchPhase::Done));
    assert_eq!(
        roi_fetch_due(slot.as_ref(), "m1", RoiFingerprint(2), t0 + secs(3_600)),
        None
    );
}

#[test]
fn usage_breakdown_splits_cache_writes_into_5m_and_1h_segments() {
    let segments = populated_usage().segments();
    assert_eq!(
        segments.iter().map(|s| s.label).collect::<Vec<_>>(),
        [
            "Cache read",
            "Cache write 5m",
            "Cache write 1h",
            "Uncached",
            "Output"
        ]
    );
    let total_frac: f32 = segments.iter().map(|s| s.frac).sum();
    assert!((total_frac - 1.0).abs() < 1e-4);
    assert_eq!(segments[1].tokens, 2_000_000);
    assert_eq!(segments[2].tokens, 1_000_000);
    assert!(
        UsageBreakdown::default()
            .segments()
            .iter()
            .all(|s| s.frac == 0.0)
    );
}

#[test]
fn mission_usage_breakdown_sums_only_the_active_mission_samples() {
    let mut snap = StoreSnapshot::default();
    let mission = |root: &str| v1::Mission {
        root_id: root.to_owned(),
        ..Default::default()
    };
    Arc::make_mut(&mut snap.missions).insert("m1".to_owned(), mission("a1"));
    Arc::make_mut(&mut snap.missions).insert("m2".to_owned(), mission("a2"));
    for id in ["a1", "a2"] {
        Arc::make_mut(&mut snap.agents).insert(
            id.to_owned(),
            v1::Agent {
                ..Default::default()
            },
        );
    }
    let sample = |agent: &str| v1::UsageSample {
        agent_id: agent.to_owned(),
        input_tokens: 10,
        output_tokens: 5,
        cached_tokens: 100,
        cache_write_5m_tokens: 7,
        cache_write_1h_tokens: 3,
        ..Default::default()
    };
    Arc::make_mut(&mut snap.usage_samples).insert("u1".to_owned(), sample("a1"));
    Arc::make_mut(&mut snap.usage_samples).insert("u2".to_owned(), sample("a2"));
    assert_eq!(
        mission_usage_breakdown(&snap, "m1"),
        UsageBreakdown {
            cache_read: 100,
            cache_write_5m: 7,
            cache_write_1h: 3,
            uncached: 10,
            output: 5,
        }
    );
    assert_eq!(
        mission_usage_breakdown(&snap, "missing"),
        UsageBreakdown::default()
    );
}
