//! What Settings search can find, built from live values each time it is searched.

use gpui::{Context, SharedString};

use super::search_match::{Query, Texts};
use super::{search_pages, search_routing};
use crate::session::{DesktopSession, SettingsAnchor, SettingsPage};
use crate::views::routing::UsageBy;

/// Groups of results, in the order they are listed when nothing matches better.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SearchGroup {
    Accounts,
    Models,
    App,
    Keyboard,
    Tools,
    Machines,
    Projects,
    Elsewhere,
}

impl SearchGroup {
    pub const ALL: [Self; 8] = [
        Self::Accounts,
        Self::Models,
        Self::App,
        Self::Keyboard,
        Self::Tools,
        Self::Machines,
        Self::Projects,
        Self::Elsewhere,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Accounts => "ACCOUNTS",
            Self::Models => "MODELS",
            Self::App => "APP",
            Self::Keyboard => "KEYBOARD",
            Self::Tools => "TOOLS",
            Self::Machines => "MACHINES",
            Self::Projects => "PROJECTS",
            Self::Elsewhere => "ELSEWHERE",
        }
    }
}

/// What opening a result does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchTarget {
    Setting {
        page: SettingsPage,
        anchor: Option<SettingsAnchor>,
        /// Key of the closed row the setting is in, where the page does not open it for the anchor.
        expand: Option<&'static str>,
    },
    Usage(UsageBy),
    SwitchModel,
    NewThread,
    Docs,
    Schedules,
    Import,
}

/// A setting that exists once per role or model.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Repeated {
    setting: &'static str,
    /// Off or without effect: left out while another one is in use, unless the search names it.
    idle: bool,
    /// The role and model that tell it apart.
    names: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchEntry {
    /// The same for the same setting, whatever its value.
    pub id: SharedString,
    pub group: SearchGroup,
    pub title: SharedString,
    pub location: SharedString,
    /// As its page shows it; `None` when it has none or it is not known.
    pub value: Option<SharedString>,
    pub keys: Vec<SharedString>,
    pub target: SearchTarget,
    synonyms: SharedString,
    urgent: bool,
    /// The value is a time that runs down.
    pub(super) counts_down: bool,
    repeated: Option<Repeated>,
}

impl SearchEntry {
    pub(super) fn new(
        group: SearchGroup,
        id: impl Into<SharedString>,
        title: impl Into<SharedString>,
        location: impl Into<SharedString>,
        target: SearchTarget,
    ) -> Self {
        Self {
            id: id.into(),
            group,
            title: title.into(),
            location: location.into(),
            value: None,
            keys: Vec::new(),
            target,
            synonyms: SharedString::default(),
            urgent: false,
            counts_down: false,
            repeated: None,
        }
    }

    pub(super) fn value(mut self, value: impl Into<SharedString>) -> Self {
        self.value = Some(value.into());
        self
    }

    pub(super) fn known_value(mut self, value: Option<impl Into<SharedString>>) -> Self {
        self.value = value.map(Into::into);
        self
    }

    /// Other words people search it by.
    pub(super) fn synonyms(mut self, synonyms: impl Into<SharedString>) -> Self {
        self.synonyms = synonyms.into();
        self
    }

    pub(super) fn keys(mut self, keys: Vec<SharedString>) -> Self {
        self.keys = keys;
        self
    }

    pub(super) fn urgent(mut self, urgent: bool, counts_down: bool) -> Self {
        self.urgent = urgent;
        self.counts_down = counts_down;
        self
    }

    pub(super) fn repeated(mut self, setting: &'static str, names: String, idle: bool) -> Self {
        self.repeated = Some(Repeated {
            setting,
            idle,
            names,
        });
        self
    }

    fn score(&self, query: &Query) -> Option<u32> {
        query.score(Texts {
            title: &self.title,
            location: &self.location,
            synonyms: &self.synonyms,
            urgent: self.urgent,
        })
    }
}

impl SearchTarget {
    pub(super) fn page(page: SettingsPage) -> Self {
        Self::Setting {
            page,
            anchor: None,
            expand: None,
        }
    }

    pub(super) fn at(page: SettingsPage, anchor: SettingsAnchor) -> Self {
        Self::Setting {
            page,
            anchor: Some(anchor),
            expand: None,
        }
    }

    pub(super) fn section(page: SettingsPage, id: &'static str) -> Self {
        Self::at(page, SettingsAnchor::Section(id))
    }

    /// As [`Self::section`], opening the row `key` too.
    pub(super) fn inside(page: SettingsPage, id: &'static str, key: &'static str) -> Self {
        Self::Setting {
            page,
            anchor: Some(SettingsAnchor::Section(id)),
            expand: Some(key),
        }
    }
}

/// Everything that can be found now.
pub fn search_index(
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> Vec<SearchEntry> {
    let mut entries = Vec::new();
    search_routing::accounts(session, &mut entries, cx);
    search_routing::models(session, &mut entries, cx);
    search_pages::app(session, &mut entries, cx);
    search_pages::keyboard(&mut entries);
    search_pages::tools(session, &mut entries, cx);
    search_pages::machines(session, &mut entries, cx);
    search_pages::projects(session, &mut entries, cx);
    search_pages::elsewhere(session, &mut entries);
    entries
}

/// What `raw` finds, best group first and best match first in each.
pub fn search_settings(
    session: &DesktopSession,
    raw: &str,
    cx: &mut Context<DesktopSession>,
) -> Vec<(SearchGroup, Vec<SearchEntry>)> {
    Query::parse(raw).map_or_else(Vec::new, |query| rank(search_index(session, cx), &query))
}

fn rank(entries: Vec<SearchEntry>, query: &Query) -> Vec<(SearchGroup, Vec<SearchEntry>)> {
    let mut found: Vec<(u32, SearchEntry)> = entries
        .into_iter()
        .filter_map(|entry| Some((entry.score(query)?, entry)))
        .collect();
    let in_use: Vec<&'static str> = found
        .iter()
        .filter_map(|(_, entry)| entry.repeated.as_ref())
        .filter(|repeated| !repeated.idle)
        .map(|repeated| repeated.setting)
        .collect();
    found.retain(|(_, entry)| {
        entry.repeated.as_ref().is_none_or(|repeated| {
            !repeated.idle || !in_use.contains(&repeated.setting) || query.names(&repeated.names)
        })
    });
    // Stable, so equal matches keep the order their pages list them in.
    found.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    let mut groups: Vec<(SearchGroup, Vec<SearchEntry>)> = Vec::new();
    let mut best: Vec<(u32, SearchGroup)> = Vec::new();
    for (score, entry) in found {
        match groups.iter_mut().find(|(group, _)| *group == entry.group) {
            Some((_, listed)) => listed.push(entry),
            None => {
                best.push((score, entry.group));
                groups.push((entry.group, vec![entry]));
            }
        }
    }
    groups.sort_by_key(|(group, _)| {
        let score = best.iter().find(|(_, of)| of == group).map(|(at, _)| *at);
        (std::cmp::Reverse(score), *group)
    });
    groups
}

/// Asks the host once for the values that only their pages load; safe to call on every draw.
pub(in crate::views) fn load_values(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    use crate::views::environments;
    use crate::views::routing;
    routing::search_facts::load_roles(session, cx);
    routing::mcp::ensure_mcp_servers_fetched(session, false, cx);
    let seq = session.settings_visit_seq();
    if super::page::first_time(session.entity_id, seq, "search-devices", cx) {
        environments::load_paired_devices(session, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(group: SearchGroup, title: &'static str) -> SearchEntry {
        SearchEntry::new(group, title, title, "", SearchTarget::Docs)
    }

    fn found(entries: Vec<SearchEntry>, raw: &str) -> Vec<(SearchGroup, Vec<String>)> {
        let query = Query::parse(raw).expect("words");
        let titles = |entries: Vec<SearchEntry>| {
            entries
                .into_iter()
                .map(|entry| entry.title.to_string())
                .collect()
        };
        rank(entries, &query)
            .into_iter()
            .map(|(group, entries)| (group, titles(entries)))
            .collect()
    }

    #[test]
    fn the_group_with_the_best_match_comes_first() {
        let entries = || {
            vec![
                entry(SearchGroup::Accounts, "Compare models"),
                entry(SearchGroup::Models, "Switch models"),
                entry(SearchGroup::Models, "Models"),
            ]
        };
        let strings = |titles: &[&str]| titles.iter().map(|t| (*t).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            found(entries(), "models"),
            [
                (SearchGroup::Models, strings(&["Models", "Switch models"])),
                (SearchGroup::Accounts, strings(&["Compare models"])),
            ]
        );
        let groups = found(entries(), "mode").into_iter().map(|(group, _)| group);
        assert_eq!(
            groups.collect::<Vec<_>>(),
            [SearchGroup::Models, SearchGroup::Accounts]
        );
    }

    #[test]
    fn idle_copies_of_a_setting_wait_until_they_are_named_or_alone() {
        let rule = |title, model: &str, idle| {
            entry(SearchGroup::Models, title).repeated("keep-free", model.to_owned(), idle)
        };
        let both = || {
            vec![
                rule("Keep quota free for Opus", "Opus", false),
                rule("Keep quota free for GPT-5", "GPT-5", true),
            ]
        };
        let count = |entries, raw| {
            let groups = found(entries, raw);
            groups.iter().map(|(_, titles)| titles.len()).sum::<usize>()
        };
        assert_eq!(count(both(), "quota"), 1);
        assert_eq!(count(both(), "quota gpt"), 1);
        let all_idle = vec![
            rule("Keep quota free for Opus", "Opus", true),
            rule("Keep quota free for GPT-5", "GPT-5", true),
        ];
        assert_eq!(count(all_idle, "quota"), 2);
    }
}
