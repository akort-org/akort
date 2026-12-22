//! App update status, staging and policy.

use akort_client::Rpc;
use gpui::Context;

use super::DesktopSession;
use crate::v1;

impl DesktopSession {
    pub fn update_status(&self) -> Option<&v1::UpdateStatus> {
        self.snapshot.update_status()
    }

    pub fn update_phase(&self) -> Option<v1::UpdatePhase> {
        self.snapshot.update_phase()
    }

    pub fn has_available_update(&self) -> bool {
        self.snapshot.has_available_update()
    }

    pub fn has_staged_update(&self) -> bool {
        self.snapshot.has_staged_update()
    }

    // ---- Wave 4 update service -------------------------------------------

    pub fn refresh_update_status(&mut self, cx: &mut Context<Self>) {
        let rpc = self.store.refresh_update_status();
        self.run("refresh update status", rpc, cx, |_, _, _| {});
    }

    fn run_update_receipt(
        &mut self,
        label: &'static str,
        rpc: Rpc<v1::Receipt>,
        cx: &mut Context<Self>,
    ) {
        self.run_receipt(label, rpc, cx, |s, _, cx| s.refresh_update_status(cx));
    }

    pub fn check_for_update(&mut self, manifest_url: Option<String>, cx: &mut Context<Self>) {
        let rpc = self.store.check_for_update(manifest_url);
        self.run_update_receipt("check for update", rpc, cx);
    }

    pub fn stage_update(&mut self, version: &str, cx: &mut Context<Self>) {
        let rpc = self.store.stage_update(version);
        self.run_update_receipt("stage update", rpc, cx);
    }

    pub fn apply_update(
        &mut self,
        version: &str,
        apply_target: Option<v1::UpdateApplyTarget>,
        drain_mode: Option<v1::UpdateDrainMode>,
        grace_secs: Option<u32>,
        cx: &mut Context<Self>,
    ) {
        let rpc = self
            .store
            .apply_update(version, apply_target, drain_mode, grace_secs);
        self.run_update_receipt("apply update", rpc, cx);
    }

    pub fn cancel_update(&mut self, version: Option<String>, cx: &mut Context<Self>) {
        let rpc = self.store.cancel_update(version);
        self.run_update_receipt("cancel update", rpc, cx);
    }

    pub fn set_update_policy(&mut self, policy: v1::UpdatePolicy, cx: &mut Context<Self>) {
        let rpc = self.store.set_update_policy(policy);
        self.run_update_receipt("update policy", rpc, cx);
    }
}
