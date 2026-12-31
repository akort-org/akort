use std::sync::Arc;
use std::time::Duration;

use super::*;
use crate::v1;

const SOON: Duration = Duration::from_secs(1);

/// Threads `a` and `b`, both at `revision`.
fn threads(revision: u64) -> StoreSnapshot {
    let mission = v1::Mission {
        r#ref: Some(v1::Ref {
            revision,
            ..Default::default()
        }),
        ..Default::default()
    };
    let missions = ["a", "b"].map(|id| (id.to_owned(), mission.clone()));
    StoreSnapshot {
        missions: Arc::new(missions.into_iter().collect()),
        ..Default::default()
    }
}

fn stop_of(thread: &str, now: Instant) -> StopTarget {
    StopTarget::arm(thread, &threads(7), now).expect("the thread is loaded")
}

/// One whole click, from the press to the release.
fn click(arming: &mut Arming, thread: &str, shown: &StoreSnapshot, now: Instant) -> StopClick {
    arming.press();
    let click = arming.click_stop(thread, shown, now);
    arming.release();
    click
}

#[test]
fn stop_needs_two_clicks_in_a_row_on_the_same_thread() {
    let (mut arming, shown, now) = (Arming::default(), threads(7), Instant::now());
    let first = click(&mut arming, "a", &shown, now);
    assert!(matches!(first, StopClick::Armed(_)));
    assert!(arming.is_stop_shown("a"));
    let other = click(&mut arming, "b", &shown, now);
    assert!(matches!(other, StopClick::Armed(_)), "another thread");
    assert!(!arming.is_stop_shown("a"));
    let second = click(&mut arming, "b", &shown, now);
    assert_eq!(second, StopClick::Confirmed(stop_of("b", now)));
    assert_eq!(arming.shown(), None);
}

#[test]
fn another_click_or_a_key_takes_the_first_click_back() {
    let (mut arming, shown, now) = (Arming::default(), threads(7), Instant::now());
    let _ = click(&mut arming, "a", &shown, now);
    arming.press();
    assert!(arming.is_stop_shown("a"), "until the click is handled");
    assert!(arming.release());
    let again = click(&mut arming, "a", &shown, now);
    assert!(matches!(again, StopClick::Armed(_)));
    assert!(arming.disarm());
    assert!(!arming.disarm());
    let again = click(&mut arming, "a", &shown, now);
    assert!(matches!(again, StopClick::Armed(_)));
}

#[test]
fn the_first_click_expires_also_while_the_button_is_held_down() {
    let (mut arming, now) = (Arming::default(), Instant::now());
    let first = arming.arm(Armed::Stop(stop_of("a", now)));
    arming.press();
    assert!(arming.expire(first));
    assert_eq!(arming.confirmed_stop("a"), None);

    let second = arming.arm(Armed::Stop(stop_of("a", now)));
    assert!(!arming.expire(first), "a later click has its own time");
    assert!(arming.is_stop_shown("a"));
    assert!(arming.expire(second));
    assert!(!arming.expire(second));
}

#[test]
fn the_second_click_keeps_what_the_first_one_saw_whatever_changed_since() {
    let start = Instant::now();
    for changed in [threads(9), StoreSnapshot::default()] {
        let mut arming = Arming::default();
        let _ = click(&mut arming, "a", &threads(7), start);
        let second = click(&mut arming, "a", &changed, start + SOON);
        assert_eq!(second, StopClick::Confirmed(stop_of("a", start)));
    }
}

#[test]
fn a_late_second_click_stops_nothing_even_if_the_timer_is_later() {
    let (shown, start) = (threads(7), Instant::now());
    let second_after = |after: Duration| {
        let mut arming = Arming::default();
        let _ = click(&mut arming, "a", &shown, start);
        let second = click(&mut arming, "a", &shown, start + after);
        assert_eq!(arming.shown(), None, "one more click only arms");
        second
    };
    let in_time = second_after(STOP_WAITS - Duration::from_millis(1));
    assert_eq!(in_time, StopClick::Confirmed(stop_of("a", start)));
    assert_eq!(second_after(STOP_WAITS), StopClick::Outdated);
}

#[test]
fn nothing_arms_without_a_revision() {
    for shown in [threads(0), StoreSnapshot::default()] {
        let mut arming = Arming::default();
        let first = click(&mut arming, "a", &shown, Instant::now());
        assert_eq!(first, StopClick::Refused(StopRefused));
        assert_eq!(arming.shown(), None);
    }
}
