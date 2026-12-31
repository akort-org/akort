//! What projects can do to each other.

use akort_daemon_containment::resources::LimitState::Applied;

use super::rig::{POOL_MIB, Rig, mib, until};

/// T10: two projects without a limit fill `shared` while its limit changes; the limited one does not notice. The keeper
/// never gives `shared` less than 4 GiB, so the test itself makes it small enough to fill.
#[tokio::test(flavor = "multi_thread")]
async fn t10_projects_without_a_limit_only_hurt_each_other() {
    let Some(rig) = Rig::start(&[("p", 400, None)]).await else {
        return;
    };
    let (own, shared) = (rig.own("p"), rig.shared());
    rig.settles(("p", &own), Applied, Some(400), None).await;
    let mut limited = rig.session("p-1").await;
    let mut others = [rig.session("q-1").await, rig.session("r-1").await];
    limited.grow(60).await.expect("alive");
    for other in &mut others {
        other.grow(100).await.expect("alive");
    }
    let small = rig.groups.0.slices.set(&shared, Some(mib(500)), None);
    small.expect("a small shared slice");
    let [second, third] = &mut others;
    let grown = tokio::join!(second.grow(300), third.grow(300), limited.grow(100));
    assert!(grown.0.is_none() || grown.1.is_none(), "{grown:?}");
    assert_eq!(grown.2, Some(160));
    assert!(rig.read(&shared).oom_kill > 0);
    assert_eq!(rig.read(&own).oom_kill, 0);

    // The next change puts the shared limit right by itself.
    rig.wish(&[("p", 450, None)]);
    rig.settles(("p", &own), Applied, Some(450), None).await;
    until("the shared limit to be the rest of the pool", || {
        (rig.read(&shared).max == Some(mib(POOL_MIB - 450))).then_some(())
    })
    .await;
    assert_eq!(limited.grow(1).await, Some(161));
    rig.end(others.into_iter().chain([limited]).collect()).await;
}
