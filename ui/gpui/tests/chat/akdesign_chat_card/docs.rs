//! A project doc shows designs as text: opening one never renders, stores or scopes anything.

use akort_client::v1;
use akort_gpui::layout::compute_layout;
use akort_gpui::session::DesktopSession;
use akort_gpui::views::agent_chat::design_card::{AkDesignCardCache, clear_design_card_cache};
use akort_gpui::views::docs::render_docs;
use gpui::{
    Context, Entity, IntoElement, Modifiers, ParentElement, Render, Styled, TestAppContext,
    VisualTestContext, Window, div, point, px, size,
};

use super::harness::{ChatBodyHost, boot};

const FENCES: &str = "```akdesign\nframe \"Hero\" { width: 320 }\n```\n\n```akd\nrect {}\n```";
const UNEVEN_TABLE: &str = "| ui/hero.akdesign | b |\n|---|---|---|\n| 1 | 2 | 3 |";
const SVG: &str = "```svg\n<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"10\" height=\"10\"><rect width=\"10\" height=\"10\"/></svg>\n```";

struct DocsHost(Entity<DesktopSession>);

impl Render for DocsHost {
    fn render(&mut self, _w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let layout = compute_layout(1440.0, 900.0, false, false);
        let docs = self.0.update(cx, |s, cx| render_docs(s, &layout, cx));
        div().size_full().child(docs)
    }
}

fn pump(rt: &tokio::runtime::Runtime, vcx: &mut VisualTestContext, host: &Entity<DocsHost>) {
    for _ in 0..20 {
        rt.block_on(async { tokio::task::yield_now().await });
        host.update(vcx, |_, cx| cx.notify());
        vcx.run_until_parked();
    }
}

#[gpui::test]
fn opening_a_doc_with_designs_sends_nothing_to_the_client(cx: &mut TestAppContext) {
    let (rt, session, store, client) = boot(cx);
    let body = format!("# Hero\n\n{FENCES}\n\n{UNEVEN_TABLE}\n\n{SVG}\n");
    let meta = v1::DocMeta {
        id: "doc-hero".into(),
        title: "Hero".into(),
        rel_path: ".akort/docs/hero.md".into(),
        ..Default::default()
    };
    client.state.docs.lock().push((meta, body.clone()));

    let (host, vcx) = cx.add_window_view(|_, _| DocsHost(session.clone()));
    let vcx: &mut VisualTestContext = vcx;
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    pump(&rt, vcx, &host);

    let was_read = || client.state.all_calls.lock().contains(&"docs_read");
    for y in (80..880).step_by(12) {
        vcx.simulate_click(point(px(150.0), px(y as f32)), Modifiers::default());
        rt.block_on(async { tokio::task::yield_now().await });
        if was_read() {
            break;
        }
    }
    assert!(was_read(), "the doc row opens the doc");
    client.state.all_calls.lock().clear();
    pump(&rt, vcx, &host);

    let calls: Vec<_> = client
        .state
        .all_calls
        .lock()
        .iter()
        .copied()
        .filter(|call| *call != "docs_index")
        .collect();
    assert_eq!(calls, Vec::<&str>::new());
    assert!(
        vcx.debug_bounds("akd-pill-fence-docs-doc-hero-1-0-.akdesign")
            .is_some(),
        "the design's source is on screen"
    );
    assert!(
        vcx.debug_bounds("akd-open-fence-docs-doc-hero-1-0")
            .is_none(),
        "a doc offers no way into a thread's canvas"
    );
    assert!(!vcx.read(|app| app.has_global::<AkDesignCardCache>()));

    let (_chat, chat_cx) = vcx.cx.add_window_view(|_, _| ChatBodyHost {
        session: session.clone(),
        target: None,
        message_key: "control".into(),
        body: format!("{FENCES}\n\n{UNEVEN_TABLE}"),
    });
    chat_cx.run_until_parked();
    assert_eq!(
        client.state.preview_reqs.lock().len(),
        3,
        "the same text in a conversation does render"
    );
    chat_cx.update(|_, cx| clear_design_card_cache(cx));
    store.close();
}
