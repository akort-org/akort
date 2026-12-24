//! A window on the shadow host with the role rules the capture boards use, and what a search in it finds.

use std::sync::Arc;

use akort_client::{AkortStore, StoreSnapshot};
use akort_gpui::session::{DesktopSession, SettingsAnchor, SettingsPage};
use akort_gpui::text_input::is_any_text_input_focused;
use akort_gpui::views::settings::{SearchEntry, SearchGroup, search_index, search_settings};
use akort_gpui::views::shortcuts::register_keybindings;
use gpui::{Bounds, Context, Modifiers, Pixels, TestAppContext, px, size};

use crate::approvals_support::{Harness, analysis_scope, open_harness};
use super::counting_client::CountingClient;

pub struct Shell<'a> {
    pub h: Harness,
    cx: &'a mut TestAppContext,
}

pub fn leak(id: impl Into<String>) -> &'static str {
    Box::leak(id.into().into_boxed_str())
}

impl<'a> Shell<'a> {
    /// Settings on Accounts, with nothing searched yet.
    pub fn open(cx: &'a mut TestAppContext) -> Self {
        cx.update(register_keybindings);
        let mut shell = Self {
            h: open_harness(cx),
            cx,
        };
        shell.resize(1512.0, 960.0);
        shell.act(|s, cx| {
            s.apply_initial_view("settings-search").expect("the stem");
            s.settings_open = false;
            s.settings_query.clear();
            s.open_settings(SettingsPage::Accounts, cx);
        });
        shell
    }

    pub fn resize(&mut self, w: f32, h: f32) {
        self.h.vcx.simulate_resize(size(px(w), px(h)));
        self.h.vcx.run_until_parked();
    }

    /// Lets every request started so far answer.
    pub fn drive(&mut self) {
        for _ in 0..6 {
            self.h.drive_rt(self.cx);
            self.h.vcx.run_until_parked();
        }
    }

    pub fn act<T>(
        &mut self,
        f: impl FnOnce(&mut DesktopSession, &mut Context<DesktopSession>) -> T,
    ) -> T {
        let out = self.h.session.update(&mut self.h.vcx, f);
        self.h.vcx.run_until_parked();
        out
    }

    pub fn read<T>(&self, f: impl FnOnce(&DesktopSession) -> T) -> T {
        self.h.session.read_with(&self.h.vcx, |s, _| f(s))
    }

    pub fn edit(&mut self, edit: impl FnOnce(&mut StoreSnapshot)) {
        self.act(|s, cx| {
            edit(Arc::make_mut(&mut s.snapshot));
            cx.notify();
        });
    }

    pub fn show(&mut self, page: SettingsPage) {
        self.act(|s, cx| s.open_settings(page, cx));
        self.drive();
    }

    pub fn has(&mut self, id: impl Into<String>) -> bool {
        self.h.vcx.debug_bounds(leak(id)).is_some()
    }

    pub fn bounds(&mut self, id: impl Into<String>) -> Bounds<Pixels> {
        let id = leak(id);
        let bounds = self.h.vcx.debug_bounds(id);
        bounds.unwrap_or_else(|| panic!("{id} is on screen"))
    }

    pub fn click(&mut self, id: impl Into<String>) {
        let center = self.bounds(id).center();
        self.h.vcx.simulate_click(center, Modifiers::none());
        self.h.vcx.run_until_parked();
    }

    pub fn press(&mut self, keys: &str) {
        self.h.vcx.simulate_keystrokes(keys);
        self.h.vcx.run_until_parked();
    }

    pub fn type_text(&mut self, text: &str) {
        self.h.vcx.simulate_input(text);
        self.h.vcx.run_until_parked();
    }

    /// Types `text` into the empty search field and waits for the values it loads.
    pub fn search(&mut self, text: &str) {
        if !self.read(|s| s.settings_query.is_empty()) {
            self.press("escape");
        }
        if !self.typing() {
            self.press("/");
        }
        self.type_text(text);
        self.drive();
        assert_eq!(self.query(), text);
    }

    pub fn typing(&mut self) -> bool {
        self.h
            .vcx
            .update(|window, cx| is_any_text_input_focused(window, cx))
    }

    pub fn query(&self) -> String {
        self.read(|s| s.settings_query.clone())
    }

    pub fn page(&self) -> Option<SettingsPage> {
        self.read(|s| s.settings_open.then(|| s.settings_page.clone()))
    }

    pub fn anchor(&self) -> Option<SettingsAnchor> {
        self.read(|s| s.settings_anchor.clone())
    }

    pub fn index(&mut self) -> Vec<SearchEntry> {
        self.act(|s, cx| search_index(s, cx))
    }

    pub fn entry(&mut self, id: &str) -> SearchEntry {
        let index = self.index();
        let found = index.into_iter().find(|entry| entry.id == id);
        found.unwrap_or_else(|| panic!("{id} can be found"))
    }

    pub fn value(&mut self, id: &str) -> Option<String> {
        self.entry(id).value.map(|value| value.to_string())
    }

    pub fn found(&mut self, query: &str) -> Vec<(SearchGroup, Vec<SearchEntry>)> {
        self.act(|s, cx| search_settings(s, query, cx))
    }

    /// Ids of what `query` finds, in order.
    pub fn ids(&mut self, query: &str) -> Vec<String> {
        let entries = self.found(query).into_iter().flat_map(|(_, found)| found);
        entries.map(|entry| entry.id.to_string()).collect()
    }

    /// Id of the marked result on screen, from the row its Enter key is drawn in.
    pub fn marked(&mut self) -> String {
        let key = self.bounds("settings-result-marked").center();
        let query = self.query();
        let ids = self.ids(&query);
        ids.into_iter()
            .find(|id| {
                let row = self
                    .h
                    .vcx
                    .debug_bounds(leak(format!("settings-result-{id}")));
                row.is_some_and(|row| row.contains(&key))
            })
            .expect("a marked row")
    }

    /// Counts what the session asks the host from here on.
    pub fn count_requests(&mut self) -> Arc<CountingClient> {
        let counting = CountingClient::new(self.h.store.client());
        let store = AkortStore::new(counting.clone(), analysis_scope());
        self.act(|s, _| s.store = store);
        counting
    }
}
