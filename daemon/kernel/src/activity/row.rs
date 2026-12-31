//! One journal row: who may see it, how it is made to fit, and how it is stored and evicted.

use std::collections::BTreeMap;

use akort_proto::v1;
use akort_proto::v1::{ActivityAudience, ActivityKind, ActivitySeverity};
use akort_proto::{
    MAX_ACTIVITY_DETAIL_BYTES, MAX_ACTIVITY_PROJECT_NAME_BYTES, MAX_ACTIVITY_ROW_BYTES,
    MAX_ACTIVITY_ROWS, MAX_ACTIVITY_TITLE_BYTES,
};
use prost::Message;

use super::{ActivityDraft, DraftAudience};
use crate::clock::ts;
use crate::error::DaemonError;
use crate::event_scope::{ACTIVITY_FLOOR_KEY, activity_floor};
use crate::import_scope::{ImportOrigin, import_origin_key, read_import_origin};
use crate::state::Entity;
use crate::storage::{Tx, set_meta};

/// Import origins by `meta` key, `None` for one that cannot be read; valid while nothing writes any.
pub(super) type Origins = BTreeMap<String, Option<Option<ImportOrigin>>>;

impl Tx<'_> {
    /// The row of `draft` without its id, count and floor, or `None` when nobody may be shown it or its ids do not fit.
    pub(super) fn activity_row(
        &self,
        draft: ActivityDraft,
        agents: &BTreeMap<String, v1::Agent>,
        origins: &mut Origins,
    ) -> Option<v1::ActivityEvent> {
        let (tables, internal) = (&self.state().tables, &self.state().internal);
        let agent_id = draft.agent_id;
        let mission_id = draft.mission_id.or_else(|| {
            let meta = internal.agents.get(agent_id.as_deref()?);
            Some(meta.map(|meta| meta.mission_id.clone()).unwrap_or_default())
        });
        if draft.audience == DraftAudience::HostReaders && mission_id.as_deref() == Some("") {
            tracing::error!(
                ?agent_id,
                "an activity event names a thread that cannot be told"
            );
            return None;
        }
        let agent_id = agent_id.filter(|id| !id.is_empty());
        let mission_id = mission_id.filter(|id| !id.is_empty());
        let mission = mission_id.as_ref().and_then(|id| tables.missions.get(id));
        let project_id = mission
            .map(|mission| mission.project_id.clone())
            .or(draft.project_id)
            .filter(|id| !id.is_empty());

        let (audience, principal_id, owner) = match draft.audience {
            DraftAudience::Owner => (ActivityAudience::Owner, String::new(), None),
            DraftAudience::Import(origin) => (
                ActivityAudience::Principal,
                origin.creator,
                Some(origin.import_id),
            ),
            DraftAudience::HostReaders => {
                let thread = self.origin(v1::Mission::KIND, mission_id.as_deref(), origins)?;
                let project = self.origin(v1::Project::KIND, project_id.as_deref(), origins)?;
                match thread {
                    Some(origin) => (
                        ActivityAudience::Principal,
                        origin.creator,
                        Some(origin.import_id),
                    ),
                    None => (
                        ActivityAudience::HostReaders,
                        String::new(),
                        project.map(|origin| origin.import_id),
                    ),
                }
            }
        };
        let agent = agent_id.as_ref().and_then(|id| agents.get(id));
        let project = project_id.as_ref().and_then(|id| tables.projects.get(id));
        let mut row = v1::ActivityEvent {
            kind: Some(draft.kind as i32),
            severity: Some(draft.severity as i32),
            occurred_at: Some(ts(self.now)),
            mission_title: mission.map(|m| m.title.clone()).unwrap_or_default(),
            agent_title: agent.map(|a| a.title.clone()).unwrap_or_default(),
            project_name: project.map(|p| p.name.clone()).unwrap_or_default(),
            mission_id,
            agent_id,
            project_id,
            subject: draft.subject,
            subject_title: draft.subject_title,
            detail: draft.detail.to_owned(),
            audience: Some(audience as i32),
            principal_id,
            owning_manifest_id: owner,
            ..Default::default()
        };
        cut_texts(&mut row, usize::MAX);
        row.r#ref = Some(self.make_ref(v1::ActivityEvent::KIND, &activity_id(0), 1));
        let mut bare = row.clone();
        bare.count = 1;
        if !fit(&mut bare) {
            tracing::error!("the ids of an activity event alone exceed a journal row");
            return None;
        }
        Some(row)
    }

    /// The origin of one thread or project, or `None` when it cannot be read.
    fn origin(
        &self,
        kind: &str,
        id: Option<&str>,
        origins: &mut Origins,
    ) -> Option<Option<ImportOrigin>> {
        let Some(id) = id else {
            return Some(None);
        };
        let read = |key: &String| match read_import_origin(self.sql(), kind, id) {
            Ok(origin) => Some(origin),
            Err(error) => {
                tracing::error!(%key, %error, "unreadable import origin; its activity events are not recorded");
                None
            }
        };
        let entry = origins.entry(import_origin_key(kind, id));
        entry.or_insert_with_key(read).clone()
    }

    /// Tells the owner that there were events no row covers; how many and which is only logged.
    fn lost_row(&self) -> v1::ActivityEvent {
        v1::ActivityEvent {
            r#ref: Some(self.make_ref(v1::ActivityEvent::KIND, &activity_id(0), 1)),
            kind: Some(ActivityKind::EventsNotRecorded as i32),
            severity: Some(ActivitySeverity::Warning as i32),
            occurred_at: Some(ts(self.now)),
            audience: Some(ActivityAudience::Owner as i32),
            ..Default::default()
        }
    }

    /// Writes `rows`, and one row for the `lost` events, then deletes the oldest; the floor moves only if any must go.
    pub(super) fn store_journal(
        &mut self,
        mut rows: Vec<v1::ActivityEvent>,
        mut lost: BTreeMap<i32, u32>,
    ) -> Result<(), DaemonError> {
        let kept_floor = activity_floor(self.sql()).inspect_err(|_| log_lost(&lost))?;
        let marker = Some(ActivityKind::EventsNotRecorded as i32);
        let mut is_reported = false;
        let (evicted, floor) = loop {
            if !lost.is_empty() && !is_reported {
                rows.push(self.lost_row());
                is_reported = true;
            }
            let table = &self.state().tables.activity;
            let excess = (table.len() + rows.len()).saturating_sub(MAX_ACTIVITY_ROWS);
            let evicted: Vec<String> = table.keys().take(excess).cloned().collect();
            let floor = evicted.last().map_or(Ok(kept_floor), |id| cursor_of(id))?;
            let before = rows.len();
            // A row that is dropped makes the floor lower at most, so a row that fits keeps fitting.
            rows.retain_mut(|row| {
                row.evicted_through = floor;
                let is_fitting = fit(row);
                if !is_fitting {
                    tracing::error!(
                        kind = kind_name(row.kind),
                        "a journal row does not fit; it is not written"
                    );
                    if row.kind != marker {
                        let events = lost.entry(row.kind.unwrap_or_default()).or_default();
                        *events = events.saturating_add(row.count);
                    }
                }
                is_fitting
            });
            if rows.len() == before {
                break (evicted, floor);
            }
        };
        log_lost(&lost);
        if floor != kept_floor {
            set_meta(self.sql(), ACTIVITY_FLOOR_KEY, &floor.to_string())?;
        }
        for mut row in rows {
            let id = activity_id(self.next_event_cursor());
            row.r#ref = Some(self.make_ref(v1::ActivityEvent::KIND, &id, 1));
            self.put(row);
        }
        for id in evicted {
            self.remove::<v1::ActivityEvent>(&id);
        }
        Ok(())
    }
}

fn kind_name(raw: Option<i32>) -> &'static str {
    let kind = raw.and_then(|raw| ActivityKind::try_from(raw).ok());
    kind.map_or("unknown", |kind| kind.as_str_name())
}

fn log_lost(lost: &BTreeMap<i32, u32>) {
    if lost.is_empty() {
        return;
    }
    let events: u64 = lost.values().copied().map(u64::from).sum();
    let kinds: BTreeMap<&str, u32> = lost
        .iter()
        .map(|(raw, n)| (kind_name(Some(*raw)), *n))
        .collect();
    tracing::warn!(lost = events, ?kinds, "activity events were not recorded");
}

fn activity_id(cursor: u64) -> String {
    format!("{cursor:020}-{}", uuid::Uuid::now_v7().simple())
}

/// The cursor in front of a row id.
pub(super) fn cursor_of(id: &str) -> Result<u64, DaemonError> {
    id.split_once('-')
        .and_then(|(cursor, _)| cursor.parse().ok())
        .ok_or_else(|| DaemonError::Corrupt(format!("activity row {id:?} has no cursor")))
}

/// Cuts the texts of `row` further and evenly until it may be stored as it is; `false` when its ids alone are too long.
fn fit(row: &mut v1::ActivityEvent) -> bool {
    let longest = MAX_ACTIVITY_TITLE_BYTES.max(MAX_ACTIVITY_PROJECT_NAME_BYTES);
    (0..=longest).rev().any(|cap| {
        cut_texts(row, cap);
        row.encoded_len() <= MAX_ACTIVITY_ROW_BYTES
    })
}

/// Cuts every text of `row` to `cap` bytes, and to its own limit.
fn cut_texts(row: &mut v1::ActivityEvent, cap: usize) {
    for (text, limit) in [
        (&mut row.mission_title, MAX_ACTIVITY_TITLE_BYTES),
        (&mut row.agent_title, MAX_ACTIVITY_TITLE_BYTES),
        (&mut row.subject_title, MAX_ACTIVITY_TITLE_BYTES),
        (&mut row.project_name, MAX_ACTIVITY_PROJECT_NAME_BYTES),
        (&mut row.detail, MAX_ACTIVITY_DETAIL_BYTES),
    ] {
        text.truncate(text.floor_char_boundary(limit.min(cap)));
    }
}
