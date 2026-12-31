//! A card in a narrow chat: the name stays readable, nothing sticks out, and a failure can be tried again.

use akort_client::shadow::atlas::PROJECT_ATLAS;
use akort_client::{ClientError, v1};
use akort_gpui::views::agent_chat::design_card::source_card_cache_key;
use akort_gpui::views::design_inspector::akdesign::AkDesignSource;
use gpui::{Bounds, Pixels, TestAppContext, VisualTestContext, px, size};

use super::harness::{ChatBodyHost, PNG_4X3, boot, click, draw, drive_card, passed};

const DSL: &str = "frame \"Card\" {}";
const WIDTH: f32 = 390.0;

fn file() -> AkDesignSource {
    AkDesignSource::WorkspaceFile {
        project_id: PROJECT_ATLAS.to_owned(),
        rel_path: "design/hero.akd".to_owned(),
    }
}

fn fence() -> AkDesignSource {
    AkDesignSource::Inline {
        title: "Card".to_owned(),
        source: DSL.to_owned(),
        pill: ".akd",
    }
}

fn bounds(cx: &mut VisualTestContext, selector: &'static str) -> Bounds<Pixels> {
    let bounds = cx.debug_bounds(selector);
    bounds.unwrap_or_else(|| panic!("{selector} is not on screen"))
}

fn assert_inside(cx: &mut VisualTestContext, card: &'static str, parts: &[&'static str]) {
    let card = bounds(cx, card);
    assert!(card.size.width <= px(WIDTH));
    for part in parts {
        let part_bounds = bounds(cx, part);
        assert!(
            part_bounds.left() >= card.left()
                && part_bounds.right() <= card.right()
                && part_bounds.top() >= card.top()
                && part_bounds.bottom() <= card.bottom(),
            "{part}: {part_bounds:?} in {card:?}"
        );
    }
}

#[gpui::test]
fn the_name_keeps_its_width_and_the_buttons_stay_inside(cx: &mut TestAppContext) {
    let (rt, session, store, intercept) = boot(cx);
    let long = "A very long name for one design ".repeat(5);
    for _ in 0..2 {
        intercept.push_preview(v1::RenderDesignPreviewResponse {
            warning_count: 1_234,
            ..passed(&long)
        });
        intercept.push_png(PNG_4X3);
    }
    let keys = session.read_with(cx, |s, _| {
        [fence(), file()].map(|source| source_card_cache_key(s, None, &source))
    });
    let (_, vcx) = cx.add_window_view(|_, _| ChatBodyHost {
        session: session.clone(),
        target: None,
        message_key: "m".to_owned(),
        body: format!("```akd\n{DSL}\n```\nSee design/hero.akd"),
    });
    vcx.simulate_resize(size(px(WIDTH), px(900.0)));
    draw(vcx);
    for key in &keys {
        drive_card(&rt, vcx, key);
    }
    draw(vcx);

    for title in ["akd-title-fence-m-0", "akd-title-link-m-1-0"] {
        let width = bounds(vcx, title).size.width;
        assert!(width >= px(120.0), "{title}: {width:?}");
    }
    assert_inside(
        vcx,
        "akd-card-fence-m-0",
        &[
            "akd-title-fence-m-0",
            "akd-pill-fence-m-0-.akd",
            "akd-status-fence-m-0-1234 warnings",
            "akd-toggle-fence-m-0",
            "akd-open-fence-m-0",
        ],
    );
    assert_inside(
        vcx,
        "akd-card-link-m-1-0",
        &[
            "akd-title-link-m-1-0",
            "akd-pill-link-m-1-0-.akd",
            "akd-status-link-m-1-0-1234 warnings",
            "akd-refresh-link-m-1-0",
            "akd-open-link-m-1-0",
        ],
    );
    store.close();
}

#[gpui::test]
fn a_long_reason_wraps_beside_retry(cx: &mut TestAppContext) {
    let (rt, session, store, intercept) = boot(cx);
    let in_words = "the design is broken ".repeat(6)[..120].to_owned();
    for reason in [in_words, "x".repeat(120)] {
        intercept.push_preview_err(ClientError::InvalidArgument(reason));
    }
    let keys = session.read_with(cx, |s, _| {
        [fence(), file()].map(|source| source_card_cache_key(s, None, &source))
    });
    let (_, vcx) = cx.add_window_view(|_, _| ChatBodyHost {
        session: session.clone(),
        target: None,
        message_key: "m".to_owned(),
        body: format!("```akd\n{DSL}\n```\nSee design/hero.akd"),
    });
    vcx.simulate_resize(size(px(WIDTH), px(900.0)));
    draw(vcx);
    for key in &keys {
        drive_card(&rt, vcx, key);
    }
    draw(vcx);

    for (card, reason, retry) in [
        (
            "akd-card-fence-m-0",
            "akd-reason-fence-m-0",
            "akd-retry-fence-m-0",
        ),
        (
            "akd-card-link-m-1-0",
            "akd-reason-link-m-1-0",
            "akd-retry-link-m-1-0",
        ),
    ] {
        assert_inside(vcx, card, &[reason, retry]);
        let (reason, retry) = (bounds(vcx, reason), bounds(vcx, retry));
        assert!(reason.right() <= retry.left(), "{reason:?} {retry:?}");
    }
    store.close();
}

#[gpui::test]
fn a_lost_picture_is_a_failure_and_retry_brings_it_back(cx: &mut TestAppContext) {
    let (rt, session, store, intercept) = boot(cx);
    for _ in 0..2 {
        intercept.push_preview(passed("Card"));
        intercept.push_artifact_err(ClientError::Transport("the picture is gone".to_owned()));
    }
    let keys = session.read_with(cx, |s, _| {
        [fence(), file()].map(|source| source_card_cache_key(s, None, &source))
    });
    let (_, vcx) = cx.add_window_view(|_, _| ChatBodyHost {
        session: session.clone(),
        target: None,
        message_key: "m".to_owned(),
        body: format!("```akd\n{DSL}\n```\nSee design/hero.akd"),
    });
    draw(vcx);
    for key in &keys {
        drive_card(&rt, vcx, key);
    }
    draw(vcx);

    for (key, failed, passed_pill, retry) in [
        (
            &keys[0],
            "akd-status-fence-m-0-Preview failed",
            "akd-status-fence-m-0-0 errors",
            "akd-retry-fence-m-0",
        ),
        (
            &keys[1],
            "akd-status-link-m-1-0-Preview failed",
            "akd-status-link-m-1-0-0 errors",
            "akd-retry-link-m-1-0",
        ),
    ] {
        assert!(vcx.debug_bounds(failed).is_some(), "{failed}");
        assert!(vcx.debug_bounds(passed_pill).is_none(), "{passed_pill}");
        intercept.push_preview(passed("Card"));
        intercept.push_png(PNG_4X3);
        click(vcx, retry);
        drive_card(&rt, vcx, key);
        draw(vcx);
        assert!(vcx.debug_bounds(failed).is_none(), "{failed}");
        assert!(vcx.debug_bounds(passed_pill).is_some(), "{passed_pill}");
        assert!(vcx.debug_bounds(retry).is_none(), "{retry}");
    }
    store.close();
}
