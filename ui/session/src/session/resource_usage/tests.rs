use gpui::TestAppContext;

use super::{FetchError, ResourceUsageState, TickAction, VisibilityAction};
use crate::session::{CommandCenterView, ManagementView, SettingsPage};
use crate::test_support::test_session;
use crate::v1;

fn sample_usage(used_bytes: u64) -> v1::GetResourceUsageResponse {
    v1::GetResourceUsageResponse {
        unavailable_reason: None,
        pool_bytes: 54 << 30,
        shared_max_bytes: 28 << 30,
        rows: vec![v1::ProjectMemory {
            project_id: "proj-atlas".to_owned(),
            used_bytes,
            max_bytes: Some(26 << 30),
            high_bytes: None,
            state: Some(v1::LimitState::Applied as i32),
            detail: String::new(),
        }],
        shared_error: None,
    }
}

#[test]
fn visibility_starts_poll_and_hiding_stops_it() {
    let mut state = ResourceUsageState::default();
    assert_eq!(state.set_visible(false), VisibilityAction::None);

    let VisibilityAction::Start {
        generation,
        fetch_now,
    } = state.set_visible(true)
    else {
        panic!("expected poll to start");
    };
    assert!(fetch_now);
    assert_eq!(state.tick(generation), TickAction::Fetch);

    let seq = state.begin_fetch(1).expect("fetch begins");
    assert_eq!(state.tick(generation), TickAction::Skip);
    assert!(state.begin_fetch(1).is_none(), "never two requests at once");

    assert!(!state.finish_fetch(seq, Ok(sample_usage(10 << 30)), 1));
    assert_eq!(state.tick(generation), TickAction::Fetch);

    assert_eq!(state.set_visible(false), VisibilityAction::Stop);
    assert_eq!(state.tick(generation), TickAction::Stop);
}

#[test]
fn failed_read_keeps_last_response_and_marks_stale() {
    let mut state = ResourceUsageState::default();
    state.set_visible(true);
    let seq1 = state.begin_fetch(1).expect("fetch 1");
    assert!(!state.finish_fetch(seq1, Ok(sample_usage(19 << 30)), 1));
    assert_eq!(state.view().stale_error, None);
    assert_eq!(
        state.view().response.as_ref().expect("stored").rows[0].used_bytes,
        19 << 30
    );

    let seq2 = state.begin_fetch(1).expect("fetch 2");
    assert!(!state.finish_fetch(seq2, Err(FetchError::Other("host unreachable".into())), 1));
    assert_eq!(
        state.view().stale_error.as_deref(),
        Some("host unreachable")
    );
    assert_eq!(
        state.view().response.as_ref().expect("kept").rows[0].used_bytes,
        19 << 30
    );

    let seq3 = state.begin_fetch(1).expect("fetch 3");
    assert!(!state.finish_fetch(seq3, Ok(sample_usage(20 << 30)), 1));
    assert_eq!(state.view().stale_error, None);
    assert_eq!(
        state.view().response.as_ref().expect("updated").rows[0].used_bytes,
        20 << 30
    );
}

#[test]
fn refresh_during_in_flight_reruns_once_settled_while_visible() {
    let mut state = ResourceUsageState::default();
    state.set_visible(true);
    let seq1 = state.begin_fetch(1).expect("fetch 1");
    assert!(!state.request_refresh());
    assert!(state.finish_fetch(seq1, Ok(sample_usage(1 << 30)), 1));

    let seq2 = state.begin_fetch(1).expect("fetch 2");
    assert!(!state.request_refresh());
    assert_eq!(state.set_visible(false), VisibilityAction::Stop);
    assert!(!state.finish_fetch(seq2, Ok(sample_usage(2 << 30)), 1));
}

#[gpui::test]
fn visibility_tracks_project_settings_and_command_center(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    session.update(cx, |s, cx| {
        s.open_settings(SettingsPage::Accounts, cx);
        assert!(!s.resource_usage_visible());

        s.open_project_settings("proj-atlas".to_owned(), cx);
        assert!(s.resource_usage_visible());

        s.close_settings(cx);
        s.open_management(Some(ManagementView::Docs), cx);
        assert!(!s.resource_usage_visible());

        s.toggle_command_center(cx);
        assert!(s.resource_usage_visible());

        s.close_command_center(cx);
        assert!(!s.resource_usage_visible());

        s.open_command_center(CommandCenterView::Ongoing, cx);
        assert!(s.resource_usage_visible());

        s.open_command_center(CommandCenterView::Overview, cx);
        assert!(!s.resource_usage_visible());

        s.open_command_center(CommandCenterView::Recent, cx);
        assert!(!s.resource_usage_visible());
    });
}
