// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::path::PathBuf;

use super::super::{clear_local_login_config, set_local_login_config};
use super::*;
use crate::routing::login_store::test_port::TestPort;
use crate::routing::provider_port::NoAccountProviders;

const SECRET: &str = "secret-value-never-passed";
const SECRET_VARS: [&str; 6] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "OPENAI_API_KEY",
    "GH_TOKEN",
    "SSH_AUTH_SOCK",
];

/// The made-up providers of the test port, and `more` with a second home variable.
fn catalog() -> ProviderCatalog {
    let mut entries = TestPort::plain().catalog().entries().to_vec();
    let mut more = entries[0].clone();
    (more.meta.harness_key, more.meta.account_key) = ("more", "more");
    more.home = HomeContract::Env("MORE_HOME");
    entries.push(more);
    let mut xdg = entries[0].clone();
    (xdg.meta.harness_key, xdg.meta.account_key) = ("xdg", "xdg");
    xdg.home = HomeContract::Xdg;
    entries.push(xdg);
    ProviderCatalog::new(entries).unwrap()
}

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        Self::named("akort-login")
    }

    fn named(prefix: &str) -> Self {
        let id = uuid::Uuid::now_v7().simple().to_string();
        let root = std::env::temp_dir().join(format!("{prefix}-{id}"));
        for path in ["state/login-home", "real home", "tools"] {
            std::fs::create_dir_all(root.join(path)).unwrap();
        }
        Self(root.canonicalize().unwrap())
    }

    fn state(&self) -> PathBuf {
        self.0.join("state")
    }

    fn home(&self) -> PathBuf {
        self.state().join("login-home")
    }

    fn tool(&self, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = self.0.join("tools").join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// A daemon environment full of secrets, with its own home, desktop and tools.
    fn daemon_env(&self) -> HashMap<String, OsString> {
        let path = format!("{}:/usr/bin:/bin", self.0.join("tools").display());
        let mut env: HashMap<String, OsString> = SECRET_VARS
            .iter()
            .map(|key| (*key).to_owned())
            .map(|key| (key, SECRET.into()))
            .collect();
        env.insert("PATH".into(), path.into());
        env.insert("HOME".into(), self.0.join("real home").into());
        env.insert("XDG_CONFIG_HOME".into(), "/it's/config".into());
        for name in ["TWO_HOME", "MORE_HOME"] {
            env.insert(name.into(), "/the/users/own/cli".into());
        }
        for key in LOGIN_DISPLAY_ENV {
            env.insert((*key).into(), format!("desktop-{key}").into());
        }
        env
    }

    fn try_login_env(
        &self,
        parent: &HashMap<String, OsString>,
        provider: &str,
        style: Option<LoginStyle>,
    ) -> Result<LoginEnv, AccountError> {
        let parent = |key: &str| parent.get(key).cloned();
        let (home, state) = (self.home(), self.state());
        login_env(&parent, &catalog(), provider, style, &home, &state)
    }

    fn login_env(&self, parent: &HashMap<String, OsString>, provider: &str) -> LoginEnv {
        self.try_login_env(parent, provider, Some(LoginStyle::OpensBrowser))
            .unwrap()
    }

    fn vars(&self, file: &str) -> HashMap<String, String> {
        let text = std::fs::read_to_string(self.0.join(file)).unwrap();
        text.lines()
            .filter_map(|line| line.split_once('='))
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn run(command: &LocalLoginCommand, env: LoginEnv, home: &Path) -> LocalLoginOutcome {
    let login = spawn_login(command, env, home, Duration::from_secs(15), None);
    tokio::time::timeout(Duration::from_secs(20), login)
        .await
        .unwrap()
}

#[tokio::test]
async fn p1_6_the_login_cli_sees_only_its_isolated_home_and_allowlisted_env() {
    let dir = Dir::new();
    let home = dir.home();
    let parent = dir.daemon_env();
    let env = dir.login_env(&parent, "two");
    let command = LocalLoginCommand {
        binary: "/bin/sh".into(),
        args: vec![
            "-c".into(),
            format!(
                r#"printf '%s\n' "$@" > argv; env > '{}'; exit 3"#,
                dir.0.join("cli.env").display()
            ),
            "sh".into(),
            "auth".into(),
            "login".into(),
        ],
    };
    let outcome = run(&command, env, &home).await;
    assert_eq!(outcome, LocalLoginOutcome::Failed { exit_code: Some(3) });
    assert_eq!(
        std::fs::read_to_string(home.join("argv")).unwrap(),
        "auth\nlogin\n"
    );
    let vars = dir.vars("cli.env");
    let shown = |path: PathBuf| path.to_str().unwrap().to_owned();
    assert_eq!(vars["HOME"], shown(home.clone()));
    assert_eq!(vars["TWO_HOME"], shown(home.clone()));
    assert_eq!(vars["XDG_CONFIG_HOME"], shown(home.join(".xdg/config")));
    for key in LOGIN_DISPLAY_ENV {
        assert_eq!(vars[*key], format!("desktop-{key}"));
    }
    let own = [
        "HOME",
        "TWO_HOME",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "XDG_CACHE_HOME",
        "PWD",
        "OLDPWD",
        "SHLVL",
        "_",
    ];
    let allowed = |key: &str| {
        LOGIN_ENV_ALLOWLIST.contains(&key)
            || LOGIN_DISPLAY_ENV.contains(&key)
            || own.contains(&key)
            || (cfg!(target_os = "linux") && key == "BROWSER")
    };
    let leaked: Vec<_> = vars.keys().filter(|key| !allowed(key)).collect();
    assert!(leaked.is_empty(), "the login CLI inherited {leaked:?}");
}

#[test]
fn an_override_decides_alone_and_without_one_the_provider_does() {
    let dir = Dir::new();
    let (port, home) = (TestPort::plain(), dir.home());
    let offered = || ["two", "held", "nobody"].map(|p| offers_login(&dir.state(), &catalog(), p));
    let command = |provider| {
        let config = login_config(&dir.state());
        login_command(config.as_ref(), &port, provider, &home)
    };
    let own = LocalLoginCommand {
        binary: "two-cli".into(),
        args: vec!["login".into(), home.to_str().unwrap().into()],
    };
    assert_eq!(offered(), [true, false, false]);
    assert_eq!(command("two"), Some(Ok(own)));
    assert_eq!(command("held"), None);
    let refused = login_command(None, &NoAccountProviders, "two", &home);
    assert!(matches!(refused, Some(Err(_))), "{refused:?}");

    let fake = LocalLoginCommand {
        binary: "fake".into(),
        args: Vec::new(),
    };
    let config = LocalLoginConfig {
        commands: [("held".to_owned(), fake.clone())].into(),
        timeout: Duration::from_secs(1),
    };
    set_local_login_config(&dir.state(), config);
    assert_eq!(offered(), [false, true, false]);
    assert_eq!(command("held"), Some(Ok(fake)));
    assert_eq!(command("two"), None);
    clear_local_login_config(&dir.state());
    assert_eq!(offered(), [true, false, false]);
}

#[tokio::test]
async fn an_overridden_login_gets_the_catalogs_home_variable_and_no_secret() {
    let dir = Dir::new();
    let seen = dir.0.join("cli.env");
    let fake = LocalLoginCommand {
        binary: dir.tool("fake-cli", &format!("env > '{}'", seen.display())),
        args: Vec::new(),
    };
    let commands = ["two", "held"].map(|provider| (provider.to_owned(), fake.clone()));
    let config = LocalLoginConfig {
        commands: commands.into(),
        timeout: Duration::from_secs(1),
    };
    set_local_login_config(&dir.state(), config);
    let (parent, home) = (dir.daemon_env(), dir.home());
    for (provider, own_home) in [("two", home.to_str()), ("held", None)] {
        let config = login_config(&dir.state());
        let command = login_command(config.as_ref(), &NoAccountProviders, provider, &home);
        let env = dir.login_env(&parent, provider);
        let outcome = run(&command.unwrap().unwrap(), env, &home).await;
        assert_eq!(outcome, LocalLoginOutcome::Succeeded);
        let vars = dir.vars("cli.env");
        assert_eq!(vars.get("TWO_HOME").map(String::as_str), own_home);
        assert!(!vars.contains_key("MORE_HOME"));
        assert_eq!(vars["HOME"], home.to_str().unwrap());
        for key in LOGIN_DISPLAY_ENV {
            assert_eq!(vars[*key], format!("desktop-{key}"));
        }
        assert!(SECRET_VARS.iter().all(|key| !vars.contains_key(*key)));
        assert!(vars.values().all(|value| value != SECRET));
    }
    clear_local_login_config(&dir.state());
}

#[test]
fn an_unknown_provider_gets_no_login_environment() {
    let dir = Dir::new();
    let refused = dir.try_login_env(&dir.daemon_env(), "nobody", None);
    assert!(matches!(
        refused,
        Err(AccountError::Invalid {
            field: "provider",
            ..
        })
    ));
    assert!(!dir.state().join("login-browser").exists());
}

#[test]
fn a_pasted_code_sign_in_gets_no_desktop_and_no_browser() {
    let dir = Dir::new();
    let mut parent = dir.daemon_env();
    parent.insert("BROWSER".into(), "firefox".into());
    let env = |style| -> HashMap<_, _> {
        let env = dir.try_login_env(&parent, "two", style).unwrap();
        env.into_iter().collect()
    };
    let pastes = env(Some(LoginStyle::PasteCode { url_hosts: &[] }));
    assert_eq!(pastes["BROWSER"], "false");
    assert!(
        LOGIN_DISPLAY_ENV
            .iter()
            .all(|key| !pastes.contains_key(key))
    );
    assert!(!dir.state().join("login-browser").exists());

    let opens = env(Some(LoginStyle::OpensBrowser));
    assert_eq!(opens, env(None), "an unknown style may need a browser");
    for key in LOGIN_DISPLAY_ENV {
        assert_eq!(opens[key], *format!("desktop-{key}"));
    }
    let launcher = dir.state().join("login-browser/open-url").into_os_string();
    let expected = cfg!(target_os = "linux").then_some(&launcher);
    assert_eq!(opens.get("BROWSER"), expected);
    let rest = |mut env: HashMap<&'static str, OsString>| {
        env.retain(|key, _| *key != "BROWSER" && !LOGIN_DISPLAY_ENV.contains(key));
        env
    };
    assert_eq!(rest(pastes), rest(opens));
}

#[cfg(target_os = "linux")]
mod browser {
    use std::os::unix::fs::PermissionsExt;

    use super::super::super::browser_launcher;
    use super::*;

    const URL: &str = "https://login.test/authorize?a=1&b=2;c=$(id)&d='x y'&e=*";
    const LOG_CALL: &str = r#"
out=$(dirname "$0")/../$(basename "$0")
env > "$out.env"
printf '%s\n' "$#" "$@" > "$out.args"
read -r _ _ _ _ _ session _ < /proc/$$/stat
[ "$session" = "$$" ] && echo own > "$out.session"
exit 0"#;

    fn launcher(dir: &Dir, parent: &HashMap<String, OsString>) -> Option<OsString> {
        dir.login_env(parent, "two")
            .into_iter()
            .find_map(|(key, value)| (key == "BROWSER").then_some(value))
    }

    fn open(dir: &Dir, parent: &HashMap<String, OsString>, url: &str) -> Option<i32> {
        std::process::Command::new("timeout")
            .args(["10"])
            .arg(launcher(dir, parent).unwrap())
            .arg(url)
            .env_clear()
            .env("PATH", &parent["PATH"])
            .status()
            .unwrap()
            .code()
    }

    fn args(dir: &Dir, tool: &str) -> Vec<String> {
        let text = std::fs::read_to_string(dir.0.join(format!("{tool}.args"))).unwrap();
        text.lines().map(str::to_owned).collect()
    }

    #[tokio::test]
    async fn the_cli_opens_the_exact_url_in_the_users_own_browser() {
        let dir = Dir::new();
        dir.tool("xdg-open", LOG_CALL);
        let seen = dir.0.join("cli.env");
        let body = format!("env > '{}'\n\"$BROWSER\" \"$1\"", seen.display());
        let command = LocalLoginCommand {
            binary: dir.tool("fake-cli", &body),
            args: vec![URL.into()],
        };
        let parent = dir.daemon_env();
        let home = dir.home();
        make_login_dirs(&home, &[]).unwrap();
        let env = dir.login_env(&parent, "two");
        let outcome = run(&command, env, &home).await;
        assert_eq!(outcome, LocalLoginOutcome::Succeeded);

        assert_eq!(args(&dir, "xdg-open"), ["1", URL]);
        let browser = dir.vars("xdg-open.env");
        assert_eq!(browser["HOME"], dir.0.join("real home").to_str().unwrap());
        assert_eq!(browser["XDG_CONFIG_HOME"], "/it's/config");
        assert_eq!(browser["DISPLAY"], "desktop-DISPLAY");
        for unset in ["XDG_DATA_HOME", "TWO_HOME", "MORE_HOME", "BROWSER"] {
            assert!(!browser.contains_key(unset), "{unset}");
        }
        assert!(
            dir.0.join("xdg-open.session").exists(),
            "the browser outlives the login's process group"
        );
        let cli = dir.vars("cli.env");
        assert_eq!(cli["HOME"], home.to_str().unwrap());
        for vars in [&cli, &browser] {
            assert!(SECRET_VARS.iter().all(|key| !vars.contains_key(*key)));
            assert!(vars.values().all(|value| value != SECRET));
        }
    }

    #[test]
    fn a_home_variable_that_is_no_shell_name_gets_no_launcher() {
        let dir = Dir::new();
        let mut parent = dir.daemon_env();
        parent.insert("BROWSER".into(), "firefox".into());
        let parent = |key: &str| parent.get(key).cloned();
        for name in ["", "1HOME", "A B", "A;touch x", "A\nB", "HOMÉ"] {
            let mut entries = catalog().entries().to_vec();
            entries[0].home = HomeContract::Env(name);
            let catalog = ProviderCatalog::new(entries).unwrap();
            let browser = browser_launcher::browser(&parent, &catalog, &dir.state());
            assert_eq!(browser, Some("firefox".into()), "{name:?}");
        }
        assert!(!dir.state().join("login-browser").exists());
    }

    #[test]
    fn the_launcher_is_private_and_outside_the_account_home() {
        let dir = Dir::new();
        let path = PathBuf::from(launcher(&dir, &dir.daemon_env()).unwrap());
        assert_eq!(path, dir.state().join("login-browser/open-url"));
        for level in [path.as_path(), path.parent().unwrap()] {
            let mode = std::fs::symlink_metadata(level)
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700, "{}", level.display());
        }
        assert!(!std::fs::read_to_string(&path).unwrap().contains(SECRET));
        let left = std::fs::read_dir(path.parent().unwrap()).unwrap().count();
        assert_eq!(left, 1, "no staged script is left behind");
    }

    #[test]
    fn the_users_browser_comes_first_and_only_a_web_address_opens() {
        for (choice, tool, expected) in [
            ("mine", "mine", vec!["1", URL]),
            ("absent:mine --new-tab", "mine", vec!["2", "--new-tab", URL]),
            ("mine --app=%s -x", "mine", vec!["2", "--app=", "-x"]),
            ("absent:", "xdg-open", vec!["1", URL]),
        ] {
            let dir = Dir::new();
            dir.tool("mine", LOG_CALL);
            dir.tool("xdg-open", LOG_CALL);
            let mut parent = dir.daemon_env();
            parent.insert("BROWSER".into(), choice.into());
            assert_eq!(open(&dir, &parent, URL), Some(0), "{choice}");
            let placed = format!("--app={URL}");
            let expected: Vec<&str> = expected
                .into_iter()
                .map(|arg| if arg == "--app=" { &placed } else { arg })
                .collect();
            assert_eq!(args(&dir, tool), expected, "{choice}");
        }
        let dir = Dir::new();
        dir.tool("xdg-open", LOG_CALL);
        for refused in ["", "--help", "file:///etc/passwd"] {
            assert_eq!(open(&dir, &dir.daemon_env(), refused), Some(2));
        }
        assert!(!dir.0.join("xdg-open.args").exists());
    }

    #[test]
    fn without_a_launcher_the_users_own_browser_is_passed() {
        let spaced = Dir::named("akort login");
        let mut parent = spaced.daemon_env();
        assert_eq!(launcher(&spaced, &parent), None);
        parent.insert("BROWSER".into(), "firefox".into());
        assert_eq!(launcher(&spaced, &parent), Some("firefox".into()));

        let linked = Dir::new();
        std::os::unix::fs::symlink(&linked.0, linked.state().join("login-browser")).unwrap();
        assert_eq!(launcher(&linked, &parent), Some("firefox".into()));
        assert!(!linked.0.join("open-url").exists());
        parent.remove("HOME");
        assert_eq!(launcher(&Dir::new(), &parent), Some("firefox".into()));
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn p1_6_a_timed_out_login_kills_its_whole_process_group() {
    let dir = Dir::new();
    let home = dir.home();
    let env = dir.login_env(&dir.daemon_env(), "two");
    let fifo = dir.0.join("held");
    let made = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap();
    assert!(made.success());
    let reader_fifo = fifo.clone();
    let closed = tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let mut held = std::fs::File::open(reader_fifo).unwrap();
        let mut sink = Vec::new();
        held.read_to_end(&mut sink).unwrap();
    });
    let command = LocalLoginCommand {
        binary: "/bin/sh".into(),
        args: vec![
            "-c".into(),
            r#"exec 3>"$1"; sleep 60 & wait"#.into(),
            "sh".into(),
            fifo.to_string_lossy().into_owned(),
        ],
    };
    let outcome = tokio::time::timeout(
        Duration::from_secs(20),
        spawn_login(&command, env, &home, Duration::from_millis(300), None),
    )
    .await
    .unwrap();
    assert_eq!(outcome, LocalLoginOutcome::TimedOut);
    tokio::time::timeout(Duration::from_secs(20), closed)
        .await
        .expect("every process holding the fifo died with the group")
        .unwrap();
}

async fn talk(script: &str, timeout: Duration, talk: LoginTalk<'_>) -> LocalLoginOutcome {
    let dir = Dir::new();
    let command = LocalLoginCommand {
        binary: "/bin/sh".into(),
        args: vec!["-c".into(), script.into()],
    };
    let env = dir.login_env(&dir.daemon_env(), "two");
    let home = dir.home();
    let login = spawn_login(&command, env, &home, timeout, Some(talk));
    tokio::time::timeout(Duration::from_secs(20), login)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_login_that_is_talked_to_has_pipes_and_one_without_has_none() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let outcome = talk(
        "echo hello; echo noise >&2; read -r line; [ \"$line\" = answer ] && ! read -r more",
        Duration::from_secs(15),
        Box::new(|mut to, mut from| {
            Box::pin(async move {
                let mut heard = [0; 64];
                let read = from.read(&mut heard).await.unwrap();
                assert_eq!(&heard[..read], b"hello\n");
                to.write_all(b"answer\n").await.unwrap();
                Ok(())
            })
        }),
    )
    .await;
    assert_eq!(outcome, LocalLoginOutcome::Succeeded);

    let dir = Dir::new();
    let command = LocalLoginCommand {
        binary: "/bin/sh".into(),
        args: vec![
            "-c".into(),
            "! read -r line && [ /dev/stdout -ef /dev/null ] && [ /dev/stderr -ef /dev/null ]"
                .into(),
        ],
    };
    let env = dir.login_env(&dir.daemon_env(), "two");
    let outcome = run(&command, env, &dir.home()).await;
    assert_eq!(outcome, LocalLoginOutcome::Succeeded);
}

#[tokio::test]
async fn a_talk_that_fails_ends_the_login_and_an_exit_ends_the_talk() {
    let limit = Duration::from_secs(15);
    let failing: LoginTalk<'_> = Box::new(|_, _| Box::pin(async { Err("no use") }));
    let outcome = talk("sleep 60", limit, failing).await;
    let reason = "no use".into();
    assert_eq!(outcome, LocalLoginOutcome::Refused { reason });

    let endless = || -> LoginTalk<'static> {
        Box::new(|to, from| {
            Box::pin(async move {
                std::future::pending::<()>().await;
                drop((to, from));
                Ok(())
            })
        })
    };
    let outcome = talk("exit 4", limit, endless()).await;
    assert_eq!(outcome, LocalLoginOutcome::Failed { exit_code: Some(4) });
    let outcome = talk("sleep 60", Duration::from_millis(200), endless()).await;
    assert_eq!(outcome, LocalLoginOutcome::TimedOut);
}

#[test]
fn xdg_home_contract_and_opens_printed_url_set_expected_login_env() {
    let dir = Dir::new();
    let mut parent = dir.daemon_env();
    parent.insert("BROWSER".into(), "firefox".into());
    let home = dir.home();
    let to_map = |env: LoginEnv| -> HashMap<&'static str, OsString> { env.into_iter().collect() };

    let xdg_env = to_map(
        dir.try_login_env(
            &parent,
            "xdg",
            Some(LoginStyle::OpensPrintedUrl {
                url_hosts: &["login.test"],
            }),
        )
        .unwrap(),
    );
    assert_eq!(xdg_env["HOME"], home.as_os_str());
    for (key, rel) in LOGIN_XDG_DIRS {
        assert_eq!(xdg_env[key], home.join(rel).into_os_string());
    }
    assert!(!xdg_env.contains_key("TWO_HOME"));
    assert!(!xdg_env.contains_key("MORE_HOME"));
    for key in LOGIN_DISPLAY_ENV {
        assert_eq!(xdg_env[key], *format!("desktop-{key}"));
    }
    let launcher = dir.state().join("login-browser/open-url").into_os_string();
    let expected = cfg!(target_os = "linux").then_some(&launcher);
    assert_eq!(xdg_env.get("BROWSER"), expected);

    let opens_browser = to_map(
        dir.try_login_env(&parent, "xdg", Some(LoginStyle::OpensBrowser))
            .unwrap(),
    );
    assert_eq!(xdg_env, opens_browser);
}

#[test]
fn make_login_dirs_creates_strict_0700_xdg_tree() {
    use std::os::unix::fs::PermissionsExt;

    let dir = Dir::new();
    let home = dir.home();
    let xdg = home.join(".xdg");
    std::fs::create_dir(&xdg).unwrap();
    std::fs::set_permissions(&xdg, std::fs::Permissions::from_mode(0o755)).unwrap();

    make_login_dirs(&home, &[]).unwrap();
    for path in std::iter::once(xdg.clone()).chain(LOGIN_XDG_DIRS.map(|(_, rel)| home.join(rel))) {
        let mode = std::fs::symlink_metadata(&path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700, "{}", path.display());
    }

    let linked_home = dir.state().join("linked-home");
    std::fs::create_dir(&linked_home).unwrap();
    std::os::unix::fs::symlink(&dir.0, linked_home.join(".xdg")).unwrap();
    assert!(make_login_dirs(&linked_home, &[]).is_err());
}

#[test]
fn make_login_dirs_precreates_layout_folder_with_strict_0700() {
    use std::os::unix::fs::PermissionsExt;

    let dir = Dir::new();
    let home = dir.home();
    make_login_dirs(&home, &[".xdg", "data", "opencode"]).unwrap();
    for rel in [".xdg", ".xdg/data", ".xdg/data/opencode"] {
        let path = home.join(rel);
        let mode = std::fs::symlink_metadata(&path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700, "{}", path.display());
    }

    let linked_home = dir.state().join("linked-layout-home");
    std::fs::create_dir_all(linked_home.join(".xdg/data")).unwrap();
    std::os::unix::fs::symlink(&dir.0, linked_home.join(".xdg/data/opencode")).unwrap();
    assert!(make_login_dirs(&linked_home, &[".xdg", "data", "opencode"]).is_err());
}

#[tokio::test]
async fn open_login_url_rejects_non_https_unsafe_chars_and_missing_browser() {
    let empty_env: LoginEnv = Vec::new();
    for bad in [
        "",
        "http://login.test/secret-token",
        "https://",
        "file:///etc/passwd",
        "https://login.test/a\nb",
        "https://login.test/a\rb",
        "https://login.test/a\tb",
        "https://login.test/secret-token with space",
        "https://login.test/a\u{00a0}b",
        "https://login.test/a\x00b",
        "https://login.test/a\x1fb",
        "https://login.test/a\x7fb",
        "https://login.test/\"secret-token\"",
        "https://login.test/'secret-token'",
        "https://login.test/`secret-token`",
    ] {
        let err = open_login_url(&empty_env, bad).unwrap_err();
        assert_eq!(err, "the sign-in link must be an https URL");
        assert!(!err.contains("secret-token"), "{err}");
        assert!(!err.contains("login.test"), "{err}");
        assert!(!err.contains("/etc/passwd"), "{err}");
    }

    #[cfg(target_os = "linux")]
    {
        let err = open_login_url(&empty_env, "https://login.test/auth").unwrap_err();
        assert_eq!(
            err,
            "no browser launcher is available to open the sign-in link"
        );
        let blank_browser: LoginEnv = vec![("BROWSER", OsString::new())];
        assert_eq!(
            open_login_url(&blank_browser, "https://login.test/auth").unwrap_err(),
            "no browser launcher is available to open the sign-in link"
        );
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn open_login_url_returns_error_when_browser_spawn_fails() {
    let dir = Dir::new();
    let missing = dir.0.join("does-not-exist-browser");
    let env: LoginEnv = vec![("BROWSER", missing.into_os_string())];
    let err = open_login_url(&env, "https://login.test/secret-token").unwrap_err();
    assert_eq!(err, "the browser could not be opened for the sign-in link");
    assert!(!err.contains("secret-token"), "{err}");
    assert!(!err.contains("login.test"), "{err}");
}

#[cfg(target_os = "linux")]
#[test]
fn open_login_url_outside_tokio_returns_error_when_browser_spawn_fails_and_checks_immediate_exit() {
    let dir = Dir::new();
    let missing = dir.0.join("does-not-exist-browser");
    let env: LoginEnv = vec![("BROWSER", missing.into_os_string())];
    let err = open_login_url(&env, "https://login.test/secret-token").unwrap_err();
    assert_eq!(err, "the browser could not be opened for the sign-in link");
    assert!(!err.contains("secret-token"), "{err}");

    let failed_status = std::process::Command::new("/bin/sh")
        .args(["-c", "exit 7"])
        .status()
        .unwrap();
    assert_eq!(
        check_immediate_exit(Ok(Some(failed_status))),
        Err("the browser launcher failed to open the sign-in link")
    );
    let ok_status = std::process::Command::new("/bin/sh")
        .args(["-c", "exit 0"])
        .status()
        .unwrap();
    assert_eq!(check_immediate_exit(Ok(Some(ok_status))), Ok(true));
    assert_eq!(check_immediate_exit(Ok(None)), Ok(false));
}

#[cfg(target_os = "linux")]
#[test]
fn reap_browser_child_sync_kills_and_reaps_when_thread_spawn_fails() {
    use std::io::Read;

    let mut child = std::process::Command::new("/bin/sh")
        .args(["-c", "sleep 60"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let err = reap_browser_child_sync(child, |_| Err(std::io::Error::other("reaper spawn failed")))
        .unwrap_err();
    assert_eq!(err, "the browser launcher could not be tracked");

    let (eof_tx, eof_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut sink = Vec::new();
        let res = stdout.read_to_end(&mut sink).map(|_| sink);
        let _ = eof_tx.send(res);
    });
    let sink = eof_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("killed browser launcher closed stdout within timeout")
        .unwrap();
    assert!(sink.is_empty());

    let ok_child = std::process::Command::new("/bin/sh")
        .args(["-c", "exit 0"])
        .spawn()
        .unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    reap_browser_child_sync(ok_child, move |task| {
        std::thread::Builder::new()
            .name("akort-login-browser-reap-test".into())
            .spawn(move || {
                task();
                let _ = done_tx.send(());
            })
    })
    .unwrap();
    done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("reaper thread ran to completion within timeout");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn open_login_url_launches_browser_for_xdg_printed_url() {
    const TEST_URL: &str = "https://login.test/device?code=ABCD-1234";
    const LOG_TOOL: &str = r#"
out=$(dirname "$0")/../xdg-open
env > "$out.env"
printf '%s\n' "$#" "$@" > "$out.args"
exit 0"#;

    let dir = Dir::new();
    dir.tool("xdg-open", LOG_TOOL);
    let parent = dir.daemon_env();
    let env = dir
        .try_login_env(
            &parent,
            "xdg",
            Some(LoginStyle::OpensPrintedUrl {
                url_hosts: &["login.test"],
            }),
        )
        .unwrap();

    crate::routing::accounts::open_login_url(&env, TEST_URL).unwrap();

    let args_path = dir.0.join("xdg-open.args");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(text) = std::fs::read_to_string(&args_path)
                && !text.is_empty()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("detached browser launcher wrote marker within timeout");

    let recorded: Vec<_> = std::fs::read_to_string(&args_path)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(recorded, ["1", TEST_URL]);
    let browser_env = dir.vars("xdg-open.env");
    assert_eq!(
        browser_env["HOME"],
        dir.0.join("real home").to_str().unwrap()
    );
    assert_eq!(browser_env["XDG_CONFIG_HOME"], "/it's/config");
    assert!(!browser_env.contains_key("XDG_DATA_HOME"));
    assert!(!browser_env.contains_key("TWO_HOME"));
    assert!(
        SECRET_VARS
            .iter()
            .all(|key| !browser_env.contains_key(*key))
    );
    assert!(browser_env.values().all(|value| value != SECRET));
}
