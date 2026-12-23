//! S7 timerfd deadlines: `CLOCK_BOOTTIME` counts suspend, `CLOCK_REALTIME` survives clock steps.

use std::time::Duration;

use parking_lot::Mutex;
use tokio::sync::watch;

use super::BootClock;
use crate::Io;
use crate::error::DaemonError;

pub struct SystemBootClock;

impl BootClock for SystemBootClock {
    fn now_ms(&self) -> i64 {
        chrono::Utc::now().timestamp_millis()
    }

    fn boot_id(&self) -> String {
        #[cfg(target_os = "linux")]
        {
            std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
                .map(|id| id.trim().to_owned())
                .unwrap_or_default()
        }
        #[cfg(not(target_os = "linux"))]
        {
            String::new()
        }
    }

    fn boottime(&self) -> Duration {
        sys::boottime()
    }

    /// Armed before returning, so the deadline counts from the call even if first polled later.
    fn boottime_deadline(&self, after: Duration) -> Io<'_, Result<(), DaemonError>> {
        if after.is_zero() {
            return Box::pin(async { Ok(()) });
        }
        let armed = sys::arm_boottime(after);
        Box::pin(async move { sys::wait_boottime(armed?).await })
    }

    fn realtime_deadline(&self, at_ms: i64) -> Io<'_, Result<(), DaemonError>> {
        Box::pin(async move {
            while self.now_ms() < at_ms {
                sys::realtime_at(at_ms).await?;
            }
            Ok(())
        })
    }
}

#[cfg(target_os = "linux")]
mod sys {
    use std::os::fd::OwnedFd;
    use std::time::Duration;

    use rustix::io::Errno;
    use rustix::time::{
        ClockId, Itimerspec, TimerfdClockId, TimerfdFlags, TimerfdTimerFlags, Timespec,
        clock_gettime, timerfd_create, timerfd_settime,
    };
    use tokio::io::Interest;
    use tokio::io::unix::AsyncFd;

    use crate::error::DaemonError;

    pub(super) fn boottime() -> Duration {
        let now = clock_gettime(ClockId::Boottime);
        Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
    }

    enum Fired {
        Expired,
        ClockSet,
    }

    fn timespec(secs: i64, nanos: u32) -> Timespec {
        Timespec {
            tv_sec: secs,
            tv_nsec: nanos.into(),
        }
    }

    fn arm(
        clock: TimerfdClockId,
        flags: TimerfdTimerFlags,
        value: Timespec,
    ) -> Result<OwnedFd, DaemonError> {
        let fd: OwnedFd = timerfd_create(clock, TimerfdFlags::NONBLOCK | TimerfdFlags::CLOEXEC)
            .map_err(std::io::Error::from)?;
        timerfd_settime(
            &fd,
            flags,
            &Itimerspec {
                it_interval: timespec(0, 0),
                it_value: value,
            },
        )
        .map_err(std::io::Error::from)?;
        Ok(fd)
    }

    async fn wait(fd: OwnedFd) -> Result<Fired, DaemonError> {
        // The fd is an owned timerfd moved in, so tokio's I/O-safety concern does not apply; unsafe is forbidden.
        #[allow(deprecated)]
        let fd = AsyncFd::with_interest(fd, Interest::READABLE)?;
        loop {
            let mut ready = fd.readable().await?;
            let mut expirations = [0u8; 8];
            match ready.try_io(|inner| {
                rustix::io::read(inner.get_ref(), &mut expirations[..])
                    .map_err(std::io::Error::from)
            }) {
                Ok(Ok(_)) => return Ok(Fired::Expired),
                Ok(Err(error)) if error.raw_os_error() == Some(Errno::CANCELED.raw_os_error()) => {
                    return Ok(Fired::ClockSet);
                }
                Ok(Err(error)) => return Err(error.into()),
                Err(_would_block) => continue,
            }
        }
    }

    pub(super) struct Armed(OwnedFd);

    pub(super) fn arm_boottime(after: Duration) -> Result<Armed, DaemonError> {
        let value = timespec(after.as_secs() as i64, after.subsec_nanos());
        arm(TimerfdClockId::Boottime, TimerfdTimerFlags::empty(), value).map(Armed)
    }

    pub(super) async fn wait_boottime(armed: Armed) -> Result<(), DaemonError> {
        wait(armed.0).await.map(|_| ())
    }

    /// Returns on expiry or on a clock step; the caller re-checks wall time and re-arms.
    pub(super) async fn realtime_at(at_ms: i64) -> Result<(), DaemonError> {
        let value = timespec(
            at_ms.div_euclid(1000),
            (at_ms.rem_euclid(1000) * 1_000_000) as u32,
        );
        let fd = arm(
            TimerfdClockId::Realtime,
            TimerfdTimerFlags::ABSTIME | TimerfdTimerFlags::CANCEL_ON_SET,
            value,
        )?;
        match wait(fd).await? {
            Fired::Expired | Fired::ClockSet => Ok(()),
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod sys {
    use std::time::Duration;

    use crate::error::DaemonError;

    /// Without `CLOCK_BOOTTIME`: time since the first call, which may stop during suspend.
    pub(super) fn boottime() -> Duration {
        static FIRST: std::sync::LazyLock<std::time::Instant> =
            std::sync::LazyLock::new(std::time::Instant::now);
        FIRST.elapsed()
    }

    pub(super) enum Armed {}

    pub(super) fn arm_boottime(_after: Duration) -> Result<Armed, DaemonError> {
        Err(DaemonError::Unsupported(
            "CLOCK_BOOTTIME timers require Linux".into(),
        ))
    }

    pub(super) async fn wait_boottime(armed: Armed) -> Result<(), DaemonError> {
        match armed {}
    }

    pub(super) async fn realtime_at(_at_ms: i64) -> Result<(), DaemonError> {
        Err(DaemonError::Unsupported(
            "CLOCK_REALTIME timerfd requires Linux".into(),
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FakeNow {
    realtime_ms: i64,
    boottime: Duration,
}

/// Test clock: deadlines resolve only when the test advances, suspends, or steps the clock.
pub struct FakeBootClock {
    now: watch::Sender<FakeNow>,
    boot_id: Mutex<String>,
}

impl FakeBootClock {
    pub fn new(realtime_ms: i64) -> Self {
        let (now, _) = watch::channel(FakeNow {
            realtime_ms,
            boottime: Duration::ZERO,
        });
        Self {
            now,
            boot_id: Mutex::new("fake-boot-0".to_owned()),
        }
    }

    /// Both clocks move; a suspend is the same as far as BOOTTIME and REALTIME are concerned.
    pub fn advance(&self, by: Duration) {
        self.now.send_modify(|now| {
            now.realtime_ms += by.as_millis() as i64;
            now.boottime += by;
        });
    }

    /// Steps only wall-clock time, as `settimeofday` would.
    pub fn set_realtime(&self, realtime_ms: i64) {
        self.now.send_modify(|now| now.realtime_ms = realtime_ms);
    }

    pub fn reboot(&self, boot_id: impl Into<String>) {
        *self.boot_id.lock() = boot_id.into();
        self.now.send_modify(|now| now.boottime = Duration::ZERO);
    }

    async fn until(&self, done: impl Fn(&FakeNow) -> bool) -> Result<(), DaemonError> {
        let mut rx = self.now.subscribe();
        rx.wait_for(|now| done(now))
            .await
            .map(|_| ())
            .map_err(|_| DaemonError::Invalid("fake clock dropped".into()))
    }
}

impl BootClock for FakeBootClock {
    fn now_ms(&self) -> i64 {
        self.now.borrow().realtime_ms
    }

    fn boot_id(&self) -> String {
        self.boot_id.lock().clone()
    }

    fn boottime(&self) -> Duration {
        self.now.borrow().boottime
    }

    fn boottime_deadline(&self, after: Duration) -> Io<'_, Result<(), DaemonError>> {
        let start = self.now.borrow().boottime;
        Box::pin(self.until(move |now| now.boottime >= start + after || now.boottime < start))
    }

    fn realtime_deadline(&self, at_ms: i64) -> Io<'_, Result<(), DaemonError>> {
        Box::pin(self.until(move |now| now.realtime_ms >= at_ms))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fake_deadlines_fire_only_when_advanced() {
        let clock = FakeBootClock::new(1_000);
        let boot = clock.boottime_deadline(Duration::from_secs(5));
        let wall = clock.realtime_deadline(2_000);
        tokio::pin!(boot, wall);
        assert!(futures_poll(&mut boot).is_none());
        clock.set_realtime(2_000);
        assert!(futures_poll(&mut wall).is_some());
        assert!(
            futures_poll(&mut boot).is_none(),
            "a wall step is not boottime"
        );
        clock.advance(Duration::from_secs(5));
        assert!(futures_poll(&mut boot).is_some());
    }

    fn futures_poll<F: std::future::Future + Unpin>(future: &mut F) -> Option<F::Output> {
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        match std::pin::Pin::new(future).poll(&mut cx) {
            std::task::Poll::Ready(output) => Some(output),
            std::task::Poll::Pending => None,
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn boottime_deadline_counts_from_creation_not_first_poll() {
        let clock = SystemBootClock;
        let deadline = clock.boottime_deadline(Duration::from_millis(30));
        std::thread::sleep(Duration::from_millis(40));
        let started = std::time::Instant::now();
        deadline.await.expect("boottime timerfd");
        assert!(
            started.elapsed() < Duration::from_millis(25),
            "already expired before the first poll"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn system_timerfds_fire() {
        let clock = SystemBootClock;
        clock
            .boottime_deadline(Duration::from_millis(5))
            .await
            .expect("boottime timerfd");
        let at = clock.now_ms() + 5;
        clock.realtime_deadline(at).await.expect("realtime timerfd");
        assert!(clock.now_ms() >= at);
        assert!(!clock.boot_id().is_empty());
    }
}
