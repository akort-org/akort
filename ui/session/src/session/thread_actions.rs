use akort_client::{Command, StoreSnapshot};
use gpui::Context;

use super::{CommandCenterView, DesktopSession, agent::build_command_meta, failures::Failure};
use crate::project_index::{ThreadOrder, ThreadStatus, project_index};
use crate::v1;

fn next_unarchived_mission(session: &DesktopSession, archived_id: &str) -> Option<String> {
    let index = project_index(session);
    let order = ThreadOrder {
        active_id: "",
        busy_only: false,
    };
    let project_id = session
        .snapshot
        .missions
        .get(archived_id)
        .map(|m| m.project_id.trim())
        .filter(|id| !id.is_empty())
        .unwrap_or("workspace");
    if let Some(group) = index
        .active
        .iter()
        .chain(index.archived.iter())
        .find(|group| group.project.id == project_id)
        && let Some((id, _)) = group
            .ordered(&index, order)
            .into_iter()
            .find(|(id, _)| *id != archived_id)
    {
        return Some(id.to_owned());
    }
    index.active.iter().find_map(|group| {
        group
            .ordered(&index, order)
            .into_iter()
            .find(|(id, _)| *id != archived_id)
            .map(|(id, _)| id.to_owned())
    })
}

fn mission_has_open_agents(snapshot: &StoreSnapshot, mission_id: &str) -> bool {
    snapshot
        .missions
        .get(mission_id)
        .is_some_and(|mission| ThreadStatus::of(mission).has_open_agents())
}

impl DesktopSession {
    pub fn archive_mission(
        &mut self,
        mission_id: String,
        expected_revision: u64,
        cx: &mut Context<Self>,
    ) {
        if mission_has_open_agents(&self.snapshot, &mission_id) {
            self.report_failure(Failure::input("Stop its agents first").with_toast(), cx);
            return;
        }
        let target = v1::Target {
            environment_id: self.store.scope().environment_id.clone(),
            mission_id: Some(mission_id.clone()),
            ..Default::default()
        };
        let request = v1::ArchiveMissionRequest {
            meta: Some(build_command_meta(&self.store, target, expected_revision)),
            archived: true,
        };
        let rpc = self.store.submit(Command::ArchiveMission(request));
        let archived_id = mission_id;
        self.run_receipt_with_toast(
            "archive thread",
            rpc,
            Some("Thread archived"),
            cx,
            move |session, _, cx| {
                if session.active_mission_id == archived_id {
                    if let Some(next_id) = next_unarchived_mission(session, &archived_id) {
                        session.select_mission(next_id, cx);
                    } else {
                        session.open_command_center(CommandCenterView::Overview, cx);
                    }
                }
            },
        );
    }

    pub fn restore_mission(
        &mut self,
        mission_id: String,
        expected_revision: u64,
        cx: &mut Context<Self>,
    ) {
        let target = v1::Target {
            environment_id: self.store.scope().environment_id.clone(),
            mission_id: Some(mission_id),
            ..Default::default()
        };
        let request = v1::ArchiveMissionRequest {
            meta: Some(build_command_meta(&self.store, target, expected_revision)),
            archived: false,
        };
        let rpc = self.store.submit(Command::ArchiveMission(request));
        self.run_receipt_with_toast(
            "restore thread",
            rpc,
            Some("Thread restored"),
            cx,
            |_, _, _| {},
        );
    }
}
