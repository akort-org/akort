//! State the board learns only from a drawn frame, applied once that frame is done.

use super::*;

/// What the drawn frame showed.
pub(super) struct BoardFrame<'a> {
    pub(super) session: &'a Entity<DesktopSession>,
    pub(super) target: &'a TreeInteractionTarget,
    pub(super) tree_layout: &'a Arc<TreeLayout>,
    pub(super) layout: &'a LayoutRects,
    pub(super) camera: Camera,
    pub(super) selected: Option<&'a str>,
    pub(super) viewport: (f32, f32),
}

/// Commits a finished camera move and starts a pending reveal. A notify sent while drawing is lost, so both wait.
pub(super) fn after_frame(frame: BoardFrame<'_>, window: &mut Window, cx: &mut App) {
    let window_id = window.window_handle().window_id();
    if commit_is_due(window_id, cx) {
        let (session, target, layout) =
            (frame.session.clone(), frame.target.clone(), *frame.layout);
        window.defer(cx, move |_, cx| {
            commit_camera(&session, &target, &layout, window_id, cx);
        });
    }
    if frame.target.is_popout() {
        return;
    }
    let has_pending = {
        let session = frame.session.read(cx);
        session.pending_reveal_agent.is_some() || session.center.pending_agent_jump.is_some()
    };
    if !has_pending {
        return;
    }
    let reveal = Reveal {
        session: frame.session.clone(),
        target: frame.target.clone(),
        tree_layout: Arc::clone(frame.tree_layout),
        layout: *frame.layout,
        camera: frame.camera,
        selected: frame.selected.map(str::to_owned),
        viewport: frame.viewport,
    };
    window.defer(cx, move |window, cx| reveal.run(window, cx));
}

fn commit_is_due(window_id: WindowId, cx: &mut App) -> bool {
    let slot = cx
        .default_global::<hover::TreeWindowRegistry>()
        .slot_mut(window_id);
    slot.camera_tween.is_none() && slot.pending_camera_commit.is_some()
}

fn commit_camera(
    session: &Entity<DesktopSession>,
    target: &TreeInteractionTarget,
    layout: &LayoutRects,
    window_id: WindowId,
    cx: &mut App,
) {
    if !commit_is_due(window_id, cx) {
        return;
    }
    let commit = cx
        .default_global::<hover::TreeWindowRegistry>()
        .slot_mut(window_id)
        .pending_camera_commit
        .take();
    let Some((camera, custom_after)) = commit else {
        return;
    };
    session.update(cx, |session, cx| {
        target.update(session, cx, |view| {
            if custom_after {
                write_camera(view, layout, camera);
            } else {
                view.reset_camera();
            }
        });
    });
}

struct Reveal {
    session: Entity<DesktopSession>,
    target: TreeInteractionTarget,
    tree_layout: Arc<TreeLayout>,
    layout: LayoutRects,
    camera: Camera,
    selected: Option<String>,
    viewport: (f32, f32),
}

impl Reveal {
    fn run(self, window: &mut Window, cx: &mut App) {
        if self
            .session
            .update(cx, |session, cx| session.settle_pending_agent_jump(cx))
        {
            return;
        }
        let pending = self
            .session
            .update(cx, |session, _| session.take_pending_reveal_agent());
        let Some(agent_id) = pending else {
            return;
        };
        match self.tree_layout.card(&agent_id).map(|card| card.rect) {
            Some(card) => self.move_to(card, agent_id, window, cx),
            None => self.unfold(agent_id, cx),
        }
    }

    fn move_to(self, card: Rect, agent_id: String, window: &mut Window, cx: &mut App) {
        let camera = camera_centering_rect(
            card,
            self.camera.zoom.clamp(0.85, ZOOM_MAX),
            self.viewport.0.max(self.layout.panel_body.w).max(1.0),
            self.viewport.1.max(self.layout.panel_body.h).max(1.0),
        );
        let snap = cx.reduce_motion();
        let slot = cx
            .default_global::<hover::TreeWindowRegistry>()
            .slot_mut(window.window_handle().window_id());
        slot.camera_tween = (!snap).then(|| CameraTween::new(self.camera, camera, Instant::now()));
        slot.pending_camera_commit = (!snap).then_some((camera, true));
        self.session.update(cx, |session, cx| {
            self.target.update(session, cx, |view| {
                view.selected_agent_id = Some(agent_id);
                if snap {
                    write_camera(view, &self.layout, camera);
                }
            });
        });
        if !snap {
            repaint::panel(window, cx);
        }
    }

    /// Selecting a folded agent gives it a card in the next frame, which then reveals it.
    fn unfold(self, agent_id: String, cx: &mut App) {
        let known = self
            .session
            .read(cx)
            .snapshot
            .agents
            .contains_key(&agent_id);
        if !known || self.selected.as_ref() == Some(&agent_id) {
            tracing::warn!(agent_id, known, "the tree has no card to reveal");
            return;
        }
        self.session.update(cx, |session, cx| {
            self.target.update(session, cx, |view| {
                view.selected_agent_id = Some(agent_id.clone());
            });
            session.pending_reveal_agent = Some(agent_id);
            cx.notify();
        });
    }
}
