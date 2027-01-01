use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;

use super::*;
use crate::config::GIB;
use crate::testing::{
    FakeHost, Launcher, MIB, StopAt, request, take_place, verdict, write_meminfo,
};

const MINUTE: u64 = 60_000;

fn setup() -> (FakeHost, JobFolder, Config) {
    let fake = FakeHost::new(64 * GIB, 40 * GIB);
    let folder = JobFolder::open(&fake.dir.0).unwrap();
    (fake, folder, Config::default())
}

fn path(fake: &FakeHost, id: &JobId) -> PathBuf {
    fake.dir.0.join("akort-jobs").join(id.file_name())
}

fn states(look: &Look) -> Vec<State> {
    look.jobs
        .iter()
        .filter_map(|job| Some(job.record.as_ref()?.state))
        .collect()
}

#[test]
fn twelve_jobs_of_two_projects_never_exceed_places_or_memory() {
    let (fake, folder, config) = setup();
    let sizes = [9 * GIB, 2 * GIB, 6 * GIB, 4 * GIB, 15 * GIB, GIB];
    let mut waiting: Vec<QueuedJob> = (0..12)
        .map(|n| {
            let project = if n < 6 { "a" } else { "b" };
            folder.queue(request(project, sizes[n % 6], "")).unwrap()
        })
        .collect();
    let (mut running, mut finished): (Vec<QueuedJob>, usize) = (Vec::new(), 0);
    let (mut most_large, mut most_small) = (0, 0);
    for round in 0..40 {
        for mut job in std::mem::take(&mut waiting) {
            let look = job.try_start_at(&fake.host, &config, now()).unwrap();
            if *verdict(&look, &job.held.id) == Verdict::Start {
                running.push(job);
            } else {
                waiting.push(job);
            }
            let large = running.iter().filter(|job| job.record.mem > 4 * GIB);
            let (large, all) = (large.count(), running.len());
            assert!(large <= 3 && all - large <= 3, "{large} of {all} are large");
            let limits: u64 = running.iter().map(|job| job.record.mem).sum();
            assert!(limits + 8 * GIB <= 40 * GIB, "{} GB promised", limits / GIB);
            (most_large, most_small) = (most_large.max(large), most_small.max(all - large));
        }
        // Each running job uses half of its memory, which is then no longer available.
        let mut used = 0;
        for job in &running {
            let half = job.record.mem / 2;
            fake.group(&fake.scope(&job.held.id), None, half, 0, true);
            used += half;
        }
        if round % 2 == 1 && !running.is_empty() {
            let mut job = running.remove(0);
            used -= job.record.mem / 2;
            fake.group(&fake.scope(&job.held.id), None, 0, 0, false);
            assert!(job.finish(&fake.host).unwrap());
            finished += 1;
        }
        write_meminfo(&fake.host.meminfo, 64 * GIB, 40 * GIB - used);
    }
    assert_eq!(
        finished,
        12,
        "{} wait, {} run",
        waiting.len(),
        running.len()
    );
    assert!(
        most_large >= 2 && most_small == 3,
        "{most_large} {most_small}"
    );
    assert!(folder.ids().unwrap().is_empty());
}

#[test]
fn a_waiting_launcher_killed_frees_its_place_in_one_pass() {
    let (fake, folder, config) = setup();
    let mut launcher = Launcher::start(&fake.host, &fake.dir.0, StopAt::Queued, "");
    let id = launcher.id.clone();
    launcher.expect("queued");
    let alive = folder.look(&fake.host, &config).unwrap();
    assert_eq!(states(&alive), [State::Waiting]);
    launcher.kill();
    let after = folder.look(&fake.host, &config).unwrap();
    assert!(after.jobs.is_empty() && !path(&fake, &id).exists());
}

#[test]
fn a_dead_launchers_place_is_taken_until_its_scope_is_empty() {
    let (fake, folder, config) = setup();
    let mut job = folder.queue(request("p", 9 * GIB, "")).unwrap();
    take_place(&mut job, &fake.host);
    let (id, scope) = (job.held.id.clone(), fake.scope(&job.held.id));
    fake.group(&scope, None, GIB, 0, true);
    drop(job);
    for _ in 0..2 {
        let look = folder.look(&fake.host, &config).unwrap();
        assert_eq!(states(&look), [State::Ending]);
        let killed = std::fs::read(fake.host.scope_dir(&id).join("cgroup.kill")).unwrap();
        assert_eq!(killed, b"1");
    }
    fake.group(&scope, None, 0, 0, false);
    folder.look(&fake.host, &config).unwrap();
    assert!(folder.look(&fake.host, &config).unwrap().jobs.is_empty());
}

#[test]
fn a_group_that_cannot_be_ended_is_an_error_and_keeps_its_place() {
    let (fake, folder, config) = setup();
    let mut job = folder.queue(request("p", MIB, "")).unwrap();
    take_place(&mut job, &fake.host);
    fake.group(&fake.scope(&job.held.id), None, 0, 0, true);
    let kill = fake.host.scope_dir(&job.held.id).join("cgroup.kill");
    std::fs::remove_file(kill).unwrap();
    let error = job.finish(&fake.host).expect_err("nothing can end it");
    assert!(error.to_string().contains("Linux 5.14"), "{error}");
    drop(job);
    for _ in 0..2 {
        let look = folder.look(&fake.host, &config).unwrap();
        assert_eq!(states(&look), [State::Ending], "it keeps its place");
    }
}

#[test]
fn a_cancelled_job_keeps_its_place_until_its_scope_is_empty() {
    let (fake, folder, config) = setup();
    let mut jobs: Vec<QueuedJob> = (0..4)
        .map(|_| folder.queue(request("p", MIB, "")).unwrap())
        .collect();
    let mut fourth = jobs.pop().unwrap();
    for job in &mut jobs {
        take_place(job, &fake.host);
        fake.group(&fake.scope(&job.held.id), None, 0, 0, true);
    }
    let no_place = Verdict::Wait(Why::Place { large: false });
    assert!(!jobs[0].finish(&fake.host).unwrap());
    let look = fourth.try_start(&fake.host, &config).unwrap();
    assert_eq!(*verdict(&look, &fourth.held.id), no_place);
    fake.group(&fake.scope(&jobs[0].held.id), None, 0, 0, false);
    assert!(jobs[0].finish(&fake.host).unwrap());
    take_place(&mut fourth, &fake.host);
}

#[test]
fn a_torn_file_takes_its_place_and_is_not_touched_while_locked() {
    let (fake, folder, config) = setup();
    let job = folder.queue(request("p", MIB, "")).unwrap();
    job.held.file.set_len(20).unwrap();
    let (id, path) = (job.held.id.clone(), path(&fake, &job.held.id));
    fake.group(&fake.scope(&id), None, 0, 0, true);
    let torn = Job {
        id: id.clone(),
        record: None,
    };
    let kill = fake.host.scope_dir(&id).join("cgroup.kill");
    let look = || folder.look(&fake.host, &config).unwrap().jobs;
    assert_eq!(look(), std::slice::from_ref(&torn));
    assert_eq!(std::fs::read(&kill).unwrap(), b"");
    drop(job);
    assert_eq!(look(), [torn], "its scope is not empty");
    assert_eq!(std::fs::read(&kill).unwrap(), b"1");
    assert_eq!(std::fs::metadata(&path).unwrap().len(), 20, "it stays torn");
    fake.group(&fake.scope(&id), None, 0, 0, false);
    look();
    assert!(!path.exists());
}

#[test]
fn without_the_manager_a_missing_scope_proves_nothing() {
    let (fake, folder, config) = setup();
    let mut job = folder.queue(request("p", MIB, "")).unwrap();
    take_place(&mut job, &fake.host);
    let path = path(&fake, &job.held.id);
    drop(job);
    std::fs::remove_dir(&fake.host.manager).unwrap();
    folder.look(&fake.host, &config).unwrap();
    assert!(path.exists());
}

#[test]
fn a_kept_place_returns_with_its_old_time() {
    let (_fake, folder, _) = setup();
    let first = folder.queue_at(request("p", MIB, "build"), 1_000).unwrap();
    let id = first.held.id.clone();
    first.keep_at(24 * MINUTE).unwrap();
    let other = folder
        .queue_at(request("p", MIB, "test"), 25 * MINUTE)
        .unwrap();
    assert_eq!(other.record.queued_at, 25 * MINUTE);
    let again = folder
        .queue_at(request("p", MIB, "build"), 25 * MINUTE)
        .unwrap();
    assert_eq!((&again.held.id, again.record.queued_at), (&id, 1_000));
    assert_eq!(again.record.state, State::Waiting);
    let second = folder
        .queue_at(request("p", MIB, "build"), 26 * MINUTE)
        .unwrap();
    assert_ne!(second.held.id, id, "a place is taken over only once");
}

#[test]
fn a_kept_place_blocks_nobody() {
    let (fake, folder, config) = setup();
    let alone = |command| Request {
        gpu: Gpu::Alone,
        ..request("p", 15 * GIB, command)
    };
    let mut kept = folder.queue(alone("kept")).unwrap();
    // It was short of memory for very long, which would hold everybody up if it still waited.
    write_meminfo(&fake.host.meminfo, 64 * GIB, 10 * GIB);
    kept.try_start(&fake.host, &config).unwrap();
    assert!(kept.record.short_of_memory);
    kept.keep().unwrap();
    write_meminfo(&fake.host.meminfo, 64 * GIB, 23 * GIB);
    take_place(&mut folder.queue(alone("next")).unwrap(), &fake.host);
}

#[test]
fn a_kept_place_is_gone_after_15_minutes() {
    let (fake, folder, config) = setup();
    let job = folder.queue_at(request("p", MIB, "build"), 0).unwrap();
    let path = path(&fake, &job.held.id);
    job.keep_at(MINUTE).unwrap();
    let pass = |now| folder.pass(&fake.host, &config, None, now).unwrap();
    pass(16 * MINUTE - 1);
    assert!(path.exists());
    let late = folder
        .queue_at(request("p", MIB, "build"), 16 * MINUTE)
        .unwrap();
    assert_eq!(late.record.queued_at, 16 * MINUTE);
    pass(16 * MINUTE);
    assert!(!path.exists());
}

#[test]
fn only_a_waiting_job_can_be_kept() {
    let (fake, folder, config) = setup();
    let job = folder.queue(request("p", MIB, "")).unwrap();
    job.keep().unwrap();
    let mut started = folder.queue(request("p", MIB, "")).unwrap();
    take_place(&mut started, &fake.host);
    assert!(started.try_start(&fake.host, &config).is_err());
    let path = path(&fake, &started.held.id);
    assert!(started.keep().is_err());
    assert!(path.exists());
}

#[test]
fn what_is_not_a_job_is_left_alone() {
    let (fake, folder, config) = setup();
    let id = JobId::new();
    let name = id.file_name();
    for name in ["notes.txt", "a.job", ".job", name.to_uppercase().as_str()] {
        std::fs::write(fake.dir.0.join("akort-jobs").join(name), "").unwrap();
    }
    std::fs::create_dir(path(&fake, &JobId::new())).unwrap();
    let target = fake.dir.0.join("target");
    std::fs::write(&target, "mine").unwrap();
    symlink(&target, path(&fake, &id)).unwrap();
    fake.group(&fake.scope(&id), None, 0, 0, true);
    assert!(folder.look(&fake.host, &config).unwrap().jobs.is_empty());
    assert_eq!(
        std::fs::read_dir(fake.dir.0.join("akort-jobs"))
            .unwrap()
            .count(),
        7
    );
    assert_eq!(std::fs::read(&target).unwrap(), b"mine");
    let kill = fake.host.scope_dir(&id).join("cgroup.kill");
    assert_eq!(std::fs::read(kill).unwrap(), b"");
    assert!(
        folder.read(&id).is_err(),
        "a link is not followed even if it appears later"
    );
}

#[test]
fn a_folder_that_is_not_ours_alone_is_refused() {
    let fake = FakeHost::new(64 * GIB, 40 * GIB);
    let dir = fake.dir.0.join("akort-jobs");
    std::fs::create_dir(&dir).unwrap();
    for (mode, good) in [(0o770, false), (0o702, false), (0o755, true)] {
        std::fs::set_permissions(&dir, PermissionsExt::from_mode(mode)).unwrap();
        assert_eq!(JobFolder::open(&fake.dir.0).is_ok(), good, "{mode:o}");
    }
    std::fs::rename(&dir, fake.dir.0.join("real")).unwrap();
    symlink(fake.dir.0.join("real"), &dir).unwrap();
    assert!(
        JobFolder::open(&fake.dir.0).is_err(),
        "a link is not followed"
    );
}
