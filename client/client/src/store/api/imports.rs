use crate::client::{Rpc, list_import_items_request};
use crate::command::Command;
use crate::store::bounded::{BoundedRow, admit_rows, check_row, rrev};
use crate::store::listing::{MAX_LIST_PAGES, collect_pages, with_page};
use crate::store::{AkortStore, PagedList};
use crate::{ClientError, v1};

impl AkortStore {
    /// The caller's manifest revision, else the cached one; import transitions are CAS-guarded and need it.
    pub(in crate::store) fn import_manifest_revision(
        &self,
        manifest_ref: &v1::Ref,
    ) -> Result<u64, ClientError> {
        let revision = match manifest_ref.revision {
            0 => self
                .snapshot()
                .import_manifests
                .get(&manifest_ref.id)
                .map_or(0, |m| rrev(&m.r#ref)),
            revision => revision,
        };
        if revision == 0 {
            return Err(ClientError::InvalidArgument(
                "import manifest revision is required".into(),
            ));
        }
        Ok(revision)
    }

    pub fn refresh_imports(&self) -> Rpc<PagedList<v1::ImportManifest>> {
        self.list_imports_page(None)
    }

    pub fn refresh_imports_from(&self, page_token: &str) -> Rpc<PagedList<v1::ImportManifest>> {
        self.list_imports_page(Some(page_token.to_owned()))
    }

    fn list_imports_page(&self, start: Option<String>) -> Rpc<PagedList<v1::ImportManifest>> {
        let inner = self.inner.clone();
        let window = self.list_window();
        Box::pin(async move {
            let generation = inner.state.lock().begin_refresh();
            let client = inner.client.clone();
            let listed = collect_pages(
                MAX_LIST_PAGES,
                v1::ImportManifest::MAX_ROWS,
                start.as_deref(),
                |token, size| {
                    let call = client.list_imports(v1::ListImportsRequest {
                        window: Some(window(token, size)),
                    });
                    async move { call.await.map(|r| (r.rows, r.page)) }
                },
            )
            .await?;
            Ok(inner.install_listed(
                "import_manifests",
                generation,
                |v| &mut v.import_manifests,
                listed,
                start.is_none(),
            ))
        })
    }

    /// Lists one manifest's items; only a complete listing from the first page replaces that manifest's cached items.
    pub fn import_items(&self, manifest_ref: v1::Ref) -> Rpc<PagedList<v1::ImportItem>> {
        self.list_import_items_page(manifest_ref, None)
    }

    pub fn import_items_from(
        &self,
        manifest_ref: v1::Ref,
        page_token: &str,
    ) -> Rpc<PagedList<v1::ImportItem>> {
        self.list_import_items_page(manifest_ref, Some(page_token.to_owned()))
    }

    fn list_import_items_page(
        &self,
        manifest_ref: v1::Ref,
        start: Option<String>,
    ) -> Rpc<PagedList<v1::ImportItem>> {
        let inner = self.inner.clone();
        let manifest_id = manifest_ref.id.clone();
        let request = list_import_items_request(self.window(), manifest_ref);
        Box::pin(async move {
            let request = request?;
            let generation = inner.state.lock().begin_refresh();
            let client = inner.client.clone();
            let mut listed = collect_pages(
                MAX_LIST_PAGES,
                v1::ImportItem::MAX_ROWS,
                start.as_deref(),
                |token, size| {
                    let call = client.list_import_items(v1::ListImportItemsRequest {
                        window: with_page(request.window.clone(), token, size),
                        ..request.clone()
                    });
                    async move { call.await.map(|r| (r.rows, r.page)) }
                },
            )
            .await?;
            let mut state = inner.state.lock();
            if !state.accept_generation(&format!("import_items:{manifest_id}"), generation) {
                listed
                    .rows
                    .retain(|i| i.manifest_id == manifest_id && check_row(i).is_ok());
                return Ok(listed);
            }
            let view = &mut state.view;
            let mut rows = admit_rows(
                std::mem::take(&mut listed.rows),
                &mut view.rejected_malformed_events,
            );
            let before = rows.len();
            rows.retain(|item| item.manifest_id == manifest_id);
            view.rejected_malformed_events = view
                .rejected_malformed_events
                .saturating_add((before - rows.len()) as u64);
            if start.is_none() && listed.complete {
                view.replace_manifest_items(&manifest_id, rows.clone());
            } else {
                for row in rows.iter().cloned() {
                    view.upsert_import_item(row);
                }
            }
            inner.publish(&mut state);
            listed.rows = rows;
            Ok(listed)
        })
    }

    pub fn preview_import(&self, source_ref: v1::Ref) -> Rpc<v1::Receipt> {
        self.submit_built(Command::preview_import(
            self.meta(self.target(), 0),
            source_ref,
        ))
    }

    pub fn stage_import(
        &self,
        manifest_ref: v1::Ref,
        duplicate_policy: v1::DuplicatePolicy,
    ) -> Rpc<v1::Receipt> {
        self.stage_import_selected(manifest_ref, duplicate_policy, Vec::new())
    }

    pub fn stage_import_selected(
        &self,
        manifest_ref: v1::Ref,
        duplicate_policy: v1::DuplicatePolicy,
        selected_item_ids: Vec<String>,
    ) -> Rpc<v1::Receipt> {
        self.submit_built(
            self.import_manifest_revision(&manifest_ref)
                .and_then(|revision| {
                    Command::stage_import_selected(
                        self.meta(self.target(), revision),
                        manifest_ref,
                        duplicate_policy,
                        selected_item_ids,
                    )
                }),
        )
    }

    pub fn commit_import(&self, manifest_ref: v1::Ref) -> Rpc<v1::Receipt> {
        self.submit_built(
            self.import_manifest_revision(&manifest_ref)
                .and_then(|revision| {
                    Command::commit_import(self.meta(self.target(), revision), manifest_ref)
                }),
        )
    }

    pub fn cancel_import(&self, manifest_ref: v1::Ref) -> Rpc<v1::Receipt> {
        self.submit_built(
            self.import_manifest_revision(&manifest_ref)
                .and_then(|revision| {
                    Command::cancel_import(self.meta(self.target(), revision), manifest_ref)
                }),
        )
    }

    /// Removes an imported copy; the daemon guards the owning manifest's revision, else the cached one is used.
    pub fn remove_import(&self, copy_ref: v1::Ref, manifest_revision: u64) -> Rpc<v1::Receipt> {
        let revision = match manifest_revision {
            0 => {
                let snapshot = self.snapshot();
                snapshot
                    .import_items
                    .values()
                    .find(|item| item.copy_ref.as_ref() == Some(&copy_ref))
                    .and_then(|item| snapshot.import_manifests.get(&item.manifest_id))
                    .map_or(0, |m| rrev(&m.r#ref))
            }
            revision => revision,
        };
        if revision == 0 {
            return Box::pin(async {
                Err(ClientError::InvalidArgument(
                    "manifest revision is required for remove_import".into(),
                ))
            });
        }
        self.submit_built(Command::remove_import(
            self.meta(self.target(), revision),
            copy_ref,
        ))
    }
}
