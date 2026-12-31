use std::sync::Arc;

use akort_client::{
    AkortStore, BackendMode, DeviceScope, MemoryDeviceStorage, StoreSnapshot, connect,
};
use akort_proto::utc_to_timestamp;
use akort_ui_kit::theme::AgentState;
use chrono::DateTime;
use gpui::{AppContext as _, TestAppContext};

use super::{ThreadOrder, ThreadStatus, project_index};
use crate::session::DesktopSession;
use crate::v1;

fn mission(
    id: &str,
    project_id: &str,
    title: &str,
    archived: bool,
    revision: u64,
    counts: Option<v1::AgentCounts>,
) -> v1::Mission {
    v1::Mission {
        r#ref: Some(v1::Ref {
            kind: "mission".to_owned(),
            id: id.to_owned(),
            revision,
            environment_id: "env-local".to_owned(),
        }),
        project_id: project_id.to_owned(),
        title: title.to_owned(),
        archived,
        counts,
        ..Default::default()
    }
}

fn open_session(
    cx: &mut TestAppContext,
    active_id: &str,
    snapshot: StoreSnapshot,
) -> gpui::Entity<DesktopSession> {
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let (store, shadow) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let scope = DeviceScope {
            environment_id: "env-local".to_owned(),
            principal_id: "owner-test".to_owned(),
            device_id: "desktop-local".to_owned(),
        };
        let store = AkortStore::with_storage(
            connected.client.clone(),
            scope,
            Arc::new(MemoryDeviceStorage::new()),
        );
        (store, connected.shadow)
    });
    cx.new(|cx| {
        let mut session = DesktopSession::new(
            rt.clone(),
            store,
            shadow,
            "Shadow",
            active_id.to_owned(),
            false,
            cx,
        );
        session.snapshot = Arc::new(snapshot);
        session
    })
}

#[test]
fn failed_agent_reports_failed_state_and_stays_busy_for_active_filter() {
    let failed_only = ThreadStatus::of(&v1::Mission {
        counts: Some(v1::AgentCounts {
            failed: 1,
            done: 2,
            ..Default::default()
        }),
        ..Default::default()
    });
    assert_eq!(failed_only.state(), Some(AgentState::Failed));
    assert!(failed_only.is_busy());
    assert!(!failed_only.has_open_agents());

    let running_open = ThreadStatus::of(&v1::Mission {
        counts: Some(v1::AgentCounts {
            running: 1,
            ..Default::default()
        }),
        ..Default::default()
    });
    assert!(running_open.has_open_agents());

    let waiting_open = ThreadStatus::of(&v1::Mission {
        counts: Some(v1::AgentCounts {
            waiting: 1,
            ..Default::default()
        }),
        ..Default::default()
    });
    assert!(waiting_open.has_open_agents());

    let queued_open = ThreadStatus::of(&v1::Mission {
        counts: Some(v1::AgentCounts {
            queued: 1,
            ..Default::default()
        }),
        ..Default::default()
    });
    assert!(queued_open.has_open_agents());
}

#[gpui::test]
fn index_orders_by_active_then_latest_activity_and_tracks_archived_threads(
    cx: &mut TestAppContext,
) {
    let mut snapshot = StoreSnapshot::default();
    let missions = Arc::make_mut(&mut snapshot.missions);
    missions.insert(
        "m-active".to_owned(),
        mission("m-active", "proj-a", "Zebra", false, 1, None),
    );
    missions.insert(
        "m-old".to_owned(),
        mission("m-old", "proj-a", "Alpha", false, 2, None),
    );
    missions.insert(
        "m-recent".to_owned(),
        mission("m-recent", "proj-a", "Beta", false, 1, None),
    );
    missions.insert(
        "m-failed".to_owned(),
        mission(
            "m-failed",
            "proj-a",
            "Gamma",
            false,
            1,
            Some(v1::AgentCounts {
                failed: 1,
                ..Default::default()
            }),
        ),
    );
    missions.insert(
        "m-archived".to_owned(),
        mission("m-archived", "proj-a", "Old Work", true, 4, None),
    );

    let agents = Arc::make_mut(&mut snapshot.agents);
    for (agent_id, mission_id, thread_id) in [
        ("a-old", "m-old", "t-old"),
        ("a-recent", "m-recent", "t-recent"),
        ("a-failed", "m-failed", "t-failed"),
    ] {
        missions
            .get_mut(mission_id)
            .expect("the agent's mission")
            .root_id = agent_id.to_owned();
        agents.insert(
            agent_id.to_owned(),
            v1::Agent {
                r#ref: Some(v1::Ref {
                    kind: "agent".to_owned(),
                    id: agent_id.to_owned(),
                    revision: 1,
                    environment_id: "env-local".to_owned(),
                }),
                thread_id: thread_id.to_owned(),
                ..Default::default()
            },
        );
    }

    let requests = Arc::make_mut(&mut snapshot.requests);
    let mut stamp = |req_id: &str, mission_id: &str, seconds: i64| {
        requests.insert(
            req_id.to_owned(),
            v1::OwnerRequest {
                r#ref: Some(v1::Ref {
                    kind: "request".to_owned(),
                    id: req_id.to_owned(),
                    revision: 1,
                    environment_id: "env-local".to_owned(),
                }),
                source_mission_id: Some(mission_id.to_owned()),
                created_at: Some(utc_to_timestamp(
                    DateTime::from_timestamp(seconds, 0).expect("valid timestamp"),
                )),
                ..Default::default()
            },
        );
    };
    stamp("r-old", "m-old", 100);
    stamp("r-recent", "m-recent", 300);
    stamp("r-failed", "m-failed", 200);

    let session = open_session(cx, "m-active", snapshot);
    session.read_with(cx, |session, _| {
        let index = project_index(session);
        let group = index
            .active
            .iter()
            .find(|g| g.project.id == "proj-a")
            .expect("proj-a group");

        let all = group.ordered(
            &index,
            ThreadOrder {
                active_id: "m-active",
                busy_only: false,
            },
        );
        let ids: Vec<&str> = all.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, vec!["m-active", "m-recent", "m-failed", "m-old"]);

        let busy = group.ordered(
            &index,
            ThreadOrder {
                active_id: "m-active",
                busy_only: true,
            },
        );
        let busy_ids: Vec<&str> = busy.iter().map(|(id, _)| *id).collect();
        assert_eq!(busy_ids, vec!["m-active", "m-failed"]);

        assert_eq!(group.archived_thread_count(), 1);
        let archived = group.archived_ordered(&index, "m-active");
        let archived_ids: Vec<&str> = archived.iter().map(|(id, _)| *id).collect();
        assert_eq!(archived_ids, vec!["m-archived"]);
    });
}
