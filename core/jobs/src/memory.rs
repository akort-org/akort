//! How much memory is there, and how much of it is already promised.

use std::io::{self, ErrorKind};
use std::path::Path;

use crate::cgroup::{self, Group};
use crate::config::MAX_MEM;
use crate::job::Job;
use crate::rule::Memory;
use crate::scope::Host;

#[cfg(test)]
mod tests;

/// A running job or a limited project: what it does not use of its limit, it may still take.
struct Promise {
    group: Group,
    limit: u64,
}

/// The one place that adds up promises. A torn job counts with `max_mem`, at least 15 GB, in case that was lowered.
pub fn read(host: &Host, jobs: &[Job], max_mem: u64) -> io::Result<Memory> {
    read_with(host, jobs, max_mem, || {
        std::fs::read_to_string(&host.meminfo)
    })
}

fn read_with(
    host: &Host,
    jobs: &[Job],
    max_mem: u64,
    meminfo: impl FnOnce() -> io::Result<String>,
) -> io::Result<Memory> {
    let mut promises = Vec::new();
    let mut promised: u64 = 0;
    for job in jobs.iter().filter(|job| job.is_active()) {
        let limit = job
            .record
            .as_ref()
            .map_or(max_mem.max(MAX_MEM), |record| record.mem);
        match host.scope(&job.id) {
            Ok(Some(group)) => promises.push(Promise { group, limit }),
            Ok(None) => promised = promised.saturating_add(limit),
            Err(error) => {
                unreadable(&job.id.scope_name(), &error);
                promised = promised.saturating_add(limit);
            }
        }
    }
    // An unknown limit could be any, so nothing may start beside it.
    let unknown = add_projects(&host.manager, &mut promises)?;
    // Known limit: use that drops and comes back between the two readings, microseconds apart, counts as free too.
    let before: Vec<u64> = promises.iter().map(Promise::used).collect();
    let (total, available) = parse_meminfo(&meminfo()?)?;
    for (promise, before) in promises.iter().zip(before) {
        let unused = promise.limit.saturating_sub(before.min(promise.used()));
        promised = promised.saturating_add(unused);
    }
    Ok(Memory {
        total,
        available,
        promised: if unknown { total } else { promised },
    })
}

fn parse_meminfo(text: &str) -> io::Result<(u64, u64)> {
    let field = |name: &str| {
        let line = text.lines().find_map(|line| line.strip_prefix(name))?;
        let kib: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
        kib.checked_mul(1024)
    };
    field("MemTotal:")
        .zip(field("MemAvailable:"))
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "no memory sizes in meminfo"))
}

/// Projects with a limit and live processes: `akort<n>.slice/akort<n>-p<project>.slice`. `true`: one limit is unknown.
fn add_projects(manager: &Path, promises: &mut Vec<Promise>) -> io::Result<bool> {
    let mut unknown = false;
    for name in names(manager)? {
        let Some(root) = name.strip_suffix(".slice") else {
            continue;
        };
        if !root.starts_with("akort") || root.contains('-') {
            continue;
        }
        // The slice shared by the projects without a limit is not one of them, even though Akort may limit it.
        let project = format!("{root}-p");
        for name in names(&manager.join(&name))? {
            if !name.starts_with(&project) || !name.ends_with(".slice") {
                continue;
            }
            let path = manager.join(format!("{root}.slice")).join(&name);
            match project_promise(&path) {
                Ok(promise) => promises.extend(promise),
                Err(error) => {
                    unreadable(&name, &error);
                    unknown = true;
                }
            }
        }
    }
    Ok(unknown)
}

/// `None`: no limit, or no process that could take memory now.
fn project_promise(path: &Path) -> io::Result<Option<Promise>> {
    let Some(group) = Group::open(path)? else {
        return Ok(None);
    };
    // Without the file the kernel keeps no limit for this group.
    let Some(max) = group.read("memory.max")?.filter(|max| max.trim() != "max") else {
        return Ok(None);
    };
    let limit = cgroup::number(&max)?;
    let idle = group.is_populated().map(|populated| !populated);
    let idle = idle.unwrap_or_else(|error| {
        unreadable(&path.display().to_string(), &error);
        false
    });
    Ok((!idle).then_some(Promise { group, limit }))
}

/// The names in a group's folder; none if it is gone.
fn names(dir: &Path) -> io::Result<Vec<String>> {
    let listed = std::fs::read_dir(dir).and_then(|entries| {
        entries
            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
            .collect()
    });
    match listed {
        Err(error) if cgroup::gone(&error) => Ok(Vec::new()),
        listed => listed,
    }
}

impl Promise {
    /// Nothing if it is unknown, so that the whole limit counts.
    fn used(&self) -> u64 {
        self.read_use().unwrap_or_else(|error| {
            unreadable("a job or project", &error);
            0
        })
    }

    /// Without what the kernel can drop at any time, which `MemAvailable` counts as free.
    fn read_use(&self) -> io::Result<u64> {
        let read = |name| {
            let missing = || io::Error::new(ErrorKind::NotFound, format!("no {name}"));
            self.group.read(name)?.ok_or_else(missing)
        };
        let mut used = cgroup::number(&read("memory.current")?)?;
        let stat = read("memory.stat")?;
        for cache in ["active_file", "inactive_file", "slab_reclaimable"] {
            used = used.saturating_sub(cgroup::value(&stat, cache)?);
        }
        Ok(used)
    }
}

fn unreadable(group: &str, error: &io::Error) {
    tracing::warn!(
        code = "job_memory_unreadable",
        group,
        %error,
        "a memory group cannot be read; everything it may take counts as taken"
    );
}
