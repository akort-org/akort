//! `~/.config/akort/jobs.conf`: one `key = value` per line, `#` starts a comment.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(test)]
mod tests;

pub(crate) const GIB: u64 = 1 << 30;
pub(crate) const MAX_MEM: u64 = 15 * GIB;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Memory of a job that states none.
    pub mem: u64,
    /// The most a job may ask for.
    pub max_mem: u64,
    /// For akort-run: how long a job behind a pipe waits before it gives up with code 75.
    pub pipe_wait: Duration,
    /// The keys that the file set, even to the value they have anyway.
    pub from_file: Vec<&'static str>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mem: 9 * GIB,
            max_mem: MAX_MEM,
            pipe_wait: Duration::from_secs(24 * 60),
            from_file: Vec::new(),
        }
    }
}

impl Config {
    pub fn default_path() -> Result<PathBuf, String> {
        std::env::home_dir()
            .filter(|home| home.is_absolute())
            .map(|home| home.join(".config/akort/jobs.conf"))
            .ok_or_else(|| "this user has no home folder".to_owned())
    }

    /// A missing file means the defaults; a wrong line is an error.
    pub fn load(path: &Path) -> Result<Self, String> {
        let parsed = match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error.to_string()),
        };
        parsed.map_err(|detail| format!("{}: {detail}", path.display()))
    }

    fn parse(text: &str) -> Result<Self, String> {
        let mut config = Self::default();
        for (index, line) in text.lines().enumerate() {
            let line = line.split('#').next().unwrap_or_default().trim();
            if !line.is_empty() {
                config
                    .set(line)
                    .map_err(|detail| format!("line {}: {detail}", index + 1))?;
            }
        }
        config
            .memory_for(None)
            .map_err(|detail| format!("mem: {detail}"))?;
        Ok(config)
    }

    fn set(&mut self, line: &str) -> Result<(), String> {
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| format!("{line:?} is not `key = value`"))?;
        let value = value.trim();
        let key = match key.trim() {
            "mem" => {
                self.mem = parse_size(value)?;
                "mem"
            }
            "max_mem" => {
                self.max_mem = parse_size(value)?;
                "max_mem"
            }
            "pipe_wait" => {
                self.pipe_wait = parse_duration(value)?;
                "pipe_wait"
            }
            key => return Err(format!("unknown key {key:?}")),
        };
        self.from_file.push(key);
        Ok(())
    }

    /// The memory of a job that asks for `asked`.
    pub fn memory_for(&self, asked: Option<u64>) -> Result<u64, String> {
        let mem = asked.unwrap_or(self.mem);
        if mem > self.max_mem {
            let (mem, max) = (gb(mem), gb(self.max_mem));
            return Err(format!(
                "{mem} GB is above the limit of {max} GB for one job"
            ));
        }
        Ok(mem)
    }
}

fn parse_unit(text: &str, units: &[(&str, u64)]) -> Option<u64> {
    units.iter().find_map(|(unit, factor)| {
        let count: u64 = text.strip_suffix(unit)?.parse().ok()?;
        count.checked_mul(*factor).filter(|value| *value > 0)
    })
}

/// `9G` or `512M`, in units of 1024.
pub fn parse_size(text: &str) -> Result<u64, String> {
    parse_unit(text, &[("G", GIB), ("M", 1 << 20)])
        .ok_or_else(|| format!("{text:?} is not a size like 9G or 512M"))
}

/// A longer time is surely a mistake, and adding a huge one to a clock panics.
const MAX_HOURS: u64 = 30 * 24;

/// `90s`, `10m` or `2h`.
pub fn parse_duration(text: &str) -> Result<Duration, String> {
    let seconds = parse_unit(text, &[("s", 1), ("m", 60), ("h", 3600)])
        .ok_or_else(|| format!("{text:?} is not a time like 90s, 10m or 2h"))?;
    if seconds > MAX_HOURS * 3600 {
        return Err(format!("{text} is above the longest time, {MAX_HOURS}h"));
    }
    Ok(Duration::from_secs(seconds))
}

/// `9` or `7.7`, without the unit.
pub fn gb(bytes: u64) -> String {
    let text = format!("{:.1}", bytes as f64 / GIB as f64);
    text.strip_suffix(".0").map(str::to_owned).unwrap_or(text)
}
