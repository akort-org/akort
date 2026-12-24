//! Every way a transaction can bend an import's rows, decided against a recount of all of them.

use std::collections::HashSet;

use super::*;
use crate::error::DaemonError;
use crate::storage::{Tx, run_detached};
use crate::transcript::test_support::Rng;

const THREADS: [&str; 6] = [
    THREAD,
    "import-i2",
    "import-",
    "import-i\0",
    "import-I",
    "thread-m1",
];

fn in_tx(attack: impl FnOnce(&mut Tx)) {
    let mut state = state(&ledger(), []);
    run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
        attack(tx);
        Ok(())
    })
    .expect("run")
    .expect("accepted");
}

/// The scope all of `rows` verify and agree on, compared parsed, as the scan over every row did.
fn recounted(rows: &[v1::TranscriptItem]) -> Option<ImportedThreadScope> {
    let first = item_import_scope(rows.first()?)?;
    let agree = rows
        .iter()
        .all(|row| item_import_scope(row).as_ref() == Some(&first));
    agree.then_some(first)
}

fn callers() -> [Actor; 6] {
    [
        Actor::owner(),
        Actor::device("a", "dev-a"),
        Actor::device("b", "dev-b"),
        root("m1"),
        root("m2"),
        Actor::bridge("ext", "tok"),
    ]
}

fn rows_of(tx: &Tx, thread: &str) -> Vec<v1::TranscriptItem> {
    let rows = tx.transcripts().thread_range(thread, 0..=u64::MAX);
    rows.expect("rows")
}

/// Checks every caller on every import thread against the recount; returns the threads some caller saw.
fn assert_as_recounted(tx: &Tx) -> HashSet<&'static str> {
    let mut seen = HashSet::new();
    for thread in THREADS.into_iter().filter(|id| is_imported_thread(id)) {
        let rows = rows_of(tx, thread);
        let live = recounted(&rows);
        for actor in callers() {
            let fresh = || viewer(&actor, Some(tx.transcripts()));
            let admits = |scope: &ImportedThreadScope| imported_scope_visible_to(&fresh(), scope);
            let expected = live.as_ref().is_some_and(admits);
            let shown = agent_can_see_thread(tx.state(), &fresh(), thread);
            assert_eq!(shown, expected, "{actor:?} on {thread:?}: {rows:?}");
            if expected {
                seen.insert(thread);
            }
            if !matches!(actor.kind, ActorKind::Bridge { .. }) {
                let scope = ReadScope::Thread {
                    thread_id: Some(thread.into()),
                };
                let read = authorize_read(tx.state(), &fresh(), &scope).is_ok();
                let owner = actor.kind == ActorKind::Owner;
                assert_eq!(read, expected || owner, "{actor:?} reads {thread:?}");
            }
            for event in rows.iter().chain(&probes(thread)) {
                let own = item_import_scope(event);
                let agrees = rows.is_empty() || own == live;
                let expected = agrees && own.as_ref().is_some_and(admits);
                assert_eq!(
                    imported_transcript_item_visible_to(&fresh(), event),
                    expected,
                    "{actor:?} streams {event:?}"
                );
            }
        }
    }
    seen
}

/// Events on `thread` that no stored row need match.
fn probes(thread: &str) -> [v1::TranscriptItem; 2] {
    let own = scoped(thread.trim_start_matches("import-"), "a", Some("m1"), true);
    [
        item("event", thread, text(own)),
        item("event", thread, None),
    ]
}

fn scoped(import_id: &str, creator: &str, mission: Option<&str>, scrubbed: bool) -> String {
    encode_imported_author(&ImportedThreadScope {
        import_id: import_id.into(),
        creator: creator.into(),
        mission_id: mission.map(str::to_owned),
        scrubbed,
    })
}

fn good(id: &str) -> v1::TranscriptItem {
    item(id, THREAD, text(author("a", true)))
}

fn notice() -> Option<Body> {
    Some(Body::Marker(v1::MarkerNotice {
        marker_id: "m".into(),
        ..Default::default()
    }))
}

/// Mostly the thread's own scope, so threads keep passing between verified and hidden.
fn random_item(rng: &mut Rng) -> v1::TranscriptItem {
    let id = format!("r-{}", rng.below(9));
    let thread = THREADS[rng.below(THREADS.len() as u64) as usize];
    let own = thread.trim_start_matches("import-");
    let body = match rng.below(16) {
        0 => None,
        1 => notice(),
        2 => text(scoped(own, "a", Some("m1"), false)),
        3 => text(scoped(own, "b", Some("m1"), true)),
        4 => text(scoped(own, "a", Some("m2"), true)),
        5 => text(scoped(own, "a", None, true)),
        6 => text(scoped("i", "a", Some("m1"), true)),
        7 => text("a".into()),
        _ => text(scoped(own, "a", Some("m1"), true)),
    };
    item(&id, thread, body)
}

fn churn(tx: &mut Tx, rng: &mut Rng, seen: &mut HashSet<&'static str>, depth: u32) {
    for _ in 0..8 {
        match rng.below(6) {
            0 | 1 => {
                tx.remove::<v1::TranscriptItem>(&format!("r-{}", rng.below(9)));
            }
            2 if depth < 2 => {
                let undo = rng.below(2) == 0;
                let outcome = tx.savepoint(|tx| {
                    churn(tx, rng, seen, depth + 1);
                    if undo {
                        return Err(DaemonError::Invalid("undo".into()));
                    }
                    Ok(())
                });
                assert_eq!(outcome.expect("usable").is_err(), undo);
            }
            _ => tx.put(random_item(rng)),
        }
        seen.extend(assert_as_recounted(tx));
    }
}

#[test]
fn random_edits_moves_and_rollbacks_decide_like_a_scan_of_every_row() {
    let mut seen = HashSet::new();
    for seed in 1..=6 {
        let mut rng = Rng(seed * 0x9e37_79b9);
        in_tx(|tx| {
            for _ in 0..4 {
                churn(tx, &mut rng, &mut seen, 0);
            }
        });
    }
    assert!(seen.contains(THREAD) && seen.contains("import-i2"));
    assert!(seen.contains("import-i\0") && seen.contains("import-I"));
    assert!(
        !seen.contains("import-"),
        "an empty import id never verifies"
    );
}

#[test]
fn each_edit_of_an_import_is_decided_inside_the_transaction_that_makes_it() {
    let shown = |tx: &Tx| assert_as_recounted(tx).contains(THREAD);
    let other = |body| item("2", THREAD, body);
    in_tx(|tx| {
        assert!(!shown(tx), "an empty thread");
        tx.put(good("1"));
        tx.put(good("2"));
        assert!(shown(tx));
        for bad in [
            text(author("b", true)),
            text(author("a", false)),
            text(scoped("i2", "a", Some("m1"), true)),
            notice(),
            None,
        ] {
            tx.put(other(bad.clone()));
            assert!(!shown(tx), "edited to {bad:?}");
            tx.put(good("2"));
            assert!(shown(tx), "edited back from {bad:?}");

            let undone = tx.savepoint(|tx| {
                tx.put(item("3", THREAD, bad.clone()));
                assert!(!shown(tx), "added {bad:?}");
                Err::<(), _>(DaemonError::Invalid("undo".into()))
            });
            assert!(undone.expect("usable").is_err());
            assert!(shown(tx), "a rolled back row leaves no trace: {bad:?}");
        }

        tx.put(item("2", "import-i2", text(author("a", true))));
        let seen = assert_as_recounted(tx);
        assert!(seen.contains(THREAD) && !seen.contains("import-i2"));
        tx.put(item("1", "import-i2", text(author("a", true))));
        assert!(!shown(tx), "its last row moved away");
        tx.put(good("1"));
        assert!(shown(tx), "moved back");
        tx.remove::<v1::TranscriptItem>("1");
        assert!(!shown(tx), "its last row was removed");
    });
}

#[test]
fn one_scope_in_two_encodings_is_hidden_where_a_scan_would_agree() {
    let canonical = author("a", true);
    let spaced = canonical.replacen(',', ", ", 1);
    assert_ne!(spaced, canonical);
    in_tx(|tx| {
        tx.put(good("1"));
        tx.put(item("2", THREAD, text(spaced.clone())));
        assert!(recounted(&rows_of(tx, THREAD)).is_some());
        for actor in callers() {
            let viewer = viewer(&actor, Some(tx.transcripts()));
            assert!(!agent_can_see_thread(tx.state(), &viewer, THREAD));
        }
        tx.put(item("1", THREAD, text(spaced)));
        assert!(
            assert_as_recounted(tx).contains(THREAD),
            "one encoding agrees"
        );
    });
}
