//! The quiet lines under the list of Step 01: what is still open, and what the host's search could not do.

use akort_client::{StoreSnapshot, v1};
use akort_ui_session::providers::{dropped_notice, listing_notice};
use akort_ui_settings::routing::add_account::shorten_host_home;

use super::copy::joined;
use super::found::FoundLogin;
use super::model::{AccountRow, RowState};
use super::provider::ProviderView;

/// How the last search for logins ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) enum SearchEnd {
    #[default]
    Searched,
    /// The host answered without searching.
    NotSearched,
    Failed(String),
}

/// What the step's texts are made from besides its rows.
#[derive(Clone, Copy)]
pub(super) struct Sources<'a> {
    pub(super) snapshot: &'a StoreSnapshot,
    pub(super) found: &'a [FoundLogin],
    pub(super) issues: &'a [v1::LocalLoginIssue],
    pub(super) end: &'a SearchEnd,
}

/// Ends with exactly one full stop.
pub(super) fn sentence(text: &str) -> String {
    format!("{}.", text.trim().trim_end_matches('.'))
}

/// Ends a sentence with its reason, when there is one.
fn because(reason: &str) -> String {
    match reason.trim().trim_end_matches('.') {
        "" => ".".to_owned(),
        reason => format!(": {}", sentence(reason)),
    }
}

const UNNAMED: &str = "an unnamed provider";

/// The accounts being signed in to right now.
pub(super) fn waiting_names(rows: &[AccountRow]) -> Vec<String> {
    rows.iter()
        .filter(|row| matches!(row.state, RowState::SigningIn { .. }))
        .map(|row| row.name.clone())
        .collect()
}

fn waiting_note(rows: &[AccountRow]) -> Option<String> {
    let names = waiting_names(rows);
    let (appear, is) = match names.len() {
        0 => return None,
        1 => ("appears", "it is"),
        _ => ("appear", "they are"),
    };
    Some(format!(
        "You do not have to wait. {} {appear} in Settings, Accounts once {is} signed in.",
        joined(&names)
    ))
}

/// Providers with a login the host cannot copy, together when the reason is the same.
fn uncopyable(sources: Sources) -> Vec<(String, Vec<String>)> {
    let view = |key: &str| ProviderView::of(sources.snapshot, key);
    let held = sources.found.iter().filter_map(|row| {
        let provider = view(&row.login.provider);
        let reason = "this host does not offer to copy it".to_owned();
        (!provider.hooks.auth_import).then(|| (reason, provider.label.clone()))
    });
    let reported = sources.issues.iter().filter(|issue| issue.uncopyable);
    let reported = reported.map(|issue| {
        let name = match issue.provider_key.trim() {
            "" => UNNAMED.to_owned(),
            key => view(key).label.clone(),
        };
        let reason = issue.reason.trim().trim_end_matches('.');
        (reason.to_owned(), name)
    });
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for (reason, name) in reported.chain(held) {
        match groups.iter_mut().find(|(other, _)| *other == reason) {
            Some((_, names)) if names.contains(&name) => {}
            Some((_, names)) => names.push(name),
            None => groups.push((reason, vec![name])),
        }
    }
    groups
}

fn uncopyable_note(reason: &str, names: &[String], anything_else: bool) -> String {
    let (is, those) = match names.len() {
        1 => ("is", "that login"),
        _ => ("are", "those logins"),
    };
    let too = if anything_else { " too" } else { "" };
    let mut names = joined(names);
    if names.starts_with(UNNAMED) {
        names.replace_range(..1, "A");
    }
    format!(
        "{names} {is} signed in here{too}. Akort cannot copy {those} yet{}",
        because(reason)
    )
}

fn issue_note(issue: &v1::LocalLoginIssue, snapshot: &StoreSnapshot) -> String {
    let folder = shorten_host_home(&issue.source_path);
    let label = match issue.provider_key.as_str() {
        "" => String::new(),
        key => ProviderView::of(snapshot, key).label.clone(),
    };
    let place = match (label.as_str(), folder.as_str()) {
        ("", "") => "this computer".to_owned(),
        ("", folder) => folder.to_owned(),
        (label, "") => label.to_owned(),
        (label, folder) => format!("{label} in {folder}"),
    };
    format!(
        "Akort could not check {place} completely{}",
        because(&issue.reason)
    )
}

/// Everything worth a quiet line, most pressing first.
pub(super) fn notes(rows: &[AccountRow], sources: Sources) -> Vec<String> {
    let mut notes: Vec<String> = waiting_note(rows).into_iter().collect();
    let snapshot = sources.snapshot;
    if listing_notice(&snapshot.provider_listing).is_none() {
        let groups = uncopyable(sources);
        let uncopyable = groups
            .iter()
            .map(|(reason, names)| uncopyable_note(reason, names, !rows.is_empty()));
        notes.extend(uncopyable);
    }
    let other = sources.issues.iter().filter(|issue| !issue.uncopyable);
    notes.extend(other.map(|issue| issue_note(issue, snapshot)));
    notes.extend(dropped_notice(&snapshot.provider_listing));
    notes
}

#[cfg(test)]
mod tests {
    use super::super::provider::tests::{demo_five, listing};
    use super::*;

    #[test]
    fn an_issue_without_a_provider_or_a_reason_is_still_a_sentence() {
        let mut providers = demo_five();
        let mut nohooks = super::super::provider::tests::descriptor("nohooks", "NoHooks");
        nohooks.hooks = None;
        providers.push(nohooks);
        let snapshot = listing(providers);
        let issue = |provider: &str, reason: &str, uncopyable| v1::LocalLoginIssue {
            provider_key: provider.to_owned(),
            source_path: String::new(),
            reason: reason.to_owned(),
            uncopyable,
        };
        let issues = [
            issue("", "", true),
            issue("", "no room", true),
            issue("nohooks", "no room.", true),
            issue("codex", " ", false),
            issue("", ".", false),
        ];
        let sources = Sources {
            snapshot: &snapshot,
            found: &[],
            issues: &issues,
            end: &SearchEnd::Searched,
        };
        assert_eq!(
            notes(&[], sources),
            [
                "An unnamed provider is signed in here. Akort cannot copy that login yet.",
                "An unnamed provider and NoHooks are signed in here. Akort cannot copy those logins yet: no room.",
                "Akort could not check Codex completely.",
                "Akort could not check this computer completely.",
            ]
        );
    }
}
