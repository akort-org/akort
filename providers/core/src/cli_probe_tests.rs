use std::io::Write as _;
use std::time::Instant;

use super::*;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let name = format!("akort-cli-probe-test-{}", uuid::Uuid::now_v7());
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn text(&self, name: &str) -> String {
        std::fs::read_to_string(self.0.join(name)).unwrap_or_default()
    }

    /// Written by a shell: a file open for writing here could leak into a concurrent fork and fail with `ETXTBSY`.
    fn probe(&self, body: &str, deadline: Duration) -> CliProbe {
        let tool = self.0.join("tool");
        let mut shell = std::process::Command::new("/bin/sh")
            .args(["-c", r#"cat >"$1" && chmod 700 "$1""#, "sh"])
            .arg(&tool)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = shell.stdin.take().unwrap();
        write!(stdin, "#!/bin/sh\nout=${{0%/*}}\n{body}\n").unwrap();
        drop(stdin);
        assert!(shell.wait().unwrap().success());
        self.missing("tool", deadline)
    }

    fn missing(&self, name: &str, deadline: Duration) -> CliProbe {
        CliProbe {
            cli: CliLogin {
                harness_key: "tool",
                product: "The Tool",
                args: &[],
                binary: self.0.join(name),
                search_path: Some("/usr/bin:/bin".into()),
            },
            args: &["ask"],
            home_env: "TOOL_HOME",
            deadline,
        }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn first_line(line: &[u8]) -> Step<String> {
    Step::Done(String::from_utf8_lossy(line).trim().to_owned())
}

/// Starts a descendant and never answers; `ready` appears once both pids and the home are written.
const HANGS: &str = r#"sleep 600 &
printf '%s\n%s\n' $$ $! >"$out/pids"
printf '%s' "$HOME" >"$out/home"
: >"$out/ready"
wait"#;

fn is_running(pid: &str) -> bool {
    let pid = rustix::process::Pid::from_raw(pid.parse().unwrap()).unwrap();
    rustix::process::test_kill_process(pid).is_ok()
}

async fn until(what: &str, mut holds: impl FnMut() -> bool) {
    let started = Instant::now();
    while !holds() {
        assert!(started.elapsed() < Duration::from_secs(20), "{what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn assert_nothing_left(dir: &TempDir) {
    let pids = dir.text("pids");
    assert_eq!(pids.lines().count(), 2, "{pids}");
    until("a process is left", || !pids.lines().any(is_running)).await;
    let home = PathBuf::from(dir.text("home"));
    assert!(home.is_absolute());
    until("the home is left", || !home.exists()).await;
}

#[tokio::test]
async fn an_answer_comes_back_after_several_steps_and_the_home_is_gone() {
    let dir = TempDir::new();
    let probe = dir.probe(
        r#"printf '%s' "$HOME" >"$out/home"
read -r first; printf 'got %s\n' "$first"
read -r second; printf 'got %s %s\n' "$second" "$1""#,
        DEADLINE,
    );
    let answer = probe
        .run(vec!["one".into()], |line| match line {
            b"got one\n" => Step::Send(vec!["two".into()]),
            line => first_line(line),
        })
        .await;
    assert_eq!(answer.unwrap(), "got two ask");
    let home = PathBuf::from(dir.text("home"));
    assert!(home.is_absolute() && !home.exists());
}

#[tokio::test]
async fn the_command_sees_only_its_private_home_and_no_bus() {
    let dir = TempDir::new();
    let probe = dir.probe("env >\"$out/env\"; echo done", DEADLINE);
    probe.run(Vec::new(), first_line).await.unwrap();
    let env = dir.text("env");
    let value = |key: &str| {
        env.lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
    };
    let home = value("HOME").unwrap();
    for key in HOME_DIRS.map(|(key, _)| key).iter().chain(&["TOOL_HOME"]) {
        assert!(
            value(key).unwrap().starts_with(&format!("{home}/")),
            "{key}"
        );
    }
    assert_eq!(value("PATH"), Some("/usr/bin:/bin"));
    let own = [
        "HOME",
        "USERPROFILE",
        "TOOL_HOME",
        "PATH",
        "PWD",
        "OLDPWD",
        "SHLVL",
        "_",
    ];
    for key in env.lines().filter_map(|line| Some(line.split_once('=')?.0)) {
        let expected = own.contains(&key)
            || LOCALE_ENV.contains(&key)
            || HOME_DIRS.iter().any(|(listed, _)| *listed == key);
        assert!(expected, "{key} leaked");
    }
}

#[tokio::test]
async fn a_hanging_command_is_killed_with_its_descendants() {
    let dir = TempDir::new();
    let deadline = Duration::from_secs(2);
    let asked = dir.probe(HANGS, deadline).run(Vec::new(), first_line).await;
    assert_eq!(asked, Err(ProbeError::TimedOut(deadline)));
    assert!(!PathBuf::from(dir.text("home")).exists());
    assert_nothing_left(&dir).await;
}

#[tokio::test]
async fn an_abandoned_question_leaves_nothing_behind() {
    let dir = TempDir::new();
    let asking = tokio::spawn(dir.probe(HANGS, DEADLINE * 6).run(Vec::new(), first_line));
    until("the command never started", || dir.0.join("ready").exists()).await;
    asking.abort();
    assert!(asking.await.unwrap_err().is_cancelled());
    assert_nothing_left(&dir).await;
}

#[test]
fn a_stopped_runtime_leaves_nothing_behind() {
    let dir = TempDir::new();
    let runtime = || tokio::runtime::Runtime::new().unwrap();
    let asking = runtime();
    asking.spawn(dir.probe(HANGS, DEADLINE * 6).run(Vec::new(), first_line));
    let watching = runtime();
    watching.block_on(until("the command never started", || {
        dir.0.join("ready").exists()
    }));
    drop(asking);
    watching.block_on(assert_nothing_left(&dir));
}

#[tokio::test]
async fn a_descendant_that_outlives_the_answer_is_killed() {
    let dir = TempDir::new();
    let body = HANGS.replace("wait", "echo done");
    let answer = dir.probe(&body, DEADLINE).run(Vec::new(), first_line).await;
    assert_eq!(answer.unwrap(), "done");
    assert_nothing_left(&dir).await;
}

#[tokio::test]
async fn silence_endless_output_and_refusals_are_told_apart() {
    let dir = TempDir::new();
    let skip = |_: &[u8]| Step::<()>::Skip;
    let ended = dir.probe("echo noise", DEADLINE).run(Vec::new(), skip);
    assert_eq!(ended.await, Err(ProbeError::Ended));
    let endless = dir.probe("exec cat /dev/zero", DEADLINE * 6);
    assert_eq!(
        endless.run(Vec::new(), skip).await,
        Err(ProbeError::TooLong)
    );
    let refusing = dir.probe("echo no", DEADLINE);
    let refused = refusing.run(Vec::new(), |_| Step::<()>::Refused("not today"));
    assert_eq!(refused.await, Err(ProbeError::Refused("not today")));
}

#[tokio::test]
async fn a_missing_command_says_what_to_install() {
    let dir = TempDir::new();
    let probe = dir.missing("absent", DEADLINE);
    let refused = probe.run(Vec::new(), first_line).await.unwrap_err();
    let refused = refused.to_string();
    assert!(refused.contains("does not exist"), "{refused}");
    assert!(refused.contains("Install The Tool"), "{refused}");
}

#[test]
fn a_listing_drops_blanks_and_repeats_and_keeps_known_labels() {
    let table = [("a", "Known A"), ("b", "Known B")];
    let row = |key: &str, label: &str| (key.to_owned(), label.to_owned());
    let rows = vec![
        row("a", "Other"),
        row(" ", "Blank"),
        row("a", "Again"),
        row("c", "New C"),
        row("d", ""),
    ];
    let listing = live_or_table(&table, Ok(rows));
    let expected = [("a", "Known A"), ("c", "New C"), ("d", "d")];
    assert_eq!(listing, ModelListing::from_table(&expected));

    let empty = live_or_table(&table, Ok(vec![row("", "Blank")]));
    assert_eq!(empty.models, ModelListing::from_table(&table).models);
    assert_eq!(
        empty.degraded,
        ["built-in model list used: the command listed no models"]
    );
}
