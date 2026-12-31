//! The designs that the open thread links, quotes or carries, read one transcript chunk at a time.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use akort_client::TranscriptChunk;
use gpui::Context;

use super::akdesign::AkDesignSource;
use super::design_files::{attached_design, attachment_design_kind, infer_inline_design_title};
use super::state::DesignInspectorUiState;
use crate::v1;
use akort_ui_session::session::DesktopSession;
use akort_ui_session::workspace_links::{
    extract_design_file_tokens_for_root, normalize_design_rel_path_for_root,
    workspace_root_for_session,
};

#[cfg(test)]
mod tests;

const MAX_LISTED: usize = 32;

/// What was found in each chunk; a changed chunk is another allocation.
#[derive(Default)]
pub struct ThreadDesigns {
    root: Option<PathBuf>,
    /// By address, which the weak pointer keeps from being used again.
    chunks: HashMap<usize, Scanned>,
    /// The addresses of the chunks behind `listed`, in thread order.
    order: Vec<usize>,
    listed: Arc<Listed>,
}

struct Scanned {
    _chunk: Weak<TranscriptChunk>,
    found: Vec<Arc<AkDesignSource>>,
}

/// The newest designs of a thread first, each once.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Listed {
    pub designs: Vec<Arc<AkDesignSource>>,
    /// Older ones that are not listed.
    pub left_out: usize,
}

impl ThreadDesigns {
    /// Reads only the chunks that it has not seen, and forgets those that are gone.
    fn list(
        &mut self,
        chunks: &[Arc<TranscriptChunk>],
        root: Option<PathBuf>,
        mut scan: impl FnMut(&TranscriptChunk, Option<&Path>) -> Vec<AkDesignSource>,
    ) -> Arc<Listed> {
        let order: Vec<usize> = chunks
            .iter()
            .map(|chunk| Arc::as_ptr(chunk) as usize)
            .collect();
        if self.root == root && self.order == order {
            return Arc::clone(&self.listed);
        }
        if self.root != root {
            self.chunks.clear();
            self.root = root;
        }
        let mut before = std::mem::take(&mut self.chunks);
        for (key, chunk) in order.iter().zip(chunks) {
            let scanned = before.remove(key).unwrap_or_else(|| {
                let found = scan(chunk, self.root.as_deref());
                Scanned {
                    _chunk: Arc::downgrade(chunk),
                    found: found.into_iter().map(Arc::new).collect(),
                }
            });
            self.chunks.insert(*key, scanned);
        }
        let mut seen = HashSet::new();
        let mut listed = Listed::default();
        let newest_first = order.iter().rev().filter_map(|key| self.chunks.get(key));
        for design in newest_first.flat_map(|scanned| scanned.found.iter().rev()) {
            if !seen.insert(&**design) {
                continue;
            }
            if listed.designs.len() < MAX_LISTED {
                listed.designs.push(Arc::clone(design));
            } else {
                listed.left_out += 1;
            }
        }
        self.listed = Arc::new(listed);
        self.order = order;
        Arc::clone(&self.listed)
    }
}

/// The chat beside the inspector: an agent's while one is open, else the mission's own.
fn open_thread_id(session: &DesktopSession) -> Option<String> {
    let inline = session.inline_agent.as_ref();
    inline
        .filter(|target| target.mission_id == session.active_mission_id)
        .map(|target| target.thread_id.clone())
        .or_else(|| session.coordinator_thread_id())
        .filter(|id| !id.is_empty())
}

/// Call only while the inspector is on screen.
pub(super) fn of_open_thread(
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> Arc<Listed> {
    let root = workspace_root_for_session(session, cx);
    let window = open_thread_id(session)
        .and_then(|thread_id| session.snapshot.transcript.thread(&thread_id));
    let chunks = window.map_or(&[][..], |window| window.chunks());
    let ui = cx.default_global::<DesignInspectorUiState>();
    ui.thread_designs.list(chunks, root, designs_in_chunk)
}

fn designs_in_chunk(chunk: &TranscriptChunk, root: Option<&Path>) -> Vec<AkDesignSource> {
    let mut found = Vec::new();
    for item in chunk.rows() {
        if let Some(v1::transcript_item::Body::Text(text)) = &item.body {
            designs_in_text(&text.text, root, &mut found);
        }
        for attachment in &item.attachments {
            found.extend(listed_attachment(item, attachment));
        }
    }
    found
}

fn listed_attachment(
    item: &v1::TranscriptItem,
    attachment: &v1::Attachment,
) -> Option<AkDesignSource> {
    let kind = attachment_design_kind(attachment)?;
    attached_design(item, attachment, kind)
        .inspect_err(|reason| {
            tracing::warn!(
                code = "design_attachment_incomplete",
                name = attachment.name,
                reason,
                "an attached design is not listed"
            );
        })
        .ok()
}

fn fence_pill(info: &str) -> Option<&'static str> {
    let language = info.split_whitespace().next()?;
    [("akd", ".akd"), ("akdesign", ".akdesign")]
        .into_iter()
        .find_map(|(name, pill)| language.eq_ignore_ascii_case(name).then_some(pill))
}

/// Links in running text and closed design fences; other code is left alone, as the chat does.
fn designs_in_text(text: &str, root: Option<&Path>, found: &mut Vec<AkDesignSource>) {
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        if let Some(rest) = line.trim().strip_prefix("```") {
            let pill = fence_pill(rest.trim_start_matches('`'));
            let mut code = Vec::new();
            let mut is_closed = false;
            for line in lines.by_ref() {
                if line.trim().starts_with("```") {
                    is_closed = true;
                    break;
                }
                code.push(line);
            }
            if let (Some(pill), true) = (pill, is_closed) {
                let source = code.join("\n");
                found.push(AkDesignSource::Inline {
                    title: infer_inline_design_title(&source),
                    source,
                    pill,
                });
            }
            continue;
        }
        for (_, token) in extract_design_file_tokens_for_root(line, root) {
            // `[Home](ui/home.akd)` arrives as one token.
            let path = token.rsplit_once("](").map_or(&*token, |(_, path)| path);
            if let Some(rel_path) = normalize_design_rel_path_for_root(root, path) {
                found.push(AkDesignSource::WorkspaceFile {
                    project_id: String::new(),
                    rel_path,
                });
            }
        }
    }
}
