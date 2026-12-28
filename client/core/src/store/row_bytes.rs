use crate::v1;

fn ref_bytes(r: &Option<v1::Ref>) -> usize {
    r.as_ref()
        .map_or(0, |r| r.kind.len() + r.id.len() + r.environment_id.len())
}

fn opt_bytes(s: &Option<String>) -> usize {
    s.as_deref().map_or(0, str::len)
}

fn target_bytes(t: &Option<v1::Target>) -> usize {
    t.as_ref().map_or(0, |t| {
        t.environment_id.len()
            + opt_bytes(&t.project_id)
            + opt_bytes(&t.mission_id)
            + opt_bytes(&t.node_id)
            + opt_bytes(&t.thread_id)
            + opt_bytes(&t.turn_id)
            + opt_bytes(&t.entity_id)
    })
}

pub fn estimate_account_source_row_bytes(source: &v1::AccountSource) -> usize {
    std::mem::size_of::<v1::AccountSource>()
        + ref_bytes(&source.r#ref)
        + source.harness_key.len()
        + source.label.len()
        + opt_bytes(&source.base_url)
        + opt_bytes(&source.secret_ref)
        + source.upstream_identity.len()
        + opt_bytes(&source.home_path)
}

pub fn estimate_model_approval_policy_row_bytes(policy: &v1::ModelApprovalPolicy) -> usize {
    std::mem::size_of::<v1::ModelApprovalPolicy>() + policy.role_key.len() + policy.model_key.len()
}

pub fn estimate_tab_binding_row_bytes(binding: &v1::BrowserTabBinding) -> usize {
    std::mem::size_of::<v1::BrowserTabBinding>()
        + ref_bytes(&binding.r#ref)
        + binding.actor_id.len()
        + binding.mission_id.len()
        + binding.profile_id.len()
        + binding.tab_id.len()
        + binding.frame_id.len()
        + binding.document_id.len()
        + binding.origin.len()
}

pub fn estimate_thread_read_grant_row_bytes(grant: &v1::ThreadReadGrant) -> usize {
    std::mem::size_of::<v1::ThreadReadGrant>()
        + ref_bytes(&grant.r#ref)
        + grant.thread_id.len()
        + grant.grantee_id.len()
        + grant.granted_by.len()
        + grant.mission_id.len()
        + opt_bytes(&grant.revoked_by)
}

pub fn estimate_plan_adoption_row_bytes(adoption: &v1::PlanAdoption) -> usize {
    std::mem::size_of::<v1::PlanAdoption>()
        + adoption.agent_id.len()
        + adoption.node_id.len()
        + adoption.adopted_at_sha.len()
        + ref_bytes(&adoption.dirty_snapshot_ref)
}

fn design_artifact_heap_bytes(artifact: &v1::DesignArtifact) -> usize {
    use v1::design_artifact::Source;
    let source = match &artifact.source {
        Some(Source::Path(s) | Source::ExternalRef(s)) => s.len(),
        None => 0,
    };
    ref_bytes(&artifact.r#ref)
        + artifact.plan_id.len()
        + artifact.node_id.len()
        + source
        + artifact.content_digest.len()
}

pub fn estimate_design_artifact_row_bytes(artifact: &v1::DesignArtifact) -> usize {
    std::mem::size_of::<v1::DesignArtifact>() + design_artifact_heap_bytes(artifact)
}

pub fn estimate_design_gate_row_bytes(gate: &v1::DesignGate) -> usize {
    std::mem::size_of::<v1::DesignGate>()
        + target_bytes(&gate.target)
        + gate.artifact.as_ref().map_or(0, design_artifact_heap_bytes)
        + opt_bytes(&gate.decided_by)
        + opt_bytes(&gate.reason)
}

pub fn estimate_update_status_row_bytes(status: &v1::UpdateStatus) -> usize {
    let candidate = |c: &Option<v1::UpdateCandidate>| {
        c.as_ref().map_or(0, |c| {
            c.version.len()
                + c.source_sha.len()
                + c.target.len()
                + c.sha256.len()
                + c.changelog.len()
                + c.url.len()
        })
    };
    std::mem::size_of::<v1::UpdateStatus>()
        + status.current_version.len()
        + status.current_source_sha.len()
        + status
            .policy
            .as_ref()
            .map_or(0, |p| opt_bytes(&p.manifest_url))
        + candidate(&status.available)
        + candidate(&status.staged)
        + opt_bytes(&status.last_error)
        + opt_bytes(&status.active_update_id)
}

pub fn estimate_import_manifest_row_bytes(manifest: &v1::ImportManifest) -> usize {
    std::mem::size_of::<v1::ImportManifest>()
        + ref_bytes(&manifest.r#ref)
        + ref_bytes(&manifest.source_ref)
}

pub fn estimate_import_item_row_bytes(item: &v1::ImportItem) -> usize {
    std::mem::size_of::<v1::ImportItem>()
        + ref_bytes(&item.r#ref)
        + item.manifest_id.len()
        + item.source_path.len()
        + ref_bytes(&item.copy_ref)
        + item.item_kind.as_ref().map_or(0, String::len)
        + item.title.as_ref().map_or(0, String::len)
        + item.detail.as_ref().map_or(0, String::len)
        + item.project_key.as_ref().map_or(0, String::len)
        + item.workspace_root.as_ref().map_or(0, String::len)
}

fn quote_bytes(quote: &Option<v1::CodeQuote>) -> usize {
    quote.as_ref().map_or(0, |q| {
        q.repo_id.len() + q.sha.len() + q.path.len() + ref_bytes(&q.excerpt_ref)
    })
}

pub(super) fn estimate_pr_check_row_bytes(check: &v1::PrCheck) -> usize {
    std::mem::size_of::<v1::PrCheck>()
        + ref_bytes(&check.r#ref)
        + check.pr_id.len()
        + check.name.len()
        + check.head_sha.len()
        + ref_bytes(&check.log_ref)
}

pub(super) fn estimate_pr_thread_row_bytes(thread: &v1::ReviewThread) -> usize {
    std::mem::size_of::<v1::ReviewThread>()
        + ref_bytes(&thread.r#ref)
        + thread.pr_id.len()
        + quote_bytes(&thread.quote)
        + ref_bytes(&thread.comments_ref)
}

pub(super) fn estimate_pr_change_row_bytes(file: &v1::ChangedFile) -> usize {
    std::mem::size_of::<v1::ChangedFile>()
        + ref_bytes(&file.r#ref)
        + file.pr_id.len()
        + file.path.len()
        + opt_bytes(&file.old_path)
}

pub(super) fn estimate_pr_hunk_row_bytes(hunk: &v1::Hunk) -> usize {
    std::mem::size_of::<v1::Hunk>()
        + ref_bytes(&hunk.r#ref)
        + hunk.file_id.len()
        + ref_bytes(&hunk.body_ref)
}

pub(super) fn estimate_marker_row_bytes(marker: &v1::Marker) -> usize {
    std::mem::size_of::<v1::Marker>()
        + ref_bytes(&marker.r#ref)
        + marker.thread_id.len()
        + marker.turn_id.len()
        + marker.label.len()
}

pub fn estimate_pr_guide_entry_row_bytes(entry: &v1::GuideEntry) -> usize {
    let quote = quote_bytes(&entry.quote);
    let witness = entry.red_before_green.as_ref().map_or(0, |w| {
        w.test_command.len()
            + w.test_ids.iter().map(String::capacity).sum::<usize>()
            + w.test_ids
                .capacity()
                .saturating_mul(std::mem::size_of::<String>())
            + w.red_at_sha.len()
            + w.red_output_digest.len()
            + w.red_excerpt.len()
            + w.green_at_sha.len()
            + w.green_output_digest.len()
            + w.green_excerpt.len()
    });
    std::mem::size_of::<v1::GuideEntry>()
        + ref_bytes(&entry.r#ref)
        + entry.pr_id.len()
        + entry.title.len()
        + entry.summary.len()
        + quote
        + witness
}

fn tab_binding_heap_bytes(binding: &v1::BrowserTabBinding) -> usize {
    estimate_tab_binding_row_bytes(binding) - std::mem::size_of::<v1::BrowserTabBinding>()
}

pub fn estimate_owner_request_row_bytes(req: &v1::OwnerRequest) -> usize {
    use v1::owner_request::Body;
    let body = match &req.body {
        Some(Body::ModelApproval(body)) => {
            body.role_key.len()
                + body.primary_model.len()
                + body.binding.as_ref().map_or(0, |b| {
                    b.route_spec.len()
                        + b.selected_model.len()
                        + b.reasoning_effort.len()
                        + b.account_id.len()
                        + b.role_key.len()
                })
        }
        Some(Body::BrowserOrigin(body)) => {
            body.binding.as_ref().map_or(0, tab_binding_heap_bytes)
                + body.target_origin.len()
                + body.summary.len()
        }
        Some(Body::ActionPrompt(prompt)) => {
            let details: usize = prompt
                .details
                .iter()
                .map(|d| std::mem::size_of::<v1::PromptDetail>() + d.label.len() + d.value.len())
                .sum();
            let actions: usize = prompt
                .actions
                .iter()
                .map(|a| {
                    let behavior = match &a.behavior {
                        Some(v1::prompt_action::Behavior::NavigateRoute(s))
                        | Some(v1::prompt_action::Behavior::OpenDocUrl(s)) => s.len(),
                        _ => 0,
                    };
                    std::mem::size_of::<v1::PromptAction>()
                        + a.action_id.len()
                        + a.label.len()
                        + behavior
                })
                .sum();
            prompt.dedup_key.len()
                + prompt.category.len()
                + prompt.title.len()
                + prompt.body.len()
                + details
                + actions
        }
        _ => 0,
    };
    std::mem::size_of::<v1::OwnerRequest>()
        + ref_bytes(&req.r#ref)
        + req.source_id.len()
        + ref_bytes(&req.route_ref)
        + opt_bytes(&req.source_mission_id)
        + opt_bytes(&req.source_mission_title)
        + opt_bytes(&req.source_agent_title)
        + opt_bytes(&req.source_agent_role)
        + body
}

pub fn estimate_project_row_bytes(project: &v1::Project) -> usize {
    let settings = project.settings.as_ref().map_or(0, |s| {
        let icon = s.icon.as_ref().map_or(0, |icon| {
            std::mem::size_of::<v1::ProjectIcon>()
                + match icon.kind.as_ref() {
                    Some(v1::project_icon::Kind::Lucide(v)) => v.name.len() + v.color.len(),
                    Some(v1::project_icon::Kind::Emoji(v)) => v.emoji.len() + v.color.len(),
                    Some(v1::project_icon::Kind::Monogram(v)) => v.text.len() + v.color.len(),
                    None => 0,
                }
        });
        let folders: usize = s
            .tracked_folders
            .iter()
            .map(|f| std::mem::size_of::<v1::TrackedFolder>() + f.path.len() + f.name.len())
            .sum();
        std::mem::size_of::<v1::ProjectSettings>() + icon + s.favicon_path.len() + folders
    });
    std::mem::size_of::<v1::Project>()
        + ref_bytes(&project.r#ref)
        + project.name.len()
        + ref_bytes(&project.workspace_ref)
        + settings
}

pub fn estimate_scheduled_task_row_bytes(task: &v1::ScheduledTask) -> usize {
    let trigger_bytes =
        task.trigger
            .as_ref()
            .and_then(|t| t.kind.as_ref())
            .map_or(0, |k| match k {
                v1::scheduled_task_trigger::Kind::Interval(_) => 8,
                v1::scheduled_task_trigger::Kind::FixedTime(ft) => {
                    ft.time_of_day.len()
                        + ft.timezone.len()
                        + ft.weekdays.len().saturating_mul(std::mem::size_of::<u32>())
                }
                v1::scheduled_task_trigger::Kind::Cron(c) => c.expression.len() + c.timezone.len(),
                v1::scheduled_task_trigger::Kind::Once(_) => 8,
            });
    std::mem::size_of::<v1::ScheduledTask>()
        + task.id.len()
        + task.project_id.len()
        + opt_bytes(&task.bound_mission_id)
        + task.title.len()
        + task.prompt.len()
        + trigger_bytes
        + opt_bytes(&task.last_run_mission_id)
        + opt_bytes(&task.last_error)
        + task.client_request_id.len()
}
