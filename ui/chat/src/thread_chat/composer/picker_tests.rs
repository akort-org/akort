use gpui::TestAppContext;

use super::*;
use crate::agent_chat::{reading_attachments, staged_attachments};
use akort_ui_session::composer::inputs::ComposerMount;
use akort_ui_session::session::{AgentPresentation, AgentTarget};
use akort_ui_session::test_support::{TestDir, test_session};

const THREAD: &str = "thread-picker";

fn binding() -> Binding {
    Binding {
        target: AgentTarget {
            mission_id: "mission".to_owned(),
            agent_id: "agent".to_owned(),
            thread_id: THREAD.to_owned(),
        },
        mount: ComposerMount::Agent(AgentPresentation::Detached),
        block: |_, _| None,
    }
}

#[gpui::test]
fn a_picker_that_cannot_open_says_so_and_names_the_other_ways(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    session.update(cx, |s, cx| {
        apply(&binding(), s, Err("no portal".to_owned()), cx);
    });
    let shown = session.read_with(cx, |s, _| {
        let toast = s.toasts.last().expect("a message");
        let detail = toast.detail.as_ref().map(ToString::to_string);
        (toast.title.to_string(), detail.unwrap_or_default())
    });
    assert_eq!(shown.0, "Cannot open the file picker");
    assert_eq!(shown.1, "Drop or paste the file here instead (no portal)");
}

#[gpui::test]
fn a_cancelled_picker_changes_nothing_and_a_pick_is_staged(cx: &mut TestAppContext) {
    let temp = TestDir::new();
    let path = temp.path().join("notes.md");
    std::fs::write(&path, "# Notes").expect("write file");
    let session = test_session(cx, false);
    session.update(cx, |s, cx| {
        apply(&binding(), s, Ok(None), cx);
        assert!(reading_attachments(THREAD, cx).is_empty());
        assert!(s.toasts.is_empty());
        apply(&binding(), s, Ok(Some(vec![path])), cx);
    });
    cx.run_until_parked();
    let staged = cx.read(|cx| staged_attachments(THREAD, cx));
    assert_eq!(staged.len(), 1);
    assert_eq!(staged[0].name, "notes.md");
}
