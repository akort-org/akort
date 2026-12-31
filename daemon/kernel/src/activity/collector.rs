//! The journal rows of one transaction, bounded before anything is stored.

use std::collections::BTreeMap;

use akort_proto::v1;
use akort_proto::{MAX_ACTIVITY_DRAFTS_PER_BUCKET, MAX_ACTIVITY_DRAFTS_PER_TX};

/// Events that may share one row's `count`: whoever may see one may see all, and one import owns all or none.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Bucket {
    audience: Option<i32>,
    principal_id: String,
    project_id: Option<String>,
    mission_id: Option<String>,
    kind: Option<i32>,
    severity: Option<i32>,
    owning_manifest_id: Option<String>,
}

impl Bucket {
    pub(super) fn of(row: &v1::ActivityEvent) -> Self {
        Self {
            audience: row.audience,
            principal_id: row.principal_id.clone(),
            project_id: row.project_id.clone(),
            mission_id: row.mission_id.clone(),
            kind: row.kind,
            severity: row.severity,
            owning_manifest_id: row.owning_manifest_id.clone(),
        }
    }
}

#[derive(Debug, Clone)]
struct Group {
    bucket: Bucket,
    /// Never empty, at most `MAX_ACTIVITY_DRAFTS_PER_BUCKET`.
    drafts: Vec<v1::ActivityEvent>,
    /// Events of this bucket without a draft; the last draft's `count` covers them.
    rest: u32,
}

impl Group {
    fn events(&self) -> u32 {
        self.rest.saturating_add(self.drafts.len() as u32)
    }
}

/// At most `MAX_ACTIVITY_DRAFTS_PER_TX` drafts; no event ever moves from one bucket into another.
#[derive(Debug, Default, Clone)]
pub(super) struct Collector {
    groups: Vec<Group>,
    stored: usize,
    /// Events no row covers, by raw kind.
    lost: BTreeMap<i32, u32>,
}

impl Collector {
    pub(super) fn is_empty(&self) -> bool {
        self.groups.is_empty() && self.lost.is_empty()
    }

    /// Takes the row of one event of `kind`, or counts the event as lost when it has none.
    pub(super) fn take(&mut self, kind: v1::ActivityKind, row: Option<v1::ActivityEvent>) {
        match row {
            Some(row) => self.push(row),
            None => self.lose(Some(kind as i32), 1),
        }
    }

    pub(super) fn push(&mut self, draft: v1::ActivityEvent) {
        let bucket = Bucket::of(&draft);
        let has_room = self.stored < MAX_ACTIVITY_DRAFTS_PER_TX;
        if let Some(group) = self.groups.iter_mut().find(|group| group.bucket == bucket) {
            if has_room && group.drafts.len() < MAX_ACTIVITY_DRAFTS_PER_BUCKET {
                group.drafts.push(draft);
                self.stored += 1;
            } else {
                group.rest = group.rest.saturating_add(1);
            }
            return;
        }
        if !has_room && !self.make_room(bucket.severity) {
            self.lose(draft.kind, 1);
            return;
        }
        self.groups.push(Group {
            bucket,
            drafts: vec![draft],
            rest: 0,
        });
        self.stored += 1;
    }

    /// Frees one place: the fullest bucket folds its last draft into its own rest, else a bucket below `severity` is lost.
    fn make_room(&mut self, severity: Option<i32>) -> bool {
        let fullest = self.groups.iter_mut().max_by_key(|g| g.drafts.len());
        if let Some(group) = fullest.filter(|group| group.drafts.len() > 1) {
            group.drafts.pop();
            group.rest = group.rest.saturating_add(1);
            self.stored -= 1;
            return true;
        }
        let severities = self.groups.iter().map(|group| group.bucket.severity);
        let Some((lowest, at)) = severities.zip(0..).min() else {
            return false;
        };
        if lowest >= severity {
            return false;
        }
        let dropped = self.groups.remove(at);
        self.stored -= dropped.drafts.len();
        self.lose(dropped.bucket.kind, dropped.events());
        true
    }

    /// Counts `events` of `kind` that no row will cover.
    pub(super) fn lose(&mut self, kind: Option<i32>, events: u32) {
        let lost = self.lost.entry(kind.unwrap_or_default()).or_default();
        *lost = lost.saturating_add(events);
    }

    #[cfg(test)]
    pub(super) fn stored(&self) -> usize {
        let drafts = self.groups.iter().map(|group| group.drafts.len()).sum();
        assert_eq!(self.stored, drafts, "the running total is exact");
        drafts
    }

    /// The rows to write with their counts, and the lost events by raw kind.
    pub(super) fn finish(self) -> (Vec<v1::ActivityEvent>, BTreeMap<i32, u32>) {
        let mut rows = Vec::with_capacity(self.stored);
        for group in self.groups {
            let last = group.drafts.len() - 1;
            for (at, mut row) in group.drafts.into_iter().enumerate() {
                let folded = if at == last { group.rest } else { 0 };
                row.count = folded.saturating_add(1);
                rows.push(row);
            }
        }
        (rows, self.lost)
    }
}
