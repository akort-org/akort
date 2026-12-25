//! What the Usage page measures: a scope and, for accounts and providers, which one.

use std::collections::BTreeSet;

use super::*;
use crate::settings::parts::select;

/// One thing that can be measured, by the key its usage is recorded under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Choice {
    pub(super) key: String,
    pub(super) label: String,
}

#[derive(Debug, Clone, Default)]
struct UsagePicks {
    scope: UsageScope,
    account: Option<String>,
    provider: Option<String>,
}

#[derive(Default)]
struct UsageUi(HashMap<EntityId, UsagePicks>);

impl gpui::Global for UsageUi {}

fn picks<'a>(session: &DesktopSession, cx: &'a mut Context<DesktopSession>) -> &'a mut UsagePicks {
    let ui = cx.default_global::<UsageUi>();
    ui.0.entry(session.entity_id).or_default()
}

pub(super) fn pick_scope(
    session: &DesktopSession,
    scope: UsageScope,
    cx: &mut Context<DesktopSession>,
) {
    picks(session, cx).scope = scope;
    cx.notify();
}

/// The scope with what it measures; `None` when the workspace has nothing to measure there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Subject {
    Thread(Option<Choice>),
    Agent(Option<Choice>),
    Account(Option<Choice>),
    Provider(Option<Choice>),
}

impl Subject {
    pub(super) fn of(session: &DesktopSession, cx: &mut Context<DesktopSession>) -> Self {
        let UsagePicks {
            scope,
            account,
            provider,
        } = picks(session, cx).clone();
        match scope {
            UsageScope::Tree => Self::Thread(session.active_mission().map(|mission| Choice {
                key: session.active_mission_id.clone(),
                label: match mission.title.trim() {
                    "" => "Untitled thread".to_owned(),
                    title => title.to_owned(),
                },
            })),
            UsageScope::Thread => {
                Self::Agent(measured_agent(session).map(|(key, label)| Choice { key, label }))
            }
            UsageScope::Account => Self::Account(chosen(
                accounts(&session.snapshot),
                [account, route_in_use(session).map(|(_, account)| account)],
            )),
            UsageScope::Provider => Self::Provider(chosen(
                usage_providers(&session.snapshot),
                [provider, route_in_use(session).map(|(harness, _)| harness)],
            )),
        }
    }

    pub(super) const fn scope(&self) -> UsageScope {
        match self {
            Self::Thread(_) => UsageScope::Tree,
            Self::Agent(_) => UsageScope::Thread,
            Self::Account(_) => UsageScope::Account,
            Self::Provider(_) => UsageScope::Provider,
        }
    }
}

/// The open agent, else the selected one, else the thread's coordinator, with its title.
pub(super) fn measured_agent(session: &DesktopSession) -> Option<(String, String)> {
    let id = session
        .inline_agent
        .as_ref()
        .map(|t| t.agent_id.clone())
        .or_else(|| session.selected_agent_id.clone())
        .or_else(|| session.coordinator_agent_id())
        .filter(|id| !id.is_empty())?;
    let agent = session.snapshot.agents.get(&id)?;
    let title = if agent.title.trim().is_empty() {
        "Untitled agent".to_owned()
    } else {
        agent.title.clone()
    };
    Some((id, title))
}

/// Provider and account the measured agent runs on, else those used last: the pickers' default.
fn route_in_use(session: &DesktopSession) -> Option<(String, String)> {
    let snapshot = &session.snapshot;
    let harness_of = |account: &str| {
        let account = snapshot.accounts.get(account)?;
        Some(account.harness_key.clone())
    };
    let pinned = measured_agent(session).and_then(|(agent, _)| {
        let pin = snapshot.pins.get(&agent)?;
        let routed = || pin.route.as_ref().map(|route| route.harness_key.clone());
        let harness = harness_of(&pin.account_key).or_else(routed)?;
        Some((harness, pin.account_key.clone()))
    });
    pinned.or_else(|| {
        let known = snapshot
            .usage_samples
            .values()
            .filter(|sample| snapshot.accounts.contains_key(&sample.account_key));
        let when = |sample: &&v1::UsageSample| sample.occurred_at.map_or(0, |at| at.seconds);
        let last = &known.max_by_key(when)?.account_key;
        Some((harness_of(last)?, last.clone()))
    })
}

/// The first wish that still exists, else the first choice.
fn chosen(choices: Vec<Choice>, wishes: [Option<String>; 2]) -> Option<Choice> {
    let wished = wishes
        .iter()
        .flatten()
        .find_map(|key| choices.iter().find(|choice| choice.key == *key));
    wished.or(choices.first()).cloned()
}

/// Every account, by provider and name; accounts that share a name also show their id.
fn accounts(snapshot: &StoreSnapshot) -> Vec<Choice> {
    let mut choices: Vec<Choice> = snapshot
        .accounts
        .iter()
        .map(|(key, account)| {
            let provider = providers::provider_label(snapshot, &account.harness_key);
            let name = Some(account.label.trim()).filter(|name| !name.is_empty());
            Choice {
                key: key.clone(),
                label: format!("{provider}: {}", name.unwrap_or(key)),
            }
        })
        .collect();
    choices.sort_by(|a, b| (&a.label, &a.key).cmp(&(&b.label, &b.key)));
    let mut seen = HashSet::new();
    let repeated: HashSet<String> = choices
        .iter()
        .filter(|choice| !seen.insert(choice.label.clone()))
        .map(|choice| choice.label.clone())
        .collect();
    for choice in &mut choices {
        if repeated.contains(&choice.label) {
            choice.label = format!("{} ({})", choice.label, choice.key);
        }
    }
    choices
}

/// Providers under the keys usage is recorded with: connected ones, and any with accounts.
fn usage_providers(snapshot: &StoreSnapshot) -> Vec<Choice> {
    let mut keys: BTreeSet<String> = snapshot
        .accounts
        .values()
        .map(|account| account.harness_key.clone())
        .filter(|key| !key.is_empty())
        .collect();
    for entry in providers::provider_groups(snapshot).connected {
        if !keys
            .iter()
            .any(|key| providers::same_provider(key, &entry.key))
        {
            keys.insert(entry.key);
        }
    }
    let mut choices: Vec<Choice> = keys
        .into_iter()
        .map(|key| Choice {
            label: providers::provider_label(snapshot, &key),
            key,
        })
        .collect();
    choices.sort_by(|a, b| (&a.label, &a.key).cmp(&(&b.label, &b.key)));
    choices
}

/// Longest name a picker shows; the end stays, since that is where similar names differ.
const PICKER_CHARS: usize = 48;

fn picker_label(label: &str) -> SharedString {
    let chars: Vec<char> = label.chars().collect();
    if chars.len() <= PICKER_CHARS {
        return label.to_owned().into();
    }
    let half = PICKER_CHARS / 2;
    let start: String = chars[..half].iter().collect();
    let end: String = chars[chars.len() - half + 1..].iter().collect();
    format!("{start}…{end}").into()
}

fn options(choices: Vec<Choice>) -> impl Iterator<Item = (SharedString, String)> {
    choices
        .into_iter()
        .map(|choice| (picker_label(&choice.label), choice.key))
}

fn subject_name(choice: &Choice, bump: f32) -> Div {
    let selector = format!("usage-subject:{}", choice.label);
    components::title(theme::size::NODE_TITLE + bump, choice.label.clone())
        .debug_selector(move || selector)
        .min_w_0()
        .truncate()
}

pub(super) fn render_subject(
    session: &DesktopSession,
    subject: &Subject,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let scope = subject.scope();
    let scopes = components::segmented(
        [
            (UsageScope::Tree, "Thread"),
            (UsageScope::Thread, "Agent"),
            (UsageScope::Account, "Account"),
            (UsageScope::Provider, "Provider"),
        ]
        .map(|(target, label)| {
            let id = format!("usage-scope-{label}");
            components::segment(SharedString::from(id.clone()), label, scope == target)
                .debug_selector(move || id)
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| pick_scope(s, target, cx)))
        }),
    );
    let snapshot = &session.snapshot;
    let named = match subject {
        Subject::Thread(choice) | Subject::Agent(choice) => {
            choice.as_ref().map(|choice| subject_name(choice, bump))
        }
        Subject::Account(choice) => choice.as_ref().map(|choice| {
            select(
                session,
                "usage-account",
                picker_label(&choice.label),
                options(accounts(snapshot)),
                |s, key, cx| picks(s, cx).account = Some(key),
                bump,
                cx,
            )
        }),
        Subject::Provider(choice) => choice.as_ref().map(|choice| {
            select(
                session,
                "usage-provider",
                picker_label(&choice.label),
                options(usage_providers(snapshot)),
                |s, key, cx| picks(s, cx).provider = Some(key),
                bump,
                cx,
            )
        }),
    };
    row()
        .flex_wrap()
        .gap(px(12.0))
        .child(scopes)
        .children(named)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_and_repeated_account_names_stay_apart() {
        let mut snapshot = StoreSnapshot::default();
        let harness = v1::Harness {
            harness_key: "claude".to_owned(),
            label: "Claude".to_owned(),
            ..Default::default()
        };
        std::sync::Arc::make_mut(&mut snapshot.harnesses).insert("claude".to_owned(), harness);
        let long = "work account of the whole infrastructure team in Istanbul";
        for (key, label) in [("a", long), ("b", long), ("c", "Max")] {
            let account = v1::Account {
                harness_key: "claude".to_owned(),
                label: label.to_owned(),
                ..Default::default()
            };
            std::sync::Arc::make_mut(&mut snapshot.accounts).insert(key.to_owned(), account);
        }
        let shown: Vec<String> = accounts(&snapshot)
            .iter()
            .map(|choice| picker_label(&choice.label).to_string())
            .collect();
        assert_eq!(shown[0], "Claude: Max");
        assert!(shown[1].ends_with("(a)") && shown[2].ends_with("(b)"));
        assert!(
            shown
                .iter()
                .all(|name| name.chars().count() <= PICKER_CHARS)
        );
    }
}
