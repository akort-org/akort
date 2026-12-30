//! SemVer 2.0.0 parsing and precedence, matching `akort_daemon_updater::updater::manifest::SemVer`.

use std::cmp::Ordering;

#[derive(Debug, Clone)]
pub struct SemVer {
    core: (u64, u64, u64),
    pre: Vec<PreIdent>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PreIdent {
    Numeric(u64),
    AlphaNum(String),
}

fn ident_ok(seg: &str) -> bool {
    !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn core_number(seg: &str) -> Option<u64> {
    let valid = !seg.is_empty()
        && seg.bytes().all(|b| b.is_ascii_digit())
        && !(seg.len() > 1 && seg.starts_with('0'));
    valid.then(|| seg.parse().ok()).flatten()
}

impl SemVer {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let invalid = || format!("invalid semantic version: {raw:?}");
        if raw.is_empty() || raw.len() > 128 || raw.contains("..") {
            return Err(invalid());
        }
        let (without_build, build) = match raw.split_once('+') {
            Some((left, right)) => (left, Some(right)),
            None => (raw, None),
        };
        if build.is_some_and(|b| !b.split('.').all(ident_ok)) {
            return Err(invalid());
        }
        let (core, pre_raw) = match without_build.split_once('-') {
            Some((left, right)) => (left, Some(right)),
            None => (without_build, None),
        };
        let nums: Vec<u64> = core
            .split('.')
            .map(core_number)
            .collect::<Option<_>>()
            .ok_or_else(invalid)?;
        let [major, minor, patch] = nums[..] else {
            return Err(invalid());
        };
        let mut pre = Vec::new();
        if let Some(pre_raw) = pre_raw {
            for seg in pre_raw.split('.') {
                if !ident_ok(seg) {
                    return Err(invalid());
                }
                if seg.bytes().all(|b| b.is_ascii_digit()) {
                    pre.push(PreIdent::Numeric(core_number(seg).ok_or_else(invalid)?));
                } else {
                    pre.push(PreIdent::AlphaNum(seg.to_owned()));
                }
            }
        }
        Ok(Self {
            core: (major, minor, patch),
            pre,
        })
    }
}

impl Ord for PreIdent {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Numeric(a), Self::Numeric(b)) => a.cmp(b),
            (Self::Numeric(_), Self::AlphaNum(_)) => Ordering::Less,
            (Self::AlphaNum(_), Self::Numeric(_)) => Ordering::Greater,
            (Self::AlphaNum(a), Self::AlphaNum(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreIdent {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        self.core
            .cmp(&other.core)
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for SemVer {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for SemVer {}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(raw: &str) -> SemVer {
        SemVer::parse(raw).unwrap()
    }

    #[test]
    fn precedence_matches_the_spec() {
        let ordered = [
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-alpha.beta",
            "1.0.0-beta",
            "1.0.0-beta.2",
            "1.0.0-beta.11",
            "1.0.0-rc.1",
            "1.0.0",
            "1.0.1",
            "1.1.0",
            "2.0.0",
            "10.0.0",
        ];
        for pair in ordered.windows(2) {
            assert!(v(pair[0]) < v(pair[1]), "{} < {}", pair[0], pair[1]);
        }
        assert_eq!(v("1.0.0+build.1"), v("1.0.0+build.2"));
    }

    #[test]
    fn rejects_malformed_versions() {
        for bad in [
            "",
            "1",
            "1.0",
            "1.0.0.0",
            "01.0.0",
            "1.0.0-01",
            "1.0.0-alpha.01",
            "1.0.0-",
            "1.0.0+",
            "1.0.0-a..b",
            "v1.0.0",
            "1.0.0-al_pha",
            "1.0.0/../x",
            "-1.0.0",
        ] {
            assert!(SemVer::parse(bad).is_err(), "accepted {bad:?}");
        }
        assert!(SemVer::parse("1.0.0-0a").is_ok());
        assert!(SemVer::parse(&"1".repeat(129)).is_err());
    }
}
