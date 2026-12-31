use std::path::Path;

use akort_client::{
    ClientError, DeviceScope, DeviceStorage, DraftOp, LocalBatch, MAX_DRAFT_BYTES, PendingIntent,
};

use super::super::{DEVICE_STORAGE_FILE, FileDeviceStorage};
use super::*;
use crate::handoff::tests::TempDir;

const THREAD: &str = "thread-1";
const REQUEST: &str = "request-1";

fn block_on<F: Future>(future: F) -> F::Output {
    let runtime = tokio::runtime::Builder::new_current_thread().build();
    runtime.unwrap().block_on(future)
}

fn scope() -> DeviceScope {
    DeviceScope {
        environment_id: "env".to_owned(),
        principal_id: "owner".to_owned(),
        device_id: "dev".to_owned(),
    }
}

fn open(dir: &Path) -> FileDeviceStorage {
    FileDeviceStorage::in_state_dir(dir).unwrap()
}

fn reload(dir: &Path) -> LocalState {
    block_on(open(dir).load(scope())).unwrap()
}

fn commit(
    storage: &FileDeviceStorage,
    fill: impl FnOnce(&mut LocalBatch),
) -> Result<(), ClientError> {
    let mut batch = LocalBatch::new(scope());
    fill(&mut batch);
    block_on(storage.commit(batch))
}

fn full_content() -> DraftContent {
    let uploaded = v1::Attachment {
        id: "file-1".to_owned(),
        media_type: "image/png".to_owned(),
        byte_size: u64::MAX,
        sha256: "a".repeat(64),
        name: "shot.png".to_owned(),
        width: Some(640),
        height: None,
        artifact: Some(v1::Ref {
            kind: "artifact".to_owned(),
            id: "art-1".to_owned(),
            revision: 3,
            environment_id: "env".to_owned(),
        }),
    };
    DraftContent {
        text: "line \"one\"\n\tzwei \u{1F680} \u{1}".to_owned(),
        citations: vec![v1::MessageCitation {
            id: "c-1".to_owned(),
            source_item_id: "item-1".to_owned(),
            quoted_text: "quoted\\text".to_owned(),
            comment: "why?".to_owned(),
            start_offset: 4,
            end_offset: 15,
            prefix: "before ".to_owned(),
            suffix: " after".to_owned(),
        }],
        attachments: vec![
            DraftAttachment {
                name: "shot.png".to_owned(),
                uploaded: Some(uploaded),
            },
            DraftAttachment {
                name: "trace.log".to_owned(),
                uploaded: None,
            },
        ],
        edited_at_ms: -5,
    }
}

fn save(seq: u64, content: Option<DraftContent>) -> DraftOp {
    DraftOp::Save {
        thread_id: THREAD.to_owned(),
        seq,
        content,
    }
}

fn message() -> HeldMessage {
    HeldMessage {
        request_id: REQUEST.to_owned(),
        thread_id: THREAD.to_owned(),
        content: full_content(),
    }
}

#[test]
fn a_message_is_in_one_place_after_every_reopen() {
    let dir = TempDir::new("storage-drafts");
    let storage = open(dir.path());
    commit(&storage, |b| {
        b.draft_ops.push(save(1, Some(full_content())))
    })
    .unwrap();
    let state = reload(dir.path());
    assert_eq!(state.drafts[THREAD], full_content());
    assert!(state.sending.is_empty() && state.handed_over.is_empty());

    commit(&storage, |b| {
        b.draft_ops.push(DraftOp::BeginSend {
            seq: 3,
            message: message(),
        });
    })
    .unwrap();
    // Written before the send, but it arrives after it.
    commit(&storage, |b| {
        b.draft_ops.push(save(2, Some(full_content())))
    })
    .unwrap();
    let state = reload(dir.path());
    assert!(state.drafts.is_empty() && state.handed_over.is_empty());
    assert_eq!(state.sending[REQUEST], message());

    commit(&storage, |b| {
        b.put_intents.push(PendingIntent {
            client_request_id: REQUEST.to_owned(),
            method: "send".to_owned(),
            payload: vec![1],
        });
    })
    .unwrap();
    let state = reload(dir.path());
    assert!(state.drafts.is_empty() && state.sending.is_empty());
    assert_eq!(state.handed_over[REQUEST], message());

    commit(&storage, |b| b.remove_intents.push(REQUEST.to_owned())).unwrap();
    assert_eq!(reload(dir.path()).sending[REQUEST], message());

    commit(&storage, |b| {
        b.draft_ops.push(DraftOp::EndSend {
            seq: 4,
            thread_id: THREAD.to_owned(),
            request_id: REQUEST.to_owned(),
            draft: Some(full_content()),
        });
    })
    .unwrap();
    let state = reload(dir.path());
    assert!(state.sending.is_empty());
    assert_eq!(state.drafts[THREAD], full_content());

    commit(&storage, |b| b.draft_ops.push(save(5, None))).unwrap();
    assert_eq!(reload(dir.path()), LocalState::default());
    commit(&storage, |b| {
        b.draft_ops.push(save(4, Some(full_content())))
    })
    .unwrap();
    let state = reload(dir.path());
    assert!(
        state.drafts.is_empty(),
        "the order outlives the empty scope"
    );
}

#[test]
fn a_refused_write_leaves_the_file_and_may_be_repeated() {
    let dir = TempDir::new("storage-drafts-refused");
    let storage = open(dir.path());
    commit(&storage, |b| {
        b.draft_ops.push(save(1, Some(full_content())))
    })
    .unwrap();
    let path = dir.path().join(DEVICE_STORAGE_FILE);
    let before = std::fs::read(&path).unwrap();

    let too_long = DraftContent {
        text: "x".repeat(MAX_DRAFT_BYTES + 1),
        ..Default::default()
    };
    assert!(commit(&storage, |b| b.draft_ops.push(save(2, Some(too_long)))).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), before);

    // A directory in the file's place makes the write itself fail.
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    let begin = || DraftOp::BeginSend {
        seq: 3,
        message: message(),
    };
    assert!(commit(&storage, |b| b.draft_ops.push(begin())).is_err());
    std::fs::remove_dir(&path).unwrap();
    let state = block_on(storage.load(scope())).unwrap();
    assert!(state.sending.is_empty());
    assert_eq!(state.drafts[THREAD], full_content());

    commit(&storage, |b| b.draft_ops.push(begin())).unwrap();
    let state = reload(dir.path());
    assert!(state.drafts.is_empty());
    assert_eq!(state.sending[REQUEST], message());
}

#[test]
fn a_file_of_an_older_build_is_refused_by_name_and_left_as_it_was() {
    let scope_with = |keys: &str| {
        format!(
            "{{\"schema_version\":3,\"scopes\":[{{\"environment_id\":\"env\",\"principal_id\":\"owner\",\"device_id\":\"dev\",\"cursors\":[],\"intents\":[],\"identities\":[]{keys}}}]}}"
        )
    };
    let files = [
        "{\"schema_version\":2,\"scopes\":[]}".to_owned(),
        scope_with(",\"sending\":[],\"handed_over\":[]"),
        scope_with(",\"drafts\":[],\"handed_over\":[]"),
        scope_with(",\"drafts\":[],\"sending\":[]"),
    ];
    for file in files {
        let dir = TempDir::new("storage-drafts-older");
        let path = dir.path().join(DEVICE_STORAGE_FILE);
        std::fs::write(&path, &file).unwrap();
        let storage = open(dir.path());
        let refused = block_on(storage.load(scope())).unwrap_err().to_string();
        assert!(refused.contains(&path.display().to_string()), "{refused}");
        assert!(refused.ends_with(OLDER_BUILD), "{refused}");
        assert!(commit(&storage, |b| b.draft_ops.push(save(1, None))).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), file);
    }
}
