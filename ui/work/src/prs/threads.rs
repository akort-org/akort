//! Review threads tab: resolve, reply and quote.

use super::ui::{PrContext, page, plural, refresh_button, row, section_bar};
use super::*;
use akort_ui_kit::components::Tone;

fn ensure_thread_reply_input(
    thread_id: &str,
    cx: &mut Context<DesktopSession>,
) -> Entity<TextInput> {
    let key = format!("pr-thread-reply-{thread_id}");
    text_input::input_for(&key, TextInputConfig::single_line("Write a reply…"), cx)
}

fn resolve_button(
    thread: &v1::ReviewThread,
    idx: usize,
    thread_id: &str,
    pending: bool,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let label = if thread.resolved { "Reopen" } else { "Resolve" };
    if thread_id.is_empty() || pending {
        let reason = if pending {
            "Thread update in progress"
        } else {
            "Missing review thread reference"
        };
        return components::disabled_cta(("pr-thread-resolve-disabled", idx), label, reason)
            .into_any_element();
    }
    let next_resolved = !thread.resolved;
    let thread = thread.clone();
    components::secondary_button(("pr-thread-resolve", idx), label)
        .on_click(cx.listener(move |session, _, _, cx| {
            resolve_pr_thread(session, &thread, next_resolved, cx);
        }))
        .into_any_element()
}

fn reply_toggle(
    ctx: &PrContext<'_>,
    idx: usize,
    thread_id: &str,
    replying: bool,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    if thread_id.is_empty() || ctx.head().is_empty() {
        let reason = if ctx.head().is_empty() {
            "Missing PR head commit SHA"
        } else {
            "Missing review thread reference"
        };
        return components::disabled_cta(("pr-thread-reply-disabled", idx), "Reply", reason)
            .into_any_element();
    }
    let key = (ctx.env_id().to_owned(), ctx.pr_id.to_owned());
    let thread_id = thread_id.to_owned();
    let label = if replying { "Close reply" } else { "Reply" };
    components::secondary_button(("pr-thread-reply-toggle", idx), label)
        .on_click(cx.listener(move |_, _, _, cx| {
            let replies = &mut cx.default_global::<PrFetchState>().ui_local.replying_thread;
            if replies.get(&key) == Some(&thread_id) {
                replies.remove(&key);
            } else {
                replies.insert(key.clone(), thread_id.clone());
            }
            cx.notify();
        }))
        .into_any_element()
}

fn reply_row(
    ctx: &PrContext<'_>,
    thread: &v1::ReviewThread,
    idx: usize,
    thread_id: &str,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let input = ensure_thread_reply_input(thread_id, cx);
    let input_for_send = input.clone();
    let thread = thread.clone();
    let head = ctx.head().to_owned();
    let key = (ctx.env_id().to_owned(), ctx.pr_id.to_owned());
    row()
        .gap(px(8.0))
        .child(
            components::input_shell()
                .flex_1()
                .child(div().flex_1().min_w_0().child(input)),
        )
        .child(
            components::ghost_button(("pr-thread-reply-cancel", idx), "Cancel").on_click(
                cx.listener(move |_, _, _, cx| {
                    cx.default_global::<PrFetchState>()
                        .ui_local
                        .replying_thread
                        .remove(&key);
                    cx.notify();
                }),
            ),
        )
        .child(
            components::secondary_button(("pr-thread-reply-send", idx), "Send reply").on_click(
                cx.listener(move |session, _, _, cx| {
                    let body = input_for_send.read(cx).text().to_owned();
                    reply_to_pr_thread(session, &thread, &head, body, cx);
                }),
            ),
        )
        .into_any_element()
}

fn render_thread(
    ctx: &PrContext<'_>,
    thread: &v1::ReviewThread,
    idx: usize,
    replying_to: Option<&str>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let thread_id = thread
        .r#ref
        .as_ref()
        .map(|r| r.id.clone())
        .unwrap_or_default();
    let loc = thread
        .quote
        .as_ref()
        .and_then(quote_location)
        .filter(|s| !s.is_empty())
        .or_else(|| (!thread_id.is_empty()).then(|| thread_id.clone()))
        .unwrap_or_else(|| "Review thread".to_owned());
    let (status, tone) = if thread.resolved {
        ("Resolved", Tone::Neutral)
    } else {
        ("Open", Tone::Warn)
    };
    let replying = !thread_id.is_empty() && replying_to == Some(thread_id.as_str());
    let pending = cx.try_global::<PrFetchState>().is_some_and(|state| {
        state
            .ui_local
            .pending_thread_ops
            .contains(&(ctx.env_id().to_owned(), thread_id.clone()))
    });

    let mut actions = row().flex_wrap().justify_end().gap(px(8.0));
    if let Some(chip) = format_thread_quote(thread, ctx.head()) {
        let quote_target = ctx.target.clone();
        actions = actions.child(
            components::ghost_button(("pr-thread-quote", idx), "Quote in chat").on_click(
                cx.listener(move |session, _, _, cx| {
                    let mission_id = quote_target.mission_id(session, cx);
                    session.append_quote_for_mission(&mission_id, &chip, cx);
                }),
            ),
        );
    }
    actions = actions
        .child(reply_toggle(ctx, idx, &thread_id, replying, cx))
        .child(resolve_button(thread, idx, &thread_id, pending, cx));

    let mut card = components::card()
        .id(("pr-thread-card", idx))
        .flex_none()
        .p(px(16.0))
        .gap(px(12.0))
        .child(
            row()
                .gap(px(12.0))
                .child(ctx.code(loc).min_w_0().truncate())
                .child(
                    ctx.meta(plural(thread.comment_count as usize, "comment", "comments"))
                        .flex_none(),
                )
                .child(div().flex_1())
                .child(components::tone_pill(status, tone)),
        );
    if replying {
        card = card.child(reply_row(ctx, thread, idx, &thread_id, cx));
    }
    card.child(actions).into_any_element()
}

pub(super) fn render_threads(
    ctx: &PrContext<'_>,
    threads: &[&v1::ReviewThread],
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let refresh = refresh_button(
        ctx,
        "pr-threads-refresh",
        PrCollectionKind::Threads,
        pr_threads_fingerprint,
        cx,
    );
    if threads.is_empty() {
        let loading = ctx.is_loading(PrCollectionKind::Threads, ctx.pr_id, cx);
        let (title, body) = match (ctx.pr, loading) {
            (None, _) => ("No PR selected", "Select a PR to see its review threads."),
            (_, true) => ("Loading review threads…", "This only takes a moment."),
            _ => (
                "No review threads",
                "Comments left on this PR's code show up here.",
            ),
        };
        return components::empty_state("message-square", title, body)
            .child(refresh)
            .into_any_element();
    }

    let summary = summarize_pr_threads(threads);
    let detail = ctx.meta(format!(
        "{} open · {} resolved",
        summary.open, summary.resolved
    ));
    let replying_to = cx.try_global::<PrFetchState>().and_then(|state| {
        state
            .ui_local
            .replying_thread
            .get(&(ctx.env_id().to_owned(), ctx.pr_id.to_owned()))
            .cloned()
    });
    let mut parts =
        vec![section_bar(ctx, "Review threads", Some(detail), Some(refresh)).into_any_element()];
    for (idx, thread) in threads.iter().enumerate() {
        parts.push(render_thread(ctx, thread, idx, replying_to.as_deref(), cx));
    }
    page("pr-threads-scroll", parts)
}
