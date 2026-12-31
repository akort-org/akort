use akort_ui_kit::images::decode::SupportedImageFormat;

use super::*;

fn staged(
    name: &str,
    kind: StagedKind,
    upload_state: AttachmentUploadState,
) -> StagedComposerAttachment {
    StagedComposerAttachment {
        id: next_staged_id(),
        name: name.to_owned(),
        kind,
        byte_size: 12,
        bytes: Arc::new(Vec::new()),
        upload_state,
    }
}

fn uploaded() -> AttachmentUploadState {
    AttachmentUploadState::Uploaded {
        artifact_ref: v1::Ref {
            kind: "artifacts".to_owned(),
            id: "artifact-1".to_owned(),
            ..Default::default()
        },
        sha256: "ab".repeat(32),
        size_bytes: 12,
    }
}

fn store(file: &StagedComposerAttachment) -> DraftAttachment {
    let file = file.draft_file();
    DraftAttachment {
        name: file.name,
        uploaded: match file.upload {
            FileUpload::Done(uploaded) => Some(*uploaded),
            FileUpload::Open | FileUpload::Failed => None,
        },
    }
}

#[test]
fn an_uploaded_file_comes_back_as_the_same_chip() {
    let kinds = [
        (
            "shot.png",
            StagedKind::Image {
                format: SupportedImageFormat::Png,
                width: 4,
                height: 3,
            },
        ),
        (
            "report",
            StagedKind::File {
                media_type: "application/pdf".to_owned(),
                label: "PDF".to_owned(),
            },
        ),
        (
            "main.rs",
            StagedKind::File {
                media_type: "text/plain".to_owned(),
                label: "RS".to_owned(),
            },
        ),
        (
            "Makefile",
            StagedKind::File {
                media_type: "text/plain".to_owned(),
                label: "Text".to_owned(),
            },
        ),
    ];
    for (name, kind) in kinds {
        let before = staged(name, kind, uploaded());
        let (chips, lost) = from_stored(&[store(&before)]);
        assert!(lost.is_empty(), "{name}");
        let [after] = chips.as_slice() else {
            panic!("one chip for {name}");
        };
        assert_eq!((&after.name, &after.kind), (&before.name, &before.kind));
        assert_eq!(after.byte_size, before.byte_size);
        assert_eq!(after.upload_state, before.upload_state);
        assert!(after.is_uploaded() && after.id != before.id);
    }
}

#[test]
fn a_file_that_was_not_uploaded_is_only_named() {
    let kind = StagedKind::File {
        media_type: "text/plain".to_owned(),
        label: "LOG".to_owned(),
    };
    let open = [
        AttachmentUploadState::Pending,
        AttachmentUploadState::Uploading,
        AttachmentUploadState::Failed("link down".to_owned()),
    ];
    for state in open {
        let stored = store(&staged("trace.log", kind.clone(), state));
        let (chips, lost) = from_stored(&[stored]);
        assert!(chips.is_empty());
        assert_eq!(lost, ["trace.log"]);
    }
}
