use super::*;

const FLAG: &str = "--allow-uncontained-local-workers";

#[test]
fn every_start_of_the_host_uses_the_choice_saved_by_then() {
    let dir = TempDir::new("supervisor-trust");
    let file = dir.path().join("desktop-worker-trust");
    let mut fake = Fake::new(|_| {}, |w| w.healthy = true);
    fake.state_dir = dir.path().to_path_buf();
    let mut sup = fake.supervisor(false);
    assert_eq!(block_on(sup.ensure_ready()), Ok(Readiness::Attached));

    for text in ["on", "broken", "on", "off"] {
        std::fs::write(&file, text).unwrap();
        let mut world = fake.world();
        world.healthy = false;
        *world.children.last_mut().unwrap() = ChildStatus::Exited { code: Some(1) };
        // Healthy again only once a new host was started.
        let started = world.spawns.len();
        drop(world);
        *fake.on_sleep.lock().unwrap() = Box::new(move |w| w.healthy = w.spawns.len() > started);
        assert_eq!(block_on(sup.ensure_ready()), Ok(Readiness::Attached));
    }

    let expected = [false, true, false, true, false];
    assert_eq!(*fake.trust_read.lock().unwrap(), expected);
    let world = fake.world();
    let flagged = world
        .spawns
        .iter()
        .map(|args| args.iter().any(|a| a == FLAG));
    // Linux always has a sandbox, so the flag is left out there.
    let passed = expected.map(|allow| allow && !cfg!(target_os = "linux"));
    assert_eq!(flagged.collect::<Vec<_>>(), passed);
}

#[test]
fn the_real_supervisor_reads_the_file_of_its_state_dir() {
    let dir = TempDir::new("supervisor-trust-real");
    let ops = SystemSupervisorOps {
        mode: BackendMode::Shadow,
        token_file: None,
        state_dir: dir.path().to_path_buf(),
        fence: unsettled_fence(dir.path()),
    };
    assert!(!ops.local_trust());
    std::fs::write(dir.path().join("desktop-worker-trust"), "on").unwrap();
    assert!(ops.local_trust());
}
