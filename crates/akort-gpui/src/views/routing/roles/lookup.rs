//! Finds roles that only have approval rules: the host cannot list those rules, so every key it may use is asked for.

use std::collections::BTreeMap;
use std::sync::Arc;

use akort_client::{AkortStore, ClientError, get_model_approval_policy_request};

use super::models_text::{OLD_KEYS, ROLES};
use super::*;
use crate::views::settings::page::first_time;

type RuleKey = (String, String);

/// What the role and model keys are taken from.
struct Sources {
    models: Arc<BTreeMap<String, v1::Model>>,
    agents: Arc<BTreeMap<String, v1::Agent>>,
    policies: Arc<BTreeMap<String, v1::FallbackPolicy>>,
}

impl Sources {
    fn of(snapshot: &StoreSnapshot) -> Self {
        Self {
            models: snapshot.models.clone(),
            agents: snapshot.agents.clone(),
            policies: snapshot.policies.clone(),
        }
    }

    fn unchanged(&self, snapshot: &StoreSnapshot) -> bool {
        Arc::ptr_eq(&self.models, &snapshot.models)
            && Arc::ptr_eq(&self.agents, &snapshot.agents)
            && Arc::ptr_eq(&self.policies, &snapshot.policies)
    }

    fn keys(&self) -> HashSet<RuleKey> {
        let mut roles: HashSet<&str> = ROLES.iter().map(|(key, _)| *key).chain(OLD_KEYS).collect();
        roles.extend(self.agents.values().map(|agent| agent.role_key.as_str()));
        roles.extend(self.policies.values().filter_map(role_scope));
        roles.remove("");
        let models: HashSet<&str> = self
            .models
            .values()
            .map(|model| model.model_key.as_str())
            .filter(|model| !model.is_empty())
            .collect();
        roles
            .into_iter()
            .flat_map(|role| {
                let key = |model: &&str| (role.to_owned(), (*model).to_owned());
                models.iter().map(key).collect::<Vec<_>>()
            })
            .collect()
    }
}

#[derive(Default)]
pub(in crate::views::routing) struct RuleLookup {
    sources: Option<Sources>,
    asked: HashSet<RuleKey>,
    /// Not answered; asked again on the next visit.
    unanswered: HashSet<RuleKey>,
}

/// Asks once for every rule the page may not know of and loads the ones that are stored.
pub(super) fn find_stored_rules(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    let session_id = session.entity_id;
    let seq = session.settings_visit_seq();
    let again = first_time(session_id, seq, "models-rule-lookup", cx);
    let lookup = &mut models_ui(session_id, cx).lookup;
    let retry = again && !lookup.unanswered.is_empty();
    let sources = lookup.sources.as_ref();
    if !retry && sources.is_some_and(|sources| sources.unchanged(&session.snapshot)) {
        return;
    }
    if retry {
        for key in std::mem::take(&mut lookup.unanswered) {
            lookup.asked.remove(&key);
        }
    }
    let sources = Sources::of(&session.snapshot);
    let mut wanted: Vec<RuleKey> = sources.keys().difference(&lookup.asked).cloned().collect();
    lookup.sources = Some(sources);
    if wanted.is_empty() {
        return;
    }
    wanted.sort();
    lookup.asked.extend(wanted.iter().cloned());
    let store = session.store.clone();
    let asked = wanted.clone();
    let handle = session.rt.spawn(async move { ask(&store, asked).await });
    cx.spawn(async move |this, cx| {
        let (stored, answered) = handle.await.unwrap_or_else(|join| {
            tracing::warn!(error = %join, "looking for stored approval rules stopped");
            (Vec::new(), 0)
        });
        this.update(cx, |s, cx| {
            let lookup = &mut models_ui(session_id, cx).lookup;
            lookup.unanswered.extend(wanted.into_iter().skip(answered));
            for (role, model) in stored {
                approvals::load_rules(s, &role, [model], false, cx);
            }
            cx.notify();
        })
        .ok();
    })
    .detach();
}

/// The keys that have a stored rule, and how many were answered before the first failure.
async fn ask(store: &AkortStore, keys: Vec<RuleKey>) -> (Vec<RuleKey>, usize) {
    let mut stored = Vec::new();
    for (answered, (role, model)) in keys.into_iter().enumerate() {
        match is_stored(store, &role, &model).await {
            Ok(true) => stored.push((role, model)),
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(role, model, %error, "not every stored approval rule was looked up");
                return (stored, answered);
            }
        }
    }
    (stored, usize::MAX)
}

/// Reads past the store, which keeps a limited number of rules and would fill up with defaults.
async fn is_stored(store: &AkortStore, role: &str, model: &str) -> Result<bool, ClientError> {
    let target = v1::Target {
        environment_id: store.scope().environment_id.clone(),
        ..Default::default()
    };
    let request = get_model_approval_policy_request(target, role, model)?;
    let policy = store.client().get_model_approval_policy(request).await?;
    Ok(approvals::is_stored(&policy))
}
