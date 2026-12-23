//! Fallback entries of a policy: paged fetch, cache and completeness.

use super::*;

#[derive(Debug, Clone)]
pub(super) struct CachedFallbackEntries {
    pub(super) revision: u64,
    pub(super) rows: Vec<v1::FallbackEntry>,
    pub(super) completed_final_page: bool,
}

fn policy_expected_entry_count(policy: &v1::FallbackPolicy) -> u64 {
    policy.chain.as_ref().map_or(0, |c| c.entry_count)
}

fn fallback_entries_complete(
    completed_final_page: bool,
    entries: &[v1::FallbackEntry],
    expected_entry_count: u64,
) -> bool {
    completed_final_page && (entries.len() as u64) >= expected_entry_count
}

/// How much of a role's route order is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RouteList {
    Loaded,
    Loading,
    Failed,
}

pub(super) fn route_list(session: &DesktopSession, role_key: &str, cx: &App) -> RouteList {
    let Some(policy) = find_policy_for_role(&session.snapshot, role_key) else {
        return RouteList::Loaded;
    };
    let (id, revision) = role_policy_base(&session.snapshot, role_key).unwrap_or_default();
    let Some(ui) = models_state::peek(session.entity_id, cx) else {
        return RouteList::Loading;
    };
    match ui.entries.get(&id).filter(|c| c.revision == revision) {
        Some(cached) if entries_complete(policy, cached) => RouteList::Loaded,
        Some(_) => RouteList::Failed,
        None if ui.entries_failed.contains(&(id, revision)) => RouteList::Failed,
        None => RouteList::Loading,
    }
}

fn entries_complete(policy: &v1::FallbackPolicy, cached: &CachedFallbackEntries) -> bool {
    fallback_entries_complete(
        cached.completed_final_page,
        &cached.rows,
        policy_expected_entry_count(policy),
    )
}

async fn collect_fallback_entry_pages<F, Fut>(
    mut fetch_page: F,
) -> Result<(Vec<v1::FallbackEntry>, bool), akort_client::ClientError>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<
            Output = Result<v1::ListFallbackEntriesResponse, akort_client::ClientError>,
        >,
{
    let mut rows = Vec::new();
    let mut page_token = String::new();
    let mut completed_final_page = false;
    for _ in 0..20 {
        let resp = fetch_page(page_token.clone()).await?;
        rows.extend(resp.rows);
        match resp.page {
            Some(p) if !p.has_more => {
                completed_final_page = true;
                break;
            }
            Some(p) if !p.next_page_token.is_empty() => {
                page_token = p.next_page_token;
            }
            Some(_) | None => break,
        }
    }
    rows.sort_by_key(|e| e.ordinal);
    Ok((rows, completed_final_page))
}

pub(super) fn apply_cached_fallback_entries(
    policy: &v1::FallbackPolicy,
    cached: &CachedFallbackEntries,
    draft: &mut PolicyDraft,
) {
    let policy_rev = policy.r#ref.as_ref().map_or(0, |r| r.revision);
    let complete = cached.revision == policy_rev && entries_complete(policy, cached);
    draft.entries_loaded_revision = complete.then_some(cached.revision);
    draft.chain = ordered_chain(policy.primary.as_ref(), &cached.rows);
}

/// Asks again for a route order that did not load.
pub(super) fn retry_route_list(
    session: &DesktopSession,
    role_key: &str,
    cx: &mut Context<DesktopSession>,
) {
    let Some(key) = role_policy_base(&session.snapshot, role_key) else {
        return;
    };
    let ui = models_ui(cx.entity_id(), cx);
    ui.entries.remove(&key.0);
    ui.entries_failed.remove(&key);
    if let Some(policy) = find_policy_for_role(&session.snapshot, role_key) {
        ensure_fallback_entries_fetched(session, policy, cx);
    }
    cx.notify();
}

pub(super) fn ensure_fallback_entries_fetched(
    session: &DesktopSession,
    policy: &v1::FallbackPolicy,
    cx: &mut Context<DesktopSession>,
) {
    let Some(policy_ref) = policy.r#ref.as_ref().filter(|r| !r.id.is_empty()) else {
        return;
    };
    let policy_id = policy_ref.id.clone();
    let policy_rev = policy_ref.revision;
    let chain_id = policy
        .chain
        .as_ref()
        .and_then(|c| c.r#ref.as_ref())
        .map(|r| r.id.as_str())
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("chain-{policy_id}"));
    let fetch_key = (policy_id.clone(), policy_rev);
    let session_id = cx.entity_id();
    let ui = models_ui(session_id, cx);
    let known = ui.entries.get(&policy_id);
    if known.is_some_and(|c| c.revision == policy_rev)
        || ui.entries_failed.contains(&fetch_key)
        || !ui.entries_fetching.insert(fetch_key.clone())
    {
        return;
    }
    let client = session.store.client();
    let handle = session.rt.spawn(async move {
        collect_fallback_entry_pages(|page_token| {
            let client = client.clone();
            let chain_id = chain_id.clone();
            async move {
                client
                    .list_fallback_entries(v1::ListFallbackEntriesRequest {
                        window: Some(v1::Window {
                            page: Some(v1::PageRequest {
                                page_size: 100,
                                page_token,
                            }),
                            ..Default::default()
                        }),
                        chain_id,
                    })
                    .await
            }
        })
        .await
    });
    cx.spawn(async move |this, cx| {
        let result = match handle.await {
            Ok(Ok(loaded)) => Ok(loaded),
            Ok(Err(error)) => Err(error.to_string()),
            Err(join) => Err(join.to_string()),
        };
        this.update(cx, |_, cx| {
            let ui = models_ui(session_id, cx);
            ui.entries_fetching.remove(&fetch_key);
            match result {
                Ok((rows, completed_final_page)) => {
                    if !completed_final_page {
                        tracing::warn!(policy_id, "a role's route order was only partly read");
                    }
                    let entries = CachedFallbackEntries {
                        revision: policy_rev,
                        rows,
                        completed_final_page,
                    };
                    ui.entries.insert(policy_id, entries);
                }
                Err(reason) => {
                    tracing::warn!(policy_id, reason, "a role's route order did not load");
                    ui.entries_failed.insert(fetch_key);
                }
            }
            cx.notify();
        })
        .ok();
    })
    .detach();
}

#[cfg(test)]
mod tests;
