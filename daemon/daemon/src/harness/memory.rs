//! Host memory sampling for RAM-watermark hibernation.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MemoryError {
    #[error("read memory info: {0}")]
    Read(String),
    #[error("malformed memory info: {0}")]
    Malformed(String),
    #[error("host memory sampling is unsupported on this platform")]
    Unsupported,
}

pub trait MemorySampler: Send + Sync {
    /// Host RAM in use, as a percentage in `0.0..=100.0`.
    fn used_pct(&self) -> Result<f64, MemoryError>;
}

/// The host's sampler: `/proc/meminfo` on Linux, [`UnsupportedSampler`] elsewhere.
pub fn default_sampler() -> Arc<dyn MemorySampler> {
    if cfg!(target_os = "linux") {
        Arc::new(ProcMeminfo)
    } else {
        Arc::new(UnsupportedSampler)
    }
}

/// Always [`MemoryError::Unsupported`], so watermark eviction stays off while idle eviction runs.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnsupportedSampler;

impl MemorySampler for UnsupportedSampler {
    fn used_pct(&self) -> Result<f64, MemoryError> {
        Err(MemoryError::Unsupported)
    }
}

/// Linux `/proc/meminfo`: used = 1 - MemAvailable / MemTotal.
#[derive(Debug, Default, Clone, Copy)]
pub struct ProcMeminfo;

impl MemorySampler for ProcMeminfo {
    fn used_pct(&self) -> Result<f64, MemoryError> {
        let text = std::fs::read_to_string("/proc/meminfo")
            .map_err(|err| MemoryError::Read(err.to_string()))?;
        parse_meminfo_used_pct(&text)
    }
}

pub fn parse_meminfo_used_pct(text: &str) -> Result<f64, MemoryError> {
    let total = meminfo_kib(text, "MemTotal")?;
    let available = meminfo_kib(text, "MemAvailable")?;
    if total == 0 {
        return Err(MemoryError::Malformed("MemTotal is zero".into()));
    }
    if available > total {
        return Err(MemoryError::Malformed(
            "MemAvailable exceeds MemTotal".into(),
        ));
    }
    Ok((1.0 - available as f64 / total as f64) * 100.0)
}

fn meminfo_kib(text: &str, field: &str) -> Result<u64, MemoryError> {
    let value = text
        .lines()
        .find_map(|line| {
            let (name, rest) = line.split_once(':')?;
            (name.trim() == field).then_some(rest)
        })
        .ok_or_else(|| MemoryError::Malformed(format!("missing {field}")))?;
    let mut parts = value.split_whitespace();
    let number = parts
        .next()
        .and_then(|n| n.parse::<u64>().ok())
        .ok_or_else(|| MemoryError::Malformed(format!("{field} is not a number")))?;
    match parts.next() {
        Some("kB") | None => Ok(number),
        Some(unit) => Err(MemoryError::Malformed(format!(
            "{field} has unexpected unit {unit}"
        ))),
    }
}

/// Settable sampler for tests and simulations.
#[derive(Debug)]
pub struct FakeSampler {
    bits: AtomicU64,
}

impl FakeSampler {
    pub fn new(used_pct: f64) -> Self {
        Self {
            bits: AtomicU64::new(used_pct.to_bits()),
        }
    }

    pub fn set(&self, used_pct: f64) {
        self.bits.store(used_pct.to_bits(), Ordering::SeqCst);
    }
}

impl MemorySampler for FakeSampler {
    fn used_pct(&self) -> Result<f64, MemoryError> {
        Ok(f64::from_bits(self.bits.load(Ordering::SeqCst)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "MemTotal:       16000000 kB\nMemFree:         1000000 kB\nMemAvailable:    4000000 kB\nBuffers:          100000 kB\n";

    #[test]
    fn parses_used_pct_from_mem_available() {
        let pct = parse_meminfo_used_pct(SAMPLE).unwrap();
        assert!((pct - 75.0).abs() < 1e-9, "{pct}");
    }

    #[test]
    fn ignores_mem_free_and_field_order() {
        let text = "MemAvailable: 8 kB\nMemFree: 1 kB\nMemTotal: 10 kB\n";
        assert!((parse_meminfo_used_pct(text).unwrap() - 20.0).abs() < 1e-9);
    }

    #[test]
    fn rejects_malformed_input() {
        for text in [
            "",
            "MemTotal: 100 kB\n",
            "MemAvailable: 10 kB\n",
            "MemTotal: lots kB\nMemAvailable: 10 kB\n",
            "MemTotal: 0 kB\nMemAvailable: 0 kB\n",
            "MemTotal: 10 kB\nMemAvailable: 20 kB\n",
            "MemTotal: 10 MB\nMemAvailable: 5 kB\n",
            "MemTotal 10 kB\nMemAvailable: 5 kB\n",
        ] {
            assert!(
                matches!(parse_meminfo_used_pct(text), Err(MemoryError::Malformed(_))),
                "accepted {text:?}"
            );
        }
    }

    #[test]
    fn fake_sampler_is_settable() {
        let sampler = FakeSampler::new(10.0);
        assert_eq!(sampler.used_pct(), Ok(10.0));
        sampler.set(80.5);
        assert_eq!(sampler.used_pct(), Ok(80.5));
    }

    #[test]
    fn unsupported_sampler_reports_typed_error() {
        assert_eq!(UnsupportedSampler.used_pct(), Err(MemoryError::Unsupported));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn default_sampler_reads_host_on_linux() {
        for pct in [
            ProcMeminfo.used_pct().unwrap(),
            default_sampler().used_pct().unwrap(),
        ] {
            assert!((0.0..=100.0).contains(&pct), "{pct}");
        }
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn default_sampler_is_unsupported_off_linux() {
        assert_eq!(default_sampler().used_pct(), Err(MemoryError::Unsupported));
    }
}
