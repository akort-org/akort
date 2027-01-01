//! Which waiting job may start now: one pure function, run by every waiting job.

use std::collections::HashMap;
use std::fmt;

use crate::config::{GIB, gb};
use crate::job::{Gpu, Job, JobId, Record, State};

#[cfg(test)]
mod tests;

/// A job above this takes a large place, any other a small one.
const LARGE_ABOVE: u64 = 4 * GIB;
/// So many large jobs and as many small ones run at once.
const PLACES: usize = 3;
/// How long others may pass a job that waits for memory, in milliseconds.
const PASS_FOR: u64 = 10 * 60_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Memory {
    pub total: u64,
    /// File cache counts as available.
    pub available: u64,
    /// What running jobs and limited projects may still take of it.
    pub promised: u64,
}

impl Memory {
    /// Kept free for everything that is not a job.
    fn reserve(&self) -> u64 {
        (4 * GIB).max(self.total / 8)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Start,
    Wait(Why),
    /// It could not start on this computer even if nothing else ran.
    Never {
        needs: u64,
        total: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Why {
    Place {
        large: bool,
    },
    Gpu,
    Memory {
        mem: u64,
        reserve: u64,
        free: u64,
    },
    /// Another job has waited for memory so long that nobody may pass it.
    Behind,
}

impl fmt::Display for Why {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Place { large } => {
                let size = if *large { "large" } else { "small" };
                write!(f, "waiting for a place: {PLACES} {size} jobs at once")
            }
            Self::Gpu => f.write_str("waiting for the graphics card"),
            Self::Memory { mem, reserve, free } => write!(
                f,
                "waiting for memory: needs {} + {} GB, {} free",
                gb(*mem),
                gb(*reserve),
                gb(*free)
            ),
            Self::Behind => f.write_str("waiting behind a job that has waited too long for memory"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Turn {
    pub id: JobId,
    pub verdict: Verdict,
}

/// What is taken, including by the jobs that this very decision lets start.
struct Taken<'a> {
    by_project: HashMap<&'a str, usize>,
    large: usize,
    small: usize,
    gpu_shared: usize,
    gpu_alone: usize,
    free: u64,
}

impl<'a> Taken<'a> {
    /// Nobody knows what a torn job took, so it takes both places and the card.
    fn add(&mut self, record: Option<&'a Record>) {
        let large = record.is_none_or(|record| record.mem > LARGE_ABOVE);
        let small = record.is_none_or(|record| record.mem <= LARGE_ABOVE);
        self.large += usize::from(large);
        self.small += usize::from(small);
        match record.map_or(Gpu::Alone, |record| record.gpu) {
            Gpu::None => {}
            Gpu::Shared => self.gpu_shared += 1,
            Gpu::Alone => self.gpu_alone += 1,
        }
        if let Some(record) = record {
            *self.by_project.entry(&record.project).or_default() += 1;
        }
    }

    fn running(&self, project: &str) -> usize {
        self.by_project.get(project).copied().unwrap_or(0)
    }

    fn no_place_for(&self, mem: u64) -> Option<Why> {
        let large = mem > LARGE_ABOVE;
        let used = if large { self.large } else { self.small };
        (used >= PLACES).then_some(Why::Place { large })
    }

    fn gpu_is_free_for(&self, gpu: Gpu) -> bool {
        match gpu {
            Gpu::None => true,
            Gpu::Shared => self.gpu_alone == 0,
            Gpu::Alone => self.gpu_alone + self.gpu_shared == 0,
        }
    }
}

/// The waiting jobs in their order, each with its verdict. `now` is in milliseconds since boot.
pub fn decide(jobs: &[Job], memory: &Memory, now: u64) -> Vec<Turn> {
    let mut taken = Taken {
        by_project: HashMap::new(),
        large: 0,
        small: 0,
        gpu_shared: 0,
        gpu_alone: 0,
        free: memory.available.saturating_sub(memory.promised),
    };
    for job in jobs.iter().filter(|job| job.is_active()) {
        taken.add(job.record.as_ref());
    }
    let mut waiting: Vec<(&JobId, &Record)> = jobs
        .iter()
        .filter_map(|job| Some((&job.id, job.record.as_ref()?)))
        .filter(|(_, record)| record.state == State::Waiting)
        .collect();
    let reserve = memory.reserve();
    let fits = |record: &Record| record.mem.saturating_add(reserve) <= memory.total;
    let overdue = |record: &Record| now.saturating_sub(record.queued_at) >= PASS_FOR;
    // Jobs that share the card may not pass an older one that wants it alone, whatever their project.
    let alone_since = waiting
        .iter()
        .filter(|(_, record)| record.gpu == Gpu::Alone && fits(record))
        .map(|&(id, record)| (record.queued_at, id))
        .min();
    let mut behind = false;
    let mut turns = Vec::with_capacity(waiting.len());
    // Every start changes which project has the fewest jobs, so the next one is chosen each time.
    while let Some(next) = (0..waiting.len()).min_by_key(|&index| {
        let (id, record) = waiting[index];
        (
            !(record.short_of_memory && overdue(record)),
            taken.running(&record.project),
            record.queued_at,
            id,
        )
    }) {
        let (id, record) = waiting.remove(next);
        let passes_alone = record.gpu == Gpu::Shared
            && alone_since.is_some_and(|alone| alone < (record.queued_at, id));
        let needs = record.mem.saturating_add(reserve);
        let verdict = if !fits(record) {
            let total = memory.total;
            Verdict::Never { needs, total }
        } else if behind {
            Verdict::Wait(Why::Behind)
        } else if let Some(place) = taken.no_place_for(record.mem) {
            Verdict::Wait(place)
        } else if passes_alone || !taken.gpu_is_free_for(record.gpu) {
            Verdict::Wait(Why::Gpu)
        } else if taken.free < needs {
            if overdue(record) {
                behind = true;
            }
            Verdict::Wait(Why::Memory {
                mem: record.mem,
                reserve,
                free: taken.free,
            })
        } else {
            taken.add(Some(record));
            taken.free -= record.mem;
            Verdict::Start
        };
        let id = id.clone();
        turns.push(Turn { id, verdict });
    }
    turns
}
