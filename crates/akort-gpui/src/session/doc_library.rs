//! Reading, searching and writing project docs.

use akort_client::Rpc;
use gpui::Context;

use super::DesktopSession;
use crate::v1;

impl DesktopSession {
    // ---- Remediation DocsService -----------------------------------------

    pub fn docs_index(
        &self,
        project_id: &str,
        kind: Option<v1::DocKind>,
        page: v1::PageRequest,
    ) -> Rpc<v1::DocsIndexResponse> {
        self.store.docs_index(project_id, kind, page)
    }

    pub fn docs_for_files(
        &self,
        project_id: &str,
        paths: Vec<String>,
    ) -> Rpc<v1::DocsForFilesResponse> {
        self.store.docs_for_files(project_id, paths)
    }

    pub fn docs_search(
        &self,
        project_id: &str,
        query: &str,
        kind: Option<v1::DocKind>,
        page: v1::PageRequest,
    ) -> Rpc<v1::DocsSearchResponse> {
        self.store.docs_search(project_id, query, kind, page)
    }

    pub fn docs_read(
        &self,
        project_id: &str,
        doc_id: &str,
        toc_only: bool,
        section: Option<String>,
    ) -> Rpc<v1::DocsReadResponse> {
        self.store.docs_read(project_id, doc_id, toc_only, section)
    }

    pub fn docs_list_stale(
        &self,
        project_id: &str,
        page: v1::PageRequest,
    ) -> Rpc<v1::DocsListStaleResponse> {
        self.store.docs_list_stale(project_id, page)
    }

    pub fn docs_upsert(
        &mut self,
        project_id: &str,
        rel_path: &str,
        body: Vec<u8>,
        expected_revision: u64,
        cx: &mut Context<Self>,
    ) {
        let rpc = self
            .store
            .docs_upsert(project_id, rel_path, body, expected_revision);
        self.run_receipt("upsert doc", rpc, cx, |_, _, _| {});
    }

    pub fn docs_rebuild_index(&mut self, project_id: &str, cx: &mut Context<Self>) {
        let rpc = self.store.docs_rebuild_index(project_id);
        self.run_receipt("rebuild docs index", rpc, cx, |_, _, _| {});
    }
}
