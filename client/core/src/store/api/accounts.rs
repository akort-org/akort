use std::sync::Arc;

use zeroize::Zeroizing;

use crate::client::{Rpc, get_model_approval_policy_request, list_account_sources_request};
use crate::command::Command;
use crate::store::account_listing::list_account_sources;
use crate::store::bounded::{check_row, rid, rrev, upsert};
use crate::store::listing::{ListReport, ListSource, MAX_LIST_PAGES, collect_pages};
use crate::store::provider_rows::admit_scan;
use crate::store::{AkortStore, PagedList, ProviderListing};
use crate::{staging, v1};

impl AkortStore {
    pub fn set_account_status(
        &self,
        harness_id: &str,
        account_id: &str,
        status: v1::AccountLifecycleStatus,
        drain_policy: v1::AccountDrainPolicy,
    ) -> Rpc<v1::Receipt> {
        self.submit(Command::SetAccountStatus(v1::SetAccountStatusRequest {
            harness_id: harness_id.to_owned(),
            account_id: account_id.to_owned(),
            status: Some(status as i32),
            drain_policy: Some(drain_policy as i32),
            idempotency_key: String::new(),
        }))
    }

    /// Stages the ordered chain and stores the policy; the reducer never chooses an account.
    pub fn set_fallback_policy(
        &self,
        policy: v1::FallbackPolicy,
        entries: Vec<v1::FallbackEntry>,
    ) -> Rpc<v1::Receipt> {
        let store = self.clone();
        Box::pin(async move {
            let revision = policy.r#ref.as_ref().map_or(0, |r| r.revision);
            let entries_ref = if entries.is_empty() {
                None
            } else {
                Some(
                    store
                        .stage(
                            v1::StagePurpose::FallbackChain,
                            staging::encode_rows(&entries),
                        )
                        .await?,
                )
            };
            let request = v1::SetFallbackPolicyRequest {
                meta: store.meta(store.target(), revision),
                policy: Some(policy),
                entries_ref,
            };
            store.submit(Command::SetFallbackPolicy(request)).await
        })
    }

    pub fn refresh_account_sources(&self) -> Rpc<PagedList<v1::AccountSource>> {
        self.list_account_sources_page(None)
    }

    pub fn refresh_harnesses(&self) -> Rpc<PagedList<v1::Harness>> {
        let inner = self.inner.clone();
        let window = self.list_window();
        Box::pin(async move {
            let generation = inner.state.lock().begin_refresh();
            let client = inner.client.clone();
            let listed = collect_pages(MAX_LIST_PAGES, usize::MAX, None, |token, size| {
                let call = client.list_harnesses(v1::ListHarnessesRequest {
                    window: Some(window(token, size)),
                });
                async move { call.await.map(|r| (r.rows, r.page)) }
            })
            .await?;
            let mut state = inner.state.lock();
            if state.accept_generation("harnesses", generation) {
                let replace = listed.complete && !state.has_newer_scoped("harnesses", generation);
                if replace {
                    Arc::make_mut(&mut state.view.harnesses).clear();
                }
                for harness in &listed.rows {
                    let id = if rid(&harness.r#ref).is_empty() {
                        harness.harness_key.clone()
                    } else {
                        rid(&harness.r#ref).to_owned()
                    };
                    let rev = rrev(&harness.r#ref);
                    upsert(&mut state.view.harnesses, &id, rev, harness.clone(), |x| {
                        rrev(&x.r#ref)
                    });
                }
                let report = ListReport::new("harnesses", &listed);
                state.note_list(report, ListSource::refresh(generation));
                inner.publish(&mut state);
            }
            Ok(listed)
        })
    }

    pub fn refresh_account_sources_from(
        &self,
        page_token: &str,
    ) -> Rpc<PagedList<v1::AccountSource>> {
        self.list_account_sources_page(Some(page_token.to_owned()))
    }

    fn list_account_sources_page(
        &self,
        start: Option<String>,
    ) -> Rpc<PagedList<v1::AccountSource>> {
        let inner = self.inner.clone();
        let window = self.list_window();
        Box::pin(async move {
            let generation = inner.state.lock().begin_refresh();
            let listing =
                list_account_sources(inner.client.as_ref(), start.as_deref(), window).await;
            inner.show_provider_listing(generation, listing.providers);
            let (listed, accounts_root) = listing.sources?;
            inner.state.lock().view.set_accounts_root(accounts_root);
            Ok(inner.install_listed(
                "account_sources",
                generation,
                |v| &mut v.account_sources,
                listed,
                start.is_none(),
            ))
        })
    }

    /// Asks the host to look for logins on its machine; `None` when it ran no scan. Account rows stay as they are.
    pub fn scan_local_logins(&self) -> Rpc<Option<v1::LocalLoginScan>> {
        let inner = self.inner.clone();
        // The rows of this page are not used, so one is enough.
        let window = self.list_window()(String::new(), 1);
        Box::pin(async move {
            let generation = inner.state.lock().begin_refresh();
            let request = v1::ListAccountSourcesRequest {
                scan_local_logins: true,
                ..list_account_sources_request(window)
            };
            let answer = inner.client.list_account_sources(request).await;
            let (listing, answer) = ProviderListing::take_from_first_page(answer);
            let is_denied = matches!(listing, Some(ProviderListing::Denied));
            inner.show_provider_listing(generation, listing);
            if is_denied {
                return Ok(None);
            }
            let scan = answer?.local_logins;
            if scan.is_none() {
                tracing::warn!(
                    event = "local_login_scan_missing",
                    "the host answered without the scan it was asked for"
                );
            }
            Ok(scan.map(admit_scan))
        })
    }

    pub fn model_approval_policy(
        &self,
        role_key: &str,
        model_key: &str,
    ) -> Rpc<v1::ModelApprovalPolicy> {
        let inner = self.inner.clone();
        let request = get_model_approval_policy_request(self.target(), role_key, model_key);
        let key = format!("model_policy:{role_key}/{model_key}");
        Box::pin(async move {
            let request = request?;
            let generation = inner.state.lock().begin_refresh();
            let policy = inner.client.get_model_approval_policy(request).await?;
            inner.reduce_fresh(&key, generation, check_row(&policy), |view| {
                view.apply_model_approval_policy(policy.clone())
            })?;
            Ok(policy)
        })
    }

    /// Reads every fallback policy again; a late older reply never replaces a newer revision.
    pub fn refresh_policies(&self) -> Rpc<PagedList<v1::FallbackPolicy>> {
        let inner = self.inner.clone();
        let window = self.list_window();
        Box::pin(async move {
            let generation = inner.state.lock().begin_refresh();
            let client = inner.client.clone();
            let listed = collect_pages(MAX_LIST_PAGES, usize::MAX, None, |token, size| {
                let call = client.list_policies(v1::ListPoliciesRequest {
                    window: Some(window(token, size)),
                });
                async move { call.await.map(|r| (r.rows, r.page)) }
            })
            .await?;
            let mut state = inner.state.lock();
            for policy in &listed.rows {
                let (id, rev) = (rid(&policy.r#ref).to_owned(), rrev(&policy.r#ref));
                upsert(&mut state.view.policies, &id, rev, policy.clone(), |x| {
                    rrev(&x.r#ref)
                });
            }
            let report = ListReport::new("policies", &listed);
            state.note_list(report, ListSource::refresh(generation));
            inner.publish(&mut state);
            Ok(listed)
        })
    }

    pub fn add_account_source(&self, source: v1::AccountSource) -> Rpc<v1::Receipt> {
        self.add_account_source_with_import(source, None)
    }

    pub fn add_account_source_with_import(
        &self,
        source: v1::AccountSource,
        import_source_path: Option<String>,
    ) -> Rpc<v1::Receipt> {
        self.submit_built(Command::add_account_source_with_import(
            self.meta(self.target(), 0),
            source,
            import_source_path,
        ))
    }

    /// Adds the account `provider_key` offers without a login; the host gives it its id and its home.
    pub fn add_keyless_account(
        &self,
        provider_key: &str,
        label: &str,
        priority: u32,
    ) -> Rpc<v1::Receipt> {
        let source = v1::AccountSource {
            kind: Some(v1::AccountSourceKind::Local as i32),
            harness_key: provider_key.to_owned(),
            label: label.to_owned(),
            priority,
            enabled: true,
            upstream_identity: format!("local:{provider_key}:keyless"),
            refresh_owner: Some(v1::AccountRefreshOwner::LocalHarness as i32),
            generation: 1,
            ..Default::default()
        };
        let meta = self.meta(self.target(), 0);
        let command = Command::add_account_source_with_import(meta, source, None);
        self.submit_built(command.map(|mut command| {
            if let Command::AddAccountSource(request) = &mut command {
                request.keyless = true;
            }
            command
        }))
    }

    /// Stores one key of a CLIProxy account and gives its reference. Not a `Command`: a key must reach no outbox, log or draft.
    pub fn store_account_secret(
        &self,
        provider_key: &str,
        source_id: &str,
        kind: v1::AccountSecretKind,
        mut secret: Zeroizing<Vec<u8>>,
    ) -> Rpc<String> {
        let request = v1::StoreAccountSecretRequest {
            provider_key: provider_key.to_owned(),
            source_id: source_id.to_owned(),
            kind: Some(kind as i32),
            secret: std::mem::take(&mut *secret),
        };
        let stored = self.inner.client.store_account_secret(request);
        Box::pin(async move { Ok(stored.await?.secret_ref) })
    }

    pub fn update_account_source(&self, source: v1::AccountSource) -> Rpc<v1::Receipt> {
        self.submit_built(Command::update_account_source(
            self.meta(self.target(), 0),
            source,
        ))
    }

    pub fn remove_account_source(&self, source_id: &str) -> Rpc<v1::Receipt> {
        self.submit_built(Command::remove_account_source(
            self.meta(self.target(), 0),
            source_id,
        ))
    }

    pub fn reorder_account_sources(
        &self,
        harness_key: &str,
        source_ids: Vec<String>,
    ) -> Rpc<v1::Receipt> {
        self.submit_built(Command::reorder_account_sources(
            self.meta(self.target(), 0),
            harness_key,
            source_ids,
        ))
    }

    pub fn launch_local_account_login(
        &self,
        source_id: &str,
        provider_key: &str,
        login_profile: Option<String>,
        callback_uri: Option<String>,
    ) -> Rpc<v1::Receipt> {
        self.submit_built(Command::launch_local_account_login(
            self.meta(self.target(), 0),
            source_id,
            provider_key,
            login_profile,
            callback_uri,
        ))
    }

    /// Signs in a new account called `account_name`. It joins `account_sources` as
    /// [`akort_accounts::account_name::named_account`]'s id only after the provider's login succeeds.
    pub fn launch_named_account_login(
        &self,
        provider_key: &str,
        account_name: &str,
    ) -> Rpc<v1::Receipt> {
        self.submit_built(Command::launch_named_account_login(
            self.meta(self.target(), 0),
            provider_key,
            account_name,
        ))
    }
}
