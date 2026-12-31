//! Whether a new thread can work on separate copies of its project, and what its form chose.

use std::path::{Path, PathBuf};

use akort_host_fs::worktree::{Hosting, worktree_hosting};
use gpui::{App, AppContext as _, Context, EntityId};

use crate::session::DesktopSession;
use crate::v1::{self, WorktreePolicy};

const SEVERAL_FOLDERS: &str = "A separate copy needs exactly one folder";
/// How every refusal of the daemon to isolate a mission ends.
const DAEMON_ADVICE: &str = "use a shared mission instead";

/// Where the agents of a new thread would work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// One folder on this machine.
    Folder(PathBuf),
    SeveralFolders,
    /// Only the host can tell: its folder is on another machine or not known here.
    HostDecides,
}

impl Place {
    /// The folder the host picks: the only chosen one, else the project's own.
    pub fn of(session: &DesktopSession, project_id: Option<&str>, folders: &[String]) -> Self {
        if folders.len() > 1 {
            return Self::SeveralFolders;
        }
        // Only a session on this machine's own akortd has a background mode.
        if session.background.is_none() {
            return Self::HostDecides;
        }
        let project = project_id.and_then(|id| session.snapshot.projects.get(id));
        let folder = folders
            .first()
            .map(String::as_str)
            .or_else(|| project.and_then(project_folder));
        folder
            .map(|raw| PathBuf::from(akort_proto::normalize_folder_path(raw)))
            .filter(|path| path.is_absolute())
            .map_or(Self::HostDecides, Self::Folder)
    }
}

fn project_folder(project: &v1::Project) -> Option<&str> {
    let workspace = project.workspace_ref.as_ref().map_or("", |w| w.id.trim());
    if !workspace.is_empty() {
        return Some(workspace);
    }
    let settings = project.settings.as_ref()?;
    settings.tracked_folders.first().map(|f| f.path.as_str())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Offer {
    Checking,
    Available,
    /// Only the project folder works, for this reason.
    ProjectFolderOnly(&'static str),
}

fn offer_of(hosting: Hosting) -> Offer {
    Offer::ProjectFolderOnly(match hosting {
        Hosting::Works | Hosting::Unknown => return Offer::Available,
        Hosting::NoRepository => "This folder is not a Git repository",
        Hosting::GitFile => "This is already a separate copy. Use the main repository for new ones",
        Hosting::GitLink => "The .git folder here is a link, so separate copies cannot be made",
        Hosting::NoCommit => "Make a first commit to work on separate copies",
    })
}

/// What pressing Start does now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Launch {
    Send(WorktreePolicy),
    /// The check still runs; the launch goes on by itself when it ends.
    Wait,
    Refuse(String),
}

/// The worktree part of a form that starts threads.
#[derive(Debug, Default)]
pub struct WorktreeForm {
    /// What the owner picked; the check never changes it.
    choice: Option<WorktreePolicy>,
    place: Option<Place>,
    /// Of `place`, once it was checked.
    hosting: Option<Hosting>,
    /// The prompt of a launch that waits for the check.
    waiting: Option<String>,
    refused_by_host: bool,
}

impl WorktreeForm {
    pub fn with_choice(choice: Option<WorktreePolicy>) -> Self {
        Self {
            choice,
            ..Self::default()
        }
    }

    pub fn choice(&self) -> Option<WorktreePolicy> {
        self.choice
    }

    pub fn offer(&self) -> Offer {
        match (&self.place, self.hosting) {
            (Some(Place::HostDecides), _) => Offer::Available,
            (Some(Place::SeveralFolders), _) => Offer::ProjectFolderOnly(SEVERAL_FOLDERS),
            (Some(Place::Folder(_)), Some(hosting)) => offer_of(hosting),
            (Some(Place::Folder(_)), None) | (None, _) => Offer::Checking,
        }
    }

    /// What the form shows as chosen.
    pub fn policy(&self) -> WorktreePolicy {
        self.choice.unwrap_or(match self.offer() {
            Offer::ProjectFolderOnly(_) => WorktreePolicy::SharedCheckout,
            Offer::Checking | Offer::Available => WorktreePolicy::IsolatedPerLane,
        })
    }

    /// Why separate copies are not on offer.
    pub fn reason(&self) -> Option<&'static str> {
        match self.offer() {
            Offer::ProjectFolderOnly(reason) => Some(reason),
            Offer::Checking | Offer::Available => None,
        }
    }

    /// Separate copies were chosen or refused where they do not work, so the owner has to decide.
    pub fn needs_project_folder(&self) -> bool {
        self.refused_by_host
            || self.reason().is_some() && self.policy() == WorktreePolicy::IsolatedPerLane
    }

    pub fn is_waiting(&self) -> bool {
        self.waiting.is_some()
    }

    pub fn is_refused_by_host(&self) -> bool {
        self.refused_by_host
    }

    /// The owner's own switch; asking for a separate copy looks at the folder again.
    pub fn toggle(&mut self) {
        let next = match self.policy() {
            WorktreePolicy::SharedCheckout => WorktreePolicy::IsolatedPerLane,
            WorktreePolicy::IsolatedPerLane => WorktreePolicy::SharedCheckout,
        };
        self.choose(next);
        if next == WorktreePolicy::IsolatedPerLane {
            self.check_again();
        }
    }

    pub fn use_project_folder(&mut self) {
        self.choose(WorktreePolicy::SharedCheckout);
    }

    fn choose(&mut self, policy: WorktreePolicy) {
        self.choice = Some(policy);
        self.waiting = None;
        self.refused_by_host = false;
    }

    /// Notes a failed launch and returns whether the host refused separate copies.
    pub fn note_failure(&mut self, sent: WorktreePolicy, reason: &str) -> bool {
        self.refused_by_host =
            sent == WorktreePolicy::IsolatedPerLane && reason.contains(DAEMON_ADVICE);
        self.refused_by_host
    }

    fn check_again(&mut self) {
        // While it is `None` a check is on its way already.
        if self.hosting.is_some() {
            self.place = None;
            self.hosting = None;
        }
    }

    /// Follows the form to another place; returns the folder to check.
    fn move_to(&mut self, place: Place) -> Option<PathBuf> {
        if self.place.as_ref() == Some(&place) {
            return None;
        }
        if self.place.is_some() {
            self.waiting = None;
            self.refused_by_host = false;
        }
        self.hosting = None;
        let folder = match &place {
            Place::Folder(folder) => Some(folder.clone()),
            Place::SeveralFolders | Place::HostDecides => None,
        };
        self.place = Some(place);
        folder
    }

    /// Takes the result unless the form has moved on; returns the prompt that waited for it.
    fn finish(&mut self, folder: &Path, hosting: Hosting) -> Option<String> {
        let is_here = matches!(&self.place, Some(Place::Folder(here)) if here == folder);
        if !is_here || self.hosting.is_some() {
            return None;
        }
        self.hosting = Some(hosting);
        self.waiting.take()
    }

    /// `resumed` launches waited, so they never go to a folder the owner has not seen chosen yet.
    fn launch(&mut self, prompt: &str, resumed: bool) -> Launch {
        self.refused_by_host = false;
        match (self.choice, self.offer()) {
            (Some(WorktreePolicy::SharedCheckout), _) => {
                Launch::Send(WorktreePolicy::SharedCheckout)
            }
            (_, Offer::Checking) => {
                self.waiting = Some(prompt.to_owned());
                Launch::Wait
            }
            (_, Offer::Available) => Launch::Send(WorktreePolicy::IsolatedPerLane),
            (None, Offer::ProjectFolderOnly(reason)) if resumed => Launch::Refuse(format!(
                "{reason}. Start again to work in the project folder."
            )),
            (None, Offer::ProjectFolderOnly(_)) => Launch::Send(WorktreePolicy::SharedCheckout),
            (Some(WorktreePolicy::IsolatedPerLane), Offer::ProjectFolderOnly(reason)) => {
                Launch::Refuse(format!("{reason}."))
            }
        }
    }
}

/// Finds the form of a session.
pub type FormOf = fn(EntityId, &mut App) -> &mut WorktreeForm;
/// Goes on with the launch of a prompt that waited for the check.
pub type Resume = fn(&mut DesktopSession, String, &mut Context<DesktopSession>);

/// Brings the form to `place`, checking a new folder in the background.
pub fn follow(place: Place, form_of: FormOf, resume: Resume, cx: &mut Context<DesktopSession>) {
    let session_id = cx.entity_id();
    let Some(folder) = form_of(session_id, cx).move_to(place) else {
        return;
    };
    let checked = cx.background_spawn(async move {
        let hosting = worktree_hosting(&folder);
        (folder, hosting)
    });
    cx.spawn(async move |this, cx| {
        let (folder, hosting) = checked.await;
        if hosting == Hosting::Unknown {
            tracing::warn!(
                code = "worktree_check_unknown",
                folder = %folder.display(),
                "cannot tell whether this folder can have worktrees; the host decides"
            );
        }
        this.update(cx, |session, cx| {
            let waited = form_of(session_id, cx).finish(&folder, hosting);
            cx.notify();
            if let Some(prompt) = waited {
                resume(session, prompt, cx);
            }
        })
        .ok();
    })
    .detach();
}

/// What a launch of `prompt` does; one that waits is handed to `resume` later.
pub fn launch(
    place: Place,
    prompt: &str,
    resumed: bool,
    form_of: FormOf,
    resume: Resume,
    cx: &mut Context<DesktopSession>,
) -> Launch {
    let session_id = cx.entity_id();
    let form = form_of(session_id, cx);
    // The repository may have changed since the reason was shown.
    if !resumed && form.choice == Some(WorktreePolicy::IsolatedPerLane) && form.reason().is_some() {
        form.check_again();
    }
    follow(place, form_of, resume, cx);
    form_of(session_id, cx).launch(prompt, resumed)
}

#[cfg(test)]
mod tests;
