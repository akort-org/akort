//! Which imported transcript events a subscriber may see.

use std::collections::HashSet;

use akort_daemon_authz::authz::{Viewer, imported_transcript_item_visible_to};
use akort_proto::v1;
use akort_proto::v1::event::Change;

use crate::daemon::{Actor, AkortDaemon};
use crate::transcript::is_imported_thread;

fn imported_transcript_item(event: &v1::Event) -> Option<&v1::TranscriptItem> {
    match event.change.as_ref() {
        Some(Change::TranscriptItem(item)) if is_imported_thread(&item.thread_id) => Some(item),
        _ => None,
    }
}

/// Cursors of the imported transcript events `subscriber` may not see, all decided on one snapshot; a failure hides every one.
pub(super) async fn hidden_imports(
    daemon: &AkortDaemon,
    subscriber: &Actor,
    events: impl Iterator<Item = (u64, &v1::Event)>,
) -> HashSet<u64> {
    let imported: Vec<(u64, v1::TranscriptItem)> = events
        .filter_map(|(cursor, event)| Some((cursor, imported_transcript_item(event)?.clone())))
        .collect();
    if imported.is_empty() {
        return HashSet::new();
    }
    let every: HashSet<u64> = imported.iter().map(|(cursor, _)| *cursor).collect();
    let subscriber = subscriber.clone();
    let hidden = daemon
        .read_snapshot(
            move |_, sql| {
                let viewer = Viewer::resolve(sql, &subscriber);
                imported
                    .iter()
                    .filter(|(_, item)| !imported_transcript_item_visible_to(&viewer, item))
                    .map(|(cursor, _)| *cursor)
                    .collect()
            },
            |hidden, _| Ok(hidden),
        )
        .await;
    hidden.unwrap_or_else(|error| {
        tracing::warn!(%error, events = every.len(), "import visibility unreadable; hiding imported events");
        every
    })
}

#[cfg(test)]
mod tests {
    use akort_daemon_import::import::{ImportedThreadScope, encode_imported_author};

    use super::*;
    use crate::DaemonConfig;

    fn event(thread_id: &str) -> v1::Event {
        let author_id = encode_imported_author(&ImportedThreadScope {
            import_id: "i".into(),
            creator: "a".into(),
            mission_id: None,
            scrubbed: true,
        });
        let item = v1::TranscriptItem {
            thread_id: thread_id.into(),
            body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                author_id,
                ..Default::default()
            })),
            ..Default::default()
        };
        v1::Event {
            change: Some(Change::TranscriptItem(item)),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn an_unreadable_snapshot_hides_only_the_imported_events() {
        let dir = std::env::temp_dir().join(format!("akort-imports-{}", uuid::Uuid::now_v7()));
        let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).expect("open daemon");
        let events = [event("import-i"), event("thread-1"), event("import-other")];
        let hidden = async || {
            let events = events.iter().enumerate().map(|(n, e)| (n as u64, e));
            hidden_imports(&daemon, &Actor::owner(), events).await
        };
        assert_eq!(
            hidden().await,
            HashSet::from([2]),
            "a scope naming another thread"
        );

        daemon
            .host(|tx| {
                tx.sql
                    .execute_batch("ALTER TABLE environment RENAME TO gone")
                    .expect("break the pin");
                Ok(())
            })
            .await
            .expect("host")
            .expect("accepted");
        assert_eq!(hidden().await, HashSet::from([0, 2]));
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
