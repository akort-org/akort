use std::sync::Arc;
use std::time::{Duration, Instant};

use akort_client::shadow::atlas::{
    AGENT_COORDINATOR, AGENT_EVENTS, AGENT_PR_WATCH, ENV_LOCAL, MISSION_LIVE, THREAD_COORDINATOR,
};
use akort_client::{AkortStore, BackendMode, DeviceScope, SendOptions, connect};
use akort_gpui::RootView;
use akort_gpui::session::{AgentPresentation, AgentTarget, DesktopSession, bootstrap_store};
use akort_gpui::v1;
use akort_gpui::v1::SendDeliveryMode as Mode;
use akort_gpui::views::agent_chat::{
    StagedComposerAttachment as Composer, citations, delivery, rich_text, selectable_text,
    stage_pasted_image,
};
use akort_gpui::views::overlays::{PaletteAction, activate_palette_action, build_palette_sections};
use akort_gpui::views::shortcuts::{QuoteSelection, register_keybindings};
use gpui::{
    AppContext as _, Context as GpuiContext, ElementId, Entity, Image, ImageFormat, IntoElement,
    MouseButton, ParentElement, Render, Styled, StyledText, TestAppContext, VisualTestContext,
    Window, div, point, px, size,
};

const PNG_1X1: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0,
    0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 240, 31, 0,
    5, 0, 1, 255, 137, 153, 61, 29, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

struct Harness {
    rt: Arc<tokio::runtime::Runtime>,
    session: Entity<DesktopSession>,
    _root: Entity<RootView>,
    vcx: VisualTestContext,
}

fn open_harness(cx: &mut TestAppContext) -> Harness {
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    );
    let (store, shadow, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let scope = DeviceScope {
            environment_id: ENV_LOCAL.into(),
            principal_id: "owner-test".into(),
            device_id: "desktop-local".into(),
        };
        let store = AkortStore::new(connected.client.clone(), scope);
        let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
        (store, connected.shadow, mission_id)
    });
    cx.update(register_keybindings);
    let session = cx
        .new(|cx| DesktopSession::new(rt.clone(), store, shadow, "shadow", mission_id, false, cx));
    let (root, vcx) = cx.add_window_view(|w, cx| RootView::new(session.clone(), w, cx));
    let vcx = vcx.clone();
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    vcx.run_until_parked();
    Harness {
        rt,
        session,
        _root: root,
        vcx,
    }
}

fn pump_until(h: &mut Harness, mut pred: impl FnMut(&DesktopSession) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        h.vcx.run_until_parked();
        if h.session.read_with(&h.vcx, |s, _| pred(s)) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for shadow");
        h.rt.block_on(async {
            for _ in 0..4 {
                tokio::task::yield_now().await;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        });
    }
}

fn find_text_item<'a>(
    s: &'a DesktopSession,
    tid: &str,
    text: &str,
) -> Option<&'a v1::TranscriptItem> {
    s.snapshot.transcript.values().find(|i| {
        i.thread_id == tid
            && matches!(i.body.as_ref(), Some(v1::transcript_item::Body::Text(seg)) if seg.text == text)
    })
}

fn count_markers(s: &DesktopSession, tid: &str) -> usize {
    s.snapshot
        .transcript
        .values()
        .filter(|i| {
            i.thread_id == tid
                && matches!(i.body.as_ref(), Some(v1::transcript_item::Body::Marker(n)) if akort_proto::is_context_cleared_marker(n))
        })
        .count()
}

fn pump_text(h: &mut Harness, tid: &str, text: &str) -> v1::TranscriptItem {
    pump_until(h, |s| find_text_item(s, tid, text).is_some());
    h.session.read_with(&h.vcx, |s, _| {
        find_text_item(s, tid, text).cloned().unwrap()
    })
}

fn markers(h: &Harness, tid: &str) -> usize {
    h.session.read_with(&h.vcx, |s, _| count_markers(s, tid))
}

fn set_mode(h: &mut Harness, tid: &str, mode: Mode, running: bool) -> Mode {
    h.vcx.update(|_, cx| {
        delivery::set_delivery_mode(tid, mode, cx);
        delivery::effective_delivery_mode(tid, running, cx)
    })
}

fn send_inline(h: &mut Harness, target: &AgentTarget, text: &str, steer: bool) {
    h.session.update(&mut h.vcx, |s, cx| {
        if steer {
            Composer::steer_for_target(s, target, text, cx);
        } else {
            Composer::submit_for_target(s, target, text, AgentPresentation::Inline, cx);
        }
    });
}

fn coord_target() -> AgentTarget {
    AgentTarget {
        mission_id: MISSION_LIVE.into(),
        agent_id: AGENT_COORDINATOR.into(),
        thread_id: THREAD_COORDINATOR.into(),
    }
}

fn open_inline(h: &mut Harness, agent_id: &str) -> AgentTarget {
    let target = h.session.update(&mut h.vcx, |s, cx| {
        assert!(s.open_agent_inline_by_id(agent_id, cx));
        s.inline_agent.clone().expect("inline agent target")
    });
    h.vcx.run_until_parked();
    target
}

fn set_draft(h: &mut Harness, tid: &str, text: &str) {
    h.session
        .update(&mut h.vcx, |s, cx| s.set_thread_draft(tid, text.into(), cx));
}

fn draft(h: &Harness, tid: &str) -> String {
    h.session.read_with(&h.vcx, |s, _| s.thread_draft(tid))
}

fn attach_quote(h: &mut Harness, tid: &str, src: &str, quoted: &str) {
    let c = v1::MessageCitation {
        source_item_id: src.into(),
        quoted_text: quoted.into(),
        comment: "Check this".into(),
        end_offset: quoted.len() as u32,
        ..Default::default()
    };
    h.vcx.update(|_, cx| {
        cx.default_global::<citations::ComposerCitationsState>()
            .attach_citation(tid, c);
    });
}

fn quote_texts(h: &mut Harness, tid: &str) -> Vec<String> {
    h.vcx.update(|_, cx| {
        cx.global::<citations::ComposerCitationsState>()
            .citations_for_thread(tid)
            .iter()
            .map(|c| c.quoted_text.clone())
            .collect()
    })
}

struct RichView {
    session: Entity<DesktopSession>,
    clicked: Arc<std::sync::Mutex<Vec<String>>>,
}

impl Render for RichView {
    fn render(&mut self, _: &mut Window, cx: &mut GpuiContext<Self>) -> impl IntoElement {
        let text = "See src/main.rs:12 now";
        let l0 = text.find("src/main.rs:12").unwrap();
        let cb = self.clicked.clone();
        let link_el = selectable_text::SelectableText::new(
            ElementId::Name("test-link-selectable".into()),
            "t-rich",
            "item-link",
            "item-link:p:0",
            StyledText::new(text),
            text,
        )
        .with_links(
            vec![(l0..l0 + 14, "src/main.rs:12".into())],
            move |r, _, _| {
                cb.lock().unwrap().push(r.to_owned());
            },
        );
        let md = "Check Cargo.toml:1 here.\n\n```rust\nlet x = 42;\n```\n\n```diff\n+let y = 7;\n-let y = 6;\n```\n\n| Col | Val |\n| --- | --- |\n| one | two |";
        let body = self.session.update(cx, |s, cx| {
            let color = akort_gpui::theme::BODY;
            rich_text::render_selectable_assistant_body_for_window(
                s,
                "rich-msg",
                "t-rich",
                "item-rich",
                md,
                color,
                0.0,
                None,
                cx,
            )
        });
        let row = div()
            .w(px(320.0))
            .h(px(28.0))
            .text_size(px(14.0))
            .child(link_el);
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(row)
            .child(body)
    }
}

#[gpui::test]
fn highlight_quote_to_citation_strip_send_and_jump_flow(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let target = open_inline(&mut h, AGENT_PR_WATCH);
    let src_id = h.session.read_with(&h.vcx, |s, _| {
        s.snapshot
            .transcript
            .values()
            .find(|i| i.thread_id == target.thread_id)
            .and_then(|i| i.r#ref.as_ref())
            .map_or_else(|| "ti-assistant-seed".to_owned(), |r| r.id.clone())
    });
    let full = "Prefix text before quoted insight and trailing context.";
    let q0 = full.find("quoted insight").unwrap();
    h.vcx.update(|_, cx| {
        cx.default_global::<selectable_text::AssistantSelectionState>()
            .active = Some(selectable_text::ActiveAssistantSelection {
            thread_id: target.thread_id.clone(),
            source_item_id: src_id.clone(),
            block_id: "p-0".into(),
            full_text: full.into(),
            anchor_offset: q0,
            head_offset: q0 + "quoted insight".len(),
            dragging: false,
        });
    });
    h.vcx.run_until_parked();
    assert!(
        h.vcx
            .update(|_, cx| selectable_text::copy_active_selection(cx))
    );
    assert_eq!(
        h.vcx
            .read_from_clipboard()
            .and_then(|c| c.text())
            .as_deref(),
        Some("quoted insight")
    );

    h.vcx.dispatch_action(QuoteSelection);
    h.vcx.run_until_parked();
    h.vcx.update(|_, cx| {
        assert!(
            cx.global::<selectable_text::AssistantSelectionState>()
                .active
                .is_none()
        );
        let st = cx.global_mut::<citations::ComposerCitationsState>();
        let list = st.citations_for_thread(&target.thread_id);
        assert_eq!(list.len(), 1);
        assert_eq!(
            (&list[0].id, &list[0].quoted_text, &list[0].source_item_id),
            (
                &"assistant-quote-1".into(),
                &"quoted insight".into(),
                &src_id
            )
        );
        let note = "Please explain this edge case";
        assert!(st.set_comment(&target.thread_id, "assistant-quote-1", note.into()));
        if let Some(input) = st.citations_for_thread(&target.thread_id)[0]
            .comment_input
            .clone()
        {
            input.update(cx, |ti, cx| ti.set_text(note, cx));
        }
        assert!(citations::render_composer_citation_strip_for_app(&target.thread_id, cx).is_some());
    });

    let sent = "Following up on [assistant-quote-1]";
    send_inline(&mut h, &target, sent, false);
    let item = pump_text(&mut h, &target.thread_id, sent);
    let c0 = &item.citations[0];
    assert_eq!(
        (
            item.citations.len(),
            c0.id.as_str(),
            c0.quoted_text.as_str(),
            c0.comment.as_str()
        ),
        (
            1,
            "assistant-quote-1",
            "quoted insight",
            "Please explain this edge case"
        )
    );
    assert!(quote_texts(&mut h, &target.thread_id).is_empty());
    h.vcx.update(|w, cx| {
        let ui = cx.default_global::<citations::TranscriptCitationUiState>();
        let sent_id = item.r#ref.as_ref().map_or("", |r| r.id.as_str());
        assert!(!ui.is_expanded(sent_id, "assistant-quote-1"));
        ui.toggle_expanded(sent_id, "assistant-quote-1");
        assert!(ui.is_expanded(sent_id, "assistant-quote-1"));
        ui.request_jump(&target.thread_id, &src_id);
        assert!(ui.is_highlighted(&target.thread_id, &src_id));
        w.refresh();
    });
    h.vcx.run_until_parked();
    h.vcx.update(|_, cx| {
        let ui = cx.global_mut::<citations::TranscriptCitationUiState>();
        assert!(
            ui.take_pending_jump(&target.thread_id).is_none()
                && ui.is_highlighted(&target.thread_id, &src_id)
        );
    });
}

#[gpui::test]
fn running_turn_delivery_mode_pills_dispatch_and_clear_steer_rejection(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let target = open_inline(&mut h, AGENT_EVENTS);
    assert!(
        h.session
            .read_with(&h.vcx, |s, _| s.is_thread_running(&target.thread_id))
    );
    h.vcx.update(|_, cx| {
        assert_eq!(
            delivery::effective_delivery_mode(&target.thread_id, true, cx),
            v1::SendDeliveryMode::Queue
        );
        let pills = |running| {
            delivery::render_delivery_mode_pills(
                &target.thread_id,
                running,
                Mode::Queue,
                true,
                |_, _, _| {},
            )
        };
        assert!(pills(true).is_some() && pills(false).is_none());
    });
    assert_eq!(
        set_mode(&mut h, &target.thread_id, Mode::Steer, true),
        Mode::Steer
    );

    let markers_before = markers(&h, &target.thread_id);
    set_draft(&mut h, &target.thread_id, "/clear fresh attempt");
    send_inline(&mut h, &target, "/clear fresh attempt", false);
    h.vcx.run_until_parked();
    h.session.read_with(&h.vcx, |s, _| {
        assert!(
            s.toasts
                .iter()
                .any(|t| t.title.contains("Cannot combine /clear with Steer"))
        );
    });
    assert_eq!(draft(&h, &target.thread_id), "/clear fresh attempt");
    assert_eq!(markers(&h, &target.thread_id), markers_before);

    send_inline(&mut h, &target, "Steer toward replay coverage", false);
    pump_text(&mut h, &target.thread_id, "Steer toward replay coverage");

    assert_eq!(
        set_mode(&mut h, &target.thread_id, Mode::Queue, true),
        Mode::Queue
    );
    let q0 = h.session.read_with(&h.vcx, |s, _| {
        s.snapshot.queue_view(&target.thread_id).len()
    });
    send_inline(&mut h, &target, "Queued follow-up after steer", false);
    pump_until(&mut h, |s| {
        s.snapshot.queue_view(&target.thread_id).len() > q0
    });

    assert_eq!(
        set_mode(&mut h, &target.thread_id, Mode::Restart, true),
        Mode::Restart
    );
    send_inline(&mut h, &target, "/clear Restart with clean context", false);
    pump_until(&mut h, |s| {
        count_markers(s, &target.thread_id) > markers_before
            && find_text_item(s, &target.thread_id, "Restart with clean context").is_some()
    });
}

#[gpui::test]
fn slash_clear_parsing_popup_and_context_cleared_marker(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    assert_eq!(
        delivery::parse_slash_command("/clear"),
        Some(delivery::ComposerSlashCommand::ClearOnly)
    );
    assert_eq!(
        delivery::parse_slash_command(" /clear start fresh "),
        Some(delivery::ComposerSlashCommand::SendFresh {
            body: "start fresh".into()
        })
    );
    assert!(delivery::parse_slash_command("/clearance").is_none());
    assert!(
        delivery::should_show_slash_popup("/cl", false)
            && !delivery::should_show_slash_popup("/cl", true)
            && !delivery::should_show_slash_popup("/clear next", false)
    );
    h.vcx.update(|_, cx| {
        assert!(delivery::render_slash_command_popup("/cl", false, |_, _, _| {}, cx).is_some());
        assert!(delivery::render_slash_command_popup("/cl", true, |_, _, _| {}, cx).is_none());
    });
    let target = coord_target();
    let before = markers(&h, THREAD_COORDINATOR);
    set_draft(&mut h, THREAD_COORDINATOR, "/clear");
    send_inline(&mut h, &target, "/clear", false);
    pump_until(&mut h, |s| count_markers(s, THREAD_COORDINATOR) > before);
    assert!(draft(&h, THREAD_COORDINATOR).is_empty());
    h.session.read_with(&h.vcx, |s, _| {
        let marker = s
            .snapshot
            .transcript
            .values()
            .find_map(|i| match i.body.as_ref() {
                Some(v1::transcript_item::Body::Marker(n))
                    if i.thread_id == THREAD_COORDINATOR
                        && akort_proto::is_context_cleared_marker(n) =>
                {
                    Some(n)
                }
                _ => None,
            })
            .expect("ContextCleared marker emitted");
        assert!(
            marker
                .marker_id
                .starts_with(akort_proto::CONTEXT_CLEARED_MARKER_PREFIX)
        );
        let _ = delivery::render_context_cleared_divider(marker);
    });
}

#[gpui::test]
fn regenerate_title_and_clear_context_via_session_and_command_palette(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    h.session.read_with(&h.vcx, |s, _| {
        let (sections, _) = build_palette_sections(s);
        let cmds = &sections
            .iter()
            .find(|(hdr, _, _)| hdr == "COMMANDS")
            .unwrap()
            .1;
        assert!(
            cmds.iter().any(|e| e.title == "Regenerate title"
                && e.action == PaletteAction::RegenerateMissionTitle)
        );
        assert!(
            cmds.iter()
                .any(|e| e.title == "Clear context" && e.action == PaletteAction::ClearContext)
        );
        for (_, entries, _) in &sections {
            for e in entries {
                assert!(
                    !e.title.to_ascii_lowercase().contains("mission")
                        && !e.breadcrumb.to_ascii_lowercase().contains("mission")
                );
            }
        }
    });
    let before = markers(&h, THREAD_COORDINATOR);
    h.session.update(&mut h.vcx, |s, cx| {
        activate_palette_action(s, PaletteAction::ClearContext, cx)
    });
    pump_until(&mut h, |s| count_markers(s, THREAD_COORDINATOR) > before);

    let prompt = "Fix websocket reconnect backoff under packet loss";
    h.session.update(&mut h.vcx, |s, cx| {
        let opts = SendOptions {
            delivery_mode: Some(Mode::Restart),
            ..Default::default()
        };
        s.send_message_with_ux(THREAD_COORDINATOR.into(), prompt.into(), opts, cx);
    });
    pump_text(&mut h, THREAD_COORDINATOR, prompt);
    h.session.update(&mut h.vcx, |s, cx| {
        s.rename_mission(MISSION_LIVE.into(), "Manual custom title".into(), cx)
    });
    pump_until(&mut h, |s| {
        s.snapshot
            .missions
            .get(MISSION_LIVE)
            .is_some_and(|m| m.title == "Manual custom title" && m.title_locked_by_user)
    });

    let rev = |s: &DesktopSession| {
        s.snapshot.missions[MISSION_LIVE]
            .r#ref
            .as_ref()
            .map_or(0, |r| r.revision)
    };
    let rev0 = h.session.read_with(&h.vcx, |s, _| rev(s));
    h.session.update(&mut h.vcx, |s, cx| {
        activate_palette_action(s, PaletteAction::RegenerateMissionTitle, cx)
    });
    pump_until(&mut h, |s| {
        let m = &s.snapshot.missions[MISSION_LIVE];
        !m.title_locked_by_user && m.last_title_regeneration_at_ms > 0 && rev(s) > rev0
    });
    let rev1 = h.session.read_with(&h.vcx, |s, _| {
        assert_ne!(
            s.snapshot.missions[MISSION_LIVE].title,
            "Manual custom title"
        );
        rev(s)
    });
    h.session.update(&mut h.vcx, |s, cx| {
        s.regenerate_mission_title(MISSION_LIVE.into(), cx)
    });
    pump_until(&mut h, |s| rev(s) > rev1);
}

#[gpui::test]
fn idle_auto_delivery_and_atomic_draft_citation_clearing(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let idle = open_inline(&mut h, AGENT_PR_WATCH);
    assert!(
        !h.session
            .read_with(&h.vcx, |s, _| s.is_thread_running(&idle.thread_id))
    );
    for mode in [Mode::Queue, Mode::Steer, Mode::Restart] {
        assert_eq!(set_mode(&mut h, &idle.thread_id, mode, false), Mode::Auto);
    }

    attach_quote(&mut h, &idle.thread_id, "m-idle", "idle quote");
    set_draft(&mut h, &idle.thread_id, "Steer while idle");
    send_inline(&mut h, &idle, "Steer while idle", true);
    pump_until(&mut h, |s| s.last_error.is_some());
    assert_eq!(draft(&h, &idle.thread_id), "Steer while idle");
    assert_eq!(quote_texts(&mut h, &idle.thread_id), ["idle quote"]);

    let running = open_inline(&mut h, AGENT_EVENTS);
    set_mode(&mut h, &running.thread_id, Mode::Queue, true);
    attach_quote(&mut h, &running.thread_id, "m-run", "running quote");
    h.session.update(&mut h.vcx, |s, _| s.last_error = None);
    set_draft(&mut h, &running.thread_id, "/clear");
    send_inline(&mut h, &running, "/clear", false);
    pump_until(&mut h, |s| s.last_error.is_some());
    assert_eq!(draft(&h, &running.thread_id), "/clear");
    assert_eq!(quote_texts(&mut h, &running.thread_id), ["running quote"]);

    set_draft(&mut h, &idle.thread_id, "First accepted body");
    send_inline(&mut h, &idle, "First accepted body", false);
    set_draft(&mut h, &idle.thread_id, "Intervening user edit");
    attach_quote(&mut h, &idle.thread_id, "m-new", "new quote");
    pump_text(&mut h, &idle.thread_id, "First accepted body");
    assert_eq!(draft(&h, &idle.thread_id), "Intervening user edit");
    assert_eq!(quote_texts(&mut h, &idle.thread_id), ["new quote"]);
}

#[gpui::test]
fn selectable_text_links_rich_blocks_coordinator_and_steer_citations(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let clicked = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let (_view, vcx) = cx.add_window_view({
        let (session, clicked) = (h.session.clone(), clicked.clone());
        move |_, _| RichView { session, clicked }
    });
    vcx.simulate_resize(size(px(800.0), px(600.0)));
    vcx.run_until_parked();
    let (p_link, p0, p1) = (
        point(px(100.0), px(10.0)),
        point(px(4.0), px(10.0)),
        point(px(140.0), px(10.0)),
    );
    vcx.simulate_click(p_link, Default::default());
    vcx.run_until_parked();
    assert_eq!(clicked.lock().unwrap().as_slice(), ["src/main.rs:12"]);
    vcx.update(|_, cx| {
        assert!(
            cx.global::<selectable_text::AssistantSelectionState>()
                .active
                .is_none()
        )
    });
    vcx.simulate_mouse_down(p0, MouseButton::Left, Default::default());
    vcx.simulate_mouse_move(p1, Some(MouseButton::Left), Default::default());
    vcx.simulate_mouse_up(p1, MouseButton::Left, Default::default());
    vcx.run_until_parked();
    assert_eq!(clicked.lock().unwrap().len(), 1);
    vcx.update(|_, cx| {
        assert!(
            cx.global::<selectable_text::AssistantSelectionState>()
                .selected_text()
                .is_some()
        )
    });

    let running = open_inline(&mut h, AGENT_EVENTS);
    attach_quote(&mut h, &running.thread_id, "m-ev", "steer quote");
    set_draft(&mut h, &running.thread_id, "/clear steer attempt");
    send_inline(&mut h, &running, "/clear steer attempt", true);
    h.vcx.run_until_parked();
    h.session.read_with(&h.vcx, |s, _| {
        assert!(
            s.toasts
                .iter()
                .any(|t| t.title.contains("Cannot combine /clear with Steer"))
        );
    });
    assert_eq!(draft(&h, &running.thread_id), "/clear steer attempt");
    set_draft(&mut h, &running.thread_id, "Steer with citation");
    send_inline(&mut h, &running, "Steer with citation", true);
    let steered = pump_text(&mut h, &running.thread_id, "Steer with citation");
    assert_eq!(draft(&h, &running.thread_id), "");
    assert_eq!(
        (
            steered.citations.len(),
            steered.citations[0].quoted_text.as_str()
        ),
        (1, "steer quote")
    );

    attach_quote(&mut h, THREAD_COORDINATOR, "m-coord", "coord quote");
    let q0 = h.session.read_with(&h.vcx, |s, _| {
        s.snapshot.queue_view(THREAD_COORDINATOR).len()
    });
    h.vcx.update(|w, cx| {
        akort_gpui::views::coordinator::coordinator_composer_focus_handle(cx).focus(w, cx);
        w.refresh();
    });
    h.vcx.run_until_parked();
    h.vcx.simulate_input("Coordinator msg with quote");
    h.vcx.simulate_keystrokes("enter");
    pump_until(&mut h, |s| {
        s.snapshot.queue_view(THREAD_COORDINATOR).len() > q0
            || find_text_item(s, THREAD_COORDINATOR, "Coordinator msg with quote").is_some()
    });
    assert!(quote_texts(&mut h, THREAD_COORDINATOR).is_empty());
}

#[gpui::test]
fn restart_and_steer_toggle_dispatches_steer_or_restart(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let (running, idle) = (
        open_inline(&mut h, AGENT_EVENTS),
        open_inline(&mut h, AGENT_PR_WATCH),
    );
    let (rt, it) = (&running.thread_id, &idle.thread_id);
    let mode = |h: &Harness| h.session.read_with(&h.vcx, |s, _| s.steer_delivery_mode());

    assert_eq!(mode(&h), Mode::Steer);
    send_inline(&mut h, &running, "/clear native steer blocked", true);
    h.vcx.run_until_parked();
    assert!(h.session.read_with(&h.vcx, |s, _| {
        s.toasts
            .iter()
            .any(|t| t.title.contains("Cannot combine /clear with Steer"))
    }));
    send_inline(&mut h, &running, "Live steer 1", true);
    let turn0 = pump_text(&mut h, rt, "Live steer 1").turn_id;
    send_inline(&mut h, &running, "Live steer 2", true);
    assert_eq!(pump_text(&mut h, rt, "Live steer 2").turn_id, turn0);
    h.session.update(&mut h.vcx, |s, _| s.last_error = None);
    send_inline(&mut h, &idle, "Idle live steer fails", true);
    pump_until(&mut h, |s| s.last_error.is_some());

    h.session.update(&mut h.vcx, |s, cx| {
        s.composer_steer_native = false;
        s.last_error = None;
        cx.notify();
    });
    assert_eq!(mode(&h), Mode::Restart);
    let m0 = markers(&h, rt);
    send_inline(&mut h, &running, "/clear Restart steer fresh", true);
    let restarted = pump_text(&mut h, rt, "Restart steer fresh");
    assert!(markers(&h, rt) > m0 && restarted.turn_id != turn0);

    let (coord, cm0) = (coord_target(), markers(&h, THREAD_COORDINATOR));
    send_inline(&mut h, &coord, "/clear Coordinator restart steer", true);
    pump_text(&mut h, THREAD_COORDINATOR, "Coordinator restart steer");
    assert!(markers(&h, THREAD_COORDINATOR) > cm0);
    send_inline(&mut h, &idle, "Idle restart steer succeeds", true);
    pump_text(&mut h, it, "Idle restart steer succeeds");
}

#[gpui::test]
fn in_flight_attachment_and_comment_edits_preserve_citations(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let target = open_inline(&mut h, AGENT_PR_WATCH);
    let tid = &target.thread_id;
    h.vcx.update(|_, cx| {
        let png = Image::from_bytes(ImageFormat::Png, PNG_1X1.to_vec());
        stage_pasted_image(tid, &png, cx).expect("stage png");
    });
    attach_quote(&mut h, tid, "m-1", "before upload");
    send_inline(&mut h, &target, "Attachment msg", false);
    h.vcx.run_until_parked();
    attach_quote(&mut h, tid, "m-2", "added during upload");
    let sent = pump_text(&mut h, tid, "Attachment msg");
    assert!(sent.citations.len() == 1 && sent.citations[0].quoted_text == "before upload");
    assert_eq!(quote_texts(&mut h, tid), ["added during upload"]);

    set_mode(&mut h, tid, Mode::Restart, true);
    h.vcx.update(|_, cx| {
        assert!(citations::render_composer_citation_strip_for_app(tid, cx).is_some())
    });
    send_inline(&mut h, &target, "Message with edited quote", false);
    let live_input = h.vcx.update(|_, cx| {
        let st = cx.global::<citations::ComposerCitationsState>();
        let ti = st.citations_for_thread(tid)[0]
            .comment_input
            .clone()
            .unwrap();
        ti.update(cx, |ti, cx| ti.set_text("edited while in flight", cx));
        ti
    });
    let sent2 = pump_text(&mut h, tid, "Message with edited quote");
    assert!(sent2.citations.len() == 1 && sent2.citations[0].comment == "Check this");
    assert_eq!(quote_texts(&mut h, tid), ["added during upload"]);
    assert_eq!(
        live_input.read_with(&h.vcx, |ti, _| ti.text().to_owned()),
        "edited while in flight"
    );
}

#[gpui::test]
fn armed_steer_makes_send_steer_the_running_turn(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let target = open_inline(&mut h, AGENT_EVENTS);
    let tid = &target.thread_id;
    send_inline(&mut h, &target, "First steer", true);
    let turn = pump_text(&mut h, tid, "First steer").turn_id;

    h.session
        .update(&mut h.vcx, |s, _| s.inline_steer_armed = true);
    send_inline(&mut h, &target, "Armed send", false);
    assert_eq!(pump_text(&mut h, tid, "Armed send").turn_id, turn);
    assert!(!h.session.read_with(&h.vcx, |s, _| s.inline_steer_armed));

    let queued = |h: &Harness| {
        h.session
            .read_with(&h.vcx, |s, _| s.snapshot.queue_view(tid).len())
    };
    let before = queued(&h);
    send_inline(&mut h, &target, "Queued by default", false);
    pump_until(&mut h, |s| s.snapshot.queue_view(tid).len() > before);
}

#[gpui::test]
fn steer_mode_refuses_attachments_from_send_and_shortcut(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let target = open_inline(&mut h, AGENT_EVENTS);
    h.vcx.update(|_, cx| {
        let png = Image::from_bytes(ImageFormat::Png, PNG_1X1.to_vec());
        stage_pasted_image(&target.thread_id, &png, cx).expect("stage png");
    });
    set_mode(&mut h, &target.thread_id, Mode::Steer, true);
    send_inline(&mut h, &target, "Steer with image", false);
    h.vcx.run_until_parked();
    h.session.read_with(&h.vcx, |s, _| {
        assert!(
            s.toasts
                .iter()
                .any(|t| t.title.contains("Steer doesn't support attachments"))
        );
        assert!(find_text_item(s, &target.thread_id, "Steer with image").is_none());
    });
}

#[gpui::test]
fn code_quote_markers_leave_the_input_but_are_sent(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let marker = "[quote src/tx.rs:84-112 @ deadbeef]";
    set_draft(&mut h, THREAD_COORDINATOR, marker);
    h.vcx.run_until_parked();
    h.vcx.update(|w, cx| {
        akort_gpui::views::coordinator::coordinator_composer_focus_handle(cx).focus(w, cx);
        w.refresh();
    });
    h.vcx.run_until_parked();
    h.vcx.simulate_input("Check this");
    let full = format!("Check this {marker}");
    assert_eq!(draft(&h, THREAD_COORDINATOR), full);
    h.vcx.simulate_keystrokes("enter");
    pump_until(&mut h, |s| {
        find_text_item(s, THREAD_COORDINATOR, &full).is_some()
            || s.snapshot
                .queue_view(THREAD_COORDINATOR)
                .iter()
                .any(|q| q.text.as_deref() == Some(full.as_str()))
    });
    pump_until(&mut h, |s| s.thread_draft(THREAD_COORDINATOR).is_empty());
}
