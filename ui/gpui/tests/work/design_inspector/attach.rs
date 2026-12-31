//! The owner attaches a project file, and only the bytes that were on screen.

use std::path::PathBuf;

use akort_client::shadow::atlas::{ENV_LOCAL, MISSION_LIVE, NODE_MAP_VIEW, PROJECT_ATLAS};
use akort_client::{ScenarioInput, v1};
use akort_design_host::DesignBundle;
use akort_gpui::views::design_inspector::{AkDesignSource, latest_digest};
use akort_ui_session::workspace_links::set_workspace_root_for_test;
use gpui::TestAppContext;

use super::bench::{Bench, Surface, first_design, second_design};

const PATH: &str = "web/map.akd";

/// A project folder with one design; it goes with the test.
struct Project(PathBuf);

impl Project {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("akort-inspector-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(root.join("web")).expect("a project folder");
        std::fs::write(root.join(PATH), "design").expect("a design file");
        Self(root)
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

/// The host's copy of the file has the content of `design` from now on.
fn write_on_host(bench: &Bench<'_>, design: &DesignBundle) {
    let seeds = [
        ScenarioInput::SetProjectRoot {
            project_id: PROJECT_ATLAS.to_owned(),
            root_path: "/repo".to_owned(),
        },
        ScenarioInput::SeedDesignFile {
            path: format!("/repo/{PATH}"),
            content_digest: design.digest(),
            valid_json: true,
        },
    ];
    for seed in seeds {
        let injected = bench.rt.block_on(bench.controls.inject(seed));
        injected.expect("the backend is seeded");
    }
}

/// Picks the file for the step on screen and waits until its preview is drawn.
fn preview_picked_file(bench: &mut Bench<'_>, project: &Project, design: &DesignBundle) {
    let root = project.0.clone();
    bench
        .vcx
        .update(|_, cx| set_workspace_root_for_test(Some(root), cx));
    bench.client.serve(design);
    bench.client.push_preview(v1::RenderDesignPreviewResponse {
        title: "Map view".to_owned(),
        content_sha256: design.digest(),
        bundle_artifact_id: "bundle-1".to_owned(),
        check_passed: true,
        ..Default::default()
    });
    bench.click("design-attach");
    assert!(bench.has("design-attach-panel"));
    bench.click("design-attach-file");
    let picked = project.0.join(PATH);
    bench.vcx.simulate_path_prompt_response(|options| {
        assert!(options.files && !options.directories && !options.multiple);
        Some(vec![picked])
    });
    bench.until("the preview to open", |bench| {
        bench.ui(|ui| ui.akdesign_source().is_some())
    });
    bench.until_previewed();
}

fn sent(bench: &Bench<'_>) -> Vec<(Option<v1::attach_design_request::Source>, String)> {
    let attaches = bench.client.state.attaches.lock();
    attaches
        .iter()
        .map(|sent| (sent.source.clone(), sent.content_digest.clone()))
        .collect()
}

fn as_sent(design: &DesignBundle) -> (Option<v1::attach_design_request::Source>, String) {
    let path = v1::attach_design_request::Source::Path(PATH.to_owned());
    (Some(path), design.digest())
}

#[gpui::test]
fn a_picked_file_is_shown_before_it_is_attached(cx: &mut TestAppContext) {
    let (project, design) = (Project::new(), first_design());
    let mut bench = Bench::start(cx, Surface::Inspector);
    write_on_host(&bench, &design);
    preview_picked_file(&mut bench, &project, &design);
    assert_eq!(sent(&bench), [], "looking at it attaches nothing");
    {
        let previews = bench.client.state.preview_requests.lock();
        let asked = previews[0].source.clone();
        let path = v1::render_design_preview_request::Source::WorkspacePath(PATH.to_owned());
        assert_eq!(asked, Some(path));
    }
    let file = AkDesignSource::WorkspaceFile {
        project_id: String::new(),
        rel_path: PATH.to_owned(),
    };
    let key = file.cache_key(ENV_LOCAL, MISSION_LIVE, PROJECT_ATLAS);
    let known = bench.vcx.update(|_, cx| latest_digest(&key, cx));
    assert_eq!(known, Some(design.digest()));

    bench.click("akdesign-attach");
    bench.until("the design to be under review", |bench| {
        let shown = bench.ui(|ui| ui.displayed.clone());
        shown.is_some_and(|shown| shown.key.content_digest == design.digest())
    });
    assert_eq!(sent(&bench), [as_sent(&design)]);
    assert!(bench.ui(|ui| ui.akdesign_source().is_none() && ui.attach_to.is_none()));
    assert_eq!(
        bench.ui(|ui| ui.selected_node_id.clone()).as_deref(),
        Some(NODE_MAP_VIEW)
    );
}

#[gpui::test]
fn a_file_that_changed_after_the_preview_is_not_attached(cx: &mut TestAppContext) {
    let (project, design) = (Project::new(), first_design());
    let mut bench = Bench::start(cx, Surface::Inspector);
    write_on_host(&bench, &design);
    preview_picked_file(&mut bench, &project, &design);

    write_on_host(&bench, &second_design());
    bench.click("akdesign-attach");
    bench.until("the host to answer", |bench| {
        bench.ui(|ui| ui.pending_decisions.is_empty())
    });
    assert_eq!(sent(&bench), [as_sent(&design)], "never the new content");
    assert!(bench.ui(|ui| ui.akdesign_source().is_some()), "still open");
    let status = bench.status();
    assert!(
        !status.is_empty() && status != "Design attached",
        "{status}"
    );
    let has_design = bench.session.read_with(bench.vcx, |s, _| {
        !s.design_artifacts_for_node(NODE_MAP_VIEW).is_empty()
    });
    assert!(!has_design);
}
