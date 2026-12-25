// SPDX-License-Identifier: AGPL-3.0-only
//! The folders of the user's own CLIs, which no isolated account home may touch.

use std::path::{Path, PathBuf};

use super::accounts::env_user_home;

/// Path components under a user home; constant, so it holds even for a provider that is not registered.
pub const LIVE_CLI_DIRS: &[&[&str]] = &[
    &[".claude"],
    &[".codex"],
    &[".gemini"],
    &[".antigravity"],
    &[".config", "antigravity"],
    &[".t3", "userdata", "providers"],
    &[".local", "share", "opencode"],
    &[".config", "opencode"],
];

/// Every live CLI home under the process's own user home and under each of `extra_user_homes`.
pub(super) fn live_cli_homes(extra_user_homes: &[&Path]) -> Vec<PathBuf> {
    let env_home = env_user_home();
    let mut lives = Vec::new();
    for user_home in env_home
        .as_deref()
        .into_iter()
        .chain(extra_user_homes.iter().copied())
    {
        for dir in LIVE_CLI_DIRS {
            let mut live = user_home.to_path_buf();
            live.extend(*dir);
            if !lives.contains(&live) {
                lives.push(live);
            }
        }
    }
    lives
}

#[cfg(all(test, unix))]
mod tests {
    use std::sync::Arc;

    use super::super::accounts::test_support::{Dir, Shown};
    use super::super::accounts::{AccountError, AccountPool, verify_isolated_cli_home};
    use super::*;

    const CHILD_HOME: &str = "AKORT_TEST_LIVE_HOMES_CHILD";
    const CHILD_DONE: &str = "child checked every entry";

    fn under(user_home: &Path, dir: &[&str]) -> PathBuf {
        dir.iter()
            .fold(user_home.to_path_buf(), |path, part| path.join(part))
    }

    fn assert_every_entry_is_refused(user_home: &Path, given: Option<&Path>) {
        let extra = given.as_slice();
        let isolated = user_home.join("isolated");
        std::fs::create_dir_all(&isolated).unwrap();
        for dir in LIVE_CLI_DIRS {
            let live = under(user_home, dir);
            for depth in 0..dir.len() {
                let above = under(user_home, &dir[..depth]);
                let refused = verify_isolated_cli_home(&above, extra);
                assert!(
                    refused.is_err_and(|reason| reason.contains("overlaps the live CLI home")),
                    "{above:?} above the absent {live:?}"
                );
            }
            let state = live.join("state");
            std::fs::create_dir_all(&state).unwrap();
            let pool = AccountPool::new(&state, given, Arc::new(Shown::default())).unwrap();
            assert!(
                matches!(
                    pool.prepare_local_home("claude", "a1"),
                    Err(AccountError::LiveHome { .. })
                ),
                "an account home under {live:?}"
            );
            for home in [&live, &live.join("not-yet")] {
                assert!(verify_isolated_cli_home(home, extra).is_err(), "{home:?}");
            }

            verify_isolated_cli_home(&isolated, extra).unwrap();
            std::fs::remove_dir_all(&live).unwrap();
            std::os::unix::fs::symlink(isolated.join("inner"), &live).unwrap();
            assert!(
                verify_isolated_cli_home(&isolated, extra).is_err(),
                "{live:?} links into the isolated home"
            );
            std::fs::remove_file(&live).unwrap();
        }
    }

    #[test]
    fn live_entries_are_the_reviewed_deny_list() {
        let shown: Vec<String> = LIVE_CLI_DIRS.iter().map(|dir| dir.join("/")).collect();
        assert_eq!(
            shown,
            [
                ".claude",
                ".codex",
                ".gemini",
                ".antigravity",
                ".config/antigravity",
                ".t3/userdata/providers",
                ".local/share/opencode",
                ".config/opencode",
            ]
        );
    }

    #[test]
    fn live_entries_refuse_a_home_under_the_given_user_home() {
        let dir = Dir::new();
        let user_home = dir.0.join("home");
        assert_every_entry_is_refused(&user_home, Some(&user_home));
    }

    /// Runs `test` again in a child with a temp HOME, so the real one is not involved; the child gets that HOME back.
    fn in_child_with_temp_home(test: &str) -> Option<PathBuf> {
        if let Some(user_home) = std::env::var_os(CHILD_HOME) {
            let user_home = PathBuf::from(user_home);
            assert_eq!(env_user_home().as_deref(), Some(user_home.as_path()));
            return Some(user_home);
        }
        let dir = Dir::new();
        let user_home = dir.0.join("home");
        let test = format!("routing::live_homes::tests::{test}");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &test, "--nocapture"])
            .env("HOME", &user_home)
            .env(CHILD_HOME, &user_home)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains(CHILD_DONE),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        None
    }

    #[test]
    fn live_entries_refuse_a_home_under_the_env_home_without_a_given_one() {
        let test = "live_entries_refuse_a_home_under_the_env_home_without_a_given_one";
        if let Some(user_home) = in_child_with_temp_home(test) {
            assert_every_entry_is_refused(&user_home, None);
            println!("{CHILD_DONE}");
        }
    }

    #[test]
    fn live_entries_refuse_a_home_under_either_of_two_user_homes() {
        let test = "live_entries_refuse_a_home_under_either_of_two_user_homes";
        if let Some(env_home) = in_child_with_temp_home(test) {
            let given = env_home.with_file_name("given");
            for user_home in [&env_home, &given] {
                assert_every_entry_is_refused(user_home, Some(&given));
            }
            println!("{CHILD_DONE}");
        }
    }
}
