use crate::client::{
    Rpc, list_tab_bindings_request, list_thread_read_grants_request, mint_bridge_token_request,
};
use crate::command::Command;
use crate::store::bounded::BoundedRow;
use crate::store::listing::{MAX_LIST_PAGES, collect_pages};
use crate::store::publish::dispatch;
use crate::store::{AkortStore, PagedList};
use crate::v1;

impl AkortStore {
    pub fn refresh_thread_read_grants(&self) -> Rpc<PagedList<v1::ThreadReadGrant>> {
        self.list_thread_read_grants_page(None)
    }

    pub fn refresh_thread_read_grants_from(
        &self,
        page_token: &str,
    ) -> Rpc<PagedList<v1::ThreadReadGrant>> {
        self.list_thread_read_grants_page(Some(page_token.to_owned()))
    }

    fn list_thread_read_grants_page(
        &self,
        start: Option<String>,
    ) -> Rpc<PagedList<v1::ThreadReadGrant>> {
        let inner = self.inner.clone();
        let window = self.list_window();
        Box::pin(async move {
            let generation = inner.state.lock().begin_refresh();
            let client = inner.client.clone();
            let listed = collect_pages(
                MAX_LIST_PAGES,
                v1::ThreadReadGrant::MAX_ROWS,
                start.as_deref(),
                |token, size| {
                    let call = client.list_thread_read_grants(list_thread_read_grants_request(
                        window(token, size),
                    ));
                    async move { call.await.map(|r| (r.rows, r.page)) }
                },
            )
            .await?;
            Ok(inner.install_listed(
                "thread_read_grants",
                generation,
                |v| &mut v.thread_read_grants,
                listed,
                start.is_none(),
            ))
        })
    }

    pub fn refresh_tab_bindings(&self) -> Rpc<PagedList<v1::BrowserTabBinding>> {
        self.list_tab_bindings_page(None)
    }

    pub fn refresh_tab_bindings_from(
        &self,
        page_token: &str,
    ) -> Rpc<PagedList<v1::BrowserTabBinding>> {
        self.list_tab_bindings_page(Some(page_token.to_owned()))
    }

    fn list_tab_bindings_page(
        &self,
        start: Option<String>,
    ) -> Rpc<PagedList<v1::BrowserTabBinding>> {
        let inner = self.inner.clone();
        let window = self.list_window();
        Box::pin(async move {
            let generation = inner.state.lock().begin_refresh();
            let client = inner.client.clone();
            let listed = collect_pages(
                MAX_LIST_PAGES,
                v1::BrowserTabBinding::MAX_ROWS,
                start.as_deref(),
                |token, size| {
                    let call =
                        client.list_tab_bindings(list_tab_bindings_request(window(token, size)));
                    async move { call.await.map(|r| (r.rows, r.page)) }
                },
            )
            .await?;
            Ok(inner.install_listed(
                "tab_bindings",
                generation,
                |v| &mut v.tab_bindings,
                listed,
                start.is_none(),
            ))
        })
    }

    /// Guards `policy.policy_revision` via `meta.expected_revision` (revisions start at 1).
    pub fn set_model_approval_policy(&self, policy: v1::ModelApprovalPolicy) -> Rpc<v1::Receipt> {
        let expected_revision = policy.policy_revision;
        self.submit_built(Command::set_model_approval_policy(
            self.meta(self.target(), expected_revision),
            policy,
        ))
    }

    pub fn approve_model(
        &self,
        request_id: &str,
        binding: v1::ModelApprovalBinding,
    ) -> Rpc<v1::Receipt> {
        let (target, revision) = self.request_target(request_id);
        self.submit_built(Command::approve_model(
            self.meta(target, revision),
            request_id,
            binding,
        ))
    }

    pub fn deny_model(&self, request_id: &str) -> Rpc<v1::Receipt> {
        let (target, revision) = self.request_target(request_id);
        self.submit_built(Command::deny_model(self.meta(target, revision), request_id))
    }

    pub fn answer_browser_origin_approval(
        &self,
        request_id: &str,
        decision: v1::ApprovalDecision,
    ) -> Rpc<v1::Receipt> {
        let (target, revision) = self.request_target(request_id);
        self.submit_built(Command::answer_browser_origin_approval(
            self.meta(target, revision),
            request_id,
            decision,
        ))
    }

    pub fn create_thread_read_grant(
        &self,
        thread_id: &str,
        grantee_id: &str,
        grantee_kind: v1::ThreadReadGranteeKind,
    ) -> Rpc<v1::Receipt> {
        self.submit_built(Command::create_thread_read_grant(
            self.meta(self.thread_target(thread_id), 0),
            thread_id,
            grantee_id,
            grantee_kind,
        ))
    }

    pub fn revoke_thread_read_grant(&self, grant_id: &str) -> Rpc<v1::Receipt> {
        self.submit_built(Command::revoke_thread_read_grant(
            self.meta(self.target(), 0),
            grant_id,
        ))
    }

    pub fn bind_tab(&self, binding: v1::BrowserTabBinding) -> Rpc<v1::Receipt> {
        let target = match binding.mission_id.as_str() {
            "" => self.target(),
            mission_id => self.mission_target(mission_id),
        };
        self.submit_built(Command::bind_tab(self.meta(target, 0), binding))
    }

    pub fn unbind_tab(&self, binding_id: &str) -> Rpc<v1::Receipt> {
        self.submit_built(Command::unbind_tab(self.meta(self.target(), 0), binding_id))
    }

    pub fn revoke_bridge_token(&self, token_id: &str) -> Rpc<v1::Receipt> {
        self.submit_built(Command::revoke_bridge_token(
            self.meta(self.target(), 0),
            token_id,
        ))
    }

    /// Mints a bridge token; this is a direct call, so the request carries its own fresh identity.
    pub fn mint_bridge_token(
        &self,
        profile_id: &str,
        ttl_secs: Option<u32>,
    ) -> Rpc<v1::MintBridgeTokenResponse> {
        let meta = Some(v1::CommandMeta {
            client_request_id: akort_proto::new_request_id(),
            target: Some(self.target()),
            expected_revision: 0,
            device_id: self.inner.scope.device_id.clone(),
        });
        let request = mint_bridge_token_request(meta, profile_id, ttl_secs);
        dispatch(request, |request| {
            self.inner.client.mint_bridge_token(request)
        })
    }
}
