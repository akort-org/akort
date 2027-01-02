use std::io::{self, PipeReader, PipeWriter, Read as _, Write as _};
use std::os::fd::{AsFd as _, BorrowedFd};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use tokio::runtime::Builder;
use tokio::signal::unix::{SignalKind, signal};

/// Number and name.
pub(super) type Came = (u8, &'static str);
pub(super) const ENDING: [Came; 3] = [(1, "SIGHUP"), (2, "SIGINT"), (15, "SIGTERM")];

/// The signals that end a job, as a handle to wait for. None is blocked, since the command would inherit that.
pub(super) struct Stop {
    came: PipeReader,
    /// Without it the handle would look ready once no handler is left to write.
    _open: PipeWriter,
}

impl Stop {
    /// One that the caller ignores, as `nohup` does, stays ignored here and in the command.
    pub fn new(ending: &[Came]) -> io::Result<Self> {
        let status = std::fs::read_to_string("/proc/self/status")?;
        let ignored = status.lines().find_map(|line| line.strip_prefix("SigIgn:"));
        let ignored = u64::from_str_radix(ignored.unwrap_or_default().trim(), 16)
            .map_err(io::Error::other)?;
        let (came, open) = io::pipe()?;
        let runtime = Builder::new_current_thread().enable_io().build()?;
        let inside = runtime.enter();
        // If ignored, ended children would lose their numbers. The command gets the default, as for SIGPIPE.
        signal(SignalKind::child()).map(drop)?;
        for &(number, _) in ending {
            if ignored >> (number - 1) & 1 == 0 {
                let mut tell = open.try_clone()?;
                let mut signals = signal(SignalKind::from_raw(number.into()))?;
                runtime.spawn(async move {
                    signals.recv().await;
                    tell.write_all(&[number])
                });
            }
        }
        drop(inside);
        std::thread::spawn(move || runtime.block_on(std::future::pending::<()>()));
        Ok(Self { came, _open: open })
    }

    pub fn handle(&self) -> BorrowedFd<'_> {
        self.came.as_fd()
    }

    /// The signal that came, waiting for one at most this long.
    pub fn within(&self, limit: Duration) -> io::Result<Option<Came>> {
        let until = Instant::now() + limit;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            let left = Timespec::try_from(left).map_err(io::Error::other)?;
            match poll(&mut [PollFd::new(&self.came, PollFlags::IN)], Some(&left)) {
                Ok(0) => return Ok(None),
                Ok(_) => break,
                // The signal itself: its number is in the pipe in a moment.
                Err(Errno::INTR) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let mut number = [0];
        (&self.came).read_exact(&mut number)?;
        Ok(ENDING.into_iter().find(|(known, _)| [*known] == number))
    }
}
