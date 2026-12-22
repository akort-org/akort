use super::savepoints::{agent, savepoint_outcome, savepoint_store, transcript_with_attachments};
use super::*;

#[tokio::test]
async fn emitted_transcript_items_over_the_attachment_caps_never_commit_or_stream() {
    let (dir, store) = savepoint_store("emit-attachment-caps");
    let mut live = store.events.subscribe();
    let within = store
        .run(|w| {
            w.internal(|tx| {
                tx.emit(Change::TranscriptItem(transcript_with_attachments(
                    "ok",
                    akort_proto::MAX_ATTACHMENTS_PER_ITEM,
                )));
                Ok(())
            })
        })
        .await
        .expect("run");
    assert!(within.is_ok(), "{within:?}");
    assert!(live.try_recv().is_ok(), "an admitted emit streams");
    let head_after_ok = store.head();
    let events_after_ok = savepoint_outcome(&store).await.1;

    let mut oversized = transcript_with_attachments("big", 1);
    oversized.attachments[0].name = "n".repeat(akort_proto::MAX_ATTACHMENT_METADATA_BYTES);
    for item in [
        transcript_with_attachments("many", akort_proto::MAX_ATTACHMENTS_PER_ITEM + 1),
        oversized,
    ] {
        let id = crate::state::ref_id(&item.r#ref);
        let refused = store
            .run(move |w| {
                w.internal(move |tx| {
                    tx.put(agent("alongside"));
                    tx.emit(Change::TranscriptItem(item));
                    tx.put(agent("after"));
                    Ok(())
                })
            })
            .await
            .expect("run");
        assert!(refused.is_err(), "{id} must abort the tx");
        assert_eq!(store.head(), head_after_ok, "{id} commits nothing");
        assert!(live.try_recv().is_err(), "{id} never reaches SyncEvents");
        let (ids, events, _) = savepoint_outcome(&store).await;
        assert!(
            ids.is_empty(),
            "{id} rolls back its sibling writes: {ids:?}"
        );
        assert_eq!(events, events_after_ok, "{id} adds nothing to event_log");
        let state = store.state.read();
        assert!(!state.tables.agents.contains_key("alongside"));
        assert!(!state.tables.agents.contains_key("after"));
    }
    store.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
