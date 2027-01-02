//! What akort-run tells its caller, always on stderr: stdout belongs to the command.

use std::io::{self, Write};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

const REPEAT: Duration = Duration::from_secs(2 * 60);

/// Long enough for a thread to start on a busy computer, so that lines keep their order.
pub(super) const AT_ONCE: Duration = Duration::from_millis(200);
/// For the last line, once the place is free.
pub(super) const AT_THE_END: Duration = Duration::from_secs(1);

/// Stderr for whole lines, each waited for at most this long. Only a thread can hang on a pipe that nobody reads.
pub(super) struct Line(pub Duration);

impl Write for Line {
    fn write(&mut self, line: &[u8]) -> io::Result<usize> {
        static TURN: Mutex<()> = Mutex::new(());
        let (is_last, text) = (self.0 == AT_THE_END, line.to_vec());
        let (done, wait) = mpsc::channel::<()>();
        let _no_thread_no_line = std::thread::Builder::new().spawn(move || {
            let _after_the_turn = done;
            // While an earlier line hangs, only the last one waits for its turn; any other is dropped.
            let turn = TURN.try_lock().ok();
            let turn = turn.or_else(|| is_last.then(|| TURN.lock().ok())?);
            turn.map(|_turn| io::stderr().write_all(&text))
        });
        let _written_dropped_or_stuck = wait.recv_timeout(self.0);
        Ok(line.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) fn say(text: &str) {
    say_within(AT_ONCE, text);
}

pub(super) fn say_within(limit: Duration, text: &str) {
    let _never_fails = Line(limit).write(format!("akort-run: {text}\n").as_bytes());
}

/// Says something at once, when `key` changes, and every 2 minutes.
pub(super) struct News<K>(pub Option<(K, Instant)>);

impl<K: PartialEq> News<K> {
    pub fn tell(&mut self, key: K, text: impl FnOnce() -> String) {
        let is_known = |(last, at): &(K, Instant)| *last == key && at.elapsed() < REPEAT;
        if !self.0.as_ref().is_some_and(is_known) {
            say(&text());
            self.0 = Some((key, Instant::now()));
        }
    }
}

/// `45s`, `6m` or `1h 5m`.
pub(super) fn time(time: Duration) -> String {
    let (seconds, minutes) = (time.as_secs(), time.as_secs() / 60);
    match (minutes, minutes % 60) {
        (0, _) => format!("{seconds}s"),
        (..60, _) => format!("{minutes}m"),
        (_, 0) => format!("{}h", minutes / 60),
        (_, rest) => format!("{}h {rest}m", minutes / 60),
    }
}

/// `1st`, `2nd`, `11th`.
pub(super) fn nth(number: usize) -> String {
    let end = match (number % 10, number % 100) {
        (_, 11..=13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{number}{end}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_and_places_read_well() {
        let times = [5, 90, 3600, 3900].map(|seconds| time(Duration::from_secs(seconds)));
        assert_eq!(times, ["5s", "1m", "1h", "1h 5m"]);
        let places = [1, 2, 3, 4, 11, 12, 21].map(nth);
        assert_eq!(places, ["1st", "2nd", "3rd", "4th", "11th", "12th", "21st"]);
    }
}
