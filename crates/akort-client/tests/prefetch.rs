//! Which threads the store loads ahead of time, in which order, and when it stops.

mod common;
#[path = "history/host.rs"]
mod host;

use akort_client::v1::event::Change;
use akort_client::{ClientError, Collection, InterestSpec, v1};

use crate::common::target;
use crate::host::{Ask, CHAT, ENVIRONMENT, Host, THREAD, loaded_in, row, run};

const TREE: &str = "tree";

fn thread(n: u64) -> String {
    format!("t-{n:02}")
}

fn threads(numbers: impl IntoIterator<Item = u64>) -> Vec<String> {
    numbers.into_iter().map(thread).collect()
}

/// Agent `n` works in thread `n` and has changed `n` times.
fn agent(n: u64) -> v1::Agent {
    v1::Agent {
        r#ref: Some(v1::Ref {
            kind: "agents".into(),
            // The ids run against the revisions, so that only the latter explain the order.
            id: format!("agent-{:02}", 99 - n),
            revision: n,
            ..Default::default()
        }),
        thread_id: thread(n),
        ..Default::default()
    }
}

/// A host with a thread of 60 messages for each of the agents, which only the `tree` interest lists.
fn offline(agents: std::ops::RangeInclusive<u64>) -> Host {
    let host = Host::offline(0, ENVIRONMENT);
    for n in agents.clone() {
        host.fill(&thread(n), 1..=60);
    }
    host.client.hooks.list_subtree.set(move |_| {
        let rows = agents.clone().map(agent).collect();
        Box::pin(async move {
            Ok(v1::ListSubtreeResponse {
                rows,
                ..Default::default()
            })
        })
    });
    host
}

async fn open_tree(host: &Host) {
    host.store.open_interest(InterestSpec {
        interest_id: TREE.into(),
        collection: Collection::Agents,
        target: target(),
        filter: String::new(),
        page_size: 0,
    });
    host.live(TREE).await;
}

/// The agents are known and nothing has been asked for yet.
async fn with_agents(agents: std::ops::RangeInclusive<u64>) -> Host {
    let mut host = offline(agents);
    host.store.start();
    open_tree(&host).await;
    assert!(host.is_quiet().await);
    host
}

/// Answers every request in turn until the store asks for nothing more; never lets three wait together.
async fn drain(host: &mut Host) -> Vec<String> {
    let mut asked = Vec::new();
    let mut waiting: Vec<Ask> = Vec::new();
    loop {
        host.settle().await;
        while let Some(ask) = host.try_ask() {
            assert_eq!((ask.token.as_str(), ask.size), ("", 50));
            asked.push(ask.thread_id.clone());
            waiting.push(ask);
        }
        assert!(waiting.len() <= 2, "{} in flight", waiting.len());
        if waiting.is_empty() {
            return asked;
        }
        waiting.remove(0).answer_now();
    }
}

#[tokio::test]
async fn the_16_most_recent_threads_are_loaded_two_at_a_time() {
    let mut host = with_agents(1..=40).await;
    host.open_environment().await;
    let asked = drain(&mut host).await;
    assert_eq!(asked, threads((25..=40).rev()));
    let snapshot = host.store.snapshot();
    assert_eq!(snapshot.transcript.threads().len(), 16);
    assert_eq!(loaded_in(&snapshot, &thread(40)), run(11..=60));
    assert!(!host.is_stale(&thread(40)));
    host.store.close();
}

#[tokio::test]
async fn threads_with_messages_come_first_by_the_time_of_the_latest() {
    let mut host = with_agents(1..=20).await;
    for (n, seconds) in [(1, 300), (2, 500), (3, 400)] {
        let id = thread(n);
        host.show(CHAT, &id, 40);
        let ask = host.next_ask().await;
        let mut answer = ask.read();
        for row in &mut answer.rows {
            row.occurred_at = Some(prost_types::Timestamp { seconds, nanos: 0 });
        }
        ask.answer(Ok(answer));
        host.live(CHAT).await;
    }
    host.store.close_interest(CHAT);
    host.open_environment().await;
    let asked = drain(&mut host).await;
    assert_eq!(asked.len(), 16);
    assert_eq!(asked[..3], threads([2, 3, 1]));
    assert_eq!(asked[3..], threads((8..=20).rev()));
    host.store.close();
}

#[tokio::test]
async fn agents_listed_after_the_environment_fill_the_round() {
    let mut host = offline(1..=20);
    host.store.start();
    host.open_environment().await;
    assert!(host.is_quiet().await, "no thread is known");
    open_tree(&host).await;
    assert_eq!(drain(&mut host).await, threads((5..=20).rev()));
    open_tree(&host).await;
    assert!(host.is_quiet().await, "the round is over");
    host.store.close();
}

#[tokio::test]
async fn pinned_and_followed_threads_are_left_out() {
    let mut host = with_agents(1..=6).await;
    let _pin = host.store.pin_thread(&thread(6));
    host.open_chat(CHAT, &thread(5), 40).await;
    host.open_environment().await;
    assert_eq!(drain(&mut host).await, threads((1..=4).rev()));
    host.store.prefetch_thread(&thread(4));
    host.store.prefetch_thread(&thread(5));
    host.store.prefetch_thread(&thread(6));
    assert!(host.is_quiet().await);
    host.store.close();
}

#[tokio::test]
async fn the_environment_is_live_whatever_becomes_of_the_pages() {
    let mut host = with_agents(1..=3).await;
    host.open_environment().await;
    let first = host.next_ask().await;
    let second = host.next_ask().await;
    host.write(1, 1).await;
    first.answer(Err(ClientError::Transport("lost".into())));
    second.answer(Err(ClientError::Transport("lost".into())));
    assert_eq!(drain(&mut host).await.len(), 2, "thread 1 and the new one");
    host.live(ENVIRONMENT).await;
    host.store.close();
}

#[tokio::test]
async fn a_failed_page_is_asked_for_again_only_after_changes_were_lost() {
    let mut host = with_agents(1..=1).await;
    host.open_environment().await;
    let lost = Err(ClientError::Transport("lost".into()));
    host.next_ask().await.answer(lost);
    open_tree(&host).await;
    assert!(host.is_quiet().await);
    host.client
        .push_gap(ENVIRONMENT, "replay_unavailable")
        .await;
    assert_eq!(drain(&mut host).await, threads([1]));

    host.client
        .push_gap(ENVIRONMENT, "replay_unavailable")
        .await;
    host.until_stale(&thread(1)).await;
    assert_eq!(drain(&mut host).await, threads([1]), "a loaded one too");
    assert!(!host.is_stale(&thread(1)));
    host.store.close();
}

#[tokio::test]
async fn a_lost_connection_stops_the_pages_and_the_next_one_goes_on() {
    let mut host = with_agents(1..=18).await;
    host.open_environment().await;
    host.next_ask().await.answer_now();
    let cut_off = [host.next_ask().await, host.next_ask().await];
    host.client.drop_stream().await;
    let again = [host.next_ask().await, host.next_ask().await];
    assert!(cut_off.iter().all(Ask::is_abandoned));
    let ids = |asks: &[Ask]| {
        let mut ids: Vec<_> = asks.iter().map(|ask| ask.thread_id.clone()).collect();
        ids.sort();
        ids
    };
    assert_eq!(ids(&cut_off), ids(&again));
    again.into_iter().for_each(Ask::answer_now);
    assert_eq!(drain(&mut host).await, threads((3..=15).rev()), "16 in all");
    host.store.close();
}

#[tokio::test]
async fn closing_the_store_stops_the_pages() {
    let mut host = with_agents(1..=5).await;
    host.open_environment().await;
    let asks = [host.next_ask().await, host.next_ask().await];
    host.store.close();
    host.store.prefetch_thread(&thread(1));
    assert!(host.is_quiet().await);
    assert!(asks.iter().all(Ask::is_abandoned));
    assert_eq!(host.store.snapshot().transcript.threads().len(), 0);
}

#[tokio::test]
async fn a_thread_asked_for_by_hand_goes_first_and_once() {
    let mut host = with_agents(1..=9).await;
    host.fill(THREAD, 1..=60);
    host.open_environment().await;
    let round = [host.next_ask().await, host.next_ask().await];
    for _ in 0..3 {
        host.store.prefetch_thread(&thread(9));
        host.store.prefetch_thread(THREAD);
    }
    assert!(host.is_quiet().await, "two are in flight");
    round.into_iter().for_each(Ask::answer_now);
    let asked = drain(&mut host).await;
    assert_eq!(asked[0], THREAD);
    assert_eq!(asked[1..], threads((1..=7).rev()));
    assert_eq!(host.loaded(), run(11..=60));
    host.store.prefetch_thread(THREAD);
    assert!(host.is_quiet().await, "it is loaded");
    host.store.close();
}

/// Nothing here runs on a tokio runtime before `start`.
#[test]
fn a_thread_asked_for_before_the_start_waits_for_the_environment() {
    let mut host = offline(1..=1);
    host.store.prefetch_thread(&thread(1));
    host.store.prefetch_thread("");
    assert!(host.has_no_ask());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        host.store.start();
        assert!(host.is_quiet().await);
        host.open_environment().await;
        assert_eq!(drain(&mut host).await, threads([1]));
        host.store.close();
    });
}

#[tokio::test]
async fn changes_during_a_prefetch_survive_it() {
    let mut host = with_agents(1..=1).await;
    let id = thread(1);
    host.open_environment().await;
    let ask = host.next_ask().await;
    let page = ask.read();
    host.write_in(&id, 61, 1).await;
    host.write_in(&id, 40, 2).await;
    let deleted = row(&id, 30, 0).r#ref.unwrap();
    host.deliver(None, Change::Deleted(deleted)).await;
    ask.answer(Ok(page));
    host.until_fresh(&id).await;
    let mut expected = run(11..=61);
    expected.retain(|n| *n != 30);
    let snapshot = host.store.snapshot();
    assert_eq!(loaded_in(&snapshot, &id), expected);
    let edited = snapshot.transcript.get(&format!("{id}-000040")).unwrap();
    assert_eq!(edited, &row(&id, 40, 2));
    host.store.close();
}

#[tokio::test]
async fn a_page_answered_after_the_chat_loaded_the_thread_changes_nothing() {
    let mut host = with_agents(1..=1).await;
    let id = thread(1);
    host.open_environment().await;
    let late = host.next_ask().await;
    let page = late.read();
    host.fill(&id, 61..=300);
    host.open_chat(CHAT, &id, 100).await;
    late.answer(Ok(page));
    assert!(host.is_quiet().await);
    assert_eq!(loaded_in(&host.store.snapshot(), &id), run(201..=300));
    host.store.close();
}

#[tokio::test]
async fn a_new_stream_epoch_loads_the_threads_again() {
    let mut host = with_agents(1..=2).await;
    host.open_environment().await;
    assert_eq!(drain(&mut host).await, threads([2, 1]));
    host.learn_epoch("two").await;
    assert!(host.is_stale(&thread(1)) && host.is_stale(&thread(2)));
    assert_eq!(drain(&mut host).await, threads([2, 1]));
    assert!(!host.is_stale(&thread(1)));
    host.store.close();
}
