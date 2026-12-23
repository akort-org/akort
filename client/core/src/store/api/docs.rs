use crate::client::{
    Rpc, docs_for_files_request, docs_index_request, docs_list_stale_request, docs_read_request,
    docs_search_request,
};
use crate::command::Command;
use crate::store::AkortStore;
use crate::store::publish::dispatch;
use crate::store::validate::non_empty;
use crate::v1;

impl AkortStore {
    /// ⌘K: resolves the scope prefix client-side and pages hits by cursor.
    pub fn search(&self, raw_query: &str, page: v1::PageRequest) -> Rpc<v1::SearchResponse> {
        let (query, kinds) = crate::search::parse_query(raw_query);
        let request = v1::SearchRequest {
            window: Some(v1::Window {
                target: Some(self.target()),
                page: Some(page),
                ..Default::default()
            }),
            query,
            kinds: kinds.into_iter().map(|k| k as i32).collect(),
            context: Some(self.target()),
        };
        self.inner.client.search(request)
    }

    pub(super) fn project_target(&self, project_id: &str) -> v1::Target {
        v1::Target {
            project_id: non_empty(project_id).map(str::to_owned),
            ..self.target()
        }
    }

    fn project_window(&self, project_id: &str, page: v1::PageRequest) -> v1::Window {
        v1::Window {
            target: Some(self.project_target(project_id)),
            page: Some(page),
            ..Default::default()
        }
    }

    pub fn docs_index(
        &self,
        project_id: &str,
        kind: Option<v1::DocKind>,
        page: v1::PageRequest,
    ) -> Rpc<v1::DocsIndexResponse> {
        let request = docs_index_request(self.project_window(project_id, page), kind);
        self.inner.client.docs_index(request)
    }

    pub fn docs_for_files(
        &self,
        project_id: &str,
        paths: Vec<String>,
    ) -> Rpc<v1::DocsForFilesResponse> {
        let request = docs_for_files_request(self.project_target(project_id), paths);
        dispatch(request, |request| self.inner.client.docs_for_files(request))
    }

    pub fn docs_search(
        &self,
        project_id: &str,
        query: &str,
        kind: Option<v1::DocKind>,
        page: v1::PageRequest,
    ) -> Rpc<v1::DocsSearchResponse> {
        let request = docs_search_request(self.project_window(project_id, page), query, kind);
        dispatch(request, |request| self.inner.client.docs_search(request))
    }

    pub fn docs_read(
        &self,
        project_id: &str,
        doc_id: &str,
        toc_only: bool,
        section: Option<String>,
    ) -> Rpc<v1::DocsReadResponse> {
        let request = docs_read_request(self.project_target(project_id), doc_id, toc_only, section);
        dispatch(request, |request| self.inner.client.docs_read(request))
    }

    pub fn docs_list_stale(
        &self,
        project_id: &str,
        page: v1::PageRequest,
    ) -> Rpc<v1::DocsListStaleResponse> {
        let request = docs_list_stale_request(self.project_window(project_id, page));
        self.inner.client.docs_list_stale(request)
    }

    pub fn docs_upsert(
        &self,
        project_id: &str,
        rel_path: &str,
        body: Vec<u8>,
        expected_revision: u64,
    ) -> Rpc<v1::Receipt> {
        let meta = self.meta(self.project_target(project_id), 0);
        self.submit_built(Command::docs_upsert(
            meta,
            rel_path,
            body,
            expected_revision,
        ))
    }

    pub fn docs_mark_verified(
        &self,
        project_id: &str,
        doc_id: &str,
        commit: &str,
    ) -> Rpc<v1::Receipt> {
        let meta = self.meta(self.project_target(project_id), 0);
        self.submit_built(Command::docs_mark_verified(meta, doc_id, commit))
    }

    pub fn docs_rebuild_index(&self, project_id: &str) -> Rpc<v1::Receipt> {
        let meta = self.meta(self.project_target(project_id), 0);
        self.submit(Command::docs_rebuild_index(meta))
    }
}
