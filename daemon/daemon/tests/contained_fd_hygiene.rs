//! Inherited-fd hygiene of a real bwrap launch: only the allowlisted fd reaches the program, at slot 9.
#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::io::Read;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::path::PathBuf;

use akort_daemon_containment::containment::{
    ContainmentPolicy, SpawnIo, WorkerSandboxSpec, ensure_agent_socket_dir, launch_contained,
    probe_containment_available,
};

struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A non-CLOEXEC duplicate numbered `at` or above, as a parent process could leak into the daemon.
fn inheritable_at_or_above(fd: impl AsFd, at: i32) -> OwnedFd {
    let dup = rustix::io::fcntl_dupfd_cloexec(fd, at).expect("dup");
    rustix::io::fcntl_setfd(&dup, rustix::io::FdFlags::empty()).expect("clear cloexec");
    dup
}

/// Every fd of this process numbered 3 or above that lacks CLOEXEC.
fn inheritable_fds() -> Vec<i32> {
    use nix::fcntl::{FcntlArg, FdFlag, fcntl};
    std::fs::read_dir("/proc/self/fd")
        .expect("fd dir")
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<i32>().ok())
        .filter(|fd| *fd > 2)
        .filter(|fd| {
            fcntl(*fd, FcntlArg::F_GETFD)
                .is_ok_and(|flags| !FdFlag::from_bits_truncate(flags).contains(FdFlag::FD_CLOEXEC))
        })
        .collect()
}

#[tokio::test]
async fn only_the_allowlisted_fd_reaches_the_program_at_slot_9() {
    // Leaked before the first contained spawn of this process, like an fd inherited from our own parent.
    let (_leak_read, leak_write) = std::io::pipe().expect("pipe");
    let leaked = inheritable_at_or_above(&leak_write, 20);
    let (mut allowed_read, allowed_write) = std::io::pipe().expect("pipe");

    let policy = ContainmentPolicy::new();
    if let Err(error) = probe_containment_available(&policy) {
        akort_daemon_kernel::test_support::without_rig(format!(
            "bwrap containment unavailable: {error}"
        ));
        return;
    }
    let id = uuid::Uuid::now_v7().simple().to_string();
    let root = Dir(PathBuf::from(format!("/tmp/akF-{}", &id[id.len() - 8..])));
    let (state, worktree) = (root.0.join("state"), root.0.join("worktree"));
    std::fs::create_dir_all(&state).expect("state");
    std::fs::create_dir_all(&worktree).expect("worktree");
    let sock_dir = ensure_agent_socket_dir(&state, "fd-hygiene").expect("sock dir");
    let spec = WorkerSandboxSpec::new("fd-hygiene", &worktree, &sock_dir)
        .with_inherited_fd(allowed_write.into());
    // `ls` lists the fds it inherited plus its own directory handle, which points back into /proc.
    let script = "printf ok >&9 && exec ls -l /proc/self/fd/";
    let probes = {
        let policy = policy.clone();
        std::thread::spawn(move || {
            for _ in 0..8 {
                probe_containment_available(&policy).expect("a probe racing the first launch");
            }
        })
    };
    let contained = launch_contained(&policy, &spec, "/bin/sh", &["-c", script], SpawnIo::piped())
        .expect("launch");
    drop(spec);
    let output = contained.child.wait_with_output().await.expect("wait");
    assert!(output.status.success(), "{output:?}");

    let seen: BTreeMap<u32, String> = String::from_utf8(output.stdout)
        .expect("utf8")
        .lines()
        .filter_map(|line| {
            let (head, target) = line.split_once(" -> ")?;
            let fd = head.rsplit(' ').next()?.parse().ok()?;
            (!target.starts_with("/proc/")).then(|| (fd, target.to_owned()))
        })
        .collect();
    assert_eq!(
        seen.keys().copied().collect::<Vec<_>>(),
        [0, 1, 2, 9],
        "only stdio and the allowlisted slot reach the program: {seen:?} (leaked fd {})",
        leaked.as_raw_fd()
    );
    probes.join().expect("probes");
    assert_eq!(
        inheritable_fds(),
        Vec::<i32>::new(),
        "the daemon holds inheritable fds"
    );
    let mut written = String::new();
    allowed_read.read_to_string(&mut written).expect("read");
    assert_eq!(written, "ok", "slot 9 is the allowlisted pipe");
}
