use akort_proto::v1;
use akort_proto::v1::transcript_item::Body;

use crate::error::DaemonError;

pub(crate) fn imported_item(
    id: &str,
    thread: &str,
    ordinal: u64,
    author: String,
) -> v1::TranscriptItem {
    v1::TranscriptItem {
        r#ref: Some(v1::Ref {
            kind: "transcript".into(),
            id: id.to_owned(),
            revision: 1,
            environment_id: "env".into(),
        }),
        thread_id: thread.to_owned(),
        turn_id: "turn-import".into(),
        ordinal,
        body: Some(Body::Text(v1::TextSegment {
            author_id: author,
            text: format!("imported row {ordinal}"),
            ..Default::default()
        })),
        ..Default::default()
    }
}

pub(crate) fn import_author(
    import_id: &str,
    creator: &str,
    mission: &str,
    scrubbed: bool,
) -> String {
    crate::import_scope::encode_imported_author(&crate::import_scope::ImportedThreadScope {
        import_id: import_id.into(),
        creator: creator.into(),
        mission_id: Some(mission.into()),
        scrubbed,
    })
}

pub(crate) fn body_text(item: &v1::TranscriptItem) -> &str {
    super::body_text(item)
}

/// One window's redacted texts, and the attempt lookups it took.
pub(crate) fn redacted_window(
    sql: &rusqlite::Connection,
    thread_id: &str,
    bounds: &v1::TranscriptReadBounds,
) -> Result<(Vec<String>, usize), DaemonError> {
    let (window, stats) =
        super::window::select_transcript_window_sql_with_stats(sql, thread_id, bounds)?;
    let texts = super::redact_window_groups(&window.rows, &window.groups);
    Ok((texts, stats.attempt_lookups))
}
