use super::super::registry::Surface;
use super::super::test_rows::{TestThread, id};
use super::*;

#[test]
fn an_open_tool_row_stays_open_until_its_message_leaves_the_window() {
    let mut thread = TestThread::new(3);
    let keys: Vec<SharedString> = thread.ordinals.iter().map(|o| id(*o).into()).collect();
    let mut view = ChatView::new(Surface::Coordinator, |_, _, _| 0.0);
    view.toggle_tool(&keys[0]);
    view.toggle_tool(&keys[2]);
    assert!(view.is_tool_open(&keys[0]) && !view.is_tool_open(&keys[1]));

    thread.trim(1);
    view.reader.retain_loaded(&thread.window());
    assert!(!view.is_tool_open(&keys[0]));
    assert!(view.is_tool_open(&keys[2]));
    view.toggle_tool(&keys[2]);
    assert!(!view.is_tool_open(&keys[2]));
}
