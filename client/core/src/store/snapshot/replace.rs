use std::sync::Arc;

use crate::store::bounded::{
    BoundedRow, check_row, replace_admitted, replace_subset_admitted, upsert_admitted,
    upsert_bounded,
};
use crate::store::validate::{require_text, validate_update_status};
use crate::store::{ProviderListing, StoreSnapshot};
use crate::{ClientError, v1};

impl StoreSnapshot {
    pub fn apply_project(&mut self, project: v1::Project) -> Result<(), ClientError> {
        upsert_bounded(&mut self.projects, project)
    }

    pub fn replace_projects(&mut self, rows: Vec<v1::Project>) -> Result<(), ClientError> {
        rows.iter().try_for_each(check_row)?;
        replace_admitted(&mut self.projects, rows);
        Ok(())
    }

    pub fn apply_account_source(&mut self, source: v1::AccountSource) -> Result<(), ClientError> {
        upsert_bounded(&mut self.account_sources, source)
    }

    pub(in crate::store) fn set_accounts_root(&mut self, root: Option<String>) {
        if self.accounts_root.as_deref() != root.as_deref() {
            self.accounts_root = root.map(Arc::from);
        }
    }

    /// Returns whether the listing is a new one.
    pub(in crate::store) fn set_provider_listing(&mut self, listing: ProviderListing) -> bool {
        let is_new = self.provider_listing != listing;
        if is_new {
            self.provider_listing = listing;
        }
        is_new
    }

    pub fn replace_account_sources(
        &mut self,
        rows: Vec<v1::AccountSource>,
    ) -> Result<(), ClientError> {
        rows.iter().try_for_each(check_row)?;
        replace_admitted(&mut self.account_sources, rows);
        Ok(())
    }

    /// Sets priorities `0..n` for this harness's listed sources, touching only rows whose priority moves.
    pub fn apply_account_source_order(&mut self, harness_key: &str, source_ids: &[String]) {
        let moves: Vec<(&String, u32)> = source_ids
            .iter()
            .enumerate()
            .filter_map(|(index, id)| {
                let priority = u32::try_from(index).ok()?;
                self.account_sources
                    .get(id)
                    .filter(|s| s.harness_key == harness_key && s.priority != priority)
                    .map(|_| (id, priority))
            })
            .collect();
        if moves.is_empty() {
            return;
        }
        let sources = Arc::make_mut(&mut self.account_sources);
        for (id, priority) in moves {
            if let Some(source) = sources.get_mut(id) {
                source.priority = priority;
            }
        }
    }

    pub fn apply_model_approval_policy(
        &mut self,
        policy: v1::ModelApprovalPolicy,
    ) -> Result<(), ClientError> {
        upsert_bounded(&mut self.model_approval_policies, policy)
    }

    pub fn apply_tab_binding(&mut self, binding: v1::BrowserTabBinding) -> Result<(), ClientError> {
        upsert_bounded(&mut self.tab_bindings, binding)
    }

    pub fn replace_tab_bindings(
        &mut self,
        rows: Vec<v1::BrowserTabBinding>,
    ) -> Result<(), ClientError> {
        rows.iter().try_for_each(check_row)?;
        replace_admitted(&mut self.tab_bindings, rows);
        Ok(())
    }

    pub fn apply_thread_read_grant(
        &mut self,
        grant: v1::ThreadReadGrant,
    ) -> Result<(), ClientError> {
        upsert_bounded(&mut self.thread_read_grants, grant)
    }

    pub fn replace_thread_read_grants(
        &mut self,
        rows: Vec<v1::ThreadReadGrant>,
    ) -> Result<(), ClientError> {
        rows.iter().try_for_each(check_row)?;
        replace_admitted(&mut self.thread_read_grants, rows);
        Ok(())
    }

    pub fn apply_plan_adoption(&mut self, adoption: v1::PlanAdoption) -> Result<(), ClientError> {
        upsert_bounded(&mut self.plan_adoptions, adoption)
    }

    pub fn apply_design_artifact(
        &mut self,
        artifact: v1::DesignArtifact,
    ) -> Result<(), ClientError> {
        upsert_bounded(&mut self.design_artifacts, artifact)
    }

    /// Caches the gate by node and, when it names a source, its embedded artifact metadata by artifact id.
    pub fn apply_design_gate(&mut self, gate: v1::DesignGate) -> Result<(), ClientError> {
        check_row(&gate)?;
        if let Some(artifact) = gate
            .artifact
            .clone()
            .filter(|a| a.source.is_some() && a.row_key().is_some())
        {
            upsert_admitted(&mut self.design_artifacts, artifact);
        }
        upsert_admitted(&mut self.design_gates, gate);
        Ok(())
    }

    pub fn apply_update_status(&mut self, status: v1::UpdateStatus) -> Result<(), ClientError> {
        validate_update_status(&status)?;
        if self.update_status.as_deref() != Some(&status) {
            self.update_status = Some(Arc::new(status));
        }
        Ok(())
    }

    pub fn apply_import_manifest(
        &mut self,
        manifest: v1::ImportManifest,
    ) -> Result<(), ClientError> {
        upsert_bounded(&mut self.import_manifests, manifest)
    }

    pub fn replace_import_manifests(
        &mut self,
        rows: Vec<v1::ImportManifest>,
    ) -> Result<(), ClientError> {
        rows.iter().try_for_each(check_row)?;
        replace_admitted(&mut self.import_manifests, rows);
        Ok(())
    }

    pub fn apply_import_item(&mut self, item: v1::ImportItem) -> Result<(), ClientError> {
        check_row(&item)?;
        self.upsert_import_item(item);
        Ok(())
    }

    pub fn replace_import_items_for_manifest(
        &mut self,
        manifest_id: &str,
        rows: Vec<v1::ImportItem>,
    ) -> Result<(), ClientError> {
        require_text("manifest_id", manifest_id)?;
        for row in &rows {
            check_row(row)?;
            if row.manifest_id != manifest_id {
                return Err(ClientError::InvalidArgument(format!(
                    "import item belongs to manifest {}, not {manifest_id}",
                    row.manifest_id
                )));
            }
        }
        self.replace_manifest_items(manifest_id, rows);
        Ok(())
    }

    pub fn apply_pr_guide_entry(&mut self, entry: v1::GuideEntry) -> Result<(), ClientError> {
        upsert_bounded(&mut self.pr_guides, entry)
    }

    pub fn replace_pr_guide(
        &mut self,
        pr_id: &str,
        rows: Vec<v1::GuideEntry>,
    ) -> Result<(), ClientError> {
        require_text("pr_id", pr_id)?;
        for row in &rows {
            check_row(row)?;
            if row.pr_id != pr_id {
                return Err(ClientError::InvalidArgument(format!(
                    "guide entry belongs to PR {}, not {pr_id}",
                    row.pr_id
                )));
            }
        }
        replace_subset_admitted(&mut self.pr_guides, |entry| entry.pr_id == pr_id, rows);
        if self.stale_pr_guides.contains(pr_id) {
            Arc::make_mut(&mut self.stale_pr_guides).remove(pr_id);
        }
        Ok(())
    }
}
