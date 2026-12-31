//! The real slices behind a switch that cuts them off, as a dead akortd would, with a note of every change.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_containment::resources::slices::{SliceFs, SliceUsage};
use parking_lot::Mutex;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    Read { slice: String, current: u64 },
    Set { slice: String, max: Option<u64> },
}

#[derive(Default)]
struct Noted {
    calls: Vec<Call>,
    sets_left: Option<u32>,
    cut: bool,
}

pub struct Watched {
    inner: Arc<dyn SliceFs>,
    noted: Mutex<Noted>,
}

fn cut_off() -> io::Error {
    io::Error::other("this akortd is dead")
}

impl Watched {
    pub fn over(inner: Arc<dyn SliceFs>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            noted: Mutex::default(),
        })
    }

    /// Lets `sets` more changes through; the next one and every call after it fail.
    pub fn cut_after(&self, sets: u32) {
        self.noted.lock().sets_left = Some(sets);
    }

    pub fn cut(&self) {
        self.noted.lock().cut = true;
    }

    pub fn is_cut(&self) -> bool {
        self.noted.lock().cut
    }

    pub fn take_calls(&self) -> Vec<Call> {
        std::mem::take(&mut self.noted.lock().calls)
    }

    fn alive(&self) -> io::Result<()> {
        match self.is_cut() {
            true => Err(cut_off()),
            false => Ok(()),
        }
    }
}

impl SliceFs for Watched {
    fn read(&self, slice: &str) -> io::Result<Option<SliceUsage>> {
        self.alive()?;
        let read = self.inner.read(slice)?;
        self.noted.lock().calls.push(Call::Read {
            slice: slice.to_owned(),
            current: read.map_or(0, |usage| usage.current),
        });
        Ok(read)
    }

    fn set(&self, slice: &str, max: Option<u64>, high: Option<u64>) -> io::Result<()> {
        {
            let mut noted = self.noted.lock();
            match noted.sets_left {
                Some(0) => noted.cut = true,
                Some(left) => noted.sets_left = Some(left - 1),
                None => {}
            }
        }
        self.alive()?;
        self.inner.set(slice, max, high)?;
        self.noted.lock().calls.push(Call::Set {
            slice: slice.to_owned(),
            max,
        });
        Ok(())
    }

    fn populated(&self, slice: &str) -> io::Result<bool> {
        self.alive()?;
        self.inner.populated(slice)
    }

    fn scopes_with_prefix(&self, prefix: &str) -> io::Result<Vec<PathBuf>> {
        self.alive()?;
        self.inner.scopes_with_prefix(prefix)
    }

    fn end_scope(&self, unit: &str, limit: Duration) -> io::Result<bool> {
        self.alive()?;
        self.inner.end_scope(unit, limit)
    }
}
