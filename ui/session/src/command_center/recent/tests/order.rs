//! Rows without a time, on a host whose clock went back.

use std::sync::Arc;

use akort_client::v1;
use gpui::TestAppContext;

use super::activity_row;
use crate::command_center::recent::{RecentQuery, items};
use crate::command_center::{EventKey, RecentItem};
use crate::test_support::test_session;

#[gpui::test]
fn undated_rows_keep_their_cursor_order_after_a_clock_step_back(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    let base = 1_778_544_000;
    let mut ids = Vec::new();
    let mut rows = Vec::new();
    // Cursor 1 is five minutes ahead of cursor 3, and 2 and 4 have no time.
    for (cursor, seconds) in [(1, Some(300)), (2, None), (3, Some(0)), (4, None)] {
        let (id, mut row) = activity_row(
            cursor,
            v1::ActivityKind::AgentFailed,
            v1::ActivitySeverity::Error,
            base + seconds.unwrap_or_default(),
            Some(&format!("m{cursor}")),
            "Thread",
        );
        if seconds.is_none() {
            row.occurred_at = None;
        }
        ids.push(id.clone());
        rows.push((id, row));
    }
    session.update(cx, |s, _| {
        let feed = Arc::make_mut(&mut Arc::make_mut(&mut s.snapshot).activity);
        feed.rows = rows.into_iter().collect();
    });
    session.read_with(cx, |s, _| {
        let list = items(s, &RecentQuery::default());
        let key = |item: &RecentItem| item.keys[0].clone();
        let expected = [3, 1, 0, 2].map(|at| EventKey::Host(ids[at].clone()));
        assert_eq!(list.iter().map(key).collect::<Vec<_>>(), expected);
        assert_eq!((list[0].at_ms, list[1].at_ms), (0, 0), "no invented time");
    });
}
