use std::collections::HashSet;

use akort_proto::v1::IssueCode;
use rusqlite::params;
use sha2::Digest;

use crate::error::{issue, not_found};

#[doc(hidden)]
pub const BROWSER_NO_TAB_ATTACHED_CATEGORY: &str = "browser.no_tab_attached";
#[doc(hidden)]
pub const BROWSER_POPUP_GRANT_PREFIX: &str = "browser.popup_grant.";
#[doc(hidden)]
pub const BROWSER_POPUP_TAB_ACTION_PREFIX: &str = "tab-";
#[doc(hidden)]
pub const BROWSER_USER_ATTACHED_ACTOR: &str = "owner";
#[doc(hidden)]
pub const BROWSER_USER_ATTACHED_MISSION: &str = "user-attached";
#[doc(hidden)]
pub const BROWSER_USER_ATTACHED_ATTACHMENT: &str = "user_attached";
#[doc(hidden)]
pub const BROWSER_TAB_GROUP_ATTACHMENT: &str = "akort_tab_group";

#[doc(hidden)]
pub fn browser_popup_grant_key(mission_id: &str, agent_id: &str, binding_id: &str) -> String {
    format!(
        "{BROWSER_POPUP_GRANT_PREFIX}{}.{}.{}",
        hex::encode(mission_id.as_bytes()),
        hex::encode(agent_id.as_bytes()),
        hex::encode(binding_id.as_bytes()),
    )
}

#[doc(hidden)]
pub fn browser_popup_grant_binding_id(meta_key: &str) -> Option<String> {
    let rest = meta_key.strip_prefix(BROWSER_POPUP_GRANT_PREFIX)?;
    let mut parts = rest.split('.');
    let mission_hex = parts.next()?;
    let agent_hex = parts.next()?;
    let binding_hex = parts.next()?;
    if parts.next().is_some()
        || hex::decode(mission_hex).is_err()
        || hex::decode(agent_hex).is_err()
    {
        return None;
    }
    let binding_bytes = hex::decode(binding_hex).ok()?;
    String::from_utf8(binding_bytes).ok()
}

#[doc(hidden)]
pub fn browser_popup_tab_action_id(binding_id: &str) -> String {
    let digest = hex::encode(sha2::Sha256::digest(binding_id.as_bytes()));
    format!("{BROWSER_POPUP_TAB_ACTION_PREFIX}{}", &digest[..16])
}

#[doc(hidden)]
pub fn claimed_popup_binding_ids(
    sql: &rusqlite::Connection,
) -> Result<HashSet<String>, rusqlite::Error> {
    let mut stmt = sql.prepare("SELECT key FROM meta WHERE substr(key, 1, length(?1)) = ?1")?;
    let keys = stmt
        .query_map(params![BROWSER_POPUP_GRANT_PREFIX], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(keys
        .into_iter()
        .filter_map(|key| browser_popup_grant_binding_id(&key))
        .collect())
}

pub(super) fn grant_popup_tab_for_answer(
    sql: &rusqlite::Connection,
    mission_id: &str,
    agent_id: &str,
    option_key: &str,
) -> Result<(), crate::error::Rejection> {
    if !option_key.starts_with(BROWSER_POPUP_TAB_ACTION_PREFIX) {
        return Ok(());
    }
    let mut stmt = sql
        .prepare(
            "SELECT binding_id FROM browser_tab_policies
             WHERE revoked_at_ms IS NULL AND actor = ?1 AND mission_id = ?2 AND attachment = ?3
             ORDER BY created_at_ms ASC, binding_id ASC",
        )
        .map_err(|error| {
            tracing::error!(%error, "browser_tab_policies lookup failed");
            issue(IssueCode::ProviderFailure)
        })?;
    let live_ids = stmt
        .query_map(
            params![
                BROWSER_USER_ATTACHED_ACTOR,
                BROWSER_USER_ATTACHED_MISSION,
                BROWSER_USER_ATTACHED_ATTACHMENT,
            ],
            |row| row.get::<_, String>(0),
        )
        .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        .map_err(|error| {
            tracing::error!(%error, "browser_tab_policies scan failed");
            issue(IssueCode::ProviderFailure)
        })?;
    let claimed_ids = claimed_popup_binding_ids(sql).map_err(|error| {
        tracing::error!(%error, "browser popup grant lookup failed");
        issue(IssueCode::ProviderFailure)
    })?;
    let unclaimed: Vec<String> = live_ids
        .into_iter()
        .filter(|id| !claimed_ids.contains(id.as_str()))
        .collect();
    let mut matches = unclaimed
        .iter()
        .filter(|id| browser_popup_tab_action_id(id) == option_key);
    let Some(binding_id) = matches.next() else {
        tracing::warn!(
            mission_id,
            agent_id,
            option_key,
            "selected popup tab is no longer unclaimed or live"
        );
        return Err(not_found());
    };
    if matches.next().is_some() {
        tracing::warn!(
            mission_id,
            agent_id,
            option_key,
            "ambiguous popup tab action id; refusing to grant"
        );
        return Err(not_found());
    }
    let key = browser_popup_grant_key(mission_id, agent_id, binding_id);
    crate::storage::set_meta(sql, &key, "1").map_err(|error| {
        tracing::error!(%error, "browser popup grant write failed");
        issue(IssueCode::ProviderFailure)
    })?;
    Ok(())
}
