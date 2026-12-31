//! Changes of one project's limit while its processes run, with the real kernel's numbers.

use std::collections::BTreeMap;

use akort_daemon_containment::resources::LimitState::{
    Applied, Capped, None as Unlimited, WaitingForAgents, WaitingForMemory,
};
use akort_daemon_containment::resources::limits::margin;

use super::rig::{POOL_MIB, Rig, has_swap, mib, skip, until};
use super::slices::Call;

const P: &str = "p";
const Q: &str = "q";

/// T5: one home at any time, every state of the change table, and no kill below the margin.
#[tokio::test(flavor = "multi_thread")]
async fn t5_enable_lower_raise_and_clear_with_two_running_agents() {
    let Some(rig) = Rig::start(&[]).await else {
        return;
    };
    let (own, child) = (rig.own(P), rig.child(P));
    let mut agents = vec![rig.session("p-1").await, rig.session("p-2").await];
    for agent in &mut agents {
        agent.grow(40).await.expect("alive");
    }
    for max in [700, 500, 700] {
        rig.wish(&[(P, max, None)]);
        rig.settles((P, &child), Capped, Some(max), None).await;
        rig.assert_home(P, &child);
        assert_eq!(rig.read(&rig.shared()).max, None, "nobody else is limited");
    }
    for agent in &mut agents {
        assert_eq!(agent.grow(1).await, Some(41));
    }
    assert_eq!(rig.read(&child).oom_kill, 0);
    rig.end(agents).await;
    rig.settles((P, &own), Applied, Some(700), None).await;

    let mut agents = vec![rig.session("p-1").await, rig.session("p-2").await];
    for agent in &mut agents {
        agent.grow(40).await.expect("alive");
    }
    for (max, high) in [(500, None), (800, Some(600))] {
        rig.wish(&[(P, max, high)]);
        rig.settles((P, &own), Applied, Some(max), high).await;
        rig.assert_home(P, &own);
        let shared = rig.shared();
        until("the shared limit to follow", || {
            (rig.read(&shared).max == Some(mib(POOL_MIB - max))).then_some(())
        })
        .await;
    }
    rig.wish(&[]);
    rig.settles((P, &own), WaitingForAgents, Some(800), Some(600))
        .await;
    rig.assert_home(P, &own);
    for agent in &mut agents {
        assert_eq!(agent.grow(1).await, Some(41));
    }
    assert_eq!(rig.read(&own).oom_kill, 0);
    rig.end(agents).await;
    rig.settles((P, &child), Unlimited, None, None).await;
    let agent = rig.session("p-1").await;
    rig.assert_home(P, &child);
    rig.end(vec![agent]).await;
}

/// T6: `memory.high` follows the wish and is `max` again afterwards.
#[tokio::test(flavor = "multi_thread")]
async fn t6_slowing_down_is_set_and_cleared() {
    let Some(rig) = Rig::start(&[(P, 600, Some(400))]).await else {
        return;
    };
    let own = rig.own(P);
    rig.settles((P, &own), Applied, Some(600), Some(400)).await;
    rig.wish(&[(P, 600, None)]);
    rig.settles((P, &own), Applied, Some(600), None).await;
    rig.wish(&[]);
    rig.settles((P, &own), Unlimited, None, None).await;
}

/// T7: a limit below the current use changes nothing until the work ended.
#[tokio::test(flavor = "multi_thread")]
async fn t7_a_limit_below_the_use_waits_for_memory() {
    if has_swap() {
        return skip(&"T7 needs a computer without swap");
    }
    let Some(rig) = Rig::start(&[(P, 900, None)]).await else {
        return;
    };
    let own = rig.own(P);
    let mut agent = rig.session("p-1").await;
    assert_eq!(agent.grow(400).await, Some(400));
    rig.wish(&[(P, 500, None)]);
    let state = rig
        .settles((P, &own), WaitingForMemory, Some(900), None)
        .await;
    assert!(state.detail.contains("in use"), "{}", state.detail);
    assert_eq!(agent.grow(1).await, Some(401), "the old limit is intact");
    assert_eq!(rig.read(&own).oom_kill, 0);
    rig.end(vec![agent]).await;
    rig.settles((P, &own), Applied, Some(500), None).await;
}

/// Each limit that went down was written right after a look that found usage at least the margin below it.
fn assert_gentle(calls: &[Call], slice: &str, mut max: u64) {
    let mut seen = None;
    for call in calls {
        match call {
            Call::Read { slice: of, current } if of == slice => seen = Some(*current),
            Call::Set {
                slice: of,
                max: Some(new),
            } if of == slice => {
                if *new < max {
                    let below = new - margin(*new);
                    assert!(seen.is_some_and(|seen| seen <= below), "{seen:?} > {below}");
                }
                max = *new;
            }
            _ => {}
        }
    }
}

/// T5b: a process allocates across the new limit while it is lowered. A kill is allowed, only in that slice.
#[tokio::test(flavor = "multi_thread")]
async fn t5b_lowering_while_a_process_grows_hurts_nobody_else() {
    /// MiB held before the change, and MiB taken during it.
    const ROUNDS: [(u64, u64); 6] = [
        (100, 150),
        (200, 250),
        (300, 100),
        (300, 450),
        (330, 60),
        (50, 700),
    ];
    if has_swap() {
        return skip(&"T5b needs a computer without swap");
    }
    let Some(rig) = Rig::start(&[(P, 900, None)]).await else {
        return;
    };
    let own = rig.own(P);
    let mut outsider = rig.session("q-1").await;
    outsider.grow(20).await.expect("alive");
    let (mut with_kill, mut applied) = (0, 0);
    for (before, more) in ROUNDS {
        rig.wish(&[(P, 900, None)]);
        rig.settles((P, &own), Applied, Some(900), None).await;
        let kills = rig.read(&own).oom_kill;
        let mut agent = rig.session("p-1").await;
        assert_eq!(agent.grow(before).await, Some(before));
        rig.slices.take_calls();
        rig.wish(&[(P, 600, None)]);
        let changed = until("the change to end either way", || {
            let state = rig.state(P)?;
            let waits = state.limit == WaitingForMemory && state.detail.contains("in use");
            let done = state.limit == Applied && state.max_bytes == Some(mib(600));
            (waits || done).then_some(state)
        });
        let (grown, state) = tokio::join!(agent.grow(more), changed);
        let max = if state.limit == Applied { 600 } else { 900 };
        let seen = rig.read(&own);
        assert_eq!((seen.max, seen.high), (Some(mib(max)), None), "{state:?}");
        assert_gentle(&rig.slices.take_calls(), &own, mib(900));
        let killed = seen.oom_kill > kills;
        assert_eq!(grown.is_none(), killed, "{before}+{more}: {state:?}");
        with_kill += u32::from(killed);
        applied += u32::from(max == 600);
        rig.end(vec![agent]).await;
    }
    eprintln!(
        "T5b: {} rounds, {applied} applied, {with_kill} with a kill",
        ROUNDS.len()
    );
    assert_eq!(outsider.grow(1).await, Some(21));
    assert_eq!(rig.read(&rig.shared()).oom_kill, 0);
    rig.end(vec![outsider]).await;
}

/// M2: own limits and the shared one fit the pool after every single change, once the shared one is limited.
fn assert_fits(limits: &mut BTreeMap<String, Option<u64>>, shared: &str, calls: Vec<Call>) {
    for call in calls {
        let Call::Set { slice, max } = call else {
            continue;
        };
        let Some(limit) = limits.get_mut(&slice) else {
            continue;
        };
        *limit = max;
        if limits[shared].is_some() {
            let sum: u64 = limits.values().flatten().sum();
            assert!(sum <= mib(POOL_MIB), "{limits:?}");
        }
    }
}

/// T9: akortd dies after every single change on the way, and before the first. The next one reaches the wish, and what
/// is protected fits the pool after each change.
#[tokio::test(flavor = "multi_thread")]
async fn t9_a_crash_after_any_change_is_continued_by_the_next_start() {
    const FROM: [(&str, u64, Option<u64>); 1] = [(P, 800, None)];
    const TO: [(&str, u64, Option<u64>); 2] = [(P, 500, None), (Q, 600, None)];
    let Some(mut rig) = Rig::start(&FROM).await else {
        return;
    };
    let (own, second, shared) = (rig.own(P), rig.own(Q), rig.shared());
    let mut agent = rig.session("p-1").await;
    agent.grow(40).await.expect("alive");
    for cut in 0.. {
        assert!(cut < 20, "the change never ends");
        rig.settles((P, &own), Applied, Some(800), None).await;
        until("the second project to be without a limit", || {
            rig.read(&second).max.is_none().then_some(())
        })
        .await;
        rig.slices.take_calls();
        let slices = [&own, &second, &shared];
        let mut limits = slices
            .map(|slice| (slice.clone(), rig.read(slice).max))
            .into();
        rig.slices.cut_after(cut);
        rig.wish(&TO);
        let reached = |rig: &Rig, project: &str, max: u64| {
            rig.state(project)
                .is_some_and(|state| state.limit == Applied && state.max_bytes == Some(mib(max)))
        };
        let finished = until("the crash or the end of the change", || {
            let finished = reached(&rig, P, 500) && reached(&rig, Q, 600);
            (finished || rig.slices.is_cut()).then_some(!rig.slices.is_cut())
        })
        .await;
        assert_fits(&mut limits, &shared, rig.slices.take_calls());
        rig.restart().await;
        rig.settles((P, &own), Applied, Some(500), None).await;
        rig.settles((Q, &second), Applied, Some(600), None).await;
        assert_fits(&mut limits, &shared, rig.slices.take_calls());
        let sum: Option<u64> = slices.map(|slice| rig.read(slice).max).into_iter().sum();
        assert_eq!(sum, Some(mib(POOL_MIB)), "cut after {cut}");
        rig.assert_home(P, &own);
        if finished {
            eprintln!("T9: akortd died at each of {cut} points");
            break;
        }
        rig.wish(&FROM);
    }
    assert_eq!(agent.grow(1).await, Some(41));
    assert_eq!(rig.read(&own).oom_kill, 0);
    rig.end(vec![agent]).await;
}
