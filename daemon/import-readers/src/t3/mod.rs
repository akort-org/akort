// SPDX-License-Identifier: AGPL-3.0-only

//! T3 Code: its projects are in `~/.t3/userdata/statev2.sqlite`.

mod open;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};

use akort_import_format::{
    Content, Detected, Folder, Found, Limits, ReadError, Reader, Skipped, SourceId, Thread,
    ThreadKey,
};
use rusqlite::{Connection, Transaction};

use crate::jsonl::folder_path;
use crate::{Folders, open_source, time};
use open::{sql_error, with_read};

const MAIN_DB: &str = "statev2.sqlite";
const PROJECTS: &str = "projection_projects";
const V2_THREADS: &str = "orchestration_v2_projection_threads";
const MAX_PROJECTS: usize = 4_096;

const UPDATE_T3: ReadError = ReadError::Unreadable("open T3 Code once to update it");
const UNKNOWN_SCHEMA: ReadError =
    ReadError::Unreadable("T3 Code's database has a form that is not known");
const DELETED: &str = "a deleted project";
const ARCHIVED: &str = "an archived project";
const NO_FOLDER: &str = "a project without a folder";
const UNREADABLE_ROW: &str = "a project that cannot be read";
const TOO_MANY: &str = "more folders than can be looked at";

pub(crate) struct T3 {
    home: Option<PathBuf>,
}

impl T3 {
    pub(crate) fn new(home: Option<&Path>) -> Self {
        Self {
            home: home.map(Path::to_path_buf),
        }
    }

    /// `None` if there is no database.
    fn read_main<T>(
        &self,
        read: impl FnOnce(&Transaction<'_>) -> Result<T, ReadError>,
    ) -> Result<Option<T>, ReadError> {
        match open_source(self.home.as_deref(), ".t3/userdata")? {
            Some(dir) => with_read(&dir, MAIN_DB, read),
            None => Ok(None),
        }
    }
}

impl Reader for T3 {
    fn id(&self) -> SourceId {
        SourceId::T3Code
    }

    /// Found means that [`Reader::folders`] has its query.
    fn detect(&self) -> Detected {
        match self.read_main(|sql| folders_query(sql)) {
            Ok(Some(_)) => Detected::Found,
            Ok(None) => Detected::Absent,
            Err(error) => Detected::Unreadable(error.reason()),
        }
    }

    fn folders(&self) -> Result<Found<Folder>, ReadError> {
        let read = |sql: &Transaction<'_>| read_folders(sql, &folders_query(sql)?);
        Ok(self.read_main(read)?.unwrap_or_default())
    }

    fn threads(&self, _: &[PathBuf]) -> Result<Found<Thread>, ReadError> {
        Err(ReadError::Unsupported)
    }

    fn title(&self, _: &ThreadKey) -> Result<Option<String>, ReadError> {
        Err(ReadError::Unsupported)
    }

    fn read(&self, _: &ThreadKey, _: &Limits) -> Result<(Thread, Content), ReadError> {
        Err(ReadError::Unsupported)
    }
}

/// The one query for the list of folders, or why this database has none.
fn folders_query(sql: &Connection) -> Result<String, ReadError> {
    let columns_of = |table| names(sql, "SELECT name FROM pragma_table_info(?1)", table);
    let columns = columns_of(PROJECTS)?;
    let has = |column: &str| columns.iter().any(|name| name == column);
    if columns_of(V2_THREADS)?.is_empty() {
        return Err(if columns.is_empty() {
            UNKNOWN_SCHEMA
        } else {
            UPDATE_T3
        });
    }
    let by_folder = "SELECT i.name FROM pragma_index_list(?1) i JOIN pragma_index_xinfo(i.name) c \
        WHERE NOT i.partial AND c.seqno = 0 AND c.name = 'workspace_root' AND c.coll = 'BINARY'";
    let indexes = names(sql, by_folder, PROJECTS)?;
    let index = indexes.first().filter(|_| has("updated_at"));
    let index = index.ok_or(UNKNOWN_SCHEMA)?.replace('"', "\"\"");
    // Older databases have no mark for one of the two.
    let is_marked = |column| match has(column) {
        true => format!("trim(ifnull({column}, '')) <> ''"),
        false => "0".to_owned(),
    };
    // The two conditions together hold for every row, and each of them is a search in the index.
    Ok(format!(
        "SELECT CAST(workspace_root AS TEXT), CAST(updated_at AS TEXT), {}, {} \
         FROM {PROJECTS} INDEXED BY \"{index}\" \
         WHERE workspace_root IS NULL OR workspace_root >= '' LIMIT {}",
        is_marked("deleted_at"),
        is_marked("archived_at"),
        MAX_PROJECTS + 1,
    ))
}

fn names(sql: &Connection, query: &str, table: &str) -> Result<Vec<String>, ReadError> {
    let mut statement = sql.prepare(query).map_err(sql_error)?;
    let rows = statement
        .query_map([table], |row| row.get(0))
        .map_err(sql_error)?;
    rows.collect::<Result<_, _>>().map_err(sql_error)
}

fn read_folders(sql: &Connection, query: &str) -> Result<Found<Folder>, ReadError> {
    type Row = (Option<String>, Option<String>, bool, bool);
    let mut statement = sql.prepare(query).map_err(sql_error)?;
    let mut rows = statement.query([]).map_err(sql_error)?;
    let mut found = Folders::default();
    let mut seen = 0;
    while let Some(row) = rows.next().map_err(sql_error)? {
        seen += 1;
        if seen > MAX_PROJECTS {
            Skipped::add(&mut found.skipped, TOO_MANY, None);
            break;
        }
        let Ok((folder, updated_at, is_deleted, is_archived)) = Row::try_from(row) else {
            found.skip(UNREADABLE_ROW);
            continue;
        };
        match folder.as_deref().and_then(folder_path) {
            _ if is_deleted => found.skip(DELETED),
            _ if is_archived => found.skip(ARCHIVED),
            None => found.skip(NO_FOLDER),
            Some(path) => found.add(path, updated_at.as_deref().and_then(time::parse)),
        }
    }
    Ok(found.found())
}
