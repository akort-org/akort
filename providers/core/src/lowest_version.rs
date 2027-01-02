//! The oldest version of each provider's program that Akort works with.

/// The first that names a message on its result in every order, also one it took into a turn of its own.
pub const CLAUDE_CODE: &str = "2.1.265";
/// The first that offers Akort's tools when tools are allowed by name.
pub const OPENCODE: &str = "2.3.0";
/// The first that knows every setting that keeps it from working past Akort. An older one does not start with them.
pub const CODEX: &str = "0.145.0";

/// The `2.6.7` that a version starts with. Nothing else of it is ever shown, as a program could send a secret there.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version([u32; 3]);

impl Version {
    pub fn read(text: &str) -> Option<Self> {
        let (major, rest) = text.split_once('.')?;
        let (minor, rest) = rest.split_once('.')?;
        let end = rest.find(|c: char| !c.is_ascii_digit());
        let number = |group: &str| {
            let plain = (1..=5).contains(&group.len()) && group.bytes().all(|b| b.is_ascii_digit());
            group.parse::<u32>().ok().filter(|_| plain)
        };
        let patch = &rest[..end.unwrap_or(rest.len())];
        Some(Self([number(major)?, number(minor)?, number(patch)?]))
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self([major, minor, patch]) = self;
        write!(f, "{major}.{minor}.{patch}")
    }
}

/// Whether `version` is `lowest` or newer. If either cannot be read, it is not.
pub fn reached(version: &str, lowest: &str) -> bool {
    Version::read(lowest).is_some_and(|lowest| Version::read(version) >= Some(lowest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_version_that_cannot_be_read_is_never_reached_and_never_reaches() {
        for lowest in [CLAUDE_CODE, OPENCODE, CODEX] {
            assert!(reached(lowest, lowest), "{lowest}");
            assert!(!reached("new", lowest), "{lowest}");
        }
        assert!(!reached("2.1.265", "new"));
        assert!(!reached("new", "new"));
    }
}
