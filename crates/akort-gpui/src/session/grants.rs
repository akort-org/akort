//! Model approvals, browser bridge tabs, adoption and cross-read grants.

use akort_client::Rpc;
use gpui::Context;

use super::{DesktopSession, sorted_model_approval_policies, sorted_thread_read_grants};
use crate::v1;

/// Wave 4 seam: Wave 4 rows are not streamed as row deltas, so each mutation refreshes its collection on success.
impl DesktopSession {
    // ---- Wave 4 selectors ------------------------------------------------

    pub fn model_approval_policy(
        &self,
        role_key: &str,
        model_key: &str,
    ) -> Option<&v1::ModelApprovalPolicy> {
        self.snapshot
            .model_approval_policies
            .get(&(role_key.to_owned(), model_key.to_owned()))
    }

    pub fn model_approval_policies(&self) -> Vec<&v1::ModelApprovalPolicy> {
        sorted_model_approval_policies(&self.snapshot)
    }

    pub fn open_model_approvals(&self) -> Vec<(&v1::OwnerRequest, &v1::ModelApprovalBody)> {
        self.snapshot.open_model_approvals()
    }

    pub fn open_browser_origin_approvals(
        &self,
    ) -> Vec<(&v1::OwnerRequest, &v1::BrowserOriginApprovalBody)> {
        self.snapshot.open_browser_origin_approvals()
    }

    pub fn tab_bindings_for_mission(&self, mission_id: &str) -> Vec<&v1::BrowserTabBinding> {
        self.snapshot.tab_bindings_for_mission(mission_id)
    }

    pub fn tab_bindings_for_actor(&self, actor_id: &str) -> Vec<&v1::BrowserTabBinding> {
        self.snapshot.tab_bindings_for_actor(actor_id)
    }

    pub fn plan_adoption(&self, node_id: &str) -> Option<&v1::PlanAdoption> {
        self.snapshot.plan_adoption(node_id)
    }

    pub fn plan_adoptions(&self) -> Vec<&v1::PlanAdoption> {
        self.snapshot.live_plan_adoptions()
    }

    pub fn adoptions_for_agent(&self, agent_id: &str) -> Vec<&v1::PlanAdoption> {
        self.snapshot.adoptions_for_agent(agent_id)
    }

    pub fn thread_read_grants(&self) -> Vec<&v1::ThreadReadGrant> {
        sorted_thread_read_grants(&self.snapshot)
    }

    pub fn active_thread_read_grants(&self, thread_id: &str) -> Vec<&v1::ThreadReadGrant> {
        self.snapshot.active_thread_read_grants(thread_id)
    }

    pub fn thread_read_grants_for_grantee(&self, grantee_id: &str) -> Vec<&v1::ThreadReadGrant> {
        self.snapshot.thread_read_grants_for_grantee(grantee_id)
    }

    // ---- Wave 4 model approvals & browser bridge -------------------------

    pub fn refresh_model_approval_policy(
        &mut self,
        role_key: &str,
        model_key: &str,
        cx: &mut Context<Self>,
    ) {
        let rpc = self.store.model_approval_policy(role_key, model_key);
        self.run("refresh model approval policy", rpc, cx, |_, _, _| {});
    }

    pub fn set_model_approval_policy(
        &mut self,
        policy: v1::ModelApprovalPolicy,
        cx: &mut Context<Self>,
    ) {
        let (role_key, model_key) = (policy.role_key.clone(), policy.model_key.clone());
        let rpc = self.store.set_model_approval_policy(policy);
        self.run_receipt("model approval policy", rpc, cx, move |s, _, cx| {
            s.refresh_model_approval_policy(&role_key, &model_key, cx)
        });
    }

    pub fn refresh_tab_bindings(&mut self, cx: &mut Context<Self>) {
        let rpc = self.store.refresh_tab_bindings();
        self.run("refresh tab bindings", rpc, cx, |_, _, _| {});
    }

    pub fn bind_tab(&mut self, binding: v1::BrowserTabBinding, cx: &mut Context<Self>) {
        let rpc = self.store.bind_tab(binding);
        self.run_receipt("bind tab", rpc, cx, |s, _, cx| s.refresh_tab_bindings(cx));
    }

    pub fn unbind_tab(&mut self, binding_id: &str, cx: &mut Context<Self>) {
        let rpc = self.store.unbind_tab(binding_id);
        self.run_receipt("unbind tab", rpc, cx, |s, _, cx| s.refresh_tab_bindings(cx));
    }

    /// Mints a bridge token for a view to display; token details never enter the snapshot.
    pub fn mint_bridge_token(
        &self,
        profile_id: &str,
        ttl_secs: Option<u32>,
    ) -> Rpc<v1::MintBridgeTokenResponse> {
        self.store.mint_bridge_token(profile_id, ttl_secs)
    }

    pub fn revoke_bridge_token(&mut self, token_id: &str, cx: &mut Context<Self>) {
        let rpc = self.store.revoke_bridge_token(token_id);
        self.run_receipt("revoke bridge token", rpc, cx, |s, _, cx| {
            s.refresh_tab_bindings(cx)
        });
    }

    // ---- Wave 4 adoption & cross-read ------------------------------------

    pub fn refresh_lane_inspection(&mut self, node_id: &str, cx: &mut Context<Self>) {
        let rpc = self.store.lane_inspection(node_id);
        self.run("refresh lane inspection", rpc, cx, |_, _, _| {});
    }

    pub fn adopt_agent(&mut self, node_id: &str, agent_id: &str, cx: &mut Context<Self>) {
        let rpc = self.store.adopt_agent(node_id, agent_id);
        let node_id = node_id.to_owned();
        self.run_receipt("adopt agent", rpc, cx, move |s, _, cx| {
            s.refresh_lane_inspection(&node_id, cx)
        });
    }

    pub fn refresh_thread_read_grants(&mut self, cx: &mut Context<Self>) {
        let rpc = self.store.refresh_thread_read_grants();
        self.run("refresh thread read grants", rpc, cx, |_, _, _| {});
    }

    pub fn create_thread_read_grant(
        &mut self,
        thread_id: &str,
        grantee_id: &str,
        grantee_kind: v1::ThreadReadGranteeKind,
        cx: &mut Context<Self>,
    ) {
        let rpc = self
            .store
            .create_thread_read_grant(thread_id, grantee_id, grantee_kind);
        self.run_receipt("grant thread read", rpc, cx, |s, _, cx| {
            s.refresh_thread_read_grants(cx)
        });
    }

    pub fn revoke_thread_read_grant(&mut self, grant_id: &str, cx: &mut Context<Self>) {
        let rpc = self.store.revoke_thread_read_grant(grant_id);
        self.run_receipt("revoke thread read", rpc, cx, |s, _, cx| {
            s.refresh_thread_read_grants(cx)
        });
    }
}
