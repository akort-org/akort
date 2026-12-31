use super::*;

fn search() -> Search {
    Search::new(QuotedPlace {
        item: "m-1".to_owned(),
        offset: 0,
    })
}

fn failed() -> OlderStatus {
    OlderStatus::Failed("link down".into())
}

#[test]
fn it_asks_for_one_page_at_a_time_up_to_the_limit() {
    let mut search = search();
    for page in 1..=PAGE_LIMIT {
        assert!(search.step(&OlderStatus::More, page * 50));
        assert_eq!(search.pages, page);
        for status in [OlderStatus::Loading, OlderStatus::Waiting] {
            assert!(!search.step(&status, page * 50), "{status:?}");
            assert!(search.is_running());
        }
    }
    assert!(!search.step(&OlderStatus::More, 1_050));
    assert_eq!(search.state, State::Missed(Miss::NotInSearched(1_050)));
    assert!(!search.step(&OlderStatus::More, 1_050), "it stays ended");
}

#[test]
fn a_thread_that_is_not_known_yet_is_not_a_miss() {
    let mut search = search();
    assert!(!search.step(&OlderStatus::Unknown, 3));
    assert!(search.is_running());
    assert!(!search.step(&OlderStatus::Start, 3));
    assert_eq!(search.state, State::Missed(Miss::NotInThread));
}

#[test]
fn an_old_failure_does_not_stop_it_and_its_own_does_until_retry() {
    let mut search = search();
    assert!(search.step(&failed(), 10), "the reader asked for it now");
    assert!(!search.step(&OlderStatus::Loading, 10));
    assert!(!search.step(&failed(), 10));
    assert_eq!(search.state, State::Missed(Miss::Failed));
    search.state = State::Due;
    assert!(search.step(&failed(), 10));
    assert_eq!(search.pages, 2);
}
