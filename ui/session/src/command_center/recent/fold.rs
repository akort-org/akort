//! Folding adjacent Recent entries within the ten-minute window.

use akort_client::v1;

use super::text::folded_title;
use crate::command_center::{Jump, RecentItem, Severity};

const FOLD_WINDOW_MS: i64 = 10 * 60 * 1_000;

#[derive(PartialEq, Eq)]
pub(super) enum FoldKey {
    Mission(String, v1::ActivityKind),
    Schedule(Option<String>, String, v1::ActivityKind),
}

impl FoldKey {
    fn kind(&self) -> v1::ActivityKind {
        match *self {
            Self::Mission(_, kind) | Self::Schedule(_, _, kind) => kind,
        }
    }

    fn mission_id(&self) -> Option<&str> {
        match self {
            Self::Mission(id, _) => Some(id.as_str()),
            Self::Schedule(id, _, _) => id.as_deref(),
        }
    }
}

pub(super) enum RawEntry {
    Host {
        id: String,
        sort_ms: i64,
        has_timestamp: bool,
        fold_key: Option<FoldKey>,
        mission_title: String,
        subject_title: String,
        unread: bool,
        item: RecentItem,
    },
    Device {
        id: u64,
        unread: bool,
        item: RecentItem,
    },
}

impl RawEntry {
    fn sort_ms(&self) -> i64 {
        match self {
            Self::Host { sort_ms, .. } => *sort_ms,
            Self::Device { item, .. } => item.at_ms,
        }
    }

    pub(super) fn sort_cmp(&self, other: &Self) -> std::cmp::Ordering {
        other
            .sort_ms()
            .cmp(&self.sort_ms())
            .then_with(|| match (self, other) {
                (Self::Device { id: a, .. }, Self::Device { id: b, .. }) => b.cmp(a),
                (Self::Host { id: a, .. }, Self::Host { id: b, .. }) => b.cmp(a),
                (Self::Device { .. }, Self::Host { .. }) => std::cmp::Ordering::Less,
                (Self::Host { .. }, Self::Device { .. }) => std::cmp::Ordering::Greater,
            })
    }
}

pub(super) struct FoldedEntry {
    fold_key: Option<FoldKey>,
    has_timestamp: bool,
    mission_title: String,
    subject_title: String,
    pub(super) unread_count: usize,
    pub(super) item: RecentItem,
}

pub(super) fn fold_entries(entries: Vec<RawEntry>) -> Vec<FoldedEntry> {
    let mut out: Vec<FoldedEntry> = Vec::with_capacity(entries.len());
    for entry in entries {
        match entry {
            RawEntry::Device { unread, item, .. } => {
                out.push(FoldedEntry {
                    fold_key: None,
                    has_timestamp: true,
                    mission_title: String::new(),
                    subject_title: String::new(),
                    unread_count: usize::from(unread),
                    item,
                });
            }
            RawEntry::Host {
                has_timestamp,
                fold_key,
                mission_title,
                subject_title,
                unread,
                item,
                ..
            } => {
                let can_fold = has_timestamp
                    && fold_key.is_some()
                    && out.last().is_some_and(|prev| {
                        prev.has_timestamp
                            && prev.fold_key == fold_key
                            && prev.item.at_ms.saturating_sub(item.at_ms) <= FOLD_WINDOW_MS
                    });
                if can_fold && let Some(prev) = out.last_mut() {
                    prev.item.keys.extend(item.keys);
                    prev.item.times = prev.item.times.saturating_add(item.times);
                    prev.item.severity = max_severity(prev.item.severity, item.severity);
                    prev.item.unread |= unread;
                    prev.unread_count = prev.unread_count.saturating_add(usize::from(unread));
                    if prev.item.detail != item.detail {
                        prev.item.detail = None;
                    }
                    if let Some(ref fk) = prev.fold_key {
                        prev.item.title = folded_title(
                            fk.kind(),
                            prev.item.times,
                            &prev.mission_title,
                            &prev.subject_title,
                        );
                        if matches!(prev.item.jump, Some(Jump::Agent { .. } | Jump::Pr { .. }))
                            && let Some(mid) = fk.mission_id()
                        {
                            prev.item.jump = Some(Jump::Thread(mid.to_owned()));
                        }
                    }
                } else {
                    out.push(FoldedEntry {
                        fold_key,
                        has_timestamp,
                        mission_title,
                        subject_title,
                        unread_count: usize::from(unread),
                        item,
                    });
                }
            }
        }
    }
    out
}

fn max_severity(a: Severity, b: Severity) -> Severity {
    let rank = |s| match s {
        Severity::Info => 0u8,
        Severity::Success => 1,
        Severity::Warning => 2,
        Severity::Error => 3,
    };
    if rank(b) > rank(a) { b } else { a }
}
