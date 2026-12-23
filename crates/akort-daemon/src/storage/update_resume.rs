//! Post-update activation and agent resume lists.

use akort_proto::v1;
use rusqlite::{Connection, OptionalExtension, params};

use super::tx::Tx;
use crate::error::DaemonError;
use crate::state::Entity;

/// Outbox kind for a post-update agent resume; outside `AGENT_OUTBOX_KINDS` so no predecessor worker claims it.
pub const UPDATE_RESUME_OUTBOX_KIND: &str = "update.resume_agent";

/// The agents a daemon update must resume, and whether the candidate's activation committed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateResumeList {
    pub update_id: String,
    pub activation_committed_at_ms: Option<i64>,
    /// `(agent_id, resumed_at_ms)` in agent id order.
    pub agents: Vec<(String, Option<i64>)>,
}

/// One agent a daemon update must resume, as carried by the resume outbox payload and the schema-independent handoff file.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct UpdateResumeEntry {
    pub agent_id: String,
    #[serde(default)]
    pub mission_id: Option<String>,
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub runtime_kind: Option<String>,
    #[serde(default)]
    pub control_channel_uri: Option<String>,
    #[serde(default)]
    pub session_bind_token: Option<String>,
    #[serde(default)]
    pub hibernated: bool,
    #[serde(default)]
    pub resumed_at_ms: Option<i64>,
}

impl UpdateResumeEntry {
    pub fn for_agent(agent_id: impl Into<String>) -> Self {
        Self {
            agent_id: agent_id.into(),
            ..Self::default()
        }
    }
}

/// The outbox payload of one `update.resume_agent` intent.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UpdateResumeIntent {
    pub update_id: String,
    pub entry: UpdateResumeEntry,
}

pub fn update_resume_intent_key(update_id: &str, agent_id: &str) -> String {
    format!("update-resume:{update_id}:{agent_id}")
}

/// Keeps the first entry per agent in order and refuses an empty update or agent id.
pub fn dedup_update_resume_entries(
    update_id: &str,
    entries: impl IntoIterator<Item = UpdateResumeEntry>,
) -> Result<Vec<UpdateResumeEntry>, DaemonError> {
    if update_id.is_empty() {
        return Err(DaemonError::Invalid(
            "update resume list needs an update_id".into(),
        ));
    }
    let mut seen = std::collections::HashSet::new();
    let mut unique = Vec::new();
    for entry in entries {
        if entry.agent_id.is_empty() {
            return Err(DaemonError::Invalid(format!(
                "update {update_id} resume list names an empty agent_id"
            )));
        }
        if seen.insert(entry.agent_id.clone()) {
            unique.push(entry);
        }
    }
    Ok(unique)
}

/// Writes the activation row, every missing resume row, and one resume intent per still-unresumed agent.
fn stage_update_resume_rows(
    tx: &mut Tx<'_>,
    update_id: &str,
    entries: &[UpdateResumeEntry],
    listed_at_ms: i64,
) -> Result<(), DaemonError> {
    // 0012/0013 refuse a replacing INSERT with RAISE(ABORT), which INSERT OR IGNORE does not suppress.
    tx.sql.execute(
        "INSERT INTO update_activations (update_id, listed_at_ms)
         SELECT ?1, ?2 WHERE NOT EXISTS (SELECT 1 FROM update_activations WHERE update_id = ?1)",
        params![update_id, listed_at_ms],
    )?;
    for entry in entries {
        tx.sql.execute(
            "INSERT INTO update_resume_list (update_id, agent_id, listed_at_ms)
             SELECT ?1, ?2, ?3 WHERE NOT EXISTS
               (SELECT 1 FROM update_resume_list WHERE update_id = ?1 AND agent_id = ?2)",
            params![update_id, entry.agent_id, listed_at_ms],
        )?;
    }
    Ok(())
}

fn enqueue_update_resume(
    tx: &mut Tx<'_>,
    update_id: &str,
    entry: &UpdateResumeEntry,
) -> Result<(), DaemonError> {
    let payload = serde_json::to_vec(&UpdateResumeIntent {
        update_id: update_id.to_owned(),
        entry: UpdateResumeEntry {
            resumed_at_ms: None,
            ..entry.clone()
        },
    })?;
    tx.enqueue(
        update_resume_intent_key(update_id, &entry.agent_id),
        UPDATE_RESUME_OUTBOX_KIND,
        (v1::Agent::KIND, &entry.agent_id),
        payload,
    );
    Ok(())
}

/// Records the resume list and its resume intents in one savepoint before the predecessor fences its writes; replays are no-ops.
pub fn put_update_resume_list(
    tx: &mut Tx<'_>,
    update_id: &str,
    agent_ids: &[String],
    now_ms: i64,
) -> Result<(), DaemonError> {
    let entries = agent_ids
        .iter()
        .map(|agent_id| UpdateResumeEntry::for_agent(agent_id.clone()));
    put_update_resume_entries(tx, update_id, entries, now_ms)
}

/// [`put_update_resume_list`] carrying each agent's runtime resume details in its intent.
pub fn put_update_resume_entries(
    tx: &mut Tx<'_>,
    update_id: &str,
    entries: impl IntoIterator<Item = UpdateResumeEntry>,
    now_ms: i64,
) -> Result<(), DaemonError> {
    let entries = dedup_update_resume_entries(update_id, entries)?;
    tx.savepoint(|tx| -> Result<(), DaemonError> {
        stage_update_resume_rows(tx, update_id, &entries, now_ms)?;
        for entry in &entries {
            enqueue_update_resume(tx, update_id, entry)?;
        }
        Ok(())
    })?
}

/// Idempotently imports a handoff into the 0012+ tables honoring its recorded commit and resume times; returns the agents still pending.
pub fn import_update_resume_handoff(
    tx: &mut Tx<'_>,
    update_id: &str,
    entries: &[UpdateResumeEntry],
    activation_committed_at_ms: Option<i64>,
    now_ms: i64,
) -> Result<usize, DaemonError> {
    let entries = dedup_update_resume_entries(update_id, entries.iter().cloned())?;
    if activation_committed_at_ms.is_none()
        && let Some(entry) = entries.iter().find(|entry| entry.resumed_at_ms.is_some())
    {
        return Err(DaemonError::Invalid(format!(
            "handoff for update {update_id} records agent {} resumed before the activation committed",
            entry.agent_id
        )));
    }
    tx.savepoint(|tx| -> Result<usize, DaemonError> {
        stage_update_resume_rows(tx, update_id, &entries, now_ms)?;
        if let Some(committed_at_ms) = activation_committed_at_ms {
            commit_update_activation(tx.sql, update_id, committed_at_ms)?;
        }
        let mut pending = 0;
        for entry in &entries {
            if let Some(resumed_at_ms) = entry.resumed_at_ms {
                mark_update_agent_resumed(tx.sql, update_id, &entry.agent_id, resumed_at_ms)?;
            }
            let resumed: Option<i64> = tx.sql.query_row(
                "SELECT resumed_at_ms FROM update_resume_list WHERE update_id = ?1 AND agent_id = ?2",
                params![update_id, entry.agent_id],
                |row| row.get(0),
            )?;
            if resumed.is_none() {
                enqueue_update_resume(tx, update_id, entry)?;
                pending += 1;
            } else {
                settle_update_resume_intent(tx.sql, update_id, &entry.agent_id)?;
            }
        }
        Ok(pending)
    })?
}

/// The resume intents of `update_id` whose agent has not resumed, in listing order.
pub fn list_pending_update_resume_agents(
    conn: &Connection,
    update_id: &str,
) -> Result<Vec<UpdateResumeEntry>, DaemonError> {
    let prefix = update_resume_intent_key(update_id, "");
    let payloads: Vec<Vec<u8>> = conn
        .prepare(
            "SELECT o.payload FROM outbox o
             JOIN update_resume_list r ON r.update_id = ?2 AND r.agent_id = o.target_id
             WHERE o.kind = ?1 AND o.target_kind = ?4 AND o.state != 'done'
               AND substr(o.intent_key, 1, length(?3)) = ?3
               AND r.resumed_at_ms IS NULL
             ORDER BY r.listed_at_ms, r.rowid",
        )?
        .query_map(
            params![
                UPDATE_RESUME_OUTBOX_KIND,
                update_id,
                prefix,
                v1::Agent::KIND
            ],
            |row| row.get(0),
        )?
        .collect::<Result<_, _>>()?;
    payloads
        .iter()
        .map(|payload| {
            let intent: UpdateResumeIntent = serde_json::from_slice(payload)?;
            if intent.update_id != update_id {
                return Err(DaemonError::Invalid(format!(
                    "resume intent for {} filed under update {update_id}",
                    intent.update_id
                )));
            }
            Ok(intent.entry)
        })
        .collect()
}

/// Marks one agent's resume intent done; a missing or already-done intent is a no-op.
pub fn settle_update_resume_intent(
    conn: &Connection,
    update_id: &str,
    agent_id: &str,
) -> Result<(), DaemonError> {
    conn.execute(
        "UPDATE outbox SET state = 'done' WHERE intent_key = ?1 AND kind = ?2 AND state != 'done'",
        params![
            update_resume_intent_key(update_id, agent_id),
            UPDATE_RESUME_OUTBOX_KIND
        ],
    )?;
    Ok(())
}

/// Retires every open resume intent of an update that rolled back, so no later daemon replays it.
pub fn abandon_update_resume_intents(
    conn: &Connection,
    update_id: &str,
) -> Result<usize, DaemonError> {
    let prefix = update_resume_intent_key(update_id, "");
    Ok(conn.execute(
        "UPDATE outbox SET state = 'done'
         WHERE kind = ?1 AND state != 'done' AND substr(intent_key, 1, length(?2)) = ?2",
        params![UPDATE_RESUME_OUTBOX_KIND, prefix],
    )?)
}

/// Commits `update_id`'s activation, first listing it when a pre-0012 predecessor never could; a replay is a no-op.
pub fn ensure_update_activation_committed(
    conn: &Connection,
    update_id: &str,
    now_ms: i64,
) -> Result<(), DaemonError> {
    conn.execute(
        "INSERT INTO update_activations (update_id, listed_at_ms)
         SELECT ?1, ?2 WHERE NOT EXISTS (SELECT 1 FROM update_activations WHERE update_id = ?1)",
        params![update_id, now_ms],
    )?;
    commit_update_activation(conn, update_id, now_ms)?;
    Ok(())
}

/// Records one agent's post-commit resume and retires its intent; true only for the first resume.
pub fn complete_update_agent_resume(
    conn: &Connection,
    update_id: &str,
    agent_id: &str,
    now_ms: i64,
) -> Result<bool, DaemonError> {
    let first = mark_update_agent_resumed(conn, update_id, agent_id, now_ms)?;
    let already_resumed = first
        || conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM update_resume_list r
                JOIN update_activations a ON a.update_id = r.update_id
                WHERE r.update_id = ?1 AND r.agent_id = ?2
                  AND a.activation_committed = 1 AND r.resumed_at_ms IS NOT NULL
            )",
            params![update_id, agent_id],
            |row| row.get::<_, bool>(0),
        )?;
    if already_resumed {
        settle_update_resume_intent(conn, update_id, agent_id)?;
    }
    Ok(first)
}

/// The agents of `update_id` the 0012+ resume list records as resumed.
pub fn resumed_update_agents(
    conn: &Connection,
    update_id: &str,
) -> Result<std::collections::HashSet<String>, DaemonError> {
    conn.prepare(
        "SELECT agent_id FROM update_resume_list WHERE update_id = ?1 AND resumed_at_ms IS NOT NULL",
    )?
    .query_map(params![update_id], |row| row.get(0))?
    .collect::<Result<_, _>>()
    .map_err(DaemonError::from)
}

/// The environment identity a state database belongs to; `None` before its first open.
pub fn environment_id_of(conn: &Connection) -> Result<Option<String>, DaemonError> {
    conn.query_row(
        "SELECT environment_id FROM environment WHERE singleton = 1",
        [],
        |row| row.get(0),
    )
    .optional()
    .map_err(DaemonError::from)
}

/// Whether the database has the 0012 update activation tables.
pub fn has_update_activation_tables(conn: &Connection) -> Result<bool, DaemonError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'update_activations')",
        [],
        |row| row.get(0),
    )?)
}

/// The durable activation record of one update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateActivation {
    pub update_id: String,
    pub listed_at_ms: i64,
    pub activation_committed_at_ms: Option<i64>,
}

pub fn get_update_activation(
    conn: &Connection,
    update_id: &str,
) -> Result<Option<UpdateActivation>, DaemonError> {
    conn.query_row(
        "SELECT listed_at_ms, activation_committed_at_ms FROM update_activations WHERE update_id = ?1",
        params![update_id],
        |row| {
            Ok(UpdateActivation {
                update_id: update_id.to_owned(),
                listed_at_ms: row.get(0)?,
                activation_committed_at_ms: row.get(1)?,
            })
        },
    )
    .optional()
    .map_err(DaemonError::from)
}

pub fn get_update_resume_list(
    conn: &Connection,
    update_id: &str,
) -> Result<Option<UpdateResumeList>, DaemonError> {
    let Some(activation_committed_at_ms) = conn
        .query_row(
            "SELECT activation_committed_at_ms FROM update_activations WHERE update_id = ?1",
            params![update_id],
            |row| row.get::<_, Option<i64>>(0),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let agents = conn
        .prepare(
            "SELECT agent_id, resumed_at_ms FROM update_resume_list
             WHERE update_id = ?1 ORDER BY agent_id",
        )?
        .query_map(params![update_id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    Ok(Some(UpdateResumeList {
        update_id: update_id.to_owned(),
        activation_committed_at_ms,
        agents,
    }))
}

/// Returns true only for the call that commits the activation; a replay is a no-op.
pub fn commit_update_activation(
    conn: &Connection,
    update_id: &str,
    now_ms: i64,
) -> Result<bool, DaemonError> {
    let changed = conn.execute(
        "UPDATE update_activations SET activation_committed = 1, activation_committed_at_ms = ?2
         WHERE update_id = ?1 AND activation_committed = 0",
        params![update_id, now_ms],
    )?;
    Ok(changed == 1)
}

/// Returns true only for the first resume after a committed activation, so a resume never runs twice.
pub fn mark_update_agent_resumed(
    conn: &Connection,
    update_id: &str,
    agent_id: &str,
    now_ms: i64,
) -> Result<bool, DaemonError> {
    let changed = conn.execute(
        "UPDATE update_resume_list SET resumed_at_ms = ?3
         WHERE update_id = ?1 AND agent_id = ?2 AND resumed_at_ms IS NULL
           AND EXISTS (SELECT 1 FROM update_activations a
                       WHERE a.update_id = ?1 AND a.activation_committed = 1)",
        params![update_id, agent_id, now_ms],
    )?;
    Ok(changed == 1)
}
