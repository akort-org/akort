use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_shutdown(
    child: &mut Child,
    child_pid: Option<u32>,
    shim_pid: u32,
    child_exit_status: &mut Option<ExitStatusInfo>,
    state: &mut RingState,
    attached: &mut Option<AttachedClient>,
    admin_stream: Option<UnixStream>,
    socket_guard: &mut SocketGuard,
) -> Result<u8, String> {
    let exit = if let Some(already) = *child_exit_status {
        already
    } else {
        let status = terminate_child_tree(child, child_pid, shim_pid).await;
        let info = status.map(exit_status_info).unwrap_or(ExitStatusInfo {
            code: None,
            signal: Some(Signal::SIGKILL as i32),
        });
        *child_exit_status = Some(info);
        info
    };

    // Unlink socket before finishing AdminShutdown reply so callers observe clean teardown.
    socket_guard.unlink_now();

    let exited_frame = if let Some(seq) = state.exited_seq {
        ShimFrame::Exited { seq, exit }
    } else {
        state.push_exited(exit).to_shim_frame()
    };

    if let Some(client) = attached.take() {
        client.flush_and_close(exited_frame.clone()).await;
    }
    if let Some(mut stream) = admin_stream {
        let _ = timeout(
            BEST_EFFORT_FLUSH_TIMEOUT,
            proto::write_shim_frame(&mut stream, &exited_frame),
        )
        .await;
    }

    Ok(process_exit_code(exit))
}

async fn terminate_child_tree(
    child: &mut Child,
    child_pid: Option<u32>,
    shim_pid: u32,
) -> Option<ExitStatus> {
    let Some(root_pid) = child_pid else {
        return child.wait().await.ok();
    };

    let initial_tree = collect_child_tree(root_pid, shim_pid);
    for &(pid, _) in &initial_tree {
        let _ = send_signal_to_pid(pid, Signal::SIGTERM);
    }

    let status = match timeout(SHUTDOWN_GRACE, child.wait()).await {
        Ok(Ok(status)) => Some(status),
        Ok(Err(_)) => None,
        Err(_) => {
            let mut kill_targets = collect_child_tree(root_pid, shim_pid);
            kill_targets.extend(still_matching_pids(&initial_tree));
            kill_targets.sort_unstable();
            kill_targets.dedup();
            for (pid, _) in kill_targets {
                let _ = send_signal_to_pid(pid, Signal::SIGKILL);
            }
            child.wait().await.ok()
        }
    };

    // Reap any surviving descendants (e.g. background grandchildren that outlived the shell).
    for (pid, _) in still_matching_pids(&initial_tree) {
        if pid != root_pid {
            let _ = send_signal_to_pid(pid, Signal::SIGKILL);
        }
    }
    status
}

pub(super) fn send_signal_to_pid(pid: u32, sig: Signal) -> nix::Result<()> {
    let Ok(raw) = i32::try_from(pid) else {
        return Ok(());
    };
    if raw <= 0 {
        return Ok(());
    }
    kill(Pid::from_raw(raw), sig)
}

pub(super) fn to_nix_signal(kind: SignalKind) -> Signal {
    match kind {
        SignalKind::Term => Signal::SIGTERM,
        SignalKind::Int => Signal::SIGINT,
        SignalKind::Kill => Signal::SIGKILL,
    }
}

pub(super) fn exit_status_info(status: ExitStatus) -> ExitStatusInfo {
    ExitStatusInfo {
        code: status.code(),
        signal: status.signal(),
    }
}

pub(super) fn process_exit_code(exit: ExitStatusInfo) -> u8 {
    if let Some(code) = exit.code {
        (code & 0xff) as u8
    } else if let Some(sig) = exit.signal {
        (128i32.saturating_add(sig) & 0xff) as u8
    } else {
        1
    }
}

#[cfg(target_os = "linux")]
pub(super) fn read_proc_stat(pid: u32) -> Option<(u32, u32, u64)> {
    let raw = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close_paren = raw.rfind(')')?;
    let mut fields = raw[close_paren + 1..].split_whitespace();
    let _state = fields.next()?;
    let ppid = fields.next()?.parse::<u32>().ok()?;
    let pgrp = fields.next()?.parse::<u32>().ok()?;
    // Field 22 (start_time) is 18 fields after pgrp (field 5).
    let start_time = fields.nth(16)?.parse::<u64>().ok()?;
    Some((ppid, pgrp, start_time))
}

#[cfg(target_os = "linux")]
fn collect_child_tree(root_pid: u32, shim_pid: u32) -> Vec<(u32, u64)> {
    let mut children_by_ppid: HashMap<u32, Vec<(u32, u64)>> = HashMap::new();
    let mut pgrp_members: Vec<(u32, u64)> = Vec::new();
    let mut root_start = 0u64;
    let shim_is_pgrp_leader = getpgrp() == getpid();

    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let Ok(pid) = name.parse::<u32>() else {
                continue;
            };
            if pid == shim_pid {
                continue;
            }
            if let Some((ppid, pgrp, start_time)) = read_proc_stat(pid) {
                if pid == root_pid {
                    root_start = start_time;
                }
                children_by_ppid
                    .entry(ppid)
                    .or_default()
                    .push((pid, start_time));
                if shim_is_pgrp_leader && pgrp == shim_pid {
                    pgrp_members.push((pid, start_time));
                }
            }
        }
    }

    let mut seen = HashSet::new();
    let mut queue = VecDeque::new();
    let mut out = Vec::new();

    if root_pid != shim_pid && seen.insert(root_pid) {
        queue.push_back((root_pid, root_start));
    }
    for (pid, start) in pgrp_members {
        if seen.insert(pid) {
            queue.push_back((pid, start));
        }
    }

    while let Some((pid, start)) = queue.pop_front() {
        out.push((pid, start));
        if let Some(kids) = children_by_ppid.get(&pid) {
            for &(kid_pid, kid_start) in kids {
                if seen.insert(kid_pid) {
                    queue.push_back((kid_pid, kid_start));
                }
            }
        }
    }
    out
}

#[cfg(target_os = "linux")]
fn still_matching_pids(snapshot: &[(u32, u64)]) -> Vec<(u32, u64)> {
    snapshot
        .iter()
        .copied()
        .filter(|&(pid, start)| {
            start != 0 && read_proc_stat(pid).is_some_and(|(_, _, cur)| cur == start)
        })
        .collect()
}

#[cfg(not(target_os = "linux"))]
fn collect_child_tree(root_pid: u32, shim_pid: u32) -> Vec<(u32, u64)> {
    if root_pid != shim_pid {
        vec![(root_pid, 0)]
    } else {
        Vec::new()
    }
}

#[cfg(not(target_os = "linux"))]
fn still_matching_pids(_snapshot: &[(u32, u64)]) -> Vec<(u32, u64)> {
    Vec::new()
}
