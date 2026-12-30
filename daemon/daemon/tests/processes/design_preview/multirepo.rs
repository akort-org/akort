use std::path::Path;

use akort_daemon_kernel::state::{AgentMeta, MissionMeta};
use akort_daemon_runtime::fixture::ids;
use akort_proto::v1;
use tonic::Code;

use super::support::*;
use crate::common::local;

fn tracked(name: &str, root: &Path) -> v1::TrackedFolder {
    v1::TrackedFolder {
        path: root.to_string_lossy().into_owned(),
        name: name.to_owned(),
    }
}

#[tokio::test]
async fn a_project_with_only_a_tracked_folder_renders() {
    const PROJECT: &str = "proj-tracked-only";
    const MISSION: &str = "mission-tracked-only";
    const AGENT: &str = "agent-tracked-only";
    let env = Env::new("preview-tracked");
    let workspace = Workspace::new("preview-tracked-ws");
    workspace.write("screens/home.akd", board("#3b82f6"));
    let settings = v1::ProjectSettings {
        tracked_folders: vec![tracked("main", workspace.root())],
        ..Default::default()
    };
    env.daemon
        .host(move |tx| {
            akort_daemon_workspace::projects::write_project_settings(
                tx.sql, PROJECT, &settings, tx.now,
            )
            .expect("write project settings");
            tx.put(v1::Project {
                r#ref: Some(tx.make_ref("projects", PROJECT, 1)),
                name: PROJECT.to_owned(),
                workspace_ref: None,
                created_at: None,
                settings: Some(settings),
            });
            tx.put(v1::Mission {
                r#ref: Some(tx.make_ref("missions", MISSION, 1)),
                project_id: PROJECT.to_owned(),
                title: MISSION.to_owned(),
                owner_epoch: 1,
                ..Default::default()
            });
            let mission = MissionMeta {
                owner_epoch: 1,
                ..Default::default()
            };
            tx.internal().missions.insert(MISSION.to_owned(), mission);
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", AGENT, 1)),
                role_key: "implementer".into(),
                ..Default::default()
            });
            let agent = AgentMeta {
                mission_id: MISSION.to_owned(),
                ..Default::default()
            };
            tx.internal().agents.insert(AGENT.to_owned(), agent);
            Ok(())
        })
        .await
        .expect("host")
        .expect("commit");

    let owned = env.picture(at_path(PROJECT, "screens/home.akd")).await;
    env.fetch_png(&owned).await;
    let agent = Agent::mint(&env, AGENT, MISSION).await;
    let answer = agent.preview(&env, at_path("", "screens/home.akd")).await;
    let answer = answer.expect("agent preview");
    assert_drawn(&answer);
    assert_eq!(answer.content_sha256, owned.content_sha256);
}

#[tokio::test]
async fn the_folder_a_mission_selected_wins_over_the_project_binding() {
    let env = Env::new("preview-selected");
    let (bound, selected) = (
        Workspace::new("preview-bound-ws"),
        Workspace::new("preview-selected-ws"),
    );
    bound.write("bound_only.akd", board("#3b82f6"));
    bound.write("shared.akd", board("#3b82f6"));
    selected.write("selected_only.akd", board("#ef4444"));
    selected.write("shared.akd", board("#ef4444"));
    env.bind(ids::PROJECT_ATLAS, bound.root()).await;

    let settings = v1::ProjectSettings {
        tracked_folders: vec![
            tracked("bound", bound.root()),
            tracked("selected", selected.root()),
        ],
        ..Default::default()
    };
    let target = vec![selected.root().to_string_lossy().into_owned()];
    env.daemon
        .host(move |tx| {
            akort_daemon_workspace::projects::write_project_settings(
                tx.sql,
                ids::PROJECT_ATLAS,
                &settings,
                tx.now,
            )
            .expect("write tracked folders");
            let project = tx.get::<v1::Project>(ids::PROJECT_ATLAS).cloned();
            let mut project = project.expect("atlas project");
            project.settings = Some(settings);
            tx.put(project);
            tx.internal()
                .missions
                .get_mut(ids::MISSION_LIVE)
                .expect("mission meta")
                .target_folders = target.clone();
            let mission = tx.get::<v1::Mission>(ids::MISSION_LIVE).cloned();
            let mut mission = mission.expect("live mission");
            mission.target_folders = target;
            tx.put(mission);
            Ok(())
        })
        .await
        .expect("host")
        .expect("commit");

    let agent = Agent::mint(&env, ids::AGENT_EVENTS, ids::MISSION_LIVE).await;
    let found = agent.preview(&env, at_path("", "selected_only.akd")).await;
    assert_drawn(&found.expect("a file of the selected folder"));
    let hidden = agent.preview(&env, at_path("", "bound_only.akd")).await;
    let hidden = hidden.expect_err("a file of the bound folder");
    assert_eq!(hidden.code(), Code::NotFound, "{hidden}");

    let as_mission = |path: &str| v1::RenderDesignPreviewRequest {
        target: Some(v1::Target {
            mission_id: Some(ids::MISSION_LIVE.to_owned()),
            ..local()
        }),
        ..at_path(ids::PROJECT_ATLAS, path)
    };
    env.picture(as_mission("selected_only.akd")).await;
    let from_bound = env.picture(at_path(ids::PROJECT_ATLAS, "shared.akd")).await;
    let from_selected = env.picture(as_mission("shared.akd")).await;
    assert_ne!(from_bound.content_sha256, from_selected.content_sha256);
    assert_ne!(from_bound.png_sha256, from_selected.png_sha256);
}
