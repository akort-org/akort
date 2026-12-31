//! A quote names the message that holds its first byte, and is found in the row that shows it.

use super::chat::{chat_of, id};
use super::generate::Generator;
use super::*;

#[test]
fn each_shown_byte_leads_to_its_message_and_back() {
    for seed in 0..12 {
        let mut generator = Generator::new(seed, seed % 3 == 2);
        let reply = generator.reply(7);
        let doc = generator.with_line_ends(&reply);
        let texts = split(&doc);
        let chat = chat_of(&texts, 1..=texts.len());
        for (ix, text) in texts.iter().enumerate() {
            let row = id(ix + 1);
            let shown = shown(&chat.replies.rows[&row], text);
            for (position, char) in shown.char_indices().step_by(7) {
                let (item, offset) = chat.replies.place_of(&row, position);
                let held = (1..=texts.len()).find(|n| *id(*n) == *item);
                let held = texts[held.expect("a loaded message") - 1];
                assert!(held[offset..].starts_with(char), "seed {seed}, {row}");
                let found = chat.replies.row_showing(&chat.window, &item, offset);
                assert_eq!(found.as_deref(), Some(&*row), "seed {seed}, {offset}");
            }
        }
    }
}

#[test]
fn a_quote_made_before_its_text_moved_is_found_after() {
    let sentence = "The same sentence twice. ";
    let first = sentence.repeat(ROW / sentence.len() + 1);
    let first = &first[..ROW];
    let mut chat = chat_of(&[first], 1..=1);
    let (item, offset) = chat.replies.place_of(&id(1), ROW - 5);
    assert_eq!((&*item, offset), (&*id(1), ROW - 5));
    chat.put(2, "and more");
    chat.sync();
    let found = chat.replies.row_showing(&chat.window, &item, offset);
    assert_eq!(found, Some(id(2)));
    let kept = chat.replies.row_showing(&chat.window, &item, 0);
    assert_eq!(kept, Some(id(1)));

    // The place survives the trim of the row that holds the bytes.
    let before = chat.replies.place_of(&id(2), 0);
    chat.remove(&id(1));
    chat.sync();
    assert_eq!(chat.replies.place_of(&id(2), 0), before);
    assert_eq!(chat.replies.row_showing(&chat.window, &item, 0), None);
}
