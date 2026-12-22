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

pub(super) fn chain_disabled_tooltip(is_fetching: bool) -> &'static str {
    if is_fetching {
        "Loading chain…"
    } else {
        "Full chain not loaded"
    }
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
    snapshot: &StoreSnapshot,
    policy: &v1::FallbackPolicy,
    cached: &CachedFallbackEntries,
    draft: &mut PolicyDraft,
) {
    let policy_rev = policy.r#ref.as_ref().map_or(0, |r| r.revision);
    let expected_count = policy_expected_entry_count(policy);
    let complete = cached.revision == policy_rev
        && fallback_entries_complete(cached.completed_final_page, &cached.rows, expected_count);
    draft.entries_loaded_revision = complete.then_some(cached.revision);
    let stored_chain = fallback_entries_to_chain_drafts(&cached.rows, snapshot);
    if !stored_chain.is_empty() {
        draft.primary_in_chain = policy
            .primary
            .as_ref()
            .is_none_or(|p| stored_chain.iter().any(|item| same_route_target(item, p)));
        draft.chain = stored_chain;
    } else if let Some(primary) = policy.primary.as_ref() {
        draft.chain = vec![route_to_chain_draft(primary, snapshot, None)];
        draft.primary_in_chain = true;
    }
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
    {
        let mut st = ui_state().lock();
        if st
            .fallback_entries_cache
            .get(&policy_id)
            .is_some_and(|c| c.revision == policy_rev)
            || !st.fallback_entries_fetching.insert(fetch_key.clone())
        {
            return;
        }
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
        let result = handle.await;
        let mut updated = false;
        {
            let mut st = ui_state().lock();
            st.fallback_entries_fetching.remove(&fetch_key);
            if let Ok(Ok((rows, completed_final_page))) = result {
                st.fallback_entries_cache.insert(
                    policy_id.clone(),
                    CachedFallbackEntries {
                        revision: policy_rev,
                        rows,
                        completed_final_page,
                    },
                );
                updated = true;
            }
        }
        if updated {
            let _ = this.update(cx, |_, cx| cx.notify());
        }
    })
    .detach();
}

#[cfg(test)]
mod tests;
