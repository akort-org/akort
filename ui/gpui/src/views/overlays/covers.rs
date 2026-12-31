//! Where banners and toasts lie, for the lists under them, which count a row as seen only if it shows.

use std::cell::RefCell;
use std::rc::Rc;

use gpui::{Bounds, IntoElement, Pixels, Styled as _, canvas};

/// The places painted in the last render of the overlays. A replayed frame keeps them.
#[derive(Clone, Default)]
pub(crate) struct Covers(Rc<RefCell<Vec<Bounds<Pixels>>>>);

impl Covers {
    /// Call in each render of the overlays, before their probes paint.
    pub(super) fn begin_render(&self) {
        self.0.borrow_mut().clear();
    }

    /// Place inside a banner or toast; it covers what that element fills.
    pub(super) fn probe(&self) -> impl IntoElement + use<> {
        let covers = self.clone();
        canvas(
            |_, _, _| {},
            move |bounds, _, window, _| {
                let shown = bounds.intersect(&window.content_mask().bounds);
                if !shown.is_empty() {
                    covers.0.borrow_mut().push(shown);
                }
            },
        )
        .absolute()
        .inset_0()
    }

    pub(crate) fn places(&self) -> Vec<Bounds<Pixels>> {
        self.0.borrow().clone()
    }
}
