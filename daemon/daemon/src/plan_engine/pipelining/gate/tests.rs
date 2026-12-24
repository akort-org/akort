use std::path::PathBuf;

use super::test_support::{admitted, failed_read, head, other, repo};
use super::*;

#[test]
fn a_failed_read_blocks_only_where_the_lane_still_lives() {
    let (current, locator) = (repo(), Locator::Branch("lane".to_owned()));
    let moved = Locator::Worktree(PathBuf::from("/lane"));
    let rebound = RepoBinding {
        repo_root: PathBuf::from("/clone"),
        ..repo()
    };
    let blocked = Err(Unbound::Blocked(LOCAL_TIP_UNRESOLVED));
    let cases = [
        (Some(&current), Some(&locator), blocked),
        (Some(&rebound), Some(&locator), Err(Unbound::Stale)),
        (None, Some(&locator), Err(Unbound::Stale)),
        (Some(&current), Some(&moved), Err(Unbound::Stale)),
        (Some(&current), None, Err(Unbound::Stale)),
    ];
    let failed = failed_read(Some(repo()), Some(locator.clone()));
    for (repo, locator, expected) in cases {
        assert_eq!(bind_tip(&failed, repo, locator, Some(&head())), expected);
    }
    let unlocated = failed_read(Some(repo()), None);
    let (now, evidence) = (Some(&current), head());
    let still = bind_tip(&unlocated, now, None, Some(&evidence));
    assert_eq!(still, Err(Unbound::Blocked(LOCAL_TIP_UNRESOLVED)));
    let since = bind_tip(&unlocated, now, Some(&locator), Some(&evidence));
    assert_eq!(since, Err(Unbound::Stale), "located since the read");
}

#[test]
fn admitted_tip_binds_only_where_the_lane_lives_and_at_the_evidence() {
    let (current, locator) = (repo(), Locator::Branch("lane".to_owned()));
    let (tip, evidence) = (admitted(&head()), head());
    let bind = |tip, repo, locator, head| bind_tip(tip, repo, locator, head);
    assert_eq!(
        bind(&tip, Some(&current), Some(&locator), Some(&evidence)),
        Ok(evidence.as_str())
    );
    assert_eq!(
        bind(
            &TipAdmission::NotNeeded,
            Some(&current),
            Some(&locator),
            Some(&evidence)
        ),
        Err(Unbound::Stale)
    );
    let rebound = [
        RepoBinding {
            repo_root: PathBuf::from("/clone"),
            ..repo()
        },
        RepoBinding {
            project_id: "elsewhere".to_owned(),
            ..repo()
        },
    ];
    for repo in rebound.iter().map(Some).chain([None]) {
        assert_eq!(
            bind(&tip, repo, Some(&locator), Some(&evidence)),
            Err(Unbound::Stale)
        );
    }
    let moved = Locator::Worktree(PathBuf::from("/lane"));
    for locator in [Some(&moved), None] {
        assert_eq!(
            bind(&tip, Some(&current), locator, Some(&evidence)),
            Err(Unbound::Stale)
        );
    }
    let later = admitted(&other());
    for (tip, head) in [(&later, Some(evidence.as_str())), (&tip, None)] {
        assert_eq!(
            bind(tip, Some(&current), Some(&locator), head),
            Err(Unbound::Blocked(LOCAL_TIP_MOVED))
        );
    }
}
