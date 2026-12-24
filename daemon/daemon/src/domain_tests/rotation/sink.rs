use super::*;
use crate::authz::CanonicalRole;
use crate::rotation_sink::{DrainSlot, RotationSink};
use crate::usage::{DirectWorkCounts, DirectWorkThreshold, LeadDelegationNudge};

fn sample(tokens: u64, session_gen: Option<u64>, seq: u64) -> Sample {
    Sample {
        tokens,
        session: session_gen.map(|gen_| session_on(ACCOUNT_A, gen_)),
        seq,
    }
}

fn observation(sink: &RotationSink, agent: &str) -> Observation {
    sink.inner.observed.lock().get(agent).cloned().unwrap()
}

fn release(sink: &RotationSink, agent: &str) {
    sink.inner.observed.lock().get_mut(agent).unwrap().in_flight = false;
}

fn slot(sink: &RotationSink, agent: &str) -> DrainSlot {
    DrainSlot {
        inner: Arc::clone(&sink.inner),
        agent_id: agent.to_owned(),
        released: false,
    }
}

async fn drain(sink: &RotationSink, agent: &str) {
    Arc::clone(&sink.inner).drain(slot(sink, agent)).await;
}

#[test]
fn coalesces_to_one_write_per_8k_except_threshold_bands_and_session_changes() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (_dir, daemon) = rt.block_on(setup("ship"));
    let sink = RotationSink::new(daemon.clone());
    let mut seq = 0;
    let mut admit = |tokens, session_gen| {
        seq += 1;
        let due = sink.inner.admit(LEAD, sample(tokens, session_gen, seq));
        release(&sink, LEAD);
        due
    };
    let steps = [
        (100_000, true),
        (107_999, false),
        (108_000, true),
        (159_000, true),
        (159_999, false),
        (160_000, true),
        (165_000, false),
        (190_000, true),
        (195_000, false),
        (212_100, true),
        (219_999, false),
        (220_000, true),
        (227_999, false),
    ];
    for (tokens, due) in steps {
        assert_eq!(admit(tokens, Some(2)), due, "sample {tokens}");
    }
    assert!(
        !admit(222_000, Some(2)),
        "no writer tx per sample above the cap"
    );
    assert!(
        admit(222_100, Some(3)),
        "a session change is always evaluated"
    );
    assert!(admit(222_200, None), "so is losing the session identity");
    daemon.shutdown();
}

#[test]
fn an_older_sample_arriving_after_a_newer_one_never_wins() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (_dir, daemon) = rt.block_on(setup("ship"));
    let sink = RotationSink::new(daemon.clone());
    assert!(sink.inner.admit(LEAD, sample(196_000, Some(3), 2)));
    assert!(
        !sink.inner.admit(LEAD, sample(120_000, Some(2), 1)),
        "older callback resumes late"
    );
    assert_eq!(
        observation(&sink, LEAD).latest,
        Some(sample(196_000, Some(3), 2))
    );
    assert!(
        !sink.inner.admit(LEAD, sample(205_000, Some(3), 3)),
        "one drain in flight"
    );
    let obs = observation(&sink, LEAD);
    assert!(obs.in_flight && obs.dirty);
    assert_eq!(obs.latest, Some(sample(205_000, Some(3), 3)));
    daemon.shutdown();
}

#[tokio::test]
async fn drain_evaluates_the_newest_sample_under_the_writer() {
    let (_dir, daemon) = setup("ship").await;
    let sink = RotationSink::new(daemon.clone());
    assert!(sink.inner.admit(LEAD, sample(120_000, Some(2), 1)));
    assert!(!sink.inner.admit(LEAD, sample(140_000, Some(2), 2)));
    drain(&sink, LEAD).await;
    assert_eq!(meta(&daemon).last_context_tokens, 140_000);
    let obs = observation(&sink, LEAD);
    assert!(!obs.in_flight && !obs.dirty);

    assert!(sink.inner.admit(LEAD, sample(195_000, Some(2), 3)));
    drain(&sink, LEAD).await;
    assert_eq!(meta(&daemon).last_context_tokens, 195_000);
    assert_eq!(advisories(&daemon), 1, "the drain advises");
    assert_eq!(meta(&daemon).rotation, None, "and never arms");
    daemon.shutdown();
}

#[test]
fn a_slot_whose_drain_never_runs_is_released_and_rearmed() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (_dir, daemon) = rt.block_on(setup("ship"));
    let sink = RotationSink::new(daemon.clone());
    sink.observe(
        LEAD,
        CanonicalRole::Lead,
        100_000,
        Some(&session_on(ACCOUNT_A, 2)),
    );
    assert!(observation(&sink, LEAD).latest.is_some());
    assert!(
        !observation(&sink, LEAD).in_flight,
        "outside a runtime the spawn is refused and the slot guard frees the agent"
    );
    assert_eq!(observation(&sink, LEAD).written, None);
    assert!(
        sink.inner.admit(LEAD, sample(100_500, Some(2), 99)),
        "the next sample is due again"
    );
    drop(slot(&sink, LEAD));
    assert!(!observation(&sink, LEAD).in_flight);
    daemon.shutdown();
}

#[test]
fn observe_never_waits_on_the_projection_lock() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let (_dir, daemon) = rt.block_on(setup("ship"));
    let sink = Arc::new(RotationSink::new(daemon.clone()));
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let writer = {
        let daemon = daemon.clone();
        rt.spawn(async move {
            daemon
                .host(move |_tx| {
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    Ok(())
                })
                .await
        })
    };
    entered_rx.recv().unwrap();
    let reader = {
        let daemon = daemon.clone();
        std::thread::spawn(move || daemon.read(|_| ()))
    };
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let observer = {
        let sink = Arc::clone(&sink);
        let handle = rt.handle().clone();
        std::thread::spawn(move || {
            let _enter = handle.enter();
            sink.observe(
                LEAD,
                CanonicalRole::Lead,
                195_000,
                Some(&session_on(ACCOUNT_A, 2)),
            );
            done_tx.send(()).unwrap();
        })
    };
    let observed = done_rx.recv_timeout(std::time::Duration::from_secs(5));
    let reader_blocked = !reader.is_finished();
    release_tx.send(()).unwrap();
    rt.block_on(writer).unwrap().unwrap().unwrap();
    reader.join().unwrap();
    observer.join().unwrap();
    assert!(
        reader_blocked,
        "control: a projection read waits while the writer holds the state"
    );
    assert!(
        observed.is_ok(),
        "observe returned while the writer held the state"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn direct_work_counters_take_the_latest_totals() {
    let (_dir, daemon) = setup("ship").await;
    let sink = RotationSink::new(daemon.clone());
    for (edited_files, changed_loc) in [(3, 12), (5, 90)] {
        sink.inner
            .record_direct_work(
                LeadDelegationNudge {
                    agent_id: LEAD.into(),
                    threshold: DirectWorkThreshold::FileEdits,
                },
                DirectWorkCounts {
                    edited_files,
                    changed_loc,
                },
            )
            .await
            .unwrap();
    }
    let row: (i64, String, i64, i64) = daemon
        .host(|tx| {
            Ok(tx
                .sql
                .query_row(
                    "SELECT crossings, mission_id, edited_files, changed_loc FROM lead_direct_work_counters WHERE agent_id = ?1 AND threshold = 'file_edits'",
                    params![LEAD],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .unwrap())
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        row,
        (2, MISSION.to_owned(), 5, 90),
        "latest totals overwrite"
    );
    daemon.shutdown();
}
