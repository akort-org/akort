//! A plan step from its commit through its design to its start, seen in an inspector that is open all the time.

use akort_client::MemoryDeviceStorage;
use akort_gpui::v1::{DesignGateBlock, WorktreePolicy};

use crate::host::Host;
use crate::plan::{DESIGN, LAUNCHED, Member, STEP, digest_in, write_design};
use crate::window::{App, VERSION};

/// A mission with a Lead at work, and the inspector open before there is any step.
pub struct Review {
    pub app: App,
    pub host: Host,
    pub root: Member,
    pub lead: Member,
}

impl Review {
    pub fn open(policy: WorktreePolicy) -> Self {
        let host = Host::new();
        let root = host.mission(policy, "ready");
        let lead = host.spawn_lead(&root);
        let mut app = App::open(&host, &MemoryDeviceStorage::default(), VERSION, &root);
        app.show_inspector();
        app.until("an inspector without a step", |app| {
            app.has("design-nothing-open") && app.saw("No step needs a design")
        });
        Self {
            app,
            host,
            root,
            lead,
        }
    }

    /// The Lead commits the step, and the app hears of it by itself.
    pub fn commit_step(&mut self) {
        assert_eq!(self.app.block(), None);
        self.app.forget_text();
        self.host.commit_step(&self.lead, "src/App.tsx");
        self.app.until("the step to need a design", |app| {
            app.saw("Needs a design") && app.has("design-attach")
        });
        assert_eq!(self.app.block(), Some(DesignGateBlock::NoDesign));
        assert!(self.app.saw("(src/App.tsx)"), "it names the file");
    }

    /// The Lead writes a design in its folder and attaches it; returns the digest.
    fn attach_as_lead(&self, color: &str) -> String {
        let folder = self.host.folder_of(&self.lead);
        write_design(&folder, color);
        let digest = digest_in(&folder, DESIGN);
        self.host.attach_design(&self.lead);
        digest
    }

    /// Run ready leaves the step alone and leads to its review.
    fn run_ready_is_refused(&mut self) {
        self.host.work_off(&self.root.mission);
        self.app.show_plan();
        self.app.click_when_there("plan-run-ready");
        self.app.click_when_there("plan-open-design-review");
        assert!(!self.host.is_step_running());
        self.app
            .until("the review", |app| app.has("design-gate-message"));
    }

    /// Run ready starts the step, and its owner is told.
    pub fn run_ready_starts(mut self) {
        self.host.work_off(&self.root.mission);
        assert!(!self.host.is_step_running());
        self.app.show_plan();
        self.app.click_when_there("plan-run-ready");
        let host = &self.host;
        self.app
            .until("the step to start", |_| host.is_step_running());
        let told = self.host.turn(&self.lead, LAUNCHED);
        assert!(told.text.contains(STEP), "{}", told.text);
        self.app.quit();
    }
}

#[test]
fn a_committed_step_asks_for_a_design_by_itself_and_starts_once_its_review_is_skipped() {
    let mut review = Review::open(WorktreePolicy::IsolatedPerLane);
    review.commit_step();
    review.run_ready_is_refused();

    review.app.click_when_there("design-waive");
    review.app.write_reason("A change without a new view");
    review.app.click_when_there("design-gate-submit");
    review.app.until("the skip", |app| {
        app.has("design-revoke-waiver") && app.block().is_none()
    });
    review.run_ready_starts();
}

#[test]
fn a_design_from_the_leads_worktree_shows_up_by_itself_and_its_approval_opens_the_step() {
    let mut review = Review::open(WorktreePolicy::IsolatedPerLane);
    review.commit_step();
    let folder = review.host.folder_of(&review.lead);
    assert!(!folder.starts_with(review.host.repo.main()), "{folder:?}");

    let digest = review.attach_as_lead("#3b82f6");
    review.app.until_reviewable(1, &digest);
    review.app.approve();
    review.run_ready_starts();
}

#[test]
fn a_step_edited_after_the_attach_takes_a_new_attach_before_it_can_be_approved() {
    let mut review = Review::open(WorktreePolicy::IsolatedPerLane);
    review.commit_step();
    let first = review.attach_as_lead("#3b82f6");
    review.app.until_reviewable(1, &first);

    review.app.forget_text();
    review.host.edit_step("src/Nav.tsx");
    review.app.until("the step to have changed", |app| {
        app.saw("Step changed") && app.saw("The step changed after this design was attached")
    });
    assert_eq!(review.app.block(), Some(DesignGateBlock::StepChanged));
    review.app.click("design-approve");
    review.app.settle();
    assert!(!review.app.is_approved(), "the button is off");
    review.run_ready_is_refused();

    let second = review.attach_as_lead("#ef4444");
    assert_ne!(first, second);
    review.app.until("the second version", |app| {
        let shown = app.shown_design();
        app.has("design-review-newer") || shown.is_some_and(|(revision, _)| revision == 2)
    });
    if review.app.has("design-review-newer") {
        review.app.click("design-review-newer");
    }
    review.app.until_reviewable(2, &second);
    review.app.approve();
    review.run_ready_starts();
}
