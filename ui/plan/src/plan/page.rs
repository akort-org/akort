//! Shared scaffolding for the scrolling plan pages.

use gpui::{Div, InteractiveElement, ParentElement, StatefulInteractiveElement, Styled, div, px};

use akort_ui_kit::components;

pub(super) fn page_scroll(id: &'static str) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .flex_1()
        .min_h_0()
        .size_full()
        .overflow_y_scroll()
        .p(px(20.0))
}

pub(super) fn page_body() -> Div {
    components::page_column(1040.0).gap(px(20.0))
}

pub(super) fn section(label: &'static str) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(components::section_label(label))
}
