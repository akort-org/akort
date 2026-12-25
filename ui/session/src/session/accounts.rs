//! Accounts, account sources, harness login and routing fallback.

use akort_client::{Rpc, StoreSnapshot};
use gpui::Context;

use super::{
    AccountCopyFailure, AccountCopyRequest, AccountCopyState, DesktopSession, ManagementView,
    OnboardingStep, ReceiptOutcome, classify_receipt, sorted_account_sources,
};
use crate::providers::{descriptor, hooks};
use crate::v1;

/// The host answers a missing hook with the same code as a bad login, so its own list tells them apart.
fn lacks_hook(snapshot: &StoreSnapshot, provider: &str, kind: v1::AccountSourceKind) -> bool {
    descriptor(snapshot, provider)
        .map(hooks)
        .is_some_and(|hooks| match kind {
            v1::AccountSourceKind::Local => !hooks.auth_import,
            v1::AccountSourceKind::Custom => !hooks.endpoint,
            _ => false,
        })
}

impl AccountCopyState {
    /// What the host's answer to one added account means; the raw reason only goes to the log.
    pub fn of_receipt(
        snapshot: &StoreSnapshot,
        provider: &str,
        kind: v1::AccountSourceKind,
        requested_id: String,
        receipt: &v1::Receipt,
    ) -> Self {
        let account_of = |row: Option<&v1::Ref>| {
            row.filter(|r| matches!(r.kind.as_str(), "account_source" | "account_sources"))
                .map(|r| r.id.clone())
                .filter(|id| !id.is_empty())
        };
        let reason = match classify_receipt("copy login", receipt) {
            ReceiptOutcome::Completed => {
                return AccountCopyState::Added {
                    account_id: account_of(receipt.result.as_ref()).unwrap_or(requested_id),
                };
            }
            ReceiptOutcome::Accepted => "accepted without completion".to_owned(),
            ReceiptOutcome::Rejected(reason) | ReceiptOutcome::Failed(reason) => reason,
        };
        tracing::warn!(provider, %reason, "the host did not add the account");
        let issue = receipt.issue.as_ref();
        let code = issue
            .and_then(|issue| issue.code)
            .and_then(|code| v1::IssueCode::try_from(code).ok());
        let failure = match code {
            Some(v1::IssueCode::GateBlocked) => {
                if let Some(account_id) = account_of(issue.and_then(|i| i.blockers.as_ref())) {
                    return AccountCopyState::AlreadyConnected { account_id };
                }
                AccountCopyFailure::Unknown
            }
            Some(v1::IssueCode::InvalidArgument) if lacks_hook(snapshot, provider, kind) => {
                AccountCopyFailure::Unsupported
            }
            Some(v1::IssueCode::InvalidArgument) => AccountCopyFailure::NoLogin,
            Some(v1::IssueCode::RevisionConflict) => AccountCopyFailure::NameTaken,
            Some(v1::IssueCode::PermissionDenied) => AccountCopyFailure::NotAllowed,
            Some(v1::IssueCode::Unsupported) => AccountCopyFailure::Unsupported,
            _ => AccountCopyFailure::Unknown,
        };
        AccountCopyState::Failed(failure)
    }
}

impl DesktopSession {
    pub fn reconnect_account(
        &mut self,
        harness_key: &str,
        account_id: &str,
        pool_key: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let rpc = self
            .store
            .connect_account(harness_key, account_id, pool_key.as_deref());
        self.run_receipt_with_toast(
            "reconnect account",
            rpc,
            Some("Account reconnect recorded locally"),
            cx,
            |_, _, _| {},
        );
    }

    pub fn set_account_status(
        &mut self,
        harness_id: &str,
        account_id: &str,
        status: v1::AccountLifecycleStatus,
        drain_policy: v1::AccountDrainPolicy,
        cx: &mut Context<Self>,
    ) {
        let rpc = self
            .store
            .set_account_status(harness_id, account_id, status, drain_policy);
        self.run_receipt("account status", rpc, cx, |_, _, _| {});
    }

    pub fn set_fallback_policy(
        &mut self,
        policy: v1::FallbackPolicy,
        entries: Vec<v1::FallbackEntry>,
        cx: &mut Context<Self>,
    ) {
        let rpc = self.store.set_fallback_policy(policy, entries);
        self.run_receipt("fallback policy", rpc, cx, |_, _, _| {});
    }

    pub fn account_sources(&self) -> Vec<&v1::AccountSource> {
        sorted_account_sources(&self.snapshot)
    }

    pub fn account_sources_for_harness(&self, harness_key: &str) -> Vec<&v1::AccountSource> {
        self.snapshot.account_sources_for_harness(harness_key)
    }

    pub fn account_source_status(
        &self,
        source_id: &str,
    ) -> Option<akort_client::AccountSourceStatus<'_>> {
        self.snapshot.account_source_status(source_id)
    }

    // ---- Wave 4 account sources ------------------------------------------

    pub fn refresh_account_sources(&mut self, cx: &mut Context<Self>) {
        let rpc = self.store.refresh_account_sources();
        self.run("refresh account sources", rpc, cx, |_, _, _| {});
    }

    pub fn refresh_harnesses(&mut self, cx: &mut Context<Self>) {
        let rpc = self.store.refresh_harnesses();
        self.run("refresh harnesses", rpc, cx, |_, _, _| {});
    }

    /// Copies the logins one after another and keeps a result per row.
    /// `advance` opens once all of them are added and no earlier row is left failed.
    pub fn copy_onboarding_accounts(
        &mut self,
        requests: Vec<AccountCopyRequest>,
        advance: Option<OnboardingStep>,
        cx: &mut Context<Self>,
    ) {
        if self.onboarding_accounts_batch.running || requests.is_empty() {
            return;
        }
        let origin = self.active_management;
        self.onboarding_accounts_batch_seq = self.onboarding_accounts_batch_seq.wrapping_add(1);
        let batch_seq = self.onboarding_accounts_batch_seq;
        self.onboarding_accounts_batch.running = true;
        let row_ids: Vec<String> = requests.iter().map(|r| r.row_id.clone()).collect();
        for row_id in &row_ids {
            self.onboarding_accounts_batch
                .set(row_id, AccountCopyState::Copying);
        }
        cx.notify();

        let store = self.store.clone();
        let rt = self.rt.clone();
        cx.spawn(async move |this, cx| {
            for request in requests {
                let AccountCopyRequest {
                    row_id,
                    source,
                    import_source_path,
                } = request;
                let provider = source.harness_key.clone();
                let account_id = source.r#ref.as_ref().map_or_else(String::new, |r| r.id.clone());
                let rpc = store.add_account_source_with_import(source, import_source_path);
                let state = match rt.spawn(rpc).await {
                    Ok(Ok(receipt)) => AccountCopyState::of_receipt(
                        &store.snapshot(),
                        &provider,
                        v1::AccountSourceKind::Local,
                        account_id,
                        &receipt,
                    ),
                    Ok(Err(error)) => {
                        tracing::warn!(%provider, %error, "a login was not copied");
                        AccountCopyState::Failed(if error.is_transport() {
                            AccountCopyFailure::NoAnswer
                        } else {
                            AccountCopyFailure::Unknown
                        })
                    }
                    Err(error) => {
                        tracing::warn!(%provider, %error, "a login was not copied");
                        AccountCopyState::Failed(AccountCopyFailure::Unknown)
                    }
                };
                let alive = this.update(cx, |session, cx| {
                    let current = session.onboarding_accounts_batch_seq == batch_seq;
                    if current {
                        session.onboarding_accounts_batch.set(&row_id, state);
                        cx.notify();
                    }
                    current
                });
                if !matches!(alive, Ok(true)) {
                    return;
                }
            }

            let refreshed = rt.spawn(async move {
                if let Err(error) = store.refresh_account_sources().await {
                    tracing::warn!(%error, "the new accounts were not read back");
                }
                if let Err(error) = store.refresh_harnesses().await {
                    tracing::warn!(%error, "the providers were not read back after adding accounts");
                }
            });
            if let Err(error) = refreshed.await {
                tracing::warn!(%error, "reading back the new accounts stopped early");
            }

            this.update(cx, |session, cx| {
                if session.onboarding_accounts_batch_seq != batch_seq {
                    return;
                }
                session.apply_store_snapshot(session.store.snapshot(), cx);
                let batch = &mut session.onboarding_accounts_batch;
                batch.running = false;
                let added = |id: &String| {
                    matches!(batch.state(id), Some(AccountCopyState::Added { .. }))
                };
                let any_failed = batch
                    .copies
                    .iter()
                    .any(|copy| matches!(copy.state, AccountCopyState::Failed(_)));
                if let Some(step) = advance
                    && row_ids.iter().all(added)
                    && !any_failed
                    && session.active_management == origin
                    && matches!(origin, Some(ManagementView::Onboarding(_)))
                {
                    session.active_management = Some(ManagementView::Onboarding(step));
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn run_account_source_receipt(
        &mut self,
        label: &'static str,
        rpc: Rpc<v1::Receipt>,
        cx: &mut Context<Self>,
    ) {
        self.run_receipt(label, rpc, cx, |s, _, cx| s.refresh_account_sources(cx));
    }

    pub fn add_account_source(&mut self, source: v1::AccountSource, cx: &mut Context<Self>) {
        let rpc = self.store.add_account_source(source);
        self.run_account_source_receipt("add account source", rpc, cx);
    }

    pub fn add_named_account_source(
        &mut self,
        mut source: v1::AccountSource,
        import_source_path: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.is_shadow()
            && source.kind == Some(v1::AccountSourceKind::Local as i32)
            && source.home_path.as_deref().is_none_or(str::is_empty)
        {
            let existing_id = source
                .r#ref
                .as_ref()
                .map(|r| r.id.as_str())
                .filter(|id| !id.is_empty())
                .map(str::to_owned);
            let account_id = existing_id.unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
            if source.r#ref.as_ref().is_none_or(|r| r.id.is_empty()) {
                source.r#ref = Some(v1::Ref {
                    kind: "account_sources".to_owned(),
                    id: account_id.clone(),
                    ..Default::default()
                });
            }
            let derived = format!(
                "/shadow/akort/accounts/{}/{}",
                source.harness_key, account_id
            );
            tracing::debug!(
                harness = %source.harness_key,
                account_id = %account_id,
                home_path = %derived,
                "deriving isolated shadow home_path for local account source"
            );
            source.home_path = Some(derived);
        }
        let rpc = self
            .store
            .add_account_source_with_import(source, import_source_path);
        self.run_account_source_receipt("add account source", rpc, cx);
    }

    pub fn update_account_source(&mut self, source: v1::AccountSource, cx: &mut Context<Self>) {
        let rpc = self.store.update_account_source(source);
        self.run_account_source_receipt("update account source", rpc, cx);
    }

    pub fn remove_account_source(&mut self, source_id: &str, cx: &mut Context<Self>) {
        let rpc = self.store.remove_account_source(source_id);
        self.run_account_source_receipt("remove account source", rpc, cx);
    }

    pub fn reorder_account_sources(
        &mut self,
        harness_key: &str,
        source_ids: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let rpc = self.store.reorder_account_sources(harness_key, source_ids);
        self.run_account_source_receipt("reorder account sources", rpc, cx);
    }

    pub fn launch_local_account_login(
        &mut self,
        source_id: &str,
        provider_key: &str,
        login_profile: Option<String>,
        callback_uri: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let rpc = self.store.launch_local_account_login(
            source_id,
            provider_key,
            login_profile,
            callback_uri,
        );
        self.run_account_source_receipt("launch local account login", rpc, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(code: v1::IssueCode, blocker: Option<&str>) -> AccountCopyState {
        refused_by(&StoreSnapshot::default(), code, blocker)
    }

    fn refused_by(
        snapshot: &StoreSnapshot,
        code: v1::IssueCode,
        blocker: Option<&str>,
    ) -> AccountCopyState {
        let receipt = v1::Receipt {
            phase: Some(v1::ReceiptPhase::Rejected as i32),
            issue: Some(v1::Issue {
                code: Some(code as i32),
                blockers: blocker.map(|kind| v1::Ref {
                    kind: kind.to_owned(),
                    id: "claude-work".to_owned(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let kind = v1::AccountSourceKind::Local;
        AccountCopyState::of_receipt(snapshot, "claude", kind, String::new(), &receipt)
    }

    #[test]
    fn a_login_that_is_already_an_account_is_not_a_failure() {
        use v1::IssueCode::GateBlocked;
        let connected = AccountCopyState::AlreadyConnected {
            account_id: "claude-work".to_owned(),
        };
        assert_eq!(refused(GateBlocked, Some("account_sources")), connected);
        let unknown = AccountCopyState::Failed(AccountCopyFailure::Unknown);
        assert_eq!(refused(GateBlocked, None), unknown);
        assert_eq!(refused(GateBlocked, Some("lease")), unknown);
    }

    #[test]
    fn every_refusal_has_its_own_reason() {
        for (code, failure) in [
            (v1::IssueCode::InvalidArgument, AccountCopyFailure::NoLogin),
            (
                v1::IssueCode::RevisionConflict,
                AccountCopyFailure::NameTaken,
            ),
            (
                v1::IssueCode::PermissionDenied,
                AccountCopyFailure::NotAllowed,
            ),
            (v1::IssueCode::Unsupported, AccountCopyFailure::Unsupported),
            (v1::IssueCode::ProviderFailure, AccountCopyFailure::Unknown),
        ] {
            assert_eq!(refused(code, None), AccountCopyState::Failed(failure));
        }
    }
    #[test]
    fn a_provider_that_takes_no_copied_login_is_unsupported() {
        for (auth_import, failure) in [
            (false, AccountCopyFailure::Unsupported),
            (true, AccountCopyFailure::NoLogin),
        ] {
            let provider = v1::ProviderDescriptor {
                provider_key: "claude".to_owned(),
                hooks: Some(v1::ProviderHooks {
                    auth_import,
                    ..Default::default()
                }),
                ..Default::default()
            };
            let snapshot = StoreSnapshot {
                provider_listing: akort_client::ProviderListing::Ready {
                    providers: vec![provider].into(),
                    dropped: 0,
                },
                ..Default::default()
            };
            assert_eq!(
                refused_by(&snapshot, v1::IssueCode::InvalidArgument, None),
                AccountCopyState::Failed(failure)
            );
        }
    }
}
