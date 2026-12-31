use akort_proto::v1;

use crate::state::{DaemonState, ref_id};

fn hit(
    kind: v1::SearchKind,
    reference: Option<v1::Ref>,
    label: &str,
    breadcrumb: &str,
    host: &str,
) -> v1::SearchHit {
    v1::SearchHit {
        r#ref: reference,
        kind: Some(kind as i32),
        label: label.to_owned(),
        breadcrumb: breadcrumb.to_owned(),
        host_id: host.to_owned(),
        ..Default::default()
    }
}

/// ⌘K: rank exact ID, then label prefix, then substring; ties by kind and immutable ID.
#[doc(hidden)]
pub fn search(
    state: &DaemonState,
    env: &str,
    query: &str,
    kinds: &[v1::SearchKind],
) -> Vec<(String, v1::SearchHit)> {
    use v1::SearchKind as K;
    let wanted = |kind: K| kinds.is_empty() || kinds.contains(&kind);
    let mut candidates: Vec<v1::SearchHit> = Vec::new();
    if wanted(K::Mission) {
        for mission in state.tables.missions.values() {
            candidates.push(hit(
                K::Mission,
                mission.r#ref.clone(),
                &mission.title,
                "Missions",
                env,
            ));
        }
    }
    if wanted(K::Agent) {
        for agent in state.tables.agents.values() {
            let mut row = hit(
                K::Agent,
                agent.r#ref.clone(),
                &agent.title,
                "Agents",
                &agent.execution_environment_id,
            );
            row.role_key = Some(agent.role_key.clone());
            row.state = agent.state;
            candidates.push(row);
        }
    }
    if wanted(K::Request) {
        for request in state.tables.requests.values() {
            let label = match &request.body {
                Some(v1::owner_request::Body::Decision(body)) => body.question.clone(),
                Some(v1::owner_request::Body::Approval(body)) => body.summary.clone(),
                Some(v1::owner_request::Body::Escalation(body)) => body.question.clone(),
                Some(v1::owner_request::Body::FailedCi(body)) => body.check_name.clone(),
                Some(v1::owner_request::Body::Grant(body)) => body.reason.clone(),
                Some(v1::owner_request::Body::ModelApproval(body)) => body
                    .binding
                    .as_ref()
                    .map(|binding| binding.selected_model.clone())
                    .unwrap_or_default(),
                Some(v1::owner_request::Body::BrowserOrigin(body)) => body.summary.clone(),
                Some(v1::owner_request::Body::ActionPrompt(body)) => body.title.clone(),
                None => String::new(),
            };
            candidates.push(hit(
                K::Request,
                request.r#ref.clone(),
                &label,
                "Needs you",
                env,
            ));
        }
    }
    if wanted(K::Pr) {
        for pr in state.tables.prs.values() {
            let label = format!("#{} {}", pr.number, pr.branch);
            candidates.push(hit(K::Pr, pr.r#ref.clone(), &label, &pr.repo_id, env));
        }
    }
    if wanted(K::Harness) {
        for harness in state.tables.harnesses.values() {
            candidates.push(hit(
                K::Harness,
                harness.r#ref.clone(),
                &harness.label,
                "Harnesses",
                env,
            ));
        }
    }
    if wanted(K::Model) {
        for model in state.tables.models.values() {
            candidates.push(hit(
                K::Model,
                model.r#ref.clone(),
                &model.label,
                &model.harness_key,
                &model.host_environment_id,
            ));
        }
    }
    if wanted(K::Pool) {
        for pool in state.tables.pools.values() {
            candidates.push(hit(
                K::Pool,
                pool.r#ref.clone(),
                &pool.label,
                &pool.harness_key,
                env,
            ));
        }
    }
    if wanted(K::Account) {
        for account in state.tables.accounts.values() {
            candidates.push(hit(
                K::Account,
                account.r#ref.clone(),
                &account.label,
                &account.harness_key,
                env,
            ));
        }
    }
    let needle = query.trim().to_lowercase();
    let mut ranked: Vec<(String, v1::SearchHit)> = candidates
        .into_iter()
        .filter_map(|row| {
            let id = ref_id(&row.r#ref);
            let label = row.label.to_lowercase();
            let rank = if needle.is_empty() {
                3
            } else if id.to_lowercase() == needle {
                0
            } else if label.starts_with(&needle) {
                1
            } else if label.contains(&needle) || row.breadcrumb.to_lowercase().contains(&needle) {
                2
            } else {
                return None;
            };
            let kind = row.kind.unwrap_or_default();
            Some((format!("{rank}|{kind:02}|{label}|{id}"), row))
        })
        .collect();
    ranked.sort_by(|a, b| a.0.cmp(&b.0));
    ranked
}
