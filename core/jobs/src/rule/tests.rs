use super::*;

const MINUTE: u64 = 60_000;
const NOW: u64 = 1_000 * MINUTE;

fn job(name: &str, project: &str, gigabytes: u64, state: State, waited: u64) -> Job {
    Job {
        id: JobId::named(name),
        record: Some(Record {
            state,
            project: project.to_owned(),
            label: name.to_owned(),
            mem: gigabytes * GIB,
            gpu: Gpu::None,
            command: String::new(),
            queued_at: NOW - waited * MINUTE,
            short_of_memory: false,
        }),
    }
}

fn waiting(name: &str, project: &str, gigabytes: u64, waited: u64) -> Job {
    job(name, project, gigabytes, State::Waiting, waited)
}

fn with_gpu(mut job: Job, gpu: Gpu) -> Job {
    job.record.as_mut().unwrap().gpu = gpu;
    job
}

fn free(gigabytes: u64) -> Memory {
    Memory {
        total: 64 * GIB,
        available: gigabytes * GIB,
        promised: 0,
    }
}

fn turns(jobs: &[Job], memory: &Memory) -> Vec<(String, Verdict)> {
    decide(jobs, memory, NOW)
        .into_iter()
        .map(|turn| (turn.id.to_string(), turn.verdict))
        .collect()
}

fn started(jobs: &[Job], memory: &Memory) -> Vec<String> {
    turns(jobs, memory)
        .into_iter()
        .filter(|(_, verdict)| *verdict == Verdict::Start)
        .map(|(id, _)| id)
        .collect()
}

#[test]
fn the_project_with_the_fewest_running_jobs_goes_first() {
    let jobs = [
        job("r", "a", 1, State::Started, 50),
        waiting("a1", "a", 1, 9),
        waiting("b1", "b", 1, 2),
        waiting("b2", "b", 1, 1),
    ];
    // After b1 both projects have one, so the older a1 is next.
    assert_eq!(started(&jobs, &free(60)), ["b1", "a1"]);
}

#[test]
fn large_and_small_jobs_have_places_of_their_own() {
    let mut jobs: Vec<Job> = (0..4)
        .map(|n| waiting(&format!("large{n}"), "a", 5, 9 - n))
        .collect();
    jobs.extend((0..4).map(|n| waiting(&format!("small{n}"), "a", 4, 4 - n)));
    let started = started(&jobs, &free(63));
    assert_eq!(
        started,
        ["large0", "large1", "large2", "small0", "small1", "small2"]
    );
}

#[test]
fn a_job_needs_its_memory_and_the_reserve() {
    let jobs = [waiting("a", "a", 9, 0)];
    assert_eq!(started(&jobs, &free(17)), ["a"]);
    let wait = Verdict::Wait(Why::Memory {
        mem: 9 * GIB,
        reserve: 8 * GIB,
        free: 16 * GIB,
    });
    assert_eq!(turns(&jobs, &free(16)), [("a".to_owned(), wait.clone())]);
    let promised = Memory {
        promised: 4 * GIB,
        ..free(20)
    };
    assert_eq!(turns(&jobs, &promised), [("a".to_owned(), wait)]);
    // An eighth of a small computer is less than 4 GB.
    let small = |available| Memory {
        total: 16 * GIB,
        ..free(available)
    };
    assert_eq!(started(&jobs, &small(13)), ["a"]);
    assert_eq!(started(&jobs, &small(12)), [""; 0]);
}

#[test]
fn two_starts_never_share_the_same_memory() {
    let jobs = [waiting("a", "a", 9, 2), waiting("b", "b", 9, 1)];
    assert_eq!(started(&jobs, &free(25)), ["a"]);
    assert_eq!(started(&jobs, &free(26)), ["a", "b"]);
}

#[test]
fn smaller_jobs_pass_one_that_waits_for_memory_until_ten_minutes() {
    let jobs = |waited| [waiting("big", "a", 15, waited), waiting("small", "b", 1, 1)];
    assert_eq!(started(&jobs(9), &free(20)), ["small"]);
    assert_eq!(started(&jobs(10), &free(20)), [""; 0]);
    let behind = Verdict::Wait(Why::Behind);
    assert_eq!(turns(&jobs(10), &free(20))[1].1, behind);
}

#[test]
fn a_job_that_was_short_of_memory_for_long_goes_before_projects_with_fewer_jobs() {
    let mut big = waiting("big", "a", 15, 11);
    let jobs = |big: &Job| {
        [
            job("r", "a", 1, State::Started, 50),
            big.clone(),
            waiting("new", "b", 9, 0),
        ]
    };
    assert_eq!(started(&jobs(&big), &free(23)), ["new"]);
    big.record.as_mut().unwrap().short_of_memory = true;
    assert_eq!(started(&jobs(&big), &free(23)), ["big"]);
    assert_eq!(started(&jobs(&big), &free(22)), [""; 0]);
}

#[test]
fn a_long_wait_for_a_place_holds_nobody_up() {
    let mut jobs: Vec<Job> = (0..3)
        .map(|n| job(&format!("r{n}"), "a", 5, State::Started, 60))
        .collect();
    jobs.push(waiting("large", "b", 5, 30));
    jobs.push(waiting("small", "c", 1, 0));
    assert_eq!(started(&jobs, &free(40)), ["small"]);
}

#[test]
fn the_card_goes_to_one_alone_or_to_several_that_share() {
    let shared = |name, waited| with_gpu(waiting(name, name, 1, waited), Gpu::Shared);
    let alone = |name, waited| with_gpu(waiting(name, name, 1, waited), Gpu::Alone);
    assert_eq!(
        started(&[shared("a", 2), shared("b", 1)], &free(60)),
        ["a", "b"]
    );
    assert_eq!(started(&[alone("a", 2), shared("b", 1)], &free(60)), ["a"]);
    // The later one may not pass, or the first would never get the card for itself.
    let jobs = [
        with_gpu(job("r", "r", 1, State::Started, 5), Gpu::Shared),
        alone("a", 2),
        shared("b", 1),
        waiting("plain", "p", 1, 0),
    ];
    assert_eq!(started(&jobs, &free(60)), ["plain"]);
}

#[test]
fn nobody_passes_an_older_job_that_wants_the_card_alone() {
    let running = |gpu| with_gpu(job("r", "a", 1, State::Started, 50), gpu);
    let alone = with_gpu(waiting("alone", "a", 1, 5), Gpu::Alone);
    let shared = |waited| with_gpu(waiting("shared", "b", 1, waited), Gpu::Shared);
    // b has fewer running jobs, so its job comes first in the order.
    for gpu in [Gpu::None, Gpu::Shared] {
        let turns = turns(&[running(gpu), alone.clone(), shared(4)], &free(60));
        assert_eq!(turns[0], ("shared".to_owned(), Verdict::Wait(Why::Gpu)));
        assert_eq!(turns[1].1 == Verdict::Start, gpu == Gpu::None);
    }
    let older = [running(Gpu::Shared), alone.clone(), shared(6)];
    assert_eq!(started(&older, &free(60)), ["shared"]);
    // One that can never run must not keep the card from the others.
    let mut never = alone;
    never.record.as_mut().unwrap().mem = 64 * GIB;
    assert_eq!(started(&[never, shared(4)], &free(60)), ["shared"]);
}

#[test]
fn a_torn_job_takes_a_large_and_a_small_place() {
    let mut torn = job("torn", "", 15, State::Ending, 0);
    torn.record = None;
    let mut jobs = vec![torn];
    jobs.extend((0..3).map(|n| waiting(&format!("large{n}"), "a", 5, 9)));
    jobs.extend((0..3).map(|n| waiting(&format!("small{n}"), "a", 1, 4)));
    let started = started(&jobs, &free(60));
    assert_eq!(started, ["large0", "large1", "small0", "small1"]);
}

#[test]
fn a_job_that_never_fits_says_so_and_holds_nobody_up() {
    let memory = Memory {
        total: 12 * GIB,
        available: 11 * GIB,
        promised: 0,
    };
    let jobs = [waiting("big", "a", 9, 60), waiting("small", "b", 1, 0)];
    let never = Verdict::Never {
        needs: 13 * GIB,
        total: 12 * GIB,
    };
    assert_eq!(
        turns(&jobs, &memory),
        [
            ("big".to_owned(), never),
            ("small".to_owned(), Verdict::Start)
        ]
    );
}

#[test]
fn a_kept_job_takes_nothing() {
    let kept = job("kept", "a", 15, State::Kept { until: NOW + 1 }, 60);
    let jobs = [
        with_gpu(kept, Gpu::Alone),
        with_gpu(waiting("a", "a", 9, 0), Gpu::Alone),
    ];
    assert_eq!(started(&jobs, &free(17)), ["a"]);
    assert_eq!(turns(&jobs, &free(17)).len(), 1);
}

#[test]
fn the_reason_reads_as_planned() {
    let why = Why::Memory {
        mem: 9 * GIB,
        reserve: 77 * GIB / 10,
        free: 121 * GIB / 10,
    };
    assert_eq!(
        why.to_string(),
        "waiting for memory: needs 9 + 7.7 GB, 12.1 free"
    );
}
