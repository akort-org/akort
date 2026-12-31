//! What runs on the page: the Background block, the Ongoing view, and the full inbox with paused leads above it.

use std::rc::Rc;

use gpui::{
    AnyElement, App, ClickEvent, Context, InteractiveElement, IntoElement, ParentElement,
    ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Window, div, px, relative,
    uniform_list,
};

use crate::views::command_center::arming::{Armed, FirstClick, StopClick, when_stop_expires};
use crate::views::command_center::rows::{
    self, ActionCallback, RequestCallbacks, RequestCardContent, RowFlags, THREAD_ROW_H,
};
use akort_ui_kit::components::{self, Tone};
use akort_ui_kit::layout::LayoutRects;
use akort_ui_kit::repaint;
use akort_ui_session::command_center::{
    Action, Jump, NeedsKey, OngoingItem, OngoingKey, needs_items, ongoing, pulse_cached,
};
use akort_ui_session::session::DesktopSession;
use akort_ui_work::needs_you;

use super::exposure::Part;
use super::pulse::now_unix_secs;
use super::{PAGE_PAD, col, page_column, page_state, state};

const THREAD_CARD_GAP: f32 = 8.0;
/// A thread row in a card with its two borders, and the gap below.
const THREAD_CARD_STRIDE: f32 = THREAD_ROW_H + 2.0 + THREAD_CARD_GAP;

fn is_thread(item: &OngoingItem) -> bool {
    matches!(item.key, OngoingKey::Thread(_))
}

/// Jobs to list on Overview; empty unless one runs.
pub(super) fn background_jobs(
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> Vec<OngoingItem> {
    if session.center.project.is_some() || pulse_cached(session, &mut state(cx).pulse).job.is_none()
    {
        return Vec::new();
    }
    ongoing::jobs(session)
}

fn expire_stop(click: FirstClick, window: &Window, cx: &mut Context<DesktopSession>) {
    let (id, window) = (cx.entity_id(), window.window_handle());
    when_stop_expires(click, cx, move |click, cx| {
        if page_state(id, cx).arming.expire(click) {
            // A window that has closed has nothing to repaint.
            window
                .update(cx, |_, window, cx| repaint::panel(window, cx))
                .ok();
        }
    });
}

/// Runs a row's action. Stop only arms on its first click.
pub(super) fn action_callback(cx: &mut Context<DesktopSession>) -> ActionCallback {
    let session = cx.weak_entity();
    Rc::new(
        move |action: Action, _: &ClickEvent, window: &mut Window, cx: &mut App| {
            session
                .update(cx, |session, cx| {
                    if let Action::Stop(thread) = &action {
                        let now = cx.background_executor().now();
                        let shown = &session.snapshot;
                        match state(cx).arming.click_stop(thread, shown, now) {
                            StopClick::Confirmed(target) => session.stop_mission(target, cx),
                            StopClick::Outdated => {}
                            StopClick::Refused(refused) => session.refuse_stop(refused, cx),
                            StopClick::Armed(click) => expire_stop(click, window, cx),
                        }
                        return cx.notify();
                    }
                    session.run_action(action, cx);
                })
                .ok();
        },
    )
}

pub(super) fn is_hovered(id: &str, cx: &mut Context<DesktopSession>) -> bool {
    state(cx).hovered.as_deref() == Some(id)
}

/// Remembers which row the pointer is over; its buttons show only then.
pub(super) fn hoverable(
    id: String,
    content: AnyElement,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    div()
        .id(SharedString::from(format!("home-hover-{id}")))
        .w_full()
        .on_hover(cx.listener(move |_, is_over: &bool, window, cx| {
            let hovered = &mut state(cx).hovered;
            let was_over = hovered.as_deref() == Some(id.as_str());
            if was_over != *is_over {
                *hovered = is_over.then(|| id.clone());
                repaint::panel(window, cx);
            }
        }))
        .child(content)
        .into_any_element()
}

fn render_job(item: &OngoingItem, bump: f32, cx: &mut Context<DesktopSession>) -> AnyElement {
    let flags = RowFlags::default();
    let jump = item.jump.clone();
    let on_click = cx.listener(move |session, _: &ClickEvent, _, cx| {
        session.jump(jump.clone(), cx);
    });
    let on_action = action_callback(cx);
    rows::job_row(item, flags, bump, Some(Box::new(on_click)), Some(on_action))
}

/// The jobs as one card under their heading.
pub(super) fn render_background(
    jobs: &[OngoingItem],
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let count = Some((jobs.len(), Tone::Neutral));
    let mut card = components::card().p(px(8.0)).gap(px(4.0));
    for job in jobs {
        card = card.child(render_job(job, bump, cx));
    }
    col()
        .debug_selector(|| "home-background".to_owned())
        .gap(px(8.0))
        .child(rows::section_header(
            "home-background-header",
            "BACKGROUND",
            count,
            None,
            bump,
        ))
        .child(card)
        .into_any_element()
}

fn render_thread(item: &OngoingItem, bump: f32, cx: &mut Context<DesktopSession>) -> AnyElement {
    let id = rows::ongoing_element_id(&item.key);
    let flags = RowFlags {
        hovered: is_hovered(&id, cx),
        stop_armed: matches!(&item.key, OngoingKey::Thread(thread) if state(cx).arming.is_stop_shown(thread)),
        ..Default::default()
    };
    let jump = item.jump.clone();
    let on_click = cx.listener(move |session, _: &ClickEvent, _, cx| {
        session.jump(jump.clone(), cx);
    });
    let on_action = action_callback(cx);
    let content = rows::thread_row(item, flags, bump, Some(Box::new(on_click)), Some(on_action));
    hoverable(id, components::card().child(content).into_any_element(), cx)
}

/// Takes the first click on Stop back when its thread can no longer be stopped from here.
fn drop_gone_stop(threads: &[OngoingItem], cx: &mut Context<DesktopSession>) {
    let arming = &mut state(cx).arming;
    let is_gone = match arming.shown() {
        Some(Armed::Stop(target)) => {
            let stop = Action::Stop(target.mission_id().to_owned());
            !threads.iter().any(|item| item.actions.contains(&stop))
        }
        _ => false,
    };
    if is_gone {
        arming.disarm();
    }
}

/// Jobs, then working threads; only the threads near the viewport are built.
pub(super) fn render_ongoing(
    session: &DesktopSession,
    pills: Option<AnyElement>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let project = session.center.project.as_deref();
    let items = ongoing::items(session, project).into_iter();
    let (threads, jobs): (Vec<_>, Vec<_>) = items.partition(is_thread);
    let memory = ongoing::memory_line_for(session, project)
        .map(|line| rows::memory_line(&line, bump));
    drop_gone_stop(&threads, cx);
    let mut page = page_column()
        .h_full()
        .pt(px(PAGE_PAD))
        .gap(px(16.0))
        .children(pills)
        .children(memory);
    if threads.is_empty() && jobs.is_empty() {
        let body = "Working threads, imports and updates appear here.";
        return page
            .child(
                components::empty_state("circle-check", "Nothing is running", body)
                    .debug_selector(|| "home-ongoing-empty".to_owned()),
            )
            .into_any_element();
    }
    if !jobs.is_empty() {
        page = page.child(
            div()
                .id("home-ongoing-jobs")
                .flex_none()
                .max_h(relative(0.4))
                .overflow_y_scroll()
                .child(render_background(&jobs, bump, cx)),
        );
    }
    if threads.is_empty() {
        return page.into_any_element();
    }
    let count = threads.len();
    let session = cx.entity();
    let list = uniform_list("home-ongoing-threads", count, move |range, _, cx| {
        session.update(cx, |_, cx| {
            threads[range]
                .iter()
                .map(|item| {
                    div()
                        .w_full()
                        .h(px(THREAD_CARD_STRIDE))
                        .child(render_thread(item, bump, cx))
                })
                .collect::<Vec<_>>()
        })
    });
    page.child(rows::section_header(
        "home-ongoing-header",
        "THREADS",
        Some((count, Tone::Neutral)),
        None,
        bump,
    ))
    .child(div().flex_1().min_h_0().child(list.size_full()))
    .into_any_element()
}

/// The card of paused leads; `None` when the batch has left the snapshot.
pub(super) fn render_recovery(
    session: &DesktopSession,
    batch_id: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let batch = session.snapshot.recovery_batches.get(batch_id)?;
    let title = match batch.unresolved_count {
        1 => "1 lead is paused after a reconnect".to_owned(),
        n => format!("{n} leads are paused after a reconnect"),
    };
    let content = RequestCardContent::Recovery {
        title: &title,
        detail: None,
        primary_label: "Resume all",
        created_at_secs: batch.created_at.as_ref().map(|at| at.seconds),
    };
    let (resume, review) = (batch_id.to_owned(), batch_id.to_owned());
    let callbacks = RequestCallbacks {
        on_click: None,
        on_primary: Some(Box::new(cx.listener(
            move |session, _: &ClickEvent, _, cx| {
                session.run_action(Action::ResumeRecovery(resume.clone()), cx);
            },
        ))),
        on_review: Some(Box::new(cx.listener(
            move |session, _: &ClickEvent, _, cx| {
                session.jump(Jump::Recovery(review.clone()), cx);
            },
        ))),
    };
    let key = NeedsKey::Recovery(batch_id.to_owned());
    let flags = RowFlags::default();
    Some(rows::request_row(
        &key,
        content,
        now_unix_secs(),
        flags,
        bump,
        callbacks,
    ))
}

/// The full inbox with its keys. The leads it does not list, but the count has, stand above it.
pub(super) fn render_needs(
    session: &DesktopSession,
    layout: &LayoutRects,
    pills: Option<AnyElement>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let needs = needs_items(session, &session.page_needs_scope(), usize::MAX);
    let batch = needs.items.into_iter().find_map(|key| match key {
        NeedsKey::Recovery(batch) => Some(batch),
        NeedsKey::Request(_) => None,
    });
    let leads = batch.and_then(|batch| {
        let card = render_recovery(session, &batch, bump, cx)?;
        Some((batch, card))
    });
    let mut top = page_column().flex_none().gap(px(16.0));
    if pills.is_some() || leads.is_some() {
        top = top.py(px(16.0)).children(pills);
    }
    if let Some((batch, card)) = leads {
        let page = state(cx);
        let scroll: ScrollHandle = page.pinned_scroll.clone();
        let frame = page.exposure.begin(Part::Pinned, scroll.clone(), 0.0);
        top = top.child(
            div()
                .id("home-paused-leads")
                .track_scroll(&scroll)
                .child(frame.track_request(batch, card)),
        );
    }
    let scroll = needs_you::inbox_scroll(cx);
    let frame = state(cx).exposure.begin(Part::Requests, scroll, 0.0);
    let track = |id: &str, card| frame.track_request(id.to_owned(), card);
    let inbox = needs_you::render_needs_you_tracked(session, layout, &track, cx);
    col()
        .size_full()
        .child(top)
        .child(
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .child(inbox)
                .child(frame.viewport_probe()),
        )
        .into_any_element()
}
