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
    /// The row of `draft` without its id, count and floor, or `None` when it cannot be written as specified.
    pub(super) fn activity_row(
        &self,
        draft: ActivityDraft,
        origins: &mut Origins,
    ) -> Option<v1::ActivityEvent> {
        let (tables, internal) = (&self.state().tables, &self.state().internal);
        let agent_id = draft.agent_id.filter(|id| !id.is_empty());
        let mission_id = draft.mission_id.or_else(|| {
            let meta = internal.agents.get(agent_id.as_deref()?)?;
            Some(meta.mission_id.clone())
        });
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
        let agent = agent_id.as_ref().and_then(|id| tables.agents.get(id));
        let project = project_id.as_ref().and_then(|id| tables.projects.get(id));
        let row = v1::ActivityEvent {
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
        let fitted = fit(row, self.env);
        if fitted.is_none() {
            tracing::error!(
                kind = draft.kind.as_str_name(),
                "the ids of an activity event alone exceed a journal row; it is not recorded"
            );
        }
        fitted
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

    /// Reports events no row covers: how many and which in the log, and only that there were some to the owner.
    pub(super) fn lost_row(&self, lost: &BTreeMap<i32, u32>) -> v1::ActivityEvent {
        let events: u64 = lost.values().copied().map(u64::from).sum();
        let name = |raw: i32| ActivityKind::try_from(raw).map_or("unknown", |k| k.as_str_name());
        let kinds: BTreeMap<&str, u32> = lost.iter().map(|(raw, n)| (name(*raw), *n)).collect();
        tracing::warn!(lost = events, ?kinds, "activity events were not recorded");
        v1::ActivityEvent {
            kind: Some(ActivityKind::EventsNotRecorded as i32),
            severity: Some(ActivitySeverity::Warning as i32),
            occurred_at: Some(ts(self.now)),
            audience: Some(ActivityAudience::Owner as i32),
            ..Default::default()
        }
    }

    /// Moves the floor if rows must go, writes `rows` with it, then deletes the oldest.
    pub(super) fn store_journal(
        &mut self,
        rows: Vec<v1::ActivityEvent>,
    ) -> Result<(), DaemonError> {
        let table = &self.state().tables.activity;
        let excess = (table.len() + rows.len()).saturating_sub(MAX_ACTIVITY_ROWS);
        let evicted: Vec<String> = table.keys().take(excess).cloned().collect();
        let floor = match evicted.last() {
            Some(newest) => {
                let floor = cursor_of(newest)?;
                set_meta(self.sql(), ACTIVITY_FLOOR_KEY, &floor.to_string())?;
                floor
            }
            None => activity_floor(self.sql())?,
        };
        for mut row in rows {
            let id = activity_id(self.next_event_cursor());
            row.r#ref = Some(self.make_ref(v1::ActivityEvent::KIND, &id, 1));
            row.evicted_through = floor;
            self.put(row);
        }
        for id in evicted {
            self.remove::<v1::ActivityEvent>(&id);
        }
        Ok(())
    }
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

/// Cuts the texts of `row` to their limits, and further and evenly until it fits with any cursor, count and floor.
fn fit(mut row: v1::ActivityEvent, env: &str) -> Option<v1::ActivityEvent> {
    let template = v1::Ref {
        kind: v1::ActivityEvent::KIND.to_owned(),
        id: activity_id(u64::MAX),
        revision: 1,
        environment_id: env.to_owned(),
    };
    row.r#ref = Some(template);
    row.count = u32::MAX;
    row.evicted_through = u64::MAX;
    let longest = MAX_ACTIVITY_TITLE_BYTES.max(MAX_ACTIVITY_PROJECT_NAME_BYTES);
    for cap in (0..=longest).rev() {
        for (text, limit) in [
            (&mut row.mission_title, MAX_ACTIVITY_TITLE_BYTES),
            (&mut row.agent_title, MAX_ACTIVITY_TITLE_BYTES),
            (&mut row.subject_title, MAX_ACTIVITY_TITLE_BYTES),
            (&mut row.project_name, MAX_ACTIVITY_PROJECT_NAME_BYTES),
            (&mut row.detail, MAX_ACTIVITY_DETAIL_BYTES),
        ] {
            text.truncate(text.floor_char_boundary(limit.min(cap)));
        }
        if row.encoded_len() <= MAX_ACTIVITY_ROW_BYTES {
            row.r#ref = None;
            row.count = 0;
            row.evicted_through = 0;
            return Some(row);
        }
    }
    None
}
