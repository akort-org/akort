// SPDX-License-Identifier: AGPL-3.0-only
//! Asks by id whether a thread that was top-level in an earlier scan is a child now.

use super::rows::{MEMBERS, SUBAGENTS};
use crate::import::t3::assemble::Source;
use crate::import::t3::reader::{Query, ReadError};

/// True when a member or subagent row names `id` as a child; its lineage is the caller's to check, and a fork is no child.
pub(in crate::import::t3) fn is_named_child(cx: &Source<'_>, id: &str) -> Result<bool, ReadError> {
    if let Some(fork) = cx.fork.as_ref().filter(|fork| fork.shape.member_links) {
        let sql = format!("SELECT 1 FROM {MEMBERS} WHERE thread_id = ?1");
        let query = Query {
            name: "kept_member",
            sql: &sql,
        };
        if !fork
            .reader
            .family_rows(query, &[&id], |_| Ok(()))?
            .is_empty()
        {
            return Ok(true);
        }
    }
    let needed = ["subagent_id", "thread_id", "child_thread_id"];
    if !needed.iter().all(|name| cx.schema.has(SUBAGENTS, name)) {
        return Ok(false);
    }
    // A row that names its own parent is no link, as for the family index.
    let sql = format!(
        "SELECT 1 FROM {SUBAGENTS} WHERE child_thread_id = ?1 AND thread_id IS NOT ?1 LIMIT 1"
    );
    let query = Query {
        name: "kept_child_subagents",
        sql: &sql,
    };
    Ok(!cx.main.family_rows(query, &[&id], |_| Ok(()))?.is_empty())
}
