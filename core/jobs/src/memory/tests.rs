use super::*;
use crate::config::GIB;
use crate::job::{Job, State};
use crate::testing::{FakeHost, job};

fn promised(fake: &FakeHost, jobs: &[Job]) -> u64 {
    let memory = read(&fake.host, jobs, 15 * GIB).expect("read the fake memory");
    assert_eq!(memory.total, 64 * GIB);
    assert_eq!(memory.available, 40 * GIB);
    memory.promised
}

#[test]
fn a_running_job_promises_what_it_does_not_use_yet() {
    let fake = FakeHost::new(64 * GIB, 40 * GIB);
    let running = job("a", 9 * GIB, State::Started);
    fake.group(&fake.scope(&running.id), None, 5 * GIB, 2 * GIB, true);
    let starting = job("b", 4 * GIB, State::Started);
    let waiting = job("c", 7 * GIB, State::Waiting);
    let kept = job("d", 7 * GIB, State::Kept { until: 1 });
    // a uses 3 GB without file cache, and b has no scope yet.
    assert_eq!(
        promised(&fake, &[running, starting, waiting, kept]),
        10 * GIB
    );
}

#[test]
fn a_limited_project_promises_like_a_job() {
    let fake = FakeHost::new(64 * GIB, 40 * GIB);
    fake.group("akort1.slice", None, 30 * GIB, 0, true);
    fake.group(
        "akort1.slice/akort1-p1.slice",
        Some(20 * GIB),
        8 * GIB,
        3 * GIB,
        true,
    );
    fake.group("akort1.slice/akort1-shared.slice", None, 9 * GIB, 0, true);
    fake.group("other.slice", Some(20 * GIB), 0, 0, true);
    assert_eq!(promised(&fake, &[]), 15 * GIB);
}

#[test]
fn an_idle_project_promises_nothing() {
    let fake = FakeHost::new(64 * GIB, 40 * GIB);
    fake.group("akort1.slice", None, 0, 0, false);
    fake.group(
        "akort1.slice/akort1-p1.slice",
        Some(20 * GIB),
        GIB,
        0,
        false,
    );
    assert_eq!(promised(&fake, &[]), 0);
}

#[test]
fn only_whole_projects_and_our_own_scopes_count() {
    let fake = FakeHost::new(64 * GIB, 40 * GIB);
    let running = job("a", 9 * GIB, State::Started);
    let project = "akort1.slice/akort1-p1.slice";
    fake.group(&fake.scope(&running.id), None, 0, 0, true);
    fake.group(project, Some(20 * GIB), 4 * GIB, 0, true);
    // Inside the project's own limit, and the lid over all projects without a limit.
    fake.group(
        &format!("{project}/akort1-p1-x.slice"),
        Some(10 * GIB),
        0,
        0,
        true,
    );
    let shared = "akort1.slice/akort1-shared.slice";
    fake.group(shared, Some(30 * GIB), 0, 0, true);
    fake.group(
        &format!("{shared}/akort1-shared-p2.slice"),
        None,
        0,
        0,
        true,
    );
    assert_eq!(promised(&fake, &[running]), 25 * GIB);
}

#[test]
fn memory_that_moves_during_the_reading_is_not_counted_twice() {
    for (before, after) in [(2, 6), (6, 2)] {
        let fake = FakeHost::new(64 * GIB, 0);
        let running = job("a", 9 * GIB, State::Started);
        let scope = fake.scope(&running.id);
        fake.group(&scope, None, before * GIB, 0, true);
        let memory = read_with(&fake.host, &[running], 15 * GIB, || {
            fake.group(&scope, None, after * GIB, 0, true);
            std::fs::read_to_string(&fake.host.meminfo)
        });
        assert_eq!(memory.unwrap().promised, 7 * GIB, "{before} to {after}");
    }
}

#[test]
fn what_cannot_be_read_counts_in_full() {
    let fake = FakeHost::new(64 * GIB, 40 * GIB);
    let slice = "akort1.slice/akort1-p1.slice";
    fake.group(slice, Some(20 * GIB), 8 * GIB, 0, true);
    fake.write(slice, "memory.current", "much");
    assert_eq!(promised(&fake, &[]), 20 * GIB);
    std::fs::remove_file(fake.host.manager.join(slice).join("memory.current")).unwrap();
    assert_eq!(
        promised(&fake, &[]),
        20 * GIB,
        "a missing value is not zero"
    );
    fake.write(slice, "cgroup.events", "?");
    assert_eq!(promised(&fake, &[]), 20 * GIB);
    fake.write(slice, "memory.max", "?");
    assert_eq!(
        promised(&fake, &[]),
        64 * GIB,
        "an unknown limit is the whole computer"
    );
    std::fs::remove_dir_all(fake.host.manager.join(slice)).unwrap();
    let running = job("a", 9 * GIB, State::Started);
    fake.group(&fake.scope(&running.id), None, 5 * GIB, 0, true);
    fake.write(&fake.scope(&running.id), "memory.stat", "");
    assert_eq!(promised(&fake, &[running]), 9 * GIB);
}

#[test]
fn a_torn_job_promises_the_most_a_job_may_have() {
    let fake = FakeHost::new(64 * GIB, 40 * GIB);
    let mut torn = job("a", GIB, State::Started);
    torn.record = None;
    fake.group(&fake.scope(&torn.id), None, GIB, 0, true);
    for (max_mem, promised) in [(15, 14), (1, 14), (20, 19)] {
        let memory = read(&fake.host, &[torn.clone()], max_mem * GIB).unwrap();
        assert_eq!(memory.promised, promised * GIB, "max_mem {max_mem} GB");
    }
}

#[test]
fn a_meminfo_without_the_sizes_is_an_error() {
    assert!(parse_meminfo("MemTotal: 1 kB\n").is_err());
    let text = "MemTotal: 4 kB\nMemFree: 1 kB\nMemAvailable: 2 kB\n";
    assert_eq!(parse_meminfo(text).unwrap(), (4096, 2048));
}
