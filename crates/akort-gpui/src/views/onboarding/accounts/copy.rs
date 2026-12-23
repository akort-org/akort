//! What Step 01 says: its title, notes and main button for every state, and why a row failed.

use crate::session::AccountCopyFailure;

use super::model::{AccountRow, COMPACT_ROWS, RowSource, RowState};
use super::provider::Provider;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::views::onboarding) enum Stage {
    Checking,
    Copying,
    /// At least one copy failed.
    Failed,
    Found,
    /// Nothing new, but Akort already has accounts.
    Returning,
    /// Only sign-ins that are not finished.
    SigningIn,
    Empty,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ButtonKind {
    Primary,
    Quiet,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ButtonAction {
    CopyTicked,
    NextStep,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MainButton {
    pub(super) label: String,
    pub(super) kind: ButtonKind,
    pub(super) action: ButtonAction,
}

/// Everything Step 01 shows besides the text being typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::views::onboarding) struct StepView {
    pub(super) stage: Stage,
    pub(super) rows: Vec<AccountRow>,
    pub(super) compact: bool,
    pub(super) title: String,
    pub(super) subtitle: String,
    pub(super) note: Option<String>,
    pub(super) footer: String,
    pub(super) button: MainButton,
    /// The provider chosen while another account is being added.
    pub(super) adding: Option<Provider>,
}

/// What the step knows about its rows' progress besides the rows themselves.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Progress {
    pub(super) checking: bool,
    pub(super) copying: bool,
    pub(super) finished: usize,
    pub(super) total: usize,
}

pub(super) fn failure_sentence(failure: AccountCopyFailure) -> &'static str {
    match failure {
        AccountCopyFailure::NoLogin => "No login was found when Akort tried to copy it.",
        AccountCopyFailure::NameTaken => "Another account already has this name.",
        AccountCopyFailure::NotAllowed => "This device is not allowed to add accounts.",
        AccountCopyFailure::Unsupported => "Akort cannot copy this login on this computer.",
        AccountCopyFailure::NoAnswer => "Akort did not get an answer in time. Try again.",
        AccountCopyFailure::Unknown => "Akort could not copy this login.",
    }
}

fn accounts(n: usize) -> String {
    format!("{n} account{}", if n == 1 { "" } else { "s" })
}

fn joined(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [only] => only.clone(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    }
}

/// Up to two names, else a count.
fn named_or_counted(names: &[String]) -> String {
    match names.len() {
        0..=2 => joined(names),
        n => accounts(n),
    }
}

/// The provider's name, with the account's own when another row of `among` has the same provider.
fn short_name(row: &AccountRow, among: &[&AccountRow]) -> String {
    let same = among.iter().filter(|r| r.provider == row.provider).count();
    let provider = row.provider.label();
    match same > 1 && !row.name.is_empty() {
        true => format!("{provider} ({})", row.name),
        false => provider.to_owned(),
    }
}

/// Names of the copied rows of this computer's logins that pass `keep`.
fn copied_names(rows: &[AccountRow], keep: fn(&AccountRow) -> bool) -> Vec<String> {
    let own = rows.iter().filter(|r| r.source == RowSource::ThisComputer);
    let copied: Vec<&AccountRow> = own.filter(|r| r.is_usable() || is_failed(r)).collect();
    let kept = copied.iter().filter(|row| keep(row));
    kept.map(|row| short_name(row, &copied)).collect()
}

fn is_failed(row: &AccountRow) -> bool {
    matches!(row.state, RowState::Failed(_))
}

/// "Claude was added. Codex was not".
fn outcome_title(rows: &[AccountRow]) -> String {
    let added = copied_names(rows, |row| row.state == RowState::Added);
    let failed = copied_names(rows, is_failed);
    let was = |n: usize| if n == 1 { "was" } else { "were" };
    let failed_part = format!("{} {} not", named_or_counted(&failed), was(failed.len()));
    if added.is_empty() {
        return format!("{failed_part} added");
    }
    let added_part = format!("{} {}", named_or_counted(&added), was(added.len()));
    format!("{added_part} added. {failed_part}")
}

/// The quiet line about logins the host cannot copy.
pub(super) fn not_copyable_note(providers: &[Provider], anything_else: bool) -> Option<String> {
    let names: Vec<String> = providers.iter().map(|p| p.label().to_owned()).collect();
    let (is, those) = match names.len() {
        0 => return None,
        1 => ("is", "that login"),
        _ => ("are", "those logins"),
    };
    let too = if anything_else { " too" } else { "" };
    Some(format!(
        "{} {is} signed in here{too}. Akort cannot copy {those} yet.",
        joined(&names)
    ))
}

fn waiting_names(rows: &[AccountRow]) -> Vec<String> {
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

fn stage_of(rows: &[AccountRow], progress: Progress) -> Stage {
    let any = |state: fn(&RowState) -> bool| rows.iter().any(|row| state(&row.state));
    if progress.copying {
        Stage::Copying
    } else if progress.checking {
        Stage::Checking
    } else if rows.iter().any(is_failed) {
        Stage::Failed
    } else if any(|s| matches!(s, RowState::Ready { .. })) {
        Stage::Found
    } else if rows.iter().any(AccountRow::is_usable) {
        Stage::Returning
    } else if rows.is_empty() {
        Stage::Empty
    } else {
        Stage::SigningIn
    }
}

fn headline(
    stage: Stage,
    rows: &[AccountRow],
    progress: Progress,
    compact: bool,
) -> (String, String) {
    let ready = rows
        .iter()
        .filter(|row| matches!(row.state, RowState::Ready { .. }))
        .count();
    let usable = rows.iter().filter(|row| row.is_usable()).count();
    let (title, subtitle) = match stage {
        Stage::Checking => (
            "Looking for accounts on this computer",
            "This takes a moment.",
        ),
        Stage::Copying => match progress.total {
            1 => (
                "Adding your account",
                "This takes a moment. Akort opens the next step when it is added.",
            ),
            2 => (
                "Adding your accounts",
                "This takes a moment. Akort opens the next step when both are added.",
            ),
            _ => (
                "Adding your accounts",
                "This takes a moment. Akort opens the next step when all are added.",
            ),
        },
        Stage::Failed => {
            let failed = copied_names(rows, is_failed);
            let logins = match failed.as_slice() {
                [only] => format!("your existing {only} login"),
                _ => "your existing logins".to_owned(),
            };
            let subtitle = format!("Nothing was changed in {logins}.");
            return (outcome_title(rows), subtitle);
        }
        Stage::Found => {
            let more = if usable > 0 { " more" } else { "" };
            let title = format!(
                "Akort found {ready}{more} account{}",
                if ready == 1 { "" } else { "s" }
            );
            if compact {
                let subtitle = "Untick any you do not want. Click a name to change it.";
                return (title, subtitle.to_owned());
            }
            let title = format!("{title} on this computer");
            let subtitle = match ready {
                1 => {
                    "Use it as it is, or rename it first. Akort copies the login and leaves the original alone."
                }
                _ => {
                    "Use them as they are, or rename them first. Akort copies each login and leaves the original alone."
                }
            };
            return (title, subtitle.to_owned());
        }
        Stage::Returning => (
            "Your accounts are ready",
            match usable {
                1 => "Your agents can use it now. Add another one, or continue.",
                _ => "Your agents can use them now. Add another one, or continue.",
            },
        ),
        Stage::SigningIn if waiting_names(rows).is_empty() => (
            "The sign-in did not finish",
            "Start it again, or sign in with the claude or codex command and check again.",
        ),
        Stage::SigningIn => (
            "Finish signing in",
            "Akort adds the account once the sign-in in your browser is done.",
        ),
        Stage::Empty => (
            "Connect your first account",
            "Akort runs agents on a subscription you already have. One account is enough to start.",
        ),
    };
    (title.to_owned(), subtitle.to_owned())
}

fn main_button(stage: Stage, rows: &[AccountRow], total: usize) -> MainButton {
    let button = |label: &str, kind, action| MainButton {
        label: label.to_owned(),
        kind,
        action,
    };
    let next = |label: &str, kind| button(label, kind, ButtonAction::NextStep);
    match stage {
        Stage::Checking => return next("Checking…", ButtonKind::Off),
        Stage::Copying if total == 1 => return next("Adding account…", ButtonKind::Off),
        Stage::Copying => return next("Adding accounts…", ButtonKind::Off),
        Stage::Empty => return next("Continue without one", ButtonKind::Quiet),
        Stage::Failed | Stage::Found | Stage::Returning | Stage::SigningIn => {}
    }
    let ticked: Vec<&AccountRow> = rows.iter().filter(|row| row.is_ticked()).collect();
    if !ticked.is_empty() {
        let kind = if ticked.iter().any(|row| has_problem(row)) {
            ButtonKind::Off
        } else {
            ButtonKind::Primary
        };
        let label = format!("Use {}", accounts(ticked.len()));
        return button(&label, kind, ButtonAction::CopyTicked);
    }
    if stage == Stage::Failed {
        let worked = copied_names(rows, AccountRow::is_usable);
        if !worked.is_empty() {
            let label = format!("Continue with {}", named_or_counted(&worked));
            return next(&label, ButtonKind::Primary);
        }
    }
    if rows.iter().any(AccountRow::is_usable) {
        return next("Continue", ButtonKind::Primary);
    }
    next("Continue without an account", ButtonKind::Quiet)
}

fn has_problem(row: &AccountRow) -> bool {
    matches!(
        row.state,
        RowState::Ready {
            ticked: true,
            problem: Some(_)
        }
    )
}

fn footer_text(stage: Stage, rows: &[AccountRow], progress: Progress) -> String {
    let usable = rows.iter().any(AccountRow::is_usable);
    let ticked = rows.iter().any(AccountRow::is_ticked);
    if stage == Stage::Copying {
        return format!("{} of {} done", progress.finished, progress.total);
    }
    if stage != Stage::Checking && rows.iter().any(has_problem) {
        return "Change the marked name first.".to_owned();
    }
    if stage == Stage::Failed && !ticked {
        let failed = copied_names(rows, is_failed);
        return match failed.as_slice() {
            [only] => format!("You can add {only} later in Settings, Accounts."),
            _ => "You can add the others later in Settings, Accounts.".to_owned(),
        };
    }
    if stage != Stage::Checking && !usable && !ticked {
        return "Agents cannot run until an account is connected.".to_owned();
    }
    "Change this any time in Settings, Accounts.".to_owned()
}

impl StepView {
    pub(super) fn new(
        rows: Vec<AccountRow>,
        progress: Progress,
        not_copyable: &[Provider],
    ) -> Self {
        let stage = stage_of(&rows, progress);
        let compact = rows.len() >= COMPACT_ROWS;
        let (title, subtitle) = headline(stage, &rows, progress, compact);
        let note = match stage {
            Stage::Checking | Stage::Copying => None,
            _ => waiting_note(&rows).or_else(|| not_copyable_note(not_copyable, !rows.is_empty())),
        };
        Self {
            stage,
            compact,
            title,
            subtitle,
            note,
            footer: footer_text(stage, &rows, progress),
            button: main_button(stage, &rows, progress.total),
            adding: None,
            rows,
        }
    }

    pub(super) fn ticked(&self) -> usize {
        self.rows.iter().filter(|row| row.is_ticked()).count()
    }

    pub(in crate::views::onboarding) fn usable(&self) -> usize {
        self.rows.iter().filter(|row| row.is_usable()).count()
    }

    /// Ticked and tickable rows.
    pub(super) fn selected(&self) -> (usize, usize) {
        let ready = |row: &&AccountRow| matches!(row.state, RowState::Ready { .. });
        (self.ticked(), self.rows.iter().filter(ready).count())
    }

    /// The provider being added and whether there is a login of it that stays as it is.
    pub(in crate::views::onboarding) fn adding_beside(&self) -> Option<&'static str> {
        let provider = self.adding?;
        let has_one = self.rows.iter().any(|row| {
            row.provider == provider
                && (row.source != RowSource::SignIn || row.state == RowState::Added)
        });
        has_one.then(|| provider.label())
    }

    pub(in crate::views::onboarding) fn is_adding(&self) -> bool {
        self.adding.is_some()
    }

    /// Nothing here is copied from this computer, only signed in to.
    pub(in crate::views::onboarding) fn is_sign_in_only(&self) -> bool {
        matches!(self.stage, Stage::Empty | Stage::SigningIn)
    }

    pub(in crate::views::onboarding) fn has_failed(&self) -> bool {
        self.stage == Stage::Failed
    }

    /// One line for the last step's summary.
    pub(in crate::views::onboarding) fn summary(&self) -> String {
        let usable: Vec<&AccountRow> = self.rows.iter().filter(|r| r.is_usable()).collect();
        match self.stage {
            Stage::Checking => return self.title.clone() + "…",
            Stage::Copying => return format!("{} {}", self.button.label, self.footer),
            Stage::Failed => return self.title.clone(),
            _ if usable.is_empty() => {
                return match self.ticked() {
                    0 => "None yet. Add one any time in Settings, Accounts.".to_owned(),
                    n => format!("{} ticked in step 1, not added yet", accounts(n)),
                };
            }
            _ => {}
        }
        const NAMED: usize = 3;
        let names: Vec<String> = usable
            .iter()
            .take(NAMED)
            .map(|row| short_name(row, &usable))
            .collect();
        let rest = match usable.len().saturating_sub(NAMED) {
            0 => String::new(),
            n => format!(" and {n} more"),
        };
        format!(
            "{} ready: {}{rest}",
            accounts(usable.len()),
            names.join(", ")
        )
    }

    /// Why each failed copy failed, naming its account.
    pub(in crate::views::onboarding) fn failures(&self) -> Vec<String> {
        let rows: Vec<&AccountRow> = self.rows.iter().collect();
        self.rows
            .iter()
            .filter_map(|row| match row.state {
                RowState::Failed(failure) => Some(format!(
                    "{} was not added. {}",
                    short_name(row, &rows),
                    failure_sentence(failure)
                )),
                _ => None,
            })
            .collect()
    }
}

#[cfg(test)]
#[path = "copy_tests.rs"]
mod tests;
