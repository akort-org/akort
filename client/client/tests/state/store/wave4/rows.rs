use super::*;

pub(super) fn ref_of(kind: &str, id: &str, revision: u64) -> Option<v1::Ref> {
    Some(v1::Ref {
        kind: kind.into(),
        id: id.into(),
        revision,
        environment_id: String::new(),
    })
}

pub(super) fn digest() -> String {
    "a".repeat(64)
}

pub(super) fn account_source(id: &str, generation: u64, priority: u32) -> v1::AccountSource {
    v1::AccountSource {
        r#ref: ref_of("account_source", id, generation),
        kind: Some(v1::AccountSourceKind::Custom as i32),
        refresh_owner: Some(v1::AccountRefreshOwner::None as i32),
        harness_key: "claude".into(),
        label: format!("source {id}"),
        priority,
        enabled: true,
        base_url: Some("https://api.example.com".into()),
        upstream_identity: format!("upstream-{id}"),
        generation,
        ..Default::default()
    }
}

pub(super) fn account_sources(rows: Vec<v1::AccountSource>) -> v1::ListAccountSourcesResponse {
    v1::ListAccountSourcesResponse {
        rows,
        providers: vec![provider_descriptor()],
        ..Default::default()
    }
}

pub(super) fn model_policy(role: &str, model: &str) -> v1::ModelApprovalPolicy {
    v1::ModelApprovalPolicy {
        role_key: role.into(),
        model_key: model.into(),
        require_owner_approval: true,
        policy_revision: 1,
        ..Default::default()
    }
}

pub(super) fn model_binding() -> v1::ModelApprovalBinding {
    v1::ModelApprovalBinding {
        role_key: "reviewer".into(),
        route_spec: "route-a".into(),
        selected_model: "gpt-5".into(),
        reasoning_effort: "high".into(),
        account_id: ACCOUNT_NORTH.into(),
        account_generation: 1,
        policy_revision: 1,
    }
}

pub(super) fn tab_binding(id: &str, mission_id: &str) -> v1::BrowserTabBinding {
    v1::BrowserTabBinding {
        r#ref: ref_of("tab_binding", id, 1),
        actor_id: "actor".into(),
        mission_id: mission_id.into(),
        origin: "https://example.test".into(),
        attachment: Some(v1::BrowserTabAttachment::AkortTabGroup as i32),
        external_origin_approval: Some(v1::ExternalOriginApproval::NotRequired as i32),
        ..Default::default()
    }
}

pub(super) fn grant(id: &str, thread_id: &str, grantee_id: &str) -> v1::ThreadReadGrant {
    v1::ThreadReadGrant {
        r#ref: ref_of("thread_read_grant", id, 1),
        thread_id: thread_id.into(),
        grantee_id: grantee_id.into(),
        granted_by: "principal-owner".into(),
        grantee_kind: Some(v1::ThreadReadGranteeKind::Agent as i32),
        ..Default::default()
    }
}

pub(super) fn manifest(id: &str) -> v1::ImportManifest {
    v1::ImportManifest {
        r#ref: ref_of("imports", id, 1),
        source_ref: ref_of("imports", "src-1", 1),
        status: Some(v1::ImportStatus::Previewed as i32),
        item_count: 2,
        ..Default::default()
    }
}

pub(super) fn import_item(id: &str, manifest_id: &str) -> v1::ImportItem {
    v1::ImportItem {
        r#ref: ref_of("import_item", id, 1),
        manifest_id: manifest_id.into(),
        source_path: format!("/tmp/{id}"),
        disposition: Some(v1::ImportItemDisposition::New as i32),
        ..Default::default()
    }
}

pub(super) fn guide_entry(id: &str, pr_id: &str, ordinal: u64) -> v1::GuideEntry {
    v1::GuideEntry {
        r#ref: ref_of("guide_entry", id, 1),
        pr_id: pr_id.into(),
        ordinal,
        title: "Witness".into(),
        summary: "Review entry".into(),
        ..Default::default()
    }
}

pub(super) fn design_artifact(node_id: &str, id: &str, revision: u64) -> v1::DesignArtifact {
    v1::DesignArtifact {
        r#ref: ref_of("design_artifact", id, revision),
        plan_id: "plan-1".into(),
        node_id: node_id.into(),
        source: Some(v1::design_artifact::Source::Path("ui/flow.akd".into())),
        content_digest: digest(),
        revision,
    }
}

pub(super) fn design_gate(node_id: &str, artifact: &v1::DesignArtifact) -> v1::DesignGate {
    v1::DesignGate {
        target: Some(v1::Target {
            environment_id: ENV_LOCAL.into(),
            node_id: Some(node_id.into()),
            entity_id: Some(node_id.into()),
            ..Default::default()
        }),
        state: Some(v1::DesignGateState::Pending as i32),
        artifact: Some(artifact.clone()),
        ..Default::default()
    }
}

pub(super) fn update_status() -> v1::UpdateStatus {
    v1::UpdateStatus {
        current_version: "1.0.0".into(),
        current_source_sha: "a".repeat(40),
        phase: Some(v1::UpdatePhase::Available as i32),
        policy: Some(v1::UpdatePolicy {
            auto_check: true,
            auto_stage: false,
            channel: Some(v1::UpdateChannel::Stable as i32),
            drain_grace_secs: 30,
            manifest_url: None,
        }),
        available: Some(v1::UpdateCandidate {
            version: "1.1.0".into(),
            source_sha: "b".repeat(40),
            min_schema_version: 1,
            target: "desktop".into(),
            sha256: digest(),
            size_bytes: 10,
            changelog: "notes".into(),
            url: "https://updates.example.com/1.1.0".into(),
        }),
        ..Default::default()
    }
}

pub(super) fn grants_response(
    rows: Vec<v1::ThreadReadGrant>,
) -> Option<Result<v1::ListThreadReadGrantsResponse, ClientError>> {
    Some(Ok(v1::ListThreadReadGrantsResponse {
        rows,
        ..Default::default()
    }))
}

pub(super) fn revoked_grant(id: &str, thread_id: &str, grantee_id: &str) -> v1::ThreadReadGrant {
    v1::ThreadReadGrant {
        r#ref: ref_of("thread_read_grant", id, 2),
        revoked_at: Some(Default::default()),
        ..grant(id, thread_id, grantee_id)
    }
}

pub(super) fn many_grants(count: usize) -> Vec<v1::ThreadReadGrant> {
    (0..count)
        .map(|i| {
            grant(
                &format!("g-{i:05}"),
                THREAD_COORDINATOR,
                &format!("agent-{i}"),
            )
        })
        .collect()
}

pub(super) fn pr_check(id: &str, pr_id: &str, name: &str, revision: u64) -> v1::PrCheck {
    v1::PrCheck {
        r#ref: ref_of("pr_check", id, revision),
        pr_id: pr_id.into(),
        name: name.into(),
        status: Some(v1::CheckStatus::Success as i32),
        ..Default::default()
    }
}

pub(super) fn pr_thread(id: &str, pr_id: &str, revision: u64) -> v1::ReviewThread {
    v1::ReviewThread {
        r#ref: ref_of("review_thread", id, revision),
        pr_id: pr_id.into(),
        ..Default::default()
    }
}

pub(super) fn changed_file(id: &str, pr_id: &str, path: &str, revision: u64) -> v1::ChangedFile {
    v1::ChangedFile {
        r#ref: ref_of("pr_change", id, revision),
        pr_id: pr_id.into(),
        path: path.into(),
        change: Some(v1::FileChangeKind::Modified as i32),
        ..Default::default()
    }
}

pub(super) fn hunk(id: &str, file_id: &str, ordinal: u64, revision: u64) -> v1::Hunk {
    v1::Hunk {
        r#ref: ref_of("pr_hunk", id, revision),
        file_id: file_id.into(),
        ordinal,
        ..Default::default()
    }
}

pub(super) fn marker(id: &str, thread_id: &str, ordinal: u64, revision: u64) -> v1::Marker {
    v1::Marker {
        r#ref: ref_of("marker", id, revision),
        thread_id: thread_id.into(),
        ordinal,
        label: format!("label-{id}"),
        ..Default::default()
    }
}

pub(super) fn deleted(kind: &str, id: &str) -> v1::event::Change {
    v1::event::Change::Deleted(v1::Ref {
        kind: kind.into(),
        id: id.into(),
        revision: 99,
        environment_id: String::new(),
    })
}

pub(super) fn valid_scheduled_task(id: &str, project_id: &str, rev: u64) -> v1::ScheduledTask {
    v1::ScheduledTask {
        id: id.into(),
        project_id: project_id.into(),
        title: format!("Task {id}"),
        prompt: "Run checks".into(),
        trigger: Some(v1::ScheduledTaskTrigger {
            kind: Some(v1::scheduled_task_trigger::Kind::Interval(
                v1::IntervalTrigger { every_ms: 60_000 },
            )),
        }),
        enabled: true,
        last_run_status: Some(v1::ScheduledTaskRunStatus::Never as i32),
        revision: rev,
        ..Default::default()
    }
}
