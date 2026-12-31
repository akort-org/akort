//! Each line of the drawer as an element.

use std::rc::Rc;

use gpui::{
    AnyElement, ClickEvent, Context, Entity, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, div, px,
};

use super::super::arming::Armed;
use super::super::exposure::ExposureFrame;
use super::super::keys::{CenterUi, open_row, run_offer};
use super::super::rows::{
    self, ActionCallback, ClickCallback, EventCallbacks, ROW_BTN_H, RequestCallbacks,
    RequestCardContent, RowFlags, SectionAction,
};
use super::model::{CenterModel, Line, Need, RequestStep, RowKey, is_thread};
use super::view_all;
use akort_ui_kit::components::{self, Tone};
use akort_ui_kit::theme;
use akort_ui_session::command_center::{OngoingKey, Section};
use akort_ui_session::session::{CommandCenterView, DesktopSession};
use akort_ui_work::needs_you::render_answer_notice;

/// What every row of one render needs.
pub(super) struct Rows<'a> {
    pub(super) session: &'a DesktopSession,
    pub(super) model: &'a CenterModel,
    pub(super) ui: &'a Entity<CenterUi>,
    pub(super) frame: ExposureFrame,
    pub(super) on_action: ActionCallback,
    pub(super) now_ms: i64,
    pub(super) bump: f32,
}

impl Rows<'_> {
    fn flags(&self, key: &RowKey, cx: &Context<DesktopSession>) -> RowFlags {
        let ui = self.ui.read(cx);
        RowFlags {
            highlighted: ui.highlight.as_ref() == Some(key),
            hovered: ui.hovered.as_ref() == Some(key),
            stop_armed: matches!(
                key,
                RowKey::Ongoing(OngoingKey::Thread(id)) if ui.arming.is_stop_shown(id)
            ),
        }
    }

    pub(super) fn render_line(
        &self,
        line: Line,
        cx: &mut Context<DesktopSession>,
    ) -> Option<AnyElement> {
        let view = &self.model.recent.view;
        match line {
            Line::Header(section) => Some(self.render_header(section, cx)),
            Line::Need(at) => {
                let need = self.model.needs.items.get(at)?;
                Some(self.render_need(need, cx))
            }
            Line::OngoingMemory => self
                .model
                .ongoing
                .memory_line
                .as_ref()
                .map(|line| rows::memory_line(line, self.bump)),
            Line::Ongoing(at) => self.render_ongoing(at, cx),
            Line::Event(at) => self.render_event(at, cx),
            Line::More(section, count) => Some(self.render_more(section, count, cx)),
            Line::MoreFailures(count) => {
                let label = match count {
                    1 => "1 more unread failure".to_owned(),
                    n => format!("{n} more unread failures"),
                };
                let all = view_all(CommandCenterView::Recent, cx);
                Some(rows::more_line(
                    "cc-more-failures",
                    label,
                    true,
                    self.bump,
                    Some(all),
                ))
            }
            Line::LoadFailed => Some(self.render_load_failure(view.load_failed_label?, cx)),
            Line::Refused => {
                let note = view.refused_note.clone()?;
                Some(rows::note_line("cc-recent-refused", note, self.bump))
            }
            Line::Since => {
                let note = view.showing_since.clone()?;
                Some(rows::note_line("cc-recent-since", note, self.bump))
            }
            Line::Loading => Some(
                components::empty_state(
                    "loader",
                    "Loading events",
                    "They appear here as soon as this computer answers.",
                )
                .debug_selector(|| "cc-loading-state".to_owned())
                .into_any_element(),
            ),
            Line::AllQuiet => Some(rows::empty_state(
                "Requests, running work, failures and finished runs appear here.",
            )),
        }
    }

    fn render_header(&self, section: Section, cx: &mut Context<DesktopSession>) -> AnyElement {
        let all = |id: &'static str, view, cx: &mut Context<DesktopSession>| SectionAction {
            id: id.into(),
            label: "View all".into(),
            danger: false,
            on_click: view_all(view, cx),
        };
        let (id, label, count, action) = match section {
            Section::NeedsYou => (
                "cc-needs-header",
                "NEEDS YOU",
                Some((self.model.needs.total, Tone::Warn)),
                Some(all("cc-needs-all", CommandCenterView::NeedsYou, cx)),
            ),
            Section::Ongoing => (
                "cc-ongoing-header",
                "ONGOING",
                Some((self.model.ongoing.total, Tone::Neutral)),
                Some(all("cc-ongoing-all", CommandCenterView::Ongoing, cx)),
            ),
            Section::Recent => ("cc-recent-header", "RECENT", None, self.clear_button(cx)),
        };
        rows::section_header(id, label, count, action, self.bump)
    }

    fn clear_button(&self, cx: &mut Context<DesktopSession>) -> Option<SectionAction> {
        let count = self.model.recent.clearable;
        if count == 0 {
            return None;
        }
        let unseen = match self.ui.read(cx).arming.shown() {
            Some(Armed::Clear(unseen)) => Some(unseen.count()),
            _ => None,
        };
        let label = match unseen {
            None => "Clear".to_owned(),
            Some(1) => format!("Clear {count}, 1 unread failure?"),
            Some(n) => format!("Clear {count}, {n} unread failures?"),
        };
        let ui = self.ui.clone();
        Some(SectionAction {
            id: "cc-recent-clear".into(),
            label: label.into(),
            danger: unseen.is_some(),
            on_click: Box::new(cx.listener(move |session, _: &ClickEvent, _, cx| {
                let confirmed = ui.update(cx, |ui, _| ui.arming.confirmed_clear());
                if let Err(unseen) = session.clear_recent(confirmed.as_ref(), cx) {
                    ui.update(cx, |ui, cx| ui.ask_about(unseen, cx));
                }
            })),
        })
    }

    fn render_more(
        &self,
        section: Section,
        count: usize,
        cx: &mut Context<DesktopSession>,
    ) -> AnyElement {
        let (id, label) = match section {
            Section::NeedsYou => ("cc-more-needs", format!("{count} more waiting for you")),
            Section::Ongoing => ("cc-more-ongoing", format!("{count} more ongoing")),
            Section::Recent if count == 1 => ("cc-more-events", "1 more event".to_owned()),
            Section::Recent => ("cc-more-events", format!("{count} more events")),
        };
        // The headings of the other sections have the button, and so has the line about failures.
        let is_last = self.model.recent.view.hidden_unread_failures == 0;
        let all = (section == Section::Recent && is_last)
            .then(|| view_all(CommandCenterView::Recent, cx));
        rows::more_line(id, label, false, self.bump, all)
    }

    fn render_need(&self, need: &Need, cx: &mut Context<DesktopSession>) -> AnyElement {
        let key = need.key();
        let row = RowKey::Need(key.clone());
        let flags = self.flags(&row, cx);
        let offer = need.offer();
        let open = |cx: &mut Context<DesktopSession>| -> ClickCallback {
            let row = row.clone();
            Box::new(cx.listener(move |session, _: &ClickEvent, _, cx| {
                open_row(session, &row, cx);
            }))
        };
        let callbacks = RequestCallbacks {
            on_click: Some(open(cx)),
            on_review: Some(open(cx)),
            on_primary: Some(Box::new(cx.listener({
                let (row, offer) = (row.clone(), offer.clone());
                move |session, _: &ClickEvent, _, cx| {
                    if let Some(offer) = &offer {
                        run_offer(session, &row, offer, cx);
                    }
                }
            }))),
        };
        let now_secs = self.now_ms / 1_000;
        let (id, card, notice) = match need {
            Need::Request {
                id,
                request,
                thread_title,
                step,
                notice,
            } => {
                let content = RequestCardContent::Request {
                    request,
                    thread_title: thread_title.as_deref(),
                    primary_label: match step {
                        RequestStep::Sending => Some("Sending…"),
                        RequestStep::CheckAgain => Some("Check again"),
                        RequestStep::SendAgain => Some("Send again"),
                        RequestStep::Answer(action) => Some(action.label()),
                        RequestStep::Review => None,
                    },
                    answering: *step == RequestStep::Sending,
                };
                let card = rows::request_row(&key, content, now_secs, flags, self.bump, callbacks);
                let notice = notice
                    .as_ref()
                    .and_then(|_| render_answer_notice(self.session, id, self.bump));
                (id, card, notice)
            }
            Need::Recovery {
                id,
                leads,
                created_at_secs,
            } => {
                let title = match leads {
                    1 => "1 lead is paused after a reconnect".to_owned(),
                    n => format!("{n} leads are paused after a reconnect"),
                };
                let content = RequestCardContent::Recovery {
                    title: &title,
                    detail: None,
                    primary_label: "Resume all",
                    created_at_secs: *created_at_secs,
                };
                let card = rows::request_row(&key, content, now_secs, flags, self.bump, callbacks);
                (id, card, None)
            }
        };
        // A press counts only for the button it began on, so a new offer is a new element.
        let card = div()
            .id(SharedString::from(format!("cc-offer-{offer:?}")))
            .w_full()
            .child(card);
        let card = rows::col_flex().w_full().gap(px(4.0)).child(card);
        let card = card.children(notice.map(|notice| div().px(px(8.0)).child(notice)));
        self.frame
            .track_request(id.clone(), card.into_any_element())
    }

    fn render_ongoing(&self, at: usize, cx: &mut Context<DesktopSession>) -> Option<AnyElement> {
        let item = self.model.ongoing.items.get(at)?;
        let flags = self.flags(&RowKey::Ongoing(item.key.clone()), cx);
        let jump = item.jump.clone();
        let on_click: ClickCallback =
            Box::new(cx.listener(move |session, _: &ClickEvent, _, cx| {
                session.jump(jump.clone(), cx);
            }));
        let render = if is_thread(item) {
            rows::thread_row
        } else {
            rows::job_row
        };
        let on_action = Some(Rc::clone(&self.on_action));
        Some(render(item, flags, self.bump, Some(on_click), on_action))
    }

    fn render_event(&self, at: usize, cx: &mut Context<DesktopSession>) -> Option<AnyElement> {
        let item = self.model.recent.view.items.get(at)?;
        let flags = self.flags(&RowKey::Event(item.keys.first()?.clone()), cx);
        let keys = item.keys.clone();
        let on_click = item.jump.clone().map(|jump| -> ClickCallback {
            Box::new(cx.listener(move |session, _: &ClickEvent, _, cx| {
                session.jump(jump.clone(), cx);
            }))
        });
        let callbacks = EventCallbacks {
            on_click,
            on_action: Some(Rc::clone(&self.on_action)),
            on_dismiss: Some(Box::new(cx.listener(
                move |session, _: &ClickEvent, _, cx| session.dismiss_event(&keys, cx),
            ))),
        };
        let content = rows::event_row(item, self.now_ms, flags, self.bump, callbacks)?;
        Some(self.frame.track_event(at, &item.keys, content))
    }

    fn render_load_failure(
        &self,
        label: &'static str,
        cx: &mut Context<DesktopSession>,
    ) -> AnyElement {
        let size = theme::size::CHROME_SMALL + self.bump;
        let line = rows::row_flex()
            .debug_selector(|| "cc-recent-load-failed".to_owned())
            .w_full()
            .px(px(8.0))
            .justify_between()
            .gap(px(8.0))
            .child(components::text(size, theme::DANGER, label));
        if !self.model.can_reload {
            return line
                .child(components::text(size, theme::MUTED, "Trying again…"))
                .into_any_element();
        }
        line.child(
            components::secondary_button("cc-recent-retry", "Retry")
                .debug_selector(|| "cc-recent-retry".to_owned())
                .flex_none()
                .h(px(ROW_BTN_H))
                .on_click(cx.listener(|session, _: &ClickEvent, _, cx| {
                    session.reload_activity();
                    cx.notify();
                })),
        )
        .into_any_element()
    }
}
