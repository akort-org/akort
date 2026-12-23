//! Accounts, account sources, harness login and routing fallback.

use akort_client::Rpc;
use gpui::Context;

use super::{
    DesktopSession, ManagementView, OnboardingBatchPhase, OnboardingBatchState, OnboardingStep,
    require_completed_receipt, sorted_account_sources,
};
use crate::v1;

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

    pub fn reset_onboarding_batches(&mut self) {
        self.onboarding_accounts_batch_seq = self.onboarding_accounts_batch_seq.wrapping_add(1);
        self.onboarding_workspaces_batch_seq = self.onboarding_workspaces_batch_seq.wrapping_add(1);
        self.onboarding_accounts_batch = OnboardingBatchState::default();
        self.onboarding_workspaces_batch = OnboardingBatchState::default();
    }

    pub fn add_named_account_sources_batch(
        &mut self,
        items: Vec<(String, v1::AccountSource, Option<String>)>,
        advance_on_success: Option<OnboardingStep>,
        cx: &mut Context<Self>,
    ) {
        if self.onboarding_accounts_batch.phase == OnboardingBatchPhase::Running {
            return;
        }
        let origin_step = match self.active_management {
            Some(ManagementView::Onboarding(step)) => Some(step),
            _ => None,
        };
        self.onboarding_accounts_batch_seq = self.onboarding_accounts_batch_seq.wrapping_add(1);
        let batch_seq = self.onboarding_accounts_batch_seq;
        if items.is_empty() {
            self.onboarding_accounts_batch = OnboardingBatchState {
                phase: OnboardingBatchPhase::Succeeded,
                total: 0,
                completed: 0,
                succeeded: 0,
                failed: 0,
                errors: Vec::new(),
            };
            if let (Some(origin), Some(step)) = (origin_step, advance_on_success)
                && self.active_management == Some(ManagementView::Onboarding(origin))
            {
                self.active_management = Some(ManagementView::Onboarding(step));
            }
            cx.notify();
            return;
        }
        self.onboarding_accounts_batch = OnboardingBatchState {
            phase: OnboardingBatchPhase::Running,
            total: items.len(),
            completed: 0,
            succeeded: 0,
            failed: 0,
            errors: Vec::new(),
        };
        cx.notify();

        let store = self.store.clone();
        let rt = self.rt.clone();
        cx.spawn(async move |this, cx| {
            for (label, source, import_source_path) in items {
                let item_store = store.clone();
                let item_label = label.clone();
                let outcome = rt
                    .spawn(async move {
                        let receipt = item_store
                            .add_account_source_with_import(source, import_source_path)
                            .await
                            .map_err(|e| format!("{item_label}: {e}"))?;
                        require_completed_receipt(&item_label, &receipt)
                    })
                    .await;
                let step_result = match outcome {
                    Ok(res) => res,
                    Err(join) => Err(format!("{label}: {join}")),
                };
                let alive = this.update(cx, |session, cx| {
                    if session.onboarding_accounts_batch_seq != batch_seq {
                        return false;
                    }
                    session.onboarding_accounts_batch.completed += 1;
                    match step_result {
                        Ok(()) => session.onboarding_accounts_batch.succeeded += 1,
                        Err(reason) => {
                            tracing::warn!(%reason, "onboarding account batch item failed");
                            session.onboarding_accounts_batch.failed += 1;
                            session.onboarding_accounts_batch.errors.push(reason);
                        }
                    }
                    cx.notify();
                    true
                });
                if !matches!(alive, Ok(true)) {
                    return;
                }
            }

            let refresh_store = store.clone();
            let _ = rt
                .spawn(async move {
                    if let Err(error) = refresh_store.refresh_account_sources().await {
                        tracing::warn!(%error, "onboarding account batch refresh_account_sources failed");
                    }
                    if let Err(error) = refresh_store.refresh_harnesses().await {
                        tracing::warn!(%error, "onboarding account batch refresh_harnesses failed");
                    }
                })
                .await;

            this.update(cx, |session, cx| {
                if session.onboarding_accounts_batch_seq != batch_seq {
                    return;
                }
                session.apply_store_snapshot(session.store.snapshot(), cx);
                let ok = session.onboarding_accounts_batch.failed == 0;
                session.onboarding_accounts_batch.phase = if ok {
                    OnboardingBatchPhase::Succeeded
                } else {
                    OnboardingBatchPhase::Failed
                };
                if ok
                    && let (Some(origin), Some(step)) = (origin_step, advance_on_success)
                    && session.active_management == Some(ManagementView::Onboarding(origin))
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
