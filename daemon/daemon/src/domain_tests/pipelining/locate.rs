use akort_proto::v1;

use crate::AkortDaemon;
use crate::daemon::DaemonConfig;
use crate::error::issue;
use crate::plan_engine::pipelining::RepoBinding;
use crate::plan_engine::pipelining::test_support::Repo;
use crate::state::NodeMeta;

const NODE: &str = "lane-n";

#[tokio::test]
async fn the_binding_follows_node_mission_and_project() {
    let repo = Repo::new();
    let config = DaemonConfig::new(repo.dir().join("state"));
    let daemon = AkortDaemon::open(config).expect("open daemon");
    let bindings = daemon
        .host(|tx| {
            for (node, mission) in [(NODE, "m-bound"), ("unbound", "m-unbound")] {
                let meta = NodeMeta {
                    mission_id: mission.into(),
                    ..Default::default()
                };
                tx.internal().nodes.insert(node.into(), meta);
                tx.put(v1::Mission {
                    r#ref: Some(tx.make_ref("missions", mission, 1)),
                    project_id: format!("project-{mission}"),
                    ..Default::default()
                });
            }
            let insert = "INSERT INTO project_repo_bindings (project_id, repo_root, updated_at) VALUES ('project-m-bound', '/the repo', 'now')";
            tx.sql()
                .execute(insert, [])
                .map_err(|_| issue(v1::IssueCode::Unsupported))?;
            [NODE, "unbound", "unknown"]
                .into_iter()
                .map(|node| RepoBinding::current(tx, node))
                .collect::<Result<Vec<_>, _>>()
        })
        .await
        .expect("host")
        .expect("bindings");
    let bound = RepoBinding {
        project_id: "project-m-bound".into(),
        repo_root: "/the repo".into(),
    };
    assert_eq!(bindings, [Some(bound), None, None]);
}
