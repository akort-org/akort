//! How a new thread starts, as the New Thread form and the Home composer offer it.

use gpui::{ClickEvent, Context, InteractiveElement, IntoElement, StatefulInteractiveElement};

use super::chip_button;
use crate::v1::InteractionMode;
use crate::views::overlays::OverlayUiStore;
use akort_ui_kit::components;
use akort_ui_session::session::{DIRECT_LABEL, DesktopSession, WORKFLOW_FIRST_LABEL};

/// `InteractionMode` defaults to Direct, so forms hold this one instead.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ThreadMode {
    #[default]
    WorkflowFirst,
    Direct,
}

impl From<InteractionMode> for ThreadMode {
    fn from(mode: InteractionMode) -> Self {
        match mode {
            InteractionMode::Plan => Self::WorkflowFirst,
            InteractionMode::Default => Self::Direct,
        }
    }
}

impl From<ThreadMode> for InteractionMode {
    fn from(mode: ThreadMode) -> Self {
        match mode {
            ThreadMode::WorkflowFirst => Self::Plan,
            ThreadMode::Direct => Self::Default,
        }
    }
}

impl ThreadMode {
    pub(crate) fn toggled(self) -> Self {
        match self {
            Self::WorkflowFirst => Self::Direct,
            Self::Direct => Self::WorkflowFirst,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::WorkflowFirst => WORKFLOW_FIRST_LABEL,
            Self::Direct => DIRECT_LABEL,
        }
    }

    pub(crate) fn icon(self) -> &'static str {
        match self {
            Self::WorkflowFirst => "workflow",
            Self::Direct => "zap",
        }
    }

    pub(crate) fn tooltip(self) -> &'static str {
        match self {
            Self::WorkflowFirst => {
                "Plans the work and runs it through your workflow stages. Click to start Direct."
            }
            Self::Direct => {
                "One agent works on it straight away, without stages. Click to switch to Workflow-first."
            }
        }
    }

    /// The debug selector of a control showing this mode, such as `new-thread-mode:direct`.
    pub(crate) fn selector(self, control: &str) -> String {
        let state = match self {
            Self::WorkflowFirst => "workflow-first",
            Self::Direct => "direct",
        };
        format!("{control}:{state}")
    }
}

pub(super) fn render_mode_chip(
    mode: ThreadMode,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> impl IntoElement + use<> {
    let session_id = cx.entity_id();
    chip_button("new-thread-mode-chip", mode.icon(), mode.label(), bump)
        .debug_selector(move || mode.selector("new-thread-mode"))
        .tooltip(components::text_tooltip(mode.tooltip()))
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            cx.stop_propagation();
            let store = cx.default_global::<OverlayUiStore>();
            let st = &mut store.sessions.entry(session_id).or_default().new_thread;
            st.mode = st.mode.toggled();
            cx.notify();
        }))
}
