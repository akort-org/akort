//! What one pass costs, since 20 waiting jobs each make one every 2 s.

use rustix::time::{ClockId, clock_gettime};

use crate::config::{Config, GIB};
use crate::folder::JobFolder;
use crate::testing::{FakeHost, MIB, request, take_place};

fn cpu_micros() -> i64 {
    let time = clock_gettime(ClockId::ThreadCPUTime);
    time.tv_sec * 1_000_000 + time.tv_nsec / 1_000
}

#[test]
fn one_pass_over_26_files_takes_at_most_2_ms_of_cpu() {
    let fake = FakeHost::new(64 * GIB, 60 * GIB);
    for project in 0..8 {
        let slice = format!("akort{project}.slice");
        fake.group(&slice, None, 0, 0, true);
        fake.group(
            &format!("{slice}/akort{project}-p1.slice"),
            Some(GIB),
            GIB,
            0,
            true,
        );
    }
    let folder = JobFolder::open(&fake.dir.0).unwrap();
    let mut jobs = Vec::new();
    for index in 0..26 {
        // 6 get a place, 3 large and 3 small ones; 20 wait.
        let mem = if index % 2 == 0 { 5 * GIB } else { MIB };
        let mut job = folder.queue(request("p", mem, "")).unwrap();
        if index < 6 {
            take_place(&mut job, &fake.host);
            fake.group(&fake.scope(job.id()), None, 0, 0, true);
        }
        jobs.push(job);
    }
    let own = jobs.last_mut().unwrap();
    let mut costs: Vec<i64> = (0..200)
        .map(|_| {
            let before = cpu_micros();
            let look = own.try_start(&fake.host, &Config::default()).unwrap();
            let cost = cpu_micros() - before;
            assert_eq!((look.jobs.len(), look.turns.len()), (26, 20));
            cost
        })
        .collect();
    costs.sort_unstable();
    let median = costs[costs.len() / 2];
    eprintln!("one pass: {median} us of CPU, at most {} us", costs[199]);
    assert!(median <= 2_000, "one pass takes {median} us of CPU");
}
