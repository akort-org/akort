//! An open diff can always be closed, also while the PR's files are still loading.

mod home_support;

use std::sync::Arc;

use akort_gpui::session::{PanelTab, PrSubTab};
use gpui::TestAppContext;
use home_support::*;

#[gpui::test]
fn the_diff_keeps_its_close_button_without_files(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_home(cx, true, |_| {});
    session.update(&mut vcx, |s, cx| s.set_tab(PanelTab::Prs, cx));
    settle(&session, &mut vcx, |s| {
        !s.pr_changes(&s.selected_pr_id).is_empty()
    });
    for sub_tab in [PrSubTab::Overview, PrSubTab::Changes] {
        for has_files in [true, false] {
            session.update(&mut vcx, |s, cx| {
                s.pr_sub_tab = sub_tab;
                s.pr_diff_open = true;
                if !has_files {
                    Arc::make_mut(&mut s.snapshot).pr_changes = Default::default();
                }
                cx.notify();
            });
            vcx.run_until_parked();
            click(&mut vcx, "pr-drawer-close");
            session.update(&mut vcx, |s, _| {
                assert!(!s.pr_diff_open);
                assert_eq!(s.pr_sub_tab, PrSubTab::Overview);
                s.snapshot = s.store.snapshot();
            });
        }
    }
}
