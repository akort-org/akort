use std::os::unix::fs::symlink;
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_containment::containment::ContainmentPolicy;
use akort_daemon_containment::process::ProcfsHost;
use akort_providers::pool::{Prepared, ReattachRefused, RuntimeAdapter, SessionBinding};
use akort_providers::provider::Lifecycle;
use akort_providers::shared_host::{HostLauncher, SharedHostSupervisor};
use parking_lot::Mutex;

use super::*;
use crate::lifecycle::AbandonedHosts;
use crate::test_support::{ACCOUNT, World, dir_of, key};
use crate::{AcpConfig, AcpLauncher, BindingRecord, STDIN_FIFO, STDOUT_FIFO, Wiring, shared_slot};

#[test]
fn only_the_exact_path_of_a_host_is_parsed() {
    let root = HostRoot::open(Path::new("/state"), "a");
    let base = "acp-fifo:///state/acp-hosts/a";
    let folder = root.parse(&format!("{base}/slot/i1")).unwrap();
    assert_eq!(folder, root.folder("slot", "i1"));
    assert_eq!(uri_of(&folder.path), format!("{base}/slot/i1"));
    for wrong in [
        "",
        "/slot",
        "/slot/",
        "/slot/i1/",
        "/slot/i1/.",
        "/slot/i1/..",
        "/slot/i1/x",
        "/x/slot/i1",
        "/slot//i1",
        "//slot/i1",
        "/./slot/i1",
        "/slot/.",
        "/slot/..",
        "/../b/i1",
        "/slot/i1\0",
        "-sealed/slot/i1",
    ] {
        assert_eq!(root.parse(&format!("{base}{wrong}")), None, "{wrong:?}");
    }
    assert_eq!(root.parse("acp-fifo://state/acp-hosts/a/slot/i1"), None);
    assert_eq!(root.parse("/state/acp-hosts/a/slot/i1"), None);
}

#[test]
fn files_are_never_opened_through_a_link() {
    let world = World::new();
    let (file, link) = (world.root.join("file"), world.root.join("link"));
    std::fs::write(&file, "x").unwrap();
    symlink(&file, &link).unwrap();
    assert_eq!(read(&file).unwrap(), b"x");
    assert!(read(&link).is_err());

    let out = world.root.join("out.json");
    for planted in [world.root.join("out.tmp"), out.clone()] {
        symlink(&file, planted).unwrap();
    }
    write_durably(&out, b"y").unwrap();
    assert_eq!(read(&out).unwrap(), b"y", "the link itself is replaced");
    assert_eq!(read(&file).unwrap(), b"x");

    let (folder, linked) = (world.root.join("folder"), world.root.join("linked"));
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("f"), "[]").unwrap();
    symlink(&folder, &linked).unwrap();
    assert!(read(&linked.join("f")).is_err(), "a linked folder");
    assert!(write_durably(&linked.join("f"), b"z").is_err());
    assert_eq!(read(&folder.join("f")).unwrap(), b"[]");

    let pipe = world.root.join("pipe");
    crate::fifo::create(&pipe).unwrap();
    assert!(read(&pipe).is_err(), "a pipe is not a file");
}

#[test]
fn a_new_host_is_not_created_through_a_link() {
    let world = World::new();
    let root = HostRoot::sealed(&world.state_dir(), "antigravity");
    let elsewhere = world.root.join("elsewhere");
    std::fs::create_dir_all(root.path()).unwrap();
    std::fs::create_dir(&elsewhere).unwrap();
    symlink(&elsewhere, root.path().join("slot")).unwrap();
    assert!(root.create(&root.folder("slot", "i1")).is_err());
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    assert!(root.create(&root.folder("other", "i1")).is_ok());
}

/// `binding` as it would read had its host been started in `dir`, in the host's own record too.
fn forged(binding: &SessionBinding, dir: &Path) -> SessionBinding {
    let mut forged = binding.clone();
    forged.control_channel_uri = Some(uri_of(dir));
    let path = dir_of(binding).join(BINDINGS_FILE);
    let mut records: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    records[0]["control_channel_uri"] = uri_of(dir).into();
    std::fs::write(&path, records.to_string()).unwrap();
    forged
}

async fn adopts(world: &World, binding: &SessionBinding) -> bool {
    let runtime = world.managed("/nonexistent/fake".into());
    match runtime.reattach(&key("a"), binding).await {
        Ok(_) => true,
        Err(ReattachRefused::Mismatch) => false,
        Err(other) => panic!("{other:?}"),
    }
}

fn instance_slot_and_root(host: &Path) -> Vec<PathBuf> {
    host.ancestors().take(3).map(Path::to_path_buf).collect()
}

#[tokio::test]
async fn an_old_host_is_not_adopted_through_a_link_at_any_level() {
    let world = World::new();
    let runtime = world.unisolated(world.agent(true));
    let (old, _) = world.start(&runtime, &key("a")).await.unwrap();
    let real = dir_of(&old);
    let instance = real.file_name().unwrap().to_str().unwrap();
    let root = HostRoot::sealed(&world.state_dir(), "antigravity");
    let sealed = root.folder(&shared_slot(ACCOUNT), instance).path;
    let forged = forged(&old, &sealed);
    let links = instance_slot_and_root(&sealed);
    for (link, target) in links.iter().zip(instance_slot_and_root(&real)) {
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(&target, link).unwrap();
        assert!(sealed.join(HOST_FILE).exists(), "the link leads there");
        assert!(!adopts(&world, &forged).await, "{}", link.display());
        std::fs::remove_file(link).unwrap();
        let parent = link.parent().unwrap();
        if parent != real.ancestors().nth(3).unwrap() {
            std::fs::remove_dir(parent).unwrap();
        }
    }

    std::fs::create_dir_all(sealed.parent().unwrap()).unwrap();
    std::fs::rename(&real, &sealed).unwrap();
    for name in [HOST_FILE, BINDINGS_FILE, STDIN_FIFO, STDOUT_FIFO] {
        let (own, moved) = (sealed.join(name), world.root.join(name));
        std::fs::rename(&own, &moved).unwrap();
        symlink(&moved, &own).unwrap();
        assert!(!adopts(&world, &forged).await, "{name}");
        std::fs::rename(&moved, &own).unwrap();
    }
    assert!(adopts(&world, &forged).await, "without links it is a host");
}

#[tokio::test]
async fn a_host_uri_with_anything_extra_is_neither_adopted_nor_retired() {
    let world = World::new();
    let runtime = world.unisolated(world.agent(true));
    let (old, session) = world.start(&runtime, &key("a")).await.unwrap();
    let real = dir_of(&old);
    let root = HostRoot::open(&world.state_dir(), "antigravity");
    let hosts = AbandonedHosts::new(root.clone(), Duration::from_secs(1));
    let slot = root.path().join("extra").join(shared_slot(ACCOUNT));
    std::fs::create_dir_all(&slot).unwrap();
    let nested = slot.join("i1");
    let linked = real.parent().unwrap().join("linked");
    for link in [&nested, &linked] {
        symlink(&real, link).unwrap();
    }
    let same = world.unisolated("/nonexistent/fake".into());
    for dir in [real.join(""), real.join("."), nested, linked] {
        let shown = dir.display();
        let forged = forged(&old, &dir);
        let adopted = same.reattach(&key("a"), &forged).await;
        assert!(matches!(adopted, Err(ReattachRefused::Mismatch)), "{shown}");
        let retired = hosts
            .retire_for_owner(&ProcfsHost, &key("a"), &forged, &session)
            .await;
        assert!(retired.is_err(), "{shown}: {retired:?}");
    }
    let exact = forged(&old, &real);
    assert!(same.reattach(&key("a"), &exact).await.is_ok());
}

fn supervisor(world: &World, binary: PathBuf) -> SharedHostSupervisor<AcpLauncher> {
    SharedHostSupervisor::new(AcpLauncher {
        config: AcpConfig {
            binary,
            ..world.config()
        },
        process_host: Arc::new(ProcfsHost),
        wiring: Wiring::default(),
        starts: Mutex::default(),
        managed: None,
        containment: ContainmentPolicy::new(),
    })
}

#[tokio::test]
async fn open_bindings_are_read_from_the_file_and_a_lost_one_is_an_error() {
    let world = World::new();
    let supervisor = supervisor(&world, world.agent(true));
    let instance = supervisor.ensure("slot").await.unwrap();
    let (launcher, host) = (supervisor.launcher(), &instance.handle);
    assert_eq!(
        launcher.open_bindings(host).await,
        Ok(Vec::new()),
        "a new host records that it has none"
    );

    let prepared = Prepared {
        control_channel_uri: Some(instance.control_channel_uri.clone()),
    };
    let (first, second) = (
        SessionBinding::fresh(prepared.clone()),
        SessionBinding::fresh(prepared),
    );
    launcher.write_binding(host, &first).await.unwrap();
    launcher.write_binding(host, &second).await.unwrap();
    host.conn
        .accept_binding(&first.session_bind_token, "s-1")
        .unwrap();
    assert_eq!(
        launcher.open_bindings(host).await,
        Ok(vec![first.clone(), second.clone()])
    );
    assert!(supervisor.unbind("slot", &first, "s-1").await.unwrap());
    assert_eq!(launcher.open_bindings(host).await, Ok(vec![second.clone()]));

    let path = dir_of(&second).join(BINDINGS_FILE);
    let good = std::fs::read(&path).unwrap();
    for bad in ["", "{}", "[{}]", "["] {
        std::fs::write(&path, bad).unwrap();
        assert!(launcher.open_bindings(host).await.is_err(), "{bad}");
    }
    std::fs::remove_file(&path).unwrap();
    assert!(launcher.open_bindings(host).await.is_err());
    assert!(launcher.write_binding(host, &second).await.is_err());
    assert!(!path.exists(), "a lost file is not recreated");
    let long = [good, vec![b' '; 17 << 20]].concat();
    std::fs::write(&path, long).unwrap();
    assert_eq!(
        launcher.open_bindings(host).await,
        Ok(vec![second]),
        "no size makes the file unreadable"
    );
}

#[tokio::test]
async fn the_empty_set_is_there_before_the_agent_runs_and_goes_with_a_failed_spawn() {
    let world = World::new();
    // Without a launch spec the agent starts in its host folder.
    let agent = world.agent_that(true, "cp bindings.json \"$0.seen\"");
    supervisor(&world, agent).ensure("slot").await.unwrap();
    assert_eq!(
        std::fs::read(world.bin().join("fake-agent.seen")).unwrap(),
        b"[]"
    );

    let failed = supervisor(&world, "/nonexistent/fake".into())
        .ensure("failed")
        .await;
    assert!(failed.is_err());
    let slot = HostRoot::open(&world.state_dir(), "antigravity")
        .path()
        .join("failed");
    assert_eq!(std::fs::read_dir(slot).unwrap().count(), 0);
}

#[tokio::test]
async fn two_connections_to_one_host_never_publish_over_each_other() {
    let world = World::new();
    let supervisor = supervisor(&world, world.agent(true));
    let instance = supervisor.ensure("slot").await.unwrap();
    let uri = &instance.control_channel_uri;
    let (old, new) = (
        &instance.handle,
        supervisor.launcher().connect(uri).await.unwrap(),
    );
    let binding = || {
        SessionBinding::fresh(Prepared {
            control_channel_uri: Some(uri.clone()),
        })
    };
    let (first, second) = (binding(), binding());
    std::thread::scope(|scope| {
        old.conn
            .update_bindings(|records| {
                // `old` has read its snapshot, so nobody else may write before it publishes.
                assert!(new.conn.bindings_lock.try_lock().is_none());
                scope.spawn(|| {
                    new.conn
                        .update_bindings(|records| records.push(BindingRecord::of(&second)))
                        .unwrap();
                });
                records.push(BindingRecord::of(&first));
            })
            .unwrap();
    });
    let open = supervisor.launcher().open_bindings(old).await;
    assert_eq!(open, Ok(vec![first.clone(), second.clone()]));
}

#[test]
fn folder_locks_are_shared_while_held_and_then_forgotten() {
    let locks = FolderLocks::default();
    let (a, b) = (locks.of(Path::new("/a")), locks.of(Path::new("/b")));
    assert!(Arc::ptr_eq(&a, &locks.of(Path::new("/a"))));
    assert!(!Arc::ptr_eq(&a, &b));
    drop((a, b));
    let _c = locks.of(Path::new("/c"));
    assert_eq!(locks.0.lock().len(), 1);
}
