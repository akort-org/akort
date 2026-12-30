//! Which picture the canvas shows, and the request for the next one.

use std::sync::Arc;

use gpui::{
    App, Bounds, Context, Global, Pixels, Point, RenderImage, Task, WeakEntity, Window, WindowId,
};

use akort_design::ir::CapabilityDiagnostic;
use akort_design_host::ArtboardPicture;
use akort_ui_kit::images::decode::{SupportedImageFormat, decode_image_off_thread};
use akort_ui_session::session::DesktopSession;

use super::{
    PictureKey, PictureMap, PictureQueue, StageView, clamp_pan, fitted_zoom, hit_test,
    sharper_step, stepped_zoom,
};
use crate::design_inspector::fetch::Job;
use crate::design_inspector::loader::{DesignLoadError, LoadedDesign, PictureLimits, PictureStep};
use crate::design_inspector::presence::{OpenWindows, PaintedFrame};
use crate::design_inspector::scene::Artboard;
use crate::design_inspector::state::ArtifactCacheKey;

struct Shown {
    design: Arc<LoadedDesign>,
    serial: u64,
    artboard: String,
}

impl Shown {
    fn key(&self, step: PictureStep) -> PictureKey {
        PictureKey {
            design: self.serial,
            artboard: self.artboard.clone(),
            step,
        }
    }

    fn is_for(&self, key: &PictureKey) -> bool {
        self.serial == key.design && self.artboard == key.artboard
    }
}

#[derive(Clone)]
pub(super) struct ShownPicture {
    step: PictureStep,
    pub(super) image: Arc<RenderImage>,
    pub(super) map: PictureMap,
    diagnostics: Arc<[CapabilityDiagnostic]>,
}

type Decoded = (Arc<RenderImage>, PictureMap, Arc<[CapabilityDiagnostic]>);

/// What the one design canvas shows; a zoom of `None` keeps the artboard fitted.
#[derive(Default)]
pub struct PictureCanvasState {
    shown: Option<Shown>,
    serial: u64,
    pub(super) picture: Option<ShownPicture>,
    problem: Option<(PictureStep, DesignLoadError)>,
    refused: Vec<PictureStep>,
    pub(super) queue: PictureQueue,
    /// The picture that still counts when it is done; the engine cannot stop one it has started.
    wanted: Option<PictureKey>,
    drawing: Option<Task<()>>,
    /// The windows that show the inspector, each with what its latest frame had of the design.
    pub(in crate::design_inspector) windows: OpenWindows,
    pub(super) zoom: Option<f64>,
    pub(super) pan: [f64; 2],
    pub(super) stage: Option<Bounds<Pixels>>,
}

impl Global for PictureCanvasState {}

impl PictureCanvasState {
    /// Whether the picture of the current artboard is decoded, which does not say that a window painted it.
    pub fn has_picture(&self) -> bool {
        self.picture.is_some()
    }

    /// Whether the canvas belongs to `design`, not to one that was opened before.
    pub fn is_showing(&self, design: &Arc<LoadedDesign>) -> bool {
        self.shown
            .as_ref()
            .is_some_and(|shown| Arc::ptr_eq(&shown.design, design))
    }

    /// Whether the latest frame of some window shows what is on the canvas now.
    pub fn was_painted(&self) -> bool {
        self.windows.painted().any(|frame| self.is_of_canvas(frame))
    }

    /// Whether the latest frame of `window` shows what is on the canvas now.
    pub fn was_painted_in(&self, window: WindowId) -> bool {
        let frame = self.windows.painted_in(window);
        frame.is_some_and(|frame| self.is_of_canvas(frame))
    }

    fn is_of_canvas(&self, frame: &PaintedFrame) -> bool {
        self.shown.as_ref().is_some_and(|shown| {
            shown.design.sha256() == frame.sha256 && shown.artboard == frame.artboard
        })
    }

    /// What a window shows if it paints the artboard on the canvas.
    pub(super) fn frame_of(&self, review: Option<ArtifactCacheKey>) -> Option<PaintedFrame> {
        let shown = self.shown.as_ref()?;
        Some(PaintedFrame {
            review,
            sha256: shown.design.sha256().to_owned(),
            artboard: shown.artboard.clone(),
        })
    }

    /// Whether the picture on show can take notes.
    pub fn has_origin(&self) -> bool {
        self.picture
            .as_ref()
            .is_some_and(|picture| picture.map.has_origin())
    }

    /// Why the last picture could not be drawn.
    pub fn problem(&self) -> Option<&DesignLoadError> {
        self.problem.as_ref().map(|(_, error)| error)
    }

    /// What the engine could not draw exactly in the picture on show.
    pub fn diagnostics(&self) -> &[CapabilityDiagnostic] {
        self.picture
            .as_ref()
            .map_or(&[], |picture| &picture.diagnostics)
    }

    /// Whether `key` is the latest picture asked for, and of what is on show.
    fn wants(&self, key: &PictureKey) -> bool {
        let is_shown = self.shown.as_ref().is_some_and(|shown| shown.is_for(key));
        is_shown && self.wanted.as_ref() == Some(key)
    }

    fn has_step(&self, step: PictureStep) -> bool {
        self.picture
            .as_ref()
            .is_some_and(|shown| shown.step >= step)
    }

    fn room(&self) -> Option<[f64; 2]> {
        self.stage.map(room_of)
    }

    pub(super) fn view(&self) -> Option<(StageView, PictureMap)> {
        let map = self.picture.as_ref()?.map;
        let view = StageView::new(map.page_size(), self.room()?, self.zoom, self.pan);
        Some((view, map))
    }

    pub(super) fn board(&self) -> Option<&Artboard> {
        let shown = self.shown.as_ref()?;
        shown.design.scene.artboard(&shown.artboard)
    }

    /// The layer to mark at a page point; the artboard itself counts as none.
    pub(super) fn layer_at(&self, at: [f64; 2]) -> Option<String> {
        let layer = hit_test(&self.board()?.layers, at)?;
        (layer.depth > 0).then(|| layer.id.clone())
    }

    pub(super) fn pointer_to_page(&self, at: Point<Pixels>) -> Option<[f64; 2]> {
        let (view, map) = self.view()?;
        let at = at - self.stage?.origin;
        view.pointer_to_page(&map, [f64::from(at.x), f64::from(at.y)])
    }
}

fn room_of(bounds: Bounds<Pixels>) -> [f64; 2] {
    [f64::from(bounds.size.width), f64::from(bounds.size.height)]
}

fn reset_picture(state: &mut PictureCanvasState, cx: &mut App) {
    state.problem = None;
    state.refused.clear();
    state.queue.forget_waiting();
    state.wanted = None;
    state.zoom = None;
    state.pan = [0.0, 0.0];
    if let Some(old) = state.picture.take() {
        // A window that is just drawing or handling a click would keep the image.
        cx.defer(move |cx| cx.drop_image(old.image, None));
    }
}

/// Shows an artboard of a loaded design; the picture drawn while loading is used if it fits.
pub fn show_design(
    session: &DesktopSession,
    design: Arc<LoadedDesign>,
    artboard: &str,
    cx: &mut Context<DesktopSession>,
) {
    let mut state = std::mem::take(cx.default_global::<PictureCanvasState>());
    let same_design = state
        .shown
        .as_ref()
        .is_some_and(|shown| Arc::ptr_eq(&shown.design, &design));
    if same_design && state.shown.as_ref().is_some_and(|s| s.artboard == artboard) {
        cx.set_global(state);
        return;
    }
    reset_picture(&mut state, cx);
    if !same_design {
        state.serial += 1;
    }
    let first = design
        .first
        .as_ref()
        .filter(|first| first.artboard == artboard)
        .map(|first| first.result.clone());
    let shown = Shown {
        design,
        serial: state.serial,
        artboard: artboard.to_owned(),
    };
    let key = shown.key(PictureStep::X1);
    state.wanted = Some(key.clone());
    state.shown = Some(shown);
    cx.set_global(state);
    match first {
        Some(Ok(picture)) => {
            let decoding = decode(picture, cx);
            cx.spawn(async move |this, cx| {
                let result = decoding.await;
                this.update(cx, |_, cx| apply_picture(&key, result, cx))
                    .ok();
            })
            .detach();
        }
        Some(Err(error)) => apply_picture(&key, Err(error), cx),
        None => ask(session, key, cx),
    }
    cx.notify();
}

/// Lets go of the design, its private folder, its picture and what is still being drawn.
pub fn clear_design(cx: &mut App) {
    let mut state = std::mem::take(cx.default_global::<PictureCanvasState>());
    reset_picture(&mut state, cx);
    state.shown = None;
    state.drawing = None;
    state.queue = PictureQueue::default();
    cx.set_global(state);
}

/// Tries again to draw what failed.
pub fn retry_picture(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    let state = cx.default_global::<PictureCanvasState>();
    state.refused.clear();
    let failed = state.problem.take();
    if let Some((step, _)) = failed
        && let Some(shown) = &state.shown
    {
        let key = shown.key(step);
        ask(session, key, cx);
    }
    cx.notify();
}

fn ask(session: &DesktopSession, key: PictureKey, cx: &mut Context<DesktopSession>) {
    let state = cx.default_global::<PictureCanvasState>();
    let Some(shown) = state.shown.as_ref().filter(|shown| shown.is_for(&key)) else {
        return;
    };
    if state.has_step(key.step) {
        return;
    }
    state.wanted = Some(key.clone());
    let Some(key) = state.queue.ask(key) else {
        return;
    };
    let job = Job::spawn(&session.rt, shown.design.draw(&key.artboard, key.step));
    let drawing = cx.spawn(async move |this, cx| {
        let drawn = match job.join().await {
            Ok(drawn) => drawn,
            Err(join) => Err(DesignLoadError::Task(join.to_string())),
        };
        let decoding = cx.update(|cx| match drawn {
            // The owner went back to a smaller one meanwhile, so this one is not worth decoding.
            Ok(_) if !cx.default_global::<PictureCanvasState>().wants(&key) => None,
            Ok(picture) => Some(Ok(decode(picture, cx))),
            Err(error) => Some(Err(error)),
        });
        let result = match decoding {
            Some(Ok(decoding)) => Some(decoding.await),
            Some(Err(error)) => Some(Err(error)),
            None => None,
        };
        let finished = this.update(cx, |session, cx| {
            let next = cx.default_global::<PictureCanvasState>().queue.finish();
            if let Some(result) = result {
                apply_picture(&key, result, cx);
            }
            if let Some(next) = next {
                ask(session, next, cx);
            }
            cx.notify();
        });
        if finished.is_err() {
            // The session is gone; the next one must not wait for this picture.
            cx.update(|cx| cx.default_global::<PictureCanvasState>().queue.finish());
        }
    });
    cx.default_global::<PictureCanvasState>().drawing = Some(drawing);
    cx.notify();
}

fn decode(
    picture: ArtboardPicture,
    cx: &App,
) -> impl Future<Output = Result<Decoded, DesignLoadError>> + use<> {
    let map = PictureMap::of(&picture);
    let diagnostics = Arc::from(picture.diagnostics);
    let image = decode_image_off_thread(
        SupportedImageFormat::Png,
        picture.png,
        cx.svg_renderer(),
        cx.background_executor(),
    );
    async move {
        let map = map?;
        match image.await {
            Ok((image, ..)) => Ok((image, map, diagnostics)),
            Err(error) => Err(DesignLoadError::Picture(error.to_string())),
        }
    }
}

fn apply_picture(
    key: &PictureKey,
    result: Result<Decoded, DesignLoadError>,
    cx: &mut Context<DesktopSession>,
) {
    if let Err(error) = &result {
        tracing::warn!(
            code = error.code(), %error, artboard = %key.artboard, scale = key.step.scale(),
            "design picture could not be shown"
        );
    }
    let state = cx.default_global::<PictureCanvasState>();
    if !state.wants(key) || state.has_step(key.step) {
        return;
    }
    let old = match result {
        Ok((image, map, diagnostics)) => {
            if !map.has_origin() {
                tracing::warn!(artboard = %key.artboard, "design picture has no origin; outlines are off");
            }
            if state
                .problem
                .as_ref()
                .is_some_and(|(step, _)| key.step >= *step)
            {
                state.problem = None;
            }
            state.picture.replace(ShownPicture {
                step: key.step,
                image,
                map,
                diagnostics,
            })
        }
        Err(error) => {
            state.refused.push(key.step);
            state.problem = Some((key.step, error));
            None
        }
    };
    if let Some(old) = old {
        cx.drop_image(old.image, None);
    }
    cx.notify();
}

/// Runs while the stage is laid out, because only then its size and the screen density are known.
pub(super) fn ask_for_sharper(weak: &WeakEntity<DesktopSession>, window: &Window, cx: &mut App) {
    let state = cx.default_global::<PictureCanvasState>();
    let (Some(shown), Some(picture), Some((view, map))) =
        (&state.shown, &state.picture, state.view())
    else {
        return;
    };
    let density = view.zoom * f64::from(window.scale_factor());
    let step = sharper_step(
        picture.step,
        density,
        map.page_size(),
        PictureLimits::of_viewer(),
        |step| state.refused.contains(&step),
    );
    let Some(step) = step else {
        state.queue.forget_waiting();
        state.wanted = None;
        return;
    };
    let key = shown.key(step);
    state.wanted = Some(key.clone());
    if state.queue.ends_with(&key) {
        return;
    }
    let weak = weak.clone();
    cx.defer(move |cx| {
        weak.update(cx, |session, cx| ask(session, key, cx)).ok();
    });
}

/// Takes a picture that a window could not paint off the canvas and says why.
pub(super) fn refuse_picture(
    weak: &WeakEntity<DesktopSession>,
    picture: &ShownPicture,
    error: DesignLoadError,
    cx: &mut App,
) {
    let state = cx.default_global::<PictureCanvasState>();
    let on_show = state.picture.as_ref();
    if on_show.is_none_or(|on_show| !Arc::ptr_eq(&on_show.image, &picture.image)) {
        return;
    }
    tracing::warn!(code = error.code(), %error, "design picture could not be painted");
    state.picture = None;
    state.refused.push(picture.step);
    state.problem = Some((picture.step, error));
    // A smaller picture may still fit into the window.
    let smaller = state
        .shown
        .as_ref()
        .filter(|_| picture.step > PictureStep::X1)
        .map(|shown| shown.key(PictureStep::X1));
    let weak = weak.clone();
    // The window is drawing right now and would not notice.
    cx.defer(move |cx| {
        let update = weak.update(cx, |session, cx| {
            if let Some(key) = smaller {
                ask(session, key, cx);
            }
            cx.notify();
        });
        update.ok();
    });
}

fn zoom_target(factor: f64, state: &PictureCanvasState) -> Option<(f64, f64)> {
    let fitted = fitted_zoom(state.picture.as_ref()?.map.page_size(), state.room()?);
    let from = state.zoom.unwrap_or(fitted);
    Some((from, stepped_zoom(from, factor, fitted)))
}

pub(super) fn zoom_by(factor: f64, cx: &mut Context<DesktopSession>) {
    let state = cx.default_global::<PictureCanvasState>();
    if let Some((from, to)) = zoom_target(factor, state).filter(|(from, to)| from != to) {
        state.zoom = Some(to);
        state.pan = state.pan.map(|pan| pan * to / from);
        cx.notify();
    }
}

pub(super) fn pan_by(delta: [f64; 2], cx: &mut Context<DesktopSession>) {
    let state = cx.default_global::<PictureCanvasState>();
    let (Some((view, map)), Some(room)) = (state.view(), state.room()) else {
        return;
    };
    let clamp = |pan| clamp_pan(map.page_size(), room, view.zoom, pan);
    let from = clamp(state.pan);
    let next = clamp([from[0] + delta[0], from[1] + delta[1]]);
    if next != state.pan {
        state.pan = next;
        cx.notify();
    }
}
