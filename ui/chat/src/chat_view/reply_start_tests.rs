use super::super::model::ChatModel;
use super::super::registry::Surface;
use super::super::reply_rows::ReplyStart;
use super::super::test_rows::{REPLY_ROWS_BEFORE, TestThread, text};
use super::*;

/// A view of ten rows of a reply whose start is not loaded.
fn view() -> (TestThread, ChatView) {
    let mut thread = TestThread::of_reply();
    thread.append(10, |_| text("# words "));
    let mut view = ChatView::new(Surface::InlineAgent, |_, _, _| 0.0);
    sync(&thread, &mut view);
    (thread, view)
}

fn sync(thread: &TestThread, view: &mut ChatView) {
    view.sync(&ChatModel {
        window: thread.window(),
        ..Default::default()
    });
}

/// The rows of messages that show, without the control above them.
fn shown(view: &ChatView) -> usize {
    let rows = view.rows();
    let shown = (0..rows.len()).filter_map(|position| rows.row(position)?.item);
    shown.count()
}

#[test]
fn it_loads_five_pages_and_then_shows_the_source() {
    let (mut thread, mut view) = view();
    assert_eq!(view.rows().reply_start(), ReplyStart::Awaited);
    assert_eq!(shown(&view), 0);
    for page in 0..PAGES_BY_ITSELF {
        for status in [OlderStatus::Loading, OlderStatus::Waiting] {
            assert_eq!(view.start_step(&status), StartStep::Nothing);
        }
        assert_eq!(view.start_step(&OlderStatus::More), StartStep::Load);
        thread.prepend(3, |_| text("words "));
        sync(&thread, &mut view);
        assert_eq!(shown(&view), 0, "page {page}");
    }
    assert_eq!(view.start_step(&OlderStatus::More), StartStep::GiveUp);
    view.start.is_given_up = true;
    sync(&thread, &mut view);
    assert_eq!(view.rows().reply_start(), ReplyStart::Missing);
    assert_eq!(shown(&view), 25);
    assert_eq!(view.start_step(&OlderStatus::More), StartStep::Nothing);

    let left = usize::try_from(REPLY_ROWS_BEFORE).expect("small") - 15;
    thread.prepend(left, |_| text("words "));
    sync(&thread, &mut view);
    assert_eq!(view.rows().reply_start(), ReplyStart::Loaded);
    assert_eq!(shown(&view), thread.ordinals.len());
    assert_eq!(view.start_step(&OlderStatus::More), StartStep::Nothing);
    assert_eq!(view.start.pages, 0, "the next reply gets its own pages");
}

#[test]
fn a_failure_or_a_start_that_is_gone_ends_the_wait() {
    for status in [OlderStatus::Failed("link down".into()), OlderStatus::Start] {
        let (_, mut view) = view();
        assert_eq!(view.start_step(&OlderStatus::Unknown), StartStep::Nothing);
        assert_eq!(view.start_step(&status), StartStep::GiveUp, "{status:?}");
    }
}
