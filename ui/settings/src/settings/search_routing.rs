//! Settings search: accounts, and the models, switching and approval rules of each role.

use gpui::{Context, SharedString};

use super::search_index::{SearchEntry, SearchGroup, SearchTarget};
use crate::routing::search_facts::{self, RoleFact};
use crate::routing::workflow_stages;
use akort_ui_session::session::{DesktopSession, SettingsAnchor, SettingsPage, WORKFLOW_STAGES};

pub(super) const fn on_off(on: bool) -> &'static str {
    if on { "On" } else { "Off" }
}

pub(super) fn accounts(
    session: &DesktopSession,
    entries: &mut Vec<SearchEntry>,
    cx: &mut Context<DesktopSession>,
) {
    let entry = |id: String, title: String, location: String, target| {
        SearchEntry::new(SearchGroup::Accounts, id, title, location, target)
    };
    let facts = search_facts::accounts(session, cx);
    let total = facts.accounts.len();
    for account in facts.accounts {
        let (key, provider) = account.provider;
        let name = format!("{provider} {}", account.label);
        let title = if account.out_of_quota {
            format!("{name} is out of quota")
        } else {
            name
        };
        let page = SettingsPage::Provider(key);
        let target = SearchTarget::at(page, SettingsAnchor::Account(account.id.clone()));
        entries.push(
            entry(
                format!("account-{}", account.id),
                title,
                format!("Accounts / {provider}"),
                target,
            )
            .value(account.value)
            .synonyms("account pause resume disconnect reconnect")
            .urgent(account.out_of_quota, account.counts_down),
        );
    }
    let plain = |id: &'static str, title: &'static str, location: &'static str, page| {
        let target = SearchTarget::page(page);
        SearchEntry::new(SearchGroup::Accounts, id, title, location, target)
    };
    if total > 0 {
        entries.push(
            plain(
                "accounts-quota",
                "Quota left on each account",
                "Accounts",
                SettingsPage::Accounts,
            )
            .value(format!("{} of {total} ready", facts.ready))
            .synonyms("limit remaining used reset"),
        );
    }
    entries.push(
        plain(
            "page-accounts",
            "Accounts",
            "Settings",
            SettingsPage::Accounts,
        )
        .synonyms("providers sign-in login"),
    );
    entries.push(
        plain(
            "accounts-add",
            "Add account",
            "Accounts",
            SettingsPage::AddAccount(None),
        )
        .synonyms("sign in login connect new cliproxy proxy custom endpoint api key"),
    );
    entries.push(
        plain(
            "accounts-compare",
            "Compare providers",
            "Accounts",
            SettingsPage::CompareProviders,
        )
        .synonyms("capabilities supports tools mcp images plans resume subagents"),
    );
    entries.push(
        plain(
            "accounts-others",
            "Other providers",
            "Accounts",
            SettingsPage::OtherProviders,
        )
        .value(facts.others.trim_end_matches('.').to_owned())
        .synonyms("registry custom agents local models not connected turned off"),
    );
    for provider in facts.providers {
        let value = match provider.sign_ins {
            0 => "None added".to_owned(),
            n => format!("{n} added"),
        };
        let page = SettingsPage::Provider(provider.key.clone());
        entries.push(
            entry(
                format!("sign-in-order-{}", provider.key),
                "Sign-in order".to_owned(),
                format!("Accounts / {}", provider.label),
                SearchTarget::at(page, SettingsAnchor::SignInOrder),
            )
            .value(value)
            .synonyms("sources priority next account"),
        );
    }
}

/// One line of the Models group, before the lines of every role are put together by setting.
fn role_entry(
    role: &RoleFact,
    setting: &str,
    title: impl Into<SharedString>,
    anchor: SettingsAnchor,
) -> SearchEntry {
    SearchEntry::new(
        SearchGroup::Models,
        format!("role-{}-{setting}", role.key),
        title,
        format!("Models / {}", role.name),
        SearchTarget::at(SettingsPage::Models, anchor),
    )
}

pub(super) fn models(
    session: &DesktopSession,
    entries: &mut Vec<SearchEntry>,
    cx: &mut Context<DesktopSession>,
) {
    entries.push(
        SearchEntry::new(
            SearchGroup::Models,
            "page-models",
            "Models",
            "Settings",
            SearchTarget::page(SettingsPage::Models),
        )
        .synonyms("roles routing fallback approvals"),
    );
    if let Some((title, route)) = search_facts::thread(session) {
        entries.push(
            SearchEntry::new(
                SearchGroup::Models,
                "models-thread",
                format!("{title} runs on"),
                "Models",
                SearchTarget::page(SettingsPage::Models),
            )
            .value(route)
            .synonyms("this thread current model account"),
        );
    }
    let stage_names = WORKFLOW_STAGES.map(|stage| stage.name).join(" ");
    entries.push(
        SearchEntry::new(
            SearchGroup::Models,
            "workflow-stages",
            workflow_stages::TITLE,
            "Models",
            SearchTarget::at(SettingsPage::Models, SettingsAnchor::WorkflowStages),
        )
        .value(workflow_stages::stages_summary(session))
        .synonyms(format!(
            "workflow-first orchestration opt out direct {stage_names}"
        )),
    );
    let mut roles = search_facts::roles(session, cx);
    roles.sort_by(|a, b| a.name.cmp(&b.name));
    let role_anchor = |role: &RoleFact| SettingsAnchor::Role(role.key.clone());

    for role in &roles {
        entries.push(
            role_entry(role, "chain", "Route chain", role_anchor(role))
                .value(role.chain.clone())
                .synonyms("model order fallback first choice next model role"),
        );
    }
    let switching = |role: &RoleFact, setting: &'static str, title: &'static str, value| {
        role_entry(role, setting, title, role_anchor(role))
            .value(value)
            .repeated(setting, role.name.clone(), role.routes < 2)
    };
    for role in &roles {
        if let Some(rules) = &role.switching {
            entries.push(
                switching(
                    role,
                    "quota",
                    "Switch models when quota runs out",
                    on_off(rules.quota).into(),
                )
                .synonyms("fallback failover limit next model"),
            );
        }
    }
    for role in &roles {
        if let Some(rules) = &role.switching {
            entries.push(
                switching(
                    role,
                    "outage",
                    "Switch models when the provider is down",
                    rules.outage.clone(),
                )
                .synonyms("fallback failover outage next model"),
            );
        }
    }
    for role in &roles {
        if let Some(rules) = &role.switching {
            entries.push(
                switching(
                    role,
                    "recovery",
                    "When the first model recovers",
                    rules.recovery.into(),
                )
                .synonyms("failback switch back return"),
            );
        }
    }
    let approvals = || {
        roles.iter().flat_map(|role| {
            role.approvals.iter().map(move |rule| {
                let anchor = SettingsAnchor::RoleModel {
                    role: role.key.clone(),
                    model: rule.model_key.clone(),
                };
                (role, rule, anchor, format!("{} {}", role.name, rule.model))
            })
        })
    };
    for (role, rule, anchor, names) in approvals() {
        let setting = format!("ask-{}", rule.model_key);
        let title = format!("Ask first before using {}", rule.model);
        let ask = rule.values.ask_first;
        entries.push(
            role_entry(role, &setting, title, anchor)
                .value(on_off(ask))
                .synonyms("approval approve permission allow rule")
                .repeated("ask-first", names, !ask),
        );
    }
    for (role, rule, anchor, names) in approvals() {
        let setting = format!("keep-{}", rule.model_key);
        let title = format!("Keep quota free for {}", rule.model);
        let kept = rule.values.keep_free_pct;
        entries.push(
            role_entry(role, &setting, title, anchor)
                .value(super::approvals::keep_free_label(kept))
                .synonyms("approval reserve minimum remaining limit rule")
                .repeated("keep-free", names, kept.is_none()),
        );
    }
}
