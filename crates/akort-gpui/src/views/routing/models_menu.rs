//! A menu behind any trigger, for choices that need more than the one line `parts::select` gives.

use gpui::{MouseButton, Stateful, anchored, deferred};

use super::*;

pub(in crate::views) struct MenuItem {
    pub(in crate::views) label: SharedString,
    pub(in crate::views) detail: Option<SharedString>,
    pub(in crate::views) active: bool,
}

/// Selectors: `<id>-menu` and `<id>-option-<n>`; the trigger keeps its own.
pub(in crate::views) fn menu<T: Clone + 'static>(
    session: &DesktopSession,
    id: impl Into<SharedString>,
    trigger: Stateful<Div>,
    items: Vec<(MenuItem, T)>,
    on_pick: impl Fn(&mut DesktopSession, T, &mut Context<DesktopSession>) + 'static,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let id = id.into();
    let open = session.settings_menu.as_ref() == Some(&id);
    let menu_id = id.clone();
    // The press outside the open menu closes it first, so the press decides, not the click.
    let trigger = trigger.on_mouse_down(
        MouseButton::Left,
        cx.listener(move |s, _, _, cx| {
            s.settings_menu = (!open).then(|| menu_id.clone());
            cx.notify();
        }),
    );
    let wrap = col().flex_none().child(trigger);
    if !open {
        return wrap;
    }
    let on_pick = std::rc::Rc::new(on_pick);
    let rows = items
        .into_iter()
        .enumerate()
        .map(|(ix, (item, picked))| {
            let on_pick = std::rc::Rc::clone(&on_pick);
            let option_id = SharedString::from(format!("{id}-option-{ix}"));
            row()
                .id(gpui::ElementId::from(option_id.clone()))
                .debug_selector(move || option_id.to_string())
                .justify_between()
                .gap(px(16.0))
                .min_h(px(30.0))
                .px(px(10.0))
                .py(px(5.0))
                .rounded(px(theme::radius::BTN))
                .cursor_pointer()
                .hover(|s| s.bg(theme::RAISED))
                .child(
                    col()
                        .gap(px(2.0))
                        .child(components::text(
                            theme::size::CHROME + bump,
                            theme::INK,
                            item.label,
                        ))
                        .children(item.detail.map(|detail| {
                            components::metadata(theme::size::CHROME_SMALL + bump, detail)
                        })),
                )
                .children(
                    item.active
                        .then(|| components::icon("check", 13.0, theme::INK)),
                )
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    s.settings_menu = None;
                    on_pick(s, picked.clone(), cx);
                    cx.notify();
                }))
        })
        .collect::<Vec<_>>();
    let list = components::l5_surface()
        .id(gpui::ElementId::from(SharedString::from(format!(
            "{id}-menu"
        ))))
        .debug_selector(move || format!("{id}-menu"))
        .occlude()
        .mt(px(4.0))
        .p(px(4.0))
        .min_w(px(180.0))
        .max_w(px(340.0))
        .max_h(px(320.0))
        .overflow_y_scroll()
        .on_mouse_down_out(cx.listener(|s, _, _, cx| {
            s.settings_menu = None;
            cx.notify();
        }))
        .children(rows);
    wrap.child(deferred(anchored().snap_to_window().child(list)).with_priority(1))
}
