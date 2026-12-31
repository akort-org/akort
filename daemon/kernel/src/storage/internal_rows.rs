//! `InternalState` in `state_snapshots`: one row for the scalars and one per map entry, written only when changed.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt::{self, Display};

use rusqlite::{Connection, OptionalExtension, ToSql, params};
use serde::{Deserialize, Serialize};

use super::codec::{self, MAX_RAW_BYTES, MIN_SNAPSHOT_BYTES};
use super::meta::read_meta;
use crate::error::DaemonError;
use crate::state::InternalState;

const SCALARS: &str = "scalars";

/// The `meta` key that tells an emptied table from a new database.
pub(super) const INITIALIZED: &str = "internal_state.initialized";

/// The one key of the builds that stored the whole state as a single row.
const WHOLE_STATE: &str = "internal";

/// One map of [`InternalState`]; its entries are stored as `<name>/<id>`.
pub(super) struct MapField {
    name: &'static str,
    /// Appends the ids whose entries differ between two states.
    diff: fn(&InternalState, &InternalState, &mut Vec<String>),
    json: fn(&InternalState, &str) -> serde_json::Result<Option<String>>,
    load: fn(&mut InternalState, &str, &[u8]) -> serde_json::Result<()>,
}

/// One row's key.
pub(super) enum RowKey {
    Scalars,
    Entry(&'static MapField, String),
}

impl Display for RowKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Scalars => f.write_str(SCALARS),
            Self::Entry(map, id) => write!(f, "{}/{id}", map.name),
        }
    }
}

impl RowKey {
    /// Splits at the first `/` only: an id may hold more of them.
    fn parse(key: &str) -> Option<Self> {
        if key == SCALARS {
            return Some(Self::Scalars);
        }
        let (field, id) = key.split_once('/')?;
        let map = MAPS.iter().find(|map| map.name == field)?;
        Some(Self::Entry(map, id.to_owned()))
    }

    /// The row's current value; `None` once its entry is gone.
    fn json(&self, state: &InternalState) -> serde_json::Result<Option<String>> {
        match self {
            Self::Scalars => serde_json::to_string(&Scalars::of(state)).map(Some),
            Self::Entry(map, id) => (map.json)(state, id),
        }
    }

    fn load(&self, state: &mut InternalState, body: &[u8]) -> serde_json::Result<()> {
        match self {
            Self::Scalars => {
                let Scalars {
                    seeded_atlas,
                    sequence,
                    agent_ordinal,
                } = serde_json::from_slice(body)?;
                state.seeded_atlas = seeded_atlas;
                state.sequence = sequence;
                state.agent_ordinal = agent_ordinal;
                Ok(())
            }
            Self::Entry(map, id) => (map.load)(state, id, body),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Scalars {
    seeded_atlas: bool,
    sequence: u64,
    agent_ordinal: u64,
}

macro_rules! stored_maps {
    ($($field:ident),* $(,)?) => {
        static MAPS: &[MapField] = &[$(MapField {
            name: stringify!($field),
            diff: |before, now, changed| diff_map(&before.$field, &now.$field, changed),
            json: |state, id| state.$field.get(id).map(serde_json::to_string).transpose(),
            load: |state, id, body| {
                state.$field.insert(id.to_owned(), serde_json::from_slice(body)?);
                Ok(())
            },
        }),*];

        impl Scalars {
            /// Names every field without `..`, so a new one does not compile until it is stored or skipped here.
            fn of(state: &InternalState) -> Self {
                let InternalState {
                    seeded_atlas,
                    sequence,
                    agent_ordinal,
                    $($field: _,)*
                    // Not stored here: it loads from its own tables.
                    pipelining: _,
                } = state;
                Self {
                    seeded_atlas: *seeded_atlas,
                    sequence: *sequence,
                    agent_ordinal: *agent_ordinal,
                }
            }
        }
    };
}

stored_maps!(
    agents,
    nodes,
    node_design_adoption,
    accounts,
    missions,
    review_slots,
    policy_active_ordinal,
    resources,
    staged_bindings,
    device_credentials,
    inference_reservations,
    transfer_acknowledgments,
    uncertain_outbox_intents,
    removed_watcher_missions,
    removed_watcher_targets,
    wave_meta,
    lease_scopes,
    route_endpoints,
    queued_send_meta,
    node_specs,
    lane_pr_order,
);

/// Walks both maps once in key order and compares values in memory, serializing nothing.
fn diff_map<V: PartialEq>(
    before: &BTreeMap<String, V>,
    now: &BTreeMap<String, V>,
    changed: &mut Vec<String>,
) {
    let (mut old, mut new) = (before.iter(), now.iter());
    let (mut was, mut is) = (old.next(), new.next());
    loop {
        let (id, order) = match (was, is) {
            (None, None) => return,
            (Some((id, _)), None) => (id, Ordering::Less),
            (None, Some((id, _))) => (id, Ordering::Greater),
            (Some((a, _)), Some((b, _))) => {
                let order = a.cmp(b);
                (if order.is_gt() { b } else { a }, order)
            }
        };
        if order != Ordering::Equal || was.map(|(_, v)| v) != is.map(|(_, v)| v) {
            changed.push(id.clone());
        }
        if order != Ordering::Greater {
            was = old.next();
        }
        if order != Ordering::Less {
            is = new.next();
        }
    }
}

/// Every map entry that was added, changed or removed between two states.
pub(super) fn changed_entries(before: &InternalState, now: &InternalState) -> Vec<RowKey> {
    let (mut keys, mut ids) = (Vec::new(), Vec::new());
    for map in MAPS {
        (map.diff)(before, now, &mut ids);
        keys.extend(ids.drain(..).map(|id| RowKey::Entry(map, id)));
    }
    keys
}

/// Writes what differs from `before`, plus the keys recorded since `mark`: a savepoint may have stored what this level then undid.
pub(super) fn persist(
    sql: &Connection,
    cursor: u64,
    before: Option<&InternalState>,
    written: &mut Vec<RowKey>,
    mark: usize,
    now: &InternalState,
) -> Result<(), DaemonError> {
    if before.is_none() && written.len() <= mark {
        return Ok(());
    }
    let changed = before.map_or_else(Vec::new, |before| changed_entries(before, now));
    let keys: BTreeMap<String, RowKey> = written
        .drain(mark..)
        .chain(changed)
        .chain([RowKey::Scalars])
        .map(|key| (key.to_string(), key))
        .collect();
    sql.prepare_cached(
        "INSERT INTO meta (key, value) VALUES (?1, '1') ON CONFLICT (key) DO NOTHING",
    )?
    .execute([INITIALIZED])?;
    for (name, key) in &keys {
        match key.json(now)? {
            Some(json) => write_row(sql, cursor, name, &json)?,
            None => {
                sql.prepare_cached("DELETE FROM state_snapshots WHERE key = ?1")?
                    .execute([name])?;
            }
        }
    }
    written.extend(keys.into_values());
    Ok(())
}

fn write_row(sql: &Connection, cursor: u64, key: &str, json: &str) -> Result<(), DaemonError> {
    if json.len() > MAX_RAW_BYTES {
        tracing::warn!(
            code = "internal_row_uncompressed",
            key,
            bytes = json.len(),
            "an internal state row is too long to compress and is stored raw"
        );
    }
    let stored = codec::encode(json.as_bytes(), MIN_SNAPSHOT_BYTES)?;
    // Raw JSON is TEXT; only a frame is a BLOB.
    let body: &dyn ToSql = match &stored.body {
        Cow::Borrowed(_) => &json,
        Cow::Owned(frame) => frame,
    };
    sql.prepare_cached(
        "INSERT INTO state_snapshots (key, cursor, body, codec) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (key) DO UPDATE SET cursor = excluded.cursor, body = excluded.body, codec = excluded.codec",
    )?
    .execute(params![key, cursor as i64, body, stored.codec])?;
    Ok(())
}

/// Reads every row back, all but `pipelining`; writes nothing.
pub(super) fn load(sql: &Connection) -> Result<InternalState, DaemonError> {
    // An old build's row is named first, whatever else is wrong with the table.
    let old: Option<i64> = sql
        .query_row(
            "SELECT 1 FROM state_snapshots WHERE key = ?1",
            [WHOLE_STATE],
            |row| row.get(0),
        )
        .optional()?;
    if old.is_some() {
        return Err(refused(format!(
            "state snapshot {WHOLE_STATE}: saved by an earlier pre-release build; move the state folder aside and start again"
        )));
    }
    let mut state = InternalState::default();
    let (mut any, mut scalars) = (false, false);
    let mut stmt = sql.prepare("SELECT key, body, codec FROM state_snapshots ORDER BY key")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        any = true;
        let Ok(name) = row.get_ref(0)?.as_str() else {
            return Err(refused("a state snapshot key is not text".to_owned()));
        };
        let Some(key) = RowKey::parse(name) else {
            return Err(refused(format!("state snapshot {name:?}: unknown key")));
        };
        let name = format_args!("state snapshot {name}");
        let Ok(codec) = row.get_ref(2)?.as_i64() else {
            return Err(refused(format!("{name}: codec is not an integer")));
        };
        let body = codec::decode_text(&name, codec, row.get_ref(1)?)?;
        key.load(&mut state, &body)
            .map_err(|error| malformed(&name, &error))?;
        scalars |= matches!(key, RowKey::Scalars);
    }
    match (any, scalars) {
        (true, true) => Ok(state),
        (true, false) => Err(refused(format!("state snapshot {SCALARS}: missing"))),
        (false, _) if read_meta(sql, INITIALIZED)?.is_some() => Err(refused(
            "state_snapshots: every row is missing from an initialized database".to_owned(),
        )),
        (false, _) => Ok(state),
    }
}

fn refused(reason: String) -> DaemonError {
    tracing::warn!(code = "internal_state_refused", %reason, "the stored internal state is refused");
    DaemonError::Corrupt(reason)
}

/// Never passes the error's own text on: it can quote the snapshot, and preflight prints it.
fn malformed(row: &dyn Display, error: &serde_json::Error) -> DaemonError {
    let (category, line, column) = (error.classify(), error.line(), error.column());
    tracing::warn!(%row, ?category, line, column, "a stored snapshot is malformed");
    DaemonError::Corrupt(format!(
        "{row}: malformed JSON ({category:?}) at line {line} column {column}"
    ))
}
