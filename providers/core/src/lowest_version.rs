//! The oldest version of each provider's program that Akort works with, in one place. OpenCode's is still in its own crate.

/// The first that names a message on its result in every order, also one it took into a turn of its own.
pub const CLAUDE_CODE: &str = "2.1.265";

/// Whether `version` is `lowest` or newer. One that nobody can read is not.
pub fn reached(version: &str, lowest: &str) -> bool {
    let numbers = |version: &str| -> Option<Vec<u64>> {
        let release = version.split(['-', '+']).next()?;
        release.split('.').map(|part| part.parse().ok()).collect()
    };
    numbers(version) >= numbers(lowest)
}
