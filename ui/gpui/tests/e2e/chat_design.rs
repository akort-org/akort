//! A Figma file sent in the chat, looked at from there, and its copy in the project attached to a step.

use akort_gpui::v1::WorktreePolicy;
use akort_gpui::views::design_inspector::{AkDesignPreviewState, AkDesignSource};

use crate::design_review::Review;
use crate::plan::{digest_in, write_file};
use crate::window::App;

const BOARD_FIG: &[u8] =
    include_bytes!("../../../../daemon/daemon/tests/processes/design_preview/board.fig");
const IN_PROJECT: &str = "design/board.fig";
const MESSAGE: &str = "Build this board";

/// The preview of a source that `is_wanted` accepts is on screen as a picture.
fn until_previewed(app: &mut App, what: &str, is_wanted: fn(&AkDesignSource) -> bool) {
    app.until(what, |app| {
        let is_ready = app.inspector(|ui| {
            let is_drawn = matches!(
                ui.akdesign_state,
                AkDesignPreviewState::Ready { design: Ok(_), .. }
            );
            is_drawn && ui.akdesign_source().is_some_and(is_wanted)
        });
        is_ready && app.has("akdesign-artboard-img")
    });
}

#[test]
fn a_fig_from_the_chat_opens_on_the_canvas_and_its_project_copy_opens_the_step() {
    // Both the owner and the agents work in the project's folder, so the copy there is the one that counts.
    let mut review = Review::open(WorktreePolicy::SharedCheckout);
    review.commit_step();
    let main = review.host.repo.main().to_owned();
    write_file(&main, IN_PROJECT, BOARD_FIG);
    let elsewhere = review.host.repo.dir().join("downloads");
    write_file(&elsewhere, "board.fig", BOARD_FIG);

    let (app, thread) = (&mut review.app, review.root.thread.clone());
    app.pick_file("composer-queue-attach", elsewhere.join("board.fig"));
    app.until_uploaded(&thread);
    app.type_message(MESSAGE);
    app.press_enter();
    review.host.turn(&review.root, MESSAGE);
    app.until("the message with its file", |app| {
        !app.messages(&thread, |item| !item.attachments.is_empty())
            .is_empty()
    });
    let message = app
        .messages(&thread, |item| !item.attachments.is_empty())
        .remove(0);
    assert_eq!(message.attachments.len(), 1);
    assert_eq!(message.attachments[0].name, "board.fig");

    let item_id = message.r#ref.expect("a ref").id;
    let card = format!("att-{item_id}-{}", message.attachments[0].id);
    app.click_when_there(&format!("akd-open-{card}"));
    until_previewed(app, "the attached design", |source| {
        matches!(source, AkDesignSource::Attachment { .. })
    });
    app.click("akdesign-attach");
    let is_offered = app.inspector(|ui| ui.choosing_step || ui.attach_to.is_some());
    assert!(!is_offered, "a file outside the project goes to no step");

    app.click("akdesign-close");
    app.click_when_there("design-attach");
    app.pick_file("design-attach-file", main.join(IN_PROJECT));
    until_previewed(
        app,
        "the project's copy",
        |source| matches!(source, AkDesignSource::WorkspaceFile { rel_path, .. } if rel_path == IN_PROJECT),
    );
    app.click("akdesign-attach");
    app.until_reviewable(1, &digest_in(&main, IN_PROJECT));
    app.approve();
    review.run_ready_starts();
}
