//! What counts as a change of a draft, and when a draft goes away.

use std::sync::Arc;

use akort_client::shadow::atlas::THREAD_COORDINATOR;
use gpui::{AppContext as _, Entity, Image, ImageFormat, TestAppContext};

use crate::composer::attachments::{StagedComposerAttachment, stage_pasted_image};
use crate::composer::citations::ComposerCitationsState;
use crate::session::{AgentTarget, DesktopSession};
use crate::test_support::scale::{Scale, ScaleSession};
use crate::test_support::{shadow_session, wait_until};
use crate::v1;
use akort_ui_kit::text_input::{TextInput, TextInputConfig};

const SVG: &[u8] =
    br#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><rect width="8" height="8"/></svg>"#;

fn generation(session: &Entity<DesktopSession>, cx: &TestAppContext) -> u64 {
    session.read_with(cx, |s, _| s.draft_book.generation(THREAD_COORDINATOR))
}

#[gpui::test]
fn a_quote_a_comment_and_a_finished_upload_each_raise_the_generation(cx: &mut TestAppContext) {
    let (rt, _store, session) = shadow_session(cx);
    let before = generation(&session, cx);
    let id = cx.update(|cx| {
        cx.default_global::<ComposerCitationsState>()
            .attach_citation(THREAD_COORDINATOR, v1::MessageCitation::default())
            .expect("quote attached")
    });
    let quoted = generation(&session, cx);
    assert!(quoted > before);

    let comment = cx.update(|cx| {
        let input = cx.new(|cx| TextInput::new(TextInputConfig::single_line("Comment"), cx));
        let state = cx.global_mut::<ComposerCitationsState>();
        let quote = state.item_mut(THREAD_COORDINATOR, 0).expect("the quote");
        quote.comment_input = Some(input.clone());
        input
    });
    assert_eq!(generation(&session, cx), quoted, "drawing is no change");
    comment.update(cx, |input, cx| input.set_text("Why?", cx));
    let commented = generation(&session, cx);
    assert!(commented > quoted);

    cx.update(|cx| {
        let svg = Image::from_bytes(ImageFormat::Svg, SVG.to_vec());
        stage_pasted_image(THREAD_COORDINATOR, &svg, cx).expect("staged");
    });
    let staged = generation(&session, cx);
    assert!(staged > commented);
    session.update(cx, |s, cx| {
        let target = AgentTarget {
            mission_id: s.active_mission_id.clone(),
            agent_id: s.coordinator_agent_id().expect("a coordinator"),
            thread_id: THREAD_COORDINATOR.to_owned(),
        };
        StagedComposerAttachment::start_uploads_for_target(s, &target, cx);
    });
    assert_eq!(generation(&session, cx), staged, "nothing to save yet");
    wait_until(cx, &rt, &session, |s| {
        s.draft_book.generation(THREAD_COORDINATOR) > staged
    });

    let uploaded = generation(&session, cx);
    cx.update(|cx| {
        cx.global_mut::<ComposerCitationsState>()
            .remove_citation(THREAD_COORDINATOR, &id)
    });
    assert!(generation(&session, cx) > uploaded);
}

#[gpui::test]
fn the_draft_of_a_deleted_agent_goes_and_the_others_stay(cx: &mut TestAppContext) {
    let scale = Scale {
        visible_rows: 1,
        other_rows: 1,
        agents: 4,
        threads: 2,
        projects: 1,
    };
    let mut app = ScaleSession::open(scale, cx);
    let threads = ["thread-worker-0000", "thread-worker-0001"];
    app.act(|session, cx| {
        for thread in threads {
            session.set_thread_draft(thread, "Unsent".to_owned(), cx);
        }
    });
    app.publish(|snapshot| {
        Arc::make_mut(&mut snapshot.agents).remove("worker-0000");
    });
    let left = app.session.read_with(&app.vcx, |session, _| {
        threads.map(|thread| session.thread_draft(thread))
    });
    assert_eq!(left, ["", "Unsent"]);
}
