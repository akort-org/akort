// SPDX-License-Identifier: AGPL-3.0-only
//! The native session ids of every provider session Umcode started, whatever became of its thread.

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::types::ValueRef;
use rusqlite::{Row, ToSql};

use super::assemble::Source;
use super::provider::name;
use super::reader::{MAX_ID_BYTES, Query, ReadError, Reader};
use super::schema::Schema;
use super::threads::sql::{id_columns, json_text, warn_capped};
use crate::import::snapshots::{OwnedSession, ProviderFamily};

/// The starts of ids Umcode makes itself, which no provider knows.
const UMCODE_IDS: [&str; 5] = [
    "provider-session:",
    "provider-thread:",
    "provider-turn:",
    "thread:",
    "import:",
];

const PROVIDER_COLUMNS: usize = 3;
const ID_COLUMNS: usize = 3;
/// Rows per table that one thread may have.
const MAX_THREAD_SESSIONS: usize = 1_000;

#[derive(Clone, Copy)]
struct Caps {
    /// Per table.
    rows: usize,
    page: usize,
}

impl Caps {
    /// Two sessions for each of the 100,000 threads the family index reads, in 200 pages.
    const DEFAULT: Self = Self {
        rows: 200_000,
        page: 1_000,
    };
}

struct Table {
    name: &'static str,
    query: &'static str,
    /// The primary key.
    keys: &'static [&'static str],
    /// The provider names, the most reliable first; NULL where the table has fewer.
    providers: [String; PROVIDER_COLUMNS],
    ids: [String; ID_COLUMNS],
}

/// One entry per native id, sorted; a table that cannot be read to its end keeps what was read.
pub(super) fn owned_sessions(cx: &Source<'_>) -> Vec<OwnedSession> {
    collect(cx, Caps::DEFAULT)
}

/// `known` with the sessions of the threads `ids` as they are now; a table that cannot be read by thread is an error.
pub(super) fn with_sessions_of(
    cx: &Source<'_>,
    ids: &[&str],
    known: Vec<OwnedSession>,
) -> Result<Vec<OwnedSession>, ReadError> {
    let known = known.into_iter();
    let mut found = Found(known.map(|s| (s.native_id.clone(), s)).collect());
    let mut lost = Lost::default();
    for table in tables(cx.schema) {
        if !cx.schema.has(table.name, "thread_id") {
            continue;
        }
        let sql = format!(
            "SELECT {} FROM \"{}\" WHERE thread_id = ?1 LIMIT {MAX_THREAD_SESSIONS}",
            session_columns(&table),
            table.name
        );
        for id in ids {
            let query = Query {
                name: table.query,
                sql: &sql,
            };
            let rows = cx
                .main
                .family_rows(query, &[id], |row| add_row(row, 0, &mut found, &mut lost))?;
            if rows.len() == MAX_THREAD_SESSIONS {
                warn_capped(
                    "umcode_owned_sessions_capped",
                    table.query,
                    rows.len(),
                    rows.len(),
                );
            }
        }
    }
    Ok(found.0.into_values().collect())
}

fn collect(cx: &Source<'_>, caps: Caps) -> Vec<OwnedSession> {
    let mut found = Found::default();
    for table in tables(cx.schema) {
        if !cx.schema.has_table(table.name) {
            continue;
        }
        if let Some(missing) = table
            .keys
            .iter()
            .find(|key| !cx.schema.has(table.name, key))
        {
            tracing::warn!(
                reason = "umcode_owned_sessions_unreadable",
                query = table.query,
                missing
            );
            continue;
        }
        read(cx.main, &table, caps, &mut found);
    }
    found.0.into_values().collect()
}

fn tables(schema: &Schema) -> [Table; 5] {
    const THREADS: &str = "orchestration_v2_projection_provider_threads";
    const SESSIONS: &str = "orchestration_v2_projection_provider_sessions";
    const BINDINGS: &str = "orchestration_v2_projection_provider_session_bindings";
    const V1_SESSIONS: &str = "projection_thread_sessions";
    const RUNTIME: &str = "provider_session_runtime";
    let null = || "NULL".to_owned();
    let in_threads = schema.text(THREADS, "payload_json");
    let in_sessions = schema.text(SESSIONS, "payload_json");
    let cursor = schema.text(RUNTIME, "resume_cursor_json");
    // Since the driver column, `provider` holds the name of the instance.
    let drivers = |table: &str, payload: &str| {
        [
            schema.text(table, "driver"),
            json_text(payload, "$.driver"),
            schema.text(table, "provider"),
        ]
    };
    [
        Table {
            name: THREADS,
            query: "owned_provider_threads",
            keys: &["provider_thread_id"],
            providers: drivers(THREADS, &in_threads),
            ids: [
                json_text(&in_threads, "$.nativeThreadRef.nativeId"),
                json_text(&in_threads, "$.nativeSessionId"),
                null(),
            ],
        },
        Table {
            name: SESSIONS,
            query: "owned_provider_sessions",
            keys: &["provider_session_id"],
            providers: drivers(SESSIONS, &in_sessions),
            ids: [
                json_text(&in_sessions, "$.nativeSessionId"),
                json_text(&in_sessions, "$.resume"),
                null(),
            ],
        },
        Table {
            name: BINDINGS,
            query: "owned_session_bindings",
            keys: &["provider_session_id", "thread_id"],
            providers: [null(), null(), null()],
            ids: [schema.text(BINDINGS, "provider_session_id"), null(), null()],
        },
        Table {
            name: V1_SESSIONS,
            query: "owned_thread_sessions",
            keys: &["thread_id"],
            providers: [schema.text(V1_SESSIONS, "provider_name"), null(), null()],
            ids: [
                schema.text(V1_SESSIONS, "provider_session_id"),
                schema.text(V1_SESSIONS, "provider_thread_id"),
                null(),
            ],
        },
        Table {
            name: RUNTIME,
            query: "owned_session_runtime",
            keys: &["thread_id"],
            providers: [schema.text(RUNTIME, "provider_name"), null(), null()],
            ids: [
                json_text(&cursor, "$.resume"),
                json_text(&cursor, "$.sessionId"),
                // A Claude Code cursor holds the Umcode thread here.
                format!(
                    "nullif({}, CAST(thread_id AS TEXT))",
                    json_text(&cursor, "$.threadId")
                ),
            ],
        },
    ]
}

#[derive(Default)]
struct Found(BTreeMap<String, OwnedSession>);

impl Found {
    fn add(&mut self, id: Option<String>, family: Option<ProviderFamily>) {
        let made_here = |id: &String| UMCODE_IDS.iter().any(|start| id.starts_with(start));
        let Some(native_id) = name(id).filter(|id| !made_here(id)) else {
            return;
        };
        let session = OwnedSession {
            native_id,
            families: family.into_iter().collect::<BTreeSet<_>>(),
            is_unknown: family.is_none(),
        };
        match self.0.get_mut(&session.native_id) {
            Some(known) => known.merge(session),
            None => {
                self.0.insert(session.native_id.clone(), session);
            }
        }
    }
}

/// Reads one table by pages of its key; the reader warns about a page it could not read.
fn read(reader: &Reader<'_>, table: &Table, caps: Caps, found: &mut Found) {
    let sql = page_sql(table);
    let width = table.keys.len();
    let mut after = vec![String::new(); width];
    let (mut skip, mut read, mut lost) = (0, 0, Lost::default());
    loop {
        // At the cap, one more row tells a cut read from a complete one.
        let left = caps.page.min(caps.rows - read);
        let (limit, offset) = (sql_int(left.max(1)), sql_int(skip));
        let mut args: Vec<&dyn ToSql> = after.iter().map(|key| key as &dyn ToSql).collect();
        args.push(&limit);
        args.push(&offset);
        let query = Query {
            name: table.query,
            sql: &sql,
        };
        let page = reader.family_rows(query, &args, |row| {
            if left > 0 {
                add_row(row, width, found, &mut lost)?;
            }
            (0..width)
                .map(|at| Ok(text(row, at)?.ok().flatten()))
                .collect::<rusqlite::Result<Option<Vec<String>>>>()
        });
        let Ok(mut page) = page else {
            break;
        };
        if left == 0 {
            if !page.is_empty() {
                warn_capped("umcode_owned_sessions_capped", table.query, read + 1, read);
            }
            break;
        }
        let rows = page.len();
        if rows < left {
            break;
        }
        read += rows;
        match page.iter().rposition(Option::is_some) {
            Some(at) => {
                after = page.swap_remove(at).unwrap_or_default();
                skip = rows - 1 - at;
            }
            // Rows without a usable key are passed by number.
            None => skip += rows,
        }
    }
    reader.ids_too_long(table.query, lost.too_long);
    let report = reader.report();
    report.lost("umcode_id_not_text", Some(table.query), lost.not_text);
}

/// The providers, the ids and whether one of these is too long, as `add_row` reads them.
fn session_columns(table: &Table) -> String {
    let (providers, long_provider) = id_columns(table.providers.clone());
    let (ids, long_id) = id_columns(table.ids.clone());
    format!(
        "{}, {}, {long_provider} OR {long_id}",
        providers.join(", "),
        ids.join(", ")
    )
}

/// Selects the key, the providers, the ids and whether one of these is too long.
fn page_sql(table: &Table) -> String {
    let keys = table.keys.iter().map(|key| {
        format!(
            "CASE WHEN typeof({key}) = 'text' AND length(CAST({key} AS BLOB)) <= {MAX_ID_BYTES} THEN {key} END"
        )
    });
    let keys: Vec<String> = keys.collect();
    let order = table.keys.join(", ");
    let marks: Vec<String> = (1..=table.keys.len()).map(|at| format!("?{at}")).collect();
    format!(
        "SELECT {}, {} FROM \"{}\"
         WHERE ({order}) > ({}) ORDER BY {order} LIMIT ?{} OFFSET ?{}",
        keys.join(", "),
        session_columns(table),
        table.name,
        marks.join(", "),
        table.keys.len() + 1,
        table.keys.len() + 2
    )
}

/// Rows with a value that could not be used.
#[derive(Default)]
struct Lost {
    too_long: usize,
    not_text: usize,
}

fn add_row(row: &Row<'_>, at: usize, found: &mut Found, lost: &mut Lost) -> rusqlite::Result<()> {
    let mut not_text = false;
    let mut value = |at: usize| -> rusqlite::Result<Option<String>> {
        let text = text(row, at)?;
        not_text |= text.is_err();
        Ok(text.ok().flatten())
    };
    // The most reliable name decides alone, so a custom instance called `codex` does not.
    let mut provider = None;
    for column in at..at + PROVIDER_COLUMNS {
        provider = provider.or(name(value(column)?));
    }
    let family = ProviderFamily::of(provider.as_deref());
    let ids = at + PROVIDER_COLUMNS;
    for column in ids..ids + ID_COLUMNS {
        found.add(value(column)?, family);
    }
    lost.not_text += usize::from(not_text);
    lost.too_long += usize::from(row.get::<_, bool>(ids + ID_COLUMNS)?);
    Ok(())
}

/// The text in a column, or an error inside for bytes that are none, so one bad row does not end the read.
fn text(row: &Row<'_>, at: usize) -> rusqlite::Result<Result<Option<String>, std::str::Utf8Error>> {
    Ok(match row.get_ref(at)? {
        ValueRef::Text(bytes) => std::str::from_utf8(bytes).map(|text| Some(text.to_owned())),
        ValueRef::Null | ValueRef::Integer(_) | ValueRef::Real(_) | ValueRef::Blob(_) => Ok(None),
    })
}

fn sql_int(count: usize) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}
