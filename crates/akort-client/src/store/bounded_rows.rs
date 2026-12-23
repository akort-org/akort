use super::bounded::{BoundedRow, rid, rrev};
use super::validate::{non_empty, require_text};
use super::{
    MAX_ACCOUNT_SOURCE_ROW_BYTES, MAX_ACCOUNT_SOURCES, MAX_DESIGN_ARTIFACT_ROW_BYTES,
    MAX_DESIGN_ARTIFACTS, MAX_DESIGN_GATE_ROW_BYTES, MAX_DESIGN_GATES, MAX_IMPORT_ITEM_ROW_BYTES,
    MAX_IMPORT_ITEMS, MAX_IMPORT_MANIFEST_ROW_BYTES, MAX_IMPORT_MANIFESTS,
    MAX_MODEL_APPROVAL_POLICIES, MAX_MODEL_APPROVAL_POLICY_ROW_BYTES, MAX_PLAN_ADOPTION_ROW_BYTES,
    MAX_PLAN_ADOPTIONS, MAX_PR_GUIDE_ENTRIES, MAX_PR_GUIDE_ENTRY_ROW_BYTES, MAX_PROJECT_ROW_BYTES,
    MAX_PROJECTS, MAX_TAB_BINDING_ROW_BYTES, MAX_TAB_BINDINGS, MAX_THREAD_READ_GRANT_ROW_BYTES,
    MAX_THREAD_READ_GRANTS, estimate_account_source_row_bytes, estimate_design_artifact_row_bytes,
    estimate_design_gate_row_bytes, estimate_import_item_row_bytes,
    estimate_import_manifest_row_bytes, estimate_model_approval_policy_row_bytes,
    estimate_plan_adoption_row_bytes, estimate_pr_guide_entry_row_bytes,
    estimate_project_row_bytes, estimate_tab_binding_row_bytes,
    estimate_thread_read_grant_row_bytes,
};
use crate::{ClientError, v1};

impl BoundedRow for v1::Project {
    type Key = String;
    const KIND: &'static str = "project";
    const MAX_ROWS: usize = MAX_PROJECTS;
    const MAX_ROW_BYTES: usize = MAX_PROJECT_ROW_BYTES;
    fn row_key(&self) -> Option<String> {
        non_empty(rid(&self.r#ref)).map(str::to_owned)
    }
    fn row_revision(&self) -> u64 {
        rrev(&self.r#ref)
    }
    fn row_bytes(&self) -> usize {
        estimate_project_row_bytes(self)
    }
    fn validate_row(&self) -> Result<(), ClientError> {
        require_text("ref.id", rid(&self.r#ref))?;
        if let Some(settings) = self.settings.as_ref() {
            akort_proto::validate_project_settings(settings)?;
        }
        Ok(())
    }
}

impl BoundedRow for v1::AccountSource {
    type Key = String;
    const KIND: &'static str = "account_source";
    const MAX_ROWS: usize = MAX_ACCOUNT_SOURCES;
    const MAX_ROW_BYTES: usize = MAX_ACCOUNT_SOURCE_ROW_BYTES;
    fn row_key(&self) -> Option<String> {
        match non_empty(rid(&self.r#ref)) {
            Some(id) => Some(id.to_owned()),
            None if self.harness_key.is_empty() && self.upstream_identity.is_empty() => None,
            None => Some(format!("{}:{}", self.harness_key, self.upstream_identity)),
        }
    }
    fn row_revision(&self) -> u64 {
        self.generation.max(rrev(&self.r#ref))
    }
    fn row_bytes(&self) -> usize {
        estimate_account_source_row_bytes(self)
    }
    fn validate_row(&self) -> Result<(), ClientError> {
        Ok(akort_proto::validate_account_source(self)?)
    }
}

impl BoundedRow for v1::ModelApprovalPolicy {
    type Key = (String, String);
    const KIND: &'static str = "model_approval_policy";
    const MAX_ROWS: usize = MAX_MODEL_APPROVAL_POLICIES;
    const MAX_ROW_BYTES: usize = MAX_MODEL_APPROVAL_POLICY_ROW_BYTES;
    fn row_key(&self) -> Option<(String, String)> {
        (!self.role_key.is_empty() && !self.model_key.is_empty())
            .then(|| (self.role_key.clone(), self.model_key.clone()))
    }
    fn row_revision(&self) -> u64 {
        self.policy_revision
    }
    fn row_bytes(&self) -> usize {
        estimate_model_approval_policy_row_bytes(self)
    }
    fn validate_row(&self) -> Result<(), ClientError> {
        Ok(akort_proto::validate_model_approval_policy(self)?)
    }
}

impl BoundedRow for v1::BrowserTabBinding {
    type Key = String;
    const KIND: &'static str = "tab_binding";
    const MAX_ROWS: usize = MAX_TAB_BINDINGS;
    const MAX_ROW_BYTES: usize = MAX_TAB_BINDING_ROW_BYTES;
    fn row_key(&self) -> Option<String> {
        non_empty(rid(&self.r#ref)).map(str::to_owned)
    }
    fn row_revision(&self) -> u64 {
        rrev(&self.r#ref)
    }
    fn row_bytes(&self) -> usize {
        estimate_tab_binding_row_bytes(self)
    }
    fn validate_row(&self) -> Result<(), ClientError> {
        Ok(akort_proto::validate_tab_binding(self)?)
    }
}

impl BoundedRow for v1::ThreadReadGrant {
    type Key = String;
    const KIND: &'static str = "thread_read_grant";
    const MAX_ROWS: usize = MAX_THREAD_READ_GRANTS;
    const MAX_ROW_BYTES: usize = MAX_THREAD_READ_GRANT_ROW_BYTES;
    fn row_key(&self) -> Option<String> {
        non_empty(rid(&self.r#ref)).map(str::to_owned)
    }
    fn row_revision(&self) -> u64 {
        rrev(&self.r#ref)
    }
    fn row_bytes(&self) -> usize {
        estimate_thread_read_grant_row_bytes(self)
    }
    fn validate_row(&self) -> Result<(), ClientError> {
        require_text("thread_id", &self.thread_id)?;
        require_text("grantee_id", &self.grantee_id)?;
        if self.grantee_kind.is_none() {
            return Err(ClientError::InvalidArgument(
                "thread_read_grant.grantee_kind is required".into(),
            ));
        }
        akort_proto::optional_enum::<v1::ThreadReadGranteeKind>("grantee_kind", self.grantee_kind)?;
        Ok(())
    }
}

impl BoundedRow for v1::PlanAdoption {
    type Key = String;
    const KIND: &'static str = "plan_adoption";
    const MAX_ROWS: usize = MAX_PLAN_ADOPTIONS;
    const MAX_ROW_BYTES: usize = MAX_PLAN_ADOPTION_ROW_BYTES;
    fn row_key(&self) -> Option<String> {
        non_empty(&self.node_id).map(str::to_owned)
    }
    fn row_revision(&self) -> u64 {
        0
    }
    fn row_bytes(&self) -> usize {
        estimate_plan_adoption_row_bytes(self)
    }
    fn validate_row(&self) -> Result<(), ClientError> {
        require_text("node_id", &self.node_id)?;
        require_text("agent_id", &self.agent_id)?;
        if !self.adopted_at_sha.is_empty() {
            akort_proto::validate_git_sha("adopted_at_sha", &self.adopted_at_sha)?;
        }
        Ok(())
    }
}

impl BoundedRow for v1::DesignArtifact {
    type Key = String;
    const KIND: &'static str = "design_artifact";
    const MAX_ROWS: usize = MAX_DESIGN_ARTIFACTS;
    const MAX_ROW_BYTES: usize = MAX_DESIGN_ARTIFACT_ROW_BYTES;
    fn row_key(&self) -> Option<String> {
        non_empty(rid(&self.r#ref)).map(str::to_owned)
    }
    fn row_revision(&self) -> u64 {
        self.revision.max(rrev(&self.r#ref))
    }
    fn row_bytes(&self) -> usize {
        estimate_design_artifact_row_bytes(self)
    }
    fn validate_row(&self) -> Result<(), ClientError> {
        use v1::design_artifact::Source;
        require_text("node_id", &self.node_id)?;
        if !self.content_digest.is_empty() {
            akort_proto::validate_sha256("content_digest", &self.content_digest)?;
        }
        match &self.source {
            None => Err(ClientError::InvalidArgument("source is required".into())),
            Some(Source::ExternalRef(external)) => require_text("external_ref", external),
            Some(Source::Path(path)) => match path.strip_suffix(akort_proto::DESIGN_FILE_SUFFIX) {
                Some(stem) if !stem.is_empty() => Ok(()),
                _ => Err(ClientError::InvalidArgument(format!(
                    "design path must name a file ending in {}",
                    akort_proto::DESIGN_FILE_SUFFIX
                ))),
            },
        }
    }
}

impl BoundedRow for v1::DesignGate {
    type Key = String;
    const KIND: &'static str = "design_gate";
    const MAX_ROWS: usize = MAX_DESIGN_GATES;
    const MAX_ROW_BYTES: usize = MAX_DESIGN_GATE_ROW_BYTES;
    fn row_key(&self) -> Option<String> {
        let target = self.target.as_ref();
        target
            .and_then(|t| t.entity_id.as_deref())
            .and_then(non_empty)
            .or_else(|| {
                target
                    .and_then(|t| t.node_id.as_deref())
                    .and_then(non_empty)
            })
            .or_else(|| self.artifact.as_ref().and_then(|a| non_empty(&a.node_id)))
            .map(str::to_owned)
    }
    fn row_revision(&self) -> u64 {
        0
    }
    fn row_bytes(&self) -> usize {
        estimate_design_gate_row_bytes(self)
    }
    fn validate_row(&self) -> Result<(), ClientError> {
        akort_proto::optional_enum::<v1::DesignGateState>("state", self.state)?;
        if let Some(reason) = self.reason.as_deref()
            && reason.len() > akort_proto::MAX_DESIGN_WAIVER_REASON_BYTES
        {
            return Err(ClientError::InvalidArgument(format!(
                "design gate reason longer than {} bytes",
                akort_proto::MAX_DESIGN_WAIVER_REASON_BYTES
            )));
        }
        let Some(artifact) = &self.artifact else {
            return Ok(());
        };
        if is_decision_only_artifact(self, artifact) {
            require_text("node_id", &artifact.node_id)?;
        } else {
            artifact.validate_row()?;
        }
        let bytes = artifact.row_bytes();
        if bytes > MAX_DESIGN_ARTIFACT_ROW_BYTES {
            return Err(ClientError::InvalidArgument(format!(
                "design_artifact row is {bytes} bytes; maximum is {MAX_DESIGN_ARTIFACT_ROW_BYTES}"
            )));
        }
        Ok(())
    }
}

/// A gate waived or sent back before any attach carries a sourceless artifact only to expose the gate revision.
fn is_decision_only_artifact(gate: &v1::DesignGate, artifact: &v1::DesignArtifact) -> bool {
    let decided = gate.state.is_some_and(|state| {
        state == v1::DesignGateState::Waived as i32 || state == v1::DesignGateState::Revise as i32
    });
    decided && artifact.source.is_none() && artifact.content_digest.is_empty()
}

impl BoundedRow for v1::ImportManifest {
    type Key = String;
    const KIND: &'static str = "import_manifest";
    const MAX_ROWS: usize = MAX_IMPORT_MANIFESTS;
    const MAX_ROW_BYTES: usize = MAX_IMPORT_MANIFEST_ROW_BYTES;
    fn row_key(&self) -> Option<String> {
        non_empty(rid(&self.r#ref)).map(str::to_owned)
    }
    fn row_revision(&self) -> u64 {
        rrev(&self.r#ref)
    }
    fn row_bytes(&self) -> usize {
        estimate_import_manifest_row_bytes(self)
    }
    fn validate_row(&self) -> Result<(), ClientError> {
        akort_proto::optional_enum::<v1::ImportStatus>("status", self.status)?;
        Ok(())
    }
}

impl BoundedRow for v1::ImportItem {
    type Key = String;
    const KIND: &'static str = "import_item";
    const MAX_ROWS: usize = MAX_IMPORT_ITEMS;
    const MAX_ROW_BYTES: usize = MAX_IMPORT_ITEM_ROW_BYTES;
    fn row_key(&self) -> Option<String> {
        non_empty(rid(&self.r#ref)).map(str::to_owned)
    }
    fn row_revision(&self) -> u64 {
        rrev(&self.r#ref)
    }
    fn row_bytes(&self) -> usize {
        estimate_import_item_row_bytes(self)
    }
    fn validate_row(&self) -> Result<(), ClientError> {
        require_text("manifest_id", &self.manifest_id)?;
        require_text("source_path", &self.source_path)?;
        akort_proto::optional_enum::<v1::ImportItemDisposition>("disposition", self.disposition)?;
        Ok(())
    }
}

impl BoundedRow for v1::GuideEntry {
    type Key = String;
    const KIND: &'static str = "guide_entry";
    const MAX_ROWS: usize = MAX_PR_GUIDE_ENTRIES;
    const MAX_ROW_BYTES: usize = MAX_PR_GUIDE_ENTRY_ROW_BYTES;
    fn row_key(&self) -> Option<String> {
        non_empty(rid(&self.r#ref)).map(str::to_owned)
    }
    fn row_revision(&self) -> u64 {
        rrev(&self.r#ref)
    }
    fn row_bytes(&self) -> usize {
        estimate_pr_guide_entry_row_bytes(self)
    }
    fn validate_row(&self) -> Result<(), ClientError> {
        require_text("pr_id", &self.pr_id)?;
        require_text("title", &self.title)?;
        self.red_before_green
            .as_ref()
            .map_or(Ok(()), |w| Ok(akort_proto::validate_red_before_green(w)?))
    }
}
