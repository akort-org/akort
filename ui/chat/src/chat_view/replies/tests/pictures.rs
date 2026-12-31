//! A diagram or design over several rows is drawn whole by the row that opens it, or shown as code.

use super::chat::{Chat, chat_of, id, ids};
use super::generate::filler;
use super::*;
use crate::agent_chat::rich_text::MAX_PICTURE_BYTES;

fn picture_of<'a>(chat: &'a Chat, texts: &[&'a str], n: usize) -> Option<&'a str> {
    let body = chat.replies.body(&id(n), texts[n - 1])?;
    body.picture.map(|picture| &**picture)
}

#[test]
fn the_opening_row_draws_the_whole_once_it_is_closed() {
    let nodes: String = (0..1_500).map(|n| format!("A{n} --> B{n}\n")).collect();
    let source = format!("graph TD\n{nodes}");
    let doc = format!("Look:\n\n```mermaid\n{source}```\n\nAfter");
    let texts = split(&doc);
    let last = texts.len();
    assert!(last >= 3);
    let mut chat = chat_of(&texts, 1..=last - 1);
    assert!((1..last).all(|n| picture_of(&chat, &texts, n).is_none()));
    assert!((1..last).all(|n| !chat.replies.is_drawn_above(&id(n))));

    chat.put(last, texts[last - 1]);
    let closed = chat.sync();
    assert_eq!(closed.computed, 2);
    assert_eq!(closed.measured, ids(1..=last), "each row looks different");
    assert_eq!(picture_of(&chat, &texts, 1), Some(source.trim_end()));
    assert!((2..last).all(|n| chat.replies.is_drawn_above(&id(n))));
    assert!(
        !chat.replies.is_drawn_above(&id(last)),
        "it shows the text after"
    );
    chat.assert_fresh("closed");
    let shows = chat.replies.row_showing(&chat.window, &id(2), 100);
    assert_eq!(shows, Some(id(1)));

    // Without its opening row it is code again.
    chat.remove(&id(1));
    let trimmed = chat.sync();
    assert_eq!((trimmed.computed, trimmed.measured), (0, ids(2..=last)));
    assert!(!chat.replies.is_drawn_above(&id(2)));
}

#[test]
fn a_picture_that_is_too_large_stays_code() {
    let node = "A --> B\n";
    let source = node.repeat(MAX_PICTURE_BYTES / node.len() + 1);
    let doc = format!("```mermaid\n{source}```\n");
    let texts = split(&doc);
    let chat = chat_of(&texts, 1..=texts.len());
    assert!(chat.replies.pictures.is_empty());
}

#[test]
fn copy_takes_exactly_what_was_written() {
    let code: String = (0..900).map(|n| format!("let é{n} = {n};\r\n")).collect();
    let long = "x".repeat(5_000);
    let doc = format!("{}```rust\r\n{code}{long}\r\n```\r\nAfter", filler(3_000));
    let texts = split(&doc);
    let chat = chat_of(&texts, 1..=texts.len());
    let block = chat.replies.block_source(&chat.window, &id(1));
    assert_eq!(block, Some(format!("{code}{long}")));
    assert_eq!(
        chat.replies.block_source(&chat.window, &id(texts.len())),
        None
    );
    for n in 1..=texts.len() {
        let reply = chat.replies.reply_source(&chat.window, &id(n));
        assert!(reply.is_some_and(|reply| reply.is_whole && reply.text == doc));
    }
}
