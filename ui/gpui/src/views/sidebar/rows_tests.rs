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

#[gpui::test]
fn projects_follow_their_latest_activity_and_empty_ones_come_last(cx: &mut TestAppContext) {
    let scale = Scale {
        visible_rows: 2,
        other_rows: 2,
        agents: 4,
        threads: 4,
        projects: 2,
    };
    let mut app = ScaleApp::open(scale, cx);
    let listed = |app: &ScaleApp, folded: bool| -> Vec<String> {
        app.session.read_with(&app.vcx, |session, _| {
            let content = ContentMemo::default().content(session, None, folded);
            match content.0.as_ref() {
                RailContent::Rows(rows) => rows
                    .iter()
                    .filter_map(|row| match row {
                        RailRow::Project { project, .. } => Some(project.id.clone()),
                        _ => None,
                    })
                    .collect(),
                RailContent::Tiles(tiles) => {
                    tiles.iter().map(|tile| tile.project.id.clone()).collect()
                }
            }
        })
    };
    for newest in [mission_id(0), mission_id(1)] {
        let mut project_id = String::new();
        app.publish(|snapshot| {
            let projects = Arc::make_mut(&mut snapshot.projects);
            let mut empty = projects.values().next().expect("a project").clone();
            empty.name = "  A first name".to_owned();
            empty.r#ref.as_mut().expect("a ref").id = "project-empty".to_owned();
            projects.insert("project-empty".to_owned(), empty);
            for (id, mission) in Arc::make_mut(&mut snapshot.missions) {
                let seconds = if *id == newest { 9_000_000_000 } else { 1 };
                let at = chrono::DateTime::from_timestamp(seconds, 0).expect("a time");
                mission.stale_since = Some(akort_proto::utc_to_timestamp(at));
                if *id == newest {
                    project_id.clone_from(&mission.project_id);
                }
            }
        });
        for folded in [false, true] {
            let projects = listed(&app, folded);
            assert_eq!(projects.len(), 3, "{projects:?}");
            assert_eq!(projects.first(), Some(&project_id), "{projects:?}");
            assert_eq!(projects.last().map(String::as_str), Some("project-empty"));
        }
    }
}
