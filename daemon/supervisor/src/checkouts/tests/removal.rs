//! Sweeps, crashes inside `Removing`, and messages that race with a removal.

use super::*;

/// A worktree with a commit of its own that is merged into `main`; its agent has ended.
pub(super) async fn merged(rig: &Rig, id: &'static str) -> (PathBuf, String) {
    let path = rig.ready(id).await;
    let file = format!("{id}.txt");
    let tip = rig.repo.commit(&path, &[(&file, "own\n")]);
    rig.merge_into(rig.repo.main(), &branch_of(id));
    rig.set_state(id, AgentState::Done).await;
    (path, tip)
}

pub(super) async fn reserve(rig: &Rig, id: &str) -> Option<Job> {
    let reserved = sweep::reserve(&rig.daemon, &rig.job(id)).await;
    reserved.expect("reserve")
}

#[tokio::test]
async fn t16_only_a_clean_merged_worktree_goes_even_after_ten_ticks() {
    let rig = Rig::new().await;
    let (gone, _) = merged(&rig, "merged").await;
    let dirty = rig.ready("dirty").await;
    std::fs::write(dirty.join("loose.txt"), "loose\n").expect("write");
    let unmerged = rig.ready("unmerged").await;
    let own = rig.repo.commit(&unmerged, &[("own.txt", "own\n")]);
    let detached = rig.ready("detached").await;
    rig.repo.git(&detached, &["checkout", "-q", "--detach"]);
    let loose = rig.repo.commit(&detached, &[("loose.txt", "loose\n")]);
    let shared = rig.ready("shared").await;
    rig.tx(|tx| {
        put_agent(tx, "sharer", AgentState::Running);
        let meta = AgentMeta {
            mission_id: MISSION.to_owned(),
            checkout_from: Some("shared".to_owned()),
            ..Default::default()
        };
        tx.internal().agents.insert("sharer".to_owned(), meta);
        Ok(())
    })
    .await;
    let kept = ["dirty", "unmerged", "detached"];
    for id in kept.into_iter().chain(["shared"]) {
        rig.set_state(id, AgentState::Done).await;
    }

    let before = kept.map(|id| (rig.checkout(id).generation, rig.rows(id)));
    let mut sweeper = Sweeper::default();
    for _ in 0..10 {
        rig.sweep(&mut sweeper).await;
        rig.pass().await;
    }
    // A daemon that forgot what it looked at must not say it again either.
    rig.sweep(&mut Sweeper::default()).await;

    rig.assert_state("merged", CheckoutState::Removed);
    assert!(!gone.exists());
    assert_eq!(rig.branch(&branch_of("merged")), None);
    for (id, (generation, rows)) in kept.into_iter().zip(before) {
        let checkout = rig.checkout(id);
        assert_eq!(checkout.state, CheckoutState::Ready);
        assert_eq!(checkout.generation, generation, "{id} was reserved");
        assert!(checkout.kept.is_some());
        assert_eq!(rig.rows(id), rows + 1, "one marker for {id}");
        assert!(rig.branch(&branch_of(id)).is_some());
    }
    assert!(dirty.join("loose.txt").exists());
    assert_eq!(rig.head(&unmerged), own);
    assert_eq!(rig.head(&detached), loose);
    assert_eq!(rig.assert_ready("shared"), shared);
    assert_eq!(rig.checkout("shared").kept, None);
}

#[tokio::test]
async fn a_kept_worktree_goes_once_its_branch_is_merged() {
    let rig = Rig::new().await;
    let path = rig.ready(A).await;
    rig.repo.commit(&path, &[("own.txt", "own\n")]);
    rig.set_state(A, AgentState::Done).await;
    let mut sweeper = Sweeper::default();
    rig.sweep(&mut sweeper).await;
    rig.assert_state(A, CheckoutState::Ready);

    rig.merge_into(rig.repo.main(), &branch_of(A));
    rig.sweep(&mut sweeper).await;
    rig.assert_state(A, CheckoutState::Removed);
    assert!(!path.exists());
}

#[tokio::test]
async fn f12_a_merge_into_the_parents_branch_alone_is_enough() {
    let rig = Rig::new().await;
    let parent = rig.ready(PARENT).await;
    rig.agent(A, CheckoutOrigin::Agent(PARENT.to_owned())).await;
    rig.pass().await;
    let child = rig.assert_ready(A);
    let tip = rig.repo.commit(&child, &[("own.txt", "own\n")]);
    rig.merge_into(&parent, &branch_of(A));
    rig.set_state(A, AgentState::Done).await;
    rig.sweep(&mut Sweeper::default()).await;
    rig.assert_state(A, CheckoutState::Removed);
    assert_eq!(rig.checkout(A).tip_sha, Some(tip));
    let main = rig.repo.tip("main");
    assert_ne!(rig.head(&parent), main, "the project never saw it");
}

/// Runs the steps of a removal and sends the message before step `at`; with `crash`, the daemon dies right after it.
async fn remove_with_message(rig: &mut Rig, at: usize, crash: bool) {
    let job = reserve(rig, A).await.expect("reserved");
    let git = rig.open_git().await;
    let mut tip = None;
    let mut keeps_branch = true;
    for step in 1..=5 {
        if step == at {
            rig.set_state(A, AgentState::Waiting).await;
            if crash {
                rig.restart();
                return;
            }
        }
        match step {
            1 => {
                let stored = remove::store_tip(&rig.daemon, &git, &job).await;
                tip = stored.expect("store tip");
                assert!(tip.is_some());
                let taken = remove::take_folder(&rig.daemon, &git, &job).await;
                assert!(taken.expect("take folder"));
            }
            2 => {
                let wanted = remove::wanted(&rig.daemon, &job).await;
                keeps_branch = wanted.expect("wanted");
            }
            3 if keeps_branch => {}
            3 => {
                let tip = tip.as_deref().expect("a tip");
                let dropped = remove::drop_branch(&git, &job, tip).await;
                dropped.expect("drop branch");
            }
            4 => remove::settle(&rig.daemon, &job).await.expect("settle"),
            _ => {}
        }
    }
}

/// The message comes (1) before git, (2) before the read of `wanted`, (3) after it, (4) before `Removed`, (5) later.
#[tokio::test]
async fn t37_a_message_during_a_removal_brings_back_the_commit() {
    for crash in [false, true] {
        for at in 1..=5 {
            let mut rig = Rig::new().await;
            let (path, tip) = merged(&rig, A).await;
            remove_with_message(&mut rig, at, crash).await;
            let branch = rig.branch(&branch_of(A));
            // After a crash in (3) nothing has touched the branch yet.
            let survives = at <= 2 || (crash && at == 3);
            assert_eq!(branch.is_some(), survives, "case {at}, crash {crash}");

            // One pass ends the removal, the next one creates.
            rig.pass().await;
            rig.pass().await;
            assert_eq!(rig.assert_ready(A), path, "case {at}, crash {crash}");
            assert_eq!(rig.head(&path), tip, "case {at}, crash {crash}");
            assert!(path.join(format!("{A}.txt")).exists());
            assert_eq!(rig.checkout(A).tip_sha, None);
        }
    }
}

#[tokio::test]
async fn t37_a_message_that_comes_first_prevents_the_removal() {
    let rig = Rig::new().await;
    let (path, tip) = merged(&rig, A).await;
    rig.set_state(A, AgentState::Waiting).await;
    assert!(reserve(&rig, A).await.is_none());
    rig.sweep(&mut Sweeper::default()).await;
    assert_eq!(rig.assert_ready(A), path);
    assert_eq!(rig.head(&path), tip);
}

#[tokio::test]
async fn t38_a_crash_inside_removing_is_finished_by_the_next_pass() {
    for git_ran in [false, true] {
        let mut rig = Rig::new().await;
        let (path, _) = merged(&rig, A).await;
        let job = reserve(&rig, A).await.expect("reserved");
        if git_ran {
            let git = rig.open_git().await;
            let tip = remove::store_tip(&rig.daemon, &git, &job).await;
            assert!(tip.expect("store tip").is_some());
            let taken = remove::take_folder(&rig.daemon, &git, &job).await;
            assert!(taken.expect("take folder"));
        }
        rig.restart();
        rig.pass().await;
        rig.assert_state(A, CheckoutState::Removed);
        assert!(!path.exists());
        assert_eq!(rig.branch(&branch_of(A)), None, "git ran: {git_ran}");
    }
}

#[tokio::test]
async fn t38_a_branch_that_someone_moved_stays_where_it_is() {
    let rig = Rig::new().await;
    merged(&rig, A).await;
    let job = reserve(&rig, A).await.expect("reserved");
    let git = rig.open_git().await;
    let tip = remove::store_tip(&rig.daemon, &git, &job).await;
    assert!(tip.expect("store tip").is_some());
    let taken = remove::take_folder(&rig.daemon, &git, &job).await;
    assert!(taken.expect("take folder"));
    let foreign = rig
        .repo
        .commit(rig.repo.main(), &[("foreign.txt", "foreign\n")]);
    let name = format!("refs/heads/{}", branch_of(A));
    rig.repo
        .git(rig.repo.main(), &["update-ref", &name, &foreign]);
    rig.pass().await;
    rig.assert_state(A, CheckoutState::Removed);
    assert_eq!(rig.branch(&branch_of(A)), Some(foreign));
}

#[tokio::test]
async fn an_error_during_a_removal_stays_removing_until_its_cause_is_gone() {
    let rig = Rig::new().await;
    let (path, _) = merged(&rig, A).await;
    let job = reserve(&rig, A).await.expect("reserved");
    let git = rig.open_git().await;
    let tip = remove::store_tip(&rig.daemon, &git, &job).await;
    assert!(tip.expect("store tip").is_some());
    let (dot_git, aside) = (
        rig.repo.main().join(".git"),
        rig.repo.dir().join("git-aside"),
    );
    std::fs::rename(&dot_git, &aside).expect("break the repository");
    let taken = remove::take_folder(&rig.daemon, &git, &job).await;
    assert!(matches!(taken, Err(Trouble::Git(_))), "{taken:?}");
    rig.assert_state(A, CheckoutState::Removing);

    std::fs::rename(&aside, &dot_git).expect("repair the repository");
    rig.pass().await;
    rig.assert_state(A, CheckoutState::Removed);
    assert!(!path.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn a_folder_that_cannot_be_deleted_is_never_ready_in_part() {
    use std::os::unix::fs::PermissionsExt as _;
    let rig = Rig::new().await;
    let path = rig.ready(A).await;
    let files = [("locked/one.txt", "1\n"), ("other/two.txt", "2\n")];
    rig.repo.commit(&path, &files);
    rig.merge_into(rig.repo.main(), &branch_of(A));
    rig.set_state(A, AgentState::Done).await;
    let mode = |folder: &Path, mode| {
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(mode))
    };
    mode(&path.join("locked"), 0o500).expect("lock");
    let mut sweeper = Sweeper::default();
    for _ in 0..3 {
        rig.sweep(&mut sweeper).await;
        rig.pass().await;
        if rig.checkout(A).state == CheckoutState::Ready {
            rig.assert_ready(A);
            assert!(path.join("other/two.txt").exists());
        } else {
            assert!(!path.exists(), "a part of the folder is left at its path");
        }
    }
    // Lets the test delete its folder wherever the rest of it is now.
    for folder in [path.clone(), path.with_extension("removing")] {
        if folder.join("locked").exists() {
            mode(&folder.join("locked"), 0o700).expect("unlock");
        }
    }
}

/// A design whose stored source is missing, so nobody can say which folder it needs.
async fn bind_unreadable_design(rig: &Rig) {
    rig.tx(|tx| {
        let node = v1::PlanNode {
            id: "lane".to_owned(),
            kind: Some(v1::PlanNodeKind::Lane as i32),
            ..Default::default()
        };
        crate::plan_engine::add_node(tx, MISSION, "repo", node)?;
        let record = crate::state::NodeDesignAdoption {
            design_bound: Some(crate::state::DesignBinding {
                revision: 1,
                content_digest: Some("digest".to_owned()),
                decision: crate::state::DesignDecision::Approved,
                node_revision: 1,
            }),
            ..Default::default()
        };
        let adoptions = &mut tx.internal().node_design_adoption;
        adoptions.insert("lane".to_owned(), record);
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn an_unknown_design_folder_removes_nothing_until_it_is_known() {
    let rig = Rig::new().await;
    let (a, _) = merged(&rig, A).await;
    let (b, _) = merged(&rig, B).await;
    bind_unreadable_design(&rig).await;
    let mut sweeper = Sweeper::default();
    rig.sweep(&mut sweeper).await;
    assert_eq!(rig.assert_ready(A), a);
    assert_eq!(rig.assert_ready(B), b);

    rig.tx(|tx| {
        tx.internal().node_design_adoption.remove("lane");
        Ok(())
    })
    .await;
    rig.sweep(&mut sweeper).await;
    for id in [A, B] {
        rig.assert_state(id, CheckoutState::Removed);
    }
}
