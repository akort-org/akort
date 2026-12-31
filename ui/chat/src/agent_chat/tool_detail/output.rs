//! Loads stored tool outputs and keeps the ones shown last.

use std::collections::{HashSet, VecDeque};

use akort_client::ClientError;
use akort_ui_design::design_inspector::steer::collect_artifact_bytes;
use gpui::{App, Context, Global, SharedString};

use crate::agent_chat::row_height::RowRef;
use crate::v1;
use akort_ui_session::session::DesktopSession;

/// The daemon cuts the middle out of anything longer.
const MAX_OUTPUT_BYTES: usize = 16 * 1024;
pub(super) const MAX_OUTPUTS: usize = 32;
pub(super) const MAX_CACHED_BYTES: usize = 512 * 1024;
pub(super) const MAX_SHOWN_LINES: usize = 200;
/// With the input this stays below the 10 KiB of text that one row may lay out.
pub(super) const MAX_SHOWN_BYTES: usize = 9 * 1024;

/// An output, and how much of it a row shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ToolOutput {
    text: SharedString,
    shown_bytes: usize,
    more_lines: usize,
}

impl ToolOutput {
    pub(super) fn new(text: String) -> Self {
        let mut shown_bytes = 0;
        for line in text.split_inclusive('\n').take(MAX_SHOWN_LINES) {
            if shown_bytes + line.len() > MAX_SHOWN_BYTES {
                break;
            }
            shown_bytes += line.len();
        }
        if shown_bytes == 0 {
            shown_bytes = text.floor_char_boundary(MAX_SHOWN_BYTES);
        }
        let more_lines = text[shown_bytes..].split_inclusive('\n').count();
        Self {
            text: text.into(),
            shown_bytes,
            more_lines,
        }
    }

    pub(super) fn text(&self) -> &SharedString {
        &self.text
    }

    pub(super) fn shown(&self) -> SharedString {
        let shown = &self.text[..self.shown_bytes];
        // A line end at the very end would show as an empty line.
        let shown = shown.strip_suffix('\n').unwrap_or(shown);
        if shown.len() == self.text.len() {
            return self.text.clone();
        }
        SharedString::from(shown.to_owned())
    }

    /// What is said about the lines that are not shown.
    pub(super) fn more(&self) -> Option<String> {
        match self.more_lines {
            0 => None,
            1 => Some("1 more line. Copy takes all of it.".to_owned()),
            lines => Some(format!("{lines} more lines. Copy takes all of them.")),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum OutputState {
    Loading,
    Ready(ToolOutput),
    /// The host no longer has it, in the host's own words.
    Removed(SharedString),
    Failed(SharedString),
}

impl From<ClientError> for OutputState {
    fn from(error: ClientError) -> Self {
        match error {
            ClientError::NotFound(text) => Self::Removed(text.into()),
            error => Self::Failed(error.to_string().into()),
        }
    }
}

#[derive(Default)]
pub(super) struct OutputCache {
    /// Shown last comes last.
    ended: VecDeque<(String, OutputState)>,
    loading: HashSet<String>,
}

impl Global for OutputCache {}

impl OutputCache {
    pub(super) fn get(&mut self, key: &str) -> Option<OutputState> {
        if self.loading.contains(key) {
            return Some(OutputState::Loading);
        }
        let position = self.ended.iter().position(|(held, _)| held == key)?;
        let entry = self.ended.remove(position)?;
        let state = entry.1.clone();
        self.ended.push_back(entry);
        Some(state)
    }

    pub(super) fn begin(&mut self, key: &str) {
        self.loading.insert(key.to_owned());
    }

    pub(super) fn finish(&mut self, key: String, state: OutputState) {
        self.loading.remove(&key);
        self.ended.push_back((key, state));
        while self.ended.len() > MAX_OUTPUTS || self.bytes() > MAX_CACHED_BYTES {
            self.ended.pop_front();
        }
    }

    pub(super) fn bytes(&self) -> usize {
        let sizes = self.ended.iter().map(|(_, state)| match state {
            OutputState::Ready(output) => output.text.len(),
            OutputState::Loading | OutputState::Removed(_) | OutputState::Failed(_) => 0,
        });
        sizes.sum()
    }
}

/// Lets the next draw load the output again.
pub(super) fn forget(key: &str, cx: &mut App) {
    let cache = cx.default_global::<OutputCache>();
    cache.ended.retain(|(held, _)| held != key);
}

pub(super) struct OutputRequest<'a> {
    pub(super) artifact_id: &'a str,
    pub(super) sha256: &'a str,
    /// Measured again when the load ends.
    pub(super) row: RowRef,
}

impl OutputRequest<'_> {
    pub(super) fn cache_key(&self, session: &DesktopSession) -> String {
        let environment = &session.store.scope().environment_id;
        format!("{environment}:{}:{}", self.artifact_id, self.sha256)
    }
}

/// The output, or `Loading` while it is fetched; the first call starts that.
pub(super) fn ensure_loaded(
    session: &DesktopSession,
    request: &OutputRequest<'_>,
    target: impl FnOnce() -> v1::Target,
    cx: &mut Context<DesktopSession>,
) -> OutputState {
    let key = request.cache_key(session);
    let cache = cx.default_global::<OutputCache>();
    if let Some(state) = cache.get(&key) {
        return state;
    }
    cache.begin(&key);
    let rpc = session.fetch_artifact(target(), request.artifact_id, request.sha256);
    let fetch = session
        .rt
        .spawn(async move { collect_artifact_bytes(rpc.await?, MAX_OUTPUT_BYTES).await });
    let (artifact_id, row) = (request.artifact_id.to_owned(), request.row.clone());
    cx.spawn(async move |this, cx| {
        let state = match fetch.await {
            Ok(Ok(bytes)) => match String::from_utf8(bytes) {
                Ok(text) => OutputState::Ready(ToolOutput::new(text)),
                Err(_) => OutputState::Failed("the output is not readable text".into()),
            },
            Ok(Err(error)) => error.into(),
            Err(error) => OutputState::Failed(error.to_string().into()),
        };
        if let OutputState::Removed(reason) | OutputState::Failed(reason) = &state {
            tracing::warn!(code = "tool_output_unavailable", %artifact_id, %reason, "a tool output could not be shown");
        }
        cx.update(|cx| {
            cx.default_global::<OutputCache>().finish(key, state);
            row.height_changed(cx);
        });
        let _ = this.update(cx, |_, cx| cx.notify());
    })
    .detach();
    OutputState::Loading
}
