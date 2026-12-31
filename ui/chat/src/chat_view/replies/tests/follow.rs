//! Each change computes and measures the rows it can reach, and ends where a fresh computation does.

use super::chat::{Chat, Cost, chat_of, id, ids, tool};
use super::generate::Generator;
use super::*;
use crate::chat_view::test_rows::text;

fn reply(rows: usize) -> String {
    let line = "Some words with **bold** ones, and `code`.\n";
    line.repeat(rows * ROW / line.len() + 1)[..rows * ROW].to_owned()
}

fn cost(computed: usize, measured: impl IntoIterator<Item = usize>) -> Cost {
    Cost {
        computed,
        measured: ids(measured),
    }
}

#[test]
fn a_change_reaches_only_the_rows_it_must() {
    let doc = reply(12);
    let texts = split(&doc);
    let mut chat = chat_of(&texts, 1..=4);
    assert_eq!(chat.sync(), cost(0, []));

    chat.put(5, "The last ");
    assert_eq!(chat.sync(), cost(2, [4, 5]), "a row fills up and one comes");
    chat.assert_fresh("append");

    chat.put(5, "The last row grows");
    assert_eq!(chat.sync(), cost(1, [5]), "a delta into the last row");
    chat.assert_fresh("change");

    let kept = chat.replies.rows[&id(3)].clone();
    chat.remove(&id(1));
    chat.remove(&id(2));
    assert_eq!(chat.sync(), cost(0, []), "trimmed in front");
    assert!(chat.replies.rows[&id(3)] == kept);
    assert_eq!(chat.replies.held_back(), Vec::<String>::new());

    chat.put(5, "The last row grows on");
    assert_eq!(chat.sync(), cost(1, [5]), "a delta after the trim");
}

#[test]
fn a_row_that_changes_what_it_hands_on_reaches_the_next_ones() {
    let doc = reply(6);
    let texts = split(&doc);
    let mut chat = chat_of(&texts, 1..=6);
    let opens_code = format!("\n```\n{}", &texts[1][5..]);
    chat.put(2, &opens_code);
    let changed = chat.sync();
    assert_eq!(changed, cost(5, 2..=6), "the code goes on to the end");
    chat.assert_fresh("code opens");
    chat.put(2, texts[1]);
    assert_eq!(chat.sync(), cost(5, 2..=6));
    chat.assert_fresh("code is gone");
}

#[test]
fn a_removed_row_and_a_reset_equal_a_fresh_computation() {
    let doc = reply(6);
    let texts = split(&doc);
    let mut chat = chat_of(&texts, 1..=6);
    chat.remove(&id(4));
    let removed = chat.sync();
    assert!(removed.measured.contains(&id(3)) && removed.measured.contains(&id(5)));
    chat.assert_fresh("removed");
    assert!(chat.is_known(3) && !chat.is_known(5));
    assert_eq!(chat.replies.held_back(), ids([5, 6]));

    // The first loaded row keeps what it received when the window is rebuilt.
    let mut chat = chat_of(&texts, 1..=6);
    chat.remove(&id(1));
    chat.sync();
    let kept = chat.replies.rows[&id(2)].clone();
    chat.remove(&id(4));
    chat.put(4, texts[3]);
    chat.remove(&id(6));
    chat.sync();
    assert!(chat.is_known(5));
    assert!(chat.replies.rows[&id(2)] == kept);
}

#[test]
fn random_replies_streamed_loaded_and_trimmed_stay_fresh() {
    for seed in 0..12 {
        let mut generator = Generator::new(seed, seed % 3 == 2);
        let reply = generator.reply(8);
        let doc = generator.with_line_ends(&reply);
        let texts = split(&doc);
        let mut chat = Chat::default();
        for (ix, text) in texts.iter().enumerate() {
            let mut at = 0;
            while at < text.len() {
                at = text.ceil_char_boundary(at + 1 + ROW / 4 + generator.below(ROW));
                chat.put(ix + 1, &text[..at]);
                let cost = chat.sync();
                assert!(cost.computed <= 2, "seed {seed}: {cost:?}");
                chat.assert_fresh(&format!("seed {seed}, row {ix}"));
            }
        }
        let whole = chat.replies;
        let mut chat = Chat::default();
        let mut first = texts.len() + 1;
        while first > 1 {
            let page = 1 + generator.below(3);
            let from = first.saturating_sub(page).max(1);
            (from..first).for_each(|n| chat.put(n, texts[n - 1]));
            first = from;
            let cost = chat.sync();
            let expected = if first == 1 { texts.len() } else { 0 };
            assert_eq!(cost.computed, expected, "seed {seed}");
            chat.assert_fresh(&format!("seed {seed}, loaded from {first}"));
        }
        assert!(chat.replies.rows == whole.rows, "seed {seed}");
        let last = texts.len();
        for n in 1..last {
            let kept = chat.replies.rows[&id(n + 1)].clone();
            chat.remove(&id(n));
            assert_eq!(chat.sync().computed, 0);
            assert!(chat.replies.rows[&id(n + 1)] == kept, "seed {seed}");
        }
    }
}

#[test]
fn a_missing_start_is_known_only_once_it_comes() {
    let line = "a line of code\n";
    let code = line.repeat(150 * ROW / line.len());
    let doc = format!("```rust\n{code}\n```\n\nAfter");
    let texts = split(&doc);
    let last = texts.len();
    let mut chat = chat_of(&texts, 101..=last);
    let mut from_source = chat_of(&texts, 101..=last);
    assert_eq!(chat.replies.held_back().len(), last - 100);
    assert_eq!(from_source.replies.show_source().len(), last - 100);
    assert!(from_source.replies.has_source());
    assert!(from_source.replies.held_back().is_empty());

    // New text of a reply shown as source is shown the same way.
    from_source.put(last + 1, "more");
    from_source.sync();
    assert_eq!(from_source.replies.part(&id(last + 1)), Some(&Part::Source));
    from_source.remove(&id(last + 1));
    from_source.sync();
    from_source.replies.show_source();

    for chat in [&mut chat, &mut from_source] {
        (51..=100).for_each(|n| chat.put(n, texts[n - 1]));
        assert_eq!(chat.sync().computed, 0);
        assert!((51..=last).all(|n| !chat.is_known(n)));
        (1..=50).for_each(|n| chat.put(n, texts[n - 1]));
        assert_eq!(chat.sync(), cost(last, 1..=last));
        assert!((1..=last).all(|n| chat.is_known(n)));
        chat.assert_fresh("the start came");
    }
}

#[test]
fn a_tool_call_ends_a_reply_and_an_owner_message_does_not() {
    let mut chat = Chat::default();
    chat.put(1, "```\nfirst");
    chat.put_item(2, id(2), tool());
    chat.put(3, "second");
    chat.put_item(4, "owner-1".to_owned(), text("```\nowner"));
    chat.put_item(5, id(4), text("\nthird"));
    chat.sync();
    let before = |id: &str| chat.replies.before(id);
    assert_eq!(before(&id(1)), None);
    assert_eq!(before(&id(3)), None, "a tool call stands between");
    assert_eq!(before(&id(4)), Some(id(3)), "the text goes on");
    assert_eq!(before("owner-1"), None);
    assert_eq!(chat.replies.part("owner-1"), None);
    assert_eq!(known(&chat.replies.rows[&id(3)]).0, &Carry::default());
    let source = chat.replies.reply_source(&chat.window, &id(4));
    let source = source.expect("a reply");
    assert_eq!((&*source.text, source.is_whole), ("second\nthird", true));

    let mut late = Chat::default();
    late.put(3, "second");
    late.sync();
    assert_eq!(late.replies.held_back(), ids([3]));
    late.put_item(2, id(2), tool());
    assert_eq!(late.sync(), cost(1, [3]), "the tool call shows the start");
    assert!(late.is_known(3));
}

#[test]
fn imported_rows_are_not_joined() {
    let mut chat = Chat::default();
    for n in 1..=3 {
        let mut item = text("```\ncode");
        item.turn_id = "one-turn".to_owned();
        chat.put_item(n, format!("import-{n}"), item);
    }
    assert_eq!(chat.sync(), cost(0, []));
    assert!(chat.replies.rows.is_empty());
    let body = chat.replies.body("import-2", "```\ncode");
    assert!(body.is_some_and(|body| body.moved.is_empty() && !body.goes_on));
}
