//! Files of a composer as its stored draft names them, and chips rebuilt from such a draft.

use akort_client::DraftAttachment;

use super::*;
use crate::session::{DraftFile, FileUpload};

impl StagedComposerAttachment {
    pub(crate) fn draft_file(&self) -> DraftFile {
        let upload = match &self.upload_state {
            AttachmentUploadState::Pending | AttachmentUploadState::Uploading => FileUpload::Open,
            AttachmentUploadState::Failed(_) => FileUpload::Failed,
            AttachmentUploadState::Uploaded {
                artifact_ref,
                sha256,
                ..
            } => {
                let size = match self.kind {
                    StagedKind::Image { width, height, .. } => Some((width, height)),
                    StagedKind::File { .. } => None,
                };
                FileUpload::Done(Box::new(v1::Attachment {
                    id: artifact_ref.id.clone(),
                    media_type: self.kind.media_type().to_owned(),
                    byte_size: self.byte_size as u64,
                    sha256: sha256.clone(),
                    name: self.name.clone(),
                    width: size.map(|(width, _)| width),
                    height: size.map(|(_, height)| height),
                    artifact: Some(artifact_ref.clone()),
                }))
            }
        };
        DraftFile {
            id: self.id.clone(),
            name: self.name.clone(),
            upload,
        }
    }

    /// A chip that can be sent without another upload; `None` if the host never got the file.
    fn from_stored(stored: &DraftAttachment) -> Option<Self> {
        let uploaded = stored.uploaded.as_ref()?;
        let artifact_ref = uploaded.artifact.clone()?;
        Some(Self {
            id: next_staged_id(),
            name: stored.name.clone(),
            kind: StagedKind::from_stored(&stored.name, uploaded),
            byte_size: usize::try_from(uploaded.byte_size).unwrap_or(usize::MAX),
            bytes: Arc::new(Vec::new()),
            upload_state: AttachmentUploadState::Uploaded {
                artifact_ref,
                sha256: uploaded.sha256.clone(),
                size_bytes: uploaded.byte_size,
            },
        })
    }
}

pub(crate) fn draft_files(thread_id: &str, cx: &App) -> Vec<DraftFile> {
    let state = cx.try_global::<ComposerAttachmentsState>();
    let staged = state.and_then(|state| state.by_thread.get(thread_id));
    staged
        .into_iter()
        .flatten()
        .map(StagedComposerAttachment::draft_file)
        .collect()
}

pub(crate) fn threads_with_files(cx: &App) -> impl Iterator<Item = &String> {
    let state = cx.try_global::<ComposerAttachmentsState>();
    state.into_iter().flat_map(|state| state.by_thread.keys())
}

/// The chips of stored files, and the names of those whose upload had not finished.
pub(crate) fn from_stored(
    stored: &[DraftAttachment],
) -> (Vec<StagedComposerAttachment>, Vec<String>) {
    let (mut chips, mut lost) = (Vec::new(), Vec::new());
    for file in stored {
        match StagedComposerAttachment::from_stored(file) {
            Some(chip) => chips.push(chip),
            None => lost.push(file.name.clone()),
        }
    }
    (chips, lost)
}

/// Takes the files of a message that was saved as sent out of its composer, each as far as its upload has come.
pub(crate) fn take_sent(
    thread_id: &str,
    sent: Vec<StagedComposerAttachment>,
    cx: &mut App,
) -> Vec<StagedComposerAttachment> {
    if sent.is_empty() {
        return sent;
    }
    let ids: Vec<String> = sent.iter().map(|file| file.id.clone()).collect();
    let state = cx.default_global::<ComposerAttachmentsState>();
    let staged = state.by_thread.get(thread_id).cloned().unwrap_or_default();
    for id in &ids {
        remove_staged_attachment(thread_id, id, cx);
    }
    sent.into_iter()
        .map(|file| {
            let now = staged.iter().find(|now| now.id == file.id);
            now.filter(|now| now.is_uploaded()).cloned().unwrap_or(file)
        })
        .collect()
}

#[cfg(test)]
#[path = "stored_tests.rs"]
mod tests;
