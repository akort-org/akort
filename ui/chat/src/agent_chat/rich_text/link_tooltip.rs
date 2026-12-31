//! Shows where a web link in selectable text leads while the pointer is on it.

use std::rc::Rc;

use gpui::{
    AnyTooltip, DispatchPhase, HitboxBehavior, MouseMoveEvent, Pixels, Point, TextLayout, canvas,
};

use super::*;

/// The link under the pointer, with the place where the pointer came upon it.
type Hovered = Option<(usize, Point<Pixels>)>;
type WebLinks = Rc<[(Range<usize>, String)]>;

fn link_under(layout: &TextLayout, links: &WebLinks, mouse: Point<Pixels>) -> Option<usize> {
    let offset = layout.index_for_position(mouse).ok()?;
    links.iter().position(|(range, _)| range.contains(&offset))
}

/// Lies over the text of `layout` and must be its later sibling, so that the text has its place first.
pub(super) fn link_tooltip(
    id: String,
    layout: TextLayout,
    links: Vec<(Range<usize>, String)>,
) -> impl IntoElement {
    let links: WebLinks = links.into();
    let (shown_layout, shown_links) = (layout.clone(), Rc::clone(&links));
    canvas(
        move |bounds, window, cx| {
            let id = ElementId::Name(id.into());
            let hovered = window.use_keyed_state(id, cx, |_, _| Hovered::None);
            let shown = *hovered.read(cx);
            let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
            if let Some((link, mouse_position)) = shown
                && let Some((_, url)) = shown_links.get(link)
            {
                let view = markdown::url_tooltip(url, cx);
                window.set_tooltip(AnyTooltip {
                    view,
                    mouse_position,
                    check_visible_and_update: Rc::new(move |_, window, _| {
                        let mouse = window.mouse_position();
                        link_under(&shown_layout, &shown_links, mouse) == Some(link)
                    }),
                });
            }
            (hitbox, hovered)
        },
        move |_, (hitbox, hovered), window, _| {
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                let is_over = hitbox.is_hovered(window);
                let link = is_over.then(|| link_under(&layout, &links, event.position));
                let link = link.flatten();
                if link != hovered.read(cx).map(|(link, _)| link) {
                    hovered.update(cx, |hovered, cx| {
                        *hovered = link.map(|link| (link, event.position));
                        cx.notify();
                    });
                }
            });
        },
    )
    .absolute()
    .inset_0()
}
