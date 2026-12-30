//! Every statement that reads or writes a stored transcript row; `ALL` lets a test check each plan.

macro_rules! statements {
    ($($name:ident = $sql:expr;)*) => {
        $(pub(super) const $name: &str = $sql;)*
        #[cfg(test)]
        pub(super) const STATEMENTS: &[(&str, &str)] = &[$((stringify!($name), $sql),)*];
    };
}

/// One direction of a walk: `?1` thread, `?2` limit, `(?3, ?4)` the exclusive `(ordinal, id)` edge.
pub(super) struct Steps {
    pub first: &'static str,
    pub past: &'static str,
}

/// The same rows in either direction of `(ordinal, id)` order, their number and the threads that hold them.
pub(super) struct Walk {
    pub count: &'static str,
    pub first_thread: &'static str,
    /// `?1` is the thread just passed.
    pub next_thread: &'static str,
    pub ascending: Steps,
    pub descending: Steps,
}

macro_rules! steps {
    ($columns:literal, $only:literal, $past:literal, $order:literal) => {
        Steps {
            first: concat!(
                "SELECT ",
                $columns,
                " FROM transcript_items WHERE thread_id = ?1",
                $only,
                " ORDER BY ",
                $order,
                " LIMIT ?2"
            ),
            past: concat!(
                "SELECT ",
                $columns,
                " FROM transcript_items WHERE thread_id = ?1",
                $only,
                " AND (ordinal, id) ",
                $past,
                " (?3, ?4) ORDER BY ",
                $order,
                " LIMIT ?2"
            ),
        }
    };
}

macro_rules! walk {
    ($columns:literal, $only:literal) => {
        Walk {
            count: concat!(
                "SELECT COUNT(*) FROM transcript_items WHERE thread_id = ?1",
                $only
            ),
            first_thread: concat!(
                "SELECT MIN(thread_id) FROM transcript_items WHERE TRUE",
                $only
            ),
            next_thread: concat!(
                "SELECT MIN(thread_id) FROM transcript_items WHERE thread_id > ?1",
                $only
            ),
            ascending: steps!($columns, $only, ">", "ordinal, id"),
            descending: steps!($columns, $only, "<", "ordinal DESC, id DESC"),
        }
    };
}

pub(super) const ROWS: Walk = walk!("id, body, codec, ordinal", "");
pub(super) const POSITIONS: Walk = walk!("id, ordinal", "");
pub(super) const MARKERS: Walk = walk!("id, body, codec, ordinal", " AND marker_id <> ''");

statements! {
    GET = "SELECT id, body, codec FROM transcript_items WHERE id = ?1";
    CONTAINS = "SELECT 1 FROM transcript_items WHERE id = ?1";
    MAX_ORDINAL = "SELECT ordinal FROM transcript_items WHERE thread_id = ?1 ORDER BY ordinal DESC LIMIT 1";
    THREAD_RANGE = "SELECT id, body, codec FROM transcript_items
         WHERE thread_id = ?1 AND ordinal BETWEEN ?2 AND ?3 ORDER BY ordinal, id";
    THREAD_IDS = "SELECT id FROM transcript_items WHERE thread_id = ?1 ORDER BY ordinal, id";
    TURN_ROWS = "SELECT id, body, codec FROM transcript_items
         WHERE thread_id = ?1 AND turn_id = ?2 ORDER BY ordinal, id";
    TURN_ORDINALS = "SELECT
         (SELECT ordinal FROM transcript_items WHERE thread_id = ?1 AND turn_id = ?2 ORDER BY ordinal LIMIT 1),
         (SELECT ordinal FROM transcript_items WHERE thread_id = ?1 AND turn_id = ?2 ORDER BY ordinal DESC LIMIT 1)";
    HAS_MARKER = "SELECT 1 FROM transcript_items
         WHERE thread_id = ?1 AND marker_id = ?2 AND marker_id <> '' LIMIT 1";
    IDS_BETWEEN = "SELECT id FROM transcript_items WHERE id >= ?1 AND id < ?2";
    IMPORT_SCOPES = "SELECT
         (SELECT import_scope FROM transcript_items WHERE thread_id = ?1 ORDER BY import_scope LIMIT 1),
         (SELECT import_scope FROM transcript_items WHERE thread_id = ?1 ORDER BY import_scope DESC LIMIT 1)";
    REFERENCING = "SELECT r.item_id, i.body, i.codec FROM transcript_refs r
         LEFT JOIN transcript_items i ON i.id = r.item_id
         WHERE r.ref_kind = ?1 AND r.ref_id = ?2 ORDER BY r.item_id";
    FIRST_REFERENCING = "SELECT r.item_id, i.id IS NOT NULL FROM transcript_refs r
         LEFT JOIN transcript_items i ON i.id = r.item_id
         WHERE r.ref_kind = ?1 AND r.ref_id = ?2 ORDER BY r.item_id LIMIT 1";
    UPSERT = "INSERT INTO transcript_items
           (id, thread_id, ordinal, turn_id, marker_id, import_scope, body, updated_cursor, codec)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT (id) DO UPDATE SET thread_id = excluded.thread_id, ordinal = excluded.ordinal,
           turn_id = excluded.turn_id, marker_id = excluded.marker_id,
           import_scope = excluded.import_scope, body = excluded.body,
           updated_cursor = excluded.updated_cursor, codec = excluded.codec";
    INSERT_0020 = "INSERT INTO transcript_items
           (id, thread_id, ordinal, turn_id, marker_id, import_scope, body, updated_cursor)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)";
    DELETE = "DELETE FROM transcript_items WHERE id = ?1";
    INSERT_REF = "INSERT INTO transcript_refs (ref_kind, ref_id, item_id) VALUES (?1, ?2, ?3)";
    DELETE_REFS = "DELETE FROM transcript_refs WHERE item_id = ?1";
}

#[cfg(test)]
pub(super) mod tests;
