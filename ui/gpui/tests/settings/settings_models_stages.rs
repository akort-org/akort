//! Models: the workflow stages, on until the owner switches them off.

use crate::approvals_support::{Harness, open_harness};
use akort_gpui::session::{SettingsAnchor, SettingsPage, WORKFLOW_STAGES};
use akort_gpui::v1::InteractionMode;
use gpui::{Modifiers, TestAppContext, px, size};

const RESTORE: &str = "workflow-stages-restore";

fn open_models(cx: &mut TestAppContext) -> Harness {
    let mut h = open_harness(cx);
    resize(&mut h, 1512.0, 2400.0);
    h.session.update(&mut h.vcx, |s, cx| {
        s.open_settings(SettingsPage::Models, cx);
    });
    h.vcx.run_until_parked();
    h
}

fn resize(h: &mut Harness, width: f32, height: f32) {
    h.vcx.simulate_resize(size(px(width), px(height)));
    h.vcx.run_until_parked();
}

fn switch_id(stage: &str, on: bool) -> &'static str {
    let state = if on { "on" } else { "off" };
    let id = format!("workflow-stage-{}:{state}", stage.to_ascii_lowercase());
    Box::leak(id.into_boxed_str())
}

fn shows(h: &mut Harness, id: &'static str) -> bool {
    h.vcx.debug_bounds(id).is_some()
}

fn click(h: &mut Harness, id: &'static str) {
    let bounds = h.vcx.debug_bounds(id);
    let center = bounds
        .unwrap_or_else(|| panic!("{id} is on screen"))
        .center();
    h.vcx.simulate_click(center, Modifiers::none());
    h.vcx.run_until_parked();
}

/// The stages a new Workflow-first thread is launched with.
fn launched(h: &Harness) -> String {
    let stages = h
        .session
        .read_with(&h.vcx, |s, _| s.workflow_stages_ref(InteractionMode::Plan));
    stages.expect("a workflow has stages").id
}

#[gpui::test]
fn every_stage_is_on_until_it_is_switched_off(cx: &mut TestAppContext) {
    let mut h = open_models(cx);
    assert!(shows(&mut h, "workflow-stages"));
    for stage in &WORKFLOW_STAGES {
        assert!(shows(&mut h, switch_id(stage.name, true)), "{}", stage.name);
    }
    assert!(!shows(&mut h, RESTORE), "nothing to restore");
    assert_eq!(
        launched(&h),
        "workflow:research,spec,build,review,verify,ship"
    );

    click(&mut h, switch_id("Verify", true));
    assert!(shows(&mut h, switch_id("Verify", false)));
    assert_eq!(launched(&h), "workflow:research,spec,build,review,ship");
    click(&mut h, switch_id("Research", true));
    assert_eq!(launched(&h), "workflow:spec,build,review,ship");
    click(&mut h, switch_id("Verify", false));
    assert_eq!(launched(&h), "workflow:spec,build,review,verify,ship");

    click(&mut h, RESTORE);
    assert_eq!(
        launched(&h),
        "workflow:research,spec,build,review,verify,ship"
    );
    assert!(!shows(&mut h, RESTORE));
}

#[gpui::test]
fn the_last_stage_cannot_be_switched_off(cx: &mut TestAppContext) {
    let mut h = open_models(cx);
    for stage in WORKFLOW_STAGES.iter().filter(|stage| stage.name != "Build") {
        click(&mut h, switch_id(stage.name, true));
    }
    click(&mut h, switch_id("Build", true));
    assert!(shows(&mut h, switch_id("Build", true)));
    assert_eq!(launched(&h), "workflow:build");
    click(&mut h, switch_id("Ship", false));
    click(&mut h, switch_id("Build", true));
    assert_eq!(launched(&h), "workflow:ship", "it is free again");
}

#[gpui::test]
fn a_link_scrolls_to_the_stages(cx: &mut TestAppContext) {
    let mut h = open_models(cx);
    resize(&mut h, 1512.0, 480.0);
    h.session.update(&mut h.vcx, |s, cx| {
        s.open_settings_at(SettingsPage::Models, SettingsAnchor::WorkflowStages, cx);
    });
    h.vcx.run_until_parked();
    let view = h.vcx.debug_bounds("settings-scroll").expect("the page");
    let card = h.vcx.debug_bounds("settings-anchor").expect("outlined");
    assert!(
        card.top() >= view.top() && card.top() < view.bottom(),
        "{card:?} in {view:?}"
    );
}

#[gpui::test]
fn a_narrow_window_clips_no_stage(cx: &mut TestAppContext) {
    let mut h = open_models(cx);
    click(&mut h, switch_id("Spec", true));
    for width in [620.0, 400.0] {
        resize(&mut h, width, 3000.0);
        let mut ids = vec!["workflow-stages", RESTORE];
        ids.extend(WORKFLOW_STAGES.map(|stage| switch_id(stage.name, stage.name != "Spec")));
        for id in ids {
            let bounds = h.vcx.debug_bounds(id).expect(id);
            assert!(
                bounds.left() >= px(24.0) && bounds.right() <= px(width - 24.0),
                "{id} at {width}: {bounds:?}"
            );
        }
    }
}
