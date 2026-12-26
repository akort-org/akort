//! Editable per-window, per-agent multi-line composer for inline and detached agent chat surfaces.

pub(super) mod staged;
mod view;

pub use akort_ui_session::composer::attachments::{
    IncomingAttachment, MAX_STAGED_ATTACHMENTS, ReadingAttachment, StagedComposerAttachment,
    clear_staged_attachments, reading_attachments, remove_reading_attachment,
    remove_staged_attachment, stage_in_background, stage_pasted_image, staged_attachments,
};
pub use akort_ui_session::composer::inputs::{
    focus_composer_for_thread, is_any_composer_focused, is_any_composer_selecting,
    prune_unmounted_composers,
};
pub(crate) use staged::render_staged_handoff_pill;
pub(super) use view::ROOMY_PANEL_W;
pub(crate) use view::render_composer;

use gpui::{
    AnyElement, ClickEvent, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, WindowId, div, px,
};

use akort_ui_kit::components;
use akort_ui_kit::layout::LayoutRects;
use akort_ui_kit::theme;
use akort_ui_session::composer::attachments::AttachmentUploadState;
use akort_ui_session::composer::inputs::{ComposerMount, composer_draft_key};
use akort_ui_session::session::{
    AgentPresentation, AgentTarget, DesktopSession, HandoffContextMode, HandoffTiming,
    StagedHandoff,
};

use super::{StopButtonSpec, links, stop_spec_for_session};

pub(crate) fn composer_stop_spec(session: &DesktopSession, agent_id: &str) -> StopButtonSpec {
    stop_spec_for_session(session, agent_id)
}
