use gpui::TestAppContext;

use super::*;

fn entries(cx: &mut App) -> usize {
    cx.default_global::<RichTextCache>().entry_count()
}

#[gpui::test]
fn a_streamed_reply_keeps_one_entry(cx: &mut TestAppContext) {
    let reply = "Some **bold** words. ".repeat(20);
    cx.update(|cx| {
        cached_rich_message("other", "Another message", cx);
        for end in 1..=300 {
            begin_rich_text_frame(cx);
            let message = cached_rich_message("reply", &reply[..end], cx);
            assert_eq!(*message.source(), reply[..end]);
        }
        assert_eq!(entries(cx), 2, "the reply has one entry, the other its own");
    });
}

#[gpui::test]
fn a_text_is_parsed_once_until_it_changes(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let first = cached_rich_message("m", "Only words", cx);
        assert!(first.plain().is_some());
        begin_rich_text_frame(cx);
        let again = cached_rich_message("m", "Only words", cx);
        assert!(Arc::ptr_eq(&first, &again));
        let changed = cached_rich_message("m", "Only *words*", cx);
        assert!(!Arc::ptr_eq(&first, &changed));
        assert!(changed.plain().is_none());
    });
}

#[gpui::test]
fn the_message_drawn_longest_ago_goes_first(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let old = cached_rich_message("old", "Old", cx);
        begin_rich_text_frame(cx);
        let kept = cached_rich_message("kept", "Kept", cx);
        for ix in 0..MAX_RICH_TEXT_CACHE_ENTRIES - 1 {
            begin_rich_text_frame(cx);
            cached_rich_message(&format!("m-{ix}"), "Text", cx);
        }
        assert_eq!(entries(cx), MAX_RICH_TEXT_CACHE_ENTRIES);
        assert!(Arc::ptr_eq(&kept, &cached_rich_message("kept", "Kept", cx)));
        assert!(!Arc::ptr_eq(&old, &cached_rich_message("old", "Old", cx)));
    });
}
