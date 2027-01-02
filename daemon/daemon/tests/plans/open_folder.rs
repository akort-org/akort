//! `OpenFolder`: one project for a folder, whatever path names it, decided from what was read before the transaction.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use akort_daemon_kernel::error::Rejection;
use akort_daemon_kernel::fsutil::strip_windows_verbatim;
use akort_daemon_kernel::identity::Actor;
use akort_daemon_kernel::storage::{Decision, Tx};
use akort_daemon_mcp::mcp::{McpTokenAuthority, MintTokenSpec};
use akort_daemon_runtime::bound::projects::{admit_open_folder, admit_set_project_repo};
use akort_daemon_runtime::daemon::test_support::template;
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_daemon_runtime::fixture::ids;
use akort_daemon_workspace::docs::{REPO_BINDING_KIND, RepoRoot, bind_repo, set_project_repo};
use akort_daemon_workspace::harness::workspace::{
    DIR_BINDING_KIND, WorkspaceError, WorkspaceResolver, resolve_mission_or_project_workspace,
};
use akort_daemon_workspace::projects::open_folder::{
    AdmittedFolder, OldPath, OtherPath, open_folder,
};
use akort_host_fs::folder_key::folder_key;
use akort_proto::v1::{self, IssueCode};

use crate::common::*;

#[cfg(any(target_os = "linux", windows))]
#[path = "open_folder/audience.rs"]
mod audience;

/// A daemon whose user's home is `work`, a folder outside its state.
struct Rig {
    daemon: Arc<AkortDaemon>,
    work: PathBuf,
    state: PathBuf,
    _dirs: [TestDir; 2],
}

impl Rig {
    fn new(name: &str) -> Self {
        Self::with(name, |config| config)
    }

    fn with(name: &str, configure: impl FnOnce(DaemonConfig) -> DaemonConfig) -> Self {
        let dirs = [
            TestDir::new(&format!("{name}-state")),
            TestDir::new(&format!("{name}-work")),
        ];
        let [state, work] = [&dirs[0], &dirs[1]].map(|dir| canonical(dir.path()));
        let config =
            plain_config(&dirs[0], ids::ENV_LOCAL, clock()).with_user_home(Some(work.clone()));
        Self {
            daemon: template::open(configure(config)).expect("open daemon"),
            work,
            state,
            _dirs: dirs,
        }
    }

    fn folder(&self, name: &str) -> PathBuf {
        let path = self.work.join(name);
        std::fs::create_dir_all(&path).expect("folder");
        path
    }

    async fn open(&self, path: &Path) -> v1::Receipt {
        let opened = self.daemon.submit(&owner(), request(path)).await;
        opened.expect("receipt")
    }

    /// The id of the project that opening `path` gives.
    async fn opened(&self, path: &Path) -> String {
        let receipt = self.open(path).await;
        assert_accepted(&receipt);
        let project = receipt.result.expect("project");
        assert_eq!(project.kind, "projects");
        project.id
    }

    async fn host<R: Send + 'static>(
        &self,
        write: impl FnOnce(&mut Tx) -> Result<R, Rejection> + Send + 'static,
    ) -> Result<R, Rejection> {
        self.daemon.host(write).await.expect("host")
    }

    async fn decide(&self, folder: AdmittedFolder) -> Decision {
        self.host(move |tx| open_folder(tx, &v1::OpenFolderRequest::default(), Ok(folder)))
            .await
    }

    /// A project that is bound to `root` with exactly this key.
    async fn bound_project(&self, id: &'static str, root: &str, key: Option<String>) {
        let root = root.to_owned();
        self.host(move |tx| {
            tx.put(v1::Project {
                r#ref: Some(tx.make_ref("projects", id, 1)),
                name: "First".into(),
                ..Default::default()
            });
            bind_repo(tx, id, DIR_BINDING_KIND, &root, key.as_deref())
        })
        .await
        .expect("project");
    }

    fn project(&self, id: &str) -> v1::Project {
        let project = self.daemon.read(|s| s.get::<v1::Project>(id).cloned());
        project.expect("project")
    }

    fn projects(&self) -> usize {
        self.daemon.read(|s| s.rows::<v1::Project>().len())
    }

    fn binding(&self, id: &str) -> (String, Option<String>) {
        let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY;
        let path = self.daemon.database_path();
        let ledger = rusqlite::Connection::open_with_flags(path, flags).expect("ledger");
        let sql = "SELECT repo_root, folder_key FROM project_repo_bindings WHERE project_id = ?1";
        let row = ledger.query_row(sql, [id], |row| Ok((row.get(0)?, row.get(1)?)));
        row.expect("binding")
    }
}

fn canonical(path: &Path) -> PathBuf {
    strip_windows_verbatim(&std::fs::canonicalize(path).expect("canonical"))
}

fn text(path: &Path) -> String {
    path.to_str().expect("utf8").to_owned()
}

fn request(path: &Path) -> v1::OpenFolderRequest {
    v1::OpenFolderRequest {
        meta: meta(local(), 0),
        path: text(path),
    }
}

fn key_of(path: &Path) -> Option<String> {
    folder_key(path).expect("read")
}

/// What an admission of `root` hands in, when it saw `others` bound to the same key.
fn admitted(root: &str, key: &str, others: &[(&str, OldPath)]) -> AdmittedFolder {
    let other_paths = others.iter().map(|(path, state)| OtherPath {
        path: (*path).to_owned(),
        state: *state,
    });
    AdmittedFolder {
        root: RepoRoot {
            root: root.to_owned(),
            folder_key: Some(key.to_owned()),
        },
        binding_kind: DIR_BINDING_KIND,
        other_paths: other_paths.collect(),
    }
}

/// The refusal of a project that was bound after the admission looked.
fn assert_changed(refused: &Rejection, project: &v1::Project) {
    assert_eq!(refused.code(), Some(IssueCode::RevisionConflict));
    let revision = project.r#ref.as_ref().map(|r| r.revision);
    assert_eq!(refused.issue().current_revision, revision);
    assert!(reason(refused.issue()).contains("changed while it was being opened, try again"));
}

fn reason(issue: &v1::Issue) -> &str {
    let text = issue.provider.as_ref().map(|p| p.reason_code.as_str());
    text.expect("reason")
}

fn result_id(decision: Decision) -> String {
    decision.expect("accepted").result.expect("project").id
}

#[cfg(unix)]
fn link(target: &Path, link: &Path) {
    std::os::unix::fs::symlink(target, link).expect("link");
}

/// What `git worktree add` writes, so that no git has to run.
fn linked_worktree(main: &Path, tree: &Path) {
    let admin = main.join(".git/worktrees/tree");
    std::fs::create_dir_all(&admin).expect("admin folder");
    std::fs::create_dir_all(tree).expect("worktree");
    std::fs::write(admin.join("commondir"), "../..\n").expect("commondir");
    let back = format!("{}\n", tree.join(".git").display());
    std::fs::write(admin.join("gitdir"), back).expect("gitdir");
    let forward = format!("gitdir: {}\n", admin.display());
    std::fs::write(tree.join(".git"), forward).expect(".git file");
}

#[tokio::test]
async fn a_folder_a_repository_and_a_linked_worktree_open_once() {
    let rig = Rig::new("open-kinds");
    let (plain, main, tree) = (
        rig.folder("plain"),
        rig.folder("main"),
        rig.work.join("tree"),
    );
    linked_worktree(&main, &tree);
    let folder = rig.opened(&plain).await;
    let from_tree = rig.opened(&tree).await;
    assert_eq!(rig.opened(&main).await, from_tree);
    assert_ne!(folder, from_tree);
    assert_eq!(rig.projects(), 2);
    for (id, root, kind) in [
        (&folder, &plain, "dir_binding"),
        (&from_tree, &main, "repo_binding"),
    ] {
        let project = rig.project(id);
        assert_eq!(project.name, root.file_name().unwrap().to_str().unwrap());
        let workspace = project.workspace_ref.expect("workspace");
        assert_eq!((workspace.kind.as_str(), workspace.id), (kind, text(root)));
        assert_eq!(rig.binding(id), (text(root), key_of(root)));
    }
    shutdown(rig.daemon);
}

#[tokio::test]
async fn a_repeat_returns_the_same_project() {
    let rig = Rig::new("open-repeat");
    let folder = rig.folder("plain");
    let first = rig.open(&folder).await;
    assert_accepted(&first);
    let again = rig.open(&folder).await;
    assert_eq!((again.revision, &again.result), (1, &first.result));
    let in_home = rig.open(Path::new("~/plain")).await;
    assert_eq!(in_home.result, first.result);
    assert_eq!(rig.projects(), 1);
    shutdown(rig.daemon);
}

#[cfg(unix)]
#[tokio::test]
async fn a_symlinked_spelling_is_the_same_folder() {
    let rig = Rig::new("open-symlink");
    let folder = rig.folder("plain");
    let alias = rig.work.join("alias");
    link(&folder, &alias);
    let id = rig.opened(&alias).await;
    assert_eq!(rig.binding(&id).0, text(&folder));
    assert_eq!(rig.opened(&folder).await, id);
    for dotted in ["./plain", "plain/../plain", "alias/."] {
        assert_eq!(rig.opened(&rig.work.join(dotted)).await, id, "{dotted}");
    }
    assert_eq!(rig.projects(), 1);
    shutdown(rig.daemon);
}

/// The same folder at two paths, as with a second mount, which a test may not make.
#[tokio::test]
async fn a_second_spelling_with_the_same_key_returns_the_first_project_in_its_receipt() {
    let rig = Rig::new("open-same-key");
    rig.bound_project("first", "/srv/one", Some("k1".into()))
        .await;
    let before = rig.project("first");
    let second = admitted("/mnt/one", "k1", &[("/srv/one", OldPath::HoldsFolder)]);
    let accepted = rig.decide(second).await.expect("accepted");
    assert_eq!(accepted.result, before.r#ref);
    assert_eq!(rig.project("first"), before);
    let kept = ("/srv/one".to_owned(), Some("k1".to_owned()));
    assert_eq!(rig.binding("first"), kept);
    assert_eq!(rig.projects(), 1);
    shutdown(rig.daemon);
}

#[cfg(unix)]
#[tokio::test]
async fn two_first_opens_at_once_by_two_spellings_make_one_project() {
    let rig = Rig::new("open-at-once");
    let folder = rig.folder("plain");
    let alias = rig.work.join("alias");
    link(&folder, &alias);
    let (one, two) = tokio::join!(rig.opened(&folder), rig.opened(&alias));
    assert_eq!(one, two);

    // Two paths that stay different, each admitted before the other was bound.
    let (one, two) = tokio::join!(
        rig.decide(admitted("/srv/one", "k1", &[])),
        rig.decide(admitted("/mnt/one", "k1", &[])),
    );
    let (first, refused) = if one.is_ok() { (one, two) } else { (two, one) };
    let project = rig.project(&result_id(first));
    assert_changed(&refused.expect_err("bound in between"), &project);
    assert_eq!(rig.projects(), 2);
    shutdown(rig.daemon);
}

#[tokio::test]
async fn a_binding_without_a_key_is_found_by_path() {
    let rig = Rig::new("open-no-key");
    let folder = rig.folder("plain");
    rig.bound_project("old", &text(&folder), None).await;
    assert_eq!(rig.opened(&folder).await, "old");
    assert_eq!(rig.binding("old"), (text(&folder), key_of(&folder)));
    assert_eq!(rig.projects(), 1);
    shutdown(rig.daemon);
}

#[cfg(any(target_os = "linux", windows))]
#[tokio::test]
async fn a_folder_restored_in_place_keeps_its_project_and_gets_the_new_key() {
    let rig = Rig::new("open-restored");
    let folder = rig.folder("plain");
    let id = rig.opened(&folder).await;
    let old = key_of(&folder);
    std::fs::remove_dir_all(&folder).expect("delete");
    rig.folder("plain");
    let new = key_of(&folder);
    assert!(new.is_some() && old.is_some(), "{old:?} {new:?}");
    assert_ne!(new, old, "a new folder, even if it got the old file number");
    assert_eq!(rig.opened(&folder).await, id);
    assert_eq!(rig.binding(&id), (text(&folder), new));
    shutdown(rig.daemon);
}

#[cfg(any(target_os = "linux", windows))]
#[tokio::test]
async fn a_moved_folder_is_refused_with_its_project_and_old_path() {
    let rig = Rig::new("open-moved");
    let (old, new) = (rig.folder("old"), rig.work.join("new"));
    let id = rig.opened(&old).await;
    let before = (rig.project(&id), rig.binding(&id));
    std::fs::rename(&old, &new).expect("move");
    // A link left behind does not bring the project back: its path must be the folder itself.
    for with_link in [false, true] {
        if with_link {
            #[cfg(unix)]
            link(&new, &old);
        }
        let refused = rig.open(&new).await;
        assert_rejected(&refused, IssueCode::GateBlocked);
        assert_eq!(refused.result, None);
        let issue = refused.issue.expect("issue");
        assert_eq!(issue.blockers, before.0.r#ref);
        let moved = v1::MovedFolder {
            project: before.0.r#ref.clone(),
            project_name: "old".into(),
            old_path: text(&old),
        };
        assert_eq!(issue.moved_folder, Some(moved));
        assert_eq!((rig.project(&id), rig.binding(&id)), before);
        assert_eq!(rig.projects(), 1);
    }
    shutdown(rig.daemon);
}

#[tokio::test]
async fn a_project_that_follows_its_folder_before_the_decision_is_returned() {
    let rig = Rig::new("open-followed");
    rig.bound_project("first", "/srv/old", Some("k1".into()))
        .await;
    let seen = admitted("/srv/new", "k1", &[("/srv/old", OldPath::LeftByFolder)]);
    let refused = rig.decide(seen.clone()).await.expect_err("moved");
    assert!(refused.issue().moved_folder.is_some());
    let follow = |tx: &mut Tx| bind_repo(tx, "first", DIR_BINDING_KIND, "/srv/new", Some("k1"));
    rig.host(follow).await.expect("rebind");
    assert_eq!(result_id(rig.decide(seen).await), "first");
    assert_eq!(rig.projects(), 1);
    shutdown(rig.daemon);
}

/// Two mounted copies of one disk have the same keys, which a test may not make, so the facts are handed in.
#[tokio::test]
async fn a_second_copy_of_the_disk_is_refused_while_the_first_is_known() {
    let rig = Rig::new("open-copies");
    rig.bound_project("first", "/mnt/a/job", Some("k1".into()))
        .await;
    let before = (rig.project("first"), rig.binding("first"));
    let copy = admitted("/mnt/b/job", "k1", &[("/mnt/a/job", OldPath::LeftByFolder)]);
    let refused = rig.decide(copy).await.expect_err("another folder");
    assert_eq!(refused.code(), Some(IssueCode::GateBlocked));
    let moved = refused.issue().moved_folder.clone().expect("moved folder");
    assert_eq!(moved.old_path, "/mnt/a/job");
    assert_eq!((rig.project("first"), rig.binding("first")), before);
    assert_eq!(rig.projects(), 1);
    shutdown(rig.daemon);
}

#[tokio::test]
async fn a_project_bound_between_the_look_and_the_decision_is_a_conflict() {
    let rig = Rig::new("open-between");
    rig.bound_project("seen", "/srv/seen", Some("k1".into()))
        .await;
    let look = admitted("/srv/new", "k1", &[("/srv/seen", OldPath::HoldsFolder)]);
    rig.bound_project("unseen", "/srv/unseen", Some("k1".into()))
        .await;
    let before = (rig.project("unseen"), rig.binding("unseen"));
    let refused = rig.decide(look).await.expect_err("bound in between");
    assert_changed(&refused, &before.0);
    assert_eq!((rig.project("unseen"), rig.binding("unseen")), before);
    assert_eq!(rig.projects(), 2);
    shutdown(rig.daemon);
}

#[tokio::test]
async fn of_several_old_paths_the_one_that_holds_the_folder_wins_then_the_unreadable_one() {
    use OldPath::{HoldsFolder, LeftByFolder, Unreadable};

    let rig = Rig::new("open-several");
    for (id, root) in [("a", "/srv/a"), ("b", "/srv/b"), ("c", "/srv/c")] {
        rig.bound_project(id, root, Some("k1".into())).await;
    }
    let look = |c| {
        let others = [
            ("/srv/a", LeftByFolder),
            ("/srv/b", Unreadable),
            ("/srv/c", c),
        ];
        admitted("/srv/new", "k1", &others)
    };
    assert_eq!(result_id(rig.decide(look(HoldsFolder)).await), "c");
    let refused = rig.decide(look(LeftByFolder)).await.expect_err("unread");
    assert_eq!(refused.issue().moved_folder, None);
    assert_eq!(refused.issue().blockers, rig.project("b").r#ref);
    assert_eq!(rig.projects(), 3);
    shutdown(rig.daemon);
}

/// The admission looks at the old path itself: `/./` makes another text of a path to the same folder.
#[cfg(any(target_os = "linux", windows))]
#[tokio::test]
async fn an_old_path_that_still_holds_the_folder_gives_its_project() {
    let rig = Rig::new("open-held");
    let folder = rig.folder("plain");
    let other = format!("{}/./plain", rig.work.display());
    rig.bound_project("first", &other, key_of(&folder)).await;
    assert_eq!(rig.opened(&folder).await, "first");
    assert_eq!(rig.binding("first").0, other);
    assert_eq!(rig.projects(), 1);
    shutdown(rig.daemon);
}

#[cfg(any(target_os = "linux", windows))]
#[tokio::test]
async fn another_folder_at_the_old_path_is_a_move() {
    let rig = Rig::new("open-replaced");
    let (old, new) = (rig.folder("old"), rig.work.join("new"));
    let id = rig.opened(&old).await;
    std::fs::rename(&old, &new).expect("move");
    rig.folder("old");
    let refused = rig.open(&new).await;
    assert_rejected(&refused, IssueCode::GateBlocked);
    let moved = refused.issue.and_then(|issue| issue.moved_folder);
    assert_eq!(moved.expect("moved folder").old_path, text(&old));
    assert_eq!(rig.binding(&id).0, text(&old));
    assert_eq!(rig.projects(), 1);
    shutdown(rig.daemon);
}

/// A name that is too long cannot be looked up, not even by root, whom missing rights do not stop.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_unreadable_old_path_is_refused_but_not_as_a_move() {
    let rig = Rig::new("open-unreadable");
    let folder = rig.folder("plain");
    let old = text(&rig.work.join("x".repeat(300)));
    rig.bound_project("first", &old, key_of(&folder)).await;
    let before = (rig.project("first"), rig.binding("first"));
    let refused = rig.open(&folder).await;
    assert_rejected(&refused, IssueCode::GateBlocked);
    let issue = refused.issue.expect("issue");
    assert_eq!(issue.moved_folder, None);
    assert_eq!(issue.blockers, before.0.r#ref);
    assert!(reason(&issue).contains("could not be read"));
    assert!(!format!("{issue:?}").contains(&old), "the path stays here");
    assert_eq!((rig.project("first"), rig.binding("first")), before);
    assert_eq!(rig.projects(), 1);
    shutdown(rig.daemon);
}

#[tokio::test]
async fn binding_a_repository_moves_the_workspace_of_a_folder_project() {
    let rig = Rig::new("open-then-bind");
    let (plain, one, two) = (rig.folder("plain"), rig.folder("one"), rig.folder("two"));
    rig.folder("one/.git");
    rig.folder("two/.git");
    let id = rig.opened(&plain).await;
    let selected = || {
        let resolver = WorkspaceResolver::default().with_state_dir(&rig.state);
        let (resolver, state_dir) = (Some(&resolver), Some(rig.state.as_path()));
        rig.daemon.read(|s| {
            resolve_mission_or_project_workspace(s, None, resolver, state_dir, &id, None)
                .map(|workspace| workspace.cwd)
        })
    };
    let workspace = || {
        let workspace = rig.project(&id).workspace_ref.expect("workspace");
        (workspace.kind, workspace.id)
    };
    assert_eq!(selected(), Ok::<_, WorkspaceError>(plain.clone()));
    // From a folder to a repository, then from one repository to another.
    for repo in [&one, &two] {
        let bind = v1::SetProjectRepoRequest {
            meta: meta(local(), 0),
            project_id: id.clone(),
            repo_root: text(repo),
        };
        let bound = rig.daemon.submit(&owner(), bind).await.expect("receipt");
        assert_accepted(&bound);
        assert_eq!(workspace(), (REPO_BINDING_KIND.to_owned(), text(repo)));
        assert_eq!(rig.binding(&id), (text(repo), key_of(repo)));
        assert_eq!(selected(), Ok(repo.clone()));
    }
    let (project, root) = (id.clone(), text(&plain));
    let back = move |tx: &mut Tx| bind_repo(tx, &project, DIR_BINDING_KIND, &root, None);
    rig.host(back).await.expect("bind the folder");
    assert_eq!(workspace(), (DIR_BINDING_KIND.to_owned(), text(&plain)));
    assert_eq!(selected(), Ok(plain.clone()));
    shutdown(rig.daemon);
}

#[tokio::test]
async fn an_archived_project_comes_back() {
    let rig = Rig::new("open-archived");
    let folder = rig.folder("plain");
    let id = rig.opened(&folder).await;
    let target = v1::Target {
        project_id: Some(id.clone()),
        ..local()
    };
    let archive = v1::UpdateProjectRequest {
        meta: meta(target, 1),
        archived: Some(true),
        ..Default::default()
    };
    let archived = rig.daemon.submit(&owner(), archive).await;
    assert_accepted(&archived.expect("archive"));
    let sql = "SELECT COUNT(*) FROM project_settings WHERE archived = 1";
    assert_eq!(count(&rig.daemon, sql), 1);
    let back = rig.open(&folder).await;
    assert_accepted(&back);
    assert_eq!(back.revision, 3);
    let project = rig.project(&id);
    assert_eq!(back.result, project.r#ref);
    assert!(!project.settings.expect("settings").archived);
    assert_eq!(count(&rig.daemon, sql), 0);
    shutdown(rig.daemon);
}

#[tokio::test]
async fn scratch_and_daemon_folders_are_refused() {
    let rig = Rig::new("open-refused");
    let scratch = rig.folder(".t3/scratch/job");
    let dotted = rig.work.join(".t3/scratch/./job");
    let inside = rig.state.join("inside");
    std::fs::create_dir_all(&inside).expect("inside");
    let file = rig.work.join("file");
    std::fs::write(&file, b"x").expect("file");
    let around = rig.state.parent().expect("parent").to_path_buf();
    for path in [
        scratch,
        dotted,
        rig.state.clone(),
        inside,
        around,
        file,
        PathBuf::from("relative"),
        PathBuf::from("~someone/plain"),
        PathBuf::new(),
    ] {
        let refused = rig.open(&path).await;
        assert_eq!(
            issue(&refused),
            Some(IssueCode::InvalidArgument),
            "{path:?}"
        );
    }
    #[cfg(unix)]
    {
        // The scratch check cannot read a line break, so it must not pass as "not scratch", typed or behind a link.
        let unread = rig.folder(".t3/scratch/a\nb/job");
        rig.folder(".t3/x");
        let (to_unread, to_scratch) = (rig.work.join("to-unread"), rig.work.join("to-scratch"));
        link(&unread, &to_unread);
        link(&rig.work.join(".t3/scratch/job"), &to_scratch);
        for (path, why) in [
            (unread, "control characters"),
            (to_unread, "control characters"),
            (to_scratch, "scratch folder"),
            (rig.work.join(".t3/scratch/./job"), "scratch folder"),
            (rig.work.join(".t3/x/../scratch/job"), "scratch folder"),
        ] {
            let refused = rig.open(&path).await;
            assert_rejected(&refused, IssueCode::InvalidArgument);
            let issue = refused.issue.expect("issue");
            assert!(reason(&issue).contains(why), "{path:?}: {issue:?}");
        }
    }
    let missing = rig.open(&rig.work.join("missing")).await;
    assert_rejected(&missing, IssueCode::NotFound);
    assert_eq!(rig.projects(), 0);
    shutdown(rig.daemon);
}

/// The kernel reports every listing of a watched folder and every read of a file in it, by any process.
/// So the repository lies where the test script does not look.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_repository_of_20000_entries_is_not_walked() {
    use rustix::fs::inotify;

    let rig = Rig::new("open-large");
    let dir = TestDir::unmeasured("open-large-repo");
    let repo = canonical(dir.path());
    let (git, src) = (repo.join(".git"), repo.join("src"));
    for folder in [&git, &src] {
        std::fs::create_dir(folder).expect("folder");
    }
    for n in 0..20_000 {
        std::fs::write(src.join(n.to_string()), "x").expect("entry");
    }
    let watcher = inotify::init(inotify::CreateFlags::NONBLOCK | inotify::CreateFlags::CLOEXEC)
        .expect("inotify");
    for folder in [&repo, &git, &src] {
        inotify::add_watch(&watcher, folder.as_path(), inotify::WatchFlags::ACCESS).expect("watch");
    }
    let reads = || {
        let mut buffer = [std::mem::MaybeUninit::uninit(); 4096];
        let mut events = inotify::Reader::new(&watcher, &mut buffer);
        let mut seen = 0;
        loop {
            match events.next() {
                Ok(_) => seen += 1,
                Err(rustix::io::Errno::AGAIN) => return seen,
                Err(error) => panic!("inotify: {error}"),
            }
        }
    };
    rig.opened(&repo).await;
    shutdown(rig.daemon);
    assert_eq!(
        reads(),
        0,
        "opening a repository listed or read its content"
    );
    assert_eq!(std::fs::read_dir(&src).expect("list").count(), 20_000);
    assert!(reads() > 0, "the watch reports a walk");
}

async fn agent(daemon: &AkortDaemon) -> Actor {
    let pin = daemon.read(|s| s.get::<v1::Pin>(ids::AGENT_COORDINATOR).cloned());
    let pin_generation = pin.expect("seeded pin").generation;
    let spec = MintTokenSpec {
        agent_id: ids::AGENT_COORDINATOR.into(),
        role_key: "coordinator".into(),
        mission_id: ids::MISSION_LIVE.into(),
        owner_epoch: 1,
        pin_generation,
    };
    let authority = McpTokenAuthority::new().expect("authority");
    let minted = authority.mint_agent_token(daemon, spec).await;
    Actor::agent(
        minted.expect("mint").token_id,
        ids::AGENT_COORDINATOR,
        "coordinator",
        ids::MISSION_LIVE,
        1,
        pin_generation,
    )
}

#[tokio::test]
async fn phone_and_agent_are_refused() {
    let (state, work) = (
        TestDir::new("open-seeded"),
        TestDir::new("open-seeded-work"),
    );
    let daemon = open_seeded(&state, clock());
    let projects = || daemon.read(|s| s.rows::<v1::Project>().len());
    let before = projects();
    let phone = Actor::device("principal-owner", ids::DEVICE_PHONE);
    for actor in [phone, agent(&daemon).await] {
        // The same answer for a missing folder: a refused caller learns nothing about the disk.
        for path in [canonical(work.path()), work.path().join("missing")] {
            let mut request = request(&path);
            request.meta.as_mut().expect("meta").device_id = actor.device.clone();
            let refused = daemon.submit(&actor, request).await.expect_err("refused");
            assert_eq!(refused.code(), tonic::Code::PermissionDenied, "{refused}");
        }
    }
    assert_eq!(projects(), before);
    let opened = daemon.submit(&owner(), request(work.path())).await;
    assert_accepted(&opened.expect("the owner may"));
    shutdown(daemon);
}

#[tokio::test]
async fn the_writer_reads_no_file() {
    let rig = Rig::new("open-no-read");
    let folder = rig.folder("plain");
    let open = request(&folder);
    let admitted = admit_open_folder(&rig.daemon, &owner(), &open).await;
    assert!(admitted.is_ok(), "{admitted:?}");
    std::fs::remove_dir_all(&folder).expect("delete");
    let decided = rig.host(move |tx| open_folder(tx, &open, admitted)).await;
    let id = result_id(decided);
    assert_eq!(rig.binding(&id).0, text(&folder));

    let repo = rig.folder("repo");
    rig.folder("repo/.git");
    let bind = v1::SetProjectRepoRequest {
        meta: meta(local(), 0),
        project_id: id.clone(),
        repo_root: text(&repo),
    };
    let admitted = admit_set_project_repo(&rig.daemon, &owner(), &bind).await;
    std::fs::remove_dir_all(&repo).expect("delete");
    let bound = rig
        .host(move |tx| set_project_repo(tx, &bind, admitted))
        .await;
    assert!(bound.is_ok(), "{:?}", bound.err());
    assert_eq!(rig.binding(&id).0, text(&repo));
    shutdown(rig.daemon);
}
