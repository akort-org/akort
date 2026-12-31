use super::output::{MAX_CACHED_BYTES, MAX_OUTPUTS, MAX_SHOWN_BYTES, MAX_SHOWN_LINES, OutputCache};
use super::*;
use crate::v1::transcript_item::Body;
use akort_client::ClientError;

const ID: &str = "tool-output-0123456789abcdef";

fn attachment(name: &str, artifact_id: &str) -> v1::Attachment {
    v1::Attachment {
        id: artifact_id.to_owned(),
        name: name.to_owned(),
        media_type: "text/plain".to_owned(),
        artifact: Some(v1::Ref {
            kind: "artifact".to_owned(),
            id: artifact_id.to_owned(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// A call as the daemon writes it, with the internal reference that looks like an artifact.
fn call(attachments: Vec<v1::Attachment>) -> v1::TranscriptItem {
    v1::TranscriptItem {
        body: Some(Body::Tool(v1::ToolSummary {
            detail_ref: Some(v1::Ref {
                kind: "tool_call".to_owned(),
                id: ID.to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        })),
        attachments,
        ..Default::default()
    }
}

fn names(item: &v1::TranscriptItem) -> Vec<String> {
    let item = without_output(item);
    let names = item.attachments.iter().map(|file| file.name.clone());
    names.collect()
}

#[test]
fn only_the_attachment_tells_that_there_is_output() {
    assert!(stored_output(&call(Vec::new())).is_none());
    let output = call(vec![attachment("output.txt", ID)]);
    assert_eq!(stored_output(&output).map(|(_, id)| id), Some(ID));
    for other in [
        attachment("output.txt", "artifact-7"),
        attachment("notes.txt", ID),
    ] {
        assert!(stored_output(&call(vec![other])).is_none());
    }
    let message = v1::TranscriptItem {
        body: Some(Body::Text(v1::TextSegment::default())),
        ..output
    };
    assert!(stored_output(&message).is_none());
    assert_eq!(names(&message), ["output.txt"], "a message keeps its file");
}

#[test]
fn other_files_of_a_call_stay_files() {
    let item = call(vec![
        attachment("shot.png", "artifact-1"),
        attachment("output.txt", ID),
        attachment("output.txt", "artifact-2"),
    ]);
    assert_eq!(names(&item), ["shot.png", "output.txt"]);
    assert!(names(&call(vec![attachment("output.txt", ID)])).is_empty());
}

#[test]
fn a_call_without_output_says_why() {
    let note = |outcome: v1::ToolOutcome| note_without_output(Some(outcome as i32));
    assert_eq!(note(v1::ToolOutcome::Pending), "Running");
    assert_eq!(note(v1::ToolOutcome::Ambiguous), "No result");
    assert_eq!(note(v1::ToolOutcome::Succeeded), "No output available");
    assert_eq!(note(v1::ToolOutcome::Failed), "No output available");
    assert_eq!(note_without_output(None), "Running");
}

#[test]
fn a_long_output_shows_two_hundred_lines_and_copies_all() {
    let lines = |count: usize| {
        (0..count)
            .map(|n| format!("line {n}\n"))
            .collect::<String>()
    };
    let long = ToolOutput::new(lines(320));
    assert_eq!(long.shown().lines().count(), MAX_SHOWN_LINES);
    assert!(long.shown().ends_with("line 199"));
    let more = long.more();
    assert_eq!(
        more.as_deref(),
        Some("120 more lines. Copy takes all of them.")
    );
    assert_eq!(*long.text(), lines(320));

    let whole = ToolOutput::new(lines(MAX_SHOWN_LINES));
    assert_eq!(whole.more(), None);
    let one_more = ToolOutput::new(lines(MAX_SHOWN_LINES + 1)).more();
    assert_eq!(
        one_more.as_deref(),
        Some("1 more line. Copy takes all of it.")
    );
}

#[test]
fn wide_lines_stop_at_the_bytes_a_row_may_lay_out() {
    let wide = format!("{}\n", "x".repeat(999)).repeat(16);
    let output = ToolOutput::new(wide);
    assert_eq!(output.shown().len(), 8_999);
    let more = output.more();
    assert_eq!(
        more.as_deref(),
        Some("7 more lines. Copy takes all of them.")
    );
    // Three bytes each, so the limit falls inside or between characters.
    let single = ToolOutput::new("…".repeat(5_000));
    let shown = single.shown();
    assert!(shown.len() <= MAX_SHOWN_BYTES && shown.len() > MAX_SHOWN_BYTES - 3);
    assert!(single.more().is_some());
}

#[test]
fn the_cache_keeps_the_outputs_shown_last_within_both_limits() {
    let ready = |bytes: usize| OutputState::Ready(ToolOutput::new("x".repeat(bytes)));
    let mut cache = OutputCache::default();
    cache.begin("k-0");
    assert_eq!(cache.get("k-0"), Some(OutputState::Loading));
    for n in 0..MAX_OUTPUTS {
        cache.finish(format!("k-{n}"), ready(1));
    }
    assert!(matches!(cache.get("k-0"), Some(OutputState::Ready(_))));
    cache.finish("new".to_owned(), ready(1));
    assert!(cache.get("k-0").is_some(), "it was shown last");
    assert_eq!(cache.get("k-1"), None);
    assert_eq!(cache.bytes(), MAX_OUTPUTS);

    let mut cache = OutputCache::default();
    let size = 100 * 1024;
    for n in 0..6 {
        cache.finish(format!("k-{n}"), ready(size));
        assert!(cache.bytes() <= MAX_CACHED_BYTES);
    }
    assert_eq!(cache.get("k-0"), None);
    assert_eq!(cache.bytes(), 5 * size);
}

#[test]
fn only_a_missing_output_keeps_the_words_of_the_host() {
    let removed = "this tool output was removed to save space";
    assert_eq!(
        OutputState::from(ClientError::NotFound(removed.to_owned())),
        OutputState::Removed(removed.into())
    );
    assert_eq!(
        OutputState::from(ClientError::Transport("link down".to_owned())),
        OutputState::Failed("transport: link down".into())
    );
}
