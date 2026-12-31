use super::*;

const THREAD: &str = "thread-1";
const MARKER: &str = "[quote src/tx.rs:84-112 @ deadbeef]";

fn text(text: &str) -> ComposerContent {
    ComposerContent {
        text: text.to_owned(),
        ..Default::default()
    }
}

fn quote(id: &str) -> v1::MessageCitation {
    v1::MessageCitation {
        id: id.to_owned(),
        ..Default::default()
    }
}

fn file(upload: FileUpload) -> DraftFile {
    DraftFile {
        id: "file-1".to_owned(),
        name: "trace.log".to_owned(),
        upload,
    }
}

fn uploaded() -> FileUpload {
    FileUpload::Done(Box::new(v1::Attachment {
        id: "artifact-1".to_owned(),
        ..Default::default()
    }))
}

/// Sends `sent`, makes `changes` while it is saved, and returns what stays.
fn rest_after(sent: &str, changes: &[&str]) -> SentRest {
    let mut book = DraftBook::default();
    book.note(THREAD, text(sent));
    book.begin_send(THREAD, sent);
    for change in changes {
        book.note(THREAD, text(change));
    }
    book.take_sent(THREAD)
}

fn stays(text: &str, is_text_left: bool) -> SentRest {
    SentRest {
        text: text.to_owned(),
        is_text_left,
    }
}

#[test]
fn every_kind_of_change_raises_the_generation_and_a_repeat_does_not() {
    let mut book = DraftBook::default();
    let with_quote = ComposerContent {
        quotes: vec![quote("assistant-quote-1")],
        ..text("Look")
    };
    let with_file = |upload| ComposerContent {
        files: vec![file(upload)],
        ..with_quote.clone()
    };
    let mut last = book.generation(THREAD);
    assert!(!book.note(THREAD, ComposerContent::default()));
    for content in [
        text("Look"),
        with_quote.clone(),
        with_file(FileUpload::Open),
        with_file(FileUpload::Failed),
        with_file(uploaded()),
        with_quote.clone(),
        ComposerContent::default(),
    ] {
        assert!(book.note(THREAD, content.clone()), "{content:?}");
        let now = book.generation(THREAD);
        assert!(now > last, "{content:?}");
        assert!(!book.note(THREAD, content));
        assert_eq!(book.generation(THREAD), now);
        last = now;
    }
}

#[test]
fn a_second_book_of_the_process_numbers_its_changes_above_the_first() {
    let (mut first, mut second) = (DraftBook::default(), DraftBook::default());
    first.note(THREAD, text("one"));
    second.note(THREAD, text("two"));
    assert!(second.generation(THREAD) > first.generation(THREAD));
}

#[test]
fn an_unchanged_draft_leaves_whole() {
    assert_eq!(rest_after("  Look  ", &[]), stays("", false));
    let quoted = format!("Look {MARKER}");
    assert_eq!(rest_after(&quoted, &[]), stays("", false));
}

#[test]
fn text_typed_after_the_sent_one_stays() {
    assert_eq!(
        rest_after("Look", &["Look a", "Look at"]),
        stays(" at", false)
    );
    let (sent, typed) = (format!("Look {MARKER}"), format!("Look here {MARKER}"));
    assert_eq!(rest_after(&sent, &[&typed]), stays(" here", false));
    assert_eq!(rest_after("", &["New"]), stays("New", false));
}

#[test]
fn the_same_words_typed_again_are_not_the_sent_ones() {
    let retyped = ["", "L", "Lo", "Loo", "Look"];
    assert_eq!(rest_after("Look", &retyped), stays("Look", true));
    assert_eq!(rest_after("Look", &["Lo", "Look"]), stays("Look", true));
    assert_eq!(rest_after("Look", &["Look", ""]), stays("", false));
}

#[test]
fn a_quote_added_again_is_not_the_sent_one() {
    let sent = format!("Look {MARKER}");
    assert_eq!(rest_after(&sent, &["Look", &sent]), stays(MARKER, false));
    let twice = format!("{sent} {MARKER}");
    assert_eq!(rest_after(&sent, &[&twice]), stays(MARKER, false));
}

#[test]
fn nothing_is_saved_while_a_message_moves_and_the_rest_is_saved_after() {
    let mut book = DraftBook::default();
    book.note(THREAD, text("Look"));
    let (first, _) = book.take_unsaved(THREAD, 1).expect("a change");
    assert_eq!(book.take_unsaved(THREAD, 1), None, "once");

    book.begin_send(THREAD, "Look");
    book.note(THREAD, text("Look again"));
    assert_eq!(book.take_unsaved(THREAD, 1), None);
    let rest = book.take_sent(THREAD);
    book.note(THREAD, text(&rest.text));
    book.skip_empty_save(THREAD);
    let (second, content) = book.take_unsaved(THREAD, 2).expect("the rest");
    assert!(second > first);
    assert_eq!((content.text.as_str(), content.edited_at_ms), (" again", 2));
}

#[test]
fn an_emptied_composer_is_not_saved_again() {
    let mut book = DraftBook::default();
    book.note(THREAD, text("Look"));
    book.set_too_long(THREAD, true);
    book.begin_send(THREAD, "Look");
    let rest = book.take_sent(THREAD);
    book.note(THREAD, text(&rest.text));
    book.skip_empty_save(THREAD);
    assert_eq!(book.take_unsaved(THREAD, 1), None);
    assert!(!book.is_too_long(THREAD), "the long draft is gone");
}

#[test]
fn a_cancelled_send_saves_what_was_typed_meanwhile() {
    let mut book = DraftBook::default();
    book.note(THREAD, text("Look"));
    book.take_unsaved(THREAD, 1);
    book.begin_send(THREAD, "Look");
    book.cancel_send(THREAD);
    assert_eq!(book.take_unsaved(THREAD, 1), None, "nothing changed");
    book.begin_send(THREAD, "Look");
    book.note(THREAD, text("Look again"));
    book.cancel_send(THREAD);
    let (_, content) = book.take_unsaved(THREAD, 1).expect("typed meanwhile");
    assert_eq!(content.text, "Look again");
}

#[test]
fn a_return_is_saved_again_only_if_the_composer_differs() {
    let mut book = DraftBook::default();
    let merged = text("Look");
    book.begin_return(THREAD);
    book.note(THREAD, merged.clone());
    book.end_return(THREAD, Some(&merged));
    assert_eq!(book.take_unsaved(THREAD, 1), None);

    book.begin_return(THREAD);
    book.note(THREAD, text("Look, typed"));
    let typed_at = book.generation(THREAD);
    book.end_return(THREAD, Some(&merged));
    let (seq, content) = book.take_unsaved(THREAD, 1).expect("differs");
    assert!(seq > typed_at, "newer than the write it corrects");
    assert_eq!(content.text, "Look, typed");
}

#[test]
fn a_lost_file_is_named_until_it_is_attached_again_or_the_draft_is_gone() {
    let mut book = DraftBook::default();
    let lost = || vec!["trace.log".to_owned()];
    book.adopt(THREAD, text("Look"), lost());
    assert_eq!(book.take_unsaved(THREAD, 1), None, "stored already");
    book.note(THREAD, text("Look here"));
    let (_, content) = book.take_unsaved(THREAD, 1).expect("a change");
    assert_eq!(content.attachments.len(), 1);
    assert_eq!(content.attachments[0].uploaded, None);

    let attached = ComposerContent {
        files: vec![file(FileUpload::Open)],
        ..text("Look here")
    };
    book.note(THREAD, attached);
    assert!(book.lost_files(THREAD).is_empty());

    book.adopt(THREAD, text("Look"), lost());
    book.note(THREAD, ComposerContent::default());
    assert!(book.lost_files(THREAD).is_empty());
}
