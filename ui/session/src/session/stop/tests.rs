use std::sync::Arc;

use super::*;

fn thread(title: &str, r#ref: Option<v1::Ref>) -> StoreSnapshot {
    let mission = v1::Mission {
        r#ref,
        title: title.to_owned(),
        ..Default::default()
    };
    StoreSnapshot {
        missions: Arc::new([("a".to_owned(), mission)].into_iter().collect()),
        ..Default::default()
    }
}

fn at(revision: u64) -> Option<v1::Ref> {
    Some(v1::Ref {
        revision,
        ..Default::default()
    })
}

#[test]
fn a_target_keeps_the_revision_and_the_name_on_screen() {
    let now = Instant::now();
    let target = StopTarget::arm("a", &thread("Search", at(7)), now).expect("it is loaded");
    assert_eq!((target.mission_id(), target.revision.get()), ("a", 7));
    assert_eq!(target.title().as_ref(), "Search");
    assert!(target.is_waiting(now + STOP_WAITS - Duration::from_millis(1)));
    assert!(!target.is_waiting(now + STOP_WAITS));

    let unnamed = StopTarget::arm("a", &thread("  ", at(7)), now).expect("it is loaded");
    assert_eq!(unnamed.title().as_ref(), "Untitled thread");
}

#[test]
fn nothing_arms_without_a_revision() {
    let unknown = [
        StoreSnapshot::default(),
        thread("Search", None),
        thread("Search", at(0)),
    ];
    for snapshot in unknown {
        let armed = StopTarget::arm("a", &snapshot, Instant::now());
        assert_eq!(armed, Err(StopRefused));
    }
}

#[test]
fn only_a_conflict_that_names_a_revision_asks_again() {
    let answer = |code: v1::IssueCode, current_revision| -> StopOutcome {
        Ok(Ok(v1::Receipt {
            phase: Some(v1::ReceiptPhase::Rejected as i32),
            issue: Some(v1::Issue {
                code: Some(code as i32),
                current_revision,
                ..Default::default()
            }),
            ..Default::default()
        }))
    };
    let conflict = v1::IssueCode::RevisionConflict;
    assert_eq!(newer_work(&answer(conflict, Some(9))), NonZeroU64::new(9));
    assert_eq!(newer_work(&answer(conflict, None)), None);
    assert_eq!(newer_work(&answer(conflict, Some(0))), None);
    let stale = v1::IssueCode::StaleTurn;
    assert_eq!(newer_work(&answer(stale, Some(9))), None);
    assert_eq!(newer_work(&Ok(Ok(v1::Receipt::default()))), None);
}
