use std::sync::Arc;
use std::time::Duration;

use akort_client::{InterestPhase, StoreSnapshot};
use gpui::{
    Context, Entity, IntoElement, ParentElement, Render, Styled, TestAppContext, Window, div, px,
    size,
};

use crate::views::sidebar::{ContentMemo, ProjectsModel, RailScroll, render_projects_section};
use akort_ui_session::session::DesktopSession;
use akort_ui_session::test_support::{shadow_session, test_session};

struct Host(Entity<DesktopSession>);

impl Render for Host {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = self.0.update(cx, |session, cx| {
            let model = ProjectsModel::of(session, None, false, &mut ContentMemo::default(), cx);
            let list = RailScroll::default().sync(&model.content, 0.0);
            render_projects_section(&model, list, None, false, 0.0, cx)
        });
        div().flex().flex_col().w(px(280.0)).h_full().child(body)
    }
}

#[gpui::test]
fn the_sidebar_says_so_only_when_a_list_was_cut_off(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    let (host, vcx) = cx.add_window_view(|_, _| Host(session.clone()));
    let mut vcx = vcx.clone();
    vcx.simulate_resize(size(px(1512.0), px(960.0)));
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("rail-lists-truncated").is_none());

    session.update(&mut vcx, |session, _| {
        let mut snapshot = (*session.snapshot).clone();
        Arc::make_mut(&mut snapshot.truncated_lists).insert("missions".to_owned(), 5_000);
        session.snapshot = Arc::new(snapshot);
    });
    host.update(&mut vcx, |_, cx| cx.notify());
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("rail-lists-truncated").is_some());
}

#[gpui::test]
fn a_failed_load_shows_one_notice_with_a_retry_until_it_recovers(cx: &mut TestAppContext) {
    let (rt, store, session) = shadow_session(cx);
    session.update(cx, |session, _| session.detach_store_feed());
    let (host, vcx) = cx.add_window_view(|_, _| Host(session.clone()));
    let mut vcx = vcx.clone();
    vcx.simulate_resize(size(px(1512.0), px(1400.0)));
    let show = |phase: InterestPhase, vcx: &mut gpui::VisualTestContext| {
        session.update(vcx, |session, _| {
            let mut snapshot = (*session.snapshot).clone();
            Arc::make_mut(&mut snapshot.interests)
                .iter_mut()
                .find(|interest| interest.interest_id == "environment")
                .expect("the environment interest")
                .phase = phase;
            session.snapshot = Arc::new(snapshot);
        });
        host.update(vcx, |_, cx| cx.notify());
        vcx.run_until_parked();
    };
    show(InterestPhase::Live, &mut vcx);
    assert!(vcx.debug_bounds("rail-load-failed").is_none());

    let reason = "missions are not served by this host ".repeat(40);
    show(InterestPhase::Failed(reason.into()), &mut vcx);
    let notice = vcx.debug_bounds("rail-load-failed").expect("a notice");
    assert!(notice.right() <= px(280.0), "{notice:?}");
    assert!(notice.size.height < px(200.0), "{notice:?}");

    let generation =
        |snapshot: &StoreSnapshot| snapshot.interest("environment").expect("open").generation;
    let before = generation(&store.snapshot());
    let retry = vcx.debug_bounds("rail-load-retry").expect("a retry");
    assert!(retry.right() <= px(280.0), "{retry:?}");
    vcx.simulate_click(retry.center(), Default::default());
    rt.block_on(async {
        let retried = store.wait_for(move |snapshot| generation(snapshot) > before);
        tokio::time::timeout(Duration::from_secs(10), retried)
            .await
            .expect("a new session in time")
            .expect("an open store");
    });

    show(InterestPhase::Loading, &mut vcx);
    assert!(vcx.debug_bounds("rail-load-failed").is_none());
}
