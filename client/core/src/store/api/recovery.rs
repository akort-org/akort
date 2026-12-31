use std::sync::Arc;

use crate::client::Rpc;
use crate::outbox::{LocalBatch, PendingIntent};
use crate::store::listing::{MAX_LIST_PAGES, collect_pages, with_page};
use crate::store::{AkortStore, PagedList, RESUME_GROUP};
use crate::{ClientError, v1};

/// What a Retry did: the answer to each group, and whether the confirmed batches could be read afterwards.
#[derive(Debug, Clone, PartialEq)]
pub struct ResumedRecovery {
    pub groups: Vec<v1::ResumeAllResponse>,
    pub refresh: Result<(), ClientError>,
}

impl AkortStore {
    /// Merges attempt outcomes per lead only; never touches the confirmed `RecoveryBatch` or banner count.
    pub fn merge_resume_outcomes(&self, response: &v1::ResumeAllResponse) {
        let mut state = self.inner.state.lock();
        let outcomes = Arc::make_mut(&mut state.view.recovery_outcomes);
        for outcome in &response.outcomes {
            outcomes.insert(
                (response.recovery_id.clone(), outcome.lead_id.clone()),
                outcome.clone(),
            );
        }
        self.inner.publish(&mut state);
    }

    pub fn list_recovery_leads(
        &self,
        request: v1::ListRecoveryLeadsRequest,
    ) -> Rpc<v1::ListRecoveryLeadsResponse> {
        let inner = self.inner.clone();
        Box::pin(async move {
            let response = inner.client.list_recovery_leads(request).await?;
            let mut state = inner.state.lock();
            let leads = Arc::make_mut(&mut state.view.recovery_leads);
            for lead in &response.leads {
                leads.insert(
                    (lead.recovery_id.clone(), lead.lead_id.clone()),
                    lead.clone(),
                );
            }
            inner.publish(&mut state);
            Ok(response)
        })
    }

    /// Submits one bounded group under one key; a lost reply replays the same key to read the durable result.
    pub fn resume_all(
        &self,
        recovery_id: &str,
        lead_ids: Vec<String>,
    ) -> Rpc<v1::ResumeAllResponse> {
        self.resume_all_with(group_request(recovery_id, lead_ids))
    }

    /// A failed refresh is only logged: the leads were resumed, and events bring the confirmed batch too.
    pub fn resume_all_with(&self, request: v1::ResumeAllRequest) -> Rpc<v1::ResumeAllResponse> {
        let store = self.clone();
        Box::pin(async move {
            let response = store.submit_group(request).await?;
            if let Err(error) = store.refresh_recovery().await {
                tracing::warn!(%error, "recovery batches could not be read after a resume");
            }
            Ok(response)
        })
    }

    fn submit_group(&self, request: v1::ResumeAllRequest) -> Rpc<v1::ResumeAllResponse> {
        let store = self.clone();
        Box::pin(async move {
            let intent = PendingIntent {
                client_request_id: request.idempotency_key.clone(),
                method: "resume_all".to_owned(),
                payload: prost::Message::encode_to_vec(&request),
            };
            let mut batch = LocalBatch::new(store.inner.scope.clone());
            batch.put_intents.push(intent);
            store.inner.storage.commit(batch).await?;
            let response = match store.inner.client.resume_all(request.clone()).await {
                Err(error) if error.is_transport() => {
                    store.inner.client.resume_all(request.clone()).await?
                }
                other => other?,
            };
            let mut batch = LocalBatch::new(store.inner.scope.clone());
            batch.remove_intents.push(request.idempotency_key.clone());
            store.inner.storage.commit(batch).await?;
            store.merge_resume_outcomes(&response);
            Ok(response)
        })
    }

    pub fn list_recovery_outcomes(
        &self,
        request: v1::ListRecoveryOutcomesRequest,
    ) -> Rpc<v1::ResumeAllResponse> {
        let store = self.clone();
        Box::pin(async move {
            let response = store.inner.client.list_recovery_outcomes(request).await?;
            store.merge_resume_outcomes(&response);
            Ok(response)
        })
    }

    /// Explicit Retry: refresh membership and resume only unresolved leads with fresh keys.
    pub fn retry_unresolved(&self, recovery_id: &str) -> Rpc<ResumedRecovery> {
        let store = self.clone();
        let recovery_id = recovery_id.to_owned();
        Box::pin(async move {
            let batches = store.list_recovery_batches(Some(&recovery_id)).await?;
            if !batches.rows.iter().any(|b| b.recovery_id == recovery_id) {
                return Err(if batches.complete {
                    ClientError::NotFound(format!("recovery {recovery_id}"))
                } else {
                    ClientError::InvalidPageCut("the list of recovery batches never ended".into())
                });
            }
            let mut unresolved = Vec::new();
            let mut token = String::new();
            loop {
                let page = store
                    .list_recovery_leads(v1::ListRecoveryLeadsRequest {
                        recovery_id: recovery_id.clone(),
                        page: Some(v1::PageRequest {
                            page_size: 0,
                            page_token: token,
                        }),
                    })
                    .await?;
                unresolved.extend(
                    page.leads
                        .into_iter()
                        .filter(|l| l.unresolved)
                        .map(|l| l.lead_id),
                );
                let info = page.page_info.unwrap_or_default();
                if !info.has_more {
                    break;
                }
                token = info.next_page_token;
            }
            let mut groups = Vec::new();
            let mut refused = None;
            for leads in unresolved.chunks(RESUME_GROUP) {
                let request = group_request(&recovery_id, leads.to_vec());
                match store.submit_group(request).await {
                    Ok(response) => groups.push(response),
                    Err(error) => {
                        refused = Some(error);
                        break;
                    }
                }
            }
            let refresh = if unresolved.is_empty() {
                Ok(())
            } else {
                store.refresh_recovery().await
            };
            if let Err(error) = &refresh {
                tracing::warn!(%error, "recovery batches could not be read after a resume");
            }
            match refused {
                Some(error) => Err(error),
                None => Ok(ResumedRecovery { groups, refresh }),
            }
        })
    }

    /// Every page, or those up to the batch `wanted`, because the host has no call for one batch.
    async fn list_recovery_batches(
        &self,
        wanted: Option<&str>,
    ) -> Result<PagedList<v1::RecoveryBatch>, ClientError> {
        let client = &self.inner.client;
        collect_pages(MAX_LIST_PAGES, usize::MAX, None, |token, size| {
            let window = v1::Window {
                target: Some(self.target()),
                ..Default::default()
            };
            let call = client.list_recovery_batches(v1::ListRecoveryBatchesRequest {
                window: with_page(Some(window), token, size),
            });
            async move {
                let page = call.await?;
                let is_found = page.rows.iter().any(|b| Some(&*b.recovery_id) == wanted);
                Ok((page.rows, page.page.filter(|_| !is_found)))
            }
        })
        .await
    }

    /// Re-reads the confirmed recovery batches; stale revisions never overwrite newer ones.
    pub fn refresh_recovery(&self) -> Rpc<()> {
        let store = self.clone();
        Box::pin(async move {
            let batches = store.list_recovery_batches(None).await?;
            if !batches.complete {
                let rows = batches.rows.len();
                tracing::warn!(rows, "the list of recovery batches never ended");
            }
            let mut state = store.inner.state.lock();
            for batch in batches.rows {
                state.view.apply_recovery_batch(batch);
            }
            store.inner.publish(&mut state);
            Ok(())
        })
    }
}

fn group_request(recovery_id: &str, lead_ids: Vec<String>) -> v1::ResumeAllRequest {
    v1::ResumeAllRequest {
        recovery_id: recovery_id.to_owned(),
        lead_ids,
        idempotency_key: akort_proto::new_request_id(),
    }
}
