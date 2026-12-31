//! What stops a step because of its design, in words, and what the owner can do about it.

use akort_client::DesignGateNeed;

use crate::v1::{DesignGateBlock as Block, DesignGateState as State};

/// How many of the UI files are named.
const MAX_NAMED_FILES: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MainAction {
    Attach,
    AttachAgain,
    Approve,
    /// The next move is not the owner's.
    Nothing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Situation {
    pub block: Option<Block>,
    pub message: Option<String>,
    pub main: MainAction,
    pub approve_refusal: Option<&'static str>,
    /// The review is skipped, and that still counts.
    pub is_skipped: bool,
    pub has_design: bool,
}

/// The block now; the gate is also read alone and can be newer than the list that named the block.
fn current_block(need: &DesignGateNeed, state: State, has_design: bool) -> Option<Block> {
    let block = need.block?;
    let follows_the_gate = match block {
        Block::NoDesign => has_design || state == State::Waived,
        Block::AwaitingReview | Block::ChangesRequested => true,
        Block::StepChanged | Block::FilesChanged | Block::RecordMismatch => false,
    };
    if !follows_the_gate {
        return Some(block);
    }
    match state {
        State::Approved | State::Waived => None,
        State::Revise => Some(Block::ChangesRequested),
        State::Pending => Some(Block::AwaitingReview),
    }
}

fn needs_a_design(need: &DesignGateNeed) -> String {
    if !need.required {
        return "The skip was taken back. Attach a design or skip the review again.".to_owned();
    }
    let named = need.ui_scopes.len().min(MAX_NAMED_FILES);
    let mut files = need.ui_scopes[..named].join(", ");
    if need.ui_scopes.len() > named {
        files.push_str(" and more");
    }
    if files.is_empty() {
        "This step changes UI files, so it needs a design first.".to_owned()
    } else {
        format!("This step changes UI files ({files}), so it needs a design first.")
    }
}

pub(super) fn situation(
    need: Option<&DesignGateNeed>,
    state: Option<State>,
    has_design: bool,
) -> Situation {
    let state = state.unwrap_or(State::Pending);
    let block = need.and_then(|need| current_block(need, state, has_design));
    let is_old = need.is_some_and(|need| need.step_changed);
    let is_optional = need.is_some_and(|need| !need.required);
    let (message, main) = match block {
        Some(Block::NoDesign) => (need.map(needs_a_design), MainAction::Attach),
        Some(Block::AwaitingReview) => (None, MainAction::Approve),
        Some(Block::ChangesRequested) => (
            Some("Waiting for a new version.".to_owned()),
            MainAction::Nothing,
        ),
        Some(Block::StepChanged) => (
            Some(
                "The step changed after this design was attached, so it cannot be approved. Attach it again or skip the review."
                    .to_owned(),
            ),
            MainAction::AttachAgain,
        ),
        Some(Block::FilesChanged) => (
            Some("The files changed after the design was attached.".to_owned()),
            MainAction::AttachAgain,
        ),
        Some(Block::RecordMismatch) => (
            Some(
                "Akort's record of this decision is inconsistent. Attach the design again or skip the review."
                    .to_owned(),
            ),
            MainAction::AttachAgain,
        ),
        None if state == State::Pending && !has_design => (
            Some("This step has no design, and nothing waits for one.".to_owned()),
            MainAction::Attach,
        ),
        None if state == State::Pending => (
            is_optional.then(|| {
                "This step changes no UI files, so it can start without a review.".to_owned()
            }),
            if is_old {
                MainAction::AttachAgain
            } else {
                MainAction::Approve
            },
        ),
        None => (None, MainAction::Nothing),
    };
    let approve_refusal = match block {
        Some(Block::FilesChanged) => Some("The files changed. Attach the design again"),
        Some(Block::RecordMismatch) => Some("Attach the design again first"),
        Some(Block::StepChanged) => Some("The step changed. Attach the design again"),
        _ => is_old.then_some("The step changed. Attach the design again"),
    };
    let is_unverified = need.is_some_and(|need| need.unverified);
    let unverified = is_unverified.then(|| "The design files were not checked yet.".to_owned());
    let message: Vec<String> = message.into_iter().chain(unverified).collect();
    Situation {
        block,
        message: (!message.is_empty()).then(|| message.join(" ")),
        main,
        approve_refusal,
        is_skipped: state == State::Waived && block.is_none(),
        has_design,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn need(block: Option<Block>) -> DesignGateNeed {
        DesignGateNeed {
            mission_id: "m".to_owned(),
            required: true,
            block,
            unverified: false,
            ui_scopes: vec!["src/App.tsx".to_owned()],
            step_changed: false,
        }
    }

    #[test]
    fn each_block_says_what_is_wrong_and_what_to_do() {
        let cases = [
            (Block::NoDesign, false, "(src/App.tsx)", MainAction::Attach),
            (
                Block::StepChanged,
                true,
                "step changed",
                MainAction::AttachAgain,
            ),
            (
                Block::FilesChanged,
                true,
                "files changed",
                MainAction::AttachAgain,
            ),
            (
                Block::RecordMismatch,
                true,
                "inconsistent",
                MainAction::AttachAgain,
            ),
        ];
        for (block, has_design, text, main) in cases {
            let now = situation(Some(&need(Some(block))), Some(State::Pending), has_design);
            assert_eq!((now.block, now.main), (Some(block), main));
            assert!(now.message.is_some_and(|message| message.contains(text)));
            assert_eq!(now.approve_refusal.is_some(), has_design, "{block:?}");
        }
        let waits = situation(
            Some(&need(Some(Block::ChangesRequested))),
            Some(State::Revise),
            true,
        );
        assert_eq!(waits.main, MainAction::Nothing);
        assert_eq!(waits.message.as_deref(), Some("Waiting for a new version."));
        let review = situation(
            Some(&need(Some(Block::AwaitingReview))),
            Some(State::Pending),
            true,
        );
        assert_eq!((review.main, review.message), (MainAction::Approve, None));
    }

    #[test]
    fn a_step_without_ui_files_can_be_approved_unless_it_changed() {
        let mut optional = DesignGateNeed {
            required: false,
            ..need(None)
        };
        let now = situation(Some(&optional), Some(State::Pending), true);
        assert_eq!(now.main, MainAction::Approve);
        assert!(now.message.is_some_and(|text| text.contains("no UI files")));

        optional.step_changed = true;
        let now = situation(Some(&optional), Some(State::Pending), true);
        assert_eq!(now.main, MainAction::AttachAgain);
        assert!(now.approve_refusal.is_some());

        optional.block = Some(Block::NoDesign);
        let taken_back = situation(Some(&optional), Some(State::Pending), false);
        assert!(
            taken_back
                .message
                .is_some_and(|text| text.contains("skip was taken back"))
        );
    }

    #[test]
    fn a_newer_gate_wins_over_the_list() {
        let old = need(Some(Block::NoDesign));
        let attached = situation(Some(&old), Some(State::Pending), true);
        assert_eq!(attached.block, Some(Block::AwaitingReview));
        let skipped = situation(Some(&old), Some(State::Waived), false);
        assert!(skipped.is_skipped && skipped.block.is_none());
        let waiting = need(Some(Block::AwaitingReview));
        assert_eq!(
            situation(Some(&waiting), Some(State::Approved), true).block,
            None
        );

        // A skip for an earlier form of the step no longer counts.
        let changed = need(Some(Block::StepChanged));
        assert!(!situation(Some(&changed), Some(State::Waived), false).is_skipped);
    }
}
