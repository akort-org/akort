//! A created row stored as a zstd frame decides a removal like its raw twin; a damaged frame refuses it.

use akort_proto::v1::transcript_item::Body;
use prost::Message;
use rusqlite::params;

use super::*;
use crate::storage::codec;

fn large_row(revision: u64) -> v1::TranscriptItem {
    let mut item = row("r-0", "import-i", 1);
    item.r#ref.as_mut().expect("ref").revision = revision;
    item.body = Some(Body::Text(v1::TextSegment {
        text: "words of a long answer ".repeat(200),
        ..Default::default()
    }));
    item
}

fn set_body(tx: &Tx, codec: i64, body: &[u8]) {
    let update = "UPDATE transcript_items SET codec = ?1, body = ?2 WHERE id = 'r-0'";
    let changed = tx.sql.execute(update, params![codec, body]);
    assert_eq!(changed.expect("store"), 1);
}

fn with_tx(check: impl FnOnce(&mut Tx)) {
    let mut state = DaemonState::default();
    run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
        check(tx);
        Ok(())
    })
    .expect("run")
    .expect("accepted");
}

#[test]
fn a_frame_decides_a_removal_like_its_raw_twin() {
    with_tx(|tx| {
        let copy = tx.make_ref(super::super::THREADS, "import-i", 0);
        for revision in [1, 2] {
            let item = large_row(revision);
            tx.put(item.clone());
            let raw = item.encode_to_vec();
            let decided = [(usize::MAX, 0), (codec::MIN_ROW_BYTES, 1)].map(|(min, stored_as)| {
                let encoded = codec::encode(&raw, min).expect("encode");
                assert_eq!(encoded.codec, stored_as);
                set_body(tx, encoded.codec, &encoded.body);
                let mut created = StoredRows::from([("r-0", None)]);
                let extra = extra_transcripts(tx, &["import-i".to_owned()], &mut created);
                assert_eq!(extra.expect("rows"), 0);
                assert_eq!(created["r-0"], Some(revision));
                let decided = verify_removable(tx, &session(&["r-0"]), &copy);
                decided.err().map(Rejection::into_issue)
            });
            assert_eq!(decided[0], decided[1]);
            assert_eq!(decided[1].is_none(), revision == 1, "{decided:?}");
        }
    });
}

#[test]
fn a_damaged_frame_refuses_the_removal() {
    with_tx(|tx| {
        let item = large_row(1);
        tx.put(item.clone());
        let raw = item.encode_to_vec();
        let encoded = codec::encode(&raw, codec::MIN_ROW_BYTES).expect("encode");
        assert_eq!(encoded.codec, 1);
        let copy = tx.make_ref(super::super::THREADS, "import-i", 0);
        set_body(tx, 1, &encoded.body);
        verify_removable(tx, &session(&["r-0"]), &copy).expect("intact");

        let mut frame = encoded.body.into_owned();
        *frame.last_mut().expect("checksum") ^= 1;
        set_body(tx, 1, &frame);
        let refused = verify_removable(tx, &session(&["r-0"]), &copy);
        let code = refused.expect_err("damaged").code();
        assert_eq!(code, Some(IssueCode::Unsupported));
    });
}
