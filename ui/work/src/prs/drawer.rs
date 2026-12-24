//! The diff of one hunk, with line selection for quoting into the chat.

use gpui::Div;

use super::ui::{PrContext, open_file, row};
use super::*;
use akort_ui_kit::components::Tone;

const GUTTER_W: f32 = 48.0;
const SIGN_W: f32 = 16.0;
const FILL_ALPHA: f32 = 0.55;

struct DiffSource {
    /// `(environment, pull request)` that owns the selection.
    key: (String, String),
    file_id: String,
    hunk_id: String,
}

fn select_line(source: &DiffSource, line: u32, extend: bool, cx: &mut Context<DesktopSession>) {
    let entry = cx
        .default_global::<PrFetchState>()
        .ui_local
        .drawer
        .entry(source.key.clone())
        .or_default();
    entry.file_id = Some(source.file_id.clone());
    entry.hunk_id = Some(source.hunk_id.clone());
    entry.line_range = Some(match entry.line_range.filter(|_| extend) {
        Some((start, end)) => (start.min(line), end.max(line)),
        None => (line, line),
    });
    cx.notify();
}

fn render_diff_line(
    ctx: &PrContext<'_>,
    source: &std::rc::Rc<DiffSource>,
    idx: usize,
    line: &ParsedDiffLine,
    selected: Option<(u32, u32)>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let number = line.new_line.or(line.old_line);
    let is_selected =
        number.is_some_and(|n| selected.is_some_and(|(s, e)| s > 0 && n >= s && n <= e));
    let (fill, sign) = match line.kind {
        DiffKind::Added => (
            theme::STATUS_POSITIVE.alpha(FILL_ALPHA),
            Tone::Positive.fg(),
        ),
        DiffKind::Removed => (theme::STATUS_RED.alpha(FILL_ALPHA), Tone::Danger.fg()),
        DiffKind::Context => (gpui::transparent_black(), theme::TERTIARY),
    };
    let edge = if is_selected {
        theme::PRIMARY.hsla()
    } else {
        gpui::transparent_black()
    };
    let cell = |color: Token| {
        div()
            .flex_none()
            .font_family(theme::FONT_MONO)
            .text_size(theme::type_px(theme::size::MONO_LOG, ctx.bump))
            .line_height(px(theme::size::MONO_LOG_LINE + ctx.bump))
            .text_color(color)
    };
    let mut el = div()
        .id(("pr-diff-line", idx))
        .flex()
        .flex_row()
        .flex_none()
        .items_start()
        .w_full()
        .border_l_2()
        .border_color(edge)
        .bg(if is_selected {
            theme::TINT.hsla()
        } else {
            fill
        })
        .child(
            cell(theme::DISABLED)
                .w(px(GUTTER_W))
                .pr(px(12.0))
                .text_right()
                .child(number.map(|n| n.to_string()).unwrap_or_default()),
        )
        .child(cell(sign).w(px(SIGN_W)).child(line.prefix.to_string()))
        .child(
            cell(theme::BODY)
                .flex_1()
                .min_w_0()
                .pr(px(12.0))
                .child(line.code.clone()),
        );
    if let Some(number) = number {
        let source = source.clone();
        el =
            el.cursor_pointer()
                .on_click(cx.listener(move |_, event: &gpui::ClickEvent, _, cx| {
                    select_line(&source, number, event.modifiers().shift, cx);
                }));
    }
    el.into_any_element()
}

/// Why there are no lines to show, if there aren't any.
fn diff_notice(
    ctx: &PrContext<'_>,
    file_id: &str,
    hunk: Option<&v1::Hunk>,
    state: Option<&HunkBodyState>,
    has_lines: bool,
    cx: &App,
) -> Option<String> {
    if hunk.is_none() {
        return Some(if ctx.is_loading(PrCollectionKind::Hunks, file_id, cx) {
            "Loading diff…".to_owned()
        } else {
            "No diff available for this file yet.".to_owned()
        });
    }
    match state {
        Some(HunkBodyState::Loading) | None => Some("Loading diff…".to_owned()),
        Some(HunkBodyState::Unavailable(reason)) => Some(reason.clone()),
        Some(HunkBodyState::Ready(_)) => {
            (!has_lines).then(|| "This part of the diff has no lines to show.".to_owned())
        }
    }
}

fn file_pills(
    ctx: &PrContext<'_>,
    changes: &[&v1::ChangedFile],
    active_file_id: &str,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let mut pills = row()
        .id("pr-drawer-files")
        .flex_none()
        .gap(px(6.0))
        .px(px(16.0))
        .py(px(8.0))
        .overflow_x_scroll();
    for (idx, file) in changes.iter().enumerate() {
        let label = file
            .path
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(&file.path)
            .to_owned();
        pills = pills.child(
            components::pill_chip(label, changed_file_id(file) == active_file_id)
                .id(("pr-drawer-file-pill", idx))
                .cursor_pointer()
                .on_click(open_file(ctx, file, None, cx)),
        );
    }
    pills.into_any_element()
}

fn hunk_pills(
    source: &DiffSource,
    hunks: &[&v1::Hunk],
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let mut pills = row()
        .id("pr-drawer-hunks")
        .flex_none()
        .gap(px(6.0))
        .px(px(16.0))
        .py(px(8.0))
        .overflow_x_scroll();
    for (idx, hunk) in hunks.iter().enumerate() {
        let hunk_id = hunk_id_of(hunk);
        let key = source.key.clone();
        let file_id = source.file_id.clone();
        pills = pills.child(
            components::pill_chip(format_hunk_range_header(hunk), hunk_id == source.hunk_id)
                .font_family(theme::FONT_MONO)
                .text_size(px(theme::size::MONO_COUNTER))
                .id(("pr-drawer-hunk-pill", idx))
                .cursor_pointer()
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.default_global::<PrFetchState>().ui_local.drawer.insert(
                        key.clone(),
                        PrDrawerSelection {
                            file_id: Some(file_id.clone()),
                            hunk_id: Some(hunk_id.clone()),
                            line_range: None,
                        },
                    );
                    cx.notify();
                })),
        );
    }
    pills.into_any_element()
}

fn quote_footer(
    ctx: &PrContext<'_>,
    quote: Option<(u32, u32, String)>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let label = match &quote {
        Some((start, end, _)) if *start > 0 && end > start => {
            format!("Lines {start}–{end} selected")
        }
        Some((start, _, _)) if *start > 0 => format!("Line {start} selected"),
        Some(_) => "Whole file selected".to_owned(),
        None => "Nothing to quote".to_owned(),
    };
    let button: AnyElement = match quote {
        Some((_, _, chip)) => {
            let quote_target = ctx.target.clone();
            components::primary_button("pr-quote-selection", "Quote in chat")
                .flex_none()
                .on_click(cx.listener(move |session, _, _, cx| {
                    let thread_id = quote_target.mission_id(session, cx);
                    session.append_quote_for_mission(&thread_id, &chip, cx);
                }))
                .into_any_element()
        }
        None => components::disabled_cta(
            "pr-quote-selection-disabled",
            "Quote in chat",
            "No live changed file selected",
        )
        .into_any_element(),
    };
    row()
        .flex_none()
        .gap(px(12.0))
        .px(px(16.0))
        .py(px(10.0))
        .border_t_1()
        .border_color(theme::HAIRLINE)
        .child(ctx.meta(label).flex_1().min_w_0().truncate())
        .child(button)
        .into_any_element()
}

/// What the drawer shows and its Close button, whether or not a file has loaded.
fn drawer_header(
    ctx: &PrContext<'_>,
    title: Div,
    range: Option<Div>,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let target = ctx.target.clone();
    let close = components::icon_button("pr-drawer-close", "x", false)
        .debug_selector(|| "pr-drawer-close".to_owned())
        .tooltip(components::text_tooltip("Close diff"))
        .on_click(cx.listener(move |session, _, _, cx| {
            target.update(session, cx, |v| {
                v.pr_diff_open = false;
                if v.pr_sub_tab == PrSubTab::Changes {
                    v.pr_sub_tab = PrSubTab::Overview;
                }
            });
        }));
    row()
        .flex_none()
        .gap(px(12.0))
        .pl(px(16.0))
        .pr(px(8.0))
        .py(px(8.0))
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(title)
        .children(range)
        .child(div().flex_1())
        .child(close)
}

/// The open drawer while its files load, or when the PR has none.
pub(super) fn render_empty_drawer(
    ctx: &PrContext<'_>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    components::card()
        .flex_1()
        .min_h_0()
        .child(drawer_header(ctx, ctx.meta("Changed files"), None, cx))
        .child(changes::render_no_changes(ctx, cx))
        .into_any_element()
}

pub(super) fn render_change_drawer(
    ctx: &PrContext<'_>,
    file: &v1::ChangedFile,
    changes: &[&v1::ChangedFile],
    show_file_pills: bool,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let env_id = ctx.env_id().to_owned();
    let file_id = changed_file_id(file);
    spawn_pr_collection_refresh(
        ctx.session,
        PrCollectionKind::Hunks,
        &file_id,
        &file_hunks_fingerprint(file),
        cx,
    );
    let hunks = ctx.session.pr_hunks(&file_id);
    let hunk = resolve_active_hunk(cx, &env_id, ctx.pr_id, &hunks);
    let state = hunk.map(|hunk| ensure_hunk_body_fetched(ctx.session, hunk, cx));
    let lines = match (hunk, &state) {
        (Some(hunk), Some(HunkBodyState::Ready(body))) => parse_hunk_diff_lines(hunk, body),
        _ => Vec::new(),
    };
    let quote = resolve_drawer_quote_chip(cx, &env_id, ctx.pr_id, file, hunk, &lines, ctx.head());
    let selected = quote.as_ref().map(|(start, end, _)| (*start, *end));
    let source = std::rc::Rc::new(DiffSource {
        key: (env_id, ctx.pr_id.to_owned()),
        file_id,
        hunk_id: hunk.map(hunk_id_of).unwrap_or_default(),
    });

    let mut diff = div().flex().flex_col().w_full();
    let notice = diff_notice(
        ctx,
        &source.file_id,
        hunk,
        state.as_ref(),
        !lines.is_empty(),
        cx,
    );
    if let Some(notice) = notice {
        diff = diff.child(ctx.meta(notice).px(px(16.0)).py(px(8.0)));
    }
    for (idx, line) in lines.iter().enumerate() {
        diff = diff.child(render_diff_line(ctx, &source, idx, line, selected, cx));
    }

    let mut card = components::card().flex_1().min_h_0().child(drawer_header(
        ctx,
        ctx.code(file.path.clone()).min_w_0().truncate(),
        hunk.map(|h| ctx.code_meta(format_hunk_range_header(h)).flex_none()),
        cx,
    ));
    if show_file_pills && changes.len() > 1 {
        card = card.child(file_pills(ctx, changes, &source.file_id, cx));
    }
    if hunks.len() > 1 {
        card = card.child(hunk_pills(&source, &hunks, cx));
    }
    card.child(
        div()
            .id("pr-drawer-diff-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .py(px(8.0))
            .child(diff),
    )
    .child(quote_footer(ctx, quote, cx))
    .into_any_element()
}
