use std::sync::Arc;

use akort_ui_kit::theme::AgentState;
use akort_ui_session::test_support::scale::{Scale, mission_id};
use gpui::TestAppContext;

use super::{ContentMemo, MissionRow, RailContent, RailRow};
use crate::v1;
use crate::views::shell::ShellUiState;
use crate::window_tests::scale::ScaleApp;

fn mission_row(app: &ScaleApp, ui: Option<&ShellUiState>, target_id: &str) -> Option<MissionRow> {
    app.session.read_with(&app.vcx, |session, _| {
        let mut memo = ContentMemo::default();
        let content = memo.content(session, ui, false);
        let RailContent::Rows(rows) = content.0.as_ref() else {
            panic!("unfolded sidebar must build rows");
        };
        rows.iter().find_map(|row| match row {
            RailRow::Mission(mission) if mission.id.as_ref() == target_id => Some(mission.clone()),
            _ => None,
        })
    })
}

#[gpui::test]
fn waiting_mission_with_done_children_counts_all_agents_and_stays_out_of_busy_filter(
    cx: &mut TestAppContext,
) {
    let scale = Scale {
        visible_rows: 2,
        other_rows: 2,
        agents: 4,
        threads: 2,
        projects: 2,
    };
    let mut app = ScaleApp::open(scale, cx);
    let inactive_id = mission_id(1);
    app.publish(|snapshot| {
        let mission = Arc::make_mut(&mut snapshot.missions)
            .get_mut(&inactive_id)
            .expect("the second thread");
        mission.counts = Some(v1::AgentCounts {
            waiting: 1,
            done: 12,
            ..Default::default()
        });
    });

    let row = mission_row(&app, None, &inactive_id).expect("the waiting mission row");
    assert_eq!(row.status.agent_count(), 13);
    assert_eq!(row.status.state(), Some(AgentState::Waiting));
    assert_eq!(row.status.summary(row.route), "1 Waiting · 12 Done");

    let busy_filter = ShellUiState {
        filter_active_missions: true,
        ..Default::default()
    };
    assert!(mission_row(&app, Some(&busy_filter), &inactive_id).is_none());
    assert!(mission_row(&app, Some(&busy_filter), &mission_id(0)).is_some());
}
