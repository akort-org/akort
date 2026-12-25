//! What Step 01 says: its title, notes and main button for every state, and why a row failed.

use std::sync::Arc;

use akort_ui_session::providers::{ListingNotice, listing_notice};
use akort_ui_session::session::AccountCopyFailure;

use super::model::{AccountRow, COMPACT_ROWS, RowSource, RowState};
use super::notes::{SearchEnd, Sources, notes, sentence, waiting_names};
use super::provider::{ProviderView, sign_in_providers, terminal_commands};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::onboarding) enum Stage {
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
    /// No rows, and nobody knows whether the host has logins.
    NotSearched,
    /// The host does not say which providers it has, so nothing can be added.
    Blocked,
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
pub(in crate::onboarding) struct StepView {
    pub(super) stage: Stage,
    pub(super) rows: Vec<AccountRow>,
    pub(super) compact: bool,
    pub(super) title: String,
    pub(super) subtitle: String,
    pub(super) notes: Vec<String>,
    /// Stands out from the notes: why nothing can be added, or why nothing was searched.
    pub(super) notice: Option<String>,
    pub(super) footer: String,
    pub(super) button: MainButton,
    /// The host searches now, or will once the copy ends.
    pub(super) searching: bool,
    /// The provider chosen while another account is being added.
    pub(super) adding: Option<Arc<ProviderView>>,
    /// The providers a sign-in can be started for, in host order.
    pub(super) sign_ins: Vec<Arc<ProviderView>>,
    pub(super) commands: Vec<String>,
}

/// What the step knows about its rows' progress besides the rows themselves.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Progress {
    pub(super) checking: bool,
    pub(super) copying: bool,
    pub(super) finished: usize,
    pub(super) total: usize,
}

pub(super) fn failure_sentence(failure: AccountCopyFailure, provider: &ProviderView) -> String {
    let sentence = match failure {
        AccountCopyFailure::Unsupported => {
            return format!("This host cannot copy a login for {}.", provider.label);
        }
        // Any argument the host refuses ends here, so the text names only what was sent.
        AccountCopyFailure::NoLogin => {
            "The host did not accept this login folder or name. Check them and try again."
        }
        AccountCopyFailure::NameTaken => "Another account already has this name.",
        AccountCopyFailure::NotAllowed => "This device is not allowed to add accounts.",
        AccountCopyFailure::NoAnswer => "Akort did not get an answer in time. Try again.",
        AccountCopyFailure::Unknown => "Akort could not copy this login.",
    };
    sentence.to_owned()
}

fn accounts(n: usize) -> String {
    format!("{n} account{}", if n == 1 { "" } else { "s" })
}

fn listed(names: &[String], word: &str) -> String {
    match names {
        [] => String::new(),
        [only] => only.clone(),
        [first @ .., last] => format!("{} {word} {last}", first.join(", ")),
    }
}

pub(super) fn joined(names: &[String]) -> String {
    listed(names, "and")
}

/// "Claude, Codex or Antigravity".
pub(super) fn either(names: &[String]) -> String {
    listed(names, "or")
}

/// "the claude or codex command".
pub(super) fn command_text(commands: &[String]) -> String {
    match commands {
        [] => "the provider's own command".to_owned(),
        commands => format!("the {} command", either(commands)),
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
    let same = among
        .iter()
        .filter(|r| r.provider.key == row.provider.key)
        .count();
    let provider = &row.provider.account_label;
    match same > 1 && !row.name.is_empty() {
        true => format!("{provider} ({})", row.name),
        false => provider.clone(),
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

/// `end` counts once the host's list of providers is there or cannot be had.
fn notice_of(listing: Option<ListingNotice>, end: &SearchEnd) -> Option<String> {
    match (listing, end) {
        (Some(blocked @ (ListingNotice::HostTooOld | ListingNotice::Denied)), _) => {
            Some(blocked.text().to_owned())
        }
        (_, SearchEnd::Failed(error)) => {
            Some(format!("The search for accounts failed: {}", sentence(error)))
        }
        (None, SearchEnd::NotSearched) => Some(
            "This host did not search its computer, so accounts signed in there may be missing here."
                .to_owned(),
        ),
        (Some(ListingNotice::Loading), _) | (None, SearchEnd::Searched) => None,
    }
}

fn stage_of(rows: &[AccountRow], progress: Progress, blocked: bool, has_notice: bool) -> Stage {
    let any = |state: fn(&RowState) -> bool| rows.iter().any(|row| state(&row.state));
    if progress.copying {
        Stage::Copying
    } else if progress.checking {
        Stage::Checking
    } else if blocked {
        Stage::Blocked
    } else if rows.iter().any(is_failed) {
        Stage::Failed
    } else if any(|s| matches!(s, RowState::Ready { .. })) {
        Stage::Found
    } else if rows.iter().any(AccountRow::is_usable) {
        Stage::Returning
    } else if rows.is_empty() && has_notice {
        Stage::NotSearched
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
    commands: &[String],
    can_add: bool,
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
                1 if !can_add => "Your agents can use it now.",
                _ if !can_add => "Your agents can use them now.",
                1 => "Your agents can use it now. Add another one, or continue.",
                _ => "Your agents can use them now. Add another one, or continue.",
            },
        ),
        Stage::SigningIn if waiting_names(rows).is_empty() => {
            let subtitle = format!(
                "Start it again, or sign in with {} and check again.",
                command_text(commands)
            );
            return ("The sign-in did not finish".to_owned(), subtitle);
        }
        Stage::SigningIn if rows.iter().any(|row| row.code_step.is_some()) => (
            "Finish signing in",
            "Akort adds the account once the sign-in is done and its code is checked.",
        ),
        Stage::SigningIn => (
            "Finish signing in",
            "Akort adds the account once the sign-in in your browser is done.",
        ),
        Stage::Empty => (
            "Connect your first account",
            "Akort runs agents on a subscription you already have. One account is enough to start.",
        ),
        Stage::NotSearched => (
            "Akort could not look for accounts",
            "Check again, or sign in to an account here.",
        ),
        Stage::Blocked if usable > 0 => (
            "Your accounts are ready",
            "Your agents can use what this host already has.",
        ),
        Stage::Blocked => (
            "No account can be added here",
            "You can continue and connect one later.",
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
        Stage::Empty | Stage::NotSearched => {
            return next("Continue without one", ButtonKind::Quiet);
        }
        Stage::Failed | Stage::Found | Stage::Returning | Stage::SigningIn | Stage::Blocked => {}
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
    pub(super) fn new(rows: Vec<AccountRow>, mut progress: Progress, sources: Sources) -> Self {
        let snapshot = sources.snapshot;
        let listing = listing_notice(&snapshot.provider_listing);
        let notice = notice_of(listing, sources.end);
        progress.checking |= listing == Some(ListingNotice::Loading) && notice.is_none();
        let blocked = matches!(
            listing,
            Some(ListingNotice::HostTooOld | ListingNotice::Denied)
        );
        let stage = stage_of(&rows, progress, blocked, notice.is_some());
        let sign_ins = sign_in_providers(snapshot);
        let commands = terminal_commands(snapshot);
        let compact = rows.len() >= COMPACT_ROWS;
        let can_add = !sign_ins.is_empty();
        let (title, subtitle) = headline(stage, &rows, progress, compact, &commands, can_add);
        let busy = matches!(stage, Stage::Checking | Stage::Copying);
        let notes = match busy {
            true => Vec::new(),
            false => notes(&rows, sources),
        };
        Self {
            stage,
            compact,
            title,
            subtitle,
            notes,
            notice: notice.filter(|_| !busy),
            footer: footer_text(stage, &rows, progress),
            button: main_button(stage, &rows, progress.total),
            searching: progress.checking,
            adding: None,
            sign_ins,
            commands,
            rows,
        }
    }

    pub(super) fn ticked(&self) -> usize {
        self.rows.iter().filter(|row| row.is_ticked()).count()
    }

    pub(in crate::onboarding) fn usable(&self) -> usize {
        self.rows.iter().filter(|row| row.is_usable()).count()
    }

    /// Ticked and tickable rows.
    pub(super) fn selected(&self) -> (usize, usize) {
        let ready = |row: &&AccountRow| matches!(row.state, RowState::Ready { .. });
        (self.ticked(), self.rows.iter().filter(ready).count())
    }

    /// The provider being added and whether there is a login of it that stays as it is.
    pub(in crate::onboarding) fn adding_beside(&self) -> Option<&str> {
        let provider = self.adding.as_ref()?;
        let has_one = self.rows.iter().any(|row| {
            row.provider.key == provider.key
                && (row.source != RowSource::SignIn || row.state == RowState::Added)
        });
        has_one.then_some(provider.label.as_str())
    }

    pub(in crate::onboarding) fn is_adding(&self) -> bool {
        self.adding.is_some()
    }

    /// Nothing here is copied from this computer, only signed in to.
    pub(in crate::onboarding) fn is_sign_in_only(&self) -> bool {
        matches!(
            self.stage,
            Stage::Empty | Stage::SigningIn | Stage::NotSearched
        )
    }

    /// The list has its own "Check again" where no card beside it has one.
    pub(super) fn list_checks_again(&self) -> bool {
        self.notice.is_none()
            && matches!(self.stage, Stage::Failed | Stage::Found | Stage::Returning)
    }

    /// Another account can be signed in to from here.
    pub(super) fn can_add(&self) -> bool {
        !self.sign_ins.is_empty()
    }

    pub(in crate::onboarding) fn has_failed(&self) -> bool {
        self.stage == Stage::Failed
    }

    /// One line for the last step's summary.
    pub(in crate::onboarding) fn summary(&self) -> String {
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
    pub(in crate::onboarding) fn failures(&self) -> Vec<String> {
        let rows: Vec<&AccountRow> = self.rows.iter().collect();
        self.rows
            .iter()
            .filter_map(|row| match row.state {
                RowState::Failed(failure) => Some(format!(
                    "{} was not added. {}",
                    short_name(row, &rows),
                    failure_sentence(failure, &row.provider)
                )),
                _ => None,
            })
            .collect()
    }
}

#[cfg(test)]
#[path = "copy_tests.rs"]
mod tests;
